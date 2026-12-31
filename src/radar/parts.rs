//! The changed definitions between two versions of one file, for [`crate::review`].

use super::facts::{Class, DefAt, Facts};
use super::{Change, What, changed};
use std::ops::Range;
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Edit {
    Body,
    Signature,
    Added,
    Removed,
}

/// A definition in one version of a file.
#[derive(Debug, Clone)]
pub(crate) struct Side {
    pub span: Range<usize>,
    pub first: i64,
    pub last: i64,
}

#[derive(Debug, Clone)]
pub(crate) struct Definition {
    pub edit: Edit,
    pub name: String,
    pub qname: String,
    pub callable: bool,
    /// The line the index knows it by.
    pub line: i64,
    pub old: Option<Side>,
    pub new: Option<Side>,
}

pub(crate) struct File(Option<Arc<Facts>>);

/// A definition that is in the file, changed or not.
pub(crate) struct Here {
    pub qname: String,
    pub name: String,
    pub callable: bool,
    pub line: i64,
    pub side: Side,
}

fn side(def: &DefAt) -> Side {
    let line = |at: usize| def.facts.text.as_bytes()[..at].iter().filter(|b| **b == b'\n').count() as i64 + 1;
    let end = def.span.start + def.facts.text[def.span.clone()].trim_end().len();
    Side { span: def.span.clone(), first: line(def.span.start), last: line(end) }
}

impl File {
    pub(crate) fn read(path: &str, text: &str) -> File {
        File(crate::lang::for_path(path).and_then(|lang| Facts::read(lang, text.as_bytes())).map(Arc::new))
    }

    pub(crate) fn definitions(&self) -> Vec<Here> {
        let Some(facts) = &self.0 else { return Vec::new() };
        (0..facts.defs.len())
            .map(|i| DefAt { facts: facts.clone(), i })
            .map(|def| Here {
                qname: def.qname.clone(),
                name: def.name.clone(),
                callable: def.class == Class::Callable,
                line: def.line,
                side: side(&def),
            })
            .collect()
    }

    /// What changed from `self` to `new`. A definition inside an added or removed one is part of it.
    pub(crate) fn changes(&self, new: &File, path: &str) -> Vec<Definition> {
        let mut found: Vec<Change> = Vec::new();
        changed(path, self.0.as_ref(), new.0.as_ref(), &mut found, &mut 0);
        let mut out: Vec<Definition> = found
            .iter()
            .map(|c| Definition {
                edit: match c.what {
                    What::Added => Edit::Added,
                    What::Removed => Edit::Removed,
                    What::Signature => Edit::Signature,
                    _ => Edit::Body,
                },
                name: c.def().name.clone(),
                qname: c.def().qname.clone(),
                callable: c.def().class == Class::Callable,
                line: c.def().line,
                old: c.base.as_ref().map(side),
                new: c.side.as_ref().map(side),
            })
            .collect();
        let whole: Vec<(Edit, Range<usize>)> = out
            .iter()
            .filter_map(|d| match d.edit {
                Edit::Added => Some((d.edit, d.new.as_ref()?.span.clone())),
                Edit::Removed => Some((d.edit, d.old.as_ref()?.span.clone())),
                _ => None,
            })
            .collect();
        out.retain(|d| {
            let span = match d.edit {
                Edit::Added => d.new.as_ref(),
                Edit::Removed => d.old.as_ref(),
                _ => None,
            };
            span.is_none_or(|s| {
                !whole.iter().any(|(edit, outer)| {
                    *edit == d.edit && outer.start <= s.span.start && s.span.end <= outer.end && outer.len() > s.span.len()
                })
            })
        });
        out
    }
}
