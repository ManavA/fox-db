//! `fox ready`: one verdict from missed callers, conflicts, stored test runs and stale notes. The
//! real binary runs on small invented repositories; `cargo` is a script that always passes, or
//! fails while the file `fail` lies next to it.

use serde_json::{Value, json};
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

const CARGO: &str = r#"#!/bin/sh
fake=$(dirname "$0")
if [ "$1" = metadata ]; then ps -o ni= -p $$ > "$fake/nice"; sed "s|ROOT|$(pwd -P)|g" "$fake/metadata.json"; exit 0; fi
if [ -f "$fake/fail" ]; then echo "test result: FAILED. 0 passed; 1 failed; 0 ignored"; exit 101; fi
n=0; seen=
for a in "$@"; do [ -n "$seen" ] && n=$((n + 1)); [ "$a" = --exact ] && seen=1; done
[ -n "$seen" ] || n=3
echo "test result: ok. $n passed; 0 failed; 0 ignored"
"#;

const MATH: &str = "pub fn add(a: i32, b: i32) -> i32 {
    a + b
}

pub fn twice(a: i32) -> i32 {
    add(a, a)
}

pub fn alone() -> i32 {
    7
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adds() {
        assert_eq!(add(1, 1), 2);
    }
}
";

struct Lab {
    home: tempfile::TempDir,
}

/// The text `fox_graph` answers in `dir`.
fn over_mcp(lab: &Lab, dir: &Path, arguments: Value) -> String {
    let mut server = lab.command(env!("CARGO_BIN_EXE_fox"), dir).arg("mcp").stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    let ask = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "fox_graph", "arguments": arguments}});
    writeln!(server.stdin.take().unwrap(), "{ask}").unwrap();
    let out = server.wait_with_output().unwrap();
    let answer: Value = serde_json::from_slice(&out.stdout).unwrap();
    answer["result"]["content"][0]["text"].as_str().unwrap().to_string()
}

#[test]
fn an_agent_gets_the_same_verdict_over_mcp() {
    let lab = Lab::feature();
    write(&lab.main(), "src/math.rs", &MATH.replace("add(a: i32, b: i32)", "add(a: i32, b: i32, c: i32)"));
    let shown = lab.fox(&lab.main(), &["ready"]);
    assert_eq!(shown.status.code(), Some(3));
    let answer = over_mcp(&lab, &lab.main(), json!({"rel": "ready"}));
    assert!(answer.starts_with("fox ready: blocked"), "{answer}");
    let shown = String::from_utf8(shown.stdout).unwrap();
    let rest = answer.strip_prefix(shown.trim_end()).unwrap_or_else(|| panic!("{answer}")).trim();
    assert!(rest.starts_with("After a fix or `fox tests --run`, call it again."), "{rest}");
    assert!(rest.contains("the verdict will still say unproven"), "{rest}");
}

#[test]
fn an_agent_gets_the_review_and_the_tests_over_mcp() {
    let lab = Lab::feature();
    write(&lab.main(), "src/math.rs", &MATH.replace("add(a: i32, b: i32)", "add(a: i32, b: i32, c: i32)"));
    let ask = |rel: &str, target: &str| over_mcp(&lab, &lab.main(), json!({"rel": rel, "target": target}));
    let review = ask("review", "");
    assert!(review.contains("  signature src/math.rs:") && review.contains("not updated: "), "{review}");
    let tests = ask("tests", "");
    assert!(tests.contains("certain, nearest first:"), "{tests}");
    assert_eq!(ask("tests", "diff"), tests);
    let run = ask("tests", "--run");
    assert!(run.contains("--run") && !run.contains("passed"), "{run}");
    assert!(!lab.home.path().join("store/test-runs").exists());
}

impl Lab {
    /// An indexed crate `shop` with one commit on `main`.
    fn new() -> Lab {
        let lab = Lab { home: tempfile::tempdir().unwrap() };
        lab.program("cargo", CARGO);
        let metadata = json!({"workspace_root": "ROOT", "packages": [{"name": "shop", "manifest_path": "ROOT/Cargo.toml",
            "targets": [{"name": "shop", "kind": ["lib"], "src_path": "ROOT/src/lib.rs"}]}]});
        fs::write(lab.home.path().join("bin/metadata.json"), metadata.to_string()).unwrap();
        fs::create_dir(lab.main()).unwrap();
        lab.git(&lab.main(), &["init", "-q", "-b", "main"]);
        write(&lab.main(), "Cargo.toml", "[package]\nname = \"shop\"\nversion = \"0.1.0\"\n");
        write(&lab.main(), "src/lib.rs", "pub mod math;\npub mod till;\n");
        write(&lab.main(), "src/math.rs", MATH);
        write(&lab.main(), "src/till.rs", "use crate::math::add;\n\npub fn total() -> i32 {\n    add(1, 2)\n}\n");
        write(&lab.main(), "README.md", "# Shop\n");
        lab.commit(&lab.main());
        assert!(lab.fox(&lab.main(), &["index", "--no-global", "--quiet"]).status.success());
        lab
    }

    /// The same, on the branch `feature`.
    fn feature() -> Lab {
        let lab = Lab::new();
        lab.git(&lab.main(), &["switch", "-q", "-c", "feature"]);
        lab
    }

    fn main(&self) -> PathBuf {
        self.home.path().join("shop")
    }

    fn program(&self, name: &str, text: &str) {
        let path = self.home.path().join("bin").join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, text).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn command(&self, program: &str, dir: &Path) -> Command {
        let mut c = Command::new(program);
        let path = std::env::var_os("PATH").unwrap();
        let path = std::env::join_paths(std::iter::once(self.home.path().join("bin")).chain(std::env::split_paths(&path)));
        c.current_dir(dir)
            .env("HOME", self.home.path())
            .env("FOXDB_HOME", self.home.path().join("store"))
            .env("FOXDB_NO_DAEMON", "1")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("PATH", path.unwrap());
        c
    }

    fn git(&self, dir: &Path, args: &[&str]) -> String {
        let out = self
            .command("git", dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    fn commit(&self, dir: &Path) {
        self.git(dir, &["add", "-A", "."]);
        self.git(dir, &["commit", "-q", "-m", "work"]);
    }

    fn worktree(&self, name: &str) -> PathBuf {
        let dir = self.main().join(".claude/worktrees").join(name);
        self.git(&self.main(), &["worktree", "add", "-q", "-b", name, dir.to_str().unwrap(), "main"]);
        dir
    }

    fn fox(&self, dir: &Path, args: &[&str]) -> Output {
        self.command(env!("CARGO_BIN_EXE_fox"), dir).args(args).output().unwrap()
    }

    /// `fox ready --json`: the exit code and the answer, which never names a path of the machine.
    fn ready(&self, dir: &Path, args: &[&str]) -> (i32, Value) {
        let out = self.fox(dir, &[&["ready", "--json"], args].concat());
        let text = String::from_utf8(out.stdout).unwrap();
        assert!(text.ends_with('\n') && text.matches('\n').count() == 1, "{text:?} {}", String::from_utf8_lossy(&out.stderr));
        assert!(!text.contains(self.home.path().to_str().unwrap()), "{text}");
        (out.status.code().unwrap(), serde_json::from_str(&text).unwrap())
    }

    fn text(&self, dir: &Path) -> String {
        String::from_utf8(self.fox(dir, &["ready"]).stdout).unwrap()
    }

    fn run_tests(&self, dir: &Path, args: &[&str]) -> i32 {
        self.fox(dir, &[&["tests"], args, &["--run"]].concat()).status.code().unwrap()
    }

    fn store(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(self.home.path().join("store/fox.db")).unwrap()
    }
}

fn write(dir: &Path, rel: &str, text: &str) {
    let path = dir.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn edit(dir: &Path, rel: &str, from: &str, to: &str) {
    let text = fs::read_to_string(dir.join(rel)).unwrap();
    assert!(text.contains(from), "{rel} has no {from:?}");
    write(dir, rel, &text.replacen(from, to, 1));
}

fn statuses(v: &Value) -> [&str; 4] {
    ["callers", "radar", "tests", "notes"].map(|part| v[part]["status"].as_str().unwrap())
}

fn commands(v: &Value) -> Vec<&str> {
    v["next"].as_array().unwrap().iter().map(|n| n["command"].as_str().unwrap_or("null")).collect()
}

fn notes(v: &Value) -> String {
    v["coverage"]["notes"].to_string()
}

#[test]
fn a_tested_change_is_ready_until_the_next_edit() {
    let lab = Lab::feature();
    let dir = lab.main();
    edit(&dir, "src/math.rs", "a + b", "b + a");
    let (code, v) = lab.ready(&dir, &[]);
    assert_eq!((code, v["state"].as_str()), (5, Some("unproven")), "{v}");
    assert_eq!(statuses(&v), ["passed", "not_needed", "not_run", "passed"], "{v}");
    assert_eq!((&v["tests"]["selected"], &v["tests"]["certain"], &v["tests"]["at"]), (&json!(1), &json!(1), &Value::Null));
    assert_eq!(commands(&v), ["fox tests diff --run"]);
    assert_eq!((v["branch"].as_str(), v["base_ref"].as_str(), v["dirty"].as_bool()), (Some("feature"), Some("main"), Some(true)));

    assert_eq!(lab.run_tests(&dir, &["diff"]), 0);
    let (code, v) = lab.ready(&dir, &[]);
    assert_eq!((code, v["state"].as_str(), statuses(&v)[2]), (0, Some("ready"), "passed"), "{v}");
    assert!(v["tests"]["at"].is_string() && commands(&v).is_empty(), "{v}");
    let tree = v["tree"].clone();

    lab.commit(&dir);
    let (code, v) = lab.ready(&dir, &[]);
    assert_eq!((code, &v["tree"], v["dirty"].as_bool()), (0, &tree, Some(false)), "{v}");

    edit(&dir, "src/math.rs", "b + a", "b + a + 0");
    let (code, v) = lab.ready(&dir, &[]);
    assert_eq!((code, statuses(&v)[2]), (5, "not_run"), "{v}");
    let text = lab.text(&dir);
    assert!(
        text.starts_with("fox ready: unproven: feature, 1 changed file since main") && text.contains("changed since the last run"),
        "{text}"
    );
}

#[test]
fn renamed_calls_give_check_and_ready_the_same_verdict() {
    let lab = Lab::feature();
    let dir = lab.main();
    let call = "from tally import total\n\ndef report(items):\n    return f\"Total: {total(items)}\"\n";
    write(&dir, "tally.py", "def total(items):\n    return sum(items)\n");
    write(&dir, "report.py", call);
    write(&dir, "receipt.py", call);
    lab.commit(&dir);
    edit(&dir, "report.py", "total(items)}", "total(items, currency=0)}");
    edit(&dir, "tally.py", "total(items)", "total(items, currency=0)");
    let (code, ready) = lab.ready(&dir, &["--base", "HEAD"]);
    assert_eq!((code, &ready["callers"]["untouched"]), (3, &json!(1)), "{ready}");

    edit(&dir, "tally.py", "def total", "def sum_items");
    write(&dir, "test_tally.py", call);
    let (code, ready) = lab.ready(&dir, &["--base", "HEAD"]);
    assert_eq!((code, &ready["callers"]["untouched"]), (3, &json!(3)), "{ready}");
    assert_eq!(ready["callers"]["guessed"], 0, "{ready}");
    let cli = lab.fox(&dir, &["check", "--json"]);
    assert_eq!(cli.status.code(), Some(3));
    let check: Value = serde_json::from_slice(&cli.stdout).unwrap();
    for (row, path) in ready["callers"]["rows"].as_array().unwrap().iter().zip(["receipt.py", "report.py", "test_tally.py"]) {
        assert_eq!(row["path"], path, "{ready}");
    }

    let paths = |rows: &Value| rows.as_array().unwrap().iter().map(|row| row["path"].clone()).collect::<Vec<_>>();
    assert_eq!(paths(&check["untouched"]), paths(&ready["callers"]["rows"]), "{check}");

    write(&dir, "receipt.py", &call.replace("total", "sum_items"));
    write(&dir, "other.py", "def total(items, currency=0):\n    return len(items)\n");
    write(&dir, "report.py", &call.replace("from tally", "from other"));
    write(&dir, "test_tally.py", "# total([])\ntext = 'total([])'\n");
    let (_, ready) = lab.ready(&dir, &["--base", "HEAD"]);
    assert_eq!((statuses(&ready)[0], &ready["callers"]["untouched"]), ("passed", &json!(0)), "{ready}");
}

#[test]
fn renamed_calls_with_unproven_imports_warn_in_ready() {
    let lab = Lab::feature();
    let dir = lab.main();
    write(&dir, "src/tally.py", "def total(items):\n    return sum(items)\n");
    write(&dir, "src/report.py", "from tally import total\n\ntotal([])\n");
    lab.commit(&dir);
    edit(&dir, "src/tally.py", "total(items)", "sum_items(items, currency=0)");
    edit(&dir, "src/report.py", "total([])", "total([], currency=0)");
    write(&dir, "tests/test_tally.py", "from tally import total\n\ntotal([])\n");
    let (code, ready) = lab.ready(&dir, &["--base", "HEAD"]);
    assert_ne!(code, 3, "{ready}");
    assert_eq!(
        (statuses(&ready)[0], &ready["callers"]["untouched"], &ready["callers"]["guessed"]),
        ("warning", &json!(0), &json!(2)),
        "{ready}"
    );
    let cli = lab.fox(&dir, &["check", "--strict", "--json"]);
    assert_eq!(cli.status.code(), Some(3));
    let check: Value = serde_json::from_slice(&cli.stdout).unwrap();
    assert_eq!(check["guessed"].as_array().unwrap().len(), 2, "{check}");
}

#[test]
fn a_missed_caller_blocks_before_and_after_the_commit() {
    let lab = Lab::feature();
    let dir = lab.main();
    edit(&dir, "src/math.rs", "add(a: i32, b: i32)", "add(a: i32, b: i32, c: i32)");
    edit(&dir, "src/math.rs", "add(a, a)", "add(a, a, 0)");
    edit(&dir, "src/math.rs", "add(1, 1)", "add(1, 1, 0)");
    let (code, v) = lab.ready(&dir, &[]);
    assert_eq!((code, v["state"].as_str(), statuses(&v)[0]), (3, Some("blocked"), "failed"), "{v}");
    assert_eq!(v["callers"]["rows"], json!([{"path": "src/till.rs", "line": 4, "caller": "total", "targets": ["add"]}]));
    assert_eq!(commands(&v)[0], "fox check");

    lab.commit(&dir);
    let (code, v) = lab.ready(&dir, &[]);
    assert_eq!((code, &v["callers"]["untouched"], commands(&v)[0]), (3, &json!(1), "fox check --base branch"), "{v}");
    assert_eq!(lab.fox(&dir, &["check"]).status.code(), Some(0));
    let out = lab.fox(&dir, &["check", "--base", "branch", "--json"]);
    let check: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!((out.status.code(), &check["base"], &check["base_ref"]), (Some(3), &v["base"], &json!("main")), "{check}");
    let text = lab.text(&dir);
    assert!(text.contains("src/till.rs:4 total calls add") && text.contains("fox check --base branch"), "{text}");

    edit(&dir, "src/till.rs", "add(1, 2)", "add(1, 2, 3)");
    assert_eq!(statuses(&lab.ready(&dir, &[]).1)[0], "passed");
}

#[test]
fn a_check_of_the_branch_keeps_the_old_index_of_head() {
    let lab = Lab::feature();
    let dir = lab.main();
    edit(&dir, "src/math.rs", "    7\n", "    8\n");
    lab.commit(&dir);
    edit(&dir, "src/math.rs", "pub fn add(", "pub fn plus(");
    let json = |args: &[&str]| lab.fox(&dir, &[&["check", "--json"], args].concat());
    assert_eq!(json(&[]).status.code(), Some(3));
    let cache = lab.home.path().join("store/check-head");
    let list = || {
        let mut names: Vec<_> = fs::read_dir(&cache).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        names.sort();
        names
    };
    assert_eq!(list(), ["1.db"]);
    let head = fs::read(cache.join("1.db")).unwrap();
    assert_eq!(json(&["--base", "branch"]).status.code(), Some(3));
    assert_eq!(list(), ["1-base.db", "1.db"]);
    assert_eq!(fs::read(cache.join("1.db")).unwrap(), head);
}

#[test]
fn a_conflict_with_another_checkout_blocks() {
    let lab = Lab::new();
    let (x, y) = (lab.worktree("x"), lab.worktree("y"));
    edit(&x, "src/math.rs", "alone() -> i32", "alone(n: i32) -> i32");
    write(&y, "src/jobs.rs", "use crate::math::alone;\n\npub fn job() -> i32 {\n    alone()\n}\n");
    edit(&y, "src/lib.rs", "pub mod math;", "pub mod jobs;\npub mod math;");
    let (code, v) = lab.ready(&x, &[]);
    assert_eq!((code, v["state"].as_str(), statuses(&v)[1]), (3, Some("blocked"), "failed"), "{v}");
    assert_eq!(
        (&v["radar"]["checkouts"], &v["radar"]["conflicts"], &v["radar"]["rows"][0]["kind"]),
        (&json!(3), &json!(1), &json!("stale_call"))
    );
    assert_eq!(commands(&v)[0], "fox radar --mine");
}

#[test]
fn a_failed_run_on_this_content_blocks() {
    let lab = Lab::feature();
    let dir = lab.main();
    edit(&dir, "src/math.rs", "a + b", "a - b");
    fs::write(lab.home.path().join("bin/fail"), "").unwrap();
    assert_eq!(lab.run_tests(&dir, &["diff"]), 4);
    let (code, v) = lab.ready(&dir, &[]);
    assert_eq!((code, v["state"].as_str(), statuses(&v)[2]), (3, Some("blocked"), "failed"), "{v}");
    assert_eq!(commands(&v), ["fox tests diff --run"]);
    assert!(lab.text(&dir).contains("src/math.rs tests::adds"));
    // A failed full run stays until a full run passes.
    assert_eq!(lab.run_tests(&dir, &["--all"]), 4);
    assert_eq!(commands(&lab.ready(&dir, &[]).1), ["fox tests --all --run"]);
    fs::remove_file(lab.home.path().join("bin/fail")).unwrap();
    assert_eq!(lab.run_tests(&dir, &["--all"]), 0);
    assert_eq!(lab.ready(&dir, &[]).0, 0);
}

#[test]
fn a_change_no_test_reaches_needs_the_full_tests() {
    let lab = Lab::feature();
    let dir = lab.main();
    edit(&dir, "src/math.rs", "    7\n", "    8\n");
    let (code, v) = lab.ready(&dir, &[]);
    assert_eq!((code, statuses(&v)[2], &v["tests"]["selected"]), (5, "not_run", &json!(0)), "{v}");
    assert_eq!(commands(&v), ["fox tests --all --run"]);
    let why = v["next"][0]["why"].as_str().unwrap();
    assert!(why.contains("cargo test") && why.contains("CI"), "{why}");
    assert_eq!(lab.run_tests(&dir, &["--all"]), 0);
    let (code, v) = lab.ready(&dir, &[]);
    assert_eq!((code, statuses(&v)[2], v["tests"]["complete"].as_bool()), (0, "passed", Some(false)), "{v}");
    assert!(notes(&v).contains("alone (no test found)"), "{v}");
}

#[test]
fn a_partly_tested_change_can_be_ready_and_names_the_rest() {
    let lab = Lab::feature();
    let dir = lab.main();
    edit(&dir, "src/math.rs", "a + b", "b + a");
    edit(&dir, "src/math.rs", "    7\n", "    8\n");
    assert_eq!(lab.run_tests(&dir, &["diff"]), 0);
    let (code, v) = lab.ready(&dir, &[]);
    assert_eq!((code, v["tests"]["complete"].as_bool()), (0, Some(false)), "{v}");
    assert!(notes(&v).contains("CI must cover") && notes(&v).contains("alone"), "{v}");
}

#[test]
fn a_documentation_change_needs_no_tests() {
    let lab = Lab::feature();
    write(&lab.main(), "README.md", "# Shop\n\nSells things.\n");
    let (code, v) = lab.ready(&lab.main(), &[]);
    assert_eq!((code, v["state"].as_str()), (0, Some("ready")), "{v}");
    assert_eq!(statuses(&v), ["not_needed", "not_needed", "not_needed", "passed"], "{v}");
    assert_eq!(v["coverage"], json!({"complete": true, "notes": []}));
}

#[test]
fn a_part_that_fails_is_unknown_and_never_ready() {
    let lab = Lab::feature();
    write(&lab.main(), "README.md", "# Shop\n\nSells things.\n");
    let git = std::env::split_paths(&std::env::var_os("PATH").unwrap()).map(|dir| dir.join("git")).find(|git| git.is_file()).unwrap();
    let script = format!(
        "#!/bin/sh\ncase \" $* \" in *\" worktree list \"*) echo \"cannot read $PWD\" >&2; exit 1;; esac\nexec {} \"$@\"\n",
        git.display()
    );
    lab.program("git", &script);
    let (code, v) = lab.ready(&lab.main(), &[]);
    assert_eq!((code, v["state"].as_str(), statuses(&v)[1]), (5, Some("unproven"), "unknown"), "{v}");
    assert_eq!((&v["radar"]["conflicts"], commands(&v)), (&Value::Null, vec!["fox radar --mine"]), "{v}");
    assert!(notes(&v).contains("radar: not checked"), "{v}");
}

#[test]
fn only_notes_this_change_made_stale_are_listed() {
    let lab = Lab::new();
    let dir = lab.main();
    write(&dir, "docs/till.md", "# Till\n");
    write(
        &dir,
        "CLAUDE.md",
        "- `alone_forever` in `src/math.rs` is old news.\n- `spare_part` in `src/math.rs` returns 9.\n- The till is in docs/till.md.\n- `twice` in `src/math.rs` adds.\n",
    );
    edit(&dir, "src/math.rs", "pub fn alone()", "pub fn spare_part() -> i32 {\n    9\n}\n\npub fn alone()");
    lab.commit(&dir);
    lab.git(&dir, &["switch", "-q", "-c", "feature"]);
    assert_eq!(lab.ready(&dir, &[]).1["notes"]["stale"], json!(0));
    edit(&dir, "src/math.rs", "spare_part", "spare_piece");
    fs::remove_file(dir.join("docs/till.md")).unwrap();
    let (_, v) = lab.ready(&dir, &[]);
    let lines: Vec<_> =
        v["notes"]["rows"].as_array().unwrap().iter().map(|r| (r["path"].as_str().unwrap(), r["line"].as_i64().unwrap())).collect();
    assert_eq!((statuses(&v)[3], lines), ("warning", vec![("CLAUDE.md", 2), ("CLAUDE.md", 3)]), "{v}");
    assert_eq!(commands(&v).last(), Some(&"fox mem check"), "{v}");
}

#[test]
fn main_without_an_upstream_compares_uncommitted_work_unless_a_base_is_named() {
    let lab = Lab::new();
    let dir = lab.main();
    edit(&dir, "src/math.rs", "a + b", "b + a");
    lab.commit(&dir);
    let (code, v) = lab.ready(&dir, &[]);
    assert_eq!((code, &v["base"], &v["base_ref"], &v["tests"]["selected"]), (0, &v["head"], &Value::Null, &json!(0)), "{v}");
    assert!(notes(&v).contains("`main` has no upstream") && notes(&v).contains("--base REV"), "{v}");
    assert!(lab.text(&dir).contains("--base REV"));
    let listed = String::from_utf8(lab.fox(&dir, &["tests"]).stdout).unwrap();
    assert!(listed.contains("--base REV"), "{listed}");

    let (code, v) = lab.ready(&dir, &["--base", "HEAD^"]);
    assert_eq!((code, &v["tests"]["selected"], v["base_ref"].as_str()), (5, &json!(1), None), "{v}");
    let command = format!("fox tests diff --base {} --run", &v["base"].as_str().unwrap()[..12]);
    assert_eq!(commands(&v), [command.as_str()]);
    assert_eq!(lab.fox(&dir, &command.split(' ').skip(1).collect::<Vec<_>>()).status.code(), Some(0));
    assert_eq!(lab.ready(&dir, &["--base", "HEAD^"]).0, 0);
    assert_eq!(lab.fox(&dir, &["ready", "--base", "nowhere"]).status.code(), Some(1));
    assert_eq!(lab.fox(&dir, &["ready", "extra"]).status.code(), Some(2));
}

#[test]
fn the_base_is_the_upstream_or_the_default_branch_of_origin() {
    let lab = Lab::new();
    let dir = lab.main();
    let start = lab.git(&dir, &["rev-parse", "HEAD"]);
    lab.git(&dir, &["init", "-q", "--bare", "../origin.git"]);
    lab.git(&dir, &["remote", "add", "origin", "../origin.git"]);
    lab.git(&dir, &["push", "-q", "-u", "origin", "main"]);
    let base = |args: &[&str]| {
        let out = lab.fox(&dir, &[&["tests", "--json"], args].concat());
        let v: Value = serde_json::from_slice(&out.stdout).unwrap();
        (v["base"].as_str().unwrap().to_string(), v["base_ref"].as_str().map(String::from))
    };
    assert_eq!(base(&[]), (start.clone(), None));
    edit(&dir, "src/math.rs", "a + b", "b + a");
    lab.commit(&dir);
    assert_eq!(base(&[]), (start.clone(), Some("origin/main".into())));
    lab.git(&dir, &["remote", "set-head", "origin", "main"]);
    lab.git(&dir, &["switch", "-q", "-c", "feature"]);
    assert_eq!(base(&[]), (start.clone(), Some("origin/main".into())));
    assert_eq!(base(&["--base", "main"]), (lab.git(&dir, &["rev-parse", "main"]), Some("main".into())));
}

#[test]
fn a_linked_worktree_gets_its_index_on_first_use() {
    let lab = Lab::new();
    for (name, args) in [("one", &["check"][..]), ("two", &["tests"]), ("three", &["ready"])] {
        let dir = lab.worktree(name);
        edit(&dir, "src/math.rs", "add(a: i32, b: i32)", "add(a: i32, b: i32, c: i32)");
        let out = lab.fox(&dir.join("src"), args);
        let text = String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(if name == "two" { 0 } else { 3 }), "{name}: {text}");
        assert!(text.contains(if name == "two" { "tests::adds" } else { "src/till.rs:4" }), "{name}: {text}");
    }
    assert_eq!(lab.store().query_row("SELECT COUNT(*) FROM project WHERE kind = 'repo'", [], |r| r.get::<_, i64>(0)).unwrap(), 4);

    fs::write(lab.home.path().join("store/config.toml"), "[index]\nauto_max_files = 2\n").unwrap();
    let four = lab.worktree("four");
    for verb in ["check", "tests", "ready"] {
        let out = lab.fox(&four, &[verb]);
        assert_eq!((out.status.code(), out.stdout.len()), (Some(1), 0));
        assert!(String::from_utf8_lossy(&out.stderr).contains("run `fox index`"), "{out:?}");
    }
    assert!(lab.fox(&four, &["index", "--no-global"]).status.success());
    assert_eq!(lab.fox(&four, &["check"]).status.code(), Some(0));
}

#[test]
fn rows_of_a_deleted_worktree_go_with_the_next_index_run() {
    let lab = Lab::new();
    let main = lab.main();
    let [removed, erased, kept, moved] = ["removed", "erased", "kept", "moved"].map(|name| lab.worktree(name));
    for dir in [&removed, &erased, &kept, &moved] {
        assert_eq!(lab.fox(dir, &["check"]).status.code(), Some(0));
    }
    let post = lab.fox(&removed, &["mem", "post", "the till rounds down", "--kind", "decision"]);
    assert!(post.status.success(), "{post:?}");
    let ids = || -> Vec<(i64, String)> {
        let c = lab.store();
        let mut q = c.prepare("SELECT id, root FROM project WHERE kind = 'repo' ORDER BY id").unwrap();
        q.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().map(Result::unwrap).collect()
    };
    let before = ids();
    assert_eq!(before.len(), 5);
    lab.git(&main, &["worktree", "remove", removed.to_str().unwrap()]);
    fs::remove_dir_all(&erased).unwrap();
    lab.git(&main, &["worktree", "move", moved.to_str().unwrap(), "../elsewhere"]);
    assert!(lab.fox(&main, &["index", "--no-global", "--quiet"]).status.success());

    let after = ids();
    let left: Vec<&str> = after.iter().map(|(_, root)| root.rsplit('/').next().unwrap()).collect();
    assert_eq!(left, ["shop", "kept", "moved"]);
    let c = lab.store();
    for (id, _) in before.iter().filter(|p| !after.contains(p)) {
        for table in ["node", "ts_file", "ts_ref", "handoff", "id_range", "fts_word"] {
            let rows: i64 = c.query_row(&format!("SELECT COUNT(*) FROM {table} WHERE project_id = ?1"), [id], |r| r.get(0)).unwrap();
            assert_eq!(rows, 0, "{table}");
        }
    }
    let orphans: i64 = c.query_row("SELECT COUNT(*) FROM fts_body WHERE rowid NOT IN (SELECT id FROM node)", [], |r| r.get(0)).unwrap();
    assert_eq!(orphans, 0);
    let board = lab.fox(&main, &["mem", "read"]);
    assert!(String::from_utf8_lossy(&board.stdout).contains("the till rounds down"), "{board:?}");
    assert_eq!(lab.fox(&kept, &["check"]).status.code(), Some(0));
    let found = lab.fox(&main, &["find", "alone", "--kind", "symbol"]);
    assert!(String::from_utf8_lossy(&found.stdout).contains("src/math.rs"), "{found:?}");
}

#[test]
fn ready_writes_nothing_into_the_repository_and_gives_way() {
    let lab = Lab::feature();
    let dir = lab.main();
    edit(&dir, "src/math.rs", "a + b", "b + a");
    write(&dir, "src/new.rs", "pub fn fresh() {}\n");
    let state = || (lab.git(&dir, &["count-objects", "-v"]), lab.git(&dir, &["status", "--porcelain"]), lab.git(&dir, &["for-each-ref"]));
    let index = || fs::read(dir.join(".git/index")).unwrap();
    let before = (state(), index());
    let index_before = index();
    lab.ready(&dir, &[]);
    assert_eq!(index(), index_before);
    assert_eq!((state(), index()), before);

    assert!(lab.fox(&dir, &["tests"]).status.success());
    let nice: i32 = fs::read_to_string(lab.home.path().join("bin/nice")).unwrap().trim().parse().unwrap();
    assert!(nice >= 10, "{nice}");
}

/// `fox hook stop` in `dir`: what it printed.
fn stop(lab: &Lab, dir: &Path, active: bool, deadline_ms: &str) -> String {
    use std::io::Write;
    use std::process::Stdio;
    let input = json!({"hook_event_name": "Stop", "session_id": "s1", "cwd": dir, "stop_hook_active": active});
    let mut child = lab
        .command(env!("CARGO_BIN_EXE_fox"), dir)
        .args(["hook", "stop"])
        .env("FOXDB_BRIEF_DEADLINE_MS", deadline_ms)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input.to_string().as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn the_stop_gate_checks_a_worktree_that_has_no_index_yet() {
    let lab = Lab::new();
    fs::write(lab.home.path().join("store/config.toml"), "[hooks]\nstop_check = true\n").unwrap();
    let dir = lab.worktree("one");
    edit(&dir, "src/math.rs", "add(a: i32, b: i32)", "add(a: i32, b: i32, c: i32)");
    let out = stop(&lab, &dir, false, "24000");
    assert!(out.contains("block") && out.contains("src/till.rs:4"), "{out}");
}

#[test]
fn the_stop_gate_blocks_once_on_a_certain_conflict_with_another_checkout() {
    let lab = Lab::new();
    let (x, y) = (lab.worktree("x"), lab.worktree("y"));
    edit(&x, "src/math.rs", "alone() -> i32", "alone(n: i32) -> i32");
    write(&y, "src/jobs.rs", "use crate::math::alone;\n\npub fn job() -> i32 {\n    alone()\n}\n");
    assert_eq!(stop(&lab, &x, false, "25000"), "", "off by default");
    fs::write(lab.home.path().join("store/config.toml"), "[hooks]\nstop_check = true\n").unwrap();
    let v: Value = serde_json::from_str(&stop(&lab, &x, false, "25000")).unwrap();
    let reason = v["reason"].as_str().unwrap();
    assert!(v["decision"] == "block" && reason.contains("src/jobs.rs:4") && reason.contains("fox radar --mine"), "{v}");
    assert_eq!(stop(&lab, &x, true, "25000"), "");
    assert_eq!(stop(&lab, &lab.main(), false, "25000"), "", "the conflict does not involve the main checkout");

    let git = std::env::split_paths(&std::env::var_os("PATH").unwrap()).map(|dir| dir.join("git")).find(|git| git.is_file()).unwrap();
    let slow = format!("#!/bin/sh\ncase \" $* \" in *\" worktree list \"*) sleep 3;; esac\nexec {} \"$@\"\n", git.display());
    lab.program("git", &slow);
    assert_eq!(stop(&lab, &x, false, "1500"), "", "radar that needs too long stays silent");
}

#[test]
fn a_renamed_parameter_blocks_nothing() {
    let lab = Lab::feature();
    edit(&lab.main(), "src/math.rs", "add(a: i32, b: i32) -> i32 {\n    a + b", "add(left: i32, b: i32) -> i32 {\n    left + b");
    let (_, v) = lab.ready(&lab.main(), &[]);
    assert_eq!(v["callers"]["status"], "passed", "{v}");
    assert_eq!(v["callers"]["untouched"], 0, "{v}");
}

#[test]
fn wider_visibility_blocks_nothing_and_narrower_does() {
    let lab = Lab::feature();
    let dir = lab.main();
    edit(&dir, "src/math.rs", "pub fn add(", "pub(crate) fn add(");
    lab.commit(&dir);
    let (code, v) = lab.ready(&dir, &[]);
    assert_eq!((code, &v["callers"]["changed"], &v["callers"]["untouched"]), (3, &json!(1), &json!(3)), "{v}");
    edit(&dir, "src/math.rs", "pub(crate) fn add(", "pub fn add(");
    assert_eq!(lab.fox(&dir, &["check"]).status.code(), Some(0));
    let v = lab.ready(&dir, &["--base", "HEAD"]).1;
    assert_eq!((statuses(&v)[0], &v["callers"]["changed"]), ("passed", &json!(0)), "{v}");
    edit(&dir, "src/math.rs", "pub fn add(a: i32", "pub fn add(a: i64");
    assert_eq!(lab.fox(&dir, &["check"]).status.code(), Some(3));
}
