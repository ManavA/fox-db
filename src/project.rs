//! Project identity from a cwd: keyed by git common dir, by the worktree git dir
//! for separate indexes, or by a non-git directory.

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct Located {
    /// Directory that gets indexed.
    pub root: PathBuf,
    /// Canonical git common dir, if any.
    pub common_dir: Option<PathBuf>,
    /// The worktree's own git dir (for HEAD/branch).
    pub git_dir: Option<PathBuf>,
    /// "repo" | "dir" | "huge" (home or filesystem root: name-only, never parsed).
    pub kind: &'static str,
    key_by_checkout: bool,
    linked_root: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct Project {
    pub id: i64,
    pub name: String,
    pub root: PathBuf,
    pub kind: String,
    pub indexed_at: Option<i64>,
}

impl Located {
    pub fn repo_root(&self) -> &Path {
        self.common_dir.as_deref().filter(|p| p.file_name().is_some_and(|name| name == ".git")).and_then(Path::parent).unwrap_or(&self.root)
    }

    fn key(&self) -> &Path {
        self.git_dir.as_deref().filter(|_| self.key_by_checkout).or(self.common_dir.as_deref()).unwrap_or(&self.root)
    }
}

pub(crate) const SEPARATE_INDEX: &str = "foxdb-separate-index";

fn separate_index(git_dir: &Path, common_dir: Option<&Path>) -> bool {
    Some(git_dir) != common_dir && git_dir.join(SEPARATE_INDEX).is_file()
}

fn canon(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

pub(crate) fn unsafe_auto_root(root: &Path) -> bool {
    let root = canon(root);
    root.parent().is_none() || std::env::var_os("HOME").is_some_and(|h| canon(Path::new(&h)) == root)
}

pub fn locate(cwd: &Path) -> Located {
    locate_with(cwd, false)
}

/// MCP answers queries about the checked-out files, including in linked worktrees.
pub(crate) fn locate_checkout(cwd: &Path) -> Located {
    locate_with(cwd, true)
}

fn locate_with(cwd: &Path, checkout: bool) -> Located {
    let cwd = canon(cwd);
    let home = std::env::var_os("HOME").map(|h| canon(Path::new(&h)));
    let mut dir: Option<&Path> = Some(&cwd);
    while let Some(d) = dir {
        if home.as_deref() == Some(d) || d.parent().is_none() {
            break; // never treat ~ or / as a repo root, even if ~ is a git repo
        }
        let dotgit = d.join(".git");
        if let Ok(md) = std::fs::symlink_metadata(&dotgit) {
            let git_dir = if md.is_dir() {
                Some(dotgit.clone())
            } else {
                std::fs::read_to_string(&dotgit).ok().and_then(|s| {
                    s.lines().find_map(|l| l.strip_prefix("gitdir:")).map(|g| {
                        let g = Path::new(g.trim());
                        canon(&if g.is_absolute() { g.to_path_buf() } else { d.join(g) })
                    })
                })
            };
            // Like git itself, only accept a git dir that has a HEAD: a stray empty `.git`
            // (e.g. `/tmp/.git` left by some tool) must not swallow every directory below it.
            if let Some(gd) = git_dir.filter(|g| g.join("HEAD").exists()) {
                let common =
                    std::fs::read_to_string(gd.join("commondir")).ok().map(|c| canon(&gd.join(c.trim()))).unwrap_or_else(|| canon(&gd));
                let key_by_checkout = gd != common && (checkout || separate_index(&gd, Some(&common)));
                let root = if key_by_checkout {
                    d.to_path_buf()
                } else if common.file_name().is_some_and(|n| n == ".git") {
                    common.parent().map(Path::to_path_buf).unwrap_or_else(|| d.to_path_buf())
                } else {
                    d.to_path_buf()
                };
                let linked_root = (gd != common).then(|| d.to_path_buf());
                return Located { root, common_dir: Some(common), git_dir: Some(gd), kind: "repo", key_by_checkout, linked_root };
            }
        }
        dir = d.parent();
    }
    let huge = home.as_deref() == Some(cwd.as_path()) || cwd.parent().is_none();
    Located {
        root: cwd,
        common_dir: None,
        git_dir: None,
        kind: if huge { "huge" } else { "dir" },
        key_by_checkout: false,
        linked_root: None,
    }
}

pub fn branch(git_dir: &Path) -> Option<String> {
    let head = std::fs::read_to_string(git_dir.join("HEAD")).ok()?;
    let head = head.trim();
    Some(match head.strip_prefix("ref: refs/heads/") {
        Some(b) => b.to_string(),
        None => format!("detached {}", &head[..head.len().min(10)]),
    })
}

fn row(r: &rusqlite::Row) -> rusqlite::Result<Project> {
    Ok(Project { id: r.get(0)?, name: r.get(1)?, root: PathBuf::from(r.get::<_, String>(2)?), kind: r.get(3)?, indexed_at: r.get(4)? })
}
const COLS: &str = "id, name, root, kind, indexed_at";

pub fn find(c: &Connection, loc: &Located) -> Result<Option<Project>> {
    let by_key = |key: &Path| -> Result<Option<Project>> {
        let p = c
            .query_row(&format!("SELECT {COLS} FROM project WHERE git_common_dir = ?1"), [key.to_string_lossy().as_ref()], row)
            .optional()?;
        if loc.git_dir.as_deref() == Some(key)
            && let (Some(root), Some(p)) = (&loc.linked_root, &p)
            && p.root != *root
        {
            anyhow::bail!("this checkout moved since it was indexed; use Grep and Read in the current checkout");
        }
        Ok(p)
    };
    let key = loc.key();
    // CLI queries and explicit refreshes use a checkout's own index once it has one.
    if let Some(git_dir) = loc.git_dir.as_deref().filter(|git_dir| *git_dir != key)
        && let Some(p) = by_key(git_dir)?
    {
        return Ok(Some(p));
    }
    by_key(key)
}

pub fn by_name(c: &Connection, name: &str) -> Result<Option<Project>> {
    Ok(c.query_row(&format!("SELECT {COLS} FROM project WHERE name = ?1"), [name], row).optional()?)
}

pub(crate) fn indexed_ancestor(c: &Connection, workspace: &Path) -> Result<Option<Project>> {
    let mut query = c.prepare(&format!(
        "SELECT {COLS} FROM project WHERE root = ?1 AND kind != 'global' AND indexed_at IS NOT NULL ORDER BY indexed_at DESC, id LIMIT 1"
    ))?;
    for ancestor in workspace.ancestors() {
        if ancestor.join(".git").is_file() {
            let checkout = locate_checkout(ancestor);
            if checkout.linked_root.as_deref() == Some(ancestor) {
                return Ok(c
                    .query_row(
                        &format!("SELECT {COLS} FROM project WHERE root = ?1 AND git_common_dir = ?2 AND indexed_at IS NOT NULL"),
                        params![ancestor.to_string_lossy(), checkout.key().to_string_lossy()],
                        row,
                    )
                    .optional()?);
            }
        }
        if let Some(project) = query.query_row([ancestor.to_string_lossy().as_ref()], row).optional()? {
            return Ok(Some(project));
        }
    }
    Ok(None)
}

/// Find or register the project for `loc`.
pub fn ensure(c: &Connection, loc: &Located) -> Result<Project> {
    if let Some(p) = find(c, loc)? {
        return Ok(p);
    }
    let key = loc.key().to_string_lossy().into_owned();
    let base = loc.root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "root".into());
    let mut name = base.clone();
    let mut i = 2;
    loop {
        c.execute(
            "INSERT INTO project(name, root, git_common_dir, kind, created_at) VALUES (?1, ?2, ?3, ?4, ?5) ON CONFLICT DO NOTHING",
            params![name, loc.root.to_string_lossy(), key, loc.kind, crate::db::now()],
        )?;
        if let Some(p) = find(c, loc)? {
            return Ok(p);
        }
        name = format!("{base}-{i}");
        i += 1;
    }
}

/// The global project (cross-project memory: ~/.claude/projects/*/memory).
pub fn global(c: &Connection) -> Result<Project> {
    if let Some(p) = by_name(c, "~global")? {
        return Ok(p);
    }
    c.execute(
        "INSERT INTO project(name, root, git_common_dir, kind, created_at) VALUES ('~global', ?1, '~global', 'global', ?2)",
        params![crate::db::home().to_string_lossy(), crate::db::now()],
    )?;
    Ok(by_name(c, "~global")?.expect("just inserted"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_dot_git_is_not_a_repo() {
        let t = tempfile::tempdir().unwrap();
        std::fs::create_dir(t.path().join(".git")).unwrap();
        let sub = t.path().join("proj");
        std::fs::create_dir(&sub).unwrap();
        let l = locate(&sub);
        assert_eq!(l.kind, "dir");
        assert_eq!(l.root, canon(&sub));
        std::fs::write(t.path().join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        let l = locate(&sub);
        assert_eq!(l.kind, "repo");
        assert_eq!(l.root, canon(t.path()));
    }
}
