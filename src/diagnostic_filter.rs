//! `--diagnostics` and `create_workspace`'s `diagnostics`: which codes are reported, and at what
//! severity; and the `@ascot: …` comment lines that say the same for single statements.

use std::collections::HashMap;
use std::ops::RangeInclusive;
use std::str::FromStr;

use tygr::{Grammar, Parse, Print, StringEq, StringOf1, Suffix, char_class};
use tygr_objectscript::cos::VecSep;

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
    /// What a comment line states when all of it is `@ascot: VERB:TARGETS …`; an invalid value
    /// states nothing.
    pub fn directive(comment: &str) -> Option<Self> {
        comment.trim().strip_prefix("@ascot:")?.parse().ok()
    }

    /// `diagnostic` arrives at its code's own severity; what `@ascot:` directives say for its line
    /// comes after this filter's values.
    pub fn apply(&self, lines: &LineFilters, mut diagnostic: Diagnostic) -> Option<Diagnostic> {
        let own = diagnostic.severity;
        let line = lines.0.get(&diagnostic.range.start.line).into_iter();
        let mut on = true;
        for batch in self.0.iter().chain(line.flat_map(|(_, filter)| &filter.0)) {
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

/// The filters `@ascot:` directives state for the lines of the statements they govern, by line,
/// each with the lines of the innermost statement over it that a directive line can be put above.
#[derive(Clone, Default)]
pub struct LineFilters(HashMap<u32, (Option<RangeInclusive<u32>>, Filter)>);

impl LineFilters {
    /// The lines of the innermost statement over `line` that an `@ascot:` line above its first
    /// line governs.
    pub fn statement(&self, line: u32) -> Option<RangeInclusive<u32>> {
        self.0.get(&line)?.0.clone()
    }
}

impl FromIterator<(Range, Filter)> for LineFilters {
    /// A line under several ranges gets their filters in order; a range with no filter is a
    /// statement that a directive line can be put above.
    fn from_iter<I: IntoIterator<Item = (Range, Filter)>>(ranges: I) -> Self {
        let mut lines: HashMap<u32, (Option<RangeInclusive<u32>>, Filter)> = HashMap::new();
        for (range, filter) in ranges {
            let statement = range.start.line..=range.end.line;
            for line in statement.clone() {
                let (innermost, stated) = lines.entry(line).or_default();
                let inner = |outer: &RangeInclusive<u32>| outer.start() <= statement.start();
                if filter.0.is_empty() && innermost.as_ref().is_none_or(inner) {
                    *innermost = Some(statement.clone());
                }
                stated.0.extend(filter.0.clone());
            }
        }
        Self(lines)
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
