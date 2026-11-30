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
// [{ severity: "error", message: "Expected return value of type '%Status' but got nothing",
//    range: { start: { line: 6, character: 5 }, ... }, relatedInformation: [...],
//    code: "A6781", codeDescription: "https://docs.rs/ascot/.../enum.TypeErrorKind.html#variant.ReturnNothingForX" }]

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
`/action/query` as a JSON array) and `getDoc` (the document `/doc/{name}`), and let ascot make
the lookups itself:

```ts
import { Atelier, type Doc } from "@intersystems-community/ascot";

class MyAtelier extends Atelier {
  override async getDoc(name: string, version: string | undefined): Promise<Doc> {
    return { tag: "absent" }; // GET /doc/{name}, e.g. with your own credentials and session
  }
}

const connected = await createWorkspace(new MyAtelier());
```

`getDoc` gives one of three answers. `{ tag: "content", val: { text, version } }` is the
document: its lines joined with `\n`, and Atelier's `ts` as its version. `{ tag: "unchanged" }`
says the document still is the `version` passed in, the one `content` last answered for it:
send it as `If-None-Match`, and IRIS answers 304 when it is. `{ tag: "absent" }` says there is
no such document, or no longer.

Answer every request from the server, never from a cache. ascot keeps what it learned and, at
each call of the workspace, asks whether what the call uses has changed: a class by one query
for all the classes of a document, a routine or include file by `getDoc` with its version. A
document that used something that changed is checked again at that call, without being edited,
so a host needs no cache or timer of its own.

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
| `setStyle(style?)`                              | every uri: a new style stales every check                                                   |
| `setInlayHints(options)`                        | every uri: a new spelling of the hints stales every check                                   |
| `setDiagnostics(filter)`                        | every uri: a new filter may change every report                                             |
| `diagnostics(uri)`                              | `Diagnostic[]`                                                                              |
| `inlayHint(uri, range)`                         | `InlayHint[]`                                                                               |
| `definition(uri, position)`                     | `LocationLink \| undefined`: the whole declaration to reveal, the name to select            |
| `references(uri, position, includeDeclaration)` | `Location[]`                                                                                |
| `hover(uri, position)`                          | markdown `string \| undefined`                                                              |
| `documentSymbol(uri)`                           | the class or routine and its members or labels                                              |
| `workspaceSymbol(query)`                        | classes and members across the workspace by prefix                                          |
| `format(uri, options)`                          | `TextEdit[] \| undefined`                                                                   |
| `codeActions(uri, range)`                       | `CodeAction[]`: a quick fix per style finding in the range the formatter would fix          |
| `queryCls(query)`                               | `[uri, ClassInfo][]` for classes by prefix                                                  |
| `queryMem(cls, query)`                          | `[uri, MemberInfo][]` for a class's members by prefix                                       |

All result types (`Diagnostic`, `Location`, `ClassInfo`, `MemberInfo`, ...) are exported
from the package.

Calls are serialized: one runs at a time, and the rest queue behind it, across every
`Workspace` created by this package, since they share one wasm instance.

## Bundling

The core wasm modules are read from this package's `lib/` directory at runtime, relative
to the wrapper's own location. If you bundle the JavaScript, copy `lib/*.core*.wasm` to a
`lib/` directory next to your bundle's output directory.

## License

MIT or Apache-2.0, at your option.
