//! `fox tests`: the tests that reach a change, found by walking the indexed calls in reverse.
//!
//! A test is `certain` only when every call from it to the change is proven for the files as they
//! are now. Any other path makes it `guessed`, and a change that no test reaches is listed in
//! `uncovered` with the reason, so an empty answer never reads as a safe one.

use crate::check::{self, FileDiff};
use crate::project::Project;
use crate::{lang, tscode, tsindex};
use anyhow::{Result, bail};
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
    #[serde(skip)]
    pub(crate) parts: Vec<String>,
    /// The runner makes one test per parameter set, named after this one.
    #[serde(skip)]
    pub(crate) generated: bool,
    /// The title is an expression, so the runner cannot select it by name.
    #[serde(skip)]
    pub(crate) unnamed: bool,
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

#[derive(Debug, Default)]
pub struct Selection {
    pub tests: Vec<Test>,
    pub uncovered: Vec<Uncovered>,
    pub notes: Vec<String>,
    pub complete: bool,
    pub stale: bool,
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
}

impl Source {
    /// The tests inside lines `first..=last`.
    fn within(&self, first: i64, last: i64) -> impl Iterator<Item = &Block> {
        self.blocks.iter().filter(move |b| !b.suite && first <= b.line && b.end_line <= last)
    }
}

fn is_test_file(path: &str) -> bool {
    let Some(lang) = lang::for_path(path) else { return false };
    let (dir, file) = path.rsplit_once('/').unwrap_or(("", path));
    let stem = file.rsplit_once('.').map_or(file, |(stem, _)| stem);
    let in_dir = |names: &[&str]| dir.split('/').any(|part| names.contains(&part));
    match lang.family {
        "rust" => in_dir(&["tests"]) || matches!(stem, "tests" | "test") || stem.ends_with("_test") || stem.ends_with("_tests"),
        "go" => stem.ends_with("_test"),
        "python" => stem.starts_with("test_") || stem.ends_with("_test"),
        "js" => [".test", ".spec", "_test"].iter().any(|end| stem.ends_with(end)) || in_dir(&["__tests__", "test", "tests"]),
        _ => false,
    }
}

/// Languages whose tests this module recognizes.
fn has_test_forms(family: &str) -> bool {
    matches!(family, "rust" | "go" | "python" | "js")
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
        "rust" => rust_tests(tree.root_node(), text, &mut out),
        "go" => go_tests(tree.root_node(), text, &mut out),
        "python" => python_tests(tree.root_node(), text, is_test_file(path), &mut out),
        "js" => js_tests(&tree, text, &mut out),
        _ => {}
    }
    out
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
                }
            }
            _ => {}
        }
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
    loop {
        callee = match callee.kind() {
            "member_expression" => {
                generated |= matches!(callee.child_by_field_name("property").map(|p| text_of(p, text)), Some("each" | "for"));
                callee.child_by_field_name("object")?
            }
            "call_expression" => callee.child_by_field_name("function")?,
            _ => break,
        };
    }
    let suite = match text_of(callee, text) {
        "describe" => true,
        "it" | "test" => false,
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

#[derive(Clone, Copy, PartialEq)]
enum LineClass {
    Code,
    /// A comment or nothing at all.
    Blank,
    /// An attribute or decorator, which belongs to the definition below it.
    Attribute,
}

fn line_classes(path: &str, text: &str) -> Vec<LineClass> {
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
    /// As other crates spell it.
    name: String,
    /// Its files with their module paths; empty when its name is ambiguous.
    files: HashMap<PathBuf, Vec<String>>,
}

impl Library {
    /// `demo::math` for `src/math.rs`, when only one file has that path.
    fn module_path(&self, file: &Path) -> Option<String> {
        let modules = self.files.get(file)?;
        let once = self.files.values().filter(|m| *m == modules).count() == 1;
        once.then(|| std::iter::once(&self.name).chain(modules).cloned().collect::<Vec<_>>().join("::"))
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

/// Whether a Rust file uses `name` only in imports and calls, so that no local binding hides it.
fn only_called(text: &[u8], name: &str) -> bool {
    let Some(tree) = lang::by_name("rust").and_then(|l| parse(l, text)) else { return false };
    let mut cursor = tree.walk();
    loop {
        let node = cursor.node();
        let import = node.kind() == "use_declaration";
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
        }
        if !import && cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return true;
            }
        }
    }
}

struct Walk<'a> {
    c: &'a Connection,
    p: &'a Project,
    caps: Caps,
    proofs: tscode::CallProofFreshness<'a>,
    python_current: Option<bool>,
    sources: HashMap<String, Rc<Source>>,
    hops: HashMap<i64, Rc<Vec<Hop>>>,
    /// Rust trait methods, with the methods that implement them.
    trait_methods: HashMap<i64, HashSet<i64>>,
    libraries: HashMap<String, Option<Rc<Library>>>,
    tests: BTreeMap<(String, i64, String), Test>,
    uncovered: BTreeSet<Uncovered>,
    notes: BTreeSet<String>,
    visited: BTreeSet<i64>,
    fixtures: BTreeSet<String>,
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
            c,
            p,
            caps,
            proofs: tscode::CallProofFreshness::new(c, &p.root),
            python_current: None,
            sources: HashMap::new(),
            hops: HashMap::new(),
            trait_methods: HashMap::new(),
            libraries: HashMap::new(),
            tests: BTreeMap::new(),
            uncovered: BTreeSet::new(),
            notes: BTreeSet::new(),
            visited: BTreeSet::new(),
            fixtures: BTreeSet::new(),
            unknown_languages: BTreeSet::new(),
            weak: 0,
            unfollowed: BTreeSet::new(),
            on_import: 0,
            steps: 0,
            bytes: 0,
            stale: false,
        }
    }

    fn source(&mut self, path: &str) -> Rc<Source> {
        if let Some(source) = self.sources.get(path) {
            return source.clone();
        }
        let mut source = Source::default();
        let family = lang::for_path(path).map_or("", |l| l.family);
        let relevant = matches!(family, "rust" | "python") || is_test_file(path);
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
            } else if let Some(text) = crate::guard::read_text(&self.p.root, path, tsindex::MAX_FILE as usize, false) {
                self.bytes += meta.len();
                source = scan(path, text.as_bytes());
            }
        }
        let source = Rc::new(source);
        self.sources.insert(path.to_owned(), source.clone());
        source
    }

    fn record(&mut self, path: &str, block: &Block, certain: bool, reaches: Option<&str>) {
        let certainty = if certain { Certainty::Certain } else { Certainty::Guessed };
        let js = lang::for_path(path).is_some_and(|l| l.family == "js");
        let name = block.parts.join(if js { " > " } else { "::" });
        let test = self.tests.entry((path.to_owned(), block.line, name.clone())).or_insert_with(|| Test {
            name,
            path: path.to_owned(),
            line: block.line,
            runner: None,
            certainty,
            reaches: Vec::new(),
            parts: block.parts.clone(),
            generated: block.generated,
            unnamed: block.unnamed,
        });
        test.certainty = test.certainty.max(certainty);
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
            let doubt = if amb <= 0 && !stale {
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
            && !self.proofs.file_stale(self.p.id, &sym.path);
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
        let files = if same_name { HashMap::new() } else { crate::test_run::module_files(&self.p.root, &file) };
        Some(Library { dir: dir.to_string(), name, files })
    }

    /// Record every test that reaches one changed definition from `starts`. False when a cap stopped it.
    fn reach(&mut self, starts: &[(i64, Doubt)], root: &str) -> Result<(bool, bool)> {
        let mut best: HashMap<i64, Doubt> = HashMap::new();
        let mut todo = VecDeque::new();
        for &(id, doubt) in starts {
            if best.get(&id).is_none_or(|&known| doubt < known) {
                best.insert(id, doubt);
                todo.push_back((id, doubt));
            }
        }
        let mut found = false;
        while let Some((id, doubt)) = todo.pop_front() {
            if best[&id] < doubt {
                continue;
            }
            if self.steps >= self.caps.steps {
                self.notes.insert(format!("Stopped after following {} callers; tests further away are missing.", self.caps.steps));
                return Ok((found, false));
            }
            self.steps += 1;
            self.visited.insert(id);
            let Some(sym) = tscode::by_id(self.c, id) else { continue };
            let source = self.source(&sym.path);
            if let Some(block) = source.blocks.iter().find(|b| b.line == sym.line && b.parts.last() == Some(&sym.name)) {
                self.record(&sym.path, block, doubt == PROVEN, Some(root));
                found = true;
            }
            if source.fixtures.contains(&sym.line) {
                self.fixtures.insert(sym.name.clone());
            }
            for hop in self.hops(&sym)?.iter() {
                let doubt = through(doubt, hop.doubt);
                if doubt > DOUBT_MAX && !(hop.doubt == BY_COMMON_NAME && doubt == BY_COMMON_NAME && self.is_test(hop.caller)) {
                    self.unfollowed.insert((hop.path.clone(), hop.line, hop.name.clone()));
                    continue;
                }
                if hop.caller == 0 || is_test_file(&hop.path) && lang::for_path(&hop.path).is_some_and(|l| l.family == "js") {
                    found |= self.top_use(hop, doubt == PROVEN, root);
                }
                if hop.caller != 0 && best.get(&hop.caller).is_none_or(|&known| doubt < known) {
                    best.insert(hop.caller, doubt);
                    todo.push_back((hop.caller, doubt));
                }
            }
        }
        Ok((found, true))
    }

    /// Whether symbol `id` is a test. 0 stands for the top of a file, where JS tests are.
    fn is_test(&mut self, id: i64) -> bool {
        let Some(sym) = tscode::by_id(self.c, id) else { return id == 0 };
        self.source(&sym.path).blocks.iter().any(|b| b.line == sym.line && b.parts.last() == Some(&sym.name))
    }

    /// A use outside every indexed function: in a JS test callback, or in code that runs on import.
    fn top_use(&mut self, hop: &Hop, certain: bool, root: &str) -> bool {
        let source = self.source(&hop.path);
        let js = lang::for_path(&hop.path).is_some_and(|l| l.family == "js");
        let everywhere = [(None, false)];
        let uses = match source.uses.get(&(hop.line, hop.name.clone())) {
            Some(uses) => &uses[..],
            None if hop.caller == 0 => &everywhere,
            None => return false,
        };
        let caller = (hop.caller != 0).then(|| tscode::by_id(self.c, hop.caller)).flatten();
        let mut found = false;
        for &(block, direct) in uses {
            let block = block.map(|i| &source.blocks[i]);
            // A named function inside the block counts through its own callers.
            if caller.as_ref().is_some_and(|c| block.is_none_or(|b| b.line <= c.line && c.end_line <= b.end_line)) {
                continue;
            }
            match block {
                Some(block) if !block.suite => {
                    self.record(&hop.path, block, certain && direct && uses.len() == 1, Some(root));
                    found = true;
                }
                _ => {
                    let (first, last) = block.map_or((1, i64::MAX), |b| (b.line, b.end_line));
                    let mut any = false;
                    if js || is_test_file(&hop.path) {
                        for block in source.within(first, last) {
                            self.record(&hop.path, block, false, Some(root));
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
        let (found, finished) = self.reach(&starts, &name)?;
        if !found {
            if let Some(l) = lang::for_path(&sym.path).filter(|l| !has_test_forms(l.family)) {
                self.unknown_languages.insert(l.name);
            }
            self.miss(Some(&sym.path), Some(&name), if finished { Reason::NoTest } else { Reason::Unresolved });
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
            self.record(path, block, false, None);
            found = true;
        }
        found
    }

    fn changed_file(&mut self, path: &str, diff: &FileDiff, base: &str) -> Result<()> {
        let indexed =
            self.c.query_row("SELECT 1 FROM ts_file WHERE project_id = ?1 AND path = ?2", params![self.p.id, path], |_| Ok(())).is_ok();
        let text = if indexed { crate::guard::read_text(&self.p.root, path, tsindex::MAX_FILE as usize, false) } else { None };
        let old = if diff.tracked { old_text(&self.p.root, base, path) } else { Some(String::new()) };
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
                    self.record(path, &block, true, Some(block.parts.last().map_or("", String::as_str)));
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
                        Some(now) => self.record(path, now, true, Some(now.parts.last().map_or("", String::as_str))),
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
        }
        for (id, certain) in roots {
            self.root(id, certain)?;
        }
        Ok(())
    }

    fn finish(mut self) -> Result<Selection> {
        if !self.fixtures.is_empty() {
            let names = self.fixtures.iter().take(5).map(|n| format!("`{n}`")).collect::<Vec<_>>().join(", ");
            self.notes
                .insert(format!("The change reaches the pytest fixtures {names}; tests that take them as parameters are not listed."));
        }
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
        let complete = self.notes.is_empty() && self.uncovered.is_empty();
        Ok(Selection {
            tests: self.tests.into_values().collect(),
            uncovered: self.uncovered.into_iter().collect(),
            notes: self.notes.into_iter().collect(),
            complete,
            stale: self.stale,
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

fn old_text(root: &Path, base: &str, path: &str) -> Option<String> {
    let object = format!("{base}:{path}");
    let size: u64 = check::git(root, &["cat-file", "-s", &object]).ok()?.trim().parse().ok()?;
    if size > tsindex::MAX_FILE {
        return None;
    }
    check::git(root, &["show", "--no-ext-diff", "--no-textconv", &object]).ok()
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

fn is_documentation(path: &str) -> bool {
    let file = path.rsplit('/').next().unwrap_or(path);
    match file.rsplit_once('.') {
        Some((_, ext)) => matches!(ext.to_ascii_lowercase().as_str(), "md" | "mdx" | "markdown" | "rst" | "adoc"),
        None => ["LICENSE", "LICENCE", "COPYING", "NOTICE", "AUTHORS", "CHANGELOG", "README"].iter().any(|name| file.starts_with(name)),
    }
}

/// Every changed path, with whether it is gone; paths that are not UTF-8 are only counted.
fn changed_paths(root: &Path, base: &str) -> Result<(BTreeMap<String, bool>, usize)> {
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
    let untracked = check::git_output(crate::gitsnap::command(root).args(["ls-files", "-z", "--others", "--exclude-standard"]))?;
    for path in untracked.split(|b| *b == 0).filter(|s| !s.is_empty()) {
        add(path, false);
    }
    Ok((paths, unreadable))
}

/// The full id of the commit `rev` names in the checkout at `root`.
pub fn base_commit(root: &Path, rev: &str) -> Result<String> {
    let out = crate::gitsnap::command(root)
        .args(["rev-parse", "--verify", "--quiet", "--end-of-options", &format!("{rev}^{{commit}}")])
        .output()?;
    if !out.status.success() {
        bail!("cannot resolve the diff base {rev:?}");
    }
    Ok(String::from_utf8(out.stdout)?.trim().to_string())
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
    for (path, gone) in &paths {
        match diffs.get(path) {
            _ if is_documentation(path) => {}
            _ if *gone => walk.miss(Some(path), None, Reason::Removed),
            Some(diff) if lang::for_path(path).is_some() => walk.changed_file(path, diff, base)?,
            _ => walk.miss(Some(path), None, Reason::NotCode),
        }
    }
    let changed: Vec<String> = diffs.into_keys().collect();
    walk.stale |= check::files_behind_index(c, p, &changed)? > 0;
    walk.finish()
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
