//! Milestone 6, the precise tier: `fox scip import` reads a SCIP index the user's own build
//! produced, upgrades matching tree-sitter references to precise ones, falls back per file once a
//! file changes, is replaced by a re-import, shows in `fox status`, and lets `fox drift` follow a
//! moved symbol by its SCIP id. The index is built programmatically (no indexer is run).

use foxdb::scip::{self, Document, Index, Occurrence};
use foxdb::{code, db, docref, inventory, project, query, tsindex};
use rusqlite::Connection;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::Mutex;

static SERIAL: Mutex<()> = Mutex::new(());

fn write(root: &Path, rel: &str, body: &str) {
    let p = root.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, body).unwrap();
}

fn home() -> tempfile::TempDir {
    let home = tempfile::tempdir().unwrap();
    // SAFETY: tests touching the environment hold SERIAL.
    unsafe {
        std::env::set_var("FOXDB_HOME", home.path());
        std::env::set_var("FOXDB_CLAUDE_PROJECTS", home.path().join("no-claude"));
        std::env::set_var("FOXDB_NO_DAEMON", "1");
    }
    home
}

fn index(c: &mut Connection, root: &Path) -> project::Project {
    let p = project::ensure(c, &project::locate(root)).unwrap();
    inventory::index_project(c, &p).unwrap();
    tsindex::index_project(c, &p).unwrap();
    project::find(c, &project::locate(root)).unwrap().unwrap()
}

const X: &str = "package a\n\ntype T struct{}\n\nfunc (t *T) Errorf() {}\n\nfunc Helper() {}\n";
const Y: &str = "package a\n\ntype U struct{}\n\nfunc (u *U) Errorf() {}\n";
const Z: &str = "package a\n\nfunc Use(t I) {\n\tt.Errorf()\n\tHelper()\n}\n\n// An alias the index does not follow: the receiver type is unknown.\ntype I = *T\n";

fn sym(desc: &str) -> String {
    format!("scip-go gomod example.com/m v1 `example.com/m/pkg/a`/{desc}")
}

fn occ(line: i64, start: i64, end: i64, symbol: &str, def: bool) -> Occurrence {
    Occurrence { range: vec![line, start, end], symbol: symbol.to_string(), roles: if def { scip::DEFINITION } else { 0 } }
}

/// The index scip-go would write for the repo, with `t.Errorf()` resolved to `target` (T or U),
/// `Errorf` defined in `t_file` for T. Each document embeds the file's text as it is now.
fn go_index(root: &Path, target: &str, t_file: &str, t_line: i64) -> Index {
    let doc = |path: &str, occurrences: Vec<Occurrence>| Document {
        relative_path: path.to_string(),
        occurrences,
        text: fs::read_to_string(root.join(path)).ok(),
        position_encoding: 1,
    };
    Index {
        tool: "scip-go 0.1.10".into(),
        project_root: format!("file://{}", root.display()),
        documents: vec![
            doc(t_file, vec![occ(t_line, 12, 18, &sym("T#Errorf()."), true)]),
            doc("pkg/a/y.go", vec![occ(4, 12, 18, &sym("U#Errorf()."), true)]),
            doc("pkg/a/z.go", vec![occ(3, 3, 9, &sym(&format!("{target}#Errorf().")), false), occ(4, 1, 7, &sym("Helper()."), false)]),
        ],
    }
}

fn save_index(dir: &Path, ix: &Index) -> std::path::PathBuf {
    let f = dir.join("index.scip");
    fs::write(&f, scip::encode(ix)).unwrap();
    f
}

fn errorf_ref(c: &Connection) -> (String, i64) {
    c.query_row(
        "SELECT d.path, r.amb FROM ts_ref r JOIN node d ON d.id = r.dst WHERE r.path = 'pkg/a/z.go' AND r.name = 'Errorf'",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .unwrap()
}

fn callers(p: &project::Project, sym: &str) -> String {
    let ro = db::open_ro().unwrap();
    code::run(&ro, p, sym, &code::CodeOpts { rel: "callers", depth: 1, budget: 800, cursor: 0, fallback: false }).unwrap()
}

#[test]
fn decode_reads_what_encode_wrote_and_descriptors_parse() {
    let ix = Index {
        tool: "rust-analyzer 0.3.2".into(),
        project_root: "file:///w/demo".into(),
        documents: vec![Document {
            relative_path: "src/lib.rs".into(),
            occurrences: vec![
                Occurrence { range: vec![3, 11, 16], symbol: "rust-analyzer cargo demo 0.1.0 util/Greeter#greet().".into(), roles: 1 },
                Occurrence { range: vec![9, 4, 10, 2], symbol: "local 7".into(), roles: 0 },
            ],
            text: Some("fn x() {}\n".into()),
            position_encoding: 1,
        }],
    };
    assert_eq!(scip::decode(&scip::encode(&ix)).unwrap(), ix);
    assert!(scip::decode(&[0x12, 0x40]).is_err(), "truncated input is an error, not a panic");
    assert_eq!(scip::descriptor_names("rust-analyzer cargo demo 0.1.0 util/Greeter#greet()."), ["util", "Greeter", "greet"]);
    assert_eq!(scip::descriptor_names("scip-java maven com.x 1.0 com/x/Repo#load(+1)."), ["com", "x", "Repo", "load"]);
    assert_eq!(
        scip::descriptor_names("scip-go gomod example.com/m v1 `example.com/m/pkg/a`/T#Errorf()."),
        ["example.com/m/pkg/a", "T", "Errorf"]
    );
    assert!(scip::descriptor_names("local 3").is_empty());
}

#[test]
fn import_upgrades_guesses_falls_back_per_file_and_is_replaced_by_a_reimport() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let _h = home();
    let repo = tempfile::tempdir().unwrap();
    let r = repo.path();
    let (x, y, z) = ("pkg/a/x.go", "pkg/a/y.go", "pkg/a/z.go");
    write(r, x, X);
    write(r, y, Y);
    write(r, z, Z);
    let mut c = db::open_rw().unwrap();
    let p = index(&mut c, r);
    // No import yet: no SCIP tables in the store, and `t.Errorf()` is a name guess.
    let tables: i64 = c.query_row("SELECT COUNT(*) FROM sqlite_master WHERE name LIKE 'scip%'", [], |r| r.get(0)).unwrap();
    assert_eq!(tables, 0);
    let (guessed, amb) = errorf_ref(&c);
    assert_eq!(amb, 2);
    let status_before = query::status(&c, Some(&p)).unwrap();
    assert!(!status_before.contains("scip"), "{status_before}");
    // SCIP says the call reaches the definition the name guess did not pick.
    let (want_file, want, other) = if guessed == x { (y, "U", "T") } else { (x, "T", "U") };
    let out_dir = tempfile::tempdir().unwrap();
    let f = save_index(out_dir.path(), &go_index(r, want, x, 4));
    let st = scip::import(&mut c, &p, &f, false).unwrap();
    assert_eq!((st.documents, st.fresh, st.stale, st.outside), (3, 3, 0, 0), "{st:?}");
    assert_eq!((st.definitions, st.references), (2, 2), "{st:?}");
    // The Errorf call is now precise; `Helper` has no SCIP definition, so it keeps its own target.
    assert_eq!((st.precise, st.upgraded), (1, 1), "{st:?}");
    assert_eq!(errorf_ref(&c), (want_file.to_string(), -1));
    let out = callers(&p, &format!("{want}.Errorf"));
    assert!(out.contains("Use c:") && !out.contains("guess"), "{out}");
    assert!(callers(&p, &format!("{other}.Errorf")).contains("0 call sites"));
    let status = query::status(&c, Some(&p)).unwrap();
    assert!(status.contains("scip: scip-go 0.1.10, imported") && status.contains("3 of 3 files fresh"), "{status}");
    // Incremental resolution keeps the precise answer, and matches a full re-resolution.
    tsindex::resolve(&c, p.id).unwrap();
    assert_eq!(errorf_ref(&c), (want_file.to_string(), -1));
    // The calling file changes: its references fall back to tree-sitter until a fresh import.
    write(r, z, &format!("{Z}// edited\n"));
    let p = index(&mut c, r);
    assert_eq!(errorf_ref(&c), (guessed.clone(), 2));
    assert!(query::status(&c, Some(&p)).unwrap().contains("2 of 3 files fresh"));
    // A re-import replaces the previous one (no duplicate rows) and covers the edited file again.
    std::thread::sleep(std::time::Duration::from_millis(20));
    let f = save_index(out_dir.path(), &go_index(r, want, x, 4));
    scip::import(&mut c, &p, &f, false).unwrap();
    assert_eq!(errorf_ref(&c), (want_file.to_string(), -1));
    let occs: i64 = c.query_row("SELECT COUNT(*) FROM scip_occ WHERE project_id = ?1", [p.id], |r| r.get(0)).unwrap();
    assert_eq!(occs, 2);
    // The definition's file changes: references into it fall back too.
    write(r, want_file, &format!("{}// edited\n", if want == "T" { X } else { Y }));
    index(&mut c, r);
    assert_eq!(errorf_ref(&c), (guessed, 2));
}

#[test]
fn files_changed_before_the_import_are_ignored() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let _h = home();
    let repo = tempfile::tempdir().unwrap();
    let r = repo.path();
    write(r, "pkg/a/x.go", X);
    write(r, "pkg/a/y.go", Y);
    let mut c = db::open_rw().unwrap();
    let out_dir = tempfile::tempdir().unwrap();
    let mut ix = go_index(r, "U", "pkg/a/x.go", 4);
    // The index embeds z.go's text as it was when built; the file has changed since.
    ix.documents[2].text = Some(Z.replace("Use", "Old"));
    let f = save_index(out_dir.path(), &ix);
    write(r, "pkg/a/z.go", Z);
    let p = index(&mut c, r);
    let (guessed, _) = errorf_ref(&c);
    let st = scip::import(&mut c, &p, &f, false).unwrap();
    assert_eq!((st.fresh, st.stale, st.precise), (2, 1, 0), "{st:?}");
    assert_eq!(errorf_ref(&c), (guessed, 2));
    // A document outside the project is counted and skipped.
    ix.documents[2].relative_path = "../elsewhere/z.go".into();
    let f = save_index(out_dir.path(), &ix);
    assert_eq!(scip::import(&mut c, &p, &f, false).unwrap().outside, 1);
    // Not a SCIP file: an error, nothing written.
    fs::write(out_dir.path().join("bad.scip"), b"\xff\xff\xff").unwrap();
    assert!(scip::import(&mut c, &p, &out_dir.path().join("bad.scip"), false).is_err());
}

/// rust-analyzer, scip-java, scip-python, scip-typescript and scip-go leave the document text out
/// by default. Such an index proves nothing about the file it read: one written after an edit it
/// did not see (a build still running, a copied CI artifact, a touched file) must not turn a
/// tree-sitter guess into a wrong "precise" answer. Without text, documents are unverified and
/// ignored unless the user opts in to trusting modification times.
#[test]
fn documents_without_text_are_not_trusted_unless_opted_in() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let _h = home();
    let repo = tempfile::tempdir().unwrap();
    let r = repo.path();
    write(r, "pkg/a/x.go", X);
    write(r, "pkg/a/y.go", Y);
    // z.go now calls U.Errorf, but the index (written afterwards) still says T.Errorf.
    let z_now = Z.replace("t *T", "u *U").replace("t.Errorf", "u.Errorf");
    write(r, "pkg/a/z.go", &z_now);
    let mut c = db::open_rw().unwrap();
    let p = index(&mut c, r);
    let before = errorf_ref(&c);
    let mut ix = go_index(r, "T", "pkg/a/x.go", 4);
    for d in &mut ix.documents {
        d.text = None;
    }
    std::thread::sleep(std::time::Duration::from_millis(20));
    let out_dir = tempfile::tempdir().unwrap();
    let f = save_index(out_dir.path(), &ix);
    let st = scip::import(&mut c, &p, &f, false).unwrap();
    assert_eq!((st.fresh, st.stale, st.unverified, st.precise), (0, 0, 3, 0), "{st:?}");
    assert_eq!(errorf_ref(&c), before, "an unverifiable document keeps the tree-sitter answer");
    let status = query::status(&c, Some(&p)).unwrap();
    assert!(status.contains("0 of 3 files fresh"), "{status}");
    // Opting in trusts files not modified after the index file (the documented risk).
    let st = scip::import(&mut c, &p, &f, true).unwrap();
    assert_eq!((st.fresh, st.unverified, st.precise), (3, 0, 1), "{st:?}");
    // A file modified after the index file stays stale even when opted in.
    std::thread::sleep(std::time::Duration::from_millis(20));
    write(r, "pkg/a/z.go", &format!("{z_now}// edited\n"));
    let p = index(&mut c, r);
    let st = scip::import(&mut c, &p, &f, true).unwrap();
    assert_eq!((st.fresh, st.stale, st.precise), (2, 1, 0), "{st:?}");
    assert_eq!(errorf_ref(&c), before);
}

fn git(root: &Path, args: &[&str]) {
    let ok = Command::new("git")
        .args(args)
        .current_dir(root)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@t")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@t")
        .env("GIT_AUTHOR_DATE", "2020-01-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2020-01-01T00:00:00Z")
        .output()
        .unwrap()
        .status
        .success();
    assert!(ok, "git {args:?}");
}

#[test]
fn drift_follows_a_moved_symbol_by_its_scip_id() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let _h = home();
    let repo = tempfile::tempdir().unwrap();
    let r = repo.path();
    write(r, "pkg/a/x.go", X);
    write(r, "pkg/a/y.go", Y);
    write(r, "pkg/a/z.go", Z);
    write(r, "docs/design.md", "# Design\n\nErrors go through `T.Errorf`.\n");
    git(r, &["init", "-q"]);
    git(r, &["add", "."]);
    git(r, &["commit", "-q", "-m", "doc"]);
    let mut c = db::open_rw().unwrap();
    let p = index(&mut c, r);
    let out_dir = tempfile::tempdir().unwrap();
    scip::import(&mut c, &p, &save_index(out_dir.path(), &go_index(r, "T", "pkg/a/x.go", 4)), false).unwrap();
    // T.Errorf moves to its own file.
    write(r, "pkg/a/x.go", "package a\n\ntype T struct{}\n\nfunc Helper() {}\n");
    write(r, "pkg/a/w.go", "package a\n\nfunc (t *T) Errorf() {}\n");
    git(r, &["add", "."]);
    git(r, &["commit", "-q", "-m", "move"]);
    let p = index(&mut c, r);
    let before = docref::drift(&c, &p, "docs/design.md").unwrap();
    assert!(before.contains("1 changed, 0 moved"), "without a fresh import it reads as an edit: {before}");
    std::thread::sleep(std::time::Duration::from_millis(20));
    scip::import(&mut c, &p, &save_index(out_dir.path(), &go_index(r, "T", "pkg/a/w.go", 2)), false).unwrap();
    let after = docref::drift(&c, &p, "docs/design.md").unwrap();
    assert!(after.contains("0 changed, 1 moved"), "{after}");
    assert!(after.contains("moved    `T.Errorf` -> pkg/a/w.go:3 from pkg/a/x.go (SCIP scip-go"), "{after}");
}

/// A protobuf length-delimited field and a varint field, for occurrences `encode` cannot write.
fn pb_bytes(out: &mut Vec<u8>, field: u64, b: &[u8]) {
    pb_varint(out, field << 3 | 2);
    pb_varint(out, b.len() as u64);
    out.extend_from_slice(b);
}

fn pb_varint(out: &mut Vec<u8>, mut v: u64) {
    loop {
        let b = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            out.push(b);
            return;
        }
        out.push(b | 0x80);
    }
}

fn pb_ints(out: &mut Vec<u8>, fields: &[(u64, u64)]) {
    for &(f, v) in fields {
        pb_varint(out, f << 3);
        pb_varint(out, v);
    }
}

#[test]
fn typed_ranges_decode_single_and_multi_line() {
    // Occurrence.single_line_range (8) {line, start_character, end_character} and
    // Occurrence.multi_line_range (9) {start_line, start_character, end_line, end_character};
    // zero fields are left out, as protobuf writers do.
    let mut single = vec![];
    pb_ints(&mut single, &[(1, 4), (3, 9)]);
    let mut multi = vec![];
    pb_ints(&mut multi, &[(1, 2), (2, 1), (3, 5), (4, 7)]);
    let mut doc = vec![];
    pb_bytes(&mut doc, 1, b"a.go");
    for (field, range) in [(8, &single), (9, &multi)] {
        let mut occ = vec![];
        pb_bytes(&mut occ, 2, b"local 1");
        pb_bytes(&mut occ, field, range);
        pb_bytes(&mut doc, 2, &occ);
    }
    let mut ix = vec![];
    pb_bytes(&mut ix, 2, &doc);
    let got = scip::decode(&ix).unwrap();
    let ranges: Vec<Vec<i64>> = got.documents[0].occurrences.iter().map(|o| o.range.clone()).collect();
    assert_eq!(ranges, [vec![4, 0, 9], vec![2, 1, 5, 7]]);
}

#[test]
fn a_scip_go_index_with_typed_ranges_imports() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let _h = home();
    let fx = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/scip");
    let bytes = fs::read(fx.join("shapes-scip-go-0.2.9.scip")).unwrap();
    let ix = scip::decode(&bytes).unwrap();
    assert!(ix.tool.starts_with("scip-go 0.2.9"), "{}", ix.tool);
    let occs: Vec<&Occurrence> = ix.documents.iter().flat_map(|d| &d.occurrences).collect();
    assert!(!occs.is_empty() && occs.iter().all(|o| o.range.len() >= 3), "every occurrence has a range");
    let total = occs.iter().find(|o| o.symbol.ends_with("/Total().") && o.roles & scip::DEFINITION != 0).unwrap();
    assert_eq!(total.range, [14, 5, 10]);
    // End to end: the index (no embedded text, written after the file) upgrades references.
    let repo = tempfile::tempdir().unwrap();
    let r = repo.path();
    write(r, "go.mod", "module example.com/shapes\n\ngo 1.21\n");
    write(r, "shapes.go", &fs::read_to_string(fx.join("shapes.go")).unwrap());
    let mut c = db::open_rw().unwrap();
    let p = index(&mut c, r);
    std::thread::sleep(std::time::Duration::from_millis(20));
    let out_dir = tempfile::tempdir().unwrap();
    let f = out_dir.path().join("index.scip");
    fs::write(&f, &bytes).unwrap();
    let st = scip::import(&mut c, &p, &f, true).unwrap();
    assert_eq!(st.fresh, 1, "{st:?}");
    assert!(st.definitions > 0 && st.precise > 0, "{st:?}");
}

#[test]
fn go_scip_impact_requires_a_compatible_interface_method() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let _h = home();
    let repo = tempfile::tempdir().unwrap();
    let r = repo.path();
    let fx = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/scip");
    write(r, "go.mod", "module example.com/shapes\n\ngo 1.21\n");
    write(r, "shapes.go", &fs::read_to_string(fx.join("shapes.go")).unwrap());
    write(r, "fake.go", "package shapes\ntype Fake struct{}\nfunc (Fake) Area() string { return \"\" }\n");
    let mut c = db::open_rw().unwrap();
    let p = index(&mut c, r);
    let scip = r.join("shapes.scip");
    fs::copy(fx.join("shapes-scip-go-0.2.9.scip"), &scip).unwrap();
    // A copy can preserve the fixture's old mtime. Exercise both sides of the
    // freshness check explicitly, independent of the filesystem clock resolution.
    let built = fs::metadata(r.join("shapes.go")).unwrap().modified().unwrap();
    let file = fs::File::options().write(true).open(&scip).unwrap();
    file.set_modified(built).unwrap();
    let st = scip::import(&mut c, &p, &scip, true).unwrap();
    assert_eq!(st.fresh, 0, "{st:?}");
    file.set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(2)).unwrap();
    let st = scip::import(&mut c, &p, &scip, true).unwrap();
    assert_eq!(st.fresh, 1, "{st:?}");

    for (target, expected) in [
        ("Total", &[("useTotal", true)][..]),
        ("Square.Area", &[("Total", true), ("useTotal", true)][..]),
        ("Fake.Area", &[("Total", false), ("useTotal", false)][..]),
        ("Shape.Area", &[("Square.Area", true), ("Fake.Area", false)][..]),
    ] {
        assert_go_impact(r, target, expected);
    }
}

fn assert_go_impact(root: &Path, target: &str, expected: &[(&str, bool)]) {
    let report = |json: bool| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_fox"));
        cmd.current_dir(root).args(["code", target, "--rel", "impact", "--depth", "2"]).env("FOXDB_NO_REFRESH", "1");
        if json {
            cmd.arg("--json");
        }
        let output = cmd.output().unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        String::from_utf8(output.stdout).unwrap()
    };
    let text = report(false);
    let json = report(true);
    let graph: serde_json::Value = serde_json::from_str(&json).unwrap();
    let mut actual = Vec::new();
    let mut want = Vec::new();
    for &(name, certain) in expected {
        let row = text.lines().find(|row| row.split_whitespace().nth(1) == Some(name)).unwrap_or_else(|| panic!("{text}"));
        let edges = graph["edges"].as_array().unwrap();
        let edge = edges.iter().find(|edge| edge["name"] == name).unwrap_or_else(|| panic!("{json}"));
        let certainty = if certain { "certain" } else { "guessed" };
        actual.push((name, !row.contains(" guess"), edge["certainty"].as_str().unwrap()));
        want.push((name, certain, certainty));
    }
    assert_eq!(actual, want, "{text}");
}

#[test]
fn go_impact_distinguishes_channel_syntax_from_a_named_type() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let _h = home();
    let repo = tempfile::tempdir().unwrap();
    let r = repo.path();
    write(r, "go.mod", "module example.com/streams\n\ngo 1.21\n");
    write(
        r,
        "streams.go",
        "package streams\ntype Stream interface { Read() chan int }\ntype Channel struct{}\nfunc (Channel) Read() chan int { return nil }\ntype chanint int\ntype Named struct{}\nfunc (Named) Read() chanint { return 1 }\n",
    );
    let mut c = db::open_rw().unwrap();
    index(&mut c, r);
    assert_go_impact(r, "Stream.Read", &[("Channel.Read", true), ("Named.Read", false)]);
}

#[test]
fn go_impact_requires_fresh_proven_interface_embeddings() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let _h = home();
    let repo = tempfile::tempdir().unwrap();
    let r = repo.path();
    write(r, "go.mod", "module example.com/shapes\n\ngo 1.21\n");
    write(
        r,
        "shapes.go",
        "package shapes\ntype Shape interface { Area() int; Intermediate }\ntype Square struct{}\nfunc (Square) Area() int { return 1 }\n",
    );
    write(r, "embed.go", "package shapes\ntype Base interface{}\ntype Intermediate interface { Base }\n");
    let mut c = db::open_rw().unwrap();
    index(&mut c, r);
    assert_go_impact(r, "Shape.Area", &[("Square.Area", true)]);
    assert_eq!(c.execute("UPDATE ts_ref SET amb = 1 WHERE kind = 'impl' AND name = 'Base'", []).unwrap(), 1);
    assert_go_impact(r, "Shape.Area", &[("Square.Area", false)]);
    assert_eq!(c.execute("UPDATE ts_ref SET amb = 0 WHERE kind = 'impl' AND name = 'Base'", []).unwrap(), 1);
    write(r, "embed.go", "package shapes\ntype Base interface{}\ntype Intermediate interface { Base; Perimeter() int }\n");
    assert_go_impact(r, "Shape.Area", &[("Square.Area", false)]);
}

#[test]
fn go_impact_treats_type_set_constraints_as_guessed() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let _h = home();
    let repo = tempfile::tempdir().unwrap();
    let r = repo.path();
    write(r, "go.mod", "module example.com/certainty\n\ngo 1.21\n");
    write(
        r,
        "types.go",
        "package certainty\ntype Constraint interface { ~int; Calculate() string }\ntype Inherited interface { Constraint; Other() }\ntype Union interface { int | string; Calculate() string }\ntype Named int\ntype Exact interface { Named; Calculate() string }\ntype Methods interface { Calculate() string }\ntype T struct{}\nfunc (T) Calculate() string { return \"\" }\nfunc (T) Other() {}\n",
    );
    let mut c = db::open_rw().unwrap();
    index(&mut c, r);
    assert_go_impact(r, "Constraint.Calculate", &[("T.Calculate", false)]);
    assert_go_impact(r, "Inherited.Other", &[("T.Other", false)]);
    assert_go_impact(r, "Union.Calculate", &[("T.Calculate", false)]);
    assert_go_impact(r, "Exact.Calculate", &[("T.Calculate", false)]);
    assert_go_impact(r, "Methods.Calculate", &[("T.Calculate", true)]);
}

#[test]
fn go_impact_requires_a_shared_build_configuration() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let _h = home();
    let repo = tempfile::tempdir().unwrap();
    let r = repo.path();
    write(r, "go.mod", "module example.com/certainty\n\ngo 1.21\n");
    write(
        r,
        "types.go",
        "package certainty\ntype I interface { A(); B() }\ntype T struct{}\ntype U struct{}\ntype V struct{}\ntype W struct{}\ntype X struct{}\ntype Y struct{}\ntype Z struct{}\ntype Escaped struct{}\n",
    );
    write(r, "a_linux.go", "package certainty\nfunc (T) A() {}\nfunc (U) A() {}\nfunc (V) A() {}\nfunc (Z) A() {}\n");
    write(r, "b_windows.go", "package certainty\nfunc (T) B() {}\n");
    write(r, "tagged.go", "//go:build (linux || darwin) && !cgo\n\npackage certainty\nfunc (U) B() {}\n");
    write(r, "excluded.go", "//go:build !linux\n\npackage certainty\nfunc (V) B() {}\n");
    write(r, "x_linux_amd64.go", "package certainty\nfunc (W) A() {}\nfunc (X) A() {}\n");
    write(r, "y_arm64.go", "package certainty\nfunc (W) B() {}\n");
    write(r, "y_amd64.go", "//go:build !(!linux) && (foo || bar || goexperiment.future)\n\npackage certainty\nfunc (X) B() {}\n");
    write(r, "a_js_wasm.go", "package certainty\nfunc (Y) A() {}\nfunc (Escaped) A() {}\n");
    write(r, "b_invalid.go", "//go:build ! !linux\n\npackage certainty\nfunc (Z) B() {}\n");
    write(r, "b_escaped.go", "package certainty\nimport \"\\x43\"\nfunc (Escaped) B() {}\n");
    write(r, "b_cgo.go", "//go:build cgo\n\npackage certainty\nfunc (Y) B() {}\n");
    let mut c = db::open_rw().unwrap();
    index(&mut c, r);
    assert_go_impact(
        r,
        "I.A",
        &[
            ("T.A", false),
            ("U.A", true),
            ("V.A", false),
            ("W.A", false),
            ("X.A", true),
            ("Y.A", false),
            ("Z.A", false),
            ("Escaped.A", false),
        ],
    );
}

#[test]
fn go_impact_recognizes_valid_release_and_legacy_constraints() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let _h = home();
    let repo = tempfile::tempdir().unwrap();
    let r = repo.path();
    write(r, "go.mod", "module example.com/certainty\n\ngo 1.21\n\ntoolchain go1.21.0\n");
    write(r, "types_linux.go", "package certainty\ntype I interface { M() }\n");
    let cases = [
        ("InvalidSpace", "//go:build linux\u{a0}&& amd64", false),
        ("Release", "//go:build go1.21", true),
        ("Older", "//go:build go1.20", true),
        ("Future", "//go:build go1.22", false),
        ("BeforeFuture", "//go:build !go1.22", true),
        ("Legacy", "// +build linux", true),
        ("Unicode", "//go:build\u{a0}linux && 世界\u{a0}", true),
        ("Unicode17", "//go:build linux && \u{1e6c0}", true),
        ("ModernWins", "//go:build linux\n// +build windows", true),
        ("LegacyDoc", "// +build windows", true),
        ("LegacyAnd", "// +build linux darwin\n// +build !linux", false),
    ];
    for (name, directive, _) in cases {
        let separator = if name == "LegacyDoc" { "\n" } else { "\n\n" };
        write(
            r,
            &format!("{}.go", name.to_lowercase()),
            &format!("{directive}{separator}package certainty\ntype {name} struct{{}}\nfunc ({name}) M() {{}}\nvar _ I = {name}{{}}\n"),
        );
    }
    let mut c = db::open_rw().unwrap();
    index(&mut c, r);
    let expected: Vec<_> = cases.map(|(name, _, certain)| (format!("{name}.M"), certain)).into_iter().collect();
    let expected: Vec<_> = expected.iter().map(|(name, certain)| (name.as_str(), *certain)).collect();
    assert_go_impact(r, "I.M", &expected);
}

#[test]
fn go_impact_resolves_release_tags_from_the_active_toolchain_directive() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let _h = home();
    let workspace = tempfile::tempdir().unwrap();
    let r = &workspace.path().join("repo");
    std::fs::create_dir(r).unwrap();
    let module = "module example.com/certainty\n\ngo 1.21\n";
    let work = "go 1.22\n\nuse ./repo\n";
    write(r, "go.mod", module);
    write(workspace.path(), "go.work", work);
    write(r, "types_linux.go", "package certainty\ntype I interface { M() }\n");
    let cases = [
        ("Release", "//go:build go1.22".to_owned()),
        ("BeforeRelease", "//go:build !go1.22".to_owned()),
        ("ReleaseOrLinux", "//go:build linux || go1.22".to_owned()),
        ("FutureMajorOrLinux", "//go:build linux || go2.0".to_owned()),
        ("LegacyBad", "// +build linux !".to_owned()),
        ("LegacyLong", format!("// +build {}", vec!["windows"; 102].join(","))),
    ];
    for (name, directive) in cases {
        write(
            r,
            &format!("{}.go", name.to_lowercase()),
            &format!("{directive}\n\npackage certainty\ntype {name} struct{{}}\nfunc ({name}) M() {{}}\n"),
        );
    }
    let mut c = db::open_rw().unwrap();
    index(&mut c, r);
    let assert_edges = |release, before_release, release_or_linux| {
        assert_go_impact(
            r,
            "I.M",
            &[
                ("Release.M", release),
                ("BeforeRelease.M", before_release),
                ("ReleaseOrLinux.M", release_or_linux),
                ("FutureMajorOrLinux.M", release_or_linux),
                ("LegacyBad.M", false),
                ("LegacyLong.M", false),
            ],
        );
    };
    assert_edges(false, false, false);

    write(r, "go.mod", &format!("{module}toolchain go1.21.0\n"));
    assert_edges(false, false, false);

    write(workspace.path(), "go.work", &format!("{work}toolchain go1.22.0\n"));
    assert_edges(true, false, true);

    for directive in [
        "toolchain default",
        "toolchain go1.22",
        "toolchain go1.21.0",
        "toolchain go1.22.0 extra",
        "toolchain go1.22.0\ntoolchain go1.22.1",
        "use (\n  toolchain go1.22.0\n)",
        "use(\n  toolchain go1.22.0\n)",
    ] {
        write(workspace.path(), "go.work", &format!("{work}{directive}\n"));
        assert_edges(false, false, false);
    }

    std::fs::remove_file(workspace.path().join("go.work")).unwrap();
    assert_edges(false, true, true);
}

const SHAPE: &str = "export interface Shape {\n  area(): number;\n}\n";
const SQ: &str = "import { Shape } from \"./i\";\nexport class Sq implements Shape {\n  area() { return 1; }\n}\n";
const TOTAL: &str = "import { Shape } from \"./i\";\nexport function total(x: Shape) {\n  return x.area();\n}\n";

#[test]
fn precise_implements_rows_still_link_implementations() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let _h = home();
    let repo = tempfile::tempdir().unwrap();
    let r = repo.path();
    write(r, "i.ts", SHAPE);
    write(r, "s.ts", SQ);
    write(r, "u.ts", TOTAL);
    let mut c = db::open_rw().unwrap();
    let p = index(&mut c, r);
    let ts = |d: &str| format!("scip-typescript npm demo 1.0.0 {d}");
    let doc = |path: &str, occurrences: Vec<Occurrence>| Document {
        relative_path: path.to_string(),
        occurrences,
        text: fs::read_to_string(r.join(path)).ok(),
        position_encoding: 1,
    };
    let ix = Index {
        tool: "scip-typescript 0.3.15".into(),
        project_root: format!("file://{}", r.display()),
        documents: vec![
            doc("i.ts", vec![occ(0, 17, 22, &ts("`i.ts`/Shape#"), true), occ(1, 2, 6, &ts("`i.ts`/Shape#area()."), true)]),
            doc(
                "s.ts",
                vec![
                    occ(0, 9, 14, &ts("`i.ts`/Shape#"), false),
                    occ(1, 13, 15, &ts("`s.ts`/Sq#"), true),
                    occ(1, 27, 32, &ts("`i.ts`/Shape#"), false),
                    occ(2, 2, 6, &ts("`s.ts`/Sq#area()."), true),
                ],
            ),
            doc("u.ts", vec![occ(0, 9, 14, &ts("`i.ts`/Shape#"), false), occ(2, 11, 15, &ts("`i.ts`/Shape#area()."), false)]),
        ],
    };
    let out_dir = tempfile::tempdir().unwrap();
    let f = save_index(out_dir.path(), &ix);
    let st = scip::import(&mut c, &p, &f, false).unwrap();
    assert!(st.precise > 0, "{st:?}");
    let amb: i64 = c
        .query_row("SELECT amb FROM ts_ref WHERE path = 's.ts' AND name = 'Shape' AND line = 2 AND kind != 'import'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(amb, -1, "the implements row is precise");
    // Impact of the interface method reaches the implementation through that row.
    let ro = db::open_ro().unwrap();
    let opts = code::CodeOpts { rel: "impact", depth: 2, budget: 2000, cursor: 0, fallback: false };
    let after = code::run(&ro, &p, "Shape.area", &opts).unwrap();
    assert!(after.contains("Sq.area"), "a precise implements row still links Sq to Shape:\n{after}");
}

const BASE: &str = "export class B {\n  m() { return 1; }\n}\n";
const SUB: &str = "import { B } from \"./b\";\nexport class D extends B {\n  m() { return 2; }\n}\n";
const USE: &str = "import { B } from \"./b\";\nexport function f(x: B) {\n  return x.m();\n}\n";

#[test]
fn ts_callers_with_scip_still_report_possible_dispatch_through_an_overridden_method() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let _h = home();
    let repo = tempfile::tempdir().unwrap();
    let r = repo.path();
    write(r, "b.ts", BASE);
    write(r, "d.ts", SUB);
    write(r, "u.ts", USE);
    let mut c = db::open_rw().unwrap();
    let p = index(&mut c, r);
    let ts = |d: &str| format!("scip-typescript npm demo 1.0.0 {d}");
    let doc = |path: &str, occurrences: Vec<Occurrence>| Document {
        relative_path: path.to_string(),
        occurrences,
        text: fs::read_to_string(r.join(path)).ok(),
        position_encoding: 1,
    };
    let ix = Index {
        tool: "scip-typescript 0.3.15".into(),
        project_root: format!("file://{}", r.display()),
        documents: vec![
            doc("b.ts", vec![occ(0, 13, 14, &ts("`b.ts`/B#"), true), occ(1, 2, 3, &ts("`b.ts`/B#m()."), true)]),
            doc(
                "d.ts",
                vec![
                    occ(0, 9, 10, &ts("`b.ts`/B#"), false),
                    occ(1, 13, 14, &ts("`d.ts`/D#"), true),
                    occ(1, 23, 24, &ts("`b.ts`/B#"), false),
                    occ(2, 2, 3, &ts("`d.ts`/D#m()."), true),
                ],
            ),
            doc("u.ts", vec![occ(0, 9, 10, &ts("`b.ts`/B#"), false), occ(2, 11, 12, &ts("`b.ts`/B#m()."), false)]),
        ],
    };
    let out_dir = tempfile::tempdir().unwrap();
    let f = save_index(out_dir.path(), &ix);
    scip::import(&mut c, &p, &f, false).unwrap();
    let amb: i64 = c.query_row("SELECT amb FROM ts_ref WHERE path = 'u.ts' AND name = 'm' AND kind = 'call'", [], |r| r.get(0)).unwrap();
    assert_eq!(amb, 1, "the SCIP line/name match is a hint");
    let out = callers(&p, "B.m");
    assert!(out.contains("1 guessed by name, likely") && out.contains(":3 f"), "{out}");
    // `x.m()` may run D.m: the answer for D.m must not be a silent 0.
    let out = callers(&p, "D.m");
    assert!(out.contains("may be incomplete") && out.contains("u.ts"), "{out}");
}

#[test]
fn scip_call_into_typescript_from_go_is_a_hint() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let _h = home();
    let repo = tempfile::tempdir().unwrap();
    let r = repo.path();
    let ts = "export function Bridge() {}\n";
    let go = "package demo\n\nfunc Use() { Bridge() }\n";
    write(r, "bridge.ts", ts);
    write(r, "use.go", go);
    let mut c = db::open_rw().unwrap();
    let p = index(&mut c, r);
    let symbol = "scip-typescript npm demo 1.0.0 `bridge.ts`/Bridge().";
    let ix = Index {
        tool: "test-indexer".into(),
        project_root: format!("file://{}", r.display()),
        documents: vec![
            Document {
                relative_path: "bridge.ts".into(),
                occurrences: vec![occ(0, 16, 22, symbol, true)],
                text: Some(ts.into()),
                position_encoding: 1,
            },
            Document {
                relative_path: "use.go".into(),
                occurrences: vec![occ(2, 13, 19, symbol, false)],
                text: Some(go.into()),
                position_encoding: 1,
            },
        ],
    };
    let out_dir = tempfile::tempdir().unwrap();
    let f = save_index(out_dir.path(), &ix);
    scip::import(&mut c, &p, &f, false).unwrap();

    let out = callers(&p, "Bridge");
    assert!(out.contains("1 guessed by name, likely") && out.contains("use.go"), "{out}");

    c.execute("UPDATE ts_ref SET amb = -1 WHERE path = 'use.go' AND name = 'Bridge' AND kind = 'call'", []).unwrap();
    c.pragma_update(None, "user_version", 32).unwrap();
    drop(c);
    let _c = db::open_rw().unwrap();
    let out = callers(&p, "Bridge");
    assert!(out.contains("1 guessed from a stale index, likely") && out.contains("use.go"), "{out}");
    assert!(out.contains("the index is stale") && out.contains("guess (stale index)"), "{out}");
}

#[test]
fn rust_trait_implementors_oracle() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let _home = home();
    let repo = tempfile::tempdir().unwrap();
    let root = repo.path();
    let lib = include_str!("fixtures/rust-traits/src/lib.rs");
    let external = include_str!("fixtures/rust-traits/src/external.rs");
    write(root, "Cargo.toml", include_str!("fixtures/rust-traits/Cargo.toml"));
    write(root, "src/lib.rs", lib);
    write(root, "src/external.rs", external);
    let mut c = db::open_rw().unwrap();
    let p = index(&mut c, root);
    let run = |c: &Connection, target, rel| {
        code::run(c, &p, target, &code::CodeOpts { rel, depth: 2, budget: 2000, cursor: 0, fallback: false }).unwrap()
    };
    let has = |out: &str, text: &str, certainty| out.lines().any(|l| l.contains(text) && l.ends_with(certainty));
    let left = run(&c, "left::Speak", "implementors");
    let right = run(&c, "right.Speak", "implementors");
    assert!(has(&left, "for First", "certain") && has(&left, "for Fourth", "certain"), "{left}");
    assert!(has(&right, "for Second", "certain"), "{right}");
    assert!(has(&left, "for Third", "guess") && has(&right, "for Third", "guess"), "{left}\n{right}");
    assert!(!left.contains("for Second"), "{left}");
    assert!(!right.contains("for First") && !right.contains("for Fourth"), "{right}");
    assert!(run(&c, "Speak", "implementors").contains("2 Rust traits match"));

    let impact = run(&c, "left.Speak.speak", "impact");
    assert!(impact.lines().any(|l| l.contains("First.speak") && l.contains("implements left.Speak.speak")), "{impact}");
    assert!(impact.lines().any(|l| l.contains("Fourth.speak") && l.contains("implements left.Speak.speak")), "{impact}");
    assert_eq!(impact.lines().filter(|l| l.contains("First.speak") && l.contains("implements")).count(), 1, "{impact}");
    assert!(!impact.lines().any(|l| l.contains("Second.speak") && l.contains("implements")), "{impact}");

    // Trait token ranges from rust-analyzer scip on the fixture, with the source embedded.
    let symbol = |side| format!("rust-analyzer cargo trait-oracle 0.1.0 {side}/Speak#");
    let item = |range, side, roles| Occurrence { range, symbol: symbol(side), roles };
    let ix = Index {
        tool: "rust-analyzer 1.95.0".into(),
        project_root: String::new(),
        documents: vec![
            Document {
                relative_path: "src/lib.rs".into(),
                text: Some(lib.into()),
                position_encoding: 1,
                occurrences: vec![
                    item(vec![1, 14, 19], "left", scip::DEFINITION),
                    item(vec![6, 14, 19], "right", scip::DEFINITION),
                    item(vec![13, 18, 23], "left", 0),
                    item(vec![16, 19, 24], "right", 0),
                    item(vec![19, 17, 22], "left", 0),
                    item(vec![19, 26, 31], "left", 0),
                    item(vec![20, 5, 10], "left", 0),
                ],
            },
            Document {
                relative_path: "src/external.rs".into(),
                text: Some(external.into()),
                position_encoding: 1,
                occurrences: vec![item(vec![2, 18, 23], "left", 0)],
            },
        ],
    };
    let indexes = tempfile::tempdir().unwrap();
    let oracle = save_index(indexes.path(), &ix);
    scip::import(&mut c, &p, &oracle, false).unwrap();
    let left = run(&c, "left.Speak", "implementors");
    let right = run(&c, "right.Speak", "implementors");
    assert_eq!(left.lines().filter(|l| l.ends_with("certain")).count(), 3, "{left}");
    assert!(has(&left, "for Third", "certain") && !right.contains("for Third"), "{left}\n{right}");
    let impact = run(&c, "left.Speak.speak", "impact");
    assert!(impact.lines().any(|l| l.contains("Third.speak") && l.contains("implements") && !l.contains("guess")), "{impact}");

    let mut unverified = ix.clone();
    unverified.documents[1].text = None;
    let partial = tempfile::tempdir().unwrap();
    scip::import(&mut c, &p, &save_index(partial.path(), &unverified), false).unwrap();
    let left = run(&c, "left.Speak", "implementors");
    assert!(has(&left, "for Third", "guess"), "{left}");
    scip::import(&mut c, &p, &oracle, false).unwrap();

    write(root, "src/external.rs", &external.replace("super::left", "crate::right"));
    index(&mut c, root);
    let left = run(&c, "left.Speak", "implementors");
    let right = run(&c, "right.Speak", "implementors");
    assert!(has(&left, "for Third", "guess") && !left.contains("for Fourth"), "{left}");
    assert!(has(&right, "for Fourth", "certain"), "{right}");

    let _rebuilt_home = home();
    let mut rebuilt = db::open_rw().unwrap();
    index(&mut rebuilt, root);
    scip::import(&mut rebuilt, &p, &oracle, false).unwrap();
    for (target, incremental) in [("left.Speak", left), ("right.Speak", right)] {
        let full = run(&rebuilt, target, "implementors");
        assert_eq!(incremental.lines().skip(1).collect::<Vec<_>>(), full.lines().skip(1).collect::<Vec<_>>());
    }
    let methods = |out: String| {
        out.lines()
            .filter(|l| l.contains(" implements "))
            .map(|l| l.split_whitespace().filter(|part| !part.starts_with("c:")).collect::<Vec<_>>().join(" "))
            .collect::<std::collections::BTreeSet<_>>()
    };
    for target in ["left.Speak.speak", "right.Speak.speak"] {
        assert_eq!(methods(run(&c, target, "impact")), methods(run(&rebuilt, target, "impact")));
    }
}

#[test]
fn rust_trait_paths_preserve_case_and_impl_offsets() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let _home = home();
    let repo = tempfile::tempdir().unwrap();
    let root = repo.path();
    write(root, "Cargo.toml", include_str!("fixtures/rust-traits/Cargo.toml"));
    write(
        root,
        "src/lib.rs",
        concat!(
            "mod nested { pub trait Speak { fn run(&self); } } trait Speak { fn run(&self); }\n",
            "trait SPEAK {}\n",
            "impl crate::Speak for u8 { fn run(&self) {} } impl nested::Speak for u8 { fn run(&self) {} }\n",
        ),
    );
    let mut c = db::open_rw().unwrap();
    let p = index(&mut c, root);
    let run = |c: &Connection, target, rel| {
        code::run(c, &p, target, &code::CodeOpts { rel, depth: 1, budget: 1000, cursor: 0, fallback: false }).unwrap()
    };
    let root_trait = run(&c, "crate::Speak", "implementors");
    assert_eq!(root_trait.lines().filter(|l| l.ends_with("certain")).count(), 1, "{root_trait}");
    assert!(root_trait.contains("impl crate::Speak for u8"), "{root_trait}");
    assert!(!root_trait.contains("impl nested::Speak for u8"), "{root_trait}");
    let nested = run(&c, "nested::Speak", "implementors");
    assert!(nested.contains("impl nested::Speak for u8") && nested.contains("certain"), "{nested}");
    let impact = run(&c, "nested.Speak.run", "impact");
    assert_eq!(impact.lines().filter(|l| l.contains("implements nested.Speak.run")).count(), 1, "{impact}");
    let impact = run(&c, "crate::Speak::run", "impact");
    assert_eq!(impact.lines().filter(|l| l.contains("implements Speak.run")).count(), 1, "{impact}");
    assert!(!impact.contains("implements nested.Speak.run"), "{impact}");

    // lib.rs is both a crate root and a module in the binary, with different crate::Speak bindings.
    write(root, "src/lib.rs", "pub trait Speak {} pub struct Shared; impl crate::Speak for Shared {}\n");
    write(root, "src/main.rs", concat!("#[path = \"lib.rs\"] mod shared;\n", "pub trait Speak {}\n", "fn main() {}\n",));
    index(&mut c, root);
    let output = run(&c, "lib.Speak", "implementors");
    assert!(output.lines().any(|l| l.contains("for Shared") && l.ends_with("guess")), "{output}");

    for main in ["share!(); fn main() {}", "fn main() { share!(); }"] {
        write(
            root,
            "src/main.rs",
            &format!("macro_rules! share {{ () => {{ #[path = \"lib.rs\"] mod shared; }} }}\npub trait Speak {{}}\n{main}\n"),
        );
        index(&mut c, root);
        let output = run(&c, "lib.Speak", "implementors");
        assert!(output.lines().any(|l| l.contains("for Shared") && l.ends_with("guess")), "{output}");
    }

    fs::remove_file(root.join("src/main.rs")).unwrap();
    write(root, "src/lib.rs", "pub trait Speak {} mod bin { pub mod shared; }\n");
    write(root, "src/bin/shared.rs", "pub trait Speak {} struct Shared; impl crate::Speak for Shared {} fn main() {}\n");
    index(&mut c, root);
    let output = run(&c, "lib.Speak", "implementors");
    assert!(output.lines().any(|l| l.contains("for Shared") && l.ends_with("guess")), "{output}");

    fs::remove_file(root.join("src/bin/shared.rs")).unwrap();
    let manifest = include_str!("fixtures/rust-traits/Cargo.toml");
    write(root, "Cargo.toml", &format!("{manifest}\n[[bin]]\nname = \"shared\"\npath = \"src/shared.rs\"\n"));
    write(root, "src/lib.rs", "pub trait Speak {} mod shared;\n");
    write(root, "src/shared.rs", "pub trait Speak {} struct Shared; impl crate::Speak for Shared {} fn main() {}\n");
    index(&mut c, root);
    let output = run(&c, "lib.Speak", "implementors");
    assert!(output.lines().any(|l| l.contains("for Shared") && l.ends_with("guess")), "{output}");
}

#[test]
fn rust_trait_impl_fallback_respects_conditional_items() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let _home = home();
    let repo = tempfile::tempdir().unwrap();
    let root = repo.path();
    write(root, "Cargo.toml", include_str!("fixtures/rust-traits/Cargo.toml"));
    write(
        root,
        "src/lib.rs",
        concat!(
            "pub trait Speak { fn run(&self) {} }\n",
            "#[cfg(any())] impl Speak for u8 { fn run(&self) {} }\n",
            "impl Speak for i8 { #![cfg(any())] fn run(&self) {} }\n",
            "mod disabled { #![cfg(any())] impl super::Speak for u16 {} }\n",
            "mod disabled_file;\n",
            "impl Speak for u32 { #[cfg(any())] fn run(&self) {} }\n",
            "impl Speak for u64 { fn run(&self) {} }\n",
            "const MANIFEST: &str = include_str!(\"../Cargo.toml\");\n",
        ),
    );
    write(root, "src/disabled_file.rs", "#![cfg(any())]\nimpl crate::Speak for u128 {}\n");
    let mut c = db::open_rw().unwrap();
    let p = index(&mut c, root);
    let run = |target, rel| code::run(&c, &p, target, &code::CodeOpts { rel, depth: 1, budget: 1000, cursor: 0, fallback: false }).unwrap();
    let implementors = run("Speak", "implementors");
    let certain: Vec<_> = implementors.lines().filter(|line| line.ends_with("certain")).collect();
    assert_eq!(certain.len(), 2, "{implementors}");
    assert!(certain.iter().any(|line| line.contains("for u32")), "{implementors}");
    assert!(certain.iter().any(|line| line.contains("for u64")), "{implementors}");
    let impact = run("Speak.run", "impact");
    assert_eq!(impact.lines().filter(|line| line.contains("implements Speak.run") && !line.contains("guess")).count(), 1, "{impact}");
}
