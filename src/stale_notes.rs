use crate::{bg, config, db, memory, memsync, project, query, search, stale_model::Model};
use anyhow::{Result, ensure};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub(crate) const MODEL_ENV: &str = "FOXDB_STALE_MODEL";
const KEY_ENV: &str = "FOXDB_STALE_KEY_FILE";
const SCAN_LIMIT: i64 = 3;
const CANDIDATES: i64 = 12;
const REQUESTS_PER_NOTE: usize = 3;
const SCAN_TIME: Duration = Duration::from_secs(1);

fn address() -> Option<Cow<'static, str>> {
    std::env::var(MODEL_ENV)
        .map(Cow::Owned)
        .ok()
        .or_else(|| config::get().memory.stale_model.as_deref().map(Cow::Borrowed))
        .filter(|address| !address.is_empty())
}

pub(crate) fn enabled() -> bool {
    address().is_some()
}

fn model(address: &str) -> Option<Model> {
    let key = std::env::var_os(KEY_ENV).map(PathBuf::from).or_else(|| config::get().memory.stale_key_file.clone());
    let key = key.map(|path| db::home().join(path));
    Model::new(address, key.as_deref())
}

pub(crate) fn schedule(p: &project::Project, id: i64) {
    let Some(address) = address() else { return };
    if memory::empty_session() {
        return;
    }
    let marker = db::home().join("locks/stale-notes");
    let _ = bg::try_start_once(
        &marker,
        || bg::runs(&marker),
        || {
            let c = db::open_ro_ready()?;
            let saved = snapshot(&c, id).ok()??;
            let mut command = std::process::Command::new(bg::fox_exe()?);
            command.args(["_stale-note", &p.id.to_string(), &id.to_string(), &saved.identity]).env(MODEL_ENV, address.as_ref());
            Some(command)
        },
    );
}

#[derive(PartialEq)]
struct Snapshot {
    id: i64,
    pid: i64,
    identity: String,
    meta: String,
}

const ELIGIBLE_SYNC: &str = "(
    (s.held = 0 AND s.deleted = 0) OR (s.gid IS NULL AND json_extract(n.meta, '$.scope') = 'machine')
)";
const SNAPSHOT: &str = "SELECT n.id, n.project_id, COALESCE(s.gid, n.key), json_remove(n.meta, '$.used_at')
    FROM node n LEFT JOIN sync_note s ON s.node_id = n.id
    WHERE n.kind = 'memory' AND n.source = 'note'";

fn snapshot(c: &Connection, id: i64) -> Result<Option<Snapshot>> {
    Ok(c.prepare_cached(&format!("{SNAPSHOT} AND {ELIGIBLE_SYNC} AND n.id = ?1"))?
        .query_row([id], |r| Ok(Snapshot { id: r.get(0)?, pid: r.get(1)?, identity: r.get(2)?, meta: r.get(3)? }))
        .optional()?)
}

struct Candidate {
    snapshot: Snapshot,
    note: memory::Note,
    text: String,
    first_date: String,
    last_date: String,
}

fn candidate(c: &Connection, id: i64, origin: i64, older: bool) -> Result<Option<Candidate>> {
    let Some(snapshot) = snapshot(c, id)? else { return Ok(None) };
    let note = memory::decode_note(&snapshot.meta, snapshot.pid)?;
    if !note.durable
        || note.origin != origin
        || note.person.is_none()
        || older && note.person != Some(false)
        || note.external
        || note.archived.is_some()
        || note.proposed_for.is_some()
        || note.superseded_by.is_some()
        || note.kind == "preference"
        || note.kind == "decision" && (older || note.person != Some(true))
        || note.confirmed_at <= 0
        || note.confirmed_at > db::now()
    {
        return Ok(None);
    }
    let Ok(text) = memsync::model_text(&note) else { return Ok(None) };
    let source = memory::note_date(&note);
    let confirmed = crate::mcp::ymd(note.confirmed_at);
    let (first_date, last_date) = if source < confirmed { (source, confirmed) } else { (confirmed, source) };
    Ok(Some(Candidate { snapshot, note, text, first_date, last_date }))
}

fn shortlist(c: &Connection, newer: &Candidate) -> Result<Vec<i64>> {
    let terms = search::terms(&newer.text);
    if terms.is_empty() {
        return Ok(Vec::new());
    }
    let expr = format!("body : ({})", search::match_expr(&terms, false));
    let mut stmt = c.prepare_cached(&format!(
        "SELECT n.id FROM fts_node JOIN node n ON n.id = fts_node.rowid
        LEFT JOIN sync_note s ON s.node_id = n.id
        WHERE fts_node MATCH ?1 AND n.project_id = ?2 AND n.id != ?3
          AND n.kind = 'memory' AND n.source = 'note' AND {ELIGIBLE_SYNC}
          AND json_extract(n.meta, '$.origin') = ?4 AND json_extract(n.meta, '$.scope') = ?5
          AND date(json_extract(n.meta, '$.confirmed_at'), 'unixepoch') < ?6
          AND json_extract(n.meta, '$.person') = 0
          AND json_extract(n.meta, '$.kind') NOT IN ('preference', 'decision')
          AND json_extract(n.meta, '$.proposed_for') IS NULL AND json_extract(n.meta, '$.superseded_by') IS NULL
          AND json_extract(n.meta, '$.archived') IS NULL AND json_extract(n.meta, '$.external') = 0
          AND NOT EXISTS(SELECT 1 FROM note_staleness WHERE older=n.id AND newer=?3)
        ORDER BY bm25(fts_node), n.id DESC LIMIT ?7"
    ))?;
    let rows = stmt.query_map(
        params![expr, newer.snapshot.pid, newer.snapshot.id, newer.note.origin, newer.note.scope, newer.first_date, CANDIDATES],
        |r| r.get(0),
    )?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn check(c: &Connection, model: &Model, newer: &Candidate, deadline: Instant) -> Result<usize> {
    let mut requests = 0;
    let mut marked = 0;
    for id in shortlist(c, newer)? {
        if requests >= REQUESTS_PER_NOTE || Instant::now() >= deadline {
            break;
        }
        let Some(older) = candidate(c, id, newer.note.origin, true)? else { continue };
        if older.snapshot.pid != newer.snapshot.pid
            || older.note.scope != newer.note.scope
            || older.last_date >= newer.first_date
            || older.text == newer.text
            || snapshot(c, older.snapshot.id)?.as_ref() != Some(&older.snapshot)
        {
            continue;
        }
        if snapshot(c, newer.snapshot.id)?.as_ref() != Some(&newer.snapshot) {
            break;
        }
        requests += 1;
        let Some(decision) = model.replaced(&older.text, &newer.text) else { continue };
        let tx = rusqlite::Transaction::new_unchecked(c, TransactionBehavior::Immediate)?;
        if snapshot(&tx, older.snapshot.id)?.as_ref() != Some(&older.snapshot)
            || snapshot(&tx, newer.snapshot.id)?.as_ref() != Some(&newer.snapshot)
        {
            continue;
        }
        marked += tx.execute(
            "INSERT OR IGNORE INTO note_staleness (older, newer, probability, model, checked_at, newer_at)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![older.snapshot.id, newer.snapshot.id, decision.probability, decision.model, db::now(), newer.note.confirmed_at],
        )?;
        tx.commit()?;
    }
    Ok(marked)
}

fn with_scan(open: impl FnOnce() -> Result<Connection>, run: impl FnOnce(&Connection, &Model, Instant) -> Result<usize>) -> Result<usize> {
    if memory::empty_session() {
        return Ok(0);
    }
    let Some(address) = address() else { return Ok(0) };
    let Some(model) = model(&address) else { return Ok(0) };
    let mut c = open()?;
    c.busy_timeout(Duration::ZERO)?;
    let deadline = Instant::now() + SCAN_TIME;
    c.progress_handler(1000, Some(move || Instant::now() >= deadline))?;
    Ok(run(&c, &model, deadline).unwrap_or(0))
}

pub(crate) fn worker(origin: i64, id: i64, identity: &str) {
    let _ = with_scan(db::open_rw_hook, |c, model, deadline| {
        let Some(p) = project::by_id(c, origin) else { return Ok(0) };
        if !memory::showing(config::get(), c, Some(&p)) {
            return Ok(0);
        }
        let Some(newer) = candidate(c, id, origin, false)?.filter(|note| note.snapshot.identity == identity) else { return Ok(0) };
        check(c, model, &newer, deadline)
    });
}

pub(crate) fn scan(cwd: &Path, id: Option<i64>) -> Result<usize> {
    with_scan(db::open_rw, |c, model, deadline| {
        let Some(p) = project::memory(c, &project::locate_checkout(cwd))? else { return Ok(0) };
        if !memory::showing(config::get(), c, Some(&p)) {
            return Ok(0);
        }
        if let Some(id) = id {
            let Some(newer) = candidate(c, id, p.id, false)? else { return Ok(0) };
            return check(c, model, &newer, deadline);
        }
        let mut stmt = c.prepare_cached(&format!(
            "SELECT n.id FROM node n LEFT JOIN sync_note s ON s.node_id = n.id
             WHERE n.kind='memory' AND n.source='note' AND {ELIGIBLE_SYNC}
              AND n.project_id IN (?1, (SELECT id FROM project WHERE name='~global'))
              AND json_extract(n.meta,'$.origin') = ?1 AND json_extract(n.meta,'$.durable') = 1
              AND json_extract(n.meta,'$.kind') != 'preference' AND json_extract(n.meta,'$.external') = 0
              AND (json_extract(n.meta,'$.kind') != 'decision' OR json_extract(n.meta,'$.person') = 1)
              AND json_extract(n.meta,'$.person') IS NOT NULL AND json_extract(n.meta,'$.archived') IS NULL
              AND json_extract(n.meta,'$.proposed_for') IS NULL AND json_extract(n.meta,'$.superseded_by') IS NULL
             ORDER BY json_extract(n.meta,'$.confirmed_at') DESC, n.id DESC LIMIT ?2"
        ))?;
        let ids = stmt.query_map(params![p.id, CANDIDATES], |r| r.get(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
        let mut marked = 0;
        let mut checked = 0;
        for id in ids {
            if checked == SCAN_LIMIT || Instant::now() >= deadline {
                break;
            }
            if let Some(newer) = candidate(c, id, p.id, false)? {
                marked += check(c, model, &newer, deadline)?;
                checked += 1;
            }
        }
        Ok(marked)
    })
}

pub(crate) fn still_true(c: &Connection, p: &project::Project, older: i64, newer: i64) -> Result<()> {
    ensure!(older != newer, "expected two different note handles");
    let tx = rusqlite::Transaction::new_unchecked(c, TransactionBehavior::Immediate)?;
    let read = |id| -> Result<_> {
        let (pid, meta): (i64, String) = tx
            .query_row("SELECT project_id, meta FROM node WHERE id=?1 AND kind='memory' AND source='note'", [id], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .optional()?
            .ok_or_else(|| anyhow::anyhow!("unknown saved note"))?;
        Ok((pid, memory::decode_note(&meta, pid)?))
    };
    let (older_pid, older_note) = read(older)?;
    let (newer_pid, newer_note) = read(newer)?;
    let visible = older_note.origin == p.id
        || older_note.scope == "all"
            && project::by_name(&tx, "~global")?.is_some_and(|global| global.id == older_pid)
            && snapshot(&tx, older)?.is_some()
            && snapshot(&tx, newer)?.is_some();
    ensure!(
        older_note.durable
            && newer_note.durable
            && older_note.origin == newer_note.origin
            && visible
            && older_pid == newer_pid
            && older_note.scope == newer_note.scope,
        "expected two visible saved notes with the same origin and scope"
    );
    tx.execute("INSERT OR REPLACE INTO note_staleness (older, newer, checked_at) VALUES (?1, ?2, ?3)", params![older, newer, db::now()])?;
    tx.commit()?;
    Ok(())
}

pub(crate) fn label(c: &Connection, id: i64) -> Option<String> {
    let newer: i64 = c
        .prepare_cached(
            "SELECT newer FROM note_staleness
         WHERE older=?1 AND probability IS NOT NULL
           AND NOT EXISTS(SELECT 1 FROM sync_note WHERE node_id IN (older, newer) AND (held != 0 OR deleted != 0))
         ORDER BY newer_at DESC, newer DESC LIMIT 1",
        )
        .ok()?
        .query_row([id], |r| r.get(0))
        .ok()?;
    Some(format!("may be out of date, see {}", query::handle("memory", newer)))
}
