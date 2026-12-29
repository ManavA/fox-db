//! Build configuration evidence for Go method sets.

use regex::Regex;
use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::sync::LazyLock;
use tree_sitter::Node;

const SYSTEMS: &[&str] = &[
    "aix",
    "android",
    "darwin",
    "dragonfly",
    "freebsd",
    "hurd",
    "illumos",
    "ios",
    "js",
    "linux",
    "nacl",
    "netbsd",
    "openbsd",
    "plan9",
    "solaris",
    "wasip1",
    "windows",
    "zos",
];
const ARCHES: &[&str] = &[
    "386",
    "amd64",
    "amd64p32",
    "arm",
    "arm64",
    "arm64be",
    "armbe",
    "loong64",
    "mips",
    "mips64",
    "mips64le",
    "mips64p32",
    "mips64p32le",
    "mipsle",
    "ppc",
    "ppc64",
    "ppc64le",
    "riscv",
    "riscv64",
    "s390",
    "s390x",
    "sparc",
    "sparc64",
    "wasm",
];
// Use Go distribution targets as witnesses for coexistence.
const TARGETS: &[(&str, &[&str])] = &[
    ("aix", &["ppc64"]),
    ("android", &["386", "amd64", "arm", "arm64"]),
    ("darwin", &["amd64", "arm64"]),
    ("dragonfly", &["amd64"]),
    ("freebsd", &["386", "amd64", "arm", "arm64", "riscv64"]),
    ("illumos", &["amd64"]),
    ("ios", &["amd64", "arm64"]),
    ("js", &["wasm"]),
    ("linux", &["386", "amd64", "arm", "arm64", "loong64", "mips", "mips64", "mips64le", "mipsle", "ppc64", "ppc64le", "riscv64", "s390x"]),
    ("netbsd", &["386", "amd64", "arm", "arm64"]),
    ("openbsd", &["386", "amd64", "arm", "arm64", "ppc64", "riscv64"]),
    ("plan9", &["386", "amd64", "arm"]),
    ("solaris", &["amd64"]),
    ("wasip1", &["wasm"]),
    ("windows", &["386", "amd64", "arm64"]),
];

pub(super) struct Build {
    os: Option<&'static str>,
    arch: Option<&'static str>,
    expressions: Vec<Expr>,
    toolchain: Option<(u32, u32)>,
    imports_c: bool,
}

enum Expr {
    Tag(String),
    Release(Option<u32>),
    Not(Box<Self>),
    And(Box<Self>, Box<Self>),
    Or(Box<Self>, Box<Self>),
}

/// The systems and architectures that the name of a Go file may limit it to.
pub(crate) fn file_name_limits(path: &str) -> Vec<&str> {
    let stem = path.rsplit('/').next().unwrap_or(path).split('.').next().unwrap_or_default();
    let known = |part: &&str| SYSTEMS.contains(part) || ARCHES.contains(part);
    stem.strip_suffix("_test").unwrap_or(stem).split('_').skip(1).filter(known).collect()
}

impl Build {
    pub(super) fn read(project: &Path, path: &str, root: Node<'_>, source: &[u8], imports_c: bool) -> Option<Self> {
        let stem = path.rsplit('/').next()?.strip_suffix(".go")?;
        if stem.starts_with(['.', '_']) {
            return None;
        }
        let stem = stem.split('.').next()?;
        let stem = stem.strip_suffix("_test").unwrap_or(stem);
        let mut suffixes = stem.find('_').map(|i| stem[i + 1..].rsplit('_')).into_iter().flatten();
        let last = suffixes.next().unwrap_or("");
        let arch = ARCHES.iter().copied().find(|&arch| arch == last);
        let os = if arch.is_some() { suffixes.next().unwrap_or("") } else { last };
        let os = SYSTEMS.iter().copied().find(|&system| system == os);
        let source = std::str::from_utf8(source).ok()?;
        let mut cursor = root.walk();
        let mut modern = None;
        for comment in root.named_children(&mut cursor).take_while(|node| node.kind() == "comment") {
            let before = source.get(..comment.start_byte())?.rsplit('\n').next()?;
            if !before.trim_start_matches('\u{feff}').trim().is_empty() {
                continue;
            }
            if let Some(text) = constraint_text(comment.utf8_text(source.as_bytes()).ok()?, "//go:build") {
                if modern.is_some() {
                    return None;
                }
                let mut parser = Parser { rest: text, terms: 0 };
                modern = Some(parser.expr()?);
                if !parser.rest.is_empty() {
                    return None;
                }
            }
        }
        let expressions = match modern {
            Some(expr) => vec![expr],
            None => legacy_constraints(source)?,
        };
        let toolchain = if expressions.iter().any(Expr::has_release) { Some(configured_toolchain(project, path)?) } else { None };
        Some(Self { os, arch, expressions, toolchain, imports_c })
    }
}

static TAG: LazyLock<Regex> = LazyLock::new(|| {
    // Go uses Unicode 17. Add its new letters and digits to regex's Unicode 16 tables.
    Regex::new(concat!(
        r"^[\p{L}\p{Nd}_.\x{88f}\x{c5c}\x{cdc}\x{a7ce}-\x{a7cf}\x{a7d2}\x{a7d4}\x{a7f1}",
        r"\x{10940}-\x{10959}\x{10ec5}-\x{10ec7}\x{11db0}-\x{11ddb}\x{11de0}-\x{11de9}",
        r"\x{16ea0}-\x{16eb8}\x{16ebb}-\x{16ed3}\x{16ff2}-\x{16ff3}\x{187f8}-\x{187ff}",
        r"\x{18d09}-\x{18d1e}\x{18d80}-\x{18df2}\x{1e6c0}-\x{1e6de}\x{1e6e0}-\x{1e6e2}",
        r"\x{1e6e4}-\x{1e6e5}\x{1e6e7}-\x{1e6ed}\x{1e6f0}-\x{1e6f4}\x{1e6fe}-\x{1e6ff}",
        r"\x{2b73a}-\x{2b73f}\x{2cea2}-\x{2cead}\x{323b0}-\x{33479}]+",
    ))
    .unwrap()
});

fn constraint_text<'a>(line: &'a str, prefix: &str) -> Option<&'a str> {
    let rest = line.trim_end().strip_prefix(prefix)?;
    let text = rest.trim_start();
    (rest.is_empty() || rest.len() != text.len()).then_some(text)
}

fn legacy_constraints(source: &str) -> Option<Vec<Expr>> {
    let mut eligible = 0;
    let mut offset = 0;
    let source = source.trim_start_matches('\u{feff}');
    for line in source.split_inclusive('\n') {
        offset += line.len();
        let line = line.trim();
        if line.is_empty() {
            eligible = offset;
        } else if !line.starts_with("//") {
            break;
        }
    }
    source[..eligible]
        .lines()
        .filter_map(|line| constraint_text(line.trim().strip_prefix("//")?.trim_start(), "+build"))
        .map(legacy_expr)
        .collect()
}

fn legacy_expr(text: &str) -> Option<Expr> {
    let mut expr = None;
    let mut terms = 0;
    for clause in text.split_whitespace() {
        let mut conjunction = None;
        for lit in clause.split(',') {
            terms += 1;
            if terms > 101 {
                return None;
            }
            let tag = lit.strip_prefix('!').unwrap_or(lit);
            if TAG.find(tag).is_none_or(|m| m.end() != tag.len()) {
                return None;
            }
            let atom = Expr::tag(tag);
            let atom = if lit == tag { atom } else { Expr::Not(Box::new(atom)) };
            conjunction = Some(combine(conjunction, atom, Expr::And));
        }
        expr = Some(combine(expr, conjunction?, Expr::Or));
    }
    expr
}

fn combine(left: Option<Expr>, right: Expr, op: fn(Box<Expr>, Box<Expr>) -> Expr) -> Expr {
    match left {
        Some(left) => op(Box::new(left), Box::new(right)),
        None => right,
    }
}

static TOOLCHAIN_VERSION: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^go1\.([1-9][0-9]*)(?:\.(0|[1-9][0-9]*))?$").unwrap());
static MINIMUM_VERSION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^1\.([1-9][0-9]*)(?:\.(0|[1-9][0-9]*))?(?:(?:beta|rc)[1-9][0-9]*)?$").unwrap());

fn configured_toolchain(project: &Path, path: &str) -> Option<(u32, u32)> {
    let parent = Path::new(path).parent()?;
    let directory = project.join(parent);
    let workspaces = directory.ancestors().map(|dir| {
        let manifest = dir.join("go.work");
        let relative = manifest.strip_prefix(project).unwrap_or(Path::new("go.work")).to_owned();
        (manifest, relative)
    });
    let modules = parent.ancestors().map(|dir| {
        let relative = dir.join("go.mod");
        (project.join(&relative), relative)
    });
    for (manifest, relative) in workspaces.chain(modules) {
        let metadata = match manifest.symlink_metadata() {
            Ok(metadata) => metadata,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return None,
        };
        let cap = crate::tsindex::MAX_FILE;
        if !metadata.is_file() || metadata.len() > cap {
            return None;
        }
        // A go.work above the project is read from its own directory, by its fixed name.
        let (base, rel) = match manifest.strip_prefix(project) {
            Ok(_) => (project, relative.to_str()?),
            Err(_) => (manifest.parent()?, "go.work"),
        };
        let text = crate::guard::read_text(base, rel, cap as usize, false)?;
        return toolchain_directive(&text);
    }
    None
}

fn toolchain_directive(text: &str) -> Option<(u32, u32)> {
    if text.contains(['\u{fffd}', '\0']) {
        return None;
    }
    let mut inside_block = false;
    let mut toolchain = None;
    let mut minimum = None;
    for line in text.lines() {
        let line = line.split_once("//").map_or(line, |(line, _)| line).trim();
        if line.ends_with('(') {
            if inside_block {
                return None;
            }
            inside_block = true;
            continue;
        }
        if line == ")" {
            if !inside_block {
                return None;
            }
            inside_block = false;
            continue;
        }
        let mut fields = line.split_ascii_whitespace();
        if let Some(directive @ ("toolchain" | "go")) = fields.next() {
            let version = if directive == "toolchain" { &mut toolchain } else { &mut minimum };
            if inside_block || version.is_some() {
                return None;
            }
            *version = Some(fields.next()?);
            if fields.next().is_some() {
                return None;
            }
        }
    }
    if inside_block {
        return None;
    }
    let version = TOOLCHAIN_VERSION.captures(toolchain?)?;
    let minor = version.get(1)?.as_str().parse().ok()?;
    let patch = match version.get(2) {
        Some(patch) if minor >= 21 || patch.as_str() != "0" => patch.as_str().parse().ok()?,
        None if minor < 21 => 0,
        _ => return None,
    };
    if let Some(minimum) = minimum {
        let minimum = MINIMUM_VERSION.captures(minimum)?;
        let min_minor = minimum.get(1)?.as_str().parse().ok()?;
        let min_patch = minimum.get(2).map_or("0", |patch| patch.as_str()).parse().ok()?;
        if (minor, patch) < (min_minor, min_patch) {
            return None;
        }
    }
    Some((minor, patch))
}

struct Parser<'a> {
    rest: &'a str,
    terms: usize,
}

impl Parser<'_> {
    fn take(&mut self, token: &str) -> bool {
        self.rest = self.rest.trim_start_matches([' ', '\t']);
        if let Some(rest) = self.rest.strip_prefix(token) {
            self.rest = rest;
            return true;
        }
        false
    }

    fn expr(&mut self) -> Option<Expr> {
        let mut expr = self.and_expr()?;
        while self.take("||") {
            expr = Expr::Or(Box::new(expr), Box::new(self.and_expr()?));
        }
        Some(expr)
    }

    fn and_expr(&mut self) -> Option<Expr> {
        let mut expr = self.not_expr()?;
        while self.take("&&") {
            expr = Expr::And(Box::new(expr), Box::new(self.not_expr()?));
        }
        Some(expr)
    }

    fn not_expr(&mut self) -> Option<Expr> {
        self.terms += 1;
        if self.terms > 1000 {
            return None;
        }
        if self.take("!") {
            return Some(Expr::Not(Box::new(self.atom()?)));
        }
        self.atom()
    }

    fn atom(&mut self) -> Option<Expr> {
        if self.take("(") {
            let expr = self.expr()?;
            return self.take(")").then_some(expr);
        }
        let end = TAG.find(self.rest)?.end();
        let (tag, rest) = self.rest.split_at(end);
        self.rest = rest;
        Some(Expr::tag(tag))
    }
}

fn os_tag(os: &str, tag: &str) -> bool {
    os == tag || matches!((os, tag), ("android", "linux") | ("illumos", "solaris") | ("ios", "darwin"))
}

impl Expr {
    fn tag(tag: &str) -> Self {
        if let Some((major, minor)) = tag.strip_prefix("go").and_then(|version| version.split_once('.'))
            && [major, minor].iter().all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
        {
            let supported_minor = (major == "1" && !minor.starts_with('0')).then(|| minor.parse().ok()).flatten();
            return Self::Release(supported_minor);
        }
        Self::Tag(tag.to_owned())
    }

    fn has_release(&self) -> bool {
        match self {
            Self::Release(_) => true,
            Self::Tag(_) => false,
            Self::Not(expr) => expr.has_release(),
            Self::And(a, b) | Self::Or(a, b) => a.has_release() || b.has_release(),
        }
    }

    fn optional_tags<'a>(&'a self, tags: &mut BTreeSet<&'a str>) {
        match self {
            Self::Tag(tag) => {
                // Keep dotted toolchain feature tags unknown.
                if !SYSTEMS.contains(&tag.as_str())
                    && !ARCHES.contains(&tag.as_str())
                    && !tag.contains('.')
                    && !matches!(tag.as_str(), "unix" | "gc" | "gccgo" | "cgo" | "boringcrypto" | "race" | "msan" | "asan")
                {
                    tags.insert(tag);
                }
            }
            Self::Release(_) => {}
            Self::Not(expr) => expr.optional_tags(tags),
            Self::And(a, b) | Self::Or(a, b) => {
                a.optional_tags(tags);
                b.optional_tags(tags);
            }
        }
    }

    fn eval(&self, os: &str, arch: &str, cgo: bool, release_minor: Option<u32>, tags: &HashMap<&str, bool>) -> Option<bool> {
        match self {
            Self::Tag(tag) if SYSTEMS.contains(&tag.as_str()) => Some(os_tag(os, tag)),
            Self::Tag(tag) if ARCHES.contains(&tag.as_str()) => Some(arch == tag),
            Self::Tag(tag) if tag == "unix" => Some(!matches!(os, "js" | "plan9" | "wasip1" | "windows")),
            Self::Tag(tag) if tag == "gc" => Some(true),
            Self::Tag(tag) if tag == "gccgo" => Some(false),
            Self::Tag(tag) if tag == "cgo" => Some(cgo),
            Self::Tag(tag) => tags.get(tag.as_str()).copied(),
            Self::Release(minor) => Some((*minor)? <= release_minor?),
            Self::Not(expr) => expr.eval(os, arch, cgo, release_minor, tags).map(|value| !value),
            Self::And(a, b) => match (a.eval(os, arch, cgo, release_minor, tags), b.eval(os, arch, cgo, release_minor, tags)) {
                (Some(false), _) | (_, Some(false)) => Some(false),
                (Some(true), Some(true)) => Some(true),
                _ => None,
            },
            Self::Or(a, b) => match (a.eval(os, arch, cgo, release_minor, tags), b.eval(os, arch, cgo, release_minor, tags)) {
                (Some(true), _) | (_, Some(true)) => Some(true),
                (Some(false), Some(false)) => Some(false),
                _ => None,
            },
        }
    }
}

pub(super) fn coexist(builds: &[&Build]) -> bool {
    if builds.iter().all(|b| b.os.is_none() && b.arch.is_none() && b.expressions.is_empty() && !b.imports_c) {
        return true;
    }
    let mut toolchains = builds.iter().filter_map(|build| build.toolchain);
    let toolchain = toolchains.next();
    if toolchains.any(|version| Some(version) != toolchain) {
        return false;
    }
    let release_minor = toolchain.map(|(minor, _)| minor);
    let expressions: Vec<_> = builds.iter().flat_map(|build| &build.expressions).collect();
    let mut tags = BTreeSet::new();
    for expr in &expressions {
        expr.optional_tags(&mut tags);
    }
    if tags.len() > 10 {
        return false;
    }
    let tags: Vec<_> = tags.into_iter().collect();
    TARGETS.iter().any(|&(os, arches)| {
        builds.iter().all(|b| b.os.is_none_or(|tag| os_tag(os, tag)))
            && arches.iter().any(|&arch| {
                builds.iter().all(|b| b.arch.is_none_or(|tag| arch == tag))
                    && [false, true].into_iter().any(|cgo| {
                        let eligible = if cgo { supports_cgo(os, arch) } else { builds.iter().all(|b| !b.imports_c) };
                        eligible && satisfiable(&expressions, os, arch, cgo, release_minor, &tags, &mut HashMap::new())
                    })
            })
    })
}

fn supports_cgo(os: &str, arch: &str) -> bool {
    !matches!(os, "js" | "plan9" | "wasip1") && !matches!((os, arch), ("freebsd", "riscv64") | ("openbsd", "ppc64"))
}

fn satisfiable<'a>(
    exprs: &[&Expr],
    os: &str,
    arch: &str,
    cgo: bool,
    release_minor: Option<u32>,
    remaining: &[&'a str],
    tags: &mut HashMap<&'a str, bool>,
) -> bool {
    let mut complete = true;
    for expr in exprs {
        match expr.eval(os, arch, cgo, release_minor, tags) {
            Some(false) => return false,
            Some(true) => {}
            None => complete = false,
        }
    }
    if complete {
        return true;
    }
    let Some((&tag, remaining)) = remaining.split_first() else { return false };
    let found = [false, true].into_iter().any(|value| {
        tags.insert(tag, value);
        satisfiable(exprs, os, arch, cgo, release_minor, remaining, tags)
    });
    tags.remove(tag);
    found
}
