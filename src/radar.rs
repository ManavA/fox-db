//! `fox radar`: work in parallel checkouts that will not fit together. It compares definitions
//! and calls, not lines, so it finds what Git merges without a conflict and what then breaks.
//!
//! Cheap first: Git names the changed files of each side, only those are parsed, and pairs are
//! matched by name. An index is built only for a side whose calls need a proof. Nothing is
//! written into the repository.

pub(crate) mod facts;
mod index;
pub(crate) mod parts;
mod watch;

pub use watch::watch;

use crate::check::{Coverage, FileDiff, Hunk};
use crate::checkouts::{self, Checkout, Uncommitted, git, output};
use crate::gitsnap::Blobs;
use crate::tiers::Tier;
use crate::{db, lang, project, search, tsindex};
use anyhow::{Result, bail};
use facts::{Class, DefAt, Facts, Header, built_in, one_line};
use index::{Answer, Ask, Index};
use rayon::prelude::*;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;

/// Changed files read per checkout and merge base.
const MAX_FILES: usize = 200;
/// Rows of one answer; the counts are always full.
const MAX_ROWS: usize = 200;
/// Rows of the text form.
const TEXT_CERTAIN: usize = 30;
const TEXT_OTHER: usize = 10;
/// Calls of one callee in one changed function that are looked up.
const MAX_CALLS: usize = 5;
/// A larger file that Git does not track, such as a data set, is not compared as text.
const MAX_UNTRACKED: u64 = 1024 * 1024;

#[derive(Debug, Default)]
pub struct Options {
    pub revs: Vec<String>,
    pub mine: bool,
    pub all: bool,
    pub base: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Place {
    pub checkout: String,
    pub path: String,
    /// The line on that side; for a removed definition, its line in the merge base.
    pub line: i64,
    pub change: &'static str,
    pub before: Option<String>,
    pub after: Option<String>,
    pub caller: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Row {
    pub kind: &'static str,
    pub level: &'static str,
    pub certainty: &'static str,
    pub definition: String,
    pub git: Option<&'static str>,
    pub left: Place,
    pub right: Place,
}

#[derive(Debug, Serialize)]
pub struct Report {
    pub version: u8,
    pub project: String,
    pub checkouts: Vec<Checkout>,
    pub rows: Vec<Row>,
    pub conflicts: usize,
    pub risks: usize,
    pub coverage: Coverage,
    #[serde(skip)]
    pub certain: usize,
}

impl Report {
    pub fn blocks(&self) -> bool {
        self.certain > 0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum What {
    Added,
    Removed,
    Signature,
    Body,
}

impl What {
    fn word(self) -> &'static str {
        match self {
            What::Added => "added",
            What::Removed => "removed",
            What::Signature => "signature",
            What::Body => "body",
        }
    }
}

struct Change {
    path: String,
    what: What,
    base: Option<DefAt>,
    side: Option<DefAt>,
    /// One definition of this name in the file before and after, compiled unconditionally.
    unique: bool,
}

impl Change {
    fn def(&self) -> &DefAt {
        self.side.as_ref().or(self.base.as_ref()).expect("a change has a definition")
    }
}

struct FileSide {
    side: Option<Arc<Facts>>,
    diff: FileDiff,
}

/// What one checkout changed since one merge base.
#[derive(Default)]
struct Side {
    /// Every changed path, code or not.
    touched: BTreeSet<String>,
    files: BTreeMap<String, FileSide>,
    changes: Vec<Change>,
    notes: Vec<String>,
    /// Changes of a definition the merge base has, by path and qualified name.
    of_base: HashMap<(String, String), Vec<usize>>,
    /// Added definitions, by name.
    added: HashMap<String, Vec<usize>>,
    /// Calls in the changed files, by the name they reach: path and reference.
    calls: HashMap<String, Vec<(String, usize)>>,
    /// Definitions as this side has them, by path and index in `Parsed::defs`.
    edited: HashSet<(String, usize)>,
}

impl Side {
    fn link(&mut self) {
        for (i, c) in self.changes.iter().enumerate() {
            match &c.base {
                Some(d) => self.of_base.entry((c.path.clone(), d.qname.clone())).or_default().push(i),
                None => self.added.entry(c.def().name.clone()).or_default().push(i),
            }
            self.edited.extend(c.side.as_ref().map(|d| (c.path.clone(), d.at)));
        }
        for (path, file) in &self.files {
            let Some(facts) = &file.side else { continue };
            for (i, r) in facts.parsed.refs.iter().enumerate().filter(|(_, r)| r.kind == "call") {
                self.calls.entry(called(r).to_string()).or_default().push((path.clone(), i));
            }
        }
    }

    fn added(&self, name: &str) -> impl Iterator<Item = &Change> {
        self.added.get(name).into_iter().flatten().map(|&i| &self.changes[i])
    }

    /// What this side did to a definition of the merge base.
    fn change_of(&self, path: &str, def: &DefAt) -> Option<&Change> {
        let known = self.of_base.get(&(path.to_string(), def.qname.clone()))?;
        known.iter().map(|&i| &self.changes[i]).find(|c| c.base.as_ref().is_some_and(|d| d.span == def.span))
    }

    /// The definition a removed one was moved to, unchanged.
    fn moved(&self, gone: &DefAt) -> Option<&Change> {
        self.added(&gone.name).find(|c| {
            let new = c.def();
            new.qname == gone.qname && new.signature() == gone.signature() && new.body == gone.body
        })
    }

    /// The new signature of a definition that only got another name in the same file.
    fn renamed(&self, path: &str, gone: &DefAt) -> Option<&DefAt> {
        let swap = |def: &DefAt| {
            let swap =
                |text: &str| text.split('\u{1f}').map(|t| if t == def.name { "\u{1e}" } else { t }).collect::<Vec<_>>().join("\u{1f}");
            (def.signature().map(swap), swap(&def.body))
        };
        let mut found = self.changes.iter().filter(|c| c.what == What::Added && c.path == path && swap(c.def()) == swap(gone));
        found.next().filter(|_| found.next().is_none()).map(|c| c.def())
    }
}

struct Merge {
    tree: String,
    conflicts: BTreeSet<String>,
}

/// Asks Git what it would do, with every new object in a directory of its own.
struct Merger {
    dir: tempfile::TempDir,
    alternates: String,
    commits: HashMap<usize, Option<String>>,
}

impl Merger {
    fn new(objects: &Path) -> Result<Merger> {
        let dir = tempfile::tempdir()?;
        std::fs::create_dir(dir.path().join("objects"))?;
        let quoted = objects.to_string_lossy().replace('\\', "\\\\").replace('"', "\\\"");
        Ok(Merger { dir, alternates: format!("\"{quoted}\""), commits: HashMap::new() })
    }

    fn git(&self, at: &Path) -> std::process::Command {
        let mut c = git(at);
        c.env("GIT_OBJECT_DIRECTORY", self.dir.path().join("objects")).env("GIT_ALTERNATE_OBJECT_DIRECTORIES", &self.alternates);
        for (role, at) in [("AUTHOR", "1000000000 +0000"), ("COMMITTER", "1000000000 +0000")] {
            c.env(format!("GIT_{role}_NAME"), "foxdb")
                .env(format!("GIT_{role}_EMAIL"), "foxdb@localhost")
                .env(format!("GIT_{role}_DATE"), at);
        }
        c
    }

    /// The checkout as a commit: HEAD plus its uncommitted files that may be read.
    fn commit(&mut self, i: usize, side: &Checkout) -> Option<String> {
        if let Some(known) = self.commits.get(&i) {
            return known.clone();
        }
        let made = self.snapshot(i, side).ok();
        self.commits.insert(i, made.clone());
        made
    }

    fn snapshot(&self, i: usize, side: &Checkout) -> Result<String> {
        let paths: Vec<&str> = side.uncommitted.keys().map(String::as_str).filter(|path| in_snapshot(side, path)).collect();
        let Some(root) = side.root.as_deref().filter(|_| !paths.is_empty()) else { return Ok(side.head.clone()) };
        let index = self.dir.path().join(format!("index-{i}"));
        output(self.git(root).env("GIT_INDEX_FILE", &index).args(["read-tree", &side.head]))?;
        let list = self.dir.path().join(format!("paths-{i}"));
        std::fs::write(&list, paths.join("\0"))?;
        output(self.git(root).env("GIT_INDEX_FILE", &index).args(["add", "-A", "--pathspec-file-nul", "--pathspec-from-file"]).arg(&list))?;
        let tree = checkouts::line(self.git(root).env("GIT_INDEX_FILE", &index).arg("write-tree"))?;
        checkouts::line(self.git(root).args(["commit-tree", "--no-gpg-sign", &tree, "-m", "side", "-p", &side.head]))
    }

    fn merge(&mut self, repo: &Path, base: Option<&str>, a: (usize, &Checkout), b: (usize, &Checkout)) -> Option<Merge> {
        let (left, right) = (self.commit(a.0, a.1)?, self.commit(b.0, b.1)?);
        let mut c = self.git(repo);
        c.args(["merge-tree", "--write-tree", "--name-only", "--no-messages", "-z"]);
        if let Some(base) = base {
            c.arg(format!("--merge-base={base}"));
        }
        let out = c.args([left, right]).output().ok()?;
        // 0 is a clean merge and 1 one with conflicts; anything else is a failure.
        if !matches!(out.status.code(), Some(0 | 1)) {
            return None;
        }
        let mut fields = checkouts::fields(&out.stdout);
        Some(Merge { tree: fields.next()?, conflicts: fields.collect() })
    }

    fn merged(&self, repo: &Path, merge: &Merge, path: &str) -> Option<Facts> {
        let bytes = output(self.git(repo).args(["cat-file", "blob", &format!("{}:{path}", merge.tree)])).ok()?;
        Facts::read(lang::for_path(path)?, &bytes)
    }
}

fn left_out(path: &str) -> bool {
    crate::tiers::is_denied_path(path) || search::is_vendor_or_generated(path)
}

/// Whether the merge sees the file's uncommitted text.
fn in_snapshot(side: &Checkout, path: &str) -> bool {
    let small = || {
        let root = side.root.as_deref()?;
        Some(std::fs::symlink_metadata(root.join(path)).ok()?.len() <= MAX_UNTRACKED)
    };
    match side.uncommitted.get(path) {
        Some(Uncommitted::Untracked) => !left_out(path) && small() == Some(true),
        _ => !crate::tiers::is_denied_path(path),
    }
}

/// Languages where a second definition of a name in one scope is an error or replaces the first.
fn no_overloads(path: &str) -> bool {
    lang::for_path(path)
        .is_some_and(|l| matches!(l.family, "rust" | "python" | "js" | "go" | "lua" | "php" | "bash" | "ruby") || l.name == "c")
}

fn count(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// The changed definitions between two versions of one file. A name that occurs more than once is
/// paired by text, then by `impl`, then in order, and never counts as unique.
fn changed(path: &str, base: Option<&Arc<Facts>>, side: Option<&Arc<Facts>>, out: &mut Vec<Change>, unsigned: &mut usize) {
    let names = |facts: Option<&Arc<Facts>>| -> BTreeMap<String, Vec<DefAt>> {
        let Some(facts) = facts else { return BTreeMap::new() };
        let at = |i| DefAt { facts: facts.clone(), i };
        facts.by_name().into_iter().map(|(name, v)| (name.to_string(), v.into_iter().map(at).collect())).collect()
    };
    let (mut old, mut new) = (names(base), names(side));
    let all: BTreeSet<String> = old.keys().chain(new.keys()).cloned().collect();
    for name in all {
        let (mut old, mut new) = (old.remove(&name).unwrap_or_default(), new.remove(&name).unwrap_or_default());
        let conditional = old.iter().chain(&new).any(|d| d.conditional);
        let single = old.len() <= 1 && new.len() <= 1 && !conditional;
        old.retain(|a| match new.iter().position(|b| a.signature() == b.signature() && a.body == b.body && a.scope == b.scope) {
            Some(i) => {
                new.remove(i);
                false
            }
            None => true,
        });
        let mut push = |a: Option<DefAt>, b: Option<DefAt>| {
            let mut unique = single;
            let what = match (&a, &b) {
                (Some(a), Some(b)) => {
                    if a.class == Class::Callable && b.class == Class::Callable && (a.signature().is_none() || b.signature().is_none()) {
                        *unsigned += 1;
                        unique = false;
                    }
                    if a.class != b.class {
                        unique = false;
                        What::Signature
                    } else if let (Some(x), Some(y)) = (&a.header, &b.header)
                        && x.signature != y.signature
                    {
                        let ((was, a_core), (now, b_core)) = (visibility(path, &x.signature), visibility(path, &y.signature));
                        let renamed = a_core != b_core && was == now;
                        let one_shape = visibility(path, &x.shape).1 == visibility(path, &y.shape).1;
                        if !one_shape || x.renamed(y).is_none_or(|names| !names.is_empty()) {
                            What::Signature
                        } else if renamed {
                            // Only parameter names differ, and no call can spell those.
                            What::Body
                        } else if now == "pub" || was.is_empty() {
                            if a.body == b.body && a_core == b_core {
                                return;
                            }
                            What::Body
                        } else {
                            // Narrower: a caller may still reach it.
                            unique = false;
                            What::Signature
                        }
                    } else {
                        What::Body
                    }
                }
                (Some(_), None) => {
                    // A file that does not parse may hide it.
                    unique &= side.is_none_or(|facts| !facts.broken);
                    What::Removed
                }
                _ => What::Added,
            };
            // The scope alone moved: the text is the same.
            if let (Some(a), Some(b)) = (&a, &b)
                && a.signature() == b.signature()
                && a.body == b.body
            {
                return;
            }
            out.push(Change { path: path.to_string(), what, base: a, side: b, unique });
        };
        let mut rest = Vec::new();
        for a in old {
            match new.iter().position(|b| b.scope == a.scope) {
                Some(i) => push(Some(a), Some(new.remove(i))),
                None => rest.push(a),
            }
        }
        let mut new = new.into_iter();
        for a in rest {
            push(Some(a), new.next());
        }
        new.for_each(|b| push(None, Some(b)));
    }
}

/// The argument names whose calls the change of a signature affects. None: any call may be affected.
pub(crate) fn affected_names(path: &str, old: &Header, new: &Header) -> Option<Vec<String>> {
    let ((was, a), (now, b)) = (visibility(path, &old.shape), visibility(path, &new.shape));
    // Every caller still reaches a definition that became more visible.
    let reachable = was == now || was.is_empty() || now == "pub";
    if reachable && a == b { old.renamed(new) } else { None }
}

/// A Rust signature split into its visibility and the rest; other languages keep it whole.
fn visibility<'a>(path: &str, text: &'a str) -> (&'a str, &'a str) {
    let Some(rest) = text.strip_prefix("pub\u{1f}").filter(|_| path.ends_with(".rs")) else { return ("", text) };
    match rest.strip_prefix("(\u{1f}").and_then(|r| r.split_once(")\u{1f}")) {
        Some((_, core)) => (text.strip_suffix(core).unwrap_or(text), core),
        None => ("pub", rest),
    }
}

/// One file of `git diff-index|diff-tree --raw -z`, with `-p` or without.
pub(crate) struct Changed {
    pub status: u8,
    old: String,
    new: String,
    pub path: String,
    /// None without a patch, or when the patches do not match the records.
    pub hunks: Option<Vec<Hunk>>,
}

pub(crate) fn read_diff(bytes: &[u8]) -> Result<Vec<Changed>> {
    let mut files = Vec::new();
    let mut rest = bytes;
    let mut take = || -> Option<String> {
        let end = rest.iter().position(|b| *b == 0)?;
        let field = String::from_utf8_lossy(&rest[..end]).into_owned();
        rest = &rest[end + 1..];
        Some(field)
    };
    // The records end at an empty field; the patches follow in the same order.
    while let Some(head) = take().filter(|f| f.starts_with(':')) {
        let words: Vec<&str> = head.split(' ').collect();
        let (&[_, _, old, new, status], Some(path)) = (&words[..], take()) else { bail!("unexpected git diff output") };
        let status = status.bytes().next().unwrap_or(b'?');
        files.push(Changed { status, old: old.to_string(), new: new.to_string(), path, hunks: None });
    }
    let mut patches: Vec<Vec<Hunk>> = Vec::new();
    for line in rest.split(|b| *b == b'\n') {
        if line.starts_with(b"diff --git ") {
            patches.push(Vec::new());
        } else if line.starts_with(b"@@ ")
            && let Some(patch) = patches.last_mut()
        {
            patch.push(Hunk::parse(&String::from_utf8_lossy(line))?);
        }
    }
    // A change of file type prints two patches; an unmerged path none.
    let expected = |status: u8| match status {
        b'T' => 2,
        b'U' => 0,
        _ => 1,
    };
    if files.iter().map(|f| expected(f.status)).sum::<usize>() == patches.len() {
        let mut patches = patches.into_iter();
        for file in &mut files {
            file.hunks = (0..expected(file.status)).filter_map(|_| patches.next()).next_back();
        }
    }
    Ok(files)
}

struct Radar<'a> {
    repo: &'a Path,
    name: String,
    list: &'a [Checkout],
    overrides: crate::tiers::Overrides,
    blobs: Blobs,
    pool: rayon::ThreadPool,
    sides: HashMap<(usize, String), Rc<Side>>,
    store: Option<&'a rusqlite::Connection>,
    indexes: HashMap<usize, Option<Rc<Index>>>,
    merger: Option<Merger>,
    notes: BTreeSet<String>,
    unconnected: usize,
}

impl<'a> Radar<'a> {
    fn side(&mut self, i: usize, base: &str) -> Result<Rc<Side>> {
        let key = (i, base.to_string());
        if let Some(side) = self.sides.get(&key) {
            return Ok(side.clone());
        }
        let list = self.list;
        let side = Rc::new(self.read_side(&list[i], base)?);
        self.notes.extend(side.notes.iter().cloned());
        self.sides.insert(key, side.clone());
        Ok(side)
    }

    /// The files that differ from `base`: every code file without its patch, or `paths` with it.
    fn diff(&self, checkout: &Checkout, base: &str, paths: Option<&[&str]>) -> Result<Vec<Changed>> {
        let mut c = git(checkout.root.as_deref().unwrap_or(self.repo));
        c.arg(if checkout.root.is_some() { "diff-index" } else { "diff-tree" });
        c.args(["-r", "--raw", "--no-abbrev", "-z", "--no-renames", "--ignore-submodules=all"]);
        if paths.is_some() {
            c.args(["-p", "-U0", "--text", "--no-color", "--no-ext-diff", "--no-textconv"]);
        }
        c.arg(base);
        if checkout.root.is_none() {
            c.arg(&checkout.head);
        }
        c.arg("--");
        match paths {
            Some(paths) => {
                c.args(paths);
            }
            None => {
                c.env("GIT_LITERAL_PATHSPECS", "0");
                c.args(lang::LANGS.iter().flat_map(|l| l.exts).map(|ext| format!(":(icase)*.{ext}")));
            }
        }
        read_diff(&output(&mut c)?)
    }

    /// Every path that differs from `base`.
    fn touched(&self, checkout: &Checkout, base: &str) -> Result<BTreeSet<String>> {
        let mut c = git(self.repo);
        c.args(["diff-tree", "-r", "--name-only", "--no-renames", "-z", base, &checkout.head, "--"]);
        Ok(checkouts::fields(&output(&mut c)?).chain(checkout.uncommitted.keys().cloned()).collect())
    }

    fn read_side(&mut self, checkout: &Checkout, base: &str) -> Result<Side> {
        let mut out = Side::default();
        if checkout.head == base && checkout.uncommitted.is_empty() {
            return Ok(out);
        }
        out.touched = self.touched(checkout, base)?;
        struct Todo {
            path: String,
            old: Option<String>,
            new: Option<String>,
            tracked: bool,
        }
        let (mut secret, mut ignored, mut unread, mut unmerged) = (0, 0, 0, 0);
        let mut todo = Vec::new();
        for Changed { status, old, new, path, .. } in self.diff(checkout, base, None)? {
            if checkout.uncommitted.get(&path) == Some(&Uncommitted::Unmerged) || status == b'U' {
                unmerged += usize::from(!todo.iter().any(|t: &Todo| t.path == path));
                continue;
            }
            let new = (checkout.root.is_none() && status != b'D').then_some(new);
            todo.push(Todo { path, old: (status != b'A').then_some(old), new, tracked: status != b'A' });
        }
        for (path, _) in
            checkout.uncommitted.iter().filter(|(path, kind)| **kind == Uncommitted::Untracked && lang::for_path(path).is_some())
        {
            // A file removed from the index only is untracked and in the diff at once.
            todo.retain(|t| t.path != *path);
            todo.push(Todo { path: path.clone(), old: None, new: None, tracked: false });
        }
        todo.retain(|t| {
            let skip = crate::tiers::classify_file(&t.path, 0, &self.overrides) < Tier::Text;
            secret += usize::from(crate::tiers::is_denied_path(&t.path));
            ignored += usize::from(!crate::tiers::is_denied_path(&t.path) && (skip || search::is_vendor_or_generated(&t.path)));
            !(skip || left_out(&t.path))
        });
        let edited = |path: &str| {
            let root = checkout.root.as_deref().filter(|_| checkout.uncommitted.contains_key(path))?;
            std::fs::symlink_metadata(root.join(path)).ok().map(|md| crate::inventory::mtime_ms(&md))
        };
        // Commits give a file no time, so what another checkout changed too comes first there.
        let shared = |path: &str| self.list.iter().any(|c| c.name != checkout.name && c.files.contains(path));
        todo.sort_by_cached_key(|t| (std::cmp::Reverse(edited(&t.path)), !shared(&t.path), search::is_test_path(&t.path), t.path.clone()));
        let cut = todo.len().saturating_sub(MAX_FILES);
        todo.truncate(MAX_FILES);
        let edited: Vec<&str> = todo.iter().filter(|t| t.tracked).map(|t| t.path.as_str()).collect();
        let patches = if edited.is_empty() { Vec::new() } else { self.diff(checkout, base, Some(&edited))? };
        let mut hunks: HashMap<String, Vec<Hunk>> = patches.into_iter().filter_map(|c| Some((c.path, c.hunks?))).collect();

        // Base versions come through one process, so in order; parsing then runs in parallel.
        type Bytes = Option<Vec<u8>>;
        let mut read: Vec<(Todo, Bytes, Bytes)> = Vec::new();
        for t in todo {
            let mut blob = |id: &Option<String>| -> Result<Result<Bytes, ()>> {
                let Some(id) = id else { return Ok(Ok(None)) };
                Ok(self.blobs.read(id)?.map(Some).ok_or(()))
            };
            let old = blob(&t.old)?;
            let new = match &checkout.root {
                Some(root) => on_disk(&root.join(&t.path)).map_err(|_| ()),
                None => blob(&t.new)?,
            };
            match (old, new) {
                (Ok(old), Ok(new)) if old != new => read.push((t, old, new)),
                (Ok(_), Ok(_)) => {}
                _ => unread += 1,
            }
        }
        type Parsed = (Todo, Option<Option<Arc<Facts>>>, Option<Option<Arc<Facts>>>);
        let parsed: Vec<Parsed> = self.pool.install(|| {
            read.into_par_iter()
                .map(|(t, old, new)| {
                    let language = lang::for_path(&t.path).expect("filtered by extension");
                    let facts = |bytes: Bytes| bytes.map(|b| Facts::read(language, &b).map(Arc::new));
                    let (old, new) = (facts(old), facts(new));
                    (t, old, new)
                })
                .collect()
        });
        let (mut broken, mut unsigned, mut hunkless) = (0, 0, 0);
        for (t, old, new) in parsed {
            if matches!(old, Some(None)) || matches!(new, Some(None)) {
                unread += 1;
                continue;
            }
            let (old, new) = (old.flatten(), new.flatten());
            broken += usize::from(new.as_ref().is_some_and(|f| f.broken));
            changed(&t.path, old.as_ref(), new.as_ref(), &mut out.changes, &mut unsigned);
            // Without its hunks a tracked file has no known edited line, so its calls are left out.
            let hunks = hunks.remove(&t.path);
            hunkless += usize::from(t.tracked && hunks.is_none());
            let diff = FileDiff { tracked: t.tracked, hunks: hunks.unwrap_or_default() };
            out.files.insert(t.path, FileSide { side: new, diff });
        }
        out.changes.sort_by(|a, b| (&a.path, a.def().line, &a.def().qname).cmp(&(&b.path, b.def().line, &b.def().qname)));
        let repeated: BTreeSet<(&str, &str)> =
            out.changes.iter().filter(|c| !c.unique).map(|c| (c.path.as_str(), c.def().qname.as_str())).collect();
        let repeated = repeated.len();
        let mut note = |n: usize, one: &str, many: &str| {
            if n > 0 {
                out.notes.push(format!("{}: {}", checkout.name, count(n, one, many)));
            }
        };
        note(cut, "more changed file was not compared (the limit is 200).", "more changed files were not compared (the limit is 200).");
        note(
            secret,
            "changed file has a secret-like name or lies in a skipped directory and was not read.",
            "changed files have secret-like names or lie in skipped directories and were not read.",
        );
        note(ignored, "vendored, generated or excluded file was not compared.", "vendored, generated or excluded files were not compared.");
        note(
            unread,
            "changed file could not be read as code (too large, not UTF-8 or no regular file).",
            "changed files could not be read as code (too large, not UTF-8 or no regular file).",
        );
        note(
            unmerged,
            "file has unresolved merge conflicts and was not compared.",
            "files have unresolved merge conflicts and were not compared.",
        );
        note(
            broken,
            "changed file does not parse cleanly; a definition in it can be missed.",
            "changed files do not parse cleanly; definitions in them can be missed.",
        );
        note(
            hunkless,
            "changed file has no readable diff; new calls in it are not listed.",
            "changed files have no readable diff; new calls in them are not listed.",
        );
        note(
            repeated,
            "changed definition shares its name in its file, is conditional or has no clear signature; its rows are guesses.",
            "changed definitions share a name in their file, are conditional or have no clear signature; their rows are guesses.",
        );
        out.link();
        Ok(out)
    }

    fn index(&mut self, i: usize) -> Option<Rc<Index>> {
        if let Some(known) = self.indexes.get(&i) {
            return known.clone();
        }
        let built = match Index::build(self.repo, &self.list[i], &self.name, self.store) {
            Ok(index) => Some(Rc::new(index)),
            Err(e) => {
                self.notes.insert(format!("{}: not indexed ({}), so its calls are guesses.", self.list[i].name, plain(&e)));
                None
            }
        };
        self.indexes.insert(i, built.clone());
        built
    }

    fn pair(&mut self, i: usize, j: usize, base: &str, given: Option<&str>) -> Result<Vec<Row>> {
        let (a, b) = (self.side(i, base)?, self.side(j, base)?);
        let mut found = Vec::new();
        self.same_definitions((i, &a), (j, &b), &mut found);
        self.duplicates((i, &a), (j, &b), &mut found);
        self.calls((i, &a), (j, &b), &mut found)?;
        self.calls((j, &b), (i, &a), &mut found)?;
        let list = self.list;
        let (left, right) = (&list[i], &list[j]);
        let shared: Vec<&String> = a.touched.intersection(&b.touched).collect();
        if found.is_empty() && shared.is_empty() {
            return Ok(Vec::new());
        }
        let unread = |side: &Checkout, path: &str| side.uncommitted.contains_key(path) && !in_snapshot(side, path);
        let skipped = shared.iter().filter(|path| unread(left, path) || unread(right, path)).count();
        if skipped > 0 {
            let files = count(skipped, "file that was not compared", "files that were not compared");
            self.notes.insert(format!(
                "{} and {} both changed {files} (a secret-like name, or untracked and vendored, generated or over 1 MiB).",
                left.name, right.name
            ));
        }
        let merge = self.merger.as_mut().and_then(|m| m.merge(self.repo, given, (i, left), (j, right)));
        if merge.is_none() {
            self.notes.insert(format!(
                "Git could not merge {} and {} in memory, so `git` is null for their rows and conflicts in text are missing.",
                left.name, right.name
            ));
        }
        let mut rows = Vec::new();
        for Found { mut row, check } in found {
            row.git = merge.as_ref().map(|m| {
                if [&row.left.path, &row.right.path].iter().any(|path| m.conflicts.contains(*path)) { "conflict" } else { "clean" }
            });
            match check {
                Check::None => {}
                // Git follows a rename: when it merges cleanly, the edit landed in the moved text.
                Check::Removal { moved } => {
                    if row.git == Some("clean") && moved {
                        continue;
                    }
                    if row.git != Some("conflict") || moved {
                        row.certainty = "guessed";
                    }
                }
                Check::Twice(name) => {
                    let twice = merge.as_ref().filter(|_| row.git == Some("clean")).and_then(|m| {
                        let facts = self.merger.as_ref()?.merged(self.repo, m, &row.left.path)?;
                        Some(facts.defs.iter().filter(|d| d.qname == name).count() > 1)
                    });
                    if twice != Some(true) {
                        continue;
                    }
                }
            }
            rows.push(row);
        }
        for path in merge.iter().flat_map(|m| &m.conflicts) {
            let told = |r: &Row| r.certainty == "certain" && r.level == "conflict" && (r.left.path == *path || r.right.path == *path);
            if !rows.iter().any(told) {
                rows.push(self.text_conflict(path, (left, &a), (right, &b), base)?);
            }
        }
        Ok(rows)
    }

    /// A conflict that Git reports in a file and no definition explains. The file is its `definition`.
    fn text_conflict(&self, path: &str, a: (&Checkout, &Side), b: (&Checkout, &Side), base: &str) -> Result<Row> {
        let read = |(checkout, side): (&Checkout, &Side)| -> Result<Option<Changed>> {
            let known = side.touched.contains(path) && !matches!(checkout.uncommitted.get(path), Some(Uncommitted::Untracked));
            Ok(if known { self.diff(checkout, base, Some(&[path]))?.pop() } else { None })
        };
        let (x, y) = (read(a)?, read(b)?);
        let hunks = |c: &Option<Changed>| c.as_ref().and_then(|c| c.hunks.clone()).unwrap_or_default();
        let (left, right) = (hunks(&x), hunks(&y));
        let touch = |p: &Hunk, q: &Hunk| p.old <= q.old + q.old_len && q.old <= p.old + p.old_len;
        let first = left.iter().find_map(|p| right.iter().find(|q| touch(p, q)).map(|q| (p.new, q.new)));
        let (at_left, at_right) = first.unwrap_or((1, 1));
        let place = |(checkout, _): (&Checkout, &Side), c: &Option<Changed>, line: i64| Place {
            checkout: checkout.name.clone(),
            path: path.to_string(),
            line: line.max(1),
            change: match (c.as_ref().map(|c| c.status), checkout.uncommitted.get(path)) {
                (Some(b'A'), _) | (_, Some(Uncommitted::Untracked)) => "added",
                (Some(b'D'), _) => "removed",
                _ => "body",
            },
            before: None,
            after: None,
            caller: None,
        };
        Ok(Row {
            kind: "same_definition",
            level: "conflict",
            certainty: "certain",
            definition: path.to_string(),
            git: Some("conflict"),
            left: place(a, &x, at_left),
            right: place(b, &y, at_right),
        })
    }

    fn place(&self, i: usize, c: &Change) -> Place {
        let shown = |d: &Option<DefAt>| d.as_ref().and_then(|d| d.shown.clone());
        let (before, after) = match (&c.base, &c.side) {
            (Some(old), Some(new)) if c.what == What::Body => first_difference(old, new),
            _ => (shown(&c.base), shown(&c.side)),
        };
        Place {
            checkout: self.list[i].name.clone(),
            path: c.path.clone(),
            line: c.def().line,
            change: c.what.word(),
            before,
            after,
            caller: None,
        }
    }

    fn same_definitions(&self, a: (usize, &Side), b: (usize, &Side), out: &mut Vec<Found>) {
        for x in a.1.changes.iter().filter(|c| c.base.is_some()) {
            let was = x.base.as_ref().expect("filtered");
            let Some(y) = b.1.change_of(&x.path, was) else { continue };
            let equal = match (&x.side, &y.side) {
                (Some(p), Some(q)) => p.signature() == q.signature() && p.body == q.body,
                (None, None) => true,
                _ => false,
            };
            if equal {
                continue;
            }
            let removal = x.side.is_none() || y.side.is_none();
            let moved = [(&x, a.1), (&y, b.1)].iter().any(|(c, side)| c.side.is_none() && side.moved(was).is_some());
            // Two edits of a type or a constant can add up; two edits of one function body are one text.
            let proven = x.unique && y.unique && (removal || was.class == Class::Callable);
            out.push(Found {
                row: Row {
                    kind: "same_definition",
                    level: "conflict",
                    certainty: certainty(proven),
                    definition: was.qname.clone(),
                    git: None,
                    left: self.place(a.0, x),
                    right: self.place(b.0, y),
                },
                check: if removal { Check::Removal { moved } } else { Check::None },
            });
        }
    }

    fn duplicates(&self, a: (usize, &Side), b: (usize, &Side), out: &mut Vec<Found>) {
        let adds = |side: &Side, path: &str, name: &str| {
            side.added(name.rsplit('.').next().unwrap_or(name)).any(|c| c.path == path && c.def().qname == name)
        };
        for x in a.1.changes.iter().filter(|c| c.what == What::Added) {
            let new = x.def();
            for y in b.1.added(&new.name) {
                let other = y.def();
                let row = |level, proven| Row {
                    kind: "duplicate_definition",
                    level,
                    certainty: certainty(proven),
                    definition: new.qname.clone(),
                    git: None,
                    left: self.place(a.0, x),
                    right: self.place(b.0, y),
                };
                if x.path == y.path && new.qname == other.qname {
                    // The container is the row when both sides added it.
                    if new.qname.rsplit_once('.').is_some_and(|(parent, _)| [a.1, b.1].iter().all(|side| adds(side, &x.path, parent))) {
                        continue;
                    }
                    // Methods of two traits on one type, and Go's `init`, share a name by design.
                    if new.scope != other.scope
                        && [&new.scope, &other.scope].iter().any(|s| s.as_deref().is_some_and(|s| s.contains("\u{1f}for\u{1f}")))
                        || new.name == "init" && x.path.ends_with(".go")
                    {
                        continue;
                    }
                    let proven = x.unique
                        && y.unique
                        && new.scope == other.scope
                        && new.slot.is_some()
                        && new.slot == other.slot
                        && new.class != Class::Value
                        && other.class != Class::Value
                        && no_overloads(&x.path);
                    let same = new.signature() == other.signature() && new.body == other.body;
                    let check = if same { Check::Twice(new.qname.clone()) } else { Check::None };
                    out.push(Found { row: row("conflict", proven), check });
                } else if x.path != y.path
                    && !new.nested
                    && !other.nested
                    && new.class != Class::Value
                    && new.class == other.class
                    // Agents reuse one common word without writing the same thing twice.
                    && search::ident_parts(&new.name).len() > 1
                    && ![&x.path, &y.path].iter().any(|p| search::is_test_path(p))
                    && lang::for_path(&x.path).map(|l| l.family) == lang::for_path(&y.path).map(|l| l.family)
                {
                    out.push(Found { row: row("risk", false), check: Check::None });
                }
            }
        }
    }

    /// Calls on side `b` to definitions that side `a` changed.
    fn calls(&mut self, a: (usize, &Side), b: (usize, &Side), out: &mut Vec<Found>) -> Result<()> {
        struct Candidate<'s> {
            change: &'s Change,
            def: &'s DefAt,
            path: &'s str,
            facts: &'s Facts,
            r: &'s tsindex::Ref,
            text: String,
            stale: bool,
            /// The call form shows that the change reaches it.
            shown: bool,
        }
        let mut found: Vec<Candidate> = Vec::new();
        for c in &a.1.changes {
            let Some(def) = &c.base else { continue };
            let stale = matches!(c.what, What::Signature | What::Removed)
                && (def.class == Class::Callable || c.what == What::Removed && def.class == Class::Type);
            let body = c.what == What::Body && def.class == Class::Callable;
            if !stale && !body || stale && !b.1.still_has(&c.path, def) {
                continue;
            }
            let family = lang::for_path(&c.path).map_or("", |l| l.family);
            let headers = def.header.as_ref().zip(c.side.as_ref().and_then(|d| d.header.as_ref()));
            let names = headers.filter(|_| stale).and_then(|(old, new)| affected_names(&c.path, old, new));
            let mut per_caller: HashMap<(&str, usize), usize> = HashMap::new();
            for (path, at) in b.1.calls.get(&def.name).into_iter().flatten() {
                let file = &b.1.files[path];
                let Some(facts) = file.side.as_deref().filter(|_| lang::for_path(path).is_some_and(|l| lang::interop(l.family, family)))
                else {
                    continue;
                };
                let r = &facts.parsed.refs[*at];
                if stale {
                    let (text, lines) = facts.call(r);
                    let passes = names.as_ref().map_or(Some(true), |names| facts.passes(i64::from(r.line), &r.name, names));
                    if passes != Some(false) && lines.iter().any(|&(first, last)| file.diff.touches_new(first, last)) {
                        found.push(Candidate { change: c, def, path, facts, r, text, stale, shown: passes.is_some() });
                    }
                    continue;
                }
                let Some(caller) = facts.caller(r) else { continue };
                let itself = *path == c.path && facts.qname(caller) == def.qname;
                if itself || !b.1.edited.contains(&(path.clone(), caller)) {
                    continue;
                }
                let seen = per_caller.entry((path, caller)).or_default();
                *seen += 1;
                if *seen <= MAX_CALLS {
                    found.push(Candidate { change: c, def, path, facts, r, text: facts.call(r).0, stale, shown: true });
                }
            }
        }
        if found.is_empty() {
            return Ok(());
        }
        let index = self.index(b.0);
        let on_disk = self.list[b.0].root.is_some();
        let asks: Vec<Ask> = found
            .iter()
            .map(|f| Ask {
                path: f.path,
                line: i64::from(f.r.line),
                name: &f.r.name,
                hash: on_disk.then_some(f.facts.hash.as_str()),
                def_path: &f.change.path,
                def_name: &f.def.qname,
            })
            .collect();
        let answers = match &index {
            Some(index) => index.answer(&asks)?,
            None => vec![Answer::Unknown; asks.len()],
        };
        let mut listed: HashMap<(*const Change, &str, Option<usize>), usize> = HashMap::new();
        for (f, answer) in found.iter().zip(answers) {
            let c = f.change;
            if answer == Answer::Other || !f.stale && matches!(answer, Answer::Unknown | Answer::Elsewhere) {
                continue;
            }
            if answer != Answer::Certain && !plausible(f.facts, f.r, f.path, f.def, &c.path) {
                self.unconnected += 1;
                continue;
            }
            let mut proven = answer == Answer::Certain && f.shown && c.unique && b.1.unique(&c.path, &f.def.qname);
            if c.what == What::Removed {
                let moved = a.1.moved(f.def);
                // Go finds a function in any file of its package.
                if moved.is_some_and(|to| to.path.ends_with(".go") && tsindex::dir_of(&to.path) == tsindex::dir_of(&c.path)) {
                    continue;
                }
                proven = proven && self.gone(a.1, c, f.def, f.facts, index.as_deref())?;
            }
            let caller = f.facts.caller(f.r);
            let row = Row {
                kind: if f.stale { "stale_call" } else { "changed_callee" },
                level: if f.stale { "conflict" } else { "risk" },
                certainty: certainty(proven),
                definition: f.def.qname.clone(),
                git: None,
                left: {
                    let mut place = self.place(a.0, c);
                    if c.what == What::Removed {
                        place.after = a.1.renamed(&c.path, f.def).and_then(|d| d.shown.clone());
                    }
                    place
                },
                right: Place {
                    checkout: self.list[b.0].name.clone(),
                    path: f.path.to_string(),
                    line: i64::from(f.r.line),
                    change: "call",
                    before: None,
                    after: Some(f.text.clone()),
                    caller: caller.map(|at| f.facts.qname(at)),
                },
            };
            // One row per calling function is enough to look there; the proven call is the one shown.
            if !f.stale {
                match listed.get(&(c as *const Change, f.path, caller)) {
                    Some(&at) => {
                        if proven && out[at].row.certainty == "guessed" {
                            out[at].row = row;
                        }
                        continue;
                    }
                    None => listed.insert((c as *const Change, f.path, caller), out.len()),
                };
            }
            out.push(Found { row, check: Check::None });
        }
        Ok(())
    }

    /// Does nothing answer to the name any more on the side that removed it, for a call in `caller`?
    fn gone(&self, side: &Side, c: &Change, def: &DefAt, caller: &Facts, index: Option<&Index>) -> Result<bool> {
        let now = side.files.get(&c.path).and_then(|f| f.side.as_deref());
        let mut changed = side.files.values().filter_map(|f| f.side.as_deref());
        if now.is_some_and(|facts| facts.names(&def.name))
            || changed.clone().any(|facts| facts.imports(&def.name))
            || side.added(&def.name).next().is_some()
        {
            return Ok(false);
        }
        // In other languages a name can come from an included file, a mixin or an extension.
        let family = def.facts.family();
        if !matches!(family, "rust" | "python" | "js" | "go")
            || built_in(family, &def.name)
            || caller.open()
            || now.is_some_and(|facts| facts.open() || facts.names("__getattr__"))
        {
            return Ok(false);
        }
        // Another module can take the place of a removed file.
        let stem = c.path.rsplit('/').next().and_then(|file| file.split('.').next()).unwrap_or("");
        if now.is_none() && family == "rust" && changed.any(|facts| facts.names(stem)) {
            return Ok(false);
        }
        if def.kind == "method" || def.scope.is_some() {
            // A trait, a dereferenced or an embedded type can offer the method instead.
            if matches!(family, "rust" | "go") {
                return Ok(false);
            }
            let Some((container, _)) = def.qname.rsplit_once('.') else { return Ok(false) };
            let holds = |facts: &Facts| facts.defs.iter().find(|d| d.qname == container).map(|d| d.bases);
            if holds(&def.facts) != Some(false) || now.and_then(holds) == Some(true) {
                return Ok(false);
            }
        }
        Ok(match index {
            Some(index) => !index.defined_elsewhere(&def.name, &c.path, &def.qname)?,
            None => false,
        })
    }
}

impl Side {
    /// This side left the definition's signature as it was in the merge base.
    fn still_has(&self, path: &str, def: &DefAt) -> bool {
        !self.change_of(path, def).is_some_and(|c| matches!(c.what, What::Signature | What::Removed))
    }

    fn unique(&self, path: &str, qname: &str) -> bool {
        match self.files.get(path) {
            Some(file) => file.side.as_deref().is_some_and(|f| f.defs.iter().filter(|d| d.qname == qname).count() == 1),
            None => true,
        }
    }
}

struct Found {
    row: Row,
    check: Check,
}

/// What Git's merge still has to say about a row.
enum Check {
    None,
    Removal {
        moved: bool,
    },
    /// Both sides added the same text: a problem only when the merge keeps both copies.
    Twice(String),
}

fn certainty(proven: bool) -> &'static str {
    if proven { "certain" } else { "guessed" }
}

/// Can a call without a proof reach the definition at all? One word after a receiver may be any
/// library's method, a Rust path names the type, and in JS, TS and Python a bare name comes from
/// its own file or an import.
fn plausible(facts: &Facts, r: &tsindex::Ref, path: &str, def: &DefAt, def_path: &str) -> bool {
    if r.qual {
        let container = def.qname.rsplit('.').nth(1);
        let named = r.via.as_deref().and_then(|via| via.rsplit("::").next());
        return container.is_none() || container == named;
    }
    if r.recv {
        return search::ident_parts(&def.name).len() > 1 && (path == def_path || !search::is_test_path(def_path));
    }
    if path == def_path {
        return true;
    }
    if !lang::for_path(path).is_some_and(|l| matches!(l.family, "js" | "python")) {
        return !def.nested;
    }
    let file = def_path.rsplit_once('.').map_or(def_path, |(stem, _)| stem);
    let (dir, stem) = file.rsplit_once('/').unwrap_or(("", file));
    let module = if matches!(stem, "index" | "__init__") { dir.rsplit('/').next().unwrap_or(dir) } else { stem };
    facts.parsed.refs.iter().filter(|i| i.kind == "import" && i.name == r.name).any(|i| {
        let last =
            i.via.as_deref().map(|from| from.trim_end_matches(".js").trim_end_matches(".ts").rsplit(['/', '.']).next().unwrap_or(from));
        last.is_none_or(|last| last == module)
    })
}

/// The name a call reaches: an import alias in JS and TS is replaced by the exported name.
fn called(r: &tsindex::Ref) -> &str {
    match tsindex::js_import_marker(r.via.as_deref()) {
        Some((_, export)) if export != "default" => export,
        _ => &r.name,
    }
}

fn on_disk(path: &Path) -> Result<Option<Vec<u8>>> {
    match std::fs::symlink_metadata(path) {
        Ok(md) if md.is_file() && md.len() <= tsindex::MAX_FILE => Ok(Some(std::fs::read(path)?)),
        Ok(_) => bail!("not a file to parse"),
        Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// The first line that differs between two versions of a definition.
fn first_difference(old: &DefAt, new: &DefAt) -> (Option<String>, Option<String>) {
    let lines = |d: &DefAt| -> Vec<String> {
        d.facts.text[d.span.clone()].lines().map(str::trim).filter(|l| !l.is_empty()).map(String::from).collect()
    };
    let (old, new) = (lines(old), lines(new));
    let same = old.iter().zip(&new).take_while(|(a, b)| a == b).count();
    let at = |v: &[String]| v.get(same).map(|l| one_line(l, 160));
    (at(&old), at(&new))
}

/// An error in words, without a path of this machine.
fn plain(e: &anyhow::Error) -> String {
    let text = e.to_string();
    if text.contains('/') { "it could not be read".into() } else { text }
}

pub fn run(cwd: &Path, o: &Options) -> Result<Report> {
    let store = db::open_ro();
    let checkouts::Checkouts { list, notes, root, objects } = checkouts::list(cwd, store.as_ref(), &o.revs, o.all)?;
    let known = store.as_ref().and_then(|c| project::find(c, &project::locate(&root)).ok().flatten());
    let name = known.map(|p| p.name).or_else(|| root.file_name().map(|n| n.to_string_lossy().into_owned())).unwrap_or_default();
    let base = o.base.as_deref().map(|rev| checkouts::commit_of(&root, rev)).transpose()?;
    let mut radar = Radar {
        repo: &root,
        overrides: crate::inventory::overrides_for(&name),
        name: name.clone(),
        list: &list,
        blobs: Blobs::open(&root)?,
        pool: rayon::ThreadPoolBuilder::new().num_threads(4).build()?,
        sides: HashMap::new(),
        store: store.as_ref(),
        indexes: HashMap::new(),
        merger: Merger::new(&objects).ok(),
        notes: notes.into_iter().collect(),
        unconnected: 0,
    };
    let mut bases: HashMap<(&str, &str), Option<String>> = HashMap::new();
    let mut rows = Vec::new();
    for i in 0..list.len() {
        for j in i + 1..list.len() {
            if o.mine && !list[i].current && !list[j].current {
                continue;
            }
            let shared = match &base {
                Some(base) => Some(base.clone()),
                None => {
                    let heads = (list[i].head.as_str(), list[j].head.as_str());
                    bases.entry(heads).or_insert_with(|| checkouts::merge_base(&root, heads.0, heads.1)).clone()
                }
            };
            match shared {
                Some(shared) => rows.extend(radar.pair(i, j, &shared, base.as_deref())?),
                None => {
                    radar.notes.insert(format!("{} and {} share no history and were not compared.", list[i].name, list[j].name));
                }
            }
        }
    }
    let mut unparsed: BTreeSet<&str> = BTreeSet::new();
    for path in list.iter().flat_map(|c| &c.files) {
        if lang::for_path(path).is_none() && crate::tiers::classify_file(path, 0, &radar.overrides) == Tier::Code {
            unparsed.insert(path);
        }
    }
    if !unparsed.is_empty() {
        let files = count(unparsed.len(), "changed file is", "changed files are");
        radar.notes.insert(format!("{files} in a language Fox does not parse and not compared."));
    }
    if radar.unconnected > 0 {
        let calls = count(radar.unconnected, "new call shares", "new calls share");
        radar.notes.insert(format!("{calls} a name with a changed definition, but nothing connects them; not listed."));
    }
    rows.sort_by_cached_key(sort_key);
    // Two calls on one line are one place to look at.
    rows.dedup_by_key(|r| (r.kind, sort_key(r)));
    let guessed = rows.iter().filter(|r| r.certainty == "guessed").count();
    if guessed > 0 {
        let rows = count(
            guessed,
            "row is a guess: neither a proven problem nor proven harmless",
            "rows are guesses: neither proven problems nor proven harmless",
        );
        radar.notes.insert(format!("{rows}."));
    }
    let conflicts = rows.iter().filter(|r| r.level == "conflict").count();
    let risks = rows.len() - conflicts;
    let certain = rows.iter().filter(|r| r.level == "conflict" && r.certainty == "certain").count();
    if rows.len() > MAX_ROWS {
        radar.notes.insert(format!("Only the first {MAX_ROWS} of {} rows are listed.", rows.len()));
        rows.truncate(MAX_ROWS);
    }
    let notes: Vec<String> = std::mem::take(&mut radar.notes).into_iter().collect();
    drop(radar);
    let coverage = Coverage { complete: notes.is_empty(), notes };
    Ok(Report { version: 1, project: name, checkouts: list, rows, conflicts, risks, coverage, certain })
}

type SortKey = (bool, bool, usize, bool, String, i64, String, String, i64, String, String);

/// Conflicts before risks, proof before guesses, and first what Git does not report.
fn sort_key(r: &Row) -> SortKey {
    let kind = ["stale_call", "duplicate_definition", "same_definition"].iter().position(|k| *k == r.kind).unwrap_or(3);
    (
        r.level != "conflict",
        r.certainty != "certain",
        kind,
        r.git != Some("clean"),
        r.left.path.clone(),
        r.left.line,
        r.definition.clone(),
        r.right.path.clone(),
        r.right.line,
        r.left.checkout.clone(),
        r.right.checkout.clone(),
    )
}

fn told(r: &Row) -> String {
    let at = |p: &Place| format!("{} {}:{}", p.checkout, p.path, p.line);
    let verb = |p: &Place| match p.change {
        "added" => "adds it",
        "removed" if p.after.is_some() => "renames it",
        "removed" => "removes it",
        "signature" => "changes the signature",
        _ if r.definition == p.path => "edits it",
        _ => "changes the body",
    };
    let right = match &r.right.after {
        Some(call) if r.right.change == "call" => {
            format!("{}{} calls {call}", at(&r.right), r.right.caller.as_ref().map_or(String::new(), |c| format!(" {c}")))
        }
        _ => format!("{} {}", at(&r.right), verb(&r.right)),
    };
    let git = match r.git {
        Some("clean") => " (git merges it cleanly)",
        Some(_) => " (git reports a conflict there)",
        None => "",
    };
    let guess = if r.certainty == "guessed" { " guess" } else { "" };
    format!("  {}{guess} {} `{}`: {} {}; {right}{git}", r.level, r.kind, r.definition, at(&r.left), verb(&r.left))
}

/// The first `max` certain conflicts, one line each.
pub(crate) fn conflicts(r: &Report, max: usize) -> Vec<String> {
    let certain = r.rows.iter().filter(|r| r.level == "conflict" && r.certainty == "certain");
    certain.take(max).map(|r| told(r).trim_start().to_string()).collect()
}

pub fn render(r: &Report) -> String {
    let guessed = r.conflicts - r.certain;
    let mut parts = Vec::new();
    if r.certain > 0 {
        parts.push(count(r.certain, "certain conflict", "certain conflicts"));
    }
    if guessed > 0 {
        parts.push(count(guessed, "possible conflict (guess)", "possible conflicts (guess)"));
    }
    if r.risks > 0 {
        parts.push(count(r.risks, "risk", "risks"));
    }
    let found = if parts.is_empty() { "nothing found".to_string() } else { parts.join(", ") };
    let mut out = format!("fox radar: {found} across {}\n", count(r.checkouts.len(), "checkout", "checkouts"));
    for (level, certainty, total, cap) in [
        ("conflict", Some("certain"), r.certain, TEXT_CERTAIN),
        ("conflict", Some("guessed"), guessed, TEXT_OTHER),
        ("risk", None, r.risks, TEXT_OTHER),
    ] {
        let rows = r.rows.iter().filter(|r| r.level == level && certainty.is_none_or(|c| r.certainty == c));
        for row in rows.take(cap) {
            let _ = writeln!(out, "{}", told(row));
            if row.kind == "stale_call" {
                for (label, text) in [("before:", &row.left.before), ("after: ", &row.left.after)] {
                    if let Some(text) = text {
                        let _ = writeln!(out, "    {label} {text}");
                    }
                }
            }
        }
        if total > cap {
            let what = if certainty == Some("guessed") { "guessed conflict" } else { level };
            let _ = writeln!(out, "  +{} more {what} rows (--json lists them)", total - cap);
        }
    }
    out.push_str("compared:\n");
    for c in &r.checkouts {
        let _ =
            write!(out, "  {}{} {}", c.name, if c.current { " (current)" } else { "" }, c.worktree.as_deref().unwrap_or("not checked out"));
        out.push_str(&match c.changed_files {
            0 => ", no changes".to_string(),
            n => format!(", {}", count(n, "changed file", "changed files")),
        });
        if c.dirty {
            out.push_str(", uncommitted work");
        }
        for a in &c.agents {
            let _ = write!(out, ", {} {} {}", a.id, a.harness, a.status);
        }
        out.push('\n');
    }
    for note in &r.coverage.notes {
        let _ = writeln!(out, "note: {note}");
    }
    out
}

/// `fox radar [REV...] [--mine] [--all] [--base REV] [--json]`; None for a usage error.
pub fn cli(a: &crate::cli::Args, cwd: &Path) -> Option<Result<Report>> {
    crate::bg::be_gentle();
    let revs = a.pos[1..].to_vec();
    if revs.iter().any(|r| r.starts_with('-') || r.is_empty()) {
        return None;
    }
    let o = Options { revs, mine: a.flags.contains("mine"), all: a.all, base: a.opt.get("base").cloned() };
    Some(run(cwd, &o))
}
