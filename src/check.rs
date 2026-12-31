//! `fox check`: the edit-completeness gate. It reads the working-tree diff against HEAD (or the
//! base of the branch), finds
//! changed signatures and removed definitions. It reports untouched callers of changed signatures
//! and calls that still use removed names. Certain callers block, and guesses block in strict mode.
//!
//! The tree-sitter index answers, so `fresh` re-indexes changed files first: the agent's own
//! edits move lines and add callers the index has not seen yet.

use crate::checkouts::Base;
use crate::moved::{self, Moved};
use crate::project::Project;
use crate::radar::{self, facts::Facts};
use crate::tsjs::Rebound;
use anyhow::{Result, bail};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::process::Command;

/// One call site that needs an update.
#[derive(Debug, Clone)]
pub struct Site {
    pub path: String,
    pub line: i64,
    /// `Type.name`, or None for a file-level use.
    pub caller: Option<String>,
    /// The caller's handle (`c:1f`); None at file level and for callers found only at HEAD.
    pub handle: Option<String>,
    /// The changed definitions it uses.
    pub targets: Vec<String>,
    /// Same-name candidates of a guessed resolution (0 or -1: certain).
    pub amb: i64,
    /// Why a guess is one, when its number of candidates does not say it.
    pub reason: Option<String>,
    /// The name and file of each definition behind `targets`.
    from: BTreeSet<(String, String)>,
}

impl Site {
    /// The name and file of each definition it uses.
    pub(crate) fn uses(&self) -> impl Iterator<Item = &(String, String)> {
        self.from.iter()
    }

    fn add_target(&mut self, target: &str, path: &str) {
        if !self.targets.iter().any(|name| name == target) {
            self.targets.push(target.to_string());
        }
        self.from.insert((target.to_string(), path.to_string()));
    }

    /// Adds the targets of `other` called `name`.
    fn take_targets(&mut self, other: &Site, name: &str) {
        other.from.iter().filter(|(target, _)| target == name).for_each(|(target, path)| self.add_target(target, path));
    }

    fn drop_target(&mut self, from: &(String, String)) -> bool {
        let had = self.from.remove(from);
        if !self.from.iter().any(|(name, _)| *name == from.0) {
            self.targets.retain(|name| *name != from.0);
        }
        had
    }

    fn without_targets(&self) -> Site {
        Site { targets: Vec::new(), from: BTreeSet::new(), ..self.clone() }
    }
}

/// A definition whose signature changed, or that the diff removed or renamed.
#[derive(Debug, Clone)]
pub struct Changed {
    pub name: String,
    pub path: String,
    pub line: i64,
}

#[derive(Debug, Default)]
pub struct Report {
    pub changed: Vec<Changed>,
    /// Certain call sites of the changed definitions, touched or not.
    pub certain: usize,
    pub missed: Vec<Site>,
    pub guesses: Vec<Site>,
    /// Calls that do not pass a renamed parameter by its old name, so the change does not reach them.
    pub unaffected: usize,
    /// Test files that start a process, which may run a changed definition: no call shows it.
    pub process_tests: Vec<String>,
    /// `--strict`: an untouched guessed caller blocks too.
    pub strict: bool,
    /// The commit named with `--base`; None for the default, HEAD.
    pub base: Option<Base>,
    /// Filled by [`prove`]; complete stays false until then.
    pub coverage: Coverage,
    pub stale: bool,
    /// A changed file, and one that usually changes with it and did not.
    pub usual: Option<(String, crate::cochange::Pair)>,
    evidence: Evidence,
}

/// Whether the lists provably cover the indexed scope, and each known limit that applies.
#[derive(Debug, Default, serde::Serialize)]
pub struct Coverage {
    pub complete: bool,
    pub notes: Vec<String>,
}

/// What a check does about files that changed since they were indexed.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Index {
    /// Judge from the rows as they are.
    Stored,
    /// Index again when a definition changed.
    Refresh,
    /// The caller has just refreshed it.
    Current,
}

/// What [`prove`] needs from a run to decide coverage and freshness.
#[derive(Debug, Default)]
struct Evidence {
    fresh: bool,
    files: Vec<String>,
    skipped: usize,
    unsigned: usize,
    overloaded: usize,
    removed: usize,
    unmatched: usize,
    targets: Vec<(i64, String)>,
    accepted: std::collections::HashSet<(i64, String, i64)>,
    dropped: usize,
    /// Calls to a removed definition in the HEAD index that could not be matched to the working tree.
    unread: usize,
}

impl Report {
    pub fn blocks(&self) -> bool {
        !self.blocked_by().is_empty()
    }

    /// Calls the check found but could not judge.
    fn unchecked(&self) -> usize {
        self.evidence.dropped + self.evidence.unread
    }

    /// Why the check exits 3.
    fn blocked_by(&self) -> Vec<&'static str> {
        [
            (!self.missed.is_empty(), "certain_callers"),
            (self.strict && !self.guesses.is_empty(), "guessed_callers"),
            (self.strict && self.unchecked() > 0, "unchecked_calls"),
        ]
        .into_iter()
        .filter_map(|(blocks, why)| blocks.then_some(why))
        .collect()
    }
}

/// Most rows of each list that [`render`] prints.
const MISSED_ROWS: usize = 30;
const GUESS_ROWS: usize = 10;
type Hunks = HashMap<String, Vec<(i64, i64)>>;

#[derive(Debug, Clone, Copy)]
pub(crate) struct Hunk {
    pub old: i64,
    pub old_len: i64,
    pub new: i64,
    pub new_len: i64,
}

impl Hunk {
    /// The ranges of a `@@ -1,2 +1,3 @@` header.
    pub(crate) fn parse(header: &str) -> Result<Hunk> {
        let range = |word: &str, sign| -> Result<(i64, i64)> {
            let word = word.strip_prefix(sign).ok_or_else(|| anyhow::anyhow!("invalid git hunk"))?;
            let (start, len) = word.split_once(',').unwrap_or((word, "1"));
            Ok((start.parse()?, len.parse()?))
        };
        let mut words = header.trim_start_matches("@@ ").split_whitespace();
        let (old, old_len) = range(words.next().unwrap_or(""), '-')?;
        let (new, new_len) = range(words.next().unwrap_or(""), '+')?;
        Ok(Hunk { old, old_len, new, new_len })
    }

    fn working_line(self, old: i64) -> Option<i64> {
        let after = self.old + self.old_len + i64::from(self.old_len == 0);
        let new_after = self.new + self.new_len + i64::from(self.new_len == 0);
        if old < after && self.old_len > 0 && old >= self.old {
            None
        } else if old >= after {
            Some(old + new_after - after)
        } else {
            Some(old)
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct FileDiff {
    pub tracked: bool,
    pub hunks: Vec<Hunk>,
}

impl FileDiff {
    fn working_line(&self, old: i64) -> Option<i64> {
        self.hunks.iter().rev().find(|h| h.old < old || h.old == old && h.old_len > 0).map_or(Some(old), |h| h.working_line(old))
    }

    fn touches_old(&self, first: i64, last: i64) -> bool {
        self.hunks.iter().any(|h| if h.old_len == 0 { first <= h.old && h.old < last } else { h.old <= last && first < h.old + h.old_len })
    }

    pub(crate) fn touches_new(&self, first: i64, last: i64) -> bool {
        !self.tracked
            || self
                .hunks
                .iter()
                .any(|h| if h.new_len == 0 { first <= h.new && h.new < last } else { h.new <= last && first < h.new + h.new_len })
    }
}

pub(crate) fn git_output(cmd: &mut Command) -> Result<Vec<u8>> {
    let out = cmd.output()?;
    if !out.status.success() {
        bail!("git failed: {}", String::from_utf8_lossy(&out.stderr).trim())
    }
    Ok(out.stdout)
}

pub(crate) fn git(root: &Path, args: &[&str]) -> Result<String> {
    Ok(String::from_utf8(git_output(crate::gitsnap::command(root).args(args))?)?)
}

/// The hunks of the changed source files, read by few Git calls. A file is left out when its patch
/// cannot be told apart from another one.
fn patches(root: &Path, head: &str, names: &[u8]) -> Result<HashMap<String, Vec<Hunk>>> {
    let fields: Vec<&[u8]> = names.split(|b| *b == 0).filter(|s| !s.is_empty()).collect();
    let paths: Vec<&str> = fields
        .chunks(2)
        .filter(|entry| matches!(entry[0], b"A" | b"M" | b"D"))
        .filter_map(|entry| std::str::from_utf8(entry.get(1)?).ok())
        .filter(|path| crate::lang::for_path(path).is_some() && !path.contains('\n'))
        .collect();
    let mut out = HashMap::new();
    for paths in paths.chunks(200) {
        let bytes = git_output(
            crate::gitsnap::command(root)
                .args(["--literal-pathspecs", "diff", "--raw", "--no-abbrev", "-z", "-p", "-U0", "--text", "--no-color"])
                .args(["--no-ext-diff", "--no-textconv", "--no-renames", head, "--"])
                .args(paths),
        )?;
        out.extend(crate::radar::read_diff(&bytes)?.into_iter().filter_map(|file| Some((file.path, file.hunks?))));
    }
    Ok(out)
}

/// The changed files, and how many changed source paths were left out for not being UTF-8.
pub(crate) fn diff(root: &Path, head: &str) -> Result<(BTreeMap<String, FileDiff>, usize)> {
    let mut unreadable = 0;
    let names =
        git_output(crate::gitsnap::command(root).args(["diff", "--name-status", "-z", "--no-renames", "--no-ext-diff", head, "--"]))?;
    let mut files = BTreeMap::new();
    let mut together = patches(root, head, &names)?;
    let mut entries = names.split(|b| *b == 0).filter(|s| !s.is_empty());
    while let Some(status) = entries.next() {
        let Some(path) = entries.next() else { bail!("missing path in git diff") };
        let Ok(path) = std::str::from_utf8(path) else {
            unreadable += usize::from(crate::lang::for_path(&String::from_utf8_lossy(path)).is_some());
            continue;
        };
        if crate::lang::for_path(path).is_none() {
            continue;
        }
        if let Some(hunks) = together.remove(path) {
            files.insert(path.to_string(), FileDiff { tracked: status != b"A", hunks });
            continue;
        }
        // Git selects the literal path, so patch headers need no filename decoding.
        let patch = git_output(crate::gitsnap::command(root).args([
            "--literal-pathspecs",
            "diff",
            "-U0",
            "--text",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--no-renames",
            head,
            "--",
            path,
        ]))?;
        let patch = String::from_utf8_lossy(&patch);
        let hunks = patch.lines().filter(|line| line.starts_with("@@ ")).map(Hunk::parse).collect::<Result<_>>()?;
        files.insert(path.to_string(), FileDiff { tracked: status != b"A", hunks });
    }
    for path in &crate::gitsnap::untracked(root)? {
        match std::str::from_utf8(path) {
            Ok(path) => {
                files.entry(path.to_string()).or_default();
            }
            Err(_) => unreadable += usize::from(crate::lang::for_path(&String::from_utf8_lossy(path)).is_some()),
        }
    }
    Ok((files, unreadable))
}

pub fn hunks(root: &Path) -> Result<Hunks> {
    Ok(diff(root, "HEAD")?
        .0
        .into_iter()
        .map(|(path, file)| {
            let ranges = if file.tracked {
                file.hunks.iter().map(|h| (h.new.max(1), (h.new + h.new_len - 1).max(h.new).max(1))).collect()
            } else {
                vec![(1, i64::MAX)]
            };
            (path, ranges)
        })
        .collect())
}

/// The checkout `cwd` is in must be the one the project indexes: a linked worktree's files are
/// not in the index.
pub(crate) fn same_checkout(p: &Project, cwd: &Path) -> Result<()> {
    let top = PathBuf::from(git(cwd, &["rev-parse", "--show-toplevel"])?.trim());
    let canon = |x: &Path| std::fs::canonicalize(x).unwrap_or_else(|_| x.to_path_buf());
    if canon(&top) != canon(&p.root) {
        bail!("{} is a linked worktree; fox indexes {} only, so run this command there", top.display(), p.root.display());
    }
    Ok(())
}

struct Signature<'a> {
    /// Index in `Parsed::defs`.
    at: usize,
    name: String,
    text: Option<&'a str>,
    line: i64,
    start: i64,
    end: i64,
    arity: Option<crate::statictype::Arity>,
}

fn signatures<'a>(path: &str, text: &'a str) -> Vec<Signature<'a>> {
    let Some(lang) = crate::lang::for_path(path) else { return Vec::new() };
    let parsed = crate::tsindex::extract(lang, text.as_bytes());
    parsed
        .defs
        .iter()
        .enumerate()
        .filter_map(|(i, def)| {
            if !crate::tsindex::is_callable_kind(&def.kind) && !def.field_fn {
                return None;
            }
            let name = parsed.container_of(i).map_or_else(|| def.name.clone(), |parent| format!("{parent}.{}", def.name));
            let (header, start) = def.signature(text).map_or((None, i64::from(def.line)), |(header, line)| (Some(header), line));
            let end = start + header.map_or(0, |header| header.bytes().filter(|&b| b == b'\n').count() as i64);
            Some(Signature { at: i, name, text: header, line: i64::from(def.line), start, end, arity: def.arity })
        })
        .collect()
}

fn same_signature(path: &str, old: &str, new: &str) -> bool {
    if old == new {
        return true;
    }
    let Some(lang) = crate::lang::for_path(path).filter(|lang| lang.name == "python") else { return false };
    let mut parser = tree_sitter::Parser::new();
    if parser.set_language(&lang.language()).is_err() {
        return false;
    }
    fn tokens<'a>(parser: &mut tree_sitter::Parser, source: &'a str) -> Option<Vec<(u16, &'a str)>> {
        let tree = parser.parse(source, None)?;
        let root = tree.root_node();
        if root.has_error() {
            return None;
        }
        let mut tokens = Vec::new();
        let mut pending = vec![root];
        while let Some(node) = pending.pop() {
            if node.child_count() == 0 || node.kind() == "string" {
                let text = source.get(node.byte_range())?;
                if node.kind() != "comment" || text.trim_start_matches('#').trim_start().starts_with("type:") {
                    tokens.push((node.kind_id(), text));
                }
            } else {
                pending.extend((0..node.child_count()).rev().filter_map(|i| node.child(i)));
            }
        }
        Some(tokens)
    }
    let old = format!("{old}\n    pass\n");
    let new = format!("{new}\n    pass\n");
    tokens(&mut parser, &old).is_some_and(|old| tokens(&mut parser, &new).as_ref() == Some(&old))
}

/// The argument names whose calls the change of a definition affects. None: any call may be affected.
fn affected_names(path: &str, old: (&Facts, &Signature), new: (&Facts, &Signature)) -> Option<Vec<String>> {
    let names = radar::affected_names(path, &old.0.header(old.1.at)?, &new.0.header(new.1.at)?);
    // `Facts` leaves out comments, and a type comment is part of a Python signature.
    let typed = |def: &Signature| def.text.is_some_and(|text| text.contains('#') && text.contains("type:"));
    names.filter(|_| !(path.ends_with(".py") && (typed(old.1) || typed(new.1))))
}

#[derive(Default)]
struct Definitions {
    current: Vec<(String, String, i64)>,
    added: std::collections::HashSet<(String, String, i64)>,
    /// Those of `current` that only calls with one of these argument names notice.
    renamed: HashMap<(String, String, i64), Vec<String>>,
    /// How many arguments those of `current` took before.
    former: HashMap<(String, String, i64), crate::statictype::Arity>,
    removed: Vec<(String, String, i64)>,
    /// Changed source files whose definitions were not compared.
    skipped: Vec<String>,
    /// Callables in changed files with no parsed signature to compare.
    unsigned: usize,
    /// Changed files with more than one callable of the same qualified name, at HEAD or now:
    /// matching by name can miss a changed or removed overload.
    overloaded: usize,
}

fn changed_definitions(root: &Path, head: &str, files: &BTreeMap<String, FileDiff>) -> Result<Definitions> {
    let mut out = Definitions::default();
    let mut blobs = crate::gitsnap::Blobs::open(root)?;
    for (path, diff) in files {
        if crate::lang::for_path(path).is_none() {
            continue;
        }
        if crate::tiers::is_denied_path(path) {
            out.skipped.push(path.clone());
            continue;
        }
        let absolute = root.join(path);
        if std::fs::symlink_metadata(&absolute).is_ok_and(|m| !m.is_file() || m.len() > crate::tsindex::MAX_FILE) {
            out.skipped.push(path.clone());
            continue;
        }
        let current = match std::fs::read_to_string(absolute) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(_) => {
                out.skipped.push(path.clone());
                continue;
            }
        };
        let old = if diff.tracked {
            match blobs.text(head, path)? {
                Some(text) => text,
                None => {
                    out.skipped.push(path.clone());
                    continue;
                }
            }
        } else {
            String::new()
        };
        let old_defs = signatures(path, &old);
        let new_defs = signatures(path, &current);
        out.unsigned += new_defs.iter().filter(|def| def.text.is_none()).count()
            + old_defs.iter().filter(|old| old.text.is_none() && !new_defs.iter().any(|new| new.name == old.name)).count();
        let repeats_a_name =
            |defs: &[Signature]| defs.iter().enumerate().any(|(i, def)| defs[..i].iter().any(|other| other.name == def.name));
        out.overloaded += usize::from(repeats_a_name(&old_defs) || repeats_a_name(&new_defs));
        let facts = std::cell::LazyCell::new(|| {
            let read = |text: &str| crate::lang::for_path(path).and_then(|lang| Facts::read(lang, text.as_bytes()));
            read(&old).zip(read(&current))
        });
        for new in &new_defs {
            let Some(header) = new.text else { continue };
            let before: Vec<&Signature> = old_defs.iter().filter(|old| old.name == new.name).collect();
            if before.iter().any(|old| old.text.is_none_or(|old| same_signature(path, old, header))) {
                continue;
            }
            let names = facts
                .as_ref()
                .map_or_else(Vec::new, |(was, now)| before.iter().filter_map(|old| affected_names(path, (was, old), (now, new))).collect());
            if names.iter().any(Vec::is_empty) {
                continue;
            }
            let key = (path.clone(), new.name.clone(), new.line);
            if before.is_empty() {
                out.added.insert(key.clone());
            }
            if let [names] = &names[..]
                && before.len() == 1
            {
                out.renamed.insert(key.clone(), names.clone());
            }
            if let [Signature { arity: Some(arity), .. }] = before[..] {
                out.former.insert(key.clone(), *arity);
            }
            out.current.push(key);
        }
        if crate::lang::for_path(path).is_some_and(|lang| lang.family == "js") {
            let kept = |name: &str| new_defs.iter().any(|new| new.name == name);
            let hidden = crate::tsjs::unexported(path, &old, &current).into_iter().filter(|(name, _)| kept(name));
            out.removed.extend(hidden.map(|(name, line)| (path.clone(), name, line)));
        }
        for old in &old_defs {
            if old.text.is_some() && diff.touches_old(old.start, old.end) && !new_defs.iter().any(|new| new.name == old.name) {
                out.removed.push((path.clone(), old.name.clone(), old.line));
            }
        }
    }
    Ok(out)
}

// Bump the cache version when a change can alter the historical resolver's output.
const HEAD_INDEX_VERSION: &str = concat!("3:", env!("CARGO_PKG_VERSION"));

fn head_cache_key(head: &str, tree: &Path, files: &[crate::inventory::Entry]) -> std::io::Result<String> {
    let mut hash = Sha256::new();
    for file in files {
        let bytes = std::fs::read(tree.join(&file.rel))?;
        hash.update(file.rel.as_bytes());
        hash.update([0]);
        hash.update((bytes.len() as u64).to_le_bytes());
        hash.update(bytes);
    }
    Ok(format!("{HEAD_INDEX_VERSION}:{}:{head}:{:x}", crate::db::LATEST, hash.finalize()))
}

fn open_head_cache(path: &Path, key: &str) -> Option<(Connection, i64)> {
    let c = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
    let id = c
        .query_row("SELECT p.id FROM check_head_cache h JOIN project p ON p.id = h.project_id WHERE h.key = ?1", [key], |r| r.get(0))
        .ok()?;
    // A check can read file hashes even when the historical lookup finds no target.
    c.prepare("SELECT project_id, path, hash FROM ts_file LIMIT 0").ok()?;
    Some((c, id))
}

fn save_head_cache(c: &Connection, path: &Path, key: &str, id: i64) -> Result<()> {
    let dir = path.parent().expect("HEAD cache directory");
    std::fs::create_dir_all(dir)?;
    let file = tempfile::NamedTempFile::new_in(dir)?;
    c.execute_batch("CREATE TABLE check_head_cache(key TEXT PRIMARY KEY, project_id INTEGER NOT NULL)")?;
    c.execute("INSERT INTO check_head_cache VALUES (?1, ?2)", rusqlite::params![key, id])?;
    c.backup(rusqlite::MAIN_DB, file.path(), None::<fn(rusqlite::backup::Progress)>)?;
    // Readers see a complete database even when checks for different commits overlap.
    file.persist(path)?;
    Ok(())
}

/// The files of `commit` in `dir/tree`, written through a private index.
pub(crate) fn checkout_tree(root: &Path, commit: &str, dir: &Path) -> Result<PathBuf> {
    let tree = dir.join("tree");
    std::fs::create_dir(&tree)?;
    let git = || {
        let mut c = crate::gitsnap::command(root);
        c.env("GIT_INDEX_FILE", dir.join("index")).env("GIT_LFS_SKIP_SMUDGE", "1");
        c
    };
    git_output(git().args(["read-tree", commit]))?;
    git_output(git().arg("--work-tree").arg(&tree).args(["checkout-index", "--all", "--prefix", &format!("{}/", tree.display())]))?;
    Ok(tree)
}

// Use the ordinary resolver on HEAD so a rename or deletion has the same evidence on later runs.
fn historical_sites(
    p: &Project,
    settings: &str,
    head: &str,
    cache: &str,
    tree: &Path,
    diff: &BTreeMap<String, FileDiff>,
    removed: &[(String, String, i64)],
) -> Result<(Connection, i64, Sites)> {
    let overrides = std::sync::Arc::new(crate::inventory::overrides_for(settings));
    let mut files = crate::inventory::walk(tree, &overrides, None).entries;
    let oversized_python = files.iter().any(|entry| {
        entry.rel.ends_with(".py")
            && entry.size > crate::tsindex::MAX_FILE
            && crate::tiers::classify_file(&entry.rel, entry.size, &overrides) != crate::tiers::Tier::Skip
    });
    files.retain(|entry| {
        crate::tsindex::is_indexable(&entry.rel, entry.size)
            && crate::tiers::classify_file(&entry.rel, entry.size, &overrides) == crate::tiers::Tier::Code
    });
    files.sort_unstable_by(|a, b| a.rel.cmp(&b.rel));
    // Hash the actual checkout rather than the Git blobs: filters and ignore rules can change
    // what the resolver sees even when the commit is unchanged.
    let key = head_cache_key(head, tree, &files).ok();
    let cache_path = crate::db::home().join("check-head").join(cache);
    if let Some(key) = &key
        && let Some((c, id)) = open_head_cache(&cache_path, key)
        && let Ok(mut sites) = collect_sites(&c, &Project { id, ..p.clone() }, diff, removed, &Definitions::default(), Some(tree), head)
    {
        if oversized_python {
            sites.downgrade_python();
        }
        return Ok((c, id, sites));
    }

    let mut c = Connection::open_in_memory()?;
    crate::db::migrate(&c)?;
    let at_head = crate::project::ensure(&c, &crate::project::locate(tree))?;
    {
        let tx = c.transaction()?;
        let mut add = tx.prepare(
            "INSERT INTO node(project_id,kind,key,name,path,size,mtime,tier,source,updated_at)
             VALUES (?1,'file',?2,?2,?2,?3,?4,3,'filesystem',0)",
        )?;
        for entry in &files {
            add.execute(rusqlite::params![at_head.id, entry.rel, entry.size as i64, entry.mtime])?;
        }
        drop(add);
        tx.commit()?;
    }
    let indexed = crate::tsindex::index_project(&mut c, &at_head)?;
    let mut sites = collect_sites(&c, &Project { id: at_head.id, ..p.clone() }, diff, removed, &Definitions::default(), Some(tree), head)?;
    if oversized_python || indexed.parsed != files.len() {
        sites.downgrade_python();
    }
    if let Some(key) = &key
        && indexed.parsed == files.len()
    {
        let _ = save_head_cache(&c, &cache_path, key, at_head.id);
    }
    Ok((c, at_head.id, sites))
}

pub(crate) fn index(c: &mut Connection, p: &Project) -> Result<()> {
    let _lock = crate::bg::lock_index_run(p.id)?;
    let st = crate::inventory::index_inventory(c, p)?;
    crate::tsindex::index_project_with(c, p, st.delta.as_ref())?;
    crate::inventory::mark_indexed(c, p)
}

fn ignore_rust_doc_lines(lang: &crate::lang::Lang, text: &str, ignored: &mut [bool]) {
    let mut parser = tree_sitter::Parser::new();
    if parser.set_language(&lang.language()).is_err() {
        return;
    }
    let Some(tree) = parser.parse(text, None) else { return };
    let lines: Vec<_> = text.split('\n').collect();
    let root = tree.root_node();
    let mut cursor = root.walk();
    for node in root.named_children(&mut cursor) {
        if !matches!(node.kind(), "line_comment" | "block_comment") || node.child_by_field_name("outer").is_none() {
            continue;
        }
        let start = node.start_position();
        let end = node.end_position();
        if lines[start.row][..start.column].trim().is_empty() && (end.column == 0 || lines[end.row][end.column..].trim().is_empty()) {
            ignored[start.row..end.row + usize::from(end.column != 0)].fill(true);
        }
    }
}

fn caller_context_matches(root: &Path, head: &str, path: &str) -> bool {
    let Some(lang) = crate::lang::for_path(path) else { return false };
    let (Ok(old), Ok(new)) = (git(root, &["show", &format!("{head}:{path}")]), std::fs::read_to_string(root.join(path))) else {
        return false;
    };
    if old == new {
        return true;
    }
    if old.len().max(new.len()) as u64 > crate::tsindex::MAX_FILE {
        return false;
    }
    // A same-file rename can move the call without changing the surrounding bindings.
    let context = |text: &str| {
        let parsed = crate::tsindex::extract(lang, text.as_bytes());
        let mut ignored = vec![false; text.lines().count()];
        if lang.name == "rust" {
            ignore_rust_doc_lines(lang, text, &mut ignored);
        }
        for def in &parsed.defs {
            if def.container.is_none() && crate::tsindex::is_callable_kind(&def.kind) {
                let start = def.signature(text).map_or(i64::from(def.line), |(_, start)| start);
                if let Some(lines) = ignored.get_mut((start as usize).saturating_sub(1)..def.end_line as usize) {
                    lines.fill(true);
                }
            }
        }
        let outside = text
            .lines()
            .zip(ignored)
            .filter(|(line, ignored)| !*ignored && !line.trim().is_empty())
            .map(|(line, _)| line.to_owned())
            .collect::<Vec<_>>();
        let imports = parsed.refs.into_iter().filter(|r| r.kind == "import").map(|r| (r.name, r.via)).collect::<Vec<_>>();
        (outside, imports)
    };
    context(&old) == context(&new)
}

#[derive(Default)]
struct Sites {
    certain: BTreeMap<(String, i64), (Site, bool)>,
    guesses: BTreeMap<(String, i64), Site>,
    /// The resolved definitions: (id, name).
    targets: Vec<(i64, String)>,
    /// Indexed call rows the lists account for: (target id, path, indexed line).
    accepted: std::collections::HashSet<(i64, String, i64)>,
    /// Indexed call rows left out because their file changed since it was indexed.
    dropped: usize,
    /// HEAD call rows left out because their line holds several calls to the name.
    unread: usize,
    /// Changed definitions the index has no symbol for.
    unmatched: usize,
    /// Calls that do not pass a renamed parameter by its old name.
    unaffected: std::collections::BTreeSet<(String, i64)>,
}

impl Sites {
    fn downgrade_python(&mut self) {
        self.certain.retain(|key, (site, hit)| {
            if !site.path.ends_with(".py") {
                return true;
            }
            if !*hit {
                let guess = self.guesses.entry(key.clone()).or_insert_with(|| Site { amb: 1, ..site.without_targets() });
                site.targets.iter().for_each(|name| guess.take_targets(site, name));
            }
            false
        });
    }

    /// Apply what became of the removed definition `from` to the calls at `key`.
    fn judge(&mut self, key: &(String, i64), from: &(String, String), moved: &Moved) {
        if *moved == Moved::Broken {
            return;
        }
        if let Some((site, hit)) = self.certain.get_mut(key)
            && site.drop_target(from)
        {
            if let Moved::Unclear(why) = moved
                && !*hit
            {
                let guess = || Site { amb: 1, reason: Some(why.clone()), ..site.without_targets() };
                self.guesses.entry(key.clone()).or_insert_with(guess).add_target(&from.0, &from.1);
            }
            if site.targets.is_empty() {
                self.certain.remove(key);
            }
        } else if *moved == Moved::Fits
            && let Some(site) = self.guesses.get_mut(key)
        {
            site.drop_target(from);
        }
    }
}

fn collect_sites(
    c: &Connection,
    p: &Project,
    files: &BTreeMap<String, FileDiff>,
    defs: &[(String, String, i64)],
    changes: &Definitions,
    baseline: Option<&Path>,
    head: &str,
) -> Result<Sites> {
    let (project_id, root) = (p.id, p.root.as_path());
    let historical = baseline.is_some();
    let mut sites = Sites::default();
    let mut targets = HashMap::new();
    let mut names = HashMap::new();
    let mut former = HashMap::new();
    let mut added = std::collections::HashSet::new();
    let mut q = c.prepare(
        "SELECT id, name, json_extract(meta,'$.parent'), json_extract(meta,'$.k'), COALESCE(json_extract(meta,'$.f'),0) FROM node
         WHERE project_id = ?1 AND kind = 'symbol' AND source = 'treesitter' AND path = ?2 AND line = ?3",
    )?;
    for def @ (path, key, line) in defs {
        let name = key.rsplit('.').next().unwrap_or(key);
        let before = targets.len();
        let ids = q.query_map(rusqlite::params![project_id, path, line], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?, r.get::<_, String>(3)?, r.get::<_, bool>(4)?))
        })?;
        for id in ids {
            let (id, indexed, parent, kind, field_fn) = id?;
            let qualified = parent.filter(|p| !p.is_empty()).map_or_else(|| indexed.clone(), |p| format!("{p}.{indexed}"));
            if qualified == *key && (field_fn || crate::tsindex::is_callable_kind(&kind)) {
                targets.insert(id, (name, path));
                if changes.added.contains(def) {
                    added.insert(id);
                }
                names.extend(changes.renamed.get(def).map(|renamed| (id, renamed)));
                let family = crate::lang::for_path(path).map_or("", |l| l.family);
                former.extend(changes.former.get(def).map(|arity| (id, (*arity, family))));
            }
        }
        sites.unmatched += usize::from(targets.len() == before);
    }
    sites.targets = targets.iter().map(|(id, (name, _))| (*id, name.to_string())).collect();
    sites.targets.sort_unstable();
    if targets.is_empty() {
        return Ok(sites);
    }
    let mut bindings = Vec::new();
    let indexed_project = Project { root: baseline.unwrap_or(root).to_path_buf(), ..p.clone() };
    for id in targets.keys() {
        bindings.push(format!("({id}, {id}, 0)"));
        if let Some(method) = crate::tscode::by_id(c, *id) {
            for interface in crate::tscode::caller_interfaces(c, &indexed_project, &method)? {
                bindings.push(format!("({interface}, {id}, 1)"));
            }
        }
    }
    // The old calls of a definition that now takes another number of arguments can resolve to one
    // that merely shares its name.
    let mut namesakes = c.prepare(
        "SELECT o.id, o.path FROM node t JOIN node o ON o.project_id = t.project_id AND o.name = t.name AND o.id <> t.id
         WHERE t.id = ?1 AND o.kind = 'symbol' AND o.source = 'treesitter'",
    )?;
    for (id, (_, family)) in &former {
        for other in namesakes.query_map([id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))? {
            let (other, path) = other?;
            if crate::lang::for_path(&path).is_some_and(|l| l.family == *family) && !targets.contains_key(&other) {
                bindings.push(format!("({other}, {id}, 2)"));
            }
        }
    }
    let bindings = bindings.join(",");
    let typed = crate::tscode::TYPED_INTERFACE_CALL;
    let mut q = c.prepare(&format!(
        "WITH binding(dst, target, indirect) AS (VALUES {bindings})
         SELECT r.path, r.line, r.src, s.name, json_extract(s.meta,'$.parent'), s.line, s.end_line, r.amb, r.dst, f.hash, r.via, r.rtype, b.target, b.indirect, r.name
         FROM ts_ref r LEFT JOIN node s ON s.id = r.src
         JOIN ts_file f ON f.project_id = r.project_id AND f.path = r.path
         JOIN binding b ON b.dst = r.dst
         WHERE r.project_id = ?1 AND r.kind = 'call' AND r.dst != 0 AND (b.indirect IN (0, 2) OR {typed})
         ORDER BY r.path, r.line, s.line, r.name, r.amb, b.target"
    ))?;
    let mut hashes = HashMap::new();
    let mut read = HashMap::new();
    let mut proofs = crate::tscode::CallProofFreshness::new(c, baseline.unwrap_or(root))
        .with_former(former.iter().map(|(id, (arity, _))| (*id, *arity)).collect());
    let mut same_line =
        c.prepare("SELECT count(*) FROM ts_ref WHERE project_id = ?1 AND path = ?2 AND line = ?3 AND kind = 'call' AND name = ?4")?;
    let rows = q.query_map([project_id], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, i64>(2)?,
            r.get::<_, Option<String>>(3)?,
            r.get::<_, Option<String>>(4)?,
            r.get::<_, Option<i64>>(5)?,
            r.get::<_, Option<i64>>(6)?,
            r.get::<_, i64>(7)?,
            r.get::<_, i64>(8)?,
            r.get::<_, String>(9)?,
            r.get::<_, Option<String>>(10)?,
            r.get::<_, Option<String>>(11)?,
            r.get::<_, i64>(12)?,
            r.get::<_, i64>(13)?,
            r.get::<_, String>(14)?,
        ))
    })?;
    for row in rows {
        let (path, mut line, src, name, parent, start, end, stored, dst, indexed_hash, via, rtype, target_id, indirect, called) = row?;
        let mut amb = if indirect == 1 { 1 } else { proofs.ambiguity(&path, project_id, dst, via.as_deref(), rtype.as_deref(), stored) };
        if indirect == 2 {
            let args = rtype.as_deref().and_then(|r| crate::statictype::split_count(r).1);
            if amb <= 0 || !args.is_some_and(|n| crate::statictype::takes(former[&target_id].0, n)) {
                continue;
            }
        }
        if amb > 0
            && indirect == 0
            && proofs.go_reaches_changed(&path, project_id, dst, via.as_deref(), rtype.as_deref(), stored, |id| targets.contains_key(&id))
        {
            amb = 0;
        }
        let (target, target_path) = targets[&target_id];
        // `export { load2 as load }`: `moved_python` and `judge_exports` compare it with what the
        // name was before.
        if added.contains(&target_id) {
            let script = |path: &str| crate::lang::for_path(path).is_some_and(|lang| lang.family == "js");
            let renamed = called != target && changes.removed.iter().any(|(_, name, _)| *name == called);
            if renamed && path.ends_with(".py")
                || crate::tsindex::js_import_marker(via.as_deref()).is_some() && changes.removed.iter().any(|(path, ..)| script(path))
            {
                continue;
            }
            amb = if renamed { amb.max(1) } else { amb };
        }
        let file = files.get(&path);
        let indexed_line = line;
        let (start, end) = (start.unwrap_or(line), end.unwrap_or(line));
        if historical && same_line.query_row(rusqlite::params![project_id, path, line, target], |r| r.get::<_, i64>(0))? != 1 {
            sites.unread += usize::from(!file.is_some_and(|f| f.touches_old(start, end)));
            continue;
        }
        let working_hash = hashes
            .entry((false, path.clone()))
            .or_insert_with(|| std::fs::read(root.join(&path)).ok().map(|bytes| crate::tsindex::content_hash(&bytes)));
        let hit = if !historical && working_hash.as_ref() == Some(&indexed_hash) {
            file.is_some_and(|f| f.touches_new(start, end))
        } else {
            if working_hash.is_none() || file.is_some_and(|f| f.touches_old(line, line)) {
                sites.dropped += 1;
                continue;
            }
            let baseline_matches = hashes
                .entry((true, path.clone()))
                .or_insert_with(|| {
                    git(root, &["show", &format!("{head}:{path}")]).ok().map(|text| crate::tsindex::content_hash(text.as_bytes()))
                })
                .as_ref()
                == Some(&indexed_hash);
            if !baseline_matches {
                sites.dropped += 1;
                continue;
            }
            if let Some(file) = file {
                let Some(mapped) = file.working_line(line) else {
                    sites.dropped += 1;
                    continue;
                };
                line = mapped;
            }
            file.is_some_and(|f| f.touches_old(start, end))
        };
        sites.accepted.insert((target_id, path.clone(), indexed_line));
        if let Some(names) = names.get(&target_id) {
            let facts = read.entry(path.clone()).or_insert_with(|| {
                let bytes = std::fs::read(root.join(&path)).ok()?;
                Facts::read(crate::lang::for_path(&path)?, &bytes)
            });
            match facts.as_ref().and_then(|facts| facts.passes(line, &called, names)) {
                Some(true) => {}
                Some(false) => {
                    sites.unaffected.insert((path, line));
                    continue;
                }
                None => amb = amb.max(1),
            }
        }
        let caller = name.map(|n| match parent {
            Some(p) if !p.is_empty() => format!("{p}.{n}"),
            _ => n,
        });
        let handle = caller.as_ref().filter(|_| !historical).map(|_| format!("c:{src:x}"));
        let key = (path.clone(), line);
        let site = || Site { path, line, caller, handle, targets: Vec::new(), amb, reason: None, from: BTreeSet::new() };
        let entry = if matches!(amb, -1 | 0) {
            let (entry, touched) = sites.certain.entry(key).or_insert_with(|| (site(), hit));
            *touched &= hit;
            entry
        } else if !hit {
            sites.guesses.entry(key).or_insert_with(site)
        } else {
            continue;
        };
        entry.add_target(target, target_path);
    }
    Ok(sites)
}

/// Re-resolve current call sites with the removed definitions available. This reads the
/// current imports and scopes, including in files that did not exist at the base.
fn collect_removed_calls(
    c: &mut Connection,
    p: &Project,
    baseline: &Connection,
    base_id: i64,
    base_tree: &Path,
    historical: &Sites,
    sites: &mut Sites,
) -> Result<()> {
    if historical.targets.is_empty() {
        return Ok(());
    }
    let tx = c.savepoint()?;
    let python_current = std::cell::OnceCell::new();
    let mut before = baseline.prepare(
        "SELECT n.path, n.line, n.lang, n.meta, json_extract(parent.meta,'$.parent'), parent.name
         FROM node n LEFT JOIN node parent ON parent.id = json_extract(n.meta,'$.pid')
         WHERE n.id = ?1",
    )?;
    let mut targets = HashMap::new();
    let mut names = std::collections::HashSet::new();
    let mut js_targets = HashMap::new();
    for (id, name) in &historical.targets {
        let (path, line, lang, meta, owner_parent, owner) = before.query_row([id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, Option<String>>(5)?,
            ))
        })?;
        // Parent IDs belong to the original index. Find the equivalent current scope.
        let parent = if let Some(owner) = owner {
            let mut q = tx.prepare_cached(
                "SELECT id FROM node WHERE project_id = ?1 AND kind = 'symbol' AND source = 'treesitter'
                 AND path = ?2 AND name = ?3 AND json_extract(meta,'$.parent') IS ?4
                 ORDER BY id LIMIT 1",
            )?;
            q.query_row(rusqlite::params![p.id, path, owner, owner_parent], |r| r.get::<_, i64>(0)).optional()?.unwrap_or(0)
        } else {
            0
        };
        if lang == "python" {
            python_current.get_or_init(|| crate::account::python_proof_current(&tx, p));
        }
        if crate::lang::for_path(&path).is_some_and(|lang| lang.family == "js") {
            js_targets.insert(*id, (name.as_str(), path.clone()));
        }
        let target = tx.query_row(
            "INSERT INTO node(project_id, kind, key, name, path, line, lang, meta, source, updated_at)
             VALUES (?1, 'symbol', ?2, ?3, ?4, ?5, ?6, json_set(?7,'$.pid',?8), 'treesitter', 0)
             RETURNING id",
            rusqlite::params![p.id, format!("check-removed:{id}"), name, path, line, lang, meta, parent],
            |r| r.get::<_, i64>(0),
        )?;
        if lang == "python" {
            // A deleted module still needs to be visible to the binding resolver.
            tx.execute(
                "INSERT OR IGNORE INTO ts_file(project_id, path, lang, hash, size, mtime) VALUES (?1, ?2, 'python', '', 0, 0)",
                rusqlite::params![p.id, path],
            )?;
        }
        targets.insert(target, (name.as_str(), path));
        names.insert(name.clone());
    }
    {
        // Only consider calls without a certain live target. Keep the current index intact.
        tx.execute_batch("CREATE TEMP TABLE check_removed_calls(rowid INTEGER PRIMARY KEY)")?;
        let mut select = tx.prepare_cached(
            "INSERT INTO check_removed_calls SELECT rowid FROM ts_ref
             WHERE project_id = ?1 AND name = ?2 AND kind = 'call' AND (dst = 0 OR amb > 0)",
        )?;
        for name in &names {
            select.execute(rusqlite::params![p.id, name])?;
        }
        if !js_targets.is_empty() {
            tx.execute(
                "INSERT OR IGNORE INTO check_removed_calls
                 SELECT rowid FROM ts_ref WHERE project_id = ?1 AND kind = 'call' AND (dst = 0 OR amb > 0) AND via GLOB 'js:import:*'",
                [p.id],
            )?;
        }
        crate::tsindex::resolve_scoped(&tx, p.id, Some((&Default::default(), &names)))?;
        let mut calls = tx.prepare(
            "SELECT r.path, r.line, r.src, s.name, json_extract(s.meta,'$.parent'), r.amb, r.dst, r.via, r.rtype,
                    (SELECT count(*) FROM ts_ref other WHERE other.project_id = r.project_id
                     AND other.path = r.path AND other.line = r.line AND other.name = r.name AND other.kind = 'call')
             FROM check_removed_calls old JOIN ts_ref r ON r.rowid = old.rowid
             LEFT JOIN node s ON s.id = r.src",
        )?;
        let mut rows = calls.query([])?;
        let mut proofs = crate::tscode::CallProofFreshness::new(&tx, &p.root);
        let mut js_live = crate::tsjs::Modules::live(&tx, &p.root, p.id);
        let mut js_base = crate::tsjs::Modules::live(baseline, base_tree, base_id);
        while let Some(row) = rows.next()? {
            let path: String = row.get(0)?;
            let via: Option<String> = row.get(7)?;
            let (target, target_path, amb) = if let Some((specifier, export)) = crate::tsindex::js_import_marker(via.as_deref()) {
                let Some((id, proven)) = js_live.removed_export(&mut js_base, &path, specifier, export) else { continue };
                let Some((target, target_path)) = js_targets.get(&id) else { continue };
                (*target, target_path, i64::from(!proven))
            } else {
                let dst = row.get(6)?;
                let Some((target, target_path)) = targets.get(&dst) else { continue };
                if !crate::tsindex::import_can_name_removed(&path, via.as_deref(), target_path) {
                    continue;
                }
                let rtype: Option<String> = row.get(8)?;
                (*target, target_path, proofs.ambiguity(&path, p.id, dst, via.as_deref(), rtype.as_deref(), row.get(5)?))
            };
            if proofs.file_stale(p.id, &path) {
                continue;
            }
            let line = row.get(1)?;
            let key = (path.clone(), line);
            if sites.certain.get(&key).is_some_and(|(site, _)| site.targets.iter().any(|name| name == target)) {
                continue;
            }
            let src: i64 = row.get(2)?;
            let name: Option<String> = row.get(3)?;
            let parent: Option<String> = row.get(4)?;
            let caller = name.map(|name| match parent {
                Some(parent) if !parent.is_empty() => format!("{parent}.{name}"),
                _ => name,
            });
            let multiple = row.get::<_, i64>(9)? > 1;
            let amb = if multiple || path.ends_with(".py") && python_current.get() == Some(&false) { amb.max(1) } else { amb };
            let handle = caller.as_ref().map(|_| format!("c:{src:x}"));
            let site = || Site { path, line, caller, handle, targets: Vec::new(), amb, reason: None, from: BTreeSet::new() };
            if amb <= 0 {
                let (entry, touched) = sites.certain.entry(key).or_insert_with(|| (site(), false));
                *touched = false;
                entry.add_target(target, target_path);
            } else {
                sites.guesses.entry(key).or_insert_with(site).add_target(target, target_path);
            }
        }
    }
    tx.finish()?;
    Ok(())
}

/// What the names of the removed Python functions lead to now, for modules that still exist.
fn moved_python(root: &Path, base: &Path, removed: &[(String, String, i64)]) -> HashMap<(String, String), Moved> {
    let mut out = HashMap::new();
    for (path, name, line) in removed.iter().filter(|(path, name, _)| path.ends_with(".py") && !name.contains('.')) {
        let package = path.replace(".py", "/__init__.py");
        let module = [path, &package].into_iter().find(|file| root.join(file).is_file());
        let old = std::fs::read_to_string(base.join(path)).ok().and_then(|text| moved::shape(path, &text, name, *line));
        if let (Some(module), Some(old)) = (module, old)
            && let Some(state) = (moved::Python { root, old: &old, active: Default::default() }).follow(module, name)
        {
            out.insert((name.clone(), path.clone()), state);
        }
    }
    out
}

/// Judge the calls of imports that led to a removed or no longer exported JavaScript function.
fn judge_exports(
    c: &Connection,
    p: &Project,
    (baseline, base_id, base_tree): (&Connection, i64, &Path),
    files: &BTreeMap<String, FileDiff>,
    historical: &Sites,
    sites: &mut Sites,
) -> Result<()> {
    let mut was = HashMap::new();
    for (id, name) in &historical.targets {
        let (path, line) =
            baseline.query_row("SELECT path, line FROM node WHERE id = ?1", [id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
        if crate::lang::for_path(&path).is_some_and(|lang| lang.family == "js") {
            let text = std::fs::read_to_string(base_tree.join(&path))?;
            was.insert(*id, (moved::shape(&path, &text, name, line), (name.clone(), path)));
        }
    }
    if was.is_empty() {
        return Ok(());
    }
    let mut proofs = crate::tscode::CallProofFreshness::new(c, &p.root);
    let mut live = crate::tsjs::Modules::live(c, &p.root, p.id);
    let mut base = crate::tsjs::Modules::live(baseline, base_tree, base_id);
    let mut calls = c.prepare(
        "SELECT r.path, r.line, r.src, s.name, json_extract(s.meta,'$.parent'), s.line, s.end_line, r.via FROM ts_ref r
         LEFT JOIN node s ON s.id = r.src WHERE r.project_id = ?1 AND r.kind = 'call' AND r.via GLOB 'js:import:*'",
    )?;
    let mut rows = calls.query([p.id])?;
    while let Some(row) = rows.next()? {
        let (path, via): (String, Option<String>) = (row.get(0)?, row.get(7)?);
        let Some((specifier, export)) = crate::tsindex::js_import_marker(via.as_deref()) else { continue };
        let Some((id, proven, now)) = live.rebound(&mut base, &path, specifier, export) else { continue };
        let Some((old, from)) = was.get(&id) else { continue };
        if proofs.file_stale(p.id, &path) {
            continue;
        }
        let read = |path: &str| std::fs::read_to_string(p.root.join(path)).unwrap_or_default();
        let line: i64 = row.get(1)?;
        let (start, end) = (row.get::<_, Option<i64>>(5)?.unwrap_or(line), row.get::<_, Option<i64>>(6)?.unwrap_or(line));
        let mut hit = false;
        let moved = match now {
            Rebound::Missing => Moved::Broken,
            Rebound::Outside => Moved::Unclear("it comes from a module outside the project".into()),
            Rebound::Open => Moved::Unclear("its module may give the name through export *".into()),
            Rebound::Doubt { path, export } => moved::javascript_value(&path, &read(&path), &export),
            Rebound::Function(id) => {
                let (name, file, at) = c.query_row("SELECT name, path, line FROM node WHERE id = ?1", [id], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?))
                })?;
                if (&name, &file) == (&from.0, &from.1) {
                    continue;
                }
                hit = files.get(&path).is_some_and(|file| file.touches_new(start, end));
                match (old, moved::shape(&file, &read(&file), &name, at)) {
                    (Some(old), Some(new)) => old.fits(&new),
                    _ => Moved::Unclear("fox cannot read its signature".into()),
                }
            }
        };
        let key = (path.clone(), line);
        if moved != Moved::Fits {
            let src: i64 = row.get(2)?;
            let parent = row.get::<_, Option<String>>(4)?.filter(|parent| !parent.is_empty());
            let caller = row.get::<_, Option<String>>(3)?.map(|name| parent.map_or(name.clone(), |parent| format!("{parent}.{name}")));
            let handle = caller.as_ref().map(|_| format!("c:{src:x}"));
            let site = || Site { path, line, caller, handle, targets: Vec::new(), amb: 0, reason: None, from: BTreeSet::new() };
            let (site, touched) = sites.certain.entry(key.clone()).or_insert_with(|| (site(), true));
            *touched &= hit;
            site.add_target(&from.0, &from.1);
        }
        let moved = if moved == Moved::Broken && !proven { Moved::Unclear("its modules import each other".into()) } else { moved };
        sites.judge(&key, from, &moved);
    }
    Ok(())
}

/// Run the gate for the checkout at `cwd` (re-indexing first when `fresh`).
pub fn run(c: &mut Connection, p: &Project, cwd: &Path, fresh: bool) -> Result<Report> {
    same_checkout(p, cwd)?;
    since(c, p, None, if fresh { Index::Refresh } else { Index::Stored })
}

/// Run the gate on the difference between `base` (None: HEAD) and the working tree.
pub(crate) fn since(c: &mut Connection, p: &Project, base: Option<&Base>, index_state: Index) -> Result<Report> {
    let head = git(&p.root, &["rev-parse", "HEAD"])?;
    let at_head = base.is_none_or(|base| base.commit == head.trim());
    let head = base.map_or(head.trim(), |base| base.commit.as_str());
    // One old index for each kind of base, so a check of the branch keeps the one of HEAD.
    let cache = if at_head { format!("{}.db", p.id) } else { format!("{}-base.db", p.id) };
    let fresh = index_state != Index::Stored;
    let (files, unreadable) = diff(&p.root, head)?;
    let defs = changed_definitions(&p.root, head, &files)?;
    let mut evidence = Evidence {
        fresh,
        files: files.keys().cloned().collect(),
        skipped: defs.skipped.len() + unreadable,
        unsigned: defs.unsigned,
        overloaded: defs.overloaded,
        removed: defs.removed.len(),
        ..Evidence::default()
    };
    if defs.current.is_empty() && defs.removed.is_empty() {
        return Ok(Report { evidence, base: base.cloned(), ..Report::default() });
    }
    if index_state == Index::Refresh {
        index(c, p)?;
    }
    // A call bound to a newly added replacement has already moved off the removed target.
    let removed_names: std::collections::HashSet<_> =
        defs.removed.iter().map(|(_, name, _)| name.rsplit('.').next().unwrap_or(name)).collect();
    let changed = defs
        .current
        .iter()
        .filter(|def| !defs.added.contains(*def) || !removed_names.contains(def.1.rsplit('.').next().unwrap_or(&def.1)))
        .cloned()
        .collect::<Vec<_>>();
    let mut sites = collect_sites(c, p, &files, &changed, &defs, None, head)?;
    evidence.targets = std::mem::take(&mut sites.targets);
    evidence.accepted = std::mem::take(&mut sites.accepted);
    evidence.dropped = sites.dropped;
    evidence.unmatched = sites.unmatched;
    if sites.certain.keys().any(|(path, _)| path.ends_with(".py")) && !crate::account::python_proof_current(c, p) {
        sites.downgrade_python();
    }
    if !defs.removed.is_empty() {
        let dir = tempfile::tempdir()?;
        let base_tree = checkout_tree(&p.root, head, dir.path())?;
        let (baseline, head_project_id, old_sites) =
            historical_sites(p, &crate::project::settings_name(c, p), head, &cache, &base_tree, &files, &defs.removed)?;
        let mut live_calls = c.prepare(
            "SELECT r.name, r.dst, f.hash, d.path, d.line, d.name, json_extract(d.meta,'$.parent'), t.hash, r.amb FROM ts_ref r
             JOIN ts_file f ON f.project_id = r.project_id AND f.path = r.path
             LEFT JOIN node d ON d.id = r.dst
             LEFT JOIN ts_file t ON t.project_id = d.project_id AND t.path = d.path
             WHERE r.project_id = ?1 AND r.path = ?2 AND r.line = ?3 AND r.kind = 'call'",
        )?;
        // A cached edge into a deleted file can stand in for a fresh unresolved edge
        // only when this diff could not have introduced a different binding.
        let mut removed = HashMap::new();
        if !fresh
            && files
                .keys()
                .filter(|path| crate::lang::for_path(path).is_some())
                .all(|path| std::fs::symlink_metadata(p.root.join(path)).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound))
        {
            let mut head_hash = baseline.prepare("SELECT hash FROM ts_file WHERE project_id = ?1 AND path = ?2")?;
            let mut alternate =
                c.prepare("SELECT EXISTS(SELECT 1 FROM node WHERE project_id = ?1 AND kind = 'symbol' AND name = ?2 AND path <> ?3)")?;
            for (path, name, line) in &defs.removed {
                let short = name.rsplit('.').next().unwrap_or(name);
                if !alternate.query_row(rusqlite::params![p.id, short, path], |r| r.get::<_, bool>(0))?
                    && let Ok(hash) = head_hash.query_row(rusqlite::params![head_project_id, path], |r| r.get::<_, String>(0))
                {
                    removed.insert((path.as_str(), name.as_str(), *line), hash);
                }
            }
        }
        evidence.unread = old_sites.unread;
        let python = moved_python(&p.root, &base_tree, &defs.removed);
        let mut hashes = HashMap::new();
        let mut unchanged_context = HashMap::new();
        let historical = old_sites
            .certain
            .iter()
            .map(|(key, (site, hit))| (key, site, *hit, true))
            .chain(old_sites.guesses.iter().map(|(key, site)| (key, site, false, false)));
        for (key, site, hit, certain) in historical {
            if files.contains_key(&site.path)
                && !*unchanged_context.entry(site.path.clone()).or_insert_with(|| caller_context_matches(&p.root, head, &site.path))
            {
                evidence.unread += usize::from(certain && !hit);
                continue;
            }
            let hash = hashes
                .entry(site.path.clone())
                .or_insert_with(|| std::fs::read(p.root.join(&site.path)).ok().map(|bytes| crate::tsindex::content_hash(&bytes)));
            let calls = live_calls.query_map(rusqlite::params![p.id, site.path, site.line], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, Option<i64>>(4)?,
                    r.get::<_, Option<String>>(5)?,
                    r.get::<_, Option<String>>(6)?,
                    r.get::<_, Option<String>>(7)?,
                    r.get::<_, i64>(8)?,
                ))
            })?;
            let mut calls_by_name = HashMap::new();
            for call in calls {
                let (name, dst, indexed, target_path, target_line, target_name, target_parent, target_hash, amb) = call?;
                if hash.as_ref() == Some(&indexed) {
                    let cached_removal = match (target_path, target_line, target_name, target_hash) {
                        (Some(path), Some(line), Some(name), Some(hash)) => {
                            let name =
                                target_parent.filter(|parent| !parent.is_empty()).map_or(name.clone(), |parent| format!("{parent}.{name}"));
                            removed.get(&(path.as_str(), name.as_str(), line)) == Some(&hash)
                        }
                        _ => false,
                    };
                    let judged = certain && site.from.iter().any(|from| from.0 == name && python.contains_key(from));
                    let still_possible = dst == 0 || cached_removal || !certain && amb > 0 || judged;
                    calls_by_name.entry(name).and_modify(|single| *single = false).or_insert(still_possible);
                }
            }
            let remaining = site.targets.iter().filter(|name| calls_by_name.get(name.as_str()) == Some(&true)).collect::<Vec<_>>();
            if remaining.is_empty() {
                continue;
            }
            let new_site = || site.without_targets();
            let entry = if certain {
                let (entry, touched) = sites.certain.entry(key.clone()).or_insert_with(|| (new_site(), false));
                *touched = false;
                entry
            } else {
                sites.guesses.entry(key.clone()).or_insert_with(new_site)
            };
            for name in remaining {
                entry.take_targets(site, name);
            }
        }
        drop(live_calls);
        collect_removed_calls(c, p, &baseline, head_project_id, &base_tree, &old_sites, &mut sites)?;
        for (from, moved) in &python {
            let calls = |key: &&(String, i64)| key.0.ends_with(".py");
            let keys: Vec<_> = sites.certain.keys().chain(sites.guesses.keys()).filter(calls).cloned().collect();
            keys.iter().for_each(|key| sites.judge(key, from, moved));
        }
        judge_exports(c, p, (&baseline, head_project_id, &base_tree), &files, &old_sites, &mut sites)?;
        sites.guesses.retain(|key, site| {
            if let Some((certain, _)) = sites.certain.get(key) {
                site.targets.retain(|name| !certain.targets.contains(name));
            }
            !site.targets.is_empty()
        });
    }
    Ok(Report {
        changed: defs
            .current
            .iter()
            .chain(&defs.removed)
            .map(|(path, name, line)| Changed { name: name.clone(), path: path.clone(), line: *line })
            .collect(),
        certain: sites.certain.len(),
        missed: sites.certain.into_values().filter_map(|(site, hit)| (!hit).then_some(site)).collect(),
        guesses: sites.guesses.into_values().collect(),
        unaffected: sites.unaffected.len(),
        process_tests: process_tests(c, p)?,
        strict: false,
        base: base.cloned(),
        coverage: Default::default(),
        stale: false,
        usual: None,
        evidence,
    })
}

/// The test files with a call that starts a process.
pub(crate) fn process_tests(c: &Connection, p: &Project) -> Result<Vec<String>> {
    let mut q = c.prepare_cached(
        "SELECT DISTINCT path, name, COALESCE(via,''), recv FROM ts_ref WHERE project_id = ?1 AND kind IN ('call','ref') AND name IN (
           'new','cargo_bin','cargo_bin_cmd','run','Popen','call','check_call','check_output','system','popen','create_subprocess_exec',
           'create_subprocess_shell','Command','CommandContext','spawn','spawnSync','exec','execSync','execFile','execFileSync','fork','execa',
           'ProcessBuilder','Start','proc_open','shell_exec','capture2','capture2e','capture3','popen3') ORDER BY path",
    )?;
    let rows =
        q.query_map([p.id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, bool>(3)?)))?;
    let mut out = Vec::new();
    for row in rows {
        let (path, name, via, recv) = row?;
        let starts = match crate::lang::for_path(&path).map_or("", |l| l.family) {
            "rust" => name.starts_with("cargo_bin") || name == "new" && via.rsplit("::").next() == Some("Command"),
            "python" => match name.as_str() {
                "Popen" | "check_call" | "check_output" | "create_subprocess_exec" | "create_subprocess_shell" => true,
                "run" | "call" => via == "subprocess",
                "system" | "popen" => via == "os",
                _ => false,
            },
            "go" => via == "exec" && name.starts_with("Command"),
            "js" => match name.as_str() {
                "exec" | "fork" => !recv || via == "child_process",
                "spawn" | "spawnSync" | "execSync" | "execFile" | "execFileSync" | "execa" => true,
                _ => false,
            },
            "jvm" => name == "ProcessBuilder" || name == "exec" && via == "getRuntime",
            "dotnet" => name == "Start" && via == "Process",
            "php" => !recv && matches!(name.as_str(), "exec" | "system" | "proc_open" | "shell_exec" | "popen"),
            "ruby" => name.starts_with("capture") || name == "popen3" || !recv && matches!(name.as_str(), "system" | "spawn" | "exec"),
            _ => false,
        };
        if starts && out.last() != Some(&path) && (crate::test_selection::is_test_file(&path) || crate::search::is_test_path(&path)) {
            out.push(path);
        }
    }
    Ok(out)
}

fn row(s: &Site) -> String {
    let caller = match (&s.caller, &s.handle) {
        (Some(name), Some(handle)) => format!("{name} {handle}"),
        (Some(name), None) => name.clone(),
        (None, _) => "(top)".into(),
    };
    format!(
        "  {}:{} {caller} calls {}{}",
        s.path,
        s.line,
        s.targets.join(", "),
        s.reason.as_ref().map_or_else(|| crate::tscode::guess_note(s.amb), |why| format!(" guess: {why}"))
    )
}

fn rows(out: &mut String, v: &[Site], cap: usize) {
    for s in v.iter().take(cap) {
        out.push_str(&row(s));
        out.push('\n');
    }
    if v.len() > cap {
        out.push_str(&format!("  +{} more\n", v.len() - cap));
    }
}

/// The gate's answer: a head line, then one row per missed site, then the guessed ones.
pub fn render(r: &Report) -> String {
    let mut out = if r.changed.is_empty() {
        "fox check: ok; the diff changes no function signature\n".to_string()
    } else if r.missed.is_empty() && r.blocks() {
        let mut why = Vec::new();
        if !r.guesses.is_empty() {
            let state = if r.evidence.removed > 0 { "may need updates" } else { "are not in the diff" };
            why.push(format!("{} guessed callers of the changed definitions {state}", r.guesses.len()));
        }
        if r.unchecked() > 0 {
            why.push(format!("{} calls to the changed definitions could not be checked", r.unchecked()));
        }
        format!("fox check: strict; {}\n", why.join("; "))
    } else if r.certain == 0 && r.unaffected > 0 {
        "fox check: ok; no certain caller uses the old name of a renamed parameter\n".to_string()
    } else if r.certain == 0 {
        "fox check: ok; the changed definitions have no certain callers\n".to_string()
    } else if r.missed.is_empty() {
        format!("fox check: ok; all {} certain callers of the changed definitions are in the diff\n", r.certain)
    } else if r.evidence.removed > 0 {
        format!("fox check: {} of {} certain callers of the changed definitions need updates\n", r.missed.len(), r.certain)
    } else {
        format!("fox check: {} of {} certain callers of the changed definitions are not in the diff\n", r.missed.len(), r.certain)
    };
    if let Some(base) = &r.base {
        let name = base.name.as_ref().map_or(String::new(), |name| format!(" ({name})"));
        out.push_str(&format!("base: {}{name}\n", &base.commit[..12]));
        if let Some(note) = &base.note {
            out.push_str(&format!("note: {note}\n"));
        }
    }
    if !r.changed.is_empty() {
        let changed = r.changed.iter().map(|d| format!("{} {}:{}", d.name, d.path, d.line)).collect::<Vec<_>>();
        out.push_str(&format!("changed: {}\n", changed.join(", ")));
    }
    if r.unaffected > 0 {
        let (calls, verb) = if r.unaffected == 1 { ("call", "does") } else { ("calls", "do") };
        out.push_str(&format!("not affected: {} {calls} {verb} not use the old name of a renamed parameter\n", r.unaffected));
    }
    if let Some(first) = r.process_tests.first() {
        let more = r.process_tests.len() - 1;
        let files = if more == 0 { first.clone() } else { format!("{first} and {more} more") };
        out.push_str(&format!("not visible to the index: tests that start the program as a process ({files}) can depend on the change\n"));
    }
    rows(&mut out, &r.missed, MISSED_ROWS);
    if !r.guesses.is_empty() {
        let heading = if r.evidence.removed > 0 { "guessed callers that may need updates" } else { "guessed callers not in the diff" };
        if r.strict {
            out.push_str(&format!("{heading} (blocking with --strict):\n"));
            rows(&mut out, &r.guesses, MISSED_ROWS);
        } else {
            out.push_str(&format!("{heading} (not blocking; confirm the ones that matter):\n"));
            rows(&mut out, &r.guesses, GUESS_ROWS);
        }
    }
    if let Some((path, pair)) = &r.usual {
        out.push_str(&format!("not in the diff: {} changed with {path} in {} of {} commits\n", pair.path, pair.together, pair.of));
    }
    if r.strict && r.evidence.dropped > 0 {
        out.push_str(&format!(
            "unchecked (blocking with --strict): {} calls in files that changed since they were indexed; run fox check without --no-fresh\n",
            r.evidence.dropped
        ));
    }
    if r.strict && r.evidence.unread > 0 {
        out.push_str(&format!(
            "unchecked (blocking with --strict): {} calls at {} to a renamed or deleted definition, in files whose imports or definitions changed or on a line with several such calls\n",
            r.evidence.unread,
            if r.base.is_some() { "the base" } else { "HEAD" }
        ));
    }
    out
}

/// Fill `r.coverage` and `r.stale`. Coverage is complete only when no known limit applies and,
/// for each changed definition, the `fox code --rel callers` accounting proves every line naming
/// it is accounted for and the check read each of its call sites.
pub fn prove(c: &Connection, p: &Project, r: &mut Report) -> Result<()> {
    let e = &r.evidence;
    let mut notes = Vec::new();
    let mut complete = true;
    let behind = if e.fresh || r.changed.is_empty() { 0 } else { files_behind_index(c, p, &e.files)? };
    let mut stale = e.dropped > 0 || behind > 0;
    let mut count = |n: usize, one: &str, many: &str| {
        if n > 0 {
            let mut note = if n == 1 { format!("1 {one}") } else { format!("{n} {many}") };
            if r.base.is_some() {
                note = note.replace("a HEAD index", "an index of the base").replace("HEAD", "the base");
            }
            limit(&mut notes, &mut complete, note);
        }
    };
    count(
        e.skipped,
        "changed source file was not compared (secret-like name, too large to index, unreadable, or a path that is not UTF-8).",
        "changed source files were not compared (secret-like name, too large to index, unreadable, or a path that is not UTF-8).",
    );
    count(
        e.unsigned,
        "definition in changed files has no parsed signature and was not compared.",
        "definitions in changed files have no parsed signature and were not compared.",
    );
    count(
        e.overloaded,
        "changed file defines more than one callable with the same name; a changed or removed overload can go unlisted.",
        "changed files define more than one callable with the same name; a changed or removed overload can go unlisted.",
    );
    if !r.changed.is_empty() {
        count(
            e.removed,
            "renamed or deleted definition was checked using the base and working tree indexes; some calls may not resolve.",
            "renamed or deleted definitions were checked using the base and working tree indexes; some calls may not resolve.",
        );
        count(
            e.unmatched,
            "changed definition has no indexed symbol, so its callers are not listed.",
            "changed definitions have no indexed symbol, so their callers are not listed.",
        );
        count(
            r.guesses.len(),
            "guessed caller is neither a proven caller nor a proven non-caller.",
            "guessed callers are neither proven callers nor proven non-callers.",
        );
        count(
            e.dropped,
            "indexed call was left out because its file changed since it was indexed.",
            "indexed calls were left out because their files changed since they were indexed.",
        );
        count(
            e.unread,
            "call at HEAD to a renamed or deleted definition could not be matched to the working tree.",
            "calls at HEAD to renamed or deleted definitions could not be matched to the working tree.",
        );
        count(
            behind,
            "changed file differs from the index (--no-fresh skipped the refresh).",
            "changed files differ from the index (--no-fresh skipped the refresh).",
        );
    }
    if r.changed.is_empty() {
        r.coverage = Coverage { complete, notes };
        return Ok(());
    }
    if r.changed.iter().any(|d| d.path.ends_with(".swift")) {
        limit(&mut notes, &mut complete, "fox check reads tree-sitter edges only; Swift index-store edges are not used.".into());
    }
    let _parses = crate::account::keep_parses();
    for (id, name) in &e.targets {
        let mut graph = crate::code_json::Graph::default();
        let opts = crate::code::CodeOpts { rel: "callers", depth: 1, budget: usize::MAX, cursor: 0, fallback: false };
        if crate::tscode::run_with_graph(c, p, &format!("c:{id:x}"), &opts, Some(&mut graph))?.is_none() {
            limit(&mut notes, &mut complete, format!("No caller accounting for `{name}`."));
            continue;
        }
        stale |= graph.stale;
        complete &= graph.coverage.complete;
        notes.extend(graph.coverage.notes);
        let unread = graph
            .edges
            .iter()
            .filter(|edge| {
                let (path, line) = edge.site();
                path.is_none_or(|path| !e.accepted.contains(&(*id, path.to_string(), line)))
            })
            .count();
        if unread > 0 {
            let sites = if unread == 1 { "1 call site".to_string() } else { format!("{unread} call sites") };
            limit(
                &mut notes,
                &mut complete,
                format!("{sites} of `{name}` {} not read by the check.", if unread == 1 { "was" } else { "were" }),
            );
        }
    }
    r.stale = stale;
    r.coverage = Coverage { complete: complete && !stale, notes };
    Ok(())
}

fn limit(notes: &mut Vec<String>, complete: &mut bool, note: String) {
    *complete = false;
    notes.push(note);
}

/// Changed source files whose working-tree content is not what the index holds.
pub(crate) fn files_behind_index(c: &Connection, p: &Project, files: &[String]) -> Result<usize> {
    let overrides = crate::inventory::overrides_of(c, p);
    let mut indexed = c.prepare("SELECT hash FROM ts_file WHERE project_id = ?1 AND path = ?2")?;
    let mut behind = 0;
    for path in files.iter().filter(|path| crate::lang::for_path(path).is_some()) {
        let hash: Option<String> = indexed.query_row(rusqlite::params![p.id, path], |r| r.get(0)).ok();
        let bytes = std::fs::read(p.root.join(path)).ok();
        behind += usize::from(match (hash, bytes) {
            (Some(hash), Some(bytes)) => hash != crate::tsindex::content_hash(&bytes),
            (Some(_), None) => true,
            (None, Some(bytes)) => {
                let size = bytes.len() as u64;
                crate::tsindex::is_indexable(path, size) && crate::tiers::classify_file(path, size, &overrides) == crate::tiers::Tier::Code
            }
            (None, None) => false,
        });
    }
    Ok(behind)
}

/// The `--json` answer: one line, version 1.
pub fn render_json(r: &Report) -> serde_json::Result<String> {
    use serde::Serialize;

    #[derive(Serialize)]
    struct Row<'a> {
        path: &'a str,
        line: i64,
        caller: Option<&'a str>,
        handle: Option<&'a str>,
        targets: &'a [String],
        certainty: &'static str,
        #[serde(skip_serializing_if = "Option::is_none")]
        candidates: Option<Option<i64>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        reason: Option<&'a str>,
    }
    #[derive(Serialize)]
    struct Def<'a> {
        name: &'a str,
        path: &'a str,
        line: i64,
    }
    #[derive(Serialize)]
    struct Answer<'a> {
        version: u8,
        /// Only with `--base`.
        #[serde(skip_serializing_if = "Option::is_none")]
        base: Option<&'a str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        base_ref: Option<Option<&'a str>>,
        changed: Vec<Def<'a>>,
        certain_callers: usize,
        untouched: Vec<Row<'a>>,
        guessed: Vec<Row<'a>>,
        /// Only when a parameter was renamed and calls do not use its old name.
        #[serde(skip_serializing_if = "Option::is_none")]
        unaffected: Option<usize>,
        /// Only when a test file starts a process.
        #[serde(skip_serializing_if = "<[String]>::is_empty")]
        process_tests: &'a [String],
        coverage: &'a Coverage,
        stale: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        usual: Option<Usual<'a>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        strict: Option<Strict>,
    }
    /// A file that usually changes with `with`, and is not in the diff.
    #[derive(Serialize)]
    struct Usual<'a> {
        path: &'a str,
        with: &'a str,
        together: usize,
        of: usize,
    }
    /// Only with `--strict`.
    #[derive(Serialize)]
    struct Strict {
        blocked_by: Vec<&'static str>,
        unchecked: usize,
    }
    fn row(s: &Site, guessed: bool) -> Row<'_> {
        Row {
            path: &s.path,
            line: s.line,
            caller: s.caller.as_deref(),
            handle: s.handle.as_deref(),
            targets: &s.targets,
            certainty: if guessed { "guessed" } else { "certain" },
            candidates: guessed.then_some((s.amb > 1).then_some(s.amb)),
            reason: s.reason.as_deref(),
        }
    }
    serde_json::to_string(&Answer {
        version: 1,
        base: r.base.as_ref().map(|base| base.commit.as_str()),
        base_ref: r.base.as_ref().map(|base| base.name.as_deref()),
        changed: r.changed.iter().map(|d| Def { name: &d.name, path: &d.path, line: d.line }).collect(),
        certain_callers: r.certain,
        untouched: r.missed.iter().map(|s| row(s, false)).collect(),
        guessed: r.guesses.iter().map(|s| row(s, true)).collect(),
        unaffected: (r.unaffected > 0).then_some(r.unaffected),
        process_tests: &r.process_tests,
        coverage: &r.coverage,
        stale: r.stale,
        usual: r.usual.as_ref().map(|(with, pair)| Usual { path: &pair.path, with, together: pair.together, of: pair.of }),
        strict: r.strict.then(|| Strict { blocked_by: r.blocked_by(), unchecked: r.unchecked() }),
    })
}

/// `fox check [--base REV|branch] [--project P] [--no-fresh] [--json] [--strict]` (`--fresh`, the default, is accepted too).
pub fn cli(a: &crate::cli::Args, cwd: &Path) -> Result<Report> {
    let mut c = crate::db::open_rw()?;
    let p = match a.opt.get("project") {
        Some(name) => crate::project::by_name(&c, name)?.ok_or_else(|| anyhow::anyhow!("no project named {name}; see fox status"))?,
        None => crate::mcp::checkout_project(&c, cwd)?.ok_or_else(|| anyhow::anyhow!("project not indexed; run `fox index` first"))?,
    };
    let at = if a.opt.contains_key("project") { p.root.clone() } else { cwd.to_path_buf() };
    same_checkout(&p, &at)?;
    let base = a.opt.get("base").map(|rev| crate::checkouts::base(&p.root, Some(rev))).transpose()?;
    let index = if a.flags.contains("no-fresh") { Index::Stored } else { Index::Refresh };
    let from = base.as_ref().map_or("HEAD", |base| base.commit.as_str());
    let usual = || -> Result<_> {
        let (changed, _) = crate::test_selection::changed_paths(&p.root, from)?;
        let changed: BTreeSet<String> = changed.into_keys().collect();
        Ok(if changed.is_empty() { None } else { crate::cochange::read(&p.root, p.id, from).strongest(&p.root, &changed) })
    };
    // Both wait for Git most of the time.
    let mut r = std::thread::scope(|s| -> Result<Report> {
        let usual = s.spawn(usual);
        let mut r = since(&mut c, &p, base.as_ref(), index)?;
        r.usual = usual.join().expect("the history thread")?;
        Ok(r)
    })?;
    r.strict = a.flags.contains("strict");
    if a.flags.contains("json") {
        prove(&c, &p, &mut r)?;
    }
    Ok(r)
}
