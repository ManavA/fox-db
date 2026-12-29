//! Answers come from the files of the checkout they are asked in: a linked worktree has an index
//! of its own from the first query, and files changed since the last index run are read again.

use serde_json::{Value, json};
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

struct Lab {
    dir: tempfile::TempDir,
}

fn write(dir: &Path, path: &str, text: &str) {
    let path = dir.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

impl Lab {
    /// A repository `shop` with one commit on `main`, not indexed.
    fn bare() -> Lab {
        let lab = Lab { dir: tempfile::tempdir().unwrap() };
        let main = lab.main();
        fs::create_dir(&main).unwrap();
        lab.git(&main, &["init", "-q", "-b", "main"]);
        write(&main, "src/price.py", "def price(x):\n    return x\n");
        write(&main, "src/till.py", "from price import price\n\n\ndef total():\n    return price(1)\n");
        write(&main, "docs/guide.md", "# Guide\n\nThe till adds prices.\n");
        write(&main, ".gitignore", "build/\n");
        lab.git(&main, &["add", "."]);
        lab.git(&main, &["commit", "-qm", "init"]);
        lab
    }

    fn new() -> Lab {
        let lab = Lab::bare();
        lab.index(&lab.main());
        lab
    }

    fn main(&self) -> PathBuf {
        self.dir.path().canonicalize().unwrap().join("shop")
    }

    fn store(&self) -> PathBuf {
        self.dir.path().join("store")
    }

    fn git(&self, dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .current_dir(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"])
            .args(args)
            .env("HOME", self.dir.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
    }

    /// A linked worktree at `path` (relative to the main checkout) with one more caller of `price`.
    fn worktree(&self, path: &str, args: &[&str]) -> PathBuf {
        let main = self.main();
        self.git(&main, &[&["worktree", "add", "-q"], args, &[path]].concat());
        let dir = main.join(path).canonicalize().unwrap();
        write(&dir, "src/cart.py", "from price import price\n\n\ndef cart_sum():\n    return price(2)\n");
        dir
    }

    fn command(&self, dir: &Path) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_fox"));
        c.current_dir(dir)
            .env("HOME", self.dir.path())
            .env("FOXDB_HOME", self.store())
            .env("FOXDB_CLAUDE_PROJECTS", self.dir.path().join("none"))
            .env("FOXDB_NO_DAEMON", "1")
            .env("FOXDB_NO_GLOBAL", "1")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("FOXDB_AGENT")
            .env_remove("FOXDB_SESSION");
        c
    }

    fn fox(&self, dir: &Path, args: &[&str]) -> Output {
        self.command(dir).args(args).output().unwrap()
    }

    fn ask(&self, dir: &Path, args: &[&str]) -> String {
        let out = self.fox(dir, args);
        assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap()
    }

    fn index(&self, dir: &Path) {
        self.ask(dir, &["index", "--no-global", "--quiet"]);
    }

    fn mcp(&self, dir: &Path, tool: &str, args: Value) -> String {
        let mut server = self.command(dir).arg("mcp").stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        let ask = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": tool, "arguments": args}});
        writeln!(server.stdin.take().unwrap(), "{ask}").unwrap();
        let out = server.wait_with_output().unwrap();
        let answer: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(answer["result"]["isError"], false, "{answer}");
        answer["result"]["content"][0]["text"].as_str().unwrap().to_string()
    }

    fn hook(&self, dir: &Path, event: &str, input: Value) -> String {
        let mut child = self
            .command(dir)
            .args(["hook", event])
            .env("FOXDB_BRIEF_DEADLINE_MS", "20000")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(input.to_string().as_bytes()).unwrap();
        String::from_utf8(child.wait_with_output().unwrap().stdout).unwrap()
    }

    fn projects(&self) -> Vec<String> {
        let c = rusqlite::Connection::open(self.store().join("fox.db")).unwrap();
        let mut q = c.prepare("SELECT root FROM project WHERE kind = 'repo' AND indexed_at IS NOT NULL ORDER BY id").unwrap();
        q.query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect()
    }

    /// Nothing below the store can be written until the guard drops.
    fn read_only(&self) -> ReadOnly {
        let c = rusqlite::Connection::open(self.store().join("fox.db")).unwrap();
        c.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(())).unwrap();
        drop(c);
        fs::set_permissions(self.store(), fs::Permissions::from_mode(0o555)).unwrap();
        ReadOnly(self.store())
    }
}

struct ReadOnly(PathBuf);

impl Drop for ReadOnly {
    fn drop(&mut self) {
        let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
    }
}

const CALLERS: &[&str] = &["code", "price", "--rel", "callers"];

fn assert_own(answer: &str) {
    assert!(answer.contains("cart_sum") && !answer.contains("main checkout"), "{answer}");
}

#[test]
fn every_query_in_a_new_worktree_answers_for_that_worktree() {
    let lab = Lab::new();
    for (i, args) in [
        CALLERS,
        &["code", "price", "--rel", "impact"],
        &["code", "price", "--rel", "callers", "--json"],
        &["find", "cart_sum"],
        &["code", "cart_sum", "--rel", "src"],
        &["map", "--focus", "src/cart.py", "--json"],
        &["packet", "who calls `price`?"],
    ]
    .iter()
    .enumerate()
    {
        let dir = lab.worktree(&format!("../w{i}"), &["-b", &format!("b{i}")]);
        let answer = lab.ask(&dir, args);
        assert!(answer.contains("cart") && !answer.contains("main checkout"), "{args:?}: {answer}");
    }
    for (i, (tool, args)) in [
        ("fox_graph", json!({"target": "price", "rel": "callers"})),
        ("fox_graph", json!({"target": "price", "rel": "impact"})),
        ("fox_graph", json!({"target": "who calls `price`?", "rel": "packet"})),
        ("fox_find", json!({"q": "cart_sum"})),
        ("fox_read", json!({"target": "cart_sum"})),
    ]
    .into_iter()
    .enumerate()
    {
        let dir = lab.worktree(&format!("../m{i}"), &["-b", &format!("m{i}")]);
        assert_own(&lab.mcp(&dir, tool, args));
    }
    assert!(!lab.ask(&lab.main(), CALLERS).contains("cart_sum"));
}

#[test]
fn a_worktree_can_be_detached_inside_the_project_or_nested() {
    let lab = Lab::new();
    let inside = lab.worktree(".worktrees/inside", &["--detach"]);
    assert_own(&lab.ask(&inside.join("src"), CALLERS));
    lab.git(&inside, &["worktree", "add", "-q", "--detach", "deeper"]);
    let nested = inside.join("deeper");
    write(&nested, "src/deep.py", "from price import price\n\n\ndef deep_sum():\n    return price(3)\n");
    let answer = lab.ask(&nested, CALLERS);
    assert!(answer.contains("deep_sum") && !answer.contains("cart_sum") && !answer.contains("main checkout"), "{answer}");
    assert!(!lab.ask(&inside, CALLERS).contains("deep_sum"));
    assert!(!lab.ask(&lab.main(), CALLERS).contains("_sum"));
}

#[test]
fn a_worktree_needs_no_index_of_the_main_checkout() {
    let lab = Lab::bare();
    let dir = lab.worktree("../side", &["-b", "side"]);
    assert_own(&lab.ask(&dir, CALLERS));
    assert_eq!(lab.projects(), [dir.to_str().unwrap()]);
}

#[test]
fn a_busy_or_older_main_index_does_not_hold_a_worktree_up() {
    let lab = Lab::new();
    let c = rusqlite::Connection::open(lab.store().join("fox.db")).unwrap();
    let id: i64 = c.query_row("SELECT id FROM project WHERE kind = 'repo'", [], |r| r.get(0)).unwrap();
    let lock =
        fs::OpenOptions::new().create(true).truncate(false).write(true).open(lab.store().join(format!("locks/run-{id}.lock"))).unwrap();
    lock.lock().unwrap();
    assert_own(&lab.ask(&lab.worktree("../busy", &["-b", "busy"]), CALLERS));
    drop(lock);
    c.pragma_update(None, "user_version", foxdb::db::LATEST - 1).unwrap();
    drop(c);
    assert_own(&lab.ask(&lab.worktree("../older", &["-b", "older"]), CALLERS));
}

#[test]
fn agents_that_ask_at_once_share_one_index() {
    let lab = Lab::new();
    let dir = lab.worktree("../side", &["-b", "side"]);
    let asked: Vec<_> = (0..4).map(|_| lab.command(&dir).args(CALLERS).stdout(Stdio::piped()).spawn().unwrap()).collect();
    for child in asked {
        assert_own(&String::from_utf8(child.wait_with_output().unwrap().stdout).unwrap());
    }
    assert_eq!(lab.projects().len(), 2);
}

#[test]
fn an_answer_from_the_main_checkout_says_so_and_names_the_files_that_differ() {
    let lab = Lab::new();
    let dir = lab.worktree("../side", &["-b", "side"]);
    write(&dir, "src/price.py", "def price(y):\n    return y\n");
    fs::remove_file(dir.join("src/till.py")).unwrap();
    let check = |answer: &str| {
        assert!(answer.contains("answered from the main checkout"), "{answer}");
        for part in ["read-only", "3 files differ here", "src/till.py (deleted)", "src/cart.py (new)", "src/price.py"] {
            assert!(answer.contains(part), "{part}: {answer}");
        }
        assert!(!answer.contains("guide.md"), "{answer}");
    };
    let _guard = lab.read_only();
    check(&lab.ask(&dir, CALLERS));
    check(&lab.ask(&dir, &["find", "price"]));
    let json: Value = serde_json::from_str(&lab.ask(&dir, &["code", "price", "--rel", "callers", "--json"])).unwrap();
    check(&json["coverage"]["notes"].to_string());
    assert_eq!((&json["stale"], &json["coverage"]["complete"]), (&json!(true), &json!(false)));
}

#[test]
fn a_worktree_past_the_limits_names_the_command() {
    let lab = Lab::new();
    fs::write(lab.store().join("config.toml"), "[index]\nauto_max_files = 2\n").unwrap();
    let dir = lab.worktree("../side", &["-b", "side"]);
    for _ in 0..2 {
        let answer = lab.ask(&dir, CALLERS);
        assert!(answer.contains("answered from the main checkout") && answer.contains("run `fox index`"), "{answer}");
        assert!(answer.contains("src/cart.py (new)"), "{answer}");
    }
    let answer = lab.mcp(&dir, "fox_graph", json!({"target": "price", "rel": "callers"}));
    assert!(answer.starts_with("note: answered from the main checkout") && answer.contains("src/cart.py (new)"), "{answer}");
    lab.index(&dir);
    assert_own(&lab.ask(&dir, CALLERS));
}

#[test]
fn a_handle_of_another_checkout_says_so() {
    let lab = Lab::new();
    let handle = |answer: &str| answer.split_whitespace().find(|w| w.trim_start_matches('~').starts_with("c:")).unwrap().to_string();
    let main = handle(&lab.ask(&lab.main(), &["find", "total", "--kind", "symbol"]));
    let dir = lab.worktree("../side", &["-b", "side"]);
    let own = handle(&lab.ask(&dir, &["find", "total", "--kind", "symbol"]));
    let read = |target: &str| lab.mcp(&dir, "fox_read", json!({"target": target}));
    assert!(read(&main).contains("another checkout"), "{}", read(&main));
    assert!(!read(&own).contains("another checkout"), "{}", read(&own));
}

#[test]
fn hooks_in_a_worktree_never_speak_for_the_main_checkout() {
    let lab = Lab::new();
    fs::write(lab.store().join("config.toml"), "[hooks]\ngrep_context = true\nprompt_context = true\n").unwrap();
    let dir = lab.worktree("../side", &["-b", "side"]);
    write(&dir, "src/till.py", "from price import price\n\n\ndef renamed_total():\n    return price(1)\n");
    let prompt = || lab.hook(&dir, "user-prompt-submit", json!({"prompt": "please look at `total` and `renamed_total`", "cwd": dir}));
    let first = prompt();
    assert!(!first.contains("total  src"), "{first}");
    lab.ask(&dir, CALLERS);
    let later = prompt();
    assert!(later.contains("renamed_total") && !later.contains("function total "), "{later}");
}

#[test]
fn rows_of_a_removed_worktree_go_when_the_next_worktree_is_indexed() {
    let lab = Lab::new();
    let gone = lab.worktree("../gone", &["-b", "gone"]);
    lab.ask(&gone, CALLERS);
    lab.git(&lab.main(), &["worktree", "remove", "--force", gone.to_str().unwrap()]);
    let next = lab.worktree("../next", &["-b", "next"]);
    lab.ask(&next, CALLERS);
    assert_eq!(lab.projects(), [lab.main().to_str().unwrap(), next.to_str().unwrap()]);
}

#[test]
fn renamed_deleted_new_and_edited_files_are_read_again_before_an_answer() {
    let lab = Lab::new();
    let main = lab.main();
    fs::rename(main.join("src/till.py"), main.join("src/desk.py")).unwrap();
    let answer = lab.ask(&main, CALLERS);
    assert!(answer.contains("desk.py") && !answer.contains("till.py"), "{answer}");
    fs::remove_file(main.join("src/desk.py")).unwrap();
    let answer = lab.ask(&main, CALLERS);
    assert!(!answer.contains("desk.py") && !answer.contains("total"), "{answer}");
    write(&main, "src/new/basket.py", "from price import price\n\n\ndef basket():\n    return price(4)\n");
    assert!(lab.ask(&main, CALLERS).contains("basket"));
    write(&main, "src/new/basket.py", "from price import price\n\n\ndef changed_basket():\n    return price(4)\n");
    assert!(lab.mcp(&main, "fox_graph", json!({"target": "price", "rel": "callers"})).contains("changed_basket"));
    write(&main, "docs/guide.md", "# Guide\n\n## Refund rules\n\nAsk first.\n");
    assert!(lab.ask(&main, &["find", "Refund rules"]).contains("docs/guide.md"));
}

#[test]
fn a_handle_outlives_edits_of_its_file() {
    let lab = Lab::new();
    let main = lab.main();
    let find = |q: &str, kind: &str| {
        let answer = lab.ask(&main, &["find", q, "--kind", kind]);
        answer.split_whitespace().next().unwrap().trim_start_matches('~').to_string()
    };
    let (total, file, guide) = (find("total", "symbol"), find("till.py", "file"), find("Guide", "doc"));
    for i in 0..3 {
        write(
            &main,
            "src/till.py",
            &format!("from price import price\n\nN = {i}\n\n\ndef first():\n    pass\n\n\ndef total():\n    return price({i})\n"),
        );
        write(&main, "docs/guide.md", &format!("# Guide\n\nThe till adds {i} prices.\n"));
        let answer = lab.ask(&main, &["code", &total, "--rel", "src"]);
        assert!(answer.contains("def total") && answer.contains(&format!("price({i})")), "{answer}");
        assert!(lab.mcp(&main, "fox_graph", json!({"target": total, "rel": "callees"})).contains("price"));
        assert!(lab.mcp(&main, "fox_read", json!({"target": file})).contains("first"));
        assert!(lab.mcp(&main, "fox_read", json!({"target": guide})).contains(&format!("adds {i} prices")));
    }
    write(&main, "src/till.py", "x = 1\n");
    let gone = lab.ask(&main, &["code", &total, "--rel", "src"]);
    assert!(gone.contains("no symbol matches"), "{gone}");
}

#[test]
fn a_store_that_cannot_be_written_never_lists_a_file_that_is_gone() {
    let lab = Lab::new();
    let main = lab.main();
    write(&main, "src/keep.py", "from price import price\n\n\ndef keep():\n    return price(5)\n");
    lab.index(&main);
    let _guard = lab.read_only();
    fs::remove_file(main.join("src/till.py")).unwrap();
    for args in [
        CALLERS,
        &["code", "price", "--rel", "refs"],
        &["code", "price", "--rel", "impact"],
        &["find", "total"],
        &["code", "total", "--rel", "src"],
    ] {
        let out = lab.fox(&main, args);
        let answer = String::from_utf8(out.stdout).unwrap() + &String::from_utf8_lossy(&out.stderr);
        let (note, rows) = answer.split_once('\n').unwrap();
        assert!(note.contains("out of date for 1 file: src/till.py (deleted)") && note.contains("read-only"), "{args:?}: {answer}");
        assert!(!rows.contains("src/till.py:") && !rows.contains("def total"), "{args:?}: {answer}");
    }
    assert!(lab.ask(&main, CALLERS).contains("keep"));
}

#[test]
fn an_index_run_that_takes_too_long_leaves_a_note() {
    let lab = Lab::new();
    let main = lab.main();
    let c = rusqlite::Connection::open(lab.store().join("fox.db")).unwrap();
    let id: i64 = c.query_row("SELECT id FROM project WHERE kind = 'repo'", [], |r| r.get(0)).unwrap();
    let lock =
        fs::OpenOptions::new().create(true).truncate(false).write(true).open(lab.store().join(format!("locks/run-{id}.lock"))).unwrap();
    lock.lock().unwrap();
    for i in 0..12 {
        write(&main, &format!("src/n{i:02}.py"), "x = 1\n");
    }
    fs::remove_file(main.join("src/till.py")).unwrap();
    let answer = lab.ask(&main, CALLERS);
    assert!(answer.starts_with("note: the index is out of date for 13 files: src/till.py (deleted), src/n00.py (new)"), "{answer}");
    assert!(answer.contains("+5 more") && !answer.contains("src/till.py:"), "{answer}");
    drop(lock);
}

#[test]
fn an_unchanged_project_is_not_indexed_again() {
    let lab = Lab::new();
    let main = lab.main();
    write(&main, "build/out.py", "y = 2\n");
    lab.ask(&main, CALLERS);
    let stamp = || {
        let c = rusqlite::Connection::open(lab.store().join("fox.db")).unwrap();
        c.query_row("SELECT v FROM meta WHERE k GLOB 'walked:*'", [], |r| r.get::<_, i64>(0)).unwrap()
    };
    let before = stamp();
    for _ in 0..3 {
        lab.ask(&main, CALLERS);
    }
    assert_eq!(stamp(), before);
    let c = rusqlite::Connection::open(lab.store().join("fox.db")).unwrap();
    c.execute("DELETE FROM meta WHERE k GLOB 'walked:*'", []).unwrap();
    lab.ask(&main, CALLERS);
    assert!(stamp() > before);
}
