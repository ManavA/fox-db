//! `fox hook <event>`: Claude Code / Codex command hooks. Input is the hook's JSON on stdin; output
//! is the `hookSpecificOutput` JSON form, nothing, or (PreCompact, Claude Code) plain-text
//! instructions for the compaction summariser. Hooks fail open: any error prints nothing.
//!
//! Everything a hook injects is a deterministic function of the index (no clocks, no relative
//! ages), so siblings and resumed sessions share the prompt-cache prefix.

use crate::{db, project, query};
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Which harness reads the output; each caps hook context differently.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Harness {
    /// Claude Code: `additionalContext` over 10,000 characters is spilled to a file.
    Claude,
    /// Codex: hook output over 2,500 tokens is spilled; we estimate 4 chars per token with margin.
    Codex,
    /// DeepSeek Harness, through its bridge for Claude Code hooks. It documents no context cap.
    Dsh,
    OpenCode,
    Antigravity,
}

impl Harness {
    pub fn parse(s: &str) -> Harness {
        match s.to_ascii_lowercase().as_str() {
            "codex" => Harness::Codex,
            "dsh" | "deepseek" => Harness::Dsh,
            "opencode" => Harness::OpenCode,
            "antigravity" | "agy" => Harness::Antigravity,
            _ => Harness::Claude,
        }
    }
    pub fn cap_chars(self) -> usize {
        match self {
            Harness::Claude | Harness::Dsh | Harness::OpenCode | Harness::Antigravity => 9_500,
            Harness::Codex => 2_200 * 4,
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            Harness::Claude => "claude",
            Harness::Codex => "codex",
            Harness::Dsh => "deepseek",
            Harness::OpenCode => "opencode",
            Harness::Antigravity => "antigravity",
        }
    }
}

/// Clip to at most `cap` chars on a line boundary.
pub fn cap_lines(s: &str, cap: usize) -> String {
    if s.chars().count() <= cap {
        return s.to_string();
    }
    let mut out = String::new();
    let mut n = 0;
    for l in s.lines() {
        let k = l.chars().count() + 1;
        if n + k > cap {
            break;
        }
        out.push_str(l);
        out.push('\n');
        n += k;
    }
    out
}

/// Token budget of the SessionStart brief (`context-budget.json`).
pub const SESSION_BRIEF_TOKENS: usize = 400;
/// Token budget of the SubagentStart brief (`context-budget.json`).
pub const SUBAGENT_BRIEF_TOKENS: usize = 250;
/// The most `fox_memory op=brief` returns: well above both hook budgets, so the call the cut
/// marker names gives back the lines the hook cut.
pub const FULL_BRIEF_TOKENS: usize = 2_000;

/// The last line of a brief that was cut: says so, and the call that returns the rest
/// (`budget` is [`FULL_BRIEF_TOKENS`]).
pub const CUT_MARK: &str = "(brief cut short; fox_memory op=brief budget=2000)";

/// Like [`cap_lines`], but a cut text ends with a `+N lines` [`CUT_MARK`] line, still within `cap`.
pub fn cap_marked(s: &str, cap: usize) -> String {
    if s.chars().count() <= cap {
        return s.to_string();
    }
    let total = s.lines().count();
    let room = cap.saturating_sub(CUT_MARK.chars().count() + 16);
    let kept = cap_lines(s, room);
    let n = total - kept.lines().count();
    format!("{kept}+{n} lines {CUT_MARK}\n")
}

/// The session brief for `harness`, never over its cap whatever `budget` (tokens) asks for.
pub fn brief_for(c: &Connection, p: &project::Project, branch: Option<&str>, h: Harness, budget: usize) -> Result<String> {
    let budget = budget.min(h.cap_chars() / 4);
    Ok(cap_marked(&query::brief(c, p, branch, budget)?, h.cap_chars()))
}

fn cwd_of(input: &Value) -> PathBuf {
    input["cwd"]
        .as_str()
        .filter(|cwd| !cwd.is_empty())
        .or_else(|| input["workspacePaths"].as_array()?.iter().filter_map(Value::as_str).find(|path| !path.is_empty()))
        .map(PathBuf::from)
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."))
}

pub(crate) fn context(event: &str, text: String) -> String {
    if text.trim().is_empty() {
        return String::new();
    }
    json!({"hookSpecificOutput": {"hookEventName": event, "additionalContext": text}}).to_string()
}

/// What a session start says when its time is up before the brief is there. The first read of a
/// large store that is not in memory yet can take longer than the deadline.
static SHORT_BRIEF: std::sync::OnceLock<String> = std::sync::OnceLock::new();

fn line_survived(full: &str, capped: &str, end: usize) -> bool {
    capped.get(..=end).is_some_and(|prefix| full.get(..=end) == Some(prefix))
}

/// The hook's answer when it ran out of time.
pub fn out_of_time() -> Option<&'static str> {
    SHORT_BRIEF.get().map(String::as_str)
}

fn session_start(cfg: &crate::config::Config, input: &Value, h: Harness, memory_only: bool) -> Result<String> {
    if h == Harness::Antigravity {
        // This startup hook exposes only a system-message channel.
        return Ok(String::new());
    }
    let loc = project::locate_checkout(&cwd_of(input));
    let Some(c) = db::open_ro_ready_wait(Duration::from_millis(500)) else { return Ok(String::new()) };
    if reviewer_env(&c) || skip_memory_agent(cfg, input) {
        return Ok(String::new());
    }
    let Some((p, m)) = db_project_at(&c, &loc)? else {
        let hint = if crate::memory::showing(cfg, &c, None) { project::attach_hint(&c, &loc.main(), None)? } else { None };
        return Ok(hint.map_or_else(String::new, |text| context("SessionStart", cap_marked(&text, h.cap_chars()))));
    };
    let branch = loc.git_dir.as_deref().and_then(project::branch);
    if !memory_only {
        let short = format!("foxdb \u{b7} {}\n{}\n", query::one_line(&p.name), query::BRIEF_TOOLS_LINE);
        SHORT_BRIEF.get_or_init(|| context("SessionStart", short));
    }
    let mut marks = (memory_only && crate::stale_notes::enabled()).then(Vec::new);
    let mut text = if memory_only {
        let notes = crate::memory::brief_with(cfg, &c, &m, &m.root)?;
        let hint = if crate::memory::showing(cfg, &c, Some(&m)) { project::attach_hint(&c, &loc.main(), Some(m.id))? } else { None };
        let mut text = hint.map_or_else(String::new, |line| format!("{line}\n"));
        if !notes.is_empty() {
            text.push_str(crate::memory::HEADING);
            text.push('\n');
            for (id, line) in notes {
                text.push_str(&line);
                if let Some(marks) = marks.as_mut() {
                    marks.push((text.len(), id));
                }
                text.push('\n');
            }
        }
        text
    } else {
        let room = SESSION_BRIEF_TOKENS.min(h.cap_chars() / 4);
        cap_marked(&query::brief_with(cfg, &c, &p, branch.as_deref(), room)?, h.cap_chars())
    };
    // After a compaction, point at the packet PreCompact saved for this session.
    if crate::memory::showing(cfg, &c, Some(&m)) && input["source"] == "compact"
        && let Some(owner) = owner_of(input)
        && let Ok(id) = c.query_row(
            "SELECT id FROM handoff WHERE project_id = ?1 AND kind = 'packet' AND scope = 'compact' AND agent = ?2 ORDER BY id DESC LIMIT 1",
            rusqlite::params![m.id, owner],
            |r| r.get::<_, i64>(0),
        )
    {
        let hs = crate::handoff::handle(id);
        let full = format!("{text}pre-compact packet {hs} (fox_read target={hs})\n");
        text = cap_marked(&full, h.cap_chars());
        if let Some(marks) = marks.as_mut() {
            marks.retain(|(end, _)| line_survived(&full, &text, *end));
        }
    }
    if let Some(marks) = marks {
        text = query::annotate_notes(&c, text, h.cap_chars(), marks);
    }
    Ok(context("SessionStart", text))
}

/// Is this hook running for a registered reviewer (`FOXDB_AGENT` with role `reviewer`)?
fn reviewer_env(c: &Connection) -> bool {
    crate::memory::empty_session()
        || std::env::var("FOXDB_AGENT")
            .ok()
            .filter(|s| !s.is_empty())
            .and_then(|id| crate::agents::get(c, &id))
            .is_some_and(|a| a.role.as_deref() == Some("reviewer"))
}

/// Who a session hook speaks for: a dispatched worker's `FOXDB_AGENT`, else the session id.
fn owner_of(input: &Value) -> Option<String> {
    std::env::var("FOXDB_AGENT")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| input["session_id"].as_str().filter(|s| !s.is_empty()).map(String::from))
}

/// What `fox hook pre-compact --harness claude` prints. Claude Code hands PreCompact stdout to
/// the compaction summariser as instructions (not context): keep the working set and the packet
/// `handle` the hook just saved. A function of the handle only.
pub fn compact_instructions(handle: &str) -> String {
    format!(
        "foxdb: keep these in the summary:\n\
         - every file read or edited: its path exactly as written, with path:line where it matters, and what was done or decided there\n\
         - the symbols being changed\n\
         - leads already ruled out, and why\n\
         - handoff packet {handle} (fox_read target={handle} restores the working set)\n"
    )
}

/// Save a handoff packet from the transcript before the harness compacts it. For Claude Code,
/// prints [`compact_instructions`]; for Codex, nothing.
fn pre_compact(input: &Value, h: Harness) -> Result<String> {
    if !db::db_path().exists() {
        return Ok(String::new());
    }
    let w = db::open_rw_hook()?;
    // The compaction drops what the CLI sent this session (`FOXDB_SESSION`, a dispatched worker's
    // id): forget it, so the next read returns the text, not an "already sent" reference.
    if let Ok(s) = std::env::var("FOXDB_SESSION")
        && !s.is_empty()
    {
        w.execute("DELETE FROM seen WHERE session = ?1", [&s])?;
    }
    let Some(p) = project::memory(&w, &project::locate(&cwd_of(input)))? else { return Ok(String::new()) };
    let owner = owner_of(input);
    let tx = input["transcript_path"].as_str().map(PathBuf::from);
    let spec = crate::packet::Spec { agent: owner.as_deref(), harness: Some(h.name()), transcript: tx.as_deref(), ..Default::default() };
    let id = crate::packet::create(&w, &p, &spec)?;
    w.execute("UPDATE handoff SET scope = 'compact' WHERE id = ?1", [id])?;
    Ok(if h == Harness::Claude { compact_instructions(&crate::handoff::handle(id)) } else { String::new() })
}

fn glob_match(pat: &str, s: &str) -> bool {
    globset::GlobBuilder::new(pat).case_insensitive(true).build().map(|g| g.compile_matcher().is_match(s)).unwrap_or(false)
}

/// Does the agent's own definition opt out? A Claude Code agent is the file `<type>.md` with a
/// `foxdb: off` line. A Codex agent is any TOML file whose `name` is the type, with
/// `foxdb = "off"` or the same line as a comment.
fn opted_out(agent_type: &str, cwd: Option<&Path>) -> bool {
    if agent_type.is_empty() || agent_type.contains(['/', '\\']) {
        return false;
    }
    let off = |l: &str| l.eq_ignore_ascii_case("foxdb: off") || l.eq_ignore_ascii_case("fox-brief: off");
    let codex_off = |p: PathBuf| {
        let Ok(text) = std::fs::read_to_string(p) else { return false };
        let Ok(t) = text.parse::<toml::Table>() else { return false };
        let is = |k: &str, v: &str| t.get(k).and_then(|x| x.as_str()) == Some(v);
        is("name", agent_type) && (is("foxdb", "off") || text.lines().any(|l| l.trim().strip_prefix('#').is_some_and(|c| off(c.trim()))))
    };
    let home = std::env::var_os("HOME").map(PathBuf::from);
    [cwd, home.as_deref()].into_iter().flatten().any(|d| {
        std::fs::read_to_string(d.join(".claude/agents").join(format!("{agent_type}.md")))
            .is_ok_and(|t| t.lines().take(40).any(|l| off(l.trim())))
            || std::fs::read_dir(d.join(".codex/agents"))
                .is_ok_and(|es| es.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "toml")).any(codex_off))
    })
}

/// Should this subagent start without a foxdb brief? Fresh-eyes reviewers must stay
/// zero-context: matched by name or type against `[hooks] skip_agents` (default
/// `egm-*`, `*goldfish*`, `*reviewer*`), or opted out in their agent definition.
pub fn skip_agent_with(cfg: &crate::config::Config, agent_type: &str, agent_id: &str, cwd: Option<&Path>) -> bool {
    let pats: Vec<String> = match &cfg.hooks.skip_agents {
        Some(v) => v.clone(),
        None => crate::config::DEFAULT_SKIP_AGENTS.iter().map(|s| s.to_string()).collect(),
    };
    pats.iter().any(|p| glob_match(p, agent_type) || (!agent_id.is_empty() && glob_match(p, agent_id))) || opted_out(agent_type, cwd)
}

/// Subagent briefs stay around 1,500 characters.
pub const SUBAGENT_BRIEF_CHARS: usize = 1_500;

/// The brief for a subagent. It depends only on the project's index and board, never on the
/// agent's id or task, so sibling subagents of one type get byte-identical text. The harness runs
/// SubagentStart again when it resumes an agent and for each message to a teammate; an agent
/// that already has a brief gets the same bytes, which the harness then leaves out.
fn subagent_start(cfg: &crate::config::Config, input: &Value, h: Harness) -> Result<String> {
    let agent_type = input["agent_type"].as_str().unwrap_or("");
    let agent_id = input["agent_id"].as_str().or_else(|| input["agent_name"].as_str()).unwrap_or("");
    let cwd = cwd_of(input);
    if skip_agent_with(cfg, agent_type, agent_id, Some(&cwd)) {
        return Ok(String::new());
    }
    let loc = project::locate_checkout(&cwd);
    let Some(c) = db::open_ro_ready_wait(Duration::from_millis(500)) else { return Ok(String::new()) };
    if reviewer_env(&c) {
        return Ok(String::new());
    }
    let (Some(p), Some(m)) = (project::briefed(&c, &loc)?, project::memory(&c, &loc)?) else { return Ok(String::new()) };
    let showing = crate::memory::showing(cfg, &c, Some(&m));
    let cache_session = format!("subagent:{}:{}:{showing}:{agent_id}", p.id, p.root.display());
    let cap = SUBAGENT_BRIEF_CHARS.min(h.cap_chars());
    let wrap = |prefix: &str, tail: &str| -> Result<String> {
        let notes = crate::memory::brief_with(cfg, &c, &m, &m.root)?;
        let mut mark = None;
        let brief = if let Some((id, note)) = notes.first() {
            let (title, rest) = prefix.split_once('\n').unwrap_or((prefix, ""));
            let heading = crate::memory::HEADING;
            let full = format!("{title}\n{heading}\n{note}\n{rest}");
            let capped = cap_marked(&full, SUBAGENT_BRIEF_TOKENS * 4);
            let end = title.len() + heading.len() + note.len() + 2;
            if crate::stale_notes::enabled() && line_survived(&full, &capped, end) {
                mark = Some((end, *id));
            }
            capped
        } else {
            prefix.to_string()
        };
        let full = format!("{brief}{tail}");
        let text = cap_marked(&full, cap);
        let text = match mark {
            Some((end, id)) if line_survived(&full, &text, end) => query::annotate_notes(&c, text, cap, [(end, id)]),
            _ => text,
        };
        Ok(context("SubagentStart", text))
    };
    let sent = |c: &Connection| -> Option<(String, String)> {
        let stored: String = c
            .query_row("SELECT handle FROM seen WHERE session = ?1 AND hash = 'SubagentStartBase'", [&cache_session], |r| r.get(0))
            .ok()?;
        serde_json::from_str(&stored).ok()
    };
    if let Some((prefix, tail)) = sent(&c) {
        return wrap(&prefix, &tail);
    }
    let branch = loc.git_dir.as_deref().and_then(project::branch);
    let prefix = query::brief_without_memory(&c, &p, branch.as_deref(), SUBAGENT_BRIEF_TOKENS)?;
    let prefix: String = prefix.lines().filter(|l| !l.starts_with("fox saved")).map(|l| format!("{l}\n")).collect();
    let mut tail = String::new();
    // A pointer to the parent's frozen board snapshot, not the live board: siblings started
    // before and after a post still get the same bytes. The board protocol (opt-in, `[hooks]
    // swarm_board`: in A/B runs it cost parallel subagents more and gained nothing) reads from
    // that snapshot on; the subagent carries its own cursor (`since=h:N`), since subagents call
    // through their parent's MCP server and share its identity.
    let w = db::open_rw_hook_wait(Duration::from_millis(250)).ok();
    if showing && let Some(sid) = input["session_id"].as_str().filter(|s| !s.is_empty()) {
        let owner = owner_of(input).unwrap_or_else(|| sid.to_string());
        let session = format!("session:{sid}");
        // Let concurrent siblings agree on one snapshot while keeping the wait within the hook budget.
        let made = w.as_ref().filter(|w| w.busy_timeout(Duration::from_millis(250)).is_ok()).and_then(|w| {
            let id = crate::handoff::snapshot(w, m.id, &session, Some(&owner)).ok();
            let _ = w.busy_timeout(Duration::ZERO);
            id
        });
        if let Some(id) = made.or_else(|| crate::handoff::usable_packet(&c, m.id, &session, Some(&owner)).ok()?.0) {
            let pointer = crate::handoff::handle(id);
            tail.push_str(&format!("parent packet {pointer} - open decisions/requests (fox_read target={pointer})\n"));
            if cfg.hooks.swarm_board {
                tail.push_str(&format!(
                    "board: before each new lead, fox_memory op=read since={pointer}, then the since=h:N it ends with. \
                     Post fact|failed (approach, why)|question with agent=<your name>, evidence=handles, not content.\n"
                ));
            }
        }
    }
    const LAST: &str =
        "Your report, however you deliver it: findings and handles (path:line, s:/f:), not file contents. fox saves it for the parent.\n";
    // Files the parent already read, as handles that fit in what the cap leaves.
    if let Some(t) = input["transcript_path"].as_str().filter(|_| h == Harness::Claude) {
        let room = cap.saturating_sub(prefix.chars().count() + tail.chars().count() + LAST.len());
        tail.push_str(&parent_read_line(&c, &p, Path::new(t), room));
    }
    tail.push_str(LAST);
    if let Some(w) = w.filter(|_| !agent_id.is_empty()) {
        let base = serde_json::to_string(&(&prefix, &tail))?;
        let _ = w.execute(
            "INSERT OR IGNORE INTO seen(session, hash, handle, at) VALUES (?1, 'SubagentStartBase', ?2, ?3)",
            rusqlite::params![cache_session, base, db::now()],
        );
        if let Some((prefix, tail)) = sent(&w) {
            return wrap(&prefix, &tail);
        }
    }
    wrap(&prefix, &tail)
}

/// The tail of a parent transcript that [`parent_reads`] scans: recent reads matter most, and a
/// long session's transcript runs to tens of megabytes.
const PARENT_TAIL_BYTES: u64 = 16 << 20;

/// Paths under `root` that a Claude Code transcript read (`Read`, or `fox_read` of a path), most
/// recent first, relative to `root`. Only tool_use lines are parsed; nothing is read but the
/// transcript's last [`PARENT_TAIL_BYTES`].
pub fn parent_reads(transcript: &Path, root: &Path) -> Vec<String> {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut f) = std::fs::File::open(transcript) else { return vec![] };
    let start = f.metadata().map(|m| m.len()).unwrap_or(0).saturating_sub(PARENT_TAIL_BYTES);
    let mut buf = Vec::new();
    if f.seek(SeekFrom::Start(start)).is_err() || f.take(PARENT_TAIL_BYTES).read_to_end(&mut buf).is_err() {
        return vec![];
    }
    let text = String::from_utf8_lossy(&buf);
    // The root as given and as canonical: either may be the form the transcript uses.
    let mut roots = vec![root.to_path_buf()];
    if let Ok(c) = std::fs::canonicalize(root)
        && c != root
    {
        roots.push(c);
    }
    let mut seen: Vec<String> = vec![];
    // A tail that starts mid-line skips that line.
    for l in text.lines().skip(usize::from(start > 0)).filter(|l| l.contains("\"tool_use\"")) {
        let Ok(v) = serde_json::from_str::<Value>(l) else { continue };
        for b in v["message"]["content"].as_array().into_iter().flatten().filter(|b| b["type"] == "tool_use") {
            let name = b["name"].as_str().unwrap_or("");
            let path = match name {
                "Read" => b["input"]["file_path"].as_str(),
                n if n.ends_with("fox_read") => b["input"]["target"].as_str(),
                _ => None,
            };
            let Some(path) = path else { continue };
            // Component-wise (`/repo-old/a.rs` is not under `/repo`), and through symlinks: a
            // transcript may name the repo as `/var/…` while the root is `/private/var/…` (macOS).
            let rel = if path.starts_with('/') {
                match relative_to(Path::new(path), &roots) {
                    Some(r) => r,
                    None => continue,
                }
            } else {
                path.to_string()
            };
            if !rel.is_empty() {
                seen.push(rel);
            }
        }
    }
    // Newest first, each path once.
    let mut once = std::collections::HashSet::new();
    seen.into_iter().rev().filter(|p| once.insert(p.clone())).collect()
}

/// `path` relative to the first of `roots` it lies under, component-wise. Failing that, its
/// nearest existing ancestor is canonicalized (the file itself may be gone) and tried again, so a
/// path through a symlink still matches.
fn relative_to(path: &Path, roots: &[PathBuf]) -> Option<String> {
    let under = |p: &Path| roots.iter().find_map(|r| p.strip_prefix(r).ok().map(Path::to_path_buf));
    if let Some(r) = under(path) {
        return Some(r.to_string_lossy().into_owned());
    }
    let mut tail: Vec<&std::ffi::OsStr> = vec![];
    let mut cur = path;
    let base = loop {
        if let Ok(c) = std::fs::canonicalize(cur) {
            break c;
        }
        tail.push(cur.file_name()?);
        cur = cur.parent()?;
    };
    let full = tail.iter().rev().fold(base, |p, n| p.join(n));
    under(&full).map(|r| r.to_string_lossy().into_owned())
}

/// `parent read (...): f:1a src/a.rs, f:2b src/b.rs` for the indexed files among the parent's
/// reads, as many as fit in `room` chars; empty when none does.
fn parent_read_line(c: &Connection, p: &project::Project, transcript: &Path, room: usize) -> String {
    const HEAD: &str = "parent read (fox_read a handle, lines=a-b for a slice):";
    let Ok(mut s) = c.prepare_cached("SELECT id FROM node WHERE project_id = ?1 AND kind = 'file' AND path = ?2") else {
        return String::new();
    };
    let mut line = HEAD.to_string();
    for rel in parent_reads(transcript, &p.root) {
        // No item fits in under ` f:1 x`: stop looking files up once the line is full.
        if line.chars().count() + 8 > room {
            break;
        }
        let Ok(id) = s.query_row(rusqlite::params![p.id, rel], |r| r.get::<_, i64>(0)) else { continue };
        let item = format!("{}{} {}", if line.len() == HEAD.len() { " " } else { ", " }, query::handle("file", id), query::one_line(&rel));
        if line.chars().count() + item.chars().count() + 1 > room {
            break;
        }
        line.push_str(&item);
    }
    if line.len() == HEAD.len() { String::new() } else { line + "\n" }
}

/// Board scopes of a subagent's report, keyed by agent id. A report the agent delivered through a
/// tool call outranks the closing text SubagentStop carries, until the agent starts again.
const DELIVERED: &str = "subagent-report:id:";
const STOPPED: &str = "subagent-stop:id:";

/// Save a subagent's report and its board summary: `delivered` when it came through a tool call,
/// else the `text` SubagentStop carries.
fn save_subagent_report(input: &Value, h: Harness, agent_id: Option<&str>, text: Option<&str>, delivered: bool) -> Result<Option<i64>> {
    let text = text.filter(|m| !m.trim().is_empty());
    if text.is_none() && agent_id.is_none() {
        return Ok(None);
    }
    let transcript = input["agent_transcript_path"].as_str().filter(|s| !s.is_empty());
    let keep = agent_id.map(|id| format!("{DELIVERED}{id}"));
    let scope = agent_id
        .map(|id| format!("{}{id}", if delivered { DELIVERED } else { STOPPED }))
        .or_else(|| transcript.map(|path| format!("subagent-stop:transcript:{}", crate::redact::redact(path))));
    if input["stop_hook_active"] == true && scope.is_none() {
        return Ok(None);
    }
    let mut w = db::open_rw_hook()?;
    let Some(p) = project::memory(&w, &project::locate(&cwd_of(input)))? else { return Ok(None) };
    let session = input["session_id"].as_str();
    let agent = input["agent_type"].as_str().filter(|s| !s.is_empty()).or(agent_id);
    let tx = w.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let find = |scope: Option<&str>| -> Result<Option<i64>> {
        let Some(scope) = scope else { return Ok(None) };
        Ok(tx
            .query_row(
                "SELECT id FROM handoff WHERE project_id = ?1 AND kind = 'report' AND scope = ?2 AND harness = ?3 AND session IS ?4
                 ORDER BY id DESC LIMIT 1",
                rusqlite::params![p.id, scope, h.name(), session],
                |r| r.get(0),
            )
            .optional()?)
    };
    let kept = find(keep.as_deref())?;
    if let Some(report) = kept.filter(|_| !delivered) {
        if let Some(t) = transcript {
            tx.execute("UPDATE handoff SET evidence = ?2 WHERE id = ?1", rusqlite::params![report, crate::redact::redact(t)])?;
        }
        tx.commit()?;
        return Ok(Some(report));
    }
    let Some(msg) = text else { return Ok(None) };
    let existing = match kept {
        Some(id) => Some(id),
        None => find(agent_id.map(|id| format!("{STOPPED}{id}")).as_deref().or(scope.as_deref()))?,
    };
    if existing.is_none()
        && input["stop_hook_active"] == true
        && agent_id.and_then(|id| crate::agents::get(&tx, id)).is_some_and(|a| a.report.is_some())
    {
        return Ok(None);
    }
    let report = crate::handoff::post_at(
        &tx,
        &crate::handoff::Post {
            project_id: p.id,
            kind: "report",
            text: msg,
            scope: scope.as_deref(),
            harness: Some(h.name()),
            session,
            agent,
            evidence: transcript,
            ..Default::default()
        },
        existing,
    )?;
    if delivered {
        tx.execute("UPDATE handoff SET scope = ?2 WHERE id = ?1", rusqlite::params![report, scope])?;
    }
    // Keep the board summary linked to the same report when an agent retries.
    let summary = existing.and_then(|id| {
        tx.query_row("SELECT id FROM handoff WHERE kind = 'summary' AND parent_id = ?1 ORDER BY id LIMIT 1", [id], |r| r.get(0)).ok()
    });
    let cites = crate::handoff::attachments(&tx, p.id, &cited(msg), false).unwrap_or_default();
    let _ = crate::handoff::post_at(
        &tx,
        &crate::handoff::Post {
            project_id: p.id,
            kind: "summary",
            text: &summary_of(msg, report),
            harness: Some(h.name()),
            session,
            // The subagent itself, not its type: siblings of one type are different posters.
            agent: agent_id.or(agent),
            evidence: Some(cites.as_str()).filter(|e| !e.is_empty()),
            parent: Some(report),
            ..Default::default()
        },
        summary,
    );
    tx.commit()?;
    Ok(Some(report))
}

/// A structured answer as board text: one `field: value` line each, `summary` first since the
/// first line is the report's title.
fn structured_text(v: &Value) -> String {
    let Some(o) = v.as_object() else { return String::new() };
    let mut fields: Vec<(&String, &Value)> = o.iter().collect();
    fields.sort_by_key(|(k, _)| *k != "summary");
    fields.iter().map(|(k, v)| format!("{k}: {}\n", v.as_str().map(String::from).unwrap_or_else(|| v.to_string()))).collect()
}

/// A subagent's report on its way through a tool call: `SubagentHandback` (auto mode) or
/// `StructuredOutput` (agents with an output schema). The main conversation has no `agent_id`.
fn subagent_report(input: &Value, h: Harness) -> Result<String> {
    let Some(id) = input["agent_id"].as_str().filter(|s| !s.is_empty() && db::db_path().exists()) else { return Ok(String::new()) };
    let text = match input["tool_name"].as_str() {
        Some("SubagentHandback") => input["tool_input"]["message"].as_str().unwrap_or("").to_string(),
        Some("StructuredOutput") => structured_text(&input["tool_input"]),
        _ => return Ok(String::new()),
    };
    save_subagent_report(input, h, Some(id), Some(&text), true)?;
    Ok(String::new())
}

fn subagent_stop(cfg: &crate::config::Config, input: &Value, h: Harness) -> Result<String> {
    // Claude Code's own helpers (prompt suggestions, side questions) stop with an empty type.
    if h == Harness::Claude && input["agent_type"] == "" {
        return Ok(String::new());
    }
    let agent_id = input["agent_id"].as_str().filter(|s| !s.is_empty());
    // Commit the report before the check can spend the rest of the hook deadline.
    let saved = save_subagent_report(input, h, agent_id, input["last_assistant_message"].as_str(), false);
    if h != Harness::Dsh
        && let Some(block) = stop_check(cfg, input)
    {
        return Ok(block);
    }
    let report = saved?;
    if let Some(id) = agent_id {
        crate::agents::finish(&db::open_rw_hook()?, id, "done", report)?;
    }
    Ok(String::new())
}

/// The opt-in stop gate (`[hooks] stop_check`): a `decision: block` whose reason lists the
/// certain callers of changed signatures that the diff missed, or else the certain conflicts with
/// another checkout. None when there are neither. A stop that a stop
/// hook already sent back (`stop_hook_active`) is never blocked again.
fn stop_check(cfg: &crate::config::Config, input: &Value) -> Option<String> {
    if !cfg.hooks.stop_check || input["stop_hook_active"] == true || !db::db_path().exists() {
        return None;
    }
    let started = Instant::now();
    let cwd = cwd_of(input);
    let reason = missed_callers(&cwd).or_else(|| {
        // Leave time to end the agent after a radar run that gave no answer.
        let limit = (deadline("stop") * 4 / 5).saturating_sub(started.elapsed());
        conflicting_work(cwd, limit)
    })?;
    Some(json!({"decision": "block", "reason": reason}).to_string())
}

fn missed_callers(cwd: &Path) -> Option<String> {
    // Leave time for the check, and for the look at other checkouts.
    if !crate::fresh::has_own_index(cwd, deadline("stop") / 3) {
        return None;
    }
    let mut w = db::open_rw_hook().ok()?;
    let p = crate::fresh::project(&w, cwd).ok()??;
    let r = crate::check::run(&mut w, &p, cwd, true).ok()?;
    r.blocks().then(|| format!("{}Update these call sites, or say why each needs no change.", crate::check::render(&r)))
}

/// The certain conflicts between this checkout and another one; None when radar needs longer
/// than `limit`.
fn conflicting_work(cwd: PathBuf, limit: Duration) -> Option<String> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(crate::radar::run(&cwd, &crate::radar::Options { mine: true, ..Default::default() }));
    });
    let r = rx.recv_timeout(limit).ok()?.ok()?;
    r.blocks().then(|| {
        format!(
            "fox radar: work here certainly conflicts with another checkout\n{}\nChange one side, or say why each needs no change. `fox radar --mine` lists all.",
            crate::radar::conflicts(&r, 10).join("\n")
        )
    })
}

/// How long a hook may take before `fox` gives up on it and prints nothing.
pub fn deadline(event: &str) -> Duration {
    // Leave time for the harness to collect the result before its 30 s timeout.
    let fallback = if matches!(event, "stop" | "session-end" | "subagent-stop" | "subagent-report") { 25_000 } else { 1500 };
    Duration::from_millis(std::env::var("FOXDB_BRIEF_DEADLINE_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(fallback))
}

/// A report's opening, clipped to fit a swarm entry with the report's handle at its end.
pub fn summary_of(report: &str, report_id: i64) -> String {
    let tail = format!(" (report {})", crate::handoff::handle(report_id));
    let room = crate::handoff::ENTRY_MAX - tail.chars().count();
    let one: String = report.split_whitespace().collect::<Vec<_>>().join(" ");
    format!("{}{tail}", query::clip(&one, room))
}

/// Handles and `path[:line]` mentions in a report, space-separated, first mention first.
fn cited(text: &str) -> String {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| regex::Regex::new(r"\b[hsfcdmagx]:[0-9a-f]+\b|[A-Za-z0-9_\-./]+\.[A-Za-z0-9]{1,6}(?::\d+)?").unwrap());
    re.find_iter(text).take(40).map(|m| m.as_str()).collect::<Vec<_>>().join(" ")
}

/// Record the session or subagent in the agent registry. Best effort and silent: identity comes
/// from the hook payload (session_id, agent_id, transcript) or, for a dispatched worker, from
/// `FOXDB_AGENT`. Liveness for these is the transcript's mtime.
fn register(event: &str, input: &Value, h: Harness) {
    // Never create a store from a hook: no store, no registry.
    if !db::db_path().exists() {
        return;
    }
    let cwd = cwd_of(input);
    let Ok(w) = db::open_rw_hook() else { return };
    let pid = project::memory(&w, &project::locate(&cwd)).ok().flatten().map(|p| p.id);
    let cwd_s = cwd.to_string_lossy().into_owned();
    let sid = input["session_id"].as_str().filter(|s| !s.is_empty());
    let env_agent = std::env::var("FOXDB_AGENT").ok().filter(|s| !s.is_empty());
    let r = match event {
        "session-start" => {
            let id = env_agent.as_deref().or(sid);
            let Some(id) = id else { return };
            let parent = std::env::var("FOXDB_PARENT").ok().filter(|s| !s.is_empty());
            // A session's liveness is its harness process, which its MCP server and shell
            // commands also descend from (so they resolve to this id). A dispatched worker keeps
            // its supervisor's pid.
            let hpid = if env_agent.is_none() { crate::agents::harness_pid() } else { None };
            crate::agents::register(
                &w,
                &crate::agents::Reg {
                    id,
                    harness: h.name(),
                    model: input["model"].as_str(),
                    role: env_agent.is_none().then_some("session"),
                    parent: parent.as_deref(),
                    project_id: pid,
                    cwd: Some(&cwd_s),
                    session: sid,
                    transcript: input["transcript_path"].as_str().filter(|t| !t.is_empty()),
                    pid: hpid,
                    ..Default::default()
                },
            )
        }
        "subagent-start" => {
            let Some(id) = input["agent_id"].as_str().filter(|s| !s.is_empty()) else { return };
            // dsh gives the subagent's own id as its session.
            let parent = env_agent.as_deref().or(sid).filter(|p| *p != id);
            // A new run: whatever it answers replaces the report its last run delivered.
            let _ = w.execute(
                "UPDATE handoff SET scope = ?2 WHERE project_id = ?3 AND scope = ?1",
                rusqlite::params![format!("{DELIVERED}{id}"), format!("{STOPPED}{id}"), pid],
            );
            crate::agents::register(
                &w,
                &crate::agents::Reg {
                    id,
                    harness: h.name(),
                    role: input["agent_type"].as_str().filter(|s| !s.is_empty()),
                    parent,
                    project_id: pid,
                    cwd: Some(&cwd_s),
                    transcript: input["agent_transcript_path"].as_str(),
                    ..Default::default()
                },
            )
        }
        _ => Ok(()),
    };
    let _ = r;
}

fn skip_memory_agent(cfg: &crate::config::Config, input: &Value) -> bool {
    skip_agent_with(
        cfg,
        input["agent_type"].as_str().unwrap_or(""),
        input["agent_id"].as_str().or_else(|| input["agent_name"].as_str()).unwrap_or(""),
        Some(&cwd_of(input)),
    )
}

/// The project whose index counts at `loc`, and the one that holds its memory.
fn db_project_at(c: &Connection, loc: &project::Located) -> Result<Option<(project::Project, project::Project)>> {
    Ok(match project::briefed(c, loc)? {
        Some(p) => project::memory(c, loc)?.map(|m| (p, m)),
        None if loc.kind == "dir" => project::indexed_ancestor(c, &loc.root)?.map(|p| (p.clone(), p)),
        None => None,
    })
}

fn tool_file(cwd: &Path, root: &Path, path: &str) -> Option<String> {
    let mut normal = PathBuf::new();
    for part in cwd.join(path).components() {
        match part {
            std::path::Component::ParentDir => {
                normal.pop();
            }
            std::path::Component::CurDir => {}
            _ => normal.push(part),
        }
    }
    normal.strip_prefix(root).ok()?.to_str().map(String::from)
}

fn memory_context(cfg: &crate::config::Config, input: &Value) -> Result<String> {
    if crate::memory::empty_session() || skip_memory_agent(cfg, input) {
        return Ok(String::new());
    }
    let cwd = cwd_of(input);
    let cwd = cwd.canonicalize().unwrap_or(cwd);
    let loc = project::locate_checkout(&cwd);
    let Some(read) = db::open_ro_ready() else { return Ok(String::new()) };
    let Some((_, p)) = db_project_at(&read, &loc)? else { return Ok(String::new()) };
    if reviewer_env(&read) || !crate::memory::showing(cfg, &read, Some(&p)) {
        return Ok(String::new());
    }
    let file = input["file"]
        .as_str()
        .or_else(|| input["tool_input"]["file_path"].as_str())
        .or_else(|| input["toolCall"]["args"]["Path"].as_str())
        .or_else(|| input["toolCall"]["args"]["AbsolutePath"].as_str())
        .or_else(|| input["toolCall"]["args"]["TargetFile"].as_str());
    let file = file.and_then(|file| tool_file(&cwd, &p.root, file));
    let failure = input["error"]
        .as_str()
        .filter(|s| !s.is_empty())
        .or_else(|| command_failure(&input["tool_response"]))
        .or_else(|| command_failure(&input["result"]));
    crate::memory::relevant_many(&read, &p, &p.root, file.as_deref(), failure)
}

pub(crate) fn command_failure(output: &Value) -> Option<&str> {
    let mut status = ToolFailure::default();
    status.inspect(output, 0);
    status.failed.then_some(status.line).flatten()
}

#[derive(Default)]
struct ToolFailure<'a> {
    failed: bool,
    line: Option<&'a str>,
}

impl<'a> ToolFailure<'a> {
    fn inspect(&mut self, output: &'a Value, depth: usize) {
        if depth > 5 {
            return;
        }
        match output {
            Value::String(text) => {
                self.failed |= text.lines().take(8).any(|line| exit_code(line).is_some_and(|code| code != 0));
                self.line = self.line.or_else(|| crate::memory::error_line(text));
            }
            Value::Array(items) => {
                for item in items.iter().take(32) {
                    self.inspect(item, depth + 1);
                }
            }
            Value::Object(obj) => {
                self.failed |= obj.get("exit_code").or_else(|| obj.get("exitCode")).and_then(Value::as_i64).is_some_and(|code| code != 0)
                    || obj.get("isError").and_then(Value::as_bool) == Some(true)
                    || obj.get("status").and_then(Value::as_str) == Some("error");
                for key in ["stderr", "output", "text", "content", "stdout", "aggregated_output", "error", "result"] {
                    if let Some(body) = obj.get(key) {
                        self.inspect(body, depth + 1);
                    }
                }
            }
            _ => {}
        }
    }
}

pub(crate) fn exit_code(line: &str) -> Option<i64> {
    ["Process exited with code ", "Command exited with code ", "Command failed with exit code ", "Exit code: ", "Exit code "]
        .iter()
        .find_map(|prefix| line.trim().strip_prefix(prefix)?.trim_end_matches('.').parse().ok())
}

fn antigravity_tool(cfg: &crate::config::Config, input: &Value) -> Result<String> {
    let Some(original) = input["result"].as_str() else { return Ok(String::new()) };
    let text = memory_context(cfg, input)?;
    if text.is_empty() {
        return Ok(String::new());
    }
    Ok(json!({"overwriteResult":format!("{original}\n\n{text}")}).to_string())
}

pub fn run(event: &str, stdin: &str, h: Harness) -> String {
    run_with(crate::config::get(), event, stdin, h)
}

/// [`run`] with explicit settings (the opt-in tool hooks read `[hooks]`).
pub fn run_with(cfg: &crate::config::Config, event: &str, stdin: &str, h: Harness) -> String {
    if crate::memory::empty_session() && !matches!(event, "subagent-stop" | "subagent-report" | "stop") {
        return String::new();
    }
    let Ok(mut input) = serde_json::from_str::<Value>(stdin) else { return String::new() };
    if h == Harness::Antigravity && input["conversationId"].is_string() {
        input["session_id"] = input["conversationId"].clone();
    }
    if matches!(event, "session-start" | "subagent-start") {
        register(event, &input, h);
    }
    let started = Instant::now();
    let r = match event {
        "subagent-start" if cfg.hooks.task_context && !cfg.hooks.swarm_board => Ok(String::new()),
        "session-start" => session_start(cfg, &input, h, cfg.hooks.task_context && input["source"] != "compact"),
        "subagent-start" => subagent_start(cfg, &input, h),
        // Opt-in (`[hooks] stop_check`): off, Stop prints nothing and SubagentStop only saves.
        // With background work in flight the stop is a pause. (SubagentStop carries the parent
        // session's list, which says nothing about the subagent.)
        "stop" if input["background_tasks"].as_array().is_some_and(|t| !t.is_empty()) => Ok(String::new()),
        // dsh never sets `stop_hook_active`, so a block would repeat for as long as the turn runs.
        "stop" => Ok(if h == Harness::Dsh { None } else { stop_check(cfg, &input) }.unwrap_or_default()),
        "memory-context" => memory_context(cfg, &input),
        "memory-tool-failure" => memory_context(cfg, &input).map(|text| context("PostToolUseFailure", text)),
        "memory-post-tool" if h == Harness::Antigravity => antigravity_tool(cfg, &input),
        "memory-post-tool" => memory_context(cfg, &input).map(|text| context("PostToolUse", text)),
        "subagent-stop" => subagent_stop(cfg, &input, h),
        "subagent-report" => subagent_report(&input, h),
        "pre-compact" => pre_compact(&input, h),
        // Opt-in hooks only add context when they have a result.
        "pre-tool-use" if cfg.hooks.fact_gate => crate::toolhook::fact_gate(&input).map(|t| context("PreToolUse", t)),
        "post-tool-use" if cfg.hooks.grep_context => crate::toolhook::grep_context(&input).map(|t| context("PostToolUse", t)),
        "user-prompt-submit" if cfg.hooks.prompt_context || cfg.hooks.task_context => {
            prompt(cfg, &input).map(|t| context("UserPromptSubmit", t))
        }
        _ => Ok(String::new()),
    };
    // After a slow stop check the digest waits for the next stop, or the deadline would cost its answer.
    if event == "stop" && started.elapsed() < deadline("stop") / 2 {
        let _ = keep_session(cfg, &input, h);
    }
    r.unwrap_or_default()
}

/// Digest the session that stops, if a person turned that on for its project.
fn keep_session(cfg: &crate::config::Config, input: &Value, h: Harness) -> Result<()> {
    let harness = match h {
        Harness::Claude => "claude",
        Harness::Codex => "codex",
        _ => return Ok(()),
    };
    let Some(path) = input["transcript_path"].as_str().map(PathBuf::from) else { return Ok(()) };
    let Some(read) = db::open_ro_ready() else { return Ok(()) };
    let Some((_, p)) = db_project_at(&read, &project::locate_checkout(&cwd_of(input)))? else { return Ok(()) };
    if !crate::memory::keeps_sessions(cfg, &read, &p) {
        return Ok(());
    }
    drop(read);
    crate::sessions::ingest_one(harness, &path, p.id)
}

fn prompt(cfg: &crate::config::Config, input: &Value) -> Result<String> {
    if cfg.hooks.task_context {
        let cwd = cwd_of(input);
        let (own, note) = crate::fresh::prepare_hook(&cwd);
        if !own {
            return Ok(String::new());
        }
        let text = crate::retrieve::context(&cwd, input["prompt"].as_str().unwrap_or_default(), 400)?;
        Ok(crate::fresh::with_note(text, note))
    } else {
        crate::toolhook::prompt_context(input)
    }
}
