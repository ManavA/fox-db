//! What a query does before it reads the index: a linked worktree gets an index of its own, and
//! files that changed since the last index run are indexed again. Both have a time limit. Past it
//! the answer carries a note that says what is wrong with it.

use crate::project::{self, Located, Project};
use crate::tiers::{Tier, classify_file};
use crate::{bg, db, inventory, query};
use anyhow::Result;
use rayon::prelude::*;
use rusqlite::{Connection, params};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Longest a command or an MCP call waits for the first index of a linked worktree.
pub const FIRST_WAIT: Duration = Duration::from_secs(20);
/// Longest an answer waits for changed files.
pub const CHANGED_WAIT: Duration = Duration::from_secs(3);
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

/// Make the index match the files of the checkout at `cwd`. What an answer has to say about
/// itself when that did not work.
pub fn prepare(cwd: &Path, first: Duration, changed: Duration) -> Option<String> {
    let loc = project::locate_checkout(cwd);
    if loc.kind == "huge" {
        return None;
    }
    let own = own_index(&loc);
    if let Some((c, p)) = own {
        return refresh(&c, &p, changed);
    }
    let root = loc.linked_root.as_deref()?;
    let Err(reason) = first_index(root, first) else { return None };
    let c = db::open_ro_without_migration()?;
    let main = project(&c, cwd).ok()??;
    if main.root == loc.root {
        return own_index(&loc).is_none().then(|| format!("note: this linked worktree has no index: {reason}"));
    }
    Some(format!(
        "note: answered from the main checkout, not from this worktree: {reason}. {}",
        differences(&c, &main, root).unwrap_or_else(|| "The files that differ could not be compared.".into())
    ))
}

/// The same for a hook, which has no time to wait for a first index: false when the checkout has
/// no index of its own yet. That index is then being built.
pub(crate) fn prepare_hook(cwd: &Path) -> (bool, Option<String>) {
    let note = prepare(cwd, Duration::ZERO, Duration::from_millis(500));
    let loc = project::locate_checkout(cwd);
    (loc.linked_root.is_none() || own_index(&loc).is_some(), note)
}

/// Whether the checkout at `cwd` has an index of its own within `wait`.
pub(crate) fn has_own_index(cwd: &Path, wait: Duration) -> bool {
    let loc = project::locate_checkout(cwd);
    loc.linked_root.as_ref().is_none_or(|root| own_index(&loc).is_some() || first_index(root, wait).is_ok())
}

fn own_index(loc: &Located) -> Option<(Connection, Project)> {
    let c = db::open_ro_without_migration()?;
    let p = project::find(&c, loc).ok()??;
    (p.indexed_at.is_some() && p.kind != "huge").then_some((c, p))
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

/// `target`, or the handle that took its place when its file was indexed again.
pub fn current_target(cwd: &Path, target: &str) -> Option<String> {
    let c = db::open_ro_without_migration()?;
    crate::handles::current(&c, project(&c, cwd).ok()??.id, target)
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
        if own_index(&loc).is_some() {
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

// ---------------------------------------------------------------- changed files

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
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

/// When the last index run began to look at the tree, in ms.
pub(crate) fn record_walk(c: &Connection, pid: i64, at: i64) -> Result<()> {
    c.execute("INSERT OR REPLACE INTO meta(k, v) VALUES ('walked:' || ?1, ?2)", params![pid, at])?;
    Ok(())
}

/// From when on a changed directory may hold files the index has not seen, in ms.
pub(crate) fn walked(c: &Connection, pid: i64) -> Option<i64> {
    // Kernel file times trail the clock by up to one tick.
    const TICK_MS: i64 = 20;
    c.query_row("SELECT v FROM meta WHERE k = 'walked:' || ?1", [pid], |r| r.get::<_, i64>(0)).ok().map(|at| at - TICK_MS)
}

pub(crate) fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

/// The files of `p` that an index run would read again, add or drop. It looks at every known file
/// and directory, and lists only directories that changed since the last run.
fn changes(c: &Connection, p: &Project) -> Result<Vec<(String, Change)>> {
    let since = walked(c, p.id).unwrap_or(0);
    let known = known_files(c, p.id)?;
    let mut dirs: HashSet<&str> = HashSet::from([""]);
    for path in known.keys() {
        let mut path = path.as_str();
        while let Some((up, _)) = path.rsplit_once('/') {
            if !dirs.insert(up) {
                break;
            }
            path = up;
        }
    }
    let newer = |path: &Path| std::fs::metadata(path).is_ok_and(|md| inventory::mtime_ms(&md) >= since);
    let (mut found, moved): (Vec<(String, Change)>, Vec<&str>) = crate::account::pool().install(|| {
        rayon::join(
            || {
                known
                    .par_iter()
                    .filter_map(|(path, &(size, mtime))| {
                        let change = match std::fs::symlink_metadata(p.root.join(path)) {
                            Ok(md) if !md.is_file() => Change::Gone,
                            Ok(md) if md.len() as i64 == size && inventory::mtime_ms(&md) == mtime => return None,
                            Ok(_) => Change::Edited,
                            Err(_) => Change::Gone,
                        };
                        Some((path.clone(), change))
                    })
                    .collect()
            },
            || dirs.par_iter().copied().filter(|dir| newer(&p.root.join(dir))).collect(),
        )
    });
    let overrides_path = db::home().join("projects").join(format!("{}.toml", p.name));
    let rules_moved = newer(&overrides_path)
        || newer(&p.root.join(".git/info/exclude"))
        || ignore::gitignore::gitconfig_excludes_path().is_some_and(|path| newer(&path));
    if moved.is_empty() && !rules_moved {
        return Ok(found);
    }
    let keep = (!rules_moved).then(|| {
        let mut enter: HashSet<String> = HashSet::new();
        for dir in &moved {
            let mut dir = *dir;
            while enter.insert(dir.to_string()) {
                let Some((up, _)) = dir.rsplit_once('/') else { break };
                dir = up;
            }
        }
        let known: HashSet<String> = dirs.iter().map(|dir| dir.to_string()).collect();
        Arc::new(move |rel: &str| !known.contains(rel) || enter.contains(rel)) as inventory::Keep
    });
    let overrides = Arc::new(inventory::overrides_for(&p.name));
    let walk = inventory::walk(&p.root, &overrides, keep);
    found.extend(
        walk.entries
            .into_iter()
            .filter(|e| !known.contains_key(&e.rel) && classify_file(&e.rel, e.size, &overrides) != Tier::Skip)
            .map(|e| (e.rel, Change::New)),
    );
    Ok(found)
}

/// Files that an index run left as they were. Trying again at every query would not help.
pub(crate) fn settled_path(pid: i64) -> PathBuf {
    db::home().join("locks").join(format!("unindexed-{pid}"))
}

fn signature(root: &Path, found: &[(String, Change)]) -> String {
    let mut rows: Vec<String> = found
        .iter()
        .map(|(path, change)| {
            let stamp = std::fs::symlink_metadata(root.join(path)).map(|md| (md.len(), inventory::mtime_ms(&md))).ok();
            format!("{path}\0{}\0{stamp:?}", *change as u8)
        })
        .collect();
    rows.sort();
    crate::tsindex::content_hash(rows.join("\n").as_bytes())
}

/// `FOXDB_NO_REFRESH=1`: answer from the index as it is.
const NO_REFRESH: &str = "FOXDB_NO_REFRESH";

fn refresh(c: &Connection, p: &Project, wait: Duration) -> Option<String> {
    if std::env::var(NO_REFRESH).is_ok_and(|v| !matches!(v.as_str(), "" | "0")) {
        return None;
    }
    let (started, at) = (Instant::now(), now_ms());
    let mut found = changes(c, p).ok()?;
    if found.is_empty() {
        // An older Fox did not say when it looked at the tree. Without that, each query walks it.
        if walked(c, p.id).is_none()
            && db::can_write()
            && let Ok(w) = db::open_rw_hook()
        {
            let _ = record_walk(&w, p.id, at);
        }
        return None;
    }
    let out_of_date = |found: &mut Vec<(String, Change)>, next: &str| {
        Some(format!("note: the index is out of date for {}: {}. {next}", files(found.len()), named(found)))
    };
    if !db::can_write() {
        return out_of_date(&mut found, "The store is read-only here.");
    }
    let skipped = std::fs::read_to_string(settled_path(p.id)).unwrap_or_default();
    // A run that began before the last edit may miss it, so look again after each.
    while !found.is_empty() {
        let before = signature(&p.root, &found);
        if before == skipped {
            return None;
        }
        let ours = bg::spawn_background_index(p, true);
        if !bg::await_index(p.id, wait.saturating_sub(started.elapsed())) {
            return out_of_date(&mut found, "It is being updated; ask again soon.");
        }
        found = changes(c, p).ok()?;
        if signature(&p.root, &found) != before {
            continue;
        }
        if !ours || bg::failed(p.id) {
            return out_of_date(&mut found, "It could not be updated; run `fox index`.");
        }
        let _ = std::fs::write(settled_path(p.id), before);
        return None;
    }
    None
}

/// Whether the file of a row is gone, while its project's folder is still there.
pub(crate) fn is_gone(root: &Path, path: &str) -> bool {
    std::fs::symlink_metadata(root.join(path))
        .is_err_and(|e| matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory))
        && root.is_dir()
}

#[cfg(test)]
mod tests {
    use super::with_note;
    use serde_json::{Value, json};

    #[test]
    fn a_note_leads_the_text_or_joins_the_fields_a_json_answer_has() {
        let add = |text: &str| with_note(text.to_string(), Some("note: two files differ".into()));
        assert_eq!(add("1 call\n"), "note: two files differ\n1 call\n");
        assert_eq!(add(""), "");
        let parsed = |text: Value| serde_json::from_str::<Value>(&add(&text.to_string())).unwrap();
        assert_eq!(parsed(json!({"rows": []})), json!({"rows": [], "note": "two files differ"}));
        assert_eq!(
            parsed(json!({"stale": false, "coverage": {"complete": true, "notes": ["a"]}})),
            json!({"stale": true, "coverage": {"complete": false, "notes": ["a", "two files differ"]}})
        );
    }
}
