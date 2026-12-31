use rusqlite::Connection;
use std::fs;
use std::path::Path;
use std::process::{Command, Output, Stdio};

fn fox(home: &Path, cwd: &Path, args: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_fox"));
    command.env("FOXDB_HOME", home).env("FOXDB_NO_DAEMON", "1").stdin(Stdio::null()).current_dir(cwd).args(args).output().unwrap()
}

/// The only test in this file, because it sets the home of the whole process.
#[test]
fn a_leftover_project_is_listed_and_loses_only_its_index() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let home = base.join("store");
    // SAFETY: no other thread runs yet.
    unsafe { std::env::set_var("FOXDB_HOME", &home) };
    let ok = |out: Output| {
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap()
    };
    for name in ["here", "plain", "noted"] {
        let root = base.join(name);
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("code.rs"), format!("pub fn {name}_sample() {{}}\n")).unwrap();
        ok(fox(&home, &root, &["index", "--no-global"]));
    }
    ok(fox(&home, &base.join("noted"), &["mem", "note", "The walrus protocol needs two keys", "--kind", "fact"]));
    for name in ["plain", "noted"] {
        fs::remove_dir_all(base.join(name)).unwrap();
    }

    let here = base.join("here");
    let list = ok(fox(&home, &here, &["leftovers"]));
    for row in ["here  ", "(temporary folder, 1 files)", "plain  ", "(folder is gone, 1 files)", "1 notes, digests and handoffs stay"] {
        assert!(list.contains(row), "{row}: {list}");
    }
    for args in [&["leftovers", "remove", "plain"][..], &["leftovers", "remove", "--all"]] {
        let out = fox(&home, &here, args);
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("run it in a terminal"));
    }
    assert_eq!(ok(fox(&home, &here, &["leftovers"])), list, "listing and a refused removal change nothing");

    let c = Connection::open(home.join("fox.db")).unwrap();
    let count = |sql: &str| c.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();
    for l in foxdb::prune::leftovers(&c).unwrap().iter().filter(|l| l.gone) {
        assert!(foxdb::prune::remove_leftover(&c, l.id).unwrap());
    }
    assert_eq!(count("SELECT COUNT(*) FROM project WHERE name = 'plain'"), 0);
    assert_eq!(count("SELECT COUNT(*) FROM project WHERE name = 'noted' AND indexed_at IS NULL"), 1);
    assert_eq!(count("SELECT COUNT(*) FROM node WHERE name IN ('plain_sample', 'noted_sample')"), 0);
    assert_eq!(count("SELECT COUNT(*) FROM node WHERE name = 'here_sample'"), 1);
    let left: Vec<String> = foxdb::prune::leftovers(&c).unwrap().into_iter().map(|l| l.name).collect();
    assert_eq!(left, ["here"], "a project with nothing but notes is not offered again");
    let gone = ok(fox(&home, &here, &["find", "noted_sample"]));
    assert!(!gone.contains("code.rs"), "{gone}");

    fs::create_dir_all(base.join("noted")).unwrap();
    fs::write(base.join("noted/code.rs"), "pub fn noted_sample() {}\n").unwrap();
    let again = fox(&home, &base.join("noted"), &["index", "--no-global"]);
    assert!(String::from_utf8_lossy(&again.stderr).contains("fox mem attach --project noted"), "{again:?}");
    assert_eq!(count("SELECT COUNT(*) FROM node WHERE kind = 'memory' AND stale = 0"), 1);
}
