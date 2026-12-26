//! Which calls a changed signature affects: a renamed parameter reaches only the calls that name it.

use super::Facts;
use std::collections::HashMap;
use std::ops::Range;
use tree_sitter::Node;

pub(crate) struct Header {
    pub signature: String,
    /// The signature without parameter names.
    pub shape: String,
    parameters: Vec<Parameter>,
}

struct Parameter {
    /// Empty when the declaration has none.
    name: String,
    /// The name a call can pass it by.
    label: Option<String>,
    /// Takes arguments whose names no other parameter has.
    rest: bool,
    declared: Option<(usize, u16)>,
    /// Swift: where the argument label stands, when it is not the name.
    outer: Option<usize>,
}

impl Header {
    /// The argument names whose calls the change to `new` affects. None: any call may be affected.
    /// Meaningful only when nothing else in the two shapes differs.
    pub(crate) fn renamed(&self, new: &Header) -> Option<Vec<String>> {
        let (a, b) = (&self.parameters, &new.parameters);
        if a.len() != b.len() {
            return None;
        }
        let renamed: Vec<usize> = (0..a.len()).filter(|&i| a[i].name != b[i].name || a[i].label != b[i].label).collect();
        let moved = |i: usize, j: usize| {
            a[i].name == b[j].name && !matches!(&*a[i].name, "" | "_") || a[i].label.is_some() && a[i].label == b[j].label
        };
        if renamed.iter().any(|&i| renamed.iter().any(|&j| i != j && moved(i, j))) {
            return None;
        }
        let rest = a.iter().chain(b).any(|p| p.rest);
        let mut out = Vec::new();
        for i in renamed.into_iter().filter(|&i| a[i].label != b[i].label) {
            out.extend(a[i].label.clone());
            out.extend(b[i].label.clone().filter(|_| rest));
        }
        Some(out)
    }
}

impl Facts {
    /// The header of the definition at `at` in `Parsed::defs`.
    pub(crate) fn header(&self, at: usize) -> Option<Header> {
        let def = &self.parsed.defs[at];
        let (text, _) = def.signature(&self.text)?;
        let start = text.as_ptr() as usize - self.text.as_ptr() as usize;
        let span = start..start + text.len();
        let parameters = self.parameters(self.node(&def.span()), &span);
        Some(Header {
            shape: self.join(span.clone(), &[], &self.placeholders(&span, &parameters)),
            signature: self.join(span, &[], &HashMap::new()),
            parameters,
        })
    }

    fn parameters(&self, node: Option<Node<'_>>, signature: &Range<usize>) -> Vec<Parameter> {
        let mut out = Vec::new();
        let mut todo: Vec<Node<'_>> = node.into_iter().collect();
        while let Some(node) = todo.pop() {
            if node.start_byte() >= signature.end || node.end_byte() <= signature.start {
                continue;
            }
            if self.parameter(node, &mut out) {
                todo.extend((0..node.child_count()).rev().filter_map(|i| node.child(i)));
            }
        }
        out
    }

    /// Adds what `node` declares. False when nothing below it can declare another parameter.
    fn parameter(&self, node: Node<'_>, out: &mut Vec<Parameter>) -> bool {
        let field = |name: &str| node.child_by_field_name(name);
        let text = |n: Node| self.text[n.byte_range()].trim_matches('`').to_string();
        let mut add = |name: Option<Node<'_>>, named: bool, rest: bool| {
            let name = name.filter(|n| matches!(n.kind(), "identifier" | "simple_identifier" | "name" | "_"));
            out.push(Parameter {
                name: name.map_or_else(String::new, text),
                label: name.filter(|_| named).map(text),
                rest,
                declared: name.map(|n| (n.start_byte(), n.kind_id())),
                outer: None,
            });
        };
        let parent = node.parent().map_or("", |p| p.kind());
        match (self.lang.name, node.kind()) {
            ("rust", "parameter") => add(field("pattern"), false, false),
            ("go", "parameter_declaration" | "variadic_parameter_declaration") => {
                let mut cursor = node.walk();
                let names: Vec<Node<'_>> = node.children_by_field_name("name", &mut cursor).collect();
                names.iter().for_each(|n| add(Some(*n), false, false));
                if names.is_empty() {
                    add(None, false, false);
                }
            }
            ("java", "formal_parameter") => add(field("name"), false, false),
            ("java", "spread_parameter") => {
                let mut cursor = node.walk();
                let name =
                    node.children(&mut cursor).find(|n| n.kind() == "variable_declarator").and_then(|n| n.child_by_field_name("name"));
                add(name, false, false);
            }
            ("lua", "identifier") if parent == "parameters" => add(Some(node), false, false),
            ("c" | "cpp" | "objc", "parameter_declaration" | "optional_parameter_declaration" | "variadic_parameter_declaration") => {
                add(std::iter::successors(field("declarator"), |n| declarator(*n)).last(), false, false);
            }
            ("python", kind) if matches!(parent, "parameters" | "lambda_parameters") => {
                let later = std::iter::successors(node.next_sibling(), |n| n.next_sibling()).any(|n| n.kind() == "positional_separator");
                let (name, splat) = match kind {
                    "identifier" => (Some(node), None),
                    "default_parameter" | "typed_default_parameter" => (field("name"), None),
                    "typed_parameter" => (node.named_child(0), node.named_child(0)),
                    "list_splat_pattern" | "dictionary_splat_pattern" => (Some(node), Some(node)),
                    _ => return false,
                };
                match splat.filter(|n| n.kind().ends_with("splat_pattern")) {
                    Some(n) => add(n.named_child(0), false, n.kind() == "dictionary_splat_pattern"),
                    None => add(name, !later, false),
                }
                return false;
            }
            ("ruby", kind) if parent == "method_parameters" => {
                match kind {
                    "identifier" => add(Some(node), false, false),
                    "optional_parameter" | "splat_parameter" | "block_parameter" => add(field("name"), false, false),
                    "hash_splat_parameter" => add(field("name"), false, true),
                    "keyword_parameter" => add(field("name"), true, false),
                    _ => {}
                }
                return false;
            }
            ("php", "simple_parameter" | "property_promotion_parameter" | "variadic_parameter") => {
                let rest = node.kind() == "variadic_parameter";
                add(field("name").and_then(|n| n.named_child(0)), !rest, rest);
                return false;
            }
            ("csharp", "parameter") => {
                add(field("name"), true, false);
                return false;
            }
            // `params int[] rest` has no node of its own.
            ("csharp", "identifier") if parent == "parameter_list" => add(Some(node), true, false),
            ("kotlin", "parameter") => {
                add(node.named_child(0), true, false);
                return false;
            }
            ("scala", "parameter") => {
                add(field("name"), true, false);
                return false;
            }
            ("dart", "formal_parameter") => {
                let named = node.parent().filter(|p| p.kind() == "optional_formal_parameters").and_then(|p| p.child(0));
                let own = field("name").or_else(|| node.named_child(0).and_then(|n| n.child_by_field_name("name")));
                add(own, named.is_some_and(|n| n.kind() == "{"), false);
                return false;
            }
            ("swift", "parameter") => {
                add(field("name"), true, false);
                if let (Some(outer), Some(last)) = (field("external_name"), out.last_mut()) {
                    last.label = Some(text(outer)).filter(|label| label != "_");
                    last.outer = last.label.is_some().then(|| outer.start_byte());
                }
                return false;
            }
            _ if self.lang.family == "js" => {
                let name = match node.kind() {
                    "required_parameter" | "optional_parameter" => field("pattern").and_then(plain_name),
                    "assignment_pattern" if parent == "formal_parameters" => field("left").and_then(plain_name),
                    "arrow_function" => field("parameter"),
                    _ if parent == "formal_parameters" => plain_name(node),
                    _ => None,
                };
                if name.is_some() {
                    add(name, false, false);
                }
            }
            _ => {}
        }
        true
    }

    /// What stands for each parameter name in a shape, by the position of its token.
    fn placeholders(&self, signature: &Range<usize>, parameters: &[Parameter]) -> HashMap<usize, String> {
        // There a parameter can be dropped to its type, which changes nothing for a call.
        let declared = if matches!(self.lang.family, "c" | "go") { "" } else { "$" };
        let mut out: HashMap<usize, String> = parameters
            .iter()
            .flat_map(|p| p.declared.map(|(at, _)| (at, declared.to_string())).into_iter().chain(p.outer.map(|at| (at, String::new()))))
            .collect();
        // Elsewhere a signature does not use its own parameters: the same name is another thing.
        if !(matches!(self.lang.family, "js" | "c" | "ruby") || matches!(self.lang.name, "kotlin" | "scala")) {
            return out;
        }
        let first = self.tokens.partition_point(|t| t.at.start < signature.start);
        let tokens = self.tokens[first..].iter().take_while(|t| t.at.end <= signature.end).filter(|t| t.mark.is_none());
        let mut before = "";
        for t in tokens {
            let text = &self.text[t.at.clone()];
            let own =
                || parameters.iter().position(|p| p.name == text && p.declared.is_some_and(|(at, kind)| at < t.at.start && kind == t.kind));
            if !t.quoted
                && !matches!(before, "." | "?." | "::" | "->")
                && !out.contains_key(&t.at.start)
                && let Some(i) = own()
            {
                out.insert(t.at.start, format!("${i}"));
            }
            before = text;
        }
        out
    }

    /// Does every call to `name` on `line` pass an argument by one of `names`? None when one of
    /// them does not show it, or when they differ.
    pub(crate) fn passes(&self, line: i64, name: &str, names: &[String]) -> Option<bool> {
        let mut calls = self
            .parsed
            .refs
            .iter()
            .filter(|r| r.kind == "call" && i64::from(r.line) == line && r.name == name)
            .map(|r| self.call_passes(r.pos(), names));
        let first = calls.next()??;
        calls.all(|other| other == Some(first)).then_some(first)
    }

    fn call_passes(&self, at: usize, names: &[String]) -> Option<bool> {
        let name = self.tree.root_node().descendant_for_byte_range(at, at + 1)?;
        let is_call = |n: &Node<'_>| ["call", "invocation", "creation", "new_expression"].iter().any(|k| n.kind().contains(k));
        let is_list = |n: &Node<'_>| matches!(n.kind(), "argument_list" | "arguments" | "value_arguments" | "call_suffix");
        // The name in an argument belongs to no call of its own.
        let mut call = std::iter::successors(Some(name), |n| n.parent()).take_while(|n| !is_list(n)).find(|n| is_call(n))?;
        let mut found = false;
        loop {
            if call.has_error() {
                return None;
            }
            let mut cursor = call.walk();
            let list = call.children(&mut cursor).find(is_list);
            let Some(list) = list else {
                // Ruby calls without parentheses, and calls with only a closure behind them.
                let bare = self.lang.name == "ruby" && call.child_by_field_name("method") == Some(name)
                    || self.lang.name == "kotlin" && call.named_child_count() > 1;
                return bare.then_some(found);
            };
            let between = self.text.get(name.end_byte()..list.start_byte())?.trim_start_matches(['?', '!']).trim();
            if !(between.is_empty() || between.starts_with(['<', '[', '(', ':'])) {
                return None;
            }
            found |= self.list_passes(list, names)?;
            // Scala: `f(1)(b = 2)`.
            match call.parent() {
                Some(outer) if self.lang.name == "scala" && outer.child_by_field_name("function") == Some(call) => call = outer,
                _ => return Some(found),
            }
        }
    }

    fn list_passes(&self, list: Node<'_>, names: &[String]) -> Option<bool> {
        let mut found = false;
        let mut cursor = list.walk();
        for child in list.named_children(&mut cursor) {
            let field = |name: &str| child.child_by_field_name(name);
            let label = match (self.lang.name, child.kind()) {
                ("swift", "value_arguments") => {
                    found |= self.list_passes(child, names)?;
                    None
                }
                // The label of a second closure behind the call.
                ("swift", "simple_identifier") => Some(child),
                ("swift", "value_argument") => field("name"),
                ("python", "dictionary_splat") | ("ruby", "hash_splat_argument" | "forward_argument") => return None,
                ("python", "keyword_argument") => field("name"),
                ("ruby", "pair") => {
                    let key = field("key")?;
                    if !matches!(key.kind(), "hash_key_symbol" | "simple_symbol" | "string") {
                        return None;
                    }
                    Some(key)
                }
                ("php", "argument") if child.named_child(0).is_some_and(|n| n.kind() == "variadic_unpacking") => return None,
                ("php" | "csharp", "argument") => field("name"),
                ("kotlin", "value_argument") => child.child(0).filter(|_| child.child(1).is_some_and(|n| n.kind() == "=")),
                ("scala", "assignment_expression") => field("left"),
                ("dart", "named_argument") => child.named_child(0).and_then(|n| n.named_child(0)),
                _ => None,
            };
            let quotes = [':', '"', '\'', '`'];
            found |= label.is_some_and(|label| names.iter().any(|n| n == self.text[label.byte_range()].trim_matches(quotes)));
        }
        Some(found)
    }
}

/// The declarator inside a C or C++ one, toward the declared name.
fn declarator(n: Node<'_>) -> Option<Node<'_>> {
    let wraps = matches!(n.kind(), "reference_declarator" | "parenthesized_declarator" | "variadic_declarator");
    n.child_by_field_name("declarator").or_else(|| n.named_child(0).filter(|_| wraps))
}

/// The name a JavaScript pattern binds as a whole; a destructured one takes properties by name.
fn plain_name(n: Node<'_>) -> Option<Node<'_>> {
    match n.kind() {
        "identifier" => Some(n),
        "rest_pattern" => n.named_child(0).filter(|n| n.kind() == "identifier"),
        _ => None,
    }
}
