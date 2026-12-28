//! `fox tests --run`: the commands it builds, their limits, exit codes and stored evidence. The
//! runners are scripts on PATH that write down how they were called.

use foxdb::{gitsnap, test_run};
use serde_json::{Value, json};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn git(repo: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(repo)
        .args(["-c", "user.name=Test", "-c", "user.email=test@example.com", "-c", "commit.gpgsign=false"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
}

/// Writes its directory, job limit and arguments to `log`, then does what the file `behave` says,
/// else reports as many passed tests as it was given names after `--exact`.
const RUNNER: &str = r#"#!/bin/sh
fake=$(dirname "$0")
if [ "$1" = metadata ]; then cat "$fake/metadata.json"; exit 0; fi
{ basename "$0"; pwd; echo "jobs=$CARGO_BUILD_JOBS"; for a in "$@"; do printf '%s\n' "$a"; done; echo ---; } >> "$fake/log"
if [ -f "$fake/behave" ]; then . "$fake/behave"; fi
n=0; seen=
for a in "$@"; do [ -n "$seen" ] && n=$((n + 1)); [ "$a" = --exact ] && seen=1; done
echo "test result: ok. $n passed; 0 failed; 0 ignored"
"#;

struct Repo {
    home: tempfile::TempDir,
    bin: tempfile::TempDir,
    dir: tempfile::TempDir,
}

impl Repo {
    fn new(files: &[(&str, &str)]) -> Repo {
        let repo = Repo { home: tempfile::tempdir().unwrap(), bin: tempfile::tempdir().unwrap(), dir: tempfile::tempdir().unwrap() };
        for runner in ["cargo", "go", "npx", "npm", "pytest"] {
            repo.script(runner, RUNNER);
        }
        for (path, text) in files {
            repo.write(path, text);
        }
        git(repo.dir.path(), &["init", "-q", "-b", "main"]);
        repo.commit();
        assert!(repo.fox(&["index", "--no-global", "--quiet"]).status.success());
        repo
    }

    fn root(&self) -> PathBuf {
        self.dir.path().canonicalize().unwrap()
    }

    fn script(&self, name: &str, text: &str) {
        let path = self.bin.path().join(name);
        fs::write(&path, text).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn behave(&self, script: &str) {
        fs::write(self.bin.path().join("behave"), script).unwrap();
    }

    fn write(&self, path: &str, text: &str) {
        let path = self.dir.path().join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn commit(&self) {
        git(self.dir.path(), &["add", "-A"]);
        git(self.dir.path(), &["commit", "-qm", "change"]);
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_fox"));
        let path = std::env::join_paths(
            std::iter::once(self.bin.path().to_path_buf()).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
        );
        command
            .current_dir(self.dir.path())
            .env("HOME", self.home.path())
            .env("FOXDB_HOME", self.home.path())
            .env("FOXDB_NO_DAEMON", "1")
            .env("PATH", path.unwrap())
            .args(args);
        command
    }

    fn fox(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    fn json(&self, args: &[&str]) -> (Value, i32) {
        let out = self.fox(&[&["tests"], args, &["--json"]].concat());
        let code = out.status.code().unwrap();
        (serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("{code}: {}", String::from_utf8_lossy(&out.stderr))), code)
    }

    /// The calls the runners wrote down, each as its lines.
    fn calls(&self) -> Vec<Vec<String>> {
        let log = fs::read_to_string(self.bin.path().join("log")).unwrap_or_default();
        log.split("---\n").filter(|c| !c.is_empty()).map(|c| c.lines().map(String::from).collect()).collect()
    }

    fn stored(&self) -> Option<Value> {
        let file = fs::read_dir(self.home.path().join("test-runs")).ok()?.next()?.unwrap().path();
        Some(serde_json::from_slice(&fs::read(file).unwrap()).unwrap())
    }
}

/// A crate with unit tests in a module of a file and an integration test.
fn demo() -> Repo {
    let repo = Repo::new(&[
        ("Cargo.toml", "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
        (".gitignore", "target/\nCargo.lock\n"),
        ("src/lib.rs", "pub mod math;\n"),
        (
            "src/math.rs",
            "pub fn add(a: i32, b: i32) -> i32 { a + b }

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn adds() { assert_eq!(add(1, 1), 2); }
    #[test]
    fn adds_more() { assert_eq!(add(2, 1), 3); }
}
",
        ),
        ("tests/sum.rs", "use demo::math::add;\n\n#[test]\nfn adds_two() { assert_eq!(add(1, 2), 3); }\n"),
    ]);
    let root = repo.root();
    let metadata = json!({
        "workspace_root": root,
        "packages": [{
            "name": "demo",
            "manifest_path": root.join("Cargo.toml"),
            "targets": [
                {"name": "demo", "kind": ["lib"], "src_path": root.join("src/lib.rs"), "test": true},
                {"name": "sum", "kind": ["test"], "src_path": root.join("tests/sum.rs"), "test": true},
            ],
        }],
    });
    fs::write(repo.bin.path().join("metadata.json"), metadata.to_string()).unwrap();
    repo
}

fn argvs(v: &Value) -> Vec<Vec<&str>> {
    v.as_array().unwrap().iter().map(|c| c["argv"].as_array().unwrap().iter().map(|a| a.as_str().unwrap()).collect()).collect()
}

fn notes(v: &Value) -> String {
    v["coverage"]["notes"].to_string()
}

#[test]
fn groups_rust_tests_into_one_command_per_target_with_module_paths() {
    let repo = demo();
    let (v, code) = repo.json(&["add"]);
    assert_eq!(code, 0);
    assert_eq!(
        argvs(&v["commands"]),
        [
            vec!["cargo", "test", "--lib", "--", "--exact", "math::tests::adds", "math::tests::adds_more"],
            vec!["cargo", "test", "--test", "sum", "--", "--exact", "adds_two"],
        ]
    );
    assert_eq!(v["commands"][0]["tests"], 2);
    assert_eq!(v["commands"][0]["cwd"], ".");
    assert_eq!(v["full_suite"], json!([{"runner": "cargo", "cwd": ".", "argv": ["cargo", "test"]}]));
    assert_eq!(repo.calls(), Vec::<Vec<String>>::new(), "listing runs nothing");

    let (v, code) = repo.json(&["add", "--run", "--jobs", "1", "--timeout", "60"]);
    assert_eq!((code, v["run"]["status"].as_str()), (0, Some("passed")), "{v}");
    let calls = repo.calls();
    let root = repo.root();
    let call = |args: &[&str]| -> Vec<String> {
        ["cargo", root.to_str().unwrap(), "jobs=1", "test", "-j", "1"].iter().chain(args).map(|s| s.to_string()).collect()
    };
    assert_eq!(calls[0], call(&["--lib", "--", "--test-threads=1", "--exact", "math::tests::adds", "math::tests::adds_more"]));
    assert_eq!(calls[1], call(&["--test", "sum", "--", "--test-threads=1", "--exact", "adds_two"]));
    assert_eq!(v["run"]["limits"]["jobs"], 1);
    assert_eq!(v["run"]["limits"]["timeout_seconds"], 60);
    assert_eq!(v["run"]["results"][0]["tests"], 2);
    assert_eq!(v["run"]["results"][0]["exit_code"], 0);
}

#[test]
fn certain_tests_run_first_and_options_narrow_the_run() {
    let repo = demo();
    repo.write("src/lib.rs", "pub mod math;\npub mod other;\n");
    repo.write("src/other.rs", "pub fn add() {}\n#[test]\nfn other_add() { add(); }\n");
    let (v, _) = repo.json(&["math.add", "--run"]);
    let sure: Vec<_> = v["tests"].as_array().unwrap().iter().map(|t| t["certainty"].as_str().unwrap()).collect();
    assert_eq!(sure, ["certain", "certain", "certain"]);
    let targets: Vec<_> = repo.calls().iter().map(|c| c[6].clone()).collect();
    assert_eq!(targets, ["--lib", "--test"]);
    // The bare name means two definitions.
    let (v, _) = repo.json(&["add"]);
    assert!(v["tests"].as_array().unwrap().iter().all(|t| t["certainty"] == "guessed"), "{v}");
    let (v, code) = repo.json(&["add", "--certain", "--run"]);
    assert_eq!((code, &v["commands"], v["run"]["status"].as_str()), (5, &json!([]), Some("nothing_to_run")));
    let (v, _) = repo.json(&["add", "--max", "1"]);
    assert_eq!(argvs(&v["commands"]), [["cargo", "test", "--lib", "--", "--exact", "math::tests::adds"]]);
    assert!(notes(&v).contains("--max leaves out 3 of 4 tests"), "{v}");
}

#[test]
fn a_failing_command_exits_4_and_its_output_is_redacted() {
    let repo = demo();
    repo.behave("echo \"API_KEY=abc123def456xyz in $PWD\"; echo 'test result: FAILED. 1 passed; 1 failed; 0 ignored'; exit 101\n");
    let (v, code) = repo.json(&["add", "--run"]);
    assert_eq!((code, v["run"]["status"].as_str()), (4, Some("failed")));
    let first = &v["run"]["results"][0];
    assert_eq!((&first["exit_code"], &first["tests"]), (&json!(101), &json!(2)));
    let tail = first["output_tail"].as_str().unwrap();
    assert!(tail.contains("[redacted]") && !tail.contains("abc123def456xyz"), "{tail}");
    assert!(!tail.contains(repo.root().to_str().unwrap()), "{tail}");
    assert_eq!(repo.stored().unwrap()["run"]["status"], "failed");
}

#[test]
fn the_kept_output_ends_with_the_last_lines() {
    let repo = demo();
    repo.behave("i=0; while [ $i -lt 5000 ]; do echo \"line $i\"; i=$((i + 1)); done\n");
    let (v, _) = repo.json(&["add", "--run", "--max", "1"]);
    let tail = v["run"]["results"][0]["output_tail"].as_str().unwrap();
    assert!(tail.len() <= 4096 && tail.contains("line 4999\n") && !tail.contains("line 100\n"), "{tail}");
}

#[test]
fn a_run_without_any_test_exits_5_and_leaves_no_evidence() {
    let repo = demo();
    repo.behave("echo 'test result: ok. 0 passed; 0 failed; 2 ignored'; exit 0\n");
    let (v, code) = repo.json(&["add", "--run"]);
    assert_eq!((code, v["run"]["status"].as_str()), (5, Some("nothing_to_run")));
    assert!(notes(&v).contains("ran 0 of 2 selected tests"), "{v}");
    let (v, code) = repo.json(&["diff", "--run"]);
    assert_eq!((code, &v["run"]["results"]), (5, &json!([])));
    assert_eq!(repo.stored(), None);
}

fn alive(pid: &str) -> bool {
    // A killed process stays a zombie until its new parent reaps it.
    let out = Command::new("ps").args(["-o", "stat=", "-p", pid]).output().unwrap();
    let state = String::from_utf8_lossy(&out.stdout).trim().to_string();
    !state.is_empty() && !state.starts_with('Z')
}

/// Whether the process whose id is in `file` is gone within two seconds.
fn ends(file: &Path) -> bool {
    let pid = fs::read_to_string(file).unwrap();
    (0..100).any(|_| {
        std::thread::sleep(std::time::Duration::from_millis(20));
        !alive(pid.trim())
    })
}

#[test]
fn an_interrupt_stops_the_running_command() {
    let repo = demo();
    repo.behave("sleep 300 & echo $! > \"$fake/started\"; mv \"$fake/started\" \"$fake/child\"; wait\n");
    let fox = repo.command(&["tests", "add", "--run"]).stderr(std::process::Stdio::piped()).spawn().unwrap();
    let child = repo.bin.path().join("child");
    for _ in 0..500 {
        if child.exists() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(Command::new("kill").args(["-INT", &fox.id().to_string()]).status().unwrap().success());
    let out = fox.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("interrupted"));
    assert!(ends(&child));
}

#[test]
fn a_timeout_exits_6_and_stops_only_its_own_processes() {
    let repo = demo();
    let mut other = Command::new("sleep").arg("300").spawn().unwrap();
    repo.behave("sleep 300 & echo $! > \"$fake/child\"; echo started; wait\n");
    let started = std::time::Instant::now();
    let (v, code) = repo.json(&["add", "--run", "--timeout", "2"]);
    assert_eq!((code, v["run"]["status"].as_str()), (6, Some("timed_out")));
    assert!(started.elapsed().as_secs() < 60);
    assert_eq!(v["run"]["results"].as_array().unwrap().len(), 1);
    assert_eq!(v["run"]["results"][0]["exit_code"], Value::Null);
    assert_eq!(v["run"]["results"][0]["output_tail"], "started\n");
    assert!(notes(&v).contains("time limit of 2 seconds") && notes(&v).contains("--timeout SECS"), "{v}");
    let gone = ends(&repo.bin.path().join("child"));
    let other_alive = alive(&other.id().to_string());
    other.kill().unwrap();
    other.wait().unwrap();
    assert!(gone, "the runner's child outlived the timeout");
    assert!(other_alive, "a process of someone else was stopped");
    assert_eq!(repo.stored(), None);
}

#[test]
fn evidence_survives_a_commit_and_not_an_edit() {
    let repo = demo();
    // `evidence` reads the store of this process; no other test here does.
    unsafe { std::env::set_var("FOXDB_HOME", repo.home.path()) };
    let tree = || gitsnap::tree_id(repo.dir.path()).unwrap();
    repo.write("src/math.rs", &fs::read_to_string(repo.dir.path().join("src/math.rs")).unwrap().replace("a + b", "b + a"));
    let (v, code) = repo.json(&["diff", "--run"]);
    assert_eq!((code, v["run"]["tree"].as_str()), (0, Some(tree().as_str())), "{v}");
    let id: i64 = {
        let file = fs::read_dir(repo.home.path().join("test-runs")).unwrap().next().unwrap().unwrap().path();
        file.file_stem().unwrap().to_str().unwrap().parse().unwrap()
    };
    repo.commit();
    let record = test_run::evidence(id, &tree()).expect("a commit keeps the tree");
    assert_eq!(record.status(), test_run::Status::Passed);
    assert!(record.covers("tests/sum.rs", "adds_two") && !record.covers("tests/sum.rs", "missing") && !record.complete);

    // A failure on the same tree stays until the test that failed passes.
    repo.behave("exit 1\n");
    assert_eq!(repo.json(&["add", "--run", "--max", "1"]).1, 4);
    let record = test_run::evidence(id, &tree()).unwrap();
    assert_eq!(record.status(), test_run::Status::Failed);
    assert!(record.covers("tests/sum.rs", "adds_two") && !record.covers("src/math.rs", "tests::adds"));
    fs::remove_file(repo.bin.path().join("behave")).unwrap();
    assert_eq!(repo.json(&["add", "--run"]).1, 0);
    assert_eq!(test_run::evidence(id, &tree()).unwrap().status(), test_run::Status::Passed);

    repo.write("src/math.rs", "pub fn add(a: i32, b: i32) -> i32 { a - b }\n");
    assert!(test_run::evidence(id, &tree()).is_none());
}

#[test]
fn a_run_that_changes_files_is_not_stored() {
    let repo = demo();
    repo.behave("echo changed > made-by-the-test.txt\n");
    let (v, code) = repo.json(&["add", "--run"]);
    assert_eq!(code, 0);
    assert!(notes(&v).contains("Files changed during the run"), "{v}");
    assert_eq!(repo.stored(), None);
}

#[test]
fn a_run_that_writes_only_tool_output_is_stored() {
    let repo = demo();
    fs::remove_file(repo.dir.path().join(".gitignore")).unwrap();
    repo.commit();
    repo.behave("mkdir -p src/__pycache__ .pytest_cache target/debug; echo x | tee src/__pycache__/a.pyc src/b.pyc .pytest_cache/v target/debug/c .coverage > /dev/null\n");
    let (v, code) = repo.json(&["add", "--run"]);
    assert_eq!((code, notes(&v).contains("not stored")), (0, false), "{v}");
    assert!(repo.dir.path().join("src/__pycache__/a.pyc").exists() && repo.stored().is_some());
    let (v, _) = repo.json(&["diff"]);
    assert_eq!((v["uncovered"].clone(), v["tests"].clone()), (json!([]), json!([])), "{v}");

    repo.write("src/new_file.txt", "source\n");
    let before = gitsnap::tree_id(repo.dir.path());
    repo.write("src/new_file.txt", "changed\n");
    assert_ne!(gitsnap::tree_id(repo.dir.path()), before);
}

#[test]
fn all_runs_the_full_commands_and_records_them_as_complete() {
    let repo = demo();
    repo.write("web/package.json", r#"{"scripts": {"test": "vitest run"}}"#);
    repo.write("idle/package.json", r#"{"scripts": {"test": "echo \"Error: no test specified\" && exit 1"}}"#);
    repo.behave("echo 'test result: ok. 3 passed; 0 failed; 0 ignored'; exit 0\n");
    let (v, code) = repo.json(&["--all", "--run", "--jobs", "1"]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(argvs(&v["commands"]), [vec!["cargo", "test"], vec!["npm", "run", "test"]]);
    let calls = repo.calls();
    assert_eq!(calls[0][3..], ["test", "-j", "1"]);
    assert_eq!(calls[1][1], repo.root().join("web").to_str().unwrap());
    let stored = repo.stored().unwrap();
    assert_eq!((&stored["complete"], &stored["tree"]), (&json!(true), &v["run"]["tree"]));
    // A later failure on the same tree ends that.
    repo.behave("exit 1\n");
    repo.json(&["add", "--run"]);
    assert_eq!(repo.stored().unwrap()["complete"], false);
}

#[test]
fn names_are_escaped_for_the_runner_and_never_reach_a_shell() {
    let title = "adds (1+1) $(touch owned) `x`";
    let repo = Repo::new(&[
        ("package.json", r#"{"devDependencies": {"vitest": "3"}}"#),
        ("sum.js", "export function sum() { return 1; }\n"),
        (
            "sum.test.js",
            &format!("import {{ sum }} from './sum.js';\ndescribe('a.b', () => {{\n  it('{title}', () => {{ sum(); }});\n}});\n"),
        ),
        ("-c.test.js", "import { sum } from './sum.js';\ntest('option', () => { sum(); });\n"),
        ("go/go.mod", "module demo\n"),
        (
            "go/pkg/a_test.go",
            "package pkg\nimport \"testing\"\nfunc target() {}\nfunc TestA(t *testing.T) { target() }\nfunc TestB(t *testing.T) { target() }\n",
        ),
        ("py/pytest.ini", "[pytest]\n"),
        ("py/test_x.py", "def py_target():\n    pass\n\nclass TestX:\n    def test_y(self):\n        py_target()\n"),
    ]);
    let (v, _) = repo.json(&["sum"]);
    let commands = argvs(&v["commands"]);
    assert_eq!(commands.len(), 1, "{v}");
    assert_eq!(commands[0][..6], ["npx", "--no-install", "vitest", "run", "sum.test.js", "-t"]);
    let pattern = regex::Regex::new(commands[0][6]).unwrap();
    assert!(pattern.is_match(&format!("a.b {title}")) && pattern.is_match(&format!("a.b > {title}")));
    assert!(!pattern.is_match(&format!("aXb {title}")) && !pattern.is_match(&format!("a.b {title} too")));
    assert!(notes(&v).contains("starts with `-`"), "{v}");
    repo.json(&["sum", "--run", "--jobs", "1"]);
    let call = &repo.calls()[0];
    assert_eq!(call[8], commands[0][6]);
    assert_eq!(call[9], "--maxWorkers=1");
    assert!(!repo.dir.path().join("owned").exists());

    let (v, _) = repo.json(&["target"]);
    assert_eq!(argvs(&v["commands"]), [["go", "test", "-run", "^(TestA|TestB)$", "./pkg"]]);
    assert_eq!(v["commands"][0]["cwd"], "go");
    let (v, _) = repo.json(&["py_target"]);
    assert_eq!(argvs(&v["commands"]), [["pytest", "test_x.py::TestX::test_y"]]);
    assert_eq!(v["commands"][0]["cwd"], "py");
}

#[test]
fn without_systemd_the_answer_says_that_memory_is_not_capped() {
    let repo = demo();
    repo.script("systemd-run", "#!/bin/sh\nexit 1\n");
    let (v, code) = repo.json(&["add", "--run"]);
    assert_eq!(code, 0);
    assert_eq!((&v["run"]["limits"]["enforced_by"], &v["run"]["limits"]["memory_bytes"]), (&json!("nice"), &Value::Null));
    assert!(notes(&v).contains("memory is not capped"), "{v}");
}

#[test]
fn a_second_run_waits_for_the_first() {
    let repo = demo();
    repo.behave("echo begin >> \"$fake/order\"; sleep 1; echo end >> \"$fake/order\"\n");
    let args = ["tests", "add", "--run", "--max", "1"];
    let mut first = repo.command(&args).stdout(std::process::Stdio::null()).spawn().unwrap();
    assert!(repo.fox(&args).status.success());
    assert!(first.wait().unwrap().success());
    assert_eq!(fs::read_to_string(repo.bin.path().join("order")).unwrap(), "begin\nend\nbegin\nend\n");
}

#[test]
fn a_wrong_option_is_a_usage_error() {
    let repo = demo();
    for args in [&["--jobs", "2"][..], &["--run", "--jobs", "0"], &["--run", "--memory", "lots"], &["--all", "add"]] {
        assert_eq!(repo.fox(&[&["tests"], args].concat()).status.code(), Some(2), "{args:?}");
    }
}

/// The only test that compiles: it shows that the names and flags are the ones Cargo takes.
#[test]
fn runs_a_real_crate() {
    let repo = demo();
    fs::remove_file(repo.bin.path().join("cargo")).unwrap();
    let mut command = repo.command(&["tests", "add", "--run", "--jobs", "2", "--json"]);
    // The scratch HOME has no toolchain settings.
    for (key, dir) in [("CARGO_HOME", ".cargo"), ("RUSTUP_HOME", ".rustup")] {
        let real = std::env::var_os(key).map(PathBuf::from).unwrap_or_else(|| Path::new(&std::env::var_os("HOME").unwrap()).join(dir));
        command.env(key, real);
    }
    let out = command.env_remove("CARGO_TARGET_DIR").output().unwrap();
    let v: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&out.stderr)));
    assert_eq!(out.status.code(), Some(0), "{v}");
    let counts: Vec<_> = v["run"]["results"].as_array().unwrap().iter().map(|r| r["tests"].as_u64().unwrap()).collect();
    assert_eq!(counts, [2, 1], "{v}");
    assert_eq!(v["run"]["status"], "passed");
}

#[test]
fn runs_node_tests_for_a_diff_and_records_readiness() {
    if !Command::new("node").arg("--version").output().is_ok_and(|out| out.status.success()) {
        return;
    }
    let repo = Repo::new(&[
        ("package.json", r#"{"type":"module","scripts":{"test":"node --test --import ./setup.mjs tests/*.test.js"}}"#),
        ("sum.js", "export function sum() { return 0; }\n"),
        ("setup.mjs", "globalThis.fixtureLoaded = true;\n"),
        (
            "tests/sum.test.js",
            "import { test } from 'node:test';\nimport assert from 'node:assert/strict';\nimport { sum } from '../sum.js';\n\ntest('adds (1+1)', () => { assert.ok(globalThis.fixtureLoaded); assert.equal(sum(), 1); });\ntest('unrelated', () => assert.fail('must not run'));\n",
        ),
    ]);
    repo.write("sum.js", "export function sum() { return 1; }\n");
    let (v, code) = repo.json(&["diff", "--run", "--jobs", "1"]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["run"]["results"][0]["tests"], 1, "{v}");
    let args = argvs(&v["run"]["results"]);
    assert_eq!(&args[0][..2], ["node", "--test"]);
    assert!(args[0].iter().any(|arg| arg.starts_with("--test-name-pattern=")));
    assert!(args[0].contains(&"--test-concurrency=1"));
    assert!(repo.stored().is_some());
    let ready = repo.fox(&["ready", "--json"]);
    let ready: Value = serde_json::from_slice(&ready.stdout).unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&ready.stderr)));
    assert_eq!(ready["tests"]["status"], "passed", "{ready}");
    repo.write("sum.js", "export function sum() { return 2; }\n");
    assert_eq!(repo.json(&["diff", "--run"]).1, 4);
}

#[test]
fn node_runs_unnamed_tests_by_file_and_does_not_count_empty_files() {
    if !Command::new("node").arg("--version").output().is_ok_and(|out| out.status.success()) {
        return;
    }
    let repo = Repo::new(&[
        ("package.json", r#"{"type":"module","scripts":{"test":"node --test"}}"#),
        ("math.js", "export function missing() {}\nexport function unnamed() {}\nexport function slow() {}\n"),
        (
            "missing.test.js",
            "import {test as nodeTest} from 'node:test';\nimport {missing} from './math.js';\nconsole.log('pass 1');\nconst test = (name, body) => nodeTest('renamed ' + name, body);\ntest('original', () => missing());\n",
        ),
        (
            "unnamed.test.js",
            "import {test} from 'node:test';\nimport {unnamed} from './math.js';\nconst title = 'chosen at runtime';\ntest(title, () => unnamed());\n",
        ),
        (
            "slow.test.js",
            "import {test} from 'node:test';\nimport {slow} from './math.js';\ntest('slow', async () => { slow(); await new Promise(resolve => setTimeout(resolve, 5000)); });\n",
        ),
    ]);
    let (v, code) = repo.json(&["missing", "--run"]);
    assert_eq!(code, 5, "{v}");
    assert_eq!(v["run"]["results"][0]["tests"], 0, "{v}");
    assert!(repo.stored().is_none());
    let (v, code) = repo.json(&["unnamed", "--run"]);
    assert_eq!(code, 0, "{v}");
    let args = argvs(&v["run"]["results"]);
    assert!(args[0].contains(&"unnamed.test.js"));
    assert!(!args[0].iter().any(|arg| arg.starts_with("--test-name-pattern=")));
    assert_eq!(repo.json(&["slow", "--run", "--timeout", "1"]).1, 6);
}
