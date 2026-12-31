//! `fox review`: the parts of a change, what to look at first and why, and what is proven to be
//! only a move, a rename or a format.
//!
//! A part is a changed definition, or a run of changed lines outside every definition. Every
//! changed line of a file that Fox reads belongs to one.

use crate::check::{self, Hunk, Site};
use crate::cochange::{History, Pair};
use crate::project::Project;
use crate::radar::parts::{Definition, Edit, File, Here, Side};
use crate::sameness::{Code, directs};
use crate::test_selection::{self as selection, LineClass, Selection};
use crate::{gitsnap, lang, tsindex};
use anyhow::{Context, Result};
use rusqlite::{Connection, params};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::path::Path;
use std::time::Instant;

const PARTS_MAX: usize = 1500;
const TESTS_MAX: usize = 20;
const CALLERS_MAX: usize = 50;
/// This many callers make a change worth a look for that alone.
const MANY_CALLERS: usize = 10;
/// Changed lines this close together are one part.
const GAP: i64 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Behaviour,
    Signature,
    Added,
    Removed,
    Moved,
    Renamed,
    Format,
    Generated,
    Test,
    Docs,
    Config,
}

impl Kind {
    fn word(self) -> &'static str {
        match self {
            Kind::Behaviour => "behaviour",
            Kind::Signature => "signature",
            Kind::Added => "added",
            Kind::Removed => "removed",
            Kind::Moved => "moved",
            Kind::Renamed => "renamed",
            Kind::Format => "format",
            Kind::Generated => "generated",
            Kind::Test => "test",
            Kind::Docs => "docs",
            Kind::Config => "config",
        }
    }

    /// Proven to leave the program as it was.
    fn proven(self) -> bool {
        matches!(self, Kind::Moved | Kind::Renamed | Kind::Format)
    }

    fn judged(self) -> bool {
        matches!(self, Kind::Behaviour | Kind::Signature | Kind::Added | Kind::Removed)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Caller {
    pub path: String,
    pub line: i64,
    pub certain: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct Reach {
    pub path: String,
    pub line: i64,
    pub name: String,
    pub distance: usize,
    pub certain: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct From {
    pub path: String,
    pub start_line: i64,
    pub end_line: i64,
    pub symbol: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Part {
    pub id: String,
    pub path: String,
    /// In the working tree; in the base for a removed part.
    pub start_line: i64,
    pub end_line: i64,
    pub symbol: Option<String>,
    pub kind: Kind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proof: Option<String>,
    /// Where moved or renamed code was in the base.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<From>,
    pub caller_count: usize,
    pub untouched_callers: Vec<Caller>,
    /// The nearest ones; `test_count` has all.
    pub tests: Vec<Reach>,
    pub test_count: usize,
    pub usually_changes_with: Vec<Pair>,
    pub reasons: Vec<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub follows: Option<String>,
    #[serde(skip)]
    name: String,
    #[serde(skip)]
    callable: bool,
    /// The line the index knows the definition by.
    #[serde(skip)]
    line: i64,
    #[serde(skip)]
    content: String,
    /// The definition was not there before.
    #[serde(skip)]
    fresh: bool,
    /// Only imports changed.
    #[serde(skip)]
    imports: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct Skipped {
    pub path: String,
    pub reason: &'static str,
}

#[derive(Debug, Clone, Serialize)]
pub struct Limits {
    pub truncated: bool,
    pub ms: u64,
}

#[derive(Debug, Serialize)]
pub struct Review {
    pub version: u8,
    pub base: String,
    pub head: String,
    pub parts: Vec<Part>,
    pub skipped: Vec<Skipped>,
    pub limits: Limits,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    #[serde(skip)]
    base_name: Option<String>,
}

fn part(path: &str, kind: Kind, first: i64, last: i64, content: &str) -> Part {
    Part {
        id: String::new(),
        path: path.to_string(),
        start_line: first.max(1),
        end_line: last.max(first).max(1),
        symbol: None,
        kind,
        proof: None,
        from: None,
        caller_count: 0,
        untouched_callers: Vec::new(),
        tests: Vec::new(),
        test_count: 0,
        usually_changes_with: Vec::new(),
        reasons: Vec::new(),
        follows: None,
        name: String::new(),
        callable: false,
        line: 0,
        content: content.to_string(),
        fresh: false,
        imports: false,
    }
}

/// Both versions of a changed file, and the lines that differ.
struct Changed {
    path: String,
    old: Option<String>,
    new: Option<String>,
    hunks: Vec<Hunk>,
}

fn lines(text: &str, first: i64, last: i64) -> String {
    let skip = (first - 1).max(0) as usize;
    text.lines().skip(skip).take((last - first + 1).max(0) as usize).collect::<Vec<_>>().join("\n")
}

/// Runs of `lines` with at most [`GAP`] lines between two of them.
fn runs(lines: &[i64]) -> Vec<(i64, i64)> {
    let mut out: Vec<(i64, i64)> = Vec::new();
    for &line in lines {
        match out.last_mut() {
            Some((_, last)) if line - *last <= GAP + 1 => *last = line.max(*last),
            _ => out.push((line, line)),
        }
    }
    out
}

fn is_config(path: &str) -> bool {
    let ext = path.rsplit('/').next().unwrap_or(path).rsplit_once('.').map_or("", |(_, ext)| ext);
    !matches!(ext, "sql" | "css" | "scss" | "sass" | "less" | "html" | "htm" | "vue" | "svelte" | "astro" | "graphql" | "proto" | "prisma")
}

fn is_lockfile(path: &str) -> bool {
    let file = path.rsplit('/').next().unwrap_or(path);
    file.ends_with(".lock")
        || matches!(
            file,
            "package-lock.json"
                | "pnpm-lock.yaml"
                | "npm-shrinkwrap.json"
                | "go.sum"
                | "bun.lockb"
                | "Package.resolved"
                | "gradle.lockfile"
        )
}

/// The first lines say that a program wrote the file.
fn says_generated(text: &str) -> bool {
    text.lines().take(6).any(|l| {
        let l = l.to_ascii_lowercase();
        l.contains("@generated") || l.contains("do not edit") || l.contains("autogenerated") || l.contains("automatically generated")
    })
}

fn is_import(path: &str, line: &str) -> bool {
    let line = line.trim_start();
    let starts: &[&str] = match lang::for_path(path).map_or("", |l| l.family) {
        "rust" => &["use ", "pub use ", "pub(crate) use ", "mod ", "pub mod ", "pub(crate) mod "],
        "python" => &["import ", "from "],
        "js" => &["import ", "import{", "export * from", "} from "],
        "go" | "swift" | "jvm" => &["import ", "\"", "import("],
        "c" => &["#include", "#import"],
        _ => &["import ", "using ", "require", "use "],
    };
    starts.iter().any(|start| line.starts_with(start))
}

impl Changed {
    fn text(&self, old: bool) -> &str {
        if old { self.old.as_deref() } else { self.new.as_deref() }.unwrap_or("")
    }

    /// One part for each run of changed lines.
    fn plain(&self, kind: Kind) -> Vec<Part> {
        let mut new: Vec<i64> = self.hunks.iter().flat_map(|h| h.new.max(1)..h.new.max(1) + h.new_len.max(1)).collect();
        new.sort_unstable();
        if self.new.is_none() {
            let text = self.text(true);
            return vec![part(
                &self.path,
                if kind == Kind::Behaviour { Kind::Removed } else { kind },
                1,
                text.lines().count() as i64,
                text,
            )];
        }
        let text = self.text(false);
        if new.is_empty() {
            return vec![part(&self.path, kind, 1, 1, "")];
        }
        runs(&new).into_iter().map(|(first, last)| part(&self.path, kind, first, last, &lines(text, first, last))).collect()
    }

    fn code(&self) -> Vec<Part> {
        let language = lang::for_path(&self.path).expect("a language");
        let (old, new) = (self.text(true), self.text(false));
        let (was, now) = (File::read(&self.path, old), File::read(&self.path, new));
        let (was_code, now_code) = (Code::parse(language, old), Code::parse(language, new));
        let changes = was.changes(&now, &self.path);
        let (was_here, now_here) = (was.definitions(), now.definitions());
        let classes = [selection::line_classes(&self.path, old), selection::line_classes(&self.path, new)];
        let class = |side: usize, line: i64| classes[side].get((line - 1).max(0) as usize).copied().unwrap_or(LineClass::Blank);
        let test_file = selection::is_test_file(&self.path);
        let titles = [true, false].map(|side| selection::test_spans(&self.path, self.text(side)));

        let innermost = |here: &[Here], line: i64| -> Option<usize> {
            let around = |h: &Side| h.first <= line && line <= h.last;
            (0..here.len()).filter(|&i| around(&here[i].side)).min_by_key(|&i| here[i].side.last - here[i].side.first)
        };
        // The change that covers a definition, itself or as a part of an added or removed one.
        let change_at = |side: usize, span: &Side| {
            changes.iter().position(|c| {
                let own = if side == 0 { c.old.as_ref() } else { c.new.as_ref() };
                own.is_some_and(|s| {
                    s.span == span.span
                        || matches!(c.edit, Edit::Added | Edit::Removed) && s.span.start <= span.span.start && span.span.end <= s.span.end
                })
            })
        };

        let mut touched: BTreeSet<usize> = (0..changes.len()).collect();
        // A definition with the same words: its changed lines, before and now.
        let mut same: BTreeMap<String, [Vec<i64>; 2]> = BTreeMap::new();
        let mut loose: [Vec<i64>; 2] = Default::default();
        let mut attributes: BTreeMap<String, ()> = BTreeMap::new();
        let split = [true, false].map(|old| self.text(old).lines().collect::<Vec<&str>>());
        for hunk in &self.hunks {
            for (side, first, count) in [(0, hunk.old, hunk.old_len), (1, hunk.new, hunk.new_len)] {
                let here = if side == 0 { &was_here } else { &now_here };
                let text = &split[side];
                for line in first..first + count {
                    match innermost(here, line) {
                        Some(i) => match change_at(side, &here[i].side) {
                            Some(at) => drop(touched.insert(at)),
                            None => same.entry(here[i].qname.clone()).or_default()[side].push(line),
                        },
                        None => {
                            // An attribute or decorator belongs to the definition under it.
                            let below = (class(side, line) == LineClass::Attribute)
                                .then(|| (line..=text.len() as i64).find(|&l| class(side, l) == LineClass::Code))
                                .flatten()
                                .and_then(|l| innermost(here, l));
                            match below {
                                Some(i) if change_at(side, &here[i].side).is_some() => {}
                                Some(i) => {
                                    attributes.insert(here[i].qname.clone(), ());
                                    same.entry(here[i].qname.clone()).or_default()[side].push(line);
                                }
                                None => loose[side].push(line),
                            }
                        }
                    }
                }
            }
        }

        let mut out: Vec<Part> = touched.iter().map(|&i| self.definition(&changes[i], test_file)).collect();

        let comment_only = |old_lines: &[i64], new_lines: &[i64]| {
            old_lines.iter().all(|&l| class(0, l) == LineClass::Blank) && new_lines.iter().all(|&l| class(1, l) == LineClass::Blank)
        };
        let has_text =
            |side: usize, all: &[i64]| all.iter().any(|&l| split[side].get(l as usize - 1).is_some_and(|t| !t.trim().is_empty()));
        let spoken = |old_lines: &[i64], new_lines: &[i64]| {
            let pick = |side: usize, all: &[i64]| {
                all.iter().filter_map(|&l| split[side].get(l as usize - 1)).map(|l| format!("{l}\n")).collect::<String>()
            };
            pick(0, old_lines) + &pick(1, new_lines)
        };

        for (qname, [old_lines, new_lines]) in same {
            let pair = was_here.iter().find(|h| h.qname == qname).zip(now_here.iter().find(|h| h.qname == qname));
            let Some((a, b)) = pair else {
                loose[0].extend(old_lines);
                loose[1].extend(new_lines);
                continue;
            };
            let mut found = part(&self.path, Kind::Behaviour, b.side.first, b.side.last, &new[b.side.span.clone()]);
            (found.symbol, found.name, found.callable, found.line) = (Some(qname.clone()), b.name.clone(), b.callable, b.line);
            let shapes = was_code
                .as_ref()
                .zip(now_code.as_ref())
                .map(|(x, y)| x.shape(a.side.span.clone(), &|_| None) == y.shape(b.side.span.clone(), &|_| None));
            let changed_text = spoken(&old_lines, &new_lines);
            if shapes == Some(true) && !attributes.contains_key(&qname) {
                let whole = |here: &Here, side: usize, count: usize| {
                    count as i64 > here.side.last - here.side.first && change_at(side, &here.side).is_none()
                };
                if whole(a, 0, old_lines.len()) && whole(b, 1, new_lines.len()) && a.side.first != b.side.first {
                    found.kind = Kind::Moved;
                    found.proof = Some(format!("the same code as line {} of the base", a.side.first));
                    found.from = Some(from(&self.path, &a.side, Some(&qname)));
                } else if comments(&old[a.side.span.clone()], &self.path) == comments(&new[b.side.span.clone()], &self.path) {
                    found.kind = Kind::Format;
                    found.proof = Some("the same syntax tree and words; only layout differs".into());
                } else if !directs(&changed_text) {
                    found.kind = Kind::Docs;
                }
            }
            if test_file && found.kind == Kind::Behaviour {
                found.kind = Kind::Test;
            }
            out.push(found);
        }

        let whole_same = was_code
            .as_ref()
            .zip(now_code.as_ref())
            .is_some_and(|(a, b)| self.old.is_some() && self.new.is_some() && a.whole() == b.whole());
        for [old_lines, new_lines] in pair_runs(&self.hunks, loose) {
            if !has_text(0, &old_lines) && !has_text(1, &new_lines) {
                if self.old.is_some() && self.new.is_some() && whole_same {
                    let at = new_lines.first().or(old_lines.first()).copied().unwrap_or(1);
                    let mut found = part(&self.path, Kind::Format, at, new_lines.last().copied().unwrap_or(at), "");
                    found.proof = Some("only blank lines differ".into());
                    out.push(found);
                }
                continue;
            }
            let removed = new_lines.is_empty() && self.new.is_none();
            let (side, all) = if new_lines.is_empty() { (true, &old_lines) } else { (false, &new_lines) };
            let (first, last) = (all[0], all[all.len() - 1]);
            let content = if side { spoken(&old_lines, &[]) } else { lines(new, first, last) };
            // Lines that are only gone sit between two lines of the new file.
            let place = |line: i64| {
                let hunk = self.hunks.iter().find(|h| h.old <= line && line < h.old + h.old_len);
                hunk.map_or(line, |h| h.new.max(1))
            };
            let (first, last) = if side && !removed { (place(first), place(last)) } else { (first, last) };
            let text = spoken(&old_lines, &new_lines);
            let quiet = whole_same || comment_only(&old_lines, &new_lines);
            let mut kind = match () {
                _ if self.old.is_none() => Kind::Added,
                _ if removed => Kind::Removed,
                _ => Kind::Behaviour,
            };
            let mut found = part(&self.path, kind, first, last, &content);
            if quiet && !directs(&text) {
                let layout = whole_same && comments(old, &self.path) == comments(new, &self.path);
                kind = if layout { Kind::Format } else { Kind::Docs };
                found.proof = layout.then(|| "the same syntax tree and words; only layout differs".to_string());
            } else if test_file {
                kind = Kind::Test;
            }
            found.kind = kind;
            let at = if side { old_lines[0] } else { new_lines[0] };
            let titles = &titles[usize::from(!side)];
            found.symbol = titles.iter().filter(|t| t.0 <= at && at <= t.1).min_by_key(|t| t.1 - t.0).map(|t| t.2.clone());
            let code = |side: usize, all: &[i64]| -> Vec<&str> {
                all.iter()
                    .filter(|&&l| class(side, l) == LineClass::Code)
                    .filter_map(|&l| split[side].get(l as usize - 1).copied())
                    .collect()
            };
            let code: Vec<&str> = code(0, &old_lines).into_iter().chain(code(1, &new_lines)).collect();
            let closes = |l: &str| l.trim().trim_end_matches([';', ',']).chars().all(|c| matches!(c, ')' | '}' | '('));
            found.imports = !code.is_empty()
                && code.iter().any(|l| is_import(&self.path, l))
                && code.iter().all(|l| is_import(&self.path, l) || closes(l));
            out.push(found);
        }
        out
    }

    fn definition(&self, d: &Definition, test_file: bool) -> Part {
        let gone = d.edit == Edit::Removed;
        let side = if gone { d.old.as_ref() } else { d.new.as_ref() }.expect("a definition has a side");
        let kind = match d.edit {
            _ if test_file => Kind::Test,
            Edit::Body => Kind::Behaviour,
            Edit::Signature => Kind::Signature,
            Edit::Added => Kind::Added,
            Edit::Removed => Kind::Removed,
        };
        let mut out = part(&self.path, kind, side.first, side.last, &self.text(gone)[side.span.clone()]);
        (out.symbol, out.name, out.callable, out.line) = (Some(d.qname.clone()), d.name.clone(), d.callable, d.line);
        out.fresh = d.edit == Edit::Added;
        out
    }
}

fn from(path: &str, side: &Side, symbol: Option<&str>) -> From {
    From { path: path.to_string(), start_line: side.first, end_line: side.last, symbol: symbol.map(String::from) }
}

/// The words of the comments in `text`, without layout.
fn comments(text: &str, path: &str) -> Vec<String> {
    let Some(language) = lang::for_path(path) else { return Vec::new() };
    let mut parser = tree_sitter::Parser::new();
    let Some(tree) = parser.set_language(&language.language()).ok().and_then(|()| parser.parse(text, None)) else { return Vec::new() };
    let mut out = Vec::new();
    let mut todo = vec![tree.root_node()];
    while let Some(node) = todo.pop() {
        if node.kind().contains("comment") {
            out.extend(text[node.byte_range()].split_whitespace().map(String::from));
        } else {
            todo.extend((0..node.child_count()).rev().filter_map(|i| node.child(i)));
        }
    }
    out
}

/// The changed lines outside every definition, joined into runs. Old and new lines of one hunk
/// stay together.
fn pair_runs(hunks: &[Hunk], loose: [Vec<i64>; 2]) -> Vec<[Vec<i64>; 2]> {
    let [old, new]: [HashSet<i64>; 2] = loose.map(|all| all.into_iter().collect());
    let mut out: Vec<[Vec<i64>; 2]> = Vec::new();
    let mut end: Option<i64> = None;
    for hunk in hunks {
        let pick = |first: i64, count: i64, all: &HashSet<i64>| (first..first + count).filter(|l| all.contains(l)).collect::<Vec<i64>>();
        let (olds, news) = (pick(hunk.old, hunk.old_len, &old), pick(hunk.new, hunk.new_len, &new));
        if olds.is_empty() && news.is_empty() {
            continue;
        }
        let mut groups = runs(&news);
        if groups.is_empty() {
            groups.push((hunk.new, hunk.new - 1));
        }
        for (i, (first, last)) in groups.into_iter().enumerate() {
            let near = end.is_some_and(|end| first - end <= GAP + 1);
            if !near {
                out.push(Default::default());
            }
            let run = out.last_mut().expect("a run");
            if i == 0 {
                run[0].extend(&olds);
            }
            run[1].extend(news.iter().filter(|l| first <= **l && **l <= last));
            end = Some(last.max(first));
        }
    }
    out
}

/// Pair removed and added definitions with the same code: moved, or only given another name.
fn pair_moves(files: &[Changed], parts: &mut Vec<Part>) -> Vec<(String, String, usize)> {
    let texts: HashMap<&str, &Changed> = files.iter().map(|f| (f.path.as_str(), f)).collect();
    let mut codes: HashMap<(String, bool), Option<Code>> = HashMap::new();
    let mut shape = |p: &Part, gone: bool| -> Option<String> {
        let file = texts.get(p.path.as_str())?;
        let text = file.text(gone);
        let language = lang::for_path(&p.path)?;
        let code = codes.entry((p.path.clone(), gone)).or_insert_with(|| Code::parse(language, text)).as_ref()?;
        let start = text.find(&p.content).filter(|_| text.matches(p.content.as_str()).count() == 1)?;
        let own = |word: &str| (word == p.name).then(|| "\u{1a}".to_string());
        Some(format!("{}{}", language.family, code.shape(start..start + p.content.len(), &own)))
    };
    let mut gone: HashMap<String, Vec<usize>> = HashMap::new();
    let mut came: HashMap<String, Vec<usize>> = HashMap::new();
    let removed = |p: &Part, files: &HashMap<&str, &Changed>| {
        // A test that is gone has the kind of its file, so the text decides.
        p.symbol.is_some() && files.get(p.path.as_str()).is_some_and(|f| !f.text(false).contains(p.content.as_str()))
    };
    for (i, p) in parts.iter().enumerate().filter(|(_, p)| !p.name.is_empty() && p.kind != Kind::Behaviour && p.kind != Kind::Signature) {
        let is_gone = p.kind == Kind::Removed || p.kind == Kind::Test && removed(p, &texts);
        if let Some(shape) = shape(p, is_gone) {
            if is_gone { &mut gone } else { &mut came }.entry(shape).or_default().push(i);
        }
    }
    let mut renames = Vec::new();
    let mut dropped = BTreeSet::new();
    for (shape, olds) in &gone {
        let (&[old], Some(&[new])) = (&olds[..], came.get(shape).map(Vec::as_slice)) else { continue };
        let (a, b) = (parts[old].clone(), &mut parts[new]);
        let renamed = a.name != b.name;
        // Two empty functions are alike by chance.
        if renamed && shape.matches('\u{1e}').count() < 12 {
            continue;
        }
        let place = format!("{}:{}", a.path, a.start_line);
        b.kind = if renamed { Kind::Renamed } else { Kind::Moved };
        b.proof = Some(if renamed {
            format!("the same code as {} at {place} in the base, apart from its name", a.name)
        } else {
            format!("the same code as {place} in the base")
        });
        b.from = Some(From { path: a.path.clone(), start_line: a.start_line, end_line: a.end_line, symbol: a.symbol.clone() });
        if renamed {
            renames.push((a.name.clone(), b.name.clone(), new));
        }
        dropped.insert(old);
    }
    let mut at = 0;
    let places: Vec<usize> = (0..parts.len())
        .scan(0, |n, i| {
            let here = *n;
            *n += usize::from(!dropped.contains(&i));
            Some(here)
        })
        .collect();
    parts.retain(|_| {
        at += 1;
        !dropped.contains(&(at - 1))
    });
    renames.into_iter().map(|(old, new, i)| (old, new, places[i])).collect()
}

/// Parts that differ from the base only by names which a proven rename gave.
fn follow_renames(files: &[Changed], parts: &mut [Part], renames: &[(String, String, usize)]) -> Vec<(usize, usize)> {
    if renames.is_empty() {
        return Vec::new();
    }
    let word = |text: &str, name: &str| {
        text.match_indices(name).any(|(i, _)| {
            let glue = |c: char| c.is_alphanumeric() || c == '_';
            !text[..i].ends_with(glue) && !text[i + name.len()..].starts_with(glue)
        })
    };
    let mut out = Vec::new();
    for file in files.iter().filter(|f| f.old.is_some() && f.new.is_some()) {
        let Some(language) = lang::for_path(&file.path) else { continue };
        let (old, new) = (file.text(true), file.text(false));
        // A name that was there before could mean something else.
        let used: Vec<&(String, String, usize)> = renames.iter().filter(|(_, name, _)| !word(old, name)).collect();
        let Some(&&(_, _, first)) = used.iter().find(|(name, ..)| word(old, name)) else { continue };
        let (Some(was), Some(now)) = (Code::parse(language, old), Code::parse(language, new)) else { continue };
        let rename = |w: &str| used.iter().find(|(name, ..)| name == w).map(|(_, new, _)| new.clone());
        let here = File::read(&file.path, old).definitions();
        let there = File::read(&file.path, new).definitions();
        let whole = was.shape(0..old.len(), &rename) == now.whole();
        for (i, p) in parts.iter_mut().enumerate().filter(|(_, p)| p.path == file.path && matches!(p.kind, Kind::Behaviour | Kind::Test)) {
            let own = p
                .symbol
                .as_ref()
                .and_then(|name| Some((here.iter().find(|h| h.qname == *name)?, there.iter().find(|h| h.qname == *name)?)));
            let same =
                whole || own.is_some_and(|(a, b)| was.shape(a.side.span.clone(), &rename) == now.shape(b.side.span.clone(), &|_| None));
            if same {
                let names: Vec<String> = used.iter().filter(|(name, ..)| word(old, name)).map(|(a, b, _)| format!("{a} to {b}")).collect();
                p.kind = Kind::Renamed;
                p.proof = Some(format!("the same code after renaming {}", names.join(", ")));
                out.push((i, first));
            }
        }
    }
    out
}

fn read_changes(root: &Path, base: &str, skipped: &mut Vec<Skipped>) -> Result<Vec<Changed>> {
    let bytes = check::git_output(gitsnap::command(root).args([
        "diff",
        "--raw",
        "--no-abbrev",
        "-z",
        "-p",
        "-U0",
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
        "--no-renames",
        base,
        "--",
    ]))?;
    let mut found: BTreeMap<String, (u8, Vec<Hunk>)> =
        crate::radar::read_diff(&bytes)?.into_iter().map(|file| (file.path, (file.status, file.hunks.unwrap_or_default()))).collect();
    for path in gitsnap::untracked(root)? {
        match String::from_utf8(path) {
            Ok(path) => drop(found.entry(path).or_insert((b'A', Vec::new()))),
            Err(path) => skipped.push(Skipped { path: String::from_utf8_lossy(path.as_bytes()).into_owned(), reason: "name is not UTF-8" }),
        }
    }
    let mut blobs = gitsnap::Blobs::open(root)?;
    let mut out = Vec::new();
    for (path, (status, mut hunks)) in found {
        let mut skip = |reason| skipped.push(Skipped { path: path.clone(), reason });
        if crate::tiers::is_denied_path(&path) {
            skip("secret-like name");
            continue;
        }
        let at = root.join(&path);
        let meta = at.symlink_metadata();
        if meta.as_ref().is_ok_and(|m| !m.is_file()) {
            skip("link or submodule");
            continue;
        }
        if meta.as_ref().is_ok_and(|m| m.len() > tsindex::MAX_FILE) {
            skip("too large");
            continue;
        }
        let new = match &meta {
            Ok(_) => match std::fs::read(&at) {
                Ok(bytes) if bytes.contains(&0) => {
                    skip("binary");
                    continue;
                }
                Ok(bytes) => match String::from_utf8(bytes) {
                    Ok(text) => Some(text),
                    Err(_) => {
                        skip("not UTF-8");
                        continue;
                    }
                },
                Err(_) => {
                    skip("unreadable");
                    continue;
                }
            },
            Err(_) => None,
        };
        let old = if status == b'A' { None } else { blobs.text(base, &path)? };
        if status != b'A' && old.is_none() || old.as_ref().is_some_and(|t| t.contains('\0')) {
            skip("binary or too large in the base");
            continue;
        }
        if status == b'A' {
            let count = new.as_ref().map_or(0, |t| t.lines().count() as i64);
            hunks = vec![Hunk { old: 0, old_len: 0, new: 1, new_len: count }];
        }
        out.push(Changed { path, old, new, hunks });
    }
    Ok(out)
}

/// Whole files that only have another place: the same bytes under a new name.
fn moved_files(files: &mut Vec<Changed>) -> Vec<Part> {
    let mut gone: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, file) in files.iter().enumerate().filter(|(_, f)| f.new.is_none()) {
        gone.entry(file.text(true).to_string()).or_default().push(i);
    }
    let mut out = Vec::new();
    let mut done = BTreeSet::new();
    for (i, file) in files.iter().enumerate().filter(|(_, f)| f.old.is_none() && !f.text(false).trim().is_empty()) {
        let Some(&[from_at]) = gone.get(file.text(false)).map(Vec::as_slice) else { continue };
        if !done.insert(from_at) {
            continue;
        }
        done.insert(i);
        let count = file.text(false).lines().count() as i64;
        let mut p = part(&file.path, Kind::Moved, 1, count, file.text(false));
        p.proof = Some(format!("the same bytes as {} in the base", files[from_at].path));
        p.from = Some(From { path: files[from_at].path.clone(), start_line: 1, end_line: count, symbol: None });
        out.push(p);
    }
    let mut at = 0;
    files.retain(|_| {
        at += 1;
        !done.contains(&(at - 1))
    });
    out
}

/// Whether other files can use the definition of `p`: judged by its first line.
fn is_public(p: &Part) -> bool {
    let line = p.content.lines().find(|l| !l.trim_start().starts_with(['@', '#', '/', '*'])).unwrap_or("").trim_start();
    match lang::for_path(&p.path).map_or("", |l| l.family) {
        "rust" => line.starts_with("pub "),
        "js" => line.starts_with("export "),
        "go" => p.name.starts_with(char::is_uppercase),
        "python" => !p.name.starts_with('_') && !p.symbol.as_ref().is_some_and(|s| s.contains("._")),
        "swift" => line.contains("public ") || line.contains("open "),
        "jvm" => {
            p.path.ends_with(".java") && line.contains("public ")
                || p.path.ends_with(".kt") && !["private ", "internal "].iter().any(|w| line.contains(w))
        }
        "dotnet" => line.contains("public "),
        _ => false,
    }
}

fn symbol_id(c: &Connection, p: &Project, part: &Part) -> Option<i64> {
    c.prepare_cached(
        "SELECT id FROM node WHERE project_id = ?1 AND kind = 'symbol' AND source = 'treesitter' AND path = ?2 AND line = ?3 AND name = ?4",
    )
    .ok()?
    .query_row(params![p.id, part.path, part.line, part.name], |r| r.get(0))
    .ok()
}

/// The distinct definitions and files that call `id`, without calls guessed among several names.
fn count_callers(c: &Connection, p: &Project, id: i64) -> Result<usize> {
    Ok(c.prepare_cached(
        "SELECT count(DISTINCT path || ':' || src) FROM ts_ref WHERE dst = ?1 AND dst != 0 AND project_id = ?2 AND kind = 'call' AND amb <= 1 AND src != ?1",
    )?
    .query_row(params![id, p.id], |r| r.get::<_, i64>(0))? as usize)
}

/// Add callers, tests, history and reasons to the parts, and say what each one follows.
fn describe(
    c: &Connection,
    p: &Project,
    parts: &mut [Part],
    report: &check::Report,
    found: &Selection,
    history: &History,
    all: &BTreeSet<String>,
) -> Result<()> {
    let mut sites: HashMap<(&str, &str), Vec<Caller>> = HashMap::new();
    let lists: [(&[Site], bool); 2] = [(&report.missed, true), (&report.guesses, false)];
    for (site, certain) in lists.iter().flat_map(|(rows, certain)| rows.iter().map(move |site| (site, *certain))) {
        for (name, path) in site.uses() {
            sites.entry((name, path)).or_default().push(Caller { path: site.path.clone(), line: site.line, certain });
        }
    }
    let mut pairs: HashMap<String, Vec<Pair>> = HashMap::new();
    for part in parts.iter_mut() {
        if let Some(id) = symbol_id(c, p, part) {
            part.caller_count = count_callers(c, p, id)?;
        }
        let was = part.from.as_ref().map(|f| (f.symbol.as_deref().unwrap_or("").rsplit('.').next().unwrap_or(""), f.path.as_str()));
        // Nothing called new code before the change, so such a row is another thing of that name.
        for key in
            [Some((part.name.as_str(), part.path.as_str())).filter(|_| !part.fresh), was].into_iter().flatten().collect::<BTreeSet<_>>()
        {
            part.untouched_callers.extend(sites.get(&key).into_iter().flatten().cloned());
        }
        part.untouched_callers.sort_by(|a, b| b.certain.cmp(&a.certain).then_with(|| (&a.path, a.line).cmp(&(&b.path, b.line))));
        part.untouched_callers.truncate(CALLERS_MAX);
        if part.kind == Kind::Removed {
            part.caller_count = part.caller_count.max(part.untouched_callers.len());
        }
        let symbol = part.symbol.clone().unwrap_or_default();
        if let Some(links) = found.links.get(&(part.path.clone(), symbol)) {
            part.test_count = links.len();
            part.tests = links
                .iter()
                .take(TESTS_MAX)
                .map(|link| {
                    let test = &found.tests[link.test];
                    Reach {
                        path: test.path.clone(),
                        line: test.line,
                        name: test.name.clone(),
                        distance: link.distance,
                        certain: link.certain,
                    }
                })
                .collect();
        }
        part.usually_changes_with = pairs.entry(part.path.clone()).or_insert_with(|| history.missing(&p.root, &part.path, all)).clone();
        let tested = lang::for_path(&part.path).is_some_and(|l| selection::has_test_forms(l.family));
        let public = part.symbol.is_some() && is_public(part);
        let mut reasons = Vec::new();
        if !part.untouched_callers.is_empty() {
            reasons.push("untouched-caller");
        }
        if tested && part.callable && matches!(part.kind, Kind::Behaviour | Kind::Signature | Kind::Added) && part.test_count == 0 {
            reasons.push("no-test");
        }
        if public && matches!(part.kind, Kind::Signature | Kind::Removed | Kind::Renamed) && part.from.is_some() | part.kind.judged() {
            reasons.push("public-interface");
        }
        if part.kind.judged() && part.kind != Kind::Added && part.caller_count >= MANY_CALLERS {
            reasons.push("many-callers");
        }
        if part.kind.judged() && history.often_fixed(&part.path) {
            reasons.push("often-fixed");
        }
        part.reasons = reasons;
    }
    Ok(())
}

/// The part whose definition a changed caller calls, for a change that its callers must follow.
fn causes(c: &Connection, p: &Project, parts: &[Part]) -> Result<Vec<(usize, usize)>> {
    let mut ids: HashMap<i64, usize> = HashMap::new();
    for (i, part) in parts.iter().enumerate().filter(|(_, part)| !part.name.is_empty()) {
        ids.extend(symbol_id(c, p, part).map(|id| (id, i)));
    }
    let mut q = c.prepare_cached(
        "SELECT dst FROM ts_ref WHERE project_id = ?1 AND path = ?2 AND line BETWEEN ?3 AND ?4 AND dst != 0 AND amb <= 1 AND kind = 'call' ORDER BY line",
    )?;
    let mut out = Vec::new();
    for (i, part) in parts.iter().enumerate().filter(|(_, part)| part.follows.is_none() && !part.kind.proven() && part.kind != Kind::Docs) {
        let called = q.query_map(params![p.id, part.path, part.start_line, part.end_line], |r| r.get::<_, i64>(0))?;
        for id in called {
            let Some(&cause) = ids.get(&id?).filter(|&&cause| cause != i) else { continue };
            let changed = parts[cause].kind;
            let forced = matches!(changed, Kind::Signature | Kind::Renamed) || part.kind == Kind::Test && changed.judged();
            if forced && (part.kind == Kind::Test || part.kind == Kind::Behaviour || part.kind == Kind::Signature) {
                out.push((i, cause));
                break;
            }
        }
    }
    Ok(out)
}

fn weight(part: &Part) -> i64 {
    let kind = match part.kind {
        Kind::Signature => 14,
        Kind::Removed => 12,
        _ if part.imports => 1,
        Kind::Behaviour => 12,
        Kind::Added => 8,
        Kind::Config => 8,
        Kind::Test => 4,
        Kind::Docs => 2,
        Kind::Generated | Kind::Moved | Kind::Renamed | Kind::Format => 0,
    };
    let certain = part.untouched_callers.iter().any(|c| c.certain);
    let reasons: i64 = part
        .reasons
        .iter()
        .map(|reason| match *reason {
            "untouched-caller" if certain => 100,
            "untouched-caller" => 25,
            "public-interface" => 15,
            "no-test" => 15,
            "many-callers" => 12,
            _ => 6,
        })
        .sum();
    kind * 2
        + reasons
        + if part.kind.judged() && part.kind != Kind::Added { (part.caller_count as i64).min(MANY_CALLERS as i64) } else { 0 }
}

/// The most telling parts first, each followed by the parts it caused.
fn arrange(parts: Vec<Part>, follows: &[(usize, usize)]) -> Vec<Part> {
    let mut parent: Vec<Option<usize>> = vec![None; parts.len()];
    for &(i, cause) in follows {
        let mut at = Some(cause);
        while at.is_some_and(|a| a != i) {
            at = at.and_then(|a| parent[a]);
        }
        if at.is_none() && parent[i].is_none() {
            parent[i] = Some(cause);
        }
    }
    let mut order: Vec<usize> = (0..parts.len()).collect();
    order.sort_by_key(|&i| (std::cmp::Reverse(weight(&parts[i])), parts[i].path.clone(), parts[i].start_line));
    let mut below: Vec<Vec<usize>> = vec![Vec::new(); parts.len()];
    for &i in &order {
        if let Some(cause) = parent[i] {
            below[cause].push(i);
        }
    }
    // A cause moves up to the most telling of what it caused.
    fn best(i: usize, below: &[Vec<usize>], parts: &[Part]) -> i64 {
        below[i].iter().map(|&b| best(b, below, parts)).fold(weight(&parts[i]), i64::max)
    }
    let mut roots: Vec<usize> = order.into_iter().filter(|&i| parent[i].is_none()).collect();
    roots.sort_by_key(|&i| std::cmp::Reverse(best(i, &below, &parts)));
    let mut sequence = Vec::with_capacity(parts.len());
    let mut todo: Vec<usize> = roots.into_iter().rev().collect();
    while let Some(i) = todo.pop() {
        sequence.push(i);
        todo.extend(below[i].iter().rev());
    }
    let ids: Vec<String> = parts.iter().map(|p| p.id.clone()).collect();
    let mut parts: Vec<Option<Part>> = parts.into_iter().map(Some).collect();
    sequence
        .into_iter()
        .filter_map(|i| {
            let mut part = parts[i].take()?;
            part.follows = parent[i].map(|cause| ids[cause].clone());
            Some(part)
        })
        .collect()
}

/// A part keeps its id while its own text stays the same, wherever other edits push it.
fn identify(parts: &mut [Part]) {
    let mut seen: HashMap<String, usize> = HashMap::new();
    for part in parts {
        let mut hash = Sha256::new();
        for text in [&part.path, part.symbol.as_deref().unwrap_or(""), part.kind.word(), &part.content] {
            hash.update(text.as_bytes());
            hash.update([0]);
        }
        let id = format!("{:x}", hash.finalize())[..16].to_string();
        let n = seen.entry(id.clone()).or_default();
        *n += 1;
        part.id = if *n == 1 { id } else { format!("{id}-{n}") };
    }
}

/// Review the difference between `given` (None: where the work on this branch starts) and the
/// working tree at `cwd`.
pub fn run(cwd: &Path, given: Option<&str>) -> Result<Review> {
    let started = Instant::now();
    crate::bg::be_gentle();
    let mut c = crate::db::open_rw()?;
    let p = crate::mcp::checkout_project(&c, cwd)?.context("project not indexed; run `fox index` first")?;
    selection::refresh(&mut c, &p, cwd, true)?;
    let base = crate::checkouts::base(&p.root, given)?;
    let mut skipped = Vec::new();
    let mut files = read_changes(&p.root, &base.commit, &mut skipped)?;
    let all: BTreeSet<String> = files.iter().map(|f| f.path.clone()).chain(skipped.iter().map(|s| s.path.clone())).collect();
    let mut parts = moved_files(&mut files);
    for file in &files {
        let generated = is_lockfile(&file.path)
            || crate::search::is_vendor_or_generated(&file.path)
            || says_generated(file.new.as_deref().or(file.old.as_deref()).unwrap_or(""));
        parts.extend(match () {
            _ if generated => {
                let mut all = file.plain(Kind::Generated);
                all.truncate(1);
                all[0].end_line = file.new.as_ref().or(file.old.as_ref()).map_or(1, |t| t.lines().count().max(1) as i64);
                all[0].start_line = 1;
                all[0].content = file.new.clone().unwrap_or_default();
                all
            }
            _ if lang::for_path(&file.path).is_some() => {
                let found = file.code();
                if found.is_empty() { file.plain(Kind::Behaviour).into_iter().take(1).collect() } else { found }
            }
            _ if selection::is_documentation(&file.path) => file.plain(Kind::Docs),
            _ if crate::search::is_test_path(&file.path) => file.plain(Kind::Test),
            _ => file.plain(if is_config(&file.path) { Kind::Config } else { Kind::Behaviour }),
        });
    }
    let renames = pair_moves(&files, &mut parts);
    let mut follows = follow_renames(&files, &mut parts, &renames);
    let report = check::since(&mut c, &p, Some(&base), check::Index::Current)?;
    let found = selection::for_diff(&c, &p, &base.commit, Default::default())?;
    let history = &found.history;
    describe(&c, &p, &mut parts, &report, &found, history, &all)?;
    for &(i, cause) in &follows {
        parts[i].follows = Some(parts[cause].id.clone());
    }
    follows.extend(causes(&c, &p, &parts)?);
    identify(&mut parts);
    let mut parts = arrange(parts, &follows);
    let truncated = parts.len() > PARTS_MAX;
    parts.truncate(PARTS_MAX);
    let mut notes: Vec<String> = base.note.iter().cloned().collect();
    if history.cut {
        notes.push("Git took too long, so only the newest commits count for files that change together.".into());
    }
    if found.stale || report.stale {
        notes.push("Some files changed after they were indexed; calls in them are guesses.".into());
    }
    let dirty = !check::git_output(gitsnap::command(&p.root).args(["status", "--porcelain"]))?.is_empty();
    Ok(Review {
        version: 1,
        base: base.commit,
        head: if dirty { "working tree".into() } else { check::git(&p.root, &["rev-parse", "HEAD"])?.trim().to_string() },
        parts,
        skipped,
        limits: Limits { truncated, ms: started.elapsed().as_millis() as u64 },
        notes,
        base_name: base.name,
    })
}

fn count(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// The parts to read, most telling first, then what is proven and needs no reading.
pub fn render(r: &Review, rows: usize) -> String {
    let mut out = String::new();
    let files: BTreeSet<&str> = r.parts.iter().map(|p| p.path.as_str()).collect();
    let name = r.base_name.as_ref().map_or(String::new(), |name| format!("{name} "));
    let _ = writeln!(
        out,
        "fox review: {} in {} since {name}({})",
        count(r.parts.len(), "part", "parts"),
        count(files.len(), "file", "files"),
        &r.base[..12]
    );
    let quiet = |p: &Part| p.kind.proven() && p.untouched_callers.is_empty() || p.kind == Kind::Generated;
    let read: Vec<&Part> = r.parts.iter().filter(|p| !quiet(p)).collect();
    for part in read.iter().take(rows) {
        let mut why: Vec<String> = Vec::new();
        for reason in &part.reasons {
            why.push(match *reason {
                "untouched-caller" => {
                    let first = &part.untouched_callers[0];
                    let sure = if first.certain { "" } else { "possibly " };
                    let more = if part.untouched_callers.len() > 1 {
                        format!(" and {} more", part.untouched_callers.len() - 1)
                    } else {
                        String::new()
                    };
                    format!("{sure}not updated: {}:{}{more}", first.path, first.line)
                }
                "no-test" => "no test calls it".into(),
                "public-interface" => "other packages can use it".into(),
                "many-callers" => format!("{} callers", part.caller_count),
                _ => "often fixed".into(),
            });
        }
        if let Some(test) = part.tests.first().filter(|_| part.kind != Kind::Test) {
            why.push(format!("{}, nearest {}:{}", count(part.test_count, "test", "tests"), test.path, test.line));
        }
        if let Some(proof) = &part.proof {
            why.push(proof.clone());
        }
        let symbol = part.symbol.as_ref().map_or(String::new(), |s| format!(" {s}"));
        let indent = if part.follows.is_some() { "    " } else { "  " };
        let why = if why.is_empty() { String::new() } else { format!("  {}", why.join("; ")) };
        let _ = writeln!(out, "{indent}{} {}:{}-{}{symbol}{why}", part.kind.word(), part.path, part.start_line, part.end_line);
    }
    if read.len() > rows {
        let _ = writeln!(out, "  +{} more (--json lists all)", read.len() - rows);
    }
    let mut pairs: Vec<(&str, &Pair)> =
        r.parts.iter().flat_map(|p| p.usually_changes_with.iter().map(|pair| (p.path.as_str(), pair))).collect();
    pairs.sort_by_key(|(path, pair)| (pair.path.clone(), *path));
    pairs.dedup_by_key(|(_, pair)| pair.path.clone());
    for (path, pair) in pairs.iter().take(3) {
        let _ = writeln!(out, "not in this change: {} changed with {path} in {} of {} commits", pair.path, pair.together, pair.of);
    }
    let mut proven: BTreeMap<&str, usize> = BTreeMap::new();
    for part in r.parts.iter().filter(|p| quiet(p)) {
        *proven.entry(part.kind.word()).or_default() += 1;
    }
    if !proven.is_empty() {
        let list: Vec<String> = proven.iter().map(|(kind, n)| format!("{n} {kind}")).collect();
        let _ = writeln!(out, "same code as before or generated: {}", list.join(", "));
    }
    for skipped in r.skipped.iter().take(5) {
        let _ = writeln!(out, "not read: {} ({})", skipped.path, skipped.reason);
    }
    if r.skipped.len() > 5 {
        let _ = writeln!(out, "not read: {} more", r.skipped.len() - 5);
    }
    for note in &r.notes {
        let _ = writeln!(out, "note: {note}");
    }
    out
}

/// `fox review [--base REV] [--json]`.
pub fn cli(a: &crate::cli::Args, cwd: &Path) -> Result<String> {
    let r = run(cwd, a.opt.get("base").map(String::as_str))?;
    if a.flags.contains("json") { Ok(serde_json::to_string(&r)? + "\n") } else { Ok(render(&r, 40)) }
}
