//! The bindings that can justify a certain Python call.

use super::{Def, Ref};
use std::collections::{HashMap, HashSet};
use std::io::ErrorKind;
use std::path::Path;
use tree_sitter::Node;

pub(super) const LOCAL: &str = "py:local-def";
pub(super) const IMPORT: &str = "py:from:";
pub(super) const UNKNOWN_WRITE: &str = "*";

pub(crate) fn is_proof(via: &str) -> bool {
    via == LOCAL || via.starts_with(IMPORT)
}

fn exists_or_unknown(path: &Path) -> bool {
    !matches!(path.symlink_metadata(), Err(err) if err.kind() == ErrorKind::NotFound)
}

fn alternate_module(stem: &Path, expected: &Path) -> bool {
    let source = stem.with_extension("py");
    if (source != expected && exists_or_unknown(&source)) || (!source.is_file() && exists_or_unknown(&stem.with_extension("pyc"))) {
        return true;
    }
    let (Some(parent), Some(name)) = (stem.parent(), stem.file_name().and_then(|name| name.to_str())) else { return true };
    let entries = match parent.read_dir() {
        Ok(entries) => entries,
        Err(err) => return err.kind() != ErrorKind::NotFound,
    };
    entries.into_iter().any(|entry| {
        entry.map_or(true, |entry| {
            entry.file_name().to_str().is_some_and(|file| {
                file.strip_prefix(name)
                    .is_some_and(|suffix| suffix.starts_with('.') && (suffix.ends_with(".so") || suffix.ends_with(".pyd")))
            })
        })
    })
}

pub(crate) fn unshadowed(root: &Path, caller: &str, via: &str, target: &str, name: &str) -> bool {
    let target = root.join(target);
    if let Some(module) = via.strip_prefix(IMPORT) {
        let module_path = module.replace('.', "/");
        let stem = root.join(&module_path);
        let package = stem.join("__init__");
        if target != stem.with_extension("py") && target != package.with_extension("py") {
            return false;
        }
        let first = module.split('.').next().unwrap_or_default();
        let mut dir = Path::new(caller).parent();
        while let Some(relative) = dir.filter(|dir| !dir.as_os_str().is_empty()) {
            let local = root.join(relative).join(first);
            if alternate_module(&local, &target) || alternate_module(&local.join("__init__"), &target) {
                return false;
            }
            dir = relative.parent();
        }
        for (end, _) in module_path.match_indices('/') {
            let parent = root.join(&module_path[..end]);
            let init = parent.join("__init__");
            if alternate_module(&parent, &target) || alternate_module(&init, &init.with_extension("py")) {
                return false;
            }
        }
        if alternate_module(&stem, &target) || alternate_module(&package, &target) {
            return false;
        }
    } else if via != LOCAL || target != root.join(caller) {
        return false;
    }
    if target.file_name().is_some_and(|file| file == "__init__.py")
        && let Some(dir) = target.parent()
    {
        let child = dir.join(name);
        return !exists_or_unknown(&child) && !alternate_module(&child, &target);
    }
    true
}

// CPython can resolve built-in, frozen and startup modules before searching the checkout.
pub(super) fn runtime_module(name: &str) -> bool {
    const MODULES: &str = "__main__ _abc _ast _codecs _collections _collections_abc _frozen_importlib
        _frozen_importlib_external _functools _imp _io _locale _operator _signal _sitebuiltins _sre
        _stat _string _suggestions _symtable _sysconfig _thread _tokenize _tracemalloc _typing _warnings
        _weakref abc atexit builtins codecs encodings errno faulthandler gc genericpath importlib io
        itertools marshal nt ntpath os posix posixpath pwd runpy site sitecustomize stat sys time
        types usercustomize winreg zipimport";
    MODULES.split_whitespace().any(|module| module == name)
}

enum Binding<'a> {
    Def,
    Import(&'a str),
}

fn field<'t>(node: Node<'t>, field: &str, child: Node<'t>) -> bool {
    node.child_by_field_name(field) == Some(child)
}

fn bare_call(node: Node, parent: Node) -> bool {
    parent.kind() == "call" && field(parent, "function", node)
}

fn word(name: &str) -> bool {
    !name.is_empty() && name.len() <= 100 && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn utf8_source(src: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(src) else { return false };
    // Python's encoding cookie can make the interpreter see different tokens in ASCII bytes.
    let lines = text.trim_start_matches('\u{feff}').lines().flat_map(|line| line.split('\r'));
    for line in lines.take(2) {
        let line = line.trim_start_matches([' ', '\t', '\x0c']);
        if !line.starts_with('#') {
            if !line.is_empty() {
                break;
            }
            continue;
        }
        for (i, marker) in line.match_indices("coding") {
            let Some(codec) = line[i + marker.len()..].strip_prefix([':', '=']) else { continue };
            let codec = codec.trim_start_matches([' ', '\t']);
            let name = codec.split(|c: char| !c.is_ascii_alphanumeric() && !"-_.".contains(c)).next().unwrap_or("");
            if !name.is_empty() {
                return name.eq_ignore_ascii_case("utf-8") || name.eq_ignore_ascii_case("utf8") || name.eq_ignore_ascii_case("utf_8");
            }
        }
    }
    true
}

fn opens_scope(kind: &str) -> bool {
    matches!(
        kind,
        "function_definition"
            | "class_definition"
            | "lambda"
            | "list_comprehension"
            | "set_comprehension"
            | "dictionary_comprehension"
            | "generator_expression"
    )
}

// A write can be inside unpacking or parentheses. Stop at the first enclosing expression
// that is not a target wrapper, so a read within an attribute or subscript does not count.
fn writes_attribute<'t>(mut node: Node<'t>, ancestors: &[Node<'t>]) -> bool {
    for &parent in ancestors.iter().rev() {
        match parent.kind() {
            "list_pattern"
            | "tuple_pattern"
            | "pattern_list"
            | "list_splat_pattern"
            | "expression_list"
            | "tuple"
            | "list"
            | "parenthesized_expression" => node = parent,
            "assignment" | "augmented_assignment" | "for_statement" | "for_in_clause" => return field(parent, "left", node),
            "as_pattern_target" | "delete_statement" => return true,
            _ => return false,
        }
    }
    false
}

// Spellings that can expose a namespace or write a computed name. A use outside the shapes
// `classify` accepts records an unknown write.
const FLAGGED: &[&str] = &[
    "__dict__",
    "__globals__",
    "__builtins__",
    "__code__",
    "__prepare__",
    "__import__",
    "__setattr__",
    "__delattr__",
    "__path__",
    "f_globals",
    "f_builtins",
    "f_locals",
    "exec",
    "eval",
    "getattr",
    "setattr",
    "delattr",
    "vars",
    "monkeypatch",
    "patch",
    "reload",
    "syspath_prepend",
];
// Namespaces whose keys alone may be read.
const NAMESPACES: &[&str] = &["__dict__", "__globals__", "__builtins__", "__path__", "f_globals", "f_builtins", "f_locals"];
// A key-only read through `len` or `hasattr` hands a namespace to the builtin, so their names are guarded too.
const TRUSTED_BUILTINS: &[&str] = &["len", "hasattr"];
const IMPORT_SYSTEM: &[&str] = &["sys", "modules", "path", "meta_path", "path_hooks", "path_importer_cache"];
// Patching these changes how imports resolve, whatever object holds them.
const IMPORT_MACHINERY: &[&str] = &[
    "importlib",
    "_bootstrap",
    "_bootstrap_external",
    "_frozen_importlib",
    "_frozen_importlib_external",
    "machinery",
    "find_spec",
    "find_module",
    "load_module",
    "exec_module",
    "create_module",
    "_find_spec",
    "_find_and_load",
    "import_module",
];
// `chdir` is left out: with an empty `sys.path` entry the working directory decides imports.
const MONKEYPATCH_METHODS: &[&str] = &["setattr", "delattr", "setenv", "delenv", "undo", "context"];

fn dangerous(name: &str) -> bool {
    FLAGGED.contains(&name)
        || TRUSTED_BUILTINS.contains(&name)
        || IMPORT_SYSTEM.contains(&name)
        || matches!(name, "__class__" | "__bases__" | "__getattribute__" | "globals" | "locals")
        || IMPORT_MACHINERY.contains(&name)
}

enum Use {
    None,
    Named(Vec<String>),
    Unknown,
}

fn identifier(name: &str) -> bool {
    word(name) && !name.starts_with(|c: char| c.is_ascii_digit())
}

/// The text of a string literal with no interpolation, escape or byte prefix.
fn literal<'s>(node: Node, src: &'s [u8]) -> Option<&'s str> {
    if node.kind() != "string" {
        return None;
    }
    let (mut start, mut end, mut content) = (None, None, None);
    for child in node.children(&mut node.walk()) {
        match child.kind() {
            "string_start" if start.is_none() => start = Some(child),
            "string_end" if end.is_none() => end = Some(child),
            "string_content" if content.is_none() && child.named_child_count() == 0 => content = Some(child),
            _ => return None,
        }
    }
    let prefix = start?.utf8_text(src).ok()?.trim_end_matches(['"', '\'']);
    if !matches!(prefix, "" | "u" | "U") || end.is_none() {
        return None;
    }
    content.map_or(Some(""), |content| content.utf8_text(src).ok())
}

/// The segments of a dotted patch target. Only the last one is written; `sys` may lead to it.
fn dotted(target: &str) -> Option<Vec<String>> {
    let segments: Vec<&str> = target.split('.').collect();
    let (last, path) = segments.split_last()?;
    let safe = |s: &&str| identifier(s) && (*s == "sys" || !dangerous(s));
    (!path.is_empty() && identifier(last) && !dangerous(last) && path.iter().all(safe))
        .then(|| segments.iter().map(|s| s.to_string()).collect())
}

fn named(node: Node, src: &[u8]) -> Option<Vec<String>> {
    literal(node, src).filter(|name| identifier(name) && !dangerous(name)).map(|name| vec![name.to_string()])
}

struct Args<'t> {
    positional: Vec<Node<'t>>,
    keywords: Vec<(&'t str, Node<'t>)>,
}

/// A call's arguments, or None when a splat or a generator hides them.
fn arguments<'t>(call: Node<'t>, src: &'t [u8]) -> Option<Args<'t>> {
    let list = call.child_by_field_name("arguments").filter(|a| a.kind() == "argument_list")?;
    let mut args = Args { positional: Vec::new(), keywords: Vec::new() };
    for arg in list.named_children(&mut list.walk()) {
        match arg.kind() {
            "comment" => {}
            "list_splat" | "dictionary_splat" => return None,
            "keyword_argument" => {
                args.keywords.push((arg.child_by_field_name("name")?.utf8_text(src).ok()?, arg.child_by_field_name("value")?));
            }
            _ => args.positional.push(arg),
        }
    }
    Some(args)
}

fn called(callee: Node) -> Option<Node> {
    callee.parent().filter(|call| call.kind() == "call" && field(*call, "function", callee))
}

fn attribute_name<'s>(attribute: Node, src: &'s [u8]) -> Option<&'s str> {
    attribute.child_by_field_name("attribute").and_then(|name| name.utf8_text(src).ok())
}

/// A call of the bare name `name`.
fn calls_builtin(call: Node, name: &str, src: &[u8]) -> bool {
    call.kind() == "call" && call.child_by_field_name("function").is_some_and(|f| f.kind() == "identifier" && f.utf8_text(src) == Ok(name))
}

/// `k in ns` or `k not in ns`.
fn membership(ns: Node, parent: Node) -> bool {
    parent.kind() == "comparison_operator"
        && parent.named_child_count() == 2
        && parent.named_child(1) == Some(ns)
        && matches!(parent.child_by_field_name("operators").map(|op| op.kind()), Some("in" | "not in"))
}

/// A namespace used only for its keys: `k in ns`, `k not in ns`, `len(ns)`, or `ns.keys()` as the
/// right side of `in` or a `for` loop. The `len` form trusts the builtin, which `uses_len` records.
fn keys_only(ns: Node, src: &[u8], uses_len: &mut bool) -> bool {
    let Some(parent) = ns.parent() else { return false };
    if membership(ns, parent) {
        return true;
    }
    if parent.kind() == "attribute"
        && field(parent, "object", ns)
        && attribute_name(parent, src) == Some("keys")
        && let Some(call) = called(parent)
        && arguments(call, src).is_some_and(|args| args.positional.is_empty() && args.keywords.is_empty())
        && let Some(user) = call.parent()
    {
        return membership(call, user) || (matches!(user.kind(), "for_statement" | "for_in_clause") && field(user, "right", call));
    }
    if parent.kind() == "argument_list"
        && let Some(call) = parent.parent()
        && calls_builtin(call, "len", src)
        && arguments(call, src).is_some_and(|args| args.positional == [ns] && args.keywords.is_empty())
    {
        *uses_len = true;
        return true;
    }
    false
}

/// `x.__dict__.copy()`: a fresh dict. A shared `x.__dict__` would let outside code write `x`'s namespace.
fn copied_dict(node: Node, src: &[u8]) -> bool {
    node.kind() == "call"
        && arguments(node, src).is_some_and(|args| args.positional.is_empty() && args.keywords.is_empty())
        && node.child_by_field_name("function").is_some_and(|copy| {
            copy.kind() == "attribute"
                && attribute_name(copy, src) == Some("copy")
                && copy
                    .child_by_field_name("object")
                    .is_some_and(|dict| dict.kind() == "attribute" && attribute_name(dict, src) == Some("__dict__"))
        })
}

/// `a.__dict__ = b.__dict__.copy()` as a whole statement. Only an instance accepts it: module and
/// class `__dict__` are read-only.
fn transplant(dict: Node, src: &[u8]) -> bool {
    let mut value = dict;
    if let Some(copy) = dict.parent().filter(|p| p.kind() == "attribute" && field(*p, "object", dict))
        && let Some(call) = called(copy)
    {
        value = call;
    }
    let Some(assignment) = value.parent().filter(|p| p.kind() == "assignment") else { return false };
    let (Some(left), Some(right)) = (assignment.child_by_field_name("left"), assignment.child_by_field_name("right")) else {
        return false;
    };
    (left == dict || right == value)
        && assignment.child_by_field_name("type").is_none()
        && assignment.parent().is_some_and(|s| s.kind() == "expression_statement")
        && left.kind() == "attribute"
        && attribute_name(left, src) == Some("__dict__")
        && copied_dict(right, src)
}

fn in_class(definition: Node) -> bool {
    let mut parent = definition.parent();
    if parent.is_some_and(|p| p.kind() == "decorated_definition") {
        parent = parent.and_then(|p| p.parent());
    }
    parent.filter(|p| p.kind() == "block").and_then(|p| p.parent()).is_some_and(|p| p.kind() == "class_definition")
}

/// A name being bound, which writes no namespace another module reads. Dunder names bind
/// module state (`__path__`, `__builtins__`), so only parameters, keywords and methods qualify.
fn binds<'t>(node: Node<'t>, parent: Node<'t>, ancestors: &[Node<'t>], name: &str) -> bool {
    let parameter_list = |n: Node| matches!(n.kind(), "parameters" | "lambda_parameters" | "typed_parameter");
    match parent.kind() {
        "parameters" | "lambda_parameters" | "typed_parameter" => true,
        "default_parameter" | "typed_default_parameter" | "keyword_argument" => field(parent, "name", node),
        "list_splat_pattern" | "dictionary_splat_pattern" if parent.parent().is_some_and(parameter_list) => true,
        "function_definition" | "class_definition" => field(parent, "name", node) && (!name.starts_with("__") || in_class(parent)),
        _ if name.starts_with("__") => false,
        "dotted_name" => {
            parent.parent().is_some_and(|import| matches!(import.kind(), "import_statement" | "import_from_statement" | "relative_import"))
        }
        "global_statement" | "nonlocal_statement" => true,
        "named_expression" => field(parent, "name", node),
        "augmented_assignment" => false,
        _ => writes_attribute(node, ancestors),
    }
}

fn patch(callee: Node, src: &[u8]) -> Use {
    if let Some(call) = called(callee) {
        let Some(args) = arguments(call, src) else { return Use::Unknown };
        let target = match args.positional.first() {
            Some(&target) => Some(target),
            None => args.keywords.iter().find(|&&(k, _)| k == "target").map(|&(_, value)| value),
        };
        return target.and_then(|target| literal(target, src)).and_then(dotted).map_or(Use::Unknown, Use::Named);
    }
    let Some(method) = callee.parent().filter(|p| p.kind() == "attribute" && field(*p, "object", callee)) else { return Use::Unknown };
    let Some(args) = called(method).and_then(|call| arguments(call, src)) else { return Use::Unknown };
    let names = match attribute_name(method, src) {
        Some("object") if args.positional.len() >= 2 => named(args.positional[1], src),
        Some("multiple") if args.positional.len() == 1 && !args.keywords.is_empty() => {
            let target = args.positional[0];
            let module = if matches!(target.kind(), "string" | "concatenated_string") {
                literal(target, src).and_then(dotted)
            } else {
                Some(Vec::new())
            };
            module.filter(|_| args.keywords.iter().all(|&(k, _)| identifier(k) && !dangerous(k))).map(|mut names| {
                names.extend(args.keywords.iter().map(|&(k, _)| k.to_string()));
                names
            })
        }
        _ => None,
    };
    names.map_or(Use::Unknown, Use::Named)
}

/// `hasattr(sys, "name")` for a name outside the import system: the builtin only reads.
fn probes(node: Node, parent: Node, src: &[u8]) -> bool {
    parent.kind() == "argument_list"
        && parent.parent().is_some_and(|call| {
            calls_builtin(call, "hasattr", src)
                && arguments(call, src).is_some_and(|args| {
                    args.keywords.is_empty()
                        && args.positional.len() == 2
                        && args.positional[0] == node
                        && literal(args.positional[1], src).is_some_and(|name| identifier(name) && !IMPORT_SYSTEM.contains(&name))
                })
        })
}

/// What one use of a flagged spelling can write. `Unknown` unless the use matches a shape
/// that provably writes nothing or only a literal name.
fn classify<'t>(node: Node<'t>, name: &str, parent: Node<'t>, ancestors: &[Node<'t>], src: &[u8], uses_len: &mut bool) -> Use {
    if binds(node, parent, ancestors, name) {
        return Use::None;
    }
    let attribute = parent.kind() == "attribute" && field(parent, "attribute", node);
    let callee = if attribute { parent } else { node };
    let exempt = match name {
        "setattr" | "delattr" => {
            let value = usize::from(name == "setattr");
            let names = called(callee).and_then(|call| arguments(call, src)).and_then(|args| {
                if !attribute {
                    (args.keywords.is_empty() && args.positional.len() == 2 + value).then(|| named(args.positional[1], src)).flatten()
                } else if !args.keywords.iter().all(|&(k, _)| k == "raising") {
                    None
                } else if args.positional.len() == 2 + value {
                    named(args.positional[1], src)
                } else if args.positional.len() == 1 + value {
                    literal(args.positional[0], src).and_then(dotted)
                } else {
                    None
                }
            });
            return names.map_or(Use::Unknown, Use::Named);
        }
        "patch" => return patch(callee, src),
        "getattr" => {
            !attribute
                && called(node).and_then(|call| arguments(call, src)).is_some_and(|args| {
                    args.keywords.is_empty() && matches!(args.positional.len(), 2 | 3) && named(args.positional[1], src).is_some()
                })
        }
        "monkeypatch" => {
            !attribute
                && parent.kind() == "attribute"
                && field(parent, "object", node)
                && attribute_name(parent, src).is_some_and(|m| MONKEYPATCH_METHODS.contains(&m))
                && called(parent).is_some()
        }
        "vars" => {
            !attribute
                && called(node).is_some_and(|call| {
                    arguments(call, src).is_some_and(|args| args.positional.len() <= 1 && args.keywords.is_empty())
                        && keys_only(call, src, uses_len)
                })
        }
        _ => {
            attribute && NAMESPACES.contains(&name) && (keys_only(parent, src, uses_len) || (name == "__dict__" && transplant(parent, src)))
        }
    };
    if exempt { Use::None } else { Use::Unknown }
}

#[derive(Default)]
struct Scope<'a> {
    parent: usize,
    blocked: HashSet<&'a str>,
}

pub(super) fn mark(root: Node, src: &[u8], defs: &mut [Def], refs: &mut [Ref]) -> HashSet<String> {
    let mut bindings = HashMap::new();
    for statement in root.named_children(&mut root.walk()) {
        if statement.kind() == "function_definition"
            && let Some(node) = statement.child_by_field_name("name")
            && let Ok(name) = node.utf8_text(src)
            && word(name)
        {
            bindings.insert(name, (node.start_byte(), statement.end_byte(), Binding::Def));
        }
        if statement.kind() == "import_from_statement"
            && let Some(module) = statement.child_by_field_name("module_name").filter(|n| n.kind() == "dotted_name")
            && let Ok(module) = module.utf8_text(src)
            && module.split('.').all(word)
        {
            for item in statement.children_by_field_name("name", &mut statement.walk()) {
                if item.kind() == "dotted_name"
                    && let Ok(name) = item.utf8_text(src)
                    && word(name)
                {
                    bindings.insert(name, (item.start_byte(), statement.end_byte(), Binding::Import(module)));
                }
            }
        }
    }

    let mut writes = HashSet::new();
    let mut sys_names = HashSet::from(["sys"]);
    let mut path_receivers = HashSet::new();
    let mut escaped_names = HashSet::new();
    let mut probed_names = HashSet::new();
    let mut uses_len = false;
    let mut builtins_rebound = false;
    let tracks_sys = src.windows(3).any(|token| token == b"sys");
    let mut blocked = root.has_error() || !utf8_source(src);
    // An unreadable or invalid AST cannot rule out a write in this file.
    if blocked {
        writes.insert(UNKNOWN_WRITE.to_string());
        return writes;
    }
    let mut scopes = vec![Scope::default()];
    let mut ancestors: Vec<Node<'_>> = Vec::new();
    let mut stack = Vec::new();
    let mut calls = HashMap::new();
    let mut cur = root.walk();
    'walk: loop {
        let node = cur.node();
        if opens_scope(node.kind()) {
            scopes.push(Scope { parent: stack.last().map_or(0, |&(_, i)| i), blocked: HashSet::new() });
            stack.push((ancestors.len(), scopes.len() - 1));
        }
        let scope = stack.last().map_or(0, |&(_, i)| i);
        if node.kind() == "wildcard_import" {
            blocked = true;
            if ancestors
                .last()
                .is_some_and(|parent| parent.child_by_field_name("module_name").is_some_and(|n| n.utf8_text(src) == Ok("sys")))
            {
                writes.insert(UNKNOWN_WRITE.to_string());
            }
        }
        if node.kind() == "aliased_import"
            && ancestors.last().is_some_and(|n| n.kind() == "import_statement")
            && node.child_by_field_name("name").is_some_and(|n| n.utf8_text(src) == Ok("sys"))
            && let Some(alias) = node.child_by_field_name("alias").and_then(|n| n.utf8_text(src).ok())
        {
            sys_names.insert(alias);
        }
        if node.kind() == "identifier"
            && let Ok(name) = node.utf8_text(src)
            && let Some(&parent) = ancestors.last()
        {
            // Python normalizes identifiers. Avoid treating their source spelling as identity.
            if !name.is_ascii() {
                writes.insert(UNKNOWN_WRITE.to_string());
            }
            if FLAGGED.contains(&name) {
                match classify(node, name, parent, &ancestors, src, &mut uses_len) {
                    Use::None => {}
                    Use::Named(names) => writes.extend(names),
                    Use::Unknown => {
                        writes.insert(UNKNOWN_WRITE.to_string());
                    }
                }
            }
            let member = parent.kind() == "attribute" && field(parent, "attribute", node);
            let keyword = parent.kind() == "keyword_argument" && field(parent, "name", node);
            if TRUSTED_BUILTINS.contains(&name) && !bare_call(node, parent) && !member && !keyword {
                builtins_rebound = true;
            }
            match name {
                "globals" | "locals" => blocked = true,
                "modules" | "path" | "meta_path" | "path_hooks" | "path_importer_cache"
                    if ancestors.iter().rev().any(|n| {
                        n.kind() == "import_from_statement"
                            && n.child_by_field_name("module_name").is_some_and(|m| m.utf8_text(src) == Ok("sys"))
                    }) =>
                {
                    writes.insert(UNKNOWN_WRITE.to_string());
                }
                _ => {}
            }
            // Once the sys namespace is passed as a value, an indirect path write can
            // change which module an absolute import loads.
            if tracks_sys && !matches!(parent.kind(), "dotted_name" | "aliased_import" | "attribute") {
                if probes(node, parent, src) {
                    probed_names.insert(name);
                } else {
                    escaped_names.insert(name);
                }
            }
            if member {
                // Other modules can expose the sys namespace as an attribute, as os.sys does.
                if matches!(name, "sys" | "meta_path" | "path_hooks" | "path_importer_cache")
                    || (name == "modules" && !keys_only(parent, src, &mut uses_len))
                {
                    writes.insert(UNKNOWN_WRITE.to_string());
                }
                if name == "path"
                    && !keys_only(parent, src, &mut uses_len)
                    && let Some(object) = parent.child_by_field_name("object").and_then(|o| o.utf8_text(src).ok())
                {
                    path_receivers.insert(object);
                }
                if writes_attribute(parent, &ancestors[..ancestors.len() - 1]) {
                    let written = if name == "__class__" || TRUSTED_BUILTINS.contains(&name) { UNKNOWN_WRITE } else { name };
                    writes.insert(written.to_string());
                }
            } else if let Some(&(binding, end, _)) = bindings.get(name)
                && node.start_byte() != binding
                && !(parent.kind() == "dotted_name"
                    && ancestors
                        .iter()
                        .rev()
                        .nth(1)
                        .is_some_and(|import| import.kind() == "import_from_statement" && field(*import, "module_name", parent)))
            {
                if bare_call(node, parent) {
                    let mut class_namespace = false;
                    let mut recursive = false;
                    for scope in ancestors.windows(2).rev() {
                        let [owner, inside] = scope else { continue };
                        if owner.kind() == "class_definition" {
                            class_namespace = true;
                            break;
                        }
                        if owner.kind() == "function_definition" && field(*owner, "body", *inside) {
                            recursive =
                                owner.end_byte() == end && owner.child_by_field_name("name").is_some_and(|n| n.start_byte() == binding);
                            break;
                        }
                    }
                    if !class_namespace && (node.start_byte() >= end || recursive) {
                        calls.insert(node.start_byte(), scope);
                    }
                } else {
                    let owner = if opens_scope(parent.kind()) && field(parent, "name", node) {
                        scopes[scope].parent
                    } else if matches!(parent.kind(), "global_statement" | "nonlocal_statement" | "named_expression") {
                        0
                    } else {
                        scope
                    };
                    scopes[owner].blocked.insert(name);
                }
            }
        }
        if cur.goto_first_child() {
            ancestors.push(node);
            continue;
        }
        loop {
            if stack.last().is_some_and(|&(depth, _)| depth == ancestors.len()) {
                stack.pop();
            }
            if cur.goto_next_sibling() {
                break;
            }
            if !cur.goto_parent() {
                break 'walk;
            }
            ancestors.pop();
        }
    }
    if !sys_names.is_disjoint(&path_receivers) || !sys_names.is_disjoint(&escaped_names) {
        writes.insert(UNKNOWN_WRITE.to_string());
    }
    // A namespace handed to `len` or `hasattr` is safe only with the builtins this file cannot rebind.
    if (uses_len || !sys_names.is_disjoint(&probed_names)) && (blocked || builtins_rebound) {
        writes.insert(UNKNOWN_WRITE.to_string());
    }
    if blocked {
        return writes;
    }
    for def in defs {
        if let Some(&(binding, end, Binding::Def)) = bindings.get(def.name.as_str())
            && (def.start..end).contains(&binding)
            && def.end == end
            && !scopes[0].blocked.contains(def.name.as_str())
        {
            def.py_def = true;
        }
    }
    for call in refs {
        let Some(mut scope) = calls.get(&call.pos).copied().filter(|_| call.kind == "call" && !call.recv) else { continue };
        let name = call.name.as_str();
        while scope != 0 && !scopes[scope].blocked.contains(name) {
            scope = scopes[scope].parent;
        }
        if scope == 0 && !scopes[0].blocked.contains(name) {
            call.via = Some(match bindings[name].2 {
                Binding::Def => LOCAL.to_string(),
                Binding::Import(module) => format!("{IMPORT}{module}"),
            });
        }
    }
    writes
}
