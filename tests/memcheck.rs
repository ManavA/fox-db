//! `fox mem check`: memory lines that cite code which no longer exists. Precision over recall:
//! only code-shaped tokens are checked, and only those that resolve to nothing are flagged.

use foxdb::{db, hook, inventory, mcp, memcheck, project, query, tsindex};
use std::fs;
use std::path::Path;
use std::sync::Mutex;

static SERIAL: Mutex<()> = Mutex::new(());

fn write(root: &Path, rel: &str, body: &str) {
    let p = root.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, body).unwrap();
}

fn run_stale(home: &Path, repo: &Path) -> String {
    run_stale_session(home, repo, false)
}

fn run_stale_session(home: &Path, repo: &Path, empty: bool) -> String {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_fox"))
        .args(["mem", "stale"])
        .current_dir(repo)
        .env("FOXDB_MEMORY_EMPTY", if empty { "1" } else { "0" })
        .env("HOME", home)
        .env("FOXDB_HOME", home)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap()
}

const CLAUDE_MD: &str = "# Notes

- Call `live_function` from `src/lib.rs:1`.
- `removed_function` in `src/lib.rs` handles retries.
- The parser moved; see src/gone.rs for details.
- Run `demo build --verbose` or `--dry-run`.
- `Widget.render` draws; `Widget.paint` was the old name.
- Use `tokio::spawn` for tasks, and `cargo test --no-fail-fast`.
- The `main` loop and the `Seen` cache; names are `snake_case`.
- Paths like `path/to/file.rs` are examples; `~/elsewhere/x.rs` is another repo.
- Set `DEMO_LOG_LEVEL`, not `RUST_LOG`.
- codesign fails with `errSecInternalComponent`; deploy with `--set-env-vars`.
- There is no `src/old_parser.rs` any more; `Widget.render` replaced `paint_all`.
- Search lives in `src/search.Searcher`; ship `com.example.app`; see `setup.py`.
- Codesign of `src/lib.rs` fails with `errSecInternalComponent` on the build host.
- TODO: wire `planned_helper` in `src/lib.rs`.
- Pick a name such as `example_fn` in `src/lib.rs`.
- Called `mistaken_fn` in `src/lib.rs` by mistake.
- `filtered_rows` (src/lib.rs) builds the list; `src/lib.rs`: `prefixed_fn` too.

```sh
ghost_fn --phantom
```
";

struct Fx {
    _home: tempfile::TempDir,
    repo: tempfile::TempDir,
    c: rusqlite::Connection,
    p: project::Project,
    claude_note: std::path::PathBuf,
}

fn setup() -> Fx {
    let home = tempfile::tempdir().unwrap();
    let repo = tempfile::tempdir().unwrap();
    let claude = home.path().join("claude-projects");
    unsafe {
        std::env::set_var("FOXDB_HOME", home.path());
        std::env::set_var("FOXDB_CLAUDE_PROJECTS", &claude);
    }
    write(repo.path(), "Cargo.toml", "[package]\nname = \"demo\"\n\n[[bin]]\nname = \"demo\"\npath = \"src/main.rs\"\n");
    write(repo.path(), "src/lib.rs", "pub fn live_function() {}\npub struct Widget;\nimpl Widget {\n    pub fn render(&self) {}\n}\n");
    write(
        repo.path(),
        "src/main.rs",
        "fn main() {\n    let v = std::env::var(\"DEMO_LOG_LEVEL\");\n    if std::env::args().any(|a| a == \"--verbose\") {}\n}\n",
    );
    write(repo.path(), "CLAUDE.md", CLAUDE_MD);
    let mut c = db::open_rw().unwrap();
    let p = project::ensure(&c, &project::locate(repo.path())).unwrap();
    inventory::index_project(&mut c, &p).unwrap();
    tsindex::index_project(&mut c, &p).unwrap();
    let p = project::find(&c, &project::locate(repo.path())).unwrap().unwrap();
    let claude_note = claude.join(memcheck::claude_dir_name(&p.root)).join("memory/helpers.md");
    write(claude_note.parent().unwrap(), "helpers.md", "---\nname: helpers\n---\n`old_helper_fn` lives in `src/lib.rs`.\n");
    mcp::save_note(&c, p.id, "Decided: `stale_note_fn` in `src/lib.rs` replaces `live_function`.").unwrap();
    Fx { _home: home, repo, c, p, claude_note }
}

fn flagged(out: &str) -> Vec<String> {
    out.lines().filter(|l| l.contains(" | ")).map(String::from).collect()
}

#[test]
fn flags_only_code_shaped_tokens_that_resolve_to_nothing() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let fx = setup();
    let before = (fs::read(fx.repo.path().join("CLAUDE.md")).unwrap(), fs::read(&fx.claude_note).unwrap());
    let out = memcheck::render(&memcheck::check(&fx.c, &fx.p).unwrap());
    let rows = flagged(&out);
    let row = |needle: &str| rows.iter().find(|r| r.contains(needle)).cloned().unwrap_or_else(|| panic!("no row for {needle}:\n{out}"));
    assert!(row("`removed_function`").starts_with("CLAUDE.md:4 | - `removed_function` in `src/lib.rs` handles retries. | "), "{out}");
    assert!(row("src/gone.rs").starts_with("CLAUDE.md:5 | "), "{out}");
    assert!(row("`--dry-run`").starts_with("CLAUDE.md:6 | "), "{out}");
    assert!(row("`Widget.paint`").starts_with("CLAUDE.md:7 | "), "{out}");
    assert!(row("`old_helper_fn`").starts_with("memory/helpers.md:4 | "), "{out}");
    let dir = memcheck::display_path(fx.claude_note.parent().unwrap());
    assert!(out.lines().nth(1) == Some(&format!("memory/ = {dir}")[..]), "the memory dir is named once:\n{out}");
    assert!(row("`stale_note_fn`").contains(":1 | Decided:"), "{out}");
    // What exists, what is foreign and what is prose stays quiet.
    for quiet in [
        "live_function`",
        "--verbose",
        "Widget.render",
        "tokio",
        "--no-fail-fast",
        "`main`",
        "Seen",
        "snake_case",
        "path/to/file.rs",
        "elsewhere",
        "DEMO_LOG_LEVEL",
        "RUST_LOG",
        "ghost_fn",
        "phantom",
        "errSecInternalComponent",
        "set-env-vars",
        "old_parser",
        "paint_all",
        "Searcher",
        "com.example",
        "setup.py",
        "planned_helper",
        "example_fn",
        "mistaken_fn",
    ] {
        assert!(rows.iter().all(|r| !r.split(" | ").nth(2).unwrap_or("").contains(quiet)), "{quiet} flagged:\n{out}");
    }
    // Attribution after a name in parentheses, and before it with a colon.
    assert!(row("`filtered_rows`").contains("`filtered_rows` (not in the code), `prefixed_fn` (not in the code)"), "{out}");
    assert_eq!(rows.len(), 7, "{out}");
    // Memory files are read, never written.
    assert_eq!(before, (fs::read(fx.repo.path().join("CLAUDE.md")).unwrap(), fs::read(&fx.claude_note).unwrap()));
}

#[test]
fn the_brief_names_the_count_only_when_something_is_stale() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let fx = setup();
    let line = |c: &rusqlite::Connection, p: &project::Project| {
        query::brief(c, p, Some("main"), 400).unwrap().lines().find(|l| l.contains("fox mem check")).map(String::from)
    };
    assert_eq!(line(&fx.c, &fx.p), None, "nothing recorded yet");
    memcheck::record(&fx.c, &fx.p).unwrap();
    let l = line(&fx.c, &fx.p).expect("stale count in the brief");
    assert_eq!(l, "stale memory: 7 lines cite code that is gone (fox mem check)");
    let a = query::brief(&fx.c, &fx.p, Some("main"), 400).unwrap();
    memcheck::record(&fx.c, &fx.p).unwrap();
    assert_eq!(a, query::brief(&fx.c, &fx.p, Some("main"), 400).unwrap(), "a second check changes no byte");
    // Subagents never get it.
    let input = serde_json::json!({"hook_event_name": "SubagentStart", "cwd": fx.repo.path(), "session_id": "s1",
        "agent_id": "a1", "agent_type": "helper"})
    .to_string();
    assert!(!hook::run("subagent-start", &input, hook::Harness::Claude).contains("fox mem check"));
    // Fixed memory: silent again.
    write(fx.repo.path(), "CLAUDE.md", "# Notes\n\n- Call `live_function`.\n");
    fs::remove_file(&fx.claude_note).unwrap();
    fx.c.execute("DELETE FROM node WHERE project_id = ?1 AND kind = 'memory'", [fx.p.id]).unwrap();
    memcheck::record(&fx.c, &fx.p).unwrap();
    assert_eq!(line(&fx.c, &fx.p), None);
    assert!(memcheck::render(&memcheck::check(&fx.c, &fx.p).unwrap()).starts_with("no stale code references"));
}

#[test]
fn mcp_and_cli_run_the_same_check() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let fx = setup();
    std::env::set_current_dir(fx.repo.path()).unwrap();
    let r = mcp::handle(&serde_json::json!({"jsonrpc":"2.0","id":3,"method":"tools/call",
        "params":{"name":"fox_memory","arguments":{"op":"check","budget":4000}}}))
    .unwrap();
    let text = r["result"]["content"][0]["text"].as_str().unwrap().to_string();
    let a = foxdb::cli::parse(vec!["mem".into(), "check".into()]).unwrap();
    assert_eq!(text, foxdb::cli::mem_check(&a, fx.repo.path()).unwrap());
    assert_eq!(flagged(&text).len(), 7, "{text}");
}

/// A capped answer (MCP `budget`) never drops rows silently: a last line counts them and says how
/// to see them, and the scan-stopped note leads.
#[test]
fn a_capped_answer_counts_what_it_left_out() {
    let row = |i: usize| memcheck::Stale {
        source: "CLAUDE.md".into(),
        line: i,
        text: format!("- `gone_function_{i}` in `src/lib.rs` handles a long description of retries and backoff"),
        missing: vec![format!("`gone_function_{i}` (not in the code)")],
    };
    let r = memcheck::Report { sources: 2, stale: (1..=40).map(row).collect(), partial: true, memory_dir: None };
    let out = memcheck::render_capped(&r, 1200);
    assert!(out.starts_with("code scan stopped at"), "{out}");
    assert!(out.chars().count() <= 1200, "{}", out.chars().count());
    let shown = out.lines().filter(|l| l.contains(" | ")).count();
    let last = out.lines().last().unwrap();
    assert!(shown > 0 && last == format!("+{} more of 40 · raise budget (max 4000) or run `fox mem check` for all", 40 - shown), "{out}");
    assert_eq!(memcheck::render(&r).lines().filter(|l| l.contains(" | ")).count(), 40, "the CLI lists all");
}

/// The code scan matches whole words only, every needle in one pass: `gone_fn` is not found
/// inside `gone_fn_v2`, and a flag counts when the code names it as `--x`, `"x"` or a `x_y` field.
#[test]
fn the_code_scan_matches_whole_words() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let fx = setup();
    write(fx.repo.path(), "src/extra.rs", "pub fn gone_fn_v2() {}\n#[arg(long)]\npub dry_run: bool,\n");
    write(fx.repo.path(), "CLAUDE.md", "# Notes\n\n- `gone_fn` in `src/extra.rs` was split.\n- Run `demo sync --dry-run`.\n");
    let mut c = db::open_rw().unwrap();
    inventory::index_project(&mut c, &fx.p).unwrap();
    tsindex::index_project(&mut c, &fx.p).unwrap();
    let out = memcheck::render(&memcheck::check(&c, &fx.p).unwrap());
    let rows = flagged(&out);
    assert!(rows.iter().any(|r| r.contains("`gone_fn` (not in the code)")), "{out}");
    assert!(rows.iter().all(|r| !r.contains("dry-run")), "a dry_run field names --dry-run:\n{out}");
}

#[test]
fn stale_uses_indexed_memory_and_code() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut fx = setup();
    write(fx.repo.path(), "src/scopes.rs", "pub struct Other; impl Other { pub fn paint(&self) {} } pub struct Twin;");
    write(fx.repo.path(), "src/other.rs", "pub struct Twin;");
    write(fx.repo.path(), "top.rs", "pub fn alive() {}");
    write(fx.repo.path(), "src/flags.rs", "pub fn dry_run() {}");
    write(
        fx.repo.path(),
        "src/scopes.py",
        "class Outer:\n    class Inner:\n        def retained(self): pass\n\nclass Other:\n    class Inner:\n        def changed(self): pass\n",
    );
    inventory::index_project(&mut fx.c, &fx.p).unwrap();
    tsindex::index_project(&mut fx.c, &fx.p).unwrap();
    write(fx.repo.path(), "src/lib.rs", "pub fn disk_only() {}\n");
    write(fx.repo.path(), "src/new_on_disk.rs", "");
    let absolute_makefile = fx.p.root.join("Makefile");
    write(
        fx.claude_note.parent().unwrap(),
        "helpers.md",
        &format!(
            "See `src/new_on_disk.rs`.\n\
         Use `live_function` in `src/lib.rs`.\n\
         Use `disk_only` in `./src/lib.rs`.\n\
         Use `unknown_guess`.\n\
         Use `Widget.render`.\n\
         Use `Widget.paint`.\n\
         Run `demo --verbose`.\n\
         Run `demo --dry-run`.\n\
         Call `Twin.render`.\n\
         Run `read` in `./src/lib.rs`.\n\
         See `config.toml`.\n\
         See `./gone_dir/main.rs`.\n\
         See `./bin/old-tool`.\n\
         See `{}`.\n\
         See `Makefile`.\n\
         Use `gone` in `./top.rs`.\n\
         Call `Outer.Inner.retained`.\n\
         Call `Outer::Inner::changed`.\n",
            absolute_makefile.display()
        ),
    );
    write(fx._home.path(), "claude-projects/project-not-indexed/memory/orphan.md", "See `src/orphan.rs`.\n");
    inventory::index_global(&mut fx.c).unwrap();
    let handle: i64 =
        fx.c.query_row("SELECT id FROM node WHERE kind = 'memory' AND source = 'import' AND name = 'helpers'", [], |row| row.get(0))
            .unwrap();
    fx.c.execute("UPDATE node SET meta = json_remove(meta, '$.text') WHERE id = ?1", [handle]).unwrap();
    inventory::index_global(&mut fx.c).unwrap();
    let live_memory = "See `src/unindexed_memory.rs`.\n";
    write(fx.claude_note.parent().unwrap(), "helpers.md", live_memory);
    let generation = db::generation(&fx.c);
    drop(fx.c);
    let out = run_stale(fx._home.path(), fx.repo.path());
    assert!(out.contains("1 of 1 indexed auto-memory notes"), "{out}");
    assert!(out.contains(&query::handle("memory", handle)), "{out}");
    assert_eq!(db::generation(&db::open_ro().unwrap()), generation);
    assert_eq!(fs::read_to_string(&fx.claude_note).unwrap(), live_memory);
    for (line, name, confidence) in [
        (1, "src/new_on_disk.rs", "guess"),
        (3, "disk_only", "certain"),
        (4, "unknown_guess", "guess"),
        (6, "Widget.paint", "guess"),
        (8, "--dry-run", "guess"),
        (9, "Twin.render", "guess"),
        (10, "read", "certain"),
        (11, "config.toml", "guess"),
        (12, "./gone_dir/main.rs", "certain"),
        (13, "./bin/old-tool", "certain"),
        (14, "/Makefile", "certain"),
        (15, "Makefile", "guess"),
        (16, "gone", "certain"),
        (18, "Outer::Inner::changed", "guess"),
    ] {
        let row = out.lines().find(|row| row.contains(&format!("helpers.md:{line} | "))).unwrap_or_else(|| panic!("{out}"));
        let missing = row.rsplit_once(" | ").unwrap().1;
        assert!(missing.contains(name) && missing.contains(confidence), "{row}");
    }
    for quiet in [
        "unindexed_memory",
        "live_function",
        "Widget.render",
        "--verbose",
        "CLAUDE.md",
        "stale_note_fn",
        "orphan.rs",
        "Outer.Inner.retained",
    ] {
        assert!(!out.contains(quiet), "{out}");
    }
}

fn stale_report_for(mut fx: Fx, note: &str) -> String {
    fs::write(&fx.claude_note, note).unwrap();
    inventory::index_global(&mut fx.c).unwrap();
    drop(fx.c);
    run_stale(fx._home.path(), fx.repo.path())
}

#[test]
fn stale_resolves_suffixes_and_normalizes_explicit_paths() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut fx = setup();
    write(fx.repo.path(), "crates/widget/src/dispatch.rs", "pub fn dispatch() {}");
    inventory::index_project(&mut fx.c, &fx.p).unwrap();
    let out =
        stale_report_for(fx, "See `src/dispatch.rs`.\nCall `live_function` in `./src/./lib.rs`.\nKeep assets in ./src/.\nSee `./src`.\n");
    assert_eq!(out, "0 of 1 indexed auto-memory notes cite missing code\n");
}

#[test]
fn stale_checks_inline_code_that_starts_with_three_backticks() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let out = stale_report_for(setup(), "```./src/missing.rs```\nSee ./src/also_missing.rs.\n");
    for (line, path) in [(1, "./src/missing.rs"), (2, "./src/also_missing.rs")] {
        let row = out.lines().find(|row| row.contains(&format!("helpers.md:{line} | "))).unwrap_or_else(|| panic!("{out}"));
        assert!(row.rsplit_once(" | ").unwrap().1.contains(path), "{row}");
    }
}

#[test]
fn stale_hedges_qualified_names_and_skips_non_claims() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let fx = setup();
    let out = stale_report_for(
        fx,
        "Use `Widget.paint`.\n\
         Renamed `./src/old_name.rs` to `./src/lib.rs`.\n\
         See [the docs](/docs/index.md).\n\
         See [the docs](</docs/angle.md>).\n\
         See [the docs](./doc/readme.md).\n\
         [docs]: /docs/reference.md\n\
         ```sh\n\
         Run `./scripts/example_only.sh`.\n\
         ```\n",
    );
    let mut rows = out.lines().skip(1);
    assert!(rows.next().is_some_and(|row| row.ends_with("| `Widget.paint` (guess)")), "{out}");
    assert!(rows.next().is_none(), "{out}");
}

#[test]
fn stale_answers_beside_an_open_store_and_leaves_it_untouched() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let fx = setup();
    let home = fx._home.path();
    let (path, wal, shm) = (home.join("fox.db"), home.join("fox.db-wal"), home.join("fox.db-shm"));
    let unchanged = || {
        let before = (fs::read(&path).unwrap(), fs::read(&wal).ok());
        assert!(run_stale(home, fx.repo.path()).contains("indexed auto-memory notes"));
        assert!((fs::read(&path).unwrap(), fs::read(&wal).ok()) == before);
    };
    assert!(fs::metadata(&wal).unwrap().len() > 0);
    unchanged();
    let (busy, frames, checkpointed): (i64, i64, i64) =
        fx.c.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?))).unwrap();
    assert_eq!(busy, 0);
    assert!(frames > 0);
    assert_eq!(frames, checkpointed);
    assert!(fs::metadata(&wal).unwrap().len() > 0);
    unchanged();
    drop(fx.c);
    assert!(!shm.exists() && !wal.exists());
    unchanged();
    assert!(!shm.exists() && !wal.exists());
    // A log without its index: only a writer can apply it.
    fs::write(&wal, "left over").unwrap();
    assert!(run_stale(home, fx.repo.path()).contains("`fox daemon stop`"));
    assert!(!shm.exists());
}

#[cfg(target_os = "linux")]
#[test]
fn stale_reads_a_store_at_a_non_utf8_path() {
    use std::os::unix::ffi::OsStrExt;

    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut fx = setup();
    fs::write(&fx.claude_note, "See ./src/missing.rs.\n").unwrap();
    inventory::index_global(&mut fx.c).unwrap();
    drop(fx.c);
    let home = fx._home.path().join(std::ffi::OsStr::from_bytes(b"store-\xff%?#"));
    fs::create_dir(&home).unwrap();
    fs::copy(fx._home.path().join("fox.db"), home.join("fox.db")).unwrap();
    let out = run_stale(&home, fx.repo.path());
    assert!(out.lines().any(|row| row.ends_with("| `./src/missing.rs` (certain)")), "{out}");
}

// Run with `cargo test --test memcheck stale_repeated_notes -- --ignored`.
#[test]
#[ignore = "wall-clock regression probe"]
fn stale_repeated_notes() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let fx = setup();
    let metadata = serde_json::json!({
        "claude_project": memcheck::claude_dir_name(&fx.p.root),
        "text": "See `src/missing.rs`.\n",
    });
    fx.c.execute(
        "WITH RECURSIVE notes(i) AS (VALUES(1) UNION ALL SELECT i + 1 FROM notes WHERE i < 1500)
         INSERT INTO node(project_id, kind, key, name, path, source, meta, updated_at)
         SELECT ?1, 'memory', 'probe-' || i, 'probe', 'probe-' || i || '.md', 'import', ?2, 0 FROM notes",
        rusqlite::params![fx.p.id, metadata.to_string()],
    )
    .unwrap();
    drop(fx.c);
    let start = std::time::Instant::now();
    let report = run_stale(fx._home.path(), fx.repo.path());
    let elapsed = start.elapsed();
    assert!(report.starts_with("1500 of 1500 indexed auto-memory notes"));
    assert!(elapsed < std::time::Duration::from_secs(5), "repeated-note report took {elapsed:?}");
}

#[test]
fn stale_stays_in_the_current_project_and_honors_memory_switches() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut fx = setup();
    let other = tempfile::tempdir().unwrap();
    write(other.path(), "lib.rs", "pub fn demo() {}");
    let project = project::ensure(&fx.c, &project::locate(other.path())).unwrap();
    inventory::index_project(&mut fx.c, &project).unwrap();
    write(
        &fx._home.path().join("claude-projects").join(memcheck::claude_dir_name(&project.root)),
        "memory/other.md",
        "Other project only. See ./src/ibis.rs.",
    );
    inventory::index_global(&mut fx.c).unwrap();
    let home = fx._home.path();
    let local = run_stale(home, fx.repo.path());
    assert!(local.contains("old_helper_fn"), "{local}");
    assert!(!local.contains("ibis.rs"), "{local}");
    assert!(run_stale(home, other.path()).contains("ibis.rs"));
    assert!(run_stale_session(home, other.path(), true).is_empty());

    fx.c.execute("INSERT INTO meta(k, v) VALUES ('memory:show:0', 0) ON CONFLICT(k) DO UPDATE SET v = excluded.v", []).unwrap();
    assert!(run_stale(home, other.path()).is_empty());
}
