//! Calls to the only definition of a name: the middle ground between a proven call and a guess.
//! A project that defines `BuildIndexInfo` once leaves a call of it one place to go, unless an
//! import, a receiver or the language's scoping says that it goes elsewhere.

use crate::tscode::TSym;
use crate::tsindex::SELF_NAMES;
use rusqlite::{Connection, params};
use std::collections::HashMap;

pub(crate) struct Call<'a> {
    pub path: &'a str,
    pub src: i64,
    pub dst: i64,
    /// The certainty the index recorded.
    pub indexed: i64,
    pub recv: bool,
    /// The receiver, or how the file came by the name.
    pub via: Option<&'a str>,
    pub rtype: Option<&'a str>,
}

struct Target {
    sym: TSym,
    /// C: no other file sees it.
    private: bool,
}

#[derive(Default)]
pub(crate) struct Only {
    targets: HashMap<i64, Option<Target>>,
    /// Per file: the names it imports, each with its module.
    imports: HashMap<String, Vec<(String, String)>>,
}

fn family(path: &str) -> &'static str {
    crate::lang::for_path(path).map_or("", |l| l.family)
}

/// Whether an import of `module` can bring in what `path` declares: in Go it names the folder,
/// elsewhere the last part of its name is part of the path. `.` and `..` name a package.
fn holds(module: &str, path: &str) -> bool {
    if family(path) == "go" {
        let place = folder(path);
        let within = |whole: &str, end: &str| whole.strip_suffix(end).is_some_and(|rest| rest.is_empty() || rest.ends_with('/'));
        return !place.is_empty() && (within(place, module) || within(module, place));
    }
    let bare = [".js", ".jsx", ".mjs", ".cjs", ".ts", ".tsx"].iter().find_map(|ext| module.strip_suffix(ext)).unwrap_or(module);
    let last = bare.rsplit(['.', '/', ':']).find(|w| !w.is_empty());
    last.is_none_or(|last| path.split(['.', '/']).any(|w| w == last))
}

/// Languages whose calls were checked against a compiler or language server (docs/usage.md).
fn checked(path: &str) -> bool {
    crate::lang::for_path(path).is_some_and(|l| matches!(l.name, "go" | "c") || matches!(l.family, "python" | "js"))
}

impl Only {
    pub(crate) fn reaches(&mut self, c: &Connection, pid: i64, call: &Call) -> bool {
        let target = self.targets.entry(call.dst).or_insert_with(|| target(c, pid, call.dst));
        let Some(Target { sym, private }) = target else { return false };
        if !checked(call.path) || family(call.path) != family(&sym.path) || *private && sym.path != call.path {
            return false;
        }
        // What a macro body names is called wherever the macro is used.
        if family(call.path) == "c" && crate::tscode::by_id(c, call.src).is_some_and(|caller| caller.kind == "macro") {
            return false;
        }
        let imports = self.imports.entry(call.path.to_string()).or_insert_with(|| imports(c, pid, call.path).unwrap_or_default());
        let from = |name: &str| imports.iter().filter(|(n, _)| n == name).map(|x| x.1.as_str()).collect::<Vec<_>>();
        let comes_from = |modules: &[&str]| modules.iter().any(|m| holds(m, &sym.path));
        let member = sym.parent.as_deref().filter(|p| !p.is_empty()).map(|p| p.rsplit('.').next().unwrap_or(p));
        let named = call.via.and_then(|via| {
            via.strip_prefix("py:from:").or_else(|| via.strip_prefix("js:import:").and_then(|v| v.split_once(':')).map(|x| x.1))
        });
        if let Some(module) = named {
            return holds(module, &sym.path);
        }
        if !call.recv {
            let modules = from(&sym.name);
            if !modules.is_empty() {
                return comes_from(&modules);
            }
            return match family(call.path) {
                // A bare name is the file's own, or the language's.
                "python" | "js" => sym.path == call.path && member.is_none(),
                "go" => call.rtype.is_none() && member.is_none(),
                _ => true,
            };
        }
        // A type that the file states and that did not lead to the definition speaks against it.
        let elsewhere = call.rtype.is_some_and(|t| match t.split_once(':') {
            Some(("gt" | "jt", ty)) => Some(ty) != member,
            Some(("gf", _)) => true,
            _ => t == "gp",
        });
        if elsewhere {
            return false;
        }
        let receiver = call.via.map(|v| v.split('.').next().unwrap_or(v)).unwrap_or("");
        if SELF_NAMES.contains(&receiver) {
            return member.is_some() && crate::tscode::by_id(c, call.src).is_some_and(|caller| caller.parent == sym.parent);
        }
        let modules = from(receiver);
        if !modules.is_empty() {
            return comes_from(&modules);
        }
        if family(call.path) == "c" {
            return true;
        }
        // An object of unknown type: a library may have a method of the name too, the more so when
        // the name is one common word or the definition is itself in a library.
        let near = family(call.path) == "go" && folder(call.path) == folder(&sym.path) || imports.iter().any(|(_, m)| holds(m, &sym.path));
        let library = crate::search::is_vendor_or_generated;
        let distinct = crate::search::ident_parts(&sym.name).len() > 1 && (!library(&sym.path) || library(call.path));
        member.is_some() && (near || distinct)
    }
}

fn folder(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |x| x.0)
}

/// The definition `id`, when its language has no other of its name in the project, fields included.
fn target(c: &Connection, pid: i64, id: i64) -> Option<Target> {
    let sym = crate::tscode::by_id(c, id)?;
    let mut q = c
        .prepare_cached(
            "SELECT id, name, path FROM node INDEXED BY node_sym_name
             WHERE project_id = ?1 AND kind = 'symbol' AND name = ?2 COLLATE NOCASE
               AND json_extract(meta, '$.d') IS NULL AND json_extract(meta, '$.b') IS NULL",
        )
        .ok()?;
    let mut same = q
        .query_map(params![pid, sym.name], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?)))
        .ok()?
        .flatten();
    if same.any(|(other, name, path)| other != id && name == sym.name && path.is_some_and(|p| family(&p) == family(&sym.path))) {
        return None;
    }
    let is_static = c.query_row("SELECT json_extract(meta, '$.s') IS NOT NULL FROM node WHERE id = ?1", [id], |r| r.get(0)).ok()?;
    let private = is_static && sym.path.ends_with(".c");
    Some(Target { sym, private })
}

fn imports(c: &Connection, pid: i64, path: &str) -> rusqlite::Result<Vec<(String, String)>> {
    let mut q = c.prepare_cached("SELECT name, via FROM ts_ref WHERE project_id = ?1 AND path = ?2 AND kind = 'import'")?;
    let rows = q.query_map(params![pid, path], |r| {
        let name: String = r.get(0)?;
        let module = r.get::<_, Option<String>>(1)?.unwrap_or_else(|| name.clone());
        Ok((name.rsplit(['.', '/']).next().unwrap_or(&name).to_string(), module))
    })?;
    rows.collect()
}
