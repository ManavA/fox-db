//! `fox check`, the edit-completeness gate: after a signature change, every certain caller the
//! diff leaves untouched is a missed site; guessed callers are listed apart and never block. The
//! opt-in Stop hook blocks once with the missed sites as its reason.

use foxdb::check;
use foxdb::config;
use foxdb::{db, hook, inventory, project, tsindex};
use serde_json::{Value, json};
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::Mutex;

static SERIAL: Mutex<()> = Mutex::new(());

const LIB: &str = "pub fn compute(a: i32) -> i32 {
    a * 2
}

pub fn first() -> i32 {
    compute(1)
}

pub fn second() -> i32 {
    compute(2)
}

pub fn third() -> i32 {
    compute(3)
}
";

/// Two same-name methods: a call through an untyped receiver is only a guess between them.
const SHAPES: &str = "pub struct Square;
pub struct Circle;

impl Square {
    pub fn area(&self, k: i32) -> i32 {
        k
    }
}

impl Circle {
    pub fn area(&self, k: i32) -> i32 {
        k * 3
    }
}

pub fn total<T: Shape>(s: &T) -> i32 {
    s.area(1)
}

pub trait Shape {}
";

fn git(repo: &Path, args: &[&str]) {
    let st = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false"])
        .args(args)
        .output()
        .unwrap();
    assert!(st.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&st.stderr));
}

/// A scratch store and a committed, indexed git repo holding `files`.
fn setup(files: &[(&str, &str)]) -> (tempfile::TempDir, tempfile::TempDir) {
    let home = tempfile::tempdir().unwrap();
    let repo = tempfile::tempdir().unwrap();
    unsafe {
        std::env::set_var("FOXDB_HOME", home.path());
        std::env::set_var("FOXDB_CLAUDE_PROJECTS", home.path().join("no-claude"));
    }
    for (rel, text) in files {
        let p = repo.path().join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, text).unwrap();
    }
    git(repo.path(), &["init", "-q", "-b", "main"]);
    git(repo.path(), &["add", "."]);
    git(repo.path(), &["commit", "-q", "-m", "init"]);
    let mut c = db::open_rw().unwrap();
    let p = project::ensure(&c, &project::locate(repo.path())).unwrap();
    inventory::index_project(&mut c, &p).unwrap();
    tsindex::index_project(&mut c, &p).unwrap();
    (home, repo)
}

fn edit(repo: &Path, rel: &str, from: &str, to: &str) {
    let p = repo.join(rel);
    let t = fs::read_to_string(&p).unwrap();
    assert!(t.contains(from), "{rel} has no {from:?}");
    fs::write(p, t.replacen(from, to, 1)).unwrap();
}

fn run(repo: &Path) -> check::Report {
    let mut c = db::open_rw().unwrap();
    let p = project::find(&c, &project::locate(repo)).unwrap().unwrap();
    check::run(&mut c, &p, repo, true).unwrap()
}

fn sites(v: &[check::Site]) -> Vec<String> {
    v.iter().map(|s| format!("{}:{}", s.path, s.line)).collect()
}

#[test]
fn reports_the_one_certain_caller_the_diff_missed() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_home, repo) = setup(&[("src/lib.rs", LIB)]);
    edit(repo.path(), "src/lib.rs", "compute(a: i32)", "compute(a: i32, b: i32)");
    edit(repo.path(), "src/lib.rs", "compute(1)", "compute(1, 0)");
    edit(repo.path(), "src/lib.rs", "compute(2)", "compute(2, 0)");
    let r = run(repo.path());
    assert_eq!(sites(&r.missed), ["src/lib.rs:14"], "{}", check::render(&r));
    assert_eq!(r.certain, 3);
    assert!(r.blocks());
    let out = check::render(&r);
    assert!(out.contains("1 of 3 certain callers"), "{out}");
    assert!(out.contains("src/lib.rs:14 third"), "{out}");
}

#[test]
fn an_edit_that_updates_every_caller_passes() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_home, repo) = setup(&[("src/lib.rs", LIB)]);
    edit(repo.path(), "src/lib.rs", "compute(a: i32)", "compute(a: i32, b: i32)");
    for n in ["1", "2", "3"] {
        edit(repo.path(), "src/lib.rs", &format!("compute({n})"), &format!("compute({n}, 0)"));
    }
    let r = run(repo.path());
    assert!(r.missed.is_empty(), "{}", check::render(&r));
    assert!(!r.blocks());
    assert!(check::render(&r).starts_with("fox check: ok"), "{}", check::render(&r));
}

#[test]
fn a_body_only_edit_names_no_callers() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_home, repo) = setup(&[("src/lib.rs", LIB)]);
    edit(repo.path(), "src/lib.rs", "a * 2", "a * 4");
    let r = run(repo.path());
    assert!(r.changed.is_empty() && !r.blocks(), "{}", check::render(&r));
}

#[test]
fn a_guess_only_caller_is_listed_but_does_not_block() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_home, repo) = setup(&[("src/shapes.rs", SHAPES)]);
    edit(
        repo.path(),
        "src/shapes.rs",
        "pub fn area(&self, k: i32) -> i32 {\n        k\n",
        "pub fn area(&self, k: i64) -> i32 {\n        k as i32\n",
    );
    let r = run(repo.path());
    assert!(r.missed.is_empty(), "{}", check::render(&r));
    assert_eq!(sites(&r.guesses), ["src/shapes.rs:17"], "{}", check::render(&r));
    assert!(!r.blocks());
    let out = check::render(&r);
    assert!(out.contains("not blocking") && out.contains("guess"), "{out}");
}

#[test]
fn a_caller_the_diff_adds_is_seen_though_the_index_predates_it() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_home, repo) = setup(&[("src/lib.rs", LIB)]);
    // New lines above every caller shift them; the stale index would put `third` at line 14.
    edit(repo.path(), "src/lib.rs", "compute(a: i32)", "compute(a: i32, b: i32)");
    edit(repo.path(), "src/lib.rs", "pub fn first", "pub fn zeroth() -> i32 {\n    compute(0, 0)\n}\n\npub fn first");
    edit(repo.path(), "src/lib.rs", "compute(1)", "compute(1, 0)");
    edit(repo.path(), "src/lib.rs", "compute(2)", "compute(2, 0)");
    let r = run(repo.path());
    assert_eq!(r.certain, 4, "{}", check::render(&r));
    assert_eq!(sites(&r.missed), ["src/lib.rs:18"], "{}", check::render(&r));
}

fn stop_input(repo: &Path, active: bool) -> String {
    json!({"hook_event_name": "Stop", "session_id": "s1", "cwd": repo.to_string_lossy(), "stop_hook_active": active,
           "last_assistant_message": "done"})
    .to_string()
}

#[test]
fn stop_hook_blocks_once_with_the_missed_sites() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_home, repo) = setup(&[("src/lib.rs", LIB)]);
    edit(repo.path(), "src/lib.rs", "compute(a: i32)", "compute(a: i32, b: i32)");
    let on = config::parse("[hooks]\nstop_check = true\n");
    let out = hook::run_with(&on, "stop", &stop_input(repo.path(), false), hook::Harness::Claude);
    let v: Value = serde_json::from_str(&out).unwrap_or_else(|e| panic!("{e}: {out:?}"));
    assert_eq!(v["decision"], "block");
    let reason = v["reason"].as_str().unwrap();
    for at in ["src/lib.rs:6", "src/lib.rs:10", "src/lib.rs:14"] {
        assert!(reason.contains(at), "{reason}");
    }
    // Claude Code is already continuing because of a stop hook: never block twice in a row.
    assert_eq!(hook::run_with(&on, "stop", &stop_input(repo.path(), true), hook::Harness::Claude), "");
    // Paused for background work, not done.
    let with_tasks = |tasks: Value| {
        let mut v: Value = serde_json::from_str(&stop_input(repo.path(), false)).unwrap();
        v["background_tasks"] = tasks;
        hook::run_with(&on, "stop", &v.to_string(), hook::Harness::Claude)
    };
    assert_eq!(with_tasks(json!([{"id": "t1", "type": "subagent", "status": "running"}])), "");
    assert!(with_tasks(json!([])).contains("\"decision\":\"block\""));
    // DeepSeek Harness never says a stop hook is already active: a block would repeat.
    assert_eq!(hook::run_with(&on, "stop", &stop_input(repo.path(), false), hook::Harness::Dsh), "");
    // Off by default.
    assert_eq!(hook::run_with(&config::Config::default(), "stop", &stop_input(repo.path(), false), hook::Harness::Claude), "");
}

#[test]
fn subagent_stop_saves_the_report_before_blocking() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_home, repo) = setup(&[("src/lib.rs", LIB)]);
    edit(repo.path(), "src/lib.rs", "compute(a: i32)", "compute(a: i32, b: i32)");
    let on = config::parse("[hooks]\nstop_check = true\n");
    let input = |active: bool, message: &str| {
        json!({"hook_event_name": "SubagentStop", "session_id": "s1", "agent_id": "a1", "agent_type": "general-purpose",
               "cwd": repo.path().to_string_lossy(), "stop_hook_active": active, "last_assistant_message": message})
        .to_string()
    };
    let reports =
        || -> i64 { db::open_ro().unwrap().query_row("SELECT COUNT(*) FROM handoff WHERE kind = 'report'", [], |r| r.get(0)).unwrap() };
    let out = hook::run_with(&on, "subagent-stop", &input(false, "first attempt"), hook::Harness::Claude);
    assert!(out.contains("\"decision\":\"block\""), "{out}");
    assert_eq!(reports(), 1);
    // The retry lets the agent stop and keeps the saved report.
    assert_eq!(hook::run_with(&on, "subagent-stop", &input(true, "all callers fixed"), hook::Harness::Claude), "");
    assert_eq!(reports(), 1);
    let report: String = db::open_ro().unwrap().query_row("SELECT body FROM handoff WHERE kind = 'report'", [], |r| r.get(0)).unwrap();
    assert_eq!(report, "all callers fixed");
}

#[test]
fn the_cli_exits_3_on_a_missed_caller_and_0_once_it_is_fixed() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (home, repo) = setup(&[("src/lib.rs", LIB)]);
    let fox = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_fox"))
            .arg("check")
            .args(args)
            .current_dir(repo.path())
            .env("HOME", home.path())
            .env("FOXDB_HOME", home.path())
            .env("FOXDB_NO_DAEMON", "1")
            .output()
            .unwrap()
    };
    edit(repo.path(), "src/lib.rs", "compute(a: i32)", "compute(a: i32, b: i32)");
    edit(repo.path(), "src/lib.rs", "compute(1)", "compute(1, 0)");
    edit(repo.path(), "src/lib.rs", "compute(2)", "compute(2, 0)");
    let out = fox(&[]);
    let text = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(3), "{text}{}", String::from_utf8_lossy(&out.stderr));
    assert!(text.contains("src/lib.rs:14 third"), "{text}");
    edit(repo.path(), "src/lib.rs", "compute(3)", "compute(3, 0)");
    let out = fox(&["--fresh"]);
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stdout));
}

#[test]
fn editing_an_inline_body_does_not_block() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_home, repo) = setup(&[("src/lib.rs", "pub fn compute(a: i32) -> i32 { a * 2 }\npub fn caller() -> i32 { compute(1) }\n")]);
    edit(repo.path(), "src/lib.rs", "a * 2", "a * 4");
    let report = run(repo.path());
    assert!(!report.blocks(), "{}", check::render(&report));
}

#[test]
fn renaming_a_definition_reports_its_remaining_caller() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_home, repo) = setup(&[("src/lib.rs", LIB)]);
    edit(repo.path(), "src/lib.rs", "fn compute", "fn renamed");
    let report = run(repo.path());
    assert!(report.blocks(), "{}", check::render(&report));
    let repeat = run(repo.path());
    assert_eq!(sites(&repeat.missed), sites(&report.missed));
}

#[test]
fn removing_a_documented_helper_reports_its_remaining_caller() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_home, repo) = setup(&[(
        "src/lib.rs",
        concat!(
            "/// Double a number.\npub fn double(n: i32) -> i32 { n * 2 }\n\n",
            "pub fn first() -> i32 { double(2) }\n",
            "pub fn second() -> i32 { double(3) }\n",
        ),
    )]);
    edit(repo.path(), "src/lib.rs", "/// Double a number.\npub fn double(n: i32) -> i32 { n * 2 }\n\n", "");
    edit(repo.path(), "src/lib.rs", "double(2)", "2 * 2");
    let report = run(repo.path());
    assert_eq!(sites(&report.missed), ["src/lib.rs:2"], "{}", check::render(&report));
    assert_eq!(report.missed[0].targets, ["double"]);
}

#[test]
fn a_stale_index_cannot_block_on_removed_calls() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_home, repo) = setup(&[
        ("src/lib.rs", "pub fn compute(a: i32) -> i32 { a * 2 }\n"),
        ("src/caller.rs", "pub fn caller() -> i32 { crate::compute(1) }\n"),
    ]);
    edit(repo.path(), "src/lib.rs", "a: i32", "a: i64");
    fs::remove_file(repo.path().join("src/caller.rs")).unwrap();
    let mut c = db::open_rw().unwrap();
    let p = project::find(&c, &project::locate(repo.path())).unwrap().unwrap();
    let report = check::run(&mut c, &p, repo.path(), false).unwrap();
    assert!(!report.blocks(), "{}", check::render(&report));
}

#[test]
fn detects_return_type_change_after_multiline_parameters() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_home, repo) =
        setup(&[("src/lib.rs", "pub fn compute(\n    a: i32,\n)\n-> i32\n{ a * 2 }\npub fn caller() -> i32 { compute(1) }\n")]);
    edit(repo.path(), "src/lib.rs", "-> i32", "-> i64");
    let report = run(repo.path());
    assert!(report.blocks(), "{}", check::render(&report));
}

#[test]
fn precise_index_callers_are_certain() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_home, repo) = setup(&[("src/lib.rs", LIB)]);
    edit(repo.path(), "src/lib.rs", "compute(a: i32)", "compute(a: i32, b: i32)");
    let mut c = db::open_rw().unwrap();
    let p = project::find(&c, &project::locate(repo.path())).unwrap().unwrap();
    c.execute("UPDATE ts_ref SET amb = -1 WHERE name = 'compute' AND kind = 'call'", []).unwrap();
    let report = check::run(&mut c, &p, repo.path(), false).unwrap();
    assert_eq!(report.missed.len(), 3, "{}", check::render(&report));
}

#[test]
fn active_stop_does_not_repeat_an_unregistered_agents_saved_report() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_home, repo) = setup(&[("src/lib.rs", LIB)]);
    let on = config::parse("[hooks]\nstop_check = true\n");
    for active in [false, true] {
        let input = json!({"hook_event_name": "SubagentStop", "session_id": "s1", "agent_id": "a1",
            "cwd": repo.path().to_string_lossy(), "stop_hook_active": active,
            "last_assistant_message": "all callers fixed"});
        assert_eq!(hook::run_with(&on, "subagent-stop", &input.to_string(), hook::Harness::Claude), "");
    }
    let reports: i64 = db::open_ro().unwrap().query_row("SELECT COUNT(*) FROM handoff WHERE kind = 'report'", [], |r| r.get(0)).unwrap();
    assert_eq!(reports, 1);
}

#[test]
fn deleting_a_definition_reports_its_remaining_callers() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_home, repo) = setup(&[("src/lib.rs", LIB)]);
    edit(repo.path(), "src/lib.rs", "pub fn compute(a: i32) -> i32 {\n    a * 2\n}\n\n", "");
    let report = run(repo.path());
    assert!(report.blocks(), "{}", check::render(&report));
    let repeat = run(repo.path());
    assert_eq!(sites(&repeat.missed), sites(&report.missed));
}

#[test]
fn a_reference_that_does_not_call_is_not_a_missed_call() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_home, repo) = setup(&[("api.c", "void compute(int old_name) {}\nvoid (*callback)(int) = compute;\n")]);
    edit(repo.path(), "api.c", "compute(int old_name)", "compute(int new_name)");
    let report = run(repo.path());
    assert!(report.missed.is_empty(), "{}", check::render(&report));
}

#[test]
fn changing_a_top_level_call_line_marks_it_touched() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_home, repo) = setup(&[("api.py", "def compute(arg):\n    return arg\n\ncompute(1)\n")]);
    edit(repo.path(), "api.py", "compute(arg)", "compute(arg, extra)");
    edit(repo.path(), "api.py", "compute(1)", "compute(1, 0)");
    let report = run(repo.path());
    assert_eq!(report.certain, 1, "{}", check::render(&report));
    assert!(!report.blocks(), "{}", check::render(&report));
}

#[test]
fn hunks_use_literal_paths_for_tracked_and_untracked_files() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_home, repo) = setup(&[("src/café.rs", LIB)]);
    git(repo.path(), &["config", "core.quotePath", "true"]);
    edit(repo.path(), "src/café.rs", "a * 2", "a * 4");
    fs::write(repo.path().join("src/niño.rs"), "pub fn new_fn() {}").unwrap();
    let hunks = check::hunks(repo.path()).unwrap();
    assert!(hunks.contains_key("src/café.rs") && hunks.contains_key("src/niño.rs"), "{hunks:?}");
}

#[test]
fn a_stale_index_cannot_block_on_replaced_calls() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_home, repo) = setup(&[("src/lib.rs", LIB), ("src/use.rs", "pub fn caller() -> i32 { crate::compute(9) }\n")]);
    edit(repo.path(), "src/use.rs", "crate::compute(9)", "9");
    edit(repo.path(), "src/lib.rs", "a: i32", "a: i64");
    let mut c = db::open_rw().unwrap();
    let p = project::find(&c, &project::locate(repo.path())).unwrap().unwrap();
    let report = check::run(&mut c, &p, repo.path(), false).unwrap();
    assert_eq!(report.certain, 3, "{}", check::render(&report));
}

#[test]
fn replacing_a_removed_functions_import_does_not_block_its_old_caller() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_home, repo) = setup(&[
        ("src/old.rs", "pub fn compute(a: i32) -> i32 { a }\n"),
        ("src/new.rs", "pub fn compute(a: i32) -> i32 { a }\n"),
        ("src/lib.rs", "use crate::old::compute;\npub fn caller() -> i32 { compute(1) }\n"),
    ]);
    fs::remove_file(repo.path().join("src/old.rs")).unwrap();
    edit(repo.path(), "src/lib.rs", "crate::old", "crate::new");
    let report = run(repo.path());
    assert!(!report.blocks(), "{}", check::render(&report));
}

#[cfg(unix)]
#[test]
fn subagent_stop_keeps_the_report_when_check_exceeds_its_deadline() {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    use std::process::Stdio;

    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (home, repo) = setup(&[("src/lib.rs", LIB)]);
    fs::write(home.path().join("config.toml"), "[hooks]\nstop_check = true\n").unwrap();
    let git = home.path().join("git");
    fs::write(&git, "#!/bin/sh\nexec sleep 2\n").unwrap();
    fs::set_permissions(&git, fs::Permissions::from_mode(0o700)).unwrap();
    let path =
        std::env::join_paths(std::iter::once(home.path().to_path_buf()).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())))
            .unwrap();
    let input = json!({"hook_event_name": "SubagentStop", "session_id": "s1", "agent_id": "a1",
        "cwd": repo.path(), "last_assistant_message": "still saved"});
    let mut child = Command::new(env!("CARGO_BIN_EXE_fox"))
        .args(["hook", "subagent-stop", "--harness", "claude"])
        .env("HOME", home.path())
        .env("FOXDB_HOME", home.path())
        .env("FOXDB_BRIEF_DEADLINE_MS", "500")
        .env("PATH", path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input.to_string().as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success() && out.stdout.is_empty(), "{out:?}");
    let report: String = db::open_ro().unwrap().query_row("SELECT body FROM handoff WHERE kind = 'report'", [], |r| r.get(0)).unwrap();
    assert_eq!(report, "still saved");
}

#[test]
fn detects_deletion_of_a_return_type_on_its_own_line() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_home, repo) = setup(&[("src/lib.rs", "pub fn compute()\n-> ()\n{}\npub fn caller() { compute(); }\n")]);
    edit(repo.path(), "src/lib.rs", "-> ()\n", "");
    let report = run(repo.path());
    assert_eq!(sites(&report.missed), ["src/lib.rs:3"], "{}", check::render(&report));
}

#[test]
fn maps_a_removed_functions_caller_before_an_insertion() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_home, repo) = setup(&[("src/lib.rs", "pub fn compute() {}\npub fn caller() { compute(); }\n")]);
    edit(repo.path(), "src/lib.rs", "pub fn compute() {}", "\n\npub fn renamed() {}");
    edit(repo.path(), "src/lib.rs", "compute(); }\n", "compute(); }\n\npub fn added() {}\n");
    let report = run(repo.path());
    assert_eq!(sites(&report.missed), ["src/lib.rs:4"], "{}", check::render(&report));
}

#[test]
fn spacing_around_python_parameters_does_not_change_the_signature() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_home, repo) = setup(&[("api.py", "def leaf(x):\n    return x\n\nleaf(1)\n")]);
    edit(repo.path(), "api.py", "leaf(x)", "leaf( x )");
    let report = run(repo.path());
    assert!(report.changed.is_empty(), "{}", check::render(&report));
    edit(repo.path(), "api.py", "leaf( x )", "leaf(\n    x  # Parameter comment.\n)");
    let report = run(repo.path());
    assert!(report.changed.is_empty(), "{}", check::render(&report));
}

#[test]
fn spacing_inside_a_python_default_still_changes_the_signature() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_home, repo) = setup(&[("api.py", "def leaf(x='a b'):\n    return x\n\nleaf()\n")]);
    edit(repo.path(), "api.py", "'a b'", "'ab'");
    let report = run(repo.path());
    assert_eq!(sites(&report.missed), ["api.py:4"], "{}", check::render(&report));
}

#[test]
fn a_diff_attribute_cannot_hide_a_caller_update() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_home, repo) = setup(&[
        (".gitattributes", "*.py -diff\n"),
        ("api.py", "def leaf(x):\n    return x\n"),
        ("caller.py", "from api import leaf\n\nleaf(1)\n"),
    ]);
    edit(repo.path(), "api.py", "leaf(x)", "leaf(x, y)");
    edit(repo.path(), "caller.py", "leaf(1)", "leaf(1, 0)");
    let report = run(repo.path());
    assert_eq!(report.certain, 1, "{}", check::render(&report));
    assert!(!report.blocks(), "{}", check::render(&report));
}

#[test]
fn an_external_import_rebind_does_not_leave_a_certain_caller_of_the_removed_definition() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_home, repo) = setup(&[("api.py", "def leaf(x):\n    return x\n"), ("caller.py", "from api import leaf\n\nleaf(1)\n")]);
    fs::remove_file(repo.path().join("api.py")).unwrap();
    edit(repo.path(), "caller.py", "from api", "from external_package");
    let report = run(repo.path());
    assert_eq!(report.certain, 0, "{}", check::render(&report));
}

#[test]
fn renamed_calls_are_checked_in_edited_untouched_and_new_files() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let call = "from tally import total\n\ndef report(items):\n    return f\"Total: {total(items)}\"\n";
    let (_home, repo) = setup(&[("tally.py", "def total(items):\n    return sum(items)\n"), ("report.py", call), ("receipt.py", call)]);
    let dir = repo.path();
    edit(dir, "tally.py", "total(items)", "total(items, currency=0)");
    edit(dir, "report.py", "total(items)}", "total(items, currency=0)}");
    assert_eq!(sites(&run(dir).missed), ["receipt.py:4"]);

    edit(dir, "tally.py", "def total", "def sum_items");
    fs::write(dir.join("invoice.py"), call).unwrap();
    git(dir, &["add", "invoice.py"]);
    fs::create_dir(dir.join("tests")).unwrap();
    fs::write(dir.join("tests/test_tally.py"), call).unwrap();
    let expected = ["invoice.py:4", "receipt.py:4", "report.py:4", "tests/test_tally.py:4"];
    let report = run(dir);
    assert_eq!(sites(&report.missed), expected, "{report:?}");
    assert!(report.guesses.is_empty(), "{report:?}");

    fs::remove_file(dir.join("tally.py")).unwrap();
    assert_eq!(sites(&run(dir).missed), expected);
}

#[test]
fn renamed_calls_ignore_rebindings_and_non_calls() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let call = "from tally import total\n\ndef report(items):\n    return total(items)\n";
    let (_home, repo) = setup(&[
        ("tally.py", "def total(items):\n    return sum(items)\n"),
        ("other.py", "def total(items):\n    return len(items)\n"),
        ("caller.py", call),
    ]);
    let dir = repo.path();
    edit(dir, "tally.py", "def total", "def sum_items");
    edit(dir, "caller.py", "from tally import total", "from other import total");
    fs::write(dir.join("local.py"), "def total(items):\n    return len(items)\n\ntotal([])\n").unwrap();
    fs::write(dir.join("outside.py"), "from external_package import total\n\ntotal([])\n").unwrap();
    fs::write(dir.join("words.py"), "# total([])\ntext = 'total([])'\n").unwrap();
    fs::write(dir.join("fixed.py"), "from tally import sum_items\n\nsum_items([])  # total([])\n").unwrap();
    let report = run(dir);
    assert!(report.missed.is_empty() && report.guesses.is_empty(), "{report:?}");
    fs::write(dir.join("caller.py"), call.replace("total", "sum_items")).unwrap();
    let report = run(dir);
    assert!(report.missed.is_empty() && report.guesses.is_empty(), "{report:?}");
}

#[test]
fn renamed_calls_ignore_an_external_import_in_the_defining_file() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_home, repo) = setup(&[("tally.py", "def total(items):\n    return sum(items)\n\ntotal([])\n")]);
    let dir = repo.path();
    fs::write(dir.join("tally.py"), "from external_package import total\n\ndef sum_items(items):\n    return sum(items)\n\ntotal([1])\n")
        .unwrap();
    let report = run(dir);
    assert!(report.missed.is_empty() && report.guesses.is_empty(), "{report:?}");
}

#[test]
fn renamed_calls_ignore_a_shadowing_parameter_and_inner_import() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let call = "from tally import total\n\ndef report(items):\n    placeholder = None\n    return total(items)\n";
    let (_home, repo) = setup(&[("tally.py", "def total(items):\n    return sum(items)\n"), ("report.py", call)]);
    let dir = repo.path();
    edit(dir, "tally.py", "def total", "def sum_items");
    edit(dir, "report.py", "def report(items)", "def report(items, total)");
    let report = run(dir);
    assert!(report.missed.is_empty() && report.guesses.is_empty(), "{report:?}");
    fs::write(dir.join("report.py"), call.replace("placeholder = None", "from external_package import total")).unwrap();
    let report = run(dir);
    assert!(report.missed.is_empty() && report.guesses.is_empty(), "{report:?}");
}

#[test]
fn renamed_calls_keep_javascript_import_certainty_and_follow_aliases() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_home, repo) = setup(&[
        ("tally.js", "export function total(items) { return items.length; }\n"),
        ("barrel.js", "export { total } from './tally.js';\n"),
        ("report.js", "import { total } from './tally.js';\nexport function report() { return total([]); }\n"),
    ]);
    let dir = repo.path();
    edit(dir, "tally.js", "function total", "function totalItems");
    edit(dir, "report.js", "total([])", "total([1])");
    fs::write(dir.join("test_tally.js"), "import { total as calculate } from './barrel.js';\ncalculate([]);\n").unwrap();
    let report = run(dir);
    assert_eq!(sites(&report.missed), ["report.js:2", "test_tally.js:2"], "{report:?}");
    assert!(report.guesses.is_empty(), "{report:?}");
    fs::write(dir.join("replacement.js"), "export const total = () => 1;\n").unwrap();
    edit(dir, "report.js", "./tally.js", "./replacement.js");
    let report = run(dir);
    assert_eq!(sites(&report.missed), ["test_tally.js:2"], "{report:?}");
    assert!(report.guesses.is_empty(), "{report:?}");
}

#[test]
fn renamed_calls_keep_guesses_nonblocking_except_in_strict_mode() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_home, repo) = setup(&[("src/shapes.rs", SHAPES)]);
    let dir = repo.path();
    fs::write(dir.join("src/shapes.rs"), SHAPES.replace("fn area", "fn size").replace("s.area(1)", "s.area(2)")).unwrap();
    let mut report = run(dir);
    assert!(report.missed.is_empty(), "{report:?}");
    assert_eq!(sites(&report.guesses), ["src/shapes.rs:17"], "{report:?}");
    assert!(!report.blocks());
    report.strict = true;
    assert!(report.blocks());
}

#[test]
fn a_cached_check_reports_untouched_callers_of_a_removed_definition() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_home, repo) = setup(&[("api.py", "def leaf(x):\n    return x\n"), ("caller.py", "from api import leaf\n\nleaf(1)\n")]);
    fs::remove_file(repo.path().join("api.py")).unwrap();
    let mut c = db::open_rw().unwrap();
    let p = project::find(&c, &project::locate(repo.path())).unwrap().unwrap();
    let cached = check::run(&mut c, &p, repo.path(), false).unwrap();
    let fresh = check::run(&mut c, &p, repo.path(), true).unwrap();
    assert_eq!(sites(&fresh.missed), ["caller.py:3"], "{}", check::render(&fresh));
    assert_eq!(sites(&cached.missed), sites(&fresh.missed), "{}", check::render(&cached));
}

/// One line with guessed calls of several changed methods prints the same way every time.
#[test]
fn a_line_with_several_changed_targets_has_one_order() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let types: String = ["Square", "Circle"]
        .iter()
        .map(|t| format!("pub struct {t};\nimpl {t} {{\n    pub fn area_of(&self) -> i32 {{ 1 }}\n    pub fn edge_of(&self) -> i32 {{ 1 }}\n    pub fn size_of_it(&self) -> i32 {{ 1 }}\n}}\n"))
        .collect();
    let line = "pub fn total<T: Shape>(s: &T) -> i32 { s.size_of_it() + s.edge_of() + s.area_of() }\n";
    let (_home, repo) = setup(&[("src/lib.rs", &types), ("src/total.rs", line)]);
    fs::write(repo.path().join("src/lib.rs"), types.replace("(&self)", "(&self, k: i32)")).unwrap();
    for _ in 0..8 {
        let r = run(repo.path());
        assert_eq!(r.guesses.len(), 1, "{r:?}");
        assert_eq!(r.guesses[0].targets, ["area_of", "edge_of", "size_of_it"]);
    }
}

#[test]
#[cfg(unix)]
fn head_index_is_reused_until_the_commit_or_indexed_sources_change() {
    use std::os::unix::fs::MetadataExt;

    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (home, repo) = setup(&[("api.py", "def leaf(x):\n    return x\n"), ("caller.py", "from api import leaf\n\nleaf(1)\n")]);
    let api = repo.path().join("api.py");
    fs::remove_file(&api).unwrap();
    let first = run(repo.path());

    let cache_dir = home.path().join("check-head");
    let entries: Vec<_> = fs::read_dir(&cache_dir).expect("HEAD index cache was not created").map(|entry| entry.unwrap().path()).collect();
    assert_eq!(entries.len(), 1);
    let cache = &entries[0];
    let first_file = fs::File::open(cache).unwrap();
    let first_inode = first_file.metadata().unwrap().ino();
    let first_bytes = fs::read(cache).unwrap();
    assert_eq!(sites(&first.missed), ["caller.py:3"]);
    assert_eq!(format!("{:?}", run(repo.path())), format!("{first:?}"));
    assert_eq!(fs::metadata(cache).unwrap().ino(), first_inode);
    assert_eq!(fs::read(cache).unwrap(), first_bytes);

    git(repo.path(), &["commit", "-q", "--allow-empty", "-m", "Advance HEAD"]);
    assert_eq!(format!("{:?}", run(repo.path())), format!("{first:?}"));
    let empty_commit_file = fs::File::open(cache).unwrap();
    let empty_commit_inode = empty_commit_file.metadata().unwrap().ino();
    assert_ne!(empty_commit_inode, first_inode);

    git(repo.path(), &["restore", "api.py"]);
    edit(repo.path(), "caller.py", "leaf(1)", "\nleaf(1)");
    git(repo.path(), &["commit", "-qam", "Move the caller"]);
    fs::remove_file(api).unwrap();
    let after_commit = run(repo.path());
    let second_file = fs::File::open(cache).unwrap();
    let second_inode = second_file.metadata().unwrap().ino();
    assert_ne!(second_inode, empty_commit_inode);
    assert_eq!(sites(&after_commit.missed), ["caller.py:4"]);
    assert_eq!(format!("{:?}", run(repo.path())), format!("{after_commit:?}"));

    fs::write(repo.path().join(".git/info/attributes"), "api.py filter=check-head\n").unwrap();
    git(repo.path(), &["config", "filter.check-head.smudge", "sed 's/def leaf/def twig/'"]);
    let after_filter = run(repo.path());
    assert_eq!(fs::metadata(cache).unwrap().ino(), second_inode);
    assert_eq!(sites(&after_filter.missed), ["caller.py:4"]);
    fs::remove_file(cache).unwrap();
    assert_eq!(format!("{:?}", run(repo.path())), format!("{after_filter:?}"));

    fs::remove_file(repo.path().join(".git/info/attributes")).unwrap();
    assert_eq!(format!("{:?}", run(repo.path())), format!("{after_commit:?}"));
    let restored_file = fs::File::open(cache).unwrap();
    let restored_inode = restored_file.metadata().unwrap().ino();

    let projects = home.path().join("projects");
    fs::create_dir_all(&projects).unwrap();
    let c = db::open_rw().unwrap();
    let p = project::find(&c, &project::locate(repo.path())).unwrap().unwrap();
    fs::write(projects.join(format!("{}.toml", p.name)), "skip = [\"api.py\"]\n").unwrap();
    let after_override = run(repo.path());
    assert_ne!(fs::metadata(cache).unwrap().ino(), restored_inode);
    assert!(after_override.missed.is_empty(), "{}", check::render(&after_override));
    fs::remove_dir_all(cache_dir).unwrap();
    assert_eq!(format!("{:?}", run(repo.path())), format!("{after_override:?}"));
}

#[test]
fn check_rebuilds_an_unusable_head_index() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (home, repo) = setup(&[("api.py", "def leaf(x):\n    return x\n"), ("caller.py", "from api import leaf\n\nleaf(1)\n")]);
    fs::remove_file(repo.path().join("api.py")).unwrap();
    assert_eq!(sites(&run(repo.path()).missed), ["caller.py:3"]);

    let cache = fs::read_dir(home.path().join("check-head")).unwrap().next().unwrap().unwrap().path();
    for damage in ["UPDATE check_head_cache SET project_id = -1", "DROP TABLE ts_ref"] {
        let c = rusqlite::Connection::open(&cache).unwrap();
        c.execute_batch(damage).unwrap();
        drop(c);

        assert_eq!(sites(&run(repo.path()).missed), ["caller.py:3"], "{damage}");
    }
}

#[test]
fn cached_check_rebuilds_head_index_with_missing_file_table() {
    let _serial = SERIAL.lock().unwrap();
    let (home, repo) = setup(&[("api.py", "def leaf(x):\n    return x\n"), ("caller.py", "from api import leaf\n\nleaf(1)\n")]);
    let mut c = db::open_rw().unwrap();
    let p = project::find(&c, &project::locate(repo.path())).unwrap().unwrap();
    let projects = home.path().join("projects");
    fs::create_dir_all(&projects).unwrap();
    fs::write(projects.join(format!("{}.toml", p.name)), "skip = [\"api.py\"]\n").unwrap();
    fs::remove_file(repo.path().join("api.py")).unwrap();
    let first = check::run(&mut c, &p, repo.path(), false).unwrap();
    assert!(first.missed.is_empty(), "{first:?}");

    let cache = fs::read_dir(home.path().join("check-head")).unwrap().next().unwrap().unwrap().path();
    rusqlite::Connection::open(cache).unwrap().execute_batch("DROP TABLE ts_file").unwrap();
    let rebuilt = check::run(&mut c, &p, repo.path(), false).unwrap();
    assert!(rebuilt.missed.is_empty(), "{rebuilt:?}");
}

#[test]
fn cached_python_call_is_only_a_guess_after_a_module_can_rebind_it() {
    let _serial = SERIAL.lock().unwrap();
    let (_home, repo) = setup(&[
        ("origin.py", "def target(a):\n    return a\n"),
        ("caller.py", "import bootstrap\nfrom origin import target\n\ndef caller():\n    return target(1)\n"),
    ]);
    let mut c = db::open_rw().unwrap();
    let p = project::find(&c, &project::locate(repo.path())).unwrap().unwrap();
    edit(repo.path(), "origin.py", "def target(a):", "def target(a, b=0):");
    let initial = check::run(&mut c, &p, repo.path(), true).unwrap();
    assert_eq!(initial.missed.len(), 1, "{initial:?}");
    fs::write(repo.path().join("bootstrap.py"), "import origin\norigin.target = lambda a: 0\n").unwrap();
    let cached = check::run(&mut c, &p, repo.path(), false).unwrap();
    assert!(cached.missed.is_empty(), "{cached:?}");
}

#[test]
fn historical_python_call_is_only_a_guess_when_a_module_was_too_large_to_index() {
    let _serial = SERIAL.lock().unwrap();
    let bootstrap = format!("import origin\norigin.target = lambda a: 0\n#{}\n", "x".repeat(tsindex::MAX_FILE as usize));
    let (_home, repo) = setup(&[
        ("origin.py", "def target(a):\n    return a\n"),
        ("caller.py", "import bootstrap\nfrom origin import target\n\ndef caller():\n    return target(1)\n"),
        ("bootstrap.py", &bootstrap),
    ]);
    fs::remove_file(repo.path().join("origin.py")).unwrap();
    for _ in 0..2 {
        let report = run(repo.path());
        assert!(report.missed.is_empty(), "{report:?}");
        assert_eq!(sites(&report.guesses), ["caller.py:5"]);
    }
}

#[test]
fn cached_check_revalidates_a_typescript_reexport() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_home, repo) = setup(&[
        ("first.ts", "export function first(value: string) { return value; }\n"),
        ("bridge.ts", "export { first } from './first';\n"),
        ("use.ts", "import { first } from './bridge';\nfirst('one');\n"),
    ]);
    edit(repo.path(), "first.ts", "value: string", "value: number");
    let report = run(repo.path());
    assert_eq!(sites(&report.missed), ["use.ts:2"], "{}", check::render(&report));

    edit(repo.path(), "bridge.ts", "export { first } from './first';", "export function first(value: string) { return value; }");
    let mut c = db::open_rw().unwrap();
    let p = project::find(&c, &project::locate(repo.path())).unwrap().unwrap();
    let report = check::run(&mut c, &p, repo.path(), false).unwrap();
    assert!(report.missed.is_empty(), "{}", check::render(&report));
}

#[test]
fn historical_check_rejects_an_unindexed_typescript_resolution_candidate() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let shadow = format!("export function first(value: string) {{ return value; }}\n//{}", " ".repeat(tsindex::MAX_FILE as usize));
    let (_home, repo) = setup(&[
        ("impl.js", "export function first(value) { return value; }\n"),
        ("impl.ts", &shadow),
        ("use.ts", "import { first } from './impl.js';\nfirst('one');\n"),
    ]);
    fs::remove_file(repo.path().join("impl.js")).unwrap();
    let report = run(repo.path());
    assert!(report.missed.is_empty(), "{}", check::render(&report));
}

fn fox_check(home: &Path, dir: &Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_fox"))
        .arg("check")
        .args(args)
        .current_dir(dir)
        .env("HOME", home)
        .env("FOXDB_HOME", home)
        .env("FOXDB_NO_DAEMON", "1")
        .output()
        .unwrap()
}

fn fox_check_text(home: &Path, repo: &Path, args: &[&str]) -> (Option<i32>, String) {
    let out = fox_check(home, repo, args);
    (out.status.code(), format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)))
}

const SQUARE_SIG: (&str, &str) =
    ("pub fn area(&self, k: i32) -> i32 {\n        k\n", "pub fn area(&self, k: i64) -> i32 {\n        k as i32\n");

#[test]
fn strict_exits_3_when_only_a_guessed_caller_is_untouched() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (home, repo) = setup(&[("src/shapes.rs", SHAPES)]);
    edit(repo.path(), "src/shapes.rs", SQUARE_SIG.0, SQUARE_SIG.1);
    let (code, text) = fox_check_text(home.path(), repo.path(), &[]);
    assert_eq!(code, Some(0), "{text}");
    let (code, text) = fox_check_text(home.path(), repo.path(), &["--strict"]);
    assert_eq!(code, Some(3), "{text}");
    assert!(text.starts_with("fox check: strict; 1 guessed callers of the changed definitions are not in the diff\n"), "{text}");
    assert!(text.contains("guessed callers not in the diff (blocking with --strict):\n  src/shapes.rs:17 "), "{text}");
}

#[test]
fn strict_passes_once_the_guessed_caller_is_in_the_diff() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (home, repo) = setup(&[("src/shapes.rs", SHAPES)]);
    edit(repo.path(), "src/shapes.rs", SQUARE_SIG.0, SQUARE_SIG.1);
    edit(repo.path(), "src/shapes.rs", "s.area(1)", "s.area(1) + 0");
    let (code, text) = fox_check_text(home.path(), repo.path(), &["--strict"]);
    assert_eq!(code, Some(0), "{text}");
    assert!(!text.contains("guessed callers"), "{text}");
}

#[test]
fn default_output_is_the_same_with_strict_support() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_home, repo) = setup(&[("src/shapes.rs", SHAPES)]);
    edit(repo.path(), "src/shapes.rs", SQUARE_SIG.0, SQUARE_SIG.1);
    let out = check::render(&run(repo.path()));
    assert!(out.starts_with("fox check: ok; the changed definitions have no certain callers\nchanged: "), "{out}");
    assert!(out.contains("\nguessed callers not in the diff (not blocking; confirm the ones that matter):\n  src/shapes.rs:17 "), "{out}");
    let (_home, repo) = setup(&[("src/lib.rs", LIB)]);
    edit(repo.path(), "src/lib.rs", "compute(a: i32)", "compute(a: i32, b: i32)");
    assert!(
        check::render(&run(repo.path())).starts_with("fox check: 3 of 3 certain callers of the changed definitions are not in the diff\n")
    );
    for call in ["compute(1)", "compute(2)", "compute(3)"] {
        edit(repo.path(), "src/lib.rs", call, &call.replace(')', ", 0)"));
    }
    assert!(
        check::render(&run(repo.path())).starts_with("fox check: ok; all 3 certain callers of the changed definitions are in the diff\n")
    );
}

#[test]
fn stop_hook_does_not_block_on_guessed_callers() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_home, repo) = setup(&[("src/shapes.rs", SHAPES)]);
    edit(repo.path(), "src/shapes.rs", SQUARE_SIG.0, SQUARE_SIG.1);
    let on = config::parse("[hooks]\nstop_check = true\n");
    assert_eq!(hook::run_with(&on, "stop", &stop_input(repo.path(), false), hook::Harness::Claude), "");
}

#[test]
fn strict_json_says_why_it_blocks() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (home, repo) = setup(&[("src/shapes.rs", SHAPES)]);
    edit(repo.path(), "src/shapes.rs", SQUARE_SIG.0, SQUARE_SIG.1);
    let (code, v) = check_json(home.path(), repo.path(), &["--strict"]);
    assert_eq!((code, &v["untouched"]), (Some(3), &json!([])), "{v}");
    assert_eq!(v["strict"], json!({"blocked_by": ["guessed_callers"], "unchecked": 0}), "{v}");
    edit(repo.path(), "src/shapes.rs", "s.area(1)", "s.area(1) + 0");
    let (code, v) = check_json(home.path(), repo.path(), &["--strict"]);
    assert_eq!((code, &v["strict"]), (Some(0), &json!({"blocked_by": [], "unchecked": 0})), "{v}");
    assert!(check_json(home.path(), repo.path(), &[]).1.get("strict").is_none());
}

#[test]
fn strict_blocks_on_a_call_left_out_because_its_file_changed() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (home, repo) = setup(&[("src/lib.rs", LIB)]);
    fix_two_of_three(repo.path());
    edit(repo.path(), "src/lib.rs", "compute(3)", "compute(3, 0)");
    let (code, text) = fox_check_text(home.path(), repo.path(), &["--strict"]);
    assert_eq!(code, Some(0), "{text}");
    edit(repo.path(), "src/lib.rs", "compute(3, 0)", "compute(3, 9)");
    let (code, text) = fox_check_text(home.path(), repo.path(), &["--strict", "--no-fresh"]);
    assert_eq!(code, Some(3), "{text}");
    assert!(!text.contains("ok;") && text.contains("could not be checked"), "{text}");
    let (_, v) = check_json(home.path(), repo.path(), &["--strict", "--no-fresh"]);
    assert_eq!(v["strict"]["blocked_by"], json!(["unchecked_calls"]), "{v}");
}

#[test]
fn strict_blocks_on_calls_to_a_removed_definition_that_share_a_line() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (home, repo) = setup(&[
        ("src/lib.rs", "pub mod user;\n\npub fn compute(a: i32) -> i32 {\n    a\n}\n"),
        ("src/user.rs", "use crate::compute;\n\npub fn both() -> i32 {\n    compute(1) + compute(2)\n}\n"),
    ]);
    edit(repo.path(), "src/lib.rs", "compute(", "calculate(");
    let (code, text) = fox_check_text(home.path(), repo.path(), &["--strict"]);
    assert_eq!(code, Some(3), "{text}");
    assert!(!text.contains("ok;") && text.contains("could not be checked"), "{text}");
    edit(repo.path(), "src/user.rs", "compute(1) + compute(2)", "calculate(1) + calculate(2)");
    edit(repo.path(), "src/user.rs", "crate::compute", "crate::calculate");
    let (code, text) = fox_check_text(home.path(), repo.path(), &["--strict"]);
    assert_eq!(code, Some(0), "{text}");
}

const SHAPES_LIB: &str = "pub mod user;\n\npub struct Square;\npub struct Circle;\n\nimpl Square {\n    pub fn area_of(&self, k: i32) -> i32 {\n        k\n    }\n}\n\nimpl Circle {\n    pub fn area_of(&self, k: i32) -> i32 {\n        k\n    }\n}\n";
const SHAPES_USER: &str =
    "use crate::Square;\n\npub fn make() -> Square {\n    Square\n}\n\npub fn total() -> i32 {\n    let s = make();\n    s.area_of(1)\n}\n";

#[test]
fn strict_blocks_on_a_removed_definitions_guess_that_now_resolves_elsewhere() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (home, repo) = setup(&[("src/lib.rs", SHAPES_LIB), ("src/user.rs", SHAPES_USER)]);
    edit(repo.path(), "src/lib.rs", "impl Square {\n    pub fn area_of(&self, k: i32) -> i32 {\n        k\n    }\n}\n\n", "");
    let (code, default) = fox_check_text(home.path(), repo.path(), &[]);
    assert_eq!(code, Some(0), "{default}");
    assert!(default.contains("  src/user.rs:9 "), "{default}");
    let (code, text) = fox_check_text(home.path(), repo.path(), &["--strict"]);
    assert_eq!(code, Some(3), "{text}");
    assert!(text.contains("guessed callers that may need updates (blocking with --strict):\n  src/user.rs:9 "), "{text}");
}

const GO_STORE: &str = "package store\n\ntype Store struct {\n\tdata map[string]string\n}\n\nfunc New() *Store {\n\treturn &Store{data: map[string]string{}}\n}\n\nfunc (s *Store) Put(key string, val string) {\n\ts.data[key] = val\n}\n\ntype AuditStore struct {\n\t*Store\n}\n";
const GO_SVC: &str = "package svc\n\nimport \"example.com/fx/store\"\n\nfunc Audit() {\n\ta := store.AuditStore{Store: store.New()}\n\ta.Put(\"audit\", \"1\")\n}\n";

#[test]
fn a_moved_definition_that_its_module_still_exports_blocks_nothing() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let app = "from pkg.core import load\n\n\ndef go():\n    return load(1)\n";
    let python = [("pkg/__init__.py", ""), ("pkg/core.py", "def load(a):\n    return a\n\n\ndef k():\n    pass\n"), ("app.py", app)];
    let rest = "\n\ndef k():\n    return load(2)\n";
    for (code, top) in [
        (0, "from .new import load\n"),
        (0, "from pkg.new import load\n"),
        (0, "from pkg.new import fetch as load\n"),
        (0, "from .new import *\n"),
        (3, "import pkg.new\n"),
    ] {
        let (home, repo) = setup(&python);
        fs::write(repo.path().join("pkg/new.py"), "def load(a):\n    return a\n\n\ndef fetch(a):\n    return a\n").unwrap();
        fs::write(repo.path().join("pkg/core.py"), format!("{top}{rest}")).unwrap();
        let (got, text) = fox_check_text(home.path(), repo.path(), &[]);
        assert_eq!(got, Some(code), "{top}{text}");
    }
    let script =
        [("a.ts", "export function load(a: number) { return a }\n"), ("b.ts", "import { load } from './a'\nexport const x = load(1)\n")];
    for (code, text) in
        [(0, "function load2(a: number) { return a }\nexport { load2 as load }\n"), (3, "export function load2(a: number) { return a }\n")]
    {
        let (home, repo) = setup(&script);
        fs::write(repo.path().join("a.ts"), text).unwrap();
        let (got, out) = fox_check_text(home.path(), repo.path(), &[]);
        assert_eq!(got, Some(code), "{text}{out}");
    }
}

/// Applies `edits` to a project of `files` and compares the check with `want`: `block`, `pass`, or
/// what a guessed row says.
fn judged(files: &[(&str, &str)], edits: &[(&str, &str)], want: &str) {
    let (home, repo) = setup(files);
    for (path, text) in edits {
        fs::write(repo.path().join(path), text).unwrap();
    }
    let (code, out) = fox_check_text(home.path(), repo.path(), &[]);
    assert_eq!(code, Some(if want == "block" { 3 } else { 0 }), "{edits:?}\n{out}");
    match want {
        "block" => {}
        "pass" => assert!(!out.contains("guessed callers"), "{edits:?}\n{out}"),
        reason => assert!(out.contains("guessed callers") && out.contains(reason), "{edits:?}\n{out}"),
    }
}

#[test]
fn a_python_name_bound_again_is_followed_to_what_it_means_now() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let rest = "\n\ndef k():\n    pass\n";
    let files = [
        ("pkg/__init__.py", ""),
        ("pkg/core.py", &*format!("def load(a, b=1):\n    return a\n{rest}")),
        ("app.py", "from pkg.core import load\n\n\ndef go():\n    return load(1)\n"),
    ];
    let same = "def load(a, b=1):\n    return a\n";
    let import = "from .new import load\n";
    for (top, new, want) in [
        (import, same, "pass"),
        (import, "def load(a, b=1, *, c=None):\n    return a\n", "pass"),
        (import, "def load(a, b=1) -> int:\n    return a\n", "pass"),
        ("from .new import *\n", same, "pass"),
        ("from .new import fetch as load\n", "def fetch(a, b=1):\n    return a\n", "pass"),
        ("from .new import fetch\nload = fetch\n", "def fetch(a, b=1):\n    return a\n", "pass"),
        ("try:\n    from .new import load\nexcept ImportError:\n    raise\n", same, "pass"),
        (import, "from .deep import load\n", "pass"),
        (import, "def load(a, b):\n    return a\n", "block"),
        (import, "def load(a, b=1, *, c):\n    return a\n", "block"),
        (import, "def load(b, a=1):\n    return a\n", "block"),
        (import, "async def load(a, b=1):\n    return a\n", "block"),
        (import, "def other(a, b=1):\n    return a\n", "block"),
        ("from .new import *\n", "def other(a, b=1):\n    return a\n", "block"),
        ("from .new import fetch as load\n", "def fetch(a, b):\n    return a\n", "block"),
        ("load = None\n", "", "block"),
        ("for load in ():\n    pass\n", "", "block"),
        ("from . import new as load\n", same, "block"),
        ("from typing import TYPE_CHECKING\nif TYPE_CHECKING:\n    from .new import load\n", same, "block"),
        ("from .new import load\ndel load\n", same, "block"),
        ("from .new import load\nload = 1\n", same, "block"),
        ("try:\n    from .new import load\nexcept ImportError:\n    load = None\n", same, "condition"),
        ("from .new import load\n", "def load(a, c=1):\n    return a\n", "another name"),
        ("from .new import load\n", "import functools\n\n\n@functools.cache\ndef load(a, b=1):\n    return a\n", "decorator"),
        ("from outside import load\n", "", "outside the project"),
        ("import functools\nfrom .new import load\nload = functools.partial(load)\n", same, "cannot follow"),
        ("def __getattr__(name):\n    return print\n", "", "__getattr__"),
    ] {
        let deep = ("pkg/deep.py", same);
        judged(&files, &[("pkg/core.py", &format!("{top}{rest}")), ("pkg/new.py", new), deep], want);
    }
}

#[test]
fn a_typescript_export_that_means_something_else_is_judged_by_its_signature() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let k = "export const k = 1\n";
    let files = [
        ("a.ts", &*format!("export function load(a: number) {{ return a }}\n{k}")),
        ("b.ts", "import { load } from './a'\nexport const x = load(1)\n"),
        ("d.ts", "import { load as other } from './a'\nexport const y = other(1)\n"),
    ];
    let new = "export function load(a: number, b: string) { return a }\n";
    let same = "export function load(n: number, b?: string): number { return n }\n";
    for (text, c, want) in [
        ("function load2(a: number) { return a }\nexport { load2 as load }\n", "", "pass"),
        ("const load2 = (a: number) => a\nexport { load2 as load }\n", "", "pass"),
        ("export { load } from './c'\n", same, "pass"),
        ("import { load } from './c'\nexport { load }\n", same, "pass"),
        ("function load2(a: number, b: string) { return a }\nexport { load2 as load }\n", "", "block"),
        ("export { load } from './c'\n", new, "block"),
        ("import { load } from './c'\nexport { load }\n", new, "block"),
        ("export { load } from './c'\n", "export const other = 1\n", "block"),
        ("function load(a: number) { return a }\n", "", "block"),
        ("export const load = null\n", "", "block"),
        ("export type load = number\n", "", "block"),
        ("export default load\nfunction load(a: number) { return a }\n", "", "block"),
        ("export * from './c'\n", same, "export *"),
        ("export { load } from 'lib'\n", "", "outside the project"),
        ("import { load as l } from './c'\nexport const load = memo(l)\n", same, "cannot follow"),
        ("export { load } from './c'\n", "export function load(a: Id) { return a }\n", "type"),
        ("export { load } from './c'\n", "export function load(a: string) { return a }\n", "block"),
    ] {
        judged(&files, &[("a.ts", &format!("{text}{k}")), ("c.ts", c)], want);
    }
    judged(
        &[("a.ts", "export function load(a: number) { return a }\nexport const x = load(1)\n")],
        &[("a.ts", "function load(a: number) { return a }\nexport const x = load(1)\n")],
        "pass",
    );
    judged(&files, &[("a.ts", "function load(a: number) { return a }\n")], "block");
}

#[test]
fn a_go_caller_without_build_limits_blocks_when_every_variant_changed() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let load = "package a\n\nfunc Load(n int) int { return n }\n";
    let changed = "package a\n\nfunc Load(n int, s string) int { return n }\n";
    let user = "package b\n\nimport \"example.com/fx/a\"\n\nfunc Go() int { return a.Load(1) }\n";
    let near = "package a\n\nfunc Near() int { return Load(1) }\n";
    let base = [("go.mod", "module example.com/fx\n\ngo 1.22\n"), ("b/b.go", user), ("a/near.go", near)];
    let tag = "//go:build linux\n\n";
    let (tagged, tagged_change) = (format!("{tag}{load}"), format!("{tag}{changed}"));
    let one = [&base[..], &[("a/a.go", &*tagged)]].concat();
    judged(&one, &[("a/a.go", &tagged_change)], "block");
    judged(&one, &[("a/a.go", &format!("{tag}package a\n"))], "block");
    let two = [&base[..], &[("a/a_linux.go", load), ("a/a_windows.go", load)]].concat();
    judged(&two, &[("a/a_linux.go", changed), ("a/a_windows.go", changed)], "block");
    judged(&two, &[("a/a_linux.go", changed)], "guess");
    let other = "//go:build !linux\n\npackage a\n\nvar Load = other\n";
    let near = format!("//go:build !linux\n\n{near}");
    judged(&[base[0], ("a/a.go", &tagged), ("a/b.go", other), ("a/use.go", &near)], &[("a/a.go", &tagged_change)], "guess");
}

#[test]
fn a_go_builtin_is_no_caller_of_a_method_of_its_name() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let source = "package a\n\ntype T struct{}\n\nfunc (T) close() {}\n\nfunc Go(c chan int) { close(c) }\n";
    let (home, repo) = setup(&[("go.mod", "module example.com/fx\n\ngo 1.22\n"), ("a/a.go", source)]);
    edit(repo.path(), "a/a.go", "close() {}", "close(force bool) {}");
    let (code, text) = fox_check_text(home.path(), repo.path(), &[]);
    assert_eq!(code, Some(0), "{text}");
}

#[test]
fn go_promoted_method_caller_blocks_the_check() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (home, repo) = setup(&[("go.mod", "module example.com/fx\n\ngo 1.22\n"), ("store/store.go", GO_STORE), ("svc/svc.go", GO_SVC)]);
    edit(repo.path(), "store/store.go", "Put(key string, val string) {", "Put(key string, val string, ttl int) {");
    let (code, text) = fox_check_text(home.path(), repo.path(), &[]);
    assert_eq!(code, Some(3), "{text}");
    assert!(text.contains("svc/svc.go:7 "), "{text}");
}

#[test]
fn go_interface_call_is_guessed_when_an_implementation_signature_changes() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let source = "package store\n\ntype Putter interface { Put(key string) }\n\ntype Store struct{}\n\nfunc (Store) Put(key string) {}\n\nfunc use(p Putter) { p.Put(\"a\") }\n";
    let (home, repo) = setup(&[("go.mod", "module example.com/fx\n\ngo 1.22\n"), ("store.go", source)]);
    edit(repo.path(), "store.go", "func (Store) Put(key string)", "func (Store) Put(key string, ttl int)");
    let (code, json) = check_json(home.path(), repo.path(), &["--strict"]);
    assert_eq!(code, Some(3), "{json}");
    assert_eq!(json["certain_callers"], 0, "{json}");
    assert_eq!(json["guessed"][0]["path"], "store.go", "{json}");
    assert_eq!(json["guessed"][0]["line"], 9, "{json}");
}

/// `fox check --json` with `args`: the exit code and the one JSON line it printed.
fn check_json(home: &Path, repo: &Path, args: &[&str]) -> (Option<i32>, Value) {
    let out = fox_check(home, repo, &[&["--json"], args].concat());
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.ends_with('\n') && text.matches('\n').count() == 1, "{text:?} {}", String::from_utf8_lossy(&out.stderr));
    let v: Value = serde_json::from_str(&text).unwrap_or_else(|e| panic!("{e}: {text:?}"));
    (out.status.code(), v)
}

fn handle_of(name: &str) -> String {
    let id: i64 = db::open_ro()
        .unwrap()
        .query_row("SELECT id FROM node WHERE kind = 'symbol' AND source = 'treesitter' AND name = ?1", [name], |r| r.get(0))
        .unwrap();
    format!("c:{id:x}")
}

fn fix_two_of_three(repo: &Path) {
    edit(repo, "src/lib.rs", "compute(a: i32)", "compute(a: i32, b: i32)");
    edit(repo, "src/lib.rs", "compute(1)", "compute(1, 0)");
    edit(repo, "src/lib.rs", "compute(2)", "compute(2, 0)");
}

#[test]
fn text_output_is_unchanged() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (home, repo) = setup(&[("src/lib.rs", LIB), ("src/shapes.rs", SHAPES)]);
    fix_two_of_three(repo.path());
    edit(
        repo.path(),
        "src/shapes.rs",
        "pub fn area(&self, k: i32) -> i32 {\n        k\n",
        "pub fn area(&self, k: i64) -> i32 {\n        k as i32\n",
    );
    let out = fox_check(home.path(), repo.path(), &[]);
    assert_eq!(out.status.code(), Some(3));
    let expected = format!(
        "fox check: 1 of 3 certain callers of the changed definitions are not in the diff\n\
         changed: compute src/lib.rs:1, Square.area src/shapes.rs:5\n  \
         src/lib.rs:14 third {} calls compute\n\
         guessed callers not in the diff (not blocking; confirm the ones that matter):\n  \
         src/shapes.rs:17 total {} calls area guess 1 of 2\n",
        handle_of("third"),
        handle_of("total"),
    );
    assert_eq!(String::from_utf8(out.stdout).unwrap(), expected);
    // The docs example in docs/usage.md "Check JSON" is this answer.
    let (_, v) = check_json(home.path(), repo.path(), &[]);
    assert_eq!(
        notes(&v),
        [
            "1 guessed caller is neither a proven caller nor a proven non-caller.",
            "4 lines name `compute`: 3 calls, 1 definition; all accounted for in indexed Rust code, so the list is complete",
            "3 lines name `area`: 1 call (1 guessed), 1 definition, 1 in 1 same-name definition elsewhere; may be incomplete: 1 line reaches the target only through a guess by name (marked guess); confirm it",
        ]
    );
}

#[test]
fn json_lists_the_missed_caller_and_exits_3() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (home, repo) = setup(&[("src/lib.rs", LIB)]);
    fix_two_of_three(repo.path());
    let (code, v) = check_json(home.path(), repo.path(), &[]);
    assert_eq!(code, Some(3), "{v}");
    assert_eq!(
        v,
        json!({
            "version": 1,
            "changed": [{"name": "compute", "path": "src/lib.rs", "line": 1}],
            "certain_callers": 3,
            "untouched": [{"path": "src/lib.rs", "line": 14, "caller": "third", "handle": handle_of("third"),
                           "targets": ["compute"], "certainty": "certain"}],
            "guessed": [],
            "coverage": {"complete": true, "notes": v["coverage"]["notes"].clone()},
            "stale": false,
        })
    );
}

#[test]
fn json_for_a_complete_edit_exits_0() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (home, repo) = setup(&[("src/lib.rs", LIB)]);
    fix_two_of_three(repo.path());
    edit(repo.path(), "src/lib.rs", "compute(3)", "compute(3, 0)");
    let (code, v) = check_json(home.path(), repo.path(), &[]);
    assert_eq!(code, Some(0), "{v}");
    assert_eq!(v["certain_callers"], 3);
    assert_eq!(v["untouched"], json!([]));
    assert_eq!((&v["coverage"]["complete"], &v["stale"]), (&json!(true), &json!(false)), "{v}");
}

#[test]
fn json_without_a_signature_change_is_empty_and_complete() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (home, repo) = setup(&[("src/lib.rs", LIB)]);
    edit(repo.path(), "src/lib.rs", "a * 2", "a * 4");
    let (code, v) = check_json(home.path(), repo.path(), &[]);
    assert_eq!(code, Some(0));
    assert_eq!(
        v,
        json!({"version": 1, "changed": [], "certain_callers": 0, "untouched": [], "guessed": [],
               "coverage": {"complete": true, "notes": []}, "stale": false})
    );
}

#[test]
fn json_guess_between_candidates_counts_them_and_is_not_complete() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (home, repo) = setup(&[("src/shapes.rs", SHAPES)]);
    edit(
        repo.path(),
        "src/shapes.rs",
        "pub fn area(&self, k: i32) -> i32 {\n        k\n",
        "pub fn area(&self, k: i64) -> i32 {\n        k as i32\n",
    );
    let (code, v) = check_json(home.path(), repo.path(), &[]);
    assert_eq!(code, Some(0), "{v}");
    assert_eq!(v["changed"], json!([{"name": "Square.area", "path": "src/shapes.rs", "line": 5}]));
    assert_eq!(
        v["guessed"],
        json!([{"path": "src/shapes.rs", "line": 17, "caller": "total", "handle": handle_of("total"), "targets": ["area"],
                "certainty": "guessed", "candidates": 2}])
    );
    assert_eq!(v["coverage"]["complete"], false, "{v}");
    assert!(!v["coverage"]["notes"].as_array().unwrap().is_empty(), "{v}");
}

#[test]
fn json_guess_by_name_has_null_candidates() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (home, repo) = setup(&[
        ("origin.py", "def target(a):\n    return a\n"),
        ("caller.py", "import bootstrap\nfrom origin import target\n\ndef caller():\n    return target(1)\n"),
    ]);
    edit(repo.path(), "origin.py", "def target(a):", "def target(a, b=0):");
    assert_eq!(fox_check(home.path(), repo.path(), &[]).status.code(), Some(3));
    fs::write(repo.path().join("bootstrap.py"), "import origin\norigin.target = lambda a: 0\n").unwrap();
    let (code, v) = check_json(home.path(), repo.path(), &["--no-fresh"]);
    assert_eq!(code, Some(0), "{v}");
    let row = &v["guessed"][0];
    assert_eq!((&row["path"], &row["line"], &row["certainty"]), (&json!("caller.py"), &json!(5), &json!("guessed")), "{v}");
    assert_eq!(row.get("candidates"), Some(&Value::Null), "{v}");
    assert_eq!((&v["coverage"]["complete"], &v["stale"]), (&json!(false), &json!(true)), "{v}");
}

#[test]
fn json_top_level_use_has_null_caller_and_handle() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (home, repo) = setup(&[("api.py", "def compute(arg):\n    return arg\n\ncompute(1)\n")]);
    edit(repo.path(), "api.py", "compute(arg)", "compute(arg, extra)");
    let (code, v) = check_json(home.path(), repo.path(), &[]);
    assert_eq!(code, Some(3), "{v}");
    assert_eq!(
        v["untouched"],
        json!([{"path": "api.py", "line": 4, "caller": null, "handle": null, "targets": ["compute"], "certainty": "certain"}])
    );
}

#[test]
fn json_site_calling_two_changed_definitions_names_both() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (home, repo) = setup(&[(
        "src/lib.rs",
        "pub fn compute(a: i32) -> i32 { a }\npub fn double(a: i32) -> i32 { a }\npub fn both() -> i32 {\n    compute(1) + double(2)\n}\n",
    )]);
    edit(repo.path(), "src/lib.rs", "compute(a: i32)", "compute(a: i64)");
    edit(repo.path(), "src/lib.rs", "double(a: i32)", "double(a: i64)");
    let (code, v) = check_json(home.path(), repo.path(), &[]);
    assert_eq!(code, Some(3), "{v}");
    let rows = v["untouched"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "{v}");
    let mut targets: Vec<&str> = rows[0]["targets"].as_array().unwrap().iter().map(|t| t.as_str().unwrap()).collect();
    targets.sort_unstable();
    assert_eq!(targets, ["compute", "double"]);
    assert_eq!(v["certain_callers"], 1);
}

#[cfg(unix)]
#[test]
fn json_keeps_paths_with_newlines_colons_and_calls() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let odd = "src/odd\nname.rs";
    let calls = "src/x calls y:2.rs";
    let (home, repo) = setup(&[(odd, LIB), (calls, &LIB.replace("compute", "calc"))]);
    edit(repo.path(), odd, "compute(a: i32)", "compute(a: i64)");
    edit(repo.path(), calls, "calc(a: i32)", "calc(a: i64)");
    let (code, v) = check_json(home.path(), repo.path(), &[]);
    assert_eq!(code, Some(3), "{v}");
    let mut changed: Vec<&str> = v["changed"].as_array().unwrap().iter().map(|c| c["path"].as_str().unwrap()).collect();
    changed.sort_unstable();
    assert_eq!(changed, [odd, calls].iter().copied().collect::<std::collections::BTreeSet<_>>().into_iter().collect::<Vec<_>>());
    let rows: Vec<(&str, i64)> =
        v["untouched"].as_array().unwrap().iter().map(|r| (r["path"].as_str().unwrap(), r["line"].as_i64().unwrap())).collect();
    for path in [odd, calls] {
        assert_eq!(rows.iter().filter(|r| r.0 == path).map(|r| r.1).collect::<Vec<_>>(), [6, 10, 14], "{v}");
    }
}

#[test]
fn json_lists_every_untouched_caller() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut lib = String::from("pub fn compute(a: i32) -> i32 {\n    a * 2\n}\n");
    for n in 0..35 {
        lib.push_str(&format!("\npub fn caller{n}() -> i32 {{\n    compute({n})\n}}\n"));
    }
    let (home, repo) = setup(&[("src/lib.rs", &lib)]);
    edit(repo.path(), "src/lib.rs", "compute(a: i32)", "compute(a: i64)");
    let (code, v) = check_json(home.path(), repo.path(), &[]);
    assert_eq!(code, Some(3));
    assert_eq!(v["untouched"].as_array().unwrap().len(), 35, "{v}");
    let text = String::from_utf8(fox_check(home.path(), repo.path(), &[]).stdout).unwrap();
    assert!(text.contains("  +5 more\n"), "{text}");
}

#[test]
fn json_on_a_stale_index_says_so() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (home, repo) = setup(&[("src/lib.rs", LIB)]);
    edit(repo.path(), "src/lib.rs", "compute(a: i32)", "compute(a: i64)");
    fs::write(repo.path().join("src/more.rs"), "pub fn fourth() -> i32 {\n    crate::compute(4)\n}\n").unwrap();
    let (code, v) = check_json(home.path(), repo.path(), &["--no-fresh"]);
    assert_eq!(code, Some(3), "{v}");
    assert_eq!((&v["coverage"]["complete"], &v["stale"]), (&json!(false), &json!(true)), "{v}");
    assert!(!v["coverage"]["notes"].as_array().unwrap().is_empty(), "{v}");
    let (_, fresh) = check_json(home.path(), repo.path(), &[]);
    assert_eq!(fresh["stale"], false, "{fresh}");
}

#[test]
fn json_for_a_renamed_definition_is_not_complete() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (home, repo) = setup(&[("src/lib.rs", LIB)]);
    edit(repo.path(), "src/lib.rs", "fn compute", "fn renamed");
    let (code, v) = check_json(home.path(), repo.path(), &[]);
    assert_eq!(code, Some(3), "{v}");
    assert_eq!(
        v["changed"],
        json!([{"name": "renamed", "path": "src/lib.rs", "line": 1}, {"name": "compute", "path": "src/lib.rs", "line": 1}])
    );
    assert_eq!(v["untouched"].as_array().unwrap().len(), 3, "{v}");
    assert_eq!(v["coverage"]["complete"], false, "{v}");
}

#[test]
fn json_with_an_unparsed_changed_file_is_not_complete() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (home, repo) = setup(&[("src/lib.rs", LIB)]);
    fix_two_of_three(repo.path());
    edit(repo.path(), "src/lib.rs", "compute(3)", "compute(3, 0)");
    let big = format!("pub fn big(a: i32) -> i32 {{ a }}\n//{}\n", "x".repeat(tsindex::MAX_FILE as usize));
    fs::write(repo.path().join("src/big.rs"), big).unwrap();
    let (code, v) = check_json(home.path(), repo.path(), &[]);
    assert_eq!(code, Some(0), "{v}");
    assert_eq!(v["coverage"]["complete"], false, "{v}");
}

#[test]
fn json_error_prints_no_json_and_exits_1() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (home, _repo) = setup(&[("src/lib.rs", LIB)]);
    let other = tempfile::tempdir().unwrap();
    git(other.path(), &["init", "-q"]);
    let out = fox_check(home.path(), other.path(), &["--json"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty(), "{}", String::from_utf8_lossy(&out.stdout));
    assert!(!out.stderr.is_empty());
}

fn notes(v: &Value) -> Vec<String> {
    v["coverage"]["notes"].as_array().unwrap().iter().map(|n| n.as_str().unwrap().to_string()).collect()
}

fn has_note(v: &Value, part: &str) -> bool {
    notes(v).iter().any(|n| n.contains(part))
}

const OVERLOADS: &str = "class A {
    void f(int a) {}
    void f(String s) {}
    void g() {
        f(1);
        f(\"x\");
    }
}
";

#[test]
fn json_deleting_one_overload_is_not_complete() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (home, repo) = setup(&[("A.java", OVERLOADS)]);
    edit(repo.path(), "A.java", "    void f(int a) {}\n", "");
    let (_, v) = check_json(home.path(), repo.path(), &[]);
    assert_eq!(v["coverage"]["complete"], false, "{v}");
    assert!(has_note(&v, "same name"), "{v}");
}

#[test]
fn json_changing_one_overload_to_match_another_is_not_complete() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (home, repo) = setup(&[("A.java", OVERLOADS)]);
    edit(repo.path(), "A.java", "void f(int a) {}", "void f(String s) {}");
    let (_, v) = check_json(home.path(), repo.path(), &[]);
    assert_eq!(v["coverage"]["complete"], false, "{v}");
    assert!(has_note(&v, "same name"), "{v}");
}

#[test]
fn json_for_a_swift_definition_names_the_index_store_limit() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (home, repo) =
        setup(&[("App.swift", "func compute(a: Int) -> Int {\n    return a\n}\n\nfunc caller() -> Int {\n    return compute(a: 1)\n}\n")]);
    edit(repo.path(), "App.swift", "compute(a: Int)", "compute(a: Int, b: Int)");
    let (_, v) = check_json(home.path(), repo.path(), &[]);
    assert_eq!(v["changed"][0]["name"], "compute", "{v}");
    assert_eq!(v["coverage"]["complete"], false, "{v}");
    assert!(has_note(&v, "Swift index-store edges are not used"), "{v}");
}

#[test]
fn json_dropped_index_rows_make_the_answer_stale() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (home, repo) = setup(&[("src/lib.rs", LIB)]);
    edit(repo.path(), "src/lib.rs", "compute(a: i32)", "compute(a: i64)");
    edit(repo.path(), "src/lib.rs", "compute(3)", "compute(3 + 0)");
    let (_, v) = check_json(home.path(), repo.path(), &["--no-fresh"]);
    assert_eq!((&v["coverage"]["complete"], &v["stale"]), (&json!(false), &json!(true)), "{v}");
    assert!(has_note(&v, "1 indexed call was left out because its file changed"), "{v}");
}

#[test]
fn json_counts_a_secret_like_changed_file_as_skipped() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (home, repo) = setup(&[("src/lib.rs", LIB), ("authkey_helper.py", "def helper(a):\n    return a\n")]);
    edit(repo.path(), "authkey_helper.py", "helper(a)", "helper(a, b)");
    let (_, v) = check_json(home.path(), repo.path(), &[]);
    assert_eq!(v["coverage"]["complete"], false, "{v}");
    assert!(has_note(&v, "1 changed source file was not compared"), "{v}");
}

#[cfg(target_os = "linux")]
#[test]
fn json_counts_a_non_utf8_source_path_as_skipped_and_ignores_other_files() {
    use std::os::unix::ffi::OsStrExt;
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (home, repo) = setup(&[("src/lib.rs", LIB)]);
    edit(repo.path(), "src/lib.rs", "a * 2", "a * 4");
    fs::write(repo.path().join(std::ffi::OsStr::from_bytes(b"notes-\xff.bin")), "x").unwrap();
    let (_, v) = check_json(home.path(), repo.path(), &[]);
    assert_eq!(v["coverage"], json!({"complete": true, "notes": []}), "{v}");
    fs::write(repo.path().join(std::ffi::OsStr::from_bytes(b"src/\xff.rs")), "pub fn odd(a: i32) {}\n").unwrap();
    let (_, v) = check_json(home.path(), repo.path(), &[]);
    assert_eq!(v["coverage"]["complete"], false, "{v}");
    assert!(has_note(&v, "1 changed source file was not compared"), "{v}");
}

#[test]
fn json_names_definitions_without_a_parsed_signature() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (home, repo) = setup(&[("src/lib.rs", LIB)]);
    edit(repo.path(), "src/lib.rs", "    a * 2\n", "    a * 2 +\n");
    let (_, v) = check_json(home.path(), repo.path(), &[]);
    assert_eq!(v["coverage"]["complete"], false, "{v}");
    assert!(has_note(&v, "1 definition in changed files has no parsed signature"), "{v}");
}

#[test]
fn text_rows_for_top_level_and_head_only_callers_are_unchanged() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (home, repo) = setup(&[("api.py", "def compute(arg):\n    return arg\n\ncompute(1)\n")]);
    edit(repo.path(), "api.py", "compute(arg)", "compute(arg, extra)");
    let out = fox_check(home.path(), repo.path(), &[]);
    assert_eq!(
        String::from_utf8(out.stdout).unwrap(),
        "fox check: 1 of 1 certain callers of the changed definitions are not in the diff\n\
         changed: compute api.py:1\n  \
         api.py:4 (top) calls compute\n"
    );
    let (home, repo) = setup(&[("src/lib.rs", LIB)]);
    edit(repo.path(), "src/lib.rs", "fn compute", "fn renamed");
    let out = fox_check(home.path(), repo.path(), &[]);
    assert_eq!(
        String::from_utf8(out.stdout).unwrap(),
        "fox check: 3 of 3 certain callers of the changed definitions need updates\n\
         changed: renamed src/lib.rs:1, compute src/lib.rs:1\n  \
         src/lib.rs:6 first calls compute\n  \
         src/lib.rs:10 second calls compute\n  \
         src/lib.rs:14 third calls compute\n"
    );
}

#[test]
fn a_renamed_parameter_no_call_can_name_is_no_signature_change() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    for (path, text, from, to) in [
        ("src/lib.rs", "pub fn leaf(leaf: u8, n: &str) -> u8 { 1 }\npub fn top() { leaf(1, \"\"); }\n", "(leaf: u8, n:", "(_: u8, text:"),
        ("a.go", "package a\n\nfunc leaf(a, b int) (n int) { return 1 }\n\nfunc top() { leaf(1, 2) }\n", "(a, b int) (n", "(x, b int) (m"),
        (
            "A.java",
            "class A {\n  static int leaf(int a, int... b) { return 1; }\n  int top() { return leaf(1, 2); }\n}\n",
            "a, int... b",
            "x, int... y",
        ),
        (
            "a.c",
            "int leaf(int a, char *b, int c[]) { return 1; }\nint top(void) { return leaf(1, 0, 0); }\n",
            "a, char *b, int c[",
            "x, char *y, int[",
        ),
        ("a.cpp", "int leaf(const int& a, int b = 1) { return 1; }\nint top() { return leaf(1); }\n", "a, int b", "x, int y"),
        (
            "a.js",
            "function leaf(a, b = a, ...c) { return 1; }\nfunction top() { return leaf(1); }\n",
            "(a, b = a, ...c)",
            "(x, y = x, ...z)",
        ),
        ("b.js", "const leaf = a => 1;\nfunction top() { return leaf(1); }\n", "a =>", "x =>"),
        (
            "a.ts",
            "function leaf(a: unknown, b?: string): a is string { return true; }\nfunction top() { return leaf(1); }\n",
            "(a: unknown, b?: string): a is",
            "(x: unknown, y?: string): x is",
        ),
        ("a.lua", "function leaf(a, b)\n  return 1\nend\nfunction top()\n  return leaf(1, 2)\nend\n", "(a, b)", "(x, b)"),
        ("a.py", "def leaf(a, /, *b):\n    return 1\n\ndef top():\n    return leaf(1, **{})\n", "(a, /, *b)", "(x, /, *y)"),
        ("a.rb", "def leaf(a, b = a)\n  1\nend\ndef top\n  leaf(1, a: 2)\nend\n", "(a, b = a)", "(x, b = x)"),
        (
            "a.swift",
            "func leaf(_ a: Int, with b: Int) -> Int { return 1 }\nfunc top() -> Int { return leaf(1, with: 2) }\n",
            "_ a: Int, with b",
            "_ x: Int, with y",
        ),
        ("a.dart", "int leaf(int a, [int b = 1]) { return 1; }\nint top() { return leaf(1, 2); }\n", "a, [int b", "x, [int y"),
    ] {
        let (_home, repo) = setup(&[(path, text)]);
        edit(repo.path(), path, from, to);
        let report = run(repo.path());
        assert!(report.changed.is_empty(), "{path}\n{}", check::render(&report));
    }
}

#[test]
fn a_rename_that_moves_or_adds_a_parameter_still_blocks() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    for (path, text, from, to) in [
        ("src/lib.rs", "pub fn leaf(a: u8, b: u8) {}\npub fn top() { leaf(1, 2); }\n", "a: u8, b: u8", "b: u8, a: u8"),
        ("src/lib.rs", "pub fn leaf(a: u8) {}\npub fn top() { leaf(1); }\n", "a: u8", "b: u16"),
        ("a.js", "function leaf() { return 1; }\nfunction top() { return leaf(); }\n", "leaf()", "leaf(a)"),
        ("a.js", "function leaf({ a }) { return 1; }\nfunction top() { return leaf({ a: 1 }); }\n", "{ a }", "{ b }"),
        ("a.py", "def leaf(a, b):\n    return 1\n\ndef top():\n    return leaf(1, 2)\n", "a, b", "b, a"),
        ("a.swift", "func leaf(_ a: Int) -> Int { return 1 }\nfunc top() -> Int { return leaf(1) }\n", "_ a", "a"),
    ] {
        let (_home, repo) = setup(&[(path, text)]);
        edit(repo.path(), path, from, to);
        let report = run(repo.path());
        assert_eq!(report.changed.len(), 1, "{path}: {to}\n{}", check::render(&report));
        // Python and Swift callers can be guesses for other reasons.
        assert_eq!(report.missed.len() + report.guesses.len(), 1, "{path}: {to}\n{}", check::render(&report));
    }
}

#[test]
fn a_renamed_parameter_a_call_can_name_lists_the_calls_with_the_old_name() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    // In each file the calls are, line by line: by position, by the old name, and, where the
    // language has one, a form that does not show the names.
    for (path, text, from, to, named, unread) in [
        (
            "a.py",
            "def leaf(a, b=1):\n    return 1\n\ndef top(kw):\n    leaf(1, b=2)\n    leaf(\n        a=1)\n    leaf(**kw)\n    leaf(*kw)\n",
            "(a, b=1)",
            "(x, b=1)",
            6,
            Some(8),
        ),
        (
            "a.swift",
            "func leaf(a: Int = 1, of b: Int = 1) -> Int { return 1 }\nfunc top() {\n  leaf(a: 1)\n  leaf(of: 2)\n}\n",
            "of b",
            "from b",
            4,
            None,
        ),
        (
            "a.kt",
            "fun leaf(a: Int, b: Int = a): Int { return 1 }\nfun top() {\n  leaf(1, b = 2)\n  leaf(a = 1)\n}\n",
            "(a: Int, b: Int = a)",
            "(x: Int, b: Int = x)",
            4,
            None,
        ),
        (
            "a.cs",
            "class C {\n  static int Leaf(int a, int b = 1) { return 1; }\n  static void Top() {\n    Leaf(1, b: 2);\n    Leaf(a: 1);\n  }\n}\n",
            "int a",
            "int x",
            5,
            None,
        ),
        (
            "a.rb",
            "def leaf(a: 1, b: 2)\n  1\nend\ndef top(kw)\n  leaf b: 2\n  leaf(a: 1)\n  leaf(**kw)\nend\n",
            "(a: 1",
            "(x: 1",
            6,
            Some(7),
        ),
        (
            "a.php",
            "<?php\nfunction leaf($a, $b = 1) { return 1; }\nfunction top($kw) {\n  leaf(1, b: 2);\n  leaf(a: 1);\n  leaf(...$kw);\n}\n",
            "($a",
            "($x",
            5,
            Some(6),
        ),
        (
            "a.scala",
            "object O {\n  def leaf(a: Int)(b: Int): Int = 1\n  def top(): Unit = {\n    leaf(1)(b = 2)\n    leaf(1)(2)\n  }\n}\n",
            "(b: Int)",
            "(x: Int)",
            4,
            None,
        ),
        (
            "a.dart",
            "int leaf(int a, {int b = 1, int c = 1}) { return 1; }\nvoid top() {\n  leaf(1, c: 2);\n  leaf(1, b: 2);\n}\n",
            "int b",
            "int x",
            4,
            None,
        ),
    ] {
        let (_home, repo) = setup(&[(path, text)]);
        edit(repo.path(), path, from, to);
        let report = run(repo.path());
        let shown = check::render(&report);
        let rows = |v: &[check::Site]| v.iter().map(|s| s.line).collect::<Vec<_>>();
        let mut all = [rows(&report.missed), rows(&report.guesses)].concat();
        all.sort_unstable();
        assert_eq!(all, std::iter::once(named).chain(unread).collect::<Vec<_>>(), "{path}\n{shown}");
        assert!(unread.is_none_or(|line| !rows(&report.missed).contains(&line)), "{path}\n{shown}");
        assert_eq!(report.changed.len(), 1, "{path}\n{shown}");
    }
}

#[test]
fn a_python_caller_by_the_old_name_blocks_and_one_by_position_does_not() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_home, repo) = setup(&[
        ("api.py", "def leaf(a):\n    return a\n"),
        ("one.py", "from api import leaf\n\nleaf(1)\n"),
        ("two.py", "from api import leaf\n\nleaf(a=1)\n"),
    ]);
    edit(repo.path(), "api.py", "leaf(a):\n    return a", "leaf(x):\n    return x");
    let report = run(repo.path());
    assert_eq!(sites(&report.missed), ["two.py:3"], "{}", check::render(&report));
    assert!(report.guesses.is_empty());
    edit(repo.path(), "two.py", "a=1", "x=1");
    let report = run(repo.path());
    assert!(!report.blocks() && report.guesses.is_empty(), "{}", check::render(&report));
    assert!(check::render(&report).starts_with("fox check: ok; "), "{}", check::render(&report));
    assert!(check::render(&report).contains("2 calls do not use the old name of a renamed parameter"), "{}", check::render(&report));
}

#[test]
fn a_name_that_leaves_the_keyword_dictionary_affects_the_calls_that_pass_it() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_home, repo) =
        setup(&[("api.py", "def leaf(a, **more):\n    return a\n"), ("one.py", "from api import leaf\n\nleaf(1, x=2)\nleaf(1, y=2)\n")]);
    edit(repo.path(), "api.py", "leaf(a,", "leaf(x,");
    let report = run(repo.path());
    assert_eq!(sites(&report.missed), ["one.py:3"], "{}", check::render(&report));
}

#[test]
fn two_calls_on_a_line_that_differ_are_a_guess() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_home, repo) = setup(&[("api.py", "def leaf(a):\n    return a\n"), ("one.py", "from api import leaf\n\nleaf(leaf(a=1))\n")]);
    edit(repo.path(), "api.py", "leaf(a)", "leaf(x)");
    let report = run(repo.path());
    assert!(report.missed.is_empty(), "{}", check::render(&report));
    assert_eq!(sites(&report.guesses), ["one.py:3"], "{}", check::render(&report));
}

#[test]
fn a_call_form_that_is_read_wrong_would_hide_a_caller() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    // Each file has one call that uses the old name in a less common form.
    for (path, text, from, to, line) in [
        ("a.rb", "def leaf(a: 1)\n  1\nend\ndef top(a)\n  leaf(a:)\nend\n", "(a: 1", "(x: 1", 5),
        ("a.rb", "def leaf(a: 1)\n  1\nend\ndef top\n  leaf :a => 2\nend\n", "(a: 1", "(x: 1", 5),
        (
            "a.cs",
            "class C {\n  static int Leaf(params int[] a) { return 1; }\n  static int Top() {\n    return Leaf(a: null);\n  }\n}\n",
            "int[] a",
            "int[] x",
            4,
        ),
        (
            "a.kt",
            "fun <T> leaf(vararg a: Int, f: () -> Unit) {}\nfun top() {\n  leaf<Int>(a = intArrayOf(1)) { }\n}\n",
            "vararg a",
            "vararg x",
            3,
        ),
        ("a.swift", "func leaf(a: () -> Void, b: () -> Void) {}\nfunc top() {\n  leaf { } b: { }\n}\n", "b: ()", "x: ()", 3),
        ("a.dart", "int leaf({required int a}) => 1;\nint top() {\n  return leaf(a: 1);\n}\n", "int a", "int x", 3),
        ("a.py", "def leaf(*, a):\n    return 1\n\nleaf(\n    a=leaf(a=1),\n)\n", "*, a", "*, x", 4),
    ] {
        let (_home, repo) = setup(&[(path, text)]);
        edit(repo.path(), path, from, to);
        let report = run(repo.path());
        let shown = check::render(&report);
        assert!(report.missed.iter().chain(&report.guesses).any(|s| s.line == line), "{path}\n{text}\n{shown}");
    }
}

#[test]
fn a_renamed_parameter_is_counted_in_json_and_leaves_the_coverage_whole() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (home, repo) = setup(&[("api.py", "def leaf(a):\n    return a\n\nleaf(1)\n")]);
    edit(repo.path(), "api.py", "leaf(a):\n    return a", "leaf(x):\n    return x");
    let (code, v) = check_json(home.path(), repo.path(), &[]);
    assert_eq!(code, Some(0));
    assert_eq!((&v["unaffected"], &v["untouched"], &v["guessed"]), (&json!(1), &json!([]), &json!([])), "{v}");
    assert!(!v["coverage"]["notes"].to_string().contains("not read by the check"), "{v}");
}

#[test]
fn a_call_with_type_arguments_is_a_caller() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let cs = "class C {\n  static int Leaf<T>(int a) { return 1; }\n  static void Top() {\n    Leaf<int>(1);\n    F(Leaf<int, C>(1));\n    C.Leaf<List<int>>(1);\n  }\n  static void Other(C o) {\n    o?.Leaf<int>(1);\n    o?.Leaf(1);\n    F(Leaf < 1, 2 > 1);\n  }\n}\n";
    let dart = "int leaf<T>(int a) => 1;\nvoid top(o) {\n  leaf<int>(1);\n  f(leaf<int, int>(1));\n  var x = leaf<int>;\n}\n";
    for (path, text, lines) in [("a.cs", cs, vec![4, 5, 6, 9, 10]), ("a.dart", dart, vec![3, 4])] {
        let (_home, repo) = setup(&[(path, text)]);
        edit(repo.path(), path, "(int a)", "(int a, int b)");
        let report = run(repo.path());
        let mut listed: Vec<i64> = report.missed.iter().chain(&report.guesses).map(|s| s.line).collect();
        listed.sort_unstable();
        assert_eq!(listed, lines, "{path}\n{}", check::render(&report));
    }
}

#[test]
fn a_call_with_type_arguments_on_an_object_is_a_guess() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let dart = "int leaf<T>(int a) => 1;\nvoid top(o) {\n  o.leaf<int>(1);\n  o?.leaf<int>(1);\n  o..leaf<int>(1);\n  o..leaf(1);\n  o.leaf(1);\n  leaf<int>(1);\n}\n";
    let cs = "class C {\n  int Leaf(int a) { return 1; }\n  void Top(object o) {\n    o.Leaf<int>(1);\n    o?.Leaf<int>(1);\n    this.Leaf<int>(1);\n  }\n}\n";
    for (path, text, certain, guessed) in [("a.dart", dart, 8, vec![3, 4, 5, 6, 7]), ("a.cs", cs, 6, vec![4, 5])] {
        let (_home, repo) = setup(&[(path, text)]);
        edit(repo.path(), path, "(int a)", "(int a, int b)");
        let report = run(repo.path());
        let lines = |v: &[check::Site]| v.iter().map(|s| s.line).collect::<Vec<_>>();
        assert_eq!((lines(&report.missed), lines(&report.guesses)), (vec![certain], guessed), "{path}\n{}", check::render(&report));
    }
}

#[test]
fn an_older_store_reads_dart_and_csharp_files_again() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_home, repo) =
        setup(&[("api.dart", "int leaf<T>(int a) => 1;\n"), ("use.dart", "import 'api.dart';\n\nint top() => leaf<int>(1);\n")]);
    // What the older build stored: no row for the call.
    db::open_rw().unwrap().execute_batch("DELETE FROM ts_ref WHERE name = 'leaf'; PRAGMA user_version = 45;").unwrap();
    edit(repo.path(), "api.dart", "(int a)", "(int a, int b)");
    let report = run(repo.path());
    assert_eq!(
        report.missed.iter().chain(&report.guesses).map(|s| &*s.path).collect::<Vec<_>>(),
        ["use.dart"],
        "{}",
        check::render(&report)
    );
}

#[test]
fn tests_that_start_a_process_are_named_when_a_definition_changed() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (home, repo) = setup(&[
        ("src/lib.rs", LIB),
        (
            "tests/cli.rs",
            "use std::process::Command;\n\n#[test]\nfn runs() { Command::new(env!(\"CARGO_BIN_EXE_demo\")).status().unwrap(); }\n",
        ),
        ("tests/plain.rs", "#[test]\nfn adds() { assert_eq!(Vec::<u8>::new().len(), 0); }\n"),
        ("tests/test_cli.py", "import subprocess\n\ndef test_run():\n    subprocess.run(['demo'])\n"),
        ("src/tool.rs", "pub fn git() { std::process::Command::new(\"git\"); }\n"),
    ]);
    let (_, v) = check_json(home.path(), repo.path(), &[]);
    assert_eq!(v.get("process_tests"), None, "{v}");
    edit(repo.path(), "src/lib.rs", "compute(a: i32)", "compute(a: i32, b: i32)");
    let (_, v) = check_json(home.path(), repo.path(), &[]);
    assert_eq!(v["process_tests"], json!(["tests/cli.rs", "tests/test_cli.py"]), "{v}");
    let text = String::from_utf8(fox_check(home.path(), repo.path(), &[]).stdout).unwrap();
    assert!(text.contains("tests that start the program as a process (tests/cli.rs and 1 more)"), "{text}");
}

#[test]
fn a_new_parameter_leaves_the_old_calls_certain() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    for (path, text, from, to, line) in [
        (
            "p/A.java",
            "class A implements Runnable {\n  void leaf(int a) { }\n  void top(A o) {\n    o.leaf(1);\n  }\n}\n",
            "leaf(int a)",
            "leaf(int a, int b)",
            4,
        ),
        ("a.kt", "class A {\n  fun leaf(a: Int) { }\n  fun top() {\n    leaf(1)\n  }\n}\n", "leaf(a: Int)", "leaf(a: Int, b: Int)", 4),
        (
            "a.cs",
            "class A : IDisposable {\n  void Leaf(int a) { }\n  void Top(A o) {\n    o.Leaf(1);\n  }\n}\n",
            "Leaf(int a)",
            "Leaf(int a, int b)",
            4,
        ),
        (
            "a.swift",
            "class A {\n  func leaf(a: Int) { }\n  func top(o: A) {\n    o.leaf(a: 1)\n  }\n}\n",
            "leaf(a: Int)",
            "leaf(a: Int, b: Int)",
            4,
        ),
        (
            "a.scala",
            "class A {\n  def leaf(a: Int): Int = a\n  def top(o: A): Int = {\n    o.leaf(1)\n  }\n}\n",
            "leaf(a: Int)",
            "leaf(a: Int, b: Int)",
            4,
        ),
    ] {
        // Another class whose method takes what the old call passes.
        let other = (
            format!("q/B.{}", path.rsplit('.').next().unwrap()),
            text.replace("class A", "class B").replace("o: A", "o: Any").replace("A o", "Object o"),
        );
        let (_home, repo) = setup(&[(path, text), (&other.0, &other.1)]);
        edit(repo.path(), path, from, to);
        let report = run(repo.path());
        assert_eq!(sites(&report.missed), [format!("{path}:{line}")], "{}", check::render(&report));
    }
}

#[test]
fn an_old_call_that_now_fits_a_namesake_is_still_listed() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let a = "class A {\n  static void leaf(int a) { }\n}\n";
    let b = "class B {\n  void leaf(int a) { }\n  void own() { leaf(2); }\n}\n";
    let (_home, repo) = setup(&[
        ("A.java", a),
        ("B.java", b),
        ("Use.java", "class Use {\n  void top(Object o) { make(o).leaf(1); }\n  void two(Object o) { make(o).leaf(1, 2); }\n}\n"),
    ]);
    edit(repo.path(), "A.java", "leaf(int a)", "leaf(int a, int b)");
    let report = run(repo.path());
    assert_eq!(
        (sites(&report.missed), sites(&report.guesses)),
        (vec![], vec!["Use.java:2".to_string(), "Use.java:3".into()]),
        "{}",
        check::render(&report)
    );
}
