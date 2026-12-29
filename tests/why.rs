//! `fox why`: commits, sessions, decisions, notes and docs behind a definition, and the JSON
//! form of `fox mem read`.

use foxdb::{db, handoff, inventory, mcp, project, sessions, tsindex};
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Mutex;

static SERIAL: Mutex<()> = Mutex::new(());

const PRICE: &str = "pub fn total_price(n: i64) -> i64 {
    n * 3
}

pub fn neighbour_fee(n: i64) -> i64 {
    n + 1
}
";

fn git_at(repo: &Path, at: &str, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["-c", "user.name=Ann Dev", "-c", "user.email=ann@example.com", "-c", "commit.gpgsign=false"])
        .args(args)
        .env("GIT_AUTHOR_DATE", at)
        .env("GIT_COMMITTER_DATE", at)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
}

fn write(repo: &Path, rel: &str, text: &str) {
    let p = repo.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, text).unwrap();
}

fn commit(repo: &Path, at: &str, message: &str) {
    git_at(repo, at, &["add", "."]);
    git_at(repo, at, &["commit", "-q", "-m", message]);
}

fn index(home: &Path, repo: &Path) -> i64 {
    unsafe {
        std::env::set_var("HOME", home);
        std::env::set_var("FOXDB_HOME", home);
        std::env::set_var("FOXDB_CLAUDE_PROJECTS", home.join("no-claude"));
    }
    let mut c = db::open_rw().unwrap();
    let p = project::ensure(&c, &project::locate(repo)).unwrap();
    inventory::index_project(&mut c, &p).unwrap();
    tsindex::index_project(&mut c, &p).unwrap();
    p.id
}

/// Four commits: the file, a change of `total_price`, a change of its neighbour, and a doc.
fn setup() -> (tempfile::TempDir, PathBuf, i64) {
    let home = tempfile::tempdir().unwrap();
    let repo = home.path().join("work/shop");
    write(&repo, "src/price.rs", PRICE);
    git_at(&repo, "2026-11-01T09:00:00Z", &["init", "-q", "-b", "main"]);
    commit(&repo, "2026-11-01T09:00:00Z", "Add prices");
    write(&repo, "src/price.rs", &PRICE.replace("n * 3", "n * 4"));
    commit(
        &repo,
        "2026-11-02T09:00:00Z",
        "Charge four, password=hunter2hunter2\n\nThe supplier raised the price; ask bob@example.com.\n\nSigned-off-by: Ann Dev <ann@example.com>",
    );
    write(&repo, "src/price.rs", &PRICE.replace("n * 3", "n * 4").replace("n + 1", "n + 2"));
    commit(&repo, "2026-11-03T09:00:00Z", "Raise the fee");
    write(&repo, "docs/pricing.md", "# Pricing\n\nIntro.\n\n## Totals\n\n`total_price` multiplies by four.\n\n## Other\n\nNothing.\n");
    commit(&repo, "2026-11-04T09:00:00Z", "Describe pricing");
    let pid = index(home.path(), &repo);
    (home, repo, pid)
}

fn fox(home: &Path, dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_fox"))
        .args(args)
        .current_dir(dir)
        .env("HOME", home)
        .env("FOXDB_HOME", home)
        .env("FOXDB_NO_DAEMON", "1")
        .env("FOXDB_AGENT", "reader")
        .output()
        .unwrap()
}

fn ok(home: &Path, dir: &Path, args: &[&str]) -> String {
    let out = fox(home, dir, args);
    assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(!text.contains(home.to_str().unwrap()) && !text.contains(concat!("/", "home/")), "absolute path in {text}");
    assert!(!text.contains("example.com") && !text.contains("hunter2"), "{text}");
    text
}

fn json(home: &Path, dir: &Path, args: &[&str]) -> Value {
    let text = ok(home, dir, args);
    assert!(text.ends_with('\n') && text.matches('\n').count() == 1, "{text:?}");
    serde_json::from_str(&text).unwrap()
}

fn titles<'a>(v: &'a Value, kind: &str) -> Vec<&'a str> {
    v["events"].as_array().unwrap().iter().filter(|e| e["kind"] == kind).map(|e| e["title"].as_str().unwrap()).collect()
}

fn post(pid: i64, kind: &str, title: Option<&str>, text: &str) -> i64 {
    let w = db::open_rw().unwrap();
    handoff::post(&w, &handoff::Post { project_id: pid, kind, title, text, agent: Some("writer"), ..Default::default() }).unwrap()
}

#[test]
fn lists_the_commits_that_changed_the_function_and_not_its_neighbour() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (home, repo, _) = setup();
    let v = json(home.path(), &repo, &["why", "total_price", "--json"]);
    assert_eq!(titles(&v, "commit"), ["Charge four, [redacted]", "Add prices"], "{v}");
    let e = v["events"].as_array().unwrap().iter().find(|e| e["title"].as_str().unwrap().starts_with("Charge")).unwrap();
    assert_eq!((e["at"].as_str(), e["match"].as_str()), (Some("2026-11-02T09:00:00Z"), Some("symbol")));
    assert_eq!((e["id"].as_str().unwrap().len(), &e["session"]), (40, &Value::Null));
    assert_eq!(e["detail"], "The supplier raised the price; ask [e-mail].");
    let t = &v["target"];
    assert_eq!((t["name"].as_str(), t["path"].as_str()), (Some("total_price"), Some("src/price.rs")));
    assert_eq!((t["line"].as_i64(), t["end_line"].as_i64()), (Some(1), Some(3)));
    assert_eq!(v, json(home.path(), &repo, &["why", "price::total_price", "--json"]));
    let doc = v["events"].as_array().unwrap().iter().find(|e| e["kind"] == "doc").unwrap();
    assert_eq!((doc["title"].as_str(), doc["at"].as_str()), (Some("Totals (docs/pricing.md:5)"), Some("2026-11-04T09:00:00Z")));
    assert!(v["coverage"]["notes"].to_string().contains("No agent sessions were ever ingested"), "{v}");
    assert_eq!(v["coverage"]["complete"], false);
    assert_eq!(ok(home.path(), &repo, &["why", "total_price"]), ok(home.path(), &repo, &["why", "total_price"]));
    index(home.path(), &repo);
    assert_eq!(v, json(home.path(), &repo, &["why", "total_price", "--json"]));
}

#[test]
fn a_dirty_file_keeps_its_commits_and_a_new_function_is_not_committed() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (home, repo, _) = setup();
    let now = fs::read_to_string(repo.join("src/price.rs")).unwrap();
    write(&repo, "src/price.rs", &format!("pub fn brand_new() -> i64 {{\n    9\n}}\n\n{now}"));
    for indexed in [false, true] {
        if indexed {
            index(home.path(), &repo);
        }
        let v = json(home.path(), &repo, &["why", "total_price", "--json"]);
        assert_eq!(titles(&v, "commit").len(), 2, "{v}");
        assert_eq!(v["target"]["line"], 5, "{v}");
        assert!(!v["coverage"]["notes"].to_string().contains("uncommitted"), "only its position moved: {v}");
    }
    let v = json(home.path(), &repo, &["why", "src/price.rs:2", "--json"]);
    assert_eq!(v["target"]["name"], "brand_new");
    assert_eq!(titles(&v, "commit").len(), 0);
    assert!(ok(home.path(), &repo, &["why", "brand_new"]).contains("`brand_new` is not committed yet"));
    write(&repo, "src/price.rs", &now.replace("n * 4", "n * 5"));
    assert!(ok(home.path(), &repo, &["why", "total_price"]).contains("`total_price` has uncommitted changes"));
}

#[test]
fn a_file_lists_every_commit_that_touched_it() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (home, repo, _) = setup();
    let v = json(home.path(), &repo.join("src"), &["why", "price.rs", "--json"]);
    assert_eq!(titles(&v, "commit").len(), 3, "{v}");
    assert!(v["events"].as_array().unwrap().iter().all(|e| e["match"] == "file"), "{v}");
    let line = json(home.path(), &repo, &["why", "src/price.rs:4", "--json"]);
    assert_eq!((line["target"]["line"].as_i64(), titles(&line, "commit")), (Some(4), vec!["Add prices"]), "{line}");
}

#[test]
fn a_decision_survives_a_small_limit_and_pages_never_overlap() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (home, repo, pid) = setup();
    let text = format!("Keep total_price an integer\nCents avoid rounding, see /{}/ann/notes and carl@example.com", "home");
    let d = post(pid, "decision", None, &text);
    for i in 0..5 {
        post(pid, "finding", None, &format!("total_price probe {i}"));
    }
    post(pid, "finding", None, "unrelated finding");
    post(pid, "finding", Some("slow file"), "src/price.rs builds slowly");
    let v = json(home.path(), &repo, &["why", "total_price", "--limit", "2", "--json"]);
    assert_eq!(titles(&v, "decision"), ["Keep total_price an integer"], "{v}");
    assert_eq!(titles(&v, "commit").len(), 1, "{v}");
    let e = v["events"].as_array().unwrap().iter().find(|e| e["kind"] == "decision").unwrap();
    assert_eq!(
        (e["id"].as_str(), e["detail"].as_str()),
        (Some(&*handoff::handle(d)), Some("Cents avoid rounding, see [redacted] and [redacted]"))
    );
    let mut seen = vec![];
    let mut next = Some(0);
    while let Some(n) = next {
        let v = json(home.path(), &repo, &["why", "total_price", "--limit", "3", "--cursor", &n.to_string(), "--json"]);
        seen.extend(v["events"].as_array().unwrap().iter().map(|e| e["id"].to_string()));
        next = v["next_cursor"].as_i64();
    }
    let all = json(home.path(), &repo, &["why", "total_price", "--json"]);
    let mut want: Vec<String> = all["events"].as_array().unwrap().iter().map(|e| e["id"].to_string()).collect();
    assert_eq!(want.len(), 10, "1 decision, 2 commits, 5 notes, 1 doc, 1 note on the file: {all}");
    want.sort();
    seen.sort();
    assert_eq!(seen, want);
    assert!(titles(&all, "note").contains(&"slow file"));
    assert!(ok(home.path(), &repo, &["why", "total_price"]).contains("slow file\"  (file only)"));
}

#[test]
fn an_everyday_word_must_be_tied_to_the_code() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (home, repo, pid) = setup();
    write(&repo, "src/engine.rs", "pub fn run() {}\n");
    index(home.path(), &repo);
    post(pid, "finding", None, "the tests run slowly");
    post(pid, "finding", None, "call `run` once");
    post(pid, "finding", None, "engine must run last");
    let v = json(home.path(), &repo, &["why", "run", "--json"]);
    assert_eq!(titles(&v, "note"), ["call `run` once", "engine must run last"], "{v}");
    assert!(v["coverage"]["notes"].to_string().contains("1 text uses `run` as an ordinary word"), "{v}");
}

fn transcript(dir: &Path, sid: &str, cwd: &Path, file: &str, from: &str, to: &str) {
    let line = |ty: &str, content: Value, at: &str| {
        serde_json::json!({"type": ty, "message": {"role": ty, "content": content}, "sessionId": sid, "cwd": cwd, "timestamp": at})
            .to_string()
    };
    let edit = serde_json::json!([{"type": "tool_use", "name": "Edit", "input": {"file_path": cwd.join(file)}}]);
    let text = [line("user", format!("Raise it, token=abcdef123456 ({sid})").into(), from), line("assistant", edit, to)].join("\n");
    write(dir, &format!("-shop/{sid}.jsonl"), &text);
}

#[test]
fn a_commit_links_to_the_only_session_that_fits() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (home, repo, _) = setup();
    let logs = home.path().join("logs");
    transcript(&logs, "s-one", &repo, "src/price.rs", "2026-11-02T08:00:00.000Z", "2026-11-02T10:00:00.000Z");
    transcript(&logs, "s-other-file", &repo, "src/else.rs", "2026-11-02T08:00:00Z", "2026-11-02T10:00:00Z");
    transcript(&logs, "s-elsewhere", home.path(), "src/price.rs", "2026-11-02T08:00:00Z", "2026-11-02T10:00:00Z");
    sessions::ingest(&mut db::open_rw().unwrap(), Some(&logs), None).unwrap();
    let v = json(home.path(), &repo, &["why", "total_price", "--json"]);
    let commit =
        |v: &Value, t: &str| v["events"].as_array().unwrap().iter().find(|e| e["title"].as_str().unwrap().starts_with(t)).unwrap().clone();
    let s = &commit(&v, "Charge")["session"];
    assert_eq!((s["title"].as_str(), s["harness"].as_str()), (Some("Raise it, [redacted] (s-one)"), Some("claude")), "{v}");
    assert_eq!(commit(&v, "Add prices")["session"], Value::Null);
    assert_eq!(titles(&v, "session").len(), 0, "the commit shows it: {v}");
    assert!(v["coverage"]["notes"].to_string().contains("was ingested at 20"), "{v}");
    let text = ok(home.path(), &repo, &["why", "total_price"]);
    assert!(text.lines().nth(1).unwrap().contains("quoted data"), "{text}");
    assert!(text.contains(" claude: \"Raise it, [redacted] (s-one)\"\n"), "{text}");

    transcript(&logs, "s-two", &repo, "src/price.rs", "2026-11-02T08:30:00Z", "2026-11-02T09:30:00Z");
    sessions::ingest(&mut db::open_rw().unwrap(), Some(&logs), None).unwrap();
    let v = json(home.path(), &repo, &["why", "total_price", "--json"]);
    assert_eq!(commit(&v, "Charge")["session"], Value::Null, "two sessions fit: {v}");
    assert_eq!(titles(&v, "session").len(), 2, "{v}");
}

#[test]
fn a_session_that_enters_through_a_symlink_fits_its_commit() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (home, repo, _) = setup();
    let logs = home.path().join("logs");
    let link = home.path().join("link");
    std::os::unix::fs::symlink(&repo, &link).unwrap();
    transcript(&logs, "s-one", &link, "src/price.rs", "2026-11-02T08:00:00.000Z", "2026-11-02T10:00:00.000Z");
    sessions::ingest(&mut db::open_rw().unwrap(), Some(&logs), None).unwrap();
    assert!(ok(home.path(), &repo, &["why", "total_price"]).contains("likely session x:"));
}

#[test]
fn errors_print_no_json() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (home, repo, _) = setup();
    let bad = fox(home.path(), &repo, &["why", "no_such_name", "--json"]);
    assert_eq!((bad.status.code(), bad.stdout.len()), (Some(1), 0));
    assert_eq!(fox(home.path(), &repo, &["why"]).status.code(), Some(2));
}

#[test]
fn mem_read_json_pages_and_reads_one_handle() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (home, repo, pid) = setup();
    let empty = json(home.path(), &repo, &["mem", "read", "--json"]);
    assert_eq!(empty, serde_json::json!({"version": 1, "entries": [], "next_cursor": null}));
    let ids: Vec<i64> = (0..6).map(|i| post(pid, "finding", None, &format!("finding number {i}\nbody of {i}"))).collect();
    post(pid, "decision", Some("Use cents"), "Use cents everywhere, says dora@example.com");
    let (mut seen, mut cursor, mut pages) = (vec![], Some(0), 0);
    while let Some(n) = cursor {
        let v = json(home.path(), &repo, &["mem", "read", "--kind", "finding", "--budget", "100", "--cursor", &n.to_string(), "--json"]);
        seen.extend(v["entries"].as_array().unwrap().iter().map(|e| e["handle"].as_str().unwrap().to_string()));
        assert!(v["entries"].as_array().unwrap().iter().all(|e| e["body"].is_null()));
        cursor = v["next_cursor"].as_i64();
        pages += 1;
    }
    assert!(pages > 1);
    assert_eq!(seen, ids.iter().rev().map(|i| handoff::handle(*i)).collect::<Vec<_>>());
    let v = json(home.path(), &repo, &["mem", "read", "cents", "--json"]);
    let e = &v["entries"][0];
    assert_eq!((e["kind"].as_str(), e["title"].as_str(), e["author"].as_str()), (Some("decision"), Some("Use cents"), Some("writer")));
    let at = e["at"].as_str().unwrap();
    assert!(at.len() == 20 && at.starts_with(&mcp::ymd(db::now())[..4]) && at.ends_with('Z'), "{at}");
    let one = json(home.path(), &repo, &["mem", "read", e["handle"].as_str().unwrap(), "--json"]);
    assert_eq!(one["entries"][0]["body"], "Use cents everywhere, says [redacted]");
    let missing = fox(home.path(), &repo, &["mem", "read", "h:ffff", "--json"]);
    assert_eq!((missing.status.code(), missing.stdout.len()), (Some(1), 0));
}

#[test]
fn mem_read_since_json_matches_the_text_form() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (home, repo, pid) = setup();
    let ids: Vec<i64> = (0..3).map(|i| post(pid, "fact", None, &format!("fact {i}"))).collect();
    let first = handoff::handle(ids[0]);
    let text = ok(home.path(), &repo, &["mem", "read", "--since", &first]);
    let v = json(home.path(), &repo, &["mem", "read", "--since", &first, "--json"]);
    let handles: Vec<&str> = v["entries"].as_array().unwrap().iter().map(|e| e["handle"].as_str().unwrap()).collect();
    assert_eq!(handles, [handoff::handle(ids[1]), handoff::handle(ids[2])]);
    assert!(text.ends_with(&format!("since={}\n", v["since"].as_str().unwrap())), "{text} {v}");
    let mine = json(home.path(), &repo, &["mem", "read", "--since", "me", "--json"]);
    assert_eq!((mine["entries"].as_array().unwrap().len(), mine["more"].as_i64()), (3, Some(0)));
    let again = json(home.path(), &repo, &["mem", "read", "--since", "me", "--json"]);
    assert_eq!(again["entries"].as_array().unwrap().len(), 0);
}
