use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::Value;

use super::Proofs;

type Location = (String, u32);
type Site = (String, u32, String);

#[derive(Deserialize)]
struct CompileEntry {
    directory: PathBuf,
    file: PathBuf,
    arguments: Option<Vec<String>>,
    command: Option<String>,
}

struct Declaration {
    name: String,
    mangled: String,
    signature: String,
    previous: Option<String>,
    definition: Option<Location>,
    internal: bool,
    c_inline: bool,
    virtual_method: bool,
    redirected: bool,
}

#[derive(Default)]
struct Unit {
    c_language: bool,
    declarations: HashMap<String, Declaration>,
    calls: Vec<(Site, Option<String>)>,
}

struct Sources<'a> {
    root: &'a Path,
    files: HashMap<PathBuf, Option<Source>>,
}

struct Source {
    path: String,
    bytes: Vec<u8>,
    line_starts: Vec<usize>,
}

/// Translation units compiled for proofs; a bigger database gets none, and its calls stay guesses.
const MAX_ENTRIES: usize = 5_000;
/// Time one translation unit may take; a slower one gets no proofs, like a failed compile.
const COMPILE_DEADLINE: Duration = Duration::from_secs(20);
/// Time one index pass may spend replaying the whole database. Every unit is needed to prove a
/// call, so a replay cut short gives no proofs at all.
const PASS_DEADLINE: Duration = Duration::from_secs(60);

pub(super) fn proofs<'a>(root: &Path, database: &[u8], indexed: impl Iterator<Item = &'a str>) -> Option<Proofs> {
    proofs_within(PASS_DEADLINE, root, database, indexed)
}

fn proofs_within<'a>(limit: Duration, root: &Path, database: &[u8], indexed: impl Iterator<Item = &'a str>) -> Option<Proofs> {
    let start = Instant::now();
    let root = root.canonicalize().ok()?;
    let entries: Vec<CompileEntry> = serde_json::from_slice(database).ok()?;
    if entries.len() > MAX_ENTRIES {
        return None;
    }
    let mut seen = HashSet::new();
    let mut compilers = HashMap::new();
    let entries = entries
        .into_iter()
        .map(|entry| {
            let arguments = entry.arguments.or_else(|| split_command(&entry.command?))?;
            let program = Path::new(arguments.first()?);
            let name = program.file_name()?.to_str()?;
            if !clang_driver(name) {
                return None;
            }
            let clang = compilers.entry(name.to_owned()).or_insert_with(|| find_compiler(name)).as_ref()?.clone();
            if program != Path::new(name) && (!program.is_absolute() || program.canonicalize().ok()? != clang.canonicalize().ok()?) {
                return None;
            }
            let directory = root.join(&entry.directory).canonicalize().ok()?;
            let file = directory.join(&entry.file).canonicalize().ok()?;
            file.strip_prefix(&root).ok()?;
            if !seen.insert(file.clone()) {
                return None;
            }
            Some((clang, arguments, directory, file))
        })
        .collect::<Option<Vec<_>>>()?;
    let mut unlisted = Vec::new();
    for path in indexed {
        let extension = Path::new(path).extension().and_then(|ext| ext.to_str()).unwrap_or_default().to_ascii_lowercase();
        if !matches!(extension.as_str(), "h" | "hh" | "hpp" | "hxx") && !seen.contains(&root.join(path).canonicalize().ok()?) {
            unlisted.push(inert_source(fs::read(root.join(path)).ok()?)?);
        }
    }
    let mut sources = Sources { root: &root, files: HashMap::new() };
    let mut units = Vec::new();
    for (clang, arguments, directory, mut file) in entries {
        let left = limit.checked_sub(start.elapsed())?;
        let (ast, c_language) = compile(&clang, &arguments[1..], &directory, &file, left.min(COMPILE_DEADLINE))?;
        let mut unit = Unit { c_language, ..Unit::default() };
        unit.walk(&ast, &directory, &mut file, false, false, &mut sources);
        units.push(unit);
    }
    // A unit outside the database can still define a function under a callee's
    // source or linker name. Keep only calls whose names no such unit spells.
    Some(combine(units, |name| {
        let mut words = name.split(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '_')).filter(|word| !word.is_empty());
        words.any(|word| unlisted.iter().any(|source| spells_identifier(source, word)))
    }))
}

fn spells_identifier(source: &[u8], word: &str) -> bool {
    let identifier = |byte: &u8| byte.is_ascii_alphanumeric() || *byte == b'_';
    source.windows(word.len()).enumerate().any(|(at, bytes)| {
        bytes == word.as_bytes()
            && !at.checked_sub(1).and_then(|before| source.get(before)).is_some_and(identifier)
            && !source.get(at + word.len()).is_some_and(identifier)
    })
}

/// The bytes of a unit whose preprocessing cannot form or rename identifiers.
fn inert_source(source: Vec<u8>) -> Option<Vec<u8>> {
    let spelled = |text: &[u8]| source.windows(text.len()).any(|bytes| bytes == text);
    let unsafe_text: [&[u8]; 9] = [b"#", b"??", b"%:", b"\\u", b"\\U", b"\\\n", b"\\\r", b"asm", b"_Pragma"];
    (std::str::from_utf8(&source).is_ok() && !unsafe_text.iter().any(|text| spelled(text))).then_some(source)
}

fn clang_driver(name: &str) -> bool {
    let name = name.strip_suffix(".exe").unwrap_or(name);
    let suffix = name.strip_prefix("clang++").or_else(|| name.strip_prefix("clang"));
    suffix.is_some_and(|suffix| {
        suffix.is_empty()
            || suffix
                .strip_prefix('-')
                .is_some_and(|version| version.split('.').all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit())))
    })
}

fn find_compiler(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .filter(|directory| directory.is_absolute())
        .map(|directory| directory.join(name))
        .find(|clang| compiler(clang).arg("--version").stdout(Stdio::null()).status().is_ok_and(|status| status.success()))
}

fn compiler(clang: &Path) -> Command {
    let mut command = Command::new(clang);
    command.env_remove("CCC_OVERRIDE_OPTIONS").stderr(Stdio::null());
    command
}

fn compile(clang: &Path, arguments: &[String], directory: &Path, file: &Path, deadline: Duration) -> Option<(Value, bool)> {
    let flags = compile_flags(arguments, directory, file)?;
    let cpp_driver = clang.file_name()?.to_str()?.starts_with("clang++");
    let c_language = flags.windows(2).rev().find(|pair| pair[0] == "-x").map_or_else(
        || !cpp_driver && matches!(file.extension().and_then(|ext| ext.to_str()), Some("c" | "h" | "i")),
        |pair| matches!(pair[1].as_str(), "c" | "c-header"),
    );
    let mut command = compiler(clang);
    command.current_dir(directory).args(["--no-default-config", "-fsyntax-only", "-Xclang", "-ast-dump=json"]);
    command.args(flags).arg("--").arg(file);
    let stdout = run_bounded(command, deadline)?;
    Some((serde_json::from_slice(&stdout).ok()?, c_language))
}

/// The stdout of a successful run, or None when it fails or outlives `deadline` (it is killed).
fn run_bounded(mut command: Command, deadline: Duration) -> Option<Vec<u8>> {
    let mut child = command.stdout(Stdio::piped()).spawn().ok()?;
    let mut out = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        out.read_to_end(&mut bytes).map(|_| bytes)
    });
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let bytes = reader.join().ok()?.ok()?;
                return status.success().then_some(bytes);
            }
            Ok(None) if start.elapsed() < deadline => std::thread::sleep(Duration::from_millis(10)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

fn compile_flags(arguments: &[String], directory: &Path, file: &Path) -> Option<Vec<String>> {
    // Forward only options whose syntax and effects are known. In particular, do
    // not pass driver forwarding options, plugins, response files or build outputs.
    let mut flags = Vec::new();
    let mut source_count = 0;
    let mut arguments = arguments.iter();
    while let Some(arg) = arguments.next() {
        if arg.starts_with('@') {
            return None;
        }
        match arg.as_str() {
            "-o" | "-MF" | "-MT" | "-MQ" | "-MJ" => {
                arguments.next()?;
            }
            "-c" | "-S" | "-pipe" | "-MD" | "-MMD" | "-MP" | "-MG" => {}
            "-I" | "-D" | "-U" | "-isystem" | "-iquote" | "-idirafter" | "-include" | "-imacros" | "-isysroot" | "--sysroot"
            | "-target" | "--target" => {
                let value = arguments.next()?;
                if value.starts_with(['@', '-']) {
                    return None;
                }
                flags.extend([arg.clone(), value.clone()]);
            }
            "-x" => {
                let language = arguments.next()?;
                if !matches!(language.as_str(), "c" | "c++" | "c-header" | "c++-header") {
                    return None;
                }
                flags.extend([arg.clone(), language.clone()]);
            }
            "-pthread" | "-nostdinc" | "-nostdinc++" | "-m32" | "-m64" | "-ansi" | "-fexceptions" | "-fno-exceptions" | "-frtti"
            | "-fno-rtti" | "-fPIC" | "-fpic" | "-fPIE" | "-fpie" | "-fno-pic" | "-fno-pie" | "-ffreestanding" | "-fno-builtin"
            | "-funsigned-char" | "-fsigned-char" | "-fshort-wchar" | "-pedantic" | "-pedantic-errors" | "-w" => flags.push(arg.clone()),
            _ if ["-I", "-D", "-U", "-std=", "--std=", "--sysroot=", "--target=", "-march=", "-mcpu=", "-mtune="]
                .iter()
                .any(|prefix| arg.starts_with(prefix)) =>
            {
                flags.push(arg.clone());
            }
            "-O" | "-O0" | "-O1" | "-O2" | "-O3" | "-O4" | "-Og" | "-Os" | "-Oz" | "-Ofast" => flags.push(arg.clone()),
            _ if arg.starts_with("-g") || arg.starts_with("-W") => {}
            _ if ["-MF", "-MT", "-MQ", "-MJ"].iter().any(|prefix| arg.starts_with(prefix)) => {}
            _ if !arg.starts_with('-') && directory.join(arg).canonicalize().ok().as_deref() == Some(file) => {
                source_count += 1;
            }
            _ => return None,
        }
    }
    (source_count == 1).then_some(flags)
}

// The compilation database command form uses shell quoting but requires no
// expansions. Parse words without invoking a shell.
fn split_command(command: &str) -> Option<Vec<String>> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut started = false;
    let mut quote = None;
    let mut chars = command.chars();
    while let Some(ch) = chars.next() {
        match (quote, ch) {
            (Some('\''), '\'') | (Some('"'), '"') => quote = None,
            (None, '\'' | '"') => {
                quote = Some(ch);
                started = true;
            }
            (None | Some('"'), '\\') => {
                let escaped = chars.next()?;
                if quote.is_some() && !matches!(escaped, '"' | '\\' | '$' | '`' | '\n') {
                    word.push('\\');
                }
                if escaped != '\n' {
                    word.push(escaped);
                    started = true;
                }
            }
            (None | Some('"'), '$' | '`') | (None, '|' | '&' | ';' | '<' | '>' | '\n') => {
                return None;
            }
            (None, ch) if ch.is_whitespace() => {
                if started {
                    words.push(std::mem::take(&mut word));
                    started = false;
                }
            }
            _ => {
                word.push(ch);
                started = true;
            }
        }
    }
    if quote.is_some() {
        return None;
    }
    if started {
        words.push(word);
    }
    Some(words)
}

fn children(node: &Value) -> impl Iterator<Item = &Value> {
    node["inner"].as_array().into_iter().flatten()
}

fn kind(node: &Value) -> &str {
    node["kind"].as_str().unwrap_or_default()
}

fn offset(loc: &Value) -> Option<usize> {
    loc["offset"].as_u64()?.try_into().ok()
}

fn track_file(loc: &Value, directory: &Path, file: &mut PathBuf) {
    // Clang elides repeated file names throughout its AST dump, even across
    // siblings. Consume locations in serialization order.
    if let Some(path) = loc["file"].as_str() {
        *file = directory.join(path);
    }
    if loc.get("spellingLoc").is_some() {
        track_file(&loc["spellingLoc"], directory, file);
        track_file(&loc["expansionLoc"], directory, file);
    }
}

impl Sources<'_> {
    fn location(&mut self, file: &Path, loc: &Value) -> Option<Location> {
        let offset = offset(loc)?;
        let source = self.source(file)?;
        let line = source.line_starts.partition_point(|&start| start <= offset);
        (offset < source.bytes.len()).then_some((source.path.clone(), line.try_into().ok()?))
    }

    fn source(&mut self, file: &Path) -> Option<&Source> {
        self.files
            .entry(file.to_path_buf())
            .or_insert_with(|| {
                let file = file.canonicalize().ok()?;
                let path = file.strip_prefix(self.root).ok()?.to_str()?.to_owned();
                let bytes = fs::read(file).ok()?;
                let line_starts = std::iter::once(0)
                    .chain(bytes.iter().enumerate().filter(|&(_, &ch)| ch == b'\n').map(|(index, _)| index + 1))
                    .collect();
                Some(Source { path, bytes, line_starts })
            })
            .as_ref()
    }
}

impl Unit {
    fn walk(
        &mut self,
        node: &Value,
        directory: &Path,
        file: &mut PathBuf,
        mut internal: bool,
        derived_record: bool,
        sources: &mut Sources<'_>,
    ) {
        let loc = &node["loc"];
        let begin = &node["range"]["begin"];
        track_file(loc, directory, file);
        let decl_file = file.clone();
        track_file(begin, directory, file);
        let call_file = file.clone();
        track_file(&node["range"]["end"], directory, file);
        if kind(node) == "NamespaceDecl" && node.get("name").is_none() {
            internal = true;
        }
        if matches!(kind(node), "FunctionDecl" | "CXXMethodDecl")
            && let (Some(id), Some(name), Some(mangled)) = (node["id"].as_str(), node["name"].as_str(), node["mangledName"].as_str())
        {
            let definition = if !node["isImplicit"].as_bool().unwrap_or(false)
                && children(node).any(|child| matches!(kind(child), "CompoundStmt" | "CXXTryStmt"))
                && token_matches(sources, &decl_file, loc, name)
            {
                sources.location(&decl_file, loc)
            } else {
                None
            };
            self.declarations.insert(
                id.to_owned(),
                Declaration {
                    name: name.to_owned(),
                    mangled: mangled.to_owned(),
                    signature: node["type"]["desugaredQualType"]
                        .as_str()
                        .or_else(|| node["type"]["qualType"].as_str())
                        .unwrap_or_default()
                        .to_owned(),
                    previous: node["previousDecl"].as_str().map(str::to_owned),
                    definition,
                    internal: internal
                        || (kind(node) == "FunctionDecl" && node["storageClass"] == "static")
                        || mangled.starts_with("_ZL")
                        || mangled.contains("12_GLOBAL__N_1"),
                    c_inline: self.c_language && node["inline"] == true,
                    virtual_method: node["virtual"] == true
                        || node["pure"] == true
                        // Clang omits the virtual flag on implicit overrides.
                        || (kind(node) == "CXXMethodDecl" && derived_record && node["storageClass"] != "static")
                        || children(node).any(|child| kind(child) == "OverrideAttr"),
                    redirected: children(node)
                        .any(|child| matches!(kind(child), "AliasAttr" | "IFuncAttr" | "WeakAttr" | "WeakImportAttr" | "WeakRefAttr")),
                },
            );
        }
        if matches!(kind(node), "CallExpr" | "CXXMemberCallExpr")
            && let Some(call) = call_site(node, &call_file, sources)
        {
            self.calls.push(call);
        }
        let derived_record = node["bases"].as_array().is_some_and(|bases| !bases.is_empty());
        for child in children(node) {
            self.walk(child, directory, file, internal, derived_record, sources);
        }
    }
}

fn call_site(node: &Value, file: &Path, sources: &mut Sources<'_>) -> Option<(Site, Option<String>)> {
    let begin = &node["range"]["begin"];
    let mut callee = children(node).next()?;
    let mut direct = offset(begin).is_some() && offset(&node["range"]["end"]).is_some();
    while matches!(kind(callee), "ImplicitCastExpr" | "ParenExpr") {
        if kind(callee) == "ImplicitCastExpr" && callee["castKind"] != "FunctionToPointerDecay" {
            direct = false;
        }
        callee = children(callee).next()?;
    }
    let reference = match kind(callee) {
        "DeclRefExpr" => &callee["referencedDecl"],
        "MemberExpr" => callee,
        _ => return None,
    };
    let id = match kind(callee) {
        "DeclRefExpr" if matches!(kind(reference), "FunctionDecl" | "CXXMethodDecl") => reference["id"].as_str(),
        "MemberExpr" => reference["referencedMemberDecl"].as_str(),
        _ => None,
    };
    let name = reference["name"].as_str()?;
    let callee_end = &callee["range"]["end"];
    if offset(callee_end).is_some() {
        if !token_matches(sources, file, callee_end, name) {
            return None;
        }
        let (path, line) = sources.location(file, callee_end)?;
        return Some(((path, line, name.to_owned()), id.filter(|_| direct).map(str::to_owned)));
    }
    let expansion = &callee_end["expansionLoc"];
    let (path, line) = sources.location(file, expansion)?;
    let source = &sources.source(file)?.bytes;
    let token = source.get(offset(expansion)?..)?.get(..expansion["tokLen"].as_u64()?.try_into().ok()?)?;
    Some(((path, line, std::str::from_utf8(token).ok()?.to_owned()), None))
}

fn token_matches(sources: &mut Sources<'_>, file: &Path, loc: &Value, name: &str) -> bool {
    (|| {
        let token = sources.source(file)?.bytes.get(offset(loc)?..)?;
        Some(loc["tokLen"].as_u64()? == name.len() as u64 && token.starts_with(name.as_bytes()))
    })()
    .unwrap_or(false)
}

fn combine(units: Vec<Unit>, unlisted_spells: impl Fn(&str) -> bool) -> Proofs {
    let mut external = HashMap::<(&str, &str), HashSet<(&Location, &str)>>::new();
    let mut uncertain = HashSet::new();
    for unit in &units {
        for (id, decl) in &unit.declarations {
            let internal = unit.family(id).any(|(_, member)| member.internal);
            if decl.virtual_method || decl.redirected || (decl.c_inline && !internal) {
                uncertain.insert(decl.mangled.as_str());
            }
            if !internal && let Some(definition) = &decl.definition {
                external.entry((&decl.name, &decl.mangled)).or_default().insert((definition, &decl.signature));
            }
        }
    }
    let mut sites = HashMap::<_, Option<&Location>>::new();
    for unit in &units {
        let mut local = HashMap::<&str, HashSet<&Location>>::new();
        for (id, decl) in &unit.declarations {
            if let Some(definition) = &decl.definition
                && let Some((original, _)) = unit.family(id).last()
            {
                local.entry(original).or_default().insert(definition);
            }
        }
        for (site, reference) in &unit.calls {
            let definition = reference.as_deref().and_then(|id| {
                let decl = unit.declarations.get(id)?;
                let (original, _) = unit.family(id).last()?;
                if uncertain.contains(decl.mangled.as_str()) || unlisted_spells(&decl.name) || unlisted_spells(&decl.mangled) {
                    return None;
                }
                if let Some(definitions) = local.get(original) {
                    return (definitions.len() == 1).then(|| *definitions.iter().next().unwrap());
                }
                if unit.family(id).any(|(_, member)| member.internal) {
                    return None;
                }
                let definitions = external.get(&(decl.name.as_str(), decl.mangled.as_str()))?;
                let &(definition, signature) = definitions.iter().next()?;
                (definitions.len() == 1 && !signature.is_empty() && signature == decl.signature).then_some(definition)
            });
            sites
                .entry(site.clone())
                .and_modify(|previous| {
                    if *previous != definition {
                        *previous = None;
                    }
                })
                .or_insert(definition);
        }
    }
    sites.into_iter().filter_map(|(site, definition)| Some((site, definition?.clone()))).collect()
}

impl Unit {
    fn family<'a>(&'a self, id: &'a str) -> impl Iterator<Item = (&'a str, &'a Declaration)> {
        std::iter::successors(self.declarations.get(id).map(|decl| (id, decl)), |(_, decl)| {
            let id = decl.previous.as_deref()?;
            self.declarations.get(id).map(|parent| (id, parent))
        })
    }
}

#[cfg(all(test, unix))]
mod bound_tests {
    use super::*;

    #[test]
    fn clang_compile_times_out_to_no_proofs() {
        let mut slow = Command::new("sh");
        slow.args(["-c", "sleep 5; echo '{}'"]);
        let t0 = Instant::now();
        assert_eq!(run_bounded(slow, Duration::from_millis(200)), None);
        assert!(t0.elapsed() < Duration::from_secs(3), "{:?}", t0.elapsed());
        let mut quick = Command::new("sh");
        quick.args(["-c", "echo ok"]);
        assert_eq!(run_bounded(quick, Duration::from_secs(10)).as_deref(), Some(&b"ok\n"[..]));
    }

    #[test]
    fn too_many_compile_entries_gives_no_proofs() {
        let t = tempfile::tempdir().unwrap();
        let entries: Vec<Value> = (0..=MAX_ENTRIES)
            .map(|i| {
                let file = format!("a{i}.c");
                std::fs::write(t.path().join(&file), "int f(void) { return 0; }\n").unwrap();
                serde_json::json!({"directory": ".", "file": file, "arguments": ["clang", "-c", file]})
            })
            .collect();
        let database = serde_json::to_vec(&entries).unwrap();
        let t0 = Instant::now();
        assert!(proofs(t.path(), &database, std::iter::empty()).is_none());
        assert!(t0.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn replay_past_its_total_limit_gives_no_proofs() {
        if !Command::new("clang").arg("--version").output().is_ok_and(|out| out.status.success()) {
            return;
        }
        let t = tempfile::tempdir().unwrap();
        std::fs::write(t.path().join("a.c"), "int f(void) { return 0; }\nint g(void) { return f(); }\n").unwrap();
        let database = serde_json::to_vec(&serde_json::json!([
            {"directory": t.path(), "file": "a.c", "arguments": ["clang", "-c", "a.c"]}
        ]))
        .unwrap();
        let run = |limit| proofs_within(limit, t.path(), &database, ["a.c"].into_iter());
        assert_eq!(run(PASS_DEADLINE).map(|proofs| proofs.len()), Some(1));
        assert_eq!(run(Duration::ZERO), None);
    }
}
