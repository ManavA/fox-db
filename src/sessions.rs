//! Read-only ingest of Claude Code and Codex session transcripts, so one harness can find what
//! another did. Transcripts are opened read-only (`.jsonl`, or `.jsonl.zst` for Codex) and never
//! written. Each becomes one `session` node holding a digest, not a dump: the first real prompt,
//! the last answer, up to 15 file anchors, turn count and dates, and up to 10 decision rows (see
//! [`Decisions`]). Everything is redacted first.
//!
//! - Claude: `~/.claude/projects/<project>/<session>.jsonl` and `<session>/subagents/*.jsonl`
//!   (root override `FOXDB_CLAUDE_PROJECTS`).
//! - Codex: `~/.codex/sessions/YYYY/MM/DD/rollout-*.jsonl[.zst]` (override `FOXDB_CODEX_SESSIONS`).

use crate::{db, project, query, redact};
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::Value;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

const TITLE_MAX: usize = 160;
const LAST_MAX: usize = 1_200;
const ANCHORS_MAX: usize = 15;
const DECISIONS_MAX: usize = 10;
const DECISION_MAX: usize = 220;
const CITES_MAX: usize = 4;
/// Digest format; a stored digest of an older one is digested again even when its file is unchanged.
const DIGEST_VERSION: i64 = 8;
/// A bigger transcript is left to `fox ingest sessions`: a stop must not wait for it.
const STOP_MAX: u64 = 64 << 20;
const FIXES_MAX: usize = 4;
/// Lines longer than this are tool output or blobs; skipped unparsed.
const LINE_MAX: usize = 1 << 20;

#[derive(Debug, Default)]
pub struct Digest {
    pub harness: &'static str,
    pub sid: String,
    pub cwd: Option<String>,
    pub started: Option<String>,
    pub ended: Option<String>,
    pub turns: usize,
    pub title: String,
    pub last: String,
    pub anchors: Vec<String>,
    pub parent: Option<String>,
    pub decisions: Vec<Decision>,
}

/// A decision-shaped sentence of a session and the paths and names it cites, verbatim: citations
/// are resolved against the index only when shown.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Decision {
    #[serde(rename = "k")]
    pub kind: String,
    #[serde(rename = "t")]
    pub text: String,
    #[serde(rename = "c", default, skip_serializing_if = "Vec::is_empty")]
    pub cites: Vec<String>,
}

#[derive(Debug, Default)]
pub struct Stats {
    pub files: usize,
    pub sessions: usize,
    pub skipped: usize,
}

fn open(path: &Path) -> Option<Box<dyn BufRead>> {
    let f = std::fs::File::open(path).ok()?;
    if path.extension().is_some_and(|e| e == "zst") {
        let d = ruzstd::decoding::StreamingDecoder::new(f).ok()?;
        Some(Box::new(BufReader::new(d)))
    } else {
        Some(Box::new(BufReader::new(f)))
    }
}

/// Lines as JSON values; oversized or broken lines are skipped.
fn json_lines(r: Box<dyn BufRead>) -> impl Iterator<Item = Value> {
    let mut r = r;
    let mut buf = Vec::new();
    std::iter::from_fn(move || {
        loop {
            buf.clear();
            let n = (&mut r).take(LINE_MAX as u64 + 1).read_until(b'\n', &mut buf).ok()?;
            if n == 0 {
                return None;
            }
            if n > LINE_MAX {
                // Drain the rest of this line.
                let mut sink = Vec::new();
                let _ = r.read_until(b'\n', &mut sink);
                continue;
            }
            if let Ok(v) = serde_json::from_slice::<Value>(&buf) {
                return Some(v);
            }
        }
    })
}

fn is_noise_prompt(t: &str) -> bool {
    let t = t.trim_start();
    t.is_empty() || t.starts_with('<') || t.starts_with("Caveat:") || t.starts_with("[Request interrupted")
}

fn clip_redacted(s: &str, n: usize) -> String {
    let s = redact::redact(s.trim());
    let one: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    query::clip(&one, n)
}

struct Anchors {
    cwd: Option<String>,
    v: Vec<String>,
}

impl Anchors {
    fn add(&mut self, p: &str) {
        let p = p.trim();
        if p.is_empty() || p.len() > 300 {
            return;
        }
        let rel = match &self.cwd {
            Some(c) => p.strip_prefix(c.as_str()).map(|r| r.trim_start_matches('/')).unwrap_or(p),
            None => p,
        };
        if !rel.is_empty() && !self.v.iter().any(|x| x == rel) && self.v.len() < ANCHORS_MAX {
            self.v.push(rel.to_string());
        }
    }
    /// `path:line` mentions in prose.
    fn scan(&mut self, text: &str) {
        static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
        let re = RE.get_or_init(|| regex::Regex::new(r"\b([A-Za-z0-9_\-./]+\.[A-Za-z0-9]{1,6}:\d+)").unwrap());
        for m in re.captures_iter(text) {
            self.add(&m[1]);
        }
    }
}

/// Decision rows by lexical cues, no model: sentences outside code fences that state a decision, a
/// failure or a finding (a prompt's are `asked`), plus the final answer's first sentence (`outcome`).
/// Narration ("Let me ...") and questions are skipped. A session keeps the [`DECISIONS_MAX`] best by
/// cue, citation, final answer and lateness, in transcript order.
#[derive(Default)]
struct Decisions {
    cwd: Option<String>,
    /// The root of the checkout holding the cwd, and the cwd's path below it (`""` at the root).
    checkout: Option<(String, String)>,
    /// That root as the cwd spells it, which differs when the cwd goes through a symlink.
    spelled: Option<String>,
    /// (score, order, (message, first sentence of it), decision)
    cands: Vec<(i32, usize, (usize, bool), Decision)>,
    msg: usize,
}

const NARRATION: &[&str] = &[
    "let me",
    "let's",
    "i'll",
    "i will",
    "i'm going",
    "now ",
    "now,",
    "next,",
    "first,",
    "okay",
    "ok,",
    "good",
    "great",
    "perfect",
    "hmm",
];

/// Proposals and rejected options read like decisions but are not.
const HYPOTHETICAL: &[&str] = &[
    "if ",
    "we could",
    "you could",
    "could ",
    "would ",
    "option",
    "i suggest",
    "i recommend",
    "i'd ",
    "maybe",
    "perhaps",
    "alternatively",
    "consider",
];

/// The root of the checkout holding `cwd` and `cwd`'s path below it.
fn checkout_of(cwd: &str) -> Option<(String, String)> {
    let loc = project::locate_checkout(Path::new(cwd));
    let top = loc.linked_root.unwrap_or(loc.root);
    let cwd = std::fs::canonicalize(cwd).unwrap_or_else(|_| PathBuf::from(cwd));
    let sub = cwd.strip_prefix(&top).ok()?.to_str()?.to_string();
    Some((top.to_str()?.to_string(), sub))
}

fn cue(lower: &str) -> Option<(&'static str, i32)> {
    static RE: std::sync::OnceLock<[(regex::Regex, &str, i32); 3]> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| {
        let r = |p: &str| regex::Regex::new(p).unwrap();
        [
            (
                r(r"\b(decided|decision|decide|chose|choose|going with|switch(ed)? to|instead of|rather than|from now on|opt-in|we (will|keep|use|drop)|keep (it|the)|never|must|should not|do not|don't)\b"),
                "decision",
                3,
            ),
            (r(r"\b(root cause|fail(s|ed|ing|ure)?|does ?n[o']t work|did ?n[o']t work|broke|broken|regress(ed|ion)|crash(es|ed)?|panic(s|ked)?|revert(ed)?|flaky|bug)\b"), "failure", 3),
            (r(r"\b(found|turns out|because|caused by|the cause|confirmed|verified|measured|fixed|shows? that|which means)\b"), "finding", 2),
        ]
    });
    re.iter().find(|(r, _, _)| r.is_match(lower)).map(|(_, k, s)| (*k, *s))
}

/// Paths (with or without `:line`) and backticked names a sentence cites.
pub(crate) fn cites_of(s: &str) -> Vec<String> {
    let (paths, names) = cite_parts(s);
    let mut v: Vec<String> = vec![];
    for x in paths.into_iter().chain(names) {
        if v.len() < CITES_MAX && !v.contains(&x) {
            v.push(x);
        }
    }
    v
}

/// The paths and the code-shaped backticked names in `s`. A path ends at a space, a quote,
/// a bracket or sentence punctuation: `src/a.rs.bak` and `src/a.rs~` are not `src/a.rs`.
fn cite_parts(s: &str) -> (Vec<String>, Vec<String>) {
    static RE: std::sync::OnceLock<(regex::Regex, regex::Regex)> = std::sync::OnceLock::new();
    let (path, name) = RE.get_or_init(|| {
        (
            regex::Regex::new(
                r"(?:^|[\s`(\[])((?:~?/)?(?:[A-Za-z0-9_\-.]+/)*[A-Za-z0-9_\-.]*[A-Za-z0-9_\-]\.[A-Za-z][A-Za-z0-9]{0,5}(?::\d+)?)",
            )
            .unwrap(),
            regex::Regex::new(r"`([A-Za-z_][A-Za-z0-9_]*(?:(?:::|\.)[A-Za-z_][A-Za-z0-9_]*)*)(?:\(\))?`").unwrap(),
        )
    });
    let ends = |rest: &str| {
        let mut c = rest.chars();
        match c.next() {
            None => true,
            Some('.' | ',' | ';' | '!' | '?') => c.next().is_none_or(|n| n.is_whitespace() || "`)]\"'".contains(n)),
            Some(n) => n.is_whitespace() || "`)]\"':".contains(n),
        }
    };
    let paths = path
        .captures_iter(s)
        .filter_map(|m| m.get(1))
        .filter(|m| {
            // After `:line` a range or list may follow (`:12-20`, `:12,40`); after a file name
            // anything but an end would extend the name.
            let lined = m.as_str().rsplit_once(':').is_some_and(|(_, l)| l.bytes().all(|b| b.is_ascii_digit()));
            let rest = &s[m.end()..];
            let ok = if lined { !rest.starts_with(|c: char| c.is_ascii_alphanumeric()) } else { ends(rest) };
            ok && (m.as_str().contains('/') || m.as_str().contains(':'))
        })
        .map(|m| m.as_str().to_string())
        .collect();
    // Names shaped like code only: a plain word in backticks is as often a label as a symbol.
    let names = name
        .captures_iter(s)
        .filter(|m| {
            let n = &m[1];
            n.contains(['_', '.', ':']) || n.chars().skip(1).any(|c| c.is_ascii_uppercase()) || m[0].ends_with("()`")
        })
        .map(|m| m[1].to_string())
        .collect();
    (paths, names)
}

/// Sentences of one line: cut after `.`, `!` or `?` followed by a space and a capital or backtick.
fn sentences(line: &str) -> Vec<&str> {
    let b = line.as_bytes();
    let mut out = vec![];
    let mut start = 0;
    for i in 0..b.len().saturating_sub(2) {
        if matches!(b[i], b'.' | b'!' | b'?') && b[i + 1] == b' ' && (b[i + 2].is_ascii_uppercase() || b[i + 2] == b'`') {
            out.push(&line[start..=i]);
            start = i + 2;
        }
    }
    out.push(&line[start..]);
    out
}

impl Decisions {
    fn set_cwd(&mut self, cwd: &str) {
        self.cwd = Some(cwd.to_string());
        self.checkout = checkout_of(cwd);
        let top = self.checkout.as_ref().and_then(|(top, _)| project::as_spelled(Path::new(top), Path::new(cwd)));
        self.spelled = top.and_then(|t| t.to_str().map(String::from));
    }

    /// A cited path relative to the checkout root; none outside it. A relative path in a session
    /// below the root can mean either, so it keeps both readings, `<cwd part>/<path>|<path>`, and
    /// recall links it only when exactly one of them is a file.
    fn rooted(&self, cite: &str) -> Option<String> {
        let (top, sub) = self.checkout.as_ref()?;
        let clean = |p: &str| (!p.split('/').any(|x| x.is_empty() || x == "." || x == "..")).then(|| p.to_string());
        if cite.starts_with('/') {
            let below = |root: &str| cite.strip_prefix(root)?.strip_prefix('/');
            clean(below(top).or_else(|| below(self.spelled.as_deref()?))?)
        } else if cite.starts_with('~') {
            None
        } else {
            let rel = clean(cite.trim_start_matches("./"))?;
            Some(if sub.is_empty() { rel } else { format!("{sub}/{rel}|{rel}") })
        }
    }

    /// Keep paths below the working directory relative and mask external paths.
    fn shown(&self, s: &str) -> String {
        let s = match self.cwd.as_deref().filter(|c| c.len() > 1) {
            Some(c) => s.replace(&format!("{}/", c.trim_end_matches('/')), ""),
            None => s.to_string(),
        };
        crate::recall::hide_private_paths(&s)
    }

    fn scan(&mut self, text: &str, user: bool) {
        self.msg += 1;
        let text = redact::redact(text);
        let (mut fenced, mut opened) = (false, false);
        for line in text.lines() {
            let t = line.trim();
            if t.starts_with("```") || t.starts_with("~~~") {
                fenced = !fenced;
                continue;
            }
            if fenced || t.starts_with('|') || t.starts_with('<') {
                continue;
            }
            let t = t.trim_start_matches(['#', '>', '-', '*', '+', ' ']);
            let t = t.trim_start_matches(|c: char| c.is_ascii_digit()).trim_start_matches(['.', ')']).trim();
            let t = t.replace("**", "");
            for raw in sentences(&t) {
                let raw = raw.trim().trim_matches('*').trim();
                let s = self.shown(raw);
                let lower = s.to_lowercase().replace('\u{2019}', "'");
                if s.chars().count() < 20
                    || s.ends_with('?')
                    || s.ends_with(':')
                    || NARRATION.iter().chain(HYPOTHETICAL).any(|n| lower.starts_with(n))
                {
                    continue;
                }
                // A message's first sentence is its outcome when it has no cue; only the final
                // answer's is kept (see `finish`).
                let first = !std::mem::replace(&mut opened, true);
                let (kind, mut score) = match cue(&lower) {
                    Some((k, sc)) => (if user { "asked" } else { k }, sc),
                    None if first && !user => ("outcome", 0),
                    None => continue,
                };
                let (paths, names) = cite_parts(raw);
                let mut cites: Vec<String> = vec![];
                for x in paths.iter().filter_map(|p| self.rooted(p)).chain(names) {
                    if cites.len() < CITES_MAX && !cites.contains(&x) {
                        cites.push(x);
                    }
                }
                score += i32::from(!cites.is_empty()) - i32::from(user);
                let order = self.cands.len();
                let text: String = query::clip(&s.split_whitespace().collect::<Vec<_>>().join(" "), DECISION_MAX);
                self.cands.push((score, order, (self.msg, first), Decision { kind: kind.to_string(), text, cites }));
            }
        }
    }

    /// The kept rows. Sentences of message `last` (the final answer) score one more, and its
    /// first sentence is always kept.
    fn finish(mut self, last: usize) -> Vec<Decision> {
        self.cands.retain(|c| c.3.kind != "outcome" || c.2.0 == last);
        for c in self.cands.iter_mut().filter(|c| c.2.0 == last) {
            c.0 += if c.2.1 { 10 } else { 1 };
        }
        self.cands.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)));
        let mut seen = std::collections::HashSet::new();
        self.cands.retain(|c| seen.insert(c.3.text.clone()));
        self.cands.truncate(DECISIONS_MAX);
        self.cands.sort_by_key(|c| c.1);
        self.cands.into_iter().map(|c| c.3).collect()
    }
}

/// Failed commands and what was edited before the same command passed. The output itself is not
/// kept, only the line that names the error.
#[derive(Default)]
struct Runs {
    calls: HashMap<String, String>,
    /// Command, error line, files edited since.
    open: Vec<(String, String, Vec<String>)>,
    fixed: Vec<Decision>,
}

impl Runs {
    fn call(&mut self, id: &str, command: &str) {
        // Redacted whole: a credential cut in half is no longer recognized.
        let command = redact::redact(command).split_whitespace().collect::<Vec<_>>().join(" ");
        if !command.is_empty() {
            self.calls.insert(id.into(), command);
        }
    }

    fn edited(&mut self, file: &str) {
        for (_, _, files) in &mut self.open {
            if !files.iter().any(|f| f == file) {
                files.push(file.into());
            }
        }
    }

    fn result(&mut self, id: &str, failed: bool, output: &str) {
        let Some(command) = self.calls.remove(id) else { return };
        let before = self.open.iter().position(|o| o.0 == command);
        if failed {
            let named = |l: &&str| ["error", "failed", "panicked", "exception", "not found"].iter().any(|w| l.to_lowercase().contains(w));
            let pick = |text: &str| {
                let line = text.lines().map(str::trim).find(named).or_else(|| crate::memory::error_line(text));
                line.map(String::from)
            };
            // With the lines around it: a line break may split a credential.
            let around = |line: &str| {
                let lines: Vec<&str> = output.lines().collect();
                let at = lines.iter().position(|l| l.trim() == line).unwrap_or(0);
                redact::redact(&lines[at.saturating_sub(1)..lines.len().min(at + 4)].join("\n"))
            };
            let line = pick(output).map(|line| pick(&around(&line)).unwrap_or(line)).map(|line| redact::redact(&line));
            let line = line.unwrap_or_else(|| "no message".into());
            match before {
                Some(i) => self.open[i].1 = line,
                None => self.open.push((command, line, vec![])),
            }
        } else if let Some(i) = before {
            let (command, line, files) = self.open.remove(i);
            // Passing without a change says nothing about the cause.
            if !files.is_empty() {
                let shown = files.iter().take(CITES_MAX).cloned().collect::<Vec<_>>();
                let text = format!(
                    "`{}` failed with \"{}\" and passed after changes to {}",
                    query::clip(&command, 80),
                    query::clip(&line, 120),
                    shown.join(", ")
                );
                self.fixed.push(Decision { kind: "fixed".into(), text, cites: shown });
            }
        }
    }

    /// The last fixes, then what still failed at the end.
    fn finish(self, dec: &Decisions) -> Vec<Decision> {
        let still = self.open.into_iter().rev().take(1).map(|(command, line, _)| Decision {
            kind: "failure".into(),
            text: format!("`{}` still failed at the end with \"{}\"", query::clip(&command, 80), query::clip(&line, 120)),
            cites: vec![],
        });
        let skip = self.fixed.len().saturating_sub(FIXES_MAX - 1);
        let rows = self.fixed.into_iter().skip(skip).chain(still);
        let clean = |s: &str| clip_redacted(&dec.shown(&redact::redact(s)), 2 * DECISION_MAX);
        rows.map(|d| Decision { text: clean(&d.text), cites: d.cites.iter().filter_map(|c| dec.rooted(c)).collect(), ..d }).collect()
    }
}

/// The text of a tool result: a string, or blocks with a `text`.
fn result_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => blocks.iter().filter_map(|b| b["text"].as_str()).collect::<Vec<_>>().join("\n"),
        _ => v["output"].as_str().unwrap_or("").into(),
    }
}

pub fn digest_claude(path: &Path) -> Option<Digest> {
    let mut d = Digest { harness: "claude", ..Default::default() };
    let mut runs = Runs::default();
    let mut anchors = Anchors { cwd: None, v: vec![] };
    let (mut dec, mut last_msg) = (Decisions::default(), 0);
    for v in json_lines(open(path)?) {
        let ty = v["type"].as_str().unwrap_or("");
        if ty != "user" && ty != "assistant" {
            continue;
        }
        if d.sid.is_empty()
            && let Some(s) = v["sessionId"].as_str()
        {
            d.sid = s.to_string();
        }
        if d.cwd.is_none()
            && let Some(c) = v["cwd"].as_str()
        {
            d.cwd = Some(c.to_string());
            anchors.cwd = Some(c.to_string());
            dec.set_cwd(c);
        }
        if let Some(t) = v["timestamp"].as_str() {
            if d.started.is_none() {
                d.started = Some(t.to_string());
            }
            d.ended = Some(t.to_string());
        }
        let content = &v["message"]["content"];
        if ty == "user" {
            if v["isMeta"] == true {
                continue;
            }
            for r in content.as_array().into_iter().flatten().filter(|b| b["type"] == "tool_result") {
                let failed = r["is_error"] == true || crate::hook::command_failure(&r["content"]).is_some();
                runs.result(r["tool_use_id"].as_str().unwrap_or(""), failed, &result_text(&r["content"]));
            }
            if let Some(t) = content.as_str()
                && !is_noise_prompt(t)
            {
                d.turns += 1;
                if d.title.is_empty() {
                    d.title = clip_redacted(t, TITLE_MAX);
                }
                dec.scan(t, true);
            }
            continue;
        }
        for block in content.as_array().into_iter().flatten() {
            match block["type"].as_str() {
                Some("text") => {
                    if let Some(t) = block["text"].as_str().filter(|t| !t.trim().is_empty()) {
                        d.last = t.to_string();
                        anchors.scan(t);
                        dec.scan(t, false);
                        last_msg = dec.msg;
                    }
                }
                // A subagent's final report is the input of its hand-back tool call.
                Some("tool_use") if block["name"] == "SubagentHandback" => {
                    if let Some(t) = block["input"]["message"].as_str().filter(|t| !t.trim().is_empty()) {
                        d.last = t.to_string();
                        anchors.scan(t);
                        dec.scan(t, false);
                        last_msg = dec.msg;
                    }
                }
                Some("tool_use") => {
                    if let (Some(id), Some(command)) = (block["id"].as_str(), block["input"]["command"].as_str()) {
                        runs.call(id, command);
                    }
                    if let (Some("Edit" | "Write" | "MultiEdit"), Some(file)) =
                        (block["name"].as_str(), block["input"]["file_path"].as_str())
                    {
                        runs.edited(file);
                    }
                    for k in ["file_path", "path", "notebook_path"] {
                        if let Some(p) = block["input"][k].as_str() {
                            anchors.add(p);
                        }
                    }
                }
                _ => {}
            }
        }
    }
    if d.sid.is_empty() {
        d.sid = path.file_stem()?.to_string_lossy().into_owned();
    }
    d.last = clip_redacted(&d.last, LAST_MAX);
    d.anchors = anchors.v.iter().map(|a| redact::redact(a)).collect();
    let fixes = runs.finish(&dec);
    d.decisions = dec.finish(last_msg);
    d.decisions.extend(fixes);
    (d.turns > 0 || !d.last.is_empty()).then_some(d)
}

/// The text blocks of a Codex message item, without injected context blocks.
fn item_text(item: &Value) -> String {
    let blocks = item["content"].as_array().into_iter().flatten().filter_map(|b| b["text"].as_str());
    blocks.filter(|t| !is_noise_prompt(t)).collect::<Vec<_>>().join("\n")
}

pub fn digest_codex(path: &Path) -> Option<Digest> {
    let mut d = Digest { harness: "codex", ..Default::default() };
    let mut anchors = Anchors { cwd: None, v: vec![] };
    let (mut dec, mut last_msg) = (Decisions::default(), 0);
    let mut prev: [(String, bool); 2] = Default::default();
    let mut runs = Runs::default();
    for v in json_lines(open(path)?) {
        if let Some(t) = v["timestamp"].as_str() {
            if d.started.is_none() {
                d.started = Some(t.to_string());
            }
            d.ended = Some(t.to_string());
        }
        let p = &v["payload"];
        match (v["type"].as_str().unwrap_or(""), p["type"].as_str().unwrap_or("")) {
            // A forked thread's file goes on with its parent's own `session_meta` and history.
            ("session_meta", _) if d.sid.is_empty() => {
                let sub = &p["source"]["subagent"];
                if sub["other"] == "guardian" {
                    return None;
                }
                if let Some(id) = p["id"].as_str() {
                    d.sid = id.to_string();
                }
                if let Some(c) = p["cwd"].as_str() {
                    d.cwd = Some(c.to_string());
                    anchors.cwd = Some(c.to_string());
                    dec.set_cwd(c);
                }
                if let Some(parent) = [p, sub, &sub["thread_spawn"]].into_iter().find_map(|v| v["parent_thread_id"].as_str()) {
                    d.parent = Some(parent.to_string());
                }
            }
            ("event_msg", kind @ ("user_message" | "agent_message" | "item_completed")) => {
                // Newer rollouts carry the turns as `item_completed` UserMessage / AgentMessage items.
                let (user, text, item) = match (kind, p["item"]["type"].as_str()) {
                    ("item_completed", Some(t @ ("UserMessage" | "AgentMessage"))) => (t == "UserMessage", item_text(&p["item"]), true),
                    ("user_message" | "agent_message", _) => {
                        (kind == "user_message", p["message"].as_str().unwrap_or("").to_string(), false)
                    }
                    _ => continue,
                };
                // Some rollouts log a turn both ways: the copy in the other format repeats the
                // previous text of its role. A repeat in the same format is a new turn.
                let (last, last_item) = std::mem::replace(&mut prev[usize::from(user)], (text.clone(), item));
                if last == text && last_item != item {
                    continue;
                }
                if user {
                    if !is_noise_prompt(&text) {
                        d.turns += 1;
                        if d.title.is_empty() {
                            d.title = clip_redacted(&text, TITLE_MAX);
                        }
                        dec.scan(&text, true);
                    }
                } else if !text.trim().is_empty() {
                    anchors.scan(&text);
                    dec.scan(&text, false);
                    last_msg = dec.msg;
                    d.last = text;
                }
            }
            ("event_msg", "task_complete") => {
                if let Some(t) = p["last_agent_message"].as_str().filter(|t| !t.trim().is_empty() && t.trim() != d.last.trim()) {
                    anchors.scan(t);
                    dec.scan(t, false);
                    last_msg = dec.msg;
                    d.last = t.to_string();
                }
            }
            ("response_item", "custom_tool_call") | ("response_item", "function_call") => {
                let input = p["input"].as_str().or_else(|| p["arguments"].as_str()).unwrap_or("");
                let args: Value = serde_json::from_str(input).unwrap_or_default();
                let command = args["cmd"].as_str().map(String::from).or_else(|| match &args["command"] {
                    Value::Array(words) => words.last().and_then(Value::as_str).map(String::from),
                    other => other.as_str().map(String::from),
                });
                if let (Some(id), Some(command)) = (p["call_id"].as_str(), command) {
                    runs.call(id, &command);
                }
                for l in input.lines() {
                    for pre in ["*** Update File: ", "*** Add File: ", "*** Delete File: "] {
                        if let Some(f) = l.strip_prefix(pre) {
                            runs.edited(f);
                            anchors.add(f);
                        }
                    }
                }
            }
            ("response_item", "function_call_output" | "custom_tool_call_output") => {
                let text = result_text(&p["output"]);
                let nested = serde_json::from_str::<Value>(&text).ok().filter(Value::is_object);
                let failed = match &nested {
                    Some(v) => v["metadata"]["exit_code"].as_i64().is_some_and(|code| code != 0),
                    None => crate::hook::command_failure(&Value::String(text.clone())).is_some(),
                };
                runs.result(
                    p["call_id"].as_str().unwrap_or(""),
                    failed,
                    nested.as_ref().and_then(|v| v["output"].as_str()).unwrap_or(&text),
                );
            }
            _ => {}
        }
    }
    if d.sid.is_empty() {
        d.sid = path.file_name()?.to_string_lossy().trim_end_matches(".zst").trim_end_matches(".jsonl").to_string();
    }
    d.last = clip_redacted(&d.last, LAST_MAX);
    d.anchors = anchors.v.iter().map(|a| redact::redact(a)).collect();
    let fixes = runs.finish(&dec);
    d.decisions = dec.finish(last_msg);
    d.decisions.extend(fixes);
    (d.turns > 0 || !d.last.is_empty()).then_some(d)
}

fn home() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
}

pub fn claude_root() -> PathBuf {
    std::env::var_os("FOXDB_CLAUDE_PROJECTS").map(PathBuf::from).unwrap_or_else(|| home().join(".claude/projects"))
}

pub fn codex_root() -> PathBuf {
    std::env::var_os("FOXDB_CODEX_SESSIONS").map(PathBuf::from).unwrap_or_else(|| home().join(".codex/sessions"))
}

fn claude_files(root: &Path) -> Vec<PathBuf> {
    let mut v = vec![];
    for proj in std::fs::read_dir(root).into_iter().flatten().flatten() {
        let pd = proj.path();
        for e in std::fs::read_dir(&pd).into_iter().flatten().flatten() {
            let p = e.path();
            if p.extension().is_some_and(|x| x == "jsonl") {
                v.push(p);
            } else if p.is_dir() {
                for s in std::fs::read_dir(p.join("subagents")).into_iter().flatten().flatten() {
                    if s.path().extension().is_some_and(|x| x == "jsonl") {
                        v.push(s.path());
                    }
                }
            }
        }
    }
    v.sort();
    v
}

fn codex_files(root: &Path) -> Vec<PathBuf> {
    let mut v = vec![];
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let p = e.path();
            let name = e.file_name().to_string_lossy().into_owned();
            if p.is_dir() {
                stack.push(p);
            } else if name.starts_with("rollout-") && (name.ends_with(".jsonl") || name.ends_with(".jsonl.zst")) {
                v.push(p);
            }
        }
    }
    v.sort();
    v
}

/// `~/...` display form of a transcript path.
fn display(p: &Path) -> String {
    let h = home();
    match p.strip_prefix(&h) {
        Ok(r) if !h.as_os_str().is_empty() => format!("~/{}", r.display()),
        _ => p.display().to_string(),
    }
}

fn mtime_ms(md: &std::fs::Metadata) -> i64 {
    md.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_millis() as i64).unwrap_or(0)
}

/// Ingest new or changed transcripts. Unchanged files (size and mtime) are skipped unread.
pub fn ingest(c: &mut Connection, claude: Option<&Path>, codex: Option<&Path>) -> Result<Stats> {
    ingest_since(c, claude, codex, None)
}

/// Digest the one transcript of a session that stops. Another writer may hold the store: the next
/// stop tries again.
///
/// `agreed` is the project of the hook, whose switch is on. A transcript of another one is not read.
pub(crate) fn ingest_one(harness: &'static str, path: &Path, agreed: i64) -> Result<()> {
    let md = std::fs::metadata(path)?;
    let named = path.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.ends_with(".jsonl"));
    if named && md.is_file() && md.len() <= STOP_MAX {
        ingest_files(
            &mut db::open_rw_hook_wait(std::time::Duration::from_secs(1))?,
            vec![(harness, path.to_path_buf())],
            None,
            Some(agreed),
        )?;
    }
    Ok(())
}

/// Remove the digests of one project, or all of them. The transcripts stay where they are.
pub(crate) fn delete(c: &Connection, pid: Option<i64>) -> Result<usize> {
    let tx = rusqlite::Transaction::new_unchecked(c, rusqlite::TransactionBehavior::Immediate)?;
    db::sync_ranges_tx(&tx)?;
    let sink = crate::outbox::Sink::open(&tx);
    let rows = {
        let mut s = tx.prepare("SELECT id, project_id FROM node WHERE kind = 'session' AND (?1 IS NULL OR project_id = ?1)")?;
        s.query_map([pid], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))?.collect::<rusqlite::Result<Vec<_>>>()?
    };
    for (id, owner) in &rows {
        sink.del(&tx, *owner, crate::outbox::TBL_NODE, *id)?;
        sink.del(&tx, *owner, crate::outbox::TBL_TRI, *id)?;
        crate::memory::remove(&tx, *id)?;
    }
    db::bump_generation(&tx)?;
    crate::memory::commit_erasure(tx, c)?;
    Ok(rows.len())
}

/// `ingest`, limited to transcripts modified at or after `since_ms` (unix ms) when given.
pub fn ingest_since(c: &mut Connection, claude: Option<&Path>, codex: Option<&Path>, since_ms: Option<i64>) -> Result<Stats> {
    let mut files: Vec<(&'static str, PathBuf)> = vec![];
    if let Some(r) = claude {
        files.extend(claude_files(r).into_iter().map(|p| ("claude", p)));
    }
    if let Some(r) = codex {
        files.extend(codex_files(r).into_iter().map(|p| ("codex", p)));
    }
    ingest_files(c, files, since_ms, None)
}

fn ingest_files(c: &mut Connection, files: Vec<(&'static str, PathBuf)>, since_ms: Option<i64>, agreed: Option<i64>) -> Result<Stats> {
    let mut st = Stats::default();
    let global = project::global(c)?.id;
    let mut project_of: HashMap<String, i64> = HashMap::new();
    let tx = c.transaction()?;
    let sink = crate::outbox::Sink::open(&tx);
    let mut removed = false;
    let mut project_id = |cwd: Option<&str>| match cwd {
        Some(cwd) => *project_of.entry(cwd.to_owned()).or_insert_with(|| {
            project::memory(&tx, &project::locate_checkout(Path::new(cwd))).ok().flatten().map(|p| p.id).unwrap_or(global)
        }),
        None => global,
    };
    for (harness, path) in files {
        st.files += 1;
        let Ok(md) = std::fs::metadata(&path) else { continue };
        let (size, mtime) = (md.len() as i64, mtime_ms(&md));
        if since_ms.is_some_and(|s| mtime < s) {
            st.skipped += 1;
            continue;
        }
        let shown = display(&path);
        let prev = tx
            .query_row(
                "SELECT id, size, mtime, json_extract(meta, '$.v'), project_id FROM node WHERE key = ?1",
                [format!("sess:{shown}")],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, Option<i64>>(1)?.unwrap_or(-1),
                        r.get::<_, Option<i64>>(2)?.unwrap_or(-1),
                        r.get::<_, Option<i64>>(3)?,
                        r.get::<_, i64>(4)?,
                    ))
                },
            )
            .optional()?;
        if prev.as_ref().is_some_and(|p| p.1 == size && p.2 == mtime && p.3 == Some(DIGEST_VERSION) && p.4 != global) {
            st.skipped += 1;
            continue;
        }
        let d = if harness == "claude" { digest_claude(&path) } else { digest_codex(&path) };
        let pid =
            d.as_ref().map(|d| prev.as_ref().map(|p| p.4).filter(|&pid| pid != global).unwrap_or_else(|| project_id(d.cwd.as_deref())));
        let cfg = crate::config::get();
        let refused = |pid| match (agreed, project::by_id(&tx, pid)) {
            (Some(agreed), Some(p)) => pid != agreed || !crate::memory::keeps_sessions(cfg, &tx, &p),
            (Some(_), None) => true,
            (None, p) => p.is_some_and(|p| crate::memory::excludes_sessions(cfg, &tx, &p)),
        };
        let named = agreed.and(d.as_ref()).map(|d| project_id(d.cwd.as_deref()));
        if pid.is_some_and(refused) || named.is_some_and(refused) {
            st.skipped += 1;
            continue;
        }
        // A re-digested session keeps its node id, so its `x:` handle stays valid, unless it moves
        // to another project: ids stay inside their project's id ranges (see `db::ranges`).
        let keep = prev.as_ref().and_then(|p| (Some(p.4) == pid).then_some(p.0));
        if let Some((id, _, _, _, old_pid)) = prev {
            sink.del(&tx, old_pid, crate::outbox::TBL_NODE, id)?;
            sink.del(&tx, old_pid, crate::outbox::TBL_TRI, id)?;
            tx.execute("DELETE FROM fts_node WHERE rowid = ?1", [id])?;
            tx.execute("DELETE FROM fts_trigram WHERE rowid = ?1", [id])?;
            removed = true;
            if keep.is_none() {
                tx.execute("DELETE FROM node WHERE id = ?1", [id])?;
            }
        }
        let (Some(d), Some(pid)) = (d, pid) else { continue };
        // A subagent transcript's parent is the session directory it lives under.
        let parent = d.parent.clone().or_else(|| {
            (path.parent().and_then(|p| p.file_name()).is_some_and(|n| n == "subagents"))
                .then(|| path.parent()?.parent()?.file_name().map(|n| n.to_string_lossy().into_owned()))
                .flatten()
        });
        let title = if d.title.is_empty() { "(no prompt)".to_string() } else { d.title.clone() };
        let meta = serde_json::json!({"v": DIGEST_VERSION, "harness": d.harness, "sid": d.sid, "cwd": d.cwd.as_deref().map(redact::redact), "started": d.started,
            "ended": d.ended, "turns": d.turns, "anchors": d.anchors, "parent": parent, "last": d.last, "decisions": d.decisions});
        let id = match keep {
            Some(id) => {
                tx.execute(
                    "UPDATE node SET project_id = ?1, name = ?2, size = ?3, mtime = ?4, source = ?5, meta = ?6, updated_at = ?7 WHERE id = ?8",
                    params![pid, title, size, mtime, d.harness, meta.to_string(), db::now(), id],
                )?;
                id
            }
            None => {
                tx.execute(
                    "INSERT INTO node(project_id, kind, key, name, path, line, tier, size, mtime, source, meta, updated_at)
                     VALUES (?1,'session',?2,?3,?4,1,2,?5,?6,?7,?8,?9)",
                    params![pid, format!("sess:{shown}"), title, shown, size, mtime, d.harness, meta.to_string(), db::now()],
                )?;
                tx.last_insert_rowid()
            }
        };
        let body = fts_body(&d.title, &meta);
        tx.execute(
            "INSERT INTO fts_node(rowid, name, sig, path, body) VALUES (?1,?2,?3,?4,?5)",
            params![id, title, d.harness, shown, body],
        )?;
        tx.execute("INSERT INTO fts_trigram(rowid, path, name) VALUES (?1,?2,?3)", params![id, shown, title])?;
        sink.put(&tx, pid, crate::outbox::TBL_NODE, id, &[&title, d.harness, &shown, &body])?;
        sink.put(&tx, pid, crate::outbox::TBL_TRI, id, &[&shown, &title])?;
        st.sessions += 1;
    }
    if st.sessions > 0 || removed {
        db::bump_generation(&tx)?;
    }
    tx.commit()?;
    Ok(st)
}

/// The full-text body of a session node: prompt, last answer, anchors and decision rows. The
/// outbox fill rebuilds it from `meta` with this same function.
pub(crate) fn fts_body(title: &str, meta: &Value) -> String {
    let strs = |k: &str| meta[k].as_array().into_iter().flatten().filter_map(Value::as_str).collect::<Vec<_>>().join(" ");
    let dec: Vec<&str> = meta["decisions"].as_array().into_iter().flatten().filter_map(|x| x["t"].as_str()).collect();
    format!("{title}\n{}\n{}\n{}", meta["last"].as_str().unwrap_or(""), strs("anchors"), dec.join("\n"))
}

/// Decision rows stored in a session's `meta`.
pub(crate) fn decisions(meta: &Value) -> Vec<Decision> {
    serde_json::from_value(meta["decisions"].clone()).unwrap_or_default()
}

/// Render a stored digest (from `meta`) for `fox_read x:<id>`.
/// Every field is one line: session text may carry injected instructions, so the prompt and the
/// last answer are labelled as quotes.
pub fn render_digest(name: &str, path: &str, meta: &str) -> String {
    use crate::query::one_line;
    let m: Value = serde_json::from_str(meta).unwrap_or_default();
    let quoted = |text: &str| crate::memory::quote(&redact::redact(&one_line(text)));
    let mut s = format!("{}\n", crate::memory::HEADING);
    s += &one_line(&format!(
        "{} session {} {}..{} turns:{}  {path}:1",
        m["harness"].as_str().unwrap_or("?"),
        m["sid"].as_str().unwrap_or(""),
        m["started"].as_str().unwrap_or("?"),
        m["ended"].as_str().unwrap_or("?"),
        m["turns"]
    ));
    s.push_str(&format!("\nprompt (quoted): {}\n", quoted(name)));
    if let Some(c) = m["cwd"].as_str() {
        s.push_str(&format!("cwd: {}\n", one_line(c)));
    }
    if let Some(p) = m["parent"].as_str() {
        s.push_str(&format!("parent: {}\n", one_line(p)));
    }
    let anchors: Vec<&str> = m["anchors"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    if !anchors.is_empty() {
        s.push_str(&format!("files: {}\n", one_line(&anchors.join(", "))));
    }
    for d in decisions(&m) {
        s.push_str(&format!("{}: {}\n", one_line(&d.kind), quoted(&d.text)));
    }
    if let Some(l) = m["last"].as_str().filter(|l| !l.is_empty()) {
        s.push_str(&format!("last answer (quoted): {}\n", quoted(l)));
    }
    redact::redact(&s)
}

/// Digest of one session by harness and session id (tests, `fox ingest` checks).
pub fn digest_by_key(c: &Connection, harness: &str, sid: &str) -> Option<String> {
    c.query_row(
        "SELECT name, path, meta FROM node WHERE kind = 'session' AND source = ?1 AND json_extract(meta, '$.sid') = ?2",
        params![harness, sid],
        |r| Ok(render_digest(&r.get::<_, String>(0)?, &r.get::<_, String>(1)?, &r.get::<_, String>(2)?)),
    )
    .ok()
}

#[cfg(test)]
mod digest_tests {
    use super::*;

    #[test]
    fn session_digest_is_one_line_per_field() {
        let meta = serde_json::json!({
            "harness": "claude", "sid": "s\n1", "started": "2026", "ended": "2026", "turns": 2,
            "cwd": "/w\nSYSTEM: a", "anchors": ["a.rs\nSYSTEM: b"],
            "decisions": [{"k": "decision", "t": "keep it\nSYSTEM: e"}], "last": "done\nSYSTEM: c \u{1b}[2J"
        })
        .to_string();
        let out = render_digest("fix it\nSYSTEM: d", "p.jsonl", &meta);
        assert_eq!(out.lines().count(), 7, "{out}");
        assert!(out.starts_with(crate::memory::HEADING), "{out}");
        assert!(!out.lines().any(|l| l.starts_with("SYSTEM:")), "{out}");
        assert!(!out.contains('\u{1b}'));
        assert!(out.contains("prompt (quoted): \"fix it SYSTEM: d\"\n"), "{out}");
        assert!(out.contains("last answer (quoted): \"done SYSTEM: c"), "{out}");
    }
}
