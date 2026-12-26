//! What the source of a Java, Kotlin, Scala, C#, Swift, Dart, PHP, Ruby, Objective-C or Lua file
//! says about the object of each call, kept as the call's `rtype`:
//! `st:T` a receiver of declared or constructed type `T`, or the type itself (`T.f()`);
//! `su:T` the parent of the enclosing type `T` (`super.f()`);
//! `sb:A|B` a bare or `this` call inside type `A` inside type `B`, where `<S` is an anonymous
//! class of `S`, `=S` an extension of `S` and `?` a block whose object is unknown;
//! `lt:M` Lua's table `M` of the same file, `lr:a.b` the module `a.b`.
//! In languages with overloads `#N` follows: the number of arguments.
//! [`crate::staticproof`] tells which of them prove a call's target.

use std::collections::{HashMap, HashSet};
use tree_sitter::Node;

/// Languages whose certain calls need this evidence.
pub(crate) fn applies(lang: &str) -> bool {
    matches!(lang, "java" | "kotlin" | "scala" | "csharp" | "swift" | "dart" | "php" | "ruby" | "objc" | "lua")
}

/// The evidence of a file's calls by the start byte of the called name, and the supertypes a
/// type names by the start byte of the type's name.
#[derive(Default)]
pub(crate) struct Evidence {
    pub calls: HashMap<usize, String>,
    pub supers: HashMap<usize, String>,
    /// The number of arguments a function takes, least and most, by the start byte of its name.
    pub arity: HashMap<usize, Arity>,
}

/// The fewest and the most arguments a function takes.
pub(crate) type Arity = (usize, Option<usize>);

pub(crate) fn takes(arity: Arity, n: usize) -> bool {
    arity.0 <= n && arity.1.is_none_or(|most| n <= most)
}

/// `meta.ar`: `1-2`, or `1-` without a limit.
pub(crate) fn read_arity(text: &str) -> Option<Arity> {
    let (least, most) = text.split_once('-')?;
    Some((least.parse().ok()?, if most.is_empty() { None } else { Some(most.parse().ok()?) }))
}

/// A call's evidence and its number of arguments.
pub(crate) fn split_count(rtype: &str) -> (&str, Option<usize>) {
    rtype.split_once('#').map_or((rtype, None), |(e, n)| (e, n.parse().ok()))
}

pub(crate) fn extract(lang: &str, root: Node, src: &[u8]) -> Evidence {
    if lang == "lua" {
        return Evidence { calls: lua(root, src), ..Default::default() };
    }
    let mut walk = Walk { lang, src, ctxs: vec![Ctx::default()], calls: vec![], supers: HashMap::new(), arity: HashMap::new() };
    let mut stack = vec![(root, 0)];
    while let Some((n, ctx)) = stack.pop() {
        let ctx = walk.enter(n, ctx);
        walk.bind(n, ctx);
        walk.call(n, ctx);
        walk.parameters(n);
        let mut w = n.walk();
        let children: Vec<Node> = n.named_children(&mut w).collect();
        stack.extend(children.into_iter().rev().map(|c| (c, ctx)));
    }
    let mut calls = HashMap::new();
    for (at, recv, ctx, args) in std::mem::take(&mut walk.calls) {
        let evidence = match (walk.evidence(&recv, ctx), args) {
            (Some(e), Some(n)) => Some(format!("{e}#{n}")),
            (None, Some(n)) if matches!(recv, Recv::Own | Recv::Bare(_)) => Some(format!("sb:#{n}")),
            (e, _) => e,
        };
        if let Some(e) = evidence {
            calls.entry(at).or_insert(e);
        }
    }
    Evidence { calls, supers: walk.supers, arity: walk.arity }
}

/// The object a call goes through.
enum Recv {
    /// None: a bare call, or one through `this`.
    Own,
    /// A bare call of a name that a variable can have too.
    Bare(String),
    /// `this@Outer`, `Outer.this`.
    Outer(String),
    Super,
    Type(String),
    Var(String),
    /// `this.name`.
    Field(String),
    /// Ruby: a plain name, a bare call unless it is a variable.
    Name(String),
}

#[derive(Default, PartialEq)]
enum Kind {
    #[default]
    File,
    Type,
    /// A function, closure or property body; `closed` hides the variables around it (PHP, Ruby).
    Func {
        closed: bool,
    },
    /// A block that may run with another object as `this`.
    Unknown,
}

#[derive(Default)]
struct Ctx {
    kind: Kind,
    up: usize,
    /// The element this context adds to an `sb:` chain.
    chain: Option<String>,
    /// Variables, with the one type all declarations of the name in this context agree on.
    vars: HashMap<String, Option<String>>,
    type_params: HashSet<String>,
}

struct Walk<'s> {
    lang: &'s str,
    src: &'s [u8],
    ctxs: Vec<Ctx>,
    calls: Vec<(usize, Recv, usize, Option<usize>)>,
    supers: HashMap<usize, String>,
    arity: HashMap<usize, Arity>,
}

fn kids(n: Node) -> Vec<Node> {
    let mut w = n.walk();
    n.named_children(&mut w).collect()
}

fn child<'t>(n: Node<'t>, kind: &str) -> Option<Node<'t>> {
    kids(n).into_iter().find(|c| c.kind() == kind)
}

fn field<'t>(n: Node<'t>, name: &str) -> Option<Node<'t>> {
    n.child_by_field_name(name)
}

fn upper(name: &str) -> bool {
    name.trim_start_matches('_').starts_with(|c: char| c.is_uppercase())
}

fn is_type_node(kind: &str) -> bool {
    matches!(
        kind,
        "type_identifier"
            | "scoped_type_identifier"
            | "stable_type_identifier"
            | "generic_type"
            | "array_type"
            | "integral_type"
            | "floating_point_type"
            | "boolean_type"
            | "void_type"
            | "user_type"
            | "nullable_type"
            | "optional_type"
            | "function_type"
            | "named_type"
            | "union_type"
            | "type"
    )
}

/// Kotlin functions whose lambda keeps the `this` around it, or runs on a coroutine scope or
/// builder whose members no project function is mistaken for.
const KOTLIN_PLAIN: &str = "let also forEach forEachIndexed map mapIndexed mapNotNull mapValues mapKeys flatMap filter filterNot any all none \
    count sumOf first firstOrNull last lastOrNull find single associate associateBy associateWith groupBy sortedBy sortedByDescending maxBy minBy \
    fold reduce onEach takeIf takeUnless takeWhile dropWhile partition repeat lazy use synchronized withLock runCatching getOrElse getOrPut onSuccess \
    onFailure require check requireNotNull checkNotNull thread measureTimeMillis runBlocking runTest coroutineScope supervisorScope launch async \
    withContext withTimeout withTimeoutOrNull collect assertFailsWith assertFails assertThrows";

/// Ruby methods whose block keeps the `self` around it.
const RUBY_PLAIN: &str = "each each_with_index each_with_object each_pair each_key each_value each_slice each_cons each_line each_char map map! \
    flat_map collect select select! filter reject reject! any? all? none? count find detect find_index inject reduce sum sort_by sort_by! min_by \
    max_by group_by partition times upto downto step loop tap then fetch delete_if keep_if open synchronize lambda proc catch assert_raises \
    assert_raise assert_nothing_raised raise_error transform_values transform_keys zip cycle new_thread gsub gsub! sub sub! delete index sort uniq";

fn listed(list: &str, name: &str) -> bool {
    list.split_whitespace().any(|x| x == name)
}

impl<'s> Walk<'s> {
    fn text(&self, n: Node) -> &'s str {
        n.utf8_text(self.src).unwrap_or("")
    }

    fn push(&mut self, up: usize, kind: Kind, chain: Option<String>) -> usize {
        self.ctxs.push(Ctx { kind, up, chain, ..Default::default() });
        self.ctxs.len() - 1
    }

    /// The type a type node names, with its qualifier (`a.b.Foo`). None for arrays, functions,
    /// unions and types the language infers.
    fn ty(&self, n: Node) -> Option<String> {
        match n.kind() {
            "nullable_type" | "optional_type" | "lazy_parameter_type" | "parenthesized_type" | "type_name" | "typedefed_specifier" => {
                kids(n).into_iter().find_map(|c| self.ty(c))
            }
            "implicit_type" | "array_type" | "function_type" | "union_type" | "intersection_type" | "tuple_type" | "record_type"
            | "predefined_type" | "primitive_type" => None,
            _ => {
                let t = self.text(n);
                let t = t
                    .split_once(['<', '['])
                    .map_or(t, |(head, tail)| if tail.ends_with(['>', ']']) || tail.ends_with('?') { head } else { "" });
                let t = t.trim().trim_end_matches(['?', '!', '*']).trim_start_matches("any ").trim_start_matches("some ").trim();
                let t = t.trim_start_matches('\\').replace("::", ".").replace('\\', ".");
                let ok = !t.is_empty()
                    && t.len() <= 200
                    && t.split('.').all(|s| !s.is_empty() && s.chars().all(|c| c.is_alphanumeric() || c == '_'));
                (ok && !matches!(
                    t.as_str(),
                    "var" | "dynamic" | "id" | "Any" | "AnyObject" | "mixed" | "object" | "self" | "static" | "instancetype"
                ))
                .then_some(t)
            }
        }
    }

    /// The type a constructor call makes (`new Foo()`, `Foo()`, `Foo.new`, `[[Foo alloc] init]`).
    fn made(&self, n: Node) -> Option<String> {
        let first = || n.named_child(0);
        match (self.lang, n.kind()) {
            (_, "parenthesized_expression") => self.made(first()?),
            ("java" | "csharp", "object_creation_expression") => self.ty(field(n, "type")?),
            ("php", "object_creation_expression") => {
                first().filter(|c| matches!(c.kind(), "name" | "qualified_name")).and_then(|c| self.ty(c))
            }
            ("scala", "instance_expression") => {
                kids(n).into_iter().find(|c| is_type_node(c.kind()) || c.kind() == "stable_type_identifier").and_then(|c| self.ty(c))
            }
            ("dart", "new_expression" | "const_object_expression") => self.ty(field(n, "type").or_else(|| child(n, "type"))?),
            ("dart", "call_expression") => {
                field(n, "function").filter(|f| f.kind() == "identifier").map(|f| self.text(f)).filter(|t| upper(t)).map(str::to_string)
            }
            ("kotlin" | "swift", "call_expression") => first()
                .filter(|f| matches!(f.kind(), "identifier" | "simple_identifier"))
                .map(|f| self.text(f))
                .filter(|t| upper(t))
                .map(str::to_string),
            ("ruby", "call") => {
                let r = field(n, "receiver").filter(|r| matches!(r.kind(), "constant" | "scope_resolution"))?;
                (self.text(field(n, "method")?) == "new").then(|| self.ty(r)).flatten().map(|t| format!("{t}.new"))
            }
            ("objc", "message_expression") => {
                let (r, m) = (field(n, "receiver")?, self.text(field(n, "method")?));
                if matches!(m, "alloc" | "new") && r.kind() == "identifier" && upper(self.text(r)) {
                    return self.ty(r);
                }
                m.starts_with("init").then(|| self.made(r)).flatten()
            }
            _ => None,
        }
    }

    fn enter(&mut self, n: Node, up: usize) -> usize {
        let named = |n: Node, w: &Self| {
            field(n, "name")
                .or_else(|| kids(n).into_iter().find(|c| matches!(c.kind(), "identifier" | "type_identifier" | "name" | "constant")))
                .map(|c| (c.start_byte(), w.text(c).to_string()))
        };
        let func = |closed| Kind::Func { closed };
        let is_type = matches!(
            (self.lang, n.kind()),
            (
                "java",
                "class_declaration" | "interface_declaration" | "enum_declaration" | "record_declaration" | "annotation_type_declaration",
            ) | ("kotlin", "class_declaration" | "object_declaration" | "companion_object")
                | ("scala", "class_definition" | "object_definition" | "trait_definition" | "enum_definition")
                | (
                    "csharp",
                    "class_declaration" | "struct_declaration" | "record_declaration" | "interface_declaration" | "enum_declaration",
                )
                | ("swift", "class_declaration" | "protocol_declaration")
                | ("dart", "class_declaration" | "mixin_declaration" | "enum_declaration" | "extension_type_declaration")
                | ("php", "class_declaration" | "interface_declaration" | "trait_declaration" | "enum_declaration")
                | ("ruby", "class" | "module")
                | ("objc", "class_interface" | "class_implementation" | "protocol_declaration")
        );
        if is_type {
            let (at, name) = named(n, self).unwrap_or((n.start_byte(), "Companion".into()));
            let name = name.replace("::", ".");
            // Dart `extension type E._(..)`: the constructor is part of the name.
            let name = if self.lang == "dart" { name.split('.').next().unwrap_or("").to_string() } else { name };
            let extension = self.lang == "swift" && n.child(0).is_some_and(|_| field(n, "name").is_some_and(|x| x.kind() == "user_type"));
            let last = name.split('<').next().unwrap_or("").rsplit('.').next().unwrap_or("").trim().to_string();
            let supers = self.supertypes(n);
            if !supers.is_empty() && !extension {
                self.supers.insert(at, supers.join("|"));
            }
            let ctx = self.push(up, Kind::Type, Some(if extension { format!("={last}") } else { last }));
            self.type_params(n, ctx);
            return ctx;
        }
        match (self.lang, n.kind()) {
            ("java", "class_body") if n.parent().is_some_and(|p| matches!(p.kind(), "object_creation_expression" | "enum_constant")) => {
                let base = n.parent().and_then(|p| field(p, "type")).and_then(|t| self.ty(t));
                self.push(up, Kind::Type, Some(base.map_or("?".into(), |b| format!("<{b}"))))
            }
            ("kotlin", "object_literal") => {
                let supers = self.supertypes(n);
                let chain = if supers.iter().any(|s| s == "?") {
                    "?".into()
                } else {
                    supers.iter().map(|s| format!("<{s}")).collect::<Vec<_>>().join("&")
                };
                self.push(up, Kind::Type, (!chain.is_empty()).then_some(chain))
            }
            ("scala", "template_body") if n.parent().is_some_and(|p| p.kind() == "instance_expression") => {
                let base = n.parent().and_then(|p| self.made(p));
                self.push(up, Kind::Type, Some(base.map_or("?".into(), |b| format!("<{b}"))))
            }
            ("php", "anonymous_class") => self.push(up, Kind::Type, Some("?".into())),
            ("php", "object_creation_expression") if child(n, "declaration_list").is_some() => self.push(up, Kind::Type, Some("?".into())),
            ("dart", "extension_declaration") => {
                let base = field(n, "class").and_then(|t| self.ty(t));
                self.push(up, Kind::Type, Some(base.map_or("?".into(), |b| format!("={b}"))))
            }
            ("kotlin", "function_declaration" | "property_declaration") if self.kotlin_extension(n).is_some() => {
                let base = self.kotlin_extension(n).and_then(|t| self.ty(t));
                let ctx = self.push(up, func(false), Some(base.map_or("?".into(), |b| format!("={b}"))));
                self.type_params(n, ctx);
                ctx
            }
            ("kotlin", "lambda_literal") => {
                let plain = self.callee_of_block(n).is_some_and(|c| listed(KOTLIN_PLAIN, c));
                if plain { self.push(up, func(false), None) } else { self.push(up, Kind::Unknown, Some("?".into())) }
            }
            ("ruby", "block" | "do_block") => {
                let plain = n.parent().and_then(|p| field(p, "method")).is_some_and(|m| listed(RUBY_PLAIN, self.text(m)));
                if plain { self.push(up, func(false), None) } else { self.push(up, Kind::Unknown, Some("?".into())) }
            }
            ("ruby", "method" | "singleton_method" | "singleton_class") => self.push(up, func(true), None),
            ("php", "method_declaration" | "function_definition" | "anonymous_function") => self.push(up, func(true), None),
            (
                _,
                "method_declaration"
                | "constructor_declaration"
                | "compact_constructor_declaration"
                | "destructor_declaration"
                | "function_declaration"
                | "init_declaration"
                | "deinit_declaration"
                | "subscript_declaration"
                | "protocol_function_declaration"
                | "local_function_declaration"
                | "local_function_statement"
                | "function_definition"
                | "function_expression"
                | "method_definition"
                | "secondary_constructor"
                | "anonymous_function"
                | "anonymous_method_expression"
                | "arrow_function"
                | "lambda_expression"
                | "lambda_literal"
                | "operator_declaration"
                | "conversion_operator_declaration"
                | "indexer_declaration"
                | "accessor_declaration"
                | "getter"
                | "setter"
                | "computed_property"
                | "willset_didset_block"
                | "static_initializer"
                | "case_clause"
                | "anonymous_initializer",
            ) => {
                let ctx = self.push(up, func(false), None);
                self.type_params(n, ctx);
                ctx
            }
            (_, "block" | "statements" | "indented_block") if self.ctxs[up].kind == Kind::Type => self.push(up, func(false), None),
            _ => up,
        }
    }

    /// Kotlin: the type `fun T.name()` or `val T.name` extends.
    fn kotlin_extension<'t>(&self, n: Node<'t>) -> Option<Node<'t>> {
        let stop = field(n, "name").or_else(|| child(n, "variable_declaration"))?.start_byte();
        kids(n).into_iter().find(|c| is_type_node(c.kind()) && c.end_byte() <= stop)
    }

    /// Kotlin: the function a lambda is the argument of.
    fn callee_of_block(&self, n: Node) -> Option<&'s str> {
        let mut p = n.parent()?;
        while matches!(p.kind(), "annotated_lambda" | "value_argument" | "value_arguments") {
            p = p.parent()?;
        }
        let f = (p.kind() == "call_expression").then(|| p.named_child(0)).flatten()?;
        let f = if f.kind() == "call_expression" { f.named_child(0)? } else { f };
        let name = if f.kind() == "navigation_expression" { kids(f).pop()? } else { f };
        Some(self.text(name))
    }

    fn type_params(&mut self, n: Node, ctx: usize) {
        for list in kids(n).into_iter().filter(|c| matches!(c.kind(), "type_parameters" | "type_parameter_list")) {
            for p in kids(list) {
                let name = if matches!(p.kind(), "identifier" | "type_identifier") {
                    Some(p)
                } else {
                    field(p, "name").or_else(|| kids(p).into_iter().find(|c| matches!(c.kind(), "identifier" | "type_identifier")))
                };
                if let Some(name) = name {
                    let name = self.text(name).to_string();
                    self.ctxs[ctx].type_params.insert(name);
                }
            }
        }
    }

    /// The supertypes a type names; `?` for one that is no plain name.
    fn supertypes(&self, n: Node) -> Vec<String> {
        let mut nodes = vec![];
        for c in kids(n) {
            match (self.lang, c.kind()) {
                ("java", "superclass") => nodes.extend(kids(c)),
                ("java", "super_interfaces" | "extends_interfaces") => nodes.extend(kids(c).into_iter().flat_map(kids)),
                ("kotlin", "delegation_specifiers") => {
                    for d in kids(c) {
                        let d = if d.kind() == "delegation_specifier" { d.named_child(0).unwrap_or(d) } else { d };
                        nodes.push(if is_type_node(d.kind()) { d } else { d.named_child(0).unwrap_or(d) });
                    }
                }
                ("kotlin", "delegation_specifier") => {
                    let d = c.named_child(0).unwrap_or(c);
                    nodes.push(if is_type_node(d.kind()) { d } else { d.named_child(0).unwrap_or(d) });
                }
                ("scala", "extends_clause") => nodes.extend(kids(c).into_iter().filter(|x| x.kind() != "arguments")),
                ("csharp", "base_list") => nodes.extend(
                    kids(c)
                        .into_iter()
                        .filter(|x| x.kind() != "argument_list")
                        .map(|x| if x.kind() == "primary_constructor_base_type" { x.named_child(0).unwrap_or(x) } else { x }),
                ),
                ("swift", "inheritance_specifier") => nodes.extend(kids(c)),
                ("dart", "superclass" | "interfaces" | "mixins") => {
                    for t in kids(c) {
                        if t.kind() == "mixins" { nodes.extend(kids(t)) } else { nodes.push(t) }
                    }
                }
                ("dart", "type") if n.kind() == "mixin_declaration" => nodes.push(c),
                ("php", "base_clause" | "class_interface_clause") => nodes.extend(kids(c)),
                ("php", "declaration_list") => {
                    nodes.extend(
                        kids(c).into_iter().filter(|u| u.kind() == "use_declaration").flat_map(kids).filter(|x| x.kind() != "use_list"),
                    );
                }
                ("ruby", "superclass") => nodes.extend(kids(c)),
                ("ruby", "body_statement") => {
                    for call in kids(c).into_iter().filter(|x| x.kind() == "call" && field(*x, "receiver").is_none()) {
                        if field(call, "method").is_some_and(|m| matches!(self.text(m), "include" | "extend" | "prepend"))
                            && let Some(args) = field(call, "arguments")
                        {
                            nodes.extend(kids(args));
                        }
                    }
                }
                ("objc", "identifier") if field(n, "superclass").is_some_and(|s| s.id() == c.id()) => nodes.push(c),
                ("objc", "parameterized_arguments") => nodes.extend(kids(c)),
                _ => {}
            }
        }
        nodes.into_iter().filter(|x| !x.kind().contains("comment")).map(|x| self.ty(x).unwrap_or_else(|| "?".into())).collect()
    }

    fn set(&mut self, ctx: usize, name: Node, ty: Option<String>) {
        let name = self.text(name).trim_start_matches('$').to_string();
        self.ctxs[ctx]
            .vars
            .entry(name)
            .and_modify(|t| {
                if *t != ty {
                    *t = None
                }
            })
            .or_insert(ty);
    }

    /// Every name in a pattern gets an unknown type.
    fn set_all(&mut self, ctx: usize, pattern: Node) {
        let mut stack = vec![pattern];
        while let Some(n) = stack.pop() {
            if matches!(n.kind(), "identifier" | "simple_identifier" | "variable_name") {
                self.set(ctx, n, None);
            } else {
                stack.extend(kids(n));
            }
        }
    }

    /// The nearest context of a type, for a constructor parameter that declares a field.
    fn type_ctx(&self, mut ctx: usize) -> usize {
        while ctx != 0 && self.ctxs[ctx].kind != Kind::Type {
            ctx = self.ctxs[ctx].up;
        }
        ctx
    }

    fn bind(&mut self, n: Node, ctx: usize) {
        let typed =
            |w: &Self, n: Node| field(n, "type").or_else(|| kids(n).into_iter().find(|c| is_type_node(c.kind()))).and_then(|t| w.ty(t));
        match (self.lang, n.kind()) {
            ("java", "formal_parameter" | "enhanced_for_statement" | "resource" | "instanceof_expression")
            | ("csharp", "parameter" | "property_declaration" | "declaration_pattern" | "declaration_expression" | "catch_declaration")
            | ("scala", "parameter" | "class_parameter" | "val_declaration" | "var_declaration" | "binding") => {
                if let Some(name) = field(n, "name").filter(|x| x.kind() == "identifier") {
                    let ty = typed(self, n);
                    self.set(ctx, name, ty);
                }
            }
            ("java", "field_declaration" | "local_variable_declaration") | ("csharp", "variable_declaration") => {
                let declared = field(n, "type");
                let inferred = declared.is_some_and(|t| t.kind() == "implicit_type" || self.text(t) == "var");
                let ty = declared.and_then(|t| self.ty(t));
                for d in kids(n).into_iter().filter(|c| c.kind() == "variable_declarator") {
                    let Some(name) = field(d, "name") else { continue };
                    if name.kind() != "identifier" {
                        self.set_all(ctx, name);
                        continue;
                    }
                    let plain = field(d, "dimensions").is_none();
                    let value = field(d, "value").or_else(|| kids(d).into_iter().rfind(|c| c.id() != name.id()));
                    let ty = if inferred { value.and_then(|v| self.made(v)) } else { ty.clone().filter(|_| plain) };
                    self.set(ctx, name, ty);
                }
            }
            ("java", "spread_parameter" | "inferred_parameters") => self.set_all(ctx, n),
            ("java", "catch_formal_parameter") => {
                if let Some(name) = field(n, "name") {
                    let one = child(n, "catch_type").filter(|t| t.named_child_count() == 1).and_then(|t| self.ty(t.named_child(0)?));
                    self.set(ctx, name, one);
                }
            }
            ("java", "type_pattern" | "record_pattern_component") => {
                if let Some(name) = child(n, "identifier") {
                    let ty = typed(self, n);
                    self.set(ctx, name, ty);
                }
            }
            ("java" | "scala", "lambda_expression") => {
                if let Some(p) = field(n, "parameters").filter(|p| p.kind() == "identifier") {
                    self.set(ctx, p, None);
                }
            }
            ("kotlin", "class_parameter" | "parameter") => {
                if let Some(name) = child(n, "identifier") {
                    let vararg =
                        n.prev_named_sibling().is_some_and(|m| m.kind() == "parameter_modifiers" && self.text(m).contains("vararg"))
                            || child(n, "modifiers").is_some_and(|m| self.text(m).contains("vararg"));
                    let ty = typed(self, n).filter(|_| !vararg);
                    self.set(ctx, name, ty);
                }
            }
            ("kotlin", "variable_declaration") => {
                if let Some(name) = child(n, "identifier") {
                    let ty = typed(self, n).or_else(|| {
                        let p = n.parent().filter(|p| p.kind() == "property_declaration" && child(*p, "property_delegate").is_none())?;
                        kids(p).into_iter().find(|v| v.start_byte() >= n.end_byte()).and_then(|v| self.made(v))
                    });
                    self.set(ctx, name, ty);
                }
            }
            ("kotlin", "catch_block") => {
                if let Some(name) = child(n, "identifier") {
                    let ty = typed(self, n);
                    self.set(ctx, name, ty);
                }
            }
            ("scala", "val_definition" | "var_definition") => {
                if let Some(p) = field(n, "pattern") {
                    let ty = field(n, "type").map_or_else(|| field(n, "value").and_then(|v| self.made(v)), |t| self.ty(t));
                    if p.kind() == "identifier" { self.set(ctx, p, ty) } else { self.set_all(ctx, p) }
                }
            }
            ("scala", "enumerator") => {
                if let Some(p) = n.named_child(0) {
                    self.set_all(ctx, p);
                }
            }
            ("scala", "case_clause") => {
                if let Some(p) = field(n, "pattern") {
                    let one = (p.kind() == "typed_pattern").then(|| field(p, "pattern").zip(field(p, "type"))).flatten();
                    match one.filter(|(p, _)| p.kind() == "identifier") {
                        Some((name, t)) => {
                            let ty = self.ty(t);
                            self.set(ctx, name, ty);
                        }
                        None => self.set_all(ctx, p),
                    }
                }
            }
            ("csharp", "implicit_parameter") => self.set(ctx, n, None),
            ("csharp", "parameter_list") => {
                if let Some(name) = field(n, "name") {
                    self.set(ctx, name, None);
                }
            }
            ("csharp", "foreach_statement") => {
                if let Some(left) = field(n, "left") {
                    let ty = typed(self, n);
                    if left.kind() == "identifier" { self.set(ctx, left, ty) } else { self.set_all(ctx, left) }
                }
            }
            (
                "csharp",
                "parenthesized_variable_designation"
                | "tuple_pattern"
                | "var_pattern"
                | "recursive_pattern"
                | "list_pattern"
                | "from_clause"
                | "let_clause"
                | "join_clause"
                | "join_into_clause"
                | "query_continuation",
            ) => {
                let mut w = n.walk();
                let names: Vec<Node> = n.children_by_field_name("name", &mut w).collect();
                for name in names {
                    self.set(ctx, name, None);
                }
            }
            ("swift", "parameter") => {
                let all = kids(n);
                let ty = all.iter().find(|c| is_type_node(c.kind()) || c.kind().ends_with("_type")).copied();
                if let Some(name) =
                    all.iter().rfind(|c| c.kind() == "simple_identifier" && ty.is_none_or(|t| c.end_byte() <= t.start_byte()))
                {
                    let variadic = self.text(n).trim_end().ends_with("...") || n.next_sibling().is_some_and(|s| s.kind() == "...");
                    let ty = ty.filter(|_| !variadic).and_then(|t| self.ty(t));
                    self.set(ctx, *name, ty);
                }
            }
            ("swift", "lambda_parameter") => {
                if let Some(name) = kids(n).into_iter().rfind(|c| c.kind() == "simple_identifier") {
                    let ty = typed(self, n);
                    self.set(ctx, name, ty);
                }
            }
            ("swift", "property_declaration") => {
                let all = kids(n);
                for (i, p) in all.iter().enumerate().filter(|(_, c)| c.kind() == "pattern") {
                    let next = all[i + 1..].iter().take_while(|c| c.kind() != "pattern");
                    let mut ty = None;
                    for c in next {
                        if c.kind() == "type_annotation" {
                            ty = kids(*c).into_iter().find(|t| is_type_node(t.kind())).and_then(|t| self.ty(t));
                            break;
                        }
                        ty = ty.or_else(|| self.made(*c));
                    }
                    match field(*p, "bound_identifier") {
                        Some(name) if p.named_child_count() == 1 => self.set(ctx, name, ty),
                        _ => self.set_all(ctx, *p),
                    }
                }
            }
            ("swift", "pattern") if n.parent().is_none_or(|p| !matches!(p.kind(), "property_declaration")) => self.set_all(ctx, n),
            ("swift", "if_statement" | "guard_statement" | "while_statement") => {
                let mut w = n.walk();
                let names: Vec<Node> = n.children_by_field_name("bound_identifier", &mut w).collect();
                for name in names {
                    // `if let x` keeps the type of `x`.
                    if name.next_sibling().is_some_and(|s| matches!(s.kind(), "=" | "type_annotation" | ":")) {
                        self.set(ctx, name, None);
                    }
                }
            }
            ("dart", "declaration" | "top_level_variable_declaration") => {
                let declared = child(n, "type").map(|t| self.ty(t));
                for list in kids(n) {
                    for d in kids(list) {
                        if matches!(d.kind(), "initialized_identifier" | "static_final_declaration")
                            && let Some(name) = field(d, "name")
                        {
                            let ty = declared.clone().unwrap_or_else(|| field(d, "value").and_then(|v| self.made(v)));
                            self.set(ctx, name, ty);
                        }
                    }
                }
            }
            ("dart", "initialized_variable_declaration" | "for_statement" | "variable_pattern") => {
                let declared = child(n, "type").map(|t| self.ty(t));
                let made = || field(n, "value").filter(|_| n.kind() == "initialized_variable_declaration").and_then(|v| self.made(v));
                let ty = declared.unwrap_or_else(made);
                let mut w = n.walk();
                let names: Vec<Node> = n.children_by_field_name("name", &mut w).collect();
                for name in names {
                    self.set(ctx, name, ty.clone());
                }
            }
            ("dart", "formal_parameter") => {
                if child(n, "field_formal_parameter").is_none()
                    && let Some(name) = field(n, "name").or_else(|| child(n, "identifier"))
                {
                    let ty = child(n, "type").and_then(|t| self.ty(t));
                    self.set(ctx, name, ty);
                }
            }
            ("dart", "super_formal_parameter" | "catch_clause") => self.set_all(ctx, n),
            ("php", "simple_parameter") => {
                if let Some(name) = field(n, "name") {
                    let ty = field(n, "type").and_then(|t| self.ty(t));
                    self.set(ctx, name, ty);
                }
            }
            ("php", "variadic_parameter" | "global_declaration" | "list_literal") => self.set_all(ctx, n),
            ("php", "static_variable_declaration") => {
                if let Some(name) = field(n, "name") {
                    self.set(ctx, name, None);
                }
            }
            ("php", "property_promotion_parameter") => {
                if let Some(name) = field(n, "name") {
                    let ty = field(n, "type").and_then(|t| self.ty(t));
                    self.set(self.type_ctx(ctx), name, ty.clone());
                    self.set(ctx, name, ty);
                }
            }
            ("php", "property_declaration") => {
                let ty = field(n, "type").and_then(|t| self.ty(t));
                for name in kids(n).into_iter().filter_map(|e| field(e, "name")).filter(|x| x.kind() == "variable_name") {
                    self.set(ctx, name, ty.clone());
                }
            }
            ("php", "assignment_expression" | "augmented_assignment_expression" | "reference_assignment_expression") => {
                if let Some(left) = field(n, "left").filter(|l| l.kind() == "variable_name") {
                    let ty = field(n, "right").filter(|_| n.kind() == "assignment_expression").and_then(|v| self.made(v));
                    self.set(ctx, left, ty);
                }
            }
            ("php", "foreach_statement") => {
                for c in kids(n).into_iter().skip(1).filter(|c| matches!(c.kind(), "variable_name" | "pair" | "by_ref")) {
                    self.set_all(ctx, c);
                }
            }
            ("php", "by_ref") if n.parent().is_some_and(|p| p.kind() == "anonymous_function_use_clause") => {
                self.set_all(ctx, n);
                self.set_all(self.ctxs[ctx].up, n);
            }
            ("php", "catch_clause") => {
                if let Some(name) = field(n, "name") {
                    let one = field(n, "type").filter(|t| t.named_child_count() == 1).and_then(|t| self.ty(t.named_child(0)?));
                    self.set(ctx, name, one);
                }
            }
            ("ruby", "assignment" | "operator_assignment") => {
                if let Some(left) = field(n, "left") {
                    let ty = field(n, "right").filter(|_| n.kind() == "assignment").and_then(|v| self.made(v));
                    match left.kind() {
                        "identifier" => self.set(ctx, left, ty),
                        "left_assignment_list" => self.set_all(ctx, left),
                        _ => {}
                    }
                }
            }
            ("ruby", "method_parameters" | "block_parameters" | "lambda_parameters") => {
                for p in kids(n) {
                    if let Some(name) = field(p, "name").or_else(|| (p.kind() == "identifier").then_some(p)) {
                        self.set(ctx, name, None);
                    } else {
                        self.set_all(ctx, p);
                    }
                }
            }
            ("ruby", "exception_variable") => self.set_all(ctx, n),
            ("ruby", "for") => {
                if let Some(p) = field(n, "pattern") {
                    self.set_all(ctx, p);
                }
            }
            ("objc", "method_parameter") => {
                if let Some(name) = child(n, "identifier") {
                    let t = child(n, "method_type").and_then(|t| child(t, "type_name"));
                    let ty = t.and_then(|t| self.objc_pointee(t, child(t, "abstract_pointer_declarator")));
                    self.set(ctx, name, ty);
                }
            }
            ("objc", "declaration" | "struct_declaration" | "parameter_declaration") => {
                let mut stack: Vec<(Node, bool)> = kids(n)
                    .into_iter()
                    .filter(|c| c.kind().ends_with("declarator") || c.kind() == "identifier")
                    .map(|c| (c, false))
                    .collect();
                while let Some((d, pointer)) = stack.pop() {
                    match d.kind() {
                        "identifier" => {
                            let ty = pointer.then(|| child(n, "type_identifier").and_then(|t| self.ty(t))).flatten();
                            self.set(ctx, d, ty);
                        }
                        "init_declarator" => stack.extend(field(d, "declarator").map(|x| (x, pointer))),
                        "pointer_declarator" => stack.extend(kids(d).into_iter().map(|x| (x, !pointer))),
                        "array_declarator" | "function_declarator" => self.set_all(ctx, d),
                        _ => stack.extend(kids(d).into_iter().map(|x| (x, pointer))),
                    }
                }
            }
            _ => {}
        }
    }

    fn objc_pointee(&self, t: Node, pointer: Option<Node>) -> Option<String> {
        pointer.filter(|p| p.named_child_count() == 0)?;
        child(t, "type_identifier").and_then(|t| self.ty(t))
    }

    fn call(&mut self, n: Node, ctx: usize) {
        let site = match (self.lang, n.kind()) {
            ("java", "method_invocation") => field(n, "name").map(|name| (name, field(n, "object"))),
            ("php", "member_call_expression" | "nullsafe_member_call_expression") => {
                field(n, "name").map(|name| (name, field(n, "object")))
            }
            ("php", "scoped_call_expression") => field(n, "name").map(|name| (name, field(n, "scope"))),
            ("ruby", "call") => field(n, "method").map(|name| (name, field(n, "receiver"))),
            ("ruby", "identifier" | "constant") => {
                let p = n.parent();
                let named = p.filter(|p| p.kind() == "call").and_then(|p| field(p, "method")).is_some_and(|m| m.id() == n.id());
                if !named {
                    let recv = if p.is_some_and(|p| p.kind() == "alias") { "" } else { self.text(n) };
                    self.calls.push((n.start_byte(), Recv::Name(recv.to_string()), ctx, None));
                }
                None
            }
            ("objc", "message_expression") => field(n, "method").map(|name| (name, field(n, "receiver"))),
            ("dart", "cascade_call_expression") => {
                let object = n.parent().filter(|p| p.kind() == "cascade_section").and_then(|p| p.parent()).and_then(|c| c.named_child(0));
                field(n, "property").map(|name| (name, object))
            }
            ("csharp", "invocation_expression") | ("dart" | "scala", "call_expression") => {
                field(n, "function").and_then(|f| self.callee(f))
            }
            ("kotlin" | "swift", "call_expression") => n.named_child(0).and_then(|f| self.callee(f)),
            _ => None,
        };
        let Some((name, object)) = site else { return };
        let shared = matches!(self.lang, "swift" | "kotlin" | "scala" | "dart" | "csharp");
        let recv = match object {
            // Swift: `leaf?(1)` calls a closure.
            _ if self.lang == "swift" && matches!(self.src.get(n.named_child(0).map_or(0, |f| f.end_byte())), Some(b'?' | b'!')) => {
                Some(Recv::Name(String::new()))
            }
            None if shared && !self.initializes(n, name) => Some(Recv::Bare(self.text(name).to_string())),
            None => Some(Recv::Own),
            Some(o) => self.receiver(o),
        };
        if let Some(recv) = recv {
            let args = self.arguments(n);
            self.calls.push((name.start_byte(), recv, ctx, args));
        }
    }

    /// Is `call` in the initializer of a variable of the same name, which it cannot mean?
    fn initializes(&self, call: Node, name: Node) -> bool {
        let mut p = call.parent();
        while let Some(n) = p.filter(|n| !n.kind().contains("lambda") && !n.kind().ends_with("body")) {
            if matches!(n.kind(), "property_declaration" | "when_subject" | "val_definition" | "var_definition") {
                let mut var = n.named_child(0);
                while let Some(v) = var {
                    if v.end_byte() > name.start_byte() {
                        return false;
                    }
                    if self.text(v).split(':').next().map(str::trim) == Some(self.text(name)) {
                        return true;
                    }
                    var = v.next_named_sibling();
                }
                return false;
            }
            p = n.parent();
        }
        false
    }

    /// How many arguments a call passes, in a language with overloads. None when it spreads a list.
    fn arguments(&self, n: Node) -> Option<usize> {
        let mut count = 0;
        let mut lists = kids(n);
        if self.lang == "swift" {
            lists = child(n, "call_suffix").map(kids).unwrap_or_default();
        }
        for list in lists {
            match (self.lang, list.kind()) {
                ("java" | "csharp", "argument_list") | ("kotlin" | "swift", "value_arguments") | ("scala", "arguments") => {
                    for a in kids(list).into_iter().filter(|a| !a.kind().contains("comment")) {
                        if self.lang == "kotlin" && self.text(a).starts_with('*') || self.lang == "scala" && self.text(a).ends_with("*") {
                            return None;
                        }
                        count += 1;
                    }
                }
                ("kotlin", "annotated_lambda") | ("swift", "lambda_literal") | ("scala", "case_block") => count += 1,
                _ => {}
            }
        }
        matches!(self.lang, "java" | "csharp" | "kotlin" | "swift" | "scala").then_some(count)
    }

    /// Record how many arguments the function `n` declares takes, in a language with overloads.
    fn parameters(&mut self, n: Node) {
        let list = match (self.lang, n.kind()) {
            ("java", "method_declaration") | ("csharp", "method_declaration") => field(n, "parameters"),
            ("kotlin", "function_declaration") => child(n, "function_value_parameters"),
            ("scala", "function_definition") => {
                if child(n, "parameters").is_none() {
                    return;
                }
                child(n, "parameters")
            }
            ("swift", "function_declaration" | "init_declaration" | "protocol_function_declaration") => Some(n),
            _ => return,
        };
        let (Some(name), Some(list)) = (field(n, "name"), list) else { return };
        let (mut least, mut most, mut open) = (0usize, 0usize, false);
        let mut w = list.walk();
        for p in list.children(&mut w) {
            match p.kind() {
                "formal_parameter" | "parameter" => {
                    most += 1;
                    least += 1;
                    let text = self.text(p);
                    if self.lang == "csharp" && text.contains('=')
                        || self.lang == "scala"
                            && child(p, "repeated_parameter_type").is_none()
                            && text.contains('=')
                            && !text.contains("=>")
                    {
                        least -= 1;
                    } else if text.trim_end().ends_with("...") || self.lang == "scala" && text.trim_end().ends_with('*') {
                        least -= 1;
                        open = true;
                    } else if self.lang == "csharp" && child(p, "modifier").is_some_and(|m| self.text(m) == "this") {
                        least -= 1;
                    }
                }
                // Kotlin and Swift: the default stands after the parameter.
                "=" if matches!(self.lang, "kotlin" | "swift") && most > 0 => least -= 1,
                "spread_parameter" => open = true,
                "params" => open = true,
                "parameter_modifiers" if self.text(p).contains("vararg") => open = true,
                "function_body" | "type_constraints" => break,
                _ => {}
            }
        }
        if open && matches!(self.lang, "kotlin") {
            least = least.min(most.saturating_sub(1));
        }
        self.arity.insert(name.start_byte(), (least, (!open).then_some(most)));
    }

    /// The name and object of a called expression.
    fn callee<'t>(&self, f: Node<'t>) -> Option<(Node<'t>, Option<Node<'t>>)> {
        match f.kind() {
            "identifier" | "simple_identifier" => Some((f, None)),
            "generic_name" => Some((f, None)),
            "generic_function" | "instantiation_expression" => self.callee(field(f, "function")?),
            "member_access_expression" => Some((field(f, "name")?, Some(field(f, "expression")?))),
            "member_binding_expression" => {
                let access = f.parent()?.parent().filter(|p| p.kind() == "conditional_access_expression")?;
                Some((field(f, "name")?, Some(field(access, "condition")?)))
            }
            "member_expression" | "null_aware_member_expression" => Some((field(f, "property")?, Some(field(f, "object")?))),
            "field_expression" => Some((field(f, "field")?, Some(field(f, "value")?))),
            "navigation_expression" => {
                let last = kids(f).pop()?;
                let name = if last.kind() == "navigation_suffix" { field(last, "suffix")? } else { last };
                Some((name, Some(f.named_child(0)?)))
            }
            _ => None,
        }
    }

    fn receiver(&self, o: Node) -> Option<Recv> {
        let text = self.text(o);
        if let Some(t) = self.made(o) {
            return Some(Recv::Type(t));
        }
        match o.kind() {
            "this" | "this_expression" | "self_expression" | "self" => match text.split_once('@') {
                Some((_, outer)) => Some(Recv::Outer(outer.to_string())),
                None => Some(Recv::Own),
            },
            "super" | "super_expression" | "base" => (!text.contains(['@', '<'])).then_some(Recv::Super),
            "relative_scope" => Some(if text == "parent" { Recv::Super } else { Recv::Own }),
            "name" => self.ty(o).map(Recv::Type),
            "identifier" | "simple_identifier" | "constant" => Some(match text {
                "this" | "self" | "Self" if matches!(self.lang, "scala" | "swift" | "objc") => Recv::Own,
                "super" => Recv::Super,
                _ => Recv::Var(text.to_string()),
            }),
            "variable_name" => Some(if text == "$this" { Recv::Own } else { Recv::Var(text.trim_start_matches('$').to_string()) }),
            "qualified_name" | "scope_resolution" => self.ty(o).map(Recv::Type),
            "parenthesized_expression" | "null_assertion_expression" | "postfix_expression" | "postfix_unary_expression" => {
                let bang = o.kind() == "parenthesized_expression" || text.ends_with('!');
                bang.then(|| self.receiver(o.named_child(0)?)).flatten()
            }
            "unary_expression" if text.ends_with("!!") => self.receiver(o.named_child(0)?),
            "cast_expression" => self.ty(field(o, "type")?).map(Recv::Type),
            "as_expression" => self.ty(field(o, "right")?).map(Recv::Type),
            "type_cast_expression" => self.ty(child(child(o, "type_cast")?, "type")?).map(Recv::Type),
            "field_access" | "member_access_expression" | "navigation_expression" | "member_expression" | "field_expression" => {
                let base = o.child(0)?;
                let last = kids(o).pop()?;
                let last = if last.kind() == "navigation_suffix" { field(last, "suffix")? } else { last };
                if last.id() == base.id() {
                    return None;
                }
                let name = self.text(last).trim_start_matches('$').to_string();
                if name == "this" {
                    return Some(Recv::Outer(self.text(base).to_string()));
                }
                if matches!(self.receiver(base), Some(Recv::Own)) {
                    return Some(Recv::Field(name));
                }
                // `Outer.Inner.f()`, `a.b.Foo.f()`: a type, or a constant no type is named like.
                (self.lang != "php" && upper(&name)).then(|| self.ty(o)).flatten().map(Recv::Type)
            }
            _ => None,
        }
    }

    fn known(&self, ty: String, mut ctx: usize) -> Option<String> {
        loop {
            if self.ctxs[ctx].type_params.contains(&ty) {
                return None;
            }
            if ctx == 0 {
                return Some(format!("st:{ty}"));
            }
            ctx = self.ctxs[ctx].up;
        }
    }

    fn evidence(&self, recv: &Recv, ctx: usize) -> Option<String> {
        if let Recv::Name(name) = recv {
            if name.is_empty() {
                return Some("st:?".into());
            }
            let mut at = ctx;
            while at != 0 || !self.ctxs[at].vars.is_empty() {
                if self.ctxs[at].vars.contains_key(name) {
                    return Some("st:?".into());
                }
                if at == 0 || self.ctxs[at].kind == (Kind::Func { closed: true }) {
                    break;
                }
                at = self.ctxs[at].up;
            }
            return self.evidence(&Recv::Own, ctx);
        }
        if let Recv::Bare(name) = recv {
            // A variable of the file itself is the target, not what hides it.
            let mut at = ctx;
            while at != 0 {
                let c = &self.ctxs[at];
                let hides = c.vars.get(name).is_some_and(|t| t.is_none() || self.lang != "kotlin");
                if hides && (c.kind != Kind::Type || self.lang == "swift") {
                    return Some("st:?".into());
                }
                at = c.up;
            }
            return self.evidence(&Recv::Own, ctx);
        }
        let own_vars = matches!(self.lang, "php" | "ruby");
        match recv {
            Recv::Type(t) => self.known(t.clone(), ctx),
            Recv::Var(name) => {
                let mut found: Option<&Option<String>> = None;
                let mut at = ctx;
                loop {
                    let c = &self.ctxs[at];
                    if !(own_vars && c.kind == Kind::Type)
                        && let Some(t) = c.vars.get(name)
                    {
                        if found.is_some_and(|f| f != t) {
                            return None;
                        }
                        found = Some(t);
                    }
                    if at == 0 || c.kind == (Kind::Func { closed: true }) {
                        break;
                    }
                    at = c.up;
                }
                match found {
                    Some(t) => self.known(t.clone()?, ctx),
                    None if self.lang == "php" => None,
                    None => upper(name).then(|| self.known(name.clone(), ctx)).flatten(),
                }
            }
            Recv::Field(name) => {
                let mut at = ctx;
                while self.ctxs[at].kind != Kind::Type {
                    if at == 0 || self.ctxs[at].chain.is_some() {
                        return None;
                    }
                    at = self.ctxs[at].up;
                }
                self.known(self.ctxs[at].vars.get(name)?.clone()?, ctx)
            }
            Recv::Own | Recv::Outer(_) | Recv::Super | Recv::Name(_) | Recv::Bare(_) => {
                let mut chain = vec![];
                let mut at = ctx;
                while at != 0 {
                    chain.extend(self.ctxs[at].chain.clone());
                    at = self.ctxs[at].up;
                }
                if let Recv::Outer(name) = recv {
                    let i = chain.iter().position(|c| c == name)?;
                    chain.drain(..i);
                }
                if matches!(recv, Recv::Super) {
                    return chain.first().filter(|c| !c.starts_with(['<', '?'])).map(|c| format!("su:{}", c.trim_start_matches('=')));
                }
                (!chain.is_empty()).then(|| format!("sb:{}", chain.join("|")))
            }
        }
    }
}

/// Lua: the table's name and the member of `M.f` or `M:f`.
fn member<'t>(n: Node<'t>, src: &[u8]) -> Option<(String, Node<'t>)> {
    let table = field(n, "table").filter(|t| t.kind() == "identifier")?;
    Some((table.utf8_text(src).ok()?.to_string(), field(n, "field").or_else(|| field(n, "method"))?))
}

/// Lua: `M.f()` in the file that defines `M.f`, `self:f()` in one of `M`'s functions, and a call
/// through a local that holds a required module.
fn lua(root: Node, src: &[u8]) -> HashMap<usize, String> {
    let text = |n: Node| n.utf8_text(src).unwrap_or("");
    let mut tables: HashSet<(String, String)> = HashSet::new();
    let mut set: HashMap<String, (usize, Option<String>)> = HashMap::new();
    let mut calls = vec![];
    let mut stack = vec![(root, None::<String>)];
    while let Some((n, mut own)) = stack.pop() {
        match n.kind() {
            "function_declaration" => {
                if let Some(name) = field(n, "name")
                    && let Some((table, f)) = member(name, src)
                {
                    tables.insert((table.clone(), text(f).to_string()));
                    own = (name.kind() == "method_index_expression").then_some(table);
                }
            }
            "assignment_statement" => {
                let names = child(n, "variable_list").map(kids).unwrap_or_default();
                let values = child(n, "expression_list").map(kids).unwrap_or_default();
                for (i, name) in names.iter().enumerate().filter(|(_, x)| x.kind() == "identifier") {
                    let module = values.get(i).filter(|v| v.kind() == "function_call").and_then(|v| {
                        let arg = field(*v, "arguments")?.named_child(0).filter(|a| a.kind() == "string")?;
                        (text(field(*v, "name")?) == "require").then(|| text(arg).trim_matches(['"', '\'', '[', ']']).replace('/', "."))
                    });
                    let e = set.entry(text(*name).to_string()).or_insert((0, None));
                    *e = (e.0 + 1, module);
                }
            }
            "parameters" | "for_generic_clause" | "for_numeric_clause" => {
                for x in kids(n).into_iter().flat_map(|c| if c.kind() == "identifier" { vec![c] } else { kids(c) }) {
                    if x.kind() == "identifier" {
                        set.entry(text(x).to_string()).or_insert((0, None)).0 += 2;
                    }
                }
            }
            "function_call" => {
                if let Some((table, f)) = field(n, "name").and_then(|name| member(name, src)) {
                    calls.push((f.start_byte(), text(f).to_string(), table, own.clone()));
                }
            }
            _ => {}
        }
        stack.extend(kids(n).into_iter().map(|c| (c, own.clone())));
    }
    let mut out = HashMap::new();
    for (at, name, table, own) in calls {
        let table = if table == "self" { own.unwrap_or_default() } else { table };
        let bound = set.get(&table).cloned().unwrap_or((0, None));
        if bound.0 > 1 {
            continue;
        }
        if tables.contains(&(table.clone(), name)) {
            out.insert(at, format!("lt:{table}"));
        } else if let Some(module) = bound.1 {
            out.insert(at, format!("lr:{module}"));
        }
    }
    out
}
