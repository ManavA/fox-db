//! Project notes (Markdown under `[notes] dirs`): wikilinks resolved at read time, and code anchors judged fresh, stale or unknown from the index and git.

use crate::docref::{self, Cite};
use crate::project::Project;
use anyhow::{Result, bail};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashMap};
use std::fmt::Write;
use std::path::Path;
use std::process::{Command, Stdio};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    /// 1-based line in the note.
    pub line: usize,
    pub raw: String,
    /// Empty for a link to a heading of the same note (`[[#Heading]]`).
    pub target: String,
    /// The last `#` part, without the `#`.
    pub heading: Option<String>,
    pub alias: Option<String>,
}

/// The wikilinks of a Markdown text, in order, outside fenced blocks and inline code.
pub fn links(md: &str) -> Vec<Link> {
    let mut out = vec![];
    let mut fence = false;
    for (i, l) in md.lines().enumerate() {
        let t = l.trim_start();
        if t.starts_with("```") || t.starts_with("~~~") {
            fence = !fence;
            continue;
        }
        if fence {
            continue;
        }
        let parts: Vec<&str> = l.split('`').collect();
        for (k, part) in parts.iter().enumerate() {
            if k % 2 == 1 && k + 1 < parts.len() {
                continue;
            }
            let mut rest = *part;
            while let Some(a) = rest.find("[[") {
                let Some(b) = rest[a + 2..].find("]]") else { break };
                let inner = &rest[a + 2..a + 2 + b];
                rest = &rest[a + 4 + b..];
                if inner.trim().is_empty() || inner.contains('[') {
                    continue;
                }
                let (dest, alias) = match inner.split_once('|') {
                    Some((d, a)) => (d, Some(a.trim().to_string()).filter(|a| !a.is_empty())),
                    None => (inner, None),
                };
                let (target, heading) = match dest.split_once('#') {
                    Some((t, h)) => (t, h.rsplit('#').next().map(str::trim).filter(|h| !h.is_empty()).map(str::to_string)),
                    None => (dest, None),
                };
                let target = target.trim();
                let target = target.strip_suffix(".md").or_else(|| target.strip_suffix(".MD")).unwrap_or(target);
                out.push(Link { line: i + 1, raw: format!("[[{inner}]]"), target: target.to_string(), heading, alias });
            }
        }
    }
    out
}

/// A note's title: frontmatter `title:`, else its first `# ` heading, else its file name.
pub fn title(md: &str, rel: &str) -> String {
    let mut lines = md.lines();
    if lines.next().is_some_and(|l| l.trim_end() == "---") {
        for l in lines.by_ref() {
            if l.trim_end() == "---" {
                break;
            }
            if let Some(v) = l.strip_prefix("title:") {
                let v = v.trim().trim_matches(|c| c == '"' || c == '\'').trim();
                if !v.is_empty() {
                    return v.to_string();
                }
            }
        }
    }
    crate::markdown::split(md, Some(1)).into_iter().find(|s| s.level == 1).map(|s| s.title).unwrap_or_else(|| stem(rel).to_string())
}

/// What the indexer stores on a Markdown file's node.
pub fn meta(md: &str, rel: &str) -> Value {
    let links: Vec<Value> = links(md).into_iter().map(|l| json!([l.line, l.raw, l.target, l.heading, l.alias])).collect();
    json!({"note": {"title": title(md, rel), "links": links}})
}

fn meta_of(p: &Project, rel: &str) -> Value {
    read_note(p, rel).map(|t| meta(&t, rel)).unwrap_or_default()
}

fn stem(rel: &str) -> &str {
    let name = rel.rsplit('/').next().unwrap_or(rel);
    name.rsplit_once('.').map_or(name, |x| x.0)
}

fn slug(s: &str) -> String {
    let mut out = String::new();
    for c in s.trim().chars().flat_map(char::to_lowercase) {
        if c.is_alphanumeric() {
            out.push(c);
        } else if !out.ends_with('-') && matches!(c, ' ' | '-' | '_') {
            out.push('-');
        }
    }
    out.trim_matches('-').to_string()
}

fn is_markdown(rel: &str) -> bool {
    let l = rel.to_ascii_lowercase();
    l.ends_with(".md") || l.ends_with(".markdown")
}

/// The configured notes folders, normalized (`""` is the whole project).
fn dirs() -> Vec<String> {
    crate::config::get().notes.dirs.iter().map(|d| norm_dir(d)).collect()
}

fn norm_dir(d: &str) -> String {
    let d = d.trim().trim_start_matches("./").trim_matches('/');
    if d == "." { String::new() } else { d.to_string() }
}

fn dir_of<'a>(dirs: &'a [String], rel: &str) -> Option<&'a str> {
    dirs.iter().map(String::as_str).find(|d| d.is_empty() || rel.strip_prefix(*d).is_some_and(|r| r.starts_with('/')))
}

/// Is `rel` a note under the configured folders?
pub fn is_note(rel: &str) -> bool {
    is_markdown(rel) && dir_of(&dirs(), rel).is_some()
}

struct Head {
    title: String,
    level: i64,
    line: usize,
    /// Last line of the section with its subsections.
    end: usize,
}

struct Note {
    path: String,
    title: String,
    links: Vec<Link>,
    heads: Vec<Head>,
}

/// The project's indexed notes and their lookup keys.
pub struct Notes {
    list: Vec<Note>,
    keys: [HashMap<String, Vec<usize>>; 4],
}

#[derive(Debug, Clone, PartialEq)]
enum Res {
    Note(usize),
    Section(usize, usize),
    /// `^block` targets: the note resolves, block ids are not indexed.
    Block(usize),
    NoHeading(usize),
    Missing,
    Ambiguous(Vec<usize>),
}

impl Res {
    fn note(&self) -> Option<usize> {
        match *self {
            Res::Note(n) | Res::Section(n, _) | Res::Block(n) | Res::NoHeading(n) => Some(n),
            _ => None,
        }
    }
}

impl Notes {
    pub fn load(c: &Connection, p: &Project) -> Result<Notes> {
        let dirs = dirs();
        let mut list: Vec<Note> = vec![];
        let mut seen = std::collections::HashSet::new();
        let mut files = c.prepare_cached(
            "SELECT path, meta FROM node WHERE project_id = ?1 AND kind = 'file' AND path >= ?2 AND path < ?3 ORDER BY path",
        )?;
        let mut heads = c.prepare_cached(
            "SELECT path, name, line, COALESCE(json_extract(meta, '$.level'), 1) FROM node
             WHERE project_id = ?1 AND kind = 'doc_section' AND path >= ?2 AND path < ?3 ORDER BY path, line",
        )?;
        let mut sections: HashMap<String, Vec<Head>> = HashMap::new();
        for d in &dirs {
            let (lo, hi) = if d.is_empty() { (String::new(), "\u{10ffff}".to_string()) } else { (format!("{d}/"), format!("{d}0")) };
            for r in files.query_map(params![p.id, lo, hi], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)))? {
                let (path, meta) = r?;
                if !is_markdown(&path) || !seen.insert(path.clone()) {
                    continue;
                }
                // Files indexed before notes existed carry no note facts until they change.
                let m: Value = match meta.and_then(|m| serde_json::from_str::<Value>(&m).ok()).filter(|m| m["note"].is_object()) {
                    Some(m) => m,
                    None => meta_of(p, &path),
                };
                let links = m["note"]["links"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|l| {
                        let s = |k: usize| l[k].as_str().map(str::to_string);
                        Link {
                            line: l[0].as_u64().unwrap_or(0) as usize,
                            raw: s(1).unwrap_or_default(),
                            target: s(2).unwrap_or_default(),
                            heading: s(3),
                            alias: s(4),
                        }
                    })
                    .collect();
                let title = m["note"]["title"].as_str().map_or_else(|| stem(&path).to_string(), str::to_string);
                list.push(Note { path, title, links, heads: vec![] });
            }
            for r in heads.query_map(params![p.id, lo, hi], |r| Ok((r.get::<_, String>(0)?, r.get(1)?, r.get::<_, i64>(2)?, r.get(3)?)))? {
                let (path, title, line, level) = r?;
                sections.entry(path).or_default().push(Head { title, level, line: line as usize, end: usize::MAX });
            }
        }
        list.sort_by(|a, b| a.path.cmp(&b.path));
        let mut keys: [HashMap<String, Vec<usize>>; 4] = Default::default();
        for (i, n) in list.iter_mut().enumerate() {
            let mut hs = sections.remove(&n.path).unwrap_or_default();
            hs.sort_by_key(|h| h.line);
            hs.dedup_by_key(|h| h.line);
            for k in 0..hs.len() {
                hs[k].end = hs[k + 1..].iter().find(|x| x.level <= hs[k].level).map_or(usize::MAX, |x| x.line - 1);
            }
            n.heads = hs;
            let no_ext = |p: &str| p.rsplit_once('.').map_or(p, |x| x.0).to_lowercase();
            let mut add = |k: usize, key: String| {
                let v = keys[k].entry(key).or_default();
                if !v.contains(&i) {
                    v.push(i);
                }
            };
            if let Some(d) = dir_of(&dirs, &n.path).filter(|d| !d.is_empty()) {
                add(0, no_ext(&n.path[d.len() + 1..]));
            }
            add(0, no_ext(&n.path));
            add(1, stem(&n.path).to_lowercase());
            add(2, n.title.to_lowercase());
            add(3, slug(stem(&n.path)));
            add(3, slug(&n.title));
        }
        Ok(Notes { list, keys })
    }

    fn index(&self, rel: &str) -> Option<usize> {
        self.list.iter().position(|n| n.path == rel)
    }

    fn resolve(&self, from: Option<usize>, l: &Link) -> Res {
        let n = if l.target.is_empty() {
            match from {
                Some(f) => f,
                None => return Res::Missing,
            }
        } else {
            let t = l.target.trim_start_matches("./").to_lowercase();
            let hit =
                [t.clone(), t.clone(), t.clone(), slug(&t)].iter().zip(&self.keys).find_map(|(k, m)| m.get(k).filter(|v| !v.is_empty()));
            match hit.map(Vec::as_slice) {
                Some([one]) => *one,
                Some(many) => return Res::Ambiguous(many.to_vec()),
                None => return Res::Missing,
            }
        };
        let Some(h) = &l.heading else { return Res::Note(n) };
        if h.starts_with('^') {
            return Res::Block(n);
        }
        match self.list[n].heads.iter().position(|x| x.title.eq_ignore_ascii_case(h) || slug(&x.title) == slug(h)) {
            Some(s) => Res::Section(n, s),
            None => Res::NoHeading(n),
        }
    }

    fn describe(&self, from: usize, l: &Link, r: &Res) -> String {
        let path = |n: usize| self.list[n].path.as_str();
        match r {
            Res::Note(n) => format!("-> {}", path(*n)),
            Res::Section(n, s) if *n == from => format!("-> #{}", self.list[*n].heads[*s].title),
            Res::Section(n, s) => format!("-> {}#{}", path(*n), self.list[*n].heads[*s].title),
            Res::Block(n) => format!("-> {} (block ids are not checked)", path(*n)),
            Res::NoHeading(n) => format!("unresolved: {} has no heading \"{}\"", path(*n), l.heading.as_deref().unwrap_or_default()),
            Res::Missing => "unresolved: no such note".into(),
            Res::Ambiguous(v) => format!("ambiguous: {}", v.iter().map(|&n| path(n)).collect::<Vec<_>>().join(", ")),
        }
    }

    /// The note (and section) a fox_read target names: `[[Link]]` or `path.md[#Heading]`.
    fn target(&self, t: &str) -> Option<std::result::Result<(usize, Option<usize>), String>> {
        let found = |r: Res, l: &Link| match r {
            Res::Note(n) | Res::Block(n) => Ok((n, None)),
            Res::Section(n, s) => Ok((n, Some(s))),
            r => Err(format!("{} {}\n", l.raw, self.describe(usize::MAX, l, &r))),
        };
        if t.starts_with("[[") && t.ends_with("]]") {
            let l = links(t).pop()?;
            return Some(found(self.resolve(None, &l), &l));
        }
        let (rel, heading) = t.split_once('#').map_or((t, None), |(a, b)| (a, Some(b)));
        let rel = rel.trim_start_matches("./");
        if !is_markdown(rel) || dir_of(&dirs(), rel).is_none() {
            return None;
        }
        let Some(n) = self.index(rel) else { return Some(Err(format!("{t}: no such note\n"))) };
        let l = Link { line: 0, raw: t.into(), target: String::new(), heading: heading.map(str::to_string), alias: None };
        Some(found(self.resolve(Some(n), &l), &l))
    }

    fn scope(&self, n: usize, s: Option<usize>) -> (usize, usize) {
        s.map_or((1, usize::MAX), |s| (self.list[n].heads[s].line, self.list[n].heads[s].end))
    }

    fn backlinks(&self, n: usize, s: Option<usize>) -> Vec<String> {
        let (a, b) = self.scope(n, s);
        let mut out = vec![];
        for (m, note) in self.list.iter().enumerate() {
            for l in &note.links {
                let r = self.resolve(Some(m), l);
                let hit = match r {
                    Res::Section(x, h) => x == n && (a..=b).contains(&self.list[n].heads[h].line),
                    _ => s.is_none() && r.note() == Some(n),
                };
                if hit {
                    let d = match r {
                        Res::Note(_) => String::new(),
                        Res::Section(_, h) => format!(" -> #{}", self.list[n].heads[h].title),
                        _ => format!(" {}", self.describe(n, l, &r)),
                    };
                    out.push(format!("  {}:{} {}{d}", note.path, l.line, l.raw));
                }
            }
        }
        out
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Fresh,
    Stale,
    Unknown,
}

impl State {
    pub fn label(self) -> &'static str {
        match self {
            State::Fresh => "fresh",
            State::Stale => "stale",
            State::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Anchor {
    pub line: usize,
    pub text: String,
    pub state: State,
    pub detail: String,
}

fn is_handle(s: &str) -> bool {
    s.split_once(':')
        .is_some_and(|(k, h)| k.len() == 1 && "sfdcmgax".contains(k) && !h.is_empty() && h.chars().all(|c| c.is_ascii_hexdigit()))
}

/// `(old start, old count, new start, new count)` of a diff hunk.
type Hunk = (usize, usize, usize, usize);

/// A definition's name and the last segment of its container.
type NameIn = (String, Option<String>);

/// git answers for one note's anchors, asked once each.
struct Git<'a> {
    root: &'a Path,
    exists: HashMap<(String, String), bool>,
    diffs: HashMap<(String, String), Vec<Hunk>>,
    renames: HashMap<String, HashMap<String, String>>,
    words: HashMap<(Option<String>, String), bool>,
    defined: HashMap<(String, String, Option<String>), Option<BTreeSet<String>>>,
    parsed: HashMap<(String, String), Option<Vec<NameIn>>>,
}

impl<'a> Git<'a> {
    fn new(root: &'a Path) -> Self {
        Git {
            root,
            exists: HashMap::new(),
            diffs: HashMap::new(),
            renames: HashMap::new(),
            words: HashMap::new(),
            defined: HashMap::new(),
            parsed: HashMap::new(),
        }
    }

    /// The commit that last wrote each line of the note. Lines not committed have none, and
    /// in a shallow clone neither do lines blamed on the graft (`boundary`): their real commit
    /// is not in the clone.
    fn blame(&self, rel: &str) -> HashMap<usize, String> {
        let shallow = docref::git(self.root, &["rev-parse", "--is-shallow-repository"]).is_some_and(|o| o.trim() == "true");
        let mut lines: Vec<(usize, String)> = vec![];
        let mut boundary = std::collections::HashSet::new();
        let mut cur = String::new();
        for l in docref::git(self.root, &["blame", "--porcelain", "--", rel]).unwrap_or_default().lines() {
            if l == "boundary" {
                boundary.insert(cur.clone());
                continue;
            }
            let mut it = l.split(' ');
            if let (Some(sha), Some(_), Some(fin)) = (it.next(), it.next(), it.next())
                && sha.len() == 40
                && sha.chars().all(|c| c.is_ascii_hexdigit())
                && let Ok(fin) = fin.parse()
            {
                cur = sha.to_string();
                if sha.chars().any(|c| c != '0') {
                    lines.push((fin, cur.clone()));
                }
            }
        }
        lines.into_iter().filter(|(_, sha)| !(shallow && boundary.contains(sha))).collect()
    }

    fn exists(&mut self, base: &str, rel: &str) -> bool {
        let root = self.root;
        *self
            .exists
            .entry((base.into(), rel.into()))
            .or_insert_with(|| docref::git(root, &["cat-file", "-e", &format!("{base}:{rel}")]).is_some())
    }

    /// The hunks from `base` to the working tree.
    fn hunks(&mut self, base: &str, rel: &str) -> &[Hunk] {
        let root = self.root;
        self.diffs.entry((base.into(), rel.into())).or_insert_with(|| {
            let diff = docref::git(root, &["diff", "-U0", "--no-color", "--no-ext-diff", base, "--", rel]).unwrap_or_default();
            let n = |s: &str| -> (usize, usize) {
                let mut it = s.split(',');
                (it.next().and_then(|x| x.parse().ok()).unwrap_or(0), it.next().map_or(1, |x| x.parse().unwrap_or(1)))
            };
            diff.lines()
                .filter_map(|l| {
                    let mut it = l.strip_prefix("@@ ")?.split_whitespace();
                    let (os, oc) = n(it.next()?.strip_prefix('-')?);
                    let (ns, nc) = n(it.next()?.strip_prefix('+')?);
                    Some((os, oc, ns, nc))
                })
                .collect()
        })
    }

    /// The files that defined `name` (inside `parent`) at `base`, parsed from that commit with
    /// the indexer's own parser. `None` when that cannot be shown: git failed, or too many files
    /// mention the name to parse them all.
    fn defined_at(&mut self, base: &str, name: &str, parent: Option<&str>) -> Option<BTreeSet<String>> {
        let key = (base.to_string(), name.to_string(), parent.map(str::to_string));
        if let Some(v) = self.defined.get(&key) {
            return v.clone();
        }
        let v = self.find_defined(base, name, parent);
        self.defined.insert(key, v.clone());
        v
    }

    fn find_defined(&mut self, base: &str, name: &str, parent: Option<&str>) -> Option<BTreeSet<String>> {
        let excludes = [":(exclude)*.md", ":(exclude)*.markdown", ":(exclude)*.MD"];
        let o = Command::new("git")
            .args(["grep", "-l", "-w", "-F", "-e", name, base, "--", "."])
            .args(excludes)
            .current_dir(self.root)
            .stderr(Stdio::null())
            .output()
            .ok()?;
        let listed = match o.status.code() {
            Some(0) => String::from_utf8_lossy(&o.stdout).into_owned(),
            Some(1) => String::new(),
            _ => return None,
        };
        let files: Vec<&str> = listed.lines().filter_map(|l| l.strip_prefix(base)?.strip_prefix(':')).collect();
        if files.len() > 64 {
            return None;
        }
        let mut out = BTreeSet::new();
        for f in files {
            if crate::lang::for_path(f).is_none() {
                continue;
            }
            let defs = self.defs_at(base, f)?;
            if defs.iter().any(|(n, c)| n == name && parent.is_none_or(|want| c.as_deref() == Some(want))) {
                out.insert(f.to_string());
            }
        }
        Some(out)
    }

    /// Each definition's name and the last segment of its container in `f` at `base`, parsed once.
    fn defs_at(&mut self, base: &str, f: &str) -> Option<&[NameIn]> {
        let root = self.root;
        self.parsed
            .entry((base.to_string(), f.to_string()))
            .or_insert_with(|| {
                let lang = crate::lang::for_path(f)?;
                let text = docref::git(root, &["cat-file", "-p", &format!("{base}:{f}")])?;
                let parsed = crate::tsindex::extract(lang, text.as_bytes());
                Some(
                    (0..parsed.defs.len())
                        .map(|i| {
                            let c = parsed.container_of(i).map(|c| c.rsplit(['.', ':']).next().unwrap_or(&c).to_string());
                            (parsed.defs[i].name.clone(), c)
                        })
                        .collect(),
                )
            })
            .as_deref()
    }

    fn lines_at(&self, base: &str, rel: &str) -> Option<usize> {
        docref::git(self.root, &["cat-file", "-p", &format!("{base}:{rel}")]).map(|t| t.lines().count())
    }

    fn renamed(&mut self, base: &str, rel: &str) -> Option<String> {
        let root = self.root;
        let m = self.renames.entry(base.into()).or_insert_with(|| {
            docref::git(root, &["diff", "--name-status", "-M", base])
                .unwrap_or_default()
                .lines()
                .filter_map(|l| {
                    let f: Vec<&str> = l.split('\t').collect();
                    (f.len() == 3 && f[0].starts_with('R')).then(|| (f[1].to_string(), f[2].to_string()))
                })
                .collect()
        });
        m.get(rel).cloned()
    }

    /// Does the word occur in the project's non-Markdown files, at `base` or (None) in the
    /// working tree? A failed search counts as found, so it can never prove an absence.
    fn word(&mut self, base: Option<&str>, w: &str) -> bool {
        let root = self.root;
        *self.words.entry((base.map(str::to_string), w.into())).or_insert_with(|| {
            let mut args = vec!["grep", "-q", "-w", "-F", "-e", w];
            match base {
                Some(b) => args.push(b),
                None => args.push("--untracked"),
            }
            args.extend(["--", ".", ":(exclude)*.md", ":(exclude)*.markdown", ":(exclude)*.MD"]);
            let st = Command::new("git").args(&args).current_dir(root).stdout(Stdio::null()).stderr(Stdio::null()).status();
            !matches!(st.map(|s| s.code()), Ok(Some(1)))
        })
    }
}

struct Def {
    path: String,
    line: usize,
    end: usize,
}

fn defs(c: &Connection, pid: i64, name: &str, parent: Option<&str>) -> Result<Vec<Def>> {
    let mut q = c.prepare_cached(
        "SELECT path, COALESCE(line, 1), COALESCE(end_line, line, 1), json_extract(meta, '$.parent') FROM node
         WHERE project_id = ?1 AND kind = 'symbol' AND stale = 0 AND name = ?2 COLLATE NOCASE AND name = ?2 COLLATE BINARY
         AND path IS NOT NULL ORDER BY path, line",
    )?;
    let rows = q.query_map(params![pid, name], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?, r.get::<_, Option<String>>(3)?))
    })?;
    let mut out = vec![];
    for r in rows {
        let (path, line, end, par) = r?;
        let last = par.as_deref().map(|x| x.rsplit(['.', ':']).next().unwrap_or(x));
        if parent.is_none_or(|want| last == Some(want)) {
            out.push(Def { path, line: line as usize, end: end.max(line) as usize });
        }
    }
    Ok(out)
}

fn short(sha: &str) -> &str {
    &sha[..sha.len().min(7)]
}

fn judge_path(p: &Project, g: &mut Git, text: &str, base: Option<&str>) -> (State, String) {
    let part = docref::path_part(text);
    let line: Option<usize> = text[part.len()..].strip_prefix(':').and_then(|n| n.parse().ok());
    let rel = part.trim_start_matches("./");
    if rel.starts_with('/') || rel.split('/').any(|s| s == "..") {
        return (State::Unknown, "outside the project".into());
    }
    let abs = p.root.join(rel);
    if !abs.exists() {
        if let Some(b) = base.filter(|b| g.exists(b, rel)) {
            return match g.renamed(b, rel) {
                Some(new) => (State::Stale, format!("moved to {new} since {}", short(b))),
                None => (State::Stale, format!("deleted since {}", short(b))),
            };
        }
        return (
            State::Unknown,
            base.map_or("no such file; the note line is not committed".into(), |b| format!("no such file, nor in git at {}", short(b))),
        );
    }
    let Some(l) = line else { return (State::Fresh, "exists".into()) };
    let Some(body) = crate::guard::read_text(&abs, rel, 16 << 20, false) else {
        return (State::Unknown, "unreadable".into());
    };
    let n = body.lines().count();
    if l == 0 || l > n {
        return match base.and_then(|b| g.lines_at(b, rel).filter(|&m| (1..=m).contains(&l)).map(|_| b)) {
            Some(b) => (State::Stale, format!("line {l} is past the end ({n} lines; it was in range at {})", short(b))),
            None => (State::Unknown, format!("line {l} is past the end ({n} lines), and was not in range at the note line's commit")),
        };
    }
    let Some(b) = base else {
        return (State::Unknown, "line in range; the note line is not committed, so its content is unchecked".into());
    };
    if !g.exists(b, rel) {
        return (State::Unknown, format!("{rel} is not in git at {}", short(b)));
    }
    let mut off: isize = 0;
    for &(os, oc, _, nc) in g.hunks(b, rel) {
        if oc > 0 && (os..os + oc).contains(&l) {
            return (State::Stale, format!("line {l} changed since {}", short(b)));
        }
        if (oc > 0 && os + oc <= l) || (oc == 0 && os < l) {
            off += nc as isize - oc as isize;
        }
    }
    if off != 0 {
        return (State::Stale, format!("moved to {rel}:{} since {}", l as isize + off, short(b)));
    }
    (State::Fresh, format!("unchanged since {}", short(b)))
}

fn judge_symbol(c: &Connection, p: &Project, g: &mut Git, text: &str, base: Option<&str>) -> Result<Option<(State, String)>> {
    let s = text.strip_suffix("()").unwrap_or(text);
    let segs: Vec<&str> = s.split("::").flat_map(|x| x.split('.')).collect();
    let Some(&name) = segs.last() else { return Ok(None) };
    let parent = (segs.len() > 1).then(|| segs[segs.len() - 2]);
    if !docref::strong(text) {
        return Ok(None);
    }
    let all = defs(c, p.id, name, parent)?;
    if !all.is_empty() && all.iter().all(|d| crate::search::is_test_path(&d.path)) {
        return Ok(Some((State::Unknown, format!("only test code defines it ({}:{})", all[0].path, all[0].line))));
    }
    let unknown = |why: String| -> Result<Option<(State, String)>> { Ok(Some((State::Unknown, why))) };
    let Some(b) = base else {
        return unknown(match all.first() {
            Some(d) => format!("{}:{}; the note line has no commit to compare with", d.path, d.line),
            None => "not found; the note line has no commit to compare with".into(),
        });
    };
    if crate::db::reindex_pending(c, p.id) {
        return unknown("the code index is waiting for a refresh".into());
    }
    let then = g.defined_at(b, name, parent);
    let now: BTreeSet<String> = all.iter().map(|d| d.path.clone()).collect();
    if let Some(f) =
        now.iter().chain(then.iter().flatten()).find(|f| p.root.join(f).exists() && !crate::toolhook::fresh(c, p.id, f, &p.root.join(f)))
    {
        return unknown(format!("{f} changed since it was indexed"));
    }
    let Some(then) = then else { return unknown(format!("cannot list its definitions at {}", short(b))) };
    if all.is_empty() {
        if parent.is_some() && !defs(c, p.id, name, None)?.is_empty() {
            return unknown(format!("no {s}, but {name} is defined elsewhere"));
        }
        let Some(was) = then.first() else { return unknown(format!("no project definition now or at {}", short(b))) };
        if g.word(None, name) {
            return unknown(format!("defined in {was} at {}; used but not defined now", short(b)));
        }
        return Ok(Some((State::Stale, format!("gone: defined in {was} at {}, neither defined nor used now", short(b)))));
    }
    if then != now {
        let list =
            |s: &BTreeSet<String>| if s.is_empty() { "no file".to_string() } else { s.iter().cloned().collect::<Vec<_>>().join(", ") };
        return unknown(format!("defined in {} now but in {} at {}", list(&now), list(&then), short(b)));
    }
    let found: Vec<&Def> = all.iter().filter(|d| !crate::search::is_test_path(&d.path)).collect();
    let at = format!("{}:{}", found[0].path, found[0].line);
    let touched = found
        .iter()
        .filter(|d| {
            g.hunks(b, &d.path)
                .iter()
                .any(|&(_, _, ns, nc)| if nc == 0 { d.line <= ns && ns < d.end } else { ns <= d.end && ns + nc > d.line })
        })
        .count();
    Ok(Some(match (touched, found.len()) {
        (0, _) => (State::Fresh, format!("{at}, unchanged since {}", short(b))),
        (1, 1) => (State::Stale, format!("{at} changed since {}", short(b))),
        (_, k) => (State::Unknown, format!("{k} definitions, {touched} changed since {}", short(b))),
    }))
}

fn read_note(p: &Project, rel: &str) -> Result<String> {
    crate::guard::read_text(&p.root.join(rel), rel, 4 << 20, false).ok_or_else(|| anyhow::anyhow!("cannot read {rel}"))
}

fn judge_all(c: &Connection, p: &Project, g: &mut Git, rel: &str, text: &str, range: (usize, usize)) -> Result<Vec<Anchor>> {
    let blame = g.blame(rel);
    let spans: Vec<Cite> = docref::spans(text, |s| is_handle(s) || docref::is_path(s) || docref::is_ident(s));
    let mut out: Vec<Anchor> = vec![];
    for sp in spans.into_iter().filter(|s| (range.0..=range.1).contains(&s.line)) {
        if out.iter().any(|a| a.line == sp.line && a.text == sp.text) {
            continue;
        }
        let base = blame.get(&sp.line).map(String::as_str);
        let judged = if is_handle(&sp.text) {
            Some((State::Unknown, "a handle is a node id that changes on reindex; anchor by name or path:line".into()))
        } else if docref::is_path(&sp.text) {
            Some(judge_path(p, g, &sp.text, base))
        } else {
            judge_symbol(c, p, g, &sp.text, base)?
        };
        if let Some((state, detail)) = judged {
            out.push(Anchor { line: sp.line, text: sp.text, state, detail });
        }
    }
    Ok(out)
}

/// The anchors of note `rel`, in order, each fresh, stale or unknown.
pub fn anchors(c: &Connection, p: &Project, rel: &str) -> Result<Vec<Anchor>> {
    judge_all(c, p, &mut Git::new(&p.root), rel, &read_note(p, rel)?, (1, usize::MAX))
}

fn anchor_row(rel: &str, a: &Anchor) -> String {
    format!("  {:<7} {rel}:{} `{}` {}", a.state.label(), a.line, a.text, a.detail)
}

fn counts(a: &[Anchor]) -> String {
    let n = |s: State| a.iter().filter(|x| x.state == s).count();
    format!("{} anchors ({} fresh, {} stale, {} unknown)", a.len(), n(State::Fresh), n(State::Stale), n(State::Unknown))
}

fn context_lines(c: &Connection, p: &Project, notes: &Notes, n: usize, s: Option<usize>) -> Result<Vec<String>> {
    let note = &notes.list[n];
    let (a, b) = notes.scope(n, s);
    let text = read_note(p, &note.path)?;
    let outgoing: Vec<String> = links(&text)
        .into_iter()
        .filter(|l| (a..=b).contains(&l.line))
        .map(|l| format!("  {}:{} {} {}", note.path, l.line, l.raw, notes.describe(n, &l, &notes.resolve(Some(n), &l))))
        .collect();
    let back = notes.backlinks(n, s);
    let anchors = judge_all(c, p, &mut Git::new(&p.root), &note.path, &text, (a, b))?;
    let sec = s.map(|s| format!(" § {}", note.heads[s].title)).unwrap_or_default();
    let unresolved = outgoing.iter().filter(|l| l.contains(" unresolved: ") || l.contains(" ambiguous: ")).count();
    let mut out = vec![format!(
        "note {} \"{}\"{sec}: {} links ({unresolved} unresolved), {} backlinks, {}",
        note.path,
        note.title,
        outgoing.len(),
        back.len(),
        counts(&anchors)
    )];
    for (head, rows) in [("links", outgoing), ("backlinks", back)] {
        if !rows.is_empty() {
            out.push(head.into());
            out.extend(rows);
        }
    }
    if !anchors.is_empty() {
        out.push("anchors".into());
        out.extend(anchors.iter().map(|x| anchor_row(&note.path, x)));
    }
    Ok(out)
}

fn locate(notes: &Notes, rel: &str, section: Option<&str>) -> Result<(usize, Option<usize>)> {
    let t = match section {
        Some(h) => format!("{rel}#{h}"),
        None => rel.to_string(),
    };
    match notes.target(&t) {
        Some(Ok(x)) => Ok(x),
        Some(Err(e)) => bail!("{}", e.trim_end()),
        None => bail!("{rel} is not a note (notes are Markdown files under {})", folders()),
    }
}

fn folders() -> String {
    dirs().iter().map(|d| if d.is_empty() { "the project".to_string() } else { format!("{d}/") }).collect::<Vec<_>>().join(", ")
}

/// A note's (or one section's) outgoing links, backlinks and anchor states.
pub fn context(c: &Connection, p: &Project, rel: &str, section: Option<&str>) -> Result<String> {
    let notes = Notes::load(c, p)?;
    let (n, s) = locate(&notes, rel, section)?;
    Ok(context_lines(c, p, &notes, n, s)?.join("\n") + "\n")
}

/// Every note: title, link counts and backlinks.
pub fn list(c: &Connection, p: &Project) -> Result<String> {
    let notes = Notes::load(c, p)?;
    if notes.list.is_empty() {
        return Ok(format!("no notes under {} (set [notes] dirs in config.toml)\n", folders()));
    }
    let mut back = vec![0usize; notes.list.len()];
    let mut out = String::new();
    let mut rows = vec![];
    for (m, note) in notes.list.iter().enumerate() {
        let mut unresolved = 0;
        for l in &note.links {
            match notes.resolve(Some(m), l).note() {
                Some(t) if !matches!(notes.resolve(Some(m), l), Res::NoHeading(_)) => back[t] += 1,
                _ => unresolved += 1,
            }
        }
        rows.push((note, unresolved));
    }
    for (i, (note, unresolved)) in rows.into_iter().enumerate() {
        let _ =
            writeln!(out, "{} \"{}\": {} links ({unresolved} unresolved), {} backlinks", note.path, note.title, note.links.len(), back[i]);
    }
    Ok(out)
}

/// Anchor states of every note (or one): a summary, then the stale and unknown rows.
pub fn check(c: &Connection, p: &Project, note: Option<&str>) -> Result<String> {
    let notes = Notes::load(c, p)?;
    let picked: Vec<usize> = match note {
        Some(rel) => vec![locate(&notes, rel, None)?.0],
        None => (0..notes.list.len()).collect(),
    };
    let mut all = vec![];
    let mut rows = vec![];
    let mut g = Git::new(&p.root);
    for n in picked {
        let rel = &notes.list[n].path;
        for a in judge_all(c, p, &mut g, rel, &read_note(p, rel)?, (1, usize::MAX))? {
            if a.state != State::Fresh {
                rows.push(anchor_row(rel, &a));
            }
            all.push(a);
        }
    }
    Ok(format!("{}: {}\n{}", folders(), counts(&all), rows.iter().map(|r| format!("{r}\n")).collect::<String>()))
}

/// fox_read on a note: `None` when `target` is not a note path or `[[link]]`. Modes: none, body
/// or section read the note or its section; context lists links, backlinks and anchors; outline
/// lists headings.
pub fn read(c: &Connection, p: &Project, target: &str, mode: &str, budget: usize, cursor: usize) -> Option<Result<String>> {
    let link = target.starts_with("[[") && target.ends_with("]]");
    let rel = target.split_once('#').map_or(target, |x| x.0).trim_start_matches("./");
    if !link && !is_note(rel) {
        return None;
    }
    let notes = match Notes::load(c, p) {
        Ok(n) => n,
        Err(e) => return Some(Err(e)),
    };
    let (n, s) = match notes.target(target)? {
        Ok(x) => x,
        Err(e) => return Some(Ok(e)),
    };
    Some(render(c, p, &notes, n, s, mode).map(|lines| crate::query::page(&lines, cursor, budget)))
}

/// fox_read on the note section that starts at `line` (a `d:` handle): `None` when `rel` is not
/// a note or no indexed heading starts there.
pub fn read_section(
    c: &Connection,
    p: &Project,
    rel: &str,
    line: usize,
    mode: &str,
    budget: usize,
    cursor: usize,
) -> Option<Result<String>> {
    if !is_note(rel) {
        return None;
    }
    let notes = match Notes::load(c, p) {
        Ok(n) => n,
        Err(e) => return Some(Err(e)),
    };
    let n = notes.index(rel)?;
    let s = notes.list[n].heads.iter().position(|h| h.line == line)?;
    Some(render(c, p, &notes, n, Some(s), mode).map(|lines| crate::query::page(&lines, cursor, budget)))
}

fn render(c: &Connection, p: &Project, notes: &Notes, n: usize, s: Option<usize>, mode: &str) -> Result<Vec<String>> {
    let note = &notes.list[n];
    match mode {
        "context" => context_lines(c, p, notes, n, s),
        "outline" => Ok(std::iter::once(format!("note {} \"{}\"", note.path, note.title))
            .chain(
                note.heads
                    .iter()
                    .map(|h| format!("  {}§ {} {}:{}", "  ".repeat((h.level as usize).saturating_sub(1)), h.title, note.path, h.line)),
            )
            .collect()),
        "" | "body" | "section" | "signature" => {
            let text = read_note(p, &note.path)?;
            let all: Vec<&str> = text.lines().collect();
            let (a, b) = notes.scope(n, s);
            let b = b.min(all.len()).max(a);
            let mut out = vec![format!("note {}:{a}-{b} of {} \"{}\"", note.path, all.len(), note.title)];
            out.extend(all.iter().enumerate().take(b).skip(a - 1).map(|(i, l)| format!("{}\t{}", i + 1, crate::query::clip(l, 240))));
            Ok(out)
        }
        m => bail!("unknown mode {m:?}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn slugs_and_handles() {
        assert_eq!(slug("Auth  Flow_v2"), "auth-flow-v2");
        assert!(is_handle("s:1a") && is_handle("d:ff") && !is_handle("s:xyz") && !is_handle("src/a.rs:12"));
        assert_eq!([norm_dir(".fox/notes/"), norm_dir("."), norm_dir("./notes")], [".fox/notes", "", "notes"]);
        assert_eq!(links("[[Ünï.md]] [[é]]").iter().map(|l| l.target.as_str()).collect::<Vec<_>>(), ["Ünï", "é"]);
    }
}
