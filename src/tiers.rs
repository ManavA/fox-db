//! Tiered ignore rules. Resolution order: built-in deny list -> per-project override
//! (`~/.foxdb/projects/<name>.toml`) -> `.gitignore` (applied by the walker) -> defaults by type.
//!
//! The deny list is absolute: it applies to git-tracked files too and is re-checked at the
//! file-open guard.

use globset::{Glob, GlobSet, GlobSetBuilder};
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Tier {
    /// Never read, never recorded beyond (at most) the directory name.
    Skip = 0,
    /// Path, size, mtime and counts only. Contents never opened.
    NameOnly = 1,
    /// Full-text indexed.
    Text = 2,
    /// Code (symbols arrive in M2; M1 records the file).
    Code = 3,
}

/// Directory names that are never descended into, anywhere in the tree.
const SKIP_DIR_NAMES: &[&str] = &[
    ".git",
    ".build",
    ".Archives",
    ".Exports",
    ".DeviceBuilds",
    "DerivedData",
    "node_modules",
    ".gradle",
    "Pods",
    ".swiftpm",
    ".venv",
    "__pycache__",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    ".hypothesis",
    ".tox",
    ".nox",
    ".eggs",
    ".ipynb_checkpoints",
    ".nyc_output",
    ".parcel-cache",
    ".turbo",
    ".codanna",
    ".fastembed_cache",
    ".codebase-memory",
    ".graphicle",
    ".foxdb",
];
/// Directory names recorded as one name-only summary node, never descended for content.
const NAME_ONLY_DIR_NAMES: &[&str] = &[".agent-review", ".playwright-cli", ".remember-archive"];
/// Relative directory paths (from project root) recorded name-only.
const NAME_ONLY_DIR_PATHS: &[&str] = &["docs/design", "docs/captures", "SP"];
/// Relative directory paths skipped entirely.
const SKIP_DIR_PATHS: &[&str] = &[".claude/worktrees", "exports", ".server-work"];

const CODE_EXT: &[&str] = &[
    "swift", "kt", "kts", "java", "py", "rs", "c", "h", "m", "mm", "cpp", "cc", "hpp", "go", "js", "jsx", "ts", "tsx", "rb", "php", "cs",
    "scala", "lua", "zig", "dart", "sql", "proto", "pyi", "mjs", "cjs", "mts", "cts", "cxx", "hh", "hxx", "sc",
];
const TEXT_EXT: &[&str] = &[
    "md",
    "markdown",
    "txt",
    "rst",
    "adoc",
    "json",
    "yaml",
    "yml",
    "toml",
    "sh",
    "bash",
    "zsh",
    "fish",
    "plist",
    "xml",
    "gradle",
    "properties",
    "cfg",
    "ini",
    "csv",
    "tsv",
    "html",
    "css",
    "xcconfig",
    "entitlements",
    "strings",
    "log",
];

pub const TEXT_MAX_BYTES: u64 = 256 * 1024;
pub const MARKDOWN_MAX_BYTES: u64 = 16 * 1024 * 1024;
pub const LOG_EDGE_BYTES: usize = 64 * 1024;

/// Hard secret deny list, by file name. Applies even to tracked files. Never opened.
pub fn is_secret_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    const EXT: &[&str] = &[
        ".p8",
        ".p12",
        ".pfx",
        ".cer",
        ".crt",
        ".der",
        ".pem",
        ".key",
        ".mobileprovision",
        ".provisionprofile",
        ".keystore",
        ".jks",
        ".gpg",
        ".asc",
        ".kdbx",
        ".ovpn",
    ];
    if EXT.iter().any(|e| lower.ends_with(e)) {
        return true;
    }
    if lower.starts_with("authkey_")
        || lower.starts_with("id_rsa")
        || lower.starts_with("id_ecdsa")
        || lower.starts_with("id_ed25519")
        || lower.starts_with("id_dsa")
    {
        return true;
    }
    if lower == ".env" || lower.starts_with(".env.") || lower.ends_with(".env") {
        return true;
    }
    matches!(
        lower.as_str(),
        "local.xcconfig"
            | ".netrc"
            | ".npmrc"
            | ".pypirc"
            | "credentials"
            | "credentials.json"
            | "secrets.json"
            | "secrets.yaml"
            | "secrets.yml"
            | "service-account.json"
            | "google-services.json"
            | "googleservice-info.plist"
            | ".htpasswd"
            | "keychain.db"
            | "token.json"
    )
}

fn name_of(rel: &str) -> &str {
    rel.rsplit('/').next().unwrap_or(rel)
}

/// Per-project override globs from `~/.foxdb/projects/<name>.toml`:
/// `skip = ["glob", ...]`, `name_only = ["glob", ...]`.
#[derive(Default)]
pub struct Overrides {
    skip: Option<GlobSet>,
    name_only: Option<GlobSet>,
}

#[derive(serde::Deserialize, Default)]
struct OverrideFile {
    #[serde(default)]
    skip: Vec<String>,
    #[serde(default)]
    name_only: Vec<String>,
}

impl Overrides {
    pub fn load(path: &Path) -> Overrides {
        let Ok(text) = std::fs::read_to_string(path) else { return Overrides::default() };
        let Ok(f) = toml::from_str::<OverrideFile>(&text) else { return Overrides::default() };
        Overrides { skip: build(&f.skip), name_only: build(&f.name_only) }
    }
    fn hit(set: &Option<GlobSet>, rel: &str) -> bool {
        set.as_ref().is_some_and(|s| s.is_match(rel))
    }
}

fn build(globs: &[String]) -> Option<GlobSet> {
    if globs.is_empty() {
        return None;
    }
    let mut b = GlobSetBuilder::new();
    for g in globs {
        if let Ok(g) = Glob::new(g) {
            b.add(g);
        }
    }
    b.build().ok()
}

/// Files that tests, compilers and coverage tools write.
const OUTPUT_EXT: &[&str] = &[".pyc", ".pyo", ".profraw", ".profdata", ".gcda", ".gcno", ".tsbuildinfo"];
const OUTPUT_FILES: &[&str] = &[".coverage", "coverage.xml", "coverage-final.json", "lcov.info", ".DS_Store"];

fn is_output_file(name: &str) -> bool {
    OUTPUT_FILES.contains(&name) || name.starts_with(".coverage.") || OUTPUT_EXT.iter().any(|e| name.ends_with(e))
}

/// Output directories whose names source directories have too, by a file each of them holds.
const MARKED: &[(&str, &[&str])] = &[
    ("venv", &["pyvenv.cfg"]),
    ("coverage", &["lcov.info", "coverage-final.json", "lcov-report", "clover.xml"]),
    ("htmlcov", &["status.json", "class_index.html"]),
];

/// Is the untracked file `rel` what a tool wrote, whether or not Git ignores it?
pub fn is_tool_output(root: &Path, rel: &str) -> bool {
    let dirs = rel.rsplit_once('/').map_or("", |(dir, _)| dir).split('/');
    is_output_file(name_of(rel)) || dirs.into_iter().any(|dir| SKIP_DIR_NAMES.contains(&dir)) || in_build_output(root, rel)
}

/// Build manifests whose `target/` sibling is build output (Cargo, Maven, sbt, Gradle, Leiningen).
const TARGET_MANIFESTS: &[&str] = &["Cargo.toml", "pom.xml", "build.sbt", "build.gradle", "build.gradle.kts", "project.clj"];

/// Does Git track a file under directory `rel`? The answer holds for a minute.
fn holds_tracked(root: &Path, rel: &str) -> bool {
    type Seen = std::collections::HashMap<std::path::PathBuf, (std::time::Instant, bool)>;
    static SEEN: std::sync::LazyLock<std::sync::Mutex<Seen>> = std::sync::LazyLock::new(Default::default);
    let dir = root.join(rel);
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((at, tracked)) = seen.get(&dir)
        && at.elapsed() < std::time::Duration::from_secs(60)
    {
        return *tracked;
    }
    let mut git = crate::gitsnap::command(root);
    let out = git.args(["--literal-pathspecs", "ls-files", "-z", "--", rel]).stderr(std::process::Stdio::null()).output();
    let tracked = out.is_ok_and(|o| !o.stdout.is_empty());
    seen.insert(dir, (std::time::Instant::now(), tracked));
    tracked
}

/// Is `rel` (under `root`) an output directory whose name could be a source directory's: a
/// `target` beside a build manifest or with a cache tag, a `venv` or a coverage report? One that holds
/// tracked files is not, nor is a source directory of that name (Linux `drivers/target`).
pub fn is_build_output(root: &Path, rel: &str) -> bool {
    let name = name_of(rel);
    if let Some((_, marks)) = MARKED.iter().find(|(dir, _)| *dir == name) {
        return marks.iter().any(|m| root.join(rel).join(m).exists()) && !holds_tracked(root, rel);
    }
    if name != "target" {
        return false;
    }
    let dir = root.join(rel);
    if dir.join("CACHEDIR.TAG").exists() || dir.join(".rustc_info.json").exists() {
        return true;
    }
    let parent = dir.parent().unwrap_or(root);
    TARGET_MANIFESTS.iter().any(|m| parent.join(m).exists()) && !holds_tracked(root, rel)
}

/// [`classify_dir`], plus the output directories only the file system tells from source.
pub fn classify_dir_at(root: &Path, rel: &str, ov: &Overrides) -> Tier {
    if is_build_output(root, rel) { Tier::Skip } else { classify_dir(rel, ov) }
}

/// True if a directory of `rel` is build output (see [`is_build_output`]).
pub fn in_build_output(root: &Path, rel: &str) -> bool {
    let mut acc = String::new();
    let parts: Vec<&str> = rel.split('/').filter(|p| !p.is_empty() && *p != ".").collect();
    for p in parts.iter().take(parts.len().saturating_sub(1)) {
        if !acc.is_empty() {
            acc.push('/');
        }
        acc.push_str(p);
        if is_build_output(root, &acc) {
            return true;
        }
    }
    false
}

/// Built-in decision for a directory (relative path, `/`-separated, no leading `./`).
pub fn classify_dir(rel: &str, ov: &Overrides) -> Tier {
    let name = name_of(rel);
    if SKIP_DIR_NAMES.contains(&name) || name.starts_with(".DerivedData") || name.ends_with(".xcarchive") || SKIP_DIR_PATHS.contains(&rel) {
        return Tier::Skip;
    }
    if NAME_ONLY_DIR_NAMES.contains(&name)
        || NAME_ONLY_DIR_PATHS.contains(&rel)
        || name.ends_with("-Captures")
        || name.ends_with(".xcassets")
        || name.ends_with(".imageset")
    {
        return Tier::NameOnly;
    }
    if Overrides::hit(&ov.skip, rel) {
        return Tier::Skip;
    }
    if Overrides::hit(&ov.name_only, rel) {
        return Tier::NameOnly;
    }
    Tier::Code // "descend"
}

/// Built-in decision for a file.
pub fn classify_file(rel: &str, size: u64, ov: &Overrides) -> Tier {
    let name = name_of(rel);
    if is_secret_name(name) || is_output_file(name) || Overrides::hit(&ov.skip, rel) {
        return Tier::Skip;
    }
    if Overrides::hit(&ov.name_only, rel) {
        return Tier::NameOnly;
    }
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    if CODE_EXT.contains(&ext.as_str()) {
        return if size <= 2 * 1024 * 1024 { Tier::Code } else { Tier::NameOnly };
    }
    if TEXT_EXT.contains(&ext.as_str()) {
        let cap = if ext == "md" || ext == "markdown" {
            MARKDOWN_MAX_BYTES
        } else if ext == "log" {
            u64::MAX
        } else {
            TEXT_MAX_BYTES
        };
        return if size <= cap { Tier::Text } else { Tier::NameOnly };
    }
    Tier::NameOnly
}

/// True if any component of `rel` is denied (skip or name-only dir) or the file is a secret.
/// Used as the last line of defence at the file-open choke point.
pub fn is_denied_path(rel: &str) -> bool {
    let ov = Overrides::default();
    let mut acc = String::new();
    let parts: Vec<&str> = rel.split('/').filter(|p| !p.is_empty() && *p != ".").collect();
    for (i, p) in parts.iter().enumerate() {
        if !acc.is_empty() {
            acc.push('/');
        }
        acc.push_str(p);
        if i + 1 == parts.len() {
            return is_secret_name(p);
        }
        if classify_dir(&acc, &ov) != Tier::Code {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn secrets() {
        for n in ["AuthKey_ABCDE12345.p8", "certificate.p12", "a.mobileprovision", ".env", ".env.local", "Local.xcconfig", "id_ed25519"] {
            assert!(is_secret_name(n), "{n}");
        }
        for n in ["README.md", "env.swift", "Key.swift", "Base.xcconfig"] {
            assert!(!is_secret_name(n), "{n}");
        }
    }
    #[test]
    fn dirs() {
        let o = Overrides::default();
        assert_eq!(classify_dir(".agent-review", &o), Tier::NameOnly);
        assert_eq!(classify_dir(".DerivedDataPhysicalRelease", &o), Tier::Skip);
        assert_eq!(classify_dir(".claude/worktrees", &o), Tier::Skip);
        assert_eq!(classify_dir("App-Physical-Captures", &o), Tier::NameOnly);
        assert_eq!(classify_dir("Sources", &o), Tier::Code);
        assert!(is_denied_path(".agent-review/PXL-31/x.swift"));
        assert!(is_denied_path("Config/Local.xcconfig"));
        assert!(!is_denied_path("Sources/App/Main.swift"));
        assert_eq!(classify_dir("drivers/target", &o), Tier::Code);
    }
    #[test]
    fn build_output_target() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        for f in ["Cargo.toml", "target/x", "crates/a/pom.xml", "crates/a/target/x", "drivers/target/x", "tagged/target/CACHEDIR.TAG"] {
            std::fs::create_dir_all(r.join(f).parent().unwrap()).unwrap();
            std::fs::write(r.join(f), "").unwrap();
        }
        let o = Overrides::default();
        assert_eq!(classify_dir_at(r, "target", &o), Tier::Skip);
        assert_eq!(classify_dir_at(r, "crates/a/target", &o), Tier::Skip);
        assert_eq!(classify_dir_at(r, "tagged/target", &o), Tier::Skip);
        assert_eq!(classify_dir_at(r, "drivers/target", &o), Tier::Code);
        assert!(in_build_output(r, "target/debug/a.rs"));
        assert!(!in_build_output(r, "drivers/target/core.c"));
    }
    #[test]
    fn tool_output() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        let git = |args: &[&str]| assert!(crate::gitsnap::command(r).args(args).output().unwrap().status.success());
        git(&["init", "-q"]);
        for f in [
            "pom.xml",
            "target/src/a.rs",
            "web/coverage/lcov.info",
            "coverage/plan.py",
            "app/pom.xml",
            "app/target/b.class",
            "venv/pyvenv.cfg",
            "lib/venv/main.py",
        ] {
            std::fs::create_dir_all(r.join(f).parent().unwrap()).unwrap();
            std::fs::write(r.join(f), "").unwrap();
        }
        git(&["add", "target/src/a.rs"]);
        for f in
            ["a/__pycache__/x.txt", "b.pyc", ".pytest_cache/v", "x/.coverage", "web/coverage/a.js", "app/target/b.class", "venv/lib/a.py"]
        {
            assert!(is_tool_output(r, f), "{f}");
        }
        for f in ["a/x.py", "target/src/b.rs", "coverage/plan.py", "lib/venv/main.py", "web/a.js", "mypy_cache/a.py"] {
            assert!(!is_tool_output(r, f), "{f}");
        }
        let o = Overrides::default();
        assert_eq!(classify_dir_at(r, "target", &o), Tier::Code);
        assert_eq!(classify_dir_at(r, "web/coverage", &o), Tier::Skip);
        assert_eq!(classify_dir_at(r, "coverage", &o), Tier::Code);
        assert_eq!(classify_dir(".ruff_cache", &o), Tier::Skip);
        assert_eq!(classify_file("a/x.pyc", 10, &o), Tier::Skip);
    }
    #[test]
    fn files() {
        let o = Overrides::default();
        assert_eq!(classify_file("Sources/A.swift", 10, &o), Tier::Code);
        assert_eq!(classify_file("AGENTS.md", 10, &o), Tier::Text);
        assert_eq!(classify_file("logo.png", 10, &o), Tier::NameOnly);
        assert_eq!(classify_file("big.json", 10 << 20, &o), Tier::NameOnly);
        assert_eq!(classify_file("AuthKey_X.p8", 10, &o), Tier::Skip);
    }
}
