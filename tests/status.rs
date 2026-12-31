use rusqlite::Connection;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::Path;
use std::process::{Command, Output};

fn fox(home: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_fox"));
    command.env("FOXDB_HOME", home).env("FOXDB_NO_DAEMON", "1");
    command
}

fn success(output: Output) -> Vec<u8> {
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    output.stdout
}

fn status(home: &Path, workspace: &Path) -> Output {
    fox(home).args(["status", "--workspace"]).arg(workspace).args(["--read-only", "--json"]).output().unwrap()
}

fn report(home: &Path, workspace: &Path) -> Value {
    serde_json::from_slice(&success(status(home, workspace))).unwrap()
}

fn git(root: &Path, args: &[&str]) {
    success(
        Command::new("git")
            .args(["-c", "user.name=Test", "-c", "user.email=test@example.com", "-c", "commit.gpgsign=false"])
            .args(args)
            .current_dir(root)
            .output()
            .unwrap(),
    );
}

fn hashes(dir: &Path) -> BTreeMap<String, u64> {
    fs::read_dir(dir)
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            let mut hash = DefaultHasher::new();
            fs::read(entry.path()).unwrap().hash(&mut hash);
            (entry.file_name().into_string().unwrap(), hash.finish())
        })
        .collect()
}

#[test]
fn status_reports_the_indexed_checkout_for_a_workspace() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let home = base.join("store");
    let root = base.join("repo");
    let sub = root.join("src");
    fs::create_dir_all(&sub).unwrap();
    fs::write(sub.join("code.rs"), "pub fn sample() {}\n").unwrap();
    git(&root, &["init", "-q"]);
    git(&root, &["add", "src"]);
    git(&root, &["commit", "-qm", "init"]);
    success(fox(&home).args(["index", "--no-global", "--no-swift", "--no-codanna"]).arg(&root).output().unwrap());

    let indexed = report(&home, &root);
    assert_eq!(indexed["version"], 1);
    assert_eq!(indexed["fox_version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(indexed["store"], json!({"path": home.join("fox.db"), "schema": foxdb::db::LATEST, "migration_needed": false}));
    assert_eq!(indexed["workspace"], json!(root));
    assert_eq!(indexed["indexed"], true);
    assert_eq!(indexed["root"], json!(root));
    assert!(indexed["last_indexed"].as_i64().unwrap() > 0);
    assert_eq!(indexed["stale_files"], 0);
    assert_eq!(indexed["daemon"], json!({"running": false}));

    let from_subdir = report(&home, &sub);
    assert_eq!(from_subdir["workspace"], json!(sub));
    assert_eq!(from_subdir["root"], indexed["root"]);
    assert_eq!(from_subdir["last_indexed"], indexed["last_indexed"]);

    git(&root, &["worktree", "add", "--detach", ".worktrees/linked"]);
    let linked = root.join(".worktrees/linked");
    for workspace in [&linked, &linked.join("src"), &base] {
        let unindexed = report(&home, workspace);
        assert_eq!(unindexed["workspace"], json!(workspace));
        assert_eq!(unindexed["indexed"], false);
        assert!(unindexed["root"].is_null());
        assert!(unindexed["last_indexed"].is_null());
        assert!(unindexed["stale_files"].is_null());
    }

    // A separately indexed worktree is reported independently.
    let git_dir = root.join(".git/worktrees/linked");
    fs::write(git_dir.join("foxdb-separate-index"), "").unwrap();
    success(fox(&home).args(["index", "--no-global", "--no-swift", "--no-codanna"]).arg(&linked).output().unwrap());
    let indexed = report(&home, &linked.join("src"));
    assert_eq!(indexed["indexed"], true);
    assert_eq!(indexed["root"], json!(linked));
}

#[test]
fn status_does_not_inherit_the_index_of_a_replaced_worktree() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let home = base.join("store");
    let root = base.join("repo");
    let linked = base.join("linked");
    let moved = base.join("moved");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("code.rs"), "pub fn sample() {}\n").unwrap();
    git(&root, &["init", "-q"]);
    git(&root, &["add", "code.rs"]);
    git(&root, &["commit", "-qm", "init"]);
    git(&root, &["worktree", "add", "--detach", linked.to_str().unwrap()]);
    fs::write(root.join(".git/worktrees/linked/foxdb-separate-index"), "").unwrap();
    success(fox(&home).args(["index", "--no-global", "--no-swift", "--no-codanna"]).arg(&linked).output().unwrap());
    assert_eq!(report(&home, &linked)["indexed"], true);

    git(&root, &["worktree", "move", linked.to_str().unwrap(), moved.to_str().unwrap()]);
    git(&root, &["worktree", "add", "--detach", linked.to_str().unwrap()]);
    let replacement = report(&home, &linked);
    assert_eq!(replacement["indexed"], false);
    assert!(replacement["root"].is_null());
    assert!(replacement["last_indexed"].is_null());
    assert!(replacement["stale_files"].is_null());
}

#[test]
fn status_stops_at_a_linked_worktree_that_is_home() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let home = base.join("store");
    let root = base.join("repo");
    let linked = root.join(".worktrees/linked");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("code.rs"), "pub fn sample() {}\n").unwrap();
    git(&root, &["init", "-q"]);
    git(&root, &["add", "code.rs"]);
    git(&root, &["commit", "-qm", "init"]);
    success(fox(&home).args(["index", "--no-global", "--no-swift", "--no-codanna"]).arg(&root).output().unwrap());
    assert_eq!(report(&home, &root)["indexed"], true);
    git(&root, &["worktree", "add", "--detach", ".worktrees/linked"]);

    let output =
        fox(&home).env("HOME", &linked).args(["status", "--workspace"]).arg(&linked).args(["--read-only", "--json"]).output().unwrap();
    let nested: Value = serde_json::from_slice(&success(output)).unwrap();
    assert_eq!(nested["indexed"], false);
    assert!(nested["root"].is_null());
}

#[test]
fn status_reads_an_older_store_without_changing_files() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let path = root.join("fox.db");
    let writer = Connection::open(&path).unwrap();
    writer
        .execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA user_version = 1;
             CREATE TABLE project(id INTEGER PRIMARY KEY, name TEXT, root TEXT, kind TEXT, indexed_at INTEGER);
             CREATE TABLE node(project_id INTEGER, path TEXT, stale INTEGER);
             INSERT INTO node VALUES (1, 'src/code.rs', 1), (1, 'src/code.rs', 1), (1, 'fresh.rs', 0);",
        )
        .unwrap();
    writer.execute("INSERT INTO project VALUES (1, 'test', ?1, 'dir', 123)", [root.to_str().unwrap()]).unwrap();
    drop(writer);

    let before = hashes(&root);
    let result = report(&root, &root);
    assert_eq!(result["store"], json!({"path": path, "schema": 1, "migration_needed": true}));
    assert_eq!(result["indexed"], true);
    assert_eq!(result["last_indexed"], 123);
    assert_eq!(result["stale_files"], 1);
    assert_eq!(hashes(&root), before);
}

#[test]
fn status_reports_a_missing_store_without_creating_it() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let home = root.join("missing");
    let result = report(&home, &root);
    assert_eq!(result["store"], json!({"path": home.join("fox.db"), "schema": null, "migration_needed": false}));
    assert_eq!(result["workspace"], json!(root));
    assert_eq!(result["indexed"], false);
    assert!(result["root"].is_null());
    assert!(result["last_indexed"].is_null());
    assert!(result["stale_files"].is_null());
    assert!(!home.exists());
}

#[test]
fn status_reports_busy_without_creating_shared_memory() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let path = root.join("fox.db");
    let writer = Connection::open(path).unwrap();
    writer.execute_batch("PRAGMA journal_mode = WAL; CREATE TABLE data (value); INSERT INTO data VALUES (1);").unwrap();
    let wal = root.join("fox.db-wal");
    assert!(fs::metadata(&wal).unwrap().len() > 0);
    fs::remove_file(root.join("fox.db-shm")).unwrap();

    let before = hashes(&root);
    let output = status(&root, &root);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("busy"));
    assert_eq!(hashes(&root), before);

    let alias = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(root.join("fox.db"), alias.path().join("fox.db")).unwrap();
    let output = status(alias.path(), &root);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("busy"));
    assert_eq!(hashes(&root), before);
    assert_eq!(fs::read_dir(alias.path()).unwrap().count(), 1);
}

/// Another process writes: every answer comes from one committed state, never from half a write.
#[test]
fn status_answers_from_one_snapshot_while_another_process_writes() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let path = root.join("fox.db");
    let mut writer = Connection::open(&path).unwrap();
    writer
        .execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA user_version = 47;
             CREATE TABLE project(id INTEGER PRIMARY KEY, name TEXT, root TEXT, kind TEXT, indexed_at INTEGER);
             CREATE TABLE node(project_id INTEGER, path TEXT, stale INTEGER);",
        )
        .unwrap();
    writer.execute("INSERT INTO project VALUES (1, 'test', ?1, 'dir', 0)", [root.to_str().unwrap()]).unwrap();
    assert!(fs::metadata(root.join("fox.db-wal")).unwrap().len() > 0);

    // `indexed_at` and the number of stale files always move together.
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stopped = stop.clone();
    let writes = std::thread::spawn(move || {
        let mut n = 0;
        while !stopped.load(std::sync::atomic::Ordering::Relaxed) {
            n += 1;
            let change = writer.transaction().unwrap();
            change.execute("UPDATE project SET indexed_at = ?1", [n]).unwrap();
            change.execute("INSERT INTO node VALUES (1, 'src/' || ?1, 1)", [n]).unwrap();
            change.commit().unwrap();
            if n % 50 == 0 {
                writer.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)").unwrap();
            }
        }
        n
    });
    let mut last = 0;
    for _ in 0..30 {
        let output = status(&root, &root);
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        let seen: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(seen["last_indexed"], seen["stale_files"]);
        assert!(seen["last_indexed"].as_i64().unwrap() >= last);
        last = seen["last_indexed"].as_i64().unwrap();
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    assert!(writes.join().unwrap() >= last && last > 0);
}

#[test]
fn projects_whose_folder_is_gone_stand_apart() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let home = base.join("store");
    for name in ["kept", "left"] {
        fs::create_dir_all(base.join(name)).unwrap();
        fs::write(base.join(name).join("code.rs"), "pub fn sample() {}\n").unwrap();
        success(fox(&home).args(["index", "--no-global"]).current_dir(base.join(name)).output().unwrap());
    }
    fs::remove_dir_all(base.join("left")).unwrap();
    let text = String::from_utf8(success(fox(&home).arg("status").current_dir(base.join("kept")).output().unwrap())).unwrap();
    assert!(text.contains("* kept [dir]"), "{text}");
    assert!(text.contains("\n1 project whose folder is gone: left (see fox leftovers)\n"), "{text}");
    assert!(!text.contains("left ["), "{text}");
}
