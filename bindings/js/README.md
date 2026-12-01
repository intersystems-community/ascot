# @intersystems-community/ascot

[ascot](https://github.com/intersystems-community/ascot) is a type checker and code
intelligence engine for InterSystems ObjectScript. This package is its WebAssembly build
for Node and other JavaScript hosts, with a small TypeScript wrapper. It is the engine
behind the InterSystems Language Server's ascot features; it does not include the `ascot`
command-line tool.

```sh
npm install @intersystems-community/ascot
```

## Usage

An ES module whose wasm and declarations are files beside the code, which a bundler such as
webpack carries into its output and finds again at run time, with no configuration.

````ts
import { createWorkspace } from "@intersystems-community/ascot";

const ws = await createWorkspace(); // checks against the bundled declarations of IRIS 2026.2

// `open` is both open and edit: it stores the raw text (the kind comes from the uri's
// extension: .cls, .mac, .int, .inc) and returns the uris whose cached analysis is now
// stale, this one and anything that includes or references it.
await ws.open("file:///T.cls", `Class T Extends %RegisteredObject
{
ClassMethod M() As %Status
{
 Set x = 1
 Write x
 Quit
}
}
`);

await ws.diagnostics("file:///T.cls");
// [{ severity: "error", message: "Returns nothing where '%Status' is declared",
//    range: { start: { line: 6, character: 5 }, ... }, relatedInformation: [...],
//    code: "A6781", codeDescription: "https://intersystems-community.github.io/ascot/.../A6781" }]

await ws.hover("file:///T.cls", { line: 5, character: 7 }); // the `x` being written
// "```objectscript\n%DataType = 1\n```"
````

Documents that aren't in the workspace resolve, by default, against the pre-built declarations
of the newest IRIS Community release this package knows (`LATEST_RELEASE`), bundled with it
(4 MB). To answer those lookups yourself instead, extend `IrisContext`, override the lookups
you can answer, and pass an instance:

```ts
import { IrisContext, type ClassInfo } from "@intersystems-community/ascot";

class MyIris extends IrisContext {
  override async getCls(cls: string): Promise<ClassInfo | undefined> {
    return undefined; // look `cls` up, e.g. over IRIS's REST API
  }
}

const connected = await createWorkspace(new MyIris());
```

Or extend `Atelier` with the two Atelier REST API requests, `query` (the rows of
`/action/query` as a JSON array) and `getDoc` (the text of `/doc/{name}`), and let ascot make
the lookups itself:

```ts
import { Atelier } from "@intersystems-community/ascot";

class MyAtelier extends Atelier {
  override async getDoc(name: string): Promise<string | undefined> {
    return undefined; // GET /doc/{name}, e.g. with your own credentials and session
  }
}

const connected = await createWorkspace(new MyAtelier());
```

A list of these is asked in order, the first source that holds a document answering for it, so
`createWorkspace([fs.readFileSync(".ascot/iris-community-2026.2.ascot.decls"), new MyAtelier()])`
reads the system classes from the file and your own from the server. `setEnv` takes the same, and
rejects a declaration file that doesn't read, the sources in force staying.

`createWorkspace` takes an optional second argument, a `Style` applied to every document:

```ts
const strict = await createWorkspace(undefined, { command: { form: "long" }, function: { case: "pascal" }, commandDo: { form: "short" } });
```

and an optional third, the diagnostics filter as `ascot analyze -d` takes it, `VERB:TARGETS`
values applied in order:

```ts
const quiet = await createWorkspace(undefined, undefined, ["off:hint,information"]);
```

`createWorkspace` and `setStyle` reject a style whose `version` this package doesn't read or
whose `indent.unit` isn't spaces or a tab; `setStyle` then leaves the style in force. Its
second argument is the host's own indentation unit, such as the editor's when the user set
one: it indents the lines a fix adds when the style states no `indent.unit`, and switches no
rule on.
[STYLE.md](https://github.com/intersystems-community/ascot/blob/main/STYLE.md#version) says
which versions an ascot reads. A key that `Style` doesn't declare is ignored, where the command
line refuses a style file that holds one, and a value that `Style`'s types refuse, such as a
`version` that is a number or a `form` that is none of its cases, is a `TypeError` raised before
the version is looked at. One undeclared key is rejected as the command line rejects it:
`requireDescription.minBodyLines`, which format `0.2.0` renamed `minBodyCommands`.

Load every file of a project into one `Workspace` so cross-file references resolve, and
call `open` again on each edit. `close(uri)` removes a document; a closed editor tab is
usually not a removal, so keep the on-disk text open instead.

## API

`createWorkspace(iris?, style?, diagnostics?)` returns a `Workspace` whose methods mirror the engine's
exports, all returning promises. Positions and ranges are zero-based line/character pairs,
as in the Language Server Protocol.

| Method                                          | Returns                                                                                     |
| ----------------------------------------------- | ------------------------------------------------------------------------------------------- |
| `open(uri, text)`                               | uris whose analysis is now stale                                                            |
| `close(uri)`                                    | uris whose analysis is now stale                                                            |
| `setEnv(iris?)`                                 | every uri: new sources stale all analysis; rejects for a declaration file that doesn't read |
| `setStyle(style, indentUnit?)`                  | every uri: a new style, or `undefined` for none, stales every check; rejects an invalid one |
| `setInlayHints(options)`                        | every uri: a new spelling of the hints stales every check                                   |
| `setDiagnostics(filter)`                        | every uri: a new filter may change every report                                             |
| `processDocs(n)`                                | `Progress`: checks up to `n` documents that have no current check; `0` only reports         |
| `diagnostics(uri)`                              | `Diagnostic[]`                                                                              |
| `inlayHint(uri, range)`                         | `InlayHint[]`                                                                               |
| `definition(uri, position)`                     | `LocationLink \| undefined`: the whole declaration to reveal, the name to select            |
| `references(uri, position, includeDeclaration)` | `Location[]`                                                                                |
| `hover(uri, position)`                          | markdown `string \| undefined`                                                              |
| `documentSymbol(uri)`                           | the class or routine and its members or labels                                              |
| `workspaceSymbol(query)`                        | classes, routines, members and labels whose name contains the query, ignoring ASCII case    |
| `format(uri)`                                   | `TextEdit[] \| undefined`                                                                   |
| `codeActions(uri, range)`                       | `CodeAction[]`: a quick fix per style finding in the range the formatter would fix          |
| `queryCls(query)`                               | `[uri, ClassInfo][]` for classes by prefix                                                  |
| `queryMem(cls, query)`                          | `[uri, MemberInfo][]` for a class's members by prefix                                       |

All result types (`Diagnostic`, `Location`, `ClassInfo`, `MemberInfo`, ...) are exported
from the package.

Calls are serialized: one runs at a time, and the rest queue behind it, across every
`Workspace` created by this package, since they share one wasm instance.

Documents are also checked in the background: once no call has been made for 300 ms, the
package checks those that have no current check, one after another, so that a later
`references` or `diagnostics` finds the work done. A call never waits for more than the one
document in progress, and puts the rest off by the same 300 ms. The host calls nothing;
`processDocs(0)` reports the progress, as `processed` of `total` documents, and
`processDocs(n)` lets a host check ahead itself. After either, the checking starts or goes on
at once.

The checking makes lookups the host did not ask for. A lookup must therefore settle, since
every later call waits behind it; and one that fails leaves what it was for taken on trust, as
in any call, until `setEnv` or an edit stales that check.

Dispose of a workspace that is no longer needed, `workspace[Symbol.dispose]()`: one that is
only dropped is checked to the end first. Waiting for the 300 ms never keeps a Node process
alive, but checking that has begun can, until it is done.

## License

MIT or Apache-2.0, at your option.
