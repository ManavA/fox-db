//! `fox tests --run`: the selected tests as few runner commands, run one at a time under a CPU and
//! memory cap that covers the build, and the evidence a finished run leaves for `fox ready`.
//!
//! Test names come from repository source. They reach a runner only as separate arguments, escaped
//! for its pattern syntax, never through a shell.

use crate::db;
use crate::project::Project;
use crate::test_selection::{self as selection, Certainty, Selection, Test, Uncovered};
use anyhow::{Context, Result, bail};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fmt::Write as _;
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

/// Bytes of output kept per command.
const TAIL: usize = 4096;
/// Tests named in one command; an argument may not exceed the system's limit.
const NAMES_MAX: usize = 200;
const DEFAULT_TIMEOUT: u64 = 600;
const DEFAULT_MEMORY: u64 = 8 << 30;
const TASKS_MAX: u32 = 1024;

pub const PASSED: u8 = 0;
pub const FAILED: u8 = 4;
pub const NOTHING_RAN: u8 = 5;
pub const TIMED_OUT: u8 = 6;

/// A wrong command line: `fox` exits 2.
#[derive(Debug)]
pub struct Usage(pub String);

impl std::fmt::Display for Usage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Usage {}

pub struct Outcome {
    pub text: String,
    pub code: u8,
}

/// One runner command, as an argument list. `argv` holds no job limits; a run adds them.
#[derive(Debug, Clone, Serialize)]
pub struct Planned {
    pub runner: &'static str,
    /// Relative to the checkout; `.` is its root.
    pub cwd: String,
    pub argv: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tests: Option<usize>,
    /// Indexes into the selection.
    #[serde(skip)]
    members: Vec<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Limits {
    pub jobs: usize,
    /// None where nothing enforces a memory cap.
    pub memory_bytes: Option<u64>,
    pub timeout_seconds: u64,
    pub enforced_by: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Passed,
    Failed,
    TimedOut,
    NothingToRun,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Ran {
    pub argv: Vec<String>,
    /// None when a signal or the time limit ended it.
    pub exit_code: Option<i32>,
    pub seconds: f64,
    /// Tests the runner reports as passed or failed; None when its output does not say.
    pub tests: Option<u64>,
    pub output_tail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Run {
    pub status: Status,
    pub seconds: f64,
    pub at: String,
    pub tree: Option<String>,
    pub limits: Limits,
    pub results: Vec<Ran>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct TestId {
    pub path: String,
    pub name: String,
}

/// What is known about the tests of one exact working tree, joined over the runs on that tree.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Record {
    pub version: u8,
    pub tree: String,
    /// The full test commands (`--all`) passed.
    pub complete: bool,
    /// The full test commands failed, and have not passed since.
    pub suite_failed: bool,
    pub passed: BTreeSet<TestId>,
    /// Tests of commands that failed: at least one of a command's tests or its build failed.
    pub failed: BTreeSet<TestId>,
    /// The last finished run.
    pub run: Run,
}

impl Record {
    pub fn status(&self) -> Status {
        if self.suite_failed || !self.failed.is_empty() { Status::Failed } else { Status::Passed }
    }

    /// Whether these runs show that the test `name` in `path` passes.
    pub fn covers(&self, path: &str, name: &str) -> bool {
        let id = TestId { path: path.into(), name: name.into() };
        self.passed.contains(&id) || self.complete && !self.failed.contains(&id)
    }
}

fn evidence_path(project_id: i64) -> PathBuf {
    db::home().join("test-runs").join(format!("{project_id}.json"))
}

/// The last stored result, whatever tree it is for.
pub(crate) fn last(project_id: i64) -> Option<Record> {
    let record: Record = serde_json::from_slice(&std::fs::read(evidence_path(project_id)).ok()?).ok()?;
    (record.version == 1).then_some(record)
}

/// The stored result for exactly this Git tree ([`crate::gitsnap::tree_id`]).
pub fn evidence(project_id: i64, tree: &str) -> Option<Record> {
    last(project_id).filter(|record| record.tree == tree)
}

fn store(project_id: i64, tree: &str, run: &Run, all: bool, passed: BTreeSet<TestId>, failed: BTreeSet<TestId>) -> Result<()> {
    let ok = run.status == Status::Passed;
    let record = match evidence(project_id, tree).filter(|_| !all) {
        None => Record { version: 1, tree: tree.into(), complete: all && ok, suite_failed: all && !ok, passed, failed, run: run.clone() },
        // Another part of the suite on the same tree: a failure stays until that test passes.
        Some(mut old) => {
            old.complete &= ok;
            old.failed.retain(|t| !passed.contains(t));
            old.passed.retain(|t| !failed.contains(t));
            old.passed.extend(passed);
            old.failed.extend(failed);
            old.run = run.clone();
            old
        }
    };
    let path = evidence_path(project_id);
    let dir = path.parent().expect("evidence directory");
    std::fs::create_dir_all(dir)?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    std::io::Write::write_all(&mut file, &serde_json::to_vec(&record)?)?;
    file.persist(&path)?;
    Ok(())
}

// ---- planning ----

fn parent_dir(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(dir, _)| dir)
}

/// `dir` and the directories above it, up to the checkout's root (`""`).
fn upward(dir: &str) -> impl Iterator<Item = &str> {
    std::iter::successors(Some(dir), |d| (!d.is_empty()).then(|| parent_dir(d)))
}

fn join(dir: &str, file: &str) -> String {
    if dir.is_empty() { file.to_string() } else { format!("{dir}/{file}") }
}

fn below<'a>(path: &'a str, dir: &str) -> &'a str {
    if dir.is_empty() { path } else { path.strip_prefix(dir).map_or(path, |rest| rest.trim_start_matches('/')) }
}

fn shown_dir(dir: &str) -> String {
    if dir.is_empty() { ".".into() } else { dir.into() }
}

fn strings(args: &[&str]) -> Vec<String> {
    args.iter().map(|a| a.to_string()).collect()
}

#[derive(Deserialize)]
struct Metadata {
    packages: Vec<Package>,
    workspace_root: PathBuf,
}

#[derive(Deserialize)]
struct Package {
    name: String,
    manifest_path: PathBuf,
    targets: Vec<Target>,
}

#[derive(Deserialize)]
struct Target {
    name: String,
    kind: Vec<String>,
    src_path: PathBuf,
    #[serde(default = "yes")]
    test: bool,
    #[serde(default, rename = "required-features")]
    required_features: Vec<String>,
}

fn yes() -> bool {
    true
}

impl Target {
    fn selector(&self) -> Option<Vec<String>> {
        let kind = self.kind.first()?.as_str();
        let mut args = match kind {
            "bin" | "test" | "example" => vec![format!("--{kind}"), self.name.clone()],
            "bench" | "custom-build" => return None,
            _ => vec!["--lib".to_string()],
        };
        if !self.required_features.is_empty() {
            args.extend(["--features".to_string(), self.required_features.join(",")]);
        }
        Some(args)
    }
}

/// A file of a crate.
pub(crate) struct ModuleFile {
    pub modules: Vec<String>,
    /// A `cfg` decides whether its module, or one around it, is this file.
    pub conditional: bool,
    /// The same for `#[cfg(test)]`, which holds in unit tests and not for other crates.
    pub test_only: bool,
}

/// Whether a Rust attribute is `#[cfg(test)]`, and whether it is any other `cfg` or `cfg_attr`.
pub(crate) fn cfg_of(attribute: &str) -> (bool, bool) {
    let body: String = attribute.chars().filter(|c| !c.is_whitespace()).collect();
    let body = body.trim_start_matches('#').trim_start_matches('!').trim_start_matches('[');
    let test = body.starts_with("cfg(test)");
    // A file's own `#![cfg_attr(..)]` turns on lints and features, not the file.
    let other = body.starts_with("cfg(") || body.starts_with("cfg_attr(") && !attribute.starts_with("#!");
    (test, other && !test)
}

fn either(a: (bool, bool), b: (bool, bool)) -> (bool, bool) {
    (a.0 || b.0, a.1 || b.1)
}

/// The files of one crate with their module paths, following `mod` declarations from its root.
pub(crate) fn module_files(project: &Path, root: &Path) -> HashMap<PathBuf, ModuleFile> {
    let mut files = HashMap::new();
    let Some(lang) = crate::lang::by_name("rust") else { return files };
    let mut parser = tree_sitter::Parser::new();
    if parser.set_language(&lang.language()).is_err() {
        return files;
    }
    let dir = root.parent().unwrap_or(root).to_path_buf();
    let mut todo = vec![(root.to_path_buf(), dir, Vec::<String>::new(), (false, false))];
    while let Some((file, dir, modules, held)) = todo.pop() {
        if files.contains_key(&file) || files.len() > 5000 {
            continue;
        }
        if file.metadata().is_ok_and(|m| m.len() > crate::tsindex::MAX_FILE) {
            continue;
        }
        let Some(text) = file
            .strip_prefix(project)
            .ok()
            .and_then(Path::to_str)
            .and_then(|rel| crate::guard::read_text(project, rel, crate::tsindex::MAX_FILE as usize, false))
        else {
            continue;
        };
        let text = text.into_bytes();
        let tree = parser.parse(&text, None);
        let held = tree.as_ref().map_or(held, |tree| {
            let root = tree.root_node();
            let mut cursor = root.walk();
            let own = root.named_children(&mut cursor).filter(|n| n.kind() == "inner_attribute_item");
            own.map(|n| cfg_of(n.utf8_text(&text).unwrap_or(""))).fold(held, either)
        });
        files.insert(file.clone(), ModuleFile { modules: modules.clone(), conditional: held.1, test_only: held.0 });
        let Some(tree) = tree else { continue };
        let mut scopes = vec![(tree.root_node(), dir, modules, held)];
        while let Some((scope, dir, modules, held)) = scopes.pop() {
            let mut at: Option<String> = None;
            let mut chosen = held;
            let mut cursor = scope.walk();
            for node in scope.named_children(&mut cursor) {
                let spelled = node.utf8_text(&text).unwrap_or("");
                if node.kind() == "attribute_item" {
                    let body = spelled.trim_start_matches("#[").trim_start();
                    chosen = either(chosen, cfg_of(spelled));
                    if let Some(value) = body.strip_prefix("path").map(str::trim_start).and_then(|v| v.strip_prefix('=')) {
                        at = value.split('"').nth(1).map(str::to_string);
                    }
                    continue;
                }
                if node.kind().ends_with("_comment") {
                    continue;
                }
                let path = at.take();
                let chosen = std::mem::replace(&mut chosen, held);
                let Some(name) = (node.kind() == "mod_item").then(|| node.child_by_field_name("name")).flatten() else { continue };
                let name = name.utf8_text(&text).unwrap_or("").trim_start_matches("r#").to_string();
                let mut inner = modules.clone();
                inner.push(name.clone());
                if let Some(body) = node.child_by_field_name("body") {
                    scopes.push((body, dir.join(path.as_deref().unwrap_or(&name)), inner, chosen));
                } else if let Some(path) = path {
                    let file = file.parent().unwrap_or(&dir).join(path);
                    let below = file.parent().unwrap_or(&dir).to_path_buf();
                    todo.push((file, below, inner, chosen));
                } else {
                    let flat = dir.join(format!("{name}.rs"));
                    let file = if flat.is_file() { flat } else { dir.join(&name).join("mod.rs") };
                    todo.push((file, dir.join(&name), inner, chosen));
                }
            }
        }
    }
    files
}

/// Where a Rust test file is compiled: the command prefix, the workspace directory and the
/// file's module path.
#[derive(Clone)]
struct RustHome {
    cwd: String,
    args: Vec<String>,
    modules: Vec<String>,
}

struct Planner<'a> {
    root: PathBuf,
    tests: &'a [Test],
    metadata: Vec<(String, Metadata)>,
    crates: HashMap<PathBuf, HashMap<PathBuf, ModuleFile>>,
    homes: HashMap<String, Option<RustHome>>,
    js: HashMap<String, Option<JsHome>>,
    /// Tests that no command can run, by reason.
    left_out: BTreeMap<String, usize>,
}

#[derive(Clone)]
struct JsHome {
    dir: String,
    runner: &'static str,
    /// The command up to the names, runner included.
    exec: Vec<String>,
}

/// The package manager named by the nearest lockfile, as (name, how it runs a local binary).
fn package_manager(root: &Path, dir: &str) -> (&'static str, &'static [&'static str]) {
    for dir in upward(dir) {
        for (lock, name, exec) in [
            ("pnpm-lock.yaml", "pnpm", &["pnpm", "exec"][..]),
            ("yarn.lock", "yarn", &["yarn", "run"]),
            ("bun.lock", "bun", &["bunx", "--no-install"]),
            ("bun.lockb", "bun", &["bunx", "--no-install"]),
            ("package-lock.json", "npm", &["npx", "--no-install"]),
        ] {
            if root.join(join(dir, lock)).is_file() {
                return (name, exec);
            }
        }
    }
    ("npm", &["npx", "--no-install"])
}

/// A manifest of the project, which may hold anything: read like any other repository text.
pub(crate) fn read(root: &Path, rel: &str) -> Option<String> {
    crate::guard::read_text(root, rel, 1 << 20, false)
}

fn package_json(root: &Path, dir: &str) -> Option<serde_json::Value> {
    serde_json::from_str(&read(root, &join(dir, "package.json"))?).ok()
}

fn node_test_script(package: &serde_json::Value) -> bool {
    package["scripts"]["test"].as_str().is_some_and(|script| {
        let mut args = script.split_ascii_whitespace();
        args.next() == Some("node") && args.next() == Some("--test")
    })
}

/// A title as a pattern for `vitest -t` and `jest -t`: placeholders of generated tests match anything.
fn node_test_prefix(package: &serde_json::Value) -> Option<Vec<String>> {
    use crate::toolhook::{Tok, shell_words};
    let script = package["scripts"]["test"].as_str()?;
    let words = shell_words(script)?
        .into_iter()
        .map(|word| match word {
            Tok::Word(word) => Some(word),
            Tok::Op(_) => None,
        })
        .collect::<Option<Vec<_>>>()?;
    let mut args = words.into_iter().skip(2);
    let mut prefix = strings(&["node", "--test", "--test-reporter=tap"]);
    while let Some(arg) = args.next() {
        let (flag, attached) = arg.split_once('=').map_or((arg.as_str(), None), |(flag, val)| (flag, Some(val)));
        match flag {
            "--" => break,
            "--test-reporter" | "--test-concurrency" => {
                if attached.is_none() {
                    args.next()?;
                }
            }
            "--import" | "--require" | "-r" | "--loader" | "--experimental-loader" | "--conditions" | "--test-timeout" => {
                let value = attached.map(str::to_owned).or_else(|| args.next())?;
                if value.starts_with('-') || value.contains(['$', '~', '*', '?']) {
                    return None;
                }
                prefix.extend([flag.to_string(), value]);
            }
            "--enable-source-maps"
            | "--no-warnings"
            | "--experimental-strip-types"
            | "--no-experimental-strip-types"
            | "--experimental-transform-types"
            | "--experimental-test-module-mocks"
                if attached.is_none() =>
            {
                prefix.push(arg)
            }
            _ if !arg.starts_with('-') => {}
            _ => return None,
        }
    }
    Some(prefix)
}

/// The title pattern for each JS runner. Placeholders in generated tests match anything.
fn title_pattern(parts: &[String], runner: &str) -> String {
    static HOLE: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"\$\{[^}]*\}|\$[A-Za-z_#][\w.]*|%[a-zA-Z#%$]").expect("pattern"));
    let part = |title: &String| {
        let mut out = String::new();
        let mut from = 0;
        for hole in HOLE.find_iter(title) {
            out += &regex::escape(&title[from..hole.start()]);
            out += ".*";
            from = hole.end();
        }
        out + &regex::escape(&title[from..])
    };
    // Vitest has joined titles with a space and with ` > `.
    parts.iter().map(part).collect::<Vec<_>>().join(if runner == "node" { " " } else { " (> )?" })
}

/// A quoted title whose escapes are not decoded cannot be matched by name.
fn selectable(test: &Test) -> bool {
    !test.unnamed && !test.parts.iter().any(|part| part.contains('\\') || part.contains('\n'))
}

impl<'a> Planner<'a> {
    fn new(root: &Path, tests: &'a [Test]) -> Self {
        Planner {
            root: std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf()),
            tests,
            metadata: Vec::new(),
            crates: HashMap::new(),
            homes: HashMap::new(),
            js: HashMap::new(),
            left_out: BTreeMap::new(),
        }
    }

    fn leave_out(&mut self, why: impl Into<String>) {
        *self.left_out.entry(why.into()).or_default() += 1;
    }

    /// The index of the workspace that holds the package at `dir`.
    fn workspace(&mut self, dir: &str) -> Option<usize> {
        let manifest = self.root.join(join(dir, "Cargo.toml"));
        let holds = |m: &Metadata| m.packages.iter().any(|p| p.manifest_path == manifest);
        if let Some(i) = self.metadata.iter().position(|(_, m)| holds(m)) {
            return Some(i);
        }
        let out = Command::new("cargo")
            .args(["metadata", "--no-deps", "--format-version", "1"])
            .current_dir(self.root.join(dir))
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        let metadata: Metadata = serde_json::from_slice(&out.stdout).ok()?;
        let cwd = metadata.workspace_root.strip_prefix(&self.root).ok()?.to_str()?.to_string();
        if !holds(&metadata) {
            return None;
        }
        self.metadata.push((cwd, metadata));
        Some(self.metadata.len() - 1)
    }

    fn rust_home(&mut self, path: &str) -> Option<RustHome> {
        if let Some(home) = self.homes.get(path) {
            return home.clone();
        }
        let home = self.find_rust_home(path);
        self.homes.insert(path.to_string(), home.clone());
        home
    }

    fn find_rust_home(&mut self, path: &str) -> Option<RustHome> {
        let dir = upward(parent_dir(path)).find(|d| self.root.join(join(d, "Cargo.toml")).is_file())?.to_string();
        let at = self.workspace(&dir)?;
        let file = self.root.join(path);
        let manifest = self.root.join(join(&dir, "Cargo.toml"));
        let (cwd, metadata) = &self.metadata[at];
        let package = metadata.packages.iter().find(|p| p.manifest_path == manifest)?;
        let mut targets: Vec<(&Target, Vec<String>)> =
            package.targets.iter().filter(|t| t.test).filter_map(|t| Some((t, t.selector()?))).collect();
        // The target whose root this file is, then the library, then the others.
        targets.sort_by_key(|(t, args)| (t.src_path != file, args[0] != "--lib"));
        for (target, selector) in targets {
            let files = self.crates.entry(target.src_path.clone()).or_insert_with(|| module_files(&self.root, &target.src_path));
            if let Some(ModuleFile { modules, .. }) = files.get(&file) {
                let mut args = Vec::new();
                if metadata.packages.len() > 1 {
                    args.extend(["-p".to_string(), package.name.clone()]);
                }
                args.extend(selector);
                return Some(RustHome { cwd: cwd.clone(), args, modules: modules.clone() });
            }
        }
        None
    }

    fn js_home(&mut self, path: &str) -> Option<JsHome> {
        let dir = parent_dir(path).to_string();
        if let Some(home) = self.js.get(&dir) {
            return home.clone();
        }
        let home = upward(&dir)
            .find_map(|d| {
                let json = package_json(&self.root, d)?;
                // A declared Node test script wins over runner dependencies used elsewhere.
                if node_test_script(&json) {
                    return Some(node_test_prefix(&json).filter(|_| on_path("node")).map(|exec| JsHome {
                        dir: d.to_string(),
                        runner: "node",
                        exec,
                    }));
                }
                let has = |name: &str| ["dependencies", "devDependencies"].iter().any(|k| json[k].get(name).is_some());
                // Vite+ brings its own Vitest behind `vp test`.
                let script = json["scripts"]["test"].as_str().unwrap_or("");
                let plus = has("vite-plus") || script.split_ascii_whitespace().take(2).eq(["vp", "test"]);
                let (runner, command) = match ["vitest", "jest"].into_iter().find(|r| has(r)) {
                    Some(runner) => (runner, vec![runner]),
                    None if plus => ("vitest", vec!["vp", "test"]),
                    None => return None,
                };
                let mut exec: Vec<String> = strings(package_manager(&self.root, d).1).into_iter().chain(strings(&command)).collect();
                exec.extend(self.runner_settings(d, script));
                Some(Some(JsHome { dir: d.to_string(), runner, exec }))
            })
            .flatten();
        self.js.insert(dir, home.clone());
        home
    }

    /// The settings file the project's own test script names, also when a Vite+ task holds the script.
    fn runner_settings(&self, dir: &str, script: &str) -> Vec<String> {
        static TASK: LazyLock<regex::Regex> =
            LazyLock::new(|| regex::Regex::new(r#"command:\s*["'`]((?:vp test|vitest|jest)\b[^"'`\n]*)"#).expect("pattern"));
        let task = || {
            let config = ["vite.config.ts", "vite.config.js", "vite.config.mts"].iter().find_map(|f| read(&self.root, &join(dir, f)))?;
            Some(TASK.captures(&config)?[1].to_string())
        };
        let script = if script.contains("test run") || script.contains("vitest") || script.contains("jest") {
            script.to_string()
        } else {
            String::new()
        };
        let named = |script: &str| {
            let mut words = script.split_ascii_whitespace();
            while let Some(word) = words.next() {
                let value = match word.split_once('=') {
                    Some(("--config" | "-c", value)) => Some(value),
                    None if matches!(word, "--config" | "-c") => words.next(),
                    _ => continue,
                };
                return value.filter(|v| !v.contains(['$', '~', '*'])).map(|v| format!("--config={v}"));
            }
            None
        };
        named(&script).or_else(|| named(&task()?)).into_iter().collect()
    }

    /// The build directory and the test task of the module that holds `path`. None for tests that
    /// need a device.
    fn gradle(&self, path: &str) -> Option<(String, Vec<String>)> {
        if path.split('/').any(|part| part == "androidTest") {
            return None;
        }
        let build = |d: &str| ["build.gradle.kts", "build.gradle"].iter().find_map(|f| read(&self.root, &join(d, f)));
        let module = upward(parent_dir(path)).find(|d| build(d).is_some())?;
        let settings = |d: &&str| ["settings.gradle.kts", "settings.gradle"].iter().any(|f| self.root.join(join(d, f)).is_file());
        let home = upward(module).find(settings).unwrap_or(module);
        let text = build(module).unwrap_or_default();
        let task = if text.contains("com.android.") || text.contains("libs.plugins.android") { "testDebugUnitTest" } else { "test" };
        let inner = below(module, home).replace('/', ":");
        let task = if inner.is_empty() { task.to_string() } else { format!(":{inner}:{task}") };
        let wrapper = self.root.join(join(home, "gradlew")).is_file();
        Some((home.to_string(), vec![if wrapper { "./gradlew" } else { "gradle" }.to_string(), task]))
    }

    /// Few commands, since each one may build: grouped by runner, directory and target, the
    /// certain tests first.
    fn commands(&mut self, chosen: &[usize]) -> Vec<Planned> {
        // (certain first, order of appearance) -> the command and its names.
        let mut groups: BTreeMap<(bool, Vec<String>), (Planned, Vec<String>)> = BTreeMap::new();
        for &i in chosen {
            let test = &self.tests[i];
            if test.path.starts_with('-') || test.parts.iter().any(|p| p.starts_with('-')) && !is_js(&test.path) {
                self.leave_out("a name that starts with `-` could be read as an option");
                continue;
            }
            let family = crate::lang::for_path(&test.path).map_or("", |l| l.family);
            // The arguments before the names identify the group, with how the names are given.
            let (runner, cwd, prefix, mode, name) = match family {
                "rust" => {
                    let Some(home) = self.rust_home(&test.path) else {
                        self.leave_out("no Cargo test target compiles their file");
                        continue;
                    };
                    let name = home.modules.iter().chain(&test.parts).cloned().collect::<Vec<_>>().join("::");
                    let mut prefix = strings(&["cargo", "test"]);
                    prefix.extend(home.args);
                    ("cargo", home.cwd, prefix, if test.generated { "filter" } else { "exact" }, name)
                }
                "go" => {
                    let dir = parent_dir(&test.path);
                    let Some(module) = upward(dir).find(|d| self.root.join(join(d, "go.mod")).is_file()) else {
                        self.leave_out("no go.mod above their file");
                        continue;
                    };
                    let package = below(dir, module);
                    let package = if package.is_empty() { ".".to_string() } else { format!("./{package}") };
                    ("go", module.to_string(), vec!["go".into(), "test".into(), package], "run", regex::escape(&test.name))
                }
                "python" => {
                    let dir = upward(parent_dir(&test.path)).find(|d| is_python_root(&self.root, d)).unwrap_or("");
                    let prefix = pytest(&self.root, dir);
                    ("pytest", dir.to_string(), prefix, "ids", format!("{}::{}", below(&test.path, dir), test.name))
                }
                "swift" => {
                    let Some(dir) = upward(parent_dir(&test.path)).find(|d| self.root.join(join(d, "Package.swift")).is_file()) else {
                        self.leave_out("no Package.swift above their file");
                        continue;
                    };
                    ("swift", dir.to_string(), strings(&["swift", "test"]), "swift", regex::escape(&test.name))
                }
                "jvm" => {
                    let Some((cwd, prefix)) = self.gradle(&test.path) else {
                        self.leave_out("no Gradle build above their file runs them on this computer");
                        continue;
                    };
                    let text = read(&self.root, &test.path).unwrap_or_default();
                    let package = text.lines().find_map(|l| l.trim().strip_prefix("package ")).map(|p| p.trim().trim_end_matches(';'));
                    let name = package.map_or(test.name.clone(), |package| format!("{package}.{}", test.name));
                    ("gradle", cwd, prefix, "gradle", name)
                }
                _ => {
                    let Some(home) = self.js_home(&test.path) else {
                        self.leave_out("no available vitest, jest or Node test runner in package.json");
                        continue;
                    };
                    let prefix = home.exec;
                    let file = below(&test.path, &home.dir).to_string();
                    if file.starts_with('-') {
                        self.leave_out("a name that starts with `-` could be read as an option");
                        continue;
                    }
                    let mode = if selectable(test) { "titles" } else { "files" };
                    (home.runner, home.dir, prefix, mode, format!("{file}\0{}", title_pattern(&test.parts, home.runner)))
                }
            };
            let mut key: Vec<String> = [cwd.clone(), mode.into()].into_iter().chain(prefix.iter().cloned()).collect();
            if runner == "node" {
                // A name pattern applies to every file in the command.
                key.push(name.split_once('\0').expect("JS test").0.to_string());
            }
            let group = groups
                .entry((test.certainty != Certainty::Certain, key))
                .or_insert_with(|| (Planned { runner, cwd: shown_dir(&cwd), argv: prefix, tests: None, members: Vec::new() }, Vec::new()));
            group.0.members.push(i);
            group.1.push(name);
        }
        let mut out = Vec::new();
        for ((_, key), (planned, names)) in groups {
            for (members, names) in planned.members.chunks(NAMES_MAX).zip(names.chunks(NAMES_MAX)) {
                let mut argv = planned.argv.clone();
                if planned.runner == "node" {
                    if key[1] == "titles" {
                        let titles: BTreeSet<_> = names.iter().filter_map(|name| name.split_once('\0').map(|pair| pair.1)).collect();
                        let titles = titles.into_iter().collect::<Vec<_>>().join("|");
                        argv.push(format!("--test-name-pattern=^({titles})$"));
                    }
                    argv.extend(["--".into(), key.last().expect("node test file").clone()]);
                    out.push(Planned { argv, tests: Some(members.len()), members: members.to_vec(), ..planned.clone() });
                    continue;
                }
                let titled = |argv: &mut Vec<String>| {
                    let pairs: Vec<(&str, &str)> = names.iter().filter_map(|n| n.split_once('\0')).collect();
                    let files: BTreeSet<&str> = pairs.iter().map(|p| p.0).collect();
                    // After an option, Vitest reads `run` as a file filter.
                    let at = argv.iter().position(|a| a.starts_with("--config=")).unwrap_or(argv.len());
                    argv.splice(at..at, strings(if planned.runner == "jest" { &["--runTestsByPath"] } else { &["run"] }));
                    argv.extend(files.into_iter().map(str::to_string));
                    let titles: BTreeSet<&str> = pairs.iter().map(|p| p.1).collect();
                    titles.into_iter().collect::<Vec<_>>().join("|")
                };
                match key[1].as_str() {
                    "exact" => argv.extend(strings(&["--", "--exact"]).into_iter().chain(names.iter().cloned())),
                    "filter" => argv.extend(std::iter::once("--".to_string()).chain(names.iter().cloned())),
                    "run" => argv.splice(2..2, ["-run".to_string(), format!("^({})$", names.join("|"))]).for_each(drop),
                    "ids" => argv.extend(names.iter().cloned()),
                    "swift" => argv.extend(["--filter".to_string(), format!("[.]({})([(].*)?$", names.join("|"))]),
                    "gradle" => argv.extend(names.iter().flat_map(|name| ["--tests".to_string(), name.clone()])),
                    "titles" => {
                        let titles = titled(&mut argv);
                        argv.extend(["-t".to_string(), format!("^\\s*({titles})$")]);
                    }
                    _ => drop(titled(&mut argv)),
                }
                out.push(Planned { argv, tests: Some(members.len()), members: members.to_vec(), ..planned.clone() });
            }
        }
        out
    }
}

/// Commands that run whole test files, and how many of the files no command runs. A runner gets no
/// list when it would hold every test file of its directory.
fn file_commands(root: &Path, files: &BTreeSet<String>, every: &BTreeSet<String>) -> (Vec<Planned>, usize) {
    let mut planner = Planner::new(root, &[]);
    let mut homes = |path: &str| -> Option<(&'static str, String, Vec<String>, Vec<String>)> {
        Some(match crate::lang::for_path(path)?.family {
            "rust" => {
                let mut home = planner.rust_home(path)?;
                let package = if home.args[0] == "-p" { 2 } else { 0 };
                let target = home.args.split_off(package);
                ("cargo", home.cwd, strings(&["cargo", "test"]).into_iter().chain(home.args).collect(), target)
            }
            "go" => {
                let dir = parent_dir(path);
                let module = upward(dir).find(|d| root.join(join(d, "go.mod")).is_file())?;
                let package = below(dir, module);
                let package = if package.is_empty() { ".".to_string() } else { format!("./{package}") };
                ("go", module.to_string(), strings(&["go", "test"]), vec![package])
            }
            "python" => {
                let dir = upward(parent_dir(path)).find(|d| is_python_root(root, d)).unwrap_or("");
                ("pytest", dir.to_string(), pytest(root, dir), vec![below(path, dir).to_string()])
            }
            "swift" => {
                let dir = upward(parent_dir(path)).find(|d| root.join(join(d, "Package.swift")).is_file())?;
                ("swift", dir.to_string(), strings(&["swift", "test"]), Vec::new())
            }
            "jvm" => {
                let (cwd, prefix) = planner.gradle(path)?;
                ("gradle", cwd, prefix, Vec::new())
            }
            _ => {
                let home = planner.js_home(path)?;
                let mut exec = home.exec;
                // After an option, Vitest reads `run` as a file filter.
                let at = exec.iter().position(|a| a.starts_with("--config=")).unwrap_or(exec.len());
                match home.runner {
                    "vitest" => exec.insert(at, "run".into()),
                    "jest" => exec.push("--runTestsByPath".into()),
                    _ => exec.push("--".into()),
                }
                (home.runner, home.dir.clone(), exec, vec![below(path, &home.dir).to_string()])
            }
        })
    };
    struct Group {
        runner: &'static str,
        targets: BTreeSet<Vec<String>>,
        whole: bool,
    }
    let mut groups: BTreeMap<(String, Vec<String>), Group> = BTreeMap::new();
    let mut without = 0;
    for path in files {
        match homes(path) {
            Some((runner, cwd, prefix, target)) if !path.starts_with('-') => {
                let group = groups.entry((cwd, prefix)).or_insert_with(|| Group { runner, targets: BTreeSet::new(), whole: true });
                group.targets.insert(target);
            }
            _ => without += 1,
        }
    }
    for path in every.difference(files) {
        if let Some((_, cwd, prefix, target)) = homes(path)
            && let Some(group) = groups.get_mut(&(cwd, prefix))
        {
            group.whole &= group.targets.contains(&target);
        }
    }
    let commands = groups.into_iter().map(|((cwd, mut argv), Group { runner, targets, whole })| {
        match (runner, whole) {
            ("go", true) => argv.push("./...".into()),
            // Settings from another directory can hold for more tests than this one's.
            ("vitest" | "pytest", true) if !argv.iter().any(|a| a.starts_with("--config=")) => {}
            _ => argv.extend(targets.into_iter().flatten()),
        }
        Planned { runner, cwd: shown_dir(&cwd), argv, tests: None, members: Vec::new() }
    });
    (commands.collect(), without)
}

fn is_js(path: &str) -> bool {
    crate::lang::for_path(path).is_some_and(|l| l.family == "js")
}

/// A directory pytest takes as its root: the one with its settings.
fn is_python_root(root: &Path, dir: &str) -> bool {
    ["pytest.ini", "pyproject.toml", "setup.cfg", "tox.ini", "setup.py"].iter().any(|f| root.join(join(dir, f)).is_file())
}

/// How the project runs pytest: through uv or Poetry when it locks with them, else its own virtual
/// environment, else the one on PATH.
fn pytest(root: &Path, dir: &str) -> Vec<String> {
    for d in upward(dir) {
        if root.join(join(d, "uv.lock")).is_file() {
            return strings(&["uv", "run", "--frozen", "pytest"]);
        }
        if root.join(join(d, "poetry.lock")).is_file() {
            return strings(&["poetry", "run", "pytest"]);
        }
    }
    let own = [".venv/bin/pytest", "venv/bin/pytest"].into_iter().find(|p| root.join(join(dir, p)).is_file());
    strings(&[own.unwrap_or("pytest")])
}

/// The runner names of the selected tests, their commands, and what no command can run.
fn plan(root: &Path, found: &mut Selection, certain_only: bool, max: Option<usize>) -> Vec<Planned> {
    let mut chosen: Vec<usize> = (0..found.tests.len()).collect();
    chosen.sort_by_key(|&i| (std::cmp::Reverse(found.tests[i].certainty), i));
    if certain_only {
        chosen.retain(|&i| found.tests[i].certainty == Certainty::Certain);
        let guessed = found.tests.len() - chosen.len();
        if guessed > 0 {
            found.notes.push(format!("--certain leaves out {guessed} guessed tests."));
        }
    }
    if let Some(max) = max.filter(|&max| max < chosen.len()) {
        found.notes.push(format!("--max leaves out {} of {} tests.", chosen.len() - max, chosen.len()));
        chosen.truncate(max);
    }
    let mut planner = Planner::new(root, &found.tests);
    let commands = planner.commands(&chosen);
    let runners: Vec<Option<&'static str>> = found
        .tests
        .iter()
        .map(|t| match crate::lang::for_path(&t.path).map(|l| l.family) {
            Some("rust") => Some("cargo"),
            Some("go") => Some("go"),
            Some("python") => Some("pytest"),
            Some("swift") => Some("swift"),
            Some("jvm") => Some("gradle"),
            _ => planner.js_home(&t.path).map(|h| h.runner),
        })
        .collect();
    let left_out = std::mem::take(&mut planner.left_out);
    for (test, runner) in found.tests.iter_mut().zip(runners) {
        test.runner = runner;
    }
    for (why, n) in &left_out {
        found.doubts.push(format!("{n} selected test{} no command: {why}", if *n == 1 { " has" } else { "s have" }));
    }
    for (why, n) in left_out {
        found.notes.push(format!("{n} selected test{} no command: {why}.", if n == 1 { " has" } else { "s have" }));
    }
    found.complete &= found.notes.is_empty();
    commands
}

/// The project's full test commands, from its manifests.
pub(crate) fn full_suite(c: &Connection, p: &Project) -> Result<Vec<Planned>> {
    const NOT_PROJECTS: &[&str] = &["node_modules", "vendor", "third_party", "fixtures", "testdata", "__fixtures__"];
    let mut q = c.prepare_cached("SELECT path FROM node WHERE project_id = ?1 AND kind = 'file' ORDER BY path")?;
    let mut manifests: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
    let mut python = false;
    for path in q.query_map(params![p.id], |r| r.get::<_, String>(0))? {
        let path = path?;
        let file = path.rsplit('/').next().unwrap_or(&path);
        let dir = parent_dir(&path);
        python |= file.ends_with(".py") && (file.starts_with("test_") || file.ends_with("_test.py"));
        if dir.split('/').any(|part| NOT_PROJECTS.contains(&part)) || !p.root.join(&path).is_file() {
            continue;
        }
        let text = || read(&p.root, &path).unwrap_or_default();
        let kind = match file {
            "Cargo.toml" => "cargo",
            "go.mod" => "go",
            "Package.swift" => "swift",
            "settings.gradle" | "settings.gradle.kts" | "build.gradle" | "build.gradle.kts" => "gradle",
            "package.json" if test_script(&p.root, dir) => "js",
            "pytest.ini" => "pytest",
            "pyproject.toml" if text().contains("[tool.pytest") => "pytest",
            "setup.cfg" if text().contains("[tool:pytest]") => "pytest",
            "tox.ini" if text().contains("[pytest]") => "pytest",
            _ => continue,
        };
        manifests.entry(kind).or_default().insert(dir.to_string());
    }
    if python && !manifests.contains_key("pytest") {
        manifests.entry("pytest").or_default().insert(String::new());
    }
    let mut out = Vec::new();
    for (kind, dirs) in &manifests {
        for dir in dirs {
            // `go test ./...` stops at a nested module; the other runners cover what is below them.
            if *kind != "go" && !dir.is_empty() && upward(parent_dir(dir)).any(|d| dirs.contains(d)) {
                continue;
            }
            let (runner, argv) = match *kind {
                "cargo" => {
                    let manifest = read(&p.root, &join(dir, "Cargo.toml")).unwrap_or_default();
                    let workspace = manifest.lines().any(|l| l.trim_start().starts_with("[workspace"));
                    ("cargo", strings(if workspace { &["cargo", "test", "--workspace"] } else { &["cargo", "test"] }))
                }
                "go" => ("go", strings(&["go", "test", "./..."])),
                "swift" => ("swift", strings(&["swift", "test"])),
                "gradle" => {
                    let wrapper = p.root.join(join(dir, "gradlew")).is_file();
                    ("gradle", strings(&[if wrapper { "./gradlew" } else { "gradle" }, "test"]))
                }
                "pytest" => ("pytest", pytest(&p.root, dir)),
                _ => {
                    let manager = package_manager(&p.root, dir).0;
                    (manager, strings(&[manager, "run", "test"]))
                }
            };
            out.push(Planned { runner, cwd: shown_dir(dir), argv, tests: None, members: Vec::new() });
        }
    }
    Ok(out)
}

/// Whether `package.json` has a test script other than npm's placeholder.
fn test_script(root: &Path, dir: &str) -> bool {
    package_json(root, dir).is_some_and(|json| {
        (!node_test_script(&json) || on_path("node"))
            && json["scripts"]["test"].as_str().is_some_and(|script| !script.contains("no test specified"))
    })
}

// ---- running ----

#[derive(Debug, Clone, Copy)]
struct Wanted {
    jobs: usize,
    memory: u64,
    timeout: Duration,
}

fn cores() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get())
}

fn parse_size(text: &str) -> Option<u64> {
    let digits = text.trim_end_matches(|c: char| c.is_ascii_alphabetic());
    let unit = match text[digits.len()..].to_ascii_uppercase().as_str() {
        "" | "B" => 1,
        "K" | "KB" | "KIB" => 1 << 10,
        "M" | "MB" | "MIB" => 1 << 20,
        "G" | "GB" | "GIB" => 1 << 30,
        _ => return None,
    };
    digits.parse::<u64>().ok()?.checked_mul(unit).filter(|&n| n > 0)
}

fn on_path(program: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join(program).is_file()))
}

/// Systemd's user manager can cap CPU and memory only when it was given both controllers.
fn systemd_works() -> bool {
    if !cfg!(target_os = "linux") || !on_path("systemd-run") {
        return false;
    }
    let uid = unsafe { libc::getuid() };
    let controllers = format!("/sys/fs/cgroup/user.slice/user-{uid}.slice/user@{uid}.service/cgroup.controllers");
    let controllers = std::fs::read_to_string(controllers).unwrap_or_default();
    ["cpu", "memory"].iter().all(|want| controllers.split_whitespace().any(|have| have == *want))
        && Command::new("systemd-run")
            .args(["--user", "--scope", "--quiet", "--collect", "-p", "MemoryMax=64M", "-p", "RuntimeMaxSec=10", "--", "true"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
}

/// `argv` with the runner's own worker flags.
fn with_workers(planned: &Planned, jobs: usize) -> Vec<String> {
    let mut argv = planned.argv.clone();
    let n = jobs.to_string();
    match planned.runner {
        "cargo" => {
            if let Some(i) = argv.iter().position(|a| a == "--") {
                argv.insert(i + 1, format!("--test-threads={n}"));
            }
            argv.splice(2..2, ["-j".to_string(), n]).for_each(drop);
        }
        // `-v` names each test, which shows that the selected ones exist in this build.
        "go" => {
            let verbose = planned.tests.map(|_| "-v".to_string());
            argv.splice(2..2, verbose.into_iter().chain(["-p".to_string(), n.clone(), "-parallel".to_string(), n])).for_each(drop);
        }
        "swift" => argv.splice(2..2, ["--jobs".to_string(), n]).for_each(drop),
        "gradle" => argv.push(format!("--max-workers={n}")),
        "node" => argv.insert(2, format!("--test-concurrency={n}")),
        "vitest" | "jest" => argv.push(format!("--maxWorkers={n}")),
        _ => {}
    }
    argv
}

fn worker_env(jobs: usize) -> Vec<(&'static str, String)> {
    let n = jobs.to_string();
    let mut env: Vec<(&str, String)> = [
        "CARGO_BUILD_JOBS",
        "RUST_TEST_THREADS",
        "RAYON_NUM_THREADS",
        "GOMAXPROCS",
        "PYTEST_XDIST_AUTO_NUM_WORKERS",
        "VITEST_MAX_THREADS",
        "VITEST_MAX_FORKS",
        "VITEST_MAX_WORKERS",
    ]
    .into_iter()
    .map(|k| (k, n.clone()))
    .collect();
    // Vitest refuses a maximum below its default minimum.
    env.extend([("VITEST_MIN_THREADS", "1".into()), ("VITEST_MIN_FORKS", "1".into())]);
    env.extend([("NO_COLOR", "1".into()), ("CARGO_TERM_COLOR", "never".into())]);
    env
}

/// The kept end of a command's output, and the test counts seen in all of it.
#[derive(Default)]
struct Output {
    kept: Vec<u8>,
    cut: bool,
    count: Option<u64>,
    node_passed: BTreeSet<String>,
}

/// Room for a secret to be whole before the tail is cut to [`TAIL`].
const KEPT: usize = 4 * TAIL;

impl Output {
    fn add(&mut self, bytes: &[u8]) {
        self.kept.extend_from_slice(bytes);
        if self.kept.len() > 2 * KEPT {
            self.kept.drain(..self.kept.len() - KEPT);
            self.cut = true;
        }
    }

    fn tail(&self, root: &Path) -> String {
        let text = plain(&String::from_utf8_lossy(&self.kept));
        let mut text = if self.cut { text.split_once('\n').map_or("", |(_, rest)| rest).to_string() } else { text };
        text = text.replace(&*root.to_string_lossy(), ".");
        if let Some(home) = std::env::var("HOME").ok().filter(|h| h.len() > 1) {
            text = text.replace(&home, "~");
        }
        let text = crate::redact::redact(&text);
        if text.len() <= TAIL {
            return text;
        }
        let from = (text.len() - TAIL..).find(|&i| text.is_char_boundary(i)).unwrap_or(text.len());
        let end = &text[from..];
        end.split_once('\n').map_or(end, |(_, rest)| rest).to_string()
    }
}

/// `text` without terminal control sequences.
fn plain(text: &str) -> String {
    static CONTROL: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new("\x1b\\[[0-9;?]*[A-Za-z]|\r").expect("pattern"));
    CONTROL.replace_all(text, "").into_owned()
}

/// Tests one line of a runner's output reports as passed or failed.
fn tests_in(line: &str) -> Option<u64> {
    static CARGO: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"^test result: .* (\d+) passed; (\d+) failed;").expect("pattern"));
    static COUNTS: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"(\d+) (?:passed|failed|errors?|xfailed|xpassed)\b").expect("pattern"));
    static PYTEST: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r" in \d+\.\d+s\b").expect("pattern"));
    static JS: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"^\s*Tests:?\s+\d").expect("pattern"));
    if let Some(found) = CARGO.captures(line) {
        return Some(found[1].parse::<u64>().ok()? + found[2].parse::<u64>().ok()?);
    }
    if line.starts_with("--- PASS: ") || line.starts_with("--- FAIL: ") {
        return Some(1);
    }
    if line.contains("[no tests to run]") || line.contains("[no test files]") || line.contains("no tests ran") {
        return Some(0);
    }
    (JS.is_match(line) || PYTEST.is_match(line)).then(|| COUNTS.captures_iter(line).filter_map(|c| c[1].parse::<u64>().ok()).sum())
}

struct NodeOutput {
    file: PathBuf,
    cwd: PathBuf,
    wanted: BTreeSet<String>,
    parents: BTreeMap<usize, String>,
    passed: BTreeSet<String>,
    empty_files: u64,
    tail: VecDeque<String>,
}

impl NodeOutput {
    fn line(&mut self, line: &str) {
        if !line.is_empty() {
            if self.tail.len() == 8 {
                self.tail.pop_front();
            }
            self.tail.push_back(line.to_string());
        }
        let text = line.trim_start_matches(' ');
        let indent = line.len() - text.len();
        if let Some(name) = text.strip_prefix("# Subtest: ") {
            self.parents.insert(indent, name.replace(r"\#", "#"));
        } else if let Some((index, title)) = text.strip_prefix("ok ").and_then(|result| result.split_once(" - "))
            && index.parse::<u64>().is_ok()
            && !title.contains(" # ")
        {
            // Node reports a passing file when the filter matches none of its tests.
            if indent == 0 && (Path::new(title) == self.file || self.cwd.join(title) == self.file) {
                self.empty_files += 1;
                return;
            }
            let title = title.replace(r"\#", "#");
            let qualified = self
                .parents
                .range(..indent)
                .map(|(_, parent)| parent.as_str())
                .chain(std::iter::once(title.as_str()))
                .collect::<Vec<_>>()
                .join(" ");
            if self.wanted.contains(&qualified) {
                self.passed.insert(qualified);
            }
        }
    }

    fn count(&mut self) -> Option<u64> {
        let [.., pass, fail, cancelled, skipped, todo, duration] = self.tail.make_contiguous() else { return None };
        if !cancelled.starts_with("# cancelled ")
            || !skipped.starts_with("# skipped ")
            || !todo.starts_with("# todo ")
            || !duration.starts_with("# duration_ms ")
        {
            return None;
        }
        let pass: u64 = pass.strip_prefix("# pass ")?.parse().ok()?;
        let fail: u64 = fail.strip_prefix("# fail ")?.parse().ok()?;
        Some(pass.saturating_add(fail).saturating_sub(self.empty_files))
    }
}

fn read_output(
    mut from: impl Read + Send + 'static,
    into: Arc<Mutex<Output>>,
    mut node: Option<NodeOutput>,
    count_tests: bool,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut buffer = [0u8; 8192];
        let mut line: Vec<u8> = Vec::new();
        while let Ok(n) = from.read(&mut buffer) {
            let mut counts = Vec::new();
            let mut count_line = |bytes: &[u8]| {
                let line = plain(&String::from_utf8_lossy(bytes));
                let line = line.trim_end();
                if let Some(node) = &mut node {
                    node.line(line);
                } else if count_tests {
                    counts.extend(tests_in(line));
                }
            };
            for part in buffer[..n].split_inclusive(|b| *b == b'\n') {
                if line.len() < 8192 {
                    line.extend_from_slice(part);
                }
                if part.ends_with(b"\n") {
                    count_line(&line);
                    line.clear();
                }
            }
            if n == 0 {
                count_line(&line);
            }
            let mut out = into.lock().unwrap_or_else(|e| e.into_inner());
            out.add(&buffer[..n]);
            if !counts.is_empty() {
                out.count = Some(out.count.unwrap_or(0) + counts.iter().sum::<u64>());
            }
            if n == 0 {
                if let Some(mut node) = node {
                    out.count = node.count();
                    out.node_passed = node.passed;
                }
                return;
            }
        }
    })
}
static INTERRUPTED: AtomicBool = AtomicBool::new(false);

extern "C" fn interrupt(_: libc::c_int) {
    INTERRUPTED.store(true, Ordering::Relaxed);
}

/// The command runs in its own process group, so a Ctrl-C reaches it only through this process.
fn catch_interrupts() {
    let handler = interrupt as extern "C" fn(libc::c_int) as libc::sighandler_t;
    for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        unsafe { libc::signal(signal, handler) };
    }
}

enum Ended {
    Exited(std::process::ExitStatus),
    TimedOut,
}

/// The child has ended but is not reaped, so its process group id is still ours to signal.
fn has_ended(child: &Child) -> bool {
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    let done = unsafe { libc::waitid(libc::P_PID, child.id() as libc::id_t, &mut info, libc::WEXITED | libc::WNOHANG | libc::WNOWAIT) };
    done == 0 && info.si_signo == libc::SIGCHLD
}

struct Runner {
    root: PathBuf,
    limits: Limits,
    scopes: usize,
}

impl Runner {
    fn wrap(&mut self, argv: &[String], left: Duration) -> (Vec<String>, Option<String>) {
        let mut full = Vec::new();
        let mut unit = None;
        if let Some(memory) = self.limits.memory_bytes {
            self.scopes += 1;
            let name = format!("fox-tests-{}-{}.scope", std::process::id(), self.scopes);
            full.extend(strings(&["systemd-run", "--user", "--scope", "--quiet", "--collect"]));
            full.push(format!("--unit={name}"));
            for property in [
                format!("CPUQuota={}%", self.limits.jobs * 100),
                "CPUWeight=10".into(),
                format!("MemoryMax={memory}"),
                "MemorySwapMax=0".into(),
                format!("TasksMax={TASKS_MAX}"),
                // Ends the scope even when fox itself is killed.
                format!("RuntimeMaxSec={}", left.as_secs() + 30),
            ] {
                full.extend(["-p".to_string(), property]);
            }
            full.push("--".into());
            unit = Some(name);
        }
        full.extend(strings(&["nice", "-n", "19"]));
        if cfg!(target_os = "linux") && on_path("ionice") {
            full.extend(strings(&["ionice", "-c3"]));
        }
        full.extend(argv.iter().cloned());
        (full, unit)
    }

    fn run(&mut self, planned: &Planned, deadline: Instant, tests: &[Test]) -> Result<(Ran, Ended, BTreeSet<String>)> {
        let argv = with_workers(planned, self.limits.jobs);
        let started = Instant::now();
        let (full, unit) = self.wrap(&argv, deadline.saturating_duration_since(started));
        let mut command = Command::new(&full[0]);
        let cwd = self.root.join(&planned.cwd);
        command
            .args(&full[1..])
            .current_dir(&cwd)
            .envs(worker_env(self.limits.jobs))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);
        if is_js_runner(planned.runner) {
            // No watch mode, and no new snapshots written into the checkout.
            command.env("CI", "true");
        }
        #[cfg(target_os = "linux")]
        unsafe {
            command.pre_exec(|| {
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
                Ok(())
            });
        }
        let mut child = command.spawn().with_context(|| format!("cannot run {}", full[0]))?;
        let group = child.id() as libc::pid_t;
        let output = Arc::new(Mutex::new(Output::default()));
        let node = (planned.runner == "node").then(|| {
            let cwd = cwd.canonicalize().unwrap_or(cwd);
            NodeOutput {
                file: cwd.join(argv.last().expect("node test file")),
                cwd,
                wanted: planned
                    .members
                    .iter()
                    .map(|&i| &tests[i])
                    .filter(|test| selectable(test))
                    .map(|test| test.parts.join(" "))
                    .collect(),
                parents: BTreeMap::new(),
                passed: BTreeSet::new(),
                empty_files: 0,
                tail: VecDeque::with_capacity(8),
            }
        });
        let readers = [
            read_output(child.stdout.take().expect("piped stdout"), output.clone(), node, true),
            read_output(child.stderr.take().expect("piped stderr"), output.clone(), None, planned.runner != "node"),
        ];
        let mut timed_out = false;
        while !has_ended(&child) {
            timed_out = Instant::now() >= deadline;
            if timed_out || INTERRUPTED.load(Ordering::Relaxed) {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        // Also sweeps what an ended command left running in its group.
        unsafe { libc::kill(-group, libc::SIGKILL) };
        let interrupted = INTERRUPTED.load(Ordering::Relaxed);
        if let Some(unit) = unit.filter(|_| timed_out || interrupted) {
            let _ = Command::new("systemctl")
                .args(["--user", "kill", "--signal=SIGKILL", &unit])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        let status = child.wait()?;
        if interrupted {
            bail!("interrupted; the running test command was stopped");
        }
        // A process that left the group may hold the pipes open; its output does not matter.
        let grace = Instant::now() + Duration::from_secs(2);
        while readers.iter().any(|r| !r.is_finished()) && Instant::now() < grace {
            std::thread::sleep(Duration::from_millis(5));
        }
        let mut output = output.lock().unwrap_or_else(|e| e.into_inner());
        let ran = Ran {
            argv,
            exit_code: if timed_out { None } else { status.code() },
            seconds: seconds(started.elapsed()),
            tests: output.count,
            output_tail: output.tail(&self.root),
        };
        Ok((ran, if timed_out { Ended::TimedOut } else { Ended::Exited(status) }, std::mem::take(&mut output.node_passed)))
    }
}

fn is_js_runner(runner: &str) -> bool {
    matches!(runner, "node" | "vitest" | "jest" | "npm" | "pnpm" | "yarn" | "bun")
}

fn seconds(d: Duration) -> f64 {
    (d.as_secs_f64() * 10.0).round() / 10.0
}

/// One run at a time on this machine; a second one waits, up to its own time limit.
fn lock_runs(wait: Duration) -> Result<std::fs::File> {
    let dir = db::home().join("locks");
    std::fs::create_dir_all(&dir)?;
    let lock = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(dir.join("tests.lock"))?;
    let until = Instant::now() + wait;
    let mut told = false;
    loop {
        match lock.try_lock() {
            Ok(()) => return Ok(lock),
            Err(std::fs::TryLockError::WouldBlock) if Instant::now() < until => {
                if !told {
                    eprintln!("fox: another test run is active; waiting for it to end");
                    told = true;
                }
                std::thread::sleep(Duration::from_millis(200));
            }
            Err(std::fs::TryLockError::WouldBlock) => bail!("another fox tests run is still active after {} seconds", wait.as_secs()),
            Err(std::fs::TryLockError::Error(e)) => return Err(e.into()),
        }
    }
}

struct Finished {
    run: Run,
    passed: BTreeSet<TestId>,
    failed: BTreeSet<TestId>,
    notes: Vec<String>,
}

fn execute(p: &Project, commands: &[Planned], tests: &[Test], wanted: Wanted) -> Result<Finished> {
    for program in commands.iter().filter_map(|c| c.argv.first()) {
        if !program.contains('/') && !on_path(program) {
            bail!("cannot run the tests: {program} is not on PATH");
        }
    }
    let systemd = !commands.is_empty() && systemd_works();
    let limits = Limits {
        jobs: wanted.jobs,
        memory_bytes: systemd.then_some(wanted.memory),
        timeout_seconds: wanted.timeout.as_secs(),
        enforced_by: if systemd { "systemd" } else { "nice" }.into(),
    };
    let mut notes = Vec::new();
    if !systemd && !commands.is_empty() {
        notes
            .push("No systemd user session enforces limits here, so memory is not capped; the job limits and a low priority apply.".into());
    }
    let tree = crate::gitsnap::tree_id(&p.root);
    let mut runner = Runner { root: std::fs::canonicalize(&p.root)?, limits, scopes: 0 };
    catch_interrupts();
    let started = Instant::now();
    let deadline = started + wanted.timeout;
    let mut results: Vec<Ran> = Vec::new();
    let (mut passed, mut failed) = (BTreeSet::new(), BTreeSet::new());
    let mut status = Status::NothingToRun;
    let mut slowest = Duration::ZERO;
    for (i, planned) in commands.iter().enumerate() {
        let left = commands.len() - i;
        // After a failure the rest still runs when it looks sure to fit in the time limit.
        if status == Status::Failed && slowest * left as u32 > deadline.saturating_duration_since(Instant::now()) {
            notes.push(format!("{left} command{} did not run after the failure.", if left == 1 { "" } else { "s" }));
            break;
        }
        let begun = Instant::now();
        let (ran, ended, node_passed) = runner.run(planned, deadline, tests)?;
        slowest = slowest.max(begun.elapsed());
        let ids = || planned.members.iter().map(|&i| TestId { path: tests[i].path.clone(), name: tests[i].name.clone() });
        let count = ran.tests;
        let shown = ran.argv.iter().take(4).cloned().collect::<Vec<_>>().join(" ");
        results.push(ran);
        match ended {
            Ended::TimedOut => {
                status = Status::TimedOut;
                notes.push(format!(
                    "Stopped at the time limit of {} seconds during `{shown}`; {} not run. --timeout SECS sets a longer limit.",
                    wanted.timeout.as_secs(),
                    match left - 1 {
                        0 => "no later command was".to_string(),
                        1 => "1 later command was".to_string(),
                        n => format!("{n} later commands were"),
                    }
                ));
                break;
            }
            // pytest exits 5 when it collected nothing.
            Ended::Exited(exit) if exit.success() || planned.runner == "pytest" && exit.code() == Some(5) => {
                let ran_any = exit.success() && count != Some(0) && (planned.runner != "node" || count.is_some());
                if ran_any && status == Status::NothingToRun {
                    status = Status::Passed;
                }
                if planned.runner == "node" && ran_any {
                    let verified: Vec<_> = planned
                        .members
                        .iter()
                        .copied()
                        .filter(|&i| node_passed.contains(&tests[i].parts.join(" ")))
                        .map(|i| TestId { path: tests[i].path.clone(), name: tests[i].name.clone() })
                        .collect();
                    if verified.len() < planned.members.len() {
                        notes.push(format!("`{shown}` confirmed {} of {} selected tests by name.", verified.len(), planned.members.len()));
                    }
                    passed.extend(verified);
                    continue;
                }
                match (planned.tests, count) {
                    (Some(want), Some(got)) if got < want as u64 => notes.push(format!(
                        "`{shown}` ran {got} of {want} selected tests; the others are ignored, skipped or not in this build."
                    )),
                    (Some(_), None) => notes.push(format!("The output of `{shown}` does not say how many tests ran.")),
                    (Some(_), Some(_)) => passed.extend(ids()),
                    (None, _) => {}
                }
            }
            Ended::Exited(exit) => {
                status = Status::Failed;
                failed.extend(ids());
                if exit.code().is_none() {
                    notes.push(format!("A signal ended `{shown}`; the memory cap can be the cause."));
                }
            }
        }
    }
    let run = Run { status, seconds: seconds(started.elapsed()), at: crate::handoff::iso(db::now()), tree, limits: runner.limits, results };
    Ok(Finished { run, passed, failed, notes })
}

// ---- the verb ----

#[derive(Serialize)]
struct Answer<'a> {
    version: u8,
    target: &'a str,
    base: Option<&'a str>,
    base_ref: Option<&'a str>,
    tests: &'a [Test],
    uncovered: &'a [Uncovered],
    commands: &'a [Planned],
    full_suite: &'a [Planned],
    run: Option<&'a Run>,
    coverage: Coverage<'a>,
    stale: bool,
    full_run: &'a FullRun,
    wider: Option<&'a Wider>,
    /// Only with `--depends`.
    #[serde(skip_serializing_if = "Option::is_none")]
    depends: Option<&'a crate::test_deps::Depends>,
}

/// Whether to run the whole suite instead of the selected tests. `needed: false` means that Fox
/// knows no reason, not that the selection is complete.
#[derive(Debug, Default, Serialize)]
pub struct FullRun {
    pub needed: bool,
    pub why: Vec<String>,
}

impl FullRun {
    fn of(found: &Selection) -> FullRun {
        FullRun { needed: !found.doubts.is_empty(), why: found.doubts.clone() }
    }
}

/// The test files that can run the change, for when the selection cannot be trusted: those that load
/// it and lead to it by name, read it, or start the project's programs.
#[derive(Debug, Serialize)]
pub struct Wider {
    pub why: Vec<String>,
    pub files: BTreeSet<String>,
    /// All test files of the project.
    pub of: usize,
    pub commands: Vec<Planned>,
    /// Files among them that no known runner takes.
    pub without_command: usize,
}

#[derive(Serialize)]
struct Coverage<'a> {
    complete: bool,
    notes: &'a [String],
}

fn usage(why: impl Into<String>) -> anyhow::Error {
    Usage(why.into() + "\nusage: fox tests [diff | SYMBOL... | --all] [--base REV] [--json [--depends]]\n       [--run [--jobs N] [--memory SIZE] [--timeout SECS]] [--max N] [--certain | --wide]").into()
}

fn number(a: &crate::cli::Args, name: &str) -> Result<Option<usize>> {
    a.opt.get(name).map(|v| v.parse().ok().filter(|&n| n > 0).ok_or_else(|| usage(format!("--{name} needs a number above 0")))).transpose()
}

pub fn cli(a: &crate::cli::Args, cwd: &Path) -> Result<Outcome> {
    let mut names: Vec<String> = a.pos[1..].to_vec();
    if let Some(option) = names.iter().find(|n| n.starts_with('-')) {
        return Err(usage(format!("unknown option {option}")));
    }
    let run = a.flags.contains("run");
    let diff = !a.all && (names.is_empty() || names == ["diff"]);
    if a.all && !names.is_empty() {
        return Err(usage("--all takes no diff or symbol"));
    }
    if a.opt.contains_key("base") && !diff {
        return Err(usage("--base needs diff"));
    }
    if !run && let Some(option) = ["jobs", "memory", "timeout"].iter().find(|o| a.opt.contains_key(**o)) {
        return Err(usage(format!("--{option} needs --run")));
    }
    let wide = a.flags.contains("wide");
    if wide && !diff {
        return Err(usage("--wide needs diff"));
    }
    if wide && (a.flags.contains("certain") || a.opt.contains_key("max")) {
        return Err(usage("--wide leaves nothing out, so it takes no --certain or --max"));
    }
    let max = number(a, "max")?;
    let wanted = Wanted {
        jobs: number(a, "jobs")?.unwrap_or((cores() / 4).clamp(1, 4)).min(cores()),
        memory: match a.opt.get("memory") {
            Some(size) => parse_size(size).ok_or_else(|| usage("--memory needs a size like 8G or 512M"))?,
            None => DEFAULT_MEMORY,
        },
        timeout: Duration::from_secs(number(a, "timeout")?.map_or(DEFAULT_TIMEOUT, |n| n as u64)),
    };
    crate::bg::be_gentle();
    // Before the selection, so that a run that waited sees the files as they are then.
    let _lock = if run { Some(lock_runs(wanted.timeout)?) } else { None };
    let mut c = db::open_rw()?;
    let p = crate::mcp::checkout_project(&c, cwd)?.context("project not indexed; run `fox index` first")?;
    selection::refresh(&mut c, &p, cwd, !a.flags.contains("no-fresh"))?;
    let mut base = None;
    let mut ahead = None;
    let mut found = if a.all {
        Selection { complete: true, ..Default::default() }
    } else if diff {
        let since = crate::checkouts::base(&p.root, a.opt.get("base").map(String::as_str))?;
        // Beside the selection, which does not need it. Without doubt nobody waits for it.
        let (project, commit) = (p.clone(), since.commit.clone());
        ahead = Some(std::thread::spawn(move || crate::test_scope::of_diff(&project, &commit)));
        let found = selection::for_diff(&c, &p, &since.commit, Default::default())?;
        base = Some(since);
        found
    } else {
        names.dedup();
        selection::for_symbols(&c, &p, &names, Default::default())?
    };
    let suite = full_suite(&c, &p)?;
    let mut commands = if a.all { suite.clone() } else { plan(&p.root, &mut found, a.flags.contains("certain"), max) };
    let mut full_run = if a.all { FullRun::default() } else { FullRun::of(&found) };
    let mut wider = None;
    if let Some(ahead) = ahead.filter(|_| wide || full_run.needed) {
        let mut scope = ahead.join().expect("the thread for the test files to be sure")?;
        scope.files.extend(found.tests.iter().map(|test| test.path.clone()));
        if let Some(open) = scope.open {
            full_run.needed = true;
            full_run.why.insert(0, open);
        } else if scope.every.is_subset(&scope.files) {
            full_run.needed |= wide;
        } else {
            let (commands, without_command) = file_commands(&p.root, &scope.files, &scope.every);
            let why = std::mem::take(&mut full_run).why;
            wider = Some(Wider { why, files: scope.files, of: scope.every.len(), commands, without_command });
        }
        if wide {
            commands = wider.as_ref().map_or_else(|| suite.clone(), |wider| wider.commands.clone());
        }
    }
    let mut code = PASSED;
    let mut finished = None;
    if run {
        let done = execute(&p, &commands, &found.tests, wanted)?;
        found.notes.extend(done.notes);
        code = match done.run.status {
            Status::Passed => PASSED,
            Status::Failed => FAILED,
            Status::NothingToRun => NOTHING_RAN,
            Status::TimedOut => TIMED_OUT,
        };
        if matches!(done.run.status, Status::Passed | Status::Failed) {
            match &done.run.tree {
                None => found.notes.push("The checkout has no Git tree id, so this result is not stored.".into()),
                Some(tree) if crate::gitsnap::tree_id(&p.root).as_ref() != Some(tree) => {
                    found.notes.push("Files changed during the run, so its result is not stored.".into())
                }
                Some(tree) => store(p.id, tree, &done.run, a.all, done.passed, done.failed)?,
            }
        }
        finished = Some(done.run);
    }
    found.complete &= found.notes.is_empty();
    let depends = if a.flags.contains("depends") {
        let paths: BTreeSet<&str> = found.tests.iter().map(|t| t.path.as_str()).collect();
        Some(crate::test_deps::of(&c, &p, &paths)?)
    } else {
        None
    };
    let target = if a.all {
        "all".to_string()
    } else if diff {
        "diff".to_string()
    } else {
        names.join(" ")
    };
    let answer = Answer {
        version: 1,
        target: &target,
        base: base.as_ref().map(|base| base.commit.as_str()),
        base_ref: base.as_ref().and_then(|base| base.name.as_deref()),
        tests: &found.tests,
        uncovered: &found.uncovered,
        commands: &commands,
        full_suite: &suite,
        run: finished.as_ref(),
        coverage: Coverage { complete: found.complete, notes: &found.notes },
        stale: found.stale,
        full_run: &full_run,
        wider: wider.as_ref(),
        depends: depends.as_ref(),
    };
    let text = if a.flags.contains("json") {
        serde_json::to_string(&answer)? + "\n"
    } else {
        render(&answer, base.as_ref(), number(a, "rows")?.unwrap_or(30))?
    };
    Ok(Outcome { text, code })
}

/// `argv` as one line to read: an argument with special characters is quoted.
pub(crate) fn shown(planned: &Planned) -> String {
    let bare = |a: &String| !a.is_empty() && a.chars().all(|c| c.is_alphanumeric() || "-_=./:,@".contains(c));
    let line = planned.argv.iter().map(|a| if bare(a) { a.clone() } else { format!("'{}'", a.replace('\'', "'\\''")) }).collect::<Vec<_>>();
    let line = crate::query::clip(&line.join(" "), 400);
    if planned.cwd == "." { line } else { format!("{line}  (in {})", planned.cwd) }
}

/// `test > helper > changed`, from the calls on the way.
fn way(test: &Test) -> String {
    if let Some(pair) = test.history.as_ref().filter(|_| test.via.is_empty() && test.reaches.is_empty()) {
        return format!("  its file changed with {} in {} of {} commits", pair.path, pair.together, pair.of);
    }
    let names: Vec<&str> = test.via.iter().map(|step| step.name.as_str()).collect();
    match names[..] {
        [] if test.reaches.is_empty() => String::new(),
        [] => "  changed itself".into(),
        [.., _] if names.len() > 5 => format!("  calls {} > ... > {}", names[..2].join(" > "), names[names.len() - 2..].join(" > ")),
        [only] if crate::lang::for_path(only).is_some() => format!("  imports {only}"),
        _ => format!("  calls {}", names.join(" > ")),
    }
}

/// `fox tests` for an agent: at most `rows` rows of each kind. `target` is empty for the diff.
pub(crate) fn listed(cwd: &Path, target: &str, rows: usize) -> Result<String> {
    let mut a = crate::cli::parse(vec!["tests".to_string()]).map_err(anyhow::Error::msg)?;
    // Not parsed: an agent that names `--run` must not start the project's code.
    a.pos.extend(Some(target.to_string()).filter(|t| !t.is_empty()));
    a.opt.insert("rows".into(), rows.to_string());
    Ok(cli(&a, cwd)?.text)
}

fn render(r: &Answer, base: Option<&crate::checkouts::Base>, limit: usize) -> Result<String> {
    let mut out = String::new();
    let certain = r.tests.iter().filter(|t| t.certainty == Certainty::Certain).count();
    if r.target != "all" {
        let sure = if r.coverage.complete { "" } else { "; the list is not proven complete" };
        writeln!(out, "{} tests reach the change: {certain} certain, {} possible{sure}", r.tests.len(), r.tests.len() - certain)?;
    }
    if let Some(base) = base {
        let name = base.name.as_ref().map_or(String::new(), |name| format!(" ({name})"));
        writeln!(out, "base: {}{name}", &base.commit[..12])?;
    }
    if r.full_run.needed {
        let why = if r.full_run.why.is_empty() { "every test file can run the change".into() } else { r.full_run.why.join("; ") };
        writeln!(out, "run all: {why}")?;
    }
    if let Some(wider) = r.wider {
        let why = if wider.why.is_empty() { String::new() } else { format!("; unsure: {}", wider.why.join("; ")) };
        writeln!(out, "run {} of {} test files to be sure (fox tests --run --wide){why}", wider.files.len(), wider.of)?;
    }
    for (title, certainty) in [("certain", Certainty::Certain), ("possible", Certainty::Guessed)] {
        let rows: Vec<&Test> = r.tests.iter().filter(|t| t.certainty == certainty).collect();
        if rows.is_empty() {
            continue;
        }
        writeln!(out, "{title}, nearest first:")?;
        for test in rows.iter().take(limit) {
            writeln!(out, "  {}:{}  {}{}", test.path, test.line, test.name, way(test))?;
        }
        if rows.len() > limit {
            writeln!(out, "  +{} more (--json lists all)", rows.len() - limit)?;
        }
    }
    if !r.uncovered.is_empty() {
        writeln!(out, "changed without a test:")?;
    }
    for row in r.uncovered.iter().take(limit) {
        use selection::Reason::*;
        let why = match row.reason {
            NotCode => "not code; any test may depend on it",
            TopLevel => "changed outside every definition",
            Removed => "removed",
            NoTest => "no test reaches it",
            Unresolved => "not in the index",
        };
        let at = [row.path.as_deref(), row.name.as_deref()].into_iter().flatten().collect::<Vec<_>>().join("  ");
        writeln!(out, "  {at}  {why}")?;
    }
    if r.uncovered.len() > limit {
        writeln!(out, "  +{} more (--json lists all)", r.uncovered.len() - limit)?;
    }
    match r.run {
        None => {
            for command in r.commands.iter().take(limit) {
                writeln!(out, "run: {}", shown(command))?;
            }
            for command in r.wider.iter().flat_map(|wider| &wider.commands).filter(|c| !r.commands.iter().any(|r| r.argv == c.argv)) {
                writeln!(out, "to be sure: {}", shown(command))?;
            }
            if let Some(n) = r.wider.map(|wider| wider.without_command).filter(|&n| n > 0) {
                writeln!(out, "note: Fox knows no command for {n} of the test files to be sure (--json lists them)")?;
            }
            if r.target != "all" && r.wider.is_none() {
                for command in r.full_suite {
                    writeln!(out, "full suite: {}", shown(command))?;
                }
            }
        }
        Some(run) => {
            for (result, planned) in run.results.iter().zip(r.commands) {
                let end = result.exit_code.map_or("stopped".to_string(), |code| format!("exit {code}"));
                let tests = result.tests.map_or(String::new(), |n| format!(", {n} tests"));
                writeln!(out, "{end} in {}s{tests}: {}", result.seconds, shown(planned))?;
                if result.exit_code != Some(0) {
                    writeln!(out, "{}", result.output_tail.trim_end())?;
                }
            }
            let memory = run.limits.memory_bytes.map_or("no memory cap".to_string(), |n| format!("{} MB", n >> 20));
            let status = match run.status {
                Status::Passed => "passed",
                Status::Failed => "failed",
                Status::TimedOut => "timed out",
                Status::NothingToRun => "nothing ran",
            };
            writeln!(out, "{status} in {}s with {} jobs, {memory}", run.seconds, run.limits.jobs)?;
        }
    }
    for note in base.and_then(|base| base.note.as_ref()).into_iter().chain(r.coverage.notes) {
        writeln!(out, "note: {note}")?;
    }
    Ok(out)
}
