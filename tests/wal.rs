use rusqlite::Connection;
use serde_json::{Value, json};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const LIMIT: u64 = 64 * 1024 * 1024;

struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn command(bin: &str, root: &Path) -> Command {
    let mut cmd = Command::new(bin);
    cmd.current_dir(root.join("repo")).env("HOME", root).env("FOXDB_HOME", root.join("store")).env("FOXDB_NO_GLOBAL", "1");
    cmd
}

fn fox(root: &Path) -> Command {
    command(env!("CARGO_BIN_EXE_fox"), root)
}

fn index(root: &Path) {
    let output = fox(root).args(["index", "--no-swift", "--no-codanna"]).output().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
}

fn grow_wal(writer: &Connection) {
    for _ in 0..18 {
        writer.execute("INSERT INTO payload VALUES (zeroblob(4194304))", []).unwrap();
    }
}

fn wait_for(mut done: impl FnMut() -> bool, message: &str) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < Duration::from_secs(8), "{message}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn idle_daemon_reclaims_a_wal_after_the_reader_finishes() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::create_dir(root.join("repo")).unwrap();
    fs::write(root.join("repo/code.rs"), "pub fn sample() {}\n").unwrap();
    index(root);

    let mut daemon = Running(command(env!("CARGO_BIN_EXE_foxd"), root).env("FOXDB_IDLE_SECS", "0").spawn().unwrap());
    wait_for(|| root.join("store/foxd.sock").exists(), "daemon did not start");
    let mut socket = UnixStream::connect(root.join("store/foxd.sock")).unwrap();
    socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    writeln!(socket, "{}", json!({"argv": ["find", "code.rs", "--kind", "file"], "cwd": root.join("repo")})).unwrap();
    let mut reply = String::new();
    BufReader::new(socket).read_line(&mut reply).unwrap();
    assert_eq!(serde_json::from_str::<Value>(&reply).unwrap()["code"], 0);

    let (mcp_output, child_output) = UnixStream::pair().unwrap();
    mcp_output.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut mcp = Running(fox(root).arg("mcp").stdin(Stdio::piped()).stdout(OwnedFd::from(child_output)).spawn().unwrap());
    writeln!(
        mcp.0.stdin.as_mut().unwrap(),
        "{}",
        json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "fox_find", "arguments": {"q": "code.rs", "kind": "file"}}})
    )
    .unwrap();
    reply.clear();
    BufReader::new(mcp_output).read_line(&mut reply).unwrap();
    let reply: Value = serde_json::from_str(&reply).unwrap();
    assert!(reply["result"]["content"][0]["text"].as_str().unwrap().contains("code.rs"), "{reply}");

    let path = root.join("store/fox.db");
    let writer = Connection::open(&path).unwrap();
    writer.execute_batch("CREATE TABLE payload (value); INSERT INTO payload VALUES (0), (1);").unwrap();
    let reader = Connection::open(&path).unwrap();
    let mut select = reader.prepare("SELECT value FROM payload ORDER BY rowid").unwrap();
    let mut rows = select.query([]).unwrap();
    assert_eq!(rows.next().unwrap().unwrap().get::<_, i64>(0).unwrap(), 0);
    grow_wal(&writer);
    let wal = root.join("store/fox.db-wal");
    let size = || fs::metadata(&wal).map_or(0, |m| m.len());
    assert!(size() > LIMIT, "unfinished SELECT did not pin the WAL");
    wait_for(
        || {
            let (log, checkpointed): (i64, i64) =
                writer.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |r| Ok((r.get(1)?, r.get(2)?))).unwrap();
            checkpointed < log
        },
        "the reader should prevent a complete checkpoint",
    );
    let output = fox(root).arg("status").output().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let status = String::from_utf8(output.stdout).unwrap();
    assert_eq!(rows.next().unwrap().unwrap().get::<_, i64>(0).unwrap(), 1);
    assert!(rows.next().unwrap().is_none());
    drop(rows);

    wait_for(|| size() == 0, "idle daemon did not truncate the WAL after the reader finished");
    assert!(mcp.0.try_wait().unwrap().is_none());
    assert!(daemon.0.try_wait().unwrap().is_none());
    assert!(status.contains("Oversized WAL") && status.contains("foxd"), "{status}");
}

#[test]
fn indexing_reclaims_an_oversized_wal_without_a_daemon() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::create_dir(root.join("repo")).unwrap();
    fs::write(root.join("repo/code.rs"), "pub fn sample() {}\n").unwrap();
    index(root);

    let writer = Connection::open(root.join("store/fox.db")).unwrap();
    writer.execute_batch("PRAGMA wal_autocheckpoint = 0; CREATE TABLE payload (value);").unwrap();
    grow_wal(&writer);
    let wal = root.join("store/fox.db-wal");
    assert!(fs::metadata(&wal).unwrap().len() > LIMIT);

    fs::write(root.join("repo/code.rs"), "pub fn changed() {}\n").unwrap();
    index(root);
    assert!(fs::metadata(&wal).unwrap().len() < LIMIT);
}
