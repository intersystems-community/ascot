//! `--diagnostics` and `create_workspace`'s `diagnostics`: which codes are reported, and at what
//! severity; and the `@ascot: …` comment lines that say the same for single lines or, as
//! `@ascot for doc: …`, for their document.

use std::collections::HashMap;
use std::str::FromStr;

use tygr::{Grammar, Parse, Print, StringEq, StringOf1, Suffix, char_class};
use tygr_objectscript::cos::{self, VecSep};

use crate::bindings::{Diagnostic, DiagnosticSeverity, Range};
use crate::check::TypeErrorKind;

/// The `VERB:TARGETS` values, applied in order; each later one overrides the earlier.
#[derive(Clone, Default, PartialEq)]
pub struct Filter(pub Vec<Batch>);

impl FromStr for Filter {
    type Err = String;

    /// Batches separated by whitespace; none at all is every code at its own severity.
    fn from_str(text: &str) -> Result<Self, String> {
        text.split_whitespace()
            .map(str::parse)
            .collect::<Result<_, _>>()
            .map(Filter)
    }
}

#[derive(Clone, PartialEq, Grammar)]
pub struct Batch {
    verb: Suffix<Verb, StringEq!(":")>,
    targets: VecSep<Target, StringEq!(",")>,
}

#[derive(Clone, PartialEq, Grammar)]
pub enum Verb {
    Off(StringEq!("off")),
    /// At the code's own severity.
    On(StringEq!("on")),
    At(Severity),
}

#[derive(Clone, PartialEq, Grammar)]
pub enum Severity {
    Error(StringEq!("error")),
    Warning(StringEq!("warning")),
    Information(StringEq!("information")),
    Hint(StringEq!("hint")),
}

/// A code, or every code currently reported at a severity, or every code.
#[derive(Clone, PartialEq, Grammar)]
pub enum Target {
    All(StringEq!("all")),
    Severity(Severity),
    Code(Code),
}

#[derive(Clone, PartialEq, Grammar)]
pub struct Code(StringOf1<CodeChar>);

char_class!(pub CodeChar, "letters or digits", |c| c.is_ascii_alphanumeric());

/// The syntax of a value, for help and error messages.
pub fn bnf() -> String {
    Batch::bnf_rules()
        .iter()
        .map(|rule| format!("{rule}\n"))
        .collect()
}

impl Filter {
    /// What a comment line states when all of it is `@ascot: VERB:TARGETS …`, and whether for the
    /// whole document, as `@ascot for doc: …` does; an invalid value or scope states nothing.
    pub fn directive(comment: &str) -> Option<(bool, Self)> {
        let (scope, values) = comment.trim().strip_prefix("@ascot")?.split_once(':')?;
        let blank = scope.starts_with(char::is_whitespace);
        let for_doc = match scope.split_whitespace().collect::<Vec<_>>()[..] {
            [] if scope.is_empty() => false,
            ["for", "doc"] if blank && !scope.ends_with(char::is_whitespace) => true,
            _ => return None,
        };
        Some((for_doc, values.parse().ok()?))
    }

    /// `diagnostic` arrives at its code's own severity; what `@ascot` directives say for its
    /// document and then for its line comes after this filter's values.
    pub fn apply(&self, lines: &LineFilters, mut diagnostic: Diagnostic) -> Option<Diagnostic> {
        let own = diagnostic.severity;
        let line = lines.lines.get(&diagnostic.range.start.line).into_iter();
        let stated = lines.doc.0.iter().chain(line.flat_map(|filter| &filter.0));
        let mut on = true;
        for batch in self.0.iter().chain(stated) {
            if !batch.names(&diagnostic) {
                continue;
            }
            match &*batch.verb {
                Verb::Off(_) => on = false,
                Verb::On(_) => (on, diagnostic.severity) = (true, own),
                Verb::At(severity) => (on, diagnostic.severity) = (true, severity.into()),
            }
        }
        on.then_some(diagnostic)
    }
}

/// The filters `@ascot` directives state for the document and for the lines they govern, by line,
/// and the spans of text of each `for doc` line and from each run of line directives to the end
/// of what it governs.
#[derive(Clone, Default)]
pub struct LineFilters {
    doc: Filter,
    lines: HashMap<u32, Filter>,
    groups: Vec<std::ops::Range<usize>>,
}

impl LineFilters {
    /// What the directives among `comments`, spans of `text`, state: each a comment or a `///`
    /// description line alone on its line, for the next line that holds more than comments and
    /// the lines `continued` joins to it, where a command or a declaration that starts there
    /// goes on; or, when it says `for doc`, for all of `text`.
    pub fn new(text: &str, comments: &[std::ops::Range<usize>], continued: &[Range]) -> Self {
        let starts: Vec<usize> = (std::iter::once(0))
            .chain(text.match_indices('\n').map(|(at, _)| at + 1))
            .collect();
        let line_of = |at: usize| starts.partition_point(|start| *start <= at) - 1;
        let end_of = |line: usize| starts.get(line + 1).map_or(text.len(), |next| next - 1);
        let mut directives: HashMap<usize, Filter> = HashMap::new();
        let mut doc = std::collections::BTreeMap::new();
        let mut joined: HashMap<usize, usize> = HashMap::new();
        let mut join = |first: usize, last: usize| {
            let reach = joined.entry(first).or_insert(last);
            *reach = last.max(*reach);
        };
        for range in continued {
            join(range.start.line as usize, range.end.line as usize);
        }
        let mut code = text.as_bytes().to_vec();
        let mut groups = vec![];
        for comment in comments {
            let Some(written) = text.get(comment.clone()) else {
                continue;
            };
            let (line, last) = (line_of(comment.start), line_of(comment.end));
            code[comment.clone()].fill(b' ');
            let alone = last == line
                && text[starts[line]..comment.start].trim().is_empty()
                && text[comment.end..end_of(line)].trim().is_empty();
            let described = |written: &str| written.strip_prefix("///").map(str::to_string);
            let stated = ((alone && written.contains("@ascot")).then_some(written))
                .and_then(|written| described(written).or_else(|| cos::comment_text(written)))
                .and_then(|stated| Filter::directive(&stated));
            match stated {
                Some((true, filter)) => {
                    doc.insert(line, filter.0);
                    groups.push(starts[line]..end_of(line));
                }
                Some((false, filter)) => drop(directives.insert(line, filter)),
                None => {}
            }
        }
        let mut lines: HashMap<u32, Filter> = HashMap::new();
        let mut pending = Filter::default();
        let mut first = 0;
        for line in 0..starts.len() {
            if let Some(filter) = directives.remove(&line) {
                if pending.0.is_empty() {
                    first = starts[line];
                }
                pending.0.extend(filter.0);
            } else if !pending.0.is_empty()
                && !code[starts[line]..end_of(line)].trim_ascii().is_empty()
            {
                let mut last = line;
                let mut at = line;
                while at <= last {
                    last = last.max(joined.get(&at).copied().unwrap_or(at));
                    at += 1;
                }
                for governed in line..=last {
                    let filter = lines.entry(governed as u32).or_default();
                    filter.0.extend(pending.0.clone());
                }
                groups.push(first..end_of(last));
                pending = Filter::default();
            }
        }
        let doc = Filter(doc.into_values().flatten().collect());
        Self { doc, lines, groups }
    }

    /// Whether one of `edits` changes a line break of `text` between a directive and the end of
    /// what it governs, or at a `for doc` line: it would part the two, bring other code under the
    /// directive, or put code beside it.
    pub(crate) fn parts(&self, text: &str, edits: &[crate::format::Edit]) -> bool {
        edits.iter().any(|edit| {
            let touched =
                |group: &std::ops::Range<usize>| group.start <= edit.end && edit.start <= group.end;
            (text[edit.start..edit.end].contains('\n') || edit.text.contains('\n'))
                && self.groups.iter().any(touched)
        })
    }
}

impl From<&Severity> for DiagnosticSeverity {
    fn from(severity: &Severity) -> Self {
        match severity {
            Severity::Error(_) => Self::Error,
            Severity::Warning(_) => Self::Warning,
            Severity::Information(_) => Self::Information,
            Severity::Hint(_) => Self::Hint,
        }
    }
}

impl Batch {
    fn names(&self, diagnostic: &Diagnostic) -> bool {
        self.targets.items.iter().any(|target| match target {
            Target::All(_) => true,
            Target::Severity(severity) => diagnostic.severity == severity.into(),
            Target::Code(known) => known.print() == diagnostic.code,
        })
    }
}

impl FromStr for Batch {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        let batch = Self::parse(text).map_err(|_| format!("{text:?} is not\n{}", bnf()))?;
        for target in &batch.targets.items {
            if let Target::Code(code) = target
                && !TypeErrorKind::CODES.contains(&code.print().as_str())
            {
                return Err(format!("{} is not a diagnostic code", code.print()));
            }
        }
        Ok(batch)
    }
}
