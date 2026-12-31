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

/// The age of an index run's marker, and whether the process it names is alive.
fn marked(marker: &Path) -> Option<(u64, bool)> {
    let age = std::fs::metadata(marker).ok()?.modified().ok()?.elapsed().unwrap_or_default().as_secs();
    let text = std::fs::read_to_string(marker).unwrap_or_default();
    let mut ids = text.split_whitespace().map(|n| n.parse::<i64>().ok());
    Some((age, ids.next().flatten().is_some_and(|pid| crate::agents::alive(pid, ids.next().flatten()))))
}

/// Whether the last index run of project `pid` ended without success: it leaves its marker.
pub(crate) fn failed(pid: i64) -> bool {
    lock_path(pid).exists()
}

/// Wait for the index runs of project `pid` to end; false when one still runs after `wait`.
pub(crate) fn await_index(pid: i64, wait: std::time::Duration) -> bool {
    let started = std::time::Instant::now();
    let marker = lock_path(pid);
    let mut pause = std::time::Duration::from_millis(2);
    loop {
        if !marked(&marker).is_some_and(|(_, runs)| runs) && try_lock_index_run(pid).is_some() {
            return true;
        }
        if started.elapsed() >= wait {
            return false;
        }
        std::thread::sleep(pause);
        pause = (pause * 2).min(std::time::Duration::from_millis(10));
    }
}

/// Whether the index run that `marker` names still runs, or ended without removing it (a success
/// removes it) less than a minute ago: one that always fails must not start at every command.
fn index_started(marker: &Path) -> bool {
    let Some((age, runs)) = marked(marker) else { return false };
    age < if runs { 1800 } else { 60 }
}

/// `FOXDB_NO_GLOBAL=1`: index runs leave out the global memory notes, as `--no-global` does. Child
/// processes inherit it, so it also holds for the runs they start.
pub const NO_GLOBAL: &str = "FOXDB_NO_GLOBAL";

pub fn no_global() -> bool {
    std::env::var(NO_GLOBAL).is_ok_and(|v| !matches!(v.as_str(), "" | "0"))
}

/// Whether the process that `marker` names is alive.
pub(crate) fn runs(marker: &Path) -> bool {
    marked(marker).is_some_and(|(_, runs)| runs)
}

/// Start a detached program and name it in `marker`, unless `needless` says there is no need.
/// Of processes that ask at once, one decides at a time. True when this one started it.
pub(crate) fn start_once(
    marker: &Path,
    needless: impl FnOnce() -> bool,
    program: impl FnOnce() -> Option<std::process::Command>,
) -> std::io::Result<bool> {
    start_with_turn(marker, needless, program, true)
}

pub(crate) fn try_start_once(
    marker: &Path,
    needless: impl FnOnce() -> bool,
    program: impl FnOnce() -> Option<std::process::Command>,
) -> std::io::Result<bool> {
    start_with_turn(marker, needless, program, false)
}

fn start_with_turn(
    marker: &Path,
    needless: impl FnOnce() -> bool,
    program: impl FnOnce() -> Option<std::process::Command>,
    wait: bool,
) -> std::io::Result<bool> {
    use std::os::unix::process::CommandExt;
    use std::process::Stdio;
    if let Some(dir) = marker.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let turn = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(marker.with_extension("turn"))?;
    if wait {
        turn.lock()?;
    } else if turn.try_lock().is_err() {
        return Ok(false);
    }
    if needless() {
        return Ok(false);
    }
    let mut program = program().ok_or_else(|| std::io::Error::other("this program cannot start `fox`"))?;
    let mut child = program.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).process_group(0).spawn()?;
    let pid = i64::from(child.id());
    let start = crate::procinfo::start(pid).map(|s| s.to_string()).unwrap_or_default();
    let _ = std::fs::write(marker, format!("{pid} {start}"));
    // A server outlives the run: an ended child must not look alive.
    std::thread::spawn(move || child.wait());
    Ok(true)
}

/// Spawn a detached `fox index` for the project unless one is already running; true when it
/// started. `no_global` is the caller's setting: foxd answers for clients whose environment is
/// not its own.
pub fn spawn_background_index(p: &project::Project, no_global: bool) -> bool {
    let marker = lock_path(p.id);
    let program = || {
        let mut run = std::process::Command::new(fox_exe()?);
        run.args(["index", "--quiet"]).arg(&p.root).env(NO_GLOBAL, if no_global { "1" } else { "0" });
        Some(run)
    };
    start_once(&marker, || index_started(&marker), program).unwrap_or(false)
}
