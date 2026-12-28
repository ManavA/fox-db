//! M2/M3 tests: Swift graph import (synthetic index-store data), `fox code` relations, staleness,
//! MCP tool surface and budgets, tree-sitter outline fallback, watcher classification.

use foxdb::indexstore::*;
use foxdb::swiftimport::{RecData, StoreData, UnitData};
use foxdb::{code, db, mcp, project, query, swiftimport, watch};
use serde_json::json;
use std::collections::HashSet;
use std::path::Path;
use std::sync::Mutex;

static SERIAL: Mutex<()> = Mutex::new(());

fn sym(usr: &str, name: &str, kind: i32) -> SymInfo {
    SymInfo { usr: usr.into(), name: name.into(), kind, subkind: 0, lang: 100 }
}
fn occ(sym: u32, roles: u64, line: u32, rel_roles: u64, rel_sym: u32) -> OccRow {
    OccRow { sym, roles, line, col: 1, rel_roles, rel_sym }
}

// symbol indices
const SHAPE: u32 = 0;
const SHAPE_AREA: u32 = 1;
const CIRCLE: u32 = 2;
const HASHABLE: u32 = 3;
const EXT: u32 = 4;
const CIRCLE_AREA: u32 = 5;
const RENDER: u32 = 6;
const LOCAL_PARAM: u32 = 7;
const GETTER: u32 = 8;
const CIRCLE_RADIUS: u32 = 9;

fn syms() -> Vec<SymInfo> {
    let mut g = sym("s:g", "getter:radius", 18);
    g.subkind = 3;
    vec![
        sym("s:Shape", "Shape", 8),
        sym("s:Shape.area", "area()", 16),
        sym("s:Circle", "Circle", 6),
        sym("s:Hashable", "Hashable", 8),
        sym("s:ext", "Circle", 9),
        sym("s:Circle.area", "area()", 16),
        sym("s:render", "render(_:)", 12),
        sym("s:param", "c", 25),
        g,
        sym("s:Circle.radius", "radius", 19),
    ]
}

const DEF: u64 = R_DEF;
const REF: u64 = R_REF;
const CALL: u64 = R_CALL | R_REF;

fn rec_a() -> RecData {
    RecData {
        name: "A.swift-1".into(),
        path: "Sources/A.swift".into(),
        occs: vec![
            occ(SHAPE, DEF, 1, 0, NONE),
            occ(SHAPE_AREA, DEF | REL_CHILD_OF, 2, REL_CHILD_OF, SHAPE),
            occ(CIRCLE, DEF, 4, 0, NONE),
            occ(HASHABLE, REF | REL_BASE_OF, 4, REL_BASE_OF, CIRCLE),
            occ(EXT, DEF, 10, 0, NONE),
            occ(CIRCLE, REF | REL_EXTENDED_BY, 10, REL_EXTENDED_BY, EXT),
            occ(SHAPE, REF | REL_BASE_OF, 10, REL_BASE_OF, EXT),
            occ(CIRCLE_AREA, DEF | REL_CHILD_OF, 11, REL_CHILD_OF, EXT),
            occ(CIRCLE_AREA, DEF | REL_OVERRIDE_OF, 11, REL_OVERRIDE_OF, SHAPE_AREA),
            occ(CIRCLE_RADIUS, DEF | REL_CHILD_OF, 12, REL_CHILD_OF, EXT),
            occ(GETTER, DEF | REL_ACCESSOR_OF, 12, REL_ACCESSOR_OF, CIRCLE_RADIUS),
        ],
    }
}
fn rec_b(extra_call: bool) -> RecData {
    let mut occs = vec![
        occ(RENDER, DEF, 1, 0, NONE),
        occ(LOCAL_PARAM, DEF | REL_CHILD_OF, 1, REL_CHILD_OF, RENDER),
        occ(CIRCLE_AREA, CALL | REL_CALLED_BY | REL_CONTAINED_BY, 5, REL_CALLED_BY | REL_CONTAINED_BY, RENDER),
        // a property read inside the render body, via its getter accessor
        occ(CIRCLE_RADIUS, REF, 7, REL_CONTAINED_BY, RENDER),
    ];
    if extra_call {
        occs.push(occ(SHAPE_AREA, CALL | REL_CALLED_BY | REL_CONTAINED_BY, 6, REL_CALLED_BY | REL_CONTAINED_BY, RENDER));
    }
    RecData { name: if extra_call { "B.swift-1".into() } else { "B.swift-2".into() }, path: "Sources/B.swift".into(), occs }
}

fn store(units_mtime: i64, b_extra: bool, unit: &str) -> StoreData {
    let a = rec_a();
    let b = rec_b(b_extra);
    let recs = vec![(a.name.clone(), a.path.clone()), (b.name.clone(), b.path.clone())];
    StoreData {
        store: "/fake/DataStore".into(),
        syms: syms(),
        units: vec![UnitData { unit: unit.into(), mtime: units_mtime, module: "AppTV".into(), recs }],
        new_recs: vec![a, b],
        present: HashSet::from([unit.to_string()]),
    }
}

struct Env {
    _home: tempfile::TempDir,
    repo: tempfile::TempDir,
    c: rusqlite::Connection,
    p: project::Project,
}

fn setup() -> Env {
    let home = tempfile::tempdir().unwrap();
    let repo = tempfile::tempdir().unwrap();
    unsafe {
        std::env::set_var("FOXDB_HOME", home.path());
        std::env::set_var("FOXDB_CLAUDE_PROJECTS", home.path().join("none"));
    }
    std::fs::create_dir_all(repo.path().join("Sources")).unwrap();
    std::fs::write(repo.path().join("Sources/A.swift"), "protocol Shape {\n    func area() -> Double\n}\n\nstruct Circle: Hashable {\n    let radius: Double\n}\n\n\nextension Circle: Shape {\n    func area() -> Double { 3 * radius }\n    var r2: Double { radius }\n}\n").unwrap();
    std::fs::write(repo.path().join("Sources/B.swift"), "func render(_ c: Circle) {\n    // one\n    // two\n    // three\n    _ = c.area()\n    _ = (c as Shape).area()\n    _ = c.radius\n}\n").unwrap();
    let c = db::open_rw().unwrap();
    let loc = project::locate(repo.path());
    let p = project::ensure(&c, &loc).unwrap();
    Env { _home: home, repo, c, p }
}

fn far_future() -> i64 {
    db::now() * 1000 + 3_600_000
}

fn graph(e: &Env, sym: &str, rel: &str) -> String {
    let o = code::CodeOpts { rel, depth: 2, budget: 800, cursor: 0, fallback: false };
    code::run(&e.c, &e.p, sym, &o).unwrap()
}

#[test]
fn import_builds_symbols_and_all_edge_kinds() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut e = setup();
    let st =
        swiftimport::apply(&mut e.c, &e.p, &[store(far_future(), true, "u1")], &HashSet::from(["/fake/DataStore".to_string()])).unwrap();
    assert!(st.symbols >= 7, "{st:?}");
    // Locals (params) and accessors are not symbols.
    let n: i64 =
        e.c.query_row("SELECT COUNT(*) FROM node WHERE kind='symbol' AND name IN ('c','getter:radius')", [], |r| r.get(0)).unwrap();
    assert_eq!(n, 0);
    let kinds: Vec<String> = {
        let mut q = e.c.prepare("SELECT DISTINCT kind FROM edge WHERE source='indexstore' ORDER BY 1").unwrap();
        q.query_map([], |r| r.get(0)).unwrap().flatten().collect()
    };
    for k in ["CALLS", "CONFORMS_TO", "EXTENDS", "OVERRIDES", "REFERENCES"] {
        assert!(kinds.iter().any(|x| x == k), "missing {k}: {kinds:?}");
    }
    // Circle: Hashable (external) is an INHERITS/CONFORMS_TO edge to an external node.
    let ext: i64 =
        e.c.query_row(
            "SELECT COUNT(*) FROM edge e JOIN node d ON d.id=e.dst WHERE e.kind='CONFORMS_TO' AND d.name='Hashable' AND d.path IS NULL",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(ext, 1);
}

#[test]
fn callers_cross_file_via_protocol_and_conformers_through_extension() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut e = setup();
    swiftimport::apply(&mut e.c, &e.p, &[store(far_future(), true, "u1")], &HashSet::from(["/fake/DataStore".to_string()])).unwrap();
    let out = graph(&e, "Circle.area", "callers");
    assert!(out.contains("Sources/B.swift"), "{out}");
    assert!(out.contains(":5 render"), "direct call missing: {out}");
    assert!(out.contains("  :6 ") && out.contains("via Shape.area"), "call through the protocol requirement missing: {out}");
    // Conformance declared in an extension is attributed to the type.
    let out = graph(&e, "Shape", "conforms");
    assert!(out.contains("struct Circle"), "{out}");
    assert!(!out.contains("(external)"), "{out}");
    let out = graph(&e, "Circle", "extensions");
    assert!(out.contains("1 extensions"), "{out}");
    let out = graph(&e, "Circle.area", "overrides");
    assert!(out.contains("overrides / witnesses") && out.contains("Shape.area"), "{out}");
    let out = graph(&e, "Circle.area", "callees");
    assert!(out.contains("0 callees"), "{out}");
    let out = graph(&e, "render", "callees");
    assert!(out.contains("Circle.area"), "{out}");
    // Property reads count as references, attributed to the enclosing function.
    let out = graph(&e, "Circle.radius", "refs");
    assert!(out.contains(":7 render"), "{out}");
    // Impact: render is affected by changing Circle.area.
    let out = graph(&e, "Circle.area", "impact");
    assert!(out.contains("render"), "{out}");
}

#[test]
fn incremental_reimport_replaces_changed_records_and_gc_old_ones() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut e = setup();
    let reached = HashSet::from(["/fake/DataStore".to_string()]);
    swiftimport::apply(&mut e.c, &e.p, &[store(far_future(), true, "u1")], &reached).unwrap();
    assert!(graph(&e, "Shape.area", "callers").contains("  :6 "));
    // New build of B without the protocol call: new record name, same unit.
    let mut s2 = store(far_future() + 1, false, "u1");
    s2.new_recs.remove(0); // A unchanged: record already stored, not re-read
    s2.units[0].recs[0] = ("A.swift-1".into(), "Sources/A.swift".into());
    s2.units[0].recs[1] = ("B.swift-2".into(), "Sources/B.swift".into());
    swiftimport::apply(&mut e.c, &e.p, &[s2], &reached).unwrap();
    assert!(!graph(&e, "Shape.area", "callers").contains("  :6 "), "stale record not replaced");
    assert!(graph(&e, "Circle.area", "callers").contains(":5 render"));
    let recs: i64 = e.c.query_row("SELECT COUNT(*) FROM swift_rec", [], |r| r.get(0)).unwrap();
    assert_eq!(recs, 2, "old record garbage-collected");
    // A vanished unit removes everything it contributed.
    swiftimport::apply(
        &mut e.c,
        &e.p,
        &[StoreData { store: "/fake/DataStore".into(), syms: vec![], units: vec![], new_recs: vec![], present: HashSet::new() }],
        &reached,
    )
    .unwrap();
    let n: i64 = e.c.query_row("SELECT COUNT(*) FROM node WHERE kind='symbol'", [], |r| r.get(0)).unwrap();
    assert_eq!(n, 0);
}

#[test]
fn symbols_go_stale_when_the_file_changes_after_its_unit() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut e = setup();
    let reached = HashSet::from(["/fake/DataStore".to_string()]);
    swiftimport::apply(&mut e.c, &e.p, &[store(far_future(), true, "u1")], &reached).unwrap();
    assert_eq!(swiftimport::refresh_stale(&e.c, &e.p).unwrap(), 0);
    assert!(!graph(&e, "Circle.area", "callers").contains('~'));
    // Unit written long ago: both files are newer than it, so symbols are stale and rows are marked `~`.
    swiftimport::apply(&mut e.c, &e.p, &[store(1000, true, "u1")], &reached).unwrap();
    assert_eq!(swiftimport::refresh_stale(&e.c, &e.p).unwrap(), 2);
    let out = graph(&e, "Circle.area", "callers");
    assert!(out.contains("~stale") && out.contains("~render"), "{out}");
    let stale: i64 = e.c.query_row("SELECT COUNT(*) FROM node WHERE kind='symbol' AND stale=1", [], |r| r.get(0)).unwrap();
    assert!(stale >= 5);
    // `src` of a stale symbol is located by name even when lines drifted.
    std::fs::write(
        e.repo.path().join("Sources/A.swift"),
        format!("// added\n// lines\n{}", std::fs::read_to_string(e.repo.path().join("Sources/A.swift")).unwrap()),
    )
    .unwrap();
    let out = graph(&e, "Circle.area", "src");
    assert!(out.contains("func area() -> Double { 3 * radius }"), "{out}");
    assert!(out.contains("located by name"), "{out}");
}

#[test]
fn src_outline_and_paging() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut e = setup();
    swiftimport::apply(&mut e.c, &e.p, &[store(far_future(), true, "u1")], &HashSet::from(["/fake/DataStore".to_string()])).unwrap();
    let out = graph(&e, "Shape", "src");
    assert!(out.contains("1\tprotocol Shape {") && out.contains("3\t}"), "{out}");
    let out = graph(&e, "Sources/A.swift", "outline");
    assert!(out.contains("outline Sources/A.swift") && out.contains("protocol Shape"), "{out}");
    let out = graph(&e, "Circle", "outline");
    assert!(out.contains("area") && out.contains("radius"), "members via extension: {out}");
    // Paging: tiny budget truncates with a cursor, and the cursor continues.
    let o = code::CodeOpts { rel: "callers", depth: 1, budget: 32, cursor: 0, fallback: false };
    let first = code::run(&e.c, &e.p, "Circle.area", &o).unwrap();
    assert!(first.contains("more (answer cut) \u{b7} cursor="), "{first}");
    let cur: usize = first.rsplit("cursor=").next().unwrap().trim().parse().unwrap();
    let o2 = code::CodeOpts { cursor: cur, ..o };
    let second = code::run(&e.c, &e.p, "Circle.area", &o2).unwrap();
    assert_ne!(first, second);
}

#[test]
fn find_returns_symbol_rows_with_handles() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut e = setup();
    swiftimport::apply(&mut e.c, &e.p, &[store(far_future(), true, "u1")], &HashSet::from(["/fake/DataStore".to_string()])).unwrap();
    let o = query::FindOpts { kind: "symbol", all: false, budget: 400, limit: 10, offset: 0 };
    let out = query::find(&e.c, Some(&e.p), "Circle", &o).unwrap();
    assert!(out.lines().any(|l| l.starts_with("s:") && l.contains("struct Circle") && l.contains("Sources/A.swift:4")), "{out}");
    assert!(!out.contains("Hashable"), "externals are not search results: {out}");
}

#[test]
fn mcp_tool_definitions_fit_the_token_budget() {
    let text = serde_json::to_string(&mcp::tools()).unwrap();
    // 4 bytes per token is the budgeter's convention; also check the stricter 3 bytes/token.
    assert!(text.len() / 4 <= 1500, "tool definitions are ~{} tokens", text.len() / 4);
    assert!(text.len() / 3 <= 1500, "tool definitions exceed 1500 tokens at 3 bytes/token: {} bytes", text.len());
    assert_eq!(mcp::tools().as_array().unwrap().len(), 4);
    let tools = mcp::tools();
    let names: Vec<&str> = tools.as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["fox_find", "fox_graph", "fox_read", "fox_memory"]);
}

#[test]
fn mcp_protocol_budgets_cursor_and_notes() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut e = setup();
    swiftimport::apply(&mut e.c, &e.p, &[store(far_future(), true, "u1")], &HashSet::from(["/fake/DataStore".to_string()])).unwrap();
    std::env::set_current_dir(e.repo.path()).unwrap();
    let init = mcp::handle(&json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}})).unwrap();
    assert_eq!(init["result"]["serverInfo"]["name"], "foxdb");
    assert!(mcp::handle(&json!({"jsonrpc":"2.0","method":"notifications/initialized"})).is_none());
    let call = |name: &str, args: serde_json::Value| -> (String, bool) {
        let r = mcp::handle(&json!({"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":name,"arguments":args}})).unwrap();
        (r["result"]["content"][0]["text"].as_str().unwrap().to_string(), r["result"]["isError"].as_bool().unwrap())
    };
    // Every response fits its budget (4 bytes/token) plus the footer line.
    for (tool, args) in [
        ("fox_graph", json!({"target":"Circle.area","rel":"callers","budget":32})),
        ("fox_graph", json!({"target":"Shape","rel":"src","budget":40})),
        ("fox_find", json!({"q":"Circle","budget":32})),
        ("fox_read", json!({"target":"Shape","mode":"body","budget":32})),
    ] {
        let (t, _) = call(tool, args.clone());
        assert!(t.len() <= 32 * 4 + 40 || args["budget"] == 40, "{tool} {args} -> {} bytes\n{t}", t.len());
    }
    let (t, err) = call("fox_graph", json!({"target":"Circle.area","rel":"callers"}));
    assert!(!err && t.contains("Sources/B.swift"), "{t}");
    let (t, err) = call("fox_graph", json!({"target":"Circle.area","rel":"nonsense"}));
    assert!(err && t.contains("unknown --rel"), "{t}");
    let (t, _) = call("fox_find", json!({"q":"Circle","kind":"symbol","budget":2}));
    assert!(t.contains("cursor=") || t.contains("ids only to fit the budget"), "tiny budget must still say what it left out: {t}");
    // Handles round trip between tools.
    let (t, _) = call("fox_find", json!({"q":"render","kind":"symbol"}));
    let h = t.split_whitespace().next().unwrap().trim_start_matches('~').to_string();
    let (t, err) = call("fox_graph", json!({"target": h, "rel":"callees"}));
    assert!(!err && t.contains("Circle.area"), "{t}");
    let (t, err) = call("fox_read", json!({"target": h, "mode":"body"}));
    assert!(!err && t.contains("func render"), "{t}");
    // Refuse the entire note when it contains a credential.
    let (t, err) = call("fox_memory", json!({"op":"note","text":"decided to cache Shape lookups; token=abcdef1234567890SECRET"}));
    assert!(err && t.contains("private data"), "{t}");
    let (t, _) = call("fox_memory", json!({"op":"recall","q":"cache Shape lookups"}));
    assert!(!t.contains("cache Shape"), "{t}");
    assert!(!call("fox_memory", json!({"op":"note","text":"decided to cache Shape lookups"})).1);
    let (t, _) = call("fox_memory", json!({"op":"recall","q":"cache Shape lookups"}));
    assert!(t.contains("cache Shape") && !t.contains("SECRET"), "{t}");
    assert!(!call("fox_memory", json!({"op":"recall","q":"zzzqq"})).1);
    assert!(call("nope", json!({})).1);
}

#[test]
fn watcher_classifies_store_source_and_ignored_paths() {
    let root = Path::new("/r");
    let stores = vec![std::path::PathBuf::from("/r/.DerivedData/Index.noindex/DataStore")];
    let mut d = watch::Dirty::default();
    watch::classify(root, &stores, Path::new("/r/.DerivedData/Index.noindex/DataStore/v5/units/Foo.o-ABC"), &mut d);
    assert_eq!(d, watch::Dirty { store: true, swift_src: false, other: false, ts_src: false });
    let mut d = watch::Dirty::default();
    watch::classify(root, &stores, Path::new("/r/Sources/A.swift"), &mut d);
    assert_eq!(d, watch::Dirty { store: false, swift_src: true, other: true, ts_src: false });
    let mut d = watch::Dirty::default();
    watch::classify(root, &stores, Path::new("/r/internal/api/server.go"), &mut d);
    assert_eq!(d, watch::Dirty { store: false, swift_src: false, other: true, ts_src: true });
    for ignored in ["/r/.git/index", "/r/.agent-review/x/a.swift", "/r/Config/Local.xcconfig", "/r/.env", "/r/Sources/AuthKey_X.p8"] {
        let mut d = watch::Dirty::default();
        watch::classify(root, &stores, Path::new(ignored), &mut d);
        assert_eq!(d, watch::Dirty::default(), "{ignored}");
    }
}

#[test]
fn watcher_sees_a_real_file_event() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let p = project::Project { id: 1, name: "t".into(), root: root.clone(), kind: "dir".into(), indexed_at: None };
    let (h, stores) = watch::start(&p).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(300));
    std::fs::write(root.join("X.swift"), "struct X {}\n").unwrap();
    let d = watch::next_batch(&h, &root, &stores, std::time::Duration::from_millis(300), std::time::Duration::from_secs(10));
    assert!(d.is_some_and(|d| d.swift_src), "FSEvents did not report the new file");
}

#[test]
fn tree_sitter_style_outline_for_kotlin_and_python() {
    let dir = tempfile::tempdir().unwrap();
    let kt = dir.path().join("A.kt");
    std::fs::write(&kt, "package a\n\nclass Foo {\n    fun bar(x: Int) = x\n    private val z = 1\n}\n\nobject Baz\n").unwrap();
    let out = foxdb::codanna::outline_text(&kt, "A.kt");
    assert!(
        out.iter().any(|l| l.contains("class Foo"))
            && out.iter().any(|l| l.contains("fun bar"))
            && out.iter().any(|l| l.contains("object Baz")),
        "{out:?}"
    );
    let py = dir.path().join("a.py");
    std::fs::write(&py, "import os\n\ndef top():\n    pass\n\nclass K:\n    def m(self):\n        pass\n").unwrap();
    let out = foxdb::codanna::outline_text(&py, "a.py");
    assert!(
        out.iter().any(|l| l.contains("def top")) && out.iter().any(|l| l.contains("def m")) && out.iter().any(|l| l.contains("class K")),
        "{out:?}"
    );
}

/// Reads the real Physical/Harness stores when present (read-only); proves the dlopen FFI end to end.
#[test]
fn real_index_store_reads_through_libindexstore() {
    // Opt-in: FOXDB_TEST_SWIFT_REPO=<repo root containing .DerivedDataInstalledAppHarness>.
    let Some(repo) = std::env::var_os("FOXDB_TEST_SWIFT_REPO").map(std::path::PathBuf::from) else { return };
    let ds = repo.join(".DerivedDataInstalledAppHarness/Index.noindex/DataStore");
    let ds = ds.as_path();
    if !ds.join("v5").exists() {
        return;
    }
    let sd = swiftimport::read_store(ds, &repo, &Default::default(), &HashSet::new()).unwrap();
    assert!(sd.present.len() > 100 && !sd.new_recs.is_empty());
    assert!(sd.new_recs.iter().any(|r| r.path.starts_with("Vendor/") || r.path.starts_with("Sources/")));
    assert!(sd.new_recs.iter().all(|r| !r.path.starts_with(".DerivedData") && !r.path.starts_with(".claude/")));
    assert!(sd.new_recs.iter().flat_map(|r| &r.occs).any(|o| o.roles & R_CALL != 0 && o.rel_roles & REL_CALLED_BY != 0));
}

#[test]
fn watch_dirs_skip_ignored_and_artifact_dirs() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    for d in ["src/a", "node_modules/x", ".git/objects", "gen/out", ".DerivedDataX/Index.noindex"] {
        std::fs::create_dir_all(root.join(d)).unwrap();
    }
    std::fs::write(root.join(".gitignore"), "gen/\n").unwrap();
    let p = project::Project { id: 1, name: "t-watchdirs".into(), root: root.clone(), kind: "dir".into(), indexed_at: None };
    let got: HashSet<String> =
        watch::watch_dirs(&p).iter().map(|d| d.strip_prefix(&root).unwrap().to_string_lossy().into_owned()).collect();
    assert!(got.contains("") && got.contains("src") && got.contains("src/a"), "{got:?}");
    for bad in ["node_modules", "node_modules/x", ".git", ".git/objects", "gen", ".DerivedDataX"] {
        assert!(!got.contains(bad), "{bad} watched: {got:?}");
    }
}

#[test]
fn watcher_sees_an_event_in_a_subdirectory() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    std::fs::create_dir_all(root.join("internal/api")).unwrap();
    let p = project::Project { id: 1, name: "t-sub".into(), root: root.clone(), kind: "dir".into(), indexed_at: None };
    let (h, stores) = watch::start(&p).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(300));
    std::fs::write(root.join("internal/api/x.go"), "package api\n").unwrap();
    let d = watch::next_batch(&h, &root, &stores, std::time::Duration::from_millis(200), std::time::Duration::from_secs(5)).expect("event");
    assert!(d.ts_src && d.other, "{d:?}");
}

#[test]
fn blocked_mcp_index_does_not_delay_a_different_checkout() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let e = setup();
    let other = tempfile::tempdir().unwrap();
    std::fs::write(other.path().join("leaf.rs"), "fn other_leaf() {}\n").unwrap();
    let previous = std::env::current_dir().ok();
    let lock = foxdb::bg::lock_index_run(e.p.id).unwrap();
    let find = |q| mcp::call_tool("fox_find", &json!({"q": q, "kind": "symbol"}));
    // A busy machine may answer "retry" too, but not each time.
    let settled = |q| (0..9).map(|_| find(q)).find(Result::is_ok).unwrap_or_else(|| find(q));

    std::env::set_current_dir(e.repo.path()).unwrap();
    let blocked = find("Shape");
    std::env::set_current_dir(other.path()).unwrap();
    let result = settled("other_leaf");
    drop(lock);
    std::env::set_current_dir(e.repo.path()).unwrap();
    let finished = settled("Shape");
    if let Some(previous) = previous {
        std::env::set_current_dir(previous).unwrap();
    }

    assert!(blocked.unwrap_err().to_string().contains("retry"));
    assert!(finished.is_ok(), "{finished:?}");
    assert!(result.as_ref().is_ok_and(|answer| answer.contains("other_leaf")), "{result:?}");
}

fn code_output(e: &Env, target: &str, rel: &str, json: bool) -> String {
    let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_fox"));
    cmd.current_dir(e.repo.path())
        .env("FOXDB_HOME", e._home.path())
        .env("FOXDB_NO_DAEMON", "1")
        .args(["code", target, "--rel", rel, "--depth", "2"]);
    if json {
        cmd.arg("--json");
    }
    let output = cmd.output().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    String::from_utf8(output.stdout).unwrap()
}

fn swift_fixture(e: &mut Env, syms: Vec<SymInfo>, records: Vec<(RecData, i64)>) {
    let data = swift_store(e, syms, records);
    swiftimport::apply(&mut e.c, &e.p, &[data], &HashSet::from(["/fake/DataStore".to_string()])).unwrap();
}

fn swift_store(e: &Env, syms: Vec<SymInfo>, records: Vec<(RecData, i64)>) -> StoreData {
    let mut data = StoreData { store: "/fake/DataStore".into(), syms, units: vec![], new_recs: vec![], present: HashSet::new() };
    for (rec, mtime) in records {
        let path = e.repo.path().join(&rec.path);
        if !path.exists() {
            std::fs::write(path, "// swift fixture\n").unwrap();
        }
        data.present.insert(rec.name.clone());
        data.units.push(UnitData {
            unit: rec.name.clone(),
            mtime,
            module: "AppTV".into(),
            recs: vec![(rec.name.clone(), rec.path.clone())],
        });
        data.new_recs.push(rec);
    }
    data
}

fn swift_call_chain(e: &mut Env, unit_mtimes: [i64; 3]) {
    let data = swift_call_chain_store(e, unit_mtimes);
    swiftimport::apply(&mut e.c, &e.p, &[data], &HashSet::from(["/fake/DataStore".to_string()])).unwrap();
}

fn swift_call_chain_store(e: &Env, unit_mtimes: [i64; 3]) -> StoreData {
    let syms = vec![sym("s:target", "target()", 12), sym("s:middle", "middle()", 12), sym("s:outer", "outer()", 12)];
    let records = ["Target", "Middle", "Outer"]
        .into_iter()
        .enumerate()
        .map(|(i, file)| {
            let idx = i as u32;
            let mut occs = vec![occ(idx, DEF, 1, 0, NONE)];
            if idx > 0 {
                occs.push(occ(idx - 1, CALL | REL_CALLED_BY, 2, REL_CALLED_BY, idx));
            }
            let rec = RecData { name: format!("{file}-1"), path: format!("Sources/{file}.swift"), occs };
            (rec, unit_mtimes[i])
        })
        .collect();
    for (file, source) in
        [("Target", "func target() {}\n"), ("Middle", "func middle() {\n    target()\n}\n"), ("Outer", "func outer() {\n    middle()\n}\n")]
    {
        std::fs::write(e.repo.path().join(format!("Sources/{file}.swift")), source).unwrap();
    }
    swift_store(e, syms, records)
}

#[test]
fn swift_impact_downgrades_callers_through_a_stale_middle() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut e = setup();
    swift_call_chain(&mut e, [far_future(), 1000, far_future()]);
    assert_eq!(swiftimport::refresh_stale(&e.c, &e.p).unwrap(), 1);

    let report = code_output(&e, "target", "impact", true);
    let parsed: serde_json::Value = serde_json::from_str(&report).unwrap();
    assert_eq!(parsed["stale"], true, "{report}");
    let edges = parsed["edges"].as_array().unwrap();
    assert_eq!(edges.len(), 2, "{report}");
    for (i, name) in ["middle", "outer"].into_iter().enumerate() {
        assert_eq!(edges[i]["name"], name, "{report}");
        assert_eq!(edges[i]["depth"], i + 1, "{report}");
        assert_eq!(edges[i]["certainty"], "guessed", "{report}");
    }
    let out = code_output(&e, "target", "impact", false);
    assert!(out.lines().any(|line| line.trim_start().starts_with("~s:") && line.contains("func outer")), "{out}");
    assert!(out.contains("~ = stale"), "{out}");
}

fn assert_swift_call_chain(e: &Env, stale: bool) {
    for (rel, names) in [("callers", &["middle"][..]), ("impact", &["middle", "outer"][..])] {
        let out = code_output(e, "target", rel, false);
        assert_eq!(out.contains("~ = stale"), stale, "{out}");
        let report = code_output(e, "target", rel, true);
        let parsed: serde_json::Value = serde_json::from_str(&report).unwrap();
        assert_eq!(parsed["stale"], stale, "{report}");
        let edges = parsed["edges"].as_array().unwrap();
        assert_eq!(edges.len(), names.len(), "{report}");
        for (i, (edge, name)) in edges.iter().zip(names).enumerate() {
            assert_eq!(edge["name"], *name, "{report}");
            assert_eq!(edge["depth"], i + 1, "{report}");
            assert_eq!(edge["certainty"], if stale { "guessed" } else { "certain" }, "{report}");
            assert!(
                out.lines().any(|line| {
                    if rel == "callers" {
                        line.contains(&format!(":2 {}{name}", if stale { "~" } else { "" }))
                    } else {
                        line.trim_start().starts_with(if stale { "~s:" } else { "s:" }) && line.contains(&format!("func {name}"))
                    }
                }),
                "{out}"
            );
        }
    }
}

fn update_swift_source(e: &Env, path: &str, source: &str, mtime: std::time::Duration) {
    let path = e.repo.path().join(path);
    std::fs::write(&path, source).unwrap();
    let modified = std::time::SystemTime::UNIX_EPOCH + mtime;
    std::fs::File::open(path).unwrap().set_times(std::fs::FileTimes::new().set_modified(modified)).unwrap();
}

#[test]
fn swift_calls_are_stale_after_a_same_size_edit_with_preserved_mtime() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut e = setup();
    swift_call_chain(&mut e, [far_future(); 3]);
    assert_swift_call_chain(&e, false);

    let path = "Sources/Middle.swift";
    let original = std::fs::metadata(e.repo.path().join(path)).unwrap();
    let mtime = original.modified().unwrap().duration_since(std::time::SystemTime::UNIX_EPOCH).unwrap();
    let changed = "func middle() {\n    // no-op\n}\n";
    assert_eq!(changed.len() as u64, original.len());
    update_swift_source(&e, path, changed, mtime);

    assert_swift_call_chain(&e, true);
    assert_eq!(swiftimport::refresh_stale(&e.c, &e.p).unwrap(), 1);

    let reused = StoreData {
        store: "/another/DataStore".into(),
        syms: vec![],
        units: vec![UnitData {
            unit: "newer".into(),
            mtime: far_future() + 1000,
            module: "AppTV".into(),
            recs: vec![("Middle-1".into(), path.into())],
        }],
        new_recs: vec![],
        present: HashSet::from(["newer".into()]),
    };
    swiftimport::apply(&mut e.c, &e.p, &[reused], &HashSet::from(["/another/DataStore".into()])).unwrap();
    assert_eq!(swiftimport::refresh_stale(&e.c, &e.p).unwrap(), 1);
    assert_swift_call_chain(&e, true);
}

#[test]
fn swift_calls_without_imported_source_hashes_are_guessed() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut e = setup();
    swift_call_chain(&mut e, [far_future(); 3]);
    assert_swift_call_chain(&e, false);

    e.c.execute("UPDATE swift_rec SET source_hash = NULL", []).unwrap();
    assert_swift_call_chain(&e, true);
    assert_eq!(swiftimport::refresh_stale(&e.c, &e.p).unwrap(), 3);
}

#[test]
fn swift_reused_record_cannot_certify_an_edit_after_its_old_unit() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    for together in [true, false] {
        let mut e = setup();
        let built = far_future();
        let mut data = swift_call_chain_store(&e, [built; 3]);
        let path = "Sources/Middle.swift";
        update_swift_source(&e, path, "func middle() {}\n", std::time::Duration::from_millis((built + 1000) as u64));
        let reused =
            UnitData { unit: "newer".into(), mtime: built + 2000, module: "AppTV".into(), recs: vec![("Middle-1".into(), path.into())] };
        if !together {
            let pending = StoreData {
                store: data.store.clone(),
                syms: vec![],
                units: vec![reused],
                new_recs: vec![],
                present: data.present.iter().cloned().chain(["newer".into()]).collect(),
            };
            let stores = HashSet::from([data.store.clone()]);
            swiftimport::apply(&mut e.c, &e.p, &[data], &stores).unwrap();
            swiftimport::apply(&mut e.c, &e.p, &[pending], &stores).unwrap();
        } else {
            data.present.insert(reused.unit.clone());
            data.units.push(reused);
            let stores = HashSet::from([data.store.clone()]);
            swiftimport::apply(&mut e.c, &e.p, &[data], &stores).unwrap();
        }
        assert_eq!(swiftimport::refresh_stale(&e.c, &e.p).unwrap(), 1);
        assert_swift_call_chain(&e, true);
    }
}

#[test]
fn swift_reused_record_stays_guessed_after_its_old_unit_is_removed() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut e = setup();
    let built = far_future();
    let path = "Sources/Middle.swift";
    let data = swift_call_chain_store(&e, [built; 3]);
    update_swift_source(&e, path, "func middle() {}\n", std::time::Duration::from_millis((built + 1000) as u64));
    let stores = HashSet::from([data.store.clone()]);
    swiftimport::apply(&mut e.c, &e.p, std::slice::from_ref(&data), &stores).unwrap();
    assert_swift_call_chain(&e, true);
    for (name, mtime) in [("first-reuser", built + 2000), ("second-reuser", built + 3000)] {
        let mut present = data.present.clone();
        present.remove("Middle-1");
        present.insert(name.into());
        let pending = StoreData {
            store: data.store.clone(),
            syms: vec![],
            units: vec![UnitData { unit: name.into(), mtime, module: "AppTV".into(), recs: vec![("Middle-1".into(), path.into())] }],
            new_recs: vec![],
            present,
        };
        swiftimport::apply(&mut e.c, &e.p, &[pending], &stores).unwrap();
        assert_swift_call_chain(&e, true);
    }
}

#[test]
fn swift_late_discovery_of_older_unit_downgrades_caller() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut e = setup();
    let built = far_future();
    let mut data = swift_call_chain_store(&e, [built; 3]);
    let path = "Sources/Middle.swift";
    update_swift_source(&e, path, "func middle() {}\n", std::time::Duration::from_millis((built - 1000) as u64));
    let stores = HashSet::from([data.store.clone()]);
    swiftimport::apply(&mut e.c, &e.p, std::slice::from_ref(&data), &stores).unwrap();
    assert_swift_call_chain(&e, false);
    data.new_recs.clear();
    data.syms.clear();
    data.units =
        vec![UnitData { unit: "older".into(), mtime: built - 1000, module: "AppTV".into(), recs: vec![("Middle-1".into(), path.into())] }];
    data.present.insert("older".into());
    swiftimport::apply(&mut e.c, &e.p, std::slice::from_ref(&data), &stores).unwrap();
    assert_swift_call_chain(&e, true);
    data.units[0].mtime -= 1000;
    swiftimport::apply(&mut e.c, &e.p, std::slice::from_ref(&data), &stores).unwrap();
    assert_swift_call_chain(&e, true);
    data.units.clear();
    data.present.remove("older");
    swiftimport::apply(&mut e.c, &e.p, std::slice::from_ref(&data), &stores).unwrap();
    assert_swift_call_chain(&e, true);

    data.present.remove("Middle-1");
    swiftimport::apply(&mut e.c, &e.p, &[data], &stores).unwrap();
    let reused = swift_call_chain_store(&e, [built; 3]);
    update_swift_source(&e, path, "func middle() {}\n", std::time::Duration::from_millis((built - 1000) as u64));
    swiftimport::apply(&mut e.c, &e.p, &[reused], &stores).unwrap();
    assert_swift_call_chain(&e, true);
}

#[test]
fn swift_v39_removed_producer_does_not_certify_reused_record() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut e = setup();
    let built = far_future();
    let path = "Sources/Middle.swift";
    let mut data = swift_call_chain_store(&e, [built; 3]);
    update_swift_source(&e, path, "func middle() {}\n", std::time::Duration::from_millis((built + 1000) as u64));
    let stores = HashSet::from([data.store.clone()]);
    swiftimport::apply(&mut e.c, &e.p, std::slice::from_ref(&data), &stores).unwrap();
    assert_swift_call_chain(&e, true);

    data.new_recs.clear();
    data.syms.clear();
    data.present.remove("Middle-1");
    data.present.insert("surviving-reuser".into());
    data.units = vec![UnitData {
        unit: "surviving-reuser".into(),
        mtime: built + 2000,
        module: "AppTV".into(),
        recs: vec![("Middle-1".into(), path.into())],
    }];
    swiftimport::apply(&mut e.c, &e.p, std::slice::from_ref(&data), &stores).unwrap();
    assert_swift_call_chain(&e, true);

    e.c.execute_batch("ALTER TABLE swift_rec DROP COLUMN first_unit_mtime; PRAGMA user_version = 39;").unwrap();
    e.c = db::open_rw().unwrap();
    assert_swift_call_chain(&e, true);
    data.units[0].mtime += 1000;
    swiftimport::apply(&mut e.c, &e.p, &[data], &stores).unwrap();
    assert_swift_call_chain(&e, true);
}
#[test]
fn swift_hashless_migrated_records_require_replacement() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut e = setup();
    let mut data = swift_call_chain_store(&e, [far_future(); 3]);
    let stores = HashSet::from([data.store.clone()]);
    swiftimport::apply(&mut e.c, &e.p, std::slice::from_ref(&data), &stores).unwrap();
    e.c.execute_batch(
        "UPDATE swift_rec SET source_hash = NULL;
         ALTER TABLE swift_rec DROP COLUMN first_unit_mtime;
         PRAGMA user_version = 39;",
    )
    .unwrap();
    e.c = db::open_rw().unwrap();
    assert_swift_call_chain(&e, true);
    data.new_recs.clear();
    data.syms.clear();
    for unit in &mut data.units {
        unit.mtime += 1000;
    }
    swiftimport::apply(&mut e.c, &e.p, &[data], &stores).unwrap();
    assert_eq!(swiftimport::refresh_stale(&e.c, &e.p).unwrap(), 3);
    assert_swift_call_chain(&e, true);

    let mut rebuilt = swift_call_chain_store(&e, [far_future(); 3]);
    for (record, unit) in rebuilt.new_recs.iter_mut().zip(&mut rebuilt.units) {
        record.name.push_str("-rebuilt");
        unit.recs[0].0.clone_from(&record.name);
    }
    swiftimport::apply(&mut e.c, &e.p, &[rebuilt], &stores).unwrap();
    assert_swift_call_chain(&e, false);
}

#[cfg(unix)]
#[test]
fn swift_source_hashes_do_not_follow_symlinks() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut e = setup();
    swift_call_chain(&mut e, [far_future(); 3]);
    assert_swift_call_chain(&e, false);

    let source = e.repo.path().join("Sources/Middle.swift");
    std::fs::rename(&source, e.repo.path().join(".env")).unwrap();
    std::os::unix::fs::symlink("../.env", &source).unwrap();
    assert_swift_call_chain(&e, true);
}

#[test]
fn swift_calls_within_one_second_of_a_build_are_stale() {
    use std::time::Duration;
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut e = setup();
    let built = far_future();
    swift_call_chain(&mut e, [built; 3]);
    assert_swift_call_chain(&e, false);
    for delay in [Duration::from_millis(500), Duration::from_micros(500)] {
        update_swift_source(&e, "Sources/Middle.swift", "func middle() {}\n", Duration::from_millis(built as u64) + delay);
        assert_swift_call_chain(&e, true);
    }
}

#[test]
fn swift_newer_record_without_definition_cannot_refresh_a_symbol() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut e = setup();
    let built = far_future();
    swift_call_chain(&mut e, [built; 3]);
    assert_swift_call_chain(&e, false);
    update_swift_source(&e, "Sources/Target.swift", "func different() {}\n", std::time::Duration::from_millis((built + 4000) as u64));
    let path = "Sources/Target.swift".to_string();
    let rec = "Target-2".to_string();
    let newer = StoreData {
        store: "/other/DataStore".into(),
        syms: vec![sym("s:different", "different()", 12)],
        units: vec![UnitData {
            unit: rec.clone(),
            mtime: built + 4100,
            module: "OtherConfig".into(),
            recs: vec![(rec.clone(), path.clone())],
        }],
        new_recs: vec![RecData { name: rec.clone(), path, occs: vec![occ(0, DEF, 1, 0, NONE)] }],
        present: HashSet::from([rec]),
    };
    swiftimport::apply(&mut e.c, &e.p, &[newer], &HashSet::from(["/other/DataStore".to_string()])).unwrap();
    assert_swift_call_chain(&e, true);
}

#[test]
fn swift_callers_downgrades_dispatch_through_a_stale_requirement() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut e = setup();
    let mut implementation = rec_a();
    let requirement =
        RecData { name: "Requirement-1".into(), path: "Sources/Requirement.swift".into(), occs: implementation.occs.drain(..2).collect() };
    swift_fixture(&mut e, syms(), vec![(implementation, far_future()), (requirement, 1000), (rec_b(true), far_future())]);
    assert_eq!(swiftimport::refresh_stale(&e.c, &e.p).unwrap(), 1);

    let report = code_output(&e, "Circle.area", "callers", true);
    let parsed: serde_json::Value = serde_json::from_str(&report).unwrap();
    assert_eq!(parsed["stale"], true, "{report}");
    let edges = parsed["edges"].as_array().unwrap();
    assert_eq!(edges.len(), 2, "{report}");
    assert_eq!(edges[0]["line"], 5, "{report}");
    assert_eq!(edges[0]["certainty"], "certain", "{report}");
    assert_eq!(edges[1]["line"], 6, "{report}");
    assert_eq!(edges[1]["certainty"], "guessed", "{report}");
    let out = code_output(&e, "Circle.area", "callers", false);
    assert!(out.contains(":6 ~render (via Shape.area)"), "{out}");
    assert!(out.contains("~ = stale"), "{out}");
}

#[test]
fn swift_graph_checks_occurrence_files_without_definitions() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut e = setup();
    let mut definitions = rec_a();
    let mut override_occ = definitions.occs.remove(8);
    override_occ.roles = REF | REL_OVERRIDE_OF;
    let mut callers = rec_b(true);
    let call_occ = callers.occs.remove(2);
    let mut same_line_call = *callers.occs.last().unwrap();
    same_line_call.line = call_occ.line;
    same_line_call.col = call_occ.col + 1;
    let relations =
        RecData { name: "Relations-1".into(), path: "Sources/Relations.swift".into(), occs: vec![override_occ, call_occ, same_line_call] };
    swift_fixture(&mut e, syms(), vec![(definitions, far_future()), (callers, far_future()), (relations, 1000)]);
    assert_eq!(swiftimport::refresh_stale(&e.c, &e.p).unwrap(), 1);
    let stale_nodes: i64 = e.c.query_row("SELECT COUNT(*) FROM node WHERE stale != 0", [], |r| r.get(0)).unwrap();
    assert_eq!(stale_nodes, 0);

    for (rel, count) in [("impact", 1), ("callers", 3)] {
        let report = code_output(&e, "Circle.area", rel, true);
        let parsed: serde_json::Value = serde_json::from_str(&report).unwrap();
        assert_eq!(parsed["stale"], true, "{report}");
        let edges = parsed["edges"].as_array().unwrap();
        assert_eq!(edges.len(), count, "{report}");
        assert!(edges.iter().all(|edge| edge["certainty"] == "guessed"), "{report}");
    }
}

#[test]
fn swift_graph_detects_source_edits_without_a_watcher() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut e = setup();
    swiftimport::apply(&mut e.c, &e.p, &[store(far_future(), true, "u1")], &HashSet::from(["/fake/DataStore".to_string()])).unwrap();
    let edited = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_millis(far_future() as u64 + 5000);
    let file = std::fs::File::options().write(true).open(e.repo.path().join("Sources/B.swift")).unwrap();
    file.set_times(std::fs::FileTimes::new().set_modified(edited)).unwrap();

    for rel in ["impact", "callers"] {
        let report = code_output(&e, "Circle.area", rel, true);
        let parsed: serde_json::Value = serde_json::from_str(&report).unwrap();
        assert_eq!(parsed["stale"], true, "{report}");
        let edges = parsed["edges"].as_array().unwrap();
        assert!(!edges.is_empty(), "{report}");
        assert!(edges.iter().all(|edge| edge["certainty"] == "guessed"), "{report}");
    }
}

#[cfg(unix)]
#[test]
fn codanna_reports_stale_mirror_edges() {
    use std::os::unix::fs::PermissionsExt;

    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut e = setup();
    let home = e._home.path();
    std::fs::write(home.join("config.toml"), "codanna = true\n").unwrap();
    std::fs::create_dir(home.join("bin")).unwrap();
    let fake = home.join("bin/codanna");
    std::fs::write(
        &fake,
        r#"#!/bin/sh
case "$1:$2" in
    init:)
        mkdir -p .codanna
        printf '[semantic_search]\nenabled = true\n' > .codanna/settings.toml
        ;;
    index:*)
    [ ! -f .codanna/fail-index ] || exit 3
    mkdir -p .codanna/index
    ;;
    retrieve:symbol)
        printf '%s\n' '{"data":[{"id":1,"name":"target","kind":"Function","file_path":"Target.kt","range":{"start_line":0}}]}'
        ;;
    retrieve:callers)
        printf '%s\n' '{"data":[{"id":2,"name":"caller","kind":"Function","file_path":"Caller.kt","range":{"start_line":0}}]}'
        ;;
    *) exit 2 ;;
esac
"#,
    )
    .unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(e.repo.path().join("Target.kt"), "fun target() {}\n").unwrap();
    let caller = e.repo.path().join("Caller.kt");
    std::fs::write(&caller, "fun caller() { target() }\n").unwrap();
    foxdb::inventory::index_inventory(&mut e.c, &e.p).unwrap();
    foxdb::codanna::sync(&e.c, &e.p).unwrap();

    let fresh = code_output(&e, "target", "callers", true);
    assert_eq!(serde_json::from_str::<serde_json::Value>(&fresh).unwrap()["stale"], false, "{fresh}");
    let mtime = std::fs::metadata(&caller).unwrap().modified().unwrap();
    std::fs::write(&caller, "fun caller() { gone__() }\n").unwrap();
    std::fs::File::options().write(true).open(&caller).unwrap().set_modified(mtime).unwrap();

    let report = code_output(&e, "target", "callers", true);
    let parsed: serde_json::Value = serde_json::from_str(&report).unwrap();
    assert_eq!(parsed["edges"][0]["resolver"], "codanna", "{report}");
    assert_eq!(parsed["edges"][0]["certainty"], "guessed", "{report}");
    assert_eq!(parsed["stale"], true, "{report}");
    assert!(
        parsed["coverage"]["notes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|note| { note.as_str().is_some_and(|note| note.contains("Codanna mirror") && note.contains("stale")) }),
        "{report}"
    );
    let out = code_output(&e, "target", "callers", false);
    assert!(out.contains("Codanna mirror") && out.contains("stale"), "{out}");

    let fail = foxdb::codanna::mirror_dir(&e.p).join(".codanna/fail-index");
    std::fs::write(&fail, "").unwrap();
    let transient = e.repo.path().join("Transient.kt");
    std::fs::write(&transient, "fun transient() {}\n").unwrap();
    foxdb::inventory::index_inventory(&mut e.c, &e.p).unwrap();
    assert!(foxdb::codanna::sync(&e.c, &e.p).is_err());
    let interrupted = code_output(&e, "target", "callers", true);
    assert_eq!(serde_json::from_str::<serde_json::Value>(&interrupted).unwrap()["stale"], true, "{interrupted}");
    std::fs::remove_file(fail).unwrap();
    std::fs::remove_file(transient).unwrap();
    foxdb::inventory::index_inventory(&mut e.c, &e.p).unwrap();
    foxdb::codanna::sync(&e.c, &e.p).unwrap();
    assert!(!foxdb::codanna::mirror_dir(&e.p).join("Transient.kt").exists());
    let refreshed = code_output(&e, "target", "callers", true);
    assert_eq!(serde_json::from_str::<serde_json::Value>(&refreshed).unwrap()["stale"], false, "{refreshed}");
}
