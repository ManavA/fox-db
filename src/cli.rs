//! CLI argument parsing and the read verbs (`find`, `code`) shared by `fox` and `foxd`.

use crate::bg::spawn_background_index;
use crate::search::Warm;
use crate::{code, db, project, query, savings};
use rusqlite::Connection;
use std::path::Path;

pub const USAGE: &str = "usage:
  fox --version
  fox find <query> [--kind any|symbol|file|doc|milestone|dir|memory|recall] [--all] [--limit N] [--budget TOKENS]
  fox code <symbol|handle|path> [--rel callers|callees|refs|conforms|subtypes|extensions|overrides|implementors|outline|src|impact|path] [--to SYMBOL] [--depth N] [--budget TOKENS] [--cursor N] [--fallback] [--fresh]
  fox ready [--base REV] [--json]          one verdict for this checkout: ready, blocked (exit 3) or unproven (exit 5)
  fox review [--base REV] [--json]         the parts of a change, what to look at first and why
  fox check [--base REV|branch] [--project P] [--no-fresh] [--json] [--strict]   certain callers of changed signatures the diff missed (exit 3)
  fox tests [diff | SYMBOL...] [--base REV] [--json [--depends]]   the tests that reach a change, nearest first
  fox tests [diff | SYMBOL... | --all] --run [--jobs N] [--memory SIZE] [--timeout SECS] [--max N] [--certain | --wide] [--json]
                                           run them under a CPU and memory cap (exit 4 failed, 5 nothing ran, 6 timed out)
  fox radar [REV...] [--mine] [--all] [--base REV] [--json]   work in parallel checkouts that will not fit together (exit 3)
  fox radar --watch [--interval SECS] [--all] [--base REV] [--json]   print each new certain conflict of this checkout until Ctrl-C
  fox context <prompt> [--budget TOKENS]   selective, read-only retrieval; silent for simple prompts
  fox packet <question> [--project P] [--budget TOKENS]   callers and 2-hop impact of the symbols a question names
  fox map [--focus PATH|SYMBOL|diff] [--budget TOKENS] [--json]   modules by rank, the calls between them, their main symbols
  fox why <symbol|path[:line]> [--limit N] [--budget TOKENS] [--cursor N] [--json]   commits, sessions, decisions, notes and docs behind it
  fox watch [PATH]
  fox mcp
  fox daemon status|stop        (run `foxd` to start the daemon)
  fox status
  fox status --workspace PATH --read-only --json
  fox leftovers                 projects whose folder is gone or temporary
  fox leftovers remove NAME...|--all   delete their index, after a question; notes stay
  fox stats
  fox index [PATH] [--quiet] [--no-global]      fox index optimize   (merge the full-text tables now)
  fox index rebuild [PATH] [--backend tantivy|fts5]   build (or drop) a big project's tantivy index
  fox eval retrieval --set bench/eval/SET.json [--repo DIR] [--limit K] [--json] [--gate BASELINE.json]
  fox mem brief [--budget TOKENS] [--harness claude|codex|dsh]
  fox mem note <text> [--kind preference|fact|decision|failed|how-to] [--scope project|all|machine]
  fox mem show g:ID [--json]
  fox mem post <text> [--kind fact|failed|question|summary|finding|claim|request|decision|report] [--title T] [--evidence E]
  fox mem read [query|h:ID] [--kind K] [--json]          fox mem pickup h:ID [--by NAME]
  fox mem note <text> [--kind KIND] [--scope project|all|machine]
  fox mem show HANDLE [--json]              fox mem list [--all] [--archived]
  fox mem edit HANDLE <text>               fox mem delete HANDLE
  fox mem restore HANDLE                    take a note back from the archive
  fox mem attach PROJECT
  fox mem scrub [--yes [ID...]]             saved text with a secret that Fox now recognizes; --yes replaces it
  fox mem export [--all]                    export notes as JSON Lines
  fox mem capture|showing on|off [--all]    set a project or store-wide switch
  fox mem sessions [on|off|delete] [--all]  digests of sessions, kept when a session stops
  fox mem sync on|off [PROJECT] [--scope all]   share notes with your other computers (off by default)
  fox mem sync status [--json]             fox mem sync map KEY [PROJECT]
  fox mem sync changes --peer ID [--max N]  write what that computer lacks     fox mem sync apply --peer ID [--name NAME]   read it from stdin
  fox mem check                            memory lines citing symbols, paths or flags that are gone
  fox mem stale                            indexed auto-memory references missing from indexed code
  fox drift [doc.md]                       cited symbols/paths changed, moved or vanished since the doc's last commit
  fox pack <doc.md> [--budget TOKENS]      the doc plus skeletons of the code it cites (for a fresh reviewer)
  fox notes [list] | links <note[#Heading]> | check [note] | read <note[#Heading]|[[link]]> [--mode context|outline] [--budget TOKENS]
  fox scip import <index.scip> [--project P] [--trust-mtime]   precise tier from a SCIP index your own build produced
  fox vectors setup [--yes] | build [--project P] | status   the opt-in vector arm (builds with --features vectors)
  fox ingest sessions [--since-days N] [--claude DIR] [--codex DIR]   (read-only transcript digests)
  fox hook session-start|subagent-start|subagent-report|subagent-stop|stop|pre-compact|post-tool-use|user-prompt-submit [--harness claude|codex|dsh]   (hook JSON on stdin)
multi-agent:
  fox dispatch --harness codex|claude|dsh --task <text|h:ID> [--repo DIR] [--writer|--reviewer] [--label L] [--model M] [--effort E] [--packet h:ID]
  fox wait <agent|h:ID>... [--any|--all] [--timeout SECS]       exit 3 still running at the timeout, 4 stale/failed
  fox agents [--tree] [--all]      fox status --agents      fox lease list|take|release [--repo DIR] [--agent A] [--pid N]
  fox agent register [--id ID] [--harness H] [--role R] [--parent P] [--model M] [--pid N] [--transcript PATH] [--session S]
  fox agent heartbeat|done [ID] [--status failed] [--report h:ID]          (ID defaults to $FOXDB_AGENT)
  fox handoff create [--goal G] [--state S] [--next N] [--question Q] [--parent h:ID] [--agent A] [--transcript PATH]
  fox handoff render h:ID [--for claude|codex|t3|dsh|plain] [--budget TOKENS]
  fox handoff take h:ID [--by A] [--lease SECS]     fox handoff delete h:ID
  fox swarm run <plan.toml> [--no-wait] [--timeout SECS]    fox swarm status <swarm>
  fox crew up <plan.toml|N> [--harness claude|codex] [--backend herdr|tmux] [--model M]   native sessions in worktrees and panes
  fox crew ls | attach <name> | down [<name>] [--prune]
  fox switch --to codex|claude|--for t3|dsh [--from H] [--handoff h:ID] [--agent A] [--session ID] [--transcript PATH] [--inline] [--exec]
  fox mem post <text> [--topic T]          fox mem read --since me|h:ID [--topic T]   (me: new to $FOXDB_AGENT)";

/// Default answer budget (tokens) for `find` and `code`: small, page with `--cursor`.
pub const DEFAULT_BUDGET: usize = 500;

#[derive(Clone)]
pub struct Args {
    pub pos: Vec<String>,
    pub kind: String,
    pub all: bool,
    pub quiet: bool,
    pub no_global: bool,
    pub no_swift: bool,
    pub no_codanna: bool,
    pub fallback: bool,
    pub fresh: bool,
    /// Bare flags for the multi-agent verbs: tree, any, writer, reviewer, inline, exec, agents.
    pub flags: std::collections::BTreeSet<String>,
    /// `--harness` was given explicitly.
    pub harness_set: bool,
    /// Misc `--name value` options for the less common verbs (title, evidence, by, since-days, ...).
    pub opt: std::collections::BTreeMap<String, String>,
    pub rel: String,
    pub depth: usize,
    pub cursor: usize,
    pub limit: usize,
    pub budget: Option<usize>,
    pub harness: String,
    /// The caller's session id for "already sent" dedup and handoff attribution. `parse` reads
    /// it from the caller's `FOXDB_SESSION`; the daemon replaces it with the one the client sent.
    pub session: Option<String>,
}

pub fn parse(argv: Vec<String>) -> Result<Args, String> {
    let mut a = Args {
        pos: vec![],
        kind: "any".into(),
        all: false,
        quiet: false,
        no_global: crate::bg::no_global(),
        no_swift: false,
        no_codanna: false,
        fallback: false,
        fresh: false,
        flags: Default::default(),
        harness_set: false,
        opt: Default::default(),
        rel: "callers".into(),
        depth: 2,
        cursor: 0,
        limit: 20,
        budget: None,
        harness: "claude".into(),
        session: std::env::var("FOXDB_SESSION").ok().filter(|s| !s.is_empty()),
    };
    let mut it = argv.into_iter();
    while let Some(x) = it.next() {
        let mut val = |n: &str| it.next().ok_or(format!("{n} needs a value"));
        match x.as_str() {
            "--kind" => a.kind = val("--kind")?,
            "--all" => a.all = true,
            "--quiet" | "-q" => a.quiet = true,
            "--no-global" => a.no_global = true,
            "--no-swift" => a.no_swift = true,
            "--no-codanna" => a.no_codanna = true,
            "--fallback" => a.fallback = true,
            "--fresh" => a.fresh = true,
            "--tree" | "--any" | "--writer" | "--reviewer" | "--inline" | "--exec" | "--agents" | "--json" | "--archived" | "--no-wait"
            | "--trust-mtime" | "--yes" | "--no-fresh" | "--read-only" | "--strict" | "--run" | "--certain" | "--wide" | "--mine"
            | "--watch" | "--depends" => {
                a.flags.insert(x.trim_start_matches('-').to_string());
            }
            "--title" | "--evidence" | "--by" | "--since-days" | "--claude" | "--codex" | "--goal" | "--state" | "--next"
            | "--question" | "--parent" | "--transcript" | "--agent" | "--for" | "--lease" | "--to" | "--from" | "--session" | "--task"
            | "--repo" | "--label" | "--model" | "--effort" | "--packet" | "--timeout" | "--since" | "--topic" | "--id" | "--role"
            | "--pid" | "--status" | "--report" | "--handoff" | "--set" | "--gate" | "--project" | "--backend" | "--workspace"
            | "--mode" | "--base" | "--jobs" | "--memory" | "--max" | "--focus" | "--interval" | "--scope" | "--reason"
            | "--source-type" | "--peer" | "--name" | "--source-ref" | "--file" | "--error" | "--supersedes" => {
                let k = x.trim_start_matches('-').to_string();
                let v = val(&x)?;
                a.opt.insert(k, v);
            }
            "--rel" => a.rel = val("--rel")?,
            "--depth" => a.depth = val("--depth")?.parse().map_err(|_| "bad --depth")?,
            "--cursor" => a.cursor = val("--cursor")?.parse().map_err(|_| "bad --cursor")?,
            "--limit" => a.limit = val("--limit")?.parse().map_err(|_| "bad --limit")?,
            "--budget" => a.budget = Some(val("--budget")?.parse().map_err(|_| "bad --budget")?),
            "--harness" => {
                a.harness = val("--harness")?;
                a.harness_set = true;
            }
            "-h" | "--help" => return Err(String::new()),
            _ => a.pos.push(x),
        }
    }
    Ok(a)
}

pub fn warn_attach(cwd: &Path) {
    if let Some(hint) = project::ready_attach_hint(cwd) {
        print_attach_hint(cwd, &hint);
    }
}

fn print_attach_hint(cwd: &Path, hint: &str) {
    if let Ok(target) = cwd.canonicalize()
        && std::env::current_dir().ok().as_deref() != Some(target.as_path())
    {
        eprintln!("fox: Go to {} first. {hint}", query::one_line(&target.to_string_lossy()));
    } else {
        eprintln!("fox: {hint}");
    }
}

/// Inspect a workspace without migrating the store or changing its data.
pub fn workspace_status(a: &Args) -> anyhow::Result<String> {
    let usage = "usage: fox status --workspace ABSOLUTE_PATH --read-only --json";
    let workspace = a.opt.get("workspace").map(Path::new).ok_or_else(|| anyhow::anyhow!("{usage}"))?;
    anyhow::ensure!(a.pos.len() == 1 && a.flags.len() == 2 && a.flags.contains("read-only") && a.flags.contains("json"), "{usage}");
    anyhow::ensure!(workspace.is_absolute(), "--workspace requires an absolute path");
    let workspace = workspace.canonicalize()?;
    let path = db::db_path();
    let (schema, project, stale_files, hint) = if path.try_exists()? {
        db::read_stable_snapshot(&path, |c| {
            let schema: i64 = c.pragma_query_value(None, "user_version", |row| row.get(0))?;
            let project = match schema {
                0 => None,
                1..49 => project::indexed_ancestor_legacy(c, &workspace)?,
                _ => project::indexed_ancestor(c, &workspace)?,
            };
            let stale_files = project
                .as_ref()
                .map(|p| {
                    c.query_row("SELECT COUNT(DISTINCT path) FROM node WHERE project_id = ?1 AND stale = 1", [p.id], |r| r.get::<_, i64>(0))
                })
                .transpose()?;
            let hint = if schema >= db::LATEST {
                let loc = project::locate_checkout(&workspace);
                project::attach_hint(c, &loc.main(), None)?
            } else {
                None
            };
            Ok((Some(schema), project, stale_files, hint))
        })?
        .ok_or_else(|| anyhow::anyhow!("store is busy; retry when the SQLite journals are clear"))?
    } else {
        (None, None, None, None)
    };
    if let Some(hint) = hint {
        print_attach_hint(&workspace, &hint);
    }
    Ok(serde_json::json!({
        "version": 1,
        "fox_version": env!("CARGO_PKG_VERSION"),
        "store": {"path": path.to_string_lossy(), "schema": schema, "migration_needed": schema.is_some_and(|v| v < db::LATEST)},
        "workspace": workspace.to_string_lossy(),
        "indexed": project.is_some(),
        "root": project.as_ref().map(|p| &p.root),
        "last_indexed": project.as_ref().and_then(|p| p.indexed_at),
        "stale_files": stale_files,
        "daemon": {"running": crate::daemon::ping()},
    })
    .to_string())
}

/// Long-lived state a daemon passes in: a read connection and the warm search state.
pub struct Served<'a> {
    pub ro: &'a Connection,
    pub rw: Option<&'a Connection>,
    pub warm: &'a mut Warm,
}

fn account(served: &Option<Served>, pid: Option<i64>, tool: &str, out: String) -> String {
    match served.as_ref().and_then(|s| s.rw) {
        Some(w) => savings::account_with(w, pid, tool, out),
        None => savings::account(pid, tool, out),
    }
}

pub fn durable_memory(a: &Args, cwd: &Path) -> anyhow::Result<String> {
    use crate::memory;
    let verb = a.pos.get(1).map(String::as_str).unwrap_or("");
    let argument = || a.pos.get(2).map(String::as_str).ok_or_else(|| anyhow::anyhow!("missing memory argument"));
    let handle = || memory::prior(argument()?);
    let loc = project::locate_checkout(cwd);
    if matches!(verb, "show" | "list" | "export") {
        let c = match db::open_ro_without_migration() {
            Some(c) => c,
            None if db::db_path().exists() && db::can_write() => {
                db::open_rw()?;
                db::open_ro_without_migration().ok_or_else(|| anyhow::anyhow!("cannot read memory store"))?
            }
            None => anyhow::bail!(db::why_no_store()),
        };
        let p = project::memory(&c, &loc)?;
        let person = crate::agents::memory_agent(&c).is_none() && !a.harness_set && !a.opt.contains_key("agent");
        if verb == "show" {
            let id = handle()?;
            anyhow::ensure!(person || memory::can_read(&c, id, cwd)?, "memory is hidden");
            return memory::read(&c, id, cwd, a.budget.unwrap_or(DEFAULT_BUDGET), a.cursor, a.flags.contains("json"))?
                .ok_or_else(|| anyhow::anyhow!("unknown durable memory handle"));
        }
        anyhow::ensure!(person, "memory management requires a person at the CLI");
        if verb == "list"
            && !a.all
            && let Some(hint) = project::attach_hint(&c, &loc.main(), p.as_ref().map(|p| p.id))?
        {
            eprintln!("fox: {hint}");
        }
        let what = match verb {
            "export" => memory::List::Export,
            _ if a.flags.contains("archived") => memory::List::Archived,
            _ => memory::List::Active,
        };
        return memory::list(&c, p.as_ref(), cwd, a.all, what);
    }
    anyhow::ensure!(
        loc.kind != "huge" || matches!(verb, "sync" | "scrub") || (a.all && matches!(verb, "capture" | "showing" | "sessions")),
        "not in a project"
    );
    let c = db::open_rw()?;
    let opt = |name: &str| a.opt.get(name).cloned();
    let author = crate::agents::memory_agent(&c)
        .or_else(|| opt("agent"))
        .or_else(|| a.harness_set.then(|| crate::hook::Harness::parse(&a.harness).name().into()));
    let person = author.is_none();
    if verb != "note" {
        anyhow::ensure!(person, "memory management requires a person at the CLI");
    }
    if verb == "sync" {
        return crate::memsync::cli(a, &c, &loc.main());
    }
    if verb == "scrub" {
        return crate::scrub::run(&c, &a.pos[2..], a.flags.contains("yes"));
    }
    if verb == "attach" {
        let name = a.opt.get("project").map(String::as_str).map_or_else(argument, Ok)?;
        let moved = project::attach(&c, &loc.main(), name)?;
        let noun = if moved == 1 { "note" } else { "notes" };
        return Ok(format!("reattached project {name}, moved {moved} {noun}\n"));
    }
    if verb == "sessions" {
        return session_digests(a, &c, &loc);
    }
    if matches!(verb, "capture" | "showing") {
        let on = match argument()? {
            "on" => true,
            "off" => false,
            _ => anyhow::bail!("use on or off"),
        };
        let p = if a.all { None } else { Some(project::ensure_memory(&c, &loc)?) };
        memory::set_enabled(&c, p.as_ref(), if verb == "capture" { "capture" } else { "show" }, on)?;
        return Ok(format!("memory {verb} {}\n", if on { "on" } else { "off" }));
    }
    let p = project::ensure_memory(&c, &loc)?;
    match verb {
        "edit" => {
            memory::edit(&c, &p, handle()?, &a.pos[3..].join(" "))?;
            Ok(format!("edited {}\n", argument()?))
        }
        "delete" | "forget" => {
            memory::delete(&c, &p, handle()?)?;
            Ok(format!("deleted {}\n", argument()?))
        }
        "restore" => {
            let saved = memory::restore(&c, &p, handle()?)?;
            Ok(format!("restored {}\n{}", argument()?, saved.notice()))
        }
        "note" => {
            let note = memory::Draft {
                text: a.pos[2..].join(" "),
                kind: (a.kind != "any").then(|| a.kind.clone()),
                scope: opt("scope"),
                reason: opt("reason"),
                source_type: opt("source-type"),
                source_ref: opt("source-ref"),
                file: opt("file"),
                error: opt("error"),
                supersedes: opt("supersedes"),
            };
            let session = a.opt.get("session").or(a.session.as_ref()).map(String::as_str);
            let saved = memory::save(&c, &p, &loc.root, note, author.as_deref().unwrap_or("person"), session, person)?;
            project::record_note_checkout(&c, saved.id, &loc)?;
            let label = if memory::is_proposal(&c, saved.id)? { "saved proposal" } else { "saved" };
            Ok(format!("{label} {}\n{}", query::handle("memory", saved.id), saved.notice()))
        }
        _ => anyhow::bail!("unknown memory command"),
    }
}
/// `fox mem post|read|pickup`: the handoff board for agents that use the CLI (Codex, scripts).
pub fn board(a: &Args, cwd: &Path) -> anyhow::Result<String> {
    let w = db::open_rw()?;
    let Some(p) = project::memory(&w, &project::locate_checkout(cwd))? else { anyhow::bail!("project not indexed; run `fox index`") };
    let rest = a.pos.get(2..).map(|v| v.join(" ")).unwrap_or_default();
    let kind = (a.kind != "any").then_some(a.kind.as_str());
    let json = a.flags.contains("json");
    let verb = a.pos.get(1).map(String::as_str);
    if matches!(verb, Some("read" | "pickup")) && !crate::memory::showing(crate::config::get(), &w, Some(&p)) {
        return Ok(String::new());
    }
    if matches!(verb, Some("read" | "pickup"))
        && let Some(id) = crate::handoff::parse_handle(&rest)
    {
        crate::handoff::require_access(&w, id, Some(&p))?;
    }
    match verb {
        Some("post") => {
            let id = crate::handoff::post(
                &w,
                &crate::handoff::Post {
                    project_id: p.id,
                    kind: kind.unwrap_or("finding"),
                    text: &rest,
                    title: a.opt.get("title").map(String::as_str),
                    evidence: a.opt.get("evidence").map(String::as_str),
                    harness: Some("cli"),
                    session: a.session.as_deref(),
                    agent: Some(&whoami(&w)),
                    topic: a.opt.get("topic").map(String::as_str),
                    ..Default::default()
                },
            )?;
            Ok(format!("posted {}", crate::handoff::handle(id)))
        }
        Some("read") if a.opt.contains_key("since") => {
            let s = &a.opt["since"];
            let who = whoami(&w);
            let since = match crate::handoff::parse_handle(s) {
                Some(n) => crate::handoff::Since::After(n),
                None if s == "auto" || s == "me" => crate::handoff::Since::Auto(&who),
                None => anyhow::bail!("--since takes me (or auto) or h:ID"),
            };
            let read = if json { crate::handoff::read_since_json } else { crate::handoff::read_since };
            read(&w, p.id, since, kind, a.opt.get("topic").map(String::as_str), a.budget.unwrap_or(DEFAULT_BUDGET))
        }
        Some("read") => match crate::handoff::parse_handle(&rest) {
            Some(id) if json => crate::handoff::show_json(&w, id),
            Some(id) => crate::handoff::show(&w, id),
            None => (if json { crate::handoff::read_json } else { crate::handoff::read })(
                &w,
                p.id,
                kind,
                (!rest.is_empty()).then_some(rest.as_str()),
                a.budget.unwrap_or(DEFAULT_BUDGET),
                a.cursor,
            ),
        },
        Some("pickup") => {
            let id = crate::handoff::parse_handle(&rest).ok_or_else(|| anyhow::anyhow!("pickup needs h:ID"))?;
            let by = a.opt.get("by").cloned().unwrap_or_else(|| whoami(&w));
            crate::handoff::pickup(&w, id, &by)
        }
        _ => anyhow::bail!("{USAGE}"),
    }
}

/// This process's agent identity (`FOXDB_AGENT`).
pub fn me() -> Option<String> {
    std::env::var("FOXDB_AGENT").ok().filter(|s| !s.is_empty())
}

/// Who this command speaks for when it must be someone (takes, read cursors, posts, dispatch
/// parents): `FOXDB_AGENT`, else the session or shell it runs in (`cli-<shell pid>` at worst).
pub fn whoami(c: &rusqlite::Connection) -> String {
    crate::agents::ambient_id(Some(c), "cli")
}

fn opt<'a>(a: &'a Args, k: &str) -> Option<&'a str> {
    a.opt.get(k).map(String::as_str).filter(|s| !s.is_empty())
}

fn opt_n(a: &Args, k: &str) -> anyhow::Result<Option<i64>> {
    opt(a, k).map(|v| v.parse::<i64>().map_err(|_| anyhow::anyhow!("--{k} needs a number"))).transpose()
}

/// `fox agent register|heartbeat|done` and `fox agents`.
pub fn agent(a: &Args) -> anyhow::Result<String> {
    let w = db::open_rw()?;
    let sub = a.pos.get(1).map(String::as_str);
    if a.pos[0] == "agents" {
        crate::agents::refresh(&w)?;
        return crate::agents::list(&w, a.flags.contains("tree"), a.all);
    }
    let id = opt(a, "id").map(String::from).or_else(|| a.pos.get(2).cloned()).or_else(me);
    match sub {
        Some("register") => {
            let harness = if a.harness_set { a.harness.clone() } else { std::env::var("FOXDB_HARNESS").unwrap_or_else(|_| "other".into()) };
            let id = match id {
                Some(i) => i,
                None => crate::agents::next_id(&w, "ag")?,
            };
            let cwd = std::env::current_dir()?;
            let pid = crate::project::memory(&w, &crate::project::locate(&cwd))?.map(|p| p.id);
            let cwd_s = cwd.to_string_lossy().into_owned();
            let parent = opt(a, "parent").map(String::from).or_else(|| std::env::var("FOXDB_PARENT").ok().filter(|s| !s.is_empty()));
            crate::agents::register(
                &w,
                &crate::agents::Reg {
                    id: &id,
                    harness: &harness,
                    model: opt(a, "model"),
                    role: opt(a, "role"),
                    label: opt(a, "label"),
                    parent: parent.as_deref(),
                    project_id: pid,
                    cwd: Some(&cwd_s),
                    pid: opt_n(a, "pid")?,
                    session: opt(a, "session"),
                    transcript: opt(a, "transcript"),
                    ..Default::default()
                },
            )?;
            Ok(format!("{id}\n"))
        }
        Some("heartbeat") => {
            let id = id.ok_or_else(|| anyhow::anyhow!("which agent? pass an id or set FOXDB_AGENT"))?;
            crate::agents::heartbeat(&w, &id)?;
            Ok(String::new())
        }
        Some("done") => {
            let id = id.ok_or_else(|| anyhow::anyhow!("which agent? pass an id or set FOXDB_AGENT"))?;
            let report = opt(a, "report").and_then(crate::handoff::parse_handle);
            crate::agents::finish(&w, &id, opt(a, "status").unwrap_or("done"), report)?;
            Ok(format!("{id} {}\n", opt(a, "status").unwrap_or("done")))
        }
        _ => anyhow::bail!("usage: fox agent register|heartbeat|done"),
    }
}

/// `fox handoff create|render|take|delete`.
pub fn handoff_cmd(a: &Args, cwd: &Path) -> anyhow::Result<String> {
    let w = db::open_rw()?;
    let target = a.pos.get(2).and_then(|h| crate::handoff::parse_handle(h));
    let verb = a.pos.get(1).map(String::as_str);
    if matches!(verb, Some("render" | "take"))
        && let Some(id) = target
    {
        let viewer = project::memory(&w, &project::locate_checkout(cwd))?;
        crate::handoff::require_access(&w, id, viewer.as_ref())?;
    }
    match verb {
        Some("create") => {
            let loc = project::locate_checkout(cwd);
            let p = project::ensure_memory(&w, &loc)?;
            let who = opt(a, "agent").map(String::from).or_else(|| Some(whoami(&w)));
            let reg = who
                .as_deref()
                .and_then(|id| crate::agents::get(&w, id))
                .filter(|agent| agent.project_id.is_some_and(|pid| crate::handoff::allowed_project(&w, Some(&p), pid)));
            let tx = opt(a, "transcript")
                .map(std::path::PathBuf::from)
                .or_else(|| reg.as_ref().and_then(|r| r.transcript.clone()).map(Into::into));
            let spec = crate::packet::Spec {
                goal: opt(a, "goal"),
                state: opt(a, "state"),
                next: opt(a, "next").into_iter().collect(),
                questions: opt(a, "question").into_iter().collect(),
                parent: opt(a, "parent").and_then(crate::handoff::parse_handle),
                agent: who.as_deref(),
                harness: reg.as_ref().map(|r| r.harness.as_str()),
                transcript: tx.as_deref(),
            };
            let id = crate::packet::create(&w, &p, &spec)?;
            let n = crate::packet::render(&w, id, usize::MAX)?.len().div_ceil(4);
            Ok(format!("packet {} (~{n} tokens)\n", crate::handoff::handle(id)))
        }
        Some("render") => {
            let id = target.ok_or_else(|| anyhow::anyhow!("render needs h:ID"))?;
            let h = opt(a, "for").filter(|f| *f != "plain");
            crate::packet::render(&w, id, crate::packet::cap_for(h, a.budget))
        }
        Some("take") => {
            let id = target.ok_or_else(|| anyhow::anyhow!("take needs h:ID"))?;
            let by = opt(a, "by").map(String::from).unwrap_or_else(|| whoami(&w));
            let lease = match opt_n(a, "lease")? {
                Some(s) => Some(s),
                None => Some(crate::mcp::TAKE_LEASE_SECS),
            };
            crate::handoff::take(&w, id, &by, lease)
        }
        Some("delete") => {
            let id = target.ok_or_else(|| anyhow::anyhow!("delete needs h:ID"))?;
            anyhow::ensure!(crate::agents::memory_agent(&w).is_none(), "handoff deletion requires a person at the CLI");
            let viewer = project::memory(&w, &project::locate_checkout(cwd))?.ok_or_else(|| anyhow::anyhow!("not in a project"))?;
            crate::handoff::delete(&w, id, &viewer)?;
            Ok(format!("deleted {}\n", crate::handoff::handle(id)))
        }
        _ => anyhow::bail!("usage: fox handoff create|render|take|delete"),
    }
}

/// `fox lease list|take|release`.
pub fn lease(a: &Args, cwd: &Path) -> anyhow::Result<String> {
    let w = db::open_rw()?;
    let repo = opt(a, "repo").map(std::path::PathBuf::from).unwrap_or_else(|| cwd.to_path_buf());
    let key = crate::agents::repo_key(&repo);
    match a.pos.get(1).map(String::as_str) {
        Some("list") | None => crate::agents::lease_list(&w),
        Some("take") => {
            let who = opt(a, "agent").map(String::from).or_else(me).ok_or_else(|| anyhow::anyhow!("take needs --agent or FOXDB_AGENT"))?;
            let pid = opt_n(a, "pid")?;
            // (Re)register: a done, failed or stale agent would hold a lease that is void at once.
            let known = crate::agents::get(&w, &who);
            crate::agents::register(
                &w,
                &crate::agents::Reg {
                    id: &who,
                    harness: known.as_ref().map(|k| k.harness.as_str()).unwrap_or("other"),
                    role: known.is_none().then_some("writer"),
                    pid,
                    writer: true,
                    ..Default::default()
                },
            )?;
            match crate::agents::lease_take(&w, &key, &who, pid)? {
                Ok(()) => Ok(format!("writer lease on {key} held by {who}\n")),
                Err(h) => anyhow::bail!("writer lease on {key} held by {h}"),
            }
        }
        Some("release") => {
            let n = crate::agents::lease_release(&w, &key, opt(a, "agent"))?;
            Ok(if n > 0 { format!("released {key}\n") } else { format!("no lease on {key}\n") })
        }
        _ => anyhow::bail!("usage: fox lease list|take|release"),
    }
}

/// `fox dispatch`.
pub fn dispatch(a: &Args, cwd: &Path) -> anyhow::Result<String> {
    if !a.harness_set {
        anyhow::bail!("dispatch needs --harness codex|claude|dsh");
    }
    let task = opt(a, "task").map(String::from).unwrap_or_else(|| a.pos.get(1..).map(|v| v.join(" ")).unwrap_or_default());
    let repo = opt(a, "repo").map(std::path::PathBuf::from).unwrap_or_else(|| cwd.to_path_buf());
    let parent = Some(whoami(&db::open_rw()?));
    let s = crate::orch::dispatch(&crate::orch::Dispatch {
        harness: &a.harness,
        task: &task,
        repo: &repo,
        writer: a.flags.contains("writer"),
        label: opt(a, "label"),
        model: opt(a, "model"),
        effort: opt(a, "effort"),
        packet: opt(a, "packet"),
        parent: parent.as_deref(),
        reviewer: a.flags.contains("reviewer"),
    })?;
    Ok(s.line + "\n")
}

/// `fox wait`.
pub fn wait(a: &Args) -> anyhow::Result<crate::orch::Waited> {
    let secs: u64 =
        opt(a, "timeout").map(|t| t.parse().map_err(|_| anyhow::anyhow!("--timeout needs seconds"))).transpose()?.unwrap_or(3600);
    crate::orch::wait(&a.pos[1..], a.flags.contains("any"), std::time::Duration::from_secs(secs))
}

/// `fox switch`.
pub fn switch(a: &Args, cwd: &Path) -> anyhow::Result<crate::orch::SwitchCmd> {
    let paste = opt(a, "for").filter(|f| matches!(*f, "t3" | "dsh"));
    let to = match opt(a, "to") {
        Some(t) => t,
        None if paste.is_some() => "",
        None => anyhow::bail!("switch needs --to codex|claude (or --for t3|dsh)"),
    };
    let tx = opt(a, "transcript").map(std::path::PathBuf::from);
    crate::orch::switch(&crate::orch::Switch {
        to,
        from: opt(a, "from"),
        handoff: opt(a, "handoff").or(a.opt.get("packet").map(String::as_str)),
        agent: opt(a, "agent"),
        session: opt(a, "session"),
        transcript: tx.as_deref(),
        inline: a.flags.contains("inline"),
        cwd,
        exec: a.flags.contains("exec") && paste.is_none(),
        paste,
    })
}

/// `fox mem check`: memory lines that cite code which no longer exists (read-only).
pub fn mem_check(_a: &Args, cwd: &Path) -> anyhow::Result<String> {
    let Some(c) = db::open_ro() else { anyhow::bail!(db::why_no_store()) };
    let Some(p) = project::memory(&c, &project::locate_checkout(cwd))? else { anyhow::bail!("project not indexed; run `fox index`") };
    if !crate::memory::showing(crate::config::get(), &c, Some(&p)) {
        return Ok(String::new());
    }
    let mut text = crate::memcheck::render(&crate::memcheck::check(&c, &crate::fresh::project(&c, cwd)?.unwrap_or_else(|| p.clone()))?);
    text.push_str(&crate::memory::changed(&c, &p, &project::locate_checkout(cwd).root)?);
    Ok(text)
}

pub fn mem_stale(cwd: &Path) -> anyhow::Result<String> {
    if crate::memory::empty_session() {
        return Ok(String::new());
    }
    let loc = project::locate_checkout(cwd);
    Ok(db::read_checkpointed(&db::db_path(), |c| {
        let Some(p) = project::memory(c, &loc)? else { return Ok(String::new()) };
        if !crate::memory::showing(crate::config::get(), c, Some(&p)) {
            return Ok(String::new());
        }
        crate::memstale::report(c, &p)
    })?.unwrap_or_else(|| {
        "The store needs a stable snapshot with a cleared write-ahead log. Close other fox processes, run `fox daemon stop` if the daemon is running, then retry `fox mem stale`.\n".into()
    }))
}

/// `fox drift [doc]` and `fox pack <doc>`.
pub fn docref(a: &Args, cwd: &Path) -> anyhow::Result<String> {
    let c = match db::open_ro() {
        Some(c) => c,
        None => anyhow::bail!(db::why_no_store()),
    };
    let Some(p) = crate::fresh::project(&c, cwd)? else { anyhow::bail!("project not indexed; run `fox index`") };
    let doc = a.pos.get(1).map(|d| {
        let abs = std::fs::canonicalize(cwd.join(d)).unwrap_or_else(|_| cwd.join(d));
        abs.strip_prefix(&p.root).map(|r| r.to_string_lossy().into_owned()).unwrap_or_else(|_| d.clone())
    });
    match (a.pos[0].as_str(), doc) {
        ("drift", Some(d)) => crate::docref::drift(&c, &p, &d),
        ("drift", None) => crate::docref::drift_all(&c, &p),
        ("pack", Some(d)) => crate::docref::pack(&c, &p, &d, a.budget.unwrap_or(4000)),
        _ => anyhow::bail!("{USAGE}"),
    }
}

/// `fox notes`: project notes, their links, backlinks and code anchors.
pub fn notes(a: &Args, cwd: &Path) -> anyhow::Result<String> {
    let Some(c) = db::open_ro() else { anyhow::bail!(db::why_no_store()) };
    let Some(p) = crate::fresh::project(&c, cwd)? else { anyhow::bail!("project not indexed; run `fox index`") };
    let note = a.pos.get(2).map(|d| {
        if d.starts_with("[[") {
            return d.clone();
        }
        let (file, head) = d.split_once('#').map_or((d.as_str(), None), |(f, h)| (f, Some(h)));
        let abs = std::fs::canonicalize(cwd.join(file)).unwrap_or_else(|_| cwd.join(file));
        let rel = abs.strip_prefix(&p.root).map(|r| r.to_string_lossy().into_owned()).unwrap_or_else(|_| file.to_string());
        head.map_or(rel.clone(), |h| format!("{rel}#{h}"))
    });
    let split = |n: &str| n.split_once('#').map_or((n.to_string(), None), |(f, h)| (f.to_string(), Some(h.to_string())));
    match (a.pos.get(1).map(String::as_str), note) {
        (None | Some("list"), _) => crate::notes::list(&c, &p),
        (Some("links"), Some(n)) => {
            let (f, h) = split(&n);
            crate::notes::context(&c, &p, &f, h.as_deref())
        }
        (Some("check"), n) => crate::notes::check(&c, &p, n.as_deref()),
        (Some("read"), Some(n)) => {
            let mode = a.opt.get("mode").map_or("", String::as_str);
            crate::notes::read(&c, &p, &n, mode, a.budget.unwrap_or(4000), a.cursor)
                .unwrap_or_else(|| Err(anyhow::anyhow!("{n} is not a note")))
        }
        _ => anyhow::bail!("{USAGE}"),
    }
}

/// `fox vectors setup [--yes] | build [--project P] | status`: the opt-in vector arm.
pub fn vectors(a: &Args, cwd: &Path) -> anyhow::Result<String> {
    #[cfg(not(feature = "vectors"))]
    {
        let _ = (a, cwd);
        anyhow::bail!("this build has no vector arm (build with --features vectors)")
    }
    #[cfg(feature = "vectors")]
    match a.pos.get(1).map(String::as_str) {
        Some("setup") => {
            use std::io::{BufRead, IsTerminal, Write};
            let plan = crate::vectors::setup_plan();
            if !a.flags.contains("yes") {
                if !std::io::stdin().is_terminal() {
                    anyhow::bail!("{plan}nothing downloaded: run `fox vectors setup --yes` to fetch it");
                }
                print!("{plan}download it? [y/N] ");
                std::io::stdout().flush()?;
                let mut line = String::new();
                std::io::stdin().lock().read_line(&mut line)?;
                if !matches!(line.trim(), "y" | "Y" | "yes") {
                    return Ok("nothing downloaded".into());
                }
            } else {
                print!("{plan}");
            }
            let log = crate::vectors::setup()?;
            Ok(format!(
                "{log}
set `vectors = true` in {} and run `fox vectors build` in a project",
                db::home().join("config.toml").display()
            ))
        }
        Some("build") => {
            if !crate::vectors::model_present() {
                anyhow::bail!("no model yet: run `fox vectors setup` first");
            }
            let c = db::open_rw()?;
            let p = match a.opt.get("project") {
                Some(name) => project::by_name(&c, name)?.ok_or_else(|| anyhow::anyhow!("no project named {name}; see fox status"))?,
                None => crate::fresh::project(&c, cwd)?.ok_or_else(|| anyhow::anyhow!("project not indexed; run `fox index` first"))?,
            };
            let s = crate::vectors::refresh(&c, &p, true)?;
            let mut out = if s.current {
                format!("{}: vector index already current ({} rows)", p.name, s.rows)
            } else {
                format!(
                    "{}: vector index of {} rows ({} files parsed, {} texts embedded) in {} ms",
                    p.name, s.rows, s.parsed, s.embedded, s.ms
                )
            };
            if !crate::config::vectors_on() {
                out += "
the arm is off: set `vectors = true` in config.toml to use it";
            }
            Ok(out)
        }
        Some("status") => match db::open_ro() {
            Some(c) => crate::vectors::status(&c),
            None => Ok(db::why_no_store()),
        },
        _ => anyhow::bail!("usage: fox vectors setup [--yes] | build [--project P] | status"),
    }
}

/// `fox leftovers [remove NAME...|--all]`. Only a person at a terminal can remove.
pub fn leftovers(a: &Args) -> anyhow::Result<String> {
    use std::io::{BufRead, IsTerminal, Write};
    let line = |l: &crate::prune::Leftover| {
        let why = if l.gone { "folder is gone" } else { "temporary folder" };
        let notes = if l.written > 0 { format!(", {} notes, digests and handoffs stay", l.written) } else { String::new() };
        format!("  {}  {}  ({why}, {} files{notes})\n", l.name, l.root, l.files)
    };
    let names = a.pos.get(2..).unwrap_or_default();
    match a.pos.get(1).map(String::as_str) {
        None if !a.all => {
            let Some(c) = db::open_ro() else { return Ok(db::why_no_store()) };
            let found = crate::prune::leftovers(&c)?;
            if found.is_empty() {
                return Ok("no project with a folder that is gone or temporary".into());
            }
            Ok(format!(
                "{}Nothing was removed. A folder on a disk that is not connected looks gone too.\nTo delete their index: fox leftovers remove NAME... (or --all)",
                found.iter().map(line).collect::<String>()
            ))
        }
        Some("remove") if names.is_empty() == a.all => {
            if !std::io::stdin().is_terminal() {
                anyhow::bail!("nothing removed: `fox leftovers remove` asks a person, so run it in a terminal");
            }
            let c = db::open_rw()?;
            anyhow::ensure!(crate::agents::memory_agent(&c).is_none(), "nothing removed: this requires a person at the CLI");
            let mut found = crate::prune::leftovers(&c)?;
            if let Some(name) = names.iter().find(|name| !found.iter().any(|l| l.name == **name)) {
                anyhow::bail!("nothing removed: {name} is not in the list of fox leftovers");
            }
            found.retain(|l| a.all || names.contains(&l.name));
            if found.is_empty() {
                return Ok("nothing to remove".into());
            }
            print!(
                "This deletes the index of:\n{}Files in the folders and saved notes are not touched. Delete the index? [y/N] ",
                found.iter().map(line).collect::<String>()
            );
            std::io::stdout().flush()?;
            let mut answer = String::new();
            std::io::stdin().lock().read_line(&mut answer)?;
            if !matches!(answer.trim(), "y" | "Y" | "yes") {
                return Ok("nothing removed".into());
            }
            let mut out = String::new();
            for l in &found {
                let done = crate::prune::remove_leftover(&c, l.id)?;
                out += &format!("{}: {}\n", l.name, if done { "index removed" } else { "kept, because it is being indexed now" });
            }
            Ok(out)
        }
        _ => anyhow::bail!("usage: fox leftovers | fox leftovers remove NAME...|--all"),
    }
}

/// `fox scip import <index.scip> [--project P] [--trust-mtime]`: the precise tier (see [`crate::scip`]).
pub fn scip(a: &Args, cwd: &Path) -> anyhow::Result<String> {
    let (Some("import"), Some(file)) = (a.pos.get(1).map(String::as_str), a.pos.get(2)) else {
        anyhow::bail!("usage: fox scip import <index.scip> [--project P] [--trust-mtime]")
    };
    let mut c = db::open_rw()?;
    let p = match a.opt.get("project") {
        Some(name) => project::by_name(&c, name)?.ok_or_else(|| anyhow::anyhow!("no project named {name}; see fox status"))?,
        None => crate::fresh::project(&c, cwd)?.ok_or_else(|| anyhow::anyhow!("project not indexed; run `fox index` first"))?,
    };
    let s = crate::scip::import(&mut c, &p, &cwd.join(file), a.flags.contains("trust-mtime"))?;
    let mut out = format!(
        "{}: scip import of {} documents ({} fresh, {} changed since the index was built, {} without text, {} outside the project), {} definitions, {} references; {} tree-sitter references now precise ({} of them were guesses, unresolved or elsewhere) in {} ms",
        p.name, s.documents, s.fresh, s.stale, s.unverified, s.outside, s.definitions, s.references, s.precise, s.upgraded, s.ms
    );
    if s.stale > 0 {
        out.push_str("\nchanged files keep their tree-sitter answers; rebuild the index and import it again to cover them");
    }
    if s.unverified > 0 {
        out.push_str(&format!(
            "\n{} documents carry no text, so nothing proves the index read the files as they are now; they keep their tree-sitter answers. Rebuild with an indexer option that embeds document text, or pass --trust-mtime to trust files not modified after the index file (wrong answers if a file changed while the index was being built, or the index file was copied or touched later)",
            s.unverified
        ));
    }
    Ok(out)
}

const SESSIONS_ON: &str = "When a session of Claude Code or Codex stops, fox stores a digest of it in its own store on this computer:
the first prompt, the last answer, up to 15 file names, up to 10 sentences that state a decision, a failure or a
finding, and failed commands with their error line and the files changed before they passed.
Detected credentials are removed first. The conversation, tool output and thinking are not stored.
Private matters in ordinary words are not recognized. Turn it off with `fox mem sessions off`, remove what is
stored with `fox mem sessions delete`.
";

/// `fox mem sessions [on|off|delete] [--all]`.
fn session_digests(a: &Args, c: &rusqlite::Connection, loc: &project::Located) -> anyhow::Result<String> {
    use crate::memory;
    let p = if a.all { None } else { Some(project::ensure_memory(c, loc)?) };
    let whose = p.as_ref().map_or("all projects".to_string(), |p| p.name.clone());
    match a.pos.get(2).map(String::as_str) {
        Some(what @ ("on" | "off")) => {
            memory::set_enabled(c, p.as_ref(), "sessions", what == "on")?;
            let on = what == "on" && p.as_ref().is_none_or(|p| memory::keeps_sessions(crate::config::get(), c, p));
            Ok(match (what, on) {
                ("on", true) => format!("session digests on for {whose}\n{SESSIONS_ON}"),
                ("on", false) => {
                    format!("set for {whose}, but a store-wide off, memory saving being off or config.toml still turns it off\n")
                }
                _ => format!("session digests off for {whose}; fox mem sessions delete removes the stored ones\n"),
            })
        }
        Some("delete") => {
            let n = crate::sessions::delete(c, p.as_ref().map(|p| p.id))?;
            let next = if p.as_ref().is_some_and(|p| memory::excludes_sessions(crate::config::get(), c, p)) {
                ""
            } else {
                "To keep them from coming back with the next session or fox ingest sessions, run fox mem sessions off in the project.\n"
            };
            Ok(format!("deleted {n} session digests of {whose}\n{next}"))
        }
        None => {
            let on = p.as_ref().is_some_and(|p| memory::keeps_sessions(crate::config::get(), c, p));
            let n: i64 = c.query_row(
                "SELECT COUNT(*) FROM node WHERE kind = 'session' AND (?1 IS NULL OR project_id = ?1)",
                [p.as_ref().map(|p| p.id)],
                |r| r.get(0),
            )?;
            let state =
                if p.is_none() { String::new() } else { format!("session digests are {} for {whose}; ", if on { "on" } else { "off" }) };
            Ok(format!("{state}{n} stored for {whose}\n"))
        }
        _ => anyhow::bail!("usage: fox mem sessions [on|off|delete] [--all]"),
    }
}

/// `fox ingest sessions`.
pub fn ingest(a: &Args) -> anyhow::Result<String> {
    let mut w = db::open_rw()?;
    let since = a.opt.get("since-days").and_then(|d| d.parse::<i64>().ok()).map(|d| (db::now() - d * 86_400) * 1000);
    let claude = a.opt.get("claude").map(std::path::PathBuf::from).unwrap_or_else(crate::sessions::claude_root);
    let codex = a.opt.get("codex").map(std::path::PathBuf::from).unwrap_or_else(crate::sessions::codex_root);
    let t = std::time::Instant::now();
    let st = crate::sessions::ingest_since(&mut w, Some(&claude), Some(&codex), since)?;
    Ok(format!(
        "sessions: {} files seen, {} ingested, {} unchanged or older, {} ms",
        st.files,
        st.sessions,
        st.skipped,
        t.elapsed().as_millis()
    ))
}

pub fn find(a: &Args, cwd: &Path, mut served: Option<Served>) -> anyhow::Result<String> {
    let (pid, out) = search(a, cwd, served.as_mut())?;
    Ok(account(&served, pid, "find", out))
}

/// [`find`] for the files as they are, with what the answer has to say about itself.
pub fn find_fresh(a: &Args, cwd: &Path) -> (anyhow::Result<String>, Option<String>) {
    use crate::fresh;
    let (found, note) = fresh::beside(cwd, fresh::FIRST_WAIT, fresh::CHANGED_WAIT, || search(a, cwd, None));
    (found.map(|(pid, out)| account(&None, pid, "find", out)), note)
}

fn search(a: &Args, cwd: &Path, served: Option<&mut Served>) -> anyhow::Result<(Option<i64>, String)> {
    let q = a.pos[1..].join(" ");
    if q.trim().is_empty() {
        anyhow::bail!("find needs a query\n{USAGE}");
    }
    let loc = project::locate_checkout(cwd);
    let owned;
    let c: &Connection = match &served {
        Some(s) => s.ro,
        None => {
            owned = match db::open_ro() {
                Some(c) => c,
                // A store this read-only process cannot open (an older schema in a sandbox: the
                // lockless open said why on stderr) is not created or migrated from here.
                None if db::rw_forbidden() => anyhow::bail!("cannot read the store at {}", db::db_path().display()),
                None => db::open_rw()?,
            };
            &owned
        }
    };
    let cur = crate::fresh::project(c, cwd)?;
    // A linked worktree got its index before this, or a note that says why not (see `fresh`).
    let can_index = loc.kind != "huge" && loc.linked_root.is_none() && !db::rw_forbidden();
    if can_index {
        match &cur {
            Some(p) if p.indexed_at.is_none() && p.kind != "huge" => {
                spawn_background_index(p, a.no_global);
            }
            None => {
                // Auto-register and index in the background; this query searches everything known.
                if let Ok(w) = db::open_rw()
                    && let Ok(p) = project::ensure(&w, &loc)
                {
                    spawn_background_index(&p, a.no_global);
                }
            }
            _ => {}
        }
    }
    let viewer = project::memory(c, &loc)?;
    let cur = if a.kind == "memory" { viewer.clone() } else { cur };
    let opts = query::FindOpts { kind: &a.kind, all: a.all, budget: a.budget.unwrap_or(DEFAULT_BUDGET), limit: a.limit, offset: a.cursor };
    let out = match served {
        Some(s) => crate::search::find_warm_for(s.warm, c, cur.as_ref(), &q, &opts, viewer.as_ref())?,
        None => crate::search::find_warm_for(&mut crate::search::Warm::default(), c, cur.as_ref(), &q, &opts, viewer.as_ref())?,
    };
    Ok((cur.map(|p| p.id), out))
}

pub fn code(a: &Args, cwd: &Path, served: Option<Served>) -> anyhow::Result<String> {
    let sym = a.pos[1..].join(" ");
    let owned;
    let c: &Connection = match &served {
        Some(s) => s.ro,
        None => {
            let Some(o) = db::open_ro() else { anyhow::bail!(db::why_no_store()) };
            owned = o;
            &owned
        }
    };
    let Some(p) = crate::fresh::project_of(c, cwd, &sym)? else { anyhow::bail!("project not indexed; run `fox index`") };
    let o =
        code::CodeOpts { rel: &a.rel, depth: a.depth, budget: a.budget.unwrap_or(DEFAULT_BUDGET), cursor: a.cursor, fallback: a.fallback };
    if a.rel == "path" {
        let out = crate::tscode::callpath::run(c, &p, &sym, a.opt.get("to").map(String::as_str), o.budget)?;
        return Ok(account(&served, Some(p.id), "code path", out));
    }
    if a.flags.contains("json") && !sym.trim().is_empty() && matches!(a.rel.as_str(), "callers" | "impact") {
        let mut graph = crate::code_json::Graph::default();
        code::run_graph(c, &p, &sym, &o, &mut graph)?;
        let out = graph.render(&sym, o.rel, o.cursor, o.budget)?;
        return Ok(account(&served, Some(p.id), &format!("code {}", a.rel), out));
    }
    // These reports use live source outside the database cache epoch.
    let codanna_live = crate::config::get().codanna && crate::codanna::mirror_ready(&p);
    let cacheable = served.is_some()
        && !matches!(a.rel.as_str(), "src" | "callers" | "refs" | "impact" | "implementors")
        && !codanna_live
        && !a.fallback
        && (a.rel != "callees"
            || !c
                .prepare_cached(
                    "SELECT 1 FROM ts_file WHERE project_id = ?1 AND lang IN ('javascript', 'typescript', 'tsx', 'python') LIMIT 1",
                )?
                .exists([p.id])?);
    let mut served = served;
    let out = match served.as_mut() {
        Some(s) if cacheable => {
            let key = format!("code|{}|{}|{}|{}|{}|{sym}", p.id, a.rel, a.depth, o.budget, a.cursor);
            s.warm.cached(c, key, || code::run(c, &p, &sym, &o))?
        }
        _ => code::run(c, &p, &sym, &o)?,
    };
    // Per-session "already sent" for the big readers, when the caller names its session.
    let out = match (a.rel.as_str(), a.session.as_deref()) {
        ("src" | "outline", Some(session)) => match served.as_ref().and_then(|s| s.rw) {
            Some(w) => crate::spare::filter_db(w, Some(session), &sym, out, a.fresh),
            None if db::rw_forbidden() => out,
            None => match db::open_rw() {
                Ok(w) => crate::spare::filter_db(&w, Some(session), &sym, out, a.fresh),
                Err(_) => out,
            },
        },
        _ => out,
    };
    Ok(account(&served, Some(p.id), &format!("code {}", a.rel), out))
}

/// `fox packet "<question>"`: the current project's, or `--project P`'s.
pub fn question_packet(a: &Args, cwd: &Path) -> anyhow::Result<String> {
    let q = a.pos[1..].join(" ");
    if q.trim().is_empty() {
        anyhow::bail!("packet needs a question\n{USAGE}");
    }
    let Some(c) = db::open_ro() else { anyhow::bail!(db::why_no_store()) };
    let p = match opt(a, "project") {
        Some(n) => project::by_name(&c, n)?.ok_or_else(|| anyhow::anyhow!("no indexed project named {n:?}"))?,
        None => crate::fresh::project(&c, cwd)?.ok_or_else(|| anyhow::anyhow!("project not indexed; run `fox index`"))?,
    };
    crate::qpacket::run(&c, &p, &q, a.budget.unwrap_or(crate::qpacket::DEFAULT_BUDGET))
}

/// `fox eval retrieval`: score a query set against the indexed repo; `--gate` exits non-zero
/// (through the error) when recall@5 or MRR of any query type fell below the baseline's.
pub fn eval(a: &Args, cwd: &Path) -> anyhow::Result<String> {
    if a.pos.get(1).map(String::as_str) != Some("retrieval") {
        anyhow::bail!("usage: fox eval retrieval --set FILE [--repo DIR] [--limit K] [--json] [--gate BASELINE]");
    }
    let set_path = a.opt.get("set").ok_or_else(|| anyhow::anyhow!("--set FILE is required"))?;
    let set = crate::eval::load(Path::new(set_path))?;
    let repo = a.opt.get("repo").map(std::path::PathBuf::from).unwrap_or_else(|| cwd.to_path_buf());
    let c = db::open_ro().ok_or_else(|| anyhow::anyhow!(db::why_no_store()))?;
    let p = crate::fresh::project(&c, &repo)?
        .ok_or_else(|| anyhow::anyhow!("{} is not indexed: run `fox index` there first", repo.display()))?;
    let k = if a.limit == 20 { 50 } else { a.limit.max(1) };
    let r = crate::eval::run(&c, &p, &set, k)?;
    let mut out = if a.flags.contains("json") { serde_json::to_string_pretty(&r)? + "\n" } else { crate::eval::render(&r) };
    if let Some(g) = a.opt.get("gate") {
        let text = std::fs::read_to_string(g).map_err(|e| anyhow::anyhow!("cannot read {g}: {e}"))?;
        let base: crate::eval::Report = serde_json::from_str(&text).map_err(|e| anyhow::anyhow!("{g} is not an eval report: {e}"))?;
        let bad = crate::eval::regressions(&r, &base);
        if !bad.is_empty() {
            anyhow::bail!("{out}quality gate failed against {g}:\n  {}", bad.join("\n  "));
        }
        if !a.flags.contains("json") {
            out += &format!("quality gate passed against {g}\n");
        }
    }
    Ok(out)
}

/// `fox swarm run <plan.toml> [--no-wait] [--timeout SECS]` and `fox swarm status <swarm>`.
/// `run` ends with exit code 3 while tasks are still running and 4 when one failed, was
/// skipped, or the review panel rejected (see `main`).
pub fn swarm(a: &Args, _cwd: &Path) -> anyhow::Result<String> {
    match a.pos.get(1).map(String::as_str) {
        Some("status") => {
            let which = a.pos.get(2).ok_or_else(|| anyhow::anyhow!("usage: fox swarm status <swarm id or name>"))?;
            crate::swarm::status(&db::open_rw()?, which)
        }
        _ => anyhow::bail!("usage: fox swarm run <plan.toml> [--no-wait] [--timeout SECS] | fox swarm status <swarm>"),
    }
}

/// `fox crew up|ls|attach|down`: native interactive sessions, one per worktree and pane (crew.rs).
pub fn crew(a: &Args, cwd: &Path) -> anyhow::Result<String> {
    let backend = a.opt.get("backend").map(String::as_str);
    crate::crew::run(&a.pos, &a.harness, backend, a.opt.get("model").map(String::as_str), cwd)
}

/// `fox swarm run`.
pub fn swarm_run(a: &Args) -> anyhow::Result<crate::swarm::Outcome> {
    let plan = a.pos.get(2).ok_or_else(|| anyhow::anyhow!("usage: fox swarm run <plan.toml> [--no-wait] [--timeout SECS]"))?;
    let secs: u64 =
        opt(a, "timeout").map(|t| t.parse().map_err(|_| anyhow::anyhow!("--timeout needs seconds"))).transpose()?.unwrap_or(6 * 3600);
    crate::swarm::run(Path::new(plan), a.flags.contains("no-wait"), std::time::Duration::from_secs(secs))
}
