//! `fox mem scrub`: saved text that an older build let through and today's rules hide. It lists the
//! rows, and replaces the secrets in them only after a yes.

use crate::db;
use crate::memory;
use crate::outbox::{Sink, TBL_NODE, TBL_TRI};
use crate::query::{clip, handle, one_line};
use crate::redact::{redact, redact_credentials};
use anyhow::{Result, ensure};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde_json::Value;
use std::fmt::Write;

const SHOWN: usize = 50;

/// Free text besides notes, their versions and session digests: table, handle, columns. A task or
/// a plan names folders and people on purpose, so only credentials are hidden there.
const FREE: &[(&str, &str, &[&str])] = &[
    ("handoff", "'h:' || printf('%x', id)", &["title", "body", "evidence", "topic", "scope"]),
    ("agent", "'agent:' || id", &["label", "task", "role", "model"]),
    ("swarm", "'swarm:' || id", &["name", "plan"]),
    ("swarm_task", "'swarm:' || swarm || '/' || task", &["error"]),
    ("sync_space", "'sync:' || space", &["label"]),
    ("sync_peer", "'peer:' || peer", &["offers"]),
];

/// Every other column that is not a number, and why it is left alone.
#[cfg(test)]
const LEFT: &[(&str, &str, &str)] = &[
    ("node", "kind key path lang content_hash source", "ids and paths"),
    ("node", "sig", "code and headings of the repository, or the harness of a session"),
    ("fts_node", "*", "written again with the row"),
    ("fts_trigram", "*", "written again with the row"),
    ("fts_word", "*", "text of the repository"),
    ("fts_body", "*", "text of the repository"),
    ("handoff", "kind harness session agent claimed_by", "ids"),
    ("agent", "id harness parent cwd status session thread transcript base_commit head_commit", "ids and paths"),
    ("project", "*", "names and paths of folders"),
    ("edge", "*", "built from the repository"),
    ("anchor", "*", "hashes"),
    ("ingest_state", "*", "ids"),
    ("swift_unit", "*", "built from the repository"),
    ("swift_rec", "*", "built from the repository"),
    ("swift_rec_history", "*", "built from the repository"),
    ("ts_file", "*", "built from the repository"),
    ("ts_ref", "*", "built from the repository"),
    ("scip_import", "*", "built from the repository"),
    ("scip_doc", "*", "built from the repository"),
    ("scip_sym", "*", "built from the repository"),
    ("scip_occ", "*", "built from the repository"),
    ("scip_rust_state", "*", "built from the repository"),
    ("scip_rust_occ", "*", "built from the repository"),
    ("saving", "tool", "names of tools"),
    ("meta", "k", "names of settings"),
    ("seen", "*", "emptied"),
    ("lease", "*", "ids"),
    ("read_cursor", "*", "ids"),
    ("swarm", "id dir", "ids and paths"),
    ("swarm_task", "swarm task key agent", "ids and hashes"),
    ("dispatch_handoff", "*", "ids"),
    ("dispatch_access", "*", "ids"),
    ("claude_import_scope", "*", "ids"),
    ("sync_note", "gid origin link seen", "ids and hashes"),
    ("note_staleness", "model", "model name checked for credentials before storage"),
    ("sync_space", "keys", "hashes"),
    ("sync_peer", "peer", "ids"),
    ("sync_cursor", "*", "ids and marks"),
    ("sync_mark", "*", "ids"),
    ("search_index", "*", "names of states"),
];

/// The columns that [`affected`] reads row by row.
#[cfg(test)]
const READ: &[(&str, &str)] = &[("node", "name meta"), ("sync_note", "state"), ("search_outbox", "c0 c1 c2 c3")];

enum Change {
    Note(i64, Box<memory::Note>),
    /// The other versions of a note.
    Versions(String, Value),
    Session(i64, String, Value),
    Cell {
        table: &'static str,
        key: &'static str,
        column: &'static str,
        text: String,
    },
}

struct Row {
    handle: String,
    excerpt: String,
    changes: Vec<Change>,
}

#[derive(Default)]
struct Rows(Vec<Row>);

impl Rows {
    fn add(&mut self, handle: String, excerpt: String, change: Change) {
        match self.0.iter_mut().find(|row| row.handle == handle) {
            Some(row) => row.changes.push(change),
            None => self.0.push(Row { handle, excerpt, changes: vec![change] }),
        }
    }
}

/// The part of the first redacted field around the redaction.
fn excerpt<'a>(mut fields: impl Iterator<Item = &'a str>) -> String {
    let Some(text) = fields.find(|text| text.contains("[redacted]")) else { return String::new() };
    let at = text.find("[redacted]").unwrap_or(0);
    let from = text[..at].char_indices().rev().nth(40).map_or(0, |(i, _)| i);
    clip(&one_line(&text[from..]), 110)
}

/// Redact `text` in place; true when that changed it.
fn hide(text: &mut String) -> bool {
    let clean = redact(text);
    let changed = clean != *text;
    *text = clean;
    changed
}

fn hide_json(value: &mut Value) -> bool {
    match value {
        Value::String(text) => hide(text),
        Value::Array(items) => items.iter_mut().fold(false, |changed, item| hide_json(item) | changed),
        Value::Object(fields) => fields.values_mut().fold(false, |changed, item| hide_json(item) | changed),
        _ => false,
    }
}

fn hide_credentials(value: &mut Value) -> bool {
    match value {
        Value::String(text) => {
            let clean = redact_credentials(text);
            let changed = clean != *text;
            *text = clean;
            changed
        }
        Value::Array(items) => items.iter_mut().fold(false, |changed, item| hide_credentials(item) | changed),
        Value::Object(fields) => fields.values_mut().fold(false, |changed, item| hide_credentials(item) | changed),
        _ => false,
    }
}

/// The text of one version of a note, as sync keeps it.
fn hide_version(version: &mut Value) -> Vec<String> {
    let body = &mut version["body"];
    let mut shown = Vec::new();
    let mut field = |value: &mut Value| {
        if hide_json(value) {
            shown.extend(value.as_str().map(str::to_owned));
        }
    };
    for name in ["text", "reason", "error"] {
        if let Some(value) = body.get_mut(name) {
            field(value);
        }
    }
    for source in body.get_mut("sources").and_then(Value::as_array_mut).into_iter().flatten() {
        if let Some(value) = source.get_mut("reference") {
            field(value);
        }
    }
    shown
}

fn affected(c: &Connection) -> Result<Vec<Row>> {
    let mut rows = Rows::default();
    let ids = |kind: &str| -> Result<Vec<i64>> { Ok(c.prepare(kind)?.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?) };
    for id in ids("SELECT id FROM node WHERE kind = 'memory' AND source = 'note' ORDER BY id")? {
        let Some((_, mut note)) = memory::load(c, id)? else { continue };
        let mut changed = hide(&mut note.text);
        for field in [&mut note.reason, &mut note.error].into_iter().flatten() {
            changed |= hide(field);
        }
        for source in &mut note.sources {
            changed |= source.reference.as_mut().is_some_and(hide);
        }
        if changed {
            let sources = note.sources.iter().filter_map(|source| source.reference.as_ref());
            let shown = excerpt(
                [Some(&note.text), note.reason.as_ref(), note.error.as_ref()].into_iter().flatten().chain(sources).map(String::as_str),
            );
            rows.add(handle("memory", id), shown, Change::Note(id, Box::new(note)));
        }
    }
    let mut q = c.prepare("SELECT gid, node_id, state FROM sync_note WHERE json_valid(state) ORDER BY node_id, gid")?;
    for row in q.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<i64>>(1)?, r.get::<_, String>(2)?)))? {
        let (gid, id, state) = row?;
        let mut state: Value = serde_json::from_str(&state)?;
        let shown: Vec<String> = state["others"].as_array_mut().into_iter().flatten().flat_map(hide_version).collect();
        if !shown.is_empty() {
            let name = id.map_or_else(|| format!("sync:{gid}"), |id| handle("memory", id));
            rows.add(name, format!("other version: {}", excerpt(shown.iter().map(String::as_str))), Change::Versions(gid, state));
        }
    }
    let mut q = c.prepare("SELECT id, name, meta FROM node WHERE kind = 'session' AND json_valid(meta) ORDER BY id")?;
    for row in q.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)))? {
        let (id, mut title, meta) = row?;
        let mut meta: Value = serde_json::from_str(&meta)?;
        if hide(&mut title) | hide_json(&mut meta) {
            let shown = excerpt([title.as_str(), &meta.to_string()].into_iter());
            rows.add(handle("session", id), shown, Change::Session(id, title, meta));
        }
    }
    for &(table, key, columns) in FREE {
        for &column in columns {
            let mut q = c.prepare(&format!("SELECT {key}, {column} FROM {table} WHERE {column} IS NOT NULL ORDER BY 1"))?;
            for row in q.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
                let (name, mut text) = row?;
                let changed = if ["title", "body", "evidence", "topic"].contains(&column) {
                    hide(&mut text)
                } else {
                    // Hiding part of a JSON text must leave it readable.
                    let mut value = serde_json::from_str(&text).unwrap_or(Value::Null);
                    let plain = !value.is_object() && !value.is_array();
                    if plain {
                        value = Value::String(text.clone());
                    }
                    let changed = hide_credentials(&mut value);
                    if changed {
                        text = if plain { value.as_str().unwrap_or_default().into() } else { value.to_string() };
                    }
                    changed
                };
                if changed {
                    rows.add(name, excerpt([text.as_str()].into_iter()), Change::Cell { table, key, column, text });
                }
            }
        }
    }
    Ok(rows.0)
}

fn store(tx: &Transaction, sink: &Sink, handle: &str, change: &Change) -> Result<()> {
    if let Change::Note(id, _) | Change::Session(id, ..) = change
        && crate::outbox::exists(tx)
    {
        // What waits for the search index would bring the old text there.
        tx.execute("DELETE FROM search_outbox WHERE rowid = ?1 AND tbl IN (?2, ?3)", params![id, TBL_NODE, TBL_TRI])?;
    }
    match change {
        Change::Note(id, note) => memory::overwrite(tx, *id, note, true)?,
        Change::Versions(gid, state) => {
            tx.execute("UPDATE sync_note SET state = ?2 WHERE gid = ?1", params![gid, state.to_string()])?;
        }
        Change::Cell { table, key, column, text } => {
            tx.execute(&format!("UPDATE {table} SET {column} = ?2 WHERE {key} = ?1"), params![handle, text])?;
        }
        Change::Session(id, title, meta) => {
            let found: Option<(i64, Option<String>, String)> = tx
                .query_row("SELECT project_id, path, source FROM node WHERE id = ?1", [id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .optional()?;
            let Some((pid, path, harness)) = found else { return Ok(()) };
            let path = path.unwrap_or_default();
            tx.execute("UPDATE node SET name = ?2, meta = ?3 WHERE id = ?1", params![id, title, meta.to_string()])?;
            tx.execute("DELETE FROM fts_node WHERE rowid = ?1", [id])?;
            tx.execute("DELETE FROM fts_trigram WHERE rowid = ?1", [id])?;
            let body = crate::sessions::fts_body(title, meta);
            tx.execute(
                "INSERT INTO fts_node(rowid, name, sig, path, body) VALUES (?1,?2,?3,?4,?5)",
                params![id, title, harness, path, body],
            )?;
            tx.execute("INSERT INTO fts_trigram(rowid, path, name) VALUES (?1,?2,?3)", params![id, path, title])?;
            for table in [TBL_NODE, TBL_TRI] {
                sink.del(tx, pid, table, *id)?;
            }
            sink.put(tx, pid, TBL_NODE, *id, &[title, &harness, &path, &body])?;
            sink.put(tx, pid, TBL_TRI, *id, &[&path, title])?;
        }
    }
    Ok(())
}

/// The rows that `ids` name, or all.
fn chosen(rows: Vec<Row>, ids: &[String]) -> Result<Vec<Row>> {
    if ids.is_empty() {
        return Ok(rows);
    }
    for id in ids {
        ensure!(
            rows.iter().any(|row| row.handle == *id),
            "no text to hide in {}; `fox mem scrub` lists the rows that have some",
            one_line(id)
        );
    }
    Ok(rows.into_iter().filter(|row| ids.contains(&row.handle)).collect())
}

pub(crate) fn run(c: &Connection, ids: &[String], yes: bool) -> Result<String> {
    let ids: Vec<String> = ids.iter().map(|id| id.trim_start_matches('~').to_string()).collect();
    let rows = chosen(affected(c)?, &ids)?;
    if rows.is_empty() {
        return Ok("No saved text holds a secret that Fox recognizes.\n".into());
    }
    let count = |n: usize, what: &str| format!("{n} {what}{}", if n == 1 { "" } else { "s" });
    let mut out = format!("{} with text that Fox now hides:\n", count(rows.len(), "saved row"));
    for row in rows.iter().take(SHOWN) {
        let _ = writeln!(out, "  {}  {}", row.handle, row.excerpt);
    }
    if rows.len() > SHOWN {
        let _ = writeln!(out, "  +{} more", rows.len() - SHOWN);
    }
    if !yes {
        out.push_str(
            "Nothing changed. `fox mem scrub --yes` replaces the hidden parts for good, `fox mem scrub --yes ID...` only those of the rows you name. \
             Replace the secrets themselves too.\n",
        );
        return Ok(out);
    }
    let tx = Transaction::new_unchecked(c, TransactionBehavior::Immediate)?;
    // Read again under the write lock: a row may have changed since the listing.
    let rows = chosen(affected(&tx)?, &ids)?;
    let sink = Sink::open(&tx);
    for row in &rows {
        for change in &row.changes {
            store(&tx, &sink, &row.handle, change)?;
        }
    }
    tx.execute("DELETE FROM seen", [])?;
    db::bump_generation(&tx)?;
    let erased = memory::erase(tx, c)?;
    let _ =
        writeln!(out, "Replaced them in {}. Replace the secrets themselves too: they were stored in the clear.", count(rows.len(), "row"));
    if !erased {
        out.push_str("Another program is reading the store, so its log file still holds the old text. Fox clears it the next time it writes without a reader.\n");
    }
    #[cfg(feature = "vectors")]
    for row in &rows {
        for change in &row.changes {
            match change {
                Change::Note(id, _) | Change::Session(id, ..) => crate::notevec::forget("node", *id),
                Change::Cell { table: "handoff", .. } => {
                    if let Some(id) = row.handle.strip_prefix("h:").and_then(|id| i64::from_str_radix(id, 16).ok()) {
                        crate::notevec::forget("handoff", id);
                    }
                }
                _ => {}
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_text_column_is_scrubbed_or_left_for_a_reason() {
        let c = Connection::open_in_memory().unwrap();
        db::migrate(&c).unwrap();
        c.execute_batch(crate::outbox::SCHEMA).unwrap();
        let columns: Vec<(String, String)> = c
            .prepare(
                "SELECT t.name, c.name FROM pragma_table_list t JOIN pragma_table_info(t.name) c
                 WHERE t.schema = 'main' AND t.type IN ('table', 'virtual') AND t.name NOT LIKE 'sqlite_%'
                 AND t.name NOT LIKE '%\\_v' ESCAPE '\\' AND upper(c.type) NOT IN ('INTEGER', 'REAL')",
            )
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(columns.len() > 80);
        let named = |names: &str, column: &str| names == "*" || names.split(' ').any(|name| name == column);
        let unknown: Vec<_> = columns
            .iter()
            .filter(|(table, column)| {
                !(FREE.iter().any(|(t, _, columns)| t == table && columns.contains(&column.as_str()))
                    || READ.iter().any(|(t, columns)| t == table && named(columns, column))
                    || LEFT.iter().any(|(t, columns, _)| t == table && named(columns, column)))
            })
            .collect();
        assert!(unknown.is_empty(), "scrub does not know these columns; add them to FREE, READ or LEFT: {unknown:?}");
    }
}
