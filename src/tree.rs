//! What the last index run saw of a project's tree: every folder it entered and every file it took,
//! with their times. A query compares the tree with it by looking at each of them once. The change
//! time (ctime) counts too: no program can set it back, unlike the modification time.
//!
//! The record lies in `$FOXDB_HOME/tree/<project id>`. It holds only together with the index run
//! that wrote it; without it a query walks the whole tree.

use crate::inventory::{Entry, ctime_ns, mtime_ms};
use rayon::prelude::*;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

const MAGIC: &str = "foxdb-tree 2";
/// Kernel file times trail the clock by up to one tick, so a time this close to the look at it
/// proves nothing. It is written down as [`UNKNOWN`].
const TICK_NS: i64 = 20_000_000;
pub(crate) const UNKNOWN: i64 = 0;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Stamp {
    pub(crate) size: i64,
    pub(crate) mtime: i64,
    pub(crate) ctime: i64,
}

#[derive(Default)]
pub(crate) struct Tree {
    /// Names the index run: `walked:<project id>` in the store.
    pub(crate) walked: i64,
    /// Files outside the tree that decide what a walk takes.
    pub(crate) rules: Vec<(PathBuf, i64)>,
    pub(crate) dirs: Vec<(String, i64)>,
    pub(crate) files: HashMap<String, Stamp>,
    /// Folders and code files left out because the index cannot hold their names.
    pub(crate) unnamed: Vec<String>,
}

pub(crate) fn path(pid: i64) -> PathBuf {
    crate::db::home().join("tree").join(pid.to_string())
}

/// The change time of `path`, or -1 when nothing is there.
pub(crate) fn changed_at(path: &Path) -> i64 {
    std::fs::metadata(path).map_or(-1, |md| ctime_ns(&md))
}

fn settled(time: i64, looked: i64) -> i64 {
    if time >= looked - TICK_NS { UNKNOWN } else { time }
}

pub(crate) fn now_ns() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos() as i64)
}

impl Tree {
    /// The tree as a walk that began at `looked` (ns) found it.
    pub(crate) fn new<'a>(
        root: &Path,
        walked: i64,
        looked: i64,
        rules: Vec<PathBuf>,
        dirs: Vec<String>,
        unnamed: Vec<String>,
        files: impl Iterator<Item = &'a Entry>,
    ) -> Tree {
        let stamp = |e: &Entry| Stamp { size: e.size as i64, mtime: e.mtime, ctime: settled(e.ctime, looked) };
        let mut tree = Tree {
            walked,
            rules: rules.into_iter().map(|path| (path, UNKNOWN)).collect(),
            dirs: dirs.into_iter().map(|dir| (dir, UNKNOWN)).collect(),
            files: files.map(|e| (e.rel.clone(), stamp(e))).collect(),
            unnamed,
        };
        tree.stamp_folders(root, looked);
        tree
    }

    fn stamp_folders(&mut self, root: &Path, looked: i64) {
        for (path, time) in &mut self.rules {
            *time = settled(changed_at(path), looked);
        }
        let at = |dir: &str| if dir.is_empty() { root.to_path_buf() } else { root.join(dir) };
        crate::account::pool().install(|| self.dirs.par_iter_mut().for_each(|(dir, time)| *time = settled(changed_at(&at(dir)), looked)));
    }

    /// Take the times of now for the folders, and for the files that `touched` names or whose
    /// time was not known. A look that began at `looked` found nothing changed.
    pub(crate) fn stamp_again(&mut self, root: &Path, looked: i64, touched: &HashSet<String>) {
        self.stamp_folders(root, looked);
        for (rel, stamp) in &mut self.files {
            if stamp.ctime == UNKNOWN || touched.contains(rel) {
                stamp.ctime = settled(changed_at(&root.join(rel)), looked);
            }
        }
    }

    pub(crate) fn read(pid: i64, walked: i64) -> Option<Tree> {
        let text = read_regular(&path(pid), u64::MAX)?;
        let (text, sum) = text.strip_suffix('\n')?.rsplit_once('\n')?;
        let mut lines = text.lines();
        let head = lines.next()?.strip_prefix(MAGIC)?.trim_start();
        if head.parse() != Ok(walked) || sum != crate::tsindex::content_hash(text.as_bytes()) {
            return None;
        }
        let mut tree = Tree { walked, files: HashMap::with_capacity(text.len() / 48), ..Tree::default() };
        for line in lines {
            let mut field = line.split('\t');
            match field.next()? {
                "r" => tree.rules.push((PathBuf::from(field.next()?), field.next()?.parse().ok()?)),
                "d" => tree.dirs.push((field.next()?.to_string(), field.next()?.parse().ok()?)),
                "f" => {
                    let name = field.next()?;
                    let mut number = || field.next()?.parse().ok();
                    let stamp = Stamp { size: number()?, mtime: number()?, ctime: number()? };
                    tree.files.insert(name.to_string(), stamp);
                }
                "u" => tree.unnamed.push(field.next()?.to_string()),
                _ => return None,
            }
        }
        Some(tree)
    }

    /// Best effort. A path that a line cannot hold leaves the project without a record.
    pub(crate) fn write(&self, pid: i64) {
        use std::fmt::Write;
        let to = path(pid);
        let odd = |s: &str| s.contains(['\n', '\r', '\t']);
        let rules: Vec<_> = self.rules.iter().map(|(path, time)| (path.to_string_lossy(), time)).collect();
        if rules.iter().any(|r| odd(&r.0)) || self.dirs.iter().any(|d| odd(&d.0)) || self.files.keys().any(|f| odd(f)) {
            let _ = std::fs::remove_file(to);
            return;
        }
        let mut text = format!("{MAGIC} {}\n", self.walked);
        for (path, time) in rules {
            let _ = writeln!(text, "r\t{path}\t{time}");
        }
        for (dir, time) in &self.dirs {
            let _ = writeln!(text, "d\t{dir}\t{time}");
        }
        for (file, Stamp { size, mtime, ctime }) in &self.files {
            let _ = writeln!(text, "f\t{file}\t{size}\t{mtime}\t{ctime}");
        }
        for name in &self.unnamed {
            let _ = writeln!(text, "u\t{}", name.replace(['\n', '\r', '\t'], " "));
        }
        text.pop();
        let sum = crate::tsindex::content_hash(text.as_bytes());
        let _ = write!(text, "\n{sum}\n");
        replace(&to, &text);
    }
}

/// The text of a file, when it is a regular one of at most `max` bytes. A pipe or a device has no end.
pub(crate) fn read_regular(path: &Path, max: u64) -> Option<String> {
    use std::io::Read;
    let mut open = std::fs::OpenOptions::new();
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut open, libc::O_NONBLOCK);
    let file = open.read(true).open(path).ok()?;
    let md = file.metadata().ok().filter(|md| md.is_file() && md.len() <= max)?;
    let mut text = Vec::with_capacity(md.len() as usize + 1);
    file.take(max).read_to_end(&mut text).ok()?;
    Some(String::from_utf8(text).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned()))
}

/// Put `text` in the place of whatever is at `path`. Best effort.
pub(crate) fn replace(path: &Path, text: &str) {
    let part = path.with_extension(format!("{}.part", std::process::id()));
    let _ = std::fs::create_dir_all(path.parent().expect("a folder in the store"));
    if std::fs::write(&part, text).and_then(|()| std::fs::rename(&part, path)).is_err() {
        let _ = std::fs::remove_file(part);
    }
}

/// How a file differs from what is known of it.
pub(crate) enum Seen {
    Same,
    /// Size and time are as before, yet something was done to it since.
    Touched,
    Other,
    Gone,
}

pub(crate) fn look(path: &Path, known: &Stamp) -> Seen {
    match std::fs::symlink_metadata(path) {
        Ok(md) if !md.is_file() => Seen::Gone,
        Ok(md) if md.len() as i64 != known.size || mtime_ms(&md) != known.mtime => Seen::Other,
        Ok(md) if ctime_ns(&md) != known.ctime => Seen::Touched,
        Ok(_) => Seen::Same,
        Err(_) => Seen::Gone,
    }
}
