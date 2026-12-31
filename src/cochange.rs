//! Which files change together, and which ones are often repaired, read from Git history.
//!
//! Only commits before the change count, so a branch never proves its own habit.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

/// Commits read, newest first, and how far back from the base.
const COMMITS: usize = 3000;
const SECONDS: i64 = 2 * 365 * 24 * 3600;
/// A commit with more files is a sweep: a format run, a rename, an import.
const FILES_MAX: usize = 25;
/// Only the newest commits of a file show its present habits.
const RECENT: usize = 20;
/// A pair needs this many commits of the file, and this share of them.
const COMMITS_MIN: usize = 10;
const SHARE_MIN: f64 = 0.9;
const COMPANION_MIN: usize = 3;
const PAIRS_MAX: usize = 3;
const FIXES_MIN: usize = 4;
const TIME: Duration = Duration::from_secs(4);

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Pair {
    pub path: String,
    pub together: usize,
    pub of: usize,
}

#[derive(Debug, Default)]
pub struct History {
    commits: Vec<(bool, Vec<String>)>,
    /// By path: the commits that changed it, newest first.
    by_path: HashMap<String, Vec<usize>>,
    /// Git ran out of time, so only the newest commits count.
    pub cut: bool,
}

/// The history up to one commit, as saved between runs.
#[derive(Serialize, Deserialize)]
struct Saved {
    base: String,
    /// When each commit was made, whether it is a repair, and its files. Newest first.
    commits: Vec<(i64, bool, Vec<String>)>,
}

/// Saved histories per project: a branch and its base each need one.
const SAVED: usize = 4;

fn log(root: &Path, args: &[&str]) -> (Vec<(i64, bool, Vec<String>)>, bool) {
    static FIX: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"(?i)\b(?:fix|fixes|fixed|bug|bugfix|hotfix|regression|revert|crash|crashes)\b").expect("pattern")
    });
    let mut all = vec!["log", "--no-merges", "--no-renames", "--name-only", "-z", "--format=%x01%ct %s"];
    all.extend(args);
    let Ok(out) = crate::why::git(root, &all, TIME) else { return (Vec::new(), true) };
    let mut commits = Vec::new();
    for commit in out.text.split('\u{1}').skip(1) {
        let mut fields = commit.split('\0');
        let (time, title) = fields.next().and_then(|f| f.split_once(' ')).unwrap_or_default();
        let files: Vec<String> = fields.map(|f| f.trim_start_matches('\n')).filter(|f| !f.is_empty()).map(String::from).collect();
        let files = if files.len() > FILES_MAX { Vec::new() } else { files };
        commits.push((time.parse().unwrap_or(0), FIX.is_match(title), files));
    }
    (commits, out.timed_out)
}

/// Bring the saved history up to `HEAD`, so that `fox check` finds it ready.
pub fn update(p: &crate::project::Project) {
    read(&p.root, p.id, "HEAD");
}

/// The commits up to `base`, from the saved table where it has them.
pub(crate) fn read(root: &Path, project: i64, base: &str) -> History {
    let dir = crate::db::home().join("history").join(project.to_string());
    let base = crate::check::git(root, &["rev-parse", "--verify", base]).map_or_else(|_| base.to_string(), |id| id.trim().to_string());
    let load = |path: &Path| serde_json::from_slice::<Saved>(&std::fs::read(path).ok()?).ok();
    let own = dir.join(format!("{base}.json"));
    if let Some(saved) = load(&own).filter(|saved| saved.base == base) {
        return History::new(saved.commits, false);
    }
    let mut older: Vec<PathBuf> = std::fs::read_dir(&dir).into_iter().flatten().flatten().map(|e| e.path()).collect();
    older.sort_by_key(|path| std::cmp::Reverse(path.metadata().and_then(|m| m.modified()).ok()));
    let limit = format!("--max-count={COMMITS}");
    let part = older.iter().filter(|p| p.extension().is_some_and(|e| e == "json")).find_map(|path| {
        let known = path.file_stem()?.to_str()?.to_string();
        crate::check::git(root, &["merge-base", "--is-ancestor", &known, &base]).ok()?;
        let saved = load(path)?;
        let (mut commits, cut) = log(root, &[&limit, &base, &format!("^{known}"), "--"]);
        commits.extend(saved.commits);
        (!cut).then_some((commits, false))
    });
    let (mut commits, cut) = part.unwrap_or_else(|| log(root, &[&limit, &base, "--"]));
    commits.truncate(COMMITS);
    if !cut {
        let saved = Saved { base, commits };
        // Only a shortcut for the next run: a store that cannot be written to does without it.
        let _ = save(&dir, &own, &saved);
        older.iter().skip(SAVED - 1).for_each(|path| drop(std::fs::remove_file(path)));
        commits = saved.commits;
    }
    History::new(commits, cut)
}

fn save(dir: &Path, path: &Path, saved: &Saved) -> anyhow::Result<()> {
    std::fs::create_dir_all(dir)?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    std::io::Write::write_all(&mut file, &serde_json::to_vec(saved)?)?;
    file.persist(path)?;
    Ok(())
}

impl History {
    fn new(commits: Vec<(i64, bool, Vec<String>)>, cut: bool) -> History {
        let mut history = History { cut, ..Default::default() };
        let newest = commits.first().map_or(0, |c| c.0);
        for (_, fix, files) in commits.into_iter().take_while(|c| newest - c.0 <= SECONDS).filter(|c| !c.2.is_empty()) {
            for file in &files {
                history.by_path.entry(file.clone()).or_default().push(history.commits.len());
            }
            history.commits.push((fix, files));
        }
        history
    }

    fn recent(&self, path: &str) -> &[usize] {
        let all = self.by_path.get(path).map_or(&[][..], Vec::as_slice);
        &all[..all.len().min(RECENT)]
    }

    /// The files that usually change with `path`, are still there and are not among `changed`.
    pub(crate) fn missing(&self, root: &Path, path: &str, changed: &BTreeSet<String>) -> Vec<Pair> {
        let commits = self.recent(path);
        if commits.len() < COMMITS_MIN {
            return Vec::new();
        }
        let mut together: BTreeMap<&str, usize> = BTreeMap::new();
        for file in commits.iter().flat_map(|&i| &self.commits[i].1).filter(|f| *f != path) {
            *together.entry(file).or_default() += 1;
        }
        let of = commits.len();
        let mut out: Vec<Pair> = together
            .into_iter()
            .filter(|(file, n)| *n as f64 >= SHARE_MIN * of as f64 && !changed.contains(*file))
            .filter(|(file, _)| root.join(file).is_file() && !crate::tiers::is_denied_path(file))
            .map(|(file, together)| Pair { path: file.to_string(), together, of })
            .collect();
        out.sort_by(|a, b| b.together.cmp(&a.together).then_with(|| a.path.cmp(&b.path)));
        out.truncate(PAIRS_MAX);
        out
    }

    /// Every file that changed with `path` in a quarter of its recent commits, as (that file, how
    /// often it did with `path`).
    pub(crate) fn companions(&self, path: &str) -> Vec<(String, Pair)> {
        let commits = self.recent(path);
        let mut together: BTreeMap<&str, usize> = BTreeMap::new();
        for file in commits.iter().flat_map(|&i| &self.commits[i].1).filter(|f| *f != path) {
            *together.entry(file).or_default() += 1;
        }
        let of = commits.len();
        let often = together.into_iter().filter(|(_, n)| *n >= COMPANION_MIN && 4 * n >= of);
        often.map(|(file, together)| (file.to_string(), Pair { path: path.to_string(), together, of })).collect()
    }

    /// Whether repairs make up much of the recent commits of `path`.
    pub(crate) fn often_fixed(&self, path: &str) -> bool {
        let commits = self.recent(path);
        let fixes = commits.iter().filter(|&&i| self.commits[i].0).count();
        fixes >= FIXES_MIN && 2 * fixes >= commits.len()
    }

    /// The strongest pair among all of `changed`: (the changed file, what is missing).
    pub(crate) fn strongest(&self, root: &Path, changed: &BTreeSet<String>) -> Option<(String, Pair)> {
        let pairs = changed.iter().flat_map(|path| self.missing(root, path, changed).into_iter().map(move |pair| (path.clone(), pair)));
        pairs.max_by(|(_, a), (_, b)| (a.together * b.of).cmp(&(b.together * a.of)).then(a.together.cmp(&b.together)))
    }
}
