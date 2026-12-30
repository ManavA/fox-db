//! Native tree-sitter code index (replaces the external codanna binary).
//!
//! Each code file is parsed with its grammar and the language's tag query (`languages/*.scm`):
//! definitions become `symbol` nodes (`source = 'treesitter'`, handle `c:`), references land in
//! `ts_ref` and are resolved by name with scope and import awareness into `dst` plus `CALLS` /
//! `REFERENCES` edges. Files are re-parsed only when their size/mtime moved *and* their content
//! hash changed; parsing runs in parallel (rayon), writes in one transaction.

use crate::db;
use crate::lang::{self, Lang};
use crate::outbox::{self, Sink, TBL_BODY, TBL_NODE, TBL_TRI};
use crate::project::Project;
use anyhow::{Context, Result};
use rayon::prelude::*;
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::io::{BufRead, BufReader, BufWriter, Seek, Write};
use streaming_iterator::StreamingIterator;
use tree_sitter::{Parser, QueryCursor};

#[path = "python_calls.rs"]
pub(crate) mod python_calls;
#[path = "tsrecv.rs"]
mod tsrecv;
pub(crate) use tsrecv::GoMods;

pub const MAX_FILE: u64 = 2 << 20;
/// Deepest JavaScript or TypeScript syntax nesting parsed for symbols. The JS passes look up a
/// node's parent, which costs its depth, so a deeply nested file (a hostile `[[[[...]]]]`) would
/// take time quadratic in its size. A deeper file is indexed as a file with no symbols and no
/// `ts_file` row, like an oversized one: nothing can resolve to it with certainty. Left-recursive
/// syntax nests a level or two per item, so ordinary code reaches thousands of levels (a union of
/// 1,200 members, an `else if` chain of 600 arms); the cap sits above that. Other languages
/// index deep nesting in linear time and have no cap.
pub const MAX_DEPTH: usize = 5_000;

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct Def {
    pub kind: String,
    pub name: String,
    pub line: u32,
    pub end_line: u32,
    start: usize,
    end: usize,
    signature: Option<(std::ops::Range<usize>, i64)>,
    /// Short hashes of the signature and of the whole text, see [`marks`].
    #[serde(default)]
    mark: String,
    /// Index of the enclosing definition in `Parsed::defs`.
    pub container: Option<usize>,
    /// Explicit container name from a `@container` capture (Go receivers, C++ `A::f`).
    pub container_name: Option<String>,
    /// A declaration without a body (a C/C++ prototype): it stands for its definition.
    pub decl: bool,
    /// Declared `static` (C/C++): visible only in its own file, unless that file is a header.
    pub stat: bool,
    /// A class field holding a function (`dispatch = () => {}`): a method reached only through
    /// `this`, its own file or a receiver named like its type; any other call to it is a guess.
    pub field_fn: bool,
    /// C/C++: the struct or typedef name of a field's, function's (its return value) or
    /// typedef's type (`struct inode *i_inode` -> `inode`), for typing member calls.
    pub ty: Option<String>,
    /// C/C++: a typedef of a function (0) or of a function pointer (1, 2 for a pointer to one):
    /// its pointer depth over a function.
    td: Option<u8>,
    /// C/C++: the pointers a typedef or field adds to its typedef'd type (`op_fn *x` -> 1).
    tk: Option<u8>,
    /// C++: a method declared in its class body without a body (`void start();`); its
    /// out-of-line definition is the one a call reaches.
    pub proto: bool,
    /// C++: a method declared `virtual`, `override` or `final`: a call through a receiver may run
    /// another class's.
    pub virt: bool,
    /// Python: a class whose bases include an expression the index cannot follow (`make()`).
    pub dyn_bases: bool,
    /// The supertypes a type names (see [`crate::statictype`]), joined by `|`.
    supers: Option<String>,
    /// How many arguments a function takes (see [`crate::statictype::Evidence::arity`]).
    pub(crate) arity: Option<crate::statictype::Arity>,
    /// An undecorated Python module-level function with a stable local binding.
    py_def: bool,
    /// C++: an `inline namespace`: its members are named from outside as if it were not there.
    pub inline_ns: bool,
}

// Serde would treat a spelled-out &str field as borrowed from the input.
type RefKind = &'static str;

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct Ref {
    /// call | ref | import | impl
    #[serde(deserialize_with = "read_reference_kind")]
    pub kind: RefKind,
    pub name: String,
    pub line: u32,
    /// Innermost definition containing the reference.
    pub caller: Option<usize>,
    /// Called through a receiver (`x.f()`), not bare (`f()`).
    pub recv: bool,
    /// The receiver's last name (`a.inputs.f()` -> `inputs`), when it is a plain name; for an
    /// import, the module it names (`./errors`, `pkg.core`).
    /// A bare JS/TS or Python call can also record its binding evidence here.
    pub via: Option<String>,
    /// The receiver is a parameter or local (`user := ...; user.Save()`), not a package.
    pub recv_local: bool,
    /// C: for a call through a member, the receiver's type path ending in the member
    /// (`T:inode|i_mapping|a_ops|bmap`); for a function stored in a member (`.bmap = ext4_bmap`),
    /// that member's path (`T:address_space_operations|bmap`). See [`c_chain`].
    pub rtype: Option<String>,
    /// Rust: called through a path (`db::open_ro()`, `Self::new()`); `via` holds the path as
    /// [`rust_qualifier`] reads it.
    pub qual: bool,
    pos: usize,
}

impl Ref {
    /// The byte offset of the referenced name.
    pub(crate) fn pos(&self) -> usize {
        self.pos
    }
}

fn read_reference_kind<'de, D: serde::Deserializer<'de>>(de: D) -> std::result::Result<RefKind, D::Error> {
    match <&str>::deserialize(de)? {
        "call" => Ok("call"),
        "import" => Ok("import"),
        "impl" => Ok("impl"),
        "ref" => Ok("ref"),
        kind => Err(serde::de::Error::unknown_variant(kind, &["call", "import", "impl", "ref"])),
    }
}

#[derive(Debug, Default, Deserialize, Serialize)]
pub struct Parsed {
    pub defs: Vec<Def>,
    pub refs: Vec<Ref>,
    /// The syntax tree nests deeper than [`MAX_DEPTH`]: nothing was extracted.
    pub too_deep: bool,
    py_writes: HashSet<String>,
    rust_traits: Option<Box<crate::rusttrait::File>>,
    js_exports: Option<Box<crate::tsjs::Exports>>,
}

impl Parsed {
    /// Display name of a definition's container (`Outer.Inner`).
    /// C++: the name a class is written with from outside (`absl.Status` for `Status` in
    /// `namespace absl { inline namespace lts {` ...), when inline namespaces make it differ from
    /// its container path.
    pub fn outside_name(&self, i: usize) -> Option<String> {
        let d = &self.defs[i];
        if d.container_name.is_some() {
            return None;
        }
        let mut names = vec![d.name.replace("::", ".")];
        let mut skipped = false;
        let mut cur = d.container;
        while let Some(c) = cur {
            if self.defs[c].inline_ns {
                skipped = true;
            } else {
                names.push(self.defs[c].name.replace("::", "."));
            }
            cur = self.defs[c].container;
        }
        names.reverse();
        skipped.then(|| names.join("."))
    }

    pub fn container_of(&self, i: usize) -> Option<String> {
        let d = &self.defs[i];
        if let Some(n) = &d.container_name {
            return Some(n.clone());
        }
        let mut names = vec![];
        let mut cur = d.container;
        while let Some(c) = cur {
            names.push(self.defs[c].name.clone());
            cur = self.defs[c].container;
        }
        if names.is_empty() {
            return None;
        }
        names.reverse();
        Some(names.join("."))
    }
}

pub fn is_type_kind(k: &str) -> bool {
    matches!(k, "class" | "interface" | "object" | "struct" | "enum" | "module" | "trait" | "type" | "protocol")
}

/// A struct or class field: a symbol found by name and listed in outlines, never the target of
/// a call or reference (a field and a same-name method would make every call a guess).
pub const FIELD: &str = "field";

pub fn is_callable_kind(k: &str) -> bool {
    matches!(k, "function" | "method" | "macro" | "constructor")
}

fn ref_kind(suffix: &str) -> &'static str {
    match suffix {
        "call" | "send" => "call",
        "import" => "import",
        // A named supertype (`implements`, `extends`, a base class): kept apart from other type
        // references so dispatch can trust it.
        "implementation" => "impl",
        _ => "ref",
    }
}

/// Is this call name reached through a receiver expression (`x.f`, `x->f`, `[x f]`, `x::f`)?
fn has_receiver(n: tree_sitter::Node, p: Option<tree_sitter::Node>) -> bool {
    let Some(p) = p else { return false };
    let k = p.kind();
    // Dart `x..f()` and C# `x?.f()`: the receiver stands outside.
    if matches!(k, "cascade_call_expression" | "member_binding_expression") {
        return true;
    }
    if ["navigation", "member", "field", "selector", "attribute", "scoped", "qualified"].iter().any(|w| k.contains(w)) {
        return p.named_child(0).is_some_and(|c| c.id() != n.id());
    }
    ["object", "receiver", "scope"].iter().any(|f| p.child_by_field_name(f).is_some_and(|c| c.id() != n.id()))
}

/// The last name of the receiver a call goes through: `x` in `x.f()`, `Evaluator` in
/// `pl.Evaluator.Preempt()`. None for calls, indexing or literals as receivers.
fn receiver_name(n: tree_sitter::Node, p: Option<tree_sitter::Node>, src: &[u8]) -> Option<(String, usize)> {
    let p = p?;
    let mut r = p.child_by_field_name("object").or_else(|| p.child_by_field_name("operand")).or_else(|| p.child_by_field_name("argument"));
    if r.is_none() {
        r = p.named_child(0).filter(|c| c.id() != n.id());
    }
    let mut r = r?;
    // Python `super().f()` and `super(Child, self).f()` in `Child`: the next class of its method
    // resolution order. `super(Other, self)` starts elsewhere: a call as receiver, as any other.
    if r.kind() == "call" && r.child_by_field_name("function").and_then(|f| f.utf8_text(src).ok()) == Some("super") {
        let first = r.child_by_field_name("arguments").and_then(|a| a.named_child(0));
        let own = match first {
            None => true,
            Some(a) => {
                let mut up = r.parent();
                while let Some(u) = up.filter(|u| u.kind() != "class_definition") {
                    up = u.parent();
                }
                let cls = up.and_then(|c| c.child_by_field_name("name")).and_then(|n| n.utf8_text(src).ok());
                a.kind() == "identifier" && cls.is_some() && a.utf8_text(src).ok() == cls
            }
        };
        return own.then(|| ("super".to_string(), r.start_byte()));
    }
    // A chain: its last name (`a.b` -> `b`).
    while r.named_child_count() > 0 && ["navigation", "member", "field", "selector", "attribute"].iter().any(|w| r.kind().contains(w)) {
        let last = r.named_child(r.named_child_count() as u32 - 1)?;
        if last.named_child_count() > 0 {
            // `navigation_suffix` and the like wrap the name.
            r = last.named_child(last.named_child_count() as u32 - 1)?;
        } else {
            r = last;
        }
    }
    let t = r.utf8_text(src).ok()?;
    (r.named_child_count() == 0 && !t.is_empty() && t.len() <= 80 && t.chars().all(|c| c.is_alphanumeric() || c == '_'))
        .then(|| (t.to_string(), r.start_byte()))
}

/// C/C++: is field name `nn` (inside `decl`) declared as a function pointer (`(*name)(...)`)?
fn c_fn_pointer(nn: tree_sitter::Node, decl: tree_sitter::Node) -> bool {
    let (mut paren, mut func) = (false, false);
    let mut cur = nn;
    for _ in 0..8 {
        let Some(p) = cur.parent() else { return false };
        if p.id() == decl.id() {
            return paren && func;
        }
        paren |= p.kind() == "parenthesized_declarator";
        func |= p.kind() == "function_declarator" && paren;
        cur = p;
    }
    false
}

/// C: the name a function definition or prototype declares: the identifier a function declarator
/// names directly, under any pointers and parentheses (`**f(void)`, `(*f(int))(int)`). None for
/// a variable (`int **p;`, `int (*fp)(int);`).
fn c_fn_name(decl: tree_sitter::Node) -> Option<tree_sitter::Node> {
    let mut d = decl.child_by_field_name("declarator")?;
    for _ in 0..16 {
        let next = match d.kind() {
            "pointer_declarator" | "function_declarator" => d.child_by_field_name("declarator"),
            "parenthesized_declarator" | "attributed_declarator" => {
                let mut w = d.walk();
                d.named_children(&mut w).find(|c| c.kind() == "identifier" || c.kind().ends_with("declarator"))
            }
            _ => None,
        }?;
        if next.kind() == "identifier" {
            return (d.kind() == "function_declarator").then_some(next);
        }
        d = next;
    }
    None
}

/// C: the function a function-like macro stands for, when its body is one call
/// (`abbrev_ref((name), "refs/heads/")`, also in parentheses): the called name and its byte
/// offset in `body`. None for any other body (an expression, several calls, a cast, a keyword).
fn c_macro_target(body: &str) -> Option<(usize, String)> {
    // A line continuation is blank space.
    let b = body.replace("\\\n", "  ").replace("\\\r\n", "   ");
    let bytes = b.as_bytes();
    // The index of the parenthesis closing the one at `open`, skipping string and char literals.
    let close = |open: usize| -> Option<usize> {
        let (mut depth, mut i, mut quote) = (0usize, open, None::<u8>);
        while i < bytes.len() {
            let c = bytes[i];
            match quote {
                Some(_) if c == b'\\' => i += 1,
                Some(q) if c == q => quote = None,
                Some(_) => {}
                None => match c {
                    b'"' | b'\'' => quote = Some(c),
                    b'(' => depth += 1,
                    b')' => {
                        depth -= 1;
                        if depth == 0 {
                            return Some(i);
                        }
                    }
                    _ => {}
                },
            }
            i += 1;
        }
        None
    };
    let (mut lo, mut hi) = (0, bytes.len());
    loop {
        while lo < hi && bytes[lo].is_ascii_whitespace() {
            lo += 1;
        }
        while hi > lo && bytes[hi - 1].is_ascii_whitespace() {
            hi -= 1;
        }
        if lo < hi && bytes[lo] == b'(' && close(lo) == Some(hi - 1) {
            (lo, hi) = (lo + 1, hi - 1);
        } else {
            break;
        }
    }
    let end = lo + bytes[lo..hi].iter().take_while(|c| c.is_ascii_alphanumeric() || **c == b'_').count();
    if end == lo || bytes[lo].is_ascii_digit() {
        return None;
    }
    let name = &b[lo..end];
    const NOT_CALLS: &[&str] =
        &["sizeof", "typeof", "__typeof__", "_Alignof", "__alignof__", "_Generic", "defined", "if", "while", "for", "switch", "return"];
    let open = end + bytes[end..hi].iter().take_while(|c| c.is_ascii_whitespace()).count();
    (open < hi && bytes[open] == b'(' && close(open) == Some(hi - 1) && !NOT_CALLS.contains(&name)).then(|| (lo, name.to_string()))
}

/// C/C++: what a typedef or a field declares besides its type name, from its declarators:
/// `(td, tk)` (see [`Def`]). A typedef whose declarator is a function (`(*op_fn)(int)`, `op_t(int)`)
/// has `td`, its pointers below the function; a typedef or a field of a typedef'd type
/// (`ty` is `T:..`, in C++ any named type, `S:..`) has `tk`, its pointers. Arrays and functions
/// leave both unset.
fn c_decl_shape(kind: &str, nn: tree_sitter::Node, decl: tree_sitter::Node, ty: Option<&str>, cpp: bool) -> (Option<u8>, Option<u8>) {
    if !(kind == "type" && decl.kind() == "type_definition" || kind == FIELD && decl.kind() == "field_declaration") {
        return (None, None);
    }
    let (mut ptrs, mut func, mut bad) = (0u8, false, false);
    let mut cur = nn;
    for _ in 0..8 {
        let Some(p) = cur.parent() else { break };
        if p.id() == decl.id() {
            break;
        }
        match p.kind() {
            "pointer_declarator" if !func => ptrs = ptrs.saturating_add(1),
            "function_declarator" => func = true,
            "array_declarator" | "reference_declarator" => bad = true,
            _ => {}
        }
        cur = p;
    }
    match (kind == "type" && func, bad) {
        (_, true) => (None, None),
        (true, _) => (Some(ptrs), None),
        _ if func => (None, None),
        _ => (None, ty.is_some_and(|t| t.starts_with(if cpp { "S:" } else { "T:" })).then_some(ptrs)),
    }
}

/// C: the type a declaration (or a cast's type descriptor) names, in its namespace: a struct or
/// union tag as `S:inode` (`const struct inode *`), a typedef name as `T:irq_chip_t`
/// (`irq_chip_t *`). Tags and typedef names are separate namespaces in C. None for a primitive
/// or an anonymous struct.
fn c_type_name(decl: tree_sitter::Node, src: &[u8]) -> Option<String> {
    let t = decl.child_by_field_name("type")?;
    let (ns, n) = match t.kind() {
        "struct_specifier" | "union_specifier" => ("S", t.child_by_field_name("name")?),
        "type_identifier" => ("T", t),
        _ => return None,
    };
    n.utf8_text(src).ok().filter(|s| !s.is_empty() && s.len() <= 120).map(|s| format!("{ns}:{s}"))
}

/// Longest receiver chain kept for a C member call (`a->b.c->d`).
const C_CHAIN_MAX: usize = 8;

/// C: a receiver expression as a type path for resolution: its base (the type, `S:tag` or
/// `T:typedef`, when the base's type is declared or cast, `F:fn` for a call's return value,
/// `V:name` for a name of unknown type) and the fields read on the way, joined by `|`:
/// `inode->i_mapping->a_ops` with a parameter `struct inode *inode` is `S:inode|i_mapping|a_ops`.
fn c_chain(e: tree_sitter::Node, walk: &Walk, src: &[u8], depth: usize) -> Option<String> {
    if depth > C_CHAIN_MAX {
        return None;
    }
    let text = |n: tree_sitter::Node| n.utf8_text(src).ok().filter(|t| !t.is_empty() && t.len() <= 120).map(str::to_string);
    match e.kind() {
        "identifier" => Some(walk.recv_types.get(&e.start_byte()).cloned().unwrap_or_else(|| format!("V:{}", text(e).unwrap_or_default()))),
        "field_expression" => {
            let base = c_chain(e.child_by_field_name("argument")?, walk, src, depth + 1)?;
            Some(format!("{base}|{}", text(e.child_by_field_name("field")?)?))
        }
        "parenthesized_expression" => c_chain(e.named_child(0)?, walk, src, depth + 1),
        "pointer_expression" | "subscript_expression" => c_chain(e.child_by_field_name("argument")?, walk, src, depth + 1),
        "cast_expression" => c_type_name(e.child_by_field_name("type")?, src),
        "call_expression" => {
            let f = e.child_by_field_name("function")?;
            (f.kind() == "identifier").then(|| text(f).map(|t| format!("F:{t}"))).flatten()
        }
        _ => None,
    }
}

/// C++: a receiver expression as a type path, like [`c_chain`] but with the class of the base
/// as `S:Name` (`S:ns::Name` when qualified), `W:Name` for a smart pointer or `optional` holding
/// one, `F:fn` for a call's value, and each step after it led by its operator (`.` or `>` for
/// `->`): `engine.start()` in `Car::go` is `S:Car|.engine|.start`, `p->start()` with
/// `std::unique_ptr<Pump> p` is `W:Pump|>start`. None when the base's type cannot be told.
fn cpp_chain(e: tree_sitter::Node, walk: &Walk, src: &[u8], depth: usize) -> Option<String> {
    if depth > C_CHAIN_MAX {
        return None;
    }
    let text = |n: tree_sitter::Node| n.utf8_text(src).ok().filter(|t| !t.is_empty() && t.len() <= 120).map(str::to_string);
    let pos = e.start_byte();
    match e.kind() {
        "identifier" => {
            if let Some(t) = walk.recv_types.get(&pos) {
                return Some(t.clone());
            }
            // A local or global of a type that cannot be told.
            if walk.locals.contains(&pos) || walk.file_locals.contains_key(&pos) {
                return None;
            }
            Some(format!("S:{}|.{}", walk.recv_class.get(&pos)?, text(e)?))
        }
        "this" => walk.recv_class.get(&pos).map(|c| format!("S:{c}")),
        "field_expression" => {
            let base = cpp_chain(e.child_by_field_name("argument")?, walk, src, depth + 1)?;
            let mut w = e.walk();
            let op = if e.children(&mut w).any(|c| c.kind() == "->") { '>' } else { '.' };
            Some(format!("{base}|{op}{}", text(e.child_by_field_name("field")?)?))
        }
        "parenthesized_expression" => cpp_chain(e.named_child(0)?, walk, src, depth + 1),
        "pointer_expression" => {
            let inner = cpp_chain(e.child_by_field_name("argument")?, walk, src, depth + 1)?;
            let deref = e.child_by_field_name("operator").is_some_and(|o| o.kind() == "*");
            // `*p` of a smart pointer is its pointee; a dereference after a step (`*a.b`) or the
            // address of a smart pointer cannot be told here.
            match inner.strip_prefix("W:") {
                _ if inner.contains('|') => None,
                Some(c) if deref => Some(format!("S:{c}")),
                Some(_) => None,
                None => Some(inner),
            }
        }
        "call_expression" | "cast_expression" | "new_expression" => cpp_value(e, src).filter(|t| !cpp_tparam(t, &walk.tparams)),
        _ => None,
    }
}

/// Python: record file `path`'s classes as the store holds them (their ids, resolved bases and
/// expression-base flag) in `c`, before the file's rows go: the resolution after the re-parse
/// compares them with the fresh ones (see [`py_rescope`]).
fn py_old_classes(tx: &Connection, pid: i64, path: &str, c: &mut CChange) -> Result<()> {
    let mut q = tx.prepare_cached(
        "SELECT id, name, json_extract(meta,'$.db') IS NOT NULL FROM node
         WHERE project_id = ?1 AND path = ?2 AND kind = 'symbol' AND json_extract(meta,'$.k') = 'class' ORDER BY id",
    )?;
    let mut b = tx.prepare_cached("SELECT dst, amb FROM ts_ref WHERE src = ?1 AND src != 0 AND kind = 'impl' ORDER BY rowid")?;
    for (id, name, db) in
        q.query_map(params![pid, path], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, bool>(2)?)))?.flatten()
    {
        let bases: Vec<(i64, i64)> = b.query_map([id], |r| Ok((r.get(0)?, r.get(1)?)))?.flatten().collect();
        c.py_old.entry((path.to_string(), name)).or_default().push((id, bases, db));
        // Base links from elsewhere to it lose their target when the file's rows go.
        let mut inc = tx.prepare_cached("SELECT rowid FROM ts_ref WHERE dst = ?1 AND dst != 0 AND kind = 'impl'")?;
        for rowid in inc.query_map([id], |r| r.get::<_, i64>(0))?.flatten() {
            c.py_in.insert(rowid, id);
        }
    }
    c.py_paths.insert(path.to_string());
    Ok(())
}

/// Python, after a scoped resolution wrote its results: the `self.`, `cls.` and `super()` calls
/// outside this run whose answer may have changed. A class changed when it appeared, went, or
/// its bases resolve differently (an edit, an import re-targeted, a base class added or
/// removed elsewhere); every class connected to a changed one through base links (its
/// subclasses, its bases, theirs) may now read another method resolution order, so their calls
/// are re-scored.
fn py_rescope(tx: &Connection, pid: i64, refs: &[RefRow], scored: &[(i64, i64, i64)], c: &CChange) -> Result<Vec<i64>> {
    let is_py = |p: &str| lang::for_path(p).is_some_and(|l| l.family == "python");
    // Old class ids -> the re-parsed class of the same file and name (0: gone or ambiguous).
    let mut new: HashMap<(String, String), Vec<PyClass>> = HashMap::new();
    {
        let mut q = tx.prepare_cached(
            "SELECT id, name, json_extract(meta,'$.db') IS NOT NULL FROM node
             WHERE project_id = ?1 AND path = ?2 AND kind = 'symbol' AND json_extract(meta,'$.k') = 'class' ORDER BY id",
        )?;
        let mut paths: Vec<&String> = c.py_paths.iter().collect();
        paths.sort();
        for path in paths {
            for (id, name, db) in
                q.query_map(params![pid, path], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, bool>(2)?)))?.flatten()
            {
                new.entry((path.clone(), name)).or_default().push((id, vec![], db));
            }
        }
    }
    let mut fresh: HashMap<i64, Vec<(i64, i64)>> = HashMap::new();
    for (r, s) in refs.iter().zip(scored) {
        if r.kind == "impl" && is_py(&r.path) {
            fresh.entry(r.src).or_default().push((s.0, s.1));
        }
    }
    for v in new.values_mut() {
        for k in v.iter_mut() {
            k.1 = fresh.get(&k.0).cloned().unwrap_or_default();
        }
    }
    let mut renum: HashMap<i64, i64> = HashMap::new();
    for (key, olds) in &c.py_old {
        let to = match (olds.as_slice(), new.get(key).map(Vec::as_slice)) {
            ([_], Some([n])) => n.0,
            _ => 0,
        };
        for o in olds {
            renum.insert(o.0, to);
        }
    }
    let norm = |id: i64| renum.get(&id).copied().unwrap_or(id);
    let mut seeds: Vec<i64> = vec![];
    // The changed classes and their bases, old and new: the names they and their ancestors
    // define are the only ones whose resolution order may have changed.
    let mut names_of: Vec<i64> = vec![];
    // The classes whose own bases changed.
    let mut changed: Vec<i64> = vec![];
    let keys: HashSet<&(String, String)> = c.py_old.keys().chain(new.keys()).collect();
    for key in keys {
        let olds = c.py_old.get(key).map(Vec::as_slice).unwrap_or(&[]);
        let news = new.get(key).map(Vec::as_slice).unwrap_or(&[]);
        let same = match (olds, news) {
            ([o], [n]) => o.2 == n.2 && o.1.iter().map(|b| (norm(b.0), b.1)).eq(n.1.iter().copied()),
            _ => false,
        };
        if !same {
            for o in olds {
                seeds.extend(o.1.iter().map(|b| norm(b.0)));
                names_of.extend(o.1.iter().map(|b| norm(b.0)));
            }
            for n in news {
                seeds.push(n.0);
                seeds.extend(n.1.iter().map(|b| b.0));
                changed.push(n.0);
                names_of.push(n.0);
                names_of.extend(n.1.iter().map(|b| b.0));
            }
        }
    }
    // Base links re-scored in other files (a base class added, removed or re-targeted).
    for (r, s) in refs.iter().zip(scored) {
        let old = if r.dst == 0 { c.py_in.get(&r.rowid).copied().unwrap_or(0) } else { r.dst };
        if r.kind == "impl" && !c.py_paths.contains(&r.path) && is_py(&r.path) && (norm(old), r.amb) != (s.0, s.1) {
            seeds.extend([r.src, norm(old), s.0]);
            names_of.extend([r.src, norm(old), s.0]);
            changed.push(r.src);
        }
    }
    seeds.retain(|&x| x > 0);
    if seeds.is_empty() {
        return Ok(vec![]);
    }
    // Every class connected through base links, as stored now.
    let mut up = tx.prepare_cached("SELECT dst FROM ts_ref WHERE src = ?1 AND src != 0 AND kind = 'impl'")?;
    let mut down = tx.prepare_cached("SELECT src FROM ts_ref WHERE dst = ?1 AND dst != 0 AND kind = 'impl'")?;
    let mut seen: HashSet<i64> = seeds.iter().copied().collect();
    let mut todo = seeds;
    let mut classes: Vec<i64> = vec![];
    // The names: those defined in the changed classes, their old and new bases and the bases'
    // ancestors (as stored now; a removed class's names were re-scored by name already).
    let mut anc: HashSet<i64> = names_of.iter().copied().filter(|&x| x > 0).collect();
    let mut up_todo: Vec<i64> = anc.iter().copied().collect();
    while let Some(k) = up_todo.pop() {
        for b in up.query_map([k], |r| r.get::<_, i64>(0))?.flatten() {
            if b > 0 && anc.insert(b) {
                up_todo.push(b);
            }
        }
    }
    // Names defined by the symbols directly in `ids`, and those symbols plus theirs (methods
    // and the functions nested in them), in batches.
    let names_in = |ids: &[i64]| -> Result<HashSet<String>> {
        let mut out = HashSet::new();
        for chunk in ids.chunks(500) {
            let list = chunk.iter().map(i64::to_string).collect::<Vec<_>>().join(",");
            let mut q = tx.prepare(&format!("SELECT name FROM node WHERE json_extract(meta,'$.pid') IN ({list}) AND kind = 'symbol'"))?;
            out.extend(q.query_map([], |r| r.get::<_, String>(0))?.flatten());
        }
        Ok(out)
    };
    let members_of = |ids: &[i64]| -> Result<Vec<i64>> {
        let mut srcs: Vec<i64> = vec![];
        let mut level: Vec<i64> = ids.to_vec();
        for _ in 0..2 {
            let mut next: Vec<i64> = vec![];
            for chunk in level.chunks(500) {
                let list = chunk.iter().map(i64::to_string).collect::<Vec<_>>().join(",");
                let mut q = tx.prepare(&format!("SELECT id FROM node WHERE json_extract(meta,'$.pid') IN ({list}) AND kind = 'symbol'"))?;
                next.extend(q.query_map([], |r| r.get::<_, i64>(0))?.flatten());
            }
            srcs.extend(&next);
            level = next;
        }
        Ok(srcs)
    };
    let done: HashSet<i64> = refs.iter().map(|r| r.rowid).collect();
    // The `self.`/`cls.`/`super()` calls of `srcs` whose name is in `names`.
    let calls_of = |srcs: &[i64], names: &HashSet<String>, out: &mut Vec<i64>| -> Result<()> {
        for chunk in srcs.chunks(500) {
            let list = chunk.iter().map(i64::to_string).collect::<Vec<_>>().join(",");
            let mut q = tx.prepare(&format!(
                "SELECT rowid, name FROM ts_ref WHERE src IN ({list}) AND src != 0 AND kind = 'call' AND via IN ('self', 'cls', 'super')"
            ))?;
            out.extend(
                q.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?
                    .flatten()
                    .filter(|(x, n)| !done.contains(x) && names.contains(n))
                    .map(|x| x.0),
            );
        }
        Ok(())
    };
    let anc: Vec<i64> = anc.into_iter().collect();
    let names = names_in(&anc)?;
    let mut out: Vec<i64> = vec![];
    // The changed classes and their ancestors call names their subclasses define: a subclass
    // reached or lost may make such a call's answer differ.
    {
        let mut desc: HashSet<i64> = changed.iter().copied().filter(|&x| x > 0).collect();
        let mut dtodo: Vec<i64> = desc.iter().copied().collect();
        while let Some(k) = dtodo.pop() {
            for d in down.query_map([k], |r| r.get::<_, i64>(0))?.flatten() {
                if d > 0 && desc.insert(d) {
                    dtodo.push(d);
                }
            }
        }
        let desc: Vec<i64> = desc.into_iter().collect();
        let dnames = names_in(&desc)?;
        if !dnames.is_empty() {
            calls_of(&members_of(&anc)?, &dnames, &mut out)?;
        }
    }
    if names.is_empty() {
        out.sort_unstable();
        out.dedup();
        return Ok(out);
    }
    while let Some(k) = todo.pop() {
        classes.push(k);
        let near: Vec<i64> = up.query_map([k], |r| r.get(0))?.flatten().chain(down.query_map([k], |r| r.get(0))?.flatten()).collect();
        for n in near {
            if n > 0 && seen.insert(n) {
                todo.push(n);
            }
        }
    }
    // Their calls through `self`, `cls` or `super()` (in methods, and functions nested in them).
    classes.sort_unstable();
    calls_of(&members_of(&classes)?, &names, &mut out)?;
    out.sort_unstable();
    out.dedup();
    Ok(out)
}

/// Python: does class definition `n` name a base the index records no reference for (a call, a
/// `*bases` splat, any other expression)?
fn py_dyn_bases(n: tree_sitter::Node) -> bool {
    let Some(args) = n.child_by_field_name("superclasses") else { return false };
    let mut w = args.walk();
    let named = |x: tree_sitter::Node| matches!(x.kind(), "identifier" | "attribute");
    args.named_children(&mut w).any(|a| match a.kind() {
        "keyword_argument" | "comment" => false,
        "subscript" => !a.child_by_field_name("value").is_some_and(named),
        _ => !named(a),
    })
}

/// C++: is method definition or declaration `n` marked `virtual`, `override` or `final`?
fn cpp_virtual(n: tree_sitter::Node) -> bool {
    let mut w = n.walk();
    let kids: Vec<tree_sitter::Node> = n.children(&mut w).collect();
    kids.iter().any(|c| c.kind() == "virtual" || c.kind() == "virtual_function_specifier")
        || kids.iter().filter(|c| c.kind() == "function_declarator").any(|d| {
            let mut w = d.walk();
            d.children(&mut w).any(|c| c.kind() == "virtual_specifier")
        })
}

/// C++: a type path whose base is a qualified type (`S:detail::Engine`) gets the namespaces
/// around `at` appended (`S:detail::Engine@a.b`, inline namespaces left out): a partly qualified
/// name is looked up from there.
fn cpp_with_ns(t: String, at: tree_sitter::Node, src: &[u8]) -> String {
    let (base, rest) = t.split_once('|').map_or((t.as_str(), None), |(b, r)| (b, Some(r)));
    if !(base.starts_with("S:") || base.starts_with("W:")) || !base.contains("::") || base[2..].starts_with("::") {
        return t;
    }
    let mut names: Vec<String> = vec![];
    let mut up = at.parent();
    while let Some(n) = up {
        if n.kind() == "namespace_definition" {
            let mut w = n.walk();
            let inline = n.children(&mut w).any(|c| c.kind() == "inline");
            if !inline && let Some(nm) = n.child_by_field_name("name").and_then(|x| x.utf8_text(src).ok()) {
                names.push(nm.replace("::", "."));
            }
        }
        up = n.parent();
    }
    if names.is_empty() {
        return t;
    }
    names.reverse();
    let base = format!("{base}@{}", names.join("."));
    match rest {
        Some(r) => format!("{base}|{r}"),
        None => base,
    }
}

/// C++: does type path base `t` (`S:T`, `W:T`, `S:T::inner`) name a template parameter?
fn cpp_tparam(t: &str, tparams: &HashSet<String>) -> bool {
    let b = t.get(2..).unwrap_or("").trim_start_matches("::");
    tparams.contains(b.split("::").next().unwrap_or(""))
}

/// C: the member a function named as an initializer value or assigned to a field is stored in,
/// as a type path ending in that member (see [`c_chain`]): `.bmap = ext4_bmap` in
/// `struct address_space_operations ext4_aops = {...}` is `S:address_space_operations|bmap`,
/// `chip->irq_mask = foo_mask` with `struct irq_chip *chip` is `S:irq_chip|irq_mask`.
fn c_slot(value: tree_sitter::Node, parent: tree_sitter::Node, walk: &Walk, src: &[u8]) -> Option<String> {
    match parent.kind() {
        "assignment_expression" => {
            let left = parent.child_by_field_name("left").filter(|l| l.kind() == "field_expression")?;
            if parent.child_by_field_name("right")?.id() != value.id() {
                return None;
            }
            c_chain(left, walk, src, 0)
        }
        "initializer_pair" => {
            let mut pair = parent;
            let mut path: Vec<String> = vec![];
            for _ in 0..C_CHAIN_MAX {
                // `.a.b = f`: its field designators, in order (an index designator adds none).
                let mut w = pair.walk();
                let names: Vec<String> = pair
                    .children_by_field_name("designator", &mut w)
                    .filter(|d| d.kind() == "field_designator")
                    .filter_map(|d| d.named_child(0)?.utf8_text(src).ok().map(str::to_string))
                    .collect();
                path.splice(0..0, names);
                // Up through arrays of structs (`{ { .f = x }, ... }`) to what the list initializes.
                let mut up = pair.parent()?.parent()?;
                while up.kind() == "initializer_list" {
                    up = up.parent()?;
                }
                let base = match up.kind() {
                    "initializer_pair" => {
                        pair = up;
                        continue;
                    }
                    "init_declarator" => c_type_name(up.parent()?, src)?,
                    "compound_literal_expression" => c_type_name(up.child_by_field_name("type")?, src)?,
                    _ => return None,
                };
                return (!path.is_empty()).then(|| format!("{base}|{}", path.join("|")));
            }
            None
        }
        _ => None,
    }
}

/// Namespaces of libraries: a type in one no project class matches is no project class.
const CPP_LIB_NAMESPACES: &[&str] = &["std", "boost", "absl", "folly", "llvm", "Qt", "cv", "Eigen", "fmt", "grpc", "google"];

/// Wrappers whose pointee is the receiver of `p->f()` and `(*p).f()`; `p.f()` is the wrapper's
/// own member.
const CPP_SMART: &[&str] = &["unique_ptr", "shared_ptr", "weak_ptr", "auto_ptr", "scoped_ptr", "intrusive_ptr", "optional"];

/// Functions whose first template argument is the type they return a wrapper of.
const CPP_WRAP_MAKERS: &[&str] =
    &["make_unique", "make_shared", "make_optional", "static_pointer_cast", "dynamic_pointer_cast", "const_pointer_cast"];

/// Casts whose first template argument is the type of what they return.
const CPP_CASTS: &[&str] = &["static_cast", "dynamic_cast", "reinterpret_cast", "const_cast"];

/// C++: the class a type node names, as `S:Name` (`S:ns::Name` when qualified), or `W:Name` for
/// a smart pointer or `optional` of one. None for a primitive, `auto` or any other template.
fn cpp_type(t: tree_sitter::Node, src: &[u8]) -> Option<String> {
    let text = |n: tree_sitter::Node| n.utf8_text(src).ok().filter(|s| !s.is_empty() && s.len() <= 120);
    match t.kind() {
        "type_identifier" | "namespace_identifier" => text(t).map(|s| format!("S:{s}")),
        "qualified_identifier" => {
            let name = t.child_by_field_name("name")?;
            if name.kind() == "template_type" {
                // `std::unique_ptr<T>`: the wrapper, whatever its namespace.
                return cpp_type(name, src);
            }
            let full: String = text(t)?.chars().filter(|c| !c.is_whitespace()).collect();
            let full = full.trim_start_matches("::");
            (!full.contains('<') && !full.is_empty()).then(|| format!("S:{full}"))
        }
        "struct_specifier" | "class_specifier" | "union_specifier" => cpp_type(t.child_by_field_name("name")?, src),
        "type_descriptor" => cpp_type(t.child_by_field_name("type")?, src),
        "template_type" => {
            if !CPP_SMART.contains(&text(t.child_by_field_name("name")?)?) {
                return None;
            }
            let args = t.child_by_field_name("arguments")?;
            let arg = args.named_child(0).filter(|a| args.named_child_count() == 1 && a.kind() == "type_descriptor")?;
            // `unique_ptr<T[]>`, `shared_ptr<T*>`: not a wrapper of a `T`.
            let inner = arg.child_by_field_name("declarator").is_none().then(|| cpp_type(arg, src)).flatten()?;
            inner.strip_prefix("S:").map(|c| format!("W:{c}"))
        }
        _ => None,
    }
}

/// C++: the type a value expression has when its form says so: `Engine()` and `f()` (the path
/// `F:name`: a function's return type, else the class of that name), `new Engine`,
/// `make_unique<Engine>()` (a wrapper), `static_cast<Engine*>(x)`.
fn cpp_value(v: tree_sitter::Node, src: &[u8]) -> Option<String> {
    let text = |n: tree_sitter::Node| n.utf8_text(src).ok().filter(|s| !s.is_empty() && s.len() <= 120);
    match v.kind() {
        "parenthesized_expression" => cpp_value(v.named_child(0)?, src),
        "new_expression" | "compound_literal_expression" | "cast_expression" => cpp_type(v.child_by_field_name("type")?, src),
        "call_expression" => {
            let mut f = v.child_by_field_name("function")?;
            if f.kind() == "qualified_identifier" {
                f = f.child_by_field_name("name")?;
            }
            match f.kind() {
                "identifier" => text(f).map(|t| format!("F:{t}")),
                "template_function" => {
                    let maker = text(f.child_by_field_name("name")?)?;
                    let arg = f.child_by_field_name("arguments")?.named_child(0)?;
                    let t = cpp_type(arg, src)?;
                    if CPP_WRAP_MAKERS.contains(&maker) {
                        t.strip_prefix("S:").map(|c| format!("W:{c}"))
                    } else {
                        CPP_CASTS.contains(&maker).then_some(t)
                    }
                }
                _ => None,
            }
        }
        _ => None,
    }
}

/// C++: the type a declaration gives the name `n` it declares (`anc`: its ancestors): the
/// declared type, or for `auto` the type of the initializer when its form says so.
fn cpp_declared_type(d: tree_sitter::Node, n: tree_sitter::Node, anc: &[tree_sitter::Node], src: &[u8]) -> Option<String> {
    let t = d.child_by_field_name("type")?;
    if t.kind() != "placeholder_type_specifier" {
        return cpp_type(t, src);
    }
    // `auto x = value;` (also `auto* x`, `auto& x`): the initializer of the declarator holding `n`.
    let init = anc.iter().rev().take_while(|a| a.id() != d.id()).find(|a| a.kind() == "init_declarator")?;
    let decl = init.child_by_field_name("declarator")?;
    (decl.start_byte() <= n.start_byte() && n.end_byte() <= decl.end_byte()).then_some(())?;
    cpp_value(init.child_by_field_name("value")?, src)
}

/// C++: the class a node opens as the scope of `this` and unqualified members: a class or struct
/// with a body, or a method defined outside its class (`void Car::go() {}`).
fn cpp_class_context(n: tree_sitter::Node, src: &[u8]) -> Option<String> {
    let name = |x: tree_sitter::Node| cpp_type(x, src).filter(|t| t.starts_with("S:")).map(|t| t[2..].to_string());
    match n.kind() {
        "class_specifier" | "struct_specifier" => {
            n.child_by_field_name("body")?;
            name(n.child_by_field_name("name")?)
        }
        "function_definition" => {
            let mut d = n.child_by_field_name("declarator")?;
            while matches!(d.kind(), "pointer_declarator" | "reference_declarator" | "parenthesized_declarator") {
                d = d.child_by_field_name("declarator").or_else(|| d.named_child(0))?;
            }
            let q = d.child_by_field_name("declarator").filter(|_| d.kind() == "function_declarator")?;
            if q.kind() != "qualified_identifier" {
                return None;
            }
            let scope = q.child_by_field_name("scope")?;
            match scope.kind() {
                "namespace_identifier" => scope.utf8_text(src).ok().map(str::to_string),
                "template_type" => name(scope.child_by_field_name("name")?),
                _ => name(scope),
            }
        }
        _ => None,
    }
}

/// Function-like nodes whose parameters and locals can shadow a function name.
const FN_KINDS: &[&str] = &[
    "function_declaration",
    "method_declaration",
    "func_literal",
    "function_definition",
    "lambda_expression",
    "lambda",
    "arrow_function",
    "method_definition",
    "function_expression",
    "function",
    "generator_function_declaration",
];

/// Parents of a value slot whose identifier may name a function (an argument, an initializer
/// element, a keyed value), or just a parameter or local of the enclosing function.
const VALUE_SLOTS: &[&str] = &[
    "literal_element",
    "initializer_pair",
    "initializer_list",
    "argument_list",
    "arguments",
    "keyword_argument",
    "assignment_expression",
    "init_declarator",
];

/// Parameter lists: a name declared in one outside any function body (a C prototype) is no
/// file-level local.
const PARAM_LISTS: &[&str] = &["parameter_list", "parameters", "formal_parameters"];

/// Node kinds that name a declared variable.
fn is_ident(k: &str) -> bool {
    matches!(k, "identifier" | "shorthand_property_identifier_pattern")
}

/// Nodes that open a scope for parameters and locals: functions (any depth, so a lambda's
/// parameter hides a name only inside that lambda), Python comprehensions, and C blocks and `for`
/// statements (a local declared there is visible only there; an unbraced `case` arm is part of
/// its `switch` block).
fn is_scope(k: &str, c_lang: bool, rust: bool) -> bool {
    FN_KINDS.contains(&k)
        || rust && matches!(k, "function_item" | "closure_expression" | "block")
        || matches!(k, "list_comprehension" | "set_comprehension" | "dictionary_comprehension" | "generator_expression")
        || c_lang && matches!(k, "compound_statement" | "for_statement" | "for_range_loop")
}

/// The statement after which a Rust or Go local is visible. `None` for a parameter, which the
/// whole function sees.
fn declared_by<'a, 't>(anc: &'a [tree_sitter::Node<'t>], rust: bool) -> Option<&'a tree_sitter::Node<'t>> {
    if rust {
        return anc.iter().rev().find(|a| a.kind() == "let_declaration");
    }
    anc.iter()
        .rev()
        .take_while(|a| !FN_KINDS.contains(&a.kind()))
        .find(|a| matches!(a.kind(), "short_var_declaration" | "var_spec" | "const_spec" | "range_clause" | "receive_statement"))
}

/// C: is the innermost parameter list among `anc` (ancestors, parent last) another declarator's
/// (a prototype, a function-pointer variable or a cast inside a body), not the parameters of the
/// function definition it belongs to? Its names are declared nowhere in the body.
fn c_foreign_param(anc: &[tree_sitter::Node]) -> bool {
    // Only a few levels up (a parameter's own declarators), so a deep tree stays linear.
    let mut i = None;
    for (k, a) in anc.iter().enumerate().rev().take(12) {
        match a.kind() {
            "parameter_list" => {
                i = Some(k);
                break;
            }
            "compound_statement" | "declaration" | "field_declaration" | "function_definition" => return false,
            _ => {}
        }
    }
    let Some(i) = i else { return false };
    for a in anc[..i].iter().rev() {
        match a.kind() {
            "function_definition" => return false,
            "function_declarator" | "pointer_declarator" | "parenthesized_declarator" | "attributed_declarator" => {}
            // C++: the parameters of a lambda are its own.
            "abstract_function_declarator" | "lambda_declarator" => {}
            "lambda_expression" => return false,
            _ => return true,
        }
    }
    true
}

/// A name declared twice in one C scope with different types (`#ifdef` arms): no type.
const C_TYPE_CONFLICT: &str = "?";

/// Parents of an identifier used as a receiver (`user.Save()`, `obj.f`).
const RECEIVER_PARENTS: &[&str] = &["selector_expression", "member_expression", "attribute", "field_expression"];

/// What one top-down pass over a file's tree finds.
struct Walk<'t> {
    /// Start bytes of identifiers in value slots or receiver positions that name a parameter or
    /// local of an enclosing function or comprehension.
    locals: HashSet<usize>,
    /// The same for names declared only at file level (a Python module-level loop variable, a
    /// JS `const`, a C global), with the name: one that is also a definition of the file is no
    /// local.
    file_locals: HashMap<usize, String>,
    /// The parent of every named leaf (by node id): a reference's name node looks up its
    /// receiver here.
    parents: HashMap<usize, tree_sitter::Node<'t>>,
    /// C: the declared struct or typedef name of each receiver identifier that names a parameter,
    /// local or file-level variable (`struct inode *inode; inode->i_mapping`), by start byte.
    recv_types: HashMap<usize, String>,
    /// C++: the class whose members an identifier or `this` at a receiver position may name (the
    /// class of the method it is in), by start byte.
    recv_class: HashMap<usize, String>,
    /// C++: the names template parameter lists of the file declare (`template <class T>`): no
    /// class a receiver's type may name.
    tparams: HashSet<String>,
    /// Rust: the file's `use` declarations, `mod` items and macro invocations, in tree order.
    rust_items: Vec<tree_sitter::Node<'t>>,
    /// Rust: where a node is (see [`RustPlace`]), for `mod` items, `use` declarations, token
    /// trees and the names of path calls, by node id: an index into `rust_places`.
    rust_at: HashMap<usize, usize>,
    rust_places: Vec<RustPlace>,
    /// Rust: the functions of each module (not in a block, impl or trait), as (module, name).
    rust_fns: HashSet<(String, String)>,
    /// Rust: start bytes of the functions of impl and trait bodies: the file's methods.
    rust_methods: HashSet<usize>,
    /// Rust: the functions declared in a block, as (block node id, name).
    rust_block_fns: HashSet<(usize, String)>,
    /// Go and JS: receivers typed by their declaration.
    typed: tsrecv::Typed,
}

/// Rust: where a node sits: the inline modules around it (outermost first), the type of the impl
/// or trait it is in (what `Self` names), and the blocks around it inside its module (outermost
/// first, by node id), where a `use` is visible.
#[derive(Default, Clone)]
struct RustPlace {
    mods: Vec<String>,
    ty: Option<String>,
    blocks: Vec<usize>,
}

impl Walk<'_> {
    fn rust_place(&self, n: tree_sitter::Node) -> &RustPlace {
        &self.rust_places[self.rust_at.get(&n.id()).copied().unwrap_or(0)]
    }
}

/// One top-down pass over the tree (see [`Walk`]). Linear in the tree size: ancestors are kept
/// on a stack, never looked up with `parent()`, which walks down from the root on every call
/// and made deeply nested functions (a long `else if` chain) quadratic.
fn walk_tree<'t>(root: tree_sitter::Node<'t>, src: &[u8], c_lang: bool, cpp: bool, rust: bool, fam: Option<tsrecv::Fam>) -> Walk<'t> {
    let cfam = c_lang || cpp;
    let mut decl_types = fam.map(tsrecv::Scopes::new);
    let mut parents: HashMap<usize, tree_sitter::Node<'t>> = HashMap::new();
    // Scope 0 is the file. (parent scope, declared names)
    let mut scopes: Vec<(usize, HashSet<String>)> = vec![(0, HashSet::new())];
    // C: per scope, the declared type of each name that has a struct or typedef type.
    let mut types: Vec<HashMap<String, String>> = vec![HashMap::new()];
    // Rust: per scope, where a name only `let` declares becomes visible (the end of its first
    // `let`): `let builder = builder(&root);` still calls the function.
    let mut let_from: Vec<HashMap<String, usize>> = vec![HashMap::new()];
    // Open scopes: (depth of the scope node, scope index).
    let mut open: Vec<(usize, usize)> = vec![];
    // C++: open classes and out-of-line methods: (depth of the node, class name).
    let mut classes: Vec<(usize, String)> = vec![];
    let mut recv_class: HashMap<usize, String> = HashMap::new();
    let mut tparams: HashSet<String> = HashSet::new();
    let mut rust_items: Vec<tree_sitter::Node<'t>> = vec![];
    let mut rust_at: HashMap<usize, usize> = HashMap::new();
    let mut rust_places: Vec<RustPlace> = vec![RustPlace::default()];
    let mut rust_fns: HashSet<(String, String)> = HashSet::new();
    let mut rust_methods: HashSet<usize> = HashSet::new();
    let mut rust_block_fns: HashSet<(usize, String)> = HashSet::new();
    // Open Rust contexts: (depth of the node, place index).
    let mut rust_ctx: Vec<(usize, usize)> = vec![];
    // (start byte, innermost scope, name) of identifiers in value slots and receiver positions.
    let mut uses: Vec<(usize, usize, String)> = vec![];
    let mut anc: Vec<tree_sitter::Node> = vec![];
    let mut cur = root.walk();
    'walk: loop {
        let n = cur.node();
        if let Some(t) = decl_types.as_mut() {
            t.enter(n, &anc, src);
        }
        if cpp && let Some(c) = cpp_class_context(n, src) {
            classes.push((anc.len(), c));
        }
        if cpp
            && let Some(c) = classes.last()
            && (n.kind() == "this"
                || is_ident(n.kind())
                    && anc.last().is_some_and(|p| p.kind() == "field_expression" && p.named_child(0).is_some_and(|f| f.id() == n.id())))
        {
            recv_class.insert(n.start_byte(), c.1.clone());
        }
        if cpp
            && n.kind() == "type_identifier"
            && anc.last().is_some_and(|p| {
                matches!(
                    p.kind(),
                    "type_parameter_declaration" | "optional_type_parameter_declaration" | "variadic_type_parameter_declaration"
                )
            })
            && let Ok(t) = n.utf8_text(src)
        {
            tparams.insert(t.to_string());
        }
        if rust {
            if matches!(
                n.kind(),
                "use_declaration"
                    | "mod_item"
                    | "macro_invocation"
                    | "impl_item"
                    | "trait_item"
                    | "struct_item"
                    | "enum_item"
                    | "union_item"
                    | "type_item"
            ) {
                rust_items.push(n);
            }
            let here = rust_ctx.last().map_or(0, |c| c.1);
            if matches!(n.kind(), "use_declaration" | "mod_item" | "token_tree" | "impl_item")
                || n.kind() == "identifier"
                    && anc.last().is_some_and(|p| matches!(p.kind(), "scoped_identifier" | "call_expression" | "generic_function"))
            {
                rust_at.insert(n.id(), here);
            }
            if matches!(n.kind(), "function_item" | "function_signature_item") {
                let up = |i: usize| anc.len().checked_sub(i).map(|j| anc[j].kind());
                if matches!(up(2), Some("impl_item" | "trait_item")) && up(1) == Some("declaration_list") {
                    rust_methods.insert(n.start_byte());
                } else if (up(1) == Some("source_file") || up(1) == Some("declaration_list") && up(2) == Some("mod_item"))
                    && let Some(f) = n.child_by_field_name("name").and_then(|x| x.utf8_text(src).ok())
                {
                    rust_fns.insert((rust_places[here].mods.join("::"), f.to_string()));
                } else if let Some(b) = anc.last().filter(|b| b.kind() == "block")
                    && let Some(f) = n.child_by_field_name("name").and_then(|x| x.utf8_text(src).ok())
                {
                    rust_block_fns.insert((b.id(), f.to_string()));
                }
            }
            let name = |f: &str| n.child_by_field_name(f);
            let next = match n.kind() {
                "mod_item" => name("name").and_then(|x| x.utf8_text(src).ok()).map(|m| {
                    let mut mods = rust_places[here].mods.clone();
                    mods.push(m.to_string());
                    RustPlace { mods, ty: None, blocks: vec![] }
                }),
                "impl_item" => Some(RustPlace { ty: name("type").and_then(|t| rust_type_name(t, src)), ..rust_places[here].clone() }),
                "trait_item" => Some(RustPlace { ty: name("name").and_then(|t| rust_type_name(t, src)), ..rust_places[here].clone() }),
                "block" => {
                    let mut p = rust_places[here].clone();
                    p.blocks.push(n.id());
                    Some(p)
                }
                _ => None,
            };
            if let Some(p) = next {
                rust_places.push(p);
                rust_ctx.push((anc.len(), rust_places.len() - 1));
            }
        }
        if is_scope(n.kind(), cfam, rust) {
            let parent = open.last().map_or(0, |o| o.1);
            scopes.push((parent, HashSet::new()));
            types.push(HashMap::new());
            let_from.push(HashMap::new());
            if let Some(t) = decl_types.as_mut() {
                t.open();
            }
            open.push((anc.len(), scopes.len() - 1));
        }
        let scope = open.last().map_or(0, |o| o.1);
        if is_ident(n.kind())
            && let Ok(name) = n.utf8_text(src)
        {
            // At file level: not a prototype's parameter, nor a Python module-level assignment
            // (that is a definition).
            let file_ok = scope != 0
                || !anc.iter().any(|a| PARAM_LISTS.contains(&a.kind()))
                    && !anc.last().is_some_and(|p| p.kind() == "assignment" && anc.iter().any(|a| a.kind() == "module"));
            if file_ok && !(cfam && c_foreign_param(&anc)) && declares(n, &anc, src) {
                let fresh = scopes[scope].1.insert(name.to_string());
                if let Some(t) = decl_types.as_mut() {
                    t.declare(scope, name, n, &anc, src);
                }
                if rust || fam == Some(tsrecv::Fam::Go) && scope != 0 {
                    match declared_by(&anc, rust) {
                        Some(d) if fresh => {
                            let_from[scope].insert(name.to_string(), d.end_byte());
                        }
                        Some(d) => {
                            if let Some(f) = let_from[scope].get_mut(name) {
                                *f = (*f).min(d.end_byte());
                            }
                        }
                        None => {
                            let_from[scope].remove(name);
                        }
                    }
                }
                if cfam
                    && let Some(d) =
                        anc.iter().rev().find(|a| matches!(a.kind(), "parameter_declaration" | "declaration" | "for_range_loop"))
                    && let Some(t) = if c_lang { c_type_name(*d, src) } else { cpp_declared_type(*d, n, &anc, src) }
                {
                    let e = types[scope].entry(name.to_string()).or_insert_with(|| t.clone());
                    if *e != t {
                        *e = C_TYPE_CONFLICT.to_string();
                    }
                }
            }
            if let Some(p) = anc.last()
                && (VALUE_SLOTS.contains(&p.kind())
                    || RECEIVER_PARENTS.contains(&p.kind()) && p.named_child(0).is_some_and(|f| f.id() == n.id())
                    // C: the base of `(*pp)->f()` and `arr[i]->f()`, for its declared type.
                    || cfam
                        && matches!(p.kind(), "pointer_expression" | "subscript_expression")
                        && p.child_by_field_name("argument").is_some_and(|f| f.id() == n.id())
                    || matches!(p.kind(), "call" | "call_expression")
                        && p.child_by_field_name("function").is_some_and(|f| f.id() == n.id())
                    // Rust: a name in a macro's arguments (a call or receiver there).
                    || rust && p.kind() == "token_tree")
            {
                uses.push((n.start_byte(), scope, name.to_string()));
            }
        }
        if cur.goto_first_child() {
            anc.push(n);
            continue;
        }
        if n.is_named()
            && let Some(p) = anc.last()
        {
            parents.insert(n.id(), *p);
        }
        loop {
            // Leaving the node at depth `anc.len()`.
            if let Some(t) = decl_types.as_mut() {
                t.leave(anc.len());
            }
            if open.last().is_some_and(|o| o.0 == anc.len()) {
                open.pop();
            }
            if classes.last().is_some_and(|o| o.0 == anc.len()) {
                classes.pop();
            }
            if rust_ctx.last().is_some_and(|o| o.0 == anc.len()) {
                rust_ctx.pop();
            }
            if cur.goto_next_sibling() {
                continue 'walk;
            }
            if !cur.goto_parent() {
                break 'walk;
            }
            anc.pop();
        }
    }
    let (mut locals, mut file_locals) = (HashSet::new(), HashMap::new());
    let mut recv_types = HashMap::new();
    let mut declared = HashMap::new();
    for (pos, mut sc, name) in uses {
        loop {
            if scopes[sc].1.contains(&name) && let_from[sc].get(&name).is_none_or(|f| pos >= *f) {
                if let Some(t) = types[sc].get(&name).filter(|t| *t != C_TYPE_CONFLICT) {
                    recv_types.insert(pos, t.clone());
                }
                if let Some(t) = decl_types.as_ref().and_then(|d| d.type_at(sc, &name, pos, |s| scopes[s].0)) {
                    declared.insert(pos, t.to_string());
                }
                if sc == 0 {
                    file_locals.insert(pos, name);
                } else {
                    locals.insert(pos);
                }
                break;
            }
            if sc == 0 {
                break;
            }
            sc = scopes[sc].0;
        }
    }
    if cpp {
        recv_types.retain(|_, t| !cpp_tparam(t, &tparams));
    }
    Walk {
        locals,
        file_locals,
        parents,
        recv_types,
        recv_class,
        tparams,
        rust_items,
        rust_at,
        rust_places,
        rust_fns,
        rust_methods,
        rust_block_fns,
        typed: decl_types.map(|d| d.finish(declared)).unwrap_or_default(),
    }
}

/// Is identifier `x` in a declaring position (a parameter or variable name, not a use)?
/// `anc` holds its ancestors, the parent last.
fn declares(x: tree_sitter::Node, anc: &[tree_sitter::Node], src: &[u8]) -> bool {
    let is_field = |p: tree_sitter::Node, field: &str, c: tree_sitter::Node| p.child_by_field_name(field).is_some_and(|y| y.id() == c.id());
    let mut c = x;
    // Passed through a C function declarator: a function pointer parameter, or a prototype.
    let mut via_fn_declarator = false;
    for i in (0..anc.len()).rev() {
        let p = anc[i];
        match p.kind() {
            // Python and JS parameters (`*args`, `...rest` pass through their patterns).
            "parameters" | "lambda_parameters" | "formal_parameters" => return true,
            "default_parameter" | "typed_default_parameter" => return is_field(p, "name", c),
            "typed_parameter" => return !is_field(p, "type", c),
            "assignment" | "for_statement" | "for_in_statement" | "for_in_clause" | "assignment_pattern" => {
                return is_field(p, "left", c);
            }
            // Python `with ... as x`, `except E as x`, walrus `(x := ...)`.
            "as_pattern_target" => return true,
            "except_clause" => return p.named_child(0).is_some_and(|f| f.id() != c.id()),
            "named_expression" => return is_field(p, "name", c),
            // JS declarators, except a name bound to a function (that is a definition).
            // JS declarators, except a name bound to a function (a definition) or one taken from
            // `require(...)` (an import).
            "variable_declarator" => {
                let value = p.child_by_field_name("value");
                let fn_value = value.is_some_and(|v| matches!(v.kind(), "arrow_function" | "function_expression" | "function" | "class"));
                let required = value.is_some_and(|v| {
                    v.kind() == "call_expression"
                        && v.child_by_field_name("function").is_some_and(|f| f.utf8_text(src).is_ok_and(|t| t == "require"))
                });
                return is_field(p, "name", c) && !fn_value && !required;
            }
            "required_parameter" | "optional_parameter" => return is_field(p, "pattern", c),
            // Rust: `let x`, `fn f(x: T)`, `|x: T|`, `|x|`, `let mut x`.
            "let_declaration" | "parameter" => return is_field(p, "pattern", c),
            "closure_parameters" => return true,
            "mut_pattern" => c = p,
            "arrow_function" => return is_field(p, "parameter", c),
            "catch_clause" => return is_field(p, "parameter", c),
            "pair_pattern" => {
                if !is_field(p, "value", c) {
                    return false;
                }
                c = p;
            }
            "pattern_list"
            | "tuple_pattern"
            | "list_pattern"
            | "array_pattern"
            | "object_pattern"
            | "rest_pattern"
            | "list_splat_pattern"
            | "dictionary_splat_pattern" => c = p,
            // Go: `name := ...`, `for name := range ...`, `case name := <-ch`,
            // `switch name := x.(type)` (the left-hand list).
            "expression_list" => {
                return i > 0 && {
                    let g = anc[i - 1];
                    match g.kind() {
                        "short_var_declaration" | "range_clause" | "receive_statement" => is_field(g, "left", p),
                        "type_switch_statement" => is_field(g, "alias", p),
                        _ => false,
                    }
                };
            }
            "parameter_declaration" | "variadic_parameter_declaration" | "optional_parameter_declaration" => {
                return !is_field(p, "type", c) && !is_field(p, "value", c);
            }
            "var_spec" | "const_spec" | "declaration" => {
                return !via_fn_declarator && !is_field(p, "type", c) && !is_field(p, "value", c);
            }
            // C/C++: a declarator wraps the name (`*p`, `a[4]`, `x = 1`, `(*fn)(int)`).
            "for_range_loop" => return is_field(p, "declarator", c),
            "pointer_declarator"
            | "array_declarator"
            | "parenthesized_declarator"
            | "reference_declarator"
            | "init_declarator"
            | "function_declarator" => {
                // A C++ reference declarator names its declarator by position, not by field.
                if !is_field(p, "declarator", c) && !matches!(p.kind(), "parenthesized_declarator" | "reference_declarator") {
                    return false;
                }
                via_fn_declarator |= p.kind() == "function_declarator";
                c = p;
            }
            _ => return false,
        }
    }
    false
}

impl Def {
    pub(crate) fn span(&self) -> std::ops::Range<usize> {
        self.start..self.end
    }

    pub(crate) fn signature<'a>(&self, src: &'a str) -> Option<(&'a str, i64)> {
        let (range, line) = self.signature.as_ref()?;
        Some((src.get(range.clone())?.trim_end(), *line))
    }
}

/// Two definitions of one name are told apart by these: the first half stands for the signature and
/// what holds the definition, the second for its text.
fn marks(defs: &mut [Def], src: &[u8], root: tree_sitter::Node) {
    let holders = holders(defs, src, root);
    let short = |text: &[u8]| content_hash(text)[..8].to_string();
    for (def, holder) in defs.iter_mut().zip(holders) {
        let text = &src[def.start.min(src.len())..def.end.min(src.len()).max(def.start.min(src.len()))];
        let first_line = || text.split(|b| *b == b'\n').next().unwrap_or_default();
        let signature = def.signature.as_ref().and_then(|(range, _)| src.get(range.clone())).unwrap_or_else(first_line);
        def.mark = format!("{}{}", short(&[&holder.to_le_bytes(), signature.trim_ascii()].concat()), short(text));
    }
}

/// For each definition a hash of the headers around it: `impl Display for P`, `const a =`,
/// `namespace A`, `#ifdef X`, and the attributes before it or before one of these.
fn holders(defs: &[Def], src: &[u8], root: tree_sitter::Node) -> Vec<u64> {
    const SMALL: usize = 200;
    let add = |hash: u64, text: &[u8]| {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        (hash, text).hash(&mut h);
        h.finish()
    };
    let mut order: Vec<usize> = (0..defs.len()).collect();
    order.sort_unstable_by_key(|&i| (defs[i].start, std::cmp::Reverse(defs[i].end)));
    let mut found = vec![0; defs.len()];
    let mut open = vec![(root, 0, 0..order.len())];
    while let Some((node, outer, span)) = open.pop() {
        let kind = node.kind();
        // Its children are members: those before one say nothing about it.
        let members = node == root
            || ["body", "block", "object", "statements", "body_statement"].iter().any(|end| kind.ends_with(end))
            || kind.ends_with("_list") && !kind.contains("argument");
        let scope = kind.starts_with("preproc") || kind.contains("namespace");
        let mut before = add(outer, kind.as_bytes());
        let mut attributes = None;
        let mut next = span.start;
        let mut cursor = node.walk();
        let mut more = cursor.goto_first_child();
        while more && next < span.end {
            let child = cursor.node();
            let range = child.byte_range();
            while next < span.end && defs[order[next]].start < range.start {
                found[order[next]] = before;
                next += 1;
            }
            let first = next;
            while next < span.end && defs[order[next]].start < range.end && defs[order[next]].end <= range.end {
                next += 1;
            }
            if first < next {
                let here = attributes.map_or(before, |from| add(before, &src[from..range.start]));
                let same = |i: &usize| defs[*i].start == range.start && defs[*i].end == range.end;
                let own = order[first..next].iter().take_while(|i| same(i)).count();
                order[first..first + own].iter().for_each(|&i| found[i] = here);
                if first + own < next {
                    open.push((child, here, first + own..next));
                }
            }
            if ["attribute", "decorator", "annotation"].iter().any(|word| child.kind().contains(word)) {
                attributes.get_or_insert(range.start);
            } else if !child.is_extra() {
                attributes = None;
            }
            if !members {
                let part = !child.is_named() || cursor.field_id().is_some() || !scope && first == next && range.len() <= SMALL;
                before = add(before, if part { &src[range] } else { child.kind().as_bytes() });
            }
            more = cursor.goto_next_sibling();
        }
        order[next..span.end].iter().for_each(|&i| found[i] = before);
    }
    found
}

fn signature_end(node: tree_sitter::Node, last: tree_sitter::Node) -> Option<usize> {
    if node.has_error() {
        return None;
    }
    let node = node
        .child_by_field_name("value")
        .or_else(|| node.child_by_field_name("right"))
        .filter(|n| matches!(n.kind(), "arrow_function" | "function_expression" | "function" | "lambda"))
        .unwrap_or(node);
    let mut cursor = node.walk();
    let body = node.child_by_field_name("body").or_else(|| {
        node.children(&mut cursor).find(|n| matches!(n.kind(), "function_body" | "function_block" | "block" | "compound_statement"))
    });
    match body {
        Some(body) => Some(body.start_byte()),
        None if last != node && last.start_byte() >= node.end_byte() => Some(last.start_byte()),
        None if matches!(
            node.kind(),
            "declaration"
                | "field_declaration"
                | "function_signature"
                | "function_item"
                | "function_signature_item"
                | "method_signature"
                | "abstract_method_signature"
        ) =>
        {
            Some(node.end_byte())
        }
        _ => None,
    }
}

/// True when some node of the tree sits more than `max` levels below `root`. Linear: the cursor
/// keeps its own path, so moving up is free.
fn deeper_than(root: tree_sitter::Node<'_>, max: usize) -> bool {
    let mut cur = root.walk();
    let mut depth = 0;
    loop {
        if cur.goto_first_child() {
            depth += 1;
            if depth > max {
                return true;
            }
            continue;
        }
        while !cur.goto_next_sibling() {
            if !cur.goto_parent() {
                return false;
            }
            depth -= 1;
        }
    }
}

/// Parse one file and extract definitions and references.
pub fn extract(l: &Lang, src: &[u8]) -> Parsed {
    let mut out = Parsed::default();
    let Some(q) = l.query() else { return out };
    let mut parser = Parser::new();
    if parser.set_language(&l.language()).is_err() {
        return out;
    }
    let Some(tree) = parser.parse(src, None) else { return out };
    if l.family == "js" && deeper_than(tree.root_node(), MAX_DEPTH) {
        out.too_deep = true;
        return out;
    }
    let names = q.capture_names();
    let mut cur = QueryCursor::new();
    let mut it = cur.matches(q, tree.root_node(), src);
    let text = |n: tree_sitter::Node| n.utf8_text(src).unwrap_or("").to_string();
    let c_lang = l.name == "c";
    let cpp = l.name == "cpp";
    let rust = l.name == "rust";
    let walk = walk_tree(tree.root_node(), src, c_lang, cpp, rust, tsrecv::Fam::of(l.name, l.family));
    let evidence = if crate::statictype::applies(l.name) {
        crate::statictype::extract(l.name, tree.root_node(), src)
    } else {
        crate::statictype::Evidence::default()
    };
    let rust_scopes = if rust { rust_scopes(&walk, src) } else { RustScopes::default() };
    let c_family = l.family == "c";
    // Python `@overload` stubs and property setters/deleters, by start byte: (name, scope node).
    let mut stubs: HashMap<usize, (String, usize)> = HashMap::new();
    while let Some(m) = it.next() {
        let mut name_node = None;
        let mut outer: Option<(tree_sitter::Node, &str)> = None;
        let mut container = None;
        for cap in m.captures() {
            let cn = names[cap.index as usize];
            if cn == "name" {
                name_node = Some(cap.node);
            } else if cn == "container" || cn == "local.scope" {
                container = Some(text(cap.node));
            } else if cn.starts_with("definition.") || cn.starts_with("reference.") {
                outer = Some((cap.node, cn));
            }
        }
        let Some((node, cn)) = outer else { continue };
        if name_node.is_none() && c_lang && matches!(node.kind(), "function_definition" | "declaration") {
            name_node = c_fn_name(node);
        }
        let name = match name_node {
            Some(n) => text(n),
            None if l.name == "kotlin" && node.kind() == "companion_object" => "Companion".to_string(),
            None => continue,
        };
        let name = name.trim().trim_matches('"').to_string();
        if name.is_empty() || name.len() > 200 {
            continue;
        }
        let nn = name_node.unwrap_or(node);
        if let Some(k) = cn.strip_prefix("definition.") {
            let mut kind = k.to_string();
            if kind == "class" {
                // Grammars that share one node for class/interface/enum (Kotlin, Swift).
                let mut w = node.walk();
                for ch in node.children(&mut w) {
                    if !ch.is_named() && matches!(ch.kind(), "interface" | "enum" | "struct" | "protocol" | "extension") {
                        kind = ch.kind().to_string();
                        break;
                    }
                }
            }
            // Grammars that keep a body beside its signature (Dart): extend over the body.
            let mut last = node;
            if let Some(b) = node.next_named_sibling()
                && matches!(b.kind(), "function_body" | "block")
                && node.parent().is_some_and(|p| p.kind() != "function_definition")
            {
                last = b;
            }
            // A class field holding a function (`handleClick = () => {}`) is a method, and so is
            // a C/C++ function-pointer member (`void (*irq_mask)(struct irq_data *)`).
            let value_fn = kind == FIELD
                && node
                    .child_by_field_name("value")
                    .or_else(|| node.child_by_field_name("right"))
                    .is_some_and(|v| matches!(v.kind(), "arrow_function" | "function_expression" | "function" | "lambda"));
            let field_fn = value_fn || kind == FIELD && c_family && c_fn_pointer(nn, node);
            // A field spans its name: one declaration may name several (`A, B int`). One holding
            // a function spans its body, so the calls inside belong to it.
            let (node, last) = if kind == FIELD && !value_fn { (nn, nn) } else { (node, last) };
            let mut ty = if c_family && matches!(kind.as_str(), "field" | "function" | "type") {
                let d = outer.map_or(node, |o| o.0);
                if cpp {
                    d.child_by_field_name("type").and_then(|t| cpp_type(t, src)).map(|t| cpp_with_ns(t, d, src))
                } else {
                    c_type_name(d, src)
                }
            } else {
                None
            };
            let (td, tk) =
                if c_family && !field_fn { c_decl_shape(&kind, nn, outer.map_or(node, |o| o.0), ty.as_deref(), cpp) } else { (None, None) };
            // A function typedef's declared type is its return type, no alias.
            if td.is_some() {
                ty = None;
            }
            if l.name == "go" {
                ty = match kind.as_str() {
                    "function" => tsrecv::go_results(node, src),
                    "struct" => tsrecv::go_embeds(node, src),
                    _ => None,
                };
            }
            if l.family == "js" && kind == FIELD {
                ty = nn.parent().and_then(|field| tsrecv::js_field_type(field, src));
            }
            let proto = cpp && !field_fn && kind == "method" && node.kind() == "field_declaration";
            let virt = cpp && !field_fn && kind == "method" && cpp_virtual(node);
            let dyn_bases = l.family == "python" && kind == "class" && py_dyn_bases(node);
            let inline_ns = cpp && node.kind() == "namespace_definition" && {
                let mut w = node.walk();
                node.children(&mut w).any(|c| c.kind() == "inline")
            };
            if field_fn {
                kind = "method".into();
            }
            if l.family == "python"
                && let Some(scope) = python_stub(node, src)
            {
                stubs.insert(node.start_byte(), (name.clone(), scope));
            }
            let mut w = node.walk();
            let mut stat = node.children(&mut w).any(|ch| ch.kind() == "storage_class_specifier" && text(ch) == "static");
            // C: a function-like macro is kept only when its body is one call, which becomes its
            // call; like a `static` function, one in a `.c` file is that file's own.
            if c_lang && node.kind() == "preproc_function_def" {
                let Some(body) = node.child_by_field_name("value") else { continue };
                // A call of one of the macro's own parameters (`#define APPLY(fn, x) fn(x)`) calls
                // whatever the use passes.
                let params = node.child_by_field_name("parameters").map(text).unwrap_or_default();
                let is_param = |t: &str| params.split(|c: char| !(c.is_alphanumeric() || c == '_')).any(|p| p == t);
                let Some((off, target)) = c_macro_target(&text(body)).filter(|t| t.1 != name && !is_param(&t.1)) else { continue };
                let before = &src[body.start_byte()..body.start_byte() + off];
                out.refs.push(Ref {
                    kind: "call",
                    name: target,
                    line: body.start_position().row as u32 + 1 + before.iter().filter(|b| **b == b'\n').count() as u32,
                    caller: None,
                    recv: false,
                    via: None,
                    recv_local: false,
                    rtype: None,
                    qual: false,
                    pos: body.start_byte() + off,
                });
                stat = true;
            }
            let signature = if is_callable_kind(&kind) || field_fn {
                let sig_node = outer.map_or(node, |(capture, _)| capture);
                signature_end(sig_node, last).map(|end| (sig_node.start_byte()..end, sig_node.start_position().row as i64 + 1))
            } else {
                None
            };
            out.defs.push(Def {
                mark: String::new(),
                signature,
                kind,
                name,
                line: nn.start_position().row as u32 + 1,
                end_line: last.end_position().row as u32 + 1,
                start: node.start_byte(),
                end: last.end_byte(),
                container: None,
                container_name: container,
                decl: node.kind() == "declaration",
                stat,
                field_fn,
                ty,
                td,
                tk,
                proto,
                virt,
                dyn_bases,
                supers: evidence.supers.get(&nn.start_byte()).cloned(),
                arity: evidence.arity.get(&nn.start_byte()).copied(),
                py_def: false,
                inline_ns,
            });
        } else if let Some(k) = cn.strip_prefix("reference.") {
            // A value in an argument list, keyed literal or initializer (`f(name)`, `Name: name`,
            // `.size = size`) that names a parameter or local is no function reference; nor is a
            // C constant or macro (`elog(ERROR, ...)`).
            // A call of a parameter or local (`def load(parse): parse(s)`) calls no definition.
            if matches!(ref_kind(k), "ref" | "call") && walk.locals.contains(&nn.start_byte())
                || ref_kind(k) == "ref"
                    && c_family
                    && name.chars().any(|ch| ch.is_ascii_uppercase())
                    && !name.chars().any(|ch| ch.is_lowercase())
            {
                continue;
            }
            let parent = walk.parents.get(&nn.id()).copied().or_else(|| nn.parent());
            let kind = ref_kind(k);
            // Ruby: `def leaf` names a method and calls none.
            if l.name == "ruby"
                && parent.is_some_and(|p| {
                    matches!(p.kind(), "method" | "singleton_method") && p.child_by_field_name("name").is_some_and(|x| x.id() == nn.id())
                })
            {
                continue;
            }
            // C#: `Leaf<int>` stands where a plain name would.
            let (site, parent) = match parent {
                Some(p) if kind == "call" && p.kind() == "generic_name" => (p, p.parent()),
                _ => (nn, parent),
            };
            let recv = kind != "import" && has_receiver(site, parent);
            let rv = if recv { receiver_name(site, parent, src) } else { None };
            let recv_local = rv.as_ref().is_some_and(|(_, at)| walk.locals.contains(at));
            let mut via = if kind == "import" { import_source(nn, &walk.parents, src) } else { rv.map(|x| x.0) };
            // Rust: a call through a path (`db::open_ro()`) keeps the path, read from where it is.
            let qual = rust && kind == "call" && recv && parent.is_some_and(|p| p.kind() == "scoped_identifier");
            if qual {
                let segs = parent.and_then(|p| p.child_by_field_name("path")).and_then(|q| rust_segments(q.utf8_text(src).ok()?));
                let at = walk.rust_place(nn);
                via = segs.and_then(|s| rust_qualifier(&s, &at.mods, &at.blocks, at.ty.as_deref(), &rust_scopes, 0));
            }
            let mut name = name;
            if rust && kind == "call" && !recv {
                if parent.is_some_and(|p| p.kind() == "macro_invocation") {
                    via = Some(RUST_MACRO.to_string());
                } else if let Some((item, path)) = rust_imported(&name, walk.rust_place(nn), &rust_scopes) {
                    (name, via) = (item, Some(format!("{RUST_USE}{path}")));
                }
            }
            let rtype = match (c_lang, kind, parent) {
                (true, "call", Some(p)) if recv && p.kind() == "field_expression" => c_chain(p, &walk, src, 0),
                (true, "ref", Some(p)) => c_slot(nn, p, &walk, src),
                (false, "call", Some(p)) if cpp && recv && p.kind() == "field_expression" => {
                    cpp_chain(p, &walk, src, 0).map(|t| cpp_with_ns(t, p, src))
                }
                (false, "call", Some(p)) if l.name == "go" && recv && p.kind() == "selector_expression" => {
                    p.child_by_field_name("operand").and_then(|o| {
                        let local = walk.locals.contains(&o.start_byte()) || walk.file_locals.contains_key(&o.start_byte());
                        walk.typed.go(o, local, src)
                    })
                }
                (false, "call", Some(p)) if l.family == "js" && recv && p.kind() == "member_expression" => {
                    p.child_by_field_name("object").and_then(|o| walk.typed.js(o, src))
                }
                (false, "call", _) if l.name == "go" => walk.typed.names_inner_type(nn, src).then(|| tsrecv::GO_UNCLEAR.to_string()),
                (false, "call", _) => evidence.calls.get(&nn.start_byte()).cloned(),
                _ => None,
            };
            out.refs.push(Ref {
                kind,
                name,
                line: nn.start_position().row as u32 + 1,
                caller: None,
                recv,
                via,
                recv_local,
                rtype,
                qual,
                pos: nn.start_byte(),
            });
        }
    }
    if rust {
        rust_macro_refs(&walk, &rust_scopes, src, &mut out.refs);
    }
    // A file-level local hides an argument only when the file defines nothing of that name
    // (`main = click.command(main)` rebinds a definition).
    if !walk.file_locals.is_empty() {
        let defined: HashSet<&str> = out.defs.iter().map(|d| d.name.as_str()).collect();
        let hidden: HashSet<usize> = walk.file_locals.iter().filter(|(_, n)| !defined.contains(n.as_str())).map(|(pos, _)| *pos).collect();
        out.refs.retain(|r| !matches!(r.kind, "ref" | "call") || !hidden.contains(&r.pos));
    }
    // A stub beside a definition of the same name in the same scope is not a symbol of its
    // own: calls reach the one definition with certainty.
    if !stubs.is_empty() {
        let real: HashSet<(String, usize)> = out
            .defs
            .iter()
            .filter(|d| !stubs.contains_key(&d.start))
            .filter_map(|d| {
                let n = tree.root_node().descendant_for_byte_range(d.start, d.start)?;
                Some((d.name.clone(), python_scope(n)?))
            })
            .collect();
        out.defs.retain(|d| stubs.get(&d.start).is_none_or(|k| !real.contains(k)));
    }
    nest(&mut out, rust);
    marks(&mut out.defs, src, tree.root_node());
    if l.family == "js" {
        let nodes = crate::tsjs::named_nodes(tree.root_node());
        let occurrences = crate::tsjs::occurrences(&nodes, src);
        mark_js_call_proofs(&nodes, &occurrences, src, &mut out.refs);
        out.js_exports = crate::tsjs::Exports::read(&nodes, &occurrences, src).map(Box::new);
    } else if l.family == "python" {
        out.py_writes = python_calls::mark(tree.root_node(), src, &mut out.defs, &mut out.refs);
    }
    if rust {
        rust_impl_modules(&mut out, &walk.rust_methods);
        out.rust_traits = Some(Box::new(crate::rusttrait::extract(walk.rust_items.iter().copied(), src, |node, segments| {
            let at = walk.rust_place(node);
            rust_qualifier(segments, &at.mods, &at.blocks, None, &rust_scopes, 0)
                .and_then(|path| path.rsplit("::").next().map(str::to_string))
        })));
    }
    out
}

const JS_LOCAL_CONST: &str = "js:local-const";
const JS_LOCAL_DECL: &str = "js:local-decl";
const JS_METHOD: &str = "js:method:";

pub(crate) fn js_local_proof(via: Option<&str>) -> bool {
    via.is_some_and(|marker| matches!(marker, JS_LOCAL_CONST | JS_LOCAL_DECL) || marker.starts_with(JS_METHOD))
}

pub(crate) fn js_import_marker(via: Option<&str>) -> Option<(&str, &str)> {
    let (export, specifier) = via?.strip_prefix("js:import:")?.split_once(':')?;
    Some((specifier, export))
}

type JsNode<'a> = tree_sitter::Node<'a>;

fn js_identifier(name: &str) -> bool {
    !name.is_empty() && name.len() <= 100 && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn js_new(mut node: JsNode<'_>) -> Option<JsNode<'_>> {
    while node.kind() == "parenthesized_expression" && node.named_child_count() == 1 {
        node = node.named_child(0)?;
    }
    (node.kind() == "new_expression").then_some(node.child_by_field_name("constructor")?).filter(|n| n.kind() == "identifier")
}

fn js_imports<'a>(statement: JsNode<'a>, src: &'a [u8]) -> Vec<(JsNode<'a>, &'a str, &'a str)> {
    let Some(specifier) = statement.child_by_field_name("source").and_then(|n| n.utf8_text(src).ok()) else { return vec![] };
    let Some(specifier) = specifier.get(1..specifier.len().saturating_sub(1)).filter(|s| s.starts_with("./") || s.starts_with("../"))
    else {
        return vec![];
    };
    if statement.children(&mut statement.walk()).any(|n| matches!(n.kind(), "type" | "typeof" | "import_attribute")) {
        return vec![];
    }
    let Some(clause) = statement.named_children(&mut statement.walk()).find(|n| n.kind() == "import_clause") else { return vec![] };
    let mut imports = Vec::new();
    for item in clause.named_children(&mut clause.walk()) {
        if item.kind() == "identifier" {
            imports.push((item, "default", specifier));
        } else if item.kind() == "named_imports" {
            for entry in item.named_children(&mut item.walk()).filter(|n| n.kind() == "import_specifier") {
                if entry.children(&mut entry.walk()).any(|n| matches!(n.kind(), "type" | "typeof")) {
                    continue;
                }
                if let Some(name) = entry.child_by_field_name("name").filter(|n| matches!(n.kind(), "identifier" | "default"))
                    && let Ok(export) = name.utf8_text(src)
                {
                    imports.push((entry.child_by_field_name("alias").unwrap_or(name), export, specifier));
                }
            }
        }
    }
    imports
}

fn js_class_body_provable(body: JsNode<'_>, src: &[u8]) -> bool {
    let mut nodes = Vec::new();
    for method in body.named_children(&mut body.walk()).filter(|n| n.kind() != "comment") {
        if method.kind() != "method_definition"
            || method
                .child_by_field_name("name")
                .is_none_or(|name| name.kind() != "property_identifier" || name.utf8_text(src) == Ok("constructor"))
            || method.children(&mut method.walk()).any(|n| n.kind() == "decorator")
        {
            return false;
        }
        nodes.push(method);
    }
    // Even one syntactic call can execute repeatedly. Giving a method access to its receiver
    // can change dispatch on the next iteration, including through changes to its prototype.
    while let Some(node) = nodes.pop() {
        if matches!(node.kind(), "this" | "super") {
            return false;
        }
        nodes.extend(node.named_children(&mut node.walk()));
    }
    true
}

/// What a file's test tools may put in the place of its imports.
#[derive(Default)]
struct JsMocks<'a> {
    /// Any import.
    every: bool,
    /// The exports of these names.
    names: HashSet<&'a str>,
}

/// The call that `node`, a function's name, `object.name` or `object['name']`, makes.
fn js_called_as(node: JsNode<'_>) -> Option<JsNode<'_>> {
    let mut callee = node;
    while let Some(parent) = callee.parent() {
        let through = match parent.kind() {
            "string" | "parenthesized_expression" | "non_null_expression" | "as_expression" | "satisfies_expression" => true,
            "member_expression" => parent.child_by_field_name("property") == Some(callee),
            "subscript_expression" => parent.child_by_field_name("index") == Some(callee),
            _ => return Some(parent).filter(|p| p.kind() == "call_expression" && p.child_by_field_name("function") == Some(callee)),
        };
        if !through {
            return None;
        }
        callee = parent;
    }
    None
}

impl<'a> JsMocks<'a> {
    /// A use of a mocking function that is no plain call may give it another name, so only the
    /// uses known to be harmless leave the imports alone.
    fn read(occurrences: &crate::tsjs::Occurrences<'_, '_>, calls: &[JsNode<'a>], src: &'a [u8]) -> Self {
        let mut mocks = JsMocks::default();
        let uses = |names: &'static [&'static str]| names.iter().flat_map(|name| occurrences.get(name).into_iter().flatten().copied());
        // Where a file takes a function out of a test tool, under its own name or another.
        let taken = |node: JsNode<'_>| {
            node.kind() == "shorthand_property_identifier_pattern"
                || node.parent().is_some_and(|p| {
                    matches!(p.kind(), "pair_pattern" | "import_specifier")
                        && [p.child_by_field_name("key"), p.child_by_field_name("name")].contains(&Some(node))
                })
        };
        let member = |node: JsNode<'_>| matches!(node.kind(), "property_identifier" | "string_fragment");
        for node in uses(&["mock", "doMock", "setMock", "mockModule", "unstable_mockModule"]) {
            // `spy.mock.calls` reads what a mock recorded.
            let recorded =
                node.parent().filter(|p| p.kind() == "member_expression").and_then(|m| Some((m, m.parent()?))).is_some_and(|(m, up)| {
                    up.kind() == "member_expression"
                        && up.child_by_field_name("object") == Some(m)
                        && up.child_by_field_name("property").and_then(|p| p.utf8_text(src).ok()).is_some_and(|name| {
                            matches!(
                                name,
                                "calls" | "results" | "instances" | "contexts" | "lastCall" | "settledResults" | "invocationCallOrder"
                            )
                        })
                });
            let accessed = member(node) && node.parent().is_some_and(|p| matches!(p.kind(), "member_expression" | "string"));
            mocks.every |= taken(node) || accessed && !recorded && (js_called_as(node).is_some() || node.kind() == "property_identifier");
        }
        for node in uses(&["module"]) {
            let object = node.parent().and_then(|p| p.child_by_field_name("object")).and_then(|o| o.utf8_text(src).ok());
            mocks.every |= member(node) && object.is_some_and(|o| o.ends_with("mock")) && js_called_as(node).is_some();
        }
        for node in uses(&["spyOn", "replaceProperty"]) {
            let renamed = node
                .parent()
                .is_some_and(|p| p.kind() == "pair_pattern" || p.kind() == "import_specifier" && p.child_by_field_name("alias").is_some());
            let bound = taken(node) && !renamed;
            mocks.every |= !bound && js_called_as(node).is_none_or(|call| js_replaced_name(call, src).is_none());
        }
        // `spyOn(target, "name")`, `sinon.stub(target, "name")`: whatever the target is.
        mocks.names = calls.iter().filter_map(|call| js_replaced_name(*call, src)).collect();
        mocks
    }
}

/// The name in `replace(target, "name", ..)`.
fn js_replaced_name<'a>(call: JsNode<'a>, src: &'a [u8]) -> Option<&'a str> {
    let arguments = call.child_by_field_name("arguments")?;
    let name = arguments.named_children(&mut arguments.walk()).filter(|n| n.kind() != "comment").nth(1)?;
    let text = name.utf8_text(src).ok().filter(|_| matches!(name.kind(), "string" | "template_string"))?;
    text.get(1..text.len().saturating_sub(1)).filter(|name| js_identifier(name))
}

/// Record only bindings whose uses the syntax scan can account for.
fn mark_js_call_proofs<'t>(nodes: &[JsNode<'t>], occurrences: &crate::tsjs::Occurrences<'t, '_>, src: &[u8], refs: &mut [Ref]) {
    let root = nodes[0];
    if root.has_error() || std::str::from_utf8(src).is_err() {
        return;
    }
    let module = root.named_children(&mut root.walk()).any(|n| matches!(n.kind(), "import_statement" | "export_statement"));
    let escapes = src.contains(&b'\\');
    let mut calls = Vec::new();
    let mut instances = HashMap::new();
    let mut classes = HashMap::new();
    let mut functions = HashMap::new();
    let mut imports = HashMap::new();
    for &node in nodes {
        if escapes && crate::tsjs::escaped_identifier(node, src) {
            return;
        }
        let kind = node.kind();
        if kind == "with_statement" {
            return;
        }
        if kind == "call_expression" {
            calls.push(node);
        }
        if kind == "import_statement" {
            for (local, export, specifier) in js_imports(node, src) {
                if let Ok(name) = local.utf8_text(src) {
                    imports.insert(name, (local, export, specifier));
                }
            }
        }
        if kind == "class_declaration"
            && let scope = node.parent()
            && scope.is_some_and(|n| n.kind() == "statement_block" || module && n == root)
            && let Some(name) = node.child_by_field_name("name")
            && let Ok(text) = name.utf8_text(src)
            && let Some(body) = node.child_by_field_name("body")
            && node.named_children(&mut node.walk()).all(|n| n == name || n == body)
            && js_class_body_provable(body, src)
        {
            classes.insert(text, (name, body, scope));
        }
        if kind == "function_declaration"
            && node.parent().is_some_and(|n| n.kind() == "export_statement" && n.parent() == Some(root) || module && n == root)
            && let Some(name) = node.child_by_field_name("name")
            && let Ok(text) = name.utf8_text(src)
        {
            functions.insert(text, (name, 0, JS_LOCAL_DECL));
        }
        if kind == "variable_declarator"
            && let Some(declaration) = node.parent().filter(|n| n.kind() == "lexical_declaration")
            && declaration.child_by_field_name("kind").is_some_and(|n| n.kind() == "const")
            && let Some(name) = node.child_by_field_name("name").filter(|n| n.kind() == "identifier")
            && let Ok(text) = name.utf8_text(src)
            && let Some(value) = node.child_by_field_name("value")
        {
            let scope = declaration.parent();
            let module_level = scope == Some(root) || scope.is_some_and(|n| n.kind() == "export_statement" && n.parent() == Some(root));
            if module_level && matches!(value.kind(), "arrow_function" | "function_expression") {
                functions.insert(text, (name, declaration.end_byte(), JS_LOCAL_CONST));
            }
            if let Some(constructor) = js_new(value) {
                instances.insert(text, (name, constructor, declaration.end_byte(), scope));
            }
        }
    }
    if occurrences.contains_key("eval") {
        return;
    }
    // The word index cannot track other names.
    let uses_of = |name: &str| occurrences.get(name).filter(|_| js_identifier(name));
    let mut bare = HashMap::<&str, Vec<JsNode<'_>>>::new();
    for call in &calls {
        if let Some(name) = call.child_by_field_name("function").filter(|n| n.kind() == "identifier")
            && let Ok(text) = name.utf8_text(src)
        {
            bare.entry(text).or_default().push(name);
        }
    }
    let mocks = if imports.is_empty() { JsMocks::default() } else { JsMocks::read(occurrences, &calls, src) };
    let mut proofs = HashMap::new();
    for (text, sites) in bare {
        let function = functions.get(text);
        let import = imports.get(text).filter(|(_, export, _)| !mocks.every && !mocks.names.contains(export));
        if function.is_none() && import.is_none() {
            continue;
        }
        // The one occurrence that binds or writes the name.
        let mut binders = uses_of(text).into_iter().flatten().filter(|n| !crate::tsjs::only_reads(**n));
        let (Some(only), None) = (binders.next(), binders.next()) else { continue };
        if let Some(&(binding, end, marker)) = function
            && binding == *only
        {
            for site in &sites {
                if site.start_byte() >= end {
                    proofs.insert(site.start_byte(), marker.to_string());
                }
            }
        }
        if let Some(&(binding, export, specifier)) = import
            && binding == *only
        {
            for site in sites {
                proofs.insert(site.start_byte(), format!("js:import:{export}:{specifier}"));
            }
        }
    }
    for call in calls {
        let Some(member) = call.child_by_field_name("function").filter(|n| n.kind() == "member_expression") else { continue };
        let Some(object) = member.child_by_field_name("object") else { continue };
        let Some(method) = member.child_by_field_name("property").filter(|n| n.kind() == "property_identifier") else { continue };
        let scope = std::iter::successors(call.parent(), |n| n.parent()).find(|n| {
            matches!(n.kind(), "program" | "statement_block" | "arrow_function" | "switch_body" | "for_statement" | "for_in_statement")
        });
        let Some(constructor) = js_new(object).or_else(|| {
            let text = object.utf8_text(src).ok()?;
            let &(binding, constructor, end, declared) = instances.get(text)?;
            let uses = uses_of(text)?;
            (object.kind() == "identifier"
                && uses.len() == 2
                && uses.contains(&binding)
                && binding.start_byte() != object.start_byte()
                && object.start_byte() >= end
                && scope.is_some()
                && scope == declared)
                .then_some(constructor)
        }) else {
            continue;
        };
        let Ok(class) = constructor.utf8_text(src) else { continue };
        let Some(&(binding, body, declared)) = classes.get(class) else { continue };
        let Some(uses) = uses_of(class) else { continue };
        if uses.len() != 2
            || !uses.contains(&binding)
            || binding.start_byte() >= constructor.start_byte()
            || declared != Some(root) && declared != scope
        {
            continue;
        }
        let mut cursor = body.walk();
        let mut methods = body
            .named_children(&mut cursor)
            .filter(|n| n.child_by_field_name("name").is_some_and(|name| name.utf8_text(src) == method.utf8_text(src)));
        if let Some(target) = methods.next()
            && methods.next().is_none()
            && !target.children(&mut target.walk()).any(|n| matches!(n.kind(), "static" | "get" | "set" | "decorator"))
        {
            proofs.insert(method.start_byte(), format!("{JS_METHOD}{class}"));
        }
    }
    for r in refs {
        if r.kind == "call"
            && let Some(proof) = proofs.remove(&r.pos)
        {
            r.via = Some(proof);
        }
    }
}

/// Rust: a method of an impl inside inline modules is named with them (`a.S` for `mod a { impl S
/// { .. } }`), like a function there (`a.f`): two same-name types of one file stay apart. A
/// function is a method exactly when it is in an impl or trait body (`methods`, by start byte),
/// whatever type the impl is for (`impl Tr for &S`).
fn rust_impl_modules(p: &mut Parsed, methods: &HashSet<usize>) {
    for i in 0..p.defs.len() {
        if matches!(p.defs[i].kind.as_str(), "function" | "method") {
            p.defs[i].kind = if methods.contains(&p.defs[i].start) { "method" } else { "function" }.into();
        }
        if let (Some(c), Some(name)) = (p.defs[i].container, p.defs[i].container_name.as_ref())
            && p.defs[c].kind == "module"
        {
            let outer = match p.container_of(c) {
                Some(o) => format!("{o}.{}", p.defs[c].name),
                None => p.defs[c].name.clone(),
            };
            p.defs[i].container_name = Some(format!("{outer}.{name}"));
        }
    }
}

/// The scope a Python definition sits in: the block (or module) holding it, past its
/// decorators.
fn python_scope(n: tree_sitter::Node) -> Option<usize> {
    let mut cur = n;
    for _ in 0..4 {
        if cur.kind() == "function_definition" {
            let up = cur.parent()?;
            let up = if up.kind() == "decorated_definition" { up.parent()? } else { up };
            return Some(up.id());
        }
        cur = cur.parent()?;
    }
    None
}

/// For a Python function decorated `@overload` (`typing.overload`) or `@x.setter` /
/// `@x.deleter`: the scope it sits in. None for any other definition.
fn python_stub(def: tree_sitter::Node, src: &[u8]) -> Option<usize> {
    let dd = def.parent().filter(|p| p.kind() == "decorated_definition")?;
    let mut w = dd.walk();
    let stub = dd.children(&mut w).filter(|c| c.kind() == "decorator").any(|c| {
        let t = c.utf8_text(src).unwrap_or("").trim_start_matches('@').trim();
        t == "overload" || t.ends_with(".overload") || t.ends_with(".setter") || t.ends_with(".deleter")
    });
    if stub { python_scope(def) } else { None }
}

/// The module an imported name comes from: JS `import { X } from "./m"` -> `./m`, Python
/// `from pkg.core import X` -> `pkg.core`. None for other import forms.
fn import_source(n: tree_sitter::Node, parents: &HashMap<usize, tree_sitter::Node>, src: &[u8]) -> Option<String> {
    let mut cur = n;
    for _ in 0..5 {
        let p = parents.get(&cur.id()).copied().or_else(|| cur.parent())?;
        match p.kind() {
            "import_statement" => {
                let s = p.child_by_field_name("source")?.utf8_text(src).ok()?;
                return Some(s.trim_matches(['"', '\'', '`']).to_string());
            }
            "import_from_statement" => return p.child_by_field_name("module_name")?.utf8_text(src).ok().map(str::to_string),
            // Go: the alias (`ilog "example.com/m/internal/log"`).
            "import_spec" => return p.child_by_field_name("name")?.utf8_text(src).ok().map(str::to_string),
            _ => cur = p,
        }
    }
    None
}

/// Rust: what a file's modules declare, for reading the paths of its calls. Each is keyed by the
/// inline module it is in (`a::b` for `mod a { mod b { .. } }`, empty for the file's own module).
#[derive(Default)]
struct RustScopes {
    /// The names `use` brings in, with the path each stands for (`use crate::db;` -> `db`:
    /// `crate::db`), as written in that module, by (module, block, name): the block a `use`
    /// inside a function body is in (its node id), 0 for one at module level.
    uses: HashMap<(String, usize, String), Vec<String>>,
    /// Child modules (`mod db;`, `mod tests { .. }`).
    mods: HashSet<(String, String)>,
    /// Modules that take their parent's names (`use super::*;`).
    glob_super: HashSet<String>,
    /// Modules declared with a body in this file (`a::b`).
    inline: HashSet<String>,
    /// The paths of glob imports (`use std::mem::*;`), by (module, block) as in `uses`.
    globs: HashMap<(String, usize), Vec<Vec<String>>>,
    /// See [`Walk::rust_fns`]: a module's own function shadows a name a glob brings in.
    fns: HashSet<(String, String)>,
    /// See [`Walk::rust_block_fns`].
    block_fns: HashSet<(usize, String)>,
}

/// Rust: the last name of a type (`Vec<u8>` -> `Vec`, `a::Engine` -> `Engine`).
pub(crate) fn rust_type_name(t: tree_sitter::Node, src: &[u8]) -> Option<String> {
    match t.kind() {
        "type_identifier" => t.utf8_text(src).ok().map(str::to_string),
        "generic_type" => rust_type_name(t.child_by_field_name("type")?, src),
        "scoped_type_identifier" => rust_type_name(t.child_by_field_name("name")?, src),
        _ => None,
    }
}

/// Rust: a path's names, generic arguments left out (`crate::a::Vec::<u8>` -> `crate`, `a`,
/// `Vec`). None for a path through a qualified type (`<T as Tr>::f`) or a raw identifier.
pub(crate) fn rust_segments(text: &str) -> Option<Vec<String>> {
    if text.starts_with('<') {
        return None;
    }
    let mut flat = String::new();
    let mut depth = 0usize;
    for ch in text.chars() {
        match ch {
            '<' => depth += 1,
            '>' => depth = depth.saturating_sub(1),
            c if depth == 0 && !c.is_whitespace() => flat.push(c),
            _ => {}
        }
    }
    let segs: Vec<String> = flat.split("::").filter(|s| !s.is_empty()).map(str::to_string).collect();
    (!segs.is_empty() && segs.iter().all(|s| s.chars().all(|c| c.is_alphanumeric() || c == '_'))).then_some(segs)
}

/// Rust: the `use` declarations and `mod` items of a file (see [`RustScopes`]).
fn rust_scopes(walk: &Walk, src: &[u8]) -> RustScopes {
    let mut sc = RustScopes { fns: walk.rust_fns.clone(), block_fns: walk.rust_block_fns.clone(), ..Default::default() };
    for n in &walk.rust_items {
        match n.kind() {
            "mod_item" => {
                if let Some(name) = n.child_by_field_name("name").and_then(|x| x.utf8_text(src).ok()) {
                    let at = &walk.rust_place(*n).mods;
                    if n.child_by_field_name("body").is_some() {
                        sc.inline.insert(at.iter().map(String::as_str).chain([name]).collect::<Vec<_>>().join("::"));
                    }
                    sc.mods.insert((at.join("::"), name.to_string()));
                }
            }
            "use_declaration" => {
                if let Some(a) = n.child_by_field_name("argument") {
                    let at = walk.rust_place(*n);
                    let key = (at.mods.join("::"), at.blocks.last().copied().unwrap_or(0));
                    rust_use(a, &[], &key, src, &mut sc, 0);
                }
            }
            _ => {}
        }
    }
    sc
}

/// Rust: the names one `use` tree brings into module `key`, under path `prefix`.
fn rust_use(n: tree_sitter::Node, prefix: &[String], key: &(String, usize), src: &[u8], sc: &mut RustScopes, depth: usize) {
    if depth > 8 {
        return;
    }
    let path = |x: Option<tree_sitter::Node>| -> Option<Vec<String>> {
        let mut p = prefix.to_vec();
        if let Some(x) = x {
            p.extend(rust_segments(x.utf8_text(src).ok()?)?);
        }
        Some(p)
    };
    match n.kind() {
        "use_as_clause" => {
            if let (Some(p), Some(alias)) =
                (path(n.child_by_field_name("path")), n.child_by_field_name("alias").and_then(|a| a.utf8_text(src).ok()))
            {
                sc.uses.insert((key.0.clone(), key.1, alias.to_string()), p);
            }
        }
        "scoped_use_list" => {
            if let (Some(p), Some(list)) = (path(n.child_by_field_name("path")), n.child_by_field_name("list")) {
                rust_use(list, &p, key, src, sc, depth + 1);
            }
        }
        "use_list" => {
            let mut w = n.walk();
            for c in n.named_children(&mut w) {
                rust_use(c, prefix, key, src, sc, depth + 1);
            }
        }
        "use_wildcard" => {
            if let Some(p) = path(n.named_child(0)) {
                if key.1 == 0 && p == ["super"] {
                    sc.glob_super.insert(key.0.clone());
                }
                sc.globs.entry(key.clone()).or_default().push(p);
            }
        }
        // `use a::{self}`: `a` itself.
        "self" if !prefix.is_empty() => {
            sc.uses.insert((key.0.clone(), key.1, prefix[prefix.len() - 1].clone()), prefix.to_vec());
        }
        _ => {
            if let Some(p) = path(Some(n))
                && let Some(last) = p.last().filter(|l| !matches!(l.as_str(), "self" | "super" | "crate"))
            {
                sc.uses.insert((key.0.clone(), key.1, last.clone()), p);
            }
        }
    }
}

/// Rust: a call's path (its names before the called one) read from where it is written (inside
/// inline modules `mods` and blocks `blocks`, in an impl of `ty`), as a path from the file's own module:
/// `crate::a` (from the crate root), `self::a` (from the file's module), `super::a` (one module up
/// per `super`), `Self::T` (the impl's type), or as written when its first name comes from
/// nothing the file declares (another crate, a glob import, a type of another module).
fn rust_qualifier(segs: &[String], mods: &[String], blocks: &[usize], ty: Option<&str>, sc: &RustScopes, depth: usize) -> Option<String> {
    let join = |head: &str, a: &[String], b: &[String]| {
        std::iter::once(head).chain(a.iter().map(String::as_str)).chain(b.iter().map(String::as_str)).collect::<Vec<_>>().join("::")
    };
    let first = segs.first()?;
    match first.as_str() {
        "crate" => Some(join("crate", &[], &segs[1..])),
        "Self" => ty.map(|t| join("Self", &[t.to_string()], &segs[1..])),
        "self" => Some(join("self", mods, &segs[1..])),
        "super" => {
            let ups = segs.iter().take_while(|s| *s == "super").count();
            if ups <= mods.len() {
                Some(join("self", &mods[..mods.len() - ups], &segs[ups..]))
            } else {
                let supers = vec!["super".to_string(); ups - mods.len() - 1];
                Some(join("super", &supers, &segs[ups..]))
            }
        }
        name => {
            let mut m = mods.len();
            loop {
                let key = mods[..m].join("::");
                // A `use` in a block around the call first (innermost out), then the module's.
                let inner: &[usize] = if m == mods.len() { blocks } else { &[] };
                let found = inner.iter().rev().chain([0].iter()).find_map(|b| sc.uses.get(&(key.clone(), *b, name.to_string())));
                if let Some(u) = found
                    && depth < 4
                    && u.first().is_some_and(|f| f != name)
                {
                    let mut full = u.clone();
                    full.extend(segs[1..].iter().cloned());
                    return rust_qualifier(&full, &mods[..m], &[], ty, sc, depth + 1);
                }
                if sc.mods.contains(&(key.clone(), name.to_string())) {
                    return Some(join("self", &mods[..m], segs));
                }
                if m > 0 && sc.glob_super.contains(&key) && !sc.fns.contains(&(key.clone(), name.to_string())) {
                    m -= 1;
                    continue;
                }
                return Some(segs.join("::"));
            }
        }
    }
}

/// Rust: the `via` of a macro invocation's reference (`write!(..)`), which reaches only macros.
const RUST_MACRO: &str = "!";

/// Rust: the `via` prefix of a bare call through a `use` (`use std::fs::read; read(..)`),
/// followed by the path before the item's name.
const RUST_USE: &str = "use:";

/// Rust: the path [`rust_imported`] gives a bare call whose name a glob import from outside the
/// project or the prelude may supply.
const RUST_GLOB: &str = "*";

/// Rust: the functions of the standard prelude (2024 edition).
const RUST_PRELUDE: &[&str] = &["drop", "size_of", "size_of_val", "align_of", "align_of_val"];

/// Rust: what supplies a bare call's name through glob imports (see [`rust_glob_source`]).
#[derive(Clone, PartialEq)]
enum RustGlob {
    /// A `use` or function of the call's own scope names it, which beats any glob.
    Here,
    /// An item a module of this file holds or imports, which the file's own modules see: (its
    /// name, its path before the name).
    Item(String, String),
    /// One project module the glob names and the index cannot read here: the name, the module.
    Maybe(String, String),
    /// A glob from outside the project, or more than one module, may supply it.
    Outside,
    /// No glob brings it in.
    None,
}

/// Rust: what supplies a bare call's name, from the innermost block out; a glob of another file's
/// module may re-export outside globs (`pub use std::mem::*`).
fn rust_glob_source(name: &str, at: &RustPlace, sc: &RustScopes) -> RustGlob {
    let key = at.mods.join("::");
    for i in (0..=at.blocks.len()).rev() {
        let b = if i == 0 { 0 } else { at.blocks[i - 1] };
        let own = if b == 0 { sc.fns.contains(&(key.clone(), name.to_string())) } else { sc.block_fns.contains(&(b, name.to_string())) };
        if own || sc.uses.contains_key(&(key.clone(), b, name.to_string())) {
            return RustGlob::Here;
        }
        let g = rust_globs_at(name, &at.mods, &at.blocks[..i], b, at.ty.as_deref(), sc, 0);
        if g != RustGlob::None {
            return g;
        }
    }
    RustGlob::None
}

/// Rust: what the glob imports of module `mods`, block `b` (inside `blocks`) bring in for `name`.
fn rust_globs_at(name: &str, mods: &[String], blocks: &[usize], b: usize, ty: Option<&str>, sc: &RustScopes, depth: usize) -> RustGlob {
    let mut found = RustGlob::None;
    for g in sc.globs.get(&(mods.join("::"), b)).into_iter().flatten() {
        // An enum's variants (`use Color::*`): no function.
        if g.last().is_some_and(|l| l.starts_with(|c: char| c.is_ascii_uppercase())) {
            continue;
        }
        let Some(q) = rust_qualifier(g, mods, blocks, ty, sc, 0) else { return RustGlob::Outside };
        let segs: Vec<String> = q.split("::").map(str::to_string).collect();
        let x = match segs[0].as_str() {
            "self" if depth < 8 && (segs.len() == 1 || sc.inline.contains(&segs[1..].join("::"))) => {
                let target = &segs[1..];
                if target == mods {
                    continue;
                }
                let x = rust_module_names(name, target, sc, depth + 1);
                if mods.starts_with(target) {
                    x
                } else {
                    // Another module's private items do not come through a glob.
                    match x {
                        RustGlob::Item(n, p) => RustGlob::Maybe(n, p),
                        x => x,
                    }
                }
            }
            "crate" | "self" | "super" => RustGlob::Maybe(name.to_string(), q),
            _ => RustGlob::Outside,
        };
        found = match (found, x) {
            (RustGlob::Item(n, p), _) | (_, RustGlob::Item(n, p)) => return RustGlob::Item(n, p),
            (f, RustGlob::None) => f,
            (RustGlob::None, x) => x,
            (RustGlob::Maybe(n, p), RustGlob::Maybe(m, r)) if (&n, &p) == (&m, &r) => RustGlob::Maybe(n, p),
            _ => RustGlob::Outside,
        };
    }
    found
}

/// Rust: what module `mods` of this file brings in for `name` at its top level: its own function
/// or `use`, else its globs.
fn rust_module_names(name: &str, mods: &[String], sc: &RustScopes, depth: usize) -> RustGlob {
    let key = mods.join("::");
    let here = std::iter::once("self").chain(mods.iter().map(String::as_str)).collect::<Vec<_>>().join("::");
    if sc.fns.contains(&(key.clone(), name.to_string())) {
        return RustGlob::Item(name.to_string(), here);
    }
    if sc.uses.contains_key(&(key, 0, name.to_string())) {
        let full = rust_qualifier(&[name.to_string()], mods, &[], None, sc, 0).unwrap_or_default();
        return match full.rsplit_once("::") {
            Some((p, l)) => RustGlob::Item(l.to_string(), p.to_string()),
            None => RustGlob::Outside,
        };
    }
    rust_globs_at(name, mods, &[], 0, None, sc, depth)
}

/// Rust: the item a bare call names when a `use` around it brings the name in: (its name, its
/// path before the name), past a rename (`use a::f as g`); the name and [`RUST_GLOB`] when a
/// glob from outside the project or the prelude may supply it. None when nothing of these names
/// it, or for a type (`Wrapper(x)`).
fn rust_imported(name: &str, at: &RustPlace, sc: &RustScopes) -> Option<(String, String)> {
    if name.starts_with(|c: char| c.is_ascii_uppercase()) {
        return None;
    }
    match rust_glob_source(name, at, sc) {
        RustGlob::Here => {}
        RustGlob::Item(n, p) => return Some((n, p)),
        RustGlob::Maybe(n, p) if !RUST_PRELUDE.contains(&name) => return Some((n, p)),
        RustGlob::None if !RUST_PRELUDE.contains(&name) => {}
        _ => return Some((name.to_string(), RUST_GLOB.to_string())),
    }
    // A function a block around the call declares, nearer than any `use` of the name, is the one.
    let module = at.mods.join("::");
    for b in at.blocks.iter().rev() {
        if sc.uses.contains_key(&(module.clone(), *b, name.to_string())) {
            break;
        }
        if sc.block_fns.contains(&(*b, name.to_string())) {
            return None;
        }
    }
    let full = rust_qualifier(&[name.to_string()], &at.mods, &at.blocks, at.ty.as_deref(), sc, 0)?;
    if full == name {
        return None;
    }
    let (path, last) = full.rsplit_once("::").unwrap_or(("", &full));
    Some((last.to_string(), path.to_string()))
}

/// Rust words that may stand before a parenthesized group in a macro's arguments without
/// calling anything.
const RUST_NOT_CALLS: &[&str] = &["Some", "Ok", "Err"];

/// Rust: the calls written in macro arguments (`debug_assert!(self.multi_line())`,
/// `vec![db::open()]`), which the grammar keeps as tokens: a name followed by a parenthesized
/// group, bare, through a receiver (`x.f(..)`) or through a path (`a::f(..)`).
fn rust_macro_refs(walk: &Walk, sc: &RustScopes, src: &[u8], refs: &mut Vec<Ref>) {
    for m in &walk.rust_items {
        if m.kind() != "macro_invocation" {
            continue;
        }
        let mut w = m.walk();
        let Some(tt) = m.children(&mut w).find(|c| c.kind() == "token_tree") else { continue };
        // Closure parameters written in the arguments (`|check| check(1)`): calls of them call
        // no definition.
        let mut params = HashSet::new();
        rust_closure_params(tt, src, &mut params, 0);
        rust_token_calls(tt, tt, walk, sc, src, &params, refs, 0);
    }
}

/// Rust: the names between `|` pairs of a macro's tokens (closure parameters), at any depth.
fn rust_closure_params<'s>(tt: tree_sitter::Node, src: &'s [u8], out: &mut HashSet<&'s str>, depth: usize) {
    if depth > 32 {
        return;
    }
    let mut open = false;
    for i in 0..tt.child_count() {
        let Some(k) = tt.child(i) else { continue };
        match (k.kind(), k.utf8_text(src).unwrap_or("")) {
            ("token_tree", _) => rust_closure_params(k, src, out, depth + 1),
            (_, "|") => open = !open,
            (_, "||") => open = false,
            ("identifier", t) if open => {
                out.insert(t);
            }
            _ => {}
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn rust_token_calls<'t>(
    root: tree_sitter::Node<'t>,
    tt: tree_sitter::Node<'t>,
    walk: &Walk,
    sc: &RustScopes,
    src: &[u8],
    params: &HashSet<&str>,
    refs: &mut Vec<Ref>,
    depth: usize,
) {
    if depth > 32 {
        return;
    }
    let kids: Vec<tree_sitter::Node> = (0..tt.child_count()).filter_map(|i| tt.child(i)).collect();
    let text = |n: &tree_sitter::Node| n.utf8_text(src).unwrap_or("");
    for (i, k) in kids.iter().enumerate() {
        if k.kind() == "token_tree" {
            rust_token_calls(root, *k, walk, sc, src, params, refs, depth + 1);
            continue;
        }
        let group = kids.get(i + 1).is_some_and(|g| g.kind() == "token_tree" && g.child(0).is_some_and(|o| o.kind() == "("));
        let name = text(k);
        let prev = i.checked_sub(1).map(|j| text(&kids[j])).unwrap_or("");
        // `fn name(..)` declares a function the macro generates.
        if k.kind() != "identifier"
            || !group
            || RUST_NOT_CALLS.contains(&name)
            || prev == "fn"
            || walk.locals.contains(&k.start_byte())
            || prev != "." && prev != "::" && params.contains(name)
        {
            continue;
        }
        let (mut recv, mut via, mut qual) = (false, None, false);
        if prev.ends_with('.') && !prev.ends_with("..") {
            recv = true;
            via = (prev == ".")
                .then(|| i.checked_sub(2).map(|j| kids[j]))
                .flatten()
                .filter(|r| matches!(r.kind(), "identifier" | "self"))
                .map(|r| text(&r).to_string());
        } else if prev == "::" {
            let mut segs = vec![];
            let mut j = i - 1;
            while j >= 1 && text(&kids[j]) == "::" && matches!(kids[j - 1].kind(), "identifier" | "self" | "super" | "crate") {
                segs.push(text(&kids[j - 1]).to_string());
                if j < 2 {
                    j = 0;
                    break;
                }
                j -= 2;
            }
            // A path the tokens cut (`<T>::f`, `::f`) is left out.
            if segs.is_empty() || j > 0 && text(&kids[j]).ends_with([':', '>']) {
                continue;
            }
            segs.reverse();
            let at = walk.rust_place(root);
            (recv, qual) = (true, true);
            via = rust_qualifier(&segs, &at.mods, &at.blocks, at.ty.as_deref(), sc, 0);
        }
        let mut name = name.to_string();
        if !recv && let Some((item, path)) = rust_imported(&name, walk.rust_place(root), sc) {
            (name, via) = (item, Some(format!("{RUST_USE}{path}")));
        }
        refs.push(Ref {
            kind: "call",
            name,
            line: k.start_position().row as u32 + 1,
            caller: None,
            recv,
            via,
            recv_local: false,
            rtype: None,
            qual,
            pos: k.start_byte(),
        });
    }
}

/// Dedupe definitions, link each to its innermost enclosing definition, and refs to theirs.
fn nest(p: &mut Parsed, rust: bool) {
    p.defs.sort_by_key(|d| (d.start, std::cmp::Reverse(d.end)));
    // Same name on the same line from two patterns (declaration vs definition): keep the widest,
    // and an explicit container name from either.
    let mut first: HashMap<(String, usize), usize> = HashMap::new();
    let mut keep = vec![true; p.defs.len()];
    for (i, k) in keep.iter_mut().enumerate() {
        let key = (p.defs[i].name.clone(), if rust { p.defs[i].start } else { p.defs[i].line as usize });
        match first.get(&key) {
            Some(&j) => {
                *k = false;
                if p.defs[j].container_name.is_none() {
                    p.defs[j].container_name = p.defs[i].container_name.take();
                }
            }
            None => {
                first.insert(key, i);
            }
        }
    }
    let mut k = keep.iter();
    p.defs.retain(|_| *k.next().unwrap_or(&true));
    link(&mut p.defs);
    // Locals (variables inside a function body) are not symbols.
    let local: Vec<bool> = p
        .defs
        .iter()
        .map(|d| {
            matches!(d.kind.as_str(), "property" | "variable" | "constant")
                && d.container.is_some_and(|c| is_callable_kind(&p.defs[c].kind))
                // A field of a type declared inside a function is local too.
                || d.kind == FIELD && {
                    let mut up = d.container;
                    let mut inside = false;
                    for _ in 0..64 {
                        let Some(c) = up else { break };
                        if is_callable_kind(&p.defs[c].kind) {
                            inside = true;
                            break;
                        }
                        up = p.defs[c].container;
                    }
                    inside
                }
        })
        .collect();
    if local.iter().any(|x| *x) {
        let mut l = local.iter();
        p.defs.retain(|_| !*l.next().unwrap_or(&false));
        link(&mut p.defs);
    }
    for i in 0..p.defs.len() {
        let in_type = p.defs[i].container.is_some_and(|c| is_type_kind(&p.defs[c].kind)) || p.defs[i].container_name.is_some();
        if p.defs[i].kind == "function" && in_type {
            p.defs[i].kind = "method".into();
        }
    }
    // Refs: innermost definition whose byte range contains the reference (definitions are sorted).
    // One reference per name and position: a supertype (`class A(Base)`) also matches the
    // argument pattern, and keeps its own kind.
    let rank = |k: &str| match k {
        "impl" => 0,
        "call" => 1,
        "ref" => 2,
        _ => 3,
    };
    p.refs.sort_by_key(|r| (r.pos, rank(r.kind)));
    p.refs.dedup_by(|a, b| a.pos == b.pos && a.name == b.name);
    let mut stack: Vec<usize> = vec![];
    let mut di = 0;
    for r in p.refs.iter_mut() {
        while di < p.defs.len() && p.defs[di].start <= r.pos {
            while stack.last().is_some_and(|&t| p.defs[t].end <= p.defs[di].start) {
                stack.pop();
            }
            stack.push(di);
            di += 1;
        }
        while stack.last().is_some_and(|&t| p.defs[t].end <= r.pos) {
            stack.pop();
        }
        r.caller = stack.last().copied();
    }
}

fn link(defs: &mut [Def]) {
    let mut stack: Vec<usize> = vec![];
    for i in 0..defs.len() {
        while stack.last().is_some_and(|&t| defs[t].end <= defs[i].start) {
            stack.pop();
        }
        defs[i].container = stack.last().copied();
        stack.push(i);
    }
}

pub fn content_hash(b: &[u8]) -> String {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    b.hash(&mut h);
    format!("{:016x}", h.finish())
}

#[derive(Debug, Default, Clone)]
pub struct Stats {
    pub files: usize,
    pub parsed: usize,
    pub unchanged: usize,
    pub removed: usize,
    pub symbols: usize,
    pub refs: usize,
    /// References scored this run: all of them on a cold index, the change's on an update.
    pub rescored: usize,
    /// References with a target, among those scored.
    pub resolved: usize,
    pub ms: u128,
}

#[derive(Deserialize, Serialize)]
enum Work {
    Touch(String, i64, i64),
    /// A file nested deeper than [`MAX_DEPTH`]: its old rows go, no new ones are written.
    TooDeep(String, i64, i64),
    Parse {
        path: String,
        hash: String,
        size: i64,
        mtime: i64,
        parsed: Parsed,
        texts: Vec<String>,
        words: String,
    },
    /// An unchanged file whose symbols' body text is written again (a backfill or a rebuild).
    Body {
        path: String,
        size: i64,
        mtime: i64,
        texts: Vec<String>,
        words: String,
    },
}

/// Most source characters (doc comment first, then the definition) the body arm reads per symbol.
pub const BODY_CHARS: usize = 1600;

/// Does a trimmed line belong to a comment block or an attribute above a definition?
fn is_doc_line(t: &str) -> bool {
    ["//", "#", "/*", "*", "--", ";", "@"].iter().any(|p| t.starts_with(p))
}

/// Body-arm text for definition `d` of `src`: its leading comment block, then its own source,
/// at most [`BODY_CHARS`] characters, every identifier followed by its parts (see [`split_words`]).
pub fn body_text(src: &[u8], d: &Def) -> String {
    let (start, end) = (d.start.min(src.len()), d.end.min(src.len()));
    let before = String::from_utf8_lossy(&src[..start]);
    let mut doc: Vec<&str> = vec![];
    // Skip the partial line the definition starts on (indentation, `pub `), then walk upwards.
    let mut lines = before.lines().rev();
    if !before.is_empty() && !before.ends_with('\n') {
        lines.next();
    }
    for l in lines.take(60) {
        let t = l.trim();
        if t.is_empty() || !is_doc_line(t) {
            break;
        }
        doc.push(t);
    }
    doc.reverse();
    let mut raw = doc.join("\n");
    raw.push('\n');
    raw.push_str(&String::from_utf8_lossy(&src[start..end.max(start)]));
    let cut: String = raw.chars().take(BODY_CHARS).collect();
    split_words(&cut)
}

/// Words of `text` for the full-text index: each identifier as written, then its parts when it
/// has several (`fooBar foo bar`), and snake_case also as one squashed word (`foo_bar foobar`),
/// so a whole snake_case name is one term, as a camelCase one already is.
pub fn split_words(text: &str) -> String {
    let mut out = String::with_capacity(text.len() * 2);
    for tok in text.split(|c: char| !(c.is_alphanumeric() || c == '_')).filter(|t| t.chars().any(char::is_alphanumeric)) {
        out.push_str(tok);
        out.push(' ');
        let parts = crate::search::ident_parts(tok);
        if parts.len() > 1 {
            if tok.contains('_') {
                out.push_str(&parts.concat());
                out.push(' ');
            }
            if tok.chars().any(|c| c.is_uppercase() || c.is_ascii_digit()) {
                out.push_str(&parts.join(" "));
                out.push(' ');
            }
        }
    }
    out.truncate(out.trim_end().len());
    out
}

pub(crate) fn is_indexable(path: &str, size: u64) -> bool {
    lang::for_path(path).is_some() && size <= MAX_FILE && !crate::tiers::is_denied_path(path)
}

fn too_deep_key(pid: i64, path: &str) -> String {
    format!("toodeep:{pid}:{path}")
}

fn too_deep_revision(path: &str) -> String {
    let revision = lang::for_path(path).map_or(0, |language| parser_revision(language.name));
    format!("{}:{revision}:", db::LATEST)
}

fn too_deep_stamp(path: &str, size: i64, mtime: i64) -> String {
    format!("{}{size}:{mtime}", too_deep_revision(path))
}

/// Files skipped for their depth, which have no `ts_file` row to compare with, and their stamps.
fn too_deep_files(c: &Connection, pid: i64) -> Result<HashMap<String, String>> {
    let prefix = too_deep_key(pid, "");
    let mut q = c.prepare_cached("SELECT substr(k, length(?1) + 1), v FROM meta WHERE k >= ?1 AND k < ?2")?;
    Ok(q.query_map([&prefix, &format!("toodeep:{pid};")], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?)
}

// Bump the affected languages when extraction changes for unchanged source.
const PARSER_REVISIONS: &[(&str, i64)] = &[("typescript", 3), ("tsx", 3), ("javascript", 2), ("python", 2), ("go", 2)];

fn parser_revision(lang: &str) -> i64 {
    PARSER_REVISIONS.iter().find(|(name, _)| *name == lang).map_or(0, |(_, revision)| *revision)
}

struct IndexedFile {
    hash: String,
    size: i64,
    mtime: i64,
    parser_outdated: bool,
}

fn read_indexed_file(row: &rusqlite::Row<'_>) -> rusqlite::Result<(String, IndexedFile)> {
    let lang: String = row.get(4)?;
    Ok((
        row.get(0)?,
        IndexedFile {
            hash: row.get(1)?,
            size: row.get(2)?,
            mtime: row.get(3)?,
            parser_outdated: row.get::<_, i64>(5)? < parser_revision(&lang),
        },
    ))
}

/// Incrementally (re)index the project's code files from the inventory.
pub fn index_project(c: &mut Connection, p: &Project) -> Result<Stats> {
    index_project_with(c, p, None)
}

/// [`index_project`], told which files the inventory pass of this run changed (a big tree with a
/// walk record). It then reads only those, when it is known to have taken every earlier change
/// (see `walkcache::filegen`) and owes no backfill, re-score or fill; otherwise it reads all.
pub fn index_project_with(c: &mut Connection, p: &Project, delta: Option<&crate::inventory::Delta>) -> Result<Stats> {
    for attempt in 0..3 {
        if let Some(stats) = try_index_project(c, p, if attempt == 0 { delta } else { None })? {
            return Ok(stats);
        }
    }
    anyhow::bail!("project changed repeatedly while preparing its code index")
}

fn try_index_project(c: &mut Connection, p: &Project, delta: Option<&crate::inventory::Delta>) -> Result<Option<Stats>> {
    // A caller can run inventory or another index for this project while we parse.
    // Once we can write, check that the plan still describes this project's rows.
    let generation = db::project_generation(c, p.id);
    let t0 = std::time::Instant::now();
    let mut st = Stats::default();
    // The file generation this run takes (trees with a walk record only).
    let filegen: Option<i64> = c.query_row("SELECT v FROM meta WHERE k = 'files:' || ?1", [p.id], |r| r.get(0)).ok();
    let mut only: Option<&Vec<String>> = delta
        .filter(|d| {
            let taken: Option<i64> = c.query_row("SELECT v FROM meta WHERE k = 'tsfiles:' || ?1", [p.id], |r| r.get(0)).ok();
            taken == Some(d.filegen)
                && filegen == Some(d.filegen + i64::from(!d.paths.is_empty()))
                && !db::reindex_pending(c, p.id)
                && !db::rescore_pending(c, p.id)
                && outbox::state(c, p.id).is_none_or(|s| s.1 != "filling")
                && c.query_row("SELECT 1 FROM swift_unit WHERE project_id = ?1 LIMIT 1", [p.id], |_| Ok(())).is_err()
        })
        .map(|d| &d.paths);
    let too_deep = too_deep_files(c, p.id)?;
    // A skipped file has no ts_file row to trigger the parser revision check.
    if only.is_some() && too_deep.iter().any(|(path, stamp)| !stamp.starts_with(&too_deep_revision(path))) {
        only = None;
    }
    if only.is_some() {
        let mut q = c.prepare_cached("SELECT 1 FROM ts_file WHERE project_id = ?1 AND lang = ?2 AND parser_revision < ?3")?;
        for &(lang, revision) in PARSER_REVISIONS {
            if q.exists(params![p.id, lang, revision])? {
                only = None;
                break;
            }
        }
    }
    // Inventory code files (tier 3) with a known grammar. Swift files the index store covers are skipped.
    let files: Vec<(String, i64, i64)> = if let Some(paths) = only {
        let mut q = c.prepare_cached(
            "SELECT f.path, COALESCE(f.size,0), COALESCE(f.mtime,0) FROM node f WHERE f.project_id = ?1 AND f.path = ?2 AND f.kind = 'file' AND f.tier >= 2",
        )?;
        let mut v = vec![];
        for path in paths {
            v.extend(q.query_map(params![p.id, path], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.flatten());
        }
        v.into_iter().filter(|(path, size, _): &(String, i64, i64)| is_indexable(path, *size as u64)).collect()
    } else {
        let mut q = c.prepare(
            "SELECT f.path, COALESCE(f.size,0), COALESCE(f.mtime,0) FROM node f WHERE f.project_id = ?1 AND f.kind = 'file' AND f.tier >= 2
             AND NOT (f.lang = 'swift' AND EXISTS (SELECT 1 FROM swift_rec r WHERE r.path = f.path))",
        )?;
        q.query_map([p.id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .flatten()
            .filter(|(path, size, _): &(String, i64, i64)| is_indexable(path, *size as u64))
            .collect()
    };
    // Path order, not the directory listing's: new definitions get ids in that order, and ids
    // break ties between same-score candidates, so the answer is the same on every filesystem.
    let mut files = files;
    files.sort();
    let old: HashMap<String, IndexedFile> = if let Some(paths) = only {
        let mut q =
            c.prepare_cached("SELECT path, hash, size, mtime, lang, parser_revision FROM ts_file WHERE project_id = ?1 AND path = ?2")?;
        let mut m = HashMap::new();
        for path in paths {
            m.extend(q.query_map(params![p.id, path], read_indexed_file)?.flatten());
        }
        m
    } else {
        let mut q = c.prepare("SELECT path, hash, size, mtime, lang, parser_revision FROM ts_file WHERE project_id = ?1")?;
        q.query_map([p.id], read_indexed_file)?.flatten().collect()
    };
    st.files = files.len();
    let now: HashSet<&str> = files.iter().map(|f| f.0.as_str()).collect();
    let removed: Vec<String> = old.keys().filter(|k| !now.contains(k.as_str())).cloned().collect();
    // A body backfill (or a requested rebuild) reads every file once; unchanged ones only have
    // their symbols' body text written again, so their ids and handles stay.
    // A derived search index's fill (see `outbox`) reads every file once too, and writes every
    // symbol's rows to its log. Only a fill the inventory pass of this run started counts.
    let fill = outbox::state(c, p.id).is_some_and(|s| s.1 == "filling");
    let reindex = db::reindex_pending(c, p.id) || fill;
    // Files an upgrade asked to parse again: when they are most of the project, the
    // rewrite leaves many full-text segments behind, merged once at the end.
    let forced = old.values().filter(|o| o.hash.is_empty() || o.parser_outdated).count();
    let todo: Vec<&(String, i64, i64)> = files
        .iter()
        .filter(|(path, size, mtime)| {
            reindex
                || match old.get(path) {
                    Some(o) => o.parser_outdated || o.size != *size || o.mtime != *mtime,
                    None => too_deep.get(path).is_none_or(|stamp| *stamp != too_deep_stamp(path, *size, *mtime)),
                }
        })
        .collect();
    let todo_paths: HashSet<&str> = todo.iter().map(|f| f.0.as_str()).collect();
    let left = |path: &String| !now.contains(path.as_str()) && only.is_none_or(|paths| paths.contains(path));
    // Files that stay too deep to read, of which a partial run does not list all.
    let unread_c = too_deep.keys().any(|path| crate::ccalls::applies(path) && !todo_paths.contains(path.as_str()) && !left(path));
    // Keep one batch in memory and stage the rest in an anonymous file. Every
    // source read and parse happens before we take the store's write lock.
    const PARSE_BATCH: usize = 256;
    let mut failed = 0;
    let mut parse = |chunk: &[&(String, i64, i64)]| -> Vec<Work> {
        chunk
            .par_iter()
            .map(|(path, size, mtime)| -> Result<Work> {
                let l = lang::for_path(path).context("missing grammar for code file")?;
                let bytes = std::fs::read(p.root.join(path)).with_context(|| format!("cannot read {path}"))?;
                let hash = content_hash(&bytes);
                let same = old.get(path).is_some_and(|o| !o.parser_outdated && o.hash == hash);
                if same && !reindex {
                    return Ok(Work::Touch(path.clone(), *size, *mtime));
                }
                let parsed = extract(l, &bytes);
                if parsed.too_deep {
                    return Ok(Work::TooDeep(path.clone(), *size, *mtime));
                }
                let texts = parsed.defs.iter().map(|d| body_text(&bytes, d)).collect();
                let words = file_words(&bytes);
                if same {
                    return Ok(Work::Body { path: path.clone(), size: *size, mtime: *mtime, texts, words });
                }
                Ok(Work::Parse { path: path.clone(), hash, size: *size, mtime: *mtime, parsed, texts, words })
            })
            .collect::<Vec<_>>()
            .into_iter()
            .filter_map(|result| {
                result
                    .inspect_err(|err| {
                        eprintln!("fox: {err:#}");
                        failed += 1;
                    })
                    .ok()
            })
            .collect()
    };
    let full = old.is_empty() && only.is_none();
    let batches = todo.len().div_ceil(PARSE_BATCH);
    let mut chunks = todo.chunks(PARSE_BATCH);
    let mut first = chunks.next().map_or_else(Vec::new, &mut parse);
    let mut spill = if batches > 1 {
        let dir = c.path().and_then(|path| std::path::Path::new(path).parent()).filter(|dir| !dir.as_os_str().is_empty());
        let file = match dir {
            Some(dir) => tempfile::tempfile_in(dir),
            None => tempfile::tempfile(),
        }
        .context("create temporary code index")?;
        Some(BufWriter::new(file))
    } else {
        None
    };
    let mut work_count = first.len();
    let mut replaced = Vec::new();
    let c_before = crate::ccalls::stored_files(c, p.id)?;
    let mut c_files = c_before.clone();
    for path in &removed {
        c_files.remove(path);
    }
    let mut record = |work: &[Work]| {
        for w in work {
            if let Work::Parse { path, hash, .. } = w {
                if old.contains_key(path) {
                    replaced.push(path.clone());
                }
                if crate::ccalls::applies(path) {
                    c_files.insert(path.clone(), hash.clone());
                }
            } else if let Work::TooDeep(path, ..) = w {
                if old.contains_key(path) {
                    replaced.push(path.clone());
                }
                c_files.remove(path);
            }
        }
    };
    record(&first);
    if let Some(spill) = &mut spill {
        for chunk in chunks {
            let work = parse(chunk);
            record(&work);
            work_count += work.len();
            serde_json::to_writer(&mut *spill, &work)?;
            spill.write_all(b"\n")?;
        }
    }
    if failed > 0 && work_count == 0 {
        let unchanged = if only.is_some() {
            let indexed: i64 = c.query_row("SELECT COUNT(*) FROM ts_file WHERE project_id = ?1", [p.id], |r| r.get(0))?;
            indexed as usize > old.len()
        } else {
            st.files > failed
        };
        anyhow::ensure!(unchanged, "could not read any code files");
    }
    let mut spill = spill
        .map(|writer| -> Result<_> {
            let mut file = writer.into_inner()?;
            file.rewind()?;
            Ok(BufReader::new(file))
        })
        .transpose()?;
    trace("ts parse", t0);
    // A store upgraded past the ambiguity column re-scores every reference once.
    let rescore = db::rescore_pending(c, p.id);
    let evidence = if c_files.is_empty() {
        None
    } else if unread_c || files.iter().any(|(path, ..)| crate::ccalls::applies(path) && !c_files.contains_key(path)) {
        // A new translation unit that we could not read may contain another definition.
        Some(crate::ccalls::Evidence::unavailable())
    } else {
        let others = work_count > 0 || !removed.is_empty() || rescore || reindex;
        crate::ccalls::Evidence::after(c, p.id, &p.root, &c_before, c_files, others)
    };
    trace("ts c calls", t0);
    let bulk = work_count > 5000 && (old.is_empty() || replaced.len() > old.len() / 2);
    let tx = db::write_tx(c)?;
    if db::project_generation(&tx, p.id) != generation
        || outbox::state(&tx, p.id).is_some_and(|s| s.1 == "filling") != fill
        || (db::reindex_pending(&tx, p.id) || fill) != reindex
        || db::rescore_pending(&tx, p.id) != rescore
    {
        return Ok(None);
    }
    let sink = Sink::open(&tx);
    let mut emitted: HashSet<i64> = HashSet::new();
    if bulk {
        tx.execute_batch("DROP INDEX IF EXISTS ts_ref_name; DROP INDEX IF EXISTS ts_ref_rtype;")?;
        if !old.is_empty() {
            let paths: Vec<_> = replaced.iter().map(String::as_str).collect();
            drop_files_bulk(&tx, &sink, p.id, &paths)?;
        }
    }
    // Scope for incremental resolution: changed paths, and names defined there before or after.
    let mut sc_paths: HashSet<String> = HashSet::new();
    let mut sc_names: HashSet<String> = HashSet::new();
    // A full or bulk run resolves every reference and never reads these sets; skipping them
    // also avoids holding every indexed symbol name on a cold kernel-sized tree.
    let scoped = !full && !bulk;
    let old_names = |path: &str, out: &mut HashSet<String>| -> Result<()> {
        let mut q =
            tx.prepare_cached("SELECT name FROM node WHERE project_id = ?1 AND path = ?2 AND kind = 'symbol' AND source = 'treesitter'")?;
        out.extend(q.query_map(params![p.id, path], |r| r.get::<_, String>(0))?.flatten());
        Ok(())
    };
    let mut cchange = CChange::default();
    let is_c = |path: &str| lang::for_path(path).is_some_and(|l| l.family == "c") || is_header(path);
    let is_py = |path: &str| lang::for_path(path).is_some_and(|l| l.family == "python");
    for path in &removed {
        if scoped {
            old_names(path, &mut sc_names)?;
            sc_paths.insert(path.clone());
        }
        if !full && !bulk && is_py(path) {
            py_old_classes(&tx, p.id, path, &mut cchange)?;
        }
        if !full && !bulk && is_c(path) {
            cchange.add(&c_type_rows_stored(&tx, p.id, path)?, &HashSet::new());
        }
        let dropped = drop_file(&tx, &sink, p.id, path)?;
        if scoped {
            sc_names.extend(dropped);
        }
        tx.execute("DELETE FROM ts_file WHERE project_id = ?1 AND path = ?2", params![p.id, path])?;
        st.removed += 1;
    }
    for path in too_deep.keys().filter(|path| todo_paths.contains(path.as_str()) || left(path)) {
        tx.execute("DELETE FROM meta WHERE k = ?1", [too_deep_key(p.id, path)])?;
    }
    // Each file's word row, written after the loop in rowid order (see `store_words`).
    let mut words_rows: Vec<(String, String)> = Vec::new();
    let mut laps = Laps::new();
    let mut buffer = Vec::new();
    for batch in 0..batches {
        let work = if batch == 0 {
            std::mem::take(&mut first)
        } else {
            buffer.clear();
            anyhow::ensure!(spill.as_mut().unwrap().read_until(b'\n', &mut buffer)? > 0, "missing staged index batch");
            serde_json::from_slice(&buffer)?
        };
        for w in work {
            match w {
                Work::TooDeep(path, size, mtime) => {
                    tx.execute(
                        "INSERT OR REPLACE INTO meta(k, v) VALUES (?1, ?2)",
                        params![too_deep_key(p.id, &path), too_deep_stamp(&path, size, mtime)],
                    )?;
                    if old.contains_key(&path) {
                        if !full && !bulk && is_py(&path) {
                            py_old_classes(&tx, p.id, &path, &mut cchange)?;
                        }
                        if !full && !bulk && is_c(&path) {
                            cchange.add(&c_type_rows_stored(&tx, p.id, &path)?, &HashSet::new());
                        }
                        if !bulk {
                            let dropped = drop_file(&tx, &sink, p.id, &path)?;
                            if scoped {
                                sc_paths.insert(path.clone());
                                sc_names.extend(dropped);
                            }
                        }
                        tx.execute("DELETE FROM ts_file WHERE project_id = ?1 AND path = ?2", params![p.id, &path])?;
                        st.removed += 1;
                    }
                }
                Work::Touch(path, size, mtime) => {
                    tx.execute(
                        "UPDATE ts_file SET size = ?3, mtime = ?4 WHERE project_id = ?1 AND path = ?2",
                        params![p.id, path, size, mtime],
                    )?;
                    st.unchanged += 1;
                }
                Work::Body { path, size, mtime, texts, words } => {
                    tx.execute(
                        "UPDATE ts_file SET size = ?3, mtime = ?4 WHERE project_id = ?1 AND path = ?2",
                        params![p.id, path, size, mtime],
                    )?;
                    store_bodies(&tx, &sink, p.id, &path, &texts, fill.then_some(&mut emitted))?;
                    words_rows.push((path, words));
                    st.unchanged += 1;
                }
                Work::Parse { path, hash, size, mtime, parsed, texts, words } => {
                    let lang = lang::for_path(&path).context("missing grammar for staged file")?.name;
                    if !full && !bulk && is_py(&path) {
                        py_old_classes(&tx, p.id, &path, &mut cchange)?;
                    }
                    if old.contains_key(&path) && !bulk {
                        if scoped {
                            old_names(&path, &mut sc_names)?;
                        }
                        if !full && !bulk && is_c(&path) {
                            cchange.add(&c_type_rows_stored(&tx, p.id, &path)?, &c_type_rows(&parsed, is_cpp_path(&path)));
                        }
                        let dropped = drop_file(&tx, &sink, p.id, &path)?;
                        if scoped {
                            sc_names.extend(dropped);
                        }
                    } else if !full && !bulk && is_c(&path) {
                        cchange.add(&HashSet::new(), &c_type_rows(&parsed, is_cpp_path(&path)));
                    }
                    if scoped {
                        sc_names.extend(parsed.defs.iter().map(|d| d.name.clone()));
                        sc_paths.insert(path.clone());
                    }
                    laps.lap(7);
                    store_file(&tx, &sink, p.id, &path, lang, &parsed, &texts, fill.then_some(&mut emitted), &mut laps)?;
                    tx.execute(
                        "INSERT OR REPLACE INTO ts_file(project_id, path, lang, hash, size, mtime, py_writes, rust_traits, parser_revision,
                             js_exports)
                     VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
                        params![
                            p.id,
                            path,
                            lang,
                            hash,
                            size,
                            mtime,
                            py_writes(&parsed, &path),
                            parsed.rust_traits.as_ref().map(serde_json::to_string).transpose()?,
                            parser_revision(lang),
                            parsed.js_exports.as_ref().map(serde_json::to_string).transpose()?
                        ],
                    )?;
                    words_rows.push((path, words));
                    st.parsed += 1;
                    st.symbols += parsed.defs.len();
                    st.refs += parsed.refs.len();
                }
            }
        }
    }
    laps.lap(7);
    words_rows.sort_by_cached_key(|(path, _)| word_rowid(p.id, path));
    for (path, words) in &words_rows {
        store_words(&tx, p.id, path, words)?;
    }
    drop(words_rows);
    laps.lap(8);
    laps.print();
    if bulk {
        tx.execute_batch(
            "CREATE INDEX IF NOT EXISTS ts_ref_name ON ts_ref(project_id, name);
             CREATE INDEX IF NOT EXISTS ts_ref_rtype ON ts_ref(project_id, rtype) WHERE rtype IS NOT NULL;",
        )?;
    }
    trace("ts parse+store", t0);
    let mut call_proofs_changed = false;
    if st.parsed > 0 || st.removed > 0 || rescore || evidence.is_some() {
        let proofs = evidence.map(|evidence| evidence.store(&tx, p.id)).transpose()?;
        let r = resolve_with_proofs(&tx, p.id, (!full && !rescore && !bulk).then_some((&sc_paths, &sc_names)), &cchange, proofs.as_ref())?;
        (st.rescored, st.resolved) = (r.rescored, r.resolved);
        call_proofs_changed = r.call_proofs_changed;
    }
    if rescore {
        db::rescore_done(&tx, p.id)?;
    }
    if fill {
        fill_rest(&tx, &sink, p.id, &emitted)?;
        outbox::fill_done(&tx, p.id)?;
    }
    if reindex && failed == 0 {
        db::reindex_done(&tx, p.id)?;
    }
    if failed > 0 {
        // A file whose metadata is already in the inventory must still be retried.
        tx.execute("DELETE FROM meta WHERE k = 'tsfiles:' || ?1", [p.id])?;
    } else if let Some(fg) = filegen {
        // Every file change up to this generation is taken (see `index_project_with`).
        tx.execute("INSERT OR REPLACE INTO meta(k, v) VALUES ('tsfiles:' || ?1, ?2)", params![p.id, fg])?;
    }
    if only.is_some() {
        st.files = tx.query_row("SELECT COUNT(*) FROM ts_file WHERE project_id = ?1", [p.id], |r| r.get::<_, i64>(0))? as usize;
    }
    trace("ts resolve", t0);
    let changed = st.parsed > 0 || st.removed > 0 || rescore || reindex || call_proofs_changed;
    if changed {
        db::bump_project(&tx, p.id)?;
    }
    tx.commit()?;
    if changed {
        db::optimize(c, full);
        trace("ts optimize", t0);
    }
    if forced >= 200 && forced * 2 >= st.files {
        let _ = db::fts_optimize(c);
        trace("ts fts optimize after an upgrade", t0);
    }
    if changed {
        db::checkpoint_index(c);
    }
    st.ms = t0.elapsed().as_millis();
    Ok(Some(st))
}

/// Print `what` and the time since `t0` to stderr under `FOXDB_TRACE`.
pub fn trace(what: &str, t0: std::time::Instant) {
    if std::env::var_os("FOXDB_TRACE").is_some() {
        eprintln!("{what} {:?}", t0.elapsed());
    }
}

/// Per-row time spent in each step of the store loop, summed over a run and printed once under
/// `FOXDB_TRACE`. Off, it reads no clock.
pub(crate) struct Laps {
    on: Option<std::time::Instant>,
    total: [std::time::Duration; LAPS.len()],
}

const LAPS: [&str; 9] = [
    "meta build",
    "node insert",
    "fts_node insert",
    "fts_trigram insert",
    "fts_body insert",
    "sink puts",
    "ts_ref insert",
    "per-file other",
    "words",
];

impl Laps {
    pub(crate) fn new() -> Self {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let on = *ON.get_or_init(|| std::env::var_os("FOXDB_TRACE").is_some());
        Laps { on: on.then(std::time::Instant::now), total: Default::default() }
    }

    /// Charge the time since the previous lap to step `i`.
    fn lap(&mut self, i: usize) {
        if let Some(t) = self.on.as_mut() {
            let now = std::time::Instant::now();
            self.total[i] += now - *t;
            *t = now;
        }
    }

    fn print(&self) {
        if self.on.is_some() {
            for (name, d) in LAPS.iter().zip(&self.total) {
                eprintln!("total: store {name} {d:?}");
            }
        }
    }
}

/// Drop a file's symbols and references. Returns the names of references elsewhere that store a
/// function in one of its members (`ts_ref.slot`): they must be scored again.
fn drop_file(tx: &Connection, sink: &Sink, pid: i64, path: &str) -> Result<Vec<String>> {
    let sel = "SELECT id FROM node WHERE project_id = ?1 AND path = ?2 AND kind = 'symbol' AND source = 'treesitter'";
    let mut q = tx.prepare_cached(&format!(
        "SELECT name FROM ts_ref INDEXED BY ts_ref_slot WHERE slot != 0 AND slot IN ({sel}) AND path != ?2
         UNION SELECT name FROM ts_ref INDEXED BY ts_ref_slot WHERE slot != 0 AND slot IN ({}) AND path != ?2",
        sel.replacen("SELECT id", "SELECT -id", 1)
    ))?;
    let slotted: Vec<String> = q.query_map(params![pid, path], |r| r.get(0))?.flatten().collect();
    for t in [TBL_NODE, TBL_TRI, TBL_BODY] {
        sink.del_where(tx, pid, t, sel, &[&pid, &path])?;
    }
    // Prepared once per run: a re-parse of most of a big tree calls this for every file.
    for sql in [
        format!("DELETE FROM edge WHERE src IN ({sel})"),
        format!("DELETE FROM edge WHERE dst IN ({sel})"),
        format!("DELETE FROM fts_node WHERE rowid IN ({sel})"),
        format!("DELETE FROM fts_trigram WHERE rowid IN ({sel})"),
        format!("DELETE FROM fts_body WHERE rowid IN ({sel})"),
        format!("UPDATE ts_ref SET dst = 0 WHERE dst != 0 AND dst IN ({sel})"),
        "DELETE FROM node WHERE project_id = ?1 AND path = ?2 AND kind = 'symbol' AND source = 'treesitter'".to_string(),
        "DELETE FROM ts_ref WHERE project_id = ?1 AND path = ?2".to_string(),
    ] {
        tx.prepare_cached(&sql)?.execute(params![pid, path])?;
    }
    tx.prepare_cached("DELETE FROM fts_word WHERE rowid = ?1")?.execute([word_rowid(pid, path)])?;
    Ok(slotted)
}

/// [`drop_file`] for many files at once, one statement per table over a temporary list of their
/// symbols. References into them are not looked up: the caller resolves everything again.
fn drop_files_bulk(tx: &Connection, sink: &Sink, pid: i64, paths: &[&str]) -> Result<()> {
    tx.execute_batch(
        "DROP TABLE IF EXISTS temp.gone_path; DROP TABLE IF EXISTS temp.gone;
         CREATE TEMP TABLE gone_path(path TEXT PRIMARY KEY) WITHOUT ROWID;
         CREATE TEMP TABLE gone(id INTEGER PRIMARY KEY);",
    )?;
    {
        let mut ins = tx.prepare("INSERT OR IGNORE INTO temp.gone_path(path) VALUES (?1)")?;
        for path in paths {
            ins.execute([path])?;
        }
    }
    tx.execute(
        "INSERT INTO temp.gone(id) SELECT id FROM node WHERE project_id = ?1 AND kind = 'symbol' AND source = 'treesitter'
           AND path IN temp.gone_path",
        [pid],
    )?;
    let sel = "SELECT id FROM temp.gone WHERE ?1 = ?1";
    for t in [TBL_NODE, TBL_TRI, TBL_BODY] {
        sink.del_where(tx, pid, t, sel, &[&pid])?;
    }
    tx.execute_batch(
        "DELETE FROM edge WHERE src IN temp.gone;
         DELETE FROM edge WHERE dst IN temp.gone;
         DELETE FROM fts_node WHERE rowid IN temp.gone;
         DELETE FROM fts_trigram WHERE rowid IN temp.gone;
         DELETE FROM fts_body WHERE rowid IN temp.gone;
         UPDATE ts_ref SET dst = 0 WHERE dst != 0 AND dst IN temp.gone;
         DELETE FROM node WHERE id IN temp.gone;",
    )?;
    tx.execute("DELETE FROM ts_ref WHERE project_id = ?1 AND path IN temp.gone_path", [pid])?;
    let mut w = tx.prepare_cached("DELETE FROM fts_word WHERE rowid = ?1")?;
    for path in paths {
        w.execute([word_rowid(pid, path)])?;
    }
    tx.execute_batch("DROP TABLE temp.gone_path; DROP TABLE temp.gone;")?;
    Ok(())
}

/// The `fts_word` rowid of a file: a fixed 63-bit FNV-1a hash of project and path, so a row is
/// found again without a lookup table (and never depends on the Rust version).
pub fn word_rowid(pid: i64, path: &str) -> i64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in pid.to_le_bytes().iter().chain(path.as_bytes()) {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    ((h >> 1) as i64).max(1)
}

/// A word as `fts_word` holds it: each capital becomes `~` and its lower case, so the
/// case-folding tokenizer still tells `State` from `state` (as `rg -w` does).
pub fn case_word(w: &str) -> String {
    let mut out = String::with_capacity(w.len() + 2);
    for ch in w.chars() {
        if ch.is_uppercase() {
            out.push('~');
            out.extend(ch.to_lowercase());
        } else {
            out.push(ch);
        }
    }
    out
}

pub(crate) fn flag_word(flag: &str) -> String {
    format!("~~{}", case_word(flag).replace('-', "~~"))
}

/// Every identifier of a file, once each, in first-seen order (comments and strings included,
/// as `rg -w` sees them), each through [`case_word`].
pub fn file_words(src: &[u8]) -> String {
    let text = String::from_utf8_lossy(src);
    let mut seen: HashSet<&str> = HashSet::new();
    let mut out = String::new();
    for w in text.split(|c: char| !(c.is_alphanumeric() || c == '_')) {
        if w.is_empty() || w.len() > 100 || w.starts_with(|c: char| c.is_ascii_digit()) || !seen.insert(w) {
            continue;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(&case_word(w));
    }
    seen.clear();
    for flag in crate::memcheck::flags_in(&text).filter(|flag| flag.len() <= 100 && seen.insert(flag)) {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(&flag_word(flag));
    }
    out
}

/// Write a file's `fts_word` row. A run writes its rows in ascending rowid order: FTS5 flushes
/// its pending terms to a new segment whenever a rowid is below the previous one, and these
/// rowids are path hashes, so file order flushed about every other row and a cold index of a
/// large tree went quadratic.
fn store_words(tx: &Connection, pid: i64, path: &str, words: &str) -> Result<()> {
    let id = word_rowid(pid, path);
    tx.execute("DELETE FROM fts_word WHERE rowid = ?1", [id])?;
    tx.execute("INSERT INTO fts_word(rowid, project_id, path, words) VALUES (?1,?2,?3,?4)", params![id, pid, path, words])?;
    Ok(())
}

/// Write the body-arm rows of an unchanged file's symbols again, found by their stable keys.
/// In a fill (`emitted` given) the rows only go to the derived index's log, all three of them:
/// SQLite's own full-text rows are already current.
fn store_bodies(
    tx: &Connection,
    sink: &Sink,
    pid: i64,
    path: &str,
    texts: &[String],
    mut emitted: Option<&mut HashSet<i64>>,
) -> Result<()> {
    let mut get =
        tx.prepare_cached("SELECT id, name, COALESCE(json_extract(meta, '$.parent') || '.' || name, name) FROM node WHERE key = ?1")?;
    let mut del = tx.prepare_cached("DELETE FROM fts_body WHERE rowid = ?1")?;
    let mut ins = tx.prepare_cached("INSERT INTO fts_body(rowid, name, sig, path, body) VALUES (?1,?2,?3,?4,?5)")?;
    for (i, text) in texts.iter().enumerate() {
        let row: Option<(i64, String, String)> =
            get.query_row([format!("t:{pid}:{path}#{i}")], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).ok();
        let Some((id, name, q)) = row else { continue };
        let split = crate::inventory::split_ident(&name);
        if let Some(e) = emitted.as_deref_mut() {
            sink.put(tx, pid, TBL_NODE, id, &[&split, &q, path, ""])?;
            sink.put(tx, pid, TBL_TRI, id, &[path, &name])?;
            sink.put(tx, pid, TBL_BODY, id, &[&split, &q, path, text])?;
            e.insert(id);
            continue;
        }
        del.execute([id])?;
        ins.execute(params![id, split, q, path, text])?;
        sink.put(tx, pid, TBL_BODY, id, &[&split, &q, path, text])?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn store_file(
    tx: &Connection,
    sink: &Sink,
    pid: i64,
    path: &str,
    lang: &str,
    p: &Parsed,
    texts: &[String],
    mut emitted: Option<&mut HashSet<i64>>,
    laps: &mut Laps,
) -> Result<()> {
    let mut ins = tx.prepare_cached(
        "INSERT INTO node(project_id, kind, key, name, path, line, end_line, sig, lang, tier, source, meta, updated_at)
         VALUES (?1,'symbol',?2,?3,?4,?5,?6,?3,?7,3,'treesitter',?8,?9)",
    )?;
    let mut fts = tx.prepare_cached("INSERT INTO fts_node(rowid, name, sig, path, body) VALUES (?1,?2,?3,?4,'')")?;
    let mut tri = tx.prepare_cached("INSERT INTO fts_trigram(rowid, path, name) VALUES (?1,?2,?3)")?;
    let mut body = tx.prepare_cached("INSERT INTO fts_body(rowid, name, sig, path, body) VALUES (?1,?2,?3,?4,?5)")?;
    let now = crate::db::now();
    let mut ids: Vec<i64> = Vec::with_capacity(p.defs.len());
    laps.lap(0);
    for (i, d) in p.defs.iter().enumerate() {
        let parent = p.container_of(i);
        let pid_ref = d.container.map(|c| ids[c]);
        let mut meta = serde_json::json!({"k": d.kind, "parent": parent, "pid": pid_ref, "ts": 1, "h": d.mark});
        if lang == "rust" && (d.kind == "method" || is_type_kind(&d.kind)) {
            meta["rs_start"] = d.start.into();
        }
        if d.decl {
            meta["d"] = 1.into();
        }
        if d.stat {
            meta["s"] = 1.into();
        }
        if d.field_fn {
            meta["f"] = 1.into();
        }
        if let Some(t) = &d.ty {
            meta["t"] = t.as_str().into();
        }
        if let Some(n) = d.td {
            meta["td"] = n.into();
        }
        if let Some(n) = d.tk {
            meta["tk"] = n.into();
        }
        if d.proto {
            meta["b"] = 1.into();
        }
        if d.virt {
            meta["v"] = 1.into();
        }
        if d.dyn_bases {
            meta["db"] = 1.into();
        }
        if let Some(s) = &d.supers {
            meta["sup"] = s.as_str().into();
        }
        if let Some((least, most)) = d.arity {
            meta["ar"] = format!("{least}-{}", most.map_or(String::new(), |m| m.to_string())).into();
        }
        if d.py_def {
            meta["py"] = 1.into();
        }
        if matches!(d.kind.as_str(), "class" | "struct" | "union")
            && let Some(q) = p.outside_name(i)
        {
            meta["cq"] = q.into();
        }
        // C: a member of a struct or union tag (not of an anonymous struct named by a typedef).
        if (d.kind == FIELD || d.field_fn)
            && let Some(c) = d.container
            && matches!(p.defs[c].kind.as_str(), "struct" | "class")
        {
            meta["ps"] = 1.into();
        }
        let key = format!("t:{pid}:{path}#{i}");
        let meta = meta.to_string();
        laps.lap(0);
        ins.execute(params![pid, key, d.name, path, d.line, d.end_line, lang, meta, now])?;
        let id = tx.last_insert_rowid();
        ids.push(id);
        laps.lap(1);
        let q = match &parent {
            Some(pn) => format!("{pn}.{}", d.name),
            None => d.name.clone(),
        };
        let split = crate::inventory::split_ident(&d.name);
        let text = texts.get(i).map(String::as_str).unwrap_or("");
        laps.lap(0);
        fts.execute(params![id, split, q, path])?;
        laps.lap(2);
        tri.execute(params![id, path, d.name])?;
        laps.lap(3);
        body.execute(params![id, split, q, path, text])?;
        laps.lap(4);
        if sink.on(pid) {
            sink.put(tx, pid, TBL_NODE, id, &[&split, &q, path, ""])?;
            sink.put(tx, pid, TBL_TRI, id, &[path, &d.name])?;
            sink.put(tx, pid, TBL_BODY, id, &[&split, &q, path, text])?;
            if let Some(e) = emitted.as_deref_mut() {
                e.insert(id);
            }
            laps.lap(5);
        }
    }
    let mut r = tx.prepare_cached(
        "INSERT INTO ts_ref(project_id, path, src, name, line, kind, recv, dst, via, rtype) VALUES (?1,?2,?3,?4,?5,?6,?7,0,?8,?9)",
    )?;
    for x in &p.refs {
        let src = x.caller.map(|i| ids[i]).unwrap_or(0);
        // `recv` 2: through a receiver that is a parameter or local; 3: through a Rust path.
        let recv = if x.recv_local {
            2
        } else if x.qual {
            3
        } else {
            x.recv as i64
        };
        r.execute(params![pid, path, src, x.name, x.line, x.kind, recv, x.via, x.rtype])?;
    }
    laps.lap(6);
    Ok(())
}

/// The rest of a fill: every symbol, session and note of project `pid` whose rows this run did
/// not write to the log, rebuilt from `node` the way their importers write them. A tree-sitter
/// symbol whose file could not be read again gets its names without body text.
fn fill_rest(tx: &Connection, sink: &Sink, pid: i64, emitted: &HashSet<i64>) -> Result<()> {
    let mut q = tx.prepare(
        "SELECT id, kind, source, name, COALESCE(path, ''), COALESCE(sig, ''), json_extract(meta, '$.parent'), meta
         FROM node WHERE project_id = ?1 AND kind IN ('symbol', 'session')",
    )?;
    type Row = (i64, String, String, String, String, String, Option<String>, Option<String>);
    let rows: Vec<Row> = q
        .query_map([pid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?)))?
        .flatten()
        .collect();
    for (id, kind, source, name, path, sig, parent, meta) in rows {
        if emitted.contains(&id) {
            continue;
        }
        let split = crate::inventory::split_ident(&name);
        let meta: serde_json::Value = meta.and_then(|m| serde_json::from_str(&m).ok()).unwrap_or_default();
        match (kind.as_str(), source.as_str()) {
            ("symbol", "indexstore") => {
                // As `swiftimport` writes them: the declaration as signature, no body text.
                let ident = parent.as_ref().map(|pn| format!("{pn}.{name}")).unwrap_or_else(|| name.clone());
                sink.put(tx, pid, TBL_NODE, id, &[&split, &sig, &path, ""])?;
                sink.put(tx, pid, TBL_BODY, id, &[&split, &sig, &path, ""])?;
                sink.put(tx, pid, TBL_TRI, id, &[&path, &ident])?;
            }
            ("symbol", _) => {
                let q = parent.as_ref().map(|pn| format!("{pn}.{name}")).unwrap_or_else(|| name.clone());
                sink.put(tx, pid, TBL_NODE, id, &[&split, &q, &path, ""])?;
                sink.put(tx, pid, TBL_TRI, id, &[&path, &name])?;
                sink.put(tx, pid, TBL_BODY, id, &[&split, &q, &path, ""])?;
            }
            ("session", _) => {
                let title = if name == "(no prompt)" { "" } else { name.as_str() };
                let body = crate::sessions::fts_body(title, &meta);
                sink.put(tx, pid, TBL_NODE, id, &[&name, meta["harness"].as_str().unwrap_or(""), &path, &body])?;
                sink.put(tx, pid, TBL_TRI, id, &[&path, &name])?;
            }
            _ => {}
        }
    }
    Ok(())
}

/// A candidate definition, with what scoring needs precomputed.
#[derive(Clone)]
struct Cand {
    id: i64,
    path: String,
    kind: String,
    /// Enclosing definition's id (0 at top level).
    pid: i64,
    /// Last segment of the container name.
    parent: String,
    family: &'static str,
    /// Declared inside a function body: visible only in its own file.
    local: bool,
    /// A C/C++ prototype (no body).
    decl: bool,
    /// C/C++ `static` outside a header: visible only in its own file.
    file_local: bool,
    /// See [`Def::field_fn`].
    field_fn: bool,
    /// See [`Def::proto`].
    proto: bool,
    /// The whole container name (`ns.Engine`).
    parent_full: String,
    /// See [`Def::virt`].
    virt: bool,
    /// C++: a class's name from outside, past inline namespaces (`meta.cq`).
    outside: Option<String>,
    py_def: bool,
    /// See [`Def::arity`].
    arity: Option<crate::statictype::Arity>,
}

/// One reference row to score.
struct RefRow {
    rowid: i64,
    path: String,
    src: i64,
    name: String,
    kind: String,
    dst: i64,
    recv: bool,
    /// Through a receiver that is a parameter or local.
    recv_local: bool,
    /// See [`Ref::qual`].
    qual: bool,
    amb: i64,
    /// Container of the calling definition (-1 when unknown).
    caller_parent: i64,
    /// Last segment of the calling definition's container name (Rust: its impl's type).
    caller_type: String,
    /// The calling definition and the definitions enclosing it, innermost first.
    enclosing: Vec<i64>,
    /// The supertypes the types around the call name (see [`crate::statictype`]).
    supers: Vec<String>,
    /// Last name of the receiver (`Evaluator` in `pl.Evaluator.Preempt()`).
    via: Option<String>,
    line: i64,
    /// See [`Ref::rtype`].
    rtype: Option<String>,
    /// The member a function is stored in (C), as last written.
    slot: i64,
    /// C++: the class a call's receiver is of, when its declared or inferred type says so.
    recv_ty: Option<String>,
    /// C++: `recv_ty` is the only class of its last name in the project.
    recv_unique: bool,
    /// C++: the receiver is known to be outside the project (see [`CppRecv::External`]).
    recv_ext: bool,
    /// C++: the receiver's type is in doubt (see [`CppRecv::Doubt`]).
    recv_doubt: bool,
}

/// A C symbol a type path walks through: a struct member (field or function pointer), a
/// typedef, or a function with its return type.
#[derive(Clone)]
struct CSym {
    id: i64,
    kind: String,
    /// The struct a member belongs to, in its namespace (`S:irq_chip`, or `T:name` for an
    /// anonymous struct named by a typedef).
    parent: String,
    ty: Option<String>,
    fnptr: bool,
    /// The whole container name (`ns.Engine` for a member of `ns::Engine`).
    full_parent: String,
    /// See [`Cand::outside`].
    outside: Option<String>,
}

/// C++: what a call's receiver is, from its type path.
#[derive(Clone)]
enum CppRecv {
    /// A project class, by its whole name, and whether it is the only class of its last name.
    Class(String, bool),
    /// Known to be outside the project: no project method is called.
    External,
    /// A qualified type naming no project class while classes of its last name exist (in other
    /// namespaces): the name-based pick stands, as a guess.
    Doubt,
    /// Cannot be told: the name-based guess stands.
    Unknown,
}

/// What a C type path names: the member's candidates and whether the receiver's type was known
/// (then the candidates are that type's members and no other).
struct CRes {
    ids: Vec<i64>,
    typed: bool,
}

/// Most typedef steps followed from a type name (`irq_chip_t` -> `irq_chip`).
const C_ALIAS_STEPS: usize = 4;

/// C symbols by name, for typing member calls. A full run holds every C symbol up front; a scoped
/// run reads a name's symbols from the store the first time it is asked for.
#[derive(Default)]
struct CTypes {
    /// Struct members by (struct, member name).
    member: HashMap<(String, String), Vec<CSym>>,
    /// Typedefs and functions by name: (kind, type).
    named: HashMap<String, Vec<(String, Option<String>)>>,
    /// Per member name: the types fields of that name have (at most two kept: one is an answer).
    field_tys: HashMap<String, Vec<Option<String>>>,
    /// Per member name: the function-pointer members of that name.
    fnptrs: HashMap<String, Vec<i64>>,
    /// C++: the classes, structs and unions of a name: their whole names (`ns.Engine`) and the
    /// names they are written with from outside (past inline namespaces).
    classes: HashMap<String, Vec<(String, String)>>,
    /// C++: names of methods (a call `f()` in a class may be one).
    methods: HashSet<String>,
    /// Names read from the store (scoped runs).
    loaded: HashSet<String>,
    all: bool,
}

impl CTypes {
    fn add(&mut self, name: &str, s: CSym) {
        if (s.kind == FIELD || s.fnptr) && !s.parent.is_empty() {
            if s.fnptr {
                self.fnptrs.entry(name.to_string()).or_default().push(s.id);
            } else {
                let v = self.field_tys.entry(name.to_string()).or_default();
                if v.len() < 2 && !v.contains(&s.ty) {
                    v.push(s.ty.clone());
                }
            }
            self.member.entry((s.parent.clone(), name.to_string())).or_default().push(s);
        } else if matches!(s.kind.as_str(), "type" | "function") {
            self.named.entry(name.to_string()).or_default().push((s.kind, s.ty));
        } else if matches!(s.kind.as_str(), "class" | "struct" | "union") {
            let full = if s.full_parent.is_empty() { name.to_string() } else { format!("{}.{name}", s.full_parent.replace("::", ".")) };
            let outside = s.outside.clone().unwrap_or_else(|| full.clone());
            self.classes.entry(name.to_string()).or_default().push((full, outside));
        } else if s.kind == "method" {
            self.methods.insert(name.to_string());
        }
    }

    fn load(&mut self, name: &str, fetch: &mut dyn FnMut(&str) -> Vec<CSym>) {
        if !self.all && self.loaded.insert(name.to_string()) {
            for s in fetch(name) {
                self.add(name, s);
            }
        }
    }

    /// `t` and the types it is a typedef of, nearest first: `T:irq_chip_t` -> `S:irq_chip`. A
    /// struct tag (`S:`) is no alias of anything. None when a typedef on the way names two
    /// different types (two definitions of one name): the type is unknown.
    fn aliases(&mut self, t: &str, fetch: &mut dyn FnMut(&str) -> Vec<CSym>) -> Option<Vec<String>> {
        let mut out = vec![t.to_string()];
        for _ in 0..C_ALIAS_STEPS {
            let cur = out.last().cloned().unwrap_or_default();
            let Some(name) = cur.strip_prefix("T:") else { break };
            self.load(name, fetch);
            let targets: HashSet<&String> =
                self.named.get(name).into_iter().flatten().filter(|(k, _)| k == "type").filter_map(|(_, t)| t.as_ref()).collect();
            if targets.len() > 1 {
                return None;
            }
            match targets.into_iter().next().cloned() {
                Some(n) if !out.contains(&n) => out.push(n),
                _ => break,
            }
        }
        Some(out)
    }

    /// Members named `name` of type `t` (through its typedefs). None when the type is unknown.
    fn members(&mut self, t: &str, name: &str, fetch: &mut dyn FnMut(&str) -> Vec<CSym>) -> Option<Vec<CSym>> {
        self.load(name, fetch);
        for t in self.aliases(t, fetch)? {
            if let Some(m) = self.member.get(&(t, name.to_string())) {
                return Some(m.clone());
            }
        }
        Some(vec![])
    }

    /// The type of field `name` read from a value of type `t`; with `t` unknown (or not found),
    /// the one type every field of that name has. A struct defined twice whose field of that
    /// name has two types gives none.
    fn field_type(&mut self, t: Option<&str>, name: &str, fetch: &mut dyn FnMut(&str) -> Vec<CSym>) -> Option<String> {
        if let Some(t) = t {
            let m = self.members(t, name, fetch)?;
            if !m.is_empty() {
                let tys: HashSet<&Option<String>> = m.iter().map(|f| &f.ty).collect();
                return if tys.len() == 1 { m[0].ty.clone() } else { None };
            }
        }
        self.load(name, fetch);
        match self.field_tys.get(name).map(Vec::as_slice) {
            Some([one]) => one.clone(),
            _ => None,
        }
    }

    /// C++: the class type `t` (`S:Engine`, `S:ns::Engine`) names. An unqualified name must be
    /// the only class, struct or typedef of that name in the project; a qualified one the only
    /// class whose whole name ends in it, and one in a library namespace no project class
    /// matches is outside the project (`std::string`).
    fn cpp_class(&mut self, t: &str, fetch: &mut dyn FnMut(&str) -> Vec<CSym>) -> CppRecv {
        let Some(q) = t.strip_prefix("S:") else { return CppRecv::Unknown };
        // The namespaces around the use (see [`cpp_with_ns`]).
        let (q, around) = q.split_once('@').unwrap_or((q, ""));
        let q = q.trim_start_matches("::").replace("::", ".");
        if q.is_empty() || q.contains('<') {
            return CppRecv::Unknown;
        }
        let last = q.rsplit('.').next().unwrap_or("").to_string();
        self.load(&last, fetch);
        let fulls: Vec<(String, String)> = self.classes.get(&last).cloned().unwrap_or_default();
        let types = self.named.get(&last).into_iter().flatten().filter(|(k, _)| k == "type").count();
        let unique = fulls.len() == 1 && types == 0;
        if q.contains('.') {
            // The qualifier names the class as written from outside (past inline namespaces,
            // see [`Parsed::outside_name`]), from one of the namespaces around the use.
            // Skipping any other namespace is no match: `a::Engine` is not `a::detail::Engine`.
            // Looked up from the innermost namespace around the use outward, as C++ does: the
            // first scope where a class matches decides.
            let around: Vec<&str> = if around.is_empty() { vec![] } else { around.split('.').collect() };
            let mut hits: Vec<&(String, String)> = vec![];
            let mut at = 0;
            for k in (0..=around.len()).rev() {
                let want = if k == 0 { q.clone() } else { format!("{}.{q}", around[..k].join(".")) };
                hits = fulls.iter().filter(|(_, o)| *o == want).collect();
                if !hits.is_empty() {
                    at = k;
                    break;
                }
            }
            // A match only at global scope is sure only when no other class ends in the same
            // qualifier: a using-directive, the class of an out-of-line method, a class-scope
            // type or a namespace alias the index does not follow may name that one instead.
            let shadowable = at == 0 && fulls.iter().any(|(_, o)| o.ends_with(&format!(".{q}")));
            return match hits.as_slice() {
                [_] if shadowable => CppRecv::Doubt,
                [one] => CppRecv::Class(one.0.clone(), unique),
                [] if !fulls.is_empty() => CppRecv::Doubt,
                // A library namespace; any other may be an alias or a macro's the index does not
                // follow (`namespace c = b;`): the name-based pick stands.
                [] if types == 0 && CPP_LIB_NAMESPACES.contains(&q.split('.').next().unwrap_or("")) => CppRecv::External,
                _ => CppRecv::Unknown,
            };
        }
        if unique { CppRecv::Class(fulls[0].0.clone(), true) } else { CppRecv::Unknown }
    }

    /// C++: the class a call's receiver is of, from its type path (see [`cpp_chain`]): the base's
    /// class and the fields read on the way, each found in the class before it. Unknown when any
    /// step is in doubt: a field of a base class, an ambiguous type, two types for one field, a
    /// call `f()` where `f` may be a method. External for a wrapper's own member (`p.reset()` on
    /// a smart pointer) or a qualified type outside the project.
    fn cpp_receiver(&mut self, path: &str, fetch: &mut dyn FnMut(&str) -> Vec<CSym>) -> CppRecv {
        self.cpp_receiver_in(path, fetch).unwrap_or(CppRecv::Unknown)
    }

    fn cpp_receiver_in(&mut self, path: &str, fetch: &mut dyn FnMut(&str) -> Vec<CSym>) -> Option<CppRecv> {
        let segs: Vec<&str> = path.split('|').collect();
        let (base, steps) = segs.split_first()?;
        let steps: Vec<(char, &str)> = steps.iter().map(|s| s.chars().next().map(|op| (op, &s[1..]))).collect::<Option<_>>()?;
        let ((last_op, _), mids) = steps.split_last()?;
        let mut ty = if let Some(f) = base.strip_prefix("F:") {
            // A function's return type, else the class a constructor call `Engine()` makes; a
            // method of that name (called from inside its class) may be the one called.
            self.load(f, fetch);
            if self.methods.contains(f) {
                return None;
            }
            let rets: HashSet<&String> =
                self.named.get(f).into_iter().flatten().filter(|(k, _)| k == "function").filter_map(|(_, t)| t.as_ref()).collect();
            match rets.len() {
                0 => format!("S:{f}"),
                1 => rets.into_iter().next()?.clone(),
                _ => return None,
            }
        } else {
            (base.starts_with("S:") || base.starts_with("W:")).then(|| base.to_string())?
        };
        // Through `op`: a wrapper reaches its pointee only by `->`; by `.` its own members.
        let step = |ty: String, op: char| -> Result<String, CppRecv> {
            match ty.strip_prefix("W:") {
                Some(c) if op == '>' => Ok(format!("S:{c}")),
                Some(_) => Err(CppRecv::External),
                None => Ok(ty),
            }
        };
        for &(op, m) in mids {
            let t = match step(ty, op) {
                Ok(t) => t,
                Err(e) => return Some(e),
            };
            let CppRecv::Class(full, _) = self.cpp_class(&t, fetch) else { return None };
            let last = full.rsplit('.').next()?.to_string();
            let found = self.members(&format!("S:{last}"), m, fetch)?;
            let tys: HashSet<&Option<String>> = found.iter().filter(|f| !f.fnptr).map(|f| &f.ty).collect();
            ty = match tys.into_iter().collect::<Vec<_>>().as_slice() {
                [Some(t)] => t.clone(),
                _ => return None,
            };
        }
        Some(match step(ty, *last_op) {
            Ok(t) => self.cpp_class(&t, fetch),
            Err(e) => e,
        })
    }

    /// Resolve a type path (see [`c_chain`]) to the member it ends in.
    fn resolve(&mut self, path: &str, fetch: &mut dyn FnMut(&str) -> Vec<CSym>) -> CRes {
        let segs: Vec<&str> = path.split('|').collect();
        let Some((&last, rest)) = segs.split_last() else { return CRes { ids: vec![], typed: false } };
        let (base, mids) = rest.split_first().map_or(("", &[][..]), |(b, m)| (*b, m));
        let mut ty: Option<String> = if base.starts_with("T:") || base.starts_with("S:") {
            Some(base.to_string())
        } else if let Some(f) = base.strip_prefix("F:") {
            self.load(f, fetch);
            let rets: HashSet<&String> =
                self.named.get(f).into_iter().flatten().filter(|(k, _)| k == "function").filter_map(|(_, t)| t.as_ref()).collect();
            if rets.len() == 1 { rets.into_iter().next().cloned() } else { None }
        } else {
            None
        };
        for m in mids {
            ty = self.field_type(ty.as_deref(), m, fetch);
        }
        if let Some(t) = &ty {
            let m = self.members(t, last, fetch).unwrap_or_default();
            if !m.is_empty() {
                let mut ids: Vec<i64> = m.iter().filter(|s| s.fnptr).map(|s| s.id).collect();
                ids.sort_unstable();
                return CRes { ids, typed: true };
            }
        }
        self.load(last, fetch);
        let mut ids = self.fnptrs.get(last).cloned().unwrap_or_default();
        ids.sort_unstable();
        CRes { ids, typed: false }
    }
}

/// A C call through a member: its target among the member's candidates (lowest id first) and
/// the ambiguity, as [`score`] returns them. A receiver of known type names its struct's member;
/// an unknown one leaves a guess among a few same-name function-pointer members.
fn c_member_score(c: &CRes) -> (i64, i64) {
    match (c.ids.len(), c.typed) {
        (0, _) => (0, 0),
        (1, true) => (c.ids[0], 0),
        (n, true) => (c.ids[0], n as i64),
        (1, false) => (c.ids[0], 1),
        (n, false) if n <= GUESS_MAX => (c.ids[0], n as i64),
        _ => (0, 0),
    }
}

/// The member a function stored in it is linked to (`ts_ref.slot`): its id when the target's type
/// names one member, minus its id when that is a guess (two structs share the tag, or the
/// receiver's type is unknown and a few same-name members exist), 0 when nothing fits.
fn c_slot_id(c: &CRes) -> i64 {
    match c_member_score(c) {
        (0, _) => 0,
        (id, 0) => id,
        (id, _) => -id,
    }
}

/// Is `path` a C++ file?
fn is_cpp_path(path: &str) -> bool {
    lang::for_path(path).is_some_and(|l| l.name == "cpp")
}

/// Is `path` a C file (not C++ or Objective-C, where `x->f()` may call a method)?
fn is_c_path(path: &str) -> bool {
    lang::for_path(path).is_some_and(|l| l.name == "c")
}

/// Go: does import path `imp` name project directory `dir`? The import path ends with the
/// directory (`example.com/m/internal/log` and `internal/log`), or a domain-qualified import
/// path is a suffix of a deeper directory (`k8s.io/api/core/v1` under `staging/src/`). A
/// standard library path (`log`, `encoding/json`) never names a project directory.
pub(crate) fn go_import_names_dir(imp: &str, dir: &str) -> bool {
    let ends = |a: &str, b: &str| a == b || a.ends_with(b) && a[..a.len() - b.len()].ends_with('/');
    let domain = imp.split('/').next().is_some_and(|f| f.contains('.'));
    imp.contains('/') && ends(imp, dir) || domain && ends(dir, imp)
}

/// Go: is import `m` the package in `dir`? Its full path names the directory, or a
/// domain-qualified path (`example.com/m/models`) ends in the directory's last name. A standard
/// library path (`log`) is never a project package (`internal/log`).
fn go_import_is_dir(m: &Import, dir: &str) -> bool {
    if let Some(named) = &m.dir {
        return named == dir;
    }
    let domain = m.raw.contains('/') && m.raw.split('/').next().is_some_and(|f| f.contains('.'));
    go_import_names_dir(&m.raw, dir) || domain && m.last == dir.rsplit('/').next().unwrap_or("")
}

/// `a/./b/../c` -> `a/c`.
pub(crate) fn normalize(p: &str) -> String {
    let mut out: Vec<&str> = vec![];
    for seg in p.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                out.pop();
            }
            x => out.push(x),
        }
    }
    out.join("/")
}

/// One import: its last segment (imported name, module or `*`) and, for dotted JVM imports, the
/// package as a directory path (`a.b.C` -> `a/b`), which must match the candidate's directory.
struct Import {
    last: String,
    pkg: String,
    /// The import as written (`example.com/m/internal/log`).
    raw: String,
    /// Go: the name the package is used by in the file (its alias, else its last segment).
    qual: String,
    aliased: bool,
    /// Go: the project directory that the module files say the import names.
    dir: Option<String>,
}

impl Import {
    fn parse(name: &str) -> Import {
        let n = name.trim().trim_end_matches(';');
        let (pkg, last) = n.rsplit_once(['.', '/', ':', '\\']).unwrap_or(("", n));
        Import {
            last: last.to_string(),
            pkg: pkg.trim_end_matches(':').replace(['.', ':'], "/"),
            raw: n.to_string(),
            qual: last.to_string(),
            aliased: false,
            dir: None,
        }
    }
}

/// A file's imports, with their last segments in a set: a candidate is imported when one of its
/// names (own, container, file stem, Go package directory) is among them.
#[derive(Default)]
struct FileImports {
    all: Vec<Import>,
    lasts: HashSet<String>,
    /// JS and Python: the module each imported name comes from (`./errors`, `pkg.core`).
    sources: HashMap<String, String>,
    /// Python: modules imported whole (`import core`), so `core.plan()` names that module's `plan`.
    modules: HashSet<String>,
    /// Go: a dot import (`import . "example.com/m/util"`).
    go_dot: bool,
}

/// Where an explicitly imported name's module puts a candidate.
#[derive(PartialEq)]
enum Source {
    /// The module is the candidate's file or package.
    Match,
    /// Another project module.
    Other,
    /// A module outside the project (`some-lib`): no project candidate.
    External,
}

/// An explicit import from elsewhere rules out a restored definition, even when the
/// normal resolver also considers same-file candidates or falls back to a guess.
pub(crate) fn import_can_name_removed(caller: &str, via: Option<&str>, target: &str) -> bool {
    if let Some(module) = via.and_then(|via| via.strip_prefix(python_calls::IMPORT)) {
        return imported_source("python", module, caller, target) != Some(Source::External);
    }
    true
}

fn imported_source(fam: &str, src: &str, from: &str, target: &str) -> Option<Source> {
    let stem = target.rsplit_once('.').map_or(target, |(stem, _)| stem);
    let module = match fam {
        "js" => {
            if !src.starts_with('.') {
                return Some(Source::External);
            }
            normalize(&format!("{}/{src}", dir_of(from)))
        }
        "python" => {
            let dots = src.chars().take_while(|c| *c == '.').count();
            let rest = src[dots..].replace('.', "/");
            if dots == 0 {
                rest
            } else {
                let mut base = dir_of(from).to_string();
                for _ in 1..dots {
                    base = dir_of(&base).to_string();
                }
                normalize(&format!("{base}/{rest}"))
            }
        }
        _ => return None,
    };
    // The module's file, its package (`pkg/core/__init__`, `dir/index`), or a module inside
    // that package (a re-export).
    let ends = |a: &str, b: &str| a == b || a.ends_with(b) && a[..a.len() - b.len()].ends_with('/');
    let inside = stem.starts_with(&format!("{module}/")) || stem.contains(&format!("/{module}/"));
    let hit = ends(stem, &module)
        || match fam {
            // A package re-exports what its modules define (`django.db.models` -> `fields/`).
            "python" => inside,
            _ => stem.ends_with("/index") && ends(dir_of(stem), &module),
        };
    // Python: a name imported from a module names that module's definition and no other;
    // a module the project does not hold (`json`) names none of the project's.
    Some(if hit {
        Source::Match
    } else if fam == "python" {
        Source::External
    } else {
        Source::Other
    })
}

impl FileImports {
    fn push(&mut self, name: &str, source: Option<&str>, go: bool) {
        let mut i = Import::parse(name);
        self.go_dot |= go && source == Some(".");
        if go {
            // Go: `source` is the import's alias (`ilog "example.com/m/internal/log"`).
            i.aliased = source.is_some_and(|alias| !alias.is_empty());
            if let Some(alias) = source.filter(|a| matches!(*a, "_" | ".")) {
                i.qual = alias.to_string();
            } else if let Some(alias) = source.filter(|a| !a.is_empty()) {
                i.qual = alias.to_string();
                self.lasts.insert(alias.to_string());
                self.all.push(i);
                return;
            }
        } else if let Some(src) = source.filter(|x| !x.is_empty() && *x != name) {
            self.sources.insert(name.to_string(), src.to_string());
        } else {
            self.modules.insert(name.to_string());
        }
        self.lasts.insert(i.last.clone());
        self.all.push(i);
    }
    /// JS and Python: where the module `name` was imported from puts candidate `s`. None when the
    /// name was not imported by name with a known module.
    fn source(&self, fam: &str, name: &str, from: &str, s: &Cand) -> Option<Source> {
        let src = match self.sources.get(name) {
            Some(src) => src,
            // `import core` then `core.plan()`: the module is the name itself.
            None if fam == "python" && self.modules.contains(name) => name,
            None => return None,
        };
        imported_source(fam, src, from, &s.path)
    }
    fn hits(&self, fam: &str, name: &str, s: &Cand) -> bool {
        let dir = dir_of(&s.path);
        if fam == "jvm" {
            return self.all.iter().any(|m| {
                (m.last == "*" || m.last == name || m.last == s.parent)
                    && (m.pkg.is_empty() || dir.ends_with(&m.pkg) || !dir.is_empty() && m.pkg.ends_with(dir))
            });
        }
        self.lasts.contains(name)
            || self.lasts.contains(&s.parent)
            || fam != "go" && self.lasts.contains(stem_of(&s.path))
            || fam == "go" && self.imports_package(dir)
    }
    /// Go: a package in `dir` is imported: its full path names the directory, or a non-standard
    /// import path (`example.com/m/models`, with a domain) ends in the directory's last name. A
    /// standard library path (`log`) never imports a project package (`internal/log`).
    fn imports_package(&self, dir: &str) -> bool {
        self.all.iter().any(|m| go_import_is_dir(m, dir))
    }
    /// Go: `qual.Name` reaches a package in `dir`: the import used by that name is that package.
    fn qualifier_names_dir(&self, qual: &str, dir: &str) -> bool {
        self.all.iter().any(|m| m.qual == qual && go_import_is_dir(m, dir))
    }
    /// Go: an import path names directory `dir` itself (`example.com/pkg/b/stats` and
    /// `pkg/b/stats`, either one ending with the other), not only a package with its last name.
    fn names_dir(&self, dir: &str) -> bool {
        self.all.iter().any(|m| match &m.dir {
            Some(named) => named == dir,
            None => !dir.is_empty() && go_import_names_dir(&m.raw, dir),
        })
    }
    /// Go: find the project directories that the imports of a file in `from` name, and the names
    /// their packages give themselves.
    fn locate(&mut self, places: &mut GoPlaces, from: &str) {
        for m in &mut self.all {
            m.dir = places.modules.directory(places.root, from, &m.raw);
            if let Some(dir) = &m.dir
                && !m.aliased
                && let Some(name) = places.package(dir)
            {
                self.lasts.insert(name.clone());
                m.qual = name;
            }
        }
    }
}

struct GoPlaces<'a> {
    root: &'a std::path::Path,
    modules: crate::gomodules::Modules,
    /// By directory: the name in its package clauses.
    packages: HashMap<String, Option<String>>,
}

impl GoPlaces<'_> {
    fn package(&mut self, dir: &str) -> Option<String> {
        if let Some(name) = self.packages.get(dir) {
            return name.clone();
        }
        let mut files: Vec<_> = std::fs::read_dir(self.root.join(dir)).into_iter().flatten().flatten().map(|entry| entry.path()).collect();
        files.retain(|file| file.to_str().is_some_and(|file| file.ends_with(".go") && !file.ends_with("_test.go")));
        files.sort_unstable();
        let clause = |file: &std::path::PathBuf| tsrecv::go_clause(&std::fs::read_to_string(file).ok()?);
        let name = files.iter().filter_map(clause).find(|(_, limits)| !limits.contains("ignore")).map(|(name, _)| name);
        self.packages.insert(dir.to_string(), name.clone());
        name
    }
}

const UNIQUE_FALLBACK: &[&str] = &["c", "bash", "lua", "ruby", "php", "dart", "dotnet", "swift"];

/// Receivers that name the enclosing object itself.
pub(crate) const SELF_NAMES: &[&str] = &["self", "this", "cls", "super"];

/// Most same-score candidates a name-only guess picks among (receiver calls, C free functions).
const GUESS_MAX: usize = 3;

fn is_header(p: &str) -> bool {
    [".h", ".hh", ".hpp", ".hxx"].iter().any(|e| p.ends_with(e))
}

/// Leading directories two paths share.
pub(crate) fn common_dirs(a: &str, b: &str) -> i32 {
    dir_of(a).split('/').zip(dir_of(b).split('/')).take_while(|(x, y)| x == y && !x.is_empty()).count() as i32
}

/// How well a receiver name of three or more characters matches a type name: 20 for the same
/// name in any case, 12 when the type name ends with it as a word (`inputs` / `SessionInputs`).
pub(crate) fn via_match(via: &str, ty: &str) -> i32 {
    // One- and two-letter receivers (`t`, `ev`) say too little.
    if via.len() < 3 {
        return 0;
    }
    if via.eq_ignore_ascii_case(ty) {
        return 20;
    }
    let (v, t) = (via.to_lowercase(), ty.to_lowercase());
    let cut = ty.len().wrapping_sub(via.len());
    let word = ty.is_char_boundary(cut) && ty[cut..].starts_with(|c: char| c.is_uppercase());
    if via.len() >= 4 && t.ends_with(&v) && word { 12 } else { 0 }
}

/// Method names the standard libraries define on their own common types (JVM, Kotlin, C#, Dart,
/// JS, Rust, Python, Go, C++: `Object.toString`, `Vec::is_empty`): a call through a receiver with no scope signal is far more likely the
/// library's than a project's same-name method, so it takes no guess.
fn is_library_name(name: &str) -> bool {
    const NAMES: &str = "toString hashCode equals compareTo getClass getName getValue setValue getKey getId getType \
        isEmpty isNotEmpty forEach toList toSet toMap toArray valueOf getOrNull getOrDefault getOrElse putAll addAll \
        removeAll containsKey toLowerCase toUpperCase ToString GetHashCode Equals GetType CompareTo Dispose toJson fromJson \
        hasOwnProperty readLine writeLine is_empty to_vec to_string to_owned as_str as_ref as_mut into_iter iter_mut \
        as_slice is_some is_none is_ok is_err unwrap_or unwrap_or_default and_then or_else map_err ok_or to_lowercase \
        to_uppercase starts_with ends_with push_str extend_from_slice get_mut contains_key split_whitespace set_value \
        get_value get_name push_back emplace_back pop_back c_str";
    NAMES.split_whitespace().any(|n| n == name)
}

/// Under a test, sample or tooling directory: loses a tie against a candidate that is not.
fn is_aux(p: &str) -> bool {
    p.split('/').rev().skip(1).any(|d| matches!(d, "test" | "tests" | "testing" | "samples" | "examples" | "tools"))
}

pub(crate) fn dir_of(p: &str) -> &str {
    p.rsplit_once('/').map(|x| x.0).unwrap_or("")
}
fn stem_of(p: &str) -> &str {
    let f = p.rsplit('/').next().unwrap_or(p);
    f.split('.').next().unwrap_or(f)
}

fn py_writes(parsed: &Parsed, path: &str) -> Option<String> {
    let package = path == "__init__.py" || path.ends_with("/__init__.py");
    let mut writes: Vec<&str> =
        parsed.py_writes.iter().map(String::as_str).filter(|write| package || !write.starts_with(python_calls::BINDS)).collect();
    writes.sort_unstable();
    (!writes.is_empty()).then(|| writes.join("\n"))
}

/// What the object of a replacement is.
#[derive(PartialEq)]
enum Place {
    Module(String),
    /// A module or object from outside the project.
    Library,
    Unknown,
}

/// A replacement whose object the file names: the attribute, or [`python_calls::ANY`].
struct PyWrite {
    file: String,
    name: String,
    object: String,
    /// The name in `file` that leads to the object.
    root: String,
    /// See [`python_calls::CALLED`] and [`python_calls::PASSED`].
    called: bool,
    passed: bool,
}

#[derive(Default)]
struct PythonCalls {
    paths: HashSet<String>,
    dirs: HashSet<String>,
    /// Some write has no bound, so no call has a proof.
    unknown: bool,
    seeded: bool,
    /// See [`python_calls::LOOKUP`].
    lookup: bool,
    /// Names written on an object that could be any module.
    names: HashSet<String>,
    /// Names written in one module.
    module_names: HashSet<(String, String)>,
    /// Modules where a computed name is written.
    modules: HashSet<String>,
    /// Every name a replacement spells.
    spelled: HashSet<String>,
    package_names: HashSet<(String, String)>,
    /// The last name of every module and directory.
    modules_named: HashSet<String>,
    /// By top-level module name: how many directories outside any package hold one.
    tops: HashMap<String, usize>,
    /// By call site's directory and top-level module: the source root that holds the module.
    roots: HashMap<(String, String), Option<String>>,
}

impl PythonCalls {
    fn load(tx: &Connection, pid: i64, refs: &[RefRow]) -> Result<Self> {
        let mut out = Self::default();
        if !refs.iter().any(|r| r.kind == "call" && r.via.as_deref().is_some_and(python_calls::is_proof)) {
            return Ok(out);
        }
        let mut stored = vec![];
        let mut q = tx.prepare_cached("SELECT path, py_writes FROM ts_file WHERE project_id = ?1 AND lang = 'python'")?;
        for row in q.query_map([pid], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)))? {
            let (path, writes) = row?;
            if path.ends_with(".py") {
                let mut dir = dir_of(&path);
                while !dir.is_empty() && out.dirs.insert(dir.to_string()) {
                    dir = dir_of(dir);
                }
                out.paths.insert(path.clone());
                if let Some(writes) = writes {
                    out.unknown |= writes.lines().any(|write| write == python_calls::UNKNOWN_WRITE);
                    stored.push((path, writes));
                }
            }
        }
        if out.unknown {
            return Ok(out);
        }
        for path in &out.paths {
            let module = path.strip_suffix("/__init__.py").unwrap_or(path.strip_suffix(".py").unwrap_or(path));
            let (dir, name) = module.rsplit_once('/').unwrap_or(("", module));
            out.modules_named.insert(name.to_string());
            if !out.paths.contains(&python_calls::under(dir, "__init__.py")) {
                *out.tops.entry(name.to_string()).or_default() += 1;
            }
        }
        out.modules_named.extend(out.dirs.iter().map(|dir| dir.rsplit('/').next().unwrap_or(dir).to_string()));
        let root: String = tx.query_row("SELECT root FROM project WHERE id = ?1", [pid], |r| r.get(0))?;
        let mut layouts = python_calls::Layouts::default();
        for r in refs.iter().filter(|r| r.kind == "call") {
            let Some(module) = r.via.as_deref().and_then(|via| via.strip_prefix(python_calls::IMPORT)) else { continue };
            out.find_root(&root, &mut layouts, &r.path, module);
        }
        out.replacements(&root, &mut layouts, &stored)?;
        Ok(out)
    }

    fn find_root(&mut self, root: &str, layouts: &mut python_calls::Layouts, caller: &str, module: &str) {
        let first = module.split('.').next().unwrap_or_default();
        let key = (dir_of(caller).to_string(), first.to_string());
        if let std::collections::hash_map::Entry::Vacant(entry) = self.roots.entry(key) {
            let holds = |dir: &str| {
                let module = python_calls::under(dir, first);
                self.paths.contains(&format!("{module}.py")) || self.dirs.contains(&module)
            };
            entry.insert(layouts.root_of(std::path::Path::new(root), caller, holds));
        }
    }

    /// Bound each recorded write to the module it reaches.
    fn replacements(&mut self, root: &str, layouts: &mut python_calls::Layouts, stored: &[(String, String)]) -> Result<()> {
        let mut writes = vec![];
        for (path, lines) in stored {
            for line in lines.lines() {
                let parts: Vec<&str> = line.split('\t').collect();
                match parts[..] {
                    [python_calls::SEEDED_GLOBALS] => self.seeded = true,
                    [python_calls::LOOKUP] => self.lookup = true,
                    [name] => {
                        self.names.insert(name.to_string());
                    }
                    [python_calls::BINDS, name] => {
                        self.package_names.insert((path.clone(), name.to_string()));
                    }
                    [name, object, root, how] => {
                        // `f("pkg.core")` gives the path of a module far more often than it replaces one.
                        if how != python_calls::PASSED {
                            self.spelled.insert(name.to_string());
                        }
                        writes.push(PyWrite {
                            file: path.clone(),
                            name: name.to_string(),
                            object: object.to_string(),
                            root: root.to_string(),
                            called: how == python_calls::CALLED,
                            passed: how == python_calls::PASSED,
                        });
                    }
                    _ => anyhow::bail!("unreadable Python write in {path}"),
                }
            }
        }
        self.spelled.extend(self.names.iter().cloned());
        for write in &writes {
            self.find_root(root, layouts, &write.file, &write.object);
        }
        // A computed name can rebind what leads to another object, so each is placed again once all are known.
        let any = |write: &&PyWrite| write.name == python_calls::ANY;
        for write in writes.iter().filter(any) {
            if let Place::Module(path) = self.object(write) {
                self.modules.insert(path);
            }
        }
        for write in writes.iter().filter(any) {
            self.unknown |= !matches!(self.object(write), Place::Module(_));
        }
        for write in writes.iter().filter(|write| !any(write)) {
            match self.object(write) {
                Place::Module(path) => {
                    self.module_names.insert((path, write.name.clone()));
                }
                // Nearly every call has arguments from other libraries.
                Place::Library if write.passed => {}
                // `patch(target="pkg.core.load")`: `load` is no module to look for `target` in.
                Place::Unknown if write.passed && self.in_plain_module(write) => {}
                place => {
                    let imports =
                        python_calls::import_name(&write.name) && (place == Place::Unknown || python_calls::import_path(&write.object));
                    self.unknown |= write.called && imports;
                    self.names.insert(write.name.clone());
                }
            }
        }
        Ok(())
    }

    /// Whether the object of `write` is an attribute of a module that is no package.
    fn in_plain_module(&self, write: &PyWrite) -> bool {
        let Some((module, _)) = write.object.rsplit_once('.') else { return false };
        matches!(self.place(&write.file, module), Place::Module(path) if !path.ends_with("__init__.py"))
    }

    /// The object of `write`, unless another write can rebind the name that leads to it.
    fn object(&self, write: &PyWrite) -> Place {
        if !write.root.is_empty() && (self.spelled.contains(&write.root) || self.modules.contains(&write.file)) {
            return Place::Unknown;
        }
        self.place(&write.file, &write.object)
    }

    /// Follow `dotted`, as `file` spells it, through packages to a module.
    fn place(&self, file: &str, dotted: &str) -> Place {
        if self.lookup {
            return Place::Unknown;
        }
        let relative = dotted.starts_with('.');
        let mut at = None;
        if relative {
            let mut dir = dir_of(file);
            let names = dotted.trim_start_matches('.');
            for _ in 1..dotted.len() - names.len() {
                dir = dir_of(dir);
            }
            at = Some(python_calls::under(dir, "__init__.py"));
        } else if let Some(first) = dotted.split('.').next()
            && !self.modules_named.contains(first)
        {
            return Place::Library;
        } else if dotted.split('.').next().and_then(|first| self.tops.get(first)).is_some_and(|&n| n > 1) {
            return Place::Unknown;
        }
        let names: Vec<&str> = dotted.trim_start_matches('.').split('.').collect();
        for name in &names {
            let Some(parent) = at.take() else {
                match self.module(file, name) {
                    Some(path) => at = Some(path),
                    None => return Place::Unknown,
                }
                continue;
            };
            let rebound = self.spelled.contains(*name) || self.modules.contains(&parent);
            let module = parent.strip_suffix("__init__.py").and_then(|dir| {
                let bound = [*name, python_calls::ANY].iter().any(|name| self.package_names.contains(&(parent.clone(), name.to_string())));
                let (module, package) = (format!("{dir}{name}.py"), format!("{dir}{name}/__init__.py"));
                match (self.paths.contains(&module), self.paths.contains(&package)) {
                    (true, false) if !self.dirs.contains(&format!("{dir}{name}")) => (!bound).then_some(module),
                    (false, true) => (!bound).then_some(package),
                    _ => None,
                }
            });
            match module {
                _ if rebound => return Place::Unknown,
                Some(path) => at = Some(path),
                None => return Place::Unknown,
            }
        }
        at.map_or(Place::Unknown, Place::Module)
    }

    /// The file of an absolute module that `caller` imports, when only one can answer.
    fn module(&self, caller: &str, module: &str) -> Option<String> {
        let first = module.split('.').next()?;
        if python_calls::standard_module(first) {
            return None;
        }
        let mut caller_dir = dir_of(caller);
        let source = self.roots.get(&(caller_dir.to_string(), first.to_string()))?.as_deref()?;
        // Another checkout of the package may be the one that is installed.
        if !source.is_empty() && self.tops.get(first).copied().unwrap_or(0) > 1 {
            return None;
        }
        while !caller_dir.is_empty() {
            if caller_dir == source {
                caller_dir = dir_of(caller_dir);
                continue;
            }
            if self.paths.contains(&format!("{caller_dir}/{first}.py")) || self.paths.contains(&format!("{caller_dir}/{first}/__init__.py"))
            {
                return None;
            }
            caller_dir = dir_of(caller_dir);
        }
        let name = module.replace('.', "/");
        for (end, _) in name.match_indices('/') {
            let parent = python_calls::under(source, &name[..end]);
            if self.paths.contains(&format!("{parent}.py")) || !self.paths.contains(&format!("{parent}/__init__.py")) {
                return None;
            }
        }
        let module_path = python_calls::under(source, &format!("{name}.py"));
        let package_path = python_calls::under(source, &format!("{name}/__init__.py"));
        match (self.paths.contains(&module_path), self.paths.contains(&package_path)) {
            (true, false) => Some(module_path),
            (false, true) => Some(package_path),
            _ => None,
        }
    }

    fn target(&self, r: &RefRow, cands: &[Cand]) -> Option<i64> {
        if r.kind != "call" || r.recv || !self.paths.contains(&r.path) || self.unknown || self.names.contains(&r.name) {
            return None;
        }
        let found;
        let path = match r.via.as_deref()? {
            python_calls::LOCAL => r.path.as_str(),
            python_calls::LOCAL_LATER if !self.seeded => r.path.as_str(),
            _ if self.lookup => return None,
            via => {
                found = self.module(&r.path, via.strip_prefix(python_calls::IMPORT)?)?;
                found.as_str()
            }
        };
        let written = |module: &str| self.modules.contains(module) || self.module_names.contains(&(module.to_string(), r.name.clone()));
        if written(&r.path) || written(path) {
            return None;
        }
        // Importing a child module installs it as an attribute of its parent package,
        // which can replace the package's function of the same name.
        if (path == "__init__.py" || path.ends_with("/__init__.py"))
            && let Some(prefix) = path.strip_suffix("__init__.py")
            && (self.paths.contains(&format!("{prefix}{}.py", r.name)) || self.dirs.contains(&format!("{prefix}{}", r.name)))
        {
            return None;
        }
        let mut hits = cands.iter().filter(|s| s.path == path && s.py_def);
        let target = hits.next()?;
        hits.next().is_none().then_some(target.id)
    }
}

/// Resolve a reference by language-specific proof or rank its same-name candidates.
/// Returns (target or 0, ambiguity), with positive ambiguity for a guess.
fn score(r: &RefRow, cands: &[Cand], imp: Option<&FileImports>) -> (i64, i64) {
    let family = lang::for_path(&r.path).map(|l| l.family);
    if r.kind == "call" && family == Some("js") {
        if let Some(marker) = r.via.as_deref() {
            let mut local = cands.iter().filter(|s| {
                s.path == r.path
                    && match marker {
                        JS_LOCAL_CONST | JS_LOCAL_DECL => s.pid == 0 && s.kind == "function",
                        _ => marker.strip_prefix(JS_METHOD).is_some_and(|class| s.parent == class && s.kind == "method"),
                    }
            });
            if let Some(target) = local.next()
                && local.next().is_none()
            {
                return (target.id, 0);
            }
        }
        let (dst, amb) = score_name(r, cands, imp);
        return (dst, if dst != 0 { amb.max(1) } else { 0 });
    }
    if r.kind == "call" && family == Some("python") {
        let (dst, amb) = score_name(r, cands, imp);
        return (dst, if dst != 0 { amb.max(1) } else { 0 });
    }
    let rust = r.kind == "call" && family == Some("rust");
    if rust && r.qual {
        return rust_path_score(r.via.as_deref(), &r.path, cands);
    }
    // A bare call through a `use`: the item that path names; nothing for the standard library;
    // a guess by name when the path names no project item the index can follow (the crate's own
    // name, another workspace crate, a re-export).
    if rust
        && !r.recv
        && let Some(path) = r.via.as_deref().and_then(|v| v.strip_prefix(RUST_USE))
    {
        let x = if path.is_empty() || path == RUST_GLOB { (0, 0) } else { rust_path_score(Some(path), &r.path, cands) };
        if x.0 != 0 || matches!(path.split("::").next(), Some("std" | "core" | "alloc")) {
            return x;
        }
        let (d, a) = score_name(r, cands, imp);
        return (d, if d != 0 { a.max(1) } else { 0 });
    }
    if r.kind == "call" && lang::for_path(&r.path).is_some_and(|l| crate::statictype::applies(l.name)) {
        return static_score(r, cands, imp);
    }
    let go = r.kind == "call" && family == Some("go");
    if go && !r.recv {
        return go_bare_score(r, cands, imp);
    }
    // Go: only a receiver whose type the file names proves its method, and [`tsrecv::targets`]
    // finds that one.
    let untyped = go && !r.rtype.as_deref().is_some_and(|t| t == tsrecv::GO_PKG || t.starts_with("gf:"));
    let rust_recv = rust && r.recv;
    if rust_recv && let Some(x) = rust_self_score(r, cands) {
        return x;
    }
    let (d, a) = score_name(r, cands, imp);
    // C++: a receiver type in doubt never makes the name-based pick certain. Rust: nor does a
    // receiver whose type is unknown (`ft.is_symlink()` may be a library type's method).
    if (r.recv_doubt || rust_recv || untyped) && d != 0 && a == 0 { (d, if r.recv_doubt { 2 } else { 1 }) } else { (d, a) }
}

/// A bare Go call names a function or type of its own package, or of a package the file imports
/// with a dot. A method takes a receiver, and any other name is the language's own.
fn go_bare_score(r: &RefRow, cands: &[Cand], imp: Option<&FileImports>) -> (i64, i64) {
    let declared = |s: &&Cand| {
        let named = s.family == "go" && s.pid == 0 && s.parent.is_empty() && (is_callable_kind(&s.kind) || is_type_kind(&s.kind));
        named && tsrecv::sees_test_file(&r.path, &s.path)
    };
    let own: Vec<&Cand> = cands.iter().filter(declared).filter(|s| dir_of(&s.path) == dir_of(&r.path)).collect();
    let same_file: Vec<&Cand> = own.iter().copied().filter(|s| s.path == r.path).collect();
    let dotted = || cands.iter().filter(declared).filter(|s| imp.is_some_and(|i| i.qualifier_names_dir(".", dir_of(&s.path)))).collect();
    let hits = if !same_file.is_empty() {
        same_file
    } else if !own.is_empty() {
        own
    } else {
        dotted()
    };
    let Some(first) = hits.first() else { return (0, 0) };
    let unclear = r.rtype.is_some() as i64;
    (first.id, if hits.len() > 1 { hits.len() as i64 } else { unclear })
}

/// A call in a language whose calls carry [`crate::statictype`] evidence: the method of the type
/// it names, else the best same-name candidate; certain only with evidence, which
/// [`crate::staticproof`] checks when the row is read.
fn static_score(r: &RefRow, cands: &[Cand], imp: Option<&FileImports>) -> (i64, i64) {
    let fam = lang::for_path(&r.path).map_or("", |l| l.family);
    let (evidence, args) = crate::statictype::split_count(r.rtype.as_deref().unwrap_or(""));
    let fits = |s: &Cand| s.arity.zip(args).is_none_or(|(a, n)| crate::statictype::takes(a, n));
    if let Some(module) = evidence.strip_prefix("lr:") {
        let file = module.replace('.', "/");
        let named = |p: &str| {
            let p = p.strip_suffix(".lua").unwrap_or(p);
            let p = p.strip_suffix("/init").unwrap_or(p);
            p == file || p.ends_with(&format!("/{file}"))
        };
        let own: Vec<&Cand> = cands.iter().filter(|s| s.family == fam && is_callable_kind(&s.kind) && named(&s.path)).collect();
        if let [only] = own[..] {
            return (only.id, 0);
        }
    }
    let ty = evidence.strip_prefix("st:").map(|t| t.strip_suffix(".new").unwrap_or(t).rsplit('.').next().unwrap_or(t));
    // Each type to look in, and whether another file may declare it.
    let mut holders: Vec<(&str, bool)> = vec![];
    if let Some(chain) = evidence.strip_prefix("sb:") {
        let known = chain.split('|').take_while(|e| *e != "?").flat_map(|e| e.split('&'));
        holders.extend(known.map(|e| (e.trim_start_matches(['<', '=']), e.starts_with(['<', '=']))));
    }
    holders.extend(ty.map(|t| (t, true)));
    holders.extend(evidence.strip_prefix("lt:").map(|t| (t, false)));
    holders.extend(r.supers.iter().map(|t| (t.as_str(), true)));
    let of = |s: &Cand| s.family == fam && is_callable_kind(&s.kind) && !s.local;
    for (holder, far) in holders {
        let own: Vec<&Cand> = cands
            .iter()
            .filter(|s| {
                let companion = || s.parent_full.strip_suffix(".Companion").is_some_and(|p| p.rsplit('.').next() == Some(holder));
                of(s) && (s.parent == holder || companion())
            })
            .collect();
        let near = |tier: &dyn Fn(&Cand) -> bool| own.iter().copied().filter(|s| tier(s)).collect::<Vec<_>>();
        for tier in [
            near(&|s| s.path == r.path),
            near(&|s| far && imp.is_some_and(|i| i.hits(fam, holder, s))),
            near(&|s| far && dir_of(&s.path) == dir_of(&r.path)),
            near(&|_| far),
        ] {
            // Of several overloads, those that take this many arguments, when one does.
            let some = tier.iter().any(|s| fits(s));
            let tier: Vec<&Cand> = tier.into_iter().filter(|s| !some || fits(s)).collect();
            let Some(first) = tier.first() else { continue };
            let split = tier.iter().any(|s| (&s.path, &s.parent_full) != (&first.path, &first.parent_full));
            return (first.id, if split || !some && tier.len() > 1 { tier.len() as i64 } else { 0 });
        }
    }
    let fitting: Vec<Cand> = cands.iter().filter(|s| fits(s)).cloned().collect();
    let cands = if fitting.is_empty() { cands } else { &fitting };
    let (d, a) = score_name(r, cands, imp);
    let free = || cands.iter().any(|s| s.id == d && s.parent.is_empty() && s.pid == 0);
    // Swift stores no receiver; a call without evidence has one of unknown type.
    let recv = r.recv || r.kind == "call" && r.rtype.is_none() && r.path.ends_with(".swift");
    let doubt = d != 0 && recv && (evidence.is_empty() || evidence.starts_with(['l']) || free());
    // The one method of the name, reached through a type that may inherit it or have an alias.
    let only = ty.is_some() && cands.iter().filter(|s| of(s)).count() == 1;
    (
        d,
        if doubt {
            a.max(1)
        } else if only {
            0
        } else {
            a
        },
    )
}

/// Rust: a file's module as a path (`src/util/deep.rs` -> `src`, `util`, `deep`); `mod.rs`,
/// `lib.rs` and `main.rs` are their directory's module.
fn rust_mod_path(p: &str) -> Vec<&str> {
    let mut v: Vec<&str> = p.strip_suffix(".rs").unwrap_or(p).split('/').collect();
    if v.len() > 1 && matches!(v.last(), Some(&("mod" | "lib" | "main"))) {
        v.pop();
    }
    v
}

/// Rust: `self.f()` in an impl of a type reaches that type's method `f`: certain when the
/// caller's file holds exactly one; a guess when the type's name has it only in other files (a
/// same-name type of another module may be the one). None when no type of that name has a method
/// of the name (a trait's, which an impl may override).
fn rust_self_score(r: &RefRow, cands: &[Cand]) -> Option<(i64, i64)> {
    if r.via.as_deref() != Some("self") || r.caller_type.is_empty() {
        return None;
    }
    let own: Vec<&Cand> = cands.iter().filter(|s| s.family == "rust" && is_callable_kind(&s.kind) && s.parent == r.caller_type).collect();
    let here: Vec<&&Cand> = own.iter().filter(|s| s.path == r.path).collect();
    match (own.len(), here.len()) {
        (0, _) => None,
        (_, 1) => Some((here[0].id, 0)),
        (n, _) => Some((own[0].id, n as i64)),
    }
}

/// Rust: a call through a path (see [`rust_qualifier`]) reaches the callables that path names:
/// with certainty when the path pins one (from the crate root, the file's module, a type the
/// file holds or `Self`); as a guess when only the path's ending matches (a module or type of
/// that name elsewhere, which another crate may hold too); nothing when none matches (the
/// standard library, another crate).
fn rust_path_score(via: Option<&str>, at: &str, cands: &[Cand]) -> (i64, i64) {
    let Some(via) = via else { return (0, 0) };
    let segs: Vec<&str> = via.split("::").collect();
    let here = rust_mod_path(at);
    // (form, the module path the qualifier names, the type it ends in)
    let (form, mut path, ty): (&str, Vec<&str>, Option<&str>) = match segs[0] {
        "crate" => ("crate", segs[1..].to_vec(), None),
        "self" => ("rel", here.iter().copied().chain(segs[1..].iter().copied()).collect(), None),
        "super" => {
            let ups = segs.iter().take_while(|s| **s == "super").count();
            if ups >= here.len() {
                return (0, 0);
            }
            ("rel", here[..here.len() - ups].iter().copied().chain(segs[ups..].iter().copied()).collect(), None)
        }
        "Self" => ("self_ty", vec![], segs.get(1).copied()),
        _ => ("bare", segs.clone(), None),
    };
    let ty = ty.or_else(|| path.last().copied().filter(|l| l.starts_with(|c: char| c.is_ascii_uppercase())));
    if ty.is_some() && form != "self_ty" {
        path.pop();
    }
    let (mut exact, mut loose) = (vec![], vec![]);
    for s in cands.iter().filter(|s| s.family == "rust" && is_callable_kind(&s.kind)) {
        let cm = rust_mod_path(&s.path);
        let same = s.path == at;
        // A type's module: its file's, then the inline modules around its impl (`a.S` -> `a`).
        let tmod: Vec<&str> = {
            let mut v: Vec<&str> = cm.clone();
            v.extend(s.parent_full.split('.').filter(|x| !x.is_empty()));
            v.pop();
            v
        };
        let hit = match (form, ty) {
            (_, Some(t)) if s.parent != t => None,
            ("self_ty", _) => Some(same),
            ("rel", Some(_)) => Some(tmod == path),
            ("rel", None) => Some(cm.iter().copied().chain(s.parent_full.split('.').filter(|x| !x.is_empty())).eq(path.iter().copied())),
            ("crate", Some(_)) => Some(tmod.ends_with(&path) && here.starts_with(&tmod[..tmod.len() - path.len()])),
            ("crate", None) => {
                let full: Vec<&str> = cm.iter().copied().chain(s.parent_full.split('.').filter(|x| !x.is_empty())).collect();
                Some(full.len() >= path.len() && full.ends_with(&path) && here.starts_with(&full[..full.len() - path.len()]))
            }
            (_, Some(_)) => Some(path.is_empty() && same).filter(|x| *x).or_else(|| tmod.ends_with(&path).then_some(false)),
            _ => {
                let full: Vec<&str> = cm.iter().copied().chain(s.parent_full.split('.').filter(|x| !x.is_empty())).collect();
                full.ends_with(&path).then_some(false)
            }
        };
        match hit {
            Some(true) => exact.push(s.id),
            Some(false) if form != "rel" && form != "crate" => loose.push(s.id),
            _ => {}
        }
    }
    match (exact.len(), loose.len()) {
        (1, _) => (exact[0], 0),
        (0, 0) => (0, 0),
        (0, n) => (loose[0], n as i64),
        (n, _) => (exact[0], n as i64),
    }
}

fn score_name(r: &RefRow, cands: &[Cand], imp: Option<&FileImports>) -> (i64, i64) {
    let fam = lang::for_path(&r.path).map(|l| l.family).unwrap_or("");
    let call = r.kind == "call";
    // C++: a receiver outside the project calls no project method.
    if call && r.recv && r.recv_ext {
        return (0, 0);
    }
    // C++: a call through a receiver of a known class reaches that class's method. A class with
    // no method of the name (an inherited one, an external type) leaves the call a guess.
    if call
        && r.recv
        && let Some(t) = r.recv_ty.as_deref()
    {
        // The class's own methods: by its whole name, or by its last name (an out-of-line
        // definition `void Engine::start()`) when it is the only class of that name.
        let last = t.rsplit('.').next().unwrap_or(t);
        let own: Vec<&Cand> = cands
            .iter()
            .filter(|s| s.family == fam && is_callable_kind(&s.kind) && !s.field_fn)
            .filter(|s| s.parent_full == t || r.recv_unique && s.parent_full == last)
            .filter(|s| !(s.local && (s.path != r.path || !r.enclosing.contains(&s.pid))) && !(s.file_local && s.path != r.path))
            .collect();
        let defs = own.iter().filter(|s| !s.proto).count();
        // Overloads (two definitions, or two declarations without one) and virtual methods
        // (any of the name: an override may run instead) leave the name-based guess.
        let doubt = defs > 1 || defs == 0 && own.len() > 1 || cands.iter().any(|s| s.family == fam && s.virt);
        // The definition outside the class body stands for its declaration.
        if !doubt && let Some(best) = own.iter().find(|s| !s.proto).or(own.first()) {
            let mut classes: Vec<i64> = own.iter().map(|s| s.pid).filter(|&p| p != 0).collect();
            classes.sort_unstable();
            classes.dedup();
            return (best.id, if classes.len() > 1 { classes.len() as i64 } else { 0 });
        }
    }
    // C/C++: one global namespace. A prototype stands for its definition, so it is no candidate
    // while a visible definition of the name exists.
    let c_fam = fam == "c";
    // Languages where a receiver's type is unknown until run time.
    let dynamic = matches!(fam, "python" | "js");
    let c_file = c_fam && is_c_path(&r.path);
    // A function-pointer member is no definition of a free function of its name.
    let has_def =
        c_fam && cands.iter().any(|s| s.family == fam && !s.decl && !s.field_fn && (s.path == r.path || !s.file_local && !s.local));
    // A receiver named exactly like a candidate's type (`pl.Evaluator.Preempt()`) rules out a
    // same-file member of another type (a local interface with the same method).
    let via = if r.recv { r.via.as_deref() } else { None };
    // Go: a local or parameter receiver names a type by its declared type (`x := &pkg.T{}`,
    // `x *T`), never by its own name: `var widget Runner = other{}` is no `Widget`.
    let go_local = fam == "go" && r.recv_local;
    let named = |v: &str, s: &Cand| if go_local { 0 } else { via_match(v, &s.parent) };
    let via_hit = via.is_some_and(|v| cands.iter().any(|s| s.family == fam && named(v, s) == 20));
    // Go: `pkg.Name` through an imported package's name reaches only a package of that name
    // (`io.Reader` is not this package's `Reader`).
    let pkg_qualified = fam == "go" && !r.recv_local && via.is_some_and(|v| imp.is_some_and(|i| i.lasts.contains(v)));
    // (score, id, candidates at that score, same file, member, score without the receiver match)
    let mut best = (0i32, 0i64, 0usize, false, false, 0i32);
    // The best candidate is in the module the receiver was imported from (`core.plan()`).
    let mut best_module = false;
    let mut eligible = 0i64;
    // The best candidate is a function-holding field reached without receiver evidence.
    let mut field_fn_guess = false;
    // The best candidate is reached through a value that may have a method of its own: a Go free
    // function through a name that is no package's, or a Dart one.
    let mut value_guess = false;
    for s in cands {
        if !lang::interop(fam, s.family) || s.id == r.src && call && is_type_kind(&s.kind) {
            continue;
        }
        if via_hit && s.path == r.path && via.is_some_and(|v| named(v, s) < 20) {
            continue;
        }
        if fam == "go" && !tsrecv::sees_test_file(&r.path, &s.path) {
            continue;
        }
        if pkg_qualified && via.is_some_and(|v| !imp.is_some_and(|i| i.qualifier_names_dir(v, dir_of(&s.path)))) {
            continue;
        }
        let member = s.pid != 0 || !s.parent.is_empty();
        // Go: a bare import name (`util.Parse()`) names a package-level declaration, no method.
        if pkg_qualified && member && r.rtype.as_deref() == Some(tsrecv::GO_PKG) {
            continue;
        }
        // Go: only an imported package's name qualifies a free function (`fzf.Run()`). Through a
        // value (`cmd.Run()`, `exec.Command(c).Run()`) it is a method call; through another name
        // (a package variable, a field) it may be one.
        let go_value = fam == "go" && call && r.recv && !member && !pkg_qualified;
        if go_value && (r.recv_local || via.is_none()) {
            continue;
        }
        // C: a function-pointer member is reached only through a receiver (see `c_member_score`).
        if s.field_fn && s.family == "c" && c_file {
            continue;
        }
        // JS and Python: a name imported from a module names that module's definition; one from
        // outside the project names none of the project's.
        let source = imp.and_then(|i| i.source(fam, via.unwrap_or(&r.name), &r.path, s));
        if source == Some(Source::External) && s.path != r.path {
            continue;
        }
        // Python and JS: a bare name (`f()`, `g(x)`) never reaches a method; that takes a receiver.
        if dynamic && !r.recv && s.kind == "method" {
            continue;
        }
        // Rust: nor does one there; a macro invocation (`write!`) reaches only macros, a call
        // never one.
        if fam == "rust" && call && !r.recv && (s.kind == "method" || (s.kind == "macro") != (r.via.as_deref() == Some(RUST_MACRO))) {
            continue;
        }
        // Through a receiver that is not `self`/`this` nor named like the candidate's type
        // (`self.connection.close()`, `log(request.id)`), a same-file member of a dynamic
        // language is no more certain than one elsewhere.
        // A value (not a call) through any receiver inside the candidate's own type
        // (`connect(o.spider_opened)` in a method of that type) counts as its own too.
        let own_receiver = via.is_some_and(|v| !go_local && SELF_NAMES.contains(&v) || named(v, s) == 20)
            || !call && s.pid != 0 && s.pid == r.caller_parent;
        // Through a receiver or qualifier, a same-file definition is certain only through its
        // own: a member through `self`/`this`/its type or its method's receiver, a free function
        // through nothing that names another module (`core.plan()`, `inner::plan()` are not this
        // file's `plan`; `self::plan`, `crate::plan` are).
        let same_file =
            s.path == r.path && (!r.recv || if member { own_receiver } else { via.is_none_or(|v| matches!(v, "self" | "crate" | "this")) });
        // A definition inside a function is visible only inside that function; C `static` ones
        // only in their own file.
        if s.local && (s.path != r.path || !r.enclosing.contains(&s.pid)) || s.path != r.path && s.file_local || has_def && s.decl {
            continue;
        }
        // A value read through a receiver (`f(res.status)`) is mostly a field: it names a member
        // only through `self`/`this`, an import, or the type itself (`Type::method`, `Base.run`).
        if !call
            && r.recv
            && !same_file
            && !own_receiver
            && (s.path == r.path || source.as_ref().map_or(!imp.is_some_and(|v| v.hits(fam, &r.name, s)), |x| *x != Source::Match))
            && via.is_none_or(|v| v != s.parent)
        {
            continue;
        }
        eligible += 1;
        let mut score = if same_file {
            100
        } else if source == Some(Source::Match) {
            70
        } else if source.is_none() && imp.is_some_and(|v| v.hits(fam, &r.name, s)) {
            // Go: a package-qualified call (`stats.Register()`) prefers the package its full
            // import path names; a method call on a value (`req.Header.Get()`) does not.
            if pkg_qualified && !member && imp.is_some_and(|v| v.names_dir(dir_of(&s.path))) { 65 } else { 60 }
        } else if dir_of(&s.path) == dir_of(&r.path) {
            40
        } else {
            10
        };
        if s.pid != 0 && s.pid == r.caller_parent {
            score += 15;
        }
        // A definition in an enclosing function (only those reach this far) shadows one outside.
        if s.local {
            score += 30;
        }
        // The receiver is named like the candidate's type (`inputs.render()` -> `Inputs`,
        // `pl.Evaluator.Preempt()` -> `Evaluator`, an embedded field), or like its last word
        // (`inputs` -> `SessionInputs`).
        let via_bonus = if !same_file && !s.parent.is_empty() { via.map_or(0, |v| named(v, s)) } else { 0 };
        score += via_bonus;
        if call && !(is_callable_kind(&s.kind) || is_type_kind(&s.kind)) {
            score -= 5;
        }
        if call && !same_file {
            // `f()` rarely reaches another type's member; `x.f()` rarely a free function.
            if !r.recv && s.pid != 0 && s.pid != r.caller_parent {
                score -= 25;
            }
            // A module's function through the module's name (`core.plan()`) is no such call.
            if r.recv && !member && source != Some(Source::Match) {
                score -= 20;
            }
        }
        if c_fam && score == 10 {
            // No scope signal in C: the definition nearest in the tree, then not under tests or tools.
            score += common_dirs(&s.path, &r.path).min(5) - is_aux(&s.path) as i32;
        }
        if score > best.0 {
            best = (score, s.id, 1, same_file, member, score - via_bonus);
            field_fn_guess = s.field_fn && !same_file && !own_receiver;
            value_guess = go_value || call && r.recv && !own_receiver && fam == "dart" && !member;
            best_module = r.recv && via.is_some() && source == Some(Source::Match);
        } else if score == best.0 {
            best.2 += 1;
        }
    }
    // A receiver named like the type (`state.update()` -> `State`) is the only signal: the
    // receiver's real type is unknown (a library `MutableStateFlow` named `state`), so a one-word
    // name stays unresolved and a longer one is a guess.
    let via_only = best.0 >= 20 && best.5 < 20;
    let name_only = best.0 > 0 && (best.0 < 20 || via_only);
    // No scope signal: only languages without captured imports may fall back to a unique name.
    // A C free function call, or a call through a receiver chain (`a.b.c.loadItems()`) whose
    // name has several words (so `x.push()` on a library type is no candidate), takes a guess
    // among a few same-name candidates instead.
    let unique = name_only && best.2 == 1 && UNIQUE_FALLBACK.contains(&fam);
    let distinctive = crate::search::ident_parts(&r.name).len() > 1 && !is_library_name(&r.name);
    let few = name_only && call && best.2 <= GUESS_MAX && (r.recv && best.4 && distinctive || c_fam && !r.recv);
    let via_guess = via_only && distinctive && best.2 == 1;
    let dst = if best.0 >= 20 && !via_only || via_guess || unique || few { best.1 } else { 0 };
    let guess = dst != 0
        && !best.3
        && (eligible > 1 && (best.2 > 1 || call && r.recv && !best_module || name_only) || name_only && call && r.recv || via_only);
    let guess = guess || dst != 0 && (field_fn_guess || value_guess);
    (dst, if guess { eligible.max(1) } else { 0 })
}

/// A candidate row: name, candidate, its C type (`meta.t`) and whether its container is a struct
/// tag (`meta.ps`).
type CandRow = (String, Cand, Option<String>, bool);

fn map_cand(r: &rusqlite::Row) -> rusqlite::Result<CandRow> {
    let lang: String = r.get(6)?;
    let path: String = r.get(2)?;
    let file_local = r.get::<_, Option<i64>>(8)?.is_some() && !is_header(&path);
    Ok((
        r.get(1)?,
        Cand {
            id: r.get(0)?,
            path,
            kind: r.get(3)?,
            pid: r.get(4)?,
            parent: r.get::<_, String>(5)?.rsplit('.').next().unwrap_or("").to_string(),
            parent_full: r.get(5)?,
            virt: r.get::<_, Option<i64>>(13)?.is_some(),
            outside: r.get(14)?,
            py_def: r.get::<_, Option<i64>>(15)?.is_some(),
            arity: r.get::<_, Option<String>>(16)?.and_then(|a| crate::statictype::read_arity(&a)),
            family: lang::by_name(&lang).map(|l| l.family).unwrap_or(""),
            local: false,
            decl: r.get::<_, Option<i64>>(7)?.is_some(),
            file_local,
            field_fn: r.get::<_, Option<i64>>(9)?.is_some(),
            proto: r.get::<_, Option<i64>>(12)?.is_some(),
        },
        r.get(10)?,
        r.get::<_, Option<i64>>(11)?.is_some(),
    ))
}

const CAND_COLS: &str = "id, name, path, json_extract(meta,'$.k'), COALESCE(json_extract(meta,'$.pid'),0), \
     COALESCE(json_extract(meta,'$.parent'),''), lang, json_extract(meta,'$.d'), json_extract(meta,'$.s'), json_extract(meta,'$.f'), \
     json_extract(meta,'$.t'), json_extract(meta,'$.ps'), json_extract(meta,'$.b'), json_extract(meta,'$.v'), json_extract(meta,'$.cq'), json_extract(meta,'$.py'), \
     json_extract(meta,'$.ar')";
const REF_COLS: &str = "rowid, path, src, name, kind, dst, recv, amb, line, via, rtype, slot";

/// The C symbol a candidate row stands for, when it is one a type path may walk through.
fn c_sym_of(c: &Cand, ty: Option<String>, tag: bool) -> Option<CSym> {
    // C++ receivers also need the classes of a name and whether a name is a method.
    let cls = matches!(c.kind.as_str(), "class" | "struct" | "union");
    let method = c.kind == "method" && !c.field_fn && is_cpp_path(&c.path);
    (c.family == "c" && (c.kind == FIELD || c.field_fn || c.kind == "type" || c.kind == "function" && ty.is_some() || cls || method)).then(
        || CSym {
            id: c.id,
            kind: c.kind.clone(),
            parent: if c.parent.is_empty() { String::new() } else { format!("{}:{}", if tag { "S" } else { "T" }, c.parent) },
            ty,
            fnptr: c.field_fn,
            full_parent: c.parent_full.clone(),
            outside: c.outside.clone(),
        },
    )
}

fn map_ref(r: &rusqlite::Row) -> rusqlite::Result<RefRow> {
    Ok(RefRow {
        rowid: r.get(0)?,
        path: r.get(1)?,
        src: r.get(2)?,
        name: r.get(3)?,
        kind: r.get(4)?,
        dst: r.get(5)?,
        recv: r.get::<_, i64>(6)? != 0,
        recv_local: r.get::<_, i64>(6)? == 2,
        qual: r.get::<_, i64>(6)? == 3,
        amb: r.get(7)?,
        caller_parent: -1,
        caller_type: String::new(),
        enclosing: vec![],
        supers: vec![],
        line: r.get(8)?,
        via: r.get(9)?,
        rtype: r.get(10)?,
        slot: r.get(11)?,
        recv_ty: None,
        recv_unique: false,
        recv_ext: false,
        recv_doubt: false,
    })
}

/// One class of a Python method resolution order: a project class, or a base the index cannot
/// follow (a library's, a call's value), which may define any name.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum MroEntry {
    Class(i64),
    Unknown,
}

/// Bases that define no method a call through `self` could reach.
const PY_INERT_BASES: &[&str] = &["object", "Generic", "ABC", "Protocol"];

/// Most subclasses of one class a call's walk checks; past it the call is in doubt.
const PY_SUBS_MAX: usize = 200;

/// Where a walk along a method resolution order ends for a name.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum MroHit {
    /// The method this class defines.
    Def(i64),
    /// No class of the order defines it.
    None,
    /// Cannot be told: an unknown base, or an attribute of that name that is no method.
    Doubt,
}

/// Python class hierarchy for method resolution: base classes in source order (as stored and
/// as freshly scored), each class's C3 linearization, and its subclasses.
struct Mro<'a> {
    tx: &'a Connection,
    pid: i64,
    /// Fresh (target, ambiguity) of the `impl` references scored in this run, by rowid.
    fresh: HashMap<i64, (i64, i64)>,
    /// Fresh `impl` links: base class -> the classes naming it.
    fresh_subs: HashMap<i64, Vec<i64>>,
    /// Names of the fresh `impl` links that are guesses.
    fresh_guesses: HashSet<String>,
    /// A node's kind (`meta.k`) and whether its bases include an expression the index cannot
    /// follow (`meta.db`).
    kinds: HashMap<i64, (Option<String>, bool)>,
    /// Linearizations; None for a hierarchy C3 rejects, a cycle or a guessed base link.
    lin: HashMap<i64, Option<Vec<MroEntry>>>,
    open: HashSet<i64>,
    /// Classes holding a symbol of a name that is no method (`step = _other`), by name.
    attrs: HashMap<String, HashSet<i64>>,
    /// [`Mro::subclasses`], by class.
    subs: HashMap<i64, Option<Vec<i64>>>,
    /// [`Mro::walk`], by (class whose order it is, start, name).
    walks: HashMap<(i64, usize, String), MroHit>,
}

impl Mro<'_> {
    fn node(&mut self, id: i64) -> Result<(Option<String>, bool)> {
        if let Some(k) = self.kinds.get(&id) {
            return Ok(k.clone());
        }
        let k: (Option<String>, bool) = self
            .tx
            .prepare_cached(
                "SELECT json_extract(meta,'$.k'), json_extract(meta,'$.db') IS NOT NULL FROM node WHERE id = ?1 AND kind = 'symbol'",
            )?
            .query_row([id], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap_or((None, false));
        self.kinds.insert(id, k.clone());
        Ok(k)
    }

    fn kind(&mut self, id: i64) -> Result<Option<String>> {
        Ok(self.node(id)?.0)
    }

    /// The bases class `k` names, in order: project classes, and [`MroEntry::Unknown`] for one
    /// that resolves to nothing (a library's) or to no class, or an expression (`make()`).
    /// `object` is left out. None when a base link is a guess among project classes.
    fn bases(&mut self, k: i64) -> Result<Option<Vec<MroEntry>>> {
        let rows: Vec<(i64, i64, i64, String)> = self
            .tx
            .prepare_cached("SELECT rowid, dst, amb, name FROM ts_ref WHERE src = ?1 AND src != 0 AND kind = 'impl' ORDER BY rowid")?
            .query_map([k], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
            .flatten()
            .collect();
        let mut out = vec![];
        for (rowid, dst, amb, name) in rows {
            let (dst, amb) = self.fresh.get(&rowid).copied().unwrap_or((dst, amb));
            if dst != 0 && amb > 0 {
                return Ok(None);
            }
            let e = if dst != 0 && dst != k && self.kind(dst)?.as_deref() == Some("class") {
                MroEntry::Class(dst)
            } else if dst == 0 && PY_INERT_BASES.contains(&name.as_str()) {
                continue;
            } else {
                MroEntry::Unknown
            };
            if !(matches!(e, MroEntry::Class(_)) && out.contains(&e)) {
                out.push(e);
            }
        }
        if self.node(k)?.1 {
            out.push(MroEntry::Unknown);
        }
        Ok(Some(out))
    }

    /// Python's method resolution order of class `k` (C3; `k` first), an unknown base standing
    /// for itself alone. None for a hierarchy C3 rejects (Python refuses it), a cycle or a
    /// guessed base link.
    fn linearize(&mut self, k: i64) -> Result<Option<Vec<MroEntry>>> {
        if let Some(l) = self.lin.get(&k) {
            return Ok(l.clone());
        }
        if !self.open.insert(k) {
            return Ok(None);
        }
        let Some(bases) = self.bases(k)? else {
            self.open.remove(&k);
            self.lin.insert(k, None);
            return Ok(None);
        };
        let mut seqs: Vec<Vec<MroEntry>> = vec![];
        let mut ok = true;
        for b in &bases {
            match b {
                MroEntry::Class(c) => match self.linearize(*c)? {
                    Some(l) => seqs.push(l),
                    None => ok = false,
                },
                MroEntry::Unknown => seqs.push(vec![MroEntry::Unknown]),
            }
        }
        seqs.push(bases);
        self.open.remove(&k);
        let mut out = ok.then(|| vec![MroEntry::Class(k)]);
        while out.is_some() {
            seqs.retain(|s| !s.is_empty());
            if seqs.is_empty() {
                break;
            }
            // Unknown bases are told apart by position only: each one is its own entry, so
            // the merge never holds one back for another.
            let next = seqs.iter().map(|s| s[0]).find(|c| *c == MroEntry::Unknown || seqs.iter().all(|s| !s[1..].contains(c)));
            let Some(c) = next else {
                out = None;
                break;
            };
            if let Some(o) = out.as_mut() {
                o.push(c);
            }
            if c == MroEntry::Unknown {
                // Only the first sequence it heads gives it up.
                if let Some(s) = seqs.iter_mut().find(|s| s[0] == c) {
                    s.remove(0);
                }
            } else {
                for s in seqs.iter_mut() {
                    if s[0] == c {
                        s.remove(0);
                    }
                }
            }
        }
        self.lin.insert(k, out.clone());
        Ok(out)
    }

    /// The classes holding a non-method symbol named `name`.
    fn attrs(&mut self, name: &str) -> Result<&HashSet<i64>> {
        if !self.attrs.contains_key(name) {
            let mut q = self.tx.prepare_cached(
                "SELECT name, COALESCE(json_extract(meta,'$.pid'),0), json_extract(meta,'$.k') FROM node
                 WHERE project_id = ?1 AND kind = 'symbol' AND name = ?2 COLLATE NOCASE AND source = 'treesitter'",
            )?;
            let set: HashSet<i64> = q
                .query_map(params![self.pid, name], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, Option<String>>(2)?)))?
                .flatten()
                .filter(|(n, pid, k)| n == name && *pid != 0 && !k.as_deref().is_some_and(is_callable_kind))
                .map(|x| x.1)
                .collect();
            self.attrs.insert(name.to_string(), set);
        }
        Ok(&self.attrs[name])
    }

    /// Where a walk along `line` from position `from` ends for `name`. With an unknown base
    /// anywhere in the order, only a definition in its first class is sure: the unknown base's
    /// own ancestors may come before any later one.
    fn walk(&mut self, owner: i64, line: &[MroEntry], from: usize, name: &str, defs: &HashMap<i64, Vec<i64>>) -> Result<MroHit> {
        let key = (owner, from, name.to_string());
        if let Some(h) = self.walks.get(&key) {
            return Ok(*h);
        }
        let unknown = line.contains(&MroEntry::Unknown);
        let mut hit = if unknown { MroHit::Doubt } else { MroHit::None };
        for (pos, e) in line.iter().enumerate().skip(from) {
            let MroEntry::Class(k) = *e else {
                hit = MroHit::Doubt;
                break;
            };
            let here = defs.get(&k).map(Vec::as_slice).unwrap_or(&[]);
            if self.attrs(name)?.contains(&k) || here.len() > 1 {
                hit = MroHit::Doubt;
                break;
            }
            if let Some(&id) = here.first() {
                hit = if unknown && pos > 0 { MroHit::Doubt } else { MroHit::Def(id) };
                break;
            }
        }
        self.walks.insert(key, hit);
        Ok(hit)
    }

    /// Every project subclass of `k`, nearest first; None past [`PY_SUBS_MAX`].
    fn subclasses(&mut self, k: i64) -> Result<Option<Vec<i64>>> {
        if let Some(s) = self.subs.get(&k) {
            return Ok(s.clone());
        }
        let s = self.subclasses_of(k)?;
        self.subs.insert(k, s.clone());
        Ok(s)
    }

    fn subclasses_of(&mut self, k: i64) -> Result<Option<Vec<i64>>> {
        // A base link guessed among same-name classes may be one to this class: some subclass
        // cannot be told.
        let name: Option<String> = self.tx.prepare_cached("SELECT name FROM node WHERE id = ?1")?.query_row([k], |r| r.get(0)).ok();
        if let Some(n) = name {
            let stored: Vec<i64> = self
                .tx
                .prepare_cached("SELECT rowid FROM ts_ref WHERE project_id = ?1 AND name = ?2 AND kind = 'impl' AND amb > 0")?
                .query_map(params![self.pid, n], |r| r.get(0))?
                .flatten()
                .collect();
            if self.fresh_guesses.contains(&n) || stored.iter().any(|r| !self.fresh.contains_key(r)) {
                return Ok(None);
            }
        }
        let mut out: Vec<i64> = vec![];
        let mut seen: HashSet<i64> = HashSet::from([k]);
        let mut todo = vec![k];
        while let Some(c) = todo.pop() {
            let stored: Vec<(i64, i64)> = self
                .tx
                .prepare_cached("SELECT rowid, src FROM ts_ref WHERE dst = ?1 AND dst != 0 AND kind = 'impl'")?
                .query_map([c], |r| Ok((r.get(0)?, r.get(1)?)))?
                .flatten()
                .collect();
            let mut subs: Vec<i64> = stored.into_iter().filter(|(rowid, _)| !self.fresh.contains_key(rowid)).map(|x| x.1).collect();
            subs.extend(self.fresh_subs.get(&c).into_iter().flatten().copied());
            for s in subs {
                if s != 0 && seen.insert(s) {
                    if out.len() >= PY_SUBS_MAX {
                        return Ok(None);
                    }
                    out.push(s);
                    todo.push(s);
                }
            }
        }
        Ok(Some(out))
    }
}

/// Python: for a call of `name` through `self`/`cls` (or `super()`) in `class`: where its own
/// order ends, and where that holds for every subclass too (else [`MroHit::Doubt`]). The first is
/// None when the class's own order is in doubt.
fn mro_decide(m: &mut Mro, class: i64, name: &str, is_super: bool, defs: &HashMap<i64, Vec<i64>>) -> Result<(MroHit, Option<MroHit>)> {
    let mut hit = match m.linearize(class)? {
        Some(line) => m.walk(class, &line, usize::from(is_super), name, defs)?,
        None => MroHit::Doubt,
    };
    let first = (hit != MroHit::Doubt).then_some(hit);
    // Every subclass must run the same definition from here (for `super()`: from past this
    // class in the subclass's own order).
    if hit != MroHit::Doubt {
        match m.subclasses(class)? {
            None => hit = MroHit::Doubt,
            Some(subs) => {
                for s in subs {
                    let theirs = match m.linearize(s)? {
                        Some(line) => match line.iter().position(|e| *e == MroEntry::Class(class)) {
                            Some(at) => m.walk(s, &line, if is_super { at + 1 } else { 0 }, name, defs)?,
                            None => MroHit::Doubt,
                        },
                        None => MroHit::Doubt,
                    };
                    if theirs != hit {
                        hit = MroHit::Doubt;
                        break;
                    }
                }
            }
        }
    }
    Ok((hit, first))
}

/// Python: a call through `self`, `cls` or `super()` reaches the method Python would run: the
/// first class of the calling class's method resolution order that defines it (`super()`: past
/// the calling class itself) when every indexed subclass of the calling class would run
/// the same one. If a base link or subclass may change the target, prefer the calling class's
/// own order when it gives a definition. `super().m()` never reaches a method of its own class; a
/// `super()` call no class of a fully known order defines stays unresolved.
fn python_mro(
    tx: &Connection,
    pid: i64,
    refs: &[RefRow],
    cands: &HashMap<String, Vec<Cand>>,
    scored: &mut [(i64, i64, i64)],
) -> Result<()> {
    let todo: Vec<usize> = refs
        .iter()
        .enumerate()
        .filter(|(_, r)| {
            r.kind == "call"
                && r.recv
                && matches!(r.via.as_deref(), Some("self" | "cls" | "super"))
                && lang::for_path(&r.path).is_some_and(|l| l.family == "python")
        })
        .map(|(i, _)| i)
        .collect();
    if todo.is_empty() {
        return Ok(());
    }
    let mut fresh: HashMap<i64, (i64, i64)> = HashMap::new();
    let mut fresh_subs: HashMap<i64, Vec<i64>> = HashMap::new();
    let mut fresh_guesses: HashSet<String> = HashSet::new();
    for (r, s) in refs.iter().zip(scored.iter()) {
        if r.kind == "impl" {
            fresh.insert(r.rowid, (s.0, s.1));
            if s.0 != 0 && s.1 > 0 {
                fresh_guesses.insert(r.name.clone());
            }
            if s.0 != 0 {
                fresh_subs.entry(s.0).or_default().push(r.src);
            }
        }
    }
    let mut m = Mro {
        tx,
        pid,
        fresh,
        fresh_subs,
        fresh_guesses,
        kinds: HashMap::new(),
        lin: HashMap::new(),
        open: HashSet::new(),
        attrs: HashMap::new(),
        subs: HashMap::new(),
        walks: HashMap::new(),
    };
    // Per name: its methods by class, and each (class, name, through `super()`) decision.
    let mut by_class: HashMap<String, HashMap<i64, Vec<i64>>> = HashMap::new();
    let mut decided: HashMap<(i64, String, bool), (MroHit, Option<MroHit>)> = HashMap::new();
    for i in todo {
        let r = &refs[i];
        // The nearest class around the call (a call in a function nested in a method too).
        let mut class = None;
        for &e in &r.enclosing {
            if m.kind(e)?.as_deref() == Some("class") {
                class = Some(e);
                break;
            }
        }
        let Some(class) = class else { continue };
        let is_super = r.via.as_deref() == Some("super");
        let all = cands.get(&r.name).map(Vec::as_slice).unwrap_or(&[]);
        let own_pick = all.iter().any(|s| s.id == scored[i].0 && s.pid == class);
        let defs = by_class.entry(r.name.clone()).or_insert_with(|| {
            let mut d: HashMap<i64, Vec<i64>> = HashMap::new();
            for s in all.iter().filter(|s| s.family == "python" && !s.local && is_callable_kind(&s.kind)) {
                d.entry(s.pid).or_default().push(s.id);
            }
            d
        });
        let key = (class, r.name.clone(), is_super);
        let (hit, first) = match decided.get(&key) {
            Some(d) => *d,
            None => {
                let d = mro_decide(&mut m, class, &r.name, is_super, defs)?;
                decided.insert(key, d);
                d
            }
        };
        if first.is_some() {
            if let MroHit::Def(id) = hit {
                scored[i] = (id, 1, scored[i].2);
                continue;
            }
            if let (MroHit::Doubt, Some(MroHit::Def(id))) = (hit, first) {
                // The calling class's own order still gives the likeliest target.
                scored[i] = (id, 2, scored[i].2);
                continue;
            }
            if hit == MroHit::None && is_super {
                scored[i] = (0, 0, scored[i].2);
                continue;
            }
        }
        // In doubt: never the calling class's own method for `super()`, never certain.
        if is_super && own_pick {
            scored[i] = (0, 0, scored[i].2);
        } else if scored[i].0 != 0 && scored[i].1 == 0 {
            scored[i].1 = 2;
        }
    }
    Ok(())
}

/// What resolution did: references scored, and how many of those now have a target.
#[derive(Debug, Default, Clone, Copy)]
pub struct Resolved {
    /// Whether C or C++ call evidence changed a stored resolution.
    pub call_proofs_changed: bool,
    pub rescored: usize,
    pub resolved: usize,
    /// References whose target came from a fresh SCIP import (`amb = -1`).
    pub precise: usize,
    /// Of those, references the name resolution alone would have guessed, missed or put elsewhere.
    pub upgraded: usize,
}

/// Resolve every reference of the project by name: same file > same type > imported > same
/// directory > unique elsewhere. Ambiguous names with no scope signal stay unresolved (`dst = 0`).
/// Rebuilds the project's tree-sitter edges.
pub fn resolve(tx: &Connection, pid: i64) -> Result<Resolved> {
    resolve_scoped(tx, pid, None)
}

/// Like [`resolve`], but only re-scores references in `paths` or named in `names` (the files
/// that changed and the names they define or used to define); the rest keep their target. Only
/// those references, their files' imports and their names' candidates are read, so the cost
/// follows the change, not the project. Scoring runs in parallel.
pub fn resolve_scoped(tx: &Connection, pid: i64, scope: Option<(&HashSet<String>, &HashSet<String>)>) -> Result<Resolved> {
    let evidence = crate::ccalls::Evidence::stored(tx, pid)?;
    resolve_scoped_c(tx, pid, scope, &CChange::default(), &evidence)
}

/// What changed in the C types of the files a run re-parsed or removed, so a scoped resolution
/// also re-scores the member calls and stored functions whose type path passes through it.
/// A Python class as resolution reads it: id, resolved bases (target, ambiguity), expression-base flag.
type PyClass = (i64, Vec<(i64, i64)>, bool);

#[derive(Default)]
pub(crate) struct CChange {
    /// Functions whose return type changed (a path's `F:` base).
    funcs: HashSet<String>,
    /// Fields whose type changed, and their structs (a path's middle segments).
    fields: HashSet<String>,
    /// A typedef changed: every type path may read differently.
    all: bool,
    /// C++ classes added or removed, by name: the type paths naming them read differently.
    classes: HashSet<String>,
    /// Python: the classes of re-parsed or removed files as stored before, by (path, name): id,
    /// resolved bases, expression-base flag (see [`py_rescope`]).
    py_old: HashMap<(String, String), Vec<PyClass>>,
    /// Python files re-parsed or removed.
    py_paths: HashSet<String>,
    /// Python base links (rowid) to classes of those files, with the class's old id.
    py_in: HashMap<i64, i64>,
    /// References to re-score besides the scope (see [`py_rescope`]).
    extra: Vec<i64>,
}

/// One C file's type facts, as the store keeps them: (kind, name, container, type).
type CTypeRow = (&'static str, String, String, String);

/// A typedef's type fact: its type, and what its declarators make of it (see [`Def::td`]).
fn type_sig(ty: String, td: Option<u8>, tk: Option<u8>) -> String {
    match (td, tk) {
        (None, None) => ty,
        _ => format!("{ty}\u{1}{td:?}\u{1}{tk:?}"),
    }
}

/// The type facts of a parsed C file (see [`CTypeRow`]).
/// A C++ class, struct or union counts as a typedef does (every type path is re-scored when the
/// classes of a name change: a receiver's class must be the only one of its name).
fn c_type_rows(p: &Parsed, cpp: bool) -> HashSet<CTypeRow> {
    (0..p.defs.len())
        .filter_map(|i| {
            let d = &p.defs[i];
            let kind = if d.field_fn {
                "fnptr"
            } else {
                match d.kind.as_str() {
                    FIELD => "field",
                    "type" => "type",
                    "class" | "struct" | "union" if cpp => "class",
                    "function" if d.ty.is_some() => "function",
                    _ => return None,
                }
            };
            let ty = d.ty.clone().unwrap_or_default();
            let ty = if kind == "type" { type_sig(ty, d.td, d.tk) } else { ty };
            Some((kind, d.name.clone(), p.container_of(i).unwrap_or_default(), ty))
        })
        .collect()
}

/// The type facts the store holds for C file `path` (see [`CTypeRow`]).
fn c_type_rows_stored(tx: &Connection, pid: i64, path: &str) -> Result<HashSet<CTypeRow>> {
    let mut q = tx.prepare_cached(
        "SELECT name, json_extract(meta,'$.k'), COALESCE(json_extract(meta,'$.parent'),''), COALESCE(json_extract(meta,'$.t'),''),
                json_extract(meta,'$.f'), json_extract(meta,'$.td'), json_extract(meta,'$.tk')
         FROM node WHERE project_id = ?1 AND path = ?2 AND kind = 'symbol' AND source = 'treesitter'",
    )?;
    let rows = q.query_map(params![pid, path], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, Option<i64>>(4)?,
            r.get::<_, Option<u8>>(5)?,
            r.get::<_, Option<u8>>(6)?,
        ))
    })?;
    let cpp = is_cpp_path(path);
    Ok(rows
        .flatten()
        .filter_map(|(name, k, parent, t, f, td, tk)| {
            // A member of a typedef'd type may have been made a function member (see
            // `c_typedef_members`): the parse alone calls it a field.
            let kind = if f.is_some() && tk.is_none() {
                "fnptr"
            } else {
                match k.as_str() {
                    FIELD => "field",
                    "method" if tk.is_some() => "field",
                    "type" => "type",
                    "class" | "struct" | "union" if cpp => "class",
                    "function" if !t.is_empty() => "function",
                    _ => return None,
                }
            };
            let t = if kind == "type" { type_sig(t, td, tk) } else { t };
            Some((kind, name, parent, t))
        })
        .collect())
}

impl CChange {
    /// Note the facts that differ between a C file's stored and parsed versions.
    fn add(&mut self, before: &HashSet<CTypeRow>, after: &HashSet<CTypeRow>) {
        for (kind, name, parent, _) in before.symmetric_difference(after) {
            match *kind {
                "type" => self.all = true,
                "class" => {
                    self.classes.insert(name.clone());
                }
                "function" => {
                    self.funcs.insert(name.clone());
                }
                // A function-pointer member ends a path: its calls are re-scored by name.
                _ => {
                    self.fields.insert(name.clone());
                    self.fields.extend(parent.rsplit('.').next().filter(|s| !s.is_empty()).map(str::to_string));
                }
            }
        }
    }
}

/// C/C++: a member declared with a typedef'd function pointer (`typedef int (*op_fn)(int);
/// struct ops { op_fn run; };`, also a typedef of a typedef, or `fn_t *run` of a function typedef)
/// is a function member like `int (*run)(int)`; a member that no longer is one (its typedef
/// changed) is a field again. The typedef may be in another file, so this reads the stored
/// typedefs: for the members of `paths` only, or of every file with `None`.
fn c_typedef_members(tx: &Connection, pid: i64, paths: Option<&HashSet<String>>) -> Result<()> {
    const COLS: &str = "SELECT id, json_extract(meta,'$.t'), json_extract(meta,'$.tk'), json_extract(meta,'$.k') FROM node \
         WHERE project_id = ?1 AND kind = 'symbol' AND source = 'treesitter' AND json_extract(meta,'$.tk') IS NOT NULL \
         AND json_extract(meta,'$.k') IN ('field', 'method')";
    type Row = (i64, Option<String>, i64, String);
    let map = |r: &rusqlite::Row| -> rusqlite::Result<Row> {
        Ok((r.get(0)?, r.get(1)?, r.get::<_, Option<i64>>(2)?.unwrap_or(0), r.get::<_, Option<String>>(3)?.unwrap_or_default()))
    };
    // Nothing to do in a project without C-family files.
    let has_c =
        tx.query_row("SELECT 1 FROM ts_file WHERE project_id = ?1 AND lang IN ('c', 'cpp', 'objc') LIMIT 1", [pid], |_| Ok(())).is_ok();
    if !has_c {
        return Ok(());
    }
    let mut members: Vec<Row> = vec![];
    match paths {
        None => members.extend(tx.prepare(&format!("{COLS} ORDER BY id"))?.query_map([pid], map)?.flatten()),
        Some(paths) => {
            let mut q = tx.prepare_cached(&format!("{COLS} AND path = ?2 ORDER BY id"))?;
            let mut sorted: Vec<&String> =
                paths.iter().filter(|p| lang::for_path(p).is_some_and(|l| l.family == "c") || is_header(p)).collect();
            sorted.sort();
            for p in sorted {
                members.extend(q.query_map(params![pid, p], map)?.flatten());
            }
        }
    }
    if members.is_empty() {
        return Ok(());
    }
    // `name` with NOCASE so the lookup uses `node_sym_name`; the exact name is matched below.
    let mut named = tx.prepare_cached(
        "SELECT name, lang, json_extract(meta,'$.td'), json_extract(meta,'$.t'), json_extract(meta,'$.tk'), json_extract(meta,'$.k') FROM node
         WHERE project_id = ?1 AND name = ?2 COLLATE NOCASE AND kind = 'symbol' AND source = 'treesitter'
           AND json_extract(meta,'$.k') IN ('type', 'class', 'struct', 'union')",
    )?;
    // Pointers over a function that typedef `name` stands for: None when unknown, when it is no
    // function type, or when its definitions disagree.
    let mut depth = |name: &str| -> Option<i64> {
        fn go(q: &mut rusqlite::Statement, pid: i64, name: &str, steps: usize) -> Option<i64> {
            type Row = (String, String, Option<i64>, Option<String>, Option<i64>, String);
            let rows: Vec<Row> = q
                .query_map(params![pid, name], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))
                .ok()?
                .flatten()
                .filter(|r: &Row| r.0 == name && lang::by_name(&r.1).is_some_and(|l| l.family == "c"))
                .collect();
            let mut vals: HashSet<i64> = HashSet::new();
            for (_, lang, td, t, tk, k) in rows {
                // A C++ class or struct of that name too (another namespace's): which one a
                // member names cannot be told. C struct tags are a namespace of their own.
                if k != "type" {
                    if lang == "cpp" {
                        return None;
                    }
                    continue;
                }
                let d = match td {
                    Some(d) => d,
                    None if steps > 0 => {
                        // C++ keeps one namespace for type names (see [`cpp_type`]).
                        let alias = if lang == "cpp" { "S:" } else { "T:" };
                        let base = t.as_deref().and_then(|t| t.strip_prefix(alias))?;
                        go(q, pid, base, steps - 1)? + tk.unwrap_or(0)
                    }
                    None => return None,
                };
                vals.insert(d);
            }
            if vals.len() == 1 { vals.into_iter().next() } else { None }
        }
        go(&mut named, pid, name, C_ALIAS_STEPS + 2)
    };
    let mut memo: HashMap<String, Option<i64>> = HashMap::new();
    let mut set = tx.prepare_cached("UPDATE node SET meta = json_set(meta, '$.k', 'method', '$.f', 1) WHERE id = ?1")?;
    let mut unset = tx.prepare_cached("UPDATE node SET meta = json_set(json_remove(meta, '$.f'), '$.k', 'field') WHERE id = ?1")?;
    for (id, t, tk, k) in members {
        // `tk` is only set on a member of a typedef name: `T:` in C, `S:` in C++.
        let Some(name) = t.as_deref().and_then(|t| t.strip_prefix("T:").or_else(|| t.strip_prefix("S:"))) else { continue };
        let d = *memo.entry(name.to_string()).or_insert_with(|| depth(name));
        let func = d.is_some_and(|d| d + tk == 1);
        if func && k != "method" {
            set.execute([id])?;
        } else if !func && k == "method" {
            unset.execute([id])?;
        }
    }
    Ok(())
}

/// [`resolve_scoped`], also re-scoring the C references whose type path `c` touches.
pub(crate) fn resolve_scoped_c(
    tx: &Connection,
    pid: i64,
    scope: Option<(&HashSet<String>, &HashSet<String>)>,
    c: &CChange,
    evidence: &crate::ccalls::Evidence,
) -> Result<Resolved> {
    let call_proofs = crate::ccalls::has_files(tx, pid)?.then(|| evidence.store(tx, pid)).transpose()?;
    resolve_with_proofs(tx, pid, scope, c, call_proofs.as_ref())
}

fn resolve_with_proofs(
    tx: &Connection,
    pid: i64,
    scope: Option<(&HashSet<String>, &HashSet<String>)>,
    c: &CChange,
    call_proofs: Option<&crate::ccalls::CallProofs>,
) -> Result<Resolved> {
    let t0 = std::time::Instant::now();
    c_typedef_members(tx, pid, scope.map(|s| s.0).filter(|_| !c.all))?;
    // 1. The references to score, and the imports of their files.
    let mut refs: Vec<RefRow> = vec![];
    let mut imports: HashMap<String, FileImports> = HashMap::new();
    match scope {
        None => {
            // A sequential scan: through an index, millions of rows cost a random read each.
            let mut q = tx.prepare(&format!("SELECT {REF_COLS} FROM ts_ref NOT INDEXED WHERE project_id = ?1"))?;
            for r in q.query_map([pid], map_ref)?.flatten() {
                if r.kind == "import" {
                    let go = lang::for_path(&r.path).is_some_and(|l| l.family == "go");
                    imports.entry(r.path.clone()).or_default().push(&r.name, r.via.as_deref(), go);
                } else {
                    refs.push(r);
                }
            }
        }
        Some((paths, names)) => {
            let mut seen: HashSet<i64> = HashSet::new();
            let mut by_path = tx.prepare_cached(&format!("SELECT {REF_COLS} FROM ts_ref WHERE project_id = ?1 AND path = ?2"))?;
            let mut by_name = tx.prepare_cached(&format!("SELECT {REF_COLS} FROM ts_ref WHERE project_id = ?1 AND name = ?2"))?;
            let mut sorted_paths: Vec<&String> = paths.iter().collect();
            sorted_paths.sort();
            for path in sorted_paths {
                refs.extend(by_path.query_map(params![pid, path], map_ref)?.flatten().filter(|r| seen.insert(r.rowid)));
            }
            let mut sorted_names: Vec<&String> = names.iter().collect();
            sorted_names.sort();
            for name in sorted_names {
                refs.extend(by_name.query_map(params![pid, name], map_ref)?.flatten().filter(|r| seen.insert(r.rowid)));
            }
            // C type paths through a changed type: by their base (a function's return value)
            // through the index, by a field on the way through a scan of the paths alone.
            // No `INDEXED BY`: a store may lack the index (see `db::migrate`), then it scans.
            let mut rowids: Vec<i64> = vec![];
            // Another Python file can add/remove a module or write an attribute of it.
            if paths.iter().any(|p| p.ends_with(".py")) {
                let mut proofs =
                    tx.prepare_cached("SELECT rowid FROM ts_ref WHERE project_id = ?1 AND kind = 'call' AND via GLOB 'py:*'")?;
                rowids.extend(proofs.query_map([pid], |r| r.get::<_, i64>(0))?.flatten());
            }
            let mut funcs: Vec<&String> = c.funcs.iter().collect();
            funcs.sort();
            if !funcs.is_empty() {
                let mut by_base = tx.prepare_cached(
                    "SELECT rowid FROM ts_ref WHERE project_id = ?1 AND rtype IS NOT NULL AND rtype >= ?2 AND rtype < ?3",
                )?;
                for f in funcs {
                    rowids
                        .extend(by_base.query_map(params![pid, format!("F:{f}|"), format!("F:{f}}}")], |r| r.get::<_, i64>(0))?.flatten());
                }
            }
            if c.all || !c.fields.is_empty() || !c.classes.is_empty() {
                let mut q = tx.prepare_cached("SELECT rowid, rtype FROM ts_ref WHERE project_id = ?1 AND rtype IS NOT NULL")?;
                // C++ steps lead with their operator, and a type may be qualified (see
                // [`cpp_chain`]): `S:ns::Engine` names the class `Engine`.
                // A class added or removed may change any field step's type (a field of that
                // class's name, in some namespace): every C++ path with a field step too.
                let field_step = |t: &str| {
                    let mut segs = t.split('|');
                    segs.nth(1).is_some_and(|s| s.starts_with(['.', '>'])) && segs.next().is_some()
                };
                let touches = |t: &str| {
                    c.all
                        || !c.classes.is_empty() && field_step(t)
                        || t.split('|').any(|seg| {
                            let name = seg.split_once(':').map_or(seg, |x| x.1).trim_start_matches(['.', '>']);
                            let ty = name.split('@').next().unwrap_or(name);
                            c.fields.contains(name) || c.classes.contains(ty.rsplit("::").next().unwrap_or(ty))
                        })
                };
                rowids.extend(
                    q.query_map([pid], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?
                        .flatten()
                        .filter(|(_, t)| touches(t))
                        .map(|x| x.0),
                );
            }
            rowids.extend(c.extra.iter().copied());
            rowids.extend(tsrecv::rescope(tx, pid, paths, names)?);
            rowids.sort_unstable();
            let mut one = tx.prepare_cached(&format!("SELECT {REF_COLS} FROM ts_ref WHERE rowid = ?1"))?;
            for id in rowids {
                if seen.insert(id) {
                    refs.extend(one.query_map([id], map_ref)?.flatten());
                }
            }
            if paths.iter().any(|path| lang::for_path(path).is_some_and(|l| l.family == "js")) {
                // A changed barrel can redirect calls whose local spelling never changed.
                let mut q = tx.prepare_cached(&format!(
                    "SELECT {REF_COLS} FROM ts_ref WHERE project_id = ?1 AND kind = 'call' AND via GLOB 'js:import:*'"
                ))?;
                refs.extend(q.query_map([pid], map_ref)?.flatten().filter(|r| seen.insert(r.rowid)));
            }
            // A prototype, included file or compile command can change an otherwise untouched call.
            if let Some(changed) = call_proofs.and_then(|proofs| proofs.changed()) {
                for path in changed {
                    refs.extend(by_path.query_map(params![pid, path], map_ref)?.flatten().filter(|r| seen.insert(r.rowid)));
                }
            } else if let Some(proofs) = call_proofs {
                let mut q = tx.prepare_cached(&format!(
                    "SELECT {REF_COLS} FROM ts_ref WHERE project_id = ?1 AND kind = 'call' AND dst != 0 AND amb <= 0
                     AND path IN (SELECT path FROM ts_file WHERE project_id = ?1 AND lang IN ('c', 'cpp'))"
                ))?;
                refs.extend(q.query_map([pid], map_ref)?.flatten().filter(|r| seen.insert(r.rowid)));
                for path in proofs.paths() {
                    refs.extend(by_path.query_map(params![pid, path], map_ref)?.flatten().filter(|r| seen.insert(r.rowid)));
                }
            }
            refs.retain(|r| r.kind != "import");
            let files: HashSet<&str> = refs.iter().map(|r| r.path.as_str()).collect();
            let mut q = tx.prepare_cached("SELECT name, via FROM ts_ref WHERE project_id = ?1 AND path = ?2 AND kind = 'import'")?;
            for f in files {
                let go = lang::for_path(f).is_some_and(|l| l.family == "go");
                let e = imports.entry(f.to_string()).or_default();
                for (n, v) in q.query_map(params![pid, f], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)))?.flatten() {
                    e.push(&n, v.as_deref(), go);
                }
            }
        }
    }
    let go = |path: &str| lang::for_path(path).is_some_and(|l| l.family == "go");
    if imports.keys().any(|path| go(path)) {
        let root: String = tx.query_row("SELECT root FROM project WHERE id = ?1", [pid], |r| r.get(0))?;
        let mut places = GoPlaces { root: std::path::Path::new(&root), modules: Default::default(), packages: HashMap::new() };
        for (path, found) in imports.iter_mut().filter(|(path, _)| go(path)) {
            found.locate(&mut places, dir_of(path));
        }
        trace("resolve: Go import directories", t0);
    }
    // 2. Candidates by name (path, then id order: ties break the same way in full and scoped
    //    runs, whatever ids a re-parsed file got), and
    //    the container of every definition involved.
    let mut cands: HashMap<String, Vec<Cand>> = HashMap::new();
    let mut parent_of: HashMap<i64, (i64, bool)> = HashMap::new(); // id -> (container id, callable)
    // Rust calling definitions through `self`: id -> its impl's type (methods are not nested in
    // their type).
    let go_srcs: HashSet<i64> = refs
        .iter()
        .filter(|r| {
            let fam = lang::for_path(&r.path).map_or("", |l| l.family);
            fam == "rust" && r.via.as_deref() == Some("self") && !r.qual
        })
        .map(|r| r.src)
        .collect();
    let mut type_of: HashMap<i64, String> = HashMap::new();
    // C references whose target follows from a type path (member calls, functions stored in members).
    let c_refs: Vec<usize> = refs
        .iter()
        .enumerate()
        .filter(|(_, r)| (r.kind == "call" && r.recv || r.kind == "ref" && r.rtype.is_some()) && is_c_path(&r.path))
        .map(|(i, _)| i)
        .collect();
    // C++ calls through a receiver whose type path is known: the receiver's class.
    let cpp_refs: Vec<usize> = refs
        .iter()
        .enumerate()
        .filter(|(_, r)| r.kind == "call" && r.recv && r.rtype.is_some() && is_cpp_path(&r.path))
        .map(|(i, _)| i)
        .collect();
    let mut ctypes = CTypes { all: scope.is_none(), ..Default::default() };
    match scope {
        None => {
            let mut q = tx.prepare(&format!(
                "SELECT {CAND_COLS} FROM node WHERE project_id = ?1 AND kind = 'symbol' AND source = 'treesitter' ORDER BY id"
            ))?;
            for (name, c, ty, tag) in q.query_map([pid], map_cand)?.flatten() {
                parent_of.insert(c.id, (c.pid, is_callable_kind(&c.kind)));
                if go_srcs.contains(&c.id) {
                    type_of.insert(c.id, c.parent.clone());
                }
                if (!c_refs.is_empty() || !cpp_refs.is_empty())
                    && let Some(cs) = c_sym_of(&c, ty, tag)
                {
                    ctypes.add(&name, cs);
                }
                if c.kind != FIELD {
                    cands.entry(name).or_default().push(c);
                }
            }
        }
        Some(_) => {
            let mut q = tx.prepare_cached(&format!(
                "SELECT {CAND_COLS} FROM node WHERE project_id = ?1 AND kind = 'symbol' AND name = ?2 COLLATE NOCASE AND source = 'treesitter'"
            ))?;
            let names: HashSet<&str> = refs.iter().map(|r| r.name.as_str()).collect();
            for n in names {
                let mut v: Vec<Cand> = q
                    .query_map(params![pid, n], map_cand)?
                    .flatten()
                    .filter(|(name, c, ..)| name == n && c.kind != FIELD)
                    .map(|x| x.1)
                    .collect();
                v.sort_by(|a, b| (&a.path, a.id).cmp(&(&b.path, b.id)));
                cands.insert(n.to_string(), v);
            }
            let mut one = tx.prepare_cached(
                "SELECT COALESCE(json_extract(meta,'$.pid'),0), json_extract(meta,'$.k') FROM node WHERE id = ?1 AND kind = 'symbol'",
            )?;
            let mut ty = tx.prepare_cached("SELECT COALESCE(json_extract(meta,'$.parent'),'') FROM node WHERE id = ?1")?;
            for id in &go_srcs {
                if let Ok(t) = ty.query_row([id], |r| r.get::<_, String>(0)) {
                    type_of.insert(*id, t.rsplit('.').next().unwrap_or("").to_string());
                }
            }
            let mut want: Vec<i64> =
                refs.iter().map(|r| r.src).chain(cands.values().flatten().map(|c| c.pid)).filter(|&i| i != 0).collect();
            want.sort_unstable();
            want.dedup();
            // Up the chain of each calling definition too (a call in a nested function).
            for _ in 0..8 {
                let mut next = vec![];
                for id in want {
                    if parent_of.contains_key(&id) {
                        continue;
                    }
                    if let Ok((p, k)) = one.query_row([id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))) {
                        parent_of.insert(id, (p, is_callable_kind(&k)));
                        if p != 0 {
                            next.push(p);
                        }
                    }
                }
                if next.is_empty() {
                    break;
                }
                want = next;
            }
        }
    }
    for v in cands.values_mut() {
        if scope.is_none() {
            v.sort_by(|a, b| (&a.path, a.id).cmp(&(&b.path, b.id)));
        }
        for c in v.iter_mut() {
            c.local = parent_of.get(&c.pid).is_some_and(|p| p.1);
        }
    }
    for r in refs.iter_mut() {
        r.caller_parent = parent_of.get(&r.src).map(|p| p.0).unwrap_or(-1);
        if let Some(t) = type_of.get(&r.src) {
            r.caller_type = t.clone();
        }
        let mut cur = r.src;
        while cur != 0 && r.enclosing.len() < 16 {
            r.enclosing.push(cur);
            cur = parent_of.get(&cur).map_or(0, |p| p.0);
        }
    }
    let mut supers: HashMap<i64, Vec<String>> = HashMap::new();
    let mut sup = tx.prepare_cached("SELECT json_extract(meta,'$.sup') FROM node WHERE id = ?1")?;
    for r in refs.iter_mut().filter(|r| r.rtype.as_deref().is_some_and(|t| t.starts_with("sb:") || t.starts_with("su:"))) {
        for &id in &r.enclosing {
            let named = supers.entry(id).or_insert_with(|| {
                let s = sup.query_row([id], |r| r.get::<_, Option<String>>(0)).ok().flatten().unwrap_or_default();
                s.split('|').map(|t| t.rsplit('.').next().unwrap_or(t).to_string()).filter(|t| !t.is_empty() && t != "?").collect()
            });
            r.supers.extend(named.iter().cloned());
        }
    }
    trace("resolve: candidates loaded", t0);
    // C type paths, each resolved once: per C reference, its result in `cres_all`.
    let mut cres_all: Vec<CRes> = vec![];
    let mut cres: HashMap<usize, usize> = HashMap::new();
    if !c_refs.is_empty() || !cpp_refs.is_empty() {
        let mut q = tx.prepare_cached(&format!(
            "SELECT {CAND_COLS} FROM node WHERE project_id = ?1 AND kind = 'symbol' AND name = ?2 COLLATE NOCASE AND source = 'treesitter'"
        ))?;
        let mut fetch = |n: &str| -> Vec<CSym> {
            q.query_map(params![pid, n], map_cand)
                .map(|it| it.flatten().filter(|(name, ..)| name == n).filter_map(|(_, c, ty, tag)| c_sym_of(&c, ty, tag)).collect())
                .unwrap_or_default()
        };
        let mut memo: HashMap<String, usize> = HashMap::new();
        for &i in &c_refs {
            let r = &refs[i];
            let path = r.rtype.clone().unwrap_or_else(|| format!("V:|{}", r.name));
            let k = match memo.get(&path) {
                Some(&k) => k,
                None => {
                    cres_all.push(ctypes.resolve(&path, &mut fetch));
                    memo.insert(path, cres_all.len() - 1);
                    cres_all.len() - 1
                }
            };
            cres.insert(i, k);
        }
        let mut cpp_memo: HashMap<String, CppRecv> = HashMap::new();
        for &i in &cpp_refs {
            let path = refs[i].rtype.clone().unwrap_or_default();
            let ty = match cpp_memo.get(&path) {
                Some(t) => t.clone(),
                None => {
                    let t = ctypes.cpp_receiver(&path, &mut fetch);
                    cpp_memo.insert(path, t.clone());
                    t
                }
            };
            match ty {
                CppRecv::Class(full, unique) => {
                    refs[i].recv_ty = Some(full);
                    refs[i].recv_unique = unique;
                }
                CppRecv::External => refs[i].recv_ext = true,
                CppRecv::Doubt => refs[i].recv_doubt = true,
                CppRecv::Unknown => {}
            }
        }
        trace("resolve: C type paths", t0);
    }
    drop(ctypes);
    let typed = tsrecv::targets(tx, pid, &refs, &cands, &imports)?;
    let python_calls = PythonCalls::load(tx, pid, &refs)?;
    // 3. Score in parallel; write only what changed. A C call through a member reaches that
    //    member; a function stored in a member records it as its slot.
    let mut scored: Vec<(i64, i64, i64)> = refs
        .par_iter()
        .enumerate()
        .map(|(i, r)| {
            let c = cres.get(&i).map(|&k| &cres_all[k]);
            if let Some(c) = c.filter(|_| r.kind == "call") {
                let (d, a) = c_member_score(c);
                return (d, a, 0);
            }
            let all = cands.get(&r.name).map(Vec::as_slice).unwrap_or(&[]);
            if let Some(id) = python_calls.target(r, all) {
                return (id, 0, 0);
            }
            let unproven = match typed.get(&i) {
                Some(&tsrecv::Hit::At(d, a)) => return (d, a, 0),
                Some(tsrecv::Hit::Unproven) => true,
                None => false,
            };
            // A value stored in a member (`x->f = name`, `.f = name`) is a function or nothing.
            let (d, a) = if r.rtype.is_some() && r.kind == "ref" {
                let callable: Vec<Cand> = all.iter().filter(|s| is_callable_kind(&s.kind)).cloned().collect();
                score(r, &callable, imports.get(&r.path))
            } else {
                score(r, all, imports.get(&r.path))
            };
            let a = if unproven && d != 0 { a.max(1) } else { a };
            let slot = c.filter(|_| d != 0).map_or(0, c_slot_id);
            (d, a, slot)
        })
        .collect();
    if refs.iter().any(|r| r.kind == "call" && js_import_marker(r.via.as_deref()).is_some()) {
        let root: String = tx.query_row("SELECT root FROM project WHERE id = ?1", [pid], |r| r.get(0))?;
        let mut modules = crate::tsjs::Modules::indexed(tx, std::path::Path::new(&root), pid, |name, path| {
            let mut functions = cands.get(name)?.iter().filter(|c| c.path == path && c.pid == 0 && c.kind == "function");
            functions.next().filter(|_| functions.next().is_none()).map(|c| c.id)
        });
        for (r, score) in refs.iter().zip(&mut scored) {
            if r.kind == "call"
                && let Some((specifier, export)) = js_import_marker(r.via.as_deref())
                && let Some(dst) = modules.resolve(&r.path, specifier, export)
            {
                *score = (dst, 0, 0);
            }
        }
    }
    trace("resolve: scored", t0);
    python_mro(tx, pid, &refs, &cands, &mut scored)?;
    trace("resolve: python mro", t0);
    let mut out = Resolved { rescored: refs.len(), ..Default::default() };
    // 4. The precise tier: a fresh SCIP import overrides the name resolution where it knows the target.
    if crate::scip::active(tx, pid) {
        let mut by_path: HashMap<&str, crate::scip::Targets> = HashMap::new();
        for (r, s) in refs.iter().zip(scored.iter_mut()) {
            if !by_path.contains_key(r.path.as_str()) {
                by_path.insert(&r.path, crate::scip::targets(tx, pid, &r.path)?);
            }
            if let Some(&(dst, dynamic_target)) = by_path[r.path.as_str()].get(&(r.line, r.name.clone())) {
                if r.kind == "call"
                    && (dynamic_target
                        || crate::ccalls::applies(&r.path)
                        || lang::for_path(&r.path).is_some_and(|l| matches!(l.family, "js" | "python")))
                {
                    // A line/name hit may concern a different occurrence or an older module graph.
                    if s.0 == 0 || s.1 > 0 {
                        *s = (dst, 1, s.2);
                    }
                    continue;
                }
                if s.0 != dst || s.1 > 0 {
                    out.upgraded += 1;
                }
                *s = (dst, -1, s.2);
                out.precise += 1;
            }
        }
        trace("resolve: scip overlay", t0);
    }
    if let Some(proofs) = call_proofs {
        for (r, score) in refs.iter().zip(&mut scored) {
            if r.kind == "call" && crate::ccalls::applies(&r.path) {
                let target = proofs.target(&r.path, r.line, &r.name);
                if let Some(dst) = target {
                    *score = (dst, 0, 0);
                } else if score.0 != 0 {
                    score.1 = score.1.max(1);
                }
                out.call_proofs_changed |= (r.dst, r.amb, r.slot) != *score;
            }
        }
    }
    let mut upd = tx.prepare_cached("UPDATE ts_ref SET dst = ?2, amb = ?3, slot = ?4 WHERE rowid = ?1")?;
    let class = |k: &str| if k == "call" { "CALLS" } else { "REFERENCES" };
    let mut touched: HashSet<(i64, i64, &'static str)> = HashSet::new();
    let mut edges: HashSet<(i64, i64, &'static str)> = HashSet::new();
    for (r, &(dst, amb, slot)) in refs.iter().zip(&scored) {
        if dst != r.dst || amb != r.amb || slot != r.slot {
            upd.execute(params![r.rowid, dst, amb, slot])?;
        }
        if dst != 0 {
            out.resolved += 1;
        }
        // A pair's edge changes only when a reference's target does.
        if dst != r.dst {
            for d in [r.dst, dst] {
                if r.src != 0 && d != 0 && r.src != d {
                    touched.insert((r.src, d, class(&r.kind)));
                }
            }
        }
        if dst != 0 && r.src != 0 && r.src != dst {
            edges.insert((r.src, dst, class(&r.kind)));
        }
    }
    trace("resolve: refs written", t0);
    let py_extra = if scope.is_some() { py_rescope(tx, pid, &refs, &scored, c)? } else { vec![] };
    let mut del = tx.prepare_cached("DELETE FROM edge WHERE src = ?1 AND dst = ?2 AND kind = ?3")?;
    let mut ins = tx.prepare_cached("INSERT OR IGNORE INTO edge(src, dst, kind, source, confidence) VALUES (?1,?2,?3,'treesitter',0.8)")?;
    match scope {
        None => {
            // Write only the edge differences.
            let old: HashSet<(i64, i64, String)> = {
                let mut q = tx.prepare(
                    "SELECT e.src, e.dst, e.kind FROM edge e JOIN node n ON n.id = e.src WHERE n.project_id = ?1 AND e.source = 'treesitter'",
                )?;
                q.query_map([pid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.flatten().collect()
            };
            for (s, d, k) in &old {
                if !edges.contains(&(*s, *d, k.as_str())) {
                    del.execute(params![s, d, k])?;
                }
            }
            for (s, d, k) in edges {
                if !old.contains(&(s, d, k.to_string())) {
                    ins.execute(params![s, d, k])?;
                }
            }
        }
        Some(_) => {
            // An edge exists while any reference still carries it: re-check only the pairs whose
            // references were re-scored.
            let mut calls = tx.prepare_cached("SELECT 1 FROM ts_ref WHERE src = ?1 AND src != 0 AND dst = ?2 AND kind = 'call' LIMIT 1")?;
            let mut other = tx.prepare_cached(
                "SELECT 1 FROM ts_ref WHERE src = ?1 AND src != 0 AND dst = ?2 AND kind NOT IN ('call', 'import') LIMIT 1",
            )?;
            for (s, d, k) in touched {
                let q = if k == "CALLS" { &mut calls } else { &mut other };
                if q.exists(params![s, d])? {
                    ins.execute(params![s, d, k])?;
                } else {
                    del.execute(params![s, d, k])?;
                }
            }
        }
    }
    trace("resolve: edges written", t0);
    // Python calls whose method resolution order a changed class may touch: a second pass, over
    // what the first one stored.
    if !py_extra.is_empty() {
        let none = HashSet::new();
        let more = CChange { extra: py_extra, ..Default::default() };
        let r = resolve_with_proofs(tx, pid, Some((&none, &none)), &more, call_proofs)?;
        out.rescored += r.rescored;
        out.resolved += r.resolved;
        out.precise += r.precise;
        out.call_proofs_changed |= r.call_proofs_changed;
        out.upgraded += r.upgraded;
    }
    Ok(out)
}

/// Does the project have native tree-sitter symbols?
pub fn has_symbols(c: &Connection, pid: i64) -> bool {
    c.query_row("SELECT 1 FROM node WHERE project_id = ?1 AND source = 'treesitter' AND kind = 'symbol' LIMIT 1", [pid], |_| Ok(())).is_ok()
}

#[cfg(test)]
mod via_tests {
    use super::{Cand, FileImports, RefRow, score};

    fn cand(id: i64, path: &str, kind: &str, parent: &str) -> Cand {
        Cand {
            id,
            path: path.into(),
            kind: kind.into(),
            pid: 0,
            parent: parent.into(),
            family: "go",
            local: false,
            decl: false,
            file_local: false,
            field_fn: false,
            proto: false,
            parent_full: parent.into(),
            virt: false,
            outside: None,
            py_def: false,
            arity: None,
        }
    }

    fn call(name: &str, via: &str) -> RefRow {
        RefRow {
            rowid: 1,
            path: "pkg/cmd/use.go".into(),
            src: 99,
            name: name.into(),
            kind: "call".into(),
            dst: 0,
            recv: true,
            recv_local: false,
            qual: false,
            amb: 0,
            caller_parent: -1,
            caller_type: String::new(),
            enclosing: vec![],
            supers: vec![],
            via: Some(via.into()),
            line: 9,
            rtype: None,
            slot: 0,
            recv_ty: None,
            recv_unique: false,
            recv_ext: false,
            recv_doubt: false,
        }
    }

    /// Go: the full import path picks the package of a package-qualified call
    /// (`stats.Compute()`), but never breaks a tie for a method call on a value
    /// (`req.Header.Get()` in a file that imports a package with a `Get` method).
    #[test]
    fn import_path_preference_is_for_package_qualified_calls() {
        let mut imp = FileImports::default();
        imp.push("example.com/pkg/other", None, true);
        imp.push("example.com/pkg/rest", None, true);
        imp.push("example.com/pkg/b/stats", None, true);
        let cands = [cand(1, "pkg/other/thing.go", "method", "Thing"), cand(2, "pkg/rest/client.go", "method", "RESTClient")];
        assert_ne!(score(&call("Get", "Header"), &cands, Some(&imp)).0, 2);
        let cands = [cand(1, "pkg/a/stats/s.go", "function", ""), cand(2, "pkg/b/stats/s.go", "function", "")];
        assert_eq!(score(&call("Compute", "stats"), &cands, Some(&imp)).0, 2);
        // A standard library import names no project package of the same last name.
        let mut std_log = FileImports::default();
        std_log.push("log", None, true);
        let cands = [cand(1, "internal/log/log.go", "function", "")];
        assert_eq!(score(&call("Printf", "log"), &cands, Some(&std_log)).0, 0);
    }

    #[test]
    fn receiver_names_match_type_names() {
        assert_eq!(super::via_match("inputs", "Inputs"), 20);
        assert_eq!(super::via_match("Evaluator", "Evaluator"), 20);
        assert_eq!(super::via_match("inputs", "SessionInputs"), 12);
        assert_eq!(super::via_match("puts", "SessionInputs"), 0);
        assert_eq!(super::via_match("t", "T"), 0);
        assert_eq!(super::via_match("longerThanType", "Type"), 0);
    }
}
