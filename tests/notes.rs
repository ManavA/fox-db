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
    // A note line not yet committed has no baseline: a symbol that resolves is fresh, a line's
    // content cannot be judged.
    let r = repo.path();
    write(r, "notes/storage.md", &format!("{STORAGE_NOTE}New: `src/util.rs:1` and `helper()`.\n"));
    let (c, p) = index(r);
    let got = states(&c, &p, "notes/storage.md");
    assert_eq!(got[1..], [("src/util.rs:1".to_string(), "unknown"), ("helper()".to_string(), "fresh")]);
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
