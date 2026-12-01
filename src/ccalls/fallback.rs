//! Source-only proofs for direct calls with a visible, compatible declaration.

use std::collections::HashMap;
use std::path::Path;
use tree_sitter::Node;

#[derive(Clone, PartialEq, Eq)]
struct Signature {
    result: String,
    parameters: Vec<String>,
}

struct Declaration<'a> {
    name: Node<'a>,
    signature: Signature,
    definition: bool,
}

struct Input<'a> {
    path: &'a str,
    source: &'a [u8],
    tree: tree_sitter::Tree,
    header: bool,
}

#[derive(Default)]
struct Symbol<'a> {
    declarations: Vec<(usize, Declaration<'a>)>,
    calls: Vec<(usize, Node<'a>, Node<'a>)>,
    uncertain: bool,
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

fn declaration<'a>(node: Node<'a>, source: &[u8], cpp: bool) -> Option<Declaration<'a>> {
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
    Some(Declaration { name, signature: Signature { result: scalar(ty, source)?, parameters: types }, definition })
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

fn include_path<'a>(node: Node<'_>, source: &'a [u8]) -> Option<&'a str> {
    let node = node.child_by_field_name("path")?;
    let path = text(node, source)?.strip_prefix('"')?.strip_suffix('"')?;
    (!path.is_empty() && path.split('/').all(|part| !part.is_empty() && !matches!(part, "." | ".."))).then_some(path)
}

fn line(node: Node<'_>) -> u32 {
    (node.start_position().row + 1) as u32
}

pub(super) fn proofs(files: &[(String, Vec<u8>)]) -> super::Proofs {
    let mut proofs = super::Proofs::new();
    for cpp in [false, true] {
        let mut parser = tree_sitter::Parser::new();
        let language = if cpp { tree_sitter_cpp::LANGUAGE.into() } else { tree_sitter_c::LANGUAGE.into() };
        if parser.set_language(&language).is_err() {
            continue;
        }
        let inputs = files
            .iter()
            .filter_map(|(path, source)| {
                let header = is_header(path);
                let applicable = if cpp {
                    matches!(extension(path), "C" | "cc" | "cpp" | "cxx" | "c++" | "h" | "H" | "hh" | "hpp" | "hxx")
                } else {
                    matches!(extension(path), "c" | "h")
                };
                applicable.then_some(())?;
                Some(Input { path, source, tree: parser.parse(source, None)?, header })
            })
            .collect::<Vec<_>>();
        collect(&inputs, cpp, &mut proofs);
    }
    proofs
}

fn collect(inputs: &[Input<'_>], cpp: bool, proofs: &mut super::Proofs) {
    let headers =
        inputs.iter().enumerate().filter(|(_, input)| input.header).map(|(index, input)| (input.path, index)).collect::<HashMap<_, _>>();
    let mut safe = vec![true; inputs.len()];
    let mut includes = vec![Vec::new(); inputs.len()];
    let mut symbols = HashMap::<&str, Symbol<'_>>::new();
    let declarations = inputs
        .iter()
        .enumerate()
        .map(|(index, input)| {
            children(input.tree.root_node())
                .filter_map(|node| declaration(node, input.source, cpp))
                .map(|decl| {
                    let id = decl.name.id();
                    if let Some(name) = text(decl.name, input.source) {
                        symbols.entry(name).or_default().declarations.push((index, decl));
                    }
                    id
                })
                .collect::<std::collections::HashSet<_>>()
        })
        .collect::<Vec<_>>();
    for (index, input) in inputs.iter().enumerate() {
        let root = input.tree.root_node();
        safe[index] = !root.has_error()
            && std::str::from_utf8(input.source).is_ok()
            && !input.source.windows(2).any(|pair| matches!(pair, b"??" | b"%:" | b"\\u" | b"\\U" | b"\\\n" | b"\\\r"));
        walk(root, |node, parent, in_body| {
            match node.kind() {
                "preproc_include" if !input.header && parent == Some(root) => {
                    let header = include_path(node, input.source).and_then(|path| {
                        let relative = Path::new(input.path).parent()?.join(path);
                        headers.get(relative.to_str()?).copied()
                    });
                    if let Some(header) = header {
                        includes[index].push((node.start_byte(), header));
                    } else {
                        safe[index] = false;
                    }
                }
                "using_declaration" | "namespace_alias_definition" | "asm_statement" | "gnu_asm_expression" => safe[index] = false,
                kind if kind.starts_with("preproc_") => safe[index] = false,
                _ => {}
            }
            if !matches!(node.kind(), "identifier" | "field_identifier" | "type_identifier" | "namespace_identifier")
                || declarations[index].contains(&node.id())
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

            let Some(name) = text(node, input.source) else { return };
            let Some(symbol) = symbols.get_mut(name) else { return };
            if !input.header
                && in_body
                && let Some(call) = parent
                && call.kind() == "call_expression"
                && call.child_by_field_name("function") == Some(node)
            {
                symbol.calls.push((index, node, call));
            } else {
                symbol.uncertain = true;
            }
        });
    }
    for (name, symbol) in symbols {
        if symbol.uncertain || symbol.calls.is_empty() {
            continue;
        }
        let mut definitions = symbol.declarations.iter().filter(|(_, decl)| decl.definition);
        let Some((definition_file, definition)) = definitions.next() else { continue };
        if definitions.next().is_some()
            || !unit_safe(*definition_file, &safe, &includes)
            || inputs[*definition_file].header
            || symbol.declarations.iter().any(|(file, decl)| !safe[*file] || decl.signature != definition.signature)
        {
            continue;
        }
        let mut callsites = HashMap::new();
        for (file, call, expression) in symbol.calls {
            let argument_count = expression.child_by_field_name("arguments").map(|args| children(args).count());
            let proven = unit_safe(file, &safe, &includes)
                && argument_count == Some(definition.signature.parameters.len())
                && symbol.declarations.iter().any(|(decl_file, decl)| {
                    if *decl_file == file {
                        decl.name.start_byte() < call.start_byte()
                    } else {
                        includes[file].iter().any(|&(offset, header)| header == *decl_file && offset < call.start_byte())
                    }
                });
            callsites.entry((file, line(call))).and_modify(|all| *all &= proven).or_insert(proven);
        }
        for ((file, call_line), _) in callsites.into_iter().filter(|(_, proven)| *proven) {
            proofs.insert(
                (inputs[file].path.to_owned(), call_line, name.to_owned()),
                (inputs[*definition_file].path.to_owned(), line(definition.name)),
            );
        }
    }
}

fn unit_safe(file: usize, safe: &[bool], includes: &[Vec<(usize, usize)>]) -> bool {
    safe[file] && includes[file].iter().all(|&(_, header)| safe[header])
}
