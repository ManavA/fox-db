//! Worktree snapshots as commit ids, so a handoff points at an exact change.
//!
//! [`snapshot`] returns HEAD when the worktree is clean, and otherwise a commit of the whole
//! worktree (tracked changes and untracked, non-ignored files) whose parent is HEAD. It is built
//! with a private copy of the index (`GIT_INDEX_FILE`), `write-tree` and `commit-tree`: the user's
//! index, HEAD, refs and files are untouched; only objects are added to the object store. No ref
//! points at a snapshot, so `git gc` may prune it after its expiry (two weeks by default).
//! Dates and identity are fixed, so the same tree on the same HEAD is the same commit id.

use anyhow::{Context, Result};
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

/// `git -C root` with the repo-configured programs git would start on its own turned off:
/// fox runs git in repos it did not create, without the user asking. Callers that print a patch
/// add `--no-ext-diff --no-textconv`. Filter drivers, merge drivers and hooks the repo's own config defines are
/// turned off (git 2.31 or newer reads the override); ones from the user's global config, such as
/// Git LFS, still run.
pub(crate) fn command(root: &Path) -> Command {
    let mut c = bare(root);
    let overrides = repo_programs(root);
    if !overrides.is_empty() {
        c.env("GIT_CONFIG_COUNT", overrides.len().to_string());
        for (i, (k, v)) in overrides.iter().enumerate() {
            c.env(format!("GIT_CONFIG_KEY_{i}"), k);
            c.env(format!("GIT_CONFIG_VALUE_{i}"), v);
        }
    }
    c
}

/// One `git cat-file --batch` for every base version read.
pub(crate) struct Blobs {
    repo: PathBuf,
    child: Child,
    ask: Option<ChildStdin>,
    answer: BufReader<ChildStdout>,
}

impl Blobs {
    pub(crate) fn open(repo: &Path) -> Result<Blobs> {
        let mut child = command(repo)
            .args(["cat-file", "--batch"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("cannot run git")?;
        let ask = child.stdin.take();
        let answer = BufReader::new(child.stdout.take().expect("piped"));
        Ok(Blobs { repo: repo.to_path_buf(), child, ask, answer })
    }

    /// The blob, or None when it is missing or too large to parse.
    pub(crate) fn read(&mut self, id: &str) -> Result<Option<Vec<u8>>> {
        let ask = self.ask.as_mut().expect("open");
        writeln!(ask, "{id}")?;
        ask.flush()?;
        let mut head = String::new();
        self.answer.read_line(&mut head)?;
        let Some(size) = head.split_whitespace().nth(2).and_then(|n| n.parse::<u64>().ok()) else { return Ok(None) };
        let mut body = (&mut self.answer).take(size + 1);
        if size > crate::tsindex::MAX_FILE {
            std::io::copy(&mut body, &mut std::io::sink())?;
            return Ok(None);
        }
        let mut bytes = Vec::with_capacity(size as usize + 1);
        body.read_to_end(&mut bytes)?;
        bytes.truncate(size as usize);
        Ok(Some(bytes))
    }
}

impl Blobs {
    /// The text of `path` in commit `rev`. None when it is missing, too large to parse or not UTF-8.
    pub(crate) fn text(&mut self, rev: &str, path: &str) -> Result<Option<String>> {
        // The batch protocol takes one name a line.
        let bytes = if path.contains('\n') {
            let mut show = command(&self.repo);
            let out = show.args(["cat-file", "blob", &format!("{rev}:{path}")]).stderr(Stdio::null()).output()?;
            out.status.success().then_some(out.stdout).filter(|bytes| bytes.len() as u64 <= crate::tsindex::MAX_FILE)
        } else {
            self.read(&format!("{rev}:{path}"))?
        };
        Ok(bytes.and_then(|bytes| String::from_utf8(bytes).ok()))
    }
}

impl Drop for Blobs {
    fn drop(&mut self) {
        drop(self.ask.take());
        let _ = self.child.wait();
    }
}

fn bare(root: &Path) -> Command {
    let mut c = Command::new("git");
    c.args(["-c", "core.fsmonitor=false", "-c", "core.hooksPath=/dev/null", "-c", "log.showSignature=false"])
        .arg("-C")
        .arg(root)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        // A partial clone fetches a missing object through whatever transport its config names.
        // Git before 2.45 ignores the first variable; an empty protocol list stops it there.
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_ALLOW_PROTOCOL", "")
        .stdin(Stdio::null());
    // A Git hook that runs fox names its own repository in the environment.
    for key in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_COMMON_DIR", "GIT_PREFIX"] {
        c.env_remove(key);
    }
    c
}

/// Settings that turn off the filter drivers, merge drivers and hooks named in the repo's own config
/// (`.git/config`, its worktree config and what they include). Reading config runs nothing.
fn repo_programs(root: &Path) -> Vec<(OsString, &'static str)> {
    let Ok(o) = bare(root)
        .args(["config", "--show-scope", "-z", "--name-only", "--get-regexp", r"^(filter|hook)\.|^merge\..*\.driver$"])
        .stderr(Stdio::null())
        .output()
    else {
        return vec![];
    };
    let mut names: BTreeSet<&[u8]> = BTreeSet::new();
    let mut it = o.stdout.split(|&b| b == 0);
    while let (Some(scope), Some(key)) = (it.next(), it.next()) {
        if matches!(scope, b"local" | b"worktree")
            && let Some(dot) = key.iter().rposition(|&b| b == b'.')
        {
            names.insert(&key[..dot]);
        }
    }
    let mut out = vec![];
    for name in names {
        let keys: &[(&str, &str)] = if name.starts_with(b"hook.") {
            &[("enabled", "false")]
        } else if name.starts_with(b"merge.") {
            // The driver Git uses when a file names none.
            &[("driver", "git merge-file --marker-size=%L %A %O %B")]
        } else {
            &[("clean", ""), ("smudge", ""), ("process", ""), ("required", "false")]
        };
        out.extend(keys.iter().map(|(k, v)| (os_string([name, b".", k.as_bytes()].concat()), *v)));
    }
    out
}

/// A config name as git wrote it: it need not be UTF-8.
#[cfg(unix)]
fn os_string(bytes: Vec<u8>) -> OsString {
    std::os::unix::ffi::OsStringExt::from_vec(bytes)
}

#[cfg(not(unix))]
fn os_string(bytes: Vec<u8>) -> OsString {
    String::from_utf8_lossy(&bytes).into_owned().into()
}

fn git(repo: &Path, index: Option<&Path>, args: &[&str]) -> Option<String> {
    let mut c = command(repo);
    c.args(args).stderr(Stdio::null());
    if let Some(i) = index {
        c.env("GIT_INDEX_FILE", i);
    }
    for (k, v) in [
        ("GIT_AUTHOR_NAME", "foxdb"),
        ("GIT_AUTHOR_EMAIL", "foxdb@localhost"),
        ("GIT_COMMITTER_NAME", "foxdb"),
        ("GIT_COMMITTER_EMAIL", "foxdb@localhost"),
        ("GIT_AUTHOR_DATE", "1000000000 +0000"),
        ("GIT_COMMITTER_DATE", "1000000000 +0000"),
    ] {
        c.env(k, v);
    }
    let o = c.output().ok()?;
    o.status.success().then(|| String::from_utf8_lossy(&o.stdout).trim().to_string())
}

/// Seed a private index from the real one, so unchanged files are not hashed again.
fn copy_index(repo: &Path, to: &Path) -> Option<()> {
    let real = git(repo, None, &["rev-parse", "--path-format=absolute", "--git-path", "index"])?;
    if std::fs::copy(&real, to).is_err() {
        // No index yet (a fresh repo): start empty.
        let _ = std::fs::remove_file(to);
        return Some(());
    }
    // Git reads a file again when it is as new as the index. A newer copy would hide an edit made
    // in the second the index was written.
    let written = std::fs::metadata(&real).and_then(|m| m.modified()).ok()?;
    std::fs::File::options().write(true).open(to).and_then(|f| f.set_modified(written)).ok()
}

/// The untracked files at or below `root` that Git does not ignore and no tool wrote.
pub(crate) fn untracked(root: &Path) -> anyhow::Result<Vec<Vec<u8>>> {
    let out = crate::check::git_output(command(root).args(["ls-files", "-z", "--others", "--exclude-standard"]))?;
    let files = out.split(|b| *b == 0).filter(|path| !path.is_empty());
    Ok(files.filter(|path| !crate::tiers::is_tool_output(root, &String::from_utf8_lossy(path))).map(<[u8]>::to_vec).collect())
}

/// Add the worktree's changes and [`untracked`] files to the index `git` uses.
fn add_all(repo: &Path, git: impl Fn() -> Command) -> Option<()> {
    use std::io::Write;
    let top = command(repo).args(["rev-parse", "--show-toplevel"]).stderr(Stdio::null()).output().ok()?;
    let top = std::path::PathBuf::from(os_string(top.stdout.strip_suffix(b"\n")?.to_vec()));
    let mut files: Vec<u8> = vec![];
    for path in untracked(&top).ok()? {
        // A nested repository ends in a slash, which `update-index` refuses.
        files.extend(path.strip_suffix(b"/").unwrap_or(&path));
        files.push(0);
    }
    git().args(["add", "-u", ":/"]).output().ok()?.status.success().then_some(())?;
    if files.is_empty() {
        return Some(());
    }
    let mut c = git();
    let mut child =
        c.arg("-C").arg(&top).args(["update-index", "--add", "--remove", "-z", "--stdin"]).stdin(Stdio::piped()).spawn().ok()?;
    child.stdin.take()?.write_all(&files).ok()?;
    child.wait().ok()?.success().then_some(())
}

/// The worktree of `repo` as a commit id; None outside git.
pub fn snapshot(repo: &Path) -> Option<String> {
    git(repo, None, &["rev-parse", "--is-inside-work-tree"]).filter(|s| s == "true")?;
    let head = git(repo, None, &["rev-parse", "--verify", "-q", "HEAD"]).filter(|s| !s.is_empty());
    let dirty = git(repo, None, &["status", "--porcelain", "--untracked-files=all"])?;
    if dirty.is_empty()
        && let Some(h) = head
    {
        return Some(h);
    }
    let tmp = std::env::temp_dir().join(format!(
        "foxdb-index-{}-{}",
        std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0)
    ));
    copy_index(repo, &tmp)?;
    let r = (|| {
        add_all(repo, || {
            let mut c = command(repo);
            c.stderr(Stdio::null()).env("GIT_INDEX_FILE", &tmp);
            c
        })?;
        let tree = git(repo, Some(&tmp), &["write-tree"])?;
        let mut args = vec!["commit-tree", "--no-gpg-sign", tree.as_str(), "-m", "foxdb snapshot"];
        if let Some(h) = &head {
            args.extend(["-p", h.as_str()]);
        }
        git(repo, Some(&tmp), &args)
    })();
    let _ = std::fs::remove_file(&tmp);
    r.filter(|s| !s.is_empty())
}

/// The Git tree id of the worktree of `repo`, the same before and after its changes are committed.
/// Nothing is written into the repository: new objects go to a directory that is then removed.
pub fn tree_id(repo: &Path) -> Option<String> {
    let status = git(repo, None, &["status", "--porcelain", "--untracked-files=all"])?;
    if status.is_empty()
        && let Some(tree) = git(repo, None, &["rev-parse", "--verify", "-q", "HEAD^{tree}"]).filter(|s| !s.is_empty())
    {
        return Some(tree);
    }
    let dir = tempfile::tempdir().ok()?;
    let (index, objects) = (dir.path().join("index"), dir.path().join("objects"));
    std::fs::create_dir(&objects).ok()?;
    copy_index(repo, &index)?;
    let real = git(repo, None, &["rev-parse", "--path-format=absolute", "--git-path", "objects"])?;
    let alternates = format!("\"{}\"", real.replace('\\', "\\\\").replace('"', "\\\""));
    let private = || {
        let mut c = command(repo);
        c.stderr(Stdio::null());
        c.env("GIT_INDEX_FILE", &index).env("GIT_OBJECT_DIRECTORY", &objects).env("GIT_ALTERNATE_OBJECT_DIRECTORIES", &alternates);
        c
    };
    add_all(repo, private)?;
    let out = private().arg("write-tree").output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string()).filter(|s| !s.is_empty())
}

/// Paths that differ between two commits.
pub fn changed(repo: &Path, base: &str, head: &str) -> Option<Vec<String>> {
    if base == head {
        return Some(vec![]);
    }
    let out = git(repo, None, &["diff", "--name-only", "--no-renames", "--no-ext-diff", base, head])?;
    Some(out.lines().filter(|l| !l.is_empty()).map(String::from).collect())
}
