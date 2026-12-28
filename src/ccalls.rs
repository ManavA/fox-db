mod clang;
mod fallback;

use crate::{lang, tsindex};
use rusqlite::{Connection, params};
use std::collections::HashMap;
use std::io;
use std::path::Path;

type Proofs = HashMap<(String, u32, String), (String, u32)>;

pub(crate) fn applies(path: &str) -> bool {
    lang::for_path(path).is_some_and(|l| matches!(l.name, "c" | "cpp"))
}

pub(crate) fn indexed_files(db: &Connection, pid: i64) -> rusqlite::Result<HashMap<String, String>> {
    let mut q = db.prepare_cached("SELECT path, hash FROM ts_file WHERE project_id = ?1 AND lang IN ('c', 'cpp')")?;
    q.query_map([pid], |r| Ok((r.get(0)?, r.get(1)?)))?.collect()
}

fn compile_database(root: &Path) -> io::Result<Option<Vec<u8>>> {
    match std::fs::read(root.join("compile_commands.json")) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn compile_fingerprint(database: Option<&[u8]>) -> String {
    database.map_or_else(|| "absent".to_owned(), |bytes| format!("hash:{}", tsindex::content_hash(bytes)))
}

pub(crate) fn proof_current(db: &Connection, pid: i64, root: &Path) -> bool {
    let Ok(database) = compile_database(root) else { return false };
    let fingerprint = compile_fingerprint(database.as_deref());
    db.query_row("SELECT v FROM meta WHERE k = 'ccompile:' || ?1", [pid], |row| row.get::<_, String>(0))
        .is_ok_and(|indexed| indexed == fingerprint)
}

type SiteTargets = HashMap<u32, HashMap<String, i64>>;

pub(crate) struct CallProofs {
    targets: HashMap<String, SiteTargets>,
}

pub(crate) struct Prepared {
    fingerprint: Option<String>,
    proofs: Proofs,
}

impl Prepared {
    pub(crate) fn new(root: &Path, files: HashMap<String, String>) -> Self {
        let Ok(database) = compile_database(root) else {
            return Self { fingerprint: None, proofs: Proofs::new() };
        };
        let fingerprint = Some(compile_fingerprint(database.as_deref()));
        let files: Vec<_> = files.into_iter().collect();
        let proofs = match database {
            Some(database) => {
                // Clang reads the files it needs. Verify them against the index first.
                if files
                    .iter()
                    .all(|(path, expected)| std::fs::read(root.join(path)).is_ok_and(|src| tsindex::content_hash(&src) == *expected))
                {
                    clang::proofs(root, &database, files.iter().map(|(path, _)| path.as_str())).unwrap_or_default()
                } else {
                    Proofs::new()
                }
            }
            None => fallback::proofs(root, &files),
        };
        Self { fingerprint, proofs }
    }

    pub(crate) fn store(self, db: &Connection, pid: i64) -> anyhow::Result<CallProofs> {
        let Self { fingerprint, proofs } = self;
        if let Some(fingerprint) = fingerprint {
            db.execute("INSERT OR REPLACE INTO meta(k, v) VALUES ('ccompile:' || ?1, ?2)", params![pid, fingerprint])?;
        } else {
            db.execute("DELETE FROM meta WHERE k = 'ccompile:' || ?1", [pid])?;
        }
        let mut targets = HashMap::<String, SiteTargets>::new();
        if proofs.is_empty() {
            return Ok(CallProofs { targets });
        }
        let mut sites = db.prepare_cached(
            "SELECT COUNT(*) FROM ts_ref WHERE project_id = ?1 AND path = ?2 AND line = ?3 AND name = ?4 AND kind = 'call'",
        )?;
        let mut definitions = db.prepare_cached(
            "SELECT id FROM node WHERE project_id = ?1 AND path = ?2 AND line = ?3 AND name = ?4
             AND kind = 'symbol' AND source = 'treesitter' AND json_extract(meta, '$.d') IS NULL
             AND json_extract(meta, '$.k') IN ('function', 'method') LIMIT 2",
        )?;
        let mut ids = HashMap::new();
        for ((path, line, name), (def_path, def_line)) in proofs {
            let key = (def_path, def_line, name);
            let id = match ids.entry(key.clone()) {
                std::collections::hash_map::Entry::Occupied(entry) => *entry.get(),
                std::collections::hash_map::Entry::Vacant(entry) => {
                    let mut rows = definitions.query(params![pid, key.0, key.1, key.2])?;
                    let first = rows.next()?.map(|row| row.get::<_, i64>(0)).transpose()?;
                    *entry.insert(if rows.next()?.is_none() { first } else { None })
                }
            };
            if let Some(id) = id
                && sites.query_row(params![pid, path, line, key.2], |r| r.get::<_, i64>(0))? == 1
            {
                targets.entry(path).or_default().entry(line).or_default().insert(key.2, id);
            }
        }
        Ok(CallProofs { targets })
    }
}

impl CallProofs {
    pub(crate) fn paths(&self) -> impl Iterator<Item = &str> {
        self.targets.keys().map(String::as_str)
    }

    pub(crate) fn target(&self, path: &str, line: i64, name: &str) -> Option<i64> {
        self.targets.get(path)?.get(&u32::try_from(line).ok()?)?.get(name).copied()
    }
}
