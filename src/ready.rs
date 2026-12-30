//! `fox ready`: one verdict on whether the work in this checkout can land. It joins the callers a
//! signature change missed, conflicts with other checkouts, the stored test runs of this exact
//! content and memory lines the change made stale. It runs no tests and writes nothing into the
//! repository.

use crate::check::{self, Index, git};
use crate::checkouts::{self, Base};
use crate::code_json::Coverage;
use crate::memcheck::{self, Cite};
use crate::project::{self, Project};
use crate::test_run;
use crate::test_selection::{self as selection, Certainty, Reason, Selection};
use crate::{db, gitsnap, lang, query, radar};
use anyhow::{Context, Result, bail};
use rusqlite::Connection;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;
use std::path::Path;

pub const BLOCKED: u8 = 3;
pub const UNPROVEN: u8 = 5;

/// Most rows of one part.
const ROWS: usize = 20;
/// Most sites the text form names in a part's line, and most notes it prints.
const TEXT_SITES: usize = 3;
const TEXT_NOTES: usize = 6;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Ready,
    Blocked,
    Unproven,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Passed,
    Failed,
    Warning,
    NotRun,
    NotNeeded,
    Unknown,
}

impl Status {
    fn word(self) -> &'static str {
        match self {
            Status::Passed => "passed",
            Status::Failed => "failed",
            Status::Warning => "warning",
            Status::NotRun => "not run",
            Status::NotNeeded => "not needed",
            Status::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Serialize)]
pub struct Caller {
    pub path: String,
    pub line: i64,
    pub caller: Option<String>,
    pub targets: Vec<String>,
}

/// Counts are None when the part could not be read.
#[derive(Debug, Serialize)]
pub struct Callers {
    pub status: Status,
    pub changed: Option<usize>,
    pub untouched: Option<usize>,
    pub guessed: Option<usize>,
    pub rows: Vec<Caller>,
}

#[derive(Debug, Serialize)]
pub struct Radar {
    pub status: Status,
    pub checkouts: Option<usize>,
    pub conflicts: Option<usize>,
    pub risks: Option<usize>,
    pub rows: Vec<radar::Row>,
}

#[derive(Debug, Serialize)]
pub struct Tests {
    pub status: Status,
    pub selected: Option<usize>,
    pub certain: Option<usize>,
    pub complete: bool,
    /// When tests last ran on exactly this content.
    pub at: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct Note {
    pub path: String,
    pub line: usize,
    pub text: String,
}

#[derive(Debug, Serialize)]
pub struct Notes {
    pub status: Status,
    pub stale: Option<usize>,
    pub rows: Vec<Note>,
}

#[derive(Debug, Serialize)]
pub struct Next {
    pub why: String,
    /// None when Fox knows no command for it.
    pub command: Option<String>,
}

#[derive(Serialize)]
pub struct Ready {
    pub version: u8,
    pub state: State,
    pub branch: Option<String>,
    pub head: String,
    pub tree: Option<String>,
    pub dirty: Option<bool>,
    pub base: String,
    pub base_ref: Option<String>,
    pub callers: Callers,
    pub radar: Radar,
    pub tests: Tests,
    pub notes: Notes,
    pub next: Vec<Next>,
    pub(crate) coverage: Coverage,
    /// What each part's line says in the text form.
    #[serde(skip)]
    told: [String; 4],
    #[serde(skip)]
    files: usize,
}

impl Ready {
    pub fn code(&self) -> u8 {
        match self.state {
            State::Ready => 0,
            State::Blocked => BLOCKED,
            State::Unproven => UNPROVEN,
        }
    }
}

fn count(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// `a, b, c and 4 more`.
fn some(all: &[String]) -> String {
    let more = if all.len() > TEXT_SITES { format!(" and {} more", all.len() - TEXT_SITES) } else { String::new() };
    format!("{}{more}", all[..all.len().min(TEXT_SITES)].join(", "))
}

/// What the parts share.
struct Work<'a> {
    p: &'a Project,
    base: &'a Base,
    /// ` --base ...`, as `fox check` needs it to judge the same change.
    check_base: String,
    /// The same for `fox tests`, which finds the base of the branch itself.
    tests_base: String,
    /// Every changed path, with whether it is gone.
    changed: BTreeMap<String, bool>,
    notes: Vec<String>,
    next: Vec<Next>,
}

impl Work<'_> {
    fn note(&mut self, part: &str, text: impl AsRef<str>) {
        self.notes.push(format!("{part}: {}", text.as_ref()));
    }

    fn next(&mut self, why: impl Into<String>, command: impl Into<Option<String>>) {
        self.next.push(Next { why: why.into(), command: command.into() });
    }

    /// Records why a part has no answer, without a path of this machine.
    fn unread(&mut self, part: &str, e: &anyhow::Error, command: String) -> String {
        let why = format!("{e:#}").replace(&*self.p.root.to_string_lossy(), ".");
        let why = query::clip(&query::one_line(&crate::why::clean(&why)), 200);
        self.note(part, format!("not checked, because of an error: {why}"));
        self.next(format!("The {part} part could not be checked."), command);
        format!("not checked: {why}")
    }
}

fn callers(c: &mut Connection, w: &mut Work) -> (Callers, String) {
    let command = format!("fox check{}", w.check_base);
    let read = check::since(c, w.p, Some(w.base), Index::Current).and_then(|mut r| {
        check::prove(c, w.p, &mut r)?;
        Ok(r)
    });
    let r = match read {
        Ok(r) => r,
        Err(e) => {
            let told = w.unread("callers", &e, command);
            return (Callers { status: Status::Unknown, changed: None, untouched: None, guessed: None, rows: vec![] }, told);
        }
    };
    if !r.coverage.complete {
        // `fox check` lists the accounting of each name; here one line stands for all of them.
        let (names, notes): (Vec<&String>, Vec<&String>) =
            r.coverage.notes.iter().partition(|n| n.contains(" name `") || n.contains(" names `") || n.starts_with("may be incomplete"));
        for note in notes {
            w.note("callers", note);
        }
        if names.iter().any(|n| !n.contains("all accounted for") || n.contains("no compiler proof")) {
            w.note("callers", format!("Fox cannot resolve every use of the changed names; `fox check{}` lists them.", w.check_base));
        }
    }
    let sites: Vec<String> = r
        .missed
        .iter()
        .map(|s| format!("{}:{} {} calls {}", s.path, s.line, s.caller.as_deref().unwrap_or("(top)"), s.targets.join(", ")))
        .collect();
    let (missed, guessed) = (r.missed.len(), r.guesses.len());
    let definitions = count(r.changed.len(), "changed signature", "changed signatures");
    let (status, told) = if missed > 0 {
        w.next(
            format!(
                "{} the old form of a changed definition. Update {}.",
                count(missed, "certain caller still uses", "certain callers still use"),
                if missed == 1 { "it" } else { "them" }
            ),
            command,
        );
        (Status::Failed, format!("{} not updated: {}", count(missed, "certain caller", "certain callers"), some(&sites)))
    } else if guessed > 0 {
        w.next(format!("{} the change. Confirm each.", count(guessed, "guessed caller may need", "guessed callers may need")), command);
        (Status::Warning, format!("{definitions}; {} to confirm", count(guessed, "guessed caller", "guessed callers")))
    } else if !w.changed.keys().any(|path| lang::for_path(path).is_some()) {
        (Status::NotNeeded, "no code changed".to_string())
    } else if r.changed.is_empty() {
        (Status::Passed, "no function signature changed".to_string())
    } else {
        (Status::Passed, format!("{definitions}; no certain caller was missed"))
    };
    let rows = r.missed.into_iter().take(ROWS).map(|s| Caller { path: s.path, line: s.line, caller: s.caller, targets: s.targets });
    let part = Callers { status, changed: Some(r.changed.len()), untouched: Some(missed), guessed: Some(guessed), rows: rows.collect() };
    (part, told)
}

fn parallel(cwd: &Path, w: &mut Work) -> (Radar, String) {
    let command = "fox radar --mine".to_string();
    let mut r = match radar::run(cwd, &radar::Options { mine: true, ..Default::default() }) {
        Ok(r) => r,
        Err(e) => {
            let told = w.unread("radar", &e, command);
            return (Radar { status: Status::Unknown, checkouts: None, conflicts: None, risks: None, rows: vec![] }, told);
        }
    };
    for note in &r.coverage.notes {
        w.note("radar", note);
    }
    let guessed = r.conflicts - r.certain;
    let others = count(r.checkouts.len().saturating_sub(1), "other checkout", "other checkouts");
    let (status, told) = if r.certain > 0 {
        let conflicts = count(r.certain, "certain conflict", "certain conflicts");
        w.next(format!("{conflicts} with another checkout. Agree on one form and change one side."), command);
        (Status::Failed, format!("{conflicts}: {}", some(&radar::conflicts(&r, ROWS.min(r.certain)))))
    } else if guessed > 0 {
        let conflicts = count(guessed, "possible conflict (guess)", "possible conflicts (guess)");
        w.next(format!("{conflicts} with another checkout. Read both sides."), command);
        (Status::Warning, format!("{conflicts} with {others}"))
    } else if r.checkouts.len() < 2 {
        (Status::NotNeeded, "no other checkout has work to compare".to_string())
    } else {
        (Status::Passed, format!("no conflict with {others}, {}", count(r.risks, "risk", "risks")))
    };
    let (checkouts, conflicts, risks) = (Some(r.checkouts.len()), Some(r.conflicts), Some(r.risks));
    r.rows.truncate(ROWS);
    (Radar { status, checkouts, conflicts, risks, rows: r.rows }, told)
}

/// What no test reaches, in words.
fn uncovered(found: &Selection) -> Vec<String> {
    found
        .uncovered
        .iter()
        .map(|row| {
            let why = match row.reason {
                Reason::NotCode => "not code",
                Reason::TopLevel => "outside every definition",
                Reason::Removed => "removed",
                Reason::NoTest => "no test found",
                Reason::Unresolved => "not in the index",
            };
            let at = [row.path.as_deref(), row.name.as_deref()].into_iter().flatten().collect::<Vec<_>>().join(" ");
            format!("{at} ({why})")
        })
        .collect()
}

fn tests(c: &Connection, w: &mut Work, tree: Option<&str>) -> (Tests, String) {
    let list = format!("fox tests diff{}", w.tests_base);
    let read = tree
        .context("Git gives no tree id for this checkout")
        .and_then(|tree| Ok((tree, selection::for_diff(c, w.p, &w.base.commit, Default::default())?, test_run::full_suite(c, w.p)?)));
    let (tree, found, suite) = match read {
        Ok(read) => read,
        Err(e) => {
            let told = w.unread("tests", &e, list);
            return (Tests { status: Status::Unknown, selected: None, certain: None, complete: false, at: None }, told);
        }
    };
    let last = test_run::last(w.p.id);
    let moved = last.as_ref().is_some_and(|last| last.tree != tree);
    let here = last.filter(|last| last.tree == tree);
    let selected = found.tests.len();
    let certain = found.tests.iter().filter(|t| t.certainty == Certainty::Certain).count();
    let passed = here.as_ref().map_or(0, |run| found.tests.iter().filter(|t| run.covers(&t.path, &t.name)).count());
    let whole = here.as_ref().is_some_and(|run| run.complete);
    let missing = uncovered(&found);

    let run_diff = format!("{list} --run");
    let run_all = "fox tests --all --run".to_string();
    // Names the project's own commands, so a reader without Fox can run them too.
    let full = suite.iter().map(test_run::shown).collect::<Vec<_>>().join("; ");
    let all = |w: &mut Work, why: &str| {
        if suite.is_empty() {
            w.next(format!("{why} Fox knows no test command for this project; run its tests or let CI decide."), None);
        } else {
            w.next(format!("{why} Run the full tests ({full}) or let CI decide."), run_all.clone());
        }
    };
    let at_least = if found.complete { "" } else { " (the list can miss some)" };
    let reach = format!("{} the change, {certain} certain{at_least}", count(selected, "test reaches", "tests reach"));

    let (status, told) = if let Some(run) = here.as_ref().filter(|run| run.status() == test_run::Status::Failed) {
        let names: Vec<String> = run.failed.iter().map(|t| format!("{} {}", t.path, t.name)).collect();
        let listed = |id: &test_run::TestId| found.tests.iter().any(|t| t.path == id.path && t.name == id.name);
        let again = if run.suite_failed || !run.failed.iter().all(listed) { run_all.clone() } else { run_diff };
        w.next("A test run failed on this exact content. Fix it, then run the tests again.", again);
        (
            Status::Failed,
            if names.is_empty() { "the full test commands failed on this content".into() } else { format!("failed: {}", some(&names)) },
        )
    } else if whole {
        (Status::Passed, "the full test commands passed on this exact content".to_string())
    } else if selected == 0 && missing.is_empty() && found.notes.is_empty() {
        (Status::NotNeeded, "no code changed".to_string())
    } else if selected == 0 {
        all(w, "No test was found that reaches the change.");
        (Status::NotRun, format!("no test was found that reaches the change: {}", some(&missing)))
    } else if passed == selected {
        (Status::Passed, format!("{reach}; all passed on this exact content"))
    } else {
        let left = selected - passed;
        let since = if moved { "; the code changed since the last run" } else { "" };
        w.next(format!("{} no passing run on this exact content{since}.", count(left, "test has", "tests have")), run_diff);
        if here.is_some() {
            all(w, "If that run leaves some out (ignored tests, or tests Fox cannot name to the runner):");
        }
        (Status::NotRun, format!("{reach}; {passed} passed on this exact content{since}"))
    };
    if !missing.is_empty() && selected > 0 || whole && !missing.is_empty() {
        let who =
            if whole { "The full tests passed, but no test was found that reaches" } else { "CI must cover what no selected test reaches" };
        w.note("tests", format!("{who}: {}.", some(&missing)));
    }
    for note in &found.notes {
        w.note("tests", note);
    }
    let part = Tests { status, selected: Some(selected), certain: Some(certain), complete: found.complete, at: here.map(|run| run.run.at) };
    (part, told)
}

/// Last names of the definitions `base` had in the changed files and the working tree lacks there.
fn removed_names(w: &Work) -> BTreeSet<String> {
    let names = |path: &str, text: &str| -> BTreeSet<String> {
        let Some(lang) = lang::for_path(path) else { return BTreeSet::new() };
        crate::tsindex::extract(lang, text.as_bytes()).defs.iter().map(|def| def.name.to_string()).collect()
    };
    let mut out = BTreeSet::new();
    let Ok(mut blobs) = gitsnap::Blobs::open(&w.p.root) else { return out };
    for path in w.changed.keys().filter(|path| lang::for_path(path).is_some() && !crate::tiers::is_denied_path(path)) {
        let Ok(Some(old)) = blobs.text(&w.base.commit, path) else { continue };
        let now = crate::guard::read_text(&w.p.root, path, crate::tsindex::MAX_FILE as usize, false).unwrap_or_default();
        let now = names(path, &now);
        out.extend(names(path, &old).into_iter().filter(|name| !now.contains(name)));
    }
    out
}

fn stale_notes(c: &Connection, w: &mut Work) -> (Notes, String) {
    let command = "fox mem check".to_string();
    let read = project::main_checkout(c, &project::locate_checkout(&w.p.root))
        .and_then(|main| memcheck::check_with(c, w.p, main.filter(|main| main.id != w.p.id).as_ref()));
    let (report, cited) = match read {
        Ok(read) => read,
        Err(e) => {
            let told = w.unread("notes", &e, command);
            return (Notes { status: Status::Unknown, stale: None, rows: vec![] }, told);
        }
    };
    if report.partial {
        w.note("notes", "The code scan stopped at its limit, so a stale line can be missing.");
    }
    let names = if report.stale.is_empty() { BTreeSet::new() } else { removed_names(w) };
    let ours = |cite: &Cite| match cite {
        Cite::Path(cited) => {
            let below = format!("/{}", cited.trim_start_matches("./").trim_start_matches('/'));
            w.changed.iter().any(|(path, gone)| *gone && (format!("/{path}").ends_with(&below) || Path::new(cited) == w.p.root.join(path)))
        }
        // The first part of a qualified name is still there, or the line would not be judged.
        Cite::Ident(name, _) => {
            let parts = memcheck::segments(name);
            parts.iter().skip(usize::from(parts.len() > 1)).any(|part| names.contains(part))
        }
        Cite::Flag(_) => false,
    };
    let rows: Vec<Note> = report
        .stale
        .iter()
        .zip(&cited)
        .filter(|(_, cites)| cites.iter().any(ours))
        .map(|(s, _)| Note { path: s.source.clone(), line: s.line, text: query::clip(&query::one_line(&crate::why::clean(&s.text)), 200) })
        .collect();
    let stale = rows.len();
    if stale == 0 {
        return (Notes { status: Status::Passed, stale: Some(0), rows }, "no memory line went stale with this change".into());
    }
    let lines = count(stale, "memory line cites", "memory lines cite");
    w.next(
        format!("{lines} code that this change removed or renamed. Update or delete {}.", if stale == 1 { "it" } else { "them" }),
        command,
    );
    let told = format!("{lines} removed code: {}", some(&rows.iter().map(|n| format!("{}:{}", n.path, n.line)).collect::<Vec<_>>()));
    (Notes { status: Status::Warning, stale: Some(stale), rows: rows.into_iter().take(ROWS).collect() }, told)
}

/// Judge the checkout at `cwd` against `base` (None: where the work on its branch starts).
pub fn run(cwd: &Path, given: Option<&str>) -> Result<Ready> {
    if project::locate(cwd).kind != "repo" {
        bail!("not inside a Git checkout");
    }
    let mut c = db::open_rw()?;
    let p = crate::mcp::checkout_project(&c, cwd)?.context("project not indexed; run `fox index` first")?;
    check::same_checkout(&p, cwd)?;
    let base = checkouts::base(&p.root, given)?;
    let head = checkouts::commit_of(&p.root, "HEAD")?;
    let tree = gitsnap::tree_id(&p.root);
    let committed = git(&p.root, &["rev-parse", "HEAD^{tree}"])?;
    let branch = git(&p.root, &["symbolic-ref", "-q", "--short", "HEAD"]).ok().map(|name| name.trim().to_string());
    check::index(&mut c, &p)?;
    let (changed, _) = selection::changed_paths(&p.root, &base.commit)?;

    let named = given.filter(|rev| *rev != "branch").map(|_| format!(" --base {}", &base.commit[..12]));
    let mut w = Work {
        p: &p,
        base: &base,
        check_base: named.clone().unwrap_or_else(|| if base.commit == head { String::new() } else { " --base branch".into() }),
        tests_base: named.unwrap_or_default(),
        changed,
        notes: base.note.iter().map(|note| format!("base: {note}")).collect(),
        next: Vec::new(),
    };
    let (callers, callers_told) = callers(&mut c, &mut w);
    let (radar, radar_told) = parallel(cwd, &mut w);
    let (tests, tests_told) = tests(&c, &mut w, tree.as_deref());
    let (notes, notes_told) = stale_notes(&c, &mut w);

    let steady = tree.is_none() || gitsnap::tree_id(&p.root) == tree;
    if !steady {
        w.note("files", "They changed while Fox read them, so the parts can describe different content.");
        w.next.insert(0, Next { why: "Files changed during this check.".into(), command: Some("fox ready".into()) });
    }
    let parts = [callers.status, radar.status, tests.status, notes.status];
    let state = if parts.contains(&Status::Failed) {
        State::Blocked
    } else if steady && !parts.contains(&Status::Unknown) && matches!(tests.status, Status::Passed | Status::NotNeeded) {
        State::Ready
    } else {
        State::Unproven
    };
    // What blocks comes first and guesses come last; the order of the parts holds inside each group.
    let verbs = [("fox check", callers.status), ("fox radar", radar.status), ("fox tests", tests.status), ("fox mem", notes.status)];
    w.next.sort_by_key(|n| {
        let command = n.command.as_deref().unwrap_or("");
        match verbs.iter().find(|(verb, _)| command.starts_with(verb)) {
            Some((_, Status::Failed)) => 0,
            Some((_, Status::Warning)) => 2,
            _ => 1,
        }
    });
    let (files, coverage, next) = (w.changed.len(), Coverage { complete: w.notes.is_empty(), notes: w.notes }, w.next);
    Ok(Ready {
        version: 1,
        state,
        branch,
        head,
        dirty: tree.as_ref().map(|tree| tree != committed.trim()),
        tree,
        base: base.commit.clone(),
        base_ref: base.name.clone(),
        callers,
        radar,
        tests,
        notes,
        next,
        coverage,
        told: [callers_told, radar_told, tests_told, notes_told],
        files,
    })
}

/// The verdict, a line for each part, then what to do.
pub fn render(r: &Ready) -> String {
    let state = match r.state {
        State::Ready => "ready",
        State::Blocked => "blocked",
        State::Unproven => "unproven",
    };
    let on = r.branch.as_deref().map_or_else(|| format!("detached {}", &r.head[..12]), String::from);
    let since = r.base_ref.as_deref().map_or_else(|| r.base[..12].to_string(), |name| format!("{name} ({})", &r.base[..12]));
    let mut out = format!("fox ready: {state}: {on}, {} since {since}\n", count(r.files, "changed file", "changed files"));
    let status = [r.callers.status, r.radar.status, r.tests.status, r.notes.status];
    for ((part, status), told) in ["callers", "radar", "tests", "notes"].iter().zip(status).zip(&r.told) {
        let _ = writeln!(out, "  {part:<8}{:<11}{}", status.word(), query::one_line(told));
    }
    if !r.next.is_empty() {
        out.push_str("next:\n");
    }
    for (i, n) in r.next.iter().enumerate() {
        let _ = writeln!(out, "  {}. {}", i + 1, query::one_line(&n.why));
        if let Some(command) = &n.command {
            let _ = writeln!(out, "     {command}");
        }
    }
    for note in r.coverage.notes.iter().take(TEXT_NOTES) {
        let _ = writeln!(out, "note: {}", query::one_line(note));
    }
    if r.coverage.notes.len() > TEXT_NOTES {
        let _ = writeln!(out, "+{} (--json lists all)", count(r.coverage.notes.len() - TEXT_NOTES, "more note", "more notes"));
    }
    out
}

/// `fox ready [--base REV] [--json]`: the text to print and the exit code.
pub fn cli(a: &crate::cli::Args, cwd: &Path) -> Result<(String, u8)> {
    crate::bg::be_gentle();
    let r = run(cwd, a.opt.get("base").map(String::as_str))?;
    let text = if a.flags.contains("json") { serde_json::to_string(&r)? + "\n" } else { render(&r) };
    Ok((text, r.code()))
}
