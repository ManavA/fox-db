//! How much of a question a recall row holds, so that a row which shares one common word with it
//! does not count as an answer.

use crate::query::Hit;
use crate::search::{Filter, content_words};
use anyhow::Result;
use rusqlite::Connection;
use std::collections::HashMap;

/// Least share of the question, rare words counting more, that makes a row an answer.
pub(crate) const FLOOR: f64 = 0.25;
/// What a full hold counts beside a similarity of 1.
pub(crate) const WEIGHT: f64 = 0.5;
/// Least similarity that makes a row without the question's words an answer.
pub(crate) const NEAR: f32 = 0.2;
/// Most such rows.
pub(crate) const MAX_NEAR: usize = 4;
/// Such a row also needs this share of the best row's score.
pub(crate) const BESIDE_BEST: f64 = 0.6;
/// An archived note can come before active rows that are this much worse.
pub(crate) const CLEARLY: f64 = 0.1;
/// Without a model the best rows stay whatever they hold.
const KEPT: usize = 3;
const FEW: i64 = 10;
/// Matches counted for one word; one with more tells rows apart no better.
const COUNTED: usize = 1_000;
/// Matches of one word read in one pass.
const SCANNED: usize = 5_000;

const ENDINGS: &[&str] = &["ations", "ation", "ings", "ing", "ions", "ion", "ers", "ed", "er", "es", "s"];

/// The beginning that the forms of an English word share. Other words stay whole.
pub(crate) fn stem(word: &str) -> &str {
    if !word.bytes().all(|b| b.is_ascii_lowercase()) || word.len() < 5 {
        return word;
    }
    let short = ENDINGS.iter().find_map(|e| word.strip_suffix(e).filter(|s| s.len() >= 4)).unwrap_or(word);
    short.strip_suffix('e').filter(|s| s.len() >= 4).unwrap_or(short)
}

pub(crate) fn stems(question: &str) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let words = content_words(question);
    words.iter().map(|w| stem(w)).filter(|s| s.chars().count() > 1 && seen.insert(s.to_string())).map(String::from).collect()
}

/// Words as the full-text index has them: runs of letters and digits, lowercase, accents folded.
fn tokens(text: &str) -> Vec<String> {
    const FOLDED: &[(&str, char)] = &[
        ("àáâãäåāăą", 'a'),
        ("çćčĉċ", 'c'),
        ("ďð", 'd'),
        ("èéêëēĕėęě", 'e'),
        ("ìíîïĩīĭį", 'i'),
        ("ñńņň", 'n'),
        ("òóôõöōŏő", 'o'),
        ("ŕřŗ", 'r'),
        ("śŝşš", 's'),
        ("ťţ", 't'),
        ("ùúûüũūŭůűų", 'u'),
        ("ýÿŷ", 'y'),
        ("źżž", 'z'),
    ];
    let fold = |c: char| if c.is_ascii() { c } else { FOLDED.iter().find(|f| f.0.contains(c)).map_or(c, |f| f.1) };
    let words = text.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty());
    words.map(|w| w.chars().flat_map(char::to_lowercase).map(fold).collect()).collect()
}

struct Word {
    /// For the full-text index.
    expr: String,
    tokens: Vec<String>,
    prefix: bool,
    weight: f64,
}

impl Word {
    fn is_in(&self, text: &[String]) -> bool {
        let Some((last, first)) = self.tokens.split_last() else { return false };
        text.windows(self.tokens.len()).any(|part| {
            let (end, start) = part.split_last().expect("a word has tokens");
            start == first && if self.prefix { end.starts_with(last.as_str()) } else { end == last }
        })
    }
}

/// What a row holds of a question.
#[derive(Clone, Copy, Default)]
pub(crate) struct Held {
    /// The share of the question, rare words counting more.
    pub share: f64,
    /// One bit for each word that tells rows apart.
    words: u64,
}

impl Held {
    /// Whether the row holds a word that tells rows apart.
    pub(crate) fn tells(&self) -> bool {
        self.words != 0
    }
}

/// A question's words and how much each tells, taken from one scope.
pub(crate) struct Question {
    words: Vec<Word>,
    /// Too few rows to say which words are common.
    few: bool,
}

impl Question {
    /// `kinds` are the node kinds and `f` the projects a word is counted in, archived notes included.
    pub(crate) fn new(c: &Connection, question: &str, kinds: &[&str], f: &Filter) -> Result<Question> {
        let kinds = format!(" AND n.kind IN ('{}')", kinds.join("','"));
        let total: i64 = if f.scope_sql.is_empty() {
            crate::db::max_id(c)
        } else {
            c.query_row(&format!("SELECT COUNT(*) FROM node n WHERE 1{kinds}{}", f.projects_sql()), [], |r| r.get(0))?
        };
        let within = f.span().map(|(lo, hi)| format!(" AND rowid BETWEEN {lo} AND {hi}")).unwrap_or_default();
        let mut count = c.prepare_cached(&format!(
            "SELECT COUNT(*) FROM (SELECT 1 FROM (SELECT rowid AS rid FROM fts_node WHERE fts_node MATCH ?1{within} LIMIT {SCANNED}) x
             CROSS JOIN node n ON n.id = x.rid WHERE 1{kinds}{} LIMIT {COUNTED})",
            f.scope_sql
        ))?;
        let weigh = |stem: String| {
            let prefix = stem.chars().count() >= 4;
            let expr = crate::search::quoted(&stem, prefix);
            let n: i64 = count.query_row([&expr], |r| r.get(0))?;
            let weight = ((total as f64 + 1.0) / (n as f64 + 0.5)).ln().max(0.0);
            Ok(Word { tokens: tokens(&stem), expr, prefix, weight })
        };
        Ok(Question { words: stems(question).into_iter().take(64).map(weigh).collect::<Result<_>>()?, few: total < FEW })
    }

    /// What each of `hits` holds. The text of notes and digests is at hand; for the rest the index
    /// is asked.
    pub(crate) fn held(&self, c: &Connection, hits: &[Hit]) -> Result<HashMap<i64, Held>> {
        let all: f64 = self.words.iter().map(|w| w.weight).sum();
        let telling = if self.few { 0.0 } else { all / self.words.len().max(1) as f64 / 2.0 };
        let mut held: HashMap<i64, Held> = HashMap::new();
        let mut add = |id: i64, i: usize| {
            let (row, weight) = (held.entry(id).or_default(), self.words[i].weight);
            row.share += weight / all;
            row.words |= u64::from(weight >= telling) << i;
        };
        let useful = || self.words.iter().enumerate().filter(|w| w.1.weight > 0.0);
        let mut unread = vec![];
        for h in hits {
            let Some(text) = own_text(h) else {
                unread.push(h.id);
                continue;
            };
            let text = tokens(&text);
            for (i, _) in useful().filter(|w| w.1.is_in(&text)) {
                add(h.id, i);
            }
        }
        unread.sort_unstable();
        let (Some(first), Some(last)) = (unread.first(), unread.last()) else { return Ok(held) };
        // One pass over the matches costs less than a lookup for each row, up to a point.
        let mut pass = c.prepare_cached(&format!(
            "SELECT rowid FROM fts_node WHERE fts_node MATCH ?1 AND rowid BETWEEN ?2 AND ?3 ORDER BY rowid LIMIT {SCANNED}"
        ))?;
        let mut one = c.prepare_cached("SELECT 1 FROM fts_node WHERE fts_node MATCH ?1 AND rowid = ?2")?;
        for (i, word) in useful() {
            let (mut seen, mut at) = (0, *first);
            for id in pass.query_map(rusqlite::params![word.expr, first, last], |r| r.get::<_, i64>(0))? {
                at = id?;
                seen += 1;
                if unread.binary_search(&at).is_ok() {
                    add(at, i);
                }
            }
            if seen == SCANNED {
                for id in unread.iter().filter(|id| **id > at) {
                    if one.exists(rusqlite::params![word.expr, id])? {
                        add(*id, i);
                    }
                }
            }
        }
        Ok(held)
    }
}

/// The text of a note or a digest as it was indexed. None for a row whose text lies in a file.
fn own_text(h: &Hit) -> Option<String> {
    let meta = h.meta.as_deref()?;
    if h.kind == "session" {
        return Some(crate::sessions::fts_body(&h.name, &serde_json::from_str(meta).ok()?));
    }
    #[derive(serde::Deserialize)]
    struct Text {
        text: String,
        kind: Option<String>,
        reason: Option<String>,
        error: Option<String>,
        file: Option<String>,
    }
    if h.kind != "memory" {
        return None;
    }
    let t: Text = serde_json::from_str(meta).ok()?;
    let parts = [Some(t.text), t.reason, t.error, t.file, t.kind];
    Some(parts.into_iter().flatten().collect::<Vec<_>>().join(" "))
}

/// Decides, best row first, which rows answer the question. The others are counted.
#[derive(Default)]
pub(crate) struct Answers {
    kept: usize,
    near: usize,
    words: u64,
}

impl Answers {
    /// `near` is for a row beside a model: whether it is near enough to count without the words.
    pub(crate) fn keep(&mut self, held: Held, near: Option<bool>) -> bool {
        // One word in common proves little when the model finds the row far off.
        let by_words = held.share >= FLOOR || near != Some(false) && held.words & !self.words != 0;
        let by_nearness = !by_words && near == Some(true) && self.near < MAX_NEAR;
        if !(by_words || by_nearness || near.is_none() && self.kept < KEPT) {
            return false;
        }
        self.near += usize::from(by_nearness);
        self.kept += 1;
        self.words |= held.words;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forms_of_a_word_share_a_stem() {
        for (a, b) in
            [("retried", "retries"), ("store", "stored"), ("cleaning", "clean"), ("translations", "translation"), ("renewing", "renews")]
        {
            assert!(stem(a).starts_with(stem(b)) || stem(b).starts_with(stem(a)), "{a} {b}");
        }
        for whole in ["bus", "sqlite3", "größen", "used", "x_ids"] {
            assert_eq!(stem(whole), whole);
        }
    }

    #[test]
    fn a_word_is_found_in_text_as_in_the_index() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch("CREATE VIRTUAL TABLE t USING fts5(x, tokenize='unicode61 remove_diacritics 2')").unwrap();
        for text in ["Café crane_queue_depth is 12", "Ablösung über Größen", "x ids, x_ids; HTTP 418", "Schlüssel-Bund"] {
            c.execute("DELETE FROM t", []).unwrap();
            c.execute("INSERT INTO t VALUES (?1)", [text]).unwrap();
            for stem in
                ["cafe", "café", "queue", "crane_queue", "queue_dep", "12", "1", "ablos", "größ", "gross", "x_ids", "418", "schluss"]
            {
                let prefix = stem.chars().count() >= 4;
                let expr = crate::search::quoted(stem, prefix);
                let word = Word { tokens: tokens(stem), prefix, weight: 1.0, expr: expr.clone() };
                let index = c.prepare("SELECT 1 FROM t WHERE t MATCH ?1").unwrap().exists([&expr]).unwrap();
                assert_eq!(word.is_in(&tokens(text)), index, "{stem} in {text}");
            }
        }
    }
}
