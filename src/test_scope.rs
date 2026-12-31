//! The test files that a change can reach through the files they load.
//!
//! A selection follows calls and can miss one. This keeps every test file that could run the change:
//! it loads a changed file, directly or through others, and a chain of mentions leads from it to the
//! changed definition. Code that runs when a file is loaded needs no mention. Tests that start the
//! project's programs, or read the changed file, stay in.

use crate::check::FileDiff;
use crate::gitsnap::Blobs;
use crate::mentions::{self, Names, Outline};
use crate::project::Project;
use crate::test_deps::{Deps, FOLLOWED, PACKAGE};
use crate::{check, test_selection};
use anyhow::{Context, Result};
use rayon::prelude::*;
use rusqlite::Connection;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

pub(crate) struct Scope {
    /// The test files to run.
    pub files: BTreeSet<String>,
    /// All test files.
    pub every: BTreeSet<String>,
    /// Why only the whole suite will do.
    pub open: Option<String>,
}

struct Graph {
    ids: HashMap<String, usize>,
    names: Vec<String>,
    /// By file: the files that load it.
    used_by: Vec<Vec<usize>>,
}

impl Graph {
    fn id(&mut self, name: &str) -> usize {
        if let Some(&id) = self.ids.get(name) {
            return id;
        }
        self.ids.insert(name.to_string(), self.names.len());
        self.names.push(name.to_string());
        self.used_by.push(Vec::new());
        self.names.len() - 1
    }

    fn reached(&self, from: impl IntoIterator<Item = usize>) -> Vec<bool> {
        let mut seen = vec![false; self.names.len()];
        let mut todo: Vec<usize> = from.into_iter().collect();
        while let Some(at) = todo.pop() {
            if !std::mem::replace(&mut seen[at], true) {
                todo.extend(&self.used_by[at]);
            }
        }
        seen
    }
}

fn dir_of(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(dir, _)| dir)
}

fn is_source(name: &str) -> bool {
    crate::lang::for_path(name).is_some() && !name.ends_with(PACKAGE)
}

fn stem_of(path: &str) -> &str {
    let file = path.rsplit('/').next().unwrap_or(path);
    file.split('.').next().unwrap_or(file)
}

/// Whether `text` names the file `path`, or its directory and its ending, or lists a directory above it.
fn can_read(reader: &str, text: &str, lists: bool, path: &str) -> bool {
    let file = path.rsplit('/').next().unwrap_or(path);
    let stem = stem_of(path);
    let ending = file.rfind('.').map_or("", |at| &file[at..]);
    let home = dir_of(path).rsplit('/').next().unwrap_or("");
    text.contains(file)
        || stem.len() > 3 && text.contains(stem)
        || !ending.is_empty() && home.len() > 2 && text.contains(ending) && text.contains(home)
        || lists && can_list(reader, text, path)
}

/// Whether a file that lists directories can come to `path`: from its own directory, by the name of
/// the first other directory on the way, or by going up far enough.
fn can_list(reader: &str, text: &str, path: &str) -> bool {
    let from: Vec<&str> = dir_of(reader).split('/').filter(|part| !part.is_empty()).collect();
    let mut to = path.split('/');
    let shared = from.iter().zip(to.by_ref()).take_while(|(a, b)| **a == *b).count();
    let up = from.len() - shared;
    let next = path.split('/').nth(shared).unwrap_or("");
    let open = |mark: Option<char>| mark.is_none_or(|c| "'\"`/".contains(c));
    let named =
        || text.match_indices(next).any(|(at, _)| open(text[..at].chars().next_back()) && open(text[at + next.len()..].chars().next()));
    let climbs = || {
        text.split(['"', '\'', '`']).any(|literal| {
            let parts: Vec<&str> = literal.split('/').filter(|part| !matches!(*part, "" | ".")).collect();
            parts.len() >= up && !parts.is_empty() && parts.iter().all(|part| *part == "..")
        })
    };
    const ANYWHERE: &[&str] = &["cwd(", "ls-files", "rev-parse", ".parent", "CARGO_MANIFEST_DIR", "Getwd", "current_dir"];
    up == 0 || named() || climbs() || ANYWHERE.iter().any(|mark| text.contains(mark))
}

/// Whether Python code finds classes through their base.
fn keeps_classes(text: &str) -> bool {
    const MARKS: &[&str] =
        &["__subclasses__", "__init_subclass__", "metaclass=", "declarative_base", "DeclarativeBase", "models.Model", "SQLModel"];
    MARKS.iter().any(|mark| text.replace("metaclass=ABCMeta", "").replace("metaclass=abc.ABCMeta", "").contains(mark))
}

/// For the difference between the checkout and the commit `base`, on an own connection.
pub(crate) fn of_diff(p: &Project, base: &str) -> Result<Scope> {
    let c = crate::db::open_ro().context("the store cannot be read")?;
    let (mut changed, _) = test_selection::changed_paths(&p.root, base)?;
    changed.retain(|path, _| !test_selection::is_documentation(path));
    let (diffs, _) = check::diff(&p.root, base)?;
    of(&c, p, base, &changed, &diffs)
}

/// `changed` holds the changed paths and whether each is gone.
fn of(c: &Connection, p: &Project, base: &str, changed: &BTreeMap<String, bool>, diffs: &BTreeMap<String, FileDiff>) -> Result<Scope> {
    let read = |path: &str| crate::guard::read_text(&p.root, path, crate::tsindex::MAX_FILE as usize, false);
    let mut deps = Deps::new(c, p.id, &p.root)?;
    let mut graph = Graph { ids: HashMap::new(), names: Vec::new(), used_by: Vec::new() };
    let mut tests: Vec<(usize, String)> = Vec::new();
    let mut todo = deps.sources();
    deps.read_all(&todo);
    let (mut computed, mut reads, mut starts) = (Vec::new(), Vec::new(), Vec::new());
    let mut places = BTreeSet::new();
    let mut done = BTreeSet::new();
    while let Some(path) = todo.pop() {
        if !done.insert(path.clone()) {
            continue;
        }
        let direct = deps.direct(&path);
        let id = graph.id(&path);
        for file in &direct.files {
            let on = graph.id(file);
            graph.used_by[on].push(id);
            if !done.contains(file) {
                todo.push(file.clone());
            }
        }
        computed.extend(direct.computed.then(|| (id, deps.area(&path))));
        reads.extend(direct.reads.then_some((id, direct.lists)));
        // Code of the product that starts a program does so in its own tests.
        starts.extend((direct.starts && (direct.tests || crate::search::is_test_path(&path))).then_some(id));
        if direct.tests {
            // The settings of a directory hold for every test in it.
            let dir = dir_of(&path).to_string();
            let place = graph.id(&format!("{dir}/"));
            graph.used_by[place].push(id);
            if places.insert(dir.clone()) {
                for file in deps.settings(&dir).iter() {
                    let on = graph.id(file);
                    graph.used_by[on].push(place);
                }
            }
            tests.push((id, path));
        }
    }
    let parts: HashSet<&str> =
        graph.names.iter().flat_map(|name| name.split('/')).map(|part| part.split('.').next().unwrap_or(part)).collect();
    let packages = deps.packages();
    let is_package = |module: &str| {
        let slash = module.match_indices('/').nth(usize::from(module.starts_with('@')));
        packages.contains_key(&module[..slash.map_or(module.len(), |(at, _)| at)])
    };
    let inside = |module: &str, python: bool| {
        module.starts_with(['.', '/', '#', '~'])
            || module.starts_with("@/")
            || if python { parts.contains(module.split('.').next().unwrap_or(module)) } else { is_package(module) }
    };
    let python = changed.keys().any(|path| path.ends_with(".py"));
    let sources: Vec<&String> = graph.names.iter().filter(|name| python && name.ends_with(".py")).collect();
    let known_names = Names { inside: &inside, registry: sources.par_iter().any(|path| read(path).is_some_and(|t| keeps_classes(&t))) };
    let mut open = None;
    // Files that change what loading them does, and names to follow.
    let mut whole: Vec<usize> = Vec::new();
    let mut own: BTreeSet<usize> = BTreeSet::new();
    let mut names: BTreeSet<(String, String)> = BTreeSet::new();
    let mut from: Vec<usize> = Vec::new();
    let mut blobs = Blobs::open(&p.root)?;
    let texts: Vec<String> = reads.par_iter().map(|(id, _)| read(&graph.names[*id]).unwrap_or_default()).collect();
    let readers_own: HashMap<usize, String> = reads.iter().map(|(id, _)| (*id, deps.own_project(&graph.names[*id]))).collect();
    // Files that nothing can load now, by the word that stands for them in an import.
    let absent: Vec<&str> = changed.iter().filter(|(path, gone)| **gone || !deps.has(path)).map(|(path, _)| stem_of(path)).collect();
    let named: Vec<(usize, Vec<bool>)> = if absent.is_empty() {
        Vec::new()
    } else {
        let sources: Vec<(&String, usize)> = graph.ids.iter().filter(|(name, _)| is_source(name)).map(|(n, id)| (n, *id)).collect();
        let find =
            |(name, id): &(&String, usize)| Some((*id, read(name).map(|text| absent.iter().map(|stem| text.contains(stem)).collect())?));
        sources.par_iter().filter_map(find).collect()
    };
    let mut outlines = HashMap::new();
    let mut acting: HashMap<String, bool> = HashMap::new();
    for (path, gone) in changed {
        let family = crate::lang::for_path(path).map_or("", |l| l.family);
        if !family.is_empty() && !FOLLOWED.contains(&family) {
            open = Some(format!("Fox does not follow what loads {path}"));
        }
        let known = graph.ids.get(path).copied();
        from.extend(known);
        let code = !family.is_empty();
        for (&(id, lists), text) in reads.iter().zip(&texts) {
            // A program reads code only by its name or from a list of files.
            let reader = &graph.names[id];
            if !path.starts_with(&readers_own[&id]) || !can_read(reader, text, lists, path) {
                continue;
            }
            own.insert(id);
            if code {
                continue;
            }
            // Data matters to whoever uses the lines that read it.
            from.push(id);
            let (lines, outline) = outlines.entry(id).or_insert_with(|| {
                let lines = text.lines().enumerate().map(|(i, line)| (i + 1, line, crate::test_deps::lists(line)));
                (
                    lines.filter(|(_, line, lists)| *lists || line.contains(['"', '\'', '`'])).collect::<Vec<_>>(),
                    Outline::read(reader, text),
                )
            });
            let lines = lines.iter().filter(|(_, line, lists)| can_read(reader, line, *lists, path)).map(|(at, ..)| *at);
            let users = outline.as_ref().map(|outline| outline.touched(lines, &known_names));
            match users {
                Some((users, false, _)) if !users.is_empty() => names.extend(users.into_iter().map(|name| (name, reader.clone()))),
                _ => whole.push(id),
            }
        }
        if *gone || !deps.has(path) {
            // Whoever names it counts, and whoever shares its build.
            let (stem, dir) = (stem_of(path), dir_of(path));
            let general = matches!(stem, "index" | "__init__" | "mod");
            let at = absent.iter().position(|known| *known == stem);
            whole.extend(named.iter().filter(|(_, names)| code && !general && at.is_some_and(|at| names[at])).map(|(id, _)| *id));
            for (name, &id) in graph.ids.iter().filter(|(name, _)| code && !name.ends_with('/')) {
                let same_build =
                    family == "go" && name.ends_with(".go") && dir_of(name) == dir || family == "rust" && name.ends_with("Cargo.toml");
                if same_build || general && name.starts_with(dir) {
                    whole.push(id);
                }
            }
            continue;
        }
        own.extend(known);
        if family == "python" {
            let reached = graph.reached(known.into_iter().chain(computed.iter().map(|(id, _)| *id)));
            let alone = !tests.iter().any(|(id, _)| reached[*id]);
            let started =
                || graph.names.iter().zip(&reached).any(|(name, on)| *on && read(name).is_some_and(|text| text.contains("__main__")));
            if alone && !started() {
                open = Some(format!("no test file loads {path} in a way that Fox can follow"));
            }
        }
        let traced = matches!(family, "js" | "python" | "go" | "rust") && !crate::test_deps::is_runner_script(path);
        let new = read(path).unwrap_or_default();
        let old = blobs.text(base, path)?.unwrap_or_default();
        let (Some(diff), Some(now), Some(was), true) = (diffs.get(path), Outline::read(path, &new), Outline::read(path, &old), traced)
        else {
            whole.extend(known);
            continue;
        };
        let span = |first: i64, count: i64| (first.max(0) as usize)..(first + count).max(0) as usize;
        let lines: Vec<usize> = if diff.tracked {
            diff.hunks.iter().flat_map(|h| span(h.new, h.new_len)).collect()
        } else {
            (1..=new.lines().count()).collect()
        };
        let (mut found, mut acts, imports) = now.touched(lines.into_iter(), &known_names);
        let (more, acted, dropped) = was.touched(diff.hunks.iter().flat_map(|h| span(h.old, h.old_len)), &known_names);
        found.extend(more);
        acts |= acted;
        let loads_it = graph.reached(known);
        for (text, lines) in [(&new, imports), (&old, dropped)] {
            if acts || lines.is_empty() || !matches!(family, "js" | "python") {
                continue;
            }
            let text: String = text.lines().enumerate().filter(|(i, _)| lines.contains(&(i + 1))).map(|(_, l)| format!("{l}\n")).collect();
            // A new import matters by its names, unless it closes a circle or is there for what it does.
            acts |= deps.loaded_by(path, &text).is_none_or(|files| {
                files.iter().any(|file| {
                    let acts = || read(file).and_then(|t| Outline::read(file, &t)).is_some_and(|o| o.acts());
                    graph.ids.get(file).is_some_and(|&id| loads_it[id]) || *acting.entry(file.clone()).or_insert_with(acts)
                })
            });
        }
        if acts {
            whole.extend(known);
        }
        names.extend(found.into_iter().map(|name| (name, path.clone())));
    }
    let seeds: BTreeSet<String> = names.iter().map(|(_, path)| path.clone()).collect();
    let mentioned = if names.is_empty() {
        Default::default()
    } else {
        let computed = computed.iter().map(|(id, area)| (graph.names[*id].clone(), area.clone())).collect();
        mentions::follow(&p.root, names, &computed, &known_names, |path| {
            let mut seen = BTreeSet::new();
            let mut todo = vec![graph.ids[path]];
            // The settings of a directory and a Cargo package stand between files.
            while let Some(at) = todo.pop() {
                for &user in &graph.used_by[at] {
                    let name = &graph.names[user];
                    if seen.insert(user) && (name.ends_with('/') || name.ends_with(PACKAGE) || name.ends_with("Cargo.toml")) {
                        todo.push(user);
                    }
                }
            }
            seen.insert(graph.ids[path]);
            seen.into_iter().map(|id| graph.names[id].clone()).collect()
        })
    };
    if mentioned.unfinished {
        whole.extend(seeds.iter().filter_map(|path| graph.ids.get(path)));
    }
    whole.extend(mentioned.loaded.iter().filter_map(|path| graph.ids.get(path)));
    let loaded = loop {
        let loaded = graph.reached(whole.iter().copied());
        let loads = |area: &str| graph.names.iter().zip(&loaded).any(|(name, on)| *on && !name.ends_with('/') && name.starts_with(area));
        let more: Vec<usize> = computed.iter().filter(|(id, area)| !loaded[*id] && loads(area)).map(|(id, _)| *id).collect();
        if more.is_empty() {
            break loaded;
        }
        whole.extend(more);
    };
    let started = graph.reached(starts.iter().copied());
    let mut scope = Scope { files: BTreeSet::new(), every: BTreeSet::new(), open };
    for (id, path) in tests {
        let may = loaded[id] || mentioned.files.contains(&path) || own.contains(&id);
        let starts = || {
            let own = deps.own_project(&path);
            changed.keys().any(|path| path.starts_with(&own))
        };
        if may || started[id] && starts() {
            scope.files.insert(path.clone());
        }
        scope.every.insert(path);
    }
    Ok(scope)
}

#[cfg(test)]
mod tests {
    use super::can_read;

    #[test]
    fn a_file_reads_what_it_names_or_lists() {
        let reader = "packages/a/test/x.test.ts";
        assert!(can_read(reader, "readFile('./data/case.json')", false, "packages/a/test/data/case.json"));
        assert!(can_read(reader, "readFile(`./data/${name}.json`)", false, "packages/a/test/data/de.json"));
        assert!(can_read(reader, "readdir(join(here, 'data'))", true, "packages/a/test/data/x.txt"));
        assert!(can_read(reader, "readdir('../../..')", true, "apps/web/x.txt"));
        assert!(can_read(reader, "readdir(join(root, 'apps'))", true, "apps/web/x.txt"));
        assert!(!can_read(reader, "readdir('../src')", true, "apps/web/src/x.txt"));
        assert!(!can_read(reader, "readFile('other.json')", false, "packages/a/test/data/de.json"));
    }
}
