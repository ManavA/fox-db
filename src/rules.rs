//! The ignore rules of a walk: `.gitignore` and `.ignore` of each folder, git's exclude file and the
//! person's global one. A query walks folders it does not own, so a rule file is read only when it
//! is a regular file inside the project and small. Any other counts as absent.

use ignore::Match;
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const RULES_MAX: u64 = 1 << 20;

/// The rules of one folder that has some, and of those above it.
struct Level {
    ignore: Gitignore,
    git: Gitignore,
    up: Option<Arc<Level>>,
}

pub(crate) struct Rules {
    root: PathBuf,
    levels: Mutex<HashMap<String, Option<Arc<Level>>>>,
    /// Git's exclude file, then the global one.
    outside: [Gitignore; 2],
}

/// Git's exclude file and the global one, for the checkout at `root`.
pub(crate) fn outside_files(root: &Path) -> Vec<PathBuf> {
    let git = root.join(".git").symlink_metadata().ok();
    let exclude = git.and_then(|_| crate::project::locate(root).common_dir).map(|dir| dir.join("info/exclude"));
    exclude.into_iter().chain(ignore::gitignore::gitconfig_excludes_path()).collect()
}

fn read_regular(path: &Path) -> Option<String> {
    let mut open = std::fs::OpenOptions::new();
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut open, libc::O_NONBLOCK);
    let file = open.read(true).open(path).ok()?;
    let md = file.metadata().ok()?;
    let mut text = Vec::new();
    (md.is_file() && md.len() <= RULES_MAX).then(|| file.take(RULES_MAX).read_to_end(&mut text).ok())??;
    Some(String::from_utf8_lossy(&text).into_owned())
}

fn parse(base: &Path, text: Option<String>) -> Gitignore {
    let Some(text) = text else { return Gitignore::empty() };
    let mut rules = GitignoreBuilder::new(base);
    for line in text.trim_start_matches('\u{feff}').lines() {
        let _ = rules.add_line(None, line);
    }
    rules.build().unwrap_or_else(|_| Gitignore::empty())
}

impl Rules {
    pub(crate) fn new(root: &Path) -> Rules {
        let mut outside = outside_files(root).into_iter().map(|path| parse(root, read_regular(&path)));
        let outside = [outside.next().unwrap_or_else(Gitignore::empty), outside.next().unwrap_or_else(Gitignore::empty)];
        Rules { root: root.to_path_buf(), levels: Mutex::default(), outside }
    }

    fn level(&self, dir: &str) -> Option<Arc<Level>> {
        if let Some(known) = self.levels.lock().unwrap().get(dir) {
            return known.clone();
        }
        let up = if dir.is_empty() { None } else { self.level(dir.rsplit_once('/').map_or("", |(up, _)| up)) };
        let at = self.root.join(dir);
        let read = |name: &str| {
            let small = std::fs::metadata(at.join(name)).is_ok_and(|md| md.is_file() && md.len() <= RULES_MAX);
            let rel = if dir.is_empty() { name.to_string() } else { format!("{dir}/{name}") };
            parse(&at, small.then(|| crate::guard::read_text(&self.root, &rel, RULES_MAX as usize, false)).flatten())
        };
        let (ignore, git) = (read(".ignore"), read(".gitignore"));
        let level = if ignore.is_empty() && git.is_empty() { up } else { Some(Arc::new(Level { ignore, git, up })) };
        self.levels.lock().unwrap().insert(dir.to_string(), level.clone());
        level
    }

    /// Whether the rules leave out `rel`: the nearest `.ignore` that names it decides, then the
    /// nearest `.gitignore`, then the files outside the tree.
    pub(crate) fn ignored(&self, rel: &str, is_dir: bool) -> bool {
        let level = self.level(rel.rsplit_once('/').map_or("", |(dir, _)| dir));
        let path = self.root.join(rel);
        let verdict = |rules: &Gitignore| match rules.matched(&path, is_dir) {
            Match::None => None,
            found => Some(found.is_ignore()),
        };
        let nearest = |pick: fn(&Level) -> &Gitignore| {
            std::iter::successors(level.as_deref(), |level| level.up.as_deref()).find_map(|level| verdict(pick(level)))
        };
        nearest(|level| &level.ignore)
            .or_else(|| nearest(|level| &level.git))
            .or_else(|| self.outside.iter().find_map(verdict))
            .unwrap_or(false)
    }
}
