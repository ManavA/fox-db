//! `fox map`: modules, call edges and central symbols of small invented repositories.

use foxdb::{db, graph::Graph, inventory, project, tsindex};
use serde_json::Value;
use std::fs;
use std::path::Path;
use std::process::{Command, Output};
use std::sync::Mutex;

static SERIAL: Mutex<()> = Mutex::new(());

const LOG: &str = "pub fn write_line(s: &str) {\n    println!(\"{s}\");\n}\n\npub fn lonely() -> i32 {\n    7\n}\n";
const STORE: &str = "use crate::log::write_line;

pub fn open_store() {
    write_line(\"open\");
}

pub fn close_store() {
    write_line(\"close\");
}
";
const API: &str = "use crate::log::write_line;
use crate::store::open_store;

pub fn handle_request() {
    open_store();
    write_line(\"request\");
}
";
const UI: &str = "use crate::api::handle_request;

pub fn draw_page() {
    handle_request();
}
";
const TEST: &str = "use shop::log::lonely;

#[test]
fn checks_lonely() {
    lonely();
    lonely();
}
";

const SHOP: &[(&str, &str)] = &[
    ("src/lib.rs", "pub mod api;\npub mod log;\npub mod store;\npub mod ui;\n"),
    ("src/log.rs", LOG),
    ("src/store.rs", STORE),
    ("src/api.rs", API),
    ("src/ui.rs", UI),
    ("tests/flow.rs", TEST),
];

fn git(repo: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
}

fn write(repo: &Path, rel: &str, text: &str) {
    let p = repo.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, text).unwrap();
}

fn index(home: &Path, repo: &Path) {
    unsafe {
        std::env::set_var("FOXDB_HOME", home);
        std::env::set_var("FOXDB_CLAUDE_PROJECTS", home.join("no-claude"));
    }
    let mut c = db::open_rw().unwrap();
    let p = project::ensure(&c, &project::locate(repo)).unwrap();
    inventory::index_project(&mut c, &p).unwrap();
    tsindex::index_project(&mut c, &p).unwrap();
}

/// A scratch directory holding the store and a committed, indexed repository named `shop`.
fn setup<S: AsRef<str>>(files: &[(S, S)]) -> (tempfile::TempDir, std::path::PathBuf) {
    let home = tempfile::tempdir().unwrap();
    let repo = home.path().join("work/shop");
    for (rel, text) in files {
        write(&repo, rel.as_ref(), text.as_ref());
    }
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "init"]);
    index(home.path(), &repo);
    (home, repo)
}

fn command(home: &Path, dir: &Path, args: &[&str]) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_fox"));
    c.args(args).current_dir(dir).env("HOME", home).env("FOXDB_HOME", home).env("FOXDB_NO_DAEMON", "1");
    c
}

fn fox(home: &Path, dir: &Path, args: &[&str]) -> Output {
    command(home, dir, args).output().unwrap()
}

fn ok(home: &Path, dir: &Path, args: &[&str]) -> String {
    let out = fox(home, dir, args);
    assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(!text.contains(home.to_str().unwrap()), "absolute path in {text}");
    text
}

fn json(home: &Path, dir: &Path, args: &[&str]) -> Value {
    let text = ok(home, dir, &[&["map", "--json"], args].concat());
    assert!(text.ends_with('\n') && text.matches('\n').count() == 1, "{text:?}");
    serde_json::from_str(&text).unwrap()
}

fn rank(m: &Value, list: &str, key: &str, name: &str) -> f64 {
    m[list].as_array().unwrap().iter().find(|x| x[key] == name).unwrap_or_else(|| panic!("no {name} in {m}"))["rank"].as_f64().unwrap()
}

fn ids(m: &Value) -> Vec<&str> {
    m["modules"].as_array().unwrap().iter().map(|x| x["id"].as_str().unwrap()).collect()
}

#[test]
fn pagerank_favours_shared_callees_and_heavy_edges() {
    let g = Graph::from_pairs(vec![(1, 9), (2, 9), (3, 8), (4, 8), (4, 7), (5, 5)]);
    let r = g.pagerank(&[], 0.85, |a, b| if (a, b) == (4, 7) { 0.2 } else { 1.0 });
    let of = |id| r.iter().find(|x| x.0 == id).unwrap().1;
    assert!((r.iter().map(|x| x.1).sum::<f64>() - 1.0).abs() < 1e-9);
    assert!(of(9) > of(8) && of(8) > of(7) && of(7) > of(1), "{r:?}");
    assert_eq!(of(5), of(1), "an edge to itself carries nothing");
    let faint = g.pagerank(&[], 0.85, |a, _| if a == 3 { 0.1 } else { 1.0 });
    assert!(faint.iter().find(|x| x.0 == 8).unwrap().1 < of(9), "a weak edge carries only its weight: {faint:?}");
    let near = g.pagerank(&[(3, 1.0)], 0.85, |_, _| 1.0);
    assert!(near.iter().find(|x| x.0 == 8).unwrap().1 > 0.4 && near.iter().find(|x| x.0 == 9).unwrap().1 == 0.0, "{near:?}");
    assert!(Graph::from_pairs(vec![]).pagerank(&[], 0.85, |_, _| 1.0).is_empty());
}

#[test]
fn a_central_function_leads_and_edges_count_proven_calls() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (home, repo) = setup(SHOP);
    let m = json(home.path(), &repo, &[]);
    assert_eq!((m["version"].as_i64(), m["project"].as_str(), &m["focus"]), (Some(1), Some("shop"), &Value::Null));
    assert_eq!((m["modules_total"].as_i64(), m["modules_hidden"].as_i64()), (Some(6), Some(0)));
    assert_eq!(m["symbols"][0]["name"], "write_line");
    assert_eq!((m["symbols"][0]["path"].as_str(), m["symbols"][0]["line"].as_i64()), (Some("src/log.rs"), Some(1)));
    assert_eq!(m["symbols"][0]["module"], "src/log");
    assert!(rank(&m, "symbols", "name", "write_line") > rank(&m, "symbols", "name", "draw_page"));
    assert_eq!(ids(&m), ["src/log", "src/store", "src/api", "src/ui", "src/lib", "tests"], "{m}");
    let total: f64 = m["modules"].as_array().unwrap().iter().map(|x| x["rank"].as_f64().unwrap()).sum();
    assert!((total - 1.0).abs() < 1e-6, "{total}");
    let edge = m["edges"].as_array().unwrap().iter().find(|e| e["from"] == "src/store").unwrap();
    assert_eq!((edge["to"].as_str(), edge["calls"].as_i64(), edge["certain"].as_i64()), (Some("src/log"), Some(2), Some(2)));
    assert_eq!((m["checkouts"].as_array().map(Vec::len), m["stale"].as_bool()), (Some(1), Some(false)));
}

#[test]
fn a_changed_file_proves_no_call() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (home, repo) = setup(SHOP);
    write(&repo, "src/store.rs", &STORE.replace("close_store", "shut_store"));
    let out = command(home.path(), &repo, &["map", "--json"]).env("FOXDB_NO_REFRESH", "1").output().unwrap();
    let m: Value = serde_json::from_slice(&out.stdout).unwrap();
    let edge = m["edges"].as_array().unwrap().iter().find(|e| e["from"] == "src/store").unwrap();
    assert_eq!((edge["calls"].as_i64(), edge["certain"].as_i64()), (Some(2), Some(0)), "{m}");
    assert_eq!((m["stale"].as_bool(), m["coverage"]["complete"].as_bool()), (Some(true), Some(false)));
    assert!(m["coverage"]["notes"][0].as_str().unwrap().contains("1 indexed file has changed"), "{m}");
}

#[test]
fn guessed_calls_and_top_level_calls_are_counted_apart() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    // Two definitions and no compile database: nothing proves which `area` the C call reaches.
    let (home, repo) = setup(&[
        ("shapes/square.c", "int area(int k) {\n    return k;\n}\n"),
        ("shapes/circle.c", "int area(int k) {\n    return k * 3;\n}\n"),
        ("run/total.c", "int area(int k);\n\nint total(void) {\n    return area(1);\n}\n"),
        ("jobs/prepare.js", "export function prepare() {\n  return 1;\n}\n"),
        ("boot/start.js", "import { prepare } from '../jobs/prepare.js';\n\nprepare();\n"),
    ]);
    let m = json(home.path(), &repo, &[]);
    let edge = |from: &str, to: &str| {
        let e = m["edges"].as_array().unwrap().iter().find(|e| e["from"] == from && e["to"] == to).unwrap_or_else(|| panic!("{m}"));
        (e["calls"].as_i64().unwrap(), e["certain"].as_i64().unwrap())
    };
    assert_eq!(edge("boot", "jobs"), (1, 1), "{m}");
    assert_eq!(edge("run", "shapes"), (1, 0), "{m}");
    assert!(ok(home.path(), &repo, &["map"]).contains("shapes 1 (1 guess)"));
}

#[test]
fn focus_moves_the_rank() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (home, repo) = setup(SHOP);
    let plain = json(home.path(), &repo, &[]);
    for (focus, label) in [("ui.rs", "src/ui.rs"), ("draw_page", "draw_page")] {
        let m = json(home.path(), &repo.join("src"), &["--focus", focus]);
        assert_eq!(m["focus"], label);
        assert_eq!(ids(&m)[0], "src/ui", "{m}");
        assert!(rank(&m, "symbols", "name", "draw_page") > 3.0 * rank(&plain, "symbols", "name", "draw_page"), "{m}");
    }
    write(&repo, "src/store.rs", &STORE.replace("\"close\"", "\"closed\""));
    let m = json(home.path(), &repo, &["--focus", "diff"]);
    assert_eq!((m["focus"].as_str(), ids(&m)[0]), (Some("diff"), "src/store"));
    assert!(rank(&m, "symbols", "name", "close_store") > rank(&m, "symbols", "name", "open_store"), "{m}");
    git(&repo, &["checkout", "-q", "."]);
    let clean = json(home.path(), &repo, &["--focus", "diff"]);
    assert!(clean["coverage"]["notes"].to_string().contains("changes no indexed code"), "{clean}");
    let bad = fox(home.path(), &repo, &["map", "--json", "--focus", "no_such_thing"]);
    assert_eq!((bad.status.code(), bad.stdout.len()), (Some(1), 0));
    assert_eq!(fox(home.path(), &repo, &["map", "extra"]).status.code(), Some(2));
}

#[test]
fn focus_accepts_every_module_the_map_lists() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let one = |name: &str| format!("pub fn {name}() {{}}\n");
    // `src` is split into directories with its own files kept together; `lib` into its files.
    let mut files: Vec<(String, String)> = vec![("build.rs".into(), one("main_build")), ("tests/flow.rs".into(), one("checks_flow"))];
    files.extend(
        ["lib.rs", "api/get.rs", "api/put.rs", "db/open.rs", "db/close.rs"]
            .map(|f| (format!("src/{f}"), one(&format!("s_{}", f.replace(['/', '.'], "_"))))),
    );
    files
        .extend(["log", "lang", "mark", "ring", "ring/inner"].map(|f| (format!("lib/{f}.rs"), one(&format!("l_{}", f.replace('/', "_"))))));
    let (home, repo) = setup(&files);
    let plain = json(home.path(), &repo, &[]);
    let listed = ids(&plain);
    for id in [".", "src", "src/api", "lib/lang", "lib/ring", "tests"] {
        assert!(listed.contains(&id), "{id}: {listed:?}");
    }
    for id in listed {
        let m = json(home.path(), &repo, &["--focus", id]);
        assert_eq!(m["focus"], id);
        assert_eq!(ids(&m)[0], id, "{m}");
        assert_eq!(m["symbols"][0]["module"], id, "{m}");
    }
    // A trailing slash is the whole directory, and a path from the current directory comes first.
    let whole = json(home.path(), &repo, &["--focus", "src/"]);
    let near = json(home.path(), &repo.join("src"), &["--focus", "api"]);
    assert!(rank(&whole, "modules", "id", "src/api") > rank(&whole, "modules", "id", "src"), "{whole}");
    assert_eq!((near["focus"].as_str(), ids(&near)[0]), (Some("src/api"), "src/api"));
}

#[test]
fn a_linked_worktree_focuses_on_its_own_diff() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (home, repo) = setup(SHOP);
    git(&repo, &["worktree", "add", "-q", "-b", "side", "../side"]);
    let side = repo.parent().unwrap().join("side");
    write(&side, "src/ui.rs", &format!("pub fn added() {{}}\n\n{UI}"));
    let m = json(home.path(), &side, &["--focus", "diff"]);
    assert_eq!(ids(&m)[0], "src/ui", "{m}");
    assert!(m["symbols"].to_string().contains("\"added\""), "{m}");
    assert_eq!(json(home.path(), &side.join("src"), &["--focus", "ui.rs"])["focus"], "src/ui.rs");
}

#[test]
fn checkouts_name_the_modules_they_change_and_their_agents() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (home, repo) = setup(SHOP);
    git(&repo, &["worktree", "add", "-q", "-b", "side", ".claude/worktrees/side"]);
    let side = repo.join(".claude/worktrees/side");
    write(&side, "src/ui.rs", &format!("pub fn added() {{}}\n\n{UI}"));
    write(&side, "src/ui/button.rs", "pub fn press() {}\n");
    write(&side, "src/log.rs", &format!("{LOG}\npub fn more() {{}}\n"));
    write(&side, "tools/__pycache__/run.pyc", "written by a tool");
    let pid = std::process::id().to_string();
    ok(home.path(), &side, &["agent", "register", "--id", "cl-1", "--harness", "claude", "--pid", &pid]);
    let m = json(home.path(), &repo, &[]);
    let checkouts = m["checkouts"].as_array().unwrap();
    assert_eq!(checkouts.len(), 2, "{m}");
    assert_eq!((&checkouts[0]["name"], &checkouts[0]["worktree"], &checkouts[0]["current"]), (&"main".into(), &".".into(), &true.into()));
    let c = &checkouts[1];
    assert_eq!((&c["branch"], &c["worktree"], &c["changed_files"]), (&"side".into(), &".claude/worktrees/side".into(), &3.into()), "{c}");
    assert_eq!(c["modules"], serde_json::json!([{"id": "src/ui", "files": 2}, {"id": "src/log", "files": 1}]));
    assert_eq!((&c["agents"][0]["id"], &c["agents"][0]["status"]), (&"cl-1".into(), &"running".into()), "{c}");
    let text = ok(home.path(), &repo, &["map"]);
    let row = "  side .claude/worktrees/side: src/ui 2 files, src/log 1 file; cl-1 claude running\n";
    assert!(text.contains(&format!("changed now:\n{row}")) && !text.contains("  main"), "{text}");
}

#[test]
fn tests_and_vendored_code_rank_low() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let body = |n: &str| format!("pub fn {n}_top() {{\n    {n}_low();\n}}\n\npub fn {n}_low() {{}}\n");
    let (home, repo) =
        setup(&[("src/own.rs".to_string(), body("own")), ("vendor/dep.rs".into(), body("dep")), ("tests/t.rs".into(), body("t"))]);
    let m = json(home.path(), &repo, &[]);
    let own = rank(&m, "symbols", "name", "own_low");
    assert!(own > 5.0 * rank(&m, "symbols", "name", "dep_low") && own > 5.0 * rank(&m, "symbols", "name", "t_low"), "{m}");
}

/// The map without its handles, which a re-parse renumbers.
fn without_handles(mut m: Value) -> Value {
    for s in m["symbols"].as_array_mut().unwrap() {
        s["handle"] = Value::Null;
    }
    m
}

#[test]
fn the_same_code_gives_the_same_bytes() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (home, repo) = setup(SHOP);
    let first = ok(home.path(), &repo, &["map", "--json"]);
    let text = ok(home.path(), &repo, &["map"]);
    assert_eq!(first, ok(home.path(), &repo, &["map", "--json"]));
    index(home.path(), &repo);
    assert_eq!(first, ok(home.path(), &repo, &["map", "--json"]));
    assert_eq!(text, ok(home.path(), &repo, &["map"]));
    // An index that went through two edits, and one built afresh from the same files.
    write(&repo, "src/log.rs", &format!("pub fn early() {{}}\n\n{LOG}"));
    index(home.path(), &repo);
    write(&repo, "src/log.rs", LOG);
    index(home.path(), &repo);
    let edited = without_handles(json(home.path(), &repo, &[]));
    let fresh = tempfile::tempdir().unwrap();
    index(fresh.path(), &repo);
    assert_eq!(edited, without_handles(json(fresh.path(), &repo, &[])));
    assert_eq!(edited, without_handles(serde_json::from_str(&first).unwrap()));
}

#[test]
fn caps_hold_and_say_so() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let code = |i: usize| {
        let next = i + 1;
        format!(
            "import {{ first{next} }} from '../part{next:02}/code.js';\n\nexport function first{i}() {{}}\n\nexport function second{i}() {{\n  first{next}();\n}}\n\nexport function third{i}() {{}}\n"
        )
    };
    let mut files: Vec<(String, String)> = (0..69).map(|i| (format!("part{i:02}/code.js"), code(i))).collect();
    files.push(("part69/code.js".into(), "export function first69() {}\n".into()));
    let (home, repo) = setup(&files);
    let m = json(home.path(), &repo, &[]);
    let len = |k: &str| m[k].as_array().unwrap().len();
    assert_eq!((len("modules"), len("symbols")), (60, 120));
    let notes = m["coverage"]["notes"].to_string();
    assert!(notes.contains("60 of 70 modules") && notes.contains("120 of 208 symbols"), "{notes}");
    assert_eq!(m["coverage"]["complete"], false);
    assert_eq!((m["modules_total"].as_i64(), m["modules_hidden"].as_i64()), (Some(70), Some(10)));
    let kept = ids(&m);
    assert!(len("edges") > 0);
    for e in m["edges"].as_array().unwrap() {
        assert!(kept.contains(&e["from"].as_str().unwrap()) && kept.contains(&e["to"].as_str().unwrap()), "{e}");
    }
    let text = ok(home.path(), &repo, &["map", "--budget", "200"]);
    assert!(text.len() <= 800 && text.contains(" more modules"), "{} {text}", text.len());
}
