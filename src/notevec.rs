//! Vectors of notes, sessions and handoffs, for a question asked in other words (feature
//! `vectors`, with the model and the setting of [`crate::vectors`]).
//!
//! They lie in `FOXDB_HOME/vectors/notes.db`, beside the store: a store used by a build without
//! the feature never sees them, and deleting the file loses nothing. The first question after a
//! change embeds what is new. A row goes when its note does.

use crate::coverage::{MAX_NEAR, NEAR};
use crate::vectors::{Model, model_dir, model_name, quantize, query_model};
use anyhow::Result;
use rusqlite::{Connection, params};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Reading the whole table pays from this many texts on.
const MANY: usize = 200;

struct Vector {
    hash: i64,
    scale: f32,
    values: Vec<i8>,
}

impl Vector {
    fn cosine(&self, q: &[f32]) -> f32 {
        self.values.iter().zip(q).map(|(a, b)| f32::from(*a) * b).sum::<f32>() * self.scale
    }
}

type Vectors = HashMap<i64, Vector>;

/// `what` is `node` or `handoff`: the table whose ids the rows carry.
fn open(what: &str) -> Result<Connection> {
    let path = crate::db::home().join("vectors/notes.db");
    std::fs::create_dir_all(path.parent().expect("vectors folder"))?;
    let c = Connection::open(&path)?;
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    }
    c.busy_timeout(Duration::from_millis(200))?;
    c.execute_batch(&format!(
        "PRAGMA secure_delete = ON;
         CREATE TABLE IF NOT EXISTS {what}(id INTEGER PRIMARY KEY, model TEXT NOT NULL, hash INTEGER NOT NULL, scale REAL NOT NULL, v BLOB NOT NULL);"
    ))?;
    Ok(c)
}

fn stored(side: &Connection, what: &str) -> Result<Vectors> {
    let mut s = side.prepare(&format!("SELECT id, hash, scale, v FROM {what} WHERE model = ?1"))?;
    let rows = s.query_map([model_name()], |r| {
        let values = r.get_ref(3)?.as_blob()?.iter().map(|b| *b as i8).collect();
        Ok((r.get(0)?, Vector { hash: r.get(1)?, scale: r.get(2)?, values }))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn embed(texts: &[(i64, i64, String)]) -> Result<Vec<(i64, Vector)>> {
    use rayon::prelude::*;
    let whole;
    let shared;
    let model: &Model = if texts.len() >= MANY {
        whole = Model::open(&model_dir(), true)?;
        &whole
    } else {
        shared = query_model().ok_or_else(|| anyhow::anyhow!("no model"))?;
        &shared
    };
    let one = |(id, hash, text): &(i64, i64, String)| {
        let (scale, values) = quantize(&model.embed_one(text)?);
        Ok((*id, Vector { hash: *hash, scale, values }))
    };
    texts.par_iter().map(one).collect()
}

/// The vectors of `texts`, from the side store where the text is unchanged. `gone` tells which
/// stored ids have no row any more.
fn vectors(what: &str, texts: Vec<(i64, String)>, gone: impl Fn(&[i64]) -> Result<Vec<i64>>) -> Result<Vectors> {
    let mut side = open(what)?;
    let mut have = stored(&side, what)?;
    let hashed = texts.into_iter().map(|(id, text)| (id, crate::vectors::hash64(text.as_bytes()) as i64, text));
    let wanted: Vec<_> = hashed.collect();
    let ids: std::collections::HashSet<i64> = wanted.iter().map(|w| w.0).collect();
    let missing: Vec<_> = wanted.into_iter().filter(|(id, hash, _)| have.get(id).is_none_or(|v| v.hash != *hash)).collect();
    let others: Vec<i64> = have.keys().filter(|id| !ids.contains(id)).copied().collect();
    let gone = gone(&others)?;
    if !missing.is_empty() || !gone.is_empty() {
        let new = embed(&missing)?;
        // A busy side store only means the work is done again next time.
        let save = |side: &mut Connection| -> rusqlite::Result<()> {
            let tx = side.transaction()?;
            for id in &gone {
                tx.execute(&format!("DELETE FROM {what} WHERE id = ?1"), [id])?;
            }
            for (id, v) in &new {
                let bytes: Vec<u8> = v.values.iter().map(|x| *x as u8).collect();
                tx.execute(
                    &format!("INSERT OR REPLACE INTO {what}(id, model, hash, scale, v) VALUES (?1, ?2, ?3, ?4, ?5)"),
                    params![id, model_name(), v.hash, v.scale, bytes],
                )?;
            }
            tx.commit()
        };
        let _ = save(&mut side);
        have.extend(new);
    }
    have.retain(|id, _| ids.contains(id));
    Ok(have)
}

/// The text a note or a session is embedded as.
fn node_text(kind: &str, name: &str, meta: &str) -> String {
    let m: serde_json::Value = serde_json::from_str(meta).unwrap_or_default();
    if kind == "session" {
        let said = m["decisions"].as_array().into_iter().flatten().filter_map(|d| d["t"].as_str());
        return [name, m["last"].as_str().unwrap_or("")].into_iter().chain(said).collect::<Vec<_>>().join("\n");
    }
    let text = m["text"].as_str().unwrap_or(name);
    match m["reason"].as_str() {
        Some(reason) => format!("{text}. {reason}"),
        None => text.into(),
    }
}

/// Of `ids`, the ones that are no longer in `table`.
fn absent(c: &Connection, table: &str, ids: &[i64]) -> Result<Vec<i64>> {
    let mut s = c.prepare(&format!("SELECT 1 FROM {table} WHERE id = ?1"))?;
    let mut out = vec![];
    for id in ids {
        if !s.exists([id])? {
            out.push(*id);
        }
    }
    Ok(out)
}

/// How near each note and session that `filter` (conditions on `n`) lets through is to `question`.
fn nodes(c: &Connection, question: &str, filter: &str) -> Result<HashMap<i64, f32>> {
    type Cached = (i64, String, Arc<Vectors>);
    static CACHE: Mutex<Option<Cached>> = Mutex::new(None);
    let generation = crate::db::generation(c);
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let known = cache.as_ref().filter(|(g, f, _)| *g == generation && f == filter).map(|x| x.2.clone());
    let all = match known {
        Some(all) => all,
        None => {
            let mut s = c.prepare(&format!(
                "SELECT n.id, n.kind, n.name, COALESCE(n.meta, '') FROM node n WHERE n.kind IN ('memory', 'session'){filter}"
            ))?;
            let rows =
                s.query_map([], |r| Ok((r.get(0)?, node_text(&r.get::<_, String>(1)?, &r.get::<_, String>(2)?, &r.get::<_, String>(3)?))))?;
            let all = Arc::new(vectors("node", rows.collect::<rusqlite::Result<_>>()?, |ids| absent(c, "node", ids))?);
            *cache = Some((generation, filter.into(), all.clone()));
            all
        }
    };
    drop(cache);
    near(&all, question)
}

fn near(all: &Vectors, question: &str) -> Result<HashMap<i64, f32>> {
    let Some(model) = query_model() else { return Ok(HashMap::new()) };
    let q = model.embed_one(question)?;
    Ok(all.iter().map(|(id, v)| (*id, v.cosine(&q))).collect())
}

/// [`nodes`], or None when the arm is off, has no model or fails: the words alone decide then.
pub(crate) fn of_nodes(c: &Connection, question: &str, filter: &str) -> Option<HashMap<i64, f32>> {
    if !crate::config::vectors_on() || !crate::vectors::model_present() {
        return None;
    }
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| nodes(c, question, filter))).ok()?.ok()
}

/// How near a heading is to `question`.
pub(crate) fn of_text(question: &str, text: &str) -> f32 {
    let Some(model) = query_model() else { return 0.0 };
    let (Ok(a), Ok(b)) = (model.embed_one(question), model.embed_one(text)) else { return 0.0 };
    a.iter().zip(&b).map(|(x, y)| x * y).sum()
}

/// The handoffs among `rows` (id, title and body) that are near `question`, nearest first.
pub(crate) fn of_handoffs(c: &Connection, question: &str, rows: Vec<(i64, String)>) -> Vec<i64> {
    if !crate::config::vectors_on() || !crate::vectors::model_present() {
        return vec![];
    }
    let run = || -> Result<Vec<i64>> {
        let all = vectors("handoff", rows, |ids| absent(c, "handoff", ids))?;
        let mut best: Vec<(i64, f32)> = near(&all, question)?.into_iter().filter(|x| x.1 >= NEAR).collect();
        best.sort_by(|a, b| b.1.total_cmp(&a.1).then(b.0.cmp(&a.0)));
        Ok(best.into_iter().take(MAX_NEAR).map(|x| x.0).collect())
    };
    run().unwrap_or_default()
}

/// A deleted note or handoff leaves no vector behind.
pub(crate) fn forget(what: &str, id: i64) {
    if crate::db::home().join("vectors/notes.db").exists()
        && let Ok(side) = open(what)
    {
        let _ = side.execute(&format!("DELETE FROM {what} WHERE id = ?1"), [id]);
    }
}
