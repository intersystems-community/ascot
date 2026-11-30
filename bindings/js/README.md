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
`/action/query` as a JSON array) and `getDoc` (the document `/doc/{name}`), and let ascot make
the lookups itself. Put `"latest"` or a declaration file ahead of it: a list of sources is asked
in order, the first that holds a document answering for it, and what the declarations answer
is never asked of the server.

```ts
import { Atelier, type Doc } from "@intersystems-community/ascot";

class MyAtelier extends Atelier {
  override async getDoc(name: string, version: string | undefined): Promise<Doc> {
    return { tag: "absent" }; // GET /doc/{name}, e.g. with your own credentials and session
  }
}

// The system classes and include files from the bundled declarations, your own from the server.
const connected = await createWorkspace(["latest", new MyAtelier()]);
```

`getDoc` gives one of three answers. `{ tag: "content", val: { text, version } }` is the
document: its lines joined with `\n`, and Atelier's `ts` as its version, `""` when the host has
none. `{ tag: "unchanged" }` says the document still is the `version` passed in, the one
`content` last answered for it: send it as `If-None-Match`, and IRIS answers 304 when it is. A
host may always answer `content` instead; `unchanged` only saves the transfer.
`{ tag: "absent" }` says there is no such document, or no longer.

Answer every request from the server, never from a cache: ascot keeps what it learned, so a
host needs no cache or timer of its own. With an `Atelier`, ascot guarantees this about the
server:

1. **Current answers.** `diagnostics`, `inlayHint`, `hover`, `definition`, `references` and
   `codeActions` read a document's check. What the check took from the server is read in that
   call or, where ascot holds a copy from an earlier call, asked about in that call before the
   answer is given, and the document is checked again if it has changed. `documentSymbol` and
   `workspaceSymbol` do so for the include files of the routines they outline, and
   `processDocs` for the checks it makes, as does the background checking (see [API](#api)),
   one document to a call. No other call asks the server anything. The exception is two open
   documents that declare one class or routine (a `.mac` and its `.int`, a class in two
   files): only what the one checked last took is asked about.
2. **Whole classes.** A class comes from several queries, and what ascot takes is of one
   compile: it makes the queries between two readings of the class's state (when it was
   compiled, when it was saved, how many members it has), takes the class only if the two
   readings agree and no compile is writing the class, and reads it again otherwise, three
   times at most. A class that keeps changing keeps what ascot holds of it until the next
   call, a copy or that there is no such class, and is a failed lookup when ascot holds
   nothing. A class whose compile failed is taken as that compile left it. Two things are not
   seen: a save that the whole read falls within, and that a class was saved since its
   compile, where IRIS answers some columns of the compiled class from its definition. Such a
   copy is replaced once the class is compiled.
3. **Followed changes.** A document that used a class, routine, include file or SQL table or
   procedure that has changed on the server is checked again at its next call that reads a
   check, without being edited; so is one checked while a lookup failed, once the server
   answers. A class has changed when it is compiled; a routine when it is compiled, or saved
   if it was never compiled; an include file when it is saved. The other documents that used
   what changed are checked again in the background, or at their own next call if that comes
   first, and no call returns their uris: a host that shows diagnostics asks for them again
   for the documents it shows.
4. **Not gone while compiling.** IRIS removes a class's compiled row while it compiles the
   class, and answers 404 for a document while it saves it. So a class ascot holds is missing
   only once its definition is gone too, a table or procedure stands while the class it stood
   for has a definition and no compiled row, and a routine or include file is missing only
   once a second request finds none either. A class ascot first meets without its compiled
   row is reported missing at that call.
5. **Bounded asking.** With nothing changed, a call that reads a check asks about each name
   the document took once: one query for all the classes (one for every 300), one `getDoc`
   for each include file, one to three requests for each routine, and one or two queries for
   each SQL name. A document that took nothing from the server asks nothing, and what a source
   ahead of the `Atelier` answers is never asked of it. What has changed costs more: a name
   that seems gone is asked about again before that is believed, and a class compiled since
   is read, in six queries, eighteen at most while it keeps changing and three while a compile
   is writing it. With an `Atelier` alone, every system include file is asked about at every
   such call for a class: 46 requests on IRIS 2026.2. A document checked in the background
   costs what a call that checked it would: eight routines that call the same five classes
   cost 37 requests, the 30 queries that read the classes and one query for each routine
   after the first, and once a call finds one of the classes changed, one query for each of
   the other seven.
6. **Failure.** A request that fails changes nothing ascot holds: the call answers from what
   it held and the next asks again, and after two failed requests a call asks about nothing
   more that it holds. What could not be looked up is reported as taken on trust (`A4471`)
   and asked once in that call. Every such call waits for the server, so a request must fail
   quickly when the server is unreachable.
7. **Native builds.** The `ascot` command line and its LSP and MCP servers hold what they
   learned for an hour and ask about none of it: nothing above applies to them.

`setEnv` takes what `createWorkspace` takes, a declaration file's bytes among them, as in
`[fs.readFileSync(".ascot/iris-community-2026.2.ascot.decls"), new MyAtelier()]`, and rejects a
declaration file that doesn't read, the sources in force staying.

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
whose `indent.unit` isn't spaces or a tab; `setStyle` then leaves the style in force.
[STYLE.md](https://github.com/intersystems-community/ascot/blob/main/STYLE.md#version) says
which versions an ascot reads. A key that `Style` doesn't declare is ignored, where the command
line refuses a style file that holds one, and a value that `Style`'s types refuse, such as a
`version` that is a number or a `form` that is none of its cases, is a `TypeError` raised before
the version is looked at.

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
| `setStyle(style)`                               | every uri: a new style, or `undefined` for none, stales every check; rejects an invalid one |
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
| `format(uri, options)`                          | `TextEdit[] \| undefined`                                                                   |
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

The checking makes lookups the host did not ask for, and asks an `Atelier` about what each
document it checks took from the server, as a call does. A lookup must therefore settle, since
every later call waits behind it; and one that fails leaves what it was for taken on trust, as
in any call, until `setEnv` or an edit stales that check or, with an `Atelier`, a call that
reads it asks again.

Dispose of a workspace that is no longer needed, `workspace[Symbol.dispose]()`: one that is
only dropped is checked to the end first. Waiting for the 300 ms never keeps a Node process
alive, but checking that has begun can, until it is done.

## License

MIT or Apache-2.0, at your option.
