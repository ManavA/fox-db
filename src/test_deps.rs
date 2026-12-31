//! The files a test file depends on, so that an old result of it can be told from a current one.
//!
//! The list is wide on purpose: a file too many makes a result stale too early, a file too few
//! makes an old result look current. Where a file loads something that its text does not name, the
//! list is `complete: false`, and any edit may count.

use anyhow::Result;
use regex::Regex;
use rusqlite::Connection;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::rc::Rc;
use std::sync::LazyLock;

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
}

pub(crate) struct Deps<'a> {
    root: &'a Path,
    files: HashSet<String>,
    /// By directory: the files in it.
    by_dir: BTreeMap<String, Vec<String>>,
    /// JavaScript packages of the project: name, then directory.
    packages: HashMap<String, String>,
    /// Go modules of the project: path, then directory.
    modules: Vec<(String, String)>,
    direct: HashMap<String, Rc<Direct>>,
    settings: HashMap<String, Rc<Vec<String>>>,
    json: HashMap<String, Option<Rc<serde_json::Value>>>,
    trees: HashMap<String, Rc<Vec<String>>>,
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

macro_rules! pattern {
    ($name:ident, $text:expr) => {
        static $name: LazyLock<Regex> = LazyLock::new(|| Regex::new($text).expect("pattern"));
    };
}
pattern!(
    JS_LOADS,
    r#"(?:\bfrom|\bimport|\brequire(?:\.resolve)?|\b(?:do|un)?[mM]ock|\bimportActual(?:<[^>(]*>)?|\bURL)\s*\(?\s*["'`]([^"'`\n]+)["'`]"#
);
pattern!(
    JS_OPEN,
    r#"\b(?:import|require)\s*\(\s*(?:/\*[^*]*\*/\s*)?[^"'`\s)/]|import\.meta\.glob|\$\{[^}]*\}[^"'`\n]*["'`]\s*\)\s*(?:\.then|as\b)"#
);
pattern!(
    READS,
    r"\breadFile|\breaddir|\bcreateReadStream|\bread_text\(|\bread_bytes\(|(?:^|[^\w.])open\(|\bFile::open|\bfs::read|\bos\.(?:ReadFile|Open)\b"
);
pattern!(
    STARTS,
    r"\bspawn(?:Sync)?\(|\bexec(?:File)?(?:Sync)?\(|\bsubprocess\b|\bCommand::new|\bexec\.Command|\bProcessBuilder\b|CARGO_BIN_EXE"
);
pattern!(PY_FROM, r"(?m)^[ \t]*from[ \t]+(\.*)[ \t]*([\w.]*)[ \t]+import[ \t]+(\([^)]*\)|[^\n]*)");
pattern!(PY_IMPORT, r"(?m)^[ \t]*import[ \t]+([^\n#]+)");
pattern!(PY_OPEN, r"\bimportlib\b|\b__import__\(|\bpytest_plugins\b");
pattern!(GO_NAME, r#""([\w.~\-]+(?:/[\w.~\-]+)*)""#);
pattern!(RUST_INCLUDE, r#"include(?:_str|_bytes)?!\s*\(\s*"([^"]+)""#);

const COMPUTED: &str = "it loads a module by a computed name";
const READS_FILES: &str = "it reads files that the list does not name";
const STARTS_PROGRAM: &str = "it starts a program";
const UNFOUND: &str = "an import of it was not found in the project";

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
            files: all.into_iter().collect(),
            by_dir,
            packages,
            modules,
            direct: HashMap::new(),
            settings: HashMap::new(),
            json: HashMap::new(),
            trees: HashMap::new(),
        })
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

    fn json(&mut self, path: &str) -> Option<Rc<serde_json::Value>> {
        if let Some(known) = self.json.get(path) {
            return known.clone();
        }
        let value = if self.exists(path) { crate::tsjs::read_config(&self.root.join(path)).map(Rc::new) } else { None };
        self.json.insert(path.to_string(), value.clone());
        value
    }

    /// Every file of the project below `dir`.
    fn tree(&mut self, dir: &str) -> Rc<Vec<String>> {
        if let Some(known) = self.trees.get(dir) {
            return known.clone();
        }
        let below = |d: &str| dir.is_empty() || d == dir || d.strip_prefix(dir).is_some_and(|rest| rest.starts_with('/'));
        let all: Vec<String> = self.by_dir.iter().filter(|(d, _)| below(d)).flat_map(|(_, files)| files.iter().cloned()).collect();
        let all = Rc::new(all);
        self.trees.insert(dir.to_string(), all.clone());
        all
    }

    /// The manifests, lockfiles and runner settings that hold for the tests in `dir`.
    fn settings(&mut self, dir: &str) -> Rc<Vec<String>> {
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
        let out = Rc::new(out);
        self.settings.insert(dir.to_string(), out.clone());
        out
    }

    /// The files `path` loads itself.
    pub(crate) fn direct(&mut self, path: &str) -> Rc<Direct> {
        if let Some(known) = self.direct.get(path) {
            return known.clone();
        }
        let mut out = Direct::default();
        let family = family(path);
        if let Some(text) =
            crate::guard::read_text(self.root, path, crate::tsindex::MAX_FILE as usize, false).filter(|_| !family.is_empty())
        {
            match family {
                "js" => self.javascript(path, &text, &mut out),
                "python" => self.python(path, &text, &mut out),
                "go" => self.go(path, &text, &mut out),
                "rust" => self.rust(path, &text, &mut out),
                "swift" => self.whole(path, &["Package.swift"], &mut out),
                "jvm" => self.whole(path, &["settings.gradle", "settings.gradle.kts", "pom.xml"], &mut out),
                _ => {}
            }
            if crate::test_selection::is_test_file(path) {
                if READS.is_match(&text) {
                    out.open.insert(READS_FILES);
                }
                if STARTS.is_match(&text) {
                    out.open.insert(STARTS_PROGRAM);
                }
            }
        }
        let out = Rc::new(out);
        self.direct.insert(path.to_string(), out.clone());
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
        if JS_OPEN.is_match(text) {
            out.open.insert(COMPUTED);
        }
        for found in JS_LOADS.captures_iter(text) {
            let whole = found.get(0).map_or("", |m| m.as_str());
            let specifier = found[1].split(['?', '#']).next().filter(|s| !s.is_empty()).unwrap_or(&found[1]).to_string();
            if specifier.contains("${") {
                out.open.insert(COMPUTED);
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
        if PY_OPEN.is_match(text) {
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
        let source = |path: &&String| path.ends_with(".go");
        let tests = path.ends_with("_test.go");
        let own = |path: &&String| tests || !path.ends_with("_test.go");
        out.files.extend(self.by_dir.get(dir).into_iter().flatten().filter(source).filter(own).cloned());
        let data = self.tree(&join(dir, "testdata"));
        out.files.extend(data.iter().cloned());
        if text.contains("//go:embed") {
            out.open.insert(READS_FILES);
        }
        for found in GO_NAME.captures_iter(text) {
            let import = &found[1];
            let home = self.modules.iter().find_map(|(name, dir)| {
                let rest = import.strip_prefix(name.as_str())?;
                (rest.is_empty() || rest.starts_with('/'))
                    .then(|| join(dir, rest.trim_start_matches('/')).trim_end_matches('/').to_string())
            });
            if let Some(home) = home {
                let files = self.by_dir.get(&home).into_iter().flatten();
                out.files.extend(files.filter(source).filter(|p| !p.ends_with("_test.go")).cloned());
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
        let Some(dir) = upward(parent(path)).find(|d| self.files.contains(&join(d, "Cargo.toml"))).map(str::to_string) else { return };
        let manifest: Option<toml::Table> = crate::test_run::read(self.root, &join(&dir, "Cargo.toml")).and_then(|t| t.parse().ok());
        let own = self.tree(&dir);
        out.files.extend(own.iter().filter(|p| p.ends_with(".rs")).cloned());
        out.files.insert(join(&dir, "Cargo.toml"));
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

    /// The sources of the whole build around `path`: the build tool decides what a test sees.
    fn whole(&mut self, path: &str, manifests: &[&str], out: &mut Direct) {
        let home = upward(parent(path)).filter(|d| manifests.iter().any(|m| self.files.contains(&join(d, m)))).last().map(str::to_string);
        if home.is_none() {
            out.open.insert("no build file above it was read");
        }
        let family = family(path);
        let all = self.tree(home.as_deref().unwrap_or(""));
        let build = |p: &String| p.ends_with(".gradle") || p.ends_with(".gradle.kts") || p.ends_with("Package.swift");
        out.files.extend(all.iter().filter(|p| self::family(p) == family || build(p)).cloned());
    }

    /// Everything the test file `path` depends on, and why the list may lack something.
    pub(crate) fn all(&mut self, path: &str) -> (BTreeSet<String>, Vec<String>) {
        let mut out: BTreeSet<String> = self.settings(parent(path)).iter().cloned().collect();
        let mut why = BTreeSet::new();
        let mut packages = BTreeSet::new();
        let mut todo: Vec<String> = out.iter().filter(|p| p.ends_with("conftest.py")).cloned().chain([path.to_string()]).collect();
        out.insert(path.to_string());
        while let Some(file) = todo.pop() {
            if out.len() > FILES_MAX {
                why.insert(format!("it has more than {FILES_MAX} files"));
                break;
            }
            // One build unit: the first file of it stands for all.
            let unit = match family(&file) {
                "rust" => upward(parent(&file)).find(|d| self.files.contains(&join(d, "Cargo.toml"))).map(str::to_string),
                "swift" | "jvm" => Some("*".to_string()),
                _ => None,
            };
            let include = crate::guard::read_text(self.root, &file, 1 << 20, false).is_some_and(|t| t.contains("include"));
            if unit.is_some_and(|unit| !packages.insert(unit)) && !(file.ends_with(".rs") && include) {
                continue;
            }
            let direct = self.direct(&file);
            why.extend(direct.open.iter().map(|w| if file == path { w.to_string() } else { format!("{file}: {w}") }));
            for next in &direct.files {
                if out.insert(next.clone()) {
                    if next.ends_with("Cargo.toml") {
                        let dir = parent(next).to_string();
                        let first = self.tree(&dir).iter().find(|p| p.ends_with(".rs") && parent(p) != dir).cloned();
                        todo.extend(first);
                    } else {
                        todo.push(next.clone());
                    }
                }
            }
        }
        (out, why.into_iter().take(5).collect())
    }
}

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
