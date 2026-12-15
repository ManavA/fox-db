//! Read-only task routing and source evidence for natural-language packets.
use crate::project::{self, Project};
use crate::query::{self, FindOpts, Hit};
use crate::{db, qpacket, search};
use anyhow::Result;
use regex::Regex;
use rusqlite::Connection;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::LazyLock;

const SHORTLIST: usize = 24;
const PASSAGES: usize = 8;

static GRAPH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?ix)^(?:(?:who|what|which\s+(?:functions?|methods?|files?))\s+",
        r"(?:calls?|uses?|invokes?|depends?\s+on|implements?)|callers?\s+of|call\s+sites?\s+(?:of|for)",
        r"|blast\s+radius|what\s+breaks\s+if|impact\s+of|trace\s+(?:the\s+)?call)\b"
    ))
    .unwrap()
});
static REQUEST: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:(?:can|could|would) you )?(?:please )?(?:(?:show me|tell me|check|find out|identify|list) )?").unwrap()
});
static BEHAVIOR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:please )?(?:where (?:do we|does (?:the|this|our)|in (?:the|this|our) (?:repo|codebase)|is (?:the|our))|which (?:function|module|method|component|handler|service)|find (?:the )?(?:code|implementation|logic) (?:that|for)|how (?:do we|does (?:this|our|the) (?:repo|app|server|client|codebase)))\b").unwrap()
});
static SKIP: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?ix)\b(?:do\s+not|don['’]t|never|skip|without|avoid|no(?:\s+need\s+to)?)\s+",
        r"(?:(?:use|using|run|running|invoke|invoking|call|calling)\s+)?(?:(?:any|the|a)\s+)?",
        r"(?:(?:external|additional|online)\s+)?(?:fox(?:-?db|_\w+)?|retrieval|rag|mcp|tools?|search|look\s+up)\b",
        r"|\b(?:answer\s+from\s+memory|(?:git|shell|bash)\s+only|use\s+only\s+(?:the\s+)?(?:provided|existing|given|above|git|shell|bash))\b",
        r"|\b(?:(?:just|only)\s+use\s+(?:git|shell|bash)|grep|ripgrep|rg|literal|typo|spelling|formatting|error\s+message)\b",
        r#"|["\n\r]|(?:^|[\s`(])(?:\./|/|[\w.-]+/)[\w./-]+"#,
        r"|\b[\w-]+\.(?:md|json|toml|yaml|yml|html?|css|scss|xml|sql|txt|ini|cfg|env|lock|csv|vue|svelte)\b",
        r"|^(?:please\s+)?(?:where\s+is\s+the\s+best\s+place|how\s+do\s+we\s+",
        r"(?:(?:build|compile|install|deploy|run|test|launch|start|publish|update|upgrade)\s+",
        r"(?:[\w-]+\s+){0,5}(?:tests?|suite|project|app|server|client|repo|dependencies|locally|ci|lint|build)\b",
        r"|check\s+for\s+(?:a\s+)?(?:new\s+)?(?:version|updates?)\b))",
    ))
    .unwrap()
});

fn names_file(q: &str) -> bool {
    q.split(|c: char| !c.is_alphanumeric() && !matches!(c, '_' | '-' | '.'))
        .any(|word| word.contains('.') && crate::lang::for_path(word.trim_end_matches('.')).is_some())
}

/// Reject low-value prompts before opening the index or contacting a model.
pub fn context(cwd: &Path, prompt: &str, budget: usize) -> Result<String> {
    let q = prompt.trim();
    if budget == 0 || q.is_empty() || q.len() > 512 || SKIP.is_match(q) || names_file(q) {
        return Ok(String::new());
    }
    // Match graph requests only at the start of the question.
    let stripped = REQUEST.replace(q, "");
    let q = stripped.as_ref();
    let graph = GRAPH.is_match(q);
    if !graph && !BEHAVIOR.is_match(q) {
        return Ok(String::new());
    }
    let Some(c) = db::open_ro() else { return Ok(String::new()) };
    let Some(p) = project::find(&c, &project::locate(cwd))? else { return Ok(String::new()) };
    if graph {
        static SINGLE: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"(?i)^(?:who calls|what calls|callers of|call sites for|impact of) ([a-z][a-z0-9]*)(?:\(\))?[?.!]?$").unwrap()
        });
        if let Some(caps) = SINGLE.captures(q) {
            return qpacket::graph_only(&c, &p, &format!("`{}`", &caps[1]), budget.min(800));
        }
        return qpacket::graph_only(&c, &p, q, budget.min(800));
    }
    evidence(&c, &p, q, budget.min(800) * 4, true)
}

struct Passage {
    line: usize,
    #[cfg(unix)]
    name: String,
    title: String,
    #[cfg(unix)]
    semantic: String,
    text: String,
    matched: usize,
    score: f64,
}

// In “where do we encrypt the invoice?” the verb distinguishes the operation
// from every function that receives an invoice. Generic verbs leave the object in focus.
fn action_word(q: &str) -> Option<String> {
    static ACTION: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)^(?:please )?(?:where do we|how do we|where does (?:the|this|our) [\w-]+) ([a-z]{3,})(?:\s|$)").unwrap()
    });
    Some(ACTION.captures(q)?[1].to_ascii_lowercase())
}

fn focus_word(q: &str, action: String) -> Option<String> {
    match action.as_str() {
        "handle" | "implement" | "find" | "do" | "use" => {
            q.split_whitespace().last().map(|word| word.trim_end_matches(['?', '.', '!']).to_lowercase())
        }
        _ => Some(action),
    }
}

// Code often names the result of an operation, as in encrypted_payload or verified_identity.
fn past_form(verb: &str) -> String {
    let bytes = verb.as_bytes(); // action_word matches at least three ASCII letters
    let n = bytes.len();
    let vowel = |ch: u8| b"aeiou".contains(&ch);
    if verb.ends_with('e') {
        format!("{verb}d")
    } else if verb.ends_with('y') && !vowel(bytes[n - 2]) {
        format!("{}ied", &verb[..n - 1])
    } else if !vowel(bytes[n - 3])
        && vowel(bytes[n - 2])
        && b"bdgmnprt".contains(&bytes[n - 1])
        && !bytes[..n - 3].iter().copied().any(vowel)
    {
        format!("{verb}{}ed", char::from(bytes[n - 1]))
    } else {
        format!("{verb}ed")
    }
}

struct Question<'a> {
    terms: &'a [String],
    automatic: bool,
    focus: Option<&'a str>,
    inflection: Option<&'a (String, String)>,
}

impl Question<'_> {
    fn words(&self, text: &str) -> Vec<String> {
        let mut words = search::ident_parts(text);
        if let Some((base, verb)) = self.inflection {
            for word in &mut words {
                if word == verb {
                    word.clone_from(base);
                }
            }
        }
        words
    }
}

fn passage(hit: &Hit, source: &str, end: usize, question: &Question<'_>, rank: usize) -> Option<Passage> {
    let Question { terms, automatic, focus, inflection } = *question;
    let action = focus.or_else(|| inflection.map(|(base, _)| base.as_str()));
    let start = usize::try_from(hit.line?).ok()?.checked_sub(1)?;
    let mut lines = source.lines().skip(start.saturating_sub(3));
    let before: Vec<_> = lines.by_ref().take(start.min(3)).collect();
    let docs = before.iter().rev().copied().take_while(|line| {
        let line = line.trim_start();
        line.starts_with("//") || line.starts_with("# ") || line.starts_with("* ") || line.starts_with("/**")
    });
    #[cfg(unix)]
    let comment = docs.clone().next().filter(|line| line.len() <= 2048);
    let mut body = lines.take(end.saturating_sub(start).min(32));
    let first = body.next()?;
    let mut seen = HashSet::new();
    let mut best = (0, first);
    let mut best_line = start + 1;
    let mut action_match = false;
    let definition = (start + 1..).zip(std::iter::once(first).chain(body));
    let comments = (1..=start).rev().zip(docs);
    for (lineno, line) in definition.chain(comments) {
        if line.len() > 2048 {
            continue;
        }
        let words = question.words(line);
        let mut count = 0;
        for term in terms {
            if words.contains(term) {
                seen.insert(term);
                count += 1;
            }
        }
        if lineno > start && action.is_some_and(|word| words.iter().any(|part| part == word)) {
            count += 2;
            action_match = true;
        }
        if count > best.0 || (count > 0 && count == best.0 && best.1 == first) {
            best_line = lineno;
            best = (count, line);
        }
    }
    if first.len() > 2048 {
        return None;
    }
    let name = question.words(&hit.name);
    let name_hits = terms.iter().filter(|t| name.contains(t)).count();
    let mut penalty = 0.0;
    if automatic {
        let path = hit.path.as_deref()?;
        if name_hits > 0 {
            let stem = question.words(Path::new(path).file_stem()?.to_str()?);
            seen.extend(terms.iter().filter(|t| stem.contains(t)));
        }
        let meta = hit.meta.as_deref().and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok());
        if meta.as_ref().is_some_and(|m| m["k"] == "field") && !terms.iter().any(|t| t == "field") {
            return None;
        }
        let in_tests = meta.is_some_and(|m| m["parent"] == "tests");
        if !terms.iter().any(|t| t == "test" || t == "tests") && (search::is_test_path(path) || in_tests || hit.name == "tests") {
            penalty = 0.18;
        }
    }
    let mut text = query::clip(&crate::redact::redact(first.trim()), 160);
    if best.1 != first {
        text.push_str(&format!(" … L{best_line}: "));
        text.push_str(&query::clip(&crate::redact::redact(best.1.trim()), 180));
    }
    #[cfg(unix)]
    let semantic = if std::env::var_os("FOXDB_RERANK_SOCKET").is_some() {
        let excerpt = comment.filter(|line| *line != best.1).unwrap_or("");
        let body = if best.1 == first && !excerpt.is_empty() { "" } else { best.1.trim() };
        crate::redact::redact(&format!("{} {}: {body} {}", hit.path.as_deref()?, hit.name, excerpt.trim()))
    } else {
        String::new()
    };
    let focus_score = if focus.is_some_and(|word| hit.name.eq_ignore_ascii_case(word)) {
        0.20
    } else if action_match {
        0.11
    } else {
        0.0
    };
    Some(Passage {
        line: best_line,
        #[cfg(unix)]
        name: hit.name.clone(),
        title: crate::redact::redact(&query::render(hit, false)),
        #[cfg(unix)]
        semantic,
        text,
        matched: seen.len(),
        score: 1.0 / (rank + 5) as f64 + 0.05 * seen.len() as f64 + 0.04 * name_hits as f64 + focus_score - penalty,
    })
}

pub(crate) fn evidence(c: &Connection, p: &Project, q: &str, room: usize, automatic: bool) -> Result<String> {
    if room < 100 || search::route(q) != search::Route::Text {
        return Ok(String::new());
    }
    // “Which function parses …?” usually names the verb in third person.
    static VERB: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)^which (?:function|module|method|component|handler|service) ([a-z]{4,})s\b").unwrap());
    let mut inflection = None;
    let normalized = if automatic {
        VERB.replace(q, |caps: &regex::Captures| {
            let stem = caps[1].to_ascii_lowercase();
            let base = if let Some(root) = stem.strip_suffix("ie") {
                format!("{root}y")
            } else if ["sse", "she", "che", "xe", "ze"].iter().any(|end| stem.ends_with(end)) {
                stem.trim_end_matches('e').to_string()
            } else {
                stem.clone()
            };
            inflection = Some((base.clone(), format!("{stem}s")));
            format!("{base} {stem}s")
        })
    } else {
        std::borrow::Cow::Borrowed(q)
    };
    let mut terms: Vec<_> = search::terms(&normalized)
        .into_iter()
        .filter(|s| {
            s.len() >= 3
                && !(automatic && s == "file")
                && !matches!(
                    s.as_str(),
                    "our" | "repo" | "codebase" | "which" | "where" | "find" | "function" | "method" | "code" | "implementation"
                )
        })
        .collect();
    let mut keywords = terms.join(" ");
    let action = action_word(q);
    let focus = action.clone().and_then(|word| focus_word(q, word)).filter(|word| terms.contains(word));
    if automatic
        && let Some(base) = action
        && focus.as_ref() == Some(&base)
    {
        let past = past_form(&base);
        keywords.push(' ');
        keywords.push_str(&past);
        inflection = Some((base, past));
    }
    // Search for both forms, but "decode" and "decodes" only support one concept.
    if let Some((base, verb)) = &inflection {
        terms.retain(|t| t != verb);
        if !terms.contains(base) {
            inflection = None;
        }
    }
    if terms.len() < 2 {
        return Ok(String::new());
    }
    let opts = FindOpts { kind: "symbol", all: false, budget: room / 4, limit: SHORTLIST, offset: 0 };
    let hits = search::hits(c, Some(p), if automatic { &keywords } else { q }, &opts, 0)?;
    let mut spans = c.prepare_cached(
        "SELECT n.end_line, f.hash FROM node n JOIN ts_file f ON f.project_id=n.project_id AND f.path=n.path
         WHERE n.id=?1 AND n.project_id=?2 AND n.source='treesitter' AND n.kind='symbol'",
    )?;
    let question = Question { terms: &terms, automatic, focus: focus.as_deref(), inflection: inflection.as_ref() };
    let mut files = HashMap::new();
    let mut passages = Vec::new();
    for (rank, hit) in hits.iter().take(SHORTLIST).enumerate() {
        let Some(path) = hit.path.as_deref() else { continue };
        let Ok((end, hash)) = spans.query_row((hit.id, p.id), |r| Ok((r.get::<_, u32>(0)? as usize, r.get::<_, String>(1)?))) else {
            continue;
        };
        let source = files.entry(path).or_insert_with(|| crate::guard::indexed_source(&p.root, path, &hash));
        if let Some(body) = source.as_deref()
            && let Some(row) = passage(hit, body, end, &question, rank)
            && row.matched >= if automatic { 2 } else { 1 }
        {
            passages.push((path, hit.line, row));
        }
    }
    if automatic {
        // A class and its method can point at the same statement. Prefer more query
        // terms, then the inner definition when both cover the same number.
        let mut best = HashMap::new();
        for (path, start, row) in &passages {
            let quality = (row.matched, *start);
            let current = best.entry((*path, row.line)).or_insert(quality);
            *current = (*current).max(quality);
        }
        passages.retain(|(path, start, row)| best[&(*path, row.line)] == (row.matched, *start));
    }
    let mut passages: Vec<_> = passages.into_iter().map(|(_, _, row)| row).collect();
    passages.sort_by(|a, b| b.score.total_cmp(&a.score));
    passages.truncate(PASSAGES);
    #[cfg(unix)]
    // One extra matched word or name is worth about 0.05. Skip clear winners.
    if passages.len() >= 2
        && passages[0].score - passages[1].score <= 0.12
        && q.len() <= 512
        && std::env::var_os("FOXDB_RERANK_SOCKET").is_some()
        && allow_model(q)
        && let Some(scores) = similarities(q, &passages)
    {
        if std::env::var_os("FOXDB_RERANK_TRACE").is_some() {
            eprintln!("fox: local reranker scored {} passages", scores.len());
        }
        // Equal-name definitions with the same coverage often differ only in index order.
        // Give them the same starting score when the model can distinguish their bodies.
        let mut by_name = HashMap::new();
        for (passage, score) in passages.iter_mut().zip(scores) {
            let best = by_name.entry((&passage.name, passage.matched)).or_insert(passage.score);
            if *best - passage.score <= 0.12 {
                passage.score = *best;
            }
            // E5 cosine similarities cluster tightly. Let a 0.02 margin
            // outweigh a small difference in lexical rank on ambiguous queries.
            passage.score += 5.0 * score;
        }
        passages.sort_by(|a, b| b.score.total_cmp(&a.score));
    }
    if automatic && let Some(top) = passages.first() {
        let threshold = top.matched.saturating_sub(1).max(2);
        passages.retain(|p| p.matched >= threshold);
        passages.truncate(3);
    }
    let mut output = String::new();
    for passage in passages {
        let row = format!("{}\n  | {}\n", passage.title, passage.text);
        if output.len() + row.len() <= room {
            output.push_str(&row);
        }
    }
    Ok(output)
}

#[cfg(unix)]
fn allow_model(q: &str) -> bool {
    static OPT_OUT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?ix)\b(?:no|without|skip|disable|avoid|never|do\s+not|don['’]t)\s+",
            r"(?:(?:use|using|call|calling|run|running|send\s+to)\s+)?",
            r"(?:(?:a|an|the|any|local|external|embedding|language|ai)\s+)*",
            r"(?:models?|embeddings?|encoder|rerank(?:er|ing)?|ai|llms?|e5)\b",
            r"|\b(?:(?:keyword|lexical|text)\s+search\s+only|only\s+(?:use\s+)?(?:keyword|lexical|text)\s+search)\b",
        ))
        .unwrap()
    });
    !OPT_OUT.is_match(q)
}

/// A user-started local encoder can reorder existing evidence. It cannot supply text.
#[cfg(unix)]
fn similarities(q: &str, rows: &[Passage]) -> Option<Vec<f64>> {
    use std::os::unix::{
        fs::{FileTypeExt, MetadataExt, PermissionsExt},
        net::UnixDatagram,
    };
    use std::time::Duration;
    let path = std::path::PathBuf::from(std::env::var_os("FOXDB_RERANK_SOCKET")?);
    let dir = path.parent()?.symlink_metadata().ok()?;
    let socket = path.symlink_metadata().ok()?;
    // SAFETY: geteuid has no arguments or preconditions.
    let uid = unsafe { libc::geteuid() };
    if !path.is_absolute()
        || !dir.is_dir()
        || dir.mode() & 0o077 != 0
        || dir.uid() != uid
        || !socket.file_type().is_socket()
        || socket.uid() != uid
    {
        return None;
    }
    let passages: Vec<_> = rows.iter().map(|p| query::clip(&p.semantic, 512)).collect();
    let data = serde_json::to_vec(&serde_json::json!({"query": crate::redact::redact(q), "passages": passages})).ok()?;
    // Either directory may exceed the Unix socket path limit. The service directory
    // can also be read-only, so prefer the usual temporary directory.
    let system_tmp = std::env::temp_dir();
    let (_tmp, client) = [system_tmp.as_path(), path.parent()?].into_iter().find_map(|base| {
        let tmp = tempfile::Builder::new().prefix("r").permissions(std::fs::Permissions::from_mode(0o700)).tempdir_in(base).ok()?;
        let client = UnixDatagram::bind(tmp.path().join("reply")).ok()?;
        Some((tmp, client))
    })?;
    client.connect(path).ok()?;
    client.set_nonblocking(true).ok()?;
    client.send(&data).ok()?;
    client.set_nonblocking(false).ok()?;
    client.set_read_timeout(Some(Duration::from_millis(500))).ok()?;
    let mut buf = [0u8; 1024];
    let size = client.recv(&mut buf).ok()?;
    if size == buf.len() {
        return None;
    }
    let scores: Vec<f64> = serde_json::from_slice(&buf[..size]).ok()?;
    (scores.len() == rows.len() && scores.iter().all(|s| (-1.0..=1.0).contains(s))).then_some(scores)
}
