//! Which files can run a changed definition, judged by who names it.
//!
//! Code runs only when other code names it: a function by its name, a method through the type whose
//! object holds it. Every mention counts, in strings too, so this keeps too much and never decides
//! what a name means. Code that runs when a file is loaded needs no mention, so whoever loads the
//! file counts.

use crate::lang;
use rayon::prelude::*;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;
use tree_sitter::Node;

/// One statement at the top of a file.
#[derive(Debug, Default)]
struct Unit {
    first: usize,
    last: usize,
    /// What it binds.
    names: Vec<String>,
    /// It does something else than bind when the file is loaded.
    acts: bool,
    import: bool,
    /// Other files get these names, or all names, from here.
    exports: bool,
    star: bool,
    /// Another name that an import gives.
    renamed: Vec<(String, String)>,
    /// Gone when the program runs.
    erased: bool,
    /// The module of `from module import name` or `import name from "module"`.
    source: Option<String>,
    /// Who gets hold of what this unit defines when the file is loaded, without a mention: a
    /// JavaScript decorator, a call that takes a function literal, the object in `object.name = value`.
    takers: Vec<String>,
    /// A class whose base may keep a list of its classes.
    inherits: bool,
}

#[derive(Debug, Default)]
pub(crate) struct Outline {
    units: Vec<Unit>,
    /// By word: the unit, and whether loading the file evaluates the place.
    words: HashMap<String, BTreeSet<(usize, bool)>>,
    /// Starts of names that the code completes, such as `visit_` in `f"visit_{kind}"`.
    starts: HashMap<String, BTreeSet<usize>>,
    /// Names that stand for a whole module here, and where one is handed on as a value.
    modules: BTreeSet<String>,
    bare: BTreeSet<(String, usize, bool)>,
    /// Lines that a function body holds, so loading the file does not run them.
    lazy: Vec<(usize, usize)>,
    /// Lines with a call outside every function body.
    calls: BTreeSet<usize>,
    code: BTreeSet<usize>,
    /// Python names used as `a.name`, alone in a string, or imported below the top of the file.
    indirect: HashSet<String>,
    python: bool,
}

/// What the names of a project mean.
pub(crate) struct Names<'a> {
    /// Whether a module can be one of the project; true for Python.
    pub inside: &'a dyn Fn(&str, bool) -> bool,
    /// Some code of the project finds classes through their base.
    pub registry: bool,
}

/// Python decorators that only wrap or mark.
const WRAPPERS: &[&str] = &[
    "property",
    "staticmethod",
    "classmethod",
    "functools",
    "wraps",
    "lru_cache",
    "cache",
    "cached_property",
    "total_ordering",
    "singledispatch",
    "dataclass",
    "dataclasses",
    "contextmanager",
    "asynccontextmanager",
    "contextlib",
    "abc",
    "abstractmethod",
    "typing",
    "overload",
    "final",
    "override",
    "runtime_checkable",
    "pytest",
    "unittest",
    "patch",
    "mock",
];

fn is_function(kind: &str) -> bool {
    matches!(
        kind,
        "function_definition"
            | "lambda"
            | "function_declaration"
            | "generator_function_declaration"
            | "function_expression"
            | "generator_function"
            | "arrow_function"
            | "method_definition"
            | "method_declaration"
            | "func_literal"
            | "function_item"
            | "closure_expression"
    )
}

fn is_call(kind: &str) -> bool {
    matches!(
        kind,
        "call" | "call_expression" | "new_expression" | "decorator" | "await_expression" | "await" | "subscript" | "with_statement"
    )
}

/// By a cursor: `child(i)` walks from the first child each time.
fn children(node: Node) -> Vec<Node> {
    let mut cursor = node.walk();
    node.children(&mut cursor).collect()
}

fn named_children(node: Node) -> impl Iterator<Item = Node> {
    children(node).into_iter().filter(Node::is_named)
}

fn field<'t>(node: Node<'t>, name: &str) -> Option<Node<'t>> {
    node.child_by_field_name(name)
}

fn idents(node: Node, text: &str, out: &mut Vec<String>) {
    if node.child_count() == 0 && node.kind().contains("identifier") {
        out.push(text[node.byte_range()].to_string());
    }
    children(node).into_iter().for_each(|child| idents(child, text, out));
}

/// What a Python block at the top of a file binds, outside the functions and classes in it.
fn bound(node: Node, text: &str, out: &mut Vec<String>) {
    match node.kind() {
        "import_statement" | "import_from_statement" => return idents(node, text, out),
        "function_definition" | "class_definition" => return out.extend(field(node, "name").map(|n| text[n.byte_range()].to_string())),
        "assignment" | "augmented_assignment" | "for_statement" => {
            field(node, "left").into_iter().for_each(|left| idents(left, text, out));
        }
        "named_expression" => field(node, "name").into_iter().for_each(|name| idents(name, text, out)),
        "as_pattern" => field(node, "alias").into_iter().for_each(|alias| idents(alias, text, out)),
        _ => {}
    }
    named_children(node).for_each(|child| bound(child, text, out));
}

fn renames(node: Node, text: &str, out: &mut Vec<(String, String)>) {
    let part = |name: &str| node.child_by_field_name(name).map(|n| &text[n.byte_range()]);
    if let (Some(from), Some(to)) = (part("name").or(part("path")), part("alias")) {
        let last = from.rsplit(['.', ':']).next().unwrap_or(from);
        out.push((last.to_string(), to.to_string()));
    }
    named_children(node).for_each(|n| renames(n, text, out));
}

fn has(node: Node, kinds: &[&str]) -> bool {
    kinds.contains(&node.kind()) || children(node).into_iter().any(|child| has(child, kinds))
}

/// The first name of `a.b.c(...)`, or the text when there is none.
fn first_name(node: Node, text: &str) -> String {
    let mut names = Vec::new();
    idents(node, text, &mut names);
    names.into_iter().next().unwrap_or_else(|| text[node.byte_range()].to_string())
}

/// The calls outside every function body that take a function or class literal.
fn takers(node: Node, text: &str, out: &mut Vec<String>) {
    if is_call(node.kind()) {
        let literal = |n: Node| has(n, LITERALS);
        let callee = field(node, "function").or_else(|| field(node, "constructor"));
        if let (Some(callee), true) = (callee, field(node, "arguments").is_some_and(literal)) {
            out.push(first_name(callee, text));
        }
    }
    let body = is_function(node.kind()).then(|| field(node, "body")).flatten();
    children(node).into_iter().filter(|child| body.is_none_or(|b| b.id() != child.id())).for_each(|child| takers(child, text, out));
}

const LITERALS: &[&str] =
    &["lambda", "function_expression", "generator_function", "arrow_function", "method_definition", "class", "func_literal"];

fn unit(node: Node, text: &str, family: &str) -> Vec<Unit> {
    let mut out = Unit { first: node.start_position().row + 1, last: node.end_position().row + 1, ..Default::default() };
    let mut inner = node;
    for part in children(node).into_iter().filter(|n| n.kind() == "decorator") {
        let name = first_name(part, text);
        if family == "python" {
            // Any other decorator can keep what it gets.
            out.acts |= !WRAPPERS.contains(&name.as_str());
        } else {
            out.takers.push(name);
        }
    }
    if family == "js" && node.kind() == "export_statement" {
        match field(node, "declaration") {
            Some(declaration) => inner = declaration,
            None => {
                out.import = field(node, "source").is_some() || field(node, "value").is_none();
                out.exports = out.import;
                out.star = field(node, "source").is_some() && has(node, &["*"]);
                // Importers choose the name of a default export.
                out.acts = !out.import;
                idents(node, text, &mut out.names);
                renames(node, text, &mut out.renamed);
                return vec![out];
            }
        }
        out.acts = children(node).iter().any(|c| c.kind() == "default");
        let decorators = children(inner).into_iter().filter(|n| n.kind() == "decorator");
        out.takers.extend(decorators.map(|n| first_name(n, text)));
    }
    if inner.kind() == "decorated_definition" {
        inner = field(inner, "definition").unwrap_or(inner);
    }
    out.inherits = inner.kind() == "class_definition" && field(inner, "superclasses").is_some();
    let named = |node: Node, out: &mut Unit| out.names.extend(field(node, "name").map(|n| text[n.byte_range()].to_string()));
    match inner.kind() {
        "comment" | "line_comment" | "block_comment" | "package_clause" | "hash_bang_line" | "future_import_statement" => out.erased = true,
        "import_statement" | "import_from_statement" | "import_declaration" | "use_declaration" | "extern_crate_declaration" => {
            out.import = true;
            let mut cursor = inner.walk();
            let mut named: Vec<Node> = Vec::new();
            if inner.kind() == "import_from_statement" {
                named.extend(inner.children_by_field_name("name", &mut cursor));
                out.source = field(inner, "module_name").map(|n| text[n.byte_range()].to_string());
            }
            // `from a.b import c` binds only `c`.
            (if named.is_empty() { vec![inner] } else { named }).into_iter().for_each(|n| idents(n, text, &mut out.names));
            // What a Python or Rust file imports, others can import from it.
            out.exports = family == "python" || family == "rust";
            out.star = out.exports && has(inner, &["wildcard_import", "use_wildcard"]);
            // `import "./register"` is there for what loading does.
            out.acts = family == "js" && out.names.is_empty();
            if family == "js" {
                out.source = field(inner, "source").map(|n| text[n.byte_range()].trim_matches(['"', '\'']).to_string());
            }
            renames(inner, text, &mut out.renamed);
        }
        "interface_declaration" | "type_alias_declaration" | "ambient_declaration" => out.erased = true,
        "method_declaration" if family == "go" => {
            if let Some(receiver) = field(inner, "receiver") {
                let mut names = Vec::new();
                idents(receiver, text, &mut names);
                out.names.extend(names.pop());
            }
        }
        "function_declaration" if family == "go" => {
            named(inner, &mut out);
            out.acts = out.names == ["init"];
        }
        "impl_item" => {
            for part in ["type", "trait"] {
                if let Some(part) = field(inner, part) {
                    idents(part, text, &mut out.names);
                }
            }
        }
        "mod_item" => {
            named(inner, &mut out);
            if let Some(body) = field(inner, "body") {
                let mut all: Vec<Unit> = named_children(body).flat_map(|n| unit(n, text, family)).collect();
                all.push(Unit { last: out.first, ..out });
                return all;
            }
        }
        "function_definition"
        | "class_definition"
        | "function_declaration"
        | "generator_function_declaration"
        | "class_declaration"
        | "abstract_class_declaration"
        | "enum_declaration"
        | "function_item"
        | "struct_item"
        | "enum_item"
        | "union_item"
        | "trait_item"
        | "type_item"
        | "const_item"
        | "static_item"
        | "macro_definition"
        | "function_signature"
        | "internal_module" => {
            named(inner, &mut out);
            let body = &text[node.byte_range()];
            // pytest runs these without a mention.
            if family == "python" && node.kind() == "decorated_definition" {
                // `@pytest.fixture(name="client")`
                let fixtures = named_children(node).filter(|d| d.kind() == "decorator" && text[d.byte_range()].contains("fixture"));
                let words = fixtures.flat_map(|d| text[d.byte_range()].split(['"', '\'']).skip(1).step_by(2));
                out.names.extend(words.map(str::to_string));
            }
            out.acts |= family == "python"
                && (body.contains("autouse") || out.names.iter().any(|n| n.starts_with("pytest_") || n == "setup_module"));
        }
        "lexical_declaration" | "variable_declaration" => {
            for name in named_children(inner).filter_map(|d| field(d, "name")) {
                idents(name, text, &mut out.names);
            }
            takers(inner, text, &mut out.takers);
        }
        "var_declaration" | "const_declaration" | "type_declaration" => {
            let mut todo = vec![inner];
            while let Some(node) = todo.pop() {
                let mut walk = node.walk();
                let names: Vec<Node> = node.children_by_field_name("name", &mut walk).collect();
                if names.is_empty() {
                    todo.extend(named_children(node));
                }
                names.into_iter().for_each(|n| out.names.push(text[n.byte_range()].to_string()));
            }
            takers(inner, text, &mut out.takers);
            // `var _ = register(f)` is there for what loading does.
            out.acts = out.names.iter().any(|name| name == "_");
        }
        "expression_statement" if family == "python" => {
            match inner.named_child(0).filter(|n| n.kind() == "assignment").and_then(|n| field(n, "left")) {
                Some(left) => {
                    idents(left, text, &mut out.names);
                    if has(left, &["attribute", "subscript"]) {
                        out.takers.push(first_name(left, text));
                    }
                    takers(inner, text, &mut out.takers);
                }
                // A docstring does nothing.
                None => out.acts = inner.named_child(0).is_none_or(|n| n.kind() != "string"),
            }
        }
        "if_statement" if family == "python" && text[inner.byte_range()].starts_with("if __name__") => out.erased = true,
        "if_statement" if text[inner.byte_range()].starts_with("if TYPE_CHECKING") => out.erased = true,
        "if_statement" | "try_statement" if family == "python" => {
            // Imports and definitions for one platform or version.
            bound(inner, text, &mut out.names);
            out.acts = true;
        }
        _ => out.acts = true,
    }
    vec![out]
}

impl Outline {
    pub(crate) fn read(path: &str, text: &str) -> Option<Outline> {
        let language = lang::for_path(path)?;
        let mut parser = tree_sitter::Parser::new();
        parser.set_language(&language.language()).ok()?;
        let tree = parser.parse(text, None)?;
        let root = tree.root_node();
        let units = named_children(root).flat_map(|n| unit(n, text, language.family)).collect();
        let mut out = Outline { units, python: language.family == "python", ..Default::default() };
        out.units.sort_by_key(|u| (u.first, std::cmp::Reverse(u.last)));
        for node in named_children(root) {
            let mut names = Vec::new();
            match node.kind() {
                "import_statement" if language.family == "js" => {
                    let spaces = children(node).into_iter().flat_map(children).filter(|n| n.kind() == "namespace_import");
                    spaces.for_each(|n| idents(n, text, &mut names));
                }
                "import_statement" | "import_from_statement" => idents(node, text, &mut names),
                "lexical_declaration" | "variable_declaration"
                    if has(node, &["import"]) || text[node.byte_range()].contains("require(") =>
                {
                    named_children(node).filter_map(|d| field(d, "name")).for_each(|n| idents(n, text, &mut names));
                }
                _ => {}
            }
            out.modules.extend(names);
        }
        // (node, inside a function body, inside a call that loading runs, part of `a.b`)
        let mut todo = vec![(root, false, false, false)];
        while let Some((node, lazy, called, member)) = todo.pop() {
            let kind = node.kind();
            if kind.contains("comment") {
                continue;
            }
            let row = node.start_position().row + 1;
            if kind == "attribute" {
                out.indirect.extend(field(node, "attribute").map(|n| text[n.byte_range()].to_string()));
            }
            if kind == "import_from_statement" && !out.at(row).is_some_and(|unit| out.units[unit].import) {
                let mut names = Vec::new();
                idents(node, text, &mut names);
                out.indirect.extend(names);
            }
            // An annotation such as `Optional[Task]` runs nothing of `Task`.
            let called = kind != "type" && (called || is_call(kind));
            if called && !lazy {
                out.calls.extend(row..=node.end_position().row + 1);
            }
            if node.child_count() == 0 || kind == "string_content" || kind == "string_fragment" {
                out.code.extend(row..=node.end_position().row + 1);
                let word_like = kind.contains("identifier")
                    || kind.contains("string")
                    || kind.contains("content")
                    || kind.contains("fragment")
                    || kind.contains("template")
                    || kind == "self";
                if word_like {
                    let Some(unit) = out.at(row) else { continue };
                    let raw = &text[node.byte_range()];
                    let alone = !kind.contains("identifier") && !raw.contains(char::is_whitespace);
                    for word in raw.split(|c: char| !c.is_alphanumeric() && c != '_' && c != '$').filter(|w| w.len() > 1) {
                        out.words.entry(word.to_string()).or_default().insert((unit, !lazy && called));
                        if alone {
                            out.indirect.insert(word.to_string());
                        }
                        if word.len() > 3 && word.ends_with('_') && raw.ends_with(word) {
                            out.starts.entry(word.to_string()).or_default().insert(unit);
                        }
                    }
                    if kind.contains("identifier") && out.modules.contains(raw) && !member {
                        out.bare.insert((raw.to_string(), unit, !lazy && called));
                    }
                }
                continue;
            }
            let body = is_function(kind).then(|| node.child_by_field_name("body")).flatten();
            for child in children(node) {
                let inside = body.is_some_and(|b| b.id() == child.id());
                if inside {
                    out.lazy.push((child.start_position().row + 1, child.end_position().row + 1));
                }
                let member = matches!(kind, "member_expression" | "nested_identifier" | "attribute");
                todo.push((child, lazy || inside || language.family == "rust", called && !inside, member));
            }
        }
        Some(out)
    }

    /// Loading the file does more than bind names.
    pub(crate) fn acts(&self) -> bool {
        self.units.iter().any(|u| u.acts && !u.import)
    }

    /// Every import or definition of `name` here takes it from outside the project; None without one.
    fn is_from_outside(&self, name: &str, known: &Names) -> Option<bool> {
        let mut binders = self.units.iter().filter(|unit| unit.names.iter().any(|n| n == name)).peekable();
        binders.peek()?;
        Some(binders.all(|unit| unit.source.as_ref().is_some_and(|module| !(known.inside)(module, self.python))))
    }

    /// `name` means here what a module from outside the project calls so.
    fn foreign(&self, name: &str, known: &Names) -> bool {
        self.python
            && self.is_from_outside(name, known) == Some(true)
            && !self.indirect.contains(name)
            && !self.units.iter().any(|unit| unit.star)
    }

    /// Loading the file runs the unit or gives what it defines to code that can use it without its name.
    fn hands_over(&self, unit: &Unit, known: &Names) -> bool {
        // A name that nothing here binds is built in, or comes with a star import.
        let star = || self.units.iter().any(|unit| unit.star);
        let takes = |name: &String| !self.is_from_outside(name, known).unwrap_or_else(|| !star());
        unit.acts || unit.inherits && known.registry || unit.takers.iter().any(takes)
    }

    /// The units that use `name` of the file `home` here in `path`, with whether loading runs the use,
    /// and the names under which `path` hands it on.
    fn uses(&self, name: &str, home: &str, path: &str) -> (BTreeSet<(usize, bool)>, Vec<String>) {
        let mut at: BTreeSet<(usize, bool)> = self.words.get(name).into_iter().flatten().copied().collect();
        let starts = name.match_indices('_').filter_map(|(at, _)| self.starts.get(&name[..=at])).flatten();
        at.extend(starts.map(|&unit| (unit, false)));
        let mut names: Vec<String> = Vec::new();
        if path != home {
            let python = path.ends_with(".py");
            let file = home.rsplit('/').find(|part| !part.starts_with("__init__.") && !part.starts_with("index.")).unwrap_or(home);
            let stem = file.split('.').next().unwrap_or(file);
            let module = |alias: &str, unit: &Unit| {
                unit.names.iter().any(|n| n == alias)
                    && (alias == stem || unit.renamed.iter().any(|(from, to)| from == stem && to == alias))
            };
            let is_it = |alias: &str| !python || self.units.iter().any(|unit| unit.import && module(alias, unit));
            at.extend(self.bare.iter().filter(|(alias, ..)| is_it(alias)).map(|(_, unit, acts)| (*unit, *acts)));
            let hands_on = |unit: &Unit| {
                let whole = |alias: &String| if python { module(alias, unit) } else { self.modules.contains(alias) };
                unit.import && unit.exports && (unit.star || unit.names.iter().any(|n| n == name || whole(n)))
            };
            if path.ends_with("conftest.py") || self.units.iter().any(hands_on) {
                names.push(name.to_string());
            }
        }
        for (unit, _) in &at {
            names.extend(self.units[*unit].renamed.iter().filter(|(from, _)| from == name).map(|(_, to)| to.clone()));
        }
        at.retain(|(unit, _)| !self.units[*unit].erased && !self.units[*unit].import);
        (at, names)
    }

    fn at(&self, line: usize) -> Option<usize> {
        let i = self.units.partition_point(|u| u.first <= line);
        self.units[..i].iter().rposition(|u| line <= u.last)
    }

    /// What a change of `lines` changes: names to follow, whether loading the file runs it, and the
    /// changed lines that import.
    pub(crate) fn touched(&self, lines: impl Iterator<Item = usize>, known: &Names) -> (BTreeSet<String>, bool, BTreeSet<usize>) {
        let (mut names, mut acts, mut imports) = (BTreeSet::new(), false, BTreeSet::new());
        for line in lines.filter(|l| self.code.contains(l)) {
            let Some(unit) = self.at(line).map(|i| &self.units[i]) else { continue };
            if unit.erased {
                continue;
            }
            names.extend(unit.names.iter().cloned());
            if unit.import {
                imports.extend(unit.first..=unit.last);
                continue;
            }
            let lazy = self.lazy.iter().any(|(first, last)| *first <= line && line <= *last);
            acts |= self.hands_over(unit, known) || !lazy && self.calls.contains(&line);
        }
        (names, acts, imports)
    }
}

#[derive(Default)]
pub(crate) struct Reached {
    /// Files where a mention leads to the change.
    pub files: HashSet<String>,
    /// Files that run the change when they are loaded.
    pub loaded: HashSet<String>,
    /// The mentions spread over more than [`READ_MAX`] files, so every file that loads the change counts.
    pub unfinished: bool,
}

const READ_MAX: usize = 1500;

/// The outlines read so far; None for a file without one.
struct Outlines<'a> {
    root: &'a Path,
    known: HashMap<String, Option<Outline>>,
}

impl Outlines<'_> {
    fn read(&mut self, paths: BTreeSet<&String>) {
        let wanted: Vec<&String> = paths.into_iter().filter(|path| !self.known.contains_key(*path)).collect();
        let root = self.root;
        let read = |path: &String| Outline::read(path, &crate::guard::read_text(root, path, crate::tsindex::MAX_FILE as usize, false)?);
        let found: Vec<(String, Option<Outline>)> = wanted.into_par_iter().map(|path| (path.clone(), read(path))).collect();
        self.known.extend(found);
    }

    fn get(&self, path: &str) -> Option<&Outline> {
        self.known.get(path)?.as_ref()
    }
}

/// Follow `names`, each with its file. `users` gives the files that load one, itself included: a name
/// of a file means nothing in the others, unless one of these hands it on. The `computed` ones can
/// load any file below a directory.
pub(crate) fn follow(
    root: &Path,
    names: BTreeSet<(String, String)>,
    computed: &BTreeMap<String, String>,
    known: &Names,
    users: impl Fn(&str) -> BTreeSet<String>,
) -> Reached {
    let mut outlines = Outlines { root, known: HashMap::new() };
    outlines.read(computed.keys().collect());
    let mut by_word: HashMap<String, Vec<String>> = HashMap::new();
    for path in computed.keys() {
        let Some(outline) = outlines.get(path) else { continue };
        for word in outline.words.keys().chain(outline.starts.keys()) {
            by_word.entry(word.clone()).or_default().push(path.clone());
        }
    }
    let mut out = Reached::default();
    let mut seen = names.clone();
    let mut round: Vec<(String, String)> = names.into_iter().collect();
    let mut near: HashMap<String, BTreeSet<String>> = HashMap::new();
    let mut units = HashSet::new();
    while !round.is_empty() {
        for (_, home) in &round {
            if !near.contains_key(home) {
                near.insert(home.clone(), users(home));
            }
        }
        let wanted: BTreeSet<&String> = round.iter().flat_map(|(_, home)| &near[home]).collect();
        if outlines.known.len() + wanted.iter().filter(|path| !outlines.known.contains_key(**path)).count() > READ_MAX + computed.len() {
            out.unfinished = true;
            break;
        }
        outlines.read(wanted);
        let mut next: BTreeSet<(String, String)> = BTreeSet::new();
        for (name, home) in &round {
            let by_name = std::iter::once(name.as_str()).chain(name.match_indices('_').map(|(at, _)| &name[..=at]));
            let loaders: BTreeSet<&String> = near[home]
                .iter()
                .chain(by_name.filter_map(|word| by_word.get(word)).flatten().filter(|path| home.starts_with(&computed[*path])))
                .collect();
            for path in loaders {
                let Some(outline) = outlines.get(path) else { continue };
                if path != home && outline.foreign(name, known) {
                    continue;
                }
                let (at, names) = outline.uses(name, home, path);
                next.extend(names.into_iter().map(|name| (name, path.clone())));
                for (at, acts) in at {
                    let unit = &outline.units[at];
                    if acts || outline.hands_over(unit, known) {
                        out.loaded.insert(path.clone());
                    }
                    out.files.insert(path.clone());
                    if units.insert((path.clone(), at)) {
                        next.extend(unit.names.iter().map(|name| (name.clone(), path.clone())));
                    }
                }
            }
        }
        round = next.into_iter().filter(|pair| seen.insert(pair.clone())).collect();
    }
    out
}
