//! The LSP front end (`ascot lsp`): a stdio Language Server Protocol server over one `Workspace`.
//!
//! Translates between `lsp-types` and `bindings.rs` types and maps each request to a `Workspace`
//! method: `didOpen`/`didChange` re-run `open` and republish diagnostics; hover, definition,
//! references, document/workspace symbols and inlay hints call their namesakes. Only
//! `.cls`/`.mac`/`.int`/`.inc` documents are tracked. This is what the Claude Code `ascot-lsp`
//! plugin (`bindings/claude-lsp-plugin`) launches. The InterSystems Language Server does not use
//! it; it embeds the wasm build instead (see `bindings.rs`).

use std::{cell::RefCell, path::PathBuf};

use lsp_server::{Connection, ErrorCode, Message, Notification, Request, RequestId, Response};
use lsp_types::{
    CodeAction as LspCodeAction, CodeActionKind, CodeActionOptions, CodeActionOrCommand,
    CodeActionParams, CodeActionProviderCapability, DocumentFormattingParams,
    TextEdit as LspTextEdit, WorkspaceEdit as LspWorkspaceEdit,
};
use lsp_types::{
    CodeDescription, Diagnostic as LspDiagnostic,
    DiagnosticRelatedInformation as LspDiagnosticRelatedInformation,
    DiagnosticSeverity as LspDiagnosticSeverity, DidChangeConfigurationParams,
    DidChangeTextDocumentParams, DidOpenTextDocumentParams, DocumentSymbol as LspDocumentSymbol,
    DocumentSymbolParams, GotoDefinitionParams, GotoDefinitionResponse, Hover, HoverContents,
    HoverParams, HoverProviderCapability, InlayHint as LspInlayHint,
    InlayHintLabel as LspInlayHintLabel, InlayHintParams, Location as LspLocation, LocationLink,
    MarkupContent, MarkupKind, MessageType, NumberOrString, OneOf, Position as LspPosition,
    PublishDiagnosticsParams, Range as LspRange, ReferenceParams, ServerCapabilities,
    ShowMessageParams, SymbolInformation, SymbolKind as LspSymbolKind, SymbolTag,
    TextDocumentSyncCapability, TextDocumentSyncKind, Uri, WorkspaceSymbolParams,
};

use crate::{
    Workspace,
    bindings::{
        Diagnostic, DiagnosticSeverity, DiagnosticTag, GuestWorkspace, InlayHint, Location,
        Position, Range, SymbolInfo, SymbolKind, TextEdit,
    },
    settings::Settings,
};

type Fallible<T = ()> = Result<T, Box<dyn std::error::Error + Sync + Send>>;

/// `settings` are the command line's; the client's `initializationOptions` override them, and a
/// `workspace/didChangeConfiguration` changes them while the server runs. `shared_fs` says the
/// client's `file:` uris are the server's own disk; otherwise the server knows the documents the
/// client opens.
pub fn run(settings: Settings, shared_fs: bool) -> Fallible {
    let (connection, io_threads) = Connection::stdio();
    serve(&connection, settings, shared_fs)?;
    // `io_threads`'s writer only stops once every `Sender<Message>` clone is dropped — including
    // `connection`'s own, so it must go out of scope before we can join.
    drop(connection);
    io_threads.join()?;
    Ok(())
}

struct Server {
    workspace: Workspace,
    // In force, completing a partial change; the namespace outlives a change of `iris` only while
    // that stays a live instance.
    settings: RefCell<Settings>,
    shared_fs: bool,
    // The client declared `textDocument.definition.linkSupport`: a definition is a `LocationLink`.
    definition_links: bool,
}

fn serve(connection: &Connection, mut settings: Settings, shared_fs: bool) -> Fallible {
    let capabilities = ServerCapabilities {
        text_document_sync: Some(TextDocumentSyncCapability::Kind(TextDocumentSyncKind::FULL)),
        inlay_hint_provider: Some(OneOf::Left(true)),
        definition_provider: Some(OneOf::Left(true)),
        references_provider: Some(OneOf::Left(true)),
        hover_provider: Some(HoverProviderCapability::Simple(true)),
        document_symbol_provider: Some(OneOf::Left(true)),
        workspace_symbol_provider: Some(OneOf::Left(true)),
        document_formatting_provider: Some(OneOf::Left(true)),
        code_action_provider: Some(CodeActionProviderCapability::Options(CodeActionOptions {
            code_action_kinds: Some(vec![CodeActionKind::QUICKFIX]),
            ..Default::default()
        })),
        ..Default::default()
    };
    let (id, params) = connection.initialize_start()?;
    let server_info = serde_json::json!({"name": "ascot", "version": env!("CARGO_PKG_VERSION")});
    let result = serde_json::json!({"capabilities": capabilities, "serverInfo": server_info});
    connection.initialize_finish(id, result)?;
    let options = params["initializationOptions"].clone();
    if !options.is_null() {
        match serde_json::from_value(options) {
            Ok(options) => settings = settings.overlay(options),
            Err(err) => show_error(connection, format!("initializationOptions: {err}"))?,
        }
    }
    let iris = match settings.open_iris() {
        Err(err) if settings.iris().is_some() || settings.iris_namespace().is_some() => {
            show_error(connection, err)?;
            (settings.iris, settings.iris_namespace) = (None, None);
            applied(connection, settings.open_iris())?
        }
        iris => applied(connection, iris)?,
    };
    let style = applied(connection, settings.style(shared_fs))?;
    let filter = applied(connection, settings.filter())?;
    let workspace = Workspace::native(iris, style);
    workspace.set_diagnostic_filter(filter);
    workspace.set_inlay_hints(settings.inlay_hints.unwrap_or_default());
    // Insert every `.cls`/`.mac`/`.int`/`.inc` file under the workspace root up front, so
    // cross-file references (`##class(...)`, `#include`) resolve correctly from the start —
    // otherwise a file that's opened on its own, without whatever it `#include`s also being
    // open, gets a real parse error instead of a diagnostic (the unresolved `#include` is left
    // as literal text in the expansion). This only runs once, at startup — a file added to the
    // workspace afterward needs to be opened individually to be picked up.
    if shared_fs {
        for root in workspace_roots(&params) {
            workspace.open_directory(&root);
        }
    }
    let definition_links = params["capabilities"]["textDocument"]["definition"]["linkSupport"]
        .as_bool()
        .unwrap_or(false);
    let server = Server {
        workspace,
        settings: RefCell::new(settings),
        shared_fs,
        definition_links,
    };
    main_loop(connection, &server)
}

// A setting that can't be applied is reported and left as it was, here as its default.
fn applied<T: Default>(connection: &Connection, result: Result<T, String>) -> Fallible<T> {
    result.or_else(|err| show_error(connection, err).map(|()| T::default()))
}

fn show_error(connection: &Connection, message: String) -> Fallible {
    let params = ShowMessageParams {
        typ: MessageType::ERROR,
        message,
    };
    let notification = Notification::new("window/showMessage".to_string(), params);
    Ok(connection.sender.send(notification.into())?)
}

// Every workspace root the client told us about — `workspaceFolders` (current) and `rootUri`
// (deprecated, but some clients only send this).
fn workspace_roots(params: &serde_json::Value) -> Vec<PathBuf> {
    let folders = params["workspaceFolders"].as_array();
    let mut roots: Vec<PathBuf> = (folders.into_iter().flatten())
        .filter_map(|folder| uri_to_path(folder["uri"].as_str()?))
        .collect();
    if roots.is_empty() {
        roots.extend(params["rootUri"].as_str().and_then(uri_to_path));
    }
    roots
}

// `to_file_path` does not check the scheme: it gives `git:/dir/Foo.cls` the path `/dir/Foo.cls`.
fn uri_to_path(uri: &str) -> Option<PathBuf> {
    let url = url::Url::parse(uri).ok()?;
    url.to_file_path().ok().filter(|_| url.scheme() == "file")
}

// The workspace key for a document the client names. Clients spell `file:` uris differently
// from `url::Url::from_file_path` (VS Code sends `file:///c%3A/...` for `C:\...`), which is how
// the startup scan keys the same file -- so route every client uri through the path and back,
// and the two spellings meet. Anything that isn't a file path is used as-is.
fn workspace_key(uri: &Uri) -> String {
    uri_to_path(uri.as_str())
        .and_then(|path| url::Url::from_file_path(path).ok())
        .map(|url| url.to_string())
        .unwrap_or_else(|| uri.as_str().to_string())
}

fn main_loop(connection: &Connection, server: &Server) -> Fallible {
    for msg in &connection.receiver {
        match msg {
            Message::Request(req) => {
                if connection.handle_shutdown(&req)? {
                    return Ok(());
                }
                let response = handle_request(server, req);
                connection.sender.send(Message::Response(response))?;
            }
            Message::Notification(not) => handle_notification(connection, server, not)?,
            Message::Response(_) => {}
        }
    }
    Ok(())
}

fn handle_request(server: &Server, req: Request) -> Response {
    let workspace = &server.workspace;
    match req.method.as_str() {
        "textDocument/inlayHint" => respond(req.id, req.params, |params: InlayHintParams| {
            let uri = workspace_key(&params.text_document.uri);
            workspace
                .inlay_hint(uri, params.range.into())
                .into_iter()
                .map(to_lsp_inlay_hint)
                .collect::<Vec<_>>()
        }),
        "textDocument/definition" => respond(req.id, req.params, |params: GotoDefinitionParams| {
            let text_document_position = params.text_document_position_params;
            let uri = workspace_key(&text_document_position.text_document.uri);
            let position = text_document_position.position.into();
            let link = workspace.definition(uri, position)?;
            let target_uri = to_lsp_uri(&link.target_uri)?;
            Some(if server.definition_links {
                GotoDefinitionResponse::Link(vec![LocationLink {
                    origin_selection_range: link.origin_selection_range.map(to_lsp_range),
                    target_uri,
                    target_range: to_lsp_range(link.target_range),
                    target_selection_range: to_lsp_range(link.target_selection_range),
                }])
            } else {
                GotoDefinitionResponse::Scalar(LspLocation {
                    uri: target_uri,
                    range: to_lsp_range(link.target_selection_range),
                })
            })
        }),
        "textDocument/references" => respond(req.id, req.params, |params: ReferenceParams| {
            let text_document_position = params.text_document_position;
            let uri = workspace_key(&text_document_position.text_document.uri);
            let position = text_document_position.position.into();
            workspace
                .references(uri, position, params.context.include_declaration)
                .into_iter()
                .filter_map(to_lsp_location)
                .collect::<Vec<_>>()
        }),
        "textDocument/hover" => respond(req.id, req.params, |params: HoverParams| {
            let text_document_position = params.text_document_position_params;
            let uri = workspace_key(&text_document_position.text_document.uri);
            let position = text_document_position.position.into();
            let value = workspace.hover(uri, position)?;
            Some(Hover {
                contents: HoverContents::Markup(MarkupContent {
                    kind: MarkupKind::Markdown,
                    value,
                }),
                range: None,
            })
        }),
        "textDocument/formatting" => {
            respond(req.id, req.params, |params: DocumentFormattingParams| {
                let uri = workspace_key(&params.text_document.uri);
                let edits = workspace.format(uri)?;
                Some(edits.into_iter().map(to_lsp_text_edit).collect::<Vec<_>>())
            })
        }
        "textDocument/codeAction" => respond(req.id, req.params, |params: CodeActionParams| {
            let uri = workspace_key(&params.text_document.uri);
            workspace
                .code_actions(uri, params.range.into())
                .into_iter()
                .map(|action| {
                    let changes = action.edit.map(|edit| {
                        edit.changes
                            .into_iter()
                            .filter_map(|(uri, edits)| {
                                let edits = edits.into_iter().map(to_lsp_text_edit).collect();
                                Some((to_lsp_uri(&uri)?, edits))
                            })
                            .collect()
                    });
                    CodeActionOrCommand::CodeAction(LspCodeAction {
                        title: action.title,
                        kind: action.kind.map(CodeActionKind::from),
                        diagnostics: Some(
                            action
                                .diagnostics
                                .into_iter()
                                .map(to_lsp_diagnostic)
                                .collect(),
                        ),
                        edit: changes.map(|changes| LspWorkspaceEdit {
                            changes: Some(changes),
                            ..Default::default()
                        }),
                        ..Default::default()
                    })
                })
                .collect::<Vec<_>>()
        }),
        "textDocument/documentSymbol" => {
            respond(req.id, req.params, |params: DocumentSymbolParams| {
                let uri = workspace_key(&params.text_document.uri);
                let document_symbol = workspace.document_symbol(uri)?;
                let children = document_symbol
                    .members
                    .iter()
                    .map(to_lsp_document_symbol)
                    .collect();
                Some(vec![LspDocumentSymbol {
                    children: Some(children),
                    ..to_lsp_document_symbol(&document_symbol.root)
                }])
            })
        }
        "workspace/symbol" => respond(req.id, req.params, |params: WorkspaceSymbolParams| {
            workspace
                .workspace_symbol(params.query)
                .into_iter()
                .filter_map(|symbol| {
                    Some(SymbolInformation {
                        name: symbol.name,
                        kind: to_lsp_symbol_kind(symbol.kind),
                        tags: symbol.deprecated.then(|| vec![SymbolTag::DEPRECATED]),
                        #[allow(deprecated)]
                        deprecated: None,
                        location: to_lsp_location(symbol.location)?,
                        container_name: symbol.container_name,
                    })
                })
                .collect::<Vec<_>>()
        }),
        _ => Response::new_err(
            req.id,
            ErrorCode::MethodNotFound as i32,
            format!("unsupported method: {}", req.method),
        ),
    }
}

// Deserializes `params` as `P`, runs `f`, and wraps whatever it returns (including `None`, which
// serializes to `null` — the correct "no result" response for e.g. an unresolved definition) as
// a successful response. A deserialization failure becomes a `InvalidParams` error response.
fn respond<P: serde::de::DeserializeOwned, R: serde::Serialize>(
    id: RequestId,
    params: serde_json::Value,
    f: impl FnOnce(P) -> R,
) -> Response {
    match serde_json::from_value::<P>(params) {
        Ok(params) => Response::new_ok(id, f(params)),
        Err(err) => Response::new_err(id, ErrorCode::InvalidParams as i32, err.to_string()),
    }
}

// A notification's params, or `None` once a note of what didn't deserialize went to stderr: unlike
// a request, a notification has no response to carry the error, and the server goes on.
fn params<P: serde::de::DeserializeOwned>(method: &str, params: serde_json::Value) -> Option<P> {
    serde_json::from_value(params)
        .map_err(|err| eprintln!("ascot lsp: {method} ignored: {err}"))
        .ok()
}

fn handle_notification(connection: &Connection, server: &Server, not: Notification) -> Fallible {
    let workspace = &server.workspace;
    let Notification {
        method,
        params: raw,
    } = not;
    match method.as_str() {
        "textDocument/didOpen" => {
            let Some(params) = params::<DidOpenTextDocumentParams>(&method, raw) else {
                return Ok(());
            };
            let uri = workspace_key(&params.text_document.uri);
            let affected = workspace.open(uri, params.text_document.text);
            publish_all(connection, workspace, affected)?;
        }
        "textDocument/didChange" => {
            let Some(params) = params::<DidChangeTextDocumentParams>(&method, raw) else {
                return Ok(());
            };
            let uri = workspace_key(&params.text_document.uri);
            // Whole-document sync: the (only) content change is the full new text.
            if let Some(change) = params.content_changes.into_iter().last() {
                let affected = workspace.open(uri, change.text);
                publish_all(connection, workspace, affected)?;
            }
        }
        // Leave the document in the workspace on close — other still-open files may reference
        // it, and a close isn't a delete (there's no watched-files support to tell those apart).
        "textDocument/didClose" => {}
        "workspace/didChangeConfiguration" => {
            let Some(params) = params::<DidChangeConfigurationParams>(&method, raw) else {
                return Ok(());
            };
            // `null` settings announce a change for the server to pull; ascot takes them pushed,
            // so nothing has changed for it.
            if params.settings.is_null() {
                return Ok(());
            }
            match serde_json::from_value::<Settings>(params.settings) {
                Ok(changes) => reconfigure(connection, server, changes)?,
                Err(err) => show_error(connection, format!("settings: {err}"))?,
            }
        }
        _ => {}
    }
    Ok(())
}

// Each setting given is applied and the documents it stales republished; one that can't be is
// reported and left as it was. A new environment keeps the documents: they are checked again, not
// read again.
fn reconfigure(connection: &Connection, server: &Server, changes: Settings) -> Fallible {
    let workspace = &server.workspace;
    if changes.has_style() {
        match (changes.style(server.shared_fs)).and_then(|style| workspace.set_style(style, None)) {
            Ok(stale) => {
                server.settings.borrow_mut().style = changes.style.clone();
                publish_all(connection, workspace, stale)?;
            }
            Err(err) => show_error(connection, err)?,
        }
    }
    if let Some(options) = changes.inlay_hints {
        server.settings.borrow_mut().inlay_hints = Some(options);
        publish_all(connection, workspace, workspace.set_inlay_hints(options))?;
    }
    if changes.has_diagnostics() {
        match changes.filter() {
            Ok(filter) => {
                server.settings.borrow_mut().diagnostics = changes.diagnostics.clone();
                workspace.set_diagnostic_filter(filter);
                publish_all(connection, workspace, workspace.uris())?;
            }
            Err(err) => show_error(connection, err)?,
        }
    }
    if changes.iris().is_some() || changes.iris_namespace().is_some() {
        let settings = server.settings.borrow().clone().overlay(Settings {
            iris: changes.iris,
            iris_namespace: changes.iris_namespace,
            ..Default::default()
        });
        match settings.open_iris() {
            Ok(iris) => {
                *server.settings.borrow_mut() = settings;
                publish_all(connection, workspace, workspace.set_iris(iris))?;
            }
            Err(err) => show_error(connection, err)?,
        }
    }
    Ok(())
}

fn publish_all(connection: &Connection, workspace: &Workspace, uris: Vec<String>) -> Fallible {
    for uri in uris {
        let Some(lsp_uri) = to_lsp_uri(&uri) else {
            continue;
        };
        let diagnostics = workspace
            .diagnostics(uri)
            .into_iter()
            .map(to_lsp_diagnostic)
            .collect();
        let params = PublishDiagnosticsParams::new(lsp_uri, diagnostics, None);
        let notification = Notification::new("textDocument/publishDiagnostics".to_string(), params);
        connection.sender.send(notification.into())?;
    }
    Ok(())
}

fn to_lsp_position(position: Position) -> LspPosition {
    LspPosition::new(position.line, position.character)
}

fn to_lsp_range(range: Range) -> LspRange {
    LspRange::new(to_lsp_position(range.start), to_lsp_position(range.end))
}

// `url` leaves `[`, `]`, `^` and `|` in a file path as they are, and `Uri` refuses them.
fn to_lsp_uri(key: &str) -> Option<Uri> {
    key.parse().ok().or_else(|| {
        let escaped = key.replace('[', "%5B").replace(']', "%5D");
        escaped.replace('^', "%5E").replace('|', "%7C").parse().ok()
    })
}

fn to_lsp_location(location: Location) -> Option<LspLocation> {
    let uri = to_lsp_uri(&location.uri)?;
    Some(LspLocation::new(uri, to_lsp_range(location.range)))
}

fn to_lsp_text_edit(edit: TextEdit) -> LspTextEdit {
    LspTextEdit::new(to_lsp_range(edit.range), edit.new_text)
}

fn to_lsp_document_symbol(info: &SymbolInfo) -> LspDocumentSymbol {
    #[allow(deprecated)]
    LspDocumentSymbol {
        name: info.name.clone(),
        detail: None,
        kind: to_lsp_symbol_kind(info.kind),
        tags: info.deprecated.then(|| vec![SymbolTag::DEPRECATED]),
        deprecated: None,
        range: to_lsp_range(info.range),
        selection_range: to_lsp_range(info.selection_range),
        children: None,
    }
}

fn to_lsp_symbol_kind(kind: SymbolKind) -> LspSymbolKind {
    match kind {
        SymbolKind::Class => LspSymbolKind::CLASS,
        SymbolKind::Module => LspSymbolKind::MODULE,
        SymbolKind::Method => LspSymbolKind::METHOD,
        SymbolKind::Property => LspSymbolKind::PROPERTY,
        SymbolKind::Interface => LspSymbolKind::INTERFACE,
        SymbolKind::Function => LspSymbolKind::FUNCTION,
        SymbolKind::Constant => LspSymbolKind::CONSTANT,
        SymbolKind::Array => LspSymbolKind::ARRAY,
        SymbolKind::Object => LspSymbolKind::OBJECT,
        SymbolKind::Key => LspSymbolKind::KEY,
        SymbolKind::Struct => LspSymbolKind::STRUCT,
        SymbolKind::Event => LspSymbolKind::EVENT,
    }
}

impl From<LspPosition> for Position {
    fn from(position: LspPosition) -> Self {
        Self {
            line: position.line,
            character: position.character,
        }
    }
}

impl From<LspRange> for Range {
    fn from(range: LspRange) -> Self {
        Self {
            start: range.start.into(),
            end: range.end.into(),
        }
    }
}

fn to_lsp_inlay_hint(hint: InlayHint) -> LspInlayHint {
    LspInlayHint {
        position: to_lsp_position(hint.position),
        label: LspInlayHintLabel::LabelParts(
            (hint.label.into_iter())
                .map(|part| lsp_types::InlayHintLabelPart {
                    value: part.value,
                    location: part.location.and_then(to_lsp_location),
                    ..Default::default()
                })
                .collect(),
        ),
        kind: None,
        text_edits: None,
        tooltip: None,
        padding_left: Some(hint.padding_left),
        padding_right: Some(hint.padding_right),
        data: None,
    }
}

fn to_lsp_diagnostic(diagnostic: Diagnostic) -> LspDiagnostic {
    let related_information = diagnostic
        .related_information
        .into_iter()
        .filter_map(|info| {
            Some(LspDiagnosticRelatedInformation {
                location: to_lsp_location(info.location)?,
                message: info.message,
            })
        })
        .collect::<Vec<_>>();
    LspDiagnostic {
        range: to_lsp_range(diagnostic.range),
        severity: Some(match diagnostic.severity {
            DiagnosticSeverity::Error => LspDiagnosticSeverity::ERROR,
            DiagnosticSeverity::Warning => LspDiagnosticSeverity::WARNING,
            DiagnosticSeverity::Information => LspDiagnosticSeverity::INFORMATION,
            DiagnosticSeverity::Hint => LspDiagnosticSeverity::HINT,
        }),
        code: Some(NumberOrString::String(diagnostic.code)),
        code_description: diagnostic
            .code_description
            .parse()
            .ok()
            .map(|href| CodeDescription { href }),
        source: Some("ascot".to_string()),
        message: diagnostic.message,
        related_information: (!related_information.is_empty()).then_some(related_information),
        tags: (!diagnostic.tags.is_empty()).then(|| {
            let tag = |tag| match tag {
                DiagnosticTag::Unnecessary => lsp_types::DiagnosticTag::UNNECESSARY,
                DiagnosticTag::Deprecated => lsp_types::DiagnosticTag::DEPRECATED,
            };
            diagnostic.tags.into_iter().map(tag).collect()
        }),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    // Drives `serve` over an in-memory connection: `initialize` with `capabilities` and `options`,
    // then `messages`; returns what the server sent up to its `shutdown` answer.
    fn session(capabilities: Value, options: Value, messages: Vec<Message>) -> Vec<Message> {
        let (server, client) = Connection::memory();
        let served = std::thread::spawn(move || serve(&server, Settings::default(), false));
        let send = |message: Message| client.sender.send(message).unwrap();
        let initialize = json!({
            "capabilities": capabilities,
            "initializationOptions": options,
            "rootUri": "isfs://host:namespace/",
        });
        send(Request::new(1.into(), "initialize".into(), initialize).into());
        client.receiver.recv().unwrap();
        send(notification("initialized", json!({})));
        messages.into_iter().for_each(&send);
        send(Request::new(2.into(), "shutdown".into(), Value::Null).into());
        let mut sent = vec![];
        loop {
            match client.receiver.recv().unwrap() {
                Message::Response(response) if response.id == 2.into() => break,
                message => sent.push(message),
            }
        }
        send(notification("exit", Value::Null));
        served.join().unwrap().unwrap();
        sent
    }

    #[test]
    fn initialize_names_the_server_and_its_version() {
        let (server, client) = Connection::memory();
        let served = std::thread::spawn(move || serve(&server, Settings::default(), false));
        let send = |message: Message| client.sender.send(message).unwrap();
        let initialize = json!({"capabilities": {}, "initializationOptions": {"iris": "none"}});
        send(Request::new(1.into(), "initialize".into(), initialize).into());
        let Message::Response(answer) = client.receiver.recv().unwrap() else {
            panic!("no answer to initialize");
        };
        assert_eq!(
            answer.response_result.unwrap()["serverInfo"],
            json!({"name": "ascot", "version": env!("CARGO_PKG_VERSION")})
        );
        send(notification("initialized", json!({})));
        send(Request::new(2.into(), "shutdown".into(), Value::Null).into());
        send(notification("exit", Value::Null));
        served.join().unwrap().unwrap();
    }

    fn notification(method: &str, params: Value) -> Message {
        Notification::new(method.into(), params).into()
    }

    // `method`'s notifications among `sent`, as their params.
    fn sent_as(sent: &[Message], method: &str) -> Vec<Value> {
        sent.iter()
            .filter_map(|message| match message {
                Message::Notification(sent) if sent.method == method => Some(sent.params.clone()),
                _ => None,
            })
            .collect()
    }

    #[cfg(feature = "network")]
    #[test]
    fn settings_arrive_with_initialize_and_change_with_the_configuration() {
        let uri = "file:///t/%5B%5D%5E%7C/T.mac";
        let text = "ROUTINE T\nTest() {\n Write ##class(%File).Exists(x)\n}\n";
        let document =
            json!({"uri": uri, "languageId": "objectscript", "version": 1, "text": text});
        let sent = session(
            json!({}),
            json!({"iris": "/no/such/app.decls", "diagnostics": "off:A7095"}),
            vec![
                notification("textDocument/didOpen", json!({"textDocument": document})),
                notification(
                    "workspace/didChangeConfiguration",
                    json!({"settings": {"diagnostics": ["on:all"]}}),
                ),
            ],
        );
        // An `iris` that can't be opened is reported and left at its default, where `%File` is.
        assert_eq!(sent_as(&sent, "window/showMessage").len(), 1, "{sent:?}");
        let codes: Vec<Vec<Value>> = sent_as(&sent, "textDocument/publishDiagnostics")
            .iter()
            .map(|params| {
                assert_eq!(params["uri"], uri);
                params["diagnostics"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|diagnostic| diagnostic["code"].clone())
                    .collect()
            })
            .collect();
        assert_eq!(codes, [vec![], vec![json!("A7095")]]);
    }

    #[test]
    fn a_notification_with_unexpected_params_is_ignored_and_the_server_goes_on() {
        let uri = "file:///t/T.mac";
        let text = "ROUTINE T\nTest() {\n Write x\n}\n";
        let document =
            json!({"uri": uri, "languageId": "objectscript", "version": 1, "text": text});
        let sent = session(
            json!({}),
            json!({"iris": "none"}),
            vec![
                notification("workspace/didChangeConfiguration", json!({})),
                notification(
                    "workspace/didChangeConfiguration",
                    json!({"settings": null}),
                ),
                notification("textDocument/didOpen", json!({"textDocument": document})),
            ],
        );
        assert!(sent_as(&sent, "window/showMessage").is_empty(), "{sent:?}");
        assert_eq!(sent_as(&sent, "textDocument/publishDiagnostics").len(), 1);
    }

    // A client that declared `linkSupport` is given the whole declaration to reveal and the name
    // to select; any other, the name.
    #[test]
    fn a_definition_is_a_link_for_a_client_that_takes_one() {
        let uri = "file:///t/%5B%5D%5E%7C/T.cls";
        let text = "Class T {\nClassMethod A() {\n Do ..B()\n}\nClassMethod B() {\n}\n}\n";
        let definition = |capabilities: Value| {
            let document =
                json!({"uri": uri, "languageId": "objectscript", "version": 1, "text": text});
            let request =
                json!({"textDocument": {"uri": uri}, "position": {"line": 2, "character": 7}});
            let sent = session(
                capabilities,
                json!({"iris": "none"}),
                vec![
                    notification("textDocument/didOpen", json!({"textDocument": document})),
                    Request::new(3.into(), "textDocument/definition".into(), request).into(),
                ],
            );
            sent.iter()
                .find_map(|message| match message {
                    Message::Response(response) if response.id == 3.into() => {
                        response.response_result.clone().ok()
                    }
                    _ => None,
                })
                .unwrap()
        };
        let range = |start: (u32, u32), end: (u32, u32)| {
            json!({
                "start": {"line": start.0, "character": start.1},
                "end": {"line": end.0, "character": end.1},
            })
        };
        assert_eq!(
            definition(json!({})),
            json!({"uri": uri, "range": range((4, 12), (4, 13))})
        );
        assert_eq!(
            definition(json!({"textDocument": {"definition": {"linkSupport": true}}})),
            json!([{
                "originSelectionRange": range((2, 6), (2, 7)),
                "targetUri": uri,
                "targetRange": range((4, 0), (5, 1)),
                "targetSelectionRange": range((4, 12), (4, 13)),
            }])
        );
    }

    #[test]
    fn a_style_path_is_refused_without_a_shared_file_system() {
        let sent = session(
            json!({}),
            json!({"iris": "none", "style": "/no/such/style.json"}),
            vec![],
        );
        let shown = sent_as(&sent, "window/showMessage");
        assert_eq!(shown.len(), 1, "{shown:?}");
        assert!(
            shown[0]["message"]
                .as_str()
                .unwrap()
                .contains("--shared-fs")
        );
    }

    #[test]
    fn a_refused_style_is_shown_and_the_style_in_force_stays() {
        let uri = "file:///t/T.mac";
        let text = "ROUTINE T\nTest() {\n w 1\n}\n";
        let document =
            json!({"uri": uri, "languageId": "objectscript", "version": 1, "text": text});
        let sent = session(
            json!({}),
            json!({"iris": "none", "style": {"command": {"form": "long"}}}),
            vec![
                notification(
                    "workspace/didChangeConfiguration",
                    json!({"settings": {"style": {"version": "0.3.0"}}}),
                ),
                notification("textDocument/didOpen", json!({"textDocument": document})),
            ],
        );
        let shown = sent_as(&sent, "window/showMessage");
        assert_eq!(shown.len(), 1, "{shown:?}");
        assert_eq!(
            shown[0]["message"],
            r#"style: this style is format "0.3.0"; this ascot reads "0.1.0""#
        );
        let published = sent_as(&sent, "textDocument/publishDiagnostics");
        assert_eq!(published[0]["diagnostics"][0]["code"], "S2839");
    }

    // The style alone indents a line a fix adds: the request's tab size is not read.
    #[test]
    fn formatting_adds_no_line_without_the_styles_indentation() {
        let uri = "file:///t/T.mac";
        let text = "ROUTINE T\nTest() {\n if 1 { Write 1 }\n}\n";
        let document =
            json!({"uri": uri, "languageId": "objectscript", "version": 1, "text": text});
        let options = json!({"tabSize": 8, "insertSpaces": true});
        let request = json!({"textDocument": {"uri": uri}, "options": options});
        let style = json!({"command": {"case": "pascal"}, "openBrace": {"newlineAfter": true}});
        let sent = session(
            json!({}),
            json!({"iris": "none", "style": style}),
            vec![
                notification("textDocument/didOpen", json!({"textDocument": document})),
                Request::new(3.into(), "textDocument/formatting".into(), request).into(),
            ],
        );
        let edits = sent.iter().find_map(|message| match message {
            Message::Response(response) if response.id == 3.into() => {
                response.response_result.clone().ok()
            }
            _ => None,
        });
        let keyword =
            json!({"start": {"line": 2, "character": 1}, "end": {"line": 2, "character": 3}});
        assert_eq!(edits, Some(json!([{"range": keyword, "newText": "If"}])));
    }

    #[test]
    fn client_and_scan_spellings_of_a_file_uri_share_one_key() {
        let client: Uri = "file:///c%3A/dir/Foo.cls".parse().unwrap();
        let scan = url::Url::from_file_path(uri_to_path(client.as_str()).unwrap()).unwrap();
        assert_eq!(workspace_key(&client), scan.to_string());
        assert!(!workspace_key(&client).contains("%3A"));
    }

    #[test]
    fn a_diagnostic_keeps_its_code_and_documentation_link() {
        let range = crate::bindings::Range::default();
        let diagnostic = Diagnostic {
            message: "m".into(),
            range,
            related_information: vec![],
            severity: DiagnosticSeverity::Error,
            code: "A1234".into(),
            code_description: "https://docs.rs/ascot".into(),
            tags: vec![],
        };
        let lsp = to_lsp_diagnostic(diagnostic);
        assert_eq!(lsp.code, Some(NumberOrString::String("A1234".into())));
        assert_eq!(
            lsp.code_description.unwrap().href.as_str(),
            "https://docs.rs/ascot"
        );
    }

    #[test]
    fn a_non_file_uri_is_its_own_key() {
        let uri: Uri = "untitled:Untitled-1".parse().unwrap();
        assert_eq!(workspace_key(&uri), "untitled:Untitled-1");
        let uri: Uri = "git:/dir/Foo.cls?ref".parse().unwrap();
        assert_eq!(workspace_key(&uri), "git:/dir/Foo.cls?ref");
    }
}
