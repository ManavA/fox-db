//! `fox mem scrub`: saved text that an older build let through and today's rules hide. It lists the
//! rows, and replaces the secrets in them only after a yes.

use crate::memory;
use crate::outbox::{Sink, TBL_NODE, TBL_TRI};
use crate::query::{clip, handle, one_line};
use crate::redact::redact;
use crate::{db, handoff};
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde_json::Value;
use std::fmt::Write;

const SHOWN: usize = 50;

enum Row {
    Note(i64, Box<memory::Note>),
    Handoff(i64, [Option<String>; 3]),
    Session(i64, String, Value),
}

impl Row {
    /// The handle and the text as it reads afterwards.
    fn line(&self) -> String {
        let (handle, text) = match self {
            Row::Note(id, note) => {
                let fields = [Some(&note.text), note.reason.as_ref(), note.error.as_ref()];
                (handle("memory", *id), excerpt(fields.into_iter().flatten().map(String::as_str)))
            }
            Row::Handoff(id, fields) => (handoff::handle(*id), excerpt(fields.iter().flatten().map(String::as_str))),
            Row::Session(id, title, meta) => (handle("session", *id), excerpt([title.as_str(), &meta.to_string()].into_iter())),
        };
        format!("  {handle}  {text}")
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

fn affected(c: &Connection) -> Result<Vec<Row>> {
    let mut rows = Vec::new();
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
            rows.push(Row::Note(id, Box::new(note)));
        }
    }
    let mut q = c.prepare("SELECT id, title, body, evidence FROM handoff ORDER BY id")?;
    for row in q.query_map([], |r| Ok((r.get::<_, i64>(0)?, [r.get(1)?, r.get(2)?, r.get(3)?])))? {
        let (id, mut fields): (i64, [Option<String>; 3]) = row?;
        if fields.iter_mut().flatten().fold(false, |changed, field| hide(field) | changed) {
            rows.push(Row::Handoff(id, fields));
        }
    }
    let mut q = c.prepare("SELECT id, name, meta FROM node WHERE kind = 'session' ORDER BY id")?;
    for row in q.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)))? {
        let (id, mut title, meta) = row?;
        let Ok(mut meta) = serde_json::from_str::<Value>(&meta) else { continue };
        if hide(&mut title) | hide_json(&mut meta) {
            rows.push(Row::Session(id, title, meta));
        }
    }
    Ok(rows)
}

fn store(tx: &Transaction, sink: &Sink, row: &Row) -> Result<()> {
    match row {
        Row::Note(id, note) => memory::overwrite(tx, *id, note, true)?,
        Row::Handoff(id, [title, body, evidence]) => {
            tx.execute("UPDATE handoff SET title = ?2, body = ?3, evidence = ?4 WHERE id = ?1", params![id, title, body, evidence])?;
        }
        Row::Session(id, title, meta) => {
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

pub(crate) fn run(c: &Connection, yes: bool) -> Result<String> {
    let rows = affected(c)?;
    if rows.is_empty() {
        return Ok("No saved note, handoff or session digest holds a secret that Fox recognizes.\n".into());
    }
    let mut out = format!("{} saved rows hold text that Fox now hides:\n", rows.len());
    for row in rows.iter().take(SHOWN) {
        let _ = writeln!(out, "{}", row.line());
    }
    if rows.len() > SHOWN {
        let _ = writeln!(out, "  +{} more", rows.len() - SHOWN);
    }
    if !yes {
        out.push_str("Nothing changed. `fox mem scrub --yes` replaces the hidden parts for good. Replace the secrets themselves too.\n");
        return Ok(out);
    }
    let tx = Transaction::new_unchecked(c, TransactionBehavior::Immediate)?;
    // Read again under the write lock: a row may have changed since the listing.
    let rows = affected(&tx)?;
    let sink = Sink::open(&tx);
    for row in &rows {
        store(&tx, &sink, row)?;
    }
    tx.execute("DELETE FROM seen", [])?;
    db::bump_generation(&tx)?;
    memory::commit_erasure(tx, c)?;
    #[cfg(feature = "vectors")]
    for row in &rows {
        match row {
            Row::Note(id, _) | Row::Session(id, ..) => crate::notevec::forget("node", *id),
            Row::Handoff(id, _) => crate::notevec::forget("handoff", *id),
        }
    }
    let _ = writeln!(out, "Replaced them in {} rows. Replace the secrets themselves too: they were stored in the clear.", rows.len());
    Ok(out)
}
