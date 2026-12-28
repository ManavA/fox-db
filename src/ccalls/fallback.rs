//! Source-only proofs for direct calls with a visible, compatible declaration.
//!
//! Parse files in bounded batches and keep only the facts needed to prove calls
//! across files.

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
}

struct FileMeta {
    header: bool,
    safe: bool,
    includes: Vec<(usize, usize)>,
}

struct FileFacts {
    meta: FileMeta,
    declarations: Vec<Decl>,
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

fn file_facts(root: &Path, index: usize, path: &str, expected: &str, cpp: bool, headers: &HashMap<&str, usize>) -> Result<FileFacts, ()> {
    let source = read_verified(&root.join(path), expected)?;
    let header = is_header(path);
    let mut facts = FileFacts {
        meta: FileMeta { header, safe: false, includes: Vec::new() },
        declarations: Vec::new(),
        calls: Vec::new(),
        uncertain: Vec::new(),
    };
    let mut decl_starts = HashSet::new();
    let mut uncertain = HashSet::new();
    let mut parser = parser_for(cpp);
    let Some(tree) = parser.as_mut().and_then(|parser| parser.parse(&source, None)) else {
        return Ok(facts);
    };
    let mut safe = std::str::from_utf8(&source).is_ok()
        && !source.windows(2).any(|pair| matches!(pair, b"??" | b"%:" | b"\\u" | b"\\U" | b"\\\n" | b"\\\r"));
    let tree_root = tree.root_node();
    safe = safe && !tree_root.has_error();
    for node in children(tree_root) {
        if let Some(decl) = declaration(node, &source, cpp) {
            let start_byte = decl.name.start_byte();
            let line = line(decl.name);
            decl_starts.insert(start_byte);
            if let Some(name) = text(decl.name, &source) {
                facts.declarations.push(Decl {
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
    walk(tree_root, |node, parent, in_body| {
        match node.kind() {
            "preproc_include" if !header && parent == Some(tree_root) => {
                let header = include_path(node, &source).and_then(|include| {
                    let relative = Path::new(path).parent()?.join(include);
                    headers.get(relative.to_str()?).copied()
                });
                if let Some(header) = header {
                    facts.meta.includes.push((node.start_byte(), header));
                } else {
                    safe = false;
                }
            }
            "using_declaration" | "namespace_alias_definition" | "asm_statement" | "gnu_asm_expression" => safe = false,
            kind if kind.starts_with("preproc_") => safe = false,
            _ => {}
        }
        if !matches!(node.kind(), "identifier" | "field_identifier" | "type_identifier" | "namespace_identifier")
            || decl_starts.contains(&node.start_byte())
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
        if !header
            && in_body
            && let Some(call) = parent
            && call.kind() == "call_expression"
            && call.child_by_field_name("function") == Some(node)
        {
            if safe {
                let args = call.child_by_field_name("arguments").map(|args| children(args).count());
                facts.calls.push((name.to_string(), Call { file: index, start_byte: call.start_byte(), line: line(call), args }));
            }
        } else {
            uncertain.insert(name);
        }
    });
    facts.meta.safe = safe;
    if !safe {
        facts.calls.clear();
    }
    facts.uncertain = uncertain.into_iter().map(str::to_owned).collect();
    Ok(facts)
}

pub(super) fn proofs(root: &Path, files: &[(String, String)]) -> super::Proofs {
    let mut out = super::Proofs::new();
    for cpp in [false, true] {
        let candidates: Vec<&(String, String)> = files.iter().filter(|(path, _)| applicable(path, cpp)).collect();
        if candidates.iter().all(|(path, _)| is_header(path)) {
            continue;
        }
        let headers: HashMap<&str, usize> =
            candidates.iter().enumerate().filter(|(_, (path, _))| is_header(path)).map(|(i, (path, _))| (path.as_str(), i)).collect();
        let mut metas: Vec<FileMeta> = Vec::with_capacity(candidates.len());
        let mut symbols: HashMap<String, Symbol> = HashMap::new();
        let mut uncertain = HashSet::new();
        for (start, chunk) in candidates.chunks(PARSE_BATCH).enumerate() {
            let base = start * PARSE_BATCH;
            let batch: Vec<_> = chunk
                .par_iter()
                .enumerate()
                .map(|(offset, (path, expected))| file_facts(root, base + offset, path, expected, cpp, &headers))
                .collect();
            for item in batch {
                let Ok(facts) = item else { break };
                metas.push(facts.meta);
                for decl in facts.declarations {
                    symbols.entry(decl.name.clone()).or_default().declarations.push(decl);
                }
                for name in facts.uncertain {
                    if let Some(symbol) = symbols.get_mut(&name) {
                        symbol.calls.clear();
                    }
                    uncertain.insert(name);
                }
                for (name, call) in facts.calls {
                    if !uncertain.contains(&name) {
                        symbols.entry(name).or_default().calls.push(call);
                    }
                }
            }
            if metas.len() != base + chunk.len() {
                break;
            }
        }
        // If a file changed since we collected its facts, they cannot prove calls
        // in this language. Verify the hashes without parsing the files again.
        if metas.len() != candidates.len() || candidates.par_iter().any(|(path, hash)| read_verified(&root.join(path), hash).is_err()) {
            continue;
        }
        let unit_safe = |file: usize| metas[file].safe && metas[file].includes.iter().all(|&(_, header)| metas[header].safe);
        for (name, symbol) in symbols {
            if uncertain.contains(&name) || symbol.calls.is_empty() {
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
