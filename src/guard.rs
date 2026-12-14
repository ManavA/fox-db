//! The only place foxdb opens a project file for its contents.
//! Re-checks the deny list, so a classification bug upstream still cannot read a secret.

use crate::tiers;
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Component, Path};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::SystemTime;

static TRACE: AtomicBool = AtomicBool::new(false);
static OPENED: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Test hook: record every relative path opened through the guard.
pub fn trace_opens(on: bool) {
    TRACE.store(on, Ordering::SeqCst);
    OPENED.lock().unwrap().clear();
}
pub fn opened() -> Vec<String> {
    OPENED.lock().unwrap().clone()
}

/// Read up to `cap` bytes of a text file. For `head_tail`, read the first and last `cap/2` bytes.
/// Returns None for denied paths, unreadable or non-UTF-8-ish content.
pub fn read_text(abs: &Path, rel: &str, cap: usize, head_tail: bool) -> Option<String> {
    check_path(rel)?;
    let mut f = File::open(abs).ok()?;
    let len = f.metadata().ok()?.len() as usize;
    let mut buf = Vec::with_capacity(len.min(cap));
    if head_tail && len > cap {
        let half = cap / 2;
        let mut head = vec![0; half];
        f.read_exact(&mut head).ok()?;
        f.seek(SeekFrom::End(-(half as i64))).ok()?;
        let mut tail = Vec::with_capacity(half);
        f.read_to_end(&mut tail).ok()?;
        buf.extend_from_slice(&head);
        buf.extend_from_slice(b"\n...\n");
        buf.extend_from_slice(&tail);
    } else {
        f.take(cap as u64).read_to_end(&mut buf).ok()?;
    }
    if buf.iter().take(8192).any(|&b| b == 0) {
        return None; // binary
    }
    Some(String::from_utf8_lossy(&buf).into_owned())
}

fn check_path(rel: &str) -> Option<()> {
    if tiers::is_denied_path(rel) {
        return None;
    }
    if TRACE.load(Ordering::SeqCst) {
        OPENED.lock().unwrap().push(rel.to_string());
    }
    Some(())
}

pub(crate) fn indexed_source(root: &Path, rel: &str, expected: &str) -> Option<String> {
    check_path(rel)?;
    let file = open_source(root, Path::new(rel))?;
    let meta = file.metadata().ok()?;
    const MAX: u64 = 512 * 1024;
    if !meta.is_file() || meta.len() > MAX {
        return None;
    }
    let mut source = String::new();
    file.take(MAX + 1).read_to_string(&mut source).ok()?;
    (source.len() <= MAX as usize && crate::tsindex::content_hash(source.as_bytes()) == expected).then_some(source)
}

pub(crate) fn file_sha256(root: &Path, rel: &str) -> Option<(SystemTime, [u8; 32])> {
    check_path(rel)?;
    let mut file = open_source(root, Path::new(rel))?;
    let before = file.metadata().ok()?;
    if !before.is_file() {
        return None;
    }
    let modified = before.modified().ok()?;
    let mut hash = Sha256::new();
    let len = std::io::copy(&mut file, &mut hash).ok()?;
    let after = root.join(rel).symlink_metadata().ok()?;
    if !after.is_file() || before.len() != len || after.len() != len || after.modified().ok()? != modified {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if (before.dev(), before.ino(), before.ctime(), before.ctime_nsec())
            != (after.dev(), after.ino(), after.ctime(), after.ctime_nsec())
        {
            return None;
        }
    }
    Some((modified, hash.finalize().into()))
}

#[cfg(unix)]
fn open_source(root: &Path, rel: &Path) -> Option<File> {
    use std::ffi::CString;
    use std::fs::OpenOptions;
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::{ffi::OsStrExt, fs::OpenOptionsExt};

    let mut parent = OpenOptions::new().read(true).custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW).open(root).ok()?;
    let mut parts = rel.components().peekable();
    while let Some(Component::Normal(part)) = parts.next() {
        let name = CString::new(part.as_bytes()).ok()?;
        let last = parts.peek().is_none();
        let target = if last { libc::O_NONBLOCK } else { libc::O_DIRECTORY };
        let flags = libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | target;
        // The parent descriptor stays open and name is a single NUL-terminated path component.
        let fd = unsafe { libc::openat(parent.as_raw_fd(), name.as_ptr(), flags) };
        if fd < 0 {
            return None;
        }
        // openat returned a new descriptor, owned here.
        let file = unsafe { File::from_raw_fd(fd) };
        if last {
            return Some(file);
        }
        parent = file;
    }
    None
}

#[cfg(not(unix))]
fn open_source(root: &Path, rel: &Path) -> Option<File> {
    let mut path = root.to_path_buf();
    for component in rel.components() {
        let Component::Normal(part) = component else { return None };
        path.push(part);
        if path.symlink_metadata().ok()?.is_symlink() {
            return None;
        }
    }
    path.metadata().ok()?.is_file().then(|| File::open(path).ok()).flatten()
}
