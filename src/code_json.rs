use serde::Serialize;

#[derive(Serialize)]
pub(crate) struct Location {
    handle: Option<String>,
    name: String,
    path: Option<String>,
    line: i64,
}

impl Location {
    pub(crate) fn new(handle: Option<String>, name: String, path: Option<String>, line: i64) -> Self {
        Self { handle, name, path, line }
    }
}

#[derive(Serialize)]
pub(crate) struct Edge {
    #[serde(flatten)]
    location: Location,
    code: Option<String>,
    certainty: Certainty,
    /// A guess whose name has one definition in the project.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    only_definition: bool,
    resolver: &'static str,
    depth: usize,
}

#[derive(Serialize)]
#[serde(rename_all = "lowercase")]
enum Certainty {
    Certain,
    Guessed,
}

impl Edge {
    pub(crate) fn new(location: Location, code: Option<String>, guessed: bool, resolver: &'static str, depth: usize) -> Self {
        let certainty = if guessed { Certainty::Guessed } else { Certainty::Certain };
        Self { location, code, certainty, only_definition: false, resolver, depth }
    }

    pub(crate) fn only_definition(self, only_definition: bool) -> Self {
        Self { only_definition, ..self }
    }

    /// The edge's (path, line).
    pub(crate) fn site(&self) -> (Option<&str>, i64) {
        (self.location.path.as_deref(), self.location.line)
    }

    pub(crate) fn is_guessed(&self) -> bool {
        matches!(self.certainty, Certainty::Guessed)
    }
}

#[derive(Default, Serialize)]
pub(crate) struct Coverage {
    pub complete: bool,
    pub notes: Vec<String>,
}

#[derive(Default)]
pub(crate) struct Graph {
    pub matches: Vec<Location>,
    pub edges: Vec<Edge>,
    pub coverage: Coverage,
    pub stale: bool,
}

impl Graph {
    pub(crate) fn render(&self, target: &str, rel: &str, cursor: usize, budget: usize) -> serde_json::Result<String> {
        #[derive(Serialize)]
        struct Page<'a> {
            version: u8,
            target: &'a str,
            rel: &'a str,
            matches: &'a [Location],
            ambiguous: bool,
            edges: &'a [Edge],
            coverage: &'a Coverage,
            stale: bool,
            next_cursor: Option<usize>,
        }

        let start = cursor.min(self.edges.len());
        let mut end = start;
        let mut bytes = 0;
        let limit = budget.clamp(32, 4000) * 4;
        for edge in &self.edges[start..] {
            bytes += serde_json::to_vec(edge)?.len() + usize::from(end > start);
            if bytes > limit && end > start {
                break;
            }
            end += 1;
        }
        serde_json::to_string(&Page {
            version: 1,
            target,
            rel,
            matches: &self.matches,
            ambiguous: self.matches.len() > 1,
            edges: &self.edges[start..end],
            coverage: &self.coverage,
            stale: self.stale,
            next_cursor: (end < self.edges.len()).then_some(end),
        })
    }
}
