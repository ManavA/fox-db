//! `fox code` over the native tree-sitter index. Rows carry `c:` handles and a leading `~`
//! (name-resolved, not compiler-resolved). Output is grouped under file headers so paths are
//! never repeated, and call sites are line numbers, not code.

use crate::account;
use crate::code::CodeOpts;
use crate::code_json::{Edge, Graph, Location};
use crate::project::Project;
use crate::query::{clip, page};
use crate::tsindex::{is_callable_kind, is_type_kind};
use anyhow::{Result, bail};
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;

#[path = "tsgo_build.rs"]
pub(crate) mod go_build;

#[path = "callpath.rs"]
pub(crate) mod callpath;

#[derive(Debug, Clone)]
pub struct TSym {
    pub id: i64,
    pub name: String,
    pub kind: String,
    pub path: String,
    pub line: i64,
    pub end_line: i64,
    pub parent: Option<String>,
}

impl TSym {
    pub fn qname(&self) -> String {
        match &self.parent {
            Some(p) if !p.is_empty() => format!("{p}.{}", self.name),
            _ => self.name.clone(),
        }
    }
    fn location(&self) -> Location {
        Location::new(Some(self.h()), self.qname(), Some(self.path.clone()), self.line)
    }

    pub fn h(&self) -> String {
        format!("c:{:x}", self.id)
    }
    /// `~c:1f method Type.name  path:line`
    pub fn row(&self) -> String {
        crate::query::one_line(&format!("~{} {} {}  {}:{}", self.h(), self.kind, self.qname(), self.path, self.line)).into_owned()
    }
}

const COLS: &str = "n.id, n.name, json_extract(n.meta,'$.k'), n.path, n.line, n.end_line, json_extract(n.meta,'$.parent')";

fn map(r: &rusqlite::Row) -> rusqlite::Result<TSym> {
    Ok(TSym {
        id: r.get(0)?,
        name: r.get(1)?,
        kind: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
        path: r.get::<_, Option<String>>(3)?.unwrap_or_default(),
        line: r.get::<_, Option<i64>>(4)?.unwrap_or(0),
        end_line: r.get::<_, Option<i64>>(5)?.unwrap_or(0),
        parent: r.get(6)?,
    })
}

pub fn by_id(c: &Connection, id: i64) -> Option<TSym> {
    c.query_row(&format!("SELECT {COLS} FROM node n WHERE n.id = ?1 AND n.source = 'treesitter'"), [id], map).ok()
}

fn is_test(p: &str) -> bool {
    p.contains("/test/") || p.contains("/tests/") || p.contains("Test.") || p.contains("_test.") || p.contains("androidTest")
}

/// Resolve a name, `Type.name`, `name(...)` or `c:` handle, best first.
/// Tree-sitter symbols of project ?1 named ?2 (any case), with their inbound reference counts.
/// Without statistics SQLite prefers the (project, source, kind) probe index and walks every
/// symbol of the project; the name index is a direct seek. The cap keeps the first 300 by path and
/// line, never by id: an incremental reindex renumbers the files it touches.
fn resolve_sql() -> String {
    format!(
        "SELECT {COLS}, (SELECT COUNT(*) FROM ts_ref r WHERE r.dst = n.id AND r.dst != 0), json_extract(n.meta,'$.d')
         FROM node n INDEXED BY node_sym_name
         WHERE n.project_id = ?1 AND n.kind = 'symbol' AND n.source = 'treesitter' AND n.name = ?2 COLLATE NOCASE
         ORDER BY n.path, n.line LIMIT 300"
    )
}

pub fn resolve(c: &Connection, pid: i64, q: &str) -> Result<Vec<TSym>> {
    let q = q.trim();
    if let Some(h) = q.strip_prefix("c:")
        && let Ok(id) = i64::from_str_radix(h, 16)
    {
        return Ok(by_id(c, id).into_iter().collect());
    }
    let q = q.split('(').next().unwrap_or(q);
    let (qual, name) = match q.rsplit_once('.') {
        Some((a, b)) if !b.is_empty() => (Some(a), b),
        _ => (None, q),
    };
    let mut s = c.prepare_cached(&resolve_sql())?;
    // (symbol, inbound references, prototype, qualifier matched as typed, qualifier score)
    let mut v: Vec<(TSym, i64, bool, bool, usize)> = s
        .query_map(params![pid, name], |r| Ok((map(r)?, r.get::<_, i64>(7)?, r.get::<_, Option<i64>>(8)?.is_some())))?
        .flatten()
        .filter_map(|(t, n, decl)| {
            let (exact, score) = match qual {
                None => (true, 0),
                Some(w) => qual_matches(&t, w)?,
            };
            Some((t, n, decl, exact, score))
        })
        .collect();
    // The name as typed (and its type as typed) beats a same-name symbol in another case
    // (`render` the method, not `Render` the class); a definition beats its C prototype. A shell
    // function (a test or build script's helper) yields to a same-name definition in the
    // project's code, however often the scripts call their own. Ties go to the first by path and
    // line, never by id: an incremental reindex renumbers the files it touches.
    v.sort_by_cached_key(|(t, n, decl, exact, score)| {
        let rank = if is_callable_kind(&t.kind) || is_type_kind(&t.kind) { 0 } else { 1 };
        let script = crate::lang::for_path(&t.path).is_some_and(|l| l.family == "bash");
        (
            t.name != name || !exact,
            std::cmp::Reverse(*score),
            rank,
            script,
            *decl,
            is_test(&t.path) as u8,
            std::cmp::Reverse(*n),
            t.path.clone(),
            t.line,
            t.id,
        )
    });
    let root = crate::project::by_id(c, pid).map(|p| p.root);
    Ok(v.into_iter().map(|x| x.0).filter(|t| !root.as_ref().is_some_and(|root| crate::fresh::is_gone(root, &t.path))).collect())
}

/// How well `t` sits where `qual` (a target's text before its last `.`) points: None when it
/// does not, else (case as typed, score; higher is a closer match). Every segment must match.
/// A qualifier ends in the symbol's containers (`Type`, `Outer.Inner`), and what comes before
/// them names its package or module: a directory (`pod`, `pkg/api/v1/pod`), an import path that
/// ends in it (`k8s.io/kubernetes/pkg/api/v1/pod`; the longest match wins, and a one-segment
/// directory only weakly matches a longer path), or a dotted module (`pkg.fields.json`). A Go
/// file stem is never a package.
pub fn qual_matches(t: &TSym, qual: &str) -> Option<(bool, usize)> {
    qual_matches_at(&t.path, t.parent.as_deref(), qual)
}

/// [`qual_matches`] for a symbol at `path` inside `parent`.
pub fn qual_matches_at(path: &str, parent: Option<&str>, qual: &str) -> Option<(bool, usize)> {
    let qual = qual.trim_start_matches('.');
    // Readings of the qualifier as (location segments, container segments). An import path's
    // location ends at its last `/` plus one segment, which may itself hold dots
    // (`gopkg.in/yaml.v3`): each split of what follows the `/` is a reading.
    let mut readings: Vec<(Option<Vec<String>>, Vec<&str>)> = vec![];
    match qual.rsplit_once('/') {
        Some((head, tail)) => {
            let parts: Vec<&str> = tail.split('.').collect();
            for j in 1..=parts.len() {
                let mut loc: Vec<String> = head.split('/').filter(|x| !x.is_empty()).map(str::to_string).collect();
                loc.push(parts[..j].join("."));
                readings.push((Some(loc), parts[j..].to_vec()));
            }
        }
        None => readings.push((None, qual.split('.').filter(|x| !x.is_empty()).collect())),
    }
    let ps: Vec<&str> = parent.unwrap_or("").split('.').filter(|x| !x.is_empty()).collect();
    let go = crate::lang::for_path(path).is_some_and(|l| l.family == "go");
    let dir: Vec<&str> = crate::tsindex::dir_of(path).split('/').filter(|x| !x.is_empty()).collect();
    // The directory with its dotted segments split (`gopkg.in/yaml.v3` -> gopkg, in, yaml, v3),
    // for a dotted qualifier naming a dotted directory (`yaml.v3.Marshal`).
    let flat: Vec<&str> = dir.iter().flat_map(|d| d.split('.')).filter(|x| !x.is_empty()).collect();
    let module: Vec<&str> = path.rsplit_once('.').map_or(path, |x| x.0).split('/').filter(|x| !x.is_empty()).collect();
    let mut best: Option<(bool, usize)> = None;
    for (loc_fixed, conts) in &readings {
        // Score of `loc` as the symbol's location: segments matched, or None.
        let place = |loc: &[&str]| -> Option<usize> {
            if loc.is_empty() {
                return Some(0);
            }
            let suffix = |have: &[&str]| have.len() >= loc.len() && have[have.len() - loc.len()..] == *loc;
            if suffix(&dir) || !go && suffix(&module) || loc_fixed.is_none() && flat.len() > dir.len() && suffix(&flat) {
                return Some(loc.len());
            }
            // An import path longer than the directory: the directory ends it. A one-segment
            // directory says little about a longer path.
            if loc_fixed.is_some() && !dir.is_empty() && loc.len() > dir.len() && loc[loc.len() - dir.len()..] == *dir {
                return Some(if dir.len() == 1 { 0 } else { dir.len() });
            }
            None
        };
        let ks: Vec<usize> = match loc_fixed {
            Some(_) => vec![conts.len()],
            None => (0..=conts.len().min(ps.len())).rev().collect(),
        };
        for k in ks {
            if k > ps.len() {
                continue;
            }
            let (want, have) = (&conts[conts.len() - k..], &ps[ps.len() - k..]);
            if !want.iter().zip(have).all(|(a, b)| a.eq_ignore_ascii_case(b)) {
                continue;
            }
            let exact = want.iter().zip(have).all(|(a, b)| a == b);
            let loc: Vec<&str> = match loc_fixed {
                Some(l) => l.iter().map(String::as_str).collect(),
                None => conts[..conts.len() - k].to_vec(),
            };
            if let Some(sc) = place(&loc) {
                let cand = (exact, k * 2 + sc);
                if best.is_none_or(|b| cand > b) {
                    best = Some(cand);
                }
            }
        }
    }
    best
}

struct Sites {
    count: usize,
    files: HashSet<String>,
    lines: HashSet<account::Line>,
    guessed: usize,
    /// Calls to the only definition of their name, not counted in `guessed`.
    only: usize,
    /// See [`every_row`].
    every: Option<Guess>,
    stale: usize,
    weak: usize,
}

struct SiteLine {
    who: String,
    evidence: EdgeEvidence,
    spelling: String,
    caller: Option<(String, String)>,
}
pub(crate) struct CallProofFreshness<'a> {
    db: &'a Connection,
    root: &'a Path,
    current: HashMap<(i64, String), bool>,
    modules: HashMap<i64, crate::tsjs::Modules<'a>>,
    compile_commands: HashMap<i64, bool>,
    stale: BTreeSet<String>,
    gone: HashMap<String, bool>,
    go_mods: crate::tsindex::GoMods,
    statics: crate::staticproof::Statics,
    python: crate::tsindex::python_calls::Layouts,
    only: crate::onlydef::Only,
}

impl<'a> CallProofFreshness<'a> {
    pub(crate) fn new(db: &'a Connection, root: &'a Path) -> Self {
        Self {
            db,
            root,
            current: HashMap::new(),
            modules: HashMap::new(),
            compile_commands: HashMap::new(),
            stale: BTreeSet::new(),
            gone: HashMap::new(),
            go_mods: Default::default(),
            statics: Default::default(),
            python: Default::default(),
            only: Default::default(),
        }
    }

    /// Whether a call that is not proven goes to the only definition of its name. A proof that the
    /// index recorded and that no longer holds means that something changed: such a call is a guess.
    /// C proofs also lapse when the project has no compile database.
    pub(crate) fn only_definition(&mut self, pid: i64, call: &crate::onlydef::Call, amb: i64) -> bool {
        let lost = call.indexed == 0 && crate::lang::for_path(call.path).is_none_or(|l| l.family != "c");
        amb == 1 && !lost && self.only.reaches(self.db, pid, call)
    }

    /// A call that fits the number of arguments a changed definition took before still reaches it.
    pub(crate) fn with_former(mut self, former: HashMap<i64, crate::statictype::Arity>) -> Self {
        self.statics.former = former;
        self
    }

    pub(crate) fn file_stale(&mut self, pid: i64, path: &str) -> bool {
        let current =
            *self.current.entry((pid, path.to_owned())).or_insert_with(|| crate::tsjs::source_unchanged(self.db, self.root, pid, path));
        if !current {
            self.stale.insert(path.to_owned());
        }
        !current
    }
    /// The file of a row is gone: no answer lists it.
    pub(crate) fn gone(&mut self, path: &str) -> bool {
        match self.gone.get(path) {
            Some(&gone) => gone,
            None => *self.gone.entry(path.to_owned()).or_insert(crate::fresh::is_gone(self.root, path)),
        }
    }
    /// See [`crate::tsindex::GoMods::reaches_changed`].
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn go_reaches_changed(
        &mut self,
        path: &str,
        pid: i64,
        dst: i64,
        via: Option<&str>,
        rtype: Option<&str>,
        amb: i64,
        changed: impl Fn(i64) -> bool,
    ) -> bool {
        path.ends_with(".go") && self.go_mods.reaches_changed(self.db, self.root, pid, path, dst, via, rtype, amb, changed)
    }

    pub(crate) fn ambiguity(&mut self, path: &str, pid: i64, dst: i64, via: Option<&str>, rtype: Option<&str>, amb: i64) -> i64 {
        if amb != 0 {
            return amb;
        }
        let Some(lang) = crate::lang::for_path(path) else { return amb };
        if lang.name == "go" {
            return i64::from(!self.go_mods.call_proven(self.db, self.root, pid, path, dst, via, rtype));
        }
        if matches!(lang.name, "c" | "cpp") {
            let current = self.compile_commands.entry(pid).or_insert_with(|| crate::ccalls::proof_current(self.db, pid, self.root));
            return if *current { amb } else { 1 };
        }
        if lang.family == "python" {
            let proven = via.is_some_and(|via| {
                crate::tsindex::python_calls::is_proof(via)
                    && by_id(self.db, dst).is_some_and(|target| {
                        crate::tsindex::python_calls::unshadowed(self.root, &mut self.python, path, via, &target.path, &target.name)
                    })
            });
            return i64::from(!proven);
        }
        if crate::statictype::applies(lang.name) {
            return i64::from(!self.statics.call_proven(self.db, self.root, pid, lang.name, path, dst, rtype));
        }
        if lang.family != "js" {
            return amb;
        }
        let proved = if let Some((specifier, export)) = crate::tsindex::js_import_marker(via) {
            self.modules.entry(pid).or_insert_with(|| crate::tsjs::Modules::live(self.db, self.root, pid)).resolve(path, specifier, export)
                == Some(dst)
        } else {
            crate::tsindex::js_local_proof(via) && !self.file_stale(pid, path)
        };
        i64::from(!proved)
    }
}

/// Interface calls are possible calls to an implementation, even when the
/// reference itself binds unambiguously to the interface method.
pub(crate) fn caller_interfaces(c: &Connection, p: &Project, top: &TSym) -> Result<Vec<i64>> {
    if !crate::lang::for_path(&top.path).is_some_and(|l| matches!(l.family, "go" | "js")) || top.parent.is_none() {
        return Ok(Vec::new());
    }
    let mut owners = Owners::default();
    let mut ids = Vec::new();
    for method in dispatch(c, p, top)?.up {
        if owner_type(c, p.id, &method, &mut owners)?.is_some_and(|owner| owner.kind == "interface") {
            ids.push(method.id);
        }
    }
    Ok(ids)
}

pub(crate) const TYPED_INTERFACE_CALL: &str = "(r.rtype GLOB 'gt:*' OR r.rtype GLOB 'gr:*' OR r.rtype GLOB 'jt:*')";

/// Call or reference sites of `targets`, grouped by file: `path (n)` then `  :line Caller c:h`.
/// A site whose target was guessed by name among several same-name definitions ends in
/// `guess 1 of N`; one guessed among more than [`WEAK_GUESS`] is only counted. A site of a
/// target in `macros` (a C macro that stands for the first target) is labelled `via macro M`;
/// the call in M's own body is no site.
fn sites(
    proofs: &mut CallProofFreshness<'_>,
    project: &Project,
    top: &TSym,
    macros: &HashMap<i64, String>,
    calls_only: bool,
    lines: &mut Vec<String>,
    mut graph: Option<&mut Graph>,
) -> Result<Sites> {
    let (c, root) = (proofs.db, proofs.root);
    let name = &top.name;
    let ids = std::iter::once(&top.id).chain(macros.keys()).map(i64::to_string).collect::<Vec<_>>().join(",");
    let kind = if calls_only { "AND r.kind = 'call'" } else { "" };
    let interfaces = if calls_only { caller_interfaces(c, project, top)? } else { Vec::new() };
    let extra = if interfaces.is_empty() {
        String::new()
    } else {
        let ids = interfaces.iter().map(i64::to_string).collect::<Vec<_>>().join(",");
        format!(" OR (r.dst IN ({ids}) AND {TYPED_INTERFACE_CALL})")
    };
    let sql = format!(
        "SELECT r.path, r.line, r.src, s.name, json_extract(s.meta,'$.parent'), r.amb, r.recv, r.via, json_extract(d.meta,'$.parent'),
                d.path, r.project_id, r.dst, r.name, r.kind, r.rtype
         FROM ts_ref r LEFT JOIN node s ON s.id = r.src LEFT JOIN node d ON d.id = r.dst
         WHERE r.dst != 0 AND (r.dst IN ({ids}){extra}) {kind} ORDER BY r.path, r.line, r.amb"
    );
    let mut q = c.prepare(&sql)?;
    let mut sites = BTreeMap::<_, SiteLine>::new();
    let mut weak_sites = HashSet::new();
    let mut imports = FileImportNames::default();
    let mut python_proof_current = None;
    for (path, line, src, sname, sparent, amb, recv, via, dparent, dpath, pid, dst, spelling, kind, rtype) in q
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, i64>(5)?,
                r.get::<_, bool>(6)?,
                r.get::<_, Option<String>>(7)?,
                r.get::<_, Option<String>>(8)?,
                r.get::<_, Option<String>>(9)?,
                r.get::<_, i64>(10)?,
                r.get::<_, i64>(11)?,
                r.get::<_, String>(12)?,
                r.get::<_, String>(13)?,
                r.get::<_, Option<String>>(14)?,
            ))
        })?
        .flatten()
    {
        if macros.contains_key(&src) || proofs.gone(&path) {
            continue;
        }
        let indexed = amb;
        let amb = if interfaces.contains(&dst) { 1 } else { amb };
        let scip = amb < 0;
        let js = kind == "call" && crate::lang::for_path(&path).is_some_and(|l| l.family == "js");
        let amb = if kind == "call" { proofs.ambiguity(&path, pid, dst, via.as_deref(), rtype.as_deref(), amb) } else { amb };
        let family = |path: &str| crate::lang::for_path(path).map(|l| l.family);
        let amb = if calls_only && amb == 0 && (family(&path) == Some("python") || dpath.as_deref().and_then(family) == Some("python")) {
            let proven = via.as_deref().is_some_and(crate::tsindex::python_calls::is_proof)
                && path.ends_with(".py")
                && dpath.as_deref().is_some_and(|path| path.ends_with(".py"))
                && *python_proof_current.get_or_insert_with(|| account::python_proof_current(c, project));
            i64::from(!proven)
        } else {
            amb
        };
        if is_weak(amb, recv, via.as_deref(), dparent.as_deref())
            && !imports.reach(c, pid, &path, dpath.as_deref().unwrap_or(""), dparent.as_deref())?
        {
            weak_sites.insert((path, line, src));
            continue;
        }
        let caller = sname.map(|nm| {
            let name = match sparent {
                Some(p) if !p.is_empty() => format!("{p}.{nm}"),
                _ => nm,
            };
            (format!("c:{src:x}"), name)
        });
        let mut who = caller.as_ref().map_or_else(|| "(top)".into(), |(handle, name)| format!("{name} {handle}"));
        let named = match macros.get(&dst) {
            Some(m) => {
                who = format!("{who} via macro {m}");
                m.clone()
            }
            None if js => spelling,
            None => name.to_string(),
        };
        let stale = proofs.file_stale(pid, &path)
            | dpath.as_deref().is_some_and(|p| proofs.file_stale(pid, p))
            | proofs.file_stale(project.id, &top.path);
        let call = crate::onlydef::Call { path: &path, src, dst, indexed, recv, via: via.as_deref(), rtype: rtype.as_deref() };
        let only = kind == "call" && !interfaces.contains(&dst) && proofs.only_definition(pid, &call, amb);
        let evidence = EdgeEvidence::new(amb, scip, stale).or_only(only);
        let site = SiteLine { who, evidence, spelling: named, caller };
        match sites.entry((path, line, src)) {
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(site);
            }
            std::collections::btree_map::Entry::Occupied(mut entry) => {
                if evidence.rank() > entry.get().evidence.rank() {
                    entry.insert(site);
                }
            }
        }
    }
    let weak = weak_sites.iter().filter(|key| !sites.contains_key(*key)).count();
    let n = sites.len();
    let (mut guessed, mut only, mut stale) = (0, 0, 0);
    let mut at = HashSet::new();
    let mut by: BTreeMap<String, Vec<(SiteLine, Vec<i64>)>> = BTreeMap::new();
    for ((path, line, _), site) in sites {
        at.insert((path.clone(), line));
        only += usize::from(site.evidence.guess == Some(Guess::Only));
        guessed += usize::from(!matches!(site.evidence.guess, None | Some(Guess::Only)));
        stale += usize::from(site.evidence.guess == Some(Guess::Stale));
        let groups = by.entry(path).or_default();
        match groups
            .iter_mut()
            .find(|(other, _)| other.who == site.who && other.evidence == site.evidence && other.spelling == site.spelling)
        {
            Some((_, lines)) => lines.push(line),
            None => groups.push((site, vec![line])),
        }
    }
    let files: HashSet<String> = by.keys().cloned().collect();
    let every = every_row(by.values().flatten().flat_map(|(site, lines)| lines.iter().map(|_| site.evidence.guess)));
    let mut src = SrcLines::new(root, n <= CODE_SITES_MAX);
    group_by_dir(
        by.into_iter().map(|(path, v)| {
            let count: usize = v.iter().map(|x| x.1.len()).sum();
            let mut rows = vec![];
            for (SiteLine { who, evidence, spelling, caller }, ls) in v {
                let head = format!("  :{} {who}{}", ls.iter().map(i64::to_string).collect::<Vec<_>>().join(","), evidence.mark(every));
                let single = ls.len() == 1;
                if !single {
                    rows.push(head.clone());
                }
                for line in ls {
                    let code = src.line(&path, line, &spelling);
                    if single {
                        rows.push(with_code(&head, code.as_deref()));
                    } else if let Some(code) = &code {
                        rows.push(format!("   :{line} | {code}"));
                    }
                    if let Some(graph) = graph.as_deref_mut() {
                        let (handle, name) = caller
                            .as_ref()
                            .map_or_else(|| (None, "(top)".to_string()), |(handle, name)| (Some(handle.clone()), name.clone()));
                        let location = Location::new(handle, name, Some(path.clone()), line);
                        graph.edges.push(evidence.edge(location, code, 1));
                    }
                }
            }
            (path, count, rows)
        }),
        lines,
    );
    Ok(Sites { count: n, files, lines: at, guessed, only, stale, weak, every })
}

/// Bytes kept for the accounting line that leads `callers`, `refs` and `impact`.
const HEAD_RESERVE: usize = 300;

/// Most sites or dependents whose code an answer carries; past this, rows are locations only.
const CODE_SITES_MAX: usize = 400;
/// Longest code shown on a row.
const CODE_CHARS: usize = 140;

/// Source lines of the files an answer cites, each file read once.
struct SrcLines<'a> {
    root: &'a std::path::Path,
    on: bool,
    files: HashMap<String, Option<Vec<String>>>,
}

impl<'a> SrcLines<'a> {
    fn new(root: &'a std::path::Path, on: bool) -> Self {
        SrcLines { root, on, files: HashMap::new() }
    }

    /// Line `n` of `path`, trimmed and clipped around `name`; None when off or unreadable, or
    /// when the line no longer names `name` (the file changed since it was indexed).
    fn line(&mut self, path: &str, n: i64, name: &str) -> Option<String> {
        if !self.on || n < 1 {
            return None;
        }
        let l = self.text(path)?.get(n as usize - 1)?.trim();
        clip_around(l, name)
    }

    /// `path`'s lines, read once.
    fn text(&mut self, path: &str) -> Option<&Vec<String>> {
        let root = self.root;
        self.files
            .entry(path.to_string())
            .or_insert_with(|| crate::guard::read_text(root, path, 4 << 20, false).map(|t| t.lines().map(str::to_string).collect()))
            .as_ref()
    }
}

fn with_code(row: &str, code: Option<&str>) -> String {
    match code {
        Some(code) => format!("{row} | {code}"),
        None => row.to_string(),
    }
}

/// `line` when it names `name`, clipped to [`CODE_CHARS`] around the first mention; else None.
pub(crate) fn clip_around(line: &str, name: &str) -> Option<String> {
    let at = word_at(line, name)?;
    let chars: Vec<char> = line.chars().collect();
    if chars.len() <= CODE_CHARS {
        return Some(line.to_string());
    }
    let pos = line[..at].chars().count();
    let start = pos.saturating_sub(40).min(chars.len().saturating_sub(CODE_CHARS - 1));
    let end = (start + CODE_CHARS - 2).min(chars.len());
    let mut out: String = if start > 0 { "…".into() } else { String::new() };
    out.extend(&chars[start..end]);
    if end < chars.len() {
        out.push('…');
    }
    Some(out)
}

/// Byte offset of `name` in `line` as a whole word: a call (`name(`) first, else the first.
pub(crate) fn word_at(line: &str, name: &str) -> Option<usize> {
    let w = |ch: Option<char>| ch.is_some_and(|ch| ch.is_alphanumeric() || ch == '_');
    let mut from = 0;
    let mut first = None;
    while let Some(i) = line[from..].find(name).map(|i| i + from) {
        let after = &line[i + name.len()..];
        if !w(line[..i].chars().next_back()) && !w(after.chars().next()) {
            if after.trim_start().starts_with('(') {
                return Some(i);
            }
            first = first.or(Some(i));
        }
        from = i + name.len();
    }
    first
}

/// Most files listed by path:line when an answer names files it could not resolve.
const MENTION_FILES: usize = 15;

/// `  path:line | code` for the lines (two per file at most) of `files` naming `name`.
fn mention_rows(root: &std::path::Path, files: &[String], name: &str) -> Vec<String> {
    let mut src = SrcLines::new(root, true);
    let mut out = vec![];
    for f in files {
        let Some(text) = src.text(f) else { continue };
        let hits: Vec<(usize, String)> =
            text.iter().enumerate().filter_map(|(i, l)| clip_around(l.trim(), name).map(|c| (i + 1, c))).take(2).collect();
        out.extend(hits.into_iter().map(|(n, code)| format!("  {f}:{n} | {code}")));
    }
    out
}

/// Code rows (`   :line | code`) and inline code (`  :line Caller c:h | code`) ride along only
/// when the whole answer with them fits the budget. Otherwise the rows are locations only, as
/// before, and a last line names the budget that shows the code, when there is one (at most
/// 4000 tokens); a larger budget never shows less.
fn fit_code(lines: &mut Vec<String>, budget: usize) {
    // The accounting line goes in front afterwards: room for it is kept, the same on every page.
    let room = (budget.clamp(32, 4000) * 4).saturating_sub(64 + HEAD_RESERVE);
    let size = |v: &[String]| v.iter().map(|l| l.len() + 1).sum::<usize>();
    let full = size(lines);
    if full <= room {
        return;
    }
    let mut plain: Vec<String> = lines.iter().filter(|l| !(l.starts_with("   :") && l.contains(" | "))).cloned().collect();
    for l in plain.iter_mut().filter(|l| l.starts_with("  :")) {
        if let Some((a, _)) = l.split_once(" | ") {
            *l = a.to_string();
        }
    }
    if size(&plain) == full {
        return;
    }
    // The smallest budget whose room holds the answer with code.
    let need = (full + 64 + HEAD_RESERVE).div_ceil(4);
    // Near the top, so the first page carries it.
    plain.insert(
        plain.len().min(2),
        if need <= 4000 {
            format!("code left out to fit the budget; budget={need} shows it")
        } else {
            "code left out: the answer is too long to carry it; fox_read target=<handle> shows one site's code".to_string()
        },
    );
    *lines = plain;
}

/// A guess among more same-name definitions than this says nothing about which one is meant
/// (`response.close()` with dozens of `close` methods): counted, not listed.
pub(crate) const WEAK_GUESS: i64 = 8;

/// What an answer lists: its lines, the linked definitions, how to count, and how many calls are
/// guesses and go to the only definition.
type Ledger = (HashSet<account::Line>, Vec<i64>, account::Mode, (usize, usize));

/// Each calling file's imports, read once per file: a guess whose target's type or module the
/// caller imports by name (`from scrapy.extensions.memdebug import MemoryDebugger`, then
/// `ext.spider_closed()`) is no weak guess. A shared module stem (`conn`) says nothing.
#[derive(Default)]
struct FileImportNames(HashMap<String, (HashSet<String>, Vec<String>)>);

impl FileImportNames {
    fn reach(&mut self, c: &Connection, pid: i64, from: &str, target_path: &str, target_parent: Option<&str>) -> Result<bool> {
        if !self.0.contains_key(from) {
            let mut q = c.prepare_cached("SELECT name, via FROM ts_ref WHERE project_id = ?1 AND path = ?2 AND kind = 'import'")?;
            let (mut names, mut modules) = (HashSet::new(), vec![]);
            for (name, via) in q.query_map(params![pid, from], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)))?.flatten()
            {
                for n in std::iter::once(name).chain(via) {
                    let n = n.trim_matches('"');
                    names.extend(n.rsplit(['.', '/', ':']).next().map(str::to_string));
                    // A module of two or more parts (`scrapy.extensions.memdebug`, `pkg/b/stats`).
                    let m = n.trim_start_matches('.').replace('.', "/");
                    if m.contains('/') {
                        modules.push(m);
                    }
                }
            }
            self.0.insert(from.to_string(), (names, modules));
        }
        let (names, modules) = &self.0[from];
        let ty = target_parent.map(|p| p.rsplit('.').next().unwrap_or(p)).unwrap_or("");
        let stem = target_path.rsplit_once('.').map_or(target_path, |x| x.0);
        let ends = |a: &str, b: &str| a == b || a.ends_with(b) && a[..a.len() - b.len()].ends_with('/');
        Ok(!ty.is_empty() && names.contains(ty) || modules.iter().any(|m| ends(stem, m)))
    }
}

/// A guess among more than [`WEAK_GUESS`] candidates with no receiver named like the target's
/// type (`router.match()` for `Router.match` is informative; `response.close()` is not).
pub(crate) fn is_weak(amb: i64, recv: bool, via: Option<&str>, target_parent: Option<&str>) -> bool {
    if amb <= WEAK_GUESS {
        return false;
    }
    let ty = target_parent.map(|p| p.rsplit('.').next().unwrap_or(p)).unwrap_or("");
    !(recv && via.is_some_and(|v| crate::tsindex::SELF_NAMES.contains(&v) || !ty.is_empty() && crate::tsindex::via_match(v, ty) > 0))
}

/// The warning for weak guesses left out: they may be real.
fn weak_left_out(n: usize) -> String {
    let (calls, were) = if n == 1 { ("1 call", "was") } else { (&*format!("{n} calls"), "were") };
    format!("{calls} guessed among many same-name definitions {were} left out; confirm the ones that matter")
}

/// `, N weak guesses left out` for a header, or nothing.
fn weak_note(weak: usize) -> String {
    match weak {
        0 => String::new(),
        1 => ", 1 weak guess left out".into(),
        n => format!(", {n} weak guesses left out"),
    }
}

/// One `may be incomplete` line when precise (SCIP) references in files `listed` leaves out go to
/// a method `top` overrides or that overrides it: a call resolved there may still run `top`, and
/// the completeness check counts such files as settled. Only stores with an import have them.
fn dispatched_elsewhere(c: &Connection, p: &Project, top: &TSym, listed: &HashSet<String>) -> Result<Option<String>> {
    let pid = p.id;
    if !crate::scip::active(c, pid) {
        return Ok(None);
    }
    let mut q = c.prepare_cached(
        "SELECT DISTINCT path, dst FROM ts_ref WHERE project_id = ?1 AND name = ?2 AND amb < 0 AND dst != ?3 AND dst != 0 AND kind = 'call'",
    )?;
    let rows: Vec<(String, i64)> = q
        .query_map(params![pid, top.name, top.id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?
        .flatten()
        .filter(|(path, _)| !listed.contains(path))
        .collect();
    if rows.is_empty() {
        return Ok(None);
    }
    let d = dispatch(c, p, top)?;
    let related: HashMap<i64, &TSym> = d.up.iter().chain(&d.down).map(|s| (s.id, s)).collect();
    let mut files: BTreeSet<&str> = BTreeSet::new();
    let mut via: BTreeSet<String> = BTreeSet::new();
    for (path, dst) in &rows {
        if let Some(s) = related.get(dst) {
            files.insert(path);
            via.insert(s.qname());
        }
    }
    if files.is_empty() {
        return Ok(None);
    }
    let n = files.len();
    let shown: Vec<&str> = files.iter().take(5).copied().collect();
    let more = if n > shown.len() { format!(", +{} more", n - shown.len()) } else { String::new() };
    Ok(Some(format!(
        "may be incomplete: calls in {n} file{} resolve to {}, which may dispatch here: {}{more}",
        if n == 1 { "" } else { "s" },
        via.into_iter().collect::<Vec<_>>().join(", "),
        shown.join(", ")
    )))
}

/// The head line and, for at most [`MENTION_FILES`] files, the `path:line | code` rows of files
/// naming `name` that an answer does not resolve.
fn mentions(p: &Project, name: &str, files: &[String], lead: &str, why: &str) -> (Option<String>, Vec<String>) {
    let n = files.len();
    if n == 0 {
        return (None, vec![]);
    }
    let s = if n == 1 { "" } else { "s" };
    if n > MENTION_FILES {
        return (Some(format!("{lead}: `{name}` is also named in {n} other file{s}, {why}")), vec![]);
    }
    let mut rows = mention_rows(&p.root, files, name);
    if !rows.is_empty() {
        rows.insert(0, "unresolved mentions:".into());
    }
    (Some(format!("{lead}: `{name}` is also named in {n} other file{s}, {why}; unresolved mentions at the end")), rows)
}

/// Files naming `top` that an answer listing `listed` leaves out, sorted.
fn unlisted_files(c: &Connection, pid: i64, top: &TSym, listed: &HashSet<String>, calls_only: bool) -> Result<Vec<String>> {
    let name = top.name.as_str();
    let mut skip: HashSet<String> = listed.clone();
    skip.insert(top.path.clone());
    // Files with an occurrence that may be ours, and files whose references all go elsewhere.
    let (mut open, mut closed): (HashSet<String>, HashSet<String>) = Default::default();
    let mut q = c.prepare_cached("SELECT path, dst, amb, kind FROM ts_ref WHERE project_id = ?1 AND name = ?2 AND kind != 'import'")?;
    for (path, dst, amb, kind) in q
        .query_map(params![pid, name], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?, r.get::<_, String>(3)?)))?
        .flatten()
    {
        if dst == top.id && (!calls_only || kind == "call") {
            skip.insert(path);
        } else if dst != 0 && dst != top.id && amb <= 0 {
            closed.insert(path);
        } else {
            open.insert(path);
        }
    }
    // Files holding the name as a whole word anywhere (file-scope initializers, macro bodies,
    // comments), except those that define a same-name symbol of their own or whose references
    // of it all go elsewhere. A store still owing its first word pass falls back to symbol text.
    if name.chars().all(|ch| ch.is_alphanumeric() || ch == '_') {
        let mut d = c.prepare_cached(
            "SELECT path, name FROM node INDEXED BY node_sym_name WHERE project_id = ?1 AND kind = 'symbol' AND name = ?2 COLLATE NOCASE AND source = 'treesitter'
               AND COALESCE(json_extract(meta,'$.k'), '') != 'field'",
        )?;
        // The words are matched case as typed, so only a definition of that exact name counts.
        let defs: HashSet<String> = d
            .query_map(params![pid, name], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
            .flatten()
            .filter(|(_, n)| n == name)
            .map(|(p, _)| p)
            .collect();
        let paths: Vec<String> = if crate::db::reindex_pending(c, pid) {
            body_paths(c, pid, name)?
        } else {
            let mut f = c.prepare_cached("SELECT path FROM fts_word WHERE fts_word MATCH ?1 AND project_id = ?2 LIMIT 50000")?;
            f.query_map(params![format!("words:\"{}\"", crate::tsindex::case_word(name)), pid], |r| r.get::<_, String>(0))?
                .flatten()
                .collect()
        };
        for path in paths {
            if !closed.contains(&path) && !defs.contains(&path) {
                open.insert(path);
            }
        }
    }
    // Code files only: documentation naming it is no use of it.
    let mut v: Vec<String> = open.into_iter().filter(|p| !skip.contains(p) && crate::lang::for_path(p).is_some()).collect();
    v.sort();
    Ok(v)
}

/// Files whose indexed symbol text holds `name` as a whole word, for a name of several parts
/// (a single word is also a part of longer names in that index).
pub(crate) fn body_paths(c: &Connection, pid: i64, name: &str) -> Result<Vec<String>> {
    let word: String = name.chars().filter(|ch| *ch != '_').collect::<String>().to_lowercase();
    if crate::search::ident_parts(name).len() < 2 {
        return Ok(vec![]);
    }
    let mut f = c.prepare_cached(
        "SELECT DISTINCT n.path FROM fts_body f JOIN node n ON n.id = f.rowid
         WHERE fts_body MATCH ?1 AND n.project_id = ?2 AND n.kind = 'symbol' AND n.source = 'treesitter' LIMIT 20000",
    )?;
    Ok(f.query_map(params![format!("body:\"{word}\""), pid], |r| r.get::<_, String>(0))?.flatten().collect())
}

/// C: the function-like macros whose body is one call of `top` (`#define abbrev_branch(n)
/// abbrev_ref(n, "refs/heads/")`), by id: a call of one runs `top`.
fn alias_macros(c: &Connection, top: &TSym) -> Result<HashMap<i64, String>> {
    if crate::lang::for_path(&top.path).is_none_or(|l| l.family != "c") {
        return Ok(HashMap::new());
    }
    let mut q = c.prepare_cached(
        "SELECT m.id, m.name FROM ts_ref r JOIN node m ON m.id = r.src
         WHERE r.dst = ?1 AND r.dst != 0 AND r.kind = 'call' AND r.amb <= 1 AND json_extract(m.meta,'$.k') = 'macro' AND m.lang = 'c'",
    )?;
    Ok(q.query_map([top.id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?.flatten().filter(|(id, _)| *id != top.id).collect())
}

/// ` guess 1 of N` after a site resolved by name among N same-name definitions; ` guess by
/// name` when the only candidate was taken on its name alone (a call through a receiver).
pub(crate) fn guess_note(amb: i64) -> String {
    match amb {
        a if a > 1 => format!(" guess 1 of {a}"),
        1 => " guess by name".into(),
        _ => String::new(),
    }
}

/// Emit `dir/` headers, then ` file (n)` and its rows, so no directory or path is repeated.
pub fn group_by_dir(files: impl Iterator<Item = (String, usize, Vec<String>)>, lines: &mut Vec<String>) {
    let mut cur_dir: Option<String> = None;
    for (path, n, rows) in files {
        let (dir, file) = match path.rsplit_once('/') {
            Some((d, f)) => (format!("{d}/"), f.to_string()),
            None => (String::new(), path.clone()),
        };
        if cur_dir.as_deref() != Some(dir.as_str()) {
            if !dir.is_empty() {
                lines.push(dir.clone());
            }
            cur_dir = Some(dir.clone());
        }
        lines.push(format!("{}{file} ({n})", if dir.is_empty() { "" } else { " " }));
        lines.extend(rows);
    }
}

pub(crate) fn rust_implementors(c: &Connection, pid: i64, target: &str, cursor: usize, budget: usize) -> Result<String> {
    let target = target.trim();
    let qualified = target.replace("::", ".");
    let mut candidates = if let Some(path) = target.strip_prefix("crate::") {
        crate::rusttrait::crate_traits(c, pid, path)?
    } else {
        resolve(c, pid, &qualified)?.into_iter().filter(|s| s.kind == "interface" && s.path.ends_with(".rs")).collect()
    };
    if let Some(leaf) = qualified.rsplit('.').next()
        && candidates.iter().any(|s| s.name == leaf)
    {
        candidates.retain(|s| s.name == leaf);
    }
    if !target.starts_with("crate::")
        && let Some((qualifier, _)) = qualified.rsplit_once('.')
        && let Some(first) = candidates.first()
    {
        let best = qual_matches(first, qualifier);
        candidates.retain(|s| qual_matches(s, qualifier) == best);
    }
    if candidates.len() > 1 {
        let mut lines = vec![format!("{} Rust traits match {target:?}; choose a qualified name or handle", candidates.len())];
        lines.extend(candidates.iter().map(TSym::row));
        return Ok(page(&lines, cursor, budget));
    }
    let Some(trait_decl) = candidates.first() else {
        return Ok(format!("no Rust trait matches {target:?}\n"));
    };
    let blocks = crate::rusttrait::implementors(c, pid, trait_decl)?;
    let mut lines = vec![format!("{} impl blocks for {}", blocks.len(), trait_decl.row())];
    lines.extend(blocks.iter().map(crate::rusttrait::Implementor::row));
    Ok(page(&lines, cursor, budget))
}

fn rust_trait_members(c: &Connection, owner: i64, name: &str) -> Result<Vec<TSym>> {
    let mut q = c.prepare_cached(&format!(
        "SELECT {COLS} FROM node n WHERE n.kind = 'symbol' AND n.name = ?1 AND json_extract(n.meta,'$.pid') = ?2 ORDER BY n.id"
    ))?;
    Ok(q.query_map(params![name, owner], map)?.collect::<rusqlite::Result<_>>()?)
}

pub(crate) fn rust_packet_crate_target(c: &Connection, pid: i64, path: &str) -> Result<Vec<TSym>> {
    let mut targets = crate::rusttrait::crate_types(c, pid, path, true)?;
    if let Some((owner, method)) = path.rsplit_once("::") {
        for owner in crate::rusttrait::crate_traits(c, pid, owner)? {
            targets.extend(rust_trait_members(c, owner.id, method)?.into_iter().filter(|s| s.kind == "method"));
        }
    }
    Ok(targets)
}

fn resolve_impact(c: &Connection, pid: i64, sym: &str) -> Result<Vec<TSym>> {
    if let Some(path) = sym.strip_prefix("crate::")
        && let Some((owner, method)) = path.rsplit_once("::")
    {
        let traits = crate::rusttrait::crate_traits(c, pid, owner)?;
        let [owner] = traits.as_slice() else { return Ok(vec![]) };
        return rust_trait_members(c, owner.id, method);
    }
    if sym.contains("::") {
        let path = sym.trim_start_matches("crate::").replace("::", ".");
        return Ok(resolve(c, pid, &path)?.into_iter().filter(|s| s.path.ends_with(".rs")).collect());
    }
    resolve(c, pid, sym)
}

fn rust_trait_owner(c: &Connection, method: &TSym) -> Result<Option<TSym>> {
    if method.kind != "method" || !method.path.ends_with(".rs") {
        return Ok(None);
    }
    Ok(c.query_row(
        &format!("SELECT {COLS} FROM node n JOIN node m ON n.id = json_extract(m.meta,'$.pid') WHERE m.id = ?1 AND json_extract(n.meta,'$.k') = 'interface'"),
        [method.id],
        map,
    ).optional()?)
}

pub(crate) fn rust_packet_impls(c: &Connection, pid: i64, target: &TSym) -> Result<Vec<crate::rusttrait::Implementor>> {
    if target.kind == "interface" {
        crate::rusttrait::implementors(c, pid, target)
    } else if let Some(owner) = rust_trait_owner(c, target)? {
        crate::rusttrait::implementors(c, pid, &owner)
    } else if is_type_kind(&target.kind) && target.kind != "module" {
        crate::rusttrait::type_impl_candidates(c, pid, &target.name)
    } else {
        Ok(vec![])
    }
}

pub(crate) fn rust_trait_impact(c: &Connection, pid: i64, sym: &str) -> Result<bool> {
    let Some(top) = resolve_impact(c, pid, sym.trim())?.into_iter().next() else { return Ok(false) };
    Ok(rust_trait_owner(c, &top)?.is_some())
}

/// Entry point: `fox code` when the symbol lives in the tree-sitter index.
pub fn run(c: &Connection, p: &Project, sym: &str, rel: &str, depth: usize, cursor: usize, budget: usize) -> Result<Option<String>> {
    let opts = CodeOpts { rel, depth, cursor, budget, fallback: false };
    run_with_graph(c, p, sym, &opts, None)
}

pub(crate) fn run_with_graph(
    c: &Connection,
    p: &Project,
    sym: &str,
    opts: &CodeOpts<'_>,
    mut graph: Option<&mut Graph>,
) -> Result<Option<String>> {
    let CodeOpts { rel, depth, cursor, budget, .. } = *opts;
    let sym = sym.trim();
    if rel == "outline" && (sym.contains('/') || crate::lang::for_path(sym).is_some()) && !sym.starts_with("c:") {
        return outline_file(c, p, sym.trim_start_matches("./"), cursor, budget);
    }
    let cands = if rel == "impact" { resolve_impact(c, p.id, sym)? } else { resolve(c, p.id, sym)? };
    let Some(top) = cands.first() else {
        let bare = sym.split('(').next().unwrap_or(sym);
        if sym.starts_with("c:") || bare.contains(['.', ':', '/']) {
            return Ok(None);
        }
        return name_only(c, p, bare, opts, graph);
    };
    if let Some(graph) = graph.as_deref_mut() {
        graph.matches.extend(cands.iter().map(TSym::location));
    }
    let mut lines: Vec<String> = vec![];
    let mut proofs = CallProofFreshness::new(c, &p.root);
    // A qualified target matched equally well by several definitions (vendored copies): say so.
    if let Some((qual, _)) = sym.split('(').next().unwrap_or(sym).rsplit_once('.')
        && cands.len() > 1
    {
        let q0 = qual_matches(top, qual);
        let tied = cands.iter().filter(|s| s.name == top.name && qual_matches(s, qual) == q0).count();
        if tied > 1 {
            lines.push(format!(
                "{tied} equally good matches for {sym:?}; using {} at {}, the first by path (name a longer path to pick another)",
                top.h(),
                top.path
            ));
        }
    }
    if cands.len() > 1 {
        let others: Vec<String> = cands.iter().skip(1).take(4).map(|s| format!("{} {}", s.h(), s.qname())).collect();
        lines.push(format!("{} matches; others: {}{}", cands.len(), others.join(", "), if cands.len() > 5 { ", ..." } else { "" }));
    }
    // Rows that go last: files naming the target that the answer could not resolve.
    let mut tail: Vec<String> = vec![];
    // The accounting of every line naming it (`callers`, `refs`, `impact`).
    let mut ledger: Option<Ledger> = None;
    let mut dynamic_callers = None;
    match rel {
        "callers" | "refs" | "impact" if top.kind == crate::tsindex::FIELD => {
            // A field is no reference target: its reads and writes are not resolved, so the
            // answer is the files that name it, never a confident 0.
            lines.push(format!("{rel} of {}", top.row()));
            // Its own file first (the definition line left out), then the other files naming it.
            let mut src = SrcLines::new(&p.root, true);
            let own: Vec<String> = src
                .text(&top.path)
                .map(|t| {
                    t.iter()
                        .enumerate()
                        .filter(|(i, _)| *i as i64 + 1 != top.line)
                        .filter_map(|(i, l)| clip_around(l.trim(), &top.name).map(|code| format!("  {}:{} | {code}", top.path, i + 1)))
                        .take(5)
                        .collect()
                })
                .unwrap_or_default();
            let files = unlisted_files(c, p.id, top, &HashSet::new(), false)?;
            let lead = "field uses are not tracked (reads and writes are not resolved)";
            let (head, rows) = mentions(p, &top.name, &files, lead, "by name");
            if let Some(graph) = graph.as_deref_mut() {
                graph.coverage.notes.push(head.as_deref().unwrap_or(lead).into());
            }
            match head {
                Some(h) => lines.push(h),
                None if !own.is_empty() => lines.push(format!("{lead}; lines in its own file that name it at the end")),
                None => lines.push(format!(
                    "{lead}; the index finds no line naming `{}` besides its definition, which does not mean it is unused (it may be reached by another name); Grep can confirm",
                    top.name
                )),
            }
            if !own.is_empty() {
                tail.push("mentions in its own file:".into());
                tail.extend(own);
            }
            tail.extend(rows);
        }
        "callers" | "refs" => {
            let calls = rel == "callers" && is_callable_kind(&top.kind);
            lines.push(format!("{rel} of {}", top.row()));
            let at = lines.len();
            // C: calls through a macro whose body is one call of the target count as its calls.
            let macros = if calls { alias_macros(c, top)? } else { HashMap::new() };
            let Sites { count: n, files, lines: at_lines, guessed, only, stale, weak, every } =
                sites(&mut proofs, p, top, &macros, calls, &mut lines, graph.as_deref_mut())?;
            let g = match (guessed, stale) {
                (0, _) => String::new(),
                (n, 0) => format!(", {n} guessed by name"),
                (n, s) if n == s => format!(", {n} guessed from a stale index"),
                (n, s) => format!(", {n} guessed ({s} from a stale index)"),
            } + &if only > 0 { format!(", {only} by only definition") } else { String::new() }
                + &every_note(every)
                + &weak_note(weak);
            lines.insert(at, format!("{n} {} in {} files{g}", if calls { "call sites" } else { "refs" }, files.len()));
            let warning = if weak > 0 {
                Some(format!("may be incomplete: {}", weak_left_out(weak)))
            } else {
                dispatched_elsewhere(c, p, top, &files)?
            };
            let incomplete = warning.is_some();
            if let Some(warning) = warning {
                if let Some(graph) = graph.as_deref_mut() {
                    graph.coverage.notes.push(warning.clone());
                }
                lines.insert(at + 1, warning);
            }
            if calls && crate::lang::for_path(&top.path).is_some_and(|l| matches!(l.family, "js" | "python")) {
                dynamic_callers = Some((at, n > 0 && guessed + only == 0 && !incomplete));
            }
            let mode = if calls { account::Mode::Calls } else { account::Mode::Refs };
            ledger = Some((at_lines, vec![], mode, (guessed, only)));
        }
        "callees" => {
            let mut q = c.prepare_cached(&format!(
                "SELECT {COLS}, r.line, r.amb, r.path, r.project_id, r.via, r.rtype, r.recv FROM ts_ref r JOIN node n ON n.id = r.dst
                 WHERE r.src = ?1 AND r.src != 0 AND r.kind = 'call' ORDER BY n.path, n.line, n.id, r.line"
            ))?;
            let mut proofs = CallProofFreshness::new(c, &p.root);
            // Each with its lines, its ambiguity, and whether it is the only definition of its name.
            let mut v: Vec<(TSym, String, i64, bool)> = Vec::new();
            for (target, line, amb, path, pid, via, rtype, recv) in q
                .query_map([top.id], |r| {
                    Ok((
                        map(r)?,
                        r.get::<_, i64>(7)?,
                        r.get::<_, i64>(8)?,
                        r.get::<_, String>(9)?,
                        r.get::<_, i64>(10)?,
                        r.get::<_, Option<String>>(11)?,
                        r.get::<_, Option<String>>(12)?,
                        r.get::<_, bool>(13)?,
                    ))
                })?
                .flatten()
            {
                let indexed = amb;
                let amb = proofs.ambiguity(&path, pid, target.id, via.as_deref(), rtype.as_deref(), amb);
                let call = crate::onlydef::Call {
                    path: &path,
                    src: top.id,
                    dst: target.id,
                    indexed,
                    recv,
                    via: via.as_deref(),
                    rtype: rtype.as_deref(),
                };
                let only = proofs.only_definition(pid, &call, amb);
                if let Some((_, at, a, all)) = v.last_mut().filter(|x| x.0.id == target.id) {
                    at.push(',');
                    at.push_str(&line.to_string());
                    *a = (*a).min(amb);
                    *all |= only;
                } else {
                    v.push((target, line.to_string(), amb, only));
                }
            }
            // A target counts as a guess only when every call to it was resolved by name alone.
            let guessed = v.iter().filter(|x| x.2 > 0 && !x.3).count();
            lines.push(format!("callees of {}", top.row()));
            let g = if guessed > 0 { format!(", {guessed} guessed by name") } else { String::new() };
            lines.push(format!("{} callees (project symbols){g}", v.len()));
            let mut by: BTreeMap<String, Vec<String>> = BTreeMap::new();
            for (s, at, amb, only) in v {
                by.entry(s.path.clone()).or_default().push(format!(
                    "  :{} {} {} {} @{at}{}",
                    s.line,
                    s.kind,
                    s.qname(),
                    s.h(),
                    if amb > 0 && only { Guess::Only.mark() } else { guess_note(amb) }
                ));
            }
            group_by_dir(by.into_iter().map(|(p, rows)| (p, rows.len(), rows)), &mut lines);
        }
        "outline" => {
            let target = if is_type_kind(&top.kind) {
                top.clone()
            } else {
                // A member: outline its type.
                c.query_row(
                    &format!("SELECT {COLS} FROM node n WHERE n.id = (SELECT json_extract(meta,'$.pid') FROM node WHERE id = ?1)"),
                    [top.id],
                    map,
                )
                .unwrap_or_else(|_| top.clone())
            };
            let mut q = c.prepare_cached(&format!(
                "SELECT {COLS} FROM node n WHERE n.kind = 'symbol' AND json_extract(n.meta, '$.pid') = ?1 ORDER BY n.line"
            ))?;
            let v: Vec<TSym> = q.query_map([target.id], map)?.flatten().collect();
            lines.push(format!("outline {}  ({} members)", target.row(), v.len()));
            lines.extend(v.iter().map(|m| format!(" {} {} {} {}", m.line, m.kind, m.name, m.h())));
        }
        "src" => {
            let Some(text) = crate::guard::read_text(&p.root, &top.path, 4 << 20, false) else { bail!("cannot read {}", top.path) };
            lines.push(format!("~{} {}:{}-{}", top.h(), top.path, top.line, top.end_line));
            let first = (top.line as usize).saturating_sub(1);
            for (i, l) in text.lines().enumerate().take(top.end_line.max(top.line) as usize).skip(first) {
                lines.push(format!("{}\t{}", i + 1, clip(l, 220)));
            }
        }
        "impact" => {
            let (d1, only, implementations) = impact(&mut proofs, p, top, depth, &mut lines, graph.as_deref_mut())?;
            ledger = Some((d1, implementations, account::Mode::Impact, (0, only)));
        }
        "overrides" if is_callable_kind(&top.kind) => method_overrides(c, p, top, &mut lines)?,
        "conforms" | "subtypes" | "extensions" | "overrides" => {
            // Supertype references (`reference.implementation` / `reference.class`) resolved to this type.
            lines.push(format!("{rel} of {}", top.row()));
            let mut q = c.prepare_cached(&format!(
                "SELECT DISTINCT {COLS} FROM ts_ref r JOIN node n ON n.id = r.src WHERE r.dst = ?1 AND r.dst != 0 AND r.kind IN ('ref', 'impl') AND json_extract(n.meta,'$.k') IN ('class','interface','object','struct','enum','trait') ORDER BY n.path, n.line"
            ))?;
            let v: Vec<TSym> = q.query_map([top.id], map)?.flatten().collect();
            lines.push(format!("{} types reference it", v.len()));
            lines.extend(v.iter().map(TSym::row));
        }
        _ => bail!("unsupported --rel {rel}"),
    }
    lines.extend(tail);
    lines.push("~ tree-sitter, name-resolved".into());
    let accounting = if let Some((at_lines, linked, mode, guessed)) = ledger {
        Some((account::account(c, p, &top.name, Some(top), &at_lines, &linked, mode)?, guessed))
    } else {
        None
    };
    if let Some((l, _)) = &accounting
        && let Some((at, proved)) = dynamic_callers
    {
        let certain = proved && l.complete() && proofs.stale.is_empty();
        lines[at].push_str(if certain { ", certain" } else { ", likely" });
    }
    if budget != usize::MAX && matches!(rel, "callers" | "refs" | "impact") {
        fit_code(&mut lines, budget);
    }
    if let Some((l, guessed)) = accounting {
        let head = l
            .head_with_stale(guessed.0, guessed.1, &proofs.stale)
            .unwrap_or_else(|| format!("no line names `{}` in the indexed code", top.name));
        if let Some(graph) = graph {
            graph.stale = l.is_stale() || !proofs.stale.is_empty();
            graph.coverage.complete =
                !graph.stale && l.complete() && graph.coverage.notes.is_empty() && !graph.edges.iter().any(Edge::is_guessed);
            graph.coverage.notes.insert(0, head.clone());
        }
        lines.insert(0, head);
        ledger_rows(&mut lines, &l);
    }
    if budget == usize::MAX {
        return Ok(Some(lines.join("\n") + "\n"));
    }
    Ok(Some(page(&lines, cursor, budget)))
}

/// The ledger's few listed rows (imports, declarations, some unresolved lines), before the
/// answer's last line.
fn ledger_rows(lines: &mut Vec<String>, l: &account::Ledger) {
    let rows = l.tail();
    let at = lines.len().saturating_sub(1);
    lines.splice(at..at, rows);
}

/// No definition of `name` is indexed: when grep would find it, the lines naming it, by group.
fn name_only(c: &Connection, p: &Project, name: &str, opts: &CodeOpts<'_>, graph: Option<&mut Graph>) -> Result<Option<String>> {
    let CodeOpts { rel, cursor, budget, .. } = *opts;
    if !matches!(rel, "callers" | "refs" | "impact") {
        return Ok(None);
    }
    let l = account::account(c, p, name, None, &HashSet::new(), &[], account::Mode::Name)?;
    let Some(head) = l.head() else { return Ok(None) };
    if let Some(graph) = graph {
        graph.stale = l.is_stale();
        graph.coverage.notes.push(format!("{rel} of `{name}`: no indexed definition"));
        graph.coverage.notes.push(head.clone());
    }
    let mut lines = vec![head, format!("{rel} of `{name}`: no indexed definition"), "~ tree-sitter, by name".to_string()];
    ledger_rows(&mut lines, &l);
    Ok(Some(page(&lines, cursor, budget)))
}

/// Deepest chain of named supertypes `overrides` follows (Field -> DateField -> DateTimeField ...).
const OVERRIDE_STEPS: usize = 8;

/// `overrides` of a method: the methods it overrides (same name, in a supertype) and its
/// overrides (same name, in a subtype at any depth). Go has no inheritance: the interface
/// methods a method implements, or an interface method's implementations, by method set.
fn method_overrides(c: &Connection, p: &Project, top: &TSym, lines: &mut Vec<String>) -> Result<()> {
    let pid = p.id;
    lines.push(format!("overrides of {}", top.row()));
    let (mut up, mut down, mut capped) = (vec![], vec![], None);
    if crate::lang::for_path(&top.path).is_some_and(|l| l.family == "go" || l.name == "c") {
        let d = dispatch(c, p, top)?;
        (up, down, capped) = (d.up, d.down, d.capped);
    } else if top.parent.as_deref().is_some_and(|p| !p.is_empty()) {
        let mut owners = Owners::default();
        if let Some(owner) = owner_type(c, pid, top, &mut owners)? {
            let ups = related_types_n(c, owner.id, true, OVERRIDE_STEPS)?;
            let downs = related_types_n(c, owner.id, false, OVERRIDE_STEPS)?;
            let mut q = c.prepare_cached(&format!(
                "SELECT {COLS}, {SYM_PID} FROM node n INDEXED BY node_sym_name
                 WHERE n.project_id = ?1 AND n.kind = 'symbol' AND n.source = 'treesitter' AND n.name = ?2 COLLATE NOCASE
                   AND COALESCE(json_extract(n.meta,'$.k'), '') != 'field'
                 ORDER BY n.path, n.line LIMIT {DISPATCH_SAME_MAX}"
            ))?;
            let fam = |p: &str| crate::lang::for_path(p).map(|l| l.family).unwrap_or("");
            let same: Vec<(TSym, i64)> = q.query_map(params![pid, top.name], |r| Ok((map(r)?, r.get::<_, i64>(7)?)))?.flatten().collect();
            if same.len() >= DISPATCH_SAME_MAX {
                capped = Some(format!("partial: checked the first {DISPATCH_SAME_MAX} same-name methods; the rest may override it too"));
            }
            for (s, spid) in same {
                if s.name != top.name || s.id == top.id || fam(&s.path) != fam(&top.path) || !is_callable_kind(&s.kind) {
                    continue;
                }
                let t = if spid != 0 { Some(spid) } else { owner_type(c, pid, &s, &mut owners)?.map(|t| t.id) };
                match t {
                    Some(t) if ups.contains(&t) => up.push(s),
                    Some(t) if downs.contains(&t) => down.push(s),
                    _ => {}
                }
            }
        }
    }
    lines.extend(up.iter().map(|m| format!("overrides {}", m.row())));
    lines.push(format!("{} override{}", down.len(), if down.len() == 1 { "" } else { "s" }));
    lines.extend(capped);
    down.sort_by(|a, b| (&a.path, a.line).cmp(&(&b.path, b.line)));
    lines.extend(down.iter().map(TSym::row));
    Ok(())
}

/// Most dependents the impact walk collects before it stops.
const IMPACT_CAP: usize = 5000;
/// Deepest level the impact walk goes to, whatever depth is asked for.
const IMPACT_MAX_DEPTH: usize = 4;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Guess {
    /// Not proven, but the project has one definition of the name and nothing points elsewhere.
    Only,
    Stale,
    Caller,
    Name(i64),
}

impl Guess {
    fn mark(self) -> String {
        match self {
            Guess::Only => " only definition".into(),
            Guess::Stale => " guess (stale index)".into(),
            Guess::Caller => " guess (via a guessed caller)".into(),
            Guess::Name(n) => guess_note(n),
        }
    }
}

/// Rows from which the header holds the details of a guess that all rows share.
const EVERY_ROW_MIN: usize = 3;

/// The guess that every row of an answer is, if they are all the same one.
fn every_row(guesses: impl Iterator<Item = Option<Guess>>) -> Option<Guess> {
    let guesses: Vec<_> = guesses.collect();
    let first = *guesses.first()?;
    (guesses.len() >= EVERY_ROW_MIN && guesses.iter().all(|g| *g == first)).then_some(first).flatten()
}

/// The detail that a header's count of guesses does not say yet.
fn every_note(every: Option<Guess>) -> String {
    match every {
        Some(Guess::Name(n)) if n > 1 => format!(" (each 1 of {n})"),
        _ => String::new(),
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct EdgeEvidence {
    guess: Option<Guess>,
    scip: bool,
}

impl EdgeEvidence {
    fn new(amb: i64, scip: bool, stale: bool) -> Self {
        let guess = if stale { Some(Guess::Stale) } else { (amb > 0).then_some(Guess::Name(amb)) };
        Self { guess, scip }
    }

    fn through(self, previous: Self) -> Self {
        let guess = if self.guess == Some(Guess::Stale) || previous.guess == Some(Guess::Stale) {
            Some(Guess::Stale)
        } else {
            match (self.guess, previous.guess) {
                (None | Some(Guess::Only), Some(Guess::Only)) => Some(Guess::Only),
                (None | Some(Guess::Only), Some(_)) => Some(Guess::Caller),
                (own, _) => own,
            }
        };
        Self { guess, scip: self.scip || previous.scip }
    }

    /// The evidence of a call that goes to the only definition of its name.
    fn or_only(self, only: bool) -> Self {
        Self { guess: if only && self.guess == Some(Guess::Name(1)) { Some(Guess::Only) } else { self.guess }, ..self }
    }

    fn edge(self, location: Location, code: Option<String>, depth: usize) -> Edge {
        Edge::new(location, code, self.guess.is_some(), self.resolver(), depth).only_definition(self.guess == Some(Guess::Only))
    }

    /// The mark of a row. A guess always says so on its own row; the header holds the details
    /// that every row shares.
    fn mark(self, every: Option<Guess>) -> String {
        match (self.guess, every) {
            (None, _) => String::new(),
            (Some(guess), Some(_)) if guess != Guess::Only => " guess".into(),
            (Some(guess), _) => guess.mark(),
        }
    }

    fn rank(self) -> (bool, bool, bool) {
        (self.guess.is_none(), self.guess == Some(Guess::Only), self.scip)
    }

    fn resolver(self) -> &'static str {
        if self.scip { "scip" } else { "tree-sitter" }
    }
}

#[derive(Default)]
struct ImpactUse {
    evidence: EdgeEvidence,
    line: Option<i64>,
    dispatch: Option<String>,
}

impl ImpactUse {
    fn prefer(&mut self, other: Self) {
        let rank = |site: &Self| (site.evidence.guess.is_none(), site.dispatch.is_none(), site.evidence.scip);
        if rank(&other) > rank(self) {
            *self = other;
        }
    }
}

#[derive(Default)]
struct Level {
    syms: Vec<i64>,
    tops: BTreeMap<String, BTreeMap<i64, ImpactUse>>,
}
/// `impact`: what depends on `top`, level by level. A use outside any definition (file top level)
/// makes its file a dependent; it has no symbol to expand further. Lines starting `partial` say
/// where the answer may be missing something: names used in files it does not list, dependents
/// found only through name guesses, or a walk that stopped early.
/// Returns the lines its d1 rows stand for, how many go to the only definition of the name, and the
/// implementations it lists at d1.
fn impact(
    proofs: &mut CallProofFreshness<'_>,
    p: &Project,
    top: &TSym,
    depth: usize,
    lines: &mut Vec<String>,
    mut graph: Option<&mut Graph>,
) -> Result<(HashSet<account::Line>, usize, Vec<i64>)> {
    let (c, pid, root) = (proofs.db, p.id, proofs.root);
    let top_stale = proofs.file_stale(pid, &top.path);
    let mut uses = HashMap::from([(top.id, ImpactUse { evidence: EdgeEvidence::new(0, false, top_stale), ..ImpactUse::default() })]);
    let mut top_seen: HashSet<String> = HashSet::new();
    let mut top_proven = HashSet::new();
    let mut top_guesses = HashMap::new();
    let mut frontier = vec![top.id];
    let mut levels: Vec<Level> = vec![];
    // Dispatch: calls to the methods `top` implements count as calls to it; implementations of
    // `top` are first-level dependents.
    let t0 = std::time::Instant::now();
    let dsp = dispatch(c, p, top)?;
    crate::tsindex::trace("impact: dispatch", t0);
    let t_walk = std::time::Instant::now();
    let up: HashMap<i64, &TSym> = dsp.up.iter().map(|m| (m.id, m)).collect();
    let dynamic = matches!(crate::lang::for_path(&top.path).map(|l| l.family), Some("python" | "js"));
    // Dependents reached only through a guessed call to an interface or base method: listed,
    // not followed (a guess through dispatch must not multiply).
    let mut leaf: HashMap<i64, bool> = HashMap::new();
    // Dependents (or top-level files) whose only link so far is a weak guess.
    let mut weak: HashSet<(i64, String, usize)> = HashSet::new();
    let mut parents: HashMap<i64, (String, Option<String>)> = HashMap::new();
    let mut imports = FileImportNames::default();
    let mut python_proof_current = None;
    let mut functions: HashMap<i64, bool> = HashMap::new();
    let mut first = Level::default();
    for (methods, up) in [(&dsp.up, true), (&dsp.down, false)] {
        for m in methods {
            let stale = top_stale | proofs.file_stale(pid, &m.path);
            let evidence = EdgeEvidence::new(i64::from(dsp.guessed.contains(&m.id)), false, stale);
            let dispatch = (!up).then(|| format!(" implements {}", top.qname()));
            if uses.insert(m.id, ImpactUse { evidence, line: None, dispatch }).is_none() {
                if up {
                    frontier.push(m.id);
                } else {
                    first.syms.push(m.id);
                }
            }
        }
    }
    let mut d1_paths: HashSet<String> = dsp.down.iter().map(|m| m.path.clone()).collect();
    // The lines the d1 rows stand for.
    let mut d1_lines: HashSet<(String, i64)> = HashSet::new();
    let mut d1_only: HashSet<(String, i64)> = HashSet::new();
    let max = depth.clamp(1, IMPACT_MAX_DEPTH);
    let mut cut = None;
    for d in 0..max {
        if frontier.is_empty() {
            break;
        }
        if uses.len() > IMPACT_CAP {
            cut = Some(format!("partial at d{}: stopped after {IMPACT_CAP} dependents", d + 1));
            break;
        }
        let ids = frontier.iter().map(i64::to_string).collect::<Vec<_>>().join(",");
        let mut q = c.prepare(&format!(
            "SELECT src, dst, amb, path, line, kind, recv, via, project_id, rtype FROM ts_ref WHERE dst != 0 AND dst IN ({ids}) AND (src != 0 OR kind != 'import') ORDER BY path, line"
        ))?;
        let mut lvl = if d == 0 { std::mem::take(&mut first) } else { Level::default() };
        let mut found: HashMap<i64, ImpactUse> = HashMap::new();
        let mut new = 0;
        let mut tops: BTreeMap<String, BTreeMap<i64, ImpactUse>> = BTreeMap::new();
        for (src, dst, amb, path, line, kind, recv, rvia, ref_pid, rtype) in q
            .query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, bool>(6)?,
                    r.get::<_, Option<String>>(7)?,
                    r.get::<_, i64>(8)?,
                    r.get::<_, Option<String>>(9)?,
                ))
            })?
            .flatten()
        {
            if proofs.gone(&path) {
                continue;
            }
            let scip = amb < 0;
            let indexed = amb;
            let amb = if kind == "call" { proofs.ambiguity(&path, ref_pid, dst, rvia.as_deref(), rtype.as_deref(), amb) } else { amb };
            if amb > WEAK_GUESS && {
                let (dpath, parent) =
                    parents.entry(dst).or_insert_with(|| by_id(c, dst).map(|t| (t.path, t.parent)).unwrap_or_default()).clone();
                is_weak(amb, recv, rvia.as_deref(), parent.as_deref()) && !imports.reach(c, pid, &path, &dpath, parent.as_deref())?
            } {
                if src == 0 || !uses.contains_key(&src) {
                    weak.insert((src, path.clone(), d));
                }
                continue;
            }
            let base = if d == 0 { up.get(&dst).copied() } else { None };
            if let Some(m) = base {
                // Only a call to the interface or base method may dispatch to `top`; a guessed one
                // in Python or JS only through `self`/`this` or a receiver named like the base type.
                let named = |v: &str| {
                    let ty = m.parent.as_deref().map(|p| p.rsplit('.').next().unwrap_or(p)).unwrap_or("");
                    crate::tsindex::SELF_NAMES.contains(&v) || crate::tsindex::via_match(v, ty) > 0
                };
                if kind != "call" || amb > 0 && dynamic && !(recv && rvia.as_deref().is_some_and(named)) {
                    continue;
                }
            }
            let stale = proofs.file_stale(ref_pid, &path);
            let amb = if kind == "call" && amb == 0 && path.ends_with(".py") {
                let proven = rvia.as_deref().is_some_and(crate::tsindex::python_calls::is_proof)
                    && *python_proof_current.get_or_insert_with(|| account::python_proof_current(c, p));
                i64::from(!proven)
            } else if kind == "ref" && amb == 0 && path.ends_with(".py") {
                // A function passed as a value: nothing shows that it is called.
                let function = match functions.entry(dst) {
                    std::collections::hash_map::Entry::Occupied(known) => *known.get(),
                    std::collections::hash_map::Entry::Vacant(new) => *new.insert(by_id(c, dst).is_some_and(|t| is_callable_kind(&t.kind))),
                };
                i64::from(function)
            } else {
                amb
            };
            if d == 0 && src != 0 {
                let only = base.is_some() && amb > 0 && !stale;
                leaf.entry(src).and_modify(|x| *x &= only).or_insert(only);
            }
            let site = ImpactUse {
                evidence: EdgeEvidence::new(amb, scip, stale)
                    .or_only(
                        kind == "call" && base.is_none() && {
                            let call = crate::onlydef::Call {
                                path: &path,
                                src,
                                dst,
                                indexed,
                                recv,
                                via: rvia.as_deref(),
                                rtype: rtype.as_deref(),
                            };
                            proofs.only_definition(ref_pid, &call, amb)
                        },
                    )
                    .through(uses[&dst].evidence),
                line: Some(line),
                dispatch: base.map(|m| format!(" via {}", m.qname())),
            };
            if d == 0 {
                d1_paths.insert(path.clone());
                d1_lines.insert((path.clone(), line));
                if site.evidence.guess == Some(Guess::Only) {
                    d1_only.insert((path.clone(), line));
                }
            }
            if src == 0 {
                if top_seen.contains(&path)
                    && (site.evidence.guess.is_some() || top_proven.contains(&path) && !top_guesses.contains_key(&(path.clone(), line)))
                {
                    continue;
                }
                let at = tops.entry(path).or_default().entry(line);
                match at {
                    std::collections::btree_map::Entry::Occupied(mut e) => e.get_mut().prefer(site),
                    std::collections::btree_map::Entry::Vacant(e) => {
                        e.insert(site);
                    }
                }
                continue;
            }
            if src == top.id || up.contains_key(&src) {
                continue;
            }
            // A shorter guess can hide a proven route through a different caller.
            let seen = uses.get(&src);
            if seen.is_some_and(|old| old.evidence.guess.is_none() || site.evidence.guess.is_some()) {
                continue;
            }
            if seen.is_none() && !found.contains_key(&src) && uses.len() + new >= IMPACT_CAP {
                cut = Some(format!("partial at d{}: stopped after {IMPACT_CAP} dependents", d + 1));
                break;
            }
            match found.entry(src) {
                std::collections::hash_map::Entry::Occupied(mut e) => e.get_mut().prefer(site),
                std::collections::hash_map::Entry::Vacant(e) => {
                    new += usize::from(seen.is_none());
                    lvl.syms.push(src);
                    e.insert(site);
                }
            }
        }
        top_seen.extend(tops.keys().cloned());
        for (path, sites) in &tops {
            for (&line, site) in sites {
                let key = (path.clone(), line);
                if site.evidence.guess.is_some() {
                    top_guesses.insert(key, d);
                } else {
                    top_proven.insert(path.clone());
                    if let Some(previous) = top_guesses.remove(&key) {
                        levels[previous].tops.get_mut(path).unwrap().remove(&line);
                    }
                }
            }
        }
        lvl.tops = tops;
        uses.extend(found);
        frontier =
            lvl.syms.iter().copied().filter(|i| uses[i].evidence.guess.is_none() || !leaf.get(i).copied().unwrap_or(false)).collect();
        levels.push(lvl);
        if cut.is_some() {
            break;
        }
    }
    if cut.is_none() && depth > max && !frontier.is_empty() && has_dependents(c, &frontier, &uses, &top_seen)? {
        cut = Some(format!("partial at d{max}: dependents continue past depth {max}, the deepest walked"));
    }
    let mut reported = HashSet::new();
    for level in levels.iter_mut().rev() {
        level.syms.retain(|id| reported.insert(*id));
        level.tops.retain(|_, sites| !sites.is_empty());
    }
    let nsyms = reported.len();
    let nfiles = top_seen.len();
    let guesses = levels.iter().flat_map(|l| {
        l.syms.iter().map(|id| uses[id].evidence.guess).chain(l.tops.values().flat_map(|sites| sites.values().map(|s| s.evidence.guess)))
    });
    let (mut guessed, mut only, mut stale) = (0, 0, 0);
    for guess in guesses.flatten() {
        match guess {
            Guess::Stale => stale += 1,
            Guess::Only => only += 1,
            _ => guessed += 1,
        }
    }
    let mut g = if guessed > 0 { format!(", {guessed} through name guesses") } else { String::new() };
    if only > 0 {
        g.push_str(&format!(", {only} by only definition"));
    }
    if stale > 0 {
        g.push_str(&format!(", {stale} guessed from a stale index"));
    }
    let every = every_row(levels.iter().flat_map(|l| {
        l.syms.iter().map(|id| uses[id].evidence.guess).chain(l.tops.values().flat_map(|sites| sites.values().map(|s| s.evidence.guess)))
    }));
    g.push_str(&every_note(every));
    let f = if nfiles > 0 { format!(", {nfiles} files at top level") } else { String::new() };
    let weak: Vec<usize> = weak
        .iter()
        .filter(|(src, path, _)| if *src == 0 { !top_seen.contains(path) } else { !uses.contains_key(src) })
        .map(|x| x.2)
        .collect();
    let weak_n = weak.len();
    let g = g + &weak_note(weak_n);
    lines.push(format!(
        "impact of {}: {nsyms} symbols{f}; per depth {}{g}",
        top.row(),
        levels.iter().map(|l| (l.syms.len() + l.tops.len()).to_string()).collect::<Vec<_>>().join("/")
    ));
    // Every file the answer lists, at any depth.
    crate::tsindex::trace("impact: walk", t_walk);
    let syms: Vec<Vec<TSym>> = levels.iter().map(|l| l.syms.iter().filter_map(|i| by_id(c, *i)).collect()).collect();
    let mut listed = d1_paths;
    for (l, v) in levels.iter().zip(&syms) {
        listed.extend(l.tops.keys().cloned());
        listed.extend(v.iter().map(|s| s.path.clone()));
    }
    let t0 = std::time::Instant::now();
    let notes_start = lines.len();
    lines.extend(guessed_elsewhere(c, pid, &syms, &uses, &listed)?);
    crate::tsindex::trace("impact: guessed elsewhere", t0);
    lines.extend(cut);
    lines.extend(dsp.capped);
    if let Some(d) = weak.iter().min() {
        lines.push(format!("partial at d{}: {}", d + 1, weak_left_out(weak_n)));
    }
    if let Some(graph) = graph.as_deref_mut() {
        graph.coverage.notes.extend_from_slice(&lines[notes_start..]);
    }
    let mut src = SrcLines::new(root, nsyms <= CODE_SITES_MAX);
    for (d, (lvl, v)) in levels.iter().zip(syms).enumerate() {
        let depth = d + 1;
        lines.push(format!("d{depth}"));
        type ImpactRow = (i64, String, Vec<Edge>);
        let mut by: BTreeMap<String, Vec<ImpactRow>> = BTreeMap::new();
        for s in v {
            let site = &uses[&s.id];
            let proof = site.evidence;
            let mark = proof.mark(every) + site.dispatch.as_deref().unwrap_or("");
            let head = format!("  :{} {} {}{mark}", s.line, s.qname(), s.h());
            let use_line = site.line.filter(|_| d == 0);
            let (code, use_line) = match use_line.and_then(|u| src.line(&s.path, u, &top.name).map(|code| (code, u))) {
                Some((code, u)) => (Some(code), (u != s.line).then_some(u)),
                None if use_line == Some(s.line) => (None, None),
                None => (src.line(&s.path, s.line, &s.name), None),
            };
            let row = match (&code, use_line) {
                (Some(code), Some(u)) => format!("{head} | :{u} {code}"),
                _ => with_code(&head, code.as_deref()),
            };
            let edge = graph.as_ref().map(|_| proof.edge(s.location(), code, depth));
            by.entry(s.path.clone()).or_default().push((s.line, row, edge.into_iter().collect()));
        }
        for (path, sites) in &lvl.tops {
            for (&line, site) in sites {
                let proof = site.evidence;
                let mark = proof.mark(every) + site.dispatch.as_deref().unwrap_or("");
                let head = format!("  :{line} (top){mark}");
                let code = (d == 0).then(|| src.line(path, line, &top.name)).flatten();
                let row = with_code(&head, code.as_deref());
                let edge = graph.as_ref().map(|_| {
                    let location = Location::new(None, "(top)".into(), Some(path.clone()), line);
                    proof.edge(location, code, depth)
                });
                by.entry(path.clone()).or_default().push((i64::MAX, row, edge.into_iter().collect()));
            }
        }
        for (path, mut rows) in by {
            rows.sort_by_key(|r| r.0);
            lines.push(format!(" {path}"));
            for (_, row, edges) in rows {
                lines.push(row);
                if let Some(graph) = graph.as_deref_mut() {
                    graph.edges.extend(edges);
                }
            }
        }
    }
    Ok((d1_lines, d1_only.len(), dsp.down.iter().map(|m| m.id).collect()))
}

/// Same-name methods `top` is dispatched with: `up`, the interface or base methods it implements
/// or overrides (a call to one may reach `top`), and `down`, when `top` is declared in an
/// interface, the methods implementing it. Named supertypes (`implements`, `extends`, base
/// classes) are followed both ways. A Go type implements an interface when it has every method
/// of it (embedded interfaces included) and the link has evidence: the same directory, or a
/// file of the type's package that imports the interface's package and names the interface.
pub(crate) struct Dispatch {
    pub up: Vec<TSym>,
    pub down: Vec<TSym>,
    /// Of `up` and `down`, those linked only by a guess (C: a function stored in a member whose
    /// struct is not certain).
    guessed: HashSet<i64>,
    /// `partial at d1:` when a candidate list was capped.
    pub capped: Option<String>,
}

/// Most same-name Go methods checked against an interface by method set.
const DISPATCH_GO_MAX: usize = 300;
/// Most same-name symbols read for dispatch.
const DISPATCH_SAME_MAX: usize = 2000;

const SYM_PID: &str = "COALESCE(json_extract(n.meta, '$.pid'), 0)";

pub(crate) fn dispatch(c: &Connection, p: &Project, top: &TSym) -> Result<Dispatch> {
    let pid = p.id;
    if crate::lang::for_path(&top.path).is_some_and(|l| l.name == "c") {
        return c_dispatch(c, top);
    }
    let mut d = Dispatch { up: vec![], down: vec![], guessed: HashSet::new(), capped: None };
    if !is_callable_kind(&top.kind) || top.parent.as_deref().is_none_or(str::is_empty) {
        return Ok(d);
    }
    if let Some(owner) = rust_trait_owner(c, top)? {
        let blocks = crate::rusttrait::implementors(c, pid, &owner)?;
        let mut q = c.prepare_cached(&format!(
            "SELECT {COLS}, json_extract(n.meta,'$.rs_start') FROM node n
             WHERE n.project_id = ?1 AND n.kind = 'symbol' AND n.source = 'treesitter'
               AND n.name = ?2 COLLATE NOCASE AND n.path = ?3 AND json_extract(n.meta,'$.k') = 'method'
             ORDER BY n.line, n.id"
        ))?;
        let mut by_path: BTreeMap<&str, HashMap<u32, bool>> = BTreeMap::new();
        for block in &blocks {
            let methods = by_path.entry(&block.path).or_default();
            methods.extend(block.methods());
        }
        for (path, methods) in by_path {
            for row in q.query_map(params![pid, top.name, path], |r| Ok((map(r)?, r.get::<_, Option<u32>>(7)?)))? {
                let (method, start) = row?;
                if method.name == top.name
                    && let Some(certain) = start.and_then(|s| methods.get(&s))
                {
                    if !certain {
                        d.guessed.insert(method.id);
                    }
                    d.down.push(method);
                }
            }
        }
        return Ok(d);
    }
    // Same-name symbols with their containers, interface members (which have one) first.
    let mut q = c.prepare_cached(&format!(
        "SELECT {COLS}, {SYM_PID} FROM node n INDEXED BY node_sym_name
         WHERE n.project_id = ?1 AND n.kind = 'symbol' AND n.source = 'treesitter' AND n.name = ?2 COLLATE NOCASE
           AND COALESCE(json_extract(n.meta,'$.k'), '') != 'field'
         ORDER BY {SYM_PID} = 0, n.id LIMIT {DISPATCH_SAME_MAX}"
    ))?;
    let same: Vec<(TSym, i64)> = q.query_map(params![pid, top.name], |r| Ok((map(r)?, r.get::<_, i64>(7)?)))?.flatten().collect();
    let read = same.len();
    // Interface members come first: the list was cut inside them only if its last row is one.
    let cut_in_members = read >= DISPATCH_SAME_MAX && same.last().is_some_and(|(_, spid)| *spid != 0);
    let fam = |p: &str| crate::lang::for_path(p).map(|l| l.family).unwrap_or("");
    let same: Vec<(TSym, i64)> =
        same.into_iter().filter(|(s, _)| s.name == top.name && s.id != top.id && fam(&s.path) == fam(&top.path)).collect();
    if same.is_empty() {
        return Ok(d);
    }
    let cap = |checked: usize, of: &str| {
        format!("partial at d1: dispatch checked the first {checked} of {of} same-name methods; the rest may implement or override it too")
    };
    let over = format!("over {DISPATCH_SAME_MAX}");
    let mut owners = Owners::default();
    let Some(owner) = owner_type(c, pid, top, &mut owners)? else { return Ok(d) };
    if fam(&top.path) == "go" {
        let many = go_dispatch(c, p, &owner, &same, &mut owners, &mut d)?;
        // A concrete type looks only at interface members; an interface at every other method.
        if many {
            d.capped = Some(format!(
                "partial at d1: dispatch checked the first {DISPATCH_GO_MAX} same-name methods with evidence of use as {}; the rest may implement it too",
                owner.name
            ));
        } else if owner.kind == "interface" && read >= DISPATCH_SAME_MAX || owner.kind != "interface" && cut_in_members {
            d.capped = Some(cap(DISPATCH_SAME_MAX, &over));
        }
        return Ok(d);
    }
    let ups = related_types(c, owner.id, true)?;
    let downs =
        if matches!(owner.kind.as_str(), "interface" | "trait" | "protocol") { related_types(c, owner.id, false)? } else { HashSet::new() };
    if ups.is_empty() && downs.is_empty() {
        return Ok(d);
    }
    if read >= DISPATCH_SAME_MAX {
        d.capped = Some(cap(DISPATCH_SAME_MAX, &over));
    }
    for (s, spid) in &same {
        let spid = if *spid != 0 { Some(*spid) } else { owner_type(c, pid, s, &mut owners)?.map(|t| t.id) };
        match spid {
            Some(t) if ups.contains(&t) => d.up.push(s.clone()),
            Some(t) if downs.contains(&t) => d.down.push(s.clone()),
            _ => {}
        }
    }
    Ok(d)
}

/// C: a function is dispatched through the function-pointer members it is stored in
/// (`.bmap = ext4_bmap`, `chip->irq_mask = foo_mask`), `up`; a member dispatches to the
/// functions stored in it, `down`.
fn c_dispatch(c: &Connection, top: &TSym) -> Result<Dispatch> {
    let mut d = Dispatch { up: vec![], down: vec![], guessed: HashSet::new(), capped: None };
    // (linked id, certain): a negative slot is a guess.
    let sql = if top.kind == "function" {
        "SELECT abs(slot), MAX(slot > 0) FROM ts_ref WHERE dst = ?1 AND dst != 0 AND slot != 0 GROUP BY abs(slot)"
    } else if top.kind == "method" {
        "SELECT dst, MAX(slot > 0) FROM ts_ref INDEXED BY ts_ref_slot WHERE slot != 0 AND slot IN (?1, -?1) AND dst != 0 GROUP BY dst"
    } else {
        return Ok(d);
    };
    let mut q = c.prepare_cached(&format!("{sql} LIMIT {}", DISPATCH_SAME_MAX + 1))?;
    let ids: Vec<(i64, bool)> = q.query_map([top.id], |r| Ok((r.get(0)?, r.get(1)?)))?.flatten().collect();
    if ids.len() > DISPATCH_SAME_MAX {
        d.capped = Some(format!("partial at d1: dispatch read the first {DISPATCH_SAME_MAX} functions stored in it; there are more"));
    }
    d.guessed = ids.iter().filter(|x| !x.1).map(|x| x.0).collect();
    let mut v: Vec<TSym> =
        ids.into_iter().take(DISPATCH_SAME_MAX).map(|x| x.0).filter(|&i| i != top.id).filter_map(|i| by_id(c, i)).collect();
    v.sort_by(|a, b| (&a.path, a.line, a.id).cmp(&(&b.path, b.line, b.id)));
    if top.kind == "function" {
        d.up = v
    } else {
        d.down = v
    }
    Ok(d)
}

/// Go: implicit interfaces by method set, with evidence for each link (see [`Dispatch`]).
/// Returns whether the candidates with evidence were more than [`DISPATCH_GO_MAX`].
fn go_dispatch(c: &Connection, p: &Project, owner: &TSym, same: &[(TSym, i64)], owners: &mut Owners, d: &mut Dispatch) -> Result<bool> {
    let pid = p.id;
    let mut sets = HashMap::new();
    let mut files = HashMap::new();
    let mut evidence = Evidence::default();
    if owner.kind == "interface" {
        let Some(want) = method_set(c, p, owner, &mut sets, &mut files, 0)? else { return Ok(false) };
        if want.methods.is_empty() {
            return Ok(false);
        }
        // Types in the interface's own directory first; only directories with evidence (cheap,
        // from the word index) get their method sets read.
        let mut cands: Vec<&TSym> = same.iter().filter(|(_, spid)| *spid == 0).map(|(s, _)| s).collect();
        let here = crate::tsindex::dir_of(&owner.path);
        cands.sort_by_key(|s| crate::tsindex::dir_of(&s.path) != here);
        let mut checked = 0;
        for s in cands {
            if !go_evidence(c, p, owner, crate::tsindex::dir_of(&s.path), &mut evidence)? {
                continue;
            }
            checked += 1;
            if checked > DISPATCH_GO_MAX {
                return Ok(true);
            }
            let Some(t) = owner_type(c, pid, s, owners)? else { continue };
            if t.kind != "interface"
                && let Some(have) = method_set(c, p, &t, &mut sets, &mut files, 0)?
                && want.methods.keys().all(|name| have.methods.contains_key(name))
            {
                if !go_signatures_match(c, p, &want, &have, &mut files) {
                    d.guessed.insert(s.id);
                }
                d.down.push(s.clone());
            }
        }
    } else {
        let Some(have) = method_set(c, p, owner, &mut sets, &mut files, 0)? else { return Ok(false) };
        let tdir = crate::tsindex::dir_of(&owner.path);
        // Interface methods: their container is the interface.
        for (n, (s, spid)) in same.iter().filter(|(_, spid)| *spid != 0).enumerate() {
            if n >= DISPATCH_GO_MAX {
                return Ok(true);
            }
            let Some(iface) = by_id(c, *spid).filter(|t| t.kind == "interface") else { continue };
            let Some(want) = method_set(c, p, &iface, &mut sets, &mut files, 0)? else { continue };
            if !want.methods.is_empty()
                && want.methods.keys().all(|name| have.methods.contains_key(name))
                && go_evidence(c, p, &iface, tdir, &mut evidence)?
            {
                if !go_signatures_match(c, p, &want, &have, &mut files) {
                    d.guessed.insert(s.id);
                }
                d.up.push(s.clone());
            }
        }
    }
    Ok(false)
}

/// Evidence that Go type `t` is used as interface `iface`: both in one directory, or a file in
/// `t`'s directory that imports `iface`'s package and names the interface (`var _ I = (*T)(nil)`,
/// a parameter or conversion).
#[derive(Default)]
struct Evidence {
    /// Per interface: the files naming it, by directory.
    named: HashMap<i64, HashMap<String, Vec<String>>>,
    /// Per (interface, directory): the answer.
    done: HashMap<(i64, String), bool>,
    modules: crate::gomodules::Modules,
}

fn go_evidence(c: &Connection, p: &Project, iface: &TSym, tdir: &str, ev: &mut Evidence) -> Result<bool> {
    let (pid, dir_of) = (p.id, crate::tsindex::dir_of);
    let idir = dir_of(&iface.path);
    if idir == tdir {
        return Ok(true);
    }
    if let Some(v) = ev.done.get(&(iface.id, tdir.to_string())) {
        return Ok(*v);
    }
    if let std::collections::hash_map::Entry::Vacant(e) = ev.named.entry(iface.id) {
        let mut q = c.prepare_cached("SELECT path FROM fts_word WHERE fts_word MATCH ?1 AND project_id = ?2 LIMIT 50000")?;
        let w = format!("words:\"{}\"", crate::tsindex::case_word(&iface.name));
        let mut by: HashMap<String, Vec<String>> = HashMap::new();
        for f in q.query_map(params![w, pid], |r| r.get::<_, String>(0))?.flatten() {
            by.entry(dir_of(&f).to_string()).or_default().push(f);
        }
        e.insert(by);
    }
    let mut imports = c.prepare_cached("SELECT name FROM ts_ref WHERE project_id = ?1 AND path = ?2 AND kind = 'import'")?;
    let mut found = false;
    for f in ev.named.get(&iface.id).and_then(|by| by.get(tdir)).into_iter().flatten() {
        let mut rows = imports.query_map(params![pid, f], |r| r.get::<_, String>(0))?.flatten();
        let modules = &mut ev.modules;
        if rows.any(|import| {
            let import = import.trim_matches('"');
            modules.directory(&p.root, tdir, import).map_or_else(|| crate::tsindex::go_import_names_dir(import, idir), |dir| dir == idir)
        }) {
            found = true;
            break;
        }
    }
    ev.done.insert((iface.id, tdir.to_string()), found);
    Ok(found)
}

/// The type declaring method `m`: its container, or (Go methods sit outside their type) the
/// type of that name in the same directory. Types outside their methods are cached by
/// (directory, name).
type Owners = HashMap<(String, String), Option<TSym>>;

fn owner_type(c: &Connection, pid: i64, m: &TSym, cache: &mut Owners) -> Result<Option<TSym>> {
    let spid: i64 = c.query_row(&format!("SELECT {SYM_PID} FROM node n WHERE n.id = ?1"), [m.id], |r| r.get(0)).unwrap_or(0);
    if spid != 0 {
        return Ok(by_id(c, spid).filter(|t| is_type_kind(&t.kind)));
    }
    let Some(parent) = m.parent.as_deref().map(|p| p.rsplit('.').next().unwrap_or(p)) else { return Ok(None) };
    let dir = m.path.rsplit_once('/').map(|x| x.0).unwrap_or("");
    let key = (dir.to_string(), parent.to_string());
    if let Some(t) = cache.get(&key) {
        return Ok(t.clone());
    }
    let lo = if dir.is_empty() { String::new() } else { format!("{dir}/") };
    let hi = if dir.is_empty() { "\u{10ffff}".to_string() } else { format!("{dir}0") };
    let mut q = c.prepare_cached(&format!(
        "SELECT {COLS} FROM node n INDEXED BY node_project_path
         WHERE n.project_id = ?1 AND n.path >= ?2 AND n.path < ?3 AND n.kind = 'symbol' AND n.source = 'treesitter' AND n.name = ?4"
    ))?;
    let t = q
        .query_map(params![pid, lo, hi, parent], map)?
        .flatten()
        .find(|t| is_type_kind(&t.kind) && t.path.rsplit_once('/').map(|x| x.0).unwrap_or("") == dir);
    cache.insert(key, t.clone());
    Ok(t)
}

/// Types reachable from `t` by named supertype references, upward (`up`) or downward, three
/// steps at most. A supertype reference is an `impl` row (`implements`, `extends`, a base
/// class), or, for grammars that tag supertypes as plain type references, one on the type's
/// own line; a type named in the body (a field's type) is no supertype.
fn related_types(c: &Connection, t: i64, up: bool) -> Result<HashSet<i64>> {
    related_types_n(c, t, up, 3)
}

/// [`related_types`], `steps` deep.
fn related_types_n(c: &Connection, t: i64, up: bool, steps: usize) -> Result<HashSet<i64>> {
    let sql = if up {
        "SELECT DISTINCT r.dst FROM ts_ref r JOIN node n ON n.id = r.dst JOIN node s ON s.id = r.src
         WHERE r.src = ?1 AND r.src != 0 AND r.dst != 0 AND r.amb <= 0 AND (r.kind = 'impl' OR r.kind = 'ref' AND r.line = s.line)
           AND json_extract(n.meta,'$.k') IN ('class','interface','object','struct','enum','trait','protocol')"
    } else {
        "SELECT DISTINCT r.src FROM ts_ref r JOIN node n ON n.id = r.src
         WHERE r.dst = ?1 AND r.dst != 0 AND r.amb <= 0 AND (r.kind = 'impl' OR r.kind = 'ref' AND r.line = n.line)
           AND json_extract(n.meta,'$.k') IN ('class','interface','object','struct','enum','trait','protocol')"
    };
    let mut q = c.prepare_cached(sql)?;
    let mut seen: HashSet<i64> = HashSet::new();
    let mut frontier = vec![t];
    for _ in 0..steps {
        let mut next = vec![];
        for x in frontier {
            for y in q.query_map([x], |r| r.get::<_, i64>(0))?.flatten() {
                if y != t && seen.insert(y) {
                    next.push(y);
                }
            }
        }
        frontier = next;
    }
    Ok(seen)
}

#[derive(Clone, PartialEq, Eq)]
struct GoMethod {
    path: String,
    line: i64,
}

#[derive(Clone)]
struct GoMethodSet {
    methods: HashMap<String, Option<GoMethod>>,
    files: HashSet<String>,
    guessed_embeds: bool,
}

#[derive(PartialEq, Eq)]
struct GoSignature {
    params: Vec<(bool, String)>,
    results: Vec<(bool, String)>,
}

struct GoSignatures {
    package: String,
    methods: HashMap<(i64, String), Option<GoSignature>>,
    interfaces: HashMap<(i64, String), GoInterface>,
    build: Option<go_build::Build>,
}

#[derive(Default)]
struct GoInterface {
    embeds: HashSet<(i64, String)>,
    has_type_terms: bool,
}

impl GoInterface {
    fn read(node: tree_sitter::Node<'_>, source: &[u8]) -> Option<Self> {
        let mut interface = Self::default();
        let mut cursor = node.walk();
        for elem in node.named_children(&mut cursor).filter(|node| node.kind() == "type_elem") {
            let mut cursor = elem.walk();
            let mut terms = elem.named_children(&mut cursor).filter(|node| node.kind() != "comment");
            let term = terms.next()?;
            let name = match term.kind() {
                "type_identifier" => Some(term),
                "qualified_type" => term.child_by_field_name("name"),
                _ => None,
            };
            if let Some(name) = name.filter(|_| terms.next().is_none()) {
                interface.embeds.insert((name.start_position().row as i64 + 1, name.utf8_text(source).ok()?.to_owned()));
            } else {
                interface.has_type_terms = true;
            }
        }
        Some(interface)
    }
}

/// Unresolved predeclared identifiers in interface elements may denote type terms.
fn go_predeclared_type(name: &str) -> bool {
    matches!(
        name,
        "any"
            | "bool"
            | "byte"
            | "comparable"
            | "complex64"
            | "complex128"
            | "error"
            | "float32"
            | "float64"
            | "int"
            | "int8"
            | "int16"
            | "int32"
            | "int64"
            | "rune"
            | "string"
            | "uint"
            | "uint8"
            | "uint16"
            | "uint32"
            | "uint64"
            | "uintptr"
    )
}

impl GoSignatures {
    fn read(c: &Connection, p: &Project, path: &str) -> Option<Self> {
        let source = crate::tsjs::indexed_source(c, &p.root, p.id, path)?;
        let mut parser = tree_sitter::Parser::new();
        parser.set_language(&crate::lang::for_path(path)?.language()).ok()?;
        let tree = parser.parse(&source, None)?;
        let root = tree.root_node();
        if root.has_error() {
            return None;
        }
        let mut cursor = root.walk();
        let mut package = None;
        let mut imports_c = false;
        let mut unknown_import_path = false;
        let mut methods = HashMap::new();
        let mut interfaces = HashMap::new();
        let mut stack = vec![root];
        while let Some(node) = stack.pop() {
            match node.kind() {
                "package_clause" => package = Some(node.named_child(0)?.utf8_text(&source).ok()?.to_owned()),
                "import_spec" => {
                    if node.child_by_field_name("name").is_some_and(|n| n.kind() == "dot") {
                        return None;
                    }
                    let import = node.child_by_field_name("path")?.utf8_text(&source).ok()?;
                    imports_c |= matches!(import, "\"C\"" | "`C`");
                    unknown_import_path |= (import.starts_with('"') && import.contains('\\')) || import.contains('\r');
                }
                "method_declaration" | "method_elem" => {
                    let name = node.child_by_field_name("name")?;
                    let key = (name.start_position().row as i64 + 1, name.utf8_text(&source).ok()?.to_owned());
                    methods.entry(key).and_modify(|sig| *sig = None).or_insert_with(|| go_signature(node, &source));
                }
                "type_spec" => {
                    if let Some(ty) = node.child_by_field_name("type").filter(|ty| ty.kind() == "interface_type") {
                        let name = node.child_by_field_name("name")?;
                        let key = (node.start_position().row as i64 + 1, name.utf8_text(&source).ok()?.to_owned());
                        interfaces.insert(key, GoInterface::read(ty, &source)?);
                    }
                    stack.extend(node.named_children(&mut cursor));
                }
                "block" => {}
                _ => stack.extend(node.named_children(&mut cursor)),
            }
        }
        // Escaped or carriage-return-containing literals can hide an import of C.
        let build = if unknown_import_path { None } else { go_build::Build::read(&p.root, path, root, &source, imports_c) };
        Some(Self { package: package?, methods, interfaces, build })
    }
}

fn go_signature(node: tree_sitter::Node<'_>, source: &[u8]) -> Option<GoSignature> {
    fn simple_type(node: tree_sitter::Node<'_>, source: &[u8]) -> Option<String> {
        // A bare type name has the same meaning in the same package when no dot import or receiver type parameter shadows it.
        let mut pending = vec![node];
        let mut cursor = node.walk();
        let mut tokens = String::new();
        while let Some(ty) = pending.pop() {
            match ty.kind() {
                "type_identifier" | "*" | "[" | "]" | "<-" | "chan" | "map" => {
                    tokens.push_str(ty.utf8_text(source).ok()?);
                    tokens.push('\0');
                }
                "pointer_type" | "slice_type" | "map_type" | "channel_type" => {
                    let start = pending.len();
                    pending.extend(ty.children(&mut cursor));
                    pending[start..].reverse();
                }
                "comment" => {}
                _ => return None,
            }
        }
        Some(tokens)
    }

    fn types(node: tree_sitter::Node<'_>, source: &[u8]) -> Option<Vec<(bool, String)>> {
        if node.kind() != "parameter_list" {
            return Some(vec![(false, simple_type(node, source)?)]);
        }
        let mut cursor = node.walk();
        let mut params = Vec::new();
        for decl in node.named_children(&mut cursor).filter(|n| n.kind() != "comment") {
            let ty = simple_type(decl.child_by_field_name("type")?, source)?;
            let variadic = decl.kind() == "variadic_parameter_declaration";
            let names = decl.children_by_field_name("name", &mut decl.walk()).count().max(1);
            params.extend(std::iter::repeat_n((variadic, ty), names));
        }
        Some(params)
    }

    if let Some(receiver) = node.child_by_field_name("receiver")
        && receiver.utf8_text(source).ok()?.contains('[')
    {
        return None;
    }
    let params = types(node.child_by_field_name("parameters")?, source)?;
    let results = match node.child_by_field_name("result") {
        Some(node) => types(node, source)?,
        None => Vec::new(),
    };
    Some(GoSignature { params, results })
}

fn go_signatures_match(
    c: &Connection,
    p: &Project,
    want: &GoMethodSet,
    have: &GoMethodSet,
    files: &mut HashMap<String, Option<GoSignatures>>,
) -> bool {
    if want.guessed_embeds
        || !want
            .files
            .iter()
            .chain(&have.files)
            .all(|path| files.entry(path.clone()).or_insert_with(|| GoSignatures::read(c, p, path)).is_some())
    {
        return false;
    }
    let mut paths: HashSet<&str> = want.files.iter().chain(&have.files).map(String::as_str).collect();
    let signatures_match = want.methods.iter().all(|(name, required)| {
        let (Some(req), Some(got)) = (required.as_ref(), have.methods[name].as_ref()) else { return false };
        if crate::tsindex::dir_of(&req.path) != crate::tsindex::dir_of(&got.path) {
            return false;
        }
        for method in [req, got] {
            paths.insert(&method.path);
            files.entry(method.path.clone()).or_insert_with(|| GoSignatures::read(c, p, &method.path));
        }
        let (Some(rfile), Some(gfile)) = (&files[&req.path], &files[&got.path]) else { return false };
        let r = rfile.methods.get(&(req.line, name.clone())).and_then(Option::as_ref);
        let g = gfile.methods.get(&(got.line, name.clone())).and_then(Option::as_ref);
        rfile.package == gfile.package && r.is_some() && r == g
    });
    signatures_match
        && paths
            .into_iter()
            .map(|path| files[path].as_ref()?.build.as_ref())
            .collect::<Option<Vec<_>>>()
            .is_some_and(|builds| go_build::coexist(&builds))
}

/// Methods of Go type `t`: an interface's own methods and those of the interfaces it
/// embeds, or a type's methods (named with it as receiver in its directory). None when an
/// embedded interface is not in the project: its methods are unknown.
fn method_set(
    c: &Connection,
    p: &Project,
    t: &TSym,
    cache: &mut HashMap<i64, Option<GoMethodSet>>,
    files: &mut HashMap<String, Option<GoSignatures>>,
    depth: usize,
) -> Result<Option<GoMethodSet>> {
    if let Some(s) = cache.get(&t.id) {
        return Ok(s.clone());
    }
    let mut set = GoMethodSet { methods: HashMap::new(), files: HashSet::from([t.path.clone()]), guessed_embeds: false };
    let row = |r: &rusqlite::Row<'_>| Ok((r.get::<_, String>(0)?, GoMethod { path: r.get(1)?, line: r.get(2)? }));
    let mut add = |name, method| {
        set.methods
            .entry(name)
            .and_modify(|old| {
                if *old != method {
                    *old = None;
                }
            })
            .or_insert(method);
    };
    if t.kind == "interface" {
        let mut q = c.prepare_cached(
            "SELECT name, path, line FROM node WHERE kind = 'symbol' AND json_extract(meta, '$.pid') = ?1 AND json_extract(meta,'$.k') = 'method'",
        )?;
        for (name, method) in q.query_map([t.id], row)?.flatten() {
            add(name, Some(method));
        }
        let mut unmatched = files
            .entry(t.path.clone())
            .or_insert_with(|| GoSignatures::read(c, p, &t.path))
            .as_ref()
            .and_then(|file| file.interfaces.get(&(t.line, t.name.clone())))
            .map(|interface| {
                set.guessed_embeds = interface.has_type_terms;
                interface.embeds.clone()
            });
        let embeds: Vec<(i64, i64, i64, String)> = {
            let mut q = c.prepare_cached("SELECT dst, amb, line, name FROM ts_ref WHERE src = ?1 AND src != 0 AND kind = 'impl'")?;
            q.query_map([t.id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?.flatten().collect()
        };
        for (e, amb, line, name) in embeds {
            if unmatched.as_mut().is_some_and(|terms| !terms.remove(&(line, name.clone()))) {
                continue;
            }
            let target = by_id(c, e);
            if target.as_ref().is_some_and(|x| x.kind != "interface") || (e == 0 && go_predeclared_type(&name)) {
                set.guessed_embeds = true;
                continue;
            }
            let inner = match target {
                Some(x) if depth < 5 => method_set(c, p, &x, cache, files, depth + 1)?,
                _ => None,
            };
            let Some(inner) = inner else {
                cache.insert(t.id, None);
                return Ok(None);
            };
            set.files.extend(inner.files);
            set.guessed_embeds |= amb > 0 || inner.guessed_embeds;
            for (name, method) in inner.methods {
                add(name, method);
            }
        }
        set.guessed_embeds |= unmatched.is_none_or(|terms| !terms.is_empty());
    } else {
        let dir = t.path.rsplit_once('/').map(|x| x.0).unwrap_or("");
        let lo = if dir.is_empty() { String::new() } else { format!("{dir}/") };
        let hi = if dir.is_empty() { "\u{10ffff}".to_string() } else { format!("{dir}0") };
        let mut q = c.prepare_cached(
            "SELECT name, path, line FROM node WHERE project_id = ?1 AND path >= ?2 AND path < ?3 AND kind = 'symbol'
               AND json_extract(meta,'$.k') = 'method' AND json_extract(meta,'$.parent') = ?4",
        )?;
        for (name, method) in q.query_map(params![p.id, lo, hi, t.name], row)?.flatten() {
            if !method.path[lo.len()..].contains('/') {
                add(name, Some(method));
            }
        }
    }
    cache.insert(t.id, Some(set.clone()));
    Ok(Some(set))
}

/// `partial at dN:` when a call named like a dependent the walk expanded (any level but the
/// last), in a file the answer does not list, was guessed to another same-name definition that
/// ours was a real alternative to: through a receiver named like our dependent's type, or
/// (no receiver) to a definition in our dependent's directory or no nearer the call than ours.
/// That call may reach the dependent instead. One line, for the shallowest such level.
fn guessed_elsewhere(
    c: &Connection,
    pid: i64,
    levels: &[Vec<TSym>],
    walked: &HashMap<i64, ImpactUse>,
    listed: &HashSet<String>,
) -> Result<Option<String>> {
    use crate::tsindex::{common_dirs, dir_of, via_match};
    let mut q = c.prepare_cached(
        "SELECT path, dst, recv, via FROM ts_ref WHERE project_id = ?1 AND name = ?2 AND amb > 0 AND (amb <= ?3 OR recv != 0) AND dst != 0 AND kind = 'call' LIMIT 5000",
    )?;
    let mut dst_path: HashMap<i64, Option<String>> = HashMap::new();
    let mut asked = 0;
    for (d, lvl) in levels.iter().enumerate().take(levels.len().saturating_sub(1)) {
        let mut by_name: BTreeMap<&str, Vec<&TSym>> = BTreeMap::new();
        for s in lvl {
            by_name.entry(s.name.as_str()).or_default().push(s);
        }
        let mut files: HashSet<String> = HashSet::new();
        let mut which: Vec<&str> = vec![];
        for (name, ours) in by_name {
            asked += 1;
            if asked > 100 {
                return Ok(None);
            }
            let rows = q.query_map(params![pid, name, WEAK_GUESS], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, bool>(2)?, r.get::<_, Option<String>>(3)?))
            })?;
            for (path, dst, recv, via) in rows.flatten() {
                if walked.contains_key(&dst) || listed.contains(&path) || files.contains(&path) {
                    continue;
                }
                let could = if recv {
                    via.as_deref().is_some_and(|v| {
                        ours.iter().any(|o| {
                            let ty = o.parent.as_deref().map(|p| p.rsplit('.').next().unwrap_or(p)).unwrap_or("");
                            !ty.is_empty() && via_match(v, ty) > 0
                        })
                    })
                } else {
                    let dp = dst_path.entry(dst).or_insert_with(|| by_id(c, dst).map(|s| s.path)).clone();
                    dp.is_some_and(|dp| {
                        ours.iter().any(|o| dir_of(&dp) == dir_of(&o.path) || common_dirs(&path, &dp) == common_dirs(&path, &o.path))
                    })
                };
                if could {
                    files.insert(path);
                    if which.last() != Some(&name) {
                        which.push(name);
                    }
                }
            }
        }
        if !files.is_empty() {
            let n = files.len();
            let more = if which.len() > 1 { format!(" (and {} other names)", which.len() - 1) } else { String::new() };
            return Ok(Some(format!(
                "partial at d{}: calls in {n} other file{} were guessed to another `{}`{more}; they may reach a d{} dependent",
                d + 2,
                if n == 1 { "" } else { "s" },
                which[0],
                d + 1
            )));
        }
    }
    Ok(None)
}

/// Does anything not yet walked depend on `ids`?
fn has_dependents(c: &Connection, ids: &[i64], seen: &HashMap<i64, ImpactUse>, top_seen: &HashSet<String>) -> Result<bool> {
    let list = ids.iter().map(i64::to_string).collect::<Vec<_>>().join(",");
    let mut q = c.prepare(&format!("SELECT src, path FROM ts_ref WHERE dst != 0 AND dst IN ({list}) AND kind != 'import'"))?;
    let rows: Vec<(i64, String)> = q.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?.flatten().collect();
    Ok(rows.iter().any(|(s, path)| if *s == 0 { !top_seen.contains(path) } else { !seen.contains_key(s) }))
}

fn outline_file(c: &Connection, p: &Project, rel: &str, cursor: usize, budget: usize) -> Result<Option<String>> {
    let mut q = c.prepare(&format!("SELECT {COLS} FROM node n WHERE n.project_id = ?1 AND n.kind = 'symbol' AND n.source = 'treesitter' AND n.path = ?2 ORDER BY n.line, n.id"))?;
    let v: Vec<TSym> = q.query_map(params![p.id, rel], map)?.flatten().collect();
    if v.is_empty() {
        return Ok(None);
    }
    // Fields are left to their type's outline, so types and functions stay on the first page.
    let fields = v.iter().filter(|s| s.kind == crate::tsindex::FIELD).count();
    let note = if fields > 0 { format!(", {fields} fields not listed: outline a type for them") } else { String::new() };
    let mut lines = vec![format!(
        "~outline {rel} ({} symbols{note}; ..N = last line; fox_read target=<handle> or lines=a-b reads one)",
        v.len() - fields
    )];
    for s in v.iter().filter(|s| s.kind != crate::tsindex::FIELD) {
        let depth = s.parent.as_deref().map(|x| x.matches('.').count() + 1).unwrap_or(0);
        let end = if s.end_line > s.line { format!(" ..{}", s.end_line) } else { String::new() };
        lines.push(format!("{}{} {} {} {}{end}", " ".repeat(depth), s.line, s.kind, s.name, s.h()));
    }
    Ok(Some(page(&lines, cursor, budget)))
}

#[cfg(test)]
mod tests {
    /// Name resolution is the hot step of every `fox code` call. It must seek the name index, not
    /// walk every tree-sitter symbol of the project (15 ms on a 28k-symbol Kotlin app).
    #[test]
    fn resolve_seeks_the_name_index() {
        let c = rusqlite::Connection::open_in_memory().unwrap();
        crate::db::migrate(&c).unwrap();
        let plan: Vec<String> = c
            .prepare(&format!("EXPLAIN QUERY PLAN {}", super::resolve_sql()))
            .unwrap()
            .query_map(rusqlite::params![1, "x"], |r| r.get::<_, String>(3))
            .unwrap()
            .flatten()
            .collect();
        assert!(plan.iter().any(|l| l.contains("node_sym_name")), "{plan:?}");
    }
}
