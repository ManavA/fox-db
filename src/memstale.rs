//! Check imported auto-memory against the same project's indexed files and code.

use crate::memcheck::{Cite, claude_dir_name, indexed_cites, segments};
use crate::tsindex::{case_word, flag_word};
use anyhow::Result;
use rusqlite::{Connection, params};
use std::collections::{HashMap, HashSet};
use std::fmt::Write;
use std::path::{Component, Path, PathBuf};

struct Code<'a> {
    conn: &'a Connection,
    project: i64,
    root: PathBuf,
    files: HashSet<PathBuf>,
    dirs: HashSet<String>,
    flags_pending: bool,
}

impl<'a> Code<'a> {
    fn new(conn: &'a Connection, project: i64, root: PathBuf) -> Result<Self> {
        let mut q = conn.prepare_cached("SELECT path FROM node WHERE project_id = ?1 AND kind = 'file' AND path IS NOT NULL")?;
        let files = q.query_map([project], |row| row.get::<_, String>(0).map(PathBuf::from))?.collect::<rusqlite::Result<HashSet<_>>>()?;
        let dirs = files.iter().filter_map(|path| path.to_str()?.split_once('/').map(|(root, _)| root.to_string())).collect();
        Ok(Self { conn, project, root, files, dirs, flags_pending: crate::db::reindex_pending(conn, project) })
    }

    fn full_path<'b>(&self, raw: &'b str) -> Option<&'b Path> {
        let path = Path::new(raw);
        if path.components().any(|part| matches!(part, Component::ParentDir)) {
            return None;
        }
        if path.is_absolute() {
            return path.strip_prefix(&self.root).ok();
        }
        if raw.starts_with("./") || raw.split_once('/').is_some_and(|(first, _)| self.dirs.contains(first)) {
            return Some(path.strip_prefix(".").unwrap_or(path));
        }
        None
    }

    fn missing_path(&self, raw: &str) -> Option<&'static str> {
        if let Some(path) = self.full_path(raw) {
            return (!self.files.contains(path)).then_some("certain");
        }
        let path = Path::new(raw);
        if !path.is_absolute() && self.files.iter().any(|file| file.ends_with(path)) {
            return None;
        }
        Some("guess")
    }

    fn symbol_count(&self, name: &str, path: Option<&str>, parent: Option<&str>) -> Result<i64> {
        let mut q = self.conn.prepare_cached(
            "SELECT COUNT(*) FROM node WHERE project_id = ?1 AND kind = 'symbol' AND stale = 0
             AND name = ?2 COLLATE NOCASE AND name = ?2 COLLATE BINARY AND (?3 IS NULL OR path = ?3)
             AND (?4 IS NULL OR replace(json_extract(meta, '$.parent'), '::', '.') = ?4)",
        )?;
        Ok(q.query_row(params![self.project, name, path, parent], |row| row.get(0))?)
    }

    fn word_exists(&self, word: &str, path: Option<&str>) -> Result<bool> {
        let term = format!("words:\"{word}\"");
        let exists = match path {
            Some(path) => self
                .conn
                .prepare_cached(
                    "SELECT EXISTS(SELECT 1 FROM fts_word WHERE fts_word MATCH ?1 AND rowid = ?2 AND project_id = ?3 AND path = ?4)",
                )?
                .query_row(params![term, crate::tsindex::word_rowid(self.project, path), self.project, path], |row| row.get(0))?,
            None => self
                .conn
                .prepare_cached("SELECT EXISTS(SELECT 1 FROM fts_word WHERE fts_word MATCH ?1 AND project_id = ?2)")?
                .query_row(params![term, self.project], |row| row.get(0))?,
        };
        Ok(exists)
    }

    fn missing_ident(&self, raw: &str, near: Option<&str>) -> Result<Option<&'static str>> {
        let names = segments(raw);
        let (name, owners) = names.split_last().expect("a citation has at least one identifier");
        let in_file = near.and_then(|path| self.full_path(path)).filter(|path| self.files.contains(*path)).and_then(Path::to_str);
        if let Some((owner, outer)) = owners.split_last() {
            let scope = owners.join(".");
            if self.symbol_count(name, None, Some(&scope))? > 0 {
                return Ok(None);
            }
            let namespace = (!outer.is_empty()).then(|| outer.join("."));
            let n = self.symbol_count(owner, None, namespace.as_deref())?;
            if n > 0 {
                return Ok(Some(if n == 1 { "certain" } else { "guess" }));
            }
        }
        if self.symbol_count(name, in_file, None)? > 0 || self.word_exists(&case_word(name), in_file)? {
            return Ok(None);
        }
        Ok(Some(if in_file.is_some() { "certain" } else { "guess" }))
    }

    fn missing(&self, cite: &Cite) -> Result<Option<String>> {
        let (name, confidence) = match cite {
            Cite::Path(path) => (path.to_string(), self.missing_path(path)),
            Cite::Ident(name, near) => (name.to_string(), self.missing_ident(name, near.as_deref())?),
            Cite::Flag(flag) => {
                let present = self.word_exists(&flag_word(flag), None)?;
                let confidence = if self.flags_pending { "guess, refresh code index" } else { "guess" };
                (format!("--{flag}"), (!present).then_some(confidence))
            }
        };
        Ok(confidence.map(|label| format!("`{name}` ({label})")))
    }
}

pub(crate) fn report(c: &Connection) -> Result<String> {
    let mut q = c.prepare("SELECT id, root FROM project WHERE kind != 'global' AND indexed_at IS NOT NULL")?;
    let mut projects = HashMap::new();
    for row in q.query_map([], |r| Ok((r.get::<_, i64>(0)?, PathBuf::from(r.get::<_, String>(1)?))))? {
        let (id, root) = row?;
        projects.entry(claude_dir_name(&root)).and_modify(|entry| *entry = None).or_insert(Some((id, root)));
    }

    let mut q = c.prepare(
        "SELECT id, path, json_extract(meta, '$.claude_project'), json_extract(meta, '$.text')
         FROM node WHERE kind = 'memory' AND source = 'import' ORDER BY path, id",
    )?;
    let notes =
        q.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, Option<String>>(3)?)))?;
    let (mut checked, mut stale, mut no_project, mut no_text) = (0, 0, 0, 0);
    let mut code = HashMap::new();
    let mut rows = String::new();
    for row in notes {
        let (id, path, project, text) = row?;
        let Some(Some((project_id, root))) = projects.get(&project) else {
            no_project += 1;
            continue;
        };
        let Some(text) = text else {
            no_text += 1;
            continue;
        };
        checked += 1;
        let mut found = false;
        let citations_by_line = indexed_cites(&text);
        if citations_by_line.is_empty() {
            continue;
        }
        let index = match code.entry(*project_id) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => entry.insert(Code::new(c, *project_id, root.clone())?),
        };
        for (line, text, citations) in citations_by_line {
            let missing = citations.iter().map(|cite| index.missing(cite)).collect::<Result<Vec<_>>>()?;
            let missing: Vec<_> = missing.into_iter().flatten().collect();
            if !missing.is_empty() {
                let handle = crate::query::handle("memory", id);
                let _ = writeln!(rows, "{handle} {path}:{line} | {text} | {}", missing.join(", "));
                found = true;
            }
        }
        stale += usize::from(found);
    }

    let mut out = format!("{stale} of {checked} indexed auto-memory notes cite missing code\n");
    if no_project > 0 {
        let _ = writeln!(out, "notes without a matching indexed project: {no_project}");
    }
    if no_text > 0 {
        let _ = writeln!(out, "notes awaiting text refresh: {no_text} (run `fox index`)");
    }
    out.push_str(&rows);
    Ok(out)
}
