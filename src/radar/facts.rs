//! What one version of one file defines and calls, in a form that ignores formatting and comments.

use crate::lang::Lang;
use crate::tsindex::{self, Parsed, Ref};
use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::Arc;
use tree_sitter::{Node, Tree};

pub(super) struct Facts {
    pub text: String,
    /// Hash of the bytes as read, comparable with the index's.
    pub hash: String,
    pub parsed: Parsed,
    pub defs: Vec<Def>,
    /// The grammar found an error, so a definition may be missing from `defs`.
    pub broken: bool,
    lang: &'static Lang,
    tree: Tree,
    tokens: Vec<Token>,
}

struct Token {
    at: Range<usize>,
    /// Part of a string: no name of the program.
    quoted: bool,
    /// A Python block opens or closes here.
    mark: Option<&'static str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Class {
    Callable,
    Type,
    Value,
}

pub(super) struct Def {
    pub name: String,
    /// `Type.name`.
    pub qname: String,
    pub class: Class,
    pub line: i64,
    /// The signature on one line, as written.
    pub shown: Option<String>,
    pub signature: Option<String>,
    /// Everything but the signature and nested definitions.
    pub body: String,
    /// Rust: the header of the `impl` around it, which tells `Display::fmt` from `Debug::fmt`.
    pub scope: Option<String>,
    /// Compiled or run only under a condition: a Rust `cfg`, an `#ifdef`, an `if` around it.
    pub conditional: bool,
    /// Two definitions of one name with the same slot exclude each other. None when a second one is legal.
    pub slot: Option<String>,
    /// The signature without parameter names, where a call cannot name them.
    pub shape: Option<String>,
    /// A type with a base, whose members can answer for its own.
    pub bases: bool,
    pub kind: String,
    pub nested: bool,
    /// Index in `Parsed::defs`.
    pub at: usize,
    pub span: Range<usize>,
}

/// A definition in the version of the file it was read from.
#[derive(Clone)]
pub(super) struct DefAt {
    pub facts: Arc<Facts>,
    pub i: usize,
}

impl std::ops::Deref for DefAt {
    type Target = Def;
    fn deref(&self) -> &Def {
        &self.facts.defs[self.i]
    }
}

pub(super) fn one_line(text: &str, max: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    crate::query::clip(&crate::redact::redact(&flat), max)
}

impl Facts {
    pub(super) fn read(lang: &'static Lang, bytes: &[u8]) -> Option<Facts> {
        let text = std::str::from_utf8(bytes).ok()?.to_string();
        let mut parser = tree_sitter::Parser::new();
        parser.set_language(&lang.language()).ok()?;
        let tree = parser.parse(&text, None)?;
        let tokens = tokens(tree.root_node(), &text, lang.name == "python");
        let parsed = tsindex::extract(lang, bytes);
        let mut facts = Facts {
            hash: tsindex::content_hash(bytes),
            broken: tree.root_node().has_error(),
            parsed,
            defs: Vec::new(),
            lang,
            tree,
            tokens,
            text,
        };
        facts.defs = facts.read_defs();
        Some(facts)
    }

    fn read_defs(&self) -> Vec<Def> {
        let all = &self.parsed.defs;
        let class = |def: &tsindex::Def| {
            if tsindex::is_callable_kind(&def.kind) || def.field_fn {
                Some(Class::Callable)
            } else if def.kind == "module" || def.kind == tsindex::FIELD {
                None
            } else if tsindex::is_type_kind(&def.kind) {
                Some(Class::Type)
            } else {
                Some(Class::Value)
            }
        };
        let mut out = Vec::new();
        for (at, def) in all.iter().enumerate() {
            let Some(class) = class(def).filter(|_| !def.decl && !def.proto) else { continue };
            let span = def.span();
            let signature = def.signature(&self.text).map(|(text, _)| {
                let start = text.as_ptr() as usize - self.text.as_ptr() as usize;
                start..start + text.len()
            });
            // Definitions are sorted by start, so nested ones follow.
            let mut skip: Vec<Range<usize>> = all[at + 1..]
                .iter()
                .take_while(|d| d.span().start < span.end)
                .filter(|d| d.kind != tsindex::FIELD && d.span() != span)
                .map(|d| d.span())
                .collect();
            skip.extend(signature.clone());
            skip.sort_by_key(|s| (s.start, std::cmp::Reverse(s.end)));
            skip.dedup_by(|inner, outer| inner.end <= outer.end);
            let node = self.node(&span);
            let scope = (self.lang.name == "rust").then(|| self.rust_impl(span.start)).flatten();
            out.push(Def {
                name: def.name.clone(),
                qname: self.qname(at),
                class,
                line: i64::from(def.line),
                shown: signature.clone().map(|s| one_line(&self.text[s], 160)),
                shape: signature.clone().map(|s| self.join(s.clone(), &self.parameter_names(node, &s))),
                signature: signature.map(|s| self.join(s, &[])),
                body: self.join(span.clone(), &skip),
                scope,
                conditional: if self.lang.name == "rust" { self.rust_cfg(span.start) } else { self.under_condition(node) },
                slot: self.slot(def, node),
                bases: class == Class::Type && has_bases(node),
                kind: def.kind.clone(),
                nested: self.parsed.container_of(at).is_some(),
                at,
                span,
            });
        }
        out
    }

    pub(super) fn qname(&self, at: usize) -> String {
        let name = &self.parsed.defs[at].name;
        self.parsed.container_of(at).map_or_else(|| name.clone(), |parent| format!("{parent}.{name}"))
    }

    /// The tokens of `span` outside `skip`, which is sorted and does not overlap.
    fn join(&self, span: Range<usize>, mut skip: &[Range<usize>]) -> String {
        let first = self.tokens.partition_point(|t| t.at.start < span.start);
        let mut out = String::new();
        let mut comma = false;
        for t in self.tokens[first..].iter().take_while(|t| t.at.end <= span.end) {
            while skip.first().is_some_and(|s| s.end <= t.at.start) {
                skip = &skip[1..];
            }
            if skip.first().is_some_and(|s| s.start <= t.at.start) {
                continue;
            }
            let text = t.mark.unwrap_or(&self.text[t.at.clone()]);
            // A trailing comma is formatting.
            if std::mem::take(&mut comma) && !matches!(text, ")" | "]" | "}" | ">") {
                out.push_str(",\u{1f}");
            }
            if text == "," {
                comma = true;
                continue;
            }
            out.push_str(text);
            out.push('\u{1f}');
        }
        out
    }

    fn rust_item(&self, start: usize) -> Option<Node<'_>> {
        let mut node = self.tree.root_node().descendant_for_byte_range(start, start)?;
        while !node.kind().ends_with("_item") && node.kind() != "macro_definition" {
            node = node.parent()?;
        }
        Some(node)
    }

    fn rust_impl(&self, start: usize) -> Option<String> {
        let mut node = self.rust_item(start)?;
        while node.kind() != "impl_item" {
            node = node.parent()?;
        }
        Some(self.join(node.start_byte()..node.child_by_field_name("body")?.start_byte(), &[]))
    }

    fn rust_cfg(&self, start: usize) -> bool {
        let own = self.rust_item(start);
        let mut node = own;
        while let Some(item) = node {
            let mut before = item.prev_named_sibling();
            while let Some(attribute) = before.filter(|n| matches!(n.kind(), "attribute_item" | "line_comment" | "block_comment")) {
                if attribute.kind() == "attribute_item" {
                    let (test, other) = crate::test_run::cfg_of(&self.text[attribute.byte_range()]);
                    // Both sides share a test module; on the item itself `cfg(test)` can pick a variant.
                    if other || test && node == own {
                        return true;
                    }
                }
                before = attribute.prev_named_sibling();
            }
            node = item.parent();
        }
        false
    }

    /// The definition at `span`, without an `export` or decorators around it.
    fn node(&self, span: &Range<usize>) -> Option<Node<'_>> {
        let mut node = self.tree.root_node().descendant_for_byte_range(span.start, span.end)?;
        while matches!(node.kind(), "export_statement" | "decorated_definition") {
            node = node.child_by_field_name("declaration").or_else(|| node.child_by_field_name("definition"))?;
        }
        Some(node)
    }

    fn under_condition(&self, node: Option<Node<'_>>) -> bool {
        const WORDS: &[&str] = &[
            "if",
            "ifdef",
            "elif",
            "elifdef",
            "else",
            "unless",
            "try",
            "except",
            "catch",
            "rescue",
            "match",
            "case",
            "when",
            "switch",
            "conditional",
            "while",
            "for",
            "loop",
        ];
        above(node).any(|n| {
            let kind = n.kind();
            let declares = ["_definition", "_declaration", "_item"].iter().any(|end| kind.ends_with(end));
            !declares && kind.split('_').any(|word| WORDS.contains(&word)) && !self.include_guard(n)
        })
    }

    /// `#ifndef NAME` right before `#define NAME`.
    fn include_guard(&self, node: Node<'_>) -> bool {
        let name = |n: Node<'_>| n.child_by_field_name("name").map(|n| &self.text[n.byte_range()]);
        node.kind() == "preproc_ifdef"
            && node.named_child(1).is_some_and(|define| define.kind() == "preproc_def" && name(define) == name(node))
    }

    fn slot(&self, def: &tsindex::Def, node: Option<Node<'_>>) -> Option<String> {
        const REPLACES: &[&str] = &[
            "staticmethod",
            "classmethod",
            "property",
            "abstractmethod",
            "cached_property",
            "cache",
            "lru_cache",
            "contextmanager",
            "fixture",
        ];
        let at = node?;
        let family = self.lang.family;
        let kind = def.kind.as_str();
        let local = family != "python"
            && above(node).any(|n| {
                matches!(n.kind(), "block" | "statement_block" | "do_statement")
                    || ["function", "method", "lambda", "closure"].iter().any(|word| n.kind().contains(word))
            });
        let repeats = match family {
            "js" => matches!(kind, "interface" | "enum" | "module" | "object"),
            "rust" => kind == "macro",
            "ruby" => !tsindex::is_callable_kind(kind),
            "python" => {
                let mut cursor = at.walk();
                let decorated = at.parent().filter(|p| p.kind() == "decorated_definition");
                decorated.is_some_and(|p| {
                    p.children(&mut cursor).filter(|n| n.kind() == "decorator").any(|d| {
                        let name = self.text[d.byte_range()].trim_start_matches('@');
                        let name = name.split('(').next().unwrap_or(name).trim();
                        !REPLACES.contains(&name.rsplit('.').next().unwrap_or(name))
                    })
                })
            }
            _ => self.lang.name == "c" && kind == "type",
        };
        if local || repeats || def.name == "_" {
            return None;
        }
        let mut slot = format!("{kind} {}", at.kind());
        let mut cursor = at.walk();
        for word in at.children(&mut cursor).map(|n| n.kind()).filter(|k| matches!(*k, "static" | "get" | "set")) {
            slot.push(' ');
            slot.push_str(word);
        }
        if above(node).any(|n| n.kind() == "singleton_class") {
            slot.push_str(" singleton");
        }
        Some(slot)
    }

    /// The names of the parameters inside `signature`, in languages without named arguments.
    fn parameter_names(&self, node: Option<Node<'_>>, signature: &Range<usize>) -> Vec<Range<usize>> {
        let mut out = Vec::new();
        if !(matches!(self.lang.family, "rust" | "go" | "js") || matches!(self.lang.name, "c" | "cpp" | "java")) {
            return out;
        }
        let mut todo: Vec<Node<'_>> = node.into_iter().collect();
        while let Some(node) = todo.pop() {
            if node.start_byte() >= signature.end || node.end_byte() <= signature.start {
                continue;
            }
            let mut cursor = node.walk();
            let names: Vec<Node<'_>> = match node.kind() {
                "parameter" | "required_parameter" | "optional_parameter" => node.child_by_field_name("pattern").into_iter().collect(),
                "formal_parameter" => node.child_by_field_name("name").into_iter().collect(),
                "variadic_parameter_declaration" => node.children_by_field_name("name", &mut cursor).collect(),
                "parameter_declaration" if self.lang.family == "go" => node.children_by_field_name("name", &mut cursor).collect(),
                "parameter_declaration" => {
                    let mut at = node.child_by_field_name("declarator");
                    while let Some(inner) = at.and_then(|n| n.child_by_field_name("declarator")) {
                        at = Some(inner);
                    }
                    at.into_iter().collect()
                }
                "formal_parameters" => node.named_children(&mut cursor).collect(),
                _ => Vec::new(),
            };
            out.extend(names.iter().filter(|n| n.kind() == "identifier").map(|n| n.byte_range()));
            todo.extend(node.children(&mut node.walk()));
        }
        out.retain(|at| signature.start <= at.start && at.end <= signature.end);
        out.sort_by_key(|at| at.start);
        out.dedup();
        out
    }

    /// Can names enter this file that it does not spell: a glob import, or items from a macro?
    pub(super) fn open(&self) -> bool {
        let mut todo = vec![self.tree.root_node()];
        while let Some(node) = todo.pop() {
            let within = |kind: &str| above(Some(node)).any(|n| n.kind() == kind);
            let mut cursor = node.walk();
            let found = match (self.lang.family, node.kind()) {
                // A test module takes the names of its own file.
                ("rust", "use_wildcard") => !(self.text[node.byte_range()] == *"super::*" && within("mod_item")),
                ("rust", "macro_invocation") => {
                    !within("function_item") && !within("macro_definition") && !within("const_item") && !within("static_item")
                }
                ("python", "wildcard_import") => true,
                ("js", "export_statement") => node.children(&mut cursor).any(|n| n.kind() == "*"),
                ("go", "import_spec") => node.child_by_field_name("name").is_some_and(|n| n.kind() == "dot"),
                _ => false,
            };
            if found {
                return true;
            }
            todo.extend(node.children(&mut node.walk()));
        }
        false
    }

    pub(super) fn family(&self) -> &'static str {
        self.lang.family
    }

    /// Is `name` written as a name anywhere in the code?
    pub(super) fn names(&self, name: &str) -> bool {
        self.tokens.iter().any(|t| !t.quoted && t.mark.is_none() && self.text[t.at.clone()] == *name)
    }

    pub(super) fn imports(&self, name: &str) -> bool {
        self.parsed.refs.iter().any(|r| r.kind == "import" && r.name == name)
    }

    pub(super) fn by_name(&self) -> BTreeMap<&str, Vec<usize>> {
        let mut out: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
        for (i, def) in self.defs.iter().enumerate() {
            out.entry(&def.qname).or_default().push(i);
        }
        out
    }

    /// The innermost callable around a reference, as an index in `Parsed::defs`.
    pub(super) fn caller(&self, r: &Ref) -> Option<usize> {
        let mut at = r.caller;
        while let Some(i) = at {
            let def = &self.parsed.defs[i];
            if tsindex::is_callable_kind(&def.kind) || def.field_fn {
                return Some(i);
            }
            at = def.container;
        }
        None
    }

    /// The call around a reference: its text, and the lines that belong to it. The body of a
    /// closure in its arguments does not.
    pub(super) fn call(&self, r: &Ref) -> (String, Vec<(i64, i64)>) {
        let row = |p: tree_sitter::Point| p.row as i64 + 1;
        let name = self.tree.root_node().descendant_for_byte_range(r.pos(), r.pos());
        let Some(name) = name else { return (r.name.clone(), vec![(i64::from(r.line), i64::from(r.line))]) };
        // Inside a macro a call is only a name before a group of tokens.
        if name.parent().is_some_and(|p| p.kind() == "token_tree") {
            let end = name.next_sibling().filter(|n| n.kind() == "token_tree").unwrap_or(name);
            return (
                one_line(&self.text[name.start_byte()..end.end_byte()], 120),
                vec![(row(name.start_position()), row(end.end_position()))],
            );
        }
        let mut call = name;
        while call.kind() != "command" && !["call", "invocation", "creation", "new_expression"].iter().any(|k| call.kind().contains(k)) {
            match call.parent() {
                Some(parent) => call = parent,
                None => {
                    call = name;
                    break;
                }
            }
        }
        let mut lines = Vec::new();
        let mut from = row(name.start_position());
        let arguments = call.child_by_field_name("arguments").unwrap_or(call);
        let mut cursor = arguments.walk();
        for child in arguments.named_children(&mut cursor).filter(|n| n.start_byte() > name.start_byte()) {
            if ["closure", "function", "lambda", "block"].iter().any(|k| child.kind().contains(k)) {
                lines.push((from, row(child.start_position())));
                from = row(child.end_position());
            }
        }
        lines.push((from, row(call.end_position()).max(from)));
        (one_line(&self.text[call.byte_range()], 120), lines)
    }
}

/// The nodes around `node`, nearest first.
fn above(node: Option<Node<'_>>) -> impl Iterator<Item = Node<'_>> {
    std::iter::successors(node.and_then(|n| n.parent()), |n| n.parent())
}

fn has_bases(node: Option<Node<'_>>) -> bool {
    node.is_none_or(|node| {
        let mut cursor = node.walk();
        node.children(&mut cursor).any(|n| {
            let kind = n.kind();
            kind.contains("heritage") || kind.contains("superclass") || kind == "argument_list" && n.named_child_count() > 0
        })
    })
}

/// Names every file of the language has: once a definition of one is gone, a call reaches the
/// built-in one.
pub(super) fn built_in(family: &str, name: &str) -> bool {
    let names: &[&str] = match family {
        "rust" => &["drop", "clone", "into", "from", "size_of", "size_of_val", "align_of", "align_of_val"],
        "go" => &[
            "append", "cap", "clear", "close", "complex", "copy", "delete", "imag", "len", "make", "max", "min", "new", "panic", "print",
            "println", "real", "recover",
        ],
        "python" => &[
            "abs",
            "aiter",
            "all",
            "anext",
            "any",
            "ascii",
            "bin",
            "bool",
            "breakpoint",
            "bytearray",
            "bytes",
            "callable",
            "chr",
            "classmethod",
            "compile",
            "complex",
            "copyright",
            "credits",
            "delattr",
            "dict",
            "dir",
            "divmod",
            "enumerate",
            "eval",
            "exec",
            "exit",
            "filter",
            "float",
            "format",
            "frozenset",
            "getattr",
            "globals",
            "hasattr",
            "hash",
            "help",
            "hex",
            "id",
            "input",
            "int",
            "isinstance",
            "issubclass",
            "iter",
            "len",
            "license",
            "list",
            "locals",
            "map",
            "max",
            "memoryview",
            "min",
            "next",
            "object",
            "oct",
            "open",
            "ord",
            "pow",
            "print",
            "property",
            "quit",
            "range",
            "repr",
            "reversed",
            "round",
            "set",
            "setattr",
            "slice",
            "sorted",
            "staticmethod",
            "str",
            "sum",
            "super",
            "tuple",
            "type",
            "vars",
            "zip",
        ],
        "js" => &[
            "addEventListener",
            "alert",
            "atob",
            "blur",
            "btoa",
            "cancelAnimationFrame",
            "clearImmediate",
            "clearInterval",
            "clearTimeout",
            "close",
            "confirm",
            "createImageBitmap",
            "decodeURI",
            "decodeURIComponent",
            "dispatchEvent",
            "encodeURI",
            "encodeURIComponent",
            "escape",
            "eval",
            "fetch",
            "find",
            "focus",
            "getComputedStyle",
            "getSelection",
            "isFinite",
            "isNaN",
            "matchMedia",
            "moveBy",
            "moveTo",
            "open",
            "parseFloat",
            "parseInt",
            "postMessage",
            "print",
            "prompt",
            "queueMicrotask",
            "removeEventListener",
            "reportError",
            "requestAnimationFrame",
            "requestIdleCallback",
            "require",
            "resizeBy",
            "resizeTo",
            "scroll",
            "scrollBy",
            "scrollTo",
            "setImmediate",
            "setInterval",
            "setTimeout",
            "stop",
            "structuredClone",
            "unescape",
            "hasOwnProperty",
            "isPrototypeOf",
            "propertyIsEnumerable",
            "toLocaleString",
            "toString",
            "valueOf",
            "constructor",
            "describe",
            "it",
            "test",
            "expect",
            "beforeEach",
            "afterEach",
            "beforeAll",
            "afterAll",
        ],
        _ => &[],
    };
    names.contains(&name) || family == "python" && name.starts_with("__") || family == "js" && name.starts_with(char::is_uppercase)
}

fn tokens(root: Node, text: &str, python: bool) -> Vec<Token> {
    enum Step<'t> {
        Enter(Node<'t>, bool),
        Close(usize),
    }
    let mut out = Vec::new();
    let mut read = 0;
    let mut steps = vec![Step::Enter(root, false)];
    while let Some(step) = steps.pop() {
        let (node, quoted) = match step {
            Step::Enter(node, quoted) => (node, quoted),
            Step::Close(at) => {
                out.push(Token { at: at..at, quoted: false, mark: Some("}") });
                read = read.max(at);
                continue;
            }
        };
        let kind = node.kind();
        let (start, end) = (node.start_byte(), node.end_byte());
        let leaf = node.child_count() == 0;
        if leaf || kind.contains("comment") {
            // Text that no leaf covers, such as the inside of a string in some grammars.
            if start > read && !text[read..start].trim().is_empty() {
                out.push(Token { at: read..start, quoted: true, mark: None });
            }
            let quoted = quoted || kind.contains("string") || kind.contains("char");
            if !kind.contains("comment") && !text[start..end].trim().is_empty() {
                out.push(Token { at: start..end, quoted, mark: None });
            }
            read = read.max(end);
            continue;
        }
        let block = python && kind == "block";
        if block {
            out.push(Token { at: start..start, quoted: false, mark: Some("{") });
            steps.push(Step::Close(end));
        }
        let quoted = (quoted || kind.contains("string")) && !kind.contains("interpolation") && !kind.contains("substitution");
        steps.extend((0..node.child_count()).rev().filter_map(|i| node.child(i)).map(|child| Step::Enter(child, quoted)));
    }
    out
}
