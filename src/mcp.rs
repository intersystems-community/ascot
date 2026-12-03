//! The MCP front end (`ascot mcp`): a stdio Model Context Protocol server exposing workspace
//! analysis as tools for AI agents (Claude Code via the `ascot-mcp` plugin, or `claude mcp add`).
//!
//! Unlike the LSP server it holds many `Workspace`s, keyed by an id the agent chooses:
//! `create_workspace` (optionally with IRIS connection details, see `iris.rs`) and
//! `delete_workspace`; `insert`/`remove` documents; then `check`, `inlay_hint`, `hover`,
//! `definition`, `references` and `format`. Each tool is a method of [`Server`], whose doc
//! comment is also the description agents get from `tools/list`; parameter and result schemas
//! derive from these types and the `bindings.rs` ones via `schemars`, field docs included. Built
//! on the `rmcp` crate; native builds only.

use std::{collections::HashMap, sync::Arc};

use rmcp::{
    ServerHandler,
    handler::server::{
        router::tool::ToolRouter,
        wrapper::{Json, Parameters},
    },
    model::{Implementation, ServerCapabilities, ServerConfig},
    schemars, tool, tool_handler, tool_router,
};
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, OwnedMutexGuard, RwLock};

use crate::{
    Workspace,
    bindings::{GuestWorkspace, InlayHint, Location, LocationLink, Position, Range, TextEdit},
    format,
    settings::Settings,
};

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct WorkspaceIdRequest {
    /// The id given to `create_workspace`.
    pub workspace: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct CreateWorkspaceRequest {
    /// An id of your choice; every other tool names the workspace by it.
    pub workspace: String,
    /// What indents a line that `format` adds when the `style` states no `indent.unit`, such as
    /// the editor's setting: spaces or a tab. Without either, no line is added.
    pub indent_unit: Option<String>,
    #[serde(flatten)]
    pub settings: Settings,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct FileToInsert {
    /// Names the document, e.g. its file path; the extension (.cls, .mac, .int or .inc) decides
    /// how it is parsed.
    pub uri: String,
    /// The document's full text. When the server was started with `--shared-fs`, omit it to read
    /// `uri`, a `file://` url, from disk instead: a file is read as a document, a directory loads
    /// every .cls/.mac/.int/.inc file under it and drops those it no longer holds.
    pub src: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct InsertRequest {
    /// The id given to `create_workspace`.
    pub workspace: String,
    /// The documents to add or update.
    pub files: Vec<FileToInsert>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct UriRequest {
    /// The id given to `create_workspace`.
    pub workspace: String,
    /// A document's uri, as given to `insert`.
    pub uri: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct UrisRequest {
    /// The id given to `create_workspace`.
    pub workspace: String,
    /// The documents to check, by the uris given to `insert`.
    pub uris: Vec<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct InlayHintRequest {
    /// The id given to `create_workspace`.
    pub workspace: String,
    /// A document's uri, as given to `insert`.
    pub uri: String,
    /// The zero-based line/character range to get hints for.
    pub range: Range,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct PositionRequest {
    /// The id given to `create_workspace`.
    pub workspace: String,
    /// A document's uri, as given to `insert`.
    pub uri: String,
    /// A zero-based line/character position in the document.
    pub position: Position,
}

// MCP requires `outputSchema` to describe an object at the top level, so results that are
// naturally an array or an enum get wrapped in a single-field struct rather than returned bare.

pub use crate::report::{DiagnosticsResult, FileDiagnostics};

#[derive(Debug, Serialize, schemars::JsonSchema)]
pub struct InlayHintsResult {
    pub hints: Vec<InlayHint>,
}

#[derive(Debug, Serialize, schemars::JsonSchema)]
pub struct InsertResult {
    pub affected: Vec<String>,
}

#[derive(Debug, Serialize, schemars::JsonSchema)]
pub struct HoverResult {
    pub hover: Option<String>,
}

#[derive(Debug, Serialize, schemars::JsonSchema)]
pub struct DefinitionResult {
    pub link: Option<LocationLink>,
}

#[derive(Debug, Serialize, schemars::JsonSchema)]
pub struct ReferencesResult {
    pub locations: Vec<Location>,
}

#[derive(Debug, Serialize, schemars::JsonSchema)]
pub struct FormatResult {
    /// The document's text with `edits` applied.
    pub text: String,
    /// The edits that bring the text inserted to the style, as LSP text edits.
    pub edits: Vec<TextEdit>,
}

#[derive(Clone)]
pub struct Server {
    workspaces: Arc<RwLock<HashMap<String, Arc<Mutex<Workspace>>>>>,
    tool_router: ToolRouter<Self>,
    // Whether `insert` may read a uri from disk: only when the server was told it shares the
    // client's file system, since over MCP that is nothing to assume.
    shared_fs: bool,
}

impl Server {
    pub fn new(shared_fs: bool) -> Self {
        Self {
            workspaces: Arc::new(RwLock::new(HashMap::new())),
            tool_router: Self::tool_router(),
            shared_fs,
        }
    }

    // Reads `uri` from disk into `workspace`: a file, or a directory whose documents are all
    // (re)read, dropping the ones it no longer holds. Returns the uris now stale.
    fn open_from_disk(&self, workspace: &Workspace, uri: &str) -> Result<Vec<String>, String> {
        if !self.shared_fs {
            return Err(format!(
                "{uri}: no `src` given, and the server can only read a uri from disk when started with --shared-fs"
            ));
        }
        let path = url::Url::parse(uri)
            .ok()
            .filter(|url| url.scheme() == "file")
            .and_then(|url| url.to_file_path().ok())
            .filter(|path| path.exists())
            .ok_or_else(|| {
                format!("{uri}: not the file:// url of an existing file or directory")
            })?;
        let (opened, mut affected) = workspace.open_directory(&path);
        if path.is_dir() {
            let opened: std::collections::HashSet<String> = opened.into_iter().collect();
            let prefix = format!(
                "{}/",
                url::Url::from_file_path(&path)
                    .map_err(|()| uri.to_string())?
                    .as_str()
                    .trim_end_matches('/')
            );
            for stale in workspace.uris() {
                if stale.starts_with(&prefix) && !opened.contains(&stale) {
                    affected.extend(workspace.close(stale));
                }
            }
        } else if opened.is_empty() && path.to_str().and_then(crate::DocKind::from_uri).is_some() {
            return Err(format!("{uri}: can't be read as UTF-8 text"));
        }
        Ok(affected)
    }

    async fn get_workspace(&self, id: &str) -> Result<OwnedMutexGuard<Workspace>, String> {
        let workspace = self.workspaces.read().await.get(id).cloned();
        let workspace = workspace.ok_or_else(|| format!("no such workspace: {id:?}"))?;
        Ok(workspace.lock_owned().await)
    }
}

#[tool_router(router = tool_router)]
impl Server {
    /// Create a new empty workspace with the given id; fails if it already exists. Do this first,
    /// before inserting any ObjectScript source. Pass `iris` to also resolve out-of-workspace
    /// lookups against a real IRIS instance (or a declaration file `ascot declare` wrote).
    #[tool]
    pub async fn create_workspace(
        &self,
        Parameters(CreateWorkspaceRequest {
            workspace,
            indent_unit,
            settings,
        }): Parameters<CreateWorkspaceRequest>,
    ) -> Result<String, String> {
        let mut workspaces = self.workspaces.write().await;
        if workspaces.contains_key(&workspace) {
            return Err(format!("workspace already exists: {workspace:?}"));
        }
        let style = settings.style(self.shared_fs)?;
        let filter = settings.filter()?;
        let iris = settings.open_iris()?;
        let native = Workspace::native(iris, None);
        native.set_style(style, indent_unit)?;
        native.set_diagnostic_filter(filter);
        native.set_inlay_hints(settings.inlay_hints.unwrap_or_default());
        workspaces.insert(workspace.clone(), Arc::new(Mutex::new(native)));
        Ok(format!("created workspace {workspace:?}"))
    }

    /// Delete a workspace and all its documents by id. Call this when done with a workspace to free
    /// its resources.
    #[tool]
    pub async fn delete_workspace(
        &self,
        Parameters(WorkspaceIdRequest { workspace }): Parameters<WorkspaceIdRequest>,
    ) -> Result<String, String> {
        let mut workspaces = self.workspaces.write().await;
        if workspaces.remove(&workspace).is_none() {
            return Err(format!("no such workspace: {workspace:?}"));
        }
        Ok(format!("deleted workspace {workspace:?}"))
    }

    /// Add .cls/.mac/.int/.inc ObjectScript sources to a workspace, or update one already there.
    /// This only stores the raw text — nothing is parsed or checked here, so it won't report syntax
    /// errors; call check() on the returned `affected` uris to see up-to-date diagnostics. Insert
    /// every related file, not just the one you're editing — cross-class and cross-routine
    /// references (and the errors they can produce) are only resolved against what's in the
    /// workspace.
    #[tool]
    pub async fn insert(
        &self,
        Parameters(InsertRequest { workspace, files }): Parameters<InsertRequest>,
    ) -> Result<Json<InsertResult>, String> {
        let workspace = self.get_workspace(&workspace).await?;
        let mut affected = std::collections::BTreeSet::new();
        for FileToInsert { uri, src } in files {
            affected.extend(match src {
                Some(src) => workspace.open(uri, src),
                None => self.open_from_disk(&workspace, &uri)?,
            });
        }
        affected.retain(|uri| workspace.borrow().doc_cache.contains_key(uri));
        Ok(Json(InsertResult {
            affected: affected.into_iter().collect(),
        }))
    }

    /// Remove a document from a workspace by URI, e.g. after a file is deleted or renamed on disk.
    /// Returns the uris whose cached analysis is now stale — call check() on them to see up-to-date
    /// diagnostics.
    #[tool]
    pub async fn remove(
        &self,
        Parameters(UriRequest { workspace, uri }): Parameters<UriRequest>,
    ) -> Result<Json<InsertResult>, String> {
        let workspace = self.get_workspace(&workspace).await?;
        let mut affected = workspace.close(uri);
        affected.retain(|uri| workspace.borrow().doc_cache.contains_key(uri));
        Ok(Json(InsertResult { affected }))
    }

    /// Run the real ObjectScript parser/type-checker on previously-inserted documents: syntax
    /// errors, undefined variables, class-context violations, argument/type mismatches, and more.
    /// Call this after every edit instead of guessing whether ObjectScript code is correct — it
    /// understands cross-class references that pattern-matching or grepping can't.
    #[tool]
    pub async fn check(
        &self,
        Parameters(UrisRequest { workspace, uris }): Parameters<UrisRequest>,
    ) -> Result<Json<DiagnosticsResult>, String> {
        let workspace = self.get_workspace(&workspace).await?;
        let files = uris
            .into_iter()
            .map(|uri| {
                if !workspace.borrow().doc_cache.contains_key(&uri) {
                    return Err(format!("no such document: {uri:?}"));
                }
                let diagnostics = workspace.diagnostics(uri.clone());
                Ok(FileDiagnostics { uri, diagnostics })
            })
            .collect::<Result<_, _>>()?;
        Ok(Json(DiagnosticsResult { files }))
    }

    /// Get inferred inlay hints (e.g. inferred types) for a range in a previously-inserted document
    /// — use this to see what the checker inferred for an expression instead of guessing its type.
    #[tool]
    pub async fn inlay_hint(
        &self,
        Parameters(InlayHintRequest {
            workspace,
            uri,
            range,
        }): Parameters<InlayHintRequest>,
    ) -> Result<Json<InlayHintsResult>, String> {
        let workspace = self.get_workspace(&workspace).await?;
        Ok(Json(InlayHintsResult {
            hints: workspace.inlay_hint(uri, range),
        }))
    }

    /// Inspect a position in a previously-inserted document: the class member
    /// (property/method/parameter) declared there, if any. Otherwise, the inferred type of the
    /// local variable read there and/or what the macro invocation there expanded to — both together
    /// when both apply. Rendered as markdown. Prefer this over grepping when you need to inspect a
    /// class member or check a variable's inferred type.
    #[tool]
    pub async fn hover(
        &self,
        Parameters(PositionRequest {
            workspace,
            uri,
            position,
        }): Parameters<PositionRequest>,
    ) -> Result<Json<HoverResult>, String> {
        let workspace = self.get_workspace(&workspace).await?;
        Ok(Json(HoverResult {
            hover: workspace.hover(uri, position),
        }))
    }

    /// Go to definition: where the reference at a position is declared: a class in
    /// `##class(Name)`, a member (`x.Foo`, `x.Foo()`, `i%Foo`, `..Foo`) or a label of the same
    /// routine, as a link: the whole declaration (`target_range`) and its name
    /// (`target_selection_range`). Returns no link for what resolves to none: `%New`, a class the
    /// environment gives no uri for, a computed `Goto`, or anything in SQL.
    #[tool]
    pub async fn definition(
        &self,
        Parameters(PositionRequest {
            workspace,
            uri,
            position,
        }): Parameters<PositionRequest>,
    ) -> Result<Json<DefinitionResult>, String> {
        let workspace = self.get_workspace(&workspace).await?;
        Ok(Json(DefinitionResult {
            link: workspace.definition(uri, position),
        }))
    }

    /// Find references: every location across the workspace that refers to whatever's declared or
    /// referenced at a position (the reverse of definition) — call this before renaming or removing
    /// a member/label to see every call site that would break. Includes the declaration site
    /// itself. Works whether `position` is on a call site or on the declaration.
    #[tool]
    pub async fn references(
        &self,
        Parameters(PositionRequest {
            workspace,
            uri,
            position,
        }): Parameters<PositionRequest>,
    ) -> Result<Json<ReferencesResult>, String> {
        let workspace = self.get_workspace(&workspace).await?;
        Ok(Json(ReferencesResult {
            locations: workspace.references(uri, position, true),
        }))
    }

    /// Format a previously-inserted document to the workspace's style (the `style` given to
    /// `create_workspace`), as `ascot format` does: command keywords take the style's spelling, and
    /// a block's braces, its first command and an `Else`, `ElseIf` or `Catch` after it go on a line
    /// of their own or not, where no `Label+offset` can reach; function names, system variables
    /// and a list's commas take the style's spelling and spacing, every line is indented to
    /// its depth, and the other code-shape rules of the style are applied (`Return` for a `Quit`
    /// that leaves a method, one command per line, a block for a brace-less `For`, and so on).
    /// Findings the workspace's `diagnostics` switch off are left as written. The code is
    /// read with its macros expanded, as check() reads it, so
    /// insert the include files first: what a macro generates and a macro call's arguments are
    /// left alone, and so is a body from the first macro that has no definition. Returns the
    /// formatted text, to write to the file and `insert` again, and the edits that produce it.
    /// Fails for a workspace without a style, for a document that doesn't parse — call check() to
    /// see why — and for a routine IRIS generated, which is compiler output.
    #[tool]
    pub async fn format(
        &self,
        Parameters(UriRequest { workspace, uri }): Parameters<UriRequest>,
    ) -> Result<Json<FormatResult>, String> {
        let workspace = self.get_workspace(&workspace).await?;
        let edits = workspace.format(uri.clone());
        let workspace = workspace.borrow();
        let unparsed = || format!("{uri}: does not parse, so nothing is formatted");
        let text = workspace.doc_text(&uri).ok_or_else(|| {
            if workspace.doc_cache.contains_key(&uri) {
                unparsed()
            } else {
                format!("no such document: {uri:?}")
            }
        })?;
        if workspace.generated(&uri) {
            return Err(format!("{uri}: a routine IRIS generated is not formatted"));
        }
        let edits =
            edits.ok_or("the workspace has no style: give create_workspace one to format to")?;
        workspace.ensure_details(&uri).map_err(|_| unparsed())?;
        let text = format::apply(&text, &edits);
        Ok(Json(FormatResult { text, edits }))
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for Server {
    fn get_info(&self) -> ServerConfig {
        let mut instructions = String::from(
            "Real ObjectScript/COS parser and type-checker. Use this instead of guessing at \
             ObjectScript syntax, semantics, or types, or hand-rolling regex/grep checks over \
             .cls/.mac/.int/.inc source — it understands the language's grammar, class \
             hierarchy, and cross-file references, and will catch mistakes a text-level read \
             won't.\n\n\
             Workflow: call create_workspace(workspace) once, insert() every .cls/.mac/.int/.inc \
             file relevant to the task (not just the one being edited — undefined-reference and \
             type errors depend on the whole workspace), then call check(uris) after every edit \
             to catch syntax errors, undefined variables, class-context violations, and type \
             mismatches before treating the code as correct. Use hover instead of grepping to \
             look up a class member's definition. With a `style`, format(uri) returns a document \
             rewritten to it. Call delete_workspace when done.",
        );
        if self.shared_fs {
            instructions.push_str(
                "\n\nThis server shares your file system: insert() a file:// uri with no `src` to \
                 read the file, or a directory's to load every file under it.",
            );
        }
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_instructions(instructions)
            .with_server_info(Implementation::new("ascot", env!("CARGO_PKG_VERSION")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, from_value, json};

    fn request<T: serde::de::DeserializeOwned>(json: Value) -> Parameters<T> {
        Parameters(from_value(json).unwrap())
    }

    #[tokio::test]
    async fn format_adds_no_line_without_the_styles_indentation() {
        let server = Server::new(false);
        let style = json!({"command": {"case": "pascal"}, "openBrace": {"newlineAfter": true}});
        let create = json!({"workspace": "w", "iris": "none", "style": style});
        server.create_workspace(request(create)).await.unwrap();
        let file = json!({"uri": "T.mac", "src": "ROUTINE T\nTest() {\n if 1 { Write 1 }\n}\n"});
        let insert = json!({"workspace": "w", "files": [file]});
        server.insert(request(insert)).await.unwrap();
        let format = json!({"workspace": "w", "uri": "T.mac"});
        let Json(formatted) = server.format(request(format)).await.unwrap();
        assert_eq!(
            formatted.text,
            "ROUTINE T\nTest() {\n If 1 { Write 1 }\n}\n"
        );
        assert_eq!(formatted.edits.len(), 1);
    }

    #[test]
    fn the_server_names_itself_and_its_version() {
        let info = Server::new(false).get_info().server_info;
        assert_eq!(
            (info.name.as_str(), info.version.as_str()),
            ("ascot", env!("CARGO_PKG_VERSION"))
        );
    }
}
