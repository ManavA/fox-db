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

fn drop_project(c: &Connection, id: i64, heir: i64) -> Result<()> {
    let tx = Transaction::new_unchecked(c, TransactionBehavior::Immediate)?;
    drop_project_rows(&tx, id, heir)?;
    tx.commit()?;
    remove_project_files(id);
    Ok(())
}

pub(crate) fn drop_project_rows(tx: &Connection, id: i64, heir: i64) -> Result<()> {
    const WRITTEN: &str = "kind IN ('memory', 'session')";
    let kept = tx.execute(&format!("UPDATE node SET project_id = ?2 WHERE project_id = ?1 AND {WRITTEN}"), [id, heir])?;
    let nodes = "SELECT id FROM node WHERE project_id = ?1";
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
    for table in ["node", "ts_ref", "ts_file", "ingest_state", "read_cursor"] {
        tx.execute(&format!("DELETE FROM {table} WHERE project_id = ?1"), [id])?;
    }
    outbox::disable(tx, id)?;
    // The ids of the rows that moved lie in ranges that now hold nothing else.
    for table in ["id_range", "handoff", "agent", "dispatch_access"] {
        tx.execute(&format!("UPDATE {table} SET project_id = ?2 WHERE project_id = ?1"), [id, heir])?;
    }
    crate::memsync::move_project(tx, id, heir)?;
    // The generation stays: a later project can get this id, and a warm cache keys on both.
    tx.execute("DELETE FROM meta WHERE (k GLOB '*:' || ?1 OR k GLOB 'toodeep:' || ?1 || ':*') AND k != 'gen:' || ?1", [id])?;
    db::bump_project(tx, id)?;
    db::bump_project(tx, heir)?;
    if kept > 0
        && let Some((backend, ..)) = outbox::state(tx, heir)
    {
        outbox::request_fill(tx, heir, &backend)?;
    }
    tx.execute("UPDATE claude_import_scope SET project_id = NULL WHERE project_id = ?1", [id])?;
    tx.execute("INSERT INTO meta(k, v) VALUES ('project_high_water', ?1) ON CONFLICT(k) DO UPDATE SET v = MAX(v, excluded.v)", [id])?;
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
        crate::fresh::settled_path(id),
        crate::bg::lock_path(id),
    ] {
        let _ = std::fs::remove_file(file);
    }
}
