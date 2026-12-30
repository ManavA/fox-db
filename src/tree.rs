//! What the last index run saw of a project's tree: every folder it entered and every file it took,
//! with their times. A query compares the tree with it by looking at each of them once. The change
//! time (ctime) counts too: no program can set it back, unlike the modification time.
//!
//! The record lies in `$FOXDB_HOME/tree/<project id>`. It holds only together with the index run
//! that wrote it; without it a query walks the whole tree.
//!
//! Nearly every query finds nothing changed, so the record is laid out for that: folder by folder,
//! each with its files after it, in the form the file system calls take. [`unchanged`] goes through
//! it without taking it apart.

use crate::inventory::{Entry, ctime_ns, mtime_ms};
use rayon::prelude::*;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::CStr;
use std::path::{Path, PathBuf};

const MAGIC: &[u8] = b"foxdb-tree 3\n";
/// Kernel file times trail the clock by up to one tick, so a time this close to the look at it
/// proves nothing. It is written down as [`UNKNOWN`].
const TICK_NS: i64 = 20_000_000;
pub(crate) const UNKNOWN: i64 = 0;
/// Stands for the time of a folder that holds files but was not entered by the walk.
const UNSEEN: i64 = -2;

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
        Tree::read_from(&path(pid), walked)
    }

    fn read_from(at: &Path, walked: i64) -> Option<Tree> {
        let bytes = regular_bytes(at, u64::MAX)?;
        let mut rest = checked(&bytes, walked)?;
        let mut tree = Tree { walked, files: HashMap::with_capacity(bytes.len() / 48), ..Tree::default() };
        for _ in 0..rest.number()? {
            tree.rules.push((PathBuf::from(rest.text()?), rest.number()?));
        }
        for _ in 0..rest.number()? {
            tree.unnamed.push(rest.text()?.to_string());
        }
        while !rest.0.is_empty() {
            let (dir, time, mut files) = rest.folder()?;
            let dir = dir.to_str().ok()?;
            if time != UNSEEN {
                tree.dirs.push((dir.to_string(), time));
            }
            while !files.0.is_empty() {
                let name = files.text()?;
                let name = if dir.is_empty() { name.to_string() } else { format!("{dir}/{name}") };
                tree.files.insert(name, files.stamp()?);
            }
        }
        Some(tree)
    }

    /// Best effort.
    pub(crate) fn write(&self, pid: i64) {
        self.write_to(&path(pid));
    }

    fn write_to(&self, at: &Path) {
        fn text(out: &mut Vec<u8>, text: &str) {
            out.extend(text.as_bytes());
            out.push(0);
        }
        let number = |out: &mut Vec<u8>, n: i64| out.extend(n.to_le_bytes());
        let mut out = MAGIC.to_vec();
        number(&mut out, self.walked);
        number(&mut out, self.rules.len() as i64);
        for (path, time) in &self.rules {
            text(&mut out, &path.to_string_lossy());
            number(&mut out, *time);
        }
        number(&mut out, self.unnamed.len() as i64);
        for name in &self.unnamed {
            text(&mut out, name);
        }
        let mut folders: BTreeMap<&str, (i64, Vec<_>)> = self.dirs.iter().map(|(dir, time)| (dir.as_str(), (*time, vec![]))).collect();
        for (path, stamp) in &self.files {
            let (dir, name) = path.rsplit_once('/').unwrap_or(("", path));
            folders.entry(dir).or_insert((UNSEEN, vec![])).1.push((name, stamp));
        }
        for (dir, (time, mut files)) in folders {
            files.sort_unstable_by_key(|(name, _)| *name);
            text(&mut out, dir);
            number(&mut out, time);
            let start = out.len();
            number(&mut out, 0);
            for (name, stamp) in files {
                text(&mut out, name);
                [stamp.size, stamp.mtime, stamp.ctime].into_iter().for_each(|n| number(&mut out, n));
            }
            let length = (out.len() - start - 8) as i64;
            out[start..start + 8].copy_from_slice(&length.to_le_bytes());
        }
        out.extend(sum(&out).to_le_bytes());
        replace(at, &out);
    }
}

fn sum(bytes: &[u8]) -> u64 {
    use std::hash::Hasher;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    hasher.write(bytes);
    hasher.finish()
}

/// The part of a record that is not read yet.
#[derive(Clone, Copy)]
struct Record<'a>(&'a [u8]);

impl<'a> Record<'a> {
    fn number(&mut self) -> Option<i64> {
        let (number, rest) = self.0.split_first_chunk()?;
        self.0 = rest;
        Some(i64::from_le_bytes(*number))
    }

    fn name(&mut self) -> Option<&'a CStr> {
        let name = CStr::from_bytes_until_nul(self.0).ok()?;
        self.0 = &self.0[name.count_bytes() + 1..];
        Some(name)
    }

    fn text(&mut self) -> Option<&'a str> {
        self.name()?.to_str().ok()
    }

    fn stamp(&mut self) -> Option<Stamp> {
        Some(Stamp { size: self.number()?, mtime: self.number()?, ctime: self.number()? })
    }

    /// A folder, its time and its files.
    fn folder(&mut self) -> Option<(&'a CStr, i64, Record<'a>)> {
        let (dir, time, length) = (self.name()?, self.number()?, self.number()?);
        let (files, rest) = self.0.split_at_checked(usize::try_from(length).ok()?)?;
        self.0 = rest;
        Some((dir, time, Record(files)))
    }
}

/// What follows the head of the record of the index run `walked`, when it is whole.
fn checked(bytes: &[u8], walked: i64) -> Option<Record<'_>> {
    let (body, stored) = bytes.split_last_chunk()?;
    (u64::from_le_bytes(*stored) == sum(body)).then_some(())?;
    headed(body, walked)
}

fn headed(body: &[u8], walked: i64) -> Option<Record<'_>> {
    let mut rest = Record(body.strip_prefix(MAGIC)?);
    (rest.number()? == walked).then_some(rest)
}

/// Whether the project at `root` is as the index run `walked` recorded it, down to every time.
/// `rules` are the files outside the tree that count now. False says only that it takes a closer
/// look to tell.
#[cfg(unix)]
pub(crate) fn unchanged(pid: i64, walked: i64, root: &Path, rules: &[PathBuf]) -> bool {
    unchanged_at(&path(pid), walked, root, rules)
}

#[cfg(unix)]
fn unchanged_at(at: &Path, walked: i64, root: &Path, rules: &[PathBuf]) -> bool {
    use std::os::fd::AsRawFd;
    let same = || {
        let bytes = regular_bytes(at, u64::MAX)?;
        let (body, stored) = bytes.split_last_chunk()?;
        let mut rest = headed(body, walked)?;
        if rest.number()? != rules.len() as i64 {
            return None;
        }
        for path in rules {
            if Path::new(rest.text()?) != path || changed_at(path) != rest.number()? {
                return None;
            }
        }
        for _ in 0..rest.number()? {
            rest.name()?;
        }
        let mut folders = Vec::new();
        while !rest.0.is_empty() {
            folders.push(rest.folder()?);
        }
        let root = std::fs::File::open(root).ok()?;
        let root = root.as_raw_fd();
        let (whole, same) = crate::account::pool().install(|| {
            rayon::join(
                || sum(body) == u64::from_le_bytes(*stored),
                || folders.par_iter().with_min_len(8).all(|&(dir, time, files)| same_folder(root, dir, time, files) == Some(true)),
            )
        });
        (whole && same).then_some(())
    };
    same().is_some()
}

#[cfg(not(unix))]
pub(crate) fn unchanged(_: i64, _: i64, _: &Path, _: &[PathBuf]) -> bool {
    false
}

#[cfg(unix)]
fn same_folder(root: std::os::fd::RawFd, dir: &CStr, time: i64, mut files: Record) -> Option<bool> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    // SAFETY: `name` ends with a NUL and `stat` is written before it is read.
    let stat = |at: i32, name: &CStr, flags: i32| unsafe {
        let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
        (libc::fstatat(at, name.as_ptr(), stat.as_mut_ptr(), flags) == 0).then(|| stat.assume_init())
    };
    let ns = |seconds: i64, ns: i64| seconds.saturating_mul(1_000_000_000).saturating_add(ns);
    let here = if dir.is_empty() { c"." } else { dir };
    if time != UNSEEN {
        let stat = stat(root, here, 0)?;
        if ns(stat.st_ctime, stat.st_ctime_nsec) != time {
            return None;
        }
    }
    if files.0.is_empty() {
        return Some(true);
    }
    #[cfg(target_os = "linux")]
    const OPEN: i32 = libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC;
    #[cfg(not(target_os = "linux"))]
    const OPEN: i32 = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC;
    // SAFETY: `here` ends with a NUL, and the descriptor is new and ours.
    let open = unsafe {
        let fd = libc::openat(root, here.as_ptr(), OPEN);
        (fd >= 0).then(|| OwnedFd::from_raw_fd(fd))
    }?;
    while !files.0.is_empty() {
        let (name, known) = (files.name()?, files.stamp()?);
        let stat = stat(open.as_raw_fd(), name, libc::AT_SYMLINK_NOFOLLOW)?;
        let mtime = if stat.st_mtime < 0 { 0 } else { stat.st_mtime * 1000 + stat.st_mtime_nsec / 1_000_000 };
        if stat.st_mode & libc::S_IFMT != libc::S_IFREG
            || (stat.st_size, mtime, ns(stat.st_ctime, stat.st_ctime_nsec)) != (known.size, known.mtime, known.ctime)
        {
            return None;
        }
    }
    Some(true)
}

/// The text of a file, when it is a regular one of at most `max` bytes. A pipe or a device has no end.
pub(crate) fn read_regular(path: &Path, max: u64) -> Option<String> {
    let text = regular_bytes(path, max)?;
    Some(String::from_utf8(text).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned()))
}

fn regular_bytes(path: &Path, max: u64) -> Option<Vec<u8>> {
    use std::io::Read;
    let mut open = std::fs::OpenOptions::new();
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut open, libc::O_NONBLOCK);
    let file = open.read(true).open(path).ok()?;
    let md = file.metadata().ok().filter(|md| md.is_file() && md.len() <= max)?;
    let mut text = Vec::with_capacity(md.len() as usize + 1);
    file.take(max).read_to_end(&mut text).ok()?;
    Some(text)
}

/// Put `text` in the place of whatever is at `path`. Best effort.
pub(crate) fn replace(path: &Path, text: impl AsRef<[u8]>) {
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

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn a_record_reads_back_and_sees_every_kind_of_change() {
        let tmp = tempfile::tempdir().unwrap();
        let (home, root, rule) = (tmp.path().join("home"), tmp.path().join("p"), tmp.path().join("rule"));
        fs::create_dir_all(root.join("a/b")).unwrap();
        for file in ["top.c", "a/one.c", "a/b/two.c"] {
            fs::write(root.join(file), "x").unwrap();
        }
        fs::write(&rule, "r").unwrap();
        let at = home.join("tree/7");
        let record = || {
            std::thread::sleep(std::time::Duration::from_millis(45));
            let stamp = |file: &str| {
                let md = fs::symlink_metadata(root.join(file)).unwrap();
                (file.to_string(), Stamp { size: md.len() as i64, mtime: mtime_ms(&md), ctime: ctime_ns(&md) })
            };
            let mut tree = Tree {
                walked: 5,
                rules: vec![(rule.clone(), UNKNOWN)],
                dirs: ["", "a", "a/b"].map(|dir| (dir.to_string(), UNKNOWN)).into(),
                files: ["top.c", "a/one.c", "a/b/two.c"].map(stamp).into(),
                unnamed: vec!["odd".into()],
            };
            tree.stamp_folders(&root, now_ns());
            tree.write_to(&at);
        };
        let same = || unchanged_at(&at, 5, &root, std::slice::from_ref(&rule));
        record();
        assert!(same());
        let tree = Tree::read_from(&at, 5).unwrap();
        assert_eq!((tree.files.len(), tree.dirs.len(), tree.unnamed.len()), (3, 3, 1));
        assert!(tree.files.contains_key("a/b/two.c") && tree.files.contains_key("top.c"));
        assert!(Tree::read_from(&at, 6).is_none() && !unchanged_at(&at, 6, &root, std::slice::from_ref(&rule)));
        assert!(!unchanged_at(&at, 5, &root, &[]), "another set of rules");
        let old = fs::metadata(root.join("a/b/two.c")).unwrap().modified().unwrap();
        type Change<'a> = (&'a str, &'a dyn Fn());
        let changes: &[Change] = &[
            ("a file of the same size and time", &|| {
                fs::write(root.join("a/b/two.c"), "y").unwrap();
                fs::File::options().write(true).open(root.join("a/b/two.c")).unwrap().set_modified(old).unwrap();
            }),
            ("a new file", &|| fs::write(root.join("a/new.c"), "").unwrap()),
            ("a file gone", &|| fs::remove_file(root.join("a/new.c")).unwrap()),
            ("a rule", &|| fs::write(&rule, "other").unwrap()),
            ("a link in place of a file", &|| {
                fs::remove_file(root.join("top.c")).unwrap();
                std::os::unix::fs::symlink("a/one.c", root.join("top.c")).unwrap();
            }),
            ("a folder gone", &|| fs::remove_dir_all(root.join("a/b")).unwrap()),
        ];
        for (what, change) in changes {
            assert!(same(), "before {what}");
            change();
            assert!(!same(), "{what}");
            if !root.join("a/b").exists() || root.join("top.c").is_symlink() {
                fs::create_dir_all(root.join("a/b")).unwrap();
                fs::write(root.join("a/b/two.c"), "x").unwrap();
                let _ = fs::remove_file(root.join("top.c"));
                fs::write(root.join("top.c"), "x").unwrap();
            }
            record();
        }
        let mut bytes = fs::read(&at).unwrap();
        let middle = bytes.len() / 2;
        bytes[middle] ^= 1;
        fs::write(&at, bytes).unwrap();
        assert!(!same() && Tree::read_from(&at, 5).is_none(), "a damaged record");
    }
}
