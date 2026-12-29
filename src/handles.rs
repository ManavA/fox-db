//! An index run gives the rows of a changed file new ids, so a handle from an earlier answer
//! would name nothing. Each run writes down what the old ids stood for, and a query looks the
//! same definition, section or file up again.

use crate::db;
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;

/// A run that changes more files than this (another branch) writes nothing down.
const FILES_MAX: usize = 200;
/// The record is cut to its newer half at this size.
const BYTES_MAX: u64 = 4 << 20;

pub(crate) fn record_path(pid: i64) -> PathBuf {
    db::home().join("handles").join(pid.to_string())
}

/// What a row is, apart from its id: kind, path, name, container, and its place among equals.
type Identity = (String, String, String, String, usize);

fn rows(c: &Connection, pid: i64, path: &str) -> Result<Vec<(i64, Identity)>> {
    let mut q = c.prepare_cached(
        "SELECT id, kind, name, COALESCE(json_extract(meta, '$.parent'), '') FROM node
         WHERE project_id = ?1 AND path = ?2 AND kind IN ('symbol', 'file', 'doc_section', 'milestone') ORDER BY line, id",
    )?;
    let mut found: Vec<(i64, Identity)> = Vec::new();
    let mut equals: HashMap<(String, String, String), usize> = HashMap::new();
    for row in q.query_map(params![pid, path], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))? {
        let (id, kind, name, parent): (i64, String, String, String) = row?;
        let nth = equals.entry((kind.clone(), name.clone(), parent.clone())).or_insert(0);
        found.push((id, (kind, path.to_string(), name, parent, *nth)));
        *nth += 1;
    }
    Ok(found)
}

/// Write down the ids of `paths` before their rows are replaced. Best effort.
pub(crate) fn keep(c: &Connection, pid: i64, paths: &[&str]) {
    if paths.is_empty() || paths.len() > FILES_MAX {
        return;
    }
    let mut text = String::new();
    for (id, identity) in paths.iter().flat_map(|path| rows(c, pid, path).unwrap_or_default()) {
        if let Ok(line) = serde_json::to_string(&(id, identity)) {
            text += &line;
            text.push('\n');
        }
    }
    let file = record_path(pid);
    let _ = std::fs::create_dir_all(db::home().join("handles"));
    if std::fs::metadata(&file).is_ok_and(|md| md.len() > BYTES_MAX) {
        let old = std::fs::read_to_string(&file).unwrap_or_default();
        let half = old.len() / 2 + old.as_bytes()[old.len() / 2..].iter().position(|&b| b == b'\n').map_or(0, |i| i + 1);
        text.insert_str(0, &old[half..]);
        let _ = std::fs::write(&file, text);
    } else if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&file) {
        let _ = f.write_all(text.as_bytes());
    }
}

/// The handle that names now what `target` named before index runs replaced its row; `target`
/// itself while its row is there.
pub(crate) fn current(c: &Connection, pid: i64, target: &str) -> Option<String> {
    let (prefix, hex) = target.trim_start_matches('~').split_once(':')?;
    let id = i64::from_str_radix(hex, 16).ok().filter(|_| matches!(prefix, "c" | "f" | "d"))?;
    if c.query_row("SELECT 1 FROM node WHERE id = ?1", [id], |_| Ok(())).optional().ok()?.is_some() {
        return None;
    }
    let start = format!("[{id},");
    let record = std::fs::read_to_string(record_path(pid)).ok()?;
    let line = record.lines().rev().find(|line| line.starts_with(&start))?;
    let (_, was): (i64, Identity) = serde_json::from_str(line).ok()?;
    let now = rows(c, pid, &was.1).ok()?.into_iter().find(|(_, identity)| *identity == was)?.0;
    Some(format!("{prefix}:{now:x}"))
}
