//! The shape pass: one walk over a document's command lines as IRIS compiles them, their macros
//! expanded, shared by the style checker and the formatter, apart from the type check. Each
//! finding is a style rule a spot of the document's own text breaks and, when one edit satisfies
//! the rule, that edit. The checker reports every finding (the `S` codes); the
//! formatter applies the edits inside procedure blocks and method bodies, whose lines no
//! `Label+offset` reaches (IRIS raises `<NOLINE>`), so a line may be re-divided there, and leaves
//! the rest of a routine as written. An offset counted from a label before a block to a line after
//! it passes through the block, though: a routine that reaches a line by offset anywhere keeps its
//! line count, and only same-line edits apply in it. Function keywords and the commas of a list
//! are the type check's to find, since only it walks expressions: it files them with the pass's.

use std::ops::Deref;

use tygr::{Grammar, OLC, Ranged};
use tygr_objectscript::cos::{
    self, Block, Command, CommandLike, Conjunct, CurryBlock, GenericExpr, InfixOperation,
    KeywordUse, Operator, PostCondition, ProcedureBody, RoutineMain, Spelled,
};

use crate::{
    bindings::{AndOperator, Diagnostic, TextEdit},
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

/// The findings of a routine as `map` expanded it from `text`, where they are placed.
pub(crate) fn findings_rtn(
    rtn: &cos::Routine,
    map: &SourceMap,
    text: &str,
    style: &Styles,
) -> Vec<Finding> {
    let mut pass = Pass::new(map, 0, style);
    pass.routine_main(&rtn.main, Ctx::new(false));
    pass.elements(
        rtn.subroutines.iter().flat_map(|subs| subs.items.iter()),
        Ctx::new(false),
    );
    if pass.offsets {
        // The edits that add or remove a line: a gap's, never a keyword's.
        for finding in &mut pass.findings {
            let reshapes = |e: &Edit| e.text.contains('\n') || text[e.start..e.end].contains('\n');
            finding.edit = finding.edit.take().filter(|e| !reshapes(e));
        }
    }
    pass.findings
}

/// The findings of a method body as `map` expanded it, `base` into the expanded text. A method that
/// is no procedure block is plain code to IRIS, which an offset reaches: reported, never edited.
pub(crate) fn findings_body(
    body: &ProcedureBody,
    block: bool,
    map: &SourceMap,
    base: usize,
    style: &Styles,
) -> Vec<Finding> {
    let mut pass = Pass::new(map, base, style);
    pass.procedure_body(body, Ctx::new(block));
    pass.findings
}

/// The longest line IRIS takes in a class and in a routine, in UTF-16 units (measured: a method
/// line of 32,768 is refused with `<MAXSTRING>` when the class is saved, a routine line of 65,536
/// when it is compiled).
pub(crate) const CLASS_LINE: usize = 32_767;
pub(crate) const ROUTINE_LINE: usize = 65_535;

/// The diagnostic of every finding in `text`, which `olc` indexes, added to `diagnostics`, and
/// the fixes the formatter makes: those with an edit, each with its diagnostic, in order and
/// disjoint. A line an edit adds ends as the lines of `text` do. A finding whose edit could take
/// a line past `limit` keeps no fix.
pub(crate) fn fixes(
    findings: Vec<Finding>,
    text: &str,
    olc: &OLC,
    limit: usize,
    diagnostics: &mut Vec<Diagnostic>,
) -> Vec<(Diagnostic, Edit)> {
    let newline = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let mut fixes = vec![];
    for mut finding in findings {
        let edit = finding.edit.take();
        let diagnostic = finding.diagnostic(olc);
        if let Some(mut edit) = edit {
            edit.text = edit.text.replace('\n', newline);
            fixes.push((diagnostic.clone(), edit));
        }
        diagnostics.push(diagnostic);
    }
    fixes.sort_by_key(|(_, edit)| (edit.start, edit.end));
    fixes.dedup_by(|(_, next), (_, kept)| next.start < kept.end);
    // Edits on one line, or on lines one of them joins, are judged together, by those lines as
    // written and what each edit adds: whichever of them a host makes, no line passes `limit`.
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
        let made: usize = run.iter().map(|(_, edit)| grown(edit)).sum();
        let fits = units(text[from..to].trim_end_matches('\r')) + made <= limit;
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
    // Whether the text reaches a line by `Label+offset`, which keeps every line where it is.
    offsets: bool,
    // Where the first macro call IRIS computes that stands as a command on its source line starts:
    // it may govern the rest of that line (measured: `##expression("if 0 ")` before a `For`
    // block) or quote it, past the `}` of a block on the line (`##expression("write ""say ")`).
    call: usize,
    // Where the edits found so far start a new line.
    breaks: Vec<usize>,
}

#[derive(Clone, Copy)]
struct Ctx {
    // A procedure block or method body, which the formatter may edit.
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
            offsets: false,
            call: usize::MAX,
            breaks: vec![],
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

    // `depth` levels of indentation for a line a fix adds: none without the style's unit.
    fn level(&self, depth: usize) -> Option<String> {
        Some(self.unit()?.repeat(depth))
    }

    // The `indent` rule at `at` when it starts its line: the finding, and the edit that fixes it.
    fn indentation(&mut self, at: Span, depth: usize) {
        let Some(unit) = self.unit() else {
            return;
        };
        let start = self.base + at.start;
        let line = self.text[..start].rfind('\n').map_or(0, |nl| nl + 1);
        let found = &self.text[line..start];
        if line < self.base || !found.chars().all(|ch| ch == ' ' || ch == '\t') {
            return;
        }
        // The space the expansion puts before a `#dim` at column 0 is none of the document's.
        let found = match self.map.map_range(line..start) {
            Some((source, _)) if source.is_empty() => "",
            _ => found,
        };
        let wanted = unit.repeat(depth);
        if found == wanted {
            return;
        }
        let kind = TypeErrorKind::Indentation {
            wanted: described(&wanted, unit, false),
            found: described(found, unit, true),
        };
        let spot = line - self.base..at.start;
        self.report(kind, at, spot, Some(wanted));
    }

    fn routine_main(&mut self, main: &RoutineMain, ctx: Ctx) {
        let lines = || (main.line_1.iter()).chain(main.line_n.iter().flat_map(|l| l.items.iter()));
        for line in lines() {
            self.command_line(line, ctx);
        }
        self.new_per_block(lines().flat_map(before_call));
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
                    self.procedure_body(&procedure.body.wrapped, Ctx { block: true, ..ctx });
                    if let Some(trailer) = &procedure.trailer {
                        self.routine_main(&trailer.lines, ctx);
                    }
                }
                cos::RoutineElement::Subroutine(label) => self.routine_main(&label.body, ctx),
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
    }

    fn command(&mut self, command: &Ranged<Command>, ctx: Ctx) {
        self.parts(command, ctx);
        for kw in command.keywords(command.start) {
            let Some(expected) = self.style.keywords.expected(&kw) else {
                continue;
            };
            let at = kw.start..kw.start + kw.text.len();
            let kind = keyword_style(&kw, &expected);
            self.report(kind, at.clone(), at, ctx.block.then_some(expected));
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
            Command::DoWhile(cos::DoWhileCommand { iter, cnds, .. }) => {
                self.curry(iter, in_loop);
                if let Some(cnds) = cnds {
                    self.conditions(&cnds.first, &cnds.remaining);
                }
            }
            Command::For(cos::ForCommand { bdy, .. }) => self.governed(kw(), bdy.as_ref(), in_loop),
            Command::Try(cos::TryCommand {
                b1, kw_catch, b2, ..
            }) => {
                self.block(b1, in_loop);
                self.chain(close_brace_of(b1), kw_catch, "Catch", ctx);
                self.block(b2, in_loop);
            }
            Command::Do(cos::DoCommand { args, .. }) => {
                for arg in args.iter().flat_map(|args| args.items.iter()) {
                    self.argument_postconditional("do", &arg.pc);
                    if let cos::DoTarget::Plain(entry) = &arg.entry_ref
                        && let cos::EntryRefAndArgs::Legacy { proc, .. } = entry.deref()
                    {
                        self.offsets |= has_offset(proc);
                    }
                }
            }
            Command::Goto(cos::GotoCommand { args, .. }) => {
                for arg in args.iter().flat_map(|args| args.items.iter()) {
                    self.argument_postconditional("goto", &arg.pc);
                    if let cos::AllowCase::Plain(cos::Location(cos::AllowIndirection::Plain(e))) =
                        &arg.location
                    {
                        self.offsets |= has_offset(e);
                    }
                }
            }
            Command::Job(cos::JobCommand { args, .. }) => {
                for arg in &args.items {
                    if let cos::JobArgument::RoutineLocal(entry, ..)
                    | cos::JobArgument::RoutineWithLocation(entry, ..) = arg
                    {
                        self.offsets |= has_offset(entry);
                    }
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
                let ops = (first.ops.iter()).chain(remaining.iter().flat_map(|cnd| cnd.ops.iter()));
                for op in ops {
                    if let InfixOperation::Other { op: operator, .. } = op.deref()
                        && matches!(operator.deref(), Operator::LA(_))
                    {
                        let amp = op.start + operator.prefix.len();
                        self.report(kind(), op.start..op.end, amp..amp + 1, None);
                    }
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
        let (open, close) = (curry.block.start, curry.block.end - 1);
        self.indentation(open..open + 1, ctx.depth);
        self.indentation(close..close + 1, ctx.depth);
        let commands: Vec<_> = body_commands(&curry.block.wrapped.main).collect();
        let (first, last) = (commands.first().copied(), commands.last().copied());
        let rules = &self.style.rules;
        let before = rules.open_brace.and_then(|b| b.newline_before);
        let after = rules.open_brace.and_then(|b| b.newline_after);
        let indent = self.level(ctx.depth);
        if let Some(wanted) = before {
            self.gap(
                wanted,
                // After a bare `Catch` the gap starts behind the line's whitespace, a CR included.
                self.slice(0..curry.gap.start).trim_end().len()..open,
                open..open + 1,
                |wanted| TypeErrorKind::OpenBraceBreak { wanted },
                indent.clone(),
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
                self.level(ctx.depth + 1),
                ctx,
            );
        }
        let depth = ctx.depth + 1;
        self.procedure_body(&curry.block.wrapped, Ctx { depth, ..ctx });
        if let (Some(wanted), Some((last, dotted))) =
            (rules.close_brace.and_then(|b| b.newline_before), last)
            && (wanted || !dotted && !matches!(**last, Command::Dim(_)))
        {
            let kind = |wanted| TypeErrorKind::CloseBraceBreak { wanted };
            self.gap(wanted, last.end..close, close..close + 1, kind, indent, ctx);
        }
    }

    // `Else`, `ElseIf` or `Catch` (`keyword`, at `kw`) after the block whose `}` is at `close`.
    fn chain<K>(&mut self, close: Option<usize>, kw: &Ranged<K>, keyword: &'static str, ctx: Ctx) {
        self.indentation(kw.start..kw.end, ctx.depth);
        let newline_after = self.style.rules.close_brace.and_then(|b| b.newline_after);
        let (Some(close), Some(wanted)) = (close, newline_after) else {
            return;
        };
        self.gap(
            wanted,
            close + 1..kw.start,
            kw.start..kw.end,
            |wanted| TypeErrorKind::ChainBreak { keyword, wanted },
            self.level(ctx.depth),
            ctx,
        );
    }

    // Whether a line break in `span` is as `wanted`; if not, the finding at `at`, with its edit when
    // the span is whitespace alone (a comment or `#` line in it stays where it is) and, for a
    // break, `indent` gives the added line's indentation. Nothing joins a line that holds a macro
    // call left as written: what IRIS puts there may end in a comment that would swallow what
    // follows (measured: `#define N ##expression(42) // n`). A line break that an edit of this
    // walk puts between the call and the gap parts them, so one run of the formatter is final.
    fn gap(
        &mut self,
        wanted: bool,
        span: Span,
        at: Span,
        kind: impl FnOnce(Break) -> TypeErrorKind,
        indent: Option<String>,
        ctx: Ctx,
    ) {
        let between = self.slice(span.clone());
        let (start, end) = (self.base + span.start, self.base + span.end);
        let line = |offset| self.map.expanded_olc.position(offset).line;
        let kept = &self.map.kept[..self.map.kept.partition_point(|&end| end <= start)];
        let held = |&call: &usize| {
            line(call) == line(start) && !self.breaks.iter().any(|at| (call..=start).contains(at))
        };
        if ctx.line || between.contains('\n') == wanted || !wanted && kept.last().is_some_and(held)
        {
            return;
        }
        let fix = match wanted {
            true => indent.map(|indent| format!("\n{indent}")),
            false => Some(" ".to_string()),
        };
        let fix = fix.filter(|_| ctx.block && between.trim().is_empty());
        let (breaks, found) = (wanted && fix.is_some(), self.findings.len());
        self.report(kind(Break(wanted)), at, span, fix);
        if breaks && found < self.findings.len() {
            self.breaks.push(end);
        }
    }
}

// `ws` as the message counts it, in `unit`'s kind of whitespace: `8 spaces`, `1 tab`, `spaces and
// tabs`; the indentation `found` is a bare `6` when it is of that kind.
fn described(ws: &str, unit: &str, found: bool) -> String {
    let tab = unit.contains('\t');
    let own = ws.chars().filter(|&ch| (ch == '\t') == tab).count();
    let other = ws.len() - own;
    let name = |n: usize, tab: bool| {
        let s = if n == 1 { "" } else { "s" };
        format!("{n} {}{s}", if tab { "tab" } else { "space" })
    };
    match (own, other) {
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

// A body's commands in order, each with whether its line is dotted.
fn body_commands(main: &cos::ProcedureMain) -> impl Iterator<Item = (&Ranged<Command>, bool)> {
    let line_1 = (main.line_1.iter())
        .flat_map(|line| commands_of(line).map(move |c| (c, !line.periods.is_empty())));
    let line_n = (main.line_n.iter())
        .flat_map(|line_n| line_n.items.iter())
        .flat_map(|line| commands_of(line).map(move |c| (c, !line.periods.is_empty())));
    line_1.chain(line_n)
}

// `Label+n`, with or without `^Routine`.
fn has_offset(entry: &cos::LegacyEntryRef) -> bool {
    matches!(entry, cos::LegacyEntryRef::Label(lor) if lor.offset.is_some())
}

// The offset of the `}` closing `block`, if it has braces.
fn close_brace_of(block: &Ranged<Block>) -> Option<usize> {
    matches!(block.deref(), Block::Curry(_)).then_some(block.end - 1)
}
