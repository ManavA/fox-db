//! Drops the separate index of a linked worktree whose directory is gone. What people and agents
//! wrote there (board posts, notes, session digests) moves to the repository's main project.

use crate::project::Project;
use crate::{db, outbox, project};
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

fn missing(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_err_and(|e| matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory))
}

/// Whether the worktree at `root` is gone, not moved, locked or on a disk that is not mounted.
fn is_gone(root: &Path, git_dir: &Path) -> bool {
    if !missing(root) || git_dir.join("locked").exists() {
        return false;
    }
    match std::fs::read_to_string(git_dir.join("gitdir")) {
        // `git worktree move` keeps the Git directory and changes where it points.
        Ok(link) => missing(&git_dir.join(link.trim())),
        Err(e) => e.kind() == ErrorKind::NotFound,
    }
}

/// Drop the rows of every deleted linked worktree of `p`'s repository. Returns how many.
pub(crate) fn deleted_worktrees(c: &Connection, p: &Project) -> Result<usize> {
    let Some(common) = project::locate(&p.root).common_dir else { return Ok(0) };
    let Some(identity) = project::directory_identity(&common) else { return Ok(0) };
    let mut q = c.prepare(&format!(
        "SELECT id, root, git_common_dir FROM project WHERE id != ?1 AND ({}) = ?2 AND git_common_dir IS NOT NULL",
        project::REPO_IDENTITY,
    ))?;
    let found: Vec<(i64, PathBuf, PathBuf)> = q
        .query_map(params![p.id, identity], |r| {
            Ok((r.get(0)?, PathBuf::from(r.get::<_, String>(1)?), PathBuf::from(r.get::<_, String>(2)?)))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let gone: Vec<i64> = found
        .into_iter()
        .filter(|(_, root, git_dir)| {
            let moved = git_dir
                .file_name()
                .map(|name| common.join("worktrees").join(name))
                .is_some_and(|present| present != *git_dir && !missing(&present));
            !moved && is_gone(root, git_dir)
        })
        .map(|(id, ..)| id)
        .collect();
    if gone.is_empty() {
        return Ok(0);
    }
    let main: Option<i64> =
        c.query_row(&format!("SELECT id FROM project WHERE ({}) = ?1", project::IDENTITY), [identity], |r| r.get(0)).optional()?;
    let mut dropped = 0;
    for id in gone {
        let Some(_lock) = crate::bg::try_lock_index_run(id) else { continue };
        drop_project(c, id, main.unwrap_or(p.id))?;
        dropped += 1;
    }
    Ok(dropped)
}

/// Move what was written under the project of a linked worktree to the repository's main project.
/// Best effort: a store that is busy or read-only is asked again by the next command.
pub(crate) fn adopt(c: &Connection, loc: &project::Located) {
    let _ = try_adopt(c, loc);
}

fn try_adopt(c: &Connection, loc: &project::Located) -> Result<()> {
    let Some(identity) = loc.common_dir.as_deref().and_then(project::directory_identity) else { return Ok(()) };
    let settings = &crate::config::get().memory.projects;
    let turned_off = |id: i64, name: &str| {
        settings.get(name).is_some_and(|entry| entry.capture == Some(false) || entry.show == Some(false))
            && c.query_row("SELECT 1 FROM meta WHERE k = ?1", [moved_key(id)], |_| Ok(())).is_err()
    };
    // A worktree that was moved is a plain folder until `git worktree repair`.
    let repaired = |root: &Path, known: Option<String>| {
        known.is_some() && project::directory_identity(root) == known && {
            let now = project::locate_checkout(root);
            now.linked_root.is_some() && now.common_dir == loc.common_dir
        }
    };
    let from: Vec<(i64, String)> = c
        .prepare_cached(&format!(
            "SELECT p.id, p.name, EXISTS(SELECT 1 FROM node WHERE project_id = p.id AND {WRITTEN})
             OR EXISTS(SELECT 1 FROM handoff WHERE project_id = p.id)
             OR EXISTS(SELECT 1 FROM meta WHERE k IN ('memory:capture:' || p.id, 'memory:show:' || p.id)),
             p.kind = 'dir', p.root, {}
             FROM project p WHERE ({}) = ?1 OR p.kind = 'dir'",
            project::IDENTITY,
            project::REPO_IDENTITY
        ))?
        .query_map([identity], |r| Ok(((r.get(0)?, r.get(1)?), r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))?
        .collect::<rusqlite::Result<Vec<((i64, String), bool, bool, String, Option<String>)>>>()?
        .into_iter()
        .filter(|((id, name), has, ..)| *has || turned_off(*id, name))
        .filter(|(_, _, plain, root, known)| !plain || repaired(Path::new(root), known.clone()))
        .map(|(project, ..)| project)
        .collect();
    if from.is_empty() || !c.is_autocommit() {
        return Ok(());
    }
    let own;
    let w = if !c.is_readonly("main")? {
        c
    } else if db::can_write() {
        own = db::open_rw_hook()?;
        &own
    } else {
        return Ok(());
    };
    let main = project::ensure(w, &loc.main())?.id;
    let tx = Transaction::new_unchecked(w, TransactionBehavior::Immediate)?;
    for (id, name) in from {
        move_written(&tx, id, main)?;
        // The person's file can name the worktree's project too. That counts once, so that it can
        // be turned on again.
        if turned_off(id, &name)
            && let Some(entry) = settings.get(&name)
        {
            for (setting, value) in [("capture", entry.capture), ("show", entry.show)] {
                if value == Some(false) {
                    tx.execute("INSERT OR REPLACE INTO meta(k, v) VALUES ('memory:' || ?1 || ':' || ?2, 0)", params![setting, main])?;
                }
            }
            tx.execute("INSERT OR REPLACE INTO meta(k, v) VALUES (?1, 1)", [moved_key(id)])?;
        }
        tx.execute("UPDATE claude_import_scope SET project_id = ?2 WHERE project_id = ?1", [id, main])?;
    }
    tx.commit()?;
    Ok(())
}

fn moved_key(id: i64) -> String {
    format!("memory:moved:{id}")
}

const WRITTEN: &str = "kind IN ('memory', 'session')";
const INDEXED: &str = "kind NOT IN ('memory', 'session')";

/// A project that nobody is likely to open again: its folder is gone, or is a temporary one.
pub struct Leftover {
    pub id: i64,
    pub name: String,
    pub root: String,
    pub gone: bool,
    pub files: i64,
    /// Saved notes, session digests and handoffs.
    pub written: i64,
}

fn is_temporary(root: &Path) -> bool {
    const PLACES: &[&str] = &["/tmp", "/var/tmp", "/var/folders", "/private/tmp", "/private/var/tmp", "/private/var/folders"];
    root.starts_with(std::env::temp_dir()) || PLACES.iter().any(|place| root.starts_with(place))
}

/// The leftover projects that still hold an index, or nothing at all.
pub fn leftovers(c: &Connection) -> Result<Vec<Leftover>> {
    let mut q = c.prepare(&format!(
        "SELECT p.id, p.name, p.root, (SELECT COUNT(*) FROM node WHERE project_id = p.id AND kind = 'file'),
           (SELECT COUNT(*) FROM node WHERE project_id = p.id AND {WRITTEN}) + (SELECT COUNT(*) FROM handoff WHERE project_id = p.id),
           EXISTS(SELECT 1 FROM node WHERE project_id = p.id AND {INDEXED}) OR EXISTS(SELECT 1 FROM ts_file WHERE project_id = p.id)
         FROM project p WHERE p.kind != 'global' ORDER BY p.name"
    ))?;
    let found = q.query_map([], |r| {
        let root: String = r.get(2)?;
        let gone = missing(Path::new(&root));
        Ok((Leftover { id: r.get(0)?, name: r.get(1)?, root, gone, files: r.get(3)?, written: r.get(4)? }, r.get::<_, bool>(5)?))
    })?;
    let found = found.collect::<rusqlite::Result<Vec<_>>>()?;
    let left = |(l, indexed): &(Leftover, bool)| (l.gone || is_temporary(Path::new(&l.root))) && (*indexed || l.written == 0);
    Ok(found.into_iter().filter(left).map(|(l, _)| l).collect())
}

/// Delete the index of a leftover project, and its entry when nobody wrote anything there.
/// False when an index run holds it.
pub fn remove_leftover(c: &Connection, id: i64) -> Result<bool> {
    let Some(_lock) = crate::bg::try_lock_index_run(id) else { return Ok(false) };
    let tx = Transaction::new_unchecked(c, TransactionBehavior::Immediate)?;
    let written: bool = tx.query_row(
        &format!(
            "SELECT EXISTS(SELECT 1 FROM node WHERE project_id = ?1 AND {WRITTEN}) OR EXISTS(SELECT 1 FROM handoff WHERE project_id = ?1)
               OR EXISTS(SELECT 1 FROM agent WHERE project_id = ?1) OR EXISTS(SELECT 1 FROM dispatch_access WHERE project_id = ?1)
               OR EXISTS(SELECT 1 FROM meta WHERE k IN ('memory:capture:' || ?1, 'memory:show:' || ?1))
               OR EXISTS(SELECT 1 FROM sync_space WHERE space = ?1)"
        ),
        [id],
        |r| r.get(0),
    )?;
    drop_index_rows(&tx, id)?;
    if written {
        tx.execute("UPDATE project SET indexed_at = NULL, index_ms = NULL, truncated = 0 WHERE id = ?1", [id])?;
    } else {
        tx.execute("DELETE FROM id_range WHERE project_id = ?1", [id])?;
        drop_project_row(&tx, id)?;
    }
    db::bump_project(&tx, id)?;
    tx.commit()?;
    remove_project_files(id);
    Ok(true)
}

/// Give the notes, digests, handoffs and agents of project `id` to `heir`.
fn move_written(tx: &Connection, id: i64, heir: i64) -> Result<()> {
    crate::memory::rekey(tx, id, heir)?;
    for setting in ["capture", "show"] {
        // What was off in one of them stays off.
        tx.execute(
            "INSERT INTO meta(k, v) SELECT 'memory:' || ?1 || ':' || ?3, 0 WHERE EXISTS(SELECT 1 FROM meta WHERE k = 'memory:' || ?1 || ':' || ?2 AND v = 0)
             ON CONFLICT(k) DO UPDATE SET v = 0",
            params![setting, id, heir],
        )?;
        tx.execute("DELETE FROM meta WHERE k = 'memory:' || ?1 || ':' || ?2", params![setting, id])?;
    }
    db::sync_ranges_tx(tx)?;
    // Search reads a project's rows through its id ranges.
    tx.execute(
        &format!("INSERT INTO id_range(project_id, lo, hi) SELECT ?2, id, id FROM node WHERE project_id = ?1 AND {WRITTEN}"),
        [id, heir],
    )?;
    tx.execute(
        "INSERT OR IGNORE INTO meta(k, v) SELECT 'note:' || n.id || ':saved_at', p.root FROM node n JOIN project p ON p.id = n.project_id
         WHERE n.project_id = ?1 AND n.kind = 'memory'",
        [id],
    )?;
    tx.execute(
        "UPDATE node SET meta = json_set(meta, '$.origin', ?2, '$.project', (SELECT name FROM project WHERE id = ?2))
         WHERE kind = 'memory' AND source = 'note' AND json_valid(meta) AND json_extract(meta, '$.origin') = ?1",
        [id, heir],
    )?;
    let kept = tx.execute(&format!("UPDATE node SET project_id = ?2 WHERE project_id = ?1 AND {WRITTEN}"), [id, heir])?;
    for table in ["handoff", "agent", "dispatch_access"] {
        tx.execute(&format!("UPDATE {table} SET project_id = ?2 WHERE project_id = ?1"), [id, heir])?;
    }
    crate::memsync::move_project(tx, id, heir)?;
    db::bump_project(tx, id)?;
    db::bump_project(tx, heir)?;
    if kept > 0
        && let Some((backend, ..)) = outbox::state(tx, heir)
    {
        outbox::request_fill(tx, heir, &backend)?;
    }
    Ok(())
}

fn drop_project(c: &Connection, id: i64, heir: i64) -> Result<()> {
    let tx = Transaction::new_unchecked(c, TransactionBehavior::Immediate)?;
    drop_project_rows(&tx, id, heir)?;
    tx.commit()?;
    remove_project_files(id);
    Ok(())
}

pub(crate) fn drop_project_rows(tx: &Connection, id: i64, heir: i64) -> Result<()> {
    move_written(tx, id, heir)?;
    drop_index_rows(tx, id)?;
    // The heir's rows lie in ranges that now hold nothing else.
    tx.execute("UPDATE id_range SET project_id = ?2 WHERE project_id = ?1", [id, heir])?;
    drop_project_row(tx, id)
}

/// Delete what an index run can make again. Notes, digests and handoffs stay.
fn drop_index_rows(tx: &Connection, id: i64) -> Result<()> {
    let nodes = &format!("SELECT id FROM node WHERE project_id = ?1 AND {INDEXED}");
    for sql in [
        format!("DELETE FROM edge WHERE src IN ({nodes})"),
        format!("DELETE FROM edge WHERE dst IN ({nodes})"),
        format!("DELETE FROM anchor WHERE node_id IN ({nodes})"),
        "DELETE FROM swift_file WHERE unit IN (SELECT id FROM swift_unit WHERE project_id = ?1)".into(),
        "DELETE FROM swift_unit WHERE project_id = ?1".into(),
    ] {
        tx.execute(&sql, [id])?;
    }
    for table in db::FTS_TABLES {
        tx.execute(&format!("DELETE FROM {table} WHERE rowid IN ({nodes})"), [id])?;
    }
    let paths: Vec<String> =
        tx.prepare("SELECT path FROM ts_file WHERE project_id = ?1")?.query_map([id], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
    for path in &paths {
        tx.prepare_cached("DELETE FROM fts_word WHERE rowid = ?1")?.execute([crate::tsindex::word_rowid(id, path)])?;
    }
    tx.execute(&format!("DELETE FROM node WHERE project_id = ?1 AND {INDEXED}"), [id])?;
    for table in ["ts_ref", "ts_file", "ingest_state"] {
        tx.execute(&format!("DELETE FROM {table} WHERE project_id = ?1"), [id])?;
    }
    outbox::disable(tx, id)
}

fn drop_project_row(tx: &Connection, id: i64) -> Result<()> {
    tx.execute("DELETE FROM read_cursor WHERE project_id = ?1", [id])?;
    // The generation stays: a later project can get this id, and a warm cache keys on both.
    tx.execute("DELETE FROM meta WHERE (k GLOB '*:' || ?1 OR k GLOB 'toodeep:' || ?1 || ':*') AND k != 'gen:' || ?1", [id])?;
    tx.execute("INSERT INTO meta(k, v) VALUES ('project_high_water', ?1) ON CONFLICT(k) DO UPDATE SET v = MAX(v, excluded.v)", [id])?;
    tx.execute("UPDATE claude_import_scope SET project_id = NULL WHERE project_id = ?1", [id])?;
    tx.execute("DELETE FROM meta WHERE k GLOB 'note:*:saved_at' AND v = (SELECT root FROM project WHERE id = ?1)", [id])?;
    tx.execute("DELETE FROM project WHERE id = ?1", [id])?;
    Ok(())
}

pub(crate) fn remove_project_files(id: i64) {
    for file in [
        db::home().join("check-head").join(format!("{id}.db")),
        db::home().join("check-head").join(format!("{id}-base.db")),
        db::home().join("test-runs").join(format!("{id}.json")),
        db::home().join("vectors").join(format!("p{id}.fv")),
        db::home().join("vectors").join(format!("p{id}.stamp")),
        crate::walkcache::record_path(id),
        crate::handles::record_path(id),
        crate::tree::path(id),
        crate::fresh::settled_path(id),
        crate::bg::lock_path(id),
    ] {
        let _ = std::fs::remove_file(file);
    }
}
