//! Notes shared between one person's computers. This module only writes and reads change packets
//! (JSON Lines); the caller carries them. See docs/shared-memory.md for the format.
//!
//! A note is a set of versions. Merging takes the union, drops every version another one was
//! edited from, and ranks the rest: a person's before an agent's, then the logical clock. The
//! first is the note, the others stay as its history. The result is the same in any order.

use crate::memory::{self, Note, Source};
use crate::project::Project;
use crate::{config, db, project, query};
use anyhow::{Context, Result, bail, ensure};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;

const FORMAT: u32 = 1;
/// The space of `all` scope notes; a project's space is its id.
const ALL: i64 = 0;
const ALL_KEY: &str = "all";
pub(crate) const MAX_NOTES: usize = 500;
const PAGE_BYTES: usize = 1 << 20;
const MAX_LINE: usize = 512 << 10;
pub(crate) const MAX_PACKET: usize = 4 << 20;
const MAX_OFFERS: usize = 1000;
const MAX_KEYS: usize = 16;
const MAX_OTHERS: usize = 8;
const MAX_PAST: usize = 64;
const MAX_CLOCK: i64 = 1 << 52;
const MAX_SPACE_ROWS: i64 = 20_000;
const MAX_MARKS: i64 = 1000;

pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS sync_note(
  gid TEXT PRIMARY KEY, node_id INTEGER UNIQUE, space INTEGER NOT NULL, origin TEXT NOT NULL, born INTEGER NOT NULL,
  link TEXT, proposal INTEGER NOT NULL, person INTEGER NOT NULL, deleted INTEGER NOT NULL DEFAULT 0,
  state TEXT, seen TEXT, seq INTEGER, held INTEGER NOT NULL DEFAULT 0) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS sync_note_seq ON sync_note(space, seq);
CREATE INDEX IF NOT EXISTS sync_note_link ON sync_note(link) WHERE link IS NOT NULL;
CREATE TABLE IF NOT EXISTS sync_space(space INTEGER PRIMARY KEY, enabled INTEGER NOT NULL, keys TEXT NOT NULL, label TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS sync_peer(peer TEXT PRIMARY KEY, offers TEXT NOT NULL, at INTEGER NOT NULL) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS sync_cursor(peer TEXT NOT NULL, space INTEGER NOT NULL, have TEXT, ack TEXT, PRIMARY KEY(peer, space)) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS sync_mark(n INTEGER PRIMARY KEY, id TEXT UNIQUE NOT NULL, space INTEGER NOT NULL, seq INTEGER NOT NULL);
";

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
struct Proof {
    kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reference: Option<String>,
    person: bool,
    date: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
struct Body {
    /// False for a plain text note, which has no kind, reason or evidence.
    durable: bool,
    text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fingerprint: Option<String>,
    sources: Vec<Proof>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
struct Stamp {
    /// Changes with each edit. A later confirmation of the same text keeps it and moves the clock.
    id: String,
    clock: i64,
    device: String,
    /// The versions this one was edited from.
    past: Vec<(i64, String)>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
struct Version {
    stamp: Stamp,
    person: bool,
    confirmed: i64,
    body: Body,
    /// The computer that said so, if a person did not write it here. It never leaves this store.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    person_at: Option<String>,
}

/// The first version's content is the note's own row, so an edit leaves no second copy of old text.
#[derive(Serialize, Deserialize)]
struct State {
    top: Stamp,
    others: Vec<Version>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(deny_unknown_fields)]
struct Offer {
    keys: Vec<String>,
    label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    have: Option<String>,
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(deny_unknown_fields)]
struct Record {
    id: String,
    seq: i64,
    origin: String,
    born: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    link: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    proposal: bool,
    kind: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    external: bool,
    versions: Vec<Version>,
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(deny_unknown_fields)]
struct Gone {
    id: String,
    seq: i64,
    origin: String,
    born: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    link: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    proposal: bool,
    person: bool,
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
enum Line {
    Hello { format: u32, device: String, projects: Vec<Offer> },
    Project { key: String, from: Option<String>, mark: String },
    Note(Box<Record>),
    Deleted(Gone),
    End { notes: usize, more: bool },
}

fn hash(value: &impl Serialize) -> String {
    let bytes = serde_json::to_vec(value).expect("plain data");
    Sha256::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect()
}

fn random(c: &Connection, bytes: i64) -> Result<String> {
    Ok(c.query_row("SELECT lower(hex(randomblob(?1)))", [bytes], |r| r.get(0))?)
}

fn is_hex(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_tagged(s: &str, tag: char) -> bool {
    s.strip_prefix(tag).is_some_and(|rest| is_hex(rest, 32))
}

fn next(c: &Connection, counter: &str) -> Result<i64> {
    Ok(c.query_row("INSERT INTO meta(k, v) VALUES (?1, 1) ON CONFLICT(k) DO UPDATE SET v = v + 1 RETURNING v", [counter], |r| r.get(0))?)
}

/// The logical birth of a note that links to `link`: later than every decision connected to it.
/// Clocks are compared only within one note or one group of decisions, so a false one from a peer
/// stays there.
fn birth(c: &Connection, link: Option<&str>) -> Result<i64> {
    let sql = "WITH RECURSIVE near(gid) AS (
            VALUES(?1)
            UNION SELECT n.link FROM near JOIN sync_note n ON n.gid = near.gid WHERE n.link IS NOT NULL
            UNION SELECT n.gid FROM near JOIN sync_note n ON n.link = near.gid)
        SELECT MIN(COALESCE(MAX(born), 0) + 1, ?2) FROM sync_note WHERE gid IN (SELECT gid FROM near)";
    Ok(c.prepare_cached(sql)?.query_row(params![link, MAX_CLOCK], |r| r.get(0))?)
}

fn device(c: &Connection) -> Result<String> {
    c.execute("INSERT OR IGNORE INTO meta(k, v) VALUES ('sync_device', 'd' || lower(hex(randomblob(16))))", [])?;
    Ok(c.query_row("SELECT v FROM meta WHERE k = 'sync_device'", [], |r| r.get(0))?)
}

// ---- versions -------------------------------------------------------------------------------

fn add_past(stamp: &mut Stamp, more: impl IntoIterator<Item = (i64, String)>) {
    let mut newest: BTreeMap<String, i64> = BTreeMap::new();
    for (clock, id) in stamp.past.drain(..).chain(more).filter(|(_, id)| *id != stamp.id) {
        let known = newest.entry(id).or_insert(clock);
        *known = clock.max(*known);
    }
    stamp.past = newest.into_iter().map(|(id, clock)| (clock, id)).collect();
    stamp.past.sort_unstable_by(|a, b| b.cmp(a));
    stamp.past.truncate(MAX_PAST);
}

/// The versions nothing replaced, best first.
fn merge(mut all: Vec<Version>) -> Vec<Version> {
    all.sort_by_cached_key(|v| std::cmp::Reverse((v.person, v.stamp.clock, v.stamp.device.clone(), v.stamp.id.clone(), hash(&v.body))));
    let mut kept: Vec<Version> = vec![];
    for v in all {
        match kept.iter_mut().find(|k| k.stamp.id == v.stamp.id) {
            Some(k) => add_past(&mut k.stamp, v.stamp.past),
            None => kept.push(v),
        }
    }
    let after = |a: &Version, b: &Version| a.stamp.past.iter().any(|(_, id)| *id == b.stamp.id);
    let mut live: Vec<Version> = (0..kept.len())
        .filter(|&i| {
            // Two versions can each list the other after a confirmation; then the rank decides.
            !(0..kept.len()).any(|j| j != i && after(&kept[j], &kept[i]) && (!after(&kept[i], &kept[j]) || j < i))
        })
        .map(|i| kept[i].clone())
        .collect();
    if live.is_empty() {
        live.extend(kept.into_iter().next());
    }
    // Two computers can arrive at one text apart from each other. Each stays a version of its own,
    // because a third may have replaced only one of them. The repeats are the first to go.
    let mut texts = BTreeSet::new();
    let (mut live, repeats): (Vec<_>, Vec<_>) = live.into_iter().partition(|v| texts.insert((v.body.text.clone(), v.body.reason.clone())));
    live.extend(repeats);
    live.truncate(1 + MAX_OTHERS);
    live
}

/// Hide local paths. Hiding one can leave the rest of another, so repeat until nothing changes:
/// every computer must get the same text from the shared one.
fn hide(text: &str) -> Result<String> {
    let mut text = query::strip_controls(text).into_owned();
    for _ in 0..20 {
        let mut next = crate::recall::hide_private_paths(&text);
        while next.contains("[path][path]") {
            next = next.replace("[path][path]", "[path]");
        }
        if next == text {
            return Ok(text);
        }
        text = next;
    }
    bail!("cannot hide the local paths in this text")
}

/// The form of a note's content that may leave or enter this store. An error means it may not.
fn tidy(b: Body) -> Result<Body> {
    ensure!(b.sources.len() <= memory::MAX_SOURCES, "too many sources");
    if !b.durable {
        let text = hide(&b.text)?;
        crate::redact::check_private(&text)?;
        ensure!(!text.trim().is_empty() && text.chars().count() <= 4000, "note text must contain 1 to 4000 characters");
        ensure!(b.reason.is_none() && b.error.is_none() && b.file.is_none() && b.sources.is_empty(), "a plain note has only text");
        return Ok(Body { text, fingerprint: None, ..b });
    }
    // Hiding a path can lengthen the text a little.
    let field = |s: &str, limit: usize| {
        let flat = query::one_line(s).split_whitespace().collect::<Vec<_>>().join(" ");
        memory::clean(&hide(&flat)?, limit * 2)
    };
    let error = b.error.as_deref().map(|s| field(s, 120)).transpose()?;
    memory::check_error_marker(error.as_deref())?;
    ensure!(b.fingerprint.as_deref().is_none_or(|f| is_hex(f, 64) && b.file.is_some()), "bad file fingerprint");
    let mut sources = Vec::with_capacity(b.sources.len());
    for s in b.sources {
        ensure!(["session", "commit", "file", "web", "issue", "tool"].contains(&s.kind.as_str()), "unknown source type");
        let date = s.date.as_bytes();
        let shaped =
            date.len() == 10 && date.iter().enumerate().all(|(i, b)| if i == 4 || i == 7 { *b == b'-' } else { b.is_ascii_digit() });
        ensure!(shaped, "bad source date");
        let reference = match (s.kind.as_str(), s.reference) {
            (_, None) | ("session", _) => None,
            ("file", Some(r)) => Some(memory::file_ref(&r)?),
            (_, Some(r)) => Some(memory::clean(&r, 160)?).filter(|r| hide(r).is_ok_and(|h| h == *r)),
        };
        sources.push(Proof { reference, ..s });
    }
    Ok(Body {
        durable: true,
        text: field(&b.text, memory::MAX_TEXT)?,
        reason: b.reason.as_deref().map(|s| field(s, memory::MAX_TEXT)).transpose()?,
        error,
        file: b.file.as_deref().map(memory::file_ref).transpose()?,
        fingerprint: b.fingerprint,
        sources,
    })
}

pub(crate) fn model_text(note: &Note) -> Result<String> {
    crate::redact::check_private(&note.text)?;
    Ok(content(note)?.1.text)
}

fn content(note: &Note) -> Result<(bool, Body)> {
    let person = note.person.context("unverified note")?;
    let sources = note
        .sources
        .iter()
        .map(|s| Proof {
            kind: s.kind.clone(),
            reference: s.reference.clone(),
            person: person && memory::is_person(&s.author),
            date: s.date.clone(),
        })
        .collect();
    let body = Body {
        durable: note.durable,
        text: note.text.clone(),
        reason: note.reason.clone(),
        error: note.error.clone(),
        file: note.file.clone(),
        fingerprint: note.fingerprint.clone().filter(|_| note.file.is_some()),
        sources,
    };
    Ok((person, tidy(body)?))
}

/// What makes a new version, and what only confirms the present one.
fn digest(person: bool, b: &Body) -> String {
    format!("{}.{}", hash(&(person, b.durable, &b.text, &b.reason, &b.error, &b.file)), hash(b))
}

/// The part of a digest that only a new version can change.
fn wording(digest: &str) -> &str {
    digest.split('.').next().unwrap_or_default()
}

fn written(v: &Version) -> String {
    wording(&digest(v.person, &v.body)).to_string()
}

/// Turn a note's stamp into that of its present content, which `before` was changed to here.
/// The other versions stay beside it, except those with the text it had or has now.
fn advance(state: &mut State, before: Option<&str>, digest: &str, device: &str, at: i64) {
    let State { top, others } = state;
    let last = others.iter().map(|v| v.stamp.clock).chain([top.clock]).max().unwrap_or(0);
    let edited = before.map(wording) != Some(wording(digest));
    let mut replaced: Vec<&Version> = vec![];
    if last >= MAX_CLOCK {
        // Only a false clock gets here. This version cannot rank above the others by its clock, so
        // it replaces them. What was replaced earlier moves down, to be forgotten first.
        replaced.extend(others.iter().filter(|v| v.stamp.clock >= MAX_CLOCK));
        top.past.iter_mut().for_each(|(clock, _)| *clock = (*clock - 1).max(1));
    }
    if edited {
        let texts = [before.map(wording), Some(wording(digest))];
        let same = |v: &&Version| [true, false].iter().any(|&p| texts.contains(&Some(wording(&self::digest(p, &v.body)))));
        replaced.extend(others.iter().filter(same));
    }
    let clock = (last + 1).min(MAX_CLOCK);
    let mut past: Vec<(i64, String)> = replaced.into_iter().map(|v| (v.stamp.clock, v.stamp.id.clone())).collect();
    if edited {
        past.push((top.clock, top.id.clone()));
        // A computer that replaced an earlier version with the same text must see that this one is
        // new. Yet copies of a store that hold the same edit give it the same id.
        top.id = hash(&(&top.id, wording(digest), clock, device, at))[..16].to_string();
    }
    top.clock = clock;
    top.device = device.to_string();
    add_past(top, past);
}

// ---- the record of each note ----------------------------------------------------------------

struct Row {
    gid: String,
    node: Option<i64>,
    space: i64,
    origin: String,
    born: i64,
    link: Option<String>,
    proposal: bool,
    person: bool,
    deleted: bool,
    state: Option<State>,
    seen: Option<String>,
    seq: Option<i64>,
    /// It came from a project that was off, and waits until the person turns sync on again here.
    held: bool,
}

const ROW: &str = "SELECT gid, node_id, space, origin, born, link, proposal, person, deleted, state, seen, seq, held FROM sync_note";

const UNSENT: &str = "SELECT gid, node_id, space, origin, born, link, proposal, person, deleted, state, seen, seq, held FROM sync_note
    WHERE space = ?1 AND seq > ?2 AND held = 0 AND (deleted = 1 OR node_id IS NOT NULL) ORDER BY seq";

fn row(r: &rusqlite::Row) -> rusqlite::Result<Row> {
    let state: Option<String> = r.get(9)?;
    Ok(Row {
        gid: r.get(0)?,
        node: r.get(1)?,
        space: r.get(2)?,
        origin: r.get(3)?,
        born: r.get(4)?,
        link: r.get(5)?,
        proposal: r.get(6)?,
        person: r.get(7)?,
        deleted: r.get(8)?,
        state: state.and_then(|s| serde_json::from_str(&s).ok()),
        seen: r.get(10)?,
        seq: r.get(11)?,
        held: r.get(12)?,
    })
}

fn by_node(c: &Connection, id: i64) -> Result<Option<Row>> {
    Ok(c.prepare_cached(&format!("{ROW} WHERE node_id = ?1"))?.query_row([id], row).optional()?)
}

fn by_gid(c: &Connection, gid: &str) -> Result<Option<Row>> {
    Ok(c.prepare_cached(&format!("{ROW} WHERE gid = ?1"))?.query_row([gid], row).optional()?)
}

fn gid_of(c: &Connection, id: Option<i64>) -> Result<Option<String>> {
    let Some(id) = id else { return Ok(None) };
    Ok(c.query_row("SELECT gid FROM sync_note WHERE node_id = ?1", [id], |r| r.get(0)).optional()?)
}

fn record(c: &Connection, gid: &str, id: i64, note: &Note, space: i64) -> Result<()> {
    let proposal = note.proposed_for.is_some();
    let link = gid_of(c, note.proposed_for.or(note.supersedes))?;
    c.execute(
        "INSERT OR IGNORE INTO sync_note(gid, node_id, space, origin, born, link, proposal, person) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            gid,
            id,
            space,
            device(c)?,
            birth(c, link.as_deref())?,
            link,
            proposal,
            note.person != Some(false)
        ],
    )?;
    Ok(())
}

/// Give a new note its lasting id.
pub(crate) fn born(c: &Connection, id: i64) -> Result<()> {
    let Some((pid, note)) = memory::load(c, id)? else { return Ok(()) };
    if note.scope == "machine" || gid_of(c, Some(id))?.is_some() {
        return Ok(());
    }
    if note.scope == "all" {
        return record(c, &random(c, 16)?, id, &note, ALL);
    }
    let gid = random(c, 16)?;
    record(c, &gid, id, &note, pid)?;
    // An older fox wrote it in another project and then moved it here.
    let moved = "UPDATE sync_note SET held = 1 WHERE gid = ?1 AND (?2 != ?3 OR EXISTS(
        SELECT 1 FROM node WHERE id = node_id AND key GLOB 'note:*' AND key NOT GLOB 'note:' || ?3 || ':*'))";
    c.execute(moved, params![gid, note.origin, pid])?;
    Ok(())
}

/// A key that no other store's project has. Without a birth time, the directory's identity is only
/// a device and file number.
fn project_key(c: &Connection, id: i64) -> Result<Option<String>> {
    let sql = "SELECT COALESCE(restore_key, CASE WHEN identity NOT LIKE '%:0' THEN identity END) FROM project WHERE id = ?1";
    Ok(c.query_row(sql, [id], |r| r.get(0)).optional()?.flatten())
}

/// The id of a note from an older store. A backup from before the upgrade gets the same one, so
/// it uses only what an edit leaves alone. A plain note and one a person typed have no evidence
/// that tells them apart after an edit, so theirs is left out.
fn lasting(salt: &str, id: i64, kind: &str, note: Option<&Note>) -> String {
    let first = note.filter(|n| n.person.is_some()).and_then(|n| n.sources.first());
    let evidence = first
        .filter(|s| s.session.is_some() || s.reference.is_some() || s.author != "person")
        .map(|s| (&s.kind, &s.reference, &s.session, &s.author, &s.date));
    hash(&(salt, id, kind, evidence))[..32].to_string()
}

/// Ids for the notes of an older store. They come from the note itself, so a backup from before
/// the upgrade gets the same ones.
pub(crate) fn upgrade(c: &Connection) -> Result<()> {
    c.execute_batch(SCHEMA)?;
    let mut stmt = c.prepare(
        "SELECT id, project_id, meta FROM node WHERE kind = 'memory' AND source = 'note' AND json_valid(meta)
         AND id NOT IN (SELECT node_id FROM sync_note WHERE node_id IS NOT NULL) ORDER BY id",
    )?;
    let notes: Vec<(i64, i64, String)> = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<rusqlite::Result<_>>()?;
    let mut replaced = vec![];
    for (id, pid, meta) in notes {
        let Ok(note) = memory::decode_note(&meta, pid) else { continue };
        if note.scope == "machine" {
            continue;
        }
        // The row number and kind repeat in unrelated stores. Only a project's own key tells the
        // stores apart. The project a note came from may be gone, then the one that took it counts.
        let salt = match project_key(c, note.origin)? {
            Some(key) => Some(key),
            None => project_key(c, pid)?,
        };
        let gid = salt.as_deref().map_or_else(|| random(c, 16), |salt| Ok(lasting(salt, id, &note.kind, Some(&note))))?;
        let space = if note.scope == "all" { ALL } else { pid };
        record(c, &gid, id, &note, space)?;
        if let Some(by) = note.superseded_by {
            replaced.push((gid, by, space, salt));
        }
    }
    for (gid, by, space, salt) in replaced {
        // Its replacement was deleted before notes had ids. Without a trace of that one, the old
        // decision would look active on another computer.
        if gid_of(c, Some(by))?.is_none() {
            let gone = salt.map_or_else(|| random(c, 16), |salt| Ok(lasting(&salt, by, "decision", None)))?;
            c.execute(
                "INSERT OR IGNORE INTO sync_note(gid, space, origin, born, link, proposal, person, deleted) VALUES (?1, ?2, ?3, ?4, ?5, 0, 1, 1)",
                params![gone, space, device(c)?, birth(c, Some(&gid))?, gid],
            )?;
        }
    }
    Ok(())
}

fn bury(c: &Connection, gid: &str) -> Result<()> {
    c.execute(
        "UPDATE sync_note SET node_id = NULL, deleted = 1, state = NULL, seen = NULL, seq = ?2 WHERE gid = ?1",
        params![gid, next(c, "sync_seq")?],
    )?;
    Ok(())
}

/// A person deleted the note: every computer drops it.
pub(crate) fn deleted(c: &Connection, id: i64) -> Result<()> {
    born(c, id)?;
    if let Some((_, note)) = memory::load(c, id)?
        && let Some(gid) = gid_of(c, Some(id))?
    {
        c.execute("UPDATE sync_note SET person = MAX(person, ?2) WHERE gid = ?1", params![gid, note.person != Some(false)])?;
        bury(c, &gid)?;
    }
    Ok(())
}

/// An older fox removed the note here by its limit; other computers keep theirs.
pub(crate) fn evicted(c: &Connection, id: i64) -> Result<()> {
    let Some(row) = by_node(c, id)? else { return Ok(()) };
    if row.state.is_none() && row.link.is_none() {
        c.execute("DELETE FROM sync_note WHERE gid = ?1", [row.gid])?;
        return Ok(());
    }
    let state = row.state.map(|s| serde_json::to_string(&State { others: vec![], ..s })).transpose()?;
    c.execute("UPDATE sync_note SET node_id = NULL, state = ?2, seen = NULL WHERE gid = ?1", params![row.gid, state])?;
    Ok(())
}

fn save_state(c: &Connection, gid: &str, id: i64, versions: &[Version]) -> Result<()> {
    let state = State { top: versions[0].stamp.clone(), others: versions[1..].to_vec() };
    c.execute(
        "UPDATE sync_note SET node_id = ?2, state = ?3, seen = ?4, person = ?5, seq = ?6 WHERE gid = ?1",
        params![
            gid,
            id,
            serde_json::to_string(&state)?,
            digest(versions[0].person, &versions[0].body),
            versions[0].person,
            next(c, "sync_seq")?
        ],
    )?;
    Ok(())
}

fn versions(state: &State, note: &Note, person: bool, body: Body) -> Vec<Version> {
    let first = Version { stamp: state.top.clone(), person, confirmed: note.confirmed_at, body, person_at: note.person_at.clone() };
    std::iter::once(first).chain(state.others.iter().cloned()).collect()
}

fn notes_in(c: &Connection, space: i64) -> Result<Vec<(i64, Note)>> {
    let mut stmt = c.prepare_cached(
        "SELECT id, project_id, meta FROM node WHERE kind = 'memory' AND source = 'note' AND json_valid(meta)
         AND project_id = CASE ?1 WHEN 0 THEN (SELECT id FROM project WHERE name = '~global') ELSE ?1 END ORDER BY id",
    )?;
    let rows: Vec<(i64, i64, String)> =
        stmt.query_map([space], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<rusqlite::Result<_>>()?;
    let scope = if space == ALL { "all" } else { "project" };
    Ok(rows
        .into_iter()
        .filter_map(|(id, pid, meta)| Some((id, memory::decode_note(&meta, pid).ok()?)))
        .filter(|(_, note)| note.scope == scope)
        .collect())
}

/// Record what changed since the last packet. The notes themselves are the source, so this also
/// covers writes of an older fox that does not know these tables.
fn refresh(c: &Connection, space: i64) -> Result<()> {
    let device = device(c)?;
    for (id, note) in notes_in(c, space)? {
        born(c, id)?;
        let Ok((person, body)) = content(&note) else { continue };
        let row = by_node(c, id)?.context("note without a record")?;
        if row.held {
            continue;
        }
        let digest = digest(person, &body);
        if row.seen.as_deref() == Some(&digest) && row.seq.is_some() {
            continue;
        }
        let state = match row.state {
            Some(state) if row.seen.as_deref() == Some(&digest) => state,
            Some(mut state) => {
                advance(&mut state, row.seen.as_deref(), &digest, &device, note.confirmed_at);
                state
            }
            None => {
                // Each edit adds a source. Of two copies made before the note was first shared,
                // the edited one is therefore the later. Equal copies get the same version.
                let clock = body.sources.len().max(1) as i64;
                let id = hash(&(&row.gid, wording(&digest)))[..16].to_string();
                State { top: Stamp { id, clock, device: device.clone(), past: vec![] }, others: vec![] }
            }
        };
        let id_here = state.top.id.clone();
        let present = versions(&state, &note, person, body);
        // The record must describe the text that is here, also if an older fox let an agent's text
        // take the place of a person's. The next packet settles that.
        let merged = Some(merge(present.clone())).filter(|m| m[0].stamp.id == id_here).unwrap_or(present);
        save_state(c, &row.gid, id, &merged)?;
    }
    let lost: Vec<(String, i64, bool)> = c
        .prepare_cached(
            "SELECT gid, node_id, person FROM sync_note WHERE space = ?1 AND node_id IS NOT NULL AND node_id NOT IN (SELECT id FROM node WHERE kind = 'memory')",
        )?
        .query_map([space], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (gid, id, person) in lost {
        // Removed by an older fox. Only agent notes are evicted, so a missing person's note was deleted.
        if person { bury(c, &gid)? } else { evicted(c, id)? }
    }
    let unsent: Vec<String> = c
        .prepare_cached("SELECT gid FROM sync_note WHERE space = ?1 AND deleted = 1 AND seq IS NULL AND held = 0")?
        .query_map([space], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for gid in unsent {
        bury(c, &gid)?;
    }
    Ok(())
}

/// Decide which decision is active from the links alone, so every computer agrees.
fn relink(c: &Connection, space: i64) -> Result<()> {
    let rows: Vec<Row> =
        c.prepare_cached(&format!("{ROW} WHERE space = ?1 ORDER BY gid"))?.query_map([space], row)?.collect::<rusqlite::Result<_>>()?;
    let at: HashMap<&str, usize> = rows.iter().enumerate().map(|(i, r)| (r.gid.as_str(), i)).collect();
    let parent: Vec<Option<usize>> = rows.iter().map(|r| r.link.as_deref().and_then(|l| at.get(l).copied())).collect();
    // An agent can only propose to replace a person's decision.
    let claims = |i: usize| parent[i].filter(|&p| !rows[i].proposal && (rows[i].person || !rows[p].person));
    // Only a dishonest peer links decisions in a circle. The oldest of them then replaces nothing.
    let mut circular = vec![false; rows.len()];
    let mut visited = vec![usize::MAX; rows.len()];
    for start in 0..rows.len() {
        let mut at = Some(start);
        while let Some(i) = at.filter(|&i| visited[i] == usize::MAX) {
            visited[i] = start;
            at = claims(i);
        }
        if let Some(first) = at.filter(|&i| visited[i] == start) {
            let circle = std::iter::successors(claims(first), |&i| claims(i).filter(|_| i != first));
            let oldest = circle.min_by_key(|&i| (rows[i].born, &rows[i].origin, &rows[i].gid)).unwrap_or(first);
            circular[oldest] = true;
        }
    }
    let replaces = |i: usize| claims(i).filter(|_| !circular[i]);
    let mut group: Vec<usize> = (0..rows.len()).collect();
    fn root(group: &mut [usize], mut i: usize) -> usize {
        while group[i] != i {
            group[i] = group[group[i]];
            i = group[i];
        }
        i
    }
    let mut children: Vec<Vec<usize>> = vec![vec![]; rows.len()];
    for i in 0..rows.len() {
        if let Some(p) = replaces(i) {
            children[p].push(i);
            let (a, b) = (root(&mut group, i), root(&mut group, p));
            group[a] = b;
        }
    }
    // How many decisions each one follows. It decides where false clocks leave the births equal.
    let mut depth = vec![0; rows.len()];
    let mut ready: Vec<usize> = (0..rows.len()).filter(|&i| replaces(i).is_none()).collect();
    while let Some(i) = ready.pop() {
        for &k in &children[i] {
            depth[k] = depth[i] + 1;
            ready.push(k);
        }
    }
    let rank = |&i: &usize| (rows[i].person, rows[i].born, depth[i], &rows[i].origin, &rows[i].gid);
    let mut winner: HashMap<usize, usize> = HashMap::new();
    for i in (0..rows.len()).filter(|&i| rows[i].node.is_some() && children[i].is_empty()) {
        let best = winner.entry(root(&mut group, i)).or_insert(i);
        if rank(&i) > rank(best) {
            *best = i;
        }
    }
    let here: BTreeSet<i64> = rows.iter().filter_map(|r| r.node).collect();
    for i in 0..rows.len() {
        let Some(id) = rows[i].node else { continue };
        let Some((_, note)) = memory::load(c, id)? else { continue };
        if note.kind != "decision" {
            continue;
        }
        let best = winner.get(&root(&mut group, i)).copied();
        let next = children[i].iter().copied().filter(|&k| rows[k].node.is_some()).max_by_key(|k| rank(k)).or(best).filter(|&k| k != i);
        let superseded_by = if !children[i].is_empty() || best != Some(i) {
            next.and_then(|k| rows[k].node).or(note.superseded_by.filter(|id| !here.contains(id))).or(Some(0))
        } else {
            None
        };
        let target = parent[i].and_then(|p| rows[p].node).or(note.supersedes).or(note.proposed_for);
        let proposes = rows[i].proposal || (parent[i].is_some() && replaces(i).is_none());
        let (supersedes, proposed_for) = match (circular[i], proposes) {
            (true, _) => (None, None),
            (_, true) => (None, target.or(Some(0))),
            _ => (target, None),
        };
        if (superseded_by, supersedes, proposed_for) != (note.superseded_by, note.supersedes, note.proposed_for) {
            c.execute(
                "UPDATE node SET meta = json_set(meta, '$.superseded_by', ?2, '$.supersedes', ?3, '$.proposed_for', ?4) WHERE id = ?1",
                params![id, superseded_by, supersedes, proposed_for],
            )?;
        }
    }
    Ok(())
}

/// The versions of note `id` that lost to its present text: who wrote each, its text and reason.
pub(crate) fn others(c: &Connection, id: i64) -> Result<Vec<(String, String, Option<String>)>> {
    let Some(state) = by_node(c, id)?.and_then(|r| r.state) else { return Ok(vec![]) };
    let Some((_, note)) = memory::load(c, id)? else { return Ok(vec![]) };
    let mut texts: BTreeSet<_> = content(&note).into_iter().map(|(_, b)| (b.text, b.reason)).collect();
    let author = |v: &Version| match &v.person_at {
        Some(computer) => memory::person_at(computer),
        None => if v.person { "person" } else { "agent" }.into(),
    };
    let others = state.others.into_iter().map(|v| (author(&v), v.body.text, v.body.reason));
    Ok(others.filter(|(_, text, reason)| texts.insert((text.clone(), reason.clone()))).collect())
}

// ---- projects -------------------------------------------------------------------------------

struct Space {
    id: i64,
    keys: Vec<String>,
    label: String,
}

fn spaces(c: &Connection) -> Result<Vec<Space>> {
    let mut stmt = c.prepare_cached("SELECT space, keys, label FROM sync_space WHERE enabled = 1 ORDER BY space")?;
    let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get::<_, String>(1)?, r.get(2)?)))?;
    rows.map(|r| {
        let (id, keys, label) = r?;
        Ok(Space { id, keys: serde_json::from_str(&keys)?, label })
    })
    .collect()
}

/// Which of this computer's projects goes with which of the peer's, and the key they share. A
/// project has one partner at most, and both computers choose the same pairs.
fn pairs(spaces: &[Space], offers: &[Offer]) -> Vec<(usize, usize, String)> {
    let mut edges = vec![];
    for (i, s) in spaces.iter().enumerate() {
        for key in &s.keys {
            edges.extend(offers.iter().position(|o| o.keys.contains(key)).map(|j| (key, i, j)));
        }
    }
    edges.sort_unstable();
    let mut pairs: Vec<(usize, usize, String)> = vec![];
    for (key, i, j) in edges {
        if pairs.iter().all(|p| p.0 != i && p.1 != j) {
            pairs.push((i, j, key.clone()));
        }
    }
    pairs
}

/// Move records of one project into another. The next packet sends them again from there, and
/// peers send again what was refused while the note was still elsewhere here.
fn take_over(c: &Connection, from: i64, to: i64, which: &str, gone: bool) -> Result<()> {
    c.execute(
        &format!(
            "UPDATE sync_note SET space = ?2, seq = NULL,
                held = held OR NOT EXISTS(SELECT 1 FROM sync_space WHERE space = ?1 AND enabled = 1) WHERE space = ?1 AND ({which})"
        ),
        params![from, to, gone],
    )?;
    c.execute("UPDATE sync_cursor SET have = NULL WHERE space = ?1", [to])?;
    Ok(())
}

/// Follow what an older fox did to projects without knowing these tables.
fn settle(c: &Connection) -> Result<()> {
    let moves: Vec<(i64, i64)> = c
        .prepare_cached("SELECT DISTINCT s.space, n.project_id FROM sync_note s JOIN node n ON n.id = s.node_id WHERE s.space != 0 AND n.project_id != s.space")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (from, to) in moves {
        let gone = project::by_id(c, from).is_none();
        let rows = "(?3 AND node_id IS NULL) OR node_id IN (SELECT id FROM node WHERE project_id = ?2)";
        take_over(c, from, to, rows, gone)?;
    }
    for table in ["sync_space", "sync_cursor", "sync_mark"] {
        c.execute(&format!("DELETE FROM {table} WHERE space != 0 AND space NOT IN (SELECT id FROM project)"), [])?;
    }
    Ok(())
}

/// `host/path` of a remote without its scheme, login and port. None for a local path.
fn remote_name(url: &str) -> Option<String> {
    let url = url.trim();
    let rest = match url.split_once("://") {
        Some((scheme, _)) if scheme.eq_ignore_ascii_case("file") => return None,
        Some((_, rest)) => rest.to_string(),
        None => {
            let (host, path) = url.split_once(':').filter(|(host, _)| host.len() > 1 && !host.contains(['/', '\\']))?;
            format!("{host}/{path}")
        }
    };
    let (host, path) = rest.split_once('/')?;
    let host = host.rsplit('@').next()?;
    let host = host.rsplit_once(':').filter(|(_, port)| port.bytes().all(|b| b.is_ascii_digit())).map_or(host, |x| x.0);
    let path = path.split(['?', '#']).next()?.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    (!host.is_empty() && !path.is_empty()).then(|| format!("{}/{path}", host.to_lowercase()))
}

/// The repository's key on every computer, and its remote's own name.
fn identity(root: &Path) -> (Option<String>, Option<String>) {
    let git = |args: &[&str]| crate::docref::git(root, args).map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    let url = git(&["config", "--get", "remote.origin.url"]).or_else(|| {
        let remotes = git(&["remote"])?;
        (remotes.lines().count() == 1).then(|| git(&["config", "--get", &format!("remote.{remotes}.url")]))?
    });
    let remote = url.as_deref().and_then(remote_name);
    let label = remote.as_deref().and_then(|r| r.rsplit('/').next()).map(str::to_string);
    if git(&["rev-parse", "--is-shallow-repository"]).as_deref() != Some("false") {
        return (None, label);
    }
    let first = git(&["rev-list", "--first-parent", "--max-parents=0", "HEAD"]);
    (first.map(|first| format!("k{}", &hash(&(first, remote))[..32])), label)
}

fn unused(c: &Connection, keys: &[String], space: i64) -> Result<()> {
    if let Some(other) = spaces(c)?.iter().find(|s| s.id != space && s.keys.iter().any(|k| keys.contains(k))) {
        bail!("this repository already syncs here as project {}; turn that off first", other.label);
    }
    Ok(())
}

fn set(c: &Connection, p: Option<&Project>, on: bool) -> Result<String> {
    let id = p.map_or(ALL, |p| p.id);
    let (key, label) = match p {
        None => (Some(ALL_KEY.to_string()), Some(ALL_KEY.to_string())),
        Some(p) if on => identity(&p.root),
        Some(_) => (None, None),
    };
    let tx = Transaction::new_unchecked(c, TransactionBehavior::Immediate)?;
    settle(&tx)?;
    let old: Option<(bool, String)> =
        tx.query_row("SELECT enabled, keys FROM sync_space WHERE space = ?1", [id], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
    let shown = p.map_or("notes for all projects", |p| &p.name);
    if !on {
        tx.execute("UPDATE sync_space SET enabled = 0 WHERE space = ?1", [id])?;
        tx.commit()?;
        return Ok(format!("memory sync off for {shown}\n"));
    }
    let known = key.is_some();
    let (was_on, mut keys) = old.map_or((false, vec![]), |(on, keys)| (on, serde_json::from_str::<Vec<String>>(&keys).unwrap_or_default()));
    let own = match key.or_else(|| keys.first().cloned()) {
        Some(key) => key,
        None => format!("k{}", random(&tx, 16)?),
    };
    if was_on {
        keys.retain(|k| *k != own);
    } else {
        keys.clear();
    }
    keys.insert(0, own);
    ensure!(
        keys.len() <= MAX_KEYS,
        "the repository changed and this project already has {MAX_KEYS} keys; turn sync off and on to forget the mapped ones"
    );
    unused(&tx, &keys, id)?;
    let label = label.unwrap_or_else(|| p.map_or(String::new(), |p| p.name.clone()));
    let label = memory::clean(&label, 80).unwrap_or_else(|_| "unnamed".into());
    tx.execute(
        "INSERT INTO sync_space(space, enabled, keys, label) VALUES (?1, 1, ?2, ?3)
         ON CONFLICT(space) DO UPDATE SET enabled = 1, keys = excluded.keys, label = excluded.label",
        params![id, serde_json::to_string(&keys)?, label],
    )?;
    let released = tx.execute("UPDATE sync_note SET held = 0, seq = NULL WHERE space = ?1 AND held = 1", [id])?;
    if released > 0 {
        // What peers sent about these notes was skipped.
        tx.execute("UPDATE sync_cursor SET have = NULL WHERE space = ?1", [id])?;
    }
    tx.commit()?;
    let note = if known {
        ""
    } else {
        "This project has no full Git history to recognize it by. On the other computer, connect it with fox mem sync map KEY.\n"
    };
    Ok(format!("memory sync on for {shown}\n{note}"))
}

fn map(c: &Connection, key: &str, p: &Project) -> Result<String> {
    ensure!(is_tagged(key, 'k'), "expected a project key from fox mem sync status");
    let tx = Transaction::new_unchecked(c, TransactionBehavior::Immediate)?;
    settle(&tx)?;
    let mut space = spaces(&tx)?.into_iter().find(|s| s.id == p.id).context("turn sync on for this project first")?;
    unused(&tx, &[key.to_string()], p.id)?;
    if !space.keys.iter().any(|k| k == key) {
        ensure!(space.keys.len() < MAX_KEYS, "this project already has {MAX_KEYS} keys");
        space.keys.push(key.into());
    }
    for (peer, _) in peers(&tx)? {
        let offers = offers(&tx, &peer)?;
        let same: Vec<String> =
            offers.iter().filter(|o| o.keys.iter().any(|k| space.keys.contains(k))).map(|o| memory::quote(&o.label)).collect();
        ensure!(same.len() < 2, "this would join two projects of {peer} ({}); a project here goes with one there", same.join(", "));
    }
    tx.execute("UPDATE sync_space SET keys = ?2 WHERE space = ?1", params![p.id, serde_json::to_string(&space.keys)?])?;
    tx.commit()?;
    Ok(format!("mapped {key} to {}\n", p.name))
}

/// A project merges into another.
pub(crate) fn move_project(c: &Connection, from: i64, to: i64) -> Result<()> {
    take_over(c, from, to, "?3", true)?;
    for table in ["sync_space", "sync_cursor", "sync_mark"] {
        c.execute(&format!("DELETE FROM {table} WHERE space = ?1"), [from])?;
    }
    Ok(())
}

// ---- packets --------------------------------------------------------------------------------

fn cursor(c: &Connection, peer: &str, space: i64, side: &str) -> Result<Option<String>> {
    let sql = format!("SELECT {side} FROM sync_cursor WHERE peer = ?1 AND space = ?2");
    Ok(c.query_row(&sql, params![peer, space], |r| r.get(0)).optional()?.flatten())
}

fn set_cursor(c: &Connection, peer: &str, space: i64, side: &str, token: Option<&str>) -> Result<()> {
    c.execute(
        &format!("INSERT INTO sync_cursor(peer, space, {side}) VALUES (?1, ?2, ?3) ON CONFLICT(peer, space) DO UPDATE SET {side} = excluded.{side}"),
        params![peer, space, token],
    )?;
    Ok(())
}

fn token(s: &str) -> Option<(&str, i64)> {
    let (mark, seq) = s.split_once('.')?;
    let plain = !seq.is_empty() && seq.len() <= 18 && seq.bytes().all(|b| b.is_ascii_digit());
    (is_tagged(mark, 'm') && plain).then(|| Some((mark, seq.parse().ok()?)))?
}

/// Where a token says the peer is. A store restored from a backup does not know the marks it gave
/// out later, so it starts again instead of skipping what it wrote since.
fn resume(c: &Connection, space: i64, ack: Option<String>) -> Result<(Option<String>, i64)> {
    if let Some(ack) = ack
        && let Some((mark, seq)) = token(&ack)
        && c.query_row(
            "SELECT EXISTS(SELECT 1 FROM sync_mark WHERE id = ?1 AND space = ?2 AND seq >= ?3)",
            params![mark, space, seq],
            |r| r.get(0),
        )?
    {
        return Ok((Some(ack), seq));
    }
    Ok((None, 0))
}

fn peers(c: &Connection) -> Result<Vec<(String, i64)>> {
    let mut stmt = c.prepare_cached("SELECT peer, at FROM sync_peer ORDER BY peer")?;
    Ok(stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?)
}

fn offers(c: &Connection, peer: &str) -> Result<Vec<Offer>> {
    let json: Option<String> = c.query_row("SELECT offers FROM sync_peer WHERE peer = ?1", [peer], |r| r.get(0)).optional()?;
    Ok(json.map_or(Ok(vec![]), |j| serde_json::from_str(&j))?)
}

fn outgoing(c: &Connection, row: Row) -> Result<Option<Line>> {
    let seq = row.seq.context("record without a position")?;
    let Row { gid: id, origin, born, link, proposal, person, .. } = row;
    if row.deleted {
        return Ok(Some(Line::Deleted(Gone { id, seq, origin, born, link, proposal, person })));
    }
    let (Some(node), Some(state)) = (row.node, row.state) else { return Ok(None) };
    let Some((_, note)) = memory::load(c, node)? else { return Ok(None) };
    let Ok((person, body)) = content(&note) else { return Ok(None) };
    let mut versions = versions(&state, &note, person, body);
    versions.retain(|v| v.stamp.id == state.top.id || tidy(v.body.clone()).is_ok_and(|b| b == v.body));
    versions.iter_mut().for_each(|v| v.person_at = None);
    let (kind, external) = (note.kind, note.external);
    Ok(Some(Line::Note(Box::new(Record { id, seq, origin, born, link, proposal, kind, external, versions }))))
}

pub(crate) fn changes(c: &Connection, peer: &str, max: usize) -> Result<String> {
    check_peer(peer)?;
    let tx = Transaction::new_unchecked(c, TransactionBehavior::Immediate)?;
    settle(&tx)?;
    let spaces = spaces(&tx)?;
    let mut hello = vec![];
    for s in &spaces {
        refresh(&tx, s.id)?;
        relink(&tx, s.id)?;
        hello.push(Offer { keys: s.keys.clone(), label: s.label.clone(), have: cursor(&tx, peer, s.id, "have")? });
    }
    let mut out = serde_json::to_string(&Line::Hello { format: FORMAT, device: device(&tx)?, projects: hello })? + "\n";
    let theirs = offers(&tx, peer)?;
    let (mut notes, mut bytes, mut more) = (0, 0, false);
    for (i, _, key) in pairs(&spaces, &theirs) {
        let s = &spaces[i];
        let (from, after) = resume(&tx, s.id, cursor(&tx, peer, s.id, "ack")?)?;
        let mut stmt = tx.prepare_cached(UNSENT)?;
        let mut rows = stmt.query(params![s.id, after])?;
        let (mut lines, mut last) = (String::new(), after);
        while let Some(r) = rows.next()? {
            let r = row(r)?;
            let seq = r.seq.unwrap_or(0);
            let Some(line) = outgoing(&tx, r)? else { continue };
            let line = serde_json::to_string(&line)?;
            if line.len() >= MAX_LINE {
                continue;
            }
            if notes == max || bytes + line.len() > PAGE_BYTES {
                more = true;
                break;
            }
            notes += 1;
            bytes += line.len();
            last = seq;
            lines.push_str(&line);
            lines.push('\n');
        }
        if !lines.is_empty() {
            let mark = format!("m{}", random(&tx, 16)?);
            tx.execute("INSERT INTO sync_mark(id, space, seq) VALUES (?1, ?2, ?3)", params![mark, s.id, last])?;
            out += &(serde_json::to_string(&Line::Project { key, from, mark })? + "\n" + &lines);
        }
        if more {
            break;
        }
    }
    tx.execute("DELETE FROM sync_mark WHERE n <= (SELECT MAX(n) FROM sync_mark) - ?1", [MAX_MARKS])?;
    out += &(serde_json::to_string(&Line::End { notes, more })? + "\n");
    tx.commit()?;
    Ok(out)
}

/// Does this computer have notes that peer lacks?
fn pending(c: &Connection, peer: &str, spaces: &[Space], offers: &[Offer]) -> Result<bool> {
    for s in pairs(spaces, offers).into_iter().map(|p| &spaces[p.0]) {
        let (_, after) = resume(c, s.id, cursor(c, peer, s.id, "ack")?)?;
        let mut stmt = c.prepare_cached(UNSENT)?;
        let mut rows = stmt.query(params![s.id, after])?;
        while let Some(r) = rows.next()? {
            if outgoing(c, row(r)?)?.is_some() {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn check_peer(peer: &str) -> Result<()> {
    let plain = peer.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'));
    ensure!((1..=100).contains(&peer.len()) && plain, "a peer id has 1 to 100 letters, digits or -_.:");
    Ok(())
}

/// Read a packet's complete lines. A last line without its newline was cut off in transit.
fn parse(input: &[u8]) -> Result<Vec<Line>> {
    ensure!(input.len() <= MAX_PACKET, "packet is larger than {MAX_PACKET} bytes");
    let end = input.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
    let mut lines = vec![];
    let mut notes = 0;
    for (i, raw) in input[..end].split_inclusive(|&b| b == b'\n').enumerate() {
        ensure!(raw.len() <= MAX_LINE, "packet line {} is too long", i + 1);
        let line: Line = serde_json::from_slice(raw).map_err(|_| anyhow::anyhow!("packet line {} is not valid", i + 1))?;
        ensure!(!matches!(lines.last(), Some(Line::End { .. })), "packet goes on after its end");
        match &line {
            Line::Hello { format, device, projects } => {
                ensure!(i == 0, "packet has a second start");
                ensure!(*format == FORMAT, "packet format {format} needs another fox version");
                ensure!(is_tagged(device, 'd') && projects.len() <= MAX_OFFERS, "packet start is not valid");
                for o in projects {
                    let keys = !o.keys.is_empty() && o.keys.len() <= MAX_KEYS && o.keys.iter().all(|k| k == ALL_KEY || is_tagged(k, 'k'));
                    let label = o.label.chars().count() <= 80;
                    ensure!(keys && label && o.have.as_deref().is_none_or(|t| token(t).is_some()), "packet start is not valid");
                }
            }
            Line::Project { key, from, mark } => {
                let known = key == ALL_KEY || is_tagged(key, 'k');
                ensure!(known && is_tagged(mark, 'm') && from.as_deref().is_none_or(|t| token(t).is_some()), "packet project is not valid");
            }
            Line::Note(_) | Line::Deleted(_) => notes += 1,
            Line::End { notes: n, .. } => ensure!(*n == notes, "packet lost {} notes", n.abs_diff(notes)),
        }
        ensure!(i > 0 || matches!(line, Line::Hello { .. }), "packet has no start");
        ensure!(notes <= MAX_NOTES, "packet has more than {MAX_NOTES} notes");
        lines.push(line);
    }
    ensure!(!lines.is_empty(), "packet is empty");
    Ok(lines)
}

fn check_birth(id: &str, origin: &str, born: i64, link: Option<&str>, proposal: bool) -> Result<()> {
    ensure!(is_hex(id, 32) && is_tagged(origin, 'd') && (1..=MAX_CLOCK).contains(&born), "bad note id");
    ensure!(link.is_none_or(|l| is_hex(l, 32) && l != id) && (link.is_some() || !proposal), "bad link");
    Ok(())
}

/// Everything about a received note that does not depend on this store.
fn check(mut r: Record, space: i64) -> Result<Record> {
    check_birth(&r.id, &r.origin, r.born, r.link.as_deref(), r.proposal)?;
    ensure!(["preference", "fact", "decision", "failed", "how-to"].contains(&r.kind.as_str()), "unknown note kind");
    ensure!(r.link.is_none() || r.kind == "decision", "only a decision replaces another");
    ensure!((1..=1 + MAX_OTHERS).contains(&r.versions.len()), "bad version count");
    for v in &mut r.versions {
        let s = &mut v.stamp;
        let past = s.past.len() <= MAX_PAST && s.past.iter().all(|(clock, id)| (1..=MAX_CLOCK).contains(clock) && is_hex(id, 16));
        ensure!(is_hex(&s.id, 16) && is_tagged(&s.device, 'd') && (1..=MAX_CLOCK).contains(&s.clock) && past, "bad version");
        ensure!(v.person || space != ALL, "agents can save only to project scope");
        ensure!(v.person || v.body.sources.iter().all(|p| !p.person), "an agent's note names a person as its source");
        ensure!(v.body.durable || (!v.person && r.kind == "fact"), "bad plain note");
        ensure!(r.kind != "decision" || v.body.reason.is_some(), "a decision needs its reason");
        ensure!(v.confirmed >= 0, "bad date");
        ensure!(v.person_at.is_none(), "bad version");
        r.external |= v.body.sources.first().is_some_and(|p| matches!(p.kind.as_str(), "web" | "issue" | "tool"));
        v.body = tidy(v.body.clone())?;
    }
    ensure!(!r.external || r.link.is_none(), "outside evidence cannot replace a decision");
    r.versions = merge(r.versions);
    Ok(r)
}

fn to_note(old: Option<Note>, (kind, external): (&str, bool), v: &Version, p: Option<&Project>, sender: &str) -> Note {
    let name = p.map_or(String::new(), |p| p.name.clone());
    let mut kept: Vec<Option<&Source>> = old.iter().flat_map(|n| &n.sources).map(Some).collect();
    let sources = v
        .body
        .sources
        .iter()
        .enumerate()
        .map(|(i, s)| {
            // This computer's own entries keep the session and name they were saved with. An edit on
            // another computer keeps the first entry only, so of a person's others none is from here.
            let own = kept.iter_mut().find(|k| {
                let Some(k) = k.filter(|_| i == 0 || !s.person || v.person_at.is_none()) else { return false };
                let reference = k.reference.as_deref().filter(|_| k.kind != "session");
                k.kind == s.kind
                    && k.date == s.date
                    && memory::is_person(&k.author) == s.person
                    && (reference == s.reference.as_deref() || s.reference.is_none())
            });
            own.and_then(Option::take).cloned().unwrap_or_else(|| Source {
                kind: s.kind.clone(),
                reference: s.reference.clone(),
                session: None,
                author: if s.person { memory::person_at(sender) } else { "agent".into() },
                date: s.date.clone(),
                project: name.clone(),
            })
        })
        .collect();
    let mut b = v.body.clone();
    // The shared form hides local paths. Where nothing else changed, this computer keeps its own.
    if let Some(old) = &old
        && let Ok((_, shared)) = content(old)
    {
        if b.text == shared.text {
            b.text.clone_from(&old.text);
        }
        if b.reason == shared.reason {
            b.reason.clone_from(&old.reason);
        }
        if b.error == shared.error {
            b.error.clone_from(&old.error);
        }
    }
    Note {
        durable: b.durable,
        text: b.text,
        kind: kind.into(),
        scope: if p.is_some() { "project" } else { "all" }.into(),
        project: old.as_ref().map_or(name, |n| n.project.clone()),
        origin: old.as_ref().map_or(p.map_or(0, |p| p.id), |n| n.origin),
        reason: b.reason,
        sources,
        file: b.file,
        fingerprint: b.fingerprint,
        error: b.error,
        supersedes: old.as_ref().and_then(|n| n.supersedes),
        superseded_by: old.as_ref().and_then(|n| n.superseded_by),
        external,
        // Only used to age notes out of the brief; another clock must not keep one there.
        confirmed_at: v.confirmed.min(db::now()),
        used_at: old.as_ref().and_then(|n| n.used_at),
        person: Some(v.person),
        person_at: v.person_at.clone(),
        proposed_for: old.as_ref().and_then(|n| n.proposed_for),
        // Each computer has its own archive. What a person wrote never lies there.
        archived: old.as_ref().and_then(|n| n.archived).filter(|_| !v.person),
    }
}

struct Birth<'a> {
    origin: &'a str,
    born: i64,
    link: Option<&'a str>,
    proposal: bool,
    person: bool,
}

/// Merge what a note keeps for good, even after its deletion. Copies of one store can differ in
/// it: each stamped the birth, and one may have deleted the linked decision before notes had
/// ids. Returns whether something changed.
fn join(c: &Connection, row: &Row, b: &Birth) -> Result<bool> {
    let (born, origin) = (b.born, b.origin).min((row.born, row.origin.as_str()));
    let links = [(row.link.as_deref(), row.proposal), (b.link, b.proposal)];
    let link = links.into_iter().filter_map(|(link, proposal)| Some((link?, !proposal))).min();
    let (link, proposal) = link.map_or((None, false), |(link, replaces)| (Some(link), !replaces));
    let person = b.person || row.person;
    let same = (born, origin, link, proposal, person) == (row.born, row.origin.as_str(), row.link.as_deref(), row.proposal, row.person);
    if !same {
        c.execute(
            "UPDATE sync_note SET born = ?2, origin = ?3, link = ?4, proposal = ?5, person = ?6, seq = ?7 WHERE gid = ?1",
            params![row.gid, born, origin, link, proposal, person, next(c, "sync_seq")?],
        )?;
    }
    Ok(!same)
}

enum Put {
    Added,
    Updated,
    Deleted,
    Unchanged,
    /// Its project here has not taken it over yet.
    Skipped,
    Refused(&'static str),
}

fn put(c: &Connection, mut r: Record, space: i64, p: Option<&Project>, name: &str) -> Result<Put> {
    for v in r.versions.iter_mut().filter(|v| v.person) {
        v.person_at = Some(name.into());
    }
    let form = (r.kind.as_str(), r.external);
    let top = &r.versions[0];
    let Some(row) = by_gid(c, &r.id)? else {
        if full(c, space)? {
            return Ok(Put::Refused("this project already holds the most notes sync allows"));
        }
        let pid = p.map_or_else(|| project::global(c).map(|g| g.id), |p| Ok(p.id))?;
        let id = memory::insert(c, pid, &r.id, &to_note(None, form, top, p, name))?;
        c.execute(
            "INSERT INTO sync_note(gid, node_id, space, origin, born, link, proposal, person) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![r.id, id, space, r.origin, r.born, r.link, r.proposal, top.person],
        )?;
        save_state(c, &r.id, id, &r.versions)?;
        return Ok(Put::Added);
    };
    if row.space != space {
        return Ok(Put::Refused("the note belongs to another project here"));
    }
    if row.held {
        return Ok(Put::Skipped);
    }
    let birth = Birth { origin: &r.origin, born: r.born, link: r.link.as_deref(), proposal: r.proposal, person: top.person };
    if row.deleted {
        join(c, &row, &birth)?;
        return Ok(Put::Unchanged);
    }
    let Some(node) = row.node else {
        // An older fox removed it here by its limit. If it is an old one, the archive takes it.
        let pid = p.map_or_else(|| project::global(c).map(|g| g.id), |p| Ok(p.id))?;
        join(c, &by_gid(c, &r.id)?.context("note without a record")?, &birth)?;
        let id = memory::insert(c, pid, &r.id, &to_note(None, form, top, p, name))?;
        save_state(c, &r.id, id, &r.versions)?;
        return Ok(Put::Added);
    };
    let (_, note) = memory::load(c, node)?.context("note without its row")?;
    let (Some(state), Ok((person, body))) = (&row.state, content(&note)) else {
        return Ok(Put::Refused("this computer's copy cannot be shared"));
    };
    if (note.kind.as_str(), note.external) != form {
        return Ok(Put::Refused("the note's kind changed"));
    }
    let ours = versions(state, &note, person, body);
    let forged = |v: &Version| {
        let same = ours.iter().find(|o| o.stamp.id == v.stamp.id);
        same.is_some_and(|o| written(o) != written(v))
    };
    if r.versions.iter().any(forged) {
        return Ok(Put::Refused("a version changed its content or author"));
    }
    join(c, &row, &birth)?;
    let mut merged = merge(ours.iter().cloned().chain(r.versions.iter().cloned()).collect());
    // A later confirmation there does not change who wrote a version that is already here.
    for v in &mut merged {
        if let Some(known) = ours.iter().find(|o| o.stamp.id == v.stamp.id) {
            v.person_at.clone_from(&known.person_at);
        }
    }
    if merged.len() == ours.len() && merged.iter().zip(&ours).all(|(a, b)| a.stamp == b.stamp && a.body == b.body) {
        return Ok(Put::Unchanged);
    }
    if (merged[0].person, &merged[0].person_at, &merged[0].body) != (ours[0].person, &ours[0].person_at, &ours[0].body) {
        let edited = written(&merged[0]) != written(&ours[0]);
        memory::overwrite(c, node, &to_note(Some(note), form, &merged[0], p, name), edited)?;
    }
    save_state(c, &r.id, node, &merged)?;
    Ok(Put::Updated)
}

fn full(c: &Connection, space: i64) -> Result<bool> {
    Ok(c.query_row("SELECT COUNT(*) >= ?2 FROM sync_note WHERE space = ?1", [space, MAX_SPACE_ROWS], |r| r.get(0))?)
}

fn put_deleted(c: &Connection, g: &Gone, space: i64) -> Result<Put> {
    let Some(row) = by_gid(c, &g.id)? else {
        if full(c, space)? {
            return Ok(Put::Refused("this project already holds the most notes sync allows"));
        }
        c.execute(
            "INSERT INTO sync_note(gid, space, origin, born, link, proposal, person, deleted) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 1)",
            params![g.id, space, g.origin, g.born, g.link, g.proposal, g.person],
        )?;
        bury(c, &g.id)?;
        return Ok(Put::Deleted);
    };
    if row.space != space {
        return Ok(Put::Refused("the note belongs to another project here"));
    }
    if row.held {
        return Ok(Put::Skipped);
    }
    join(c, &row, &Birth { origin: &g.origin, born: g.born, link: g.link.as_deref(), proposal: g.proposal, person: g.person })?;
    if row.deleted {
        return Ok(Put::Unchanged);
    }
    if let Some(id) = row.node {
        memory::remove(c, id)?;
    }
    bury(c, &g.id)?;
    Ok(Put::Deleted)
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

#[derive(Default, Serialize)]
struct Applied {
    added: usize,
    updated: usize,
    deleted: usize,
    unchanged: usize,
    /// Notes of projects that are not on here, or where saving is off.
    skipped: usize,
    refused: usize,
    /// Older agent notes of this computer that moved to its archive.
    #[serde(skip_serializing_if = "is_zero")]
    archived: usize,
    reasons: BTreeSet<String>,
    /// The peer's projects that match none here.
    waiting: Vec<Waiting>,
    /// The whole packet arrived.
    complete: bool,
    /// The peer has more to send.
    more: bool,
    cursor: BTreeMap<String, String>,
    /// This exchange moved something and there is more to do: run another round.
    again: bool,
    /// Another process still reads the store; the next command finishes erasing removed text.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    cleanup_pending: bool,
}

#[derive(Serialize)]
struct Waiting {
    key: String,
    label: String,
}

fn waiting(paired: &[(usize, usize, String)], offers: &[Offer]) -> Vec<Waiting> {
    offers
        .iter()
        .enumerate()
        .filter(|(j, _)| paired.iter().all(|p| p.1 != *j))
        .map(|(_, o)| Waiting { key: o.keys[0].clone(), label: query::one_line(&o.label).into_owned() })
        .collect()
}

struct Section {
    space: usize,
    key: String,
    mark: String,
    last: i64,
    start: i64,
    /// It starts where this computer stopped, so nothing before it is missing.
    joined: bool,
}

pub(crate) fn apply(c: &Connection, peer: &str, name: Option<&str>, input: &[u8]) -> Result<String> {
    check_peer(peer)?;
    let name = name.and_then(|name| memory::clean(name, 100).ok()).unwrap_or_else(|| peer.into());
    let lines = parse(input)?;
    let cfg = config::get();
    let tx = Transaction::new_unchecked(c, TransactionBehavior::Immediate)?;
    db::sync_ranges_tx(&tx)?;
    settle(&tx)?;
    let spaces = spaces(&tx)?;
    let mut projects = vec![];
    let mut open = vec![];
    for s in &spaces {
        let p = if s.id == ALL { None } else { Some(project::by_id(&tx, s.id).context("unknown project")?) };
        open.push(memory::capturing(cfg, &tx, p.as_ref()));
        projects.push(p);
        refresh(&tx, s.id)?;
    }
    let mut done = Applied::default();
    let mut section: Option<Section> = None;
    let mut erase = false;
    let mut moved = false;
    let mut theirs = offers(&tx, peer)?;
    let mut paired = pairs(&spaces, &theirs);
    let close = |tx: &Connection, section: Option<Section>, done: &mut Applied| -> Result<()> {
        if let Some(s) = section.filter(|s| s.joined && s.last > s.start) {
            let token = format!("{}.{}", s.mark, s.last);
            set_cursor(tx, peer, spaces[s.space].id, "have", Some(&token))?;
            done.cursor.insert(s.key, token);
        }
        Ok(())
    };
    for line in lines {
        let (seq, result) = match line {
            Line::Hello { projects: offers, .. } => {
                tx.execute(
                    "INSERT INTO sync_peer(peer, offers, at) VALUES (?1, ?2, ?3) ON CONFLICT(peer) DO UPDATE SET offers = excluded.offers, at = excluded.at",
                    params![peer, serde_json::to_string(&offers)?, db::now()],
                )?;
                let now = pairs(&spaces, &offers);
                for (i, j, _) in &now {
                    let (s, have) = (&spaces[*i], &offers[*j].have);
                    moved |= paired.iter().all(|p| p.0 != *i) || cursor(&tx, peer, s.id, "ack")? != *have;
                    set_cursor(&tx, peer, s.id, "ack", have.as_deref())?;
                }
                done.waiting = waiting(&now, &offers);
                (theirs, paired) = (offers, now);
                continue;
            }
            Line::Project { key, from, mark } => {
                close(&tx, section.take(), &mut done)?;
                let pair = paired.iter().find(|(i, j, _)| spaces[*i].keys.contains(&key) && theirs[*j].keys.contains(&key));
                if let Some(i) = pair.map(|p| p.0).filter(|&i| open[i]) {
                    let have = cursor(&tx, peer, spaces[i].id, "have")?;
                    let last = from.as_deref().and_then(token).map_or(0, |t| t.1);
                    section = Some(Section { space: i, key, mark, last, start: last, joined: from.is_none() || from == have });
                }
                continue;
            }
            Line::End { more, .. } => {
                done.complete = true;
                done.more = more;
                continue;
            }
            Line::Note(_) | Line::Deleted(_) if section.is_none() => {
                done.skipped += 1;
                continue;
            }
            Line::Note(r) => {
                let i = section.as_ref().expect("checked").space;
                let seq = r.seq;
                let result = match check(*r, spaces[i].id) {
                    Ok(r) => put(&tx, r, spaces[i].id, projects[i].as_ref(), &name)?,
                    Err(why) => {
                        done.reasons.insert(why.to_string());
                        Put::Refused("")
                    }
                };
                (seq, result)
            }
            Line::Deleted(g) => {
                let i = section.as_ref().expect("checked").space;
                let result = match check_birth(&g.id, &g.origin, g.born, g.link.as_deref(), g.proposal) {
                    Ok(()) => put_deleted(&tx, &g, spaces[i].id)?,
                    Err(why) => {
                        done.reasons.insert(why.to_string());
                        Put::Refused("")
                    }
                };
                (g.seq, result)
            }
        };
        let section = section.as_mut().expect("checked");
        ensure!(seq > section.last, "packet notes are out of order");
        section.last = seq;
        match result {
            Put::Added => done.added += 1,
            Put::Updated => {
                erase = true;
                done.updated += 1;
            }
            Put::Deleted => {
                erase = true;
                done.deleted += 1;
            }
            Put::Unchanged => done.unchanged += 1,
            Put::Skipped => done.skipped += 1,
            Put::Refused(why) => {
                done.refused += 1;
                if !why.is_empty() {
                    done.reasons.insert(why.into());
                }
            }
        }
    }
    close(&tx, section.take(), &mut done)?;
    for (s, p) in spaces.iter().zip(&projects) {
        relink(&tx, s.id)?;
        if let Some(p) = p {
            done.archived += memory::archive_old_notes(&tx, p.id, None)?;
        }
    }
    moved |= !done.cursor.is_empty();
    done.again = moved && (done.more || pending(&tx, peer, &spaces, &theirs)?);
    if done.added + done.updated + done.deleted > 0 {
        tx.execute("DELETE FROM seen WHERE hash = 'SubagentStart'", [])?;
        db::bump_generation(&tx)?;
    }
    if erase {
        done.cleanup_pending = !memory::erase(tx, c)?;
    } else {
        tx.commit()?;
    }
    Ok(serde_json::to_string(&done)? + "\n")
}

fn status(c: &Connection) -> Result<serde_json::Value> {
    settle(c)?;
    let spaces = spaces(c)?;
    let count = |space: i64, what: &str| -> Result<i64> {
        Ok(c.query_row(&format!("SELECT COUNT(*) FROM sync_note WHERE space = ?1 AND {what}"), [space], |r| r.get(0))?)
    };
    let mut projects = vec![];
    let mut all = json!({"on": false});
    let mut offered = vec![];
    for (peer, at) in peers(c)? {
        let offers = offers(c, &peer)?;
        let paired = pairs(&spaces, &offers);
        offered.push((peer, at, waiting(&paired, &offers), paired));
    }
    for (i, s) in spaces.iter().enumerate() {
        let sharing: Vec<&str> =
            offered.iter().filter(|(.., paired)| paired.iter().any(|p| p.0 == i)).map(|(peer, ..)| peer.as_str()).collect();
        let mut held = 0;
        for (_, note) in notes_in(c, s.id)? {
            held += usize::from(content(&note).is_err());
        }
        let mut entry = json!({
            "on": true,
            "notes": count(s.id, "node_id IS NOT NULL AND held = 0")?,
            "moved_in": count(s.id, "node_id IS NOT NULL AND held = 1")?,
            "deleted": count(s.id, "deleted = 1")?,
            "with_other_versions": count(s.id, "json_array_length(state, '$.others') > 0")?,
            "held_back": held,
            "peers": sharing,
        });
        if s.id == ALL {
            all = entry;
            continue;
        }
        let p = project::by_id(c, s.id);
        // For programs on this computer. Packets never name folders.
        entry["folder"] = p.as_ref().map(|p| p.root.to_string_lossy()).into();
        entry["project"] = p.map(|p| p.name).into();
        entry["key"] = s.keys[0].clone().into();
        entry["mapped"] = s.keys[1..].into();
        projects.push(entry);
    }
    let peers: Vec<_> = offered.iter().map(|(peer, at, waiting, _)| json!({"peer": peer, "last": at, "waiting": waiting})).collect();
    Ok(json!({"protocol": FORMAT, "device": device(c)?, "projects": projects, "all": all, "peers": peers}))
}

fn describe(v: &serde_json::Value) -> String {
    let mut out = String::new();
    let line = |name: &str, e: &serde_json::Value| {
        let peers = e["peers"].as_array().map_or(0, Vec::len);
        let mut line = format!("{name}: on, {} notes, shared with {peers} other computers", e["notes"]);
        for (key, what) in [
            ("with_other_versions", "with other versions"),
            ("held_back", "held back as private"),
            ("moved_in", "from another project wait until you turn sync on here again"),
        ] {
            if e[key].as_i64().unwrap_or(0) > 0 {
                line += &format!(", {} {what}", e[key]);
            }
        }
        line + "\n"
    };
    for p in v["projects"].as_array().into_iter().flatten() {
        out += &line(p["project"].as_str().unwrap_or("?"), p);
    }
    out += &if v["all"]["on"] == true { line("notes for all projects", &v["all"]) } else { "notes for all projects: off\n".into() };
    for peer in v["peers"].as_array().into_iter().flatten() {
        for w in peer["waiting"].as_array().into_iter().flatten() {
            let (label, key) = (w["label"].as_str().unwrap_or(""), w["key"].as_str().unwrap_or(""));
            out += &format!(
                "{} offers {}, which matches no project that is on here. Turn it on, or in its checkout run fox mem sync map {key}\n",
                peer["peer"].as_str().unwrap_or(""),
                memory::quote(label)
            );
        }
    }
    out
}

pub(crate) fn cli(a: &crate::cli::Args, c: &Connection, loc: &project::Located) -> Result<String> {
    let verb = a.pos.get(2).map(String::as_str).unwrap_or("status");
    let named = |at: usize| -> Result<Project> {
        if let Some(name) = a.opt.get("project").or(a.pos.get(at)) {
            let p = project::by_name(c, name)?.filter(|p| !matches!(p.kind.as_str(), "global" | "huge"));
            return p.with_context(|| format!("unknown project {name:?}"));
        }
        ensure!(loc.kind != "huge", "not in a project");
        project::ensure(c, loc)
    };
    let peer = || a.opt.get("peer").map(String::as_str).context("--peer is required");
    match verb {
        "on" | "off" => match a.opt.get("scope").map(String::as_str) {
            Some("all") => set(c, None, verb == "on"),
            Some("machine") => bail!("machine notes never leave this computer"),
            Some("project") | None => set(c, Some(&named(3)?), verb == "on"),
            Some(_) => bail!("use --scope all or a project"),
        },
        "map" => map(c, a.pos.get(3).context("missing project key")?, &named(4)?),
        "status" => {
            let v = status(c)?;
            Ok(if a.flags.contains("json") { format!("{v}\n") } else { describe(&v) })
        }
        "changes" => {
            let max = a.opt.get("max").map_or(Ok(MAX_NOTES), |n| n.parse()).ok().filter(|n| (1..=MAX_NOTES).contains(n));
            changes(c, peer()?, max.with_context(|| format!("--max is 1 to {MAX_NOTES}"))?)
        }
        "apply" => {
            use std::io::Read;
            let mut input = vec![];
            std::io::stdin().lock().take(MAX_PACKET as u64 + 1).read_to_end(&mut input)?;
            apply(c, peer()?, a.opt.get("name").map(String::as_str), &input)
        }
        _ => bail!("usage: fox mem sync on|off|status|map|changes|apply"),
    }
}

#[cfg(test)]
#[path = "memsync_tests.rs"]
mod tests;
