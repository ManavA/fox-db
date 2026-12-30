//! Answers come from the files of the checkout they are asked in: a linked worktree has an index
//! of its own from the first query, and files changed since the last index run are read again.

use serde_json::{Value, json};
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

struct Lab {
    dir: tempfile::TempDir,
}

fn write(dir: &Path, path: &str, text: &str) {
    let path = dir.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

/// What the command answers, or None when it still runs after `limit`. It is ended then.
fn within(limit: Duration, c: &mut Command) -> Option<Output> {
    let mut child = c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let end = Instant::now() + limit;
    while child.try_wait().unwrap().is_none() {
        if Instant::now() > end {
            child.kill().unwrap();
            child.wait().unwrap();
            return None;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    Some(child.wait_with_output().unwrap())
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
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("HOME", self.dir.path())
            .env("FOXDB_HOME", self.store())
            .env("FOXDB_CLAUDE_PROJECTS", self.dir.path().join("none"))
            .env("FOXDB_NO_DAEMON", "1")
            .env("FOXDB_NO_GLOBAL", "1")
            .env("GIT_CONFIG_NOSYSTEM", "1");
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

    /// A command that only a person may run. The program looks for an agent among its parents, so
    /// the shell that starts it is gone by then (see `detached_cli` in tests/mcp.rs).
    fn person(&self, dir: &Path, args: &[&str]) -> String {
        let done = tempfile::NamedTempFile::new().unwrap();
        let fox = self.command(dir);
        let script = r#"done=$1; shift; ( while [ ! -s "$done" ]; do sleep 0.01; done; "$@"; echo "$?" > "$done" ) </dev/null &"#;
        let mut child = Command::new("sh")
            .env_clear()
            .envs(fox.get_envs().filter_map(|(name, value)| value.map(|value| (name, value))))
            .current_dir(dir)
            .args(["-c", script, "person"])
            .arg(done.path())
            .arg(fox.get_program())
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        assert!(child.wait().unwrap().success());
        fs::write(done.path(), "ready\n").unwrap();
        let out = child.wait_with_output().unwrap();
        let code = fs::read_to_string(done.path()).unwrap();
        assert_eq!(code.trim(), "0", "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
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

// ---------------------------------------------------------------- memory belongs to the repository

/// Every way to look `word` up in saved notes from `dir`.
fn assert_note_found(lab: &Lab, dir: &Path, word: &str) {
    for kind in ["memory", "any", "recall"] {
        let answer = lab.ask(dir, &["find", word, "--kind", kind]);
        assert!(answer.contains(word) && answer.contains("g:"), "find --kind {kind} in {}: {answer}", dir.display());
    }
    assert!(lab.person(dir, &["mem", "list"]).contains(word), "list in {}", dir.display());
    assert!(lab.ask(dir, &["mem", "brief"]).contains(word), "CLI brief in {}", dir.display());
    assert!(lab.mcp(dir, "fox_find", json!({"q": word})).contains("g:"), "MCP find in {}", dir.display());
    assert!(lab.mcp(dir, "fox_memory", json!({"op": "recall", "q": word})).contains(word), "recall in {}", dir.display());
    assert!(lab.mcp(dir, "fox_memory", json!({"op": "brief"})).contains(word), "brief in {}", dir.display());
    let session = json!({"cwd": dir, "session_id": "s", "source": "startup"});
    assert!(lab.hook(dir, "session-start", session).contains(word), "session start in {}", dir.display());
}

/// The one note in a subagent's brief is the newest.
fn assert_in_subagent_brief(lab: &Lab, dir: &Path, word: &str) {
    let agent = json!({"cwd": dir, "session_id": "s", "agent_id": format!("{word}-{}", dir.display()), "agent_type": "worker"});
    let brief = lab.hook(dir, "subagent-start", agent);
    assert!(brief.contains(word), "{}: {brief}", dir.display());
}

fn handle(answer: &str, kind: &str) -> String {
    let found = answer.split_whitespace().find(|word| word.trim_start_matches('~').starts_with(kind));
    found.unwrap_or_else(|| panic!("no {kind} in {answer}")).trim_start_matches('~').trim_end_matches([',', ';']).to_string()
}

fn note(lab: &Lab, dir: &Path, text: &str) -> String {
    handle(&lab.ask(dir, &["mem", "note", text, "--kind", "fact"]), "g:")
}

#[test]
fn notes_and_handoffs_are_shared_by_every_checkout() {
    let lab = Lab::new();
    let main = lab.main();
    let side = lab.worktree("../side", &["-b", "side"]);
    let nested = lab.worktree("inner", &["--detach"]);
    // Seen before a worktree has an index, and after.
    note(&lab, &main, "zebra is the main note");
    for dir in [&side, &nested, &main] {
        assert_note_found(&lab, dir, "zebra");
        assert_in_subagent_brief(&lab, dir, "zebra");
    }
    note(&lab, &side, "walrus is the side note");
    lab.mcp(&nested, "fox_memory", json!({"op": "note", "text": "ocelot is the nested note", "kind": "fact"}));
    lab.mcp(&nested, "fox_memory", json!({"op": "note", "text": "plain lemur note"}));
    for dir in [&main, &side, &nested] {
        for word in ["walrus", "ocelot"] {
            assert_note_found(&lab, dir, word);
        }
        assert_in_subagent_brief(&lab, dir, "ocelot");
        assert!(lab.ask(dir, &["find", "lemur", "--kind", "memory"]).contains("lemur"));
    }

    let cart = handle(&lab.ask(&side, &["find", "cart_sum", "--kind", "symbol"]), "c:");
    let posted = lab.mcp(&side, "fox_memory", json!({"op": "post", "kind": "fact", "text": "gibbon is posted", "evidence": cart}));
    let post = handle(&posted, "h:");
    let packet = handle(&lab.mcp(&side, "fox_memory", json!({"op": "packet", "text": "goal okapi"})), "h:");
    assert!(lab.mcp(&side, "fox_read", json!({"target": packet})).contains("cart.py"), "the packet lists the worktree's files");
    let created = handle(&lab.ask(&nested, &["handoff", "create", "--goal", "tapir"]), "h:");
    for dir in [&main, &side, &nested] {
        assert!(lab.ask(dir, &["mem", "read"]).contains("gibbon"));
        assert!(lab.mcp(dir, "fox_memory", json!({"op": "read"})).contains("gibbon"));
        assert!(lab.mcp(dir, "fox_read", json!({"target": post})).contains("gibbon"));
        assert!(lab.ask(dir, &["handoff", "render", &packet]).contains("okapi"));
        assert!(lab.ask(dir, &["handoff", "render", &created]).contains("tapir"));
    }
    let report = json!({"cwd": side, "session_id": "s", "agent_id": "a1", "agent_type": "w", "last_assistant_message": "bonobo report"});
    lab.hook(&side, "subagent-stop", report);
    assert!(lab.ask(&main, &["mem", "read"]).contains("bonobo"));

    let edited = note(&lab, &main, "quokka before");
    lab.person(&side, &["mem", "edit", &edited, "quokka after"]);
    assert!(lab.ask(&main, &["mem", "show", &edited]).contains("quokka after"));
    lab.person(&nested, &["mem", "delete", &edited]);
    assert!(!lab.person(&main, &["mem", "list"]).contains("quokka"));
}

#[test]
fn session_digests_and_the_archive_follow_the_repository() {
    let lab = Lab::new();
    let main = lab.main();
    let side = lab.worktree("../side", &["-b", "side"]);
    let stop = |sid: &str, topic: &str| {
        let row = |role: &str, text: String| {
            json!({"type": role, "sessionId": sid, "cwd": side, "timestamp": "2026-01-01T00:00:00Z",
                   "message": {"role": role, "content": [{"type": "text", "text": text}]}})
        };
        let path = lab.dir.path().join(format!("{sid}.jsonl"));
        fs::write(&path, format!("{}\n{}\n", row("user", format!("add the {topic}")), row("assistant", format!("The {topic} is in."))))
            .unwrap();
        lab.hook(&side, "stop", json!({"cwd": side, "session_id": sid, "transcript_path": path}));
    };
    assert!(lab.person(&side, &["mem", "sessions", "on"]).contains("on for shop"));
    stop("s1", "stork feature");
    for dir in [&main, &side] {
        assert!(lab.ask(dir, &["find", "stork", "--kind", "recall"]).contains("stork"), "{}", dir.display());
        assert!(lab.person(dir, &["mem", "sessions"]).contains("on for shop; 1 stored"));
    }
    lab.person(&main, &["mem", "sessions", "off"]);
    stop("s2", "curlew feature");
    assert!(!lab.ask(&main, &["find", "curlew", "--kind", "recall"]).contains("add the curlew"));

    let old = note(&lab, &side, "dunlin is an old note");
    let c = rusqlite::Connection::open(lab.store().join("fox.db")).unwrap();
    let id = i64::from_str_radix(old.trim_start_matches("g:"), 16).unwrap();
    c.execute("UPDATE node SET meta = json_set(meta, '$.archived', 1, '$.person', NULL) WHERE id = ?1", [id]).unwrap();
    drop(c);
    for dir in [&main, &side] {
        assert!(lab.ask(dir, &["find", "dunlin", "--kind", "recall"]).contains("archived"), "{}", dir.display());
        assert!(lab.person(dir, &["mem", "list", "--archived"]).contains("dunlin"));
    }
    lab.person(&side, &["mem", "restore", &old]);
    assert!(lab.person(&main, &["mem", "list"]).contains("dunlin"));
}

#[test]
fn code_answers_in_a_worktree_hold_no_row_of_the_main_checkout() {
    let lab = Lab::new();
    let side = lab.worktree("../side", &["-b", "side"]);
    note(&lab, &lab.main(), "total counts prices");
    for args in [&["find", "total"][..], &["find", "guide", "--kind", "recall"], &["find", "till.py"], &["find", "price"]] {
        let answer = lab.ask(&side, args);
        for path in ["src/till.py:4", "docs/guide.md:1"] {
            assert!(answer.matches(path).count() <= 1, "{args:?}: {answer}");
        }
    }
    let both = lab.ask(&side, &["find", "total"]);
    assert!(both.contains("function total") && both.contains("counts prices"), "{both}");
    let digest = |dir: &Path| lab.ask(dir, &["find", "total", "--kind", "symbol"]);
    assert_ne!(handle(&digest(&side), "c:"), handle(&digest(&lab.main()), "c:"));
}

#[test]
fn removing_a_worktree_keeps_what_was_written_there() {
    let lab = Lab::new();
    let main = lab.main();
    let side = lab.worktree("../side", &["-b", "side"]);
    lab.ask(&side, CALLERS);
    let saved = note(&lab, &side, "heron outlives its worktree");
    let post = handle(&lab.mcp(&side, "fox_memory", json!({"op": "post", "kind": "finding", "text": "egret is posted"})), "h:");
    let sessions = lab.dir.path().join("sessions/-side");
    fs::create_dir_all(&sessions).unwrap();
    let line = |kind: &str, text: &str| {
        json!({"type": kind, "sessionId": "s1", "cwd": side, "timestamp": "2026-01-01T00:00:00Z",
               "message": {"role": kind, "content": [{"type": "text", "text": text}]}})
    };
    let log = format!(
        "{}\n{}\n",
        line("user", "please add the stork feature"),
        line("assistant", "Decided to use the stork because it is tall.")
    );
    fs::write(sessions.join("s1.jsonl"), log).unwrap();
    let none = lab.dir.path().join("none");
    let root = lab.dir.path().join("sessions");
    lab.ask(&main, &["ingest", "sessions", "--claude", root.to_str().unwrap(), "--codex", none.to_str().unwrap()]);
    let kept = || {
        assert_note_found(&lab, &main, "heron");
        assert!(lab.ask(&main, &["mem", "show", &saved]).contains("heron"));
        assert!(lab.mcp(&main, "fox_read", json!({"target": post})).contains("egret"));
        assert!(lab.ask(&main, &["find", "stork", "--kind", "recall"]).contains("stork"));
    };
    kept();
    lab.git(&main, &["worktree", "remove", "--force", side.to_str().unwrap()]);
    lab.index(&main);
    assert_eq!(lab.projects(), [main.to_str().unwrap()]);
    kept();
}

#[test]
fn notes_an_older_build_saved_under_a_worktree_move_to_the_repository() {
    for removed in [false, true] {
        let lab = Lab::new();
        let main = lab.main();
        let side = lab.worktree("../side", &["-b", "side"]);
        lab.ask(&side, CALLERS);
        let saved = note(&lab, &side, "puffin was saved in the worktree");
        let post = handle(&lab.mcp(&side, "fox_memory", json!({"op": "post", "kind": "finding", "text": "auklet is posted"})), "h:");
        let c = rusqlite::Connection::open(lab.store().join("fox.db")).unwrap();
        let old: i64 = c.query_row("SELECT id FROM project WHERE root = ?1", [side.to_str().unwrap()], |r| r.get(0)).unwrap();
        c.execute_batch(&format!(
            "UPDATE node SET project_id = {old}, meta = json_set(meta, '$.origin', {old}, '$.project', 'side') WHERE kind = 'memory';
             UPDATE handoff SET project_id = {old};"
        ))
        .unwrap();
        drop(c);
        if removed {
            lab.git(&main, &["worktree", "remove", "--force", side.to_str().unwrap()]);
            lab.index(&main);
        }
        assert_note_found(&lab, &main, "puffin");
        assert!(lab.ask(&main, &["mem", "show", &saved]).contains("Project: shop"));
        assert!(lab.ask(&main, &["mem", "read"]).contains("auklet"));
        assert!(lab.mcp(&main, "fox_read", json!({"target": post})).contains("auklet"));
    }
}

#[test]
fn a_note_about_a_file_is_stale_only_when_no_checkout_it_belongs_to_has_that_text() {
    let lab = Lab::new();
    let main = lab.main();
    let side = lab.worktree("../side", &["-b", "side"]);
    let other = lab.worktree("../other", &["-b", "other"]);
    write(&side, "src/price.py", "def price(x):\n    return x * 2\n");
    let save = |dir: &Path, text: &str| handle(&lab.ask(dir, &["mem", "note", text, "--kind", "fact", "--file", "src/price.py"]), "g:");
    let stale = |dir: &Path, note: &str| {
        let shown = lab.ask(dir, &["mem", "show", note]).contains("stale file evidence");
        assert_eq!(lab.ask(dir, &["mem", "check"]).contains(&format!("{note} stale")), shown, "check in {}", dir.display());
        let text = lab.ask(dir, &["mem", "show", note]);
        let word =
            text.lines().nth(1).unwrap().rsplit(':').next().unwrap().split_whitespace().next().unwrap().trim_matches('"').to_string();
        let brief = lab.mcp(dir, "fox_memory", json!({"op": "brief"}));
        assert_eq!(!brief.contains(&word), shown, "{word} in {}: {brief}", dir.display());
        assert_eq!(lab.ask(dir, &["find", &word, "--kind", "memory"]).contains("stale file evidence"), shown, "find in {}", dir.display());
        shown
    };
    let note = save(&side, "doubled in the worktree");
    for dir in [&side, &main, &other] {
        assert!(!stale(dir, &note), "main does not have the change yet: {}", dir.display());
    }
    write(&side, "src/price.py", "def price(x):\n    return x * 3\n");
    assert!(stale(&main, &note) && stale(&side, &note));

    write(&side, "src/price.py", "def price(x):\n    return x * 2\n");
    write(&main, "src/price.py", "def price(x):\n    return x * 2\n");
    lab.git(&main, &["worktree", "remove", "--force", side.to_str().unwrap()]);
    lab.index(&main);
    assert!(!stale(&main, &note) && !stale(&other, &note), "main has the change now");

    let old = save(&main, "tripled in main");
    write(&main, "src/price.py", "def price(x):\n    return x * 4\n");
    assert!(stale(&main, &old), "another worktree does not keep a note of main alive");
}

#[test]
fn settings_of_the_repository_hold_in_its_worktrees() {
    let lab = Lab::new();
    let main = lab.main();
    fs::create_dir_all(lab.store().join("projects")).unwrap();
    fs::write(lab.store().join("projects/shop.toml"), "skip = [\"src/cart.py\"]\n").unwrap();
    let side = lab.worktree("../side", &["-b", "side"]);
    let found = lab.ask(&side, &["find", "cart_sum", "--kind", "symbol"]);
    assert!(!found.contains("function cart_sum"), "{found}");

    note(&lab, &main, "ibis can be hidden");
    lab.person(&side, &["mem", "showing", "off"]);
    for dir in [&main, &side] {
        assert!(!lab.ask(dir, &["find", "ibis", "--kind", "memory"]).contains("g:"));
        assert!(!lab.mcp(dir, "fox_memory", json!({"op": "brief"})).contains("ibis"));
    }
    lab.person(&main, &["mem", "showing", "on"]);
    lab.person(&main, &["mem", "capture", "off"]);
    assert!(!lab.fox(&side, &["mem", "note", "ibis again"]).status.success());
    lab.person(&main, &["mem", "capture", "on"]);
    lab.person(&side, &["mem", "sync", "on"]);
    let status: Value = serde_json::from_str(&lab.person(&main, &["mem", "sync", "status", "--json"])).unwrap();
    assert!(status.to_string().contains("shop") && !status.to_string().contains("side"), "{status}");
}

#[test]
fn why_and_questions_in_a_worktree_use_the_notes_of_the_repository() {
    let lab = Lab::new();
    let main = lab.main();
    let side = lab.worktree("../side", &["-b", "side"]);
    note(&lab, &main, "`cart_sum` adds the toucan fee");
    let asks: [&[&str]; 2] = [&["why", "cart_sum"], &["find", "what does cart_sum do with the toucan fee"]];
    for args in asks {
        let answer = lab.ask(&side, args);
        assert!(answer.contains("adds the toucan fee"), "{args:?}: {answer}");
    }
    lab.person(&main, &["mem", "showing", "off"]);
    for args in asks {
        let answer = lab.ask(&side, args);
        assert!(!answer.contains("adds the toucan fee"), "{args:?}: {answer}");
    }
}

#[test]
fn the_fact_gate_judges_a_worktree_by_its_own_files() {
    let lab = Lab::new();
    fs::write(lab.store().join("config.toml"), "[hooks]\nfact_gate = true\n").unwrap();
    for dir in [lab.worktree("../side", &["-b", "side"]), lab.worktree("inner", &["--detach"])] {
        let cat = |file: &str| {
            let input = json!({"cwd": dir, "session_id": "s", "tool_name": "Bash", "tool_input": {"command": format!("cat src/{file}")}});
            lab.hook(&dir, "pre-tool-use", input)
        };
        assert_eq!(cat("carts.py"), "", "no index yet");
        lab.ask(&dir, CALLERS);
        assert!(cat("carts.py").contains("did you mean `src/cart.py`"), "{}", cat("carts.py"));
        assert_eq!(cat("cart.py"), "");
    }
}

#[test]
fn mcp_answers_from_a_store_it_cannot_write() {
    let lab = Lab::new();
    let main = lab.main();
    note(&lab, &main, "condor is readable");
    let _guard = lab.read_only();
    assert!(lab.mcp(&main, "fox_graph", json!({"target": "price", "rel": "callers"})).contains("total"));
    assert!(lab.mcp(&main, "fox_find", json!({"q": "total"})).contains("src/till.py"));
    assert!(lab.mcp(&main, "fox_read", json!({"target": "price"})).contains("def price"));
    for args in [json!({"op": "recall", "q": "condor"}), json!({"op": "brief"})] {
        let answer = lab.mcp(&main, "fox_memory", args);
        assert!(answer.contains("condor"), "{answer}");
    }
}

// ---------------------------------------------------------------- attacks of the review

fn sql(lab: &Lab) -> rusqlite::Connection {
    rusqlite::Connection::open(lab.store().join("fox.db")).unwrap()
}

/// Put every note and handoff under the project of the worktree at `side`, as an older build did.
fn move_to_worktree(lab: &Lab, side: &Path) -> i64 {
    let c = sql(lab);
    let id = |root: &Path| c.query_row("SELECT id FROM project WHERE root = ?1", [root.to_str().unwrap()], |r| r.get::<_, i64>(0)).unwrap();
    let (old, main) = (id(side), id(&lab.main()));
    c.execute_batch(&format!(
        "UPDATE node SET project_id = {old}, key = replace(key, ':{main}:', ':{old}:'),
           meta = json_set(meta, '$.origin', {old}, '$.project', 'side') WHERE kind = 'memory' AND project_id = {main};
         UPDATE handoff SET project_id = {old};"
    ))
    .unwrap();
    old
}

#[test]
fn moving_notes_to_the_repository_trims_nothing() {
    let lab = Lab::new();
    let (main, side) = (lab.main(), lab.worktree("../side", &["-b", "side"]));
    lab.ask(&side, CALLERS);
    note(&lab, &main, "seed");
    let c = sql(&lab);
    let copies = |project: &Path, word: &str| {
        c.execute(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 150)
             INSERT INTO node(project_id, kind, key, name, line, tier, source, meta, updated_at)
             SELECT p.id, 'memory', 'durable:' || p.id || ':' || ?2 || i, ?2 || i, 1, 2, 'note',
                    json_set(s.meta, '$.text', ?2 || i, '$.origin', p.id, '$.person', json('false')), 1
             FROM n, project p, (SELECT meta FROM node WHERE name = 'seed') s WHERE p.root = ?1",
            [project.to_str().unwrap(), word],
        )
        .unwrap()
    };
    assert_eq!(copies(&main, "mainnote") + copies(&side, "sidenote"), 300);
    for _ in 0..2 {
        let list = lab.person(&main, &["mem", "list"]);
        assert_eq!((list.matches("mainnote").count(), list.matches("sidenote").count()), (150, 150));
    }
}

#[test]
fn a_moved_note_or_decision_is_known_when_it_is_saved_again() {
    let lab = Lab::new();
    let (main, side) = (lab.main(), lab.worktree("../side", &["-b", "side"]));
    lab.ask(&side, CALLERS);
    let plain = ["mem", "note", "dunlin fact", "--kind", "fact"];
    let filed = ["mem", "note", "dunlin file", "--kind", "fact", "--file", "src/price.py"];
    let first = ["mem", "note", "Use dunlin", "--kind", "decision", "--reason", "Old"];
    let saved: Vec<String> = [&plain[..], &filed, &first].iter().map(|args| handle(&lab.ask(&main, args), "g:")).collect();
    let quick = lab.mcp(&main, "fox_memory", json!({"op": "note", "text": "dunlin quick"}));
    lab.ask(&main, &["mem", "note", "Use plover", "--kind", "decision", "--reason", "New", "--supersedes", &saved[2]]);
    move_to_worktree(&lab, &side);

    assert_eq!(handle(&lab.ask(&main, &plain), "g:"), saved[0]);
    assert_eq!(handle(&lab.ask(&main, &filed), "g:"), saved[1]);
    assert_eq!(handle(&lab.mcp(&side, "fox_memory", json!({"op": "note", "text": "dunlin quick"})), "g:"), handle(&quick, "g:"));
    let again = lab.fox(&main, &first);
    assert!(!again.status.success() && String::from_utf8_lossy(&again.stderr).contains("was replaced"), "{again:?}");
}

#[test]
fn the_stricter_memory_setting_wins_when_a_worktree_moves_to_the_repository() {
    for config in [false, true] {
        let lab = Lab::new();
        let (main, side) = (lab.main(), lab.worktree("../side", &["-b", "side"]));
        lab.ask(&side, CALLERS);
        let c = sql(&lab);
        if config {
            fs::write(lab.store().join("config.toml"), "[memory.projects.side]\ncapture = false\n").unwrap();
        } else {
            c.execute("INSERT INTO meta(k, v) SELECT 'memory:capture:' || id, 0 FROM project WHERE name = 'side'", []).unwrap();
        }
        let refused = |dir: &Path| {
            let out = lab.fox(dir, &["mem", "note", "godwit", "--kind", "fact"]);
            !out.status.success() && String::from_utf8_lossy(&out.stderr).contains("saving is off")
        };
        assert!(refused(&main) && refused(&side), "config {config}");
        lab.person(&main, &["mem", "capture", "on"]);
        assert!(!refused(&main) && !refused(&side), "a person can turn it on again, config {config}");
    }
}

fn shown(lab: &Lab, dir: &Path, target: &str) -> String {
    let out = lab.fox(dir, &["code", target, "--rel", "src"]);
    String::from_utf8([out.stdout, out.stderr].concat()).unwrap()
}

fn handle_at(lab: &Lab, path: &str, line: i64) -> String {
    let id: i64 = sql(lab)
        .query_row("SELECT id FROM node WHERE path = ?1 AND line = ?2 AND kind IN ('symbol', 'doc_section')", (path, line), |r| r.get(0))
        .unwrap();
    format!("{}:{id:x}", if path.ends_with(".md") { "d" } else { "c" })
}

#[test]
fn an_old_handle_never_shows_another_definition_of_the_same_name() {
    const LOOK: &str = "from an older index";
    let lab = Lab::bare();
    let main = lab.main();
    let display = "impl Display for P {\n    fn fmt(&self, f: &mut F) -> R {\n        f.one()\n    }\n}\n";
    let debug = "impl Debug for P {\n    fn fmt(&self, f: &mut F) -> R {\n        f.two()\n    }\n}\n";
    write(&main, "src/p.rs", &format!("struct P;\n{display}{debug}"));
    let getter = "    @property\n    def size(self):\n        return self._one\n";
    let setter = "    @size.setter\n    def size(self, value):\n        self._two = value\n";
    write(&main, "src/box.py", &format!("class Box:\n{getter}{setter}"));
    write(&main, "docs/use.md", "# Tool\n\n## Usage\n\nfirst\n\n## Usage\n\nsecond\n");
    write(&main, "docs/two.md", "# A\n\n## Usage\n\nfirst\n\n# B\n\n## Usage\n\nsecond\n");
    lab.index(&main);
    let fmt = (handle_at(&lab, "src/p.rs", 3), handle_at(&lab, "src/p.rs", 8));
    let size = handle_at(&lab, "src/box.py", 3);
    let usage = (handle_at(&lab, "docs/use.md", 3), handle_at(&lab, "docs/use.md", 7));
    let under_b = handle_at(&lab, "docs/two.md", 9);

    write(&main, "src/p.rs", &format!("struct P;\n{debug}"));
    write(&main, "src/box.py", &format!("class Box:\n{setter}"));
    write(&main, "docs/use.md", "# Tool\n\n## Usage\n\nsecond\n");
    write(&main, "docs/two.md", "# B\n\nintro\n\n## Usage\n\nsecond\n");
    for (gone, other) in [(&fmt.0, "two"), (&size, "_two")] {
        let text = shown(&lab, &main, gone);
        assert!(text.contains(LOOK) && !text.contains(other), "{gone}: {text}");
        let read = lab.mcp(&main, "fox_graph", json!({"target": gone, "rel": "callees"}));
        assert!(read.contains(LOOK), "{read}");
    }
    assert!(shown(&lab, &main, &fmt.1).contains("two"));
    let read = |target: &str| {
        let ask =
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "fox_read", "arguments": {"target": target}}});
        let mut server = lab.command(&main).arg("mcp").stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        writeln!(server.stdin.take().unwrap(), "{ask}").unwrap();
        String::from_utf8(server.wait_with_output().unwrap().stdout).unwrap()
    };
    for section in [&usage.0, &usage.1] {
        let text = read(section);
        assert!(text.contains(LOOK) && !text.contains("second"), "{text}");
    }
    assert!(read(&under_b).contains("second"));

    // The body of the only `fmt` left changes, and the only one is another trait's.
    let left = handle_at(&lab, "src/p.rs", 3);
    write(&main, "src/p.rs", &format!("struct P;\n{}", debug.replace("f.two()", "f.three()")));
    assert!(shown(&lab, &main, &left).contains("three"));
    let left = handle_at(&lab, "src/p.rs", 3);
    write(&main, "src/p.rs", &format!("struct P;\n{display}"));
    let text = shown(&lab, &main, &left);
    assert!(text.contains(LOOK) && !text.contains("f.one"), "{text}");
}

#[test]
fn a_handle_of_the_main_checkout_shows_the_main_checkouts_code() {
    let lab = Lab::new();
    let main = lab.main();
    let side = lab.worktree("../side", &["-b", "side"]);
    let total = handle_at(&lab, "src/till.py", 4);
    write(&side, "src/till.py", "def early():\n    return 'early'\n\n\ndef wrong():\n    return 'wrong'\n");
    lab.ask(&side, CALLERS);
    for _ in 0..2 {
        let text = shown(&lab, &side, &total);
        assert!(text.contains("def total") && !text.contains("wrong"), "{text}");
        let read = lab.mcp(&side, "fox_read", json!({"target": total}));
        assert!(read.contains("def total") && !read.contains("wrong"), "{read}");
        // The same after main's own file moved on.
        write(&main, "src/till.py", "from price import price\n\nN = 1\n\n\ndef total():\n    return price(9)\n");
    }
}

#[test]
fn an_ignore_file_that_is_a_device_or_a_pipe_stops_nothing() {
    for name in [".ignore", ".gitignore"] {
        for dir in ["", "src/"] {
            let lab = Lab::new();
            let main = lab.main();
            let at = main.join(format!("{dir}{name}"));
            let _ = fs::remove_file(&at);
            std::os::unix::fs::symlink("/dev/zero", &at).unwrap();
            write(&main, "src/new.py", "def fresh_one():\n    pass\n");
            let started = Instant::now();
            let limited = |args: &[&str]| {
                let fox = lab.command(&main);
                let mut c = Command::new("sh");
                // macOS has no limit for the address space.
                let limit = if cfg!(target_os = "linux") { "ulimit -v 4000000; " } else { "" };
                c.args(["-c", &format!("{limit}exec \"$@\""), "sh"]).arg(fox.get_program()).args(args);
                c.env_clear().envs(fox.get_envs().filter_map(|(k, v)| v.map(|v| (k, v)))).current_dir(&main);
                within(Duration::from_secs(20), &mut c).unwrap_or_else(|| panic!("{at:?} hangs {args:?}"))
            };
            let out = limited(&["find", "fresh_one"]);
            assert!(String::from_utf8_lossy(&out.stdout).contains("src/new.py"), "{at:?}: {out:?}");
            fs::remove_file(&at).unwrap();
            assert!(Command::new("mkfifo").arg(&at).status().unwrap().success());
            write(&main, "src/newer.py", "def fresher_one():\n    pass\n");
            let out = limited(&["find", "fresher_one"]);
            assert!(String::from_utf8_lossy(&out.stdout).contains("src/newer.py"), "{at:?}: {out:?}");
            assert!(started.elapsed().as_secs() < 15);
        }
    }
}

#[test]
fn hooks_at_the_same_time_start_one_index_run() {
    let lab = Lab::new();
    fs::write(lab.store().join("config.toml"), "[hooks]\nprompt_context = true\n").unwrap();
    let main = lab.main();
    let side = lab.worktree("../side", &["-b", "side"]);
    // Each run waits for this lock, so all that start are alive together.
    let pid: i64 = sql(&lab).query_row("SELECT id FROM project WHERE name = 'shop'", [], |r| r.get(0)).unwrap();
    let hold = fs::File::create(lab.store().join(format!("locks/run-{pid}.lock"))).unwrap();
    hold.lock().unwrap();
    let c = sql(&lab);
    write(&main, "src/till.py", "from price import price\n\n\ndef total():\n    return price(3)\n");
    // A copy of the program in this folder tells its runs from those of other tests.
    let fox = lab.dir.path().join("fox");
    assert!(Command::new("cp").arg(env!("CARGO_BIN_EXE_fox")).arg(&fox).status().unwrap().success());
    let runs = || {
        let out = Command::new("ps").args(["-axww", "-o", "pid=,args="]).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        let name = format!("{}/fox ", lab.dir.path().file_name().unwrap().to_str().unwrap());
        let list = String::from_utf8_lossy(&out.stdout).into_owned();
        list.lines()
            .filter_map(|line| line.split_once(&name))
            .filter(|(_, args)| args.starts_with("index ") || args.starts_with("_mcp-index"))
            .count()
    };
    for dir in [&main, &side] {
        if dir == &side {
            c.execute_batch("BEGIN IMMEDIATE").unwrap();
        }
        let before = runs();
        let ask = json!({"cwd": dir, "session_id": "s", "prompt": "what does `price` do in src/price.py"}).to_string();
        let hooks: Vec<_> = (0..15)
            .map(|_| {
                let like = lab.command(dir);
                let mut child = Command::new(&fox)
                    .env_clear()
                    .envs(like.get_envs().filter_map(|(k, v)| v.map(|v| (k, v))))
                    .current_dir(dir)
                    .args(["hook", "user-prompt-submit"])
                    .stdin(Stdio::piped())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .unwrap();
                child.stdin.take().unwrap().write_all(ask.as_bytes()).unwrap();
                child
            })
            .collect();
        for mut hook in hooks {
            hook.wait().unwrap();
        }
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(runs() - before, 1, "in {}", dir.display());
    }
    c.execute_batch("ROLLBACK").unwrap();
}

#[test]
fn a_new_file_is_seen_whatever_the_folder_times_say() {
    for case in ["empty folder", "restored time", "future index"] {
        let lab = Lab::bare();
        let main = lab.main();
        fs::create_dir_all(main.join("lib/deep")).unwrap();
        lab.index(&main);
        std::thread::sleep(Duration::from_millis(60));
        lab.ask(&main, CALLERS);
        if case == "future index" {
            sql(&lab).execute("UPDATE meta SET v = v + 86400000 WHERE k GLOB 'walked:*'", []).unwrap();
        }
        let file = if case == "empty folder" { "lib/deep/more.py" } else { "src/more.py" };
        write(&main, file, "from price import price\n\n\ndef more_calls():\n    return price(7)\n");
        if case == "restored time" {
            let then = std::time::UNIX_EPOCH + Duration::from_secs(1_577_836_800);
            fs::File::open(main.join("src")).unwrap().set_modified(then).unwrap();
        }
        let answer = lab.ask(&main, CALLERS);
        assert!(answer.contains("more_calls"), "{case}: {answer}");
    }
}

#[test]
fn an_edit_that_keeps_size_and_time_is_read_again() {
    let lab = Lab::new();
    let main = lab.main();
    std::thread::sleep(Duration::from_millis(60));
    for (path, old, new) in [("src/till.py", "total", "tutti"), ("docs/guide.md", "adds", "eats")] {
        let file = main.join(path);
        let time = fs::metadata(&file).unwrap().modified().unwrap();
        let text = fs::read_to_string(&file).unwrap().replace(old, new);
        fs::write(&file, text).unwrap();
        fs::File::options().write(true).open(&file).unwrap().set_modified(time).unwrap();
        let answer = lab.ask(&main, &["find", new]);
        assert!(answer.contains(path) && !answer.contains("no matches"), "{path}: {answer}");
    }
}

#[test]
fn a_worktree_follows_the_tier_rules_of_the_main_checkout_at_once() {
    let lab = Lab::new();
    let side = lab.worktree("../side", &["-b", "side"]);
    let rules = lab.store().join("projects/shop.toml");
    fs::create_dir_all(rules.parent().unwrap()).unwrap();
    fs::write(&rules, "skip = [\"src/cart.py\"]\n").unwrap();
    assert!(!lab.ask(&side, &["find", "cart_sum", "--kind", "symbol"]).contains("function cart_sum"));
    std::thread::sleep(Duration::from_millis(60));
    fs::write(&rules, "").unwrap();
    assert!(lab.ask(&side, &["find", "cart_sum", "--kind", "symbol"]).contains("function cart_sum"));
    fs::write(&rules, "skip = [\"src/cart.py\"]\n").unwrap();
    assert!(!lab.ask(&side, &["find", "cart_sum", "--kind", "symbol"]).contains("function cart_sum"));
}

// ---------------------------------------------------------------- attacks of the second review

#[test]
fn a_change_of_the_git_setting_that_names_the_global_ignore_file_is_seen() {
    let lab = Lab::new();
    let main = lab.main();
    write(&main, "gen/made.py", "from price import price\n\n\ndef made_sum():\n    return price(4)\n");
    assert!(lab.ask(&main, CALLERS).contains("made_sum"));
    let ignore = lab.dir.path().join("global-ignore");
    fs::write(&ignore, "gen/\n").unwrap();
    let config = lab.dir.path().join(".gitconfig");
    fs::write(&config, format!("[core]\n\texcludesFile = {}\n", ignore.display())).unwrap();
    assert!(!lab.ask(&main, CALLERS).contains("made_sum"));
    std::thread::sleep(Duration::from_millis(60));
    lab.ask(&main, CALLERS);
    fs::remove_file(&config).unwrap();
    let answer = lab.ask(&main, CALLERS);
    assert!(answer.contains("made_sum"), "{answer}");
}

#[test]
fn an_old_handle_is_refused_when_what_holds_the_definition_changed() {
    let cases = [
        ("src/o.js", 2, "const a = {\n  run() {\n    return 1;\n  },\n};\n", "const b = {\n  run() {\n    return 2;\n  },\n};\n"),
        ("src/n.cpp", 2, "namespace A {\nint go() {\n  return 1;\n}\n}\n", "namespace B {\nint go() {\n  return 2;\n}\n}\n"),
        (
            "src/n.ts",
            2,
            "namespace A {\n  function go() {\n    return 1;\n  }\n}\n",
            "namespace B {\n  function go() {\n    return 2;\n  }\n}\n",
        ),
        ("src/c.rs", 2, "#[cfg(unix)]\nfn go() -> u8 {\n    1\n}\n", "#[cfg(windows)]\nfn go() -> u8 {\n    2\n}\n"),
        (
            "src/m.rs",
            3,
            "#[cfg(unix)]\nmod os {\n    fn go() -> u8 {\n        1\n    }\n}\n",
            "#[cfg(windows)]\nmod os {\n    fn go() -> u8 {\n        2\n    }\n}\n",
        ),
        ("src/c.c", 2, "#ifdef A\nint go(void) {\n  return 1;\n}\n#endif\n", "#ifdef B\nint go(void) {\n  return 2;\n}\n#endif\n"),
        ("src/d.py", 2, "if A:\n    def go():\n        return 1\n", "if B:\n    def go():\n        return 2\n"),
        (
            "src/t.js",
            2,
            "describe('a', () => {\n  function go() {\n    return 1;\n  }\n});\n",
            "describe('b', () => {\n  function go() {\n    return 2;\n  }\n});\n",
        ),
    ];
    let lab = Lab::bare();
    let main = lab.main();
    for (path, _, old, _) in cases {
        write(&main, path, old);
    }
    lab.index(&main);
    let mut shown_other = vec![];
    let mut lost = vec![];
    for (path, line, old, new) in cases {
        let before = handle_at(&lab, path, line);
        // An edit of the body alone is followed, and so is a line that moved.
        write(&main, path, &format!("\n{}", old.replace('1', "11")));
        let text = shown(&lab, &main, &before);
        if !text.contains("11") {
            lost.push(format!("{path}: {text}"));
        }
        let before = handle_at(&lab, path, line + 1);
        write(&main, path, new);
        let text = shown(&lab, &main, &before);
        if !text.contains("from an older index") {
            shown_other.push(format!("{path}: {text}"));
        }
    }
    assert!(shown_other.is_empty() && lost.is_empty(), "other: {shown_other:#?} lost: {lost:#?}");
}

fn only_record(lab: &Lab, folder: &str) -> PathBuf {
    let files: Vec<_> = fs::read_dir(lab.store().join(folder)).unwrap().map(|e| e.unwrap().path()).collect();
    assert_eq!(files.len(), 1, "{files:?}");
    files[0].clone()
}

#[test]
fn a_record_that_is_a_pipe_or_lost_a_folder_misleads_no_answer() {
    let lab = Lab::new();
    let main = lab.main();
    std::thread::sleep(Duration::from_millis(60));
    lab.ask(&main, CALLERS);
    let tree = only_record(&lab, "tree");

    // Without its entry (name, time, length of its files, files) a folder that got a file would
    // not be looked at.
    let mut record = fs::read(&tree).unwrap();
    let at = record.windows(4).rposition(|bytes| bytes == b"src\0").unwrap();
    let length = u64::from_le_bytes(record[at + 12..at + 20].try_into().unwrap()) as usize;
    record.drain(at..at + 20 + length);
    fs::write(&tree, record).unwrap();
    write(&main, "src/more.py", "from price import price\n\n\ndef more_calls():\n    return price(7)\n");
    let answer = lab.ask(&main, CALLERS);
    assert!(answer.contains("more_calls"), "{answer}");

    let old = handle_at(&lab, "src/till.py", 4);
    write(&main, "src/till.py", "from price import price\n\n\ndef total():\n    return price(3)\n");
    lab.ask(&main, CALLERS);
    let pid = tree.file_name().unwrap().to_str().unwrap().to_string();
    for record in [tree.clone(), only_record(&lab, "handles"), lab.store().join(format!("locks/unindexed-{pid}"))] {
        let _ = fs::remove_file(&record);
        assert!(Command::new("mkfifo").arg(&record).status().unwrap().success());
        write(
            &main,
            "src/till.py",
            &format!("from price import price\n\n\ndef total():\n    return price({})\n", record.as_os_str().len()),
        );
        let answer = within(Duration::from_secs(10), lab.command(&main).args(["code", &old, "--rel", "src"]));
        assert!(answer.is_some(), "{record:?} hangs a query");
        let _ = fs::remove_file(&record);
    }
}

#[test]
fn a_file_whose_name_the_index_cannot_hold_is_mentioned() {
    use std::os::unix::ffi::OsStrExt;
    const TAX: &[&str] = &["code", "tax", "--rel", "callers"];
    for name in [&b"caf\xe9.rs"[..], b"back\\slash.rs", b"d\xe9/inner.rs"] {
        // APFS takes only names in UTF-8.
        if cfg!(target_os = "macos") && std::str::from_utf8(name).is_err() {
            continue;
        }
        let lab = Lab::bare();
        let main = lab.main();
        write(&main, "src/tax.rs", "pub fn tax() -> u8 {\n    1\n}\n\nfn owed() -> u8 {\n    tax()\n}\n");
        lab.index(&main);
        let answer = lab.ask(&main, TAX);
        assert!(answer.contains("all accounted for"), "{answer}");
        let file = main.join("src").join(std::ffi::OsStr::from_bytes(name));
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "fn odd() -> u8 {\n    tax()\n}\n").unwrap();
        for again in [false, false, true] {
            if again {
                lab.index(&main);
            }
            let answer = lab.ask(&main, TAX);
            assert!(answer.contains("cannot hold the name") && !answer.contains("out of date"), "{name:?}: {answer}");
            let json: Value = serde_json::from_str(&lab.ask(&main, &[TAX, &["--json"]].concat())).unwrap();
            assert_eq!(json["coverage"]["complete"], false, "{json}");
        }
        fs::remove_file(&file).unwrap();
        if name.contains(&b'/') {
            fs::remove_dir(file.parent().unwrap()).unwrap();
        }
        let answer = lab.ask(&main, TAX);
        assert!(answer.contains("all accounted for"), "{answer}");
    }
}

#[test]
fn a_note_from_a_moved_worktree_is_there_after_the_repair() {
    let lab = Lab::new();
    let main = lab.main();
    lab.worktree("../wt", &["-b", "wt"]);
    let moved = main.parent().unwrap().join("wtx");
    fs::rename(main.parent().unwrap().join("wt"), &moved).unwrap();
    note(&lab, &moved, "whimbrel moved");
    note(&lab, &moved.join("src"), "whimbrel below");
    // A plain folder with notes of its own is no part of the repository.
    let plain = main.parent().unwrap().join("plain");
    write(&plain, "a.py", "x = 1\n");
    note(&lab, &plain, "godwit elsewhere");
    lab.git(&main, &["worktree", "repair", "../wtx"]);
    for dir in [&main, &moved, &main] {
        let list = lab.person(dir, &["mem", "list"]);
        assert!(list.contains("whimbrel moved") && list.contains("whimbrel below") && !list.contains("godwit"), "{dir:?}: {list}");
    }
    assert!(lab.person(&plain, &["mem", "list"]).contains("godwit elsewhere"));
}

/// `fox find` searches while it checks the files, and once more when they changed.
#[test]
fn a_search_beside_the_check_answers_for_the_files_as_they_are() {
    let lab = Lab::new();
    let main = lab.main();
    std::thread::sleep(Duration::from_millis(60));
    let search = ["find", "brand_new_price"];
    assert!(!lab.ask(&main, &search).contains("src/brand.py"));
    write(&main, "src/brand.py", "def brand_new_price(kind):\n    return 3\n");
    let answer = lab.ask(&main, &search);
    assert!(answer.contains("src/brand.py") && !answer.contains("note:"), "{answer}");
    fs::remove_file(main.join("src/brand.py")).unwrap();
    assert!(!lab.ask(&main, &search).contains("src/brand.py"));
}
