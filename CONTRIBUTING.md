# Contributing to Ascot

Open an issue before starting a pull request; PRs without one will be asked to
open it. Submit PRs from a fork.

Maintainers may open a PR from a branch without an issue for internal changes
(CI, tests, tooling); label it `internal` to leave it out of the release notes.

A PR's title is at most 60 characters and its description at most 600; CI checks both.

## Development

```sh
cargo build
cargo test --all-targets
cargo fmt --all
cargo clippy --all-targets -- -D warnings
```

`ascot lsp` runs the stdio LSP server natively.

Each subcommand is a Cargo feature (`analyze`, `declare`, `format`, `lsp`, `mcp`), and `network` is
ascot's own access to a live instance and to the pre-built declarations; all are on by default,
and the binary needs only `analyze`. Code that one of them alone uses lives in a module gated
whole (`sarif`, `declare`, `lsp`, `mcp`, `iris_connection`, `download`); CI builds and lints the
library with no features and with each one, and the binary with `analyze` alone, so run the same
before pushing a change near a gate:

```sh
cargo clippy --lib --no-default-features --features lsp -- -D warnings
```

### Against IRIS

What ascot guarantees about a server is listed in `src/atelier/server_tests.rs` and tested there
against a fake one, and through the wasm in `bindings/js/test/atelier.test.mjs`.
`tests/iris.rs` runs against the instance in `ASCOT_TEST_IRIS` and does nothing without it;
the JavaScript binding's `npm test` skips only its live tests. To run one in Docker (its default
passwords come expired):

```sh
docker run -d --name iris -p 52773:52773 containers.intersystems.com/intersystems/iris-community:2026.1
docker exec iris iris session IRIS -U %SYS '##class(Security.Users).UnExpireUserPasswords("*")'
ASCOT_TEST_IRIS=http://_SYSTEM:SYS@localhost:52773 cargo test --test iris
(cd bindings/js && ASCOT_TEST_IRIS=http://_SYSTEM:SYS@localhost:52773 npm test)
```

CI runs these on the current Community Edition releases only: an image older than about a year
no longer starts, its Community license having expired.

### Diagnostics

Every kind of diagnostic is declared in `type_error_kinds!` in `src/check/errors.rs`, with its
code, severity and message. Its doc comment explains when it fires, what IRIS does with such
code and what to change, and holds at least one example: a ```` ```objectscript ```` block with a
class (`Class Demo.X`) or routine (`ROUTINE Demo.X`) whose offending lines end in `//! A1234`,
one marker per diagnostic the line gets. Two checks hold the example to its word:

- `cargo test --test examples` opens each kind's blocks in a workspace with the pre-built
  declarations of the newest IRIS release (`ASCOT_TEST_IRIS` names a live instance instead;
  ```` ```objectscript env=none ```` checks the block without one, as `--iris none` would) and
  requires the marked lines to get exactly those diagnostics and every other line none. A style
  rule's block names its rules, as one word: ```` ```objectscript style={"command":{"case":"Upper"}} ````.
- `scripts/verify-examples.py --iris <url>` loads each example into an IRIS instance. An
  error's example must be rejected by the compiler, or, when its block reads
  ```` ```objectscript raises=<ERROR> statement ````, compile and raise that error when the
  statement runs; a warning's or hint's example, and a block marked
  ```` ```objectscript compiles ````, must compile; ```` ```objectscript rejected ```` says IRIS
  refuses the example although ascot only warns or hints. CI runs it in the `iris` job.

The doc comment is also what a user reads: `ascot diagnostics DIR` renders every kind's code,
severity, message and doc comment as Markdown pages, an index and one per code, and `docs/` is
served by GitHub Pages as the reference the code at the end of a message links to. The convention:

- `docs/unreleased/` is the reference of `main`. After a change to `type_error_kinds!`, or to
  `style.json` (the recommended style, which `ascot diagnostics` copies in beside the pages), run
  `cargo run -- diagnostics docs/unreleased` and commit the result; CI fails when it is stale.
  A PR that touches `docs/unreleased` goes stale in the merge queue when a kind-changing PR
  merges ahead of it, so merge `main` and regenerate before re-queueing.
- A release PR copies it, `cp -r docs/unreleased docs/<version>`, and adds the version to
  `docs/index.md`. A release's binary links to `/<version>/<CODE>`, so CI fails a PR that bumps
  the version without the directory, and the Release workflow refuses a tag without it.
- The generated pages are never edited by hand; the doc comment is the place to write.

A private corpus of annotated ObjectScript pins what ascot reports on every file, hints and
all. It is not run in CI, so a PR that changes what is reported should say so in its
description, and the maintainer runs the corpus against it and before every release.

Before every release the maintainer also compares the candidate with the previous release on
the corpus and on IRIS's own `%SYS` code, without a style, with `style.json` and with a few
random styles:

- every difference in what is reported is traced to a change in the release;
- `ascot format` run a second time changes nothing;
- formatting changes no report other than the style findings it fixes, apart from a few known
  corner cases;
- no `%SYS` document gets a syntax error.

### Pre-built declarations

`scripts/prebuilt-declarations.sh [RELEASE] [OUT]` writes the declaration file of an IRIS
Community release's `%SYS` namespace: it starts the release's Docker image, runs `ascot declare`
against it, adds the label names of the routines the image ships as object code only (read with
`ZLOAD` in an `iris session`, since no API lists them), composes `src/mask.json` into it, and
stops the container. The result is about 22 MB, 4 MB gzipped, and is not tracked here.

`src/mask.json` is ascot's set of corrections to what IRIS reports about its own classes, in the
declaration format: for each class, the headers of the members to replace, written in class
syntax, plus `drop` (members the compiler doesn't accept), `type` (what the class stands for), `abstract`
(a hierarchy's root that nothing instantiates, though IRIS doesn't mark it) and `generics` (the
parameters that type members as `..#NAME`). A header may say `As This` for the
receiver's class, and a formal `= …` where callers may leave it out though it has no default to
state, as with `%ToJSON(outstrm As %Any = …)`: passing a stream or a file name means something else
than passing nothing. The script checks that each override keeps the member's kind and argument
names, so an override can only change types, modes, defaults and the return type. The same file
is embedded in ascot and applied over a live instance. Its `sources` name lines of include files
the script replaces in the file by their decided form, for what IRIS decides at compile time and
ascot can't, such as `#if $$$comClassDefined(...)`; an include the namespace lacks is skipped.

Each release builds the files for the current Community release (the `declarations` job of the
Release workflow: `iris-community` and `irishealth-community` `%SYS`, and IRIS for Health's
`HSLIB` and `HSSYS`) and attaches them beside the binaries, named
`<image>-<release>[.<namespace>].ascot.decls` with a `.sha256` beside each; `--iris <release>`
downloads from the release of the ascot that asks, into `~/.ascot/<ascot version>`, and falls back
to the `declarations` GitHub Release, a prerelease on a fixed tag that is never GitHub's "latest"
(which `releases/latest/download` must keep resolving to an ascot build), where releases before
0.7.1 kept them; its notes are `.github/declarations-release.md`, re-applied by each run. The
`Declarations` workflow still builds and uploads one there (`Run workflow`, with the release), or
by hand:

```sh
scripts/prebuilt-declarations.sh 2026.2 iris-community-2026.2.ascot.decls
gzip -9 iris-community-2026.2.ascot.decls && mv iris-community-2026.2.ascot.decls{.gz,}
shasum -a 256 iris-community-2026.2.ascot.decls > iris-community-2026.2.ascot.decls.sha256
gh release upload declarations iris-community-2026.2.ascot.decls{,.sha256} --clobber
```

Bump `DEFAULT_RELEASE` in `src/release.rs` when a new Community release's file is up, and replace
`declarations/iris-community-<release>.ascot.decls` with it: the `bundled-declarations` feature and
the npm package carry that copy, and a bump without the file does not build. The format's version,
`DECLARATIONS_VERSION` in `src/declared.rs`, is semver: a file is readable while its major part
matches, so bump the major for a change old ascots can't read, the minor for an addition, and
re-upload every release's file after a major bump.

### Style format

The style format's version, `STYLE_VERSION` in `src/style.rs`, follows semver as ascot's own
version does. Each bump adds its row to the table in `STYLE.md` and writes the new version into
`style.json` and `STYLE.md`'s example.

### npm package

The JS bindings in `bindings/js/` are published as
[`@intersystems-community/ascot`](https://www.npmjs.com/package/@intersystems-community/ascot);
the language server depends on them.

```sh
cd bindings/js
npm install   # first time only
npm run build
npm run format
```

To test against another checkout without publishing, `npm run build && npm link`
here, then `npm link @intersystems-community/ascot` there.

### Releasing

Pushing a `v*.*.*` tag builds the `ascot` binary for Linux, macOS (Intel and
Apple silicon) and Windows, attaches them and `style.json` to a GitHub release, publishes the
`tygr-objectscript-macros`, `tygr-objectscript` and `ascot` crates to crates.io at the versions in their
`Cargo.toml`s, and publishes the npm package at the version in
`bindings/js/package.json`; bump those by hand first. crates.io rejects a
version that is already published, so every tagged release needs a new version
of all three crates.

## License

Contributions are dual licensed under [Apache-2.0](LICENSE-APACHE) and
[MIT](LICENSE-MIT), without any additional terms or conditions.
