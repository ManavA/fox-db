//! An in-memory index of one side of a comparison. It starts from the store's rows for the
//! project, so only files that differ from the last index run are parsed.

use crate::checkouts::{self, Checkout, git, output};
use crate::project::{self, Project};
use crate::tiers::Tier;
use crate::tscode::{CallProofFreshness, by_id};
use anyhow::{Result, bail};
use rusqlite::{Connection, params, params_from_iter, types::Value};
use std::cell::OnceCell;
use std::path::Path;
use std::sync::Arc;

/// Larger projects are not indexed for a comparison.
const MAX_FILES: usize = 20_000;

pub(super) struct Index {
    c: Connection,
    p: Project,
    python: OnceCell<bool>,
    /// The files of a revision that is not checked out.
    _tree: Option<tempfile::TempDir>,
}

/// One call to look up, and the definition it may reach.
pub(super) struct Ask<'a> {
    pub path: &'a str,
    pub line: i64,
    /// The callee as the index spells it at that line.
    pub name: &'a str,
    /// Hash of the source the line number comes from; None when the index read a private copy.
    pub hash: Option<&'a str>,
    pub def_path: &'a str,
    pub def_name: &'a str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Answer {
    /// Resolved to that definition with no guess and nothing stale.
    Certain,
    /// Resolved to it as one of several candidates.
    Guess,
    /// Proven to be another definition.
    Other,
    /// Resolved to another definition by a guess.
    Elsewhere,
    /// Not resolved, or not current.
    Unknown,
}

impl Index {
    /// Index `side`. `name` is the project's name, for its skip rules; `store` gives the rows to
    /// start from.
    pub(super) fn build(repo: &Path, side: &Checkout, name: &str, store: Option<&Connection>) -> Result<Index> {
        let (root, tree) = match &side.root {
            Some(root) => (root.clone(), None),
            None => {
                let mut names = git(repo);
                let names = output(names.args(["ls-tree", "-r", "-z", "--name-only", &side.head]))?;
                too_many(checkouts::fields(&names).filter(|path| crate::lang::for_path(path).is_some()).count())?;
                let dir = tempfile::tempdir()?;
                (crate::check::checkout_tree(repo, &side.head, dir.path())?, Some(dir))
            }
        };
        let overrides = Arc::new(crate::inventory::overrides_for(name));
        let now = crate::db::now();
        let mut files = crate::inventory::walk(&root, &overrides, None).entries;
        files.retain(|e| crate::lang::for_path(&e.rel).is_some() && crate::tiers::classify_file(&e.rel, e.size, &overrides) >= Tier::Text);
        too_many(files.len())?;
        files.sort_unstable_by(|a, b| a.rel.cmp(&b.rel));

        let seed = store.and_then(|store| {
            let p = project::find(store, &project::locate(side.root.as_deref().unwrap_or(repo))).ok()??;
            (p.kind != "huge").then_some((store, p.id))
        });
        let mut c = Connection::open_in_memory()?;
        crate::db::migrate(&c)?;
        let p = Project { id: seed.map_or(1, |s| s.1), name: name.to_string(), root, kind: "repo".into(), indexed_at: None };
        c.execute(
            "INSERT INTO project(id, name, root, git_common_dir, kind, created_at) VALUES (?1, ?2, ?3, ?3, ?4, 0)",
            params![p.id, p.name, p.root.to_string_lossy(), p.kind],
        )?;
        {
            let tx = c.transaction()?;
            {
                let mut add = tx.prepare(
                    "INSERT INTO node(project_id,kind,key,name,path,size,mtime,tier,source,updated_at)
                     VALUES (?1,'file',?2,?3,?3,?4,?5,3,'filesystem',?6)",
                )?;
                for e in &files {
                    add.execute(params![p.id, format!("f:{}:{}", p.id, e.rel), e.rel, e.size as i64, e.mtime, now])?;
                }
            }
            if let Some((store, pid)) = seed {
                copy_rows(store, &tx, pid)?;
            }
            tx.commit()?;
        }
        let pool = rayon::ThreadPoolBuilder::new().num_threads(4).build()?;
        pool.install(|| crate::tsindex::index_project(&mut c, &p))?;
        Ok(Index { c, p, python: OnceCell::new(), _tree: tree })
    }

    pub(super) fn answer(&self, asks: &[Ask]) -> Result<Vec<Answer>> {
        let mut proofs = CallProofFreshness::new(&self.c, &self.p.root);
        let mut q = self.c.prepare(
            "SELECT r.dst, r.amb, r.via, r.rtype, f.hash FROM ts_ref r JOIN ts_file f ON f.project_id = r.project_id AND f.path = r.path
             WHERE r.project_id = ?1 AND r.path = ?2 AND r.line = ?3 AND r.name = ?4 AND r.kind = 'call' ORDER BY r.rowid",
        )?;
        asks.iter()
            .map(|ask| {
                let rows = q
                    .query_map(params![self.p.id, ask.path, ask.line, ask.name], |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            r.get::<_, i64>(1)?,
                            r.get::<_, Option<String>>(2)?,
                            r.get::<_, Option<String>>(3)?,
                            r.get::<_, String>(4)?,
                        ))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                let mut merged = None;
                for (dst, amb, via, rtype, hash) in rows {
                    let answer = if ask.hash.is_some_and(|read| read != hash) {
                        Answer::Unknown
                    } else {
                        self.one(ask, dst, proofs.ambiguity(ask.path, self.p.id, dst, via.as_deref(), rtype.as_deref(), amb))
                    };
                    merged = Some(match merged {
                        None => answer,
                        Some(before) if before == answer => answer,
                        // Two calls of the name on one line that disagree: neither is proven.
                        Some(before) if [before, answer].iter().any(|a| matches!(a, Answer::Certain | Answer::Guess)) => Answer::Guess,
                        Some(_) => Answer::Unknown,
                    });
                }
                Ok(merged.unwrap_or(Answer::Unknown))
            })
            .collect()
    }

    fn one(&self, ask: &Ask, dst: i64, amb: i64) -> Answer {
        let Some(target) = by_id(&self.c, dst) else { return Answer::Unknown };
        let python = ask.path.ends_with(".py") || ask.path.ends_with(".pyi");
        let proven = amb <= 0 && (!python || *self.python.get_or_init(|| crate::account::python_proof_current(&self.c, &self.p)));
        match (target.path == ask.def_path && target.qname() == ask.def_name, proven) {
            (true, true) => Answer::Certain,
            (true, false) => Answer::Guess,
            (false, true) => Answer::Other,
            (false, false) => Answer::Elsewhere,
        }
    }

    /// Does this side define `name` anywhere but at `path` as `qname`? Then the call may reach
    /// that one once the definition is gone.
    pub(super) fn defined_elsewhere(&self, name: &str, path: &str, qname: &str) -> Result<bool> {
        let mut q = self.c.prepare_cached(
            "SELECT id, json_extract(meta,'$.k') FROM node
             WHERE project_id = ?1 AND kind = 'symbol' AND source = 'treesitter' AND name = ?2 COLLATE NOCASE",
        )?;
        let ids = q.query_map(params![self.p.id, name], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
        for row in ids {
            let (id, kind) = row?;
            if kind != crate::tsindex::FIELD && by_id(&self.c, id).is_some_and(|s| s.name == name && (s.path != path || s.qname() != qname))
            {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

fn too_many(files: usize) -> Result<()> {
    if files > MAX_FILES {
        bail!("more than {MAX_FILES} code files");
    }
    Ok(())
}

/// Copy the project's symbols, references and file hashes. Sizes and times are blanked, so every
/// file is read again and only its hash decides whether it is parsed.
fn copy_rows(store: &Connection, to: &Connection, pid: i64) -> Result<()> {
    let version: i64 = store.pragma_query_value(None, "user_version", |r| r.get(0))?;
    if version != crate::db::LATEST {
        return Ok(());
    }
    let snapshot = store.unchecked_transaction()?;
    for (table, filter) in [
        ("node", "project_id = ?1 AND kind = 'symbol' AND source = 'treesitter'"),
        ("ts_ref", "project_id = ?1"),
        ("ts_file", "project_id = ?1"),
    ] {
        let columns = to
            .prepare(&format!("SELECT name FROM pragma_table_info('{table}')"))?
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let list = columns.join(", ");
        let marks = vec!["?"; columns.len()].join(", ");
        let mut read = snapshot.prepare(&format!("SELECT {list} FROM {table} WHERE {filter}"))?;
        let mut write = to.prepare(&format!("INSERT INTO {table}({list}) VALUES ({marks})"))?;
        let mut rows = read.query([pid])?;
        while let Some(row) = rows.next()? {
            let values = (0..columns.len()).map(|i| row.get::<_, Value>(i)).collect::<rusqlite::Result<Vec<_>>>()?;
            write.execute(params_from_iter(values))?;
        }
    }
    to.execute("UPDATE ts_file SET size = -1, mtime = -1 WHERE project_id = ?1", [pid])?;
    // An imported SCIP tier describes the store's files, not this side's: resolve again without it.
    if crate::scip::active(&snapshot, pid) || crate::db::rescore_pending(&snapshot, pid) {
        to.execute("INSERT OR REPLACE INTO meta(k, v) VALUES ('rescore:' || ?1, 1)", [pid])?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    /// Every reference with its target by place, ids left out.
    fn dump(c: &Connection, pid: i64) -> Vec<String> {
        let mut q = c
            .prepare(
                "SELECT r.path || ':' || r.line || ' ' || r.kind || ' ' || r.name || ' -> ' || COALESCE(d.path || ':' || d.line, '-') || ' ' || r.amb
                 FROM ts_ref r LEFT JOIN node d ON d.id = r.dst WHERE r.project_id = ?1 ORDER BY 1",
            )
            .unwrap();
        q.query_map([pid], |r| r.get(0)).unwrap().collect::<rusqlite::Result<Vec<String>>>().unwrap()
    }

    #[test]
    fn a_copied_index_equals_a_fresh_one() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap().join("shop");
        let write = |rel: &str, text: &str| {
            let path = root.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        write("src/lib.rs", "pub mod a;\npub mod b;\n");
        write("src/a.rs", "pub fn parse(x: u8) -> u8 {\n    x\n}\npub fn gone() {}\n");
        write("src/b.rs", "use crate::a::{gone, parse};\npub fn run() {\n    parse(1);\n    gone();\n}\n");
        write("shop/__init__.py", "");
        write("shop/tax.py", "def rate(c):\n    return 1\n");
        write("shop/cart.py", "from shop.tax import rate\n\ndef total(c):\n    return rate(c)\n");
        write("web/text.ts", "export function trim(s: string) { return s; }\n");
        write("web/use.ts", "import { trim } from \"./text\";\nexport const t = () => trim(\"x\");\n");
        assert!(Command::new("git").arg("init").arg("-q").arg(&root).status().unwrap().success());

        let mut store = Connection::open_in_memory().unwrap();
        crate::db::migrate(&store).unwrap();
        // Another project first, so the copied rows keep ids that are not the first ones.
        store.execute("INSERT INTO project(name, root, git_common_dir, kind, created_at) VALUES ('x', '/x', '/x', 'dir', 0)", []).unwrap();
        let p = project::ensure(&store, &project::locate(&root)).unwrap();
        crate::inventory::index_project(&mut store, &p).unwrap();
        crate::tsindex::index_project(&mut store, &p).unwrap();

        // Same length as before, so only the content tells the files apart.
        write("src/a.rs", "pub fn purse(x: u8) -> u8 {\n    x\n}\npub fn gone() {}\n");
        write("src/c.rs", "use crate::a::purse;\npub fn late() {\n    purse(2);\n}\n");
        write("web/text.ts", "export function trim(s: string, n: number) { return s; }\n");
        std::fs::remove_file(root.join("shop/tax.py")).unwrap();
        write("shop/rates.py", "def rate(c):\n    return 2\n");

        let side = Checkout::at(&root);
        let copied = Index::build(&root, &side, "shop", Some(&store)).unwrap();
        let fresh = Index::build(&root, &side, "shop", None).unwrap();
        assert_ne!(copied.p.id, fresh.p.id, "the copy starts from the store's rows");
        let rows = dump(&copied.c, copied.p.id);
        assert_eq!(rows, dump(&fresh.c, fresh.p.id));
        assert!(rows.iter().any(|r| r.starts_with("src/c.rs:3 call purse -> src/a.rs:1 0")), "{rows:#?}");
        assert!(rows.iter().any(|r| r.starts_with("web/use.ts:2 call trim -> web/text.ts:1 0")), "{rows:#?}");
    }
}
