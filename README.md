# Ascot

[![crates.io](https://img.shields.io/crates/v/ascot)](https://crates.io/crates/ascot)
[![npm](https://img.shields.io/npm/v/%40intersystems-community%2Fascot)](https://www.npmjs.com/package/@intersystems-community/ascot)
[![Claude Code plugins](https://img.shields.io/badge/Claude_Code-plugins-blue)](#claude-code-plugins)

Ties together knowledge from across your ObjectScript code base.

A type checker and code intelligence engine for InterSystems ObjectScript.
Use it as a [**CLI** tool](#ascot-as-a-cli-tool), from **AI agents** via
[MCP](#ascot-as-an-mcp-server) or [LSP](#ascot-as-an-lsp-server) protocols
(including [Claude Code plugins](#claude-code-plugins)), or via the
[**InterSystems Language Server**](https://github.com/intersystems/language-server/).

## Features

- **Diagnostics**: flow-sensitive type checking — undefined-variable reads,
  assigned-but-never-read locals, argument count/mode mismatches, missing
  `QUIT`/`RETURN`, inconsistent variable declarations across branches, and
  more.
- **Document/Workspace Symbols**: navigate classes and class members within a
  file or across the workspace.
- **Go to Definition**/**Find References**: for classes, class members, and
  same-routine labels/gotos.
- **Hover**: type and signature info, or macro expansion (`.mac`/`.int` only) on
  hover.
- **Inlay Hints**: inferred types, argument names, and parameter default
  values shown inline.
- **Formatting**: code brought to the configured style, spelling, commas,
  indentation and brace placement, from every host: `ascot format` on the CLI,
  `Workspace::format` in the library, the WIT `format` and `code-actions`
  exports, LSP formatting and code actions (a quick fix per style finding that
  has one), and the MCP `format` tool.

## Installation

### GitHub release

Prebuilt `ascot` binaries for Linux, macOS and Windows are attached to each
[GitHub release](https://github.com/intersystems-community/ascot/releases).
The Linux `-musl` builds are statically linked: they run on Alpine, and on a glibc
distribution too old for the `-gnu` builds.

On macOS, Gatekeeper refuses to run the unsigned binary once a browser download
has quarantined it. [Homebrew](#homebrew-macos-and-linux) avoids this; otherwise
download it with `curl`:

```sh
curl -L https://github.com/intersystems-community/ascot/releases/latest/download/ascot-cli-universal-apple-darwin.tar.gz | tar xz
```

or clear the flag on a browser download:

```sh
xattr -d com.apple.quarantine path/to/ascot
```

### Homebrew (macOS and Linux)

From the
[InterSystems Community tap](https://github.com/intersystems-community/homebrew-tap):

```sh
brew trust intersystems-community/tap # if Homebrew 5.1.15 or later
brew install intersystems-community/tap/ascot
```

### Rust (crates.io)

From [crates.io/crates/ascot](https://crates.io/crates/ascot):

```sh
cargo install ascot
```

On Windows, building also needs the Visual Studio C++ build tools, which newer
rustup installers offer to set up; a build failing on `link.exe` or
`kernel32.lib` is missing them, see rustup's
[MSVC prerequisites](https://rust-lang.github.io/rustup/installation/windows-msvc.html).

As a library, ascot's default features build everything the CLI has. A host that
needs only the checker turns them off and adds what it uses:

```sh
cargo add ascot --no-default-features --features network
```

- `analyze`, `declare`, `format`, `lsp`, `mcp`: one subcommand of the CLI each, as a module
  where there is one (`ascot::sarif`, `ascot::lsp`, `ascot::mcp`); `declare` implies `network`.
- `network`: ascot reaching the network itself, for a live IRIS instance over its REST API
  (`RawAtelier`, `--iris http://...`) and for a release's pre-built declarations
  (`--iris latest`).
- `bundled-declarations`: the default release's pre-built declarations in the binary,
  `ascot::BUNDLED_DECLARATIONS`, for a host that resolves IRIS's own classes with nothing
  downloaded; about 4 MB.

The CLI can be built from the same list: `cargo install ascot --no-default-features --features
analyze` is an `ascot` with the `analyze` subcommand alone and no network code.

With no flag, the checker reads a workspace, a declaration file, a release whose file is already
in `~/.ascot/<ascot version>`, and a live instance the host connects to itself by implementing the `Atelier` trait
over its own transport, as the VS Code extension's server does. Such a host can also carry a
release's declaration asset itself, `BUNDLED_DECLARATIONS` with its feature or one it fetched, read
it once with `Declarations::from_bytes` and ask it before its instance with `Chain`, so the system
classes answer from the corrected declarations, the instance only for its own, and nothing is
downloaded.

### TypeScript/JavaScript (npm)

From
[npmjs.com/package/@intersystems-community/ascot](https://www.npmjs.com/package/@intersystems-community/ascot):

```sh
npm install @intersystems-community/ascot
```

A library; it does not provide an `ascot` executable.

## Usage

```sh
ascot help
```

Lists the commands, and `ascot help <COMMAND>` (or
`ascot <COMMAND> --help`) shows one's options; the IRIS, style and diagnostics
ones are the [settings](#settings) described under Advanced Usage.

The code at the end of a message links to its page in the
[diagnostics reference](https://intersystems-community.github.io/ascot/), one
per release: severity, message, when it fires, what IRIS does with such code,
and an example; on a terminal, `analyze` prints the code as that link. `ascot diagnostics DIR`
writes the pages.

### `ascot` as a CLI tool

```sh
ascot analyze [--root DIR] <PATH>...
```

Loads every `.cls`/`.mac`/`.int`/`.inc` file under each `PATH` into one
workspace and prints diagnostics for all of them. With `--root`, the workspace
is every file under `DIR` instead, so cross-file references resolve, and the
`PATH`s choose whose diagnostics are printed; one outside `DIR` is skipped with
a warning. Exits non-zero if any error or warning was found, or if a `PATH`
doesn't exist or a file or directory can't be read. A routine IRIS generated,
`Generated` in its header as a class's compiled `.int` has, is loaded for
navigation only: nothing is reported on it.

`--format lsp` prints the diagnostics of each file as JSON instead of text, in
the shape the MCP `check` tool returns them, and `--format sarif` one SARIF
2.1.0 document for code scanning. The summary stays on stderr and the exit code
is the same.

```sh
ascot format --style <FILE> [--iris ...] [--root DIR] [-d VERB:TARGETS]... [--check] <PATH>...
```

Rewrites every `.cls`/`.mac`/`.int` file under each `PATH` to the [style](#style):
command keywords, function names and system variables take the form and case
the `command`, `function` and `variable` rules give them, a list's commas take
the spacing of `spaceAfterComma`, a block's braces, its first command and
an `Else`, `ElseIf` or `Catch` after it go
on a line of their own or not as `openBrace` and `closeBrace` say, and each
line sits at the depth `indent` gives it. A finding of another
rule is fixed where [STYLE.md](STYLE.md#what-format-fixes) gives it a fix. A fix
that keeps its line is made anywhere. A line is added or removed only where no `Label+offset` can reach: in
a class, in a method that is a procedure block, unless a method that is none
comes after it by name; in a routine, in a procedure that no label, command
line or comment line outside a procedure follows (a `#;` or `##;` comment, a
`///` at column 0 and an include file's `;` or `//` comment leave no line and do
not count). A line is added only under a style with an `indent` unit, which
indents it. No fix makes a line longer than IRIS takes: 65,535 characters in a
routine, 32,767 in a class. What `-d` or an `@ascot` line
[switches off](#diagnostics-filter) is not reported and so not fixed, and no
fix changes a line break between an `@ascot:` line and the end of the lines it
applies to, or at an `@ascot for doc:` line.
`--check` writes nothing and exits non-zero listing the files that would change.

The files are loaded and checked as `analyze` loads and checks them, `--root`
and `--iris` included: the formatter reads the code as IRIS compiles it, with
its macros expanded. What a macro generates is left alone, and so is the code
after a macro or an include file that cannot be found; `ascot analyze` says
which.

### `ascot` as an MCP server

```sh
ascot mcp
```

Starts the MCP server (stdio), exposing workspace analysis as tools an AI agent
calls on demand: `create_workspace` takes the [settings](#settings), `insert`
each document's text (or, with a [shared file system](#shared-file-system), its
`file://` uri); `format` returns a document's text brought to the
[style](#style), as `ascot format` writes it, with the edits that get there. Any
MCP client that can launch a stdio server works: the command is `ascot` (or its
full path) and the single argument is `mcp`.

Claude Code:

```sh
claude mcp add ascot -- ascot mcp
```

OpenAI Codex CLI:

```sh
codex mcp add ascot -- ascot mcp
```

Cursor (`.cursor/mcp.json`), Claude Desktop (`claude_desktop_config.json`) and
Gemini CLI (`~/.gemini/settings.json`) share one shape:

```json
{
  "mcpServers": {
    "ascot": { "command": "ascot", "args": ["mcp"] }
  }
}
```

VS Code (`.vscode/mcp.json`):

```json
{
  "servers": {
    "ascot": { "type": "stdio", "command": "ascot", "args": ["mcp"] }
  }
}
```

The tools and their parameters are documented on
[docs.rs](https://docs.rs/ascot/latest/ascot/mcp/struct.Server.html).
To try them by hand, the [MCP Inspector](https://github.com/modelcontextprotocol/inspector)
lists them and calls them from a browser:

```sh
npx @modelcontextprotocol/inspector ascot mcp
```

### `ascot` as an LSP server

```sh
ascot lsp
```

Starts the LSP server (stdio). Its flags are the [settings](#settings) as
defaults: the client overrides them with `initializationOptions` and changes
them with `workspace/didChangeConfiguration`. A new `iris` re-checks the open
documents without re-reading them; a setting that can't be applied is reported
with `window/showMessage` and left as it was. With a
[shared file system](#shared-file-system), the workspace roots are loaded from
disk at startup.

### Claude Code plugins

This repository is a Claude Code plugin marketplace with two plugins, both
expecting `ascot` on `PATH`: `ascot-mcp` registers the MCP server above, and
`ascot-lsp` runs the LSP server and feeds its diagnostics back into the
conversation after every edit.

```sh
claude plugin marketplace add intersystems-community/ascot
claude plugin install ascot-mcp@ascot-plugins
claude plugin install ascot-lsp@ascot-plugins
```

## Advanced Usage

### Settings

Which IRIS to ask, the style to check and the diagnostics to report are the same
three settings everywhere; the `ascot-lsp` plugin asks for them when enabled.
How inlay hints are spelled is a fourth, for the servers and the binding;
`analyze` shows none.

| | [IRIS](#documents-on-iris-and-declaration-files) | [Style](#style) | [Diagnostics](#diagnostics-filter) | [Inlay hints](#inlay-hints) |
| --- | --- | --- | --- | --- |
| [CLI](#ascot-as-a-cli-tool), [LSP](#ascot-as-an-lsp-server) | `--iris`, `--iris-namespace` | `--style FILE` | `-d VERB:TARGETS` | |
| [MCP](#ascot-as-an-mcp-server) (`create_workspace`), [LSP](#ascot-as-an-lsp-server) (`initializationOptions` and `workspace/didChangeConfiguration`) | `iris`, `iris_namespace` | `style` | `diagnostics` | `inlay_hints` |
| [TS/JS](#typescriptjavascript-npm) (`createWorkspace`) | `env` | `style` | `diagnostics` | `setInlayHints(options)` |

### Documents on IRIS and Declaration Files

Classes, routines and include files outside the workspace are resolved against
IRIS; `iris` says which:

- `--iris latest` (default): the newest declaration-only snapshot of IRIS this
  ascot knows, downloaded once (4 MB, 22 MB on disk) from this ascot's own
  [release](https://github.com/intersystems-community/ascot/releases) into
  `~/.ascot/<ascot version>`.
- `--iris <release>`: the snapshot of that IRIS release, the tag of its
  `iris-community` image; `--iris irishealth-community:<release>:HSLIB` that of
  IRIS for Health's `HS` and `Ens` classes (6 MB), the namespace after the tag
  and `%SYS` when left out; `latest` serves as the tag there too.
- `--iris http://user:password@host:port[/prefix]` with `--iris-namespace`
  (default `%SYS`): a live connection to IRIS through the Atelier REST API.
  `ascot lsp` and `ascot mcp` hold what it answers for an hour.
- `--iris path/to/declarations.ascot.decls`: a declaration file, a released
  one or one you [built yourself](#build-your-own-declaration-files). No REST
  requests, and no instance needed.
- `--iris none`: no environment, so every class, routine or include outside the
  workspace is an error.
- `--iris` more than once: the sources are asked in order, and the first that
  holds a class, routine or include answers for it. `--iris latest --iris
  http://...` reads the system classes from the snapshot, mask corrections
  included, and your own from the instance; `--iris-namespace` applies to the
  instances in the list, and `none` among others is a no-op. The `iris` setting
  of the servers takes a list the same way.

#### Supported IRIS Releases

ascot prioritizes the latest InterSystems IRIS release, which CI tests against,
and tries to support every release back to the earliest `YYYY.1` within the
last two and a half years (2025.1 as of this writing): a failure there is a bug
report we take.

#### Build Your Own Declaration Files

`ascot declare` saves what a live connection would be asked for, so CI and
machines without the instance can check against it:

```sh
ascot declare --iris http://user:password@localhost:8080/iris --iris-namespace USER path/to/declaration.ascot.decls
```

Without the file argument it writes `~/.ascot/<host>-<port>[-<prefix>]-<namespace>.ascot.decls`.
The file is gzip-compressed; `--iris` reads one that is not as well.

Given a release as `analyze --iris` takes it, it downloads that release's
pre-built file instead:

```sh
ascot declare --iris latest .ascot/iris.ascot.decls
ascot declare --iris irishealth-community:latest:HSLIB hslib.ascot.decls
```

Without the file argument that is `~/.ascot/<image>-<tag>[.<namespace>].ascot.decls`,
as `~/.ascot/iris-community-2026.2.ascot.decls`.

### Style

`style` is a JSON object (for `--style`, a file holding it) saying how code
should be written; only what's set is checked, as a warning. For example, with

```json
{ "command": { "form": "long", "case": "pascal" }, "allowQuitForReturn": false }
```

```
$ ascot analyze --style style.json R.mac
warning: R.mac:3:2-3 - Command keyword `s` should be written `Set` [S2839]
warning: R.mac:4:2-8 - Use `Return` to leave a method or procedure; `Quit` is for loops and `Try` blocks [S4151]
```

`indent` sets the one level of indentation code is written with,
`{ "indent": { "unit": "    " } }` for four spaces or `"\t"` for a tab: a
method body's or a label's commands sit one level in, each `{ }` block adds
one, and a brace on a line of its own sits at its block's depth, as does a
comment line of its own at the depth of the code around it. A line on which a
command continues sits one level deeper than the command, or than the line
that opened the parentheses or JSON literal it is in; one that starts with the
closing bracket sits level with the line that opened it. Lines of embedded
SQL, HTML or Python, `#;` comments, a `///` comment at column 0 and the lines
of a longer `/* */` comment are left as written.
A fix that adds a line needs
the unit, which indents it; where the style states none, a host such as an
editor may give its own with the style (`indent_unit` of the MCP
`create_workspace`, the second argument of the binding's `setStyle`), which
indents those lines and nothing else.

Every rule is described in [STYLE.md](STYLE.md). [`style.json`](style.json) is
the recommended style, commands long and lowercase, functions and system
variables long and uppercase, one tab per level of indentation; copy it into a
folder as `.ascot/style.json` and edit it from there. It ships with the npm
package (`lib/style.json`), with each release, and with each release's
[diagnostics reference](https://intersystems-community.github.io/ascot/).

### Diagnostics Filter

`diagnostics` is `VERB:TARGETS` values, as a list or separated by spaces (`-d`,
long form `--diagnostics`, is also repeatable), choosing which codes are
reported and at what severity. VERB is `off`, `on` (the code's own severity) or
a severity (`error`, `warning`, `information`, `hint`); TARGETS is a
comma-separated list of codes, severities (every code currently reported at
one), or `all`. Values apply in order, a later one overriding an earlier one:

```sh
ascot analyze -d off:A5579,A4043 src/            # drop two codes
ascot analyze -d off:hint,information src/       # errors and warnings only
ascot analyze -d off:all -d on:A7095,A6851 src/  # report only two
ascot analyze -d hint:A4471 src/                 # report one as a hint
```

The exit code follows what is reported, so a dropped or downgraded warning no
longer fails a build.

A comment line of its own reading `// @ascot: VERB:TARGETS …` (or `;`, `#;` or
`///` in place of `//`, or `/* @ascot: … */`), in the same syntax and nothing
else in the comment, applies to what is reported on the next line that holds code,
whatever stands there: a command, a `}`, a label, a member of a class. A
command or declaration that starts on that line is covered as far as its own
text goes on, not the block or body it opens. Blank lines and other comment
lines between are skipped, and several such lines add up. Its values come after
the `-d` ones, so `// @ascot: off:A5579` above a call drops that one report, and
`// @ascot: on:A4471` reports that code there even when the workspace turned it
off. A comment beside code is not a directive. Above a class member or the
`Class` line write `///`: IRIS keeps that line with the definition below it,
and moves any other comment there when it saves the class.

With `for doc` before the colon the line applies to its whole document, a
class, a routine or an include file, wherever in it the line stands:
`// @ascot for doc: off:A5579` reports that code nowhere in the document
(above the `Class` line, write it with `///` or `/* */`). Its values come after
the `-d` ones and before those of the `@ascot:` lines, so `// @ascot: on:A5579`
still reports the one line below it.

An editor's quick fix "Turn off A5579 for this line" inserts this line for you,
in the form that IRIS keeps in its place and that leaves the compiled routine
as it is: `#;` in code, `///` above a member or the `Class` line, where it is
the last line of the description. Where no form does, as in an `.int` routine
or a method that is one expression, there is no such quick fix.

### Inlay Hints

`inlay_hints` says how a hint is spelled; nothing is reported. `typeAnnotation`
chooses how the type hinted after a `Set` target whose value's type isn't plain
from the code is written: `as`, the default, spells it as a declaration does,
`Set tId As %Integer = ..%Id()`; `colon` spells it `Set tId: %Integer = ..%Id()`.
Hover text and printed declarations keep `As`.

```json
{ "typeAnnotation": "colon" }
```

### Shared file system

Neither server assumes it shares a file system with its client; `--shared-fs`
says it does. `mcp`'s `insert` then reads a `file://` uri given without `src`
from disk, a single file or a whole directory of `.cls`/`.mac`/`.int`/`.inc`
files, and inserting a directory again re-reads it and drops the files no longer
there. `lsp` then loads the workspace roots from disk at startup, so cross-file
references resolve before their files are opened, and its `style` may be a
file's path.

## Contributing

Please [open an issue](https://github.com/intersystems-community/ascot/issues/new/choose)
before starting a pull request. See [CONTRIBUTING.md](CONTRIBUTING.md) for the
development workflow, [GOVERNANCE.md](GOVERNANCE.md) for how the project is
run, and [SECURITY.md](SECURITY.md) for reporting vulnerabilities.

## License

This software is provided **AS-IS**, with no implied warranties, support, or
conditions of any kind.

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT) at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted
for inclusion in this work by you, as defined in the Apache-2.0 license, shall
be dual licensed as above, without any additional terms or conditions.
