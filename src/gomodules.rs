//! Which directory of the project a Go import path names, as `go.mod` and `go.work` say.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Import paths that start with these names belong to the standard library before any module.
const STANDARD: &str = "archive arena bufio builtin bytes cmd cmp compress container context crypto database debug
    embed encoding errors expvar flag fmt go hash html image index internal io iter log maps math mime net os path
    plugin reflect regexp runtime simd slices sort strconv strings structs sync syscall testing text time unicode
    unique unsafe uuid vendor weak";

/// A module file's directives, one per entry, without comments.
fn directives(text: &str) -> Vec<Vec<String>> {
    let mut out = vec![];
    let mut block: Option<String> = None;
    for line in text.lines() {
        let line = line.split("//").next().unwrap_or("").replace('(', " ( ").replace(')', " ) ");
        let words: Vec<String> = line.split_whitespace().map(|word| word.trim_matches(['"', '`']).to_string()).collect();
        let parts: Vec<&str> = words.iter().map(String::as_str).collect();
        match (&block, &parts[..]) {
            (_, []) => {}
            (Some(_), [")"]) => block = None,
            (None, [verb, "("]) => block = Some(verb.to_string()),
            (Some(verb), _) => out.push(std::iter::once(verb.clone()).chain(words).collect()),
            (None, _) => out.push(words),
        }
    }
    out
}

/// `path` from `dir`, when it stays in the project.
fn joined(dir: &str, path: &str) -> Option<String> {
    let mut out: Vec<&str> = dir.split('/').filter(|part| !part.is_empty()).collect();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                out.pop()?;
            }
            part => out.push(part),
        }
    }
    Some(out.join("/"))
}

/// What is left of `path` below `prefix`.
fn below<'a>(path: &'a str, prefix: &str) -> Option<&'a str> {
    if prefix.is_empty() || path == prefix {
        return Some(if prefix.is_empty() { path } else { "" });
    }
    path.strip_prefix(prefix)?.strip_prefix('/')
}

fn under(dir: &str, name: &str) -> String {
    if dir.is_empty() || name.is_empty() { format!("{dir}{name}") } else { format!("{dir}/{name}") }
}

fn parent(dir: &str) -> &str {
    dir.rsplit_once('/').map_or("", |(parent, _)| parent)
}

/// A module's directory in the project, and its path there.
type Module = (String, String);
/// Module paths, each with its directory when the project surely holds the module there.
type Known = Vec<(String, Option<String>)>;

/// Module files, each read once.
#[derive(Default)]
pub(crate) struct Modules {
    near: HashMap<(PathBuf, String), Option<Module>>,
    known: HashMap<(PathBuf, String), Option<Known>>,
}

impl Modules {
    /// The nearest `go.mod` in or above project directory `dir`: its directory and module path.
    /// Above the project root, the root stands for its own package path in that module.
    fn nearest(&mut self, root: &Path, dir: &str) -> Option<Module> {
        let key = (root.to_path_buf(), dir.to_string());
        if let Some(found) = self.near.get(&key) {
            return found.clone();
        }
        let path_in = |root: &Path, dir: &str| {
            let text = crate::guard::read_text(root, &under(dir, "go.mod"), 1 << 20, false)?;
            directives(&text).into_iter().find(|words| words.len() == 2 && words[0] == "module").map(|words| words[1].clone())
        };
        let found = if root.join(dir).join("go.mod").exists() {
            path_in(root, dir).map(|module| (dir.to_string(), module))
        } else if !dir.is_empty() {
            self.nearest(root, parent(dir))
        } else {
            root.ancestors().skip(1).find(|above| above.join("go.mod").exists()).and_then(|above| {
                let below = root.strip_prefix(above).ok()?.to_str()?.replace('\\', "/");
                Some((String::new(), format!("{}/{below}", path_in(above, "")?)))
            })
        };
        self.near.insert(key, found.clone());
        found
    }

    /// The modules an import of a file in the module at `dir` can reach. `None` when a file does
    /// not tell.
    fn known(&mut self, root: &Path, dir: &str) -> Option<Known> {
        let key = (root.to_path_buf(), dir.to_string());
        if let Some(known) = self.known.get(&key) {
            return known.clone();
        }
        let known = self.read_known(root, dir);
        self.known.insert(key, known.clone());
        known
    }

    fn read_known(&mut self, root: &Path, dir: &str) -> Option<Known> {
        let (_, own) = self.nearest(root, dir)?;
        let mut known: Known = vec![(own.clone(), Some(dir.to_string()))];
        let vendored = root.join(dir).join("vendor").exists();
        if root.join(dir).join("go.mod").exists() {
            let text = crate::guard::read_text(root, &under(dir, "go.mod"), 1 << 20, false)?;
            self.add_replaced(root, dir, &directives(&text), !vendored, &mut known);
        } else {
            let above = root.ancestors().skip(1).find(|above| above.join("go.mod").exists())?;
            let text = crate::guard::read_text(above, "go.mod", 1 << 20, false)?;
            self.add_replaced(root, "", &directives(&text), false, &mut known);
        }
        let mut above = Some(dir);
        while let Some(at) = above {
            if root.join(at).join("go.work").exists() {
                let text = crate::guard::read_text(root, &under(at, "go.work"), 1 << 20, false)?;
                let lines = directives(&text);
                let used: Vec<Option<Module>> = lines
                    .iter()
                    .filter(|words| words[0] == "use" && words.len() == 2)
                    .map(|words| {
                        let used = joined(at, &words[1])?;
                        self.nearest(root, &used).filter(|(dir, _)| *dir == used)
                    })
                    .collect();
                // A module the workspace leaves out builds by its own `go.mod`.
                if used.iter().flatten().any(|(used, _)| used == dir) {
                    if used.iter().any(Option::is_none) {
                        return None;
                    }
                    let workspace: Known = used.into_iter().flatten().map(|(dir, module)| (module, Some(dir))).collect();
                    known.retain(|(module, _)| workspace.iter().all(|(used, _)| used != module));
                    known.extend(workspace);
                    self.add_replaced(root, at, &lines, true, &mut known);
                }
                return Some(known);
            }
            above = (!at.is_empty()).then(|| parent(at));
        }
        // A workspace above the project may use other modules under these names.
        let outside = root.ancestors().skip(1).any(|above| above.join("go.work").exists());
        Some(known.into_iter().map(|(module, at)| (module.clone(), at.filter(|_| !outside || module == own))).collect())
    }

    /// Add the modules that `lines` require or replace. `local`: a replacement by a directory
    /// is the one a build reads.
    fn add_replaced(&mut self, root: &Path, dir: &str, lines: &[Vec<String>], local: bool, known: &mut Known) {
        for words in lines {
            let words: Vec<&str> = words.iter().map(String::as_str).collect();
            let (module, at) = match words[..] {
                ["replace", module, "=>", to] if local && to.starts_with('.') => {
                    (module, joined(dir, to).filter(|to| self.nearest(root, to).is_some_and(|(found, _)| found == *to)))
                }
                // With a version it holds for that version only, and `require` names the one in use.
                ["replace", module, version, "=>", to]
                    if local
                        && to.starts_with('.')
                        && lines.iter().any(|line| line.len() >= 3 && line[..3] == ["require", module, version]) =>
                {
                    (module, joined(dir, to).filter(|to| self.nearest(root, to).is_some_and(|(found, _)| found == *to)))
                }
                ["replace", module, ..] | ["require", module, ..] => (module, None),
                _ => continue,
            };
            known.push((module.to_string(), at));
        }
    }

    /// The project directory that the import path `import` names in a file of `caller`, a project
    /// directory.
    pub(crate) fn directory(&mut self, root: &Path, caller: &str, import: &str) -> Option<String> {
        let (dir, own) = self.nearest(root, caller)?;
        // A tool may load test data as a `GOPATH` of its own.
        if below(caller, &dir)?.split('/').any(|part| matches!(part, "testdata" | "vendor")) || import.split('/').any(|part| part == "..") {
            return None;
        }
        let first = import.split('/').next()?;
        if own == "std" {
            let found = under(&dir, import);
            return (!first.contains('.') && first != "vendor" && self.nearest(root, &found)?.0 == dir).then_some(found);
        }
        if STANDARD.split_whitespace().any(|name| name == first) && !(own == "cmd" && first == "cmd") {
            return None;
        }
        let known = self.known(root, &dir)?;
        let longest = known.iter().filter(|(module, _)| below(import, module).is_some()).map(|(module, _)| module.len()).max()?;
        let mut found = known.iter().filter(|(module, _)| module.len() == longest && below(import, module).is_some());
        let mut at = found.next()?;
        for other in found {
            // `require` names the module that `replace` moves.
            match (&at.1, &other.1) {
                (None, Some(_)) => at = other,
                (Some(a), Some(b)) if a != b => return None,
                _ => {}
            }
        }
        let module_dir = at.1.as_deref()?;
        let found = under(module_dir, below(import, &at.0)?);
        (self.nearest(root, &found)?.0 == module_dir).then_some(found)
    }
}
