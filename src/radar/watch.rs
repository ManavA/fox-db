//! `fox radar --watch`: says when another checkout starts to conflict with this one.

use anyhow::{Context, Result, ensure};
use std::collections::BTreeSet;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use super::{Options, Report, Row, run, told};

const EVERY: u64 = 60;
const LEAST: u64 = 15;
/// How often the wait looks whether the parent process still runs.
const GLANCE: Duration = Duration::from_secs(5);

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn stop(signal: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
    // SAFETY: `signal` is async-signal-safe; a second Ctrl-C ends the process at once.
    unsafe { libc::signal(signal, libc::SIG_DFL) };
}

/// Standard output when it is a pipe or socket, whose reader can leave; else -1, which `poll` skips.
fn reader() -> libc::c_int {
    // SAFETY: `fstat` fills the zeroed struct or fails and leaves it.
    let mode = unsafe {
        let mut stat: libc::stat = std::mem::zeroed();
        libc::fstat(libc::STDOUT_FILENO, &mut stat);
        stat.st_mode & libc::S_IFMT
    };
    if mode == libc::S_IFIFO || mode == libc::S_IFSOCK { libc::STDOUT_FILENO } else { -1 }
}

/// Waits up to `wait`, or until a signal. False when the reader left.
fn listened(reader: libc::c_int, wait: Duration) -> bool {
    // macOS reports a reader that left only to a poll that asks for input.
    let mut out = libc::pollfd { fd: reader, events: libc::POLLIN, revents: 0 };
    // SAFETY: one valid pollfd.
    if unsafe { libc::poll(&mut out, 1, wait.as_millis() as libc::c_int) } <= 0 {
        return true;
    }
    if out.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
        return false;
    }
    // Input from the other end of a socket, which would end every poll at once.
    std::thread::sleep(wait);
    true
}

/// A conflict without its lines: an edit elsewhere in the file does not make it a new one.
type Key = [String; 7];

fn key(r: &Row) -> Key {
    let caller = r.right.caller.clone().unwrap_or_default();
    [
        r.kind.into(),
        r.definition.clone(),
        r.left.checkout.clone(),
        r.left.path.clone(),
        r.right.checkout.clone(),
        r.right.path.clone(),
        caller,
    ]
}

/// The certain conflicts of `report` that `seen`, the round before, did not have.
fn new_rows<'r>(report: &'r Report, seen: &mut BTreeSet<Key>) -> Vec<&'r Row> {
    let certain: Vec<&Row> = report.rows.iter().filter(|r| r.level == "conflict" && r.certainty == "certain").collect();
    let now: BTreeSet<Key> = certain.iter().map(|r| key(r)).collect();
    let mut told: BTreeSet<Key> = std::mem::replace(seen, now);
    certain.into_iter().filter(|r| told.insert(key(r))).collect()
}

/// `fox radar --watch`: one line for each certain conflict of this checkout that the round before
/// did not have, until a signal, or the reader or the parent process leaves.
pub fn watch(a: &crate::cli::Args, cwd: &Path) -> Result<()> {
    crate::bg::be_gentle();
    let every = a.opt.get("interval").map_or(Ok(EVERY), |s| s.parse()).context("bad --interval")?;
    let json = a.flags.contains("json");
    ensure!(every >= LEAST, "--interval takes {LEAST} seconds or more");
    for signal in [libc::SIGINT, libc::SIGTERM] {
        // SAFETY: the handler only stores a flag and resets itself.
        unsafe { libc::signal(signal, stop as *const () as libc::sighandler_t) };
    }
    let parent = std::os::unix::process::parent_id();
    let options = Options { revs: Vec::new(), mine: true, all: a.all, base: a.opt.get("base").cloned() };
    let reader = reader();
    let (mut state, mut seen) = (None, BTreeSet::new());
    let going = || !STOP.load(Ordering::Relaxed) && std::os::unix::process::parent_id() == parent;
    while going() {
        let round = crate::checkouts::state(cwd).and_then(|now| {
            let report = if state.as_ref() == Some(&now) { None } else { Some(run(cwd, &options)?) };
            Ok((now, report))
        });
        match round {
            Ok((now, report)) => {
                state = Some(now);
                let mut out = std::io::stdout().lock();
                for row in report.iter().flat_map(|report| new_rows(report, &mut seen)) {
                    let line = if json { serde_json::to_string(row)? } else { told(row).trim_start().to_string() };
                    if writeln!(out, "{line}").and_then(|()| out.flush()).is_err() {
                        return Ok(());
                    }
                }
            }
            // A later failure, such as a checkout deleted meanwhile, waits for the next round.
            Err(e) if state.is_none() && going() => return Err(e),
            Err(_) => {}
        }
        let until = Instant::now() + Duration::from_secs(every);
        while going() && Instant::now() < until {
            if !listened(reader, until.saturating_duration_since(Instant::now()).min(GLANCE)) {
                return Ok(());
            }
        }
    }
    Ok(())
}
