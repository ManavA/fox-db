//! What a query does before it reads the index: a linked worktree gets an index of its own, and
//! files that changed since the last index run are indexed again. Both have a time limit. Past it
//! the answer carries a note that says what is wrong with it.

use crate::project::{self, Located, Project};
use crate::tiers::{Tier, classify_file};
use crate::tree::{self, Tree};
use crate::{bg, db, inventory, query};
use anyhow::Result;
use rayon::prelude::*;
use rusqlite::{Connection, params};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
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

/// The answer of `ask` for the files as they are, and its note. Nearly always nothing changed, so
/// `ask` runs beside the check, and once more only when something did. It must leave no trace.
pub fn beside<T>(cwd: &Path, first: Duration, changed: Duration, mut ask: impl FnMut() -> T) -> (T, Option<String>) {
    if let Some(check) = start_check(cwd) {
        let answer = ask();
        if check.recv_timeout(changed) == Ok(true) {
            return (answer, None);
        }
    }
    let note = prepare(cwd, first, changed);
    (ask(), note)
}

/// The index run it compares with is read here, so an answer that starts later is at least as new.
fn start_check(cwd: &Path) -> Option<std::sync::mpsc::Receiver<bool>> {
    let loc = project::locate_checkout(cwd);
    if loc.kind == "huge" || switched_off() {
        return None;
    }
    let (c, p) = own_index(&loc)?;
    let (at, rules) = (walked(&c, p.id)?, rule_files(&c, &p));
    let (send, receive) = std::sync::mpsc::channel();
    std::thread::spawn(move || send.send(tree::unchanged(p.id, at, &p.root, &rules)));
    Some(receive)
}

fn switched_off() -> bool {
    std::env::var(NO_REFRESH).is_ok_and(|v| !matches!(v.as_str(), "" | "0"))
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

/// [`prepare`] for a question about `target`. Also returns the handle that took its place when its
/// file was indexed again.
pub fn prepare_for(cwd: &Path, target: &str, first: Duration, changed: Duration) -> (Option<String>, Option<String>) {
    let note = prepare(cwd, first, changed);
    match about(cwd, target, changed) {
        Some((current, about)) => (current, about.or(note)),
        None => (None, note),
    }
}

/// What to say about a handle that names no row of this checkout. A handle of another checkout
/// is answered from that one's files, so its index has to match them too.
fn about(cwd: &Path, target: &str, changed: Duration) -> Option<(Option<String>, Option<String>)> {
    use crate::handles::Now;
    crate::handles::code_id(target)?;
    let shown = query::one_line(target);
    let c = db::open_ro_without_migration()?;
    let own = project(&c, cwd).ok()??;
    let mut projects = vec![own.id];
    projects.extend(project::checkouts(&c, &project::locate_checkout(cwd)).ok()?);
    let mut now = crate::handles::current(&c, &projects, target)?;
    let mut late = None;
    if let Now::Here(pid) | Now::Moved(pid, _) = now
        && pid != own.id
        && let Some(other) = project::by_id(&c, pid).filter(|p| p.indexed_at.is_some() && p.kind != "huge" && p.root.is_dir())
    {
        late = refresh(&c, &other, changed);
        now = crate::handles::current(&db::open_ro_without_migration()?, &[pid], target)?;
    }
    let (pid, current) = match now {
        Now::Here(pid) => (pid, None),
        Now::Moved(pid, handle) => (pid, Some(handle)),
        Now::Unknown => {
            return Some((
                None,
                Some(format!("note: {shown} is from an older index and cannot be matched for certain, so look it up again.")),
            ));
        }
    };
    if pid == own.id {
        return Some((current, None));
    }
    let of = if projects.contains(&pid) { "another checkout of this repository" } else { "another project" };
    let name = project::by_id(&c, pid)?.name;
    let late = late.map(|late| format!(" {}", late.trim_start_matches("note: "))).unwrap_or_default();
    Some((current, Some(format!("note: {shown} is a row of {of}, {}.{late}", query::one_line(&name)))))
}

/// The project that holds the row `target` names, or the one that answers in `cwd`.
pub(crate) fn project_of(c: &Connection, cwd: &Path, target: &str) -> Result<Option<Project>> {
    match crate::handles::current(c, &[], target) {
        Some(crate::handles::Now::Here(pid)) => Ok(project::by_id(c, pid)),
        _ => project(c, cwd),
    }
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
    tree::read_regular(&path, 1 << 20)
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
    let loc = project::locate_checkout(root);
    let marker = failure_path(root).with_extension("lock");
    let start = || {
        let mut run = Command::new(bg::fox_exe()?);
        run.args(["_mcp-index", "worktree"]).current_dir(root).env("RAYON_NUM_THREADS", bg::FIRST_INDEX_THREADS.to_string());
        Some(run)
    };
    bg::start_once(&marker, || own_index(&loc).is_some() || bg::runs(&marker), start)
        .map_err(|e| format!("its index run did not start: {e}"))?;
    let mut pause = Duration::from_millis(2);
    loop {
        let runs = bg::runs(&marker);
        // The run also drops the rows of deleted worktrees, which no answer has to wait for.
        if own_index(&loc).is_some() {
            return Ok(());
        }
        if !runs {
            return Err(failure(root).unwrap_or_else(|| "its index run stopped".into()));
        }
        if started.elapsed() >= wait {
            return Err("its first index is still being built, so ask again soon".into());
        }
        std::thread::sleep(pause);
        pause = (pause * 2).min(Duration::from_millis(20));
    }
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum Change {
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

/// The index run that `tree` records name.
fn walked(c: &Connection, pid: i64) -> Option<i64> {
    c.query_row("SELECT v FROM meta WHERE k = 'walked:' || ?1", [pid], |r| r.get(0)).ok()
}

pub(crate) fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

/// Files outside the tree whose change can alter what a walk takes, the tier rules first.
pub(crate) fn rule_files(c: &Connection, p: &Project) -> Vec<PathBuf> {
    std::iter::once(tier_rules(c, p)).chain(crate::rules::outside_files(&p.root)).collect()
}

fn tier_rules(c: &Connection, p: &Project) -> PathBuf {
    db::home().join("projects").join(format!("{}.toml", project::settings_name(c, p)))
}

/// The hash of the text the index read of a code file. Other files have none.
fn text_hash(c: &Connection, p: &Project, path: &str) -> Option<String> {
    c.prepare_cached("SELECT hash FROM ts_file WHERE project_id = ?1 AND path = ?2")
        .and_then(|mut q| q.query_row(params![p.id, path], |r| r.get(0)))
        .ok()
}

/// Whether a file with the size and time it had, but another change time, has another text than
/// the one with `hash`. Without a hash it counts as edited, unless its change time was not known
/// `before`.
fn text_changed(root: &Path, path: &str, before: i64, hash: Option<&str>) -> bool {
    let Some(hash) = hash else { return before != tree::UNKNOWN };
    !crate::guard::is_source_file(root, path)
        || std::fs::read(root.join(path)).map_or(true, |text| crate::tsindex::content_hash(&text) != *hash)
}

/// The files of a new walk that changed since the last one although their size and time did not.
pub(crate) fn resaved<'a>(c: &Connection, p: &Project, files: impl Iterator<Item = &'a inventory::Entry>) -> Result<HashSet<String>> {
    let Some(tree) = walked(c, p.id).and_then(|at| Tree::read(p.id, at)) else { return Ok(HashSet::new()) };
    let changed = files.filter(|e| {
        tree.files.get(&e.rel).is_some_and(|was| {
            (was.size, was.mtime) == (e.size as i64, e.mtime)
                && was.ctime != e.ctime
                && text_changed(&p.root, &e.rel, was.ctime, text_hash(c, p, &e.rel).as_deref())
        })
    });
    Ok(changed.map(|e| e.rel.clone()).collect())
}

/// The tree of a project next to its index.
pub(crate) struct Look {
    pub(crate) found: Vec<(String, Change)>,
    /// What is known of the files, from the index run.
    pub(crate) tree: Tree,
    touched: Vec<String>,
    rules_moved: bool,
    /// The folders as they are now, when `tree` is out of date about them.
    dirs: Option<Vec<String>>,
    looked: i64,
}

/// Whether the folder at `path`, `dir` in the project, holds something that is not known as the
/// file or folder it is.
fn has_unknown(path: &Path, dir: &str, files: &HashMap<String, tree::Stamp>, dirs: &HashSet<String>) -> bool {
    let entries = match std::fs::read_dir(path) {
        Ok(entries) => entries,
        Err(e) => return e.kind() != std::io::ErrorKind::NotFound,
    };
    let mut rel = if dir.is_empty() { String::new() } else { format!("{dir}/") };
    let start = rel.len();
    for entry in entries {
        let Ok(entry) = entry else { return true };
        let name = entry.file_name();
        let (Some(name), Ok(kind)) = (name.to_str(), entry.file_type()) else { return true };
        rel.truncate(start);
        rel.push_str(name);
        let known = if kind.is_dir() { dirs.contains(&rel) } else { kind.is_file() && files.contains_key(&rel) };
        if !known {
            return true;
        }
    }
    false
}

/// Compare the tree at `root` with `tree`. It lists only folders that changed; all of them when
/// `whole`, or when a rule file changed.
fn look_around(root: &Path, tiers: PathBuf, mut tree: Tree, whole: bool) -> Look {
    let looked = tree::now_ns();
    let at = |dir: &str| if dir.is_empty() { root.to_path_buf() } else { root.join(dir) };
    let (seen, moved): (Vec<(String, tree::Seen)>, Vec<&str>) = crate::account::pool().install(|| {
        let files = || {
            let seen = |(path, known): (&String, &tree::Stamp)| match tree::look(&root.join(path), known) {
                tree::Seen::Same => None,
                other => Some((path.clone(), other)),
            };
            tree.files.par_iter().filter_map(seen).collect()
        };
        rayon::join(files, || {
            tree.dirs.par_iter().filter(|(dir, time)| tree::changed_at(&at(dir)) != *time).map(|(dir, _)| dir.as_str()).collect()
        })
    });
    let (mut found, mut touched) = (Vec::new(), Vec::new());
    for (path, seen) in seen {
        match seen {
            tree::Seen::Touched => touched.push(path),
            tree::Seen::Gone => found.push((path, Change::Gone)),
            _ => found.push((path, Change::Edited)),
        }
    }
    // Git's configuration names some of them, so another file can take the place of one.
    let rules: Vec<PathBuf> = std::iter::once(tiers).chain(crate::rules::outside_files(root)).collect();
    let rules_moved =
        !tree.rules.iter().map(|(path, _)| path).eq(&rules) || tree.rules.iter().any(|(path, time)| tree::changed_at(path) != *time);
    let moved: HashSet<String> = moved.into_iter().map(str::to_owned).collect();
    tree.rules = rules.into_iter().map(|path| (path, tree::UNKNOWN)).collect();
    let whole = whole || rules_moved;
    if !whole && moved.is_empty() {
        return Look { found, tree, touched, rules_moved, dirs: None, looked };
    }
    // A folder changes with every file saved in it. Only a name the record lacks needs the rules.
    let known: HashSet<String> = tree.dirs.iter().map(|(dir, _)| dir.clone()).collect();
    if !whole {
        let gone = |path: &String| moved.contains(path.rsplit_once('/').map_or("", |(dir, _)| dir));
        tree.unnamed.retain(|path| !gone(path));
    }
    let strange: Vec<&String> = if whole {
        vec![]
    } else {
        crate::account::pool().install(|| moved.par_iter().filter(|dir| has_unknown(&at(dir), dir, &tree.files, &known)).collect())
    };
    if !whole && strange.is_empty() {
        return Look { found, touched, rules_moved, dirs: Some(known.into_iter().collect()), looked, tree };
    }
    let keep = (!whole).then(|| {
        let mut enter: HashSet<String> = HashSet::new();
        for dir in strange {
            let mut dir = dir.as_str();
            while enter.insert(dir.to_string()) {
                let Some((up, _)) = dir.rsplit_once('/') else { break };
                dir = up;
            }
        }
        let known = known.clone();
        Arc::new(move |rel: &str| !known.contains(rel) || enter.contains(rel)) as inventory::Keep
    });
    let overrides = Arc::new(tree.rules.first().map_or_else(Default::default, |(path, _)| crate::tiers::Overrides::load(path)));
    let walk = inventory::walk(root, &overrides, keep);
    let taken: HashSet<&str> =
        walk.entries.iter().filter(|e| classify_file(&e.rel, e.size, &overrides) != Tier::Skip).map(|e| e.rel.as_str()).collect();
    if whole {
        let gone: HashSet<&String> = found.iter().map(|(path, _)| path).collect();
        let left_out: Vec<_> = tree.files.keys().filter(|path| !taken.contains(path.as_str()) && !gone.contains(path)).cloned().collect();
        found.extend(left_out.into_iter().map(|path| (path, Change::Edited)));
    }
    found.extend(taken.iter().filter(|path| !tree.files.contains_key(**path)).map(|path| (path.to_string(), Change::New)));
    let mut dirs: HashSet<String> = walk.dirs.iter().cloned().collect();
    if whole {
        tree.unnamed.clear();
    } else {
        dirs.extend(known);
    }
    // The walk also passes the folders above the strange ones, whose names are still on the list.
    tree.unnamed.extend(walk.unnamed);
    tree.unnamed.sort();
    tree.unnamed.dedup();
    Look { found, tree, touched, rules_moved, dirs: Some(dirs.into_iter().collect()), looked }
}

/// The result of `work`, unless it takes longer than `limit`. A slow disk can hold any call up, and
/// nothing can interrupt it, so the work goes on in a thread of its own.
fn within<T: Send + 'static>(limit: Duration, work: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    let (send, receive) = std::sync::mpsc::channel();
    std::thread::spawn(move || send.send(work()));
    receive.recv_timeout(limit).ok()
}

/// What an index run of `p` would read again, add or drop. None when finding out takes longer
/// than `limit`.
pub(crate) fn look(c: &Connection, p: &Project, limit: Duration) -> Result<Option<Look>> {
    let at = walked(c, p.id);
    let recorded = at.and_then(|at| Tree::read(p.id, at));
    let whole = recorded.is_none();
    let tree = match recorded {
        Some(tree) => tree,
        None => Tree {
            walked: at.unwrap_or_default(),
            rules: vec![],
            dirs: vec![],
            unnamed: vec![],
            files: known_files(c, p.id)?
                .into_iter()
                .map(|(path, (size, mtime))| (path, tree::Stamp { size, mtime, ctime: tree::UNKNOWN }))
                .collect(),
        },
    };
    let (root, tiers) = (p.root.clone(), tier_rules(c, p));
    let started = Instant::now();
    let Some(mut look) = within(limit, move || look_around(&root, tiers, tree, whole)) else { return Ok(None) };
    if look.rules_moved || whole {
        let overrides = crate::tiers::Overrides::load(&look.tree.rules[0].0);
        let mut q = c.prepare("SELECT path, COALESCE(size, 0), tier FROM node WHERE project_id = ?1 AND kind = 'file'")?;
        let rows = q.query_map([p.id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?)))?;
        let known: HashSet<String> = look.found.iter().map(|(path, _)| path.clone()).collect();
        for (path, size, tier) in rows.flatten() {
            if classify_file(&path, size as u64, &overrides) as i64 != tier && !known.contains(&path) {
                look.found.push((path, Change::Edited));
            }
        }
    }
    if !look.touched.is_empty() {
        let root = p.root.clone();
        let read: Vec<(String, i64, Option<String>)> =
            look.touched.iter().map(|path| (path.clone(), look.tree.files[path].ctime, text_hash(c, p, path))).collect();
        let changed = within(limit.saturating_sub(started.elapsed()), move || {
            let changed = |(path, before, hash): &(String, i64, Option<String>)| text_changed(&root, path, *before, hash.as_deref());
            crate::account::pool()
                .install(|| read.into_par_iter().filter(changed).map(|(path, ..)| (path, Change::Edited)).collect::<Vec<_>>())
        });
        let Some(changed) = changed else { return Ok(None) };
        look.found.extend(changed);
    }
    Ok(Some(look))
}

/// Nothing changed: write down the times seen, so the next look has less to do.
fn settle(p: &Project, look: Look) {
    if look.dirs.is_none() && look.touched.is_empty() || !db::can_write() {
        return;
    }
    let mut tree = look.tree;
    if tree.walked == 0 {
        // An older Fox did not name its index runs.
        tree.walked = now_ms();
        if !db::open_rw_hook().is_ok_and(|w| record_walk(&w, p.id, tree.walked).is_ok()) {
            return;
        }
    }
    if let Some(dirs) = look.dirs {
        tree.dirs = dirs.into_iter().map(|dir| (dir, tree::UNKNOWN)).collect();
    }
    tree.stamp_again(&p.root, look.looked, &look.touched.into_iter().collect());
    tree.write(p.id);
}

/// Files that an index run left as they were. Trying again at every query would not help.
pub(crate) fn settled_path(pid: i64) -> PathBuf {
    db::home().join("locks").join(format!("unindexed-{pid}"))
}

fn signature(root: &Path, found: &[(String, Change)]) -> String {
    let mut rows: Vec<String> = found
        .iter()
        .map(|(path, change)| {
            let stamp =
                std::fs::symlink_metadata(root.join(path)).map(|md| (md.len(), inventory::mtime_ms(&md), inventory::ctime_ns(&md))).ok();
            format!("{path}\0{}\0{stamp:?}", *change as u8)
        })
        .collect();
    rows.sort();
    crate::tsindex::content_hash(rows.join("\n").as_bytes())
}

/// `FOXDB_NO_REFRESH=1`: answer from the index as it is.
const NO_REFRESH: &str = "FOXDB_NO_REFRESH";

fn refresh(c: &Connection, p: &Project, wait: Duration) -> Option<String> {
    if switched_off() {
        return None;
    }
    // Nearly always nothing changed, and that is quick to see.
    if let Some(at) = walked(c, p.id) {
        let (pid, root, rules) = (p.id, p.root.clone(), rule_files(c, p));
        if within(wait, move || tree::unchanged(pid, at, &root, &rules)) == Some(true) {
            return None;
        }
    }
    refresh_with(p, wait, |wait| look(c, p, wait))
}

fn refresh_with(p: &Project, wait: Duration, mut look: impl FnMut(Duration) -> Result<Option<Look>>) -> Option<String> {
    let started = Instant::now();
    let late = || Some("note: the files could not be compared with the index in time, so this answer may be out of date.".into());
    let Some(first) = look(wait).ok()? else { return late() };
    if first.found.is_empty() {
        settle(p, first);
        return None;
    }
    let mut found = first.found;
    let out_of_date = |found: &mut Vec<(String, Change)>, next: &str| {
        Some(format!("note: the index is out of date for {}: {}. {next}", files(found.len()), named(found)))
    };
    if !db::can_write() {
        return out_of_date(&mut found, "The store is read-only here.");
    }
    let skipped = tree::read_regular(&settled_path(p.id), 1 << 20).unwrap_or_default();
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
        let Some(again) = look(CHANGED_WAIT).ok()? else { return late() };
        found = again.found;
        if signature(&p.root, &found) != before {
            continue;
        }
        if !ours || bg::failed(p.id) {
            return out_of_date(&mut found, "It could not be updated; run `fox index`.");
        }
        tree::replace(&settled_path(p.id), &before);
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
    use super::*;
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

    #[test]
    fn a_look_at_the_tree_ends_at_its_limit() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("a.py"), "x = 1\n").unwrap();
        let c = Connection::open_in_memory().unwrap();
        db::migrate(&c).unwrap();
        let p = project::ensure(&c, &project::locate(tmp.path())).unwrap();
        assert!(look(&c, &p, Duration::ZERO).unwrap().is_none());
        let found = look(&c, &p, CHANGED_WAIT).unwrap().unwrap().found;
        assert_eq!(found, [("a.py".to_string(), Change::New)]);
        // The first look sees the file, and the one after the index run takes too long.
        let mut limits = [CHANGED_WAIT, Duration::ZERO].into_iter();
        let note = refresh_with(&p, CHANGED_WAIT, |_| look(&c, &p, limits.next().unwrap()));
        assert!(note.is_some_and(|note| note.contains("could not be compared")));
    }
}
