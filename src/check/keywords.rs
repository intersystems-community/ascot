//! What the keyword list of a method or class query means. Checking a list is evaluating it:
//! each entry fixes a part of the meaning, and one that contradicts or adds nothing to what the
//! entries before it fixed is reported. The quoted sentences are the keyword's page in the Class
//! Definition Syntax and Keyword Reference (docs.intersystems.com).

use std::any::TypeId;
use std::collections::HashMap;

use tygr::{Grammar, Print};

use super::types::ProcedureBlock;
use crate::bindings::{Language, Range};
use crate::cos::{self, Flag, MemberKeyword, Valued};
use crate::details::{
    ClassDetails, MemberDetails, MemberKindSpecificDetails, WithRange, class_list_text, sql_name,
};

pub(crate) struct MethodKeywords {
    pub body: Body,
    pub is_private: bool,
}

impl MethodKeywords {
    // The names the method's procedure block makes public.
    pub(crate) fn public_list(&self) -> Vec<String> {
        match &self.body {
            Body::ObjectScript {
                block: Some(names), ..
            } => names.iter().map(|name| name.to_string()).collect(),
            _ => vec![],
        }
    }

    pub(crate) fn procedure(&self) -> Option<&Procedure> {
        match &self.body {
            Body::Abstract => None,
            Body::ObjectScript { procedure, .. } | Body::Foreign(_, procedure) => {
                procedure.as_ref()
            }
            Body::Sql(_, procedure) => Some(procedure),
        }
    }
}

pub(crate) enum Body {
    // No code and no projection.
    Abstract,
    ObjectScript {
        mode: Option<cos::CodeMode>,
        block: ProcedureBlock,
        procedure: Option<Procedure>,
    },
    // A stored procedure whatever `SqlProc` says (measured on IRIS 2026.2, on an instance method
    // too).
    Sql(Dialect, Procedure),
    Foreign(Foreign, Option<Procedure>),
}

pub(crate) enum Dialect {
    Tsql,
    Ispl,
}

pub(crate) enum Foreign {
    Python,
    Javascript,
    Mvbasic,
}

pub(crate) struct QueryKeywords {
    pub procedure: Option<Procedure>,
    pub view: Option<View>,
}

// A projected stored procedure, under `name` when it is not the default.
pub(crate) struct Procedure {
    pub name: Option<String>,
}

pub(crate) struct View {
    pub name: Option<String>,
}

// An entry as written, at its range.
type Entry = WithRange<String>;

pub(crate) struct Report {
    pub entry: Entry,
    pub finding: Finding,
}

pub(crate) enum Finding {
    // Why the entry changes nothing, and what makes it so when that is in the source.
    NoEffect(&'static str, Option<By>),
    Conflict(By),
}

// What already decided the part an entry speaks about.
pub(crate) enum By {
    // An earlier entry of the same keyword.
    Entry(Entry),
    // Another keyword's entry, and what it makes the member.
    Implied(Entry, &'static str),
    Context(&'static str),
}

// A part of the meaning: open, or fixed by the entry beside its value.
struct Slot<T>(Option<(T, Entry)>);

impl<T> Default for Slot<T> {
    fn default() -> Self {
        Self(None)
    }
}

impl<T: PartialEq> Slot<T> {
    // Fixes the slot when it is open, and reports the entry when it is not. Measured on IRIS
    // 2026.2: the first of a repeated keyword is the one in force.
    fn fix(&mut self, value: T, entry: Entry) -> Option<Report> {
        let Some((first, by)) = &self.0 else {
            self.0 = Some((value, entry));
            return None;
        };
        let by = By::Entry(by.clone());
        let finding = if *first == value {
            Finding::NoEffect("already given", Some(by))
        } else {
            Finding::Conflict(by)
        };
        Some(Report { entry, finding })
    }
}

impl<T> Slot<T> {
    fn value(&self) -> Option<&T> {
        self.0.as_ref().map(|(value, _)| value)
    }

    // The entry that fixed the slot, as what makes the member `makes`.
    fn implies(&self, makes: &'static str) -> Option<By> {
        let (_, entry) = self.0.as_ref()?;
        Some(By::Implied(entry.clone(), makes))
    }

    // `finding` about the entry that fixed the slot.
    fn report(&self, finding: Finding) -> Option<Report> {
        let (_, entry) = self.0.as_ref()?;
        Some(Report {
            entry: entry.clone(),
            finding,
        })
    }

    fn unused(&self, reason: &'static str, because: Option<By>) -> Option<Report> {
        self.report(Finding::NoEffect(reason, because))
    }
}

// A keyword the value has no part for, by the type of its name: whether an entry sets it, and to
// what, as written.
type Others = HashMap<TypeId, Slot<(bool, String)>>;

trait Other {
    fn fix(&self, entry: Entry, others: &mut Others) -> Option<Report>;
}

impl<Name: Grammar> Other for Flag<Name> {
    fn fix(&self, entry: Entry, others: &mut Others) -> Option<Report> {
        let slot = others.entry(TypeId::of::<Name>()).or_default();
        slot.fix((self.is_set(), String::new()), entry)
    }
}

impl<Name: Grammar, Value: Grammar> Other for Valued<Name, Value> {
    fn fix(&self, entry: Entry, others: &mut Others) -> Option<Report> {
        let slot = others.entry(TypeId::of::<Name>()).or_default();
        slot.fix((true, self.value.print()), entry)
    }
}

pub(crate) trait Keyword: Print {
    type State;
    type Value;

    // Fixes what the entry says in `state`, or reports the entry when that is fixed already.
    fn fix(&self, entry: Entry, state: &mut Self::State) -> Option<Report>;

    // The value of a state no entry is left to change, with a report for each entry of no use.
    fn close(state: Self::State, reports: &mut Vec<Report>) -> Self::Value;
}

// What the list `entries` means from `start`, with one report for each entry that restates,
// contradicts or adds nothing.
fn evaluate<K: Keyword>(
    mut start: K::State,
    entries: &[WithRange<K>],
    reports: &mut Vec<Report>,
) -> K::Value {
    for entry in entries {
        let written = WithRange::new(entry.it.print(), entry.range);
        reports.extend(entry.it.fix(written, &mut start));
    }
    K::close(start, reports)
}

struct Mode(cos::CodeMode);

impl PartialEq for Mode {
    fn eq(&self, other: &Self) -> bool {
        std::mem::discriminant(&self.0) == std::mem::discriminant(&other.0)
    }
}

#[derive(Default)]
pub(crate) struct MethodState {
    is_class_method: bool,
    class_language: Option<Language>,
    class_procedure_block: bool,
    language: Slot<Language>,
    abstract_: Slot<bool>,
    private: Slot<bool>,
    mode: Slot<Mode>,
    block: Slot<bool>,
    public_list: Slot<Vec<String>>,
    sql_proc: Slot<bool>,
    sql_name: Slot<Option<String>>,
    external_proc_name: Slot<String>,
    others: Others,
}

impl Keyword for cos::MethodKeyword {
    type State = MethodState;
    type Value = MethodKeywords;

    fn fix(&self, entry: Entry, state: &mut MethodState) -> Option<Report> {
        use cos::MethodKeyword::*;
        let others = &mut state.others;
        match self {
            Language(v) => state.language.fix((&v.value).into(), entry),
            Abstract(flag) => state.abstract_.fix(flag.is_set(), entry),
            Private(flag) => state.private.fix(flag.is_set(), entry),
            CodeMode(v) => state.mode.fix(Mode(v.value.clone()), entry),
            ProcedureBlock(v) => state.block.fix(v.value.is_set(), entry),
            PublicList(v) => state
                .public_list
                .fix(class_list_text(&v.value.print()), entry),
            SqlProc(flag) => state.sql_proc.fix(flag.is_set(), entry),
            SqlName(v) => state.sql_name.fix(sql_name(&v.value), entry),
            ExternalProcName(v) => state.external_proc_name.fix(v.value.print(), entry),
            Member(MemberKeyword::Deprecated(k)) => k.fix(entry, others),
            Member(MemberKeyword::Internal(k)) => k.fix(entry, others),
            ClientName(k) => k.fix(entry, others),
            Final(k) => k.fix(entry, others),
            ForceGenerate(k) => k.fix(entry, others),
            GenerateAfter(k) => k.fix(entry, others),
            NotInheritable(k) => k.fix(entry, others),
            PlaceAfter(k) => k.fix(entry, others),
            Requires(k) => k.fix(entry, others),
            ReturnResultsets(k) => k.fix(entry, others),
            ServerOnly(k) => k.fix(entry, others),
            SoapAction(k) => k.fix(entry, others),
            SoapBindingStyle(k) => k.fix(entry, others),
            SoapBodyUse(k) => k.fix(entry, others),
            SoapMessageName(k) => k.fix(entry, others),
            SoapNameSpace(k) => k.fix(entry, others),
            SoapRequestMessage(k) => k.fix(entry, others),
            SoapTypeNameSpace(k) => k.fix(entry, others),
            SqlRoutine(k) => k.fix(entry, others),
            WebMethod(k) => k.fix(entry, others),
            ZenMethod(k) => k.fix(entry, others),
        }
    }

    fn close(state: MethodState, reports: &mut Vec<Report>) -> MethodKeywords {
        let is_private = state.private.value() == Some(&true);
        let asked = state.sql_proc.value() == Some(&true);
        if asked && !state.is_class_method {
            // SqlProc: "Only class methods (not instance methods) can be called as SQL stored
            // procedures." IRIS 2026.2 refuses to compile the class (ERROR #5310), an abstract or
            // tsql method too.
            let instance = Finding::Conflict(By::Context("an instance method"));
            reports.extend(state.sql_proc.report(instance));
        }
        let body = if state.abstract_.value() == Some(&true) {
            // Abstract: "An abstract method has no implementation and has no executable code
            // generated for it." Measured on IRIS 2026.2: none is generated for a method
            // generator either, `[ Abstract, SqlProc ]` projects no stored procedure, and an
            // override takes no `ProcedureBlock` from it.
            let by = || state.abstract_.implies("the method abstract");
            let unprojected = "an abstract method is not projected";
            let no_code = "an abstract method has no code";
            let unused = [
                (state.sql_proc.unused(unprojected, by()))
                    .filter(|_| asked && state.is_class_method),
                state.sql_name.unused(unprojected, by()),
                state.external_proc_name.unused(unprojected, by()),
                state.mode.unused(no_code, by()),
                state.block.unused(no_code, by()),
                state.public_list.unused(no_code, by()),
            ];
            reports.extend(unused.into_iter().flatten());
            Body::Abstract
        } else {
            concrete(state, asked, reports)
        };
        MethodKeywords { body, is_private }
    }
}

// The body of a method that is not abstract, and for which `SqlProc` `asked`.
fn concrete(state: MethodState, asked: bool, reports: &mut Vec<Report>) -> Body {
    // Language: "If you omit this keyword, the language specified by the class-level Language
    // keyword is used."
    let language = (state.language.value().copied())
        .or(state.class_language)
        .unwrap_or(Language::Objectscript);
    if matches!(language, Language::Tsql | Language::Ispl) {
        // Measured on IRIS 2026.2: a tsql or ispl method is a stored procedure with or without
        // `SqlProc`, and with `Not SqlProc`.
        if state.sql_proc.value() == Some(&false) {
            let makes = "the method a stored procedure";
            let class = "the class's Language keyword, which makes the method a stored procedure";
            let by = state.language.implies(makes).unwrap_or(By::Context(class));
            reports.extend(state.sql_proc.report(Finding::Conflict(by)));
        }
    } else if !asked {
        // SqlName: "Applies only if this method is projected as an SQL stored procedure."
        let unnamed = "without SqlProc, IRIS projects no stored procedure to name";
        reports.extend(state.sql_name.unused(unnamed, None));
        // ExternalProcName: "Applies only if the method is projected as a stored procedure."
        reports.extend(state.external_proc_name.unused(unnamed, None));
    }
    if language != Language::Objectscript {
        let by = || state.language.implies("the method no ObjectScript");
        let foreign = "the method is not written in ObjectScript";
        reports.extend(state.public_list.unused(foreign, by()));
        // ProcedureBlock: "Applies only if the method is written in ObjectScript."
        reports.extend(state.block.unused(foreign, by()));
    }
    let named = || Procedure {
        name: state.sql_name.value().cloned().flatten(),
    };
    let procedure = (asked && state.is_class_method).then(named);
    match language {
        Language::Objectscript => {
            // ProcedureBlock: "If you omit this keyword, the value of the class-level
            // ProcedureBlock keyword is used."
            let is_block = (state.block.value().copied()).unwrap_or(state.class_procedure_block);
            if !is_block {
                // PublicList: "Applies only if the method is written in ObjectScript and is a
                // procedure block."
                let by = state.block.implies("the method no procedure block");
                let plain = "the method is not a procedure block";
                reports.extend(state.public_list.unused(plain, by));
            }
            let names = state.public_list.0.into_iter().flat_map(|(names, entry)| {
                let names = names.into_iter();
                names.map(move |name| WithRange::new(name, entry.range))
            });
            Body::ObjectScript {
                mode: state.mode.0.map(|(mode, _)| mode.0),
                block: is_block.then(|| names.collect()),
                procedure,
            }
        }
        Language::Tsql => Body::Sql(Dialect::Tsql, named()),
        Language::Ispl => Body::Sql(Dialect::Ispl, named()),
        Language::Python => Body::Foreign(Foreign::Python, procedure),
        Language::Javascript => Body::Foreign(Foreign::Javascript, procedure),
        Language::Mvbasic => Body::Foreign(Foreign::Mvbasic, procedure),
    }
}

#[derive(Default)]
pub(crate) struct QueryState {
    sql_proc: Slot<bool>,
    sql_name: Slot<Option<String>>,
    sql_view: Slot<bool>,
    sql_view_name: Slot<Option<String>>,
    others: Others,
}

impl Keyword for cos::QueryKeyword {
    type State = QueryState;
    type Value = QueryKeywords;

    fn fix(&self, entry: Entry, state: &mut QueryState) -> Option<Report> {
        use cos::QueryKeyword::*;
        let others = &mut state.others;
        match self {
            SqlProc(flag) => state.sql_proc.fix(flag.is_set(), entry),
            SqlName(v) => state.sql_name.fix(sql_name(&v.value), entry),
            SqlView(flag) => state.sql_view.fix(flag.is_set(), entry),
            SqlViewName(v) => state.sql_view_name.fix(sql_name(&v.value), entry),
            Member(MemberKeyword::Deprecated(k)) => k.fix(entry, others),
            Member(MemberKeyword::Internal(k)) => k.fix(entry, others),
            ClientName(k) => k.fix(entry, others),
            Final(k) => k.fix(entry, others),
            Private(k) => k.fix(entry, others),
            Requires(k) => k.fix(entry, others),
            SoapBindingStyle(k) => k.fix(entry, others),
            SoapBodyUse(k) => k.fix(entry, others),
            SoapNameSpace(k) => k.fix(entry, others),
            WebMethod(k) => k.fix(entry, others),
        }
    }

    fn close(state: QueryState, reports: &mut Vec<Report>) -> QueryKeywords {
        let procedure = (state.sql_proc.value() == Some(&true)).then(|| Procedure {
            name: state.sql_name.value().cloned().flatten(),
        });
        if procedure.is_none() {
            // SqlName: "Applies only if this query is projected as an SQL stored procedure."
            let unnamed = "without SqlProc, IRIS projects no stored procedure to name";
            reports.extend(state.sql_name.unused(unnamed, None));
        }
        let view = (state.sql_view.value() == Some(&true)).then(|| View {
            name: state.sql_view_name.value().cloned().flatten(),
        });
        if view.is_none() {
            // SqlViewName: "Applies only if this query is projected as an SQL view."
            let unnamed = "without SqlView, IRIS projects no view to name";
            reports.extend(state.sql_view_name.unused(unnamed, None));
        }
        QueryKeywords { procedure, view }
    }
}

// What the keyword list of each method and query of a class means, with the reports of them all.
#[derive(Default)]
pub(crate) struct ClassKeywords {
    methods: HashMap<Range, MethodKeywords>,
    queries: HashMap<Range, QueryKeywords>,
    pub reports: Vec<Report>,
}

impl ClassKeywords {
    pub(crate) fn of(cls: &ClassDetails) -> Self {
        let mut class = Self::default();
        for member in cls.members.all() {
            let at = member.name.range;
            match &member.kind {
                MemberKindSpecificDetails::MethodOrClassMethod(method) => {
                    let start = MethodState {
                        is_class_method: method.is_class_method,
                        class_language: cls.keywords.language,
                        class_procedure_block: cls.keywords.procedure_block.unwrap_or(true),
                        ..Default::default()
                    };
                    let value = evaluate(start, &method.keywords, &mut class.reports);
                    class.methods.insert(at, value);
                }
                MemberKindSpecificDetails::Query { keywords, .. } => {
                    let value = evaluate(QueryState::default(), keywords, &mut class.reports);
                    class.queries.insert(at, value);
                }
                _ => {}
            }
        }
        class
    }

    pub(crate) fn method(&self, member: &MemberDetails) -> &MethodKeywords {
        &self.methods[&member.name.range]
    }

    pub(crate) fn query(&self, member: &MemberDetails) -> &QueryKeywords {
        &self.queries[&member.name.range]
    }
}
