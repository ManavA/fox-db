//! `fox_memory op=recall`: decision rows extracted from session transcripts at ingest, each with its
//! `x:` source handle and only the cited handles that resolve in the current index.

use foxdb::{db, inventory, project, query, sessions, tsindex};
use std::fs;
use std::path::Path;
use std::sync::Mutex;

static SERIAL: Mutex<()> = Mutex::new(());

fn write(root: &Path, rel: &str, body: &str) {
    let p = root.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, body).unwrap();
}

fn store(repo: &Path) -> (tempfile::TempDir, rusqlite::Connection, project::Project) {
    let home = tempfile::tempdir().unwrap();
    unsafe {
        std::env::set_var("FOXDB_HOME", home.path());
        std::env::set_var("FOXDB_CLAUDE_PROJECTS", home.path().join("no-claude"));
    }
    let mut c = db::open_rw().unwrap();
    let p = project::ensure(&c, &project::locate(repo)).unwrap();
    inventory::index_project(&mut c, &p).unwrap();
    tsindex::index_project(&mut c, &p).unwrap();
    let p = project::find(&c, &project::locate(repo)).unwrap().unwrap();
    (home, c, p)
}

fn repo() -> tempfile::TempDir {
    let repo = tempfile::tempdir().unwrap();
    write(repo.path(), "src/lib.rs", "pub fn alpha() {}\n\npub fn cache_key(generation: u64) -> u64 {\n    generation\n}\n");
    repo
}

fn line(role: &str, text: &str, ts: &str) -> String {
    let content = if role == "user" { serde_json::json!(text) } else { serde_json::json!([{"type": "text", "text": text}]) };
    serde_json::json!({"type": role, "message": {"role": role, "content": content}, "sessionId": "s-1", "cwd": "CWD", "timestamp": ts})
        .to_string()
        + "\n"
}

fn transcript(cwd: &str, turns: &[(&str, &str)]) -> String {
    turns.iter().enumerate().map(|(i, (r, t))| line(r, t, &format!("2026-11-01T10:00:{i:02}Z"))).collect::<String>().replace("CWD", cwd)
}

const ASK: &str = "Why does the brief change every session?";
const ANSWER: &str = "Let me read the file.\n\n```rust\nlet decided = true; // must not be extracted\n```\n\
Root cause: the cache key in CWD/src/lib.rs:3 ignored the generation, so `cache_key` now takes it. \
We decided to keep SQLite as the system of record instead of tantivy, see src/gone.rs:9. \
Should we also cache the brief?";
const LATER: &str = "Decided to drop the retry loop because it hid the failure; password=hunter2hunter2 was in the log.";

fn recall(c: &rusqlite::Connection, p: &project::Project, q: &str, budget: usize) -> String {
    query::find(c, Some(p), q, &query::FindOpts { kind: "recall", all: false, budget, limit: 10, offset: 0 }).unwrap()
}

/// Handles printed in a row's evidence brackets `[h path, h name]`.
fn cited(out: &str) -> Vec<(String, String)> {
    let mut v = vec![];
    for l in out.lines() {
        if let (Some(a), Some(b)) = (l.rfind('['), l.rfind(']'))
            && a < b
        {
            for item in l[a + 1..b].split(", ") {
                let (h, rest) = item.split_once(' ').unwrap_or((item, ""));
                v.push((h.to_string(), rest.to_string()));
            }
        }
    }
    v
}

fn node_project(c: &rusqlite::Connection, h: &str) -> Option<i64> {
    let id = i64::from_str_radix(h.split_once(':')?.1, 16).ok()?;
    c.query_row("SELECT project_id FROM node WHERE id = ?1 AND kind IN ('file', 'symbol')", [id], |r| r.get(0)).ok()
}

#[test]
fn decision_rows_carry_the_session_handle_and_only_resolving_citations() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let repo = repo();
    let (_h, mut c, p) = store(repo.path());
    let cwd = repo.path().to_string_lossy().to_string();
    let tx = tempfile::tempdir().unwrap();
    write(tx.path(), "-proj/s-1.jsonl", &transcript(&cwd, &[("user", ASK), ("assistant", ANSWER)]));
    assert_eq!(sessions::ingest(&mut c, Some(tx.path()), None).unwrap().sessions, 1);

    let out = recall(&c, &p, "cache key generation", 500);
    let first = out.lines().next().unwrap();
    assert!(first.starts_with("x:") && first.contains("session"), "{out}");
    assert!(out.contains("failure: Root cause: the cache key in src/lib.rs:3 ignored the generation"), "{out}");
    assert!(!out.contains("Let me read") && !out.contains("must not be extracted") && !out.contains("Should we"), "{out}");
    let file: i64 = c.query_row("SELECT id FROM node WHERE kind = 'file' AND path = 'src/lib.rs'", [], |r| r.get(0)).unwrap();
    let ev = cited(&out);
    assert!(ev.contains(&(query::handle("file", file), "src/lib.rs:3".into())), "{out}");
    assert!(ev.iter().any(|(h, name)| name == "cache_key" && node_project(&c, h) == Some(p.id)), "{out}");
    assert!(ev.iter().all(|(h, _)| node_project(&c, h) == Some(p.id)), "every printed handle resolves: {out}");

    let out = recall(&c, &p, "system of record tantivy", 500);
    assert!(out.contains("decision: We decided to keep SQLite as the system of record instead of tantivy"), "{out}");
    assert!(!cited(&out).iter().any(|(h, rest)| rest.contains("gone.rs") || h.contains("gone")), "a missing path gets no handle: {out}");

    // The expand step: fox_read x:<id> shows the same rows.
    let d = sessions::digest_by_key(&c, "claude", "s-1").unwrap();
    assert!(d.contains("decision: We decided to keep SQLite") && d.contains("failure: Root cause"), "{d}");
}

#[test]
fn decision_text_is_redacted() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let repo = repo();
    let (_h, mut c, p) = store(repo.path());
    let cwd = repo.path().to_string_lossy().to_string();
    let tx = tempfile::tempdir().unwrap();
    write(tx.path(), "-proj/s-1.jsonl", &transcript(&cwd, &[("user", ASK), ("assistant", LATER), ("assistant", "Done.")]));
    sessions::ingest(&mut c, Some(tx.path()), None).unwrap();
    let out = recall(&c, &p, "retry loop", 500);
    assert!(out.contains("Decided to drop the retry loop"), "{out}");
    assert!(!out.contains("hunter2"), "{out}");
    let meta: String = c.query_row("SELECT meta FROM node WHERE kind = 'session'", [], |r| r.get(0)).unwrap();
    assert!(!meta.contains("hunter2"), "{meta}");
}

#[test]
fn recall_respects_the_budget() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let repo = repo();
    let (_h, mut c, p) = store(repo.path());
    let cwd = repo.path().to_string_lossy().to_string();
    let tx = tempfile::tempdir().unwrap();
    for i in 0..12 {
        let t = transcript(&cwd, &[("user", &format!("Fix the cache key bug number {i}")), ("assistant", ANSWER), ("assistant", LATER)]);
        write(tx.path(), &format!("-proj/s-{i}.jsonl"), &t.replace("\"s-1\"", &format!("\"s-{i}\"")));
    }
    assert_eq!(sessions::ingest(&mut c, Some(tx.path()), None).unwrap().sessions, 12);
    for budget in [40, 120, 300, 500, 1000] {
        let out = recall(&c, &p, "cache key generation", budget);
        assert!(out.len() <= budget * 4, "budget {budget}: {} bytes\n{out}", out.len());
        assert!(out.lines().next().unwrap().starts_with("x:"), "{out}");
    }
    let out = recall(&c, &p, "cache key generation", 500);
    assert!(out.contains("cursor="), "a full page is paged: {out}");
}

/// Ingesting a transcript, then the same transcript grown, stores what one ingest of the final
/// transcript stores; a digest from before decision rows is digested again.
#[test]
fn incremental_ingest_equals_a_full_rebuild() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let repo = repo();
    let cwd = repo.path().to_string_lossy().to_string();
    let tx = tempfile::tempdir().unwrap();
    let path = "-proj/s-1.jsonl";
    let norm = |s: String| regex::Regex::new(r"\b[a-z]:[0-9a-f]+\b").unwrap().replace_all(&s, "H").into_owned();
    let snapshot = |c: &rusqlite::Connection, p: &project::Project| {
        let meta: String = c.query_row("SELECT meta FROM node WHERE kind = 'session'", [], |r| r.get(0)).unwrap();
        (meta, norm(recall(c, p, "cache key generation", 500)), norm(recall(c, p, "retry loop", 500)))
    };

    let (_h1, mut c1, p1) = store(repo.path());
    write(tx.path(), path, &transcript(&cwd, &[("user", ASK), ("assistant", ANSWER)]));
    sessions::ingest(&mut c1, Some(tx.path()), None).unwrap();
    write(tx.path(), path, &transcript(&cwd, &[("user", ASK), ("assistant", ANSWER), ("assistant", LATER)]));
    assert_eq!(sessions::ingest(&mut c1, Some(tx.path()), None).unwrap().sessions, 1);
    let incremental = snapshot(&c1, &p1);

    let (_h2, mut c2, p2) = store(repo.path());
    sessions::ingest(&mut c2, Some(tx.path()), None).unwrap();
    assert_eq!(snapshot(&c2, &p2), incremental);
    assert!(incremental.1.contains("failure: Root cause") && incremental.2.contains("Decided to drop"), "{incremental:?}");

    c2.execute("UPDATE node SET meta = json_remove(meta, '$.v', '$.decisions') WHERE kind = 'session'", []).unwrap();
    assert_eq!(sessions::ingest(&mut c2, Some(tx.path()), None).unwrap().sessions, 1, "an old digest is digested again");
    assert_eq!(snapshot(&c2, &p2), incremental);
    assert_eq!(sessions::ingest(&mut c2, Some(tx.path()), None).unwrap().sessions, 0);
}

/// Newer Codex rollouts carry their turns as `item_completed` items.
#[test]
fn codex_item_completed_turns_give_decision_rows() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let repo = repo();
    let (_h, mut c, p) = store(repo.path());
    let cwd = repo.path().to_string_lossy().to_string();
    let item = |t: &str, text: &str| {
        serde_json::json!({"timestamp": "2026-11-02T09:00:01Z", "type": "event_msg",
            "payload": {"type": "item_completed", "item": {"type": t, "content": [{"type": "text", "text": text}]}}})
        .to_string()
    };
    let rollout = [
        serde_json::json!({"timestamp": "2026-11-02T09:00:00Z", "type": "session_meta", "payload": {"id": "x-9", "cwd": cwd}}).to_string(),
        item("UserMessage", "Make the cache key stable"),
        item("AgentMessage", "We decided to hash the generation into `cache_key` instead of the mtime."),
    ]
    .join("\n");
    let codex = tempfile::tempdir().unwrap();
    write(codex.path(), "2026/11/02/rollout-2026-11-02T09-00-00-x-9.jsonl", &rollout);
    assert_eq!(sessions::ingest(&mut c, None, Some(codex.path())).unwrap().sessions, 1);
    let out = recall(&c, &p, "cache key mtime", 500);
    assert!(out.starts_with("x:") && out.contains("Make the cache key stable"), "{out}");
    assert!(out.contains("decision: We decided to hash the generation into `cache_key` instead of the mtime."), "{out}");
    assert!(cited(&out).iter().any(|(_, name)| name == "cache_key"), "{out}");
}

/// A Claude subagent hands its final report back through a tool call, not a text block.
#[test]
fn subagent_handback_report_is_the_last_answer() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let repo = repo();
    let (_h, mut c, p) = store(repo.path());
    let cwd = repo.path().to_string_lossy().to_string();
    let handback = serde_json::json!({"type": "assistant", "sessionId": "s-1", "cwd": cwd, "timestamp": "2026-11-01T10:00:09Z",
        "message": {"role": "assistant", "content": [{"type": "tool_use", "name": "SubagentHandback",
            "input": {"message": "Decided to keep the retry loop out of `cache_key` because it hid the failure."}}]}});
    let t = transcript(&cwd, &[("user", ASK), ("assistant", "Let me look.")]) + &handback.to_string() + "\n";
    let tx = tempfile::tempdir().unwrap();
    write(tx.path(), "-proj/s-1/subagents/agent-a1.jsonl", &t);
    assert_eq!(sessions::ingest(&mut c, Some(tx.path()), None).unwrap().sessions, 1);
    let d = sessions::digest_by_key(&c, "claude", "s-1").unwrap();
    assert!(d.contains("last answer: Decided to keep the retry loop"), "{d}");
    let out = recall(&c, &p, "retry loop", 500);
    assert!(out.contains("decision: Decided to keep the retry loop out of `cache_key`"), "{out}");
}

/// A plain word in backticks (`alpha`) and a name that is also a file's stem (`cache_probe`, with
/// tests/cache_probe.rs) may not mean the symbol: neither gets a handle.
#[test]
fn ambiguous_names_get_no_handle() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let repo = repo();
    write(repo.path(), "src/probe.rs", "pub fn cache_probe() {}\n");
    write(repo.path(), "tests/cache_probe.rs", "#[test]\nfn t() {}\n");
    let (_h, mut c, p) = store(repo.path());
    let cwd = repo.path().to_string_lossy().to_string();
    let tx = tempfile::tempdir().unwrap();
    let text = "We decided the `alpha` label and the `cache_probe` tests stay, and `cache_key` keeps the generation.";
    write(tx.path(), "-proj/s-1.jsonl", &transcript(&cwd, &[("user", ASK), ("assistant", text)]));
    sessions::ingest(&mut c, Some(tx.path()), None).unwrap();
    let out = recall(&c, &p, "alpha label cache probe", 500);
    let names: Vec<String> = cited(&out).into_iter().map(|x| x.1).collect();
    assert_eq!(names, vec!["cache_key".to_string()], "{out}");
}

/// A memory note shows its matching line, with the handles it cites in its own project.
#[test]
fn memory_note_rows_show_the_matching_line() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let repo = repo();
    let (_h, c, p) = store(repo.path());
    std::env::set_current_dir(repo.path()).unwrap();
    let text = "Cache notes\nThe generation goes into `cache_key`, see src/lib.rs:3 and src/gone.rs:1.";
    let r = foxdb::mcp::handle(&serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": "fox_memory", "arguments": {"op": "note", "text": text}}}))
    .unwrap();
    assert_eq!(r["result"]["isError"], false, "{r}");
    let out = recall(&c, &p, "generation cache key", 500);
    let file: i64 = c.query_row("SELECT id FROM node WHERE kind = 'file' AND path = 'src/lib.rs'", [], |r| r.get(0)).unwrap();
    assert!(out.starts_with("g:") && out.contains("\n  note: The generation goes into `cache_key`"), "{out}");
    let ev = cited(&out);
    assert!(ev.contains(&(query::handle("file", file), "src/lib.rs:3".into())), "{out}");
    assert!(ev.iter().any(|(_, n)| n == "cache_key") && !ev.iter().any(|(_, n)| n.contains("gone")), "{out}");
}
