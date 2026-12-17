//! The `ascot` command-line binary: argument parsing (with `clap`) and the `analyze`, `declare`,
//! `diagnostics`, `mcp` and `lsp` subcommands documented in README.md.
//!
//! A thin shell over the library in `lib.rs`. It walks directories for `.cls`/`.mac`/`.int`/`.inc`
//! files, loads them into one `Workspace` and prints its diagnostics (`analyze*`), or hands the
//! process over to `lsp.rs`/`mcp.rs` for the server modes. `--iris` connections are built with
//! `iris.rs`. None of this is part of the wasm/JS build (see `bindings.rs`).

use ascot::Workspace;
use ascot::bindings::GuestWorkspace;
use ascot::bindings::Style;
use ascot::diagnostic_filter::Filter;
use ascot::report::{DiagnosticsResult, FileDiagnostics};
#[cfg(feature = "lsp")]
use ascot::settings::{Diagnostics, IrisSetting, Settings, StyleSetting};
use ascot::style;
use std::fs;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::exit;
#[cfg(feature = "declare")]
use std::time::Instant;
#[cfg(feature = "lsp")]
use tygr::Print;

use ascot::IrisContext;
#[cfg(feature = "declare")]
use ascot::{DocKind, RawAtelier};
use clap::{Args, Parser, Subcommand, ValueEnum};

/// A type checker and code intelligence engine for InterSystems ObjectScript.
#[derive(Parser)]
#[command(
    version,
    arg_required_else_help = true,
    after_help = "More: https://github.com/intersystems-community/ascot#usage"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Check every .cls/.mac/.int/.inc file under the given paths
    ///
    /// Loads every .cls/.mac/.int/.inc file under each path into one workspace and prints the
    /// diagnostics of all of them. With --root, the workspace is every file under that directory
    /// instead, so cross-file references resolve, and the paths choose whose diagnostics are
    /// printed; one outside the root is skipped with a warning. Exits non-zero if any error or
    /// warning was found, or if a path doesn't exist or a file or directory can't be read; hints
    /// don't affect the exit code. For example:
    /// `ascot analyze --iris http://user:password@localhost:8080/iris --iris-namespace USER src/`.
    Analyze {
        #[command(flatten)]
        iris: IrisArgs,
        #[command(flatten)]
        style: StyleArgs,
        #[command(flatten)]
        filter: FilterArgs,
        /// How to print the diagnostics
        ///
        /// - `text`: one line per diagnostic, for reading.
        ///
        /// - `lsp`: JSON, the diagnostics of each file as the MCP `check` tool returns them:
        ///   LSP-like records (range, severity, code, message, related information) in the WIT
        ///   `diagnostic` record's spelling.
        ///
        /// - `sarif`: SARIF 2.1.0, for code scanning.
        ///
        /// The summary stays on stderr and the exit code is the same for all three.
        #[arg(long, value_enum, default_value_t = Format::Text)]
        format: Format,
        /// Load every file under this directory, and print only the diagnostics of the paths
        #[arg(long, value_name = "DIR")]
        root: Option<PathBuf>,
        /// Files or directories to check
        #[arg(required = true)]
        paths: Vec<PathBuf>,
    },
    /// Write the reference of every diagnostic as Markdown pages
    ///
    /// An index and a page per code, with its severity, message, explanation and example, from
    /// the checker's own definitions. In this repository `docs/unreleased` holds them for main and
    /// `docs/<version>` for each release, published on GitHub Pages as the page the code at the
    /// end of a message links to.
    Diagnostics {
        /// The directory to write; its other Markdown files are removed
        dir: PathBuf,
    },
    #[cfg(feature = "declare")]
    /// Save an IRIS namespace's declarations to a file
    ///
    /// Fetches everything the other commands would ask a live instance for and writes it to the
    /// file: every class's superclasses, members and their signatures and types, and the source of
    /// every include file and routine. Pass the file as --iris to analyze without a live instance,
    /// for example in CI. Regenerate it after the instance's code changes. Given a release, as
    /// `ascot declare --iris latest .ascot/iris.ascot.decls`, downloads its pre-built file.
    Declare {
        /// The IRIS instance, as http://user:password@host:port[/prefix], or an IRIS Community
        /// release as `analyze --iris` takes it: latest, 2026.2, irishealth-community:latest:HSLIB
        #[arg(long, value_name = "URL|RELEASE")]
        iris: String,
        /// The namespace of the instance to declare [default: %SYS]
        #[arg(long, value_name = "NS")]
        iris_namespace: Option<String>,
        /// The declaration file to write, for example user.ascot.decls
        /// [default: ~/.ascot/<host>-<port>[-<prefix>]-<namespace>.ascot.decls, or a release's
        /// ~/.ascot/<image>-<tag>[.<namespace>].ascot.decls]
        file: Option<PathBuf>,
    },
    #[cfg(feature = "format")]
    /// Rewrite .cls/.mac/.int files to a style
    ///
    /// Spells command keywords, function names and system variables as the style's `command`,
    /// `function` and `variable` rules say, spaces a list's commas as `spaceAfterComma` says and
    /// indents lines as the `indent` rule says, anywhere. Puts a block's braces, its first
    /// command and an `Else`, `ElseIf` or `Catch` after it on a line of their own or not, as
    /// `openBrace` and `closeBrace` say, adding or removing a line only where no `Label+offset`
    /// can reach: in a class, in a method that is a procedure block, unless a method that is none
    /// comes after it by name; in a routine, in a procedure that no label, command line or
    /// comment line outside a procedure follows (a `#;` or `##;` comment, a `///` at column 0
    /// and an include file's `;` or `//` comment leave no line and do not count). Without the
    /// `indent` rule's unit, no line is added. Fixes every other finding that STYLE.md gives a
    /// fix, a line added under the same limits. Fixes what `-d` and the `@ascot` lines leave
    /// reported. Files are rewritten in place.
    ///
    /// The files are loaded and checked as `analyze` does: the code is read as IRIS compiles it,
    /// with its macros expanded. What a macro generates and a macro call's arguments are left
    /// alone, and so is a method body or routine from the first macro or include file that cannot
    /// be found; `ascot analyze` says which.
    Format {
        /// The JSON file of style rules to bring the files to
        #[arg(long, value_name = "FILE")]
        style: PathBuf,
        #[command(flatten)]
        iris: IrisArgs,
        #[command(flatten)]
        filter: FilterArgs,
        /// Load every file under this directory, and format only the paths
        #[arg(long, value_name = "DIR")]
        root: Option<PathBuf>,
        /// Write nothing; list the files that would change, and exit 1 if there are any
        #[arg(long)]
        check: bool,
        /// Files or directories to format
        #[arg(required = true)]
        paths: Vec<PathBuf>,
    },
    #[cfg(feature = "mcp")]
    /// Run the MCP server on stdio, for AI agents
    ///
    /// Exposes workspace analysis as tools an AI agent calls on demand. A workspace's IRIS
    /// connection is set by the `iris` and `iris_namespace` arguments of the `create_workspace`
    /// tool. For example: `claude mcp add ascot -- ascot mcp`.
    Mcp {
        /// The server shares the client's file system: `insert` reads a `file://` uri, a file or
        /// a whole directory, when no `src` is given
        #[arg(long)]
        shared_fs: bool,
    },
    #[cfg(feature = "lsp")]
    /// Run the LSP server on stdio, for editors and AI agents
    ///
    /// The flags are defaults: the client's `initializationOptions` override them, with the same
    /// names, and a `workspace/didChangeConfiguration` changes them while the server runs.
    Lsp {
        #[command(flatten)]
        iris: IrisArgs,
        #[command(flatten)]
        style: StyleArgs,
        #[command(flatten)]
        filter: FilterArgs,
        /// The server shares the client's file system: the workspace roots are read from disk
        /// at startup, and a `style` setting may be a file's path
        #[arg(long)]
        shared_fs: bool,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum Format {
    Text,
    Lsp,
    Sarif,
}

#[derive(Args)]
struct FilterArgs {
    #[arg(
        short = 'd',
        long,
        value_name = "VERB:TARGETS",
        help = "Which codes are reported, and at what severity",
        long_help = diagnostics_help()
    )]
    diagnostics: Vec<Filter>,
}

impl FilterArgs {
    fn filter(self) -> Filter {
        Filter(self.diagnostics.into_iter().flat_map(|f| f.0).collect())
    }
}

fn diagnostics_help() -> String {
    format!(
        "Which codes are reported, and at what severity\n\nRepeatable, or several in one value \
         separated by spaces, and applied in order, a later value overriding an earlier one; `on` \
         is the code's own severity. A target is a code, a \
         severity (every code currently reported at it), or `all`. For example `-d off:A5579`, \
         `-d off:hint,information`, `-d off:all -d on:A7095,A6851`, or `-d hint:A4471`. The exit \
         code follows what is reported.\n\n{}",
        ascot::diagnostic_filter::bnf()
    )
}

#[derive(Args)]
struct StyleArgs {
    /// A JSON file of style rules, such as how command keywords are spelled
    ///
    /// Its shape is the `style` record in src/wit/ascot.wit. Without it, no style is checked.
    // A `String`: clap's `PathBuf` parser rejects the `""` a plugin's unset setting interpolates to.
    #[arg(long, value_name = "FILE")]
    style: Option<String>,
}

#[derive(Args)]
struct IrisArgs {
    /// An IRIS Community release, an IRIS instance, a declaration file from `ascot declare`, or
    /// `none`
    ///
    /// Resolves the classes, include files and routines outside the workspace. A release, the
    /// tag of its Community image such as 2026.2, or `latest` for the newest this ascot knows, is
    /// its pre-built declarations, downloaded into ~/.ascot the first time: `<image>:<tag>` for
    /// another image's, `<image>:<tag>:<namespace>` for a namespace other than %SYS, as
    /// irishealth-community:<tag>:HSLIB for IRIS for Health's HS and Ens classes. An instance is
    /// given as http://user:password@host:port[/prefix]. With `none`, nothing outside the workspace
    /// exists: every reference to such a class, routine or include is an error. Given more than
    /// once, the sources are asked in order and the first that holds a document answers for it:
    /// `--iris latest --iris http://...` reads the system classes from the snapshot and your own
    /// from the instance. [default: latest]
    #[arg(long, value_name = "RELEASE|URL|FILE|none")]
    iris: Vec<String>,
    /// The namespace of the live instance to use [default: %SYS]
    ///
    /// A release names its own after its tag, and a declaration file carries its own.
    #[arg(long, value_name = "NS", requires = "iris")]
    iris_namespace: Option<String>,
}

fn main() {
    match Cli::parse().command {
        Command::Analyze {
            iris,
            style,
            filter,
            format,
            root,
            paths,
        } => {
            let paths = paths.iter().map(PathBuf::as_path);
            let (workspace, files) = load(root.as_deref(), paths, iris.open(), style.load());
            analyze(workspace, files, filter.filter(), format)
        }
        Command::Diagnostics { dir } => ascot::reference::write(&dir)
            .unwrap_or_else(|err| die(format!("diagnostics: {}: {err}", dir.display()))),
        #[cfg(feature = "declare")]
        Command::Declare {
            iris,
            iris_namespace,
            file,
        } => declare(&iris, iris_namespace.as_deref(), file.as_deref()),
        #[cfg(feature = "format")]
        Command::Format {
            style,
            iris,
            filter,
            root,
            check,
            paths,
        } => {
            let style = load_style(&style.display().to_string());
            let paths = paths.iter().map(PathBuf::as_path);
            let (workspace, files) = load(root.as_deref(), paths, iris.open(), Some(style));
            workspace.set_diagnostic_filter(filter.filter());
            format_files(workspace, files, check)
        }
        #[cfg(feature = "mcp")]
        Command::Mcp { shared_fs } => {
            let rt = tokio::runtime::Runtime::new().expect("failed to start tokio runtime");
            rt.block_on(run_mcp_server(shared_fs));
        }
        #[cfg(feature = "lsp")]
        Command::Lsp {
            iris,
            style,
            filter,
            shared_fs,
        } => {
            let settings = Settings {
                iris: (!iris.iris.is_empty()).then_some(IrisSetting::Many(iris.iris)),
                iris_namespace: iris.iris_namespace,
                style: style.load().map(StyleSetting::from),
                diagnostics: Some(Diagnostics::List(
                    filter.filter().0.iter().map(Print::print).collect(),
                )),
                inlay_hints: None,
            };
            ascot::lsp::run(settings, shared_fs)
                .unwrap_or_else(|err| die(format!("LSP server error: {err}")));
        }
    }
}

fn die(message: String) -> ! {
    eprintln!("{message}");
    exit(1)
}

fn load_style(path: &str) -> Style {
    let fail = |err: String| -> ! { die(format!("--style: {path}: {err}")) };
    let text = fs::read_to_string(path).unwrap_or_else(|err| fail(err.to_string()));
    style::parse(&text).unwrap_or_else(|err| fail(err))
}

impl IrisArgs {
    /// Opens the release's declarations, the connection or the declaration file; `none` is no
    /// environment. Whatever can't be opened or fetched ends the run.
    fn open(self) -> Option<Box<dyn IrisContext>> {
        let irises: Vec<&str> = self.iris.iter().map(String::as_str).collect();
        ascot::open_iris_all(&irises, self.iris_namespace.as_deref())
            .unwrap_or_else(|err| die(format!("--iris {err}")))
    }
}

impl StyleArgs {
    /// Reads and parses `--style`, if given. Like `--iris`, a file that can't be read or parsed is
    /// an error up front, not a silent fallback to no style.
    fn load(self) -> Option<Style> {
        let path = self.style.filter(|path| !path.is_empty())?;
        Some(load_style(&path))
    }
}

/// Writes the declarations of the namespace at `url`, or of the release it names, to `out`, for a
/// later `--iris <out>`.
#[cfg(feature = "declare")]
fn declare(url: &str, namespace: Option<&str>, out: Option<&Path>) {
    let fail = |err: String| -> ! { die(format!("declare: {err}")) };
    if (ascot::declare_release(url, namespace, out).unwrap_or_else(|err| fail(err))).is_some() {
        return;
    }
    let namespace = namespace.unwrap_or(ascot::DEFAULT_IRIS_NAMESPACE);
    let conn =
        RawAtelier::connect(url, namespace).unwrap_or_else(|err| die(format!("--iris: {err}")));
    let out = out.map(Path::to_path_buf).unwrap_or_else(|| {
        let path = default_declaration_file(url, namespace).unwrap_or_else(|err| fail(err));
        eprintln!("declare: no file given; writing to {}", path.display());
        path
    });
    let started = Instant::now();
    let mut bars = std::io::stderr().is_terminal().then(ProgressBars::default);
    let declarations = conn.declarations(|kind, done, total| {
        if let Some(bars) = &mut bars {
            bars.update(kind, done, total);
        }
    });
    let decls = declarations
        .and_then(|decls| decls.save(&out).map(|()| decls))
        .unwrap_or_else(|err| fail(err));
    let [classes, includes, routines] = decls.counts();
    eprintln!(
        "{} class(es), {} include file(s), {} routine(s) of namespace {} written to {} in {}s",
        classes,
        includes,
        routines,
        decls.namespace,
        out.display(),
        started.elapsed().as_secs()
    );
}

/// `~/.ascot/<host>-<port>[-<prefix>]-<namespace>.ascot.decls`, its directory created.
#[cfg(feature = "declare")]
fn default_declaration_file(url: &str, namespace: &str) -> Result<PathBuf, String> {
    let dir = std::env::home_dir()
        .ok_or("cannot find the home directory; give the file to write")?
        .join(".ascot");
    fs::create_dir_all(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let parsed = url::Url::parse(url).map_err(|e| e.to_string())?;
    let mut parts = vec![parsed.host_str().unwrap_or("iris").to_string()];
    parts.extend(parsed.port_or_known_default().map(|port| port.to_string()));
    parts.extend(
        parsed
            .path_segments()
            .into_iter()
            .flatten()
            .filter(|s| !s.is_empty())
            .map(str::to_string),
    );
    parts.push(namespace.to_string());
    let name: String = (parts.join("-").chars())
        .map(|c| {
            if c.is_alphanumeric() || ".-_%".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect();
    Ok(dir.join(format!("{name}.ascot.decls")))
}

#[cfg(feature = "mcp")]
async fn run_mcp_server(shared_fs: bool) {
    use ascot::mcp::Server;
    use rmcp::ServiceExt;

    let server = (Server::new(shared_fs).serve(rmcp::transport::stdio()).await)
        .unwrap_or_else(|err| die(format!("failed to start MCP server: {err:?}")));
    (server.waiting().await).unwrap_or_else(|err| die(format!("MCP server error: {err:?}")));
}

/// Add every `.cls`/`.mac`/`.int`/`.inc` file under each of `paths` to a workspace; under a
/// `root`, the workspace is every file under it and `paths` choose which files are returned. A
/// path that doesn't exist or a file that can't be read is an error, not an empty result: a
/// typo'd path or an unread file in a CI step must not pass forever.
fn load<'a>(
    root: Option<&Path>,
    paths: impl Iterator<Item = &'a Path>,
    iris: Option<Box<dyn IrisContext>>,
    style: Option<Style>,
) -> (Workspace, Vec<PathBuf>) {
    // Under a root, the paths are looked up among its files, so both are made canonical.
    let canonical = |path: &Path| {
        fs::canonicalize(path)
            .unwrap_or_else(|e| die(format!("Error resolving {}: {}", path.display(), e)))
    };
    let root = root.map(canonical);
    let mut files = match &root {
        Some(_) => collect_docs(paths.map(canonical)),
        None => collect_docs(paths),
    };
    let loaded = match &root {
        Some(root) => {
            let all = collect_docs([root]);
            files.retain(|file| {
                let under_root = all.binary_search(file).is_ok();
                if !under_root {
                    eprintln!(
                        "Warning: {} is not under workspace root {}; skipping",
                        file.display(),
                        root.display()
                    );
                }
                under_root
            });
            all
        }
        None => files.clone(),
    };

    let workspace = Workspace::native(iris, style);
    insert_files(&workspace, &loaded);
    (workspace, files)
}

/// Report all diagnostics of `files`, which `load` put into `workspace`.
fn analyze(workspace: Workspace, files: Vec<PathBuf>, filter: Filter, format: Format) {
    workspace.set_diagnostic_filter(filter);
    let (total, failing) = report_diagnostics(&workspace, &files, format);
    eprintln!("{total} diagnostic(s) across {} file(s)", files.len());
    // `exit` runs no destructors; dropping the workspace ends its IRIS session.
    drop(workspace);
    if failing > 0 {
        exit(1);
    }
}

#[derive(Default)]
#[cfg(feature = "declare")]
struct ProgressBars {
    counts: [(usize, usize); 3],
    drawn: bool,
}

#[cfg(feature = "declare")]
impl ProgressBars {
    const LABELS: [&str; 3] = ["classes", "include files", "routines"];
    const WIDTH: usize = 30;

    fn update(&mut self, kind: DocKind, done: usize, total: usize) {
        self.counts[kind as usize] = (done, total);
        if self.drawn {
            eprint!("\x1b[{}A", Self::LABELS.len());
        }
        for (label, (done, total)) in Self::LABELS.iter().zip(self.counts) {
            let filled = (done * Self::WIDTH).checked_div(total).unwrap_or(0);
            eprintln!(
                "\x1b[K{label:<13} [{}{}] {done}/{total}",
                "#".repeat(filled),
                "-".repeat(Self::WIDTH - filled)
            );
        }
        self.drawn = true;
    }
}

/// Rewrites, or with `check` lists, each of `files` whose procedure blocks and method bodies the
/// style of `workspace`, which `load` put them into, would change. A file that doesn't parse, or
/// a routine IRIS generated, is skipped with a warning.
#[cfg(feature = "format")]
fn format_files(workspace: Workspace, mut files: Vec<PathBuf>, check: bool) {
    files.retain(|file| file.extension().is_some_and(|ext| ext != "inc"));
    let mut changed = 0;
    for file in &files {
        let fail = |what: &str, err: std::io::Error| -> ! {
            die(format!("Error {what} {}: {err}", file.display()))
        };
        let text = fs::read_to_string(file).unwrap_or_else(|err| fail("reading", err));
        let uri = file.display().to_string();
        if ascot::generated(&uri, &text) {
            eprintln!(
                "Warning: {} is a routine IRIS generated; not formatted",
                file.display()
            );
            continue;
        }
        // The file may have changed since it was loaded: the edits are of the text written back.
        workspace.open(uri.clone(), text.clone());
        let edits = workspace.format(uri.clone()).unwrap_or_default();
        if !workspace.parses(&uri) {
            eprintln!("Warning: {} does not parse; skipped", file.display());
            continue;
        }
        let diagnostics = workspace.diagnostics(uri);
        if let Some(missing) = diagnostics.iter().find(|d| d.code == "A7831") {
            let message = &missing.message;
            let file = file.display();
            eprintln!("Warning: {file}: {message}; the code after it is left as written");
        }
        if edits.is_empty() {
            continue;
        }
        changed += 1;
        if check {
            println!("{}", file.display());
        } else {
            let formatted = ascot::format::apply(&text, &edits);
            fs::write(file, formatted).unwrap_or_else(|err| fail("writing", err));
        }
    }
    let verb = if check { "would change" } else { "formatted" };
    eprintln!("{changed} of {} file(s) {verb}", files.len());
    drop(workspace);
    if check && changed > 0 {
        exit(1);
    }
}

fn insert_files(workspace: &Workspace, files: &[PathBuf]) {
    for file in files {
        let src = fs::read_to_string(file)
            .unwrap_or_else(|e| die(format!("Error reading {}: {e}", file.display())));
        workspace.open(file.display().to_string(), src);
    }
}

// Prints every diagnostic; returns the total and the errors and warnings, which alone decide the
// exit code -- a hint is worth seeing, not worth failing a build over.
fn report_diagnostics(workspace: &Workspace, files: &[PathBuf], format: Format) -> (usize, usize) {
    use ascot::bindings::DiagnosticSeverity::*;
    let files: Vec<FileDiagnostics> = files
        .iter()
        .map(|file| {
            let uri = file.display().to_string();
            let diagnostics = workspace.diagnostics(uri.clone());
            FileDiagnostics { uri, diagnostics }
        })
        .collect();
    let total: usize = files.iter().map(|file| file.diagnostics.len()).sum();
    let failing = files
        .iter()
        .flat_map(|file| &file.diagnostics)
        .filter(|diagnostic| matches!(diagnostic.severity, Error | Warning))
        .count();
    match format {
        Format::Text => {
            let color = std::io::stdout().is_terminal();
            for file in &files {
                for diagnostic in &file.diagnostics {
                    // Colored on a terminal; a plain severity prefix otherwise, for scripts.
                    let (on, off) = match (diagnostic.severity, color) {
                        (Error, true) => ("\x1b[31m", "\x1b[0m"),
                        (Warning, true) => ("\x1b[38;5;214m", "\x1b[0m"),
                        (Information | Hint, true) => ("\x1b[2m", "\x1b[0m"),
                        (Error, false) => ("error: ", ""),
                        (Warning, false) => ("warning: ", ""),
                        (Information, false) => ("information: ", ""),
                        (Hint, false) => ("hint: ", ""),
                    };
                    let mut text = diagnostic.describe();
                    // On a terminal the code is a link to its page (OSC 8); a terminal that
                    // doesn't know the sequence shows the plain code.
                    if color && !diagnostic.code_description.is_empty() {
                        let code = format!("[{}]", diagnostic.code);
                        if let Some((first, rest)) = text.split_once('\n')
                            && let Some(first) = first.strip_suffix(&code)
                        {
                            text = format!(
                                "{first}\x1b]8;;{}\x1b\\{code}\x1b]8;;\x1b\\\n{rest}",
                                diagnostic.code_description
                            );
                        }
                    }
                    print!("{}{}{}{}", on, file.uri, text, off);
                }
            }
        }
        Format::Lsp => {
            // Standard output alone flushes at every line of the JSON.
            let mut out = std::io::BufWriter::new(std::io::stdout().lock());
            serde_json::to_writer_pretty(&mut out, &DiagnosticsResult { files })
                .expect("writing to stdout");
            writeln!(out).expect("writing to stdout");
        }
        Format::Sarif => println!("{}", files.into_iter().collect::<ascot::sarif::Log>()),
    }
    let _ = std::io::stdout().flush();
    (total, failing)
}

fn collect_docs<P: AsRef<Path>>(paths: impl IntoIterator<Item = P>) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for path in paths {
        let path = path.as_ref();
        if !path.exists() {
            die(format!("Error: {} does not exist", path.display()));
        }
        collect_doc(path, &mut files);
    }
    files.sort();
    files.dedup();
    files
}

fn collect_doc(path: &Path, out: &mut Vec<PathBuf>) {
    if path.is_dir()
        || fs::metadata(path).is_err_and(|e| e.kind() == std::io::ErrorKind::PermissionDenied)
    {
        let entries = fs::read_dir(path)
            .unwrap_or_else(|e| die(format!("Error reading {}: {e}", path.display())));
        for entry in entries.flatten() {
            collect_doc(&entry.path(), out);
        }
    } else if path.to_str().and_then(ascot::DocKind::from_uri).is_some() {
        out.push(path.to_path_buf());
    }
}
