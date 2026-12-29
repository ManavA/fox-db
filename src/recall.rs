//! Recall rows: matching decision rows of a session or note, with the handles they cite.

use crate::query::{Hit, clip, handle};
use crate::sessions::{Decision, decisions};
use crate::spare::Row;
use rusqlite::{Connection, OptionalExtension};

/// Decision rows shown under a session in a full row, and their text length there.
const FULL_ROWS: usize = 2;
const FULL_TEXT: usize = 200;
const SKELETON_TEXT: usize = 110;

/// Mask the local paths in free text, quoted paths containing spaces included. An unquoted path
/// ends at its first unescaped space. URLs, checkout-relative paths and routes stay (see
/// [`is_route`]).
pub(crate) fn hide_private_paths(text: &str) -> String {
    static PATH: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let path = PATH.get_or_init(|| {
        let root = r"(?:(?:~[\w.\-]*)?/|[A-Za-z]:[/\\]|\\\\)";
        let end = r#"\s`"'<>\[\](){},;|"#;
        let body = format!(r"[^{end}*/\\](?:(?:\\ |[^{end}])*[^{end}*])?");
        regex::Regex::new(&format!(
            r#"(?P<file>\bfile://[^{end}]+)|\b[A-Za-z][A-Za-z0-9+.\-]*://[^\s`"'<>]+|(?P<before>(?:^|[^\w./\\~\-%)}}])(?:--?[A-Za-z][A-Za-z\-]*)?)(?:[`"'](?P<quoted>{root}[^`"'\r\n]+)[`"']|(?P<bare>{root}{body}|(?:\.\.[/\\])+{body}))"#
        ))
        .unwrap()
    });
    path.replace_all(text, |m: &regex::Captures| {
        if m.name("file").is_some() {
            return "[path]".to_string();
        }
        let (Some(before), Some(found)) = (m.name("before"), m.name("quoted").or(m.name("bare"))) else { return m[0].to_string() };
        if is_route(&text[..found.start()], found.as_str()) { m[0].to_string() } else { format!("{}[path]", before.as_str()) }
    })
    .into_owned()
}

/// An HTTP route or a slash command, not a file: `/login`, a path after an HTTP method, or one below
/// a root that names an API. Any other absolute path counts as private.
fn is_route(before: &str, path: &str) -> bool {
    const METHODS: [&str; 7] = ["GET", "POST", "PUT", "PATCH", "DELETE", "HEAD", "OPTIONS"];
    const ROOTS: [&str; 9] = ["api", "rest", "graphql", "rpc", "auth", "oauth", "oauth2", "webhooks", ".well-known"];
    let Some(route) = path.strip_prefix('/') else { return false };
    let Some((first, _)) = route.split_once('/') else { return !route.contains('.') };
    if route.contains(char::is_whitespace) {
        return false;
    }
    let version = first.strip_prefix('v').is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
    let word = before.split_whitespace().next_back().unwrap_or("").trim_matches(['`', '"', '\'', '(', '*']);
    version || ROOTS.contains(&first) || METHODS.contains(&word)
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
    let excerpt = |text: &str, limit| {
        let clipped = clip(&safe_text(text), limit);
        if h.kind == "memory" { crate::memory::quote(&clipped) } else { clipped }
    };
    let mark = crate::memory::mark(h);
    let head = format!("{id} {} {}{mark}", h.kind, excerpt(&h.name, 70));
    let found = matching(rows_of(h), terms);
    let Some(best) = found.first() else {
        return Row { full: head.clone(), skeleton: head, id };
    };
    let pid = own_project(c, h.id);
    let ev: Vec<String> = found.iter().take(FULL_ROWS).map(|d| evidence(c, pid, d)).collect();
    let mut full = head;
    for (d, e) in found.iter().zip(&ev) {
        full += &format!("\n  {}: {}{}", safe_text(&d.kind), excerpt(&d.text, FULL_TEXT), safe_text(e));
    }
    let skeleton = format!("{id} {}: {}{}{mark}", safe_text(&best.kind), excerpt(&best.text, SKELETON_TEXT), safe_text(&ev[0]));
    Row { full, skeleton, id }
}

#[cfg(test)]
mod tests {
    use super::hide_private_paths as hide;

    #[test]
    fn local_paths_are_masked_after_any_separator() {
        for (text, shown) in [
            ("a,/srv/u/x.rs", "a,[path]"),
            ("a;/srv/u/x", "a;[path]"),
            ("a|/srv/u/x|b", "a|[path]|b"),
            ("**/srv/u/x**", "**[path]**"),
            ("cc -I/srv/u/inc --dir=/srv/u/out -isystem/srv/u/sys", "cc -I[path] --dir=[path] -isystem[path]"),
            ("x\u{2192}/srv/u/x", "x\u{2192}[path]"),
            ("a->/srv/u/x", "a->[path]"),
            ("read /srv/u/*/secret/x, then", "read [path], then"),
            ("open /srv/my\\ files/x now", "open [path] now"),
            ("see `/srv/private notes/x.txt`.", "see [path]."),
            ("file:///srv/u/x and ~/notes/a.md", "[path] and [path]"),
            ("host:/srv/u/x C:\\Users\\u\\x \\\\server\\share\\x", "host:[path] [path] [path]"),
            ("/work/client/plan and /plan.md", "[path] and [path]"),
            ("from ../other/x", "from [path]"),
        ] {
            assert_eq!(hide(text), shown, "{text}");
        }
    }

    #[test]
    fn urls_routes_and_relative_paths_stay() {
        for text in [
            "see https://example.com/srv/docs, or http://localhost:3000/a/b",
            "/api/users returns 404",
            "call `/api/v2/users/{id}` and /v1/items",
            "GET /users/1/orders failed; `POST /carts/new` too",
            "run /compact or /login",
            "src/lib.rs:3 and/or tests/a.rs, 1/2/3",
            "// a comment, </div>",
        ] {
            assert_eq!(hide(text), text);
        }
    }
}
