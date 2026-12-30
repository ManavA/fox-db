//! Source-only proofs for direct calls with a visible, compatible declaration.
//!
//! Parse files in bounded batches and keep only the facts needed to prove calls
//! across files. [`Facts`] are stored with the index, so a later run parses only the files that
//! changed. Only a function defined in a file whose preprocessing is safe can be proven, and few
//! files of a real project are, so the facts stay small.

use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use tree_sitter::Node;

const PARSE_BATCH: usize = 256;

/// Raise it when a file can give other facts than before.
const REVISION: u32 = 1;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Signature {
    result: String,
    parameters: Vec<String>,
}

struct ParsedDecl<'a> {
    name: Node<'a>,
    signature: Signature,
    definition: bool,
}

/// A declaration in a file, by its index in a pass or by its path in [`Facts`].
#[derive(Clone, Serialize, Deserialize)]
struct Decl<F> {
    file: F,
    signature: Signature,
    definition: bool,
    start_byte: usize,
    line: u32,
}

impl<F> Decl<F> {
    fn at<G>(self, file: G) -> Decl<G> {
        Decl { file, signature: self.signature, definition: self.definition, start_byte: self.start_byte, line: self.line }
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Call<F> {
    file: F,
    start_byte: usize,
    line: u32,
    args: Option<usize>,
}

/// Files that use a name in a way that rules out a proof. A few are enough to know that it stays
/// ruled out when another file changes.
#[derive(Clone, Serialize, Deserialize)]
struct Spoilers<F> {
    files: Vec<F>,
    more: bool,
}

const SPOILERS: usize = 4;

impl<F> Default for Spoilers<F> {
    fn default() -> Self {
        Self { files: Vec::new(), more: false }
    }
}

impl<F> Spoilers<F> {
    fn add(&mut self, file: F) {
        if self.files.len() < SPOILERS {
            self.files.push(file);
        } else {
            self.more = true;
        }
    }

    fn any(&self) -> bool {
        self.more || !self.files.is_empty()
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Symbol<F> {
    declarations: Vec<Decl<F>>,
    calls: Vec<Call<F>>,
    spoilers: Spoilers<F>,
}

impl<F> Default for Symbol<F> {
    fn default() -> Self {
        Self { declarations: Vec::new(), calls: Vec::new(), spoilers: Spoilers::default() }
    }
}

/// A file whose preprocessing cannot change what its text means.
#[derive(Clone, Serialize, Deserialize)]
struct Safe {
    header: bool,
    /// Where it includes which project header.
    includes: Vec<(usize, String)>,
}

struct FileFacts {
    /// None for a file that proves nothing.
    safe: Option<Safe>,
    declarations: Vec<(String, Decl<()>)>,
    calls: Vec<(String, Call<()>)>,
    uncertain: Vec<String>,
}

/// What the files of one language (C or C++) say about the functions that a proof could name.
#[derive(Clone, Default, Serialize, Deserialize)]
struct Pass {
    safe: BTreeMap<String, Safe>,
    symbols: BTreeMap<String, Symbol<String>>,
}

/// The facts of all files. A pass is None while the project has no source file of its language.
#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Facts {
    revision: u32,
    passes: [Option<Pass>; 2],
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

fn file_facts(root: &Path, path: &str, expected: &str, cpp: bool, headers: &HashSet<&str>) -> Result<FileFacts, ()> {
    let source = read_verified(&root.join(path), expected)?;
    let header = is_header(path);
    let mut facts = FileFacts { safe: None, declarations: Vec::new(), calls: Vec::new(), uncertain: Vec::new() };
    let mut includes = Vec::new();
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
                let decl = Decl { file: (), signature: decl.signature, definition: decl.definition, start_byte, line };
                facts.declarations.push((name.to_string(), decl));
            }
        }
    }
    walk(tree_root, |node, parent, in_body| {
        match node.kind() {
            "preproc_include" if !header && parent == Some(tree_root) => {
                let header = include_path(node, &source).and_then(|include| {
                    let relative = Path::new(path).parent()?.join(include);
                    headers.get(relative.to_str()?).map(|header| header.to_string())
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
                facts.calls.push((name.to_string(), Call { file: (), start_byte: call.start_byte(), line: line(call), args }));
            }
        } else {
            uncertain.insert(name);
        }
    });
    if safe {
        facts.safe = Some(Safe { header, includes });
    } else {
        facts.calls.clear();
    }
    facts.uncertain = uncertain.into_iter().map(str::to_owned).collect();
    Ok(facts)
}

impl Pass {
    /// None when a file is no longer the one that was indexed, so the facts prove nothing.
    fn gather(root: &Path, files: &[(&str, &str)], cpp: bool) -> Option<Pass> {
        let headers: HashSet<&str> = files.iter().map(|(path, _)| *path).filter(|path| is_header(path)).collect();
        let mut safe: HashMap<usize, Safe> = HashMap::new();
        let mut symbols: HashMap<String, Symbol<usize>> = HashMap::new();
        let mut spoiled: HashMap<String, Spoilers<usize>> = HashMap::new();
        for (start, chunk) in files.chunks(PARSE_BATCH).enumerate() {
            let batch: Vec<_> = chunk.par_iter().map(|(path, expected)| file_facts(root, path, expected, cpp, &headers)).collect();
            for (offset, facts) in batch.into_iter().enumerate() {
                let (index, facts) = (start * PARSE_BATCH + offset, facts.ok()?);
                for (name, decl) in facts.declarations {
                    symbols.entry(name).or_default().declarations.push(decl.at(index));
                }
                for name in facts.uncertain {
                    spoiled.entry(name).or_default().add(index);
                }
                for (name, Call { start_byte, line, args, .. }) in facts.calls {
                    symbols.entry(name).or_default().calls.push(Call { file: index, start_byte, line, args });
                }
                if let Some(meta) = facts.safe {
                    safe.insert(index, meta);
                }
            }
        }
        // Verify the hashes again: a file that changed since we read it proves nothing.
        if files.par_iter().any(|(path, hash)| read_verified(&root.join(path), hash).is_err()) {
            return None;
        }
        let path = |index: usize| files[index].0.to_string();
        symbols
            .retain(|_, symbol| symbol.declarations.iter().any(|decl| decl.definition && safe.get(&decl.file).is_some_and(|f| !f.header)));
        let symbols = symbols
            .into_iter()
            .map(|(name, symbol)| {
                let spoilers = spoiled.remove(&name).unwrap_or_default();
                let of_path = |Call { file, start_byte, line, args }| Call { file: path(file), start_byte, line, args };
                let symbol = Symbol {
                    declarations: symbol
                        .declarations
                        .into_iter()
                        .map(|decl| (path(decl.file), decl))
                        .map(|(at, decl)| decl.at(at))
                        .collect(),
                    calls: symbol.calls.into_iter().map(of_path).collect(),
                    spoilers: Spoilers { files: spoilers.files.into_iter().map(path).collect(), more: spoilers.more },
                };
                (name, symbol)
            })
            .collect();
        Some(Pass { safe: safe.into_iter().map(|(index, meta)| (path(index), meta)).collect(), symbols })
    }

    fn provable(&self, symbol: &Symbol<String>) -> bool {
        symbol.declarations.iter().any(|decl| decl.definition && self.safe.get(&decl.file).is_some_and(|file| !file.header))
    }

    /// Take the facts of `changed` in place of what is known of those files, and forget `gone`.
    /// None when these files alone cannot tell the new state.
    fn update(&mut self, root: &Path, changed: &[(&str, &str)], gone: &HashSet<&str>, cpp: bool, headers: &HashSet<&str>) -> Option<()> {
        let facts: Vec<_> = changed.par_iter().map(|(path, expected)| file_facts(root, path, expected, cpp, headers)).collect();
        let old: HashSet<&str> = gone.iter().copied().chain(changed.iter().map(|(path, _)| *path)).collect();
        self.safe.retain(|path, _| !old.contains(path.as_str()));
        for symbol in self.symbols.values_mut() {
            symbol.declarations.retain(|decl| !old.contains(decl.file.as_str()));
            symbol.calls.retain(|call| !old.contains(call.file.as_str()));
            symbol.spoilers.files.retain(|path| !old.contains(path.as_str()));
        }
        for ((path, _), facts) in changed.iter().zip(facts) {
            let facts = facts.ok()?;
            let defines = facts.safe.as_ref().is_some_and(|file| !file.header);
            if let Some(meta) = facts.safe {
                self.safe.insert(path.to_string(), meta);
            }
            for (name, decl) in facts.declarations {
                match self.symbols.get_mut(&name) {
                    Some(symbol) => symbol.declarations.push(decl.at(path.to_string())),
                    // Other files may name a function that could not be proven before.
                    None if defines && decl.definition => return None,
                    None => {}
                }
            }
            for name in facts.uncertain {
                if let Some(symbol) = self.symbols.get_mut(&name) {
                    symbol.spoilers.add(path.to_string());
                }
            }
            for (name, Call { start_byte, line, args, .. }) in facts.calls {
                if let Some(symbol) = self.symbols.get_mut(&name) {
                    symbol.calls.push(Call { file: path.to_string(), start_byte, line, args });
                }
            }
        }
        let known: Vec<bool> = self.symbols.values().map(|symbol| self.provable(symbol)).collect();
        let mut known = known.into_iter();
        self.symbols.retain(|_, _| known.next() == Some(true));
        // The files we remember no longer rule the name out, but others that we did not count may.
        (!self.symbols.values().any(|symbol| symbol.spoilers.more && symbol.spoilers.files.is_empty())).then_some(())
    }

    fn unit_safe(&self, file: &str) -> bool {
        self.safe.get(file).is_some_and(|meta| meta.includes.iter().all(|(_, header)| self.safe.contains_key(header)))
    }

    fn prove(&self, out: &mut super::Proofs) {
        for (name, symbol) in &self.symbols {
            if symbol.spoilers.any() || symbol.calls.is_empty() {
                continue;
            }
            let mut definitions = symbol.declarations.iter().filter(|decl| decl.definition);
            let Some(definition) = definitions.next() else { continue };
            if definitions.next().is_some()
                || !self.unit_safe(&definition.file)
                || self.safe[&definition.file].header
                || symbol.declarations.iter().any(|decl| !self.safe.contains_key(&decl.file) || decl.signature != definition.signature)
            {
                continue;
            }
            let mut callsites = HashMap::new();
            for call in &symbol.calls {
                let proven = self.unit_safe(&call.file)
                    && call.args == Some(definition.signature.parameters.len())
                    && symbol.declarations.iter().any(|decl| {
                        if decl.file == call.file {
                            decl.start_byte < call.start_byte
                        } else {
                            self.safe[&call.file].includes.iter().any(|(offset, header)| *header == decl.file && *offset < call.start_byte)
                        }
                    });
                callsites.entry((&call.file, call.line)).and_modify(|all| *all &= proven).or_insert(proven);
            }
            for ((file, call_line), _) in callsites.into_iter().filter(|(_, proven)| *proven) {
                out.insert((file.clone(), call_line, name.clone()), (definition.file.clone(), definition.line));
            }
        }
    }
}

fn of_language<'a>(files: &'a HashMap<String, String>, cpp: bool) -> Vec<(&'a str, &'a str)> {
    let mut found: Vec<_> =
        files.iter().filter(|(path, _)| applicable(path, cpp)).map(|(path, hash)| (path.as_str(), hash.as_str())).collect();
    found.sort_unstable();
    found
}

impl Facts {
    /// Parse every file. `files` holds their content hashes.
    pub(super) fn gather(root: &Path, files: &HashMap<String, String>) -> Option<Facts> {
        let mut passes = [None, None];
        for (cpp, pass) in [false, true].into_iter().zip(&mut passes) {
            let files = of_language(files, cpp);
            if files.iter().any(|(path, _)| !is_header(path)) {
                *pass = Some(Pass::gather(root, &files, cpp)?);
            }
        }
        Some(Facts { revision: REVISION, passes })
    }

    /// The facts after the files `before` became `files`, or None when all have to be parsed.
    pub(super) fn update(mut self, root: &Path, before: &HashMap<String, String>, files: &HashMap<String, String>) -> Option<Facts> {
        if self.revision != REVISION {
            return None;
        }
        for (cpp, pass) in [false, true].into_iter().zip(&mut self.passes) {
            let now = of_language(files, cpp);
            let changed: Vec<_> = now.iter().copied().filter(|(path, hash)| before.get(*path).is_none_or(|old| old != hash)).collect();
            let gone: HashSet<&str> =
                before.keys().map(String::as_str).filter(|path| applicable(path, cpp) && !files.contains_key(*path)).collect();
            if changed.is_empty() && gone.is_empty() {
                continue;
            }
            // A header that comes or goes changes what an `#include` elsewhere means.
            if gone.iter().any(|path| is_header(path)) || changed.iter().any(|(path, _)| is_header(path) && !before.contains_key(*path)) {
                return None;
            }
            // Most of the project: parsing it all is no slower.
            if changed.len() > PARSE_BATCH && changed.len() * 2 > now.len() {
                return None;
            }
            let Some(pass) = pass else {
                if changed.iter().any(|(path, _)| !is_header(path)) {
                    return None;
                }
                continue;
            };
            let headers = now.iter().map(|(path, _)| *path).filter(|path| is_header(path)).collect();
            pass.update(root, &changed, &gone, cpp, &headers)?;
        }
        Some(self)
    }

    pub(super) fn proofs(&self) -> super::Proofs {
        let mut out = super::Proofs::new();
        self.passes.iter().flatten().for_each(|pass| pass.prove(&mut out));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hashes(root: &Path, files: &BTreeMap<String, String>) -> HashMap<String, String> {
        for (path, text) in files {
            std::fs::write(root.join(path), text).unwrap();
        }
        files.iter().map(|(path, text)| (path.clone(), crate::tsindex::content_hash(text.as_bytes()))).collect()
    }

    /// A small random file: some are safe, some have a macro, some name a function elsewhere.
    fn random_file(pick: &mut impl FnMut(usize) -> usize, header: bool) -> String {
        let mut text = String::new();
        if !header && pick(4) != 0 {
            text += &format!("#include \"h{}.h\"\n", pick(3));
        }
        if pick(20) == 0 {
            text += "#define X 1\n";
        }
        for _ in 0..pick(4) {
            let name = pick(5);
            let parameters = ["void", "int a"][pick(12) / 11];
            text += &match (pick(24), header) {
                (0..=3, false) => format!("int f{name}({parameters}) {{ return 0; }}\n"),
                (4..=7, _) | (_, true) => format!("int f{name}({parameters});\n"),
                (8, _) => format!("int (*p{})(void) = f{name};\n", pick(9)),
                _ => format!("int g{}(void) {{ return f{name}(); }}\n", pick(99)),
            };
        }
        text
    }

    #[test]
    fn facts_of_changed_files_prove_what_all_files_prove() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut updated, mut proven) = (0, 0);
        for seed in 1..=150_u64 {
            let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15);
            let mut pick = |n: usize| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                (state >> 20) as usize % n
            };
            let root = tmp.path().join(seed.to_string());
            std::fs::create_dir(&root).unwrap();
            let mut files: BTreeMap<String, String> = BTreeMap::new();
            for i in 0..9 {
                let path = ["h0.h", "h1.h", "h2.h", "a.c", "b.c", "c.c", "d.c", "e.cpp", "f.cpp"][i];
                files.insert(path.into(), random_file(&mut pick, i < 3));
            }
            let mut before = hashes(&root, &files);
            let mut facts = Facts::gather(&root, &before).unwrap();
            for _ in 0..25 {
                let path = ["h0.h", "h1.h", "h2.h", "a.c", "b.c", "c.c", "d.c", "e.cpp", "f.cpp"][pick(9)];
                if pick(8) == 0 {
                    files.remove(path);
                    let _ = std::fs::remove_file(root.join(path));
                } else {
                    files.insert(path.into(), random_file(&mut pick, path.ends_with('h')));
                }
                let now = hashes(&root, &files);
                let all = Facts::gather(&root, &now).unwrap();
                if let Some(next) = facts.update(&root, &before, &now) {
                    assert_eq!(next.proofs(), all.proofs(), "seed {seed}, {path}: {files:#?}");
                    updated += 1;
                    facts = next;
                } else {
                    facts = all;
                }
                proven += facts.proofs().len();
                before = now;
            }
        }
        assert!(updated > 300 && proven > 300, "{updated} updates, {proven} proofs");
    }

    #[test]
    fn an_edit_reads_only_the_edited_file() {
        let tmp = tempfile::tempdir().unwrap();
        let mut files: BTreeMap<String, String> = [
            ("t.h", "int target(void);\n"),
            ("t.c", "#include \"t.h\"\nint target(void) { return 0; }\n"),
            ("a.c", "#include \"t.h\"\nint a(void) { return target(); }\n"),
        ]
        .map(|(path, text)| (path.to_string(), text.to_string()))
        .into();
        let before = hashes(tmp.path(), &files);
        let facts = Facts::gather(tmp.path(), &before).unwrap();
        assert_eq!(facts.proofs().len(), 1);
        files.insert("a.c".into(), "#include \"t.h\"\n\nint a(void) { return target(); }\n".into());
        let now = hashes(tmp.path(), &files);
        for unread in ["t.h", "t.c"] {
            std::fs::remove_file(tmp.path().join(unread)).unwrap();
        }
        let facts = facts.update(tmp.path(), &before, &now).unwrap();
        assert_eq!(facts.proofs().into_iter().collect::<Vec<_>>(), [(("a.c".into(), 3, "target".into()), ("t.c".into(), 2))]);
    }
}
