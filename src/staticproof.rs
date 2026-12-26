//! Which calls [`crate::statictype`] evidence proves: the type it names must be the one type the
//! calling file can mean by that name, and hold or inherit the target.

use rusqlite::{Connection, params};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::rc::Rc;

use crate::statictype::{Arity, read_arity, split_count, takes};
use crate::tsindex::{dir_of, is_callable_kind, is_type_kind};

/// A type of the project: its package or namespace, and its name with the types around it.
type Ident = (String, String);

#[derive(Clone)]
struct Header {
    ns: String,
    /// (imported path, the name it has here)
    imports: Vec<(String, String)>,
}

struct Type {
    path: String,
    id: Ident,
    supers: Vec<String>,
}

struct Target {
    path: String,
    name: String,
    kind: String,
    /// The type holding it; None for a free function.
    holder: Option<Ident>,
    arity: Option<Arity>,
    /// Its overloads: the other definitions of the name in the same place.
    others: Vec<Option<Arity>>,
}

/// Dart: a file's `import`, `export` and `part` files.
type DartLinks = Rc<Vec<(&'static str, String)>>;

#[derive(Default)]
pub(crate) struct Statics {
    headers: HashMap<(i64, String), Rc<Header>>,
    types: HashMap<(i64, String), Rc<Vec<Type>>>,
    targets: HashMap<i64, Option<Rc<Target>>>,
    dart_files: HashMap<i64, Rc<HashSet<String>>>,
    dart_links: HashMap<(i64, String), DartLinks>,
    dart_seen: HashMap<(i64, String), Rc<HashSet<String>>>,
    packages: HashMap<String, Option<String>>,
    known: HashMap<(i64, String, i64, Option<String>), bool>,
    /// The number of arguments a definition took before the change under check.
    pub(crate) former: HashMap<i64, Arity>,
}

struct Ask<'a> {
    db: &'a Connection,
    root: &'a Path,
    pid: i64,
    lang: &'static str,
}

const TYPES: &str = "('class','interface','object','struct','enum','trait','protocol','module','extension')";

fn last(name: &str) -> &str {
    name.rsplit('.').next().unwrap_or(name)
}

fn join(ns: &str, name: &str) -> String {
    if ns.is_empty() { name.to_string() } else { format!("{ns}.{name}") }
}

impl Statics {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn call_proven(
        &mut self,
        db: &Connection,
        root: &Path,
        pid: i64,
        lang: &'static str,
        path: &str,
        dst: i64,
        rtype: Option<&str>,
    ) -> bool {
        let key = (pid, path.to_string(), dst, rtype.map(str::to_string));
        if let Some(&known) = self.known.get(&key) {
            return known;
        }
        let ask = Ask { db, root, pid, lang };
        let proven = self.prove(&ask, path, dst, rtype).unwrap_or(false);
        self.known.insert(key, proven);
        proven
    }

    fn prove(&mut self, ask: &Ask, path: &str, dst: i64, rtype: Option<&str>) -> Option<bool> {
        let target = self.target(ask, dst)?;
        let (rtype, args) = rtype.map(split_count).map_or((None, None), |(e, n)| (Some(e).filter(|e| *e != "sb:"), n));
        if ask.lang == "lua" && rtype.is_some() {
            return Some(rtype.is_some_and(|t| t.starts_with("lr:")) || target.path == path);
        }
        let own = rtype.is_none_or(|t| t.starts_with("sb:"));
        if own && is_type_kind(&target.kind) {
            return Some(true);
        }
        let fits = |a: &Option<Arity>| a.zip(args).is_none_or(|(a, n)| takes(a, n));
        let former = self.former.get(&dst).copied();
        if !(fits(&target.arity) || former.is_some() && fits(&former)) || target.others.iter().any(fits) {
            return Some(false);
        }
        let Some(holder) = &target.holder else { return Some(own) };
        let evidence = rtype.unwrap_or("");
        if let Some(chain) = evidence.strip_prefix("sb:")
            && let Some(found) = self.enclosing(ask, path, chain, holder)
        {
            return Some(found);
        }
        if own {
            let name = join(&holder.0, &format!("{}.{}", holder.1, target.name));
            let all = join(&holder.0, &holder.1);
            let header = self.header(ask, path);
            return Some(
                matches!(ask.lang, "java" | "kotlin" | "scala" | "csharp")
                    && header.imports.iter().any(|(p, _)| {
                        *p == name || p.strip_suffix(".*") == Some(&all) || ask.lang == "csharp" && p.strip_prefix("static ") == Some(&all)
                    }),
            );
        }
        if let Some(t) = evidence.strip_prefix("su:") {
            let id = self.declared(ask, path, t, "")?;
            return Some(self.supers(ask, &id).0.contains(holder));
        }
        let mut t = evidence.strip_prefix("st:")?;
        if ask.lang == "ruby"
            && let Some(class) = t.strip_suffix(".new")
        {
            t = class;
            let id = self.visible(ask, path, t)?;
            if self.has_member(ask, &id, "new") {
                return Some(false);
            }
        }
        if ask.lang == "kotlin" && self.is_function(ask, last(t)) {
            return Some(false);
        }
        let id = self.visible(ask, path, t)?;
        Some(self.holds(ask, &id, holder).0)
    }

    /// Does an `sb:` chain reach `holder`? None when no type of the chain does.
    fn enclosing(&mut self, ask: &Ask, path: &str, chain: &str, holder: &Ident) -> Option<bool> {
        let all: Vec<&str> = chain.split('|').collect();
        for (i, e) in all.iter().enumerate() {
            if *e == "?" {
                return Some(false);
            }
            let mut open = false;
            for e in e.split('&') {
                let id = match e.strip_prefix(['<', '=']) {
                    Some(t) => self.visible(ask, path, t),
                    None => {
                        let outer = all[i + 1..].iter().find(|x| !x.starts_with(['<', '=', '?'])).copied().unwrap_or("");
                        self.declared(ask, path, e, outer)
                    }
                };
                let Some(id) = id else {
                    open = true;
                    continue;
                };
                let (found, unknown) = self.holds(ask, &id, holder);
                if found {
                    return Some(true);
                }
                open |= unknown;
            }
            if open {
                return Some(false).filter(|_| i + 1 < all.len());
            }
        }
        None
    }

    /// Does type `id` hold or inherit the members of `holder`; and does it have a supertype the
    /// project does not define?
    fn holds(&mut self, ask: &Ask, id: &Ident, holder: &Ident) -> (bool, bool) {
        let of = |id: &Ident| *id == *holder || holder.0 == id.0 && holder.1.strip_suffix(".Companion") == Some(&id.1);
        if of(id) {
            return (true, false);
        }
        let (supers, open) = self.supers(ask, id);
        (supers.iter().any(of), open)
    }

    /// The supertypes of `id`, and whether one of them is not the project's.
    fn supers(&mut self, ask: &Ask, id: &Ident) -> (HashSet<Ident>, bool) {
        let (mut seen, mut open) = (HashSet::new(), false);
        let mut next = vec![id.clone()];
        while let Some(id) = next.pop() {
            let named: Vec<(String, String)> = self
                .types(ask, last(&id.1))
                .iter()
                .filter(|t| t.id == id)
                .flat_map(|t| t.supers.iter().map(|s| (t.path.clone(), s.clone())))
                .collect();
            for (path, name) in named {
                match self.visible(ask, &path, &name) {
                    Some(up) if seen.insert(up.clone()) => next.push(up),
                    Some(_) => {}
                    None => open = true,
                }
            }
        }
        (seen, open)
    }

    /// The type called `name` that file `path` declares inside `outer`.
    fn declared(&mut self, ask: &Ask, path: &str, name: &str, outer: &str) -> Option<Ident> {
        let types = self.types(ask, name);
        let mut here: Vec<&Ident> = types.iter().filter(|t| t.path == path).map(|t| &t.id).collect();
        here.dedup();
        if here.len() > 1 {
            here.retain(|id| id.1.strip_suffix(name).map(|o| last(o.trim_end_matches('.'))) == Some(outer));
        }
        match here[..] {
            [id] => Some(id.clone()),
            [] if ask.lang == "swift" => self.visible(ask, path, name),
            _ => None,
        }
    }

    /// The one type file `path` can mean by `name`.
    fn visible(&mut self, ask: &Ask, path: &str, name: &str) -> Option<Ident> {
        if name == "?" {
            return None;
        }
        if let Some((first, rest)) = name.split_once('.')
            && ask.lang != "php"
        {
            let types = self.types(ask, last(name));
            if first.starts_with(|c: char| c.is_uppercase()) {
                let base = self.visible(ask, path, first);
                let id = base.map(|b| (b.0, format!("{}.{rest}", b.1)));
                return id.filter(|id| types.iter().any(|t| t.id == *id));
            }
            return one(types.iter().filter(|t| join(&t.id.0, &t.id.1) == name));
        }
        let header = self.header(ask, path);
        let local = |types: &[Type]| {
            let id = one(types.iter().filter(|t| t.path == path))?;
            // A nested type hides a top-level one only inside the type around it.
            (!id.1.contains('.') || types.iter().all(|t| t.id == id || t.id.1.contains('.'))).then_some(id)
        };
        match ask.lang {
            "java" | "kotlin" | "scala" => {
                if let Some((full, _)) = header.imports.iter().find(|(p, n)| n == name && !p.ends_with(".*")) {
                    let types = self.types(ask, last(full));
                    return one(types.iter().filter(|t| join(&t.id.0, &t.id.1) == *full));
                }
                let types = self.types(ask, name);
                local(&types).or_else(|| one(types.iter().filter(|t| t.id.0 == header.ns && t.id.1 == name))).or_else(|| {
                    let wild = |t: &Type| {
                        let holder = join(&t.id.0, &t.id.1).strip_suffix(name).unwrap_or("").trim_end_matches('.').to_string();
                        header.imports.iter().any(|(p, _)| p.strip_suffix(".*") == Some(&holder))
                            || ask.lang == "scala" && header.ns.strip_prefix(&holder).is_some_and(|r| r.starts_with('.'))
                    };
                    one(types.iter().filter(|t| wild(t)))
                })
            }
            "csharp" => {
                if header.imports.iter().any(|(p, n)| n == name && last(p) != p)
                    && header.imports.iter().any(|(p, n)| n == name && !p.ends_with(".*"))
                {
                    let full = &header.imports.iter().find(|(_, n)| n == name)?.0;
                    let types = self.types(ask, last(full));
                    return one(types.iter().filter(|t| join(&t.id.0, &t.id.1) == *full));
                }
                let types = self.types(ask, name);
                if let Some(id) = local(&types) {
                    return Some(id);
                }
                let mut ns = header.ns.as_str();
                loop {
                    if let Some(id) = one(types.iter().filter(|t| t.id.0 == ns && t.id.1 == name)) {
                        return Some(id);
                    }
                    if ns.is_empty() {
                        break;
                    }
                    ns = ns.rsplit_once('.').map_or("", |x| x.0);
                }
                one(types.iter().filter(|t| t.id.1 == name && header.imports.iter().any(|(p, _)| p.strip_suffix(".*") == Some(&t.id.0))))
            }
            "php" => {
                let (first, rest) = name.split_once('.').map_or((name, None), |(f, r)| (f, Some(r)));
                let full = match header.imports.iter().find(|(_, n)| n == first) {
                    Some((p, _)) => rest.map_or_else(|| p.clone(), |r| format!("{p}.{r}")),
                    None => join(&header.ns, name),
                };
                let types = self.types(ask, last(&full));
                one(types.iter().filter(|t| join(&t.id.0, &t.id.1) == full))
                    .or_else(|| rest.and_then(|_| one(types.iter().filter(|t| join(&t.id.0, &t.id.1) == name))))
            }
            "dart" => {
                let types = self.types(ask, name);
                let seen = self.dart_visible(ask, path);
                one(types.iter().filter(|t| seen.contains(&t.path)))
            }
            _ => {
                let types = self.types(ask, name);
                if types.is_empty() && ask.lang == "swift" {
                    return Some((String::new(), name.to_string()));
                }
                local(&types).or_else(|| one(types.iter())).or_else(|| {
                    // A nested type has no plain name in a file that never names the type around it.
                    let text = crate::guard::read_text(ask.root, path, crate::tsindex::MAX_FILE as usize, false)?;
                    let words: HashSet<&str> = text.split(|c: char| !c.is_alphanumeric() && c != '_').collect();
                    one(types.iter().filter(|t| t.id.1.split_once('.').is_none_or(|(outer, _)| words.contains(outer))))
                })
            }
        }
    }

    fn types(&mut self, ask: &Ask, name: &str) -> Rc<Vec<Type>> {
        let key = (ask.pid, name.to_string());
        if let Some(t) = self.types.get(&key) {
            return t.clone();
        }
        let rows: Vec<(String, String, Option<String>)> = ask
            .db
            .prepare_cached(&format!(
                "SELECT path, COALESCE(json_extract(meta,'$.parent'),''), json_extract(meta,'$.sup') FROM node
                 WHERE project_id = ?1 AND kind = 'symbol' AND source = 'treesitter' AND name = ?2 AND json_extract(meta,'$.k') IN {TYPES}"
            ))
            .and_then(|mut q| q.query_map(params![ask.pid, name], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect())
            .unwrap_or_default();
        let types = rows
            .into_iter()
            .filter(|(path, ..)| crate::lang::for_path(path).is_some_and(|l| related(l.name, ask.lang)))
            .map(|(path, parent, sup)| {
                let ns = self.header(ask, &path).ns.clone();
                let id = (ns.clone(), join(&inside(&ns, &parent), name));
                Type { path, id, supers: sup.map(|s| s.split('|').map(str::to_string).collect()).unwrap_or_default() }
            })
            .collect();
        self.types.entry(key).or_insert(Rc::new(types)).clone()
    }

    fn target(&mut self, ask: &Ask, id: i64) -> Option<Rc<Target>> {
        if let Some(t) = self.targets.get(&id) {
            return t.clone();
        }
        let t = self.load_target(ask, id).map(Rc::new);
        self.targets.insert(id, t.clone());
        t
    }

    fn load_target(&mut self, ask: &Ask, id: i64) -> Option<Target> {
        type Row = (i64, String, String, String, String, i64, Option<String>);
        let row = |r: &rusqlite::Row| -> rusqlite::Result<Row> {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?))
        };
        let cols = "id, path, name, COALESCE(json_extract(meta,'$.k'),''), COALESCE(json_extract(meta,'$.parent'),''),
                    COALESCE(json_extract(meta,'$.pid'),0), json_extract(meta,'$.ar')";
        let (_, path, name, kind, parent, container, arity) =
            ask.db.query_row(&format!("SELECT {cols} FROM node WHERE id = ?1"), [id], row).ok()?;
        let ns = self.header(ask, &path).ns.clone();
        let local = container != 0
            && ask
                .db
                .query_row("SELECT json_extract(meta,'$.k') FROM node WHERE id = ?1", [container], |r| r.get::<_, String>(0))
                .is_ok_and(|k| is_callable_kind(&k));
        let holder = inside(&ns, &parent);
        let same: Vec<Row> = ask
            .db
            .prepare_cached(&format!(
                "SELECT {cols} FROM node WHERE project_id = ?1 AND kind = 'symbol' AND source = 'treesitter' AND name = ?2"
            ))
            .and_then(|mut q| q.query_map(params![ask.pid, name], row)?.collect())
            .ok()?;
        let mut overload = |(other, p, _, k, par, ..): &Row| {
            *other != id
                && is_callable_kind(k)
                && if holder.is_empty() || local {
                    *p == path && *par == parent
                } else {
                    let ns2 = self.header(ask, p).ns.clone();
                    ns2 == ns && inside(&ns2, par) == holder
                }
        };
        let mut others = vec![];
        if !matches!(ask.lang, "objc" | "lua") && is_callable_kind(&kind) {
            for row in &same {
                if overload(row) {
                    others.push(row.6.as_deref().and_then(read_arity));
                }
            }
        }
        let holder = (!holder.is_empty() && !local).then_some((ns, holder));
        Some(Target { path, name, kind, holder, arity: arity.as_deref().and_then(read_arity), others })
    }

    fn has_member(&mut self, ask: &Ask, id: &Ident, name: &str) -> bool {
        self.any_named(ask, name, |k, parent| is_callable_kind(k) && parent == id.1)
    }

    fn is_function(&mut self, ask: &Ask, name: &str) -> bool {
        self.any_named(ask, name, |k, parent| k == "function" && parent.is_empty())
    }

    fn any_named(&self, ask: &Ask, name: &str, test: impl Fn(&str, &str) -> bool) -> bool {
        ask.db
            .prepare_cached(
                "SELECT COALESCE(json_extract(meta,'$.k'),''), COALESCE(json_extract(meta,'$.parent'),'') FROM node
                 WHERE project_id = ?1 AND kind = 'symbol' AND source = 'treesitter' AND name = ?2",
            )
            .and_then(|mut q| {
                let rows: Vec<(String, String)> =
                    q.query_map(params![ask.pid, name], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
                Ok(rows.iter().any(|(k, p)| test(k, p)))
            })
            .unwrap_or(true)
    }

    fn header(&mut self, ask: &Ask, path: &str) -> Rc<Header> {
        let key = (ask.pid, path.to_string());
        if let Some(h) = self.headers.get(&key) {
            return h.clone();
        }
        let lang = crate::lang::for_path(path).map_or("", |l| l.name);
        let h = match lang {
            "java" | "kotlin" | "scala" | "csharp" | "php" => {
                crate::guard::read_text(ask.root, path, crate::tsindex::MAX_FILE as usize, false).map(|t| header(lang, &t))
            }
            _ => Some(Header { ns: String::new(), imports: vec![] }),
        };
        let mut h = h.unwrap_or_else(|| Header { ns: "?".into(), imports: vec![] });
        if h.ns == "?" {
            h.ns = format!("\0{path}");
        }
        let h = Rc::new(h);
        self.headers.insert(key, h.clone());
        h
    }

    /// Dart: the files whose declarations `path` sees by plain name.
    fn dart_visible(&mut self, ask: &Ask, path: &str) -> Rc<HashSet<String>> {
        let key = (ask.pid, path.to_string());
        if let Some(s) = self.dart_seen.get(&key) {
            return s.clone();
        }
        let mut seen = HashSet::from([path.to_string()]);
        let mut library = vec![path.to_string()];
        library.extend(self.links(ask, path).iter().filter(|l| l.0 == "part of").map(|l| l.1.clone()));
        let mut next = vec![];
        for file in &library {
            seen.insert(file.clone());
            for (kind, to) in self.links(ask, file).iter() {
                match *kind {
                    "import" => next.push(to.clone()),
                    "part" => _ = seen.insert(to.clone()),
                    _ => {}
                }
            }
        }
        while let Some(file) = next.pop() {
            if seen.insert(file.clone()) {
                next.extend(self.links(ask, &file).iter().filter(|l| matches!(l.0, "export" | "part")).map(|l| l.1.clone()));
            }
        }
        let seen = Rc::new(seen);
        self.dart_seen.insert(key, seen.clone());
        seen
    }

    fn links(&mut self, ask: &Ask, path: &str) -> DartLinks {
        let key = (ask.pid, path.to_string());
        if let Some(l) = self.dart_links.get(&key) {
            return l.clone();
        }
        let files = self
            .dart_files
            .entry(ask.pid)
            .or_insert_with(|| {
                let rows = ask
                    .db
                    .prepare_cached("SELECT path FROM ts_file WHERE project_id = ?1 AND lang = 'dart'")
                    .and_then(|mut q| q.query_map([ask.pid], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<HashSet<String>>>());
                Rc::new(rows.unwrap_or_default())
            })
            .clone();
        let text = crate::guard::read_text(ask.root, path, crate::tsindex::MAX_FILE as usize, false).unwrap_or_default();
        let mut out = vec![];
        for (kind, uri) in dart_directives(&text) {
            let to = match uri.strip_prefix("package:").and_then(|u| u.split_once('/')) {
                Some((package, rest)) => files
                    .iter()
                    .filter(|f| f.strip_suffix(rest).is_some_and(|p| p == "lib/" || p.ends_with("/lib/")))
                    .find(|f| self.package(ask, &f[..f.len() - rest.len() - 4]).as_deref() == Some(package))
                    .cloned(),
                None if uri.contains(':') => None,
                None => Some(crate::tsindex::normalize(&format!("{}/{uri}", dir_of(path)))).filter(|f| files.contains(f)),
            };
            out.extend(to.map(|to| (kind, to)));
        }
        self.dart_links.entry(key).or_insert(Rc::new(out)).clone()
    }

    /// Dart: the name in the `pubspec.yaml` of directory `dir` (empty or ending in `/`).
    fn package(&mut self, ask: &Ask, dir: &str) -> Option<String> {
        self.packages
            .entry(dir.to_string())
            .or_insert_with(|| {
                let text = crate::guard::read_text(ask.root, &format!("{dir}pubspec.yaml"), 1 << 20, false)?;
                text.lines().find_map(|l| l.strip_prefix("name:")).map(|n| n.trim().trim_matches(['"', '\'']).to_string())
            })
            .clone()
    }
}

/// The one type among `types`; a type declared in parts counts once.
fn one<'a>(types: impl Iterator<Item = &'a Type>) -> Option<Ident> {
    let ids: HashSet<&Ident> = types.map(|t| &t.id).collect();
    (ids.len() == 1).then(|| ids.into_iter().next().cloned()).flatten()
}

fn related(a: &str, b: &str) -> bool {
    a == b || matches!((a, b), ("java" | "kotlin" | "scala", "java" | "kotlin" | "scala"))
}

/// A container path without the namespace some grammars put around it.
fn inside(ns: &str, parent: &str) -> String {
    let parent = parent.replace('\\', ".").replace("::", ".");
    if parent == ns {
        return String::new();
    }
    let rest = parent.strip_prefix(ns).and_then(|r| r.strip_prefix('.')).filter(|_| !ns.is_empty()).map(str::to_string);
    rest.unwrap_or(parent)
}

/// The package or namespace a file declares (`?` for several) and its imports.
fn header(lang: &str, text: &str) -> Header {
    let mut spaces: Vec<String> = vec![];
    let mut imports = vec![];
    let mut push = |path: &str, alias: Option<&str>| {
        let path = path.trim().trim_start_matches('\\').replace('\\', ".").replace("._", ".*");
        let name = alias.unwrap_or(last(&path)).trim().to_string();
        imports.push((path, name));
    };
    let mut conditions = 0;
    for line in text.lines() {
        // C#: what stands in an `#if` may not be compiled.
        let mark = line.trim_start();
        conditions = if mark.starts_with("#if") { conditions + 1 } else { conditions - i32::from(mark.starts_with("#endif")) };
        if lang == "csharp" && conditions > 0 && !mark.starts_with("namespace ") {
            continue;
        }
        let line = line.trim().trim_start_matches('\u{feff}').trim_start_matches("global ");
        let head = line.split("//").next().unwrap_or("").trim().trim_end_matches(['{', ';']).trim();
        match lang {
            "csharp" => {
                if let Some(ns) = head.strip_prefix("namespace ") {
                    spaces.push(ns.trim().to_string());
                } else if let Some(u) = head.strip_prefix("using ").filter(|_| line.contains(';') && !line.contains('(')) {
                    match u.split_once('=') {
                        Some((alias, path)) => push(path, Some(alias)),
                        None if u.starts_with("static ") => push(u, Some("")),
                        None if !u.contains(' ') => push(&format!("{u}.*"), None),
                        None => {}
                    }
                }
            }
            "php" => {
                let head = head.trim_start_matches("<?php").trim();
                if let Some(ns) = head.strip_prefix("namespace ") {
                    spaces.push(ns.trim().replace('\\', "."));
                } else if let Some(u) = head.strip_prefix("use ").filter(|u| !u.starts_with(['(', '$'])) {
                    let (prefix, list) = match line.split_once('{') {
                        Some((p, l)) => (p.trim_start_matches("use ").trim(), l.trim_end_matches([';', '}', ' '])),
                        None => ("", u),
                    };
                    for item in
                        list.split(',').map(str::trim).filter(|i| !i.is_empty() && !i.starts_with("function ") && !i.starts_with("const "))
                    {
                        let (path, alias) = item.split_once(" as ").map_or((item, None), |(p, a)| (p, Some(a)));
                        push(&format!("{prefix}{path}"), alias);
                    }
                }
            }
            _ => {
                if let Some(ns) = head.strip_prefix("package ").filter(|n| !n.starts_with("object ")) {
                    spaces.push(ns.trim().replace('`', ""));
                } else if let Some(path) = head.strip_prefix("import ") {
                    let path = path.trim_start_matches("static ").trim();
                    if let Some((base, list)) = path.split_once('{') {
                        for item in list.trim_end_matches('}').split(',').map(str::trim) {
                            let (name, alias) =
                                item.split_once("=>").or(item.split_once(" as ")).map_or((item, None), |(p, a)| (p.trim(), Some(a)));
                            push(&format!("{base}{name}"), alias);
                        }
                    } else {
                        let (path, alias) = path.split_once(" as ").map_or((path, None), |(p, a)| (p, Some(a)));
                        push(path, alias);
                    }
                }
            }
        }
    }
    let ns = match (&spaces[..], lang) {
        ([], _) => String::new(),
        (all, "scala") => all.join("."),
        ([one], _) => one.clone(),
        ([first, rest @ ..], _) if rest.iter().all(|s| s == first) => first.clone(),
        _ => "?".to_string(),
    };
    Header { ns, imports }
}

/// Dart: `import`, `export`, `part` and `part of` with their files. An import with a prefix gives
/// no plain names.
fn dart_directives(text: &str) -> Vec<(&'static str, String)> {
    let mut out = vec![];
    let mut rest = text;
    while let Some((statement, tail)) = rest.split_once(';') {
        rest = tail;
        let code: Vec<&str> = statement.lines().map(str::trim).filter(|l| !l.starts_with("//") && !l.starts_with('@')).collect();
        let code = code.join(" ");
        let code = code.trim();
        let Some(kind) = ["import ", "export ", "part of ", "part "].into_iter().find(|k| code.starts_with(k)) else {
            if code.contains('{') {
                break;
            }
            continue;
        };
        let uri = code[kind.len()..].trim();
        let Some(quote) = uri.chars().next().filter(|c| matches!(c, '\'' | '"')) else { continue };
        let Some((uri, after)) = uri[1..].split_once(quote) else { continue };
        if !after.contains(" as ") {
            out.push((kind.trim_end(), uri.to_string()));
        }
    }
    out
}
