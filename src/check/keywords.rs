//! What the keyword list of a method or class query means. Checking a list is evaluating it:
//! each entry is put into the meaning of the entries it depends on, and one that contradicts that
//! meaning or adds nothing to it is reported. The quoted sentences are the keyword's page in the Class
//! Definition Syntax and Keyword Reference (docs.intersystems.com).

use std::collections::HashMap;
use std::mem::discriminant;

use tygr::Print;

use super::types::ProcedureBlock;
use crate::bindings::{self, Language, Range};
use crate::cos::{self, HasMemberKeyword, Valued};
use crate::details::{
    ClassDetails, MemberDetails, MemberKindSpecificDetails, WithRange, class_list_text, sql_name,
};

pub(crate) struct MethodKeywords {
    pub body: Body,
    pub is_private: bool,
}

impl MethodKeywords {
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

#[derive(Default)]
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

type Entry = WithRange<String>;

const UNNAMED: &str = "without SqlProc, IRIS projects no stored procedure to name";

pub(crate) struct Report {
    pub entry: Entry,
    pub finding: Finding,
}

pub(crate) enum Finding {
    Repeated(Entry),
    // Why the entry changes nothing, and the entry that makes it so when there is one.
    NoEffect(&'static str, Option<Entry>),
    Conflict(By),
}

pub(crate) enum By {
    Entry(Entry),
    // Another keyword's entry, and what it makes the member.
    Implied(Entry, &'static str),
    Context(&'static str),
}

pub(crate) struct MethodContext {
    is_class_method: bool,
    // Language: "If you omit this keyword, the language specified by the class-level Language
    // keyword is used."
    language: Language,
    // ProcedureBlock: "If you omit this keyword, the value of the class-level ProcedureBlock
    // keyword is used."
    procedure_block: bool,
}

pub(crate) trait Keyword: Print + HasMemberKeyword + Sized {
    type Context;
    type Value;

    // What the entry says of its keyword, the same for two entries that say the same: nothing for
    // `Not Name`, the value for `Name = value`.
    fn said(&self) -> Option<String>;

    // The entry's place among those of other keywords: after each one its meaning depends on.
    fn rank(&self) -> u8;

    // What the empty list means.
    fn start(context: &Self::Context) -> Self::Value;

    // Puts the entry, written at `at`, into `value`, or finds that the value has no place for it
    // or contradicts it.
    fn apply(
        &self,
        at: Range,
        firsts: &Firsts<Self>,
        context: &Self::Context,
        value: &mut Self::Value,
    ) -> Option<Finding>;
}

fn put<T>(place: &mut T, it: T) -> Option<Finding> {
    *place = it;
    None
}

fn written<K: Keyword>(entry: &WithRange<K>) -> Entry {
    WithRange::new(entry.it.print(), entry.range)
}

// What `entry` says of its keyword when its value is compared as written.
fn said_as_written(entry: &impl Print) -> Option<String> {
    let written = entry.print();
    match written.split_once('=') {
        Some((_, value)) => Some(value.trim_start().to_string()),
        None => (written.split_whitespace().count() == 1).then(String::new),
    }
}

// The list as IRIS reads it. Measured on IRIS 2026.2: the first of a repeated keyword is the one
// in force.
pub(crate) struct Firsts<'a, K>(Vec<&'a WithRange<K>>);

impl<K: Keyword> Firsts<'_, K> {
    fn entry(&self, is: impl Fn(&K) -> bool) -> Option<Entry> {
        (self.0.iter()).find_map(|entry| is(&entry.it).then(|| written(entry)))
    }
}

// The first entry of each keyword in `entries`, with a report for each later one.
fn first_of_each<'a, K: Keyword>(
    entries: &'a [WithRange<K>],
    reports: &mut Vec<Report>,
) -> Firsts<'a, K> {
    let keyword = |k: &K| (discriminant(k), k.member().map(discriminant));
    let mut firsts: Vec<&WithRange<K>> = vec![];
    for entry in entries {
        match (firsts.iter()).find(|first| keyword(&first.it) == keyword(&entry.it)) {
            None => firsts.push(entry),
            Some(first) => {
                let finding = if first.it.said() == entry.it.said() {
                    Finding::Repeated(written(first))
                } else {
                    Finding::Conflict(By::Entry(written(first)))
                };
                let entry = written(entry);
                reports.push(Report { entry, finding });
            }
        }
    }
    Firsts(firsts)
}

// What the list `entries` means in `context`, with one report for each entry that restates,
// contradicts or adds nothing.
fn evaluate<K: Keyword>(
    context: &K::Context,
    entries: &[WithRange<K>],
    reports: &mut Vec<Report>,
) -> K::Value {
    let mark = reports.len();
    let firsts = first_of_each(entries, reports);
    let mut ordered = firsts.0.clone();
    ordered.sort_by_key(|entry| entry.it.rank());
    let mut value = K::start(context);
    for entry in ordered {
        let finding = (entry.it).apply(entry.range, &firsts, context, &mut value);
        let entry = written(entry);
        reports.extend(finding.map(|finding| Report { entry, finding }));
    }
    reports[mark..].sort_by_key(|report| report.entry.range);
    value
}

impl Body {
    // The body of a method written in `language`, a procedure block or not, whose keyword list
    // says nothing more.
    fn of(language: Language, procedure_block: bool) -> Self {
        match language {
            Language::Objectscript => Body::ObjectScript {
                mode: None,
                block: procedure_block.then(Vec::new),
                procedure: None,
            },
            Language::Tsql => Body::Sql(Dialect::Tsql, Procedure { name: None }),
            Language::Ispl => Body::Sql(Dialect::Ispl, Procedure { name: None }),
            Language::Python => Body::Foreign(Foreign::Python, None),
            Language::Javascript => Body::Foreign(Foreign::Javascript, None),
            Language::Mvbasic => Body::Foreign(Foreign::Mvbasic, None),
        }
    }
}

impl Keyword for cos::MethodKeyword {
    type Context = MethodContext;
    type Value = MethodKeywords;

    fn said(&self) -> Option<String> {
        use cos::MethodKeyword::*;
        match self {
            Language(v) => Some(format!("{:?}", bindings::Language::from(&v.value))),
            CodeMode(v) => Some(v.value.print().to_lowercase()),
            PublicList(v) => Some(class_list_text(&v.value.print()).join(",")),
            SqlName(v) => Some(sql_name(&v.value).unwrap_or_default()),
            _ => said_as_written(self),
        }
    }

    fn rank(&self) -> u8 {
        use cos::MethodKeyword::*;
        match self {
            Abstract(_) => 0,
            Language(_) => 1,
            ProcedureBlock(_) => 2,
            SqlProc(_) => 3,
            _ => 4,
        }
    }

    fn start(context: &MethodContext) -> MethodKeywords {
        MethodKeywords {
            body: Body::of(context.language, context.procedure_block),
            is_private: false,
        }
    }

    fn apply(
        &self,
        at: Range,
        firsts: &Firsts<Self>,
        context: &MethodContext,
        value: &mut MethodKeywords,
    ) -> Option<Finding> {
        use cos::MethodKeyword::*;
        let unused = |reason, because| Some(Finding::NoEffect(reason, because));
        let abstract_ = |reason| unused(reason, firsts.entry(|k| matches!(k, Abstract(_))));
        let by_language = || firsts.entry(|k| matches!(k, Language(_)));
        let foreign = || unused("the method is not written in ObjectScript", by_language());
        let asked = |k: &Self| matches!(k, SqlProc(flag) if flag.is_set());
        let unprojected = "an abstract method is not projected";
        let MethodKeywords { body, is_private } = value;
        match (self, body) {
            (Private(flag), _) => put(is_private, flag.is_set()),
            // SqlProc: "Only class methods (not instance methods) can be called as SQL stored
            // procedures." IRIS 2026.2 refuses to compile the class (ERROR #5310), an abstract or
            // tsql method too.
            (SqlProc(flag), _) if flag.is_set() && !context.is_class_method => {
                Some(Finding::Conflict(By::Context("an instance method")))
            }
            // Abstract: "An abstract method has no implementation and has no executable code
            // generated for it." Measured on IRIS 2026.2: none is generated for a method
            // generator either, `[ Abstract, SqlProc ]` projects no stored procedure, and an
            // override takes no `ProcedureBlock` from it.
            (Abstract(flag), body) if flag.is_set() => put(body, Body::Abstract),
            (SqlProc(flag), Body::Abstract) if flag.is_set() => abstract_(unprojected),
            (SqlName(_) | ExternalProcName(_), Body::Abstract) => abstract_(unprojected),
            (CodeMode(_) | ProcedureBlock(_) | PublicList(_), Body::Abstract) => {
                abstract_("an abstract method has no code")
            }
            (_, Body::Abstract) => None,
            (Language(v), body) => put(body, Body::of((&v.value).into(), context.procedure_block)),
            (CodeMode(v), Body::ObjectScript { mode, .. }) => put(mode, Some(v.value.clone())),
            (ProcedureBlock(v), Body::ObjectScript { block, .. }) => {
                put(block, v.value.is_set().then(Vec::new))
            }
            // ProcedureBlock: "Applies only if the method is written in ObjectScript."
            (ProcedureBlock(_), _) => foreign(),
            (PublicList(v), Body::ObjectScript { block, .. }) => match block {
                Some(names) => {
                    let list = class_list_text(&v.value.print()).into_iter();
                    put(names, list.map(|name| WithRange::new(name, at)).collect())
                }
                None => {
                    let by = firsts.entry(|k| matches!(k, ProcedureBlock(_)));
                    unused("the method is not a procedure block", by)
                }
            },
            // PublicList: "Applies only if the method is written in ObjectScript and is a procedure
            // block."
            (PublicList(_), _) => foreign(),
            // Measured on IRIS 2026.2: a tsql or ispl method is a stored procedure with or without
            // `SqlProc`, and with `Not SqlProc`.
            (SqlProc(flag), Body::Sql(..)) if !flag.is_set() => {
                let makes = "the method a stored procedure";
                let class =
                    "the class's Language keyword, which makes the method a stored procedure";
                let by = by_language().map_or(By::Context(class), |by| By::Implied(by, makes));
                Some(Finding::Conflict(by))
            }
            (SqlProc(flag), Body::ObjectScript { procedure, .. } | Body::Foreign(_, procedure))
                if flag.is_set() =>
            {
                put(procedure, Some(Procedure { name: None }))
            }
            (SqlName(v), Body::Sql(_, procedure)) => put(&mut procedure.name, sql_name(&v.value)),
            (
                SqlName(v),
                Body::ObjectScript {
                    procedure: Some(it),
                    ..
                }
                | Body::Foreign(_, Some(it)),
            ) => put(&mut it.name, sql_name(&v.value)),
            // SqlName: "Applies only if this method is projected as an SQL stored procedure."
            // ExternalProcName: "Applies only if the method is projected as a stored procedure."
            // An `SqlProc` that is itself reported leaves them unreported.
            (
                SqlName(_) | ExternalProcName(_),
                Body::ObjectScript {
                    procedure: None, ..
                }
                | Body::Foreign(_, None),
            ) if firsts.entry(asked).is_none() => unused(UNNAMED, None),
            _ => None,
        }
    }
}

impl Keyword for cos::QueryKeyword {
    type Context = ();
    type Value = QueryKeywords;

    fn said(&self) -> Option<String> {
        use cos::QueryKeyword::*;
        match self {
            SqlName(Valued { value, .. }) | SqlViewName(Valued { value, .. }) => {
                Some(sql_name(value).unwrap_or_default())
            }
            _ => said_as_written(self),
        }
    }

    fn rank(&self) -> u8 {
        use cos::QueryKeyword::*;
        match self {
            SqlProc(_) | SqlView(_) => 0,
            _ => 1,
        }
    }

    fn start(_: &()) -> QueryKeywords {
        QueryKeywords::default()
    }

    fn apply(
        &self,
        _: Range,
        _: &Firsts<Self>,
        _: &(),
        value: &mut QueryKeywords,
    ) -> Option<Finding> {
        use cos::QueryKeyword::*;
        let unused = |reason| Some(Finding::NoEffect(reason, None));
        match (self, &mut value.procedure, &mut value.view) {
            (SqlProc(flag), procedure, _) if flag.is_set() => {
                put(procedure, Some(Procedure { name: None }))
            }
            (SqlName(v), Some(procedure), _) => put(&mut procedure.name, sql_name(&v.value)),
            // SqlName: "Applies only if this query is projected as an SQL stored procedure."
            (SqlName(_), None, _) => unused(UNNAMED),
            (SqlView(flag), _, view) if flag.is_set() => put(view, Some(View { name: None })),
            (SqlViewName(v), _, Some(view)) => put(&mut view.name, sql_name(&v.value)),
            // SqlViewName: "Applies only if this query is projected as an SQL view."
            (SqlViewName(_), _, None) => unused("without SqlView, IRIS projects no view to name"),
            _ => None,
        }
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
                    let context = MethodContext {
                        is_class_method: method.is_class_method,
                        language: cls.keywords.language.unwrap_or(Language::Objectscript),
                        procedure_block: cls.keywords.procedure_block.unwrap_or(true),
                    };
                    let value = evaluate(&context, &method.keywords, &mut class.reports);
                    class.methods.insert(at, value);
                }
                MemberKindSpecificDetails::Query { keywords, .. } => {
                    let value = evaluate(&(), keywords, &mut class.reports);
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
