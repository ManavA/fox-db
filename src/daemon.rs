//! `foxd`: a long-lived per-user daemon that answers the CLI's read verbs (`find`, `code`) over a
//! unix socket at `$FOXDB_HOME/foxd.sock`. It keeps one read connection with its prepared
//! statements, one write connection for the savings ledger, and the warm search state (name index,
//! CSR call graph, result cache), all refreshed when the index generation moves.
//!
//! Protocol: one JSON request line, one JSON reply line per connection.
//! Request `{"argv": [...], "cwd": "/abs", "session": "id" | null}`; reply `{"code": 0, "out": "..."}`, or
//! `{"code": 1, "err": "..."}`, or `{"code": 2}` for a verb the daemon does not serve.
//! `{"ping": true}` and `{"shutdown": true}` are control requests.
//!
//! The CLI tries the socket first and falls back to opening the store directly, so a missing,
//! stale or busy daemon only costs a failed connect.
//!
//! When no request has arrived for [`IDLE_SECS`], the daemon checkpoints the WAL and merges full-text indexes a
//! bounded step at a time (writes never merge inline; see `db::fts_merge`), stopping as soon as
//! a request comes in or nothing is left to merge.
//!
//! In builds with the `tantivy` feature it is also the only writer of the derived tantivy
//! indexes of big projects: once a second it applies their change log (see `tantivy_index`).
//! A store with no such index has no `tantivy` directory, and that check is all it costs.

use crate::search::Warm;
use crate::{cli, db};
use anyhow::Result;
use rusqlite::Connection;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// Longest request line the daemon reads.
pub const MAX_REQUEST: usize = 1 << 20;
/// Connections served at once; more are closed unanswered and their clients go direct.
pub const MAX_CONNECTIONS: usize = 64;
/// Time a client has to send its whole request line.
const REQUEST_DEADLINE: Duration = Duration::from_secs(5);

/// `$FOXDB_HOME/foxd.sock`, or, when that path is too long for a unix socket address (108
/// bytes), a per-home name in `$XDG_RUNTIME_DIR` or a `foxd-<uid>` directory in the temp dir,
/// used only while it is ours with mode 0700. With neither, an empty path: no daemon, the CLI
/// opens the store itself.
pub fn socket_path() -> PathBuf {
    socket_path_for(&db::home(), std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from), &std::env::temp_dir())
}

fn socket_path_for(home: &Path, runtime: Option<PathBuf>, temp: &Path) -> PathBuf {
    let p = home.join("foxd.sock");
    if p.as_os_str().len() < 100 {
        return p;
    }
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in home.as_os_str().as_encoded_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    let name = format!("foxd-{h:016x}.sock");
    if let Some(d) = runtime.filter(|d| private_dir(d)) {
        return d.join(name);
    }
    let dir = temp.join(format!("foxd-{}", euid()));
    {
        use std::os::unix::fs::DirBuilderExt;
        let _ = std::fs::DirBuilder::new().mode(0o700).create(&dir);
    }
    if private_dir(&dir) { dir.join(name) } else { PathBuf::new() }
}

fn euid() -> u32 {
    // geteuid cannot fail.
    unsafe { libc::geteuid() }
}

/// A real directory (not a link) owned by this user that no one else can enter.
fn private_dir(d: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    d.symlink_metadata().is_ok_and(|m| m.is_dir() && m.uid() == euid() && m.mode() & 0o077 == 0)
}

/// The user id of the process at the other end of `s`.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub fn peer_uid(s: &UnixStream) -> Option<u32> {
    let mut cred = libc::ucred { pid: 0, uid: 0, gid: 0 };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // The buffer and its length describe `cred`, which outlives the call.
    let r =
        unsafe { libc::getsockopt(s.as_raw_fd(), libc::SOL_SOCKET, libc::SO_PEERCRED, (&mut cred as *mut libc::ucred).cast(), &mut len) };
    (r == 0).then_some(cred.uid)
}

/// The user id of the process at the other end of `s`.
#[cfg(not(any(target_os = "linux", target_os = "android")))]
pub fn peer_uid(s: &UnixStream) -> Option<u32> {
    let (mut uid, mut gid) = (0, 0);
    // Both out-pointers are valid locals.
    let r = unsafe { libc::getpeereid(s.as_raw_fd(), &mut uid, &mut gid) };
    (r == 0).then_some(uid)
}

/// True when the other end of `s` runs as this user.
pub fn same_user(s: &UnixStream) -> bool {
    peer_uid(s) == Some(euid())
}

/// One request line, read within [`REQUEST_DEADLINE`] in total and at most [`MAX_REQUEST`] bytes.
fn read_request(conn: &UnixStream) -> Option<Vec<u8>> {
    let deadline = Instant::now() + REQUEST_DEADLINE;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let left = deadline.checked_duration_since(Instant::now()).filter(|d| !d.is_zero())?;
        // macOS refuses this once the client has left; the read then ends at once, after any bytes sent.
        let _ = conn.set_read_timeout(Some(left));
        let n = (&*conn).read(&mut chunk).ok()?;
        if n == 0 {
            return Some(buf);
        }
        let newline = chunk[..n].iter().position(|&b| b == b'\n');
        let len = newline.unwrap_or(n);
        if buf.len() + len > MAX_REQUEST {
            return None;
        }
        buf.extend_from_slice(&chunk[..len]);
        if newline.is_some() {
            return Some(buf);
        }
    }
}

fn roundtrip(req: &Value, timeout: Duration) -> Option<Value> {
    let mut s = UnixStream::connect(socket_path()).ok()?;
    if !same_user(&s) {
        return None;
    }
    s.set_read_timeout(Some(timeout)).ok()?;
    s.set_write_timeout(Some(timeout)).ok()?;
    writeln!(s, "{req}").ok()?;
    let mut line = String::new();
    BufReader::new(s).read_line(&mut line).ok()?;
    serde_json::from_str(&line).ok()
}

/// True when a daemon answers on the socket.
pub fn ping() -> bool {
    roundtrip(&json!({"ping": true}), Duration::from_millis(200)).is_some_and(|v| v["pong"] == true)
}

/// Ask a running daemon to exit.
pub fn shutdown() {
    let _ = roundtrip(&json!({"shutdown": true}), Duration::from_millis(500));
}

pub struct Reply {
    pub code: i32,
    pub text: String,
}

/// Verbs the daemon serves.
pub fn serves(verb: &str) -> bool {
    matches!(verb, "find" | "code")
}

/// Run `argv` in the daemon on behalf of this process's session (`FOXDB_SESSION`). None means
/// "do it directly": no daemon, an unsupported verb, or no answer in time.
pub fn call(argv: &[String], cwd: &Path) -> Option<Reply> {
    let session = std::env::var("FOXDB_SESSION").ok().filter(|s| !s.is_empty());
    call_with(argv, cwd, session.as_deref())
}

pub fn in_use() -> bool {
    std::env::var_os("FOXDB_NO_DAEMON").is_none() && socket_path().exists()
}

/// [`call`] with an explicit client session. The daemon never reads its own environment for it.
pub fn call_with(argv: &[String], cwd: &Path, session: Option<&str>) -> Option<Reply> {
    if crate::memory::empty_session() || !argv.first().is_some_and(|v| serves(v)) || !in_use() {
        return None;
    }
    let mut request = json!({"argv": argv, "cwd": cwd, "session": session, "no_global": crate::bg::no_global()});
    if argv.first().is_some_and(|verb| verb == "find") && crate::stale_notes::enabled() {
        request["stale_notes"] = true.into();
    }
    let v = roundtrip(&request, Duration::from_secs(5))?;
    match v["code"].as_i64()? {
        0 => Some(Reply { code: 0, text: v["out"].as_str().unwrap_or_default().to_string() }),
        1 => Some(Reply { code: 1, text: v["err"].as_str().unwrap_or_default().to_string() }),
        _ => None,
    }
}

struct State {
    ro: Option<Connection>,
    rw: Option<Connection>,
    warm: Warm,
}

fn answer(state: &Mutex<State>, req: &Value) -> Value {
    let argv: Vec<String> =
        req["argv"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
    let cwd = PathBuf::from(req["cwd"].as_str().unwrap_or("."));
    let Some(verb) = argv.first().cloned().filter(|v| serves(v)) else { return json!({"code": 2}) };
    let Ok(mut a) = cli::parse(argv) else { return json!({"code": 2}) };
    // The client's session, not whatever the daemon was started with.
    a.session = req["session"].as_str().filter(|s| !s.is_empty()).map(String::from);
    a.no_global = req["no_global"] == true;
    a.stale_notes = Some(req["stale_notes"] == true);
    let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
    if st.ro.is_none() {
        st.ro = db::open_ro();
    }
    if st.rw.is_none() {
        st.rw = db::open_rw().ok();
    }
    let State { ro, rw, warm } = &mut *st;
    let Some(ro) = ro.as_ref() else { return json!({"code": 2}) };
    let served = cli::Served { ro, rw: rw.as_ref(), warm };
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match verb.as_str() {
        "find" => cli::find(&a, &cwd, Some(served)),
        _ => cli::code(&a, &cwd, Some(served)),
    }));
    match r {
        Ok(Ok(out)) => json!({"code": 0, "out": out}),
        Ok(Err(e)) => json!({"code": 1, "err": format!("{e:#}")}),
        Err(_) => json!({"code": 2}),
    }
}

/// Seconds without a request before the daemon merges full-text segments
/// (`FOXDB_IDLE_SECS` overrides it).
pub const IDLE_SECS: i64 = 20;

fn idle_secs() -> i64 {
    std::env::var("FOXDB_IDLE_SECS").ok().and_then(|v| v.parse().ok()).unwrap_or(IDLE_SECS)
}

/// Pages one merge step may write per table: small enough to yield to a request quickly.
const MERGE_PAGES: i64 = 256;

/// Merge full-text segments while the daemon is idle; once settled, wait for the next write.
fn idle_merge(stop: &AtomicBool, last: &AtomicI64) {
    let mut settled_at: Option<i64> = None;
    // Writers of the derived (tantivy) indexes: none, and no work, in a store without any.
    #[cfg(feature = "tantivy")]
    let mut writers = crate::tantivy_index::Writers::default();
    while !stop.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_secs(1));
        #[cfg(feature = "tantivy")]
        if crate::tantivy_index::root().is_dir()
            && let Ok(c) = db::open_rw()
            && let Err(e) = writers.drain(&c)
            && std::env::var_os("FOXDB_TRACE").is_some()
        {
            eprintln!("foxd: tantivy: {e:#}");
        }
        if db::now() - last.load(Ordering::SeqCst) < idle_secs() {
            continue;
        }
        db::checkpoint_wal(&db::db_path(), 1);
        let Ok(c) = db::open_rw() else { continue };
        let generation = db::generation(&c);
        if settled_at == Some(generation) {
            continue;
        }
        while !stop.load(Ordering::SeqCst) && db::now() - last.load(Ordering::SeqCst) >= idle_secs() {
            match db::fts_merge(&c, MERGE_PAGES) {
                Ok(true) => continue,
                Ok(false) => {
                    settled_at = Some(generation);
                    break;
                }
                Err(_) => break,
            }
        }
    }
}

/// Serve until a `shutdown` request. Refuses to start if another daemon answers on the socket;
/// removes a stale socket left by one that died.
pub fn serve() -> Result<()> {
    let path = socket_path();
    if path.exists() {
        if ping() {
            anyhow::bail!("foxd is already running at {}", path.display());
        }
        let _ = std::fs::remove_file(&path);
    }
    std::fs::create_dir_all(db::home())?;
    // The socket is private from the moment it exists, not only after the chmod below.
    let old = unsafe { libc::umask(0o177) };
    let bound = UnixListener::bind(&path);
    unsafe { libc::umask(old) };
    let listener = bound?;
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    }
    let state = Mutex::new(State { ro: None, rw: None, warm: Warm::default() });
    let stop = AtomicBool::new(false);
    let last = AtomicI64::new(db::now());
    let live = AtomicUsize::new(0);
    std::thread::scope(|s| {
        {
            let (stop, last) = (&stop, &last);
            s.spawn(move || idle_merge(stop, last));
        }
        for conn in listener.incoming() {
            if stop.load(Ordering::SeqCst) {
                break;
            }
            let Ok(mut conn) = conn else { continue };
            if !same_user(&conn) {
                continue;
            }
            if live.fetch_add(1, Ordering::SeqCst) >= MAX_CONNECTIONS {
                live.fetch_sub(1, Ordering::SeqCst);
                continue;
            }
            let (state, stop, path, last, live) = (&state, &stop, &path, &last, &live);
            s.spawn(move || {
                struct Slot<'a>(&'a AtomicUsize);
                impl Drop for Slot<'_> {
                    fn drop(&mut self) {
                        self.0.fetch_sub(1, Ordering::SeqCst);
                    }
                }
                let _slot = Slot(live);
                let Some(line) = read_request(&conn) else { return };
                let Ok(req) = serde_json::from_slice::<Value>(&line) else { return };
                last.store(db::now(), Ordering::SeqCst);
                let reply = if req["ping"] == true {
                    json!({"pong": true, "pid": std::process::id()})
                } else if req["shutdown"] == true {
                    stop.store(true, Ordering::SeqCst);
                    // Wake the accept loop so it sees the flag.
                    let _ = UnixStream::connect(path);
                    json!({"bye": true})
                } else {
                    answer(state, &req)
                };
                let _ = writeln!(conn, "{reply}");
            });
        }
    });
    let _ = std::fs::remove_file(&path);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{euid, socket_path_for};
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::path::{Path, PathBuf};

    #[test]
    fn request_limit_applies_to_newline_terminated_requests() {
        use super::{MAX_REQUEST, read_request};
        use std::io::Write;
        use std::os::unix::net::UnixStream;

        for (size, accepted) in [(MAX_REQUEST, true), (MAX_REQUEST + 1, false)] {
            let (reader, mut writer) = UnixStream::pair().unwrap();
            let sender = std::thread::spawn(move || {
                let mut request = vec![b'x'; size];
                request.push(b'\n');
                let _ = writer.write_all(&request);
            });
            assert_eq!(read_request(&reader).map(|line| line.len()), accepted.then_some(size));
            drop(reader);
            sender.join().unwrap();
        }
    }

    #[test]
    fn socket_path_fits_a_sockaddr_even_for_deep_homes() {
        let tmp = tempfile::tempdir().unwrap();
        let deep = PathBuf::from(format!("/tmp/{}", "d".repeat(150)));
        let p = socket_path_for(&deep, None, tmp.path());
        assert!(p.as_os_str().len() < 108, "{}", p.display());
        assert_eq!(socket_path_for(Path::new("/tmp/fx"), None, tmp.path()), PathBuf::from("/tmp/fx/foxd.sock"));
    }

    #[test]
    fn fallback_socket_dir_is_private() {
        let tmp = tempfile::tempdir().unwrap();
        let deep = PathBuf::from(format!("/tmp/{}", "d".repeat(150)));
        let p = socket_path_for(&deep, None, tmp.path());
        let dir = p.parent().unwrap();
        assert_eq!(dir, tmp.path().join(format!("foxd-{}", euid())));
        let m = dir.symlink_metadata().unwrap();
        assert!(m.is_dir() && m.uid() == euid() && m.mode() & 0o777 == 0o700, "{:o}", m.mode());
        let runtime = tmp.path().join("run");
        std::fs::create_dir(&runtime).unwrap();
        std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(socket_path_for(&deep, Some(runtime.clone()), tmp.path()).parent(), Some(runtime.as_path()));
    }

    #[test]
    fn fallback_refuses_foreign_or_open_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let deep = PathBuf::from(format!("/tmp/{}", "d".repeat(150)));
        let dir = tmp.path().join(format!("foxd-{}", euid()));
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert_eq!(socket_path_for(&deep, None, tmp.path()), PathBuf::new());
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::remove_dir(&dir).unwrap();
        let elsewhere = tmp.path().join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        std::fs::set_permissions(&elsewhere, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &dir).unwrap();
        assert_eq!(socket_path_for(&deep, None, tmp.path()), PathBuf::new());
        let open_runtime = tmp.path().join("run");
        std::fs::create_dir(&open_runtime).unwrap();
        std::fs::set_permissions(&open_runtime, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_ne!(socket_path_for(&deep, Some(open_runtime.clone()), tmp.path()).parent(), Some(open_runtime.as_path()));
    }

    #[test]
    fn this_process_is_its_own_peer() {
        let (a, b) = std::os::unix::net::UnixStream::pair().unwrap();
        assert_eq!(super::peer_uid(&a), Some(euid()));
        assert!(super::same_user(&b));
    }
}
