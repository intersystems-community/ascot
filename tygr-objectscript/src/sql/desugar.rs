//! `Sugar`: a full SQL type's core form; `Desugar`: a full node into its core, the sugar rewritten by
//! the rules beside their marks in `sql`. Here the traits, the impls of the leaves both levels share
//! and of tygr's containers, and the argument gathering the function rules share.

use std::cell::Cell;

use either::Either;
use tygr::{Grammar, Hidden, IntoInner, NotFollowedBy, Prefix, Ranged, Raw, Suffix, Vec1, Wrap};

use super::{sugar, *};
use crate::convert::VecSep;
use crate::cos::{MacroArgUnit, OSText};

pub trait Sugar {
    type Core: Grammar;
}

pub trait Desugar: Sugar {
    fn desugar(self) -> Self::Core;
}

/// The types both levels share, each its own core.
macro_rules! identity {
    ($($ty:ty),* $(,)?) => {
        $(impl Sugar for $ty {
            type Core = Self;
        }
        impl Desugar for $ty {
            fn desugar(self) -> Self {
                self
            }
        })*
    };
}

/// A literal is its own core, in the spelling it declares: `select` is `SELECT`.
impl<G: tygr::Literal> Sugar for tygr::Token<G> {
    type Core = Self;
}

impl<G: tygr::Literal> Desugar for tygr::Token<G> {
    fn desugar(self) -> Self {
        Default::default()
    }
}

identity!(
    (),
    IsSpace,
    IsSimpleLatinLetter,
    IsNonAsciiLetter,
    IsNotDQ,
    IsNotSQ,
    IsDigit,
    IsNotNL,
    IsNotStar,
    IsAnyChar,
    IsExtFuncChar,
    IsNotParen,
    SpaceUnit,
    Space,
    Ident,
    SQLIdentNonKeyword,
    DataTypeName,
    IdentifierStart,
    IdentifierPart,
    WordEnd,
    NumberEnd,
    Identifier,
    DelimitedIdentifierPart,
    DelimitedIdentifier,
    DottedIdent,
    CharacterRepresentation,
    StringLiteral,
    Integer,
    Exponent,
    Number,
    NumberBase,
    Literal,
    HostVariable,
    VariableReference,
    HostReference,
    Host,
    HostIdentifier,
    HostIdentifierStart,
    HostIdentifierPart,
    TargetSpecification,
    Sign,
    Subscript,
    MacroArgUnit,
    OSText,
);

macro_rules! tuples {
    ($(($($t:ident $i:tt),+))*) => {
        $(impl<$($t: Sugar),+> Sugar for ($($t,)+) {
            type Core = ($($t::Core,)+);
        }
        impl<$($t: Desugar),+> Desugar for ($($t,)+) {
            fn desugar(self) -> Self::Core {
                ($(self.$i.desugar(),)+)
            }
        })*
    };
}

tuples! {
    (A 0, B 1)
    (A 0, B 1, C 2)
    (A 0, B 1, C 2, D 3)
    (A 0, B 1, C 2, D 3, E 4)
    (A 0, B 1, C 2, D 3, E 4, F 5)
    (A 0, B 1, C 2, D 3, E 4, F 5, G 6)
    (A 0, B 1, C 2, D 3, E 4, F 5, G 6, H 7)
    (A 0, B 1, C 2, D 3, E 4, F 5, G 6, H 7, I 8)
    (A 0, B 1, C 2, D 3, E 4, F 5, G 6, H 7, I 8, J 9)
    (A 0, B 1, C 2, D 3, E 4, F 5, G 6, H 7, I 8, J 9, K 10)
}

impl<T: Sugar> Sugar for Option<T> {
    type Core = Option<T::Core>;
}

impl<T: Desugar> Desugar for Option<T> {
    fn desugar(self) -> Self::Core {
        self.map(Desugar::desugar)
    }
}

impl<T: Sugar> Sugar for Vec<T> {
    type Core = Vec<T::Core>;
}

impl<T: Desugar> Desugar for Vec<T> {
    fn desugar(self) -> Self::Core {
        self.into_iter().map(Desugar::desugar).collect()
    }
}

impl<T: Sugar> Sugar for Vec1<T> {
    type Core = Vec1<T::Core>;
}

impl<T: Desugar> Desugar for Vec1<T> {
    fn desugar(self) -> Self::Core {
        Vec1::try_from(self.into_inner().desugar())
            .ok()
            .expect("one item or more")
    }
}

impl<T: Sugar> Sugar for Box<T> {
    type Core = Box<T::Core>;
}

impl<T: Desugar> Desugar for Box<T> {
    fn desugar(self) -> Self::Core {
        Box::new((*self).desugar())
    }
}

impl<Canonical: Grammar + Default + Sugar, Other: Grammar> Sugar for Spellings<Canonical, Other> {
    type Core = Canonical::Core;
}

impl<Canonical: Grammar + Default + Desugar, Other: Grammar> Desugar
    for Spellings<Canonical, Other>
{
    fn desugar(self) -> Self::Core {
        match self {
            Spellings::Canonical(canonical) => canonical,
            Spellings::Other(_) => Default::default(),
        }
        .desugar()
    }
}

impl<L: Sugar, R: Sugar> Sugar for Either<L, R> {
    type Core = Either<L::Core, R::Core>;
}

impl<L: Desugar, R: Desugar> Desugar for Either<L, R> {
    fn desugar(self) -> Self::Core {
        match self {
            Either::Left(left) => Either::Left(left.desugar()),
            Either::Right(right) => Either::Right(right.desugar()),
        }
    }
}

impl<T: Sugar, S: Sugar> Sugar for VecSep<T, S> {
    type Core = VecSep<T::Core, S::Core>;
}

impl<T: Desugar, S: Desugar> Desugar for VecSep<T, S> {
    fn desugar(self) -> Self::Core {
        VecSep {
            items: self.items.desugar(),
            seps: self.seps.desugar(),
        }
    }
}

impl<P: Sugar, T: Sugar, S: Sugar> Sugar for Wrap<P, T, S> {
    type Core = Wrap<P::Core, T::Core, S::Core>;
}

impl<P: Desugar, T: Desugar, S: Desugar> Desugar for Wrap<P, T, S> {
    fn desugar(self) -> Self::Core {
        Wrap::new(
            self.prefix.desugar(),
            self.wrapped.desugar(),
            self.suffix.desugar(),
        )
    }
}

impl<P: Sugar, T: Sugar> Sugar for Prefix<P, T> {
    type Core = Prefix<P::Core, T::Core>;
}

impl<P: Desugar, T: Desugar> Desugar for Prefix<P, T> {
    fn desugar(self) -> Self::Core {
        Prefix::new(self.prefix.desugar(), self.prefixed.desugar())
    }
}

impl<T: Sugar, S: Sugar> Sugar for Suffix<T, S> {
    type Core = Suffix<T::Core, S::Core>;
}

impl<T: Desugar, S: Desugar> Desugar for Suffix<T, S> {
    fn desugar(self) -> Self::Core {
        Suffix::new(self.suffixed.desugar(), self.suffix.desugar())
    }
}

/// Covers `StringOf` and `StringOf1`, aliases of `Raw`.
impl<T: Sugar> Sugar for Raw<T> {
    type Core = Raw<T::Core>;
}

impl<T: Desugar> Desugar for Raw<T> {
    fn desugar(self) -> Self::Core {
        Raw::new(self.into_inner())
    }
}

impl<T: Sugar> Sugar for Phrase<T> {
    type Core = Phrase<T::Core>;
}

impl<T: Desugar> Desugar for Phrase<T> {
    fn desugar(self) -> Self::Core {
        Phrase(self.0.desugar())
    }
}

impl<T: Sugar> Sugar for Hidden<T> {
    type Core = Hidden<T::Core>;
}

impl<T: Desugar> Desugar for Hidden<T> {
    fn desugar(self) -> Self::Core {
        Hidden(self.0.desugar())
    }
}

thread_local! {
    /// The range of the `Ranged` node being desugared, which the nodes a rule synthesizes stand for.
    static REWRITING: Cell<(usize, usize)> = const { Cell::new((0, 0)) };
}

impl<T: Sugar> Sugar for Ranged<T> {
    type Core = Ranged<T::Core>;
}

impl<T: Desugar> Desugar for Ranged<T> {
    fn desugar(self) -> Self::Core {
        let outer = REWRITING.replace((self.start, self.end));
        let ranged = self.ranged.desugar();
        REWRITING.set(outer);
        Ranged::new(self.start, ranged, self.end)
    }
}

/// A node a rule synthesizes, at the range of the node being rewritten.
pub fn synthesized<T>(node: T) -> Ranged<T> {
    let (start, end) = REWRITING.get();
    Ranged::new(start, node, end)
}

impl<G: Sugar> Sugar for NotFollowedBy<G> {
    type Core = NotFollowedBy<G::Core>;
}

impl<G: Desugar> Desugar for NotFollowedBy<G> {
    fn desugar(self) -> Self::Core {
        NotFollowedBy::default()
    }
}

pub(super) fn commas<T>(items: Vec<T>) -> VecSep<T, ArgSep> {
    let sep = (Space::none(), Default::default(), Space::none());
    let seps = vec![sep; items.len().saturating_sub(1)];
    VecSep { items, seps }
}

pub(super) fn parenthesized<T>(wrapped: T) -> Parenthesized<T> {
    Wrap::new(
        (Default::default(), Space::none()),
        wrapped,
        (Space::none(), Default::default()),
    )
}

pub(super) fn list(args: Vec<ValueExpressionCore>) -> ArgsNCore {
    let items = (!args.is_empty()).then(|| commas(args));
    (Space::none(), parenthesized(items))
}

/// A term as the expression standing for the node being rewritten.
pub(super) fn term<B: Grammar + Default + Sugar>(
    term: ValueExpressionPrimaryCore,
) -> ValueExpressionCore<B>
where
    B::Core: Default,
{
    ValueExpressionCore::one(synthesized(term))
}

pub(super) fn string<B: Grammar + Default + Sugar>(text: &str) -> ValueExpressionCore<B>
where
    B::Core: Default,
{
    let literal = StringLiteral(Raw::new(format!("'{text}'")));
    term(ValueExpressionPrimaryCore::Literal(Literal::String(
        literal,
    )))
}

pub(super) fn call(name: &str, args: Vec<ValueExpressionCore>) -> ValueExpressionPrimaryCore {
    let (dollar, name) = match name.strip_prefix('$') {
        Some(name) => (Some(Default::default()), name),
        None => (None, name),
    };
    let name = DottedIdent {
        head: Ident::simple(name),
        rest: Vec::new(),
    };
    ValueExpressionPrimaryCore::Call(CallCore {
        name: FunctionNameCore {
            dollar,
            name: synthesized(name),
        },
        args: list(args),
    })
}

/// The arguments a function's argument list gives the call, in order.
pub(super) trait Arg {
    fn args(self, out: &mut Vec<ValueExpressionCore>);
}

pub(super) fn args(shape: impl Arg) -> Vec<ValueExpressionCore> {
    let mut out = Vec::new();
    shape.args(&mut out);
    out
}

impl Arg for ValueExpression {
    fn args(self, out: &mut Vec<ValueExpressionCore>) {
        out.push(self.desugar())
    }
}

impl Arg for Operand {
    fn args(self, out: &mut Vec<ValueExpressionCore>) {
        out.push(ValueExpressionCore {
            first: self.desugar(),
            rest: Vec::new(),
        })
    }
}

impl Arg for VecSep<ValueExpression, ArgSep> {
    fn args(self, out: &mut Vec<ValueExpressionCore>) {
        out.extend(self.items.into_iter().map(Desugar::desugar))
    }
}

impl Arg for () {
    fn args(self, _: &mut Vec<ValueExpressionCore>) {}
}

impl<T: Arg> Arg for Option<T> {
    fn args(self, out: &mut Vec<ValueExpressionCore>) {
        if let Some(arg) = self {
            arg.args(out)
        }
    }
}

impl<K, T: Arg> Arg for (K, T) {
    fn args(self, out: &mut Vec<ValueExpressionCore>) {
        self.1.args(out)
    }
}

impl<K, T: Arg, U: Arg> Arg for (K, T, U) {
    fn args(self, out: &mut Vec<ValueExpressionCore>) {
        self.1.args(out);
        self.2.args(out)
    }
}

impl<T: Arg> Arg for Box<T> {
    fn args(self, out: &mut Vec<ValueExpressionCore>) {
        (*self).args(out)
    }
}

impl<T: Arg> Arg for Parenthesized<T> {
    fn args(self, out: &mut Vec<ValueExpressionCore>) {
        self.wrapped.args(out)
    }
}

/// The argument shapes of the functions called by name, each its arguments in order.
macro_rules! shapes {
    ($($Shape:ident<$($T:ident),*> { $($field:ident)* })*) => {$(
        impl<$($T: Arg + Grammar),*> Arg for $Shape<$($T),*> {
            fn args(self, out: &mut Vec<ValueExpressionCore>) {
                $(self.$field.args(out);)*
            }
        }
    )*};
}

shapes! {
    RR<T1, T2> { arg1 arg2 }
    RRR<T1, T2, T3> { arg1 arg2 arg3 }
    RO<T1, T2> { arg1 arg2 }
    ROO<T1, T2, T3> { arg1 rest }
    RRO<T1, T2, T3> { arg1 arg2 arg3 }
}

/// `POSITION(a IN b)` has the arguments of `CHARINDEX(a, b)`.
impl Arg for sugar::PositionArgs {
    fn args(self, out: &mut Vec<ValueExpressionCore>) {
        self.needle.args(out);
        self.haystack.args(out)
    }
}

impl Arg for sugar::SubstringFrom {
    fn args(self, out: &mut Vec<ValueExpressionCore>) {
        self.expr.args(out);
        self.from.args(out);
        self.length.args(out)
    }
}

impl<L: Arg, R: Arg> Arg for Either<L, R> {
    fn args(self, out: &mut Vec<ValueExpressionCore>) {
        match self {
            Either::Left(left) => left.args(out),
            Either::Right(right) => right.args(out),
        }
    }
}
