//! Go and TypeScript call receivers typed by their declaration (`ts_ref.rtype`: `gp`, `gt:`, `gr:`, `jt:`).

use super::{CAND_COLS, Cand, FIELD, FileImports, RefRow, Source, dir_of, js_import_marker, js_local_proof, map_cand};
use anyhow::Result;
use rusqlite::{Connection, params};
use std::collections::{HashMap, HashSet};
use tree_sitter::Node;

/// A name declared twice in one scope, or in a form whose type is not read.
const CONFLICT: &str = "?";
pub(super) const GO_PKG: &str = "gp";
/// A bare Go call whose name a function around it also gives to a type.
pub(super) const GO_UNCLEAR: &str = "g?";
const GO_FNS: &[&str] = &["function_declaration", "method_declaration", "func_literal"];
/// Nodes whose extent bounds a Go local: blocks, statements with their own block, case clauses.
const GO_BLOCKS: &[&str] = &[
    "block",
    "if_statement",
    "for_statement",
    "expression_switch_statement",
    "type_switch_statement",
    "select_statement",
    "expression_case",
    "default_case",
    "type_case",
    "communication_case",
    "func_literal",
    "function_declaration",
    "method_declaration",
    "source_file",
];
const JS_FNS: &[&str] = &[
    "function_declaration",
    "function_expression",
    "function",
    "arrow_function",
    "method_definition",
    "generator_function",
    "generator_function_declaration",
];
const JS_BLOCKS: &[&str] = &[
    "statement_block",
    "program",
    "for_statement",
    "for_in_statement",
    "switch_case",
    "switch_default",
    "class_static_block",
    "arrow_function",
];

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Fam {
    Go,
    Js,
}

impl Fam {
    pub(super) fn of(lang: &str, family: &str) -> Option<Fam> {
        match (lang, family) {
            ("go", _) => Some(Fam::Go),
            (_, "js") => Some(Fam::Js),
            _ => None,
        }
    }
}

/// One declaration of a name: its type, and the bytes where a use sees it.
struct Decl {
    ty: String,
    from: usize,
    to: usize,
}

/// What a walk over a Go or JS file collects about declared types.
pub(super) struct Scopes<'t> {
    fam: Fam,
    /// Per scope (parallel to the walk's scopes): name -> its one declaration.
    decls: Vec<HashMap<String, Decl>>,
    /// Type parameter names and types declared inside functions: no type a receiver may name.
    hidden_types: HashSet<String>,
    /// Names declared in a function scope: no package qualifier or package-level function.
    local_names: HashSet<String>,
    /// Go: per top-level declaration, its extent and the types and type parameters of its functions.
    inner_types: Vec<(std::ops::Range<usize>, HashSet<String>)>,
    /// Go: names in syntax the grammar does not know, such as a method's type parameters. They can
    /// declare anything, and the function they belong to may be cut apart.
    unread: HashSet<String>,
    /// JS: open `this` contexts, (depth, class index) with None where `this` is no instance.
    this_ctx: Vec<(usize, Option<usize>)>,
    /// JS: per class body, its typed fields.
    classes: Vec<HashMap<String, String>>,
    /// JS: `this` start byte -> class index.
    this_at: HashMap<usize, usize>,
    _t: std::marker::PhantomData<Node<'t>>,
}

/// The typed receivers of one file, by start byte of the receiver name.
#[derive(Default)]
pub(super) struct Typed {
    recv: HashMap<usize, String>,
    this_at: HashMap<usize, usize>,
    classes: Vec<HashMap<String, String>>,
    hidden: HashSet<String>,
    inner_types: Vec<(std::ops::Range<usize>, HashSet<String>)>,
    /// Go: names in syntax the grammar does not know, such as a method's type parameters. They can
    /// declare anything, and the function they belong to may be cut apart.
    unread: HashSet<String>,
}

impl<'t> Scopes<'t> {
    pub(super) fn new(fam: Fam) -> Self {
        Scopes {
            fam,
            decls: vec![HashMap::new()],
            hidden_types: HashSet::new(),
            local_names: HashSet::new(),
            inner_types: vec![],
            unread: HashSet::new(),
            this_ctx: vec![],
            classes: vec![],
            this_at: HashMap::new(),
            _t: std::marker::PhantomData,
        }
    }

    pub(super) fn open(&mut self) {
        self.decls.push(HashMap::new());
    }

    /// Before `n`'s children; `anc` are its ancestors, parent last.
    pub(super) fn enter(&mut self, n: Node<'t>, anc: &[Node<'t>], src: &[u8]) {
        let in_fn = |kinds: &[&str]| anc.iter().any(|a| kinds.contains(&a.kind()));
        let text = |x: Node| x.utf8_text(src).ok().map(str::to_string);
        match (self.fam, n.kind()) {
            (Fam::Go, "type_parameter_declaration") => {
                let mut w = n.walk();
                for c in n.children_by_field_name("name", &mut w) {
                    self.hidden_types.extend(text(c));
                }
            }
            (Fam::Go, "method_declaration") => {
                let recv = n.child_by_field_name("receiver").and_then(|r| r.named_child(0)).and_then(|d| d.child_by_field_name("type"));
                let recv = recv.map(|t| if t.kind() == "pointer_type" { t.named_child(0).unwrap_or(t) } else { t });
                if let Some(args) = recv.filter(|t| t.kind() == "generic_type").and_then(|t| t.child_by_field_name("type_arguments")) {
                    let mut stack = vec![args];
                    while let Some(x) = stack.pop() {
                        if x.kind() == "type_identifier" {
                            self.hidden_types.extend(text(x));
                        }
                        let mut w = x.walk();
                        stack.extend(x.named_children(&mut w));
                    }
                }
            }
            (Fam::Go, "type_spec" | "type_alias") if in_fn(GO_FNS) => {
                self.hidden_types.extend(n.child_by_field_name("name").and_then(text));
            }
            (Fam::Js, "type_parameter") => self.hidden_types.extend(n.child_by_field_name("name").and_then(text)),
            (Fam::Js, "class_declaration" | "interface_declaration" | "type_alias_declaration" | "enum_declaration") if in_fn(JS_FNS) => {
                self.hidden_types.extend(n.child_by_field_name("name").and_then(text));
            }
            _ => {}
        }
        if self.fam != Fam::Js {
            if anc.len() == 1 {
                self.inner_types.push((n.byte_range(), HashSet::new()));
            }
            if matches!(n.kind(), "identifier" | "type_identifier") {
                if anc.iter().any(|a| a.is_error()) {
                    self.unread.extend(text(n));
                } else if go_declares_type(n, anc)
                    && in_fn(GO_FNS)
                    && let Some((_, names)) = self.inner_types.last_mut()
                {
                    names.extend(text(n));
                }
            }
            return;
        }
        let depth = anc.len();
        let is_static = |x: Node| {
            let mut w = x.walk();
            x.children(&mut w).any(|c| c.kind() == "static")
        };
        match n.kind() {
            "class_body" => {
                self.classes.push(js_fields(n, src));
                self.this_ctx.push((depth, Some(self.classes.len() - 1)));
            }
            "method_definition" => {
                let class = anc.last().filter(|p| p.kind() == "class_body").and_then(|_| self.this_ctx.last()).and_then(|c| c.1);
                self.this_ctx.push((depth, class.filter(|_| !is_static(n))));
            }
            "public_field_definition" if is_static(n) => self.this_ctx.push((depth, None)),
            "function_declaration"
            | "function_expression"
            | "function"
            | "generator_function"
            | "generator_function_declaration"
            | "class_static_block" => self.this_ctx.push((depth, None)),
            "this" => {
                if let Some(&(_, Some(c))) = self.this_ctx.last() {
                    self.this_at.insert(n.start_byte(), c);
                }
            }
            _ => {}
        }
    }

    /// Leaving the node at `depth`.
    pub(super) fn leave(&mut self, depth: usize) {
        while self.this_ctx.last().is_some_and(|c| c.0 == depth) {
            self.this_ctx.pop();
        }
    }

    /// Identifier `n` declares `name` in `scope`.
    pub(super) fn declare(&mut self, scope: usize, name: &str, n: Node<'t>, anc: &[Node<'t>], src: &[u8]) {
        if scope > 0 {
            self.local_names.insert(name.to_string());
        }
        if foreign_parameter(self.fam, anc) {
            return;
        }
        let d = match self.fam {
            Fam::Go => go_decl(n, anc, src),
            Fam::Js => js_decl(n, anc, src),
        }
        .unwrap_or(Decl { ty: CONFLICT.into(), from: 0, to: 0 });
        self.decls[scope].entry(name.to_string()).and_modify(|e| e.ty = CONFLICT.into()).or_insert(d);
    }

    /// The type a use of `name` at `pos`, declared in `scope`, has.
    pub(super) fn type_at(&self, scope: usize, name: &str, pos: usize, parent: impl Fn(usize) -> usize) -> Option<&str> {
        let decl = self.decls[scope].get(name).filter(|d| d.ty != CONFLICT && d.from <= pos && pos < d.to)?;
        if let Some(factory) = decl.ty.strip_prefix("gr:").and_then(|t| t.split_once('#')).map(|(f, _)| f)
            && !factory.contains('.')
            && std::iter::successors(Some(scope), |&s| (s != 0).then(|| parent(s))).any(|s| s != 0 && self.decls[s].contains_key(factory))
        {
            return None;
        }
        Some(&decl.ty)
    }

    /// Can a type text name a project type here (no type parameter, local type or local
    /// qualifier)?
    fn usable(&self, t: &str) -> bool {
        let spec = t.split_once(':').map_or(t, |x| x.1);
        let spec = spec.split('#').next().unwrap_or(spec);
        let (q, name) = spec.split_once('.').map_or((None, spec), |(q, n)| (Some(q), n));
        if q.is_some_and(|q| self.local_names.contains(q)) {
            return false;
        }
        if t.starts_with("gr:") {
            return q.is_some() || !self.hidden_types.contains(name);
        }
        q.is_some() || !self.hidden_types.contains(name)
    }

    pub(super) fn finish(self, recv: HashMap<usize, String>) -> Typed {
        let mut recv = recv;
        recv.retain(|_, t| self.usable(t));
        let mut classes = self.classes;
        for c in classes.iter_mut() {
            c.retain(|_, t| t != CONFLICT && !self.hidden_types.contains(t.trim_start_matches("jt:")));
        }
        Typed { recv, this_at: self.this_at, classes, hidden: self.hidden_types, inner_types: self.inner_types, unread: self.unread }
    }
}

/// Go: whether `n` declares a type or type parameter, whose scope the walk over locals leaves out.
fn go_declares_type(n: Node, anc: &[Node]) -> bool {
    let Some(parent) = anc.last() else { return false };
    match parent.kind() {
        "type_parameter_declaration" => n.kind() == "identifier",
        "type_spec" | "type_alias" => parent.child_by_field_name("name") == Some(n),
        // The type parameters of a method's receiver.
        "type_arguments" | "type_elem" => anc.iter().any(|a| a.kind() == "method_declaration") && !anc.iter().any(|a| a.kind() == "block"),
        _ => false,
    }
}

impl Typed {
    /// Go: whether a function around `at` declares a type of its name, before or after `at`, or may.
    pub(super) fn names_inner_type(&self, at: Node, src: &[u8]) -> bool {
        let i = self.inner_types.partition_point(|(extent, _)| extent.end <= at.start_byte());
        let types = self.inner_types.get(i).map(|(_, names)| names);
        at.utf8_text(src).is_ok_and(|name| self.unread.contains(name) || types.is_some_and(|names| names.contains(name)))
    }

    /// Go: the `rtype` of a call through bare name `operand`, `local` when it names a parameter
    /// or local of the file, or through a field of a typed one (`gf:Owner|field`).
    pub(super) fn go(&self, operand: Node, local: bool, src: &[u8]) -> Option<String> {
        if operand.kind() == "selector_expression" {
            let base = operand.child_by_field_name("operand")?;
            let owner = self.go(base, true, src).filter(|_| base.kind() == "identifier")?;
            let owner = owner.strip_prefix("gt:")?;
            return Some(format!("gf:{owner}|{}", text(operand.child_by_field_name("field")?, src)?));
        }
        if operand.kind() != "identifier" {
            return None;
        }
        if operand.utf8_text(src).is_ok_and(|name| self.hidden.contains(name)) {
            return None;
        }
        self.recv
            .get(&operand.start_byte())
            .cloned()
            .or_else(|| (!local && !self.names_inner_type(operand, src)).then(|| GO_PKG.to_string()))
    }

    /// JS: the `rtype` of a call through `object`.
    pub(super) fn js(&self, object: Node, src: &[u8]) -> Option<String> {
        match object.kind() {
            "identifier" => self.recv.get(&object.start_byte()).cloned(),
            "new_expression" => {
                super::js_new(object).and_then(|c| c.utf8_text(src).ok()).filter(|n| !self.hidden.contains(*n)).map(|n| format!("jt:{n}"))
            }
            "member_expression" => {
                let base = object.child_by_field_name("object")?;
                let prop = object.child_by_field_name("property").filter(|p| p.kind() == "property_identifier")?;
                if base.kind() == "identifier" {
                    return Some(format!("{}.{}", self.recv.get(&base.start_byte())?, text(prop, src)?));
                }
                let this = Some(base).filter(|o| o.kind() == "this")?;
                let class = self.classes.get(*self.this_at.get(&this.start_byte())?)?;
                class.get(prop.utf8_text(src).ok()?).cloned()
            }
            _ => None,
        }
    }
}

fn text(n: Node, src: &[u8]) -> Option<String> {
    n.utf8_text(src).ok().map(str::to_string)
}

fn nearest(anc: &[Node], kinds: &[&str]) -> Option<usize> {
    anc.iter().rev().find(|a| kinds.contains(&a.kind())).map(Node::end_byte)
}

fn go_type_name(t: Node, src: &[u8]) -> Option<String> {
    let t = if t.kind() == "pointer_type" { t.named_child(0)? } else { t };
    match t.kind() {
        "type_identifier" => text(t, src),
        "qualified_type" => {
            Some(format!("{}.{}", text(t.child_by_field_name("package")?, src)?, text(t.child_by_field_name("name")?, src)?))
        }
        "generic_type" => go_type_name(t.child_by_field_name("type")?, src),
        _ => None,
    }
}

/// Go: the type of value `v`, result `i` of `n` when it is a call.
fn composite_type(v: Node<'_>) -> Option<Node<'_>> {
    (v.kind() == "composite_literal").then(|| v.child_by_field_name("type")).flatten()
}

fn go_value(v: Node, i: usize, n: usize, src: &[u8]) -> Option<String> {
    let lit = composite_type;
    let lit = lit(v).or_else(|| {
        (v.kind() == "unary_expression" && v.child_by_field_name("operator").and_then(|o| o.utf8_text(src).ok()) == Some("&"))
            .then(|| v.child_by_field_name("operand").and_then(lit))
            .flatten()
    });
    if let Some(t) = lit {
        return (i == 0 && n == 1)
            .then(|| go_type_name(t, src))
            .flatten()
            .filter(|_| t.kind() != "pointer_type")
            .map(|t| format!("gt:{t}"));
    }
    if v.kind() != "call_expression" {
        return None;
    }
    let f = v.child_by_field_name("function")?;
    let callee = match f.kind() {
        "identifier" => text(f, src)?,
        "selector_expression" => {
            let q = f.child_by_field_name("operand").filter(|o| o.kind() == "identifier")?;
            format!("{}.{}", text(q, src)?, text(f.child_by_field_name("field")?, src)?)
        }
        _ => return None,
    };
    Some(format!("gr:{callee}#{i}/{n}"))
}

/// A parameter of a function type, signature or literal type nested in a function: it names
/// nothing in the function's body.
fn foreign_parameter(fam: Fam, anc: &[Node]) -> bool {
    let (param, fns) = match fam {
        Fam::Go => ("parameter_declaration", GO_FNS),
        Fam::Js => ("required_parameter", JS_FNS),
    };
    let [.., owner, list, p] = anc else { return false };
    let param_kind = p.kind() == param || fam == Fam::Js && p.kind() == "optional_parameter";
    param_kind && !(matches!(list.kind(), "parameter_list" | "formal_parameters") && fns.contains(&owner.kind()))
}

/// Go: the declared type of identifier `n` at its declaration.
fn go_decl(n: Node, anc: &[Node], src: &[u8]) -> Option<Decl> {
    let p = *anc.last()?;
    let up = &anc[..anc.len() - 1];
    let index = |list: Node, kind_ok: &dyn Fn(Node) -> bool| -> Option<(usize, usize)> {
        let mut w = list.walk();
        let names: Vec<Node> = list.named_children(&mut w).filter(|c| kind_ok(*c)).collect();
        Some((names.iter().position(|c| c.id() == n.id())?, names.len()))
    };
    let values = |vals: Option<Node>, i: usize, count: usize| -> Option<String> {
        let vals = vals?;
        let mut w = vals.walk();
        let vs: Vec<Node> = if vals.kind() == "expression_list" { vals.named_children(&mut w).collect() } else { vec![vals] };
        if vs.len() == count {
            go_value(vs[i], 0, 1, src)
        } else if vs.len() == 1 && vs[0].kind() == "call_expression" {
            go_value(vs[0], i, count, src)
        } else {
            None
        }
    };
    let (ty, from, to) = match p.kind() {
        "parameter_declaration" => {
            let t = p.child_by_field_name("type")?;
            (go_type_name(t, src).map(|t| format!("gt:{t}")), p.end_byte(), nearest(up, GO_FNS)?)
        }
        "var_spec" => {
            let ty = match p.child_by_field_name("type") {
                Some(t) => go_type_name(t, src).map(|t| format!("gt:{t}")),
                None => {
                    let (i, count) =
                        index(p, &|c| p.child_by_field_name("value").is_none_or(|v| v.id() != c.id()) && c.kind() == "identifier")?;
                    values(p.child_by_field_name("value"), i, count)
                }
            };
            (ty, p.end_byte(), nearest(up, GO_BLOCKS)?)
        }
        "expression_list" => {
            let g = *up.last()?;
            if g.kind() != "short_var_declaration" || g.child_by_field_name("left").is_none_or(|l| l.id() != p.id()) {
                return None;
            }
            let (i, count) = index(p, &|_| true)?;
            (values(g.child_by_field_name("right"), i, count), g.end_byte(), nearest(&up[..up.len() - 1], GO_BLOCKS)?)
        }
        _ => return None,
    };
    Some(Decl { ty: ty.unwrap_or_else(|| CONFLICT.into()), from, to })
}

/// JS/TS: a type annotation naming a class or interface (`UserService`, `Repo<T>`).
fn js_annot(a: Node, src: &[u8]) -> Option<String> {
    let t = if a.kind() == "type_annotation" { a.named_child(0)? } else { a };
    let name = match t.kind() {
        "type_identifier" => t,
        "generic_type" => t.child_by_field_name("name").filter(|n| n.kind() == "type_identifier")?,
        _ => return None,
    };
    Some(format!("jt:{}", text(name, src)?))
}

/// TypeScript: the class or interface a class field is declared with.
pub(super) fn js_field_type(field: Node, src: &[u8]) -> Option<String> {
    let annotation = field.child_by_field_name("type").filter(|_| field.kind() == "public_field_definition")?;
    js_annot(annotation, src)?.strip_prefix("jt:").map(str::to_string)
}

fn js_new_type(v: Node, src: &[u8]) -> Option<String> {
    super::js_new(v).and_then(|c| text(c, src)).map(|n| format!("jt:{n}"))
}

/// JS/TS: the declared type of identifier `n` at its declaration.
fn js_decl(n: Node, anc: &[Node], src: &[u8]) -> Option<Decl> {
    let p = *anc.last()?;
    let up = &anc[..anc.len() - 1];
    let is = |f: &str| p.child_by_field_name(f).is_some_and(|c| c.id() == n.id());
    let (ty, to) = match p.kind() {
        "required_parameter" | "optional_parameter" if is("pattern") => {
            (p.child_by_field_name("type").and_then(|t| js_annot(t, src)), nearest(up, JS_FNS)?)
        }
        "variable_declarator" if is("name") => {
            // Only a `const` keeps the class it was constructed with; `let` and `var` may be
            // reassigned another.
            let constant = up.last().is_some_and(|d| {
                let mut w = d.walk();
                d.kind() == "lexical_declaration" && d.children(&mut w).any(|c| c.kind() == "const")
            });
            let ty = match p.child_by_field_name("type") {
                Some(t) => js_annot(t, src),
                None => p.child_by_field_name("value").filter(|_| constant).and_then(|v| js_new_type(v, src)),
            };
            (ty, nearest(up, JS_BLOCKS)?)
        }
        _ => return None,
    };
    Some(Decl { ty: ty.unwrap_or_else(|| CONFLICT.into()), from: p.end_byte(), to })
}

/// JS/TS: a class body's instance fields with a declared type: annotated fields, readonly
/// `new`-initialized fields, and constructor parameter properties
/// (`private readonly svc: UserService`).
fn js_fields(body: Node, src: &[u8]) -> HashMap<String, String> {
    let mut out: HashMap<String, String> = HashMap::new();
    let mut add = |name: Option<String>, ty: Option<String>| {
        if let Some(name) = name {
            let ty = ty.unwrap_or_else(|| CONFLICT.into());
            out.entry(name).and_modify(|t| *t = CONFLICT.into()).or_insert(ty);
        }
    };
    let mut w = body.walk();
    for m in body.named_children(&mut w) {
        let mut cw = m.walk();
        let modifiers: Vec<&str> = m.children(&mut cw).map(|c| c.kind()).collect();
        match m.kind() {
            "public_field_definition" if !modifiers.contains(&"static") => {
                let Some(name) = m.child_by_field_name("name").filter(|x| x.kind() == "property_identifier") else { continue };
                let ty = match m.child_by_field_name("type") {
                    Some(t) => js_annot(t, src),
                    None => m.child_by_field_name("value").filter(|_| modifiers.contains(&"readonly")).and_then(|v| js_new_type(v, src)),
                };
                add(text(name, src), ty);
            }
            "method_definition" if m.child_by_field_name("name").and_then(|x| x.utf8_text(src).ok()) == Some("constructor") => {
                let Some(params) = m.child_by_field_name("parameters") else { continue };
                let mut pw = params.walk();
                for prm in params.named_children(&mut pw) {
                    let mut kw = prm.walk();
                    let property =
                        prm.children(&mut kw).any(|c| matches!(c.kind(), "accessibility_modifier" | "readonly" | "override_modifier"));
                    let Some(pat) = prm.child_by_field_name("pattern").filter(|x| x.kind() == "identifier") else { continue };
                    if property {
                        add(text(pat, src), prm.child_by_field_name("type").and_then(|t| js_annot(t, src)));
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// Go: a function's result types (`Name`, `q.Name`, `?` for any other form), or None for a
/// generic function.
pub(super) fn go_results(f: Node, src: &[u8]) -> Option<String> {
    if f.child_by_field_name("type_parameters").is_some() {
        return None;
    }
    let one = |t: Node| go_type_name(t, src).unwrap_or_else(|| CONFLICT.into());
    let Some(r) = f.child_by_field_name("result") else { return Some(String::new()) };
    if r.kind() != "parameter_list" {
        return Some(one(r));
    }
    let mut out = vec![];
    let mut w = r.walk();
    for p in r.named_children(&mut w) {
        let Some(t) = p.child_by_field_name("type") else { return Some(CONFLICT.into()) };
        let mut nw = p.walk();
        let names = p.children_by_field_name("name", &mut nw).count().max(1);
        out.extend(std::iter::repeat_n(one(t), names));
    }
    Some(out.join(","))
}

/// Go: a struct's embedded field types (`Name`, `q.Name`, `?`), comma-joined.
pub(super) fn go_embeds(spec: Node, src: &[u8]) -> Option<String> {
    let st = spec.child_by_field_name("type").filter(|t| t.kind() == "struct_type")?;
    let mut out = vec![];
    let mut w = st.walk();
    for list in st.named_children(&mut w).filter(|c| c.kind() == "field_declaration_list") {
        let mut lw = list.walk();
        for f in list.named_children(&mut lw).filter(|f| f.kind() == "field_declaration" && f.child_by_field_name("name").is_none()) {
            out.push(f.child_by_field_name("type").and_then(|t| go_type_name(t, src)).unwrap_or_else(|| CONFLICT.into()));
        }
    }
    Some(out.join(","))
}

/// What a typed receiver says about a call.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) enum Hit {
    /// This target and ambiguity.
    At(i64, i64),
    /// The type is known but its method is not found: name scoring may at most guess.
    Unproven,
}

/// A symbol as a typed lookup needs it: the candidate and its `meta.t`.
pub(super) type Sym = (Cand, Option<String>);

/// Resolution of typed receivers, with the symbols of each name fetched once.
pub(super) struct TypedRecv<'f> {
    fetch: &'f mut dyn FnMut(&str) -> Vec<Sym>,
    syms: HashMap<String, Vec<Sym>>,
}

fn list(t: &str) -> Vec<&str> {
    if t.is_empty() { vec![] } else { t.split(',').collect() }
}

impl<'f> TypedRecv<'f> {
    pub(super) fn new(fetch: &'f mut dyn FnMut(&str) -> Vec<Sym>) -> Self {
        TypedRecv { fetch, syms: HashMap::new() }
    }

    fn get(&mut self, name: &str) -> &[Sym] {
        if !self.syms.contains_key(name) {
            let v = (self.fetch)(name);
            self.syms.insert(name.to_string(), v);
        }
        &self.syms[name]
    }

    /// The one top-level Go type `name` in a directory `ok` accepts.
    fn go_type(&mut self, name: &str, ok: &dyn Fn(&str) -> bool) -> Option<Sym> {
        let mut it = self.get(name).iter().filter(|(c, _)| {
            c.family == "go" && c.pid == 0 && matches!(c.kind.as_str(), "struct" | "interface" | "type") && ok(dir_of(&c.path))
        });
        let t = it.next()?;
        it.next().is_none().then(|| t.clone())
    }

    /// Go methods `m` declared on type `t` named `tn` (or, for an interface, in it).
    fn go_methods(&mut self, t: &Cand, tn: &str, m: &str) -> Vec<i64> {
        let dir = dir_of(&t.path).to_string();
        self.get(m)
            .iter()
            .filter(|(c, _)| {
                c.family == "go" && c.kind == "method" && c.parent == tn && dir_of(&c.path) == dir && (c.pid == 0 || c.pid == t.id)
            })
            .map(|(c, _)| c.id)
            .collect()
    }

    /// The target of a Go call through a typed receiver, or None to leave it to name scoring.
    pub(super) fn go(&mut self, r: &RefRow, imp: Option<&FileImports>) -> Option<Hit> {
        let t = r.rtype.as_deref()?;
        let (spec, ret) = if let Some(s) = t.strip_prefix("gt:") {
            (s, None)
        } else {
            let (f, at) = t.strip_prefix("gr:")?.split_once('#')?;
            let (i, n) = at.split_once('/')?;
            (f, Some((i.parse::<usize>().ok()?, n.parse::<usize>().ok()?)))
        };
        let (qual, name) = spec.split_once('.').map_or((None, spec), |(q, n)| (Some(q), n));
        let here = dir_of(&r.path).to_string();
        if qual.is_none() && imp.is_some_and(|i| i.go_dot) {
            return None;
        }
        let in_scope = |d: &str| match qual {
            None => d == here,
            Some(q) => imp.is_some_and(|i| i.all.iter().filter(|m| m.qual == q).count() == 1 && i.qualifier_names_dir(q, d)),
        };
        let ty = match ret {
            None => self.go_type(name, &in_scope)?,
            Some((i, n)) => {
                let mut fs = self.get(name).iter().filter(|(c, _)| {
                    c.family == "go" && c.kind == "function" && c.pid == 0 && c.parent.is_empty() && in_scope(dir_of(&c.path))
                });
                let (f, results) = fs.next()?;
                if fs.next().is_some() {
                    return None;
                }
                let results = list(results.as_deref()?);
                let e = results.get(i).filter(|e| results.len() == n && !e.contains('.') && **e != CONFLICT)?.to_string();
                let fdir = dir_of(&f.path).to_string();
                let ty = self.go_type(&e, &|d: &str| d == fdir)?;
                return self.go_member(&ty, &e, &r.name);
            }
        };
        self.go_member(&ty, name, &r.name)
    }

    /// With the receiver's type known, a name-based pick is never certain.
    fn go_member(&mut self, (t, embeds): &Sym, tn: &str, m: &str) -> Option<Hit> {
        let own = self.go_methods(t, tn, m);
        if let Some(&first) = own.first() {
            return Some(Hit::At(first, if own.len() == 1 { 0 } else { own.len() as i64 }));
        }
        if self.get(m).iter().any(|(c, _)| c.kind == FIELD && c.pid == t.id) {
            return Some(Hit::At(0, 0));
        }
        let Some(embeds) = embeds.as_deref().filter(|_| t.kind == "struct").map(list) else { return Some(Hit::Unproven) };
        if let [e] = embeds[..]
            && !e.contains('.')
            && e != CONFLICT
        {
            let dir = dir_of(&t.path).to_string();
            if let Some(s) = self.go_type(e, &|d: &str| d == dir) {
                let promoted = self.go_methods(&s.0, e, m);
                if let [p] = promoted[..] {
                    return Some(Hit::At(p, 0));
                }
            }
            return Some(Hit::Unproven);
        }
        let lasts: HashSet<&str> = embeds.iter().map(|e| e.rsplit('.').next().unwrap_or(e)).collect();
        let hits: Vec<i64> = self
            .get(m)
            .iter()
            .filter(|(c, _)| c.family == "go" && c.kind == "method" && lasts.contains(c.parent.as_str()))
            .map(|(c, _)| c.id)
            .collect();
        Some(hits.first().map_or(Hit::Unproven, |&h| Hit::At(h, hits.len() as i64)))
    }
}

/// JS/TS: the target of a call through a receiver typed `jt:Name`: the class's own method in
/// the file or in the relative module `Name` is imported from, always a guess (a subclass may
/// override it, and types are structural). A class from a bare specifier (a package, a path
/// alias) is left to name scoring.
pub(super) fn js(r: &RefRow, cands: &[Cand], imp: Option<&FileImports>) -> Option<Hit> {
    let name = r.rtype.as_deref()?.strip_prefix("jt:")?;
    let hits: Vec<i64> = cands
        .iter()
        .filter(|s| s.family == "js" && s.kind == "method" && s.parent == name)
        .filter(|s| s.path == r.path || imp.and_then(|i| i.source("js", name, &r.path, s)) == Some(Source::Match))
        .map(|s| s.id)
        .collect();
    hits.first().map(|&h| Hit::At(h, hits.len() as i64))
}

/// The target of a call through a field of a typed receiver (`jt:Owner.field`): the method of the
/// class the field is declared with. It stays a guess for the reasons [`js`] gives.
fn js_field(r: &RefRow, fetch: &mut dyn FnMut(&str) -> Vec<Sym>, cands: &[Cand], imp: Option<&FileImports>) -> Option<Hit> {
    let (owner, field) = r.rtype.as_deref()?.strip_prefix("jt:")?.split_once('.')?;
    let near = |path: &str, s: &Cand| path == r.path || imp.and_then(|i| i.source("js", owner, &r.path, s)) == Some(Source::Match);
    let mut fields = fetch(field)
        .into_iter()
        .filter(|(c, _)| c.family == "js" && c.kind == FIELD && c.parent == owner && near(&c.path, c))
        .filter_map(|(c, class)| Some((c.path, class?)));
    let (Some((path, class)), None) = (fields.next(), fields.next()) else { return None };
    let methods = || cands.iter().filter(|s| s.family == "js" && s.kind == "method" && s.parent == class);
    let own: Vec<&Cand> = methods().filter(|s| s.path == path).collect();
    let hits = if own.is_empty() { methods().collect() } else { own };
    if let [only] = hits[..] { Some(Hit::At(only.id, 1)) } else { None }
}

/// The targets of every typed call among `refs`, by index.
pub(super) fn targets(
    tx: &Connection,
    pid: i64,
    refs: &[RefRow],
    cands: &HashMap<String, Vec<Cand>>,
    imports: &HashMap<String, FileImports>,
) -> Result<HashMap<usize, Hit>> {
    let mut out = HashMap::new();
    let has = |r: &RefRow, p: &[&str]| r.kind == "call" && r.rtype.as_deref().is_some_and(|t| p.iter().any(|p| t.starts_with(p)));
    let go: Vec<usize> = refs.iter().enumerate().filter(|(_, r)| has(r, &["gt:", "gr:"]) && r.path.ends_with(".go")).map(|x| x.0).collect();
    if !go.is_empty() {
        let mut q = tx.prepare_cached(&format!(
            "SELECT {CAND_COLS} FROM node WHERE project_id = ?1 AND kind = 'symbol' AND name = ?2 COLLATE NOCASE AND source = 'treesitter'"
        ))?;
        let mut fetch = |n: &str| -> Vec<Sym> {
            q.query_map(params![pid, n], map_cand)
                .map(|it| it.flatten().filter(|(name, ..)| name == n).map(|(_, c, ty, _)| (c, ty)).collect())
                .unwrap_or_default()
        };
        let mut tr = TypedRecv::new(&mut fetch);
        for i in go {
            if let Some(x) = tr.go(&refs[i], imports.get(&refs[i].path)) {
                out.insert(i, x);
            }
        }
    }
    let mut q = tx.prepare_cached(&format!(
        "SELECT {CAND_COLS} FROM node WHERE project_id = ?1 AND kind = 'symbol' AND name = ?2 COLLATE NOCASE AND source = 'treesitter'"
    ))?;
    let mut known: HashMap<String, Vec<Sym>> = HashMap::new();
    let mut fetch = |n: &str| -> Vec<Sym> {
        if let Some(symbols) = known.get(n) {
            return symbols.clone();
        }
        let symbols: Vec<Sym> = q
            .query_map(params![pid, n], map_cand)
            .map(|it| it.flatten().filter(|(name, ..)| name == n).map(|(_, c, ty, _)| (c, ty)).collect())
            .unwrap_or_default();
        known.insert(n.to_string(), symbols.clone());
        symbols
    };
    for (i, r) in refs.iter().enumerate() {
        let js_file = crate::lang::for_path(&r.path).is_some_and(|l| l.family == "js");
        if js_file
            && has(r, &["jt:"])
            && !js_local_proof(r.via.as_deref())
            && js_import_marker(r.via.as_deref()).is_none()
            && let cands = cands.get(&r.name).map(Vec::as_slice).unwrap_or(&[])
            && let imports = imports.get(&r.path)
            && let Some(x) = js(r, cands, imports).or_else(|| js_field(r, &mut fetch, cands, imports))
        {
            out.insert(i, x);
        }
    }
    Ok(out)
}

/// Typed calls a scoped resolution re-scores besides the changed files and names: those whose
/// type or constructor is a changed name, a struct embedding one, or a function returning such
/// a struct.
pub(super) fn rescope(tx: &Connection, pid: i64, paths: &HashSet<String>, names: &HashSet<String>) -> Result<Vec<i64>> {
    let fam = |f: &str| paths.iter().any(|p| crate::lang::for_path(p).is_some_and(|l| l.family == f));
    let (go, js) = (fam("go"), fam("js"));
    if !go && !js {
        return Ok(vec![]);
    }
    let mut hit: HashSet<String> = names.clone();
    let mut ranges = vec![];
    if go {
        ranges.extend([("gt:", "gt;"), ("gr:", "gr;")]);
        let mut q = tx.prepare_cached(
            "SELECT name, json_extract(meta,'$.k'), json_extract(meta,'$.t') FROM node
             WHERE project_id = ?1 AND kind = 'symbol' AND source = 'treesitter' AND lang = 'go' AND json_extract(meta,'$.t') IS NOT NULL",
        )?;
        let typed: Vec<(String, String, String)> =
            q.query_map([pid], |r| Ok((r.get(0)?, r.get::<_, Option<String>>(1)?.unwrap_or_default(), r.get(2)?)))?.flatten().collect();
        for kind in ["struct", "function"] {
            let more: Vec<String> = typed
                .iter()
                .filter(|(_, k, t)| k == kind && list(t).iter().any(|e| hit.contains(e.rsplit('.').next().unwrap_or(e))))
                .map(|(n, ..)| n.clone())
                .collect();
            hit.extend(more);
        }
    }
    if js {
        ranges.push(("jt:", "jt;"));
    }
    let mut q =
        tx.prepare_cached("SELECT rowid, rtype FROM ts_ref WHERE project_id = ?1 AND rtype IS NOT NULL AND rtype >= ?2 AND rtype < ?3")?;
    let mut out = vec![];
    for (lo, hi) in ranges {
        for (id, t) in q.query_map(params![pid, lo, hi], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?.flatten() {
            let spec = t[3..].split('#').next().unwrap_or("");
            if hit.contains(spec.rsplit('.').next().unwrap_or(spec)) {
                out.push(id);
            }
        }
    }
    Ok(out)
}

/// An import: its path, the name the file uses for it, and whether that name is an alias. Without
/// one it is the path's last segment, which the package need not be called.
type GoImport = (String, String, bool);

/// A definition's file, and whether the package itself declares it.
type GoTarget = (String, bool);

/// What the proofs of Go calls read, each thing once: module files, each file's imports and
/// package clause, and each target.
#[derive(Default)]
pub(crate) struct GoMods {
    modules: crate::gomodules::Modules,
    imports: HashMap<(i64, String), Vec<GoImport>>,
    targets: HashMap<i64, Option<GoTarget>>,
    clauses: HashMap<(i64, String), Option<(String, String)>>,
    factories: HashMap<(i64, String, String), Option<String>>,
    fields: HashMap<(i64, String, String, String), Option<GoField>>,
}

/// The file that declares a struct field, and the field's type as written there.
type GoField = (String, String);

/// The type of field `name` in the struct `owner` a Go file declares.
fn go_field_type(root: Node, owner: &str, name: &str, src: &[u8]) -> Option<String> {
    let mut w = root.walk();
    let specs = root.named_children(&mut w).filter(|n| n.kind() == "type_declaration").flat_map(|d| {
        let mut w = d.walk();
        d.named_children(&mut w).collect::<Vec<_>>()
    });
    let named = |n: Node, want: &str| text(n, src).as_deref() == Some(want);
    let spec = specs.into_iter().find(|s| s.child_by_field_name("name").is_some_and(|n| named(n, owner)))?;
    let fields = spec.child_by_field_name("type").filter(|t| t.kind() == "struct_type")?.named_child(0)?;
    let mut w = fields.walk();
    let declared = fields.named_children(&mut w).find_map(|f| {
        let ty = f.child_by_field_name("type")?;
        let mut w = f.walk();
        let mut names = f.children_by_field_name("name", &mut w).peekable();
        let embedded = names.peek().is_none();
        let spec = go_type_name(ty, src);
        let hit = names.any(|n| named(n, name)) || embedded && spec.as_deref().is_some_and(|t| t.rsplit('.').next() == Some(name));
        hit.then_some(spec)
    })??;
    let generic = spec.child_by_field_name("type_parameters").and_then(|p| text(p, src));
    let param = generic.is_some_and(|g| g.split(|c: char| !c.is_alphanumeric() && c != '_').any(|p| p == declared));
    (!param).then_some(declared)
}

/// The name in a Go file's package clause, and the build constraint lines above it.
pub(super) fn go_clause(source: &str) -> Option<(String, String)> {
    let mut rest = source.trim_start_matches('\u{feff}').trim_start();
    loop {
        rest = if rest.starts_with("//") {
            rest.split_once('\n')?.1
        } else if rest.starts_with("/*") {
            rest.split_once("*/")?.1
        } else {
            let name = rest.strip_prefix("package")?.trim_start();
            let name = name.split(|c: char| !c.is_alphanumeric() && c != '_').next().filter(|name| !name.is_empty())?;
            let above = source[..source.len() - rest.len()].lines().map(str::trim);
            let limits: Vec<&str> = above.filter(|line| line.contains("go:build") || line.contains("+build")).collect();
            return Some((name.to_string(), limits.join("\n")));
        }
        .trim_start();
    }
}

/// Whether the package that `path` sees can hold `target`: test files are part of their own tests only.
pub(super) fn sees_test_file(path: &str, target: &str) -> bool {
    !target.ends_with("_test.go") || path.ends_with("_test.go") && dir_of(path) == dir_of(target)
}

impl GoMods {
    fn clause(&mut self, db: &Connection, root: &std::path::Path, pid: i64, path: &str) -> Option<(String, String)> {
        self.clauses
            .entry((pid, path.to_string()))
            .or_insert_with(|| go_clause(&String::from_utf8(crate::tsjs::indexed_source(db, root, pid, path)?).ok()?))
            .clone()
    }

    fn package(&mut self, db: &Connection, root: &std::path::Path, pid: i64, path: &str) -> Option<String> {
        self.clause(db, root, pid, path).map(|(name, _)| name)
    }

    /// Whether every build with the Go file `path` that has the package of `target` has that file
    /// too. Without it, another file can give the name to something else.
    fn built_together(&mut self, db: &Connection, root: &std::path::Path, pid: i64, path: &str, target: &str) -> bool {
        if path == target {
            return true;
        }
        let limits = self.limits(db, root, pid, target);
        sees_test_file(path, target)
            && limits.is_some()
            && (limits == Some((vec![], String::new())) || limits == self.limits(db, root, pid, path))
    }

    fn limits(&mut self, db: &Connection, root: &std::path::Path, pid: i64, path: &str) -> Option<(Vec<String>, String)> {
        let names = crate::tscode::go_build::file_name_limits(path).into_iter().map(str::to_string).collect();
        Some((names, self.clause(db, root, pid, path)?.1))
    }

    /// Whether the call in `path`, a file of every build, reaches one of the functions that share the
    /// name of `dst` in its package, when `changed` holds for all of them.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn reaches_changed(
        &mut self,
        db: &Connection,
        root: &std::path::Path,
        pid: i64,
        path: &str,
        dst: i64,
        via: Option<&str>,
        rtype: Option<&str>,
        amb: i64,
        changed: impl Fn(i64) -> bool,
    ) -> bool {
        let Some((target, declared)) = self.target(db, dst) else { return false };
        // Among several candidates only the package decides, and only for its functions.
        if amb > 0 && !(declared && rtype.is_none_or(|rtype| rtype == GO_PKG))
            || !sees_test_file(path, &target)
            || self.limits(db, root, pid, path) != Some((vec![], String::new()))
            || !self.binds(db, root, pid, path, dst, via, rtype)
        {
            return false;
        }
        let variants = db
            .prepare_cached(
                "SELECT o.id, o.path FROM node t JOIN node o ON o.project_id = t.project_id AND o.name = t.name AND o.lang = 'go'
                 AND COALESCE(json_extract(o.meta,'$.parent'),'') = COALESCE(json_extract(t.meta,'$.parent'),'')
                 WHERE t.id = ?1 AND o.kind = 'symbol' AND o.source = 'treesitter'",
            )
            .and_then(|mut q| {
                q.query_map([dst], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?.collect::<rusqlite::Result<Vec<_>>>()
            });
        variants.is_ok_and(|all| {
            all.into_iter()
                .all(|(id, file)| dir_of(&file) != dir_of(&target) || changed(id) || !self.same_package(db, root, pid, &target, &file))
        })
    }

    fn factory_path(&mut self, db: &Connection, pid: i64, dir: &str, name: &str) -> Option<String> {
        self.factories
            .entry((pid, dir.to_string(), name.to_string()))
            .or_insert_with(|| {
                let mut q = db
                    .prepare_cached(
                        "SELECT path FROM node WHERE project_id = ?1 AND kind = 'symbol' AND source = 'treesitter'
                     AND name = ?2 AND lang = 'go' AND json_extract(meta,'$.k') = 'function'
                     AND COALESCE(json_extract(meta,'$.parent'),'') = ''",
                    )
                    .ok()?;
                let mut paths =
                    q.query_map(params![pid, name], |r| r.get::<_, String>(0)).ok()?.flatten().filter(|path| dir_of(path) == dir);
                let path = paths.next()?;
                paths.next().is_none().then_some(path)
            })
            .clone()
    }

    /// The imports file `path` may call `qualifier`.
    fn imports_named(&mut self, db: &Connection, pid: i64, path: &str, qualifier: &str) -> Vec<GoImport> {
        let imports = self.imports.entry((pid, path.to_string())).or_insert_with(|| {
            db.prepare_cached("SELECT name, via FROM ts_ref WHERE project_id = ?1 AND path = ?2 AND kind = 'import'")
                .and_then(|mut s| {
                    s.query_map(params![pid, path], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)))?.collect()
                })
                .unwrap_or_else(|_| vec![])
                .into_iter()
                .map(|(name, via)| {
                    let i = super::Import::parse(&name);
                    let alias = via.filter(|a| !a.is_empty());
                    let aliased = alias.is_some();
                    (i.raw, alias.unwrap_or(i.last), aliased)
                })
                .collect()
        });
        imports.iter().filter(|(_, name, _)| name == qualifier).cloned().collect()
    }

    fn target(&mut self, db: &Connection, id: i64) -> Option<GoTarget> {
        self.targets
            .entry(id)
            .or_insert_with(|| {
                db.query_row(
                    "SELECT path, COALESCE(json_extract(meta,'$.pid'),0) = 0 AND COALESCE(json_extract(meta,'$.parent'),'') = ''
                     FROM node WHERE id = ?1",
                    [id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .ok()
            })
            .clone()
    }

    fn exports(&self, db: &Connection, id: i64) -> bool {
        let name = db.query_row("SELECT name FROM node WHERE id = ?1", [id], |r| r.get::<_, String>(0));
        name.is_ok_and(|name| name.starts_with(char::is_uppercase))
    }

    /// Whether the one import that `path` calls `name` is the package in `dir`.
    fn imports_directory(&mut self, db: &Connection, root: &std::path::Path, pid: i64, path: &str, name: &str, dir: &str) -> bool {
        let imports = self.imports_named(db, pid, path, name);
        let [(import, ..)] = &imports[..] else { return false };
        self.modules.directory(root, dir_of(path), import).as_deref() == Some(dir)
    }

    /// Whether `qualifier` in `path` is the package of the file `target`.
    fn qualifies(&mut self, db: &Connection, root: &std::path::Path, pid: i64, path: &str, qualifier: &str, target: &str) -> bool {
        let named = self.imports_named(db, pid, path, qualifier);
        if !named.iter().any(|(_, _, aliased)| *aliased) && self.package(db, root, pid, target).as_deref() != Some(qualifier) {
            return false;
        }
        if !named.is_empty() {
            return self.imports_directory(db, root, pid, path, qualifier, dir_of(target));
        }
        // The package's own name is not always the last part of its import path.
        let imports = &self.imports[&(pid, path.to_string())];
        let modules = &mut self.modules;
        imports
            .iter()
            .any(|(import, _, aliased)| !aliased && modules.directory(root, dir_of(path), import).as_deref() == Some(dir_of(target)))
    }

    fn same_package(&mut self, db: &Connection, root: &std::path::Path, pid: i64, path: &str, target: &str) -> bool {
        path == target
            || dir_of(path) == dir_of(target)
                && self.package(db, root, pid, path).is_some_and(|own| self.package(db, root, pid, target).as_ref() == Some(&own))
    }

    /// Check the live files behind a Go call: a bare name is one its own package declares or a
    /// dot import brings in, and a qualifier is an import whose path leads to the target.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn call_proven(
        &mut self,
        db: &Connection,
        root: &std::path::Path,
        pid: i64,
        path: &str,
        dst: i64,
        via: Option<&str>,
        rtype: Option<&str>,
    ) -> bool {
        let Some((target, _)) = self.target(db, dst) else { return false };
        self.built_together(db, root, pid, path, &target) && self.binds(db, root, pid, path, dst, via, rtype)
    }

    /// Whether the call leads to the package and type of `dst`, in builds that have its file.
    #[allow(clippy::too_many_arguments)]
    fn binds(
        &mut self,
        db: &Connection,
        root: &std::path::Path,
        pid: i64,
        path: &str,
        dst: i64,
        via: Option<&str>,
        rtype: Option<&str>,
    ) -> bool {
        let Some((target, declared)) = self.target(db, dst) else { return false };
        let Some(rtype) = rtype else {
            return via.is_none()
                && declared
                && (self.same_package(db, root, pid, path, &target)
                    || self.exports(db, dst) && self.imports_directory(db, root, pid, path, ".", dir_of(&target)));
        };
        if rtype == GO_PKG {
            return declared && via.is_some_and(|qualifier| self.qualifies(db, root, pid, path, qualifier, &target));
        }
        if let Some((owner, field)) = rtype.strip_prefix("gf:").and_then(|t| t.split_once('|')) {
            return self.field_call_proven(db, root, pid, path, dst, owner, field);
        }
        let Some(spec) = rtype.strip_prefix("gt:").or_else(|| rtype.strip_prefix("gr:")) else { return false };
        let (binding, result) = spec.split_once('#').map_or((spec, None), |(name, result)| (name, Some(result)));
        let (qualifier, name) = binding.split_once('.').map_or((None, binding), |(q, name)| (Some(q), name));
        if result.is_some() {
            let Some(factory) = self.factory_path(db, pid, dir_of(&target), name) else { return false };
            if !self.same_package(db, root, pid, &factory, &target) {
                return false;
            }
        }
        match qualifier {
            None => self.same_package(db, root, pid, path, &target),
            Some(qualifier) => self.qualifies(db, root, pid, path, qualifier, &target),
        }
    }

    /// Go: `x.field.F()` with `x` of struct type `owner`: the field's declared type holds `dst`.
    #[allow(clippy::too_many_arguments)]
    fn field_call_proven(
        &mut self,
        db: &Connection,
        root: &std::path::Path,
        pid: i64,
        path: &str,
        dst: i64,
        owner: &str,
        field: &str,
    ) -> bool {
        let key = (pid, path.to_string(), owner.to_string(), field.to_string());
        if !self.fields.contains_key(&key) {
            let found = self.field(db, root, pid, path, owner, field);
            self.fields.insert(key.clone(), found);
        }
        let Some((file, ty)) = self.fields[&key].clone() else { return false };
        let holder: Option<String> =
            db.query_row("SELECT json_extract(meta,'$.parent') FROM node WHERE id = ?1", [dst], |r| r.get(0)).ok().flatten();
        holder.as_deref() == ty.rsplit('.').next() && self.call_proven(db, root, pid, &file, dst, None, Some(&format!("gt:{ty}")))
    }

    fn field(&mut self, db: &Connection, root: &std::path::Path, pid: i64, path: &str, owner: &str, field: &str) -> Option<GoField> {
        let name = owner.rsplit('.').next().unwrap_or(owner);
        let owners: Vec<(i64, String)> = db
            .prepare_cached(
                "SELECT id, path FROM node WHERE project_id = ?1 AND kind = 'symbol' AND source = 'treesitter' AND name = ?2
                 AND lang = 'go' AND json_extract(meta,'$.k') = 'struct' AND COALESCE(json_extract(meta,'$.parent'),'') = ''",
            )
            .and_then(|mut q| q.query_map(params![pid, name], |r| Ok((r.get(0)?, r.get(1)?)))?.collect())
            .ok()?;
        let mut here = owners.into_iter().filter(|(id, _)| self.call_proven(db, root, pid, path, *id, None, Some(&format!("gt:{owner}"))));
        let (_, file) = here.next()?;
        if here.next().is_some() {
            return None;
        }
        let source = crate::tsjs::indexed_source(db, root, pid, &file)?;
        let mut parser = tree_sitter::Parser::new();
        parser.set_language(&crate::lang::for_path(&file)?.language()).ok()?;
        let tree = parser.parse(&source, None)?;
        let ty = go_field_type(tree.root_node(), name, field, &source)?;
        Some((file, ty))
    }
}
