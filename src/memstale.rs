//! Check imported auto-memory against the same project's indexed files and code.

use crate::memcheck::{Cite, indexed_cites, segments};
use crate::tsindex::{case_word, flag_word};
use anyhow::Result;
use rusqlite::{Connection, params};
use std::collections::HashSet;
use std::fmt::Write;
use std::path::{Component, Path, PathBuf};

struct Code<'a> {
    conn: &'a Connection,
    project: i64,
    root: PathBuf,
    files: HashSet<PathBuf>,
    dirs: HashSet<PathBuf>,
    suffixes: HashSet<PathBuf>,
    flags_pending: bool,
}

impl<'a> Code<'a> {
    fn new(conn: &'a Connection, project: i64, root: PathBuf) -> Result<Self> {
        let mut files = HashSet::new();
        let mut dirs = HashSet::new();
        let mut q = conn.prepare_cached(
            "SELECT kind, path FROM node WHERE project_id = ?1 AND kind IN ('file', 'dir', 'artifact_dir') AND path IS NOT NULL",
        )?;
        for row in q.query_map([project], |row| Ok((row.get::<_, String>(0)?, PathBuf::from(row.get::<_, String>(1)?))))? {
            let (kind, path) = row?;
            dirs.extend(path.ancestors().skip(1).map(Path::to_path_buf));
            if kind == "file" {
                files.insert(path);
            } else {
                dirs.insert(path);
            }
        }
        let suffixes = files
            .iter()
            .chain(&dirs)
            .filter_map(|path| path.to_str())
            .flat_map(|path| std::iter::once(path).chain(path.match_indices('/').map(|(i, _)| &path[i + 1..])))
            .map(PathBuf::from)
            .collect();
        Ok(Self { conn, project, root, files, dirs, suffixes, flags_pending: crate::db::reindex_pending(conn, project) })
    }

    fn full_path(&self, raw: &str) -> Option<PathBuf> {
        let path = Path::new(raw);
        let relative = if path.is_absolute() { path.strip_prefix(&self.root).ok()? } else { path.strip_prefix(".").ok()? };
        if relative.components().any(|part| matches!(part, Component::ParentDir)) {
            return None;
        }
        Some(relative.components().collect())
    }

    fn missing_path(&self, raw: &str) -> Option<&'static str> {
        if let Some(path) = self.full_path(raw) {
            return (!(self.files.contains(&path) || self.dirs.contains(&path))).then_some("certain");
        }
        let path = Path::new(raw);
        if self.suffixes.contains(path) {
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
        let path = near.and_then(|path| self.full_path(path)).filter(|path| self.files.contains(path));
        let in_file = path.as_deref().and_then(Path::to_str);
        if !owners.is_empty() {
            let scope = owners.join(".");
            return Ok((self.symbol_count(name, None, Some(&scope))? == 0).then_some("guess"));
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

pub(crate) fn report(c: &Connection, project: &crate::project::Project) -> Result<String> {
    let mut q = c.prepare(
        "SELECT id, path, json_extract(meta, '$.text')
         FROM node WHERE kind = 'memory' AND source = 'import'
         AND json_extract(meta, '$.claude_project') IN (SELECT tag FROM claude_import_scope WHERE project_id = ?1)
         ORDER BY path, id",
    )?;
    let notes = q.query_map([project.id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?)))?;
    let (mut checked, mut stale, mut no_text) = (0, 0, 0);
    let index = Code::new(c, project.id, project.root.clone())?;
    let mut rows = String::new();
    for row in notes {
        let (id, path, text) = row?;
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
    if no_text > 0 {
        let _ = writeln!(out, "notes awaiting text refresh: {no_text} (run `fox index`)");
    }
    out.push_str(&rows);
    Ok(out)
}
