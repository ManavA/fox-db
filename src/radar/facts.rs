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
    /// Rust: compiled only under a `cfg`.
    pub conditional: bool,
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
            let scope = (self.lang.name == "rust").then(|| self.rust_impl(span.start)).flatten();
            out.push(Def {
                name: def.name.clone(),
                qname: self.qname(at),
                class,
                line: i64::from(def.line),
                shown: signature.clone().map(|s| one_line(&self.text[s], 160)),
                signature: signature.map(|s| self.join(s, &[])),
                body: self.join(span.clone(), &skip),
                scope,
                conditional: self.lang.name == "rust" && self.rust_cfg(span.start),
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
        let mut node = self.rust_item(start);
        while let Some(item) = node {
            let mut before = item.prev_named_sibling();
            while let Some(attribute) = before.filter(|n| matches!(n.kind(), "attribute_item" | "line_comment" | "block_comment")) {
                if attribute.kind() == "attribute_item" && self.text[attribute.byte_range()].contains("cfg") {
                    return true;
                }
                before = attribute.prev_named_sibling();
            }
            // A `cfg` on the module holds for every variant; one on the `impl` does not.
            node = item.parent().and_then(|list| list.parent()).filter(|n| n.kind() == "impl_item");
        }
        false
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
