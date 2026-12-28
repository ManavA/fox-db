//! Source-only proofs for direct calls with a visible, compatible declaration.
//!
//! Files are read and parsed in small batches twice: the first pass records declarations,
//! includes and preprocessor safety; the second records calls and any name that could be used
//! as a value. Keeping only compact metadata between the passes bounds peak memory on large C
//! trees without changing which calls are proved.

use rayon::prelude::*;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use tree_sitter::Node;

const PARSE_BATCH: usize = 256;

#[derive(Clone, PartialEq, Eq)]
struct Signature {
    result: String,
    parameters: Vec<String>,
}

struct ParsedDecl<'a> {
    name: Node<'a>,
    signature: Signature,
    definition: bool,
}

#[derive(Clone)]
struct Decl {
    file: usize,
    name: String,
    signature: Signature,
    definition: bool,
    start_byte: usize,
    line: u32,
}

struct Call {
    file: usize,
    start_byte: usize,
    line: u32,
    args: Option<usize>,
}

#[derive(Default)]
struct Symbol {
    declarations: Vec<Decl>,
    calls: Vec<Call>,
    uncertain: bool,
}

struct FileMeta {
    header: bool,
    safe: bool,
    decl_starts: Vec<usize>,
    includes: Vec<(usize, usize)>,
}

struct FileDecls {
    meta: FileMeta,
    declarations: Vec<Decl>,
}

struct FileUses {
    calls: Vec<(String, Call)>,
    uncertain: Vec<String>,
}

fn children(node: Node<'_>) -> impl Iterator<Item = Node<'_>> {
    let mut cursor = node.walk();
    node.named_children(&mut cursor).collect::<Vec<_>>().into_iter().filter(|node| node.kind() != "comment")
}

fn text<'a>(node: Node<'_>, source: &'a [u8]) -> Option<&'a str> {
    node.utf8_text(source).ok()
}

fn scalar(node: Node<'_>, source: &[u8]) -> Option<String> {
    if !matches!(node.kind(), "primitive_type" | "sized_type_specifier") {
        return None;
    }
    let ty = text(node, source)?.split_ascii_whitespace().collect::<Vec<_>>().join(" ");
    // Exclude implementation-specific types whose ABI can depend on the build.
    ty.split(' ')
        .all(|word| {
            matches!(word, "void" | "bool" | "_Bool" | "char" | "signed" | "unsigned" | "short" | "int" | "long" | "float" | "double")
        })
        .then_some(ty)
}

fn declaration<'a>(node: Node<'a>, source: &[u8], cpp: bool) -> Option<ParsedDecl<'a>> {
    let definition = node.kind() == "function_definition";
    if !definition && node.kind() != "declaration" {
        return None;
    }
    let ty = node.child_by_field_name("type")?;
    let declarator = node.child_by_field_name("declarator")?;
    if declarator.kind() != "function_declarator" {
        return None;
    }
    let body = node.child_by_field_name("body");
    if children(node).any(|child| {
        child != ty
            && child != declarator
            && Some(child) != body
            && !(child.kind() == "storage_class_specifier" && text(child, source) == Some("extern"))
    }) {
        return None;
    }
    let name = declarator.child_by_field_name("declarator")?;
    let parameters = declarator.child_by_field_name("parameters")?;
    if name.kind() != "identifier" || children(declarator).any(|child| child != name && child != parameters) {
        return None;
    }
    let mut types = Vec::new();
    for parameter in children(parameters) {
        if parameter.kind() != "parameter_declaration" {
            return None;
        }
        let ty = parameter.child_by_field_name("type")?;
        let argument = parameter.child_by_field_name("declarator");
        if argument.is_some_and(|child| child.kind() != "identifier")
            || children(parameter).any(|child| child != ty && Some(child) != argument)
        {
            return None;
        }
        types.push(scalar(ty, source)?);
    }
    if types.is_empty() && !cpp {
        // In C before C23, () does not provide a prototype.
        return None;
    }
    if types.len() == 1 && types[0] == "void" && children(parameters).next()?.child_by_field_name("declarator").is_none() {
        types.clear();
    } else if types.iter().any(|ty| ty == "void") {
        return None;
    }
    Some(ParsedDecl { name, signature: Signature { result: scalar(ty, source)?, parameters: types }, definition })
}

fn walk<'a>(root: Node<'a>, mut visit: impl FnMut(Node<'a>, Option<Node<'a>>, bool)) {
    let mut cursor = root.walk();
    let mut ancestors: Vec<(Node<'a>, Option<Node<'a>>)> = Vec::new();
    loop {
        let node = cursor.node();
        let parent = ancestors.last().map(|&(node, _)| node);
        let body = match node.kind() {
            "function_definition" if parent == Some(root) => node.child_by_field_name("body"),
            "function_definition" | "lambda_expression" | "class_specifier" | "struct_specifier" | "union_specifier" => None,
            _ => ancestors.last().and_then(|&(_, body)| body),
        };
        visit(node, parent, body.is_some_and(|body| body.byte_range().contains(&node.start_byte())));
        if cursor.goto_first_child() {
            ancestors.push((node, body));
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return;
            }
            ancestors.pop();
        }
    }
}

fn extension(path: &str) -> &str {
    Path::new(path).extension().and_then(|ext| ext.to_str()).unwrap_or_default()
}

fn is_header(path: &str) -> bool {
    matches!(extension(path), "h" | "H" | "hh" | "hpp" | "hxx")
}

fn applicable(path: &str, cpp: bool) -> bool {
    if cpp {
        matches!(extension(path), "C" | "cc" | "cpp" | "cxx" | "c++" | "h" | "H" | "hh" | "hpp" | "hxx")
    } else {
        matches!(extension(path), "c" | "h")
    }
}

fn include_path<'a>(node: Node<'_>, source: &'a [u8]) -> Option<&'a str> {
    let node = node.child_by_field_name("path")?;
    let path = text(node, source)?.strip_prefix('"')?.strip_suffix('"')?;
    (!path.is_empty() && path.split('/').all(|part| !part.is_empty() && !matches!(part, "." | ".."))).then_some(path)
}

fn line(node: Node<'_>) -> u32 {
    (node.start_position().row + 1) as u32
}

fn read_verified(path: &Path, expected: &str) -> Result<Vec<u8>, ()> {
    let source = std::fs::read(path).map_err(|_| ())?;
    if crate::tsindex::content_hash(&source) != expected {
        return Err(());
    }
    Ok(source)
}

fn parser_for(cpp: bool) -> Option<tree_sitter::Parser> {
    let mut parser = tree_sitter::Parser::new();
    let language = if cpp { tree_sitter_cpp::LANGUAGE.into() } else { tree_sitter_c::LANGUAGE.into() };
    parser.set_language(&language).ok()?;
    Some(parser)
}

/// First pass for one applicable file: declarations, include offsets and whether preprocessor
/// expansion or an unusual token could change identifiers.
fn first_pass(
    root: &Path,
    index: usize,
    path: &str,
    expected: &str,
    header: bool,
    cpp: bool,
    headers: &HashMap<&str, usize>,
) -> Result<FileDecls, ()> {
    let source = read_verified(&root.join(path), expected)?;
    let mut declarations = Vec::new();
    let mut decl_starts = Vec::new();
    let mut includes = Vec::new();
    let mut safe = std::str::from_utf8(&source).is_ok()
        && !source.windows(2).any(|pair| matches!(pair, b"??" | b"%:" | b"\\u" | b"\\U" | b"\\\n" | b"\\\r"));
    let mut parser = parser_for(cpp);
    let Some(tree) = parser.as_mut().and_then(|parser| parser.parse(&source, None)) else {
        return Ok(FileDecls { meta: FileMeta { header, safe: false, decl_starts, includes }, declarations });
    };
    let tree_root = tree.root_node();
    safe = safe && !tree_root.has_error();
    for node in children(tree_root) {
        if let Some(decl) = declaration(node, &source, cpp) {
            let start_byte = decl.name.start_byte();
            let line = line(decl.name);
            decl_starts.push(start_byte);
            if let Some(name) = text(decl.name, &source) {
                declarations.push(Decl {
                    file: index,
                    name: name.to_string(),
                    signature: decl.signature,
                    definition: decl.definition,
                    start_byte,
                    line,
                });
            }
        }
    }
    walk(tree_root, |node, parent, _| match node.kind() {
        "preproc_include" if !header && parent == Some(tree_root) => {
            let header = include_path(node, &source).and_then(|include| {
                let relative = Path::new(path).parent()?.join(include);
                headers.get(relative.to_str()?).copied()
            });
            if let Some(header) = header {
                includes.push((node.start_byte(), header));
            } else {
                safe = false;
            }
        }
        "using_declaration" | "namespace_alias_definition" | "asm_statement" | "gnu_asm_expression" => safe = false,
        kind if kind.starts_with("preproc_") => safe = false,
        _ => {}
    });
    Ok(FileDecls { meta: FileMeta { header, safe, decl_starts, includes }, declarations })
}

/// Second pass for one applicable file: direct calls and any other identifier use of a declared
/// function name (which makes that name's proofs uncertain).
fn second_pass(
    root: &Path,
    index: usize,
    path: &str,
    expected: &str,
    meta: &FileMeta,
    cpp: bool,
    declared: &HashSet<String>,
) -> Result<FileUses, ()> {
    let source = read_verified(&root.join(path), expected)?;
    let mut calls = Vec::new();
    let mut uncertain = Vec::new();
    let mut parser = parser_for(cpp);
    let Some(tree) = parser.as_mut().and_then(|parser| parser.parse(&source, None)) else {
        return Ok(FileUses { calls, uncertain });
    };
    let tree_root = tree.root_node();
    walk(tree_root, |node, parent, in_body| {
        if !matches!(node.kind(), "identifier" | "field_identifier" | "type_identifier" | "namespace_identifier")
            || meta.decl_starts.contains(&node.start_byte())
        {
            return;
        }
        if !cpp
            && parent.is_some_and(|parent| {
                matches!(parent.kind(), "struct_specifier" | "union_specifier" | "enum_specifier")
                    && parent.child_by_field_name("name") == Some(node)
            })
        {
            return;
        }
        let Some(name) = text(node, &source) else { return };
        if !declared.contains(name) {
            return;
        }
        if !meta.header
            && in_body
            && let Some(call) = parent
            && call.kind() == "call_expression"
            && call.child_by_field_name("function") == Some(node)
        {
            let args = call.child_by_field_name("arguments").map(|args| children(args).count());
            calls.push((name.to_string(), Call { file: index, start_byte: call.start_byte(), line: line(call), args }));
        } else {
            uncertain.push(name.to_string());
        }
    });
    Ok(FileUses { calls, uncertain })
}

pub(super) fn proofs(root: &Path, files: &[(String, String)]) -> super::Proofs {
    let mut out = super::Proofs::new();
    for cpp in [false, true] {
        let candidates: Vec<&(String, String)> = files.iter().filter(|(path, _)| applicable(path, cpp)).collect();
        if candidates.is_empty() {
            continue;
        }
        let headers: HashMap<&str, usize> =
            candidates.iter().enumerate().filter(|(_, (path, _))| is_header(path)).map(|(i, (path, _))| (path.as_str(), i)).collect();
        let mut metas: Vec<FileMeta> = Vec::with_capacity(candidates.len());
        let mut symbols: HashMap<String, Symbol> = HashMap::new();
        let mut failed = false;
        for (start, chunk) in candidates.chunks(PARSE_BATCH).enumerate() {
            let base = start * PARSE_BATCH;
            let batch: Vec<Result<FileDecls, ()>> = chunk
                .par_iter()
                .enumerate()
                .map(|(offset, (path, expected))| first_pass(root, base + offset, path, expected, is_header(path), cpp, &headers))
                .collect();
            if batch.iter().any(|item| item.is_err()) {
                failed = true;
                break;
            }
            for item in batch {
                let parsed = item.unwrap_or(FileDecls {
                    meta: FileMeta { header: false, safe: false, decl_starts: vec![], includes: vec![] },
                    declarations: vec![],
                });
                let file = metas.len();
                metas.push(parsed.meta);
                for mut decl in parsed.declarations {
                    decl.file = file;
                    symbols.entry(decl.name.clone()).or_default().declarations.push(decl);
                }
            }
        }
        if failed {
            continue;
        }
        let declared: HashSet<String> = symbols.keys().cloned().collect();
        for (start, chunk) in candidates.chunks(PARSE_BATCH).enumerate() {
            let base = start * PARSE_BATCH;
            let batch: Vec<Result<FileUses, ()>> = chunk
                .par_iter()
                .enumerate()
                .map(|(offset, (path, expected))| {
                    let index = base + offset;
                    second_pass(root, index, path, expected, &metas[index], cpp, &declared)
                })
                .collect();
            if batch.iter().any(|item| item.is_err()) {
                failed = true;
                break;
            }
            for uses in batch.into_iter().flatten() {
                for (name, call) in uses.calls {
                    if let Some(symbol) = symbols.get_mut(&name) {
                        symbol.calls.push(call);
                    }
                }
                for name in uses.uncertain {
                    if let Some(symbol) = symbols.get_mut(&name) {
                        symbol.uncertain = true;
                    }
                }
            }
        }
        if failed {
            continue;
        }
        let unit_safe = |file: usize| metas[file].safe && metas[file].includes.iter().all(|&(_, header)| metas[header].safe);
        for (name, symbol) in symbols {
            if symbol.uncertain || symbol.calls.is_empty() {
                continue;
            }
            let mut definitions = symbol.declarations.iter().filter(|decl| decl.definition);
            let Some(definition) = definitions.next() else { continue };
            if definitions.next().is_some()
                || !unit_safe(definition.file)
                || metas[definition.file].header
                || symbol.declarations.iter().any(|decl| !metas[decl.file].safe || decl.signature != definition.signature)
            {
                continue;
            }
            let mut callsites = HashMap::new();
            for call in symbol.calls {
                let proven = unit_safe(call.file)
                    && call.args == Some(definition.signature.parameters.len())
                    && symbol.declarations.iter().any(|decl| {
                        if decl.file == call.file {
                            decl.start_byte < call.start_byte
                        } else {
                            metas[call.file].includes.iter().any(|&(offset, header)| header == decl.file && offset < call.start_byte)
                        }
                    });
                callsites.entry((call.file, call.line)).and_modify(|all| *all &= proven).or_insert(proven);
            }
            for ((file, call_line), _) in callsites.into_iter().filter(|(_, proven)| *proven) {
                out.insert((candidates[file].0.clone(), call_line, name.clone()), (candidates[definition.file].0.clone(), definition.line));
            }
        }
    }
    out
}
