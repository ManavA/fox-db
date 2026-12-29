//! Where a removed function's name leads after an edit, and whether its callers still fit.

use std::collections::HashSet;
use std::path::Path;
use tree_sitter::Node;

/// What the callers of a removed function reach now.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Moved {
    /// A function that takes every call the old one took.
    Fits,
    /// Something fox cannot judge, and why.
    Unclear(String),
    /// Nothing, something that is no function, or a function with another signature.
    Broken,
}

use Moved::{Broken, Fits};

fn unclear(why: &str) -> Moved {
    Moved::Unclear(why.to_string())
}

/// What a call can notice of a Python or JavaScript function.
#[derive(Clone, Debug)]
pub(crate) struct Shape {
    python: bool,
    waits: bool,
    decorated: bool,
    generics: Option<String>,
    returns: Option<String>,
    parameters: Vec<Parameter>,
}

#[derive(Clone, Debug)]
struct Parameter {
    kind: Kind,
    name: String,
    /// The default as written; `?` for an optional parameter.
    default: Option<String>,
    /// The type as written, without spaces.
    ty: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    /// Python: before the `/`.
    Position,
    Plain,
    Keyword,
    /// `*args`, `...rest`
    Rest,
    /// `**kwargs`
    Keywords,
}

fn parse(path: &str, source: &str) -> Option<tree_sitter::Tree> {
    let mut parser = tree_sitter::Parser::new();
    parser.set_language(&crate::lang::for_path(path)?.language()).ok()?;
    parser.parse(source, None)
}

fn text<'s>(node: Node, source: &'s str) -> &'s str {
    &source[node.byte_range()]
}

fn is_named(node: Node, name: &str, source: &str) -> bool {
    node.child_by_field_name("name").is_some_and(|n| text(n, source) == name)
}

fn children(node: Node<'_>) -> Vec<Node<'_>> {
    node.named_children(&mut node.walk()).collect()
}

/// The function `name` that `path` declares on `line`.
pub(crate) fn shape(path: &str, source: &str, name: &str, line: i64) -> Option<Shape> {
    let tree = parse(path, source)?;
    let node = crate::tsjs::named_nodes(tree.root_node()).into_iter().find(|node| {
        is_named(*node, name, source) && node.child_by_field_name("name").is_some_and(|n| n.start_position().row as i64 + 1 == line)
    })?;
    let function = match node.kind() {
        "variable_declarator" => node.child_by_field_name("value")?,
        _ => node,
    };
    function_shape(function, source)
}

fn function_shape(node: Node, source: &str) -> Option<Shape> {
    let compact = |n: Node| text(n, source).trim_start_matches([':', ' ']).split_whitespace().collect::<String>();
    let field = |n: Node, name: &str| n.child_by_field_name(name).map(compact);
    let python = node.kind() == "function_definition";
    let mut parameters = Vec::new();
    if python {
        let mut kind = Kind::Plain;
        for child in children(node.child_by_field_name("parameters")?) {
            let (pattern, default) = match child.kind() {
                "default_parameter" | "typed_default_parameter" => (child.child_by_field_name("name")?, field(child, "value")),
                "typed_parameter" => (child.named_child(0)?, None),
                "positional_separator" => {
                    parameters.iter_mut().for_each(|p: &mut Parameter| p.kind = Kind::Position);
                    continue;
                }
                "keyword_separator" => {
                    kind = Kind::Keyword;
                    continue;
                }
                "comment" => continue,
                _ => (child, None),
            };
            let kind = match pattern.kind() {
                "list_splat_pattern" => {
                    kind = Kind::Keyword;
                    Kind::Rest
                }
                "dictionary_splat_pattern" => Kind::Keywords,
                _ => kind,
            };
            parameters.push(Parameter { kind, name: compact(pattern), default, ty: field(child, "type") });
        }
    } else if let Some(only) = node.child_by_field_name("parameter") {
        parameters.push(Parameter { kind: Kind::Plain, name: compact(only), default: None, ty: None });
    } else {
        for child in children(node.child_by_field_name("parameters")?).into_iter().filter(|n| n.kind() != "comment") {
            let pattern = child.child_by_field_name("pattern").or_else(|| child.child_by_field_name("left")).unwrap_or(child);
            let optional = child.kind() == "optional_parameter" || child.kind() == "assignment_pattern" || field(child, "value").is_some();
            let kind = if pattern.kind() == "rest_pattern" { Kind::Rest } else { Kind::Plain };
            // Only a pattern that takes the argument apart says something about it.
            let name = if pattern.kind().ends_with("_pattern") && kind == Kind::Plain { compact(pattern) } else { String::new() };
            parameters.push(Parameter { kind, name, default: optional.then(|| "?".to_string()), ty: field(child, "type") });
        }
    }
    Some(Shape {
        python,
        waits: node.children(&mut node.walk()).any(|n| n.kind() == "async"),
        decorated: node.parent().is_some_and(|p| p.kind() == "decorated_definition"),
        generics: field(node, "type_parameters"),
        returns: field(node, "return_type"),
        parameters,
    })
}

const PLAIN_TYPES: &[&str] = &[
    "any",
    "bigint",
    "boolean",
    "never",
    "null",
    "number",
    "object",
    "string",
    "symbol",
    "undefined",
    "unknown",
    "void",
    "None",
    "bool",
    "bytes",
    "dict",
    "float",
    "frozenset",
    "int",
    "list",
    "set",
    "str",
    "tuple",
];

impl Shape {
    /// Whether every call that suits `self` suits `new`.
    pub(crate) fn fits(&self, new: &Shape) -> Moved {
        if new.decorated {
            return unclear("the function there has a decorator");
        }
        if self.python != new.python || self.waits != new.waits {
            return Broken;
        }
        let mut doubt = None;
        let broken = self.breaks(new, &mut doubt);
        if broken { Broken } else { doubt.map_or(Fits, unclear) }
    }

    fn breaks(&self, new: &Shape, doubt: &mut Option<&'static str>) -> bool {
        let placed = |shape: &Shape| -> Vec<Parameter> {
            shape.parameters.iter().filter(|p| matches!(p.kind, Kind::Position | Kind::Plain)).cloned().collect()
        };
        let has = |shape: &Shape, kind| shape.parameters.iter().any(|p| p.kind == kind);
        let (was, now) = (placed(self), placed(new));
        if [Kind::Rest, Kind::Keywords].into_iter().any(|kind| has(self, kind) && !has(new, kind)) {
            return true;
        }
        let mut pairs = Vec::new();
        for (i, old) in was.iter().enumerate() {
            let Some(p) = now.get(i) else {
                if !has(new, Kind::Rest) {
                    return true;
                }
                *doubt = Some("the function there takes these arguments as a rest parameter");
                continue;
            };
            if old.name != p.name && old.kind == Kind::Plain {
                if self.python && now.iter().any(|other| other.name == old.name) {
                    return true;
                }
                *doubt = Some("a parameter there has another name");
            } else if self.python && old.kind == Kind::Plain && p.kind == Kind::Position {
                *doubt = Some("a parameter there cannot be passed by name");
            }
            pairs.push((old, p));
        }
        if now.iter().skip(was.len()).any(|p| p.default.is_none()) {
            return true;
        }
        for old in self.parameters.iter().filter(|p| p.kind == Kind::Keyword) {
            match new.parameters.iter().find(|p| p.name == old.name && matches!(p.kind, Kind::Plain | Kind::Keyword)) {
                Some(p) => pairs.push((old, p)),
                None if has(new, Kind::Keywords) => *doubt = Some("the function there takes these arguments as keywords"),
                None => return true,
            }
        }
        let known = |name: &str| self.parameters.iter().any(|p| p.name == name);
        if new.parameters.iter().any(|p| p.kind == Kind::Keyword && p.default.is_none() && !known(&p.name)) {
            return true;
        }
        for (old, p) in pairs {
            if old.default.is_some() && p.default.is_none() {
                return true;
            }
            if old.default.is_some() && old.default != p.default {
                *doubt = Some("a parameter there has another default");
            }
            if self.other_type(&old.ty, &p.ty, doubt) {
                return true;
            }
        }
        if self.generics != new.generics {
            *doubt = Some("the function there has other type parameters");
        }
        self.returns.is_some() && new.returns.is_some() && self.other_type(&self.returns, &new.returns, doubt)
    }

    /// Whether two types differ for sure. A type can also be spelled another way in another file.
    fn other_type(&self, old: &Option<String>, new: &Option<String>, doubt: &mut Option<&'static str>) -> bool {
        let (Some(a), Some(b)) = (old, new) else {
            if !self.python && old != new {
                *doubt = Some("a type there is written another way");
            }
            return false;
        };
        if a == b {
            return false;
        }
        let plain =
            |ty: &str| ty.split(|c: char| !c.is_alphanumeric() && c != '_').all(|word| word.is_empty() || PLAIN_TYPES.contains(&word));
        *doubt = Some("a type there is written another way");
        plain(a) && plain(b)
    }
}

/// What a JavaScript module binds `export` to, when its syntax shows no function for it.
pub(crate) fn javascript_value(path: &str, source: &str, export: &str) -> Moved {
    let other = || unclear("its module gives the name a value fox cannot follow");
    let Some(tree) = parse(path, source) else { return other() };
    let nodes = crate::tsjs::named_nodes(tree.root_node());
    let is_type = |n: &Node| matches!(n.kind(), "type_alias_declaration" | "interface_declaration") && is_named(*n, export, source);
    let values: Vec<&str> = nodes
        .iter()
        .copied()
        .filter(|n| n.kind() == "variable_declarator" && is_named(*n, export, source))
        .filter_map(|n| n.child_by_field_name("value"))
        .map(|n| n.kind())
        .collect();
    let literal = |kind: &&str| {
        matches!(*kind, "null" | "undefined" | "true" | "false" | "number" | "string" | "template_string" | "array" | "object" | "regex")
    };
    let no_function = if values.is_empty() { nodes.iter().any(is_type) } else { values.iter().all(literal) };
    if no_function { Broken } else { other() }
}

/// Follows names through the Python modules of a project.
pub(crate) struct Python<'a> {
    pub root: &'a Path,
    pub old: &'a Shape,
    /// The module and name pairs on the way here.
    pub active: HashSet<(String, String)>,
}

/// What a name stands for at some point of a module; `None` when nothing binds it.
type State = Option<Moved>;

impl Python<'_> {
    /// What `name` of the module `path` is once that module has run.
    pub(crate) fn follow(&mut self, path: &str, name: &str) -> State {
        let Ok(source) = std::fs::read_to_string(self.root.join(path)) else {
            return Some(unclear("fox cannot read its module"));
        };
        let key = (path.to_string(), name.to_string());
        if self.active.len() > 32 || !self.active.insert(key.clone()) {
            return Some(unclear("its modules import each other"));
        }
        let state = parse(path, &source).map_or_else(
            || Some(unclear("fox cannot read its module")),
            |tree| {
                let mut walk = Walk { python: self, path, name, source: &source, state: None };
                walk.block(tree.root_node(), false);
                let state = walk.state;
                state.or_else(|| {
                    crate::tsjs::named_nodes(tree.root_node())
                        .into_iter()
                        .any(|n| {
                            n.kind() == "function_definition"
                                && is_named(n, "__getattr__", &source)
                                && n.parent().is_some_and(|p| p.kind() == "module")
                                || n.kind() == "global_statement" && children(n).iter().any(|n| text(*n, &source) == name)
                        })
                        .then(|| unclear("its module sets the name in a function, such as __getattr__"))
                })
            },
        );
        self.active.remove(&key);
        state
    }

    /// What `name` is when `path` imports it from `module`, written with its leading dots.
    fn import(&mut self, path: &str, module: &str, name: &str) -> State {
        let outside = || Some(unclear("it comes from a module outside the project"));
        let found = self.module(path, module);
        let [file] = &found[..] else { return outside() };
        let state = self.follow(file, name);
        let below = file.strip_suffix("/__init__.py").map(|dir| format!("{dir}/{name}"));
        state.or_else(|| {
            let submodule = below.is_some_and(|below| self.exists(&format!("{below}.py")) || self.exists(&format!("{below}/__init__.py")));
            submodule.then_some(Broken)
        })
    }

    fn exists(&self, path: &str) -> bool {
        self.root.join(path).is_file()
    }

    /// The files that the module name can mean in `path`.
    fn module(&self, path: &str, module: &str) -> Vec<String> {
        let dirs: Vec<&str> = path.split('/').rev().skip(1).collect::<Vec<_>>().into_iter().rev().collect();
        let below = module.trim_start_matches('.');
        let dots = module.len() - below.len();
        let starts: Vec<&[&str]> = match dots {
            0 => (0..=dirs.len()).map(|n| &dirs[..n]).collect(),
            _ if dots > dirs.len() + 1 => vec![],
            _ => vec![&dirs[..dirs.len() + 1 - dots]],
        };
        let mut out: Vec<String> = starts
            .into_iter()
            .filter_map(|start| {
                let base: Vec<&str> = start.iter().copied().chain(below.split('.').filter(|part| !part.is_empty())).collect();
                let package = base.iter().copied().chain(["__init__.py"]).collect::<Vec<_>>().join("/");
                [package, format!("{}.py", base.join("/"))].into_iter().find(|file| self.exists(file))
            })
            .collect();
        out.dedup();
        out
    }
}

struct Walk<'a, 'p, 'o> {
    python: &'a mut Python<'p>,
    path: &'o str,
    name: &'o str,
    source: &'o str,
    state: State,
}

impl Walk<'_, '_, '_> {
    fn bind(&mut self, new: State, sometimes: bool) {
        let gone = |state: &State| matches!(state, None | Some(Broken));
        self.state = match (&self.state, new) {
            (_, new) if !sometimes => new,
            (old, new) if *old == new => new,
            (old, new) if gone(old) && gone(&new) => Some(Broken),
            (_, Some(Moved::Unclear(why))) => Some(Moved::Unclear(why)),
            _ => Some(unclear("its module binds the name under a condition")),
        };
    }

    fn block(&mut self, block: Node, sometimes: bool) {
        for statement in children(block) {
            self.statement(statement, sometimes);
        }
    }

    fn says(&self, node: Node) -> bool {
        crate::tsjs::named_nodes(node).into_iter().any(|n| n.kind() == "identifier" && text(n, self.source) == self.name)
    }

    fn statement(&mut self, node: Node, sometimes: bool) {
        let field = |name: &str| node.child_by_field_name(name);
        let called = is_named(node, self.name, self.source);
        match node.kind() {
            "decorated_definition" => {
                if let Some(definition) = field("definition") {
                    self.statement(definition, sometimes);
                }
            }
            "function_definition" if called => {
                let shape = function_shape(node, self.source);
                self.bind(Some(shape.map_or(Broken, |shape| self.python.old.fits(&shape))), sometimes);
            }
            "class_definition" if called => self.bind(Some(unclear("the name is a class now")), sometimes),
            "function_definition" | "class_definition" => {}
            "expression_statement" => {
                for value in children(node).into_iter().filter(|n| matches!(n.kind(), "assignment" | "augmented_assignment")) {
                    self.assignment(value, sometimes);
                }
            }
            "import_statement" | "import_from_statement" => self.import(node, sometimes),
            "delete_statement" if self.says(node) => self.bind(None, sometimes),
            "for_statement" => {
                if field("left").is_some_and(|left| self.says(left)) {
                    self.bind(Some(Broken), sometimes);
                }
                self.parts(node, true);
            }
            "with_statement" => {
                let clause = children(node).into_iter().find(|n| n.kind() == "with_clause");
                let bound = clause.is_some_and(|clause| {
                    crate::tsjs::named_nodes(clause).into_iter().any(|n| n.kind() == "as_pattern_target" && self.says(n))
                });
                if bound {
                    self.bind(Some(unclear("its module gives the name a value fox cannot follow")), sometimes);
                }
                self.parts(node, sometimes);
            }
            "try_statement" => {
                for part in children(node) {
                    match part.kind() {
                        "block" => self.block(part, sometimes),
                        kind => self.parts(part, sometimes || kind != "finally_clause"),
                    }
                }
            }
            "if_statement" => {
                let condition = field("condition").map_or("", |n| text(n, self.source));
                let types = |text: &str| text == "TYPE_CHECKING" || text.ends_with(".TYPE_CHECKING");
                if let Some(body) = field("consequence").filter(|_| !types(condition)) {
                    let always = condition.strip_prefix("not ").is_some_and(|rest| types(rest.trim()));
                    self.block(body, sometimes || !always);
                }
                for other in children(node).into_iter().filter(|n| matches!(n.kind(), "elif_clause" | "else_clause")) {
                    self.parts(other, sometimes || !(types(condition) && other.kind() == "else_clause"));
                }
            }
            _ => self.parts(node, true),
        }
    }

    /// The blocks of a compound statement.
    fn parts(&mut self, node: Node, sometimes: bool) {
        for part in children(node) {
            match part.kind() {
                "block" => self.block(part, sometimes),
                "else_clause" | "finally_clause" | "case_clause" => self.parts(part, sometimes),
                _ => {}
            }
        }
    }

    fn assignment(&mut self, node: Node, sometimes: bool) {
        let (left, right) = (node.child_by_field_name("left"), node.child_by_field_name("right"));
        // `load: Callable` binds nothing.
        let (Some(left), Some(right)) = (left, right) else { return };
        let mut value = right;
        while value.kind() == "assignment" {
            self.assignment(value, sometimes);
            let Some(next) = value.child_by_field_name("right") else { return };
            value = next;
        }
        let whole = left.kind() == "identifier" && text(left, self.source) == self.name;
        let several = left.kind().ends_with("_list") || left.kind().ends_with("_pattern");
        if !(whole || several) || !self.says(left) {
            return;
        }
        let state = match value.kind() {
            "identifier" if whole && text(value, self.source) != self.name => {
                self.python.follow(self.path, text(value, self.source)).or(Some(Broken))
            }
            "none"
            | "true"
            | "false"
            | "integer"
            | "float"
            | "string"
            | "concatenated_string"
            | "list"
            | "dictionary"
            | "set"
            | "tuple"
                if whole =>
            {
                Some(Broken)
            }
            _ => Some(unclear("its module gives the name a value fox cannot follow")),
        };
        self.bind(state, sometimes);
    }

    fn import(&mut self, node: Node, sometimes: bool) {
        let module = node.child_by_field_name("module_name");
        for item in children(node).into_iter().filter(|n| Some(*n) != module) {
            let (name, local) = match item.kind() {
                "aliased_import" => (item.child_by_field_name("name"), item.child_by_field_name("alias")),
                "dotted_name" => (Some(item), item.named_child(0)),
                "wildcard_import" => {
                    if let Some(module) = module {
                        self.star(text(module, self.source), sometimes);
                    }
                    continue;
                }
                _ => continue,
            };
            let (Some(name), Some(local)) = (name, local) else { continue };
            if text(local, self.source) != self.name {
                continue;
            }
            let state = module.map_or(Some(Broken), |module| {
                self.python.import(self.path, text(module, self.source), text(name, self.source)).or(Some(Broken))
            });
            self.bind(state, sometimes);
        }
    }

    fn star(&mut self, module: &str, sometimes: bool) {
        let state = self.python.import(self.path, module, self.name);
        if state.is_none() || self.name.starts_with('_') {
            return;
        }
        let files = self.python.module(self.path, module);
        let chosen =
            files.iter().any(|file| std::fs::read_to_string(self.python.root.join(file)).is_ok_and(|text| text.contains("__all__")));
        let state = if chosen { Some(unclear("an import of everything may give the name")) } else { state };
        self.bind(state, sometimes);
    }
}
