//! How much of a question a recall row holds, so that a row which shares one common word with it
//! does not count as an answer.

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
/// Without a model the best rows stay whatever they hold.
const KEPT: usize = 3;
/// Matches counted for one word; one with more tells rows apart no better.
const COUNTED: usize = 1_000;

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

/// A question's words and how much each tells, taken from one scope.
pub(crate) struct Question {
    words: Vec<(String, f64)>,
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
        let mut count = c.prepare_cached(&format!(
            "SELECT COUNT(*) FROM (SELECT 1 FROM fts_node x CROSS JOIN node n ON n.id = x.rowid
             WHERE fts_node MATCH ?1{kinds}{} LIMIT {COUNTED})",
            f.scope_sql
        ))?;
        let weigh = |stem: String| {
            let expr = crate::search::quoted(&stem, stem.chars().count() >= 4);
            let n: i64 = count.query_row([&expr], |r| r.get(0))?;
            Ok((expr, ((total as f64 + 1.0) / (n as f64 + 0.5)).ln().max(0.0)))
        };
        Ok(Question { words: stems(question).into_iter().map(weigh).collect::<Result<_>>()? })
    }

    /// The share of the question each of `ids` holds. An absent id holds none of it.
    pub(crate) fn held(&self, c: &Connection, ids: &[i64]) -> Result<HashMap<i64, f64>> {
        let list = ids.iter().map(i64::to_string).collect::<Vec<_>>().join(",");
        let mut have = c.prepare(&format!("SELECT rowid FROM fts_node WHERE fts_node MATCH ?1 AND rowid IN ({list})"))?;
        let all: f64 = self.words.iter().map(|w| w.1).sum();
        let mut held: HashMap<i64, f64> = HashMap::new();
        for (expr, weight) in self.words.iter().filter(|w| w.1 > 0.0) {
            for id in have.query_map([expr], |r| r.get::<_, i64>(0))? {
                *held.entry(id?).or_default() += weight / all;
            }
        }
        Ok(held)
    }
}

/// Which of the ranked `ids` stay without a model.
pub(crate) fn keep(held: &HashMap<i64, f64>, ids: &[i64]) -> Vec<bool> {
    ids.iter().enumerate().map(|(i, id)| i < KEPT || held.get(id).is_some_and(|h| *h >= FLOOR)).collect()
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
}
