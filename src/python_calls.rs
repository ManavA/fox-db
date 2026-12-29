//! The bindings that can justify a certain Python call.

use super::{Def, Ref};
use std::collections::{HashMap, HashSet};
use std::io::ErrorKind;
use std::path::Path;
use std::rc::Rc;
use tree_sitter::Node;

pub(super) const LOCAL: &str = "py:local-def";
/// A call that precedes its module-level def in the source.
pub(super) const LOCAL_LATER: &str = "py:local-def:later";
pub(super) const IMPORT: &str = "py:from:";
pub(super) const UNKNOWN_WRITE: &str = "*";
/// A runner can start a module with names already in its globals, which a call can reach before the def runs.
pub(super) const SEEDED_GLOBALS: &str = "+";

/// An import can find another module than the one its name leads to in the project.
pub(super) const LOOKUP: &str = "!";
/// Every name of an object, where a record of a write holds a name.
pub(super) const ANY: &str = "*";
/// `BINDS name`: a name a package's `__init__.py` may bind.
pub(super) const BINDS: &str = "^";
/// Marks a write through a call, which can reach the import system through an object of any kind.
pub(super) const CALLED: &str = "!";
/// Marks a call that is given a module and a name, and may replace that name.
pub(super) const PASSED: &str = "?";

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

/// Where the project that holds a file keeps its top-level packages.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Layout {
    /// Directories from the repository root. The repository root itself always counts.
    roots: Vec<String>,
    /// The project's settings put packages where these rules cannot follow.
    unknown: bool,
}

/// The [`Layout`] of each directory asked about.
#[derive(Default)]
pub(crate) struct Layouts(HashMap<String, Rc<Layout>>);

impl Layouts {
    /// The nearest `pyproject.toml`, `setup.cfg` or `setup.py` in or above `dir` decides.
    pub(crate) fn of(&mut self, root: &Path, dir: &str) -> Rc<Layout> {
        if let Some(known) = self.0.get(dir) {
            return known.clone();
        }
        let layout = match layout_in(root, dir) {
            Some(layout) => Rc::new(layout),
            None if dir.is_empty() => Rc::default(),
            None => self.of(root, super::dir_of(dir)),
        };
        self.0.insert(dir.to_string(), layout.clone());
        layout
    }

    /// The root that holds the top-level module `first` for `caller`, when only one does.
    /// `holds` tells whether a directory has a module or package of that name.
    pub(crate) fn root_of(&mut self, root: &Path, caller: &str, holds: impl Fn(&str) -> bool) -> Option<String> {
        let layout = self.of(root, super::dir_of(caller));
        if layout.unknown {
            return None;
        }
        let mut found = std::iter::once("").chain(layout.roots.iter().map(String::as_str)).filter(|dir| holds(dir));
        let only = found.next()?;
        found.next().is_none().then(|| only.to_string())
    }
}

pub(crate) fn under(dir: &str, name: &str) -> String {
    if dir.is_empty() { name.to_string() } else { format!("{dir}/{name}") }
}

/// `None` when `dir` holds no project settings.
fn layout_in(root: &Path, dir: &str) -> Option<Layout> {
    let read = |name: &str| match std::fs::symlink_metadata(root.join(dir).join(name)) {
        Err(err) if err.kind() == ErrorKind::NotFound => Some(None),
        Ok(file) if file.is_file() && file.len() <= super::MAX_FILE => {
            std::fs::read_to_string(root.join(dir).join(name)).ok().map(|text| Some(text.replace("\r\n", "\n")))
        }
        _ => None,
    };
    let unknown = || Some(Layout { roots: vec![], unknown: true });
    let (Some(pyproject), Some(cfg), Some(setup)) = (read("pyproject.toml"), read("setup.cfg"), read("setup.py")) else {
        return unknown();
    };
    if pyproject.is_none() && cfg.is_none() && setup.is_none() {
        return None;
    }
    let mut stated: Vec<String> = vec![];
    if let Some(text) = &pyproject {
        let Some(roots) = text.parse::<toml::Table>().ok().and_then(|table| pyproject_roots(&table)) else { return unknown() };
        stated.extend(roots);
    }
    if let Some(text) = &cfg {
        let Some(roots) = setup_cfg_roots(text) else { return unknown() };
        stated.extend(roots);
    }
    if let Some(text) = &setup
        && let Some((_, value)) = text.split_once("package_dir")
    {
        // `package_dir={"": "src"}`; anything else would need Python to run.
        let value: String = value.chars().filter(|c| !c.is_whitespace()).map(|c| if c == '\'' { '"' } else { c }).take(200).collect();
        let source = value.strip_prefix("={\"\":\"").and_then(|rest| rest.split_once("\"}")).map(|(source, _)| source);
        let Some(source) = source.filter(|_| text.matches("package_dir").count() == 1) else { return unknown() };
        stated.push(source.to_string());
    }
    let mut roots = vec![];
    for path in &stated {
        let path = path.trim_start_matches("./").trim_end_matches('/');
        if path.starts_with('/') || path.contains(['\\', '*']) || path.split('/').any(|part| part == "..") {
            return unknown();
        }
        roots.push(if matches!(path, "" | ".") { dir.to_string() } else { under(dir, path) });
    }
    // Setuptools, hatch, flit, poetry, pdm and uv find packages in `src` when nothing is stated.
    // A `setup.py` that names its packages may keep them elsewhere.
    if stated.is_empty() {
        let source = under(dir, "src");
        if !root.join(&source).is_dir() {
            roots.push(dir.to_string());
        } else if setup.is_none_or(|text| !text.contains("packages") && !text.contains("py_modules")) {
            roots.push(source);
        }
    }
    roots.retain(|root| !root.is_empty());
    roots.sort_unstable();
    roots.dedup();
    Some(Layout { roots, unknown: false })
}

/// The package directories a `pyproject.toml` states. `None` when it states them in a way these
/// rules cannot follow, such as one package mapped to another directory.
fn pyproject_roots(config: &toml::Table) -> Option<Vec<String>> {
    let at = |path: &str| {
        let mut parts = path.split('.');
        let first = config.get(parts.next()?)?;
        parts.try_fold(first, |value, part| value.get(part))
    };
    let text = |value: &toml::Value| value.as_str().map(str::to_string);
    let mut out = vec![];
    if let Some(map) = at("tool.setuptools.package-dir") {
        for (package, source) in map.as_table()? {
            out.push(text(source).filter(|_| package.is_empty())?);
        }
    }
    for key in ["tool.setuptools.packages.find.where", "tool.hatch.build.targets.wheel.sources", "tool.hatch.build.sources"] {
        if let Some(sources) = at(key) {
            for source in sources.as_array()? {
                out.push(text(source)?);
            }
        }
    }
    for key in ["tool.hatch.build.targets.wheel.packages", "tool.hatch.build.packages"] {
        if let Some(packages) = at(key) {
            for package in packages.as_array()? {
                out.push(super::dir_of(package.as_str()?.trim_end_matches('/')).to_string());
            }
        }
    }
    if let Some(packages) = at("tool.poetry.packages") {
        for package in packages.as_array()? {
            if package.get("to").is_some() {
                return None;
            }
            out.push(package.get("from").map_or(Some(String::new()), text)?);
        }
    }
    for key in ["tool.pdm.build.package-dir", "tool.uv.build-backend.module-root", "tool.maturin.python-source"] {
        if let Some(source) = at(key) {
            out.push(text(source)?);
        }
    }
    Some(out)
}

/// The same for a `setup.cfg`.
fn setup_cfg_roots(text: &str) -> Option<Vec<String>> {
    let (mut section, mut key) = ("", String::new());
    let mut out = vec![];
    for line in text.lines() {
        let entry = line.trim();
        if entry.is_empty() || entry.starts_with(['#', ';']) {
            continue;
        }
        if let Some(name) = line.strip_prefix('[') {
            (section, key) = (name.split(']').next()?.trim(), String::new());
            continue;
        }
        let value = if line.starts_with([' ', '\t']) {
            entry
        } else {
            let (name, value) = entry.split_once(['=', ':'])?;
            key = name.trim().replace('-', "_");
            value.trim()
        };
        if value.is_empty() {
            continue;
        }
        match (section, key.as_str()) {
            ("options", "package_dir") => {
                for map in value.split(',').map(str::trim).filter(|map| !map.is_empty()) {
                    let (package, source) = map.split_once('=')?;
                    if !package.trim().is_empty() {
                        return None;
                    }
                    out.push(source.trim().to_string());
                }
            }
            ("options.packages.find" | "options.packages.find_namespace", "where") => out.push(value.to_string()),
            _ => {}
        }
    }
    Some(out)
}

pub(crate) fn unshadowed(root: &Path, layouts: &mut Layouts, caller: &str, via: &str, target: &str, name: &str) -> bool {
    let target = root.join(target);
    if let Some(module) = via.strip_prefix(IMPORT) {
        let first = module.split('.').next().unwrap_or_default();
        let module_path = module.replace('.', "/");
        let is_target = |stem: &Path| target == stem.with_extension("py") || target == stem.join("__init__.py");
        // The target's own file may be gone from the checkout: `fox check` asks about it then.
        let holds = |dir: &str| {
            let stem = root.join(dir).join(first);
            is_target(&root.join(dir).join(&module_path)) || exists_or_unknown(&stem) || exists_or_unknown(&stem.with_extension("py"))
        };
        let Some(source) = layouts.root_of(root, caller, holds) else { return false };
        let source_root = root.join(&source);
        let stem = source_root.join(&module_path);
        let package = stem.join("__init__");
        if !is_target(&stem) {
            return false;
        }
        let mut dir = Path::new(caller).parent();
        while let Some(relative) = dir.filter(|dir| !dir.as_os_str().is_empty()) {
            let local = root.join(relative).join(first);
            if relative != Path::new(&source) && (alternate_module(&local, &target) || alternate_module(&local.join("__init__"), &target)) {
                return false;
            }
            dir = relative.parent();
        }
        for (end, _) in module_path.match_indices('/') {
            let parent = source_root.join(&module_path[..end]);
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

/// Whether an import of `name` may find a module that comes with Python instead of the project's.
pub(super) fn standard_module(name: &str) -> bool {
    listed(STANDARD_MODULES, name)
}

// Every version's names, and the modules CPython loads as it starts.
const STANDARD_MODULES: &str = "__future__ __main__ _abc _aix_support _android_support _apple_support _ast _asyncio _bisect _blake2 _bz2
    _codecs _codecs_cn _codecs_hk _codecs_iso2022 _codecs_jp _codecs_kr _codecs_tw _collections _collections_abc
    _colorize _compat_pickle _compression _contextvars _csv _ctypes _curses _curses_panel _datetime _dbm _decimal
    _dummy_threading _elementtree _frozen_importlib _frozen_importlib_external _functools _gdbm _hashlib _heapq
    _imp _interpchannels _interpqueues _interpreters _io _ios_support _json _locale _lsprof _lzma _markupbase _md5
    _multibytecodec _multiprocessing _opcode _opcode_metadata _operator _osx_support _overlapped _pickle
    _posixshmem _posixsubprocess _py_abc _pydatetime _pydecimal _pyio _pylong _pyrepl _queue _random
    _remote_debugging _scproxy _sha1 _sha2 _sha3 _signal _sitebuiltins _socket _sqlite3 _sre _ssl _stat
    _statistics _string _strptime _struct _suggestions _symtable _sysconfig _thread _threading_local _tkinter
    _tokenize _tracemalloc _typing _uuid _warnings _weakref _weakrefset _winapi _wmi _zoneinfo abc aifc
    annotationlib antigravity argparse array ast asynchat asyncio asyncore atexit audioop base64 bdb binascii
    binhex bisect builtins bz2 cProfile calendar cgi cgitb chunk cmath cmd code codecs codeop collections colorsys
    compileall compression concurrent configparser contextlib contextvars copy copyreg crypt csv ctypes curses
    dataclasses datetime dbm decimal difflib dis distutils doctest dummy_threading email encodings ensurepip enum
    errno faulthandler fcntl filecmp fileinput fnmatch formatter fractions ftplib functools gc genericpath getopt
    getpass gettext glob graphlib grp gzip hashlib heapq hmac html http idlelib imaplib imghdr imp importlib
    inspect io ipaddress itertools json keyword lib2to3 linecache locale logging lzma macpath mailbox mailcap
    marshal math mimetypes mmap modulefinder msilib msvcrt multiprocessing netrc nis nntplib nt ntpath nturl2path
    numbers opcode operator optparse os ossaudiodev parser pathlib pdb pickle pickletools pipes pkgutil platform
    plistlib poplib posix posixpath pprint profile profiling pstats pty pwd py_compile pyclbr pydoc pydoc_data
    pyexpat queue quopri random re readline reprlib resource rlcompleter runpy sched secrets select selectors
    shelve shlex shutil signal site sitecustomize smtpd smtplib sndhdr socket socketserver spwd sqlite3
    sre_compile sre_constants sre_parse ssl stat statistics string stringprep struct subprocess sunau symbol
    symtable sys sysconfig syslog tabnanny tarfile telnetlib tempfile termios test textwrap this threading time
    timeit tkinter token tokenize tomllib trace traceback tracemalloc tty turtle turtledemo types typing
    unicodedata unittest urllib usercustomize uu uuid venv warnings wave weakref webbrowser winreg winsound
    wsgiref xdrlib xml xmlrpc zipapp zipfile zipimport zlib zoneinfo";

const BUILTINS: &str = "abs aiter all anext any ascii bin bool breakpoint bytearray bytes callable chr
    classmethod compile complex copyright credits delattr dict dir divmod display enumerate eval exec
    exit filter float format frozenset get_ipython getattr gettext globals hasattr hash help hex id
    input int isinstance issubclass iter len license list locals map max memoryview min next ngettext
    npgettext object oct open ord pgettext pow print property quit range repr reversed round set
    setattr slice sorted staticmethod str sum super tuple type vars zip";

// Before a module-level def runs, a lookup of its name falls through to builtins. Capitalized
// and underscore names cover the exception classes, constants and names gettext installs.
fn builtin_fallback(name: &str) -> bool {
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

// Spellings that can expose a namespace or write a computed name. A use outside the shapes
// `exempt` accepts records an unknown write.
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
    "patch",
    "reload",
    "syspath_prepend",
];
// Namespaces whose keys alone may be read.
const NAMESPACES: &[&str] = &["__dict__", "__globals__", "__builtins__", "__path__", "f_globals", "f_builtins", "f_locals"];
// A key-only read through `len` or `hasattr` hands a namespace to the builtin, so their names are guarded too.
const TRUSTED_BUILTINS: &[&str] = &["len", "hasattr"];
const IMPORT_SYSTEM: &[&str] = &["sys", "modules", "path", "meta_path", "path_hooks", "path_importer_cache"];
// Modules the import system reads while it loads a file.
const IMPORT_MODULES: &str = "builtins importlib imp _imp _io marshal nt posix runpy sys zipimport _frozen_importlib
    _frozen_importlib_external _bootstrap _bootstrap_external _thread _warnings _weakref";
// What it reads from `sys`, and the parts of a loader or finder.
const IMPORT_NAMES: &str = "modules path meta_path path_hooks path_importer_cache flags implementation pycache_prefix
    dont_write_bytecode _getframe get_data get_code get_source get_filename source_to_code exec_module create_module
    load_module find_spec find_module find_loader is_package path_stats path_mtime set_data invalidate_caches
    module_from_spec spec_from_file_location spec_from_loader cache_from_source source_from_cache decode_source
    open_code loads import_module _find_spec _find_and_load _gcd_import _handle_fromlist _path_importer_cache";
// Builtins it does not call.
const FREE_BUILTINS: &str = "breakpoint copyright credits exit help input license open print quit";

fn listed(list: &str, name: &str) -> bool {
    list.split_whitespace().any(|item| item == name)
}

/// Whether a write of `name` on an unknown object can change how a module loads.
pub(super) fn import_name(name: &str) -> bool {
    dangerous(name) || listed(IMPORT_NAMES, name) || (listed(BUILTINS, name) && !listed(FREE_BUILTINS, name))
}

/// Whether a dotted path passes through a module the import system reads.
pub(super) fn import_path(path: &str) -> bool {
    path.split('.').any(|part| listed(IMPORT_MODULES, part))
}

fn dangerous(name: &str) -> bool {
    FLAGGED.contains(&name)
        || TRUSTED_BUILTINS.contains(&name)
        || IMPORT_SYSTEM.contains(&name)
        || matches!(name, "__class__" | "__bases__" | "__getattribute__" | "globals" | "locals")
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

struct Args<'t> {
    /// Up to the first splat.
    positional: Vec<Node<'t>>,
    keywords: Vec<Node<'t>>,
    splat: bool,
}

impl<'t> Args<'t> {
    fn of(call: Node<'t>) -> Option<Self> {
        let list = call.child_by_field_name("arguments").filter(|a| a.kind() == "argument_list")?;
        let mut args = Args { positional: Vec::new(), keywords: Vec::new(), splat: false };
        for arg in list.named_children(&mut list.walk()) {
            match arg.kind() {
                "comment" => {}
                "list_splat" | "dictionary_splat" => args.splat = true,
                "keyword_argument" => args.keywords.push(arg),
                _ if args.splat => {}
                _ => args.positional.push(arg),
            }
        }
        Some(args)
    }

    /// The argument at `at` or named `name`.
    fn get(&self, at: usize, name: &str, src: &[u8]) -> Option<Node<'t>> {
        self.positional.get(at).copied().or_else(|| {
            let named = |arg: &&Node<'t>| arg.child_by_field_name("name").is_some_and(|n| n.utf8_text(src) == Ok(name));
            self.keywords.iter().find(named)?.child_by_field_name("value")
        })
    }
}

/// A call's positional arguments when it has no others.
fn plain<'t>(call: Node<'t>) -> Option<Vec<Node<'t>>> {
    Args::of(call).filter(|args| args.keywords.is_empty() && !args.splat).map(|args| args.positional)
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
        && plain(call).is_some_and(|args| args.is_empty())
        && let Some(user) = call.parent()
    {
        return membership(call, user) || (matches!(user.kind(), "for_statement" | "for_in_clause") && field(user, "right", call));
    }
    if parent.kind() == "argument_list"
        && let Some(call) = parent.parent()
        && calls_builtin(call, "len", src)
        && plain(call).is_some_and(|args| args == [ns])
    {
        *uses_len = true;
        return true;
    }
    false
}

/// `x.__dict__.copy()`: a fresh dict. A shared `x.__dict__` would let outside code write `x`'s namespace.
fn copied_dict(node: Node, src: &[u8]) -> bool {
    node.kind() == "call"
        && plain(node).is_some_and(|args| args.is_empty())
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

/// Whether a module's own code may bind `name`.
pub(crate) fn module_binds(source: &[u8], name: &str) -> bool {
    let mut parser = tree_sitter::Parser::new();
    let language = crate::lang::for_path("module.py").map(|lang| lang.language());
    let Some(tree) = language.and_then(|language| parser.set_language(&language).ok()).and_then(|()| parser.parse(source, None)) else {
        return true;
    };
    crate::tsjs::named_nodes(tree.root_node()).into_iter().any(|node| {
        let Some(parent) = node.parent().filter(|_| node.kind() == "identifier") else { return node.kind() == "wildcard_import" };
        let text = node.utf8_text(source);
        if text != Ok(name) && text != Ok("__getattr__") {
            return false;
        }
        let mut above: Vec<Node> = std::iter::successors(Some(parent), Node::parent).collect();
        above.reverse();
        let outermost = |nodes: &[Node]| !nodes.iter().any(|a| opens_scope(a.kind()));
        if matches!(parent.kind(), "function_definition" | "class_definition") && field(parent, "name", node) {
            return outermost(&above[..above.len() - 1]);
        }
        text == Ok(name)
            && (parent.kind() == "global_statement"
                || outermost(&above) && (parent.kind() == "aliased_import" || binds(node, parent, &above, name)))
    })
}

/// `hasattr(sys, "name")` for a name outside the import system: the builtin only reads.
fn probes(node: Node, parent: Node, src: &[u8]) -> bool {
    parent.kind() == "argument_list"
        && parent.parent().is_some_and(|call| {
            calls_builtin(call, "hasattr", src)
                && plain(call).is_some_and(|args| {
                    args.len() == 2
                        && args[0] == node
                        && literal(args[1], src).is_some_and(|name| identifier(name) && !IMPORT_SYSTEM.contains(&name))
                })
        })
}

/// A use of a flagged spelling that provably writes no namespace and leaks none.
fn exempt<'t>(node: Node<'t>, name: &str, parent: Node<'t>, ancestors: &[Node<'t>], src: &[u8], uses_len: &mut bool) -> bool {
    if binds(node, parent, ancestors, name) {
        return true;
    }
    let attribute = parent.kind() == "attribute" && field(parent, "attribute", node);
    match name {
        "getattr" => {
            !attribute
                && called(node).and_then(plain).is_some_and(|args| {
                    matches!(args.len(), 2 | 3) && literal(args[1], src).is_some_and(|n| identifier(n) && !dangerous(n))
                })
        }
        "vars" => {
            !attribute && called(node).is_some_and(|call| plain(call).is_some_and(|args| args.len() <= 1) && keys_only(call, src, uses_len))
        }
        _ => {
            attribute && NAMESPACES.contains(&name) && (keys_only(parent, src, uses_len) || (name == "__dict__" && transplant(parent, src)))
        }
    }
}

/// A replacement the source spells: `setattr`, `delattr`, `patch` and their methods, or an
/// assignment to an attribute.
#[derive(Clone, Copy)]
enum Name<'a> {
    Is(&'a str),
    Any,
}

/// The object a replacement writes to.
#[derive(Clone, Copy)]
enum Object<'t, 'a> {
    Expression(Node<'t>),
    /// The module or class a string names.
    Path(&'a str),
}

struct Write<'t, 'a> {
    object: Object<'t, 'a>,
    name: Name<'a>,
    how: How,
}

#[derive(Clone, Copy, PartialEq)]
enum How {
    Assigned,
    /// See [`CALLED`].
    Called,
    /// See [`PASSED`].
    Passed,
}

/// What the names of a file stand for, for the names it binds only once.
#[derive(Default)]
struct Receivers<'a> {
    imports: HashMap<&'a str, String>,
    unclear: HashSet<&'a str>,
    /// Names that several imports bind to different things.
    several: HashSet<&'a str>,
}

enum Receiver {
    /// A dotted path, and the name in this file that leads to it.
    Import(String, String),
    Unknown,
}

impl<'a> Receivers<'a> {
    fn see(&mut self, node: Node<'a>, name: &'a str, parent: Node<'a>, ancestors: &[Node<'a>], src: &'a [u8]) {
        let above = |n: usize| ancestors.len().checked_sub(n).map(|i| ancestors[i]);
        let import = match parent.kind() {
            "attribute" if field(parent, "attribute", node) => return,
            "keyword_argument" if field(parent, "name", node) => return,
            "attribute"
            | "argument_list"
            | "call"
            | "keyword_argument"
            | "comparison_operator"
            | "boolean_operator"
            | "not_operator"
            | "return_statement"
            | "subscript"
            | "interpolation"
            | "decorator"
            | "type"
            | "binary_operator"
            | "pair" => return,
            "assignment" if field(parent, "right", node) => return,
            "dotted_name" => match above(2) {
                Some(import) if import.kind() == "import_statement" => {
                    if parent.named_child(0) != Some(node) {
                        return;
                    }
                    Some(name.to_string())
                }
                Some(import) if import.kind() == "import_from_statement" => {
                    if field(import, "module_name", parent) {
                        return;
                    }
                    imported(import, name, src)
                }
                Some(alias) if alias.kind() == "aliased_import" => return,
                Some(relative) if relative.kind() == "relative_import" => return,
                _ => None,
            },
            "aliased_import" => {
                let target = parent.child_by_field_name("name").and_then(|n| n.utf8_text(src).ok());
                match above(2) {
                    Some(import) if import.kind() == "import_statement" => target.map(str::to_string),
                    Some(import) => target.and_then(|target| imported(import, target, src)),
                    None => None,
                }
            }
            _ => None,
        };
        match import {
            Some(path) if self.imports.get(name).is_none_or(|known| *known == path) => {
                self.imports.insert(name, path);
            }
            import => {
                self.unclear.insert(name);
                if import.is_some() {
                    self.several.insert(name);
                }
            }
        }
    }

    /// `clear`: only for names the file binds once.
    fn receiver(&self, node: Node, clear: bool, src: &[u8]) -> Receiver {
        match node.kind() {
            "identifier" => {
                let name = node.utf8_text(src).unwrap_or_default();
                match self.imports.get(name) {
                    Some(path) if !self.unclear.contains(name) || !clear && !self.several.contains(name) => {
                        Receiver::Import(path.clone(), name.to_string())
                    }
                    _ => Receiver::Unknown,
                }
            }
            "attribute" => {
                match (node.child_by_field_name("object").map(|object| self.receiver(object, clear, src)), attribute_name(node, src)) {
                    (Some(Receiver::Import(path, root)), Some(name)) => Receiver::Import(format!("{path}.{name}"), root),
                    _ => Receiver::Unknown,
                }
            }
            _ => Receiver::Unknown,
        }
    }
}

/// Record what `write` can reach.
fn record(write: &Write, receivers: &Receivers, clear: bool, src: &[u8], writes: &mut HashSet<String>) {
    let name = match write.name {
        Name::Is(name) if !identifier(name) => return,
        Name::Is(name) => name,
        Name::Any => ANY,
    };
    let receiver = match write.object {
        Object::Path(path) => Receiver::Import(path.to_string(), String::new()),
        // What a call is given is worth a guess even when the name may stand for something else.
        Object::Expression(node) if clear || write.how == How::Passed => receivers.receiver(node, write.how != How::Passed, src),
        Object::Expression(_) => Receiver::Unknown,
    };
    // An assignment that spells a flagged name is judged where the name stands.
    let judged = write.how == How::Assigned && FLAGGED.contains(&name);
    let namespace = TRUSTED_BUILTINS.contains(&name) || (name.starts_with("__") && dangerous(name) && !judged);
    let line = match receiver {
        Receiver::Import(path, root) if !namespace => {
            let first = path.split('.').next().unwrap_or_default();
            let library = path.starts_with("importlib.metadata") || path.starts_with("importlib.resources");
            if !listed(IMPORT_MODULES, first) || library {
                let how = match write.how {
                    How::Assigned => "",
                    How::Called => CALLED,
                    How::Passed => PASSED,
                };
                format!("{name}\t{path}\t{root}\t{how}")
            } else if path == "sys" && matches!(name, "path" | "modules") {
                LOOKUP.to_string()
            } else if matches!(first, "sys" | "builtins") && name != ANY && !import_name(name) {
                name.to_string()
            } else {
                UNKNOWN_WRITE.to_string()
            }
        }
        _ if namespace || (write.how == How::Called && (name == ANY || import_name(name))) => UNKNOWN_WRITE.to_string(),
        _ => name.to_string(),
    };
    writes.insert(line);
}

/// The dotted path of `name` in `from module import name`; leading dots stay.
fn imported(import: Node, name: &str, src: &[u8]) -> Option<String> {
    let module = import.child_by_field_name("module_name")?.utf8_text(src).ok()?;
    let dot = if module.ends_with('.') { "" } else { "." };
    module.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.')).then(|| format!("{module}{dot}{name}"))
}

/// The object and name in the string `"package.module.name"`.
fn dotted(text: &str) -> Option<(&str, &str)> {
    text.rsplit_once('.').filter(|(path, name)| path.split('.').all(identifier) && identifier(name))
}

/// The replacements that a use of `setattr`, `delattr`, `__setattr__`, `__delattr__` or `patch`
/// makes. `None` when its arguments do not tell.
fn replacements<'a>(node: Node<'a>, name: &str, parent: Node<'a>, src: &'a [u8]) -> Option<Vec<Write<'a, 'a>>> {
    let attribute = parent.kind() == "attribute" && field(parent, "attribute", node);
    let callee = if attribute { parent } else { node };
    let object = Object::Expression;
    let write = |object: Object<'a, 'a>, name: Name<'a>| Write { object, name, how: How::Called };
    let named = |node: Node<'a>| literal(node, src).map_or(Name::Any, Name::Is);
    let text = |node: Node| matches!(node.kind(), "string" | "concatenated_string");
    let path = |node: Node<'a>| literal(node, src).and_then(dotted).map(|(path, name)| vec![write(Object::Path(path), Name::Is(name))]);
    if name != "patch" {
        let call = Args::of(called(callee)?)?;
        let set = matches!(name, "setattr" | "__setattr__");
        let on = if attribute { parent.child_by_field_name("object") } else { None };
        let bare = !attribute || on.is_some_and(|on| on.kind() == "identifier" && on.utf8_text(src) == Ok("builtins"));
        if name.starts_with("__") {
            // `object.__setattr__(x, name, value)`, or a bound method that has its object.
            let unbound = call.positional.len() == if set { 3 } else { 2 };
            let (on, name) = if unbound { (call.positional[0], call.positional[1]) } else { (on?, *call.positional.first()?) };
            return Some(vec![write(object(on), named(name))]);
        }
        if bare {
            return Some(vec![write(object(*call.positional.first()?), named(*call.positional.get(1)?))]);
        }
        let target = call.get(0, "target", src)?;
        if text(target) {
            let whole = !call.splat && call.get(1, "name", src).is_none_or(|_| set && call.positional.len() == 2);
            return if whole { path(target) } else { None };
        }
        if set && call.positional.len() == 2 && call.get(2, "value", src).is_none() && !call.splat {
            return None;
        }
        return Some(vec![write(object(target), named(call.get(1, "name", src)?))]);
    }
    if let Some(call) = called(callee) {
        let target = Args::of(call)?.get(0, "target", src)?;
        // `client.patch("/items/1")`: no module has such a name.
        if literal(target, src).is_some_and(|text| text.contains(['/', ' '])) {
            return Some(vec![]);
        }
        return path(target);
    }
    let method = callee.parent().filter(|p| p.kind() == "attribute" && field(*p, "object", callee))?;
    let kind = attribute_name(method, src)?;
    let call = Args::of(called(method)?)?;
    match kind {
        "object" => Some(vec![write(object(call.get(0, "target", src)?), named(call.get(1, "attribute", src)?))]),
        "multiple" => {
            let target = call.get(0, "target", src)?;
            let module = literal(target, src);
            if module.map_or(text(target), |module| !module.split('.').all(identifier)) {
                return None;
            }
            let to = || module.map_or_else(|| object(target), Object::Path);
            let mut writes: Vec<_> = call
                .keywords
                .iter()
                .filter_map(|keyword| keyword.child_by_field_name("name")?.utf8_text(src).ok())
                .map(|name| write(to(), Name::Is(name)))
                .collect();
            if call.splat {
                writes.push(write(to(), Name::Any));
            }
            Some(writes)
        }
        "dict" => {
            let target = call.get(0, "in_dict", src)?;
            let environment = |path: &str| path == "os.environ";
            let safe = literal(target, src).map_or_else(|| target.utf8_text(src).is_ok_and(environment), environment);
            (safe || target.kind() == "dictionary").then(Vec::new)
        }
        "stopall" => Some(vec![]),
        _ => None,
    }
}

// Calls that take a module or a name and replace no attribute.
const READERS: &str = "getattr hasattr import_module importorskip find_spec getLogger setitem delitem setenv delenv";

/// The objects and the names that one call or tuple holds.
struct Handed<'t> {
    objects: Vec<Object<'t, 't>>,
    names: Vec<&'t str>,
    /// How many of `names` are strings; the others are keywords and attributes.
    strings: usize,
}

/// What the call or tuple `list` puts side by side: `replace(module, "name", new)`,
/// `replace("package.module.name")`, `stub(module, name=new)`, `when(module).name()`.
fn handed_over<'t>(list: Node<'t>, src: &'t [u8]) -> Vec<Handed<'t>> {
    let call = list.parent().filter(|_| list.kind() == "argument_list");
    let callee = call.and_then(|call| call.child_by_field_name("function"));
    let known = callee.is_some_and(|f| {
        let text = f.utf8_text(src).unwrap_or_default();
        let last = text.rsplit('.').next().unwrap_or_default();
        listed(READERS, last)
            || matches!(last, "setattr" | "delattr" | "__setattr__" | "__delattr__")
            || text.split('.').any(|part| part == "patch")
    });
    if known {
        return vec![];
    }
    let (mut objects, mut names, mut other_names, mut out) = (vec![], vec![], vec![], vec![]);
    for child in list.named_children(&mut list.walk()) {
        let mut value = child;
        if child.kind() == "keyword_argument" {
            other_names.extend(child.child_by_field_name("name").and_then(|name| name.utf8_text(src).ok()));
            let Some(given) = child.child_by_field_name("value") else { continue };
            value = given;
        }
        match value.kind() {
            "identifier" | "attribute" => objects.push(Object::Expression(value)),
            "string" => {
                let Some(text) = literal(value, src) else { continue };
                if let Some((path, name)) = dotted(text) {
                    out.push(Handed { objects: vec![Object::Path(path)], names: vec![name], strings: 1 });
                }
                if text.split('.').all(identifier) && (text.contains('.') || list.named_child(0) == Some(child)) {
                    objects.push(Object::Path(text));
                }
                if identifier(text) {
                    names.push(text);
                }
            }
            _ => {}
        }
    }
    let member = call.and_then(|call| call.parent()).filter(|p| p.kind() == "attribute");
    other_names.extend(member.and_then(|member| attribute_name(member, src)));
    let strings = names.len();
    names.append(&mut other_names);
    out.push(Handed { objects, names, strings });
    out
}

/// Whether `node` is the object of a replacement call, which reads it and keeps nothing.
fn replaced(node: Node, parent: Node, src: &[u8]) -> bool {
    parent.kind() == "argument_list"
        && parent.named_child(0) == Some(node)
        && parent.parent().and_then(|call| call.child_by_field_name("function")).is_some_and(|f| {
            let name = if f.kind() == "attribute" { attribute_name(f, src) } else { f.utf8_text(src).ok() };
            matches!(name, Some("setattr" | "delattr"))
                || (name == Some("object") && f.utf8_text(src).is_ok_and(|text| text == "patch.object" || text.ends_with(".patch.object")))
        })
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
    let mut replacements_seen: Vec<Write> = Vec::new();
    let mut handed: Vec<Handed> = Vec::new();
    let mut receivers = Receivers::default();
    let mut binds_any = false;
    let mut patches_modules = false;
    let mut moves_directory = false;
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
            binds_any = true;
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
        if matches!(node.kind(), "argument_list" | "tuple") {
            handed.extend(handed_over(node, src));
        }
        if node.kind() == "identifier"
            && let Ok(name) = node.utf8_text(src)
            && let Some(&parent) = ancestors.last()
        {
            // Python normalizes identifiers. Avoid treating their source spelling as identity.
            if !name.is_ascii() {
                writes.insert(UNKNOWN_WRITE.to_string());
            }
            if FLAGGED.contains(&name) && !exempt(node, name, parent, &ancestors, src, &mut uses_len) {
                let found = matches!(name, "setattr" | "delattr" | "__setattr__" | "__delattr__" | "patch")
                    .then(|| replacements(node, name, parent, src))
                    .flatten();
                match found {
                    Some(found) => replacements_seen.extend(found),
                    None if name == "syspath_prepend" => {
                        writes.insert(LOOKUP.to_string());
                    }
                    None => {
                        writes.insert(UNKNOWN_WRITE.to_string());
                    }
                }
            }
            receivers.see(node, name, parent, &ancestors, src);
            let member = parent.kind() == "attribute" && field(parent, "attribute", node);
            let keyword = parent.kind() == "keyword_argument" && field(parent, "name", node);
            if TRUSTED_BUILTINS.contains(&name) && !bare_call(node, parent) && !member && !keyword {
                builtins_rebound = true;
            }
            if !member && !keyword {
                match name {
                    // `monkeypatch.context()` lends the fixture's `chdir` to another name.
                    "monkeypatch" | "MonkeyPatch" => patches_modules = true,
                    _ => {}
                }
                let module_name = parent.kind() == "dotted_name"
                    && ancestors.iter().rev().nth(1).is_some_and(|import| {
                        import.kind() == "relative_import"
                            || field(*import, "module_name", parent)
                            || (import.kind() == "import_statement" && parent.named_child(0) != Some(node))
                            || (import.kind() == "import_from_statement"
                                && import.child_by_field_name("module_name").is_some_and(|module| module.utf8_text(src) == Ok(".")))
                    });
                let module_scope = scope == 0 || matches!(parent.kind(), "global_statement" | "named_expression");
                if module_scope && !module_name && !(parent.kind() == "attribute" || bare_call(node, parent)) {
                    writes.insert(format!("{BINDS}\t{name}"));
                }
                if name == "__getattr__" && parent.kind() == "function_definition" && !in_class(parent) {
                    binds_any = true;
                }
            }
            if member && name == "chdir" && parent.child_by_field_name("object").is_none_or(|object| object.utf8_text(src) != Ok("os")) {
                moves_directory = true;
            }
            // `mocker.spy(module, "name")` may leave the name out of sight.
            if name == "spy"
                && let Some(call) = called(if member { parent } else { node })
                && let Some([object, second, ..]) = Args::of(call).as_ref().map(|args| &args.positional[..])
            {
                let name = literal(*second, src).map_or(Name::Any, Name::Is);
                replacements_seen.push(Write { object: Object::Expression(*object), name, how: How::Called });
            }
            match name {
                "globals" | "locals" => {
                    blocked = true;
                    binds_any = true;
                }
                "runpy" | "run_path" | "run_module" | "_run_code" | "_run_module_code" => {
                    writes.insert(SEEDED_GLOBALS.to_string());
                }
                "modules" | "path"
                    if ancestors.iter().rev().any(|n| {
                        n.kind() == "import_from_statement"
                            && n.child_by_field_name("module_name").is_some_and(|m| m.utf8_text(src) == Ok("sys"))
                    }) =>
                {
                    writes.insert(LOOKUP.to_string());
                }
                "meta_path" | "path_hooks" | "path_importer_cache"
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
            if tracks_sys && !matches!(parent.kind(), "dotted_name" | "aliased_import" | "attribute") && !replaced(node, parent, src) {
                if probes(node, parent, src) {
                    probed_names.insert(name);
                } else {
                    escaped_names.insert(name);
                }
            }
            if member {
                // Other modules can expose the sys namespace as an attribute, as os.sys does.
                if matches!(name, "meta_path" | "path_hooks" | "path_importer_cache") {
                    writes.insert(UNKNOWN_WRITE.to_string());
                }
                if name == "sys" || (name == "modules" && !keys_only(parent, src, &mut uses_len)) {
                    writes.insert(LOOKUP.to_string());
                }
                if name == "path"
                    && !keys_only(parent, src, &mut uses_len)
                    && let Some(object) = parent.child_by_field_name("object").and_then(|o| o.utf8_text(src).ok())
                {
                    path_receivers.insert(object);
                }
                if writes_attribute(parent, &ancestors[..ancestors.len() - 1]) {
                    let object = parent.child_by_field_name("object").unwrap_or(parent);
                    replacements_seen.push(Write { object: Object::Expression(object), name: Name::Is(name), how: How::Assigned });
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
    for write in &replacements_seen {
        record(write, &receivers, !blocked, src, &mut writes);
    }
    for Handed { objects, names, strings } in &handed {
        for &object in objects {
            let names = match object {
                Object::Path(_) => &names[..],
                Object::Expression(node) => match receivers.receiver(node, false, src) {
                    Receiver::Import(path, _) if import_path(&path) => continue,
                    Receiver::Import(..) => &names[..],
                    // A variable can hold a module; only a spelled name is worth the doubt.
                    Receiver::Unknown => &names[..*strings],
                },
            };
            for &name in names {
                let itself = matches!(object, Object::Path(path) if path == name);
                if !itself && !dangerous(name) {
                    record(&Write { object, name: Name::Is(name), how: How::Passed }, &receivers, !blocked, src, &mut writes);
                }
            }
        }
    }
    if binds_any {
        writes.insert(format!("{BINDS}\t{ANY}"));
    }
    if patches_modules && moves_directory {
        writes.insert(LOOKUP.to_string());
    }
    if !sys_names.is_disjoint(&path_receivers) || !sys_names.is_disjoint(&escaped_names) {
        writes.insert(LOOKUP.to_string());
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
