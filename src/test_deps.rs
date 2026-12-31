//! The files a test file depends on, so that an old result of it can be told from a current one.
//!
//! The list is wide on purpose: a file too many makes a result stale too early, a file too few
//! makes an old result look current. Where a file loads something that its text does not name, the
//! list is `complete: false`, and any edit may count.

use anyhow::Result;
use rayon::prelude::*;
use regex::Regex;
use rusqlite::Connection;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, LazyLock};

/// Files followed for one test file.
const FILES_MAX: usize = 20_000;

#[derive(Debug, Default, Serialize)]
pub struct Depends {
    /// Every file named by `tests`, once.
    pub files: Vec<String>,
    pub tests: Vec<TestFile>,
}

#[derive(Debug, Serialize)]
pub struct TestFile {
    pub path: String,
    /// Indexes into [`Depends::files`]. The test file itself is one of them.
    pub on: Vec<usize>,
    pub complete: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub why: Vec<String>,
}

/// What one file loads by itself.
#[derive(Default)]
pub(crate) struct Direct {
    pub files: BTreeSet<String>,
    /// What it loads without naming it.
    open: BTreeSet<&'static str>,
    /// It loads a module of the project by a computed name.
    pub computed: bool,
    /// It reads files by a path that can lie in the project.
    pub reads: bool,
    /// It starts a program that can be the project's own.
    pub starts: bool,
    /// It lists directories.
    pub lists: bool,
    pub tests: bool,
}

/// Whether `path` says how tests run, as a script that loads more files.
pub(crate) fn lists(text: &str) -> bool {
    LISTS.is_match(text)
}

pub(crate) fn is_runner_script(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    family(path) == "js"
        && ["vite.config.", "vitest.", "jest.config.", "jest.setup", "babel.config."].iter().any(|start| name.starts_with(start))
}

pub(crate) struct Deps<'a> {
    root: &'a Path,
    files: Arc<HashSet<String>>,
    /// By directory: the files in it.
    by_dir: Arc<BTreeMap<String, Vec<String>>>,
    /// JavaScript packages of the project: name, then directory.
    packages: Arc<HashMap<String, String>>,
    /// Go modules of the project: path, then directory.
    modules: Arc<Vec<(String, String)>>,
    direct: HashMap<String, Arc<Direct>>,
    settings: HashMap<String, Arc<Vec<String>>>,
    json: HashMap<String, Option<Arc<serde_json::Value>>>,
    trees: HashMap<String, Arc<Vec<String>>>,
}

fn parent(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(dir, _)| dir)
}

fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() { name.to_string() } else { format!("{dir}/{name}") }
}

fn upward(dir: &str) -> impl Iterator<Item = &str> {
    std::iter::successors(Some(dir), |d| (!d.is_empty()).then(|| parent(d)))
}

/// `path` from `dir` without `.` and `..`; None when it leaves the project.
fn joined(dir: &str, path: &str) -> Option<String> {
    let mut parts: Vec<&str> = dir.split('/').filter(|p| !p.is_empty()).collect();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => drop(parts.pop()?),
            part => parts.push(part),
        }
    }
    Some(parts.join("/"))
}

fn family(path: &str) -> &'static str {
    crate::lang::for_path(path).map_or("", |l| l.family)
}

/// Whether the code at `at` is a member such as `Buffer.from`, or in a comment.
fn aside(text: &str, at: usize) -> bool {
    let line = text[..at].rsplit('\n').next().unwrap_or("");
    line.ends_with('.') || ["//", "*", "/*"].iter().any(|mark| line.trim_start().starts_with(mark))
}

/// The directory that `./parts/${name}.ts` or `./parts/*.ts` names.
fn fixed_dir(pattern: &str) -> Option<&str> {
    let end = ["${", "*", "{", "["].iter().filter_map(|mark| pattern.find(mark)).min()?;
    pattern[..end].rsplit_once('/').map(|(dir, _)| dir).filter(|dir| dir.starts_with('.'))
}

/// With ASCII word borders: the fast engines give up on Unicode ones at the first other letter.
fn quick(text: &str) -> Regex {
    Regex::new(&text.replace(r"\b", r"(?-u:\b)")).expect("pattern")
}

macro_rules! pattern {
    ($name:ident, $text:expr) => {
        static $name: LazyLock<Regex> = LazyLock::new(|| quick($text));
    };
}
pattern!(
    JS_LOADS,
    r#"(?:\bfrom|\bimport|\brequire(?:\.resolve)?|\b(?:do|un)?[mM]ock|\bimportActual(?:<[^>(]*>)?|\bURL)\s*\(?\s*["'`]([^"'`\n]+)["'`]"#
);
pattern!(JS_OPEN, r#"\b(?:import|require)\s*\(\s*(?:/\*[^*]*\*/\s*)?[^"'`\s)/]|\bimport\.meta\.glob(?:Eager)?(?:<[^>(]*>)?\(\s*[^"'`\s]"#);
pattern!(JS_TYPES, r#"(?m)^\s*(?:import|export)\s+type\s+(?:\{[^}]*\}|\*\s+as\s+\w+|\*|\w+)\s+from\s*["'][^"'\n]+["']"#);
pattern!(
    READS,
    r"\breadFile|\breaddir|\bcreateReadStream|\bread_text\(|\bread_bytes\(|(?:^|[^\w.])open\(|\bFile::open|\bfs::read|\bos\.(?:ReadFile|Open)\b"
);
pattern!(
    STARTS,
    r"\bspawn(?:Sync)?\(|\bexec(?:File)?(?:Sync)?\(|\bsubprocess\b|\bCommand::new|\bexec\.Command|\bProcessBuilder\b|CARGO_BIN_EXE"
);
// These drive a running program, which something else can have started.
pattern!(
    DRIVES,
    r#"["'](?:@playwright/test|playwright(?:-core)?|puppeteer(?:-core)?|selenium-webdriver|webdriverio|testcontainers|cypress)["']|\bcy\.visit\(|(?m:^\s*(?:from|import)\s+(?:playwright|selenium|testcontainers)\b)|\bXCUIApplication\b"#
);
pattern!(LISTS, r"(?i)\breaddir|\bread_dir\b|\bglob|\brglob\b|\bwalk|\biterdir\b|\blistdir\b|\bscandir\b");
pattern!(JS_TEST, r"\b(?:it|test)\b[^\n(]*\(");
pattern!(JS_LITERAL, r#"["'`](\.{0,2}/?[\w./-]+\.[cm]?[jt]sx?)["'`]"#);
pattern!(PY_FROM, r"(?m)^[ \t]*from[ \t]+(\.*)[ \t]*([\w.]*)[ \t]+import[ \t]+(\([^)]*\)|[^\n]*)");
pattern!(PY_IMPORT, r"(?m)^[ \t]*import[ \t]+([^\n#]+)");
// Also loaders of other libraries, such as `load_module_from_file` and `import_string`.
pattern!(
    PY_OPEN,
    r"\bspec_from_file_location\b|\brunpy\b|\bpkgutil\b|\bentry_points\(|\bimport_module_\w+\(|\bload_module\w*\(|\bimport_(?:string|object|class|file|by|from|plugin|extension)\w*\(|\bload_(?:class|object|plugin|extension|source|dynamic|entry_point)\w*\(|\bsymbol_by_name\(|\bexec\(|\bstevedore\b"
);
pattern!(PY_BY_NAME, r#"\b(?:import_module|__import__)\(\s*(?:(f?)["']([\w.]*)(["'{])\s*([,)+]?)|([A-Za-z_]\w*)\s*([,)\[]))?"#);
pattern!(
    JS_SETUP,
    r#"\b(?:setupFiles\w*|globalSetup|globalTeardown|snapshotSerializers|\w*[eE]nvironment|runner|preset|transform)["']?\s*:\s*(?:\[[^\]]*\]|[^,\n]*)|\b(?:resolve|join|URL)\([^)]*\)|=\s*["'`][^"'`\n]*["'`]|["'`]\.\.?/[^"'`\n]*["'`]"#
);
pattern!(PY_PATCH, r#"\b(?:patch(?:\.\w+)?|setattr|delattr)\(\s*["']([\w.]+\.\w+)["']"#);
pattern!(PY_PLUGINS, r"(?m)^pytest_plugins\b[^=\n]*=\s*(\[[^\]]*\]|\([^)]*\)|.*)");
pattern!(PY_STRING, r#"["']([A-Za-z_][\w.]*)["']"#);
// A path into the project starts at the file itself, at the working directory or in a literal.
pattern!(
    ANCHOR,
    r#"\b__dirname\b|\b__filename\b|\bimport\.meta\.(?:url|dirname|filename|resolve)\b|\bprocess\.cwd\(|\b__file__\b|\bgetcwd\(|\.cwd\(|\bruntime\.Caller\b|\bCARGO_MANIFEST_DIR\b|\bfile!\(|\bcurrent_dir\(|\bos\.Getwd\b"#
);
pattern!(
    READS_LITERAL,
    r#"(?:\breadFile(?:Sync|String)?|\breaddir(?:Sync)?|\bcreateReadStream|(?:^|[^\w.])open|\bPath|\bFile::open|\bfs::read\w*|\bos\.(?:ReadFile|Open|ReadDir))\(\s*[rbf]?["'`][^"'`/~$\n]"#
);
pattern!(
    STARTS_OWN,
    r#"\bprocess\.execPath\b|\bsys\.executable\b|\bCARGO_BIN_EXE|\bcargo_bin\b|["'](?:node|bun|deno|python3?|go|cargo|npm|pnpm|npx|uv|tsx|vp)["']"#
);
pattern!(GO_NAME, r#""([\w.~\-]+(?:/[\w.~\-]+)*)""#);
pattern!(RUST_INCLUDE, r#"include(?:_str|_bytes)?!\s*\(\s*"([^"]+)""#);

pattern!(JS_GLOB, r#"\bimport\.meta\.glob(?:Eager)?(?:<[^>(]*>)?\(\s*["'`]([^"'`\n]+)["'`]"#);
pattern!(JS_STARTS, r"child_process|\bChildProcess\b|\bBun\.spawn|\bexeca\b|\bnode-pty\b|\bnew Worker\b|\bDeno\.Command\b|\bfork\(");
/// Stands for the files of a Go package: each file loads all of them.
pub(crate) const PACKAGE: &str = "*.go";
/// The files that stand for a build whose tool decides what a test sees.
const BUILDS: &[&str] = &["Package.swift", "settings.gradle", "settings.gradle.kts", "pom.xml"];
const COMPUTED: &str = "it loads a module by a computed name";
const READS_FILES: &str = "it reads files that the list does not name";
const STARTS_PROGRAM: &str = "it starts a program";
const UNFOUND: &str = "an import of it was not found in the project";

/// The modules that `text` loads by a string, where a last dot stands for all below. None when a
/// name can come from elsewhere.
fn computed_names(text: &str) -> Option<Vec<String>> {
    let strings = |text: &str| PY_STRING.captures_iter(text).map(|s| s[1].to_string()).collect::<Vec<_>>();
    let mut out = Vec::new();
    for found in PY_BY_NAME.captures_iter(text) {
        if let Some(literal) = found.get(2) {
            let (name, whole) = (literal.as_str(), &found[3] != "{" && matches!(&found[4], "," | ")"));
            let name = if whole { name } else { &name[..=name.rfind('.')?] };
            if name.is_empty() || name.starts_with('.') {
                return None;
            }
            out.push(name.to_string());
            continue;
        }
        let name = found.get(5)?.as_str();
        // A constant of this file, or the argument of a test that lists its values.
        let constant = Regex::new(&format!(r"(?m)^{name}\b[^=\n]*=\s*[\[({{\x22']")).expect("a word");
        let listed = Regex::new(&format!(r#"parametrize\(\s*[\[(]?["'][^\[\n]*\b{name}\b[^\[]*\["#)).expect("a word");
        let is_constant = name.chars().all(|c| !c.is_lowercase()) && constant.is_match(text);
        if !(is_constant || &found[6] != "[" && listed.is_match(text)) {
            return None;
        }
        out.extend(strings(text));
    }
    for found in PY_PLUGINS.captures_iter(text) {
        let names = strings(&found[1]);
        if names.is_empty() {
            return None;
        }
        out.extend(names);
    }
    Some(out)
}

impl<'a> Deps<'a> {
    pub(crate) fn new(c: &Connection, pid: i64, root: &'a Path) -> Result<Self> {
        let mut q = c.prepare_cached("SELECT path FROM node WHERE project_id = ?1 AND kind = 'file' ORDER BY path")?;
        let all = q.query_map([pid], |r| r.get(0))?.collect::<rusqlite::Result<Vec<String>>>()?;
        let mut by_dir: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let (mut packages, mut modules) = (HashMap::new(), Vec::new());
        for path in &all {
            by_dir.entry(parent(path).to_string()).or_default().push(path.clone());
            let read = || crate::test_run::read(root, path);
            if (path == "package.json" || path.ends_with("/package.json")) && !path.contains("node_modules/") {
                let name = read().and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok());
                if let Some(name) = name.as_ref().and_then(|v| v["name"].as_str()) {
                    packages.entry(name.to_string()).or_insert_with(|| parent(path).to_string());
                }
            } else if path == "go.mod" || path.ends_with("/go.mod") {
                let text = read().unwrap_or_default();
                if let Some(name) = text.lines().find_map(|l| l.trim().strip_prefix("module ")) {
                    modules.push((name.trim().trim_matches('"').to_string(), parent(path).to_string()));
                }
            }
        }
        modules.sort_by_key(|(name, _)| std::cmp::Reverse(name.len()));
        Ok(Deps {
            root,
            files: Arc::new(all.into_iter().collect()),
            by_dir: Arc::new(by_dir),
            packages: Arc::new(packages),
            modules: Arc::new(modules),
            direct: HashMap::new(),
            settings: HashMap::new(),
            json: HashMap::new(),
            trees: HashMap::new(),
        })
    }

    fn sibling(&self) -> Deps<'a> {
        let (files, by_dir, packages, modules) = (self.files.clone(), self.by_dir.clone(), self.packages.clone(), self.modules.clone());
        let (direct, settings, json, trees) = Default::default();
        Deps { root: self.root, files, by_dir, packages, modules, direct, settings, json, trees }
    }

    /// [`Deps::direct`] of many files, with more than one thread.
    pub(crate) fn read_all(&mut self, paths: &[String]) {
        let parts: Vec<(Deps, &[String])> = paths.chunks(256).map(|part| (self.sibling(), part)).collect();
        let found: Vec<(String, Direct)> = parts
            .into_par_iter()
            .flat_map_iter(|(mut deps, part)| part.iter().map(|path| (path.clone(), deps.find(path))).collect::<Vec<_>>())
            .collect();
        self.direct.extend(found.into_iter().map(|(path, direct)| (path, Arc::new(direct))));
    }

    /// Whether `text` can import `file`: it names the file, or the package that the file is in.
    pub(crate) fn may_import(&self, text: &str, file: &str) -> bool {
        let name = file.rsplit('/').next().unwrap_or(file);
        let stem = name.split('.').next().unwrap_or(name);
        matches!(stem, "index" | "__init__" | "")
            || text.contains(stem)
            || upward(parent(file)).any(|dir| self.packages.iter().any(|(name, home)| home == dir && text.contains(name.as_str())))
    }

    fn exists(&self, path: &str) -> bool {
        self.files.contains(path) || self.root.join(path).is_file()
    }

    fn json(&mut self, path: &str) -> Option<Arc<serde_json::Value>> {
        if let Some(known) = self.json.get(path) {
            return known.clone();
        }
        let value = if self.exists(path) { crate::tsjs::read_config(&self.root.join(path)).map(Arc::new) } else { None };
        self.json.insert(path.to_string(), value.clone());
        value
    }

    /// Every file of the project below `dir`.
    fn tree(&mut self, dir: &str) -> Arc<Vec<String>> {
        if let Some(known) = self.trees.get(dir) {
            return known.clone();
        }
        let all: Vec<String> = if dir.is_empty() {
            self.by_dir.values().flatten().cloned().collect()
        } else {
            // `0` comes right after `/`.
            let below = self.by_dir.range(format!("{dir}/")..format!("{dir}0")).flat_map(|(_, files)| files);
            self.by_dir.get(dir).into_iter().flatten().chain(below).cloned().collect()
        };
        let all = Arc::new(all);
        self.trees.insert(dir.to_string(), all.clone());
        all
    }

    /// The manifests, lockfiles and runner settings that hold for the tests in `dir`.
    pub(crate) fn settings(&mut self, dir: &str) -> Arc<Vec<String>> {
        const NAMES: &[&str] = &[
            "package.json",
            "pnpm-lock.yaml",
            "pnpm-workspace.yaml",
            "yarn.lock",
            "package-lock.json",
            "bun.lock",
            "bun.lockb",
            ".npmrc",
            "Cargo.toml",
            "Cargo.lock",
            "build.rs",
            "rust-toolchain",
            "rust-toolchain.toml",
            "go.mod",
            "go.sum",
            "go.work",
            "pytest.ini",
            "pyproject.toml",
            "setup.cfg",
            "setup.py",
            "tox.ini",
            "uv.lock",
            "poetry.lock",
            "requirements.txt",
            "conftest.py",
            "Package.swift",
            "Package.resolved",
            "build.gradle",
            "build.gradle.kts",
            "settings.gradle",
            "settings.gradle.kts",
            "gradle.properties",
            ".env.test",
        ];
        const STARTS: &[&str] = &["tsconfig", "vite.config.", "vitest.", "jest.config.", "babel.config."];
        if let Some(known) = self.settings.get(dir) {
            return known.clone();
        }
        let mut out = Vec::new();
        for dir in upward(dir) {
            for path in self.by_dir.get(dir).into_iter().flatten() {
                let name = path.rsplit('/').next().unwrap_or(path);
                if NAMES.contains(&name) || STARTS.iter().any(|start| name.starts_with(start)) {
                    out.push(path.clone());
                }
            }
        }
        for config in [".cargo/config.toml", "gradle/libs.versions.toml"] {
            out.extend(upward(dir).map(|dir| join(dir, config)).filter(|path| self.files.contains(path)));
        }
        let out = Arc::new(out);
        self.settings.insert(dir.to_string(), out.clone());
        out
    }

    /// The files `path` loads itself.
    pub(crate) fn direct(&mut self, path: &str) -> Arc<Direct> {
        if let Some(known) = self.direct.get(path) {
            return known.clone();
        }
        let out = Arc::new(self.find(path));
        self.direct.insert(path.to_string(), out.clone());
        out
    }

    fn find(&mut self, path: &str) -> Direct {
        let mut out = Direct::default();
        let family = family(path);
        let name = path.rsplit('/').next().unwrap_or(path);
        if name == PACKAGE {
            let files = self.by_dir.get(parent(path)).into_iter().flatten();
            out.files.extend(files.filter(|p| p.ends_with(".go") && !p.ends_with("_test.go")).cloned());
        } else if name == "Cargo.toml" {
            self.cargo(path, &mut out);
        } else if BUILDS.contains(&name) && self.files.contains(path) {
            let all = self.tree(parent(path));
            let source = |p: &&String| matches!(self::family(p), "swift" | "jvm") || p.contains(".gradle") || p.ends_with("Package.swift");
            out.files.extend(all.iter().filter(source).cloned());
        } else if let Some(text) =
            crate::guard::read_text(self.root, path, crate::tsindex::MAX_FILE as usize, false).filter(|_| !family.is_empty())
        {
            match family {
                "js" => self.javascript(path, &text, &mut out),
                "python" => self.python(path, &text, &mut out),
                "go" => self.go(path, &text, &mut out),
                "rust" => self.rust(path, &text, &mut out),
                "swift" | "jvm" => self.whole(path, &mut out),
                _ => {}
            }
            let starts = if family == "js" { JS_STARTS.is_match(&text) } else { STARTS.is_match(&text) };
            let reads = READS.is_match(&text);
            if crate::test_selection::is_test_file(path) {
                out.open.extend(reads.then_some(READS_FILES).into_iter().chain(starts.then_some(STARTS_PROGRAM)));
            }
            let anchor = ANCHOR.is_match(&text);
            out.computed = out.open.contains(COMPUTED);
            out.reads = reads && anchor || READS_LITERAL.is_match(&text);
            out.lists = lists(&text);
            out.starts = starts && (anchor || STARTS_OWN.is_match(&text)) || DRIVES.is_match(&text) && !is_runner_script(path);
            out.tests = match family {
                "rust" => text.contains("#[test") || text.contains("::test") || text.contains("#[rstest"),
                _ => crate::test_selection::is_test_file(path) && (family != "js" || JS_TEST.is_match(&text)),
            };
        }
        out
    }

    /// A module path without its extension, as a script or an `index` file.
    fn script(&self, path: &str) -> Option<String> {
        const EXTS: &[&str] = &["ts", "tsx", "mts", "cts", "js", "jsx", "mjs", "cjs", "json", "d.ts"];
        // `./a.js` names `a.ts` in TypeScript.
        let typed = path.rsplit_once('.').filter(|(_, ext)| matches!(*ext, "js" | "jsx" | "mjs" | "cjs")).map(|(stem, _)| stem);
        let stems = [Some(path), typed].into_iter().flatten();
        let direct = std::iter::once(path.to_string())
            .filter(|p| crate::lang::for_path(p).is_some() || p.rsplit('/').next().is_some_and(|n| n.contains('.')));
        direct
            .chain(stems.flat_map(|stem| EXTS.iter().map(move |ext| format!("{stem}.{ext}"))))
            .chain(EXTS.iter().map(|ext| format!("{path}/index.{ext}")))
            .find(|p| self.exists(p))
    }

    fn javascript(&mut self, path: &str, text: &str, out: &mut Direct) {
        if JS_OPEN.find_iter(text).any(|m| !aside(text, m.start())) {
            out.open.insert(COMPUTED);
        }
        for found in JS_GLOB.captures_iter(text) {
            match fixed_dir(&found[1]).and_then(|dir| joined(parent(path), dir)) {
                Some(dir) => out.files.extend(self.tree(&dir).iter().cloned()),
                None => drop(out.open.insert(COMPUTED)),
            }
        }
        let types: Vec<_> = JS_TYPES.find_iter(text).map(|m| m.range()).collect();
        if is_runner_script(path) {
            // A linter's file list in the same settings loads nothing.
            for part in JS_SETUP.find_iter(text) {
                let named = JS_LITERAL.captures_iter(part.as_str()).filter_map(|m| joined(parent(path), &m[1]));
                out.files.extend(named.filter(|p| self.files.contains(p)));
            }
        }
        for found in JS_LOADS.captures_iter(text) {
            let at = found.get(1).map_or(0, |m| m.start());
            let (start, whole) = found.get(0).map_or((0, ""), |m| (m.start(), m.as_str()));
            let called = whole.contains('(');
            let member = ["from", "import", "require"].iter().any(|word| whole.starts_with(word)) && !whole.starts_with("importActual");
            if types.iter().any(|t| t.contains(&at)) || member && aside(text, start) || called && whole.starts_with("from") {
                continue;
            }
            let specifier = found[1].split(['?', '#']).next().filter(|s| !s.is_empty()).unwrap_or(&found[1]).to_string();
            if specifier.contains("${") {
                // `import ${name} from "./${name}.svg"` is text that a script writes.
                match fixed_dir(&specifier).and_then(|dir| joined(parent(path), dir)) {
                    _ if !called => {}
                    Some(dir) => out.files.extend(self.tree(&dir).iter().cloned()),
                    None => drop(out.open.insert(COMPUTED)),
                }
                continue;
            }
            if whole.starts_with("URL") && !specifier.starts_with('.') {
                continue;
            }
            if specifier.starts_with('.') {
                match joined(parent(path), &specifier).and_then(|p| self.script(&p)) {
                    Some(file) => drop(out.files.insert(file)),
                    None => drop(out.open.insert(UNFOUND)),
                }
                continue;
            }
            let own = upward(parent(path)).find(|d| self.files.contains(&join(d, "package.json"))).unwrap_or("").to_string();
            let slashes = if specifier.starts_with('@') { 2 } else { 1 };
            let name = specifier.splitn(slashes + 1, '/').take(slashes).collect::<Vec<_>>().join("/");
            if let Some(dir) = self.packages.get(&name).cloned() {
                let rest = specifier[name.len()..].trim_start_matches('/').to_string();
                self.package(&dir, "exports", &if rest.is_empty() { ".".into() } else { format!("./{rest}") }, out);
            } else if specifier.starts_with('#') {
                self.package(&own, "imports", &specifier, out);
            } else if let Some(file) = self.alias(path, &own, &specifier) {
                out.files.insert(file);
            } else if specifier.starts_with("~/") || specifier.starts_with("@/") {
                out.open.insert(UNFOUND);
            }
        }
    }

    /// What `key` leads to in the `exports` or `imports` of the package at `dir`. The whole package
    /// when its manifest names a built file.
    fn package(&mut self, dir: &str, section: &str, key: &str, out: &mut Direct) {
        let manifest = join(dir, "package.json");
        let json = self.json(&manifest);
        out.files.insert(manifest);
        let mut targets: Vec<String> = Vec::new();
        if let Some(json) = &json {
            let map = &json[section];
            let chosen = match map {
                serde_json::Value::Object(map) if map.keys().any(|k| k.starts_with(['.', '#'])) => {
                    map.get(key).map(|v| (v, "")).or_else(|| {
                        map.iter().find_map(|(k, v)| {
                            let (before, after) = k.split_once('*')?;
                            key.strip_prefix(before)?.strip_suffix(after).map(|star| (v, star))
                        })
                    })
                }
                serde_json::Value::Null => None,
                map => (key == ".").then_some((map, "")),
            };
            let mut todo: Vec<&serde_json::Value> = chosen.iter().map(|(v, _)| *v).collect();
            while let Some(value) = todo.pop() {
                match value {
                    serde_json::Value::String(target) => targets.push(target.replace('*', chosen.map_or("", |(_, star)| star))),
                    serde_json::Value::Object(map) => todo.extend(map.values()),
                    serde_json::Value::Array(list) => todo.extend(list),
                    _ => {}
                }
            }
            if map.is_null() {
                targets.extend(if key == "." {
                    ["source", "types", "module", "main"]
                        .iter()
                        .filter_map(|k| json[*k].as_str().map(String::from))
                        .chain(["index".into(), "src/index".into()])
                        .collect()
                } else {
                    vec![key.to_string(), format!("src/{}", key.trim_start_matches("./"))]
                });
            }
        }
        let found: Vec<String> = targets.iter().filter_map(|t| self.script(&joined(dir, t)?)).filter(|p| self.files.contains(p)).collect();
        if found.is_empty() {
            let all = self.tree(dir);
            out.files.extend(all.iter().filter(|p| family(p) == "js").cloned());
        }
        out.files.extend(found);
    }

    /// A path alias of the nearest `tsconfig.json`, or the usual `~/` and `@/` for `src/`.
    fn alias(&mut self, path: &str, own: &str, specifier: &str) -> Option<String> {
        for dir in upward(parent(path)).map(str::to_string).collect::<Vec<_>>() {
            let Some(config) = self.json(&join(&dir, "tsconfig.json")) else { continue };
            let options = &config["compilerOptions"];
            let base = joined(&dir, options["baseUrl"].as_str().unwrap_or("."))?;
            for (pattern, targets) in options["paths"].as_object().into_iter().flatten() {
                let star = match pattern.split_once('*') {
                    Some((before, after)) => specifier.strip_prefix(before).and_then(|rest| rest.strip_suffix(after)),
                    None => (pattern == specifier).then_some(""),
                };
                let Some(star) = star else { continue };
                let targets = targets.as_array().into_iter().flatten().filter_map(|t| t.as_str());
                if let Some(file) = targets.filter_map(|t| joined(&base, &t.replace('*', star))).find_map(|p| self.script(&p)) {
                    return Some(file);
                }
            }
            break;
        }
        let rest = specifier.strip_prefix("~/").or_else(|| specifier.strip_prefix("@/"))?;
        self.script(&join(own, &format!("src/{rest}")))
    }

    fn python(&mut self, path: &str, text: &str, out: &mut Direct) {
        let named = computed_names(text);
        if PY_OPEN.is_match(text) || named.is_none() {
            out.open.insert(COMPUTED);
        }
        let dir = parent(path);
        let mut wanted: Vec<(Vec<String>, String, Vec<String>)> = Vec::new();
        let roots: Vec<String> = upward(dir).flat_map(|d| [d.to_string(), join(d, "src")]).collect();
        for found in PY_FROM.captures_iter(text) {
            let names = found[3].trim_matches(['(', ')']).split([',', '\n']);
            let names = names.filter_map(|n| n.split_whitespace().next()).filter(|n| !n.starts_with('#')).map(str::to_string).collect();
            let from = match found[1].len() {
                0 => roots.clone(),
                dots => vec![upward(dir).nth(dots - 1).unwrap_or("").to_string()],
            };
            wanted.push((from, found[2].to_string(), names));
        }
        for found in PY_IMPORT.captures_iter(text) {
            for module in found[1].split(',').filter_map(|m| m.split_whitespace().next()) {
                wanted.push((roots.clone(), module.to_string(), Vec::new()));
            }
        }
        for name in named.into_iter().flatten().chain(PY_PATCH.captures_iter(text).map(|m| m[1].to_string())) {
            if let Some(package) = name.strip_suffix('.') {
                let place = package.replace('.', "/");
                let below = roots.iter().map(|root| self.tree(&join(root, &place))).find(|files| !files.is_empty());
                out.files.extend(below.iter().flat_map(|files| files.iter()).filter(|p| p.ends_with(".py")).cloned());
            }
            wanted.push((roots.clone(), name, Vec::new()));
        }
        for (roots, module, names) in wanted {
            for root in roots {
                let mut at = root.clone();
                let mut hits = Vec::new();
                let parts: Vec<&str> = module.split('.').filter(|p| !p.is_empty()).collect();
                for part in &parts {
                    hits.extend([format!("{}.py", join(&at, part)), join(&join(&at, part), "__init__.py")]);
                    at = join(&at, part);
                }
                for name in &names {
                    hits.extend([format!("{}.py", join(&at, name)), join(&join(&at, name), "__init__.py")]);
                }
                if parts.is_empty() {
                    hits.push(join(&at, "__init__.py"));
                }
                hits.retain(|p| self.files.contains(p));
                if !hits.is_empty() {
                    out.files.extend(hits);
                    break;
                }
            }
        }
    }

    fn go(&mut self, path: &str, text: &str, out: &mut Direct) {
        let dir = parent(path);
        out.files.insert(join(dir, PACKAGE));
        if path.ends_with("_test.go") {
            out.files.extend(self.by_dir.get(dir).into_iter().flatten().filter(|path| path.ends_with("_test.go")).cloned());
        }
        let data = self.tree(&join(dir, "testdata"));
        out.files.extend(data.iter().cloned());
        if text.contains("//go:embed") {
            let below = self.tree(dir);
            out.files.extend(below.iter().cloned());
        }
        for found in GO_NAME.captures_iter(text) {
            let import = &found[1];
            let home = self.modules.iter().find_map(|(name, dir)| {
                let rest = import.strip_prefix(name.as_str())?;
                (rest.is_empty() || rest.starts_with('/'))
                    .then(|| join(dir, rest.trim_start_matches('/')).trim_end_matches('/').to_string())
            });
            if let Some(home) = home {
                out.files.insert(join(&home, PACKAGE));
            }
        }
    }

    fn rust(&mut self, path: &str, text: &str, out: &mut Direct) {
        for found in RUST_INCLUDE.captures_iter(text) {
            match joined(parent(path), &found[1]).filter(|p| self.exists(p)) {
                Some(file) => drop(out.files.insert(file)),
                None => drop(out.open.insert(UNFOUND)),
            }
        }
        out.files.extend(upward(parent(path)).map(|d| join(d, "Cargo.toml")).find(|p| self.files.contains(p)));
    }

    /// The sources of a Cargo package and the manifests of the local packages it uses.
    fn cargo(&mut self, path: &str, out: &mut Direct) {
        let dir = parent(path).to_string();
        let manifest: Option<toml::Table> = crate::test_run::read(self.root, &join(&dir, "Cargo.toml")).and_then(|t| t.parse().ok());
        let own = self.tree(&dir);
        out.files.extend(own.iter().filter(|p| p.ends_with(".rs")).cloned());
        for section in ["dependencies", "dev-dependencies", "build-dependencies"] {
            let table = manifest.as_ref().and_then(|m| m.get(section)).and_then(toml::Value::as_table);
            for (name, value) in table.into_iter().flatten() {
                let local = value.get("path").and_then(toml::Value::as_str).and_then(|p| joined(&dir, p));
                let inherited = || {
                    value.get("workspace")?;
                    upward(&dir).find_map(|d| {
                        let root: toml::Table = crate::test_run::read(self.root, &join(d, "Cargo.toml"))?.parse().ok()?;
                        joined(d, root.get("workspace")?.get("dependencies")?.get(name)?.get("path")?.as_str()?)
                    })
                };
                // Its manifest leads to the rest of that package, see `all`.
                out.files.extend(local.or_else(inherited).map(|dir| join(&dir, "Cargo.toml")));
            }
        }
    }

    /// The build tool decides what a test sees, so the outermost build file stands for all sources.
    fn whole(&mut self, path: &str, out: &mut Direct) {
        let home = upward(parent(path)).flat_map(|d| BUILDS.iter().map(move |m| join(d, m))).filter(|p| self.files.contains(p)).last();
        if home.is_none() {
            out.open.insert("no build file above it was read");
        }
        out.files.extend(home);
    }

    /// Everything the test file `path` depends on, and why the list may lack something.
    pub(crate) fn all(&mut self, path: &str) -> (BTreeSet<String>, Vec<String>) {
        let mut out: BTreeSet<String> = self.settings(parent(path)).iter().cloned().collect();
        let mut why = BTreeSet::new();
        let mut seen = BTreeSet::new();
        let mut todo: Vec<String> =
            out.iter().filter(|p| p.ends_with("conftest.py") || is_runner_script(p)).cloned().chain([path.to_string()]).collect();
        while let Some(file) = todo.pop() {
            if !seen.insert(file.clone()) {
                continue;
            }
            if seen.len() > FILES_MAX {
                why.insert(format!("it has more than {FILES_MAX} files"));
                break;
            }
            let direct = self.direct(&file);
            why.extend(direct.open.iter().map(|w| if file == path { w.to_string() } else { format!("{file}: {w}") }));
            todo.extend(direct.files.iter().cloned());
            if !file.ends_with(PACKAGE) {
                out.insert(file);
            }
        }
        (out, why.into_iter().take(5).collect())
    }

    /// The files that `text` loads when it stands in `path`; None when it names one Fox cannot find.
    pub(crate) fn loaded_by(&mut self, path: &str, text: &str) -> Option<BTreeSet<String>> {
        let mut out = Direct::default();
        match family(path) {
            "js" => self.javascript(path, text, &mut out),
            "python" => self.python(path, text, &mut out),
            _ => {}
        }
        out.open.is_empty().then_some(out.files)
    }

    /// The directory of the project that `path` belongs to: one with its own lockfile stands alone.
    pub(crate) fn own_project(&self, path: &str) -> String {
        const LOCKS: &[&str] = &[
            "pnpm-lock.yaml",
            "package-lock.json",
            "yarn.lock",
            "bun.lock",
            "bun.lockb",
            "Cargo.lock",
            "uv.lock",
            "poetry.lock",
            "go.mod",
        ];
        let alone = |d: &&str| LOCKS.iter().any(|lock| self.files.contains(&join(d, lock)));
        upward(parent(path)).find(alone).filter(|d| !d.is_empty()).map_or(String::new(), |d| format!("{d}/"))
    }

    /// Where a computed name in `path` can lead: the package of a script, else anywhere.
    pub(crate) fn area(&self, path: &str) -> String {
        let package = || upward(parent(path)).find(|d| self.files.contains(&join(d, "package.json"))).filter(|d| !d.is_empty());
        (family(path) == "js").then(package).flatten().map_or(String::new(), |d| format!("{d}/"))
    }

    pub(crate) fn sources(&self) -> Vec<String> {
        let mut all: Vec<String> = self.files.iter().filter(|p| FOLLOWED.contains(&family(p))).cloned().collect();
        all.sort();
        all
    }

    /// JavaScript packages of the project: name, then directory.
    pub(crate) fn packages(&self) -> Arc<HashMap<String, String>> {
        self.packages.clone()
    }

    pub(crate) fn has(&self, path: &str) -> bool {
        self.files.contains(path)
    }
}

/// Languages whose imports Fox follows.
pub(crate) const FOLLOWED: &[&str] = &["js", "python", "go", "rust", "swift", "jvm"];

/// The dependencies of each test file in `paths`.
pub(crate) fn of(c: &Connection, p: &crate::project::Project, paths: &BTreeSet<&str>) -> Result<Depends> {
    let mut deps = Deps::new(c, p.id, &p.root)?;
    let mut places: HashMap<String, usize> = HashMap::new();
    let mut out = Depends::default();
    for path in paths {
        let (files, why) = deps.all(path);
        let on = files
            .into_iter()
            .map(|file| {
                *places.entry(file.clone()).or_insert_with(|| {
                    out.files.push(file);
                    out.files.len() - 1
                })
            })
            .collect();
        out.tests.push(TestFile { path: path.to_string(), on, complete: why.is_empty(), why });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_module_loaded_by_a_string_is_named() {
        let names = |text: &str| super::computed_names(text);
        assert_eq!(names("import_module('a.b')\n"), Some(vec!["a.b".into()]));
        assert_eq!(names("__import__('lib.mock',\n    None, None, ['x'])\n"), Some(vec!["lib.mock".into()]));
        assert_eq!(names("import_module(f'a.plugins.{name}')\n"), Some(vec!["a.plugins.".into()]));
        assert_eq!(names("import_module('a.models.' + name)\n"), Some(vec!["a.models.".into()]));
        assert_eq!(names("LAZY = {'X': 'a.x'}\nimport_module(LAZY[name])\n"), Some(vec!["X".into(), "a.x".into()]));
        assert_eq!(names("pytest_plugins = ['a.fixtures']\n"), Some(vec!["a.fixtures".into()]));
        assert_eq!(names("from importlib import import_module\n"), Some(vec![]));
        let test = "@pytest.mark.parametrize('module,name', [('a.b', 'c')])\ndef test_x(module, name):\n    import_module(module)\n";
        assert!(names(test).unwrap().contains(&"a.b".to_string()));
    }

    #[test]
    fn a_module_name_from_elsewhere_stays_open() {
        for text in [
            "def load(name):\n    import_module(name)\n",
            "import_module(f'{package}.x')\n",
            "import_module('.x', package)\n",
            "from a import LAZY\nimport_module(LAZY[name])\n",
            "@pytest.mark.parametrize('module', MODULES)\ndef test_x(module):\n    import_module(module)\n",
            "import_module('a' + name)\n",
            "import_module(self.name)\n",
            "pytest_plugins = PLUGINS\n",
        ] {
            assert_eq!(super::computed_names(text), None, "{text}");
        }
    }

    #[test]
    fn a_fixed_directory_bounds_a_computed_name() {
        assert_eq!(super::fixed_dir("./parts/${name}.json"), Some("./parts"));
        assert_eq!(super::fixed_dir("../a/b/*.bcmap"), Some("../a/b"));
        assert_eq!(super::fixed_dir("${root}/x"), None);
        assert_eq!(super::fixed_dir("/x/*.ts"), None);
    }
}
