//! Build configuration evidence for Go method sets.

use std::collections::{BTreeSet, HashMap};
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
    expr: Option<Expr>,
    imports_c: bool,
}

enum Expr {
    Tag(String),
    Not(Box<Self>),
    And(Box<Self>, Box<Self>),
    Or(Box<Self>, Box<Self>),
}

impl Build {
    pub(super) fn read(path: &str, root: Node<'_>, source: &[u8], imports_c: bool) -> Option<Self> {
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
        let mut cursor = root.walk();
        let mut expr = None;
        let mut legacy = false;
        for comment in root.named_children(&mut cursor).take_while(|node| node.kind() == "comment") {
            let comment = comment.utf8_text(source).ok()?;
            if let Some(rest) = comment.strip_prefix("//go:build").filter(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace)) {
                if expr.is_some() {
                    return None;
                }
                let mut parser = Parser(rest);
                expr = Some(parser.expr(0)?);
                if !parser.0.trim().is_empty() {
                    return None;
                }
            } else if comment.strip_prefix("//").is_some_and(|c| c.split_whitespace().next() == Some("+build")) {
                legacy = true;
            }
        }
        // A modern directive takes precedence. Legacy syntax is treated as unknown.
        if expr.is_none() && legacy {
            return None;
        }
        Some(Self { os, arch, expr, imports_c })
    }
}

struct Parser<'a>(&'a str);

impl Parser<'_> {
    fn take(&mut self, token: &str) -> bool {
        self.0 = self.0.trim_start();
        if let Some(rest) = self.0.strip_prefix(token) {
            self.0 = rest;
            return true;
        }
        false
    }

    fn expr(&mut self, depth: u8) -> Option<Expr> {
        let mut expr = self.and_expr(depth)?;
        while self.take("||") {
            expr = Expr::Or(Box::new(expr), Box::new(self.and_expr(depth)?));
        }
        Some(expr)
    }

    fn and_expr(&mut self, depth: u8) -> Option<Expr> {
        let mut expr = self.atom(depth)?;
        while self.take("&&") {
            expr = Expr::And(Box::new(expr), Box::new(self.atom(depth)?));
        }
        Some(expr)
    }

    fn atom(&mut self, depth: u8) -> Option<Expr> {
        if depth > 32 || self.0.len() > 512 {
            return None;
        }
        if self.take("(") {
            let expr = self.expr(depth + 1)?;
            return self.take(")").then_some(expr);
        }
        if self.take("!") {
            if self.0.trim_start().starts_with('!') {
                return None;
            }
            return Some(Expr::Not(Box::new(self.atom(depth + 1)?)));
        }
        let n = self.0.bytes().take_while(|c| c.is_ascii_alphanumeric() || *c == b'_' || *c == b'.').count();
        let (tag, rest) = self.0.split_at(n);
        self.0 = rest;
        (!tag.is_empty()).then(|| Expr::Tag(tag.to_owned()))
    }
}

fn os_tag(os: &str, tag: &str) -> bool {
    os == tag || matches!((os, tag), ("android", "linux") | ("illumos", "solaris") | ("ios", "darwin"))
}

impl Expr {
    fn optional_tags<'a>(&'a self, tags: &mut BTreeSet<&'a str>) {
        match self {
            Self::Tag(tag) => {
                // Leave feature and release tags unknown. A known branch may still satisfy the expression.
                if !SYSTEMS.contains(&tag.as_str())
                    && !ARCHES.contains(&tag.as_str())
                    && !tag.contains('.')
                    && !matches!(tag.as_str(), "unix" | "gc" | "gccgo" | "cgo" | "boringcrypto" | "race" | "msan" | "asan")
                {
                    tags.insert(tag);
                }
            }
            Self::Not(expr) => expr.optional_tags(tags),
            Self::And(a, b) | Self::Or(a, b) => {
                a.optional_tags(tags);
                b.optional_tags(tags);
            }
        }
    }

    fn eval(&self, os: &str, arch: &str, cgo: bool, tags: &HashMap<&str, bool>) -> Option<bool> {
        match self {
            Self::Tag(tag) if SYSTEMS.contains(&tag.as_str()) => Some(os_tag(os, tag)),
            Self::Tag(tag) if ARCHES.contains(&tag.as_str()) => Some(arch == tag),
            Self::Tag(tag) if tag == "unix" => Some(!matches!(os, "js" | "plan9" | "wasip1" | "windows")),
            Self::Tag(tag) if tag == "gc" => Some(true),
            Self::Tag(tag) if tag == "gccgo" => Some(false),
            Self::Tag(tag) if tag == "cgo" => Some(cgo),
            Self::Tag(tag) => tags.get(tag.as_str()).copied(),
            Self::Not(expr) => expr.eval(os, arch, cgo, tags).map(|value| !value),
            Self::And(a, b) => match (a.eval(os, arch, cgo, tags), b.eval(os, arch, cgo, tags)) {
                (Some(false), _) | (_, Some(false)) => Some(false),
                (Some(true), Some(true)) => Some(true),
                _ => None,
            },
            Self::Or(a, b) => match (a.eval(os, arch, cgo, tags), b.eval(os, arch, cgo, tags)) {
                (Some(true), _) | (_, Some(true)) => Some(true),
                (Some(false), Some(false)) => Some(false),
                _ => None,
            },
        }
    }
}

pub(super) fn coexist(builds: &[&Build]) -> bool {
    if builds.iter().all(|b| b.os.is_none() && b.arch.is_none() && b.expr.is_none() && !b.imports_c) {
        return true;
    }
    let expressions: Vec<_> = builds.iter().filter_map(|b| b.expr.as_ref()).collect();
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
                        eligible && satisfiable(&expressions, os, arch, cgo, &tags, &mut HashMap::new())
                    })
            })
    })
}

fn supports_cgo(os: &str, arch: &str) -> bool {
    !matches!(os, "js" | "plan9" | "wasip1") && !matches!((os, arch), ("freebsd", "riscv64") | ("openbsd", "ppc64"))
}

fn satisfiable<'a>(exprs: &[&Expr], os: &str, arch: &str, cgo: bool, remaining: &[&'a str], tags: &mut HashMap<&'a str, bool>) -> bool {
    let mut complete = true;
    for expr in exprs {
        match expr.eval(os, arch, cgo, tags) {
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
        satisfiable(exprs, os, arch, cgo, remaining, tags)
    });
    tags.remove(tag);
    found
}
