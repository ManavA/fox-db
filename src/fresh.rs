//! What a query does before it reads the index: a linked worktree gets an index of its own. When
//! that takes too long, the answer carries a note that says what is wrong with it.

use crate::project::{self, Located, Project};
use crate::tiers::{Tier, classify_file};
use crate::{bg, db, inventory, query};
use anyhow::Result;
use rayon::prelude::*;
use rusqlite::Connection;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Longest a command or an MCP call waits for the first index of a linked worktree.
pub const FIRST_WAIT: Duration = Duration::from_secs(20);
/// A first index that failed is not tried again at once.
const RETRY_AFTER: Duration = Duration::from_secs(60);
/// Files a note names.
const NAMED: usize = 8;
/// Most bytes read to compare a worktree with the main checkout.
const COMPARE_MAX: u64 = 128 << 20;

/// The project whose index answers in `cwd`: the checkout's own, or the main checkout's while a
/// linked worktree has none.
pub fn project(c: &Connection, cwd: &Path) -> Result<Option<Project>> {
    let loc = project::locate_checkout(cwd);
    let own = project::find(c, &loc)?;
    if loc.linked_root.is_none() || own.as_ref().is_some_and(|p| p.indexed_at.is_some()) {
        return Ok(own);
    }
    Ok(project::main_checkout(c, &loc)?.filter(|p| p.indexed_at.is_some()).or(own))
}

/// Give the checkout at `cwd` an index of its own when it is a linked worktree. What an answer has
/// to say about itself when that did not work.
pub fn prepare(cwd: &Path, first: Duration) -> Option<String> {
    let loc = project::locate_checkout(cwd);
    let root = loc.linked_root.as_deref()?;
    if own_index(&loc) {
        return None;
    }
    let Err(reason) = first_index(root, first) else { return None };
    let c = db::open_ro_without_migration()?;
    let main = project(&c, cwd).ok()??;
    if main.root == loc.root {
        return (!own_index(&loc)).then(|| format!("note: this linked worktree has no index: {reason}"));
    }
    Some(format!(
        "note: answered from the main checkout, not from this worktree: {reason}. {}",
        differences(&c, &main, root).unwrap_or_else(|| "The files that differ could not be compared.".into())
    ))
}

/// The same for a hook, which has no time to wait for a first index: false when the checkout has
/// no index of its own yet. That index is then being built.
pub(crate) fn prepare_hook(cwd: &Path) -> (bool, Option<String>) {
    let note = prepare(cwd, Duration::ZERO);
    let loc = project::locate_checkout(cwd);
    (loc.linked_root.is_none() || own_index(&loc), note)
}

/// Whether the checkout at `cwd` has an index of its own within `wait`.
pub(crate) fn has_own_index(cwd: &Path, wait: Duration) -> bool {
    let loc = project::locate_checkout(cwd);
    loc.linked_root.as_ref().is_none_or(|root| own_index(&loc) || first_index(root, wait).is_ok())
}

fn own_index(loc: &Located) -> bool {
    let find = || project::find(&db::open_ro_without_migration()?, loc).ok()?;
    find().is_some_and(|p| p.indexed_at.is_some())
}

/// `text` with `note` before it, or inside it when it is a JSON answer.
pub fn with_note(text: String, note: Option<String>) -> String {
    let Some(note) = note.filter(|_| !text.is_empty()) else { return text };
    if text.starts_with('{')
        && let Ok(mut answer) = serde_json::from_str::<serde_json::Value>(&text)
    {
        let plain = note.trim_start_matches("note: ");
        match answer.pointer_mut("/coverage/notes").and_then(|notes| notes.as_array_mut()) {
            Some(notes) => notes.push(plain.into()),
            None => answer["note"] = plain.into(),
        }
        for (field, value) in [("/stale", true), ("/coverage/complete", false)] {
            if let Some(at) = answer.pointer_mut(field) {
                *at = value.into();
            }
        }
        return answer.to_string();
    }
    format!("{note}\n{text}")
}

/// A handle names a row of one checkout. This says so when that is another checkout of this
/// repository.
pub fn handle_note(c: &Connection, cwd: &Path, target: &str) -> Option<String> {
    let id = i64::from_str_radix(target.trim_start_matches('~').get(2..)?, 16).ok()?;
    if !matches!(target.trim_start_matches('~').get(..2)?, "c:" | "s:" | "f:" | "d:") {
        return None;
    }
    let pid: i64 = c.query_row("SELECT project_id FROM node WHERE id = ?1", [id], |r| r.get(0)).ok()?;
    let own = project(c, cwd).ok()??;
    if own.id == pid {
        return None;
    }
    let other = project::by_id(c, pid)?;
    let common = |root: &Path| project::locate(root).common_dir;
    let same = common(&other.root).is_some_and(|dir| Some(dir) == project::locate(cwd).common_dir);
    same.then(|| format!("note: {target} is a row of another checkout of this repository, {}.", query::one_line(&other.name)))
}

// ---------------------------------------------------------------- the first index of a worktree

fn failure_path(root: &Path) -> PathBuf {
    let id = crate::tsindex::content_hash(root.as_os_str().as_encoded_bytes());
    db::home().join("locks").join(format!("worktree-{id}.failed"))
}

/// Keep why the first index of the worktree at `root` failed, for the queries of the next minute.
pub(crate) fn record_failure(root: &Path, reason: &str) {
    let path = failure_path(root);
    let _ = std::fs::create_dir_all(db::home().join("locks"));
    let _ = std::fs::write(path, reason);
}

fn failure(root: &Path) -> Option<String> {
    let path = failure_path(root);
    let age = std::fs::metadata(&path).ok()?.modified().ok()?.elapsed().unwrap_or_default();
    if age > RETRY_AFTER {
        let _ = std::fs::remove_file(&path);
        return None;
    }
    std::fs::read_to_string(path).ok()
}

/// Give the linked worktree at `root` an index, within the limits of automatic indexing.
pub(crate) fn first_index(root: &Path, wait: Duration) -> Result<(), String> {
    if !db::can_write() {
        return Err("the store is read-only here, so this worktree cannot get an index".into());
    }
    if project::unsafe_auto_root(root) {
        return Err("it is the home directory".into());
    }
    if let Some(reason) = failure(root) {
        return Err(reason);
    }
    let started = Instant::now();
    let exe = bg::fox_exe().ok_or("this program cannot start `fox`")?;
    use std::os::unix::process::CommandExt;
    let mut child = Command::new(exe)
        .args(["_mcp-index", "worktree"])
        .current_dir(root)
        .env("RAYON_NUM_THREADS", bg::FIRST_INDEX_THREADS.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .map_err(|e| format!("its index run did not start: {e}"))?;
    let loc = project::locate_checkout(root);
    let mut pause = Duration::from_millis(2);
    loop {
        // The run also drops the rows of deleted worktrees, which no answer has to wait for.
        if own_index(&loc) {
            std::thread::spawn(move || child.wait());
            return Ok(());
        }
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(_)) | Err(_) => return Err(failure(root).unwrap_or_else(|| "its index run stopped".into())),
            Ok(None) if started.elapsed() >= wait => break,
            Ok(None) => std::thread::sleep(pause),
        }
        pause = (pause * 2).min(Duration::from_millis(20));
    }
    std::thread::spawn(move || child.wait());
    Err("its first index is still being built, so ask again soon".into())
}

/// The files of the worktree at `root` that differ from what the index of `main` holds.
fn differences(c: &Connection, main: &Project, root: &Path) -> Option<String> {
    let known = known_files(c, main.id).ok()?;
    let hashes: HashMap<String, String> = c
        .prepare("SELECT path, hash FROM ts_file WHERE project_id = ?1")
        .ok()?
        .query_map([main.id], |r| Ok((r.get(0)?, r.get(1)?)))
        .ok()?
        .flatten()
        .collect();
    let overrides = Arc::new(inventory::overrides_for(&main.name));
    let here: HashMap<String, u64> = inventory::walk(root, &overrides, None)
        .entries
        .into_iter()
        .filter(|e| e.rel != ".git" && classify_file(&e.rel, e.size, &overrides) != Tier::Skip)
        .map(|e| (e.rel, e.size))
        .collect();
    let by_content = here.values().sum::<u64>() <= COMPARE_MAX;
    let read = |root: &Path, path: &str| std::fs::read(root.join(path)).ok();
    let mut found: Vec<(String, Change)> = crate::account::pool().install(|| {
        known
            .par_iter()
            .filter_map(|(path, &(size, _))| {
                let change = match here.get(path) {
                    None => Change::Gone,
                    Some(&now) if now as i64 != size => Change::Edited,
                    Some(_) if !by_content => return None,
                    Some(_) => {
                        let text = read(root, path)?;
                        let same = match hashes.get(path) {
                            Some(hash) => crate::tsindex::content_hash(&text) == *hash,
                            None => read(&main.root, path).is_some_and(|other| other == text),
                        };
                        if same {
                            return None;
                        }
                        Change::Edited
                    }
                };
                Some((path.clone(), change))
            })
            .collect()
    });
    found.extend(here.into_keys().filter(|path| !known.contains_key(path)).map(|path| (path, Change::New)));
    let by = if by_content { "" } else { ", compared by size only" };
    Some(if found.is_empty() {
        format!("No file differs{by}.")
    } else {
        format!("{} differ here{by}: {}.", files(found.len()), named(&mut found))
    })
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Change {
    Gone,
    New,
    Edited,
}

fn files(n: usize) -> String {
    format!("{n} file{}", if n == 1 { "" } else { "s" })
}

fn named(found: &mut [(String, Change)]) -> String {
    found.sort_by(|a, b| (a.1, &a.0).cmp(&(b.1, &b.0)));
    let mut shown: Vec<String> = found
        .iter()
        .take(NAMED)
        .map(|(path, change)| {
            let path = query::one_line(path);
            match change {
                Change::Gone => format!("{path} (deleted)"),
                Change::New => format!("{path} (new)"),
                Change::Edited => path.into_owned(),
            }
        })
        .collect();
    if found.len() > NAMED {
        shown.push(format!("+{} more", found.len() - NAMED));
    }
    shown.join(", ")
}

/// Each indexed file with its size and time.
fn known_files(c: &Connection, pid: i64) -> Result<HashMap<String, (i64, i64)>> {
    let mut q = c.prepare("SELECT path, COALESCE(size, -1), COALESCE(mtime, -1) FROM node WHERE project_id = ?1 AND kind = 'file'")?;
    let rows = q.query_map([pid], |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?))))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}
