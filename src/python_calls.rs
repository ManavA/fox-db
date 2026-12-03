//! The bindings that can justify a certain Python call.

use super::{Def, Ref};
use std::collections::{HashMap, HashSet};
use std::io::ErrorKind;
use std::path::Path;
use tree_sitter::Node;

pub(super) const LOCAL: &str = "py:local-def";
/// A call that precedes its module-level def in the source.
pub(super) const LOCAL_LATER: &str = "py:local-def:later";
pub(super) const IMPORT: &str = "py:from:";
pub(super) const UNKNOWN_WRITE: &str = "*";
/// A runner can start a module with names already in its globals, which a call can reach before the def runs.
pub(super) const SEEDED_GLOBALS: &str = "+";

pub(crate) fn is_proof(via: &str) -> bool {
    via == LOCAL || via == LOCAL_LATER || via.starts_with(IMPORT)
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
    } else if !matches!(via, LOCAL | LOCAL_LATER) || target != root.join(caller) {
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

// Before a module-level def runs, a lookup of its name falls through to builtins. Capitalized
// and underscore names cover the exception classes, constants and names gettext installs.
fn builtin_fallback(name: &str) -> bool {
    const BUILTINS: &str = "abs aiter all anext any ascii bin bool breakpoint bytearray bytes callable chr
        classmethod compile complex copyright credits delattr dict dir divmod display enumerate eval exec
        exit filter float format frozenset get_ipython getattr gettext globals hasattr hash help hex id
        input int isinstance issubclass iter len license list locals map max memoryview min next ngettext
        npgettext object oct open ord pgettext pow print property quit range repr reversed round set
        setattr slice sorted staticmethod str sum super tuple type vars zip";
    name.starts_with(|c: char| c == '_' || c.is_ascii_uppercase()) || BUILTINS.split_whitespace().any(|builtin| builtin == name)
}

#[derive(Clone, Copy)]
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
            // These names can expose namespace dictionaries or perform computed writes.
            // Seeing a reference suffices, even if it is first saved under another name.
            match name {
                "globals" | "locals" => blocked = true,
                "__dict__" | "__globals__" | "__builtins__" | "__code__" | "__prepare__" | "__import__" | "__setattr__" | "__delattr__"
                | "__path__" | "f_globals" | "f_builtins" | "f_locals" | "exec" | "eval" | "getattr" | "setattr" | "delattr" | "vars"
                | "monkeypatch" | "patch" | "reload" => {
                    writes.insert(UNKNOWN_WRITE.to_string());
                }
                "runpy" | "run_path" | "run_module" | "_run_code" | "_run_module_code" => {
                    writes.insert(SEEDED_GLOBALS.to_string());
                }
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
                escaped_names.insert(name);
            }
            if parent.kind() == "attribute" && field(parent, "attribute", node) {
                // Other modules can expose the sys namespace as an attribute, as os.sys does.
                if matches!(name, "sys" | "modules" | "meta_path" | "path_hooks" | "path_importer_cache") {
                    writes.insert(UNKNOWN_WRITE.to_string());
                }
                if name == "path"
                    && let Some(object) = parent.child_by_field_name("object").and_then(|o| o.utf8_text(src).ok())
                {
                    path_receivers.insert(object);
                }
                if writes_attribute(parent, &ancestors[..ancestors.len() - 1]) {
                    let written = if name == "__class__" { UNKNOWN_WRITE } else { name };
                    writes.insert(written.to_string());
                }
            } else if let Some(&(binding, end, kind)) = bindings.get(name)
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
                    let mut deferred = false;
                    for scope in ancestors.windows(2).rev() {
                        let [owner, inside] = scope else { continue };
                        if owner.kind() == "class_definition" {
                            class_namespace = true;
                            break;
                        }
                        if owner.kind() == "function_definition" && field(*owner, "body", *inside) {
                            recursive =
                                owner.end_byte() == end && owner.child_by_field_name("name").is_some_and(|n| n.start_byte() == binding);
                            deferred = true;
                            break;
                        }
                    }
                    // A body that runs before a later def either raises NameError or reaches a builtin.
                    let forward = deferred && matches!(kind, Binding::Def) && !builtin_fallback(name);
                    if !class_namespace && (node.start_byte() >= end || recursive || forward) {
                        calls.insert(node.start_byte(), (scope, node.start_byte() < binding));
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
        let Some((mut scope, later)) = calls.get(&call.pos).copied().filter(|_| call.kind == "call" && !call.recv) else { continue };
        let name = call.name.as_str();
        while scope != 0 && !scopes[scope].blocked.contains(name) {
            scope = scopes[scope].parent;
        }
        if scope == 0 && !scopes[0].blocked.contains(name) {
            call.via = Some(match bindings[name].2 {
                Binding::Def if later => LOCAL_LATER.to_string(),
                Binding::Def => LOCAL.to_string(),
                Binding::Import(module) => format!("{IMPORT}{module}"),
            });
        }
    }
    writes
}
