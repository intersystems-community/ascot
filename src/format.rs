//! The shape pass: one walk over a document's command lines as IRIS compiles them, their macros
//! expanded, shared by the style checker and the formatter, apart from the type check. Each
//! finding is a style rule a spot of the document's own text breaks and, when one edit satisfies
//! the rule, that edit. The checker reports every finding (the `S` codes); the
//! formatter applies the edits. One that adds or removes a line is made only where no
//! `Label+offset` reaches or crosses the line: in a method that is a procedure block, unless a
//! method that is none follows it in the class, and in a routine's procedure block that no label
//! of the old kind, no command line and no comment line outside a procedure follows. Function
//! keywords and the commas of a list are the type check's to find, since only it walks
//! expressions: it files them with the pass's.

use std::{cmp::Reverse, collections::BTreeSet, ops::Deref};

use tygr::{Grammar, OLC, Parse, Ranged};
use tygr_objectscript::cos::{
    self, AllowIndirection, ArgumentPostCondition, AtomicExpr, Block, Command, CommandLike,
    Conjunct, CurryBlock, EntryRefAndArgs, GapUnit, GenericExpr, InfixOperation, Keyword,
    KeywordUse, KwReturn, LegacyEntryRef, MthArg, Operator, OpsExpr, ProcedureBody, RoutineMain,
    Spelled,
};

use crate::{
    bindings::{AndOperator, Diagnostic, Position, TextEdit},
    check::{Break, TypeErrorKind, keyword_style},
    details::Positions,
    macro_expand::SourceMap,
    style::Styles,
};

pub(crate) type Span = std::ops::Range<usize>;

/// A style rule broken at `range`, with the edits that together satisfy it: none without a fix.
pub(crate) struct Finding {
    pub kind: TypeErrorKind,
    pub range: Span,
    pub edits: Vec<Edit>,
}

/// `text` in place of the source from `start` to `end`, byte offsets.
#[derive(Clone)]
pub(crate) struct Edit {
    pub start: usize,
    pub end: usize,
    pub text: String,
}

impl Finding {
    // The finding shown at `at`, where `spot`, the text a fix would replace, is the document's
    // own; `fix` is the text to put there, when one edit satisfies the rule. Both are ranges of
    // the text `map` expanded, behind which nothing is known from `map.uncertain` on.
    pub(crate) fn of(
        map: Option<&SourceMap>,
        kind: TypeErrorKind,
        at: Span,
        spot: Span,
        fix: Option<String>,
    ) -> Option<Finding> {
        let (range, spot) = match map {
            Some(map) if map.uncertain.is_some_and(|from| from <= at.start) => return None,
            Some(map) => (map.map_range(at)?.0, map.editable(spot)?),
            None => (at, spot),
        };
        let (start, end) = (spot.start, spot.end);
        let edits = fix.map(|text| Edit { start, end, text });
        let edits = edits.into_iter().collect();
        Some(Finding { kind, range, edits })
    }

    pub(crate) fn diagnostic(self, olc: &OLC) -> Diagnostic {
        let range = olc.span(self.range.start, self.range.end);
        self.kind.at(range).into()
    }

    // A method's finding, counted from the method's start, `by` into its class.
    pub(crate) fn shifted(mut self, by: usize) -> Self {
        self.range = self.range.start + by..self.range.end + by;
        for edit in &mut self.edits {
            (edit.start, edit.end) = (edit.start + by, edit.end + by);
        }
        self
    }
}

impl Edit {
    pub(crate) fn text_edit(&self, olc: &OLC) -> TextEdit {
        TextEdit {
            range: olc.span(self.start, self.end),
            new_text: self.text.clone(),
        }
    }
}

/// The findings of a routine as `map` expanded it, where they are placed.
pub(crate) fn findings_rtn(rtn: &cos::Routine, map: &SourceMap, style: &Styles) -> Vec<Finding> {
    let mut pass = Pass::new(map, 0, style);
    pass.comments(pass.line(0).end, 1);
    pass.routine_main(&rtn.main, Ctx::new(false));
    let elements: Vec<_> = (rtn.subroutines.iter())
        .flat_map(|subs| subs.items.iter())
        .collect();
    // `Label+n` counts from a label outside a procedure to a line outside one, through the blocks
    // between (measured: behind `Plain` and `Proc() public { }`, `Do Plain+7` and `Do Proc+4` run
    // a line after the block, and an offset into the block is `<NOLINE>`).
    let pinned = |element: &&cos::RoutineElement| match element {
        cos::RoutineElement::Procedure(procedure) if map.uncertain.is_none() => {
            let mut trailers = procedure.trailer.iter();
            // A line of dots without a command is a line as well (measured).
            let kept = |l: &cos::CommandLine<_>| l.commands.is_some() || !l.periods.is_empty();
            trailers.any(|trailer| lines_of(&trailer.lines).any(kept))
                || pass.comment_follows(procedure.body.end)
        }
        _ => true,
    };
    let free = elements.iter().rposition(pinned).map_or(0, |last| last + 1);
    pass.elements(elements[..free].iter().copied(), Ctx::new(false));
    pass.elements(elements[free..].iter().copied(), Ctx::new(true));
    pass.findings
}

/// The findings of a method body as `map` expanded it, `base` into the expanded text; `block` is
/// whether a line may be added to it or removed.
pub(crate) fn findings_body(
    body: &ProcedureBody,
    block: bool,
    map: &SourceMap,
    base: usize,
    style: &Styles,
) -> Vec<Finding> {
    let mut pass = Pass::new(map, base, style);
    pass.comments(0, 1);
    pass.procedure_body(body, Ctx::new(block));
    pass.findings
}

/// The longest line IRIS takes in a class and in a routine, in UTF-16 units (measured: a method
/// line of 32,768 is refused with `<MAXSTRING>` when the class is saved, a routine line of 65,536
/// when it is compiled).
pub(crate) const CLASS_LINE: usize = 32_767;
pub(crate) const ROUTINE_LINE: usize = 65_535;

/// The diagnostic of every finding in `text`, which `olc` indexes, added to `diagnostics`, and
/// every fix: the findings with edits, each with its diagnostic, in the order of their first
/// edits, the one that replaces more first; two may overlap. The pass reads no line end behind a
/// method's last line or the text's: a line added there ends as that line does in `text`, or as
/// the lines of `text` do.
pub(crate) fn fixes(
    findings: Vec<Finding>,
    text: &str,
    olc: &OLC,
    diagnostics: &mut Vec<Diagnostic>,
) -> Vec<(Diagnostic, Vec<Edit>)> {
    let crlf = |at: usize| match text[at..].split_once('\n') {
        Some((line, _)) => line.ends_with('\r'),
        None => text.contains("\r\n"),
    };
    let mut fixes = vec![];
    for mut finding in findings {
        let mut edits = std::mem::take(&mut finding.edits);
        let diagnostic = finding.diagnostic(olc);
        for edit in &mut edits {
            if edit.text.contains('\n') && !edit.text.contains('\r') && crlf(edit.start) {
                edit.text = edit.text.replace('\n', "\r\n");
            }
        }
        if !edits.is_empty() {
            fixes.push((diagnostic.clone(), edits));
        }
        diagnostics.push(diagnostic);
    }
    fixes.sort_by_key(|(_, edits)| (edits[0].start, Reverse(edits[0].end)));
    fixes
}

/// The edits of `fixes` that one run makes, in their order: of two fixes whose edits overlap, the
/// first. Where two put text at one place, the later fix's comes first, the inner one's (`For
/// i=1:1:3 Do Step:x`: the argument, then the `}`), and a line break comes last: it parts that
/// place from what follows.
pub(crate) fn made(fixes: &[(Diagnostic, Vec<Edit>)]) -> Vec<&Edit> {
    let (mut taken, mut made) = (BTreeSet::new(), vec![]);
    for (_, fix) in fixes {
        let clear = |edit: &Edit| {
            let before = taken.range(..(edit.end, 0)).next_back();
            before.is_none_or(|&(_, end)| end <= edit.start)
        };
        if fix.iter().all(clear) {
            taken.extend(fix.iter().map(|edit| (edit.start, edit.end)));
            made.push(fix);
        }
    }
    let mut edits: Vec<_> = made.into_iter().rev().flatten().collect();
    edits.sort_by_key(|edit| (edit.start, edit.end, edit.text.trim().is_empty()));
    edits
}

/// Of `fixes`, those that take no line of `text` past `limit`. Fixes on one line, or on lines one
/// of them joins, are judged together. With `all`, the host makes the edits `made` gives of those
/// returned: they are judged by the lines they leave. Without, by those lines as written and what
/// each edit adds: whichever of them a host makes, no line passes `limit`.
pub(crate) fn within(
    fixes: Vec<(Diagnostic, Vec<Edit>)>,
    text: &str,
    limit: usize,
    all: bool,
) -> Vec<(Diagnostic, Vec<Edit>)> {
    let units = |text: &str| text.encode_utf16().count();
    let grown = |edit: &Edit| units(&edit.text).saturating_sub(units(&text[edit.start..edit.end]));
    let joins = |edit: &Edit| text[edit.start..edit.end].contains('\n');
    let line_end = |at: usize| text[at..].find('\n').map_or(text.len(), |end| at + end);
    let end = |fix: &[Edit]| line_end(fix.iter().map(|edit| edit.end).max().unwrap_or(0));
    let mut within = Vec::with_capacity(fixes.len());
    let mut fixes = fixes.into_iter().peekable();
    while let Some(first) = fixes.next() {
        let start = first.1[0].start;
        let from = text[..start].rfind('\n').map_or(0, |end| end + 1);
        let mut to = end(&first.1);
        let mut run = vec![first];
        while let Some(next) = fixes.next_if(|(_, fix)| fix[0].start <= to) {
            to = to.max(end(&next.1));
            run.push(next);
        }
        let fits = if all {
            let (mut left, mut at) = (String::new(), from);
            for edit in made(&run) {
                left += &text[at..edit.start];
                left += &edit.text;
                at = edit.end;
            }
            left += &text[at..to];
            (left.split('\n')).all(|line| units(line.trim_end_matches('\r')) <= limit)
        } else {
            let made: usize = run.iter().flat_map(|(_, fix)| fix).map(grown).sum();
            units(text[from..to].trim_end_matches('\r')) + made <= limit
        };
        let stays = |edit: &Edit| grown(edit) == 0 && !joins(edit);
        within.extend((run.into_iter()).filter(|(_, fix)| fits || fix.iter().all(stays)));
    }
    within
}

/// `text` with `edits`, as `Workspace::format` returns them, applied.
pub fn apply(text: &str, edits: &[TextEdit]) -> String {
    let olc = OLC::new(text);
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    for edit in edits {
        out.push_str(&text[at..olc.offset(edit.range.start)]);
        out.push_str(&edit.new_text);
        at = olc.offset(edit.range.end);
    }
    out.push_str(&text[at..]);
    out
}

struct Pass<'a> {
    map: &'a SourceMap,
    // The expanded text.
    text: &'a str,
    // Where the parsed text starts in `text`: behind a method's header, 0 for a routine.
    base: usize,
    style: &'a Styles,
    findings: Vec<Finding>,
    // Where the first macro call IRIS computes that stands as a command on its source line starts:
    // it may govern the rest of that line (measured: `##expression("if 0 ")` before a `For`
    // block) or quote it, past the `}` of a block on the line (`##expression("write ""say ")`).
    call: usize,
    // Where the edits found so far start a new line.
    breaks: Vec<usize>,
    // Inside a command: its gaps that hold a line break and that no command inside it has placed.
    continued: Option<Vec<cos::Continuation>>,
    // How many more commands the style lets the line being walked hold.
    room: usize,
}

#[derive(Clone, Copy)]
struct Ctx {
    // No `Label+offset` reaches or crosses these lines: one may be added or removed.
    block: bool,
    // A loop or a `Try`/`Catch` block, which `Quit` leaves instead of the body.
    in_loop: bool,
    // Governed by a brace-less `If`, `Else` or `For`: IRIS wants a block there whole on one line.
    line: bool,
    // How many levels in the body's commands sit: one for a method body's or a label's.
    depth: usize,
    // A dotted line stands right below: the block of an argumentless `Do` on this line.
    dots: bool,
    // A `For` that governs this line gets its block, and every `For` on the line with it.
    braced: bool,
}

impl Ctx {
    fn new(block: bool) -> Self {
        Ctx {
            block,
            in_loop: false,
            line: false,
            depth: 1,
            dots: false,
            braced: false,
        }
    }
}

impl<'a> Pass<'a> {
    fn new(map: &'a SourceMap, base: usize, style: &'a Styles) -> Self {
        Pass {
            map,
            text: &map.expanded_text,
            base,
            style,
            findings: vec![],
            call: usize::MAX,
            breaks: vec![],
            continued: None,
            room: usize::MAX,
        }
    }

    fn expanded(&self, span: Span) -> Span {
        self.base + span.start..self.base + span.end
    }

    // Whether `span` is the document's own text, outside every macro call.
    fn own(&self, span: Span) -> bool {
        self.map.editable(self.expanded(span)).is_some()
    }

    fn report(&mut self, kind: TypeErrorKind, at: Span, spot: Span, fix: Option<String>) {
        let edit = fix.map(|text| self.edit(spot.clone(), text));
        self.report_fix(kind, at, spot, edit.into_iter().collect());
    }

    // The same for a fix of several edits: one that is not the document's leaves no fix.
    fn report_fix(&mut self, kind: TypeErrorKind, at: Span, spot: Span, fix: Vec<Option<Edit>>) {
        let (at, spot) = (self.expanded(at), self.expanded(spot));
        if self.behind_call(at.start) {
            return;
        }
        if let Some(mut finding) = Finding::of(Some(self.map), kind, at, spot, None) {
            finding.edits = fix.into_iter().collect::<Option<_>>().unwrap_or_default();
            self.findings.push(finding);
        }
    }

    fn behind_call(&self, at: usize) -> bool {
        self.call < at && self.map.source_line(self.call) == self.map.source_line(at)
    }

    fn edit(&self, span: Span, text: String) -> Option<Edit> {
        let own = self.map.editable(self.expanded(span))?;
        let (start, end) = (own.start, own.end);
        Some(Edit { start, end, text })
    }

    // Whether a macro call left as written stands before `at` on its line, with no line break of
    // this walk's edits between.
    fn behind_kept(&self, at: usize) -> bool {
        let at = self.base + at;
        let line = |offset| self.map.expanded_olc.position(offset).line;
        let kept = &self.map.kept[..self.map.kept.partition_point(|&end| end <= at)];
        kept.last().is_some_and(|&call| {
            line(call) == line(at) && !self.breaks.iter().any(|split| (call..=at).contains(split))
        })
    }

    // A block whole on a line behind a macro call left as written may be no code to IRIS
    // (measured: behind `#define N ##expression(42) // n`, `Set n=$$$N If y { Set r=1 }`
    // compiles, and is refused once the block is spread over lines).
    fn whole_behind_kept<G>(&self, curry: &CurryBlock<G>) -> bool {
        let (open, close) = (curry.block.start, self.base + curry.block.end);
        self.behind_kept(open) && close <= self.line(open).end
    }

    fn slice(&self, span: Span) -> &'a str {
        &self.text[self.base + span.start..self.base + span.end]
    }

    // The style's one level of indentation, when it has one.
    fn unit(&self) -> Option<&'a str> {
        let unit = self.style.rules.indent.as_ref()?.unit.as_str();
        crate::style::is_indent(unit).then_some(unit)
    }

    // `depth` levels of indentation for a line a fix adds: none without the style's unit and the
    // host's.
    fn level(&self, depth: usize) -> Option<String> {
        Some(self.style.unit.as_ref()?.repeat(depth))
    }

    // `span` as the blanks, line breaks and comments of a gap; `None` when it holds anything else.
    fn units(&self, span: Span) -> Option<Vec<Ranged<GapUnit>>> {
        let units = cos::gap_units(self.slice(span.clone()));
        (units.last().map_or(0, |unit| unit.end) == span.len()).then_some(units)
    }

    // The text of `units`, a part of the gap at `from`, each comment line of its own put at
    // `depth` when the style indents.
    fn lines(&self, from: usize, units: &[Ranged<GapUnit>], depth: usize) -> String {
        let indent = self.unit().map(|unit| unit.repeat(depth));
        let text = |(i, unit): (usize, &Ranged<GapUnit>)| {
            let starts = i > 0 && is_break(&units[i - 1]);
            let text = self.slice(from + unit.start..from + unit.end);
            match &indent {
                Some(indent) if starts && is_blank(unit) && comment_line(units, i + 1) => {
                    [indent.as_str(), ""]
                }
                Some(indent) if starts && comment_line(units, i) => [indent.as_str(), text],
                _ => ["", text],
            }
        };
        units.iter().enumerate().flat_map(text).collect()
    }

    // The line of `at` in the expanded text, from its start to its end before the line break.
    fn line(&self, at: usize) -> Span {
        let olc = &self.map.expanded_olc;
        let line = olc.position(self.base + at).line;
        let edge = |character| olc.offset(Position { line, character });
        edge(0)..edge(u32::MAX)
    }

    // How the line of `at` ends, as a line a fix adds behind it does.
    fn line_break(&self, at: usize) -> &'static str {
        match self.text[self.line(at).end..].starts_with('\r') {
            true => "\r\n",
            false => "\n",
        }
    }

    // The blanks from the start of its line to `at`, when nothing else stands there.
    fn lead(&self, at: usize) -> Option<Span> {
        let lead = self.line(at).start.checked_sub(self.base)?..at;
        (self.units(lead.clone())?.iter().all(is_blank)).then_some(lead)
    }

    // The `indent` rule at `at` when it starts its line: the finding, and the edit that fixes it.
    fn indentation(&mut self, at: Span, depth: usize) {
        let (Some(unit), Some(spot)) = (self.unit(), self.lead(at.start)) else {
            return;
        };
        // The space the expansion puts before a `#dim` at column 0 is none of the document's.
        let found = match self.map.map_range(self.expanded(spot.clone())) {
            Some((source, _)) if source.is_empty() => "",
            _ => self.slice(spot.clone()),
        };
        let wanted = unit.repeat(depth);
        if found == wanted {
            return;
        }
        let kind = TypeErrorKind::Indentation {
            wanted: described(&wanted, unit, false),
            found: described(found, unit, depth > 0),
        };
        self.report(kind, at, spot, Some(wanted));
    }

    // The `indent` rule for the comment lines of their own in the gap that starts at `from`.
    fn comments(&mut self, from: usize, depth: usize) {
        let units = cos::gap_units(self.slice(from..self.text.len() - self.base));
        for i in (0..units.len()).filter(|&i| comment_line(&units, i)) {
            self.indentation(from + units[i].start..from + units[i].end, depth);
        }
    }

    // Whether a comment line follows the procedure's `}` before `from`: a line to IRIS, which an
    // offset lands on (measured: behind a procedure of three lines, `Do P+3` returns from a
    // ` ; c`, ` // c`, ` ;; c` or ` /* c */` line, and is `<NOLINE>` where a `#;` or `##;` line, a
    // blank one, a `///` at column 0 or a `#sqlcompile`, `#execute` or `#import` line stands, or
    // a `;` or `//` line that an include file wrote, whose `/* */` lines IRIS keeps).
    fn comment_follows(&self, from: usize) -> bool {
        let rest = self.slice(from..self.text.len() - self.base);
        let units = cos::gap_units(rest);
        let end = units.last().map_or(0, |unit| unit.end);
        let dropped = |i: usize| {
            let unit = from + units[i].start..from + units[i].end;
            self.map.in_include(self.expanded(unit))
        };
        let lines = units.iter().position(is_break).unwrap_or(units.len());
        (lines..units.len()).any(|i| match *units[i] {
            GapUnit::Range(_) => true,
            _ => comment_line(&units, i) && !dropped(i),
        }) || cos::HMacro::parse_prefix(&rest[end..])
            .is_ok_and(|(_, line)| self.comment_follows(from + end + line))
    }

    fn routine_main(&mut self, main: &RoutineMain, ctx: Ctx) {
        let dots = dots_below(lines_of(main).map(silent), ctx);
        for (line, ctx) in lines_of(main).zip(dots) {
            self.command_line(line, ctx);
        }
        self.new_per_block(lines_of(main).flat_map(before_call), ctx);
    }

    fn procedure_body(&mut self, body: &ProcedureBody, ctx: Ctx) {
        let line_n = || body.main.line_n.iter().flat_map(|l| l.items.iter());
        let lines = body.main.line_1.iter().map(silent);
        let mut dots = dots_below(lines.chain(line_n().map(silent)), ctx).into_iter();
        if let Some(line) = &body.main.line_1 {
            self.command_line(line, dots.next().unwrap_or(ctx));
        }
        for (line, ctx) in line_n().zip(dots) {
            self.command_line(line, ctx);
        }
        let line_1 = body.main.line_1.iter().flat_map(before_call);
        self.new_per_block(line_1.chain(line_n().flat_map(before_call)), ctx);
        self.elements(
            body.subroutines.iter().flat_map(|subs| subs.items.iter()),
            ctx,
        );
    }

    // The labels after a body's main lines: a plain one shares the body's region, a procedure
    // block has one of its own, and the lines after its `}` are the body's again.
    fn elements<'e>(&mut self, elements: impl Iterator<Item = &'e cos::RoutineElement>, ctx: Ctx) {
        for element in elements {
            match element {
                cos::RoutineElement::Procedure(procedure) => {
                    let (open, close) = (procedure.body.start, procedure.body.end - 1);
                    self.indentation(open..open + 1, 0);
                    self.indentation(close..close + 1, 0);
                    self.comments(open + 1, ctx.depth);
                    self.procedure_body(&procedure.body.wrapped, ctx);
                    self.comments(close + 1, ctx.depth);
                    if let Some(trailer) = &procedure.trailer {
                        self.routine_main(&trailer.lines, ctx);
                    }
                }
                cos::RoutineElement::Subroutine(label) => {
                    self.comments(label.body.start, ctx.depth);
                    self.routine_main(&label.body, ctx);
                }
            }
        }
    }

    fn new_per_block<'c>(
        &mut self,
        commands: impl Iterator<Item = (&'c Ranged<Command>, bool)>,
        ctx: Ctx,
    ) {
        let Some(max) = self.style.rules.max_new_per_block else {
            return;
        };
        let comma = match self.style.rules.space_after_comma {
            Some(true) => ", ",
            _ => ",",
        };
        let (mut seen, mut before) = (0, None);
        for (command, dotted) in commands.collect::<Vec<_>>() {
            let (at, first) = (command.start..command.end, command.start..command.start + 1);
            let new = match &**command {
                Command::New(new) if self.own(first.clone()) => Some(new),
                _ => None,
            };
            let plain = new.filter(|new| !dotted && new.pc.is_none());
            let targets = plain.and_then(|new| Some(new.targets.as_ref()?.prefixed.start));
            seen += usize::from(new.is_some());
            if new.is_some() && seen > max as usize {
                let joins = |&(end, _): &(usize, usize)| {
                    let units = self.units(end..command.start).unwrap_or_default();
                    let gap = units.iter().all(|unit| is_blank(unit) || is_break(unit));
                    let lines = units.iter().any(is_break) && self.pinned(end, ctx);
                    max > 0 && !units.is_empty() && gap && !lines
                };
                let join = before.zip(targets).filter(joins);
                let fix = join.map(|(end, targets)| self.edit(end..targets, comma.to_string()));
                let kind = TypeErrorKind::NewPerBlock { max };
                self.report_fix(kind, at, first, fix.into_iter().collect());
            }
            before = targets.map(|_| command.end);
        }
    }

    fn pinned(&self, at: usize, ctx: Ctx) -> bool {
        !ctx.block || ctx.dots || self.behind_kept(at)
    }

    fn command_line<S>(&mut self, line: &cos::CommandLine<S>, ctx: Ctx) {
        // A dotted line is the block of an argumentless `Do`, which isn't modeled: skipped.
        if !line.periods.is_empty() {
            return;
        }
        if let Some(first) = commands_of(line).next() {
            let kw = first.keywords(first.start).into_iter().next();
            let end = kw.map_or(first.end, |kw| kw.start + kw.text.len());
            let end = end.min(self.line(first.start).end - self.base);
            self.indentation(first.start..end, ctx.depth);
        }
        self.commands(&commands_of(line).collect::<Vec<_>>(), ctx);
        if let Some(last) = commands_of(line).last() {
            self.comments(last.end, ctx.depth);
        }
    }

    fn commands(&mut self, commands: &[&Ranged<Command>], ctx: Ctx) {
        let max = self.style.rules.max_commands_per_line.filter(|_| !ctx.line);
        let room = max.map_or(usize::MAX, |max| max as usize);
        let room = std::mem::replace(&mut self.room, room.saturating_sub(commands.len()));
        for command in commands {
            self.command(command, ctx);
        }
        self.room = room;
        if let Some(max) = max {
            // What the document wrote: a macro call is one command, and none counts behind one
            // left as written.
            let call = |c: &&Ranged<Command>| matches!(***c, Command::CallMacro(_));
            let end = commands.iter().position(call);
            let commands = &commands[..end.map_or(commands.len(), |i| i + 1)];
            let gap = |pair: &[&Ranged<Command>]| pair[0].end..pair[1].start;
            let later = commands.windows(2);
            let later = later.take_while(|pair| !self.behind_kept(pair[0].end));
            let later = later.filter(|pair| self.own(gap(pair)));
            let later = later.skip((max as usize).saturating_sub(1));
            for pair in later.collect::<Vec<_>>() {
                let (at, mut spot) = (pair[1].start..pair[1].end, gap(pair));
                let units = self.units(spot.clone()).unwrap_or_default();
                let stays = units.is_empty() || call(&pair[1]) || self.pinned(spot.start, ctx);
                let indent = self.level(ctx.depth).filter(|_| !stays);
                let fix = indent.map(|indent| format!("{}{indent}", self.line_break(spot.start)));
                let blanks = units.last().filter(|unit| is_blank(unit));
                spot.start += blanks.map_or(spot.len(), |unit| unit.start);
                self.report(TypeErrorKind::CommandsPerLine { max }, at, spot, fix);
            }
        }
    }

    fn command(&mut self, command: &Ranged<Command>, ctx: Ctx) {
        let outermost = self.continued.is_none();
        if outermost {
            self.continued = Some(cos::continuations(&**command));
        }
        self.parts(command, ctx);
        let within =
            |c: &cos::Continuation| command.start <= c.gap.start && c.gap.end <= command.end;
        let gaps = self.continued.take().unwrap_or_default();
        let (own, outer) = gaps.into_iter().partition(within);
        self.continued = (!outermost).then_some(outer);
        self.continuation(command, own, ctx.depth);
        if matches!(**command, Command::Quit(_))
            && self.style.rules.allow_quit_for_return == Some(false)
            && !ctx.in_loop
        {
            let mut kw = command.keywords(command.start).remove(0);
            let (at, spot) = (
                command.start..command.end,
                kw.start..kw.start + kw.text.len(),
            );
            let text = match &*kw.text {
                text if text == text.to_lowercase() => "return",
                text if text == text.to_uppercase() => "RETURN",
                _ => "Return",
            };
            (kw.text, kw.full, kw.abbr) = (text.to_string(), KwReturn::FULL, KwReturn::ABBR);
            let fix = self.style.keywords.expected(&kw).unwrap_or(kw.text);
            self.report(TypeErrorKind::QuitExits, at, spot, Some(fix));
        }
        for kw in command.keywords(command.start) {
            let Some(expected) = self.style.keywords.expected(&kw) else {
                continue;
            };
            let at = kw.start..kw.start + kw.text.len();
            let kind = keyword_style(&kw, &expected);
            self.report(kind, at.clone(), at, Some(expected));
        }
    }

    // The `indent` rule for the lines `command`, at `depth`, continues on, each behind one of
    // `gaps`: a line inside a bracket is a level deeper than the line that opened it, a line that
    // starts by closing brackets is level with the line that opened the outermost, and any other
    // is a level deeper than the command. The command's first line counts at `depth` also behind
    // its block's `{`, where a brace rule puts it in the same run. The text of embedded SQL, HTML
    // and JavaScript is its own.
    fn continuation(&mut self, command: &Command, gaps: Vec<cos::Continuation>, depth: usize) {
        if matches!(
            command,
            Command::ESQL(..) | Command::HTML(..) | Command::JS(_)
        ) {
            return;
        }
        let mut lines: Vec<(usize, usize)> = vec![];
        for cos::Continuation {
            gap,
            within,
            closes,
        } in gaps
        {
            let of = |line| {
                let at = lines.binary_search_by_key(&line, |l| l.0);
                at.map_or(depth, |i| lines[i].1)
            };
            let inside = within.map_or(depth, of) + 1;
            let code = closes.map_or(inside, of);
            lines.push((gap.start, code));
            let units = cos::gap_units(self.slice(gap.start..self.text.len() - self.base));
            let comments = (0..units.len()).filter(|&i| comment_line(&units, i));
            let comments = comments.map(|i| gap.start + units[i].start..gap.start + units[i].end);
            let first = self.text[self.base + gap.end..].chars().next();
            let line = gap.end..gap.end + first.map_or(0, char::len_utf8);
            let comments = comments.map(|at| (at, inside));
            for (at, depth) in comments.chain([(line, code)]).collect::<Vec<_>>() {
                // Measured: IRIS refuses a continuation line that starts in column 1, but for a
                // `;` comment, `{` or `}`, so indenting one would make the document compile.
                let column_1 = self.lead(at.start).is_some_and(|lead| lead.is_empty());
                if !column_1 || self.slice(at.clone()).starts_with([';', '{', '}']) {
                    self.indentation(at, depth);
                }
            }
        }
    }

    fn parts(&mut self, command: &Ranged<Command>, ctx: Ctx) {
        let kw = || command.keywords(command.start).remove(0);
        let in_loop = Ctx {
            in_loop: true,
            ..ctx
        };
        match command.deref() {
            Command::If(cos::IfCommand { cnds, branches, .. }) => {
                if let Some(cnds) = cnds {
                    let thn = branches.as_ref().map(|b| &b.thn);
                    let legacy = thn.and_then(close_brace_of).is_none();
                    self.conditions(&cnds.first, &cnds.remaining, legacy);
                }
                self.governed(kw(), branches.as_ref().map(|b| &b.thn), None, ctx);
                let Some(branches) = branches else {
                    return;
                };
                let mut before = &branches.thn;
                for eif in &branches.eifs {
                    self.chain(before, &eif.kw, "ElseIf", ctx);
                    self.conditions(&eif.cnds.first, &eif.cnds.remaining, false);
                    self.block(&eif.thn, ctx);
                    before = &eif.thn;
                }
                if let Some(els) = &branches.els {
                    self.chain(before, &els.kw, "Else", ctx);
                    self.governed(els.kw.spelled(), els.body.as_ref(), None, ctx);
                }
            }
            Command::ElseIf(branch) => {
                self.conditions(&branch.cnds.first, &branch.cnds.remaining, false);
                self.block(&branch.thn, ctx);
            }
            Command::Else(cos::ElseBranch { body, .. }) => {
                self.governed(kw(), body.as_ref(), None, ctx)
            }
            Command::While(cos::WhileCommand { cnds, bdy, .. }) => {
                if let Some(cnds) = cnds {
                    self.conditions(&cnds.first, &cnds.remaining, false);
                }
                self.curry(bdy, in_loop);
            }
            Command::DoWhile(cos::DoWhileCommand {
                iter,
                kw_while,
                cnds,
                ..
            }) => {
                self.curry(iter, in_loop);
                self.comments(iter.block.end, ctx.depth);
                self.indentation(kw_while.start..kw_while.end, ctx.depth);
                if let Some(cnds) = cnds {
                    self.conditions(&cnds.first, &cnds.remaining, false);
                }
            }
            Command::For(cos::ForCommand { bdy, .. }) => {
                self.governed(kw(), bdy.as_ref(), Some(command.end), in_loop)
            }
            Command::Try(cos::TryCommand {
                b1,
                dims,
                kw_catch,
                b2,
                ..
            }) => {
                self.block(b1, in_loop);
                for dim in dims.iter().flat_map(|dims| dims.lines.iter()) {
                    self.indentation(dim.start..dim.end, ctx.depth);
                }
                self.chain(b1, kw_catch, "Catch", ctx);
                self.block(b2, in_loop);
            }
            Command::Do(cos::DoCommand {
                args: Some(args), ..
            }) => {
                self.argument_postconditionals(command, &args.prefixed, ctx, |arg| {
                    let plain = matches!(&arg.entry_ref, cos::DoTarget::Plain(to) if inert(to));
                    (&arg.pc, plain)
                });
            }
            Command::Goto(cos::GotoCommand {
                args: Some(args), ..
            }) => {
                self.argument_postconditionals(command, &args.prefixed, ctx, |arg| {
                    use cos::{AllowCase::Plain, Location};
                    let plain = matches!(&arg.location, Plain(Location(AllowIndirection::Plain(to))) if plain_ref(to));
                    (&arg.pc, plain)
                });
            }
            Command::Xecute(cos::XecuteCommand { args, .. }) => {
                self.argument_postconditionals(command, &args.prefixed, ctx, |arg| {
                    let code = match &arg.arg {
                        cos::XecuteArgEnum::Expr(code) => code.as_atomic(),
                        cos::XecuteArgEnum::Paren(_) => None,
                    };
                    (&arg.pc, matches!(code, Some(AtomicExpr::String(_))))
                });
            }
            Command::CallMacro(_) if !self.behind_call(self.base + command.start) => {
                self.call = self.base + command.start
            }
            _ => {}
        }
    }

    // The commas, or the `&&`s, the style doesn't want between an `If`'s or `While`'s conditions.
    // Measured: a `legacy` `If`, without braces, sets `$TEST` behind each comma, for a call to read.
    fn conditions<B: Grammar>(
        &mut self,
        first: &GenericExpr<B>,
        remaining: &[Conjunct],
        legacy: bool,
    ) {
        let Some(wanted) = self.style.rules.condition_and else {
            return;
        };
        let kind = || TypeErrorKind::AndOperator { wanted };
        match wanted {
            AndOperator::DoubleAmpersand => {
                // A condition that is an indirection alone may hold several, and before `&&` it
                // would be a name (measured: `If @x,b` runs where `If @x&&b` is <SYNTAX>).
                let bare = |atom| matches!(atom, Some(&AtomicExpr::Indirection(_)));
                let mut indirect = bare(first.as_atomic());
                for cnd in remaining {
                    let before = std::mem::replace(&mut indirect, bare(cnd.as_atomic()));
                    if before || indirect {
                        continue;
                    }
                    let (comma, expr) = (cnd.comma.prefix.end, cnd.expr.start..cnd.expr.end);
                    let before = self
                        .units(cnd.comma.prefix.start..comma)
                        .unwrap_or_default();
                    let after = self.units(comma + 1..expr.start).unwrap_or_default();
                    let and = match after.first().is_some_and(is_blank) {
                        true if !before.last().is_some_and(is_blank) => " &&",
                        _ => "&&",
                    };
                    let mut fix = vec![self.edit(comma..comma + 1, and.to_string())];
                    let and = |op: &Ranged<InfixOperation<cos::MGap>>| matches!(&**op, InfixOperation::Other { op, .. } if matches!(**op, Operator::LA(_)));
                    if !cnd.ops.iter().all(and) {
                        fix.push(self.edit(expr.start..expr.start, "(".to_string()));
                        fix.push(self.edit(expr.end..expr.end, ")".to_string()));
                        // Parentheses around a condition of several lines would set its lines a
                        // level deeper for the `indent` rule.
                        let lines = self.slice(expr.clone()).contains('\n');
                        fix.retain(|_| !lines && !self.behind_kept(expr.end));
                    }
                    fix.retain(|_| !legacy || calls_nothing(cnd));
                    self.report_fix(kind(), expr, comma..comma + 1, fix);
                }
            }
            AndOperator::Comma => {
                // A comma means what `&&` does only with nothing but `&&` behind it in its
                // condition (measured: `a && b || c` and `a, b || c` differ).
                let and = |op: &Ranged<InfixOperation<cos::MGap>>| match &**op {
                    InfixOperation::Other { op: operator, rhs } => {
                        let amp = op.start + operator.prefix.len();
                        let found = (op.start..op.end, amp, operator.suffix.len(), operand(rhs));
                        matches!(&**operator, Operator::LA(_)).then_some(found)
                    }
                    InfixOperation::Match { .. } => None,
                };
                let conditions = [&first.ops]
                    .into_iter()
                    .chain(remaining.iter().map(|cnd| &cnd.ops));
                let ands = |ops: &Vec<_>| {
                    let mut still = true;
                    let ands = ops.iter().rev().map_while(and).map(move |mut found| {
                        still &= found.3;
                        found.3 = still || !legacy;
                        found
                    });
                    ands.collect::<Vec<_>>()
                };
                for (at, amp, after, still) in conditions.flat_map(ands) {
                    let before = self.units(at.start..amp).unwrap_or_default();
                    let blanks = before.last().filter(|unit| is_blank(unit));
                    let blanks = blanks.filter(|_| !before.iter().any(is_break));
                    let mut spot = amp - blanks.map_or(0, |unit| unit.end - unit.start)..amp + 2;
                    let blank = self.units(spot.end..spot.end + after);
                    let blank = blank.is_some_and(|units| units.iter().all(is_blank));
                    let spaced = self.style.rules.space_after_comma.filter(|_| blank);
                    spot.end += spaced.map_or(0, |_| after);
                    let comma = if spaced == Some(true) { ", " } else { "," };
                    self.report(kind(), at, spot, still.then(|| comma.to_string()));
                }
            }
        }
    }

    // `pc` gives an argument's postconditional, and whether IRIS evaluates nothing of the
    // argument before it. Measured: IRIS runs the arguments one by one and reads each condition
    // at its turn (`Do A:c,B:c` runs `A` alone when `A` clears `c`), so each can be a command;
    // the command's own condition it reads once (`Do:c A,B` runs both), so beside one they
    // stay. A blank in a command's condition is ERROR #1002 outside parentheses.
    fn argument_postconditionals<T>(
        &mut self,
        command: &Ranged<Command>,
        args: &Ranged<cos::VecSep<T, cos::CommaSep<cos::LGap>>>,
        ctx: Ctx,
        pc: impl Fn(&T) -> (&Option<ArgumentPostCondition>, bool),
    ) {
        let kw = command.keywords(command.start).remove(0);
        let rule = &self.style.keywords;
        if rule.allows_postcondition_on_argument(&kw.full.to_ascii_lowercase()) {
            return;
        }
        let (own, pcs) = (command.postcondition(), args.items.iter().map(pc));
        let pcs: Vec<_> = pcs.collect();
        let blank = |gap: &cos::LGap| {
            (gap.as_ref()).is_none_or(|gap| gap.chars().all(|ch| matches!(ch, ' ' | '\t')))
        };
        let apart = (args.seps.iter()).all(|sep| blank(&sep.prefix) && blank(&sep.suffix));
        let moves = |(pc, inert): &(&Option<ArgumentPostCondition>, bool)| {
            (pc.as_ref()).is_none_or(|pc| *inert && !self.behind_kept(pc.end))
        };
        let mut fix = vec![];
        if apart && pcs.iter().all(moves) && (own.is_none() || pcs.len() == 1) {
            let line = !ctx.line && !self.pinned(command.start, ctx);
            let line = self.level(ctx.depth).filter(|_| line);
            let line = line.map(|indent| format!("{}{indent}", self.line_break(command.start)));
            let keyword = rule.expected(&kw).unwrap_or(kw.text.clone());
            let mut from = own.map_or(kw.start + kw.text.len(), |pc| pc.end);
            for (i, (pc, _)) in pcs.iter().enumerate() {
                let arg = i
                    .checked_sub(1)
                    .map_or(args.start, |i| args.seps[i].suffix.end);
                let head = match &line {
                    _ if i == 0 => String::new(),
                    Some(line) if self.room == 0 => format!("{line}{keyword}"),
                    _ => {
                        self.room = self.room.saturating_sub(1);
                        format!(" {keyword}")
                    }
                };
                if let Some(pc) = pc {
                    let blanks = !cos::gap_units(self.slice(pc.start + 1..pc.end)).is_empty();
                    let wrap = blanks || spaced(pc) || own.is_some() && !pc.ops.is_empty();
                    let (open, close) = if wrap { ("(", ")") } else { ("", "") };
                    let colon = if own.is_some() { "&&" } else { ":" };
                    let target = self.slice(arg..pc.start);
                    fix.push(self.edit(from..pc.start + 1, format!("{head}{colon}{open}")));
                    fix.push(self.edit(pc.end..pc.end, format!("{close} {target}")));
                } else if i > 0 {
                    fix.push(self.edit(from..arg, format!("{head} ")));
                }
                from = args.seps.get(i).map_or(command.end, |sep| sep.prefix.start);
            }
        }
        for pc in pcs.iter().filter_map(|(pc, _)| pc.as_ref()) {
            let (kind, colon) = (
                TypeErrorKind::ArgumentPostconditional,
                pc.start..pc.start + 1,
            );
            self.report_fix(kind, pc.start..pc.end, colon, fix.clone());
        }
    }

    // What `kw`, an `If`, `Else` or `For` that ends at `end`, governs: a block, or the rest of
    // its line.
    fn governed(
        &mut self,
        kw: KeywordUse,
        body: Option<&Ranged<Block>>,
        end: Option<usize>,
        mut ctx: Ctx,
    ) {
        if self.style.rules.allow_braceless_control_flow == Some(false)
            && body.and_then(close_brace_of).is_none()
        {
            let kind = TypeErrorKind::BracelessControlFlow { keyword: kw.full };
            let at = kw.start..kw.start + kw.text.len();
            let fix = end.map_or(vec![], |end| self.for_braces(body, kw.start..end, ctx));
            ctx.braced |= !fix.is_empty();
            self.report_fix(kind, at.clone(), at, fix);
        }
        if let Some(body) = body {
            self.block(body, ctx);
        }
    }

    // A brace-less `For`'s block, with what the style's rules ask of it once it stands. Measured:
    // behind `#define Limit ##expression(2) // n`, `For i=1:1:$$$Limit Set n=n+1` is refused
    // once its block is spread over lines.
    fn for_braces(
        &mut self,
        body: Option<&Ranged<Block>>,
        Span { start: from, end }: Span,
        ctx: Ctx,
    ) -> Vec<Option<Edit>> {
        let commands: Vec<_> = match body.map(|body| &**body) {
            Some(Block::Command(commands)) => commands.items.iter().collect(),
            _ => vec![],
        };
        let start = body.map_or(end, |body| body.start);
        let gap = start..commands.first().map_or(end, |first| first.start);
        let blank = self.units(gap.clone());
        let blank = blank.is_some_and(|units| units.iter().all(is_blank));
        // IRIS ends a brace-less `For` with its line (measured: one whose text continues on the
        // next line is refused, and compiles once it has its block), and an `Else` on the next
        // line is read as part of an `If` on this one.
        let ends = self.base + end <= self.line(from).end;
        if ctx.braced || ctx.dots || !blank || !ends || self.behind_kept(start) {
            return vec![];
        }
        let side = |wanted: Option<bool>, depth| match wanted {
            Some(true) if !ctx.line => {
                let indent = self.level(depth).filter(|_| ctx.block)?;
                Some(format!("{}{indent}", self.line_break(start)))
            }
            _ => Some(" ".to_string()),
        };
        let (open, close) = (self.style.rules.open_brace, self.style.rules.close_brace);
        let Some(before) = side(open.and_then(|b| b.newline_before), ctx.depth) else {
            return vec![];
        };
        if commands.is_empty() {
            return vec![self.edit(end..end, format!("{before}{{ }}"))];
        }
        let after = side(open.and_then(|b| b.newline_after), ctx.depth + 1);
        let close = side(close.and_then(|b| b.newline_before), ctx.depth);
        let (Some(after), Some(close)) = (after, close) else {
            return vec![];
        };
        if close == " " && self.behind_kept(end) {
            return vec![];
        }
        let found = std::mem::take(&mut self.findings);
        let inner = Ctx {
            depth: ctx.depth + 1,
            in_loop: true,
            ..ctx
        };
        self.commands(&commands, inner);
        let found = std::mem::replace(&mut self.findings, found);
        let mut fix = vec![self.edit(gap, format!("{before}{{{after}"))];
        let mut split = None;
        for finding in found {
            let code = finding.kind.code();
            let layout = ["S8215", "S4933", "S3627", "S9048", "S5260"].contains(&code);
            if layout && finding.edits.is_empty() {
                return vec![];
            }
            // The lines of a command made several, once: each of its arguments holds them.
            let first = finding.edits.first().map(|edit| edit.start);
            let lines = code == "S6307" && finding.edits.iter().any(|e| e.text.contains('\n'));
            if layout || code == "S2684" || lines && split != first {
                split = first.filter(|_| lines);
                fix.extend(finding.edits.into_iter().map(Some));
            }
        }
        fix.push(self.edit(end..end, format!("{close}}}")));
        fix
    }

    fn block(&mut self, block: &Ranged<Block>, ctx: Ctx) {
        match block.deref() {
            Block::Curry(curry) => self.curry(curry, ctx),
            Block::Command(commands) => {
                for command in &commands.items {
                    self.command(command, Ctx { line: true, ..ctx });
                }
            }
        }
    }

    // A block's braces against the style, around the walk of its body: whether a line break sits
    // between each pair of neighbours the style has an opinion on. A `#dim` owns its line, and a
    // dotted line its dots: IRIS refuses a brace joined to either, so that join is not asked for.
    fn curry<G>(&mut self, curry: &CurryBlock<G>, ctx: Ctx) {
        let line = ctx.line || self.whole_behind_kept(curry);
        let ctx = Ctx { line, ..ctx };
        self.comments(curry.gap.start, ctx.depth);
        let (open, close) = (curry.block.start, curry.block.end - 1);
        self.indentation(open..open + 1, ctx.depth);
        self.indentation(close..close + 1, ctx.depth);
        let body = &curry.block.wrapped;
        let commands: Vec<_> = body_commands(&body.main).collect();
        let first = commands.first().copied();
        // The block's last command is its last label's, when it has labels.
        let last = match body.subroutines.as_ref().and_then(|subs| subs.items.last()) {
            Some(cos::RoutineElement::Subroutine(label)) => {
                lines_of(&label.body).flat_map(dotted).last()
            }
            Some(cos::RoutineElement::Procedure(_)) => None,
            None => commands.last().copied(),
        };
        let rules = &self.style.rules;
        let before = rules.open_brace.and_then(|b| b.newline_before);
        let after = rules.open_brace.and_then(|b| b.newline_after);
        if let Some(wanted) = before {
            // The brace steps up from a line of its own, or leaves the code behind it a line.
            let inside = self.units(open + 1..first.map_or(close, |(first, _)| first.start));
            let step = inside.filter(|_| after != Some(false));
            let step = step.and_then(|units| match first {
                _ if units.iter().any(is_break) => Some(Step::Up(open + 1)),
                Some((first, _)) if units.iter().all(is_blank) => Some(Step::Up(first.start)),
                _ => None,
            });
            self.gap(
                wanted,
                curry.gap.start..open,
                open..open + 1,
                |wanted| TypeErrorKind::OpenBraceBreak { wanted },
                step,
                ctx,
            );
        }
        if let (Some(wanted), Some((first, dotted))) = (after, first)
            && (wanted || !dotted && !matches!(**first, Command::Dim(_)))
        {
            self.gap(
                wanted,
                open + 1..first.start,
                first.start..first.end,
                |wanted| TypeErrorKind::BodyBreak { wanted },
                None,
                Ctx {
                    depth: ctx.depth + 1,
                    ..ctx
                },
            );
        }
        let depth = ctx.depth + 1;
        self.comments(curry.block.start + 1, depth);
        self.procedure_body(&curry.block.wrapped, Ctx { depth, ..ctx });
        if let (Some(wanted), Some((last, dotted))) =
            (rules.close_brace.and_then(|b| b.newline_before), last)
            && (wanted || !dotted && !matches!(**last, Command::Dim(_)))
        {
            let kind = |wanted| TypeErrorKind::CloseBraceBreak { wanted };
            self.gap(wanted, last.end..close, close..close + 1, kind, None, ctx);
        }
    }

    // `Else`, `ElseIf` or `Catch` (`keyword`, at `kw`) after `block`.
    fn chain<K>(&mut self, block: &Ranged<Block>, kw: &Ranged<K>, keyword: &'static str, ctx: Ctx) {
        let close = close_brace_of(block);
        self.comments(close.map_or(kw.start, |close| close + 1), ctx.depth);
        self.indentation(kw.start..kw.end, ctx.depth);
        let rules = self.style.rules.close_brace;
        let (Some(close), Some(wanted)) = (close, rules.and_then(|b| b.newline_after)) else {
            return;
        };
        let before = rules.and_then(|b| b.newline_before);
        if wanted && matches!(&**block, Block::Curry(curry) if self.whole_behind_kept(curry)) {
            return;
        }
        self.gap(
            wanted,
            close + 1..kw.start,
            kw.start..kw.end,
            |wanted| TypeErrorKind::ChainBreak { keyword, wanted },
            (before != Some(false)).then_some(Step::Down),
            ctx,
        );
    }

    // Whether a line break in `span`, a gap of blanks, line breaks and comments, is as `wanted`;
    // if not, the finding at `at` and its edit. A break goes in front of the gap's lower
    // neighbour, the added line at `ctx.depth`. A join leaves a `/* */` comment
    // where it is; over a line comment the brace `step` names moves instead, where a line may be
    // taken. Nothing joins a line that holds a macro call left as written: what IRIS puts there
    // may end in a comment that would swallow what follows (measured: `#define N
    // ##expression(42) // n`). A line break that an edit of this walk puts between the call and
    // the gap parts them, so one run of the formatter is final.
    fn gap(
        &mut self,
        wanted: bool,
        span: Span,
        at: Span,
        kind: impl FnOnce(Break) -> TypeErrorKind,
        step: Option<Step>,
        ctx: Ctx,
    ) {
        let Some(units) = self.units(span.clone()) else {
            return;
        };
        let last = units.iter().rposition(is_break);
        if ctx.line || last.is_some() == wanted || !wanted && self.behind_kept(span.start) {
            return;
        }
        // The gap's last line break parts what stands above it from what stands below.
        let (above, below) = units.split_at(last.map_or(0, |last| last + 1));
        let text = |units: &[Ranged<GapUnit>], depth| self.lines(span.start, units, depth);
        let (unit, blank) = (self.unit(), below.iter().all(is_blank));
        let is_gap = |unit: &Ranged<GapUnit>| is_blank(unit) || is_break(unit);
        // IRIS refuses a `#;` comment behind code, which the grammar reads: left alone.
        let refused = (units.iter().take_while(|unit| !is_break(unit))).any(|unit| {
            use cos::LineCommentStart::HELineComment;
            matches!(&**unit, GapUnit::Line(comment) if matches!(comment.start, HELineComment(_)))
        });
        // A `;` comment at column 0 stands in the gap before a `{` or an `Else` and is a label to
        // IRIS inside a block (measured: ERROR #1002).
        let label = |units: &[Ranged<GapUnit>]| {
            let starts = |i: usize| is_break(&units[i - 1]) && comment_line(units, i);
            unit.is_none() && (1..units.len()).any(starts)
        };
        let (mut spot, mut fix) = (span.clone(), None);
        if wanted {
            let blanks = units.last().filter(|unit| is_blank(unit));
            spot.start += blanks.map_or(span.len(), |unit| unit.start);
            let indent = self.level(ctx.depth);
            fix = indent.map(|indent| format!("{}{indent}", self.line_break(span.start)));
        } else if !units.iter().any(|unit| matches!(**unit, GapUnit::Line(_))) {
            let runs = units.chunk_by(|a, b| is_gap(a) == is_gap(b));
            let join = |run: &[Ranged<GapUnit>]| match run.iter().any(is_break) {
                true => " ".to_string(),
                false => text(run, 0),
            };
            fix = Some(runs.map(join).collect());
        } else if let (Some(Step::Up(to)), true, false) = (&step, blank, refused || label(above)) {
            // A command at column 0 is a label to IRIS (measured: ERROR #1026).
            let indent = self.level(ctx.depth + 1);
            let indent = indent.unwrap_or_else(|| text(below, 0));
            let above = text(&above[..above.len() - 1], ctx.depth + 1);
            let shared = *to > span.end + 1;
            let rest = match shared {
                true => self.line_break(span.start).to_string() + &indent,
                false => String::new(),
            };
            spot.end = *to;
            fix = Some(format!(" {{{}{rest}", above.trim_end_matches('\r')));
            fix = fix.filter(|_| !shared || !indent.is_empty());
        } else if let (Some(Step::Down), false) = (&step, refused) {
            let own = self.lead(span.start - 1);
            let split = self.style.rules.close_brace.and_then(|b| b.newline_before);
            let lead = unit.filter(|_| own.is_some() || split == Some(true));
            let first = above
                .iter()
                .position(|unit| !is_gap(unit))
                .unwrap_or_default();
            let label = label(&above[first..]);
            let below = match unit {
                Some(unit) if blank => unit.repeat(ctx.depth),
                _ => text(below, 0),
            };
            let above = text(&above[first..], ctx.depth + 1);
            spot.start -= 1;
            fix = Some(format!("{}{above}{below}}} ", lead.unwrap_or_default()));
            // A comment at column 0 is a label to IRIS (measured: ERROR #1002).
            fix = fix.filter(|_| unit.is_some() || own.is_none_or(|lead| !lead.is_empty()));
            fix = fix.filter(|_| !label);
        }
        let fix = fix.filter(|_| ctx.block);
        let (breaks, found) = (wanted && fix.is_some(), self.findings.len());
        self.report(kind(Break(wanted)), at, spot, fix);
        if breaks && found < self.findings.len() {
            self.breaks.push(self.base + span.end);
        }
    }
}

// What a join does at a line comment, which nothing can follow on its line: a brace steps over it.
enum Step {
    // The `{` behind the gap, with the blanks up to this offset, goes in front of the first comment.
    Up(usize),
    // The `}` before the gap goes behind the last comment.
    Down,
}

fn is_blank(unit: &Ranged<GapUnit>) -> bool {
    matches!(**unit, GapUnit::Blank(_))
}

fn is_break(unit: &Ranged<GapUnit>) -> bool {
    matches!(**unit, GapUnit::Break(_))
}

// Whether the unit at `i` is a comment the `indent` rule places as it does a command, when it
// starts its line: `//` or `;`, or a `/* */` of one line that ends its line. A `#;` or `##;`
// comment is the preprocessor's and stays, and so do the lines of a longer `/* */`. So does a
// `///` at column 0: IRIS keeps no line for it there and keeps one once it is indented, which
// moves what a `Label+offset` lands on (measured in a routine, in its procedure and in a method).
fn comment_line(units: &[Ranged<GapUnit>], i: usize) -> bool {
    use cos::LineCommentStart::{HELineComment, HHELineComment, LLLineComment};
    let rest = || units[i + 1..].iter().find(|unit| !is_blank(unit));
    match units.get(i).map(|unit| &**unit) {
        Some(GapUnit::Line(c)) => match c.start {
            HELineComment(_) | HHELineComment(_) => false,
            LLLineComment(_) => !(c.content.starts_with('/') && i > 0 && is_break(&units[i - 1])),
            _ => true,
        },
        Some(GapUnit::Range(c)) => !c.0.as_str().contains('\n') && rest().is_some_and(is_break),
        _ => false,
    }
}

// `ws` as the message counts it, in `unit`'s kind of whitespace: `8 spaces`, `1 tab`, `spaces and
// tabs`, `to column 0`; the indentation `found` is a bare `6` when it is of that kind.
fn described(ws: &str, unit: &str, found: bool) -> String {
    let tab = unit.contains('\t');
    let own = ws.chars().filter(|&ch| (ch == '\t') == tab).count();
    let other = ws.len() - own;
    let name = |n: usize, tab: bool| {
        let s = if n == 1 { "" } else { "s" };
        format!("{n} {}{s}", if tab { "tab" } else { "space" })
    };
    match (own, other) {
        (0, 0) if !found => "to column 0".to_string(),
        (n, 0) if found => n.to_string(),
        (n, 0) => name(n, tab),
        (0, n) => name(n, !tab),
        _ => "spaces and tabs".to_string(),
    }
}

// Whether a blank or a comment stands beside an operator of `expr`, outside parentheses.
fn spaced<B, I: Deref<Target = str>>(expr: &GenericExpr<B, I>) -> bool {
    fn unary<B>(expr: &OpsExpr<B>) -> bool {
        matches!(expr, OpsExpr::Prefixed { op, remaining } if !op.suffix.is_empty() || unary(remaining))
    }
    unary(&expr.base)
        || expr.ops.iter().any(|op| match &**op {
            InfixOperation::Other { op, rhs } => {
                !op.prefix.is_empty() || !op.suffix.is_empty() || unary(rhs)
            }
            InfixOperation::Match { op, .. } => !op.prefix.is_empty() || !op.suffix.is_empty(),
        })
}

fn plain_ref(entry: &LegacyEntryRef) -> bool {
    let plain = |routine: &cos::ExtendedRoutineReference| {
        routine.extension.is_none() && matches!(routine.name, AllowIndirection::Plain(_))
    };
    match entry {
        LegacyEntryRef::Label(to) => {
            let label = matches!(*to.label, AllowIndirection::Plain(_)) && to.offset.is_none();
            label && to.routine.as_ref().is_none_or(plain)
        }
        LegacyEntryRef::Routine(routine) => plain(routine),
    }
}

// Whether `expr` is operators over literals and variables: nothing in it reads `$TEST`.
fn calls_nothing<B, I>(expr: &GenericExpr<B, I>) -> bool {
    operand(&expr.base)
        && (expr.ops.iter())
            .all(|op| matches!(&**op, InfixOperation::Other { rhs, .. } if operand(rhs)))
}

fn operand<B>(expr: &OpsExpr<B>) -> bool {
    use cos::{AllowMacro::Plain, ExprOps, ParenedExpr, SpecialVariable, VariableBase};
    let atom = |atom: &AtomicExpr| match atom {
        AtomicExpr::Number(_) | AtomicExpr::String(_) => true,
        AtomicExpr::Variable(cos::Variable { base, subs }) => {
            matches!(
                base,
                Plain(VariableBase::Local(_) | VariableBase::Public(_))
            ) && (subs.iter().flat_map(|subs| subs.items.iter())).all(|sub| calls_nothing(sub))
        }
        AtomicExpr::SpecialVariable { var, .. } => !matches!(**var, SpecialVariable::TEST(_)),
        _ => false,
    };
    match expr {
        OpsExpr::Prefixed { remaining, .. } => operand(remaining),
        OpsExpr::Base(ExprOps::Base(base)) => match &**base {
            ParenedExpr::Normal(base) => atom(base),
            ParenedExpr::Paren(base) => calls_nothing(base),
        },
        OpsExpr::Base(ExprOps::Then { .. }) => false,
    }
}

// Whether IRIS evaluates nothing of a `Do` argument before its postconditional (measured: `Do
// Sub(nope):0` raises <UNDEFINED>, `Do Sub(.nope):0` and `Do Sub(1):0` run).
fn inert(entry: &EntryRefAndArgs) -> bool {
    let literal = |arg: &Ranged<Option<MthArg>>| match &**arg {
        Some(MthArg::Expr { expr, expand }) => {
            let atom = expr.as_atomic().filter(|_| expand.is_none());
            matches!(atom, Some(AtomicExpr::Number(_) | AtomicExpr::String(_)))
        }
        Some(MthArg::ByRef { target, .. }) => {
            target.as_variable().is_some_and(|name| name.subs.is_none())
        }
        None => true,
    };
    let args = match entry {
        EntryRefAndArgs::Legacy { proc, args } if plain_ref(proc) => args.as_ref(),
        EntryRefAndArgs::Expression(cos::MethodOrFuncCallExpr::SelfMethod { args, .. }) => {
            Some(&**args)
        }
        _ => return false,
    };
    args.is_none_or(|args| args.items.iter().all(literal))
}

// `ctx` for each line, given as whether it is dotted and whether it holds no command but a
// `#dim` without a value (measured: dotted lines below one stay the block of the `Do` above it).
fn dots_below(lines: impl Iterator<Item = (bool, bool)>, ctx: Ctx) -> Vec<Ctx> {
    let lines: Vec<_> = lines.collect();
    let mut dots = ctx.dots;
    let above = |&(dotted, silent): &(bool, bool)| {
        let ctx = Ctx { dots, ..ctx };
        dots = dotted || silent && dots;
        ctx
    };
    let mut above: Vec<_> = lines.iter().rev().map(above).collect();
    above.reverse();
    above
}

fn silent<S>(line: &cos::CommandLine<S>) -> (bool, bool) {
    let dim = |c: &Ranged<Command>| matches!(&**c, Command::Dim(dim) if dim.default.is_none());
    (!line.periods.is_empty(), commands_of(line).all(dim))
}

fn commands_of<S>(line: &cos::CommandLine<S>) -> impl Iterator<Item = &Ranged<Command>> {
    line.commands
        .iter()
        .flat_map(|commands| commands.items.iter())
}

// A line's commands before a macro call left as written, which may govern the rest of the line.
fn before_call<S>(line: &cos::CommandLine<S>) -> impl Iterator<Item = (&Ranged<Command>, bool)> {
    dotted(line).take_while(|(c, _)| !matches!(***c, Command::CallMacro(_)))
}

fn lines_of(main: &RoutineMain) -> impl Iterator<Item = &cos::CommandLine<cos::SGap1>> {
    (main.line_1.iter()).chain(main.line_n.iter().flat_map(|l| l.items.iter()))
}

// A line's commands, each with whether the line is dotted.
fn dotted<S>(line: &cos::CommandLine<S>) -> impl Iterator<Item = (&Ranged<Command>, bool)> {
    commands_of(line).map(move |c| (c, !line.periods.is_empty()))
}

// A body's commands in order, each with whether its line is dotted.
fn body_commands(main: &cos::ProcedureMain) -> impl Iterator<Item = (&Ranged<Command>, bool)> {
    let line_n = main.line_n.iter().flat_map(|line_n| line_n.items.iter());
    (main.line_1.iter().flat_map(dotted)).chain(line_n.flat_map(dotted))
}

// The offset of the `}` closing `block`, if it has braces.
fn close_brace_of(block: &Ranged<Block>) -> Option<usize> {
    matches!(block.deref(), Block::Curry(_)).then_some(block.end - 1)
}
