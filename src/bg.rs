//! Detached background indexing, shared by the CLI hooks and the MCP server.
use crate::{db, project};
use std::path::{Path, PathBuf};

pub fn lock_path(pid: i64) -> PathBuf {
    db::home().join("locks").join(format!("index-{pid}.lock"))
}

/// Hold through the file and symbol passes, including the first ready stamp.
pub fn lock_index_run(pid: i64) -> std::io::Result<std::fs::File> {
    let dir = db::home().join("locks");
    std::fs::create_dir_all(&dir)?;
    let lock = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(dir.join(format!("run-{pid}.lock")))?;
    lock.lock()?;
    Ok(lock)
}

/// [`lock_index_run`], or None while another process holds it.
pub(crate) fn try_lock_index_run(pid: i64) -> Option<std::fs::File> {
    let dir = db::home().join("locks");
    std::fs::create_dir_all(&dir).ok()?;
    let lock = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(dir.join(format!("run-{pid}.lock"))).ok()?;
    lock.try_lock().ok()?;
    Some(lock)
}

/// Most threads of a command that runs beside other work.
pub(crate) const GENTLE_THREADS: usize = 4;

/// Give way to other work: a low CPU priority and few indexing threads. Call it before any other
/// thread starts; later threads and child processes inherit the priority.
pub fn be_gentle() {
    const NICE: i32 = 10;
    unsafe {
        if libc::getpriority(libc::PRIO_PROCESS as _, 0) < NICE {
            libc::setpriority(libc::PRIO_PROCESS as _, 0, NICE);
        }
    }
    let wanted = std::env::var("RAYON_NUM_THREADS").ok().and_then(|n| n.parse().ok()).filter(|&n| n > 0);
    let threads = wanted.unwrap_or_else(|| std::thread::available_parallelism().map_or(1, |n| n.get()));
    let _ = rayon::ThreadPoolBuilder::new().num_threads(threads.min(GENTLE_THREADS)).build_global();
}

/// Threads of the first index of a linked worktree: an agent waits for it, beside others.
pub(crate) const FIRST_INDEX_THREADS: usize = 8;

/// The `fox` program beside this one. None in a test binary, which cannot index.
pub(crate) fn fox_exe() -> Option<PathBuf> {
    let mut exe = std::env::current_exe().ok()?;
    if exe.parent().is_some_and(|dir| dir.ends_with("deps")) {
        return None;
    }
    // foxd and fox-bench live next to fox; indexing is fox's job.
    if exe.file_name().is_some_and(|n| n == "foxd" || n == "fox-bench") {
        exe.set_file_name("fox");
    }
    Some(exe)
}

/// Whether the index run that `marker` names still runs, or ended without removing it (a success
/// removes it) less than a minute ago: one that always fails must not start at every command.
fn index_started(marker: &Path) -> bool {
    let age = std::fs::metadata(marker).and_then(|m| m.modified()).ok().and_then(|m| m.elapsed().ok());
    let Some(age) = age.map(|a| a.as_secs()) else { return false };
    let text = std::fs::read_to_string(marker).unwrap_or_default();
    let mut ids = text.split_whitespace().map(|n| n.parse::<i64>().ok());
    let runs = ids.next().flatten().is_some_and(|pid| crate::agents::alive(pid, ids.next().flatten()));
    age < if runs { 1800 } else { 60 }
}

/// `FOXDB_NO_GLOBAL=1`: index runs leave out the global memory notes, as `--no-global` does. Child
/// processes inherit it, so it also holds for the runs they start.
pub const NO_GLOBAL: &str = "FOXDB_NO_GLOBAL";

pub fn no_global() -> bool {
    std::env::var(NO_GLOBAL).is_ok_and(|v| !matches!(v.as_str(), "" | "0"))
}

/// Spawn a detached `fox index` for the project unless one is already running. `no_global` is the
/// caller's setting: foxd answers for clients whose environment is not its own.
pub fn spawn_background_index(p: &project::Project, no_global: bool) {
    let lp = lock_path(p.id);
    let _ = std::fs::create_dir_all(lp.parent().unwrap());
    if index_started(&lp) {
        return;
    }
    let Some(exe) = fox_exe() else { return };
    use std::os::unix::process::CommandExt;
    let child = std::process::Command::new(exe)
        .args(["index", "--quiet"])
        .arg(&p.root)
        .env(NO_GLOBAL, if no_global { "1" } else { "0" })
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .process_group(0)
        .spawn();
    if let Ok(child) = child {
        let pid = i64::from(child.id());
        let start = crate::procinfo::start(pid).map(|s| s.to_string()).unwrap_or_default();
        let _ = std::fs::write(&lp, format!("{pid} {start}"));
    }
}
