//! `fox map`: a ranked map of a repository from its index: modules, the calls between them and
//! the most central symbols. It reads the store and the files' hashes, and writes nothing.
//!
//! Nodes are numbered by path and position, never by database id, so the same code gives the same
//! ranks however the index reached it.

use crate::code_json::Coverage;
use crate::graph::Graph;
use crate::project::Project;
use crate::tsindex::python_calls;
use anyhow::{Result, bail};
use rusqlite::Connection;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

const MODULES_MAX: usize = 60;
const EDGES_MAX: usize = 400;
const SYMBOLS_MAX: usize = 120;
const DEFAULT_BUDGET: usize = 1000;
/// What a test, generated or vendored definition keeps of its rank.
const LOW_CODE: f64 = 0.1;
/// The part of a rank that flows on. Lower under a focus, so the focus itself stays on top.
const DAMPING: f64 = 0.85;
const FOCUS_DAMPING: f64 = 0.5;
/// The weight of a call that is only guessed, shared by its candidates; a certain one weighs 1.
const GUESS: f64 = 0.03;
/// Under a focus, the weight of the way back from a definition to its callers.
const BACK: f64 = 0.5;
/// A flat directory splits into its files only when it holds at least this many.
const FLAT_MIN: usize = 4;
/// Files are compared with the index by content up to this many bytes in all, else by size and time.
const HASH_MAX: i64 = 64 << 20;

#[derive(Debug, Serialize)]
pub struct Module {
    pub id: String,
    pub files: usize,
    pub symbols: usize,
    pub rank: f64,
}

#[derive(Debug, Serialize)]
pub struct Edge {
    pub from: String,
    pub to: String,
    pub calls: i64,
    pub certain: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct Symbol {
    pub handle: String,
    pub name: String,
    pub kind: String,
    pub path: String,
    pub line: i64,
    pub rank: f64,
    pub module: String,
}

/// How many changed files of a checkout lie in one module.
#[derive(Debug, Serialize)]
pub struct Touched {
    pub id: String,
    pub files: usize,
}

/// A checkout of the repository and the modules its work changes, most files first.
#[derive(Debug, Serialize)]
pub struct Checkout {
    pub name: String,
    pub branch: Option<String>,
    pub worktree: Option<String>,
    pub current: bool,
    pub dirty: bool,
    pub changed_files: usize,
    pub modules: Vec<Touched>,
    pub agents: Vec<crate::checkouts::AgentRow>,
}

#[derive(Serialize)]
pub struct Map {
    pub version: u8,
    pub project: String,
    pub focus: Option<String>,
    pub modules_total: usize,
    /// How many of them `modules` leaves out.
    pub modules_hidden: usize,
    pub modules: Vec<Module>,
    pub edges: Vec<Edge>,
    pub symbols: Vec<Symbol>,
    pub checkouts: Vec<Checkout>,
    pub(crate) coverage: Coverage,
    pub stale: bool,
    #[serde(skip)]
    split: Split,
    /// Each listed module's own main symbols, for the text form.
    #[serde(skip)]
    main: HashMap<String, Vec<Symbol>>,
    #[serde(skip)]
    totals: (usize, usize, usize),
}

impl Map {
    /// The module that holds `path`, listed or not; also for a file the index does not know.
    pub fn module_of(&self, path: &str) -> String {
        self.split.module(path)
    }
}

/// Which directories are split into their subdirectories, and which into their files.
#[derive(Debug, Default)]
struct Split {
    open: HashSet<String>,
    flat: HashSet<String>,
}

fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() { name.to_string() } else { format!("{dir}/{name}") }
}

impl Split {
    fn module(&self, path: &str) -> String {
        let mut dir = String::new();
        let mut rest = path;
        while self.open.contains(&dir) {
            let Some((head, tail)) = rest.split_once('/') else {
                if self.flat.contains(&dir) {
                    let stem = rest.split('.').next().filter(|s| !s.is_empty()).unwrap_or(rest);
                    return join(&dir, stem);
                }
                break;
            };
            dir = join(&dir, head);
            rest = tail;
        }
        if dir.is_empty() { ".".into() } else { dir }
    }

    /// Start with the top directories. While one module holds more than a quarter of the
    /// project's own symbols, split it: into its subdirectories (its direct files stay together),
    /// and then those direct files into one module per file stem. `src/db.rs` and `src/db/` meet
    /// in `src/db`.
    fn of(files: &BTreeMap<String, usize>) -> Split {
        let mut split = Split::default();
        split.open.insert(String::new());
        let own: Vec<(&str, usize)> = files.iter().filter(|(p, _)| !is_low(p)).map(|(p, n)| (p.as_str(), *n)).collect();
        let total: usize = own.iter().map(|f| f.1).sum();
        loop {
            let mut held: BTreeMap<String, (usize, Vec<&str>)> = BTreeMap::new();
            for &(path, n) in &own {
                let m = held.entry(split.module(path)).or_default();
                m.0 += n;
                m.1.push(path);
            }
            let mut changed = false;
            for (id, (n, paths)) in held {
                if n * 4 <= total {
                    continue;
                }
                let dir = if id == "." { String::new() } else { id };
                let below = if dir.is_empty() { 0 } else { dir.len() + 1 };
                let inside = |p: &str| dir.is_empty() || p.starts_with(&dir) && p.as_bytes().get(dir.len()) == Some(&b'/');
                if !paths.iter().all(|p| inside(p)) {
                    continue; // one file's stem, or a stem and its directory
                }
                if !split.open.contains(&dir) {
                    split.open.insert(dir);
                    changed = true;
                } else if !split.flat.contains(&dir) && paths.iter().filter(|p| !p[below..].contains('/')).count() >= FLAT_MIN {
                    split.flat.insert(dir);
                    changed = true;
                }
            }
            if !changed {
                return split;
            }
        }
    }
}

fn is_low(path: &str) -> bool {
    crate::search::is_test_path(path) || crate::search::is_vendor_or_generated(path)
}

/// The top of the checkout `cwd` is in; `root` outside Git.
pub(crate) fn checkout_root(cwd: &Path, root: &Path) -> PathBuf {
    let cwd = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    cwd.ancestors().take_while(|d| *d != root).find(|d| d.join(".git").exists()).unwrap_or(root).to_path_buf()
}

/// Tree-sitter definitions named `what`, which may use `::` between its parts.
pub(crate) fn definitions_named(c: &Connection, pid: i64, what: &str) -> Result<Vec<crate::tscode::TSym>> {
    let v = crate::tscode::resolve(c, pid, what)?;
    if v.is_empty() && what.contains("::") { crate::tscode::resolve(c, pid, &what.replace("::", ".")) } else { Ok(v) }
}

struct Node {
    id: i64,
    name: String,
    kind: String,
    path: String,
    line: i64,
    end_line: i64,
    swift: bool,
    /// Listed and counted: not a field, a prototype or a module declaration.
    listed: bool,
}

fn nodes(c: &Connection, pid: i64) -> Result<Vec<Node>> {
    // Within a file, ids ascend in parse order.
    let mut q = c.prepare(
        "SELECT id, name, json_extract(meta,'$.k'), json_extract(meta,'$.parent'), path, line, COALESCE(end_line, line),
                source = 'indexstore', json_extract(meta,'$.d') IS NULL
         FROM node WHERE project_id = ?1 AND kind = 'symbol' AND source IN ('treesitter', 'indexstore') AND path IS NOT NULL
         ORDER BY path, line, end_line, name, id",
    )?;
    let rows = q.query_map([pid], |r| {
        let (name, kind, parent): (String, Option<String>, Option<String>) = (r.get(1)?, r.get(2)?, r.get(3)?);
        let kind = kind.unwrap_or_else(|| "symbol".into());
        Ok(Node {
            id: r.get(0)?,
            name: parent.filter(|p| !p.is_empty()).map_or_else(|| name.clone(), |p| format!("{p}.{name}")),
            listed: r.get::<_, bool>(8)? && kind != crate::tsindex::FIELD && kind != "module",
            kind,
            path: r.get(4)?,
            line: r.get::<_, Option<i64>>(5)?.unwrap_or(1),
            end_line: r.get::<_, Option<i64>>(6)?.unwrap_or(1),
            swift: r.get(7)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Indexed files whose content on disk is not what the index holds, and whether content was compared.
fn stale_files(c: &Connection, pid: i64, root: &Path) -> Result<(HashSet<String>, bool)> {
    let mut q = c.prepare("SELECT path, hash, COALESCE(size,0), COALESCE(mtime,0) FROM ts_file WHERE project_id = ?1")?;
    let files: Vec<(String, String, i64, i64)> =
        q.query_map([pid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?.collect::<rusqlite::Result<_>>()?;
    let hashed = files.iter().map(|f| f.2).sum::<i64>() <= HASH_MAX;
    let mut stale = HashSet::new();
    for (path, hash, size, mtime) in files {
        let file = root.join(&path);
        let same = std::fs::symlink_metadata(&file).is_ok_and(|m| {
            let at = m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_millis() as i64);
            m.is_file()
                && (!hashed && m.len() as i64 == size && at == mtime
                    || std::fs::read(&file).is_ok_and(|b| crate::tsindex::content_hash(&b) == hash))
        });
        if !same {
            stale.insert(path);
        }
    }
    Ok((stale, hashed))
}

struct Seeds {
    label: String,
    nodes: Vec<i64>,
    note: Option<String>,
}

fn overlaps(n: &Node, ranges: &[(i64, i64)]) -> bool {
    ranges.iter().any(|&(a, b)| n.line <= b && a <= n.end_line)
}

/// The nodes a `--focus` names: node numbers of definitions, and of files (see [`build`]).
#[allow(clippy::too_many_arguments)]
fn focus(
    c: &Connection,
    p: &Project,
    cwd: &Path,
    what: &str,
    nodes: &[Node],
    files: &BTreeMap<String, usize>,
    file_node: &HashMap<&str, i64>,
    module: &HashMap<&str, String>,
) -> Result<Seeds> {
    let root = checkout_root(cwd, &p.root);
    if what == "diff" {
        let hunks: BTreeMap<_, _> = crate::check::hunks(&root)?.into_iter().collect();
        let here = root == p.root;
        let mut seeds = vec![];
        for (path, ranges) in &hunks {
            let Some(&file) = file_node.get(path.as_str()) else { continue };
            let hit = nodes.iter().enumerate().filter(|(_, n)| n.path == *path && (!here || overlaps(n, ranges)));
            let before = seeds.len();
            seeds.extend(hit.map(|(i, _)| i as i64));
            if seeds.len() == before {
                seeds.push(file);
            }
        }
        let note = if seeds.is_empty() {
            Some("The diff changes no indexed code, so the map has no focus.".to_string())
        } else if !here {
            Some("The index describes another checkout, so the focus is every definition in the changed files.".to_string())
        } else {
            None
        };
        return Ok(Seeds { label: "diff".into(), nodes: seeds, note });
    }
    let given = Path::new(what.trim_end_matches('/'));
    let under_any = |rel: &str| files.keys().any(|f| f == rel || f.strip_prefix(rel).is_some_and(|r| r.starts_with('/')));
    let from_cwd = std::fs::canonicalize(cwd.join(given)).ok().and_then(|a| a.strip_prefix(&root).ok().map(Path::to_path_buf));
    // A module as the map lists it, which is narrower than its directory when that is split. Below
    // the top of the checkout, a path from the current directory comes first.
    let at_top = std::fs::canonicalize(cwd).is_ok_and(|cwd| std::fs::canonicalize(&root).is_ok_and(|root| cwd == root));
    if at_top || what != "." && !from_cwd.as_ref().is_some_and(|rel| under_any(&rel.to_string_lossy())) {
        let held = |path: &str| module.get(path).is_some_and(|id| id == what);
        let mut seeds: Vec<i64> = nodes.iter().enumerate().filter(|(_, n)| held(&n.path)).map(|(i, _)| i as i64).collect();
        seeds.extend(files.keys().filter(|f| held(f)).map(|f| file_node[f.as_str()]));
        if !seeds.is_empty() {
            return Ok(Seeds { label: what.into(), nodes: seeds, note: None });
        }
    }
    for rel in from_cwd.into_iter().chain([given.strip_prefix(".").unwrap_or(given).to_path_buf()]) {
        let rel = rel.to_string_lossy().into_owned();
        let under = |path: &str| rel.is_empty() || path == rel || path.strip_prefix(&rel).is_some_and(|r| r.starts_with('/'));
        if files.keys().any(|f| under(f)) {
            let mut seeds: Vec<i64> = nodes.iter().enumerate().filter(|(_, n)| under(&n.path)).map(|(i, _)| i as i64).collect();
            seeds.extend(files.keys().filter(|f| under(f)).map(|f| file_node[f.as_str()]));
            return Ok(Seeds { label: if rel.is_empty() { ".".into() } else { rel }, nodes: seeds, note: None });
        }
    }
    let ids: Vec<i64> = match crate::code::resolve(c, p.id, what)? {
        v if !v.is_empty() => v.iter().map(|s| s.id).collect(),
        _ => definitions_named(c, p.id, what)?.iter().map(|s| s.id).collect(),
    };
    let Some(at) = ids.first().and_then(|id| nodes.iter().position(|n| n.id == *id)) else {
        bail!("no indexed path or definition matches --focus {what}")
    };
    let n = &nodes[at];
    let note = (ids.len() > 1).then(|| format!("{} definitions match the focus; it is `{}` at {}:{}.", ids.len(), n.name, n.path, n.line));
    Ok(Seeds { label: n.name.clone(), nodes: vec![at as i64], note })
}

fn plural(n: i64, one: &str, many: &str) -> String {
    if n == 1 { format!("1 {one}") } else { format!("{n} {many}") }
}

/// The map of `p`. `cwd` anchors a relative `--focus` path and names the checkout `diff` reads.
pub fn build(c: &Connection, p: &Project, cwd: &Path, what: Option<&str>) -> Result<Map> {
    let nodes = nodes(c, p.id)?;
    let mut files: BTreeMap<String, usize> = BTreeMap::new();
    let mut q = c.prepare("SELECT path FROM ts_file WHERE project_id = ?1")?;
    for path in q.query_map([p.id], |r| r.get::<_, String>(0))? {
        files.insert(path?, 0);
    }
    for n in &nodes {
        *files.entry(n.path.clone()).or_default() += usize::from(n.listed);
    }
    let split = Split::of(&files);
    let module: HashMap<&str, String> = files.keys().map(|f| (f.as_str(), split.module(f))).collect();
    // A file is a node too, after all definitions: it stands for its top-level code.
    let file_node: HashMap<&str, i64> = files.keys().enumerate().map(|(i, f)| (f.as_str(), (nodes.len() + i) as i64)).collect();
    let at: HashMap<i64, usize> = nodes.iter().enumerate().map(|(i, n)| (n.id, i)).collect();

    let mut notes = vec![];
    let (stale, hashed) = stale_files(c, p.id, &p.root)?;
    if files.is_empty() {
        notes.push("The index holds no code for this project; run `fox index`.".to_string());
    }
    if !stale.is_empty() {
        let n = plural(stale.len() as i64, "indexed file has changed", "indexed files have changed");
        notes.push(format!("{n} since the last index; run `fox index`."));
    }
    if !hashed {
        notes.push("The project is large, so files were compared with the index by size and time only.".into());
    }

    let mut weights: HashMap<(i64, i64), f64> = HashMap::new();
    let mut calls: BTreeMap<(&str, &str), (i64, i64)> = BTreeMap::new();
    let (mut weak, mut unresolved, mut swift_calls) = (0, 0, 0);
    let mut link = |a: i64, b: i64, w: f64| {
        let old = weights.entry((a, b)).or_default();
        *old = old.max(w);
    };
    {
        let names: HashSet<&str> = nodes.iter().map(|n| n.name.rsplit('.').next().unwrap_or(&n.name)).collect();
        let mut proofs = crate::tscode::CallProofFreshness::new(c, &p.root);
        let mut proven: HashMap<(String, i64, Option<String>, Option<String>), bool> = HashMap::new();
        let mut python: Option<bool> = None;
        let mut q =
            c.prepare("SELECT path, src, dst, kind, amb, via, name, rtype FROM ts_ref WHERE project_id = ?1 AND kind != 'import'")?;
        let mut rows = q.query([p.id])?;
        while let Some(r) = rows.next()? {
            let (path, src, dst, kind): (String, i64, i64, String) = (r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?);
            let call = kind == "call";
            let Some(&to) = at.get(&dst) else {
                unresolved += i64::from(call && names.contains(r.get_ref(6)?.as_str()?));
                continue;
            };
            let (amb, via): (i64, Option<String>) = (r.get(4)?, r.get(5)?);
            if amb > crate::tscode::WEAK_GUESS {
                weak += i64::from(call);
                continue;
            }
            // What the index alone can say, so ranks do not move with the files on disk.
            let unproven = call && amb == 0 && path.ends_with(".py") && !via.as_deref().is_some_and(python_calls::is_proof);
            let weight = if amb <= 0 && !unproven { 1.0 } else { GUESS / amb.max(1) as f64 };
            let Some(&file) = file_node.get(path.as_str()) else { continue };
            link(at.get(&src).map_or(file, |&i| i as i64), to as i64, weight);
            let target = &nodes[to];
            let (from, into) = (&module[path.as_str()], &module[target.path.as_str()]);
            if !call || from == into {
                continue;
            }
            let fresh = !stale.contains(&path) && !stale.contains(&target.path);
            let certain = fresh && amb <= 0 && !unproven && {
                let key = (path, dst, via, r.get(7)?);
                match proven.get(&key) {
                    Some(&ok) => ok,
                    None => {
                        let ok = proofs.ambiguity(&key.0, p.id, dst, key.2.as_deref(), key.3.as_deref(), amb) <= 0
                            && (amb < 0
                                || !key.0.ends_with(".py")
                                || *python.get_or_insert_with(|| crate::account::python_proof_current(c, p)));
                        proven.insert(key, ok);
                        ok
                    }
                }
            };
            let edge = calls.entry((from, into)).or_default();
            edge.0 += 1;
            edge.1 += i64::from(certain);
        }
        if nodes.iter().any(|n| n.swift) {
            let mut q = c.prepare(
                "SELECT e.src, e.dst, e.kind = 'CALLS', COALESCE(json_extract(e.meta,'$.n'), 1) FROM edge e JOIN node n ON n.id = e.src
                 WHERE n.project_id = ?1 AND e.source = 'indexstore' AND e.kind IN ('CALLS', 'REFERENCES')",
            )?;
            let mut rows = q.query([p.id])?;
            while let Some(r) = rows.next()? {
                let (src, dst, call, n): (i64, i64, bool, i64) = (r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?);
                let (Some(&a), Some(&b)) = (at.get(&src), at.get(&dst)) else { continue };
                link(a as i64, b as i64, 1.0);
                let (from, into) = (&module[nodes[a].path.as_str()], &module[nodes[b].path.as_str()]);
                if call && from != into {
                    calls.entry((from, into)).or_default().0 += n;
                    swift_calls += n;
                }
            }
        }
    }

    let seeds = what.map(|w| focus(c, p, cwd, w, &nodes, &files, &file_node, &module)).transpose()?;
    notes.extend(seeds.as_ref().and_then(|s| s.note.clone()));
    let focused: HashSet<i64> = seeds.iter().flat_map(|s| s.nodes.iter().copied()).collect();
    let paths: Vec<&str> = nodes.iter().map(|n| n.path.as_str()).chain(files.keys().map(String::as_str)).collect();
    let class: Vec<f64> =
        paths.iter().enumerate().map(|(i, p)| if is_low(p) && !focused.contains(&(i as i64)) { LOW_CODE } else { 1.0 }).collect();
    let mut restart: Vec<(i64, f64)> =
        class.iter().enumerate().map(|(i, w)| (i as i64, if nodes.get(i).is_none_or(|n| n.listed) { *w } else { 0.0 })).collect();
    let everyone: f64 = restart.iter().map(|r| r.1).sum();
    restart.iter_mut().for_each(|r| r.1 /= everyone);
    if !focused.is_empty() {
        for (i, w) in &mut restart {
            *w = 0.15 * *w + if focused.contains(i) { 0.85 / focused.len() as f64 } else { 0.0 };
        }
        let back: Vec<_> = weights.iter().map(|(&(a, b), &w)| ((b, a), w * BACK)).collect();
        for (pair, w) in back {
            let old = weights.entry(pair).or_default();
            *old = old.max(w);
        }
    }
    let graph = Graph::from_pairs(weights.keys().copied().chain((0..paths.len() as i64).map(|i| (i, i))).collect());
    let mut rank: Vec<f64> = graph
        .pagerank(&restart, if focused.is_empty() { DAMPING } else { FOCUS_DAMPING }, |a, b| weights[&(a, b)])
        .into_iter()
        .map(|r| r.1)
        .collect();
    rank.iter_mut().zip(&class).for_each(|(r, w)| *r *= w);
    let total: f64 = rank.iter().sum();
    rank.iter_mut().for_each(|r| *r /= total);

    let round = |r: f64| (r * 1e8).round() / 1e8;
    let mut sums: BTreeMap<&str, (usize, usize, f64)> = BTreeMap::new();
    for (path, n) in &files {
        let m = sums.entry(&module[path.as_str()]).or_default();
        m.0 += 1;
        m.1 += n;
    }
    for (path, r) in paths.iter().zip(&rank) {
        sums.get_mut(module[path].as_str()).expect("every path has a module").2 += r;
    }
    let mut modules: Vec<Module> =
        sums.into_iter().map(|(id, (files, symbols, rank))| Module { id: id.into(), files, symbols, rank }).collect();
    modules.sort_by(|a, b| b.rank.total_cmp(&a.rank).then_with(|| a.id.cmp(&b.id)));
    modules.iter_mut().for_each(|m| m.rank = round(m.rank));
    let totals = (files.len(), nodes.iter().filter(|n| n.listed).count(), modules.len());

    if modules.len() > MODULES_MAX {
        notes.push(format!("{MODULES_MAX} of {} modules are listed, the highest ranks first.", modules.len()));
        modules.truncate(MODULES_MAX);
    }
    let kept: BTreeSet<&str> = modules.iter().map(|m| m.id.as_str()).collect();
    let (sites, sure) = calls.values().fold((0, 0), |s, e| (s.0 + e.0, s.1 + e.1));
    let mut edges: Vec<Edge> = calls
        .into_iter()
        .filter(|((a, b), _)| kept.contains(a) && kept.contains(b))
        .map(|((from, to), (calls, certain))| Edge { from: from.into(), to: to.into(), calls, certain })
        .collect();
    edges.sort_by(|a, b| (b.certain, b.calls).cmp(&(a.certain, a.calls)).then_with(|| (&a.from, &a.to).cmp(&(&b.from, &b.to))));
    if edges.len() > EDGES_MAX {
        notes.push(format!("{EDGES_MAX} of {} module edges are listed, the most certain calls first.", edges.len()));
        edges.truncate(EDGES_MAX);
    }

    let mut order: Vec<usize> = (0..nodes.len()).filter(|&i| nodes[i].listed && kept.contains(module[paths[i]].as_str())).collect();
    order.sort_by(|&a, &b| rank[b].total_cmp(&rank[a]).then(a.cmp(&b)));
    let symbol = |&i: &usize| {
        let n = &nodes[i];
        Symbol {
            handle: format!("{}:{:x}", if n.swift { 's' } else { 'c' }, n.id),
            name: n.name.clone(),
            kind: n.kind.clone(),
            path: n.path.clone(),
            line: n.line,
            rank: round(rank[i]),
            module: module[paths[i]].clone(),
        }
    };
    let mut main: HashMap<String, Vec<Symbol>> = HashMap::new();
    for i in &order {
        let v = main.entry(module[paths[*i]].clone()).or_default();
        if v.len() < TEXT_SYMBOLS {
            v.push(symbol(i));
        }
    }
    if order.len() > SYMBOLS_MAX {
        notes.push(format!("{SYMBOLS_MAX} of {} symbols are listed, the highest ranks first.", totals.1));
    }
    let symbols = order.iter().take(SYMBOLS_MAX).map(symbol).collect();

    if sites - swift_calls > sure {
        notes.push(format!(
            "{} between modules {} guessed by name.",
            plural(sites - swift_calls - sure, "call", "calls"),
            were(sites - swift_calls - sure)
        ));
    }
    if swift_calls > 0 {
        let n = plural(swift_calls, "Swift call", "Swift calls");
        notes.push(format!("{n} between modules come from the index store, which the map does not check; they count as guesses."));
    }
    if weak > 0 {
        let n = plural(weak, "call", "calls");
        notes.push(format!("{n} matched more than {} definitions by name and {} left out.", crate::tscode::WEAK_GUESS, were(weak)));
    }
    if unresolved > 0 {
        let n = plural(unresolved, "call uses", "calls use");
        notes.push(format!("{n} a name defined here, but the target is not known."));
    }
    let mut checkouts = Vec::new();
    if p.kind == "repo" {
        match crate::checkouts::list(cwd, Some(c), &[], false) {
            Ok(found) => {
                notes.extend(found.notes);
                checkouts.extend(found.list.into_iter().map(|c| touched(c, &split, &mut notes)));
            }
            Err(_) => notes.push("Git could not list the checkouts of this repository.".into()),
        }
    }
    Ok(Map {
        version: 1,
        project: p.name.clone(),
        focus: seeds.map(|s| s.label),
        coverage: Coverage { complete: notes.is_empty(), notes },
        stale: !stale.is_empty(),
        modules_total: totals.2,
        modules_hidden: totals.2 - modules.len(),
        modules,
        edges,
        symbols,
        checkouts,
        split,
        main,
        totals,
    })
}

fn touched(c: crate::checkouts::Checkout, split: &Split, notes: &mut Vec<String>) -> Checkout {
    let mut files: BTreeMap<String, usize> = BTreeMap::new();
    for path in &c.files {
        *files.entry(split.module(path)).or_default() += 1;
    }
    let mut modules: Vec<Touched> = files.into_iter().map(|(id, files)| Touched { id, files }).collect();
    modules.sort_by(|a, b| b.files.cmp(&a.files).then_with(|| a.id.cmp(&b.id)));
    if modules.len() > MODULES_MAX {
        notes.push(format!("{MODULES_MAX} of the {} modules that {} changes are listed.", modules.len(), c.name));
        modules.truncate(MODULES_MAX);
    }
    Checkout {
        name: c.name,
        branch: c.branch,
        worktree: c.worktree,
        current: c.current,
        dirty: c.dirty,
        changed_files: c.changed_files,
        modules,
        agents: c.agents,
    }
}

fn were(n: i64) -> &'static str {
    if n == 1 { "was" } else { "were" }
}

/// Most symbols the text form prints under one module.
const TEXT_SYMBOLS: usize = 4;

/// `  feature-x .claude/worktrees/x: src/api 3 files, src/db 1 file; cl-12 claude running`
fn checkout_row(c: &Checkout) -> String {
    const SHOWN: usize = 4;
    let mut row = format!("  {}{} {}: ", c.name, if c.current { " (current)" } else { "" }, c.worktree.as_deref().unwrap_or("-"));
    let modules: Vec<String> = c.modules.iter().take(SHOWN).map(|t| format!("{} {}", t.id, count(t.files, "file"))).collect();
    row.push_str(&if modules.is_empty() { "no changes".to_string() } else { modules.join(", ") });
    if c.modules.len() > SHOWN {
        row.push_str(&format!(", +{}", count(c.modules.len() - SHOWN, "more module")));
    }
    for a in &c.agents {
        row.push_str(&format!("; {} {} {}", a.id, a.harness, a.status));
    }
    row.push('\n');
    row
}

/// The outline an agent reads first: modules by rank, what each calls most, its main symbols.
pub fn render(m: &Map, budget: usize) -> String {
    let max = budget.clamp(32, 4000) * 4;
    let block = |md: &Module, symbols: usize| {
        let mut s = format!("{}  rank {:.3}  {}, {}", md.id, md.rank, count(md.files, "file"), count(md.symbols, "symbol"));
        // Calls guessed by name are mostly noise next to proven ones.
        let proven = m.edges.iter().any(|e| e.from == md.id && e.certain > 0);
        let to: Vec<String> = m
            .edges
            .iter()
            .filter(|e| e.from == md.id && (e.certain > 0 || !proven))
            .take(3)
            .map(|e| match e.calls - e.certain {
                0 => format!("{} {}", e.to, e.calls),
                n => format!("{} {} ({n} guess)", e.to, e.calls),
            })
            .collect();
        if !to.is_empty() {
            s.push_str(&format!("  calls {}", to.join(", ")));
        }
        s.push('\n');
        for y in m.main.get(&md.id).into_iter().flatten().take(symbols) {
            s.push_str(&format!("  {} {}  {}:{}  {}\n", y.kind, crate::query::clip(&y.name, 60), y.path, y.line, y.handle));
        }
        s
    };
    let focus = m.focus.as_ref().map(|f| format!(" · focus {f}")).unwrap_or_default();
    let (files, symbols, modules) = m.totals;
    let mut out =
        format!("{} · {} · {} · {}{focus}\n", m.project, count(files, "file"), count(symbols, "symbol"), count(modules, "module"));
    let mut tail = String::new();
    // Checkouts may take a third of the answer.
    let busy: Vec<&Checkout> = m.checkouts.iter().filter(|c| c.changed_files > 0 || !c.agents.is_empty()).collect();
    for (i, c) in busy.iter().enumerate() {
        let row = checkout_row(c);
        if tail.len() + row.len() > max / 3 {
            tail.push_str(&format!("+{}\n", count(busy.len() - i, "more changed checkout")));
            break;
        }
        if i == 0 {
            tail.push_str("changed now:\n");
        }
        tail.push_str(&row);
    }
    let checkouts = tail.len();
    for n in &m.coverage.notes {
        // Notes may take a third of the answer; the JSON form has them all.
        if tail.len() - checkouts + n.len() + 7 <= max / 3 {
            tail.push_str(&format!("note: {n}\n"));
        }
    }
    let room = max.saturating_sub(out.len() + tail.len() + 40);
    // As many symbols per module as still leave room for the modules that hold most of the rank.
    let mut held = 0.0;
    let top = m
        .modules
        .iter()
        .take_while(|md| {
            let before = held;
            held += md.rank;
            before < 0.6
        })
        .count();
    let fits = |k: &usize| m.modules[..top].iter().map(|md| block(md, *k).len()).sum::<usize>() <= room;
    let per = (1..=TEXT_SYMBOLS).rev().find(fits).unwrap_or(1);
    let start = out.len();
    let mut shown = 0;
    for md in &m.modules {
        let b = block(md, per);
        if out.len() - start + b.len() > room {
            break;
        }
        out.push_str(&b);
        shown += 1;
    }
    if shown < modules {
        out.push_str(&format!("+{}\n", count(modules - shown, "more module")));
    }
    out + &tail
}

fn count(n: usize, what: &str) -> String {
    format!("{n} {what}{}", if n == 1 { "" } else { "s" })
}

/// `fox map [--focus PATH|SYMBOL|diff] [--budget N] [--json]`.
pub fn cli(a: &crate::cli::Args, cwd: &Path) -> Result<String> {
    let Some(c) = crate::db::open_ro() else { bail!("no store yet; run `fox index`") };
    let Some(p) = crate::project::find(&c, &crate::project::locate(cwd))? else { bail!("project not indexed; run `fox index`") };
    let m = build(&c, &p, cwd, a.opt.get("focus").map(String::as_str))?;
    if a.flags.contains("json") {
        return Ok(serde_json::to_string(&m)?);
    }
    Ok(render(&m, a.budget.unwrap_or(DEFAULT_BUDGET)))
}
