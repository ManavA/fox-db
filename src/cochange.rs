//! Which files change together, and which ones are often repaired, read from Git history.
//!
//! Only commits before the change count, so a branch never proves its own habit.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::sync::LazyLock;
use std::time::Duration;

/// Commits read, newest first, and how far back from the base.
const COMMITS: &str = "3000";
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

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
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

/// `HEAD` or the base of a change, and the commits before it.
pub(crate) fn read(root: &Path, base: &str) -> History {
    static FIX: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"(?i)\b(?:fix|fixes|fixed|bug|bugfix|hotfix|regression|revert|crash|crashes)\b").expect("pattern")
    });
    let limit = format!("--max-count={COMMITS}");
    let args = ["log", "--no-merges", "--no-renames", "--name-only", "-z", "--format=%x01%ct %s", &limit, base, "--"];
    let mut history = History::default();
    let Ok(out) = crate::why::git(root, &args, TIME) else { return history };
    history.cut = out.timed_out;
    let mut newest = None;
    for commit in out.text.split('\u{1}').skip(1) {
        let mut fields = commit.split('\0');
        let (time, title) = fields.next().and_then(|f| f.split_once(' ')).unwrap_or_default();
        let time: i64 = time.parse().unwrap_or(0);
        if *newest.get_or_insert(time) - time > SECONDS {
            break;
        }
        let fix = FIX.is_match(title);
        let files: Vec<String> = fields.map(|f| f.trim_start_matches('\n')).filter(|f| !f.is_empty()).map(String::from).collect();
        if files.is_empty() || files.len() > FILES_MAX {
            continue;
        }
        for file in &files {
            history.by_path.entry(file.clone()).or_default().push(history.commits.len());
        }
        history.commits.push((fix, files));
    }
    history
}

impl History {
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
