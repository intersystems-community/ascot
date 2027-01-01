//! Static context for the checker, in three nested scopes:
//! - `WorkspaceEnv`: one per check run. Resolves classes and members across every open document
//!   (and IRIS, when connected), records cross-file references, and raises "soft" diagnostics
//!   for anything it couldn't confirm.
//! - `DocumentEnv`/`ClassDocument`: the file being checked, with its macros and `#include`s
//!   and, for a class, its name.
//! - `CodeEnv`: one method body or routine block, with `this` and local labels.
//!
//! Reads `details.rs` and `lib.rs`'s `WorkspaceStruct`; produces `types.rs` values for
//! `mod.rs`/`flow.rs` to check against. `lib.rs` also builds a `WorkspaceEnv` to resolve members
//! for hover and go-to-definition, so member lookup rules live here only once.

use std::borrow::Cow;
use std::cell::{Cell, OnceCell, RefCell};
use std::rc::Rc;
use std::sync::Arc;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    ops::Deref,
};

use tygr::{OLC, Parse, Print};

use crate::bindings::{InlayHint, MemberKind, ParameterInfo, RefMode};
use crate::check::errors::*;
use crate::check::flow::{Flow, Join, OutputCell};
use crate::check::keywords::MethodKeywords;
use crate::check::types::*;
pub use crate::details::Positions;
use crate::details::{
    ClassDetails, MemberDetails, MemberKindSpecificDetails, MemberNs, ParameterDetails,
    RoutineElementDetails, WithRange,
};
use crate::diagnostic_filter::Place;
use crate::{
    Definitions, DocKind, MacroDefinitions, Name, SourceMap, WorkspaceStruct, bindings, cos,
    format::{Finding, Span},
    macro_expand::Fidelity,
};
use std::marker::PhantomData;

// A member a lookup found, with the class declaring it, which its type parameters resolve against.
pub(crate) struct Found<T> {
    pub(crate) member: Member<T>,
    is_instance_only: bool,
    pub(crate) origin: String,
}

// A generated method, and whether it's instance-only.
type Generated = (Arc<TyProcedure>, bool);

// One of the three member namespaces IRIS tells apart by syntax -- `..#X`, `..X`, `..X(...)` --
// and the shape of what it holds.
pub(crate) trait Namespace {
    type Ty: ClassNames + Default;
    // Where its members are declared.
    const NS: MemberNs;
    // Measured on IRIS 2026.2: a missing one reads as `""` instead of failing.
    const MISSING_IS_EMPTY: bool = false;
    // The type of a member the workspace class `cls` declares, and whether it's instance-only.
    fn declared(
        member: &WithRange<MemberDetails>,
        uri: &str,
        cls: &ClassDetails,
        env: &WorkspaceEnv,
    ) -> Option<(Self::Ty, bool)>;
    // Likewise for one IRIS reports, corrected by the mask.
    fn reported(member: bindings::MemberInfo) -> Option<(Self::Ty, bool)>;
    // A method as this namespace sees it: the generated members, and those taken as present past
    // a class nobody can see, are all methods.
    fn method(_proc: TyProcedureOrAny) -> Option<Self::Ty> {
        None
    }
    // The member a `%Dispatch*` hook of `obj` stands in for when no class has the name, typed
    // from the hook's signature as `find` resolves it; `None` where no hook applies.
    fn dispatched(
        _obj: &ClsOrIns,
        _mem: &str,
        _find: impl FnOnce(&str) -> Option<TyProcedureOrAny>,
    ) -> Option<Self::Ty> {
        None
    }
}

// `..#NAME` is resolved when the class compiles; `x.#NAME` when it runs, as `$Parameter` is.
pub(crate) struct Parameters<const AT_RUN: bool = false>;
pub(crate) type RunParameters = Parameters<true>;
pub(crate) struct Properties<A>(PhantomData<A>);
pub(crate) struct Methods;

// How `..X` is used, which decides the `%Dispatch*` hook a missing property falls back to.
pub(crate) trait Access {
    const HOOK: Option<&'static str> = None;
}
pub(crate) struct Read;
pub(crate) struct Assign;
// `Set ..X(subs) = v`, a node of a multidimensional property.
pub(crate) struct AssignNode;
// `..X(subs)` once no method is named `X`: a node of a multidimensional property.
pub(crate) struct Called;
// An index key: IRIS wants a declared property, hook or not.
pub(crate) struct Indexed;
impl Access for Read {
    const HOOK: Option<&'static str> = Some("%DispatchGetProperty");
}
impl Access for Assign {
    const HOOK: Option<&'static str> = Some("%DispatchSetProperty");
}
impl Access for AssignNode {
    const HOOK: Option<&'static str> = Some("%DispatchSetMultidimProperty");
}
impl Access for Called {}
impl Access for Indexed {}

// Whether a hook serves `mem`: its name argument, the `name_arg`th, carries no PATTERN, or one
// `mem` matches or that can't be evaluated here (`%DispatchMethod(methodName As
// %String(PATTERN=...))`).
fn serves(hook: &TyProcedure, name_arg: usize, mem: &str) -> bool {
    (hook
        .normal_args
        .get(name_arg)
        .and_then(|arg| arg.ty.as_ref()?.pattern()))
    .is_none_or(|pattern| crate::check::pattern::matches(&pattern, mem) != Some(false))
}

// A parameter is held as written; `parameter_ty` types a read of it.
impl<const AT_RUN: bool> Namespace for Parameters<AT_RUN> {
    type Ty = ParameterDetails;
    const NS: MemberNs = MemberNs::Parameter;
    const MISSING_IS_EMPTY: bool = AT_RUN;

    fn declared(
        member: &WithRange<MemberDetails>,
        _: &str,
        _: &ClassDetails,
        _: &WorkspaceEnv,
    ) -> Option<(ParameterDetails, bool)> {
        match &member.kind {
            MemberKindSpecificDetails::Parameter(p) => Some((p.clone(), false)),
            _ => None,
        }
    }

    // The one place a reported parameter's text becomes the grammar's type and value.
    fn reported(member: bindings::MemberInfo) -> Option<(ParameterDetails, bool)> {
        let MemberKind::Parameter(ParameterInfo { t, v }) = member.kind else {
            return None;
        };
        let parameter = ParameterDetails {
            as_type: t.and_then(|t| <cos::ParameterType>::parse(&t).ok()),
            default: (v.and_then(|v| <cos::ParameterValue>::parse(&v).ok()))
                .map(|v| WithRange::new(v, Default::default())),
        };
        Some((parameter, false))
    }
}

impl<A: Access> Namespace for Properties<A> {
    type Ty = PropertyTy;
    const NS: MemberNs = MemberNs::Property;

    fn declared(
        member: &WithRange<MemberDetails>,
        _: &str,
        cls: &ClassDetails,
        env: &WorkspaceEnv,
    ) -> Option<(PropertyTy, bool)> {
        let MemberKindSpecificDetails::Property {
            collection,
            multidimensional,
            ..
        } = &member.kind
        else {
            return None;
        };
        let ty = env.property_ty(&member.kind, &cls.name.it);
        let ty = match collection {
            _ if *multidimensional => PropertyTy::Multidimensional(ty),
            Some((kind, element)) => PropertyTy::Collection {
                kind: *kind,
                element: element.qualify(env, &cls.name.it),
            },
            None => PropertyTy::Value(ty),
        };
        Some((ty, true))
    }

    fn reported(member: bindings::MemberInfo) -> Option<(PropertyTy, bool)> {
        let ty = match member.kind {
            MemberKind::Property(info) if info.multidimensional => {
                PropertyTy::Multidimensional(ty_from_declared(info.t).unwrap_or_default())
            }
            MemberKind::Property(info) => match info.collection {
                Some(kind) => PropertyTy::Collection {
                    kind,
                    element: ty_from_declared(info.t).unwrap_or_default(),
                },
                None => PropertyTy::Value(ty_from_declared(info.t).unwrap_or_default()),
            },
            MemberKind::Relationship(info) => PropertyTy::Value(match info.cardinality {
                Some(bindings::Cardinality::Many | bindings::Cardinality::Children) => {
                    relationship_object(info.t)
                }
                _ => ty_from_declared(info.t).unwrap_or_default(),
            }),
            _ => return None,
        };
        Some((ty, true))
    }

    // Only the hook's return type matters.
    fn dispatched(
        _obj: &ClsOrIns,
        mem: &str,
        find: impl FnOnce(&str) -> Option<TyProcedureOrAny>,
    ) -> Option<PropertyTy> {
        let hook = find(A::HOOK?)?;
        let hook = hook.procedure();
        if hook.is_some_and(|hook| !serves(hook, 0, mem)) {
            return None;
        }
        let out = hook.and_then(|hook| hook.out.clone());
        Some(PropertyTy::Dispatched(out.unwrap_or_default()))
    }
}

impl Namespace for Methods {
    type Ty = TyProcedureOrAny;
    const NS: MemberNs = MemberNs::Method;

    // `obj.name(args)` once no class declares `name`: a call of `%DispatchMethod`, or of
    // `%DispatchClassMethod(Class, Method, Args...)` on a class, with the hook's signature past the
    // name, so the call is checked as any other.
    fn dispatched(
        obj: &ClsOrIns,
        mem: &str,
        find: impl FnOnce(&str) -> Option<TyProcedureOrAny>,
    ) -> Option<TyProcedureOrAny> {
        let (hook, skip) = if obj.is_ins() {
            ("%DispatchMethod", 1)
        } else {
            ("%DispatchClassMethod", 2)
        };
        let hook = find(hook)?;
        let Some(hook) = hook.procedure() else {
            return Some(TyProcedureOrAny::Any);
        };
        if !serves(hook, skip - 1, mem) {
            return None;
        }
        let normal_args = hook.normal_args.get(skip..).unwrap_or_default().to_vec();
        // The compiler gives a hook declaring no more than its name arguments the canonical
        // `Args...`; one declared without a return type returns what it dispatches to: anything.
        let variadic_arg =
            (hook.variadic_arg.clone()).or_else(|| normal_args.is_empty().then(any_args).flatten());
        Some(TyProcedureOrAny::Procedure(Arc::new(TyProcedure {
            normal_args,
            variadic_arg,
            out: Some(hook.out.clone().unwrap_or_default()),
            ..TyProcedure::clone(hook)
        })))
    }

    fn declared(
        member: &WithRange<MemberDetails>,
        uri: &str,
        cls: &ClassDetails,
        env: &WorkspaceEnv,
    ) -> Option<(TyProcedureOrAny, bool)> {
        let MemberKindSpecificDetails::MethodOrClassMethod(m) = &member.kind else {
            return None;
        };
        let proc = TyProcedure {
            normal_args: m
                .normal_args
                .iter()
                .map(|arg| {
                    arg.it
                        .qualify(env, &cls.name.it)
                        .with_declared_at(arg.range)
                })
                .collect(),
            variadic_arg: (m.variadic_arg.as_ref()).map(|arg| arg.it.qualify(env, &cls.name.it)),
            out: m.out.it.as_ref().map(|ty| ty.qualify(env, &cls.name.it)),
            procedure_block: Some(MethodKeywords::of(cls, m, &mut vec![]).public_list()),
            formal_list: true,
            uri: Some(uri.to_string()),
            declared_at: Some(member.range),
        };
        Some((
            TyProcedureOrAny::Procedure(Arc::new(proc)),
            !m.is_class_method,
        ))
    }

    fn reported(member: bindings::MemberInfo) -> Option<(TyProcedureOrAny, bool)> {
        let location = location(member.uri.as_deref());
        let (m, is_instance_only) = match member.kind {
            MemberKind::Method(m) => (m, true),
            MemberKind::ClassMethod(m) => (m, false),
            _ => return None,
        };
        let mut proc = TyProcedure::from(m);
        proc.uri = location.as_ref().map(|location| location.uri.clone());
        proc.declared_at = location.map(|location| location.range);
        Some((
            TyProcedureOrAny::Procedure(Arc::new(proc)),
            is_instance_only,
        ))
    }

    fn method(proc: TyProcedureOrAny) -> Option<TyProcedureOrAny> {
        Some(proc)
    }
}

impl<T> Member<T> {
    // A member no source declares: generated, dispatched, or taken on trust.
    fn undeclared(ty: T) -> Self {
        Member {
            ty,
            location: None,
            deprecated: false,
            final_: false,
        }
    }
}

pub(super) fn generated_procedure(
    normal_args: Vec<FormalArg>,
    variadic_arg: Option<FormalArg>,
    out: Ty,
) -> Arc<TyProcedure> {
    Arc::new(TyProcedure {
        normal_args,
        variadic_arg,
        out: Some(out),
        procedure_block: Some(vec![]),
        formal_list: true,
        uri: None,
        declared_at: None,
    })
}

// `args...`: a generated method taking anything.
fn any_args() -> Option<FormalArg> {
    Some(FormalArg::variadic(None, "args".into(), None))
}

// A generated method's argument.
pub(super) fn arg(
    mode: Option<RefMode>,
    name: &str,
    ty: impl Into<Ty>,
    default: Option<&str>,
) -> FormalArg {
    FormalArg::new(
        mode,
        name.into(),
        Some(ty.into()),
        default.map(str::to_string),
    )
}

// Where a host-reported class or member is declared: only known when the host could map it to a
// uri (e.g. not a bare IRIS system class), and then only as far as the document.
fn location(uri: Option<&str>) -> Option<bindings::Location> {
    let uri = uri?.to_string();
    Some(bindings::Location::new(uri, bindings::Range::default()))
}

// The `IDKEY` index IRIS gives a persistent class that declares no id key: no `On` clause, so
// its accessors take the id.
fn default_id_key() -> bindings::IndexInfo {
    bindings::IndexInfo {
        on: None,
        abstract_: false,
        condition: None,
        coshard_with: None,
        data: vec![],
        deferred: false,
        extent: false,
        id_key: true,
        internal: false,
        primary_key: false,
        shard_key: false,
        sql_name: None,
        type_: Some(bindings::IndexType::Key),
        unique: false,
    }
}

// A member of an IRIS class, typed.
fn iris_found<N: Namespace>(member: bindings::MemberInfo) -> Option<Found<N::Ty>> {
    let origin = member.origin.clone()?;
    let location = location(member.uri.as_deref());
    let (deprecated, final_) = (member.deprecated, member.final_);
    let (ty, is_instance_only) = N::reported(member)?;
    Some(Found {
        member: Member {
            ty,
            location,
            deprecated,
            final_,
        },
        is_instance_only,
        origin,
    })
}

fn location_of(class: &Class) -> Option<bindings::Location> {
    match class {
        Class::Workspace(uri, details) => {
            Some(bindings::Location::new(uri.clone(), details.name.range))
        }
        Class::Iris(info) => location(info.uri.as_deref()),
        Class::Unknown(_) => None,
    }
}

// A class as a check run sees it; `None` from `resolve` means no class by that name exists: IRIS
// has none, or there is no IRIS at all and the class isn't in the workspace.
pub(super) enum Class {
    Workspace(String, Arc<crate::ClassDetails>),
    Iris(Arc<bindings::ClassInfo>),
    // One nobody can see: an IRIS lookup that failed (with its reason), or a workspace file that
    // doesn't parse. Taken as present, with whatever members anyone asks of it.
    Unknown(Option<String>),
}

// `Query Q(args)`'s generated family, in the shapes IRIS gives them (`QUERY_METHOD_SUFFIXES`):
// `QFunc(args)` is its result set; `QExecute` takes a handle out and the query's arguments;
// `QFetch`, `QFetchRows`, `QClose`, `QGetInfo` and `QGetODBCInfo` are fixed; `QPrepare` and
// `QSendODBC` are left loose.
fn query_methods(normal: Vec<FormalArg>, variadic: Option<FormalArg>) -> Vec<(String, Generated)> {
    let (by_ref, output) = (Some(RefMode::ByRef), Some(RefMode::Output));
    let handle = |mode| arg(mode, "qHandle", "%Binary", None);
    let status = || Ty::from("%Status");
    let proc = generated_procedure;
    let execute = std::iter::once(handle(output))
        .chain(normal.iter().cloned())
        .collect();
    [
        (
            "Func",
            proc(normal, variadic.clone(), Ty::from("%SQL.StatementResult")),
        ),
        ("Execute", proc(execute, variadic, status())),
        (
            "Fetch",
            proc(
                vec![
                    handle(by_ref),
                    arg(output, "Row", "%List", None),
                    arg(output, "AtEnd", "%Integer", Some("0")),
                ],
                None,
                status(),
            ),
        ),
        (
            "FetchRows",
            proc(
                vec![
                    handle(by_ref),
                    arg(None, "FetchCount", "%Integer", Some("0")),
                    arg(output, "RowSet", "%List", None),
                    arg(output, "ReturnCount", "%Integer", None),
                    arg(output, "AtEnd", "%Integer", None),
                ],
                None,
                status(),
            ),
        ),
        ("Close", proc(vec![handle(by_ref)], None, status())),
        (
            "GetInfo",
            proc(
                vec![
                    arg(output, "colinfo", "%List", None),
                    arg(output, "parminfo", "%List", None),
                    arg(output, "idinfo", "%List", None),
                    handle(by_ref),
                    arg(None, "extoption", "%Integer", Some("0")),
                    arg(output, "extinfo", "%List", None),
                ],
                None,
                status(),
            ),
        ),
        (
            "GetODBCInfo",
            proc(
                vec![
                    arg(output, "colinfo", "%List", None),
                    arg(output, "parminfo", "%List", None),
                ],
                None,
                status(),
            ),
        ),
        ("Prepare", proc(vec![], any_args(), status())),
        ("SendODBC", proc(vec![], any_args(), status())),
    ]
    .into_iter()
    .map(|(suffix, proc)| (suffix.to_string(), (proc, false)))
    .collect()
}

// A generated property method: suffix, argument, result (`Prop`: the property's type), instance-only.
struct Shape(&'static str, Arg, Out, bool);

#[derive(Clone, Copy)]
enum Arg {
    None,
    Value,
    Id,
    Force,
    NoSwizzle,
    Oid,
}

#[derive(Clone, Copy)]
enum Out {
    Prop,
    String,
    Status,
    Boolean,
    Oid,
}

impl Shape {
    fn procedure(&self, prop: &Ty) -> Generated {
        let Shape(_, shape, out, is_instance_only) = *self;
        let one = |name, ty: Ty, default| vec![arg(None, name, ty, default)];
        let args = match shape {
            Arg::None => vec![],
            Arg::Value => one("value", prop.clone(), None),
            Arg::Id => one("id", Ty::from("%String"), None),
            Arg::Force => one("force", Ty::from("%Integer"), Some("0")),
            Arg::NoSwizzle => one("noswizzle", Ty::from("%Boolean"), Some("0")),
            Arg::Oid => one("newvalue", Ty::from("%ObjectIdentity"), None),
        };
        let out = match out {
            Out::Prop => prop.clone(),
            Out::String => Ty::from("%String"),
            Out::Status => Ty::from("%Status"),
            Out::Boolean => Ty::from("%Boolean"),
            Out::Oid => Ty::from("%ObjectIdentity"),
        };
        (generated_procedure(args, None, out), is_instance_only)
    }
}

const ACCESSORS: &[Shape] = &[
    Shape("Get", Arg::None, Out::Prop, true),
    Shape("Set", Arg::Value, Out::Status, true),
    Shape("IsModified", Arg::None, Out::Boolean, true),
];

// `%Compiler.Type.Object`'s, as the dictionary declares them: an OID in and out of `GetObject`
// and `SetObject`, `UnSwizzle` private to the class (a plain instance method here).
const OBJECT_ACCESSORS: &[Shape] = &[
    Shape("GetObject", Arg::Force, Out::Oid, true),
    Shape("GetObjectId", Arg::Force, Out::String, true),
    Shape("SetObject", Arg::Oid, Out::Status, true),
    Shape("SetObjectId", Arg::Id, Out::Status, true),
    Shape("NewObject", Arg::None, Out::Prop, true),
    Shape("GetSwizzled", Arg::NoSwizzle, Out::Prop, true),
    Shape("UnSwizzle", Arg::Force, Out::Status, true),
    Shape("IsValid", Arg::Value, Out::Status, false),
];

// A serial object's alone: `..PetIsEmpty()` on a persistent reference is MPP5376.
const SERIAL_ACCESSORS: &[Shape] = &[Shape("IsEmpty", Arg::None, Out::Boolean, true)];

// `%Compiler.Type.Collection`'s class methods, as the dictionary declares them.
fn collection_methods() -> Vec<(String, Generated)> {
    let val = || arg(None, "val", "%String", Some("\"\""));
    let delim = || arg(None, "delim", "%String", Some("\"\""));
    let string = || Ty::from("%String");
    [
        (
            "BuildValueArray",
            vec![
                arg(None, "value", "%Binary", None),
                arg(Some(RefMode::ByRef), "array", "%Binary", None),
            ],
            Ty::from("%Status"),
        ),
        ("CollectionToDisplay", vec![val(), delim()], string()),
        ("CollectionToOdbc", vec![val()], string()),
        ("DisplayToCollection", vec![val(), delim()], string()),
        ("OdbcToCollection", vec![val()], string()),
    ]
    .into_iter()
    .map(|(suffix, args, out)| {
        (
            suffix.to_string(),
            (generated_procedure(args, None, out), false),
        )
    })
    .collect()
}

const CONVERSIONS: &[Shape] = &[
    Shape("IsValid", Arg::Value, Out::Status, false),
    Shape("LogicalToDisplay", Arg::Value, Out::String, false),
    Shape("LogicalToOdbc", Arg::Value, Out::String, false),
    Shape("LogicalToStorage", Arg::Value, Out::String, false),
    Shape("LogicalToXSD", Arg::Value, Out::String, false),
    Shape("Normalize", Arg::Value, Out::Prop, false),
    Shape("DisplayToLogical", Arg::Value, Out::Prop, false),
    Shape("OdbcToLogical", Arg::Value, Out::Prop, false),
    Shape("StorageToLogical", Arg::Value, Out::Prop, false),
    Shape("XSDToLogical", Arg::Value, Out::Prop, false),
];

// Every member `%Library.SystemBase` and `%Library.RegisteredObject` contribute
// to every object class, taken as present when that chain can't be resolved (see
// `registered_object_member`) -- cross-checked against InterSystems' own class reference
// (docs.intersystems.com, `%25CSP.Documatic.cls?LIBRARY=%25SYS&CLASSNAME=...`), not memory:
// - https://docs.intersystems.com/irisforhealth20262/csp/documatic/%25CSP.Documatic.cls?LIBRARY=%25SYS&CLASSNAME=%25Library.SystemBase
// - https://docs.intersystems.com/irisforhealth20262/csp/documatic/%25CSP.Documatic.cls?LIBRARY=%25SYS&CLASSNAME=%25Library.RegisteredObject
// Minus the `%Dispatch*` hooks and `%OnNew`, whose defaults mask.json drops.
const REGISTERED_OBJECT_MEMBERS: &[&str] = &[
    // %Library.SystemBase
    "%ClassIsLatestVersion",
    "%New",
    "%ClassName",
    "%Extends",
    "%GetParameter",
    "%IsA",
    "%OriginalNamespace",
    "%PackageName",
    "%SetModified",
    // %Library.RegisteredObject
    "%AddToSaveSet",
    "%ConstructClone",
    "%IsModified",
    "%NormalizeObject",
    "%ObjectModified",
    "%RemoveFromSaveSet",
    "%SerializeObject",
    "%ValidateObject",
];

// The class name a parameter's value is, when it is a string literal of one.
pub(crate) fn class_name_value(value: &str) -> Option<&str> {
    let name = value.strip_prefix('"')?.strip_suffix('"')?;
    let letters = |b: u8| b.is_ascii_alphanumeric() || b == b'.' || b == b'%';
    (!name.is_empty() && name.bytes().all(letters)).then_some(name)
}

impl<'a> WorkspaceEnv<'a> {
    // The method `mem` of `cls` overrides: the first a superclass declares, as `cls` sees it, with
    // the class that declares it. Nothing is reported for a class in the chain nobody can see.
    pub(crate) fn overridden_method(
        &self,
        cls: &str,
        mem: &str,
    ) -> Option<(String, TyProcedureOrAny)> {
        let found = self.overridden::<Methods>(cls, mem)?;
        let receiver = ClassTy::from(cls.to_string());
        let given = |param: &str| self.parameter_value(cls, param);
        let mut ty = found.member.ty;
        ty.instantiate(&receiver, &found.origin, &given);
        Some((found.origin, ty))
    }

    // The nearest superclass declaration of `mem` in `N`'s namespace, which `cls`'s own overrides.
    pub(crate) fn overridden<N: Namespace>(&self, cls: &str, mem: &str) -> Option<Found<N::Ty>> {
        self.inherited::<N>(cls, mem).next()
    }

    // The superclass declarations of `mem` in `N`'s namespace, the nearest first.
    pub(crate) fn inherited<'s, N: Namespace>(
        &'s self,
        cls: &str,
        mem: &'s str,
    ) -> impl Iterator<Item = Found<N::Ty>> + 's {
        (self.ancestry(cls).skip(1))
            .filter_map(move |(_, resolved)| self.declared_in::<N>(&resolved, mem))
    }

    // The names in `N`'s namespace along `cls`'s chain -- all ObjectScript can refer to there.
    pub(crate) fn names<N: Namespace>(&self, cls: &str) -> Vec<String> {
        let mut names = Vec::new();
        for (cls, resolved) in self.ancestry(cls) {
            // A hash map's names, sorted: a message lists them, the same on every run.
            let mut keys = Vec::new();
            match &resolved {
                Some(Class::Workspace(_, details)) => keys.extend(details.names(N::NS).cloned()),
                Some(Class::Iris(info)) => names.extend(
                    (info.members.iter())
                        .filter(|m| MemberNs::of_info(&m.kind) == N::NS)
                        .map(|m| m.name.clone()),
                ),
                Some(Class::Unknown(_)) | None => continue,
            }
            if N::NS == MemberNs::Method {
                keys.extend(self.generated_members(&cls, &resolved).keys().cloned());
            }
            keys.sort();
            names.extend(keys);
        }
        names
    }

    // The members declared along `cls`'s chain, each with its class, the nearest of a name first
    // and the ones it overrides left out. The generated ones are not listed.
    pub(crate) fn members(&self, cls: &str) -> Vec<bindings::MemberInfo> {
        let mut seen = HashSet::new();
        let mut members = Vec::new();
        for (cls, resolved) in self.ancestry(cls) {
            let own: Vec<bindings::MemberInfo> = match &resolved {
                Some(Class::Workspace(uri, details)) => (details.members.in_order().into_iter())
                    .map(|member| bindings::MemberInfo {
                        uri: Some(uri.clone()),
                        origin: Some(cls.clone()),
                        ..bindings::MemberInfo::of(member, details)
                    })
                    .collect(),
                Some(Class::Iris(info)) => info.members.clone(),
                Some(Class::Unknown(_)) | None => continue,
            };
            let new = |m: &bindings::MemberInfo| {
                seen.insert((MemberNs::of_info(&m.kind), m.name.clone()))
            };
            members.extend(own.into_iter().filter(new));
        }
        members
    }

    // Every class named in `cls`'s own or any ancestor's `[PropertyClass = ...]` -- each one's
    // own `Parameter`s are valid property type-parameters throughout `cls`'s whole subtree (see
    // https://docs.intersystems.com/irislatest/csp/docbook/DocBook.UI.Page.cls?KEY=ROBJ_class_propertyclass,
    // "Effect on Subclasses").
    pub(crate) fn property_classes(&self, cls: &str) -> Vec<String> {
        (self.ancestry(cls))
            .flat_map(|(_, resolved)| match resolved {
                Some(Class::Workspace(_, details)) => details.keywords.property_class.clone(),
                Some(Class::Iris(info)) => info.property_class.clone(),
                Some(Class::Unknown(_)) | None => vec![],
            })
            .collect()
    }

    // The methods IRIS generates for `cls`'s own properties, indices and queries, built on the
    // first miss among the declared ones. Over-approximates: what IRIS emits is generator-dependent.
    fn generated_members(
        &self,
        cls: &str,
        resolved: &Option<Class>,
    ) -> Rc<HashMap<String, Generated>> {
        if let Some(built) = self.generated.borrow().get(cls) {
            return built.clone();
        }
        let mut generated: HashMap<String, Generated> = HashMap::new();
        let mut add = |name: &str, family: Vec<(String, Generated)>| {
            for (suffix, method) in family {
                generated.entry(format!("{name}{suffix}")).or_insert(method);
            }
        };
        // `%New` takes the class's own `%OnNew`'s arguments, which the dictionary doesn't record.
        let new = |on_new: Option<Found<TyProcedureOrAny>>| match on_new
            .and_then(|f| f.member.ty.procedure().cloned())
        {
            Some(on_new) => {
                let new = Arc::new(TyProcedure {
                    out: Some(Ty::This),
                    procedure_block: Some(vec![]),
                    formal_list: true,
                    ..TyProcedure::clone(&on_new)
                });
                vec![("%New".to_string(), (new, false))]
            }
            None => vec![],
        };
        match resolved {
            Some(Class::Workspace(_, details)) => {
                // By name: of two properties generating one method name, the same one wins.
                for (name, property) in BTreeMap::from_iter(&details.members.property) {
                    if let MemberKindSpecificDetails::Property { collection, .. } = &property.kind {
                        let ty = self.property_ty(&property.kind, cls);
                        add(name, self.property_methods(ty, collection.is_some()));
                    }
                }
                for (name, index) in &details.members.index {
                    if let MemberKindSpecificDetails::Index(index) = &index.kind {
                        add(name, self.index_methods(cls, &index.into()));
                    }
                }
                // A persistent class without an id key of its own gets IRIS's `IDKEY` on the id.
                let declares_id_key = details.members.index.values().any(|index| {
                    matches!(&index.kind, MemberKindSpecificDetails::Index(index) if index.id_key)
                });
                if !declares_id_key && self.is_persistent(cls) {
                    add("IDKEY", self.index_methods(cls, &default_id_key()));
                }
                for (name, query) in &details.members.query {
                    if let MemberKindSpecificDetails::Query {
                        normal_args,
                        variadic_arg,
                        ..
                    } = &query.kind
                    {
                        let normal = (normal_args.iter())
                            .map(|arg| arg.it.qualify(self, cls))
                            .collect();
                        let variadic = variadic_arg.as_ref().map(|arg| arg.it.qualify(self, cls));
                        add(name, query_methods(normal, variadic));
                    }
                }
                add("", new(self.declared_in::<Methods>(resolved, "%OnNew")));
            }
            Some(Class::Iris(info)) => {
                for member in &info.members {
                    let name = member.name.as_str();
                    match &member.kind {
                        MemberKind::Property(_) | MemberKind::Relationship(_) => {
                            let found = iris_found::<Properties<Read>>(member.clone());
                            let ty = match found.map(|found| found.member.ty) {
                                Some(PropertyTy::Value(ty)) => ty,
                                _ => Ty::Any,
                            };
                            let collection = matches!(&member.kind,
                                MemberKind::Property(info) if info.collection.is_some());
                            add(name, self.property_methods(ty, collection));
                        }
                        MemberKind::Index(index) => add(name, self.index_methods(cls, index)),
                        MemberKind::Query(sig) => {
                            let proc = TyProcedure::from(sig.clone());
                            add(name, query_methods(proc.normal_args, proc.variadic_arg));
                        }
                        MemberKind::Method(_) | MemberKind::ClassMethod(_) if name == "%OnNew" => {
                            add("", new(iris_found::<Methods>(member.clone())));
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
        let generated = Rc::new(generated);
        self.generated
            .borrow_mut()
            .insert(cls.to_string(), generated.clone());
        generated
    }

    // `Property X As <ty>`'s accessors, object accessors for a reference, the collection methods
    // of a `list Of`/`array Of`, and the type class's class methods projected under `X`
    // (`%String`'s `LogicalToDisplay` becomes `XLogicalToDisplay`).
    fn property_methods(&self, ty: Ty, collection: bool) -> Vec<(String, Generated)> {
        let family = |shapes: &[Shape]| -> Vec<(String, Generated)> {
            shapes
                .iter()
                .map(|shape| (shape.0.to_string(), shape.procedure(&ty)))
                .collect()
        };
        let type_class = match &ty {
            Ty::OREF(obj) => Some(obj.name().to_string()),
            _ => None,
        };
        // Object accessors need a reference type; assume one when the type can't be resolved.
        let is_datatype = type_class.as_deref().map(|cls| self.is_datatype(cls));
        let is_reference = is_datatype == Some(Some(false));
        let mut methods = family(ACCESSORS);
        // `GetStored` yields a reference's stored id, a datatype's stored value.
        let stored = if is_reference { Out::String } else { Out::Prop };
        methods.extend(family(&[Shape("GetStored", Arg::Id, stored, false)]));
        if is_datatype.is_some_and(|is_datatype| is_datatype != Some(true)) {
            methods.extend(family(OBJECT_ACCESSORS));
            let class_type = type_class.as_deref().and_then(|cls| self.class_type(cls));
            if !is_reference || class_type == Some(Some(bindings::ClassType::Serial)) {
                methods.extend(family(SERIAL_ACCESSORS));
            }
        }
        if collection {
            methods.extend(collection_methods());
        }
        if is_reference {
            return methods;
        }
        let (projected, complete) = match type_class.as_deref() {
            Some(cls) => self.class_methods(cls),
            None => (HashMap::new(), false),
        };
        methods.extend(
            projected
                .into_iter()
                .filter(|(name, _)| !matches!(name.as_str(), "LogicalToJSON" | "JSONToLogical")),
        );
        // An unresolvable or undeclared type gets `%String`'s conversion family.
        if !complete {
            methods.extend(family(CONVERSIONS));
        }
        methods
    }

    // `cls`'s class methods, own and inherited, nearest first; `false` past a class nobody can see.
    fn class_methods(&self, cls: &str) -> (HashMap<String, Generated>, bool) {
        let mut methods: HashMap<String, Generated> = HashMap::new();
        let mut complete = true;
        for (_, resolved) in self.ancestry(cls) {
            match &resolved {
                Some(Class::Workspace(_, details)) => {
                    for (name, member) in &details.members.method {
                        if let MemberKindSpecificDetails::MethodOrClassMethod(method) = &member.kind
                            && method.is_class_method
                            && let Some(found) = self.declared_in::<Methods>(&resolved, name)
                            && let Some(proc) = found.member.ty.procedure()
                        {
                            methods.entry(name.clone()).or_insert((proc.clone(), false));
                        }
                    }
                }
                Some(Class::Iris(info)) => {
                    for member in &info.members {
                        if matches!(member.kind, MemberKind::ClassMethod(_))
                            && let Some(found) = iris_found::<Methods>(member.clone())
                            && let Some(proc) = found.member.ty.procedure()
                        {
                            methods
                                .entry(member.name.clone())
                                .or_insert((proc.clone(), false));
                        }
                    }
                }
                Some(Class::Unknown(_)) | None => complete = false,
            }
        }
        (methods, complete)
    }

    // The accessors IRIS generates for an index, as measured: nothing for a bitmap or an index
    // subscripted on a collection; `Exists(keys..., Output id)` for any other with keys, or for an
    // id key, whose one argument is the id; `Open(keys..., concurrency, ByRef sc)` and
    // `Delete(keys..., concurrency)` too when it is unique, a primary key or the id key. `Open`
    // returns the class it is called on, not `cls`.
    fn index_methods(&self, cls: &str, index: &bindings::IndexInfo) -> Vec<(String, Generated)> {
        let keys = index.on.as_deref().unwrap_or_default();
        if index.type_ == Some(bindings::IndexType::Bitmap)
            || keys.iter().any(|key| key.subscript.is_some())
            || (keys.is_empty() && !index.id_key)
        {
            return vec![];
        }
        let this = ClsOrIns::Ins(ClassTy::from(cls.to_string()));
        let mut args: Vec<FormalArg> = keys
            .iter()
            .map(|key| {
                // Quietly: `check_cls` resolves the key itself, hint and all.
                let found = self
                    .without_diagnostics(|| {
                        self.find::<Properties<Read>>(
                            &this,
                            &key.property,
                            true,
                            bindings::Range::default(),
                        )
                    })
                    .ok()
                    .flatten();
                let ty = match found.map(|found| found.ty) {
                    Some(PropertyTy::Value(ty)) => ty,
                    _ => Ty::Any,
                };
                arg(None, "value", ty, None)
            })
            .collect();
        if keys.is_empty() {
            args.push(arg(None, "id", "%String", None));
        }
        // A child class's id follows its parent's, so its id-key accessors take the parent's id
        // first: `IDKEYExists(parentId, key)`; without it, <UNDEFINED>.
        let parent = index.id_key.then(|| match self.resolve(cls)? {
            Class::Workspace(_, details) => (details.members.property.iter())
                .find(|(_, property)| {
                    matches!(
                        &property.kind,
                        MemberKindSpecificDetails::Property {
                            cardinality: Some(bindings::Cardinality::Parent),
                            ..
                        }
                    )
                })
                .map(|(name, _)| name.clone()),
            Class::Iris(info) => (info.members.iter())
                .find(|member| {
                    matches!(&member.kind, MemberKind::Relationship(relationship)
                        if matches!(relationship.cardinality, Some(bindings::Cardinality::Parent)))
                })
                .map(|member| member.name.clone()),
            Class::Unknown(_) => None,
        });
        if let Some(parent) = parent.flatten() {
            args.insert(0, arg(None, &parent, "%String", None));
        }
        let exists = (
            "Exists",
            vec![arg(Some(RefMode::Output), "id", "%String", None)],
            Ty::from("%Boolean"),
        );
        let open_and_delete = [
            (
                "Open",
                vec![
                    arg(None, "concurrency", "%Integer", Some("-1")),
                    arg(Some(RefMode::ByRef), "sc", "%Status", Some("$$$OK")),
                ],
                Ty::This,
            ),
            (
                "Delete",
                vec![arg(None, "concurrency", "%Integer", Some("-1"))],
                Ty::from("%Status"),
            ),
        ];
        let unique = index.unique || index.primary_key || index.id_key;
        std::iter::once(exists)
            .chain(unique.then_some(open_and_delete).into_iter().flatten())
            .map(|(suffix, extra, out)| {
                let args = args.iter().cloned().chain(extra).collect();
                (
                    suffix.to_string(),
                    (generated_procedure(args, None, out), false),
                )
            })
            .collect()
    }

    // IRIS keeps the three namespaces apart by syntax: `..#X` is a parameter, `..X(...)` a method
    // before a property, bare `..X` a property only, never a method, even one without arguments.
    pub(crate) fn resolve_mem<N: Namespace>(
        &self,
        ty: &Ty,
        mem: String,
        range: bindings::Range,
    ) -> Result<Member<N::Ty>, TypeError> {
        let Ty::OREF(obj) = ty else {
            // IRIS raises <INVALID OREF>.
            if *ty == Ty::EmptyStr {
                let err = QuasiTypeError::cannot_find_member(ty.to_string(), mem, vec![], false);
                self.add_soft_error(err, range);
            }
            return Ok(Member::undeclared(N::Ty::default()));
        };
        // Measured on IRIS 2026.2: `string.#NAME` is `$Parameter(string, "NAME")`.
        if N::NS == MemberNs::Parameter
            && matches!(obj, ClsOrIns::Ins(cls) if self.is_datatype(&cls.name) == Some(true))
        {
            self.add_soft_error(TypeErrorKind::ParameterOfString.into(), range);
            return Ok(Member::undeclared(N::Ty::default()));
        }
        if let Some(found) = self.lookup_mem::<N>(ty, &mem, range)? {
            return Ok(found);
        }
        // No class declares it: reported softly, and taken as present and untyped, so every such
        // access is reported and the rest of the body still checked.
        let err = {
            let names = self.names::<N>(obj.name());
            let mut suggestions = crate::check::top_similar(
                &mem,
                names
                    .iter()
                    .map(String::as_str)
                    .filter(|n| !n.contains("%%")),
                5,
            );
            let mut has_get = false;
            if N::NS == MemberNs::Property {
                // A `%Get` means the class may take any name, and a misspelled property is
                // often one of its `%Get`-style accessors, offered regardless of score.
                let methods = self.names::<Methods>(obj.name());
                has_get = methods.iter().any(|n| n == "%Get");
                if has_get {
                    for name in methods {
                        if name.starts_with("%Get")
                            && !suggestions.iter().any(|s| s.eq_ignore_ascii_case(&name))
                        {
                            suggestions.push(name);
                        }
                    }
                }
            }
            // `##class(X)` names X itself, not some subclass's instance: what it lacks is missing.
            if obj.is_ins() && self.is_abstract(obj.name()) {
                TypeErrorKind::CannotFindMemberOnAbstract {
                    cls: obj.to_string(),
                    mem,
                    suggestions: Suggestions(suggestions),
                }
                .into()
            } else if N::MISSING_IS_EMPTY {
                TypeErrorKind::CannotFindParameter {
                    cls: obj.to_string(),
                    mem,
                    suggestions: Suggestions(suggestions),
                }
                .into()
            } else {
                QuasiTypeError::cannot_find_member(obj.to_string(), mem, suggestions, has_get)
            }
        };
        self.add_soft_error(err, range);
        Ok(Member::undeclared(N::Ty::default()))
    }

    // `mem` of `ty` as some class declares it, `None` when none does; a member of an unresolved
    // `Any`/`This`/`..#NAME` type (the last a mask bug) is taken as present and untyped.
    pub(crate) fn lookup_mem<N: Namespace>(
        &self,
        ty: &Ty,
        mem: &str,
        range: bindings::Range,
    ) -> Result<Option<Member<N::Ty>>, TypeError> {
        let found = self.find_mem::<N>(ty, mem, range)?;
        Ok(found.or_else(|| self.dispatched_mem::<N>(ty, mem, range)))
    }

    // `lookup_mem` short of the dispatch: what a class declares.
    pub(crate) fn find_mem<N: Namespace>(
        &self,
        ty: &Ty,
        mem: &str,
        range: bindings::Range,
    ) -> Result<Option<Member<N::Ty>>, TypeError> {
        let Ty::OREF(obj) = ty else {
            return Ok((*ty != Ty::EmptyStr).then(|| Member::undeclared(N::Ty::default())));
        };
        self.find::<N>(obj, mem, true, range)
            .map_err(|err| err.into_error(|| range))
    }

    // Dynamic dispatch: what a class overriding the hook makes of a member name no class has.
    pub(crate) fn dispatched_mem<N: Namespace>(
        &self,
        ty: &Ty,
        mem: &str,
        range: bindings::Range,
    ) -> Option<Member<N::Ty>> {
        let Ty::OREF(obj) = ty else {
            return None;
        };
        let hook = |hook: &str| Some(self.find::<Methods>(obj, hook, true, range).ok()??.ty);
        N::dispatched(obj, mem, hook).map(Member::undeclared)
    }

    // The value the nearest class up from `cls` gives the parameter `param`, when it is a class
    // name: what `..#param` types a member as on this receiver.
    fn parameter_value(&self, cls: &str, param: &str) -> Option<String> {
        let declared = self
            .ancestry(cls)
            .find_map(|(_, resolved)| match &resolved {
                Some(Class::Workspace(_, details)) => {
                    match &details.member(MemberNs::Parameter, param)?.kind {
                        MemberKindSpecificDetails::Parameter(p) => {
                            Some(p.default.as_ref().map(|v| v.it.print()))
                        }
                        _ => None,
                    }
                }
                Some(Class::Iris(info)) => {
                    let own = (info.members.iter())
                        .find(|m| {
                            m.name == param && MemberNs::of_info(&m.kind) == MemberNs::Parameter
                        })
                        .cloned()?;
                    match own.kind {
                        MemberKind::Parameter(p) => Some(p.v),
                        _ => None,
                    }
                }
                Some(Class::Unknown(_)) | None => None,
            })?;
        // A quoted class name binds; an `{expression}` or anything else binds to a class this
        // checker can't name, so the member is unknown rather than the default.
        let value = declared?;
        Some(
            class_name_value(&value)
                .unwrap_or("%Library.Any")
                .to_string(),
        )
    }

    // Where IRIS finds `mem` on `obj`: each class along the chain in precedence order, its own
    // declared members then its generated ones, so the first match is the one IRIS compiles in.
    // The walk ends at a class nobody can see, since whatever it declares would shadow the rest;
    // `own = false` starts at the superclasses, for `##super`.
    fn find<N: Namespace>(
        &self,
        obj: &ClsOrIns,
        mem: &str,
        own: bool,
        range: bindings::Range,
    ) -> Result<Option<Member<N::Ty>>, QuasiTypeError> {
        let (ClsOrIns::Ins(receiver) | ClsOrIns::Cls(receiver)) = obj;
        // A missing superclass is reported where it is named; the receiver's class is for here.
        if own && self.resolve(&receiver.name).is_none() {
            let cls = receiver.name.clone();
            self.add_soft_error(TypeErrorKind::CannotFindClass { cls }.into(), range);
            return Ok(Some(Member::undeclared(N::Ty::default())));
        }
        let found = self
            .ancestry(&receiver.name)
            .skip(usize::from(!own))
            .find_map(|(cls, resolved)| {
                let found = match &resolved {
                    // Past a class nobody can see -- not in the environment, or unreadable -- the
                    // member may be anything: taken on trust, with a hint -- except what every
                    // object class has.
                    None | Some(Class::Unknown(_)) => {
                        let reason = match &resolved {
                            Some(Class::Unknown(reason)) => reason.as_ref(),
                            _ => None,
                        };
                        // Past a class nobody can see, the methods every object class gets from
                        // `%SystemBase`/`%RegisteredObject` are taken as present and untyped --
                        // unless `cls` is another hierarchy root.
                        let registered = REGISTERED_OBJECT_MEMBERS.contains(&mem)
                            && !["%Library.DataType", "%Library.FunctionalIndex"]
                                .contains(&cls.as_str());
                        let proc = if mem == "%New" {
                            TyProcedureOrAny::Procedure(generated_procedure(
                                vec![],
                                any_args(),
                                Ty::This,
                            ))
                        } else {
                            TyProcedureOrAny::Any
                        };
                        match registered.then(|| N::method(proc)).flatten() {
                            Some(ty) => Found {
                                member: Member::undeclared(ty),
                                is_instance_only: false,
                                origin: cls.clone(),
                            },
                            None => {
                                let err = match reason {
                                    Some(reason) => TypeErrorKind::IrisLookupFailed {
                                        lookup: IrisLookup {
                                            kind: DocKind::Cls,
                                            name: cls.clone(),
                                        },
                                        reason: reason.clone(),
                                    },
                                    None => TypeErrorKind::UnconfirmedMember {
                                        cls: receiver.name.clone(),
                                        mem: mem.to_string(),
                                        on: SuperclassOf(cls != receiver.name),
                                        unseen: if matches!(resolved, Some(Class::Unknown(None))) {
                                            UnseenClass::Unparsed(cls.clone())
                                        } else {
                                            UnseenClass::Missing(cls.clone())
                                        },
                                    },
                                };
                                self.add_soft_diagnostic(err.at(range).into());
                                return Some(Ok(Some(Member::undeclared(N::Ty::default()))));
                            }
                        }
                    }
                    Some(_) => {
                        // Every generated member is a method, so only a method lookup consults them,
                        // and only once it's needed: building the table looks properties up itself.
                        let generated = || {
                            let table = (N::NS == MemberNs::Method)
                                .then(|| self.generated_members(&cls, &resolved))?;
                            let (proc, is_instance_only) = table.get(mem).cloned()?;
                            let proc = N::method(TyProcedureOrAny::Procedure(proc))?;
                            Some(Found {
                                member: Member::undeclared(proc),
                                is_instance_only,
                                origin: cls.clone(),
                            })
                        };
                        self.declared_in::<N>(&resolved, mem).or_else(generated)?
                    }
                };
                if found.is_instance_only && !obj.is_ins() {
                    let name = mem.to_string();
                    return Some(Err(
                        TypeErrorKind::AccessInstanceOnlyMemberFromClassContext { name }.into(),
                    ));
                }
                if found.member.deprecated {
                    let what = format!("{:?} '{mem}' of {}", N::NS, found.origin);
                    self.add_soft_error(TypeErrorKind::Deprecated { what }.into(), range);
                }
                let mut member = found.member;
                let given = |param: &str| self.parameter_value(&receiver.name, param);
                member.ty.instantiate(receiver, &found.origin, &given);
                Some(Ok(Some(member)))
            });
        found.unwrap_or(Ok(None))
    }

    // `mem` as the class itself declares it, in the workspace or as IRIS reports it.
    fn declared_in<N: Namespace>(
        &self,
        resolved: &Option<Class>,
        mem: &str,
    ) -> Option<Found<N::Ty>> {
        match resolved {
            Some(Class::Workspace(uri, details)) => {
                let member = details.member(N::NS, mem)?;
                let (ty, is_instance_only) = N::declared(member, uri, details, self)?;
                let location = bindings::Location::new(uri.to_string(), member.it.name.range);
                Some(Found {
                    member: Member {
                        ty,
                        location: Some(location),
                        deprecated: member.deprecated,
                        final_: member.final_,
                    },
                    is_instance_only,
                    origin: details.name.it.clone(),
                })
            }
            Some(Class::Iris(info)) => {
                let named =
                    |m: &&bindings::MemberInfo| m.name == mem || m.aliases.iter().any(|a| a == mem);
                let member = (info.members.iter())
                    .find(|m| named(m) && MemberNs::of_info(&m.kind) == N::NS)
                    .cloned()?;
                iris_found::<N>(member)
            }
            Some(Class::Unknown(_)) | None => None,
        }
    }

    // Every `Include` declared by a superclass of `cls`, open in this workspace or reached
    // through IRIS.
    pub(crate) fn inherited_include_names(
        &self,
        cls: &crate::details::ClassDetails,
    ) -> Vec<String> {
        (self.ancestry(&cls.name.it).skip(1))
            .flat_map(|(_, resolved)| match resolved {
                Some(Class::Workspace(_, details)) => {
                    details.include_names.iter().map(|i| i.it.clone()).collect()
                }
                Some(Class::Iris(info)) => info.include.clone(),
                Some(Class::Unknown(_)) | None => vec![],
            })
            .collect()
    }

    // The type of the property that `property` declares in the class `context`; a `many` or
    // `children` relationship is the collection of the related objects.
    pub(crate) fn property_ty(&self, property: &MemberKindSpecificDetails, context: &str) -> Ty {
        use bindings::Cardinality::{Children, Many};
        match property {
            MemberKindSpecificDetails::Property {
                ty,
                cardinality: Some(Many | Children),
                ..
            } => relationship_object(ty.as_ref().map(|ty| ty.qualify(self, context).to_string())),
            MemberKindSpecificDetails::Property { ty: Some(ty), .. } => ty.qualify(self, context),
            _ => Ty::Any,
        }
    }

    // The class `name` stands for in the class `context`, or in a routine. Measured on IRIS
    // 2026.2: a class looks a name without a package up in its own package and its `Import`s,
    // inherited ones included, a routine in `User`, and neither anywhere else.
    pub(crate) fn qualify_class_name(&self, name: &str, context: Option<&str>) -> String {
        self.class_ty(name, context, |cls| self.class_exists(cls))
            .name
    }

    fn class_ty(
        &self,
        name: &str,
        context: Option<&str>,
        exists: impl FnMut(&str) -> bool,
    ) -> ClassTy {
        // Asked for only by a name without a package: finding the imports walks the ancestry.
        let scope = std::iter::once_with(|| match context {
            Some(context) => {
                let own = context
                    .rsplit_once('.')
                    .map(|(package, _)| package.to_string());
                let mut scope: Vec<String> = own.into_iter().collect();
                for import in self.imports(context) {
                    if !scope.contains(&import) {
                        scope.push(import);
                    }
                }
                scope
            }
            None => USER.map(String::from).to_vec(),
        });
        ClassTy::from_with_context(name.to_string(), scope.flatten(), exists)
    }

    // Qualifies the class name at `range`. IRIS refuses a name that more than one package in
    // scope has, where it compiles the reference (a `#dim` it does not); a class whose lookup
    // failed is not counted.
    pub(crate) fn check_class_name(
        &self,
        name: &str,
        context: Option<&str>,
        range: bindings::Range,
        compiled: bool,
    ) -> String {
        let mut classes = vec![];
        let cls = self.class_ty(name, context, |cls| {
            let class = self.resolve(cls);
            if let Some(Class::Workspace(..) | Class::Iris(_)) = class {
                classes.push(cls.to_string());
            }
            class.is_some()
        });
        if classes.len() > 1 {
            let name = name.to_string();
            let classes = classes.join(", ");
            let kind = match compiled {
                true => TypeErrorKind::AmbiguousClassName { name, classes },
                false => TypeErrorKind::AmbiguousDimClassName { name, classes },
            };
            self.add_soft_error(kind.into(), range);
        }
        cls.name
    }

    // The `Import`s of the context, then of the ancestors it inherits them from. Finding the
    // ancestors resolves the context's `Extends`, so while that is under way only its own apply.
    pub(crate) fn imports(&self, context: &str) -> Vec<String> {
        let classes: Vec<Option<Class>> =
            if self.qualifying.borrow_mut().insert(context.to_string()) {
                let classes = self.ancestry(context).map(|(_, class)| class).collect();
                self.qualifying.borrow_mut().remove(context);
                classes
            } else {
                vec![self.resolve(context)]
            };
        (classes.into_iter().flatten())
            .flat_map(|class| match &class {
                Class::Workspace(_, details) => details.imports.clone(),
                Class::Iris(info) => info.import.clone().unwrap_or_default(),
                Class::Unknown(_) => vec![],
            })
            .collect()
    }

    pub(crate) fn class_exists(&self, cls: &str) -> bool {
        self.resolve(cls).is_some()
    }

    pub(super) fn resolve(&self, cls: &str) -> Option<Class> {
        if let Some(uri) = self.resolve_uri(DocKind::Cls, cls) {
            return Some(match self.workspace.cls_details(&uri) {
                Ok(details) => Class::Workspace(uri, details),
                Err(_) => Class::Unknown(None),
            });
        }
        // Without IRIS there is no environment: a class outside the workspace doesn't exist,
        // and every reference to one is an error rather than something taken on trust.
        let iris = self.workspace.iris.as_ref()?;
        // Once per check run: IRIS's answer is large, and a chain is walked many times over.
        if let Some(known) = self.iris_classes.borrow().get(cls) {
            return known.clone().map(Class::Iris);
        }
        match iris.get_cls(cls) {
            Ok(info) => {
                let info = info.map(|info| Arc::new(crate::mask::corrected(cls, info)));
                self.iris_classes
                    .borrow_mut()
                    .insert(cls.to_string(), info.clone());
                info.map(Class::Iris)
            }
            Err(reason) => Some(Class::Unknown(Some(reason))),
        }
    }

    // `cls` and its ancestors, nearest first in IRIS's precedence order and each once, resolved
    // as they come so a search stops as soon as it can.
    pub(super) fn ancestry(&self, cls: &str) -> impl Iterator<Item = (String, Option<Class>)> + '_ {
        self.ancestry_up_to(cls, |_| false)
    }

    // The same, but not going up from a class that is `top`.
    pub(super) fn ancestry_up_to<'s>(
        &'s self,
        cls: &str,
        top: impl Fn(&Option<Class>) -> bool + 's,
    ) -> impl Iterator<Item = (String, Option<Class>)> + 's {
        let mut seen = HashSet::new();
        let mut pending = vec![cls.to_string()];
        std::iter::from_fn(move || {
            loop {
                let cls = pending.pop()?;
                if !seen.insert(cls.clone()) {
                    continue;
                }
                let resolved = self.resolve(&cls);
                // The direct superclasses in precedence order, as far as `resolved` tells.
                let supers = match &resolved {
                    Some(Class::Workspace(_, details)) => {
                        let mut supers: Vec<String> = (details.extends.iter())
                            .map(|sup| self.qualify_class_name(&sup.it, Some(&cls)))
                            .collect();
                        if details.keywords.inheritance == Some(bindings::Inheritance::Right) {
                            supers.reverse();
                        }
                        supers
                    }
                    Some(Class::Iris(info)) => {
                        let mut supers = info.extends.clone();
                        if info.inheritance == Some(bindings::Inheritance::Right) {
                            supers.reverse();
                        }
                        supers.extend(info.storage.clone());
                        (supers.into_iter())
                            .map(|sup| ClassTy::from(sup).name)
                            .collect()
                    }
                    Some(Class::Unknown(_)) | None => vec![],
                };
                if !top(&resolved) {
                    pending.extend(supers.into_iter().rev());
                }
                return Some((cls, resolved));
            }
        })
    }

    pub fn can_assign_to(&self, source: &Ty, target: &Ty) -> bool {
        match (source, target) {
            // A class parameter no class bound is as unknown as `Any`.
            (_, Ty::Any | Ty::Param(_)) | (Ty::Any | Ty::Param(_) | Ty::EmptyStr, _) => true,
            // Anything coerces to a datatype via IRIS's implicit conversion.
            (_, Ty::OREF(ClsOrIns::Ins(target)))
                if self.is_datatype(&target.name).unwrap_or(true) =>
            {
                true
            }
            (Ty::OREF(ClsOrIns::Ins(source)), Ty::OREF(ClsOrIns::Ins(target))) => {
                self.is_subclass(source, target)
            }
            _ => false,
        }
    }

    // Whether `cls` is `[ Abstract ]`, so that a value of the type is some subclass's.
    pub(crate) fn is_abstract(&self, cls: &str) -> bool {
        match self.resolve(cls) {
            Some(Class::Workspace(_, details)) => details.keywords.abstract_,
            Some(Class::Iris(info)) => info.abstract_,
            Some(Class::Unknown(_)) | None => false,
        }
    }

    pub(crate) fn is_final(&self, cls: &str) -> bool {
        match self.resolve(cls) {
            Some(Class::Workspace(_, details)) => details.keywords.final_,
            Some(Class::Iris(info)) => info.final_,
            Some(Class::Unknown(_)) | None => false,
        }
    }

    // The class type IRIS compiles `cls` with, `Some(None)` for none: its own `ClassType`, else
    // its leftmost superclass's, whatever `Inheritance` says (IRIS 2026.2). `None` when a class
    // nobody can see decides.
    pub(crate) fn is_persistent(&self, cls: &str) -> bool {
        self.class_type(cls) == Some(Some(bindings::ClassType::Persistent))
    }

    pub(crate) fn class_type(&self, cls: &str) -> Option<Option<bindings::ClassType>> {
        use bindings::ClassType::*;
        let (mut name, mut seen) = (cls.to_string(), HashSet::new());
        while seen.insert(name.clone()) {
            match self.resolve(&name) {
                Some(Class::Workspace(_, details)) => {
                    if let Some(own) = details.keywords.class_type {
                        return Some(own);
                    }
                    let Some(leftmost) = details.extends.first() else {
                        return Some(None);
                    };
                    name = self.qualify_class_name(&leftmost.it, Some(&name));
                }
                Some(Class::Iris(info)) => return Some(info.class_type),
                Some(Class::Unknown(_)) | None => {
                    return match name.as_str() {
                        "%Library.Persistent" => Some(Some(Persistent)),
                        "%Library.SerialObject" => Some(Some(Serial)),
                        "%Library.DataType" => Some(Some(Datatype)),
                        "%Library.RegisteredObject" => Some(None),
                        _ => None,
                    };
                }
            }
        }
        // A cycle of superclasses.
        Some(None)
    }

    // Whose parameters (`CAPTION`, ...) a property of type `ty` takes besides the type's own. A
    // serial type takes `%Compiler.Type.Object`'s (`CLASSNAME`, `STORAGEDEFAULT`; measured on
    // 2026.2), not `%Compiler.Type.Embedded`'s, which declares none.
    pub(crate) fn property_class(&self, ty: &str) -> Option<&'static str> {
        use bindings::ClassType::*;
        Some(match self.class_type(ty)? {
            Some(Datatype) => "%Compiler.Type.Literal",
            Some(Persistent | Serial) => "%Compiler.Type.Object",
            Some(Stream) => "%Compiler.Type.Stream",
            _ => "%Compiler.Type.RegisteredObject",
        })
    }

    // Every value of a datatype, when it has few: a declaration is taken as a promise, so a
    // `VALUELIST` lists them and a `%Boolean` is 0 or 1.
    pub(crate) fn domain(&self, ty: &Ty) -> Option<Vec<Const>> {
        let Ty::OREF(ClsOrIns::Ins(cls)) = ty else {
            return None;
        };
        if let Some(values) = cls.value_list() {
            return Some(values.into_iter().map(Const::String).collect());
        }
        self.ancestry(&cls.name)
            .any(|(cls, _)| cls == "%Library.Boolean")
            .then(|| vec![Const::from(0), Const::from(1)])
    }

    // `None` means we can't tell (class outside the workspace with no IRIS connection).
    pub(crate) fn is_datatype(&self, cls: &str) -> Option<bool> {
        (self.class_type(cls)).map(|class_type| class_type == Some(bindings::ClassType::Datatype))
    }

    // The class `cls` as named at `range`: a reference to it, and a report when it is deprecated.
    pub(super) fn named_class(&self, cls: &str, range: bindings::Range) -> Option<Class> {
        let class = self.resolve(cls)?;
        if let Some(location) = location_of(&class) {
            self.reference(range, location);
        }
        let deprecated = match &class {
            Class::Workspace(_, details) => details.keywords.deprecated,
            Class::Iris(info) => info.deprecated,
            Class::Unknown(_) => false,
        };
        if deprecated {
            let what = format!("Class '{cls}'");
            self.add_soft_error(TypeErrorKind::Deprecated { what }.into(), range);
        }
        Some(class)
    }

    // A class name written in a declaration: a reference to the class, or a report that there is
    // no such class. Returns whether the class is known.
    pub(crate) fn check_declared_class(&self, cls: &str, range: bindings::Range) -> bool {
        let has_iris = self.workspace.iris.is_some();
        let diagnostic = match self.named_class(cls, range) {
            Some(Class::Workspace(..) | Class::Iris(_)) => return true,
            Some(Class::Unknown(Some(reason))) => TypeErrorKind::IrisLookupFailed {
                lookup: IrisLookup {
                    kind: DocKind::Cls,
                    name: cls.to_string(),
                },
                reason,
            },
            // Its file is in the workspace; the parse error is reported there.
            Some(Class::Unknown(None)) => return false,
            None if !has_iris => TypeErrorKind::CannotFindClass {
                cls: cls.to_string(),
            },
            None => TypeErrorKind::UnconfirmedClass {
                cls: cls.to_string(),
            },
        };
        self.add_soft_diagnostic(diagnostic.at(range).into());
        false
    }

    pub(crate) fn resolve_class_includes(
        &self,
        names: &[String],
    ) -> (MacroDefinitions, Vec<crate::macro_expand::FailedInclude>) {
        let (definitions, failed, include_names) = self.workspace.resolve_class_includes(names);
        self.touch_includes(include_names);
        (definitions, failed)
    }

    pub(crate) fn implicit_class_definitions(&self) -> MacroDefinitions {
        let (definitions, include_names) = self.workspace.implicit_class_definitions();
        self.touch_includes(include_names);
        definitions
    }

    pub(crate) fn touch_includes(&self, include_names: HashSet<String>) {
        self.touched
            .borrow_mut()
            .extend(include_names.into_iter().map(|name| (DocKind::Inc, name)));
    }

    // A workspace-wide routine's label -> signature map, for a cross-routine label call
    // (`Do Foo^OtherRoutine()`) -- same "resolve by name" shape as a
    // cross-class method call. Falls back to `IrisContext::get_rtn` when `name` isn't
    // open in the workspace. `Ok(None)` when the routine can't be parsed (a grammar gap), so its
    // labels are simply unknown; `Err` says why its labels are out of reach.
    pub(crate) fn resolve_rtn_labels(
        &self,
        name: &str,
        own: &str,
    ) -> Result<Option<Labels>, QuasiTypeError> {
        if let Some(uri) = self.resolve_uri(DocKind::Rtn, name) {
            let rtn = self.workspace.rtn_details(&uri).ok();
            return Ok(rtn.map(|rtn| labels_of(&rtn, Some(&uri), uri == own)));
        }
        let Some(iris) = self.workspace.iris.as_ref() else {
            return Err(TypeErrorKind::CannotFindRoutine {
                routine: name.into(),
            }
            .into());
        };
        let info = iris
            .get_rtn(name)
            .map_err(|reason| {
                QuasiTypeError::from(TypeErrorKind::IrisLookupFailed {
                    lookup: IrisLookup {
                        kind: DocKind::Rtn,
                        name: name.into(),
                    },
                    reason,
                })
            })?
            .ok_or_else(|| {
                QuasiTypeError::from(TypeErrorKind::RoutineNotOnIris {
                    routine: name.into(),
                })
            })?;
        let labels = info.labels.ok_or_else(|| {
            QuasiTypeError::from(TypeErrorKind::RoutineWithoutSource {
                routine: name.into(),
            })
        })?;
        let labels = labels.into_iter().map(|label| {
            let proc = label
                .signature
                .map(|signature| Arc::new(TyProcedure::from_label(signature, info.uri.clone())));
            (
                label.name,
                proc.map_or(TyProcedureOrAny::Any, TyProcedureOrAny::Procedure),
            )
        });
        Ok(Some(labels.collect()))
    }

    // An incompatibility of a value assigned to or passed as `name`, or returned (none), is
    // reported softly, so that checking goes on.
    pub(crate) fn check_value(
        &self,
        source: &PowerTy,
        target: &Ty,
        range: bindings::Range,
        name: Option<String>,
    ) {
        self.check_pattern(source, target, range, name.as_deref());
        let source = source
            .to_maybe_ty(self)
            .maybe_defined()
            .cloned()
            .unwrap_or_default();
        if let Err(incompatible) = self.assert_compatible(source, target) {
            self.add_soft_error(incompatible.error(name), range);
        }
    }

    // A constant held to the PATTERN of the type it is assigned to or passed as `name`, or
    // returned as: a warning, and checking goes on, since IRIS enforces a pattern late or never.
    pub(crate) fn check_pattern(
        &self,
        source: &PowerTy,
        target: &Ty,
        range: bindings::Range,
        name: Option<&str>,
    ) {
        if let (Some(value), Some(pattern)) = (source.as_const(), target.pattern())
            && crate::check::pattern::matches(&pattern, &value.as_string()) == Some(false)
        {
            let what = match name {
                Some(name) => format!("'{name}', declared as {target}"),
                None => target.to_string(),
            };
            let err = TypeErrorKind::PatternMismatch {
                value: value.to_string(),
                what,
            }
            .into();
            self.add_soft_error(err, range);
        }
    }

    pub(crate) fn assert_compatible(&self, source: Ty, target: &Ty) -> Result<(), Incompatible> {
        if self.can_assign_to(&source, target) {
            return Ok(());
        }
        // Narrowing an abstract class to a subclass: the value is some subclass's already.
        let downcast = match (&source, target) {
            (Ty::OREF(ClsOrIns::Ins(s)), Ty::OREF(ClsOrIns::Ins(t))) => {
                self.is_abstract(&s.name)
                    && self.is_class_or_subclass(target, &source) == Some(true)
                    && self.generics_fit(s, t)
            }
            _ => false,
        };
        Err(Incompatible {
            source,
            target: target.clone(),
            downcast,
        })
    }

    fn is_subclass(&self, source: &ClassTy, target: &ClassTy) -> bool {
        let merged = self.merge_class(Cow::Borrowed(source), Cow::Borrowed(target));
        (merged.name == target.name || self.may_extend(&source.name, &target.name))
            && self.generics_fit(source, target)
    }

    // An unseen class that `ancestor` extends is not below it: IRIS refuses a loop (ERROR #5316).
    fn may_extend(&self, cls: &str, ancestor: &str) -> bool {
        let above: HashSet<String> = self.ancestry(ancestor).map(|(cls, _)| cls).collect();
        self.ancestry(cls).any(|(cls, resolved)| {
            matches!(resolved, None | Some(Class::Unknown(_))) && !above.contains(&cls)
        })
    }

    // A generic class's own value binds no instance: %ListOfObjects has "%RegisteredObject".
    fn generics_fit(&self, source: &ClassTy, target: &ClassTy) -> bool {
        let bound = |ty: &ClassTy, param: &str| {
            let generic = |cls: &str| crate::mask::generic_default(cls, param).is_some();
            let (raw, _) = self.ancestry(&ty.name).find(|(cls, _)| generic(cls))?;
            let value = |cls: &str| self.parameter_value(cls, param);
            let own = || value(&ty.name).filter(|own| Some(own) != value(&raw).as_ref());
            ty.param(param).or_else(own).map(Ty::from)
        };
        (source.params.keys().chain(target.params.keys())).all(|param| {
            (bound(source, param).zip(bound(target, param)))
                .is_none_or(|(source, target)| self.can_assign_to(&source, &target))
        })
    }

    // Whether `has` names `declares`'s class or a subclass of it, type parameters aside: the test
    // IRIS applies to an override's formal argument and return class (ERROR #5478). `None` when
    // either is no class, or the answer lies past a class nobody can see.
    pub(crate) fn is_class_or_subclass(&self, has: &Ty, declares: &Ty) -> Option<bool> {
        match (has, declares) {
            (Ty::OREF(ClsOrIns::Ins(has)), Ty::OREF(ClsOrIns::Ins(declares))) => {
                let found = (self.ancestry(&has.name)).any(|(cls, _)| cls == declares.name);
                (found || !self.may_extend(&has.name, &declares.name)).then_some(found)
            }
            _ => None,
        }
    }

    pub fn merge_ty(&self, x: Ty, y: Ty) -> Ty {
        match (x, y) {
            (Ty::OREF(ClsOrIns::Ins(x)), Ty::OREF(ClsOrIns::Ins(y))) => {
                Ty::from(self.merge_class(Cow::Owned(x), Cow::Owned(y)))
            }
            (Ty::EmptyStr, ty) | (ty, Ty::EmptyStr) => ty,
            _ => Ty::Any,
        }
    }

    fn merge_class(&self, x: Cow<'_, ClassTy>, y: Cow<'_, ClassTy>) -> ClassTy {
        if x == y {
            return x.into_owned();
        }
        // Same class, different parameters: keep each one both sides agree on, and merge the
        // classes a class-valued one names.
        if x.name == y.name {
            let params = (x.params.iter())
                .filter_map(|(param, a)| {
                    let b = y.params.get(param)?;
                    if a == b {
                        return Some((param.clone(), a.clone()));
                    }
                    crate::mask::generic_default(&x.name, param)?;
                    let merged = self.merge_class(
                        Cow::Owned(ClassTy::from(unquoted(a))),
                        Cow::Owned(ClassTy::from(unquoted(b))),
                    );
                    Some((param.clone(), quoted(&merged.name)))
                })
                .collect();
            return ClassTy {
                name: x.name.clone(),
                params,
            };
        }
        // Nearest first. Not IRIS's exact MRO, but any shared ancestor is a sound upper bound.
        let y_ancestors: HashSet<String> = self.ancestry(&y.name).map(|(cls, _)| cls).collect();
        let x_ancestors: Vec<String> = self.ancestry(&x.name).map(|(cls, _)| cls).collect();
        // Depth-first, a later superclass comes after the ancestors it shares with an earlier one.
        if x_ancestors.contains(&y.name) {
            return ClassTy::from(y.name.clone());
        }
        let shared = x_ancestors.into_iter().find(|a| y_ancestors.contains(a));
        ClassTy::from(shared.unwrap_or_else(|| "%Any".to_string()))
    }

    pub fn new(workspace: &'a WorkspaceStruct) -> Self {
        Self {
            workspace,
            touched: RefCell::new(HashSet::new()),
            outputs: RefCell::default(),
            generated: RefCell::new(HashMap::new()),
            iris_classes: RefCell::new(HashMap::new()),
            quiet: Cell::new(false),
            deprecated: Cell::new(false),
            qualifying: RefCell::new(HashSet::new()),
            sql: RefCell::new(Default::default()),
        }
    }

    // The workspace's style rules, if a style was given.
    pub(crate) fn style(&self) -> Option<&crate::style::Styles> {
        self.workspace.style.as_ref()
    }

    pub(crate) fn touched_names(&self) -> HashSet<Name> {
        self.touched.borrow().clone()
    }

    // `build`'s result and the names it looked up, which are not this check's.
    pub(super) fn apart<T>(&self, build: impl FnOnce() -> T) -> (T, HashSet<Name>) {
        let outer = self.touched.take();
        (build(), self.touched.replace(outer))
    }

    pub(super) fn resolve_uri(&self, kind: DocKind, name: &str) -> Option<String> {
        self.touched.borrow_mut().insert((kind, name.to_string()));
        self.workspace.resolve_uri(kind, name)
    }

    fn record(&self, record: impl FnOnce(&mut Outputs)) {
        if !self.quiet.get() {
            record(&mut self.outputs.borrow_mut());
        }
    }

    pub fn reference(&self, source: bindings::Range, target: bindings::Location) {
        self.record(|outputs| outputs.references.push((source, target)));
    }

    pub fn add_soft_diagnostic(&self, diagnostic: bindings::Diagnostic) {
        self.record(|outputs| outputs.diagnostics.push(diagnostic));
    }

    pub(crate) fn add_soft_error(&self, err: QuasiTypeError, range: bindings::Range) {
        let err = err.into_error(|| range);
        if !(self.deprecated.get() && matches!(err.kind, TypeErrorKind::Deprecated { .. })) {
            self.add_soft_diagnostic(err.into());
        }
    }

    pub fn hint(&self, hint: InlayHint) {
        self.record(|outputs| outputs.hints.push(hint));
    }

    // A local variable's inferred type at `range`, for hover.
    pub fn hover_type(&self, range: bindings::Range, ty: String) {
        self.record(|outputs| outputs.hover_types.push((range, ty)));
    }

    // Runs `pass` for what it looks up or assigns: nothing it would record is kept.
    pub(crate) fn quietly<T>(&self, pass: impl FnOnce() -> T) -> T {
        let was_quiet = self.quiet.replace(true);
        let result = pass();
        self.quiet.set(was_quiet);
        result
    }

    pub(crate) fn is_quiet(&self) -> bool {
        self.quiet.get()
    }

    // Runs `probe` and drops the diagnostics it records; a reference it finds stays.
    pub(crate) fn without_diagnostics<T>(&self, probe: impl FnOnce() -> T) -> T {
        let mark = self.mark()[0];
        let result = probe();
        self.outputs.borrow_mut().diagnostics.truncate(mark);
        result
    }

    // Where the records to come begin: diagnostics, references, hints, hover types.
    pub(crate) fn mark(&self) -> [usize; 4] {
        let all = self.outputs.borrow();
        let (diagnostics, references) = (all.diagnostics.len(), all.references.len());
        let (hints, hover_types) = (all.hints.len(), all.hover_types.len());
        [diagnostics, references, hints, hover_types]
    }

    pub(crate) fn outputs(&self) -> Outputs {
        self.outputs.take()
    }

    // Everything recorded since `mark`, taken out.
    pub(crate) fn outputs_since(&self, mark: [usize; 4]) -> Outputs {
        let mut all = self.outputs.borrow_mut();
        Outputs {
            diagnostics: all.diagnostics.split_off(mark[0]),
            references: all.references.split_off(mark[1]),
            hints: all.hints.split_off(mark[2]),
            hover_types: all.hover_types.split_off(mark[3]),
        }
    }

    pub(crate) fn add_outputs(&self, mut outputs: Outputs) {
        let mut all = self.outputs.borrow_mut();
        all.diagnostics.append(&mut outputs.diagnostics);
        all.references.append(&mut outputs.references);
        all.hints.append(&mut outputs.hints);
        all.hover_types.append(&mut outputs.hover_types);
    }

    pub fn merge_power_ty(&self, this: PowerTy, that: PowerTy) -> PowerTy {
        if this == that {
            this
        } else {
            self.merge_maybe_ty(this.to_maybe_ty(self), that.to_maybe_ty(self))
                .into()
        }
    }

    pub fn merge_maybe_ty(&self, lhs: MaybeTy, rhs: MaybeTy) -> MaybeTy {
        match (lhs, rhs) {
            (MaybeTy::Undefined, MaybeTy::Plain(ty)) | (MaybeTy::Plain(ty), MaybeTy::Undefined) => {
                MaybeTy::Maybe(ty)
            }
            (MaybeTy::Undefined, ty) | (ty, MaybeTy::Undefined) => ty,
            (MaybeTy::Plain(x), MaybeTy::Plain(y)) => MaybeTy::Plain(self.merge_ty(x, y)),
            (MaybeTy::Maybe(x) | MaybeTy::Plain(x), MaybeTy::Maybe(y) | MaybeTy::Plain(y)) => {
                MaybeTy::Maybe(self.merge_ty(x, y))
            }
        }
    }
}

pub(crate) struct Incompatible {
    source: Ty,
    target: Ty,
    // The source is abstract and the target one of its subclasses: a warning, not an error.
    downcast: bool,
}

impl Incompatible {
    fn error(self, name: Option<String>) -> QuasiTypeError {
        let Incompatible {
            source,
            target,
            downcast,
        } = self;
        match (name, downcast) {
            (Some(name), true) => TypeErrorKind::DowncastFromAbstract {
                name,
                source,
                target,
            },
            (Some(name), false) => TypeErrorKind::AssignIncompatible {
                name,
                source,
                target,
            },
            (None, true) => TypeErrorKind::TypeDowncast { source, target },
            (None, false) => TypeErrorKind::TypeIncompatible { source, target },
        }
        .into()
    }
}

// What a check records as it walks, in the coordinates of the text it walks.
#[derive(Clone, Default)]
pub(crate) struct Outputs {
    pub diagnostics: Vec<bindings::Diagnostic>,
    pub references: Vec<(bindings::Range, bindings::Location)>,
    pub hints: Vec<InlayHint>,
    pub hover_types: Vec<(bindings::Range, String)>,
}

impl Outputs {
    // These records of the text `map` expanded, in its source moved by `shift`, each diagnostic
    // as `diagnostic` places it. A reference or a hover type stays where the source holds its
    // whole range, a hint strictly inside source text: one at an expansion's edge would sit
    // beside the macro's text. A target under `local` is in that text too and goes to `uri`.
    pub(crate) fn relocate(
        self,
        map: &SourceMap,
        shift: impl Fn(bindings::Position) -> bindings::Position,
        (local, uri): (&str, &str),
        diagnostic: impl Fn(bindings::Diagnostic) -> Option<bindings::Diagnostic>,
    ) -> Self {
        let in_source = |range| Some(map.map_in_source(range)?.map(&shift));
        let reference = |(source, mut target): (_, bindings::Location)| {
            let source = in_source(source)?;
            if target.uri == local {
                target = bindings::Location::new(uri.to_string(), in_source(target.range)?);
            }
            Some((source, target))
        };
        let hint = |hint: InlayHint| match map.map_position(hint.position)? {
            (position, Fidelity::Exact) => Some(InlayHint {
                position: shift(position),
                ..hint
            }),
            _ => None,
        };
        let hover_type = |(range, ty): (_, String)| Some((in_source(range)?, ty));
        Outputs {
            diagnostics: (self.diagnostics.into_iter().filter_map(diagnostic)).collect(),
            references: self.references.into_iter().filter_map(reference).collect(),
            hints: self.hints.into_iter().filter_map(hint).collect(),
            hover_types: (self.hover_types.into_iter().filter_map(hover_type)).collect(),
        }
    }
}

pub struct WorkspaceEnv<'a> {
    pub(super) workspace: &'a WorkspaceStruct,
    // Every name this check looked up, found or not -- see `WorkspaceStruct::record_deps`.
    touched: RefCell<HashSet<Name>>,
    outputs: RefCell<Outputs>,
    generated: RefCell<HashMap<String, Rc<HashMap<String, Generated>>>>,
    // IRIS's description of each class asked about, or `None` for one it hasn't got.
    iris_classes: RefCell<HashMap<String, Option<Arc<bindings::ClassInfo>>>>,
    // Set during a quiet pass (see `quietly`).
    quiet: Cell<bool>,
    // Set while a deprecated class or member is checked: a reference there to what is deprecated
    // is no report.
    pub(super) deprecated: Cell<bool>,
    // The classes whose `Extends` are being resolved, whose ancestors `qualify_class_name` can't
    // consult yet.
    qualifying: RefCell<HashSet<String>>,
    // What embedded SQL's names resolved to so far (see `sql::resolve`).
    pub(super) sql: RefCell<crate::check::sql::resolve::SqlState>,
}

pub struct ClassDocument {
    pub class: ClassTy,
    pub macro_definitions: MacroDefinitions,
    pub body_macros: RefCell<crate::macro_expand::BodyMacros>,
    // The labels its include files define, which every method body may call.
    pub include_labels: Rc<ScopedLabels>,
}

impl ClassDocument {
    pub fn new(
        class: ClassTy,
        macro_definitions: MacroDefinitions,
        include_labels: Labels,
    ) -> Self {
        let include_labels = Rc::new(
            (include_labels.into_iter())
                .filter_map(|(name, proc)| match proc {
                    TyProcedureOrAny::Procedure(proc) => Some((
                        name,
                        LabelEntry {
                            proc,
                            outside_block: false,
                            next: None,
                            nested: false,
                            output: OnceCell::new(),
                        },
                    )),
                    TyProcedureOrAny::Any => None,
                })
                .collect(),
        );
        Self {
            include_labels,
            class,
            macro_definitions,
            body_macros: Default::default(),
        }
    }
}

pub struct DocumentEnv<'a> {
    pub base: &'a WorkspaceEnv<'a>,
    olc: &'a OLC,
    uri: &'a str,
    // The document's comments, as spans of its own text, and what continues on a next line, in
    // `olc`'s coordinates: where an `@ascot:` line stands and how far it reaches.
    pub comments: RefCell<Vec<std::ops::Range<usize>>>,
    pub continued: RefCell<Vec<bindings::Range>>,
    // Where a comment line of its own can stand, in `olc`'s coordinates.
    pub places: RefCell<Vec<(bindings::Range, Place)>>,
    // What the shape pass found in the method bodies checked so far.
    pub findings: RefCell<Vec<crate::format::Finding>>,
    // The commands the method body checked last writes, under a style that counts them.
    pub commands: Cell<usize>,
    // Whether the method being checked keeps its line count whatever it is.
    pub pinned: Cell<bool>,
    // From this offset to the end of its source line the type check holds nothing to the style.
    // Measured: a macro pastes its argument's spelling into a string (`#define Show(%e) "%e="_%e`),
    // and one IRIS computes can quote the rest of its line, past the `}` of a block on that line.
    unstyled: Cell<usize>,
    // How the text `olc` indexes was expanded from the document, when it was.
    source_map: Option<&'a SourceMap>,
}

impl<'a> DocumentEnv<'a> {
    pub fn new(base: &'a WorkspaceEnv, olc: &'a OLC, uri: &'a str) -> Self {
        Self {
            base,
            olc,
            uri,
            comments: RefCell::new(vec![]),
            continued: RefCell::new(vec![]),
            places: RefCell::new(vec![]),
            findings: RefCell::new(vec![]),
            commands: Cell::new(0),
            pinned: Cell::new(false),
            unstyled: Cell::new(usize::MAX),
            source_map: None,
        }
    }

    pub fn with_source_map(mut self, source_map: &'a SourceMap) -> Self {
        self.comments = RefCell::new(source_map.comments.clone());
        self.source_map = Some(source_map);
        self
    }

    pub fn olc(&self) -> &'a OLC {
        self.olc
    }

    pub fn uri(&self) -> &str {
        self.uri
    }

    pub fn for_routine<'b>(
        &'b self,
        labels: ScopedLabels,
        macro_definitions: &'b Definitions<'b>,
    ) -> CodeEnv<'b> {
        CodeEnv {
            base: self,
            is_instance: false,
            offset: 0,
            this: None,
            labels: Rc::new(labels),
            method_name: None,
            macro_definitions: Some(macro_definitions),
            procedure_block: false,
            trap_joins: Default::default(),
            label_writes: Default::default(),
            in_try: false,
        }
    }

    pub fn for_member(
        &self,
        offset: usize,
        cls: &'a ClassDocument,
        is_instance: bool,
        method_name: &'a str,
        macro_definitions: &'a Definitions<'a>,
        procedure_block: bool,
    ) -> CodeEnv<'_> {
        CodeEnv {
            base: self,
            is_instance,
            offset,
            this: Some(&cls.class),
            labels: cls.include_labels.clone(),
            method_name: Some(method_name),
            procedure_block,
            trap_joins: Default::default(),
            label_writes: Default::default(),
            in_try: false,
            macro_definitions: Some(macro_definitions),
        }
    }
}

/// label -> signature, for the subroutines/procedures declared in a routine. Plain data: built
/// once per routine and memoized on the workspace (which the MCP server needs to be `Send`), for
/// resolving `label^routine` calls into it.
// A routine's labels: a signature where one is known, else Any for a label known by name only.
pub type Labels = HashMap<String, TyProcedureOrAny>;

/// The labels in scope while checking one body: the signatures plus per-entry state that exists
/// only during checking (`LabelEntry::output` is a live `Rc` cell, so this map isn't `Send`).
pub type ScopedLabels = HashMap<String, LabelEntry>;

#[derive(Clone)]
pub struct LabelEntry {
    pub proc: Arc<TyProcedure>,
    // Inside a procedure block, the routine's own labels: a bare `Goto` to one fails to compile
    // (IRIS: <NOLINE>), though `Do`/`$$` may call them.
    pub outside_block: bool,
    // The label after this one, which it runs into when it falls off its end. `None` for the
    // last, or when a procedure block follows.
    pub next: Option<String>,
    // A label inside a method or procedure body, as opposed to one of the routine's own.
    pub nested: bool,
    // What its returns are held to: the body's when a `Goto` in the body reaches it, the label
    // before it's when that one falls through, else its own when checked. A nested label only
    // `Do`ne, or reached by an error trap, returns for its caller, so nothing is assumed of it.
    pub output: OnceCell<OutputCell>,
}

// `labels` in source order, each flagged when it's a procedure block.
pub(crate) fn scoped_labels(uri: &str, labels: &[(&RoutineElementDetails, bool)]) -> ScopedLabels {
    labels
        .iter()
        .enumerate()
        .map(|(i, (details, _))| {
            let next = labels
                .get(i + 1)
                .filter(|(_, is_procedure)| !is_procedure)
                .map(|(next, _)| next.name.it.clone());
            let entry = LabelEntry {
                proc: Arc::new(details.to_ty_procedure(Some(uri))),
                outside_block: false,
                nested: false,
                next,
                output: OnceCell::new(),
            };
            (details.name.it.clone(), entry)
        })
        .collect()
}

/// Builds `rtn`'s label map, each declared in the routine's own lines, for whoever is not
/// checking it: `WorkspaceEnv::resolve_rtn_labels` (another routine's `label^routine`),
/// `include_labels` and `routine_info`; the routine's own check (`own`) relocates them itself.
pub(crate) fn labels_of(rtn: &crate::RtnDetails, uri: Option<&str>, own: bool) -> Labels {
    rtn.routine
        .subroutines
        .iter()
        .flat_map(|subs| subs.items.iter())
        .filter_map(|elem| crate::details::routine_element_kind(&rtn.map.expanded_olc, elem))
        .map(|details| {
            let mut proc = details.to_ty_procedure(uri);
            let args = (proc.normal_args.iter_mut().map(|arg| &mut arg.declared_at))
                .chain(proc.variadic_arg.iter_mut().map(|arg| &mut arg.declared_at));
            for at in args.chain([&mut proc.declared_at]).filter(|_| !own) {
                *at = at.and_then(|range| rtn.map.map_in_source(range));
            }
            (
                details.name.it.clone(),
                TyProcedureOrAny::Procedure(Arc::new(proc)),
            )
        })
        .collect()
}

#[derive(Clone)]
pub struct CodeEnv<'a> {
    this: Option<&'a ClassTy>,
    base: &'a DocumentEnv<'a>,
    is_instance: bool,
    offset: usize,
    labels: Rc<ScopedLabels>,
    // The enclosing method's name, when known — `##super(...)` calls the superclass's version
    // of this same method, so resolving it needs to know which method that is.
    method_name: Option<&'a str>,
    // The enclosing class's own resolved `Include`s, for suggesting a similarly named macro on
    // an undefined-macro error -- `None` outside a class method (e.g. a routine).
    macro_definitions: Option<&'a Definitions<'a>>,
    // A procedure block (a method body, `label() {...}`), where IRIS refuses the legacy forms
    // `TypeErrorKind::NotAllowedIn` reports.
    procedure_block: bool,
    // Error handlers armed by the bodies checked so far, each with the join of the states it can
    // be entered from (see `Flow::arm_trap`), until its label's own check takes it.
    trap_joins: RefCell<HashMap<String, Join>>,
    // What each nested label of this body assigns (see `check_block_body`), shared with the envs
    // derived for the body's blocks.
    label_writes: Rc<RefCell<HashMap<String, HashSet<String>>>>,
    // Inside a `Try` block, where IRIS refuses to set a trap and a `Throw` goes to the `Catch`.
    in_try: bool,
}

impl<'a> CodeEnv<'a> {
    pub(crate) fn uri(&self) -> &str {
        self.base.uri()
    }

    pub(crate) fn soft_diagnostic(&self, err: TypeError) {
        self.add_soft_diagnostic(err.into())
    }

    /// Whether a collection's element class is a datatype; `None` while it is unresolved.
    pub(crate) fn collection_datatype(&self, element: &Ty) -> Option<bool> {
        match element {
            Ty::OREF(ClsOrIns::Ins(cty)) => self.is_datatype(&self.qualify_class_name(&cty.name)),
            _ => None,
        }
    }

    /// A property's value as an expression has it: a collection's is the class it runs as, with
    /// its element for ELEMENTTYPE.
    pub(crate) fn value_ty(&self, property: &PropertyTy) -> Ty {
        match property {
            PropertyTy::Value(ty)
            | PropertyTy::Multidimensional(ty)
            | PropertyTy::Dispatched(ty) => ty.clone(),
            PropertyTy::Collection { kind, element } => {
                let mut ty = kind.class(self.collection_datatype(element));
                if let (Ty::OREF(ClsOrIns::Ins(cls)), Ty::OREF(element)) = (&mut ty, element) {
                    (cls.params).insert("ELEMENTTYPE".to_string(), quoted(element.name()));
                }
                ty
            }
        }
    }

    pub(crate) fn qualify_class_name(&self, name: &str) -> String {
        self.base
            .base
            .qualify_class_name(name, self.this.map(|this| this.name.as_str()))
    }

    // The class a string names at `range` (`$ClassMethod("Thing", ...)`), as a reference to it;
    // none is no report, since a string says the class may be absent. Measured on IRIS 2026.2:
    // the class is looked up at run time, in `User` alone for a name without a package.
    pub(crate) fn class_in_string(&self, name: String, range: bindings::Range) -> Option<ClassTy> {
        let cls = ClassTy::from_with_context(name, USER, |_| true);
        self.named_class(&cls.name, range).map(|_| cls)
    }

    pub(crate) fn check_class_name(
        &self,
        name: &str,
        range: bindings::Range,
        compiled: bool,
    ) -> String {
        let this = self.this.map(|this| this.name.as_str());
        (self.base.base).check_class_name(name, this, range, compiled)
    }

    // The labels of a brace-delimited body on top of the enclosing ones; a nested label shadows
    // a same-named outer one.
    pub(crate) fn with_nested_labels(
        &self,
        nested: ScopedLabels,
        is_procedure: bool,
    ) -> CodeEnv<'a> {
        let mut labels: ScopedLabels = (self.labels.iter())
            .map(|(name, label)| {
                let label = LabelEntry {
                    outside_block: is_procedure || label.outside_block,
                    ..label.clone()
                };
                (name.clone(), label)
            })
            .collect();
        labels.extend(nested.into_iter().map(|(name, mut label)| {
            label.nested = true;
            (name, label)
        }));
        CodeEnv {
            labels: Rc::new(labels),
            procedure_block: is_procedure || self.procedure_block,
            trap_joins: Default::default(),
            ..self.clone()
        }
    }

    pub(crate) fn label_entry(&self, label: &str) -> Option<&LabelEntry> {
        self.labels.get(label)
    }

    pub(crate) fn goto_leaves_block(&self, label: &str) -> bool {
        self.label_entry(label)
            .is_some_and(|label| label.outside_block)
    }

    pub(crate) fn in_procedure_block(&self) -> bool {
        self.procedure_block
    }

    pub(crate) fn only_label(&self) -> bool {
        self.procedure_block && self.labels.values().filter(|label| label.nested).count() == 1
    }

    // The env of a routine procedure's body, or of a label's, before its own labels are known.
    pub(crate) fn with_procedure_block(&self, procedure_block: bool) -> CodeEnv<'a> {
        CodeEnv {
            procedure_block,
            ..self.clone()
        }
    }

    pub(crate) fn in_try(&self) -> bool {
        self.in_try
    }

    pub(crate) fn with_try(&self) -> CodeEnv<'a> {
        CodeEnv {
            in_try: true,
            ..self.clone()
        }
    }

    // The env of text re-parsed on its own, such as a macro argument, that sits `by` into this one.
    pub(crate) fn shifted(&self, by: usize) -> CodeEnv<'a> {
        CodeEnv {
            offset: self.offset + by,
            ..self.clone()
        }
    }

    pub(crate) fn record_label_writes(&self, label: &str, writes: HashSet<String>) {
        self.label_writes
            .borrow_mut()
            .entry(label.to_string())
            .or_default()
            .extend(writes);
    }

    pub(crate) fn label_writes(&self, label: &str) -> Vec<String> {
        let writes = self.label_writes.borrow();
        writes.get(label).into_iter().flatten().cloned().collect()
    }

    pub(crate) fn label_writes_total(&self) -> usize {
        self.label_writes.borrow().values().map(HashSet::len).sum()
    }

    pub(crate) fn deposit_traps(&self, joins: HashMap<String, Join>) {
        self.trap_joins.borrow_mut().extend(joins);
    }

    pub(crate) fn take_trap_join(&self, label: &str) -> Option<Join> {
        self.trap_joins.borrow_mut().remove(label)
    }

    pub(crate) fn macro_definition(
        &self,
        name: &str,
    ) -> Option<&crate::macro_expand::MacroDefinition> {
        self.macro_definitions?.get(name)
    }

    pub(crate) fn known_macro_names(&self) -> impl Iterator<Item = &str> {
        self.macro_definitions
            .into_iter()
            .flat_map(Definitions::names)
    }
}

impl<'a> CodeEnv<'a> {
    // `None` for text an include supplied; `Exact` when nothing was expanded.
    pub(crate) fn fidelity<T>(&self, node: &tygr::Ranged<T>) -> Option<Fidelity> {
        let Some(map) = self.base.source_map else {
            return Some(Fidelity::Exact);
        };
        let (_, fidelity) = map.map_range(node.start + self.offset..node.end + self.offset)?;
        Some(fidelity)
    }

    // The type check's style finding at `at`: `fix` in place of `spot` satisfies the rule. A
    // priming pass records nothing, as for hints.
    pub(crate) fn finding(&self, kind: TypeErrorKind, at: Span, spot: Span, fix: &str) {
        let shifted = |span: Span| span.start + self.offset..span.end + self.offset;
        let (at, from) = (shifted(at), self.base.unstyled.get());
        let line = |offset| match self.base.source_map {
            Some(map) => map.source_line(offset),
            None => Some(self.base.olc.position(offset).line),
        };
        if self.is_quiet() || from <= at.start && line(from) == line(at.start) {
            return;
        }
        let fix = Some(fix.to_string());
        let found = Finding::of(self.base.source_map, kind, at, shifted(spot), fix);
        self.base.findings.borrow_mut().extend(found);
    }

    // Leaves the text from `from` to the end of its source line unstyled; gives what held before.
    pub(crate) fn unstyle(&self, from: usize) -> usize {
        self.base.unstyled.replace(self.offset + from)
    }

    pub(crate) fn restyle(&self, was: usize) {
        self.base.unstyled.set(was)
    }

    pub(crate) fn expanded_before(&self, offset: usize) -> &str {
        (self.base.source_map).map_or("", |map| &map.expanded_text[..offset + self.offset])
    }

    // The style's shape findings of `body`, the method body this env is for, parsed once expanded.
    pub(crate) fn shape(&self, body: &crate::cos::ProcedureBody) {
        if let (Some(style), Some(map)) = (self.base.base.style(), self.base.source_map) {
            let block = self.procedure_block && !self.base.pinned.get();
            let found = crate::format::findings_body(body, block, map, self.offset, style);
            self.base.findings.borrow_mut().extend(found);
            if style.rules.require_description.is_some() {
                let commands = super::written_commands(self, either::Left(body));
                self.base.commands.set(commands);
            }
        }
    }

    // Where the text at `offset` of the body stands in the document: at its call for what a
    // macro expands to, nowhere for an include file's.
    pub(crate) fn source_start(&self, offset: usize) -> Option<usize> {
        let (Some(map), at) = (self.base.source_map, self.offset + offset) else {
            return Some(offset);
        };
        Some(map.map_range(at..at + 1)?.0.start)
    }
}

impl<'a> Deref for CodeEnv<'a> {
    type Target = WorkspaceEnv<'a>;

    fn deref(&self) -> &Self::Target {
        self.base.base
    }
}

impl<'a> CodeEnv<'a> {
    pub(crate) fn this(&self) -> Result<ClsOrIns, QuasiTypeError> {
        let this = self
            .this
            .ok_or(QuasiTypeError::from(TypeErrorKind::NotInClass))?
            .clone();
        Ok(if self.is_instance {
            ClsOrIns::Ins(this)
        } else {
            ClsOrIns::Cls(this)
        })
    }

    // `this`, or `None` under a warning outside a class: a routine may well run with `$this` set,
    // by a method that called it, so the caller falls back to `Any`.
    pub(crate) fn this_or_warn(&self, flow: &Flow<'_>) -> Option<ClsOrIns> {
        self.this()
            .map_err(|err| flow.add_soft_diagnostic(err))
            .ok()
    }

    pub(crate) fn this_ty(&self, flow: &Flow<'_>) -> Ty {
        self.this_or_warn(flow).map_or(Ty::Any, Ty::OREF)
    }

    // `##super(...)`'s target: the enclosing method's own name, resolved against `this`'s
    // superclasses instead of `this` itself.
    pub(crate) fn resolve_super_mstr(
        &self,
        range: bindings::Range,
    ) -> Result<TyProcedureOrAny, TypeError> {
        let this = self.this().map_err(|err| err.into_error(|| range))?;
        let mem = self
            .method_name
            .ok_or_else(|| TypeErrorKind::NotInClass.at(range))?
            .to_string();
        match self.find::<Methods>(&this, &mem, false, range) {
            Ok(Some(method)) => Ok(method.ty),
            Ok(None) => Err(TypeErrorKind::SuperWithoutMethod {
                method: mem,
                cls: this.name().to_string(),
            }
            .at(range)),
            Err(err) => Err(err.into_error(|| range)),
        }
    }

    pub(crate) fn resolve_label(
        &self,
        label: Option<String>,
        routine: Option<String>,
    ) -> Result<TyProcedureOrAny, QuasiTypeError> {
        match (routine, label) {
            // `label^routine`: resolved against that routine's own labels -- in the workspace,
            // or via IRIS (see `resolve_rtn_labels`).
            (Some(routine), Some(label)) => match self.resolve_rtn_labels(&routine, self.uri()) {
                // A routine IRIS has without source: the curated signatures still cover the
                // labels the system macros call.
                Err(
                    err @ QuasiTypeError::WithoutRange(
                        TypeErrorKind::RoutineWithoutSource { .. }
                        | TypeErrorKind::IrisLookupFailed { .. },
                        _,
                    ),
                ) => crate::mask::curated_label(&routine, &label)
                    .map(|signature| {
                        TyProcedureOrAny::Procedure(Arc::new(TyProcedure::from_label(
                            signature, None,
                        )))
                    })
                    .ok_or(err),
                labels => match labels? {
                    Some(labels) => labels.get(&label).cloned().ok_or_else(|| {
                        QuasiTypeError::from(TypeErrorKind::CannotFindLabel {
                            label,
                            routine: InRoutine(Some(routine)),
                        })
                    }),
                    None => Ok(TyProcedureOrAny::Any),
                },
            },
            (Some(routine), None) => self
                .resolve_rtn_labels(&routine, self.uri())
                .map(|_| TyProcedureOrAny::Any),
            // No explicit routine: the current one.
            (None, Some(label)) => match self.label_entry(&label) {
                Some(label) => Ok(TyProcedureOrAny::Procedure(label.proc.clone())),
                None => Err(TypeErrorKind::CannotFindLabel {
                    label,
                    routine: InRoutine(None),
                }
                .into()),
            },
            (None, None) => Ok(TyProcedureOrAny::Any),
        }
    }

    // `node`'s line breaks inside a command, each continued on the line where its gap ends.
    pub fn continued(&self, node: &impl tygr::Print) {
        let gaps = crate::cos::continuations(node).into_iter();
        let continued = gaps.map(|found| self.span(found.gap.start, found.gap.end));
        self.base.continued.borrow_mut().extend(continued);
    }

    // An SQL statement at `range` is one command over its lines, and what reads as a comment inside it is SQL text.
    pub fn sql(&self, range: bindings::Range) {
        self.base.continued.borrow_mut().push(range);
        let olc = self.base.olc;
        let expanded = olc.offset(range.start)..olc.offset(range.end);
        let source = (self.base.source_map).and_then(|map| Some(map.map_range(expanded)?.0));
        if let Some(source) = source {
            let outside = |c: &std::ops::Range<usize>| c.start < source.start || source.end < c.end;
            self.base.comments.borrow_mut().retain(outside);
        }
    }

    // A loop pass begun at `mark` is over, `last` when it ended well. Reports stay from the
    // `first` pass, which is an iteration, and from the last, which starts from every
    // iteration's state (the later one's at one place under one code), not from a pass between
    // them, whose state no iteration need have. Hints are the last pass's. A pass that another
    // follows does not say that a value is or may be undefined: a join keeps that, as it does
    // not keep a class. That a condition is always so, or a statement unreachable, stays only
    // if every pass since `start` said it in the same words and no error ended a pass.
    pub(crate) fn end_pass(&self, start: usize, mark: [usize; 4], first: bool, last: Option<bool>) {
        let is = |d: &bindings::Diagnostic, codes: &[&str]| codes.contains(&d.code.as_str());
        let mut outputs = self.outputs.borrow_mut();
        let mut reports = outputs.diagnostics.split_off(mark[0]);
        let mut earlier = outputs.diagnostics.split_off(start);
        let always = |d: &bindings::Diagnostic| is(d, &["A8456", "A1203"]);
        if last != Some(true) {
            outputs.hints.truncate(mark[2]);
            outputs.hover_types.truncate(mark[3]);
            let undefined = |d: &_| last.is_some() && is(d, &["A7095", "A6627", "A6826"]);
            reports.retain(|new| always(new) || first && !undefined(new));
        }
        let kept = |new: &bindings::Diagnostic| first || earlier.contains(new);
        reports.retain(|new| !always(new) || last.is_some() && kept(new));
        earlier.retain(|old| match always(old) {
            true => reports.contains(old),
            false => !(reports.iter()).any(|new| (new.range, &new.code) == (old.range, &old.code)),
        });
        let kept = earlier.into_iter().chain(reports);
        outputs.diagnostics.extend(kept);
    }
}

// A method body's offsets, shifted to where the body sits in its class.
impl<'a> Positions for CodeEnv<'a> {
    fn offset_to_line_character(&self, offset: usize) -> (usize, usize) {
        Positions::offset_to_line_character(self.base.olc, offset + self.offset)
    }

    fn line_character_to_offset(&self, line_character: (usize, usize)) -> usize {
        Positions::line_character_to_offset(self.base.olc, line_character) - self.offset
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_many_relationship_from_iris_binds_its_element_type() {
        let children = bindings::MemberInfo {
            doc: String::new(),
            name: "Children".to_string(),
            aliases: vec![],
            deprecated: false,
            final_: false,
            kind: MemberKind::Relationship(bindings::RelationshipInfo {
                t: Some("Ext.Child".to_string()),
                cardinality: Some(bindings::Cardinality::Many),
                sql_field_name: None,
            }),
            uri: None,
            origin: None,
        };
        let Some((PropertyTy::Value(Ty::OREF(ClsOrIns::Ins(cls))), _)) =
            Properties::<Read>::reported(children)
        else {
            panic!("not an instance")
        };
        assert_eq!(cls.name, "%Library.RelationshipObject");
        assert_eq!(cls.param("ELEMENTTYPE").as_deref(), Some("Ext.Child"));
    }
}
