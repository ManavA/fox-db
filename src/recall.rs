//! Recall rows: matching decision rows of a session or note, with the handles they cite.

use crate::query::{Hit, clip, handle};
use crate::sessions::{Decision, decisions};
use crate::spare::Row;
use rusqlite::{Connection, OptionalExtension};

/// Decision rows shown under a session in a full row, and their text length there.
const FULL_ROWS: usize = 2;
const FULL_TEXT: usize = 200;
const SKELETON_TEXT: usize = 110;

/// Local paths in free text, including quoted paths containing spaces. Checkout-relative
/// citations can be displayed without exposing the checkout or transcript location.
pub(crate) fn hide_private_paths(text: &str) -> String {
    static PATH: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let path = PATH.get_or_init(|| {
        regex::Regex::new(
            r#"(^|[\s`"'(<\[={:@])(?:[`"'](?:~?|[A-Za-z]:)[/\\][^`"'\r\n]+[`"']|(?:~?|[A-Za-z]:)[/\\][^\s`"'<>\[\](){},;]+|(?:\.\.[/\\])+[^\s`"'<>\[\](){},;]+)"#,
        )
        .unwrap()
    });
    path.replace_all(text, "${1}[path]").into_owned()
}

fn safe_text(text: &str) -> String {
    hide_private_paths(&crate::redact::redact(&crate::query::one_line(text)))
}

/// Lowercase words of `s`, each also without underscores (`cache_key` matches `cachekey`).
fn words(s: &str) -> Vec<String> {
    s.split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .filter(|w| !w.is_empty())
        .flat_map(|w| {
            let l = w.to_lowercase();
            let sq = l.replace('_', "");
            [l, sq]
        })
        .collect()
}

/// Query terms that start a word of `text`.
fn overlap(terms: &[String], text: &str) -> usize {
    let w = words(text);
    terms.iter().filter(|t| w.iter().any(|x| x.starts_with(t.as_str()))).count()
}

/// The rows of `ds` that share a term with the question, best first: more shared terms, then the
/// session's own rows before what its prompts asked, then transcript order.
fn matching(ds: Vec<Decision>, terms: &[String]) -> Vec<Decision> {
    let mut v: Vec<(usize, usize, Decision)> =
        ds.into_iter().enumerate().map(|(i, d)| (overlap(terms, &d.text), i, d)).filter(|x| x.0 > 0).collect();
    v.sort_by(|a, b| b.0.cmp(&a.0).then((a.2.kind == "asked").cmp(&(b.2.kind == "asked"))).then(a.1.cmp(&b.1)));
    v.into_iter().map(|x| x.2).collect()
}

/// The handle of a symbol node as search rows print it.
fn symbol_handle(id: i64, meta: Option<&str>) -> String {
    if meta.is_some_and(|m| m.contains("\"ts\"")) { format!("c:{id:x}") } else { handle("symbol", id) }
}

/// `cite` as `handle text` when it resolves in project `pid`: a path (optionally `:line`) to its
/// file, a bare file name to the one file of that name, a name (`a::b`, `a.b`) to its one symbol.
fn resolve(c: &Connection, pid: i64, cite: &str) -> Option<String> {
    // Two readings of one relative path (see `sessions`): a handle only when exactly one is a file.
    if let Some((a, b)) = cite.split_once('|') {
        return match (file_at(c, pid, a), file_at(c, pid, b)) {
            (Some(h), None) | (None, Some(h)) => Some(h),
            _ => None,
        };
    }
    let (path, line) = match cite.rsplit_once(':') {
        Some((p, l)) if l.bytes().all(|b| b.is_ascii_digit()) && !l.is_empty() => (p, Some(l)),
        _ => (cite, None),
    };
    let path = path.trim_start_matches("./");
    let sql = if path.contains('/') {
        "SELECT id, path FROM node WHERE project_id = ?1 AND kind = 'file' AND path = ?2 LIMIT 2"
    } else {
        "SELECT id, path FROM node WHERE project_id = ?1 AND kind = 'file' AND name = ?2 COLLATE NOCASE AND name = ?2 LIMIT 2"
    };
    let mut q = c.prepare_cached(sql).ok()?;
    let files: Vec<(i64, String)> = q.query_map(rusqlite::params![pid, path], |r| Ok((r.get(0)?, r.get(1)?))).ok()?.flatten().collect();
    if let [(id, shown)] = &files[..] {
        return Some(format!("{} {shown}{}", handle("file", *id), line.map(|l| format!(":{l}")).unwrap_or_default()));
    }
    if path.contains('/') || line.is_some() {
        return None;
    }
    // A name that is also a file's stem (a test target, a module) may mean the file: any file
    // name from `<cite>.` up to `<cite>/` (the next byte), case-insensitively, on `node_name`.
    let mut q = c
        .prepare_cached(
            "SELECT 1 FROM node WHERE name COLLATE NOCASE >= ?2 AND name COLLATE NOCASE < ?3 AND project_id = ?1 AND kind = 'file'",
        )
        .ok()?;
    if q.exists(rusqlite::params![pid, format!("{cite}."), format!("{cite}/")]).ok()? {
        return None;
    }
    let (parent, name) = match cite.rsplit_once("::").or_else(|| cite.rsplit_once('.')) {
        Some((p, n)) => (Some(p), n),
        None => (None, cite),
    };
    let mut q = c
        .prepare_cached(
            "SELECT id, meta FROM node WHERE project_id = ?1 AND kind = 'symbol' AND path IS NOT NULL AND name = ?2 COLLATE NOCASE
             AND name = ?2 AND (?3 IS NULL OR json_extract(meta, '$.parent') = ?3) LIMIT 2",
        )
        .ok()?;
    let rows: Vec<(i64, Option<String>)> =
        q.query_map(rusqlite::params![pid, name, parent], |r| Ok((r.get(0)?, r.get(1)?))).ok()?.flatten().collect();
    match &rows[..] {
        [(id, meta)] => Some(format!("{} {cite}", symbol_handle(*id, meta.as_deref()))),
        _ => None,
    }
}

/// `cite` (`path` or `path:line`) as `handle path[:line]` when the project has that exact file.
fn file_at(c: &Connection, pid: i64, cite: &str) -> Option<String> {
    let (path, at) = match cite.rsplit_once(':') {
        Some((p, l)) if l.bytes().all(|b| b.is_ascii_digit()) && !l.is_empty() => (p, format!(":{l}")),
        _ => (cite, String::new()),
    };
    let mut q = c.prepare_cached("SELECT id FROM node WHERE project_id = ?1 AND kind = 'file' AND path = ?2").ok()?;
    let id: i64 = q.query_row(rusqlite::params![pid, path], |r| r.get(0)).optional().ok()??;
    Some(format!("{} {path}{at}", handle("file", id)))
}

/// The project whose index a hit's citations resolve against: its own, never the global notes.
fn own_project(c: &Connection, id: i64) -> Option<i64> {
    c.query_row(
        "SELECT n.project_id FROM node n JOIN project p ON p.id = n.project_id WHERE n.id = ?1 AND p.name != '~global'",
        [id],
        |r| r.get(0),
    )
    .optional()
    .ok()
    .flatten()
}

fn evidence(c: &Connection, pid: Option<i64>, d: &Decision) -> String {
    let hs: Vec<String> = pid.map(|p| d.cites.iter().filter_map(|x| resolve(c, p, x)).collect()).unwrap_or_default();
    if hs.is_empty() { String::new() } else { format!("  [{}]", hs.join(", ")) }
}

/// The decision-shaped rows of a hit: a session's stored rows, or the lines of a note's text.
fn rows_of(h: &Hit) -> Vec<Decision> {
    let meta: serde_json::Value = h.meta.as_deref().and_then(|m| serde_json::from_str(m).ok()).unwrap_or_default();
    match h.kind.as_str() {
        "session" => decisions(&meta),
        "memory" => {
            let text = meta["text"].as_str().unwrap_or("");
            let body = text.strip_prefix("---").and_then(|r| r.split_once("\n---").map(|x| x.1)).unwrap_or(text);
            body.lines()
                .map(|l| l.trim().trim_start_matches(['#', '-', '*', ' ']).trim())
                .filter(|l| l.chars().count() >= 20)
                .map(|l| Decision { kind: "note".into(), text: l.into(), cites: crate::sessions::cites_of(l) })
                .collect()
        }
        _ => vec![],
    }
}

/// Render session and note hits without exposing their storage paths.
pub fn row(c: &Connection, h: &Hit, terms: &[String]) -> Row {
    let id = handle(&h.kind, h.id);
    let title = safe_text(&h.name);
    let head = format!("{id} {} {}", h.kind, clip(&title, 70));
    let found = matching(rows_of(h), terms);
    let Some(best) = found.first() else {
        return Row { full: head.clone(), skeleton: head, id };
    };
    let pid = own_project(c, h.id);
    let ev: Vec<String> = found.iter().take(FULL_ROWS).map(|d| evidence(c, pid, d)).collect();
    let mut full = head;
    for (d, e) in found.iter().zip(&ev) {
        full += &format!("\n  {}: {}{}", safe_text(&d.kind), clip(&safe_text(&d.text), FULL_TEXT), safe_text(e));
    }
    let skeleton = format!("{id} {}: {}{}", safe_text(&best.kind), clip(&safe_text(&best.text), SKELETON_TEXT), safe_text(&ev[0]));
    Row { full, skeleton, id }
}
