use crate::tscode::TSym;
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use tree_sitter::Node;

type Site = (u32, u32, u32);
type Module = Vec<String>;

#[derive(Debug, Default, Deserialize, Serialize)]
pub(crate) struct File {
    traits: Vec<Declaration>,
    #[serde(default)]
    types: Vec<Declaration>,
    impls: Vec<Block>,
    modules: Vec<Module>,
    #[serde(default)]
    opaque_modules: bool,
}

#[derive(Debug, Deserialize, Serialize)]
struct Declaration {
    start: u32,
    site: Site,
    name: String,
    module: Option<Module>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Block {
    site: Site,
    module: Option<Module>,
    segments: Vec<String>,
    hint: Option<String>,
    header: String,
    #[serde(default)]
    self_type: Option<String>,
    line: u32,
    end: u32,
    methods: Vec<u32>,
    #[serde(default)]
    attributed_methods: Vec<u32>,
}

fn site(n: Node<'_>) -> Site {
    let start = n.start_position();
    (start.row as u32 + 1, start.column as u32, n.end_position().column as u32)
}

fn attributed(mut n: Node<'_>) -> bool {
    while let Some(prev) = n.prev_named_sibling() {
        match prev.kind() {
            "attribute_item" => return true,
            "line_comment" | "block_comment" => n = prev,
            _ => break,
        }
    }
    false
}

fn conditional_scope(node: Node<'_>, src: &[u8]) -> bool {
    node.named_children(&mut node.walk())
        .take_while(|child| matches!(child.kind(), "inner_attribute_item" | "line_comment" | "block_comment"))
        .filter(|child| child.kind() == "inner_attribute_item")
        .filter_map(|child| child.named_child(0)?.named_child(0)?.utf8_text(src).ok())
        .any(|name| matches!(name, "cfg" | "cfg_attr"))
}

fn item_macro(node: Node<'_>) -> bool {
    let Some(mut parent) = node.parent() else { return false };
    if parent.kind() == "expression_statement" {
        let Some(scope) = parent.parent() else { return false };
        parent = scope;
    }
    matches!(parent.kind(), "source_file" | "block")
        || parent.kind() == "declaration_list" && parent.parent().is_some_and(|item| item.kind() == "mod_item")
}

/// A module path within the file, excluding blocks and modules selected by attributes.
fn module_of(mut n: Node<'_>, src: &[u8]) -> Option<Module> {
    if attributed(n) || n.child_by_field_name("body").is_some_and(|body| conditional_scope(body, src)) {
        return None;
    }
    let mut path = vec![];
    loop {
        let parent = n.parent()?;
        if conditional_scope(parent, src) {
            return None;
        }
        if parent.kind() == "source_file" {
            path.reverse();
            return Some(path);
        }
        if parent.kind() != "declaration_list" {
            return None;
        }
        n = parent.parent()?;
        if n.kind() != "mod_item" || attributed(n) {
            return None;
        }
        path.push(n.child_by_field_name("name")?.utf8_text(src).ok()?.to_string());
    }
}

pub(crate) fn extract<'a>(nodes: impl Iterator<Item = Node<'a>>, src: &[u8], hint: impl Fn(Node<'a>, &[String]) -> Option<String>) -> File {
    let mut out = File::default();
    for node in nodes {
        let field = |k| node.child_by_field_name(k);
        match node.kind() {
            "mod_item" if field("body").is_none() => {
                let Some(mut module) = module_of(node, src) else {
                    out.opaque_modules = true;
                    continue;
                };
                if let Some(name) = field("name").and_then(|n| n.utf8_text(src).ok()) {
                    module.push(name.to_string());
                    out.modules.push(module);
                }
            }
            "macro_invocation" => {
                let includes_file = field("macro")
                    .and_then(|n| n.utf8_text(src).ok())
                    .is_some_and(|name| name.rsplit("::").next().is_some_and(|last| last.trim() == "include"));
                if includes_file || item_macro(node) {
                    out.opaque_modules = true;
                }
            }
            "trait_item" | "struct_item" | "enum_item" | "union_item" | "type_item" => {
                if let Some(name) = field("name")
                    && let Ok(text) = name.utf8_text(src)
                {
                    let declarations = if node.kind() == "trait_item" { &mut out.traits } else { &mut out.types };
                    declarations.push(Declaration {
                        start: node.start_byte() as u32,
                        site: site(name),
                        name: text.to_string(),
                        module: module_of(node, src),
                    });
                }
            }
            "impl_item" => {
                let Some(body) = field("body") else { continue };
                let Some(mut path) = field("trait") else { continue };
                let mut cursor = node.walk();
                if node.children(&mut cursor).any(|ch| ch.kind() == "!") {
                    continue;
                }
                if path.kind() == "generic_type" {
                    let Some(inner) = path.child_by_field_name("type") else { continue };
                    path = inner;
                }
                let token = path.child_by_field_name("name").unwrap_or(path);
                let segments = crate::tsindex::rust_segments(path.utf8_text(src).unwrap_or("")).unwrap_or_default();
                let hint = hint(node, &segments);
                let segments = if path.utf8_text(src).unwrap_or("").starts_with("::") { vec![] } else { segments };
                let header = String::from_utf8_lossy(&src[node.start_byte()..body.start_byte()]);
                let mut methods = vec![];
                let mut attributed_methods = vec![];
                for method in body.named_children(&mut body.walk()).filter(|n| n.kind() == "function_item") {
                    let offsets = if attributed(method) { &mut attributed_methods } else { &mut methods };
                    offsets.push(method.start_byte() as u32);
                }
                out.impls.push(Block {
                    site: site(token),
                    module: module_of(node, src),
                    segments,
                    hint: hint.or_else(|| token.utf8_text(src).ok().map(str::to_string)),
                    header: header.split_whitespace().collect::<Vec<_>>().join(" "),
                    self_type: field("type").and_then(|ty| crate::tsindex::rust_type_name(ty, src)),
                    line: node.start_position().row as u32 + 1,
                    end: node.end_position().row as u32 + 1,
                    methods,
                    attributed_methods,
                });
            }
            _ => {}
        }
    }
    out
}

type Files = BTreeMap<String, File>;
type Crate<'a> = BTreeMap<Module, &'a str>;
type Contexts<'a> = HashMap<&'a str, Vec<(usize, &'a [String])>>;

fn load(c: &Connection, pid: i64) -> Result<Files> {
    let mut q =
        c.prepare_cached("SELECT path, rust_traits FROM ts_file WHERE project_id = ?1 AND lang = 'rust' AND rust_traits IS NOT NULL")?;
    let mut files = Files::new();
    for row in q.query_map([pid], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
        let (path, json) = row?;
        files.insert(path, serde_json::from_str(&json)?);
    }
    Ok(files)
}

fn crate_root(path: &str) -> bool {
    let (dir, file) = path.rsplit_once('/').unwrap_or(("", path));
    let folder = dir.rsplit('/').next().unwrap_or("");
    let target_dir = |dir: &str| {
        dir == "src/bin" || dir.ends_with("/src/bin") || matches!(dir.rsplit('/').next(), Some("examples" | "tests" | "benches"))
    };
    matches!(file, "lib.rs" | "main.rs") && matches!(folder, "" | "src")
        || file == "build.rs" && (folder != "src" || dir.is_empty())
        || target_dir(dir)
        || file == "main.rs" && dir.rsplit_once('/').is_some_and(|(parent, _)| target_dir(parent))
}

fn crates(files: &Files) -> Vec<Crate<'_>> {
    files
        .keys()
        .filter(|path| crate_root(path))
        .map(|path| {
            let mut krate = Crate::new();
            let base = path.rsplit_once('/').map_or(String::new(), |(base, _)| format!("{base}/"));
            add_modules(files, path, &base, &[], &mut krate);
            krate
        })
        .collect()
}

fn standard_targets(c: &Connection, pid: i64) -> Result<bool> {
    let mut q = c.prepare_cached(
        "SELECT p.root, n.path FROM project p JOIN node n ON n.project_id = p.id
         WHERE p.id = ?1 AND n.kind = 'file' AND n.name = 'Cargo.toml'",
    )?;
    let mut rows = q.query([pid])?;
    while let Some(r) = rows.next()? {
        let root = std::path::PathBuf::from(r.get::<_, String>(0)?);
        let path = r.get_ref(1)?.as_str()?;
        let Some(text) = crate::guard::read_text(&root.join(path), path, 1 << 20, false) else { return Ok(false) };
        let Ok(manifest) = toml::from_str::<toml::Value>(&text) else { return Ok(false) };
        let package = manifest.get("package");
        let auto = ["autolib", "autobins", "autoexamples", "autotests", "autobenches"];
        if auto.iter().any(|key| package.and_then(|p| p.get(key)).and_then(toml::Value::as_bool) == Some(false))
            || package.and_then(|p| p.get("build")).is_some_and(toml::Value::is_str)
            || manifest.get("lib").and_then(|lib| lib.get("path")).is_some()
            || ["bin", "example", "test", "bench"].iter().any(|key| {
                manifest.get(key).and_then(toml::Value::as_array).is_some_and(|targets| targets.iter().any(|t| t.get("path").is_some()))
            })
        {
            return Ok(false);
        }
    }
    Ok(true)
}

fn add_modules<'a>(files: &'a Files, at: &'a str, base: &str, module: &[String], krate: &mut Crate<'a>) {
    if module.len() >= 64 {
        return;
    }
    krate.insert(module.to_vec(), at);
    for local in &files[at].modules {
        let child = format!("{base}{}", local.join("/"));
        let flat = format!("{child}.rs");
        let nested = format!("{child}/mod.rs");
        let key = match (files.get_key_value(&flat), files.get_key_value(&nested)) {
            (Some((path, _)), None) | (None, Some((path, _))) => path,
            _ => continue,
        };
        let full = [module, local].concat();
        add_modules(files, key, &format!("{child}/"), &full, krate);
    }
}

fn declaration<'a>(declarations: &'a [Declaration], path: &[String]) -> Option<&'a Declaration> {
    let (name, module) = path.split_last()?;
    let mut matches = declarations.iter().filter(|t| t.name == *name && t.module.as_deref() == Some(module));
    let found = matches.next()?;
    matches.next().is_none().then_some(found)
}

fn crate_decl<'a>(
    files: &'a Files,
    krate: &Crate<'a>,
    path: &[String],
    declarations: impl Fn(&File) -> &[Declaration],
) -> Option<(&'a str, &'a Declaration)> {
    (0..path.len()).rev().find_map(|n| {
        let file = *krate.get(&path[..n])?;
        declaration(declarations(&files[file]), &path[n..]).map(|decl| (file, decl))
    })
}

pub(crate) fn crate_traits(c: &Connection, pid: i64, path: &str) -> Result<Vec<TSym>> {
    crate_types(c, pid, path, false)
}

pub(crate) fn crate_types(c: &Connection, pid: i64, path: &str, include_concrete: bool) -> Result<Vec<TSym>> {
    let Some(segments) = crate::tsindex::rust_segments(path) else { return Ok(vec![]) };
    let Some(name) = segments.last() else { return Ok(vec![]) };
    let files = load(c, pid)?;
    let mut positions = std::collections::HashSet::new();
    for krate in crates(&files) {
        if let Some((file, decl)) = crate_decl(&files, &krate, &segments, |f| &f.traits) {
            positions.insert((file, decl.start));
        }
        if include_concrete && let Some((file, decl)) = crate_decl(&files, &krate, &segments, |f| &f.types) {
            positions.insert((file, decl.start));
        }
    }
    let mut matches = vec![];
    for decl in crate::tscode::resolve(c, pid, name)?
        .into_iter()
        .filter(|s| s.name == *name && (s.kind == "interface" || include_concrete && crate::tsindex::is_type_kind(&s.kind)))
    {
        if start(c, pid, decl.id)?.is_some_and(|offset| positions.contains(&(decl.path.as_str(), offset))) {
            matches.push(decl);
        }
    }
    Ok(matches)
}

fn exact_path<'a>(
    files: &'a Files,
    crates: &[Crate<'a>],
    contexts: &Contexts<'_>,
    file: &'a str,
    block: &Block,
) -> Option<(&'a str, &'a Declaration)> {
    let scope = block.module.as_deref()?;
    let (first, tail) = block.segments.split_first()?;
    let local = match first.as_str() {
        "crate" => None,
        "self" => Some([scope, tail].concat()),
        "super" => {
            let up = block.segments.iter().take_while(|s| *s == "super").count();
            (up <= scope.len()).then(|| [&scope[..scope.len() - up], &block.segments[up..]].concat())
        }
        _ => Some([scope, &block.segments].concat()),
    };
    if let Some(local) = &local
        && let Some(decl) = declaration(&files[file].traits, local)
    {
        return Some((file, decl));
    }
    let mut found = None;
    for &(index, prefix) in contexts.get(file)? {
        let full = if let Some(local) = &local {
            [prefix, local.as_slice()].concat()
        } else if first == "crate" {
            tail.to_vec()
        } else {
            let ups = block.segments.iter().take_while(|s| *s == "super").count();
            let external = ups - scope.len();
            [&prefix[..prefix.len().checked_sub(external)?], &block.segments[ups..]].concat()
        };
        let (target, decl) = crate_decl(files, &crates[index], &full, |f| &f.traits)?;
        if found.is_some_and(|(path, start)| path != target || start != decl.start) {
            return None;
        }
        found = Some((target, decl.start));
    }
    let (path, start) = found?;
    Some((path, files[path].traits.iter().find(|decl| decl.start == start)?))
}

fn start(c: &Connection, pid: i64, id: i64) -> Result<Option<u32>> {
    Ok(c.query_row("SELECT json_extract(meta, '$.rs_start') FROM node WHERE project_id = ?1 AND id = ?2", params![pid, id], |r| r.get(0))
        .optional()?
        .flatten())
}

pub(crate) struct Implementor {
    pub path: String,
    block: Block,
    pub certain: bool,
}

impl Implementor {
    pub(crate) fn row(&self) -> String {
        format!(
            "{}  {}:{}-{}  {}",
            self.block.header,
            self.path,
            self.block.line,
            self.block.end,
            if self.certain { "certain" } else { "guess" },
        )
    }

    pub(crate) fn methods(&self) -> impl Iterator<Item = (u32, bool)> + '_ {
        self.block
            .methods
            .iter()
            .map(|&offset| (offset, self.certain))
            .chain(self.block.attributed_methods.iter().map(|&offset| (offset, false)))
    }
}

pub(crate) fn implementors(c: &Connection, pid: i64, target: &TSym) -> Result<Vec<Implementor>> {
    let Some(start) = start(c, pid, target.id)? else { return Ok(vec![]) };
    let files = load(c, pid)?;
    let Some(decl) = files.get(&target.path).and_then(|f| f.traits.iter().find(|t| t.start == start)) else { return Ok(vec![]) };
    let target_symbol =
        if crate::scip::rust_fresh(c, pid)? { crate::scip::rust_symbol_at(c, pid, &target.path, decl.site, true)? } else { None };
    // Another target can load the same file with a different meaning for crate:: or super::.
    let crates = if files.values().all(|f| !f.opaque_modules) && standard_targets(c, pid)? { crates(&files) } else { vec![] };
    let mut contexts = Contexts::new();
    for (index, krate) in crates.iter().enumerate() {
        for (module, path) in krate {
            contexts.entry(path).or_default().push((index, module));
        }
    }
    if files.iter().any(|(path, file)| !file.modules.is_empty() && !contexts.contains_key(path.as_str())) {
        contexts.clear();
    }
    let mut out = vec![];
    for (path, file) in &files {
        for block in &file.impls {
            let resolved = if let Some(symbol) = &target_symbol
                && let Some(reference) = crate::scip::rust_symbol_at(c, pid, path, block.site, false)?
            {
                Some(&reference == symbol)
            } else {
                exact_path(&files, &crates, &contexts, path, block).map(|(path, decl)| path == target.path && decl.start == start)
            };
            if resolved == Some(true) || resolved.is_none() && block.hint.as_deref() == Some(&target.name) {
                out.push(Implementor { path: path.clone(), block: block.clone(), certain: resolved == Some(true) });
            }
        }
    }
    Ok(out)
}

pub(crate) fn type_impl_candidates(c: &Connection, pid: i64, name: &str) -> Result<Vec<Implementor>> {
    let mut candidates = vec![];
    for (path, file) in load(c, pid)? {
        for block in file.impls.into_iter().filter(|block| block.self_type.as_deref() == Some(name)) {
            candidates.push(Implementor { path: path.clone(), block, certain: false });
        }
    }
    Ok(candidates)
}
