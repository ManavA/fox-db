//! `fox why`: what led to a definition, newest first: the commits that changed its lines, the
//! agent session behind a commit, and the decisions, handoffs, notes and docs that name it.
//! Everything that comes from Git, notes, docs or sessions passes [`clean`].

use crate::code_json::Coverage;
use crate::handoff::iso;
use crate::project::Project;
use crate::query::clip;
use anyhow::{Result, bail};
use rusqlite::Connection;
use serde::Serialize;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

const DEFAULT_BUDGET: usize = 1000;
const COMMITS_MAX: usize = 50;
const LOG_TIME: Duration = Duration::from_secs(3);
const GIT_TIME: Duration = Duration::from_secs(1);
const DOC_BYTES_MAX: usize = 32 << 20;
/// Doc files whose last commit is looked up.
const DOC_DATES_MAX: usize = 100;

#[derive(Debug, Clone, Serialize)]
pub struct Target {
    pub handle: Option<String>,
    pub name: String,
    pub path: String,
    pub line: i64,
    pub end_line: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct Session {
    pub handle: String,
    pub title: String,
    pub harness: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Event {
    pub at: Option<String>,
    pub kind: &'static str,
    pub id: String,
    pub title: String,
    pub detail: Option<String>,
    #[serde(rename = "match")]
    pub matched: &'static str,
    pub session: Option<Session>,
}

#[derive(Serialize)]
pub struct Why {
    pub version: u8,
    pub target: Target,
    pub events: Vec<Event>,
    pub(crate) coverage: Coverage,
    pub next_cursor: Option<usize>,
    #[serde(skip)]
    total: usize,
}

/// `text` fit to print: secrets redacted, e-mail addresses removed, home directories shown as `~`.
pub(crate) fn clean(text: &str) -> String {
    static RE: std::sync::OnceLock<(regex::Regex, regex::Regex)> = std::sync::OnceLock::new();
    let (mail, home) = RE.get_or_init(|| {
        (
            regex::Regex::new(r"<?\b[A-Za-z0-9._%+\-]+@[A-Za-z0-9\-]+(?:\.[A-Za-z0-9\-]+)*\.[A-Za-z]{2,}\b>?").unwrap(),
            regex::Regex::new(r"/(?:home|Users)/[^/\s:'\x22`]+").unwrap(),
        )
    });
    let mut t = crate::redact::redact(&mail.replace_all(text, "[e-mail]"));
    if let Some(h) = std::env::var("HOME").ok().filter(|h| h.len() > 1) {
        t = t.replace(&h, "~");
    }
    home.replace_all(&t, "~").into_owned()
}

fn one_line(s: &str, n: usize) -> String {
    clip(&s.split_whitespace().collect::<Vec<_>>().join(" "), n)
}

pub(crate) struct Output {
    pub text: String,
    ok: bool,
    pub timed_out: bool,
}

/// Run git in `root` for at most `limit`; what it printed until then is kept.
pub(crate) fn git(root: &Path, args: &[&str], limit: Duration) -> Result<Output> {
    let mut child = crate::gitsnap::command(root)
        .args(["-c", "core.quotePath=false", "--literal-pathspecs"])
        .args(args)
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut pipe = child.stdout.take().expect("piped");
    let reader = std::thread::spawn(move || {
        let mut out = vec![];
        let _ = pipe.read_to_end(&mut out);
        out
    });
    let end = Instant::now() + limit;
    let mut timed_out = false;
    while !reader.is_finished() {
        if Instant::now() > end {
            child.kill()?;
            timed_out = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    let ok = child.wait()?.success();
    let out = reader.join().unwrap_or_default();
    Ok(Output { text: String::from_utf8_lossy(&out).into_owned(), ok, timed_out })
}

/// Every definition of `text` as (qualified name, first line, last line), prototypes last.
fn definitions(path: &str, text: &str) -> Vec<(String, i64, i64)> {
    let Some(lang) = crate::lang::for_path(path) else { return vec![] };
    let parsed = crate::tsindex::extract(lang, text.as_bytes());
    let mut v: Vec<_> = parsed
        .defs
        .iter()
        .enumerate()
        .map(|(i, d)| {
            let name = parsed.container_of(i).map_or_else(|| d.name.clone(), |c| format!("{c}.{}", d.name));
            (d.decl, name, i64::from(d.line), i64::from(d.end_line))
        })
        .collect();
    v.sort_by_key(|d| d.0);
    v.into_iter().map(|(_, name, line, end)| (name, line, end)).collect()
}

/// The definition named `name`, the one nearest to `line` when the file has several.
fn nearest(defs: &[(String, i64, i64)], name: &str, line: i64) -> Option<(i64, i64)> {
    defs.iter().filter(|d| d.0 == name).min_by_key(|d| (d.1 - line).abs()).map(|d| (d.1, d.2))
}

struct Found {
    target: Target,
    /// The whole file is the target, or one line outside every definition.
    whole_file: bool,
    /// Definitions of the same short name in the index.
    same_name: usize,
}

fn read(root: &Path, rel: &str) -> Option<String> {
    crate::guard::read_text(root, rel, crate::tsindex::MAX_FILE as usize, false)
}

/// `what` as a file of the checkout and a line, when it names one.
fn as_file(root: &Path, cwd: &Path, what: &str) -> Option<(String, Option<i64>)> {
    let (path, line) = match what.rsplit_once(':') {
        Some((p, l)) if l.parse::<i64>().is_ok_and(|l| l > 0) => (p, l.parse().ok()),
        _ => (what, None),
    };
    // A bare word is a name first: `fox why build` means the function.
    if line.is_none() && !path.contains(['/', '.']) {
        return None;
    }
    [cwd.join(path), root.join(path)].into_iter().find_map(|p| {
        let abs = std::fs::canonicalize(p).ok().filter(|p| p.is_file())?;
        Some((abs.strip_prefix(root).ok()?.to_string_lossy().into_owned(), line))
    })
}

fn find(c: &Connection, p: &Project, root: &Path, cwd: &Path, what: &str) -> Result<Found> {
    if let Some((path, line)) = as_file(root, cwd, what) {
        let Some(text) = read(root, &path) else { bail!("cannot read {path}") };
        let defs = definitions(&path, &text);
        if let Some(line) = line
            && let Some((name, a, b)) = defs.iter().filter(|d| d.1 <= line && line <= d.2).min_by_key(|d| d.2 - d.1)
        {
            let same = crate::tscode::resolve(c, p.id, name.rsplit('.').next().unwrap_or(name))?;
            let handle = same.iter().filter(|s| s.path == path && s.qname() == *name).min_by_key(|s| (s.line - a).abs()).map(|s| s.h());
            let target = Target { handle, name: name.clone(), path, line: *a, end_line: *b };
            return Ok(Found { target, whole_file: false, same_name: same.len() });
        }
        let lines = text.lines().count().max(1) as i64;
        if line.is_some_and(|l| l > lines) {
            bail!("{path} has {lines} lines");
        }
        let handle = c
            .query_row("SELECT id FROM node WHERE project_id = ?1 AND kind = 'file' AND path = ?2", rusqlite::params![p.id, path], |r| {
                r.get(0)
            })
            .ok()
            .map(|id| crate::query::handle("file", id));
        let (line, end_line) = line.map_or((1, lines), |l| (l, l));
        return Ok(Found { target: Target { handle, name: path.clone(), path, line, end_line }, whole_file: true, same_name: 1 });
    }
    let swift = crate::code::resolve(c, p.id, what)?;
    let first = swift.iter().find_map(|s| Some((s.h(), s.qname(), s.path.clone()?, s.line, s.line)));
    let (first, same_name) = match first {
        Some(s) => (Some(s), swift.len()),
        None => {
            let v = crate::map::definitions_named(c, p.id, what)?;
            (v.first().map(|s| (s.h(), s.qname(), s.path.clone(), s.line, s.end_line)), v.len())
        }
    };
    let Some((handle, name, path, line, end_line)) = first else { bail!("no definition or file named {what} in the index") };
    let (line, end_line) =
        read(root, &path).and_then(|t| nearest(&definitions(&path, &t), &name, line)).unwrap_or((line, end_line.max(line)));
    Ok(Found { target: Target { handle: Some(handle), name, path, line, end_line }, whole_file: false, same_name })
}

/// How a text refers to the target.
#[derive(Clone, Copy, PartialEq)]
enum Mention {
    /// By name, on this line of the text.
    Symbol(usize),
    /// The file only.
    File(usize),
    /// The name as an ordinary word, with nothing that ties it to this code.
    Ordinary,
    None,
}

struct Names<'a> {
    /// The short name; None when the target is a file.
    name: Option<&'a str>,
    path: &'a str,
    /// The file's own name, when no other indexed file has it.
    file: Option<&'a str>,
    /// Words that tie an ordinary word to this definition: its container and its file's stem.
    ties: Vec<&'a str>,
}

/// Byte offsets where `word` stands alone in `text`: no word character next to it, nor any of `glue`.
fn whole<'t>(text: &'t str, word: &'t str, glue: &'t [char]) -> impl Iterator<Item = usize> + 't {
    let part = move |c: char| c.is_alphanumeric() || c == '_' || glue.contains(&c);
    text.match_indices(word)
        .map(|m| m.0)
        .filter(move |&i| !text[..i].chars().next_back().is_some_and(part) && !text[i + word.len()..].chars().next().is_some_and(part))
}

impl Names<'_> {
    fn mention(&self, text: &str) -> Mention {
        let line = |i: usize| text[..i].matches('\n').count();
        let path = whole(text, self.path, &['/', '-']).next();
        let file = path.or_else(|| whole(text, self.file?, &['/', '-', '.']).next());
        let Some(name) = self.name else { return file.map_or(Mention::None, |i| Mention::File(line(i))) };
        // `run` or `open` is also English. It names the definition when it is written as code, or
        // next to the file or type it belongs to.
        let plain = name.chars().all(|c| c.is_ascii_lowercase());
        let as_code = |i: usize| {
            let (before, after) = (&text[..i], &text[i + name.len()..]);
            before.ends_with(['`', '.', ':']) || after.starts_with(['`', '(']) || after.starts_with("::")
        };
        let mut hits = whole(text, name, &[]).peekable();
        let first = hits.peek().copied();
        let tied = !plain || file.is_some() || self.ties.iter().any(|t| *t != name && whole(text, t, &[]).next().is_some());
        match (if tied { first } else { hits.find(|&i| as_code(i)) }, file, first) {
            (Some(i), _, _) => Mention::Symbol(line(i)),
            (None, Some(i), _) => Mention::File(line(i)),
            (None, None, Some(_)) => Mention::Ordinary,
            _ => Mention::None,
        }
    }
}

struct Row {
    /// Unix seconds; None sorts last.
    at: Option<i64>,
    event: Event,
}

fn row(at: Option<i64>, kind: &'static str, id: String, title: &str, detail: Option<String>, symbol: bool) -> Row {
    let event = Event {
        at: at.map(iso),
        kind,
        id,
        title: one_line(title, 160),
        detail: detail.map(|d| one_line(&d, 240)).filter(|d| !d.is_empty()),
        matched: if symbol { "symbol" } else { "file" },
        session: None,
    };
    Row { at, event }
}

/// What to show under a title: the line that names the target, or what follows the title when
/// the title itself does.
fn detail(text: &str, title: &str, line: usize) -> Option<String> {
    let hit = text.lines().nth(line).unwrap_or("").trim();
    if hit.is_empty() || title.contains(hit) || hit.contains(title.trim()) {
        let rest = text.lines().skip(line + 1).map(str::trim).filter(|l| !l.is_empty()).collect::<Vec<_>>().join(" ");
        return Some(rest).filter(|r| !r.is_empty());
    }
    Some(hit.to_string())
}

struct Gather<'a> {
    c: &'a Connection,
    p: &'a Project,
    root: &'a Path,
    names: Names<'a>,
    found: &'a Found,
    /// Every project of this repository: the main checkout and worktrees with their own index.
    ids: Vec<i64>,
    roots: Vec<PathBuf>,
    common: Option<PathBuf>,
    rows: Vec<Row>,
    notes: Vec<String>,
    ordinary: usize,
}

impl Gather<'_> {
    /// Add `row` for a text that refers to the target.
    fn text(&mut self, at: Option<i64>, kind: &'static str, id: String, title: &str, text: &str, cites_file: bool) {
        let (line, symbol) = match self.names.mention(text) {
            Mention::Symbol(l) => (Some(l), true),
            Mention::File(l) => (Some(l), false),
            Mention::Ordinary if !cites_file => {
                self.ordinary += 1;
                return;
            }
            Mention::None if !cites_file => return,
            _ => (None, false),
        };
        let detail = line.and_then(|l| detail(text, title, l));
        self.rows.push(row(at, kind, id, title, detail, symbol));
    }

    fn commits(&mut self) -> Result<()> {
        let t = &self.found.target;
        if self.common.is_none() {
            self.notes.push("This project is not a Git repository, so there are no commits to read.".into());
            return Ok(());
        }
        let short = self.names.name.unwrap_or(&t.path);
        let whole = self.found.whole_file && t.line == 1 && read(self.root, &t.path).is_none_or(|s| s.lines().count() as i64 == t.end_line);
        let head = git(self.root, &["show", "--no-ext-diff", "--no-textconv", &format!("HEAD:{}", t.path)], GIT_TIME)?;
        if head.timed_out {
            self.notes.push(format!("Git took too long to read {}; its commits are not listed.", t.path));
            return Ok(());
        }
        let now = read(self.root, &t.path);
        let mut range = None;
        if whole {
            if !head.ok {
                self.notes.push(format!("{} is not committed yet.", t.path));
                return Ok(());
            }
        } else if self.found.whole_file {
            if now.as_deref() != Some(head.text.as_str()) {
                self.notes.push(format!("{} differs from HEAD, so the commits of line {} are not known.", t.path, t.line));
                return Ok(());
            }
            range = Some((t.line, t.end_line));
        } else {
            let lines = |text: &str, (a, b): (i64, i64)| -> Vec<String> {
                text.lines().skip(a as usize - 1).take((b - a + 1) as usize).map(String::from).collect()
            };
            let here = now.as_deref().and_then(|text| Some(lines(text, nearest(&definitions(&t.path, text), &t.name, t.line)?)));
            let then = nearest(&definitions(&t.path, &head.text), &t.name, t.line).filter(|_| head.ok);
            match (then, here) {
                (Some(r), here) => {
                    if here != Some(lines(&head.text, r)) {
                        self.notes.push(format!("`{short}` has uncommitted changes."));
                    }
                    range = Some(r);
                }
                (None, Some(_)) => {
                    self.notes.push(format!("`{short}` is not committed yet."));
                    return Ok(());
                }
                (None, None) => {
                    self.notes.push(format!("Fox did not find `{short}` in {}, so its commits are not listed.", t.path));
                    return Ok(());
                }
            }
        }
        let limit = format!("-n{}", COMMITS_MAX + 1);
        let mut args = vec!["log", "--no-color", "--no-ext-diff", "--no-textconv", "--format=%x1e%H%x1f%at%x1f%s%x1f%b%x1d", &limit];
        let lines = range.map(|(a, b)| format!("-L{a},{b}:{}", t.path));
        match &lines {
            Some(l) => args.extend(["-s", l.as_str(), "HEAD"]),
            None => args.extend(["HEAD", "--", &t.path]),
        }
        let log = git(self.root, &args, LOG_TIME)?;
        if log.timed_out {
            self.notes.push(format!("Git log stopped after {} seconds; older commits are missing.", LOG_TIME.as_secs()));
        } else if !log.ok {
            self.notes.push("Git log failed, so commits are missing.".into());
        }
        // A record cut off by the time limit has no end mark.
        let records: Vec<&str> = log.text.split('\x1e').filter_map(|r| r.split_once('\x1d').map(|r| r.0)).collect();
        if records.len() > COMMITS_MAX {
            self.notes.push(format!("Only the newest {COMMITS_MAX} commits are read."));
        }
        if self.common.as_ref().is_some_and(|d| d.join("shallow").exists()) {
            self.notes.push("This is a shallow clone: its oldest commit seems to add every line it holds.".into());
        }
        for record in records.into_iter().take(COMMITS_MAX) {
            let mut f = record.splitn(4, '\x1f');
            let (Some(id), Some(at), Some(subject), Some(body)) = (f.next(), f.next(), f.next(), f.next()) else { continue };
            let trailer = |l: &str| l.split_once(": ").is_some_and(|(k, _)| k.contains('-') && !k.contains(' '));
            let first = body.trim().split("\n\n").next().unwrap_or("");
            let first = first.lines().filter(|l| !trailer(l)).collect::<Vec<_>>().join(" ");
            self.rows.push(row(at.parse().ok(), "commit", id.into(), &clean(subject), Some(clean(&first)), range.is_some()));
        }
        Ok(())
    }

    fn sessions(&mut self) -> Result<()> {
        struct Past {
            session: Session,
            window: Option<(i64, i64)>,
            names_file: bool,
            linked: bool,
        }
        let last: Option<i64> = self.c.query_row(
            "SELECT max(updated_at) FROM node WHERE project_id IN (SELECT id FROM project) AND kind = 'session'",
            [],
            |r| r.get(0),
        )?;
        let Some(last) = last else {
            self.notes.push("No agent sessions were ever ingested; run `fox ingest sessions`.".into());
            return Ok(());
        };
        self.notes.push(format!("The newest agent session in the store was ingested at {}; later ones are not read.", iso(last)));
        let mut q = self.c.prepare(
            "SELECT n.id, n.project_id, n.name, n.source, n.meta FROM node n JOIN project p ON p.id = n.project_id
             WHERE n.kind = 'session' AND (p.kind = 'global' OR n.project_id IN (SELECT value FROM json_each(?1))) ORDER BY n.key",
        )?;
        let rows: Vec<(i64, i64, String, String, String)> = q
            .query_map([serde_json::to_string(&self.ids)?], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let mut repo_of: HashMap<String, (bool, PathBuf, Option<PathBuf>)> = HashMap::new();
        let mut past = vec![];
        for (id, pid, name, harness, meta) in rows {
            let meta: serde_json::Value = serde_json::from_str(&meta).unwrap_or_default();
            let Some(cwd) = meta["cwd"].as_str() else { continue };
            let (ours, top, spelled) = repo_of.entry(cwd.to_string()).or_insert_with(|| {
                let at = Path::new(cwd);
                let ours = self.common.is_some() && crate::project::locate(at).common_dir == self.common;
                let top = crate::map::checkout_root(at, &self.p.root);
                let spelled = crate::project::as_spelled(&top, at);
                (ours, top, spelled)
            });
            if !*ours && !self.ids.contains(&pid) {
                continue;
            }
            let path = self.names.path;
            let names_file = meta["anchors"].as_array().into_iter().flatten().filter_map(|a| a.as_str()).any(|a| {
                let a = a.rsplit_once(':').filter(|(_, l)| l.parse::<u64>().is_ok()).map_or(a, |x| x.0);
                let file = Path::new(cwd).join(a);
                [Some(&*top), spelled.as_ref()].into_iter().flatten().any(|root| file == root.join(path))
            });
            let window = meta["started"].as_str().and_then(seconds).zip(meta["ended"].as_str().and_then(seconds));
            let handle = crate::query::handle("session", id);
            let session = Session { handle: handle.clone(), title: one_line(&clean(&name), 100), harness };
            let said = clean(&format!("{name}\n{}", meta["last"].as_str().unwrap_or("")));
            let before = self.rows.len();
            self.text(window.map(|w| w.1), "session", handle, &session.title, &said, names_file);
            if let Some(r) = self.rows.get_mut(before) {
                r.event.session = Some(session.clone());
            }
            past.push(Past { session, window, names_file, linked: false });
        }
        for r in self.rows.iter_mut().filter(|r| r.event.kind == "commit") {
            let Some(at) = r.at else { continue };
            let mut fits = past.iter_mut().filter(|s| s.names_file && s.window.is_some_and(|(a, b)| a <= at && at <= b));
            if let (Some(one), None) = (fits.next(), fits.next()) {
                one.linked = true;
                r.event.session = Some(one.session.clone());
            }
        }
        // The commit already shows a session that only touched the file.
        let shown: HashSet<&str> = past.iter().filter(|s| s.linked).map(|s| s.session.handle.as_str()).collect();
        self.rows.retain(|r| r.event.kind != "session" || r.event.matched == "symbol" || !shown.contains(r.event.id.as_str()));
        for r in self.rows.iter_mut().filter(|r| r.event.kind == "session") {
            r.event.session = None;
        }
        Ok(())
    }

    fn board(&mut self) -> Result<()> {
        let mut q = self.c.prepare(
            "SELECT id, kind, title, body, created_at, evidence FROM handoff
             WHERE project_id IN (SELECT value FROM json_each(?1)) AND scope IS NOT 'snapshot' ORDER BY id",
        )?;
        let mut rows = q.query([serde_json::to_string(&self.ids)?])?;
        while let Some(r) = rows.next()? {
            let (id, kind, title, body): (i64, String, String, String) = (r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?);
            let kind = match kind.as_str() {
                "decision" => "decision",
                "packet" | "report" | "request" | "claim" => "handoff",
                _ => "note",
            };
            let evidence: String = r.get::<_, Option<String>>(5)?.unwrap_or_default();
            let cites = evidence.split_whitespace().any(|e| {
                e.split(':').next() == Some(self.names.path)
                    || e.strip_prefix("f:").and_then(|h| i64::from_str_radix(h, 16).ok()).is_some_and(|id| self.is_file(id))
            });
            let (title, body) = (clean(&title), clean(&body));
            let text = if body.starts_with(title.trim()) { body } else { format!("{title}\n{body}") };
            self.text(Some(r.get(4)?), kind, crate::handoff::handle(id), &title, &text, cites);
        }
        Ok(())
    }

    fn is_file(&self, id: i64) -> bool {
        self.c
            .query_row("SELECT path FROM node WHERE id = ?1 AND kind = 'file'", [id], |r| r.get::<_, String>(0))
            .is_ok_and(|p| p == self.names.path)
    }

    fn notes(&mut self) -> Result<()> {
        let dirs: Vec<String> = self.roots.iter().map(|r| crate::memcheck::claude_dir_name(r)).collect();
        let mut q = self.c.prepare(
            "SELECT n.id, n.name, n.mtime, n.meta FROM node n JOIN project p ON p.id = n.project_id
             WHERE n.kind = 'memory' AND (n.source = 'note'
                    AND (json_extract(n.meta, '$.durable') IS NULL OR (json_extract(n.meta, '$.person') IS NOT NULL AND json_extract(n.meta, '$.external') = 0))
                    AND n.project_id IN (SELECT value FROM json_each(?1))
                OR p.kind = 'global' AND json_extract(n.meta, '$.claude_project') IN (SELECT value FROM json_each(?2)))
             ORDER BY n.key",
        )?;
        let mut rows = q.query([serde_json::to_string(&self.ids)?, serde_json::to_string(&dirs)?])?;
        while let Some(r) = rows.next()? {
            let (id, name, mtime, meta): (i64, String, Option<i64>, String) = (r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?);
            let meta: serde_json::Value = serde_json::from_str(&meta).unwrap_or_default();
            let at = meta["ts"].as_i64().or(mtime.map(|ms| ms / 1000));
            let text = clean(meta["text"].as_str().unwrap_or(""));
            self.text(at, "note", crate::query::handle("memory", id), &clean(&name), &text, false);
        }
        Ok(())
    }

    fn docs(&mut self) -> Result<()> {
        type Section = (String, i64, i64, i64, String, String);
        let mut q = self.c.prepare(
            "SELECT path, line, COALESCE(end_line, line), id, kind, COALESCE(json_extract(meta, '$.title'), name) FROM node
             WHERE project_id = ?1 AND kind IN ('doc_section', 'milestone') AND path IS NOT NULL ORDER BY path, line",
        )?;
        let mut files: BTreeMap<String, Vec<Section>> = BTreeMap::new();
        for s in q.query_map([self.p.id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))? {
            let s: Section = s?;
            files.entry(s.0.clone()).or_default().push(s);
        }
        let (mut bytes, mut skipped, mut moved) = (0, 0, 0);
        let first = self.rows.len();
        let mut hits: Vec<String> = vec![];
        for (path, sections) in files {
            let text = if bytes < DOC_BYTES_MAX { read(&self.p.root, &path) } else { None };
            let Some(text) = text else {
                skipped += 1;
                continue;
            };
            bytes += text.len();
            if !text.contains(self.names.name.unwrap_or(self.names.path)) && !self.names.file.is_some_and(|f| text.contains(f)) {
                continue;
            }
            let lines: Vec<&str> = text.lines().collect();
            for (_, line, end, id, kind, title) in sections {
                let (from, to) = (line.max(1) as usize - 1, (end as usize).min(lines.len()));
                if from >= to || !lines[from].contains(title.as_str()) {
                    moved += 1;
                    continue;
                }
                let title = format!("{} ({path}:{line})", clean(&title));
                self.text(None, "doc", crate::query::handle(&kind, id), &title, &clean(&lines[from..to].join("\n")), false);
                hits.resize(self.rows.len() - first, path.clone());
            }
        }
        if skipped > 0 {
            self.notes.push(format!("{skipped} doc files were not read (too large, unreadable or past the size limit)."));
        }
        if moved > 0 {
            self.notes.push(format!("{moved} doc sections moved since the last index and were not read; run `fox index`."));
        }
        // A doc is as old as its last commit; one Git call finds them all.
        let mut wanted: Vec<&str> = hits.iter().map(String::as_str).collect();
        wanted.dedup();
        wanted.truncate(DOC_DATES_MAX);
        if self.common.is_none() || wanted.is_empty() {
            return Ok(());
        }
        let log =
            git(&self.p.root, &[&["log", "--no-color", "--format=%x1e%at", "--name-only", "HEAD", "--"], &wanted[..]].concat(), GIT_TIME)?;
        let mut dates: HashMap<&str, i64> = HashMap::new();
        for record in log.text.split('\x1e') {
            let mut l = record.lines();
            let Some(at) = l.next().and_then(|t| t.parse().ok()) else { continue };
            l.filter(|p| !p.is_empty()).for_each(|p| {
                dates.entry(p).or_insert(at);
            });
        }
        for (r, path) in self.rows[first..].iter_mut().zip(&hits) {
            r.at = dates.get(path.as_str()).copied();
            r.event.at = r.at.map(iso);
        }
        Ok(())
    }
}

/// `2026-12-03T10:00:00(.123)Z` as unix seconds.
fn seconds(t: &str) -> Option<i64> {
    let (date, time) = t.strip_suffix('Z')?.split_once('T')?;
    let mut d = date.splitn(3, '-').map(|n| n.parse::<i64>().ok());
    let (y, m, day) = (d.next()??, d.next()??, d.next()??);
    let mut h = time.split('.').next()?.splitn(3, ':').map(|n| n.parse::<i64>().ok());
    let (h, min, s) = (h.next()??, h.next()??, h.next()??);
    // days-from-civil (Howard Hinnant)
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + day - 1;
    let days = era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468;
    Some(days * 86_400 + h * 3600 + min * 60 + s)
}

/// Fixed order of the rows, so pages never overlap: the newest row of each kind that names the
/// target (decisions first), then the other rows that name it, then those that name only the file.
fn arrange(mut rows: Vec<Row>) -> Vec<Row> {
    const KINDS: [&str; 6] = ["decision", "commit", "handoff", "note", "session", "doc"];
    let kind = |r: &Row| KINDS.iter().position(|k| *k == r.event.kind).unwrap_or(KINDS.len());
    // Stable: commits of one second keep Git's order, notes the order they were stored in.
    rows.sort_by_key(|r| (r.event.matched != "symbol", std::cmp::Reverse(r.at)));
    let mut seen = HashSet::new();
    let (mut first, rest): (Vec<Row>, Vec<Row>) = rows.into_iter().partition(|r| r.event.matched == "symbol" && seen.insert(r.event.kind));
    first.sort_by_key(kind);
    first.extend(rest);
    first
}

/// Why `what` looks the way it does: at most `limit` events from `cursor` that fit `budget`.
pub fn run(c: &Connection, p: &Project, cwd: &Path, what: &str, limit: usize, budget: usize, cursor: usize) -> Result<Why> {
    let root = crate::map::checkout_root(cwd, &p.root);
    let found = find(c, p, &root, cwd, what)?;
    let t = &found.target;
    let common = crate::project::locate(&root).common_dir;
    let mut q = c.prepare("SELECT id, root, git_common_dir FROM project ORDER BY id")?;
    let (mut ids, mut roots) = (vec![p.id], vec![p.root.clone()]);
    for row in q.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?)))? {
        let (id, root, key) = row?;
        let ours =
            common.as_ref().zip(key).is_some_and(|(dir, key)| Path::new(&key) == dir || Path::new(&key).starts_with(dir.join("worktrees")));
        if ours && id != p.id {
            ids.push(id);
            roots.push(root.into());
        }
    }
    let file = t.path.rsplit('/').next().unwrap_or(&t.path);
    let same_file: i64 = c.query_row(
        "SELECT count(*) FROM node WHERE project_id = ?1 AND kind = 'file' AND (path = ?2 OR substr(path, -length(?2) - 1) = '/' || ?2)",
        rusqlite::params![p.id, file],
        |r| r.get(0),
    )?;
    let mut parts = t.name.rsplit('.');
    let name = (!found.whole_file).then(|| parts.next().unwrap_or(&t.name));
    let mut ties: Vec<&str> = vec![];
    if !found.whole_file {
        ties.extend(parts.next());
        ties.extend(file.split('.').next().filter(|s| !matches!(*s, "" | "mod" | "lib" | "main" | "index" | "__init__")));
    }
    let names = Names { name, path: &t.path, file: (same_file == 1).then_some(file), ties };
    let mut g = Gather { c, p, root: &root, names, found: &found, ids, roots, common, rows: vec![], notes: vec![], ordinary: 0 };
    if let Some(name) = name.filter(|_| found.same_name > 1) {
        g.notes.push(format!(
            "{} definitions match `{name}`; this answer is about {}:{}, and a note that names it may mean another.",
            found.same_name, t.path, t.line
        ));
    }
    g.commits()?;
    if !crate::memory::empty_session() {
        g.sessions()?;
        g.board()?;
        let memory = crate::project::memory(c, &crate::project::locate_checkout(&root))?;
        if crate::memory::showing(crate::config::get(), c, memory.as_ref()) {
            g.notes()?;
        }
    }
    g.docs()?;
    if g.ordinary > 0 {
        let (n, use_it) = if g.ordinary == 1 { ("1 text", "uses") } else { (&*format!("{} texts", g.ordinary), "use") };
        g.notes.push(format!(
            "{n} {use_it} `{}` as an ordinary word and {} left out.",
            name.unwrap_or(file),
            if g.ordinary == 1 { "was" } else { "were" }
        ));
    }
    let (notes, rows) = (g.notes, arrange(g.rows));
    let total = rows.len();
    let mut page = vec![];
    let mut bytes = 0;
    for r in rows.into_iter().skip(cursor).take(limit.max(1)) {
        bytes += serde_json::to_string(&r.event)?.len() + 1;
        if bytes > budget.clamp(32, 4000) * 4 && !page.is_empty() {
            break;
        }
        page.push(r);
    }
    page.sort_by_key(|r| std::cmp::Reverse(r.at));
    let next = cursor + page.len();
    Ok(Why {
        version: 1,
        target: found.target,
        events: page.into_iter().map(|r| r.event).collect(),
        coverage: Coverage { complete: notes.is_empty(), notes },
        next_cursor: (next < total).then_some(next),
        total,
    })
}

pub fn render(w: &Why) -> String {
    let t = &w.target;
    let mut out = format!("{}  {}:{}-{}  {}\n", t.name, t.path, t.line, t.end_line, t.handle.as_deref().unwrap_or("(not indexed)"));
    let saved = |e: &Event| !matches!(e.kind, "commit" | "doc");
    if w.events.iter().any(|e| saved(e) || e.session.is_some()) {
        out.push_str(&format!("{}\n", crate::memory::HEADING));
    }
    for e in &w.events {
        let text = |s: &str| if saved(e) { crate::memory::quote(s) } else { s.to_string() };
        let id = if e.kind == "commit" { &e.id[..e.id.len().min(10)] } else { &e.id };
        let only = if e.matched == "file" { "  (file only)" } else { "" };
        out.push_str(&format!("{} {} {id}  {}{only}\n", e.at.as_deref().map_or("undated   ", |a| &a[..10]), e.kind, text(&e.title)));
        if let Some(d) = &e.detail {
            out.push_str(&format!("    {}\n", text(d)));
        }
        if let Some(s) = &e.session {
            out.push_str(&format!("    likely session {} {}: {}\n", s.handle, s.harness, crate::memory::quote(&s.title)));
        }
    }
    if w.events.is_empty() {
        out.push_str("nothing recorded\n");
    }
    if let Some(n) = w.next_cursor {
        out.push_str(&format!("+{} more · cursor={n}\n", w.total - n));
    }
    for n in &w.coverage.notes {
        out.push_str(&format!("note: {n}\n"));
    }
    out
}

/// `fox why <symbol | path[:line]> [--limit N] [--budget N] [--cursor N] [--json]`.
pub fn cli(a: &crate::cli::Args, cwd: &Path) -> Result<String> {
    let Some(c) = crate::db::open_ro() else { bail!(crate::db::why_no_store()) };
    let Some(p) = crate::fresh::project(&c, cwd)? else { bail!("project not indexed; run `fox index`") };
    let w = run(&c, &p, cwd, &a.pos[1], a.limit, a.budget.unwrap_or(DEFAULT_BUDGET), a.cursor)?;
    if a.flags.contains("json") {
        return Ok(serde_json::to_string(&w)?);
    }
    Ok(render(&w))
}
