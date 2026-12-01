//! The checker of embedded SQL. It walks the statement, desugared into the core grammar, node by
//! node, as the ObjectScript checker does, recording what the flow needs -- every host variable read
//! or written, and the cursor declared, opened or fetched -- and the names `resolve` checks.

use std::ops::Range;

use either::Either;
use tygr::{Prefix, Print, Ranged, Suffix, Vec1, Wrap};

use crate::bindings::{ClassInfo, MemberKind, SqlProjection};
use crate::check::errors::{Arity, SqlProcedureUse, TypeErrorKind};
use resolve::{Columns, Lookup, ProcInfo};
use tygr_objectscript::cos::VecSep;
use tygr_objectscript::sql::desugar::Sugar;
use tygr_objectscript::sql::*;
use tygr_objectscript::sql::{
    DottedIdent, Host, HostVariable, Ident, Integer, SQLIdentNonKeyword, Space, Subscript,
    SubscriptedHost, TargetSpecification, VariableReference,
};

mod expr;
mod functions;
mod query;
pub(crate) mod resolve;
mod stat;

#[derive(Clone, Default)]
pub(crate) struct Hosts {
    pub reads: Vec<(String, bool)>,
    pub into_reads: Vec<(String, bool)>,
    pub writes: Vec<(String, bool)>,
    pub declares: Option<String>,
    pub opens: Option<String>,
    pub fetches: Option<String>,
}

// A query's bindings while it is walked: its `FROM` items, each with its table's columns when
// they are known, the CTEs of a `WITH`, and the select aliases.
#[derive(Default)]
pub(crate) struct Frame {
    pub tables: Vec<(TableRef, Option<Columns>)>,
    pub ctes: Vec<String>,
    pub aliases: Vec<String>,
    // A `SELECT` statement around its branches: it takes the first branch's names, which its
    // trailing `ORDER BY` sees and the other branches don't.
    pub branches: bool,
}

#[derive(Clone)]
pub(crate) struct TableRef {
    // `None` for a subquery, a table-valued function or a JSON_TABLE.
    pub name: Option<Name>,
    pub alias: Option<String>,
}

// A dotted name as SQL reads it, quotes dropped, at its byte range in the text.
#[derive(Clone)]
pub(crate) struct Name {
    pub parts: Vec<String>,
    pub range: Range<usize>,
}

pub(crate) struct ColumnRef {
    pub qualifier: Vec<String>,
    // `None` for `label.*`.
    pub name: Option<String>,
    pub range: Range<usize>,
}

// What the walker asks of the checker, when there is one (see `resolve`).
pub(crate) trait Resolver {
    // The schemas an unqualified name at the offset is searched in, in order.
    fn schemas(&self, _: usize) -> Vec<String> {
        vec!["SQLUser".to_string()]
    }
    fn table(&self, schema: &str, table: &str) -> Lookup<Option<Columns>>;
    fn procedure(&self, schema: &str, name: &str) -> Lookup<Option<ProcInfo>>;
    fn report(&self, kind: TypeErrorKind, range: &Range<usize>);
}

// A literal, host variable, parameter marker or macro, in parentheses or not.
fn literal_or_host(expr: &ValueExpressionCore) -> bool {
    expr.rest.is_empty()
        && match &expr.first {
            Either::Left(inner) => literal_or_host(&inner.wrapped),
            Either::Right(term) => matches!(
                term.ranged,
                ValueExpressionPrimaryCore::Literal(_)
                    | ValueExpressionPrimaryCore::HostVariable(_)
                    | ValueExpressionPrimaryCore::ParameterMarker(_)
                    | ValueExpressionPrimaryCore::Macro(..)
            ),
        }
}

// An identifier's text, a delimited one without its quotes.
fn text(ident: &Ident) -> String {
    match ident {
        Ident::Simple(name) => name.print(),
        Ident::Delimited(name) => crate::check::types::unquoted(&name.print()),
    }
}

fn name_of(dotted: &Ranged<DottedIdent>) -> Name {
    Name {
        parts: dotted.parts().map(text).collect(),
        range: dotted.range(),
    }
}

// A method's or class query's SQL projection, as declared.
pub(crate) fn projection(kind: &MemberKind) -> Option<&SqlProjection> {
    match kind {
        MemberKind::Method(sig) | MemberKind::ClassMethod(sig) | MemberKind::Query(sig) => {
            sig.sql.as_ref()
        }
        _ => None,
    }
}

// The views the class's `[ SqlView ]` queries project, by name.
pub(crate) fn views(info: &ClassInfo) -> impl Iterator<Item = &str> {
    info.members.iter().filter_map(|m| match &m.kind {
        MemberKind::Query(sig) => {
            let sql = sig.sql.as_ref().filter(|sql| sql.view)?;
            Some(sql.view_name.as_deref().unwrap_or(&m.name))
        }
        _ => None,
    })
}

pub(super) fn analyze(sql: &SQLCore, check: Option<&dyn Resolver>) -> Hosts {
    let mut w = Walker {
        hosts: Hosts::default(),
        frames: vec![Frame::default()],
        check,
        unchecked: false,
        call_args: false,
        access: Access::Read,
    };
    sql.statement.walk(&mut w);
    w.hosts
}

#[derive(Clone, Copy, PartialEq)]
enum Access {
    Read,
    Write,
}

struct Walker<'r> {
    hosts: Hosts,
    // The statement's frame first, the innermost query's last.
    frames: Vec<Frame>,
    check: Option<&'r dyn Resolver>,
    // Inside DDL or a statement for a foreign server, whose names are not this namespace's.
    unchecked: bool,
    // Inside a CALL's arguments, where no table is in scope.
    call_args: bool,
    access: Access,
}

impl Walker<'_> {
    fn unchecked<T: Walk + ?Sized>(&mut self, t: &T) {
        let was = std::mem::replace(&mut self.unchecked, true);
        t.walk(self);
        self.unchecked = was;
    }

    // TRUNCATE TABLE's options and LOAD's hints, each taken once (measured on 2026.2).
    fn each_once<'a, T: tygr::Grammar + Print + 'a>(
        &self,
        words: impl Iterator<Item = &'a Ranged<T>>,
    ) {
        let mut seen = std::collections::HashSet::new();
        for word in words {
            let option = word.ranged.print();
            if !seen.insert(option.to_uppercase())
                && let Some(check) = self.check
            {
                check.report(TypeErrorKind::SqlRepeatedOption { option }, &word.range());
            }
        }
    }

    fn push_frame(&mut self) {
        self.frames.push(Frame::default());
    }

    // A statement's frame takes its first branch's names, for the trailing `ORDER BY`.
    fn pop_frame(&mut self) {
        let frame = self.frames.pop().expect("a frame was pushed");
        if let Some(statement) = self.frames.last_mut()
            && statement.branches
            && statement.tables.is_empty()
            && statement.aliases.is_empty()
        {
            statement.tables = frame.tables;
            statement.aliases = frame.aliases;
        }
    }

    fn current(&mut self) -> &mut Frame {
        self.frames.last_mut().expect("the statement's frame stays")
    }

    // Walks `t` in the enclosing frame: the query feeding an `INSERT` does not see its target.
    fn outside<T: Walk + ?Sized>(&mut self, t: &T) {
        let frame = self.frames.pop().expect("a frame was pushed");
        t.walk(self);
        self.frames.push(frame);
    }

    fn table(&mut self, name: Option<Name>, alias: Option<&AliasCore>) {
        if self.unchecked {
            return;
        }
        let alias = alias.map(|alias| text(&alias.name.0));
        let columns = match (&name, self.check) {
            (Some(name), Some(check)) => resolve::table(check, &self.frames, name),
            _ => None,
        };
        self.current()
            .tables
            .push((TableRef { name, alias }, columns));
    }

    fn alias(&mut self, alias: &SQLIdentNonKeyword) {
        let alias = text(&alias.0);
        self.current().aliases.push(alias);
    }

    fn columns(&mut self, columns: &Option<(ColumnReferenceListCore, Space)>) {
        for column in columns.iter().flat_map(|list| list.0.wrapped.items.iter()) {
            self.column(column)
        }
    }

    fn column(&mut self, column: &ColumnReferenceCore) {
        let Some(check) = self.check.filter(|_| !self.unchecked) else {
            return;
        };
        let column = match column {
            ColumnReferenceCore::Str(label, ..) => ColumnRef {
                qualifier: vec![text(label)],
                name: None,
                range: label.range(),
            },
            ColumnReferenceCore::Arr(dotted, _) => {
                let mut qualifier: Vec<String> = dotted.parts().map(text).collect();
                let name = qualifier.pop();
                ColumnRef {
                    qualifier,
                    name,
                    range: dotted.range(),
                }
            }
        };
        if self.call_args {
            let mut parts = column.qualifier.clone();
            parts.extend(column.name.clone());
            let column_name = parts.join(".");
            return check.report(
                TypeErrorKind::SqlCallColumn {
                    column: column_name,
                },
                &column.range,
            );
        }
        if let Some(kind) = resolve::column_issue(&self.frames, &column) {
            check.report(kind, &column.range);
        }
    }

    // CREATE INDEX's options go in one order, each once (measured on 2026.2).
    fn index_options(&self, with: &CreateIndexWithClauseCore) {
        let mut last = None;
        for option in with.options.iter().flat_map(|(_, options)| &options.items) {
            let (rank, name) = match option.ranged {
                IndexOptionCore::PadIndex(_) => (0, "PAD_INDEX"),
                IndexOptionCore::FillFactor(..) => (1, "FILLFACTOR"),
                IndexOptionCore::IgnoreDupKey(_) => (2, "IGNORE_DUP_KEY"),
                IndexOptionCore::DropExisting(_) => (3, "DROP_EXISTING"),
                IndexOptionCore::StatisticsNoRecompute(_) => (4, "STATISTICS_NORECOMPUTE"),
            };
            if last.is_some_and(|last| rank <= last)
                && let Some(check) = self.check
            {
                let option_name = name.to_string();
                check.report(
                    TypeErrorKind::SqlIndexOptionOrder {
                        option: option_name,
                    },
                    &option.range(),
                );
            }
            last = last.max(Some(rank));
        }
    }

    // `%SAMPLE_PERCENT` is a share of the rows, in (0, 1]; a string is read as ObjectScript reads a
    // number, and up to its `%` as a percentage: '50 %' and '5e1%' are a half, ' 50%' is 0
    // (measured on 2026.2).
    fn sample_percent(&self, share: &Ranged<Literal>) {
        let value = share.ranged.print();
        let fraction = match &share.ranged {
            Literal::Numeric(_) => value.parse::<f64>().ok(),
            Literal::String(_) => {
                let text = &value[1..value.len() - 1];
                let (number, scale) = match text.split_once('%') {
                    Some((number, _)) => (number, 100.0),
                    None => (text, 1.0),
                };
                (crate::check::types::numeric_prefix(number)
                    .parse::<f64>()
                    .ok())
                .map(|v| v / scale)
            }
        };
        if !fraction.is_some_and(|v| v > 0.0 && v <= 1.0)
            && let Some(check) = self.check
        {
            check.report(TypeErrorKind::SqlPercentRange { value }, &share.range());
        }
    }

    fn call(&mut self, name: &Ranged<DottedIdent>, args: usize, used: SqlProcedureUse) {
        if let Some(check) = self.check.filter(|_| !self.unchecked) {
            resolve::call(check, &name_of(name), args, used);
        }
    }

    // A call by name: a function IRIS provides is held to what it takes, a `$` name must be one of
    // those, a qualified name is a stored procedure's, and any other is a user-defined function's.
    fn function(&mut self, call: &CallCore) {
        let name = &call.name.name;
        let args = call.args.1.wrapped.as_ref();
        let count = args.map_or(0, |args| args.items.len());
        if call.name.dollar.is_none() && !name.ranged.rest.is_empty() {
            return self.call(name, count, SqlProcedureUse::Function);
        }
        let Some(check) = self.check.filter(|_| !self.unchecked) else {
            return;
        };
        let dollar = if call.name.dollar.is_some() { "$" } else { "" };
        let written = format!("{dollar}{}", text(&name.ranged.head));
        let upper = written.to_uppercase();
        let kind = match functions::signature(&upper) {
            _ if functions::OWN_SYNTAX.contains(&upper.as_str()) => {
                TypeErrorKind::SqlFunctionSyntax { name: written }
            }
            Some((min, max)) if count < min || max.is_some_and(|max| count > max) => {
                let takes = Arity(min, max);
                TypeErrorKind::SqlArgumentCount {
                    name: written,
                    takes,
                }
            }
            Some(_)
                if functions::LITERAL_LENGTH.contains(&upper.as_str())
                    && args
                        .and_then(|args| args.items.get(1))
                        .is_some_and(|l| !literal_or_host(l)) =>
            {
                TypeErrorKind::SqlLengthNotLiteral { name: written }
            }
            None if !dollar.is_empty() => {
                TypeErrorKind::SqlDollarFunctionNotFound { name: written }
            }
            _ => return,
        };
        check.report(kind, &name.range())
    }

    fn written<T: Walk + ?Sized>(&mut self, t: &T) {
        self.with(Access::Write, t)
    }

    fn read<T: Walk + ?Sized>(&mut self, t: &T) {
        self.with(Access::Read, t)
    }

    fn with<T: Walk + ?Sized>(&mut self, access: Access, t: &T) {
        let was = std::mem::replace(&mut self.access, access);
        t.walk(self);
        self.access = was;
    }

    fn host(&mut self, host: &Host, subscripted: bool) {
        match host {
            Host::Property { name, .. } => self.hosts.reads.push((name.print(), false)),
            Host::Plain(name) => self.local(name.print(), subscripted),
        }
    }

    fn local(&mut self, name: String, subscripted: bool) {
        match self.access {
            Access::Write => self.hosts.writes.push((name, subscripted)),
            Access::Read => self.hosts.reads.push((name, subscripted)),
        }
    }

    fn ident(&mut self, ident: &Ident, subscripted: bool) {
        if let Ident::Simple(name) = ident {
            self.local(name.print(), subscripted)
        }
    }
}

trait Walk {
    fn walk(&self, w: &mut Walker);
}

macro_rules! leaf {
    ($($t:ty),*) => {$(impl Walk for $t { fn walk(&self, _: &mut Walker) {} })*};
}
leaf!(
    Integer,
    DataTypeCore,
    VectorDataTypeCore,
    QuotableCore<TimestampAddInterval>,
    QuotableCore<TimestampDiffInterval>,
    ODBCConvertTypeCore
);

impl<T: Walk> Walk for Option<T> {
    fn walk(&self, w: &mut Walker) {
        if let Some(t) = self {
            t.walk(w)
        }
    }
}

impl<T: Walk> Walk for Vec<T> {
    fn walk(&self, w: &mut Walker) {
        for t in self {
            t.walk(w)
        }
    }
}

impl<T: Walk> Walk for Vec1<T> {
    fn walk(&self, w: &mut Walker) {
        for t in self.iter() {
            t.walk(w)
        }
    }
}

impl<T: tygr::Grammar + Sugar> Walk for NestedCore<T>
where
    T::Core: Walk,
{
    fn walk(&self, w: &mut Walker) {
        let NestedCore::Bare(t) = self;
        t.walk(w)
    }
}

impl<T: Walk> Walk for Box<T> {
    fn walk(&self, w: &mut Walker) {
        (**self).walk(w)
    }
}

impl<T: Walk> Walk for Ranged<T> {
    fn walk(&self, w: &mut Walker) {
        self.ranged.walk(w)
    }
}

impl<T: Walk> Walk for (Space, T) {
    fn walk(&self, w: &mut Walker) {
        self.1.walk(w)
    }
}

impl<T: Walk> Walk for (T, Space) {
    fn walk(&self, w: &mut Walker) {
        self.0.walk(w)
    }
}

impl<T: Walk, S> Walk for VecSep<T, S> {
    fn walk(&self, w: &mut Walker) {
        self.items.walk(w)
    }
}

impl<P, T: Walk, S> Walk for Wrap<P, T, S> {
    fn walk(&self, w: &mut Walker) {
        self.wrapped.walk(w)
    }
}

impl<P, T: Walk> Walk for Prefix<P, T> {
    fn walk(&self, w: &mut Walker) {
        self.prefixed.walk(w)
    }
}

impl<T: Walk, S> Walk for Suffix<T, S> {
    fn walk(&self, w: &mut Walker) {
        self.suffixed.walk(w)
    }
}

impl<A: Walk, B: Walk> Walk for Either<A, B> {
    fn walk(&self, w: &mut Walker) {
        match self {
            Either::Left(a) => a.walk(w),
            Either::Right(b) => b.walk(w),
        }
    }
}

impl Walk for HostVariable {
    fn walk(&self, w: &mut Walker) {
        match &self.host {
            SubscriptedHost::Instance { subs, .. } => w.read(subs),
            SubscriptedHost::Variable { host, subs } => {
                w.host(host, subs.is_some());
                w.read(subs)
            }
        }
    }
}

impl Walk for Subscript {
    fn walk(&self, w: &mut Walker) {
        match self {
            Subscript::Literal(_) => {}
            Subscript::VariableReference(var) => var.walk(w),
        }
    }
}

impl Walk for VariableReference {
    fn walk(&self, w: &mut Walker) {
        match self {
            VariableReference::HostReference(host_ref) => w.host(&host_ref.host, false),
            VariableReference::Ident(ident) => w.ident(ident, false),
        }
    }
}

impl Walk for TargetSpecification {
    fn walk(&self, w: &mut Walker) {
        match self {
            TargetSpecification::HostVariable(host_var) => host_var.walk(w),
            TargetSpecification::Ident(ident, subs) => {
                w.ident(ident, subs.is_some());
                w.read(subs)
            }
        }
    }
}

impl Walk for ValuesSpecificationCore {
    fn walk(&self, w: &mut Walker) {
        match self {
            ValuesSpecificationCore::ValueExpression(exprs) => exprs.walk(w),
            ValuesSpecificationCore::VariableReference { var, subs } => {
                match var {
                    VariableReference::HostReference(host_ref) => w.host(&host_ref.host, true),
                    VariableReference::Ident(ident) => w.ident(ident, true),
                }
                subs.walk(w)
            }
        }
    }
}

impl Walk for ODBCDateTimeValueCore {
    fn walk(&self, w: &mut Walker) {
        match self {
            ODBCDateTimeValueCore::Literal(_) => {}
            ODBCDateTimeValueCore::HostVariable(host_var) => host_var.walk(w),
        }
    }
}

impl Walk for IntoClauseCore {
    fn walk(&self, w: &mut Walker) {
        let inputs = w.hosts.reads.len();
        match self {
            IntoClauseCore::Into(into) => w.written(into),
            IntoClauseCore::IntoList(into) => w.written(&into.prefixed.1),
        }
        w.hosts.into_reads.extend(w.hosts.reads.drain(inputs..));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tygr::Parse;
    use tygr_objectscript::sql::desugar::Desugar;

    fn parse(text: &str) -> SQLCore {
        let full = tygr_objectscript::sql::SQL::parse(text);
        full.unwrap_or_else(|e| panic!("{text}: {e}")).desugar()
    }

    fn on_both(text: &str, mock: Option<&Mock>) -> (Hosts, Vec<String>) {
        let run = |text: &str| {
            let hosts = analyze(&parse(text), mock.map(|mock| mock as &dyn Resolver));
            (hosts, mock.map_or_else(Vec::new, |mock| mock.0.take()))
        };
        fn codes(reports: &[String]) -> Vec<&str> {
            reports.iter().map(|report| &report[..5]).collect()
        }
        let (hosts, reports) = run(text);
        let (core_hosts, core_reports) = run(&parse(text).print());
        assert_eq!(names(&hosts.reads), names(&core_hosts.reads), "{text}");
        assert_eq!(names(&hosts.writes), names(&core_hosts.writes), "{text}");
        assert_eq!(codes(&reports), codes(&core_reports), "{text}");
        (hosts, reports)
    }

    fn hosts_of(text: &str) -> Hosts {
        on_both(text, None).0
    }

    // Two tables and a view, a method, a class query and a name two declarations claim; what gets
    // reported, as `CODE at offset`.
    struct Mock(std::cell::RefCell<Vec<String>>);

    impl Resolver for Mock {
        fn table(&self, schema: &str, table: &str) -> Lookup<Option<Columns>> {
            let columns = |names: &[&str]| {
                Some(Columns {
                    names: names.iter().map(|n| n.to_string()).collect(),
                    complete: true,
                })
            };
            match (schema, table.to_ascii_uppercase().as_str()) {
                ("Demo", "T") => Lookup::Found(columns(&["Name", "Age", "ID"])),
                ("Demo", "U") => Lookup::Found(columns(&["Name", "Title", "ID"])),
                ("Demo", "V") => Lookup::Found(None),
                _ => Lookup::Missing,
            }
        }

        fn procedure(&self, _: &str, name: &str) -> Lookup<Option<ProcInfo>> {
            match name.to_ascii_uppercase().as_str() {
                "T_COUNT" => Lookup::Found(Some(ProcInfo {
                    is_query: false,
                    takes: 0,
                    variadic: false,
                })),
                "T_BYNAME" => Lookup::Found(Some(ProcInfo {
                    is_query: true,
                    takes: 1,
                    variadic: false,
                })),
                "T_BOTH" => Lookup::Found(None),
                _ => Lookup::Missing,
            }
        }

        fn report(&self, kind: TypeErrorKind, range: &Range<usize>) {
            self.0
                .borrow_mut()
                .push(format!("{} at {}", kind.code(), range.start));
        }
    }

    fn reports(text: &str) -> Vec<String> {
        on_both(text, Some(&Mock(Default::default()))).1
    }

    #[test]
    fn every_table_column_and_procedure_of_a_statement() {
        let fine = [
            // A correlated reference reaches the enclosing query's names.
            "SELECT Name INTO :n FROM Demo.T p WHERE EXISTS (SELECT 1 FROM Demo.U u WHERE u.Title = p.Name)",
            // A trailing `ORDER BY` names the first branch's columns and aliases.
            "SELECT Name AS N FROM Demo.T UNION SELECT Name FROM Demo.U ORDER BY N",
            // A branch with `TOP` orders its own rows first (measured on 2026.2).
            "SELECT Name AS Nn FROM Demo.T UNION SELECT TOP 1 Title AS Tt FROM Demo.U ORDER BY Tt ORDER BY Nn",
            // A CTE's columns are not known, nor a view's.
            "WITH C AS (SELECT Name FROM Demo.T) SELECT Nope FROM C",
            "SELECT V.Nope FROM Demo.V",
            "SELECT Name FROM Demo.T t WHERE FOR SOME (Demo.U e) (e.Title = t.Name)",
            "INSERT INTO Demo.T (Name) SELECT Name FROM Demo.U",
            "SELECT %ID, x__classname FROM Demo.T t WHERE t.* IS NULL",
            "SELECT Demo.T_Count() FROM Demo.T",
            // A name two declarations claim is found, and checked no further.
            "SELECT Demo.T_Both(1, 2) FROM Demo.T_Both()",
            // A function without a schema may be a built-in.
            "SELECT Nope() FROM Demo.T",
            "THROUGH FOREIGN SERVER s SELECT Nope FROM Demo.Nope",
            "CREATE VIEW v AS SELECT Nope FROM Demo.Nope",
        ];
        for text in fine {
            assert_eq!(reports(text), Vec::<String>::new(), "{text}");
        }
        let wrong = [
            ("SELECT Name FROM Demo.Nope", "Demo.Nope", "A3261"),
            ("SELECT Nope FROM Demo.T", "Nope", "A7340"),
            ("SELECT p.Age FROM Demo.U p", "p.Age", "A7340"),
            (
                "SELECT Name FROM Demo.T p WHERE EXISTS (SELECT 1 FROM Demo.U u WHERE q.Name = 1)",
                "q.Name",
                "A5086",
            ),
            // A branch does not see the first branch's names; the `ORDER BY` does.
            (
                "SELECT Name FROM Demo.T UNION SELECT Age FROM Demo.U",
                "Age",
                "A7340",
            ),
            (
                "SELECT Name AS N FROM Demo.T UNION SELECT Name FROM Demo.U ORDER BY Nope",
                "Nope",
                "A7340",
            ),
            (
                "SELECT Name AS Nn FROM Demo.T UNION SELECT TOP 1 Title FROM Demo.U ORDER BY NN",
                "NN",
                "A7340",
            ),
            ("INSERT INTO Demo.T (Title) VALUES (1)", "Title", "A7340"),
            // The query feeding an `INSERT` does not see the target.
            (
                "INSERT INTO Demo.T (Name) SELECT Age FROM Demo.U",
                "Age",
                "A7340",
            ),
            (
                "SELECT Demo.T_Count(1) FROM Demo.T",
                "Demo.T_Count",
                "A1935",
            ),
            (
                "SELECT Demo.T_ByName('x') FROM Demo.T",
                "Demo.T_ByName",
                "A6418",
            ),
            ("CALL Demo.Nope()", "Demo.Nope", "A2957"),
        ];
        for (text, at, code) in wrong {
            let expected = format!("{code} at {}", text.find(at).unwrap());
            assert_eq!(reports(text), [expected], "{text}");
        }
    }

    // A context that tells no SQL names leaves open what its classes project: a name one of
    // them may claim is not contested. Nor is that of a class method, which may be abstract or
    // a generator's. Either way a call to the name is checked no further.
    #[test]
    fn a_class_outside_the_workspace_claims_a_name_only_when_sql_names_are_told() {
        use crate::bindings::{self, GuestWorkspace};
        struct Base(bool);
        impl crate::IrisContext for Base {
            fn get_cls(&self, cls: &str) -> Result<Option<bindings::ClassInfo>, String> {
                let sql_proc = bindings::Signature {
                    normal: vec![],
                    variadic: None,
                    t: None,
                    procedure_block: None,
                    sql: Some(bindings::SqlProjection {
                        procedure: true,
                        ..Default::default()
                    }),
                };
                let member = |name: &str, kind| bindings::MemberInfo {
                    doc: String::new(),
                    name: name.to_string(),
                    aliases: vec![],
                    deprecated: false,
                    final_: false,
                    kind,
                    uri: None,
                    origin: Some(cls.to_string()),
                };
                Ok((cls == "Test.Base").then(|| bindings::ClassInfo {
                    name: cls.to_string(),
                    members: vec![
                        member("Rows", bindings::MemberKind::Query(sql_proc.clone())),
                        member("Count", bindings::MemberKind::ClassMethod(sql_proc)),
                    ],
                    ..Default::default()
                }))
            }
            fn get_inc(&self, _: &str) -> Result<Option<bindings::Source>, String> {
                Ok(None)
            }
            fn get_rtn(&self, _: &str) -> Result<Option<bindings::RoutineInfo>, String> {
                Ok(None)
            }
            fn sql_names_declared(&self) -> bool {
                self.0
            }
        }
        let cases = [
            (false, "Rows", vec![]),
            (true, "Rows", vec!["A8823"]),
            (true, "Count", vec![]),
        ];
        for (told, member, expected) in cases {
            let workspace = crate::Workspace::native(Some(Box::new(Base(told))), None);
            let uri = "Sub.cls".to_string();
            let sub = format!(
                "Class Test.Sub Extends Test.Base {{\nClassMethod Own(n) [ SqlName = Sub_{member}, SqlProc ] {{\n &sql(SELECT Test.Sub_{member}(:n, 2) INTO :m)\n Write m\n}}\n}}\n"
            );
            workspace.open(uri.clone(), sub);
            let codes: Vec<String> = (workspace.diagnostics(uri).into_iter())
                .map(|diagnostic| diagnostic.code)
                .collect();
            assert_eq!(codes, expected, "SQL names told: {told}, {member}");
        }
        // A workspace method after that class method may be the class's: found, and no more.
        // After an abstract one of the workspace it is the class's, alone on the name.
        let mix = "Class Test.Mix {\nClassMethod Count(n) [ SqlProc ] {\n Write n\n}\n}\n";
        let first = "Class Test.First {\nClassMethod Count() [ Abstract ] {\n}\n}\n";
        for (other, extends, expected) in [
            (mix, "Test.Base, Test.Mix", vec![]),
            (first, "Test.First, Test.Base", vec!["A1935"]),
        ] {
            let workspace = crate::Workspace::native(Some(Box::new(Base(true))), None);
            workspace.open("Other.cls".to_string(), other.to_string());
            let sub = format!(
                "Class Test.Sub Extends ({extends}) {{\nClassMethod Run() {{\n &sql(SELECT Test.Sub_Count(1) INTO :m)\n Write m\n}}\n}}\n"
            );
            workspace.open("Sub.cls".to_string(), sub);
            let codes: Vec<String> = (workspace.diagnostics("Sub.cls".to_string()).into_iter())
                .map(|diagnostic| diagnostic.code)
                .collect();
            assert_eq!(codes, expected, "{extends}");
        }
    }

    #[test]
    fn of_two_documents_declaring_a_class_the_one_its_name_resolves_to_is_checked() {
        use crate::bindings::GuestWorkspace;
        let workspace = crate::Workspace::native(None, None);
        let class = |members: &str| format!("Class Test.Bill {{\n{members}}}\n");
        let net = "ClassMethod Net() [ SqlName = Total, SqlProc ] {}\n";
        let tax = "ClassMethod Tax() [ SqlName = Total, SqlProc ] {}\n";
        workspace.open("a.cls".to_string(), class(""));
        workspace.open("b.cls".to_string(), class(&format!("{net}{tax}")));
        for (uri, expected) in [("a.cls", vec!["A3717"]), ("b.cls", vec!["A8823", "A3717"])] {
            let codes: Vec<String> = (workspace.diagnostics(uri.to_string()).into_iter())
                .map(|diagnostic| diagnostic.code)
                .collect();
            assert_eq!(codes, expected, "{uri}");
        }
    }

    // A class may project a table when its first superclass is one nobody can see, not when
    // another is. IRIS refuses to compile either (ERROR #5373).
    #[test]
    fn a_first_superclass_nobody_can_see_may_give_a_class_a_table() {
        use crate::bindings::GuestWorkspace;
        let workspace = crate::Workspace::native(None, None);
        let noted = |header: &str| format!("Class {header} {{\nProperty Note As %String;\n}}\n");
        let read = "Class Test.Use {\nClassMethod Read() {\n &sql(SELECT Note INTO :a FROM Test.Local)\n &sql(SELECT Note INTO :b FROM Test.Late)\n Write a, b\n}\n}\n";
        for (uri, text) in [
            ("Local.cls", noted("Test.Local Extends Lib.Record")),
            ("Plain.cls", "Class Test.Plain {\n}\n".to_string()),
            (
                "Late.cls",
                noted("Test.Late Extends (Test.Plain, Lib.Record)"),
            ),
            ("Use.cls", read.to_string()),
        ] {
            workspace.open(uri.to_string(), text);
        }
        let missing: Vec<String> = (workspace.diagnostics("Use.cls".to_string()).into_iter())
            .filter(|diagnostic| diagnostic.code == "A3261")
            .map(|diagnostic| diagnostic.message)
            .collect();
        assert_eq!(
            missing,
            ["Table 'Test.Late' not found; the statement gets SQLCODE -30 when it runs"]
        );
    }

    // What nobody can see leaves a claim a maybe, which contests no other and whose calls are
    // checked no further: a first superclass (the table, for a query of the extent type; whether
    // the class is a datatype class) or a query's type. IRIS refuses each class (ERROR #5373).
    #[test]
    fn a_claim_that_rests_on_a_class_nobody_can_see_is_a_maybe() {
        use crate::bindings::GuestWorkspace;
        let extent = "Query Ext() As %ExtentSQLQuery [ SqlProc ] {\n}";
        let unseen = "Query Ext() As Lib.Rows [ SqlProc ] {\n}";
        let method = "ClassMethod Ext() [ SqlProc ] {\n}";
        for (extends, member, expected) in [
            (" Extends Lib.Record", extent, vec![]),
            (" Extends %Persistent", extent, vec!["A8823"]),
            ("", unseen, vec![]),
            (" Extends %Persistent", unseen, vec!["A8823"]),
            (" Extends Lib.Record", method, vec![]),
            (" Extends (%Persistent, Lib.Record)", method, vec!["A8823"]),
        ] {
            let workspace = crate::Workspace::native(None, None);
            let text = format!(
                "Class Test.Local{extends} {{\n{member}\nClassMethod Own(n) [ SqlName = Local_Ext, SqlProc ] {{\n &sql(SELECT Test.Local_Ext(:n, 2) INTO :m)\n Write m\n}}\n}}\n"
            );
            workspace.open("Local.cls".to_string(), text);
            let codes: Vec<String> = (workspace.diagnostics("Local.cls".to_string()).into_iter())
                .map(|diagnostic| diagnostic.code)
                .filter(|code| code != "A8061")
                .collect();
            assert_eq!(codes, expected, "{extends}, {member}");
        }
    }

    // What a class nobody can see declares is not known: a declaration after it on the way up the
    // superclasses contests no other, and a call to its name is checked no further. IRIS refuses
    // the class (ERROR #5373).
    #[test]
    fn a_declaration_after_a_superclass_nobody_can_see_claims_its_name_only_maybe() {
        use crate::bindings::GuestWorkspace;
        let base = "Class Test.Base {\nClassMethod Count(a, b) [ SqlProc ] {\n Write a, b\n}\n}\n";
        let first =
            "Class Test.First Extends Test.Base {\nClassMethod Count(a, b) [ Abstract ] {\n}\n}\n";
        let own = "ClassMethod Own(n) [ SqlName = Sub_Count, SqlProc ] {\n Write n\n}\n";
        let call = "Class Test.Use {\nClassMethod Run() {\n &sql(SELECT Test.Sub_Count(1, 2, 3) INTO :m)\n Write m\n}\n}\n";
        for (extends, expected) in [
            ("Test.Base, Lib.Unseen", ["A8823", "A1935"]),
            ("Lib.Unseen, Test.Base", ["", ""]),
            // The implementation behind an abstract override, reached again past the class.
            ("Test.First, Test.Base, Lib.Unseen", ["A8823", "A1935"]),
            ("Test.First, Lib.Unseen, Test.Base", ["", ""]),
        ] {
            for (members, uri, expected) in
                [(own, "Sub.cls", expected[0]), ("", "Use.cls", expected[1])]
            {
                let workspace = crate::Workspace::native(None, None);
                let sub = format!("Class Test.Sub Extends ({extends}) {{\n{members}}}\n");
                for (uri, text) in [("Base.cls", base), ("First.cls", first), ("Use.cls", call)] {
                    workspace.open(uri.to_string(), text.to_string());
                }
                workspace.open("Sub.cls".to_string(), sub);
                let codes: Vec<String> = (workspace.diagnostics(uri.to_string()).into_iter())
                    .map(|diagnostic| diagnostic.code)
                    .filter(|code| code != "A8061")
                    .collect();
                assert_eq!(codes.join(" "), expected, "{extends}, {uri}");
            }
        }
    }

    fn names(occurrences: &[(String, bool)]) -> Vec<&str> {
        occurrences.iter().map(|(name, _)| name.as_str()).collect()
    }

    #[test]
    fn every_role_of_a_host_variable() {
        let h = hosts_of("SELECT Name INTO :name, :o.Prop FROM T WHERE Id = :id AND Age > :a(:i)");
        assert_eq!(names(&h.reads), ["id", "a", "i"]);
        assert_eq!(names(&h.into_reads), ["o"]);
        assert_eq!(h.writes, [("name".to_string(), false)]);
        assert!(h.reads.iter().any(|(n, s)| n == "a" && *s));

        let h = hosts_of("SELECT Name %INTOLIST :list(1) FROM T");
        assert_eq!(h.writes, [("list".to_string(), true)]);

        let h = hosts_of("DECLARE C1 CURSOR FOR SELECT Name INTO :n FROM T WHERE Id = :id");
        assert_eq!(h.declares.as_deref(), Some("C1"));
        assert_eq!(names(&h.reads), ["id"]);
        assert_eq!(names(&h.writes), ["n"]);

        let h = hosts_of("FETCH C1 INTO :f");
        assert_eq!(h.fetches.as_deref(), Some("C1"));
        assert_eq!(names(&h.writes), ["f"]);
        assert!(hosts_of("OPEN C1").writes.is_empty());

        let h = hosts_of(":ret = CALL Sample.Proc(:x, :y)");
        assert_eq!(names(&h.reads), ["x", "y"]);
        assert_eq!(names(&h.writes), ["ret"]);

        let h = hosts_of("INSERT INTO T (A, B) VALUES (:a, :b + 1)");
        assert_eq!(names(&h.reads), ["a", "b"]);
        assert!(h.writes.is_empty());

        let h = hosts_of("INSERT INTO T (A) SELECT X FROM U WHERE Y = :y");
        assert_eq!(names(&h.reads), ["y"]);

        let h =
            hosts_of("UPDATE T SET A = :a, B = (SELECT MAX(X) FROM U WHERE Z = :z) WHERE Id = :id");
        assert_eq!(names(&h.reads), ["id", "a", "z"]);

        let h = hosts_of(
            "SELECT X INTO :x FROM T WHERE Y IN (SELECT Y FROM U WHERE V = :v) UNION SELECT X FROM W WHERE Q = :q",
        );
        assert_eq!(names(&h.reads), ["v", "q"]);
        assert_eq!(names(&h.writes), ["x"]);

        let h = hosts_of("WITH C AS (SELECT X FROM T WHERE Y = :y) SELECT X INTO :x FROM C");
        assert_eq!(names(&h.reads), ["y"]);
        assert_eq!(names(&h.writes), ["x"]);

        let h = hosts_of("DELETE FROM T WHERE Id = :i%Id OR Name = :r%Name");
        assert!(h.reads.is_empty());
    }

    // Every `:name` a colon scan of the text finds, the walker finds too: no node that can hold
    // a host variable is skipped.
    #[test]
    fn the_walker_reaches_every_host_variable_of_the_statements_on_disk() {
        let Ok(text) = std::fs::read_to_string("/tmp/esql-statements.json") else {
            return;
        };
        let statements: Vec<String> = serde_json::from_str(&text).unwrap();
        let (mut parsed, mut missing) = (0, vec![]);
        for (i, statement) in statements.iter().enumerate() {
            let Ok(sql) = tygr_objectscript::sql::SQL::parse(statement) else {
                continue;
            };
            parsed += 1;
            let h = analyze(&sql.desugar(), None);
            let found: Vec<&str> = h
                .reads
                .iter()
                .chain(&h.into_reads)
                .chain(&h.writes)
                .map(|(n, _)| n.as_str())
                .collect();
            for name in colon_scan(statement) {
                if !found.contains(&name.as_str()) {
                    missing.push(format!(
                        "{i}: {name} in {}",
                        &statement[..statement.len().min(80)]
                    ));
                }
            }
        }
        assert!(parsed > 0);
        assert!(missing.is_empty(), "{}", missing.join("\n"));
    }

    fn colon_scan(sql: &str) -> Vec<String> {
        let bytes = sql.as_bytes();
        let word_end = |mut j: usize| {
            while j < bytes.len()
                && (bytes[j].is_ascii_alphanumeric() || matches!(bytes[j], b'%' | b'_'))
            {
                j += 1;
            }
            j
        };
        let (mut names, mut i) = (vec![], 0);
        while i < bytes.len() {
            let c = bytes[i];
            if c == b'\'' || c == b'"' {
                i += 1 + bytes[i + 1..]
                    .iter()
                    .position(|&b| b == c)
                    .map_or(bytes.len(), |n| n + 1);
            } else if bytes[i..].starts_with(b"--") {
                i += bytes[i..]
                    .iter()
                    .position(|&b| b == b'\n')
                    .unwrap_or(bytes.len() - i);
            } else if bytes[i..].starts_with(b"/*") {
                i += sql[i..].find("*/").map_or(bytes.len() - i, |n| n + 2);
            } else if c == b':'
                && bytes
                    .get(i + 1)
                    .is_some_and(|n| n.is_ascii_alphabetic() || *n == b'%')
                && sql[..i].trim_end().as_bytes().last() != Some(&b'"')
            {
                let end = word_end(i + 1);
                let name = &sql[i + 1..end];
                if !name[1..].contains('%') {
                    names.push(name.to_string());
                }
                i = end;
                continue;
            }
            i += 1;
        }
        names
    }
}
