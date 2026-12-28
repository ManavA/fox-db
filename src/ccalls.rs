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

pub(crate) fn has_files(db: &Connection, pid: i64) -> rusqlite::Result<bool> {
    db.prepare_cached("SELECT 1 FROM ts_file WHERE project_id = ?1 AND lang IN ('c', 'cpp') LIMIT 1")?.exists([pid])
}

/// The largest `compile_commands.json` read. A bigger one, or one that is not a regular file
/// (a committed link to `/dev/zero` or a FIFO), gives no proofs.
const MAX_DATABASE: u64 = 64 << 20;

/// The project's `compile_commands.json`. It may be a link (CMake users link the one in their
/// build directory), so it is followed, but only to a regular file, opened without blocking and
/// read up to [`MAX_DATABASE`].
fn compile_database(root: &Path) -> io::Result<Option<Vec<u8>>> {
    use std::io::Read;
    let mut open = std::fs::OpenOptions::new();
    open.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut open, libc::O_NONBLOCK);
    let file = match open.open(root.join("compile_commands.json")) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("compile_commands.json is not a regular file"));
    }
    let mut bytes = Vec::new();
    file.take(MAX_DATABASE + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_DATABASE {
        return Err(io::Error::other("compile_commands.json is too large"));
    }
    Ok(Some(bytes))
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

/// The proofs one pass may use and the files they were read from. Gathering replays clang, so it
/// happens before the write transaction; [`Evidence::store`] then checks it against the store.
pub(crate) struct Evidence {
    /// None when `compile_commands.json` could not be read.
    fingerprint: Option<String>,
    /// Content hash by path.
    files: HashMap<String, String>,
    proofs: Proofs,
}

/// The stored C and C++ files, with their content hashes.
pub(crate) fn stored_files(db: &Connection, pid: i64) -> rusqlite::Result<HashMap<String, String>> {
    let mut q = db.prepare_cached("SELECT path, hash FROM ts_file WHERE project_id = ?1 AND lang IN ('c', 'cpp')")?;
    q.query_map([pid], |r| Ok((r.get(0)?, r.get(1)?)))?.collect()
}

pub(crate) struct CallProofs {
    targets: HashMap<String, SiteTargets>,
}

impl Evidence {
    pub(crate) fn unavailable() -> Self {
        Self { fingerprint: None, files: HashMap::new(), proofs: Proofs::new() }
    }

    pub(crate) fn gather(root: &Path, files: HashMap<String, String>) -> Self {
        let Ok(database) = compile_database(root) else {
            return Self::unavailable();
        };
        let fingerprint = Some(compile_fingerprint(database.as_deref()));
        let proofs = match database {
            Some(database) => {
                let unchanged = || {
                    files
                        .iter()
                        .all(|(path, expected)| std::fs::read(root.join(path)).is_ok_and(|src| tsindex::content_hash(&src) == *expected))
                };
                if !unchanged() {
                    return Self::unavailable();
                }
                let proofs = clang::proofs(root, &database, files.keys().map(String::as_str)).unwrap_or_default();
                if !proofs.is_empty() && !unchanged() {
                    return Self::unavailable();
                }
                proofs
            }
            None => {
                let sources: Vec<_> = files.iter().map(|(path, hash)| (path.clone(), hash.clone())).collect();
                fallback::proofs(root, &sources)
            }
        };
        Self { fingerprint, files, proofs }
    }

    /// Gather proofs over the project's stored C and C++ files.
    pub(crate) fn stored(db: &Connection, pid: i64) -> anyhow::Result<Self> {
        let root: String = db.query_row("SELECT root FROM project WHERE id = ?1", [pid], |r| r.get(0))?;
        let files = stored_files(db, pid)?;
        if files.is_empty() {
            return Ok(Self::unavailable());
        }
        let mut inventory = db.prepare_cached(
            "SELECT f.path, COALESCE(f.size, 0) FROM node f WHERE f.project_id = ?1 AND f.kind = 'file' AND f.tier >= 2
             AND NOT EXISTS (SELECT 1 FROM ts_file t WHERE t.project_id = f.project_id AND t.path = f.path)",
        )?;
        let mut missing = inventory.query([pid])?;
        while let Some(row) = missing.next()? {
            let path: String = row.get(0)?;
            if applies(&path) && tsindex::is_indexable(&path, row.get::<_, i64>(1)? as u64) {
                return Ok(Self::unavailable());
            }
        }
        Ok(Self::gather(Path::new(&root), files))
    }

    pub(crate) fn store(&self, db: &Connection, pid: i64) -> anyhow::Result<CallProofs> {
        let mut targets = HashMap::<String, SiteTargets>::new();
        if let Some(fingerprint) = &self.fingerprint {
            db.execute("INSERT OR REPLACE INTO meta(k, v) VALUES ('ccompile:' || ?1, ?2)", params![pid, fingerprint])?;
        } else {
            db.execute("DELETE FROM meta WHERE k = 'ccompile:' || ?1", [pid])?;
        }
        if self.proofs.is_empty() || stored_files(db, pid)? != self.files {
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
        for ((path, line, name), (def_path, def_line)) in &self.proofs {
            let key = (def_path.clone(), *def_line, name.clone());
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
                targets.entry(path.clone()).or_default().entry(*line).or_default().insert(key.2, id);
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
