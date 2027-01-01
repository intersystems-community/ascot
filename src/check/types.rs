//! The checker's type vocabulary: `Ty` (a class, a literal kind, a collection, ...), `MaybeTy`
//! (possibly undefined) and `PowerTy` (a set of possibilities, the result of merging branches),
//! plus method signatures (`TyProcedure`, `FormalArg`) and the property/parameter
//! keyword tables.
//!
//! Built from `details.rs` facts by `env.rs`, consumed by every rule in `mod.rs`/`builtins.rs`,
//! and rendered for inlay hints and hover text. Mostly plain data; the few class lookups needed
//! to normalize a type go through `WorkspaceEnv`.

use std::collections::BTreeMap;
use std::ops::Deref;
use std::sync::Arc;

use tygr::{Parse, Print};

use crate::bindings::{self, CollectionKind, RefMode};
use crate::check::{WorkspaceEnv, errors::*};
use crate::cos::{CallType, Formal, PropertyType, Type, TypeParamList};
use crate::details::WithRange;

#[derive(Clone, Debug, PartialEq, Eq, Copy)]
pub enum TermOp {
    Eq,
    Ne,
    Le,
    Lt,
    Ge,
    Gt,
    Ng,
    Nl,
    Add,
    Sub,
    Pow,
    Mul,
    IntDiv,
    Mod,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Const {
    Integer(u32),
    String(String),
}
impl Const {
    // The number a value is, when it is a non-negative integer. A string's is its leading numeric
    // prefix, as in ObjectScript: `"3abc"` is 3, `"abc"` and `" 1"` are 0. A negative, decimal or
    // exponent prefix has no place in a `u32`, so it is `None`: not folded rather than wrong.
    pub fn as_integer(&self) -> Option<u32> {
        match self {
            Const::Integer(n) => Some(*n),
            Const::String(s) => match numeric_prefix(s) {
                "" => Some(0),
                prefix => prefix.trim_start_matches('+').parse().ok(),
            },
        }
    }

    // Whether `=` holds between the two: the string equality `$CASE` tests with, so `1` is `"1"`.
    pub fn same_value(&self, other: &Const) -> bool {
        self.as_string() == other.as_string()
    }

    // Whether a value tests true: nonzero, a string by its numeric prefix.
    pub fn truthy(&self) -> bool {
        match self {
            Const::Integer(n) => *n != 0,
            Const::String(s) => {
                let mantissa = numeric_prefix(s)
                    .split(['E', 'e'])
                    .next()
                    .unwrap_or_default();
                mantissa.bytes().any(|b| (b'1'..=b'9').contains(&b))
            }
        }
    }

    pub fn as_string(&self) -> String {
        match self {
            Const::Integer(u32) => format!("{}", u32),
            Const::String(s) => s.clone(),
        }
    }

    // The constant a literal spells, `"ab"` or `12`; `None` for anything else.
    pub fn from_literal(text: &str) -> Option<Const> {
        match text.strip_prefix('"').and_then(|t| t.strip_suffix('"')) {
            Some(inner) if !inner.replace("\"\"", "").contains('"') => {
                Some(Const::String(inner.replace("\"\"", "\"")))
            }
            Some(_) => None,
            None => text.parse().ok().map(Const::Integer),
        }
    }
}

// The numeric literal a string starts with, as ObjectScript reads it: signs, digits, a fraction,
// an exponent; empty when there is none (a leading space included).
pub(crate) fn numeric_prefix(s: &str) -> &str {
    let bytes = s.as_bytes();
    let digits = |mut i: usize| {
        while bytes.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
        i
    };
    let signs = |mut i: usize| {
        while matches!(bytes.get(i), Some(b'+' | b'-')) {
            i += 1;
        }
        i
    };
    let start = signs(0);
    let mut end = digits(start);
    if bytes.get(end) == Some(&b'.') {
        let fraction = digits(end + 1);
        if fraction > end + 1 || end > start {
            end = fraction;
        }
    }
    if end == start || (end == start + 1 && bytes[start] == b'.') {
        return "";
    }
    if matches!(bytes.get(end), Some(b'E' | b'e')) {
        let exponent = digits(signs(end + 1));
        if exponent > signs(end + 1) {
            end = exponent;
        }
    }
    &s[..end]
}

impl From<bool> for Const {
    fn from(value: bool) -> Self {
        Const::Integer(if value { 1 } else { 0 })
    }
}

impl From<u32> for Const {
    fn from(value: u32) -> Self {
        Const::Integer(value)
    }
}

impl std::fmt::Display for Const {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Const::Integer(i) => write!(f, "{}", i),
            Const::String(s) => write!(f, "\"{}\"", s),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Term {
    Target,
    Const(Const),
    Neg(Box<Term>),
    Infix {
        l: Box<Term>,
        o: TermOp,
        r: Box<Term>,
    },
}

impl Term {
    pub fn infix(l: Term, o: TermOp, r: Term) -> Self {
        Self::Infix {
            l: Box::new(l),
            o,
            r: Box::new(r),
        }
    }

    pub fn negate(self) -> Self {
        match self {
            Term::Neg(term) => *term,
            Term::Infix {
                l,
                o: o @ (TermOp::Eq | TermOp::Ne),
                r,
            } => Term::Infix {
                l,
                o: if o == TermOp::Eq {
                    TermOp::Ne
                } else {
                    TermOp::Eq
                },
                r,
            },
            _ => Self::Neg(Box::new(self)),
        }
    }

    // An evaluation that overflows or divides by zero is no constraint at all, so it keeps `val`.
    fn filter(&self, val: &Const) -> bool {
        self.eval(val).is_none_or(|c| c.truthy())
    }

    fn exact(&self) -> bool {
        match self {
            Term::Infix {
                l,
                o: TermOp::Eq,
                r,
            } => matches!(
                (l.deref(), r.deref()),
                (Term::Target, Term::Const(_)) | (Term::Const(_), Term::Target)
            ),
            _ => false,
        }
    }

    // `None` when the arithmetic overflows `u32` or divides by zero: no constant to fold to.
    pub(crate) fn eval(&self, val: &Const) -> Option<Const> {
        Some(match self {
            Term::Target => val.clone(),
            Term::Const(c) => c.clone(),
            Term::Neg(term) => (!term.eval(val)?.truthy()).into(),
            Term::Infix { l, o, r } => {
                let (l, r) = (l.eval(val)?, r.eval(val)?);
                let (a, b) = (l.as_integer(), r.as_integer());
                match o {
                    TermOp::Eq => l.same_value(&r).into(),
                    TermOp::Ne => (!l.same_value(&r)).into(),
                    TermOp::Le | TermOp::Ng => (a? <= b?).into(),
                    TermOp::Lt => (a? < b?).into(),
                    TermOp::Ge | TermOp::Nl => (a? >= b?).into(),
                    TermOp::Gt => (a? > b?).into(),
                    TermOp::Add => a?.checked_add(b?)?.into(),
                    TermOp::Sub => a?.checked_sub(b?)?.into(),
                    TermOp::Pow => a?.checked_pow(b?)?.into(),
                    TermOp::Mul => a?.checked_mul(b?)?.into(),
                    TermOp::IntDiv => a?.checked_div(b?)?.into(),
                    TermOp::Mod => a?.checked_rem(b?)?.into(),
                }
            }
        })
    }
}

impl std::fmt::Display for TermOp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TermOp::Mod => write!(f, "#"),
            TermOp::Eq => write!(f, "="),
            TermOp::Ne => write!(f, "'="),
            TermOp::Le => write!(f, "<="),
            TermOp::Lt => write!(f, "<"),
            TermOp::Ge => write!(f, ">="),
            TermOp::Gt => write!(f, ">"),
            TermOp::Ng => write!(f, "'>"),
            TermOp::Nl => write!(f, "'<"),
            TermOp::Add => write!(f, "+"),
            TermOp::Sub => write!(f, "-"),
            TermOp::Pow => write!(f, "**"),
            TermOp::Mul => write!(f, "*"),
            TermOp::IntDiv => write!(f, "\\"),
        }
    }
}

impl std::fmt::Display for Term {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Term::Target => write!(f, "%?"),
            Term::Const(v) => v.fmt(f),
            Term::Neg(inner) => write!(f, "'({})", inner),
            Term::Infix { l, o, r } => write!(f, "{} {} {}", l, o, r),
        }
    }
}

static EMPTY: Const = Const::String(String::new());

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MaybeTy {
    Undefined,
    Maybe(Ty),
    Plain(Ty),
}

impl MaybeTy {
    // Consumes `self` on purpose: converting to `Ty` moves the inner value out instead of cloning it.
    #[allow(clippy::wrong_self_convention)]
    pub(crate) fn to_ty(self) -> Result<Ty, QuasiTypeError> {
        match self {
            MaybeTy::Undefined => Err(QuasiTypeError::undefined()),
            MaybeTy::Maybe(ty) => Err(QuasiTypeError::maybe_undefined(ty)),
            MaybeTy::Plain(ty) => Ok(ty),
        }
    }

    pub(crate) fn maybe_undefined(&self) -> bool {
        !matches!(self, MaybeTy::Plain(_))
    }

    pub(crate) fn maybe_defined(&self) -> Option<&Ty> {
        match self {
            MaybeTy::Undefined => None,
            MaybeTy::Maybe(ty) | MaybeTy::Plain(ty) => Some(ty),
        }
    }
}

impl From<Option<Ty>> for MaybeTy {
    fn from(value: Option<Ty>) -> Self {
        match value {
            Some(ty) => MaybeTy::Plain(ty),
            None => MaybeTy::Undefined,
        }
    }
}

impl From<MaybeTy> for PowerTy {
    fn from(value: MaybeTy) -> Self {
        Self::Plain(value)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PowerTy {
    Plain(MaybeTy),
    // One of these constants: sorted, distinct, not empty, and not `""` alone, which is a type.
    OneOf(Vec<Const>),
    // A `%List` with no null element, as `$LISTBUILD(1, 2)` builds; a declared one never is.
    NullFreeList,
    Term {
        target: u32,
        term: Term,
    },
    Case {
        target: u32,
        cases: Vec<(&'static str, MaybeTy)>,
        // The Option determines if there is a default branch.
        //   There can be no default branches when all possible values are listed by cases.
        default: Option<MaybeTy>,
    },
}

impl PowerTy {
    pub(crate) fn undefined() -> Self {
        MaybeTy::Undefined.into()
    }

    pub(crate) fn plain(ty: Ty) -> Self {
        MaybeTy::Plain(ty).into()
    }

    pub(crate) fn constant(c: Const) -> Self {
        Self::union(c, vec![])
    }

    pub(crate) fn union(fst: Const, mut rst: Vec<Const>) -> Self {
        rst.push(fst);
        rst.sort();
        rst.dedup();
        if rst == [EMPTY.clone()] {
            Ty::EmptyStr.into()
        } else {
            Self::OneOf(rst)
        }
    }

    // The constants this is one of: a `OneOf`, or `""`, which is a type.
    pub(crate) fn consts(&self) -> Option<&[Const]> {
        match self {
            PowerTy::OneOf(cs) => Some(cs),
            PowerTy::Plain(MaybeTy::Plain(Ty::EmptyStr)) => Some(std::slice::from_ref(&EMPTY)),
            _ => None,
        }
    }

    pub(crate) fn as_const(&self) -> Option<&Const> {
        match self.consts()? {
            [c] => Some(c),
            _ => None,
        }
    }

    pub fn bind(target: u32) -> Self {
        Self::Term {
            target,
            term: Term::Target,
        }
    }

    pub fn case(
        target: u32,
        mut cases: Vec<(&'static str, MaybeTy)>,
        default: Option<MaybeTy>,
    ) -> Self {
        match (cases.len(), default) {
            (0, Some(default)) => Self::Plain(default),
            (0, None) => {
                // Unreachable (bottom/never/absurd): all cases ruled out, no default possible.
                Ty::Any.into()
            }
            (1, None) => Self::Plain(cases.pop().unwrap().1),
            (_, default) => Self::Case {
                target,
                cases,
                default,
            },
        }
    }

    pub fn to_maybe_ty(&self, env: &WorkspaceEnv) -> MaybeTy {
        match self {
            PowerTy::Plain(ty) => ty.clone(),
            PowerTy::Term { .. } => MaybeTy::Plain(Ty::from("%DataType")),
            PowerTy::Case { cases, default, .. } => default
                .iter()
                .chain(cases.iter().map(|(_, ty)| ty))
                .cloned()
                .reduce(|lft, rgt| env.merge_maybe_ty(lft, rgt))
                .unwrap_or(MaybeTy::Plain(Ty::Any)),
            PowerTy::OneOf(cs) => MaybeTy::Plain(Ty::from(match cs.as_slice() {
                [Const::Integer(_)] => "%Integer",
                [Const::String(..)] => "%String",
                _ => "%DataType",
            })),
            PowerTy::NullFreeList => MaybeTy::Plain(Ty::from("%List")),
        }
    }

    pub fn to_ty(&self, env: &WorkspaceEnv) -> Result<Ty, QuasiTypeError> {
        self.to_maybe_ty(env).to_ty()
    }

    pub fn refine_on_prop(self, target: u32, term: &Term) -> Self {
        match self {
            PowerTy::Case {
                target: case_target,
                mut cases,
                mut default,
            } if case_target == target => {
                cases.retain(|(val, _)| term.filter(&Const::String(val.to_string())));
                // A target with a "0" case is a number, and 0 is the only number that is false.
                let zero = *term == Term::Target.negate() && cases.iter().any(|c| c.0 == "0");
                if zero || term.exact() && !cases.is_empty() {
                    default = None
                }
                PowerTy::case(target, cases, default)
            }
            _ => self,
        }
    }
}

impl std::fmt::Display for PowerTy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PowerTy::Plain(ty) => ty.fmt(f),
            PowerTy::OneOf(cs) => {
                let cs: Vec<_> = cs.iter().map(Const::to_string).collect();
                match cs.as_slice() {
                    [c] => write!(f, "%DataType = {}", c),
                    cs => write!(f, "%DataType ∈ {{{}}}", cs.join(", ")),
                }
            }
            PowerTy::Term { target, term } => {
                write!(f, "%DataType = {} where %? = %{}", term, target)
            }
            PowerTy::Case {
                target,
                cases,
                default,
            } => {
                write!(f, "$CASE(%{}, ", target)?;
                for (i, (name, ty)) in cases.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "\"{}\":{}", name, ty)?;
                }
                if let Some(ty) = default {
                    write!(f, ", :{}", ty)?;
                }
                write!(f, ")")
            }
            PowerTy::NullFreeList => write!(f, "%List"),
        }
    }
}

impl std::fmt::Display for MaybeTy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MaybeTy::Plain(ty) => ty.fmt(f),
            MaybeTy::Maybe(ty) => write!(f, "{}?", ty),
            MaybeTy::Undefined => write!(f, "<UNDEFINED>"),
        }
    }
}

impl<T> From<T> for PowerTy
where
    Ty: From<T>,
{
    fn from(value: T) -> Self {
        Self::plain(Ty::from(value))
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Ty {
    #[default]
    Any,
    // The value `""`: the null OREF, the empty list and SQL NULL, so assignable to every type.
    EmptyStr,
    OREF(ClsOrIns),
    // Only from the mask, and resolved by `ClassNames::instantiate`.
    This,
    Param(String),
}

impl CollectionKind {
    /// The class a collection runs as: IRIS gives a `list Of` or `array Of` property a
    /// `%Collection.ListOfDT`, `ListOfObj`, `ArrayOfDT` or `ArrayOfObj` by its element's kind.
    /// With the element unresolved, the abstract class, which declares what every one has.
    pub fn class(self, datatype: Option<bool>) -> Ty {
        Ty::from(match (self, datatype) {
            (CollectionKind::List, Some(true)) => "%Collection.ListOfDT",
            (CollectionKind::List, Some(false)) => "%Collection.ListOfObj",
            (CollectionKind::List, None) => "%Collection.AbstractList",
            (CollectionKind::Array, Some(true)) => "%Collection.ArrayOfDT",
            (CollectionKind::Array, Some(false)) => "%Collection.ArrayOfObj",
            (CollectionKind::Array, None) => "%Collection.AbstractArray",
        })
    }

    pub fn key_ty(self) -> Ty {
        Ty::from(match self {
            CollectionKind::List => "%Integer",
            CollectionKind::Array => "%String",
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClassTy {
    pub name: String,
    // The type's parameters as written, `%String(MAXLEN = 50)`: each value's text by name, a
    // string literal with its quotes.
    pub params: BTreeMap<String, String>,
}

impl Ty {
    pub(crate) fn is_list(&self) -> bool {
        matches!(self, Ty::OREF(ClsOrIns::Ins(cls)) if cls.name == "%Library.List")
    }
}

// Measured on IRIS 2026.2: the one package in scope for a class name in a string
// (`$ClassMethod("Thing", ...)`), in a routine, and in the header that declares the class.
pub(crate) const USER: [&str; 1] = ["User"];

impl ClassTy {
    // The class `name` stands for among the packages of `scope`, the one place that completes a
    // class name: a name with a package is itself, `%Name` is `%Library.Name`, and any other is
    // `<package>.<name>` for the first package that `exists` accepts, every one being asked, or
    // stays as the source has it when none does.
    pub(crate) fn from_with_context(
        mut name: String,
        scope: impl IntoIterator<Item: AsRef<str>>,
        mut exists: impl FnMut(&str) -> bool,
    ) -> Self {
        // `%String(MAXLEN=50)`, as a declaration read from IRIS writes it.
        let mut params = BTreeMap::new();
        if let Some(i) = name.find('(') {
            if let Ok(list) = TypeParamList::parse(&name[i..]) {
                params = params_of(&list);
            }
            name.truncate(name[..i].trim_end().len());
        }
        match (name.contains('.'), name.starts_with('%')) {
            (true, _) => {}
            (false, true) => name.insert_str(1, "Library."),
            (false, false) => {
                let completions = (scope.into_iter()).map(|p| format!("{}.{name}", p.as_ref()));
                let classes: Vec<String> = completions.filter(|cls| exists(cls)).collect();
                name = classes.into_iter().next().unwrap_or(name);
            }
        }
        ClassTy { name, params }
    }
}

// The class `name` stands for with no package in scope.
impl From<String> for ClassTy {
    fn from(name: String) -> Self {
        Self::from_with_context(name, [""; 0], |_| false)
    }
}

fn params_of(list: &TypeParamList) -> BTreeMap<String, String> {
    (list.items.iter())
        .map(|param| (param.name.print(), param.value.print()))
        .collect()
}

// A string literal's text; anything else as it is.
pub(crate) fn unquoted(value: &str) -> String {
    match value.strip_prefix('"').and_then(|v| v.strip_suffix('"')) {
        Some(inner) => inner.replace("\"\"", "\""),
        None => value.to_string(),
    }
}

pub(crate) fn quoted(value: &str) -> String {
    format!("\"{}\"", value.replace('"', "\"\""))
}

impl ClassTy {
    // The parameter's value, a string literal unquoted.
    pub(crate) fn param(&self, name: &str) -> Option<String> {
        self.params.get(name).map(|value| unquoted(value))
    }

    // A `VALUELIST` starts with its own delimiter: `",A,B"` lists `A` and `B`.
    pub(crate) fn value_list(&self) -> Option<Vec<String>> {
        let list = self.param("VALUELIST")?;
        let mut chars = list.chars();
        let delimiter = chars.next()?;
        Some(
            chars
                .as_str()
                .split(delimiter)
                .map(str::to_string)
                .collect(),
        )
    }
}

// `ty` with the parameters its declaration writes, if any.
pub(crate) fn with_params(mut ty: Ty, params: Option<&TypeParamList>) -> Ty {
    if let (Ty::OREF(ClsOrIns::Ins(cls)), Some(params)) = (&mut ty, params) {
        cls.params = params_of(params);
    }
    ty
}

impl Ty {
    pub(crate) fn pattern(&self) -> Option<String> {
        match self {
            Ty::OREF(ClsOrIns::Ins(cls) | ClsOrIns::Cls(cls)) => cls.param("PATTERN"),
            _ => None,
        }
    }
}

impl std::fmt::Display for ClassTy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.name.strip_prefix("%Library.") {
            Some(this) if !this.contains('.') => write!(f, "%{}", this)?,
            _ => write!(f, "{}", self.name)?,
        }
        let args: Vec<_> = (self.params.iter())
            .map(|(name, value)| format!("{name} = {value}"))
            .collect();
        if !args.is_empty() {
            write!(f, "({})", args.join(", "))?;
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClsOrIns {
    Ins(ClassTy),
    Cls(ClassTy),
}

impl ClsOrIns {
    pub fn name(&self) -> &str {
        match self {
            ClsOrIns::Ins(name) | ClsOrIns::Cls(name) => &name.name,
        }
    }

    pub fn is_ins(&self) -> bool {
        matches!(self, Self::Ins(..))
    }
}

// A member as a lookup found it, with where it's declared when a workspace class declares it.
pub struct Member<T> {
    pub ty: T,
    pub location: Option<bindings::Location>,
    pub deprecated: bool,
    pub final_: bool,
}

// What a property holds: a value, or a `list Of X` / `array Of X` collection. Collections don't
// nest, so this lives here rather than in `Ty`; forced into a `Ty` it is the collection class.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PropertyTy {
    Value(Ty),
    Collection { kind: CollectionKind, element: Ty },
    // `Property X [ MultiDimensional ]`: `..X(subs)` addresses a node typed like the property.
    Multidimensional(Ty),
    // A name a property hook serves, with any subscripts, typed by the hook.
    Dispatched(Ty),
}

impl PropertyTy {
    // The type of a node `..name(subs)`. A hook takes any subscripts; an unknown property, taken
    // as present and untyped, may well be multidimensional.
    pub(crate) fn node_ty(self, name: String, subscripted: bool) -> Result<Ty, TypeErrorKind> {
        match self {
            PropertyTy::Multidimensional(_) if !subscripted => {
                Err(TypeErrorKind::NodeWithoutSubscripts { name })
            }
            PropertyTy::Multidimensional(ty)
            | PropertyTy::Dispatched(ty)
            | PropertyTy::Value(ty @ Ty::Any) => Ok(ty),
            _ => Err(TypeErrorKind::NotMultidimensional { name }),
        }
    }
}

impl Default for PropertyTy {
    fn default() -> Self {
        PropertyTy::Value(Ty::Any)
    }
}

impl std::fmt::Display for ClsOrIns {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ClsOrIns::Ins(cty) => write!(f, "{}", cty),
            ClsOrIns::Cls(cty) => write!(f, "Class '{}'", cty),
        }
    }
}

impl Ty {
    pub fn ins(cty: ClassTy) -> Self {
        Self::OREF(ClsOrIns::Ins(cty))
    }
}

impl std::fmt::Display for Ty {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Ty::Any => write!(f, "Any"),
            Ty::EmptyStr => write!(f, "\"\""),
            Ty::OREF(cls_or_ins) => cls_or_ins.fmt(f),
            Ty::This => write!(f, "This"),
            Ty::Param(name) => write!(f, "..#{name}"),
        }
    }
}

// `This` is the receiver's class, `..#NAME` the value of its class parameter `NAME`, and `Any`
// what `Ty::Any` prints as: the forms the mask and the declaration files use beyond class names.
impl From<String> for Ty {
    fn from(value: String) -> Self {
        match value.strip_prefix("..#") {
            Some(param) => Ty::Param(param.to_string()),
            None if value == "This" => Ty::This,
            None if value == "Any" => Ty::Any,
            None => Self::from(ClassTy::from(value)),
        }
    }
}

// The one place a class becomes a type, so the mask's reading of a class (`%Any` is `Any`)
// holds wherever the class is named.
impl From<ClassTy> for Ty {
    fn from(cls: ClassTy) -> Self {
        crate::mask::class_type(&cls.name).unwrap_or(Self::OREF(ClsOrIns::Ins(cls)))
    }
}

// A class parameter's `As` clause uses compiler meta-types (STRING, INTEGER, ...), not datatype
// class names -- these are the only ones IRIS recognizes there.
pub const PARAMETER_TYPE_KEYWORDS: &[&str] = &[
    "BOOLEAN",
    "CLASSNAME",
    "COSCODE",
    "COSEXPRESSION",
    "COSIDENTIFIER",
    "INTEGER",
    "SQL",
    "SQLIDENTIFIER",
    "STRING",
    "TEXT",
    "CONFIGVALUE",
];

pub fn parameter_ty(meta_type: &str) -> Ty {
    match meta_type.to_uppercase().as_str() {
        "STRING" | "CLASSNAME" | "COSCODE" | "COSIDENTIFIER" | "SQL" | "SQLIDENTIFIER" | "TEXT" => {
            Ty::from("%Library.String")
        }
        "INTEGER" => Ty::from("%Library.Integer"),
        "BOOLEAN" => Ty::from("%Library.Boolean"),
        _ => Ty::Any,
    }
}

impl From<&str> for Ty {
    fn from(value: &str) -> Self {
        Self::from(value.to_string())
    }
}

// A type a class's source declares, each class name as the source has it: only `qualify`, which
// takes the declaring class, makes it the `Ty` the checker works on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnqualifiedTy(Ty);

impl UnqualifiedTy {
    pub(crate) fn qualify(&self, env: &WorkspaceEnv, context: &str) -> Ty {
        let mut ty = self.0.clone();
        if let Ty::OREF(ClsOrIns::Ins(cls) | ClsOrIns::Cls(cls)) = &mut ty {
            cls.name = env.qualify_class_name(&cls.name, Some(context));
            // A generic argument (`ELEMENTTYPE = "Thing"`) is read wherever the collection goes,
            // so no package is in scope for it.
            for (param, arg) in cls.params.iter_mut() {
                if crate::mask::generic_default(&cls.name, param).is_some() {
                    *arg = quoted(&ClassTy::from(unquoted(arg)).name);
                }
            }
        }
        ty
    }
}

// As the source has it.
impl std::fmt::Display for UnqualifiedTy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl From<Ty> for UnqualifiedTy {
    fn from(ty: Ty) -> Self {
        UnqualifiedTy(ty)
    }
}

impl From<&Type> for UnqualifiedTy {
    fn from(value: &Type) -> Self {
        let ty = Ty::from(value.class_name.print());
        UnqualifiedTy(with_params(ty, value.params.as_ref()))
    }
}

impl From<&PropertyType> for UnqualifiedTy {
    fn from(value: &PropertyType) -> Self {
        match &value.collection {
            Some(kind) => UnqualifiedTy(CollectionKind::from(kind).class(None)),
            None => Self::from(&value.ty),
        }
    }
}

pub(crate) fn mode_prefix(mode: Option<RefMode>) -> &'static str {
    match mode {
        Some(RefMode::Output) => "Output ",
        Some(RefMode::ByRef) => "ByRef ",
        None => "",
    }
}

fn ref_mode(ctype: &CallType) -> Option<RefMode> {
    match ctype {
        CallType::Output(..) => Some(RefMode::Output),
        CallType::ByRef(..) => Some(RefMode::ByRef),
        CallType::ByVal(..) => None,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FormalArg<T = Ty> {
    pub mode: Option<RefMode>,
    pub name: String,
    pub ty: Option<T>,
    pub default: Option<String>,
    // Where this parameter is declared, within `TyProcedure::uri`. For call-site errors.
    pub declared_at: Option<bindings::Range>,
    pub variadic: bool,
}

impl<T> FormalArg<T> {
    pub fn new(
        mode: Option<RefMode>,
        name: String,
        ty: Option<T>,
        default: Option<String>,
    ) -> Self {
        Self {
            mode,
            name,
            ty,
            default,
            declared_at: None,
            variadic: false,
        }
    }

    pub fn with_declared_at(mut self, declared_at: bindings::Range) -> Self {
        self.declared_at = Some(declared_at);
        self
    }

    pub fn required(&self) -> bool {
        self.mode != Some(RefMode::Output) && self.default.is_none()
    }

    // Variadic arguments default to the empty sequence.
    pub fn variadic(mode: Option<RefMode>, name: String, ty: Option<T>) -> Self {
        Self {
            variadic: true,
            ..Self::new(mode, name, ty, Some("\"\"".to_string()))
        }
    }
}

impl From<&Formal> for FormalArg<UnqualifiedTy> {
    fn from(formal: &Formal) -> Self {
        let mode = formal.call_type.as_deref().and_then(ref_mode);
        let ty = formal.as_type.as_deref().map(UnqualifiedTy::from);
        let name = formal.name.print();
        if formal.variadic.is_some() {
            Self::variadic(mode, name, ty)
        } else {
            Self::new(mode, name, ty, formal.default.as_deref().map(Print::print))
        }
    }
}

impl FormalArg<UnqualifiedTy> {
    pub(crate) fn qualify(&self, env: &WorkspaceEnv, context: &str) -> FormalArg {
        FormalArg {
            mode: self.mode,
            name: self.name.clone(),
            ty: self.ty.as_ref().map(|ty| ty.qualify(env, context)),
            default: self.default.clone(),
            declared_at: self.declared_at,
            variadic: self.variadic,
        }
    }
}

pub type ProcedureBlock = Option<Vec<WithRange<String>>>;

#[derive(Debug, PartialEq, Eq, Clone)]
pub struct TyProcedure {
    pub normal_args: Vec<FormalArg>,
    pub variadic_arg: Option<FormalArg>,
    pub out: Option<Ty>,
    pub procedure_block: Option<Vec<String>>,
    // False for a routine label with no `(...)` at all: `Do` and `Goto` reach it, `$$` can't (IRIS
    // raises <PARAMETER>). Labels read from IRIS don't say, so they count as true.
    pub formal_list: bool,
    // Shared by every parameter's `declared_at`.
    pub uri: Option<String>,
    // Where the procedure itself (not a parameter) is declared — e.g. a routine label's own
    // line.
    pub declared_at: Option<bindings::Range>,
}

impl TyProcedure {
    pub fn location(&self) -> Option<bindings::Location> {
        Some(bindings::Location::new(
            self.uri.clone()?,
            self.declared_at?,
        ))
    }
}

impl std::fmt::Display for TyProcedure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "(")?;
        for (i, arg) in self
            .normal_args
            .iter()
            .chain(&self.variadic_arg)
            .enumerate()
        {
            if i > 0 {
                write!(f, ", ")?;
            }
            write!(f, "{}{}", mode_prefix(arg.mode), arg.name)?;
            if let Some(ty) = arg.ty.as_ref() {
                write!(f, " As {}", ty)?;
            }
            if arg.variadic {
                write!(f, "...")?;
            }
        }
        write!(f, ")")?;
        if let Some(out) = &self.out {
            write!(f, " As {}", out)?;
        }
        Ok(())
    }
}

#[derive(Clone, Default)]
pub enum TyProcedureOrAny {
    Procedure(Arc<TyProcedure>),
    #[default]
    Any,
}

impl TyProcedure {
    pub fn get_arg(&self, i: usize) -> Option<FormalArg> {
        self.normal_args
            .get(i)
            .or(self.variadic_arg.as_ref())
            .cloned()
    }
}

// A host can report an empty string rather than omitting a declared type entirely -- `Ty::from`
// would otherwise take that literally, producing a nonsense class named "".
pub(crate) fn ty_from_declared(t: Option<String>) -> Option<Ty> {
    t.filter(|t| !t.is_empty()).map(Ty::from)
}

// The type of a `many`/`children` relationship to the class `t`.
pub(crate) fn relationship_object(t: Option<String>) -> Ty {
    let mut cls = ClassTy::from("%Library.RelationshipObject".to_string());
    cls.params = t
        .map(|t| ("ELEMENTTYPE".to_string(), quoted(&t)))
        .into_iter()
        .collect();
    Ty::OREF(ClsOrIns::Ins(cls))
}

// Every type a member's type holds: its own, and for a method each argument's type as well as the
// result's.
pub(crate) trait ClassNames {
    fn class_names(&mut self, f: &mut dyn FnMut(&mut Ty));

    // `This` is the receiver's class; `..#NAME` the receiver's argument for the parameter `NAME`
    // that `owner`, the member's declaring class, defines: the receiver type's own, else the value
    // `given` finds on the receiver's class, else `owner`'s default.
    fn instantiate(
        &mut self,
        receiver: &ClassTy,
        owner: &str,
        given: &dyn Fn(&str) -> Option<String>,
    ) {
        self.class_names(&mut |ty| match ty {
            Ty::This => *ty = Ty::ins(receiver.clone()),
            Ty::Param(param) => {
                let arg = receiver
                    .param(param)
                    .or_else(|| given(param))
                    .or_else(|| crate::mask::generic_default(owner, param));
                if let Some(arg) = arg {
                    *ty = Ty::from(arg);
                }
            }
            Ty::Any | Ty::EmptyStr | Ty::OREF(_) => {}
        });
    }
}

impl ClassNames for Ty {
    fn class_names(&mut self, f: &mut dyn FnMut(&mut Ty)) {
        f(self)
    }
}

impl<T: ClassNames> ClassNames for Option<T> {
    fn class_names(&mut self, f: &mut dyn FnMut(&mut Ty)) {
        if let Some(t) = self {
            t.class_names(f);
        }
    }
}

impl ClassNames for TyProcedure {
    fn class_names(&mut self, f: &mut dyn FnMut(&mut Ty)) {
        for arg in &mut self.normal_args {
            arg.ty.class_names(f);
        }
        if let Some(arg) = &mut self.variadic_arg {
            arg.ty.class_names(f);
        }
        self.out.class_names(f);
    }
}

impl ClassNames for TyProcedureOrAny {
    fn class_names(&mut self, f: &mut dyn FnMut(&mut Ty)) {
        if let TyProcedureOrAny::Procedure(proc) = self {
            Arc::make_mut(proc).class_names(f);
        }
    }
}

impl ClassNames for PropertyTy {
    fn class_names(&mut self, f: &mut dyn FnMut(&mut Ty)) {
        match self {
            PropertyTy::Value(ty)
            | PropertyTy::Multidimensional(ty)
            | PropertyTy::Dispatched(ty)
            | PropertyTy::Collection { element: ty, .. } => ty.class_names(f),
        }
    }
}

impl TyProcedureOrAny {
    pub fn procedure(&self) -> Option<&Arc<TyProcedure>> {
        match self {
            TyProcedureOrAny::Procedure(proc) => Some(proc),
            TyProcedureOrAny::Any => None,
        }
    }
}

impl From<bindings::Signature> for TyProcedure {
    fn from(
        bindings::Signature {
            normal,
            variadic,
            t,
            procedure_block,
            sql: _,
        }: bindings::Signature,
    ) -> Self {
        Self {
            normal_args: normal
                .into_iter()
                .map(|arg| FormalArg::new(arg.mode, arg.name, ty_from_declared(arg.t), arg.default))
                .collect(),
            variadic_arg: variadic
                .map(|v| FormalArg::variadic(v.mode, v.name, ty_from_declared(v.t))),
            out: ty_from_declared(t),
            procedure_block,
            formal_list: true,
            uri: None,
            declared_at: None,
        }
    }
}

impl TyProcedure {
    // A label's signature read from a declaration: untyped where the declaration is, and
    // returning Any rather than nothing when its type isn't given.
    pub(crate) fn from_label(signature: bindings::Signature, uri: Option<String>) -> Self {
        let mut label = Self::from(signature);
        label.out = label.out.or(Some(Ty::Any));
        label.uri = uri;
        label
    }

    // Read from source, so untyped.
    pub(crate) fn to_label(&self, name: String) -> bindings::LabelInfo {
        let signature = bindings::Signature {
            normal: self
                .normal_args
                .iter()
                .map(|arg| bindings::NormalArg {
                    t: None,
                    ..bindings::NormalArg::from(arg)
                })
                .collect(),
            variadic: self.variadic_arg.as_ref().map(|arg| bindings::VariadicArg {
                t: None,
                ..bindings::VariadicArg::from(arg)
            }),
            t: None,
            sql: None,
            procedure_block: self.procedure_block.clone(),
        };
        bindings::LabelInfo {
            name,
            signature: Some(signature),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_string_is_the_number_it_starts_with() {
        let string = |s: &str| Const::String(s.to_string());
        assert_eq!(string("3abc").as_integer(), Some(3));
        assert_eq!(string("+2").as_integer(), Some(2));
        assert_eq!(string("abc").as_integer(), Some(0));
        assert_eq!(string(" 1").as_integer(), Some(0));
        assert_eq!(string("00").as_integer(), Some(0));
        for undecided in ["-3x", ".5x", "1.5", "1E2x", "3."] {
            assert_eq!(string(undecided).as_integer(), None, "{undecided}");
        }
        for truthy in ["3abc", "1.5", ".5x", "1E2x", "-3x", "+2"] {
            assert!(string(truthy).truthy(), "{truthy}");
        }
        for falsy in ["abc", " 1", "", "0x", "-0", "00", "0E5", "."] {
            assert!(!string(falsy).truthy(), "{falsy}");
        }
    }

    #[test]
    fn a_value_type_is_instantiated_too() {
        let mut receiver = ClassTy::from("%Library.RelationshipObject".to_string());
        receiver
            .params
            .insert("ELEMENTTYPE".to_string(), quoted("Demo.Child"));
        let mut element = Ty::from("..#ELEMENTTYPE");
        element.instantiate(&receiver, "%Library.RelationshipObject", &|_| None);
        assert!(matches!(element, Ty::OREF(ClsOrIns::Ins(c)) if c.name == "Demo.Child"));
        let mut this = Ty::from("This");
        this.instantiate(&receiver, "%Library.RelationshipObject", &|_| None);
        assert!(
            matches!(this, Ty::OREF(ClsOrIns::Ins(c)) if c.name == "%Library.RelationshipObject")
        );
    }
}
