//! The checkouts of one repository: the current one, the main one, linked worktrees with work on
//! them, or revisions someone named. Read with Git plumbing that writes nothing.

use crate::agents::Agent;
use crate::db;
use anyhow::{Context, Result, bail};
use rayon::prelude::*;
use rusqlite::Connection;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Most checkouts of one answer.
pub const MAX_CHECKOUTS: usize = 12;
/// Without `all`, a checkout untouched for longer is left out.
pub const IDLE_DAYS: i64 = 14;

#[derive(Debug, Clone, Serialize)]
pub struct AgentRow {
    pub id: String,
    pub harness: String,
    pub role: Option<String>,
    pub status: String,
    pub seen: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Checkout {
    /// Unique in one answer: the branch, the revision as given, or `detached-<short id>`.
    pub name: String,
    pub branch: Option<String>,
    /// As shown to people; None for a revision that is not checked out.
    pub worktree: Option<String>,
    pub current: bool,
    pub head: String,
    pub dirty: bool,
    pub changed_files: usize,
    pub agents: Vec<AgentRow>,
    #[serde(skip)]
    pub root: Option<PathBuf>,
    #[serde(skip)]
    pub main: bool,
    /// When its work last changed (Unix seconds).
    #[serde(skip)]
    pub touched: i64,
    /// Paths that differ from the merge base with the main checkout, uncommitted ones included.
    #[serde(skip)]
    pub files: BTreeSet<String>,
    /// Uncommitted paths, untracked ones included.
    #[serde(skip)]
    pub uncommitted: BTreeMap<String, Uncommitted>,
}

#[cfg(test)]
impl Checkout {
    pub(crate) fn at(root: &Path) -> Checkout {
        Checkout {
            name: "side".into(),
            branch: None,
            worktree: None,
            current: false,
            head: String::new(),
            dirty: true,
            changed_files: 0,
            agents: Vec::new(),
            root: Some(root.to_path_buf()),
            main: false,
            touched: 0,
            files: BTreeSet::new(),
            uncommitted: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Uncommitted {
    Tracked,
    Untracked,
    /// Both sides of a merge in progress are in the file.
    Unmerged,
}

#[derive(Debug)]
pub struct Checkouts {
    /// The current checkout first, then the main one, then the newest.
    pub list: Vec<Checkout>,
    /// What was left out, in words.
    pub notes: Vec<String>,
    /// The main checkout, or the current one when the main repository is bare.
    pub root: PathBuf,
    pub objects: PathBuf,
}

/// Git for reading: no optional index refresh, no lazy fetch, no prompt, no fsmonitor program,
/// and no repository taken from the environment of a hook that runs Fox.
pub(crate) fn git(dir: &Path) -> Command {
    let mut c = Command::new("git");
    c.arg("-C").arg(dir).args(["-c", "core.fsmonitor=false", "-c", "log.showSignature=false"]);
    for key in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_COMMON_DIR", "GIT_PREFIX"] {
        c.env_remove(key);
    }
    c.env("GIT_LITERAL_PATHSPECS", "1")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null());
    c
}

pub(crate) fn output(c: &mut Command) -> Result<Vec<u8>> {
    let out = c.output().context("cannot run git")?;
    if !out.status.success() {
        bail!("git failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(out.stdout)
}

pub(crate) fn line(c: &mut Command) -> Result<String> {
    Ok(String::from_utf8(output(c)?)?.trim().to_string())
}

/// NUL-separated fields. Names that are not UTF-8 come back lossy.
pub(crate) fn fields(bytes: &[u8]) -> impl Iterator<Item = String> + '_ {
    bytes.split(|b| *b == 0).filter(|f| !f.is_empty()).map(|f| String::from_utf8_lossy(f).into_owned())
}

/// The best common ancestor; None for unrelated histories.
pub(crate) fn merge_base(repo: &Path, a: &str, b: &str) -> Option<String> {
    if a == b {
        return Some(a.to_string());
    }
    line(git(repo).args(["merge-base", a, b])).ok().filter(|id| !id.is_empty())
}

pub(crate) fn commit_of(repo: &Path, rev: &str) -> Result<String> {
    line(git(repo).args(["rev-parse", "--verify", "--quiet", "--end-of-options", &format!("{rev}^{{commit}}")]))
        .map_err(|_| anyhow::anyhow!("no commit named {rev}"))
}

fn iso(ts: i64) -> String {
    let s = ts.rem_euclid(86_400);
    format!("{}T{:02}:{:02}:{:02}Z", crate::mcp::ymd(ts), s / 3600, s % 3600 / 60, s % 60)
}

fn canon(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

#[derive(Default)]
struct Entry {
    root: PathBuf,
    head: Option<String>,
    branch: Option<String>,
    bare: bool,
    prunable: bool,
}

/// `git worktree list --porcelain -z`: the main checkout comes first.
fn entries(porcelain: &[u8]) -> Vec<Entry> {
    let mut out: Vec<Entry> = Vec::new();
    for field in fields(porcelain) {
        let (key, value) = field.split_once(' ').unwrap_or((&field, ""));
        if key == "worktree" {
            out.push(Entry { root: PathBuf::from(value), ..Entry::default() });
            continue;
        }
        let Some(entry) = out.last_mut() else { continue };
        match key {
            "HEAD" => entry.head = Some(value.to_string()).filter(|id| id.bytes().any(|b| b != b'0')),
            "branch" => entry.branch = Some(value.strip_prefix("refs/heads/").unwrap_or(value).to_string()),
            "bare" => entry.bare = true,
            "prunable" => entry.prunable = true,
            _ => {}
        }
    }
    out
}

fn uncommitted(root: &Path) -> Result<BTreeMap<String, Uncommitted>> {
    let out =
        output(git(root).args(["status", "--porcelain=v1", "-z", "--no-renames", "--untracked-files=all", "--ignore-submodules=all"]))?;
    Ok(fields(&out)
        .filter_map(|entry| {
            let (code, path) = (entry.get(..2)?, entry.get(3..)?);
            let kind = match code {
                "??" => Uncommitted::Untracked,
                "DD" | "AU" | "UD" | "UA" | "DU" | "AA" | "UU" => Uncommitted::Unmerged,
                _ => Uncommitted::Tracked,
            };
            // A nested repository, such as a linked worktree, is one entry that ends in a slash.
            (!path.ends_with('/')).then(|| (path.to_string(), kind))
        })
        .collect())
}

fn mtime(path: &Path) -> i64 {
    std::fs::symlink_metadata(path).map_or(0, |md| crate::inventory::mtime_ms(&md) / 1000)
}

/// A checkout's work against `main`, the commit the main checkout is on. None without any.
fn work(repo: &Path, main: Option<&str>, head: &str, root: Option<&Path>) -> Result<(Checkout, bool)> {
    let uncommitted = root.map(uncommitted).transpose()?.unwrap_or_default();
    let mut files: BTreeSet<String> = uncommitted.keys().cloned().collect();
    let base = main.map(|main| merge_base(repo, main, head));
    let ahead = base.as_ref().is_some_and(|base| base.as_deref() != Some(head));
    if let Some(Some(base)) = &base
        && ahead
    {
        files.extend(fields(&output(git(repo).args(["diff-tree", "-r", "--name-only", "--no-renames", "-z", base, head, "--"]))?));
    }
    let edited = root.map_or(0, |root| uncommitted.keys().map(|path| mtime(&root.join(path))).max().unwrap_or(0));
    let dirty = !uncommitted.is_empty();
    let checkout = Checkout {
        name: String::new(),
        branch: None,
        worktree: None,
        current: false,
        head: head.to_string(),
        dirty,
        changed_files: files.len(),
        agents: Vec::new(),
        root: root.map(Path::to_path_buf),
        main: false,
        touched: edited,
        files,
        uncommitted,
    };
    Ok((checkout, dirty || ahead))
}

fn pool() -> Result<rayon::ThreadPool> {
    Ok(rayon::ThreadPoolBuilder::new().num_threads(4).build()?)
}

/// List the checkouts to compare from `cwd`. `revs` replaces the search for worktrees; `all`
/// keeps idle ones. `store` only adds the running agents.
pub fn list(cwd: &Path, store: Option<&Connection>, revs: &[String], all: bool) -> Result<Checkouts> {
    let top = line(git(cwd).args(["rev-parse", "--path-format=absolute", "--show-toplevel"]))
        .map_err(|_| anyhow::anyhow!("not inside a Git checkout"))?;
    let top = canon(Path::new(&top));
    let objects = PathBuf::from(line(git(&top).args(["rev-parse", "--path-format=absolute", "--git-path", "objects"]))?);
    let trees = entries(&output(git(&top).args(["worktree", "list", "--porcelain", "-z"]))?);
    let main_root = trees.first().filter(|e| !e.bare).map(|e| canon(&e.root));
    let main_head = trees.first().and_then(|e| e.head.clone());
    let trees: Vec<Entry> = trees.into_iter().filter(|e| !e.bare && !e.prunable).map(|e| Entry { root: canon(&e.root), ..e }).collect();
    let Some(current) = trees.iter().find(|e| e.root == top) else { bail!("Git does not list this checkout as a worktree") };
    if current.head.is_none() {
        bail!("this checkout has no commit yet");
    }
    let repo = main_root.clone().unwrap_or_else(|| top.clone());
    let mut notes = Vec::new();

    // Agents belong to the innermost checkout that holds their working directory.
    let mut agents: BTreeMap<PathBuf, Vec<Agent>> = BTreeMap::new();
    for agent in store.map(crate::agents::running).transpose()?.unwrap_or_default() {
        let Some(cwd) = agent.cwd.as_deref().map(|dir| canon(Path::new(dir))) else { continue };
        if let Some(tree) = trees.iter().filter(|e| cwd.starts_with(&e.root)).max_by_key(|e| e.root.components().count()) {
            agents.entry(tree.root.clone()).or_default().push(agent);
        }
    }

    let mut wanted: Vec<(&Entry, Option<&String>)> = Vec::new();
    let mut commits: Vec<(&String, String, bool)> = Vec::new();
    if revs.is_empty() {
        wanted.extend(trees.iter().map(|e| (e, None)));
    } else {
        wanted.push((current, None));
        for rev in revs {
            if let Some(tree) = trees.iter().find(|e| e.branch.as_ref() == Some(rev)) {
                if !wanted.iter().any(|(e, _)| e.root == tree.root) {
                    wanted.push((tree, Some(rev)));
                }
            } else if !commits.iter().any(|(seen, ..)| *seen == rev) {
                let branch = commit_of(&repo, &format!("refs/heads/{rev}"));
                let is_branch = branch.is_ok();
                commits.push((rev, branch.or_else(|_| commit_of(&repo, rev))?, is_branch));
            }
        }
    }

    let found: Vec<(&Entry, Result<(Checkout, bool)>)> = pool()?.install(|| {
        wanted
            .par_iter()
            .map(|(e, _)| {
                let read = match &e.head {
                    Some(head) => work(&repo, main_head.as_deref(), head, Some(&e.root)),
                    None => Err(anyhow::anyhow!("no commit yet")),
                };
                (*e, read)
            })
            .collect()
    });
    let mut list = Vec::new();
    let mut unread = 0;
    for (entry, read) in found {
        let is_current = entry.root == top;
        let (mut checkout, has_work) = match read {
            Ok(read) => read,
            Err(e) if is_current => return Err(e),
            Err(_) => {
                unread += 1;
                continue;
            }
        };
        checkout.current = is_current;
        checkout.main = main_root.as_ref() == Some(&entry.root);
        if !(has_work || is_current || checkout.main || !revs.is_empty()) {
            continue;
        }
        checkout.branch = entry.branch.clone();
        checkout.name = entry.branch.clone().unwrap_or_else(|| detached(&checkout.head));
        checkout.worktree = Some(match main_root.as_deref().and_then(|main| entry.root.strip_prefix(main).ok()) {
            Some(rel) if rel.as_os_str().is_empty() => ".".to_string(),
            Some(rel) => rel.to_string_lossy().into_owned(),
            None => shown(&entry.root),
        });
        checkout.agents = agents
            .remove(&entry.root)
            .unwrap_or_default()
            .into_iter()
            .map(|a| AgentRow { seen: iso(crate::agents::last_seen(&a)), id: a.id, harness: a.harness, role: a.role, status: a.status })
            .collect();
        list.push(checkout);
    }
    if unread > 0 {
        notes.push(format!("{unread} worktree(s) could not be read by Git and were left out."));
    }
    for (rev, head, is_branch) in commits {
        let (mut checkout, _) = work(&repo, main_head.as_deref(), &head, None)?;
        checkout.name = rev.clone();
        checkout.branch = is_branch.then(|| rev.clone());
        list.push(checkout);
    }

    let heads: BTreeSet<&str> = list.iter().map(|c| c.head.as_str()).collect();
    let times: BTreeMap<String, i64> = line(git(&repo).args(["log", "--no-walk=unsorted", "--format=%H %ct"]).args(heads).arg("--"))?
        .lines()
        .filter_map(|l| l.split_once(' ').and_then(|(id, at)| Some((id.to_string(), at.parse().ok()?))))
        .collect();
    for c in &mut list {
        // A checkout that only has uncommitted edits says nothing about its commit's age.
        if c.touched == 0 || c.files.len() > c.uncommitted.len() {
            c.touched = c.touched.max(times.get(&c.head).copied().unwrap_or(0));
        }
    }
    if revs.is_empty() && !all {
        let limit = db::now() - IDLE_DAYS * 86_400;
        let (keep, idle): (Vec<_>, Vec<_>) =
            list.into_iter().partition(|c| c.current || c.main || c.touched >= limit || !c.agents.is_empty());
        list = keep;
        if !idle.is_empty() {
            let mut names: Vec<_> = idle.into_iter().map(|c| c.name).collect();
            names.sort();
            notes.push(format!("Left out, unchanged for {IDLE_DAYS} days: {}. --all adds them.", some(&names)));
        }
    }
    list.sort_by(|a, b| (!a.current, !a.main, -a.touched, &a.name).cmp(&(!b.current, !b.main, -b.touched, &b.name)));
    if list.len() > MAX_CHECKOUTS {
        let cut: Vec<_> = list.split_off(MAX_CHECKOUTS).into_iter().map(|c| c.name).collect();
        notes.push(format!("Only the {MAX_CHECKOUTS} newest checkouts were compared; left out: {}.", some(&cut)));
    }
    let mut taken = BTreeSet::new();
    for c in &mut list {
        let base = c.name.clone();
        let mut n = 2;
        while !taken.insert(c.name.clone()) {
            c.name = format!("{base}-{n}");
            n += 1;
        }
    }
    Ok(Checkouts { list, notes, root: repo, objects })
}

fn detached(head: &str) -> String {
    format!("detached-{}", &head[..head.len().min(10)])
}

fn some(names: &[String]) -> String {
    const SHOWN: usize = 6;
    let more = if names.len() > SHOWN { format!(" and {} more", names.len() - SHOWN) } else { String::new() };
    format!("{}{more}", names[..names.len().min(SHOWN)].join(", "))
}

/// A checkout outside the main one, with the home directory as `~` even through a symlink.
fn shown(root: &Path) -> String {
    let home = std::env::var_os("HOME").map(|h| canon(Path::new(&h)));
    match home.as_deref().and_then(|home| root.strip_prefix(home).ok()) {
        Some(rel) => format!("~/{}", rel.display()),
        None => crate::memcheck::display_path(root),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worktree_porcelain() {
        let text = "worktree /r\0HEAD 12ab\0branch refs/heads/main\0\0worktree /r/x y\0HEAD 34cd\0detached\0prunable gone\0\0worktree /b\0bare\0\0worktree /n\0HEAD 0000\0branch refs/heads/new\0\0";
        let v = entries(text.as_bytes());
        assert_eq!(v.len(), 4);
        assert_eq!((v[0].root.to_str(), v[0].branch.as_deref(), v[0].head.as_deref()), (Some("/r"), Some("main"), Some("12ab")));
        assert_eq!((v[1].root.to_str(), v[1].branch.as_deref(), v[1].prunable), (Some("/r/x y"), None, true));
        assert!(v[2].bare);
        assert_eq!(v[3].head, None);
    }

    #[test]
    fn iso_times() {
        assert_eq!(iso(1_000_000_000), "2001-09-09T01:46:40Z");
    }
}
