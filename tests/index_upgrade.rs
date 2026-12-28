use foxdb::{db, inventory, project, tsindex};
use rusqlite::Connection;
use std::fs;

fn index_rowid(c: &Connection) -> i64 {
    c.query_row("SELECT rowid FROM sqlite_master WHERE name = 'ts_ref_name'", [], |r| r.get(0)).unwrap()
}

#[test]
fn upgrades_and_mass_edits_rebuild_the_reference_indexes() {
    let home = tempfile::tempdir().unwrap();
    let repo = tempfile::tempdir().unwrap();
    // SAFETY: this is the only test in this binary.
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
