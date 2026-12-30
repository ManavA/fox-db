//! `rel=path`: how one function reaches another, or how execution gets to it from an entry
//! point, as one chain with the source line of each call. The cheapest chain wins: few steps, and
//! rather a longer one that is certain than a short one through guesses.

use super::*;
use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::time::{Duration, Instant};

#[derive(Clone)]
enum How {
    /// A call at a line of the file, with the row's ambiguity and its evidence.
    Call { at: (String, i64), pid: i64, recv: bool, via: Option<String>, rtype: Option<String>, amb: i64 },
    /// The function is handed over at a line, for something else to call.
    Value { at: (String, i64) },
    /// A call of the first may run the second, which implements or overrides it.
    Dispatch { guessed: bool },
}

impl How {
    fn cost(&self) -> u32 {
        match self {
            How::Call { amb: ..=0, .. } => 10,
            How::Call { amb: 1, .. } => 12,
            How::Dispatch { guessed: false } => 15,
            How::Value { .. } => 25,
            How::Call { .. } | How::Dispatch { .. } => 30,
        }
    }
}

/// Definitions read in one direction, and the time for them, before a search gives up.
const MAX_READ: usize = 20_000;
const MAX_TIME: Duration = Duration::from_millis(1500);
/// Other entry points named after the chain.
const OTHER_ENTRIES: usize = 4;

struct Found {
    /// The end that was reached, then the ends that would have been next.
    ends: Vec<i64>,
    /// How each definition was reached: from which one, and by what.
    from: HashMap<i64, (i64, How)>,
    read: usize,
    gave_up: bool,
}

struct Walk<'a> {
    c: &'a Connection,
    p: &'a Project,
    tests: bool,
    callable: HashMap<i64, Option<TSym>>,
}

impl Walk<'_> {
    fn sym(&mut self, id: i64) -> Option<TSym> {
        self.callable.entry(id).or_insert_with(|| by_id(self.c, id)).clone()
    }

    /// What `id` calls (`down`), or what calls it, and whether a file calls it outside any function.
    fn next(&mut self, id: i64, down: bool) -> Result<(Vec<(i64, How)>, bool)> {
        let (near, far) = if down { ("src", "dst") } else { ("dst", "src") };
        let mut q = self.c.prepare_cached(&format!(
            "SELECT {far}, path, line, kind, amb, recv, via, rtype, project_id FROM ts_ref
             WHERE {near} = ?1 AND {near} != 0 AND dst != 0 AND kind IN ('call', 'ref') AND amb <= {WEAK_GUESS} ORDER BY path, line"
        ))?;
        let rows: Vec<(i64, How)> = q
            .query_map([id], |r| {
                let at = (r.get::<_, String>(1)?, r.get::<_, i64>(2)?);
                let how = if r.get::<_, String>(3)? == "call" {
                    How::Call { at, amb: r.get(4)?, recv: r.get(5)?, via: r.get(6)?, rtype: r.get(7)?, pid: r.get(8)? }
                } else {
                    How::Value { at }
                };
                Ok((r.get(0)?, how))
            })?
            .collect::<rusqlite::Result<_>>()?;
        let mut out = vec![];
        let mut top_level = false;
        for (other, how) in rows {
            if let How::Call { at, .. } | How::Value { at } = &how
                && !self.tests
                && is_test(&at.0)
            {
                continue;
            }
            if other == 0 {
                top_level = true;
                continue;
            }
            let used = if down { other } else { id };
            if self.sym(other).is_some() && self.sym(used).is_some_and(|s| is_callable_kind(&s.kind) || matches!(how, How::Call { .. })) {
                out.push((other, how));
            }
        }
        if let Some(sym) = self.sym(id).filter(|s| is_callable_kind(&s.kind)) {
            let d = dispatch(self.c, self.p, &sym)?;
            for other in if down { d.down } else { d.up } {
                let how = How::Dispatch { guessed: d.guessed.contains(&other.id) };
                self.callable.insert(other.id, Some(other.clone()));
                if self.tests || !is_test(&other.path) {
                    out.push((other.id, how));
                }
            }
        }
        Ok((out, top_level))
    }

    /// The cheapest chain from `starts` to one of `goals`, or without goals to what nothing calls.
    fn search(&mut self, starts: &[i64], goals: Option<&HashSet<i64>>, down: bool) -> Result<Found> {
        let began = Instant::now();
        let mut found = Found { ends: vec![], from: HashMap::new(), read: 0, gave_up: false };
        let mut best: HashMap<i64, u32> = starts.iter().map(|id| (*id, 0)).collect();
        let mut queue: BinaryHeap<_> = starts.iter().map(|id| Reverse((0, *id))).collect();
        while let Some(Reverse((cost, id))) = queue.pop() {
            if best[&id] < cost {
                continue;
            }
            if goals.is_some_and(|goals| goals.contains(&id)) {
                found.ends.push(id);
                break;
            }
            if found.read >= MAX_READ || began.elapsed() > MAX_TIME {
                found.gave_up = true;
                break;
            }
            found.read += 1;
            let (next, top_level) = self.next(id, down)?;
            if goals.is_none() && (top_level || next.iter().all(|(other, _)| *other == id)) && (cost > 0 || top_level) {
                found.ends.push(id);
                if found.ends.len() > OTHER_ENTRIES {
                    break;
                }
                continue;
            }
            for (other, how) in next {
                let sum = cost + how.cost();
                if best.get(&other).is_none_or(|known| sum < *known) {
                    best.insert(other, sum);
                    found.from.insert(other, (id, how));
                    queue.push(Reverse((sum, other)));
                }
            }
        }
        Ok(found)
    }
}

/// The chain that ends at `end`, in the order of execution, each with how the one before reaches it.
fn chain(found: &Found, end: i64, down: bool) -> Vec<(i64, Option<How>)> {
    let mut out = vec![];
    let mut at = end;
    while let Some((before, how)) = found.from.get(&at) {
        out.push(if down { (at, Some(how.clone())) } else { (*before, Some(how.clone())) });
        at = *before;
    }
    if down {
        out.push((at, None));
        out.reverse();
    } else {
        out.insert(0, (end, None));
    }
    out
}

fn render(walk: &mut Walk, steps: &[(i64, Option<How>)], title: &str) -> Vec<String> {
    let mut proofs = CallProofFreshness::new(walk.c, &walk.p.root);
    let mut src = SrcLines::new(&walk.p.root, true);
    let mut lines = vec![];
    let (mut only, mut guessed, mut certain) = (0, 0, 0);
    for (i, (id, how)) in steps.iter().enumerate() {
        let Some(sym) = walk.sym(*id) else { continue };
        let mut mark = String::new();
        match how {
            None => {}
            Some(How::Dispatch { guessed: guess }) => {
                mark = if *guess { "  may run here (guess)" } else { "  may run here: it implements or overrides the one above" }.into();
                guessed += usize::from(*guess);
            }
            Some(How::Value { at: (path, line) }) => {
                mark = "  passed as a value there, called elsewhere".into();
                let code = src.line(path, *line, &sym.name);
                lines.push(with_code(&format!("  {path}:{line}"), code.as_deref()));
            }
            Some(How::Call { at: (path, line), pid, recv, via, rtype, amb: indexed }) => {
                let amb = proofs.ambiguity(path, *pid, *id, via.as_deref(), rtype.as_deref(), *indexed);
                let call = crate::onlydef::Call {
                    path,
                    src: steps[i - 1].0,
                    dst: *id,
                    indexed: *indexed,
                    recv: *recv,
                    via: via.as_deref(),
                    rtype: rtype.as_deref(),
                };
                let evidence =
                    EdgeEvidence::new(amb, false, proofs.file_stale(*pid, path)).or_only(proofs.only_definition(*pid, &call, amb));
                match evidence.guess {
                    None => certain += 1,
                    Some(Guess::Only) => only += 1,
                    Some(_) => guessed += 1,
                }
                mark = evidence.mark(None);
                let code = src.line(path, *line, &sym.name);
                lines.push(with_code(&format!("  {path}:{line}"), code.as_deref()));
            }
        }
        lines.push(format!("{}{mark}", sym.row()));
    }
    let of = |n: usize, what: &str| if n > 0 { format!(", {n} {what}") } else { String::new() };
    let steps = steps.len() - 1;
    let head = format!(
        "{title}: {steps} step{}{}{}{}",
        if steps == 1 { "" } else { "s" },
        of(certain, "certain"),
        of(only, "by only definition"),
        of(guessed, "guessed")
    );
    lines.insert(0, head);
    lines
}

/// The chain of calls from `from` to `to`, or without `to` from an entry point to `from`.
pub(crate) fn run(c: &Connection, p: &Project, from: &str, to: Option<&str>, budget: usize) -> Result<String> {
    let mut ends = vec![];
    for name in std::iter::once(from).chain(to) {
        let mut found = resolve(c, p.id, name)?;
        found.retain(|s| s.kind != crate::tsindex::FIELD);
        if let Some(first) = found.first().map(|s| s.name.clone()) {
            found.retain(|s| s.name == first);
        } else {
            return Ok(format!("no function matches {name:?} (try fox_find q={name} kind=symbol)\n"));
        }
        ends.push(found);
    }
    let ids = |v: &[TSym]| v.iter().map(|s| s.id).collect::<Vec<_>>();
    let tests = ends.iter().any(|v| v.iter().all(|s| is_test(&s.path)));
    let mut walk = Walk { c, p, tests, callable: HashMap::new() };
    let name = |v: &[TSym]| v[0].qname();
    let missing = "Calls that the index cannot resolve are not followed.";
    let Some(goal) = ends.get(1) else {
        // One definition: a chain to another of the same name would answer something else.
        let target = &ends[0][..1];
        let found = walk.search(&ids(target), None, false)?;
        let Some(&entry) = found.ends.first() else {
            let why = if found.gave_up { "the search stopped at its limit" } else { "nothing in the index calls it" };
            return Ok(format!("no entry point found for {}: {why}. {missing}\n", target[0].row()));
        };
        let mut lines = render(&mut walk, &chain(&found, entry, false), &format!("path to {} from an entry point", name(target)));
        let others: Vec<String> = found.ends[1..].iter().filter_map(|id| walk.sym(*id)).map(|s| format!("  {}", s.row())).collect();
        if !others.is_empty() {
            lines.push("other entry points (rel=path target=<handle> to=<this one>):".into());
            lines.extend(others);
        }
        return Ok(page(&lines, 0, budget));
    };
    let mut gave_up = false;
    for (a, b, lead) in [(&ends[0], goal, ""), (goal, &ends[0], "no path the way asked; the other way: ")] {
        let title = format!("{lead}path from {} to {}", name(a), name(b));
        for down in [true, false] {
            let (starts, goals) = if down { (a, b) } else { (b, a) };
            let found = walk.search(&ids(starts), Some(&ids(goals).into_iter().collect()), down)?;
            if let Some(&end) = found.ends.first() {
                return Ok(page(&render(&mut walk, &chain(&found, end, down), &title), 0, budget));
            }
            // A search that read everything has the answer for both directions.
            if !found.gave_up {
                break;
            }
            gave_up = true;
        }
    }
    let why = if gave_up { "found before the search stopped at its limit" } else { "in the index" };
    Ok(format!("no path between {} and {} {why}. {missing}\n", ends[0][0].row(), goal[0].row()))
}
