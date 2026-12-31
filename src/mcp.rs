//! `fox mcp`: MCP stdio server (newline-delimited JSON-RPC) exposing four tools.
//! Output is compact line text under a token budget (bytes = 4 x tokens), with short handles and
//! `+N more · cursor=K` footers. Fail-open: a tool error is a one-line `isError` result, never a crash.

use crate::{bg, codanna, code, db, project, query};
use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use std::io::{BufRead, Write};
use std::sync::atomic::{AtomicBool, Ordering};

/// Closes the verdict given to an agent, whose sandbox can stop every `fox` command.
const READY_AGAIN: &str = "After a fix or `fox tests --run`, call it again. If your sandbox stops that command, run the project's own tests and report them beside this verdict; the verdict will still say unproven.\n";

const DEFAULT_BUDGET: usize = 500;
/// Rows per find page; the budget then picks full, skeleton or id rows (see `spare`).
const FIND_ROWS: usize = 20;

static CLIENT: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// The MCP client's name from `initialize` (e.g. "claude-code", "codex-mcp-client").
fn client_name() -> Option<String> {
    CLIENT.get().cloned()
}

/// The identity this call would borrow when it names none and its session (or dispatched
/// worker) has live subagents: they call through this same server, so without `agent=` a
/// subagent and its parent and siblings are one agent.
fn shared_identity(a: &Value) -> Option<String> {
    if arg_s(a, "agent").is_some() {
        return None;
    }
    let id = agent_id(a)?;
    let c = db::open_ro()?;
    (crate::agents::live_children(&c, &id) > 0).then_some(id)
}

/// Hint for a `since=me` read that cannot tell its caller from its subagents.
pub const SHARED_READ_HINT: &str =
    "since=me needs agent=<your name> while this session has running subagents (they share its identity); or pass since=h:N";

/// The caller's agent identity: an explicit `agent` argument, else `FOXDB_AGENT` from the env the
/// harness gave this server process (each harness spawns its own `fox mcp`), else the session it
/// serves (see [`crate::agents::ambient_id`]): never the bare client name, which every session of
/// one harness shares. The argument comes first because Claude Code subagents call through their
/// parent's server, with its env: only the argument tells siblings apart.
fn agent_id(a: &Value) -> Option<String> {
    if let Some(x) = arg_s(a, "agent") {
        return Some(x.chars().take(64).collect());
    }
    if let Ok(v) = std::env::var("FOXDB_AGENT")
        && !v.trim().is_empty()
    {
        return Some(v.trim().to_string());
    }
    let c = db::open_ro();
    Some(crate::agents::ambient_id(c.as_ref(), &client_name().unwrap_or_else(|| "mcp".into())))
}

/// Longest a `wait` blocks inside one tool call: below Codex's default 60 s tool timeout.
pub const WAIT_MAX_SECS: u64 = 50;

/// Warm search state for this server process (one harness session).
fn warm() -> &'static std::sync::Mutex<crate::search::Warm> {
    static W: std::sync::OnceLock<std::sync::Mutex<crate::search::Warm>> = std::sync::OnceLock::new();
    W.get_or_init(Default::default)
}

/// Short server instructions, sent once in `initialize`. Frozen with the tool list (see the
/// hash test): both sit in every request's cached prefix.
pub const INSTRUCTIONS: &str = "fox-db answers code questions from an index of this repo. \
For callers, impact or tracing, call fox_graph first: target=X rel=callers|impact, or target=A rel=path to=B. \
Where is X, or docs on X: fox_find q=X. \
X's body, or a file's declarations: fox_read target=X. A past decision or handoff: fox_memory op=recall. \
After a signature change, rename or removal, run fox check before stopping; it lists untouched certain callers. \
For a literal string, error message or config value, use Grep. \
Rows end in path:line; pass a row's handle to fox_read or fox_graph.";

/// Protocol versions this server implements, newest first. `initialize` answers with the
/// client's version when it is one of these, else with the newest.
pub const PROTOCOL_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

/// Never add `outputSchema` or return `structuredContent`: Codex replaces a
/// result's text with the structured JSON, losing foxdb's budgeted line format. The three
/// read tools carry `readOnlyHint` so Claude Code may run them in parallel; `fox_memory` writes.
pub fn tools() -> Value {
    let ro = json!({"readOnlyHint": true});
    let budget = json!({"type": "integer", "description": "tokens (500, max 4000)"});
    let cursor = json!({"type": "integer", "description": "K from '+N more · cursor=K'"});
    json!([
        {"name": "fox_find",
         "description": "Where is X? Finds symbols, files and docs. For a literal string, error message or config value, use Grep. Earlier decisions: fox_memory op=recall. ~ = not compiler-resolved (tree-sitter, or Swift changed since the build).",
         "annotations": ro,
         "inputSchema": {"type": "object", "required": ["q"], "properties": {
            "q": {"type": "string"},
            "kind": {"type": "string", "enum": ["any", "symbol", "file", "dir", "doc", "milestone", "memory"]},
            "project": {"type": "string", "description": "name or 'all'"},
            "budget": budget, "cursor": cursor}}},
        {"name": "fox_graph",
         "description": "Who calls X, what breaks if X changes, how does A reach B? Call before grep; tree-sitter, says when a list is complete. path: target (or an entry point) to `to`. Impact without target: git diff. Packet: a question. Ready: can this land? Review: what first? Tests: which to run.",
         "annotations": ro,
         "inputSchema": {"type": "object", "properties": {
            "target": {"type": "string"},
            "rel": {"type": "string", "enum": ["callers", "callees", "refs", "conforms", "subtypes", "extensions", "overrides", "implementors", "impact", "path", "packet", "ready", "review", "tests"]},
            "to": {"type": "string"},
            "depth": {"type": "integer", "description": "default 2"},
            "budget": budget, "cursor": cursor}, "required": ["rel"]}},
        {"name": "fox_read",
         "description": "What does X say? Read a symbol, file range, doc section, note (g:), handoff (h:) or session digest (x:).",
         "annotations": ro,
         "inputSchema": {"type": "object", "required": ["target"], "properties": {
            "target": {"type": "string", "description": "handle, symbol or path"},
            "mode": {"type": "string", "enum": ["outline", "signature", "body", "section", "context", "json"]},
            "lines": {"type": "string", "description": "a-b, for files"},
            "budget": budget, "cursor": cursor}}},
        {"name": "fox_memory",
         "description": "What was decided? Recall notes, milestones and sessions. Get file or error context, save a note or check stale evidence. Use the board for handoffs and packets (text=goal, id=h:). List, dispatch or wait for agents.",
         "inputSchema": {"type": "object", "required": ["op"], "properties": {
            "op": {"type": "string", "enum": ["brief", "recall", "context", "note", "check", "post", "read", "pickup", "take", "packet", "agents", "dispatch", "wait"]},
            "q": {"type": "string", "description": "recall or read filter"},
            "text": {"type": "string", "description": "note/post text, packet goal, dispatch task"},
            "reason": {"type": "string"},
            "scope": {"enum": ["project", "all", "machine"]},
            "source_type": {"enum": ["session", "commit", "file", "web", "issue", "tool"]},
            "source_ref": {"type": "string"},
            "file": {"type": "string", "description": "source file to watch"},
            "error": {"type": "string"},
            "supersedes": {"type": "string", "description": "g: handle it replaces"},
            "kind": {"type": "string", "enum": ["fact", "failed", "question", "finding", "claim", "request", "decision", "report", "packet", "preference", "how-to"]},
            "topic": {"type": "string", "description": "board topic, for post and read"},
            "since": {"type": "string", "description": "'me' for unread or h:"},
            "agent": {"type": "string"},
            "evidence": {"type": "string", "description": "handles or paths"},
            "next": {"type": "string", "description": "packet next steps"},
            "id": {"type": "string", "description": "h: handle; for wait, agent ids or h: (space-separated)"},
            "harness": {"type": "string", "enum": ["codex", "claude"]},
            "writer": {"type": "boolean", "description": "holds the repo writer lease"},
            "reviewer": {"type": "boolean", "description": "reviewer: task only, no brief"},
            "any": {"type": "boolean", "description": "wait for any one"},
            "timeout": {"type": "integer", "description": "wait seconds, max 50"},
            "budget": budget}}}
    ])
}

fn arg_s<'a>(a: &'a Value, k: &str) -> Option<&'a str> {
    a.get(k).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
}
fn arg_n(a: &Value, k: &str) -> Option<usize> {
    a.get(k).and_then(|v| v.as_u64().or_else(|| v.as_str().and_then(|s| s.parse().ok()))).map(|n| n as usize)
}

/// Project for the server's cwd (registering unknown projects, indexing them in the background).
fn current_project(c: Option<&Connection>) -> Option<project::Project> {
    let loc = project::locate_checkout(&std::env::current_dir().ok()?);
    if let Some(c) = c
        && let Ok(Some(p)) = project::find(c, &loc)
    {
        return Some(p);
    }
    if loc.kind == "huge" {
        return None;
    }
    let w = db::open_rw().ok()?;
    let p = project::ensure(&w, &loc).ok()?;
    bg::spawn_background_index(&p, bg::no_global());
    Some(p)
}

/// The project that holds the memory of the server's cwd, registered on first use.
fn memory_project(c: Option<&Connection>) -> Option<project::Project> {
    let loc = project::locate_checkout(&std::env::current_dir().ok()?);
    if loc.linked_root.is_none() {
        return current_project(c);
    }
    match c.and_then(|c| project::memory(c, &loc).ok().flatten()) {
        Some(p) => Some(p),
        None => project::ensure_memory(&db::open_rw().ok()?, &loc).ok(),
    }
}

const INDEXING_HINT: &str = "foxdb is waiting for the first project index; retry or use Grep and Read in the meantime";
const INDEX_WAIT: std::time::Duration = std::time::Duration::from_secs(2);
const INDEX_DEADLINE: std::time::Duration = std::time::Duration::from_secs(20);
/// The first index of a linked worktree goes on after the caller stopped waiting for it.
const WORKTREE_DEADLINE: std::time::Duration = std::time::Duration::from_secs(120);
const INDEX_DEADLINE_EXIT: i32 = 124;

thread_local! {
    static PROCESS_INDEX_WORKER: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn check_auto_root(root: &std::path::Path) -> Result<()> {
    if project::unsafe_auto_root(root) {
        bail!("automatic indexing skips the home directory and filesystem root; run `fox index` from the project");
    }
    Ok(())
}

fn check_checkout_root(loc: &project::Located, p: &project::Project) -> Result<()> {
    if p.root != loc.root {
        bail!("this checkout moved since it was indexed; use Grep and Read in the current checkout");
    }
    Ok(())
}

/// Give a cold project a short head start before sending a retry hint.
fn indexed_project(ro: Option<Connection>) -> Result<(Connection, project::Project)> {
    let cwd = std::env::current_dir()?;
    let loc = project::locate_checkout(&cwd);
    if let Some(c) = ro
        && let Some(p) = crate::fresh::project(&c, &cwd)?.filter(|p| p.indexed_at.is_some())
    {
        return Ok((c, p));
    }
    check_auto_root(&loc.root)?;

    await_index(Some(&loc), cwd.join(db::db_path()))?;
    let c = db::open_ro_without_migration()
        .ok_or_else(|| anyhow::anyhow!("cannot open the project index; run `fox index` from the project"))?;
    let p = project::find(&c, &loc)?.filter(|p| p.indexed_at.is_some()).ok_or_else(|| anyhow::anyhow!(INDEXING_HINT))?;
    check_checkout_root(&loc, &p)?;
    Ok((c, p))
}

fn await_index(loc: Option<&project::Located>, store: std::path::PathBuf) -> Result<()> {
    use std::collections::{HashMap, hash_map::Entry};
    use std::path::PathBuf;
    use std::sync::{Arc, LazyLock, Mutex, mpsc};

    type Key = (Option<PathBuf>, PathBuf);
    type Waiter = Arc<Mutex<mpsc::Receiver<Result<()>>>>;
    static PENDING: LazyLock<Mutex<HashMap<Key, Waiter>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

    let key = (loc.map(|loc| loc.root.clone()), store);
    let waiter = {
        let mut pending = PENDING.lock().unwrap();
        // Workers and their callers hold a reference until they finish with the receiver.
        pending.retain(|other, waiter| other == &key || Arc::strong_count(waiter) > 1);
        match pending.entry(key.clone()) {
            Entry::Occupied(entry) => Arc::clone(entry.get()),
            Entry::Vacant(entry) => {
                let (tx, rx) = mpsc::sync_channel(1);
                let waiter = Arc::new(Mutex::new(rx));
                let active = Arc::clone(&waiter);
                let use_process = PROCESS_INDEX_WORKER.get();
                let checkout = loc.cloned();
                std::thread::Builder::new().name("fox-cold-index".into()).spawn(move || {
                    let result = if use_process { run_index_worker(checkout.is_none()) } else { prepare_store(checkout.as_ref()) };
                    let _ = tx.send(result);
                    drop(active);
                })?;
                entry.insert(Arc::clone(&waiter));
                waiter
            }
        }
    };
    let receiver = waiter.try_lock().map_err(|_| anyhow::anyhow!(INDEXING_HINT))?;
    let result = match receiver.recv_timeout(INDEX_WAIT) {
        Ok(result) => result,
        Err(mpsc::RecvTimeoutError::Timeout) => bail!(INDEXING_HINT),
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            Err(anyhow::anyhow!("automatic indexing stopped; use Grep or Read, or run `fox index` from the project"))
        }
    };
    let mut pending = PENDING.lock().unwrap();
    if pending.get(&key).is_some_and(|current| Arc::ptr_eq(current, &waiter)) {
        pending.remove(&key);
    }
    result
}

/// The project the CLI judges at `cwd`. A linked worktree without an index of its own gets one,
/// inside the limits of first-use indexing.
pub(crate) fn checkout_project(c: &Connection, cwd: &std::path::Path) -> Result<Option<project::Project>> {
    let loc = project::locate_checkout(cwd);
    if loc.linked_root.is_none() {
        return project::find(c, &project::locate(cwd));
    }
    if let Some(p) = project::find(c, &loc)?.filter(|p| p.indexed_at.is_some()) {
        return Ok(Some(p));
    }
    crate::fresh::first_index(&loc.root, WORKTREE_DEADLINE)
        .map_err(|reason| anyhow::anyhow!("this linked worktree has no index of its own: {reason}"))?;
    project::find(c, &loc)
}

fn run_index_worker(migrate_only: bool) -> Result<()> {
    let mut command = std::process::Command::new(std::env::current_exe()?);
    command.arg("_mcp-index");
    if migrate_only {
        command.arg("migrate");
    }
    let output = command.stdout(std::process::Stdio::null()).output()?;
    if output.status.success() {
        return Ok(());
    }
    if output.status.code() == Some(INDEX_DEADLINE_EXIT) {
        bail!("automatic indexing reached its time limit; use Grep and Read, or run `fox index` from the project");
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let message = stderr.trim();
    if message.is_empty() {
        bail!("automatic indexing stopped; use Grep or Read, or run `fox index` from the project");
    }
    bail!("{}", message.strip_prefix("fox: ").unwrap_or(message));
}

/// Private worker entry point. A process deadline also covers blocking file reads and parsers.
#[doc(hidden)]
pub fn index_current_project(mode: Option<&str>) -> Result<()> {
    let loc = project::locate_checkout(&std::env::current_dir()?);
    // Nobody may be left to read why the first index of a worktree failed.
    let worktree = (mode == Some("worktree")).then(|| loc.root.clone());
    let deadline = if worktree.is_some() { WORKTREE_DEADLINE } else { INDEX_DEADLINE };
    let (_done, watchdog) = std::sync::mpsc::channel::<()>();
    let late = worktree.clone();
    std::thread::Builder::new().name("fox-index-deadline".into()).spawn(move || {
        if matches!(watchdog.recv_timeout(deadline), Err(std::sync::mpsc::RecvTimeoutError::Timeout)) {
            if let Some(root) = late {
                crate::fresh::record_failure(&root, "automatic indexing reached its time limit; run `fox index` there");
            }
            std::process::exit(INDEX_DEADLINE_EXIT);
        }
    })?;
    let result = prepare_store((mode != Some("migrate")).then_some(&loc));
    if let (Err(e), Some(root)) = (&result, &worktree) {
        crate::fresh::record_failure(root, &format!("{e:#}"));
    }
    result
}

fn prepare_store(checkout: Option<&project::Located>) -> Result<()> {
    match checkout {
        Some(checkout) => index_checkout(checkout),
        None => db::open_rw().map(drop),
    }
}

fn index_checkout(loc: &project::Located) -> Result<()> {
    check_auto_root(&loc.root)?;
    let mut c = db::open_rw()?;
    let p = project::ensure(&c, loc)?;
    let _lock = bg::lock_index_run(p.id)?;
    let p = project::find(&c, loc)?.expect("registered project");
    check_checkout_root(loc, &p)?;
    if p.indexed_at.is_none() {
        check_auto_root(&p.root)?;
        let beside = loc.linked_root.is_some() && project::main_checkout(&c, loc)?.is_some_and(|main| main.indexed_at.is_some());
        db::KEEP_STATISTICS.store(beside, std::sync::atomic::Ordering::Relaxed);
        crate::inventory::index_auto(&mut c, &p, crate::config::get().index.auto_max_files)?;
    }
    Ok(())
}

/// The registered project for the server's cwd, without registering anything.
fn cwd_project_id() -> Option<i64> {
    let c = db::open_ro_without_migration()?;
    let loc = project::locate_checkout(&std::env::current_dir().ok()?);
    project::find(&c, &loc).ok().flatten().map(|p| p.id)
}

fn named_project(c: &Connection, name: &str) -> Option<project::Project> {
    project::by_name(c, name).ok().flatten()
}

struct NodeRow {
    kind: String,
    name: String,
    path: Option<String>,
    line: i64,
    end_line: i64,
    project: project::Project,
    project_key: Option<String>,
}

fn node_handle_id(h: &str) -> Option<i64> {
    let (pfx, hex) = h.split_once(':')?;
    if pfx.len() != 1 {
        return None;
    }
    i64::from_str_radix(hex, 16).ok()
}

fn node_by_handle(c: &Connection, h: &str) -> Result<Option<NodeRow>> {
    let Some(id) = node_handle_id(h) else { return Ok(None) };
    let node = c
        .query_row(
            "SELECT n.kind, n.name, n.path, COALESCE(n.line,0), COALESCE(n.end_line,0),
                p.id, p.name, p.root, p.kind, p.indexed_at, p.git_common_dir
         FROM node n JOIN project p ON p.id = n.project_id WHERE n.id = ?1",
            [id],
            |r| {
                Ok(NodeRow {
                    kind: r.get(0)?,
                    name: r.get(1)?,
                    path: r.get(2)?,
                    line: r.get(3)?,
                    end_line: r.get(4)?,
                    project: project::Project {
                        id: r.get(5)?,
                        name: r.get(6)?,
                        root: std::path::PathBuf::from(r.get::<_, String>(7)?),
                        kind: r.get(8)?,
                        indexed_at: r.get(9)?,
                    },
                    project_key: r.get(10)?,
                })
            },
        )
        .optional()?;
    if node
        .as_ref()
        .is_some_and(|n| h.as_bytes()[0] != query::handle(&n.kind, id).as_bytes()[0] && !(n.kind == "symbol" && h.starts_with("c:")))
    {
        return Ok(None);
    }
    if let Some(n) = &node
        && n.project.kind == "repo"
        && let Some(key) = n.project_key.as_deref().map(std::path::Path::new)
    {
        let loc = project::locate_checkout(&n.project.root);
        if loc.git_dir.as_deref() != Some(key) && loc.common_dir.as_deref() != Some(key) {
            bail!("this checkout moved since it was indexed; use Grep and Read in the current checkout");
        }
    }
    Ok(node)
}

fn normalize_code_handle(target: &str) -> &str {
    target.strip_prefix('~').filter(|t| t.starts_with("c:")).unwrap_or(target)
}

fn handle_store(ro: Option<Connection>, is_handle: bool) -> Result<Option<Connection>> {
    if ro.is_some() || !is_handle || !db::db_path().exists() {
        return Ok(ro);
    }
    await_index(None, std::env::current_dir()?.join(db::db_path()))?;
    Ok(db::open_ro_without_migration())
}

fn target_project(ro: Option<Connection>, target: &str) -> Result<(Connection, project::Project)> {
    let symbol_handle = (target.starts_with("s:") || target.starts_with("c:")) && node_handle_id(target).is_some();
    let ro = handle_store(ro, symbol_handle)?;
    if let Some(c) = ro {
        if symbol_handle
            && let Some(node) = node_by_handle(&c, target)?
            && node.kind == "symbol"
        {
            return Ok((c, node.project));
        }
        indexed_project(Some(c))
    } else {
        indexed_project(None)
    }
}

fn file_lines(root: &std::path::Path, rel: &str, from: usize, to: usize, a: &Value, header: String) -> Result<String> {
    let Some(text) = crate::guard::read_text(root, rel, 16 << 20, false) else {
        bail!("cannot read {} (denied or binary)", query::one_line(rel))
    };
    let all: Vec<&str> = text.lines().collect();
    let from = from.max(1);
    let to = to.min(all.len()).max(from);
    let mut lines = vec![query::one_line(&format!("{header} {rel}:{from}-{to} of {}", all.len())).into_owned()];
    for (i, l) in all.iter().enumerate().take(to).skip(from - 1) {
        lines.push(format!("{}\t{}", i + 1, query::clip(l, 240)));
    }
    Ok(query::page(&lines, arg_n(a, "cursor").unwrap_or(0), arg_n(a, "budget").unwrap_or(DEFAULT_BUDGET)))
}

fn parse_range(s: &str) -> Option<(usize, usize)> {
    let (a, b) = s.split_once('-').unwrap_or((s, s));
    Some((a.trim().parse().ok()?, b.trim().parse().ok()?))
}

/// An empty answer from a project whose first index is still running says so: the index is
/// filling in the background, so grep is the tool until it finishes.
pub fn while_indexing(p: Option<&project::Project>, out: String) -> String {
    let empty = out.starts_with("no matches for ") || out.starts_with("no symbol matches ");
    if empty && p.is_some_and(|p| p.indexed_at.is_none()) {
        return format!("foxdb is indexing this project now; use Grep and Read until it finishes ({})\n", out.trim_end());
    }
    out
}

/// [`call_tool`], recorded for `fox stats`. A store in a read-only sandbox is read without locks, as
/// the CLI does, for this call only: the server keeps no connection to such a snapshot.
fn call_on_any_store(name: &str, a: &Value) -> Result<String> {
    let call = || -> Result<String> {
        let text = call_tool(name, a)?;
        Ok(if name == "fox_memory" { text } else { crate::savings::account(cwd_project_id(), name, text) })
    };
    if !db::db_path().exists() || db::can_write() {
        return call();
    }
    let read = || {
        db::reset_lockless();
        *warm().lock().unwrap_or_else(|e| e.into_inner()) = Default::default();
        call()
    };
    db::allow_lockless_reads();
    let mut answer = read();
    if db::lockless_changed() {
        answer = read();
        if db::lockless_changed() {
            answer = Err(anyhow::anyhow!("the store changed while it was read; ask again"));
        }
    }
    db::forbid_lockless_reads();
    db::reset_lockless();
    *warm().lock().unwrap_or_else(|e| e.into_inner()) = Default::default();
    answer
}

pub fn call_tool(name: &str, a: &Value) -> Result<String> {
    use crate::fresh;
    let target = arg_s(a, "target").unwrap_or("");
    let asks_code = match name {
        "fox_find" => arg_s(a, "project").is_none(),
        "fox_graph" => !matches!(arg_s(a, "rel"), Some("ready" | "review" | "tests")),
        "fox_read" => !["g:", "h:", "x:"].iter().any(|kind| target.starts_with(kind)),
        _ => false,
    };
    if !asks_code {
        let result = answer(name, a);
        if matches!(name, "fox_find" | "fox_graph" | "fox_read")
            && let Ok(cwd) = std::env::current_dir()
        {
            return query_attach_hint(&cwd, result, None);
        }
        return result;
    }
    let cwd = std::env::current_dir()?;
    let (current, note) = fresh::prepare_for(&cwd, target, fresh::FIRST_WAIT, fresh::CHANGED_WAIT);
    let mut a = a.clone();
    if let Some(current) = current {
        a["target"] = current.into();
    }
    let result = match (answer(name, &a), &note) {
        (Err(error), Some(note)) => Err(anyhow::anyhow!("{error:#}\n{note}")),
        (result, _) => result,
    };
    query_attach_hint(&cwd, result, note)
}

fn query_attach_hint(cwd: &std::path::Path, result: Result<String>, note: Option<String>) -> Result<String> {
    static SHOWN: AtomicBool = AtomicBool::new(false);
    let hint = (!SHOWN.load(Ordering::Relaxed)).then(|| project::ready_attach_hint(cwd)).flatten();
    if hint.is_some() {
        SHOWN.store(true, Ordering::Relaxed);
    }
    match (result, hint) {
        (Ok(text), Some(hint)) => Ok(format!("{hint}\n{}", crate::fresh::with_note(text, note))),
        (Ok(text), None) => Ok(crate::fresh::with_note(text, note)),
        (Err(error), Some(hint)) => bail!("{error:#}\n{hint}"),
        (Err(error), None) => Err(error),
    }
}

fn answer(name: &str, a: &Value) -> Result<String> {
    let budget = arg_n(a, "budget").unwrap_or(DEFAULT_BUDGET);
    let cursor = arg_n(a, "cursor").unwrap_or(0);
    let ro = match name {
        "fox_graph" | "fox_read" => db::open_ro_without_migration(),
        "fox_find" if arg_s(a, "project").is_none() => db::open_ro_without_migration(),
        _ => db::open_ro_checked()?,
    };
    match name {
        "fox_find" => {
            let q = arg_s(a, "q").ok_or_else(|| anyhow::anyhow!("q is required"))?;
            let (c, cur) = if let Some(name) = arg_s(a, "project") {
                let c = match ro {
                    Some(c) => c,
                    None => db::open_rw()?,
                };
                let cur = if name == "all" { None } else { named_project(&c, name) };
                (c, cur)
            } else {
                let (c, p) = indexed_project(ro)?;
                (c, Some(p))
            };
            let all = arg_s(a, "project") == Some("all") || cur.is_none();
            let o = query::FindOpts { kind: arg_s(a, "kind").unwrap_or("any"), all, budget, limit: FIND_ROWS, offset: cursor };
            let mut w = warm().lock().unwrap_or_else(|e| e.into_inner());
            let loc = project::locate_checkout(&std::env::current_dir()?);
            let viewer = project::memory(&c, &loc).ok().flatten();
            Ok(while_indexing(cur.as_ref(), crate::search::find_warm_for(&mut w, &c, cur.as_ref(), q, &o, viewer.as_ref())?))
        }
        "fox_graph" => {
            let rel = arg_s(a, "rel").unwrap_or("callers");
            let target = arg_s(a, "target").unwrap_or("");
            if rel == "packet" {
                let (c, p) = indexed_project(ro)?;
                let b = arg_n(a, "budget").unwrap_or(crate::qpacket::DEFAULT_BUDGET).min(4000);
                return Ok(while_indexing(Some(&p), crate::qpacket::run(&c, &p, target, b)?));
            }
            if rel == "ready" {
                let verdict = crate::ready::render(&crate::ready::run(&std::env::current_dir()?, None)?);
                return Ok(verdict + READY_AGAIN);
            }
            if rel == "review" {
                let review = crate::review::run(&std::env::current_dir()?, None)?;
                return Ok(crate::review::render(&review, (budget / 40).max(5)));
            }
            if rel == "tests" {
                return crate::test_run::listed(&std::env::current_dir()?, normalize_code_handle(target), (budget / 50).max(4));
            }
            let target = normalize_code_handle(target);
            let (c, p) = target_project(ro, target)?;
            if rel == "path" {
                let to = arg_s(a, "to").map(normalize_code_handle);
                return Ok(while_indexing(Some(&p), crate::tscode::callpath::run(&c, &p, target, to, budget)?));
            }
            let o = code::CodeOpts { rel, depth: arg_n(a, "depth").unwrap_or(2), budget, cursor, fallback: false };
            Ok(while_indexing(Some(&p), code::run(&c, &p, target, &o)?))
        }
        // No "already sent" references here: this one process serves the session and all its
        // subagents, and outlives compactions, so it cannot know what a caller still holds.
        "fox_read" => read_tool(ro, a, budget, cursor),
        "fox_memory" => memory_tool(ro, a, budget, cursor),
        n => bail!("unknown tool {n}"),
    }
}

fn read_tool(ro: Option<Connection>, a: &Value, budget: usize, cursor: usize) -> Result<String> {
    {
        {
            let t = normalize_code_handle(arg_s(a, "target").ok_or_else(|| anyhow::anyhow!("target is required"))?);
            let handoff = crate::handoff::parse_handle(t);
            let session = t.strip_prefix("x:").and_then(|h| i64::from_str_radix(h, 16).ok());
            if crate::memory::empty_session() && (t.starts_with("g:") || handoff.is_some() || session.is_some()) {
                return Ok(String::new());
            }
            let ro = handle_store(ro, handoff.is_some() || node_handle_id(t).is_some())?;
            if ro.is_none() && (handoff.is_some() || session.is_some()) {
                bail!(db::why_no_store());
            }
            let (c, current) = match ro {
                Some(c) => (c, None),
                None => {
                    let (c, p) = indexed_project(None)?;
                    (c, Some(p))
                }
            };
            let mode = arg_s(a, "mode").unwrap_or("");
            let range = arg_s(a, "lines").and_then(parse_range);
            if handoff.is_some() || session.is_some() {
                let loc = project::locate_checkout(&std::env::current_dir()?);
                let viewer = project::memory(&c, &loc)?;
                if let Some(id) = handoff {
                    crate::handoff::require_access(&c, id, viewer.as_ref())?;
                    return crate::handoff::show(&c, id);
                }
                if let Some(id) = session
                    && let Ok((pid, name, path, meta)) =
                        c.query_row("SELECT project_id, name, path, meta FROM node WHERE id = ?1 AND kind = 'session'", [id], |r| {
                            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?))
                        })
                    && crate::handoff::allowed_project(&c, viewer.as_ref(), pid)
                {
                    return Ok(crate::sessions::render_digest(&name, &path, &meta));
                }
                return Ok(String::new());
            }
            if let Some(n) = node_by_handle(&c, t)?
                && !t.starts_with("s:")
                && !t.starts_with("c:")
            {
                let rel = n.path.clone().unwrap_or_default();
                let note = match n.kind.as_str() {
                    "file" if range.is_none() => crate::notes::read(&c, &n.project, &rel, mode, budget, cursor),
                    "doc_section" if mode == "context" => {
                        crate::notes::read_section(&c, &n.project, &rel, n.line as usize, mode, budget, cursor)
                    }
                    _ => None,
                };
                if let Some(r) = note {
                    return r;
                }
                return match n.kind.as_str() {
                    "doc_section" | "milestone" => {
                        let to = if n.end_line > 0 { n.end_line } else { n.line + 80 };
                        let (f, e) = range.unwrap_or((n.line as usize, to as usize));
                        file_lines(&n.project.root, &rel, f, e, a, format!("§ {}", n.name))
                    }
                    "file" if mode == "outline" || mode.is_empty() && range.is_none() => {
                        let o = code::CodeOpts { rel: "outline", depth: 1, budget, cursor, fallback: false };
                        code::run(&c, &n.project, &rel, &o)
                    }
                    "file" => {
                        let (f, e) = range.unwrap_or((1, 120));
                        file_lines(&n.project.root, &rel, f, e, a, "file".into())
                    }
                    "memory" => {
                        let id = node_handle_id(t).expect("resolved handle");
                        let cwd = std::env::current_dir()?;
                        if !crate::memory::can_read(&c, id, &cwd)? {
                            return Ok(String::new());
                        }
                        let (f, e) = range.unwrap_or((1, 60));
                        if let Some(text) = crate::memory::read(&c, id, &cwd, budget, cursor, mode == "json")? {
                            Ok(text)
                        } else if rel.starts_with("~note") {
                            Ok(format!("{}\n", n.name))
                        } else {
                            let home = crate::inventory::claude_projects_root();
                            let home = home.canonicalize().unwrap_or(home);
                            let text = file_lines(&home, &rel, f, e, a, "memory".into())?;
                            Ok(format!("{}\n{}\n", crate::memory::HEADING, crate::memory::quote(&text)))
                        }
                    }
                    k => Ok(format!("{}\n", query::one_line(&format!("{t}: {k} {} {}:{}", n.name, rel, n.line)))),
                };
            }
            let (c, p) = match current {
                Some(p) => (c, p),
                None => target_project(Some(c), t)?,
            };
            if range.is_none()
                && let Some(r) = crate::notes::read(&c, &p, t, mode, budget, cursor)
            {
                return r;
            }
            if crate::guard::is_source_file(&p.root, t)
                && !mode.eq("outline")
                && let Some((f, e)) = range
            {
                return file_lines(&p.root, t, f, e, a, "file".into());
            }
            // No mode: a path's declarations, a symbol's body.
            let is_path = t.contains('/') && crate::lang::for_path(t).is_some() || crate::guard::is_source_file(&p.root, t);
            let rel = match mode {
                "" if is_path => "outline",
                "" => "src",
                "outline" => "outline",
                "body" | "signature" => "src",
                "section" => "src",
                "context" => "callers",
                m => bail!("unknown mode {m:?}"),
            };
            let o = code::CodeOpts {
                rel,
                depth: 1,
                budget: if mode == "signature" {
                    64
                } else if mode == "context" {
                    budget.min(400)
                } else {
                    budget
                },
                cursor,
                fallback: false,
            };
            let mut out = code::run(&c, &p, t, &o)?;
            if mode == "signature" {
                out = out.lines().take(3).collect::<Vec<_>>().join("\n") + "\n";
            }
            if mode == "context" {
                let o2 = code::CodeOpts { rel: "src", depth: 1, budget: 160, cursor: 0, fallback: false };
                let head = code::run(&c, &p, t, &o2).unwrap_or_default();
                let head: Vec<&str> = head.lines().take(8).collect();
                out = format!("{}\n{}", head.join("\n"), out);
            }
            Ok(out)
        }
    }
}

fn memory_tool(ro: Option<Connection>, a: &Value, budget: usize, cursor: usize) -> Result<String> {
    {
        let op = arg_s(a, "op").unwrap_or("brief");
        if crate::memory::empty_session() && matches!(op, "brief" | "recall" | "context" | "check" | "read" | "pickup" | "take" | "packet")
        {
            return Ok(String::new());
        }
        match op {
            "brief" => {
                let Some(c) = ro else { return Ok(format!("foxdb: {}\n", db::why_no_store())) };
                let loc = project::locate_checkout(&std::env::current_dir()?);
                let Some(p) = project::briefed(&c, &loc)? else {
                    if crate::memory::showing(crate::config::get(), &c, None)
                        && let Some(hint) = project::attach_hint(&c, &loc.main(), None)?
                    {
                        return Ok(format!("{hint}\n"));
                    }
                    return Ok("foxdb: project not indexed yet\n".into());
                };
                query::brief(
                    &c,
                    &p,
                    loc.git_dir.as_deref().and_then(project::branch).as_deref(),
                    budget.clamp(64, crate::hook::FULL_BRIEF_TOKENS),
                )
            }
            "recall" => {
                let q = arg_s(a, "q").ok_or_else(|| anyhow::anyhow!("q is required for recall"))?;
                let Some(c) = ro else { bail!(db::why_no_store()) };
                let viewer = memory_project(Some(&c));
                let cur = crate::fresh::project(&c, &std::env::current_dir()?)?.or_else(|| viewer.clone());
                let o = query::FindOpts { kind: "recall", all: false, budget, limit: FIND_ROWS, offset: cursor };
                let mut w = warm().lock().unwrap_or_else(|e| e.into_inner());
                crate::search::find_warm_for(&mut w, &c, cur.as_ref(), q, &o, viewer.as_ref())
            }
            "context" => {
                let Some(c) = ro else { return Ok(String::new()) };
                let loc = project::locate_checkout(&std::env::current_dir()?);
                let Some(p) = project::memory(&c, &loc)? else { return Ok(String::new()) };
                crate::memory::relevant(&c, &p, &loc.root, arg_s(a, "file"), arg_s(a, "error"))
            }
            "check" => {
                let Some(c) = ro else { bail!(db::why_no_store()) };
                let Some(p) = memory_project(Some(&c)) else { bail!("not in a project") };
                let loc = project::locate_checkout(&std::env::current_dir()?);
                if !crate::memory::showing(crate::config::get(), &c, Some(&p)) {
                    return Ok(String::new());
                }
                let changed = crate::memory::changed(&c, &p, &loc.root)?;
                let legacy = crate::memcheck::render_capped(
                    &crate::memcheck::check(&c, &crate::fresh::project(&c, &loc.root)?.unwrap_or_else(|| p.clone()))?,
                    budget * 4,
                );
                Ok(crate::hook::cap_lines(&format!("{changed}{legacy}"), budget * 4))
            }
            "note" => {
                let draft: crate::memory::Draft = serde_json::from_value(a.clone()).context("invalid memory note")?;
                let w = db::open_rw()?;
                let Some(p) = memory_project(Some(&w)) else { bail!("not in a project") };
                let loc = project::locate_checkout(&std::env::current_dir()?);
                if let Some(args) = a.as_object()
                    && args.keys().all(|key| matches!(key.as_str(), "op" | "text" | "budget"))
                {
                    crate::redact::check_private(&draft.text)?;
                    let text = draft.text;
                    let text: String = text.chars().take(2000).collect();
                    let saved = save_note_with_capture(&w, p.id, &text, Some(&p))?;
                    return Ok(saved_note(saved.id, &text) + &saved.notice());
                }
                let client = client_name().unwrap_or_else(|| "mcp".into());
                let author = arg_s(a, "agent").unwrap_or(&client);
                let session = agent_id(&Value::Null);
                let len = draft.text.chars().count();
                let saved = crate::memory::save(&w, &p, &loc.root, draft, author, session.as_deref(), false)?;
                project::record_note_checkout(&w, saved.id, &loc)?;
                let suffix = if crate::memory::is_proposal(&w, saved.id)? { "; proposal" } else { "" };
                Ok(format!("saved {} ({len} chars{suffix})\n{}", query::handle("memory", saved.id), saved.notice()))
            }
            "post" => {
                let text = arg_s(a, "text").ok_or_else(|| anyhow::anyhow!("text is required for post"))?;
                let w = db::open_rw()?;
                let Some(p) = memory_project(None) else { bail!("not in a project") };
                let client = client_name();
                // Unnamed while subagents share this identity: tagged, so the session's own
                // `since=me` reads (which skip its posts) still show it.
                let who = match shared_identity(a) {
                    Some(id) => Some(format!("{id}/unnamed")),
                    None => agent_id(a),
                };
                let sess = std::env::var("FOXDB_SESSION").ok();
                let kind = arg_s(a, "kind").unwrap_or("finding");
                let id = crate::handoff::post(
                    &w,
                    &crate::handoff::Post {
                        project_id: p.id,
                        kind,
                        text,
                        title: arg_s(a, "title"),
                        evidence: arg_s(a, "evidence"),
                        scope: arg_s(a, "scope"),
                        harness: client.as_deref(),
                        agent: who.as_deref(),
                        topic: arg_s(a, "topic"),
                        session: sess.as_deref(),
                        ..Default::default()
                    },
                )?;
                let clipped = crate::handoff::SWARM_KINDS.contains(&kind) && text.chars().count() > crate::handoff::ENTRY_MAX;
                Ok(if clipped {
                    format!(
                        "posted {} (clipped to {} chars: attach handles, not content)\n",
                        crate::handoff::handle(id),
                        crate::handoff::ENTRY_MAX
                    )
                } else {
                    format!("posted {}\n", crate::handoff::handle(id))
                })
            }
            "read" => {
                let Some(c) = ro else { bail!(db::why_no_store()) };
                let Some(p) = memory_project(Some(&c)) else { bail!("not in a project") };
                if !crate::memory::showing(crate::config::get(), &c, Some(&p)) {
                    return Ok(String::new());
                }
                match arg_s(a, "since") {
                    Some(s) => {
                        let w = db::open_rw()?;
                        let me = agent_id(a).unwrap_or_else(|| "agent".into());
                        let since = match crate::handoff::parse_handle(s) {
                            Some(n) => crate::handoff::Since::After(n),
                            // A cursor shared with live subagents would move for all of them.
                            None if shared_identity(a).is_some() => bail!("{SHARED_READ_HINT}"),
                            None => crate::handoff::Since::Auto(&me),
                        };
                        crate::handoff::read_since(&w, p.id, since, arg_s(a, "kind"), arg_s(a, "topic"), budget)
                    }
                    None => crate::handoff::read(&c, p.id, arg_s(a, "kind"), arg_s(a, "q"), budget, cursor),
                }
            }
            "pickup" | "take" => {
                let id = arg_s(a, "id").and_then(crate::handoff::parse_handle).ok_or_else(|| anyhow::anyhow!("id (h:...) is required"))?;
                let w = db::open_rw()?;
                let by = agent_id(a).unwrap_or_else(|| "agent".into());
                let lease = (op == "take").then_some(TAKE_LEASE_SECS);
                let viewer = project::memory(&w, &project::locate_checkout(&std::env::current_dir()?))?;
                crate::handoff::require_access(&w, id, viewer.as_ref())?;
                crate::handoff::take(&w, id, &by, lease)
            }
            "packet" => {
                if let Some(id) = arg_s(a, "id").and_then(crate::handoff::parse_handle) {
                    let Some(c) = ro else { bail!(db::why_no_store()) };
                    let viewer = project::memory(&c, &project::locate_checkout(&std::env::current_dir()?))?;
                    crate::handoff::require_access(&c, id, viewer.as_ref())?;
                    return crate::packet::render(&c, id, crate::packet::cap_for(harness_of_client().as_deref(), arg_n(a, "budget")));
                }
                let w = db::open_rw()?;
                let Some(p) = memory_project(Some(&w)) else { bail!("not in a project") };
                let who = agent_id(a);
                let hc = harness_of_client();
                let spec = crate::packet::Spec {
                    goal: arg_s(a, "text"),
                    next: arg_s(a, "next").into_iter().collect(),
                    agent: who.as_deref(),
                    harness: hc.as_deref(),
                    parent: arg_s(a, "parent").and_then(crate::handoff::parse_handle),
                    ..Default::default()
                };
                let id = crate::packet::create(&w, &p, &spec)?;
                let n = crate::packet::render(&w, id, usize::MAX)?.len().div_ceil(4);
                Ok(format!("packet {} (~{n} tokens)\n", crate::handoff::handle(id)))
            }
            "agents" => {
                let w = db::open_rw()?;
                crate::agents::refresh(&w)?;
                let out = crate::agents::list(&w, true, false)?;
                let lines: Vec<String> = out.lines().map(String::from).collect();
                Ok(query::page(&lines, cursor, budget))
            }
            "dispatch" => {
                let task = arg_s(a, "text").ok_or_else(|| anyhow::anyhow!("text (the task, or h:) is required"))?;
                let cwd = std::env::current_dir()?;
                let me = agent_id(a);
                let started = crate::orch::dispatch(&crate::orch::Dispatch {
                    harness: arg_s(a, "harness").unwrap_or("codex"),
                    task,
                    repo: &cwd,
                    writer: a.get("writer").and_then(Value::as_bool).unwrap_or(false),
                    label: arg_s(a, "label"),
                    model: arg_s(a, "model"),
                    effort: None,
                    packet: arg_s(a, "packet"),
                    parent: me.as_deref(),
                    reviewer: a.get("reviewer").and_then(Value::as_bool).unwrap_or(false),
                })?;
                // This server lives on; reap the supervisor when it exits.
                let mut child = started.child;
                std::thread::spawn(move || {
                    let _ = child.wait();
                });
                Ok(started.line + "\n")
            }
            "wait" => {
                let ids: Vec<String> = arg_s(a, "id").unwrap_or("").split([' ', ',']).filter(|s| !s.is_empty()).map(String::from).collect();
                let secs = a.get("timeout").and_then(Value::as_u64).unwrap_or(45).min(WAIT_MAX_SECS);
                let any = a.get("any").and_then(Value::as_bool).unwrap_or(false);
                let r = crate::orch::wait(&ids, any, std::time::Duration::from_secs(secs))?;
                let (met, out) = (r.met, r.text);
                if met {
                    Ok(out)
                } else {
                    Ok(format!(
                        "{out}still running: call op=wait again, or run `fox wait {}` as a background shell command\n",
                        ids.join(" ")
                    ))
                }
            }
            o => bail!("unknown op {o:?}"),
        }
    }
}

/// Lease on a handoff taken through MCP; the taker renews by taking again.
pub const TAKE_LEASE_SECS: i64 = 1800;

/// "claude" or "codex" for the connected client, for render caps.
fn harness_of_client() -> Option<String> {
    let n = client_name()?.to_ascii_lowercase();
    if n.contains("codex") {
        Some("codex".into())
    } else if n.contains("claude") {
        Some("claude".into())
    } else {
        None
    }
}

fn saved_note(id: i64, text: &str) -> String {
    format!("saved {} ({} chars)\n", query::handle("memory", id), text.chars().count())
}

pub fn save_note(w: &Connection, pid: i64, text: &str) -> Result<i64> {
    Ok(save_note_with_capture(w, pid, text, None)?.id)
}

fn save_note_with_capture(w: &Connection, pid: i64, text: &str, project: Option<&project::Project>) -> Result<crate::memory::Saved> {
    let now = db::now();
    let date = crate::mcp::ymd(now);
    let title: String = text.lines().next().unwrap_or("").chars().take(70).collect();
    let key = format!("note:{pid}:{}", crate::tsindex::content_hash(text.as_bytes()));
    let tx = rusqlite::Transaction::new_unchecked(w, rusqlite::TransactionBehavior::Immediate)?;
    if let Some(project) = project {
        crate::memory::check_capture(&tx, project)?;
    }
    let mut meta = json!({"text": text, "ts": now, "person": false});
    if let Some(at) = crate::memory::last_if_clock_went_back(&tx, pid, now)? {
        meta["used_at"] = at.into();
    }
    let meta = meta.to_string();
    if let Some(id) = tx.query_row("SELECT id FROM node WHERE key = ?1", [&key], |r| r.get(0)).optional()? {
        // Saying it again confirms it, and takes it back from the archive.
        tx.execute("UPDATE node SET meta = ?2 WHERE id = ?1", params![id, meta])?;
        let archived = crate::memory::archive_old_notes(&tx, pid, Some(id))?;
        db::bump_generation(&tx)?;
        tx.commit()?;
        return Ok(crate::memory::Saved { id, archived });
    }
    tx.execute(
        "INSERT INTO node(project_id, kind, key, name, path, line, tier, source, meta, updated_at) VALUES (?1,'memory',?2,?3,?4,1,2,'note',?5,?6)",
        params![pid, key, title, format!("~note/{date}"), meta, now],
    )?;
    let id = tx.last_insert_rowid();
    tx.execute(
        "INSERT INTO fts_node(rowid, name, sig, path, body) VALUES (?1,?2,'note',?3,?4)",
        params![id, crate::inventory::split_ident(&title), format!("~note/{date}"), text],
    )?;
    tx.execute("INSERT INTO fts_trigram(rowid, path, name) VALUES (?1,?2,?3)", params![id, format!("~note/{date}"), title])?;
    crate::memsync::born(&tx, id)?;
    let archived = crate::memory::archive_old_notes(&tx, pid, Some(id))?;
    db::bump_generation(&tx)?;
    tx.commit()?;
    db::checkpoint_save(w);
    Ok(crate::memory::Saved { id, archived })
}

pub fn ymd(ts: i64) -> String {
    let days = ts.div_euclid(86400);
    // civil-from-days (Howard Hinnant)
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    format!("{:04}-{:02}-{:02}", if m <= 2 { y + 1 } else { y }, m, d)
}

/// Handle one JSON-RPC message; None for notifications.
pub fn handle(msg: &Value) -> Option<Value> {
    let method = msg.get("method")?.as_str()?;
    let id = msg.get("id").cloned();
    let reply = |result: Value| id.clone().map(|id| json!({"jsonrpc": "2.0", "id": id, "result": result}));
    let err = |code: i64, m: &str| id.clone().map(|id| json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": m}}));
    match method {
        "initialize" => {
            let asked = msg["params"]["protocolVersion"].as_str().unwrap_or("");
            let v = PROTOCOL_VERSIONS.iter().find(|p| **p == asked).unwrap_or(&PROTOCOL_VERSIONS[0]);
            if let Some(n) = msg["params"]["clientInfo"]["name"].as_str() {
                let _ = CLIENT.set(n.chars().take(40).collect());
            }
            reply(
                json!({"protocolVersion": v, "capabilities": {"tools": {}}, "serverInfo": {"name": "foxdb", "version": env!("CARGO_PKG_VERSION")}, "instructions": INSTRUCTIONS}),
            )
        }
        "ping" => reply(json!({})),
        "tools/list" => reply(json!({"tools": tools()})),
        "tools/call" => {
            let name = msg["params"]["name"].as_str().unwrap_or("");
            let args = msg["params"].get("arguments").cloned().unwrap_or(json!({}));
            let (text, is_err) = match std::panic::catch_unwind(|| call_on_any_store(name, &args)) {
                Ok(Ok(t)) => (t, false),
                Ok(Err(e)) => (format!("fox: {e:#}"), true),
                Err(_) => ("fox: internal error".to_string(), true),
            };
            let text = query::strip_controls(&text);
            // Text only, never `structuredContent` (see `tools`).
            reply(json!({"content": [{"type": "text", "text": text}], "isError": is_err}))
        }
        m if m.starts_with("notifications/") => None,
        _ => err(-32601, "method not found"),
    }
}

/// Serve from the fox executable, which can launch a dedicated indexing subprocess.
#[doc(hidden)]
pub fn serve_cli() -> Result<()> {
    let previous = PROCESS_INDEX_WORKER.replace(true);
    let result = serve();
    PROCESS_INDEX_WORKER.set(previous);
    result
}

pub fn serve() -> Result<()> {
    let stdin = std::io::stdin();
    let mut out = std::io::stdout().lock();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<Value>(&line) else {
            writeln!(out, "{}", json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": "parse error"}}))?;
            out.flush()?;
            continue;
        };
        if let Some(r) = handle(&msg) {
            writeln!(out, "{r}")?;
            out.flush()?;
        }
    }
    let _ = codanna::available;
    Ok(())
}
