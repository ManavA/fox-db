//! An index run gives the rows of a changed file new ids, so a handle from an earlier answer
//! would name nothing. Each run writes down what the old ids stood for, and a query looks the
//! same definition, section or file up again. It must be the only one with the same signature in the
//! same container, or with the same text: a handle must never show something else of that name.

use crate::db;
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::PathBuf;

/// A run that changes more files than this (another branch) writes nothing down.
const FILES_MAX: usize = 200;
/// The record is cut to its newer half at this size.
const BYTES_MAX: u64 = 4 << 20;

pub(crate) fn record_path(pid: i64) -> PathBuf {
    db::home().join("handles").join(pid.to_string())
}

/// What a row is, apart from its id.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct Identity {
    kind: String,
    path: String,
    name: String,
    /// The type or the headings it is in.
    container: String,
    /// Hashes of its signature and of its text; empty when the index has none.
    signature: String,
    text: String,
}

impl Identity {
    fn namesake(&self, other: &Identity) -> bool {
        (&self.kind, &self.path, &self.name, &self.container) == (&other.kind, &other.path, &other.name, &other.container)
    }

    fn same_signature(&self, other: &Identity) -> bool {
        self.namesake(other) && self.signature == other.signature
    }

    fn same_text(&self, other: &Identity) -> bool {
        self.namesake(other) && !self.text.is_empty() && self.text == other.text
    }
}

fn rows(c: &Connection, pid: i64, path: &str) -> Result<Vec<(i64, Identity)>> {
    let mut q = c.prepare_cached(
        "SELECT id, kind, name, COALESCE(json_extract(meta, '$.parent'), ''), COALESCE(json_extract(meta, '$.h'), ''),
                COALESCE(json_extract(meta, '$.level'), 0), COALESCE(sig, '') FROM node
         WHERE project_id = ?1 AND path = ?2 AND kind IN ('symbol', 'file', 'doc_section', 'milestone') ORDER BY line, id",
    )?;
    let mut found = Vec::new();
    let mut headings: Vec<(i64, String)> = Vec::new();
    let mut read = q.query(params![pid, path])?;
    while let Some(r) = read.next()? {
        let (kind, name, mut container, mark): (String, String, String, String) = (r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?);
        let level: i64 = r.get(5)?;
        if kind == "doc_section" {
            headings.retain(|(above, _)| *above < level);
            container = headings.iter().map(|(_, title)| title.as_str()).collect::<Vec<_>>().join("\n");
            headings.push((level, name.clone()));
        }
        let (signature, text) = match mark.split_at_checked(8) {
            Some((signature, text)) => (signature.to_string(), text.to_string()),
            // An index of an older Fox has no marks for its symbols.
            // Rows of a compiler's index never do.
            None if kind == "symbol" => (String::new(), String::new()),
            None => (format!("={}", r.get::<_, String>(6)?), String::new()),
        };
        found.push((r.get(0)?, Identity { kind, path: path.to_string(), name, container, signature, text }));
    }
    Ok(found)
}

/// The only one of `rows` that is `like` the row wanted.
fn only(rows: &[(i64, Identity)], like: impl Fn(&Identity) -> bool) -> Option<i64> {
    let mut found = rows.iter().filter(|(_, row)| like(row));
    found.next().filter(|_| found.next().is_none()).map(|(id, _)| *id)
}

/// Write down the ids of `paths` before their rows are replaced. Best effort.
pub(crate) fn keep(c: &Connection, pid: i64, paths: &[&str]) {
    if paths.is_empty() || paths.len() > FILES_MAX {
        return;
    }
    let mut text = String::new();
    for path in paths {
        let rows = rows(c, pid, path).unwrap_or_default();
        for (id, row) in &rows {
            let by_signature = !row.signature.is_empty() && only(&rows, |other| row.same_signature(other)).is_some();
            let by_text = only(&rows, |other| row.same_text(other)).is_some();
            if let Ok(line) = serde_json::to_string(&(id, row, by_signature, by_text)) {
                text += &line;
                text.push('\n');
            }
        }
    }
    let file = record_path(pid);
    let _ = std::fs::create_dir_all(db::home().join("handles"));
    if std::fs::metadata(&file).is_ok_and(|md| !md.is_file()) {
        return;
    }
    if std::fs::metadata(&file).is_ok_and(|md| md.len() > BYTES_MAX) {
        let old = std::fs::read_to_string(&file).unwrap_or_default();
        let half = old.len() / 2 + old.as_bytes()[old.len() / 2..].iter().position(|&b| b == b'\n').map_or(0, |i| i + 1);
        text.insert_str(0, &old[half..]);
        let _ = std::fs::write(&file, text);
    } else if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&file) {
        let _ = f.write_all(text.as_bytes());
    }
}

pub(crate) enum Now {
    /// The row is there, in this project.
    Here(i64),
    /// Its row was replaced by the one with this handle.
    Moved(i64, String),
    /// Nothing says for certain which row took its place, if any.
    Unknown,
}

/// The row id in the handle of a definition, section or file.
pub(crate) fn code_id(target: &str) -> Option<(&str, i64)> {
    let (prefix, hex) = target.trim_start_matches('~').split_once(':')?;
    let id = i64::from_str_radix(hex, 16).ok()?;
    matches!(prefix, "c" | "s" | "f" | "d" | "m").then_some((prefix, id))
}

/// What the handle `target` names now. `projects` are those whose records can hold it.
pub(crate) fn current(c: &Connection, projects: &[i64], target: &str) -> Option<Now> {
    let (prefix, id) = code_id(target)?;
    if let Some(pid) = c.query_row("SELECT project_id FROM node WHERE id = ?1", [id], |r| r.get(0)).optional().ok()? {
        return Some(Now::Here(pid));
    }
    let start = format!("[{id},");
    let replaced = projects.iter().find_map(|&pid| {
        let record = crate::tree::read_regular(&record_path(pid), u64::MAX)?;
        let line = record.lines().rev().find(|line| line.starts_with(&start))?;
        let (_, was, by_signature, by_text): (i64, Identity, bool, bool) = serde_json::from_str(line).ok()?;
        let rows = rows(c, pid, &was.path).ok()?;
        let by_signature = by_signature.then(|| only(&rows, |row| was.same_signature(row))).flatten();
        let now = by_signature.or_else(|| by_text.then(|| only(&rows, |row| was.same_text(row))).flatten())?;
        Some(Now::Moved(pid, format!("{prefix}:{now:x}")))
    });
    Some(replaced.unwrap_or(Now::Unknown))
}
