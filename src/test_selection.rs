//! `fox tests`: the tests that reach a change, found by walking the indexed calls in reverse.
//!
//! A test is `certain` only when every call from it to the change is proven for the files as they
//! are now. Any other path makes it `guessed`, and a change that no test reaches is listed in
//! `uncovered` with the reason, so an empty answer never reads as a safe one.

use crate::check::{self, FileDiff};
use crate::cochange::{History, Pair};
use crate::gitsnap::Blobs;
use crate::project::Project;
use crate::test_run::{ModuleFile, module_files};
use crate::{lang, tscode, tsindex};
use anyhow::Result;
use rusqlite::{Connection, params};
use serde::Serialize;
use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use tree_sitter::{Node, Parser, Tree};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Certainty {
    Guessed,
    Certain,
}

const NO_CALLS: usize = usize::MAX;

fn steps<S: serde::Serializer>(distance: &usize, s: S) -> std::result::Result<S::Ok, S::Error> {
    if *distance == NO_CALLS { s.serialize_none() } else { s.serialize_u64(*distance as u64) }
}

#[derive(Debug, Clone, Serialize)]
pub struct Test {
    /// As its runner prints it, without the file's module path: `tests::adds`, `TestSum::test_two`,
    /// `group > title`.
    pub name: String,
    pub path: String,
    pub line: i64,
    pub runner: Option<&'static str>,
    pub certainty: Certainty,
    /// The changed definitions it reaches.
    pub reaches: Vec<String>,
    /// Calls between the test and the nearest change; 0 for a changed test, `null` when only history
    /// ties them.
    #[serde(serialize_with = "steps")]
    pub distance: usize,
    /// Those calls, from the test to the change.
    pub via: Vec<Step>,
    /// The changed file that its file usually changes with.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub history: Option<Pair>,
    #[serde(skip)]
    pub(crate) parts: Vec<String>,
    /// The runner makes one test per parameter set, named after this one.
    #[serde(skip)]
    pub(crate) generated: bool,
    /// The title is an expression, so the runner cannot select it by name.
    #[serde(skip)]
    pub(crate) unnamed: bool,
}

/// One call on the way from a test to a change: what is called, and where the call is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Step {
    pub name: String,
    pub path: String,
    pub line: i64,
}

/// A test that reaches one changed definition: its place in [`Selection::tests`], and how.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Link {
    pub test: usize,
    pub distance: usize,
    pub certain: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    NotCode,
    TopLevel,
    Removed,
    NoTest,
    Unresolved,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct Uncovered {
    /// None for a symbol name the index does not know.
    pub path: Option<String>,
    pub name: Option<String>,
    pub reason: Reason,
}

type Links = BTreeMap<(String, String), Vec<Link>>;

#[derive(Debug, Default)]
pub struct Selection {
    pub tests: Vec<Test>,
    pub uncovered: Vec<Uncovered>,
    pub notes: Vec<String>,
    pub complete: bool,
    pub stale: bool,
    /// Why the selected tests cannot stand for the whole suite. Empty when nothing known says so.
    pub doubts: Vec<String>,
    pub(crate) history: History,
    /// The changed files, documentation left out, and whether each is gone.
    pub(crate) changed: BTreeMap<String, bool>,
    pub(crate) diffs: BTreeMap<String, FileDiff>,
    /// By file and qualified name of a changed definition.
    pub(crate) links: Links,
}

/// How far a selection reads before it stops and says so.
#[derive(Debug, Clone, Copy)]
pub struct Caps {
    /// Definitions visited, summed over the changed definitions.
    pub steps: usize,
    /// Bytes of source parsed to recognize tests.
    pub bytes: u64,
}

impl Default for Caps {
    fn default() -> Self {
        Caps { steps: 100_000, bytes: 64 << 20 }
    }
}

/// Definitions whose callers are proven complete line by line; more than this is not attempted.
const PROVE_MAX: usize = 40;
/// A call guessed among more same-name definitions than this says nothing about any of them.
const WEAK_GUESS: i64 = 8;

/// One test, or one JS `describe` block, in a source file.
#[derive(Debug, Clone)]
struct Block {
    parts: Vec<String>,
    line: i64,
    end_line: i64,
    /// The callback's byte range (JS).
    body: (usize, usize),
    suite: bool,
    generated: bool,
    unnamed: bool,
}

/// The innermost block around a use of a name, and whether its callback runs the use itself.
type Use = (Option<usize>, bool);

#[derive(Default)]
struct Source {
    blocks: Vec<Block>,
    /// JS: where a line uses a name.
    uses: HashMap<(i64, String), Vec<Use>>,
    /// Lines of pytest fixture functions.
    fixtures: HashSet<i64>,
    /// Python: the parameters of functions, by the line of the function.
    parameters: Vec<(i64, Vec<String>)>,
    /// Lines of functions that a runner calls, or may call, in a form listed nowhere else.
    unrecognized: HashSet<i64>,
    /// Rust: lines of functions under a `cfg` other than `#[cfg(test)]`, which may not be compiled.
    guarded: HashSet<i64>,
    /// Rust: lines of functions under `#[cfg(test)]`, which other crates cannot see.
    test_only: HashSet<i64>,
    /// Rust: names in the tokens of a macro that may not evaluate them.
    tokens: HashSet<(i64, String)>,
    /// Rust: names that a `cfg` import or a field pattern may bind to something else.
    rebound: HashSet<String>,
}

impl Source {
    /// The tests inside lines `first..=last`.
    fn within(&self, first: i64, last: i64) -> impl Iterator<Item = &Block> {
        self.blocks.iter().filter(move |b| !b.suite && first <= b.line && b.end_line <= last)
    }
}

pub(crate) fn is_test_file(path: &str) -> bool {
    let Some(lang) = lang::for_path(path) else { return false };
    let (dir, file) = path.rsplit_once('/').unwrap_or(("", path));
    let stem = file.rsplit_once('.').map_or(file, |(stem, _)| stem);
    let in_dir = |names: &[&str]| dir.split('/').any(|part| names.contains(&part));
    match lang.family {
        "rust" => in_dir(&["tests"]) || matches!(stem, "tests" | "test") || stem.ends_with("_test") || stem.ends_with("_tests"),
        "go" => stem.ends_with("_test"),
        "python" => stem.starts_with("test_") || stem.ends_with("_test"),
        "js" => [".test", ".spec", "_test"].iter().any(|end| stem.ends_with(end)) || in_dir(&["__tests__", "test", "tests"]),
        "swift" => in_dir(&["Tests"]) || dir.split('/').any(|part| part.ends_with("Tests")) || stem.ends_with("Tests"),
        "jvm" => dir.split('/').any(|part| part.ends_with("Test") || part == "test") || stem.ends_with("Test") || stem.ends_with("Tests"),
        _ => false,
    }
}

/// Languages whose tests this module recognizes.
pub(crate) fn has_test_forms(family: &str) -> bool {
    matches!(family, "rust" | "go" | "python" | "js" | "swift" | "jvm")
}

fn parse(lang: &lang::Lang, text: &[u8]) -> Option<Tree> {
    let mut parser = Parser::new();
    parser.set_language(&lang.language()).ok()?;
    parser.parse(text, None)
}

fn text_of<'a>(node: Node<'_>, text: &'a [u8]) -> &'a str {
    node.utf8_text(text).unwrap_or("")
}

fn first_line(node: Node<'_>) -> i64 {
    node.start_position().row as i64 + 1
}

fn last_line(node: Node<'_>) -> i64 {
    node.end_position().row as i64 + 1
}

fn scan(path: &str, text: &[u8]) -> Source {
    let mut out = Source::default();
    let Some(lang) = lang::for_path(path) else { return out };
    let Some(tree) = parse(lang, text) else { return out };
    match lang.family {
        "rust" => {
            rust_tests(tree.root_node(), text, &mut out);
            rust_doubts(tree.root_node(), text, &mut out);
        }
        "go" => go_tests(tree.root_node(), text, &mut out),
        "python" => python_tests(tree.root_node(), text, is_test_file(path), &mut out),
        "js" => js_tests(&tree, text, &mut out),
        "swift" | "jvm" if is_test_file(path) => class_tests(lang, text, &mut out),
        _ => {}
    }
    out
}

/// XCTest methods, and functions marked `@Test`: Swift Testing, JUnit, kotlin.test, TestNG.
fn class_tests(lang: &'static lang::Lang, text: &[u8], out: &mut Source) {
    const MARKS: &[&str] = &["@Test", "@ParameterizedTest", "@RepeatedTest", "@TestFactory", "@TestTemplate"];
    let parsed = tsindex::extract(lang, text);
    let source = String::from_utf8_lossy(text);
    let lines: Vec<&str> = source.lines().collect();
    let at = |line: u32| lines.get((line as usize).saturating_sub(1)).copied().unwrap_or("");
    let marked = |line: &str| {
        MARKS.iter().any(|mark| {
            line.match_indices(mark).any(|(i, _)| !line[i + mark.len()..].starts_with(|c: char| c.is_alphanumeric() || c == '_'))
        })
    };
    for (i, def) in parsed.defs.iter().enumerate().filter(|(_, d)| tsindex::is_callable_kind(&d.kind)) {
        let mut annotated = marked(at(def.line));
        for line in
            (1..def.line).rev().map(at).take_while(|l| l.trim_start().starts_with(['@', ')', '/', '*']) || l.trim_end().ends_with(','))
        {
            annotated |= marked(line);
        }
        let holder = def.container.map(|c| &parsed.defs[c]);
        let xctest = lang.family == "swift" && def.name.starts_with("test") && holder.is_some_and(|c| at(c.line).contains("XCTestCase"));
        if !annotated && !xctest {
            if ["setUp", "tearDown"].iter().any(|start| def.name.starts_with(start)) {
                out.unrecognized.insert(i64::from(def.line));
            }
            continue;
        }
        let mut parts: Vec<String> = parsed.container_of(i).map(|c| c.split('.').map(str::to_string).collect()).unwrap_or_default();
        parts.push(def.name.clone());
        out.blocks.push(Block {
            parts,
            line: i64::from(def.line),
            end_line: i64::from(def.end_line),
            body: (0, 0),
            suite: false,
            generated: false,
            unnamed: false,
        });
    }
}

/// How a runner joins a test's name with what holds it.
fn separator(family: &str) -> &'static str {
    match family {
        "js" => " > ",
        "swift" => "/",
        "jvm" => ".",
        _ => "::",
    }
}

fn function(node: Node<'_>, parts: Vec<String>, generated: bool) -> Block {
    let name = node.child_by_field_name("name").unwrap_or(node);
    Block { parts, line: first_line(name), end_line: last_line(node), body: (0, 0), suite: false, generated, unnamed: false }
}

/// Test functions of the file and of its inline modules; libtest collects them nowhere else.
fn rust_tests(root: Node<'_>, text: &[u8], out: &mut Source) {
    let mut todo = vec![(root, Vec::new())];
    while let Some((scope, modules)) = todo.pop() {
        let mut attributes = Vec::new();
        let mut cursor = scope.walk();
        for node in scope.named_children(&mut cursor) {
            match node.kind() {
                "attribute_item" => {
                    let path = node.named_child(0).and_then(|a| a.named_child(0)).map_or("", |p| text_of(p, text));
                    attributes.push(path.rsplit("::").next().unwrap_or(path));
                    continue;
                }
                "line_comment" | "block_comment" => continue,
                "function_item" if attributes.iter().any(|a| matches!(*a, "test" | "rstest" | "test_case")) => {
                    let mut parts: Vec<String> = modules.clone();
                    parts.push(node.child_by_field_name("name").map_or("", |n| text_of(n, text)).to_string());
                    let generated = attributes.iter().any(|a| matches!(*a, "rstest" | "test_case"));
                    out.blocks.push(function(node, parts, generated));
                }
                "mod_item" => {
                    if let (Some(name), Some(body)) = (node.child_by_field_name("name"), node.child_by_field_name("body")) {
                        let mut inner = modules.clone();
                        inner.push(text_of(name, text).to_string());
                        todo.push((body, inner));
                    }
                }
                _ => {}
            }
            attributes.clear();
        }
    }
}

/// One name that a `use` declaration brings into scope.
struct Import<'t> {
    path: String,
    /// `*` for a glob.
    bound: String,
    declaration: Node<'t>,
    conditional: bool,
}

impl Import<'_> {
    fn original(&self) -> &str {
        self.path.rsplit("::").next().unwrap_or(&self.path)
    }
}

fn rust_imports<'t>(declaration: Node<'t>, conditional: bool, text: &[u8], out: &mut Vec<Import<'t>>) {
    let mut todo: Vec<(Node<'t>, String)> =
        declaration.child_by_field_name("argument").map(|argument| (argument, String::new())).into_iter().collect();
    while let Some((node, prefix)) = todo.pop() {
        let below = |node: Option<Node<'_>>| {
            let path: String = node.map_or("", |n| text_of(n, text)).chars().filter(|c| !c.is_whitespace()).collect();
            let path = path.trim_start_matches("::");
            match (prefix.is_empty(), path) {
                (_, "self") if !prefix.is_empty() => prefix.clone(),
                (true, path) => path.to_string(),
                (false, "") => prefix.clone(),
                (false, path) => format!("{prefix}::{path}"),
            }
        };
        let (path, bound) = match node.kind() {
            "scoped_use_list" | "use_list" => {
                let list = if node.kind() == "use_list" { Some(node) } else { node.child_by_field_name("list") };
                let path = if node.kind() == "use_list" { prefix.clone() } else { below(node.child_by_field_name("path")) };
                if let Some(list) = list {
                    let mut cursor = list.walk();
                    todo.extend(list.named_children(&mut cursor).filter(|n| !n.kind().ends_with("_comment")).map(|n| (n, path.clone())));
                }
                continue;
            }
            "use_as_clause" => {
                let alias = node.child_by_field_name("alias").map_or("", |n| text_of(n, text));
                (below(node.child_by_field_name("path")), alias.to_string())
            }
            "use_wildcard" => (below(node.named_child(0)), "*".to_string()),
            _ => {
                let path = below(Some(node));
                let last = path.rsplit("::").next().unwrap_or(&path).to_string();
                (path, last)
            }
        };
        out.push(Import { path, bound, declaration, conditional });
    }
}

/// Macros that evaluate every argument once, or stop the test before that.
const EVALUATES: &[&str] = &[
    "assert",
    "assert_eq",
    "assert_ne",
    "debug_assert",
    "debug_assert_eq",
    "debug_assert_ne",
    "print",
    "println",
    "eprint",
    "eprintln",
    "format",
    "write",
    "writeln",
    "vec",
    "dbg",
    "panic",
    "matches",
];

/// What makes a Rust call or function less than certain although its name resolves.
fn rust_doubts(root: Node<'_>, text: &[u8], out: &mut Source) {
    let mut imports = Vec::new();
    let mut macros = Vec::new();
    let mut own: HashSet<&str> = HashSet::new();
    let mut todo = vec![(root, (false, false))];
    while let Some((scope, mut held)) = todo.pop() {
        let mut chosen = (false, false);
        let mut runner = false;
        let mut cursor = scope.walk();
        for node in scope.named_children(&mut cursor) {
            let (test_only, guarded) = (held.0 || chosen.0, held.1 || chosen.1);
            match node.kind() {
                "inner_attribute_item" => {
                    let (test, other) = crate::test_run::cfg_of(text_of(node, text));
                    held = (held.0 || test, held.1 || other);
                    continue;
                }
                "attribute_item" => {
                    let spelled = text_of(node, text);
                    let (test, other) = crate::test_run::cfg_of(spelled);
                    chosen = (chosen.0 || test, chosen.1 || other);
                    let path = node.named_child(0).and_then(|a| a.named_child(0)).map_or("", |p| text_of(p, text));
                    let says = if path == "cfg_attr" { spelled } else { path };
                    runner |= ["test", "check", "bench"].iter().any(|word| says.contains(word));
                    continue;
                }
                "line_comment" | "block_comment" => continue,
                "use_declaration" => rust_imports(node, guarded, text, &mut imports),
                "macro_definition" => {
                    own.extend(node.child_by_field_name("name").map(|n| text_of(n, text)));
                    macros.push(node);
                }
                "macro_invocation" => macros.push(node),
                "function_item" => {
                    let line = first_line(node.child_by_field_name("name").unwrap_or(node));
                    if guarded {
                        out.guarded.insert(line);
                    }
                    if test_only {
                        out.test_only.insert(line);
                    }
                    if runner {
                        out.unrecognized.insert(line);
                    }
                }
                "shorthand_field_identifier" if scope.kind() == "field_pattern" => {
                    out.rebound.insert(text_of(node, text).to_string());
                }
                _ => {}
            }
            todo.push((node, (test_only, guarded)));
            (chosen, runner) = ((false, false), false);
        }
    }
    for block in &out.blocks {
        out.unrecognized.remove(&block.line);
    }
    for import in &imports {
        if import.conditional {
            out.rebound.insert(import.bound.clone());
        }
    }
    let renamed: Vec<(&str, &str)> =
        imports.iter().filter(|i| i.bound != "*" && i.bound != i.original()).map(|i| (i.bound.as_str(), i.original())).collect();
    for (bound, original) in &renamed {
        if out.rebound.contains(*bound) {
            out.rebound.insert(original.to_string());
        }
    }
    let evaluates = |path: &str| {
        let name = path.rsplit("::").next().unwrap_or(path);
        let std = |path: &str| matches!(path.split("::").next(), Some("std" | "core" | "alloc" | "pretty_assertions"));
        EVALUATES.contains(&name)
            && !own.contains(name)
            && (path == name || std(path))
            && imports.iter().all(|i| i.bound != name || std(&i.path))
    };
    let mut todo: Vec<(Node<'_>, bool)> = macros
        .iter()
        .map(|m| (*m, m.kind() == "macro_invocation" && m.child_by_field_name("macro").is_some_and(|name| evaluates(text_of(name, text)))))
        .collect();
    while let Some((node, evaluated)) = todo.pop() {
        if node.kind() == "identifier" && !evaluated {
            let name = text_of(node, text);
            out.tokens.insert((first_line(node), name.to_string()));
            for (_, original) in renamed.iter().filter(|(bound, _)| *bound == name) {
                out.tokens.insert((first_line(node), original.to_string()));
            }
        }
        for i in 0..node.child_count() {
            let Some(child) = node.child(i) else { continue };
            let inner = child.kind() == "token_tree" && i > 0 && node.child(i - 1).is_some_and(|n| text_of(n, text) == "!");
            let name = if inner && i > 1 { node.child(i - 2).filter(|n| n.kind() == "identifier") } else { None };
            todo.push((child, evaluated && name.is_none_or(|name| evaluates(text_of(name, text)))));
        }
    }
}

fn go_tests(root: Node<'_>, text: &[u8], out: &mut Source) {
    let mut testing = Vec::new();
    let mut cursor = root.walk();
    for node in root.named_children(&mut cursor) {
        match node.kind() {
            "import_declaration" => {
                let mut todo = vec![node];
                while let Some(node) = todo.pop() {
                    if node.kind() == "import_spec" {
                        testing.extend(go_testing_import(node, text));
                    } else {
                        todo.extend(node.named_children(&mut node.walk()));
                    }
                }
            }
            "function_declaration" => {
                if let Some(name) = go_test(node, text, &testing) {
                    out.blocks.push(function(node, vec![name], false));
                } else {
                    go_unrecognized(node, text, out);
                }
            }
            "method_declaration" => go_unrecognized(node, text, out),
            _ => {}
        }
    }
}

/// Fuzz targets, examples, `TestMain`, suite methods and `init`: `go test` or a suite runs them.
fn go_unrecognized(node: Node<'_>, text: &[u8], out: &mut Source) {
    let Some(name) = node.child_by_field_name("name") else { return };
    let spelled = text_of(name, text);
    let runs = |prefix: &str| spelled.strip_prefix(prefix).is_some_and(|rest| !rest.chars().next().is_some_and(char::is_lowercase));
    if spelled == "init" || ["Test", "Fuzz", "Example", "Setup", "SetUp", "TearDown", "Before", "After"].iter().any(|p| runs(p)) {
        out.unrecognized.insert(first_line(name));
    }
}

fn go_testing_import<'a>(node: Node<'_>, text: &'a [u8]) -> Option<&'a str> {
    let path = node.child_by_field_name("path")?.utf8_text(text).ok()?;
    if !matches!(path, "\"testing\"" | "`testing`") {
        return None;
    }
    match node.child_by_field_name("name") {
        Some(name) if name.kind() == "blank_identifier" => None,
        Some(name) => name.utf8_text(text).ok(),
        None => Some("testing"),
    }
}

/// The name of a function `go test` runs: `func TestX(t *testing.T)`.
fn go_test(node: Node<'_>, text: &[u8], testing: &[&str]) -> Option<String> {
    let name = node.child_by_field_name("name")?.utf8_text(text).ok()?;
    let suffix = name.strip_prefix("Test")?;
    if suffix.chars().next().is_some_and(char::is_lowercase)
        || node.child_by_field_name("result").is_some()
        || node.child_by_field_name("type_parameters").is_some()
    {
        return None;
    }
    let list = node.child_by_field_name("parameters")?;
    let mut cursor = list.walk();
    let mut list = list.named_children(&mut cursor).filter(|param| param.kind() != "comment");
    let param = list.next()?;
    if param.kind() != "parameter_declaration"
        || list.next().is_some()
        || param.children_by_field_name("name", &mut param.walk()).count() > 1
    {
        return None;
    }
    let pointer = param.child_by_field_name("type").filter(|t| t.kind() == "pointer_type")?;
    let target = pointer.named_child(0)?;
    let is_t = if target.kind() == "qualified_type" {
        let package = target.child_by_field_name("package")?.utf8_text(text).ok()?;
        text_of(target.child_by_field_name("name")?, text) == "T" && testing.contains(&package)
    } else {
        text_of(target, text) == "T" && testing.contains(&".")
    };
    is_t.then(|| name.to_owned())
}

/// What pytest collects by default (`test*` functions, `Test*` classes, `TestCase` subclasses),
/// and the fixtures of any file.
fn python_tests(root: Node<'_>, text: &[u8], collected: bool, out: &mut Source) {
    let mut todo = vec![(root, Vec::<String>::new())];
    while let Some((scope, classes)) = todo.pop() {
        let mut cursor = scope.walk();
        for node in scope.named_children(&mut cursor) {
            let decorated = node.kind() == "decorated_definition";
            let Some(def) = (if decorated { node.child_by_field_name("definition") } else { Some(node) }) else { continue };
            let Some(name) = def.child_by_field_name("name") else { continue };
            let spelled = text_of(name, text);
            match def.kind() {
                "function_definition" => {
                    let mut names = Vec::new();
                    if let Some(list) = def.child_by_field_name("parameters") {
                        let mut cursor = list.walk();
                        for parameter in list.named_children(&mut cursor) {
                            let name = if parameter.kind() == "identifier" { Some(parameter) } else { parameter.named_child(0) };
                            names.extend(name.map(|n| text_of(n, text).to_string()));
                        }
                    }
                    if !names.is_empty() {
                        out.parameters.push((first_line(name), names));
                    }
                    let mut cursor = node.walk();
                    let fixture = decorated
                        && node.named_children(&mut cursor).any(|d| {
                            let d = text_of(d, text).trim_start_matches('@');
                            let d = d.split('(').next().unwrap_or(d);
                            d == "fixture" || d.ends_with(".fixture")
                        });
                    if fixture {
                        out.fixtures.insert(first_line(name));
                    } else if collected && spelled.starts_with("test") {
                        let mut parts = classes.clone();
                        parts.push(spelled.to_string());
                        out.blocks.push(function(def, parts, false));
                    } else if ["setup", "teardown", "asyncsetup", "asyncteardown", "load_tests", "pytest_"]
                        .iter()
                        .any(|start| spelled.to_ascii_lowercase().starts_with(start))
                    {
                        out.unrecognized.insert(first_line(name));
                    }
                }
                "class_definition" => {
                    let bases = def.child_by_field_name("superclasses").map_or("", |b| text_of(b, text));
                    if let Some(body) = def.child_by_field_name("body")
                        && (spelled.starts_with("Test") || bases.contains("TestCase"))
                    {
                        let mut inner = classes.clone();
                        inner.push(spelled.to_string());
                        todo.push((body, inner));
                    }
                }
                _ => {}
            }
        }
    }
}

fn js_tests(tree: &Tree, text: &[u8], out: &mut Source) {
    let mut active: Vec<usize> = Vec::new();
    let mut cursor = tree.walk();
    loop {
        let node = cursor.node();
        match node.kind() {
            "call_expression" => {
                active.retain(|&i| node.start_byte() < out.blocks[i].body.1);
                if let Some(mut block) = js_block(node, text) {
                    if let Some(&outer) = active.last() {
                        let outer = &out.blocks[outer];
                        block.unnamed |= outer.unnamed;
                        block.parts.splice(0..0, outer.parts.iter().cloned());
                    }
                    active.push(out.blocks.len());
                    out.blocks.push(block);
                }
            }
            "identifier" | "property_identifier" => {
                active.retain(|&i| node.start_byte() < out.blocks[i].body.1);
                let inside = active.iter().rev().copied().find(|&i| out.blocks[i].body.0 <= node.start_byte());
                let direct = inside.is_some_and(|i| js_callback_owns(node, out.blocks[i].body.0));
                out.uses.entry((first_line(node), text_of(node, text).to_owned())).or_default().push((inside, direct));
            }
            _ => {}
        }
        if cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return;
            }
        }
    }
}

fn js_callback_owns(mut node: Node<'_>, callback: usize) -> bool {
    while let Some(parent) = node.parent() {
        if matches!(
            parent.kind(),
            "arrow_function"
                | "function_expression"
                | "function_declaration"
                | "method_definition"
                | "generator_function"
                | "generator_function_declaration"
        ) {
            return parent.start_byte() == callback;
        }
        node = parent;
    }
    false
}

/// `it('title', fn)`, with any modifiers: `it.only`, `test.concurrent`, `describe.each(table)`.
fn js_block(node: Node<'_>, text: &[u8]) -> Option<Block> {
    let mut callee = node.child_by_field_name("function")?;
    let mut generated = false;
    let mut layer = false;
    loop {
        callee = match callee.kind() {
            "member_expression" => {
                // `it.layer(services)("title", (it) => ...)` of Effect holds tests.
                layer |= callee.child_by_field_name("property").is_some_and(|p| text_of(p, text) == "layer");
                generated |= matches!(callee.child_by_field_name("property").map(|p| text_of(p, text)), Some("each" | "for"));
                callee.child_by_field_name("object")?
            }
            "call_expression" => callee.child_by_field_name("function")?,
            _ => break,
        };
    }
    let suite = match text_of(callee, text) {
        "describe" => true,
        "it" | "test" => layer,
        _ => return None,
    };
    let args = node.child_by_field_name("arguments").filter(|a| a.kind() == "arguments")?;
    let title = args.named_child(0)?;
    let mut cursor = args.walk();
    let callback = args.named_children(&mut cursor).skip(1).find(|a| matches!(a.kind(), "function_expression" | "arrow_function"))?;
    let raw = text_of(title, text);
    let literal = matches!(title.kind(), "string" | "template_string");
    let name = if literal { raw.get(1..raw.len().saturating_sub(1)).unwrap_or(raw).to_owned() } else { crate::query::clip(raw, 80) };
    Some(Block {
        parts: vec![name],
        line: first_line(node),
        end_line: last_line(node),
        body: (callback.start_byte(), callback.end_byte()),
        suite,
        generated,
        unnamed: !literal,
    })
}

/// The tests of a file whose tests are calls, not definitions: first line, last line, title.
pub(crate) fn test_spans(path: &str, text: &str) -> Vec<(i64, i64, String)> {
    if lang::for_path(path).is_none_or(|l| l.family != "js") {
        return Vec::new();
    }
    let source = scan(path, text.as_bytes());
    source.blocks.into_iter().filter(|b| !b.suite).map(|b| (b.line, b.end_line, b.parts.last().cloned().unwrap_or_default())).collect()
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum LineClass {
    Code,
    /// A comment or nothing at all.
    Blank,
    /// An attribute or decorator, which belongs to the definition below it.
    Attribute,
}

pub(crate) fn line_classes(path: &str, text: &str) -> Vec<LineClass> {
    let lines: Vec<&str> = text.lines().collect();
    let mut out: Vec<LineClass> = lines.iter().map(|l| if l.trim().is_empty() { LineClass::Blank } else { LineClass::Code }).collect();
    let Some(tree) = lang::for_path(path).and_then(|l| parse(l, text.as_bytes())) else { return out };
    let mut cursor = tree.walk();
    loop {
        let node = cursor.node();
        let class = match node.kind() {
            "attribute_item" | "decorator" => Some(LineClass::Attribute),
            // `//go:build` and `//go:embed` change what the compiler reads.
            kind if kind.contains("comment") && !text_of(node, text.as_bytes()).starts_with("//go:") => Some(LineClass::Blank),
            _ => None,
        };
        if let Some(class) = class {
            let (start, end) = (node.start_position(), node.end_position());
            let last = if end.column == 0 { end.row } else { end.row + 1 };
            let alone = lines.get(start.row).is_some_and(|l| l.get(..start.column).is_none_or(|s| s.trim().is_empty()))
                && (end.column == 0 || lines.get(end.row).is_some_and(|l| l.get(end.column..).is_none_or(|s| s.trim().is_empty())));
            if alone {
                out[start.row..last.min(lines.len())].fill(class);
            }
        }
        if class.is_none() && cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return out;
            }
        }
    }
}

#[derive(Debug, Clone)]
struct Definition {
    /// None for a definition of the old text.
    id: Option<i64>,
    name: String,
    line: i64,
    end_line: i64,
    module: bool,
}

/// The innermost definitions that hold `line`; several when they share the line.
fn innermost(defs: &[Definition], line: i64) -> Vec<&Definition> {
    let holds: Vec<&Definition> = defs.iter().filter(|d| d.line <= line && line <= d.end_line).collect();
    let inside = |a: &Definition, b: &Definition| {
        b.line <= a.line
            && a.end_line <= b.end_line
            && (a.end_line - a.line < b.end_line - b.line || a.name.starts_with(&format!("{}.", b.name)))
    };
    holds.iter().filter(|d| !holds.iter().any(|other| !std::ptr::eq(*other, **d) && inside(other, d))).copied().collect()
}

/// What a path rests on besides proven calls: bit 0 for any guess, and 2 for each call matched by
/// its name alone. Such guesses multiply along a path, so a third one ends it.
type Doubt = u8;
const PROVEN: Doubt = 0;
/// The target is known by more than its name (its path, its trait, a value passed on), but no
/// proof shows that it runs.
const LINKED: Doubt = 1;
const BY_NAME: Doubt = 3;
const DOUBT_MAX: Doubt = 5;
/// A method matched by a name of one word (`create`, `find`), which other types often share: enough to list
/// a test that makes the call, and not to follow it further.
const BY_COMMON_NAME: Doubt = 7;

fn through(path: Doubt, hop: Doubt) -> Doubt {
    ((path & !1) + (hop & !1)) | ((path | hop) & 1)
}

/// One use of a definition: who calls it, and how sure that is.
struct Hop {
    /// 0 for a use at the top of a file.
    caller: i64,
    path: String,
    line: i64,
    name: String,
    doubt: Doubt,
}

/// The library target of a Cargo package.
struct Library {
    dir: String,
    root: PathBuf,
    /// As other crates spell it.
    name: String,
    /// Its files with their module paths; empty when its name is ambiguous.
    files: HashMap<PathBuf, ModuleFile>,
    /// Files that a test target of the package compiles on every platform.
    compiled: HashSet<PathBuf>,
    /// Files that a `cfg` can leave out of a target.
    conditional: HashSet<PathBuf>,
}

impl Library {
    /// `demo::math` for `src/math.rs`, when only one file has that path.
    fn module_path(&self, file: &Path) -> Option<String> {
        let ModuleFile { modules, conditional, test_only } = self.files.get(file)?;
        let once = self.files.values().filter(|m| m.modules == *modules).count() == 1;
        (once && !conditional && !test_only).then(|| std::iter::once(&self.name).chain(modules).cloned().collect::<Vec<_>>().join("::"))
    }
}

fn package_dir<'p>(root: &Path, path: &'p str) -> Option<&'p str> {
    let mut dir = parent_dir(path);
    loop {
        if root.join(dir).join("Cargo.toml").is_file() {
            return Some(dir);
        }
        if dir.is_empty() {
            return None;
        }
        dir = parent_dir(dir);
    }
}

/// Whether a Rust file uses `name` only in calls and in the one import that brings it into scope for
/// all of them, so that no local binding hides it.
fn only_called(text: &[u8], name: &str) -> bool {
    let Some(tree) = lang::by_name("rust").and_then(|l| parse(l, text)) else { return false };
    let (mut imports, mut calls) = (Vec::new(), Vec::new());
    let mut cursor = tree.walk();
    loop {
        let node = cursor.node();
        let import = node.kind() == "use_declaration";
        if import {
            rust_imports(node, false, text, &mut imports);
        }
        if node.kind() == "shorthand_field_identifier" && text_of(node, text) == name {
            return false;
        }
        if node.kind() == "identifier" && text_of(node, text) == name {
            let Some(parent) = node.parent() else { return false };
            let called = match parent.kind() {
                "call_expression" => parent.child_by_field_name("function") == Some(node),
                "scoped_identifier" => true,
                // Inside a macro call: `assert_eq!(add(1, 2), 3)`.
                "token_tree" => node.next_sibling().is_some_and(|next| next.kind() == "token_tree" && text_of(next, text).starts_with('(')),
                _ => false,
            };
            if !called {
                return false;
            }
            if parent.kind() != "scoped_identifier" {
                calls.push(node);
            }
        }
        if !import && cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return imported_once(&imports, &calls, name);
            }
        }
    }
}

/// One plain import of `name`, in a scope that holds every call, with no glob in a nearer block.
fn imported_once(imports: &[Import<'_>], calls: &[Node<'_>], name: &str) -> bool {
    let mut named = imports.iter().filter(|i| i.bound == name || i.original() == name);
    let (Some(import), None) = (named.next(), named.next()) else { return false };
    let Some(scope) = import.declaration.parent() else { return false };
    let module = |mut node: Node<'_>| {
        while let Some(parent) = node.parent() {
            node = parent;
            if node.kind() == "mod_item" {
                break;
            }
        }
        node.id()
    };
    let home = module(import.declaration);
    import.bound == name
        && import.original() == name
        && imports.iter().all(|i| i.bound != "*" || i.declaration.parent().is_some_and(|p| p.kind() != "block"))
        && calls.iter().all(|call| scope.start_byte() <= call.start_byte() && call.end_byte() <= scope.end_byte() && module(*call) == home)
}

/// The files Cargo starts a test target of this package from.
fn test_roots(root: &Path, manifest: &toml::Table, library: &Path) -> Vec<PathBuf> {
    let off = |target: &toml::Table| {
        ["test", "harness"].iter().any(|key| target.get(*key).and_then(toml::Value::as_bool) == Some(false))
            || target.get("required-features").and_then(toml::Value::as_array).is_some_and(|f| !f.is_empty())
    };
    let auto = |key: &str| manifest.get("package").and_then(|p| p.get(key)).and_then(toml::Value::as_bool) != Some(false);
    let mut roots: BTreeMap<PathBuf, bool> = BTreeMap::new();
    let lib_off = manifest.get("lib").and_then(toml::Value::as_table).is_some_and(off);
    roots.insert(library.to_path_buf(), !lib_off);
    let mut found = Vec::new();
    for (dir, wanted) in [("tests", auto("autotests")), ("src/bin", auto("autobins"))] {
        for entry in std::fs::read_dir(root.join(dir)).into_iter().flatten().flatten().filter(|_| wanted) {
            let path = entry.path();
            found.push(if path.is_dir() { path.join("main.rs") } else { path });
        }
    }
    if auto("autobins") {
        found.push(root.join("src/main.rs"));
    }
    roots.extend(found.into_iter().filter(|p| p.extension().is_some_and(|e| e == "rs") && p.is_file()).map(|p| (p, true)));
    for (kind, dir) in [("test", "tests"), ("bin", "src/bin")] {
        for target in manifest.get(kind).and_then(toml::Value::as_array).into_iter().flatten().filter_map(toml::Value::as_table) {
            let text = |key: &str| target.get(key).and_then(toml::Value::as_str);
            let paths = match (text("path"), text("name")) {
                (Some(path), _) => vec![root.join(path)],
                (None, Some(name)) => vec![root.join(dir).join(format!("{name}.rs")), root.join(dir).join(name).join("main.rs")],
                _ => continue,
            };
            roots.extend(paths.into_iter().filter(|p| p.is_file()).map(|p| (p, !off(target))));
        }
    }
    roots.into_iter().filter(|(_, on)| *on).map(|(path, _)| path).collect()
}

/// Whether a doc comment of this Rust file has a doc test that names one of `names`.
fn doc_test_names(text: &str, names: &BTreeSet<String>) -> bool {
    let mut block = false;
    let mut fence: Option<bool> = None;
    for line in text.lines() {
        let line = line.trim_start();
        let doc = if block {
            block = !line.contains("*/");
            Some(line.strip_prefix('*').unwrap_or(line))
        } else if let Some(rest) = line.strip_prefix("/**").or_else(|| line.strip_prefix("/*!")) {
            block = !rest.contains("*/");
            fence = None;
            Some(rest)
        } else {
            line.strip_prefix("///").or_else(|| line.strip_prefix("//!"))
        };
        let Some(doc) = doc else {
            // A file pulled in as documentation is not read here.
            if line.starts_with("#") && line.contains("doc") && line.contains("include_str!") {
                return true;
            }
            fence = None;
            continue;
        };
        let code = doc.trim_start();
        if let Some(info) = code.strip_prefix("```").or_else(|| code.strip_prefix("~~~")) {
            let runs = info.split([',', ' ']).map(str::trim).all(|word| {
                matches!(word, "" | "rust" | "should_panic" | "test_harness" | "standalone_crate") || word.starts_with("edition")
            });
            fence = if fence.is_some() { None } else { Some(runs) };
            continue;
        }
        let indented = fence.is_none() && (doc.starts_with("     ") || doc.starts_with('\t'));
        if (fence == Some(true) || indented) && doc.split(|c: char| !c.is_alphanumeric() && c != '_').any(|word| names.contains(word)) {
            return true;
        }
    }
    false
}

/// Path, line and name.
type TestKey = (String, i64, String);

struct Walk<'a> {
    c: &'a Connection,
    p: &'a Project,
    caps: Caps,
    proofs: tscode::CallProofFreshness<'a>,
    python_current: Option<bool>,
    symbols: HashMap<i64, Option<Rc<tscode::TSym>>>,
    collected: HashMap<i64, bool>,
    sources: HashMap<String, Rc<Source>>,
    hops: HashMap<i64, Rc<Vec<Hop>>>,
    /// Rust trait methods, with the methods that implement them.
    trait_methods: HashMap<i64, HashSet<i64>>,
    libraries: HashMap<String, Option<Rc<Library>>>,
    tests: BTreeMap<TestKey, Test>,
    /// By changed definition: the tests that reach it, with the distance and whether it is certain.
    links: BTreeMap<(String, String), BTreeMap<TestKey, (bool, usize)>>,
    /// The changed definition the walk starts from.
    from: (String, String),
    /// Files outside every definition of which a line changed, or that no test reaches by a call.
    changed: BTreeSet<String>,
    history: History,
    /// By test file: the changed file it changed with most often.
    habits: BTreeMap<String, Pair>,
    doubts: BTreeSet<String>,
    test_files: Option<Rc<Vec<String>>>,
    uncovered: BTreeSet<Uncovered>,
    notes: BTreeSet<String>,
    visited: BTreeSet<i64>,
    fixtures: BTreeSet<String>,
    unrecognized: BTreeSet<String>,
    unknown_languages: BTreeSet<&'static str>,
    weak: usize,
    unfollowed: BTreeSet<(String, i64, String)>,
    on_import: usize,
    steps: usize,
    bytes: u64,
    stale: bool,
}

impl<'a> Walk<'a> {
    fn new(c: &'a Connection, p: &'a Project, caps: Caps) -> Self {
        Walk {
            history: History::default(),
            habits: BTreeMap::new(),
            c,
            p,
            caps,
            proofs: tscode::CallProofFreshness::new(c, &p.root),
            python_current: None,
            symbols: HashMap::new(),
            collected: HashMap::new(),
            sources: HashMap::new(),
            hops: HashMap::new(),
            trait_methods: HashMap::new(),
            libraries: HashMap::new(),
            tests: BTreeMap::new(),
            links: BTreeMap::new(),
            from: Default::default(),
            changed: BTreeSet::new(),
            doubts: BTreeSet::new(),
            test_files: None,
            uncovered: BTreeSet::new(),
            notes: BTreeSet::new(),
            visited: BTreeSet::new(),
            fixtures: BTreeSet::new(),
            unrecognized: BTreeSet::new(),
            unknown_languages: BTreeSet::new(),
            weak: 0,
            unfollowed: BTreeSet::new(),
            on_import: 0,
            steps: 0,
            bytes: 0,
            stale: false,
        }
    }

    fn symbol(&mut self, id: i64) -> Option<Rc<tscode::TSym>> {
        let c = self.c;
        self.symbols.entry(id).or_insert_with(|| tscode::by_id(c, id).map(Rc::new)).clone()
    }

    fn source(&mut self, path: &str) -> Rc<Source> {
        if let Some(source) = self.sources.get(path) {
            return source.clone();
        }
        let mut source = Source::default();
        let family = lang::for_path(path).map_or("", |l| l.family);
        let relevant = matches!(family, "rust" | "python") || is_test_file(path) && has_test_forms(family);
        let file = self.p.root.join(path);
        if relevant
            && !crate::tiers::is_denied_path(path)
            && let Ok(meta) = file.symlink_metadata()
            && meta.is_file()
            && meta.len() <= tsindex::MAX_FILE
        {
            if self.bytes + meta.len() > self.caps.bytes {
                self.notes.insert(format!(
                    "Stopped recognizing tests after reading {} MB of source; tests in the other files are missing.",
                    self.caps.bytes >> 20
                ));
                self.doubts.insert("the search stopped at its size limit".into());
            } else if let Some(text) = crate::guard::read_text(&self.p.root, path, tsindex::MAX_FILE as usize, false) {
                self.bytes += meta.len();
                source = scan(path, text.as_bytes());
            }
        }
        let source = Rc::new(source);
        self.sources.insert(path.to_owned(), source.clone());
        source
    }

    fn record(&mut self, path: &str, block: &Block, certain: bool, reaches: Option<&str>, via: Vec<Step>) {
        let certainty = if certain { Certainty::Certain } else { Certainty::Guessed };
        let name = block.parts.join(separator(lang::for_path(path).map_or("", |l| l.family)));
        let key = (path.to_owned(), block.line, name.clone());
        let distance = via.len();
        if reaches.is_some() {
            let link = self.links.entry(self.from.clone()).or_default().entry(key.clone()).or_insert((certain, distance));
            if (certain, std::cmp::Reverse(distance)) > (link.0, std::cmp::Reverse(link.1)) {
                *link = (certain, distance);
            }
        }
        let test = self.tests.entry(key).or_insert_with(|| Test {
            name,
            path: path.to_owned(),
            line: block.line,
            runner: None,
            certainty,
            history: None,
            reaches: Vec::new(),
            distance,
            via: via.clone(),
            parts: block.parts.clone(),
            generated: block.generated,
            unnamed: block.unnamed,
        });
        if (certainty, std::cmp::Reverse(distance)) > (test.certainty, std::cmp::Reverse(test.distance)) {
            (test.certainty, test.distance, test.via) = (certainty, distance, via);
        }
        if let Some(root) = reaches
            && !test.reaches.iter().any(|r| r == root)
        {
            test.reaches.push(root.to_owned());
            test.reaches.sort();
        }
    }

    fn hops(&mut self, sym: &tscode::TSym) -> Result<Rc<Vec<Hop>>> {
        if let Some(hops) = self.hops.get(&sym.id) {
            return Ok(hops.clone());
        }
        let mut hops = Vec::new();
        let mut q = self.c.prepare_cached(
            "SELECT src, path, line, name, kind, amb, recv, via, rtype FROM ts_ref
             WHERE dst = ?1 AND dst != 0 AND project_id = ?2 AND kind != 'import' ORDER BY path, line, name, src",
        )?;
        let rows = q
            .query_map(params![sym.id, self.p.id], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, i64>(5)?,
                    r.get::<_, bool>(6)?,
                    r.get::<_, Option<String>>(7)?,
                    r.get::<_, Option<String>>(8)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let compiled = self.always_compiled(sym);
        let target_stale = !rows.is_empty() && self.proofs.file_stale(self.p.id, &sym.path);
        for (caller, path, line, name, kind, indexed, recv, via, rtype) in rows {
            if caller == sym.id {
                continue;
            }
            // Only a call is proven to run its target; a function passed as a value may never run.
            let mut amb = if kind == "call" {
                self.proofs.ambiguity(&path, self.p.id, sym.id, via.as_deref(), rtype.as_deref(), indexed)
            } else {
                indexed.max(1)
            };
            if tscode::is_weak(amb, recv, via.as_deref(), sym.parent.as_deref()) {
                self.weak += 1;
                continue;
            }
            let stale = target_stale | self.proofs.file_stale(self.p.id, &path);
            self.stale |= stale;
            if amb <= 0 && path.ends_with(".py") {
                let current = *self.python_current.get_or_insert_with(|| crate::account::python_proof_current(self.c, self.p));
                amb = if current { amb } else { 1 };
            }
            let runs = compiled
                && (!path.ends_with(".rs") || {
                    let source = self.source(&path);
                    !source.rebound.contains(&name) && !source.tokens.contains(&(line, name.clone()))
                });
            let doubt = if amb <= 0 && !stale && runs {
                PROVEN
            } else if indexed <= 0 || via.as_deref().is_some_and(|v| names_place(v, sym)) {
                LINKED
            } else if !recv || crate::search::ident_parts(&name).len() > 1 {
                BY_NAME
            } else {
                BY_COMMON_NAME
            };
            hops.push(Hop { caller, path, line, name, doubt });
        }
        // A call to the interface or base method this one implements may run it.
        let dispatch = tscode::dispatch(self.c, self.p, sym)?;
        if let Some(note) = dispatch.capped {
            self.notes.insert(note);
        }
        hops.extend(dispatch.up.into_iter().map(|m| Hop { caller: m.id, path: m.path, line: 0, name: m.name, doubt: LINKED }));
        if sym.path.ends_with(".rs") {
            hops.extend(self.rust_trait_hops(sym)?);
            hops.extend(self.rust_path_hops(sym)?);
        }
        let hops = Rc::new(hops);
        self.hops.insert(sym.id, hops.clone());
        Ok(hops)
    }

    /// False for a Rust definition that a `cfg` on it, on something around it or on its file can remove.
    fn always_compiled(&mut self, sym: &tscode::TSym) -> bool {
        if !sym.path.ends_with(".rs") {
            return true;
        }
        let file = self.p.root.join(&sym.path);
        !self.source(&sym.path).guarded.contains(&sym.line) && self.library(&sym.path).is_none_or(|l| !l.conditional.contains(&file))
    }

    /// Whether the runner is sure to build and collect a test: a Rust one needs a Cargo target.
    fn collected(&mut self, sym: &tscode::TSym) -> bool {
        if !sym.path.ends_with(".rs") {
            return true;
        }
        if let Some(&known) = self.collected.get(&sym.id) {
            return known;
        }
        let file = self.p.root.join(&sym.path);
        let collected = self.always_compiled(sym)
            && (package_dir(&self.p.root, &sym.path).is_none() || self.library(&sym.path).is_some_and(|l| l.compiled.contains(&file)));
        self.collected.insert(sym.id, collected);
        collected
    }

    /// The trait methods `sym` implements: a call to one may run it.
    fn rust_trait_hops(&mut self, sym: &tscode::TSym) -> Result<Vec<Hop>> {
        if sym.kind != "method" {
            return Ok(Vec::new());
        }
        let mut q = self.c.prepare_cached(
            "SELECT m.id FROM node m INDEXED BY node_sym_name JOIN node t ON t.id = json_extract(m.meta,'$.pid')
             WHERE m.project_id = ?1 AND m.kind = 'symbol' AND m.source = 'treesitter' AND m.name = ?2 COLLATE NOCASE
               AND m.path LIKE '%.rs' AND json_extract(t.meta,'$.k') = 'interface' ORDER BY m.path, m.line",
        )?;
        let declared = q.query_map(params![self.p.id, sym.name], |r| r.get(0))?.collect::<rusqlite::Result<Vec<i64>>>()?;
        let mut hops = Vec::new();
        for id in declared.into_iter().filter(|&id| id != sym.id) {
            let Some(method) = tscode::by_id(self.c, id) else { continue };
            let implements = match self.trait_methods.entry(id) {
                Entry::Occupied(known) => known.into_mut(),
                Entry::Vacant(new) => new.insert(tscode::dispatch(self.c, self.p, &method)?.down.iter().map(|m| m.id).collect()),
            };
            if implements.contains(&sym.id) {
                hops.push(Hop { caller: id, path: method.path, line: 0, name: method.name, doubt: LINKED });
            }
        }
        Ok(hops)
    }

    /// Calls the index leaves unresolved because they name their target through its crate, as
    /// integration tests do: `demo::math::add()`, or `add()` after `use demo::math::add`.
    fn rust_path_hops(&mut self, sym: &tscode::TSym) -> Result<Vec<Hop>> {
        let mut q = self.c.prepare_cached(
            "SELECT src, path, line, name, via FROM ts_ref
             WHERE project_id = ?1 AND name = ?2 AND dst = 0 AND kind = 'call' AND via IS NOT NULL ORDER BY path, line, src",
        )?;
        let rows = q
            .query_map(params![self.p.id, sym.name], |r| {
                let hop = Hop { caller: r.get(0)?, path: r.get(1)?, line: r.get(2)?, name: r.get(3)?, doubt: LINKED };
                Ok((hop, r.get::<_, String>(4)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if !rows.iter().any(|(hop, _)| hop.path.ends_with(".rs")) {
            return Ok(Vec::new());
        }
        let library = self.library(&sym.path);
        let place = match place_of(sym) {
            "lib" | "main" => library.as_ref().map(|l| l.name.clone()),
            place => Some(place.to_string()),
        };
        // The one path other crates know a free function of this file by.
        let public = library.as_ref().and_then(|l| l.module_path(&self.p.root.join(&sym.path)));
        let alone = sym.kind == "function"
            && sym.parent.as_deref().is_none_or(str::is_empty)
            && self.definitions(&sym.path)?.iter().filter(|d| d.name == sym.name).count() == 1
            && !self.proofs.file_stale(self.p.id, &sym.path)
            && {
                let source = self.source(&sym.path);
                !source.guarded.contains(&sym.line) && !source.test_only.contains(&sym.line)
            };
        let mut hops = Vec::new();
        for (mut hop, via) in rows {
            let imported = via.strip_prefix("use:");
            let path = imported.unwrap_or(&via);
            if !hop.path.ends_with(".rs") || hop.caller == sym.id || path.rsplit("::").next() != place.as_deref() {
                continue;
            }
            if alone
                && public.as_deref() == Some(path)
                && library.as_ref().is_some_and(|l| package_dir(&self.p.root, &hop.path) == Some(l.dir.as_str()))
                && !self.proofs.file_stale(self.p.id, &hop.path)
                && !self.source(&hop.path).rebound.contains(&hop.name)
                && !self.source(&hop.path).tokens.contains(&(hop.line, hop.name.clone()))
                && (imported.is_none()
                    || crate::guard::read_text(&self.p.root, &hop.path, tsindex::MAX_FILE as usize, false)
                        .is_some_and(|text| only_called(text.as_bytes(), &hop.name)))
            {
                hop.doubt = PROVEN;
            }
            hops.push(hop);
        }
        Ok(hops)
    }

    /// The library of the Cargo package that holds `path`.
    fn library(&mut self, path: &str) -> Option<Rc<Library>> {
        let dir = package_dir(&self.p.root, path)?.to_string();
        if let Some(library) = self.libraries.get(&dir) {
            return library.clone();
        }
        let library = self.read_library(&dir).map(Rc::new);
        self.libraries.insert(dir, library.clone());
        library
    }

    fn read_library(&self, dir: &str) -> Option<Library> {
        let root = self.p.root.join(dir);
        let manifest: toml::Table = crate::test_run::read(&self.p.root, Path::new(dir).join("Cargo.toml").to_str()?)?.parse().ok()?;
        let field = |section: &str, key: &str| manifest.get(section)?.get(key)?.as_str();
        let name = field("lib", "name").or_else(|| field("package", "name"))?.replace('-', "_");
        let file = root.join(field("lib", "path").unwrap_or("src/lib.rs"));
        // A dependency or a module of the same name could be what a path means.
        let same_name = ["dependencies", "dev-dependencies"]
            .iter()
            .filter_map(|section| manifest.get(*section)?.as_table())
            .any(|deps| deps.keys().any(|dep| dep.replace('-', "_") == name))
            || self
                .c
                .query_row(
                    "SELECT 1 FROM node WHERE project_id = ?1 AND kind = 'symbol' AND source = 'treesitter' AND name = ?2 COLLATE NOCASE
                     AND json_extract(meta,'$.k') = 'module' LIMIT 1",
                    params![self.p.id, name],
                    |_| Ok(()),
                )
                .is_ok();
        let (mut compiled, mut conditional) = (HashSet::new(), HashSet::new());
        for start in test_roots(&root, &manifest, &file) {
            for (file, module) in module_files(&self.p.root, &start) {
                if module.conditional {
                    conditional.insert(file)
                } else {
                    compiled.insert(file)
                };
            }
        }
        let files = if same_name { HashMap::new() } else { module_files(&self.p.root, &file) };
        conditional.extend(files.iter().filter(|(_, module)| module.conditional).map(|(file, _)| file.clone()));
        Some(Library { dir: dir.to_string(), root: file, name, files, compiled, conditional })
    }

    /// The Python test files at or below `dir`.
    fn python_tests_below(&mut self, dir: &str) -> Result<Vec<String>> {
        let files = match &self.test_files {
            Some(files) => files.clone(),
            None => {
                let mut q = self.c.prepare("SELECT path FROM ts_file WHERE project_id = ?1 AND lang = 'python' ORDER BY path")?;
                let paths = q.query_map([self.p.id], |r| r.get(0))?.collect::<rusqlite::Result<Vec<String>>>()?;
                let files = Rc::new(paths.into_iter().filter(|p| is_test_file(p) || p.ends_with("conftest.py")).collect::<Vec<_>>());
                self.test_files = Some(files.clone());
                files
            }
        };
        let below = |path: &String| dir.is_empty() || path.strip_prefix(dir).is_some_and(|rest| rest.starts_with('/'));
        Ok(files.iter().filter(|path| below(path)).cloned().collect())
    }

    /// The tests and fixtures that take the pytest fixture `sym` as a parameter.
    fn fixture_hops(&mut self, sym: &tscode::TSym) -> Result<Vec<Hop>> {
        let shared = sym.path.ends_with("conftest.py");
        // A fixture outside a test file and `conftest.py` comes in through an import or a plugin.
        let files = if shared {
            self.python_tests_below(parent_dir(&sym.path))?
        } else if is_test_file(&sym.path) {
            vec![sym.path.clone()]
        } else {
            self.python_tests_below("")?
        };
        let mut hops = Vec::new();
        for path in files {
            let source = self.source(&path);
            let lines: Vec<i64> = source.parameters.iter().filter(|(_, names)| names.contains(&sym.name)).map(|(line, _)| *line).collect();
            if lines.is_empty() {
                continue;
            }
            for def in self.definitions(&path)? {
                if let Some(id) = def.id.filter(|id| *id != sym.id && lines.contains(&def.line)) {
                    hops.push(Hop { caller: id, path: path.clone(), line: def.line, name: sym.name.clone(), doubt: LINKED });
                }
            }
        }
        Ok(hops)
    }

    /// Record every test that reaches one changed definition from `starts`. False when a cap stopped it.
    fn reach(&mut self, starts: &[(i64, Doubt)], root: &str) -> Result<(bool, bool)> {
        struct Seen {
            doubt: Doubt,
            distance: usize,
            /// The call to the next definition on the way to the change.
            next: Option<(i64, Step)>,
        }
        fn way(seen: &HashMap<i64, Seen>, mut id: i64) -> Vec<Step> {
            let mut out = Vec::new();
            while let Some((next, step)) = seen.get(&id).and_then(|s| s.next.as_ref()) {
                out.push(step.clone());
                id = *next;
            }
            out
        }
        let mut best: HashMap<i64, Seen> = HashMap::new();
        let mut todo = VecDeque::new();
        for &(id, doubt) in starts {
            if best.get(&id).is_none_or(|known| doubt < known.doubt) {
                best.insert(id, Seen { doubt, distance: 0, next: None });
                todo.push_back((id, doubt));
            }
        }
        let mut found = false;
        while let Some((id, doubt)) = todo.pop_front() {
            if best[&id].doubt < doubt {
                continue;
            }
            if self.steps >= self.caps.steps {
                self.notes.insert(format!("Stopped after following {} callers; tests further away are missing.", self.caps.steps));
                self.doubts.insert(format!("the search stopped after {} callers", self.caps.steps));
                return Ok((found, false));
            }
            self.steps += 1;
            self.visited.insert(id);
            let distance = best[&id].distance;
            let Some(sym) = self.symbol(id) else { continue };
            let source = self.source(&sym.path);
            if let Some(block) = source.blocks.iter().find(|b| b.line == sym.line && b.parts.last() == Some(&sym.name)) {
                let certain = doubt == PROVEN && self.collected(&sym);
                self.record(&sym.path, block, certain, Some(root), way(&best, id));
                found = true;
            } else if source.unrecognized.contains(&sym.line) {
                self.unrecognized.insert(sym.name.clone());
            }
            let mut fixture = Vec::new();
            if source.fixtures.contains(&sym.line) {
                fixture = self.fixture_hops(&sym)?;
                if fixture.is_empty() {
                    self.fixtures.insert(sym.name.clone());
                }
            }
            for hop in self.hops(&sym)?.iter().chain(&fixture) {
                let doubt = through(doubt, hop.doubt);
                if doubt > DOUBT_MAX && !(hop.doubt == BY_COMMON_NAME && doubt == BY_COMMON_NAME && self.is_test(hop.caller)) {
                    self.unfollowed.insert((hop.path.clone(), hop.line, hop.name.clone()));
                    continue;
                }
                // Dispatch has no call of its own: the step names the implementation.
                let (path, line) = if hop.line > 0 { (&hop.path, hop.line) } else { (&sym.path, sym.line) };
                let step = Step { name: sym.qname(), path: path.clone(), line };
                if hop.caller == 0 || is_test_file(&hop.path) && lang::for_path(&hop.path).is_some_and(|l| l.family == "js") {
                    let via: Vec<Step> = std::iter::once(step.clone()).chain(way(&best, id)).collect();
                    found |= self.top_use(hop, doubt == PROVEN, root, via);
                }
                let nearer = |known: &Seen| doubt < known.doubt || doubt == known.doubt && distance + 1 < known.distance;
                if hop.caller != 0 && best.get(&hop.caller).is_none_or(nearer) {
                    best.insert(hop.caller, Seen { doubt, distance: distance + 1, next: Some((id, step)) });
                    todo.push_back((hop.caller, doubt));
                }
            }
        }
        Ok((found, true))
    }

    /// Whether symbol `id` is a test. 0 stands for the top of a file, where JS tests are.
    fn is_test(&mut self, id: i64) -> bool {
        let Some(sym) = self.symbol(id) else { return id == 0 };
        self.source(&sym.path).blocks.iter().any(|b| b.line == sym.line && b.parts.last() == Some(&sym.name))
    }

    /// A use outside every indexed function: in a JS test callback, or in code that runs on import.
    fn top_use(&mut self, hop: &Hop, certain: bool, root: &str, via: Vec<Step>) -> bool {
        let source = self.source(&hop.path);
        let js = lang::for_path(&hop.path).is_some_and(|l| l.family == "js");
        let everywhere = [(None, false)];
        let uses = match source.uses.get(&(hop.line, hop.name.clone())) {
            Some(uses) => &uses[..],
            None if hop.caller == 0 => &everywhere,
            None => return false,
        };
        let caller = (hop.caller != 0).then(|| self.symbol(hop.caller)).flatten();
        let mut found = false;
        for &(block, direct) in uses {
            let block = block.map(|i| &source.blocks[i]);
            // A named function inside the block counts through its own callers.
            if caller.as_ref().is_some_and(|c| block.is_none_or(|b| b.line <= c.line && c.end_line <= b.end_line)) {
                continue;
            }
            match block {
                Some(block) if !block.suite => {
                    self.record(&hop.path, block, certain && direct && uses.len() == 1, Some(root), via.clone());
                    found = true;
                }
                _ => {
                    let (first, last) = block.map_or((1, i64::MAX), |b| (b.line, b.end_line));
                    let mut any = false;
                    if js || is_test_file(&hop.path) {
                        for block in source.within(first, last) {
                            self.record(&hop.path, block, false, Some(root), via.clone());
                            any = true;
                        }
                    }
                    self.on_import += usize::from(!any);
                    found |= any;
                }
            }
        }
        found
    }

    fn changed_test(&mut self, path: &str, block: &Block) {
        let title = block.parts.last().map_or("", String::as_str);
        self.from = (path.to_string(), title.to_string());
        self.record(path, block, true, Some(title), Vec::new());
    }

    fn miss(&mut self, path: Option<&str>, name: Option<&str>, reason: Reason) {
        self.uncovered.insert(Uncovered { path: path.map(Into::into), name: name.map(Into::into), reason });
    }

    /// Walk from one changed definition, and say so when no test reaches it.
    fn root(&mut self, id: i64, certain: bool) -> Result<()> {
        let Some(sym) = tscode::by_id(self.c, id) else { return Ok(()) };
        let mut starts = vec![(id, if certain { PROVEN } else { LINKED })];
        if !tsindex::is_callable_kind(&sym.kind) {
            // A test that runs a type's method may depend on any part of the type.
            let mut q = self.c.prepare_cached(
                "SELECT id FROM node WHERE project_id = ?1 AND path = ?2 AND kind = 'symbol' AND source = 'treesitter'
                 AND json_extract(meta,'$.parent') = ?3 AND json_extract(meta,'$.k') IN ('function','method','constructor') ORDER BY line",
            )?;
            for method in q.query_map(params![self.p.id, sym.path, sym.qname()], |r| r.get(0))? {
                starts.push((method?, LINKED));
            }
        }
        let name = sym.qname();
        self.from = (sym.path.clone(), name.clone());
        let (found, finished) = self.reach(&starts, &name)?;
        if !found {
            if let Some(l) = lang::for_path(&sym.path).filter(|l| !has_test_forms(l.family)) {
                self.unknown_languages.insert(l.name);
            }
            self.miss(Some(&sym.path), Some(&name), if finished { Reason::NoTest } else { Reason::Unresolved });
            self.changed.insert(sym.path.clone());
        }
        Ok(())
    }

    fn definitions(&self, path: &str) -> Result<Vec<Definition>> {
        let mut q = self.c.prepare_cached(
            "SELECT id, name, json_extract(meta,'$.parent'), line, end_line, json_extract(meta,'$.k') FROM node
             WHERE project_id = ?1 AND kind = 'symbol' AND source = 'treesitter' AND path = ?2
               AND (json_extract(meta,'$.k') != 'field' OR COALESCE(json_extract(meta,'$.f'),0)) ORDER BY line, id",
        )?;
        let rows = q.query_map(params![self.p.id, path], |r| {
            let (name, parent, line): (String, Option<String>, i64) = (r.get(1)?, r.get(2)?, r.get(3)?);
            Ok(Definition {
                id: Some(r.get(0)?),
                name: parent.filter(|p| !p.is_empty()).map_or_else(|| name.clone(), |p| format!("{p}.{name}")),
                line,
                end_line: r.get::<_, Option<i64>>(4)?.unwrap_or(line),
                module: r.get::<_, String>(5)? == "module",
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The tests a changed line outside every definition may affect: those of its module, or of
    /// its whole file when that holds nothing but tests.
    fn setup_changed(&mut self, path: &str, module: Option<(i64, i64)>) -> bool {
        let (first, last) = match module {
            Some(range) => range,
            None if is_test_file(path) => (1, i64::MAX),
            None => return false,
        };
        let source = self.source(path);
        let mut found = false;
        for block in source.within(first, last) {
            self.record(path, block, false, None, Vec::new());
            found = true;
        }
        found
    }

    fn changed_file(&mut self, path: &str, diff: &FileDiff, base: &str, blobs: &mut Blobs) -> Result<()> {
        let indexed =
            self.c.query_row("SELECT 1 FROM ts_file WHERE project_id = ?1 AND path = ?2", params![self.p.id, path], |_| Ok(())).is_ok();
        let text = if indexed { crate::guard::read_text(&self.p.root, path, tsindex::MAX_FILE as usize, false) } else { None };
        let old = if diff.tracked { blobs.text(base, path)? } else { Some(String::new()) };
        let (Some(text), Some(old)) = (text, old) else {
            self.miss(Some(path), None, Reason::Unresolved);
            return Ok(());
        };
        let defs = self.definitions(path)?;
        let source = self.source(path);
        let classes = line_classes(path, &text);
        let mut roots: BTreeMap<i64, bool> = BTreeMap::new();
        let mut top_level = diff.tracked && diff.hunks.is_empty();

        let changed: Vec<i64> = if diff.tracked {
            diff.hunks.iter().flat_map(|h| h.new..h.new + h.new_len).collect()
        } else {
            (1..=classes.len() as i64).collect()
        };
        for line in changed {
            let line = below_attributes(&classes, line);
            let holders = innermost(&defs, line);
            let narrowest = holders.iter().filter(|d| !d.module).map(|d| d.end_line - d.line).min();
            // JS tests are calls, not definitions.
            let js =
                source.blocks.iter().filter(|b| b.body.1 > 0 && b.line <= line && line <= b.end_line).min_by_key(|b| b.end_line - b.line);
            if let Some(block) = js.filter(|b| narrowest.is_none_or(|n| b.end_line - b.line <= n)) {
                if !block.suite {
                    let block = block.clone();
                    self.changed_test(path, &block);
                } else if class_of(&classes, line) == LineClass::Code {
                    let range = (block.line, block.end_line);
                    top_level |= !self.setup_changed(path, Some(range));
                }
                continue;
            }
            for def in holders.iter().filter(|d| !d.module) {
                roots.insert(def.id.unwrap_or_default(), true);
            }
            if narrowest.is_none() && class_of(&classes, line) != LineClass::Blank {
                let module = holders.first().map(|d| (d.line, d.end_line));
                top_level |= !self.setup_changed(path, module);
            }
        }

        if diff.tracked {
            let old_defs = old_definitions(path, &old);
            let old_blocks =
                if lang::for_path(path).is_some_and(|l| l.family == "js") { scan(path, old.as_bytes()).blocks } else { Vec::new() };
            let old_classes = line_classes(path, &old);
            let mut removed: BTreeSet<String> = BTreeSet::new();
            for line in diff.hunks.iter().flat_map(|h| h.old..h.old + h.old_len) {
                let line = below_attributes(&old_classes, line);
                let holders = innermost(&old_defs, line);
                let narrowest = holders.iter().filter(|d| !d.module).map(|d| d.end_line - d.line).min();
                let js = old_blocks.iter().filter(|b| b.line <= line && line <= b.end_line).min_by_key(|b| b.end_line - b.line);
                if let Some(block) = js.filter(|b| narrowest.is_none_or(|n| b.end_line - b.line <= n)) {
                    if block.suite {
                        continue;
                    }
                    match source.blocks.iter().find(|b| b.parts == block.parts) {
                        Some(now) => self.changed_test(path, now),
                        None => {
                            removed.insert(block.parts.join(" > "));
                        }
                    }
                    continue;
                }
                for def in holders.iter().filter(|d| !d.module) {
                    let now: Vec<i64> = defs.iter().filter(|d| d.name == def.name).filter_map(|d| d.id).collect();
                    for &id in &now {
                        let certain = roots.entry(id).or_insert(false);
                        *certain |= now.len() == 1;
                    }
                    if now.is_empty() {
                        removed.insert(def.name.clone());
                    }
                }
                if narrowest.is_none() && class_of(&old_classes, line) != LineClass::Blank {
                    let module = holders
                        .first()
                        .map(|m| defs.iter().find(|d| d.module && d.name == m.name).map_or((0, 0), |d| (d.line, d.end_line)));
                    top_level |= !self.setup_changed(path, module);
                }
            }
            for name in &removed {
                if !removed.iter().any(|outer| name.starts_with(&format!("{outer}."))) {
                    self.miss(Some(path), Some(name), Reason::Removed);
                }
            }
        }
        if top_level {
            self.miss(Some(path), None, Reason::TopLevel);
            self.changed.insert(path.to_string());
        }
        for (id, certain) in roots {
            self.root(id, certain)?;
        }
        Ok(())
    }

    /// Whether a doc test of a library names one of the definitions `reached`.
    fn doc_test_reaches(&mut self, reached: &BTreeSet<i64>) -> Result<bool> {
        let names: BTreeSet<String> =
            reached.iter().filter_map(|&id| tscode::by_id(self.c, id)).filter(|s| s.path.ends_with(".rs")).map(|s| s.name).collect();
        if names.is_empty() {
            return Ok(false);
        }
        let mut q = self.c.prepare("SELECT path FROM ts_file WHERE project_id = ?1 AND path LIKE '%.rs' ORDER BY path")?;
        let paths = q.query_map([self.p.id], |r| r.get(0))?.collect::<rusqlite::Result<Vec<String>>>()?;
        for path in paths {
            let file = self.p.root.join(&path);
            let documented = self.library(&path).is_some_and(|l| l.root.is_file() && (l.files.is_empty() || l.files.contains_key(&file)));
            if documented
                && crate::guard::read_text(&self.p.root, &path, tsindex::MAX_FILE as usize, false)
                    .is_some_and(|text| doc_test_names(&text, &names))
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The tests of files that import a changed file, where no call says which test runs the change.
    fn importers(&mut self) -> Result<()> {
        let loads = |path: &String| matches!(lang::for_path(path).map(|l| l.family), Some("js" | "python"));
        let changed: BTreeSet<String> = std::mem::take(&mut self.changed).into_iter().filter(|p| loads(p) && !is_test_file(p)).collect();
        if changed.is_empty() {
            return Ok(());
        }
        let mut q = self.c.prepare("SELECT path FROM ts_file WHERE project_id = ?1 ORDER BY path")?;
        let paths = q.query_map([self.p.id], |r| r.get(0))?.collect::<rusqlite::Result<Vec<String>>>()?;
        let mut deps = crate::test_deps::Deps::new(self.c, self.p.id, &self.p.root)?;
        for path in paths.iter().filter(|p| loads(p) && is_test_file(p) && !crate::tiers::is_denied_path(p)) {
            let text = crate::guard::read_text(&self.p.root, path, tsindex::MAX_FILE as usize, false).unwrap_or_default();
            if !changed.iter().any(|file| deps.may_import(&text, file)) {
                continue;
            }
            let direct = deps.direct(path);
            for file in changed.iter().filter(|file| direct.files.contains(*file)) {
                let source = self.source(path);
                self.from = (file.clone(), String::new());
                let via = vec![Step { name: file.clone(), path: path.clone(), line: 1 }];
                for block in source.within(1, i64::MAX) {
                    self.record(path, block, false, Some(file), via.clone());
                }
            }
        }
        Ok(())
    }

    /// Add the tests of files that usually change with a changed file and that no call leads to.
    fn habitual(&mut self) -> Result<()> {
        let listed: BTreeSet<String> = self.tests.keys().map(|key| key.0.clone()).collect();
        for (path, pair) in std::mem::take(&mut self.habits) {
            if !listed.contains(&path) {
                let source = self.source(&path);
                for block in source.within(1, i64::MAX) {
                    self.record(&path, block, false, None, Vec::new());
                }
            }
            for (_, test) in self.tests.iter_mut().filter(|(key, _)| key.0 == path) {
                if !listed.contains(&path) {
                    test.distance = NO_CALLS;
                }
                test.history = Some(pair.clone());
            }
        }
        Ok(())
    }

    /// Certain direct tests, then those whose file usually changes with the change, then the rest; at one distance the test named after a changed file.
    fn ordered(&mut self) -> (Vec<Test>, Links) {
        fn stem(path: &str) -> String {
            let file = path.rsplit('/').next().unwrap_or(path);
            let stem = file.split('.').next().unwrap_or(file).to_ascii_lowercase();
            let stem = stem.strip_prefix("test_").unwrap_or(&stem);
            ["_tests", "_test", "tests", "test"].iter().find_map(|end| stem.strip_suffix(end)).unwrap_or(stem).to_string()
        }
        let mut files: BTreeMap<TestKey, BTreeSet<&str>> = BTreeMap::new();
        for ((file, _), tests) in &self.links {
            for key in tests.keys() {
                files.entry(key.clone()).or_default().insert(file);
            }
        }
        let near = |key: &TestKey| {
            let named = |file: &&str| {
                let (test, code) = (stem(&key.0), stem(file));
                match () {
                    _ if test.is_empty() || code.is_empty() => 0,
                    _ if test == code => 3,
                    _ if test.contains(&code) || code.contains(&test) => 2,
                    _ => i32::from(parent_dir(&key.0) == parent_dir(file)),
                }
            };
            files.get(key).into_iter().flatten().map(named).max().unwrap_or(0)
        };
        let mut tests: Vec<(TestKey, Test)> = std::mem::take(&mut self.tests).into_iter().collect();
        tests.sort_by_cached_key(|(key, test)| {
            let direct = test.certainty == Certainty::Certain && test.distance <= 1;
            (
                !direct,
                test.history.is_none(),
                std::cmp::Reverse(test.certainty),
                test.distance,
                -near(key),
                std::cmp::Reverse(test.reaches.len()),
                key.clone(),
            )
        });
        let places: HashMap<&TestKey, usize> = tests.iter().enumerate().map(|(i, (key, _))| (key, i)).collect();
        let links = self.links.iter().map(|(root, tests)| {
            let mut links: Vec<Link> =
                tests.iter().filter_map(|(key, &(certain, distance))| Some(Link { test: *places.get(key)?, distance, certain })).collect();
            links.sort_by_key(|l| (!l.certain, l.distance, l.test));
            (root.clone(), links)
        });
        let links = links.collect();
        (tests.into_iter().map(|(_, test)| test).collect(), links)
    }

    /// Say why the selected tests cannot stand for the suite.
    fn doubt(&mut self) -> Result<()> {
        let mut by_reason: BTreeMap<Reason, Vec<String>> = BTreeMap::new();
        for row in &self.uncovered {
            let name = row.name.clone().or_else(|| row.path.clone()).unwrap_or_default();
            by_reason.entry(row.reason).or_default().push(name);
        }
        for (reason, names) in by_reason {
            let more = if names.len() > 3 { format!(" and {} more", names.len() - 3) } else { String::new() };
            let names = names[..names.len().min(3)].join(", ") + &more;
            self.doubts.insert(match reason {
                Reason::NotCode => format!("{names} changed, and any test may depend on it"),
                Reason::TopLevel => format!("code outside every definition changed in {names}"),
                Reason::Removed => format!("{names} was removed"),
                Reason::NoTest => format!("no test was found that reaches {names}"),
                Reason::Unresolved => format!("the index does not hold {names}"),
            });
        }
        let unread = self.weak + self.unfollowed.len();
        if unread > 0 {
            self.doubts.insert(format!("{} may reach the change, and Fox cannot tell", count(unread, "call", "calls")));
        }
        if self.on_import > 0 {
            self.doubts.insert("the change runs when a file is loaded".into());
        }
        if !self.fixtures.is_empty() || !self.unrecognized.is_empty() {
            self.doubts.insert("the change reaches a test setup that Fox does not read".into());
        }
        for name in &self.unknown_languages {
            self.doubts.insert(format!("Fox does not recognize tests written in {name}"));
        }
        if self.stale {
            self.doubts.insert("files changed after they were indexed".into());
        }
        let visited: Vec<i64> = self.visited.iter().copied().collect();
        let program = visited
            .into_iter()
            .any(|id| self.symbol(id).is_some_and(|s| s.name == "main" && s.parent.as_deref().is_none_or(str::is_empty)));
        if program || self.on_import > 0 {
            let starting = check::process_tests(self.c, self.p)?.len();
            if starting > 0 {
                let files = count(starting, "test file starts a program", "test files start a program");
                self.doubts.insert(format!("{files}, and the change can run in it"));
            }
        }
        Ok(())
    }

    fn finish(mut self) -> Result<Selection> {
        self.importers()?;
        self.habitual()?;
        self.doubt()?;
        if !self.fixtures.is_empty() {
            let names = self.fixtures.iter().take(5).map(|n| format!("`{n}`")).collect::<Vec<_>>().join(", ");
            self.notes
                .insert(format!("The change reaches the pytest fixtures {names}; tests that take them as parameters are not listed."));
        }
        if !self.unrecognized.is_empty() {
            let names = self.unrecognized.iter().take(5).map(|n| format!("`{n}`")).collect::<Vec<_>>().join(", ");
            self.notes.insert(format!(
                "The change reaches {names}, which a test runner can start in a form Fox does not recognize, so a test can be missing."
            ));
        }
        let reached = self.visited.clone();
        if self.weak > 0 {
            self.notes.insert(format!(
                "{} not followed: each names more than {WEAK_GUESS} possible definitions.",
                count(self.weak, "call was", "calls were")
            ));
        }
        if !self.unfollowed.is_empty() {
            self.notes.insert(format!(
                "{} not followed: each may reach the change, and only a common name or several guesses in a row say so.",
                count(self.unfollowed.len(), "call was", "calls were")
            ));
        }
        if self.on_import > 0 {
            self.notes.insert(format!(
                "{} at the top of a file; tests that import such a file are not listed.",
                count(self.on_import, "use runs", "uses run")
            ));
        }
        for name in &self.unknown_languages {
            self.notes.insert(format!("Fox does not recognize tests written in {name}."));
        }
        // Dispatch and unresolved uses can hide a test, so completeness needs the caller accounting.
        let mut unproven = 0;
        if self.visited.len() > PROVE_MAX {
            self.notes.insert(format!(
                "The change reaches {} definitions; Fox proves caller lists complete for at most {PROVE_MAX}, so a test can be missing.",
                self.visited.len()
            ));
            self.visited.clear();
        }
        let _parses = crate::account::keep_parses();
        for id in &self.visited {
            let mut graph = crate::code_json::Graph::default();
            let opts = crate::code::CodeOpts { rel: "callers", depth: 1, budget: usize::MAX, cursor: 0, fallback: false };
            let known = tscode::run_with_graph(self.c, self.p, &format!("c:{id:x}"), &opts, Some(&mut graph))?.is_some();
            self.stale |= graph.stale;
            unproven += usize::from(!known || !graph.coverage.complete);
        }
        if unproven > 0 {
            self.notes.insert(format!(
                "{} not proven complete, so a test can be missing.",
                count(unproven, "definition has a caller list that is", "definitions have caller lists that are")
            ));
        }
        if self.stale {
            self.notes.insert("Some files changed after they were indexed; calls in them are guesses.".into());
        }
        if self.notes.is_empty() && self.uncovered.is_empty() && self.doc_test_reaches(&reached)? {
            self.notes.insert("A Rust doc test names a definition the change reaches; Fox does not list doc tests.".into());
        }
        let complete = self.notes.is_empty() && self.uncovered.is_empty();
        let (tests, links) = self.ordered();
        Ok(Selection {
            tests,
            links,
            doubts: self.doubts.into_iter().collect(),
            uncovered: self.uncovered.into_iter().collect(),
            notes: self.notes.into_iter().collect(),
            complete,
            stale: self.stale,
            history: self.history,
            changed: BTreeMap::new(),
            diffs: BTreeMap::new(),
        })
    }
}

fn parent_dir(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(dir, _)| dir)
}

/// The last name of what holds a definition: its type or module, else its file.
fn place_of(sym: &tscode::TSym) -> &str {
    if let Some(parent) = sym.parent.as_deref().filter(|p| !p.is_empty()) {
        return parent.rsplit('.').next().unwrap_or(parent);
    }
    let file = sym.path.rsplit('/').next().unwrap_or(&sym.path);
    match file.rsplit_once('.').map_or(file, |(stem, _)| stem) {
        "mod" | "index" | "__init__" => parent_dir(&sym.path).rsplit('/').next().unwrap_or(""),
        stem => stem,
    }
}

/// Whether the receiver or path of a call names what holds `sym`.
fn names_place(via: &str, sym: &tscode::TSym) -> bool {
    let place = place_of(sym);
    let last = via.rsplit([':', '.']).next().unwrap_or(via);
    !place.is_empty() && (last == place || tsindex::via_match(last, place) > 0)
}

fn count(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

fn class_of(classes: &[LineClass], line: i64) -> LineClass {
    classes.get(line as usize - 1).copied().unwrap_or(LineClass::Blank)
}

/// The line an attribute or decorator on `line` applies to.
fn below_attributes(classes: &[LineClass], line: i64) -> i64 {
    if class_of(classes, line) != LineClass::Attribute {
        return line;
    }
    (line..=classes.len() as i64).find(|&l| class_of(classes, l) == LineClass::Code).unwrap_or(line)
}

fn old_definitions(path: &str, text: &str) -> Vec<Definition> {
    let Some(lang) = lang::for_path(path) else { return Vec::new() };
    let parsed = tsindex::extract(lang, text.as_bytes());
    parsed
        .defs
        .iter()
        .enumerate()
        .filter(|(_, def)| def.kind != tsindex::FIELD || def.field_fn)
        .map(|(i, def)| Definition {
            id: None,
            name: parsed.container_of(i).map_or_else(|| def.name.clone(), |parent| format!("{parent}.{}", def.name)),
            line: i64::from(def.line),
            end_line: i64::from(def.end_line),
            module: def.kind == "module",
        })
        .collect()
}

pub(crate) fn is_documentation(path: &str) -> bool {
    let file = path.rsplit('/').next().unwrap_or(path);
    match file.rsplit_once('.') {
        Some((_, ext)) => matches!(ext.to_ascii_lowercase().as_str(), "md" | "mdx" | "markdown" | "rst" | "adoc"),
        None => ["LICENSE", "LICENCE", "COPYING", "NOTICE", "AUTHORS", "CHANGELOG", "README"].iter().any(|name| file.starts_with(name)),
    }
}

/// Every changed path, with whether it is gone; paths that are not UTF-8 are only counted.
pub(crate) fn changed_paths(root: &Path, base: &str) -> Result<(BTreeMap<String, bool>, usize)> {
    let mut unreadable = 0;
    let mut paths = BTreeMap::new();
    let mut add = |path: &[u8], gone: bool| match std::str::from_utf8(path) {
        Ok(path) => {
            paths.insert(path.to_string(), gone);
        }
        Err(_) => unreadable += 1,
    };
    let names = check::git_output(crate::gitsnap::command(root).args([
        "diff",
        "--name-status",
        "-z",
        "--no-renames",
        "--no-ext-diff",
        base,
        "--",
    ]))?;
    let mut entries = names.split(|b| *b == 0).filter(|s| !s.is_empty());
    while let (Some(status), Some(path)) = (entries.next(), entries.next()) {
        add(path, status == b"D");
    }
    for path in &crate::gitsnap::untracked(root)? {
        add(path, false);
    }
    Ok((paths, unreadable))
}

/// The tests that reach the difference between commit `base` and the working tree. The index must
/// be current ([`refresh`]).
pub fn for_diff(c: &Connection, p: &Project, base: &str, caps: Caps) -> Result<Selection> {
    let mut walk = Walk::new(c, p, caps);
    let (paths, unreadable) = changed_paths(&p.root, base)?;
    let (diffs, _) = check::diff(&p.root, base)?;
    if unreadable > 0 {
        walk.notes.insert(format!("{} not UTF-8 and was not read.", count(unreadable, "changed path is", "changed paths are")));
    }
    let mut blobs = Blobs::open(&p.root)?;
    for (path, gone) in &paths {
        match diffs.get(path) {
            _ if is_documentation(path) => {}
            _ if *gone => walk.miss(Some(path), None, Reason::Removed),
            Some(diff) if lang::for_path(path).is_some() => walk.changed_file(path, diff, base, &mut blobs)?,
            _ => walk.miss(Some(path), None, Reason::NotCode),
        }
    }
    walk.history = crate::cochange::read(&p.root, p.id, base);
    for path in paths.keys().filter(|path| !is_test_file(path) && !is_documentation(path)) {
        for (test, pair) in walk.history.companions(path) {
            if is_test_file(&test) && !crate::tiers::is_denied_path(&test) && p.root.join(&test).is_file() {
                let known = walk.habits.entry(test).or_insert_with(|| pair.clone());
                if pair.together * known.of > known.together * pair.of {
                    *known = pair;
                }
            }
        }
    }
    let changed: Vec<String> = diffs.keys().cloned().collect();
    walk.stale |= check::files_behind_index(c, p, &changed)? > 0;
    let mut found = walk.finish()?;
    found.changed = paths.into_iter().filter(|(path, _)| !is_documentation(path)).collect();
    found.diffs = diffs;
    Ok(found)
}

/// The tests that reach the named definitions.
pub fn for_symbols(c: &Connection, p: &Project, names: &[String], caps: Caps) -> Result<Selection> {
    let mut walk = Walk::new(c, p, caps);
    for name in names {
        let mut found: Vec<_> =
            tscode::resolve(c, p.id, name)?.into_iter().filter(|s| !matches!(s.kind.as_str(), "module" | "field")).collect();
        let short = name.split('(').next().unwrap_or(name).rsplit('.').next().unwrap_or(name);
        if found.iter().any(|s| s.name == short) {
            found.retain(|s| s.name == short);
        }
        if found.is_empty() {
            walk.miss(None, Some(name), Reason::Unresolved);
        }
        if found.len() > 1 {
            walk.notes
                .insert(format!("`{name}` names {} definitions, so its tests are guesses. Use `Type.name` or a handle.", found.len()));
        }
        let certain = found.len() == 1;
        for sym in found {
            walk.root(sym.id, certain)?;
        }
    }
    walk.finish()
}

/// Bring the index of the checkout at `cwd` up to date, unless `fresh` is off.
pub fn refresh(c: &mut Connection, p: &Project, cwd: &Path, fresh: bool) -> Result<()> {
    if p.kind == "repo" {
        check::same_checkout(p, cwd)?;
    }
    if fresh {
        check::index(c, p)?;
    }
    Ok(())
}
