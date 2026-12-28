#![cfg(unix)]

use foxdb::{db, inventory, project, tsindex};
use rusqlite::Connection;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::process::Command;
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

static SERIAL: Mutex<()> = Mutex::new(());

fn cli_index(home: &Path, root: &Path) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_fox")).env("FOXDB_HOME", home).args(["index", "--no-global"]).arg(root).output().unwrap()
}

#[test]
fn a_missing_root_fails_with_a_diagnostic() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path().join("missing-project");
    let out = cli_index(home.path(), &root);
    assert_eq!(out.status.code(), Some(1));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("missing-project"), "{err}");
}

#[test]
fn an_unreadable_directory_is_reported_and_the_rest_is_indexed() {
    let home = tempfile::tempdir().unwrap();
    let repo = tempfile::tempdir().unwrap();
    let locked = repo.path().join("locked");
    fs::create_dir(&locked).unwrap();
    fs::write(locked.join("inside.py"), "def inside(): pass\n").unwrap();
    fs::write(repo.path().join("outside.py"), "def outside(): pass\n").unwrap();
    let permissions = fs::metadata(&locked).unwrap().permissions();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    let readable = fs::read_dir(&locked).is_ok();
    let first = cli_index(home.path(), repo.path());
    fs::set_permissions(&locked, permissions).unwrap();
    if readable {
        return;
    }
    let second = cli_index(home.path(), repo.path());

    assert!(first.status.success(), "{first:?}");
    assert!(String::from_utf8_lossy(&first.stderr).contains("locked"), "{first:?}");
    assert!(String::from_utf8_lossy(&first.stdout).contains("1 parsed"), "{first:?}");
    assert!(String::from_utf8_lossy(&second.stdout).contains("1 parsed"), "{second:?}");
}

#[test]
fn unreadable_code_is_reported_and_retried() {
    let home = tempfile::tempdir().unwrap();
    let repo = tempfile::tempdir().unwrap();
    let path = repo.path().join("unreadable.py");
    fs::write(&path, "def unavailable(): pass\n").unwrap();
    let permissions = fs::metadata(&path).unwrap().permissions();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
    if File::open(&path).is_ok() {
        fs::set_permissions(&path, permissions).unwrap();
        return;
    }

    let all_failed = cli_index(home.path(), repo.path());
    fs::write(repo.path().join("readable.py"), "def available(): pass\n").unwrap();
    let partial = cli_index(home.path(), repo.path());
    fs::set_permissions(&path, permissions).unwrap();
    let recovered = cli_index(home.path(), repo.path());

    assert_eq!(all_failed.status.code(), Some(1));
    assert!(partial.status.success(), "{partial:?}");
    for out in [all_failed, partial] {
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains("unreadable.py"), "{err}");
    }
    assert!(recovered.status.success(), "{recovered:?}");
    assert!(String::from_utf8_lossy(&recovered.stdout).contains("1 parsed"), "{recovered:?}");
}

fn setup(home: &Path, files: usize) -> (tempfile::TempDir, Connection, project::Project) {
    // SAFETY: the tests serialize their setup, before starting any index threads.
    unsafe { std::env::set_var("FOXDB_HOME", home) };
    let repo = tempfile::tempdir().unwrap();
    for i in 0..files {
        fs::write(repo.path().join(format!("a{i:03}.py")), format!("def f{i}():\n    return 1\n")).unwrap();
    }
    let mut c = db::open_rw().unwrap();
    let p = project::ensure(&c, &project::locate(repo.path())).unwrap();
    inventory::index_inventory(&mut c, &p).unwrap();
    (repo, c, p)
}

fn pipe_at(path: &Path) {
    fs::remove_file(path).unwrap();
    assert!(Command::new("mkfifo").arg(path).status().unwrap().success());
}

fn wait_for_reader(path: &Path) -> File {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match OpenOptions::new().write(true).custom_flags(libc::O_NONBLOCK).open(path) {
            Ok(pipe) => return pipe,
            Err(e) if e.raw_os_error() == Some(libc::ENXIO) && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(10));
            }
            Err(e) => panic!("parser did not open {path:?}: {e}"),
        }
    }
}

fn indexed(c: &Connection, pid: i64) -> i64 {
    c.query_row("SELECT COUNT(*) FROM ts_file WHERE project_id = ?1", [pid], |r| r.get(0)).unwrap()
}

#[test]
fn a_write_during_parsing_does_not_fail_the_index_run() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let home = tempfile::tempdir().unwrap();
    let (repo, mut c, p) = setup(home.path(), 1);
    let path = repo.path().join("a000.py");
    pipe_at(&path);
    let other = db::open_rw().unwrap();
    let run = thread::spawn(move || tsindex::index_project(&mut c, &p));
    let mut pipe = wait_for_reader(&path);
    let write = other.execute("INSERT INTO saving(day, tool, answers, saved) VALUES (1, 'writer', 1, 1)", []);
    pipe.write_all(b"def f0():\n    return 1\n").unwrap();
    drop(pipe);
    write.unwrap();
    assert_eq!(run.join().unwrap().unwrap().parsed, 1);
}

#[test]
fn an_error_after_the_first_batch_preserves_the_previous_index() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let home = tempfile::tempdir().unwrap();
    let (repo, mut c, p) = setup(home.path(), 257);
    let path = repo.path().join("a256.py");
    pipe_at(&path);
    let other = db::open_rw().unwrap();
    other.busy_timeout(Duration::from_millis(200)).unwrap();
    let pid = p.id;
    let run = thread::spawn(move || tsindex::index_project(&mut c, &p));
    let mut pipe = wait_for_reader(&path);
    let before = indexed(&other, pid);
    let trigger = other.execute_batch(&format!(
        "CREATE TRIGGER stop_batch BEFORE INSERT ON ts_file
         WHEN NEW.project_id = {pid} AND NEW.path = 'a256.py'
         BEGIN SELECT RAISE(ABORT, 'stop batch'); END;"
    ));
    pipe.write_all(b"def f256():\n    return 1\n").unwrap();
    drop(pipe);
    let result = run.join().unwrap();
    trigger.unwrap();
    assert_eq!(before, 0);
    assert!(result.unwrap_err().to_string().contains("stop batch"));
    assert_eq!(indexed(&other, pid), 0);
    other.execute_batch("DROP TRIGGER stop_batch").unwrap();
}

#[test]
fn two_projects_can_index_into_the_same_store_at_once() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let home = tempfile::tempdir().unwrap();
    let (repo, mut c, p) = setup(home.path(), 257);
    let (_other_repo, mut other, other_project) = setup(home.path(), 1);
    other.busy_timeout(Duration::from_millis(200)).unwrap();
    let path = repo.path().join("a256.py");
    pipe_at(&path);
    let run = thread::spawn(move || tsindex::index_project(&mut c, &p));
    let mut pipe = wait_for_reader(&path);
    let second = tsindex::index_project(&mut other, &other_project);
    pipe.write_all(b"def f256():\n    return 1\n").unwrap();
    drop(pipe);
    assert_eq!(run.join().unwrap().unwrap().parsed, 257);
    assert_eq!(second.unwrap().parsed, 1);
}

#[test]
fn the_cli_reports_a_code_index_failure() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let home = tempfile::tempdir().unwrap();
    let (repo, c, p) = setup(home.path(), 1);
    c.execute_batch(&format!(
        "CREATE TRIGGER stop_cli BEFORE INSERT ON ts_file WHEN NEW.project_id = {}
         BEGIN SELECT RAISE(ABORT, 'stop code index'); END;",
        p.id
    ))
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_fox"))
        .args(["index", "--no-global"])
        .arg(repo.path())
        .env("FOXDB_NO_DAEMON", "1")
        .output()
        .unwrap();
    assert!(!output.status.success(), "{:?}", String::from_utf8_lossy(&output.stdout));
    assert!(String::from_utf8_lossy(&output.stderr).contains("stop code index"));
    assert_eq!(indexed(&c, p.id), 0);
}

#[test]
fn a_failed_swift_import_still_stores_the_other_code() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let home = tempfile::tempdir().unwrap();
    let (repo, c, p) = setup(home.path(), 2);
    let stores = tempfile::tempdir().unwrap();
    fs::create_dir_all(stores.path().join("v5/units")).unwrap();
    c.execute_batch(
        "CREATE TRIGGER stop_swift BEFORE INSERT ON ingest_state
         BEGIN SELECT RAISE(ABORT, 'planted swift error'); END",
    )
    .unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_fox"))
        .args(["index", "--no-global"])
        .arg(repo.path())
        .env("FOXDB_HOME", home.path())
        .env("FOXDB_INDEXSTORE_LIB", "/nonexistent.so")
        .env("FOXDB_SWIFT_STORES", stores.path())
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    assert!(err.contains("swift import failed"), "{err}");
    assert_eq!(indexed(&c, p.id), 2);
}

#[test]
fn stopping_between_batches_leaves_the_index_retryable() {
    const CHILD_REPO: &str = "FOXDB_INDEX_STOP_TEST_REPO";
    if let Some(repo) = std::env::var_os(CHILD_REPO) {
        let mut c = db::open_rw().unwrap();
        let p = project::find(&c, &project::locate(Path::new(&repo))).unwrap().unwrap();
        tsindex::index_project(&mut c, &p).unwrap();
        return;
    }

    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let home = tempfile::tempdir().unwrap();
    let (repo, mut c, p) = setup(home.path(), 257);
    let path = repo.path().join("a256.py");
    let original = fs::read(&path).unwrap();
    pipe_at(&path);

    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "stopping_between_batches_leaves_the_index_retryable"])
        .env(CHILD_REPO, repo.path())
        .spawn()
        .unwrap();
    // The first batch finished before the child opened this pipe. Stop while
    // it is still waiting on the second.
    let pipe = wait_for_reader(&path);
    c.busy_timeout(Duration::from_millis(200)).unwrap();
    let write = c.execute("INSERT INTO saving(day, tool, answers, saved) VALUES (1, 'interrupted', 1, 1)", []);
    child.kill().unwrap();
    assert!(!child.wait().unwrap().success());
    drop(pipe);
    write.expect("the index holds no write lock between parse batches");
    assert_eq!(indexed(&c, p.id), 0);

    fs::remove_file(&path).unwrap();
    fs::write(&path, original).unwrap();
    inventory::index_inventory(&mut c, &p).unwrap();
    assert_eq!(tsindex::index_project(&mut c, &p).unwrap().parsed, 257);
    assert_eq!(indexed(&c, p.id), 257);
}

#[test]
fn an_unreadable_translation_unit_blocks_c_call_proofs() {
    let _serial = SERIAL.lock().unwrap();
    let home = tempfile::tempdir().unwrap();
    let (repo, mut c, p) = setup(home.path(), 0);
    fs::write(repo.path().join("lib.c"), "int target(void) { return 1; }\n").unwrap();
    fs::write(repo.path().join("app.c"), "int target(void);\nint run(void) { return target(); }\n").unwrap();
    inventory::index_inventory(&mut c, &p).unwrap();
    tsindex::index_project(&mut c, &p).unwrap();
    let ambiguity = |c: &Connection| -> i64 {
        c.query_row("SELECT amb FROM ts_ref WHERE path = 'app.c' AND name = 'target' AND kind = 'call'", [], |row| row.get(0)).unwrap()
    };
    assert_eq!(ambiguity(&c), 0);

    let missing = repo.path().join("unreadable.c");
    fs::write(&missing, "int target(void) { return 2; }\n").unwrap();
    inventory::index_inventory(&mut c, &p).unwrap();
    fs::remove_file(&missing).unwrap();
    fs::create_dir(&missing).unwrap();
    tsindex::index_project(&mut c, &p).unwrap();
    assert!(ambiguity(&c) > 0);
    tsindex::resolve(&c, p.id).unwrap();
    assert!(ambiguity(&c) > 0);
}
