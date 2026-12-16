//! What the keyword list of a method or class query means. Checking a list is evaluating it:
//! each entry fixes a part of the meaning, and one that contradicts or adds nothing to what the
//! entries before it fixed is reported. The quoted sentences are the keyword's page in the Class
//! Definition Syntax and Keyword Reference (docs.intersystems.com).

use std::collections::HashMap;

use tygr::Print;

use super::types::ProcedureBlock;
use crate::bindings::{self, Language};
use crate::cos;
use crate::details::{
    ClassDetails, MemberDetails, MemberKindSpecificDetails, MethodDetails, WithRange,
    class_list_text, sql_name,
};

pub(crate) struct MethodKeywords {
    pub body: Body,
    pub is_private: bool,
}

impl MethodKeywords {
    pub(crate) fn is_abstract(&self) -> bool {
        matches!(self.body, Body::Abstract)
    }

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
            Body::ObjectScript { procedure, .. } | Body::Other { procedure, .. } => {
                procedure.as_ref()
            }
            Body::Sql { procedure, .. } => Some(procedure),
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
    // `tsql` or `ispl`: a stored procedure whatever `SqlProc` says (measured on IRIS 2026.2, on
    // an instance method too).
    Sql {
        dialect: Language,
        procedure: Procedure,
    },
    Other {
        language: Language,
        procedure: Option<Procedure>,
    },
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

pub(crate) struct Evaluated<V> {
    pub value: V,
    pub reports: Vec<Report>,
}

pub(crate) enum MemberKeywords {
    Method(Evaluated<MethodKeywords>),
    Query(Evaluated<QueryKeywords>),
}

impl MemberKeywords {
    pub(crate) fn reports(&self) -> &[Report] {
        match self {
            Self::Method(evaluated) => &evaluated.reports,
            Self::Query(evaluated) => &evaluated.reports,
        }
    }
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
        match &self.0 {
            None => {
                self.0 = Some((value, entry));
                None
            }
            Some((first, by)) => {
                let by = By::Entry(by.clone());
                let finding = if *first == value {
                    Finding::NoEffect("already given", Some(by))
                } else {
                    Finding::Conflict(by)
                };
                Some(Report { entry, finding })
            }
        }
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

    // Reports the entry that fixed the slot as changing nothing, for `reason`.
    fn unused(&self, reason: &'static str, because: Option<By>) -> Option<Report> {
        let (_, entry) = self.0.as_ref()?;
        Some(Report {
            entry: entry.clone(),
            finding: Finding::NoEffect(reason, because),
        })
    }
}

impl Slot<bool> {
    // Reports the `SqlProc` entry that fixed the slot as contradicting an instance method.
    fn on_instance_method(&self) -> Option<Report> {
        let (_, entry) = self.0.as_ref()?;
        Some(Report {
            entry: entry.clone(),
            finding: Finding::Conflict(By::Context("an instance method")),
        })
    }
}

// The keywords the value has no part for, by name in lowercase: whether the entry negates the
// keyword, and its value.
#[derive(Default)]
struct Others(HashMap<String, Slot<(bool, String)>>);

impl Others {
    fn fix(&mut self, entry: Entry) -> Option<Report> {
        let (name, value) = entry.it.split_once('=').unwrap_or((&entry.it, ""));
        let name = name.to_lowercase();
        let mut words = name.split_whitespace();
        let (negated, keyword) = match (words.next(), words.next()) {
            (Some("not"), Some(keyword)) => (true, keyword),
            (keyword, _) => (false, keyword.unwrap_or_default()),
        };
        let said = (negated, value.trim().to_string());
        let slot = self.0.entry(keyword.to_string()).or_default();
        slot.fix(said, entry)
    }
}

pub(crate) trait Keyword: Print {
    type State;
    type Value;

    // Fixes what the entry says in `state`, or reports the entry when that is fixed already.
    fn fix(&self, entry: Entry, state: &mut Self::State) -> Option<Report>;

    // The value of a state no entry is left to change, with a report for each entry it has no
    // use for.
    fn close(state: Self::State, reports: &mut Vec<Report>) -> Self::Value;
}

// What the list `entries` means from `start`, with one report for each entry that restates,
// contradicts or adds nothing.
fn evaluate<K: Keyword>(mut start: K::State, entries: &[WithRange<K>]) -> Evaluated<K::Value> {
    let mut reports = Vec::new();
    for entry in entries {
        let written = WithRange::new(entry.it.print(), entry.range);
        reports.extend(entry.it.fix(written, &mut start));
    }
    let value = K::close(start, &mut reports);
    reports.sort_by_key(|report| report.entry.range);
    Evaluated { value, reports }
}

struct Mode(cos::CodeMode);

impl PartialEq for Mode {
    fn eq(&self, other: &Self) -> bool {
        std::mem::discriminant(&self.0) == std::mem::discriminant(&other.0)
    }
}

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

impl MethodState {
    fn new(cls: &ClassDetails, is_class_method: bool) -> Self {
        Self {
            is_class_method,
            class_language: cls.keywords.language,
            class_procedure_block: cls.keywords.procedure_block.unwrap_or(true),
            language: Slot::default(),
            abstract_: Slot::default(),
            private: Slot::default(),
            mode: Slot::default(),
            block: Slot::default(),
            public_list: Slot::default(),
            sql_proc: Slot::default(),
            sql_name: Slot::default(),
            external_proc_name: Slot::default(),
            others: Others::default(),
        }
    }
}

impl Keyword for cos::MethodKeyword {
    type State = MethodState;
    type Value = MethodKeywords;

    fn fix(&self, entry: Entry, state: &mut MethodState) -> Option<Report> {
        use cos::MethodKeyword::*;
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
            _ => state.others.fix(entry),
        }
    }

    fn close(state: MethodState, reports: &mut Vec<Report>) -> MethodKeywords {
        let is_private = state.private.value() == Some(&true);
        let body = if state.abstract_.value() == Some(&true) {
            // Abstract: "An abstract method has no implementation and has no executable code
            // generated for it." Measured on IRIS 2026.2: none is generated for a method
            // generator either, and `[ Abstract, SqlProc ]` projects no stored procedure.
            let by = || state.abstract_.implies("the method abstract");
            let unprojected = "an abstract method is not projected";
            let no_code = "an abstract method has no code";
            if state.sql_proc.value() == Some(&true) {
                reports.extend(if state.is_class_method {
                    state.sql_proc.unused(unprojected, by())
                } else {
                    // Measured on IRIS 2026.2: ERROR #5310 for an abstract instance method too.
                    state.sql_proc.on_instance_method()
                });
            }
            reports.extend(state.sql_name.unused(unprojected, by()));
            reports.extend(state.external_proc_name.unused(unprojected, by()));
            reports.extend(state.mode.unused(no_code, by()));
            reports.extend(state.public_list.unused(no_code, by()));
            Body::Abstract
        } else {
            concrete(state, reports)
        };
        MethodKeywords { body, is_private }
    }
}

// The body of a method that is not abstract.
fn concrete(state: MethodState, reports: &mut Vec<Report>) -> Body {
    // Language: "If you omit this keyword, the language specified by the class-level Language
    // keyword is used."
    let language = (state.language.value().copied())
        .or(state.class_language)
        .unwrap_or(Language::Objectscript);
    let is_sql = matches!(language, Language::Tsql | Language::Ispl);
    let named = || Procedure {
        name: state.sql_name.value().cloned().flatten(),
    };
    let asked = state.sql_proc.value() == Some(&true);
    if asked && !state.is_class_method {
        // SqlProc: "Only class methods (not instance methods) can be called as SQL stored
        // procedures." IRIS 2026.2 refuses to compile the class (ERROR #5310), a tsql one too.
        reports.extend(state.sql_proc.on_instance_method());
    }
    let procedure = if is_sql {
        // Measured on IRIS 2026.2: a tsql or ispl method is a stored procedure with or without
        // `SqlProc`, and with `Not SqlProc`.
        if let Some((false, entry)) = &state.sql_proc.0 {
            let makes = "the method a stored procedure";
            let class = "the class's Language keyword, which makes the method a stored procedure";
            let by = state.language.implies(makes).unwrap_or(By::Context(class));
            reports.push(Report {
                entry: entry.clone(),
                finding: Finding::Conflict(by),
            });
        }
        Some(named())
    } else {
        (asked && state.is_class_method).then(named)
    };
    if procedure.is_none() && !asked {
        // SqlName: "Applies only if this method is projected as an SQL stored procedure."
        let unnamed = "without SqlProc, IRIS projects no stored procedure to name";
        reports.extend(state.sql_name.unused(unnamed, None));
        // ExternalProcName: "Applies only if the method is projected as a stored procedure."
        reports.extend(state.external_proc_name.unused(unnamed, None));
    }
    if language == Language::Objectscript {
        // ProcedureBlock: "If you omit this keyword, the value of the class-level ProcedureBlock
        // keyword is used."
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
    } else {
        let by = || state.language.implies("the method no ObjectScript");
        let foreign = "the method is not written in ObjectScript";
        reports.extend(state.public_list.unused(foreign, by()));
        // ProcedureBlock: "Applies only if the method is written in ObjectScript."
        reports.extend(state.block.unused(foreign, by()));
        match procedure {
            Some(procedure) if is_sql => Body::Sql {
                dialect: language,
                procedure,
            },
            procedure => Body::Other {
                language,
                procedure,
            },
        }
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
        match self {
            SqlProc(flag) => state.sql_proc.fix(flag.is_set(), entry),
            SqlName(v) => state.sql_name.fix(sql_name(&v.value), entry),
            SqlView(flag) => state.sql_view.fix(flag.is_set(), entry),
            SqlViewName(v) => state.sql_view_name.fix(sql_name(&v.value), entry),
            _ => state.others.fix(entry),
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

// What the keyword list of `method` means in `cls`.
pub(crate) fn of_method(cls: &ClassDetails, method: &MethodDetails) -> Evaluated<MethodKeywords> {
    let start = MethodState::new(cls, method.is_class_method);
    evaluate(start, &method.keywords)
}

// What a class query's keyword list means.
pub(crate) fn of_query(entries: &[WithRange<cos::QueryKeyword>]) -> Evaluated<QueryKeywords> {
    evaluate(QueryState::default(), entries)
}

// What the keyword list of each method and query of a class means.
pub(crate) struct ClassKeywords(HashMap<bindings::Range, MemberKeywords>);

impl ClassKeywords {
    pub(crate) fn of(cls: &ClassDetails) -> Self {
        let evaluated = cls.members.all().filter_map(|member| {
            let keywords = match &member.kind {
                MemberKindSpecificDetails::MethodOrClassMethod(method) => {
                    MemberKeywords::Method(of_method(cls, method))
                }
                MemberKindSpecificDetails::Query { keywords, .. } => {
                    MemberKeywords::Query(of_query(keywords))
                }
                _ => return None,
            };
            Some((member.name.range, keywords))
        });
        Self(evaluated.collect())
    }

    pub(crate) fn method(&self, member: &MemberDetails) -> &MethodKeywords {
        match self.0.get(&member.name.range) {
            Some(MemberKeywords::Method(evaluated)) => &evaluated.value,
            _ => panic!("{} is no method of the class", member.name.it),
        }
    }

    pub(crate) fn query(&self, member: &MemberDetails) -> &QueryKeywords {
        match self.0.get(&member.name.range) {
            Some(MemberKeywords::Query(evaluated)) => &evaluated.value,
            _ => panic!("{} is no query of the class", member.name.it),
        }
    }

    pub(crate) fn reports(&self, member: &MemberDetails) -> &[Report] {
        (self.0.get(&member.name.range)).map_or(&[], MemberKeywords::reports)
    }
}
