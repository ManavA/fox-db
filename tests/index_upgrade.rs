use foxdb::{db, inventory, project, tsindex};
use rusqlite::Connection;
use std::fs;
use std::process::Command;
use std::sync::Mutex;

static SERIAL: Mutex<()> = Mutex::new(());

fn index_rowid(c: &Connection) -> i64 {
    c.query_row("SELECT rowid FROM sqlite_master WHERE name = 'ts_ref_name'", [], |r| r.get(0)).unwrap()
}

#[test]
fn an_old_writer_cannot_consume_a_typescript_parser_upgrade() {
    let _serial = SERIAL.lock().unwrap();
    let home = tempfile::tempdir().unwrap();
    let repo = tempfile::tempdir().unwrap();
    let fox = |args: &[&str]| {
        let out =
            Command::new(env!("CARGO_BIN_EXE_fox")).current_dir(repo.path()).env("FOXDB_HOME", home.path()).args(args).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap()
    };
    let path = repo.path().join("widget.ts");
    fs::write(&path, "// no definitions\n").unwrap();
    fox(&["index", "--no-global"]);
    let source = "export type Widget = string;\n";
    fs::write(&path, source).unwrap();
    let mut c = Connection::open(home.path().join("fox.db")).unwrap();
    let p = project::find(&c, &project::locate(repo.path())).unwrap().unwrap();
    inventory::index_inventory(&mut c, &p).unwrap();
    // Replace the file row as the older writer does, with matching content
    // metadata and no symbol for the type alias. Simulate a current walk record.
    c.execute(
        "INSERT OR REPLACE INTO ts_file(project_id, path, lang, hash, size, mtime)
         SELECT project_id, path, 'typescript', ?1, size, mtime FROM node WHERE kind = 'file' AND path = 'widget.ts'",
        [tsindex::content_hash(source.as_bytes())],
    )
    .unwrap();
    c.execute("INSERT INTO meta(k, v) VALUES ('files:' || ?1, 1), ('tsfiles:' || ?1, 1)", [p.id]).unwrap();
    let delta = inventory::Delta { filegen: 1, paths: Vec::new() };
    assert_eq!(tsindex::index_project_with(&mut c, &p, Some(&delta)).unwrap().parsed, 1);
    let found = fox(&["find", "Widget", "--kind", "symbol"]);
    assert!(found.contains("widget.ts:1"), "{found}");
    assert!(fox(&["index", "--no-global"]).contains("0 parsed"));
}

#[test]
fn upgrades_and_mass_edits_rebuild_the_reference_indexes() {
    let _serial = SERIAL.lock().unwrap();
    let home = tempfile::tempdir().unwrap();
    let repo = tempfile::tempdir().unwrap();
    // SAFETY: the tests serialize use of the process environment.
    unsafe { std::env::set_var("FOXDB_HOME", home.path()) };
    for i in 0..5001 {
        fs::write(repo.path().join(format!("f{i}.go")), format!("package p\n\nfunc F{i}() {{ F{}() }}\n", i / 2)).unwrap();
    }
    let mut c = db::open_rw().unwrap();
    let p = project::ensure(&c, &project::locate(repo.path())).unwrap();
    inventory::index_inventory(&mut c, &p).unwrap();
    tsindex::index_project(&mut c, &p).unwrap();

    // A grammar migration clears the hash and size. A later schema row keeps the
    // rebuilt index from reusing its original rowid.
    c.execute_batch("CREATE TABLE after_first_index(x); UPDATE ts_file SET hash = '', size = -1 WHERE lang = 'go';").unwrap();
    let before_upgrade = index_rowid(&c);
    assert_eq!(tsindex::index_project(&mut c, &p).unwrap().parsed, 5001);
    let upgrade_rebuilt = index_rowid(&c) != before_upgrade;

    for i in 0..5001 {
        fs::write(repo.path().join(format!("f{i}.go")), format!("package p\n\nfunc F{i}() {{ F{}(); println(1) }}\n", i / 2)).unwrap();
    }
    inventory::index_inventory(&mut c, &p).unwrap();
    c.execute_batch("CREATE TABLE after_upgrade(x)").unwrap();
    let before_edits = index_rowid(&c);
    assert_eq!(tsindex::index_project(&mut c, &p).unwrap().parsed, 5001);
    let edits_rebuilt = index_rowid(&c) != before_edits;
    assert_eq!((upgrade_rebuilt, edits_rebuilt), (true, true), "reference indexes rebuilt after (upgrade, mass edits)");
}

#[test]
fn a_stale_depth_stamp_retries_the_file_even_with_an_empty_delta() {
    let _serial = SERIAL.lock().unwrap();
    let home = tempfile::tempdir().unwrap();
    let repo = tempfile::tempdir().unwrap();
    // SAFETY: tests serialize access to the store environment.
    unsafe { std::env::set_var("FOXDB_HOME", home.path()) };
    fs::write(repo.path().join("widget.ts"), "export type Widget = string;\n").unwrap();
    let mut c = db::open_rw().unwrap();
    let p = project::ensure(&c, &project::locate(repo.path())).unwrap();
    inventory::index_inventory(&mut c, &p).unwrap();
    // The previous parser skipped this file and recorded no ts_file row.
    c.execute(
        "INSERT INTO meta(k, v) VALUES ('files:' || ?1, 1), ('tsfiles:' || ?1, 1),
         ('toodeep:' || ?1 || ':widget.ts', '50:29:123')",
        [p.id],
    )
    .unwrap();
    let delta = inventory::Delta { filegen: 1, paths: Vec::new() };
    assert_eq!(tsindex::index_project_with(&mut c, &p, Some(&delta)).unwrap().parsed, 1);
}
