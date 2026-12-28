//! Resolve an indexed JS/TS import through relative modules with unique, current bindings.

use rusqlite::{Connection, params};
use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;
use tree_sitter::{Node, Parser, Tree};

pub(crate) struct Modules<'a> {
    db: &'a Connection,
    root: &'a Path,
    pid: i64,
    indexed_only: bool,
    files: HashMap<String, Option<Rc<Module>>>,
    current: HashMap<String, bool>,
    paths: HashMap<(String, String), Option<String>>,
    acyclic: HashMap<String, bool>,
    supported_config: HashMap<String, bool>,
}

struct Module {
    source: Vec<u8>,
    tree: Tree,
}

enum Export<'a> {
    Local(Node<'a>),
    Remote(Node<'a>, Option<Node<'a>>),
}

enum ExportBinding {
    Found { id: i64, path: String },
    Missing { path: String },
    MissingModule { importer: String, specifier: String },
}

impl<'a> Modules<'a> {
    pub(crate) fn indexed(db: &'a Connection, root: &'a Path, pid: i64) -> Self {
        Self { indexed_only: true, ..Self::live(db, root, pid) }
    }

    pub(crate) fn live(db: &'a Connection, root: &'a Path, pid: i64) -> Self {
        Self {
            db,
            root,
            pid,
            indexed_only: false,
            files: HashMap::new(),
            current: HashMap::new(),
            paths: HashMap::new(),
            acyclic: HashMap::new(),
            supported_config: HashMap::new(),
        }
    }

    pub(crate) fn resolve(&mut self, importer: &str, specifier: &str, export: &str) -> Option<i64> {
        if !*self.current.entry(importer.to_owned()).or_insert_with(|| source_unchanged(self.db, self.root, self.pid, importer)) {
            return None;
        }
        let ExportBinding::Found { id, .. } = self.export_binding(importer, specifier, export)? else { return None };
        self.relative_graph_acyclic(importer, &mut HashSet::new(), &mut 1024).then_some(id)
    }

    /// A current import still follows the base binding until the old export is missing.
    pub(crate) fn removed_export(&mut self, base: &mut Self, importer: &str, specifier: &str, export: &str) -> Option<(i64, bool)> {
        let old_module = base.path(importer, specifier)?;
        let ExportBinding::Found { id, path } = base.export_binding(importer, specifier, export)? else { return None };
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
            let module = self.module(&path)?;
            let Some(binding) = module.export(&export) else {
                return (!module.could_export(&export)).then_some(ExportBinding::Missing { path });
            };
            let (source, name) = match binding {
                Export::Remote(source, name) => (source, name),
                Export::Local(name) => match module.local(name)? {
                    Export::Local(binding) => {
                        let id = self.indexed_id(&path, &module, binding)?;
                        return Some(ExportBinding::Found { id, path });
                    }
                    Export::Remote(source, name) => (source, name),
                },
            };
            importer = path;
            specifier = module.string(source)?.to_owned();
            export = match name {
                Some(name) => module.string(name).or_else(|| module.text(name))?,
                None => "default",
            }
            .to_owned();
        }
        None
    }

    fn path(&mut self, importer: &str, specifier: &str) -> Option<String> {
        if !*self.supported_config.entry(importer.to_owned()).or_insert_with(|| resolution_config_supported(self.root, importer)) {
            return None;
        }
        let key = (importer.to_owned(), specifier.to_owned());
        self.paths
            .entry(key)
            .or_insert_with(|| {
                let indexed = self.indexed_only.then_some((self.db, self.pid));
                module_path(self.root, importer, specifier, indexed)
            })
            .clone()
    }

    fn module(&mut self, path: &str) -> Option<Rc<Module>> {
        self.files.entry(path.to_owned()).or_insert_with(|| load(self.db, self.root, self.pid, path)).clone()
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
            module.static_sources().into_iter().all(|source| {
                if !relative_specifier(source) {
                    return true;
                }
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

    fn indexed_id(&self, path: &str, module: &Module, binding: Node<'_>) -> Option<i64> {
        let mut statement = self
            .db
            .prepare_cached(
                "SELECT id FROM node WHERE project_id = ?1 AND path = ?2 AND name = ?3 AND line = ?4
               AND source = 'treesitter' AND kind = 'symbol' AND json_extract(meta, '$.k') = 'function'
               AND json_extract(meta, '$.pid') IS NULL LIMIT 2",
            )
            .ok()?;
        let mut rows = statement.query(params![self.pid, path, module.text(binding)?, binding.start_position().row as i64 + 1]).ok()?;
        let id = rows.next().ok()??.get(0).ok()?;
        rows.next().ok()?.is_none().then_some(id)
    }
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

fn load(db: &Connection, root: &Path, pid: i64, path: &str) -> Option<Rc<Module>> {
    let source = indexed_source(db, root, pid, path)?;
    std::str::from_utf8(&source).ok()?;
    if source.contains(&b'\\') {
        return None;
    }
    let lang = crate::lang::for_path(path).filter(|lang| lang.family == "js")?;
    let mut parser = Parser::new();
    parser.set_language(&lang.language()).ok()?;
    let tree = parser.parse(&source, None)?;
    if tree.root_node().has_error() || commonjs_exports(tree.root_node(), &source) {
        return None;
    }
    Some(Rc::new(Module { source, tree }))
}

fn commonjs_exports(root: Node<'_>, source: &[u8]) -> bool {
    let mut nodes = vec![root];
    while let Some(node) = nodes.pop() {
        nodes.extend(node.named_children(&mut node.walk()));
        if node.kind() == "identifier" && node.utf8_text(source) == Ok("exports")
            || matches!(node.kind(), "member_expression" | "subscript_expression")
                && node.child_by_field_name("object").is_some_and(|object| object.utf8_text(source) == Ok("module"))
        {
            return true;
        }
    }
    false
}

fn resolution_config_supported(root: &Path, importer: &str) -> bool {
    let Some(parent) = Path::new(importer).parent() else { return false };
    for directory in parent.ancestors() {
        for name in ["tsconfig.json", "jsconfig.json"] {
            let file = root.join(directory).join(name);
            let metadata = match file.symlink_metadata() {
                Ok(metadata) => metadata,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => return false,
            };
            if !metadata.is_file() || metadata.len() > crate::tsindex::MAX_FILE {
                return false;
            }
            let Some(config) = std::fs::read(file).ok().and_then(|source| serde_json::from_slice::<serde_json::Value>(&source).ok()) else {
                return false;
            };
            if !config.is_object() || config.get("extends").is_some() {
                return false;
            }
            if let Some(options) = config.get("compilerOptions")
                && options
                    .as_object()
                    .is_none_or(|options| ["moduleSuffixes", "rootDirs", "paths", "baseUrl"].iter().any(|key| options.contains_key(*key)))
            {
                return false;
            }
        }
    }
    true
}

fn relative_specifier(specifier: &str) -> bool {
    specifier.starts_with("./") || specifier.starts_with("../")
}

fn module_path(root: &Path, importer: &str, specifier: &str, indexed: Option<(&Connection, i64)>) -> Option<String> {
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
    let base_text = base.to_str()?;
    let mut candidates = vec![base.clone()];
    const EXTENSIONS: &[&str] = &["ts", "tsx", "d.ts", "mts", "d.mts", "cts", "d.cts", "js", "jsx", "mjs", "cjs", "json", "node"];
    match base.extension().and_then(|ext| ext.to_str()) {
        None => {
            candidates.extend(EXTENSIONS.iter().map(|ext| PathBuf::from(format!("{base_text}.{ext}"))));
            candidates.extend(EXTENSIONS.iter().map(|ext| base.join(format!("index.{ext}"))));
            candidates.push(base.join("package.json"));
        }
        Some("js") => candidates.extend(["ts", "tsx", "d.ts", "jsx"].map(|ext| base.with_extension(ext))),
        Some("jsx") => candidates.push(base.with_extension("tsx")),
        Some("mjs") => candidates.extend(["mts", "d.mts"].map(|ext| base.with_extension(ext))),
        Some("cjs") => candidates.extend(["cts", "d.cts"].map(|ext| base.with_extension(ext))),
        _ => {}
    }
    let mut found = None;
    for candidate in candidates {
        // Build the same graph from the same indexed paths. Queries also check the live
        // candidate set so ignored, unsupported or newly added files can invalidate it.
        if let Some((db, pid)) = indexed {
            let tracked: bool = db
                .prepare_cached("SELECT EXISTS(SELECT 1 FROM ts_file WHERE project_id = ?1 AND path = ?2)")
                .ok()?
                .query_row(params![pid, candidate.to_str()?], |r| r.get(0))
                .ok()?;
            if !tracked {
                continue;
            }
        }
        let mut full = root.to_path_buf();
        let mut components = candidate.components().peekable();
        while let Some(component) = components.next() {
            full.push(component);
            if crate::tiers::is_denied_path(full.strip_prefix(root).ok()?.to_str()?) {
                return None;
            }
            match full.symlink_metadata() {
                Ok(metadata) if metadata.is_symlink() => return None,
                Ok(metadata) if metadata.is_dir() => continue,
                Ok(metadata) if metadata.is_file() && components.peek().is_none() => {
                    if found.replace(candidate.to_str()?.to_owned()).is_some() {
                        return None;
                    }
                }
                Ok(_) => break,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => break,
                Err(_) => return None,
            }
        }
    }
    found
}

impl Module {
    fn text(&self, node: Node<'_>) -> Option<&str> {
        node.utf8_text(&self.source).ok()
    }

    fn string(&self, node: Node<'_>) -> Option<&str> {
        let text = self.text(node)?;
        text.strip_prefix('"').and_then(|s| s.strip_suffix('"')).or_else(|| text.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
    }

    fn static_sources(&self) -> Vec<&str> {
        let root = self.tree.root_node();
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

    fn could_export(&self, wanted: &str) -> bool {
        let root = self.tree.root_node();
        root.named_children(&mut root.walk()).filter(|node| node.kind() == "export_statement" && !type_only(*node)).any(|node| {
            if token(node, "*") || child(node, "namespace_export").is_some() {
                return true;
            }
            if token(node, "default") {
                return wanted == "default";
            }
            if let Some(clause) = child(node, "export_clause") {
                return clause.named_children(&mut clause.walk()).filter(|item| item.kind() == "export_specifier").any(|item| {
                    item.child_by_field_name("alias")
                        .or_else(|| item.child_by_field_name("name"))
                        .is_none_or(|name| self.text(name) == Some(wanted) || self.string(name) == Some(wanted))
                });
            }
            let Some(declaration) = node.child_by_field_name("declaration") else { return true };
            let names = declaration_names(declaration);
            let has_pattern = declaration.named_children(&mut declaration.walk()).any(|n| {
                n.kind() == "variable_declarator" && n.child_by_field_name("name").is_some_and(|name| name.kind() != "identifier")
            });
            has_pattern || names.is_empty() || names.iter().any(|name| self.text(*name) == Some(wanted))
        })
    }

    fn export(&self, wanted: &str) -> Option<Export<'_>> {
        let root = self.tree.root_node();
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

    fn local(&self, name: Node<'_>) -> Option<Export<'_>> {
        let wanted = self.text(name)?;
        let root = self.tree.root_node();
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
        let found = found?;
        let mut nodes = vec![root];
        while let Some(node) = nodes.pop() {
            nodes.extend(node.named_children(&mut node.walk()));
            if node.kind() == "with_statement" || node.kind() == "identifier" && self.text(node) == Some("eval") {
                return None;
            }
            if !matches!(node.kind(), "identifier" | "shorthand_property_identifier_pattern")
                || self.text(node) != Some(wanted)
                || allowed.contains(&node.id())
            {
                continue;
            }
            let parent = node.parent()?;
            if !(matches!(parent.kind(), "export_specifier" | "export_statement")
                || parent.kind() == "call_expression" && parent.child_by_field_name("function") == Some(node))
            {
                return None;
            }
        }
        Some(found)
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
