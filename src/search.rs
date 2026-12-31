//! `find`: several retrieval arms run in parallel, each producing a ranked list of node ids, fused
//! with weighted reciprocal rank fusion and re-ranked with cheap code-aware features.
//!
//! Arms: exact name, keyword (FTS5 BM25 over identifier-split text), trigram substring, name
//! prefix, and graph neighbours of exact matches. Warm processes share the arms with the cold CLI
//! (the CSR graph only replaces the SQL walk), so both return the same answer. Re-ranking boosts the definition of the
//! queried name, demotes tests, vendored and generated code, and damps repeat hits from one file.
//!
//! Builds with the `vectors` feature can add an opt-in vector arm for sentences (`vectors`).
//!
//! The keyword and substring arms sit behind [`SearchBackend`]. SQLite FTS5 serves them; in
//! builds with the `tantivy` feature a project big enough to get a tantivy index (see
//! `tantivy_index`) is served by that index whenever it is current, and by FTS5 otherwise.

use crate::graph::Graph;
use crate::project::Project;
use crate::query::{FindOpts, Hit, render, render_id, render_skeleton};
use crate::spare::{Row, Tier, tiered_with_positions};
use anyhow::Result;
use rusqlite::Connection;
use std::collections::{BinaryHeap, HashMap, HashSet};

/// RRF constant (Cormack et al.).
pub const RRF_K: f64 = 60.0;

const W_EXACT: f64 = 2.0;
const W_KEYWORD: f64 = 1.0;
const W_SUBSTRING: f64 = 0.6;
const W_NAME: f64 = 0.8;
const W_GRAPH: f64 = 0.3;

const ARM_K: usize = 60;

/// Most id ranges a scoped full-text arm reads (each is one query per term and column).
const MAX_RANGES: usize = 8;

const STOPWORDS: &[&str] = &[
    "a", "an", "and", "are", "as", "at", "be", "by", "do", "does", "did", "for", "from", "how", "i", "in", "is", "it", "its", "of", "on",
    "or", "that", "the", "this", "to", "was", "what", "when", "where", "which", "who", "why", "with", "work", "works", "use", "used",
    "get", "find", "show", "me", "we", "can", "should", "there",
];

/// What a search may return: projects, node kinds and a path prefix. Empty lists mean "any".
/// Backends render it themselves: SQLite as SQL fragments ([`Filter`]), a later engine as its
/// own filter terms.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Scope {
    pub projects: Vec<i64>,
    pub kinds: Vec<String>,
    pub path_prefix: Option<String>,
    /// A project of which only the notes and session digests are in scope: the one that holds the
    /// memory of a linked worktree.
    pub memory_of: Option<i64>,
}

/// Normalized query terms, built once per query; backends build their own syntax from them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Terms {
    /// Words for the keyword arms: whole identifiers and their parts, stopwords dropped,
    /// longest first (see [`terms`]).
    pub words: Vec<String>,
    /// The bare identifier the query is, if it is one (see [`route`]).
    pub ident: Option<String>,
    /// The query contains a qualifier (`Type.member`, `a::b`).
    pub qualified: bool,
}

impl Terms {
    pub fn new(q: &str) -> Terms {
        let ident = identifier(q).map(str::to_string);
        Terms { words: terms_capped(q, if ident.is_some() { 8 } else { BODY_TERMS }), ident, qualified: q.contains(['.', ':']) }
    }
}

/// Which text a keyword search reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Field {
    /// Names, qualified names and paths only: identifier lookups.
    Names,
    /// Everything, symbol doc comments and bodies included: questions in words.
    Body,
}

/// Where a query goes. A bare identifier reads names (exact, keyword over names, prefix,
/// trigram, graph); another single token (a path fragment) reads names and trigrams; words
/// read body text in place of names (exact, body keyword). Mixing names into a question's
/// arms hurt it in the retrieval eval.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Route {
    Ident(String),
    Token,
    Text,
}

pub fn route(q: &str) -> Route {
    match identifier(q) {
        Some(i) => Route::Ident(i.to_string()),
        None if q.trim().contains(char::is_whitespace) => Route::Text,
        None => Route::Token,
    }
}

/// Keyword, substring and prefix retrieval: ranked node ids. SQLite FTS5 implements it today;
/// a tantivy index can implement it later behind the same calls.
pub trait SearchBackend {
    fn keyword(&self, t: &Terms, field: Field, s: &Scope, k: usize) -> Result<Vec<i64>>;
    /// Ids whose path or name contains `needle` (case-insensitive substring).
    fn substring(&self, needle: &str, s: &Scope, k: usize) -> Result<Vec<i64>>;
    /// Ids whose name starts with `ident` (case-insensitive), shortest name first.
    fn prefix(&self, ident: &str, s: &Scope, k: usize) -> Result<Vec<i64>>;
}

/// One change to the searchable rows, for an index kept beside SQLite.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Change {
    pub rowid: i64,
    pub project_id: i64,
    pub op: ChangeOp,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChangeOp {
    Upsert,
    Delete,
}

/// The write side of a derived search index. SQLite stays the system of record: an index
/// applies changes in order (`seq`), reports the generation it reflects per project, and can
/// always be rebuilt from SQLite.
pub trait IndexSink {
    fn apply(&mut self, changes: &[Change], seq: u64) -> Result<()>;
    fn generation(&self, project: i64) -> u64;
    fn rebuild(&mut self, project: i64) -> Result<()>;
}

/// Nearest neighbours of a query vector inside a scope: (node id, similarity), best first.
pub trait VectorBackend {
    fn nearest(&self, v: &[f32], s: &Scope, k: usize) -> Result<Vec<(i64, f32)>>;
}

/// Text to vectors. `vectors::Model` implements it in builds with the `vectors` feature.
pub trait Embedder {
    fn dims(&self) -> usize;
    fn embed(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>>;
}

/// No vector arm: no neighbours. (`vectors::Index` is the opt-in one.)
pub struct NoVectors;

impl VectorBackend for NoVectors {
    fn nearest(&self, _v: &[f32], _s: &Scope, _k: usize) -> Result<Vec<(i64, f32)>> {
        Ok(vec![])
    }
}

/// SQL fragments restricting kind and project, rendered from a [`Scope`]. Built only from fixed
/// strings, integer ids and an escaped path prefix.
#[derive(Clone)]
pub struct Filter {
    pub kind_sql: String,
    pub scope_sql: String,
    /// Node id ranges holding every row in scope (see `db::cover`; they may hold other rows
    /// too), set when the scope is a minority of a shared store: full-text arms then read only
    /// these slices of the index, so a busy neighbouring project cannot slow them. None reads
    /// the whole index. Either way the scope is checked per match before anything is ranked or
    /// cut, so a neighbour cannot push this project's matches out of the window.
    pub ranges: Option<Vec<(i64, i64)>>,
    /// Ids the scope holds (its exact ranges' span), for in-scope term weights.
    pub size: i64,
    /// The scope may hold non-symbol rows (docs, files, notes).
    pub other_kinds: bool,
    /// The scope may hold symbols.
    pub symbols: bool,
}

/// The node kinds behind a `--kind` value (empty: any).
pub fn kinds_for(kind: &str) -> &'static [&'static str] {
    match kind {
        "file" => &["file"],
        "dir" => &["artifact_dir"],
        "doc" => &["doc_section", "milestone"],
        "milestone" => &["milestone"],
        "memory" => &["memory", "session"],
        "recall" => &["memory", "session", "milestone", "doc_section"],
        "symbol" => &["symbol"],
        _ => &[],
    }
}

/// `ranges` and the ids of the notes and digests of project `memory_of`, sorted and merged.
fn with_memory(c: &Connection, mut ranges: Vec<(i64, i64)>, memory_of: Option<i64>) -> Vec<(i64, i64)> {
    let Some(pid) = memory_of else { return ranges };
    let ids = c
        .prepare_cached("SELECT id FROM node WHERE project_id = ?1 AND kind IN ('memory', 'session')")
        .and_then(|mut q| q.query_map([pid], |r| r.get::<_, i64>(0))?.collect::<rusqlite::Result<Vec<_>>>());
    ranges.extend(ids.unwrap_or_default().into_iter().map(|id| (id, id)));
    ranges.sort_unstable();
    let mut merged: Vec<(i64, i64)> = vec![];
    for (lo, hi) in ranges {
        match merged.last_mut() {
            Some(last) if lo <= last.1 + 1 => last.1 = last.1.max(hi),
            _ => merged.push((lo, hi)),
        }
    }
    merged
}

/// The scope of a search from the current project and the options: that project plus the
/// global notes, unless `--all`.
pub fn scope(c: &Connection, cur: Option<&Project>, o: &FindOpts) -> Scope {
    let projects = match (cur, o.all) {
        (Some(p), false) => {
            let global: Option<i64> = c.query_row("SELECT id FROM project WHERE name = '~global'", [], |r| r.get(0)).ok();
            std::iter::once(p.id).chain(global).collect()
        }
        _ => vec![],
    };
    Scope { projects, kinds: kinds_for(o.kind).iter().map(|k| k.to_string()).collect(), path_prefix: None, memory_of: None }
}

impl Filter {
    /// The scope as conditions that may use the project index.
    /// The first and the last id in scope, when the scope has known ids.
    pub(crate) fn span(&self) -> Option<(i64, i64)> {
        let ranges = self.ranges.as_ref()?;
        Some((ranges.iter().map(|r| r.0).min()?, ranges.iter().map(|r| r.1).max()?))
    }

    pub(crate) fn projects_sql(&self) -> String {
        self.scope_sql.replace("(+n.project_id", "(n.project_id")
    }

    /// Render `s` as SQL. With `c`, a scope that is a minority of a shared store also gets the
    /// id ranges its full-text arms read.
    pub fn render(c: Option<&Connection>, s: &Scope) -> Filter {
        let kind_sql = if s.kinds.is_empty() {
            String::new()
        } else {
            format!(" AND n.kind IN ({})", s.kinds.iter().map(|k| format!("'{}'", k.replace('\'', "''"))).collect::<Vec<_>>().join(","))
        } + " AND NOT (n.kind = 'symbol' AND n.path IS NULL)";
        // Archived notes come from [`archive`], after everything else.
        let kind_sql = if s.kinds.is_empty() || s.kinds.iter().any(|k| k == "memory") {
            match c.map(crate::memory::has_archive) {
                Some(Ok(false)) => kind_sql,
                _ => format!("{kind_sql} AND NOT {}", crate::memory::is_archived(c)),
            }
        } else {
            kind_sql
        };
        let projects = s.projects.iter().map(i64::to_string).collect::<Vec<_>>().join(",");
        // Unary `+`: the scope is a filter, never the index to drive the query from.
        let mut scope_sql = match s.memory_of {
            None if s.projects.is_empty() => String::new(),
            None => format!(" AND (+n.project_id IN ({projects}))"),
            Some(id) => format!(" AND (+n.project_id IN ({projects}) OR +n.project_id = {id} AND +n.kind IN ('memory', 'session'))"),
        };
        if let Some(pre) = s.path_prefix.as_deref().filter(|p| !p.is_empty()) {
            let lit = pre.replace('\'', "''");
            scope_sql += &format!(" AND substr(n.path, 1, {}) = '{lit}'", pre.chars().count());
        }
        let symbols = s.kinds.is_empty() || s.kinds.iter().any(|k| k == "symbol");
        let other_kinds = s.kinds.is_empty() || s.kinds.iter().any(|k| k != "symbol");
        let mut f = Filter { kind_sql, scope_sql, ranges: None, size: 0, other_kinds, symbols };
        if let (Some(c), false) = (c, s.projects.is_empty())
            && let Some(rs) = crate::db::ranges(c, &s.projects).map(|rs| with_memory(c, rs, s.memory_of))
            && crate::db::minority(c, &rs)
        {
            // A bounded list of slices; if bridging the interleaved saves made them span most
            // of the store, read the whole index instead (the scope is still applied per match).
            let cov = crate::db::cover(&rs, MAX_RANGES);
            f.size = crate::db::span(&rs);
            f.ranges = (crate::db::span(&cov) * 2 < crate::db::max_id(c)).then_some(cov);
        }
        f
    }
}

/// Split an identifier into lowercase parts: camelCase, PascalCase, snake_case, acronyms, digits.
pub fn ident_parts(s: &str) -> Vec<String> {
    let mut parts = vec![];
    let mut cur = String::new();
    let cs: Vec<char> = s.chars().collect();
    for (i, &ch) in cs.iter().enumerate() {
        if !ch.is_alphanumeric() {
            if !cur.is_empty() {
                parts.push(std::mem::take(&mut cur));
            }
            continue;
        }
        let prev = if i > 0 { Some(cs[i - 1]) } else { None };
        let next = cs.get(i + 1).copied();
        let boundary = match prev {
            Some(p) if p.is_alphanumeric() => {
                (ch.is_uppercase() && (p.is_lowercase() || p.is_ascii_digit()))
                    || (ch.is_uppercase() && p.is_uppercase() && next.is_some_and(|n| n.is_lowercase()))
                    || (ch.is_ascii_digit() != p.is_ascii_digit())
            }
            _ => false,
        };
        if boundary && !cur.is_empty() {
            parts.push(std::mem::take(&mut cur));
        }
        cur.extend(ch.to_lowercase());
    }
    if !cur.is_empty() {
        parts.push(cur);
    }
    parts
}

/// Most terms a sentence query keeps for the body arm (identifier lookups keep 8). In the
/// retrieval eval 12 found as much as 16.
const BODY_TERMS: usize = 12;

/// A body-arm word found in more than this share of the store's rows is left out: BM25 gives it
/// little weight, yet scoring its matches is much of a question's search time. In the retrieval
/// eval 0.1 lost nothing and 0.05 already lost vague questions.
const COMMON_SHARE: f64 = 0.1;

/// Fewest words a body query keeps, common or not (the rarest ones).
const MIN_WORDS: usize = 3;

/// `words` without the ones `table` holds in more than [`COMMON_SHARE`] of the store's rows,
/// keeping at least the [`MIN_WORDS`] rarest. Unchanged when the vocabulary view is missing.
fn prune_common(c: &Connection, table: &str, words: &[String]) -> Vec<String> {
    let Ok(mut q) = c.prepare_cached(&format!("SELECT doc FROM {table}_v WHERE term = ?1")) else { return words.to_vec() };
    let limit = (crate::db::max_id(c) as f64 * COMMON_SHARE).max(50.0) as i64;
    let mut df: Vec<(i64, &String)> = words.iter().map(|w| (q.query_row([w], |r| r.get::<_, i64>(0)).unwrap_or(0), w)).collect();
    if df.iter().filter(|x| x.0 <= limit).count() >= MIN_WORDS {
        return df.into_iter().filter(|x| x.0 <= limit).map(|x| x.1.clone()).collect();
    }
    df.sort_by_key(|x| x.0);
    let keep: HashSet<&String> = df.iter().take(MIN_WORDS).map(|x| x.1).collect();
    words.iter().filter(|w| keep.contains(w)).cloned().collect()
}

/// Normalized query terms: whole identifiers plus their parts, stopwords and one-letter terms
/// dropped, deduplicated, longest (rarest-looking) first, capped at 8. A snake_case word's
/// whole form is squashed (`omap_dma` → `omapdma`), the one term its name indexes as.
pub fn terms(q: &str) -> Vec<String> {
    terms_capped(q, 8)
}

fn terms_capped(q: &str, cap: usize) -> Vec<String> {
    let words: Vec<&str> = q.split(|c: char| !(c.is_alphanumeric() || c == '_')).filter(|w| !w.is_empty()).collect();
    // Long prose (an issue's text): the identifiers in it (`get_proxy`, `RetryMiddleware`,
    // `fetch()`, anything in backticks) go first, then the longest words.
    let prose = words.len() > PROSE_WORDS;
    let code = if prose { code_words(q) } else { HashSet::new() };
    let mut out: Vec<(bool, String)> = vec![];
    let mut seen = HashSet::new();
    for word in words {
        let whole = squash(word);
        let parts = ident_parts(word);
        let is_code = code.contains(word);
        for t in std::iter::once(whole).chain(parts) {
            let t = t.trim_matches('_').to_string();
            if t.chars().count() < 2 || STOPWORDS.contains(&t.as_str()) {
                continue;
            }
            if seen.insert(t.clone()) {
                out.push((is_code, t));
            }
        }
    }
    out.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.chars().count().cmp(&a.1.chars().count())).then(a.1.cmp(&b.1)));
    out.truncate(cap);
    out.into_iter().map(|x| x.1).collect()
}

/// The lowercase words of `text` that carry meaning.
pub(crate) fn content_words(text: &str) -> Vec<String> {
    let words = text.split(|c: char| !(c.is_alphanumeric() || c == '_')).map(str::to_lowercase);
    words.filter(|w| !w.is_empty() && !STOPWORDS.contains(&w.as_str())).collect()
}

/// More words than this make a query prose, whose identifiers are picked out first.
const PROSE_WORDS: usize = 12;

/// The words of `q` shaped like code: snake_case or camelCase names, names called (`f(`) or
/// dotted (`a.b`), and anything in backticks.
fn code_words(q: &str) -> HashSet<&str> {
    let mut out = HashSet::new();
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    for (i, ticked) in q.split('`').enumerate() {
        if i % 2 == 1 {
            out.extend(ticked.split(|c: char| !is_word(c)).filter(|w| w.len() >= 2));
        }
    }
    let mut from = 0;
    for w in q.split(|c: char| !is_word(c)) {
        let at = q[from..].find(w).map_or(from, |k| k + from);
        from = at + w.len();
        if w.len() < 3 || w.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let inner = w.trim_matches('_');
        let snake = inner.contains('_');
        let camel = w.chars().skip(1).any(|c| c.is_uppercase()) && w.chars().any(|c| c.is_lowercase());
        let next = q[from..].chars().next();
        let prev = q[..at].chars().next_back();
        let called = next == Some('(');
        let dotted = next == Some('.') && q[from + 1..].starts_with(|c: char| c.is_alphabetic()) || prev == Some('.');
        if snake || camel || called || dotted {
            out.insert(w);
        }
    }
    out
}

/// One bare identifier (no spaces): exact, name and graph arms apply.
fn identifier(q: &str) -> Option<&str> {
    let q = q.trim();
    if q.is_empty() || q.contains(char::is_whitespace) {
        return None;
    }
    let last = q.rsplit(['.', ':']).find(|s| !s.is_empty()).unwrap_or(q);
    let last = last.split('(').next().unwrap_or(last);
    (!last.is_empty() && last.chars().all(|c| c.is_alphanumeric() || c == '_' || c == '$')).then_some(last)
}

/// The SQLite FTS5 backend. Holds a scope already rendered by the caller (ranges included), so
/// arms running in parallel do not render it again; any other scope is rendered on the call.
pub struct Sqlite<'a> {
    c: &'a Connection,
    rendered: Option<(&'a Scope, &'a Filter)>,
}

impl<'a> Sqlite<'a> {
    pub fn new(c: &'a Connection) -> Sqlite<'a> {
        Sqlite { c, rendered: None }
    }

    pub fn with_filter(c: &'a Connection, s: &'a Scope, f: &'a Filter) -> Sqlite<'a> {
        Sqlite { c, rendered: Some((s, f)) }
    }

    fn filter(&self, s: &Scope) -> std::borrow::Cow<'a, Filter> {
        match self.rendered {
            Some((rs, f)) if rs == s => std::borrow::Cow::Borrowed(f),
            _ => std::borrow::Cow::Owned(Filter::render(Some(self.c), s)),
        }
    }
}

pub(crate) fn quoted(t: &str, prefix: bool) -> String {
    format!("\"{}\"{}", t.replace('"', ""), if prefix { "*" } else { "" })
}

/// FTS5 expression for normalized terms. Words of a sentence are OR'ed and ranked by BM25.
/// Prefix matching is kept to terms of four or more characters, where it is cheap; body text
/// is matched by whole words only (its vocabulary is large, so prefixes there are not cheap).
pub fn match_expr(terms: &[String], prefix: bool) -> String {
    terms.iter().map(|t| quoted(t, prefix && t.chars().count() >= 4)).collect::<Vec<_>>().join(" OR ")
}

/// A single identifier matches as a whole (prefix) or as all of its parts together. A
/// snake_case identifier's whole form is its squashed word (see `inventory::split_ident`).
pub fn ident_expr(ident: &str) -> String {
    let parts = ident_parts(ident);
    let whole = quoted(&squash(ident), true);
    if parts.len() < 2 {
        return whole;
    }
    let n = parts.len();
    let all = parts.iter().enumerate().map(|(i, p)| quoted(p, i + 1 == n && p.chars().count() >= 3)).collect::<Vec<_>>().join(" AND ");
    format!("{whole} OR ({all})")
}

/// An identifier lowercased, underscores dropped: the one term a snake_case name indexes as.
pub fn squash(ident: &str) -> String {
    ident.to_lowercase().chars().filter(|c| *c != '_').collect()
}

impl SearchBackend for Sqlite<'_> {
    fn keyword(&self, t: &Terms, field: Field, s: &Scope, k: usize) -> Result<Vec<i64>> {
        let f = self.filter(s);
        match field {
            Field::Names => {
                let expr = match t.ident.as_deref() {
                    Some(i) if !t.qualified => ident_expr(i),
                    _ => match_expr(&t.words, true),
                };
                Ok(fts_keyword(self.c, "fts_node", &expr, &f, k)?.into_iter().map(|x| x.0).collect())
            }
            Field::Body => {
                // Symbols from the body table; docs, files and notes keep their text in
                // `fts_node`. Both are scored with the same column weights, so one list is
                // merged by score (interleaving by rank gave files half the places). The two
                // run side by side when a second connection opens.
                let sym = f.symbols.then(|| {
                    let mut sf = f.as_ref().clone();
                    sf.kind_sql += " AND n.kind = 'symbol'";
                    sf
                });
                let other = f.other_kinds.then(|| {
                    let mut of = f.as_ref().clone();
                    of.kind_sql += " AND n.kind != 'symbol'";
                    of
                });
                let run = |c: &Connection, table: &str, f: &Filter| -> Result<Vec<(i64, f64)>> {
                    let words = if f.ranges.is_some() { t.words.clone() } else { prune_common(c, table, &t.words) };
                    fts_keyword(c, table, &match_expr(&words, false), f, k)
                };
                let mut all: Vec<(i64, f64)> = vec![];
                match (sym, other) {
                    (Some(sf), Some(of)) => {
                        let side = crate::db::open_ro();
                        let run = &run;
                        let (a, b) = std::thread::scope(|s| {
                            let h = side.map(|c2| {
                                let of = of.clone();
                                s.spawn(move || run(&c2, "fts_node", &of))
                            });
                            let a = run(self.c, "fts_body", &sf);
                            let b = match h {
                                Some(h) => h.join().unwrap_or_else(|_| Ok(vec![])),
                                None => run(self.c, "fts_node", &of),
                            };
                            (a, b)
                        });
                        all.extend(a?);
                        all.extend(b?);
                    }
                    (Some(sf), None) => all.extend(run(self.c, "fts_body", &sf)?),
                    (None, Some(of)) => all.extend(run(self.c, "fts_node", &of)?),
                    (None, None) => {}
                }
                all.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
                Ok(all.into_iter().take(k).map(|x| x.0).collect())
            }
        }
    }

    fn substring(&self, needle: &str, s: &Scope, k: usize) -> Result<Vec<i64>> {
        substring(self.c, needle, &self.filter(s), k)
    }

    fn prefix(&self, ident: &str, s: &Scope, k: usize) -> Result<Vec<i64>> {
        let f = self.filter(s);
        // A NOCASE range scan on the name index: [ident, ident + U+10FFFF).
        let hi = format!("{ident}\u{10FFFF}");
        let sql = format!(
            "SELECT n.id, length(n.name), n.project_id, n.path FROM node n INDEXED BY node_name
             WHERE n.name >= ?1 COLLATE NOCASE AND n.name < ?2 COLLATE NOCASE{}{}",
            f.kind_sql, f.scope_sql
        );
        let mut st = self.c.prepare_cached(&sql)?;
        let mut rows = st.query([ident, hi.as_str()])?;
        // One name-index scan. A file's match below rank k cannot make the final
        // window, so keep at most k candidates per file.
        let mut files = HashMap::<(i64, Option<String>), BinaryHeap<(i64, i64)>>::new();
        let mut count = 0;
        while let Some(r) = rows.next()? {
            let candidate = (r.get(1)?, r.get(0)?);
            let file = files.entry((r.get(2)?, r.get(3)?)).or_default();
            if file.len() < k {
                file.push(candidate);
            } else if let Some(mut worst) = file.peek_mut().filter(|worst| candidate < **worst) {
                *worst = candidate;
            }
            count += 1;
        }
        let mut best = BinaryHeap::new();
        let per_file = if files.len() >= k { 1 } else { k };
        for file in files.into_values() {
            for (rank, (len, id)) in file.into_sorted_vec().into_iter().take(per_file).enumerate() {
                let candidate = (if count > k { rank } else { 0 }, len, id);
                if best.len() < k {
                    best.push(candidate);
                } else if let Some(mut worst) = best.peek_mut().filter(|worst| candidate < **worst) {
                    *worst = candidate;
                }
            }
        }
        Ok(best.into_sorted_vec().into_iter().map(|(_, _, id)| id).collect())
    }
}

/// Keyword retrieval inside a project's id ranges, for a store where other projects hold most
/// of the index. BM25 would read every project's postings for its term statistics, so here the
/// matches (prefix terms included) are weighted by in-scope frequency instead: a whole-word
/// match in the name counts 10, signature 4, path 2, body 1, each times the term's in-scope IDF,
/// and a prefix-only match counts 1 times its IDF, so it ranks below whole-word matches.
fn scoped_keyword(c: &Connection, table: &str, expr: &str, f: &Filter, rs: &[(i64, i64)], k: usize) -> Result<Vec<(i64, f64)>> {
    let exact = expr.replace("\"*", "\"");
    let mut prefixes: Vec<&str> = expr.split('"').collect::<Vec<_>>().windows(2).filter(|w| w[1].starts_with('*')).map(|w| w[0]).collect();
    prefixes.sort_unstable();
    prefixes.dedup();
    let terms: Vec<String> = {
        let mut v: Vec<String> = exact.split('"').skip(1).step_by(2).map(String::from).filter(|t| !t.is_empty()).collect();
        v.sort();
        v.dedup();
        v
    };
    let in_ranges = |m: &str, extra: &str| -> Result<Vec<i64>> {
        let mut out = vec![];
        for (lo, hi) in rs {
            let mut q =
                c.prepare_cached(&format!("SELECT rowid FROM {table} WHERE {table} MATCH ?1 AND rowid BETWEEN {lo} AND {hi}{extra}"))?;
            out.extend(q.query_map([m], |r| r.get::<_, i64>(0))?.flatten());
        }
        Ok(out)
    };
    // The scope and kind are checked per match: the ranges may hold other projects' rows.
    let mut score: HashMap<i64, f64> = in_ranges(expr, &prefilter(f, table))?.into_iter().map(|id| (id, 0.0)).collect();
    if score.is_empty() {
        return Ok(vec![]);
    }
    let total = f.size.max(1) as f64;
    for t in &prefixes {
        let n = in_ranges(&format!("\"{t}\"*"), "")?;
        let idf = ((total - n.len() as f64 + 0.5) / (n.len() as f64 + 0.5) + 1.0).ln();
        for id in n {
            if let Some(s) = score.get_mut(&id) {
                *s += idf;
            }
        }
    }
    for t in &terms {
        let quoted = format!("\"{t}\"");
        let n = in_ranges(&quoted, "")?.len() as f64;
        let idf = ((total - n + 0.5) / (n + 0.5) + 1.0).ln();
        for (col, w) in [("name", 10.0), ("sig", 4.0), ("path", 2.0), ("body", 1.0)] {
            for id in in_ranges(&format!("{{{col}}}: {quoted}"), "")? {
                if let Some(s) = score.get_mut(&id) {
                    *s += w * idf;
                }
            }
        }
    }
    let mut ranked: Vec<(i64, f64)> = score.into_iter().collect();
    ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    ranked.truncate(1000);
    let order: HashMap<i64, (usize, f64)> = ranked.iter().enumerate().map(|(i, x)| (x.0, (i, x.1))).collect();
    let list = ranked.iter().map(|x| x.0.to_string()).collect::<Vec<_>>().join(",");
    let mut q = c.prepare(&format!("SELECT n.id FROM node n WHERE n.id IN ({list}){}{}", f.kind_sql, f.scope_sql))?;
    let mut ids: Vec<i64> = q.query_map([], |r| r.get(0))?.flatten().collect();
    ids.sort_by_key(|id| order[id].0);
    ids.truncate(k);
    Ok(ids.into_iter().map(|id| (id, order[&id].1)).collect())
}

/// How many rows a full-text table has: the first varint of FTS5's own totals. Counting them reads
/// every row's entry.
fn fts_rows(c: &Connection, table: &str) -> Result<i64> {
    let totals: Vec<u8> = c.query_row(&format!("SELECT block FROM {table}_data WHERE id = 1"), [], |r| r.get(0))?;
    let mut rows = 0;
    for byte in totals.iter().take(8) {
        rows = rows << 7 | i64::from(byte & 0x7f);
        if byte & 0x80 == 0 {
            break;
        }
    }
    Ok(rows)
}

/// BM25 for whole words inside a project's id ranges, with the project's own word statistics, so a
/// question finds there what it finds in a store of that project alone. FTS5 knows the statistics
/// of all projects only; each word is scored by itself and its weight replaced.
fn scoped_words(c: &Connection, table: &str, expr: &str, f: &Filter, rs: &[(i64, i64)], k: usize) -> Result<Vec<(i64, f64)>> {
    // As in FTS5, a word in more than half of the rows still counts a little.
    let weight = |total: f64, n: f64| ((total - n + 0.5) / (n + 0.5)).ln().max(1e-6);
    let total = fts_rows(c, table)?;
    let mut holding = c.prepare_cached(&format!("SELECT doc FROM {table}_v WHERE term = ?1"))?;
    let mut words: Vec<(f64, HashMap<i64, f64>)> = vec![];
    for word in expr.split('"').skip(1).step_by(2).collect::<std::collections::BTreeSet<_>>() {
        let everywhere = holding.query_row([word], |r| r.get::<_, i64>(0)).unwrap_or(0);
        let mut found = HashMap::new();
        for (lo, hi) in rs {
            let mut q = c.prepare_cached(&format!(
                "SELECT rowid, -bm25({table}, 10.0, 4.0, 2.0, 1.0) FROM {table} WHERE {table} MATCH ?1 AND rowid BETWEEN {lo} AND {hi}"
            ))?;
            found.extend(q.query_map([format!("\"{word}\"")], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, f64>(1)?)))?.flatten());
        }
        let here = weight(f.size.max(1) as f64, found.len() as f64) / weight(total as f64, everywhere as f64);
        found.values_mut().for_each(|score| *score *= here);
        words.push((found.len() as f64, found));
    }
    words.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut score: HashMap<i64, f64> = HashMap::new();
    for (i, (n, found)) in words.into_iter().enumerate() {
        if i < MIN_WORDS || n <= (f.size as f64 * COMMON_SHARE).max(50.0) {
            for (id, s) in found {
                *score.entry(id).or_default() += s;
            }
        }
    }
    let mut ranked: Vec<(i64, f64)> = score.into_iter().collect();
    ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    let mut allowed = c.prepare_cached(&format!("SELECT 1 FROM node n WHERE n.id = ?1{}{}", f.kind_sql, f.scope_sql))?;
    let mut out = vec![];
    for (id, s) in ranked {
        if out.len() == k {
            break;
        }
        if allowed.exists([id])? {
            out.push((id, s));
        }
    }
    Ok(out)
}

/// The filter as a per-match condition inside the FTS query: only matches that pass are scored
/// and ranked. Empty when nothing restricts the search.
fn prefilter(f: &Filter, table: &str) -> String {
    format!(" AND EXISTS (SELECT 1 FROM node n WHERE n.id = {table}.rowid{}{})", f.kind_sql, f.scope_sql)
}

/// BM25 keyword retrieval over one full-text table (columns name, sig, path, body).
/// Each id comes with its score, higher better, comparable between tables searched the same way.
fn fts_keyword(c: &Connection, table: &str, expr: &str, f: &Filter, k: usize) -> Result<Vec<(i64, f64)>> {
    if expr.is_empty() {
        return Ok(vec![]);
    }
    if let Some(rs) = &f.ranges {
        return if expr.contains('*') { scoped_keyword(c, table, expr, f, rs, k) } else { scoped_words(c, table, expr, f, rs, k) };
    }
    // In a scope, only matches inside it are scored and ranked (one id lookup per match).
    let pre = if f.scope_sql.is_empty() { String::new() } else { prefilter(f, table) };
    let inner = format!("SELECT rowid AS rid, bm25({table}, 10.0, 4.0, 2.0, 1.0) AS score FROM {table} WHERE {table} MATCH ?1{pre}");
    let sql = format!(
        "SELECT n.id, -x.score FROM (SELECT rid, score FROM ({inner}) ORDER BY score LIMIT 1000) x CROSS JOIN node n ON n.id = x.rid
         WHERE 1{}{} ORDER BY x.score LIMIT {k}",
        f.kind_sql, f.scope_sql
    );
    let mut s = c.prepare_cached(&sql)?;
    let ids = s.query_map([expr], |r| Ok((r.get(0)?, r.get(1)?)))?.flatten().collect();
    Ok(ids)
}

/// Ranked ids whose path or name contains `needle` (trigram index).
fn substring(c: &Connection, needle: &str, f: &Filter, k: usize) -> Result<Vec<i64>> {
    if needle.chars().count() < 3 {
        return Ok(vec![]);
    }
    let quoted = format!("\"{}\"", needle.replace('"', ""));
    let Some(rs) = &f.ranges else {
        let pre = if f.scope_sql.is_empty() { String::new() } else { prefilter(f, "fts_trigram") };
        let sql = format!(
            "SELECT n.id FROM (SELECT rowid AS rid, rank FROM fts_trigram WHERE fts_trigram MATCH ?1{pre} ORDER BY rank LIMIT 500) t
               CROSS JOIN node n ON n.id = t.rid WHERE 1{}{} ORDER BY t.rank LIMIT {k}",
            f.kind_sql, f.scope_sql
        );
        let mut s = c.prepare_cached(&sql)?;
        let ids = s.query_map([quoted], |r| r.get(0))?.flatten().collect();
        return Ok(ids);
    };
    // In scope: no BM25 (its statistics would scan every project's matches). Names that
    // contain the needle first, shortest first, then paths that do, shortest first.
    let kinds = prefilter(f, "fts_trigram");
    let mut out: Vec<i64> = vec![];
    for col in ["name", "path"] {
        if rs.is_empty() || out.len() >= k {
            break;
        }
        let inner = rs
            .iter()
            .map(|(lo, hi)| {
                format!(
                    "SELECT * FROM (SELECT rowid AS rid FROM fts_trigram WHERE fts_trigram MATCH ?1 AND rowid BETWEEN {lo} AND {hi}{kinds} LIMIT 5000)"
                )
            })
            .collect::<Vec<_>>()
            .join(" UNION ALL ");
        let order = if col == "name" { "length(n.name), length(n.path)" } else { "length(n.path), length(n.name)" };
        let sql = format!(
            "SELECT n.id FROM ({inner}) t CROSS JOIN node n ON n.id = t.rid WHERE 1{}{} ORDER BY {order}, n.id LIMIT {k}",
            f.kind_sql, f.scope_sql
        );
        let mut s = c.prepare_cached(&sql)?;
        let expr = format!("{{{col}}}: {quoted}");
        for id in s.query_map([expr], |r| r.get::<_, i64>(0))?.flatten() {
            if !out.contains(&id) {
                out.push(id);
            }
        }
    }
    out.truncate(k);
    Ok(out)
}

fn exact_arm(c: &Connection, q: &str, f: &Filter, k: usize) -> Result<Vec<i64>> {
    let q = q.trim();
    let mut ids: Vec<i64> = {
        let sql = format!(
            "SELECT n.id FROM node n WHERE n.name = ?1 COLLATE NOCASE{}{} ORDER BY n.kind != 'symbol', n.id LIMIT {k}",
            f.kind_sql, f.scope_sql
        );
        let mut s = c.prepare_cached(&sql)?;
        s.query_map([q], |r| r.get(0))?.flatten().collect()
    };
    // `Type.member`, `pkg.Name`, `pkga.Server.Start`, `pkg/api/v1/pod.Name`, `module.path.Name`:
    // the member, where every segment of the qualifier points, closest match first. Rows are
    // narrowed in SQL to those whose path or container names the qualifier's last segment.
    if ids.is_empty()
        && let Some((qual, member)) = q.rsplit_once('.')
        && !member.is_empty()
        && !qual.is_empty()
    {
        let last = qual.rsplit(['.', '/']).next().unwrap_or(qual);
        let sql = format!(
            "SELECT n.id, n.path, json_extract(n.meta, '$.parent') FROM node n WHERE n.name = ?1 COLLATE NOCASE AND n.kind = 'symbol'
               AND (n.path LIKE '%' || ?2 || '%' OR json_extract(n.meta, '$.parent') LIKE '%' || ?2){}{}
             ORDER BY instr(n.path, ?3) = 0, instr(COALESCE(json_extract(n.meta, '$.parent'), ''), ?4) = 0, n.id LIMIT 20000",
            f.kind_sql, f.scope_sql
        );
        let mut s = c.prepare_cached(&sql)?;
        // Rows whose path holds the whole qualifier (as a path) or whose container ends it come
        // first, so the closest matches are never cut by the limit.
        let as_path = qual.trim_start_matches('.').replace('.', "/");
        let cont = qual.rsplit('/').next().unwrap_or(qual);
        let rows = s.query_map([member.split('(').next().unwrap_or(member), last, as_path.as_str(), cont], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, Option<String>>(2)?))
        })?;
        let mut v: Vec<(i64, (bool, usize))> = rows
            .flatten()
            .filter_map(|(id, path, parent)| {
                Some((id, crate::tscode::qual_matches_at(path.as_deref().unwrap_or(""), parent.as_deref(), qual)?))
            })
            .collect();
        v.sort_by_key(|(id, m)| (std::cmp::Reverse(*m), *id));
        ids = v.into_iter().map(|x| x.0).take(k).collect();
    }
    Ok(ids)
}

/// Every form an identifier is indexed under, as one FTS5 expression: squashed (`getuser`) and
/// as its words in order (`"get user"`, how text and docs tokenize `get_user`).
fn ident_phrases(ident: &str) -> String {
    let mut v = vec![format!("\"{}\"", squash(ident).replace('"', ""))];
    let parts = ident_parts(ident);
    if parts.len() > 1 {
        v.push(format!("\"{}\"", parts.join(" ").replace('"', "")));
    }
    v.join(" OR ")
}

/// When the queried identifier names a symbol, the answer is that symbol and names that contain
/// it, plus files and docs holding the identifier itself. Rows that only share one of its words
/// (`i` and `contains` for `IContains`) or only sit next to it in the call graph are padding.
fn drop_padding(c: &Connection, hits: Vec<Hit>, ident: &str) -> Vec<Hit> {
    let want = squash(ident);
    let named = |h: &Hit| squash(&h.name).contains(&want) || h.path.as_deref().is_some_and(|p| squash(p).contains(&want));
    // One lookup for every row not named after the identifier: which of them hold it.
    let ask: Vec<String> = hits.iter().filter(|h| !named(h)).map(|h| h.id.to_string()).collect();
    let holds: HashSet<i64> = if ask.is_empty() {
        HashSet::new()
    } else {
        let sql = format!("SELECT rowid FROM fts_node WHERE fts_node MATCH ?1 AND rowid IN ({})", ask.join(","));
        c.prepare(&sql)
            .and_then(|mut q| Ok(q.query_map([ident_phrases(ident)], |r| r.get::<_, i64>(0))?.flatten().collect()))
            .unwrap_or_default()
    };
    hits.into_iter().filter(|h| named(h) || holds.contains(&h.id)).collect()
}

/// Neighbours (callers and callees) of the symbols named `ident` in project `pid`, most connected
/// first. Uses the warm CSR graph when given, else SQL.
pub fn graph_arm(c: &Connection, g: Option<&Graph>, ident: &str, pid: i64, k: usize) -> Result<Vec<i64>> {
    let seeds: Vec<i64> = {
        let mut s = c.prepare_cached(
            "SELECT id FROM node WHERE project_id = ?1 AND kind = 'symbol' AND name = ?2 COLLATE NOCASE ORDER BY id LIMIT 20",
        )?;
        s.query_map(rusqlite::params![pid, ident], |r| r.get(0))?.flatten().collect()
    };
    if seeds.is_empty() {
        return Ok(vec![]);
    }
    let seed_set: HashSet<i64> = seeds.iter().copied().collect();
    let mut count: HashMap<i64, usize> = HashMap::new();
    match g {
        Some(g) => {
            for &s in &seeds {
                for nb in g.callees(s).chain(g.callers(s)) {
                    if !seed_set.contains(&nb) {
                        *count.entry(nb).or_default() += 1;
                    }
                }
            }
        }
        None => {
            let ids = seeds.iter().map(i64::to_string).collect::<Vec<_>>().join(",");
            let sql = format!(
                "SELECT nb FROM (
                   SELECT DISTINCT src, dst AS nb FROM ts_ref WHERE src IN ({ids}) AND src != 0 AND dst != 0
                   UNION SELECT DISTINCT dst, src FROM ts_ref WHERE dst IN ({ids}) AND dst != 0 AND src != 0
                   UNION SELECT src, dst FROM edge WHERE src IN ({ids}) AND kind IN ('CALLS','REFERENCES')
                   UNION SELECT dst, src FROM edge WHERE dst IN ({ids}) AND kind IN ('CALLS','REFERENCES'))"
            );
            let mut s = c.prepare(&sql)?;
            for nb in s.query_map([], |r| r.get::<_, i64>(0))?.flatten() {
                if !seed_set.contains(&nb) {
                    *count.entry(nb).or_default() += 1;
                }
            }
        }
    }
    let mut v: Vec<(i64, usize)> = count.into_iter().collect();
    v.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    Ok(v.into_iter().take(k).map(|x| x.0).collect())
}

/// Graph expansion (lexically anchored, after LARGER): for a question in words, the best symbol
/// hits anchor a one-hop walk over certain references (callers and callees), and each neighbour
/// earns its anchors' scores, less for each place further down an anchor's list. A file the
/// answer calls into, or is called from, then ranks next to it even when it shares none of the
/// query's words. Identifiers are not expanded: one with a definition is answered precisely
/// already, and expanding one without cost recall on the file-localization tasks.
/// Bounded: this many anchors, [`EXPAND_PER_ANCHOR`] neighbours each.
pub const EXPAND_ANCHORS: usize = 5;
/// Neighbours taken per anchor, most connected first.
pub const EXPAND_PER_ANCHOR: usize = 8;
/// A neighbour's share of its anchor's score.
const W_EXPAND: f64 = 0.5;
/// A neighbour ranks below this many of the best text matches, unless its own text put it higher.
const EXPAND_BELOW: usize = 5;
/// A neighbour never outscores the best anchor that links it: at most this share of its score,
/// so the definition a question describes stays above the helpers it calls.
const EXPAND_CEILING: f64 = 0.97;
/// Anchors score at least this share of the best symbol hit: a weak hit's neighbours are noise.
const ANCHOR_MIN: f64 = 0.3;

static EXPAND_OFF: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Run `f` with graph expansion on or off, for tests and benches that compare the two
/// (`FOXDB_EXPAND=0` turns it off for a whole process).
pub fn with_expansion<T>(on: bool, f: impl FnOnce() -> T) -> T {
    let before = EXPAND_OFF.swap(!on, std::sync::atomic::Ordering::SeqCst);
    let r = f();
    EXPAND_OFF.store(before, std::sync::atomic::Ordering::SeqCst);
    r
}

fn expansion_on() -> bool {
    !EXPAND_OFF.load(std::sync::atomic::Ordering::SeqCst) && std::env::var("FOXDB_EXPAND").map_or(true, |v| v != "0")
}

/// One hop from `anchor` over certain references (tree-sitter references that are not guesses,
/// and compiler-resolved edges), most connected first, then by id. The `!= 0` terms let SQLite use
/// the partial indexes on `ts_ref(src)` and `ts_ref(dst)`; without them each hop scans the table.
fn neighbours(c: &Connection, anchor: i64, k: usize) -> Result<Vec<i64>> {
    let mut s = c.prepare_cached(
        "SELECT nb FROM (
           SELECT dst AS nb FROM ts_ref WHERE src = ?1 AND src != 0 AND dst != 0 AND amb = 0
           UNION ALL SELECT src FROM ts_ref WHERE dst = ?1 AND dst != 0 AND src != 0 AND amb = 0
           UNION ALL SELECT dst FROM edge WHERE src = ?1 AND kind IN ('CALLS','REFERENCES')
           UNION ALL SELECT src FROM edge WHERE dst = ?1 AND kind IN ('CALLS','REFERENCES'))
         WHERE nb != ?1 GROUP BY nb ORDER BY COUNT(*) DESC, nb LIMIT ?2",
    )?;
    Ok(s.query_map(rusqlite::params![anchor, k as i64], |r| r.get(0))?.flatten().collect())
}

/// Add the neighbours of the best symbol hits to `scored` (see [`EXPAND_ANCHORS`]): a neighbour
/// already there gains score, a new one joins with its anchors' share, either way no higher than
/// [`EXPAND_CEILING`] of its best anchor (unless it already scored more). Both carry their own
/// feature boost (tests and vendored code stay down). Deterministic: anchors are taken by score,
/// then id; neighbours by connection count, then id.
/// Returns, for each neighbour the walk lifted (one that did not already outscore the ceiling on
/// its own), the anchor that bounds it, for [`keep_below_anchors`].
fn expand(
    c: &Connection,
    scored: &mut Vec<(Hit, f64)>,
    f: &Filter,
    (q, words): (&str, &[String]),
    ident: Option<&str>,
) -> Result<HashMap<i64, i64>> {
    let mut bound: HashMap<i64, i64> = HashMap::new();
    let usable = |h: &Hit| h.kind == "symbol" && !h.path.as_deref().is_some_and(|p| is_test_path(p) || is_vendor_or_generated(p));
    let mut order: Vec<(f64, i64)> = scored.iter().filter(|(h, _)| usable(h)).map(|(h, s)| (*s, h.id)).collect();
    order.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap().then(a.1.cmp(&b.1)));
    let Some(&(best, _)) = order.first() else { return Ok(bound) };
    // Per neighbour: the summed gain, and the best anchor that links it (score and id).
    let mut gain: HashMap<i64, (f64, f64, i64)> = HashMap::new();
    for &(s, a) in order.iter().filter(|(s, _)| *s >= best * ANCHOR_MIN).take(EXPAND_ANCHORS) {
        for (r, nb) in neighbours(c, a, EXPAND_PER_ANCHOR)?.into_iter().enumerate() {
            let e = gain.entry(nb).or_insert((0.0, f64::MIN, 0));
            e.0 += s * W_EXPAND / (1.0 + r as f64 * 0.25);
            // Anchors come best first, so the first to link a neighbour is its best.
            if s > e.1 {
                (e.1, e.2) = (s, a);
            }
        }
    }
    // The strongest text matches keep their places: a neighbour joins below them.
    let mut texts: Vec<f64> = scored.iter().map(|x| x.1).collect();
    texts.sort_by(|a, b| b.total_cmp(a));
    let below = texts[(EXPAND_BELOW - 1).min(texts.len() - 1)] * EXPAND_CEILING;
    let mut fresh: Vec<i64> = vec![];
    let at: HashMap<i64, usize> = scored.iter().enumerate().map(|(i, (h, _))| (h.id, i)).collect();
    for (id, &(g, top, anchor)) in &gain {
        match at.get(id) {
            Some(&i) => {
                let own = scored[i].1;
                let most = (top * EXPAND_CEILING).min(below);
                if own < most {
                    let b = feature_boost(&scored[i].0, q, ident, ident);
                    scored[i].1 = (own + g * b).min(most);
                    bound.insert(*id, anchor);
                }
            }
            None => fresh.push(*id),
        }
    }
    fresh.sort_unstable();
    let mut loaded = load_hits(c, &fresh, f)?;
    for id in fresh {
        if let Some(h) = loaded.remove(&id) {
            let (g, top, anchor) = gain[&id];
            let field = if is_unnamed_field(&h, words) { FIELD } else { 1.0 };
            let s = g.min((top * EXPAND_CEILING).min(below)) * feature_boost(&h, q, ident, ident) * field;
            scored.push((h, s));
            bound.insert(id, anchor);
        }
    }
    Ok(bound)
}

/// After same-file damping, which can lower an anchor below the neighbours it lifted: each lifted
/// neighbour moves to just after its anchor if it came first, so expansion never puts a callee
/// above the definition the question describes. Order is otherwise kept; a neighbour whose anchor
/// is not shown (or a cycle of them) ends the list in its own order.
fn keep_below_anchors(hits: Vec<Hit>, bound: &HashMap<i64, i64>) -> Vec<Hit> {
    if bound.is_empty() {
        return hits;
    }
    let mut out: Vec<Hit> = Vec::with_capacity(hits.len());
    let mut shown: HashSet<i64> = HashSet::new();
    let mut waiting: HashMap<i64, Vec<(usize, Hit)>> = HashMap::new();
    let mut stack: Vec<(usize, Hit)> = vec![];
    for (i, h) in hits.into_iter().enumerate() {
        match bound.get(&h.id) {
            Some(a) if !shown.contains(a) => waiting.entry(*a).or_default().push((i, h)),
            _ => stack.push((i, h)),
        }
        // Emitting a hit releases what waits on it, depth first, in arrival order.
        while let Some((_, h)) = stack.pop() {
            shown.insert(h.id);
            let released = waiting.remove(&h.id).unwrap_or_default();
            out.push(h);
            stack.extend(released.into_iter().rev());
        }
    }
    let mut rest: Vec<(usize, Hit)> = waiting.into_values().flatten().collect();
    rest.sort_by_key(|x| x.0);
    out.extend(rest.into_iter().map(|x| x.1));
    out
}

pub fn is_test_path(p: &str) -> bool {
    let l = p.to_ascii_lowercase();
    l.contains("/test/")
        || l.contains("/tests/")
        || l.starts_with("test/")
        || l.starts_with("tests/")
        || l.contains("/androidtest/")
        || l.contains("__tests__")
        || l.contains("/spec/")
        || l.contains(".spec.")
        || l.contains(".test.")
        || l.contains("_test.")
        || p.rsplit('/').next().is_some_and(|f| f.contains("Test.") || f.contains("Tests.") || f.starts_with("test_"))
}

pub fn is_vendor_or_generated(p: &str) -> bool {
    let l = p.to_ascii_lowercase();
    ["vendor/", "third_party/", "thirdparty/", "external/", "pods/", "node_modules/", "generated/", "/build/", "dist/", "target/"]
        .iter()
        .any(|d| l.starts_with(d) || l.contains(&format!("/{d}")))
        || [".g.dart", ".pb.go", "_pb2.py", ".min.js", ".generated.", "_generated."].iter().any(|s| l.contains(s))
}

/// Fused candidates in final order. `arms` are (weight, ranked ids).
fn fuse(arms: &[(f64, Vec<i64>)]) -> Vec<(i64, f64)> {
    let mut score: HashMap<i64, f64> = HashMap::new();
    for (w, ids) in arms {
        for (r, id) in ids.iter().enumerate() {
            *score.entry(*id).or_default() += w / (RRF_K + r as f64 + 1.0);
        }
    }
    let mut v: Vec<(i64, f64)> = score.into_iter().collect();
    v.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap().then(a.0.cmp(&b.0)));
    v
}

const HIT_COLS: &str = "n.id, n.kind, n.name, n.path, n.line, n.tier, n.size, n.meta, p.name, n.stale, n.sig";

fn load_hits(c: &Connection, ids: &[i64], f: &Filter) -> Result<HashMap<i64, Hit>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let list = ids.iter().map(i64::to_string).collect::<Vec<_>>().join(",");
    let sql =
        format!("SELECT {HIT_COLS} FROM node n JOIN project p ON p.id = n.project_id WHERE n.id IN ({list}){}{}", f.kind_sql, f.scope_sql);
    let mut s = c.prepare(&sql)?;
    let rows = s.query_map([], |r| {
        Ok(Hit {
            id: r.get(0)?,
            kind: r.get(1)?,
            name: r.get(2)?,
            path: r.get(3)?,
            line: r.get(4)?,
            tier: r.get(5)?,
            size: r.get(6)?,
            meta: r.get(7)?,
            project: r.get(8)?,
            stale: r.get::<_, i64>(9)? != 0,
            sig: r.get(10)?,
            refs: None,
        })
    })?;
    let mut hits: HashMap<i64, Hit> = rows.flatten().map(|h| (h.id, h)).collect();
    for h in hits.values_mut() {
        crate::memory::repair_hit(c, h)?;
    }
    Ok(hits)
}

/// The leading literal of an anchored regex. Leave constructs that can change how the
/// prefix is parsed, such as inline flags, to the ordinary search arms.
fn regex_literal_prefix(q: &str) -> Option<&str> {
    let q = q.trim();
    let rest = q.strip_prefix('^')?;
    let end = rest.find(|c: char| !(c.is_alphanumeric() || c == '_')).unwrap_or(rest.len());
    let (literal, suffix) = rest.split_at(end);
    let prefix = if suffix.starts_with(['?', '*', '+', '{']) { &literal[..literal.char_indices().next_back()?.0] } else { literal };
    if prefix.is_empty() {
        return None;
    }

    let mut groups = 0usize;
    let mut in_class = false;
    let mut tail = suffix;
    while let Some(ch) = tail.chars().next() {
        tail = &tail[ch.len_utf8()..];
        match ch {
            '\\' => tail = &tail[tail.chars().next()?.len_utf8()..],
            ']' if in_class => in_class = false,
            '[' if in_class => return None,
            _ if in_class => {}
            '[' => {
                if tail.strip_prefix('^').unwrap_or(tail).starts_with(']') {
                    return None;
                }
                in_class = true;
            }
            '(' => {
                if tail.starts_with('?') && !tail.starts_with("?:") {
                    return None;
                }
                groups += 1;
            }
            ')' => groups = groups.checked_sub(1)?,
            '|' if groups == 0 => return None,
            _ => {}
        }
    }
    Some(prefix)
}

fn name_has_prefix(name: &str, prefix: &str) -> bool {
    name.len() > prefix.len() && name.as_bytes().get(..prefix.len()).is_some_and(|x| x.eq_ignore_ascii_case(prefix.as_bytes()))
}

/// A field that the question does not name. Its few words match a question easily, yet the answer is
/// mostly the type that holds it or the function that uses it.
const FIELD: f64 = 0.8;

fn is_unnamed_field(h: &Hit, words: &[String]) -> bool {
    h.kind == "symbol" && h.meta.as_deref().is_some_and(|x| x.contains("\"k\":\"field\"")) && !words.contains(&squash(&h.name))
}

/// Fewer words than this are a phrase, which may be the title of a document.
const QUESTION_WORDS: usize = 5;

/// Multipliers for a question in words, on top of the fused score. Body text ranks a document or
/// an example that talks about a thing above the code that does it, so those count less, unless
/// the question asks for documentation. A definition whose own name and file name hold three or
/// more words of the question counts more; one or two are often a coincidence. Nearby values gave
/// about the same results (see docs/search-quality.md).
fn question_boost(h: &Hit, words: &[String]) -> f64 {
    const DOCUMENT: f64 = 0.7;
    const EXAMPLE: f64 = 0.5;
    const NAMED: f64 = 0.1;
    const COINCIDENCE: usize = 2;
    if words.iter().any(|w| DOC_WORDS.contains(&w.as_str())) {
        return 1.0;
    }
    let path = h.path.as_deref().unwrap_or("");
    let mut m = 1.0;
    if is_unnamed_field(h, words) {
        m *= FIELD;
    }
    if matches!(h.kind.as_str(), "doc_section" | "file") {
        m *= DOCUMENT;
    }
    if !is_test_path(path) && path.split('/').rev().skip(1).any(|dir| EXAMPLE_DIRS.contains(&dir.to_ascii_lowercase().as_str())) {
        m *= EXAMPLE;
    }
    if h.kind == "symbol" {
        let file = path.rsplit('/').next().unwrap_or("").split(|c: char| !(c.is_alphanumeric() || c == '_'));
        let named: HashSet<String> = ident_parts(&h.name).into_iter().chain(file.flat_map(ident_parts)).collect();
        let shared = words.iter().filter(|w| named.contains(*w)).count();
        m *= 1.0 + NAMED * shared.saturating_sub(COINCIDENCE) as f64;
    }
    m
}

/// A question with one of these words asks for documentation.
const DOC_WORDS: &[&str] = &["doc", "docs", "documentation", "documented", "readme", "guide", "tutorial", "changelog"];

/// Directories of code that shows or tries what the project does.
const EXAMPLE_DIRS: &[&str] = &["testing", "testdata", "example", "examples", "playground", "fixtures", "bench", "benches", "benchmarks"];

/// Code-aware multipliers on top of the fused score.
fn feature_boost(h: &Hit, q: &str, ident: Option<&str>, prefix: Option<&str>) -> f64 {
    let mut m = 1.0;
    let path = h.path.as_deref().unwrap_or("");
    let name_eq = |s: &str| ident.is_some_and(|i| s.eq_ignore_ascii_case(i)) || s.eq_ignore_ascii_case(q.trim());
    match h.kind.as_str() {
        // The definition of the queried name.
        // A tree-sitter field ranks below a same-name function or type (Swift kinds unchanged).
        "symbol" if name_eq(&h.name) => {
            let ts_field = h.meta.as_deref().is_some_and(|x| x.contains("\"k\":\"field\"") && x.contains("\"ts\""));
            // Older indexes can mark a complete C union as a declaration. Only callable
            // prototypes get the lower weight.
            let prototype = h.meta.as_deref().is_some_and(|meta| {
                (meta.contains("\"k\":\"function\"") || meta.contains("\"k\":\"method\""))
                    && (meta.contains("\"d\":1") || meta.contains("\"b\":1"))
            });
            m *= if prototype {
                1.2
            } else if ts_field {
                2.0
            } else {
                3.0
            }
        }
        // A field that only contains the queried name (`requires_crawler_process` for
        // `CrawlerProcess`) is a weak match: an attribute, often repeated in every subclass.
        "symbol" if ident.is_some() && h.meta.as_deref().is_some_and(|x| x.contains("\"k\":\"field\"")) => m *= 0.5,
        // A heading whose title is the query is its definition too.
        "doc_section" | "milestone" if name_eq(&h.name) => m *= 3.0,
        "file" => {
            let stem = h.name.split('.').next().unwrap_or(&h.name);
            if name_eq(stem) || name_eq(&h.name) {
                m *= 1.5;
            }
        }
        _ => {}
    }
    if prefix.is_some_and(|p| name_has_prefix(&h.name, p)) {
        // Prefix matches are the point of a prefix query; keep them above symbols that only
        // share one identifier part.
        m *= 1.7;
    }
    if is_test_path(path) {
        m *= 0.3;
    }
    if is_vendor_or_generated(path) {
        m *= 0.3;
    }
    m
}

/// Same-file damping for identifier lookups: each further hit from a file counts half again.
const DAMP_NAMES: f64 = 0.5;
/// Keep related prefix results visible while making room for other files and names.
const DAMP_PREFIX: f64 = 0.9;
/// For questions in words, the answer often sits beside a better-scoring sibling in its file.
/// Fused scores are flat (1/61, 1/62, ...), so halving one moved it some sixty places; this
/// moves a repeat a few places instead.
const DAMP_TEXT: f64 = 0.95;

/// Greedy re-order: each further hit from a file already shown counts `damp` times as much
/// again, and so does each further symbol of a name already shown (the same attribute or
/// method in every subclass), unless that name is the queried identifier. For a regex lookup,
/// matching symbols come before approximate hits from the normal retrieval arms.
fn damp_same_file(
    scored: Vec<(Hit, f64)>,
    damp: f64,
    ident: Option<&str>,
    prefix: Option<&str>,
    pattern: Option<&regex::Regex>,
) -> Vec<Hit> {
    let mut v: Vec<_> = scored
        .into_iter()
        .map(|(h, s)| {
            let matched = h.kind == "symbol" && pattern.is_some_and(|p| p.is_match(&h.name));
            let name = (h.kind == "symbol" && !ident.is_some_and(|i| h.name.eq_ignore_ascii_case(i))).then(|| h.name.to_lowercase());
            let longer = prefix.is_some_and(|p| name_has_prefix(&h.name, p));
            (h, s, matched, name, longer)
        })
        .collect();
    let mut out = Vec::with_capacity(v.len());
    let mut per_file: HashMap<String, i32> = HashMap::new();
    let mut per_name: HashMap<String, i32> = HashMap::new();
    let exact = |h: &Hit| ident.is_some_and(|name| h.name.eq_ignore_ascii_case(name));
    let mut exact_left = v.iter().filter(|(h, ..)| exact(h)).count();
    while !v.is_empty() {
        let (mut best, mut best_s) = (0, (false, f64::MIN));
        for (i, (h, s, matched, name, longer)) in v.iter().enumerate() {
            if *longer && exact_left > 0 {
                continue;
            }
            let n = h.path.as_ref().map(|p| per_file.get(p).copied().unwrap_or(0)).unwrap_or(0)
                + name.as_ref().and_then(|k| per_name.get(k).copied()).unwrap_or(0);
            let adj = (*matched, s * if *longer { DAMP_PREFIX } else { damp }.powi(n));
            if adj > best_s {
                best = i;
                best_s = adj;
            }
        }
        let (h, _, _, name, _) = v.remove(best);
        exact_left -= usize::from(exact(&h));
        if let Some(p) = &h.path {
            *per_file.entry(p.clone()).or_default() += 1;
        }
        if let Some(k) = name {
            *per_name.entry(k).or_default() += 1;
        }
        out.push(h);
    }
    out
}

/// Give each file a slot when prefix retrieval fills its window or one file takes half the first ten rows.
/// Keep the winner and the score order within both groups.
fn spread_crowded_files(hits: Vec<Hit>, exact: Option<&str>, full_prefix_window: bool) -> Vec<Hit> {
    const FIRST_PAGE: usize = 10;
    if hits.len() < FIRST_PAGE {
        return hits;
    }
    let file_key = |h: &Hit| h.path.as_ref().map(|p| (h.project.clone(), p.clone()));
    let mut counts = HashMap::new();
    for key in hits.iter().take(FIRST_PAGE).filter_map(file_key) {
        *counts.entry(key).or_insert(0) += 1;
    }
    if !full_prefix_window && counts.values().all(|&n| n < FIRST_PAGE / 2) {
        return hits;
    }
    let keep =
        exact.and_then(|name| hits.iter().rposition(|h| h.kind == "symbol" && h.name.eq_ignore_ascii_case(name))).map_or(0, |i| i + 1);
    if keep >= FIRST_PAGE {
        return hits;
    }
    let mut seen = HashSet::new();
    let mut head = Vec::new();
    let mut rest = Vec::new();
    for (i, hit) in hits.into_iter().enumerate() {
        let new_file = file_key(&hit).is_none_or(|key| seen.insert(key));
        if i < keep || head.len() < FIRST_PAGE && new_file {
            head.push(hit);
        } else {
            rest.push(hit);
        }
    }
    head.extend(rest);
    head
}

/// Archived notes shown after the other rows.
const ARCHIVE_ROWS: usize = 5;

/// Lets only archived notes through.
fn archive_filter(c: &Connection, f: &Filter) -> Filter {
    Filter { kind_sql: format!(" AND {}", crate::memory::is_archived(Some(c))), symbols: false, ..f.clone() }
}

/// How near the notes and sessions in scope are to the question, by the model.
type Near = HashMap<i64, f32>;

#[cfg(feature = "vectors")]
fn near(c: &Connection, q: &str, f: &Filter) -> Option<Near> {
    crate::notevec::of_nodes(c, q, &f.projects_sql())
}

#[cfg(not(feature = "vectors"))]
fn near(_: &Connection, _: &str, _: &Filter) -> Option<Near> {
    None
}

/// The nearest ones that `f` lets through.
fn near_ids(c: &Connection, near: Option<&Near>, f: &Filter) -> Result<Vec<i64>> {
    let mut best: Vec<(i64, f32)> = near.into_iter().flatten().map(|x| (*x.0, *x.1)).filter(|x| x.1 >= crate::coverage::NEAR).collect();
    best.sort_by(|a, b| b.1.total_cmp(&a.1).then(b.0.cmp(&a.0)));
    best.truncate(300);
    let ids: Vec<i64> = best.into_iter().map(|x| x.0).collect();
    let known = load_hits(c, &ids, f)?;
    Ok(ids.into_iter().filter(|id| known.contains_key(id)).take(30).collect())
}

/// How well each hit answers `q`: the share of the question it holds, and with a model its nearness.
fn worth(c: &Connection, (q, words): (&str, &crate::coverage::Question), hits: &[Hit], near: Option<&Near>) -> Result<Vec<f64>> {
    let held = words.held(c, hits)?;
    let share = |h: &Hit| held.get(&h.id).map_or(0.0, |held| held.share);
    Ok(hits
        .iter()
        .map(|h| match near {
            Some(near) => f64::from(near_of(near, q, h)) + crate::coverage::WEIGHT * share(h),
            None => share(h),
        })
        .collect())
}

fn near_of(near: &Near, q: &str, h: &Hit) -> f32 {
    near.get(&h.id).copied().unwrap_or_else(|| heading_near(q, h))
}

/// The recall rows that answer `q`, and the weaker ones: an answer holds enough of its words, or a
/// part of the question that no better row holds, or with a model is near it.
fn answers(
    c: &Connection,
    (q, words): (&str, &crate::coverage::Question),
    hits: Vec<Hit>,
    near: Option<&Near>,
    so_far: &mut crate::coverage::Answers,
) -> Result<(Vec<Hit>, Vec<Hit>)> {
    let held = words.held(c, &hits)?;
    let held = |h: &Hit| held.get(&h.id).copied().unwrap_or_default();
    let Some(near) = near else {
        return Ok(hits.into_iter().partition(|h| so_far.keep(held(h), None)));
    };
    let score = |h: Hit| {
        let near = near_of(near, q, &h);
        (f64::from(near) + crate::coverage::WEIGHT * held(&h).share, near, h)
    };
    let mut scored: Vec<_> = hits.into_iter().map(score).collect();
    scored.sort_by(|a, b| b.0.total_cmp(&a.0));
    let enough = scored.first().map_or(0.0, |best| best.0 * crate::coverage::BESIDE_BEST);
    let (kept, weak): (Vec<_>, Vec<_>) =
        scored.into_iter().partition(|(score, near, h)| so_far.keep(held(h), Some(*near >= crate::coverage::NEAR && *score >= enough)));
    let rows = |v: Vec<(f64, f32, Hit)>| v.into_iter().map(|x| x.2).collect();
    Ok((rows(kept), rows(weak)))
}

#[cfg(feature = "vectors")]
fn heading_near(q: &str, h: &Hit) -> f32 {
    if matches!(h.kind.as_str(), "doc_section" | "milestone") { crate::notevec::of_text(q, &h.name) } else { 0.0 }
}

#[cfg(not(feature = "vectors"))]
fn heading_near(_: &str, _: &Hit) -> f32 {
    0.0
}

type ArmFn<'a> = Box<dyn FnOnce(&Connection) -> Result<Vec<i64>> + Send + 'a>;

/// Readers on derived indexes that a long-lived process keeps between searches.
#[cfg(feature = "tantivy")]
pub type DerivedCache = HashMap<i64, crate::tantivy_index::Cached>;
#[cfg(not(feature = "tantivy"))]
pub type DerivedCache = ();

/// The engine behind the keyword and substring arms for one search.
#[derive(Clone)]
enum Engine {
    Fts5,
    #[cfg(feature = "tantivy")]
    Tantivy(crate::tantivy_index::Handle, Scope),
}

impl Engine {
    /// The scope's project's tantivy index when it has one that is current; FTS5 otherwise.
    #[allow(unused_variables)]
    fn choose(c: &Connection, sc: &Scope, cache: Option<&mut DerivedCache>) -> Engine {
        #[cfg(feature = "tantivy")]
        if let Some((h, rest)) = crate::tantivy_index::for_scope(c, sc, cache) {
            return Engine::Tantivy(h, rest);
        }
        Engine::Fts5
    }

    fn keyword(&self, c: &Connection, sc: &Scope, f: &Filter, t: &Terms, field: Field, k: usize) -> Result<Vec<i64>> {
        match self {
            Engine::Fts5 => Sqlite::with_filter(c, sc, f).keyword(t, field, sc, k),
            // An index that fails mid-search (a segment gone under a reader) or panics (a damaged
            // file) never empties the arm: FTS5 answers instead.
            #[cfg(feature = "tantivy")]
            Engine::Tantivy(h, rest) => {
                crate::tantivy_index::search(h.pid, || crate::tantivy_index::Tantivy { c, h, rest }.keyword(t, field, sc, k))
                    .or_else(|_| Sqlite::with_filter(c, sc, f).keyword(t, field, sc, k))
            }
        }
    }

    fn substring(&self, c: &Connection, sc: &Scope, f: &Filter, needle: &str, k: usize) -> Result<Vec<i64>> {
        match self {
            Engine::Fts5 => Sqlite::with_filter(c, sc, f).substring(needle, sc, k),
            #[cfg(feature = "tantivy")]
            Engine::Tantivy(h, rest) => {
                crate::tantivy_index::search(h.pid, || crate::tantivy_index::Tantivy { c, h, rest }.substring(needle, sc, k))
                    .or_else(|_| Sqlite::with_filter(c, sc, f).substring(needle, sc, k))
            }
        }
    }
}

/// Run arms concurrently: the first on `main`, the others on the pool's connections. Falls back
/// to running them one after another on `main` when the pool is too small.
fn run_arms(main: &Connection, pool: &mut [Connection], arms: Vec<(f64, ArmFn<'_>)>) -> Vec<(f64, Vec<i64>)> {
    if arms.is_empty() {
        return vec![];
    }
    if pool.len() + 1 < arms.len() {
        return arms
            .into_iter()
            .enumerate()
            .map(|(i, (w, f))| {
                let t = std::time::Instant::now();
                let r = (w, f(main).unwrap_or_default());
                trace(&format!("arm {i}"), t);
                r
            })
            .collect();
    }
    std::thread::scope(|s| {
        let mut it = arms.into_iter();
        let (w0, f0) = it.next().unwrap();
        let handles: Vec<_> = it
            .zip(pool.iter_mut())
            .enumerate()
            .map(|(i, ((w, f), conn))| {
                s.spawn(move || {
                    let t = std::time::Instant::now();
                    let r = (w, f(conn).unwrap_or_default());
                    trace(&format!("arm {} (parallel)", i + 1), t);
                    r
                })
            })
            .collect();
        let mut out = vec![(w0, f0(main).unwrap_or_default())];
        for h in handles {
            // One place for each arm, also for one that panicked.
            out.push(h.join().unwrap_or_default());
        }
        out
    })
}

/// Shared search state for long-lived processes: CSR graph, connection pool and a result cache,
/// all keyed by the index generation. The arms themselves are the same as the cold path's, so a
/// warm answer is byte-identical to a cold one.
#[derive(Default)]
pub struct Warm {
    database: Option<String>,
    generation: Option<i64>,
    /// Per project: (project generation it was built at, graph).
    graphs: HashMap<i64, (i64, Graph)>,
    /// Graphs being built in the background for searches: (project generation, builder).
    pending: HashMap<i64, (i64, std::thread::JoinHandle<Option<Graph>>)>,
    graph_loads: usize,
    pool: Vec<Connection>,
    cache: HashMap<String, String>,
    hits: usize,
    derived: DerivedCache,
}

const CACHE_MAX: usize = 1024;

impl Warm {
    /// Drop cached answers if the index generation moved. Cheap when it did not. Graphs are
    /// rebuilt lazily, per project, by [`Warm::graph`].
    pub fn refresh(&mut self, c: &Connection) -> Result<bool> {
        let database = c.path();
        if self.database.as_deref() != database {
            *self = Self { database: database.map(str::to_owned), ..Self::default() };
        }
        let g = crate::db::generation(c);
        if self.generation == Some(g) {
            return Ok(false);
        }
        self.cache.clear();
        self.generation = Some(g);
        Ok(true)
    }

    /// Project `pid`'s call graph, rebuilt only when that project's own generation moved.
    pub fn graph(&mut self, c: &Connection, pid: i64) -> Result<&Graph> {
        let g = crate::db::project_generation(c, pid);
        if self.graphs.get(&pid).is_none_or(|x| x.0 != g) {
            let t = std::time::Instant::now();
            let graph = Graph::load_project(c, pid)?;
            trace("graph load", t);
            self.graph_loads += 1;
            self.graphs.insert(pid, (g, graph));
        }
        Ok(&self.graphs[&pid].1)
    }

    /// Project `pid`'s graph if it is current; otherwise start building it in the background
    /// (once per generation) and return None, so the caller walks SQL instead of waiting.
    fn graph_now(&mut self, c: &Connection, pid: i64) -> Option<&Graph> {
        self.collect(false);
        let g = crate::db::project_generation(c, pid);
        if self.graphs.get(&pid).is_some_and(|x| x.0 == g) {
            return Some(&self.graphs[&pid].1);
        }
        if self.pending.get(&pid).is_none_or(|x| x.0 != g) {
            let h = std::thread::spawn(move || {
                let t = std::time::Instant::now();
                let graph = Graph::load_project(&crate::db::open_ro()?, pid).ok();
                trace("graph load (background)", t);
                graph
            });
            // A builder for an older generation is left to finish on its own; its graph is dropped.
            self.pending.insert(pid, (g, h));
        }
        None
    }

    /// Install background graphs that finished (all of them, waiting, when `wait`).
    fn collect(&mut self, wait: bool) {
        let done: Vec<i64> = self.pending.iter().filter(|(_, x)| wait || x.1.is_finished()).map(|(p, _)| *p).collect();
        for pid in done {
            let Some((g, h)) = self.pending.remove(&pid) else { continue };
            if let Ok(Some(graph)) = h.join()
                && self.graphs.get(&pid).is_none_or(|x| x.0 < g)
            {
                self.graph_loads += 1;
                self.graphs.insert(pid, (g, graph));
            }
        }
    }

    /// Wait for background graph builds and install them.
    pub fn settle(&mut self) {
        self.collect(true);
    }

    /// How many project graphs were built so far.
    pub fn graph_loads(&self) -> usize {
        self.graph_loads
    }

    /// `key`'s answer from the generation-keyed cache, or `f()`'s, cached. For read verbs whose
    /// answer depends only on the index (not on files read live from disk).
    pub fn cached(&mut self, c: &Connection, key: String, f: impl FnOnce() -> Result<String>) -> Result<String> {
        self.refresh(c)?;
        if let Some(hit) = self.cache.get(&key) {
            self.hits += 1;
            return Ok(hit.clone());
        }
        let out = f()?;
        if self.cache.len() >= CACHE_MAX {
            self.cache.clear();
        }
        self.cache.insert(key, out.clone());
        Ok(out)
    }

    pub fn cache_hits(&self) -> usize {
        self.hits
    }

    pub fn generation(&self) -> Option<i64> {
        self.generation
    }
}

fn trace(what: &str, t0: std::time::Instant) {
    if std::env::var_os("FOXDB_TRACE").is_some() {
        eprintln!("{what} {:?}", t0.elapsed());
    }
}

/// Cold search: no warm state; arms run in parallel on short-lived read-only connections.
pub fn find(c: &Connection, cur: Option<&Project>, q: &str, o: &FindOpts) -> Result<String> {
    let t0 = std::time::Instant::now();
    let mut pool: Vec<Connection> = (0..4).filter_map(|_| crate::db::open_ro()).collect();
    trace("search pool", t0);
    let viewer = cur.map(|p| crate::project::memory(c, &crate::project::locate_checkout(&p.root))).transpose()?.flatten();
    let refs = SearchRefs { stale_notes: crate::stale_notes::enabled(), ..SearchRefs::new(viewer.as_ref().or(cur)) };
    Ok(find_inner(c, &mut pool, refs, None, cur, q, o)?.0)
}

/// Warm search: graph and connections from `w`, and the generation-keyed result cache.
pub fn find_warm(w: &mut Warm, c: &Connection, cur: Option<&Project>, q: &str, o: &FindOpts) -> Result<String> {
    find_warm_for(w, c, cur, q, o, cur, crate::stale_notes::enabled())
}

pub(crate) fn find_warm_for(
    w: &mut Warm,
    c: &Connection,
    cur: Option<&Project>,
    q: &str,
    o: &FindOpts,
    viewer: Option<&Project>,
    stale_notes: bool,
) -> Result<String> {
    w.refresh(c)?;
    let key = format!("{:?}|{:?}|{}|{q}|{}|{}|{}|{}", cur.map(|p| p.id), viewer.map(|p| p.id), o.kind, o.all, o.budget, o.limit, o.offset);
    if let Some(hit) = w.cache.get(&key) {
        w.hits += 1;
        return Ok(hit.clone());
    }
    while w.pool.len() < 4 {
        match crate::db::open_ro() {
            Some(x) => w.pool.push(x),
            None => break,
        }
    }
    // Only the graph arm reads the graph. A stale or missing one is rebuilt in the background
    // while this search walks SQL: the same neighbours, so the same answer, without the wait.
    let current = match cur {
        Some(p) if identifier(q).is_some() && matches!(o.kind, "any" | "symbol") => w.graph_now(c, p.id).is_some(),
        _ => false,
    };
    let Warm { graphs, pool, derived, .. } = w;
    let refs = SearchRefs { graph: cur.filter(|_| current).and_then(|p| graphs.get(&p.id)).map(|x| &x.1), viewer, stale_notes };
    let (out, live_memory) = find_inner(c, pool, refs, Some(derived), cur, q, o)?;
    if !live_memory {
        if w.cache.len() >= CACHE_MAX {
            w.cache.clear();
        }
        w.cache.insert(key, out.clone());
    }
    Ok(out)
}

#[derive(Clone, Copy)]
struct SearchRefs<'a> {
    graph: Option<&'a Graph>,
    viewer: Option<&'a Project>,
    stale_notes: bool,
}

impl<'a> SearchRefs<'a> {
    fn new(viewer: Option<&'a Project>) -> Self {
        Self { graph: None, viewer, stale_notes: false }
    }
}

fn find_inner(
    c: &Connection,
    pool: &mut [Connection],
    refs: SearchRefs<'_>,
    derived: Option<&mut DerivedCache>,
    cur: Option<&Project>,
    q: &str,
    o: &FindOpts,
) -> Result<(String, bool)> {
    let (mut hits, strong) = ranked(c, pool, refs, derived, cur, q, o, o.offset + o.limit.max(1))?;
    // The weaker matches are a page of their own, after the answers.
    let left_out = if o.offset < strong { hits.len() - strong } else { 0 };
    hits.truncate(hits.len() - left_out);
    let show_project = o.all || cur.is_none();
    let terms: Vec<String> = if o.kind == "recall" { terms(q).iter().map(|t| t.to_lowercase()).collect() } else { vec![] };
    let mut rows: Vec<Row> = hits
        .iter()
        .map(|h| {
            if h.kind == "memory"
                && let Some(row) = crate::memory::recall(c, h, refs.viewer)
            {
                return row;
            }
            if matches!(h.kind.as_str(), "session" | "memory") && o.kind == "recall" {
                let mut row = crate::recall::row(c, h, &terms);
                if h.kind == "session" {
                    row.full = crate::redact::redact(&row.full);
                    row.skeleton = crate::redact::redact(&row.skeleton);
                }
                return row;
            }
            Row { full: render(h, show_project), skeleton: render_skeleton(h, show_project), id: render_id(h) }
        })
        .collect();
    if hits.is_empty() {
        let none = if o.kind == "recall" { "no matches".to_string() } else { format!("no matches for {q:?}") };
        rows.push(Row { full: none.clone(), skeleton: none.clone(), id: none });
    }
    let live_memory = hits.iter().any(|hit| matches!(hit.kind.as_str(), "memory" | "session"));
    let reserve = if live_memory { crate::memory::HEADING.len().div_ceil(4) + 1 } else { 0 };
    let reserve = reserve + if left_out > 0 { 16 } else { 0 };
    let mut positions = (live_memory && refs.stale_notes).then(Vec::new);
    let (mut output, tier) = tiered_with_positions(&rows, o.offset, o.budget.saturating_sub(reserve), o.limit, positions.as_mut());
    if left_out > 0 {
        let noun = if left_out == 1 { "match" } else { "matches" };
        output.push_str(&format!("{left_out} weaker {noun} left out \u{b7} cursor={strong}\n"));
    }
    // Handles alone quote nothing.
    let heading = live_memory && o.budget >= reserve && tier != Tier::Ids;
    if let Some(positions) = positions {
        let max = o.budget.clamp(32, 4000) * 4;
        let room = max.saturating_sub(if heading { crate::memory::HEADING.len() + 1 } else { 0 });
        let marks =
            positions.into_iter().zip(hits.iter().skip(o.offset)).filter_map(|(end, hit)| (hit.kind == "memory").then_some((end, hit.id)));
        output = crate::query::annotate_notes(c, output, room, marks);
    }
    let output = if heading { format!("{}\n{output}", crate::memory::HEADING) } else { output };
    Ok((output, live_memory))
}

/// Ranked hits for `q`, best first, without rendering (`fox eval` reads these). The first
/// `show` symbols carry their reference counts. A recall ends with the matches it calls weaker.
pub fn hits(c: &Connection, cur: Option<&Project>, q: &str, o: &FindOpts, show: usize) -> Result<Vec<Hit>> {
    let mut pool: Vec<Connection> = (0..4).filter_map(|_| crate::db::open_ro()).collect();
    let viewer = cur.map(|p| crate::project::memory(c, &crate::project::locate_checkout(&p.root))).transpose()?.flatten();
    Ok(ranked(c, &mut pool, SearchRefs::new(viewer.as_ref().or(cur)), None, cur, q, o, show)?.0)
}

#[allow(clippy::too_many_arguments)]
fn ranked(
    c: &Connection,
    pool: &mut [Connection],
    refs: SearchRefs<'_>,
    derived: Option<&mut DerivedCache>,
    cur: Option<&Project>,
    q: &str,
    o: &FindOpts,
    show: usize,
) -> Result<(Vec<Hit>, usize)> {
    let mut sc = scope(c, cur, o);
    // A viewer seen from the same folder holds the memory of the checkout in `cur`.
    sc.memory_of = match (cur, refs.viewer) {
        (Some(p), Some(v)) if p.id != v.id && p.root == v.root && !o.all => Some(v.id),
        _ => None,
    };
    let engine = Engine::choose(c, &sc, derived);
    let f = Filter::render(Some(c), &sc);
    let t = Terms::new(q);
    let anchored = q.trim().starts_with('^');
    let ident = if anchored { None } else { t.ident.clone() };
    let pattern = if anchored { regex::Regex::new(q.trim()).ok() } else { None };
    let regex_prefix = pattern.as_ref().and_then(|_| regex_literal_prefix(q));
    let exact_regex = regex_prefix.filter(|p| q.trim().ends_with('$') && q.trim().len() == p.len() + 2);
    let ranked_pattern = pattern.as_ref().filter(|_| regex_prefix.is_some() && exact_regex.is_none());
    let exact = ident.as_deref().or(exact_regex);
    let prefix = ident.as_deref().or(regex_prefix.filter(|p| p.len() >= 4)).or(exact_regex);
    let route = route(q);
    let spread = route != Route::Text && pattern.is_none();

    let words = std::sync::OnceLock::new();
    let mut arms: Vec<(f64, ArmFn)> = vec![];
    {
        let (q, f) = (exact_regex.unwrap_or(q).to_string(), f.clone());
        arms.push((W_EXACT, Box::new(move |c: &Connection| exact_arm(c, &q, &f, ARM_K))));
    }
    {
        // The route: body text for words, names for an identifier or any other single token.
        let field = if route == Route::Text || o.kind == "recall" { Field::Body } else { Field::Names };
        let (t, sc, f, e) = (t.clone(), sc.clone(), f.clone(), engine.clone());
        arms.push((W_KEYWORD, Box::new(move |c: &Connection| e.keyword(c, &sc, &f, &t, field, ARM_K))));
    }
    let past = route == Route::Text && pattern.is_none() && matches!(o.kind, "memory" | "recall");
    let near = if past { near(c, q, &f) } else { None };
    let old = matches!(o.kind, "memory" | "recall") && crate::memory::has_archive(c)?;
    if past {
        let (sf, stems) = (f.clone(), crate::coverage::stems(q));
        arms.push((
            W_KEYWORD,
            Box::new(move |c: &Connection| {
                Ok(fts_keyword(c, "fts_node", &match_expr(&stems, true), &sf, ARM_K)?.into_iter().map(|x| x.0).collect())
            }),
        ));
        // The weights of the question's words, beside the arms. It ranks nothing.
        let (wf, words) = (f.clone(), &words);
        arms.push((
            0.0,
            Box::new(move |c: &Connection| {
                let _ = words.set(crate::coverage::Question::new(c, q, kinds_for(o.kind), &wf)?);
                Ok(vec![])
            }),
        ));
    }
    if old {
        // Without weight: the rows of the archive are taken out again below.
        let (t, sc, f) = (t.clone(), sc.clone(), archive_filter(c, &f));
        arms.push((0.0, Box::new(move |c: &Connection| Sqlite::with_filter(c, &sc, &f).keyword(&t, Field::Body, &sc, ARM_K))));
    }
    let archive_arm = arms.len() - 1;
    // Trigram substring of a single token (a path fragment, part of a name). Words skip it:
    // one word of a sentence matched inside paths agreed with the body arm on the wrong rows.
    if route != Route::Text {
        let (sc, f, needle, e) = (sc.clone(), f.clone(), q.trim().to_string(), engine.clone());
        arms.push((W_SUBSTRING, Box::new(move |c: &Connection| e.substring(c, &sc, &f, &needle, ARM_K))));
    }
    if let Some(id) = ident.clone() {
        let (sc, f) = (sc.clone(), f.clone());
        arms.push((W_NAME, Box::new(move |c: &Connection| Sqlite::with_filter(c, &sc, &f).prefix(&id, &sc, ARM_K))));
    }
    if let (Some(id), Some(p)) = (ident.clone(), cur)
        && matches!(o.kind, "any" | "symbol")
    {
        let g = refs.graph;
        let pid = p.id;
        arms.push((W_GRAPH, Box::new(move |c: &Connection| graph_arm(c, g, &id, pid, 20))));
    }
    // The opt-in vector arm (feature `vectors`, `vectors = true`): sentences of five words or
    // more only, never an identifier, a token or a short phrase; symbols and doc headings of the
    // current project. Off, or without a
    // current index, it adds nothing and the answer is the one above.
    #[cfg(feature = "vectors")]
    if let Some(p) = cur
        && route == Route::Text
        && matches!(o.kind, "any" | "symbol" | "doc")
        && crate::vectors::wants(q)
        && crate::config::vectors_on()
    {
        let (pid, q) = (p.id, q.to_string());
        arms.push((crate::vectors::W_VECTOR, Box::new(move |c: &Connection| crate::vectors::arm(c, pid, &q, ARM_K))));
    }
    let t0 = std::time::Instant::now();
    let mut ranked = run_arms(c, pool, arms);
    let mut old_ids = if old { ranked.remove(archive_arm).1 } else { vec![] };
    if near.is_some() {
        // Nearness decides in [`answers`]; here it only brings the rows in.
        ranked.push((0.0, near_ids(c, near.as_ref(), &f)?));
    }
    trace("search arms", t0);

    let full_prefix_window = ranked.iter().any(|(weight, ids)| *weight == W_NAME && ids.len() == ARM_K);
    let fused = fuse(&ranked);
    // File promotion looks past the requested page, so every cursor needs the same candidates.
    // So do the pages of a recall, whose rows are weighed against each other.
    let first = if past { show.max(90) } else { (show * 3 + 30).max(90) };
    let top = if spread { fused } else { fused.into_iter().take(first).collect() };
    let ids: Vec<i64> = top.iter().map(|x| x.0).collect();
    let mut hits = load_hits(c, &ids, &f)?;
    if let Some(p) = cur {
        let of_files = |kind: &str| matches!(kind, "symbol" | "file" | "doc_section" | "milestone");
        hits.retain(|_, h| {
            h.project != p.name || !of_files(&h.kind) || !h.path.as_ref().is_some_and(|path| crate::fresh::is_gone(&p.root, path))
        });
    }
    let memory_showing = crate::memory::showing(crate::config::get(), c, refs.viewer);
    let parent = crate::handoff::parent_project(c)
        .and_then(|id| crate::project::by_id(c, id))
        .filter(|p| crate::memory::showing(crate::config::get(), c, Some(p)));
    let question = route == Route::Text && pattern.is_none() && q.split_whitespace().count() >= QUESTION_WORDS;
    let mut scored: Vec<(Hit, f64)> = top
        .into_iter()
        .filter_map(|(id, s)| hits.remove(&id).map(|h| (h, s)))
        .filter(|(h, _)| {
            h.kind != "session" || (memory_showing && [refs.viewer, parent.as_ref()].into_iter().flatten().any(|p| p.name == h.project))
        })
        .filter(|(h, _)| (h.kind != "memory" || memory_showing) && crate::memory::visible(c, h, refs.viewer))
        .map(|(h, s)| {
            let b = feature_boost(&h, q, exact, prefix) * if question { question_boost(&h, &t.words) } else { 1.0 };
            (h, s * b)
        })
        .collect();
    // A question in words folds in the neighbours of its best symbol hits (see `EXPAND_ANCHORS`).
    let mut bound = HashMap::new();
    if cur.is_some() && route == Route::Text && ranked_pattern.is_none() && matches!(o.kind, "any" | "symbol") && expansion_on() {
        bound = expand(c, &mut scored, &f, (q, &t.words), ident.as_deref())?;
        trace("search expand", t0);
    }
    let hits = damp_same_file(scored, if route == Route::Text { DAMP_TEXT } else { DAMP_NAMES }, exact, prefix, ranked_pattern);
    let mut hits = keep_below_anchors(hits, &bound);
    if let Some(id) = ident.as_deref()
        && route != Route::Text
        && matches!(o.kind, "any" | "symbol")
        && hits.iter().any(|h| h.kind == "symbol" && h.name.eq_ignore_ascii_case(id))
    {
        hits = drop_padding(c, hits, id);
    }
    if spread {
        hits = spread_crowded_files(hits, exact, full_prefix_window);
    }
    let mut so_far = crate::coverage::Answers::default();
    let mut weak = vec![];
    if let Some(words) = words.get() {
        (hits, weak) = answers(c, (q, words), hits, near.as_ref(), &mut so_far)?;
    }
    if hits.iter().any(|h| h.kind == "memory") {
        let fetch = |id| load_hits(c, &[id], &f).ok()?.remove(&id).filter(|h| crate::memory::visible(c, h, refs.viewer));
        hits = crate::memory::newest_first(c, hits, q, fetch)?;
        weak.retain(|w| !hits.iter().any(|h| h.id == w.id));
    }
    if old && memory_showing {
        let f = archive_filter(c, &f);
        let more = near_ids(c, near.as_ref(), &f)?.into_iter().filter(|id| !old_ids.contains(id)).collect::<Vec<_>>();
        old_ids.extend(more);
        let mut rows = load_hits(c, &old_ids, &f)?;
        let rows = old_ids.iter().filter_map(|id| rows.remove(id)).filter(|h| crate::memory::visible(c, h, refs.viewer)).collect();
        let (mut kept, more) = match words.get() {
            Some(words) => answers(c, (q, words), rows, near.as_ref(), &mut so_far)?,
            None => (rows, vec![]),
        };
        let worth = |hits: &[Hit]| words.get().map(|words| worth(c, (q, words), hits, near.as_ref())).transpose();
        if let (Some(mut active), Some(archived)) = (worth(&hits)?, worth(&kept)?) {
            let mut ranked: Vec<_> = archived.into_iter().zip(kept).collect();
            ranked.sort_by(|a, b| b.0.total_cmp(&a.0));
            weak.extend(ranked.split_off(ranked.len().min(ARCHIVE_ROWS)).into_iter().map(|x| x.1));
            // The best one is third beside active rows about the matter, for its text can be out of
            // date. The others leave the first three alone and follow what holds about as much.
            let near_enough = |h: &Hit| near.as_ref().is_some_and(|near| near_of(near, q, h) >= crate::coverage::NEAR);
            let matched = match words.get() {
                Some(words) => words.held(c, &hits)?.values().any(crate::coverage::Held::tells) || hits.iter().any(near_enough),
                None => !hits.is_empty(),
            };
            // The active row that holds the most stays above the archive.
            let best = (0..active.len()).fold(0, |best, i| if active[i] > active[best] { i } else { best });
            if matched && best > 1 {
                let (row, held) = (hits.remove(best), active.remove(best));
                hits.insert(1, row);
                active.insert(1, held);
            }
            for (above, (worth, h)) in ranked.into_iter().enumerate() {
                let place = active.iter().rposition(|a| *a + crate::coverage::CLEARLY > worth).map_or(0, |i| i + 1);
                let place = match above {
                    0 if matched => 2,
                    0 => place.min(2),
                    _ => place.max(2),
                };
                hits.insert((place + above).min(hits.len()), h);
            }
        } else {
            weak.extend(kept.split_off(kept.len().min(ARCHIVE_ROWS)));
            let mut kept = kept.into_iter();
            if let Some(best) = kept.next() {
                hits.insert(hits.len().min(2), best);
            }
            hits.extend(kept);
        }
        weak.extend(more);
    }
    let strong = hits.len();
    hits.extend(weak);
    for h in hits.iter_mut().take(show).filter(|h| h.kind == "symbol") {
        h.refs = c
            .query_row(
                "SELECT (SELECT COUNT(*) FROM edge WHERE dst = ?1 AND kind IN ('CALLS','REFERENCES')) + (SELECT COUNT(*) FROM ts_ref WHERE dst = ?1 AND dst != 0)",
                [h.id],
                |r| r.get(0),
            )
            .ok();
    }
    trace("search rank+refs", t0);
    Ok((hits, strong))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefix_results_keep_distinct_names_near_the_top() {
        let hit = |name: &str, path: &str| Hit {
            id: 0,
            kind: "symbol".into(),
            name: name.into(),
            path: Some(path.into()),
            line: Some(1),
            tier: None,
            size: None,
            meta: None,
            project: String::new(),
            stale: false,
            sig: None,
            refs: None,
        };
        let candidates =
            vec![(hit("widget_alpha", "a.c"), 0.030), (hit("widget_alpha", "b.c"), 0.029), (hit("widget_bravo", "c.c"), 0.028)];
        let hits = damp_same_file(candidates, DAMP_NAMES, Some("widget"), Some("widget"), None);
        assert_eq!(hits[1].name, "widget_bravo");
    }

    #[test]
    fn every_regex_match_has_the_inferred_prefix() {
        for (pattern, witness, expected) in [
            ("^widget?ready", "widgeready", Some("widge")),
            ("^widget{0}ready", "widgeready", Some("widge")),
            ("^widget|also_widget_ready", "also_widget_ready", None),
            ("^widget(?:_part|_ready)$", "widget_ready", Some("widget")),
            (r"^widget\|ready$", "widget|ready", Some("widget")),
            ("^widget[|_]ready$", "widget_ready", Some("widget")),
            ("^widget(?:_ready)|another$", "another", None),
            ("^wid(?i:get)$", "widGET", None),
        ] {
            assert!(regex::Regex::new(pattern).unwrap().is_match(witness));
            assert_eq!(regex_literal_prefix(pattern), expected, "{pattern}");
        }
    }

    #[test]
    fn prose_queries_keep_their_identifiers() {
        let q = "Unfortunately, intermittently, the downloader middleware misbehaves considerably \
                 whenever authenticated requests traverse misconfigured infrastructure; get_proxy \
                 returns inconsistent credentials and `ProxyMW` misreports everything";
        let t = super::terms(q);
        assert!(t.contains(&"getproxy".to_string()) && t.contains(&"proxymw".to_string()), "{t:?}");
        let short = super::terms("where does get_proxy read credentials");
        assert!(short.contains(&"getproxy".to_string()), "{short:?}");
    }

    #[test]
    fn identifier_parts_cover_camel_snake_acronyms_and_digits() {
        assert_eq!(ident_parts("PlayerViewModel"), ["player", "view", "model"]);
        assert_eq!(ident_parts("load_user_name"), ["load", "user", "name"]);
        assert_eq!(ident_parts("HTTPServer2Config"), ["http", "server", "2", "config"]);
        assert_eq!(ident_parts("src/ui/HomeShelf.kt"), ["src", "ui", "home", "shelf", "kt"]);
    }

    #[test]
    fn terms_drop_stopwords_keep_whole_identifiers_and_cap() {
        let t = terms("how does subtitleSelection work");
        assert!(t.contains(&"subtitleselection".to_string()) && t.contains(&"subtitle".to_string()), "{t:?}");
        assert!(!t.iter().any(|x| x == "how" || x == "does" || x == "work"), "{t:?}");
        assert!(terms("a b c d e f g h i j k l m n o p q r s t u v w x y z aa bb cc dd ee ff gg hh ii jj").len() <= 8);
    }

    #[test]
    fn rrf_rewards_agreement_between_arms() {
        let f = fuse(&[(1.0, vec![1, 2, 3]), (1.0, vec![3, 1]), (0.5, vec![3])]);
        assert_eq!(f[0].0, 3);
        assert_eq!(f[1].0, 1);
    }

    #[test]
    fn path_classes() {
        assert!(is_test_path("app/src/test/kotlin/FooTest.kt"));
        assert!(is_test_path("web/src/foo.spec.ts"));
        assert!(!is_test_path("app/src/main/kotlin/Contest.kt"));
        assert!(is_vendor_or_generated("vendor/lib/x.go"));
        assert!(is_vendor_or_generated("app/build/generated/R.kt"));
        assert!(!is_vendor_or_generated("app/src/main/Builder.kt"));
    }
}
