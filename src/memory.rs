//! Durable notes share the index and handles of saved memory.
use crate::{db, inventory, project, query};
use anyhow::{Context, Result, bail, ensure};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use std::path::{Component, Path};
use std::sync::OnceLock;

const WEAK_LIFETIME: i64 = 30 * 86_400;
const MAX_TEXT: usize = 360;
const MAX_FILE: u64 = 2 * 1024 * 1024;

#[derive(Deserialize)]
pub(crate) struct Draft {
    pub text: String,
    pub kind: Option<String>,
    pub reason: Option<String>,
    pub scope: Option<String>,
    pub source_type: Option<String>,
    pub source_ref: Option<String>,
    pub file: Option<String>,
    pub error: Option<String>,
    pub supersedes: Option<String>,
}

#[derive(Deserialize, Serialize, PartialEq)]
struct Source {
    kind: String,
    reference: Option<String>,
    session: Option<String>,
    author: String,
    date: String,
    #[serde(default)]
    project: String,
}

#[derive(Deserialize, Serialize)]
struct Note {
    durable: bool,
    text: String,
    kind: String,
    scope: String,
    project: String,
    origin: i64,
    reason: Option<String>,
    sources: Vec<Source>,
    file: Option<String>,
    fingerprint: Option<String>,
    error: Option<String>,
    supersedes: Option<i64>,
    superseded_by: Option<i64>,
    external: bool,
    confirmed_at: i64,
    #[serde(default)]
    used_at: Option<i64>,
}

fn allowed<'a>(value: Option<&'a str>, fallback: &'a str, choices: &[&str]) -> Result<&'a str> {
    let value = value.unwrap_or(fallback);
    ensure!(choices.contains(&value), "expected one of {}", choices.join(", "));
    Ok(value)
}

fn clean(s: &str, limit: usize) -> Result<String> {
    static PRIVATE: OnceLock<regex::Regex> = OnceLock::new();
    let private = PRIVATE
        .get_or_init(|| regex::Regex::new(r"(?i)[\w.+-]+@[\w.-]+\.[a-z]{2,}|\b(?:\d[ -]?){8,}\d\b|https?://[^\s]*[?@][^\s]*").unwrap());
    let s = query::one_line(s);
    let s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    ensure!(!s.is_empty() && s.chars().count() <= limit, "memory field must contain 1 to {limit} characters");
    ensure!(
        crate::redact::redact(&s) == s && crate::recall::hide_private_paths(&s) == s && !private.is_match(&s),
        "memory field contains private data"
    );
    Ok(s)
}

fn file_ref(file: &str) -> Result<String> {
    ensure!(
        Path::new(file).components().all(|c| matches!(c, Component::Normal(_))) && !crate::tiers::is_denied_path(file),
        "memory file must be a project-relative source path"
    );
    clean(file, 200)
}

fn fingerprint(root: &Path, file: &str) -> Option<String> {
    let meta = root.join(file).symlink_metadata().ok()?;
    if !meta.is_file() || meta.len() > MAX_FILE {
        return None;
    }
    let (_, hash) = crate::guard::file_sha256(root, file)?;
    Some(hash.iter().map(|byte| format!("{byte:02x}")).collect())
}

pub(crate) fn prior(handle: &str) -> Result<i64> {
    let hex = handle.strip_prefix("g:").context("expected a g: memory handle")?;
    Ok(i64::from_str_radix(hex, 16)?)
}

pub(crate) fn save(c: &Connection, p: &project::Project, root: &Path, draft: Draft, author: &str, session: Option<&str>) -> Result<i64> {
    ensure!(p.kind != "huge", "not in a project");
    let kind = allowed(draft.kind.as_deref(), "fact", &["preference", "fact", "decision", "failed", "how-to"])?;
    let scope = allowed(draft.scope.as_deref(), "project", &["project", "all", "machine"])?;
    let source = allowed(draft.source_type.as_deref(), "session", &["session", "commit", "file", "web", "issue", "tool"])?;
    let external = matches!(source, "web" | "issue" | "tool");
    let text = clean(&draft.text, MAX_TEXT)?;
    let reason = draft.reason.as_deref().map(|s| clean(s, MAX_TEXT)).transpose()?;
    ensure!(kind != "decision" || reason.is_some(), "a decision needs its reason");
    let reference = match source {
        "file" => draft.source_ref.as_deref().or(draft.file.as_deref()).map(file_ref).transpose()?,
        _ => draft.source_ref.as_deref().map(|s| clean(s, 160)).transpose()?,
    };
    if source == "commit" {
        ensure!(
            reference.as_deref().is_some_and(|s| (7..=64).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_hexdigit())),
            "commit source needs a commit ID"
        );
    }
    let file = draft.file.as_deref().or(reference.as_deref().filter(|_| source == "file"));
    let file = file.map(file_ref).transpose()?;
    ensure!(source != "file" || file.is_some(), "file source needs a path");
    let fingerprint = file.as_deref().and_then(|file| fingerprint(root, file));
    let error = draft.error.as_deref().map(|s| clean(s, 120)).transpose()?;
    let supersedes = draft.supersedes.as_deref().map(prior).transpose()?;
    let now = db::now();
    let date = crate::mcp::ymd(now);
    let evidence = Source {
        kind: source.into(),
        reference,
        session: session.and_then(|s| clean(s, 100).ok()),
        author: clean(author, 100).unwrap_or_else(|_| "agent".into()),
        date: date.clone(),
        project: p.name.clone(),
    };
    let tx = rusqlite::Transaction::new_unchecked(c, TransactionBehavior::Immediate)?;
    let pid = if scope == "project" { p.id } else { project::global(&tx)?.id };
    let mut note = Note {
        durable: true,
        text,
        kind: kind.into(),
        scope: scope.into(),
        project: p.name.clone(),
        origin: p.id,
        reason,
        sources: vec![],
        file,
        fingerprint,
        error,
        supersedes,
        superseded_by: None,
        external,
        confirmed_at: now,
        used_at: None,
    };
    let key_body = serde_json::to_vec(&(
        scope,
        kind,
        note.text.to_lowercase(),
        note.reason.as_ref().map(|s| s.to_lowercase()),
        &note.file,
        &note.fingerprint,
        &note.error,
        supersedes,
        external,
        note.file.as_ref().map(|_| p.id),
    ))?;
    let key = format!("durable:{pid}:{}", crate::tsindex::content_hash(&key_body));
    if let Some((id, mut existing)) = tx
        .query_row("SELECT id, meta FROM node WHERE key = ?1", [&key], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))
        .optional()?
        .map(|(id, meta)| -> Result<_> { Ok((id, serde_json::from_str::<Note>(&meta)?)) })
        .transpose()?
    {
        if !existing.sources.contains(&evidence) {
            existing.sources.push(evidence);
        }
        existing.confirmed_at = now;
        tx.execute("UPDATE node SET meta = ?1 WHERE id = ?2", params![serde_json::to_string(&existing)?, id])?;
        db::bump_generation(&tx)?;
        tx.commit()?;
        return Ok(id);
    }
    if let Some(old) = supersedes {
        let old_note = load(&tx, old)?.context("unknown durable memory handle")?;
        ensure!(
            kind == "decision"
                && old_note.1.kind == "decision"
                && old_note.0 == pid
                && old_note.1.scope == scope
                && !old_note.1.external
                && !external
                && old_note.1.superseded_by.is_none(),
            "replacement needs an active decision of the same scope"
        );
    }
    note.sources.push(evidence);
    let title = query::clip(&note.text, 70);
    let path = format!("~note/{date}");
    let terms =
        [note.text.as_str(), note.reason.as_deref().unwrap_or(""), note.error.as_deref().unwrap_or(""), note.file.as_deref().unwrap_or("")]
            .join(" ");
    tx.execute(
        "INSERT INTO node(project_id, kind, key, name, path, line, tier, source, meta, updated_at)
         VALUES (?1,'memory',?2,?3,NULL,1,2,'note',?4,?5)",
        params![pid, key, title, serde_json::to_string(&note)?, now],
    )?;
    let id = tx.last_insert_rowid();
    let names = inventory::split_ident(&title);
    tx.execute("INSERT INTO fts_node(rowid, name, sig, path, body) VALUES (?1,?2,?3,?4,?5)", params![id, names, kind, path, terms])?;
    tx.execute("INSERT INTO fts_trigram(rowid, path, name) VALUES (?1,?2,?3)", params![id, path, title])?;
    let sink = crate::outbox::Sink::open(&tx);
    sink.put(&tx, pid, crate::outbox::TBL_NODE, id, &[&names, kind, &path, &terms])?;
    sink.put(&tx, pid, crate::outbox::TBL_TRI, id, &[&path, &title])?;
    if let Some(old) = supersedes {
        tx.execute("UPDATE node SET meta = json_set(meta, '$.superseded_by', ?1) WHERE id = ?2", params![id, old])?;
    }
    db::bump_generation(&tx)?;
    tx.commit()?;
    Ok(id)
}

fn load(c: &Connection, id: i64) -> Result<Option<(i64, Note)>> {
    let row: Option<(i64, String)> = c
        .query_row(
            "SELECT project_id, meta FROM node WHERE id = ?1 AND kind = 'memory' AND json_extract(meta, '$.durable') = 1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    row.map(|(pid, meta)| Ok((pid, serde_json::from_str(&meta)?))).transpose()
}

fn stale(note: &Note, root: Option<&Path>) -> bool {
    note.file.as_deref().is_some_and(|file| note.fingerprint.is_none() || root.and_then(|root| fingerprint(root, file)) != note.fingerprint)
}

fn status(note: &Note, root: Option<&Path>) -> String {
    if let Some(id) = note.superseded_by {
        return format!("superseded by {}", query::handle("memory", id));
    }
    if stale(note, root) { "stale file evidence".into() } else { "active".into() }
}

fn source_root(c: &Connection, pid: i64, note: &Note, cwd: &Path) -> Option<std::path::PathBuf> {
    note.file.as_ref()?;
    let location = project::locate_checkout(cwd);
    if project::find(c, &location).ok().flatten().is_some_and(|p| p.id == pid || p.id == note.origin) {
        return Some(location.root);
    }
    c.query_row("SELECT root FROM project WHERE id = ?1 AND name = ?2", params![note.origin, note.project], |r| {
        r.get::<_, String>(0).map(Into::into)
    })
    .ok()
}

fn headline(id: i64, note: &Note, root: Option<&Path>) -> String {
    let trust = if note.external { format!("{} evidence", note.sources[0].kind) } else { "evidence".into() };
    format!("{} {} ({}) · {} · {}: {}", query::handle("memory", id), note.kind, note.scope, status(note, root), trust, note.text)
}

pub(crate) fn read(c: &Connection, id: i64, cwd: &Path, budget: usize, cursor: usize, json: bool) -> Result<Option<String>> {
    let Some((pid, note)) = load(c, id)? else { return Ok(None) };
    if note.scope == "project" && project::find(c, &project::locate_checkout(cwd))?.is_none_or(|p| p.id != pid) {
        bail!("memory belongs to another project");
    }
    let root = source_root(c, pid, &note, cwd);
    if json {
        let mut record = serde_json::to_value(&note)?;
        let end = cursor.saturating_add((budget / 80).clamp(1, 10)).min(note.sources.len());
        let start = cursor.min(end);
        record["sources"] = serde_json::to_value(&note.sources[start..end])?;
        record["next_cursor"] = (end < note.sources.len()).then_some(end).into();
        record["handle"] = query::handle("memory", id).into();
        record["status"] = status(&note, root.as_deref()).into();
        record["supersedes"] = note.supersedes.map(|id| query::handle("memory", id)).into();
        record["superseded_by"] = note.superseded_by.map(|id| query::handle("memory", id)).into();
        for internal in ["durable", "origin", "fingerprint", "used_at", "confirmed_at"] {
            record.as_object_mut().expect("note object").remove(internal);
        }
        return Ok(Some(format!("{}\n", serde_json::to_string(&record)?)));
    }
    let mut out = query::Out::new(budget.clamp(48, 2000));
    out.line(&headline(id, &note, root.as_deref()));
    if let Some(reason) = &note.reason {
        out.line(&format!("Reason: {reason}"));
    }
    if let Some(id) = note.supersedes {
        out.line(&format!("Replaces {}", query::handle("memory", id)));
    }
    if let Some(file) = &note.file {
        out.line(&format!("File: {file}"));
    }
    if let Some(error) = &note.error {
        out.line(&format!("Error: {error}"));
    }
    out.line(&format!("Project: {}", note.project));
    for source in note.sources.iter().skip(cursor).take(10) {
        let reference = source.reference.as_deref().map(|s| format!(" {s}")).unwrap_or_default();
        let session = source.session.as_deref().map(|s| format!(" · session {s}")).unwrap_or_default();
        out.line(&format!("{} · {} · {}{reference}{session}", source.date, source.author, source.kind));
    }
    let more = cursor.saturating_add(10);
    if more < note.sources.len() {
        out.line(&format!("More sources: cursor={more}"));
    }
    Ok(Some(out.finish_fit("")))
}

pub(crate) fn visible(h: &query::Hit, current: Option<&project::Project>) -> bool {
    h.kind != "memory"
        || current.is_some_and(|p| p.name == h.project)
        || h.meta.as_deref().and_then(|meta| serde_json::from_str::<Note>(meta).ok()).is_none_or(|note| note.scope != "project")
}

pub(crate) fn recall(c: &Connection, h: &query::Hit, current: Option<&project::Project>) -> Option<crate::spare::Row> {
    let meta = h.meta.as_deref()?;
    let note: Note = serde_json::from_str(meta).ok()?;
    let root = if note.file.is_none() {
        None
    } else if let Some(p) = current.filter(|p| p.id == note.origin || p.name == h.project) {
        Some(p.root.clone())
    } else {
        c.query_row("SELECT root FROM project WHERE id = ?1 AND name = ?2", params![note.origin, note.project], |r| {
            r.get::<_, String>(0).map(Into::into)
        })
        .ok()
    };
    let id = query::handle("memory", h.id);
    let skeleton = headline(h.id, &note, root.as_deref());
    let full = match note.reason {
        Some(reason) => format!("{skeleton}\n  Reason: {reason}"),
        None => skeleton.clone(),
    };
    Some(crate::spare::Row { full, skeleton, id })
}

fn active(c: &Connection, p: &project::Project, file: Option<&str>, error: Option<&str>) -> Result<Vec<(i64, Note)>> {
    let mut stmt = c.prepare_cached(
        "SELECT n.id, n.meta FROM node n
         WHERE n.project_id IN (?1, (SELECT id FROM project WHERE name = '~global')) AND n.kind = 'memory'
           AND json_extract(n.meta, '$.durable') = 1 AND json_extract(n.meta, '$.external') = 0
           AND json_extract(n.meta, '$.superseded_by') IS NULL
           AND ((?2 IS NULL AND ?3 IS NULL AND json_extract(n.meta, '$.kind') != 'failed'
                 AND (json_extract(n.meta, '$.kind') IN ('preference','decision')
                      OR MAX(json_extract(n.meta, '$.confirmed_at'), COALESCE(json_extract(n.meta, '$.used_at'), 0)) >= ?4))
                OR (?2 = json_extract(n.meta, '$.file') AND (n.project_id = ?1 OR json_extract(n.meta, '$.origin') = ?1))
                OR (?3 IS NOT NULL AND instr(?3, json_extract(n.meta, '$.error')) > 0))
         ORDER BY n.id DESC LIMIT 15",
    )?;
    let rows =
        stmt.query_map(params![p.id, file, error, db::now() - WEAK_LIFETIME], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
    Ok(rows.flatten().filter_map(|(id, meta)| Some((id, serde_json::from_str::<Note>(&meta).ok()?))).collect())
}

pub(crate) fn brief(c: &Connection, p: &project::Project, root: &Path) -> Result<Vec<String>> {
    Ok(active(c, p, None, None)?
        .into_iter()
        .filter_map(|(id, note)| {
            let evidence_root = (note.origin == p.id || note.scope == "project").then_some(root);
            (!stale(&note, evidence_root))
                .then(|| format!("{} {}: {}", query::handle("memory", id), note.kind, query::clip(&note.text, 150)))
        })
        .take(3)
        .collect())
}

pub(crate) fn changed(c: &Connection, p: &project::Project, root: &Path) -> Result<String> {
    let mut stmt = c.prepare_cached(
        "SELECT id, meta FROM node WHERE project_id IN (?1, (SELECT id FROM project WHERE name = '~global'))
         AND kind = 'memory' AND json_extract(meta, '$.durable') = 1 AND json_extract(meta, '$.file') IS NOT NULL
         AND json_extract(meta, '$.superseded_by') IS NULL
         AND (project_id = ?1 OR json_extract(meta, '$.origin') = ?1)
         ORDER BY id DESC LIMIT 100",
    )?;
    let rows = stmt.query_map([p.id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
    let mut result = String::new();
    for (id, meta) in rows.flatten() {
        if let Ok(note) = serde_json::from_str::<Note>(&meta)
            && stale(&note, Some(root))
        {
            result.push_str(&format!("{} stale file evidence · {}\n", query::handle("memory", id), note.file.as_deref().unwrap_or("")));
        }
    }
    Ok(result)
}

pub(crate) fn relevant(c: &Connection, p: &project::Project, cwd: &Path, file: Option<&str>, error: Option<&str>) -> Result<String> {
    let file = file.filter(|s| !s.is_empty());
    let error = error.filter(|s| !s.is_empty() && s.len() <= 4096);
    if file.is_none() && error.is_none() {
        return Ok(String::new());
    }
    let mut out = String::new();
    let mut used = vec![];
    for (id, note) in active(c, p, file, error)?
        .into_iter()
        .filter(|(_, note)| {
            let root = (note.origin == p.id || note.scope == "project").then_some(cwd);
            !stale(note, root)
        })
        .take(2)
    {
        if out.is_empty() {
            out.push_str("Saved evidence. Verify before using.\n");
        }
        out.push_str(&format!("  {} {}: {}\n", query::handle("memory", id), note.kind, query::clip(&note.text, 180)));
        used.push(id);
    }
    if !used.is_empty()
        && let Ok(w) = db::open_rw()
    {
        for id in used {
            let _ = w.execute(
                "UPDATE node SET meta = json_set(meta, '$.used_at', ?1) WHERE id = ?2
                 AND COALESCE(json_extract(meta, '$.used_at'), 0) < ?1",
                params![db::now().div_euclid(86_400) * 86_400, id],
            );
        }
    }
    Ok(out)
}
