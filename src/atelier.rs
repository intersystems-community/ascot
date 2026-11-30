//! `Atelier`, the two Atelier REST API requests, and `AtelierContext`, the cached
//! `IrisContext` ascot makes out of them: the `%Dictionary` queries behind `get_cls`, and the
//! parsing behind `get_rtn`. ascot's own `Atelier` is `RawAtelier` (native only).
//!
//! A native build (`ascot analyze`, `lsp`, `mcp`) holds an answer for `CACHE_TTL` and validates
//! nothing. The wasm build has no clock: each call that reads a check is one request, in which
//! `IrisContext::changed` asks the server, once, whether what the check took of it has changed.

use std::collections::{BTreeSet, HashMap};
use std::ops::Deref;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::Value;
use tygr::{Grammar, Parse, Prefix, Print, Raw, StringEq, StringOf1};
use tygr_objectscript::cos::VecSep;

use crate::IrisContext;
use crate::bindings::{
    Cardinality, ClassInfo, CollectionKind, Doc, DocText, IndexInfo, IndexKey, IndexSubscript,
    MemberInfo, MemberKind, NormalArg, ParameterInfo, PropertyInfo, RefMode, RelationshipInfo,
    RoutineInfo, Signature, Source, SqlProjection, VariadicArg,
};
use crate::check::types::{quoted, unquoted};
use crate::cos::{self, LocalVariableName, OSString, Space, Type};
use crate::{DocKind, Name};

const CACHE_TTL: Duration = Duration::from_secs(60 * 60);

// The classes one query asks the `TimeChanged` of. `/action/query` takes 380 `?` arguments and
// fails with <STACK> at 381: measured on IRIS 2026.2 only.
const CLASSES_PER_QUERY: usize = 300;

// When an answer was given or confirmed: natively the time, from which it stands for
// `CACHE_TTL`; where what is held is validated, the request, which asks about it no more.
#[derive(Clone, Copy)]
enum Asked {
    At(Instant),
    In(u64),
}

// An answer, and the version the server gave with it, if it gives one. Where what is held is
// validated, a lookup that failed is held as its answer too, to be asked about again.
#[derive(Clone)]
struct Held<A> {
    answer: A,
    version: String,
    asked: Asked,
}

type Cache<A> = Mutex<HashMap<String, Held<A>>>;

// A SQL name's class, with the question that is asked again to validate it.
#[derive(Clone)]
struct SqlClass {
    class: Result<Option<String>, String>,
    queries: [&'static str; 2],
    schema: String,
    name: String,
}

// The same answer, however the question spelled the name's case.
impl PartialEq for SqlClass {
    fn eq(&self, other: &Self) -> bool {
        self.class == other.class
    }
}

// A document's name and the version of its text.
type DocVersion = (String, String);

// The document a routine's labels were read from, and the labels.
type ReadRoutine = (Option<DocVersion>, Option<RoutineInfo>);

fn doc_basename(doc: &str) -> String {
    doc.rsplit_once('.')
        .map_or(doc, |(name, _)| name)
        .to_string()
}

/// The two Atelier REST API requests the lookups are made of, for a host with its own connection.
/// Each answer is the server's at the time of the call: `AtelierContext` holds what it learned.
pub trait Atelier: Send + Sync {
    /// The rows of `/action/query` as a JSON array, each an object keyed by column name.
    fn query(&self, sql: &str, params: &[&str]) -> Result<String, String>;
    /// The document `/doc/{name}`: its text and Atelier's `ts` as its version; `Doc::Unchanged`
    /// when it still is `version`, what `Doc::Content` last answered for it; `Doc::Absent` when
    /// there is no such document, or no longer.
    fn get_doc(&self, name: &str, version: Option<&str>) -> Result<Doc, String>;
    /// The uri the host opens the document under, if it has one.
    fn doc_uri(&self, _name: &str) -> Option<String> {
        None
    }
}

#[cfg(target_arch = "wasm32")]
impl Atelier for crate::bindings::Atelier {
    fn query(&self, sql: &str, params: &[&str]) -> Result<String, String> {
        let params: Vec<String> = params.iter().map(|param| param.to_string()).collect();
        crate::bindings::Atelier::query(self, sql, &params)
    }

    fn get_doc(&self, name: &str, version: Option<&str>) -> Result<Doc, String> {
        crate::bindings::Atelier::get_doc(self, name, version)
    }

    fn doc_uri(&self, name: &str) -> Option<String> {
        crate::bindings::Atelier::doc_uri(self, name)
    }
}

/// The `IrisContext` that looks code up through an `Atelier`, caching what it finds: for an hour
/// natively, and in the wasm build to the next call that reads a check, which validates it. It
/// reports a change once, so it serves one workspace.
pub struct AtelierContext {
    atelier: Box<dyn Atelier>,
    // Set once the instance has answered that `%Dictionary.CompiledIndex` has no `_Deferred`
    // column. For IRIS 2025.1, the last release without deferred indexes: when 2025.1 retires,
    // drop this and the retry in `all_mem_rows`, and ask for `_Deferred` directly.
    no_deferred_column: AtomicBool,
    // Whether what is held is validated at each request, as the wasm build does.
    validates: bool,
    // The request under way, and how many requests to the server have failed in it.
    request: AtomicU64,
    failures: AtomicU64,
    // Each class with its `TimeChanged` as the version.
    cls_cache: Cache<Result<Option<ClassInfo>, String>>,
    // By document name, each with Atelier's `ts` as the version.
    routine_cache: Cache<Result<Option<Source>, String>>,
    rtn_cache: Mutex<HashMap<String, ReadRoutine>>,
    // Whether a routine without source has an OBJ.
    obj_cache: Cache<Result<bool, String>>,
    // By `sql_key`, tables and procedures apart.
    sql_cache: Cache<SqlClass>,
    // The names whose answer `changed` has found changed, until it hands them on.
    changed: Mutex<Vec<Name>>,
}

impl<A: Atelier + 'static> From<A> for AtelierContext {
    fn from(atelier: A) -> Self {
        Self {
            atelier: Box::new(atelier),
            no_deferred_column: AtomicBool::new(false),
            validates: cfg!(target_arch = "wasm32"),
            request: AtomicU64::new(1),
            failures: AtomicU64::new(0),
            cls_cache: Cache::default(),
            routine_cache: Cache::default(),
            rtn_cache: Mutex::default(),
            obj_cache: Cache::default(),
            sql_cache: Cache::default(),
            changed: Mutex::default(),
        }
    }
}

impl IrisContext for AtelierContext {
    fn get_cls(&self, cls: &str) -> Result<Option<ClassInfo>, String> {
        self.class_held(cls, None)
    }

    fn get_inc(&self, name: &str) -> Result<Option<Source>, String> {
        self.include(name, false)
    }

    fn sql_names_declared(&self) -> bool {
        true
    }

    // The dictionary compares its names exactly; SQL doesn't mind case, so both sides are folded.
    fn find_cls_by_sql(&self, schema: &str, table: &str) -> Result<Option<String>, String> {
        let table_sql = "SELECT Name FROM %Dictionary.CompiledClass WHERE %SQLUPPER(SqlSchemaName) = \
                 %SQLUPPER(?) AND %SQLUPPER(SqlTableName) = %SQLUPPER(?)";
        let view_sql = "SELECT c.Name AS Name FROM %Dictionary.CompiledQuery q JOIN \
                 %Dictionary.CompiledClass c ON c.Name = q.Parent WHERE q.SqlView = 1 AND \
                 %SQLUPPER(c.SqlSchemaName) = %SQLUPPER(?) AND %SQLUPPER(q.SqlViewName) = %SQLUPPER(?)";
        let key = crate::sql_key("table", schema, table);
        self.sql_class(&key, [table_sql, view_sql], schema, table, false)
    }

    fn find_sql_proc(&self, schema: &str, name: &str) -> Result<Option<String>, String> {
        let method_sql = "SELECT m.Parent AS Name FROM %Dictionary.CompiledMethod m JOIN \
                 %Dictionary.CompiledClass c ON c.Name = m.Parent WHERE m.SqlProc = 1 AND \
                 %SQLUPPER(c.SqlSchemaName) = %SQLUPPER(?) AND %SQLUPPER(m.SqlName) = %SQLUPPER(?)";
        let query_sql = "SELECT q.Parent AS Name FROM %Dictionary.CompiledQuery q JOIN \
                 %Dictionary.CompiledClass c ON c.Name = q.Parent WHERE q.SqlProc = 1 AND \
                 %SQLUPPER(c.SqlSchemaName) = %SQLUPPER(?) AND %SQLUPPER(q.SqlName) = %SQLUPPER(?)";
        let key = crate::sql_key("proc", schema, name);
        self.sql_class(&key, [method_sql, query_sql], schema, name, false)
    }

    fn get_rtn(&self, name: &str) -> Result<Option<RoutineInfo>, String> {
        self.routine(name, false)
    }

    fn begin_request(&self) {
        self.request.fetch_add(1, Ordering::Relaxed);
        self.failures.store(0, Ordering::Relaxed);
    }

    fn changed(&self, names: &[Name]) -> Vec<Name> {
        let classes: Vec<&str> = (names.iter())
            .filter(|(kind, name)| *kind == DocKind::Cls && self.unvalidated(&self.cls_cache, name))
            .map(|(_, name)| name.as_str())
            .collect();
        // The classes in one query; a document, or what has no version, by a request of its own.
        let versions = self.class_versions(&classes);
        for cls in classes {
            let _ = self.class_held(cls, Some(&versions));
        }
        for (kind, name) in names {
            let _ = match kind {
                DocKind::Cls if self.unvalidated(&self.sql_cache, name) => {
                    let sql = self.sql_cache.lock().unwrap()[name].answer.clone();
                    self.sql_class(name, sql.queries, &sql.schema, &sql.name, true)
                        .map(drop)
                }
                DocKind::Inc if self.unvalidated(&self.routine_cache, &format!("{name}.inc")) => {
                    self.include(name, true).map(drop)
                }
                // Every lookup of a routine asks for its `.int` first.
                DocKind::Rtn if self.unvalidated(&self.routine_cache, &format!("{name}.int")) => {
                    self.routine(name, true).map(drop)
                }
                _ => Ok(()),
            };
        }
        std::mem::take(&mut self.changed.lock().unwrap())
    }
}

#[cfg(test)]
impl AtelierContext {
    // One that validates what it holds at each request, as the wasm build's does.
    pub(crate) fn validating(atelier: impl Atelier + 'static) -> Self {
        Self {
            validates: true,
            ..Self::from(atelier)
        }
    }
}

impl AtelierContext {
    // Whether an answer is used as it is: natively for its hour; where it is validated, by a
    // lookup always, and by `changed` in the request that has asked about it, or in which two
    // requests have failed.
    fn stands(&self, asked: Asked, validate: bool) -> bool {
        match asked {
            Asked::At(at) => at.elapsed() < CACHE_TTL,
            Asked::In(asked) => {
                !validate
                    || asked == self.request.load(Ordering::Relaxed)
                    || self.failures.load(Ordering::Relaxed) > 1
            }
        }
    }

    // Whether an answer is held under `key` that `changed` is still to ask about in this request.
    fn unvalidated<A>(&self, cache: &Cache<A>, key: &str) -> bool {
        let asked = cache.lock().unwrap().get(key).map(|held| held.asked);
        asked.is_some_and(|asked| matches!(asked, Asked::In(_)) && !self.stands(asked, true))
    }

    fn fail(&self) {
        self.failures.fetch_add(1, Ordering::Relaxed);
    }

    // Natively nothing is validated, so nothing is found changed.
    fn note(&self, kind: DocKind, name: &str, changed: bool) {
        if changed && self.validates {
            let mut names = self.changed.lock().unwrap();
            names.push((kind, name.to_string()));
        }
    }

    // The answer held under `key`, and whether it replaced a different one. A lookup takes it as
    // it is; with none held, or to `validate` it, `ask` answers with the server's and its version.
    // If `ask` fails, what is held stands; with none held where one is validated, `failed` is.
    fn held<A: Clone + PartialEq>(
        &self,
        cache: &Cache<A>,
        key: &str,
        validate: bool,
        failed: impl FnOnce(String) -> A,
        ask: impl FnOnce(Option<&Held<A>>) -> Result<(A, String), String>,
    ) -> Result<(Held<A>, bool), String> {
        let held = match cache.lock().unwrap().get(key).cloned() {
            Some(held) if self.stands(held.asked, validate) => return Ok((held, false)),
            held => held,
        };
        // Natively an answer past its hour is asked for as if none were held.
        let known = (held.as_ref()).filter(|held| matches!(held.asked, Asked::In(_)));
        let (answer, version) = match (ask(known), known) {
            (Ok(asked), _) => asked,
            (Err(_), Some(held)) => (held.answer.clone(), held.version.clone()),
            (Err(err), None) if self.validates => (failed(err), String::new()),
            (Err(err), None) => return Err(err),
        };
        let changed = held.is_some_and(|held| held.answer != answer);
        let asked = if self.validates {
            Asked::In(self.request.load(Ordering::Relaxed))
        } else {
            Asked::At(Instant::now())
        };
        let held = Held {
            answer,
            version,
            asked,
        };
        let mut cache = cache.lock().unwrap();
        cache.insert(key.to_string(), held.clone());
        Ok((held, changed))
    }

    // `cls` as it is held, read where it is not; for `changed`, validated against `versions`,
    // what one query answered for the classes it asked about.
    fn class_held(
        &self,
        cls: &str,
        versions: Option<&Result<HashMap<String, String>, String>>,
    ) -> Result<Option<ClassInfo>, String> {
        let read = || self.class(cls).map(|(info, version)| (Ok(info), version));
        let ask = |held: Option<&Held<Result<Option<ClassInfo>, String>>>| {
            let (Some(held), Some(versions)) = (held, versions) else {
                return read();
            };
            let version = versions.as_ref().map_err(String::clone)?.get(cls);
            let found = matches!(held.answer, Ok(Some(_)));
            let kept = || (held.answer.clone(), held.version.clone());
            let answer = match version {
                None => (Ok(None), String::new()),
                Some(version) if found && *version == held.version => kept(),
                Some(_) => read()?,
            };
            // A compile removes the row of each class it compiles until it ends (IRIS 2026.2:
            // 40 ms for 150 small classes): one found before is gone only if its definition
            // is, and keeps its copy to the next request otherwise.
            let compiling = found && matches!(answer.0, Ok(None)) && self.defined(cls)?;
            Ok(if compiling { kept() } else { answer })
        };
        let (held, changed) = self.held(&self.cls_cache, cls, versions.is_some(), Err, ask)?;
        self.note(DocKind::Cls, cls, changed);
        held.answer
    }

    // Whether `cls` has a definition, which a compile of it leaves in place.
    fn defined(&self, cls: &str) -> Result<bool, String> {
        let sql = "SELECT Name FROM %Dictionary.ClassDefinition WHERE Name = ?";
        Ok(!self.rows(sql, &[cls])?.is_empty())
    }

    // The `TimeChanged` of each of `classes` there is: every compile of a class changes it.
    fn class_versions(&self, classes: &[&str]) -> Result<HashMap<String, String>, String> {
        let mut versions = HashMap::new();
        for classes in classes.chunks(CLASSES_PER_QUERY) {
            // The first name again fills the list to a power of two: the server compiles a
            // statement for each length it meets.
            let asked = (classes.len().next_power_of_two()).min(CLASSES_PER_QUERY);
            let mut names = classes.to_vec();
            names.resize(asked, classes[0]);
            let sql = format!(
                "SELECT Name, TimeChanged FROM %Dictionary.CompiledClass WHERE Name IN ({})",
                vec!["?"; asked].join(",")
            );
            for row in self.rows(&sql, &names)? {
                let field = |key: &str| row.get(key).and_then(Value::as_str).unwrap_or_default();
                versions.insert(field("Name").to_string(), field("TimeChanged").to_string());
            }
        }
        Ok(versions)
    }

    // `cls` and its `TimeChanged`. Where what is held is validated, the rows of a class, which
    // several queries read, must be of one compile of it: they are read between two readings of
    // its state, and again while those differ, three times at most.
    fn class(&self, cls: &str) -> Result<(Option<ClassInfo>, String), String> {
        if !self.validates {
            let info = class_infos(self, "= ?", &[cls])?.into_values().next();
            return Ok((info, String::new()));
        }
        for _ in 0..3 {
            if let Some(class) = self.class_once(cls)? {
                return Ok(class);
            }
        }
        Err("it kept changing while it was read".to_string())
    }

    // `cls` as read between two readings of its state, or none if they differ.
    fn class_once(&self, cls: &str) -> Result<Option<(Option<ClassInfo>, String)>, String> {
        let Some(state) = self.class_state(cls)? else {
            return Ok(Some((None, String::new())));
        };
        let info = class_infos(self, "= ?", &[cls])?.into_values().next();
        let version = state.get("TimeChanged").and_then(Value::as_str);
        let version = version.unwrap_or_default().to_string();
        Ok((self.class_state(cls)?.as_ref() == Some(&state)).then_some((info, version)))
    }

    // `cls`'s `TimeChanged` and the number of its member rows. A compile sets the first before
    // it writes the members and keeps it while it does (IRIS 2026.2): a class read meanwhile
    // has a part of them under one `TimeChanged`, which the number tells.
    fn class_state(&self, cls: &str) -> Result<Option<Value>, String> {
        let rows = |table| {
            format!("(SELECT COUNT(*) FROM %Dictionary.Compiled{table} WHERE parent = c.Name)")
        };
        let members = ["Method", "Property", "Parameter", "Index", "Query"].map(rows);
        let sql = format!(
            "SELECT TimeChanged, {} AS Members FROM %Dictionary.CompiledClass c WHERE c.Name = ?",
            members.join(" + ")
        );
        Ok(self.rows(&sql, &[cls])?.into_iter().next())
    }

    // The class the first of `queries` names for a SQL name, held under `key` with the question:
    // there being no version, validating it is asking again.
    fn sql_class(
        &self,
        key: &str,
        queries: [&'static str; 2],
        schema: &str,
        name: &str,
        validate: bool,
    ) -> Result<Option<String>, String> {
        let sql = |class| SqlClass {
            class,
            queries,
            schema: schema.to_string(),
            name: name.to_string(),
        };
        let ask = |held: Option<&Held<SqlClass>>| {
            let mut class = self.first_name(&queries, &[schema, name])?;
            let old = held.and_then(|held| held.answer.class.clone().ok()?);
            // The class a name stood for has no row while it compiles, and the name none: it
            // stands while that class has a definition, and is asked again once the row is back.
            if let (None, Some(old)) = (&class, old) {
                class = match self.class_versions(&[&old])?.is_empty() {
                    true => self.defined(&old)?.then_some(old),
                    false => self.first_name(&queries, &[schema, name])?,
                };
            }
            Ok((sql(Ok(class)), String::new()))
        };
        let failed = |err| sql(Err(err));
        let (held, changed) = self.held(&self.sql_cache, key, validate, failed, ask)?;
        self.note(DocKind::Cls, key, changed);
        held.answer.class
    }

    // The `Name` the first of the queries answers with.
    fn first_name(&self, queries: &[&str], params: &[&str]) -> Result<Option<String>, String> {
        for sql in queries {
            let rows = self.rows(sql, params)?;
            if let Some(name) = rows
                .first()
                .and_then(|row| row.get("Name"))
                .and_then(Value::as_str)
            {
                return Ok(Some(name.to_string()));
            }
        }
        Ok(None)
    }

    pub(crate) fn rows(&self, sql: &str, params: &[&str]) -> Result<Vec<Value>, String> {
        let rows = self.atelier.query(sql, params);
        let rows = rows.inspect_err(|_| self.fail())?;
        serde_json::from_str(&rows)
            .map_err(|err| format!("query answered with other than rows: {err}"))
    }

    // The document `name`: one without content is as good as none, whatever the host says.
    fn doc(&self, name: &str, version: Option<&str>) -> Result<Doc, String> {
        let doc = self.atelier.get_doc(name, version);
        Ok(match doc.inspect_err(|_| self.fail())? {
            Doc::Content(DocText { text, .. }) if text.is_empty() => Doc::Absent,
            doc => doc,
        })
    }

    fn include(&self, name: &str, validate: bool) -> Result<Option<Source>, String> {
        let (source, changed) = self.fetch_routine(&[format!("{name}.inc")], validate)?;
        self.note(DocKind::Inc, name, changed);
        Ok(source.map(|(_, source)| source))
    }

    // The `.int` first: it is the instance's own macro expansion of the `.mac`, so no expansion
    // (or include resolution) is needed on our side.
    fn routine(&self, name: &str, validate: bool) -> Result<Option<RoutineInfo>, String> {
        let held = self.rtn_cache.lock().unwrap().get(name).cloned();
        // Where they are validated, a lookup takes the labels held as they are.
        if let (Some((_, info)), true, false) = (&held, self.validates, validate) {
            return Ok(info.clone());
        }
        let docs = [format!("{name}.int"), format!("{name}.mac")];
        let (source, mut changed) = self.fetch_routine(&docs, validate)?;
        let (read, source) = source.unzip();
        let info = match (source, &held) {
            // The labels of this document at this version are read already.
            (Some(_), Some((from, info))) if *from == read && !changed => info.clone(),
            (Some(source), _) => Some(crate::routine_info(&source.text, source.uri)),
            // Without source, its OBJ says whether it exists; that has no version.
            (None, _) => {
                let obj = |_: Option<&Held<Result<bool, String>>>| {
                    let names = routine_names(self, &format!("{name}.obj"))?;
                    Ok((Ok(names.contains(name)), String::new()))
                };
                let (exists, replaced) = self.held(&self.obj_cache, name, validate, Err, obj)?;
                changed |= replaced;
                exists.answer?.then(RoutineInfo::default)
            }
        };
        // Another text under the same labels is no change to who calls them; with no labels
        // held, the lookup had failed, and its answer is one.
        let relabeled = held.map_or(changed, |(_, old)| old != info);
        self.note(DocKind::Rtn, name, relabeled);
        let read = (read, info.clone());
        self.rtn_cache
            .lock()
            .unwrap()
            .insert(name.to_string(), read);
        Ok(info)
    }

    // The first of `docs` that exists, with its name and version, and whether a document asked
    // on the way is no longer what it was held to be. Each is held under its own name.
    fn fetch_routine(
        &self,
        docs: &[String],
        validate: bool,
    ) -> Result<(Option<(DocVersion, Source)>, bool), String> {
        let mut changed = false;
        for doc in docs {
            let ask = |held: Option<&Held<Result<Option<Source>, String>>>| {
                let held = held.filter(|held| matches!(held.answer, Ok(Some(_))));
                // An empty version is none.
                let known = held
                    .map(|held| held.version.as_str())
                    .filter(|version| !version.is_empty());
                let mut answer = self.doc(doc, known)?;
                // IRIS answers 404 for a document during part of every save: a text held is
                // gone only if a second request has none either.
                if held.is_some() && matches!(answer, Doc::Absent) {
                    answer = self.doc(doc, known)?;
                }
                Ok(match (answer, held) {
                    (Doc::Content(DocText { text, version }), _) => {
                        let uri = self.atelier.doc_uri(doc);
                        (Ok(Some(Source { text, uri })), version)
                    }
                    (Doc::Unchanged, Some(held)) if known.is_some() => {
                        (held.answer.clone(), held.version.clone())
                    }
                    // Unchanged from no version is none.
                    (Doc::Absent | Doc::Unchanged, _) => (Ok(None), String::new()),
                })
            };
            let (held, replaced) = self.held(&self.routine_cache, doc, validate, Err, ask)?;
            changed |= replaced;
            if let Some(source) = held.answer? {
                return Ok((Some(((doc.clone(), held.version), source)), changed));
            }
        }
        Ok((None, changed))
    }

    // The first of `docs` that exists, asked of the server and not held.
    #[cfg(feature = "declare")]
    pub(crate) fn first_doc(
        &self,
        docs: impl IntoIterator<Item = impl AsRef<str>>,
    ) -> Result<Option<Source>, String> {
        for doc in docs {
            if let Doc::Content(DocText { text, .. }) = self.doc(doc.as_ref(), None)? {
                return Ok(Some(Source {
                    text,
                    uri: self.atelier.doc_uri(doc.as_ref()),
                }));
            }
        }
        Ok(None)
    }
}

// The routines matching `spec` (e.g. `*.mac,*.int,*.obj`), system ones included and
// class-generated ones (`Name.1.obj`) left out.
pub(crate) fn routine_names(ctx: &AtelierContext, spec: &str) -> Result<BTreeSet<String>, String> {
    let sql = "SELECT Name FROM %Library.RoutineMgr_StudioOpenDialog(?,1,1,1,1,1,0,\
               'NOT (Name %PATTERN ''.E1\".\"0.1\"G\"1N1\".obj\"'' AND $LENGTH(Name,''.'') > 3)')";
    let rows = ctx.rows(sql, &[spec])?;
    Ok(rows
        .iter()
        .filter_map(|row| Some(doc_basename(row.get("Name")?.as_str()?)))
        .collect())
}

fn index_key(key: &str) -> IndexKey {
    let (key, collation) = match key.split_once(':') {
        Some((key, collation)) => (key, Some(collation.to_string())),
        None => (key, None),
    };
    let (property, subscript) = match key.strip_suffix(')').and_then(|k| k.split_once('(')) {
        Some((property, "KEYS")) => (property, Some(IndexSubscript::Keys)),
        Some((property, "ELEMENTS")) => (property, Some(IndexSubscript::Elements)),
        _ => (key, None),
    };
    IndexKey {
        property: property.to_string(),
        subscript,
        collation,
    }
}

pub(crate) fn split_classes(s: &str) -> Vec<String> {
    s.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

// Every class satisfying `Name {filter}` (`= ?`, `IN (?,?)`; `params` bind the `?`s) with its
// own members, keyed by name: one round trip per dictionary table for the whole set.
pub(crate) fn class_infos(
    conn: &AtelierContext,
    filter: &str,
    params: &[&str],
) -> Result<HashMap<String, ClassInfo>, String> {
    let sql = format!(
        "SELECT Name, Description, Super, IncludeCode, Import, ClassType, Deprecated, Abstract, Final, \
         Inheritance, _Language, ProcedureBlock, PropertyClass, SqlTableName, SqlRowIdName FROM \
         %Dictionary.CompiledClass WHERE Name {filter}"
    );
    let rows = conn.rows(&sql, params)?;
    if rows.is_empty() {
        return Ok(HashMap::new());
    }
    let members = all_mem_rows(conn, filter, params)?;
    let storages: HashMap<String, String> = conn
        .rows(
            &format!(
                "SELECT parent AS Parent, Type FROM %Dictionary.CompiledStorage WHERE parent {filter}"
            ),
            params,
        )?
        .into_iter()
        .filter_map(|row| {
            let field = |key: &str| Some(row.get(key)?.as_str()?.to_string());
            Some((field("Parent")?, field("Type").filter(|t| !t.is_empty())?))
        })
        .collect();
    let mut classes = assemble(rows, members, &storages);
    for (name, info) in &mut classes {
        info.uri = conn.atelier.doc_uri(&format!("{name}.cls"));
        for member in &mut info.members {
            member.uri = info.uri.clone();
        }
    }
    Ok(classes)
}

fn assemble(
    class_rows: Vec<Value>,
    member_rows: Vec<MemberRow>,
    storages: &HashMap<String, String>,
) -> HashMap<String, ClassInfo> {
    let mut members: HashMap<String, Vec<MemberInfo>> = HashMap::new();
    for row in member_rows {
        if !row.name.is_empty() {
            members
                .entry(row.parent.clone())
                .or_default()
                .push(member_row_to_info(row));
        }
    }
    for members in members.values_mut() {
        drop_query_methods(members);
    }
    class_rows
        .into_iter()
        .filter_map(|row| {
            let str_field = |key: &str| row.get(key).and_then(Value::as_str).unwrap_or_default();
            let cls = str_field("Name").to_string();
            if cls.is_empty() {
                return None;
            }
            let info = ClassInfo {
                doc: str_field("Description").to_string(),
                name: cls.clone(),
                extends: split_classes(str_field("Super")),
                storage: storages.get(&cls).cloned(),
                members: members.remove(&cls).unwrap_or_default(),
                include: split_classes(str_field("IncludeCode")),
                import: Some(split_classes(str_field("Import"))).filter(|i| !i.is_empty()),
                uri: None,
                class_type: parsed::<cos::ClassType, _>(str_field("ClassType")),
                deprecated: row.get("Deprecated").is_some_and(is_truthy),
                abstract_: row.get("Abstract").is_some_and(is_truthy),
                final_: row.get("Final").is_some_and(is_truthy),
                inheritance: parsed::<cos::Inheritance, _>(str_field("Inheritance")),
                language: parsed::<cos::MethodLanguage, _>(str_field("_Language")),
                procedure_block: row.get("ProcedureBlock").map(is_truthy),
                property_class: split_classes(str_field("PropertyClass")),
                // The dictionary holds the defaults: the class's short name, `ID`.
                sql_table_name: Some(str_field("SqlTableName"))
                    .filter(|n| !n.is_empty() && Some(*n) != cls.rsplit('.').next())
                    .map(str::to_string),
                sql_row_id_name: Some(str_field("SqlRowIdName"))
                    .filter(|n| !n.is_empty() && !n.eq_ignore_ascii_case("ID"))
                    .map(str::to_string),
            };
            Some((cls, info))
        })
        .collect()
}

// The methods IRIS generates from each `Query` have fixed shapes the checker knows, so they go;
// the query itself keeps `QExecute`'s view of its arguments, which has the defaults the
// query's own `FormalSpec` drops.
fn drop_query_methods(members: &mut Vec<MemberInfo>) {
    let queries: Vec<String> = members
        .iter()
        .filter(|m| matches!(m.kind, MemberKind::Query(_)))
        .map(|m| m.name.clone())
        .collect();
    for query in &queries {
        let execute = members.iter().find(|m| m.name == format!("{query}Execute"));
        let Some(MemberKind::ClassMethod(sig) | MemberKind::Method(sig)) = execute.map(|m| &m.kind)
        else {
            continue;
        };
        // Its first parameter is the query handle; without one (a hand-written `Execute`, or a
        // spec the grammar couldn't read) the query keeps its own view.
        let Some(rest) = sig.normal.get(1..) else {
            continue;
        };
        let (normal, variadic) = (rest.to_vec(), sig.variadic.clone());
        let Some(MemberKind::Query(sig)) = members
            .iter_mut()
            .find(|m| &m.name == query)
            .map(|m| &mut m.kind)
        else {
            continue;
        };
        (sig.normal, sig.variadic) = (normal, variadic);
    }
    members.retain(|m| {
        matches!(m.kind, MemberKind::Query(_))
            || !queries.iter().any(|q| {
                crate::details::QUERY_METHOD_SUFFIXES
                    .iter()
                    .any(|suffix| m.name == format!("{q}{suffix}"))
            })
    });
}

// A compiled keyword value, read by the grammar's spelling of it into the host's enum.
fn parsed<Spelling: Grammar, T: for<'a> From<&'a Spelling>>(text: &str) -> Option<T> {
    Spelling::parse(text.trim())
        .ok()
        .map(|spelling| T::from(&spelling))
}

// Uniform row shape across the member tables `all_mem_rows` unions together. IRIS
// reports an unset SQL string column as an empty string, not JSON `null` -- normalized to `None`
// here, at the boundary, so nothing downstream has to know that (or risk treating "" as a real,
// if nonsense, class/type name).
#[derive(Deserialize, Clone)]
#[serde(rename_all = "PascalCase")]
struct MemberRow {
    // IRIS names the column after its `parent` relationship; an `AS Parent` alias keeps the case.
    #[serde(default, alias = "parent")]
    parent: String,
    #[serde(default)]
    name: String,
    #[serde(default, deserialize_with = "empty_string_as_none")]
    aliases: Option<String>,
    member_type: String,
    #[serde(deserialize_with = "empty_string_as_none")]
    description: Option<String>,
    #[serde(deserialize_with = "empty_string_as_none")]
    formal_spec: Option<String>,
    #[serde(deserialize_with = "empty_string_as_none")]
    return_type: Option<String>,
    // A parameter's value as compiled: a literal, or what an `{expression}` evaluated to.
    #[serde(default, deserialize_with = "empty_string_as_none")]
    default_value: Option<String>,
    // A property's `list`/`array`, when it is a collection.
    #[serde(default, deserialize_with = "empty_string_as_none")]
    collection: Option<String>,
    #[serde(default)]
    relationship: Value,
    #[serde(default, deserialize_with = "empty_string_as_none")]
    cardinality: Option<String>,
    #[serde(default)]
    multi_dimensional: Value,
    class_method: Value,
    deprecated: Value,
    #[serde(default, rename = "Final")]
    final_: Value,
    #[serde(default, deserialize_with = "empty_string_as_none")]
    origin: Option<String>,
    // A method's or query's `SqlName`, a property's `SqlFieldName`; the dictionary holds the
    // defaults (`Class_Method`, the property's name).
    #[serde(default, deserialize_with = "empty_string_as_none")]
    sql_name: Option<String>,
    #[serde(default)]
    sql_proc: Value,
    #[serde(default)]
    sql_view: Value,
    #[serde(default, deserialize_with = "empty_string_as_none")]
    sql_view_name: Option<String>,
    // An index's keywords.
    #[serde(default)]
    index_abstract: Value,
    #[serde(default, deserialize_with = "empty_string_as_none")]
    index_condition: Option<String>,
    #[serde(default, deserialize_with = "empty_string_as_none")]
    index_coshard_with: Option<String>,
    #[serde(default, deserialize_with = "empty_string_as_none")]
    index_data: Option<String>,
    #[serde(default)]
    index_deferred: Value,
    #[serde(default)]
    index_extent: Value,
    #[serde(default)]
    index_id_key: Value,
    #[serde(default)]
    index_internal: Value,
    #[serde(default)]
    index_primary_key: Value,
    #[serde(default)]
    index_shard_key: Value,
    #[serde(default, deserialize_with = "empty_string_as_none")]
    index_sql_name: Option<String>,
    #[serde(default, deserialize_with = "empty_string_as_none")]
    index_type: Option<String>,
    #[serde(default)]
    index_unique: Value,
}

// The dictionary holds a parameter's compiled value, bare; the header spells it as source, so
// anything but a number IRIS compiles bare (`inf`, `NaN` and `1.` are not) is quoted. A value with
// a line break came from an `{expression}` and has no literal spelling, so it is left out.
fn parameter_source(value: &str) -> Option<String> {
    if value.contains(['\n', '\r']) {
        None
    } else if value.parse::<f64>().is_ok()
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || b"+-.eE".contains(&b))
        && value
            .split('.')
            .skip(1)
            .all(|s| s.starts_with(|c: char| c.is_ascii_digit()))
    {
        Some(value.to_string())
    } else {
        Some(quoted(value))
    }
}

fn empty_string_as_none<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<String>::deserialize(deserializer)?.filter(|s| !s.is_empty()))
}

// IRIS may serialize a SQL bit column as a JSON bool, a "0"/"1" string, or a 0/1 number.
fn is_truthy(v: &Value) -> bool {
    matches!(v, Value::Bool(true)) || v.as_str() == Some("1") || v.as_i64() == Some(1)
}

// A class's own members (`Origin = Parent`): methods, properties and parameters, then its indices
// and queries, whose generated methods ascot synthesizes. Two requests: one `UNION` of all five
// tables overflows IRIS's query stack for a batch of classes.
fn all_mem_rows(
    conn: &AtelierContext,
    filter: &str,
    params: &[&str],
) -> Result<Vec<MemberRow>, String> {
    let declared = format!(
        "SELECT Parent, Name, NULL AS Aliases, 'method' AS MemberType, Description, \
             FormalSpec, ReturnType, NULL AS Collection, 0 AS MultiDimensional, 0 AS \
             Relationship, NULL AS Cardinality, ClassMethod, Deprecated, Final, Origin, NULL AS \
             DefaultValue, SqlName, SqlProc, 0 AS SqlView, NULL AS SqlViewName FROM \
             %Dictionary.CompiledMethod WHERE Parent {filter} AND Origin = Parent UNION ALL SELECT \
             Parent, Name, Aliases, 'property' AS MemberType, Description, NULL AS FormalSpec, \
             Type AS ReturnType, Collection, MultiDimensional, Relationship, Cardinality, 0 AS \
             ClassMethod, Deprecated, Final, Origin, NULL AS DefaultValue, SqlFieldName AS SqlName, \
             0 AS SqlProc, 0 AS SqlView, NULL AS SqlViewName FROM %Dictionary.CompiledProperty WHERE \
             Parent {filter} AND Origin = Parent UNION ALL SELECT Parent, Name, NULL AS Aliases, \
             'parameter' AS MemberType, Description, NULL AS FormalSpec, Type AS ReturnType, NULL \
             AS Collection, 0 AS MultiDimensional, 0 AS Relationship, NULL AS Cardinality, 0 AS \
             ClassMethod, Deprecated, Final, Origin, _Default AS DefaultValue, NULL AS SqlName, 0 AS \
             SqlProc, 0 AS SqlView, NULL AS SqlViewName FROM %Dictionary.CompiledParameter WHERE \
             Parent {filter} AND Origin = Parent"
    );
    let generating = |deferred: &str| {
        format!(
            "SELECT Parent, Name, NULL AS Aliases, 'index' AS MemberType, Description, \
             Properties AS FormalSpec, NULL AS ReturnType, NULL AS Collection, 0 AS \
             MultiDimensional, 0 AS Relationship, NULL AS Cardinality, 0 AS ClassMethod, 0 AS \
             Deprecated, 0 AS Final, Origin, Abstract AS IndexAbstract, Condition AS IndexCondition, \
             CoshardWith AS IndexCoshardWith, Data AS IndexData, {deferred} AS IndexDeferred, \
             Extent AS IndexExtent, IdKey AS IndexIdKey, Internal AS IndexInternal, PrimaryKey AS \
             IndexPrimaryKey, ShardKey AS IndexShardKey, SqlName AS IndexSqlName, Type AS \
             IndexType, _Unique AS IndexUnique, NULL AS SqlName, 0 AS SqlProc, 0 AS SqlView, NULL \
             AS SqlViewName FROM %Dictionary.CompiledIndex WHERE Parent {filter} AND Origin = \
             Parent UNION ALL SELECT Parent, Name, NULL AS Aliases, 'query' AS MemberType, \
             Description, FormalSpec, Type AS ReturnType, NULL AS Collection, 0 AS \
             MultiDimensional, 0 AS Relationship, NULL AS Cardinality, 0 AS ClassMethod, 0 AS \
             Deprecated, Final, Origin, 0 AS IndexAbstract, NULL AS IndexCondition, NULL AS \
             IndexCoshardWith, NULL AS IndexData, 0 AS IndexDeferred, 0 AS IndexExtent, 0 AS \
             IndexIdKey, 0 AS IndexInternal, 0 AS IndexPrimaryKey, 0 AS IndexShardKey, NULL AS \
             IndexSqlName, NULL AS IndexType, 0 AS IndexUnique, SqlName, SqlProc, SqlView, \
             SqlViewName FROM %Dictionary.CompiledQuery WHERE Parent {filter} AND Origin = Parent"
        )
    };
    let mut rows = member_rows(conn, &declared, &[params, params, params].concat())?;
    let params = [params, params].concat();
    let generated = if conn.no_deferred_column.load(Ordering::Relaxed) {
        member_rows(conn, &generating("0"), &params)
    } else {
        match member_rows(conn, &generating("_Deferred"), &params) {
            // SQLCODE -29, field not found: IRIS 2025.1, without deferred indexes. Drop with it.
            Err(err) if err.to_ascii_uppercase().contains("_DEFERRED") => {
                conn.no_deferred_column.store(true, Ordering::Relaxed);
                member_rows(conn, &generating("0"), &params)
            }
            rows => rows,
        }
    };
    rows.extend(generated?);
    Ok(rows)
}

fn member_rows(
    conn: &AtelierContext,
    sql: &str,
    params: &[&str],
) -> Result<Vec<MemberRow>, String> {
    conn.rows(sql, params).map(|rows| {
        rows.into_iter()
            .filter_map(|row| serde_json::from_value(row).ok())
            .collect()
    })
}

fn member_row_to_info(row: MemberRow) -> MemberInfo {
    // A dictionary may report a quoted name with its quotes, `"_isLabeled"`; the name is what
    // is between them, a doubled quote standing for one.
    let name = unquoted(&row.name);
    MemberInfo {
        doc: row.description.clone().unwrap_or_default(),
        name,
        aliases: row
            .aliases
            .as_deref()
            .unwrap_or_default()
            .split(',')
            .map(|alias| alias.chars().filter(|c| !c.is_whitespace()).collect())
            .filter(|alias: &String| !alias.is_empty())
            .collect(),
        deprecated: is_truthy(&row.deprecated),
        final_: is_truthy(&row.final_),
        kind: row_to_member_kind(&row),
        uri: None,
        origin: row.origin.clone(),
    }
}

// A collection property's type is the collection class -- the same mapping the parser's
// `PropertyType` gets for a `list Of X` declaration.
fn property_type(
    collection: Option<&str>,
    ty: Option<String>,
    multidimensional: bool,
    sql_field_name: Option<String>,
) -> PropertyInfo {
    PropertyInfo {
        t: ty,
        collection: match collection.map(str::to_ascii_lowercase).as_deref() {
            Some("list") => Some(CollectionKind::List),
            Some("array") => Some(CollectionKind::Array),
            _ => None,
        },
        multidimensional,
        sql_field_name,
    }
}

// A method's or query's `SqlProc`/`SqlView`, with the names the dictionary reports beside the
// defaults it fills in: `Class_Member`, a leading `%` as `sys_`, and the query's own name.
fn sql_projection(row: &MemberRow) -> Option<SqlProjection> {
    let class = row.parent.rsplit('.').next().unwrap_or_default();
    let default_name = match row.name.strip_prefix('%') {
        Some(rest) => format!("{class}_sys_{rest}"),
        None => format!("{class}_{}", row.name),
    };
    let (procedure, view) = (is_truthy(&row.sql_proc), is_truthy(&row.sql_view));
    (procedure || view).then(|| SqlProjection {
        procedure,
        name: row.sql_name.clone().filter(|name| *name != default_name),
        view,
        view_name: row.sql_view_name.clone().filter(|name| *name != row.name),
    })
}

fn row_to_member_kind(row: &MemberRow) -> MemberKind {
    match row.member_type.as_str() {
        "property" if is_truthy(&row.relationship) => MemberKind::Relationship(RelationshipInfo {
            t: row.return_type.clone(),
            cardinality: match row
                .cardinality
                .as_deref()
                .map(str::to_ascii_lowercase)
                .as_deref()
            {
                Some("one") => Some(Cardinality::One),
                Some("many") => Some(Cardinality::Many),
                Some("parent") => Some(Cardinality::Parent),
                Some("children") => Some(Cardinality::Children),
                _ => None,
            },
            sql_field_name: row.sql_name.clone().filter(|name| *name != row.name),
        }),
        "property" => MemberKind::Property(property_type(
            row.collection.as_deref(),
            row.return_type.clone(),
            is_truthy(&row.multi_dimensional),
            row.sql_name.clone().filter(|name| *name != row.name),
        )),
        "parameter" => MemberKind::Parameter(ParameterInfo {
            t: row.return_type.clone(),
            v: row.default_value.as_deref().and_then(parameter_source),
        }),
        // `Properties` is `Name,Age`, a collated key `Name:Exact`, a collection key `Tags(ELEMENTS)`;
        // empty without an `On` clause. The compiled `SqlName` defaults to the index's own name.
        "index" => MemberKind::Index(IndexInfo {
            on: row.formal_spec.as_deref().map(|keys| {
                split_classes(keys)
                    .iter()
                    .map(|key| index_key(key))
                    .collect()
            }),
            abstract_: is_truthy(&row.index_abstract),
            condition: row.index_condition.clone(),
            coshard_with: row.index_coshard_with.clone(),
            data: split_classes(row.index_data.as_deref().unwrap_or("")),
            deferred: is_truthy(&row.index_deferred),
            extent: is_truthy(&row.index_extent),
            id_key: is_truthy(&row.index_id_key),
            internal: is_truthy(&row.index_internal),
            primary_key: is_truthy(&row.index_primary_key),
            shard_key: is_truthy(&row.index_shard_key),
            sql_name: row.index_sql_name.clone().filter(|name| *name != row.name),
            type_: row
                .index_type
                .as_deref()
                .and_then(|t| cos::IndexType::parse(t.trim()).ok())
                .and_then(|t| crate::details::index_type(&t)),
            unique: is_truthy(&row.index_unique),
        }),
        kind => {
            let (normal, variadic) = parse_formal_spec(row.formal_spec.as_deref().unwrap_or(""));
            let info = Signature {
                normal,
                variadic,
                t: row.return_type.clone(),
                procedure_block: None,
                sql: sql_projection(row),
            };
            match kind {
                "query" => MemberKind::Query(info),
                _ if is_truthy(&row.class_method) => MemberKind::ClassMethod(info),
                _ => MemberKind::Method(info),
            }
        }
    }
}

// A method's `FormalSpec` as `%Dictionary.CompiledMethod` reports it: minified, e.g.
// `*out:%String,&ref:%Integer,x:%String="a",args...`.
#[derive(Grammar)]
struct CompiledFormalSpec(Option<VecSep<CompiledFormal, Comma>>);

type Comma = Raw<(Space, StringEq!(","), Space)>;

#[derive(Grammar)]
struct CompiledFormal {
    call_type: Option<CompiledCallType>,
    name: LocalVariableName,
    variadic: Option<StringEq!("...")>,
    as_type: Option<Prefix<StringEq!(":"), Type>>,
    default: Option<Prefix<StringEq!("="), CompiledDefault>>,
}

#[derive(Grammar)]
enum CompiledCallType {
    Output(StringEq!("*")),
    ByRef(StringEq!("&")),
}

// A default value, up to the next top-level comma: strings, parentheses and braces balanced,
// anything else (a macro, `..#PARAM`) taken as it comes.
#[derive(Grammar)]
struct CompiledDefault(Raw<Vec<CompiledDefaultUnit>>);

#[derive(Grammar)]
enum CompiledDefaultUnit {
    String(OSString),
    Paren(StringEq!("("), Raw<Vec<CompiledNestedUnit>>, StringEq!(")")),
    Brace(StringEq!("{"), Raw<Vec<CompiledNestedUnit>>, StringEq!("}")),
    Text(StringOf1<IsCompiledDefaultText>),
}

#[derive(Grammar)]
enum CompiledNestedUnit {
    Unit(CompiledDefaultUnit),
    Comma(StringEq!(",")),
}

tygr::char_class!(IsCompiledDefaultText, "default_char", |ch| {
    !matches!(ch, ',' | '"' | '(' | ')' | '{' | '}')
});

fn parse_formal_spec(spec: &str) -> (Vec<NormalArg>, Option<VariadicArg>) {
    // A spec this grammar can't read is a method of unknown arity, not one without parameters.
    let Ok(CompiledFormalSpec(formals)) = CompiledFormalSpec::parse(spec) else {
        let any = VariadicArg {
            mode: None,
            name: "args".into(),
            t: None,
        };
        return (vec![], Some(any));
    };
    let mut normal = vec![];
    let mut variadic = None;
    for formal in formals.iter().flat_map(|formals| &formals.items) {
        let mode = match formal.call_type {
            Some(CompiledCallType::Output(_)) => Some(RefMode::Output),
            Some(CompiledCallType::ByRef(_)) => Some(RefMode::ByRef),
            None => None,
        };
        let name = formal.name.print();
        let t = formal.as_type.as_ref().map(|t| t.deref().print());
        if formal.variadic.is_some() {
            variadic = Some(VariadicArg { mode, name, t });
        } else {
            normal.push(NormalArg {
                mode,
                name,
                t,
                default: formal.default.as_ref().map(|d| d.deref().print()),
            });
        }
    }
    (normal, variadic)
}

// A server whose classes and documents a test changes; it lists the requests made of it.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct FakeServer {
    // By name: `TimeChanged` and the class methods.
    classes: Mutex<HashMap<String, (String, Vec<&'static str>)>>,
    // By document name: `ts` and the text.
    docs: Mutex<HashMap<String, (String, String)>>,
    // By `SCHEMA.NAME`: the class projected as the table, or declaring the procedure.
    tables: Mutex<HashMap<String, String>>,
    // How many more readings of a class's members a compile of the class follows.
    compiles: AtomicU64,
    // By name: how many of the class's methods the compile under way has written so far.
    written: Mutex<HashMap<String, usize>>,
    // By name: how many more answers are right, and how many after them say there is no such
    // document, or no row of such a class.
    gone: Mutex<HashMap<String, (u64, u64)>>,
    requests: Mutex<Vec<String>>,
    down: AtomicBool,
    // The requests that fail as all do when it is down: those that start with one of these.
    failing: Mutex<Vec<String>>,
}

#[cfg(test)]
impl FakeServer {
    // The lookups through this server, validated at each request.
    pub(crate) fn context(self: &std::sync::Arc<Self>) -> AtelierContext {
        AtelierContext::validating(self.clone())
    }

    pub(crate) fn class(&self, name: &str, version: &str, methods: &[&'static str]) {
        let class = (version.to_string(), methods.to_vec());
        self.classes.lock().unwrap().insert(name.to_string(), class);
    }

    pub(crate) fn doc(&self, name: &str, version: &str, text: &str) {
        let doc = (version.to_string(), text.to_string());
        self.docs.lock().unwrap().insert(name.to_string(), doc);
    }

    pub(crate) fn table(&self, name: &str, class: &str) {
        let mut tables = self.tables.lock().unwrap();
        tables.insert(name.to_string(), class.to_string());
    }

    pub(crate) fn remove(&self, name: &str) {
        self.classes.lock().unwrap().remove(name);
        self.docs.lock().unwrap().remove(name);
        self.tables.lock().unwrap().remove(name);
    }

    // The next `answers` about `name` say there is none, as IRIS does while it compiles or saves.
    pub(crate) fn gone(&self, name: &str, answers: u64) {
        self.gone_after(0, name, answers);
    }

    // The same once `right` more answers about it are given.
    pub(crate) fn gone_after(&self, right: u64, name: &str, answers: u64) {
        let mut gone = self.gone.lock().unwrap();
        gone.insert(name.to_string(), (right, answers));
    }

    pub(crate) fn down(&self, down: bool) {
        self.down.store(down, Ordering::Relaxed);
    }

    pub(crate) fn failing(&self, requests: &[&str]) {
        let failing = requests.iter().map(|request| request.to_string());
        *self.failing.lock().unwrap() = failing.collect();
    }

    // A compile of the class follows each of the next `readings` of a class's members.
    pub(crate) fn compile_during(&self, readings: u64) {
        self.compiles.store(readings, Ordering::Relaxed);
    }

    // A compile has written `methods` of the class's methods, and writes one more after each
    // reading of its members, all under one `TimeChanged`.
    pub(crate) fn writing(&self, name: &str, methods: usize) {
        let mut written = self.written.lock().unwrap();
        written.insert(name.to_string(), methods);
    }

    // The requests made since this was last asked.
    pub(crate) fn requests(&self) -> Vec<String> {
        std::mem::take(&mut self.requests.lock().unwrap())
    }

    fn request(&self, request: String) -> Result<(), String> {
        let failing = self.failing.lock().unwrap();
        let fails = self.down.load(Ordering::Relaxed)
            || failing.iter().any(|start| request.starts_with(start));
        self.requests.lock().unwrap().push(request);
        if fails {
            return Err("down".to_string());
        }
        Ok(())
    }

    fn is_gone(&self, name: &str) -> bool {
        let mut gone = self.gone.lock().unwrap();
        let (right, answers) = gone.entry(name.to_string()).or_default();
        let is_gone = *right == 0 && *answers > 0;
        match *right {
            0 => *answers = answers.saturating_sub(1),
            _ => *right -= 1,
        }
        is_gone
    }
}

#[cfg(test)]
impl Atelier for std::sync::Arc<FakeServer> {
    fn query(&self, sql: &str, params: &[&str]) -> Result<String, String> {
        use serde_json::json;
        let name = params[0];
        let mut classes = self.classes.lock().unwrap();
        let mut written = self.written.lock().unwrap();
        let one = |row: Option<Value>| row.into_iter().collect::<Vec<_>>();
        let (request, rows) = if sql.starts_with("SELECT TimeChanged,") {
            let state = |(version, methods): &(String, Vec<&str>)| {
                let members = written.get(name).map_or(methods.len(), |written| *written);
                json!({"TimeChanged": version, "Members": members})
            };
            let class = classes.get(name).filter(|_| !self.is_gone(name));
            (format!("state {name}"), one(class.map(state)))
        } else if sql.starts_with("SELECT Name, TimeChanged") {
            let version = |name: &&str| {
                let (version, _) = classes.get(*name).filter(|_| !self.is_gone(name))?;
                Some(json!({"Name": name, "TimeChanged": version}))
            };
            // A class has one row, however often the list names it.
            let names: BTreeSet<&str> = params.iter().copied().collect();
            let rows = names.iter().filter_map(version).collect();
            (format!("versions {}", params.join(",")), rows)
        } else if sql.contains("FROM %Dictionary.CompiledClass WHERE Name") {
            let row = json!({"Name": name, "ClassType": "persistent"});
            (format!("class {name}"), one(classes.get(name).map(|_| row)))
        } else if sql.contains("FROM %Dictionary.ClassDefinition") {
            let row = classes.get(name).map(|_| json!({"Name": name}));
            (format!("defined {name}"), one(row))
        } else if sql.contains("FROM %Dictionary.CompiledMethod WHERE Parent") {
            let row = |method: &&str| {
                json!({
                    "Parent": name, "Name": method, "MemberType": "method", "Description": "",
                    "FormalSpec": "", "ReturnType": "", "ClassMethod": 1, "Deprecated": 0,
                    "SqlProc": 1, "SqlName": method,
                })
            };
            let mut methods = classes
                .get(name)
                .map_or(vec![], |(_, methods)| methods.clone());
            if let Some(written) = written.get_mut(name).filter(|n| **n < methods.len()) {
                methods.truncate(*written);
                *written += 1;
            }
            let left = self.compiles.load(Ordering::Relaxed);
            if let (true, Some((version, _))) = (left > 0, classes.get_mut(name)) {
                self.compiles.store(left - 1, Ordering::Relaxed);
                version.push('+');
            }
            (format!("members {name}"), methods.iter().map(row).collect())
        } else if sql.contains("%SQLUPPER(SqlTableName)") || sql.contains("m.SqlProc = 1") {
            let kind = if sql.contains("SqlProc") {
                "proc"
            } else {
                "table"
            };
            let table = format!("{name}.{}", params[1]).to_ascii_uppercase();
            let class = self.tables.lock().unwrap().get(&table).cloned();
            let class = class.filter(|class| !self.is_gone(class));
            let row = class.map(|class| json!({"Name": class}));
            (format!("{kind} {name}.{}", params[1]), one(row))
        } else if sql.contains("StudioOpenDialog") {
            let exists = self.docs.lock().unwrap().contains_key(name);
            (
                format!("obj {name}"),
                one(exists.then(|| json!({"Name": name}))),
            )
        } else {
            (format!("rows {name}"), vec![])
        };
        self.request(request)?;
        Ok(Value::Array(rows).to_string())
    }

    fn get_doc(&self, name: &str, version: Option<&str>) -> Result<Doc, String> {
        self.request(match version {
            Some(version) => format!("doc {name} @{version}"),
            None => format!("doc {name}"),
        })?;
        let gone = self.is_gone(name);
        let docs = self.docs.lock().unwrap();
        Ok(match docs.get(name).filter(|_| !gone) {
            None => Doc::Absent,
            Some((ts, _)) if version == Some(ts) => Doc::Unchanged,
            Some((ts, text)) => Doc::Content(DocText {
                text: text.clone(),
                version: ts.clone(),
            }),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn served() -> (Arc<FakeServer>, AtelierContext) {
        let server = Arc::new(FakeServer::default());
        let iris = server.context();
        (server, iris)
    }

    fn methods(iris: &dyn IrisContext, cls: &str) -> Vec<String> {
        let cls = iris.get_cls(cls).unwrap();
        cls.map_or(vec![], |cls| {
            cls.members.into_iter().map(|member| member.name).collect()
        })
    }

    // What reading a class asks: its rows, between two readings of its state.
    fn reading(cls: &str) -> Vec<String> {
        let requests = ["state", "class", "members", "rows", "rows", "state"];
        (requests.iter())
            .map(|request| format!("{request} {cls}"))
            .collect()
    }

    fn include(name: &str, define: &str) -> String {
        format!("ROUTINE {name} [Type=INC]\n#define {define}\n")
    }

    #[test]
    fn a_class_held_is_validated_by_its_time_changed_once_a_request() {
        let (server, iris) = served();
        let name = [(DocKind::Cls, "Lib.A".to_string())];
        server.class("Lib.A", "v1", &["Foo"]);
        assert_eq!(methods(&iris, "Lib.A"), ["Foo"]);
        assert_eq!(server.requests(), reading("Lib.A"));
        // The request that read it asks no more about it.
        server.class("Lib.A", "v2", &["Bar"]);
        assert!(iris.changed(&name).is_empty());
        // A lookup takes what is held as it is, in a later request too; `changed` validates it.
        iris.begin_request();
        assert_eq!(methods(&iris, "Lib.A"), ["Foo"]);
        assert!(server.requests().is_empty());
        assert_eq!(iris.changed(&name), name);
        let read_again = [vec!["versions Lib.A".to_string()], reading("Lib.A")].concat();
        assert_eq!(server.requests(), read_again);
        assert_eq!(methods(&iris, "Lib.A"), ["Bar"]);
        // Once in a request, and a change is reported once.
        assert!(iris.changed(&name).is_empty());
        assert!(server.requests().is_empty());
        // Unchanged, it costs its version alone.
        iris.begin_request();
        assert!(iris.changed(&name).is_empty());
        assert_eq!(server.requests(), ["versions Lib.A"]);
        // A compile that changes nothing changes the version, which is no change to its users.
        server.class("Lib.A", "v3", &["Bar"]);
        iris.begin_request();
        assert!(iris.changed(&name).is_empty());
        assert_eq!(server.requests(), read_again);
    }

    #[test]
    fn the_classes_a_document_took_are_validated_in_one_query() {
        let (server, iris) = served();
        let names: Vec<Name> = (1..=30)
            .map(|i| (DocKind::Cls, format!("Lib.C{i}")))
            .collect();
        for (_, name) in &names {
            server.class(name, "v1", &["Foo"]);
            assert_eq!(methods(&iris, name), ["Foo"]);
        }
        assert_eq!(server.requests().len(), 30 * 6);
        assert!(iris.changed(&names).is_empty());
        assert!(server.requests().is_empty());
        // The first name again fills the list to a power of two.
        iris.begin_request();
        assert!(iris.changed(&names).is_empty());
        let listed: Vec<&str> = names.iter().map(|(_, name)| name.as_str()).collect();
        let query = format!("versions {},Lib.C1,Lib.C1", listed.join(","));
        assert_eq!(server.requests(), [query]);
        assert!(iris.changed(&names).is_empty());
        assert!(server.requests().is_empty());
        // One that changed is read again; one that is gone is asked for its definition.
        server.class("Lib.C7", "v2", &["Bar"]);
        server.remove("Lib.C8");
        iris.begin_request();
        assert_eq!(iris.changed(&names), names[6..8]);
        let asked = server.requests();
        assert_eq!(asked[1..7], reading("Lib.C7"));
        assert_eq!(asked[7..], ["defined Lib.C8"]);
        assert_eq!(methods(&iris, "Lib.C7"), ["Bar"]);
        assert!(methods(&iris, "Lib.C8").is_empty());
        assert!(server.requests().is_empty());
    }

    #[test]
    fn more_classes_than_a_query_takes_are_validated_in_two() {
        let (server, iris) = served();
        let names: Vec<Name> = (0..=CLASSES_PER_QUERY)
            .map(|i| (DocKind::Cls, format!("Lib.C{i}")))
            .collect();
        for (_, name) in &names {
            assert!(methods(&iris, name).is_empty());
        }
        assert_eq!(server.requests().len(), names.len());
        server.class("Lib.C300", "v1", &["Foo"]);
        iris.begin_request();
        assert_eq!(iris.changed(&names), names[300..]);
        let asked = server.requests();
        assert_eq!(asked[1], "versions Lib.C300");
        assert_eq!(asked[2..], reading("Lib.C300"));
    }

    #[test]
    fn a_class_compiled_while_it_is_read_is_read_again_three_times_at_most() {
        let (server, iris) = served();
        let names = ["Lib.A", "Lib.B"].map(|name| (DocKind::Cls, name.to_string()));
        server.class("Lib.A", "v1", &["Foo"]);
        server.compile_during(2);
        assert_eq!(methods(&iris, "Lib.A"), ["Foo"]);
        assert_eq!(server.requests().len(), 3 * 6);
        // The third reading in vain is the failure of a class not held, asked about again.
        server.class("Lib.B", "v1", &["Foo"]);
        server.compile_during(3);
        let kept_changing = "it kept changing while it was read";
        assert_eq!(iris.get_cls("Lib.B").unwrap_err(), kept_changing);
        assert_eq!(server.requests().len(), 3 * 6);
        iris.begin_request();
        assert_eq!(iris.changed(&names), names[1..]);
        assert_eq!(methods(&iris, "Lib.B"), ["Foo"]);
        // One held keeps its copy and its version to the next request, and stops nothing else.
        server.class("Lib.A", "v2", &["Bar"]);
        server.class("Lib.B", "v2", &["Bar"]);
        server.compile_during(3);
        server.requests();
        iris.begin_request();
        assert_eq!(iris.changed(&names), names[1..]);
        assert_eq!(methods(&iris, "Lib.A"), ["Foo"]);
        assert_eq!(methods(&iris, "Lib.B"), ["Bar"]);
        assert_eq!(server.requests().len(), 1 + 3 * 6 + 6);
        iris.begin_request();
        assert_eq!(iris.changed(&names), names[..1]);
        assert_eq!(methods(&iris, "Lib.A"), ["Bar"]);
    }

    // The compile sets `TimeChanged` once, then writes the methods one after another.
    #[test]
    fn a_class_whose_members_are_being_written_is_read_again() {
        let (server, iris) = served();
        server.class("Lib.A", "v1", &["Foo", "Bar"]);
        server.writing("Lib.A", 1);
        assert_eq!(methods(&iris, "Lib.A"), ["Foo", "Bar"]);
        let twice = [reading("Lib.A"), reading("Lib.A")].concat();
        assert_eq!(server.requests(), twice);
        // Three readings in vain are the failure a class that keeps being compiled is.
        server.class("Lib.B", "v1", &["Foo", "Bar", "Baz", "Qux"]);
        server.writing("Lib.B", 1);
        let kept_changing = "it kept changing while it was read";
        assert_eq!(iris.get_cls("Lib.B").unwrap_err(), kept_changing);
        assert_eq!(server.requests().len(), 3 * 6);
    }

    #[test]
    fn a_class_that_appears_or_disappears_is_a_change() {
        let (server, iris) = served();
        let name = [(DocKind::Cls, "Lib.A".to_string())];
        assert!(methods(&iris, "Lib.A").is_empty());
        assert_eq!(server.requests(), ["state Lib.A"]);
        server.class("Lib.A", "v1", &["Foo"]);
        // A name never asked about costs nothing.
        let both = [name[0].clone(), (DocKind::Cls, "Lib.B".to_string())];
        iris.begin_request();
        assert_eq!(iris.changed(&both), name);
        let appeared = [vec!["versions Lib.A".to_string()], reading("Lib.A")].concat();
        assert_eq!(server.requests(), appeared);
        assert_eq!(methods(&iris, "Lib.A"), ["Foo"]);
        // One without a row keeps its copy while it has a definition: it is compiling.
        let asked = ["versions Lib.A", "defined Lib.A"];
        server.gone("Lib.A", 2);
        for _ in 0..2 {
            iris.begin_request();
            assert!(iris.changed(&name).is_empty());
            assert_eq!(server.requests(), asked);
            assert_eq!(methods(&iris, "Lib.A"), ["Foo"]);
        }
        // The same when the row goes while the class, compiled since, is read again.
        server.class("Lib.A", "v2", &["Bar"]);
        server.gone_after(1, "Lib.A", 1);
        iris.begin_request();
        assert!(iris.changed(&name).is_empty());
        let read = ["versions Lib.A", "state Lib.A", "defined Lib.A"];
        assert_eq!(server.requests(), read);
        assert_eq!(methods(&iris, "Lib.A"), ["Foo"]);
        iris.begin_request();
        assert_eq!(iris.changed(&name), name);
        assert_eq!(methods(&iris, "Lib.A"), ["Bar"]);
        // Without a definition either, it is gone.
        server.remove("Lib.A");
        server.requests();
        iris.begin_request();
        assert_eq!(iris.changed(&name), name);
        assert!(methods(&iris, "Lib.A").is_empty());
        assert_eq!(server.requests(), asked);
        iris.begin_request();
        assert!(iris.changed(&name).is_empty());
        assert_eq!(server.requests(), asked[..1]);
    }

    #[test]
    fn an_include_is_validated_by_the_version_its_text_came_with() {
        let (server, iris) = served();
        let name = [(DocKind::Inc, "Macros".to_string())];
        let text = || iris.get_inc("Macros").unwrap().map(|source| source.text);
        server.doc("Macros.inc", "t1", &include("Macros", "A 1"));
        assert!(text().unwrap().contains("A 1"));
        iris.begin_request();
        assert!(iris.changed(&name).is_empty());
        assert_eq!(server.requests(), ["doc Macros.inc", "doc Macros.inc @t1"]);
        // A lookup takes the text held as it is; `changed` finds the other, and reports it.
        server.doc("Macros.inc", "t2", &include("Macros", "B 2"));
        assert!(iris.changed(&name).is_empty());
        iris.begin_request();
        assert!(text().unwrap().contains("A 1"));
        assert_eq!(iris.changed(&name), name);
        assert!(text().unwrap().contains("B 2"));
        assert_eq!(server.requests(), ["doc Macros.inc @t1"]);
        // One that is gone is asked for once more: a save removes it for an instant.
        let twice = ["doc Macros.inc @t2", "doc Macros.inc @t2"];
        server.gone("Macros.inc", 1);
        iris.begin_request();
        assert!(iris.changed(&name).is_empty());
        assert_eq!(server.requests(), twice);
        // Gone, it is asked for without a version from then on.
        server.remove("Macros.inc");
        iris.begin_request();
        assert_eq!(iris.changed(&name), name);
        assert_eq!(text(), None);
        assert_eq!(server.requests(), twice);
        iris.begin_request();
        assert!(iris.changed(&name).is_empty());
        assert_eq!(server.requests(), ["doc Macros.inc"]);
    }

    #[test]
    fn a_document_is_none_without_content_and_asked_for_without_an_empty_version() {
        let (server, iris) = served();
        let name = [(DocKind::Inc, "Bare".to_string())];
        server.doc("Empty.inc", "t1", "");
        assert_eq!(iris.get_inc("Empty"), Ok(None));
        server.doc("Bare.inc", "", &include("Bare", "A 1"));
        assert!(iris.get_inc("Bare").unwrap().is_some());
        server.requests();
        iris.begin_request();
        assert!(iris.changed(&name).is_empty());
        assert_eq!(server.requests(), ["doc Bare.inc"]);
        // A host that answers a text without a version, then that it is unchanged: to no
        // version, that is none.
        struct Once(AtomicBool);
        impl Atelier for Once {
            fn query(&self, _: &str, _: &[&str]) -> Result<String, String> {
                Ok("[]".into())
            }
            fn get_doc(&self, _: &str, _: Option<&str>) -> Result<Doc, String> {
                Ok(match self.0.swap(true, Ordering::Relaxed) {
                    true => Doc::Unchanged,
                    false => Doc::Content(DocText {
                        text: include("Bare", "A 1"),
                        version: String::new(),
                    }),
                })
            }
        }
        let iris = AtelierContext::validating(Once(AtomicBool::new(false)));
        assert!(iris.get_inc("Bare").unwrap().is_some());
        iris.begin_request();
        assert_eq!(iris.changed(&name), name);
        assert_eq!(iris.get_inc("Bare"), Ok(None));
    }

    #[test]
    fn a_routines_labels_are_read_again_from_another_version_only() {
        let (server, iris) = served();
        let name = [(DocKind::Rtn, "Util".to_string())];
        let labels = || {
            let routine = iris.get_rtn("Util").unwrap()?;
            let labels = routine.labels.unwrap_or_default();
            Some(labels.into_iter().map(|l| l.name).collect::<Vec<_>>())
        };
        server.doc("Util.mac", "t1", "ROUTINE Util\nFoo(a)\n Quit\n");
        assert_eq!(labels().unwrap(), ["Foo"]);
        assert_eq!(server.requests(), ["doc Util.int", "doc Util.mac"]);
        iris.begin_request();
        assert!(iris.changed(&name).is_empty());
        assert_eq!(server.requests(), ["doc Util.int", "doc Util.mac @t1"]);
        // Another body under the same labels is no change to who calls them.
        server.doc("Util.mac", "t2", "ROUTINE Util\nFoo(a)\n Quit 1\n");
        iris.begin_request();
        assert!(iris.changed(&name).is_empty());
        assert_eq!(server.requests(), ["doc Util.int", "doc Util.mac @t1"]);
        // The labels are read from a text once: a mark on those held stays while the text does.
        iris.rtn_cache.lock().unwrap().get_mut("Util").unwrap().1 = Some(RoutineInfo::default());
        iris.begin_request();
        assert!(iris.changed(&name).is_empty());
        assert_eq!(labels().unwrap(), [""; 0]);
        server.doc("Util.mac", "t3", "ROUTINE Util\nBar(a)\n Quit\n");
        iris.begin_request();
        assert_eq!(iris.changed(&name), name);
        assert_eq!(labels().unwrap(), ["Bar"]);
        // Without source, its OBJ says whether it exists: asked again, having no version.
        server.remove("Util.mac");
        server.doc("Util.obj", "", "");
        server.requests();
        iris.begin_request();
        assert_eq!(iris.changed(&name), name);
        assert_eq!(labels().unwrap(), [""; 0]);
        let gone = ["doc Util.int", "doc Util.mac @t3", "doc Util.mac @t3"];
        assert_eq!(server.requests(), [&gone[..], &["obj Util.obj"]].concat());
        server.remove("Util.obj");
        iris.begin_request();
        assert_eq!(iris.changed(&name), name);
        assert_eq!(labels(), None);
        let probed = ["doc Util.int", "doc Util.mac", "obj Util.obj"];
        assert_eq!(server.requests(), probed);
    }

    #[test]
    fn a_sql_name_has_no_version_and_is_asked_again_once_a_request() {
        let (server, iris) = served();
        let name = [(DocKind::Cls, crate::sql_key("table", "Lib", "Thing"))];
        assert_eq!(iris.find_cls_by_sql("Lib", "Thing"), Ok(None));
        assert_eq!(server.requests(), ["table Lib.Thing", "rows Lib"]);
        server.table("LIB.THING", "Lib.A");
        assert!(iris.changed(&name).is_empty());
        assert!(server.requests().is_empty());
        iris.begin_request();
        assert_eq!(iris.find_cls_by_sql("Lib", "Thing"), Ok(None));
        assert_eq!(iris.changed(&name), name);
        assert_eq!(server.requests(), ["table Lib.Thing"]);
        let found = Ok(Some("Lib.A".to_string()));
        assert_eq!(iris.find_cls_by_sql("lib", "thing"), found);
        assert!(iris.changed(&name).is_empty());
        assert!(server.requests().is_empty());
        // While its class compiles, without a row and with a definition, the name stands; with
        // the row back, it is asked again.
        let asked = ["table Lib.Thing", "rows Lib", "versions Lib.A"];
        server.class("Lib.A", "v1", &[]);
        for (answers, then) in [(2, "defined Lib.A"), (1, "table Lib.Thing")] {
            server.gone("Lib.A", answers);
            iris.begin_request();
            assert!(iris.changed(&name).is_empty());
            assert_eq!(server.requests(), [&asked[..], &[then]].concat());
            assert_eq!(iris.find_cls_by_sql("Lib", "Thing"), found);
        }
        // A class that is compiled and no longer the table is believed.
        server.remove("LIB.THING");
        iris.begin_request();
        assert_eq!(iris.changed(&name), name);
        assert_eq!(server.requests(), [&asked[..], &asked[..2]].concat());
        assert_eq!(iris.find_cls_by_sql("Lib", "Thing"), Ok(None));
    }

    #[test]
    fn a_request_that_fails_keeps_what_is_held_and_a_second_ends_the_validation() {
        let (server, iris) = served();
        let names = [
            (DocKind::Cls, "Lib.A".to_string()),
            (DocKind::Inc, "One".to_string()),
            (DocKind::Inc, "Two".to_string()),
        ];
        server.class("Lib.A", "v1", &["Foo"]);
        assert_eq!(methods(&iris, "Lib.A"), ["Foo"]);
        for name in ["One", "Two"] {
            server.doc(&format!("{name}.inc"), "t1", &include(name, "A 1"));
            assert!(iris.get_inc(name).unwrap().is_some());
        }
        server.requests();
        // A server that is down is asked twice in a request, not once for each name.
        server.class("Lib.A", "v2", &["Bar"]);
        server.down(true);
        iris.begin_request();
        assert!(iris.changed(&names).is_empty());
        assert_eq!(server.requests(), ["versions Lib.A", "doc One.inc @t1"]);
        assert!(iris.changed(&names).is_empty());
        assert_eq!(methods(&iris, "Lib.A"), ["Foo"]);
        assert!(iris.get_inc("Two").unwrap().is_some());
        assert!(server.requests().is_empty());
        // The next request asks again.
        server.down(false);
        iris.begin_request();
        assert_eq!(iris.changed(&names), names[..1]);
        assert_eq!(methods(&iris, "Lib.A"), ["Bar"]);
        // One request that fails is asked no more in its request, and stops nothing else; a
        // class that keeps changing while it is read is no request that failed.
        server.failing(&["doc One.inc"]);
        server.doc("One.inc", "t2", &include("One", "B 2"));
        server.doc("Two.inc", "t2", &include("Two", "B 2"));
        server.class("Lib.A", "v3", &["Baz"]);
        server.compile_during(3);
        server.requests();
        iris.begin_request();
        assert_eq!(iris.changed(&names), names[2..]);
        assert!(iris.changed(&names).is_empty());
        let asked = server.requests();
        assert_eq!(asked.len(), 1 + 3 * 6 + 2);
        assert_eq!(asked[19..], ["doc One.inc @t1", "doc Two.inc @t1"]);
    }

    #[test]
    fn a_lookup_that_fails_is_held_as_the_failure_and_asked_about_again() {
        let (server, iris) = served();
        let names = [
            (DocKind::Cls, "Lib.A".to_string()),
            (DocKind::Cls, "Lib.None".to_string()),
            (DocKind::Inc, "Macros".to_string()),
            (DocKind::Rtn, "Util".to_string()),
            (DocKind::Cls, crate::sql_key("table", "Lib", "Thing")),
        ];
        let held = [(DocKind::Cls, "Lib.Held".to_string())];
        server.class("Lib.A", "v1", &["Foo"]);
        server.class("Lib.Held", "v1", &["Foo"]);
        server.doc("Macros.inc", "t1", &include("Macros", "A 1"));
        server.doc("Util.mac", "t1", "ROUTINE Util\nFoo(a)\n Quit\n");
        server.table("LIB.THING", "Lib.A");
        assert_eq!(methods(&iris, "Lib.Held"), ["Foo"]);
        server.requests();
        let lookups = || {
            assert_eq!(iris.get_cls("Lib.A").unwrap_err(), "down");
            assert_eq!(iris.get_cls("Lib.None").unwrap_err(), "down");
            assert_eq!(iris.get_inc("Macros").unwrap_err(), "down");
            assert_eq!(iris.get_rtn("Util").unwrap_err(), "down");
            assert_eq!(iris.find_cls_by_sql("Lib", "Thing").unwrap_err(), "down");
        };
        // Each is asked once in its request; two requests that failed end its validation.
        server.down(true);
        iris.begin_request();
        lookups();
        assert_eq!(server.requests().len(), 5);
        lookups();
        assert!(iris.changed(&names).is_empty());
        assert!(iris.changed(&held).is_empty());
        assert!(server.requests().is_empty());
        // While the server fails, a later request finds no change, in two requests at most.
        iris.begin_request();
        lookups();
        assert!(iris.changed(&names).is_empty());
        let asked = ["versions Lib.A,Lib.None", "doc Macros.inc"];
        assert_eq!(server.requests(), asked);
        // Once it answers, each answer is a change, that there is no such class too.
        server.down(false);
        iris.begin_request();
        assert_eq!(iris.changed(&names), names);
        assert_eq!(methods(&iris, "Lib.A"), ["Foo"]);
        assert!(iris.get_inc("Macros").unwrap().is_some());
        assert!(iris.get_rtn("Util").unwrap().is_some());
        let found = Ok(Some("Lib.A".to_string()));
        assert_eq!(iris.find_cls_by_sql("Lib", "Thing"), found);
    }

    // Through an `Arc` as through the chain.
    #[test]
    fn a_name_a_declaration_file_ahead_answers_is_never_asked_of_the_server() {
        let (server, iris) = served();
        let declarations = br#"{"version":"1.0.0","namespace":"%SYS","classes":{"Lib.A":{"header":"Class Lib.A","members":[{"header":"ClassMethod Declared()"}]}},"includes":{},"routines":{}}"#;
        let declarations = crate::Declarations::from_bytes(declarations).unwrap();
        let chain = crate::Chain(vec![Box::new(declarations), Box::new(Arc::new(iris))]);
        server.class("Lib.A", "v1", &["Foo"]);
        server.class("Lib.B", "v1", &["Foo"]);
        let names = ["Lib.A", "Lib.B"].map(|name| (DocKind::Cls, name.to_string()));
        assert_eq!(methods(&chain, "Lib.A"), ["Declared"]);
        assert_eq!(methods(&chain, "Lib.B"), ["Foo"]);
        server.class("Lib.A", "v2", &["Bar"]);
        server.class("Lib.B", "v2", &["Bar"]);
        chain.begin_request();
        assert_eq!(chain.changed(&names), names[1..]);
        assert_eq!(methods(&chain, "Lib.A"), ["Declared"]);
        let asked = server.requests();
        assert!(
            !asked.iter().any(|request| request.contains("Lib.A")),
            "{asked:?}"
        );
    }

    #[test]
    fn natively_an_answer_is_held_for_its_hour_and_nothing_is_validated() {
        let server = Arc::new(FakeServer::default());
        let iris = AtelierContext::from(server.clone());
        let names = [
            (DocKind::Cls, "Lib.A".to_string()),
            (DocKind::Rtn, "Util".to_string()),
        ];
        let label = || {
            let labels = iris.get_rtn("Util").unwrap().unwrap().labels.unwrap();
            labels[0].name.clone()
        };
        server.class("Lib.A", "v1", &["Foo"]);
        server.doc("Util.mac", "", "ROUTINE Util\nFoo(a)\n Quit\n");
        server.doc("Macros.inc", "t1", &include("Macros", "A 1"));
        assert_eq!(methods(&iris, "Lib.A"), ["Foo"]);
        assert_eq!(label(), "Foo");
        assert!(iris.get_inc("Macros").unwrap().is_some());
        let asked = ["class", "members", "rows", "rows"].map(|request| format!("{request} Lib.A"));
        assert_eq!(server.requests()[..4], asked);
        server.class("Lib.A", "v2", &["Bar"]);
        server.doc("Util.mac", "", "ROUTINE Util\nBar(a)\n Quit\n");
        iris.begin_request();
        assert!(iris.changed(&names).is_empty());
        assert_eq!(methods(&iris, "Lib.A"), ["Foo"]);
        assert_eq!(label(), "Foo");
        assert!(server.requests().is_empty());
        // Past its hour a document is read again, as one never read and by a lookup alone,
        // and with it the labels of a routine, though the document came without a version.
        let Some(past) = Instant::now().checked_sub(CACHE_TTL) else {
            return;
        };
        for held in iris.routine_cache.lock().unwrap().values_mut() {
            held.asked = Asked::At(past);
        }
        assert!(iris.changed(&names).is_empty());
        assert!(server.requests().is_empty());
        assert_eq!(label(), "Bar");
        assert!(iris.get_inc("Macros").unwrap().is_some());
        let read = ["doc Util.int", "doc Util.mac", "doc Macros.inc"];
        assert_eq!(server.requests(), read);
    }

    #[test]
    fn a_collection_property_keeps_its_element_type() {
        let list = property_type(Some("list"), Some("%String".into()), false, None);
        assert_eq!(list.collection, Some(CollectionKind::List));
        assert_eq!(list.t.as_deref(), Some("%String"));
        let array = property_type(Some("array"), Some("Foo.Bar".into()), false, None);
        assert_eq!(array.collection, Some(CollectionKind::Array));
        assert_eq!(
            property_type(None, Some("%String".into()), false, None).collection,
            None
        );
    }

    #[test]
    fn a_quoted_member_name_is_what_is_between_the_quotes() {
        let row = serde_json::json!({"parent": "A", "Name": "\"_isLabeled\"", "MemberType": "method", "Description": "", "FormalSpec": "", "ReturnType": "%Boolean", "ClassMethod": 0, "Deprecated": 0});
        let info = member_row_to_info(serde_json::from_value(row).unwrap());
        assert_eq!(info.name, "_isLabeled");
    }

    #[test]
    fn assemble_groups_member_rows_by_their_parent_class() {
        let class_rows = vec![
            serde_json::json!({"Name": "A.B", "Super": "%RegisteredObject", "ClassType": ""}),
            serde_json::json!({"Name": "A.C", "Super": "", "Inheritance": "right", "ClassType": "datatype", "Deprecated": 1}),
        ];
        let member_rows: Vec<MemberRow> = [
            serde_json::json!({"parent": "A.C", "Name": "P", "MemberType": "property", "Description": "", "FormalSpec": "", "ReturnType": "%String", "ClassMethod": 0, "Deprecated": 0}),
            serde_json::json!({"parent": "A.B", "Name": "M", "MemberType": "method", "Description": "", "FormalSpec": "x:%String", "ReturnType": "%Status", "ClassMethod": 1, "Deprecated": 0}),
            serde_json::json!({"Parent": "A.B", "Name": "", "MemberType": "method", "Description": "", "FormalSpec": "", "ReturnType": "", "ClassMethod": 0, "Deprecated": 0}),
            serde_json::json!({"parent": "A.C", "Name": "ByP", "MemberType": "index", "Description": "", "FormalSpec": "P,Tags(ELEMENTS)", "ReturnType": "", "ClassMethod": 0, "Deprecated": 0}),
            serde_json::json!({"parent": "A.C", "Name": "ByExactP", "MemberType": "index", "Description": "", "FormalSpec": "P:Exact", "ReturnType": "", "ClassMethod": 0, "Deprecated": 0, "IndexType": "index", "IndexUnique": true, "IndexData": "P,Q", "IndexSqlName": "ByExactP", "IndexCondition": "P > 1"}),
        ]
        .into_iter()
        .map(|row| serde_json::from_value(row).unwrap())
        .collect();
        let storages = [("A.B".to_string(), "%Storage.Persistent".to_string())].into();
        let classes = assemble(class_rows, member_rows, &storages);
        assert_eq!(classes.len(), 2);
        let b = &classes["A.B"];
        assert_eq!(b.extends, vec!["%RegisteredObject"]);
        assert_eq!(b.storage.as_deref(), Some("%Storage.Persistent"));
        assert!(classes["A.C"].storage.is_none());
        assert_eq!(b.class_type, None);
        assert_eq!(b.members.len(), 1, "the nameless row is dropped");
        assert_eq!(b.members[0].name, "M");
        assert!(matches!(b.members[0].kind, MemberKind::ClassMethod(_)));
        let c = &classes["A.C"];
        assert!(c.deprecated);
        assert_eq!(c.class_type, Some(crate::bindings::ClassType::Datatype));
        assert_eq!(c.inheritance, Some(crate::bindings::Inheritance::Right));
        assert_eq!(b.inheritance, None);
        assert_eq!(c.members[0].name, "P");
        let key = |property: &str, subscript, collation: Option<&str>| IndexKey {
            property: property.to_string(),
            subscript,
            collation: collation.map(str::to_string),
        };
        let MemberKind::Index(by_p) = &c.members[1].kind else {
            panic!("{:?}", c.members[1].kind)
        };
        assert_eq!(
            by_p.on.as_deref(),
            Some(
                &[
                    key("P", None, None),
                    key("Tags", Some(IndexSubscript::Elements), None)
                ][..]
            )
        );
        assert!(!by_p.unique && by_p.type_.is_none());
        let MemberKind::Index(by_exact_p) = &c.members[2].kind else {
            panic!("{:?}", c.members[2].kind)
        };
        assert_eq!(
            by_exact_p.on.as_deref(),
            Some(&[key("P", None, Some("Exact"))][..])
        );
        assert!(by_exact_p.unique && by_exact_p.type_.is_none());
        assert_eq!(by_exact_p.data, ["P", "Q"]);
        assert_eq!(by_exact_p.condition.as_deref(), Some("P > 1"));
        assert!(
            by_exact_p.sql_name.is_none(),
            "the default SqlName is the index's name"
        );
    }

    #[test]
    fn a_host_answers_the_lookups_through_its_own_atelier() {
        struct Docs;
        impl Atelier for Docs {
            fn query(&self, _: &str, _: &[&str]) -> Result<String, String> {
                Ok("[]".into())
            }
            fn get_doc(&self, name: &str, _: Option<&str>) -> Result<Doc, String> {
                Ok(if name == "Util.mac" {
                    Doc::Content(DocText {
                        text: "ROUTINE Util\nFoo(a)\n Quit".into(),
                        version: String::new(),
                    })
                } else {
                    Doc::Absent
                })
            }
            fn doc_uri(&self, name: &str) -> Option<String> {
                Some(format!("isfs://srv/{name}"))
            }
        }
        let iris = AtelierContext::from(Docs);
        let util = iris.get_rtn("Util").unwrap().unwrap();
        assert_eq!(util.uri.as_deref(), Some("isfs://srv/Util.mac"));
        let labels: Vec<_> = (util.labels.unwrap().iter())
            .map(|label| label.name.clone())
            .collect();
        assert_eq!(labels, ["Foo"]);
        assert!(iris.get_inc("Util").unwrap().is_none());
        assert!(iris.get_rtn("NoSuchRoutine").unwrap().is_none());
        assert!(iris.get_cls("No.Such.Class").unwrap().is_none());
    }

    #[test]
    fn a_class_from_the_host_is_located_at_the_hosts_uri() {
        struct One;
        impl Atelier for One {
            fn query(&self, sql: &str, _: &[&str]) -> Result<String, String> {
                Ok(if sql.contains("%Dictionary.CompiledClass ") {
                    r#"[{"Name": "A.B", "Super": "%RegisteredObject"}]"#
                } else if sql.contains("%Dictionary.CompiledMethod") {
                    r#"[{"parent": "A.B", "Name": "M", "MemberType": "method", "Description": "", "FormalSpec": "", "ReturnType": "", "ClassMethod": 1, "Deprecated": 0}]"#
                } else {
                    "[]"
                }
                .into())
            }
            fn get_doc(&self, _: &str, _: Option<&str>) -> Result<Doc, String> {
                Ok(Doc::Absent)
            }
            fn doc_uri(&self, name: &str) -> Option<String> {
                Some(format!("isfs://srv/{name}"))
            }
        }
        let cls = AtelierContext::from(One).get_cls("A.B").unwrap().unwrap();
        assert_eq!(cls.uri.as_deref(), Some("isfs://srv/A.B.cls"));
        assert_eq!(cls.members[0].uri, cls.uri);
    }

    #[test]
    fn doc_basename_strips_the_extension() {
        assert_eq!(doc_basename("Foo.Bar.inc"), "Foo.Bar");
    }

    #[test]
    fn parses_a_normal_and_variadic_arg_with_types_and_a_default() {
        let (normal, variadic) =
            parse_formal_spec(r#"*out:%String,&ref:%Integer,x:%String="a",y..."#);
        assert_eq!(normal.len(), 3);
        assert_eq!(normal[0].mode, Some(RefMode::Output));
        assert_eq!(normal[0].name, "out");
        assert_eq!(normal[0].t, Some("%String".to_string()));
        assert_eq!(normal[1].mode, Some(RefMode::ByRef));
        assert_eq!(normal[1].name, "ref");
        assert_eq!(normal[1].t, Some("%Integer".to_string()));
        assert_eq!(normal[2].mode, None);
        assert_eq!(normal[2].name, "x");
        assert_eq!(normal[2].t, Some("%String".to_string()));
        assert_eq!(normal[2].default, Some("\"a\"".to_string()));
        let variadic = variadic.unwrap();
        assert_eq!(variadic.name, "y");
    }

    #[test]
    fn parses_a_default_containing_a_comma_inside_quotes() {
        let (normal, _) = parse_formal_spec(r#"x:%String="a,b""#);
        assert_eq!(normal.len(), 1);
        assert_eq!(normal[0].name, "x");
        assert_eq!(normal[0].t, Some("%String".to_string()));
    }

    #[test]
    fn parses_a_type_containing_a_comma_inside_parens() {
        let (normal, _) = parse_formal_spec("x:%String(MAXLEN=50,MINLEN=1)");
        assert_eq!(normal.len(), 1);
        assert_eq!(normal[0].name, "x");
        assert_eq!(normal[0].t, Some("%String(MAXLEN=50,MINLEN=1)".to_string()));
    }

    #[test]
    fn a_query_whose_execute_method_has_no_parameters_keeps_its_own() {
        let member = |name: &str, kind| MemberInfo {
            doc: String::new(),
            name: name.into(),
            aliases: vec![],
            deprecated: false,
            final_: false,
            kind,
            uri: None,
            origin: None,
        };
        let signature = |normal| Signature {
            normal,
            variadic: None,
            t: None,
            procedure_block: None,
            sql: None,
        };
        let x = NormalArg {
            mode: None,
            name: "x".into(),
            t: Some("%String".into()),
            default: None,
        };
        let mut members = vec![
            member("Q", MemberKind::Query(signature(vec![x]))),
            member("QExecute", MemberKind::ClassMethod(signature(vec![]))),
        ];
        drop_query_methods(&mut members);
        let [query] = &members[..] else {
            panic!("{members:?}")
        };
        let MemberKind::Query(sig) = &query.kind else {
            panic!("{query:?}")
        };
        assert_eq!(sig.normal.len(), 1);
    }

    #[test]
    fn an_unreadable_formal_spec_takes_any_arguments() {
        let (normal, variadic) = parse_formal_spec("x:%String=((");
        assert!(normal.is_empty());
        assert!(variadic.is_some());
    }

    #[test]
    fn empty_formal_spec_has_no_args() {
        let (normal, variadic) = parse_formal_spec("");
        assert!(normal.is_empty());
        assert!(variadic.is_none());
    }

    #[test]
    fn parses_a_default_containing_a_macro_or_a_nested_call() {
        let (normal, _) = parse_formal_spec(r#"sc:%Status=$$$OK,l=$lb(1,"a,b",$g(x)),o={{}}"#);
        let defaults: Vec<_> = normal.iter().map(|arg| arg.default.as_deref()).collect();
        assert_eq!(
            defaults,
            [Some("$$$OK"), Some(r#"$lb(1,"a,b",$g(x))"#), Some("{{}}")]
        );
    }
}
