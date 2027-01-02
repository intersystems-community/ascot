//! A type checker and code intelligence engine for InterSystems ObjectScript, with a grammar-only
//! parser for embedded IRIS SQL (SQL itself isn't type-checked yet).
//!
//! Most consumers want [`Workspace`] (a [`bindings::GuestWorkspace`] impl): open document text
//! by uri, then ask for diagnostics, inlay hints, hover info, or a go-to-definition target.
//! It's incremental — reopening a uri with the same text is cheap, and only whatever actually
//! depends on a changed file gets rechecked. `#include`/`##class`/label references are resolved
//! against every other document already open in the same `Workspace`.
//!
//! ```
//! use ascot::Workspace;
//! use ascot::bindings::GuestWorkspace;
//!
//! let workspace = Workspace::new();
//! workspace.open(
//!     "Test.cls".to_string(),
//!     "Class Test.Foo {\nClassMethod Bar() {\n set x = 1\n}\n}\n".to_string(),
//! );
//! let diagnostics = workspace.diagnostics("Test.cls".to_string());
//! assert_eq!(diagnostics.len(), 1); // `x` is assigned but never read
//! ```
//!
//! For lower-level access — parsing a class/routine into an AST directly, without the
//! workspace/caching layer — see [`cos`] (grammar) and [`check`] (the type checker built on it).
//! `lsp` and `mcp` (modules behind the features of those names) wrap the same [`Workspace`] as a
//! stdio LSP server and an MCP server, respectively; both are also available as `ascot lsp`/`ascot mcp`
//! from the CLI binary.
//!
//! # Where things live
//!
//! - `tygr-objectscript/` (separate crate): the ObjectScript and SQL grammars; parsing only.
//! - `details.rs`: digests a parsed class/routine into the facts the rest of the crate needs.
//! - `macro_expand.rs`: `#define`/`#include` expansion for routines, plus the source map that
//!   points diagnostics back at the unexpanded text.
//! - `check/`: the type checker, producing diagnostics and inlay hints.
//! - this file: the `Workspace`. Document cache, dependency tracking, incremental rechecking,
//!   and the hover/definition/references/symbol queries built on the above.
//! - `bindings.rs`: the WIT-generated types shared by every front end, and the wasm export.
//! - `render.rs`: Markdown formatting for hover text.
//! - `lsp.rs`, `mcp.rs`, `main.rs`: front ends (editor protocol, AI-agent protocol, CLI).
//! - `atelier.rs`: the `IrisContext` ascot makes out of the two Atelier REST API requests, a
//!   host's or its own connection's (native only).
//! - `iris.rs`: declaration files, answering `IrisContext` offline (native only).

#![recursion_limit = "256"]
mod atelier;
pub mod bindings;
mod cache;
pub mod check;
#[cfg(all(not(target_arch = "wasm32"), feature = "declare"))]
mod declare;
mod declared;
mod details;
pub mod diagnostic_filter;
#[cfg(all(not(target_arch = "wasm32"), feature = "network"))]
mod download;
pub mod format;
#[cfg(not(target_arch = "wasm32"))]
mod iris;
#[cfg(all(not(target_arch = "wasm32"), feature = "network"))]
mod iris_connection;
#[cfg(all(not(target_arch = "wasm32"), feature = "lsp"))]
pub mod lsp;
mod macro_expand;
mod mask;
#[cfg(all(not(target_arch = "wasm32"), feature = "mcp"))]
pub mod mcp;
pub mod reference;
#[cfg(not(target_arch = "wasm32"))]
mod release;
mod render;
pub mod report;
#[cfg(all(not(target_arch = "wasm32"), feature = "analyze"))]
pub mod sarif;
#[cfg(not(target_arch = "wasm32"))]
pub mod settings;
pub mod style;
pub use atelier::{Atelier, AtelierContext};
pub use declared::Declarations;
#[cfg(all(not(target_arch = "wasm32"), feature = "network"))]
pub use download::declare_release;
#[cfg(not(target_arch = "wasm32"))]
pub use iris::{
    DEFAULT_NAMESPACE as DEFAULT_IRIS_NAMESPACE, LATEST as LATEST_IRIS, NONE as NO_IRIS,
    open as open_iris, open_all as open_iris_all,
};
#[cfg(all(not(target_arch = "wasm32"), feature = "network"))]
pub use iris_connection::RawAtelier;
pub(crate) use macro_expand::{Definitions, MacroDefinitions, SourceMap};
#[cfg(not(target_arch = "wasm32"))]
pub use release::{BUNDLED_DECLARATIONS, BundledDeclarations, DEFAULT_RELEASE};
use tygr_objectscript::cos::ClassDefinitionHeader;
pub use tygr_objectscript::{cos, sql};

use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet, HashMap, HashSet, hash_map::Entry},
    hash::Hash,
    sync::Arc,
};

use details::Positions;
use tygr::{OLC, Parse, Print};

use crate::{
    bindings::{Diagnostic, InlayHint, Location, MemberInfo, Position, Style},
    check::WorkspaceEnv,
    cos::Routine,
    details::{ClassDetails, MemberDetails, MemberKindSpecificDetails, WithRange, with_range_name},
};

// The only thing that decides how a document is analyzed: `.cls` files are checked as classes;
// `.inc` files are never checked standalone, only pulled in via another file's `#include`; `.mac`
// and `.int` routines are otherwise identical for our purposes, so share one variant.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DocKind {
    Cls,
    Inc,
    Rtn,
}

// A header name qualified by kind: `#include X` and `$$^X` are different lookups.
pub(crate) type Name = (DocKind, String);

// The `Cls` name of every table and procedure the workspace projects, what a suggestion is drawn
// from: a class document that opens, changes or closes stales who took it.
pub(crate) const SQL_NAMES: &str = "SQL NAMES";

// The `Inc` names of what is built from include files once for all: a space keeps each from being
// an include's.
pub(crate) const ERROR_NAMES: &str = "ERROR NAMES";
pub(crate) const IMPLICIT_DEFINITIONS: &str = "IMPLICIT DEFINITIONS";

// The `Cls` name a lookup by SQL name goes under: its space keeps it from being a class's.
pub(crate) fn sql_key(kind: &str, schema: &str, name: &str) -> String {
    format!("{kind} {schema}.{name}").to_ascii_uppercase()
}

// The path of a uri reference, split as RFC 3986's appendix B does: the scheme and authority off
// the front, the query and fragment off the back, nothing validated. A file path passes through
// whole. VS Code's server folders give `isfs://host:namespace/Pkg/Cls.cls?generated=1`, whose
// authority is no host and port, so both the WHATWG `url` crate and a strict RFC 3986 parser
// refuse it.
fn uri_path(uri: &str) -> &str {
    let rest = match uri.split_once(':') {
        Some((scheme, rest)) if scheme.len() > 1 && !scheme.contains(['/', '\\', '?', '#']) => rest,
        _ => return uri,
    };
    let rest = match rest.strip_prefix("//") {
        Some(authority) => authority
            .find(['/', '?', '#'])
            .map_or("", |at| &authority[at..]),
        None => rest,
    };
    rest.split(['?', '#']).next().unwrap_or(rest)
}

impl DocKind {
    // Purely a function of the extension of `uri`'s path -- known even for a uri that failed
    // tier A (or was never opened at all), unlike anything actually stored in `doc_cache`.
    pub fn from_uri(uri: &str) -> Option<Self> {
        let ext = uri_path(uri).rsplit('.').next()?.to_ascii_lowercase();
        match ext.as_str() {
            "cls" => Some(DocKind::Cls),
            "inc" => Some(DocKind::Inc),
            "mac" | "int" => Some(DocKind::Rtn),
            _ => None,
        }
    }

    fn syntax_scope(self) -> check::SyntaxScope {
        match self {
            DocKind::Cls => check::SyntaxScope::ClassDefinition,
            DocKind::Rtn => check::SyntaxScope::Routine,
            DocKind::Inc => check::SyntaxScope::IncludeFile,
        }
    }
}

// A routine's macro-expanded form — the expensive part of analyzing it. Unlike `ClassDetails`,
// this depends on more than just the routine's own text: expansion inlines every `#include`d
// `.inc` file's content, so a change to any of its dependencies (recorded via
// `SourceMap::include_names`) drops it too, not just its own edit.
pub(crate) struct RtnDetails {
    pub(crate) routine: Routine,
    pub(crate) map: SourceMap,
    pub(crate) definitions: MacroDefinitions,
}

// A document's own text plus its cheap, header-only parse (just the name -- that's all a
// name-based lookup, e.g. `query-cls`/`workspace-symbol`/`resolve_*_uri`, ever needs from it),
// plus whatever tier B/C payload `ensure_details` has computed on top of it so far. A
// `DocCache` only ever exists once this much has succeeded -- a uri whose header fails to
// parse is `Err`, right in `WorkspaceStruct::doc_cache`, with no `DocCache` at all (see `open`).
struct DocCache {
    kind: DocKind,
    // Normalized (see `normalize_class_name`) for a class, as written for a routine or `.inc`.
    name: WithRange<String>,
    generated: bool,
    text: String,
    details: Option<Result<DocDetails, Vec<Diagnostic>>>,
}

// Tier B (the full, kind-specific parse) plus tier C (the check built on top of it, for the two
// kinds that have one) -- computed and cached by `ensure_details`. Which variant a given `uri`
// produces is purely a function of `DocKind::from_uri(uri)`, not of anything stored here.
#[derive(Clone)]
enum DocDetails {
    Cls(Arc<ClassDetails>, Option<CachedCheck>),
    Rtn(Arc<RtnDetails>, Option<CachedCheck>),
    Inc(Arc<cos::RoutineWithMacro>),
}

impl DocCache {
    // Whether `ensure_checked` still has something to compute: an include file has no check of
    // its own, and details that are an `Err` have no slot to keep one in.
    fn pending(&self) -> bool {
        matches!(
            self.details,
            None | Some(Ok(DocDetails::Cls(_, None) | DocDetails::Rtn(_, None)))
        )
    }
}

// The output of actually running the checker: diagnostics, inlay hints, and go-to-definition
// references all come from the same traversal, so they're computed and cached together.
#[derive(Clone, Default)]
struct CachedCheck {
    outputs: check::Outputs,
    line_filters: diagnostic_filter::LineFilters,
    // Every style finding that has a fix, with its edit, in the edits' order; two may overlap.
    // Shared, since every lookup of the document clones its check.
    fixes: Arc<[(Diagnostic, Vec<format::Edit>)]>,
}

#[derive(Default)]
pub struct WorkspaceStruct {
    // `RefCell` wraps only the `Ok` side -- per-entry, not around the whole map, so mutating
    // one uri's cached tiers (e.g. resolving a `#include` mid-expansion) can't conflict with
    // any other uri's; an `Err` entry is inert, only ever changing by `open` replacing it.
    pub(crate) doc_cache: BTreeMap<String, Result<RefCell<DocCache>, Diagnostic>>,
    // Name -> the names it looked up when last checked (found or not), and the reverse. Keyed by
    // name, not uri, so a lookup that found nothing is still an edge: whichever document later
    // claims the name stales its dependents like any other change of owner (`invalidate_name`).
    depends_on: RefCell<HashMap<Name, HashSet<Name>>>,
    dependents: RefCell<HashMap<Name, HashSet<Name>>>,
    // Name -> uri, populated as a byproduct of tier A — lets `resolve_uri` be a plain O(1)
    // lookup once a class has been opened. A rename or removal is fixed up against `doc_cache`'s
    // own (old) entry directly, rather than keeping a uri -> name reverse index just for that.
    class_index: RefCell<HashMap<String, String>>,
    // Same idea as `class_index`, but for `.inc` header names — see `resolve_uri`.
    inc_index: RefCell<HashMap<String, String>>,
    // Same idea as `class_index`, but for `ROUTINE` header names — see `resolve_uri`.
    rtn_index: RefCell<HashMap<String, String>>,
    // Name -> every parsed document declaring it, in uri order: the indexes above keep one each.
    declaring: RefCell<HashMap<Name, BTreeSet<String>>>,
    pub(crate) iris: Option<IrisHandle>,
    pub(crate) style: Option<style::Styles>,
    pub(crate) inlay_hints: bindings::InlayHintOptions,
    diagnostic_filter: diagnostic_filter::Filter,
    // %occErrors: the error names a compile-time macro such as `$$$ERROR` accepts in its
    // arguments without any `Include`. The node `ERROR_NAMES`.
    error_names: cache::Cache<cache::ErrorNames>,
    // Includes fetched from IRIS, parsed once; `None` when IRIS has no such include.
    iris_includes: RefCell<HashMap<String, Option<macro_expand::Include>>>,
    // `CLASS_IMPLICIT_INCLUDES` expanded once, since every class gets the same result. The node
    // `IMPLICIT_DEFINITIONS`.
    implicit_definitions: cache::Cache<cache::ImplicitDefinitions>,
    // The SQL names the classes project: the node `SQL_NAMES`.
    sql_index: cache::Cache<cache::SqlNames>,
}

/// What the checker asks about code outside the workspace. An `Err` says why a lookup couldn't be
/// made; `Ok(None)`, that IRIS has no such document.
pub trait IrisContext: Send + Sync {
    // `cls`'s own (not inherited) members, superclasses and class-level metadata.
    fn get_cls(&self, cls: &str) -> Result<Option<bindings::ClassInfo>, String>;
    // The full text of `name.inc`, code included.
    fn get_inc(&self, name: &str) -> Result<Option<bindings::Source>, String>;
    fn get_rtn(&self, name: &str) -> Result<Option<bindings::RoutineInfo>, String>;
    /// Whether the classes come with their SQL names (`SqlTableName`, `SqlFieldName`, `SqlProc`,
    /// ...), which a declaration file from before 1.1 leaves out.
    fn sql_names_declared(&self) -> bool {
        false
    }
    /// The class projected as the table or view `schema.table`, compared as SQL does, without
    /// regard to case; `Err` when the context cannot tell.
    fn find_cls_by_sql(&self, _schema: &str, _table: &str) -> Result<Option<String>, String> {
        Err("the context does not answer SQL names".to_string())
    }
    /// The class whose method or class query is the stored procedure `schema.name`.
    fn find_sql_proc(&self, _schema: &str, _name: &str) -> Result<Option<String>, String> {
        Err("the context does not answer SQL names".to_string())
    }
    /// A workspace call that reads a check or an expansion begins: a request, in which
    /// `changed` asks about a name once.
    fn begin_request(&self) {}
    /// Asks again about those of `names` answered in an earlier request, and returns the ones
    /// whose answer has changed.
    fn changed(&self, _names: &[(DocKind, String)]) -> Vec<(DocKind, String)> {
        Vec::new()
    }
}

/// The SQL schema of a package: `User` is `SQLUser`, and dots are underscores.
pub fn sql_schema(package: &str) -> String {
    if package.eq_ignore_ascii_case("User") {
        "SQLUser".to_string()
    } else {
        package.replace('.', "_")
    }
}

type IrisHandle = Box<dyn IrisContext>;

/// A context several workspaces share, each holding an `Arc` of the one parsed set.
impl<T: IrisContext + ?Sized> IrisContext for std::sync::Arc<T> {
    fn get_cls(&self, cls: &str) -> Result<Option<bindings::ClassInfo>, String> {
        (**self).get_cls(cls)
    }

    fn get_inc(&self, name: &str) -> Result<Option<bindings::Source>, String> {
        (**self).get_inc(name)
    }

    fn get_rtn(&self, name: &str) -> Result<Option<bindings::RoutineInfo>, String> {
        (**self).get_rtn(name)
    }

    fn sql_names_declared(&self) -> bool {
        (**self).sql_names_declared()
    }

    fn find_cls_by_sql(&self, schema: &str, table: &str) -> Result<Option<String>, String> {
        (**self).find_cls_by_sql(schema, table)
    }

    fn find_sql_proc(&self, schema: &str, name: &str) -> Result<Option<String>, String> {
        (**self).find_sql_proc(schema, name)
    }

    fn begin_request(&self) {
        (**self).begin_request()
    }

    fn changed(&self, names: &[Name]) -> Vec<Name> {
        (**self).changed(names)
    }
}

#[cfg(target_arch = "wasm32")]
impl IrisContext for bindings::IrisContext {
    fn get_cls(&self, cls: &str) -> Result<Option<bindings::ClassInfo>, String> {
        bindings::IrisContext::get_cls(self, cls)
    }

    fn get_inc(&self, name: &str) -> Result<Option<bindings::Source>, String> {
        bindings::IrisContext::get_inc(self, name)
    }

    fn get_rtn(&self, name: &str) -> Result<Option<bindings::RoutineInfo>, String> {
        bindings::IrisContext::get_rtn(self, name)
    }
}

/// Whether `text`, the document at `uri`, is a routine IRIS generated (`[Type=INT,Generated]`, a
/// class's compiled code): compiler output nobody edits, analyzed for navigation, neither reported
/// on nor formatted.
pub fn generated(uri: &str, text: &str) -> bool {
    DocKind::from_uri(uri) == Some(DocKind::Rtn)
        && cos::RoutineHeader::parse_prefix(text).is_ok_and(|(header, _)| generated_header(&header))
}

fn generated_header(header: &cos::RoutineHeader) -> bool {
    (header.type_spec.as_ref()).is_some_and(|spec| spec.generated())
}

impl WorkspaceStruct {
    pub(crate) fn generated(&self, uri: &str) -> bool {
        self.doc(uri).is_some_and(|cell| cell.borrow().generated)
    }

    // The kind of the parsed document at `uri`.
    fn kind(&self, uri: &str) -> Option<DocKind> {
        Some(self.doc(uri)?.borrow().kind)
    }

    // Doubles as both open and edit; kind is inferred from `uri`'s extension. Returns the uris
    // (including this one) whose cached analysis is now stale and should be rechecked.
    fn open(&mut self, uri: String, text: String) -> Vec<String> {
        let Some(kind) = DocKind::from_uri(&uri) else {
            return vec![];
        };
        // The same text again stales nothing; the caller may still want this uri's diagnostics.
        if self
            .doc(&uri)
            .is_some_and(|cell| cell.borrow().text == text)
        {
            return vec![uri];
        }
        let header = match kind {
            DocKind::Cls => ClassDefinitionHeader::parse_prefix(&text)
                .map(|(header, _)| (with_range_name(&header.name, &OLC::new(&text)), false)),
            // `.mac`/`.int`/`.inc` all share the same `ROUTINE Name [Type=...]` header grammar --
            // which of the two this is only matters once something asks for tier B (see
            // `ensure_details`), not here.
            DocKind::Inc | DocKind::Rtn => {
                cos::RoutineHeader::parse_prefix(&text).map(|(header, _)| {
                    let generated = kind == DocKind::Rtn && generated_header(&header);
                    (with_range_name(&header.name, &OLC::new(&text)), generated)
                })
            }
        };
        let entry = header
            .map_err(|err| tygr_error_to_diagnostics(err, &text, kind.syntax_scope()))
            .map(|(mut name, generated)| {
                if kind == DocKind::Cls {
                    check::types::declared_class_name(&mut name.it);
                }
                DocCache {
                    kind,
                    name,
                    generated,
                    text,
                    details: None,
                }
            });
        let new_name = entry.as_ref().ok().map(|doc| doc.name.it.clone());
        // `insert` hands back whatever was there before, so `index_name` below can fix up a
        // stale forward-index entry on a rename without a separate lookup.
        let old_name = self
            .doc_cache
            .insert(uri.clone(), entry.map(RefCell::new))
            .and_then(Result::ok)
            .map(|cell| cell.into_inner().name.it);
        let mut affected = match (new_name, old_name) {
            (Some(new_name), old_name) => self.index_name(kind, &uri, old_name, new_name),
            // No longer parses: whatever it declared before, it doesn't now.
            (None, Some(old_name)) => self.unindex(kind, &uri, &old_name),
            (None, None) => vec![],
        };
        affected.extend(self.invalidate(&uri));
        if kind == DocKind::Cls {
            affected.extend(self.invalidate_name(&(kind, SQL_NAMES.to_string())));
        }
        affected.sort();
        affected.dedup();
        affected
    }

    fn remove_uri(&mut self, uri: &str) -> Vec<String> {
        let mut affected = self.invalidate(uri);
        if DocKind::from_uri(uri) == Some(DocKind::Cls) {
            affected.extend(self.invalidate_name(&(DocKind::Cls, SQL_NAMES.to_string())));
        }
        if let Some(Ok(cell)) = self.doc_cache.remove(uri) {
            let DocCache { kind, name, .. } = cell.into_inner();
            affected.extend(self.unindex(kind, uri, &name.it));
            self.forget_deps(&(kind, name.it));
        }
        affected.sort();
        affected.dedup();
        affected
    }

    fn name_of(&self, uri: &str) -> Option<Name> {
        let doc = self.doc(uri)?.borrow();
        Some((doc.kind, doc.name.it.clone()))
    }

    // The parsed document at `uri`: `None` for one that isn't open or whose header didn't parse.
    fn doc(&self, uri: &str) -> Option<&RefCell<DocCache>> {
        self.doc_cache.get(uri)?.as_ref().ok()
    }

    // Every parsed document: its uri, kind and cell.
    fn docs(&self) -> impl Iterator<Item = (&str, DocKind, &RefCell<DocCache>)> {
        self.doc_cache.iter().filter_map(|(uri, entry)| {
            let cell = entry.as_ref().ok()?;
            Some((uri.as_str(), cell.borrow().kind, cell))
        })
    }

    fn invalidate(&self, uri: &str) -> Vec<String> {
        let mut affected = vec![uri.to_string()];
        if let Some(name) = self.name_of(uri) {
            affected.extend(self.invalidate_name(&name));
        }
        affected
    }

    // Every document declaring `name` or (transitively) depending on it: caches dropped, uris returned.
    fn invalidate_name(&self, name: &Name) -> Vec<String> {
        let mut seen: HashSet<Name> = HashSet::from([name.clone()]);
        let mut queue = vec![name.clone()];
        while let Some(next) = queue.pop() {
            let Some(deps) = self.dependents.borrow().get(&next).cloned() else {
                continue;
            };
            for dep in deps {
                if seen.insert(dep.clone()) {
                    queue.push(dep);
                }
            }
        }
        let declaring = self.declaring.borrow();
        let mut affected = vec![];
        for name in &seen {
            self.drop_cache(name);
            for uri in declaring.get(name).into_iter().flatten() {
                if let Some(cell) = self.doc(uri) {
                    drop_derived(cell, name.0 == DocKind::Rtn);
                }
                affected.push(uri.clone());
            }
        }
        affected
    }

    fn forget_changed(&self, names: &[Name]) {
        let Some(iris) = &self.iris else {
            return;
        };
        for name in iris.changed(names) {
            self.invalidate_name(&name);
        }
    }

    // One `changed` for all of `uris`, so that one query asks about all their classes.
    fn refresh<'a>(&self, uris: impl IntoIterator<Item = &'a str>, expansion: bool) {
        if self.iris.is_none() {
            return;
        }
        let outside = |(kind, name): &&Name| !self.index_for(*kind).borrow().contains_key(name);
        let depends_on = self.depends_on.borrow();
        let deps = |name: &Name| depends_on.get(name).into_iter().flatten();
        // Of what is outside only a cache's node has deps: what it read on the server counts too.
        let deps = |name: &Name| {
            let read = |dep| std::iter::once(dep).chain(deps(dep).filter(outside));
            deps(name)
                .filter(|dep| !outside(dep))
                .chain(deps(name).filter(outside).flat_map(read))
        };
        let includes = |name: &Name| deps(name).filter(|dep| dep.0 == DocKind::Inc && outside(dep));
        let mut names = HashSet::new();
        for name in uris.into_iter().filter_map(|uri| self.name_of(uri)) {
            if expansion {
                names.extend(includes(&name));
                continue;
            }
            names.extend(deps(&name).filter(outside));
            // A workspace routine's labels come from its expansion: its server includes count too.
            let routines = deps(&name).filter(|dep| dep.0 == DocKind::Rtn && !outside(dep));
            names.extend(routines.flat_map(includes));
        }
        let names: Vec<Name> = names.into_iter().cloned().collect();
        drop(depends_on);
        self.forget_changed(&names);
    }

    fn unmade(&self, uri: &str) -> bool {
        (self.doc(uri)).is_some_and(|cell| cell.borrow().details.is_none())
    }

    // `uri`'s expansion, its server includes validated. One made here took them as held: once more.
    fn expanded(&self, uri: &str) -> Result<Arc<RtnDetails>, Vec<Diagnostic>> {
        self.refresh([uri], true);
        let made = self.unmade(uri);
        let details = self.rtn_details(uri);
        if made { self.expanded(uri) } else { details }
    }

    // Everything built on the server is stale once it changes: checks, routine expansions (they
    // inline server includes) and every cache. A style change stales only the checks.
    fn forget(&self, server: bool) -> Vec<String> {
        if server {
            self.iris_includes.borrow_mut().clear();
            for name in self.depends_on.borrow().keys() {
                self.drop_cache(name);
            }
        }
        self.docs()
            .map(|(uri, kind, cell)| {
                drop_derived(cell, server && kind == DocKind::Rtn);
                uri.to_string()
            })
            .collect()
    }

    // Only the edges from `name` to what it looked up: a name that looked `name` up keeps its edge.
    fn forget_deps(&self, name: &Name) {
        if let Some(deps) = self.depends_on.borrow_mut().remove(name) {
            let mut dependents = self.dependents.borrow_mut();
            for dep in deps {
                if let Some(set) = dependents.get_mut(&dep) {
                    set.remove(name);
                }
            }
        }
    }

    fn record_deps(&self, name: Option<Name>, mut deps: HashSet<Name>) {
        let Some(name) = name else {
            return;
        };
        deps.remove(&name);
        self.forget_deps(&name);
        let mut dependents = self.dependents.borrow_mut();
        for dep in &deps {
            dependents
                .entry(dep.clone())
                .or_default()
                .insert(name.clone());
        }
        self.depends_on.borrow_mut().insert(name, deps);
    }

    // The include file `name` (a `ROUTINE name [Type=INC]` header) open in the workspace, at
    // its header name. An include fetched from IRIS has no document to point at.
    pub(crate) fn inc_definition(&self, name: &str) -> Option<Location> {
        let uri = self.resolve_uri(DocKind::Inc, name)?;
        let range = self.doc(&uri)?.borrow().name.range;
        Some(Location::new(uri, range))
    }

    // The whole declaration whose name a definition points at: a class member from its keyword
    // through its body, a routine's label through its body (a procedure block's `}`), a class or
    // an include file entire. `None` for a document outside the workspace, or a name no
    // declaration of the document's own carries (a nested label).
    fn declaration_range(&self, location: &Location) -> Option<bindings::Range> {
        let Location { uri, range } = location;
        match self.kind(uri)? {
            DocKind::Cls => {
                let details = self.cls_details(uri).ok()?;
                if details.name.range == *range {
                    return Some(full_range(&self.doc_text(uri)?));
                }
                (details.members.declared_at(*range)).map(|member| member.range)
            }
            DocKind::Rtn => {
                let rtn = self.expanded(uri).ok()?;
                let olc = &rtn.map.expanded_olc;
                let (name, element) = (rtn.routine.subroutines.iter())
                    .flat_map(|subs| subs.items.iter())
                    .filter_map(|element| {
                        let details = details::routine_element_kind(olc, element)?;
                        Some((details.name.range, element))
                    })
                    .find(|(name, _)| {
                        rtn.map.map_lsp_range(*name).map(|(range, _)| range) == Some(*range)
                    })?;
                let end = olc.position(details::routine_element_end(element));
                let declaration = bindings::Range {
                    start: name.start,
                    end,
                };
                Some(rtn.map.map_lsp_range(declaration)?.0)
            }
            DocKind::Inc => Some(full_range(&self.doc_text(uri)?)),
        }
    }

    // The reference in `uri` at `position`: its range and the declaration it points at.
    fn reference_at(&self, uri: &str, position: Position) -> Option<(bindings::Range, Location)> {
        (self.ensure_checked(uri).outputs.references.into_iter())
            .find(|(range, _)| position_in_range(position, *range))
    }

    fn doc_text(&self, uri: &str) -> Option<String> {
        Some(self.doc(uri)?.borrow().text.clone())
    }

    // Every open class by name, with its uri, in name order: of two classes claiming one SQL
    // name, the same one is found on every run.
    pub(crate) fn class_uris(&self) -> Vec<(String, String)> {
        let mut uris: Vec<_> = (self.class_index.borrow().iter())
            .map(|(name, uri)| (name.clone(), uri.clone()))
            .collect();
        uris.sort();
        uris
    }

    pub(crate) fn cls_details(&self, uri: &str) -> Result<Arc<ClassDetails>, Vec<Diagnostic>> {
        match self.ensure_details(uri)? {
            DocDetails::Cls(details, _) => Ok(details),
            _ => panic!("cls_details called on a uri that isn't an open class"),
        }
    }

    fn index_for(&self, kind: DocKind) -> &RefCell<HashMap<String, String>> {
        match kind {
            DocKind::Cls => &self.class_index,
            DocKind::Rtn => &self.rtn_index,
            DocKind::Inc => &self.inc_index,
        }
    }

    // The open document of `kind` declaring `name`: a plain O(1) lookup, since `index_name` fills
    // the index the moment a document opens -- `None` just means no open document has that name.
    pub(crate) fn resolve_uri(&self, kind: DocKind, name: &str) -> Option<String> {
        self.index_for(kind).borrow().get(name).cloned()
    }

    // Makes `uri` the owner of `name` (dropping its claim on `old_name`, if renamed). Returns
    // the other uris whose cached analysis this makes stale.
    fn index_name(
        &self,
        kind: DocKind,
        uri: &str,
        old_name: Option<String>,
        name: String,
    ) -> Vec<String> {
        let mut affected = vec![];
        if let Some(old_name) = old_name.filter(|old| *old != name) {
            affected.extend(self.unindex(kind, uri, &old_name));
        }
        // `open` then invalidates by name, reaching a previous owner (checked before this one
        // existed, so unaware of the conflict) and everything that looked `name` up and missed.
        self.index_for(kind)
            .borrow_mut()
            .insert(name.clone(), uri.to_string());
        let mut declaring = self.declaring.borrow_mut();
        let uris = declaring.entry((kind, name)).or_default();
        uris.insert(uri.to_string());
        affected
    }

    // The first other document of `kind` (`uri` aside) declaring `name`.
    fn other_named(&self, kind: DocKind, uri: &str, name: &str) -> Option<String> {
        let declaring = self.declaring.borrow();
        let mut uris = declaring.get(&(kind, name.to_string()))?.iter();
        uris.find(|other| *other != uri).cloned()
    }

    // Drops `uri`'s claim on `name`, handing it to another document of that kind still declaring
    // it, if any. Every such document's cached analysis (a duplicate-class error naming `uri`,
    // say) is stale, so they're all returned for rechecking.
    fn unindex(&self, kind: DocKind, uri: &str, name: &str) -> Vec<String> {
        let key = (kind, name.to_string());
        if let Entry::Occupied(mut uris) = self.declaring.borrow_mut().entry(key.clone()) {
            uris.get_mut().remove(uri);
            if uris.get().is_empty() {
                uris.remove();
            }
        }
        let index = self.index_for(kind);
        if index.borrow().get(name).is_some_and(|owner| owner == uri) {
            index.borrow_mut().remove(name);
            if let Some(successor) = self.other_named(kind, uri, name) {
                index.borrow_mut().insert(key.1.clone(), successor);
            }
        }
        self.invalidate_name(&key)
    }

    fn duplicate_class_name_diagnostic(
        &self,
        uri: &str,
        range: bindings::Range,
    ) -> Option<Diagnostic> {
        let (_, name) = self.name_of(uri)?;
        let other_uri = self.other_named(DocKind::Cls, uri, &name)?;
        let doc = self.doc(&other_uri)?.borrow();
        let other = Location::new(other_uri, doc.name.range);
        Some(check::TypeError::duplicate_class_name(range, name, other).into())
    }

    pub(crate) fn rtn_details(&self, uri: &str) -> Result<Arc<RtnDetails>, Vec<Diagnostic>> {
        match self.ensure_details(uri)? {
            DocDetails::Rtn(details, _) => Ok(details),
            _ => panic!("rtn_details called on a uri that isn't an open routine"),
        }
    }

    // `.inc` files never reach the `expand_rtn` branch here -- they can't be macro-expanded on
    // their own (see `DocDetails::Inc`); `expand_rtn` resolves `#include`s by recursing back into
    // `doc_cache` (via `inc_parse`), but always for some *other* (`.inc`) uri's own cell -- never
    // this one -- so holding this cell borrowed for the whole call is safe.
    fn ensure_details(&self, uri: &str) -> Result<DocDetails, Vec<Diagnostic>> {
        let cell = self
            .doc_cache
            .get(uri)
            .expect("ensure_details called on a uri that isn't in the workspace")
            .as_ref()
            .map_err(|diagnostic| vec![diagnostic.clone()])?;
        let mut entry = cell.borrow_mut();
        let doc = &mut *entry;
        let text = doc.text.as_str();
        let mut includes = None;
        let kind = doc.kind;
        let syntax_error = |err| vec![tygr_error_to_diagnostics(err, text, kind.syntax_scope())];
        let details = doc
            .details
            .get_or_insert_with(|| match kind {
                DocKind::Cls => (text.parse::<ClassDetails>())
                    .map(|details| DocDetails::Cls(Arc::new(details), None))
                    .map_err(syntax_error),
                DocKind::Rtn => {
                    let (rtn, names) = self.expand_rtn(uri, text);
                    includes = Some(names);
                    rtn.map(|rtn| DocDetails::Rtn(Arc::new(rtn), None))
                }
                DocKind::Inc => cos::RoutineWithMacro::parse(text)
                    .map(|parsed| DocDetails::Inc(Arc::new(parsed)))
                    .map_err(syntax_error),
            })
            .clone();
        // `rtn_details` (symbols, another routine's label lookup) may get here before
        // `ensure_checked` records the full dependency set; the `#include`s just resolved must
        // invalidate this expansion either way.
        drop(entry); // `name_of` reads this cell
        if let Some(names) = includes {
            self.record_deps(self.name_of(uri), include_names(&names));
        }
        details
    }

    // Every open document of `kind` whose header name starts with `prefix`. Tier A alone decides
    // the matches, so only they pay for a full (tier B) parse.
    fn uris_with_prefix(&self, kind: DocKind, prefix: &str) -> Vec<String> {
        self.docs()
            .filter(|&(_, k, cell)| k == kind && cell.borrow().name.it.starts_with(prefix))
            .map(|(uri, ..)| uri.to_string())
            .collect()
    }

    // The class declared in `uri` and its members in source order, each with its keyword.
    fn class_symbol(&self, uri: &str) -> Option<(bindings::SymbolInfo, Vec<MemberSymbol>)> {
        let details = self.cls_details(uri).ok()?;
        let root = bindings::SymbolInfo {
            name: details.name.to_string(),
            kind: bindings::SymbolKind::Class,
            deprecated: details.keywords.deprecated,
            range: full_range(&self.doc_text(uri)?),
            selection_range: details.name.range,
        };
        let members = details.members.in_order().into_iter();
        let symbols = members.map(|member| member_symbol(member, &details));
        Some((root, symbols.collect()))
    }

    // The routine declared in `uri` and its labels, as a `textDocument/documentSymbol` outline.
    fn routine_symbol(&self, uri: &str) -> Option<bindings::DocumentSymbol> {
        let rtn = self.expanded(uri).ok()?;
        let text = self.doc_text(uri)?;
        let olc = &rtn.map.expanded_olc;
        let header_range = olc.span(0, text.lines().next().unwrap_or_default().len());
        let members = rtn
            .routine
            .subroutines
            .iter()
            .flat_map(|subs| subs.items.iter())
            .filter_map(|elem| details::routine_element_kind(olc, elem))
            .filter_map(|details| {
                let range = rtn.map.map_in_source(details.name.range)?;
                Some(bindings::SymbolInfo {
                    name: details.name.it,
                    kind: bindings::SymbolKind::Function,
                    deprecated: false,
                    range,
                    selection_range: range,
                })
            })
            .collect();
        Some(bindings::DocumentSymbol {
            root: bindings::SymbolInfo {
                name: rtn.routine.header.name.print(),
                kind: bindings::SymbolKind::Module,
                deprecated: false,
                range: full_range(&text),
                selection_range: header_range,
            },
            members,
        })
    }

    // Same shape as `ensure_details`: check `uri`'s cached `CachedCheck` (embedded in whatever
    // `ensure_details` already returned -- no separate lookup needed) before computing a fresh
    // one from its tier-B payload.
    fn ensure_checked(&self, uri: &str) -> CachedCheck {
        if !self.doc_cache.contains_key(uri) {
            return CachedCheck::default();
        }
        self.refresh([uri], false);
        let details = match self.ensure_details(uri) {
            Ok(details) => details,
            // A failed tier-B parse (see `ensure_details`) has no check slot to write into -- its
            // diagnostics are cheap to recompute from `cls_details`/`rtn_details`'s own cached
            // `Err` on every call, so there's no need to also cache them as a `CachedCheck`.
            Err(diagnostics) => {
                // An expansion that failed just now took its includes as they were held.
                self.refresh([uri], false);
                if self.unmade(uri) {
                    return self.ensure_checked(uri);
                }
                let mut failed = CachedCheck::default();
                failed.outputs.diagnostics = diagnostics;
                return failed;
            }
        };
        let mut result = match details {
            DocDetails::Cls(_, Some(check)) | DocDetails::Rtn(_, Some(check)) => return check,
            DocDetails::Cls(cls, None) => {
                let env = WorkspaceEnv::new(self);
                let text = self.doc_text(uri).unwrap_or_default();
                let olc = OLC::new(&text);
                let doc_env = check::DocumentEnv::new(&env, &olc, uri);
                let mut diagnostics = check::check_cls(&doc_env, &cls);
                diagnostics.extend(self.duplicate_class_name_diagnostic(uri, cls.name.range));
                let mut outputs = env.outputs();
                outputs.diagnostics.splice(0..0, diagnostics);
                let found = doc_env.findings.take();
                let mut fixes = format::fixes(found, &text, &olc, &mut outputs.diagnostics);
                let comments = doc_env.comments.into_inner();
                let continued = doc_env.continued.into_inner();
                let places = doc_env.places.into_inner();
                let line_filters =
                    diagnostic_filter::LineFilters::new(&text, &comments, &continued, &places);
                fixes.retain(|(_, edits)| !line_filters.parts(&text, edits));
                self.record_deps(self.name_of(uri), env.touched_names());
                CachedCheck {
                    outputs,
                    line_filters,
                    fixes: fixes.into(),
                }
            }
            DocDetails::Rtn(rtn, None) => {
                let env = WorkspaceEnv::new(self);
                let doc_env = check::DocumentEnv::new(&env, &rtn.map.expanded_olc, uri)
                    .with_source_map(&rtn.map);
                let diagnostics = check::check_rtn(&doc_env, &rtn.routine, &rtn.definitions);
                let relocated = |found| rtn.map.relocate_diagnostic(found, uri);
                let diagnostics = diagnostics.into_iter().filter_map(relocated);
                let outputs = env.outputs();
                let mut outputs = outputs.relocate(&rtn.map, |at| at, (uri, uri), relocated);
                outputs.diagnostics.splice(0..0, diagnostics);
                let diagnostics = &mut outputs.diagnostics;
                diagnostics.extend(rtn.map.unresolved.iter().cloned());
                let mut fixes = vec![];
                let text = self.doc_text(uri).unwrap_or_default();
                if let Some(style) = &self.style {
                    let mut found = format::findings_rtn(&rtn.routine, &rtn.map, style);
                    found.extend(doc_env.findings.take());
                    let olc = OLC::new(&text);
                    fixes = format::fixes(found, &text, &olc, diagnostics);
                }
                // The routine's own `#include` directives, for go-to-definition on them.
                outputs.references.extend(
                    rtn.map
                        .include_directives()
                        .filter_map(|(range, name)| Some((range, self.inc_definition(name)?))),
                );
                let continued: Vec<_> = (doc_env.continued.into_inner().into_iter())
                    .filter_map(|range| Some(rtn.map.map_lsp_range(range)?.0))
                    .chain(rtn.map.joined())
                    .collect();
                let comments = doc_env.comments.into_inner();
                // Measured on IRIS 2026.2: a routine of type INT refuses a `#;` line, and its `;`
                // and `//` lines are lines of the compiled routine.
                let int = (rtn.routine.header.type_spec.as_ref()).is_some_and(|spec| {
                    matches!(spec.routine_type(), Some(cos::RoutineType::Int(_)))
                });
                let below_header = bindings::Range {
                    start: (1, 0).into(),
                    end: (u32::MAX as usize, 0).into(),
                };
                let places = [(below_header, diagnostic_filter::Place::Code)];
                let places = if int { &[][..] } else { &places[..] };
                let line_filters =
                    diagnostic_filter::LineFilters::new(&text, &comments, &continued, places);
                fixes.retain(|(_, edits)| !line_filters.parts(&text, edits));
                let mut deps = env.touched_names();
                deps.extend(include_names(&rtn.map.include_names));
                self.record_deps(self.name_of(uri), deps);
                CachedCheck {
                    outputs,
                    line_filters,
                    fixes: fixes.into(),
                }
            }
            // An include that parses has nothing to check on its own -- see `DocDetails::Inc`.
            DocDetails::Inc(_) => return CachedCheck::default(),
        };
        // Recorded twice over, as for an argument a macro body pastes twice.
        let outputs = &mut result.outputs;
        dedup(&mut outputs.diagnostics, |d| {
            (d.range, d.code.clone(), d.message.clone())
        });
        dedup(&mut outputs.hints, |hint| {
            (hint.position, hint.label.clone())
        });
        dedup(&mut outputs.references, Clone::clone);
        if let Some(cell) = self.doc(uri)
            && let Some(Ok(DocDetails::Cls(_, slot) | DocDetails::Rtn(_, slot))) =
                &mut cell.borrow_mut().details
        {
            *slot = Some(result);
        }
        // Made from answers as held: validated like a cached one, and made again if one changed.
        self.ensure_checked(uri)
    }

    // What a host is shown of `uri`'s check, the one place the filter applies: a finding it
    // switches off has no diagnostic, no quick fix and no format edit.
    fn reported(&self, uri: &str) -> CachedCheck {
        let mut checked = self.ensure_checked(uri);
        let lines = std::mem::take(&mut checked.line_filters);
        let shown = |diagnostic| self.diagnostic_filter.apply(&lines, diagnostic);
        let fixes = checked.fixes.iter();
        let fix = |(found, edits): &(Diagnostic, Vec<format::Edit>)| {
            Some((shown(found.clone())?, edits.clone()))
        };
        checked.fixes = fixes.filter_map(fix).collect();
        let found = checked.outputs.diagnostics.into_iter();
        checked.outputs.diagnostics = found.filter_map(shown).collect();
        checked.line_filters = lines;
        checked
    }

    // An action for each code reported in `range` on a line that an `@ascot:` line can govern:
    // that line above the first of the lines governed with it, in the comment IRIS takes there,
    // and every diagnostic it switches off.
    fn turn_offs(
        &self,
        uri: &str,
        text: &str,
        range: bindings::Range,
    ) -> Vec<bindings::CodeAction> {
        let checked = self.reported(uri);
        let above = |d: &Diagnostic| checked.line_filters.above(d.range.start.line);
        let olc = OLC::new(text);
        let mut offered = HashSet::new();
        let reported = &checked.outputs.diagnostics;
        (reported.iter())
            .filter(|found| found.range.start <= range.end && range.start <= found.range.end)
            .filter_map(|found| Some((above(found)?, &found.code)))
            .filter(|((line, _), code)| offered.insert((*line, *code)))
            .map(|((line, place), code)| {
                let at = bindings::Position { line, character: 0 };
                let below = text[olc.offset(at)..].lines().next().unwrap_or_default();
                let indent = &below[..below.len() - below.trim_start_matches([' ', '\t']).len()];
                let line_break = if text.contains("\r\n") { "\r\n" } else { "\n" };
                let new_text = format!("{indent}{}{line_break}", place.off(code));
                let off = |d: &&Diagnostic| d.code == *code && above(d) == Some((line, place));
                bindings::CodeAction {
                    title: format!("Turn off {code} for this line"),
                    kind: Some("quickfix".to_string()),
                    diagnostics: reported.iter().filter(off).cloned().collect(),
                    edit: Some(bindings::WorkspaceEdit {
                        changes: vec![(
                            uri.to_string(),
                            vec![bindings::TextEdit {
                                range: bindings::Range::point(at),
                                new_text,
                            }],
                        )],
                    }),
                }
            })
            .collect()
    }

    // The fixes a host is shown of `uri`, whose text is `text`: `all` when it makes every one.
    fn fixes(&self, uri: &str, text: &str, all: bool) -> Vec<(Diagnostic, Vec<format::Edit>)> {
        let limit = match self.kind(uri) {
            Some(DocKind::Cls) => format::CLASS_LINE,
            _ => format::ROUTINE_LINE,
        };
        format::within(self.reported(uri).fixes.to_vec(), text, limit, all)
    }
}

// Keeps the first of the items alike in `key`.
fn dedup<T, K: Hash + Eq>(items: &mut Vec<T>, key: impl Fn(&T) -> K) {
    let mut seen = HashSet::new();
    items.retain(|item| seen.insert(key(item)));
}

// Internal mutability (RefCell) is needed because &mut can't pass wasm boundary for now.
pub struct Workspace(RefCell<WorkspaceStruct>);

impl std::ops::Deref for Workspace {
    type Target = RefCell<WorkspaceStruct>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

// A routine's labels read from its source; unknown if it doesn't parse. Its `#include`s aren't
// resolved, so this suits an `.int`, whose macros are already expanded.
pub(crate) fn routine_info(text: &str, uri: Option<String>) -> bindings::RoutineInfo {
    let workspace = WorkspaceStruct::default();
    let (expanded, _) = workspace.expand_rtn(uri.as_deref().unwrap_or_default(), text);
    let labels = expanded.ok().map(|rtn| {
        let mut labels: Vec<_> = check::labels_of(&rtn, uri.as_deref(), false)
            .iter()
            .filter_map(|(name, label)| Some(label.procedure()?.to_label(name.clone())))
            .collect();
        labels.sort_by(|a, b| a.name.cmp(&b.name));
        labels
    });
    bindings::RoutineInfo { labels, uri }
}

// Drops what `cell` built on other documents: its check, and with `expansion` its expansion too
// (a routine's inlines its `#include`s) -- never a class's own parse, which only its own edit
// changes, nor an `.inc`'s, which is substituted in whoever includes it, not here.
fn drop_derived(cell: &RefCell<DocCache>, expansion: bool) {
    let mut cache = cell.borrow_mut();
    let details = &mut cache.details;
    match details {
        Some(Ok(DocDetails::Rtn(..)) | Err(_)) if expansion => *details = None,
        Some(Ok(DocDetails::Rtn(_, check) | DocDetails::Cls(_, check))) => *check = None,
        _ => {}
    }
}

/// Sources asked in order. A document is the first source's that has it; a source that fails is
/// passed over, and its failure is the answer only when no later source has the document.
pub struct Chain(pub Vec<Box<dyn IrisContext>>);

impl Chain {
    fn first<T>(
        &self,
        get: impl Fn(&dyn IrisContext) -> Result<Option<T>, String>,
    ) -> Result<Option<T>, String> {
        let mut failed = None;
        for source in &self.0 {
            match get(source.as_ref()) {
                Ok(Some(found)) => return Ok(Some(found)),
                Ok(None) => {}
                Err(err) => {
                    failed.get_or_insert(err);
                }
            }
        }
        failed.map_or(Ok(None), Err)
    }
}

impl IrisContext for Chain {
    fn get_cls(&self, cls: &str) -> Result<Option<crate::bindings::ClassInfo>, String> {
        self.first(|source| source.get_cls(cls))
    }

    fn sql_names_declared(&self) -> bool {
        self.0.iter().all(|source| source.sql_names_declared())
    }

    fn find_cls_by_sql(&self, schema: &str, table: &str) -> Result<Option<String>, String> {
        self.first(|source| source.find_cls_by_sql(schema, table))
    }

    fn find_sql_proc(&self, schema: &str, name: &str) -> Result<Option<String>, String> {
        self.first(|source| source.find_sql_proc(schema, name))
    }

    fn get_inc(&self, name: &str) -> Result<Option<crate::bindings::Source>, String> {
        self.first(|source| source.get_inc(name))
    }

    fn get_rtn(&self, name: &str) -> Result<Option<crate::bindings::RoutineInfo>, String> {
        self.first(|source| source.get_rtn(name))
    }

    fn begin_request(&self) {
        self.0.iter().for_each(|source| source.begin_request());
    }

    fn changed(&self, names: &[Name]) -> Vec<Name> {
        (self.0.iter())
            .flat_map(|source| source.changed(names))
            .collect()
    }
}

// The sources as the host lists them, asked in order; a declaration file that doesn't read is
// the error, so the host learns of it rather than checking against nothing.
fn iris_handle(env: Vec<bindings::Env>) -> Result<Option<IrisHandle>, String> {
    let mut sources: Vec<IrisHandle> = Vec::new();
    for source in env {
        match source {
            bindings::Env::Declarations(bytes) => sources.push(Box::new(
                declared::Declarations::from_bytes(&bytes)
                    .map_err(|err| format!("declarations: {err}"))?,
            )),
            #[cfg(target_arch = "wasm32")]
            bindings::Env::Context(context) => sources.push(Box::new(context)),
            #[cfg(target_arch = "wasm32")]
            bindings::Env::Atelier(atelier) => {
                sources.push(Box::new(AtelierContext::from(atelier)))
            }
            // Never carries a real connection natively -- use `native` for that.
            #[cfg(not(target_arch = "wasm32"))]
            _ => {}
        }
    }
    Ok(match sources.len() {
        0 => None,
        1 => sources.pop(),
        _ => Some(Box::new(Chain(sources))),
    })
}

#[cfg(not(target_arch = "wasm32"))]
impl Workspace {
    /// [`GuestWorkspace::new`](bindings::GuestWorkspace::new), with a native IRIS client.
    pub fn native(iris: Option<Box<dyn IrisContext>>, style: Option<Style>) -> Self {
        Workspace(RefCell::new(WorkspaceStruct {
            iris,
            style: style.as_ref().map(|style| style::Styles::new(style, None)),
            ..Default::default()
        }))
    }

    /// Opens `path` if it is a `.cls`/`.mac`/`.int`/`.inc` file, or every such file under it if it
    /// is a directory, each keyed by its `file:` url. Returns the uris opened, and the uris whose
    /// analysis is now stale.
    pub fn open_directory(&self, path: &std::path::Path) -> (Vec<String>, Vec<String>) {
        let (mut opened, mut affected) = (vec![], vec![]);
        self.open_under(path, &mut opened, &mut affected);
        (opened, affected)
    }

    fn open_under(
        &self,
        path: &std::path::Path,
        opened: &mut Vec<String>,
        affected: &mut Vec<String>,
    ) {
        if path.is_dir() {
            for entry in std::fs::read_dir(path).into_iter().flatten().flatten() {
                self.open_under(&entry.path(), opened, affected);
            }
        } else if path.to_str().and_then(DocKind::from_uri).is_some()
            && let Ok(text) = std::fs::read_to_string(path)
            && let Ok(uri) = url::Url::from_file_path(path)
        {
            affected.extend(bindings::GuestWorkspace::open(self, uri.to_string(), text));
            opened.push(uri.to_string());
        }
    }
}

impl Workspace {
    /// Which codes `diagnostics` reports, and at what severity.
    pub fn set_diagnostic_filter(&self, filter: diagnostic_filter::Filter) {
        self.borrow_mut().diagnostic_filter = filter;
    }

    fn begin_request(&self) {
        if let Some(iris) = &self.borrow().iris {
            iris.begin_request();
        }
    }

    /// Whether `uri` is open and parses, as of its last check: what `format` has edits for.
    pub fn parses(&self, uri: &str) -> bool {
        let this = self.borrow();
        this.doc(uri).is_some() && this.ensure_details(uri).is_ok()
    }

    /// Every document's uri.
    pub fn uris(&self) -> Vec<String> {
        self.borrow().doc_cache.keys().cloned().collect()
    }

    /// [`GuestWorkspace::set_env`](bindings::GuestWorkspace::set_env) with the environment open:
    /// the documents stay, what was learned from the old one goes, and the uris returned are stale.
    pub fn set_iris(&self, iris: Option<IrisHandle>) -> Vec<String> {
        let mut this = self.borrow_mut();
        this.iris = iris;
        this.forget(true)
    }
}

impl bindings::GuestWorkspace for Workspace {
    fn new() -> Self {
        Workspace(RefCell::new(WorkspaceStruct::default()))
    }

    fn open(&self, uri: String, text: String) -> Vec<String> {
        self.borrow_mut().open(uri, text)
    }

    fn close(&self, uri: String) -> Vec<String> {
        let mut this = self.borrow_mut();
        // As `uri_path`: a file path has no query or fragment, so its `?` and `#` are its own.
        let scheme =
            |(scheme, _): (&str, _)| scheme.len() > 1 && !scheme.contains(['/', '\\', '?', '#']);
        let path = match uri.split_once(':').is_some_and(scheme) {
            true => uri.split(['?', '#']).next().unwrap_or(&uri),
            false => &uri,
        };
        let root = match path.split_once(':') {
            Some((scheme, rest)) if !scheme.contains(['/', '\\']) => {
                path.len() - rest.strip_prefix("//").unwrap_or(rest).len()
            }
            _ => 0,
        };
        let (root, rest) = path.split_at(root);
        let directory = format!("{root}{}/", rest.trim_end_matches('/'));
        let under: Vec<String> = (this.doc_cache.range(directory.clone()..))
            .map(|(doc, _)| doc)
            .take_while(|doc| !rest.is_empty() && doc.starts_with(&directory))
            .cloned()
            .collect();
        let mut affected = this.remove_uri(&uri);
        for doc in under {
            affected.extend(this.remove_uri(&doc));
        }
        affected.sort();
        affected.dedup();
        affected
    }

    fn set_env(&self, env: Vec<bindings::Env>) -> Result<Vec<String>, String> {
        Ok(self.set_iris(iris_handle(env)?))
    }

    fn set_style(
        &self,
        style: Option<Style>,
        indent_unit: Option<String>,
    ) -> Result<Vec<String>, String> {
        style.as_ref().map(style::validate).transpose()?;
        if indent_unit.as_deref().is_some_and(|u| !style::is_indent(u)) {
            return Err("the indentation unit must be spaces or a tab".to_string());
        }
        let mut this = self.borrow_mut();
        let style = style.map(|style| style::Styles::new(&style, indent_unit));
        let key = |s: &style::Styles| (s.rules.clone(), s.unit.clone());
        if style.as_ref().map(key) == this.style.as_ref().map(key) {
            return Ok(vec![]);
        }
        this.style = style;
        Ok(this.forget(false))
    }

    fn set_inlay_hints(&self, options: bindings::InlayHintOptions) -> Vec<String> {
        let mut this = self.borrow_mut();
        this.inlay_hints = options;
        this.forget(false)
    }

    fn set_diagnostics(&self, diagnostics: Vec<String>) -> Result<Vec<String>, String> {
        let filter: diagnostic_filter::Filter = diagnostics.join(" ").parse()?;
        if filter == self.borrow().diagnostic_filter {
            return Ok(vec![]);
        }
        self.set_diagnostic_filter(filter);
        Ok(self.uris())
    }

    fn process_docs(&self, n: u32) -> bindings::Progress {
        self.begin_request();
        let this = self.borrow();
        let pending = || {
            (this.doc_cache.iter())
                .filter(|(_, doc)| doc.as_ref().is_ok_and(|cell| cell.borrow().pending()))
        };
        for (uri, _) in pending().take(n as usize) {
            this.ensure_checked(uri);
        }
        let total = this.doc_cache.len();
        bindings::Progress {
            processed: (total - pending().count()) as u32,
            total: total as u32,
        }
    }

    fn diagnostics(&self, uri: String) -> Vec<bindings::Diagnostic> {
        self.begin_request();
        let this = self.borrow();
        if this.generated(&uri) {
            return vec![];
        }
        let mut diagnostics = this.reported(&uri).outputs.diagnostics;
        // After the filter, which sets the severity: a total order, whatever the checks' own.
        diagnostics.sort_by(|a, b| {
            let key = |d: &bindings::Diagnostic| (d.severity, d.range.start, d.range.end);
            (key(a), &a.code, &a.message).cmp(&(key(b), &b.code, &b.message))
        });
        diagnostics
    }

    fn inlay_hint(&self, uri: String, _range: bindings::Range) -> Vec<InlayHint> {
        self.begin_request();
        let this = self.borrow();
        if this.generated(&uri) {
            return vec![];
        }
        this.ensure_checked(&uri).outputs.hints
    }

    fn format(&self, uri: String) -> Option<Vec<bindings::TextEdit>> {
        self.begin_request();
        let this = self.borrow();
        this.style.as_ref()?;
        let Some(text) = this.doc_text(&uri).filter(|_| !this.generated(&uri)) else {
            return Some(vec![]);
        };
        let olc = OLC::new(&text);
        let fixes = this.fixes(&uri, &text, true);
        // After the check, which validates the includes the expansion took from the server.
        if this.ensure_details(&uri).is_err() {
            return Some(vec![]);
        }
        let edits = format::made(&fixes);
        Some(edits.iter().map(|edit| edit.text_edit(&olc)).collect())
    }

    fn code_actions(&self, uri: String, range: bindings::Range) -> Vec<bindings::CodeAction> {
        self.begin_request();
        let this = self.borrow();
        if this.generated(&uri) {
            return vec![];
        }
        let text = this.doc_text(&uri).unwrap_or_default();
        let olc = OLC::new(&text);
        let fixes = this.fixes(&uri, &text, false);
        (fixes.iter())
            .filter(|(found, _)| found.range.start <= range.end && range.start <= found.range.end)
            .map(|(diagnostic, edits)| bindings::CodeAction {
                title: diagnostic.message.clone(),
                kind: Some("quickfix".to_string()),
                diagnostics: vec![diagnostic.clone()],
                edit: Some(bindings::WorkspaceEdit {
                    changes: vec![(
                        uri.clone(),
                        edits.iter().map(|edit| edit.text_edit(&olc)).collect(),
                    )],
                }),
            })
            .chain(this.turn_offs(&uri, &text, range))
            .collect()
    }

    // Where the reference at `position` is declared, if any — one of the go-to-definition
    // edges discovered as a byproduct of the last check, as a link: the name to select, and the
    // whole declaration to reveal (see `declaration_range`). Covers class references
    // (`##class(Name)`, `x.Foo`, `x.Foo()`), instance members (`i%Foo`), self-references
    // (`..Method`), label calls/gotos, in the same or another open routine, and
    // `Include`/`#include` names. Doesn't cover anything the checker resolves to no location
    // (e.g. `%New`, unmapped IRIS system classes), computed/indirect `Goto`, or anything in SQL
    // (which isn't type-checked yet).
    fn definition(
        &self,
        uri: String,
        position: bindings::Position,
    ) -> Option<bindings::LocationLink> {
        self.begin_request();
        let this = self.borrow();
        let (range, location) = this.reference_at(&uri, position)?;
        Some(bindings::LocationLink {
            origin_selection_range: Some(range),
            target_range: this.declaration_range(&location).unwrap_or(location.range),
            target_uri: location.uri,
            target_selection_range: location.range,
        })
    }

    // Every location across the workspace that refers to whatever's at `position` — the reverse
    // of `definition`. `position` may be on a reference itself (same lookup `definition` does)
    // or on the declaration site (found by checking every recorded reference's target instead of
    // its source), so this works whether invoked from a call site or from the declaration.
    fn references(
        &self,
        uri: String,
        position: bindings::Position,
        include_declaration: bool,
    ) -> Vec<bindings::Location> {
        self.begin_request();
        let this = self.borrow();
        this.refresh(this.doc_cache.keys().map(String::as_str), false);
        let all: Vec<(String, bindings::Range, bindings::Location)> = (this.doc_cache.keys())
            .flat_map(|doc_uri| {
                (this.ensure_checked(doc_uri).outputs.references.into_iter())
                    .map(move |(range, location)| (doc_uri.clone(), range, location))
            })
            .collect();
        let declared = || {
            (all.iter().map(|(_, _, location)| location))
                .find(|location| location.uri == uri && position_in_range(position, location.range))
                .cloned()
        };
        let reference = this.reference_at(&uri, position);
        let Some(target) = reference.map(|(_, location)| location).or_else(declared) else {
            return vec![];
        };
        let mut result: Vec<bindings::Location> = all
            .into_iter()
            .filter(|(_, _, location)| *location == target)
            .map(|(src_uri, range, _)| bindings::Location::new(src_uri, range))
            .collect();
        if include_declaration && !result.contains(&target) {
            result.push(target);
        }
        result
    }

    // The class member declared at `position`, if any, rendered as markdown. Otherwise, the
    // inferred type of the local variable read there (a bare read like `Write x`/`Set y = x`,
    // not a subscripted one — see `hover_type`) and/or what the macro invocation there
    // expanded to — both shown together when both apply (e.g. a variable passed as a macro
    // argument), since they answer different questions.
    fn hover(&self, uri: String, position: bindings::Position) -> Option<String> {
        self.begin_request();
        if let Some(member) = self.hover_member(uri.clone(), position) {
            let this = self.borrow();
            let class = (member.uri.as_deref())
                .and_then(|uri| this.cls_details(uri).ok())
                .map(|details| details.name.it.clone());
            return Some(render::format_member_hover(&member, class.as_deref()));
        }
        let ty = self
            .hover_type(uri.clone(), position)
            .map(|ty| format!("```objectscript\n{ty}\n```"));
        let expansion = self
            .macro_expansion(uri, position)
            .map(|expansion| format!("Expands to:\n```objectscript\n{expansion}\n```"));
        [ty, expansion]
            .into_iter()
            .flatten()
            .reduce(|a, b| format!("{a}\n\n---\n\n{b}"))
    }

    // Classes in the workspace whose name starts with `query`, e.g. for a completion dropdown
    // or workspace-symbol search.
    fn query_cls(&self, query: String) -> Vec<(String, bindings::ClassInfo)> {
        let this = self.borrow();
        this.uris_with_prefix(DocKind::Cls, &query)
            .into_iter()
            .filter_map(|uri| {
                let details = this.cls_details(&uri).ok()?;
                let mut info = bindings::ClassInfo::from(&*details);
                for member in &mut info.members {
                    member.uri = Some(uri.clone());
                }
                Some((uri, info))
            })
            .collect()
    }

    // The members of `cls`, inherited ones included, whose name starts with `query`.
    fn query_mem(&self, mut cls: String, query: String) -> Vec<MemberInfo> {
        check::types::normalize_class_name(&mut cls);
        let mut members = WorkspaceEnv::new(&self.borrow()).members(&cls);
        members.retain(|member| member.name.starts_with(&query));
        members
    }

    // The class declared in `uri` and its members, or (in a `.mac`/`.int` routine) its labels,
    // as a `textDocument/documentSymbol` outline.
    fn document_symbol(&self, uri: String) -> Option<bindings::DocumentSymbol> {
        self.begin_request();
        let this = self.borrow();
        match this.kind(&uri)? {
            DocKind::Cls => {
                let (root, members) = this.class_symbol(&uri)?;
                let members = members.into_iter().map(|(member, _)| member).collect();
                Some(bindings::DocumentSymbol { root, members })
            }
            DocKind::Rtn => this.routine_symbol(&uri),
            DocKind::Inc => None,
        }
    }

    // Classes and members, and routines and labels, across the workspace whose name starts with
    // `query`, as a `workspace/symbol` result. Tier A alone decides which classes/routines match
    // (see `uris_with_prefix`); only matches pay for the full (tier B) parse needed to list
    // their members/labels.
    fn workspace_symbol(&self, query: String) -> Vec<bindings::WorkspaceSymbol> {
        self.begin_request();
        fn symbol_in(
            uri: &str,
            symbol: bindings::SymbolInfo,
            container_name: Option<String>,
        ) -> bindings::WorkspaceSymbol {
            bindings::WorkspaceSymbol {
                name: symbol.name,
                kind: symbol.kind,
                deprecated: symbol.deprecated,
                location: bindings::Location::new(uri.to_string(), symbol.selection_range),
                container_name,
            }
        }
        let query = query.as_bytes();
        let matches = |name: &str| {
            query.is_empty()
                || (name.as_bytes().windows(query.len())).any(|w| w.eq_ignore_ascii_case(query))
        };
        let this = self.borrow();
        let flatten = |uri: &str, root: bindings::SymbolInfo, members: Vec<MemberSymbol>| {
            let container = root.name.clone();
            let root = matches(&container).then(|| symbol_in(uri, root, None));
            let members = (members.into_iter())
                .filter(|(member, _)| matches(&member.name))
                .map(|(member, keyword)| {
                    symbol_in(uri, member, Some(format!("{keyword} • {container}")))
                });
            root.into_iter().chain(members).collect::<Vec<_>>()
        };
        let cls_symbols = (this.uris_with_prefix(DocKind::Cls, "").into_iter())
            .filter_map(|uri| Some((this.class_symbol(&uri)?, uri)))
            .flat_map(|((root, members), uri)| flatten(&uri, root, members));

        let routines = this.docs().filter(|(_, kind, _)| *kind == DocKind::Rtn);
        this.refresh(routines.map(|(uri, ..)| uri), true);
        let rtn_symbols = (this.uris_with_prefix(DocKind::Rtn, "").into_iter())
            .filter_map(|uri| Some((this.routine_symbol(&uri)?, uri)))
            .flat_map(|(symbol, uri)| {
                let labels = symbol.members.into_iter().map(|label| (label, "Label"));
                flatten(&uri, symbol.root, labels.collect())
            });

        cls_symbols.chain(rtn_symbols).collect()
    }
}

impl Workspace {
    // Cheap (no full check needed) unless `position` is inside a method body, where it could
    // be on a call to a *different* member — then a full check's recorded references is the
    // only way to tell "hovering Foo's own body" apart from "hovering a call to Bar inside it".
    fn hover_member(&self, uri: String, position: bindings::Position) -> Option<MemberInfo> {
        let this = self.borrow();
        if this.kind(&uri)? != DocKind::Cls {
            return None;
        }
        let details = this.cls_details(&uri).ok()?;
        let member = details
            .members
            .all()
            .find(|member| position_in_range(position, member.range))?;
        if let MemberKindSpecificDetails::MethodOrClassMethod(method) = &member.it.kind {
            let body_start = method.body.range.start;
            if position >= body_start {
                let (_, location) = this.reference_at(&uri, position)?;
                if this.kind(&location.uri)? != DocKind::Cls {
                    return None;
                }
                let target = this.cls_details(&location.uri).ok()?;
                return target
                    .members
                    .declared_at(location.range)
                    .map(|m| MemberInfo {
                        uri: Some(location.uri.clone()),
                        ..MemberInfo::of(m, &target)
                    });
            }
        }
        Some(MemberInfo {
            uri: Some(uri),
            ..MemberInfo::of(member, &details)
        })
    }

    // The inferred type of the local variable read at `position`, if any — covers a bare read
    // of a local (`Write x`, `Set y = x`, ...), not a subscripted one (`x(1)`, whose type is
    // just "is anything assigned", not that element's actual type) or the target of the `Set`
    // that assigns it (see the `ParenedExpr::Normal` peek in `check::mod` for why).
    fn hover_type(&self, uri: String, position: bindings::Position) -> Option<String> {
        self.borrow()
            .ensure_checked(&uri)
            .outputs
            .hover_types
            .into_iter()
            .find(|(range, _)| position_in_range(position, *range))
            .map(|(_, ty)| ty)
    }

    // What the macro invocation at `position` expanded to, if any. `.mac`/`.int` only -- a
    // `.cls` method body's expansion isn't kept for hover, and a `.inc` file's own macros can't
    // be expanded independently of whoever `#include`s it (see `DocDetails::Inc`).
    fn macro_expansion(&self, uri: String, position: bindings::Position) -> Option<String> {
        let this = self.borrow();
        if this.kind(&uri)? != DocKind::Rtn {
            return None;
        }
        this.rtn_details(&uri)
            .ok()?
            .map
            .macro_expansion_at_position(position)
    }
}

fn include_names(names: &HashSet<String>) -> HashSet<Name> {
    names
        .iter()
        .map(|name| (DocKind::Inc, name.clone()))
        .collect()
}

// A member as a `documentSymbol` entry, with the keyword it is declared with.
type MemberSymbol = (bindings::SymbolInfo, &'static str);

fn member_symbol(member: &WithRange<MemberDetails>, cls: &ClassDetails) -> MemberSymbol {
    let kind = bindings::MemberKind::of(member, cls);
    let symbol = bindings::SymbolInfo {
        name: member.it.name.to_string(),
        kind: bindings::member_kind_to_symbol_kind(&kind),
        deprecated: member.it.deprecated,
        range: member.range,
        selection_range: member.it.name.range,
    };
    (symbol, bindings::member_keyword(&kind))
}

fn full_range(text: &str) -> bindings::Range {
    bindings::Range {
        start: Position::default(),
        end: OLC::new(text).position(text.len()),
    }
}

fn position_in_range(position: Position, range: bindings::Range) -> bool {
    (range.start..=range.end).contains(&position)
}

pub(crate) fn tygr_error_to_diagnostics(
    e: cos::Error,
    src: &str,
    scope: check::SyntaxScope,
) -> Diagnostic {
    let start = OLC::new(src).position(e.pos());
    let end = Position {
        character: start.character + 1,
        ..start
    };
    check::TypeError::syntax_error(bindings::Range { start, end }, &e, src, scope).into()
}

impl bindings::Guest for bindings::Component {
    type Workspace = Workspace;

    fn parse_style(json: String) -> Result<Style, String> {
        style::parse(&json)
    }
}

impl From<(usize, usize)> for Position {
    fn from(value: (usize, usize)) -> Self {
        let (line, character) = value;
        Position {
            line: line as u32,
            character: character as u32,
        }
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use crate::bindings::GuestWorkspace;

    use super::*;

    // `Test.Sub` calls `Test.Base`'s `Foo`, each in its own document.
    fn base_and_sub() -> (Workspace, String, String) {
        let workspace = Workspace::new();
        let (base_uri, sub_uri) = ("Base.cls".to_string(), "Sub.cls".to_string());
        workspace.open(
            base_uri.clone(),
            "Class Test.Base {\nClassMethod Foo() {\n}\n}\n".to_string(),
        );
        workspace.open(
            sub_uri.clone(),
            "Class Test.Sub {\nClassMethod Bar() {\n do ##class(Test.Base).Foo()\n}\n}\n"
                .to_string(),
        );
        (workspace, base_uri, sub_uri)
    }

    fn text(hint: &bindings::InlayHint) -> String {
        hint.label.iter().map(|part| &*part.value).collect()
    }

    fn span(range: bindings::Range) -> ((u32, u32), (u32, u32)) {
        (
            (range.start.line, range.start.character),
            (range.end.line, range.end.character),
        )
    }

    // A link's target as `references` lists it.
    fn target(link: &bindings::LocationLink) -> bindings::Location {
        bindings::Location::new(link.target_uri.clone(), link.target_selection_range)
    }

    #[track_caller]
    pub(crate) fn assert_clean(workspace: &Workspace, uri: &str) {
        let diagnostics = workspace.diagnostics(uri.to_string());
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
    }

    #[test]
    fn dependency_invalidation() {
        let (workspace, base_uri, sub_uri) = base_and_sub();

        assert_clean(&workspace, &sub_uri);

        // Editing `Base` should invalidate `Sub` too, even though `Sub` wasn't touched.
        let affected: HashSet<String> = workspace
            .open(
                base_uri.clone(),
                "Class Test.Base {\nClassMethod Foo() {\n Quit\n}\n}\n".to_string(),
            )
            .into_iter()
            .collect();
        assert!(affected.contains(&base_uri));
        assert!(affected.contains(&sub_uri));

        assert_eq!(workspace.close(base_uri.clone()), [base_uri, sub_uri]);
    }

    #[test]
    fn include_dependency_invalidation() {
        let workspace = Workspace::new();
        let inc_uri = "Shared.inc".to_string();
        let mac_uri = "Main.mac".to_string();
        workspace.open(
            inc_uri.clone(),
            "ROUTINE Shared [Type=INC]\n#define GREETING \"hi\"\n".to_string(),
        );
        workspace.open(
            mac_uri.clone(),
            "ROUTINE Main\n\n#include Shared\n\tQuit\n".to_string(),
        );

        assert_clean(&workspace, &mac_uri);

        let affected: HashSet<String> = workspace
            .open(
                inc_uri.clone(),
                "ROUTINE Shared [Type=INC]\n#define GREETING \"hello\"\n".to_string(),
            )
            .into_iter()
            .collect();
        assert!(affected.contains(&inc_uri));
        assert!(affected.contains(&mac_uri));
    }

    #[test]
    fn a_server_folder_uri_keeps_its_kind_past_the_query() {
        let workspace = Workspace::new();
        let uri = "isfs://irishealth:ns/Pkg/Cls.cls?generated=1".to_string();
        let text = "Class Pkg.Cls {\nClassMethod Foo() {\n Write undefinedVar\n}\n}\n".to_string();
        assert_eq!(workspace.open(uri.clone(), text), vec![uri.clone()]);
        assert!(!workspace.diagnostics(uri).is_empty());
        for (uri, kind) in [
            ("file:///x/Y.mac#frag", Some(DocKind::Rtn)),
            ("isfs://srv:ns/?csp", None),
            ("C:\\dir\\Z.inc", Some(DocKind::Inc)),
            ("/Users/a:b/W.cls", Some(DocKind::Cls)),
            ("Base.cls", Some(DocKind::Cls)),
            ("/x/hash#dir/T.cls", Some(DocKind::Cls)),
            ("what?/T.mac", Some(DocKind::Rtn)),
            ("C:\\proj#1\\Z.inc", Some(DocKind::Inc)),
            ("\\\\?\\C:\\proj\\T.cls", Some(DocKind::Cls)),
            ("\\\\.\\C:\\proj#1\\T.cls", Some(DocKind::Cls)),
        ] {
            assert_eq!(DocKind::from_uri(uri), kind, "{uri}");
        }
    }

    #[test]
    fn opening_a_missing_include_later_invalidates_its_includers() {
        let workspace = Workspace::new();
        let mac_uri = "Main.mac".to_string();
        let block_uri = "Block.mac".to_string();
        let cls_uri = "User.cls".to_string();
        let inc_uri = "Shared.inc".to_string();
        workspace.open(
            mac_uri.clone(),
            "ROUTINE Main\n\n#include Shared\n\tQuit\n".to_string(),
        );
        workspace.open(
            block_uri.clone(),
            "ROUTINE Block\n\n#include Shared\n\t$$$TRY } catch { }\n\tQuit\n".to_string(),
        );
        workspace.open(
            cls_uri.clone(),
            "Include Shared\nClass Test.User {\nClassMethod Foo() {\n#include B\n}\n}\n"
                .to_string(),
        );
        for uri in [&mac_uri, &block_uri, &cls_uri] {
            let diagnostics = workspace.diagnostics(uri.clone());
            assert!(
                diagnostics
                    .iter()
                    .any(|d| d.message.contains("Cannot find include file 'Shared'")),
                "{diagnostics:?}"
            );
        }

        let affected: HashSet<String> = workspace
            .open(
                inc_uri.clone(),
                "ROUTINE Shared [Type=INC]\n#define TRY try {\n".to_string(),
            )
            .into_iter()
            .collect();
        assert!(affected.contains(&mac_uri), "{affected:?}");
        assert!(affected.contains(&block_uri), "{affected:?}");
        assert!(affected.contains(&cls_uri), "{affected:?}");
        let affected = workspace.open("B.inc".to_string(), "ROUTINE B [Type=INC]\n".to_string());
        assert!(affected.contains(&cls_uri), "{affected:?}");
        for uri in [&mac_uri, &block_uri, &cls_uri] {
            assert_clean(&workspace, uri);
        }
    }

    #[test]
    fn a_failed_expansion_is_retried_when_an_include_it_met_changes() {
        let workspace = Workspace::new();
        let mac_uri = "Main.mac".to_string();
        let inc_uri = "Shared.inc".to_string();
        // Parses only once `$$$Open` expands to a command with its brace.
        workspace.open(
            mac_uri.clone(),
            "ROUTINE Main\n#include Shared\n\t$$$Open\n\tWrite 1\n\t}\n\tQuit\n".to_string(),
        );
        let include = |body: &str| format!("ROUTINE Shared [Type=INC]\n#define Open {body}\n");
        let clean = || workspace.diagnostics(mac_uri.clone()).is_empty();
        assert!(!clean());
        let (braced, bare) = ("If $Random(2) {", "If $Random(2)");
        for (body, parses) in [(braced, true), (bare, false), (braced, true)] {
            let affected = workspace.open(inc_uri.clone(), include(body));
            assert!(affected.contains(&mac_uri), "{body}: {affected:?}");
            assert_eq!(clean(), parses, "{body}");
        }
        assert!(workspace.close(inc_uri).contains(&mac_uri));
        assert!(!clean());
        // A new environment may hold the include.
        let mut declarations = declared::Declarations::default();
        let source = bindings::Source {
            text: include(braced),
            uri: None,
        };
        declarations.includes.insert("Shared".to_string(), source);
        workspace.set_iris(Some(Box::new(declarations)));
        assert!(clean());
    }

    #[test]
    fn opening_a_missing_class_later_invalidates_its_users() {
        let workspace = Workspace::new();
        let base_uri = "Base.cls".to_string();
        let sub_uri = "Sub.cls".to_string();
        workspace.open(
            sub_uri.clone(),
            "Class Test.Sub {\nClassMethod Bar() {\n do ##class(Test.Base).Foo()\n}\n}\n"
                .to_string(),
        );
        let before = workspace.diagnostics(sub_uri.clone());
        assert!(!before.is_empty(), "{before:?}");

        let affected: HashSet<String> = workspace
            .open(
                base_uri.clone(),
                "Class Test.Base {\nClassMethod Foo() {\n}\n}\n".to_string(),
            )
            .into_iter()
            .collect();
        assert!(affected.contains(&sub_uri), "{affected:?}");
        assert_clean(&workspace, &sub_uri);
    }

    #[test]
    fn process_docs_checks_the_documents_that_have_no_current_check() {
        let workspace = Workspace::new();
        for (uri, text) in [
            ("A.cls", "Class Test.A {\n}\n"),
            ("R.mac", "ROUTINE R\n\tQuit\n"),
            ("I.inc", "ROUTINE I [Type=INC]\n#define X 1\n"),
            // Neither parses: the first from its header on, the second past it.
            ("Header.cls", "Clas Test.Header {\n}\n"),
            ("Body.cls", "Class Test.Body {\nProperty\n}\n"),
        ] {
            workspace.open(uri.to_string(), text.to_string());
        }
        let progress = |n| {
            let bindings::Progress { processed, total } = workspace.process_docs(n);
            (processed, total)
        };
        // A header that doesn't parse leaves nothing to compute, and `n = 0` computes nothing.
        assert_eq!(progress(0), (1, 5));
        assert_eq!(progress(0), (1, 5));
        assert_eq!(progress(1), (2, 5));
        assert_eq!(progress(10), (5, 5));
        assert_eq!(progress(1), (5, 5));
    }

    #[test]
    fn what_stales_a_check_makes_its_document_pending_again() {
        let (workspace, base_uri, _) = base_and_sub();
        workspace.open("R.mac".to_string(), "ROUTINE R\n\tQuit\n".to_string());
        // How many documents need no check, before and after checking them all.
        let rechecked = || {
            let before = workspace.process_docs(0).processed;
            (before, workspace.process_docs(10).processed)
        };
        assert_eq!(rechecked(), (0, 3));
        // `Sub` calls into the class edited; the routine doesn't.
        workspace.open(
            base_uri.clone(),
            "Class Test.Base {\nClassMethod Foo() {\n Quit\n}\n}\n".to_string(),
        );
        assert_eq!(rechecked(), (1, 3));
        workspace.set_env(vec![]).unwrap();
        assert_eq!(rechecked(), (0, 3));
        let _ = workspace.set_style(style::parse("{}").ok(), None);
        assert_eq!(rechecked(), (0, 3));
        workspace.set_inlay_hints(Default::default());
        assert_eq!(rechecked(), (0, 3));
        // The filter applies as `diagnostics` reports, so every check stays.
        workspace.set_diagnostics(vec!["off:all".into()]).unwrap();
        assert_eq!(rechecked(), (3, 3));
        workspace.close(base_uri);
        assert_eq!(rechecked(), (1, 2));
    }

    #[test]
    fn open_directory_keys_every_source_file_by_its_url() {
        let dir = std::env::temp_dir().join(format!("ascot-open-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("pkg")).unwrap();
        std::fs::write(dir.join("pkg/A.cls"), "Class Test.A {\n}\n").unwrap();
        std::fs::write(dir.join("R.mac"), "ROUTINE R\n Quit\n").unwrap();
        std::fs::write(dir.join("notes.txt"), "skipped").unwrap();
        let workspace = Workspace::new();
        let (mut opened, affected) = workspace.open_directory(&dir);
        std::fs::remove_dir_all(&dir).unwrap();
        opened.sort();
        let url = |p: &str| url::Url::from_file_path(dir.join(p)).unwrap().to_string();
        assert_eq!(opened, [url("R.mac"), url("pkg/A.cls")]);
        assert_eq!(affected.len(), 2, "{affected:?}");
        assert_eq!(workspace.uris().len(), 2);
    }

    #[test]
    fn set_env_forgets_what_the_old_server_said() {
        let workspace = mock_iris(None, None);
        let uri = "Owner.cls".to_string();
        workspace.open(
            uri.clone(),
            "Class Test.Owner {\nProperty P As App.NotOpen;\n}\n".to_string(),
        );
        assert!(workspace.diagnostics(uri.clone()).is_empty());
        assert_eq!(
            workspace.set_env(vec![]).unwrap(),
            std::slice::from_ref(&uri)
        );
        let diagnostics = workspace.diagnostics(uri);
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        assert!(diagnostics[0].message.contains("App.NotOpen"));
    }

    // The host hands over a declaration file's bytes, gzipped as the pre-built asset ships or not;
    // one another ascot wrote is no environment at all.
    #[test]
    fn a_declaration_file_passed_as_bytes_is_the_environment() {
        use std::io::Write;
        let file = |version: &str| {
            format!(
                r#"{{"version":"{version}","namespace":"%SYS","classes":{{"%Library.String":{{"header":"Class %String [ ClassType = datatype ]","members":[]}},"Demo.Base":{{"header":"Class Demo.Base","members":[{{"header":"ClassMethod Hello() As %String"}}]}}}},"includes":{{}},"routines":{{}}}}"#
            )
        };
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gz.write_all(file(declared::DECLARATIONS_VERSION).as_bytes())
            .unwrap();
        let source = "Class Test.Use {\nClassMethod M() As %String {\n Quit ##class(Demo.Base).Hello()\n}\n}\n";
        for bytes in [
            gz.finish().unwrap(),
            file(declared::DECLARATIONS_VERSION).into_bytes(),
        ] {
            let workspace = Workspace::new();
            workspace
                .set_env(vec![bindings::Env::Declarations(bytes)])
                .unwrap();
            workspace.open("Use.cls".to_string(), source.to_string());
            assert_clean(&workspace, "Use.cls");
        }
        // One another ascot wrote is refused.
        let incompatible = bindings::Env::Declarations(file("0.1.0").into_bytes());
        assert!(Workspace::new().set_env(vec![incompatible]).is_err());
    }

    #[test]
    fn without_iris_a_property_type_outside_the_workspace_is_an_error() {
        let workspace = Workspace::new();
        let uri = "Owner.cls".to_string();
        workspace.open(
            uri.clone(),
            "Class Test.Owner {\nProperty P As App.NotOpen;\n}\n".to_string(),
        );
        let diagnostics = workspace.diagnostics(uri);
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        assert_eq!(diagnostics[0].severity, bindings::DiagnosticSeverity::Error);
        assert!(diagnostics[0].message.contains("App.NotOpen"));
    }

    struct MockIrisClient {
        is_datatype: Option<bool>,
        mem: Option<bindings::MemberInfo>,
    }

    impl crate::IrisContext for MockIrisClient {
        fn get_cls(&self, _cls: &str) -> Result<Option<bindings::ClassInfo>, String> {
            Ok(Some(bindings::ClassInfo {
                doc: String::new(),
                name: String::new(),
                members: self.mem.clone().into_iter().collect(),
                class_type: (self.is_datatype == Some(true))
                    .then_some(bindings::ClassType::Datatype),
                ..Default::default()
            }))
        }
        fn get_inc(&self, _name: &str) -> Result<Option<bindings::Source>, String> {
            Ok(None)
        }
        fn get_rtn(&self, _name: &str) -> Result<Option<bindings::RoutineInfo>, String> {
            Ok(None)
        }
    }

    fn mock_iris(is_datatype: Option<bool>, mem: Option<bindings::MemberInfo>) -> Workspace {
        let iris = MockIrisClient { is_datatype, mem };
        Workspace::native(Some(Box::new(iris)), None)
    }

    #[test]
    fn without_iris_a_superclass_outside_the_workspace_is_an_error_at_the_extends() {
        let workspace = Workspace::new();
        let uri = "Probe.cls".to_string();
        // With no IRIS there is no environment: `%RegisteredObject` doesn't exist, which is
        // reported where it is named; past it the hierarchy is unknown, so a member nobody
        // declares is unconfirmed rather than missing.
        workspace.open(
            uri.clone(),
            "Class Test.Probe Extends %RegisteredObject {\nMethod Foo() {\n do ..SomeInheritedMethod()\n quit\n}\n}\n".to_string(),
        );

        let diagnostics = workspace.diagnostics(uri);
        assert_eq!(diagnostics.len(), 2, "{diagnostics:?}");
        assert_eq!(diagnostics[0].severity, bindings::DiagnosticSeverity::Error);
        assert!(diagnostics[0].message.contains("%Library.RegisteredObject"));
        assert_eq!(diagnostics[0].range.start.line, 0);
        assert_eq!(
            diagnostics[1].severity,
            bindings::DiagnosticSeverity::Information
        );
        assert!(diagnostics[1].message.contains("SomeInheritedMethod"));
        assert_eq!(diagnostics[1].range.start.line, 2);
    }

    // The user-command alternative's failure is not appended to the command report: one line,
    // as before `ZNAME args` could be parsed, and `ZNAME args` itself still is.
    #[test]
    fn an_unrecognized_command_is_reported_in_one_line() {
        for (body, start) in [
            (
                "ClassMethod M(x) {\n Ydummyword x\n}\n",
                "`Ydummyword` must be a command; the commands are",
            ),
            (
                "ClassMethod M() {\n ZKill\n}\n",
                "`ZKill` must be followed by a well-formed argument",
            ),
        ] {
            let diagnostics = class_diagnostics(body);
            let error = diagnostics
                .iter()
                .find(|d| d.code == "A8073")
                .expect("A8073");
            assert!(error.message.contains(start), "{}", error.message);
            assert!(!error.message.contains('\n'), "{}", error.message);
        }
        let diagnostics = class_diagnostics("ClassMethod M(x) {\n ZFoo x\n Quit\n}\n");
        assert!(
            diagnostics.iter().any(|d| d.code == "A5362"),
            "{diagnostics:?}"
        );
    }

    #[test]
    fn with_an_environment_a_superclass_it_lacks_is_information_at_the_extends() {
        let empty = format!(
            r#"{{"version":"{}","namespace":"%SYS","classes":{{}},"includes":{{}},"routines":{{}}}}"#,
            declared::DECLARATIONS_VERSION
        );
        let workspace = Workspace::new();
        workspace
            .set_env(vec![bindings::Env::Declarations(empty.into_bytes())])
            .unwrap();
        let uri = "Probe.cls".to_string();
        workspace.open(
            uri.clone(),
            "Class Test.Probe Extends Nope.Missing {\nMethod Foo() {\n do ..SomeInheritedMethod()\n quit\n}\n}\n".to_string(),
        );

        let diagnostics = workspace.diagnostics(uri);
        assert_eq!(diagnostics.len(), 2, "{diagnostics:?}");
        assert!(
            diagnostics
                .iter()
                .all(|d| d.severity == bindings::DiagnosticSeverity::Information)
        );
        assert!(diagnostics[0].message.contains("Nope.Missing"));
        let range = diagnostics[0].range;
        assert_eq!(
            (range.start.character, range.end.character),
            (25, 37),
            "{range:?}"
        );
        assert!(diagnostics[1].message.contains("SomeInheritedMethod"));
    }

    #[test]
    fn a_generated_routine_is_navigation_only() {
        let workspace = styled(r#"{"command": {"case": "lower"}}"#);
        let generated = "Pkg.Cls.1.int".to_string();
        let text = "ROUTINE Pkg.Cls.1 [Type=INT,Generated]\n ;Pkg.Cls.1\nzFoo(a) methodimpl {\n Set unused = a\n Quit never }\nzBar() methodimpl {\n Do zFoo(1) }\n";
        workspace.open(generated.clone(), text.to_string());
        assert!(workspace.diagnostics(generated.clone()).is_empty());
        assert!(
            workspace
                .inlay_hint(generated.clone(), bindings::Range::default())
                .is_empty()
        );
        let set = || bindings::Range::point((3, 1).into());
        assert_eq!(workspace.format(generated.clone()), Some(vec![]));
        assert!(workspace.code_actions(generated.clone(), set()).is_empty());
        let call = (6, 4).into();
        assert!(workspace.definition(generated, call).is_some());
        // The same code as a routine of its own is reported on.
        let edited = "Plain.int".to_string();
        let text = text
            .replace(",Generated", "")
            .replace("methodimpl", "public");
        workspace.open(edited.clone(), text);
        assert!(!workspace.diagnostics(edited.clone()).is_empty());
        assert!(!workspace.format(edited.clone()).unwrap().is_empty());
        // IRIS takes no comment in an `.int` routine without giving it a line: no turn-off.
        assert_eq!(workspace.code_actions(edited, set()).len(), 1);
    }

    #[test]
    fn open_ignores_a_file_with_an_unrecognized_extension() {
        let workspace = Workspace::new();
        let uri = "notes.txt".to_string();
        workspace.open(
            uri.clone(),
            "this is not ObjectScript at all {{{".to_string(),
        );
        assert!(workspace.diagnostics(uri).is_empty());
    }

    #[test]
    fn close_removes_every_document_under_a_directory() {
        let workspace = Workspace::new();
        let class = |name: &str| format!("Class {name} {{\nClassMethod M() {{\n quit\n}}\n}}\n");
        workspace.open("file:///w/a/One.cls".to_string(), class("a.One"));
        workspace.open("file:///w/a/b/Two.cls".to_string(), class("a.b.Two"));
        workspace.open("file:///w/ab/Three.cls".to_string(), class("ab.Three"));
        let affected = workspace.close("file:///w/a".to_string());
        assert!(affected.contains(&"file:///w/a/b/Two.cls".to_string()));
        assert_eq!(workspace.uris(), ["file:///w/ab/Three.cls"]);
        workspace.close("file:///w/ab/".to_string());
        assert!(workspace.uris().is_empty());
    }

    #[test]
    fn close_ignores_the_query_and_fragment_of_a_directory() {
        let docs = [
            "isfs://srv:ns/Pkg/A.cls?project=p",
            "isfs://srv:ns/Pkg/Sub/B.cls?project=p",
            "isfs://srv:ns/Other/C.cls?project=p",
            "isfs://srv:other/Pkg/D.cls?project=p",
        ];
        let left = |directory: &str| {
            let workspace = Workspace::new();
            for doc in docs {
                workspace.open(doc.to_string(), "Class Pkg.A {\n}\n".to_string());
            }
            workspace.close(directory.to_string());
            workspace.uris()
        };
        for directory in [
            "isfs://srv:ns/Pkg",
            "isfs://srv:ns/Pkg?project=p",
            "isfs://srv:ns/Pkg/?project=p",
            "isfs://srv:ns/Pkg#frag",
        ] {
            assert_eq!(left(directory), docs[2..], "{directory}");
        }
        for directory in ["isfs://srv:ns?project=p", "isfs://srv:ns/?project=p"] {
            assert_eq!(left(directory), docs[3..], "{directory}");
        }
    }

    #[test]
    fn close_keeps_the_hash_and_question_mark_of_a_file_path() {
        let workspace = Workspace::new();
        for doc in ["/w/a/X.cls", "/w/a#b/Y.cls", "c:/w/a?b/Z.cls"] {
            workspace.open(doc.to_string(), "Class Pkg.A {\n}\n".to_string());
        }
        workspace.close("/w/a#b".to_string());
        assert_eq!(workspace.uris(), ["/w/a/X.cls", "c:/w/a?b/Z.cls"]);
        workspace.close("c:/w/a?b".to_string());
        assert_eq!(workspace.uris(), ["/w/a/X.cls"]);
    }

    #[test]
    fn close_removes_nothing_under_an_empty_or_bare_scheme_uri() {
        let docs = [
            "/abs/a/One.cls",
            "A.cls",
            "c:/w/a/V.cls",
            "file:///w/a/F.cls",
            "isfs://srv:ns/Pkg/A.cls",
            "isfs://srv:other/Pkg/D.cls",
            "rel/a/Two.cls",
        ];
        let workspace = Workspace::new();
        for doc in docs {
            workspace.open(doc.to_string(), "Class Pkg.A {\n}\n".to_string());
        }
        for uri in ["", "?q", "file:", "file://", "isfs:", "isfs://", "c:"] {
            assert_eq!(workspace.close(uri.to_string()), [uri], "{uri}");
            assert_eq!(workspace.uris(), docs, "{uri}");
        }
        workspace.close("file:///".to_string());
        workspace.close("c:/".to_string());
        workspace.close("/".to_string());
        assert_eq!(workspace.uris(), [docs[1], docs[4], docs[5], docs[6]]);
    }

    #[test]
    fn diagnostics_and_inlay_hint_share_one_check() {
        let workspace = Workspace::new();
        let uri = "Shared.cls".to_string();
        workspace.open(
            uri.clone(),
            "Class Test.Shared {\nClassMethod Foo() As %Integer {\n set x = ..Bar()\n write x\n quit x\n}\nClassMethod Bar() As %Integer {\n quit 1\n}\n}\n".to_string(),
        );
        let diagnostics_of = |uri: &str| {
            let mut diagnostics = workspace.diagnostics(uri.to_string());
            diagnostics.retain(|d| d.code != "A8061");
            diagnostics
        };
        let diagnostics = diagnostics_of(&uri);
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        let hints = workspace.inlay_hint(uri.clone(), bindings::Range::default());
        assert!(!hints.is_empty(), "expected an inferred-type hint for `x`");
        // Re-checking after an unrelated no-op read shouldn't change the result.
        assert_eq!(diagnostics_of(&uri), diagnostics);
        assert_eq!(workspace.inlay_hint(uri, bindings::Range::default()), hints);
    }

    #[test]
    fn documents_are_listed_in_uri_order() {
        let workspace = Workspace::new();
        let uris: Vec<String> = (10..22).map(|i| format!("C{i}.cls")).collect();
        for (i, uri) in uris.iter().enumerate().rev() {
            workspace.open(uri.clone(), format!("Class Test.C{i} {{\n}}\n"));
        }
        assert_eq!(workspace.set_inlay_hints(Default::default()), uris);
        let symbols = workspace.workspace_symbol(String::new());
        let listed: Vec<&String> = symbols.iter().map(|s| &s.location.uri).collect();
        assert_eq!(listed, uris.iter().collect::<Vec<_>>());
    }

    #[test]
    fn type_hint_spells_the_type_as_the_inlay_hint_options_say() {
        let workspace = Workspace::new();
        let uri = "Spelling.cls".to_string();
        workspace.open(
            uri.clone(),
            "Class Test.Spelling {\nClassMethod Foo() As %Integer {\n set x = ..Bar()\n quit x\n}\nClassMethod Bar() As %Integer {\n quit 1\n}\n}\n".to_string(),
        );
        let type_hint = || {
            workspace
                .inlay_hint(uri.clone(), bindings::Range::default())
                .into_iter()
                .find(|h| text(h).contains("Integer"))
                .map(|h| (text(&h), h.padding_left, h.padding_right))
        };
        let spelled = |type_annotation| bindings::InlayHintOptions {
            type_annotation: Some(type_annotation),
        };
        assert_eq!(type_hint(), Some(("As %Integer".to_string(), true, true)));
        assert_eq!(
            workspace.set_inlay_hints(spelled(bindings::TypeAnnotation::Colon)),
            std::slice::from_ref(&uri)
        );
        assert_eq!(type_hint(), Some((": %Integer".to_string(), false, true)));
        workspace.set_inlay_hints(spelled(bindings::TypeAnnotation::As));
        assert_eq!(type_hint(), Some(("As %Integer".to_string(), true, true)));
        workspace.set_inlay_hints(bindings::InlayHintOptions::default());
        assert_eq!(type_hint(), Some(("As %Integer".to_string(), true, true)));
    }

    // A class name is a part that goes where go to definition on the name goes; the text around
    // it, and a class with no declaration to go to, is plain.
    #[test]
    fn a_class_name_in_a_type_hint_goes_to_the_class() {
        let workspace = Workspace::new();
        workspace.open(
            "Circle.cls".to_string(),
            "Class Test.Circle {\nClassMethod Make() As Test.Circle {\n quit \"\"\n}\n}\n"
                .to_string(),
        );
        let uri = "Use.cls".to_string();
        workspace.open(
            uri.clone(),
            "Class Test.Use {\nClassMethod Run() {\n set c = ##class(Test.Circle).Make()\n set n = ..Count()\n}\nClassMethod Count() As %Integer {\n quit 1\n}\n}\n".to_string(),
        );
        let part = |value: &str, location| bindings::InlayHintLabelPart {
            value: value.to_string(),
            location,
        };
        let link = workspace.definition(uri.clone(), (2, 20).into()).unwrap();
        let circle = bindings::Location::new(link.target_uri, link.target_selection_range);
        assert_eq!(circle.to_string(), "Circle.cls:1:7-18");
        let labels: Vec<_> = (workspace
            .inlay_hint(uri, bindings::Range::default())
            .into_iter())
        .map(|h| h.label)
        .collect();
        assert_eq!(
            labels,
            [
                vec![part("As ", None), part("Test.Circle", Some(circle))],
                vec![part("As %Integer", None)],
            ]
        );
    }

    #[test]
    fn creates_hint_shows_non_new_variable_written_in_subroutine() {
        let workspace = Workspace::new();
        let uri = "CreatesTest.mac".to_string();
        // A legacy subroutine (no `Public(...)` clause) defaults every undeclared local to
        // shared/non-`New`'d — writing `foo` here silently leaks it into the caller's scope.
        workspace.open(
            uri.clone(),
            "ROUTINE Test\n\n\tQuit\n\nSub\t;\n\tSet foo = 1\n\tQuit\n".to_string(),
        );

        assert_clean(&workspace, &uri);

        let hints = workspace.inlay_hint(uri, bindings::Range::default());
        assert!(hints.iter().any(|h| text(h).contains("[foo]")), "{hints:?}");
    }

    #[test]
    fn creates_hint_shows_non_new_variable_written_via_merge() {
        let workspace = Workspace::new();
        let uri = "CreatesTest3.mac".to_string();
        workspace.open(
            uri.clone(),
            "ROUTINE Test\n\n\tQuit\n\nSub\t;\n\tSet bar = 1\n\tMerge foo = bar\n\tQuit\n"
                .to_string(),
        );

        assert_clean(&workspace, &uri);

        let hints = workspace.inlay_hint(uri, bindings::Range::default());
        assert!(
            hints
                .iter()
                .any(|h| text(h).starts_with('[') && text(h).contains("foo")),
            "{hints:?}"
        );
    }

    #[test]
    fn creates_hint_is_absent_for_a_private_by_default_method() {
        let workspace = Workspace::new();
        let uri = "CreatesTest2.cls".to_string();
        // A `ClassMethod` is private-by-default (unlike a legacy subroutine): an undeclared
        // local defaults to `New`'d, so writing one isn't a "creates" leak.
        workspace.open(
            uri.clone(),
            "Class Test.CreatesTest2 {\nClassMethod Foo() {\n set x = 1\n write x\n}\n}\n"
                .to_string(),
        );

        assert_clean(&workspace, &uri);

        let hints = workspace.inlay_hint(uri, bindings::Range::default());
        assert!(!hints.iter().any(|h| text(h).starts_with('[')), "{hints:?}");
    }

    // An argumentless `Do` with its dotted block, and a stand-alone `Else`, get a hint and are
    // skipped; the defect after each is still reported.
    #[test]
    fn checking_continues_past_an_unmodeled_legacy_construct() {
        let diagnostics = diagnostics_for(&[(
            "Legacy.mac",
            "ROUTINE Legacy\nDOTTED\n D\n . S X=1\n D MISSING\n Q\nTIMED\n L +^Legacy(1):5\n E  Q\n D MISSING\n Q\n",
        )]);
        let lines = |severity| -> Vec<u32> {
            diagnostics
                .iter()
                .filter(|d| d.severity == severity)
                .map(|d| d.range.start.line)
                .collect()
        };
        assert_eq!(
            lines(bindings::DiagnosticSeverity::Information),
            [2, 8],
            "{diagnostics:?}"
        );
        assert_eq!(
            lines(bindings::DiagnosticSeverity::Error),
            [4, 9],
            "{diagnostics:?}"
        );
        assert!(diagnostics.iter().all(|d| {
            d.severity != bindings::DiagnosticSeverity::Error || d.message.contains("MISSING")
        }));
    }

    #[test]
    fn hover_type_shows_inferred_local_variable_type() {
        let workspace = Workspace::new();
        let uri = "Hover2.cls".to_string();
        workspace.open(
            uri.clone(),
            "Class Test.Hover2 {\nClassMethod Foo() As %Integer {\n set x = ..Bar()\n write x\n quit x\n}\nClassMethod Bar() As %Integer {\n quit 1\n}\n}\n".to_string(),
        );
        let diagnostics = workspace
            .diagnostics(uri.clone())
            .into_iter()
            .filter(|d| d.code != "A8061")
            .collect::<Vec<_>>();
        assert!(diagnostics.is_empty(), "{diagnostics:?}");

        // Line 3 (` write x`): `x` is at character 7.
        let ty = workspace
            .hover_type(uri.clone(), (3, 7).into())
            .expect("expected a hover type for `x`");
        assert!(ty.contains("Integer"), "{ty}");

        // The `Set` target itself (` set x = ...`, `x` at character 5) isn't covered.
        assert!(workspace.hover_type(uri, (2, 5).into()).is_none());
    }

    #[test]
    fn quoted_argument_pasted_into_dollar_g_is_the_string_alone() {
        let workspace = Workspace::new();
        let uri = "QuotedArg.mac".to_string();
        workspace.open(
            uri.clone(),
            "ROUTINE Test\n\n#define VALUE(%v) $g(%v)\n\n\tWrite $$$VALUE(\"x\")\n\tQuit\n"
                .to_string(),
        );
        assert_clean(&workspace, &uri);
        let expansion = workspace
            .macro_expansion(uri, (4, 10).into())
            .expect("expected a macro expansion at that position");
        assert!(
            expansion.contains("\"x\"") && !expansion.contains("$g("),
            "{expansion:?}"
        );
    }

    #[test]
    fn macro_expansion_shows_expanded_text() {
        let workspace = Workspace::new();
        let uri = "MacroHover.mac".to_string();
        workspace.open(
            uri.clone(),
            "ROUTINE Test\n\n#define GREETING \"hi\"\n\n\tWrite $$$GREETING\n\tQuit\n".to_string(),
        );
        assert_clean(&workspace, &uri);

        // Line 4 (`\tWrite $$$GREETING`): inside the `$$$GREETING` invocation.
        let expansion = workspace
            .macro_expansion(uri.clone(), (4, 10).into())
            .expect("expected a macro expansion at that position");
        assert!(expansion.contains("hi"), "{expansion:?}");

        // Elsewhere on the same line, not inside the invocation.
        assert!(workspace.macro_expansion(uri, (4, 1).into()).is_none());
    }

    #[test]
    fn query_cls_and_query_mem_prefix_match() {
        let workspace = Workspace::new();
        workspace.open(
            "Test.Foo.cls".to_string(),
            "Class Test.Foo {\nClassMethod Bar() {\n}\nClassMethod Baz() {\n}\n}\n".to_string(),
        );
        workspace.open("Other.cls".to_string(), "Class Other {\n}\n".to_string());

        let classes = workspace.query_cls("Test.".to_string());
        assert_eq!(classes.len(), 1);
        assert_eq!(classes[0].0, "Test.Foo.cls");
        assert_eq!(classes[0].1.name, "Test.Foo");

        let members = workspace.query_mem("Test.Foo".to_string(), "Ba".to_string());
        let names: Vec<&str> = members.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(names, ["Bar", "Baz"]);
        let uri = Some("Test.Foo.cls".to_string());
        assert!(members.iter().all(|m| m.uri == uri));

        assert!(workspace.query_cls("NoSuchClass".to_string()).is_empty());
    }

    #[test]
    fn query_mem_lists_the_inherited_members_with_their_classes() {
        let method = |name: &str| bindings::MemberInfo {
            doc: String::new(),
            name: name.to_string(),
            aliases: vec![],
            deprecated: false,
            final_: false,
            kind: bindings::MemberKind::Method(bindings::Signature {
                normal: vec![],
                variadic: None,
                t: None,
                procedure_block: None,
                sql: None,
            }),
            uri: None,
            origin: None,
        };
        let workspace = mock_iris(None, Some(method("Save")));
        workspace.open(
            "Base.cls".to_string(),
            "Class Demo.Base Extends Lib.Stored {\nMethod Open() {\n}\nMethod Close() {\n}\nParameter Close;\n}\n".to_string(),
        );
        workspace.open(
            "Child.cls".to_string(),
            "Class Demo.Child Extends Demo.Base {\nMethod Close() {\n}\n}\n".to_string(),
        );
        let found = |cls: &str, query: &str| -> Vec<String> {
            (workspace
                .query_mem(cls.to_string(), query.to_string())
                .iter())
            .map(|m| format!("{} {}", m.origin.as_deref().unwrap(), m.name))
            .collect()
        };
        assert_eq!(
            found("Demo.Child", ""),
            [
                "Demo.Child Close",
                "Demo.Base Open",
                "Demo.Base Close",
                "Lib.Stored Save"
            ]
        );
        assert_eq!(found("Demo.Child", "S"), ["Lib.Stored Save"]);
        assert_eq!(found("Lib.Stored", ""), ["Lib.Stored Save"]);
        let alone = Workspace::new();
        assert!(
            alone
                .query_mem("Demo.Missing".to_string(), String::new())
                .is_empty()
        );
    }

    #[test]
    fn query_cls_reads_an_empty_sql_name_as_none() {
        let workspace = Workspace::new();
        workspace.open(
            "T.E.cls".to_string(),
            r#"Class T.E Extends %Persistent [ SqlRowIdName = "", SqlTableName = "" ]
{
Property P As %String [ SqlFieldName = "" ];
Relationship R As T.E [ Cardinality = one, Inverse = R, SqlFieldName = "" ];
Index I On P [ SqlName = "" ];
ClassMethod M() [ SqlName = "", SqlProc ]
{
}
Query Q() As %SQLQuery [ SqlName = "", SqlProc, SqlView, SqlViewName = "" ]
{
SELECT 1
}
}
"#
            .to_string(),
        );
        let (_, info) = workspace.query_cls("T.E".to_string()).remove(0);
        assert_eq!((info.sql_table_name, info.sql_row_id_name), (None, None));
        for member in info.members {
            let names = match member.kind {
                bindings::MemberKind::Property(p) => vec![p.sql_field_name],
                bindings::MemberKind::Relationship(r) => vec![r.sql_field_name],
                bindings::MemberKind::Index(i) => vec![i.sql_name],
                bindings::MemberKind::ClassMethod(m) | bindings::MemberKind::Query(m) => {
                    let sql = m.sql.unwrap();
                    vec![sql.name, sql.view_name]
                }
                _ => panic!("{}", member.name),
            };
            assert_eq!(names, vec![None; names.len()], "{}", member.name);
        }
    }

    #[test]
    fn document_symbol_returns_class_and_members() {
        let workspace = Workspace::new();
        let uri = "Test.Foo.cls".to_string();
        workspace.open(
            uri.clone(),
            "Class Test.Foo {\nClassMethod Bar() {\n}\nProperty Baz;\n}\n".to_string(),
        );

        let document_symbol = workspace
            .document_symbol(uri)
            .expect("expected a document symbol");
        assert_eq!(document_symbol.root.name, "Test.Foo");
        assert_eq!(document_symbol.root.kind, bindings::SymbolKind::Class);
        let mut members: Vec<(&str, bindings::SymbolKind)> = document_symbol
            .members
            .iter()
            .map(|m| (m.name.as_str(), m.kind))
            .collect();
        members.sort_by_key(|(name, _)| *name);
        assert_eq!(
            members,
            [
                ("Bar", bindings::SymbolKind::Method),
                ("Baz", bindings::SymbolKind::Property),
            ]
        );

        assert!(
            workspace
                .document_symbol("NoSuchUri.cls".to_string())
                .is_none()
        );
    }

    #[test]
    fn workspace_symbol_finds_classes_and_members_by_name() {
        let workspace = Workspace::new();
        workspace.open(
            "Test.Foo.cls".to_string(),
            "Class Test.Foo {\nClassMethod Bar() {\n}\n}\n".to_string(),
        );
        workspace.open("Other.cls".to_string(), "Class Other {\n}\n".to_string());

        let symbols = workspace.workspace_symbol("test.".to_string());
        let names: Vec<&str> = symbols.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["Test.Foo"]);
        assert_eq!(symbols[0].container_name, None);
        let symbols = workspace.workspace_symbol("bar".to_string());
        let names: Vec<&str> = symbols.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["Bar"]);
        assert_eq!(symbols[0].location.uri, "Test.Foo.cls");
        assert_eq!(
            symbols[0].container_name.as_deref(),
            Some("ClassMethod • Test.Foo")
        );
        assert_eq!(workspace.workspace_symbol(String::new()).len(), 3);
    }

    #[test]
    fn document_symbol_returns_routine_and_labels() {
        let workspace = Workspace::new();
        let uri = "Test.mac".to_string();
        workspace.open(
            uri.clone(),
            "ROUTINE Test\n\n\tQuit\n\nFoo\t;\n\tQuit\n\nBar\t;\n\tQuit\n".to_string(),
        );

        let routine_symbol = workspace
            .document_symbol(uri)
            .expect("expected a routine symbol");
        assert_eq!(routine_symbol.root.name, "Test");
        assert_eq!(routine_symbol.root.kind, bindings::SymbolKind::Module);
        let mut labels: Vec<(&str, bindings::SymbolKind)> = routine_symbol
            .members
            .iter()
            .map(|m| (m.name.as_str(), m.kind))
            .collect();
        labels.sort_by_key(|(name, _)| *name);
        assert_eq!(
            labels,
            [
                ("Bar", bindings::SymbolKind::Function),
                ("Foo", bindings::SymbolKind::Function),
            ]
        );
    }

    #[test]
    fn workspace_symbol_finds_routines_and_labels_by_name() {
        let workspace = Workspace::new();
        workspace.open(
            "Test.mac".to_string(),
            "ROUTINE Test\n\n\tQuit\n\nFoo\t;\n\tQuit\n".to_string(),
        );
        workspace.open(
            "Other.mac".to_string(),
            "ROUTINE Other\n\n\tQuit\n\nBar\t;\n\tQuit\n".to_string(),
        );

        let symbols = workspace.workspace_symbol("Test".to_string());
        let names: Vec<&str> = symbols.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["Test"]);
        let symbols = workspace.workspace_symbol("foo".to_string());
        let names: Vec<&str> = symbols.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["Foo"]);
        assert_eq!(symbols[0].location.uri, "Test.mac");
        assert_eq!(symbols[0].container_name.as_deref(), Some("Label • Test"));
    }

    #[test]
    fn workspace_symbol_parses_a_never_checked_matching_routine() {
        let workspace = Workspace::new();
        // Opened but never otherwise analyzed (no diagnostics/document_symbol/etc. called) --
        // a name match still gets full detail (its label included), same as a class: tier A
        // (the name) is always available for free, but a *match* is worth paying for tier B.
        workspace.open(
            "Matched.mac".to_string(),
            "ROUTINE MatchedRoutine\n\n\tQuit\n\nFoo\t;\n\tQuit\n".to_string(),
        );

        let symbols = workspace.workspace_symbol("o".to_string());
        let names: Vec<&str> = symbols.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["MatchedRoutine", "Foo"]);
    }

    #[test]
    fn hover_member_on_a_call_shows_the_callee_not_the_caller() {
        let workspace = Workspace::new();
        let uri = "HoverCallee.cls".to_string();
        workspace.open(
            uri.clone(),
            "Class Test.HoverCallee {\nClassMethod Foo() {\n do ..Bar()\n}\nClassMethod Bar() {\n}\n}\n"
                .to_string(),
        );
        assert_clean(&workspace, &uri);
        // Character 7 on line 2 (` do ..Bar()`) is on "Bar", inside `Foo`'s own body.
        let member = workspace
            .hover_member(uri, (2, 7).into())
            .expect("expected a member at that position");
        assert_eq!(member.name, "Bar");
    }

    #[test]
    fn hover_member_returns_member_at_position() {
        let workspace = Workspace::new();
        let uri = "Hover.cls".to_string();
        workspace.open(
            uri.clone(),
            "Class Test.Hover {\nClassMethod Foo() {\n}\n}\n".to_string(),
        );
        let member = workspace
            .hover_member(uri.clone(), (1, 5).into())
            .expect("expected a member at that position");
        assert_eq!(member.name, "Foo");
        assert!(workspace.hover_member(uri, (0, 0).into()).is_none());
    }

    #[test]
    fn hover_renders_member_as_markdown() {
        let workspace = Workspace::new();
        let uri = "Hover.cls".to_string();
        workspace.open(
            uri.clone(),
            "Class Test.Hover {\nClassMethod Foo() {\n}\n}\n".to_string(),
        );
        let markdown = workspace
            .hover(uri, (1, 5).into())
            .expect("expected hover text at that position");
        assert_eq!(markdown, "(**Test.Hover**) ClassMethod <u>**Foo**</u>()");
    }

    #[test]
    fn hover_shows_both_type_and_macro_expansion_when_both_apply() {
        let workspace = Workspace::new();
        let uri = "MacroArg.mac".to_string();
        workspace.open(
            uri.clone(),
            "ROUTINE Test\n\n#define X(%a) %a\n\n\tSet x = 1\n\tWrite $$$X(x)\n\tQuit\n"
                .to_string(),
        );
        assert_clean(&workspace, &uri);

        // `x` is a macro argument: a hover type and a macro expansion both apply.
        let position = (5, 12).into();
        assert!(workspace.hover_type(uri.clone(), position).is_some());
        assert!(workspace.macro_expansion(uri.clone(), position).is_some());

        let hover = workspace
            .hover(uri, position)
            .expect("expected hover text at that position");
        assert!(hover.contains("DataType"), "{hover}");
        assert!(hover.contains("Expands to"), "{hover}");
    }

    #[test]
    fn definition_resolves_member_reference() {
        let (workspace, base_uri, sub_uri) = base_and_sub();

        let link = workspace
            .definition(sub_uri, (2, 24).into())
            .expect("expected a definition at that position");
        assert_eq!(link.target_uri, base_uri);
        // The name, `Foo` in `ClassMethod Foo() {`, is selected; the whole member is revealed.
        assert_eq!(span(link.target_selection_range), ((1, 12), (1, 15)));
        assert_eq!(span(link.target_range), ((1, 0), (2, 1)));
        assert_eq!(
            link.origin_selection_range.map(span),
            Some(((2, 23), (2, 26)))
        );
    }

    #[test]
    fn row_instance_percent_accesses_property_like_instance_percent() {
        let workspace = mock_iris(Some(true), None);
        let uri = "RPercent.cls".to_string();
        workspace.open(
            uri.clone(),
            "Class Test.RPercent {\nProperty P1 As %Numeric;\nMethod Get() As %Numeric {\n return r%P1\n}\nClassMethod ClassGet() As %Numeric {\n return r%P1\n}\n}\n"
                .to_string(),
        );
        let diagnostics = workspace.diagnostics(uri.clone());
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        assert!(
            diagnostics[0].message.contains("instance member"),
            "{diagnostics:?}"
        );
        assert_eq!(diagnostics[0].range.start.line, 6);

        // `r%P1` inside the instance method (line 3) should resolve like `..P1`/`i%P1` —
        // go-to-definition finds the property declaration.
        let link = workspace
            .definition(uri, (3, 10).into())
            .expect("expected a definition for `r%P1`");
        assert_eq!(link.target_selection_range.start.line, 1);
    }

    #[test]
    fn definition_resolves_bare_class_reference() {
        let (workspace, base_uri, sub_uri) = base_and_sub();

        // Position inside "Base", within the `##class(Test.Base)` literal itself.
        let link = workspace
            .definition(sub_uri, (2, 18).into())
            .expect("expected a definition at that position");
        assert_eq!(link.target_uri, base_uri);
        assert_eq!(span(link.target_selection_range), ((0, 6), (0, 15)));
        assert_eq!(span(link.target_range), ((0, 0), (4, 0)));
    }

    #[test]
    fn definition_resolves_a_class_reference_via_the_iris_hosts_own_uri() {
        struct ExternalClassIris;
        impl crate::IrisContext for ExternalClassIris {
            fn get_cls(&self, cls: &str) -> Result<Option<bindings::ClassInfo>, String> {
                Ok((cls == "Test.External").then(|| bindings::ClassInfo {
                    doc: String::new(),
                    name: cls.to_string(),
                    uri: Some("mock:///External.cls".to_string()),
                    ..Default::default()
                }))
            }
            fn get_inc(&self, _name: &str) -> Result<Option<bindings::Source>, String> {
                Ok(None)
            }
            fn get_rtn(&self, _name: &str) -> Result<Option<bindings::RoutineInfo>, String> {
                Ok(None)
            }
        }
        let workspace = Workspace::native(Some(Box::new(ExternalClassIris)), None);
        let uri = "Sub.cls".to_string();
        workspace.open(
            uri.clone(),
            "Class Test.Sub {\nClassMethod Bar() {\n do ##class(Test.External).Foo()\n}\n}\n"
                .to_string(),
        );
        let link = workspace
            .definition(uri, (2, 18).into())
            .expect("expected a definition at that position");
        assert_eq!(link.target_uri, "mock:///External.cls");
        // Nothing of a document outside the workspace is known beyond the host's uri.
        assert_eq!(link.target_range, link.target_selection_range);
    }

    // The uri a method's body is checked under is none a host answers, not even an empty one.
    #[test]
    fn a_hosts_empty_uri_is_not_taken_for_the_method_body() {
        struct EmptyUriIris;
        impl crate::IrisContext for EmptyUriIris {
            fn get_cls(&self, _cls: &str) -> Result<Option<bindings::ClassInfo>, String> {
                Ok(None)
            }
            fn get_inc(&self, name: &str) -> Result<Option<bindings::Source>, String> {
                Ok((name == "Lib").then(|| bindings::Source {
                    text: "ROUTINE Lib [Type=INC]\nFn(a, b)\n quit a\n".to_string(),
                    uri: Some(String::new()),
                }))
            }
            fn get_rtn(&self, _name: &str) -> Result<Option<bindings::RoutineInfo>, String> {
                Ok(None)
            }
        }
        let workspace = Workspace::native(Some(Box::new(EmptyUriIris)), None);
        let uri = "Caller.cls".to_string();
        workspace.open(
            uri.clone(),
            "Include Lib\n\nClass Test.Caller {\nClassMethod Run() {\n write $$Fn(1)\n}\n}\n"
                .to_string(),
        );
        let diagnostics = workspace.diagnostics(uri.clone());
        let short = diagnostics.iter().find(|d| d.code == "A6705");
        let short = short.unwrap_or_else(|| panic!("{diagnostics:?}"));
        let declared = &short.related_information[0].location;
        assert_eq!(declared.uri, "");
        assert_eq!(span(declared.range), ((1, 6), (1, 7)));
        let link = workspace
            .definition(uri, (4, 10).into())
            .expect("expected a definition at that position");
        assert_eq!(link.target_uri, "");
        assert_eq!(span(link.target_selection_range), ((1, 0), (1, 2)));
    }

    #[test]
    fn definition_resolves_same_routine_label_call() {
        let workspace = Workspace::new();
        let uri = "Test.mac".to_string();
        workspace.open(
            uri.clone(),
            "ROUTINE Test\n\tDo Main()\n\tQuit\n\nMain()\n do Sub()\n\tQuit\n\nSub()\n\tQuit\n"
                .to_string(),
        );

        let link = workspace
            .definition(uri.clone(), (5, 5).into())
            .expect("expected a definition at that position");
        assert_eq!(span(link.target_selection_range), ((8, 0), (8, 3)));
        assert_eq!(span(link.target_range), ((8, 0), (9, 5)));
        // Not into the blank line before the next label.
        let link = workspace
            .definition(uri, (1, 5).into())
            .expect("expected a definition at that position");
        assert_eq!(span(link.target_selection_range), ((4, 0), (4, 4)));
        assert_eq!(span(link.target_range), ((4, 0), (6, 5)));
    }

    #[test]
    fn definition_resolves_procedure_block_label_call() {
        let workspace = Workspace::new();
        let uri = "Test.mac".to_string();
        workspace.open(
            uri.clone(),
            "ROUTINE Test\n\tDo Sub()\n\tQuit\n\nSub() {\n\tQuit\n}\n\nOther()\n\tQuit\n"
                .to_string(),
        );

        let link = workspace
            .definition(uri, (1, 5).into())
            .expect("expected a definition at that position");
        assert_eq!(span(link.target_selection_range), ((4, 0), (4, 3)));
        assert_eq!(span(link.target_range), ((4, 0), (6, 1)));
        let cls = "Class Test.A {\nClassMethod Run() {\n\tDo Step() Quit\nStep()\n\tQuit\n}\n}\n";
        workspace.open("A.cls".to_string(), cls.to_string());
        let label = workspace.definition("A.cls".to_string(), (2, 5).into());
        let label = label.map(|link| span(link.target_selection_range));
        assert_eq!(label, Some(((3, 0), (3, 4))));
    }

    // `Second`'s labels, each named once by a `Goto`, a `Do` and a `$ZTRAP`.
    const LABELS: &str = "Class Test.Labels {\nClassMethod First() {\n quit\n}\nClassMethod Second(x) {\n goto:x Done\n do Sub\n set $ZTRAP = \"Trap\"\n quit\nSub\n quit\nTrap\n quit\nDone\n quit\n}\n}\n";

    #[test]
    fn definition_resolves_a_label_of_a_class_method() {
        let workspace = Workspace::new();
        let uri = "Labels.cls".to_string();
        workspace.open(uri.clone(), LABELS.to_string());
        for (at, label) in [
            ((5, 9), ((13, 0), (13, 4))),
            ((6, 5), ((9, 0), (9, 3))),
            ((7, 15), ((11, 0), (11, 4))),
        ] {
            let link = workspace
                .definition(uri.clone(), at.into())
                .expect("expected a definition at that position");
            assert_eq!(span(link.target_selection_range), label, "{at:?}");
            assert_eq!(span(link.target_range), label, "{at:?}");
        }
    }

    #[test]
    fn references_find_a_label_of_a_class_method_from_either_end() {
        let workspace = Workspace::new();
        let uri = "Labels.cls".to_string();
        workspace.open(uri.clone(), LABELS.to_string());
        let lines = |at: (usize, usize)| {
            let mut lines: Vec<u32> = (workspace.references(uri.clone(), at.into(), true).iter())
                .map(|l| l.range.start.line)
                .collect();
            lines.sort();
            lines
        };
        assert_eq!(lines((5, 9)), [5, 13]);
        assert_eq!(lines((13, 1)), [5, 13]);
        // A label of the same name at the same place in another method is another label.
        let twins = "Twins.cls".to_string();
        workspace.open(
            twins.clone(),
            "Class Test.Twins {\nClassMethod A() {\n goto Done\nDone\n quit\n}\nClassMethod B() {\n goto Done\nDone\n quit\n}\n}\n"
                .to_string(),
        );
        let found = workspace.references(twins, (2, 7).into(), true);
        let mut lines: Vec<u32> = found.iter().map(|l| l.range.start.line).collect();
        lines.sort();
        assert_eq!(lines, [2, 3]);
    }

    #[test]
    fn a_label_a_macro_pastes_as_line_and_target_is_listed_once() {
        let workspace = Workspace::new();
        let uri = "Mac.cls".to_string();
        workspace.open(
            uri.clone(),
            "Class Test.Mac {\nClassMethod Run() {\n#define Jump(%l) goto %l ##continue\n%l quit\n $$$Jump(Out)\n}\n}\n"
                .to_string(),
        );
        let found = workspace.references(uri, (4, 10).into(), true);
        let spans: Vec<_> = found.iter().map(|l| span(l.range)).collect();
        assert_eq!(spans, [((4, 9), (4, 12))]);
    }

    #[test]
    fn a_label_in_a_macros_text_has_no_definition() {
        let workspace = Workspace::new();
        let uri = "Mac.cls".to_string();
        workspace.open(
            uri.clone(),
            "Class Test.Mac {\nClassMethod Run() {\n#define Mark Done quit\n goto Done\n$$$Mark\n}\n}\n"
                .to_string(),
        );
        assert!(workspace.definition(uri, (3, 7).into()).is_none());
    }

    #[test]
    fn cross_routine_label_call_resolves_via_iris_when_not_in_the_workspace() {
        struct ExternalRoutineIris;
        impl crate::IrisContext for ExternalRoutineIris {
            fn get_cls(&self, _cls: &str) -> Result<Option<bindings::ClassInfo>, String> {
                Ok(None)
            }
            fn get_inc(&self, _name: &str) -> Result<Option<bindings::Source>, String> {
                Ok(None)
            }
            fn get_rtn(&self, name: &str) -> Result<Option<bindings::RoutineInfo>, String> {
                Ok(match name {
                    "External" => Some(crate::routine_info(
                        "ROUTINE External\n\n\tQuit\n\nFoo()\n\tQuit\n",
                        None,
                    )),
                    "Compiled" => Some(bindings::RoutineInfo::default()),
                    _ => None,
                })
            }
        }
        let workspace = Workspace::native(Some(Box::new(ExternalRoutineIris)), None);
        let uri = "Main.mac".to_string();
        // The hard error last, since it stops checking the rest of the body.
        workspace.open(
            uri.clone(),
            "ROUTINE Main\n\n\tDo Foo^Compiled(1)\n\tDo Foo^Typo()\n\tDo Foo^External(1)\n\tQuit\n"
                .to_string(),
        );
        let mut diagnostics: Vec<_> = workspace
            .diagnostics(uri)
            .into_iter()
            .map(|d| (d.severity, d.message))
            .collect();
        diagnostics.sort_by(|a, b| a.1.cmp(&b.1));
        use bindings::DiagnosticSeverity::*;
        assert_eq!(
            diagnostics,
            [
                (
                    Error,
                    "Cannot find routine 'Typo' in the workspace or on the IRIS instance".to_string()
                ),
                (
                    Information,
                    "The labels of routine 'Compiled' aren't known, so calls into it can't be checked precisely"
                        .to_string()
                ),
                (
                    Error,
                    "Too many arguments: the callee takes no arguments".to_string()
                ),
            ]
        );
    }

    #[test]
    fn a_class_declaration_is_read_whole() {
        let details: ClassDetails = "/// Doc\nClass T.K Extends (%Persistent, %XML.Adaptor) [ Abstract, ClassType = persistent, ClientName = TK, CompileAfter = (A.B, C.D), DdlAllowed, Deprecated, Final, Inheritance = right, Language = tsql, Not NoExtent, Owner = _SYSTEM, Not ProcedureBlock, PropertyClass = (P.Q, R.S), SqlTableName = T_K, System = 3, Bogus, ClassType = Persistent, Inheritance = middle, CompileAfter = , Finalfoo, Abstract = 0 ]\n{\n}\n"
            .parse()
            .unwrap();
        let k = &details.keywords;
        assert!(k.deprecated);
        assert_eq!(k.class_type, Some(Some(bindings::ClassType::Persistent)));
        assert_eq!(k.inheritance, Some(bindings::Inheritance::Right));
        assert_eq!(k.language, Some(bindings::Language::Tsql));
        assert_eq!(k.procedure_block, Some(false));
        assert_eq!(k.property_class, ["P.Q", "R.S"]);
        let issues: Vec<_> = details
            .keyword_issues
            .iter()
            .map(|issue| issue.it.entry.as_str())
            .collect();
        assert_eq!(
            issues,
            [
                "Bogus",
                "ClassType = Persistent",
                "Inheritance = middle",
                "CompileAfter = ",
                "Finalfoo",
                "Abstract = 0",
            ]
        );
    }

    #[test]
    fn an_index_declaration_is_read_whole() {
        let details: ClassDetails = "Class T.I Extends %Persistent\n{\nProperty Name As %String;\nProperty Age As %Integer;\nProperty Tags As list Of %String;\nIndex Full On (Name As Exact, Tags(ELEMENTS)) [ Data = (Name, Age), Condition = {Age > 5}, SqlName = FULL_IDX, Internal, Unique, Type = bitslice ];\nIndex Ext [ Extent ];\n}\n"
            .parse()
            .unwrap();
        let index = |name| details.member(details::MemberNs::Index, name).unwrap();
        let bindings::MemberKind::Index(full) =
            bindings::MemberInfo::of(index("Full"), &details).kind
        else {
            panic!()
        };
        let key = |property: &str, subscript, collation: Option<&str>| bindings::IndexKey {
            property: property.to_string(),
            subscript,
            collation: collation.map(str::to_string),
        };
        assert_eq!(
            full.on.as_deref(),
            Some(
                &[
                    key("Name", None, Some("Exact")),
                    key("Tags", Some(bindings::IndexSubscript::Elements), None),
                ][..]
            )
        );
        assert_eq!(full.data, ["Name", "Age"]);
        assert_eq!(full.condition.as_deref(), Some("Age > 5"));
        assert_eq!(full.sql_name.as_deref(), Some("FULL_IDX"));
        assert_eq!(full.type_, Some(bindings::IndexType::Bitslice));
        assert!(full.internal && full.unique && !full.primary_key && !full.id_key && !full.extent);
        let bindings::MemberKind::Index(ext) =
            bindings::MemberInfo::of(index("Ext"), &details).kind
        else {
            panic!()
        };
        assert!(ext.on.is_none() && ext.extent && ext.type_.is_none() && ext.data.is_empty());
    }

    #[test]
    fn an_undecidable_if_is_information_and_takes_its_first_branch() {
        let diagnostics = diagnostics_for(&[(
            "If.mac",
            "ROUTINE If\n#define MODE \"OUTPUT\"\nMain()\n\t#if $$$MODE=\"OUTPUT\" ; which\n\tSet x = 1\n\t#else\n\tQuit\n\t#endif\n\tWrite x\n\tQuit\n",
        )]);
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        assert_eq!(
            diagnostics[0].severity,
            bindings::DiagnosticSeverity::Information
        );
        assert_eq!(
            diagnostics[0].message,
            "Cannot decide `#if $$$MODE=\"OUTPUT\"` (`\"OUTPUT\"=\"OUTPUT\"`) at compile time, so its branch is assumed taken"
        );
        assert_eq!(diagnostics[0].range.start.line, 3, "{diagnostics:?}");
    }

    #[test]
    fn a_failed_iris_lookup_is_information_about_why() {
        struct DeadIris;
        impl crate::IrisContext for DeadIris {
            fn get_cls(&self, _cls: &str) -> Result<Option<bindings::ClassInfo>, String> {
                Err("connection refused".into())
            }
            fn get_inc(&self, _name: &str) -> Result<Option<bindings::Source>, String> {
                Err("connection refused".into())
            }
            fn get_rtn(&self, _name: &str) -> Result<Option<bindings::RoutineInfo>, String> {
                Err("connection refused".into())
            }
        }
        let workspace = Workspace::native(Some(Box::new(DeadIris)), None);
        let uri = "Main.mac".to_string();
        workspace.open(
            uri.clone(),
            "ROUTINE Main\n#include NoSuchInc\n\tDo Foo^External(1)\n\tWrite ##class(Some.Class).Foo()\n\tQuit\n"
                .to_string(),
        );
        let mut diagnostics: Vec<_> = workspace
            .diagnostics(uri)
            .into_iter()
            .map(|d| (d.severity, d.code, d.message))
            .collect();
        diagnostics.sort_by(|a, b| a.2.cmp(&b.2));
        let expected = |what: &str| {
            (
                bindings::DiagnosticSeverity::Information,
                "A4471".to_string(),
                format!(
                    "Cannot look up {what} on the IRIS instance (connection refused), so it is taken on trust"
                ),
            )
        };
        assert_eq!(
            diagnostics,
            [
                expected("class 'Some.Class'"),
                expected("include file 'NoSuchInc'"),
                expected("routine 'External'"),
            ]
        );
    }

    #[test]
    fn definition_resolves_cross_routine_label_call() {
        let workspace = Workspace::new();
        let callee_uri = "Callee.mac".to_string();
        workspace.open(
            callee_uri.clone(),
            "ROUTINE Callee\n\n\tQuit\n\nFoo()\n\tQuit\n".to_string(),
        );
        let uri = "Main.mac".to_string();
        workspace.open(
            uri.clone(),
            "ROUTINE Main\n\n\tDo Foo^Callee()\n\tQuit\n".to_string(),
        );

        let link = workspace
            .definition(uri, (2, 5).into())
            .expect("expected a definition at that position");
        assert_eq!(link.target_uri, callee_uri);
        assert_eq!(span(link.target_selection_range), ((4, 0), (4, 3)));
        assert_eq!(span(link.target_range), ((4, 0), (5, 5)));
    }

    #[test]
    fn definition_resolves_cross_routine_label_after_include() {
        let workspace = Workspace::new();
        workspace.open(
            "Shared.inc".to_string(),
            "ROUTINE Shared [Type=INC]\n// one\n// two\n// three\n".to_string(),
        );
        let callee_uri = "Callee.mac".to_string();
        workspace.open(
            callee_uri.clone(),
            "ROUTINE Callee\n\n#include Shared\n\tQuit\n\nFoo(p)\n\tQuit\n".to_string(),
        );
        let uri = "Main.mac".to_string();
        workspace.open(
            uri.clone(),
            "ROUTINE Main\n\n\tDo Foo^Callee()\n\tQuit\n".to_string(),
        );

        let link = workspace
            .definition(uri.clone(), (2, 5).into())
            .expect("expected a definition at that position");
        assert_eq!(link.target_uri, callee_uri);
        // In the callee's own lines, not its expansion's, which the include lengthens.
        assert_eq!(span(link.target_selection_range), ((5, 0), (5, 3)));
        assert_eq!(span(link.target_range), ((5, 0), (6, 5)));
        let related = &workspace.diagnostics(uri)[0].related_information;
        assert_eq!(span(related[0].location.range), ((5, 4), (5, 5)));
    }

    #[test]
    fn definition_resolves_goto_target() {
        let workspace = Workspace::new();
        let uri = "Test.mac".to_string();
        // No `Quit` before the `Goto` — a bare fallthrough would be flagged, and `where` would
        // be flagged as unread unless `Goto` (like `Do`) is treated as sharing scope with its
        // target rather than as this flow just ending on its own.
        workspace.open(
            uri.clone(),
            "ROUTINE Test\n\n\tQuit\n\ntables\t;\n\tn where s where=1\n\tg tref\n\ntref\t;\n\tQuit\n"
                .to_string(),
        );

        assert_clean(&workspace, &uri);

        let link = workspace
            .definition(uri, (6, 3).into())
            .expect("expected a definition at that position");
        assert_eq!(span(link.target_selection_range), ((8, 0), (8, 4)));
        assert_eq!(span(link.target_range), ((8, 0), (9, 5)));
    }

    #[test]
    fn definition_resolves_label_after_include() {
        let workspace = Workspace::new();
        let inc_uri = "Shared.inc".to_string();
        let mac_uri = "Test.mac".to_string();
        workspace.open(
            inc_uri,
            "ROUTINE Shared [Type=INC]\n// one\n// two\n// three\n".to_string(),
        );
        workspace.open(
            mac_uri.clone(),
            "ROUTINE Test\n\n#include Shared\n\tQuit\n\nMain()\n do Sub(),Sub^Test()\n\tQuit\n\nSub()\n\tQuit\n"
                .to_string(),
        );

        assert_clean(&workspace, &mac_uri);

        let link = workspace
            .definition(mac_uri.clone(), (6, 5).into())
            .expect("expected a definition at that position");
        assert_eq!(link.target_uri, mac_uri);
        // In the routine's own lines, not the expansion's, which the include lengthens.
        assert_eq!(span(link.target_selection_range), ((9, 0), (9, 3)));
        assert_eq!(span(link.target_range), ((9, 0), (10, 5)));
        let qualified = workspace.definition(mac_uri, (6, 11).into());
        assert_eq!(qualified.as_ref().map(target), Some(target(&link)));
    }

    #[test]
    fn references_finds_all_call_sites_from_either_end() {
        let workspace = Workspace::new();
        let base_uri = "Base.cls".to_string();
        let sub_uri = "Sub.cls".to_string();
        workspace.open(
            base_uri.clone(),
            "Class Test.Base {\nClassMethod Foo() {\n}\n}\n".to_string(),
        );
        workspace.open(
            sub_uri.clone(),
            "Class Test.Sub {\nClassMethod Bar() {\n do ##class(Test.Base).Foo()\n do ##class(Test.Base).Foo()\n}\n}\n"
                .to_string(),
        );

        let call_site = (2, 24).into();
        let definition = target(
            &workspace
                .definition(sub_uri.clone(), call_site)
                .expect("expected a definition at that position"),
        );

        let from_call_site = workspace.references(sub_uri.clone(), call_site, true);
        assert_eq!(from_call_site.len(), 3, "{from_call_site:?}");
        assert!(from_call_site.contains(&definition));
        assert_eq!(
            from_call_site
                .iter()
                .filter(|location| location.uri == sub_uri)
                .count(),
            2
        );

        // Invoking from the declaration site itself finds the exact same set.
        let from_declaration =
            workspace.references(definition.uri.clone(), definition.range.start, true);
        let mut a = from_call_site;
        let mut b = from_declaration;
        a.sort_by_key(|l| (l.uri.clone(), l.range.start.line, l.range.start.character));
        b.sort_by_key(|l| (l.uri.clone(), l.range.start.line, l.range.start.character));
        assert_eq!(a, b);

        // Excluding the declaration drops exactly the one entry for it.
        let without_declaration = workspace.references(sub_uri, call_site, false);
        assert_eq!(without_declaration.len(), 2, "{without_declaration:?}");
        assert!(!without_declaration.contains(&definition));
    }

    #[test]
    fn references_include_extends_and_declared_types() {
        let workspace = Workspace::new();
        let (base_uri, sub_uri) = ("Base.cls".to_string(), "Sub.cls".to_string());
        workspace.open(base_uri.clone(), "Class Test.Base {\n}\n".to_string());
        workspace.open(
            sub_uri.clone(),
            "Class Test.Sub Extends Test.Base {\nProperty P As Test.Base;\nProperty L As list Of Test.Base;\nMethod M(a As Test.Base) As Test.Base {\n}\n}\n"
                .to_string(),
        );
        let at = |line, character| bindings::Position { line, character };
        let spans = |locations: &[bindings::Location]| {
            let mut spans: Vec<_> = locations
                .iter()
                .map(|l| {
                    (
                        l.range.start.line,
                        l.range.start.character,
                        l.range.end.character,
                    )
                })
                .collect();
            spans.sort();
            spans
        };
        let from_header = workspace.references(base_uri.clone(), at(0, 8), false);
        assert!(
            from_header.iter().all(|l| l.uri == sub_uri),
            "{from_header:?}"
        );
        assert_eq!(
            spans(&from_header),
            [
                (0, 23, 32),
                (1, 14, 23),
                (2, 22, 31),
                (3, 14, 23),
                (3, 28, 37)
            ]
        );
        let from_extends = workspace.references(sub_uri.clone(), at(0, 25), false);
        assert_eq!(spans(&from_extends), spans(&from_header));
        let definition = target(
            &workspace
                .definition(sub_uri.clone(), at(0, 25))
                .expect("the Extends clause names the class"),
        );
        assert_eq!(definition.uri, base_uri);
        let with_declaration = workspace.references(sub_uri, at(0, 25), true);
        assert!(with_declaration.contains(&definition));
    }

    #[test]
    fn definition_resolves_self_member_reference() {
        let workspace = Workspace::new();
        let uri = "Sub.cls".to_string();
        workspace.open(
            uri.clone(),
            "Class Test.Sub {\nClassMethod Bar() {\n do ..Baz()\n}\nClassMethod Baz() {\n quit\n}\n}\n"
                .to_string(),
        );

        let link = workspace
            .definition(uri, (2, 7).into())
            .expect("expected a definition at that position");
        assert_eq!(link.target_selection_range.start.line, 4);
        assert_eq!(span(link.target_range), ((4, 0), (6, 1)));
    }

    // Every class gets one method: `%SQLGatewayConnection`'s `nextResultSet`, returning `t`.
    fn gateway_iris(t: &str) -> Workspace {
        mock_iris(
            None,
            Some(bindings::MemberInfo {
                doc: String::new(),
                name: "nextResultSet".to_string(),
                aliases: vec![],
                deprecated: false,
                final_: false,
                kind: bindings::MemberKind::Method(bindings::Signature {
                    normal: vec![],
                    variadic: None,
                    t: Some(t.to_string()),
                    procedure_block: None,
                    sql: None,
                }),
                uri: None,
                origin: Some("%Library.SQLGatewayConnection".to_string()),
            }),
        )
    }

    // Without an IRIS connection, members of system classes only get "cannot confirm" hints.
    fn errors_in(workspace: &Workspace, uri: &str, text: &str) -> Vec<bindings::Diagnostic> {
        workspace.open(uri.to_string(), text.to_string());
        let mut diagnostics = workspace.diagnostics(uri.to_string());
        diagnostics.retain(|d| d.severity != bindings::DiagnosticSeverity::Hint);
        diagnostics
    }

    // A declaration may type a method's result as `This`: the receiver's class.
    #[test]
    fn a_declared_this_is_the_receiver() {
        let workspace = gateway_iris("This");
        let diagnostics = errors_in(
            &workspace,
            "T.cls",
            "Class Test.T Extends %RegisteredObject {\nMethod M(c As %SQLGatewayConnection) As %String {\n Quit c.nextResultSet().Next()\n}\n}\n",
        );
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        assert!(
            diagnostics[0]
                .message
                .contains("Cannot find member 'Next' in %SQLGatewayConnection"),
            "{diagnostics:?}"
        );
    }

    // A declaration's `= …` makes the argument optional without saying what it is when left out.
    // The mask also corrects the `%OnNew` that `%New` takes its arguments from.
    // Without its own `%OnNew`, `%New` takes its own arguments: an optional `initvalue`.
    #[test]
    fn an_unmasked_object_handle_stays_one() {
        let workspace = gateway_iris("%Library.ObjectHandle");
        let diagnostics = errors_in(
            &workspace,
            "T.cls",
            "Class Test.T Extends %RegisteredObject {\nMethod M(c As %SQLGatewayConnection) As %String {\n Set rs = c.nextResultSet()\n Quit rs.Next()\n}\n}\n",
        );
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        assert!(
            diagnostics[0]
                .message
                .contains("Cannot find member 'Next' in %ObjectHandle"),
            "{diagnostics:?}"
        );
    }

    fn style_messages(workspace: &Workspace, uri: &str) -> Vec<String> {
        let mut messages: Vec<_> = workspace
            .diagnostics(uri.to_string())
            .into_iter()
            .map(|d| {
                format!(
                    "{}:{} {}",
                    d.range.start.line, d.range.start.character, d.message
                )
            })
            .collect();
        messages.sort();
        messages
    }

    #[test]
    fn set_style_rechecks_every_document_against_the_new_style() {
        let style = style::parse(r#"{"command": {"form": "long", "case": "pascal"}}"#).unwrap();
        let workspace = Workspace::new();
        let uri = "Style.mac".to_string();
        workspace.open(
            uri.clone(),
            "ROUTINE Style\nf(x)\n s y=x\n Quit y\n".to_string(),
        );
        assert!(style_messages(&workspace, &uri).is_empty());
        assert_eq!(
            workspace.set_style(Some(style), None),
            Ok(vec![uri.clone()])
        );
        assert_eq!(
            style_messages(&workspace, &uri),
            ["2:1 Command keyword `s` should be written `Set`"]
        );
        assert_eq!(workspace.set_style(None, None), Ok(vec![uri.clone()]));
        assert!(style_messages(&workspace, &uri).is_empty());
    }

    #[test]
    fn setting_the_style_or_filter_in_force_stales_nothing() {
        let style = || style::parse(r#"{"command": {"form": "long"}}"#).unwrap();
        let workspace = Workspace::new();
        let uri = "Same.mac".to_string();
        workspace.open(
            uri.clone(),
            "ROUTINE Same\nf(x)\n s y=x\n Quit y\n".to_string(),
        );
        let tab = || Some("\t".to_string());
        assert_eq!(workspace.set_style(None, tab()), Ok(vec![]));
        assert_eq!(
            workspace.set_style(Some(style()), tab()),
            Ok(vec![uri.clone()])
        );
        workspace.diagnostics(uri.clone());
        assert_eq!(workspace.set_style(Some(style()), tab()), Ok(vec![]));
        assert_eq!(workspace.process_docs(0).processed, 1);
        assert_eq!(
            workspace.set_style(Some(style()), None),
            Ok(vec![uri.clone()])
        );

        let filter = || vec!["off:hint".to_string(), "error:A6781".to_string()];
        assert_eq!(workspace.set_diagnostics(vec![]), Ok(vec![]));
        assert_eq!(workspace.set_diagnostics(filter()), Ok(vec![uri.clone()]));
        assert_eq!(workspace.set_diagnostics(filter()), Ok(vec![]));
        assert_eq!(workspace.set_diagnostics(vec![]), Ok(vec![uri]));
    }

    fn styled(json: &str) -> Workspace {
        Workspace::native(None, Some(style::parse(json).unwrap()))
    }

    // The actions over `range` that fix a style finding.
    fn style_fixes(
        workspace: &Workspace,
        uri: &str,
        range: bindings::Range,
    ) -> Vec<bindings::CodeAction> {
        let mut actions = workspace.code_actions(uri.to_string(), range);
        actions.retain(|action| !action.title.starts_with("Turn off"));
        actions
    }

    #[test]
    fn set_style_refuses_a_style_it_cannot_apply_and_the_one_in_force_stays() {
        let workspace =
            styled(r#"{"version": "0.1.0", "command": {"form": "long", "case": "pascal"}}"#);
        let uri = "Style.mac".to_string();
        workspace.open(
            uri.clone(),
            "ROUTINE Style\nf(x)\n s y=x\n Quit y\n".to_string(),
        );
        let mut style = style::parse(r#"{"command": {"form": "short"}}"#).unwrap();
        style.version = Some("0.3.0".to_string());
        assert_eq!(
            workspace.set_style(Some(style.clone()), None).unwrap_err(),
            r#"this style is format "0.3.0"; this ascot reads "0.1.0""#
        );
        style.version = None;
        style.indent = Some(bindings::Indentation {
            unit: String::new(),
        });
        assert_eq!(
            workspace.set_style(Some(style), None).unwrap_err(),
            "`indent.unit` must be spaces or a tab"
        );
        // Checked only now: a check made before the refusals would be answered from the cache.
        assert_eq!(
            style_messages(&workspace, &uri),
            ["2:1 Command keyword `s` should be written `Set`"]
        );
    }

    #[test]
    fn command_keywords_follow_the_configured_style() {
        let workspace = styled(r#"{"command": {"form": "long", "case": "pascal"}}"#);
        let uri = "Style.mac".to_string();
        workspace.open(
            uri.clone(),
            "ROUTINE Style\nf(x)\n s y=x\n SET z=y\n Set x=z\n if x { w 1 } elseif y { W 2 } else { write 3 }\n try { do { s a=1 } WHILE x } catch e { w e }\n h\n".to_string(),
        );
        assert_eq!(
            style_messages(&workspace, &uri),
            [
                "2:1 Command keyword `s` should be written `Set`",
                "3:1 Command keyword `SET` should be written `Set`",
                "5:1 Command keyword `if` should be written `If`",
                "5:14 Command keyword `elseif` should be written `ElseIf`",
                "5:25 Command keyword `W` should be written `Write`",
                "5:31 Command keyword `else` should be written `Else`",
                "5:38 Command keyword `write` should be written `Write`",
                "5:8 Command keyword `w` should be written `Write`",
                "6:1 Command keyword `try` should be written `Try`",
                "6:12 Command keyword `s` should be written `Set`",
                "6:20 Command keyword `WHILE` should be written `While`",
                "6:30 Command keyword `catch` should be written `Catch`",
                "6:40 Command keyword `w` should be written `Write`",
                "6:7 Command keyword `do` should be written `Do`",
                "7:1 Command keyword `h` should be written `Halt`",
            ]
        );
    }

    #[test]
    fn a_style_finding_in_a_method_body_is_a_quick_fix() {
        let workspace = styled(r#"{"command": {"case": "pascal"}}"#);
        let uri = "Fix.cls".to_string();
        let text = "Class Test.Fix {\nClassMethod Foo() {\n set x = 1\n}\n}\n";
        workspace.open(uri.clone(), text.to_string());
        let at = |line, character| bindings::Range::point((line, character).into());
        let actions = style_fixes(&workspace, &uri, at(2, 2));
        assert_eq!(actions.len(), 1, "{actions:?}");
        let action = &actions[0];
        assert_eq!(action.kind.as_deref(), Some("quickfix"));
        assert_eq!(action.diagnostics.len(), 1);
        assert_eq!(action.diagnostics[0].code, "S2839");
        assert_eq!(action.title, action.diagnostics[0].message);
        let changes = &action.edit.as_ref().unwrap().changes;
        assert_eq!(changes.len(), 1);
        let (edited, edits) = &changes[0];
        assert_eq!((edited.as_str(), edits.len()), (uri.as_str(), 1));
        let olc = OLC::new(text);
        let (start, end) = (
            olc.offset(edits[0].range.start),
            olc.offset(edits[0].range.end),
        );
        assert_eq!(
            (&text[start..end], edits[0].new_text.as_str()),
            ("set", "Set")
        );
        assert_eq!(workspace.format(uri.clone()).as_ref(), Some(edits));
        assert!(workspace.code_actions(uri, at(1, 0)).is_empty());
    }

    #[test]
    fn a_fix_adds_a_line_only_with_the_styles_indentation() {
        let workspace = styled(r#"{"openBrace": {"newlineAfter": true}}"#);
        let uri = "Fix.cls".to_string();
        let text = "Class Test.Fix {\nClassMethod Foo(x)\n{\n    If x { Set y = 1 }\n}\n}\n";
        workspace.open(uri.clone(), text.to_string());
        let at = bindings::Range::point((3, 11).into());
        let found = workspace.diagnostics(uri.clone());
        assert!(found.iter().any(|d| d.code == "S4933"), "{found:?}");
        assert!(style_fixes(&workspace, &uri, at).is_empty());
        assert_eq!(workspace.format(uri.clone()), Some(vec![]));
        // Without a style there is nothing to format to; with one, what can't be formatted has no edits.
        assert_eq!(Workspace::new().format(uri.clone()), None);
        assert_eq!(workspace.format("NotOpen.cls".to_string()), Some(vec![]));
        workspace.open(
            "Broken.cls".to_string(),
            "Class Test.Broken {\nMethod\n".to_string(),
        );
        assert_eq!(workspace.format("Broken.cls".to_string()), Some(vec![]));
        assert!(!workspace.parses("Broken.cls") && workspace.parses(&uri));
        let style = r#"{"openBrace": {"newlineAfter": true}, "indent": {"unit": "    "}}"#;
        let style = style::parse(style).unwrap();
        workspace.set_style(Some(style), None).unwrap();
        let actions = style_fixes(&workspace, &uri, at);
        assert_eq!(actions.len(), 1, "{actions:?}");
        assert_eq!(actions[0].diagnostics[0].code, "S4933");
        let edits = &actions[0].edit.as_ref().unwrap().changes[0].1;
        assert_eq!(edits[0].new_text, "\n        ");
        assert_eq!(workspace.format(uri).as_ref(), Some(edits));
    }

    #[test]
    fn a_quick_fix_holds_every_edit_of_its_fix() {
        let workspace = styled(r#"{"command": {"allowPostconditionOnArgument": false}}"#);
        let uri = "Fix.mac".to_string();
        let text = "ROUTINE Fix\nRun(x)\n do Step:x\n quit\nStep quit\n";
        workspace.open(uri.clone(), text.to_string());
        let actions = style_fixes(&workspace, &uri, bindings::Range::point((2, 9).into()));
        assert_eq!(actions.len(), 1, "{actions:?}");
        let edits = &actions[0].edit.as_ref().unwrap().changes[0].1;
        assert_eq!(edits.len(), 2, "{edits:?}");
        let fixed = text.replace("do Step:x", "do:x Step");
        assert_eq!(format::apply(text, edits), fixed);
        assert_eq!(workspace.format(uri).as_ref(), Some(edits));
    }

    #[test]
    fn near_the_length_limit_formatting_counts_what_a_lines_edits_remove_and_a_quick_fix_does_not()
    {
        let workspace = styled(r#"{"spaceAfterComma": true, "indent": {"unit": "    "}}"#);
        let uri = "Long.cls".to_string();
        let line = |indent: &str, blank: &str, fill| {
            format!(
                "{indent}set x=$piece(\"{}\",{blank}\",\",{blank}1)",
                "a".repeat(fill)
            )
        };
        let fill = format::CLASS_LINE - 1 - line("       ", "", 0).len();
        let (written, left) = (line("       ", "", fill), line("    ", " ", fill));
        let text = |line: &str| {
            format!("Class Test.Long {{\nClassMethod Foo()\n{{\n{line}\n    quit x\n}}\n}}\n")
        };
        workspace.open(uri.clone(), text(&written));
        let whole = bindings::Range {
            start: (3, 0).into(),
            end: (4, 0).into(),
        };
        let offered = style_fixes(&workspace, &uri, whole);
        let offered: Vec<_> = (offered.iter().map(|action| &*action.diagnostics[0].code)).collect();
        assert_eq!(offered, ["S6829"]);
        let formatted = format::apply(&text(&written), &workspace.format(uri.clone()).unwrap());
        assert_eq!(left.len(), format::CLASS_LINE - 2);
        assert!(formatted == text(&left));
        workspace.open(uri.clone(), formatted);
        assert_eq!(workspace.format(uri), Some(vec![]));
    }

    #[test]
    fn outside_a_procedure_block_a_keyword_has_a_quick_fix_and_a_brace_has_none() {
        let workspace =
            styled(r#"{"command": {"case": "pascal"}, "openBrace": {"newlineBefore": false}}"#);
        let uri = "Plain.mac".to_string();
        workspace.open(
            uri.clone(),
            "ROUTINE Plain\nf\n set x = 1\n If x\n {\n }\n Quit\n".to_string(),
        );
        let diagnostics = workspace.diagnostics(uri.clone());
        let fixes = |code: &str| {
            let found = diagnostics.iter().find(|d| d.code == code);
            let found = found.unwrap_or_else(|| panic!("{diagnostics:?}"));
            style_fixes(&workspace, &uri, found.range).len()
        };
        assert_eq!((fixes("S2839"), fixes("S8215")), (1, 0));
    }

    #[test]
    fn a_for_doc_line_governs_its_whole_document() {
        let workspace = styled(r#"{"command": {"case": "pascal"}}"#);
        let codes = |name: &str, body: &str| -> String {
            let text = format!("Class Test.{name}\n{{\nClassMethod Foo(x)\n{{\n{body}}}\n}}\n");
            workspace.open(format!("{name}.cls"), text);
            let found = workspace.diagnostics(format!("{name}.cls"));
            let places = found
                .iter()
                .map(|d| format!("{}@{} ", d.code, d.range.start.line));
            let whole = bindings::Range {
                start: (0, 0).into(),
                end: (99, 0).into(),
            };
            let fixes = style_fixes(&workspace, &format!("{name}.cls"), whole).len();
            places.chain([format!("{fixes} fixed")]).collect()
        };
        let plain = "    set y = x\n    write y\n";
        assert_eq!(codes("Plain", plain), "S2839@4 S2839@5 2 fixed");
        // Lines above the directive included, and a line's own directive after the document's.
        let off = "    set y = x\n    // @ascot for doc: off:S2839\n    write y\n";
        assert_eq!(codes("Off", off), "0 fixed");
        let on = "    ; @ascot  for  doc: off:all\n    // @ascot: on:S2839\n    set y = x\n    write y\n";
        assert_eq!(codes("On", on), "S2839@6 1 fixed");
        let two = "    /* @ascot for doc: off:S2839 */\n    set y = x\n    #; @ascot for doc: error:S2839\n    write y\n";
        assert_eq!(codes("Two", two), "S2839@5 S2839@7 2 fixed");
        // Another scope, or a comment beside code, states nothing; `for doc` governs no next line.
        let block = "    // @ascot for block: off:S2839\n    set y = x // @ascot for doc: off:S2839\n    write y\n";
        assert_eq!(codes("Block", block), "S2839@5 S2839@6 2 fixed");
        // As in `@ascot : …`, no blank stands before the colon.
        let blank = "    // @ascot for doc : off:all\n    set y = x\n    write y\n";
        assert_eq!(codes("Blank", blank), "S2839@5 S2839@6 2 fixed");
        // The workspace's values come first.
        workspace.set_diagnostics(vec!["off:S2839".into()]).unwrap();
        let back = "    // @ascot for doc: on:S2839\n    set y = x\n    write y\n";
        assert_eq!(codes("Back", back), "S2839@5 S2839@6 2 fixed");
        assert_eq!(codes("Plain", plain), "0 fixed");
    }

    #[test]
    fn a_description_line_states_for_its_document() {
        let workspace = styled(r#"{"command": {"case": "pascal"}}"#);
        let count = |name: &str, head: &str, about: &str| -> usize {
            let body = "{\n    set y = x\n    write y\n}";
            let text =
                format!("{head}Class Test.{name}\n{{\n{about}ClassMethod Foo(x)\n{body}\n}}\n");
            workspace.open(format!("{name}.cls"), text);
            workspace.diagnostics(format!("{name}.cls")).len()
        };
        assert_eq!(count("Plain", "", ""), 2);
        assert_eq!(count("Head", "/// @ascot for doc: off:S2839\n", ""), 0);
        assert_eq!(count("Member", "", "/// @ascot for doc: off:S2839\n"), 0);
        assert_eq!(count("Prose", "/// See @ascot for doc: off:S2839\n", ""), 2);
    }

    #[test]
    fn a_fix_is_offered_and_made_where_its_finding_is_reported() {
        let workspace = styled(
            r#"{"command": {"case": "pascal"}, "openBrace": {"newlineBefore": false}, "indent": {"unit": "    "}}"#,
        );
        let uri = "Brace.cls".to_string();
        let text = "Class Test.Brace {\nClassMethod Foo(x)\n{\n    // @ascot: off:S2839\n    set y = x\n    If y\n      {\n    }\n}\n}\n";
        workspace.open(uri.clone(), text.to_string());
        let whole = bindings::Range {
            start: (0, 0).into(),
            end: (9, 0).into(),
        };
        // The `{` has two fixes over one text, and the `set` under the `@ascot:` line none.
        let fixes = |workspace: &Workspace| -> String {
            let actions = style_fixes(workspace, &uri, whole);
            let offered = actions.iter().map(|action| &*action.diagnostics[0].code);
            let made = workspace.format(uri.clone()).unwrap();
            let made = made.iter().map(|edit| format!("{:?}", edit.new_text));
            offered
                .chain([";"])
                .map(str::to_string)
                .chain(made)
                .collect()
        };
        assert_eq!(fixes(&workspace), "S8215S6829;\" \"");
        let off = vec!["off:S8215".to_string()];
        workspace.set_diagnostics(off).unwrap();
        assert_eq!(fixes(&workspace), "S6829;\"    \"");
    }

    // The line each "Turn off" action over `range` adds, after the number of the line it goes
    // above; adding it must drop the diagnostics the action names and no other.
    fn turn_offs(workspace: &Workspace, uri: &str, range: bindings::Range) -> Vec<String> {
        let text = workspace.borrow().doc_text(uri).unwrap();
        let shown = |above: Option<u32>| -> Vec<_> {
            let line = |d: &Diagnostic| d.range.start.line;
            let moved = |d: &Diagnostic| line(d) + u32::from(above.is_some_and(|l| l <= line(d)));
            let found = workspace.diagnostics(uri.to_string());
            found.iter().map(|d| (moved(d), d.code.clone())).collect()
        };
        let actions = workspace.code_actions(uri.to_string(), range);
        let mut lines = vec![];
        for action in actions.iter().filter(|a| a.title.starts_with("Turn off")) {
            let code = &action.diagnostics[0].code;
            assert_eq!(action.title, format!("Turn off {code} for this line"));
            assert_eq!(action.kind.as_deref(), Some("quickfix"));
            let edits = &action.edit.as_ref().unwrap().changes[0].1;
            let above = edits[0].range.start.line;
            lines.push(format!("{above}:{}", edits[0].new_text));
            let named = action
                .diagnostics
                .iter()
                .map(|d| (d.range.start.line + 1, d.code.clone()));
            let mut kept = shown(Some(above));
            kept.retain(|d| !named.clone().any(|n| n == *d));
            workspace.open(uri.to_string(), format::apply(&text, edits));
            assert_eq!(shown(None), kept, "{}", action.title);
            workspace.open(uri.to_string(), text.clone());
        }
        lines.sort();
        lines
    }

    #[test]
    fn a_diagnostic_on_a_statement_has_a_quick_fix_that_turns_it_off() {
        let workspace = Workspace::native(None, None);
        let uri = "Off.cls";
        let text = "Class Test.Off\n{\nProperty P As Test.Missing;\nClassMethod Foo(a) As Test.Gone\n{\n    Set b = undefined\n    If undefined {\n        Set c = ##class(Test.Missing).%New(\n            undefined)\n    }\n    // @ascot: off:A3139\n    Quit undefined\n}\n}\n";
        workspace.open(uri.to_string(), text.to_string());
        let lines = |from: (usize, usize), to: (usize, usize)| {
            let (start, end) = (from.into(), to.into());
            turn_offs(&workspace, uri, bindings::Range { start, end })
        };
        // `///` above a member or a signature, `#;` in a body; the command over two lines has two
        // codes on its first line and one on its second.
        assert_eq!(
            lines((0, 0), (13, 0)),
            [
                "11:    #; @ascot: off:A7095\n",
                "2:/// @ascot: off:A8061\n",
                "3:/// @ascot: off:A5718\n",
                "3:/// @ascot: off:A8061\n",
                "5:    #; @ascot: off:A5718\n",
                "5:    #; @ascot: off:A7095\n",
                "6:    #; @ascot: off:A7095\n",
                "7:        #; @ascot: off:A5718\n",
                "7:        #; @ascot: off:A7095\n",
                "7:        #; @ascot: off:A8061\n",
            ]
        );
        assert_eq!(
            lines((8, 13), (8, 13)),
            ["7:        #; @ascot: off:A7095\n"]
        );
        assert_eq!(lines((2, 15), (2, 15)), ["2:/// @ascot: off:A8061\n"]);
    }

    #[test]
    fn a_style_finding_and_a_diagnostic_on_a_labels_line_can_be_turned_off() {
        let workspace = styled(r#"{"command": {"case": "upper"}}"#);
        let uri = "Off.mac";
        let text = "ROUTINE Off\r\nOff ;\r\n Set x = undefined\r\n Do\r\n . SET y = 1\r\n QUIT\r\nlab Set z = 1\r\n QUIT\r\n";
        workspace.open(uri.to_string(), text.to_string());
        let (start, end) = ((0, 0).into(), (8, 0).into());
        assert_eq!(
            turn_offs(&workspace, uri, bindings::Range { start, end }),
            [
                "2: #; @ascot: off:S2839\r\n",
                "3: #; @ascot: off:A4043\r\n",
                "3: #; @ascot: off:S2839\r\n",
                "6:#; @ascot: off:S2839\r\n",
            ]
        );
    }

    #[test]
    fn a_turn_off_is_the_comment_iris_takes_at_its_place_or_none() {
        let workspace = styled(r#"{"indent": {"unit": "    "}}"#);
        let uri = "Off.cls";
        let text = "Class Test.Off Extends Test.Missing\n{\nClassMethod Foo(a)\n{\n    If a {\n        Quit\n  }\n    Quit\n}\nClassMethod Bar() [ Language = python ]\n{\n  return 1\n}\nClassMethod Baz() [ CodeMode = expression ]\n{\n  undefined\n}\n}\n";
        workspace.open(uri.to_string(), text.to_string());
        let found = workspace.diagnostics(uri.to_string());
        let lines: Vec<_> = found.iter().map(|d| d.range.start.line).collect();
        assert_eq!(lines, [0, 15, 6, 14], "{found:?}");
        let (start, end) = ((0, 0).into(), (18, 0).into());
        // None in a body that is one expression: IRIS takes no comment there.
        assert_eq!(
            turn_offs(&workspace, uri, bindings::Range { start, end }),
            ["0:/// @ascot: off:A8061\n", "6:  #; @ascot: off:S6829\n"]
        );
        let uri = "Off.inc";
        let text = "ROUTINE Off [Type=INC]\n#define Off undefined\n";
        workspace.open(uri.to_string(), text.to_string());
        assert!(workspace.diagnostics(uri.to_string()).is_empty());
        let actions = workspace.code_actions(uri.to_string(), bindings::Range { start, end });
        assert!(actions.is_empty());
    }

    #[test]
    fn a_turn_off_at_a_definition_is_the_last_line_of_its_description() {
        let workspace = Workspace::native(None, None);
        let uri = "Off.cls";
        let text = "Include Missing\nImport Test\n\n/// Described.\nClass Test.Off Extends Test.Missing\n{\nParameter A As INTEGER = \"x\";\n/// Described.\nProperty B As Test.Missing;\nIndex C On Missing;\nQuery D() As Test.Missing\n{\n}\nXData F [ Bogus ]\n{\n}\nRelationship I As Test.Missing [ Cardinality = one, Inverse = Off ];\n/// Described.\nMethod J() As Test.Missing\n{\n    Quit \"\"\n}\n}\n";
        workspace.open(uri.to_string(), text.to_string());
        let (start, end) = ((0, 0).into(), (23, 0).into());
        let found = workspace.diagnostics(uri.to_string());
        assert!(found.iter().any(|d| d.range.start.line == 0), "{found:?}");
        // None on the `Include` line: IRIS moves a `///` line there down to the `Class` line.
        assert_eq!(
            turn_offs(&workspace, uri, bindings::Range { start, end }),
            [
                "10:/// @ascot: off:A8061\n",
                "13:/// @ascot: off:A9322\n",
                "16:/// @ascot: off:A8061\n",
                "18:/// @ascot: off:A8061\n",
                "4:/// @ascot: off:A8061\n",
                "6:/// @ascot: off:A5127\n",
                "8:/// @ascot: off:A8061\n",
                "9:/// @ascot: off:A9360\n",
            ]
        );
    }

    #[test]
    fn a_turn_off_goes_above_a_comment_that_begins_lines_before_its_command() {
        let workspace = Workspace::native(None, None);
        let uri = "Off.cls";
        let text = "Class Test.Off\n{\nClassMethod Foo()\n{\n\tWrite 1\n\t/* multi\n\tline */ Write u1 /* multi\n\tline */ Write u2\n}\n}\n";
        workspace.open(uri.to_string(), text.to_string());
        let at = bindings::Range::point((6, 15).into());
        assert_eq!(
            turn_offs(&workspace, uri, at),
            ["5:\t#; @ascot: off:A7095\n"]
        );
        // None for `u2`: a line above `Write u1` governs that command, not what follows the comment.
        let at = bindings::Range::point((7, 15).into());
        assert!(turn_offs(&workspace, uri, at).is_empty());
    }

    #[test]
    fn a_diagnostic_a_macro_wrote_is_turned_off_above_the_call() {
        let workspace = Workspace::native(None, None);
        let uri = "Off.mac";
        let text = "ROUTINE Off\n#define Tail } Catch ex { ##continue\n Do ##class(No.A).Run() ##continue\n }\nOff ;\n Try {\n  Set b = 1\n $$$Tail\n Do ##class(No.B).Run()\n Quit\n";
        workspace.open(uri.to_string(), text.to_string());
        let found = workspace.diagnostics(uri.to_string());
        let lines: Vec<_> = found.iter().map(|d| d.range.start.line).collect();
        assert!(lines.contains(&7) && lines.contains(&8), "{found:?}");
        let (start, end) = ((0, 0).into(), (10, 0).into());
        let offered = turn_offs(&workspace, uri, bindings::Range { start, end });
        assert_eq!(
            offered,
            ["7: #; @ascot: off:A8061\n", "8: #; @ascot: off:A8061\n"]
        );
    }

    #[test]
    fn a_body_that_begins_or_ends_with_included_text_has_its_turn_offs() {
        let workspace = Workspace::native(None, None);
        let inc = "ROUTINE Inc [Type=INC]\n#define One 1\n";
        workspace.open("Inc.inc".to_string(), inc.to_string());
        let uri = "Off.cls";
        let text = "Class Test.Off\n{\nClassMethod Foo()\n{\n#include Inc\n\tWrite u1\n}\nClassMethod Bar()\n{\n\tWrite u2\n#include Inc\n}\nClassMethod Gen() [ CodeMode = objectgenerator ]\n{\n#if u3\n#endif\n\tQuit 1\n}\n}\n";
        workspace.open(uri.to_string(), text.to_string());
        let (start, end) = ((0, 0).into(), (19, 0).into());
        assert_eq!(
            turn_offs(&workspace, uri, bindings::Range { start, end }),
            [
                "14:#; @ascot: off:A5540\n",
                "5:\t#; @ascot: off:A7095\n",
                "9:\t#; @ascot: off:A7095\n",
            ]
        );
    }

    #[test]
    fn a_brace_joins_a_line_ending_in_a_macro_call_unless_iris_computes_it() {
        let workspace = styled(r#"{"closeBrace": {"newlineBefore": false}}"#);
        let uri = "Macro.cls".to_string();
        // `Macro` has no definition: nothing is known from its block on.
        let text = "Class Test.Macro {\nClassMethod Foo(x)\n{\n#define Two 2\n#define Now ##expression($h)\n If x {\n  Set y = 1\n }\n If x {\n  Set y = $$$Two\n }\n If x {\n  Set y = $$$Now\n }\n If x {\n  $$$Macro(1)\n }\n If x {\n  Set y = 1\n }\n}\n}\n";
        workspace.open(uri.clone(), text.to_string());
        let diagnostics = workspace.diagnostics(uri.clone());
        let braces: Vec<_> = (diagnostics.iter())
            .filter(|d| d.code == "S3627")
            .map(|d| d.range.start.line)
            .collect();
        assert_eq!(braces, [7, 10], "{diagnostics:?}");
        let edits = workspace.format(uri).unwrap();
        let edits: Vec<_> = (edits.iter())
            .map(|edit| (span(edit.range), edit.new_text.as_str()))
            .collect();
        assert_eq!(edits, [(((6, 11), (7, 1)), " "), (((9, 16), (10, 1)), " ")]);
    }

    #[test]
    fn functions_follow_the_configured_style() {
        let workspace = styled(
            r#"{"function": {"form": "long", "case": "pascal"}, "functionListbuild": {"form": "short"}}"#,
        );
        let uri = "F.mac".to_string();
        workspace.open(
            uri.clone(),
            "ROUTINE F\nf(x)\n s y=$p(x,\",\")_$Length(x)\n if x { w $LISTBUILD(1),\"$e(x)\" }\n q\n".to_string(),
        );
        assert_eq!(
            style_messages(&workspace, &uri),
            [
                "2:6 Function `$p` should be written `$Piece`",
                "3:11 Function `$LISTBUILD` should be written `$LB`",
            ]
        );
    }

    #[test]
    fn set_targets_follow_the_configured_function_style() {
        let workspace = styled(r#"{"function": {"form": "long", "case": "pascal"}}"#);
        let uri = "S.mac".to_string();
        workspace.open(
            uri.clone(),
            "ROUTINE S\nf(x,y)\n s $p(x,\",\",2)=1\n set $E(x,1,2)=\"ab\",$li(y,1)=3\n s ($P(x,1),$extract(y))=0\n s $bit(x,1)=1,$ZTRAP=\"err\",$x=0\n s:x $WE(y,1)=$wextract(x)\n q\n".to_string(),
        );
        let found: Vec<_> = style_messages(&workspace, &uri)
            .into_iter()
            .filter(|m| m.contains("Function"))
            .collect();
        assert_eq!(
            found,
            [
                "2:4 Function `$p` should be written `$Piece`",
                "3:21 Function `$li` should be written `$List`",
                "3:6 Function `$E` should be written `$Extract`",
                "4:13 Function `$extract` should be written `$Extract`",
                "4:5 Function `$P` should be written `$Piece`",
                "5:4 Function `$bit` should be written `$Bit`",
                "6:15 Function `$wextract` should be written `$WExtract`",
                "6:6 Function `$WE` should be written `$WExtract`",
            ]
        );
    }

    #[test]
    fn expression_methods_follow_the_configured_function_style() {
        let workspace = styled(r#"{"function": {"case": "upper"}}"#);
        let uri = "T.cls".to_string();
        workspace.open(
            uri.clone(),
            "Class Test.T {\nClassMethod M(x) As %String [ CodeMode = expression ] {\n$Piece(x,\",\")\n}\n}\n".to_string(),
        );
        let mut messages = style_messages(&workspace, &uri);
        messages.retain(|m| !m.contains("Cannot find class"));
        assert_eq!(
            messages,
            ["2:1 Function `$Piece` should be written `$PIECE`"]
        );
    }

    // Every diagnostic carries its kind's code and a link to that kind's docs, including the ones
    // raised outside the checker proper, such as a declared type's missing class.
    #[test]
    fn diagnostics_carry_their_kinds_code_and_docs_link() {
        let diagnostics = class_diagnostics(
            "Property P As Other.Missing;\nClassMethod M() {\n Write $$$NoSuchMacro\n}\n",
        );
        let find = |text: &str| {
            diagnostics
                .iter()
                .find(|d| d.message.contains(text))
                .unwrap_or_else(|| panic!("{diagnostics:?}"))
        };
        let cases = [
            (
                find("NoSuchMacro"),
                check::TypeErrorKind::UndefinedMacro {
                    name: String::new(),
                    suggestions: check::Suggestions(vec![]),
                },
                "UndefinedMacro",
            ),
            (
                find("Cannot find class"),
                check::TypeErrorKind::CannotFindClass { cls: String::new() },
                "CannotFindClass",
            ),
        ];
        for (diagnostic, kind, _) in cases {
            assert_eq!(diagnostic.code, kind.code());
            assert_eq!(
                diagnostic.code_description,
                format!(
                    "https://intersystems-community.github.io/ascot/{}/{}",
                    env!("CARGO_PKG_VERSION"),
                    kind.code()
                )
            );
        }
    }

    fn class_diagnostics(body: &str) -> Vec<bindings::Diagnostic> {
        let text = format!("Class Test.F Extends %RegisteredObject {{\n{body}\n}}\n");
        diagnostics_for(&[("F.cls", &text)])
    }

    fn diagnostics_for(files: &[(&str, &str)]) -> Vec<bindings::Diagnostic> {
        let workspace = Workspace::new();
        for (uri, text) in files {
            workspace.open(uri.to_string(), text.to_string());
        }
        workspace.diagnostics(files[0].0.to_string())
    }

    // IRIS compiles methods in name order and keeps a body's `#define` for the ones after it:
    // B sees A's macro (with a warning), A doesn't see Z's.
    #[test]
    fn method_body_defines_reach_the_methods_compiled_after() {
        let mut diagnostics = class_diagnostics(
            "ClassMethod Z() As %String {\n #define LATE 1\n Quit $$$LATE\n}\nClassMethod A() As %String {\n #define REPORT(%x) Write %x\n $$$REPORT(1)\n Quit $$$LATE\n}\nClassMethod B() As %String {\n $$$REPORT(2)\n Quit \"\"\n}\n",
        );
        diagnostics.retain(|d| {
            d.message
                != "Cannot find class '%Library.String' in the workspace or on the IRIS instance"
        });
        // Two about the macros, and the superclass no environment can confirm.
        assert_eq!(diagnostics.len(), 3, "{diagnostics:?}");
        let undefined = diagnostics
            .iter()
            .find(|d| d.message.contains("'LATE' is undefined"));
        assert_eq!(
            undefined.map(|d| d.range.start.line),
            Some(8),
            "{diagnostics:?}"
        );
        let leaked = diagnostics
            .iter()
            .find(|d| {
                d.message
                    .contains("'REPORT' is defined in the body of method 'A'")
            })
            .expect("warning");
        assert_eq!(leaked.severity, bindings::DiagnosticSeverity::Warning);
        assert_eq!(leaked.range.start.line, 11, "{diagnostics:?}");
    }

    #[test]
    fn many_refinements_in_one_method_do_not_overflow_the_type_variable_counter() {
        let body: String = (0..300)
            .map(|i| format!("\tIf $D(x{i}) {{ Write {i} }}\n"))
            .collect();
        let diagnostics =
            diagnostics_for(&[("Many.mac", &format!("ROUTINE Many\n{body}\tQuit\n"))]);
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
    }

    #[test]
    fn hover_past_the_end_of_a_routine_is_none() {
        let workspace = Workspace::new();
        let uri = "Short.mac".to_string();
        workspace.open(
            uri.clone(),
            "ROUTINE Short\n#define X 1\n\twrite $$$X\n\tquit\n".to_string(),
        );
        let position = (100, 0).into();
        assert!(workspace.hover(uri.clone(), position).is_none());
        assert!(workspace.macro_expansion(uri, position).is_none());
    }

    // A `#dim` at column 0 (legal in a routine) is analyzed exactly like an indented one.
    #[test]
    fn dim_at_column_zero_in_a_routine_is_checked_in_place() {
        let body =
            "#dim x As %String\n\tWrite x\n\tQuit\nlbl\n#dim y As %Integer\n\tWrite y\n\tQuit\n";
        let workspace = Workspace::new();
        let col0 = "Col0.mac".to_string();
        let indented = "Indented.mac".to_string();
        workspace.open(col0.clone(), format!("ROUTINE Col0\n{body}"));
        workspace.open(
            indented.clone(),
            format!("ROUTINE Indented\n{}", body.replace("#dim", " #dim")),
        );
        let diagnostics = workspace.diagnostics(indented.clone());
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        assert_eq!(workspace.diagnostics(col0.clone()), diagnostics);
        for (line, character) in [(2, 7), (6, 7)] {
            let position = bindings::Position { line, character };
            let hover = workspace.hover_type(indented.clone(), position);
            assert!(hover.is_some(), "no hover at {line}:{character}");
            assert_eq!(workspace.hover_type(col0.clone(), position), hover);
        }
    }

    #[test]
    fn get_of_a_maybe_undefined_variable_merges_with_the_default() {
        let workspace = Workspace::new();
        let uri = "G.cls".to_string();
        workspace.open(
            uri.clone(),
            "Class Test.G {\nClassMethod G(a As Test.G) {\n If $R(2) { Kill a }\n Set b = $G(a)\n Write b\n}\n}\n".to_string(),
        );
        let hover = workspace
            .hover_type(uri, (4, 7).into())
            .expect("hover on `b`");
        assert!(!hover.contains("String"), "{hover}");
    }

    #[test]
    fn similar_name_suggestions_do_not_depend_on_candidate_order() {
        let candidates = ["tORPHANPROCEDURE", "tORPHANprocedure", "TRUNCATE"];
        let forward = check::top_similar("tORPHANPROC", candidates.iter().copied(), 20);
        let backward = check::top_similar("tORPHANPROC", candidates.iter().rev().copied(), 20);
        assert_eq!(forward, backward);
        assert_eq!(forward.len(), 2, "{forward:?}");
    }

    #[test]
    fn routine_expansion_computed_for_symbols_still_tracks_its_includes() {
        let workspace = Workspace::new();
        workspace.open(
            "A.inc".to_string(),
            "ROUTINE A [Type=INC]\n#define X 1\n".to_string(),
        );
        workspace.open(
            "R.mac".to_string(),
            "ROUTINE R\n#include A\n\twrite $$$X\n\tquit\n".to_string(),
        );
        assert!(workspace.document_symbol("R.mac".to_string()).is_some());
        let affected = workspace.open(
            "A.inc".to_string(),
            "ROUTINE A [Type=INC]\n#define Y 1\n".to_string(),
        );
        assert!(affected.contains(&"R.mac".to_string()), "{affected:?}");
        let diagnostics = workspace.diagnostics("R.mac".to_string());
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        assert!(
            diagnostics[0].message.contains("'X' is undefined"),
            "{diagnostics:?}"
        );
    }

    #[test]
    fn class_depends_on_transitively_included_files() {
        let workspace = Workspace::new();
        workspace.open(
            "B.inc".to_string(),
            "ROUTINE B [Type=INC]\n#define X 1\n".to_string(),
        );
        workspace.open(
            "A.inc".to_string(),
            "ROUTINE A [Type=INC]\n#include B\n".to_string(),
        );
        workspace.open(
            "C.cls".to_string(),
            "Include A\n\nClass Test.C {\nClassMethod M() {\n Write $$$X\n}\n}\n".to_string(),
        );
        assert!(workspace.diagnostics("C.cls".to_string()).is_empty());
        let affected = workspace.open(
            "B.inc".to_string(),
            "ROUTINE B [Type=INC]\n#define Y 1\n".to_string(),
        );
        assert!(affected.contains(&"C.cls".to_string()), "{affected:?}");
        let diagnostics = workspace.diagnostics("C.cls".to_string());
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        assert!(
            diagnostics[0].message.contains("'X' is undefined"),
            "{diagnostics:?}"
        );
    }

    #[test]
    fn class_index_forgets_a_name_its_file_no_longer_declares() {
        let workspace = Workspace::new();
        workspace.open(
            "C.cls".to_string(),
            "Class Test.C {\nClassMethod M() {\n Do ##class(Test.Foo).Baz()\n}\n}\n".to_string(),
        );
        let foo = (2, 15).into();
        let definition = |ws: &Workspace| {
            ws.definition("C.cls".to_string(), foo)
                .map(|l| l.target_uri)
        };
        workspace.open("A.cls".to_string(), "Class Test.Foo {\n}\n".to_string());
        assert_eq!(definition(&workspace), Some("A.cls".to_string()));
        // Unparseable for a while (mid-edit), then renamed: `Test.Foo` is nobody's.
        workspace.open("A.cls".to_string(), "Clas Test.Foo {\n".to_string());
        workspace.open("A.cls".to_string(), "Class Test.Bar {\n}\n".to_string());
        assert_eq!(definition(&workspace), None);
    }

    #[test]
    fn closing_one_of_two_same_named_classes_leaves_the_other_indexed() {
        let workspace = Workspace::new();
        workspace.open(
            "C.cls".to_string(),
            "Class Test.C {\nClassMethod M() {\n Do ##class(Test.Foo).Baz()\n}\n}\n".to_string(),
        );
        workspace.open("A.cls".to_string(), "Class Test.Foo {\n}\n".to_string());
        workspace.open("B.cls".to_string(), "Class Test.Foo {\n}\n".to_string());
        assert!(!workspace.diagnostics("B.cls".to_string()).is_empty());
        let affected = workspace.close("A.cls".to_string());
        assert!(affected.contains(&"B.cls".to_string()), "{affected:?}");
        assert!(workspace.diagnostics("B.cls".to_string()).is_empty());
        let foo = (2, 15).into();
        assert_eq!(
            workspace
                .definition("C.cls".to_string(), foo)
                .map(|l| l.target_uri),
            Some("B.cls".to_string())
        );
    }

    fn owner(workspace: &Workspace, kind: DocKind, name: &str) -> Option<String> {
        workspace.borrow().resolve_uri(kind, name)
    }

    #[test]
    fn closing_three_same_named_classes_in_any_order_hands_the_name_on() {
        let orders = [
            [0, 1, 2],
            [0, 2, 1],
            [1, 0, 2],
            [1, 2, 0],
            [2, 0, 1],
            [2, 1, 0],
        ];
        for order in orders {
            let workspace = Workspace::new();
            let user = "Class Test.U {\nClassMethod M() {\n Do ##class(Test.Foo).Baz()\n}\n}\n";
            workspace.open("U.cls".to_string(), user.to_string());
            let mut open = vec!["A.cls", "B.cls", "C.cls"];
            for uri in &open {
                workspace.open(uri.to_string(), "Class Test.Foo {\n}\n".to_string());
            }
            let mut expected = Some("C.cls".to_string());
            for closed in order.map(|i| open[i]) {
                for uri in open.iter().chain(&["U.cls"]) {
                    workspace.diagnostics(uri.to_string());
                }
                let affected = workspace.close(closed.to_string());
                let mut stale = [&open[..], &["U.cls"]].concat();
                stale.sort();
                assert_eq!(affected, stale, "{order:?}");
                open.retain(|uri| *uri != closed);
                if expected.as_deref() == Some(closed) {
                    expected = open.first().map(|uri| uri.to_string());
                }
                assert_eq!(owner(&workspace, DocKind::Cls, "Test.Foo"), expected);
                for uri in &open {
                    let duplicate = !workspace.diagnostics(uri.to_string()).is_empty();
                    assert_eq!(duplicate, open.len() > 1, "{order:?} {uri}");
                }
            }
            let foo = (DocKind::Cls, "Test.Foo".to_string());
            assert!(!workspace.borrow().declaring.borrow().contains_key(&foo));
        }
    }

    #[test]
    fn a_renamed_class_hands_its_old_name_to_the_other_declaring_it() {
        let workspace = Workspace::new();
        let foo = |ws: &Workspace| owner(ws, DocKind::Cls, "Test.Foo");
        workspace.open("A.cls".to_string(), "Class Test.Foo {\n}\n".to_string());
        workspace.open("B.cls".to_string(), "Class Test.Foo {\n}\n".to_string());
        assert_eq!(foo(&workspace), Some("B.cls".to_string()));
        let affected = workspace.open("B.cls".to_string(), "Class Test.Bar {\n}\n".to_string());
        assert_eq!(affected, ["A.cls", "B.cls"]);
        assert_eq!(foo(&workspace), Some("A.cls".to_string()));
        assert!(workspace.diagnostics("A.cls".to_string()).is_empty());
        workspace.open("B.cls".to_string(), "Clas Test.Bar {\n".to_string());
        assert_eq!(owner(&workspace, DocKind::Cls, "Test.Bar"), None);
        let affected = workspace.open("B.cls".to_string(), "Class Test.Foo {\n}\n".to_string());
        assert_eq!(affected, ["A.cls", "B.cls"]);
        assert_eq!(foo(&workspace), Some("B.cls".to_string()));
        assert!(!workspace.diagnostics("A.cls".to_string()).is_empty());
        assert_eq!(workspace.close("B.cls".to_string()), ["A.cls", "B.cls"]);
        assert_eq!(foo(&workspace), Some("A.cls".to_string()));
    }

    #[test]
    fn a_routine_and_a_class_of_one_name_are_closed_apart() {
        let workspace = Workspace::new();
        let owners =
            |ws: &Workspace| [DocKind::Cls, DocKind::Rtn].map(|kind| owner(ws, kind, "Test.Foo"));
        let routine = || "ROUTINE Test.Foo\nmain\n quit\n".to_string();
        workspace.open("A.cls".to_string(), "Class Test.Foo {\n}\n".to_string());
        workspace.open("Foo.mac".to_string(), routine());
        assert!(workspace.diagnostics("A.cls".to_string()).is_empty());
        let both = [Some("A.cls".to_string()), Some("Foo.mac".to_string())];
        assert_eq!(owners(&workspace), both);
        assert_eq!(workspace.close("Foo.mac".to_string()), ["Foo.mac"]);
        assert_eq!(owners(&workspace), [both[0].clone(), None]);
        workspace.open("Foo.mac".to_string(), routine());
        assert_eq!(workspace.close("A.cls".to_string()), ["A.cls"]);
        assert_eq!(owners(&workspace), [None, both[1].clone()]);
    }

    #[test]
    fn closing_a_directory_hands_a_name_to_a_class_outside_it() {
        let workspace = Workspace::new();
        let user =
            "Class z.U {\nClassMethod M() {\n Do ##class(a.One).M(), ##class(a.Two).M()\n}\n}\n";
        let docs = [
            ("file:///w/a/One.cls", "Class a.One {\n}\n"),
            ("file:///w/a/Two.cls", "Class a.Two {\n}\n"),
            ("file:///w/a/b/One.cls", "Class a.One {\n}\n"),
            ("file:///w/a/b/Two.cls", "Class a.Two {\n}\n"),
            ("file:///w/z/One.cls", "Class a.One {\n}\n"),
            ("file:///w/z/U.cls", user),
        ];
        for (uri, text) in docs.iter().rev() {
            workspace.open(uri.to_string(), text.to_string());
        }
        let outside = "file:///w/z/One.cls".to_string();
        assert!(!workspace.diagnostics(outside.clone()).is_empty());
        workspace.diagnostics(docs[5].0.to_string());
        assert_eq!(
            owner(&workspace, DocKind::Cls, "a.One"),
            Some(docs[0].0.to_string())
        );
        let affected = workspace.close("file:///w/a".to_string());
        assert_eq!(affected[1..], docs.map(|(uri, _)| uri));
        assert_eq!(workspace.uris(), [docs[4].0, docs[5].0]);
        assert_eq!(
            owner(&workspace, DocKind::Cls, "a.One"),
            Some(outside.clone())
        );
        assert_eq!(owner(&workspace, DocKind::Cls, "a.Two"), None);
        assert!(workspace.diagnostics(outside).is_empty());
    }

    // Whether SQL finds each name in `Demo`, a stored procedure when written `Name()` and a table
    // otherwise: asked as a check asks, and by a statement of a routine opened anew, which must
    // agree.
    fn sql_finds<const N: usize>(workspace: &Workspace, names: [&str; N]) -> [bool; N] {
        use check::sql::resolve::Lookup;
        names.map(|name| {
            let procedure = name.strip_suffix("()");
            let asked = {
                let this = workspace.borrow();
                let env = WorkspaceEnv::new(&this);
                match procedure {
                    Some(name) => matches!(env.sql_procedure("Demo", name), Lookup::Found(_)),
                    None => matches!(env.sql_table("Demo", name), Lookup::Found(_)),
                }
            };
            let (statement, code) = match procedure {
                Some(_) => (format!("CALL Demo.{name}"), "A2957"),
                None => (format!("SELECT COUNT(*) INTO :n FROM Demo.{name}"), "A3261"),
            };
            let uri = "Asks.mac".to_string();
            workspace.close(uri.clone());
            workspace.open(
                uri.clone(),
                format!("ROUTINE Asks\n\t&sql({statement})\n\tQuit\n"),
            );
            let reported = workspace.diagnostics(uri).iter().any(|d| d.code == code);
            assert_eq!(asked, !reported, "{statement}");
            asked
        })
    }

    #[test]
    fn sql_names_follow_the_edit_of_the_class_declaring_them() {
        let workspace = Workspace::new();
        let edit = |table: &str, method: &str| {
            let text = format!(
                "Class Demo.P Extends %Persistent [ SqlTableName = {table} ] {{\nClassMethod M() [ {method} ] {{\n}}\n}}\n"
            );
            workspace.open("P.cls".to_string(), text);
        };
        let found = || sql_finds(&workspace, ["Was()", "Now()", "Old", "New"]);
        edit("Old", "SqlName = Was");
        assert_eq!(found(), [false, false, true, false]);
        edit("Old", "SqlName = Was, SqlProc");
        assert_eq!(found(), [true, false, true, false]);
        edit("Old", "SqlName = Now, SqlProc");
        assert_eq!(found(), [false, true, true, false]);
        edit("New", "SqlName = Now, SqlProc");
        assert_eq!(found(), [false, true, false, true]);
        edit("New", "SqlName = Now");
        assert_eq!(found(), [false, false, false, true]);
    }

    // The environment has the class too, as a table under its own name: an entry left behind
    // would still resolve to a class, and so answer.
    #[test]
    fn a_sql_name_is_gone_once_the_class_declaring_it_closes() {
        let workspace = Workspace::new();
        let declarations = format!(
            r#"{{"version":"{}","namespace":"USER","classes":{{"Demo.P":{{"header":"Class Demo.P Extends %Persistent","members":[]}}}},"includes":{{}},"routines":{{}}}}"#,
            declared::DECLARATIONS_VERSION
        );
        workspace
            .set_env(vec![bindings::Env::Declarations(declarations.into_bytes())])
            .unwrap();
        workspace.open(
            "P.cls".to_string(),
            "Class Demo.P Extends %Persistent [ SqlTableName = Mine ] {\nClassMethod M() [ SqlName = Proc, SqlProc ] {\n}\n}\n"
                .to_string(),
        );
        assert_eq!(sql_finds(&workspace, ["Proc()", "Mine"]), [true, true]);
        workspace.close("P.cls".to_string());
        assert_eq!(sql_finds(&workspace, ["Proc()", "Mine"]), [false, false]);
    }

    #[test]
    fn a_sql_name_is_found_once_a_class_declaring_it_opens() {
        let workspace = Workspace::new();
        assert_eq!(sql_finds(&workspace, ["Proc()", "Tab"]), [false, false]);
        workspace.open(
            "P.cls".to_string(),
            "Class Demo.P Extends %Persistent [ SqlTableName = Tab ] {\nClassMethod M() [ SqlName = Proc, SqlProc ] {\n}\n}\n"
                .to_string(),
        );
        assert_eq!(sql_finds(&workspace, ["Proc()", "Tab"]), [true, true]);
    }

    #[test]
    fn of_two_same_named_classes_the_one_indexed_gives_the_sql_names() {
        let workspace = Workspace::new();
        let open = |uri: &str, name: &str| {
            let text = format!(
                "Class Demo.P {{\nClassMethod M() [ SqlName = {name}, SqlProc ] {{\n}}\n}}\n"
            );
            workspace.open(uri.to_string(), text);
        };
        let found = || sql_finds(&workspace, ["FromA()", "FromB()"]);
        open("A.cls", "FromA");
        assert_eq!(found(), [true, false]);
        open("B.cls", "FromB");
        assert_eq!(found(), [false, true]);
        workspace.close("B.cls".to_string());
        assert_eq!(found(), [true, false]);
    }

    #[test]
    fn a_suggested_sql_name_follows_the_classes_of_the_workspace() {
        let workspace = Workspace::new();
        let ask = "Class Demo.Ask {\nClassMethod M() {\n &sql(SELECT Name INTO :n FROM Demo.Persn)\n &sql(CALL Demo.Persn_Find())\n Write n\n}\n}\n";
        let person = "Class Demo.Person Extends %Persistent {\nProperty Name As %String;\nClassMethod Find() [ SqlProc ] {\n}\n}\n";
        let (ask_uri, person_uri) = ("Ask.cls".to_string(), "Person.cls".to_string());
        workspace.open(ask_uri.clone(), ask.to_string());
        let suggested = || {
            let diagnostics = workspace.diagnostics(ask_uri.clone());
            let of = |code: &str| {
                let found = diagnostics.iter().find(|d| d.code == code).unwrap();
                found
                    .message
                    .split_once("did you mean: ")
                    .map(|(_, names)| names.to_string())
            };
            [of("A3261"), of("A2957")]
        };
        assert_eq!(suggested(), [None, None]);
        assert!(
            workspace
                .open(person_uri.clone(), person.to_string())
                .contains(&ask_uri)
        );
        let names = ["Demo.Person?", "Demo.Person_Find?"].map(|name| Some(name.to_string()));
        assert_eq!(suggested(), names);
        assert!(workspace.close(person_uri).contains(&ask_uri));
        assert_eq!(suggested(), [None, None]);
    }

    #[test]
    fn the_sql_index_is_kept_while_neither_a_class_document_nor_the_environment_changes() {
        let workspace = Workspace::new();
        let class = "Class Demo.P {\nClassMethod M() [ SqlProc ] {\n}\n}\n";
        workspace.open("P.cls".to_string(), class.to_string());
        assert_eq!(sql_finds(&workspace, ["P_M()"]), [true]);
        workspace.open("P.cls".to_string(), class.to_string());
        workspace.open("R.mac".to_string(), "ROUTINE R\n\tQuit\n".to_string());
        workspace.open("I.inc".to_string(), "ROUTINE I [Type=INC]\n".to_string());
        workspace.close("R.mac".to_string());
        workspace.close("I.inc".to_string());
        workspace.set_style(None, None).unwrap();
        workspace.set_inlay_hints(Default::default());
        workspace.set_diagnostics(vec![]).unwrap();
        assert!(workspace.borrow().sql_index.built());
    }

    #[test]
    fn the_sql_index_is_kept_when_what_a_class_looked_up_changes() {
        let workspace = Workspace::new();
        let open = |uri: &str, text: &str| workspace.open(uri.to_string(), text.to_string());
        open(
            "Sub.cls",
            "Class Demo.Sub {\nClassMethod M() {\n Do Run^Helper()\n}\n}\n",
        );
        open("Helper.mac", "ROUTINE Helper\nRun() Quit\n");
        open(
            "Asks.mac",
            "ROUTINE Asks\n\t&sql(SELECT COUNT(*) INTO :n FROM Demo.Nothing)\n\tQuit\n",
        );
        workspace.diagnostics("Sub.cls".to_string());
        workspace.diagnostics("Asks.mac".to_string());
        let mut affected = open("Helper.mac", "ROUTINE Helper\nRun() Quit\nMore() Quit\n");
        affected.sort();
        assert_eq!(affected, ["Helper.mac", "Sub.cls"]);
        let mut affected = workspace.close("Helper.mac".to_string());
        affected.sort();
        assert_eq!(affected, ["Helper.mac", "Sub.cls"]);
        assert!(workspace.borrow().sql_index.built());
    }

    // An environment whose `Lib.Base` has the stored procedure `Count`, or has not.
    fn base_declarations(count: bool) -> bindings::Env {
        let member = if count {
            r#"{"header":"ClassMethod Count() [ SqlProc ]"}"#
        } else {
            ""
        };
        let file = format!(
            r#"{{"version":"{}","namespace":"USER","classes":{{"Lib.Base":{{"header":"Class Lib.Base","members":[{member}]}}}},"includes":{{}},"routines":{{}}}}"#,
            declared::DECLARATIONS_VERSION
        );
        bindings::Env::Declarations(file.into_bytes())
    }

    #[test]
    fn the_sql_index_follows_the_environment() {
        let workspace = Workspace::new();
        workspace.set_env(vec![base_declarations(true)]).unwrap();
        workspace.open(
            "Sub.cls".to_string(),
            "Class Demo.Sub Extends Lib.Base {\n}\n".to_string(),
        );
        assert_eq!(sql_finds(&workspace, ["Sub_Count()"]), [true]);
        workspace.set_env(vec![base_declarations(false)]).unwrap();
        assert_eq!(sql_finds(&workspace, ["Sub_Count()"]), [false]);
    }

    #[test]
    fn a_server_class_the_sql_index_read_stales_who_asked_once_it_changes() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        // 0: `Lib.Base` has no `Count`; 1: it has, which `changed` has yet to say; 2: said.
        struct Server([IrisHandle; 2], Arc<AtomicUsize>);
        impl crate::IrisContext for Server {
            fn get_cls(&self, cls: &str) -> Result<Option<bindings::ClassInfo>, String> {
                self.0[self.1.load(Ordering::Relaxed).min(1)].get_cls(cls)
            }
            fn get_inc(&self, _name: &str) -> Result<Option<bindings::Source>, String> {
                Ok(None)
            }
            fn get_rtn(&self, _name: &str) -> Result<Option<bindings::RoutineInfo>, String> {
                Ok(None)
            }
            fn sql_names_declared(&self) -> bool {
                true
            }
            fn find_sql_proc(&self, _schema: &str, _name: &str) -> Result<Option<String>, String> {
                Ok(None)
            }
            fn changed(&self, names: &[Name]) -> Vec<Name> {
                let base = (DocKind::Cls, "Lib.Base".to_string());
                let edited = names.contains(&base)
                    && self
                        .1
                        .compare_exchange(1, 2, Ordering::Relaxed, Ordering::Relaxed)
                        .is_ok();
                edited.then_some(base).into_iter().collect()
            }
        }
        let state = Arc::new(AtomicUsize::new(0));
        let server = [false, true].map(|count| iris_handle(vec![base_declarations(count)]));
        let server = Server(server.map(|iris| iris.unwrap().unwrap()), state.clone());
        let workspace = Workspace::native(Some(Box::new(server)), None);
        workspace.open(
            "Sub.cls".to_string(),
            "Class Demo.Sub Extends Lib.Base {\n}\n".to_string(),
        );
        let uri = "Asks.mac".to_string();
        workspace.open(
            uri.clone(),
            "ROUTINE Asks\n\t&sql(CALL Demo.Sub_Count())\n\tQuit\n".to_string(),
        );
        let reported = || {
            workspace
                .diagnostics(uri.clone())
                .iter()
                .any(|d| d.code == "A2957")
        };
        assert!(reported());
        state.store(1, Ordering::Relaxed);
        assert!(!reported());
    }

    #[test]
    fn an_include_the_error_names_read_stales_who_used_them_once_it_changes() {
        let workspace = Workspace::new();
        let errors = |name: &str| {
            let text = format!("ROUTINE %occErrors [Type=INC]\n#define {name} 5001\n");
            workspace.open("occErrors.inc".to_string(), text)
        };
        errors("GeneralError");
        let uri = "R.mac".to_string();
        workspace.open(
            uri.clone(),
            "ROUTINE R\n#define ERROR(%code) ##safeexpression(%code)\n\tSet sc = $$$ERROR($$$GeneralError)\n\tQuit\n".to_string(),
        );
        let codes = || -> Vec<String> {
            let diagnostics = workspace.diagnostics(uri.clone());
            diagnostics.into_iter().map(|d| d.code).collect()
        };
        assert_eq!(codes(), [""; 0]);
        let other = workspace.open("I.inc".to_string(), "ROUTINE I [Type=INC]\n".to_string());
        assert!(!other.contains(&uri));
        assert!(workspace.borrow().error_names.built());
        assert!(errors("Renamed").contains(&uri));
        assert!(!workspace.borrow().error_names.built());
        assert_eq!(codes(), ["A2797"]);
    }

    // `%flag` inside the pasted argument is the caller's variable, not `Has`'s second parameter.
    #[test]
    fn macro_arguments_are_not_rescanned_for_other_parameters() {
        let workspace = Workspace::new();
        let uri = "Sub.mac".to_string();
        workspace.open(
            uri.clone(),
            "ROUTINE Sub\n#define Wrap(%flag) $$Wrap^Other(%flag)\n#define Has(%flags,%flag) (%flags[%flag)\n\tWrite $$$Has($$$Wrap($g(%flag)),\"D\")\n\tQuit\n".to_string(),
        );
        let expansion = workspace
            .macro_expansion(uri, (3, 8).into())
            .expect("expansion");
        assert_eq!(expansion.trim(), "($$Wrap^Other($g(%flag))[\"D\")");
    }

    // The "Expands to" step of a parse error inside a macro expansion names the file, so an LSP
    // client (which needs a real uri) shows it instead of dropping it.
    #[test]
    fn parse_error_in_an_expansion_relates_to_the_file_itself() {
        let uri = "Bad.mac";
        let diagnostics =
            diagnostics_for(&[(uri, "ROUTINE Bad\n#define BAD set =\n\t$$$BAD\n\tQuit\n")]);
        let expands_to = diagnostics
            .iter()
            .flat_map(|d| &d.related_information)
            .find(|info| info.message.contains("Expands to"))
            .unwrap_or_else(|| panic!("{diagnostics:?}"));
        assert_eq!(expands_to.location.uri, uri, "{diagnostics:?}");
    }

    #[test]
    fn diagnostic_in_a_class_method_expansion_shows_the_expansion() {
        let diagnostics = diagnostics_for(&[(
            "Demo.cls",
            "Class MyLib.Demo\n{\nClassMethod Run() As %String\n{\n#define CALL(%x) $$Fn^Missing(%x)\n    Quit $$$CALL(1)\n}\n}\n",
        )]);
        let expands_to = diagnostics
            .iter()
            .flat_map(|d| &d.related_information)
            .find(|info| info.message.contains("Expands to"))
            .unwrap_or_else(|| panic!("{diagnostics:?}"));
        assert_eq!(expands_to.message, "↳ Expands to: Quit $$Fn^Missing(1)");
        let range = span(expands_to.location.range);
        assert_eq!(range, ((5, 4), (5, 19)), "{diagnostics:?}");
    }

    #[test]
    fn expansion_in_an_included_file_is_located_there() {
        let diagnostics = diagnostics_for(&[
            ("Demo.mac", "ROUTINE Demo [Type=MAC]\nRun()\n#include Lib\n"),
            (
                "Lib.inc",
                "ROUTINE Lib [Type=INC]\n#define CALL(%x) $$Fn^Missing(%x)\n    Quit $$$CALL(1)\n",
            ),
        ]);
        let expands_to = diagnostics
            .iter()
            .flat_map(|d| &d.related_information)
            .find(|info| info.message.contains("Expands to"))
            .unwrap_or_else(|| panic!("{diagnostics:?}"));
        let range = span(expands_to.location.range);
        assert_eq!(expands_to.location.uri, "Lib.inc", "{diagnostics:?}");
        assert_eq!(range, ((2, 4), (2, 19)), "{diagnostics:?}");
    }

    #[test]
    fn a_syntax_error_at_the_end_of_a_line_is_located_in_the_document() {
        let diagnostics = diagnostics_for(&[
            ("Main.mac", "ROUTINE Main\n#include Lib\n set x = (\n"),
            (
                "Lib.inc",
                "ROUTINE Lib [Type=INC]\n#define A 1\n#define B 2\n#define C 3\n",
            ),
        ]);
        let [error] = diagnostics.as_slice() else {
            panic!("{diagnostics:?}")
        };
        assert_eq!(span(error.range), ((3, 0), (3, 0)), "{diagnostics:?}");
        let diagnostics = diagnostics_for(&[
            (
                "Main.mac",
                "ROUTINE Main\n#include Lib\n set x = \"abc\n quit\n",
            ),
            ("Lib.inc", "ROUTINE Lib [Type=INC]\n#define A 1\n"),
        ]);
        let [error] = diagnostics.as_slice() else {
            panic!("{diagnostics:?}")
        };
        assert_eq!(span(error.range), ((2, 13), (2, 13)), "{diagnostics:?}");
    }

    // Both land right after the closing brace; the `end while` one used to be pushed one
    // character further, past the newline, onto the next line.
    #[test]
    fn loop_end_hints_sit_after_the_closing_brace() {
        let workspace = Workspace::new();
        let uri = "Loops.cls".to_string();
        workspace.open(
            uri.clone(),
            "Class Test.Loops {\nClassMethod M() {\n Set i = 0\n While i < 3 {\n  Set i = i + 1\n }\n For j = 1:1:3 {\n  Set i = i + j\n }\n Write i\n}\n}\n".to_string(),
        );
        let ends: Vec<(String, u32, u32)> = workspace
            .inlay_hint(uri, bindings::Range::default())
            .into_iter()
            .filter(|h| text(h).starts_with("end "))
            .map(|h| (text(&h), h.position.line, h.position.character))
            .collect();
        assert_eq!(
            ends,
            vec![
                ("end while".to_string(), 5, 2),
                ("end for".to_string(), 8, 2)
            ]
        );
    }

    // Go to definition on a class's `Include X` or a routine's `#include X` opens `X.inc`.
    #[test]
    fn include_names_have_a_definition() {
        let workspace = Workspace::new();
        let inc = "ROUTINE Test.Shared [Type=INC]\n#define X 1\n";
        let cls = "Include (Test.Other, Test.Shared)\n\nClass Test.C {\nClassMethod M() {\n Write $$$X\n}\n}\n";
        let mac = "ROUTINE R\n#include Test.Shared\n\tWrite $$$X\n\tQuit\n";
        for (uri, text) in [("Shared.inc", inc), ("C.cls", cls), ("R.mac", mac)] {
            workspace.open(uri.to_string(), text.to_string());
        }
        let expected = bindings::Location::new(
            "Shared.inc".to_string(),
            bindings::Range {
                start: (0, 8).into(),
                end: (0, 19).into(),
            },
        );
        let at = |uri: &str, line, character| {
            workspace
                .definition(uri.to_string(), bindings::Position { line, character })
                .map(|link| {
                    assert_eq!(span(link.target_range), ((0, 0), (2, 0)));
                    target(&link)
                })
        };
        assert_eq!(
            at("C.cls", 0, cls.find("Test.Shared").unwrap() as u32 + 3),
            Some(expected.clone())
        );
        // The other, unresolvable include has none.
        assert_eq!(
            at("C.cls", 0, cls.find("Test.Other").unwrap() as u32 + 3),
            None
        );
        assert_eq!(at("R.mac", 1, 12), Some(expected));
    }

    // Four unread assignments share the macro call's range and message, so one report survives:
    // the same one in every workspace, though each hashes with its own seed.
    #[test]
    fn duplicate_reports_keep_the_same_one() {
        let text = "Class Test.Pick {\nClassMethod M(x) {\n\
            #define Pick if x=1 { ##continue\n set a=1 ##continue\n\
            } elseif x=2 { ##continue\n set a=2 ##continue\n\
            } elseif x=3 { ##continue\n set a=3 ##continue\n\
            } else { ##continue\n set a=4 ##continue\n }\n $$$Pick\n quit\n}\n}\n";
        let check = || {
            let workspace = Workspace::new();
            workspace.open("Pick.cls".to_string(), text.to_string());
            workspace.diagnostics("Pick.cls".to_string())
        };
        let first = check();
        assert_eq!(first.len(), 1, "{first:?}");
        for _ in 0..16 {
            assert_eq!(check(), first);
        }
    }
}
