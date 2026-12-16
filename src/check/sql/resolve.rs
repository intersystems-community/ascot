//! The names embedded SQL uses, resolved against the classes: a table is a persistent class of
//! the schema's package, named after the class or its `SqlTableName`, or a view a class query
//! projects with `SqlView`; a column is a property under its `SqlFieldName` or its own name; a
//! stored procedure is a class method or class query with `SqlProc`, named `Class_Member` or by
//! its `SqlName`. The workspace is asked first, then IRIS.

use std::cell::{Cell, RefCell};
use std::collections::hash_map::Entry as Slot;
use std::collections::{HashMap, HashSet};

use crate::bindings::{self, Cardinality, CollectionKind, Location, MemberKind};
use crate::check::env::{Class, CodeEnv, WorkspaceEnv};
use crate::check::errors::{
    ArgCount, SqlMemberKind, SqlProcedureUse, Suggestions, TypeError, TypeErrorKind,
};
use crate::check::flow::Flow;
use crate::check::top_similar;
use crate::check::types::{ClsOrIns, Ty};
use crate::details::{ClassDetails, MemberKindSpecificDetails, MemberNs, Positions};
use crate::{DocKind, sql_schema};

use super::{ColumnRef, Frame, FromItem, Hosts, Name, Resolver, Source, Subquery, TableRef};
use tygr_objectscript::cos::CodeMode;
use tygr_objectscript::sql::SQL;
use tygr_objectscript::sql::desugar::Desugar;

#[derive(Clone)]
pub(crate) enum Lookup<T> {
    Found(T),
    Missing,
    // The IRIS environment in use may hold it under a SQL name it doesn't tell (A8172).
    Unconfirmed,
}

impl<T> Lookup<T> {
    fn map<U>(self, f: impl FnOnce(T) -> U) -> Lookup<U> {
        match self {
            Lookup::Found(found) => Lookup::Found(f(found)),
            Lookup::Missing => Lookup::Missing,
            Lookup::Unconfirmed => Lookup::Unconfirmed,
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct Columns {
    pub names: Vec<String>,
    // False when a property's `SqlFieldName` may be missing: an IRIS ancestor's, from
    // declarations without SQL names, or a class nobody can see.
    pub complete: bool,
}

#[derive(Clone)]
pub(crate) struct ProcInfo {
    pub is_query: bool,
    pub takes: usize,
    pub variadic: bool,
}

// What the workspace's classes project, by upper-cased schema and name.
#[derive(Default)]
pub(crate) struct Index {
    classes: HashMap<(String, String), Vec<String>>,
    // Several classes may claim one name; the one with a table wins at lookup.
    tables: HashMap<(String, String), Vec<Table>>,
    // An explicit `SqlName` of a stored procedure or a class query: the classes declaring it.
    procedures: HashMap<(String, String), Vec<String>>,
    // Every table or view, as declared, with its schema.
    table_names: Vec<(String, String)>,
    names: Names<Member>,
}

// The declarations taking the names of one space, by upper-cased schema and name.
struct Names<W> {
    held: HashMap<(String, String), Entry<W>>,
    // The names held, as declared, each with its schema, in the order they were given.
    order: Vec<(String, String)>,
    // Each declaration that found its name held.
    refused: Vec<((String, String), Entry<W>)>,
}

impl<W> Default for Names<W> {
    fn default() -> Self {
        Names {
            held: HashMap::new(),
            order: vec![],
            refused: vec![],
        }
    }
}

impl<W> Names<W> {
    // Gives `new` its name if that is free; otherwise keeps `new` as refused and returns the
    // entry holding the name.
    fn insert(&mut self, schema: &str, new: Entry<W>) -> Option<&Entry<W>> {
        match self.held.entry(key(schema, &new.name)) {
            Slot::Vacant(free) => {
                self.order.push((schema.to_string(), new.name.clone()));
                free.insert(new);
                None
            }
            Slot::Occupied(held) => {
                self.refused.push((held.key().clone(), new));
                Some(held.into_mut())
            }
        }
    }
}

// What the class `cls` projects under `name`.
#[derive(Clone)]
struct Entry<W> {
    cls: String,
    // As declared; SQL compares names without regard to letter case.
    name: String,
    what: W,
    // Whether it takes the name for sure, not only maybe.
    sure: bool,
    // Where a workspace document declares it.
    location: Option<Location>,
}

// A method or class query, by its name in the class that has it.
#[derive(Clone)]
enum Member {
    Procedure {
        name: String,
        is_query: bool,
        // How many arguments a call may pass; `None` where that is not known.
        takes: Option<usize>,
        variadic: bool,
    },
    // IRIS 2026.2, measured: a class query without `SqlProc` takes its name, which no other
    // declaration may then have (ERROR #5083), though SQL cannot call it.
    Query { name: String },
}

impl Member {
    fn name(&self) -> &str {
        let (Member::Procedure { name, .. } | Member::Query { name }) = self;
        name
    }

    fn is_query(&self) -> bool {
        !matches!(self, Member::Procedure { is_query: false, .. })
    }
}

// The class behind a table or a view.
#[derive(Clone)]
enum Table {
    Class(String),
    View(String),
}

#[derive(Default)]
pub(crate) struct SqlState {
    // A view's or an unknown table's columns are `None`.
    tables: HashMap<String, Lookup<Option<Columns>>>,
    // `None` where what a call may pass is not known.
    procedures: HashMap<String, Lookup<Option<ProcInfo>>>,
}

// A declaration's claim on a name of its schema.
trait Claim: Clone {
    fn cls(&self) -> &str;
    // The name as declared; SQL compares names without regard to letter case.
    fn sql_name(&self) -> &str;
}

impl Claim for Entry<Member> {
    fn cls(&self) -> &str {
        &self.cls
    }

    fn sql_name(&self) -> &str {
        &self.name
    }
}

// One claim is the procedure; of several, IRIS has at most one, and which is not known here.
fn claimed(claims: &[Entry<Member>]) -> Lookup<Option<ProcInfo>> {
    match claims {
        [only] => match &only.what {
            Member::Procedure {
                is_query,
                takes,
                variadic,
                ..
            } => Lookup::Found(takes.map(|takes| ProcInfo {
                is_query: *is_query,
                takes,
                variadic: *variadic,
            })),
            Member::Query { .. } => Lookup::Missing,
        },
        [] => Lookup::Missing,
        _ => Lookup::Found(None),
    }
}

fn key(schema: &str, name: &str) -> (String, String) {
    (schema.to_ascii_uppercase(), name.to_ascii_uppercase())
}

// `Class_Member`, a leading `%` spelled `sys_`.
fn default_procedure_name(class: &str, member: &str) -> String {
    let class = class.rsplit('.').next().unwrap_or(class);
    match member.strip_prefix('%') {
        Some(rest) => format!("{class}_sys_{rest}"),
        None => format!("{class}_{member}"),
    }
}

// The properties and relationships a class declares that SQL may see, each as IRIS tells one: none
// for a class nobody can see.
fn properties(class: &Option<Class>) -> Vec<(String, MemberKind)> {
    match class {
        Some(Class::Workspace(_, details)) => (details.members.property.iter())
            .map(|(name, m)| (name.clone(), MemberKind::from(&m.it.kind)))
            .collect(),
        Some(Class::Iris(info)) => (info.members.iter())
            .filter(|m| MemberNs::of_info(&m.kind) == MemberNs::Property)
            .map(|m| (m.name.clone(), m.kind.clone()))
            .collect(),
        Some(Class::Unknown(_)) | None => vec![],
    }
}

fn package_of(schema: &str) -> String {
    if schema.eq_ignore_ascii_case("SQLUser") {
        "User".to_string()
    } else {
        schema.replace('_', ".")
    }
}

impl<'a> WorkspaceEnv<'a> {
    fn sql_names_declared(&self) -> bool {
        self.workspace
            .iris
            .as_ref()
            .is_none_or(|iris| iris.sql_names_declared())
    }

    fn with_index<R>(&self, f: impl FnOnce(&Index) -> R) -> R {
        if self.workspace.sql_index.borrow().is_none() {
            let index = self.build_index();
            *self.workspace.sql_index.borrow_mut() = Some(index);
        }
        let index = self.workspace.sql_index.borrow();
        f(index.as_ref().expect("built above"))
    }

    // The workspace keeps the result until a class document changes: read the workspace's
    // classes and their ancestors here and nothing else.
    fn build_index(&self) -> Index {
        let (mut index, mut seen) = (Index::default(), HashSet::new());
        for (name, _) in self.workspace.class_uris() {
            self.index_class(&mut index, &mut seen, &name);
        }
        index
    }

    // A class goes in after its superclasses, as IRIS compiles them: of two declarations taking
    // one name, IRIS refuses the one it compiles second.
    fn index_class(&self, index: &mut Index, seen: &mut HashSet<String>, cls: &str) {
        let Some(Class::Workspace(_, details)) = self.resolve(cls) else {
            return;
        };
        if !seen.insert(cls.to_string()) {
            return;
        }
        for sup in &details.extends {
            self.index_class(index, seen, &self.qualify_class_name(&sup.it, Some(cls)));
        }
        let info = bindings::ClassInfo::from(&*details);
        let (package, short) = cls.rsplit_once('.').unwrap_or(("User", cls));
        let schema = sql_schema(package);
        (index.classes.entry(key(&schema, short)).or_default()).push(info.name.clone());
        for (name, is_view) in super::projected_names(&info) {
            let table = if is_view { Table::View } else { Table::Class };
            (index.tables.entry(key(&schema, name)).or_default()).push(table(info.name.clone()));
            index.table_names.push((schema.clone(), name.to_string()));
        }
        for m in &info.members {
            let is_query = matches!(m.kind, MemberKind::Query(_));
            let taken = |sql: &&bindings::SqlProjection| sql.procedure || is_query;
            let Some(sql) = super::projection(&m.kind).filter(taken) else {
                continue;
            };
            if let Some(sql_name) = &sql.name {
                (index.procedures.entry(key(&schema, sql_name)).or_default())
                    .push(info.name.clone());
            }
        }
        for member in self.sql_members(cls) {
            let name = member.name.clone();
            if index.names.insert(&schema, member).is_none()
                && let Some((short, _)) = name.split_once('_')
            {
                // A class only IRIS has may take the name as its `Class_Member`.
                let others = self.iris_members(&format!("{}.{short}", package_of(&schema)), &name);
                let refused = others.into_iter().map(|other| (key(&schema, &name), other));
                index.names.refused.extend(refused);
            }
        }
    }

    // A class with `NoExtent` has no table though its subclass has (IRIS 2026.2).
    fn projects_table(&self, cls: &str) -> Option<bool> {
        match self.resolve(cls) {
            Some(Class::Workspace(_, details)) if details.keywords.no_extent => Some(false),
            _ => (self.class_type(cls))
                .map(|class_type| class_type == Some(bindings::ClassType::Persistent)),
        }
    }

    pub(crate) fn sql_table(&self, schema: &str, table: &str) -> Lookup<Option<Columns>> {
        let cache_key = format!("{schema}.{table}").to_ascii_uppercase();
        if let Some(known) = self.sql.borrow().tables.get(&cache_key) {
            return known.clone();
        }
        let lookup = self.resolve_table(schema, table);
        self.sql
            .borrow_mut()
            .tables
            .insert(cache_key, lookup.clone());
        lookup
    }

    fn resolve_table(&self, schema: &str, table: &str) -> Lookup<Option<Columns>> {
        // A dependency on the class so named, should one open.
        self.resolve_uri(DocKind::Cls, &format!("{}.{table}", package_of(schema)));
        if let Some(found) = self.workspace_table(schema, table) {
            return Lookup::Found(self.table_columns(&found));
        }
        // `Table_Column`, the child table of an `array Of` property: IRIS lists it as a class of
        // its own, with none of its columns.
        for (i, _) in table.match_indices('_') {
            let (parent, column) = (&table[..i], &table[i + 1..]);
            if let Lookup::Found(Table::Class(cls)) = self.table_class(schema, parent)
                && let Some(column) = self.array_property(&cls, column)
            {
                let names = ["ID", parent, "element_key", &column].map(str::to_string);
                return Lookup::Found(Some(Columns {
                    names: names.to_vec(),
                    complete: true,
                }));
            }
        }
        self.iris_table(schema, table)
            .map(|found| self.table_columns(&found))
    }

    fn table_columns(&self, table: &Table) -> Option<Columns> {
        match table {
            Table::View(_) => None,
            Table::Class(cls) => Some(self.sql_columns(cls)),
        }
    }

    // The class projected as the table or view, in the workspace or on IRIS.
    fn table_class(&self, schema: &str, table: &str) -> Lookup<Table> {
        match self.workspace_table(schema, table) {
            Some(found) => Lookup::Found(found),
            None => self.iris_table(schema, table),
        }
    }

    fn workspace_table(&self, schema: &str, table: &str) -> Option<Table> {
        let candidates = self.with_index(|index| index.tables.get(&key(schema, table)).cloned());
        candidates
            .unwrap_or_default()
            .into_iter()
            .find(|candidate| match candidate {
                Table::View(cls) => self.resolve(cls).is_some(),
                Table::Class(cls) => self.projects_table(cls) != Some(false),
            })
    }

    fn iris_table(&self, schema: &str, table: &str) -> Lookup<Table> {
        let Some(iris) = self.workspace.iris.as_ref() else {
            return Lookup::Missing;
        };
        self.resolve_uri(DocKind::Cls, &crate::sql_key("table", schema, table));
        match iris.find_cls_by_sql(schema, table) {
            Ok(Some(cls)) => {
                let is_view = match self.resolve(&cls) {
                    Some(Class::Iris(info)) => super::projected_names(&info)
                        .any(|(name, is_view)| is_view && name.eq_ignore_ascii_case(table)),
                    _ => false,
                };
                if is_view {
                    Lookup::Found(Table::View(cls))
                } else if self.projects_table(&cls) != Some(false) {
                    Lookup::Found(Table::Class(cls))
                } else {
                    Lookup::Missing
                }
            }
            Ok(None) => Lookup::Missing,
            Err(_) => Lookup::Unconfirmed,
        }
    }

    // The column name of the `array Of` property of `cls` projected as `column`.
    fn array_property(&self, cls: &str, column: &str) -> Option<String> {
        self.ancestry(cls).find_map(|(_, class)| {
            (properties(&class).into_iter()).find_map(|(name, kind)| match kind {
                MemberKind::Property(p) if p.collection == Some(CollectionKind::Array) => {
                    let own = p.sql_field_name.unwrap_or(name);
                    own.eq_ignore_ascii_case(column).then_some(own)
                }
                _ => None,
            })
        })
    }

    fn sql_columns(&self, cls: &str) -> Columns {
        let (mut columns, row_id) = self.property_columns(cls, 0);
        columns
            .names
            .push(row_id.unwrap_or_else(|| "ID".to_string()));
        columns
    }

    // A multidimensional or `array Of` property and the `many`/`children` side of a relationship
    // have no column; a serial property's fields come along as `Property_Field`, a relationship's
    // never (IRIS 2026.2: SQLCODE -29).
    fn property_columns(&self, cls: &str, depth: usize) -> (Columns, Option<String>) {
        let mut columns = Columns {
            names: vec![],
            complete: true,
        };
        let mut row_id = None;
        for (name, class) in self.ancestry(cls) {
            let (own_row_id, in_workspace) = match &class {
                Some(Class::Workspace(_, details)) => (&details.keywords.sql_row_id_name, true),
                Some(Class::Iris(info)) => (&info.sql_row_id_name, false),
                Some(Class::Unknown(_)) => {
                    columns.complete = false;
                    continue;
                }
                None => continue,
            };
            row_id = row_id.or(own_row_id.clone());
            let declared = in_workspace || self.sql_names_declared();
            for (property, kind) in properties(&class) {
                let (sql_field_name, embedded) = match kind {
                    MemberKind::Property(p)
                        if !p.multidimensional && p.collection != Some(CollectionKind::Array) =>
                    {
                        if !declared && !property.starts_with('%') {
                            columns.complete = false;
                        }
                        (p.sql_field_name, p.t.filter(|_| p.collection.is_none()))
                    }
                    MemberKind::Relationship(r)
                        if matches!(
                            r.cardinality,
                            Some(Cardinality::One | Cardinality::Parent)
                        ) =>
                    {
                        columns.complete &= declared;
                        (r.sql_field_name, None)
                    }
                    _ => continue,
                };
                let column = sql_field_name.unwrap_or(property);
                if let Some(t) = embedded {
                    self.embedded_columns(&t, &name, &column, &mut columns, depth);
                }
                columns.names.push(column);
            }
        }
        (columns, row_id)
    }

    fn embedded_columns(
        &self,
        ty: &str,
        context: &str,
        prefix: &str,
        columns: &mut Columns,
        depth: usize,
    ) {
        if depth > 3 {
            return;
        }
        let ty = Ty::from(ty);
        let Ty::OREF(ClsOrIns::Ins(c)) = &ty else {
            return;
        };
        let class = self.qualify_class_name(&c.name, Some(context));
        // A class nobody can see may be serial too.
        if !(self.class_type(&class)).is_none_or(|ty| ty == Some(bindings::ClassType::Serial)) {
            return;
        }
        let (inner, _) = self.property_columns(&class, depth + 1);
        columns.complete &= inner.complete;
        for field in inner.names {
            columns.names.push(format!("{prefix}_{field}"));
        }
    }

    // The tables, or the stored procedures, the workspace's classes project, each with its schema:
    // what a name that is not found may have been meant to be.
    pub(crate) fn sql_names(&self, procedures: bool) -> Vec<(String, String)> {
        self.resolve_uri(DocKind::Cls, crate::SQL_NAMES);
        let names = self.with_index(|index| match procedures {
            true => index.names.order.clone(),
            false => index.table_names.clone(),
        });
        let found = |(schema, name): &(String, String)| match procedures {
            true => matches!(self.sql_procedure(schema, name), Lookup::Found(_)),
            false => matches!(self.sql_table(schema, name), Lookup::Found(_)),
        };
        names.into_iter().filter(found).collect()
    }

    pub(crate) fn sql_procedure(&self, schema: &str, name: &str) -> Lookup<Option<ProcInfo>> {
        let cache_key = format!("{schema}.{name}").to_ascii_uppercase();
        if let Some(known) = self.sql.borrow().procedures.get(&cache_key) {
            return known.clone();
        }
        let lookup = self.resolve_procedure(schema, name);
        self.sql
            .borrow_mut()
            .procedures
            .insert(cache_key, lookup.clone());
        lookup
    }

    fn resolve_procedure(&self, schema: &str, name: &str) -> Lookup<Option<ProcInfo>> {
        self.resolve_uri(DocKind::Cls, crate::SQL_NAMES);
        let key = key(schema, name);
        let mut claims = self.with_index(|index| {
            let refused = (index.names.refused.iter()).filter(|(refused, _)| *refused == key);
            let held = index.names.held.get(&key).into_iter();
            Vec::from_iter(held.chain(refused.map(|(_, entry)| entry)).cloned())
        });
        // On IRIS, `Class_Member` of the class before the first underscore.
        if let (true, Some((short, _))) = (claims.is_empty(), name.split_once('_')) {
            claims = self.iris_members(&format!("{}.{short}", package_of(schema)), name);
        }
        if !claims.is_empty() {
            return claimed(&claims);
        }
        let Some(iris) = self.workspace.iris.as_ref() else {
            return Lookup::Missing;
        };
        self.resolve_uri(DocKind::Cls, &crate::sql_key("proc", schema, name));
        match iris.find_sql_proc(schema, name) {
            Ok(Some(cls)) => claimed(&self.iris_members(&cls, name)),
            Ok(None) => Lookup::Missing,
            Err(_) => Lookup::Unconfirmed,
        }
    }

    // What `cls` has that takes the stored procedure name, unless the workspace declares the
    // class: the index has those.
    fn iris_members(&self, cls: &str, name: &str) -> Vec<Entry<Member>> {
        if matches!(self.resolve(cls), Some(Class::Workspace(..))) {
            vec![]
        } else {
            self.claims_in(cls, name)
        }
    }

    // Every declaration that may take the stored procedure name `schema.name`, by class name: a
    // workspace class's `SqlName`, or `Class_Member` of the class before the first underscore,
    // in the workspace or on IRIS. Not those of the class `but`, which the caller has.
    fn claims(&self, schema: &str, name: &str, but: Option<&str>) -> Vec<Entry<Member>> {
        let mut classes = self.with_index(|index| {
            let declaring = index.procedures.get(&key(schema, name));
            let mut classes = declaring.cloned().unwrap_or_default();
            if let Some((short, _)) = name.split_once('_') {
                match index.classes.get(&key(schema, short)) {
                    Some(named) => classes.extend(named.iter().cloned()),
                    None => classes.push(format!("{}.{short}", package_of(schema))),
                }
            }
            classes
        });
        classes.sort();
        classes.dedup();
        (classes.iter())
            .filter(|cls| Some(cls.as_str()) != but)
            .flat_map(|cls| self.claims_in(cls, name))
            .collect()
    }

    fn claims_in(&self, cls: &str, name: &str) -> Vec<Entry<Member>> {
        let mut members = self.sql_members(cls);
        members.retain(|member| member.name.eq_ignore_ascii_case(name));
        members
    }

    // The methods `cls` has that may be stored procedures and its class queries, each
    // ancestor's, then its own in source order. A `SqlName` applies to the class declaring it; a
    // subclass projects the member as `Subclass_Member` again.
    fn sql_members(&self, cls: &str) -> Vec<Entry<Member>> {
        // IRIS 2026.2 projects no stored procedure of a datatype class.
        let class_type = self.class_type(cls);
        if class_type == Some(Some(bindings::ClassType::Datatype)) {
            return vec![];
        }
        let declared = self.sql_names_declared();
        let sql_name = |origin: &str, name: &str, sql: &Option<bindings::SqlProjection>| {
            (sql.as_ref().and_then(|sql| sql.name.as_deref()))
                .filter(|_| origin == cls)
                .map_or_else(|| default_procedure_name(cls, name), str::to_string)
        };
        let classes: Vec<_> = self.ancestry(cls).collect();
        // `unseen`: `cls` has a superclass nobody can see; `passed`: the walk below is past one.
        let unseen =
            (classes.iter()).any(|(_, class)| matches!(class, None | Some(Class::Unknown(_))));
        let passed = Cell::new(false);
        // The names of which a later declaration may be the one `cls` has: after a client method
        // or one IRIS declares, whose `Abstract` is not told, and past a class nobody can see.
        let open = RefCell::new(HashSet::new());
        // Of each name `cls` has the first declaration met; in place of an abstract method it
        // inherits, the implementation of the class kept here until that is met.
        let mut awaited: HashMap<(bool, &str), Option<String>> = HashMap::new();
        let mut has = |key, origin: &str, is_abstract| match awaited.entry(key) {
            Slot::Vacant(first) => {
                let other = (is_abstract && origin != cls)
                    .then(|| self.implemented(cls, key.1))
                    .flatten();
                if passed.get() || other == Some(None) {
                    open.borrow_mut().insert(key);
                }
                first.insert(other.flatten()).is_none()
            }
            Slot::Occupied(mut from) => {
                from.get().as_deref() == Some(origin) && from.insert(None).is_some()
            }
        };
        let (mut members, mut own) = (vec![], 0);
        for (origin, class) in &classes {
            match class {
                Some(Class::Workspace(uri, details)) => {
                    for m in details.members.in_order() {
                        let (is_query, takes, variadic, sql, sure, ty) = match &m.kind {
                            // IRIS 2026.2 refuses `SqlProc` on an instance method (ERROR #5310)
                            // and projects nothing for an abstract method.
                            MemberKindSpecificDetails::MethodOrClassMethod(method)
                                if method.is_abstract || !method.is_class_method =>
                            {
                                has((false, m.name.it.as_str()), origin, method.is_abstract);
                                continue;
                            }
                            MemberKindSpecificDetails::MethodOrClassMethod(method) => (
                                false,
                                method.normal_args.len(),
                                method.variadic_arg.is_some(),
                                &method.sql,
                                // IRIS projects nothing where a generator writes no code.
                                !matches!(
                                    method.mode,
                                    Some(CodeMode::ObjectGenerator(_) | CodeMode::Generator(_))
                                ),
                                None,
                            ),
                            MemberKindSpecificDetails::Query {
                                normal_args,
                                variadic_arg,
                                ty,
                                sql,
                            } => (
                                true,
                                normal_args.len(),
                                variadic_arg.is_some(),
                                sql,
                                true,
                                ty.as_ref(),
                            ),
                            // IRIS 2026.2: unless abstract, it hides a later superclass's method.
                            MemberKindSpecificDetails::ClientMethod => {
                                let key = (false, m.name.it.as_str());
                                if has(key, origin, false) {
                                    open.borrow_mut().insert(key);
                                }
                                continue;
                            }
                            _ => continue,
                        };
                        let key = (is_query, m.name.it.as_str());
                        let had = has(key, origin, false);
                        let maybe = open.borrow().contains(&key);
                        let procedure = sql.as_ref().is_some_and(|sql| sql.procedure);
                        if !(had || maybe) || !(procedure || is_query) {
                            continue;
                        }
                        let projected = self.projects_query(cls, ty, origin);
                        if projected == Some(false) {
                            continue;
                        }
                        let sure = sure && !maybe && projected.is_some() && class_type.is_some();
                        let name = m.name.it.clone();
                        members.push(Entry {
                            cls: cls.to_string(),
                            name: sql_name(origin, &m.name.it, sql),
                            what: if procedure {
                                Member::Procedure {
                                    name,
                                    is_query,
                                    takes: sure.then_some(takes),
                                    variadic,
                                }
                            } else {
                                Member::Query { name }
                            },
                            sure,
                            location: Some(Location::new(uri.clone(), m.name.range)),
                        });
                    }
                }
                Some(Class::Iris(info)) => {
                    let start = members.len();
                    for m in &info.members {
                        let (sig, is_query) = match &m.kind {
                            MemberKind::Method(sig)
                            | MemberKind::ClassMethod(sig)
                            | MemberKind::ClientMethod(sig) => (sig, false),
                            MemberKind::Query(sig) => (sig, true),
                            _ => continue,
                        };
                        let procedure = match &m.kind {
                            MemberKind::Method(_) | MemberKind::ClientMethod(_) => Some(false),
                            _ if declared => Some(sig.sql.as_ref().is_some_and(|s| s.procedure)),
                            _ => None,
                        };
                        let key = (is_query, m.name.as_str());
                        let mine = has(key, origin, false) || open.borrow().contains(&key);
                        if mine && !is_query {
                            open.borrow_mut().insert(key);
                        }
                        if !mine || (procedure == Some(false) && !is_query) {
                            continue;
                        }
                        let ty = sig.t.as_deref().filter(|_| is_query).map(Ty::from);
                        let projected = self.projects_query(cls, ty.as_ref(), origin);
                        if projected == Some(false) {
                            continue;
                        }
                        let name = m.name.clone();
                        members.push(Entry {
                            cls: cls.to_string(),
                            name: sql_name(origin, &m.name, &sig.sql),
                            what: if procedure == Some(false) {
                                Member::Query { name }
                            } else {
                                Member::Procedure {
                                    name,
                                    is_query,
                                    // Not `passed`: IRIS may reach the unseen class before this
                                    // one.
                                    takes: (!unseen).then_some(sig.normal.len()),
                                    variadic: sig.variadic.is_some(),
                                }
                            },
                            // IRIS's declarations do not tell an abstract or generated method.
                            sure: declared
                                && is_query
                                && projected.is_some()
                                && !open.borrow().contains(&key),
                            location: None,
                        });
                    }
                    // A live instance lists a class's members in no fixed order.
                    members[start..].sort_by_key(|member| {
                        (member.what.is_query(), member.what.name().to_string())
                    });
                }
                Some(Class::Unknown(_)) | None => passed.set(true),
            }
            if origin == cls {
                own = members.len();
            }
        }
        members.rotate_left(own);
        members
    }

    // IRIS 2026.2 projects a class query whose type is `%ExtentSQLQuery` or a subclass of it, as
    // the `Extent` a persistent class inherits, only for a class with a table: whether `cls`
    // projects one of type `ty` that `origin` declares, `None` where that is not known.
    fn projects_query(&self, cls: &str, ty: Option<&Ty>, origin: &str) -> Option<bool> {
        let Some(Ty::OREF(ClsOrIns::Ins(ty))) = ty else {
            return Some(true);
        };
        let mut unseen = false;
        let extent = (self.ancestry(&self.qualify_class_name(&ty.name, Some(origin)))).any(
            |(name, class)| {
                unseen |= matches!(class, None | Some(Class::Unknown(_)));
                name == "%Library.ExtentSQLQuery"
            },
        );
        // A type nobody can see may be such a subclass.
        match self.projects_table(cls) {
            table if extent => table,
            Some(true) => Some(true),
            _ => (!unseen).then_some(true),
        }
    }

    // IRIS 2026.2: of a method it does not declare, a class has the first declaration that is
    // not abstract, else the first, going up its superclasses in order and not above a class
    // that declares the method. The class of that first one, `Some(None)` where it is not known.
    fn implemented(&self, cls: &str, method: &str) -> Option<Option<String>> {
        let is_abstract = |class: &Option<Class>| match class {
            Some(Class::Workspace(_, details)) => {
                match details.members.method.get(method).map(|m| &m.kind) {
                    Some(MemberKindSpecificDetails::MethodOrClassMethod(m)) => {
                        Some(Some(m.is_abstract))
                    }
                    Some(MemberKindSpecificDetails::ClientMethod) => Some(None),
                    _ => None,
                }
            }
            Some(Class::Iris(info)) => (info.members.iter())
                .filter(|m| MemberNs::of_info(&m.kind) == MemberNs::Method)
                .any(|m| m.name == method)
                .then_some(None),
            Some(Class::Unknown(_)) | None => Some(None),
        };
        (self.ancestry_up_to(cls, |class| is_abstract(class).is_some())).find_map(
            |(origin, class)| match is_abstract(&class)? {
                Some(true) => None,
                known => Some(known.map(|_| origin)),
            },
        )
    }

    // Each of `mine`, the claims of `cls` in the order they count, that another contests, with
    // that other: an earlier one of `mine` on its name, else the first of another class that
    // `all` gives for the name. Not of a subclass: IRIS compiles `cls` and refuses the subclass.
    fn contested<'c, C: Claim>(
        &self,
        cls: &str,
        mine: &'c [C],
        all: impl Fn(&str) -> Vec<C>,
    ) -> Vec<(&'c C, C)> {
        let (mut contested, mut first) = (vec![], HashMap::new());
        for (i, claim) in mine.iter().enumerate() {
            let earlier = *(first.entry(claim.sql_name().to_ascii_uppercase())).or_insert(i);
            let inherits = |other: &C| self.ancestry(other.cls()).any(|(name, _)| name == cls);
            let other = (mine[..i].get(earlier).cloned()).or_else(|| {
                all(claim.sql_name())
                    .into_iter()
                    .find(|other| !inherits(other))
            });
            contested.extend(other.map(|other| (claim, other)));
        }
        contested
    }

    // The stored procedures of the class that another declaration projects too: inherited ones
    // first, then its own in source order, each marked at its name where `uri` declares it,
    // else at the class's.
    pub(crate) fn duplicated_procedures(&self, cls: &ClassDetails, uri: &str) -> Vec<TypeError> {
        let name = &cls.name.it;
        // Of two documents declaring the class, the name resolves to one: that one is checked.
        if self.resolve_uri(DocKind::Cls, name).as_deref() != Some(uri) {
            return vec![];
        }
        let sure = |mut claims: Vec<Entry<Member>>| {
            claims.retain(|claim| claim.sure);
            claims
        };
        let mine = sure(self.sql_members(name));
        let schema = sql_schema(name.rsplit_once('.').map_or("User", |(package, _)| package));
        let all = |sql_name: &str| sure(self.claims(&schema, sql_name, Some(name)));
        (self.contested(name, &mine, all).into_iter())
            .map(|(claim, other)| {
                let here = (claim.location.as_ref()).filter(|location| location.uri == uri);
                TypeError::sql_procedure_name_duplicated(
                    here.map_or(cls.name.range, |location| location.range),
                    format!("{schema}.{}", claim.name),
                    if other.what.is_query() {
                        SqlMemberKind::Query
                    } else {
                        SqlMemberKind::Method
                    },
                    format!("{}.{}", other.cls, other.what.name()),
                    other.location,
                )
            })
            .collect()
    }
}

// `schema.name` as written; an unqualified name is in one of the resolver's schemas.
fn qualified(check: &dyn Resolver, parts: &[String], at: usize) -> Option<(Vec<String>, String)> {
    match parts {
        [name] => Some((check.schemas(at), name.clone())),
        [schema, name] => Some((vec![schema.clone()], name.clone())),
        _ => None,
    }
}

fn search<T>(schemas: &[String], lookup: impl Fn(&str) -> Lookup<T>) -> Lookup<T> {
    let mut answer = Lookup::Missing;
    for schema in schemas {
        match lookup(schema) {
            Lookup::Missing => {}
            Lookup::Unconfirmed => answer = Lookup::Unconfirmed,
            found => return found,
        }
    }
    answer
}

// Whether the label names the table: its alias when it has one, else its name's last parts.
pub(super) fn labeled(table: &TableRef, label: &[String]) -> bool {
    match (&table.alias, &table.source) {
        (Some(alias), _) => matches!(label, [only] if only.eq_ignore_ascii_case(alias)),
        (None, Source::Table(name)) => {
            label.len() <= name.parts.len()
                && (name.parts[name.parts.len() - label.len()..].iter())
                    .zip(label)
                    .all(|(part, written)| part.eq_ignore_ascii_case(written))
        }
        (None, _) => false,
    }
}

// `%ID` and the other `%` pseudo-columns, and the class name column every table has.
fn pseudo_column(name: &str) -> bool {
    name.starts_with('%') || name.eq_ignore_ascii_case("x__classname")
}

// A path takes schemas and replaces the one before it; `#import`s add up (IRIS 2026.2).
fn directive_schemas(text: &str, own: &str) -> (Vec<String>, Vec<String>) {
    let is = |word: Option<&str>, name| word.is_some_and(|w| w.eq_ignore_ascii_case(name));
    let (mut path, mut imports) = (vec![], vec![]);
    for line in text.lines() {
        let mut words = line.split([' ', '\t', '=', ',']).filter(|w| !w.is_empty());
        let first = words.next();
        if is(first, "#import") {
            imports.extend(words.map(sql_schema));
        } else if is(first, "#sqlcompile") && is(words.next(), "path") {
            path = (words.flat_map(|word| match word.to_ascii_uppercase().as_str() {
                "CURRENT_PATH" => path.clone(),
                "CURRENT_SCHEMA" => vec![own.to_string()],
                "DEFAULT_SCHEMA" => vec!["SQLUser".to_string()],
                _ => vec![word.to_string()],
            }))
            .collect();
        }
    }
    (path, imports)
}

struct Checker<'c, 'a> {
    code: &'c CodeEnv<'a>,
    flow: &'c Flow<'a>,
}

impl Resolver for Checker<'_, '_> {
    // IRIS 2026.2 searches a `#sqlcompile path`'s schemas, then the class's package's with those
    // of its `Import`s and `#import`s: not `SQLUser` after them, nor a parent package's schema,
    // whatever `SqlSchemaName` the class has. For a routine, its `#import`s', else `SQLUser`.
    fn schemas(&self, at: usize) -> Vec<String> {
        let own = match self.code.this() {
            Ok(this) => sql_schema(this.name().rsplit_once('.').map_or("User", |(p, _)| p)),
            Err(_) => "SQLUser".to_string(),
        };
        let (mut schemas, mut imports) = directive_schemas(self.code.expanded_before(at), &own);
        if let Ok(this) = self.code.this() {
            imports.extend(self.code.imports(this.name()).iter().map(|p| sql_schema(p)));
            schemas.push(own);
        } else if imports.is_empty() {
            schemas.push(own);
        }
        schemas.extend(imports);
        schemas
    }

    fn table(&self, schema: &str, table: &str) -> Lookup<Option<Columns>> {
        self.code.sql_table(schema, table)
    }

    fn procedure(&self, schema: &str, name: &str) -> Lookup<Option<ProcInfo>> {
        self.code.sql_procedure(schema, name)
    }

    fn names(&self, procedures: bool) -> Vec<(String, String)> {
        self.code.sql_names(procedures)
    }

    fn report(&self, kind: TypeErrorKind, range: &std::ops::Range<usize>) {
        self.report_at(kind, range, &[])
    }

    fn report_at(
        &self,
        kind: TypeErrorKind,
        range: &std::ops::Range<usize>,
        subqueries: &[Subquery],
    ) {
        let span = |at: &std::ops::Range<usize>| self.code.span(at.start, at.end);
        let mut error = kind.at(span(range));
        let related = |(at, label): &Subquery| bindings::DiagnosticRelatedInformation {
            location: Location::new(self.code.uri().to_string(), span(at)),
            message: match label {
                Some(label) => format!("The subquery `{label}`"),
                None => "The subquery".to_string(),
            },
        };
        error.related_information = subqueries.iter().map(related).collect();
        self.flow.add_soft_diagnostic(error.into())
    }
}

pub(in crate::check) fn check(code: &CodeEnv<'_>, flow: &mut Flow<'_>, statement: &SQL) -> Hosts {
    super::analyze(&statement.clone().desugar(), Some(&Checker { code, flow }))
}

// The nearest of the workspace's tables or stored procedures to a name that is not found: of the
// schemas searched for a bare name, of every schema, each with its schema, for a qualified one.
fn nearest(check: &dyn Resolver, name: &Name, schemas: &[String], procedures: bool) -> Suggestions {
    let qualified = name.parts.len() > 1;
    let searched = |schema: &String| schemas.iter().any(|s| s.eq_ignore_ascii_case(schema));
    let candidates: Vec<String> = (check.names(procedures).into_iter())
        .filter(|(schema, _)| qualified || searched(schema))
        .map(|(schema, name)| match qualified {
            true => format!("{schema}.{name}"),
            false => name,
        })
        .collect();
    let written = name.parts.join(".");
    Suggestions(top_similar(
        &written,
        candidates.iter().map(String::as_str),
        5,
    ))
}

// A table's columns when they are known: not a view's, or a table nobody has, which is reported
// here.
pub(super) fn table(check: &dyn Resolver, name: &Name) -> Option<Columns> {
    let (schemas, table) = qualified(check, &name.parts, name.range.start)?;
    let written = name.parts.join(".");
    match search(&schemas, |schema| check.table(schema, &table)) {
        Lookup::Found(columns) => columns,
        Lookup::Missing => {
            let suggestions = nearest(check, name, &schemas, false);
            let kind = TypeErrorKind::SqlTableNotFound {
                table: written,
                suggestions,
            };
            check.report(kind, &name.range);
            None
        }
        Lookup::Unconfirmed => {
            let what = format!("the table '{written}'");
            check.report(TypeErrorKind::SqlUnconfirmed { what }, &name.range);
            None
        }
    }
}

pub(super) fn call(check: &dyn Resolver, name: &Name, args: usize, used: SqlProcedureUse) {
    let Some((mut schemas, procedure)) = qualified(check, &name.parts, name.range.start) else {
        return;
    };
    // A function without a schema may be a built-in the grammar doesn't list.
    if used == SqlProcedureUse::Function && name.parts.len() < 2 {
        return;
    }
    let written = name.parts.join(".");
    let one_schema = (schemas.iter()).all(|schema| schema.eq_ignore_ascii_case(&schemas[0]));
    if used == SqlProcedureUse::Table && !one_schema {
        schemas.clear();
    }
    // IRIS 2026.2 tries a `CALL` in the path's schemas and one more; here, in all of them.
    let kind = match search(&schemas, |schema| check.procedure(schema, &procedure)) {
        Lookup::Missing => TypeErrorKind::SqlProcedureNotFound {
            name: written,
            used,
            suggestions: nearest(check, name, &schemas, true),
        },
        Lookup::Unconfirmed => TypeErrorKind::SqlUnconfirmed {
            what: format!("the {used} '{written}'"),
        },
        Lookup::Found(None) => return,
        Lookup::Found(Some(procedure)) => match (procedure.is_query, used) {
            (true, SqlProcedureUse::Function) | (false, SqlProcedureUse::Table) => {
                TypeErrorKind::SqlProcedureMisused {
                    name: written,
                    actual: if procedure.is_query {
                        SqlMemberKind::Query
                    } else {
                        SqlMemberKind::Method
                    },
                    used,
                }
            }
            _ if args > procedure.takes && !procedure.variadic => {
                TypeErrorKind::SqlTooManyArguments {
                    name: written,
                    takes: ArgCount(procedure.takes),
                }
            }
            _ => return,
        },
    };
    check.report(kind, &name.range);
}

// The issue with a column and the subqueries its message names: a label naming no table in
// scope, or a field that no table it may be of has, the innermost frame's tables first, where
// every table's columns are known.
pub(super) fn column_issue(
    frames: &[Frame],
    column: &ColumnRef,
) -> Option<(TypeErrorKind, Vec<Subquery>)> {
    // A statement's frame holds its first branch's names for the trailing `ORDER BY`, which is
    // checked in it; a branch under it does not see them.
    let frames: Vec<&Frame> = (frames.iter().rev().enumerate())
        .filter(|(i, frame)| *i == 0 || !frame.branches)
        .map(|(_, frame)| frame)
        .collect();
    if frames.iter().all(|frame| frame.tables.is_empty()) {
        return None;
    }
    let label = column.qualifier.join(".");
    // The tables it may be of, the nearest first: the labelled one, else each frame's, which
    // its select aliases stand beside.
    let scopes: Vec<(&[FromItem], &[String])> = if column.qualifier.is_empty() {
        (frames.iter())
            .map(|frame| (&frame.tables[..], &frame.aliases[..]))
            .collect()
    } else {
        let labeled = |(table, _): &&FromItem| labeled(table, &column.qualifier);
        match frames.iter().flat_map(|frame| &frame.tables).find(labeled) {
            Some(table) => vec![(std::slice::from_ref(table), &[])],
            None => return Some((TypeErrorKind::SqlLabelNotFound { label }, vec![])),
        }
    };
    let name = column.name.as_ref().filter(|name| !pseudo_column(name))?;
    let text = |tables: &[FromItem]| match column.qualifier.is_empty() {
        true => tables_text(tables),
        false => label.clone(),
    };
    let issue = |kind, tables: &[FromItem]| {
        let subquery = |(table, _): &FromItem| match &table.source {
            Source::Subquery(at) => Some((at.clone(), table.alias.clone())),
            _ => None,
        };
        Some((kind, tables.iter().filter_map(subquery).collect()))
    };
    for &(tables, aliases) in &scopes {
        let columns = || tables.iter().map(|(_, columns)| columns.as_ref());
        let has = |columns: &Columns| (columns.names.iter()).any(|c| c.eq_ignore_ascii_case(name));
        if aliases.iter().any(|alias| alias.eq_ignore_ascii_case(name))
            || columns().any(|columns| columns.is_none_or(has))
        {
            return None;
        }
        if columns().flatten().any(|columns| !columns.complete) {
            let what = format!("the field '{name}' in {}", text(tables));
            return issue(TypeErrorKind::SqlUnconfirmed { what }, tables);
        }
    }
    let columns = (scopes.iter().flat_map(|(tables, _)| *tables))
        .filter_map(|(_, columns)| columns.as_ref())
        .flat_map(|columns| columns.names.iter().map(String::as_str));
    let field = TypeErrorKind::SqlFieldNotFound {
        field: match column.qualifier.is_empty() {
            true => name.clone(),
            false => format!("{label}.{name}"),
        },
        tables: text(scopes[0].0),
        suggestions: Suggestions(top_similar(name, columns, 5)),
    };
    // A query without a `FROM` is named with no table and points at the nearest query's.
    let nearest = (scopes.iter()).find_map(|&(tables, _)| Some(tables).filter(|t| !t.is_empty()));
    issue(field, nearest.unwrap_or_default())
}

fn tables_text(tables: &[FromItem]) -> String {
    let names: Vec<String> = (tables.iter())
        .map(|(table, _)| match &table.source {
            Source::Table(name) => name.parts.join("."),
            // A subquery goes by its alias.
            _ => table.alias.clone().unwrap_or("a subquery".to_string()),
        })
        .collect();
    names.join(", ")
}
