use serde_json::{Value, json};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

fn fox(root: &Path, home: &Path, store: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_fox"));
    command.current_dir(root).env("HOME", home).env("FOXDB_HOME", store).env("FOXDB_CLAUDE_PROJECTS", home.join(".claude/projects"));
    command
}

fn call(root: &Path, home: &Path, store: &Path, tool: &str, args: Value) -> (bool, String) {
    let mut child = fox(root, home, store).arg("mcp").stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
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
fn read_saved_handoff_before_store_migration() {
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("store");
    assert!(!call(temp.path(), temp.path(), &store, "fox_find", json!({"q": "leaf", "project": "all"})).0);
    let c = rusqlite::Connection::open(store.join("fox.db")).unwrap();
    let p = foxdb::project::ensure(&c, &foxdb::project::locate(temp.path())).unwrap();
    let id = foxdb::handoff::post(
        &c,
        &foxdb::handoff::Post { project_id: p.id, kind: "finding", text: "Saved before migration", ..Default::default() },
    )
    .unwrap();
    c.pragma_update(None, "user_version", foxdb::db::LATEST - 1).unwrap();
    drop(c);

    let (error, answer) = call(temp.path(), temp.path(), &store, "fox_read", json!({"target": foxdb::handoff::handle(id)}));
    assert!(!error && answer.contains("Saved before migration"), "{answer}");
}

/// A post is refused before the first index, but it makes the store.
fn make_store(home: &Path, store: &Path) {
    fox(home, home, store).args(["mem", "post", "hello"]).output().unwrap();
    assert!(store.join("fox.db").exists());
}

/// Memory notes in the store once the index run that `command` starts has ended.
fn global_notes_after(home: &Path, store: &Path, mut command: Command) -> i64 {
    let ran = format!("{command:?}");
    let note = home.join(".claude/projects/other/memory/planted.md");
    std::fs::create_dir_all(note.parent().unwrap()).unwrap();
    std::fs::write(note, "name: planted\nplanted secret plan\n").unwrap();
    let mut child = command.stdin(Stdio::piped()).stdout(Stdio::null()).spawn().unwrap();
    writeln!(
        child.stdin.take().unwrap(),
        "{}",
        json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
               "params": {"name": "fox_memory", "arguments": {"op": "post", "text": "hello"}}})
    )
    .unwrap();
    child.wait().unwrap();
    let started = std::time::Instant::now();
    loop {
        let ready = "SELECT count(*) FROM project WHERE indexed_at IS NOT NULL AND kind != 'global'";
        if let Ok(c) = rusqlite::Connection::open_with_flags(store.join("fox.db"), rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            && c.query_row(ready, [], |r| r.get::<_, i64>(0)).is_ok_and(|n| n > 0)
        {
            return c.query_row("SELECT count(*) FROM node WHERE kind = 'memory'", [], |r| r.get(0)).unwrap();
        }
        assert!(started.elapsed().as_secs() < 30, "no index run ended after {ran}");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

#[test]
fn no_global_setting_holds_for_every_index_run_it_leads_to() {
    for (setting, notes) in [("", 1), ("0", 1), ("1", 0)] {
        for args in [&["mcp"][..], &["mem", "brief"], &["find", "leaf"], &["index", "--quiet"]] {
            let temp = tempfile::tempdir().unwrap();
            let (root, home) = (temp.path().join("folder"), temp.path().join("home"));
            std::fs::create_dir(&root).unwrap();
            std::fs::create_dir(&home).unwrap();
            std::fs::write(root.join("main.rs"), "fn leaf() {}\n").unwrap();
            let store = home.join("store");
            make_store(&home, &store);
            let mut command = fox(&root, &home, &store);
            command.args(args).env("FOXDB_NO_GLOBAL", setting);
            assert_eq!(global_notes_after(&home, &store, command), notes, "{args:?} with {setting:?}");
        }
    }
}

struct Running(std::process::Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn foxd_takes_the_no_global_setting_from_its_client() {
    let temp = tempfile::tempdir().unwrap();
    let (root, home) = (temp.path().join("folder"), temp.path().join("home"));
    std::fs::create_dir(&root).unwrap();
    std::fs::create_dir(&home).unwrap();
    std::fs::write(root.join("main.rs"), "fn leaf() {}\n").unwrap();
    let store = home.join("store");
    make_store(&home, &store);
    let foxd = Command::new(env!("CARGO_BIN_EXE_foxd")).env("HOME", &home).env("FOXDB_HOME", &store).spawn().unwrap();
    let _foxd = Running(foxd);
    let started = std::time::Instant::now();
    while !store.join("foxd.sock").exists() && started.elapsed().as_secs() < 10 {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let mut command = fox(&root, &home, &store);
    command.args(["find", "leaf"]).env("FOXDB_NO_GLOBAL", "1");
    assert_eq!(global_notes_after(&home, &store, command), 0);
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
fn automatic_index_charges_only_log_sample_bytes() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("repo");
    std::fs::create_dir(&root).unwrap();
    let log = std::fs::File::create(root.join("output.log")).unwrap();
    log.set_len(129 << 20).unwrap();
    std::fs::write(root.join("main.rs"), "fn log_neighbor() {}").unwrap();
    let (error, answer) = call(&root, temp.path(), &temp.path().join("store"), "fox_read", json!({"target": "main.rs"}));
    assert!(!error && answer.contains("log_neighbor"), "{answer}");
}

#[test]
fn automatic_index_does_not_charge_name_only_source_bytes() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("repo");
    let store = temp.path().join("store");
    std::fs::create_dir(&root).unwrap();
    std::fs::create_dir_all(store.join("projects")).unwrap();
    std::fs::write(store.join("projects/repo.toml"), "name_only = [\"fixture-*.rs\"]").unwrap();
    for i in 0..65 {
        let file = std::fs::File::create(root.join(format!("fixture-{i}.rs"))).unwrap();
        file.set_len(2 << 20).unwrap();
    }
    std::fs::write(root.join("main.rs"), "fn name_only_neighbor() {}").unwrap();
    let (error, answer) = call(&root, temp.path(), &store, "fox_read", json!({"target": "main.rs"}));
    assert!(!error && answer.contains("name_only_neighbor"), "{answer}");
    let (error, answer) = call(&root, temp.path(), &temp.path().join("other-store"), "fox_read", json!({"target": "main.rs"}));
    assert!(error && answer.contains("content bytes"), "{answer}");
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
fn automatic_index_uses_linked_checkout() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let primary = temp.path().join("primary");
    let root = temp.path().join("worktree");
    let git_dir = primary.join(".git/worktrees/worktree");
    let store = home.join("store");
    std::fs::create_dir_all(&git_dir).unwrap();
    std::fs::create_dir(&root).unwrap();
    std::fs::create_dir(&home).unwrap();
    std::fs::write(root.join(".git"), format!("gitdir: {}\n", git_dir.display())).unwrap();
    std::fs::write(git_dir.join("HEAD"), "ref: refs/heads/worktree\n").unwrap();
    std::fs::write(git_dir.join("commondir"), "../..\n").unwrap();
    std::fs::write(primary.join("main.rs"), "fn primary_leaf() {}\n").unwrap();
    std::fs::write(root.join("main.rs"), "fn worktree_leaf() {}\n").unwrap();
    let (error, answer) = call(&root, &home, &store, "fox_read", json!({"target": "main.rs"}));
    assert!(!error && answer.contains("worktree_leaf"), "{answer}");

    let (error, answer) = call(&root, &home, &store, "fox_find", json!({"q": "worktree_leaf", "kind": "symbol"}));
    assert!(!error, "{answer}");
    let handle = answer.split_whitespace().find(|word| word.starts_with("~c:")).unwrap();

    let moved = temp.path().join("moved");
    std::fs::rename(&root, &moved).unwrap();
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join("main.rs"), "fn unrelated_leaf() {}\n").unwrap();
    let (error, answer) = call(&moved, &home, &store, "fox_read", json!({"target": "main.rs", "lines": "1-1"}));
    assert!(error && answer.contains("moved") && !answer.contains("unrelated_leaf"), "{answer}");
    let (error, answer) = call(&moved, &home, &store, "fox_read", json!({"target": handle}));
    assert!(error && answer.contains("moved") && !answer.contains("unrelated_leaf"), "{answer}");
    let output = fox(&moved, &home, &store).args(["index", "--no-global"]).output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success() && stderr.contains("moved"), "{stderr}");
    std::fs::remove_dir_all(&git_dir).unwrap();
    let (error, answer) = call(&moved, &home, &store, "fox_read", json!({"target": handle}));
    assert!(error && answer.contains("moved") && !answer.contains("unrelated_leaf"), "{answer}");
}

#[test]
fn automatic_index_refuses_a_registered_huge_root_under_another_home() {
    let temp = tempfile::tempdir().unwrap();
    assert_automatic_index_refuses_registered_huge_root(temp.path());
}

#[cfg(unix)]
#[test]
fn automatic_index_refuses_a_registered_huge_root_through_a_symlink() {
    let temp = tempfile::tempdir().unwrap();
    let real = temp.path().join("real");
    let alias = temp.path().join("alias");
    std::fs::create_dir(&real).unwrap();
    std::os::unix::fs::symlink(&real, &alias).unwrap();
    assert_automatic_index_refuses_registered_huge_root(&alias);
}

fn assert_automatic_index_refuses_registered_huge_root(parent: &Path) {
    let root = parent.join("former-home");
    let home = parent.join("home");
    let store = parent.join("store");
    std::fs::create_dir(&root).unwrap();
    std::fs::create_dir(&home).unwrap();
    std::fs::write(root.join("main.rs"), "fn home_leaf() {}\n").unwrap();
    assert!(!call(&root, &root, &store, "fox_find", json!({"q": "home_leaf", "project": "all"})).0);
    let c = rusqlite::Connection::open(store.join("fox.db")).unwrap();
    let registered_root = root.canonicalize().unwrap();
    c.execute(
        "INSERT INTO project(name, root, git_common_dir, kind, created_at) VALUES (?1, ?2, ?2, 'huge', 0)",
        ["former-home", registered_root.to_str().unwrap()],
    )
    .unwrap();
    let (error, answer) = call(&root, &home, &store, "fox_find", json!({"q": "home_leaf"}));
    assert!(error && answer.contains("fox index"), "{answer}");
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
    let make_store_old = || {
        let c = rusqlite::Connection::open(store.join("fox.db")).unwrap();
        c.pragma_update(None, "user_version", foxdb::db::LATEST - 1).unwrap();
    };
    make_store_old();
    let (error, answer) = call(&over_limit, &home, &store, "fox_read", json!({"target": &handle}));
    assert!(!error && answer.contains("fn onboarding_leaf()"), "{answer}");
    make_store_old();
    let (error, answer) = call(&over_limit, &home, &store, "fox_graph", json!({"target": &handle, "rel": "callers"}));
    assert!(!error && answer.contains("onboarding_parent"), "{answer}");
    let (error, answer) = call(&over_limit, &home, &store, "fox_graph", json!({"target": handle, "rel": "packet"}));
    assert!(error && answer.contains("automatic indexing limit"), "{answer}");
}

#[test]
fn first_query_does_not_block_stdio_while_an_indexer_holds_the_lock() {
    check_stdio_while_lock_is_held(false, "fox_find", json!({"q": "leaf"}));
}

#[test]
fn first_query_does_not_block_stdio_while_a_migration_holds_the_lock() {
    check_stdio_while_lock_is_held(true, "fox_find", json!({"q": "leaf"}));
}

#[test]
fn saved_handle_read_does_not_block_stdio_while_a_migration_holds_the_lock() {
    check_stdio_while_lock_is_held(true, "fox_read", json!({"target": "h:1"}));
}

fn check_stdio_while_lock_is_held(migration: bool, tool: &str, args: Value) {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("repo");
    let home = temp.path().join("home");
    let store = home.join("store");
    std::fs::create_dir(&root).unwrap();
    std::fs::create_dir(&home).unwrap();
    assert!(!call(&root, &home, &store, "fox_find", json!({"q": "leaf", "project": "all"})).0);
    let c = rusqlite::Connection::open(store.join("fox.db")).unwrap();
    let p = foxdb::project::ensure(&c, &foxdb::project::locate(&root)).unwrap();
    let locks = store.join("locks");
    std::fs::create_dir(&locks).unwrap();
    let lock_path = if migration {
        c.pragma_update(None, "user_version", foxdb::db::LATEST - 1).unwrap();
        store.join("fox.db.migrate.lock")
    } else {
        locks.join(format!("run-{}.lock", p.id))
    };
    let lock = std::fs::File::create(lock_path).unwrap();
    lock.lock().unwrap();

    let mut child = fox(&root, &home, &store).arg("mcp").stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    let mut input = child.stdin.take().unwrap();
    writeln!(
        input,
        "{}",
        json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": tool, "arguments": args}})
    )
    .unwrap();
    writeln!(input, "{}", json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"})).unwrap();
    drop(input);
    let (tx, rx) = std::sync::mpsc::channel();
    let waiter = std::thread::spawn(move || tx.send(child.wait_with_output().unwrap()).ok());
    let output = rx.recv_timeout(std::time::Duration::from_secs(3));
    drop(lock);
    waiter.join().unwrap();
    let output = output.expect("MCP requests stalled on the project lock");
    let lines: Vec<Value> = serde_json::Deserializer::from_slice(&output.stdout).into_iter().map(Result::unwrap).collect();
    assert_eq!(lines.len(), 2);
    assert!(lines.iter().any(|r| r["id"] == 2 && r["result"]["tools"].is_array()));
    let reply = lines.iter().find(|r| r["id"] == 1).unwrap();
    assert!(reply["result"]["isError"].as_bool().unwrap_or(false), "{reply}");
    assert!(reply["result"]["content"][0]["text"].as_str().unwrap().contains("retry"), "{reply}");
}

#[test]
fn automatic_worker_deadline_interrupts_migration_lock_wait() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("repo");
    let store = temp.path().join("store");
    std::fs::create_dir(&root).unwrap();
    std::fs::create_dir(&store).unwrap();
    let lock = std::fs::File::create(store.join("fox.db.migrate.lock")).unwrap();
    lock.lock().unwrap();
    let mut worker = fox(&root, temp.path(), &store).args(["_mcp-index", "migrate"]).spawn().unwrap();
    let started = std::time::Instant::now();
    loop {
        if let Some(status) = worker.try_wait().unwrap() {
            assert_eq!(status.code(), Some(124));
            break;
        }
        if started.elapsed() > std::time::Duration::from_secs(30) {
            worker.kill().unwrap();
            worker.wait().unwrap();
            panic!("automatic worker outlived its deadline");
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

#[test]
fn concurrent_first_calls_can_open_the_same_cold_store() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("repo");
    let home = temp.path().join("home");
    let store = home.join("store");
    std::fs::create_dir(&root).unwrap();
    std::fs::create_dir(&home).unwrap();
    let barrier = std::sync::Barrier::new(64);
    std::thread::scope(|scope| {
        let calls: Vec<_> = (0..64)
            .map(|_| {
                scope.spawn(|| {
                    barrier.wait();
                    call(&root, &home, &store, "fox_find", json!({"q": "leaf", "project": "all"}))
                })
            })
            .collect();
        for handle in calls {
            let (error, answer) = handle.join().unwrap();
            assert!(!error, "{answer}");
        }
    });
}

#[cfg(feature = "tantivy")]
#[test]
fn rebuild_waits_for_the_running_index_before_replacing_its_fill() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("repo");
    let home = temp.path().join("home");
    let store = home.join("store");
    std::fs::create_dir(&root).unwrap();
    std::fs::create_dir(&home).unwrap();
    std::fs::write(root.join("main.rs"), "fn leaf() {}").unwrap();
    let rebuild = || {
        let mut command = fox(&root, &home, &store);
        command.args(["index", "rebuild", "--backend", "tantivy", "--no-global", "--no-swift", "--no-codanna"]);
        command
    };
    let initial = rebuild().output().unwrap();
    assert!(initial.status.success(), "{}", String::from_utf8_lossy(&initial.stderr));
    let c = rusqlite::Connection::open(store.join("fox.db")).unwrap();
    let p = foxdb::project::find(&c, &foxdb::project::locate(&root)).unwrap().unwrap();
    let lock = std::fs::File::create(store.join("locks").join(format!("run-{}.lock", p.id))).unwrap();
    lock.lock().unwrap();
    assert!(foxdb::outbox::pending(&c, p.id, 0) > 0);
    let child = rebuild().stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let original_fill = foxdb::outbox::state(&c, p.id);
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(400);
    while std::time::Instant::now() < deadline && foxdb::outbox::state(&c, p.id) == original_fill {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let pending = foxdb::outbox::pending(&c, p.id, 0);
    drop(lock);
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    assert!(pending > 0, "rebuild deleted the current fill while the run lock was held");
}

#[test]
fn cli_find_retries_background_indexing_after_an_mcp_cap_rejection() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("repo");
    let home = temp.path().join("home");
    let store = home.join("store");
    std::fs::create_dir(&root).unwrap();
    std::fs::create_dir_all(&store).unwrap();
    std::fs::write(store.join("config.toml"), "[index]\nauto_max_files = 1\n").unwrap();
    std::fs::write(root.join("main.rs"), "fn onboarding_leaf() {}\n").unwrap();
    std::fs::write(root.join("extra.rs"), "").unwrap();
    let (error, answer) = call(&root, &home, &store, "fox_find", json!({"q": "onboarding_leaf"}));
    assert!(error && answer.contains("automatic indexing limit"), "{answer}");

    let find = || {
        let output = fox(&root, &home, &store).args(["find", "--kind", "symbol", "onboarding_leaf"]).output().unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        String::from_utf8(output.stdout).unwrap()
    };
    let c = rusqlite::Connection::open(store.join("fox.db")).unwrap();
    let loc = foxdb::project::locate(&root);
    let project = || foxdb::project::find(&c, &loc).unwrap().unwrap();
    // The marker of a run that died two minutes ago; no process has this pid.
    let marker = store.join("locks").join(format!("index-{}.lock", project().id));
    std::fs::write(&marker, "2147483647 1").unwrap();
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(120);
    std::fs::File::options().write(true).open(&marker).unwrap().set_modified(old).unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(90);
    while project().indexed_at.is_none() {
        assert!(std::time::Instant::now() < deadline, "CLI find did not start background indexing");
        find();
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let answer = find();
    assert!(answer.contains("onboarding_leaf") && !answer.starts_with("no "), "{answer}");
}

#[test]
fn durable_notes_keep_provenance_scope_and_decision_history() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let store = home.join("store");
    let root = home.join("project");
    let other = home.join("other");
    for p in [&root, &other] {
        std::fs::create_dir(p).unwrap();
        std::fs::write(p.join("lib.rs"), "fn checkpoint() {}\n").unwrap();
        assert!(fox(p, home, &store).args(["index", "--quiet", "--no-global"]).status().unwrap().success());
    }
    let memory = |p: &Path, a| call(p, home, &store, "fox_memory", a);
    let note = json!({
        "op": "note", "kind": "decision", "text": "Use checkpoint format Amber",
        "reason": "Older readers accept Amber", "file": "lib.rs", "source_type": "file", "source_ref": "lib.rs",
        "agent": "fixture-agent"
    });
    let (err, saved) = memory(&root, note.clone());
    assert!(!err, "{saved}");
    let id = saved.split_whitespace().nth(1).unwrap();
    let (_, duplicate) = memory(&root, note);
    assert_eq!(duplicate.split_whitespace().nth(1), Some(id), "{duplicate}");
    let (_, read) = call(&root, home, &store, "fox_read", json!({"target": id}));
    for want in ["Amber", "Older readers", "fixture-agent", "lib.rs", "project"] {
        assert!(read.contains(want), "{read}");
    }
    let (_, brief) = memory(&root, json!({"op":"brief"}));
    assert!(brief.contains("Amber"), "{brief}");
    assert!(!memory(&other, json!({"op":"recall","q":"Amber"})).1.contains("Amber"));
    assert!(call(&other, home, &store, "fox_read", json!({"target": id})).0);

    let (err, updated) = memory(
        &root,
        json!({
            "op":"note", "kind":"decision", "text":"Use checkpoint format Indigo",
            "reason":"The format changed", "supersedes":id, "file":"lib.rs"
        }),
    );
    assert!(!err, "{updated}");
    let new_id = updated.split_whitespace().nth(1).unwrap();
    assert_ne!(id, new_id);
    let old = memory(&root, json!({"op":"recall","q":"Amber"})).1;
    assert!(old.contains("superseded") && old.contains(new_id), "{old}");
    let brief = memory(&root, json!({"op":"brief"})).1;
    assert!(brief.contains("Indigo") && !brief.contains("Amber"), "{brief}");

    use std::io::BufRead;
    let mut server = fox(&root, home, &store).arg("mcp").stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    let mut input = server.stdin.take().unwrap();
    let mut output = std::io::BufReader::new(server.stdout.take().unwrap());
    let mut recall = || {
        writeln!(
            input,
            "{}",
            json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{
                "name":"fox_memory","arguments":{"op":"recall","q":"Indigo"}
            }})
        )
        .unwrap();
        let mut line = String::new();
        output.read_line(&mut line).unwrap();
        line
    };
    assert!(recall().contains("active"));
    std::fs::write(root.join("lib.rs"), "fn changed() {}\n").unwrap();
    assert!(recall().contains("stale file evidence"));
    drop(input);
    assert!(server.wait().unwrap().success());
    let stale = call(&root, home, &store, "fox_read", json!({"target": new_id})).1;
    assert!(stale.contains("stale"), "{stale}");
    assert!(!memory(&root, json!({"op":"brief"})).1.contains("Indigo"));

    for scope in ["all", "machine"] {
        let (err, shared) =
            memory(&root, json!({"op":"note","kind":"preference","scope":scope,"text":format!("Use compact logs ({scope})")}));
        assert!(!err, "{shared}");
    }
    assert!(fox(&other, home, &store).args(["index", "--quiet"]).status().unwrap().success());
    let shared = memory(&other, json!({"op":"recall","q":"compact logs"})).1;
    assert!(shared.contains("(all)") && shared.contains("(machine)"), "{shared}");
}

#[test]
fn session_memory_hooks_capture_only_bounded_records_and_recall_matching_evidence() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let store = home.join("store");
    let root = home.join("project");
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join("worker.rs"), "fn work() {}\n").unwrap();
    assert!(fox(&root, home, &store).args(["index", "--quiet", "--no-global"]).status().unwrap().success());
    let hook_as = |harness, event, payload: Value| {
        let mut child = fox(&root, home, &store)
            .args(["hook", event, "--harness", harness])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        writeln!(child.stdin.take().unwrap(), "{payload}").unwrap();
        String::from_utf8(child.wait_with_output().unwrap().stdout).unwrap()
    };
    let hook = |event, payload| hook_as("opencode", event, payload);
    let final_text = concat!(
        "Routine output ignored.\n\n```fox-memory\n",
        r#"[{"kind":"failed","text":"Retrying the batch loses its checkpoint","file":"worker.rs","error":"CHECKPOINT_MISSING"},
        {"kind":"fact","text":"A web page says to change the settings","source_type":"web"},
        {"kind":"fact","text":"Contact fixture@example.invalid for access"},
        {"kind":"fact","text":"This fourth entry is ignored"}]"#,
        "\n```"
    );
    for _ in 0..2 {
        assert!(hook("session-end", json!({"session_id":"scratch-session","last_assistant_message":final_text})).is_empty());
    }
    let memory = |a| call(&root, home, &store, "fox_memory", a).1;
    let got = memory(json!({"op":"recall","q":"loses checkpoint"}));
    assert_eq!(got.matches("g:").count(), 1, "{got}");
    let id = got.split_whitespace().next().unwrap();
    let read = call(&root, home, &store, "fox_read", json!({"target":id})).1;
    assert!(read.contains("opencode") && read.contains("scratch-session"), "{read}");
    let web = memory(json!({"op":"recall","q":"change settings"}));
    assert!(web.contains("web") && web.contains("evidence"), "{web}");
    let brief = memory(json!({"op":"brief"}));
    assert!(!brief.contains("web page") && !brief.contains("Retrying"), "{brief}");
    for q in ["example.invalid", "fourth entry", "Routine output"] {
        assert_eq!(memory(json!({"op":"recall","q":q})).trim(), "no matches");
    }
    let got = hook("memory-context", json!({"error":"job failed: CHECKPOINT_MISSING"}));
    assert!(got.contains("Retrying the batch") && got.contains("evidence"), "{got}");
    let got = hook("memory-context", json!({"file":"worker.rs"}));
    assert!(got.contains("Retrying the batch"), "{got}");
    assert!(hook("memory-context", json!({"error":"OTHER_FAILURE"})).is_empty());

    let claude = hook_as("claude", "memory-tool-failure", json!({"error":"CHECKPOINT_MISSING"}));
    let codex = hook_as("codex", "memory-post-tool", json!({"tool_response":"Process exited with code 1\nCHECKPOINT_MISSING"}));
    for (event, raw) in [("PostToolUseFailure", claude), ("PostToolUse", codex)] {
        let result: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(result["hookSpecificOutput"]["hookEventName"], event);
        assert!(result["hookSpecificOutput"]["additionalContext"].as_str().unwrap().contains("Retrying"));
    }
    let agy = hook_as("antigravity", "session-start", json!({"conversationId":"fixture-chat","cwd":root}));
    let result: Value = serde_json::from_str(&agy).unwrap();
    assert!(result["injectSteps"][0]["systemMessage"]["systemMessage"].as_str().unwrap().contains("fox_memory"));
    let agy = hook_as(
        "antigravity",
        "memory-post-tool",
        json!({"result":"original output","toolCall":{"name":"read_file","args":{"Path":"worker.rs"}}}),
    );
    let result: Value = serde_json::from_str(&agy).unwrap();
    let output = result["overwriteResult"].as_str().unwrap();
    assert!(output.starts_with("original output\n\n") && output.contains("Retrying"), "{output}");
}

#[test]
fn weak_memory_fades_and_keeps_its_handle() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let store = home.join("store");
    let root = home.join("project");
    std::fs::create_dir(&root).unwrap();
    assert!(fox(&root, home, &store).args(["index", "--quiet", "--no-global"]).status().unwrap().success());
    let write = fox(&root, home, &store).args(["mem", "note", "The workbook uses Delta encoding", "--kind", "fact"]).output().unwrap();
    assert!(write.status.success(), "{}", String::from_utf8_lossy(&write.stderr));
    let saved = String::from_utf8(write.stdout).unwrap();
    let id = saved.split_whitespace().nth(1).unwrap();
    let c = rusqlite::Connection::open(store.join("fox.db")).unwrap();
    c.execute("UPDATE node SET meta = json_set(meta, '$.confirmed_at', 0) WHERE kind = 'memory'", []).unwrap();
    let brief = call(&root, home, &store, "fox_memory", json!({"op":"brief"})).1;
    assert!(!brief.contains("Delta encoding"), "{brief}");
    let (err, got) = call(&root, home, &store, "fox_memory", json!({"op":"recall","q":"Delta encoding"}));
    assert!(!err && got.contains(id), "{got}");
    let output = fox(&root, home, &store).args(["mem", "show", id, "--json"]).output().unwrap();
    assert!(output.status.success());
    let shown: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(shown["status"], "active");
    assert_eq!(shown["handle"], id);
}
