//! What the last index run saw of a project's tree: every folder it entered and every file it took,
//! with their times. A query compares the tree with it by looking at each of them once. The change
//! time (ctime) counts too: no program can set it back, unlike the modification time.
//!
//! The record lies in `$FOXDB_HOME/tree/<project id>`. It holds only together with the index run
//! that wrote it; without it a query walks the whole tree.

use crate::inventory::{Entry, ctime_ns, mtime_ms};
use rayon::prelude::*;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

const MAGIC: &str = "foxdb-tree 1";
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
        files: impl Iterator<Item = &'a Entry>,
    ) -> Tree {
        let times: Vec<i64> = crate::account::pool().install(|| {
            dirs.par_iter().map(|dir| settled(changed_at(&if dir.is_empty() { root.into() } else { root.join(dir) }), looked)).collect()
        });
        let stamp = |e: &Entry| Stamp { size: e.size as i64, mtime: e.mtime, ctime: settled(e.ctime, looked) };
        Tree {
            walked,
            rules: rules.into_iter().map(|path| (settled(changed_at(&path), looked), path)).map(|(time, path)| (path, time)).collect(),
            dirs: dirs.into_iter().zip(times).collect(),
            files: files.map(|e| (e.rel.clone(), stamp(e))).collect(),
        }
    }

    pub(crate) fn read(pid: i64, walked: i64) -> Option<Tree> {
        let text = std::fs::read_to_string(path(pid)).ok()?;
        let mut lines = text.lines();
        let head = lines.next()?.strip_prefix(MAGIC)?.trim_start();
        if head.parse() != Ok(walked) || !text.ends_with("\nend\n") {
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
                _ => {}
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
        text.push_str("end\n");
        let part = to.with_extension(format!("{}.part", std::process::id()));
        let _ = std::fs::create_dir_all(to.parent().expect("a folder in the store"));
        if std::fs::write(&part, text).and_then(|()| std::fs::rename(&part, &to)).is_err() {
            let _ = std::fs::remove_file(part);
        }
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
