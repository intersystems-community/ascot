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

use std::ops::Deref;

use tygr::{Grammar, OLC, Parse, Ranged};
use tygr_objectscript::cos::{
    self, Block, Command, CommandLike, Conjunct, CurryBlock, GapUnit, GenericExpr, InfixOperation,
    KeywordUse, Operator, PostCondition, ProcedureBody, RoutineMain, Spelled,
};

use crate::{
    bindings::{AndOperator, Diagnostic, Position, TextEdit},
    check::{Break, TypeErrorKind, keyword_style},
    details::Positions,
    macro_expand::SourceMap,
    style::Styles,
};

pub(crate) type Span = std::ops::Range<usize>;

/// A style rule broken at `range`, with the one edit that satisfies it, when one does.
pub(crate) struct Finding {
    pub kind: TypeErrorKind,
    pub range: Span,
    pub edit: Option<Edit>,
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
        let edit = fix.map(|text| Edit { start, end, text });
        Some(Finding { kind, range, edit })
    }

    pub(crate) fn diagnostic(self, olc: &OLC) -> Diagnostic {
        let range = olc.span(self.range.start, self.range.end);
        self.kind.at(range).into()
    }

    // A method's finding, counted from the method's start, `by` into its class.
    pub(crate) fn shifted(mut self, by: usize) -> Self {
        self.range = self.range.start + by..self.range.end + by;
        if let Some(edit) = &mut self.edit {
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
/// every fix: the findings with an edit, each with its diagnostic, in the order of the edits, of
/// which two may overlap. The pass reads no line end behind a method's last line or the text's:
/// a line added there ends as that line does in `text`, or as the lines of `text` do.
pub(crate) fn fixes(
    findings: Vec<Finding>,
    text: &str,
    olc: &OLC,
    diagnostics: &mut Vec<Diagnostic>,
) -> Vec<(Diagnostic, Edit)> {
    let crlf = |at: usize| match text[at..].split_once('\n') {
        Some((line, _)) => line.ends_with('\r'),
        None => text.contains("\r\n"),
    };
    let mut fixes = vec![];
    for mut finding in findings {
        let edit = finding.edit.take();
        let diagnostic = finding.diagnostic(olc);
        if let Some(mut edit) = edit {
            if edit.text.starts_with('\n') && crlf(edit.start) {
                edit.text.insert(0, '\r');
            }
            fixes.push((diagnostic.clone(), edit));
        }
        diagnostics.push(diagnostic);
    }
    fixes.sort_by_key(|(_, edit)| (edit.start, edit.end));
    fixes
}

/// Of `fixes`, those that take no line of `text` past `limit`. Edits on one line, or on lines one
/// of them joins, are judged together. With `all`, the host makes every edit returned, the first
/// of two that overlap: they are judged by the lines they leave. Without, by those lines as
/// written and what each edit adds: whichever of them a host makes, no line passes `limit`.
pub(crate) fn within(
    fixes: Vec<(Diagnostic, Edit)>,
    text: &str,
    limit: usize,
    all: bool,
) -> Vec<(Diagnostic, Edit)> {
    let units = |text: &str| text.encode_utf16().count();
    let grown = |edit: &Edit| units(&edit.text).saturating_sub(units(&text[edit.start..edit.end]));
    let joins = |edit: &Edit| text[edit.start..edit.end].contains('\n');
    let line_end = |at: usize| text[at..].find('\n').map_or(text.len(), |end| at + end);
    let mut within = Vec::with_capacity(fixes.len());
    let mut fixes = fixes.into_iter().peekable();
    while let Some(first) = fixes.next() {
        let from = text[..first.1.start].rfind('\n').map_or(0, |end| end + 1);
        let mut to = line_end(first.1.end);
        let mut run = vec![first];
        while let Some(next) = fixes.next_if(|(_, edit)| edit.start <= to) {
            to = to.max(line_end(next.1.end));
            run.push(next);
        }
        let fits = if all {
            let (mut left, mut at) = (String::new(), from);
            for (_, edit) in run.iter() {
                if edit.start < at {
                    continue;
                }
                left += &text[at..edit.start];
                left += &edit.text;
                at = edit.end;
            }
            left += &text[at..to];
            (left.split('\n')).all(|line| units(line.trim_end_matches('\r')) <= limit)
        } else {
            let made: usize = run.iter().map(|(_, edit)| grown(edit)).sum();
            units(text[from..to].trim_end_matches('\r')) + made <= limit
        };
        within
            .extend((run.into_iter()).filter(|(_, edit)| fits || grown(edit) == 0 && !joins(edit)));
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
}

impl Ctx {
    fn new(block: bool) -> Self {
        Ctx {
            block,
            in_loop: false,
            line: false,
            depth: 1,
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
        let (at, spot) = (self.expanded(at), self.expanded(spot));
        if !self.behind_call(at.start) {
            (self.findings).extend(Finding::of(Some(self.map), kind, at, spot, fix));
        }
    }

    fn behind_call(&self, at: usize) -> bool {
        self.call < at && self.map.source_line(self.call) == self.map.source_line(at)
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
        for line in lines_of(main) {
            self.command_line(line, ctx);
        }
        self.new_per_block(lines_of(main).flat_map(before_call));
    }

    fn procedure_body(&mut self, body: &ProcedureBody, ctx: Ctx) {
        if let Some(line) = &body.main.line_1 {
            self.command_line(line, ctx);
        }
        for line in body.main.line_n.iter().flat_map(|l| l.items.iter()) {
            self.command_line(line, ctx);
        }
        let line_n = body.main.line_n.iter().flat_map(|l| l.items.iter());
        let line_1 = body.main.line_1.iter().flat_map(before_call);
        self.new_per_block(line_1.chain(line_n.flat_map(before_call)));
        self.elements(
            body.subroutines.iter().flat_map(|subs| subs.items.iter()),
            ctx,
        );
    }

    // The labels after a body's main lines: a plain one shares the body's region, a procedure
    // block has one of its own, and the lines after its `}` are the body's again.
    fn elements<'e>(&mut self, elements: impl Iterator<Item = &'e cos::RoutineElement>, ctx: Ctx) {
        let ctx = Ctx {
            in_loop: false,
            ..ctx
        };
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

    fn new_per_block<'c>(&mut self, commands: impl Iterator<Item = &'c Ranged<Command>>) {
        let Some(max) = self.style.rules.max_new_per_block else {
            return;
        };
        let first = |c: &Ranged<Command>| c.start..c.start + 1;
        let news = commands.filter(|c| matches!(***c, Command::New(_)) && self.own(first(c)));
        for command in news.skip(max as usize).collect::<Vec<_>>() {
            let at = command.start..command.end;
            self.report(TypeErrorKind::NewPerBlock { max }, at, first(command), None);
        }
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
        for command in commands_of(line) {
            self.command(command, ctx);
        }
        if let Some(max) = self.style.rules.max_commands_per_line {
            // What the document wrote: a macro call is one command, and none counts behind one
            // left as written.
            let commands: Vec<_> = commands_of(line).collect();
            let call = |c: &&Ranged<Command>| matches!(***c, Command::CallMacro(_));
            let end = commands.iter().position(call);
            let commands = &commands[..end.map_or(commands.len(), |i| i + 1)];
            let gap = |pair: &[&Ranged<Command>]| pair[0].end..pair[1].start;
            let later = commands.windows(2).filter(|pair| self.own(gap(pair)));
            let later = later.skip((max as usize).saturating_sub(1));
            for pair in later.collect::<Vec<_>>() {
                let at = pair[1].start..pair[1].end;
                self.report(TypeErrorKind::CommandsPerLine { max }, at, gap(pair), None);
            }
        }
        if let Some(last) = commands_of(line).last() {
            self.comments(last.end, ctx.depth);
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
        let in_loop = Ctx {
            in_loop: true,
            ..ctx
        };
        let kw = || command.keywords(command.start).remove(0);
        match command.deref() {
            Command::If(cos::IfCommand { cnds, branches, .. }) => {
                if let Some(cnds) = cnds {
                    self.conditions(&cnds.first, &cnds.remaining);
                }
                self.governed(kw(), branches.as_ref().map(|b| &b.thn), ctx);
                let Some(branches) = branches else {
                    return;
                };
                let mut close = close_brace_of(&branches.thn);
                for eif in &branches.eifs {
                    self.chain(close, &eif.kw, "ElseIf", ctx);
                    self.conditions(&eif.cnds.first, &eif.cnds.remaining);
                    self.block(&eif.thn, ctx);
                    close = close_brace_of(&eif.thn);
                }
                if let Some(els) = &branches.els {
                    self.chain(close, &els.kw, "Else", ctx);
                    self.governed(els.kw.spelled(), els.body.as_ref(), ctx);
                }
            }
            Command::ElseIf(branch) => {
                self.conditions(&branch.cnds.first, &branch.cnds.remaining);
                self.block(&branch.thn, ctx);
            }
            Command::Else(cos::ElseBranch { body, .. }) => self.governed(kw(), body.as_ref(), ctx),
            Command::While(cos::WhileCommand { cnds, bdy, .. }) => {
                if let Some(cnds) = cnds {
                    self.conditions(&cnds.first, &cnds.remaining);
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
                    self.conditions(&cnds.first, &cnds.remaining);
                }
            }
            Command::For(cos::ForCommand { bdy, .. }) => self.governed(kw(), bdy.as_ref(), in_loop),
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
                self.chain(close_brace_of(b1), kw_catch, "Catch", ctx);
                self.block(b2, in_loop);
            }
            Command::Do(cos::DoCommand { args, .. }) => {
                for arg in args.iter().flat_map(|args| args.items.iter()) {
                    self.argument_postconditional("do", &arg.pc);
                }
            }
            Command::Goto(cos::GotoCommand { args, .. }) => {
                for arg in args.iter().flat_map(|args| args.items.iter()) {
                    self.argument_postconditional("goto", &arg.pc);
                }
            }
            Command::Xecute(cos::XecuteCommand { args, .. }) => {
                for arg in &args.items {
                    self.argument_postconditional("xecute", &arg.pc);
                }
            }
            Command::Quit(_)
                if self.style.rules.allow_quit_for_return == Some(false) && !ctx.in_loop =>
            {
                let (at, first) = (command.start..command.end, command.start..command.start + 1);
                self.report(TypeErrorKind::QuitExits, at, first, None);
            }
            Command::CallMacro(_) if !self.behind_call(self.base + command.start) => {
                self.call = self.base + command.start
            }
            _ => {}
        }
    }

    // The commas, or the `&&`s, the style doesn't want between an `If`'s or `While`'s conditions.
    fn conditions<B: Grammar>(&mut self, first: &GenericExpr<B>, remaining: &[Conjunct]) {
        let Some(wanted) = self.style.rules.condition_and else {
            return;
        };
        let kind = || TypeErrorKind::AndOperator { wanted };
        match wanted {
            AndOperator::DoubleAmpersand => {
                for cnd in remaining {
                    let comma = cnd.comma.prefix.end;
                    self.report(kind(), cnd.expr.start..cnd.expr.end, comma..comma + 1, None);
                }
            }
            AndOperator::Comma => {
                // A comma means what `&&` does only with nothing but `&&` behind it in its
                // condition (measured: `a && b || c` and `a, b || c` differ).
                let and = |op: &Ranged<InfixOperation<cos::MGap>>| match &**op {
                    InfixOperation::Other { op: operator, .. } => {
                        let amp = op.start + operator.prefix.len();
                        matches!(&**operator, Operator::LA(_)).then_some((op.start..op.end, amp))
                    }
                    InfixOperation::Match { .. } => None,
                };
                let conditions = [&first.ops]
                    .into_iter()
                    .chain(remaining.iter().map(|cnd| &cnd.ops));
                for (at, amp) in conditions.flat_map(|ops| ops.iter().rev().map_while(and)) {
                    self.report(kind(), at, amp..amp + 1, None);
                }
            }
        }
    }

    // `command` is the full name, lowercased, as the style keys it.
    fn argument_postconditional(&mut self, command: &str, pc: &Option<PostCondition>) {
        if let Some(pc) = pc
            && !self
                .style
                .keywords
                .allows_postcondition_on_argument(command)
        {
            self.report(
                TypeErrorKind::ArgumentPostconditional,
                pc.start..pc.end,
                pc.start..pc.start + 1,
                None,
            );
        }
    }

    // What `kw`, an `If`, `Else` or `For`, governs: a block, or the rest of its line.
    fn governed(&mut self, kw: KeywordUse, body: Option<&Ranged<Block>>, ctx: Ctx) {
        if self.style.rules.allow_braceless_control_flow == Some(false)
            && body.and_then(close_brace_of).is_none()
        {
            let kind = TypeErrorKind::BracelessControlFlow { keyword: kw.full };
            let at = kw.start..kw.start + kw.text.len();
            self.report(kind, at.clone(), at, None);
        }
        if let Some(body) = body {
            self.block(body, ctx);
        }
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

    // `Else`, `ElseIf` or `Catch` (`keyword`, at `kw`) after the block whose `}` is at `close`.
    fn chain<K>(&mut self, close: Option<usize>, kw: &Ranged<K>, keyword: &'static str, ctx: Ctx) {
        self.comments(close.map_or(kw.start, |close| close + 1), ctx.depth);
        self.indentation(kw.start..kw.end, ctx.depth);
        let rules = self.style.rules.close_brace;
        let (Some(close), Some(wanted)) = (close, rules.and_then(|b| b.newline_after)) else {
            return;
        };
        let before = rules.and_then(|b| b.newline_before);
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
        let (start, end) = (self.base + span.start, self.base + span.end);
        let line = |offset| self.map.expanded_olc.position(offset).line;
        let kept = &self.map.kept[..self.map.kept.partition_point(|&end| end <= start)];
        let held = |&call: &usize| {
            line(call) == line(start) && !self.breaks.iter().any(|at| (call..=start).contains(at))
        };
        let last = units.iter().rposition(is_break);
        if ctx.line || last.is_some() == wanted || !wanted && kept.last().is_some_and(held) {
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
            self.breaks.push(end);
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

fn commands_of<S>(line: &cos::CommandLine<S>) -> impl Iterator<Item = &Ranged<Command>> {
    line.commands
        .iter()
        .flat_map(|commands| commands.items.iter())
}

// A line's commands before a macro call left as written, which may govern the rest of the line.
fn before_call<S>(line: &cos::CommandLine<S>) -> impl Iterator<Item = &Ranged<Command>> {
    commands_of(line).take_while(|c| !matches!(***c, Command::CallMacro(_)))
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
