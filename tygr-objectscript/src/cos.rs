//! The ObjectScript grammar: class definitions (`ClassDefinition`, members, keywords), routines
//! (`Routine`, labels, `#` preprocessor lines and `$$$` macros) and the command and expression
//! language inside method bodies. Each `#[derive(Grammar)]` type is both the parser and the AST
//! node; `ascot`'s `details.rs`, `macro_expand.rs` and `check/` all pattern match on these types.
//! Embedded `&sql(...)` hands off to `sql.rs`.

use std::cell::RefCell;
use std::ops::{Deref, Range};

use either::Either;
// Make key types public for use in corpus tests
pub use tygr::*;

pub use crate::convert::VecSep;
use std::borrow::Cow;

use crate::sql;

// tygr 0.2.0 dropped these (previously public) helpers; reimplemented locally
// against tygr's still-public building blocks.
char_class!(pub AnyChar, "any", |_ch| true);

/// A letter as IRIS reads a name: an ASCII or Latin-1 letter, or any code unit from U+0100 up,
/// `→` and `٣` included (`$ZNAME` on IRIS 2026.3).
pub const fn is_letter(ch: char) -> bool {
    ch.is_ascii_alphabetic()
        || matches!(ch, 'ª' | 'µ' | 'º' | 'À'..='Ö' | 'Ø'..='ö' | 'ø'..='ÿ')
        || ch as u32 >= 0x100
}
type StringEndsWith<T> = Raw<(Vec<(NotFollowedBy<T>, AnyChar)>, T)>;

char_class!(pub IsNumeric, "numeric", |ch| ch.is_ascii_digit());

char_class!(
    pub IsNotLineBreakingWhitespace,
    "not line breaking whitespace",
    |ch| ch.is_whitespace() && ch != '\n'
);

#[derive(Grammar, Clone)]
pub struct Digits(StringOf1<IsNumeric>);

#[derive(Grammar, Clone)]
pub struct Exponential {
    sign: StringEqCI!("E"),
    plus_minus: Option<PlusMinus>,
    exponent: Digits,
}

#[derive(Grammar)]
pub enum Number {
    // `0.` is `0`: the point may end the number.
    FromDigit(
        Digits,
        Option<(StringEq!("."), Option<Digits>)>,
        Option<Exponential>,
    ),
    FromDot(StringEq!("."), Digits, Option<Exponential>),
}

/*

There are three kinds of "gap" between elements:

- Small Gap: simple white space (no NL), which is used
  - before infix operators
- Medium Gap: +NL, which is used
  - after infix operators,
  - within DAO, and
  - for padding parenthesises and brackets
- Large Gap: +Label and Macro directives, requiring the next line starting with some whitespaces
  - Before and between commands
 */

#[derive(Grammar, Clone)]
#[tygr(inline)]
pub enum SGapUnit {
    RangeComment(RangeComment),
    Space(StringOf1<IsNotLineBreakingWhitespace>),
    HMacro(HMacro),
}

pub type SGap = Raw<Vec<SGapUnit>>;

pub type SGap1 = Raw<Vec1<SGapUnit>>;

#[derive(Grammar, Clone)]
pub struct LineComment {
    pub start: LineCommentStart,
    pub content: StringOf<IsNotNL>,
}

#[derive(Grammar)]
#[tygr(inline)]
pub struct NL {
    gap: SGap,
    comment: Option<LineComment>,
    newline: StringEq!("\n"),
}

/// The text of `comment` after its `//`, `;` or `#;`, or inside its `/* */`.
pub fn comment_text(comment: &str) -> Option<String> {
    match Either::<LineComment, RangeComment>::parse(comment).ok()? {
        Either::Left(line) => Some(line.content.print()),
        Either::Right(range) => Some(range.0.strip_prefix("/*")?.strip_suffix("*/")?.to_string()),
    }
}

/// What the text between two neighbours on a command line or on two holds.
#[derive(Grammar)]
pub enum GapUnit {
    Blank(StringOf1<IsNotLineBreakingWhitespace>),
    Break(StringEq!("\n")),
    Range(RangeComment),
    Line(LineComment),
}

/// The blanks, line breaks and comments `text` starts with: a gap ends where anything else
/// stands, as a command, a brace, a `#` line, a label or the dots of a dotted line.
pub fn gap_units(text: &str) -> Vec<Ranged<GapUnit>> {
    Vec::parse_prefix(text).map_or(vec![], |(units, _)| units)
}

pub type MGap = Continues<Vec<MGapUnit>>;

/// A gap inside a command's own text: where it holds a line break, the command continues on the
/// next line. A gap before a block's `{`, or before the `Else`, `ElseIf`, `Catch` or `While` that
/// follows a block's `}`, is none: that line is the brace's or the keyword's.
#[derive(Parse)]
#[tygr(inline)]
pub struct Continues<G: 'static>(Ranged<Raw<G>>);

impl<G> Deref for Continues<G> {
    type Target = Ranged<Raw<G>>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// A line break inside a command.
pub struct Continuation {
    pub gap: Range<usize>,
    /// The line that opened the innermost bracket still open here, as the start of the gap that
    /// began it; a start that is no gap's of the command means a line at the command's depth.
    pub within: Option<usize>,
    /// Likewise for the outermost bracket that the next line closes before anything else.
    pub closes: Option<usize>,
}

#[derive(Default)]
struct Continued {
    found: Vec<Continuation>,
    // For each open bracket, the line that opened it.
    open: Vec<usize>,
    line: usize,
    // The length printed when only closing brackets have followed the last line break.
    lead: Option<usize>,
}

thread_local! {
    static CONTINUED: RefCell<Option<Continued>> = const { RefCell::new(None) };
}

fn continued(f: impl FnOnce(&mut Continued)) {
    CONTINUED.with_borrow_mut(|c| {
        if let Some(c) = c {
            f(c);
        }
    });
}

impl<G> Print for Continues<G> {
    fn print_to(&self, buf: &mut String) {
        let before = buf.len();
        self.0.print_to(buf);
        continued(|c| {
            if self.0.contains('\n') {
                c.found.push(Continuation {
                    gap: self.0.range(),
                    within: c.open.last().copied(),
                    closes: None,
                });
                c.line = self.0.start;
                c.lead = Some(buf.len());
            } else if c.lead == Some(before) {
                c.lead = Some(buf.len());
            }
        });
    }
}

/// A bracket whose lines nest: a line inside it sits one level deeper than the line that opened it.
#[derive(Parse)]
#[tygr(inline)]
pub struct Opens<T>(T);

/// The bracket that closes an [`Opens`].
#[derive(Parse)]
#[tygr(inline)]
pub struct Closes<T>(T);

type LParen = Opens<StringEq!("(")>;
type RParen = Closes<StringEq!(")")>;
type LBrace = Opens<StringEq!("{")>;
type RBrace = Closes<StringEq!("}")>;
type LBracket = Opens<StringEq!("[")>;
type RBracket = Closes<StringEq!("]")>;

impl<T: Print> Print for Opens<T> {
    fn print_to(&self, buf: &mut String) {
        self.0.print_to(buf);
        continued(|c| c.open.push(c.line));
    }
}

impl<T: Print> Print for Closes<T> {
    fn print_to(&self, buf: &mut String) {
        let before = buf.len();
        self.0.print_to(buf);
        continued(|c| {
            let line = c.open.pop();
            if c.lead == Some(before) {
                c.found.last_mut().expect("a line break set `lead`").closes = line;
                c.lead = Some(buf.len());
            }
        });
    }
}

/// Where `node` continues on a next line: its gaps that hold a line break, as they are printed.
pub fn continuations(node: &impl Print) -> Vec<Continuation> {
    CONTINUED.set(Some(Continued::default()));
    node.print_to(&mut String::new());
    CONTINUED.take().map_or(vec![], |c| c.found)
}

#[derive(Grammar)]
#[tygr(inline)]
pub enum MGapUnit {
    SGap(SGapUnit),
    NL(NL),
}

#[derive(Grammar)]
#[tygr(inline)]
pub enum LGapNL {
    NL(NL),
    HMacro(HMacro),
}

#[derive(Grammar)]
#[tygr(inline)]
pub enum LGap1Enum<Label = Option<SubroutineHeader>> {
    MultiLine {
        line_i: Vec1<(SGap, Periods, LGapNL)>,
        line_z: (Label, SGap1, Periods),
    },
    Inline(SGap1),
}

pub type LGap1 = Continues<LGap1Enum>;

pub type LGap = Option<LGap1>;

// No label stands before a block's `{`: IRIS refuses `If x` then `Lbl {` (ERROR #1026), and
// after a bare `Else` such a line opens a procedure.
pub type BGap = Option<Raw<LGap1Enum<()>>>;

#[derive(Grammar, Clone)]
#[tygr(inline)]
pub struct HMacro {
    // some old routines have a bare "#"
    pub command: Prefix<StringEq!("#"), HMacroCommand>,
    pub input: MacroInput,
}

#[derive(Grammar, Clone)]
pub enum HMacroCommand {
    // `#define F()` declares no parameter, which the call may then write as `$$$F` or `$$$F()`.
    Define {
        kw: (StringEqCI!("define"), SGap1),
        name: MacroName,
        args: Option<
            Wrap<
                (StringEq!("("), SGap),
                Option<VecSep<Prefix<StringEq!("%"), MacroName>, Wrap<SGap, StringEq!(","), SGap>>>,
                (SGap, StringEq!(")")),
            >,
        >,
    },
    Def1arg {
        kw: (StringEqCI!("def1arg"), SGap1),
        name: MacroName,
        arg: Option<
            Wrap<(StringEq!("("), SGap), Prefix<StringEq!("%"), MacroName>, (SGap, StringEq!(")"))>,
        >,
    },
    // Each bare keyword ends at a word boundary: `..#Undefined` is a parameter reference, not
    // `#undef ined`.
    IfDef(StringEqCI!("ifDef"), HMacroKeywordEnd),
    IfNDef(StringEqCI!("ifNDef"), HMacroKeywordEnd),
    If(StringEqCI!("if"), HMacroKeywordEnd),
    Elseif(StringEqCI!("ElseIf"), HMacroKeywordEnd),
    Else(StringEqCI!("Else"), HMacroKeywordEnd),
    EndIf(StringEqCI!("EndIf"), HMacroKeywordEnd),
    Execute(StringEqCI!("execute"), HMacroKeywordEnd),
    Import(StringEqCI!("import"), HMacroKeywordEnd),
    Include(Prefix<(StringEqCI!("include"), SGap1), RoutineName>),
    Noshow(StringEqCI!("noshow"), HMacroKeywordEnd),
    Show(StringEqCI!("show"), HMacroKeywordEnd),
    SqlCompile(StringEqCI!("sqlcompile"), HMacroKeywordEnd),
    Undef(StringEqCI!("undef"), HMacroKeywordEnd),
}

type HMacroKeywordEnd = NotFollowedBy<IsLetterOrNumber>;

pub type SGapXSGap<T> = Wrap<SGap, T, SGap>;
pub type SGapXMGap<T> = Wrap<SGap, T, MGap>;
pub type MGapXMGap<T> = Wrap<MGap, T, MGap>;
pub type LGapXLGap<T> = Wrap<LGap, T, LGap>;

// A list's comma, with the whitespace a list allows on each side kept as ranges, for the style.
pub type CommaSep<Before, After = Before> = Wrap<Ranged<Before>, StringEq!(","), Ranged<After>>;

// A comma between two present items: its offset, and the blanks that touch it on each side.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CommaAt {
    pub start: usize,
    pub before: usize,
    pub after: usize,
}

impl CommaAt {
    // None when a gap holds a line break: that is layout, not spacing.
    fn of(before: &str, start: usize, after: &str) -> Option<CommaAt> {
        let blank = |ch: &char| *ch == ' ' || *ch == '\t';
        (!before.contains('\n') && !after.contains('\n')).then(|| CommaAt {
            start,
            before: before.chars().rev().take_while(blank).count(),
            after: after.chars().take_while(blank).count(),
        })
    }

    pub fn at<B: Print, A: Print>(comma: &CommaSep<B, A>) -> Option<CommaAt> {
        let (before, after) = (comma.prefix.print(), comma.suffix.print());
        CommaAt::of(&before, comma.prefix.end, &after)
    }
}

// A list's commas, leaving out those next to an omitted item (`$lb(1,,3)`, `..Run(,x)`), which no
// spacing fits.
pub fn commas_of<T: Print, B: Print, A: Print>(list: &VecSep<T, CommaSep<B, A>>) -> Vec<CommaAt> {
    let empty_item = |i: usize| {
        let (prev, next) = (list.seps.get(i.wrapping_sub(1)), list.seps.get(i));
        match prev.zip(next) {
            Some((prev, next)) => next.prefix.start == prev.suffix.end,
            None => (list.items.get(i)).is_some_and(|item| item.print().is_empty()),
        }
    };
    (list.seps.iter().enumerate())
        .filter(|&(i, _)| !empty_item(i) && !empty_item(i + 1))
        .filter_map(|(_, comma)| CommaAt::at(comma))
        .collect()
}

type LGapX<T> = Prefix<Option<Raw<LGap1Enum>>, T>;

#[derive(Grammar)]
#[tygr(inline)]
pub struct SGap1X<T> {
    before: SGap1,
    it: T,
}

impl<T> Deref for SGap1X<T> {
    type Target = T;
    fn deref(&self) -> &Self::Target {
        &self.it
    }
}

pub type Paren<T> = Wrap<LParen, T, RParen>;

pub type Brace<T> = Wrap<StringEq!("{"), T, StringEq!("}")>;

pub type Ellipsis = StringEq!("...");
// `args...` ends its list (IRIS: ERROR #1010; #5559 in a class), except in `$ZF(-100)`.
pub type LastEllipsis<Rest = MGap> = (Ellipsis, FollowedBy<(Rest, StringEq!(")"))>);

#[derive(Grammar)]
pub enum MthArg<E = LastEllipsis> {
    ByRef {
        dot: StringEq!("."),
        target: SetTarget,
    },
    Expr {
        expr: Ranged<Expr>,
        expand: Option<E>,
    },
}

#[derive(Grammar)]
// The `:` may start a line of its own: `$select(cond ##continue\n : value, ...)`, and the same in
// a method body.
pub struct ExpColExp {
    pub e1: Ranged<Expr>,
    kw: MGapXMGap<StringEq!(":")>,
    pub e2: Ranged<Expr>,
}

pub type ColExp = Prefix<MGapXMGap<StringEq!(":")>, Ranged<Expr>>;

// The expression is parsed once and the `:expr` / `...` suffix decides the `FunArg` variant;
// trying `ExpColExp` and then `Expr` as separate alternatives re-parsed every argument, doubling
// the work at each nesting level.
#[derive(Grammar)]
pub enum FunArgSource<E = LastEllipsis> {
    ColonDefault(ColExp),
    Star {
        kw: StringEq!("*"),
        md: Option<StarMod>,
    },
    Expr {
        expr: Ranged<Expr>,
        tail: Option<Either<(MGapXMGap<StringEq!(":")>, Ranged<Expr>), E>>,
    },
    ByRef {
        dot: StringEq!("."),
        target: SetTarget,
    },
}

#[derive(Parse)]
#[tygr(inline, try_from_infallible = FunArgSource)]
pub enum FunArg {
    ColonNormal(ExpColExp),
    ColonDefault(ColExp),
    Star {
        kw: StringEq!("*"),
        md: Option<StarMod>,
    },
    Normal {
        expr: Expr,
        // `args...`, meaningful only where a method argument is expected.
        expand: Option<LastEllipsis>,
    },
    ByRef {
        dot: StringEq!("."),
        target: SetTarget,
    },
}

impl Print for FunArg {
    fn print_to(&self, buf: &mut String) {
        match self {
            FunArg::ColonNormal(x) => x.print_to(buf),
            FunArg::ColonDefault(x) => x.print_to(buf),
            FunArg::Star { kw, md } => {
                kw.print_to(buf);
                md.print_to(buf);
            }
            FunArg::Normal { expr, expand } => {
                expr.print_to(buf);
                expand.print_to(buf);
            }
            FunArg::ByRef { dot, target } => {
                dot.print_to(buf);
                target.print_to(buf);
            }
        }
    }
}

impl From<FunArgSource> for FunArg {
    fn from(value: FunArgSource) -> Self {
        match value {
            FunArgSource::ColonDefault(x) => FunArg::ColonDefault(x),
            FunArgSource::Star { kw, md } => FunArg::Star { kw, md },
            FunArgSource::Expr {
                expr,
                tail: Some(Either::Left((kw, e2))),
            } => FunArg::ColonNormal(ExpColExp { e1: expr, kw, e2 }),
            FunArgSource::Expr { expr, tail } => FunArg::Normal {
                expr: expr.into_inner(),
                expand: tail.and_then(Either::right),
            },
            FunArgSource::ByRef { dot, target } => FunArg::ByRef { dot, target },
        }
    }
}

#[derive(Grammar)]
pub struct StarMod {
    pub op: MGapXMGap<StarModOp>,
    pub e: Expr,
}

#[derive(Grammar)]
pub enum StarModOp {
    Add(StringEq!("+")),
    Sub(StringEq!("-")),
}

#[derive(Parse)]
#[tygr(try_from = Ranged<ExprOps<()>>)]
pub enum GetTarget {
    Var(Variable),
    Member {
        member: Prefix<StringEq!(".."), QuotableClassMemberName>,
        args: Option<Ranged<MthArgList>>,
    },
    Indirection(Ranged<Indirection>),
    Sub {
        base: Ranged<ExprOps<()>>,
        op: SufOp<QuotableClassMemberName>,
    },
    // A `$z...` system function standing for a reference, e.g. `$order($zobjval(...))`.
    Fun(Box<Prefix<StringEq!("$"), FunctionCall>>),
}

impl Print for GetTarget {
    fn print_to(&self, buf: &mut String) {
        match self {
            GetTarget::Var(base) => base.print_to(buf),
            GetTarget::Member { member, args } => {
                member.print_to(buf);
                args.print_to(buf);
            }
            GetTarget::Indirection(ind) => ind.print_to(buf),
            GetTarget::Sub { base, op } => {
                base.print_to(buf);
                op.print_to(buf);
            }
            GetTarget::Fun(call) => call.print_to(buf),
        }
    }
}

impl TryFrom<Ranged<ExprOps<()>>> for GetTarget {
    type Error = &'static str;

    fn try_from(value: Ranged<ExprOps<()>>) -> Result<Self, Self::Error> {
        let err = "name a variable, a property or an indirection";
        match value.into_inner() {
            ExprOps::Then { base, op } => {
                let op = SufOp {
                    mem: name_member(op.mem).ok_or(err)?,
                    args: op.args,
                };
                Ok(GetTarget::Sub { base: *base, op })
            }
            ExprOps::Base(base) => match *base {
                ParenedExpr::Normal(prefix) => match prefix.into_inner().into_inner() {
                    AtomicExpr::Variable(variable) => Ok(GetTarget::Var(variable)),
                    AtomicExpr::Member { member, args } => {
                        let member = name_member(member).ok_or(err)?;
                        Ok(GetTarget::Member { member, args })
                    }
                    AtomicExpr::Indirection(ind) => Ok(GetTarget::Indirection(ind)),
                    AtomicExpr::FunctionCall(call)
                        if call.print().to_ascii_lowercase().starts_with("$z") =>
                    {
                        Ok(GetTarget::Fun(Box::new(call)))
                    }
                    _ => Err(err),
                },
                ParenedExpr::Paren(..) => Err(err),
            },
        }
    }
}

/// `_name` or `_form!control`: an object of a Caché Direct client, the VisM control of a Visual
/// Basic form, called back to. IRIS compiles the form and, having no client, raises
/// `<_CALLBACK SYNTAX>` where it runs.
#[derive(Grammar)]
pub struct CacheDirectCallback {
    u: StringEq!("_"),
    obj: Identifier,
    sub: Option<Prefix<StringEq!("!"), Identifier>>,
}

#[derive(Parse)]
#[tygr(try_from = SetTargetSource)]
pub enum SetTarget {
    Var(Variable),
    Member {
        member: Prefix<StringEq!(".."), QuotableClassMemberName>,
        args: Option<Ranged<MthArgList>>,
    },
    Indirection(Ranged<Indirection>),
    Fun(SetTargetFun),
    Special(Ranged<SpecialVariable>),
    Sub {
        obj: Ranged<ExprOps<()>>,
        op: SufOp<QuotableClassMemberName>,
    },
    CacheDirectCallback(CacheDirectCallback),
}

// IRIS takes no settable function, special variable or literal as the name (measured), and for
// `$BIT` and `$MV` no property either.
#[derive(Grammar)]
pub enum SetTargetFun {
    Piece(SetCall<FnPiece, GetTarget, PieceRest>),
    Extract(SetCall<FnExtract, GetTarget, ExtractRest>),
    List(SetCall<FnList, GetTarget, ListPlainRest>),
    ListGet(ListGetForSet),
    ListBuild(ListBuildForSet),
    Bit(SetCall<FnBit, AllowIndirection<Variable>, More<ArgOf<Expr>>>),
    Vector(SetCall<FnVector, GetTarget, VectorRest>),
    WExtract(SetCall<FnWExtract, GetTarget, ExtractRest>),
    Property(PropertyCall),
    Sequence(SequenceCall),
    MV(SetCall<FnMV, AllowIndirection<Variable>, Vec<More<ArgOf<MVPosition>>>>),
    // `$zobjval(...)`, `$zobjmod(...)`: the undocumented object internals IRIS's own classes set.
    Undocumented(Prefix<FollowedBy<(ZObjName, StringEq!("("))>, UnknownFunctionCall>),
    // `$mvv(n)`, a MultiValue system value: IRIS's own classes assign it, undocumented as a target.
    Simple(Prefix<FollowedBy<(StringEqCI!("mvv"), StringEq!("("))>, SimpleFunctionCall>),
}

#[derive(Grammar)]
pub enum ZObjName {
    Val(StringEqCI!("zobjval")),
    Oid(StringEqCI!("zobjoid")),
    Mods(StringEqCI!("zobjmods")),
    Mod(StringEqCI!("zobjmod")),
}

// A settable function as a `Set` target, `$PIECE(name, ...)`: the name it changes, then the
// function's other arguments.
#[derive(Grammar)]
pub struct SetCall<Kw, Name, Rest> {
    pub kw: Ranged<Kw>,
    pub lp: LParen,
    pub name: ArgOf<Name>,
    pub rest: Rest,
    pub rp: RParen,
}

impl<Kw, Name, Rest> Deref for SetCall<Kw, Name, Rest> {
    type Target = Rest;
    fn deref(&self) -> &Rest {
        &self.rest
    }
}

// A settable function is read first: as a target its first argument is a name (for `$LISTGET`
// and `$LISTBUILD` every argument), not the expression the function reads.
#[derive(Grammar)]
pub enum SetTargetSource {
    Fun(Prefix<StringEq!("$"), SetTargetFun>),
    Expr(Ranged<ExprOps<()>>),
}

impl Print for SetTarget {
    fn print_to(&self, buf: &mut String) {
        match self {
            SetTarget::Var(base) => base.print_to(buf),
            SetTarget::Member { member, args } => {
                member.print_to(buf);
                args.print_to(buf);
            }
            SetTarget::Indirection(ind) => ind.print_to(buf),
            SetTarget::Fun(fun) => {
                buf.push('$');
                fun.print_to(buf);
            }
            SetTarget::Special(var) => {
                buf.push('$');
                var.print_to(buf);
            }
            SetTarget::CacheDirectCallback(callback) => callback.print_to(buf),
            SetTarget::Sub { obj: base, op } => {
                base.print_to(buf);
                op.print_to(buf);
            }
        }
    }
}

impl TryFrom<SetTargetSource> for SetTarget {
    type Error = &'static str;

    fn try_from(value: SetTargetSource) -> Result<Self, Self::Error> {
        let err = "be a variable, a property, an indirection or a settable function such as $PIECE";
        let value = match value {
            SetTargetSource::Fun(call) => return Ok(SetTarget::Fun(call.prefixed)),
            SetTargetSource::Expr(value) => value,
        };
        match value.into_inner() {
            ExprOps::Then { base, op } => {
                let op = SufOp {
                    mem: name_member(op.mem).ok_or(err)?,
                    args: op.args,
                };
                Ok(SetTarget::Sub { obj: *base, op })
            }
            ExprOps::Base(base) => match *base {
                ParenedExpr::Normal(prefix) => match prefix.into_inner().into_inner() {
                    AtomicExpr::Variable(variable) => Ok(SetTarget::Var(variable)),
                    AtomicExpr::Member { member, args } => {
                        let member = name_member(member).ok_or(err)?;
                        Ok(SetTarget::Member { member, args })
                    }
                    AtomicExpr::Indirection(ind) => Ok(SetTarget::Indirection(ind)),
                    AtomicExpr::SpecialVariable { var, .. } => Ok(SetTarget::Special(var)),
                    AtomicExpr::CacheDirectCallback(callback) => {
                        Ok(SetTarget::CacheDirectCallback(callback))
                    }
                    _ => Err(err),
                },
                ParenedExpr::Paren(..) => Err(err),
            },
        }
    }
}

impl SetTarget {
    pub fn as_variable(&self) -> Option<&Variable> {
        match self {
            SetTarget::Var(variable) => Some(variable),
            _ => None,
        }
    }
}

pub type PostCondition<E = ExpressionAfterColon> = Ranged<Prefix<StringEq!(":"), E>>;

pub type ArgumentPostCondition = PostCondition<ExpressionAfterArgument>;

#[derive(Grammar)]
pub struct GlobalRef {
    caret: StringEq!("^"),
    extension: Option<GlobalRefExtension>,
    name: Option<AllowMacro<GlobalVariableName>>,
}

#[derive(Grammar)]
pub struct ExtendedRoutineReference {
    caret: StringEq!("^"),
    pub extension: Option<GlobalRefExtension>,
    pub name: AllowIndirection<RoutineName>,
}

type BracketSafeExpr = Box<VecSep<OpsExpr, StringEq!("_")>>;

#[derive(Grammar)]
pub enum GlobalRefExtension {
    Normal(Wrap<StringEq!("|"), Option<VecSep<Expr, StringEq!(",")>>, StringEq!("|")>),
    Bracket(Wrap<StringEq!("["), Option<VecSep<BracketSafeExpr, StringEq!(",")>>, StringEq!("]")>),
}

type SubscriptList = ParenList<Ranged<Expr>>;

#[derive(Grammar)]
pub struct GlobalReference {
    pub global: GlobalRef,
    pub subs: Option<SubscriptList>,
}

#[derive(Grammar)]
#[tygr(inline)]
// The name may be a property or a method's value: `@obj.Name@(sub)`.
pub struct Indirection {
    pub at: StringEq!("@"),
    pub expr: Box<Ranged<ExprOps<()>>>,
    pub subscript_indirection: Option<Prefix<StringEq!("@"), SubscriptList>>,
}

#[derive(Grammar)]
#[tygr(inline)]
pub enum AllowIndirection<T> {
    Plain(T),
    Indirection(Ranged<Box<Indirection>>),
}

// Dynamic Abstract Object
#[derive(Grammar)]
pub enum DAO {
    Obj {
        open: LBrace,
        content: MGapXMGap<Option<VecSep<DAOBind, CommaSep<MGap>>>>,
        close: RBrace,
    },
    Arr {
        open: LBracket,
        content: MGapXMGap<Option<VecSep<Ranged<DAOElem>, CommaSep<MGap>>>>,
        close: RBracket,
    },
}

#[derive(Grammar)]
pub enum DAOElem {
    DAO(Box<Ranged<DAO>>),
    True(StringEq!("true")),
    False(StringEq!("false")),
    Null(StringEq!("null")),
    Str(JSONString),
    Num(Option<StringEq!("-")>, Number),
    OS {
        open: LParen,
        content: MGapXMGap<Ranged<Expr>>,
        close: RParen,
    },
}

#[derive(Grammar)]
pub struct DAOBind {
    pub key: JSONString,
    pub colon: MGapXMGap<StringEq!(":")>,
    pub value: Ranged<DAOElem>,
}

// A JSON string: backslash escapes and no doubled quotes, as JSON spells it ("any valid JSON
// literal string is also a valid ObjectScript expression").
#[derive(Grammar)]
pub struct JSONString(Wrap<DQ, Raw<Vec<JSONStringUnit>>, DQ>);

#[derive(Grammar)]
#[tygr(inline)]
pub enum JSONStringUnit {
    Escape(BS, IsNotNL),
    Plain(IsNotDQOrBSOrNL),
}

char_class!(pub IsNotDQOrBSOrNL, "not_doublequote_backslash_or_newline", |ch| !matches!(
    ch,
    '"' | '\\' | '\n' | '\r'
));

#[derive(Grammar)]
#[tygr(inline)]
pub enum AllowMacro<T> {
    Plain(T),
    Macro(Box<MacroCall>),
}

#[derive(Grammar)]
pub enum MemberRef {
    Parameter {
        hash: StringEqCI!("#"),
        id: ClassMemberName,
    },
    Normal {
        id: QuotableClassMemberName,
    },
}

impl MemberRef {
    pub fn id(&self) -> String {
        match self {
            MemberRef::Parameter { id, .. } => id.print(),
            MemberRef::Normal { id } => id.name(),
        }
    }

    // A `#`-prefixed reference (`..#Foo`, `##class(X).#Foo`) targets a class `Parameter`,
    // which lives in a separate namespace from properties/methods/etc.
    pub fn is_parameter(&self) -> bool {
        matches!(self, MemberRef::Parameter { .. })
    }
}

pub type Field = Prefix<StringEq!("."), Ranged<MemberRef>>;

// The member a name ends in: a class parameter is a constant and names nothing.
fn name_member<Dots>(
    member: Prefix<Dots, Ranged<MemberRef>>,
) -> Option<Prefix<Dots, QuotableClassMemberName>> {
    match member.prefixed.into_inner() {
        MemberRef::Normal { id } => Some(Prefix::new(member.prefix, id)),
        MemberRef::Parameter { .. } => None,
    }
}

// A type's class: a class name (`This` among them, for the receiver's class) or a class
// parameter's value `..#NAME`. IRIS takes only the first; ascot's declarations use the others.
#[derive(Grammar)]
pub enum SignatureType {
    Class(ClassName),
    Parameter(StringEq!("..#"), ClassMemberName),
}

#[derive(Grammar)]
pub enum CastReceiver {
    This(StringEq!("$"), StringEqCI!("this")),
    Local(LocalVariableName),
    // `##class(C)($this).M()`: IRIS compiles the parenthesized receiver too.
    Parenthesized(Ranged<Paren<Box<CastReceiver>>>),
}

#[derive(Grammar)]
#[tygr(inline)]
pub struct SufOp<Member = Ranged<MemberRef>> {
    pub mem: Prefix<StringEq!("."), Member>,
    pub args: Option<Ranged<MthArgList>>,
}

type Pattern = Vec<AllowMacro<AllowIndirection<PatternElement>>>;

#[derive(Grammar)]
pub struct PatternElement {
    pub count: PatternCount,
    pub item: PatternItem,
}

#[derive(Grammar)]
pub enum PatternCount {
    Range {
        min: Option<Digits>,
        dot: StringEq!("."),
        max: Option<Digits>,
    },
    Exact(Digits),
}

#[derive(Grammar)]
pub enum PatternItem {
    Literal(OSString),
    Codes(Vec1<PatternCode>),
    Alter(Box<Paren<VecSep<Pattern, StringEq!(",")>>>),
}

#[derive(Grammar)]
pub enum PatternCode {
    Alpha(StringEqCI!("A")),                    // Alphabetic (upper + lower)
    Uppercase(StringEqCI!("U")),                // Uppercase
    Lowercase(StringEqCI!("L")),                // Lowercase
    Numeric(StringEqCI!("N")),                  // Numeric (0-9)
    Punctuation(StringEqCI!("P")),              // Punctuation
    Control(StringEqCI!("C")),                  // Control characters
    Everything(StringEqCI!("E")),               // Any character
    Cyrillic(StringEqCI!("R")),                 // Cyrillic alphabetic (Russian locale)
    CyrillicUpper(StringEqCI!("B")),            // Cyrillic uppercase (Russian locale)
    CyrillicLower(StringEqCI!("M")),            // Cyrillic lowercase (Russian locale)
    FullWidth(StringEqCI!("ZFWCHARZ")),         // Japanese ZENKAKU full-width characters
    HalfWidthKatakana(StringEqCI!("ZHWKATAZ")), // Japanese half-width Katakana characters
}

#[derive(Grammar)]
#[tygr(inline)]
pub enum PrefixOperator {
    Not(StringEq!("'")),
    Minus(StringEq!("-")),
    Plus(StringEq!("+")),
}

pub struct NotFirstNonWhitespace;

impl Parse for NotFirstNonWhitespace {
    type First = <() as Parse>::First;

    fn parse_at<S: Success, L: Level>(
        input: &str,
        pos: usize,
        _state: State<L>,
    ) -> Option<(S::Output<Self>, usize)> {
        let before = input.get(..pos)?;
        let line_start = before.rfind('\n').map(|i| i + 1).unwrap_or(0);
        if input.get(line_start..pos)?.chars().all(char::is_whitespace) {
            None
        } else {
            Some((S::output(|| Self), pos))
        }
    }

    fn to_bnf() -> bnf::Expr {
        bnf::Expr::empty()
    }

    fn visit_rules(_rules: &mut bnf::Rules) {}
}

impl Print for NotFirstNonWhitespace {
    fn print_to(&self, _buf: &mut String) {}
}

#[derive(Grammar)]
pub enum Operator {
    Eq(StringEq!("=")),
    Ne(StringEq!("'=")),
    Le(StringEq!("<=")),
    Lt(StringEq!("<")),
    Ge(StringEq!(">=")),
    Gt(StringEq!(">")),
    Ng(StringEq!("'>")),
    Nl(StringEq!("'<")),
    LO(StringEq!("||")),
    LA(StringEq!("&&")),
    // `&` not starting an embedded SQL/HTML/JS block.
    And(
        StringEq!("&"),
        NotFollowedBy<
            Either<
                StringEqCI!("html<"),
                Either<StringEqCI!("js<"), Either<StringEqCI!("javascript<"), StringEqCI!("sql(")>>,
            >,
        >,
    ),
    NAnd(StringEq!("'&")),
    Or(StringEq!("!")),
    NOr(StringEq!("'!")),
    Add(StringEq!("+")),
    Sub(StringEq!("-")),
    Pow(StringEq!("**")),
    Mul(StringEq!("*")),
    // `/` not starting a `//` line comment.
    Div(StringEq!("/"), NotFollowedBy<StringEq!("/")>),
    IntDiv(StringEq!("\\")),
    Mod(NotFirstNonWhitespace, StringEq!("#")),
    Concat(StringEq!("_")),
    Contains(StringEq!("[")),
    NotContains(StringEq!("'[")),
    SortsAfter(StringEq!("]]")),
    Follows(StringEq!("]")),
    NotSortsAfter(StringEq!("']]")),
    NotFollows(StringEq!("']")),
}

#[derive(Grammar)]
#[tygr(inline)]
pub struct MatchOp {
    not: Option<StringEq!("'")>,
    sym: StringEq!("?"),
}

#[derive(Grammar)]
#[tygr(inline)]
pub enum InfixOperation<BetweenInfix> {
    Other {
        op: Wrap<BetweenInfix, Operator, MGap>,
        rhs: Ranged<OpsExpr<()>>,
    },
    Match {
        op: Wrap<BetweenInfix, MatchOp, MGap>,
        rhs: Pattern,
    },
}

#[derive(Grammar)]
pub struct MultiSetTarget {
    pub open: LParen,
    pub targets: MGapXMGap<VecSep<SetTarget, CommaSep<SGap, MGap>>>,
    pub close: RParen,
}

#[derive(Grammar)]
pub enum AssignTarget {
    Single(SetTarget),
    Multi(MultiSetTarget),
}

#[derive(Grammar)]
pub struct SetArgument {
    pub target: Ranged<AssignTarget>,
    pub eq: LGapXLGap<StringEq!("=")>,
    pub value: Ranged<Expr>,
}

// A command or function name: its documented spelling and abbreviation.
pub trait Keyword: Grammar {
    const KIND: KeywordKind;
    const FULL: &'static str;
    const ABBR: Option<&'static str>;
}

// IRIS reads a name to its last letter: `ZPM` is not `ZP`, nor `$ZVERNUM` `$ZV`.
type Name<T> = (T, NotFollowedBy<IsAlphabetic>);

macro_rules! keywords {
    ($kind:ident, $names:ident [$($extra:literal),*]; $($name:ident: $full:literal $(/ $abbr:literal $(not before $next:ty)?)?;)*) => {
        $(
            #[derive(Grammar)]
            #[tygr(inline)]
            pub enum $name {
                Full(Name<StringEqCI!($full)>),
                $(Abbr(Name<StringEqCI!($abbr)> $(, NotFollowedBy<$next>)?),)?
            }

            impl Keyword for $name {
                const KIND: KeywordKind = KeywordKind::$kind;
                const FULL: &'static str = $full;
                const ABBR: Option<&'static str> = keywords!(@abbr $($abbr)?);
            }
        )*

        // Each name with its abbreviation.
        pub const $names: &[(&str, Option<&str>)] =
            &[$(($full, keywords!(@abbr $($abbr)?)),)* $(($extra, None)),*];
    };
    (@abbr) => { None };
    (@abbr $abbr:literal) => { Some($abbr) };
}

// `COMMAND_NAMES` is every command's full name, for `UnknownCommand`'s error message. `#Dim` is
// included even though it itself never reaches `UnknownCommand` (it starts with `#`, not a
// letter): a user who drops the `#` and just writes `Dim` produces a plain alphabetic word that
// *does* land here, and `#Dim` is the useful suggestion for that typo. The
// `&sql(`/`##sql`/`&html<`/`&js<` markers are left out for now.
keywords! {
    Command, COMMAND_NAMES ["H", "#Dim"];
    KwDo: "Do" / "D";
    KwIf: "If" / "I";
    KwElseIf: "ElseIf";
    // IRIS refuses `E {`, but compiles a bare `E` on the line before `Label(a) {`.
    KwElse: "Else" / "E" not before (MGap, StringEq!("{"));
    KwWhile: "While";
    KwFor: "For" / "F";
    KwGoto: "GoTo" / "G";
    KwBreak: "Break" / "B";
    KwQuit: "Quit" / "Q";
    KwZQuit: "ZQuit" / "Zq";
    KwReturn: "Return" / "Ret";
    KwContinue: "Continue";
    KwSet: "Set" / "S";
    KwKill: "Kill" / "K";
    KwNew: "New" / "N";
    KwMerge: "Merge" / "M";
    KwTry: "Try";
    KwCatch: "Catch";
    KwThrow: "Throw";
    KwZTrap: "ZTrap" / "Zt";
    KwZZDump: "ZZDump";
    KwWrite: "Write" / "W";
    KwRead: "Read" / "R";
    KwOpen: "Open" / "O";
    KwClose: "Close" / "C";
    KwUse: "Use" / "U";
    KwLock: "Lock" / "L";
    KwHalt: "Halt";
    KwHang: "Hang";
    KwJob: "Job" / "J";
    KwTStart: "TStart" / "Ts";
    KwTCommit: "TCommit" / "Tc";
    KwTRollback: "TRollback" / "Tro";
    KwZWrite: "ZWrite" / "Zw";
    KwZKill: "ZKill" / "Zk";
    KwZNspace: "ZNspace" / "Zn";
    KwXecute: "Xecute" / "X";
    KwView: "View" / "V";
    KwZPrint: "ZPrint" / "Zp";
    KwPrint: "Print" / "P";
    KwZBreak: "ZBreak" / "Zb";
    KwMVPrint: "MVPrint" / "MVP";
    KwMVCrt: "MVCrt" / "MVC";
}

// Every hand-written function's name (those in `SIMPLE_FUNCTIONS` are spelled there).
keywords! {
    Function, FUNCTION_KEYWORDS [];
    FnBit: "Bit";
    FnBitCount: "BitCount";
    FnBitFind: "BitFind";
    FnBitLogic: "BitLogic";
    FnCase: "Case";
    FnChange: "Change";
    FnChar: "Char" / "C";
    FnClassMethod: "ClassMethod";
    FnClassName: "ClassName";
    FnCompile: "Compile";
    FnData: "Data" / "D";
    FnDecimal: "Decimal";
    FnDouble: "Double";
    FnExtract: "Extract" / "E";
    FnFNumber: "FNumber" / "FN";
    FnGet: "Get" / "G";
    FnIncrement: "Increment" / "I";
    FnIsObject: "IsObject" / "ISO";
    FnLength: "Length" / "L";
    FnList: "List" / "LI";
    FnListBuild: "ListBuild" / "LB";
    FnListData: "ListData" / "LD";
    FnListGet: "ListGet" / "LG";
    FnListNext: "ListNext";
    FnListUpdate: "ListUpdate" / "LU";
    FnLocate: "Locate";
    FnMethod: "Method";
    FnMV: "MV";
    FnName: "Name" / "NA";
    FnNext: "Next" / "N";
    FnOrder: "Order" / "O";
    FnParameter: "Parameter";
    FnPiece: "Piece" / "P";
    FnPrefetchOff: "PrefetchOff";
    FnPrefetchOn: "PrefetchOn";
    FnProperty: "Property";
    FnQuery: "Query" / "Q";
    FnSelect: "Select" / "S";
    FnSequence: "Sequence" / "SEQ";
    FnSortBegin: "SortBegin";
    FnSortEnd: "SortEnd";
    FnText: "Text" / "T";
    FnVector: "Vector" / "VE";
    FnVectorDefined: "VectorDefined" / "VD";
    FnVectorOp: "VectorOp" / "VOP";
    FnWChar: "WChar" / "WC";
    FnWExtract: "WExtract" / "WE";
    FnXecute: "Xecute";
    FnZDate: "ZDate" / "ZD";
    FnZDateH: "ZDateH" / "ZDH";
    FnZDateTime: "ZDateTime" / "ZDT";
    FnZDateTimeH: "ZDateTimeH" / "ZDTH";
    FnZF: "ZF";
    FnZIncrement: "ZIncrement" / "ZINCR";
    FnZObjClass: "ZObjClass";
    FnZObjClassMethod: "ZObjClassMethod";
    FnZObjMethod: "ZObjMethod";
    FnZObjProperty: "ZObjProperty";
    FnZObjRef: "ZObjRef";
    FnZOrder: "ZOrder" / "ZO";
    FnZPrevious: "ZPrevious" / "ZP";
    FnZStrip: "ZStrip";
    FnZTime: "ZTime" / "ZT";
    FnZTimeH: "ZTimeH" / "ZTH";
    FnZUtil: "ZUtil" / "ZU";
}

// `H` alone halts; with an argument it hangs -- so only `HCommand` knows its full name.
pub type KwH = StringEqCI!("H");

// One command keyword as written in the source.
pub struct KeywordUse {
    pub kind: KeywordKind,
    pub start: usize,
    pub text: String,
    pub full: &'static str,
    pub abbr: Option<&'static str>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum KeywordKind {
    Command,
    // An intrinsic function's name, without its `$`.
    Function,
    // A system variable's name, without its `$`.
    Variable,
}

impl std::fmt::Display for KeywordKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            KeywordKind::Command => "Command keyword",
            KeywordKind::Function => "Function",
            KeywordKind::Variable => "System variable",
        })
    }
}

impl KeywordUse {
    fn of<K: Keyword>(kw: &K, start: usize) -> Self {
        KeywordUse {
            kind: K::KIND,
            start,
            text: kw.print(),
            full: K::FULL,
            abbr: K::ABBR,
        }
    }
}

// A keyword as written, with where it starts.
pub trait Spelled {
    fn spelled(&self) -> KeywordUse;
}

impl<K: Keyword> Spelled for Ranged<K> {
    fn spelled(&self) -> KeywordUse {
        KeywordUse::of(&**self, self.start)
    }
}

impl<A: Spelled, B: Spelled> Spelled for Either<A, B> {
    fn spelled(&self) -> KeywordUse {
        match self {
            Either::Left(a) => a.spelled(),
            Either::Right(b) => b.spelled(),
        }
    }
}

// What every kind of command exposes, so a check over commands as such (keyword style,
// postconditionals, ...) needs no knowledge of the individual kinds.
pub trait CommandLike {
    // The keywords this command spells out, given where the command itself starts.
    fn keywords(&self, start: usize) -> Vec<KeywordUse>;

    fn postcondition(&self) -> Option<&PostCondition> {
        None
    }
}

#[derive(Grammar)]
pub enum CatchTarget {
    NoWrap(Ranged<Variable>),
    Wrap(Paren<Ranged<Variable>>),
}

impl Deref for CatchTarget {
    type Target = Ranged<Variable>;

    fn deref(&self) -> &Self::Target {
        match self {
            CatchTarget::NoWrap(macro_or_variable) => macro_or_variable,
            CatchTarget::Wrap(wrap) => wrap.deref(),
        }
    }
}

#[derive(Grammar)]
pub enum MergeArgument {
    Pair {
        target: SetTarget,
        eq: LGapXLGap<StringEq!("=")>,
        source: Ranged<GetTarget>,
    },
    // `Merge @x`: argument indirection, `x` holding the whole `target=source` (documented).
    Indirect(Ranged<Box<Indirection>>),
}

#[derive(Grammar)]
pub struct DoArgument {
    pub entry_ref: DoTarget,
    pub pc: Option<ArgumentPostCondition>,
}

// What `Do` runs: an entry reference, or `$Case(x, value:entry, ..., :entry)` choosing one, each
// value a `Do` argument (documented for `$CASE`); or a macro call left unexpanded, undefined or
// compile-time, which stands for one.
#[derive(Grammar)]
pub enum DoTarget {
    // Before `Plain`: `$Case(x, v:..M(), ...)` also reads as one expression whose arms are calls,
    // and then `..M()` is asked for a value it doesn't return.
    Case(DoCase),
    Plain(Ranged<EntryRefAndArgs>),
    Macro(Ranged<MacroCall>),
}

#[derive(Grammar)]
pub struct DoCase {
    pub dollar: StringEq!("$"),
    pub kw: Ranged<FnCase>,
    pub open: LParen,
    pub target: ArgOf<Expr>,
    pub arms: Vec<More<ArgOf<DoCaseArm>>>,
    pub close: RParen,
}

#[derive(Grammar)]
pub struct DoCaseArm {
    pub case: Option<Ranged<Expr>>,
    pub colon: MGapXMGap<StringEq!(":")>,
    pub entry_ref: Ranged<EntryRefAndArgs>,
}

#[derive(Grammar)]
pub struct GoToArg {
    pub location: AllowCase<Location>,
    pub pc: Option<ArgumentPostCondition>,
}

#[derive(Grammar)]
pub enum AllowCase<T> {
    Plain(T),
    Case(StringEq!("$"), Ranged<FnCase>, FunArgList),
}

#[derive(Grammar)]
pub struct Location(pub AllowIndirection<Ranged<LegacyEntryRef>>);

#[derive(Parse)]
#[tygr(try_from = ExprOps<()>)]
pub enum MethodOrFuncCallExpr {
    /// A receiver expression whose last suffix op is a call.
    Method {
        obj: Ranged<ExprOps<()>>,
        mem: Field,
        args: Ranged<MthArgList>,
    },
    /// A `..member(args)` self-call — unlike `Method`, there's no separate receiver: `..member`
    /// is itself a complete atom, with the call args attaching directly to it.
    SelfMethod {
        member: Prefix<StringEq!(".."), Ranged<MemberRef>>,
        args: Ranged<MthArgList>,
    },
    /// A `##super(args)` call — same shape as `SelfMethod`, but calling the superclass's
    /// version of the enclosing method instead of a named member.
    Super(Prefix<StringEqCI!("##super"), Ranged<MthArgList>>),
    /// A bare `$`-prefixed function call atom.
    Function(Prefix<StringEq!("$"), FunctionCall>),
}

impl Print for MethodOrFuncCallExpr {
    fn print_to(&self, buf: &mut String) {
        match self {
            Self::Method { obj, mem, args } => {
                obj.print_to(buf);
                mem.print_to(buf);
                args.print_to(buf);
            }
            Self::SelfMethod { member, args } => {
                member.print_to(buf);
                args.print_to(buf);
            }
            Self::Super(sup) => sup.print_to(buf),
            Self::Function(call) => call.print_to(buf),
        }
    }
}

impl TryFrom<ExprOps<()>> for MethodOrFuncCallExpr {
    type Error = &'static str;

    fn try_from(value: ExprOps<()>) -> Result<Self, Self::Error> {
        let err = "be a method or function call, not a value";
        match value {
            ExprOps::Then {
                base,
                op: SufOp { mem, args },
            } => {
                let args = args.ok_or(err)?;
                Ok(Self::Method {
                    obj: *base,
                    mem,
                    args,
                })
            }
            ExprOps::Base(base) => match *base {
                ParenedExpr::Normal(prefix) => match prefix.into_inner().into_inner() {
                    AtomicExpr::FunctionCall(call) => Ok(Self::Function(call)),
                    AtomicExpr::Member { member, args } => Ok(Self::SelfMethod {
                        member,
                        args: args.ok_or(err)?,
                    }),
                    AtomicExpr::Super(sup) => Ok(Self::Super(sup)),
                    _ => Err(err),
                },
                ParenedExpr::Paren(..) => Err(err),
            },
        }
    }
}

#[derive(Grammar)]
pub enum EntryRefAndArgs {
    Expression(MethodOrFuncCallExpr),
    Legacy {
        proc: Ranged<LegacyEntryRef>,
        args: Option<MthArgList>,
    },
}

#[derive(Grammar)]
pub enum LegacyEntryRef {
    Label(LabelOffsetRoutine),
    Routine(ExtendedRoutineReference),
}

#[derive(Grammar)]
pub struct LabelOffsetRoutine {
    pub label: Ranged<AllowIndirection<Label>>,
    pub offset: Option<Prefix<StringEq!("+"), Ranged<Expr>>>,
    pub routine: Option<ExtendedRoutineReference>,
}

pub type MacroCall = Prefix<StringEq!("$$$"), MacroCallStruct>;

// `$$$Name (args)` is tolerated: a parameterless macro that keeps its argument list hands them
// on to its body, and a body defined with a trailing space puts one there.
#[derive(Grammar, Clone)]
pub struct MacroCallStruct {
    pub name: MacroName,
    pub args: Option<Prefix<StringOf<IsSpaceOrTab>, MacroArgList>>,
}

char_class!(pub IsMacroArgSafe, "any but comma or paren", |ch| !matches!(
    ch,
    ',' | '(' | ')' | '"'
));

pub type MacroArgList =
    Wrap<StringEq!("("), VecSep<Ranged<MacroArg>, StringEq!(",")>, StringEq!(")")>;
pub type MacroArg = Vec<MacroArgUnit>;

#[derive(Grammar, Clone)]
pub enum MacroArgUnit {
    Any(StringOf1<IsMacroArgSafe>),
    Str(OSString),
    List(MacroArgList),
}

#[derive(Grammar)]
pub struct ZKillTarget {
    pub var: AllowIndirection<Variable>,
    // `zkill x:2`, or `x: 2` but not `x :2`: IRIS compiles the suffix, which the document doesn't
    // have.
    pub level: Option<(StringEq!(":"), SGap, Ranged<Expr>)>,
}

#[derive(Grammar)]
pub enum ViewArgument {
    Full {
        offset: Expr,
        mode: Prefix<SGapXMGap<StringEq!(":")>, Expr>,
        length: Prefix<SGapXMGap<StringEq!(":")>, Expr>,
        new_value: Option<Prefix<SGapXMGap<StringEq!(":")>, Expr>>,
    },
    Block(Expr),
}

#[derive(Grammar)]
pub enum NewArgument {
    Single(AllowMacro<AllowIndirection<NewTarget>>),
    Except(Paren<VecSep<AllowMacro<AllowIndirection<NewTarget>>, CommaSep<MGap>>>),
}

#[derive(Grammar)]
pub enum NewTarget {
    Normal(LocalVariableName),
    Special(Prefix<StringEq!("$"), Ranged<SpecialVariable>>),
}

#[derive(Grammar)]
pub enum KillArgument {
    Single(Ranged<SetTarget>),
    Except(Paren<VecSep<Ranged<SetTarget>, CommaSep<MGap>>>),
}

#[derive(Parse)]
#[tygr(inline, try_from_infallible = IfBranchesSource)]
pub struct IfBranches {
    pub thn: Ranged<Block>,
    pub eifs: Vec<LGapX<ElseIfBranch>>,
    pub els: Option<LGapX<ElseBranch>>,
}

// Measured: only a block in braces is continued by an `ElseIf`; after commands on the `If`'s line,
// IRIS refuses one (#1026).
#[derive(Grammar)]
#[tygr(inline)]
pub enum IfBranchesSource {
    Braces(
        Ranged<CurryBlock>,
        Vec<LGapX<ElseIfBranch>>,
        Option<LGapX<ElseBranch>>,
    ),
    Line(Ranged<Block>, Option<LGapX<ElseBranch>>),
}

impl Print for IfBranches {
    fn print_to(&self, buf: &mut String) {
        self.thn.print_to(buf);
        self.eifs.print_to(buf);
        self.els.print_to(buf);
    }
}

impl From<IfBranchesSource> for IfBranches {
    fn from(source: IfBranchesSource) -> Self {
        let (thn, eifs, els) = match source {
            IfBranchesSource::Braces(thn, eifs, els) => (thn.map(Block::Curry), eifs, els),
            IfBranchesSource::Line(thn, els) => (thn, vec![], els),
        };
        IfBranches { thn, eifs, els }
    }
}

#[derive(Grammar)]
pub enum JobArgument {
    ClassMethod(
        StringEqCI!("##class"),
        Paren<QuotableClassName>,
        Field,
        MthArgList,
        Option<LocalJobAnnotation>,
    ),
    InstanceMethod(
        StringEq!(".."),
        ClassMemberName,
        MthArgList,
        Option<LocalJobAnnotation>,
    ),
    DollarClassMethod(
        StringEqCI!("$CLASSMETHOD"),
        MthArgList,
        Option<LocalJobAnnotation>,
    ),
    RoutineWithLocation(
        LegacyEntryRef,
        Option<MthArgList>,
        JobLocation,
        Option<LocalJobAnnotation>,
    ),
    RoutineLocal(
        LegacyEntryRef,
        Option<MthArgList>,
        Option<LocalJobAnnotation>,
    ),
}

#[derive(Grammar)]
pub enum JobLocation {
    Brackets(
        StringEq!("["),
        VecSep<Option<BracketSafeExpr>, StringEq!(",")>,
        StringEq!("]"),
    ),
    Bars(StringEq!("|"), Expr, StringEq!("|")),
}

#[derive(Grammar)]
#[tygr(inline)]
pub struct LocalJobAnnotation {
    // The document (RCOS_cjob) requires the parentheses, but %SYS.Audit passes a bare namespace
    // and IRIS takes it, so that parses too and is reported as undocumented syntax.
    pub process_params:
        Prefix<StringEq!(":"), Option<AllowMacro<Either<Paren<JobProcessParams>, Ranged<Expr>>>>>,
    pub timeout: Option<Prefix<StringEq!(":"), Expr>>,
}

type JobProcessParams = VecSep<Option<Expr>, StringEq!(":")>;

#[derive(Grammar)]
// A `#dim` line IRIS splits at its first `=`, so a type's parameters, `(MAXLEN=5)`, make it a
// `Set` that fails: the type takes none.
pub enum DimType {
    ListOf(
        StringEqCI!("List"),
        Space1,
        StringEqCI!("Of"),
        Space1,
        SignatureType,
    ),
    ArrayOf(
        StringEqCI!("Array"),
        Space1,
        StringEqCI!("Of"),
        Space1,
        SignatureType,
    ),
    Simple(SignatureType),
}

#[derive(Grammar)]
pub struct ForIterator {
    pub var: Ranged<Variable>,
    pub eq: SGapXMGap<StringEq!("=")>,
    pub specs: VecSep<ForSpec, CommaSep<SGap, MGap>>,
}

#[derive(Grammar)]
pub enum ForSpec {
    Range {
        start: Ranged<Expr>,
        increment: Prefix<SGapXMGap<StringEq!(":")>, Ranged<Expr>>,
        end: Option<Prefix<SGapXMGap<StringEq!(":")>, Ranged<Expr>>>,
    },
    Value(Ranged<Expr>),
}

#[derive(Grammar)]
pub enum WriteArg {
    Expr(Ranged<Expr>),
    Fmts(Vec1<WriteFChar>),
    Dev {
        sym: StringEq!("*-"),
        val: Ranged<Expr>,
    },
    Char {
        sym: StringEq!("*"),
        val: Ranged<Expr>,
    },
}

#[derive(Grammar)]
pub enum WriteFChar {
    NewLine(StringEq!("!")),
    FormFeed(StringEq!("#")),
    // `write ? 5`: IRIS takes a space before the column.
    Tab(StringEq!("?"), SGap, Ranged<Expr>),
    Mnemonic {
        slash: StringEq!("/"),
        name: LocalVariableName,
        params: Option<ParenList<Ranged<Expr>>>,
    },
}

#[derive(Grammar)]
pub enum ReadFChar {
    NewLine(StringEq!("!")),
    FormFeed(StringEq!("#")),
    Tab(StringEq!("?"), Ranged<Expr>),
}

#[derive(Grammar)]
pub enum ReadArg {
    Prompt(OSString),
    Var(
        Option<StringEq!("*")>,
        Ranged<SetTarget>,
        Option<ReadMaxLen>,
        Option<ReadTimeout>,
    ),
    FChars(Vec1<ReadFChar>),
}

#[derive(Grammar)]
pub struct OpenArg {
    pub device: Expr,
    pub parameters: Option<Prefix<StringEq!(":"), Either<Paren<IOParameters>, IOParameter>>>,
    pub timeout: Option<Prefix<StringEq!(":"), Option<Expr>>>,
    pub mnespace: Option<Prefix<StringEq!(":"), Expr>>,
}

// IRIS takes a gap only beside a value, not beside a `/KEY` or an omitted parameter.
pub type IOParameters = MGapXMGap<VecSep<IOParameter, MGapXMGap<StringEq!(":")>>>;

#[derive(Grammar)]
pub struct IOParameter<Val = VecSep<Expr, StringEq!(",")>> {
    pub key: Option<(StringEq!("/"), Identifier)>,
    pub eq: Option<StringEq!("=")>,
    // `/args="-c","%U:%G",File`: a list for a parameter that takes one.
    pub val: Option<Val>,
    pub ddd: Option<StringEq!("...")>,
}

#[derive(Grammar)]
pub struct UseArg {
    pub device: Expr,
    pub parameters:
        Option<Prefix<StringEq!(":"), Option<Either<Paren<IOParameters>, IOParameter>>>>,
    pub mnespace: Option<Prefix<StringEq!(":"), Expr>>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn use_arg() {
        let _ = UseArg::parse("IO:/MAR=IOMS").expect("Ok");
    }
}

#[derive(Grammar)]
pub struct CloseArg {
    pub device: Expr,
    pub parameters: Option<Prefix<StringEq!(":"), CloseParameters>>,
}

#[derive(Grammar)]
pub enum CloseParameters {
    Many(Paren<IOParameters>),
    One(IOParameter<Expr>),
}

#[derive(Grammar)]
pub struct ReadMaxLen {
    hash: StringEq!("#"),
    pub len: Expr,
}

#[derive(Grammar)]
pub struct ReadTimeout {
    pub colon: StringEq!(":"),
    pub timeout: Expr,
}

#[derive(Grammar, Clone)]
pub enum PlusMinus {
    Plus(StringEq!("+")),
    Minus(StringEq!("-")),
}

#[derive(Grammar)]
pub struct LockArg {
    plus_minus: Option<PlusMinus>,
    pub lock_entry: AllowMacro<LockEntry>,
}

#[derive(Grammar)]
pub enum LockEntry {
    One(AllowIndirection<LockNameType>),
    Many {
        open: StringEq!("("),
        // IRIS takes no gap after this comma, and before it only after a lock type (`a#"S" ,b`).
        entries: VecSep<AllowIndirection<LockNameType>, Prefix<SGap, StringEq!(",")>>,
        close: StringEq!(")"),
    },
}

type LockName = AllowMacro<Variable>;

#[derive(Grammar)]
pub struct LockNameType {
    pub n: AllowIndirection<LockName>,
    pub t: Option<Prefix<StringEq!("#"), Expr>>,
}

// A braced block after a command, `Gap` the whitespace the command allows before the `{`.
#[derive(Parse)]
pub struct CurryBlock<Gap = BGap> {
    // It starts where the command's own text ended.
    pub gap: Ranged<Gap>,
    pub block: Box<Ranged<Brace<Box<ProcedureBody>>>>,
}

impl<Gap: Print> Print for CurryBlock<Gap> {
    fn print_to(&self, buf: &mut String) {
        self.gap.print_to(buf);
        self.block.print_to(buf);
        // What follows the block is on a line of the command's own depth.
        continued(|c| c.line = 0);
    }
}

impl<Gap> Deref for CurryBlock<Gap> {
    type Target = Ranged<Brace<Box<ProcedureBody>>>;

    fn deref(&self) -> &Self::Target {
        &self.block
    }
}

#[derive(Grammar)]
pub enum Block {
    Curry(CurryBlock),
    Command(SGap1X<VecSep<Ranged<Command>, SGap1>>),
}

#[derive(Grammar)]
pub struct ElseIfBranch {
    pub kw: Ranged<KwElseIf>,
    pub cnds: ElseIfConditions,
    pub thn: Ranged<Block>,
}

#[derive(Grammar)]
pub struct ElseBranch {
    pub kw: Ranged<KwElse>,
    pub body: Option<Ranged<Block>>,
}

#[derive(Grammar)]
pub enum SpecialVariable {
    DEVICE(Name<Either<StringEqCI!("DEVICE"), StringEqCI!("D")>>),

    ESTACK(Name<Either<StringEqCI!("ESTACK"), StringEqCI!("ES")>>),
    ETRAP(Name<Either<StringEqCI!("ETRAP"), StringEqCI!("ET")>>),
    ECODE(Name<Either<StringEqCI!("ECODE"), StringEqCI!("EC")>>),

    HALT(Name<StringEqCI!("HALT")>),
    HOROLOG(Name<Either<StringEqCI!("HOROLOG"), StringEqCI!("H")>>),

    IO(Name<Either<StringEqCI!("IO"), StringEqCI!("I")>>),

    JOB(Name<Either<StringEqCI!("JOB"), StringEqCI!("J")>>),

    KEY(Name<Either<StringEqCI!("KEY"), StringEqCI!("K")>>),

    MvSysRetCode(Name<StringEqCI!("mvsysretcode")>),
    MVAM(Name<StringEqCI!("MVAM")>),
    MVVM(Name<StringEqCI!("MVVM")>),
    MVSM(Name<StringEqCI!("MVSM")>),

    NAMESPACE(Name<StringEqCI!("NAMESPACE")>),

    PRINCIPAL(Name<Either<StringEqCI!("PRINCIPAL"), StringEqCI!("P")>>),

    QUIT(Name<Either<StringEqCI!("QUIT"), StringEqCI!("Q")>>),

    ROLES(Name<StringEqCI!("ROLES")>),

    STACK(Name<Either<StringEqCI!("STACK"), StringEqCI!("ST")>>),
    SYSTEM(Name<Either<StringEqCI!("SYSTEM"), StringEqCI!("SY")>>),
    STORAGE(Name<Either<StringEqCI!("STORAGE"), StringEqCI!("S")>>),

    THROWOBJ(Name<StringEqCI!("THROWOBJ")>),
    TLEVEL(Name<Either<StringEqCI!("TLEVEL"), StringEqCI!("TL")>>),
    THIS(Name<StringEqCI!("THIS")>),
    TID(Name<StringEqCI!("TID")>),
    TEST(Name<Either<StringEqCI!("TEST"), StringEqCI!("T")>>),

    USERNAME(Name<StringEqCI!("USERNAME")>),

    X(Name<StringEqCI!("X")>),
    Y(Name<StringEqCI!("Y")>),

    ZCHILD(Name<Either<StringEqCI!("ZCHILD"), StringEqCI!("ZC")>>),
    ZEOF(Name<StringEqCI!("ZEOF")>),
    ZEOS(Name<StringEqCI!("ZEOS")>),
    ZERROR(Name<Either<StringEqCI!("ZERROR"), StringEqCI!("ZE")>>),
    ZHOROLOG(Name<Either<StringEqCI!("ZHOROLOG"), StringEqCI!("ZH")>>),
    ZIO(Name<Either<StringEqCI!("ZIO"), StringEqCI!("ZI")>>),
    ZJOB(Name<Either<StringEqCI!("ZJOB"), StringEqCI!("ZJ")>>),
    ZMODE(Name<Either<StringEqCI!("ZMODE"), StringEqCI!("ZM")>>),
    ZNAME(Name<Either<StringEqCI!("ZNAME"), StringEqCI!("ZN")>>),
    ZNSPACE(Name<StringEqCI!("ZNSPACE")>),
    ZORDER(Name<Either<StringEqCI!("ZORDER"), StringEqCI!("ZO")>>),
    ZPARENT(Name<Either<StringEqCI!("ZPARENT"), StringEqCI!("ZP")>>),
    ZPI(Name<StringEqCI!("ZPI")>),
    ZPOS(Name<Either<StringEqCI!("ZPOSITION"), StringEqCI!("ZPOS")>>),
    ZREFERENCE(Name<Either<StringEqCI!("ZREFERENCE"), StringEqCI!("ZR")>>),
    ZSTORAGE(Name<Either<StringEqCI!("ZSTORAGE"), StringEqCI!("ZS")>>),
    ZTIMESTAMP(Name<Either<StringEqCI!("ZTIMESTAMP"), StringEqCI!("ZTS")>>),
    ZTIMEZONE(Name<Either<StringEqCI!("ZTIMEZONE"), StringEqCI!("ZTZ")>>),
    ZTRAP(Name<Either<StringEqCI!("ZTRAP"), StringEqCI!("ZT")>>),
    ZVERSION(Name<Either<StringEqCI!("ZVERSION"), StringEqCI!("ZV")>>),
    ZA(Name<StringEqCI!("ZA")>),
    ZB(Name<StringEqCI!("ZB")>),
    // Anything else spelled like one: accepted here, reported by the checker.
    Unknown(StringOf1<IsAlphabetic>),
}

// Every name above with its abbreviation, kept in sync by hand alongside the enum.
pub const SPECIAL_VARIABLES: &[(&str, Option<&str>)] = &[
    ("DEVICE", Some("D")),
    ("ESTACK", Some("ES")),
    ("ETRAP", Some("ET")),
    ("ECODE", Some("EC")),
    ("HALT", None),
    ("HOROLOG", Some("H")),
    ("IO", Some("I")),
    ("JOB", Some("J")),
    ("KEY", Some("K")),
    ("MVSYSRETCODE", None),
    ("MVAM", None),
    ("MVVM", None),
    ("MVSM", None),
    ("NAMESPACE", None),
    ("PRINCIPAL", Some("P")),
    ("QUIT", Some("Q")),
    ("ROLES", None),
    ("STACK", Some("ST")),
    ("SYSTEM", Some("SY")),
    ("STORAGE", Some("S")),
    ("THROWOBJ", None),
    ("TLEVEL", Some("TL")),
    ("THIS", None),
    ("TID", None),
    ("TEST", Some("T")),
    ("USERNAME", None),
    ("X", None),
    ("Y", None),
    ("ZCHILD", Some("ZC")),
    ("ZEOF", None),
    ("ZEOS", None),
    ("ZERROR", Some("ZE")),
    ("ZHOROLOG", Some("ZH")),
    ("ZIO", Some("ZI")),
    ("ZJOB", Some("ZJ")),
    ("ZMODE", Some("ZM")),
    ("ZNAME", Some("ZN")),
    ("ZNSPACE", None),
    ("ZORDER", Some("ZO")),
    ("ZPARENT", Some("ZP")),
    ("ZPI", None),
    ("ZPOSITION", Some("ZPOS")),
    ("ZREFERENCE", Some("ZR")),
    ("ZSTORAGE", Some("ZS")),
    ("ZTIMESTAMP", Some("ZTS")),
    ("ZTIMEZONE", Some("ZTZ")),
    ("ZTRAP", Some("ZT")),
    ("ZVERSION", Some("ZV")),
    ("ZA", None),
    ("ZB", None),
];

pub fn special_variable_use(var: &Ranged<SpecialVariable>) -> Option<KeywordUse> {
    let text = var.print();
    let (full, abbr) = SPECIAL_VARIABLES.iter().find(|(full, abbr)| {
        full.eq_ignore_ascii_case(&text) || *abbr == Some(text.to_ascii_uppercase().as_str())
    })?;
    Some(KeywordUse {
        kind: KeywordKind::Variable,
        start: var.start,
        text,
        full,
        abbr: *abbr,
    })
}

char_class!(pub IsAlphabetic, "alphabetic", |ch| is_letter(ch));

#[derive(Grammar)]
pub struct Variable {
    pub base: AllowMacro<VariableBase>,
    pub subs: Option<SubscriptList>,
}

// https://docs.intersystems.com/iris20262/csp/docbook/DocBook.UI.Page.cls?KEY=RCOS_appx_identifiers#RCOS_appx_identifiers_cos_localvars
pub type LocalVariableName = Raw<(
    IsLocalVariableNameFirst,
    StringOf<IsLocalVariableNameRemaining>,
)>;
char_class!(pub IsLocalVariableNameFirst, "letter or percent sign", |c| {
    is_letter(c) || c == '%'
});
type IsLocalVariableNameRemaining = IsLetterOrNumberIncludingUnicode;

// https://docs.intersystems.com/iris20262/csp/docbook/DocBook.UI.Page.cls?KEY=RCOS_appx_identifiers#RCOS_appx_identifiers_cos_globals
// -- the definition here excludes '^' because there can be other thins between ^ and this part.
#[derive(Grammar)]
pub struct GlobalVariableName(Raw<GlobalVariableNameStruct>);
#[derive(Grammar)]
pub struct GlobalVariableNameStruct {
    first: IsGlobalVariableNameFirst,
    remaining: Option<(
        Vec<(StringOf<IsLetterOrNumberIncludingUnicode>, StringEq!("."))>,
        StringOf1<IsLetterOrNumberIncludingUnicode>,
    )>,
}
type IsGlobalVariableNameFirst = IsLocalVariableNameFirst;
char_class!(pub IsLetterOrNumber, "letter or number", |c| c
    .is_ascii_alphanumeric());

// https://docs.intersystems.com/iris20262/csp/docbook/DocBook.UI.Page.cls?KEY=RCOS_appx_identifiers#RCOS_appx_identifiers_class_members
#[derive(Grammar)]
pub struct ClassMemberName(Raw<ClassMemberNameStruct>);
#[derive(Grammar)]
pub struct ClassMemberNameStruct {
    first: IsLetterOrPercent,
    remaining: StringOf<IsLetterOrNumberIncludingUnicode>,
}

#[derive(Grammar)]
#[tygr(inline)]
pub enum VariableBase {
    Instance(Prefix<StringEq!("i%"), Ranged<QuotableClassMemberName>>),
    RowInstance(Prefix<StringEq!("r%"), Ranged<ClassMemberName>>),
    // `m%Prop`, a property's modified flag, and `s%Prop`: two more prefixes of IRIS's own classes,
    // undocumented; the quotes of `i%"%%OID"` go here too.
    ModifiedInstance(Ranged<Prefix<StringEq!("m%"), Ranged<QuotableClassMemberName>>>),
    SInstance(Ranged<Prefix<StringEq!("s%"), Ranged<QuotableClassMemberName>>>),
    Public(Prefix<StringEq!("%"), LocalVariableName>),
    Local(LocalVariableName),
    StructureSystemVariable {
        prefix: StringEq!("^$"),
        extension: Option<GlobalRefExtension>,
        var: StructureSystemVariable,
    },
    Global(GlobalRef),
}

#[derive(Grammar)]
pub enum StructureSystemVariable {
    GLOBAL(Either<StringEqCI!("GLOBAL"), StringEqCI!("G")>),
    JOB(Either<StringEqCI!("JOB"), StringEqCI!("J")>),
    LOCK(Either<StringEqCI!("LOCK"), StringEqCI!("L")>),
    ROUTINE(Either<StringEqCI!("ROUTINE"), StringEqCI!("R")>),
}

pub type Periods = Vec<(Vec1<StringEq!(".")>, SGap1)>;

pub type ExprEntry = MGapXMGap<Ranged<Expr>>;
// A `CodeMode = expression` body: IRIS compiles an empty one, comments alone included.
pub type ExprBody = MGapXMGap<Option<Ranged<Expr>>>;

#[derive(Grammar)]
pub enum BitLogicOp {
    And(StringEq!("&")),
    Or(StringEq!("|")),
    Xor(StringEq!("^")),
}

// A variable, a property or `""`; a property or an undefined variable is an empty bit string.
#[derive(Grammar)]
pub enum BitLogicOperand {
    Paren(Paren<MGapXMGap<Box<BitLogicExpr>>>),
    Property {
        member: Prefix<StringEq!(".."), Ranged<MemberRef>>,
        args: Option<Ranged<MthArgList>>,
    },
    Variable(AllowIndirection<Variable>),
    Empty(StringEq!("\"\"")),
}

#[derive(Grammar)]
pub struct BitLogicAtom {
    pub nots: Vec<StringEq!("~")>,
    pub operand: Ranged<BitLogicOperand>,
}

pub type BitLogicExpr = VecSep<Ranged<BitLogicAtom>, MGapXMGap<BitLogicOp>>;

char_class!(pub IsSymbolFirst, "ObjectScript symbols (i.e., letters or %)", |ch| is_letter(ch) || ch == '%');
char_class!(pub IsSymbolRest, "letter/digit/%", |ch| {
    is_letter(ch) || ch.is_ascii_digit() || ch == '%'
});
char_class!(pub IsKeywordValue, "keyword name (i.e., letters, digits, or one of \"_%./-\")", |ch| is_letter(ch) || ch.is_ascii_digit() || matches!(ch, '_' | '/' | '-' | '%' | '.'));
// Not `is_whitespace`: IRIS 2026.2 reads U+00A0 or U+3000 as a character of the value, not a space.
char_class!(pub IsKeywordText, "keyword text (i.e., anything but a space or one of `\"(),:;=[]{}`)", |ch| !matches!(ch, ' ' | '\t' | '\n' | '\r' | '"' | '(' | ')' | ',' | ':' | ';' | '=' | '[' | ']' | '{' | '}'));
char_class!(pub IsWhitespace, "whitespace", |ch| ch.is_whitespace());
char_class!(pub IsNotNL, "not_newline", |ch| ch != '\n');

pub type Space = Hidden<StringOf<IsWhitespace>>;
pub type Space1 = Hidden<StringOf1<IsWhitespace>>;

#[derive(Grammar, Clone)]
pub struct RangeComment(pub Raw<(StringEq!("/*"), StringEndsWith<StringEq!("*/")>)>);

#[derive(Grammar, Clone)]
pub struct BareNL(StringEq!("\n"));

#[derive(Grammar)]
#[tygr(inline)]
pub struct GenericLineComment<Prefix: Grammar> {
    head: Prefix,
    rest: StringEndsWith<BareNL>,
}

char_class!(pub IsNotDQOrNL, "not_doublequote_or_newline", |ch| {
    ch != '"' && ch != '\n'
});

#[derive(Grammar, Clone)]
pub struct OSStringContent(Vec<Either<StringEq!("\"\""), IsNotDQOrNL>>);

pub type OSString = Wrap<DQ, Raw<OSStringContent>, DQ>;

type BS = StringEq!("\\");
type DQ = StringEq!("\"");
type SQ = StringEq!("'");
type BT = StringEq!("`");

/// Double-quoted string with "" escape for internal quotes
#[derive(Grammar)]
pub struct JSDQStringStruct<Embeded: Grammar> {
    open: DQ,
    content: Vec<Either<(BS, AnyChar), Either<Embeded, IsJSDQStringSafe>>>,
    close: DQ,
}

#[derive(Grammar)]
pub struct JSSQStringStruct<Embeded: Grammar> {
    open: SQ,
    content: Vec<Either<(BS, AnyChar), Either<Embeded, IsJSSQStringSafe>>>,
    close: SQ,
}

#[derive(Grammar)]
pub struct JSBTStringStruct<Embeded: Grammar> {
    open: BT,
    content: Vec<Either<(BS, AnyChar), Either<Embeded, IsJSBTStringSafe>>>,
    close: BT,
}

char_class!(pub IsJSDQStringSafe, "js_dq_string", |ch| {
    ch != '"' && ch != '\\'
});

char_class!(pub IsJSSQStringSafe, "js_sq_string", |ch| {
    ch != '\'' && ch != '\\'
});

char_class!(pub IsJSBTStringSafe, "js_bt_string", |ch| {
    ch != '`' && ch != '\\'
});

type JSSQString<Embeded> = Raw<JSSQStringStruct<Embeded>>;

type JSDQString<Embeded> = Raw<JSDQStringStruct<Embeded>>;

type JSBTString<Embeded> = Raw<JSBTStringStruct<Embeded>>;

#[derive(Grammar)]
pub enum JSString<Embeded: Grammar> {
    S(JSSQString<Embeded>),
    D(JSDQString<Embeded>),
    B(JSBTString<Embeded>),
}

#[derive(Grammar)]
pub struct Identifier(pub Ranged<OSSymbol>);

#[derive(Grammar)]
pub struct QuotableClassMemberName(pub Ranged<QuotableClassMemberNameEnum>);

impl Deref for QuotableClassMemberName {
    type Target = Ranged<QuotableClassMemberNameEnum>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl QuotableClassMemberName {
    // `"%%OID"` names the member `%%OID`; a doubled quote inside is one quote.
    pub fn name(&self) -> String {
        match self.0.deref() {
            QuotableClassMemberNameEnum::Symbol(symbol) => symbol.print(),
            QuotableClassMemberNameEnum::String(string) => {
                string.wrapped.print().replace("\"\"", "\"")
            }
        }
    }
}

#[derive(Grammar)]
pub enum QuotableClassMemberNameEnum {
    Symbol(ClassMemberName),
    String(OSString),
}

#[derive(Grammar)]
pub struct OSSymbolStruct {
    first: IsSymbolFirst,
    rest: StringOf<IsSymbolRest>,
}

#[derive(Grammar)]
pub struct OSSymbol(Raw<OSSymbolStruct>);

// https://docs.intersystems.com/iris20262/csp/docbook/DocBook.UI.Page.cls?KEY=RCOS_appx_identifiers#RCOS_appx_identifiers_classes
#[derive(Grammar)]
#[tygr(validated)]
pub struct PackageAndClassName(VecSep<ShortPackageAndClassName, StringEq!(".")>);
// All non-first short package names must start with a letter
impl Validate for PackageAndClassName {
    const REQUIREMENT: &'static str = "have all non-first short package names start with a letter";
    fn validate(&self) -> bool {
        self.items
            .iter()
            .skip(1)
            .all(|name| is_letter(name.print().chars().next().unwrap()))
    }
}

impl Deref for PackageAndClassName {
    type Target = VecSep<ShortPackageAndClassName, StringEq!(".")>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

pub type ClassName = PackageAndClassName;

#[derive(Grammar)]
pub enum QuotableClassName {
    Plain(ClassName),
    Quoted(OSString),
}

#[derive(Grammar)]
pub struct ShortPackageAndClassName {
    first: IsShortPackageAndClassNameFirst,
    remaining: StringOf<IsPackageAndClassNameRemaining>,
}

type IsShortPackageAndClassNameFirst = IsLetterOrPercent;
char_class!(pub IsLetterOrPercent, "letter or percent sign", |c| is_letter(c)
    || c == '%');

type IsPackageAndClassNameRemaining = IsLetterOrNumberIncludingUnicode;
char_class!(pub IsLetterOrNumberIncludingUnicode, "letter or number", |c| is_letter(c) || c.is_ascii_digit());

/*
There are two entry points for ObjectScript:

- OSExpr: ObjectScript as class parameter, keyword value, etc.
- OSText: ObjectScript in {...}

The key differences are:

- OSExpr should not contain any comments.
- OSText may contain comments, which requires more detailed handling.
*/

#[derive(Grammar, Clone)]
#[tygr(name = "ObjectScript")]
pub struct OSText(Raw<Vec<OSTextUnit>>);

#[derive(Grammar)]
pub enum OSExpr {
    String(OSString),
    Text(StringOf1<IsOSExprSafe>),
    Paren {
        open: StringEq!("("),
        content: OSText,
        close: StringEq!(")"),
    },
    Brace {
        open: StringEq!("{"),
        content: Ranged<OSText>,
        close: StringEq!("}"),
    },
}

type Line = (StringOf<IsNotNL>, BareNL);

#[derive(Grammar, Clone)]
#[tygr(validated)]
pub struct ContinueLine(Line);

impl Validate for ContinueLine {
    const REQUIREMENT: &'static str = "contain ##continue";
    fn validate(&self) -> bool {
        self.0.0.print().to_lowercase().contains("##continue")
    }
}

#[derive(Grammar, Clone)]
pub struct MacroInput {
    pub line_i: Vec<ContinueLine>,
    pub line_z: StringOf<IsNotNL>,
}

#[derive(Grammar)]
pub enum OSTextUnitNoHash {
    T(StringOf1<IsOSTextSafe>),
    NL(StringEq!("\n"), Option<SubroutineHeader>),
    S(OSString),
    // A `"` that doesn't open a string closed on the same line (e.g. inside embedded SQL), so it
    // must not derail brace matching.
    DQ(StringEq!("\"")),
    Brace(Brace<OSText>),
    // A `;` comment: a brace inside it doesn't count.
    EComment(StringEq!(";"), StringOf<IsNotNL>),
    LC(GenericLineComment<LineCommentStart>),
    RC(RangeComment),
    SL(StringEq!("/")),
    HTML(StringEqCI!("&html<"), HTML, StringEq!(">")),
    JS(JsMarker, EmbeddedJS, StringEq!(">")),
    And(StringEqCI!("&"), AndWhatever),
}

#[derive(Grammar)]
pub enum OSTextUnitHash {
    // A `#;` comment: stripped by the preprocessor, so a brace inside it doesn't count.
    HComment(StringEq!("#;"), StringOf<IsNotNL>),
    MLit(StringEq!("##lit("), StringEndsWith<StringEq!(")")>),
    MDefine(StringEq!("#define"), MacroInput),
    MDef1arg(StringEq!("#def1arg"), MacroInput),
    HS(StringEq!("#")),
}

#[derive(Grammar)]
pub enum OSTextUnit {
    OSTextUnitNoHash(OSTextUnitNoHash),
    OSTextUnitHash(OSTextUnitHash),
}

#[derive(Grammar)]
pub struct EmbeddedJS(Vec<EmbeddedJSUnit>);

#[derive(Grammar)]
pub enum EmbeddedJSUnit {
    S(JSString<HashEmbededOS>),
    NGT(StringOf1<IsEJGSafe>),
}

char_class!(pub IsEJGSafe, "embeded_js_safe", |ch| !matches!(
    ch,
    '>' | '"' | '\''
));

#[derive(Grammar)]
#[tygr(validated)]
pub struct AndWhatever(StringOf<IsAlphabetic>);
// I could use IsOSExprSafe instead of IsAlphabetic, but filter is expensive so better to filter a shorter string.

impl Validate for AndWhatever {
    const REQUIREMENT: &'static str = "not be \"html\", \"js\" or \"javascript\"";
    fn validate(&self) -> bool {
        let raw = self.0.to_lowercase();
        !matches!(raw.as_str(), "html" | "js" | "javascript")
    }
}

char_class!(pub IsOSExprSafe, "expr_char", |ch| is_letter(ch) || ch.is_ascii_digit()
|| matches!(
    ch,
    '$' | '.'
        | '='
        | '%'
        | '\''
        | ':'
        | '['
        | ']'
        | '_'
        | '+'
        | '-'
        | '*'
        | '|'
        | '>'
        | '<'
        | '!'
        | '^'
        | '?'
        | '@'
        | '\\'
        | '~'
));

// Like expr safe but add parentheses and whitespace
char_class!(pub IsOSTextSafe, "objectscript_text", |ch| is_letter(ch) || ch.is_ascii_digit()
|| (ch.is_whitespace() && ch != '\n')
|| matches!(
    ch,
    '$' | '.'
        | '='
        | '%'
        | '\''
        | ':'
        | '['
        | ']'
        | '_'
        | '+'
        | '-'
        | '*'
        | '|'
        | '>'
        | '<'
        | '!'
        | '^'
        | '?'
        | '@'
        | '\\'
        | '~'
        | '('
        | ')'
        | ','
));

#[derive(Grammar)]
pub struct HashEmbededOS(StringEq!("#("), StringEndsWith<StringEq!(")#")>);

#[derive(Grammar)]
pub struct AngularEmbededOS(StringEq!("<%"), StringEndsWith<StringEq!("%>")>);

// `&html<...>` ends at the `>` that balances its `<`: IRIS counts every `<` and `>` of the text,
// in a quoted attribute, a comment or a `#()#` expression as much as in a tag, and nothing else,
// except that from any `<script` on the text is raw up to the next `</script>`, and the block
// fails without one.
#[derive(Grammar)]
pub struct HTML(Raw<Vec<HTMLUnit>>);

#[derive(Grammar)]
pub enum HTMLUnit {
    Script(
        Raw<(StringEqCI!("<script"), Vec<HTMLUnit>, StringEq!(">"))>,
        StringEndsWith<StringEqCI!("</script>")>,
    ),
    Nested(
        StringEq!("<"),
        NotFollowedBy<StringEqCI!("script")>,
        Vec<HTMLUnit>,
        StringEq!(">"),
    ),
    Other(IsNotAngleBracket),
}

char_class!(pub IsNotAngleBracket, "not an angle bracket", |ch| !matches!(ch, '<' | '>'));

#[derive(Grammar)]
pub enum HTMLTagContentUnit {
    Embeded1(HashEmbededOS),
    Embeded2(AngularEmbededOS),
    // A quote is plain text: IRIS ends the block at the first balancing `>`, quoted or not.
    Quote(Either<DQ, SQ>),
    Sym(IsHTMLContentSafe),
}

type HTMLTagContent = Vec<HTMLTagContentUnit>;

// A `\` or `~` is as plain as the rest: a Windows path in an XData's attribute.
char_class!(pub IsHTMLContentSafe, "html safe characters", |ch| is_letter(ch) || ch.is_ascii_digit()
|| ch.is_whitespace()
|| matches!(
    ch,
    '=' | ':'
        | '\\'
        | '~'
        | '&'
        | ';'
        | '['
        | ']'
        | '.'
        | '/'
        | '('
        | ')'
        | '-'
        | '#'
        | '|'
        | '{'
        | '}'
        | ','
        | '^'
        | '%'
        | '_'
        | '?'
        | '*'
        | '+'
        | '!'
        | '$'
));

/// Any data (for XData with non-HTML/XML MIME types)
#[derive(Grammar)]
pub struct Data(Vec<DataUnit>);

#[derive(Grammar)]
#[tygr(hidden)]
pub enum DataUnit {
    Txt(StringOf1<IsDataSafe>),
    // On IRIS a string ends with its line; only a final backslash or Python's `"""` carries it on.
    Str(Either<DocString, LineString>),
    Quote(DQ),
    Brs(StringEq!("{"), Vec<DataUnit>, StringEq!("}")),
}
type TQ = StringEq!("\"\"\"");
type DocOpen = Suffix<TQ, FollowedBy<(Vec<Either<LineString, IsNotDQOrNL>>, BareNL)>>;
type DocString = Wrap<DocOpen, Raw<Vec<(NotFollowedBy<Either<TQ, ForeignBodyEnd>>, AnyChar)>>, TQ>;
type LineString =
    Wrap<DQ, Raw<Vec<Either<(BS, Either<StringEq!("\r\n"), AnyChar>), IsNotDQOrBSOrNL>>>, DQ>;

char_class!(pub IsDataSafe, "xdata_safe", |ch| !matches!(
    ch,
    '"' | '{' | '}'
));

#[derive(Grammar)]
pub struct Type {
    pub class_name: Ranged<SignatureType>,
    pub params: Option<TypeParamList>,
}

#[derive(Grammar)]
pub struct TypeParamList {
    open: Raw<(Space, StringEq!("("), Space)>,
    params: VecSep<TypeParam, Raw<(Space, StringEq!(","), Space)>>,
    close: Raw<(Space, StringEq!(")"))>,
}

impl Deref for TypeParamList {
    type Target = VecSep<TypeParam, Raw<(Space, StringEq!(","), Space)>>;
    fn deref(&self) -> &Self::Target {
        &self.params
    }
}

#[derive(Grammar)]
pub struct TypeParam {
    pub name: ClassName,
    eq: Raw<(Space, StringEq!("="), Space)>,
    pub value: OSExpr,
}

type WithSpace<X> = (X, Space);

#[derive(Grammar)]
pub enum KeywordValueEnum<Bare> {
    Atom(Bare),
    String(OSString),
    OS(StringEq!("{"), OSText, StringEq!("}")),
    Paren(
        WithSpace<StringEq!("(")>,
        VecSep<WithSpace<Box<KeywordValue>>, WithSpace<StringEq!(",")>>,
        StringEq!(")"),
    ),
}

#[derive(Grammar)]
pub struct KeywordValue<Bare = KeywordName>(Raw<KeywordValueEnum<Bare>>);

// `Data = (Tags(ELEMENTS))` names a collection's subvalues as an index key does, but IRIS
// reads this form case-sensitively, unlike the `On` clause's.
pub type KeywordName = (
    StringOf1<IsKeywordValue>,
    Option<Either<StringEq!("(KEYS)"), StringEq!("(ELEMENTS)")>>,
);
pub type KeywordText = KeywordValue<StringOf1<IsKeywordText>>;
pub type KeywordSqlName = KeywordValue<Either<(sql::Identifier, KeywordEnd), KeywordName>>;

// The class may be `..#NAME`, a class parameter's value, in ascot's declarations (see
// `SignatureType`).
#[derive(Grammar)]
pub struct PropertyType {
    pub collection: Option<CollectionKind>,
    pub ty: Type,
}

#[derive(Grammar)]
pub enum CollectionKind {
    ListOf(Raw<(StringEqCI!("List"), Space1, StringEqCI!("Of"), Space1)>),
    ArrayOf(Raw<(StringEqCI!("Array"), Space1, StringEqCI!("Of"), Space1)>),
}

#[derive(Grammar)]
pub struct KeywordList<Entry = KeywordEntry> {
    open: Raw<(Space, StringEq!("["), Space)>,
    pub entries: Option<VecSep<KeywordEntryWithSpace<Entry>, CommaWithSpace>>,
    close: Raw<(Space, StringEq!("]"))>,
}

impl<Entry: Grammar> KeywordList<Entry> {
    pub fn items(&self) -> impl Iterator<Item = &KeywordEntryWithSpace<Entry>> {
        self.entries.iter().flat_map(|entries| entries.items.iter())
    }
}

pub type CommaWithSpace = Raw<(StringEq!(","), Space)>;

// Ranged so a diagnostic about one keyword (`[ CompileAfter = , ... ]`) can point at it.
pub type KeywordEntryWithSpace<Entry = KeywordEntry> = Ranged<Suffix<Entry, Space>>;

/// An entry read as one of the declaration's keywords `K`, or kept as written when it is none.
/// IRIS parses any entry here; what it does with one it doesn't know is the checker's to report.
pub type FailableKeyword<K> = Either<K, KeywordEntry>;

#[derive(Grammar)]
pub enum KeywordEntry {
    Assign {
        keyword: Identifier,
        eq: Raw<(Space, StringEq!("="), Space)>,
        // Empty in IRIS's own exports (`CompileAfter = ,`).
        value: Option<KeywordValue>,
    },
    Not {
        not: Raw<(StringEqCI!("Not"), Space1)>,
        keyword: Identifier,
    },
    Flag(Identifier),
}

impl KeywordEntry {
    pub fn keyword(&self) -> &Identifier {
        match self {
            KeywordEntry::Assign { keyword, .. } => keyword,
            KeywordEntry::Not { keyword, .. } => keyword,
            KeywordEntry::Flag(keyword) => keyword,
        }
    }
}

// Where a keyword's name or value ends: before anything but another name character, so that
// `Final` doesn't match the start of `FinalFoo`, nor `persistent` of `persistentfoo`.
pub type KeywordEnd = Hidden<NotFollowedBy<IsKeywordValue>>;

/// A flag keyword: `Name` sets it, `Not Name` clears it. `Name = 1` is no flag: IRIS refuses it on a
/// member, and takes it on a class as a bare `Name` whatever the value.
#[derive(Grammar)]
#[tygr(inline)]
pub enum Flag<Name> {
    Not {
        not: Raw<(StringEqCI!("Not"), Space1)>,
        name: Name,
        end: KeywordEnd,
    },
    Set {
        name: Name,
        end: KeywordEnd,
        // Fail at `Abstract = 1` rather than leave `= 1` behind.
        no_assign: NoAssign,
    },
}

impl<Name: Grammar> Flag<Name> {
    pub fn is_set(&self) -> bool {
        matches!(self, Flag::Set { .. })
    }
}

pub type NoAssign = Hidden<NotFollowedBy<Raw<(Space, StringEq!("="))>>>;

/// The `0` or `1` of `ProcedureBlock = 1` and `ServerOnly = 0`.
#[derive(Grammar)]
#[tygr(inline)]
pub enum Bit {
    Off(StringEq!("0")),
    On(StringEq!("1")),
}

impl Bit {
    pub fn is_set(&self) -> bool {
        matches!(self, Bit::On(_))
    }
}

/// A keyword taking a value of the shape `Value`: `Name = value`.
#[derive(Grammar)]
#[tygr(inline)]
pub struct Valued<Name, Value> {
    name: Name,
    end: KeywordEnd,
    eq: Raw<(Space, StringEq!("="), Space)>,
    pub value: Value,
    after: KeywordEnd,
}

// Spelled as IRIS accepts them: `ClassType` in lowercase only, the rest in any case.

#[derive(Grammar)]
#[tygr(inline)]
pub enum ClassType {
    Datatype(StringEq!("datatype")),
    Dynamic(StringEq!("dynamic")),
    Index(StringEq!("index")),
    Literal(StringEq!("literal")),
    Persistent(StringEq!("persistent")),
    Serial(StringEq!("serial")),
    Stream(StringEq!("stream")),
    View(StringEq!("view")),
}

#[derive(Grammar)]
#[tygr(inline)]
pub enum Inheritance {
    Left(StringEqCI!("left")),
    Right(StringEqCI!("right")),
}

/// A class's keywords (`https://docs.intersystems.com/iris20262/csp/docbook/DocBook.UI.Page.cls?KEY=ROBJ_class`):
/// a value the checker reads has its own shape, any other is taken as written.
#[derive(Grammar)]
pub enum ClassKeyword {
    Abstract(Flag<StringEqCI!("Abstract")>),
    // `""` is how IRIS writes "no class type", on every non-persistent class it exports.
    ClassType(Valued<StringEqCI!("ClassType"), Either<ClassType, StringEq!("\"\"")>>),
    ClientDataType(Valued<StringEqCI!("ClientDataType"), KeywordValue>),
    ClientName(Valued<StringEqCI!("ClientName"), KeywordText>),
    CompileAfter(Valued<StringEqCI!("CompileAfter"), ClassList>),
    DdlAllowed(Flag<StringEqCI!("DdlAllowed")>),
    DependsOn(Valued<StringEqCI!("DependsOn"), ClassList>),
    Deprecated(Flag<StringEqCI!("Deprecated")>),
    Final(Flag<StringEqCI!("Final")>),
    GeneratedBy(Valued<StringEqCI!("GeneratedBy"), KeywordText>),
    Hidden(Flag<StringEqCI!("Hidden")>),
    Inheritance(Valued<StringEqCI!("Inheritance"), Inheritance>),
    Language(Valued<StringEqCI!("Language"), MethodLanguage>),
    LegacyInstanceContext(Flag<StringEqCI!("LegacyInstanceContext")>),
    NoExtent(Flag<StringEqCI!("NoExtent")>),
    OdbcType(Valued<StringEqCI!("OdbcType"), KeywordValue>),
    Owner(Valued<StringEqCI!("Owner"), KeywordValue>),
    ProcedureBlock(Flag<StringEqCI!("ProcedureBlock")>),
    PropertyClass(Valued<StringEqCI!("PropertyClass"), ClassList>),
    ServerOnly(Valued<StringEqCI!("ServerOnly"), Bit>),
    Sharded(Valued<StringEqCI!("Sharded"), Bit>),
    SoapBindingStyle(Valued<StringEqCI!("SoapBindingStyle"), KeywordValue>),
    SoapBodyUse(Valued<StringEqCI!("SoapBodyUse"), KeywordValue>),
    SqlCategory(Valued<StringEqCI!("SqlCategory"), KeywordValue>),
    SqlRowIdName(Valued<StringEqCI!("SqlRowIdName"), KeywordSqlName>),
    SqlRowIdPrivate(Flag<StringEqCI!("SqlRowIdPrivate")>),
    SqlTableName(Valued<StringEqCI!("SqlTableName"), Ranged<KeywordSqlName>>),
    StorageStrategy(Valued<StringEqCI!("StorageStrategy"), KeywordText>),
    System(Valued<StringEqCI!("System"), KeywordValue>),
    ViewQuery(Valued<StringEqCI!("ViewQuery"), KeywordValue>),
}

/// The keywords every member takes, besides its kind's own.
#[derive(Grammar)]
#[tygr(inline)]
pub enum MemberKeyword {
    Deprecated(Flag<StringEqCI!("Deprecated")>),
    Internal(Flag<StringEqCI!("Internal")>),
}

/// A member kind's keywords, which include every `MemberKeyword`.
pub trait HasMemberKeyword {
    fn member(&self) -> Option<&MemberKeyword>;
}

macro_rules! has_member_keyword {
    ($($kind:ident),* $(,)?) => {$(
        impl HasMemberKeyword for $kind {
            fn member(&self) -> Option<&MemberKeyword> {
                match self {
                    Self::Member(keyword) => Some(keyword),
                    _ => None,
                }
            }
        }
    )*};
}

has_member_keyword!(
    MethodKeyword,
    PropertyKeyword,
    ParameterKeyword,
    IndexKeyword,
    QueryKeyword,
    TriggerKeyword,
    ForeignKeyKeyword,
    XDataKeyword,
);

impl HasMemberKeyword for ProjectionKeyword {
    fn member(&self) -> Option<&MemberKeyword> {
        let Self::Member(keyword) = self;
        Some(keyword)
    }
}

/// KEY=ROBJ_method, plus `SqlRoutine` and `ZenMethod`, which IRIS still accepts.
#[derive(Grammar)]
pub enum MethodKeyword {
    Member(MemberKeyword),
    Abstract(Flag<StringEqCI!("Abstract")>),
    ClientName(Valued<StringEqCI!("ClientName"), KeywordText>),
    CodeMode(Valued<StringEqCI!("CodeMode"), CodeMode>),
    ExternalProcName(Valued<StringEqCI!("ExternalProcName"), KeywordText>),
    Final(Flag<StringEqCI!("Final")>),
    ForceGenerate(Flag<StringEqCI!("ForceGenerate")>),
    GenerateAfter(Valued<StringEqCI!("GenerateAfter"), KeywordValue>),
    Language(Valued<StringEqCI!("Language"), MethodLanguage>),
    NotInheritable(Flag<StringEqCI!("NotInheritable")>),
    PlaceAfter(Valued<StringEqCI!("PlaceAfter"), KeywordValue>),
    Private(Flag<StringEqCI!("Private")>),
    ProcedureBlock(Valued<StringEqCI!("ProcedureBlock"), Bit>),
    PublicList(Valued<StringEqCI!("PublicList"), KeywordValue>),
    Requires(Valued<StringEqCI!("Requires"), KeywordValue>),
    ReturnResultsets(Flag<StringEqCI!("ReturnResultsets")>),
    ServerOnly(Valued<StringEqCI!("ServerOnly"), Bit>),
    SoapAction(Valued<StringEqCI!("SoapAction"), KeywordText>),
    SoapBindingStyle(Valued<StringEqCI!("SoapBindingStyle"), KeywordValue>),
    SoapBodyUse(Valued<StringEqCI!("SoapBodyUse"), KeywordValue>),
    SoapMessageName(Valued<StringEqCI!("SoapMessageName"), KeywordText>),
    SoapNameSpace(Valued<StringEqCI!("SoapNameSpace"), KeywordText>),
    SoapRequestMessage(Valued<StringEqCI!("SoapRequestMessage"), KeywordText>),
    SoapTypeNameSpace(Valued<StringEqCI!("SoapTypeNameSpace"), KeywordText>),
    SqlName(Valued<StringEqCI!("SqlName"), KeywordSqlName>),
    SqlProc(Flag<StringEqCI!("SqlProc")>),
    SqlRoutine(Valued<StringEqCI!("SqlRoutine"), KeywordValue>),
    WebMethod(Flag<StringEqCI!("WebMethod")>),
    ZenMethod(Flag<StringEqCI!("ZenMethod")>),
}

#[derive(Grammar)]
#[tygr(inline)]
pub enum Cardinality {
    One(StringEqCI!("one")),
    Many(StringEqCI!("many")),
    Parent(StringEqCI!("parent")),
    Children(StringEqCI!("children")),
}

/// KEY=ROBJ_property; a relationship takes the same.
#[derive(Grammar)]
pub enum PropertyKeyword {
    Member(MemberKeyword),
    Aliases(Valued<StringEqCI!("Aliases"), KeywordValue>),
    Calculated(Flag<StringEqCI!("Calculated")>),
    Cardinality(Valued<StringEqCI!("Cardinality"), Cardinality>),
    ClientName(Valued<StringEqCI!("ClientName"), KeywordText>),
    Collection(Valued<StringEqCI!("Collection"), KeywordValue>),
    ComputeLocalOnly(Flag<StringEqCI!("ComputeLocalOnly")>),
    Deferred(Flag<StringEqCI!("Deferred")>),
    Final(Flag<StringEqCI!("Final")>),
    Identity(Flag<StringEqCI!("Identity")>),
    InitialExpression(Valued<StringEqCI!("InitialExpression"), KeywordValue>),
    Inverse(Valued<StringEqCI!("Inverse"), KeywordValue>),
    MultiDimensional(Flag<StringEqCI!("MultiDimensional")>),
    OnDelete(Valued<StringEqCI!("OnDelete"), KeywordValue>),
    Private(Flag<StringEqCI!("Private")>),
    ReadOnly(Flag<StringEqCI!("ReadOnly")>),
    Required(Flag<StringEqCI!("Required")>),
    ServerOnly(Valued<StringEqCI!("ServerOnly"), Bit>),
    SqlColumnNumber(Valued<StringEqCI!("SqlColumnNumber"), KeywordValue>),
    SqlComputeCode(Valued<StringEqCI!("SqlComputeCode"), KeywordValue>),
    SqlComputed(Flag<StringEqCI!("SqlComputed")>),
    SqlComputeOnChange(Valued<StringEqCI!("SqlComputeOnChange"), KeywordValue>),
    SqlFieldName(Valued<StringEqCI!("SqlFieldName"), Ranged<KeywordSqlName>>),
    SqlListDelimiter(Valued<StringEqCI!("SqlListDelimiter"), KeywordText>),
    SqlListType(Valued<StringEqCI!("SqlListType"), KeywordValue>),
    Transient(Flag<StringEqCI!("Transient")>),
}

/// KEY=ROBJ_parameter, plus `Encoded`, which IRIS still accepts.
#[derive(Grammar)]
pub enum ParameterKeyword {
    Member(MemberKeyword),
    Abstract(Flag<StringEqCI!("Abstract")>),
    Constraint(Valued<StringEqCI!("Constraint"), KeywordText>),
    Encoded(Flag<StringEqCI!("Encoded")>),
    Final(Flag<StringEqCI!("Final")>),
    Flags(Valued<StringEqCI!("Flags"), KeywordText>),
}

#[derive(Grammar)]
#[tygr(inline)]
pub enum IndexType {
    Bitmap(StringEqCI!("bitmap")),
    Bitslice(StringEqCI!("bitslice")),
    CollatedKey(StringEqCI!("collatedkey")),
    Columnar(StringEqCI!("columnar")),
    Index(StringEqCI!("index")),
    Key(StringEqCI!("key")),
}

/// KEY=ROBJ_index.
#[derive(Grammar)]
pub enum IndexKeyword {
    Member(MemberKeyword),
    Abstract(Flag<StringEqCI!("Abstract")>),
    Condition(Valued<StringEqCI!("Condition"), KeywordValue>),
    CoshardWith(Valued<StringEqCI!("CoshardWith"), KeywordValue>),
    Data(Valued<StringEqCI!("Data"), KeywordValue>),
    Deferred(Flag<StringEqCI!("Deferred")>),
    Extent(Flag<StringEqCI!("Extent")>),
    IdKey(Flag<StringEqCI!("IdKey")>),
    PrimaryKey(Flag<StringEqCI!("PrimaryKey")>),
    ShardKey(Flag<StringEqCI!("ShardKey")>),
    SqlName(Valued<StringEqCI!("SqlName"), KeywordSqlName>),
    Type(Valued<StringEqCI!("Type"), IndexType>),
    Unique(Flag<StringEqCI!("Unique")>),
}

/// KEY=ROBJ_query.
#[derive(Grammar)]
pub enum QueryKeyword {
    Member(MemberKeyword),
    ClientName(Valued<StringEqCI!("ClientName"), KeywordText>),
    Final(Flag<StringEqCI!("Final")>),
    Private(Flag<StringEqCI!("Private")>),
    Requires(Valued<StringEqCI!("Requires"), KeywordValue>),
    SoapBindingStyle(Valued<StringEqCI!("SoapBindingStyle"), KeywordValue>),
    SoapBodyUse(Valued<StringEqCI!("SoapBodyUse"), KeywordValue>),
    SoapNameSpace(Valued<StringEqCI!("SoapNameSpace"), KeywordText>),
    SqlName(Valued<StringEqCI!("SqlName"), KeywordSqlName>),
    SqlProc(Flag<StringEqCI!("SqlProc")>),
    SqlView(Flag<StringEqCI!("SqlView")>),
    SqlViewName(Valued<StringEqCI!("SqlViewName"), KeywordSqlName>),
    WebMethod(Flag<StringEqCI!("WebMethod")>),
}

/// KEY=ROBJ_trigger.
#[derive(Grammar)]
pub enum TriggerKeyword {
    Member(MemberKeyword),
    CodeMode(Valued<StringEqCI!("CodeMode"), KeywordValue>),
    Event(Valued<StringEqCI!("Event"), KeywordValue>),
    Final(Flag<StringEqCI!("Final")>),
    Foreach(Valued<StringEqCI!("Foreach"), KeywordValue>),
    Language(Valued<StringEqCI!("Language"), KeywordValue>),
    NewTable(Valued<StringEqCI!("NewTable"), KeywordSqlName>),
    OldTable(Valued<StringEqCI!("OldTable"), KeywordSqlName>),
    Order(Valued<StringEqCI!("Order"), KeywordValue>),
    SqlName(Valued<StringEqCI!("SqlName"), KeywordSqlName>),
    Time(Valued<StringEqCI!("Time"), KeywordValue>),
    UpdateColumnList(Valued<StringEqCI!("UpdateColumnList"), KeywordValue>),
}

/// KEY=ROBJ_foreignkey.
#[derive(Grammar)]
pub enum ForeignKeyKeyword {
    Member(MemberKeyword),
    NoCheck(Flag<StringEqCI!("NoCheck")>),
    OnDelete(Valued<StringEqCI!("OnDelete"), KeywordValue>),
    OnUpdate(Valued<StringEqCI!("OnUpdate"), KeywordValue>),
    SqlName(Valued<StringEqCI!("SqlName"), KeywordSqlName>),
}

/// KEY=ROBJ_xdata.
#[derive(Grammar)]
pub enum XDataKeyword {
    Member(MemberKeyword),
    MimeType(Valued<StringEqCI!("MimeType"), KeywordText>),
    SchemaSpec(Valued<StringEqCI!("SchemaSpec"), KeywordText>),
    XMLNamespace(Valued<StringEqCI!("XMLNamespace"), KeywordText>),
}

/// KEY=ROBJ_projection.
#[derive(Grammar)]
pub enum ProjectionKeyword {
    Member(MemberKeyword),
}

pub type ImportIncludeLCPrefix = StringEq!("//");

#[derive(Grammar)]
pub enum DocumentLevelWhitespace {
    S(Space1),
    L(GenericLineComment<ImportIncludeLCPrefix>),
    R(RangeComment),
}

pub type ImportIncludeGap = Hidden<Raw<Vec<DocumentLevelWhitespace>>>;

#[derive(Grammar)]
pub struct Import {
    pub keyword: Raw<(StringEqCI!("Import"), Space1)>,
    pub packages: ClassList,
    pub gap: ImportIncludeGap,
}

#[derive(Grammar)]
pub enum ClassList {
    Single(Ranged<ClassName>),
    // An entry may be empty, `(, A)` or `(A, , B)`: IRIS compiles the list with it.
    Multiple {
        open: Ranged<Raw<(StringEq!("("), Space)>>,
        first: Option<Ranged<ClassName>>,
        rest: Vec<(
            Ranged<Raw<(Space, StringEq!(","), Space)>>,
            Option<Ranged<ClassName>>,
        )>,
        close: Raw<(Space, StringEq!(")"))>,
    },
}

impl ClassList {
    pub fn classes(&self) -> Vec<&Ranged<ClassName>> {
        match self {
            ClassList::Single(id) => vec![id],
            ClassList::Multiple { first, rest, .. } => (first.iter())
                .chain(rest.iter().filter_map(|(_, id)| id.as_ref()))
                .collect(),
        }
    }

    /// The byte span of the `(` or `,` before each empty entry.
    pub fn empty_entries(&self) -> Vec<(usize, usize)> {
        match self {
            ClassList::Single(_) => vec![],
            ClassList::Multiple {
                open, first, rest, ..
            } => (first
                .is_none()
                .then_some((open.start, open.end))
                .into_iter())
            .chain(
                (rest.iter().filter(|(_, id)| id.is_none()))
                    .map(|(comma, _)| (comma.start, comma.end)),
            )
            .collect(),
        }
    }
}

#[derive(Grammar)]
pub struct IncludeCode {
    pub keyword: Raw<(StringEqCI!("Include"), Space1)>,
    pub files: Ranged<ClassList>,
    pub gap: ImportIncludeGap,
}

#[derive(Grammar)]
pub struct IncludeGeneratorCode {
    pub keyword: Raw<(StringEqCI!("IncludeGenerator"), Space1)>,
    pub files: Ranged<ClassList>,
    pub gap: ImportIncludeGap,
}

#[derive(Grammar)]
pub struct Extends {
    keyword: Raw<(Space1, StringEqCI!("Extends"), AfterAs)>,
    pub class_list: ClassList,
}

#[derive(Grammar)]
pub struct ForeignKey {
    keyword: Raw<(StringEqCI!("ForeignKey"), Space1)>,
    pub name: QuotableClassMemberName,
    key_props: FKKeyProps,
    refs_keyword: Raw<(Space1, StringEqCI!("References"), Space1)>,
    pub ref_class: Ranged<ClassName>,
    ref_index: Option<RefIndex>,
    pub keywords: Option<KeywordList<FailableKeyword<ForeignKeyKeyword>>>,
    semicolon: Raw<(Space, StringEq!(";"))>,
}

#[derive(Grammar)]
#[tygr(inline)]
pub struct FKKeyProps {
    open: Raw<(StringEq!("("), Space)>,
    first: Option<ClassName>,
    rest: Vec<(Raw<(Space, StringEq!(","), Space)>, ClassName)>,
    close: Raw<(Space, StringEq!(")"))>,
}

#[derive(Grammar)]
#[tygr(inline)]
pub struct RefIndex {
    open: Raw<(StringEq!("("), Space)>,
    name: Option<Identifier>,
    close: Raw<(Space, StringEq!(")"))>,
}

#[derive(Grammar)]
pub struct Index {
    keyword: Raw<(StringEqCI!("Index"), Space1)>,
    pub name: QuotableClassMemberName,
    on_clause: Option<IndexOn>,
    pub keywords: Option<KeywordList<FailableKeyword<IndexKeyword>>>,
    semicolon: Raw<(Space, StringEq!(";"))>,
}

impl Index {
    // The keys this index is defined `On`, in order; `None` without an `On` clause.
    pub fn on_properties(&self) -> Option<Vec<&IndexProperty>> {
        Some(match &self.on_clause.as_ref()?.properties {
            IndexPropertyList::Single(property) => vec![property],
            IndexPropertyList::Multiple(properties) => properties
                .first
                .iter()
                .chain(properties.rest.iter().map(|(_, property)| property))
                .collect(),
        })
    }

    pub fn index_class(&self) -> Option<&Type> {
        self.on_clause.as_ref()?.index_class.as_deref()
    }
}

#[derive(Grammar)]
#[tygr(inline)]
pub struct IndexOn {
    keyword: Raw<(Space1, StringEqCI!("On"), AfterAs)>,
    properties: IndexPropertyList,
    // A functional index's class, with its parameters: `As %iFind.Index.Basic(LANGUAGE = "en")`.
    index_class: Option<As<Type>>,
}

#[derive(Grammar)]
#[tygr(inline)]
pub enum IndexPropertyList {
    Single(IndexProperty),
    Multiple(IndexPropertyMultiple),
}

#[derive(Grammar)]
#[tygr(inline)]
pub struct IndexPropertyMultiple {
    open: Raw<(StringEq!("("), Space)>,
    first: Option<IndexProperty>,
    rest: Vec<(Raw<(Space, StringEq!(","), Space)>, IndexProperty)>,
    close: Raw<(Space, StringEq!(")"))>,
}

#[derive(Grammar)]
pub struct IndexProperty {
    // Quoted when it has a character outside the identifier set, like any member name.
    pub name: QuotableClassMemberName,
    // `Home.State`: a property of the embedded object `Home` holds.
    path: Vec<(StringEq!("."), ClassMemberName)>,
    pub kind: Option<IndexPropertyKind>,
    as_collation: Option<AsCollation>,
}

impl IndexProperty {
    // The property indexed, `Home.State` for one of an embedded object.
    pub fn property(&self) -> String {
        std::iter::once(self.name.name())
            .chain(self.path.iter().map(|(_, segment)| segment.print()))
            .collect::<Vec<_>>()
            .join(".")
    }

    // The `As collation`, as written.
    pub fn collation(&self) -> Option<String> {
        self.as_collation.as_ref().map(|c| c.collation.print())
    }
}

#[derive(Grammar)]
#[tygr(inline)]
pub enum IndexPropertyKind {
    Keys(StringEqCI!("(KEYS)")),
    Elements(StringEqCI!("(ELEMENTS)")),
}

#[derive(Grammar)]
#[tygr(inline)]
pub struct AsCollation {
    keyword: Raw<(Space1, StringEqCI!("As"), Space1)>,
    collation: CollationType,
}

#[derive(Grammar)]
pub enum CollationType {
    Exact(StringEqCI!("EXACT")),
    SqlString(Truncating<StringEqCI!("SQLSTRING")>),
    SqlUpper(Truncating<StringEqCI!("SQLUPPER")>),
    Truncate(Truncating<StringEqCI!("TRUNCATE")>),
    Plus(StringEqCI!("PLUS")),
    Minus(StringEqCI!("MINUS")),
    // The legacy collations: of these only `STRING` takes a length (`UPPER(50)` is IRIS #5177).
    Upper(StringEqCI!("UPPER")),
    Space(StringEqCI!("SPACE")),
    AlphaUp(StringEqCI!("ALPHAUP")),
    Mvr(StringEqCI!("MVR")),
    String(Truncating<StringEqCI!("STRING")>),
}

// A collation that may truncate to a length: `SQLUPPER(250)`.
#[derive(Grammar)]
#[tygr(inline)]
pub struct Truncating<K> {
    keyword: K,
    length: Option<(StringEq!("("), StringOf1<IsDigit>, StringEq!(")"))>,
}

char_class!(pub IsDigit, "digit", |c| c.is_ascii_digit());

#[derive(Grammar)]
pub struct MethodHeader {
    pub keyword: MethodKind,
    pub name: QuotableClassMemberName,
    pub formal_spec: Option<FormalSpec>,
    pub return_type: Ranged<Option<As<Type>>>,
    pub keywords: Option<KeywordList<FailableKeyword<MethodKeyword>>>,
}

#[derive(Grammar, Clone)]
pub enum CodeMode {
    Call(StringEqCI!("Call")),
    Code(StringEqCI!("Code")),
    Expression(StringEqCI!("Expression")),
    ObjectGenerator(StringEqCI!("ObjectGenerator")),
    Generator(StringEqCI!("Generator")),
}

#[derive(Grammar, Clone)]
pub enum MethodLanguage {
    Python(StringEqCI!("Python")),
    JavaScript(StringEqCI!("JavaScript")),
    ObjectScript(StringEqCI!("ObjectScript")),
    // The legacy name IRIS still compiles as ObjectScript.
    Cache(StringEqCI!("Cache")),
    TSQL(StringEqCI!("TSQL")),
    ISPL(StringEqCI!("ISPL")),
    // Not among the document's values; IRIS's own `%MV` classes compile with it.
    MVBasic(StringEqCI!("MVBasic")),
}

#[derive(Print)]
pub struct Method {
    pub header: MethodHeader,
    pub body: Prefix<Space, Brace<Ranged<OSText>>>,
}

type OSBody = Prefix<Space, Brace<Ranged<OSText>>>;

// What may follow a member's closing `}`: another member, a `///` doc comment, or the class's own
// closing `}` ending the document (a bare `}` may just as well be the enclosing method's).
#[derive(Grammar)]
pub enum AfterMember {
    Method(MethodKind),
    Property(Raw<(StringEqCI!("Property"), Space1)>),
    Relationship(Raw<(StringEqCI!("Relationship"), Space1)>),
    Parameter(Raw<(StringEqCI!("Parameter"), Space1)>),
    Index(Raw<(StringEqCI!("Index"), Space1)>),
    ForeignKey(Raw<(StringEqCI!("ForeignKey"), Space1)>),
    Query(Raw<(StringEqCI!("Query"), Space1)>),
    Trigger(Raw<(StringEqCI!("Trigger"), Space1)>),
    XData(Raw<(StringEqCI!("XData"), Space1)>),
    Projection(Raw<(StringEqCI!("Projection"), Space1)>),
    Storage(Raw<(StringEqCI!("Storage"), Space1)>),
    Doc(StringEq!("///")),
    Close((StringEq!("}"), ImportIncludeGap, NotFollowedBy<AnyChar>)),
}

// A body in another language (`[ Language = python ]`) can't be brace-matched with ObjectScript
// string/comment rules. It ends at a `}` starting a line that is followed by what may follow a
// member -- not at the first such `}`, which is routinely a `switch`'s or block's in JavaScript.
pub type ForeignBodyEnd = (StringEq!("\n}"), ImportIncludeGap, AfterMember);

pub type ForeignBody = Raw<(
    Vec<(NotFollowedBy<ForeignBodyEnd>, AnyChar)>,
    StringEq!("\n"),
)>;

// What must follow a member's closing `}` for an ObjectScript brace-matching of its body to be
// believed -- a `'}'` in embedded SQL or Python would otherwise end the body early, unnoticed.
pub type MemberEnd = NotFollowedBy<NotFollowedBy<(ImportIncludeGap, AfterMember)>>;

// A `Query`/`Trigger` body: SQL, TSQL or ObjectScript, with no keyword to tell which reliably, so
// brace-matched as ObjectScript when that ends where a member may end, else like a foreign body.
#[derive(Grammar)]
pub enum MemberBody {
    OS(
        Raw<(Space, StringEq!("{"))>,
        OSText,
        StringEq!("}"),
        MemberEnd,
    ),
    Foreign(Raw<(Space, StringEq!("{"))>, ForeignBody, StringEq!("}")),
}

fn foreign_body<L: Level>(input: &str, pos: usize, mut state: State<L>) -> Option<(OSBody, usize)> {
    let (space, pos) = Space::parse_at::<success::Value, L>(input, pos, state.reborrow())?;
    let (open, start) =
        <StringEq!("{")>::parse_at::<success::Value, L>(input, pos, state.reborrow())?;
    let ((), end) = ForeignBody::parse_at::<success::Unit, L>(input, start, state.reborrow())?;
    let text = Ranged::new(start, OSText(input[start..end].into()), end);
    let (close, pos) = <StringEq!("}")>::parse_at::<success::Value, L>(input, end, state)?;
    Some((Prefix::new(space, Wrap::new(open, text, close)), pos))
}

impl MethodHeader {
    fn is_objectscript(&self) -> bool {
        let language = self
            .keywords
            .iter()
            .flat_map(KeywordList::items)
            .find_map(|entry| match &***entry {
                Either::Left(MethodKeyword::Language(language)) => Some(&language.value),
                _ => None,
            });
        matches!(
            language,
            None | Some(MethodLanguage::ObjectScript(..) | MethodLanguage::Cache(..))
        )
    }
}

// Hand-written so the body scanner can depend on the header's `Language` keyword. Without one
// the body is brace-matched as ObjectScript -- but only believed if that ends where a member may
// end, since the class-level `[ Language = python ]` default isn't visible here.
impl Parse for Method {
    type First = <MethodHeader as Parse>::First;

    fn parse_at<S: Success, L: Level>(
        input: &str,
        pos: usize,
        mut state: State<L>,
    ) -> Option<(S::Output<Self>, usize)> {
        let (header, pos) =
            MethodHeader::parse_at::<success::Value, L>(input, pos, state.reborrow())?;
        let os_body = |mut state: State<L>| {
            let (body, end) = OSBody::parse_at::<success::Value, L>(input, pos, state.reborrow())?;
            MemberEnd::parse_at::<success::Unit, L>(input, end, state)?;
            Some((body, end))
        };
        let (body, pos) = if header.is_objectscript() {
            os_body(state.reborrow())
                .or_else(|| foreign_body(input, pos, state.reborrow()))
                .or_else(|| OSBody::parse_at::<success::Value, L>(input, pos, state))?
        } else {
            foreign_body(input, pos, state.reborrow())
                .or_else(|| OSBody::parse_at::<success::Value, L>(input, pos, state))?
        };
        Some((S::output(|| Method { header, body }), pos))
    }

    fn to_bnf() -> bnf::Expr {
        bnf::Expr::sequence(vec![MethodHeader::to_bnf(), OSBody::to_bnf()])
    }

    fn visit_rules(rules: &mut bnf::Rules) {
        MethodHeader::visit_rules(rules);
        OSBody::visit_rules(rules);
    }
}

impl Deref for Method {
    type Target = MethodHeader;

    fn deref(&self) -> &Self::Target {
        &self.header
    }
}

#[derive(Grammar)]
#[tygr(inline)]
pub enum MethodKind {
    Method(Raw<(StringEqCI!("Method"), Space1)>),
    ClassMethod(Raw<(StringEqCI!("ClassMethod"), Space1)>),
    ClientMethod(Raw<(StringEqCI!("ClientMethod"), Space1)>),
}

#[derive(Grammar)]
pub struct FormalSpec {
    open: Raw<(Space, StringEq!("("), Space)>,
    formals: Option<FormalList>,
    close: Raw<(Space, StringEq!(")"))>,
}

impl FormalSpec {
    pub fn formals(&self) -> Vec<&Ranged<Formal>> {
        self.formals
            .iter()
            .flat_map(|formals| formals.0.items.iter())
            .collect()
    }

    pub fn into_formals(self) -> Vec<Ranged<Formal>> {
        self.formals
            .into_iter()
            .flat_map(|formals| formals.0.items)
            .collect()
    }
}

#[derive(Grammar)]
pub struct FormalList(pub VecSep<Ranged<Formal>, Raw<(Space, StringEq!(","), Space)>>);

#[derive(Grammar)]
pub struct Formal {
    pub call_type: Option<Suffix<CallType, Space1>>,
    pub name: Ranged<LocalVariableName>,
    pub variadic: Option<LastEllipsis<(Option<As<Type>>, Space)>>,
    pub as_type: Option<As<Type>>,
    pub default: Option<FormalDefault>,
}

pub type FormalDefault = Prefix<Raw<(Space, StringEq!("="), Space)>, Ranged<FormalDefaultValue>>;

// `= literal`, or `= {expr}`: code of the method, run on entry when the argument wasn't passed.
#[derive(Grammar)]
pub enum FormalDefaultValue {
    Brace {
        open: Raw<(StringEq!("{"), Space)>,
        expr: Ranged<Expr>,
        close: Raw<(Space, StringEq!("}"))>,
    },
    // Braces whose text is no expression, for the checker to report.
    Braces {
        open: StringEq!("{"),
        content: Ranged<OSText>,
        close: StringEq!("}"),
    },
    // `= …`: a declaration's optional argument without a default; IRIS compiles no such source.
    Elided(StringEq!("…")),
    Literal(Literal<FormalNumber>, NotFollowedBy<IsOSExprSafe>),
    // IRIS's own classes carry these, as exported, though its class loader refuses them in source.
    Expression(Expr),
}

#[derive(Grammar, Clone)]
#[tygr(name = "literal")]
pub enum Literal<N: Grammar = Number> {
    String(OSString),
    Number(Option<PlusMinus>, N),
}

// IRIS refuses `1.` and `1.E3` as a formal default, though not in an expression (2026.2).
#[derive(Grammar, Clone)]
#[tygr(inline)]
pub enum FormalNumber {
    FromDigit(
        Digits,
        Option<(StringEq!("."), Digits)>,
        Option<Exponential>,
    ),
    FromDot(StringEq!("."), Digits, Option<Exponential>),
}

#[derive(Grammar)]
pub enum CallType {
    Output(StringEqCI!("Output")),
    ByRef(StringEqCI!("ByRef")),
    ByVal(StringEqCI!("ByVal")),
}

#[derive(Grammar)]
#[tygr(inline)]
pub struct As<Type: Grammar> {
    as_kw: Raw<(Space1, StringEqCI!("As"), AfterAs)>,
    pub ann: Type,
}

// `As%String`, `Extends(A)`, `On(X)`: IRIS takes each without the space, `As` in a bare `#dim` too.
type AfterAs = Either<Space1, NotFollowedBy<IsLetterOrNumberIncludingUnicode>>;

impl<T: Grammar> Deref for As<T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.ann
    }
}

#[derive(Grammar)]
pub struct Parameter {
    keyword: Raw<(StringEqCI!("Parameter"), Space1)>,
    pub name: QuotableClassMemberName,
    pub as_type: Option<As<ParameterType>>,
    pub keywords: Option<KeywordList<FailableKeyword<ParameterKeyword>>>,
    pub default: Option<Prefix<Raw<(Space, StringEq!("="), Space)>, Ranged<ParameterValue>>>,
    semicolon: Raw<(Space, StringEq!(";"))>,
}

// Measured on IRIS 2026.2: a literal, kept as written, or braces whose text IRIS computes when it
// compiles the class; any other expression is refused (#5559), `1.` and `- 5` too.
#[derive(Grammar, Clone)]
pub enum ParameterValue {
    Braces(Brace<Ranged<OSText>>),
    Literal(Literal<FormalNumber>),
}

// KEY=ROBJ_parameter_syntax. Measured on IRIS 2026.2: its class compiler takes any single name
// as a parameter type; here a name that is not listed is a syntax error.
#[derive(Grammar, Clone)]
pub enum ParameterType {
    Boolean(BooleanName, KeywordEnd),
    ClassName(StringEqCI!("CLASSNAME"), KeywordEnd),
    CosCode(StringEqCI!("COSCODE"), KeywordEnd),
    CosExpression(StringEqCI!("COSEXPRESSION"), KeywordEnd),
    CosIdentifier(StringEqCI!("COSIDENTIFIER"), KeywordEnd),
    Integer(StringEqCI!("INTEGER"), KeywordEnd),
    Sql(StringEqCI!("SQL"), KeywordEnd),
    SqlIdentifier(StringEqCI!("SQLIDENTIFIER"), KeywordEnd),
    String(StringEqCI!("STRING"), KeywordEnd),
    Text(StringEqCI!("TEXT"), KeywordEnd),
    ConfigValue(StringEqCI!("CONFIGVALUE"), KeywordEnd),
    // Not documented: IRIS's library declares parameters `As ROWSPEC [ Flags = LIST ]`, a
    // comma-separated column list such as a class query's ROWSPEC. Measured on IRIS 2026.2: a
    // read gives the string as written, with the flag and without it, as for `STRING`.
    RowSpec(StringEqCI!("ROWSPEC"), KeywordEnd),
}

#[derive(Grammar, Clone)]
#[tygr(inline)]
pub enum BooleanName {
    Documented(StringEqCI!("BOOLEAN")),
    // Not documented, and taken for now: IRIS's library classes write these two, and should be
    // fixed to say `BOOLEAN`.
    Bool(StringEqCI!("BOOL")),
    PercentBoolean(StringEqCI!("%Boolean")),
}

// The same type, however each is spelled.
impl PartialEq for ParameterType {
    fn eq(&self, other: &Self) -> bool {
        std::mem::discriminant(self) == std::mem::discriminant(other)
    }
}

#[derive(Grammar)]
pub struct Projection {
    keyword: Raw<(StringEqCI!("Projection"), Space1)>,
    pub name: QuotableClassMemberName,
    pub as_type: Option<As<Type>>,
    pub keywords: Option<KeywordList<FailableKeyword<ProjectionKeyword>>>,
    semicolon: Raw<(Space, StringEq!(";"))>,
}

#[derive(Grammar)]
pub enum Property {
    Simple {
        keyword: Raw<(StringEqCI!("Property"), Space1)>,
        name: QuotableClassMemberName,
        // `As T(...)`, or the parameters alone: the type is then `%String`.
        as_type: Option<Either<As<PropertyType>, TypeParamList>>,
        keywords: Option<KeywordList<FailableKeyword<PropertyKeyword>>>,
        semicolon: Raw<(Space, StringEq!(";"))>,
    },
    // IRIS compiles `As list Of C`, a property's collection, and ignores the collection.
    Relationship {
        keyword: Raw<(StringEqCI!("Relationship"), Space1)>,
        name: QuotableClassMemberName,
        as_type: Option<Either<As<PropertyType>, TypeParamList>>,
        keywords: Option<KeywordList<FailableKeyword<PropertyKeyword>>>,
        semicolon: Raw<(Space, StringEq!(";"))>,
    },
}

impl Property {
    pub fn name(&self) -> &QuotableClassMemberName {
        match &self {
            Property::Simple { name, .. } => name,
            Property::Relationship { name, .. } => name,
        }
    }
    pub fn keywords(&self) -> &Option<KeywordList<FailableKeyword<PropertyKeyword>>> {
        match &self {
            Property::Simple { keywords, .. } => keywords,
            Property::Relationship { keywords, .. } => keywords,
        }
    }
}

#[derive(Grammar)]
pub struct Query {
    keyword: Raw<(StringEqCI!("Query"), Space1)>,
    pub name: QuotableClassMemberName,
    pub formal_spec: Option<FormalSpec>,
    pub return_type: Option<As<Type>>,
    pub keywords: Option<KeywordList<FailableKeyword<QueryKeyword>>>,
    body: MemberBody,
}

impl Query {
    pub fn has_text(&self) -> bool {
        let blank = |c: char| c.is_whitespace() || c == '{' || c == '}';
        !self.body.print().trim_matches(blank).is_empty()
    }
}

#[derive(Grammar)]
pub struct Storage {
    keyword: Raw<(StringEqCI!("Storage"), Space1)>,
    pub name: QuotableClassMemberName,
    pub keywords: Option<KeywordList>,
    open: Raw<(Space, StringEq!("{"), Space)>,
    pub content: Vec<Suffix<StorageElement, Space>>,
    close: Raw<(Space, StringEq!("}"))>,
}

impl Storage {
    /// The trimmed text of the top-level element `name`, if it has any.
    pub fn text(&self, name: &str) -> Option<String> {
        // Measured on IRIS 2026.2: a name matches in any case, and the last of several counts.
        let mut named = self
            .content
            .iter()
            .filter(|element| element.name.eq_ignore_ascii_case(name));
        let nodes = named.next_back()?.content.as_ref().right()?.nodes.iter();
        let text = nodes.map(|node| match node {
            StorageNode::Element(_) => "",
            StorageNode::CData(_, text, _) => &text.0,
            StorageNode::Text(text) => text,
        });
        Some(text.collect::<String>().trim().to_string()).filter(|text| !text.is_empty())
    }
}

#[derive(Grammar)]
#[tygr(validated)]
pub struct StorageElement {
    open: StringEq!("<"),
    pub name: StorageName,
    pub attributes: Vec<Prefix<Space1, StorageAttribute>>,
    space: Space,
    pub content: Either<StringEq!("/>"), StorageContent>,
}

impl Validate for StorageElement {
    const REQUIREMENT: &'static str = "close with the name it opens with";
    fn validate(&self) -> bool {
        match &self.content {
            Either::Left(_) => true,
            Either::Right(content) => *content.name == *self.name,
        }
    }
}

type StorageName = StringOf1<IsLetterOrNumber>;

#[derive(Grammar)]
pub struct StorageAttribute {
    pub name: StorageName,
    eq: Raw<(Space, StringEq!("="), Space)>,
    pub value: StorageValue,
}

#[derive(Grammar)]
pub enum StorageValue {
    DQ(DQ, StringOf<IsStorageDQ>, DQ),
    SQ(SQ, StringOf<IsStorageSQ>, SQ),
}

char_class!(pub IsStorageDQ, "not `\"`, `<` or `&`", |ch| !matches!(ch, '"' | '<' | '&'));
char_class!(pub IsStorageSQ, "not `'`, `<` or `&`", |ch| !matches!(ch, '\'' | '<' | '&'));

#[derive(Grammar)]
pub struct StorageContent {
    open: StringEq!(">"),
    pub nodes: Vec<StorageNode>,
    close: StringEq!("</"),
    name: StorageName,
    end: Raw<(Space, StringEq!(">"))>,
}

// Measured on IRIS 2026.2: no comments and no entities, so `&` and `>` are text.
#[derive(Grammar)]
pub enum StorageNode {
    Element(StorageElement),
    CData(
        StringEq!("<![CDATA["),
        Raw<Vec<(NotFollowedBy<StringEq!("]]>")>, AnyChar)>>,
        StringEq!("]]>"),
    ),
    Text(StringOf1<IsStorageText>),
}

char_class!(pub IsStorageText, "not `<`", |ch| ch != '<');

#[derive(Grammar)]
pub struct Trigger {
    keyword: Raw<(StringEqCI!("Trigger"), Space1)>,
    pub name: QuotableClassMemberName,
    pub keywords: Option<KeywordList<FailableKeyword<TriggerKeyword>>>,
    body: MemberBody,
}

#[derive(Grammar)]
pub enum XData {
    XML(XDataOfXML),
    Other(XDataOfOther),
}

impl XData {
    pub fn name(&self) -> &QuotableClassMemberName {
        match &self {
            XData::XML(xdata_of_xml) => &xdata_of_xml.name,
            XData::Other(xdata_of_other) => &xdata_of_other.name,
        }
    }

    pub fn keywords(&self) -> Option<&KeywordList<FailableKeyword<XDataKeyword>>> {
        match &self {
            XData::XML(xdata_of_xml) => xdata_of_xml.keywords.as_ref().map(|list| &list.0),
            XData::Other(xdata_of_other) => xdata_of_other.keywords.as_ref(),
        }
    }
}

#[derive(Grammar)]
#[tygr(inline)]
pub struct XDataOfXML {
    keyword: Raw<(StringEqCI!("XData"), Space1)>,
    name: QuotableClassMemberName,
    keywords: Option<KeywordListWithMimeTypeIsXML>,
    open: Raw<(Space, StringEq!("{"), Space)>,
    content: XML,
    close: Raw<(Space, StringEq!("}"))>,
}

#[derive(Grammar)]
#[tygr(inline)]
pub struct XDataOfOther {
    keyword: Raw<(StringEqCI!("XData"), Space1)>,
    name: QuotableClassMemberName,
    pub keywords: Option<KeywordList<FailableKeyword<XDataKeyword>>>,
    open: Raw<(Space, StringEq!("{"), Space)>,
    content: Data,
    close: Raw<(Space, StringEq!("}"))>,
}

#[derive(Grammar)]
#[tygr(validated)]
pub struct KeywordListWithMimeTypeIsXML(KeywordList<FailableKeyword<XDataKeyword>>);

impl Validate for KeywordListWithMimeTypeIsXML {
    const REQUIREMENT: &'static str = "have MimeType end with /xml";
    fn validate(&self) -> bool {
        self.0.items().all(|entry| match &***entry {
            Either::Left(XDataKeyword::MimeType(mime_type)) => mime_type.value.0.ends_with("/xml"),
            _ => true,
        })
    }
}

#[derive(Grammar)]
pub enum XMLUnit {
    S(Space1),
    C(XMLComment),
    // `<?xml version="1.0"?>`, which an XData may open with.
    PI(StringEq!("<?"), StringEndsWith<StringEq!("?>")>),
    JS(
        Raw<(StringEqCI!("<script"), HTMLTagContent, StringEq!(">"))>,
        StringEndsWith<StringEqCI!("</script>")>,
    ),
    CSS(
        Raw<(StringEqCI!("<style"), HTMLTagContent, StringEq!(">"))>,
        StringEndsWith<StringEqCI!("</style>")>,
    ),
    Single(XMLSingleTag),
    OpenClose(
        XMLOpenTag,
        Vec<Either<XMLUnit, StringOf1<IsXMLSafe>>>,
        XMLCloseTag,
    ),
    CDATA(StringEqCI!("<![CDATA["), StringEndsWith<StringEqCI!("]]>")>),
}

#[derive(Grammar)]
pub struct XMLCommentOpen(StringEq!("<!--"));
#[derive(Grammar)]
pub struct XMLCommentClose(StringEq!("-->"));
#[derive(Grammar)]
pub struct XMLComment(XMLCommentOpen, StringEndsWith<XMLCommentClose>);

char_class!(pub IsXMLSafe, "xml_safe", |ch| !matches!(ch, '<' | '>'));
char_class!(pub IsXMLTagSafe, "xml_tag_safe", |ch| !matches!(
    ch,
    '<' | '>' | '/' | '"' | '\'' | '!'
));

#[derive(Grammar)]
pub struct XMLSingleTag(StringEqCI!("<"), XMLTagContent, StringEqCI!("/>"));

#[derive(Grammar)]
pub struct XMLOpenTag(StringEqCI!("<"), XMLTagContent, StringEqCI!(">"));

#[derive(Grammar)]
pub struct XMLCloseTag(StringEqCI!("</"), XMLTagContent, StringEqCI!(">"));

#[derive(Grammar)]
pub enum XMLTagContentUnit {
    Txt(StringOf1<IsXMLTagSafe>),
    Str(XMLString),
    // A quote with no closing one is text: IRIS doesn't hold an XData to well-formedness.
    Quote(Either<DQ, SQ>),
}

// An attribute value runs to its closing quote, a `#()#` expression inside allowed: no `\`
// escapes, as a `C:\dir\` path ends in one.
#[derive(Grammar)]
pub enum XMLString {
    DQ(DQ, Vec<Either<HashEmbededOS, IsNotDQ>>, DQ),
    SQ(SQ, Vec<Either<HashEmbededOS, IsNotSQ>>, SQ),
}

char_class!(pub IsNotDQ, "not a double quote", |ch| ch != '"');
char_class!(pub IsNotSQ, "not a single quote", |ch| ch != '\'');
type XMLTagContent = Vec<XMLTagContentUnit>;

#[derive(Grammar)]
pub struct XML(Raw<Vec<XMLUnit>>);

#[derive(Grammar)]
pub enum Member {
    ForeignKey(ForeignKey),
    Index(Index),
    Method(Method),
    Parameter(Parameter),
    Projection(Projection),
    Property(Property),
    Query(Query),
    Storage(Storage),
    Trigger(Trigger),
    XData(XData),
}

impl Member {
    /// The length of the member's declaration: all of it, or what stands in front of its body.
    pub fn header_len(&self) -> usize {
        let printed =
            |parts: &[&dyn Print]| -> usize { parts.iter().map(|part| part.print().len()).sum() };
        match self {
            Member::Method(method) => printed(&[&method.header]),
            Member::Query(Query { body, .. }) | Member::Trigger(Trigger { body, .. }) => {
                printed(&[self]) - printed(&[body])
            }
            Member::Storage(storage) => {
                printed(&[self]) - printed(&[&storage.open, &storage.content, &storage.close])
            }
            Member::XData(XData::XML(XDataOfXML {
                open,
                content,
                close,
                ..
            })) => printed(&[self]) - printed(&[open, content, close]),
            Member::XData(XData::Other(xdata)) => {
                printed(&[self]) - printed(&[&xdata.open, &xdata.content, &xdata.close])
            }
            _ => printed(&[self]),
        }
    }
}

#[derive(Grammar)]
pub struct MemberList {
    open: (Space, StringEq!("{")),
    pub members: VecSep<ImportIncludeGap, Ranged<Member>>,
    close: StringEq!("}"),
}

// IRIS compiles the three in any order, one of each (a repeat fails the load).
#[derive(Grammar)]
pub enum ClassDirective {
    Import(Import),
    Include(IncludeCode),
    IncludeGenerator(IncludeGeneratorCode),
}

impl ClassDirective {
    pub fn gap(&self) -> &ImportIncludeGap {
        match self {
            ClassDirective::Import(d) => &d.gap,
            ClassDirective::Include(d) => &d.gap,
            ClassDirective::IncludeGenerator(d) => &d.gap,
        }
    }
}

#[derive(Grammar)]
#[tygr(validated)]
pub struct ClassDefinitionHeader {
    pub gap_start: ImportIncludeGap,
    pub directives: Vec<ClassDirective>,
    pub class_keyword: (StringEqCI!("Class"), Space1),
    pub name: Ranged<ClassName>,
}

impl Validate for ClassDefinitionHeader {
    const REQUIREMENT: &'static str = "name Import, Include and IncludeGenerator at most once each";
    fn validate(&self) -> bool {
        let count =
            |is: fn(&ClassDirective) -> bool| self.directives.iter().filter(|d| is(d)).count();
        count(|d| matches!(d, ClassDirective::Import(_))) <= 1
            && count(|d| matches!(d, ClassDirective::Include(_))) <= 1
            && count(|d| matches!(d, ClassDirective::IncludeGenerator(_))) <= 1
    }
}

impl ClassDefinitionHeader {
    pub fn import(&self) -> Option<&Import> {
        self.directives.iter().find_map(|d| match d {
            ClassDirective::Import(import) => Some(import),
            _ => None,
        })
    }

    pub fn include(&self) -> Option<&IncludeCode> {
        self.directives.iter().find_map(|d| match d {
            ClassDirective::Include(include) => Some(include),
            _ => None,
        })
    }

    pub fn include_gen(&self) -> Option<&IncludeGeneratorCode> {
        self.directives.iter().find_map(|d| match d {
            ClassDirective::IncludeGenerator(include) => Some(include),
            _ => None,
        })
    }
}

#[derive(Grammar)]
pub struct ClassDefinition {
    header: ClassDefinitionHeader,
    pub extends: Option<Extends>,
    pub keyword_list: Option<KeywordList<FailableKeyword<ClassKeyword>>>,
    pub member_list: MemberList,
    pub gap_end: ImportIncludeGap,
}

impl Deref for ClassDefinition {
    type Target = ClassDefinitionHeader;

    fn deref(&self) -> &Self::Target {
        &self.header
    }
}

type CommandArgument<T> = Prefix<StringEq!(" "), Box<Ranged<T>>>;

#[derive(Grammar)]
pub struct IfConditions {
    pub first: Ranged<ExpressionAfterIf>,
    pub remaining: Vec<Conjunct>,
}

#[derive(Grammar)]
pub struct ElseIfConditions {
    pub first: Ranged<ExpressionAfterElseIf>,
    pub remaining: Vec<Conjunct>,
}

// A condition after the first, behind its comma.
#[derive(Grammar)]
pub struct Conjunct {
    pub comma: CommaSep<LGap>,
    pub expr: Ranged<Expr>,
}

impl Deref for Conjunct {
    type Target = Ranged<Expr>;

    fn deref(&self) -> &Self::Target {
        &self.expr
    }
}

#[derive(Grammar)]
pub struct WhileConditions {
    pub first: Ranged<ExpressionAfterWhile>,
    pub remaining: Vec<Conjunct>,
}

#[derive(Grammar)]
pub struct DoWhileCommand {
    pub kw: KwDo,
    // Not a `Block`: the body must have braces.
    pub iter: CurryBlock<Raw<Vec<MGapUnit>>>,
    gap: Raw<Vec<MGapUnit>>,
    pub kw_while: Ranged<KwWhile>,
    pub cnds: Option<WhileConditions>,
}

#[derive(Grammar)]
pub struct IfCommand {
    pub kw: KwIf,
    pub cnds: Option<IfConditions>,
    pub branches: Option<IfBranches>,
}

#[derive(Grammar)]
pub struct WhileCommand {
    pub kw: KwWhile,
    pub cnds: Option<WhileConditions>,
    pub bdy: CurryBlock,
}

#[derive(Grammar)]
pub struct ForCommand {
    pub kw: KwFor,
    pub iter: Option<SGap1X<ForIterator>>,
    // Some older code does not have an assoicated block
    pub bdy: Option<Ranged<Block>>,
}

#[derive(Grammar)]
pub struct DimCommand {
    pub bare: BareDim,
    pub default: Option<Prefix<SGapXSGap<StringEq!("=")>, Ranged<GenericExpr<(), SGap>>>>,
}

// `#dim a, b As T, c As U`: each group of names has its type; one without takes the next's.
#[derive(Grammar)]
pub struct BareDim {
    pub kw: StringEqCI!("#dim"),
    pub g: SGap1,
    pub declarations: VecSep<DimDeclaration, CommaSep<SGap>>,
}

#[derive(Grammar)]
pub struct DimDeclaration {
    pub name: VecSep<LocalVariableName, CommaSep<SGap>>,
    // The reference makes `As <Type>` mandatory; it is accepted as optional here.
    pub as_type: Ranged<Option<As<DimType>>>,
}

#[derive(Grammar)]
pub struct TryCommand {
    pub kw_try: KwTry,
    pub b1: Ranged<Block>,
    pub dims: Option<TryDims>,
    gap: Raw<Vec<MGapUnit>>,
    pub kw_catch: Ranged<KwCatch>,
    pub catch_target: Option<Prefix<SGap, CatchTarget>>,
    // IRIS refuses a command in place of a `Catch`'s block (ERROR #1045).
    braces: FollowedBy<(BGap, StringEq!("{"))>,
    pub b2: Ranged<Block>,
}

#[derive(Grammar)]
pub struct HCommand {
    pub kw: KwH,
    pub pc: Option<PostCondition>,
    pub e: Option<CommandArgument<VecSep<Expr, CommaSep<LGap>>>>,
}

#[derive(Grammar)]
pub struct JSCommand {
    pub before: JsMarker,
    pub content: EmbeddedJS,
    pub after: StringEq!(">"),
}

#[derive(Grammar)]
pub enum Command {
    Unknown(UnknownCommand),
    DoWhile(DoWhileCommand),
    Do(DoCommand),
    If(IfCommand),
    // Stand-alone ElseIf and Else are needed to process dotted do block, modern tooling should ignore them.
    ElseIf(ElseIfBranch),
    Else(ElseBranch),
    While(WhileCommand),
    For(ForCommand),
    Goto(GotoCommand),
    Break(BreakCommand),
    Quit(QuitCommand),
    ZQuit(ZQuitCommand),
    Return(ReturnCommand),
    Continue(ContinueCommand),

    Dim(DimCommand),
    Set(SetCommand),
    Kill(KillCommand),
    New(NewCommand),
    Merge(MergeCommand),

    Try(TryCommand),
    Throw(ThrowCommand),
    ZTrap(ZTrapCommand),
    ZZDump(ZZDumpCommand),
    Write(WriteCommand),
    Read(ReadCommand),
    Open(OpenCommand),
    Close(CloseCommand),
    Use(UseCommand),

    Lock(LockCommand),
    Halt(HaltCommand),
    Hang(HangCommand),
    H(HCommand),
    Job(JobCommand),

    TStart(TStartCommand),
    TCommit(TCommitCommand),
    TRollback(TRollbackCommand),

    ZWrite(ZWriteCommand),
    ZKill(ZKillCommand),
    ZNspace(ZNspaceCommand),
    Xecute(XecuteCommand),
    View(ViewCommand),

    ZPrint(ZPrintCommand),
    Print(PrintCommand),

    ZBreak(ZBreakCommand),

    MVP(MVPCommand),
    MVC(MVCCommand),

    CallMacro(MacroCall),

    ESQL(
        Either<StringEqCI!("&sql("), StringEqCI!("##sql(")>,
        Box<sql::SQL>,
        StringEq!(")"),
    ),
    HTML(StringEqCI!("&html<"), HTML, StringEq!(">")),
    JS(JSCommand),
    // `ZNAME args`: a user-defined command (`^%ZLANGC00`), documented, unknown to this checker.
    User(UserCommand),
}

#[derive(Grammar)]
pub struct UserCommand {
    pub name: Ranged<UserCommandName>,
    pub pc: Option<PostCondition>,
    pub args: Option<CommandArgument<VecSep<Ranged<Expr>, CommaSep<LGap>>>>,
}

// `Z` and letters, and not a command IRIS has. Validated rather than converted: a word that
// isn't one is `UnknownCommand`'s to report, and a conversion failure's own message would be
// appended to that report.
#[derive(Grammar)]
#[tygr(validated)]
pub struct UserCommandName(pub StringOf1<IsAlphabetic>);

impl Validate for UserCommandName {
    const REQUIREMENT: &'static str = "be Z and letters, and not a command IRIS has";
    fn validate(&self) -> bool {
        let s = self.0.print();
        s.len() > 1
            && s.starts_with(['Z', 'z'])
            && !COMMAND_NAMES.iter().any(|(name, abbr)| {
                name.eq_ignore_ascii_case(&s) || abbr.is_some_and(|a| a.eq_ignore_ascii_case(&s))
            })
    }
}

// `Parse` and a written `Print` rather than `Grammar`: the derived `Print` binds a field at its
// type's span, which a macro argument's hygiene hides.
macro_rules! keyword_command {
    ($($name:ident: $kw:ident $(, $field:ident: $args:ty)?;)*) => { $(
        #[derive(Parse)]
        pub struct $name {
            pub kw: $kw,
            pub pc: Option<PostCondition>,
            $(pub $field: $args,)?
        }

        impl Print for $name {
            fn print_to(&self, buf: &mut String) {
                self.kw.print_to(buf);
                self.pc.print_to(buf);
                $(self.$field.print_to(buf);)?
            }
        }

        impl CommandLike for $name {
            fn keywords(&self, start: usize) -> Vec<KeywordUse> {
                vec![KeywordUse::of(&self.kw, start)]
            }

            fn postcondition(&self) -> Option<&PostCondition> {
                self.pc.as_ref()
            }
        }
    )* };
}

keyword_command! {
    DoCommand: KwDo, args: Option<CommandArgument<VecSep<DoArgument, CommaSep<LGap>>>>;
    GotoCommand: KwGoto, args: Option<CommandArgument<VecSep<GoToArg, CommaSep<LGap>>>>;
    BreakCommand: KwBreak, exp: Option<CommandArgument<Expr>>;
    QuitCommand: KwQuit, exp: Ranged<Option<CommandArgument<Expr>>>;
    ZQuitCommand: KwZQuit, exp: Option<CommandArgument<Expr>>;
    ReturnCommand: KwReturn, exp: Ranged<Option<CommandArgument<Expr>>>;
    ContinueCommand: KwContinue;
    SetCommand: KwSet, assignments:
        CommandArgument<VecSep<Ranged<AllowIndirection<SetArgument>>, CommaSep<LGap>>>;
    KillCommand: KwKill, targets:
        Option<CommandArgument<VecSep<Ranged<AllowMacro<KillArgument>>, CommaSep<LGap>>>>;
    NewCommand: KwNew, targets:
        Option<CommandArgument<VecSep<Ranged<NewArgument>, CommaSep<LGap>>>>;
    MergeCommand: KwMerge, merge_arguments:
        CommandArgument<VecSep<Ranged<MergeArgument>, CommaSep<LGap>>>;
    ThrowCommand: KwThrow, e: Option<CommandArgument<Expr>>;
    ZTrapCommand: KwZTrap, exp: Option<CommandArgument<Expr>>;
    ZZDumpCommand: KwZZDump, exp: CommandArgument<VecSep<Expr, CommaSep<LGap>>>;
    WriteCommand: KwWrite, args: Option<CommandArgument<VecSep<WriteArg, CommaSep<LGap>>>>;
    ReadCommand: KwRead, args: CommandArgument<VecSep<ReadArg, CommaSep<LGap>>>;
    OpenCommand: KwOpen, args: CommandArgument<VecSep<OpenArg, CommaSep<LGap>>>;
    CloseCommand: KwClose, args: CommandArgument<VecSep<CloseArg, CommaSep<LGap>>>;
    UseCommand: KwUse, args: CommandArgument<VecSep<UseArg, CommaSep<LGap>>>;
    LockCommand: KwLock, args: Option<
        CommandArgument<
            VecSep<AllowMacro<(AllowMacro<LockArg>, Option<ReadTimeout>)>, CommaSep<LGap>>,
        >,
    >;
    HaltCommand: KwHalt;
    HangCommand: KwHang, e: CommandArgument<VecSep<Expr, CommaSep<LGap>>>;
    JobCommand: KwJob, args: CommandArgument<VecSep<JobArgument, CommaSep<LGap>>>;
    TStartCommand: KwTStart;
    TCommitCommand: KwTCommit;
    TRollbackCommand: KwTRollback, one: Option<CommandArgument<StringEq!("1")>>;
    ZWriteCommand: KwZWrite, exp: Option<CommandArgument<VecSep<Expr, CommaSep<LGap>>>>;
    ZKillCommand: KwZKill, targets: CommandArgument<VecSep<Ranged<ZKillTarget>, CommaSep<LGap>>>;
    ZNspaceCommand: KwZNspace, e: CommandArgument<Expr>;
    XecuteCommand: KwXecute, args: CommandArgument<VecSep<XecuteArg, CommaSep<LGap>>>;
    ViewCommand: KwView, exp: Option<CommandArgument<VecSep<ViewArgument, CommaSep<LGap>>>>;
    ZPrintCommand: KwZPrint, args: Option<CommandArgument<PrintArgs>>;
    PrintCommand: KwPrint, args: Option<CommandArgument<PrintArgs>>;
    ZBreakCommand: KwZBreak, args: Option<CommandArgument<VecSep<ZBreakArg, CommaSep<LGap>>>>;
    // MVP and MVC are undocumented commands
    MVPCommand: KwMVPrint, args: CommandArgument<VecSep<WriteArg, CommaSep<LGap>>>;
    MVCCommand: KwMVCrt, args: CommandArgument<VecSep<WriteArg, CommaSep<LGap>>>;
}

impl CommandLike for WhileCommand {
    fn keywords(&self, start: usize) -> Vec<KeywordUse> {
        vec![KeywordUse::of(&self.kw, start)]
    }
}

impl CommandLike for ForCommand {
    fn keywords(&self, start: usize) -> Vec<KeywordUse> {
        vec![KeywordUse::of(&self.kw, start)]
    }
}

impl CommandLike for DoWhileCommand {
    fn keywords(&self, start: usize) -> Vec<KeywordUse> {
        vec![KeywordUse::of(&self.kw, start), self.kw_while.spelled()]
    }
}

impl CommandLike for IfCommand {
    fn keywords(&self, start: usize) -> Vec<KeywordUse> {
        let mut keywords = vec![KeywordUse::of(&self.kw, start)];
        if let Some(branches) = &self.branches {
            for eif in &branches.eifs {
                keywords.extend(eif.prefixed.keywords(eif.prefixed.kw.start));
            }
            if let Some(els) = &branches.els {
                keywords.extend(els.prefixed.keywords(els.prefixed.kw.start));
            }
        }
        keywords
    }
}

impl CommandLike for ElseIfBranch {
    fn keywords(&self, _start: usize) -> Vec<KeywordUse> {
        vec![self.kw.spelled()]
    }
}

impl CommandLike for ElseBranch {
    fn keywords(&self, _start: usize) -> Vec<KeywordUse> {
        let mut kw = self.kw.spelled();
        if let (KwElse::Full(_), Some(Block::Curry(_))) = (&*self.kw, self.body.as_deref()) {
            kw.abbr = None;
        }
        vec![kw]
    }
}

impl CommandLike for TryCommand {
    fn keywords(&self, start: usize) -> Vec<KeywordUse> {
        vec![KeywordUse::of(&self.kw_try, start), self.kw_catch.spelled()]
    }
}

impl CommandLike for HCommand {
    fn keywords(&self, start: usize) -> Vec<KeywordUse> {
        vec![KeywordUse {
            kind: KeywordKind::Command,
            start,
            text: self.kw.print(),
            full: if self.e.is_some() { "Hang" } else { "Halt" },
            abbr: Some("H"),
        }]
    }

    fn postcondition(&self) -> Option<&PostCondition> {
        self.pc.as_ref()
    }
}

// `#Dim` is a preprocessor directive, not a command keyword.
impl CommandLike for DimCommand {
    fn keywords(&self, _start: usize) -> Vec<KeywordUse> {
        vec![]
    }
}

impl Command {
    // `None` for what isn't a keyword command: a macro call or embedded SQL/HTML/JS.
    pub fn as_command_like(&self) -> Option<&dyn CommandLike> {
        Some(match self {
            Command::Unknown(unknown) => match unknown.0 {},
            Command::DoWhile(command) => command,
            Command::Do(command) => command,
            Command::If(command) => command,
            Command::While(command) => command,
            Command::For(command) => command,
            Command::Goto(command) => command,
            Command::Break(command) => command,
            Command::Quit(command) => command,
            Command::ZQuit(command) => command,
            Command::Return(command) => command,
            Command::Continue(command) => command,
            Command::Dim(command) => command,
            Command::Set(command) => command,
            Command::Kill(command) => command,
            Command::New(command) => command,
            Command::Merge(command) => command,
            Command::Try(command) => command,
            Command::Throw(command) => command,
            Command::ZTrap(command) => command,
            Command::ZZDump(command) => command,
            Command::Write(command) => command,
            Command::Read(command) => command,
            Command::Open(command) => command,
            Command::Close(command) => command,
            Command::Use(command) => command,
            Command::Lock(command) => command,
            Command::Halt(command) => command,
            Command::Hang(command) => command,
            Command::H(command) => command,
            Command::Job(command) => command,
            Command::TStart(command) => command,
            Command::TCommit(command) => command,
            Command::TRollback(command) => command,
            Command::ZWrite(command) => command,
            Command::ZKill(command) => command,
            Command::ZNspace(command) => command,
            Command::Xecute(command) => command,
            Command::View(command) => command,
            Command::ZPrint(command) => command,
            Command::Print(command) => command,
            Command::ZBreak(command) => command,
            Command::MVP(command) => command,
            Command::MVC(command) => command,
            Command::ElseIf(branch) => branch,
            Command::Else(branch) => branch,
            Command::CallMacro(_)
            | Command::ESQL(..)
            | Command::HTML(..)
            | Command::JS(_)
            | Command::User(_) => {
                return None;
            }
        })
    }
}

impl CommandLike for Command {
    fn keywords(&self, start: usize) -> Vec<KeywordUse> {
        self.as_command_like()
            .map_or_else(Vec::new, |command| command.keywords(start))
    }

    fn postcondition(&self) -> Option<&PostCondition> {
        self.as_command_like()?.postcondition()
    }
}

#[derive(Parse)]
#[tygr(try_from = StringOf1<IsAlphabetic>)]
pub struct UnknownCommand(pub std::convert::Infallible);

impl Print for UnknownCommand {
    fn print_to(&self, _buf: &mut String) {
        match self.0 {}
    }
}

impl TryFrom<StringOf1<IsAlphabetic>> for UnknownCommand {
    type Error = Cow<'static, str>;

    fn try_from(word: StringOf1<IsAlphabetic>) -> Result<Self, Cow<'static, str>> {
        let s = word.as_str();
        // A known command lands here when its own grammar failed right after the word.
        if COMMAND_NAMES.iter().any(|(name, abbr)| {
            name.eq_ignore_ascii_case(s) || abbr.is_some_and(|a| a.eq_ignore_ascii_case(s))
        }) {
            return Err("be followed by a well-formed argument".into());
        }
        Err(format!(
            "be a command; the commands are {}",
            COMMAND_NAMES
                .iter()
                .map(|(name, _)| *name)
                .collect::<Vec<_>>()
                .join(", ")
        )
        .into())
    }
}

#[derive(Grammar)]
pub struct XecuteArg {
    pub arg: XecuteArgEnum,
    pub pc: Option<ArgumentPostCondition>,
}

#[derive(Grammar)]
pub enum XecuteArgEnum {
    Expr(Expr),
    Paren(Paren<ParenXecuteArg>),
}

#[derive(Grammar)]
pub struct ParenXecuteArg {
    lead: MGap,
    pub code: Expr,
    pub params: Vec<Prefix<CommaSep<MGap>, MthArg>>,
    gap: MGap,
}

#[derive(Grammar)]
pub enum ZBreakSign {
    MinusMinus(StringEq!("--")),
    Minus(StringEq!("-")),
    Plus(StringEq!("+")),
}

#[derive(Grammar)]
pub enum ZBreakLocationSpec {
    Watchpoint(Prefix<StringEq!("*"), Variable>),
    SingleStep(StringEq!("$")),
    LineRef(LegacyEntryRef),
}

#[derive(Grammar)]
pub struct ZBreakLocation {
    pub sign: Option<ZBreakSign>,
    pub spec: Option<ZBreakLocationSpec>,
    pub delay: Option<Prefix<StringEq!("#"), Expr>>,
}

#[derive(Grammar)]
pub struct ZBreakLocationArg {
    pub location: ZBreakLocation,
    pub action: Option<Prefix<StringEq!(":"), Option<Expr>>>,
    pub condition: Option<Prefix<StringEq!(":"), Option<Expr>>>,
    pub execute_code: Option<Prefix<StringEq!(":"), Option<Expr>>>,
}

#[derive(Grammar)]
pub enum ZBreakTraceMode {
    On(StringEqCI!("ON")),
    Off(StringEqCI!("OFF")),
    All(StringEqCI!("ALL")),
}

#[derive(Grammar)]
pub enum ZBreakOnOff {
    On(StringEqCI!("ON")),
    Off(StringEqCI!("OFF")),
}

#[derive(Grammar)]
pub enum ZBreakInterruptMode {
    Normal(StringEqCI!("NORMAL")),
    Break(StringEqCI!("BREAK")),
}

#[derive(Grammar)]
pub enum ZBreakStepOption {
    Ext(StringEqCI!("EXT")),
    Method(StringEqCI!("METHOD")),
    Destruct(StringEqCI!("DESTRUCT")),
}

#[derive(Grammar)]
pub enum ZBreakCommandOption {
    Clear(Either<StringEqCI!("/CLEAR"), StringEqCI!("/C")>),
    Debug(
        Either<StringEqCI!("/DEBUG"), StringEqCI!("/D")>,
        Prefix<StringEq!(":"), Expr>,
    ),
    Trace(
        Either<StringEqCI!("/TRACE"), StringEqCI!("/T")>,
        Prefix<StringEq!(":"), ZBreakTraceMode>,
        Option<Prefix<StringEq!(":"), Expr>>,
    ),
    ErrorTrap(
        Either<StringEqCI!("/ERRORTRAP"), StringEqCI!("/E")>,
        Prefix<StringEq!(":"), ZBreakOnOff>,
    ),
    Interrupt(
        Either<StringEqCI!("/INTERRUPT"), StringEqCI!("/I")>,
        Prefix<StringEq!(":"), ZBreakInterruptMode>,
    ),
    Step(
        Either<StringEqCI!("/STEP"), StringEqCI!("/S")>,
        Vec1<Prefix<StringEq!(":"), ZBreakStepOption>>,
    ),
    NoStep(
        Either<StringEqCI!("/NOSTEP"), StringEqCI!("/N")>,
        Vec1<Prefix<StringEq!(":"), ZBreakStepOption>>,
    ),
}

#[derive(Grammar)]
pub enum ZBreakArg {
    Command(ZBreakCommandOption),
    Location(ZBreakLocationArg),
}

#[derive(Grammar)]
pub enum PrintLineRef {
    LabelOffset(Label, Option<(StringEq!("+"), Expr)>),
    Offset(StringEq!("+"), Expr),
}

#[derive(Grammar)]
pub struct PrintArgs {
    pub from: PrintLineRef,
    pub to: Option<Prefix<StringEq!(":"), PrintLineRef>>,
}

#[derive(Grammar)]
#[tygr(inline)]
pub enum ParenedExpr<BeforeFirst = ()> {
    Normal(Prefix<BeforeFirst, Ranged<AtomicExpr>>),
    // The interesting case for BeforeFirst -- When the expression is parenthesized, the BeforeFirst is optional
    Paren(Prefix<Option<BeforeFirst>, ParenExpr>),
}

#[derive(Grammar)]
pub struct DText {
    pub kw: Ranged<FnText>,
    lp: LParen,
    pub arg: DTextArg,
    end: RParen,
}

#[derive(Grammar)]
pub enum DTextArg {
    Label(AllowIndirection<LabelOffsetRoutine>),
    // `$TEXT(+0)`, `$TEXT(+3^rtn)`: an offset with no label.
    Offset(
        Prefix<StringEq!("+"), Ranged<Expr>>,
        Option<ExtendedRoutineReference>,
    ),
}

pub type ArgOf<T> = Wrap<MGap, Ranged<T>, MGap>;
// An argument that may be left empty, as in `$FN(x,,0)`.
pub type OptArgOf<T> = Wrap<MGap, Option<Ranged<T>>, MGap>;
pub type More<T> = Prefix<StringEq!(","), T>;

// ---- Function arguments ---------------------------------------------------------------------
// Every known function parses its arguments generically and `fun_args!` converts them, so a
// wrong number or kind of argument is reported by number rather than as a low-level parse error.
pub type GenericFunArgs = Option<VecSep<ArgOf<Option<FunArg>>, Ranged<StringEq!(",")>>>;

// The commas of a generic argument list, as `commas_of` lists them.
fn arg_commas(args: &GenericFunArgs) -> Vec<CommaAt> {
    let Some(list) = args else {
        return vec![];
    };
    let present = |arg: &ArgOf<Option<FunArg>>| arg.wrapped.start < arg.wrapped.end;
    (list.seps.iter().zip(list.items.windows(2)))
        .filter(|(_, pair)| pair.iter().all(present))
        .filter_map(|(comma, pair)| {
            let (before, after) = (pair[0].suffix.as_str(), pair[1].prefix.as_str());
            CommaAt::of(before, comma.start, after)
        })
        .collect()
}

#[derive(Debug)]
pub enum FunArgError {
    TooMany {
        max: usize,
        given: usize,
    },
    TooFew {
        min: usize,
        given: usize,
    },
    WrongKind {
        index: usize,
        expected: &'static str,
    },
    Unsupported {
        given: usize,
    },
}

impl std::fmt::Display for FunArgError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let plural = |n: usize| if n == 1 { "" } else { "s" };
        match self {
            Self::TooMany { max, given } => write!(
                f,
                "takes at most {max} argument{}, but {given} {} given",
                plural(*max),
                if *given == 1 { "was" } else { "were" }
            ),
            Self::TooFew { min, given } => write!(
                f,
                "takes at least {min} argument{}, but {given} {} given",
                plural(*min),
                if *given == 1 { "was" } else { "were" }
            ),
            Self::WrongKind { index, expected } => {
                write!(f, "argument {index} must be {expected}")
            }
            Self::Unsupported { given } => {
                write!(f, "isn't supported with {given} argument{}", plural(*given))
            }
        }
    }
}

// What one non-empty argument converts into.
pub trait FromFunArg: Sized {
    const EXPECTED: &'static str;
    fn from_fun_arg(arg: Ranged<FunArg>) -> Option<Self>;
}

// A field's ranged payload: `Ranged<T>`, or `Ranged<Option<T>>`/`Option<Ranged<T>>` when the
// argument may be left empty.
pub trait FromOptFunArg: Sized {
    const EXPECTED: &'static str;
    const ACCEPTS_EMPTY: bool;
    fn from_opt_fun_arg(arg: Ranged<Option<FunArg>>) -> Option<Self>;
}

impl<T: FromFunArg> FromOptFunArg for Ranged<T> {
    const EXPECTED: &'static str = T::EXPECTED;
    const ACCEPTS_EMPTY: bool = false;
    fn from_opt_fun_arg(arg: Ranged<Option<FunArg>>) -> Option<Self> {
        let (start, end) = (arg.start, arg.end);
        T::from_fun_arg(arg.transpose()?).map(|t| Ranged::new(start, t, end))
    }
}

impl<T: FromFunArg> FromOptFunArg for Ranged<Option<T>> {
    const EXPECTED: &'static str = T::EXPECTED;
    const ACCEPTS_EMPTY: bool = true;
    fn from_opt_fun_arg(arg: Ranged<Option<FunArg>>) -> Option<Self> {
        if arg.is_none() {
            return Some(arg.map(|_| None));
        }
        <Ranged<T>>::from_opt_fun_arg(arg).map(|r| r.map(Some))
    }
}

impl<T: FromFunArg> FromOptFunArg for Option<Ranged<T>> {
    const EXPECTED: &'static str = T::EXPECTED;
    const ACCEPTS_EMPTY: bool = true;
    fn from_opt_fun_arg(arg: Ranged<Option<FunArg>>) -> Option<Self> {
        if arg.is_none() {
            return Some(None);
        }
        <Ranged<T>>::from_opt_fun_arg(arg).map(Some)
    }
}

fn normal_arg(arg: Ranged<FunArg>) -> Option<Ranged<Expr>> {
    let (start, end) = (arg.start, arg.end);
    match arg.into_inner() {
        FunArg::Normal { expr, expand: None } => Some(Ranged::new(start, expr, end)),
        _ => None,
    }
}

// An expression that is a single operand.
fn into_ops(expr: Expr) -> Option<Ranged<ExprOps<()>>> {
    let GenericExpr { base, ops } = expr.0;
    if !ops.is_empty() {
        return None;
    }
    base.map(|e| match e {
        OpsExpr::Base(e) => Some(e),
        OpsExpr::Prefixed { .. } => None,
    })
    .transpose()
}

fn into_atomic(expr: Expr) -> Option<AtomicExpr> {
    match into_ops(expr)?.into_inner() {
        ExprOps::Base(base) => match *base {
            ParenedExpr::Normal(prefix) => Some(prefix.into_inner().into_inner()),
            ParenedExpr::Paren(..) => None,
        },
        ExprOps::Then { .. } => None,
    }
}

fn into_global_reference(Variable { base, subs }: Variable) -> Option<GlobalReference> {
    match base {
        AllowMacro::Plain(VariableBase::Global(global)) => Some(GlobalReference { global, subs }),
        _ => None,
    }
}

impl FromFunArg for Expr {
    const EXPECTED: &'static str = "an expression";
    fn from_fun_arg(arg: Ranged<FunArg>) -> Option<Self> {
        normal_arg(arg).map(Ranged::into_inner)
    }
}

impl FromFunArg for GetTarget {
    const EXPECTED: &'static str = "a variable or property";
    fn from_fun_arg(arg: Ranged<FunArg>) -> Option<Self> {
        GetTarget::try_from(into_ops(normal_arg(arg)?.into_inner())?).ok()
    }
}

impl FromFunArg for Variable {
    const EXPECTED: &'static str = "a variable";
    fn from_fun_arg(arg: Ranged<FunArg>) -> Option<Self> {
        match into_atomic(normal_arg(arg)?.into_inner())? {
            AtomicExpr::Variable(v) => Some(v),
            _ => None,
        }
    }
}

impl FromFunArg for GlobalReference {
    const EXPECTED: &'static str = "a global reference";
    fn from_fun_arg(arg: Ranged<FunArg>) -> Option<Self> {
        into_global_reference(Variable::from_fun_arg(arg)?)
    }
}

impl FromFunArg for AllowIndirection<Variable> {
    const EXPECTED: &'static str = "a variable";
    fn from_fun_arg(arg: Ranged<FunArg>) -> Option<Self> {
        match into_atomic(normal_arg(arg)?.into_inner())? {
            AtomicExpr::Variable(v) => Some(Self::Plain(v)),
            AtomicExpr::Indirection(ind) => Some(Self::Indirection(ind.map(Box::new))),
            _ => None,
        }
    }
}

// An argument the function reads leniently when it names a variable, taking an undefined one as
// absent (`$LISTBUILD`'s null element, `$BIT`'s empty bit string), and needs otherwise.
#[derive(Print)]
pub enum VarOrExpr {
    Var(AllowIndirection<Variable>),
    Expr(Expr),
}

impl VarOrExpr {
    pub fn as_variable(&self) -> Option<&Variable> {
        match self {
            VarOrExpr::Var(AllowIndirection::Plain(variable)) => Some(variable),
            _ => None,
        }
    }
}

impl FromFunArg for VarOrExpr {
    const EXPECTED: &'static str = "an expression";
    fn from_fun_arg(arg: Ranged<FunArg>) -> Option<Self> {
        let expr = normal_arg(arg)?.into_inner();
        if !matches!(
            expr.as_atomic(),
            Some(AtomicExpr::Variable(_) | AtomicExpr::Indirection(_))
        ) {
            return Some(Self::Expr(expr));
        }
        Some(Self::Var(match into_atomic(expr)? {
            AtomicExpr::Variable(v) => AllowIndirection::Plain(v),
            AtomicExpr::Indirection(ind) => AllowIndirection::Indirection(ind.map(Box::new)),
            _ => return None,
        }))
    }
}

impl FromFunArg for AllowIndirection<GlobalReference> {
    const EXPECTED: &'static str = "a global reference";
    fn from_fun_arg(arg: Ranged<FunArg>) -> Option<Self> {
        match <AllowIndirection<Variable>>::from_fun_arg(arg)? {
            AllowIndirection::Plain(v) => into_global_reference(v).map(Self::Plain),
            AllowIndirection::Indirection(ind) => Some(Self::Indirection(ind)),
        }
    }
}

impl FromFunArg for ExpColExp {
    const EXPECTED: &'static str = "`value:result`";
    fn from_fun_arg(arg: Ranged<FunArg>) -> Option<Self> {
        match arg.into_inner() {
            FunArg::ColonNormal(x) => Some(x),
            _ => None,
        }
    }
}

// One `$CASE` arm after the target: `value:result` or the `:default`.
#[derive(Grammar)]
pub enum CaseArm {
    Branch(ExpColExp),
    Default(ColExp),
}

impl FromFunArg for CaseArm {
    const EXPECTED: &'static str = "`value:result` or `:default`";
    fn from_fun_arg(arg: Ranged<FunArg>) -> Option<Self> {
        match arg.into_inner() {
            FunArg::ColonNormal(x) => Some(Self::Branch(x)),
            FunArg::ColonDefault(x) => Some(Self::Default(x)),
            _ => None,
        }
    }
}

impl FromFunArg for CondValue {
    const EXPECTED: &'static str = "a value or `condition:value`";
    fn from_fun_arg(arg: Ranged<FunArg>) -> Option<Self> {
        let (start, end) = (arg.start, arg.end);
        match arg.into_inner() {
            FunArg::ColonNormal(ExpColExp { e1, kw, e2 }) => Some(CondValue {
                cond: Some(Suffix::new(e1, kw)),
                value: e2,
            }),
            FunArg::Normal { expr, expand: None } => Some(CondValue {
                cond: None,
                value: Ranged::new(start, expr, end),
            }),
            _ => None,
        }
    }
}

impl FromFunArg for PositionArg {
    const EXPECTED: &'static str = "a position";
    fn from_fun_arg(arg: Ranged<FunArg>) -> Option<Self> {
        let (start, end) = (arg.start, arg.end);
        match arg.into_inner() {
            FunArg::Star { kw, md } => Some(Self::Rel { star: kw, md }),
            FunArg::Normal { expr, expand: None } => Some(Self::Abs(Ranged::new(start, expr, end))),
            _ => None,
        }
    }
}

impl FromFunArg for MthArg {
    const EXPECTED: &'static str = "an argument";
    fn from_fun_arg(arg: Ranged<FunArg>) -> Option<Self> {
        let (start, end) = (arg.start, arg.end);
        match arg.into_inner() {
            FunArg::ByRef { dot, target } => Some(Self::ByRef { dot, target }),
            FunArg::Normal { expr, expand } => Some(Self::Expr {
                expr: Ranged::new(start, expr, end),
                expand,
            }),
            _ => None,
        }
    }
}

type Comma = StringEq!(",");

// The generic arguments, consumed field by field by `FunArgField::take`.
pub struct ArgCursor {
    args: std::collections::VecDeque<(Option<Comma>, ArgOf<Option<FunArg>>)>,
    index: usize,
    // `f()` parses as one empty argument; it means no argument at all.
    given: usize,
    min: usize,
    max: Option<usize>,
}

impl ArgCursor {
    fn new(
        args: GenericFunArgs,
        min: usize,
        max: Option<usize>,
        first_accepts_empty: bool,
    ) -> Self {
        let (items, seps) = args.map(|v| (v.items, v.seps)).unwrap_or_default();
        let given = if items.len() == 1 && items[0].wrapped.is_none() && !first_accepts_empty {
            0
        } else {
            items.len()
        };
        let seps = std::iter::once(None).chain(seps.into_iter().map(|sep| Some(sep.into_inner())));
        Self {
            args: seps.zip(items).collect(),
            index: 0,
            given,
            min,
            max,
        }
    }

    // The count is checked before any argument is converted, so an extra argument is reported
    // as such rather than as an earlier one being of the wrong kind.
    fn check_count(&self) -> Result<(), FunArgError> {
        if let Some(max) = self.max
            && self.given > max
        {
            return Err(FunArgError::TooMany {
                max,
                given: self.given,
            });
        }
        if self.given < self.min {
            return Err(self.too_few());
        }
        Ok(())
    }

    fn too_few(&self) -> FunArgError {
        FunArgError::TooFew {
            min: self.min,
            given: self.given,
        }
    }

    fn pop(&mut self) -> Result<(Option<Comma>, ArgOf<Option<FunArg>>), FunArgError> {
        self.args.pop_front().ok_or_else(|| self.too_few())
    }

    fn convert<P: FromOptFunArg>(
        &mut self,
        item: ArgOf<Option<FunArg>>,
    ) -> Result<Wrap<MGap, P, MGap>, FunArgError> {
        self.index += 1;
        item.map(|arg| P::from_opt_fun_arg(arg).ok_or(()))
            .transpose()
            .map_err(|()| match self.given {
                0 => self.too_few(),
                _ => FunArgError::WrongKind {
                    index: self.index,
                    expected: P::EXPECTED,
                },
            })
    }

    fn finish(self) -> Result<(), FunArgError> {
        match self.args.front() {
            Some(_) if self.given > 0 => Err(FunArgError::TooMany {
                max: self.max.unwrap_or(self.index),
                given: self.given,
            }),
            _ => Ok(()),
        }
    }
}

// The shapes an argument field takes: the first argument, a `,`-prefixed later one, either
// optionally, or a variadic tail.
pub trait FunArgField: Sized {
    const REQUIRED: usize;
    const SLOTS: usize;
    // Whether `f()` counts as one (empty) argument for this field rather than none.
    const ACCEPTS_EMPTY: bool = false;
    fn take(cursor: &mut ArgCursor) -> Result<Self, FunArgError>;
}

impl<P: FromOptFunArg> FunArgField for Wrap<MGap, P, MGap> {
    const REQUIRED: usize = 1;
    const SLOTS: usize = 1;
    const ACCEPTS_EMPTY: bool = P::ACCEPTS_EMPTY;
    fn take(cursor: &mut ArgCursor) -> Result<Self, FunArgError> {
        let (_, item) = cursor.pop()?;
        cursor.convert(item)
    }
}

impl<P: FromOptFunArg> FunArgField for Option<Wrap<MGap, P, MGap>> {
    const REQUIRED: usize = 0;
    const SLOTS: usize = 1;
    const ACCEPTS_EMPTY: bool = P::ACCEPTS_EMPTY;
    fn take(cursor: &mut ArgCursor) -> Result<Self, FunArgError> {
        match cursor.args.pop_front() {
            Some((_, item)) if cursor.given > 0 => cursor.convert(item).map(Some),
            _ => Ok(None),
        }
    }
}

impl<P: FromOptFunArg> FunArgField for Prefix<Comma, Wrap<MGap, P, MGap>> {
    const REQUIRED: usize = 1;
    const SLOTS: usize = 1;
    fn take(cursor: &mut ArgCursor) -> Result<Self, FunArgError> {
        let (sep, item) = cursor.pop()?;
        let sep = sep.ok_or_else(|| cursor.too_few())?;
        Ok(Prefix::new(sep, cursor.convert(item)?))
    }
}

impl<P: FromOptFunArg> FunArgField for Option<Prefix<Comma, Wrap<MGap, P, MGap>>> {
    const REQUIRED: usize = 0;
    const SLOTS: usize = 1;
    fn take(cursor: &mut ArgCursor) -> Result<Self, FunArgError> {
        let Some((sep, item)) = cursor.args.pop_front() else {
            return Ok(None);
        };
        let sep = sep.ok_or_else(|| cursor.too_few())?;
        Ok(Some(Prefix::new(sep, cursor.convert(item)?)))
    }
}

impl<P: FromOptFunArg> FunArgField for Vec<Prefix<Comma, Wrap<MGap, P, MGap>>> {
    const REQUIRED: usize = 0;
    const SLOTS: usize = 0;
    fn take(cursor: &mut ArgCursor) -> Result<Self, FunArgError> {
        let mut rest = Vec::new();
        while let Some((sep, item)) = cursor.args.pop_front() {
            let sep = sep.ok_or_else(|| cursor.too_few())?;
            rest.push(Prefix::new(sep, cursor.convert(item)?));
        }
        Ok(rest)
    }
}

// `fun_args!("$NAME" NameArgs { field: ArgOf<Expr>, later: Option<More<ArgOf<Expr>>>, ... })`:
// the arguments of one function, parsed generically and converted field by field.
macro_rules! fun_args {
    ($name:literal $ty:ident { $first:ident : $firstty:ty $(, $field:ident : $fty:ty)* $(,)? }) => {
        #[derive(Parse)]
        #[tygr(name = $name, try_from = GenericFunArgs)]
        pub struct $ty {
            pub $first: $firstty,
            $(pub $field: $fty,)*
            pub commas: Vec<CommaAt>,
        }

        impl Print for $ty {
            fn print_to(&self, buf: &mut String) {
                self.$first.print_to(buf);
                $(self.$field.print_to(buf);)*
            }
        }

        impl TryFrom<GenericFunArgs> for $ty {
            type Error = FunArgError;
            fn try_from(args: GenericFunArgs) -> Result<Self, FunArgError> {
                const MIN: usize = <$firstty as FunArgField>::REQUIRED $(+ <$fty as FunArgField>::REQUIRED)*;
                const SLOTS: usize = <$firstty as FunArgField>::SLOTS $(+ <$fty as FunArgField>::SLOTS)*;
                const VARIADIC: bool = <$firstty as FunArgField>::SLOTS == 0 $(|| <$fty as FunArgField>::SLOTS == 0)*;
                let max = if VARIADIC { None } else { Some(SLOTS) };
                let commas = arg_commas(&args);
                let mut cursor = ArgCursor::new(args, MIN, max, <$firstty as FunArgField>::ACCEPTS_EMPTY);
                cursor.check_count()?;
                let value = Self {
                    $first: FunArgField::take(&mut cursor)?,
                    $($field: FunArgField::take(&mut cursor)?,)*
                    commas,
                };
                cursor.finish()?;
                Ok(value)
            }
        }
    };
}

// `fun_rest!(NameRest for NameArgs { later: More<ArgOf<Expr>>, ... })`: the arguments after the
// first, which `NameArgs` dereferences to and the function has as a `Set` target too (`SetCall`).
macro_rules! fun_rest {
    ($ty:ident for $($args:ident),+ { $($field:ident : $fty:ty),* $(,)? }) => {
        #[derive(Grammar)]
        pub struct $ty {
            $(pub $field: $fty,)*
        }

        impl FunArgField for $ty {
            const REQUIRED: usize = 0 $(+ <$fty as FunArgField>::REQUIRED)*;
            const SLOTS: usize = 0 $(+ <$fty as FunArgField>::SLOTS)*;
            fn take(cursor: &mut ArgCursor) -> Result<Self, FunArgError> {
                Ok(Self { $($field: FunArgField::take(cursor)?,)* })
            }
        }

        $(impl Deref for $args {
            type Target = $ty;
            fn deref(&self) -> &$ty {
                &self.rest
            }
        })+
    };
}

// The functions with named call structs, each dereferencing to its arguments; `Parse` and a
// written `Print` as in `keyword_command!`.
macro_rules! fun_call {
    ($($(#[$doc:meta])* $name:ident: $kw:ty, $args:ty;)*) => { $(
        $(#[$doc])*
        #[derive(Parse)]
        pub struct $name {
            pub kw: $kw,
            pub lp: LParen,
            pub args: $args,
            pub rp: RParen,
        }

        impl Print for $name {
            fn print_to(&self, buf: &mut String) {
                self.kw.print_to(buf);
                self.lp.print_to(buf);
                self.args.print_to(buf);
                self.rp.print_to(buf);
            }
        }

        impl Deref for $name {
            type Target = $args;
            fn deref(&self) -> &$args {
                &self.args
            }
        }
    )* };
}

#[derive(Grammar)]
pub struct CondValue {
    pub cond: Option<CondPrefix>,
    pub value: Ranged<Expr>,
}

type CondPrefix = Suffix<Ranged<Expr>, MGapXMGap<StringEq!(":")>>;

fun_args!("$LIST" ListRangeCallArgs {
    list: ArgOf<Expr>,
    first: More<ArgOf<ExpColExp>>,
    rest: Vec<More<ArgOf<ExpColExp>>>,
});

fun_args!("$LIST" ListPlainCallArgs {
    list: ArgOf<Expr>,
    rest: ListPlainRest,
});

fun_rest!(ListPlainRest for ListPlainCallArgs {
    position: Option<More<ArgOf<PositionArg>>>,
    end: Option<More<ArgOf<PositionArg>>>,
});

fun_args!("$PIECE" PieceCallArgs {
    string: ArgOf<Expr>,
    rest: PieceRest,
});

fun_rest!(PieceRest for PieceCallArgs {
    delimiter: More<ArgOf<Expr>>,
    from: Option<More<ArgOf<PositionArg>>>,
    to: Option<More<OptArgOf<PositionArg>>>,
});

// `$MV(record, field, value, subvalue, ...)`: undocumented (not found in InterSystems docs),
// but used throughout the corpus for MultiValue-BASIC field/value/subvalue addressing, both as
// a read and, like `$PIECE`, as a `SET` target. Modeled with an open-ended `rest` since real
// usage runs from 1 up to 5 trailing positional args and its exact upper bound is unconfirmed.
// Hand-written rather than through `fun_args!`, since `-1::1` separates positions with `:`, any
// of them left empty.
#[derive(Grammar)]
pub struct MVCallArgs {
    pub record: ArgOf<Expr>,
    pub rest: Vec<More<ArgOf<MVPosition>>>,
}

#[derive(Grammar)]
pub struct MVPosition {
    pub first: Option<Ranged<Expr>>,
    pub more: Vec<Ranged<Prefix<SGapXSGap<StringEq!(":")>, Option<Ranged<Expr>>>>>,
}

#[derive(Grammar)]
pub enum PositionArg {
    Rel {
        star: StringEq!("*"),
        md: Option<StarMod>,
    },
    Abs(Ranged<Expr>),
}

fun_args!("$EXTRACT" ExtractCallArgs {
    string: ArgOf<Expr>,
    rest: ExtractRest,
});

fun_rest!(ExtractRest for ExtractCallArgs, WExtractCallArgs {
    from: Option<More<ArgOf<PositionArg>>>,
    to: Option<More<OptArgOf<PositionArg>>>,
});

fun_args!("$LISTGET" ListGetCallArgs {
    list: ArgOf<Expr>,
    position: Option<More<OptArgOf<PositionArg>>>,
    default: Option<More<ArgOf<Expr>>>,
});

fun_args!("$BIT" BitCallArgs {
    bits: ArgOf<VarOrExpr>,
    position: More<ArgOf<Expr>>,
});

fun_args!("$VECTOR" VectorCallArgs {
    vector: ArgOf<VarOrExpr>,
    rest: VectorRest,
});

fun_rest!(VectorRest for VectorCallArgs {
    position: More<ArgOf<Expr>>,
    third: Option<More<ArgOf<Expr>>>,
});

fun_args!("$WEXTRACT" WExtractCallArgs {
    string: ArgOf<Expr>,
    rest: ExtractRest,
});

fun_args!("$PROPERTY" PropertyCallArgs {
    instance: ArgOf<Option<Expr>>,
    property: More<ArgOf<Expr>>,
    indexes: Vec<More<ArgOf<Expr>>>,
});

fun_args!("$SEQUENCE" SequenceCallArgs {
    gvar: ArgOf<GetTarget>,
});

fun_args!("$LISTBUILD" ListBuildArgs {
    first: ArgOf<Option<VarOrExpr>>,
    rest: Vec<More<ArgOf<Option<VarOrExpr>>>>,
});

fun_call! {
    /// `$LIST(list, start1:end1, ...)` -- read-only, not a valid SET target.
    ListRangeCall: Ranged<FnList>, ListRangeCallArgs;
    /// `$LIST(list, position, end)` -- the plain form, settable via `SET`.
    ListPlainCall: Ranged<FnList>, ListPlainCallArgs;
    PieceCall: Ranged<FnPiece>, PieceCallArgs;
    MVCall: Ranged<FnMV>, MVCallArgs;
    ExtractCall: Ranged<FnExtract>, ExtractCallArgs;
    ListGetCall: Ranged<FnListGet>, ListGetCallArgs;
    BitCall: Ranged<FnBit>, BitCallArgs;
    VectorCall: Ranged<FnVector>, VectorCallArgs;
    WExtractCall: Ranged<FnWExtract>, WExtractCallArgs;
    PropertyCall: Either<Ranged<FnProperty>, Ranged<FnZObjProperty>>, PropertyCallArgs;
    SequenceCall: Ranged<FnSequence>, SequenceCallArgs;
    ListBuild: Ranged<FnListBuild>, ListBuildArgs;
}

#[derive(Grammar)]
pub struct ListBuildForSet {
    pub kw: Ranged<FnListBuild>,
    pub lp: LParen,
    pub first: ArgOf<Option<GetTarget>>,
    pub rest: Vec<More<ArgOf<Option<GetTarget>>>>,
    pub rp: RParen,
}

// `SET $LISTGET(var1,var2,...)=list`: any number of variables, a placeholder comma for one to
// skip -- see `SetTargetSource`.
#[derive(Grammar)]
pub struct ListGetForSet {
    pub kw: Ranged<FnListGet>,
    pub lp: LParen,
    pub first: ArgOf<Option<GetTarget>>,
    pub rest: Vec<More<ArgOf<Option<GetTarget>>>>,
    pub rp: RParen,
}

fun_args!("$LENGTH" LengthArgs {
    expression: ArgOf<Expr>,
    delimitor: Option<More<ArgOf<Expr>>>,
});

fun_args!("$DATA" DataArgs {
    variable: ArgOf<GetTarget>,
    target: Option<More<ArgOf<Variable>>>,
});

fun_args!("$ORDER" OrderArgs {
    variable: ArgOf<GetTarget>,
    direction: Option<More<ArgOf<Expr>>>,
    target: Option<More<ArgOf<Variable>>>,
});

fun_args!("$GET" GetArgs {
    variable: ArgOf<GetTarget>,
    default: Option<More<ArgOf<Expr>>>,
});

fun_args!("$CASE" CaseArgs {
    target: ArgOf<Expr>,
    arms: Vec<More<ArgOf<CaseArm>>>,
});

fun_args!("$BITCOUNT" BitCountArgs {
    bits: ArgOf<VarOrExpr>,
    value: Option<More<ArgOf<Expr>>>,
});

fun_args!("$BITFIND" BitFindArgs {
    bits: ArgOf<VarOrExpr>,
    value: More<ArgOf<Expr>>,
    position: Option<More<ArgOf<Expr>>>,
    direction: Option<More<ArgOf<Expr>>>,
});

fun_args!("$CHANGE" ChangeArgs {
    string: ArgOf<Expr>,
    target: More<ArgOf<Expr>>,
    replacement: More<ArgOf<Expr>>,
    occurrences: Option<More<ArgOf<Expr>>>,
    begin: Option<More<ArgOf<Expr>>>,
});

fun_args!("$CHAR" CharArgs {
    first: ArgOf<Expr>,
    rest: Vec<More<ArgOf<Expr>>>,
});

fun_args!("$CLASSNAME" ClassNameArgs {
    oref: OptArgOf<Expr>,
});

fun_args!("$DECIMAL" DecimalArgs {
    num: ArgOf<Expr>,
    digits: Option<More<ArgOf<Expr>>>,
});

fun_args!("$DOUBLE" DoubleArgs {
    num: ArgOf<Expr>,
});

fun_args!("$FNUMBER" FNumberArgs {
    num: ArgOf<Expr>,
    format: Option<More<OptArgOf<Expr>>>,
    decimal: Option<More<ArgOf<Expr>>>,
});

fun_args!("$ISOBJECT" IsObjectArgs {
    expr: ArgOf<Expr>,
});

fun_args!("$INCREMENT" IncrementArgs {
    counter: ArgOf<GetTarget>,
    amount: Option<More<ArgOf<Expr>>>,
});

fun_args!("$LISTDATA" ListDataArgs {
    list: ArgOf<Expr>,
    position: Option<More<ArgOf<Expr>>>,
    var: Option<More<ArgOf<Variable>>>,
});

fun_args!("$LISTNEXT" ListNextArgs {
    list: ArgOf<Expr>,
    ptr: More<ArgOf<Variable>>,
    value: More<ArgOf<Variable>>,
});

// An empty value keeps its element. IRIS refuses a blank there (`"a", ,"c"`); the grammar doesn't.
fun_args!("$LISTUPDATE" ListUpdateArgs {
    list: ArgOf<Expr>,
    position: More<ArgOf<Expr>>,
    value: More<ArgOf<Option<CondValue>>>,
    rest: Vec<More<ArgOf<Option<CondValue>>>>,
});

// An optional argument may be left out of the middle: `$LOCATE(s, re,, start)`.
fun_args!("$LOCATE" LocateArgs {
    string: ArgOf<Expr>,
    regexp: More<ArgOf<Expr>>,
    start: Option<More<OptArgOf<Expr>>>,
    end: Option<More<OptArgOf<Variable>>>,
    val: Option<More<OptArgOf<Variable>>>,
});

fun_args!("$METHOD" MethodArgs {
    instance: ArgOf<Option<Expr>>,
    method: More<ArgOf<Expr>>,
    args: Vec<More<ArgOf<Option<MthArg>>>>,
});

fun_args!("$NAME" NameArgs {
    variable: ArgOf<GetTarget>,
    integer: Option<More<ArgOf<Expr>>>,
});

fun_args!("$PARAMETER" ParameterArgs {
    class: ArgOf<Option<Expr>>,
    parameter: More<ArgOf<Expr>>,
});

fun_args!("$PREFETCHOFF" PrefetchOffArgs {
    first: Option<ArgOf<AllowIndirection<GlobalReference>>>,
    second: Option<More<ArgOf<AllowIndirection<GlobalReference>>>>,
});

fun_args!("$PREFETCHON" PrefetchOnArgs {
    gref: ArgOf<AllowIndirection<GlobalReference>>,
    gref2: Option<More<ArgOf<AllowIndirection<GlobalReference>>>>,
});

fun_args!("$QUERY" QueryArgs {
    reference: ArgOf<GetTarget>,
    direction: Option<More<ArgOf<Expr>>>,
    target: Option<More<ArgOf<Variable>>>,
});

fun_args!("$SELECT" SelectArgs {
    first: ArgOf<ExpColExp>,
    rest: Vec<More<ArgOf<ExpColExp>>>,
});

fun_args!("$SORTBEGIN" SortBeginArgs {
    set_global: ArgOf<AllowIndirection<GlobalReference>>,
});

fun_args!("$SORTEND" SortEndArgs {
    first: Option<ArgOf<Option<AllowIndirection<GlobalReference>>>>,
    dosort: Option<More<ArgOf<Expr>>>,
});

fun_args!("$VECTORDEFINED" VectorDefinedArgs {
    vector: ArgOf<VarOrExpr>,
    position: More<ArgOf<Expr>>,
    value: Option<More<ArgOf<Variable>>>,
});

fun_args!("$VECTOROP" VectorOpArgs {
    op: ArgOf<Expr>,
    first: More<ArgOf<VarOrExpr>>,
    rest: Vec<More<ArgOf<Expr>>>,
});

fun_args!("$WCHAR" WCharArgs {
    first: ArgOf<Expr>,
    rest: Vec<More<ArgOf<Expr>>>,
});

// A parameter may be passed by reference, `.var`, as to a method.
fun_args!("$XECUTE" XecuteArgs {
    code: ArgOf<Expr>,
    params: Vec<More<ArgOf<MthArg>>>,
});

fun_args!("$CLASSMETHOD" ClassMethodArgs {
    classname: ArgOf<Option<Expr>>,
    method: More<ArgOf<Expr>>,
    args: Vec<More<ArgOf<Option<MthArg>>>>,
});

fun_args!("$COMPILE" CompileArgs {
    source: ArgOf<AllowIndirection<Variable>>,
    qspec: More<ArgOf<Expr>>,
    errors: More<ArgOf<Option<Variable>>>,
    object: Option<More<ArgOf<Option<AllowIndirection<Variable>>>>>,
    arg5: Option<More<ArgOf<Option<Expr>>>>,
    arg6: Option<More<ArgOf<Option<Expr>>>>,
    rname: Option<More<ArgOf<Option<Expr>>>>,
});

fun_args!("$ZPREVIOUS" ZPArgs {
    variable: ArgOf<AllowIndirection<Variable>>,
});

fun_args!("$ZORDER" ZOrderArgs {
    variable: ArgOf<GetTarget>,
});

fun_args!("$NEXT" NextArgs {
    variable: ArgOf<AllowIndirection<Variable>>,
});

fun_args!("$ZOBJREF" ZObjRefArgs {
    oref: ArgOf<Expr>,
});

fun_args!("$ZSTRIP" ZStripArgs {
    string: ArgOf<Expr>,
    action: More<ArgOf<Expr>>,
    remchar: Option<More<ArgOf<Option<Expr>>>>,
    keepchar: Option<More<ArgOf<Option<Expr>>>>,
});

fun_args!("$ZDATETIME/$ZDATETIMEH" ZDateTimeArgs {
    value: ArgOf<Expr>,
    rest: Vec<More<ArgOf<Option<Expr>>>>,
});

fun_args!("$ZDATE/$ZDATEH" ZDateArgs {
    value: ArgOf<Expr>,
    rest: Vec<More<ArgOf<Option<Expr>>>>,
});

fun_args!("$ZTIME/$ZTIMEH" ZTimeArgs {
    value: ArgOf<Expr>,
    rest: Vec<More<ArgOf<Option<Expr>>>>,
});

#[derive(Grammar)]
pub enum FunctionCall {
    DText(DText),
    Length {
        kw: Ranged<FnLength>,
        lp: LParen,
        args: LengthArgs,
        rp: RParen,
    },
    Data {
        kw: Ranged<FnData>,
        lp: LParen,
        args: DataArgs,
        rp: RParen,
    },
    Order {
        kw: Ranged<FnOrder>,
        lp: LParen,
        args: OrderArgs,
        rp: RParen,
    },
    Get {
        kw: Ranged<FnGet>,
        lp: LParen,
        args: GetArgs,
        rp: RParen,
    },
    Case {
        kw: Ranged<FnCase>,
        lp: LParen,
        args: CaseArgs,
        rp: RParen,
    },
    Bit(BitCall),
    BitCount {
        kw: Ranged<FnBitCount>,
        lp: LParen,
        args: BitCountArgs,
        rp: RParen,
    },
    BitFind {
        kw: Ranged<FnBitFind>,
        lp: LParen,
        args: BitFindArgs,
        rp: RParen,
    },
    BitLogic {
        kw: Ranged<FnBitLogic>,
        lp: LParen,
        expr: ArgOf<BitLogicExpr>,
        length: Option<More<ArgOf<Expr>>>,
        rp: RParen,
    },
    Change {
        kw: Ranged<FnChange>,
        lp: LParen,
        args: ChangeArgs,
        rp: RParen,
    },
    Char {
        kw: Ranged<FnChar>,
        lp: LParen,
        args: CharArgs,
        rp: RParen,
    },
    ClassName {
        kw: Either<Ranged<FnClassName>, Ranged<FnZObjClass>>,
        lp: LParen,
        args: ClassNameArgs,
        rp: RParen,
    },
    Decimal {
        kw: Ranged<FnDecimal>,
        lp: LParen,
        args: DecimalArgs,
        rp: RParen,
    },
    Double {
        kw: Ranged<FnDouble>,
        lp: LParen,
        args: DoubleArgs,
        rp: RParen,
    },
    Extract(ExtractCall),
    FNumber {
        kw: Ranged<FnFNumber>,
        lp: LParen,
        args: FNumberArgs,
        rp: RParen,
    },
    IsObject {
        kw: Ranged<FnIsObject>,
        lp: LParen,
        args: IsObjectArgs,
        rp: RParen,
    },
    // The "I" case is dangerous
    Increment {
        kw: Either<Ranged<FnIncrement>, Ranged<FnZIncrement>>,
        lp: LParen,
        args: IncrementArgs,
        rp: RParen,
    },
    ListPlain(ListPlainCall),
    ListRange(ListRangeCall),
    ListBuild(ListBuild),
    ListData {
        kw: Ranged<FnListData>,
        lp: LParen,
        args: ListDataArgs,
        rp: RParen,
    },
    ListGet(ListGetCall),
    ListNext {
        kw: Ranged<FnListNext>,
        lp: LParen,
        args: ListNextArgs,
        rp: RParen,
    },
    ListUpdate {
        kw: Ranged<FnListUpdate>,
        lp: LParen,
        args: ListUpdateArgs,
        rp: RParen,
    },
    Locate {
        kw: Ranged<FnLocate>,
        lp: LParen,
        args: LocateArgs,
        rp: RParen,
    },
    MV(MVCall),
    Method {
        kw: Either<Ranged<FnMethod>, Ranged<FnZObjMethod>>,
        lp: LParen,
        args: MethodArgs,
        rp: RParen,
    },
    Name {
        kw: Ranged<FnName>,
        lp: LParen,
        args: NameArgs,
        rp: RParen,
    },
    Parameter {
        kw: Ranged<FnParameter>,
        lp: LParen,
        args: ParameterArgs,
        rp: RParen,
    },
    Piece(PieceCall),
    PrefetchOff {
        kw: Ranged<FnPrefetchOff>,
        lp: LParen,
        args: PrefetchOffArgs,
        rp: RParen,
    },
    PrefetchOn {
        kw: Ranged<FnPrefetchOn>,
        lp: LParen,
        args: PrefetchOnArgs,
        rp: RParen,
    },
    Property(PropertyCall),
    Query {
        kw: Ranged<FnQuery>,
        lp: LParen,
        args: QueryArgs,
        rp: RParen,
    },
    Select {
        kw: Ranged<FnSelect>,
        lp: LParen,
        args: SelectArgs,
        rp: RParen,
    },
    Sequence(SequenceCall),
    SortBegin {
        kw: Ranged<FnSortBegin>,
        lp: LParen,
        args: SortBeginArgs,
        rp: RParen,
    },
    SortEnd {
        kw: Ranged<FnSortEnd>,
        lp: LParen,
        args: SortEndArgs,
        rp: RParen,
    },
    Vector(VectorCall),
    VectorDefined {
        kw: Ranged<FnVectorDefined>,
        lp: LParen,
        args: VectorDefinedArgs,
        rp: RParen,
    },
    VectorOp {
        kw: Ranged<FnVectorOp>,
        lp: LParen,
        args: VectorOpArgs,
        rp: RParen,
    },
    WChar {
        kw: Ranged<FnWChar>,
        lp: LParen,
        args: WCharArgs,
        rp: RParen,
    },
    WExtract(WExtractCall),
    Xecute {
        kw: Ranged<FnXecute>,
        lp: LParen,
        args: XecuteArgs,
        rp: RParen,
    },
    ClassMethod {
        kw: Either<Ranged<FnClassMethod>, Ranged<FnZObjClassMethod>>,
        lp: LParen,
        args: ClassMethodArgs,
        rp: RParen,
    },
    Compile {
        kw: Ranged<FnCompile>,
        lp: LParen,
        args: CompileArgs,
        rp: RParen,
    },
    // Legacy `$ZPREVIOUS(glvn)`/`$ZP`: the last subscript at that level, a one-argument reverse
    // `$ORDER`. Modeled on its own rather than folded into `Order`.
    ZP {
        kw: Ranged<FnZPrevious>,
        lp: LParen,
        args: ZPArgs,
        rp: RParen,
    },
    // Legacy `$ZORDER(glvn)`/`$ZO` and `$NEXT(glvn)`/`$N`: the next node/subscript, like `$ORDER`.
    ZOrder {
        kw: Ranged<FnZOrder>,
        lp: LParen,
        args: ZOrderArgs,
        rp: RParen,
    },
    Next {
        kw: Ranged<FnNext>,
        lp: LParen,
        args: NextArgs,
        rp: RParen,
    },
    // Internal: the object's underlying storage handle, used by system collection classes.
    ZObjRef {
        kw: Ranged<FnZObjRef>,
        lp: LParen,
        args: ZObjRefArgs,
        rp: RParen,
    },
    ZStrip {
        kw: Ranged<FnZStrip>,
        lp: LParen,
        args: ZStripArgs,
        rp: RParen,
    },
    ZDateTime {
        // The `H` forms first: `ZDATETIME` and `ZDT` are prefixes of them.
        kw: Either<Ranged<FnZDateTimeH>, Ranged<FnZDateTime>>,
        lp: LParen,
        args: ZDateTimeArgs,
        rp: RParen,
    },
    ZDate {
        kw: Either<Ranged<FnZDateH>, Ranged<FnZDate>>,
        lp: LParen,
        args: ZDateArgs,
        rp: RParen,
    },
    ZTime {
        kw: Either<Ranged<FnZTimeH>, Ranged<FnZTime>>,
        lp: LParen,
        args: ZTimeArgs,
        rp: RParen,
    },
    // `$ZF(-n, …)` callouts, per selector. `-100` precedes `-1` because
    // `StringEq` matches without a word boundary, so `-1` prefixes `-100`.
    ZFm100 {
        kw: Ranged<FnZF>,
        lp: LParen,
        selector: Wrap<SGap, StringEq!("-100"), SGap>,
        flags: More<ArgOf<Expr>>,
        program: More<ArgOf<Expr>>,
        args: Vec<More<ArgOf<Option<MthArg<Ellipsis>>>>>,
        rp: RParen,
    },
    ZFm1 {
        kw: Ranged<FnZF>,
        lp: LParen,
        selector: Wrap<SGap, StringEq!("-1"), SGap>,
        program: Option<More<ArgOf<Expr>>>,
        // Undocumented, but IRIS takes them.
        extra: Vec<More<ArgOf<Expr>>>,
        rp: RParen,
    },
    ZFm2 {
        kw: Ranged<FnZF>,
        lp: LParen,
        selector: Wrap<SGap, StringEq!("-2"), SGap>,
        program: Option<More<ArgOf<Expr>>>,
        rp: RParen,
    },
    ZFm3 {
        kw: Ranged<FnZF>,
        lp: LParen,
        selector: Wrap<SGap, StringEq!("-3"), SGap>,
        dll: More<ArgOf<Expr>>,
        args: Vec<More<ArgOf<Option<MthArg>>>>,
        rp: RParen,
    },
    ZFm4 {
        kw: Ranged<FnZF>,
        lp: LParen,
        selector: Wrap<SGap, StringEq!("-4"), SGap>,
        n: More<ArgOf<Expr>>,
        // `$ZF(-4,2)` unloads every DLL: no third argument.
        third: Option<More<ArgOf<Expr>>>,
        fourth: Option<More<ArgOf<Expr>>>,
        rp: RParen,
    },
    ZFm5 {
        kw: Ranged<FnZF>,
        lp: LParen,
        selector: Wrap<SGap, StringEq!("-5"), SGap>,
        dll_id: More<ArgOf<Expr>>,
        func_id: More<ArgOf<Expr>>,
        args: Vec<More<ArgOf<Option<MthArg>>>>,
        rp: RParen,
    },
    ZFm6 {
        kw: Ranged<FnZF>,
        lp: LParen,
        selector: Wrap<SGap, StringEq!("-6"), SGap>,
        dll_index: More<ArgOf<Expr>>,
        args: Vec<More<ArgOf<Option<MthArg>>>>,
        rp: RParen,
    },
    ZU {
        kw: Ranged<FnZUtil>,
        args: FunArgList,
    },
    // Every function whose arguments are all plain expressions, parsed with any number of them
    // so the checker can name the extra ones (see `SIMPLE_FUNCTIONS`).
    Simple(SimpleFunctionCall),
    // A hand-written shape above (`$TEXT`, `$BITLOGIC`, `$ZF`) that didn't match: always fails
    // the conversion, with the argument count.
    Generic(GenericFunctionCall),
    // Anything else spelled like a function: accepted here, reported by the checker.
    Unknown(UnknownFunctionCall),
}

impl FunctionCall {
    // The commas between the arguments of a call whose arguments are typed; a `Simple` or
    // `Unknown` call keeps its list, whose commas `commas_of` reads.
    pub fn arg_commas(&self) -> Vec<CommaAt> {
        match self {
            FunctionCall::Length { args, .. } => args.commas.clone(),
            FunctionCall::Data { args, .. } => args.commas.clone(),
            FunctionCall::Order { args, .. } => args.commas.clone(),
            FunctionCall::Get { args, .. } => args.commas.clone(),
            FunctionCall::Case { args, .. } => args.commas.clone(),
            FunctionCall::Bit(call) => call.args.commas.clone(),
            FunctionCall::BitCount { args, .. } => args.commas.clone(),
            FunctionCall::BitFind { args, .. } => args.commas.clone(),
            FunctionCall::Change { args, .. } => args.commas.clone(),
            FunctionCall::Char { args, .. } => args.commas.clone(),
            FunctionCall::ClassName { args, .. } => args.commas.clone(),
            FunctionCall::Decimal { args, .. } => args.commas.clone(),
            FunctionCall::Double { args, .. } => args.commas.clone(),
            FunctionCall::Extract(call) => call.args.commas.clone(),
            FunctionCall::FNumber { args, .. } => args.commas.clone(),
            FunctionCall::IsObject { args, .. } => args.commas.clone(),
            FunctionCall::Increment { args, .. } => args.commas.clone(),
            FunctionCall::ListPlain(call) => call.args.commas.clone(),
            FunctionCall::ListRange(call) => call.args.commas.clone(),
            FunctionCall::ListBuild(call) => call.args.commas.clone(),
            FunctionCall::ListData { args, .. } => args.commas.clone(),
            FunctionCall::ListGet(call) => call.args.commas.clone(),
            FunctionCall::ListNext { args, .. } => args.commas.clone(),
            FunctionCall::ListUpdate { args, .. } => args.commas.clone(),
            FunctionCall::Locate { args, .. } => args.commas.clone(),
            // Hand-written arguments, their commas unplaced; `$MV` is undocumented.
            FunctionCall::MV(_) => vec![],
            FunctionCall::Method { args, .. } => args.commas.clone(),
            FunctionCall::Name { args, .. } => args.commas.clone(),
            FunctionCall::Parameter { args, .. } => args.commas.clone(),
            FunctionCall::Piece(call) => call.args.commas.clone(),
            FunctionCall::PrefetchOff { args, .. } => args.commas.clone(),
            FunctionCall::PrefetchOn { args, .. } => args.commas.clone(),
            FunctionCall::Property(call) => call.args.commas.clone(),
            FunctionCall::Query { args, .. } => args.commas.clone(),
            FunctionCall::Select { args, .. } => args.commas.clone(),
            FunctionCall::Sequence(call) => call.args.commas.clone(),
            FunctionCall::SortBegin { args, .. } => args.commas.clone(),
            FunctionCall::SortEnd { args, .. } => args.commas.clone(),
            FunctionCall::Vector(call) => call.args.commas.clone(),
            FunctionCall::VectorDefined { args, .. } => args.commas.clone(),
            FunctionCall::VectorOp { args, .. } => args.commas.clone(),
            FunctionCall::WChar { args, .. } => args.commas.clone(),
            FunctionCall::WExtract(call) => call.args.commas.clone(),
            FunctionCall::Xecute { args, .. } => args.commas.clone(),
            FunctionCall::ClassMethod { args, .. } => args.commas.clone(),
            FunctionCall::Compile { args, .. } => args.commas.clone(),
            FunctionCall::ZP { args, .. } => args.commas.clone(),
            FunctionCall::ZOrder { args, .. } => args.commas.clone(),
            FunctionCall::Next { args, .. } => args.commas.clone(),
            FunctionCall::ZObjRef { args, .. } => args.commas.clone(),
            FunctionCall::ZStrip { args, .. } => args.commas.clone(),
            FunctionCall::ZDateTime { args, .. } => args.commas.clone(),
            FunctionCall::ZDate { args, .. } => args.commas.clone(),
            FunctionCall::ZTime { args, .. } => args.commas.clone(),
            FunctionCall::ZU { args, .. } => commas_of(&args.wrapped.wrapped),
            // `$BITLOGIC` and `$ZF` parse their arguments in place, commas hidden in them.
            FunctionCall::BitLogic { .. }
            | FunctionCall::ZFm100 { .. }
            | FunctionCall::ZFm1 { .. }
            | FunctionCall::ZFm2 { .. }
            | FunctionCall::ZFm3 { .. }
            | FunctionCall::ZFm4 { .. }
            | FunctionCall::ZFm5 { .. }
            | FunctionCall::ZFm6 { .. }
            | FunctionCall::DText(_)
            | FunctionCall::Simple(_)
            | FunctionCall::Generic(_)
            | FunctionCall::Unknown(_) => vec![],
        }
    }

    // The function's name as written; `None` for a call that names no known function.
    pub fn name(&self) -> Option<KeywordUse> {
        Some(match self {
            FunctionCall::DText(call) => call.kw.spelled(),
            FunctionCall::Length { kw, .. } => kw.spelled(),
            FunctionCall::Data { kw, .. } => kw.spelled(),
            FunctionCall::Order { kw, .. } => kw.spelled(),
            FunctionCall::Get { kw, .. } => kw.spelled(),
            FunctionCall::Case { kw, .. } => kw.spelled(),
            FunctionCall::Bit(call) => call.kw.spelled(),
            FunctionCall::BitCount { kw, .. } => kw.spelled(),
            FunctionCall::BitFind { kw, .. } => kw.spelled(),
            FunctionCall::BitLogic { kw, .. } => kw.spelled(),
            FunctionCall::Change { kw, .. } => kw.spelled(),
            FunctionCall::Char { kw, .. } => kw.spelled(),
            FunctionCall::ClassName { kw, .. } => kw.spelled(),
            FunctionCall::Decimal { kw, .. } => kw.spelled(),
            FunctionCall::Double { kw, .. } => kw.spelled(),
            FunctionCall::Extract(call) => call.kw.spelled(),
            FunctionCall::FNumber { kw, .. } => kw.spelled(),
            FunctionCall::IsObject { kw, .. } => kw.spelled(),
            FunctionCall::Increment { kw, .. } => kw.spelled(),
            FunctionCall::ListPlain(call) => call.kw.spelled(),
            FunctionCall::ListRange(call) => call.kw.spelled(),
            FunctionCall::ListBuild(call) => call.kw.spelled(),
            FunctionCall::ListData { kw, .. } => kw.spelled(),
            FunctionCall::ListGet(call) => call.kw.spelled(),
            FunctionCall::ListNext { kw, .. } => kw.spelled(),
            FunctionCall::ListUpdate { kw, .. } => kw.spelled(),
            FunctionCall::Locate { kw, .. } => kw.spelled(),
            FunctionCall::MV(call) => call.kw.spelled(),
            FunctionCall::Method { kw, .. } => kw.spelled(),
            FunctionCall::Name { kw, .. } => kw.spelled(),
            FunctionCall::Parameter { kw, .. } => kw.spelled(),
            FunctionCall::Piece(call) => call.kw.spelled(),
            FunctionCall::PrefetchOff { kw, .. } => kw.spelled(),
            FunctionCall::PrefetchOn { kw, .. } => kw.spelled(),
            FunctionCall::Property(call) => call.kw.spelled(),
            FunctionCall::Query { kw, .. } => kw.spelled(),
            FunctionCall::Select { kw, .. } => kw.spelled(),
            FunctionCall::Sequence(call) => call.kw.spelled(),
            FunctionCall::SortBegin { kw, .. } => kw.spelled(),
            FunctionCall::SortEnd { kw, .. } => kw.spelled(),
            FunctionCall::Vector(call) => call.kw.spelled(),
            FunctionCall::VectorDefined { kw, .. } => kw.spelled(),
            FunctionCall::VectorOp { kw, .. } => kw.spelled(),
            FunctionCall::WChar { kw, .. } => kw.spelled(),
            FunctionCall::WExtract(call) => call.kw.spelled(),
            FunctionCall::Xecute { kw, .. } => kw.spelled(),
            FunctionCall::ClassMethod { kw, .. } => kw.spelled(),
            FunctionCall::Compile { kw, .. } => kw.spelled(),
            FunctionCall::ZP { kw, .. } => kw.spelled(),
            FunctionCall::ZOrder { kw, .. } => kw.spelled(),
            FunctionCall::Next { kw, .. } => kw.spelled(),
            FunctionCall::ZObjRef { kw, .. } => kw.spelled(),
            FunctionCall::ZStrip { kw, .. } => kw.spelled(),
            FunctionCall::ZDateTime { kw, .. } => kw.spelled(),
            FunctionCall::ZDate { kw, .. } => kw.spelled(),
            FunctionCall::ZTime { kw, .. } => kw.spelled(),
            FunctionCall::ZFm100 { kw, .. } => kw.spelled(),
            FunctionCall::ZFm1 { kw, .. } => kw.spelled(),
            FunctionCall::ZFm2 { kw, .. } => kw.spelled(),
            FunctionCall::ZFm3 { kw, .. } => kw.spelled(),
            FunctionCall::ZFm4 { kw, .. } => kw.spelled(),
            FunctionCall::ZFm5 { kw, .. } => kw.spelled(),
            FunctionCall::ZFm6 { kw, .. } => kw.spelled(),
            FunctionCall::ZU { kw, .. } => kw.spelled(),
            FunctionCall::Simple(call) => call.spelled(),
            FunctionCall::Generic(_) | FunctionCall::Unknown(_) => return None,
        })
    }
}

impl SetTargetFun {
    // An undocumented function has no spelling to hold it to.
    pub fn name(&self) -> Option<KeywordUse> {
        Some(match self {
            SetTargetFun::Piece(call) => call.kw.spelled(),
            SetTargetFun::Extract(call) => call.kw.spelled(),
            SetTargetFun::List(call) => call.kw.spelled(),
            SetTargetFun::ListGet(call) => call.kw.spelled(),
            SetTargetFun::ListBuild(call) => call.kw.spelled(),
            SetTargetFun::Bit(call) => call.kw.spelled(),
            SetTargetFun::Vector(call) => call.kw.spelled(),
            SetTargetFun::WExtract(call) => call.kw.spelled(),
            SetTargetFun::Property(call) => call.kw.spelled(),
            SetTargetFun::Sequence(call) => call.kw.spelled(),
            SetTargetFun::MV(call) => call.kw.spelled(),
            SetTargetFun::Simple(call) => call.spelled(),
            SetTargetFun::Undocumented(_) => return None,
        })
    }
}

pub struct SimpleFunction {
    pub names: &'static [&'static str],
    pub min: usize,
    pub max: usize,
    pub ret: &'static str,
}

impl SimpleFunction {
    // Whether the argument at `index`, from 0, may be left empty. IRIS refuses every other one,
    // as measured.
    pub fn may_be_empty(&self, index: usize) -> bool {
        match self.names[0] {
            "IsValidDouble" | "IsValidNum" | "Number" => index >= 1,
            "ListFromString" | "ListToString" => index == 1,
            "NConvert" | "Replace" | "SConvert" => index >= 2,
            _ => false,
        }
    }
}

// Functions whose arguments are all plain expressions: name (with abbreviations), how many
// arguments they take, and what they return.
pub const SIMPLE_FUNCTIONS: &[SimpleFunction] = &[
    SimpleFunction {
        names: &["ZArcCos"],
        min: 1,
        max: 1,
        ret: "%Numeric",
    },
    SimpleFunction {
        names: &["ZArcSin"],
        min: 1,
        max: 1,
        ret: "%Numeric",
    },
    SimpleFunction {
        names: &["ZArcTan"],
        min: 1,
        max: 1,
        ret: "%Numeric",
    },
    SimpleFunction {
        names: &["ZCos"],
        min: 1,
        max: 1,
        ret: "%Numeric",
    },
    SimpleFunction {
        names: &["ZCot"],
        min: 1,
        max: 1,
        ret: "%Numeric",
    },
    SimpleFunction {
        names: &["ZCsc"],
        min: 1,
        max: 1,
        ret: "%Numeric",
    },
    SimpleFunction {
        names: &["ZSec"],
        min: 1,
        max: 1,
        ret: "%Numeric",
    },
    SimpleFunction {
        names: &["ZSin"],
        min: 1,
        max: 1,
        ret: "%Numeric",
    },
    SimpleFunction {
        names: &["ZTan"],
        min: 1,
        max: 1,
        ret: "%Numeric",
    },
    SimpleFunction {
        names: &["ZAbs"],
        min: 1,
        max: 1,
        ret: "%Numeric",
    },
    SimpleFunction {
        names: &["ZExp"],
        min: 1,
        max: 1,
        ret: "%Numeric",
    },
    SimpleFunction {
        names: &["ZLn"],
        min: 1,
        max: 1,
        ret: "%Numeric",
    },
    SimpleFunction {
        names: &["ZLog"],
        min: 1,
        max: 1,
        ret: "%Numeric",
    },
    SimpleFunction {
        names: &["ZSqr"],
        min: 1,
        max: 1,
        ret: "%Numeric",
    },
    SimpleFunction {
        names: &["ZDAscii", "ZDA"],
        min: 1,
        max: 2,
        ret: "%Integer",
    },
    SimpleFunction {
        names: &["ZLAscii", "ZLA"],
        min: 1,
        max: 2,
        ret: "%Integer",
    },
    SimpleFunction {
        names: &["ZQAscii", "ZQA"],
        min: 1,
        max: 2,
        ret: "%Integer",
    },
    SimpleFunction {
        names: &["ZWAscii", "ZWA"],
        min: 1,
        max: 2,
        ret: "%Integer",
    },
    SimpleFunction {
        names: &["ZHex", "ZH"],
        min: 1,
        max: 1,
        ret: "%String",
    },
    // `$ZDCHAR(n1, n2, ...)` and the three below encode each argument, like `$CHAR`; the
    // documentation shows one.
    SimpleFunction {
        names: &["ZDChar", "ZDC"],
        min: 1,
        max: usize::MAX,
        ret: "%String",
    },
    SimpleFunction {
        names: &["ZLChar", "ZLC"],
        min: 1,
        max: usize::MAX,
        ret: "%String",
    },
    SimpleFunction {
        names: &["ZQChar", "ZQC"],
        min: 1,
        max: usize::MAX,
        ret: "%String",
    },
    SimpleFunction {
        names: &["ZWChar", "ZWC"],
        min: 1,
        max: usize::MAX,
        ret: "%String",
    },
    SimpleFunction {
        names: &["ZWBPack"],
        min: 1,
        max: 1,
        ret: "%String",
    },
    SimpleFunction {
        names: &["ZWPack"],
        min: 1,
        max: 1,
        ret: "%String",
    },
    SimpleFunction {
        names: &["ZWBUnpack"],
        min: 1,
        max: 1,
        ret: "%String",
    },
    SimpleFunction {
        names: &["ZWUnpack"],
        min: 1,
        max: 1,
        ret: "%String",
    },
    SimpleFunction {
        names: &["Ascii", "A"],
        min: 1,
        max: 2,
        ret: "%Integer",
    },
    SimpleFunction {
        names: &["Factor"],
        min: 1,
        max: 2,
        ret: "%String",
    },
    SimpleFunction {
        names: &["Find", "F"],
        min: 2,
        max: 3,
        ret: "%Integer",
    },
    SimpleFunction {
        names: &["INumber", "IN"],
        min: 2,
        max: 3,
        ret: "%Numeric",
    },
    SimpleFunction {
        names: &["IsValidDouble"],
        min: 1,
        max: 4,
        ret: "%Boolean",
    },
    SimpleFunction {
        names: &["IsValidNum"],
        min: 1,
        max: 4,
        ret: "%Boolean",
    },
    SimpleFunction {
        names: &["IsVector"],
        min: 1,
        max: 1,
        ret: "%Boolean",
    },
    SimpleFunction {
        names: &["Justify", "J"],
        min: 2,
        max: 3,
        ret: "%String",
    },
    SimpleFunction {
        names: &["ListFind", "LF"],
        min: 2,
        max: 3,
        ret: "%Integer",
    },
    SimpleFunction {
        names: &["ListFromString", "LFS"],
        min: 1,
        max: 3,
        ret: "%List",
    },
    SimpleFunction {
        names: &["ListLength", "LL"],
        min: 1,
        max: 1,
        ret: "%Integer",
    },
    SimpleFunction {
        names: &["ListSame", "LS"],
        min: 2,
        max: 2,
        ret: "%Boolean",
    },
    SimpleFunction {
        names: &["ListToString", "LTS"],
        min: 1,
        max: 3,
        ret: "%String",
    },
    SimpleFunction {
        names: &["ListValid", "LV"],
        min: 1,
        max: 1,
        ret: "%Boolean",
    },
    SimpleFunction {
        names: &["Match"],
        min: 2,
        max: 2,
        ret: "%Boolean",
    },
    SimpleFunction {
        names: &["MVV"],
        min: 1,
        max: 1,
        ret: "%String",
    },
    SimpleFunction {
        names: &["NConvert", "NC"],
        min: 2,
        max: 3,
        ret: "%String",
    },
    SimpleFunction {
        names: &["Normalize"],
        min: 2,
        max: 2,
        ret: "%Numeric",
    },
    SimpleFunction {
        names: &["Now"],
        min: 0,
        max: 1,
        ret: "%String",
    },
    SimpleFunction {
        names: &["Number", "NUM"],
        min: 1,
        max: 4,
        ret: "%Numeric",
    },
    SimpleFunction {
        names: &["QLength", "QL"],
        min: 1,
        max: 1,
        ret: "%Integer",
    },
    SimpleFunction {
        names: &["QSubscript", "QS"],
        min: 2,
        max: 2,
        ret: "%String",
    },
    SimpleFunction {
        names: &["Random", "R"],
        min: 1,
        max: 1,
        ret: "%Integer",
    },
    SimpleFunction {
        names: &["Replace"],
        min: 3,
        max: 6,
        ret: "%String",
    },
    SimpleFunction {
        names: &["Reverse", "RE"],
        min: 1,
        max: 1,
        ret: "%String",
    },
    SimpleFunction {
        names: &["SConvert", "SC"],
        min: 2,
        max: 4,
        ret: "%Numeric",
    },
    SimpleFunction {
        names: &["Stack", "ST"],
        min: 1,
        max: 2,
        ret: "%String",
    },
    SimpleFunction {
        names: &["Translate", "TR"],
        min: 2,
        max: 3,
        ret: "%String",
    },
    SimpleFunction {
        names: &["View", "V"],
        min: 1,
        max: 3,
        ret: "%String",
    },
    SimpleFunction {
        names: &["WAscii", "WA"],
        min: 1,
        max: 2,
        ret: "%Integer",
    },
    SimpleFunction {
        names: &["WFind", "WF"],
        min: 2,
        max: 3,
        ret: "%Integer",
    },
    SimpleFunction {
        names: &["WIsWide"],
        min: 1,
        max: 1,
        ret: "%Boolean",
    },
    SimpleFunction {
        names: &["WLength", "WL"],
        min: 1,
        max: 2,
        ret: "%Integer",
    },
    SimpleFunction {
        names: &["WReverse", "WRE"],
        min: 1,
        max: 1,
        ret: "%String",
    },
    SimpleFunction {
        names: &["ZBitAnd"],
        min: 2,
        max: 2,
        ret: "%Binary",
    },
    SimpleFunction {
        names: &["ZBitCount"],
        min: 1,
        max: 1,
        ret: "%Integer",
    },
    SimpleFunction {
        names: &["ZBitFind"],
        min: 2,
        max: 3,
        ret: "%Integer",
    },
    SimpleFunction {
        names: &["ZBitGet"],
        min: 2,
        max: 2,
        ret: "%Boolean",
    },
    SimpleFunction {
        names: &["ZBitLen"],
        min: 1,
        max: 1,
        ret: "%Integer",
    },
    SimpleFunction {
        names: &["ZBitNot"],
        min: 1,
        max: 1,
        ret: "%Binary",
    },
    SimpleFunction {
        names: &["ZBitOr"],
        min: 2,
        max: 2,
        ret: "%Binary",
    },
    SimpleFunction {
        names: &["ZBitSet"],
        min: 3,
        max: 3,
        ret: "%Binary",
    },
    SimpleFunction {
        names: &["ZBitStr"],
        min: 1,
        max: 2,
        ret: "%Binary",
    },
    SimpleFunction {
        names: &["ZBitXor"],
        min: 2,
        max: 2,
        ret: "%Binary",
    },
    SimpleFunction {
        names: &["ZBoolean", "ZB"],
        min: 3,
        max: 3,
        ret: "%Integer",
    },
    SimpleFunction {
        names: &["ZConvert", "ZCVT"],
        min: 2,
        max: 4,
        ret: "%String",
    },
    SimpleFunction {
        names: &["ZCrc"],
        min: 2,
        max: 3,
        ret: "%Integer",
    },
    SimpleFunction {
        names: &["ZCyc", "ZC"],
        min: 1,
        max: 1,
        ret: "%Integer",
    },
    SimpleFunction {
        names: &["ZIsWide"],
        min: 1,
        max: 1,
        ret: "%Boolean",
    },
    SimpleFunction {
        names: &["ZName"],
        min: 1,
        max: 3,
        ret: "%Boolean",
    },
    SimpleFunction {
        names: &["ZPosition"],
        min: 2,
        max: 3,
        ret: "%Integer",
    },
    SimpleFunction {
        names: &["ZPower"],
        min: 2,
        max: 2,
        ret: "%Numeric",
    },
    SimpleFunction {
        names: &["ZSearch", "ZSE"],
        min: 1,
        max: 1,
        ret: "%String",
    },
    // `$ZSEEK()` reads the position without moving.
    SimpleFunction {
        names: &["ZSeek"],
        min: 0,
        max: 2,
        ret: "%Integer",
    },
    SimpleFunction {
        names: &["ZVersion"],
        min: 1,
        max: 1,
        ret: "%String",
    },
    SimpleFunction {
        names: &["ZWidth"],
        min: 1,
        max: 2,
        ret: "%Integer",
    },
    SimpleFunction {
        names: &["ZZenkaku"],
        min: 1,
        max: 3,
        ret: "%String",
    },
];

// Arguments past the documented ones that IRIS takes, and the checker reports (A5156): a fourth
// of `$ZBITSET`, and of `$VIEW` in mode -7 alone, which IRIS's own routines pass; in any other mode
// a fourth raises <FUNCTION>.
fn undocumented_extra(function: &SimpleFunction, args: &[Ranged<Option<Expr>>]) -> usize {
    match function.names[0] {
        "ZBitSet" => 1,
        "View" if args.get(1).is_some_and(|mode| mode.print().trim() == "-7") => 1,
        _ => 0,
    }
}

pub fn simple_function(name: &str) -> Option<&'static SimpleFunction> {
    SIMPLE_FUNCTIONS
        .iter()
        .find(|f| f.names.iter().any(|n| n.eq_ignore_ascii_case(name)))
}

#[derive(Grammar)]
#[tygr(validated)]
pub struct SimpleFunctionName(pub StringOf1<IsAlphabetic>);

impl Validate for SimpleFunctionName {
    const REQUIREMENT: &'static str = "be a function taking plain expression arguments";
    fn validate(&self) -> bool {
        simple_function(&self.0.print()).is_some()
    }
}

pub type ExprArgList = ParenList<Ranged<Option<Expr>>>;

#[derive(Grammar)]
pub struct SimpleFunctionCallSource {
    name: Ranged<SimpleFunctionName>,
    args: ExprArgList,
}

#[derive(Parse)]
#[tygr(name = "simple function call", try_from = SimpleFunctionCallSource)]
pub struct SimpleFunctionCall {
    pub name: Ranged<SimpleFunctionName>,
    pub args: ExprArgList,
}

impl SimpleFunctionCall {
    // How many arguments are given: `f()` parses as one empty argument, and means none.
    pub fn given(&self) -> usize {
        match self.args.items.as_slice() {
            [only] if only.is_none() => 0,
            items => items.len(),
        }
    }
}

impl Spelled for SimpleFunctionCall {
    fn spelled(&self) -> KeywordUse {
        let function = simple_function(&self.name.print()).expect("validated on parse");
        KeywordUse {
            kind: KeywordKind::Function,
            start: self.name.start,
            text: self.name.print(),
            full: function.names[0],
            abbr: function.names.get(1).copied(),
        }
    }
}

impl Print for SimpleFunctionCall {
    fn print_to(&self, buf: &mut String) {
        self.name.print_to(buf);
        self.args.print_to(buf);
    }
}

// A `FunArgError` naming its function, for the table-driven functions that share one grammar.
#[derive(Debug)]
pub struct NamedFunArgError(pub String, pub FunArgError);

impl std::fmt::Display for NamedFunArgError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "${} {}", self.0, self.1)
    }
}

impl TryFrom<SimpleFunctionCallSource> for SimpleFunctionCall {
    type Error = NamedFunArgError;
    fn try_from(
        SimpleFunctionCallSource { name, args }: SimpleFunctionCallSource,
    ) -> Result<Self, NamedFunArgError> {
        let function = simple_function(&name.print()).expect("validated by the grammar");
        let call = Self { name, args };
        let named = |err| NamedFunArgError(call.name.print(), err);
        let items = &call.args.items;
        let given = call.given();
        let max = function.max + undocumented_extra(function, items);
        if given > max {
            return Err(named(FunArgError::TooMany { max, given }));
        }
        if given < function.min {
            return Err(named(FunArgError::TooFew {
                min: function.min,
                given,
            }));
        }
        Ok(call)
    }
}

// The functions with a hand-written argument grammar, and how many arguments they take.
const HAND_WRITTEN_ARITY: &[(&[&str], usize, usize)] = &[
    (&["TEXT", "T"], 1, 1),
    (&["BITLOGIC"], 1, 2),
    (&["ZF"], 1, usize::MAX),
];

#[derive(Grammar)]
#[tygr(validated)]
pub struct HandWrittenFunctionName(pub StringOf1<IsAlphabetic>);

impl Validate for HandWrittenFunctionName {
    const REQUIREMENT: &'static str = "be a function with a hand-written argument grammar";
    fn validate(&self) -> bool {
        hand_written_arity(&self.0.print()).is_some()
    }
}

fn hand_written_arity(name: &str) -> Option<(usize, usize)> {
    HAND_WRITTEN_ARITY
        .iter()
        .find(|(names, _, _)| names.iter().any(|n| n.eq_ignore_ascii_case(name)))
        .map(|&(_, min, max)| (min, max))
}

#[derive(Grammar)]
pub struct GenericFunctionCallSource {
    name: HandWrittenFunctionName,
    args: Paren<GenericFunArgs>,
}

#[derive(Parse)]
#[tygr(name = "function call", try_from = GenericFunctionCallSource)]
pub struct GenericFunctionCall {
    pub name: HandWrittenFunctionName,
    pub args: Paren<GenericFunArgs>,
}

impl Print for GenericFunctionCall {
    fn print_to(&self, buf: &mut String) {
        self.name.print_to(buf);
        self.args.print_to(buf);
    }
}

impl TryFrom<GenericFunctionCallSource> for GenericFunctionCall {
    type Error = NamedFunArgError;
    fn try_from(
        GenericFunctionCallSource { name, args }: GenericFunctionCallSource,
    ) -> Result<Self, NamedFunArgError> {
        let (min, max) = hand_written_arity(&name.print()).expect("validated by the grammar");
        let cursor = ArgCursor::new(args.wrapped, min, Some(max), false);
        let err = match cursor.check_count() {
            Err(err) => err,
            Ok(()) => FunArgError::Unsupported {
                given: cursor.given,
            },
        };
        Err(NamedFunArgError(name.print(), err))
    }
}

#[derive(Grammar)]
#[tygr(validated)]
pub struct UnknownFunctionName(pub StringOf1<IsAlphabetic>);

impl Validate for UnknownFunctionName {
    const REQUIREMENT: &'static str = "not be a known function";
    fn validate(&self) -> bool {
        let name = self.0.print();
        !FUNCTION_KEYWORDS.iter().any(|(full, abbr)| {
            full.eq_ignore_ascii_case(&name) || abbr.is_some_and(|a| a.eq_ignore_ascii_case(&name))
        }) && simple_function(&name).is_none()
            && hand_written_arity(&name).is_none()
    }
}

#[derive(Grammar)]
pub struct UnknownFunctionCall {
    pub name: UnknownFunctionName,
    pub args: FunArgList,
}

// Every full function name, hand-written or in `SIMPLE_FUNCTIONS`, for the checker's did-you-mean
// list; the style test keeps it in sync with `FUNCTION_KEYWORDS` and `SIMPLE_FUNCTIONS`.
pub const FUNCTION_NAMES: &[&str] = &[
    "TEXT",
    "LENGTH",
    "DATA",
    "ORDER",
    "GET",
    "CASE",
    "BIT",
    "BITCOUNT",
    "BITFIND",
    "BITLOGIC",
    "CHANGE",
    "CHAR",
    "CLASSNAME",
    "ZOBJCLASS",
    "DECIMAL",
    "DOUBLE",
    "EXTRACT",
    "FNUMBER",
    "FACTOR",
    "FIND",
    "INUMBER",
    "ISOBJECT",
    "ISVALIDDOUBLE",
    "ISVALIDNUM",
    "ISVECTOR",
    "INCREMENT",
    "ZINCREMENT",
    "JUSTIFY",
    "LIST",
    "LISTBUILD",
    "LISTDATA",
    "LISTFIND",
    "LISTFROMSTRING",
    "LISTGET",
    "LISTLENGTH",
    "LISTNEXT",
    "LISTSAME",
    "LISTTOSTRING",
    "LISTUPDATE",
    "LISTVALID",
    "LOCATE",
    "MATCH",
    "METHOD",
    "ZOBJMETHOD",
    "MV",
    "NAME",
    "NCONVERT",
    "NORMALIZE",
    "NOW",
    "NUMBER",
    "PARAMETER",
    "PIECE",
    "PREFETCHOFF",
    "PREFETCHON",
    "PROPERTY",
    "ZOBJPROPERTY",
    "QLENGTH",
    "QSUBSCRIPT",
    "QUERY",
    "RANDOM",
    "REPLACE",
    "REVERSE",
    "SCONVERT",
    "SELECT",
    "SEQUENCE",
    "SORTBEGIN",
    "SORTEND",
    "STACK",
    "TRANSLATE",
    "VECTOR",
    "VECTORDEFINED",
    "VECTOROP",
    "VIEW",
    "WEXTRACT",
    "ASCII",
    "WASCII",
    "WCHAR",
    "WFIND",
    "WISWIDE",
    "WLENGTH",
    "WREVERSE",
    "XECUTE",
    "CLASSMETHOD",
    "ZOBJCLASSMETHOD",
    "COMPILE",
    "ZARCCOS",
    "ZARCSIN",
    "ZARCTAN",
    "ZCOS",
    "ZCOT",
    "ZCSC",
    "ZSEC",
    "ZSIN",
    "ZTAN",
    "ZABS",
    "ZEXP",
    "ZLN",
    "ZLOG",
    "ZSQR",
    "ZDASCII",
    "ZLASCII",
    "ZQASCII",
    "ZWASCII",
    "ZHEX",
    "ZDCHAR",
    "ZLCHAR",
    "ZQCHAR",
    "ZWCHAR",
    "ZWBPACK",
    "ZWPACK",
    "ZWBUNPACK",
    "ZWUNPACK",
    "ZWIDTH",
    "ZCYC",
    "ZISWIDE",
    "ZNAME",
    "ZVERSION",
    "ZPOWER",
    "ZPOSITION",
    "ZCRC",
    "ZBITGET",
    "ZBITAND",
    "ZBITOR",
    "ZBITXOR",
    "ZBITNOT",
    "ZBITCOUNT",
    "ZBITLEN",
    "MVV",
    "ZBITFIND",
    "ZBITSET",
    "ZBITSTR",
    "ZORDER",
    "ZPREVIOUS",
    "NEXT",
    "ZBOOLEAN",
    "ZOBJREF",
    "ZCONVERT",
    "ZZENKAKU",
    "ZSTRIP",
    "ZSEARCH",
    "ZSEEK",
    "ZDATETIMEH",
    "ZDATETIME",
    "ZDATEH",
    "ZDATE",
    "ZTIMEH",
    "ZTIME",
    "ZF",
    "ZUTIL",
];

#[derive(Grammar)]
#[tygr(inline)]
pub enum AtomicExpr {
    DAO(DAO),
    Number(Number),
    Variable(Variable),
    CacheDirectCallback(CacheDirectCallback),
    String(OSString),
    CallSubroutine {
        prefix: StringEq!("$$"),
        label: Ranged<Option<Ranged<AllowIndirection<Label>>>>,
        routine: Option<ExtendedRoutineReference>,
        args: Option<MthArgList>,
    },
    FunctionCall(Prefix<StringEq!("$"), FunctionCall>),
    SpecialVariable {
        sym: StringEq!("$"),
        var: Ranged<SpecialVariable>,
    },
    This(StringEqCI!("##this")),
    Super(Prefix<StringEqCI!("##super"), Ranged<MthArgList>>),
    Class {
        kw: StringEqCI!("##class"),
        cls: Paren<QuotableClassName>,
        // `##class(C)oref.M()` casts `M` to `C`'s on `oref`, a variable or `$this` (documented as
        // "Casting a Method"); a parenthesized `oref` is not.
        oref: Option<CastReceiver>,
    },
    QuoteExpression {
        kw: StringEqCI!("##quoteExp"),
        cls: Paren<Expr>,
    },
    // Evaluated by the compiler; its value is spliced into the source as text.
    CompileTime {
        kw: Either<StringEqCI!("##safeexpression"), StringEqCI!("##expression")>,
        expr: Paren<Expr>,
    },
    QuoteString {
        kw: StringEqCI!("##quote"),
        cls: MacroArgList,
    },
    Member {
        member: Prefix<StringEq!(".."), Ranged<MemberRef>>,
        args: Option<Ranged<MthArgList>>,
    },
    BeginQuoteEndQuote(
        StringEqCI!("##beginquote"),
        StringEndsWith<StringEqCI!("##EndQuote")>,
    ),
    // Indirection is eval
    Indirection(Ranged<Indirection>),
}

#[derive(Grammar)]
#[tygr(inline)]
pub struct ExprOpsStruct<BeforeFirst> {
    pub base: Box<Ranged<ParenedExpr<BeforeFirst>>>,
    pub ops: Vec<SufOp>,
}

#[derive(Parse)]
#[tygr(inline, try_from_infallible = ExprOpsStruct<BeforeFirst>)]
pub enum ExprOps<BeforeFirst> {
    Base(Box<ParenedExpr<BeforeFirst>>),
    Then {
        base: Box<Ranged<ExprOps<BeforeFirst>>>,
        op: SufOp,
    },
}

impl<BeforeFirst: Print> Print for ExprOps<BeforeFirst> {
    fn print_to(&self, buf: &mut String) {
        match self {
            ExprOps::Base(base) => base.print_to(buf),
            ExprOps::Then { base, op } => {
                base.print_to(buf);
                op.print_to(buf);
            }
        }
    }
}

impl<BeforeFirst: Parse> From<ExprOpsStruct<BeforeFirst>> for ExprOps<BeforeFirst> {
    fn from(value: ExprOpsStruct<BeforeFirst>) -> Self {
        let start = value.base.start;
        let mut end = value.base.end;
        let mut base = Self::Base(Box::new(value.base.into_inner()));
        // IRIS 2026.2 compiles a member after a parameter only in a value and only after the first
        // parameter of a chain that `..` or `##class(C)` starts. It is accepted everywhere here:
        // `(o.#P).Foo()` and `..#P.Foo()` show nothing is wrong with it.
        for op in value.ops {
            let op_end = op.args.as_ref().map_or(op.mem.end, |args| args.end);
            base = Self::Then {
                base: Box::new(Ranged::new(start, base, end)),
                op,
            };
            end = op_end;
        }
        base
    }
}

#[derive(Grammar)]
#[tygr(inline)]
pub enum OpsExpr<BeforeFirst = ()> {
    Base(ExprOps<BeforeFirst>),
    Prefixed {
        op: Wrap<BeforeFirst, PrefixOperator, MGap>,
        remaining: Box<Ranged<OpsExpr<()>>>,
    },
}

#[derive(Grammar)]
#[tygr(name = "Expression")]
pub struct Expr(GenericExpr);

impl Deref for Expr {
    type Target = GenericExpr;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[derive(Grammar)]
pub struct ExpressionAfterIf(GenericExpr<StringEq!(" ")>);

impl Deref for ExpressionAfterIf {
    type Target = GenericExpr<StringEq!(" ")>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

// Unlike `If`, `ElseIf` is never argumentless, and IRIS takes any same-line gap before its
// condition, spaces, tabs and comments, or none before a parenthesis, `ElseIf(x)`, where `If` wants
// the one space.
#[derive(Grammar)]
pub struct ExpressionAfterElseIf(GenericExpr<SGap1>);

impl Deref for ExpressionAfterElseIf {
    type Target = GenericExpr<SGap1>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[derive(Grammar)]
pub struct ExpressionAfterWhile(GenericExpr<LGap>);

impl Deref for ExpressionAfterWhile {
    type Target = GenericExpr<LGap>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[derive(Grammar)]
pub struct ExpressionAfterColon(GenericExpr<(), ()>);

impl Deref for ExpressionAfterColon {
    type Target = GenericExpr<(), ()>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

// An argument's postconditional takes blanks behind its colon and before an operator, which a
// command's does not (measured: `Do Step:x > 2` runs; `Do:x > 2 Step` is ERROR #1002).
#[derive(Grammar)]
pub struct ExpressionAfterArgument(GenericExpr<SGap, SGap>);

impl Deref for ExpressionAfterArgument {
    type Target = GenericExpr<SGap, SGap>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[derive(Grammar)]
pub struct GenericExpr<BeforeFirst = (), BetweenInfix = MGap> {
    pub base: Ranged<OpsExpr<BeforeFirst>>,
    pub ops: Vec<Ranged<InfixOperation<BetweenInfix>>>,
}

impl Expr {
    pub fn as_variable(&self) -> Option<&Variable> {
        match self.as_atomic()? {
            AtomicExpr::Variable(this) => Some(this),
            _ => None,
        }
    }
}

impl<BeforeFirst, BetweenInfix> GenericExpr<BeforeFirst, BetweenInfix> {
    // The one atom this is, under no operator and in no parentheses.
    pub fn as_atomic(&self) -> Option<&AtomicExpr> {
        if !self.ops.is_empty() {
            return None;
        }
        let OpsExpr::Base(ExprOps::Base(this)) = self.base.deref() else {
            return None;
        };
        let ParenedExpr::Normal(this) = this.deref() else {
            return None;
        };
        Some(this.deref().deref())
    }
}

pub type ParenExpr = Paren<Wrap<MGap, Expr, MGap>>;

pub type ParenList<Item> = Paren<MGapXMGap<VecSep<Item, CommaSep<MGap>>>>;
pub type MthArgList = ParenList<Ranged<Option<MthArg>>>;
pub type FunArgList = ParenList<Ranged<Option<FunArg>>>;

char_class!(pub IsSpaceOrTab, "space", |ch| matches!(ch, ' ' | '\t'));

pub type SpaceOrTab = Hidden<StringOf<IsSpaceOrTab>>;
pub type SpaceOrTab1 = Hidden<StringOf1<IsSpaceOrTab>>;

// https://docs.intersystems.com/iris20262/csp/docbook/DocBook.UI.Page.cls?KEY=RCOS_appx_identifiers#RCOS_appx_identifiers_cos_routines
#[derive(Grammar, Clone, PartialEq, Eq)]
pub struct RoutineNameAndLabel {
    head: IsLetterOrPercent,
    body: Option<(
        Vec<(StringOf<IsLetterOrNumberIncludingUnicode>, StringEq!("."))>,
        StringOf1<IsLetterOrNumberIncludingUnicode>,
    )>,
}

#[derive(Grammar)]
pub enum Label {
    Standard(RoutineNameAndLabel),
    // Some old code allows numeric labels
    Lecacy(StringOf1<IsLetterOrNumber>),
}

char_class!(pub IsMacroNameChar, "macro_name_char", |ch| {
    is_letter(ch) || ch.is_ascii_digit() || ch == '%'
});

#[derive(Grammar, Clone)]
pub struct MacroName(pub Ranged<MacroNameText>);

#[derive(Grammar, Clone)]
pub struct MacroNameText(StringOf1<IsMacroNameChar>);

// A literal, then `+`, `-` or `_` and a literal or a parenthesized such sum, which IRIS folds when
// compiling: `a=1+(2+3)` is 6, while `a=2*3`, `a=1+x` and `a=(1)` are refused (2026.2).
#[derive(Grammar)]
pub struct LabelDefault {
    pub literal: Literal,
    pub ops: ConstOps,
}

pub type ConstOps = Vec<(MGapXMGap<Either<PlusMinus, StringEq!("_")>>, ConstOperand)>;

#[derive(Grammar)]
#[tygr(name = "constant")]
pub enum ConstOperand {
    Literal(Literal),
    Paren {
        open: Raw<(StringEq!("("), MGap)>,
        first: Box<ConstOperand>,
        ops: ConstOps,
        close: Raw<(MGap, StringEq!(")"))>,
    },
}

/// `methodimpl` is how IRIS marks a method's compiled code in a class's `.int` routine.
#[derive(Grammar)]
pub enum ScopeKeyword {
    Private(StringEqCI!("Private")),
    Public(StringEqCI!("Public")),
    MethodImpl(StringEqCI!("methodimpl")),
}

pub type RoutineName = RoutineNameAndLabel;

#[derive(Grammar)]
pub enum RoutineType {
    Inc(StringEqCI!("INC")),
    Int(StringEqCI!("INT")),
    Mac(StringEqCI!("MAC")),
}

pub type RoutineTypeSpec = Wrap<StringEq!("["), RoutineAttributes, StringEq!("]")>;

/// `[Type=INT]`, with `LanguageMode=6` on a routine whose mode is not 0 and `Generated` on one IRIS
/// generated: `[Type=INT,LanguageMode=6,Generated]` from a namespace, without the type when it is
/// the file's. IRIS reads them in any order. `Generated` is undocumented and parsed for what it is.
#[derive(Grammar)]
pub struct RoutineAttributes(VecSep<RoutineAttribute, StringEq!(",")>);

#[derive(Grammar)]
pub enum RoutineAttribute {
    Type(Prefix<Raw<(StringEqCI!("Type"), StringEq!("="))>, RoutineType>),
    LanguageMode(Raw<(StringEqCI!("LanguageMode"), StringEq!("="), Digits)>),
    Generated(StringEqCI!("Generated")),
}

impl RoutineAttributes {
    pub fn routine_type(&self) -> Option<&RoutineType> {
        self.0.items.iter().find_map(|attribute| match attribute {
            RoutineAttribute::Type(routine_type) => Some(&**routine_type),
            _ => None,
        })
    }

    pub fn generated(&self) -> bool {
        (self.0.items.iter()).any(|attribute| matches!(attribute, RoutineAttribute::Generated(_)))
    }
}

#[derive(Grammar)]
pub struct RoutineHeader {
    keyword: Raw<(StringEqCI!("ROUTINE"), SpaceOrTab1)>,
    pub name: Ranged<RoutineName>,
    pub type_spec: Option<SpaceThen<RoutineTypeSpec>>,
}

pub type SpaceThen<T> = Prefix<SpaceOrTab, T>;

#[derive(Grammar)]
pub struct ParameterEntry {
    pub by_ref: Option<StringEq!("&")>,
    pub param: Ranged<LocalVariableName>,
    pub expand: Option<LastEllipsis>,
    pub default: Option<Prefix<Raw<Wrap<MGap, StringEq!("="), MGap>>, LabelDefault>>,
}

pub type ParameterList = Wrap<
    Raw<(StringEq!("("), MGap)>,
    Option<VecSep<ParameterEntry, Raw<(MGap, StringEq!(","), MGap)>>>,
    Raw<(MGap, StringEq!(")"))>,
>;

pub type PublicVarList = Wrap<
    Raw<(StringEq!("["), MGap)>,
    Option<VecSep<Ranged<AllowMacro<LocalVariableName>>, Raw<(MGap, StringEq!(","), MGap)>>>,
    Raw<(MGap, StringEq!("]"))>,
>;

// https://docs.intersystems.com/iris20262/csp/docbook/DocBook.UI.Page.cls?KEY=ALEGROU#ALEGROU_subrssyntax
#[derive(Grammar)]
pub struct SubroutineHeader {
    // It is weird but some subroutine headers are integer
    pub label: Ranged<Label>,
    pub params: Option<SpaceThen<ParameterList>>,
    pub scope: Option<SpaceThen<ScopeKeyword>>,
}

// Subroutine can't includes its ending \n because some files doesn't end with a newline
#[derive(Grammar)]
pub struct Subroutine {
    pub header: AllowMacro<SubroutineHeader>,
    pub body: Ranged<RoutineMain>,
}

// https://docs.intersystems.com/iris20262/csp/docbook/DocBook.UI.Page.cls?KEY=GCOS_procedures#GCOS_procedures_procsyntax
#[derive(Grammar)]
pub struct ProcedureHeader {
    pub label: Ranged<Label>,
    // `lab {` without one IRIS refuses (ERROR #1026).
    pub params: SpaceThen<ParameterList>,
    pub publics: Option<Prefix<StringOf<IsWhitespace>, AllowMacro<PublicVarList>>>,
    pub scope: Option<SpaceThen<ScopeKeyword>>,
}

#[derive(Grammar)]
pub struct Procedure {
    pub header: Ranged<AllowMacro<ProcedureHeader>>,
    gap: Raw<VecSep<SGap, NL>>,
    pub body: Ranged<Brace<ProcedureBody>>,
    end: Raw<EndOfLine>,
    pub trailer: Option<ProcedureTrailer>,
}

// Bare `#dim` lines between a Try block and its `Catch`, one to a line: the preprocessor drops
// each, so IRIS takes them. A default would leave a `Set` there, and one on the block's own line
// takes the `Catch` with it; IRIS refuses both, and neither parses.
#[derive(Grammar)]
pub struct TryDims {
    pub lines: Vec1<Prefix<Raw<(Vec1<NL>, SGap)>, Ranged<BareDim>>>,
    end: Raw<Vec1<NL>>,
}

// Command lines after a procedure's `}` and before the next label: IRIS compiles them, though only
// an offset reaches them. The lookahead for a line keeps an empty main from taking the newlines
// the next label is parted by.
#[derive(Grammar)]
#[tygr(inline)]
pub struct ProcedureTrailer {
    gap: Raw<(Vec1<NL>, NotFollowedBy<NotFollowedBy<SGap1>>)>,
    pub lines: Ranged<RoutineMain>,
}

#[derive(Grammar)]
pub struct ProcedureBody {
    // The first line needs no space and does not permit dots
    pub main: ProcedureMain,
    pub subroutines: Option<Prefix<Raw<Vec1<NL>>, VecSep<RoutineElement, Raw<Vec1<NL>>>>>,
    end: Raw<VecSep<SGap, NL>>,
}

// RoutineElements can't includes its ending \n because some files doesn't end with a newline
#[derive(Grammar)]
pub enum RoutineElement {
    // Procedure must be attempted first because subroutine header can match procedure header
    Procedure(Procedure),
    Subroutine(Subroutine),
}

#[derive(Grammar)]
pub struct Routine {
    pub header: RoutineHeader,
    pub main: RoutineMain,
    pub subroutines: Option<Subroutines>,
    end: Raw<(VecSep<SGap, NL>, Option<LineComment>)>,
}

// The labels after the main body, each behind the newlines, comment lines among them, that part
// it from what precedes it.
#[derive(Grammar)]
#[tygr(inline)]
pub struct Subroutines {
    pub gap: Raw<Vec1<NL>>,
    pub list: VecSep<RoutineElement, Raw<Vec1<NL>>>,
}

impl Deref for Subroutines {
    type Target = VecSep<RoutineElement, Raw<Vec1<NL>>>;

    fn deref(&self) -> &Self::Target {
        &self.list
    }
}

#[derive(Grammar)]
pub struct RoutineWithMacro {
    pub header: RoutineHeader,
    pub macroed_units: Vec<Ranged<MacroedUnit>>,
}

#[derive(Grammar, Clone)]
pub enum MacroedUnit {
    Redex(MacroRedex),
    Plain(Raw<Vec1<(NotFollowedBy<MacroRedex>, AnyChar)>>),
}

char_class!(pub IsNotCloseParen, "not_close_paren", |ch| ch != ')');

#[derive(Grammar, Clone)]
pub enum MacroRedex {
    // `##lit(text)`: `text` verbatim, shielded from expansion.
    Lit(
        StringEqCI!("##lit("),
        StringOf<IsNotCloseParen>,
        StringEq!(")"),
    ),
    // `##beginlit text ##endlit`: the same, undocumented, in IRIS's own includes.
    BeginLit(
        StringEqCI!("##beginlit"),
        Raw<Vec<(NotFollowedBy<StringEqCI!("##endlit")>, AnyChar)>>,
        StringEqCI!("##endlit"),
    ),
    H(HMacro),
    // Passed through whole, so a `;` inside (`&nbsp;`, a JavaScript statement) isn't a comment.
    Embedded(Raw<EmbeddedBlock>),
    // Passed through whole, so a `//` or `;` inside isn't a line comment eating the `*/`.
    RC(RangeComment),
    LC(LineComment),
    DDD(MacroCall),
    STR(OSString),
}

#[derive(Grammar)]
pub enum EmbeddedBlock {
    Html(StringEqCI!("&html<"), HTML, StringEq!(">")),
    Js(JsMarker, EmbeddedJS, StringEq!(">")),
}

pub type JsMarker = Either<StringEqCI!("&js<"), StringEqCI!("&javascript<")>;

// - CommandLine can't includes its ending \n because some files doesn't end with a newline
#[derive(Grammar)]
pub struct CommandLine<Start> {
    start_of_line: Start,
    // some old routines contain no space between the last dot and the first command
    pub periods: Vec<(StringEq!("."), SGap)>,
    pub commands: Option<VecSep<Ranged<Command>, SGap1>>,
}

// Main Blocks should never ends with '\n'
// RoutineMain requires some prefixing space, while ProcedureMain does not
#[derive(Grammar)]
pub struct ProcedureMain {
    pub line_1: Option<CommandLine<SGap>>,
    pub line_n: Option<Prefix<Raw<Vec1<NL>>, VecSep<CommandLine<LineStart>, Raw<Vec1<NL>>>>>,
}

char_class!(pub IsNotHash, "not_hash", |ch| ch != '#');

// A command line starts with whitespace (column 0 is for labels) -- except a `#dim` at column 0.
pub type LineStart = Either<SGap1, NotFollowedBy<IsNotHash>>;

#[derive(Grammar)]
pub struct RoutineMain {
    pub line_1: Option<CommandLine<SGap1>>,
    pub line_n: Option<Prefix<Raw<Vec1<NL>>, VecSep<CommandLine<SGap1>, Raw<Vec1<NL>>>>>,
}

#[derive(Grammar, Clone)]
#[tygr(inline)]
pub enum LineCommentStart {
    LLLineComment(StringEq!("//")),
    ELineComment(StringEq!(";")),
    HELineComment(StringEq!("#;")),
    HHELineComment(StringEq!("##;")),
    // `##lit(;...)` shields a `;` from the preprocessor; once expanded it's this comment. Only
    // the unexpanded (standalone parser) path sees it spelled out.
    LitELineComment(StringEqCI!("##lit(;")),
}

#[derive(Grammar)]
pub struct EndOfLine {
    gap: SGap,
    comment: Option<LineComment>,
}

#[cfg(test)]
mod regression_tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn routine(body: &str) -> Result<(), Error> {
        Routine::parse(&format!("ROUTINE r [Type=MAC]\n{body}")).map(drop)
    }

    fn methods(cls: &ClassDefinition) -> Vec<&Method> {
        cls.member_list
            .members
            .seps
            .iter()
            .filter_map(|member| match member.deref() {
                Member::Method(method) => Some(method),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn storage_special_variable() {
        routine(" w $STORAGE,$ST,$S,$SY,$STACK,$SYSTEM\n").expect("Ok");
    }

    #[test]
    fn routine_names_carry_no_caret() {
        routine(" d ^%ZSTART,^ZWELCOME,^%ZLANGC00,Tag^%ZSTOP\n").expect("Ok");
        routine("#include ^ZWELCOME\n q\n").expect_err("an include is named without a caret");
        Routine::parse("ROUTINE ^%ZSTART [Type=MAC]\n q\n")
            .map(drop)
            .expect_err("a header names no caret");
    }

    #[test]
    fn zseek_without_arguments() {
        routine(" s p=$ZSEEK(),q=$ZSEEK(0,1),r=$ZSEEK(10)\n").expect("Ok");
        routine(" s p=$ZSEEK(1,2,3)\n").expect_err("at most two");
    }

    #[test]
    fn zf_minus_4_takes_two_arguments() {
        routine(" s x=$ZF(-4,2),y=$ZF(-4,1,\"dll\"),z=$ZF(-4,2,id,1)\n").expect("Ok");
        routine(" s x=$ZF(-4)\n").expect_err("the utility number is required");
    }

    #[test]
    fn known_command_without_its_argument_is_not_reported_as_unknown() {
        for line in [" set\n", " s\n", " merge\n", " zkill\n", " zk\n"] {
            let err = routine(line).expect_err(line).to_string();
            assert!(
                err.contains("be followed by a well-formed argument"),
                "{line}: {err}"
            );
        }
        let err = routine(" foo 1\n").expect_err("foo").to_string();
        assert!(err.contains("be a command; the commands are"), "{err}");
    }

    #[test]
    fn z_command_abbreviation_without_its_argument_is_not_a_user_command() {
        routine(" zk x\n zn \"USER\"\n ZDN x\n").expect("Ok");
        routine(" zk\n").expect_err("ZKILL needs an argument");
        routine(" zn\n").expect_err("ZNSPACE needs an argument");
    }

    #[test]
    fn abbreviated_function_with_bad_arguments_is_not_unknown() {
        for call in [
            "$P(a)",
            "$E()",
            "$LG(a,1,2,3)",
            "$ZDT()",
            "$ZINCR()",
            "$ZP()",
        ] {
            let err = routine(&format!(" s x={call}\n"))
                .expect_err(call)
                .to_string();
            assert!(err.contains("argument"), "{call}: {err}");
        }
    }

    #[test]
    fn read_column_is_an_expression() {
        routine(" r ?n,x:0 r ?(n+1),y:0 r ?$l(\"abc\"),z:0 r !?5,w\n").expect("Ok");
    }

    #[test]
    fn variable_names_may_start_with_or_contain_any_letter() {
        routine(" s Ω=1,aé=3,%é=2 s ^é=2,^a.é.b=1,^|\"USER\"|é=3,^%é=4\n").expect("Ok");
    }

    #[test]
    fn elided_formal_default_beside_a_variadic_formal() {
        let text =
            "Class A.E\n{\n\nMethod M(a As %String = …, args...) As %String\n{\n quit 1\n}\n\n}\n";
        let cls = ClassDefinition::parse(text).expect("Ok");
        let header = &methods(&cls)[0].header;
        let spec = header.formal_spec.as_ref().expect("formals");
        let elided: Vec<_> = (spec.formals().into_iter())
            .map(|formal| {
                let default = formal.default.as_ref()?;
                Some(matches!(*default.prefixed, FormalDefaultValue::Elided(_)))
            })
            .collect();
        assert_eq!(elided, [Some(true), None]);
        assert!(spec.formals()[1].variadic.is_some());
        assert_eq!(cls.print(), text);
    }

    #[test]
    fn language_cache_is_objectscript() {
        let cls = ClassDefinition::parse(
            "Class A.L\n{\n\nClassMethod M() [ Language = cache ]\n{\n quit 1\n}\n\n}\n",
        )
        .expect("Ok");
        assert!(methods(&cls)[0].header.is_objectscript());
    }

    #[test]
    fn legacy_index_collations() {
        let index = |index: &str| {
            let cls = ClassDefinition::parse(&format!(
                "Class A.C Extends %Persistent\n{{\n\nProperty Name As %String;\n\n{index}\n\n}}\n"
            ))?;
            let collations: Vec<_> = cls
                .member_list
                .members
                .seps
                .iter()
                .filter_map(|member| match member.deref() {
                    Member::Index(index) => Some(index),
                    _ => None,
                })
                .flat_map(|index| index.on_properties().unwrap_or_default())
                .map(|key| key.collation())
                .collect();
            Ok::<_, Error>(collations)
        };
        assert_eq!(
            index("Index A On Name As Upper;\n\nIndex B On Name As String(50);").expect("Ok"),
            [Some("Upper".to_string()), Some("String(50)".to_string())]
        );
        index(
            "Index A On Name As Space;\n\nIndex B On Name As AlphaUp;\n\nIndex C On Name As Mvr;",
        )
        .expect("Ok");
        index("Index A On Name As Upper(50);").expect_err("only STRING takes a length");
    }

    #[test]
    fn class_header_directives_in_any_order() {
        let class =
            |header: &str| ClassDefinition::parse(&format!("{header}\nClass A.H\n{{\n\n}}\n"));
        class("Include %occInclude\nImport %SYS\n").expect("Ok");
        class("Import %SYS\nIncludeGenerator %occInclude\nInclude %occInclude\n").expect("Ok");
        assert!(
            class("Include %occInclude\nInclude %occStatus\n").is_err(),
            "IRIS refuses a repeat"
        );
    }

    #[test]
    fn index_key_kind_case() {
        let class = |index: &str| {
            ClassDefinition::parse(&format!(
                "Class A.I Extends %Persistent\n{{\n\nProperty Tags As list Of %String;\n\n{index}\n\n}}\n"
            ))
        };
        class("Index TagsIdx On Tags(elements);").expect("Ok");
        class("Index TagsIdx On Tags(ELEMENTS) [ Data = (Tags(ELEMENTS)) ];").expect("Ok");
        assert!(
            class("Index TagsIdx On Tags(ELEMENTS) [ Data = (Tags(elements)) ];").is_err(),
            "IRIS reads the Data form case-sensitively"
        );
    }

    #[test]
    fn structured_system_variable_abbreviations() {
        routine(" w $d(^$J($j)),^$L(\"x\"),^$R(\"x\"),^$G(\"^x\"),^$GLOBAL(\"^x\")\n").expect("Ok");
        routine(" w ^$JO($j)\n").expect_err("JO is neither JOB nor J");
    }

    #[test]
    fn zparent_special_variable() {
        routine(" w $ZPARENT,$ZP,$ZPI,$ZPOS,$ZPOSITION\n").expect("Ok");
        assert!(matches!(
            SpecialVariable::parse("ZPA"),
            Ok(SpecialVariable::Unknown(_))
        ));
    }

    #[test]
    fn negative_number_in_dao() {
        routine(" s x={\"a\":-1}\n s y=[-1.5,2]\n").expect("Ok");
    }

    #[test]
    fn negated_and_or_operators() {
        routine(" if a'&b w 1\n if a'!b w 2\n").expect("Ok");
    }

    #[test]
    fn and_before_identifier_starting_like_an_embedded_marker() {
        routine(" s z=x&sqlflag\n s y=x&htmlx\n s w=x&jsy\n").expect("Ok");
        routine(" &sql(SELECT 1 INTO :x)\n &html<<b>x</b>>\n &js<var a = 1;>\n").expect("Ok");
        routine(" s z=x&sql(1)\n").expect_err("&sql( is not an operator");
    }

    #[test]
    fn keyword_lookup_is_case_insensitive() {
        let cls = ClassDefinition::parse(
            "Class A.B\n{\n\nClassMethod E() As %Integer [ codemode = expression ]\n{\n1 + 1\n}\n\n}\n",
        )
        .expect("Ok");
        let keywords = methods(&cls)[0].header.keywords.as_ref().expect("keywords");
        let has = |is: fn(&MethodKeyword) -> bool| {
            keywords
                .items()
                .any(|entry| matches!(&***entry, Either::Left(keyword) if is(keyword)))
        };
        assert!(has(|keyword| matches!(keyword, MethodKeyword::CodeMode(_))));
        assert!(!has(|keyword| matches!(
            keyword,
            MethodKeyword::Language(_)
        )));
    }

    #[test]
    fn signature_types() {
        assert!(matches!(
            SignatureType::parse("..#ELEMENTTYPE"),
            Ok(SignatureType::Parameter(_, name)) if name.print() == "ELEMENTTYPE"
        ));
        assert!(matches!(
            SignatureType::parse("%Library.ObjectHandle"),
            Ok(SignatureType::Class(_))
        ));
        assert!(Type::parse("..#ELEMENTTYPE").is_ok());
    }

    #[test]
    fn command_keywords_carry_their_offsets_and_documented_spellings() {
        let command =
            Ranged::<Command>::parse("if x { Quit } elseif y { Quit } else { Quit }").expect("Ok");
        let keywords = command.keywords(command.start);
        let keywords: Vec<_> = keywords
            .iter()
            .map(|kw| (kw.start, kw.text.as_str(), kw.full, kw.abbr))
            .collect();
        assert_eq!(
            keywords,
            [
                (0, "if", "If", Some("I")),
                (14, "elseif", "ElseIf", None),
                (32, "else", "Else", None),
            ]
        );
        let halt = Command::parse("h").expect("Ok");
        assert_eq!(halt.keywords(0)[0].full, "Halt");
        let hang = Command::parse("h 1").expect("Ok");
        assert_eq!(hang.keywords(0)[0].full, "Hang");
        assert!(
            Command::parse("$$$M(1)")
                .expect("Ok")
                .keywords(0)
                .is_empty()
        );
    }

    #[test]
    fn hash_hash_sql() {
        routine(" ##sql(SELECT 1 INTO :x)\n").expect("Ok");
    }

    #[test]
    fn semicolon_comment_with_brace_in_method_body() {
        let cls = ClassDefinition::parse(
            "Class A.C\n{\n\nMethod M()\n{\n ; TODO handle the { case\n quit\n}\n\nMethod N()\n{\n s x=\";{\" ; a comment with }\n quit x\n}\n\n}\n",
        )
        .expect("Ok");
        let methods = methods(&cls);
        assert_eq!(methods.len(), 2);
        for method in methods {
            ProcedureBody::parse(&method.body.prefixed.wrapped.print()).expect("Ok");
        }
    }

    #[test]
    fn nested_function_arguments_parse_quickly() {
        let mut expr = String::from("x");
        for _ in 0..16 {
            expr = format!("$p({expr},\",\",1)");
        }
        let start = Instant::now();
        // The recursive descent needs more stack than a test thread has by default.
        std::thread::Builder::new()
            .stack_size(64 << 20)
            .spawn(move || routine(&format!(" s y={expr}\n")).expect("Ok"))
            .unwrap()
            .join()
            .unwrap();
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn python_method_body_is_not_brace_matched() {
        let cls = ClassDefinition::parse(
            "Class A.D\n{\n\nMethod M() [ Language = python ]\n{\n    x = \"}\"\n    y = '}'\n    # comment {\n    z = '''\n    }\n    '''\n    return x\n}\n\nMethod N()\n{\n quit 1\n}\n\n}\n",
        )
        .expect("Ok");
        let methods = methods(&cls);
        assert_eq!(methods.len(), 2);
        assert!(
            methods[0]
                .body
                .prefixed
                .wrapped
                .print()
                .contains("return x")
        );
        assert_eq!(methods[1].body.prefixed.wrapped.print(), "\n quit 1\n");
    }

    #[test]
    fn macro_call_may_have_space_before_its_arguments() {
        let units = <Vec<MacroedUnit>>::parse("$$$M (1,2)").expect("Ok");
        assert_eq!(
            units.len(),
            1,
            "{:?}",
            units.iter().map(|u| u.print()).collect::<Vec<_>>()
        );
        routine("#define M(%a,%b) %a+%b\n s x=$$$M (1,2)\n").expect("Ok");
    }

    #[test]
    fn listget_set_target_is_a_variable_list() {
        routine(" set $lg(a,b,,,,,lockHash,,proto,%qfun,x(1),^g(2))=data\n").expect("Ok");
        routine(" set $LISTGET(a)=data\n set $ListBuild(a,,b)=data\n").expect("Ok");
        routine(" set $lg(a,2)=data\n").expect_err("a position is not a variable");
    }

    #[test]
    fn order_of_a_system_function_reference() {
        routine(" s k=$order($zobjval(a,b,0,3,b,k)) q:k=\"\"\n s n=$data($zobjref(o))\n")
            .expect("Ok");
        routine(" s k=$order($piece(x,1))\n").expect_err("only $z functions are references");
    }

    #[test]
    fn lit_shielded_semicolon_starts_a_comment() {
        let cls = ClassDefinition::parse(
            "Class A.L\n{\n\nClassMethod M()\n{\n Quit\nINIT ;Name        Type\n ##lit(;;) $$$SourceA ##lit(;) \"x\"        ##lit(;) 0\n ##lit(;;) /api/x         ##lit(;) 1\n}\n\n}\n",
        )
        .expect("Ok");
        for method in methods(&cls) {
            ProcedureBody::parse(&method.body.prefixed.wrapped.print()).expect("Ok");
        }
    }

    // A class-level `[ Language = python ]` default isn't visible to the method grammar; an
    // ObjectScript brace-matching that doesn't end where a member may end is not believed.
    #[test]
    fn python_default_language_method_body_falls_back_to_the_foreign_scan() {
        let cls = ClassDefinition::parse(
            "Class A.P [ Language = python ]\n{\n\nMethod M()\n{\n    x = '}'\n    return x\n}\n\nMethod N() [ Language = objectscript ]\n{\n quit 1\n}\n\n}\n",
        )
        .expect("Ok");
        let methods = methods(&cls);
        assert_eq!(methods.len(), 2);
        assert!(
            methods[0]
                .body
                .prefixed
                .wrapped
                .print()
                .contains("return x")
        );
        assert_eq!(methods[1].body.prefixed.wrapped.print(), "\n quit 1\n");
    }

    #[test]
    fn query_and_trigger_bodies_may_contain_a_quoted_brace() {
        ClassDefinition::parse(
            "Class A.Q\n{\n\nQuery Q() As %SQLQuery\n{\nSELECT Name FROM T WHERE Name = '}'\n}\n\nTrigger T [ Event = INSERT, Language = tsql ]\n{\n SET @x = '}'\n}\n\nMethod N()\n{\n quit 1\n}\n\n}\n",
        )
        .expect("Ok");
    }

    #[test]
    fn javascript_method_body_may_close_a_block_at_column_zero() {
        let cls = ClassDefinition::parse(
            "Class A.E\n{\n\nClientMethod f(n) [ Language = javascript ]\n{\n\tswitch (n) {\n\tcase 1:\n\t\tfor (var i=0;i<n;i++) { x(i); }\n\t\tbreak;\n}\n// done\nreturn n;\n}\n\n/// Doc\nMethod N()\n{\n quit 1\n}\n\n}\n",
        )
        .expect("Ok");
        let methods = methods(&cls);
        assert_eq!(methods.len(), 2);
        assert!(
            methods[0]
                .body
                .prefixed
                .wrapped
                .print()
                .contains("return n")
        );
        assert_eq!(methods[1].body.prefixed.wrapped.print(), "\n quit 1\n");
    }

    #[test]
    fn function_as_a_do_argument_prints_its_dollar() {
        let text = " do $classmethod(\"A\",\"B\"),$case(x,1:$method(o,\"M\"))\n";
        assert_eq!(ProcedureBody::parse(text).expect("Ok").print(), text);
    }
}
