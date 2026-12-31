//! Resolve an indexed JS/TS import through relative modules with unique, current bindings.

use rusqlite::{Connection, params};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;
use tree_sitter::Node;

/// The top-level function `name` of the file `path`, when there is exactly one.
type OnlyFunction<'a> = Box<dyn Fn(&str, &str) -> Option<i64> + 'a>;

pub(crate) struct Modules<'a> {
    db: &'a Connection,
    root: &'a Path,
    pid: i64,
    /// While the index is written: its files, which are the whole project then.
    indexed: Option<HashSet<String>>,
    only_function: OnlyFunction<'a>,
    files: HashMap<String, Option<Rc<Exports>>>,
    current: HashMap<String, bool>,
    paths: HashMap<(String, String), Option<String>>,
    acyclic: HashMap<String, bool>,
    /// By module path: its functions, by name and line.
    functions: HashMap<String, HashMap<(String, i64), Option<i64>>>,
    /// By module path and export: the bindings [`Modules::resolve`] followed.
    exports: HashMap<(String, String), Option<(i64, bool)>>,
    supported_config: HashMap<PathBuf, bool>,
}

/// What an ES module exports, as its syntax shows it. The index stores it with the file.
#[derive(Debug, Default, serde::Deserialize, serde::Serialize)]
pub(crate) struct Exports {
    /// `None` for a name whose binding stays in doubt.
    names: BTreeMap<String, Option<Target>>,
    /// Other names may be exported too (`export *`).
    open: bool,
    /// The relative modules it loads.
    sources: Vec<String>,
}

#[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
enum Target {
    Local {
        name: String,
        line: i64,
        /// A declared function is ready before any module of an import cycle runs.
        hoisted: bool,
    },
    Remote {
        source: String,
        name: String,
    },
}

/// One parsed module, while its [`Exports`] are read.
struct Module<'a> {
    source: &'a [u8],
    root: Node<'a>,
    /// By name: the occurrences that may bind or write it.
    binders: HashMap<&'a str, Vec<usize>>,
}

enum Export<'a> {
    Local(Node<'a>),
    Remote(Node<'a>, Option<Node<'a>>),
}

enum ExportBinding {
    Found {
        id: i64,
        path: String,
        hoisted: bool,
    },
    Missing {
        path: String,
    },
    MissingModule {
        importer: String,
        specifier: String,
    },
    /// The module gives the name something its syntax does not show.
    Doubt {
        path: String,
        export: String,
    },
    /// The name may come through `export *`.
    Open,
}

/// Where an import of a removed or no longer exported function leads now.
pub(crate) enum Rebound {
    Function(i64),
    Doubt { path: String, export: String },
    Open,
    Outside,
    Missing,
}

impl<'a> Modules<'a> {
    pub(crate) fn indexed(db: &'a Connection, root: &'a Path, pid: i64, only_function: impl Fn(&str, &str) -> Option<i64> + 'a) -> Self {
        let paths = db
            .prepare_cached("SELECT path FROM ts_file WHERE project_id = ?1")
            .and_then(|mut q| q.query_map([pid], |r| r.get(0))?.collect::<rusqlite::Result<HashSet<String>>>());
        Self { indexed: Some(paths.unwrap_or_default()), only_function: Box::new(only_function), ..Self::live(db, root, pid) }
    }

    pub(crate) fn live(db: &'a Connection, root: &'a Path, pid: i64) -> Self {
        Self {
            db,
            root,
            pid,
            indexed: None,
            only_function: Box::new(|_, _| None),
            files: HashMap::new(),
            current: HashMap::new(),
            paths: HashMap::new(),
            acyclic: HashMap::new(),
            functions: HashMap::new(),
            exports: HashMap::new(),
            supported_config: HashMap::new(),
        }
    }

    pub(crate) fn resolve(&mut self, importer: &str, specifier: &str, export: &str) -> Option<i64> {
        if !self.is_current(importer) {
            return None;
        }
        let key = (self.path(importer, specifier)?, export.to_owned());
        let known = self.exports.get(&key).copied();
        let (id, hoisted) = match known {
            Some(known) => known?,
            None => {
                let found = match self.export_binding(importer, specifier, export) {
                    Some(ExportBinding::Found { id, hoisted, .. }) => Some((id, hoisted)),
                    _ => None,
                };
                self.exports.insert(key, found);
                found?
            }
        };
        (hoisted || self.relative_graph_acyclic(importer, &mut HashSet::new(), &mut 1024)).then_some(id)
    }

    /// A current import still follows the base binding until the old export is missing.
    pub(crate) fn removed_export(&mut self, base: &mut Self, importer: &str, specifier: &str, export: &str) -> Option<(i64, bool)> {
        let old_module = base.path(importer, specifier)?;
        let ExportBinding::Found { id, path, .. } = base.export_binding(importer, specifier, export)? else { return None };
        if !base.relative_graph_acyclic(&old_module, &mut HashSet::new(), &mut 1024) {
            return None;
        }
        match self.export_binding(importer, specifier, export)? {
            ExportBinding::Missing { path: current } if current == path => {
                Some((id, self.relative_graph_acyclic(importer, &mut HashSet::new(), &mut 1024)))
            }
            ExportBinding::MissingModule { importer, specifier }
                if base.path(&importer, &specifier).as_ref() == Some(&path)
                    && self.root.join(&path).symlink_metadata().is_err_and(|err| err.kind() == std::io::ErrorKind::NotFound) =>
            {
                Some((id, false))
            }
            _ => None,
        }
    }

    /// The function that the import led to in `base`, whether that is certain, and what it means now.
    pub(crate) fn rebound(&mut self, base: &mut Self, importer: &str, specifier: &str, export: &str) -> Option<(i64, bool, Rebound)> {
        let old_module = base.path(importer, specifier)?;
        let ExportBinding::Found { id, hoisted, .. } = base.export_binding(importer, specifier, export)? else { return None };
        let proven = hoisted || base.relative_graph_acyclic(&old_module, &mut HashSet::new(), &mut 1024);
        let now = match self.export_binding(importer, specifier, export)? {
            ExportBinding::Found { id, .. } => Rebound::Function(id),
            ExportBinding::Missing { .. } => Rebound::Missing,
            ExportBinding::MissingModule { specifier, .. } if !relative_specifier(&specifier) => Rebound::Outside,
            ExportBinding::MissingModule { .. } => return None,
            ExportBinding::Doubt { path, export } => Rebound::Doubt { path, export },
            ExportBinding::Open => Rebound::Open,
        };
        Some((id, proven, now))
    }

    fn export_binding(&mut self, importer: &str, specifier: &str, export: &str) -> Option<ExportBinding> {
        let mut importer = importer.to_owned();
        let mut specifier = specifier.to_owned();
        let mut export = export.to_owned();
        let mut seen = HashSet::new();
        for _ in 0..64 {
            let Some(path) = self.path(&importer, &specifier) else {
                return Some(ExportBinding::MissingModule { importer, specifier });
            };
            if !seen.insert((path.clone(), export.clone())) {
                return None;
            }
            let Some(module) = self.module(&path) else {
                return self.exports_nothing(&path).then_some(ExportBinding::Missing { path });
            };
            let Some(target) = module.names.get(&export) else {
                return Some(if module.open { ExportBinding::Open } else { ExportBinding::Missing { path } });
            };
            let Some(target) = target.clone() else { return Some(ExportBinding::Doubt { path, export }) };
            match target {
                Target::Local { name, line, hoisted } => {
                    let id = self.indexed_id(&path, &name, line)?;
                    return Some(ExportBinding::Found { id, path, hoisted });
                }
                Target::Remote { source, name } => (importer, specifier, export) = (path, source, name),
            }
        }
        None
    }

    /// Whether a file that is no ES module gives nothing to an import either.
    fn exports_nothing(&self, path: &str) -> bool {
        let source = indexed_source(self.db, self.root, self.pid, path);
        source.and_then(|source| String::from_utf8(source).ok()).is_some_and(|text| shares_nothing(&text))
    }

    fn path(&mut self, importer: &str, specifier: &str) -> Option<String> {
        if !resolution_config_supported(self.root, Path::new(importer).parent()?, &mut self.supported_config) {
            return None;
        }
        let key = (importer.to_owned(), specifier.to_owned());
        self.paths.entry(key).or_insert_with(|| module_path(self.root, importer, specifier, self.indexed.as_ref())).clone()
    }

    fn module(&mut self, path: &str) -> Option<Rc<Exports>> {
        let known = self.files.get(path).cloned();
        known.unwrap_or_else(|| {
            let module = self.stored(path).map(Rc::new);
            self.files.insert(path.to_owned(), module.clone());
            module
        })
    }

    /// The file still has the text the index read.
    fn is_current(&mut self, path: &str) -> bool {
        if self.indexed.is_some() {
            return true;
        }
        let (db, root, pid) = (self.db, self.root, self.pid);
        *self.current.entry(path.to_owned()).or_insert_with(|| source_unchanged(db, root, pid, path))
    }

    fn stored(&mut self, path: &str) -> Option<Exports> {
        if !self.is_current(path) {
            return None;
        }
        let (db, pid) = (self.db, self.pid);
        let exports: Option<String> = db
            .prepare_cached("SELECT js_exports FROM ts_file WHERE project_id = ?1 AND path = ?2")
            .ok()?
            .query_row(params![pid, path], |r| r.get(0))
            .ok()?;
        serde_json::from_str(&exports?).ok()
    }

    fn relative_graph_acyclic(&mut self, path: &str, active: &mut HashSet<String>, remaining: &mut usize) -> bool {
        if let Some(&acyclic) = self.acyclic.get(path) {
            return acyclic;
        }
        if *remaining == 0 || active.len() >= 64 || !active.insert(path.to_owned()) {
            return false;
        }
        *remaining -= 1;
        let acyclic = self.module(path).is_some_and(|module| {
            module.sources.iter().all(|source| {
                self.path(path, source).is_some_and(|dependency| {
                    let script = crate::lang::for_path(&dependency).is_some_and(|lang| lang.family == "js")
                        || dependency.ends_with(".mts")
                        || dependency.ends_with(".cts");
                    !script || self.relative_graph_acyclic(&dependency, active, remaining)
                })
            })
        });
        active.remove(path);
        self.acyclic.insert(path.to_owned(), acyclic);
        acyclic
    }

    /// The one top-level function of the index at that place.
    fn indexed_id(&mut self, path: &str, name: &str, line: i64) -> Option<i64> {
        if let Some(id) = (self.only_function)(name, path)
            && self.db.prepare_cached("SELECT line FROM node WHERE id = ?1").ok()?.query_row([id], |r| r.get(0)) == Ok(line)
        {
            return Some(id);
        }
        if !self.functions.contains_key(path) {
            let mut functions = HashMap::new();
            let mut statement = self
                .db
                .prepare_cached(
                    "SELECT name, line, id FROM node WHERE project_id = ?1 AND path = ?2
                   AND source = 'treesitter' AND kind = 'symbol' AND json_extract(meta, '$.k') = 'function'
                   AND json_extract(meta, '$.pid') IS NULL",
                )
                .ok()?;
            let mut rows = statement.query(params![self.pid, path]).ok()?;
            while let Some(row) = rows.next().ok()? {
                let id = row.get(2).ok()?;
                functions.entry((row.get(0).ok()?, row.get(1).ok()?)).and_modify(|id| *id = None).or_insert(Some(id));
            }
            self.functions.insert(path.to_owned(), functions);
        }
        *self.functions[path].get(&(name.to_owned(), line))?
    }
}

fn shares_nothing(text: &str) -> bool {
    !["export", "module", "import", "define", "\\"].iter().any(|word| text.contains(word))
}

/// The functions of `old` that some name exported, and that this name does not lead to in `new`:
/// (name, line).
pub(crate) fn unexported(path: &str, old: &str, new: &str) -> Vec<(String, i64)> {
    let read = |text: &str| {
        let mut parser = tree_sitter::Parser::new();
        parser.set_language(&crate::lang::for_path(path)?.language()).ok()?;
        let tree = parser.parse(text, None)?;
        let nodes = named_nodes(tree.root_node());
        Exports::read(&nodes, &occurrences(&nodes, text.as_bytes()), text.as_bytes())
    };
    let Some(was) = read(old) else { return vec![] };
    let now = match read(new) {
        Some(now) => now,
        None if shares_nothing(new) => Exports::default(),
        None => return vec![],
    };
    let mut out: Vec<(String, i64)> = was
        .names
        .into_iter()
        .filter_map(|(export, target)| {
            let Some(Target::Local { name, line, .. }) = target else { return None };
            let kept = matches!(now.names.get(&export), Some(Some(Target::Local { name: now, .. })) if *now == name);
            (!kept).then_some((name, line))
        })
        .collect();
    out.dedup();
    out
}

pub(crate) fn source_unchanged(db: &Connection, root: &Path, pid: i64, path: &str) -> bool {
    indexed_source(db, root, pid, path).is_some()
}

pub(crate) fn indexed_source(db: &Connection, root: &Path, pid: i64, path: &str) -> Option<Vec<u8>> {
    if crate::tiers::is_denied_path(path) {
        return None;
    }
    let hash: String =
        db.query_row("SELECT hash FROM ts_file WHERE project_id = ?1 AND path = ?2", params![pid, path], |r| r.get(0)).ok()?;
    let file = root.join(path);
    let metadata = file.symlink_metadata().ok()?;
    if !metadata.is_file() || metadata.len() > crate::tsindex::MAX_FILE {
        return None;
    }
    let source = std::fs::read(file).ok()?;
    (crate::tsindex::content_hash(&source) == hash).then_some(source)
}

/// Exports that the syntax alone does not name: a CommonJS write or an escaped name.
fn unreadable_exports(node: Node<'_>, source: &[u8]) -> bool {
    match node.kind() {
        "identifier" if node.utf8_text(source) == Ok("exports") => true,
        "member_expression" | "subscript_expression" => {
            node.child_by_field_name("object").is_some_and(|object| object.utf8_text(source) == Ok("module"))
        }
        "string" => {
            node.parent().is_some_and(|n| matches!(n.kind(), "import_specifier" | "export_specifier" | "namespace_export"))
                && source[node.byte_range()].contains(&b'\\')
        }
        _ => escaped_identifier(node, source),
    }
}

/// Every named node of the tree, parents first.
pub(crate) fn named_nodes(root: Node<'_>) -> Vec<Node<'_>> {
    let mut nodes = vec![root];
    let mut cursor = root.walk();
    let mut entering = true;
    loop {
        if entering && cursor.goto_first_child() || cursor.goto_next_sibling() {
            entering = cursor.node().is_named();
            if entering {
                nodes.push(cursor.node());
            }
        } else if cursor.goto_parent() {
            entering = false;
        } else {
            return nodes;
        }
    }
}

/// The leaves of a file that spell each name.
pub(crate) type Occurrences<'t, 's> = HashMap<&'s str, Vec<Node<'t>>>;

pub(crate) fn occurrences<'t, 's>(nodes: &[Node<'t>], source: &'s [u8]) -> Occurrences<'t, 's> {
    let spells =
        |name: &str| !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'$' || !b.is_ascii());
    let mut out = Occurrences::new();
    for &node in nodes {
        if node.named_child_count() == 0
            && let Ok(name) = node.utf8_text(source)
            && spells(name)
        {
            out.entry(name).or_default().push(node);
        }
    }
    out
}

/// `cl\u0065an` is another spelling of `clean`.
pub(crate) fn escaped_identifier(node: Node<'_>, source: &[u8]) -> bool {
    node.kind().ends_with("identifier") && source[node.byte_range()].contains(&b'\\')
}

/// This occurrence of a name neither declares nor writes a variable.
pub(crate) fn only_reads(node: Node<'_>) -> bool {
    let is = |parent: Node<'_>, field: &str, child: Node<'_>| parent.child_by_field_name(field) == Some(child);
    let Some(mut parent) = node.parent() else { return false };
    match node.kind() {
        // An enum's members are names inside its body.
        "property_identifier" if matches!(parent.kind(), "enum_body" | "enum_assignment") => return !is(parent, "name", node),
        "property_identifier"
        | "private_property_identifier"
        | "statement_identifier"
        | "string_fragment"
        | "shorthand_property_identifier" => {
            return true;
        }
        "type_identifier" => return !is(parent, "name", node),
        "identifier" => {}
        _ => return false,
    }
    let mut child = node;
    // `(clean as any) = other` is a write.
    while matches!(parent.kind(), "parenthesized_expression" | "as_expression" | "satisfies_expression" | "non_null_expression") {
        child = parent;
        let Some(next) = parent.parent() else { return false };
        parent = next;
    }
    match parent.kind() {
        "call_expression" => is(parent, "function", child),
        "new_expression" => is(parent, "constructor", child),
        "member_expression" => is(parent, "object", child),
        "assignment_expression" | "augmented_assignment_expression" | "for_in_statement" | "assignment_pattern" => {
            is(parent, "right", child)
        }
        "pair" | "variable_declarator" | "public_field_definition" => is(parent, "value", child),
        "arrow_function" => is(parent, "body", child),
        "import_specifier" => is(parent, "name", child) && parent.child_by_field_name("alias").is_some(),
        "arguments"
        | "array"
        | "spread_element"
        | "return_statement"
        | "expression_statement"
        | "binary_expression"
        | "unary_expression"
        | "ternary_expression"
        | "await_expression"
        | "template_substitution"
        | "subscript_expression"
        | "sequence_expression"
        | "jsx_expression"
        | "export_specifier"
        | "type_query"
        | "if_statement"
        | "while_statement" => true,
        "export_statement" => is(parent, "value", child),
        _ => false,
    }
}

const CONFIG_FILES_MAX: usize = 32;

/// No `tsconfig.json` or `jsconfig.json` in or above `directory` moves a relative import.
fn resolution_config_supported(root: &Path, directory: &Path, known: &mut HashMap<PathBuf, bool>) -> bool {
    if let Some(&supported) = known.get(directory) {
        return supported;
    }
    let here = ["tsconfig.json", "jsconfig.json"].iter().all(|name| {
        let file = directory.join(name);
        match root.join(&file).symlink_metadata() {
            Err(err) if matches!(err.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => true,
            Err(_) => false,
            Ok(_) => config_keeps_relative_imports(root, file),
        }
    });
    let supported = here && directory.parent().is_none_or(|parent| resolution_config_supported(root, parent, known));
    known.insert(directory.to_owned(), supported);
    supported
}

/// `config` and the files it extends and references leave relative imports to the file system.
/// `paths` and `baseUrl` apply to other specifiers only.
fn config_keeps_relative_imports(root: &Path, config: PathBuf) -> bool {
    let mut seen = HashSet::new();
    let mut files = vec![(config, Vec::new())];
    while let Some((file, chain)) = files.pop() {
        if chain.contains(&file) {
            return false;
        }
        if !seen.insert(file.clone()) {
            continue;
        }
        if seen.len() > CONFIG_FILES_MAX {
            return false;
        }
        let Some(config) = read_config(&root.join(&file)) else { return false };
        let directory = file.parent().unwrap_or(Path::new(""));
        match config.get("compilerOptions") {
            None => {}
            Some(serde_json::Value::Object(options)) => {
                if options.contains_key("moduleSuffixes") || options.contains_key("rootDirs") {
                    return false;
                }
                if let Some(paths) = options.get("paths")
                    && paths.as_object().is_none_or(|paths| paths.keys().any(|key| key.starts_with('.')))
                {
                    return false;
                }
            }
            Some(_) => return false,
        }
        let bases = match config.get("extends") {
            None => vec![],
            Some(serde_json::Value::Array(bases)) => bases.iter().collect(),
            Some(base) => vec![base],
        };
        for base in bases {
            let Some(base) = base.as_str().and_then(|base| extended_config(root, directory, base)) else { return false };
            let mut chain = chain.clone();
            chain.push(file.clone());
            files.push((base, chain));
        }
        let references = match config.get("references") {
            None => &[][..],
            Some(serde_json::Value::Array(references)) => references,
            Some(_) => return false,
        };
        for reference in references {
            let Some(path) = reference.get("path").and_then(|path| path.as_str()).and_then(|path| within(directory, path)) else {
                return false;
            };
            // A project may refer to one that refers back, so a reference starts a new chain.
            files.push((if root.join(&path).is_dir() { path.join("tsconfig.json") } else { path }, Vec::new()));
        }
    }
    true
}

/// `path` from `directory`, when it stays in the project.
fn within(directory: &Path, path: &str) -> Option<PathBuf> {
    let mut out = directory.to_path_buf();
    for part in Path::new(path).components() {
        match part {
            Component::Normal(part) => out.push(part),
            Component::CurDir => {}
            Component::ParentDir if out.pop() => {}
            _ => return None,
        }
    }
    Some(out)
}

fn extended_config(root: &Path, directory: &Path, base: &str) -> Option<PathBuf> {
    let existing = |path: PathBuf| {
        let named = PathBuf::from(format!("{}.json", path.to_str()?));
        [path.clone(), named, path.join("tsconfig.json")].into_iter().find(|path| root.join(path).is_file())
    };
    if relative_specifier(base) {
        return existing(within(directory, base)?);
    }
    if base.starts_with(['/', '.']) || base.contains(['\\', ':']) {
        return None;
    }
    // The nearest installed copy of the package answers, by what its `package.json` says.
    let names = if base.starts_with('@') { 2 } else { 1 };
    let end = base.match_indices('/').nth(names - 1).map_or(base.len(), |(at, _)| at);
    let (package, inside) = (&base[..end], base[end..].trim_start_matches('/'));
    let home = directory.ancestors().map(|dir| dir.join("node_modules").join(package)).find(|home| root.join(home).exists())?;
    let manifest = |dir: &Path| {
        let file = root.join(dir).join("package.json");
        if file.exists() { read_config(&file) } else { Some(serde_json::json!({})) }
    };
    let settings = manifest(&home)?;
    if let Some(exports) = settings.get("exports") {
        // Conditions and patterns are left to the compiler.
        let key = if inside.is_empty() { ".".to_string() } else { format!("./{inside}") };
        let to = exports.get(&key).or(inside.is_empty().then_some(exports))?.as_str()?;
        return Some(within(&home, to)?).filter(|file| root.join(file).is_file());
    }
    let at = within(&home, inside)?;
    if inside.is_empty() || !root.join(&at).is_file() && root.join(&at).is_dir() {
        let settings = if inside.is_empty() { settings } else { manifest(&at)? };
        if let Some(named) = settings.get("tsconfig") {
            return Some(within(&at, named.as_str()?)?).filter(|file| root.join(file).is_file());
        }
        return Some(at.join("tsconfig.json")).filter(|file| root.join(file).is_file());
    }
    existing(at)
}

/// A config file is JSON with comments and trailing commas.
pub(crate) fn read_config(file: &Path) -> Option<serde_json::Value> {
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > crate::tsindex::MAX_FILE {
        return None;
    }
    let source = std::fs::read_to_string(file).ok()?;
    let source = source.trim_start_matches('\u{feff}').as_bytes();
    let mut json = Vec::with_capacity(source.len());
    let mut at = 0;
    while at < source.len() {
        let rest = &source[at..];
        if rest[0] == b'"' {
            let mut end = 1;
            while end < rest.len() && rest[end] != b'"' {
                end += if rest[end] == b'\\' { 2 } else { 1 };
            }
            json.extend_from_slice(rest.get(..=end)?);
            at += end + 1;
        } else if rest.starts_with(b"//") {
            at += rest.iter().position(|&b| b == b'\n').unwrap_or(rest.len());
        } else if rest.starts_with(b"/*") {
            at += rest.windows(2).skip(2).position(|w| w == b"*/")? + 4;
        } else {
            if matches!(rest[0], b'}' | b']') {
                let kept = json.trim_ascii_end();
                if kept.ends_with(b",") {
                    json.truncate(kept.len() - 1);
                }
            }
            json.push(rest[0]);
            at += 1;
        }
    }
    serde_json::from_slice::<serde_json::Value>(&json).ok().filter(|config| config.is_object())
}

fn relative_specifier(specifier: &str) -> bool {
    specifier.starts_with("./") || specifier.starts_with("../")
}

fn module_path(root: &Path, importer: &str, specifier: &str, indexed: Option<&HashSet<String>>) -> Option<String> {
    if !relative_specifier(specifier)
        || specifier.contains(['\\', '%', '?', '#', '\0'])
        || specifier.ends_with('/')
        || specifier.ends_with("/.")
        || specifier.ends_with("/..")
    {
        return None;
    }
    let mut base = Path::new(importer).parent()?.to_path_buf();
    let mut descended = false;
    for part in Path::new(specifier).components() {
        match part {
            Component::Normal(part) => {
                base.push(part);
                descended = true;
            }
            Component::CurDir => {}
            Component::ParentDir if !descended && base.pop() => {}
            _ => return None,
        }
    }
    let base = base.to_str()?;
    const EXTENSIONS: &[&str] =
        &[".ts", ".tsx", ".d.ts", ".mts", ".d.mts", ".cts", ".d.cts", ".js", ".jsx", ".mjs", ".cjs", ".json", ".node"];
    let (stem, others): (&str, &[&str]) = match Path::new(base).extension().and_then(|ext| ext.to_str()) {
        Some("js") => (base.strip_suffix(".js")?, &[".ts", ".tsx", ".d.ts", ".jsx"]),
        Some("jsx") => (base.strip_suffix(".jsx")?, &[".tsx"]),
        Some("mjs") => (base.strip_suffix(".mjs")?, &[".mts", ".d.mts"]),
        Some("cjs") => (base.strip_suffix(".cjs")?, &[".cts", ".d.cts"]),
        Some("ts" | "tsx" | "mts" | "cts" | "json" | "node" | "css") => (base, &[]),
        // `./user.service` names `user.service.ts`.
        _ => (base, EXTENSIONS),
    };
    let directory: &[&str] = if others.len() == EXTENSIONS.len() { EXTENSIONS } else { &[] };
    let suffixes = std::iter::once(("", ""))
        .chain(others.iter().map(|ext| ("", *ext)))
        .chain(directory.iter().map(|ext| ("/index", *ext)))
        .chain((!directory.is_empty()).then_some(("/package", ".json")));
    let mut found = None;
    let mut candidate = String::with_capacity(base.len() + 16);
    for (i, (index, extension)) in suffixes.enumerate() {
        candidate.clear();
        candidate.push_str(if i == 0 { base } else { stem });
        candidate.push_str(index);
        candidate.push_str(extension);
        // Build the same graph from the same indexed paths. Queries also check the live
        // candidate set so ignored, unsupported or newly added files can invalidate it.
        let exists = match indexed {
            Some(paths) => paths.contains(&candidate),
            None => module_file(root, &candidate)?,
        };
        if exists && found.replace(candidate.clone()).is_some() {
            return None;
        }
    }
    found
}

/// Whether `path` is a file of the project. `None` when a link or a private path is in the way.
fn module_file(root: &Path, path: &str) -> Option<bool> {
    let mut full = root.to_path_buf();
    let mut components = Path::new(path).components().peekable();
    while let Some(component) = components.next() {
        full.push(component);
        if crate::tiers::is_denied_path(full.strip_prefix(root).ok()?.to_str()?) {
            return None;
        }
        match full.symlink_metadata() {
            Ok(metadata) if metadata.is_symlink() => return None,
            Ok(metadata) if metadata.is_dir() => continue,
            Ok(metadata) => return Some(metadata.is_file() && components.peek().is_none()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Some(false),
            Err(_) => return None,
        }
    }
    Some(false)
}

impl Exports {
    /// `nodes` is [`named_nodes`]. `None` for a file that is no plain ES module.
    pub(crate) fn read(nodes: &[Node<'_>], occurrences: &Occurrences<'_, '_>, source: &[u8]) -> Option<Self> {
        let &root = nodes.first()?;
        let statements = || root.named_children(&mut root.walk()).collect::<Vec<_>>();
        if root.has_error()
            || std::str::from_utf8(source).is_err()
            || !statements().iter().any(|n| matches!(n.kind(), "import_statement" | "export_statement"))
        {
            return None;
        }
        let mut module = Module { source, root, binders: HashMap::new() };
        let mut names = vec![];
        for statement in statements() {
            if let Some(clause) = child(statement, "export_clause") {
                names.extend(clause.named_children(&mut clause.walk()).filter_map(|n| n.child_by_field_name("name")));
            }
            let declaration = statement.child_by_field_name("declaration").into_iter().flat_map(declaration_names);
            names.extend(declaration.chain(statement.child_by_field_name("value")));
        }
        for name in names {
            let name = module.text(name)?;
            let binders = occurrences
                .get(name)
                .into_iter()
                .flatten()
                .filter(|n| matches!(n.kind(), "identifier" | "shorthand_property_identifier_pattern") && !only_reads(**n));
            module.binders.insert(name, binders.map(|n| n.id()).collect());
        }
        // Most files hold none of these words, which spares a look at every node.
        let text = std::str::from_utf8(source).ok()?;
        let holds = |words: &[&str]| words.iter().any(|word| text.contains(word));
        if holds(&["exports", "module", "\\"]) && nodes.iter().any(|n| unreadable_exports(*n, source)) {
            return None;
        }
        let dynamic = occurrences.contains_key("eval") || holds(&["with"]) && nodes.iter().any(|n| n.kind() == "with_statement");
        let mut out = Self {
            sources: module.static_sources().into_iter().filter(|s| relative_specifier(s)).map(str::to_owned).collect(),
            ..Self::default()
        };
        out.sources.sort_unstable();
        out.sources.dedup();
        for statement in statements().into_iter().filter(|n| n.kind() == "export_statement" && !type_only(*n)) {
            let (names, open) = module.exported_names(statement);
            out.open |= open;
            for name in names {
                if !out.names.contains_key(name) {
                    out.names.insert(name.to_owned(), if dynamic { None } else { module.target(name) });
                }
            }
        }
        Some(out)
    }
}

impl<'t> Module<'t> {
    fn target(&self, export: &str) -> Option<Target> {
        let binding = match self.export(export)? {
            Export::Local(name) => self.local(name)?,
            remote => remote,
        };
        Some(match binding {
            Export::Local(binding) => Target::Local {
                name: self.text(binding)?.to_owned(),
                line: binding.start_position().row as i64 + 1,
                hoisted: binding.parent().is_some_and(|n| n.kind() == "function_declaration"),
            },
            Export::Remote(source, name) => Target::Remote {
                source: self.string(source)?.to_owned(),
                name: match name {
                    Some(name) => self.string(name).or_else(|| self.text(name))?,
                    None => "default",
                }
                .to_owned(),
            },
        })
    }

    fn text(&self, node: Node<'_>) -> Option<&'t str> {
        node.utf8_text(self.source).ok()
    }

    fn string(&self, node: Node<'_>) -> Option<&'t str> {
        let text = self.text(node)?;
        text.strip_prefix('"').and_then(|s| s.strip_suffix('"')).or_else(|| text.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
    }

    fn static_sources(&self) -> Vec<&'t str> {
        let root = self.root;
        let mut sources = Vec::new();
        for statement in root.named_children(&mut root.walk()) {
            if !matches!(statement.kind(), "import_statement" | "export_statement") || type_only(statement) {
                continue;
            }
            if let Some(source) = statement.child_by_field_name("source").and_then(|node| self.string(node)) {
                sources.push(source);
            }
        }
        sources
    }

    /// The names one export statement gives, and whether it may give others.
    fn exported_names(&self, statement: Node<'_>) -> (Vec<&'t str>, bool) {
        if token(statement, "*") || child(statement, "namespace_export").is_some() {
            return (vec![], true);
        }
        if token(statement, "default") {
            return (vec!["default"], false);
        }
        if let Some(clause) = child(statement, "export_clause") {
            let mut cursor = clause.walk();
            let names: Vec<_> = clause
                .named_children(&mut cursor)
                .filter(|n| n.kind() == "export_specifier")
                .map(|item| {
                    let name = item.child_by_field_name("alias").or_else(|| item.child_by_field_name("name"))?;
                    self.string(name).or_else(|| self.text(name))
                })
                .collect();
            let open = names.contains(&None);
            return (names.into_iter().flatten().collect(), open);
        }
        let Some(declaration) = statement.child_by_field_name("declaration") else { return (vec![], true) };
        let names = declaration_names(declaration);
        let has_pattern = declaration
            .named_children(&mut declaration.walk())
            .any(|n| n.kind() == "variable_declarator" && n.child_by_field_name("name").is_some_and(|name| name.kind() != "identifier"));
        let open = has_pattern || names.is_empty();
        (names.into_iter().filter_map(|name| self.text(name)).collect(), open)
    }

    fn export(&self, wanted: &str) -> Option<Export<'t>> {
        let root = self.root;
        let mut found = None;
        for statement in root.named_children(&mut root.walk()).filter(|n| n.kind() == "export_statement") {
            if type_only(statement) || child(statement, "import_attribute").is_some() {
                continue;
            }
            let mut entries = Vec::new();
            let source = statement.child_by_field_name("source");
            if let Some(clause) = child(statement, "export_clause") {
                for item in clause.named_children(&mut clause.walk()).filter(|n| n.kind() == "export_specifier" && !type_only(*n)) {
                    let name = item.child_by_field_name("name")?;
                    let alias = item.child_by_field_name("alias").unwrap_or(name);
                    if self.text(alias) == Some(wanted) || self.string(alias) == Some(wanted) {
                        entries.push(source.map_or(Export::Local(name), |source| Export::Remote(source, Some(name))));
                    }
                }
            } else if token(statement, "default") && wanted == "default" {
                let name = statement
                    .child_by_field_name("declaration")
                    .and_then(|n| n.child_by_field_name("name"))
                    .or_else(|| statement.child_by_field_name("value").filter(|n| n.kind() == "identifier"))?;
                entries.push(Export::Local(name));
            } else if !token(statement, "default")
                && let Some(declaration) = statement.child_by_field_name("declaration")
                && declaration.kind() != "function_signature"
            {
                entries.extend(declaration_names(declaration).into_iter().filter(|n| self.text(*n) == Some(wanted)).map(Export::Local));
            }
            for entry in entries {
                if found.replace(entry).is_some() {
                    return None;
                }
            }
        }
        found
    }

    fn local(&self, name: Node<'_>) -> Option<Export<'t>> {
        let wanted = self.text(name)?;
        let root = self.root;
        let mut found = None;
        let mut allowed = HashSet::new();
        for statement in root.named_children(&mut root.walk()) {
            if statement.kind() == "import_statement" {
                if let Some((local, source, exported)) = self.import(statement, wanted) {
                    allowed.insert(local.id());
                    if found.replace(Export::Remote(source, exported)).is_some() {
                        return None;
                    }
                }
                continue;
            }
            let declaration = if statement.kind() == "export_statement" {
                let Some(declaration) = statement.child_by_field_name("declaration") else { continue };
                declaration
            } else {
                statement
            };
            for binding in declaration_names(declaration).into_iter().filter(|n| self.text(*n) == Some(wanted)) {
                allowed.insert(binding.id());
                if declaration.kind() == "function_signature" {
                    continue;
                }
                let callable = matches!(declaration.kind(), "function_declaration" | "generator_function_declaration")
                    || declaration.kind() == "lexical_declaration"
                        && token(declaration, "const")
                        && binding
                            .parent()?
                            .child_by_field_name("value")
                            .is_some_and(|n| matches!(n.kind(), "arrow_function" | "function_expression"));
                if !callable || found.replace(Export::Local(binding)).is_some() {
                    return None;
                }
            }
        }
        let written = self.binders.get(wanted).is_some_and(|binders| binders.iter().any(|binder| !allowed.contains(binder)));
        found.filter(|_| !written)
    }

    fn import<'a>(&self, statement: Node<'a>, wanted: &str) -> Option<(Node<'a>, Node<'a>, Option<Node<'a>>)> {
        if type_only(statement) || child(statement, "import_attribute").is_some() {
            return None;
        }
        let source = statement.child_by_field_name("source")?;
        let clause = child(statement, "import_clause")?;
        for item in clause.named_children(&mut clause.walk()) {
            if item.kind() == "identifier" && self.text(item) == Some(wanted) {
                return Some((item, source, None));
            }
            if item.kind() == "named_imports" {
                for entry in item.named_children(&mut item.walk()).filter(|n| n.kind() == "import_specifier" && !type_only(*n)) {
                    let name = entry.child_by_field_name("name")?;
                    let local = entry.child_by_field_name("alias").unwrap_or(name);
                    if self.text(local) == Some(wanted) {
                        return Some((local, source, Some(name)));
                    }
                }
            }
        }
        None
    }
}

fn type_only(node: Node<'_>) -> bool {
    token(node, "type") || token(node, "typeof")
}

fn token(node: Node<'_>, kind: &str) -> bool {
    node.children(&mut node.walk()).any(|n| !n.is_named() && n.kind() == kind)
}

fn child<'a>(node: Node<'a>, kind: &str) -> Option<Node<'a>> {
    node.named_children(&mut node.walk()).find(|n| n.kind() == kind)
}

fn declaration_names(node: Node<'_>) -> Vec<Node<'_>> {
    if matches!(node.kind(), "lexical_declaration" | "variable_declaration") {
        return node
            .named_children(&mut node.walk())
            .filter(|n| n.kind() == "variable_declarator")
            .filter_map(|n| n.child_by_field_name("name").filter(|n| n.kind() == "identifier"))
            .collect();
    }
    node.child_by_field_name("name").filter(|n| matches!(n.kind(), "identifier" | "type_identifier")).into_iter().collect()
}
