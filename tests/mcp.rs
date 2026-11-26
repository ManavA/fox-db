use serde_json::{Value, json};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

fn call(root: &Path, home: &Path, store: &Path, tool: &str, args: Value) -> (bool, String) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_fox"))
        .arg("mcp")
        .current_dir(root)
        .env("HOME", home)
        .env("FOXDB_HOME", store)
        .env("FOXDB_CLAUDE_PROJECTS", home.join(".claude/projects"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(
        child.stdin.take().unwrap(),
        "{}",
        json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": tool, "arguments": args}})
    )
    .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    let response: Value = serde_json::from_slice(&output.stdout).unwrap();
    let result = &response["result"];
    (result["isError"].as_bool().unwrap_or(false), result["content"][0]["text"].as_str().unwrap().into())
}

#[test]
fn first_project_tool_call_can_read_the_index() {
    for (tool, args, expected) in [
        ("fox_find", json!({"q": "onboarding_leaf", "kind": "symbol"}), "onboarding_leaf"),
        ("fox_graph", json!({"target": "onboarding_leaf", "rel": "callers"}), "onboarding_parent"),
        ("fox_read", json!({"target": "main.rs"}), "onboarding_leaf"),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("repo");
        let home = temp.path().join("home");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(&home).unwrap();
        std::fs::write(root.join("main.rs"), "fn onboarding_leaf() {}\nfn onboarding_parent() { onboarding_leaf(); }\n").unwrap();
        let (error, answer) = call(&root, &home, &home.join("store"), tool, args);
        assert!(!error && answer.contains(expected) && !answer.starts_with("no "), "{tool}: {answer}");
    }
}

#[test]
fn automatic_index_respects_the_eligible_file_limit() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("repo");
    let home = temp.path().join("home");
    let store = home.join("store");
    std::fs::create_dir(&root).unwrap();
    std::fs::create_dir_all(&store).unwrap();
    std::fs::write(store.join("config.toml"), "[index]\nauto_max_files = 2\n").unwrap();
    std::fs::write(root.join(".ignore"), "ignored/\n").unwrap();
    std::fs::write(root.join("main.rs"), "fn onboarding_leaf() {}\n").unwrap();
    std::fs::create_dir(root.join("ignored")).unwrap();
    std::fs::write(root.join("ignored/file.rs"), "").unwrap();
    std::fs::write(root.join("extra.rs"), "").unwrap();

    let args = json!({"target": "main.rs"});
    let (error, answer) = call(&root, &home, &store, "fox_read", args.clone());
    assert!(error && answer.contains("2") && answer.contains("fox index"), "{answer}");
    std::fs::remove_file(root.join("extra.rs")).unwrap();
    let (error, answer) = call(&root, &home, &store, "fox_read", args);
    assert!(!error && answer.contains("onboarding_leaf"), "{answer}");
}

#[test]
fn automatic_index_refuses_home_and_filesystem_root() {
    let temp = tempfile::tempdir().unwrap();
    for root in [temp.path(), Path::new("/")] {
        let store = temp.path().join("store");
        let (error, answer) = call(root, temp.path(), &store, "fox_find", json!({"q": "onboarding_leaf"}));
        assert!(error && answer.contains("fox index"), "{}: {answer}", root.display());
        assert!(!store.exists());
    }
}

#[test]
fn automatic_index_refuses_worktree_with_home_as_the_shared_root() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let root = temp.path().join("worktree");
    let git_dir = home.join(".git/worktrees/worktree");
    let store = home.join("store");
    std::fs::create_dir_all(&git_dir).unwrap();
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join(".git"), format!("gitdir: {}\n", git_dir.display())).unwrap();
    std::fs::write(git_dir.join("HEAD"), "ref: refs/heads/worktree\n").unwrap();
    std::fs::write(git_dir.join("commondir"), "../..\n").unwrap();
    let (error, answer) = call(&root, &home, &store, "fox_graph", json!({"target": "onboarding_leaf"}));
    assert!(error && answer.contains("fox index"), "{answer}");
    assert!(!store.exists());
}

#[test]
fn first_queries_share_the_index_of_a_registered_project() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("repo");
    let home = temp.path().join("home");
    let store = home.join("store");
    std::fs::create_dir(&root).unwrap();
    std::fs::create_dir(&home).unwrap();
    std::fs::write(root.join("main.rs"), "fn onboarding_leaf() {}\n").unwrap();

    let (error, _) = call(&root, &home, &store, "fox_find", json!({"q": "onboarding_leaf", "project": "all"}));
    assert!(!error);
    let connection = rusqlite::Connection::open(store.join("fox.db")).unwrap();
    let loc = foxdb::project::locate(&root);
    assert!(foxdb::project::find(&connection, &loc).unwrap().is_none());
    let p = foxdb::project::ensure(&connection, &loc).unwrap();
    assert!(p.indexed_at.is_none());
    drop(connection);

    std::thread::scope(|s| {
        let find = s.spawn(|| call(&root, &home, &store, "fox_find", json!({"kind": "symbol", "q": "onboarding_leaf"})));
        let read = s.spawn(|| call(&root, &home, &store, "fox_read", json!({"target": "main.rs"})));
        for result in [find, read] {
            let (error, answer) = result.join().unwrap();
            assert!(!error && answer.contains("onboarding_leaf") && !answer.starts_with("no "), "{answer}");
        }
    });
}

#[test]
fn read_handles_without_a_store_do_not_start_an_index() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("repo");
    let home = temp.path().join("home");
    let store = home.join("store");
    std::fs::create_dir(&root).unwrap();
    std::fs::create_dir(&home).unwrap();
    for target in ["h:1", "x:1"] {
        let (error, answer) = call(&root, &home, &store, "fox_read", json!({"target": target}));
        assert!(error && answer.contains("no store yet"), "{target}: {answer}");
        assert!(!store.exists());
    }
}

#[test]
fn known_symbol_handles_work_from_an_over_limit_directory() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("repo");
    let over_limit = temp.path().join("over-limit");
    let home = temp.path().join("home");
    let store = home.join("store");
    std::fs::create_dir(&root).unwrap();
    std::fs::create_dir(&over_limit).unwrap();
    std::fs::create_dir_all(&store).unwrap();
    std::fs::write(store.join("config.toml"), "[index]\nauto_max_files = 1\n").unwrap();
    std::fs::write(root.join("main.rs"), "fn onboarding_leaf() {}\nfn onboarding_parent() { onboarding_leaf(); }\n").unwrap();
    for path in ["one.rs", "two.rs"] {
        std::fs::write(over_limit.join(path), "").unwrap();
    }

    let query = json!({"q": "onboarding_leaf", "kind": "symbol"});
    let (error, answer) = call(&root, &home, &store, "fox_find", query);
    assert!(!error && answer.contains("~c:"), "{answer}");
    let (error, answer) = call(&over_limit, &home, &store, "fox_find", json!({"q": "onboarding_leaf", "kind": "symbol", "project": "all"}));
    assert!(!error, "{answer}");
    let handle = answer.split_whitespace().find(|word| word.starts_with("~c:")).unwrap();
    let handle = format!("  {handle}  ");
    let (error, answer) = call(&over_limit, &home, &store, "fox_read", json!({"target": &handle}));
    assert!(!error && answer.contains("fn onboarding_leaf()"), "{answer}");
    let (error, answer) = call(&over_limit, &home, &store, "fox_graph", json!({"target": &handle, "rel": "callers"}));
    assert!(!error && answer.contains("onboarding_parent"), "{answer}");
    let (error, answer) = call(&over_limit, &home, &store, "fox_graph", json!({"target": handle, "rel": "packet"}));
    assert!(error && answer.contains("automatic indexing limit"), "{answer}");
}
