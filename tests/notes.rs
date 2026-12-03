//! Project notes: Markdown files under `notes/` with [[wikilinks]] and backticked code anchors.
//! Links resolve to notes or note sections at read time; anchors are fresh, stale or unknown,
//! from the index and git only; incremental indexing answers as a full rebuild does.

use foxdb::{db, inventory, mcp, notes, project, tsindex};
use serde_json::json;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::Mutex;

static SERIAL: Mutex<()> = Mutex::new(());

fn write(root: &Path, rel: &str, body: &str) {
    let p = root.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, body).unwrap();
}

fn git(root: &Path, args: &[&str]) {
    let ok = Command::new("git")
        .args(args)
        .current_dir(root)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@t")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@t")
        .output()
        .unwrap()
        .status
        .success();
    assert!(ok, "git {args:?}");
}

fn set_home(h: &Path) {
    // SAFETY: tests touching FOXDB_HOME hold SERIAL.
    unsafe {
        std::env::set_var("FOXDB_HOME", h);
        std::env::set_var("FOXDB_CLAUDE_PROJECTS", h.join("no-claude"));
    }
}

fn index(repo: &Path) -> (rusqlite::Connection, project::Project) {
    let mut c = db::open_rw().unwrap();
    let p = project::ensure(&c, &project::locate(repo)).unwrap();
    inventory::index_project(&mut c, &p).unwrap();
    tsindex::index_project(&mut c, &p).unwrap();
    let p = project::find(&c, &project::locate(repo)).unwrap().unwrap();
    (c, p)
}

const AUTH: &str = "pub struct Session {\n    pub user: u32,\n}\n\nimpl Session {\n    pub fn refresh(&mut self) {}\n}\n\npub fn login(user: u32) -> Session {\n    Session { user }\n}\n\npub fn legacy_token() -> u32 {\n    7\n}\n";
const UTIL: &str = "pub fn helper() -> u32 {\n    1\n}\npub fn node() {}\n";

const AUTH_NOTE: &str = "---\ntitle: Auth Flow\n---\n# Auth Flow\n\nLogin starts in `login()` and returns a `Session`. See [[Storage]] and [[storage#Tables|the tables]].\n\n## Tokens\n\n`legacy_token` mints tokens at `src/auth.rs:13`; `Session.refresh` renews; `src/util.rs:2` helps.\nOutside names: `HashMap`, `only_in_tests` and `s:1a`. Gone paths: `src/gone.rs`, `src/old.rs`, `src/util.rs:99` and `src/auth.rs:15`; plain `node` is prose.\nMissing: [[Nowhere]] and [[Storage#No Such Heading]] and [[a]].\n\n```text\n[[Fenced Link]] `fenced_name`\n```\nInline code `[[Inline Link]]` is not a link.\n";
const STORAGE_NOTE: &str =
    "# Storage\n\nBack to [[Auth Flow#Tokens]] and [[auth-flow]].\n\n## Tables\n\nRows live in `src/auth.rs:9`. Exact path: [[dup/a]].\n";

/// A committed repo with code and notes, then code edits after the notes were written: a line
/// inserted at the top of auth.rs (shifting every line), `legacy_token` removed.
fn setup() -> (tempfile::TempDir, tempfile::TempDir) {
    let home = tempfile::tempdir().unwrap();
    let repo = tempfile::tempdir().unwrap();
    set_home(home.path());
    let r = repo.path();
    write(r, "src/auth.rs", AUTH);
    write(r, "src/util.rs", UTIL);
    write(r, "src/old.rs", "pub fn old_helper() {}\n");
    write(r, "tests/storage.rs", "fn login() {}\nfn only_in_tests() {}\n");
    write(r, "notes/auth-flow.md", AUTH_NOTE);
    write(r, "notes/storage.md", STORAGE_NOTE);
    write(r, "notes/dup/a.md", "# Same\n\nOne.\n");
    write(r, "notes/dup2/a.md", "# Same\n\nTwo.\n");
    write(r, "docs/design.md", "# Design\n\n[[Storage]] from outside the notes folder.\n");
    git(r, &["init", "-q"]);
    git(r, &["add", "."]);
    git(r, &["commit", "-q", "-m", "notes"]);
    let edited = format!("// auth\n{}", AUTH.replace("pub fn legacy_token() -> u32 {\n    7\n}\n", ""));
    write(r, "src/auth.rs", &edited);
    git(r, &["rm", "-q", "src/old.rs"]);
    git(r, &["commit", "-q", "-am", "code moves on"]);
    (home, repo)
}

#[test]
fn wikilink_forms_skip_code() {
    let links = notes::links(AUTH_NOTE);
    let got: Vec<(usize, &str, Option<&str>, Option<&str>)> =
        links.iter().map(|l| (l.line, l.target.as_str(), l.heading.as_deref(), l.alias.as_deref())).collect();
    assert_eq!(
        got,
        vec![
            (6, "Storage", None, None),
            (6, "storage", Some("Tables"), Some("the tables")),
            (12, "Nowhere", None, None),
            (12, "Storage", Some("No Such Heading"), None),
            (12, "a", None, None),
        ],
        "fenced and inline-code links are not links"
    );
    let same = notes::links("See [[#Local]] and ![[Embed.md]] and [[a/b#H1#H2|x]].\n");
    let got: Vec<(&str, Option<&str>)> = same.iter().map(|l| (l.target.as_str(), l.heading.as_deref())).collect();
    assert_eq!(got, vec![("", Some("Local")), ("Embed", None), ("a/b", Some("H2"))]);
    assert_eq!(notes::title("---\ntitle: \"T X\"\n---\n# H\n", "n/x.md"), "T X");
    assert_eq!(notes::title("text\n# First H1\n", "n/x.md"), "First H1");
    assert_eq!(notes::title("## only h2\n", "n/my-note.md"), "my-note");
}

#[test]
fn links_resolve_with_backlinks_and_unresolved() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_h, repo) = setup();
    let (c, p) = index(repo.path());
    let ctx = notes::context(&c, &p, "notes/auth-flow.md", None).unwrap();
    for want in [
        "[[Storage]] -> notes/storage.md",
        "[[storage#Tables|the tables]] -> notes/storage.md#Tables",
        "[[Nowhere]] unresolved: no such note",
        "[[Storage#No Such Heading]] unresolved: notes/storage.md has no heading \"No Such Heading\"",
        "[[a]] ambiguous: notes/dup/a.md, notes/dup2/a.md",
        "notes/storage.md:3 [[Auth Flow#Tokens]] -> #Tokens",
        "notes/storage.md:3 [[auth-flow]]",
    ] {
        assert!(ctx.contains(want), "missing {want:?} in\n{ctx}");
    }
    assert!(!ctx.contains("Fenced Link") && !ctx.contains("Inline Link"), "{ctx}");
    assert!(!ctx.contains("docs/design.md"), "only files under notes/ are notes:\n{ctx}");
    let st = notes::context(&c, &p, "notes/storage.md", None).unwrap();
    assert!(st.contains("[[dup/a]] -> notes/dup/a.md"), "{st}");
    assert!(
        st.contains("notes/auth-flow.md:6 [[Storage]]") && st.contains("notes/auth-flow.md:6 [[storage#Tables|the tables]] -> #Tables"),
        "{st}"
    );
    // Section scope: only the links, anchors and backlinks of that section.
    let tok = notes::context(&c, &p, "notes/auth-flow.md", Some("Tokens")).unwrap();
    assert!(tok.contains("[[Nowhere]]") && !tok.contains("[[Storage]] ->"), "{tok}");
    assert!(tok.contains("[[Auth Flow#Tokens]]") && !tok.contains("[[auth-flow]]"), "{tok}");
    assert!(tok.contains("`legacy_token`") && !tok.contains("`login()`"), "{tok}");
}

fn states(c: &rusqlite::Connection, p: &project::Project, rel: &str) -> Vec<(String, &'static str)> {
    notes::anchors(c, p, rel).unwrap().into_iter().map(|a| (a.text, a.state.label())).collect()
}

#[test]
fn anchors_are_fresh_stale_or_unknown() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_h, repo) = setup();
    let (c, p) = index(repo.path());
    let got = states(&c, &p, "notes/auth-flow.md");
    let want: Vec<(String, &str)> = [
        ("login()", "fresh"),
        ("Session", "fresh"),
        ("legacy_token", "stale"),
        ("src/auth.rs:13", "stale"),
        ("Session.refresh", "fresh"),
        ("src/util.rs:2", "fresh"),
        ("HashMap", "unknown"),
        ("only_in_tests", "unknown"),
        ("s:1a", "unknown"),
        ("src/gone.rs", "unknown"),
        ("src/old.rs", "stale"),
        ("src/util.rs:99", "unknown"),
        ("src/auth.rs:15", "stale"),
    ]
    .iter()
    .map(|(a, b)| (a.to_string(), *b))
    .collect();
    assert_eq!(got, want);
    let moved = notes::anchors(&c, &p, "notes/storage.md").unwrap();
    assert_eq!(moved.len(), 1);
    assert_eq!(moved[0].state.label(), "stale");
    assert!(moved[0].detail.contains("moved to src/auth.rs:10"), "{}", moved[0].detail);
    // A note line not yet committed has no baseline: neither a symbol nor a line can be judged.
    let r = repo.path();
    write(r, "notes/storage.md", &format!("{STORAGE_NOTE}New: `src/util.rs:1` and `helper()`.\n"));
    let (c, p) = index(r);
    let got = states(&c, &p, "notes/storage.md");
    assert_eq!(got[1..], [("src/util.rs:1".to_string(), "unknown"), ("helper()".to_string(), "unknown")]);
}

#[test]
fn code_changes_flip_anchor_state_and_incremental_equals_full() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_h, repo) = setup();
    let r = repo.path();
    let (c, p) = index(r);
    assert_eq!(states(&c, &p, "notes/auth-flow.md")[0], ("login()".to_string(), "fresh"));
    std::thread::sleep(std::time::Duration::from_millis(20));
    let cur = fs::read_to_string(r.join("src/auth.rs")).unwrap();
    write(r, "src/auth.rs", &cur.replace("    Session { user }\n", "    Session { user: user + 1 }\n"));
    let (c, p) = index(r);
    let a = notes::anchors(&c, &p, "notes/auth-flow.md").unwrap();
    assert_eq!((a[0].text.as_str(), a[0].state.label()), ("login()", "stale"));
    assert!(a[0].detail.contains("changed"), "{}", a[0].detail);
    let incremental = notes::check(&c, &p, None).unwrap();
    let fresh_home = tempfile::tempdir().unwrap();
    set_home(fresh_home.path());
    let (c2, p2) = index(r);
    assert_eq!(incremental, notes::check(&c2, &p2, None).unwrap());
}

/// Every note's context, for comparing an incremental index with a full one.
fn dump(c: &rusqlite::Connection, p: &project::Project) -> String {
    let mut out = notes::list(c, p).unwrap();
    for l in out.clone().lines() {
        if let Some(path) = l.split_whitespace().next().filter(|x| x.ends_with(".md")) {
            out.push_str(&notes::context(c, p, path, None).unwrap());
        }
    }
    out
}

#[test]
fn incremental_index_equals_full_rebuild_for_note_edits() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_h, repo) = setup();
    let r = repo.path().to_path_buf();
    index(&r);
    type Step = Box<dyn Fn(&Path)>;
    let steps: Vec<(&str, Step)> = vec![
        ("edit", Box::new(|r: &Path| write(r, "notes/dup/a.md", "# Same\n\nOne, now linking [[Nowhere]] and [[Storage#Tables]].\n"))),
        ("rename", Box::new(|r: &Path| fs::rename(r.join("notes/storage.md"), r.join("notes/store.md")).unwrap())),
        ("create", Box::new(|r: &Path| write(r, "notes/nowhere.md", "# Nowhere\n\nNow it exists.\n"))),
        ("delete", Box::new(|r: &Path| fs::remove_file(r.join("notes/dup2/a.md")).unwrap())),
        ("retitle", Box::new(|r: &Path| write(r, "notes/store.md", &STORAGE_NOTE.replace("# Storage", "# Warehouse")))),
    ];
    for (name, step) in steps {
        std::thread::sleep(std::time::Duration::from_millis(20));
        step(&r);
        let (c, p) = index(&r);
        let inc = dump(&c, &p);
        let full_home = tempfile::tempdir().unwrap();
        let keep = std::env::var_os("FOXDB_HOME").unwrap();
        set_home(full_home.path());
        let (c2, p2) = index(&r);
        assert_eq!(inc, dump(&c2, &p2), "after {name}");
        set_home(Path::new(&keep));
        if name == "rename" {
            assert!(inc.contains("[[Storage]] -> notes/store.md"), "title still resolves after a rename:\n{inc}");
        }
        if name == "create" {
            assert!(inc.contains("[[Nowhere]] -> notes/nowhere.md"), "a forward reference resolves once the note exists:\n{inc}");
        }
        if name == "delete" {
            assert!(inc.contains("[[a]] -> notes/dup/a.md"), "{inc}");
        }
        if name == "retitle" {
            assert!(inc.contains("[[Storage]] unresolved: no such note"), "{inc}");
        }
    }
}

#[test]
fn fox_read_scopes_notes_within_budget() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_h, repo) = setup();
    index(repo.path());
    std::env::set_current_dir(repo.path()).unwrap();
    let read = |args: serde_json::Value| -> String {
        let r = mcp::handle(&json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"fox_read","arguments":args}})).unwrap();
        r["result"]["content"][0]["text"].as_str().unwrap().to_string()
    };
    let whole = read(json!({"target": "notes/auth-flow.md"}));
    assert!(whole.contains("Login starts") && whole.contains("Inline code"), "{whole}");
    let sec = read(json!({"target": "notes/auth-flow.md#Tokens"}));
    assert!(sec.contains("mints tokens") && !sec.contains("Login starts"), "{sec}");
    let by_link = read(json!({"target": "[[Storage#Tables]]"}));
    assert!(by_link.contains("Rows live") && !by_link.contains("Back to"), "{by_link}");
    let ctx = read(json!({"target": "[[Auth Flow]]", "mode": "context"}));
    assert!(ctx.contains("backlinks") && ctx.contains("stale") && !ctx.contains("Login starts"), "{ctx}");
    let tight = read(json!({"target": "[[Auth Flow]]", "mode": "context", "budget": 40}));
    assert!(tight.len() <= 40 * 4 + 60 && tight.contains("cursor="), "{tight}");
    let missing = read(json!({"target": "[[Nowhere]]"}));
    assert!(missing.contains("no such note"), "{missing}");
    let no_head = read(json!({"target": "notes/storage.md#Nope"}));
    assert!(no_head.contains("has no heading \"Nope\""), "{no_head}");
}

#[test]
fn cli_notes_lists_links_and_checks() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (home, repo) = setup();
    let fox = |args: &[&str]| {
        let o = Command::new(env!("CARGO_BIN_EXE_fox"))
            .args(args)
            .current_dir(repo.path())
            .env("HOME", home.path())
            .env("FOXDB_HOME", home.path())
            .env("FOXDB_CLAUDE_PROJECTS", home.path().join("no-claude"))
            .output()
            .unwrap();
        assert!(o.status.success(), "{args:?}: {}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8_lossy(&o.stdout).into_owned()
    };
    fox(&["index", "--quiet", "--no-global"]);
    let list = fox(&["notes"]);
    assert!(list.contains("notes/auth-flow.md") && list.contains("Auth Flow"), "{list}");
    let links = fox(&["notes", "links", "notes/storage.md"]);
    assert!(links.contains("backlinks") && links.contains("notes/auth-flow.md:6"), "{links}");
    let check = fox(&["notes", "check"]);
    assert!(check.contains("stale") && check.contains("legacy_token"), "{check}");
    let read = fox(&["notes", "read", "[[Storage#Tables]]"]);
    assert!(read.contains("Rows live"), "{read}");
}

/// A repo with `files` committed, then `then` applied (None deletes) and committed.
fn mini(files: &[(&str, &str)], then: &[(&str, Option<&str>)]) -> (tempfile::TempDir, tempfile::TempDir) {
    let home = tempfile::tempdir().unwrap();
    let repo = tempfile::tempdir().unwrap();
    set_home(home.path());
    let r = repo.path();
    for (f, b) in files {
        write(r, f, b);
    }
    git(r, &["init", "-q"]);
    git(r, &["add", "."]);
    git(r, &["commit", "-q", "-m", "a"]);
    if !then.is_empty() {
        for (f, b) in then {
            match b {
                Some(b) => write(r, f, b),
                None => fs::remove_file(r.join(f)).unwrap(),
            }
        }
        git(r, &["add", "-A"]);
        git(r, &["commit", "-q", "-m", "b"]);
    }
    (home, repo)
}

const ALPHA: &str = "pub fn alpha() -> u32 {\n    let a = 1;\n    a + 1\n}\n";

#[test]
fn dot_slash_path_keeps_its_line_and_multibyte_paths_do_not_panic() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_h, repo) = mini(
        &[("src/a.rs", ALPHA), ("src/é", "x\n"), ("notes/n.md", "# N\n\n`./src/a.rs:3` and `src/a.rs:3` and `./src/é:1`\n")],
        &[("src/a.rs", Some(&ALPHA.replace("a + 1", "a + 9")))],
    );
    let (c, p) = index(repo.path());
    let got = states(&c, &p, "notes/n.md");
    assert_eq!(got[..2], [("./src/a.rs:3".to_string(), "stale"), ("src/a.rs:3".to_string(), "stale")]);
    assert_eq!(got[2], ("./src/é:1".to_string(), "fresh"));
}

#[test]
fn a_file_edited_since_the_index_is_not_fresh() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let top = "// 1\n// 2\n// 3\n// 4\n// 5\n";
    let (_h, repo) = mini(&[("src/a.rs", &format!("{top}{ALPHA}")), ("notes/n.md", "# N\n\nSee `alpha()`.\n")], &[]);
    let r = repo.path();
    let (c, p) = index(r);
    assert_eq!(states(&c, &p, "notes/n.md"), [("alpha()".to_string(), "fresh")]);
    std::thread::sleep(std::time::Duration::from_millis(20));
    write(r, "src/a.rs", &ALPHA.replace("a + 1", "a + 2"));
    assert_eq!(states(&c, &p, "notes/n.md"), [("alpha()".to_string(), "unknown")], "the index's line range is out of date");
}

#[test]
fn a_shallow_clone_has_no_baseline_for_grafted_lines() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_h, repo) = mini(
        &[("src/a.rs", ALPHA), ("notes/n.md", "# N\n\n`alpha()` and `src/a.rs:3`\n")],
        &[("src/a.rs", Some(&ALPHA.replace("a + 1", "a + 9")))],
    );
    let r = repo.path();
    git(r, &["commit", "-q", "--allow-empty", "-m", "c"]);
    let shallow = tempfile::tempdir().unwrap();
    let to = shallow.path().join("s");
    git(r, &["clone", "-q", "--depth", "1", &format!("file://{}", r.display()), to.to_str().unwrap()]);
    let (c, p) = index(&to);
    assert_eq!(states(&c, &p, "notes/n.md"), [("alpha()".to_string(), "unknown"), ("src/a.rs:3".to_string(), "unknown")]);
}

#[test]
fn a_name_defined_in_another_file_than_at_the_baseline_is_unknown() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_h, repo) = mini(
        &[("src/a.rs", "pub fn parse() {}\n"), ("src/b.rs", "pub fn parse() {}\n"), ("notes/n.md", "# N\n\n`parse()` in a.rs\n")],
        &[("src/a.rs", None)],
    );
    let (c, p) = index(repo.path());
    assert_eq!(states(&c, &p, "notes/n.md"), [("parse()".to_string(), "unknown")]);
}

#[test]
fn an_outside_name_the_code_stopped_using_is_unknown_not_gone() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_h, repo) = mini(
        &[
            ("src/a.rs", "use std::collections::HashMap;\npub fn beta() -> HashMap<u8, u8> { HashMap::new() }\npub fn gamma_gone() {}\n"),
            ("notes/n.md", "# N\n\nWe use `HashMap` from std; `gamma_gone()` was ours.\n"),
        ],
        &[("src/a.rs", Some("pub fn beta() -> u8 { 1 }\n"))],
    );
    let (c, p) = index(repo.path());
    assert_eq!(states(&c, &p, "notes/n.md"), [("HashMap".to_string(), "unknown"), ("gamma_gone()".to_string(), "stale")]);
}

#[test]
fn a_project_without_git_has_no_fresh_names() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let home = tempfile::tempdir().unwrap();
    let repo = tempfile::tempdir().unwrap();
    set_home(home.path());
    write(repo.path(), "src/a.rs", ALPHA);
    write(repo.path(), "notes/n.md", "# N\n\n`alpha()`\n");
    let (c, p) = index(repo.path());
    assert_eq!(states(&c, &p, "notes/n.md"), [("alpha()".to_string(), "unknown")]);
}

#[test]
fn overlapping_note_folders_list_each_heading_once() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (home, repo) = mini(&[("notes/n.md", "# A\n\n## B\n\ntext\n\n## C\n\nmore\n")], &[]);
    write(home.path(), "config.toml", "[notes]\ndirs = [\".\", \"notes\"]\n");
    let fox = |args: &[&str]| {
        let o = Command::new(env!("CARGO_BIN_EXE_fox"))
            .args(args)
            .current_dir(repo.path())
            .env("HOME", home.path())
            .env("FOXDB_HOME", home.path())
            .env("FOXDB_CLAUDE_PROJECTS", home.path().join("no-claude"))
            .output()
            .unwrap();
        assert!(o.status.success(), "{args:?}: {}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8_lossy(&o.stdout).into_owned()
    };
    fox(&["index", "--quiet", "--no-global"]);
    let outline = fox(&["notes", "read", "notes/n.md", "--mode", "outline"]);
    assert_eq!(outline.matches("§ B").count(), 1, "{outline}");
    let sec = fox(&["notes", "read", "notes/n.md#B"]);
    assert!(sec.contains("text") && !sec.contains("more"), "{sec}");
}

#[test]
fn a_section_handle_reads_that_section_not_the_first_of_its_name() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_h, repo) = mini(&[("notes/n.md", "# N\n\n## Log\n\n[[First]]\n\n## Log\n\n[[Second]]\n")], &[]);
    let (c, p) = index(repo.path());
    let id: i64 =
        c.query_row("SELECT id FROM node WHERE project_id = ?1 AND kind = 'doc_section' AND line = 7", [p.id], |r| r.get(0)).unwrap();
    std::env::set_current_dir(repo.path()).unwrap();
    let r = mcp::handle(&json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"fox_read","arguments":{"target": format!("d:{id:x}"), "mode": "context"}}})).unwrap();
    let out = r["result"]["content"][0]["text"].as_str().unwrap().to_string();
    assert!(out.contains("[[Second]]") && !out.contains("[[First]]"), "{out}");
}

/// The whole check report, short commit ids masked: a change in how anchors are looked up must not
/// change a label or its reason.
#[test]
fn check_report_is_pinned() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_h, repo) = setup();
    let (c, p) = index(repo.path());
    let out = notes::check(&c, &p, None).unwrap();
    let masked: String = out
        .split_inclusive(|ch: char| !ch.is_ascii_hexdigit())
        .map(|w| {
            let hex = w.trim_end_matches(|ch: char| !ch.is_ascii_hexdigit());
            if hex.len() == 7 && hex.chars().all(|ch| ch.is_ascii_hexdigit()) && w.len() == 8 {
                format!("<sha>{}", &w[7..])
            } else {
                w.to_string()
            }
        })
        .collect();
    let want = "notes/: 14 anchors (4 fresh, 5 stale, 5 unknown)\n  stale   notes/auth-flow.md:10 `legacy_token` gone: defined in src/auth.rs at <sha>, neither defined nor used now\n  stale   notes/auth-flow.md:10 `src/auth.rs:13` line 13 changed since <sha>\n  unknown notes/auth-flow.md:11 `HashMap` no project definition now or at <sha>\n  unknown notes/auth-flow.md:11 `only_in_tests` only test code defines it (tests/storage.rs:2)\n  unknown notes/auth-flow.md:11 `s:1a` a handle is a node id that changes on reindex; anchor by name or path:line\n  unknown notes/auth-flow.md:11 `src/gone.rs` no such file, nor in git at <sha>\n  stale   notes/auth-flow.md:11 `src/old.rs` deleted since <sha>\n  unknown notes/auth-flow.md:11 `src/util.rs:99` line 99 is past the end (4 lines), and was not in range at the note line's commit\n  stale   notes/auth-flow.md:11 `src/auth.rs:15` line 15 is past the end (13 lines; it was in range at <sha>)\n  stale   notes/storage.md:7 `src/auth.rs:9` moved to src/auth.rs:10 since <sha>\n";
    assert_eq!(masked, want);
}

#[test]
fn a_defining_file_gone_from_disk_since_the_index_is_unknown() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    for moved in [false, true] {
        let (_h, repo) = mini(&[("src/a.rs", ALPHA), ("notes/n.md", "# N\n\nSee `alpha()`.\n")], &[]);
        let r = repo.path();
        let (c, p) = index(r);
        assert_eq!(states(&c, &p, "notes/n.md"), [("alpha()".to_string(), "fresh")]);
        if moved {
            fs::rename(r.join("src/a.rs"), r.join("src/b.rs")).unwrap();
        } else {
            fs::remove_file(r.join("src/a.rs")).unwrap();
        }
        assert_eq!(states(&c, &p, "notes/n.md"), [("alpha()".to_string(), "unknown")], "moved: {moved}");
    }
}

#[test]
fn a_defining_file_git_reports_deleted_is_unknown() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_h, repo) = mini(&[("src/a.rs", ALPHA), ("notes/n.md", "# N\n\nSee `alpha()`.\n")], &[]);
    let r = repo.path();
    git(r, &["rm", "-q", "--cached", "src/a.rs"]);
    let (c, p) = index(r);
    assert_eq!(states(&c, &p, "notes/n.md"), [("alpha()".to_string(), "unknown")]);
}

#[test]
fn a_bare_member_name_is_unknown_until_qualified() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let code = "pub struct Stats {\n    pub stale_count: usize,\n}\n\nimpl Stats {\n    pub fn bump_count(&mut self) {}\n}\n\npub fn alpha_top() {}\n";
    let note = "# N\n\n`stale_count`, `Stats.stale_count`, `bump_count()`, `Stats.bump_count`, `alpha_top()`, `Stats`\n";
    let (_h, repo) = mini(&[("src/a.rs", code), ("notes/n.md", note)], &[]);
    let (c, p) = index(repo.path());
    let got = states(&c, &p, "notes/n.md");
    let want: Vec<(String, &str)> = [
        ("stale_count", "unknown"),
        ("Stats.stale_count", "fresh"),
        ("bump_count()", "unknown"),
        ("Stats.bump_count", "fresh"),
        ("alpha_top()", "fresh"),
        ("Stats", "fresh"),
    ]
    .iter()
    .map(|(a, b)| (a.to_string(), *b))
    .collect();
    assert_eq!(got, want);
    let a = notes::anchors(&c, &p, "notes/n.md").unwrap();
    assert!(a[0].detail.contains("Stats.stale_count"), "{}", a[0].detail);
}

#[test]
fn git_binary_attributes_do_not_hide_changed_code_anchors() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let note = "# N\n\nSee `alpha()` and `src/a.rs:2`.\n";
    let (_h, repo) = mini(&[(".gitattributes", "*.rs -diff\n"), ("src/a.rs", ALPHA), ("notes/n.md", note)], &[]);
    let r = repo.path();
    fs::write(r.join("src/a.rs"), ALPHA.replace("let a = 1", "let a = 12")).unwrap();
    let (c, p) = index(r);
    assert_eq!(states(&c, &p, "notes/n.md"), [("alpha()".to_string(), "stale"), ("src/a.rs:2".to_string(), "stale")]);
}
