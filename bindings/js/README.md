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
// [{ severity: 1, message: "Returns nothing where '%Status' is declared", source: "ascot",
//    range: { start: { line: 6, character: 5 }, ... }, relatedInformation: [...], code: "A6781",
//    codeDescription: { href: "https://intersystems-community.github.io/ascot/.../A6781" } }]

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
import { Atelier, type Doc } from "@intersystems-community/ascot";

class MyAtelier extends Atelier {
  // GET /doc/{name}, with your own credentials and session.
  override async getDoc(name: string, version: string | undefined): Promise<Doc> {
    const response = await fetch(`${api}/doc/${encodeURIComponent(name)}`, {
      headers: version === undefined ? {} : { "If-None-Match": version },
      signal: AbortSignal.timeout(5000),
    });
    if (response.status === 304) return { tag: "unchanged" };
    if (response.status === 404) return { tag: "absent" };
    if (!response.ok) throw new Error(`HTTP ${response.status}`);
    const { content, ts } = (await response.json()).result;
    return { tag: "content", val: { text: content.join("\n"), version: ts } };
  }
}

// The bundled declarations first: what they answer is never asked of the server.
const connected = await createWorkspace(["latest", new MyAtelier()]);
```

A list of these is asked in order, the first source that holds a document answering for it, so
`createWorkspace([fs.readFileSync(".ascot/iris-community-2026.2.ascot.decls"), new MyAtelier()])`
reads the system classes from the file and your own from the server. `setEnv` takes the same, and
rejects a declaration file that doesn't read, the sources in force staying.

An `Atelier` must answer each request from the server, never from a cache: ascot keeps what it
learned. A request that fails must throw, and quickly, since the call waits for it. `getDoc` may
always answer `content`: `unchanged` saves the transfer.

In return, ascot guarantees:

1. **Current answers.** `diagnostics`, `inlayHint`, `hover`, `definition`, `references`,
   `format`, `codeActions`, `documentSymbol` and `workspaceSymbol` answer from what the server
   holds during the call: ascot asks about what it holds from an earlier call before it answers.
   `processDocs` and the [background checking](#api) ask the same about each document they
   check. No other call asks the server. _Limit:_ of two open documents that declare one class
   or routine (a `.mac` and its `.int`, a class in two files), this holds only for the one
   checked last.
2. **Whole classes.** A class is taken from one compile, never from parts of two. While a
   compile keeps writing it, a call answers from what ascot held of it, or reports the class
   as taken on trust (`A4471`) if it held nothing. _Limit:_ a class saved since its compile
   may be taken partly as saved, until it is compiled again.
3. **Followed changes.** A document is checked again at its next call, unedited, once what it
   uses has changed on the server. A class changes, with the tables and procedures it
   projects, when it is compiled; an include file when it is saved; a routine when it is
   compiled, or saved if it has no `.mac` or was never compiled. ascot does not poll the
   server, and no call returns the uris a change there stales, as `open` does for an edit: ask
   again for the diagnostics of the documents you show.
4. **Not gone while compiling.** A class ascot has found is not reported missing while the
   server compiles it, nor is the table or procedure it projects. A routine or include file
   it has found is reported missing only once a second request finds none either. _Limit:_
   what ascot first meets during its compile or save may be reported missing until a later
   call finds it.
5. **Bounded asking.** With nothing changed, a call asks once about each name its document
   uses from the server, and `references` about those of every document: one query for all
   the classes (300 to a query), one `getDoc` for each include file, up to three requests for
   each routine and up to two queries for each SQL table or procedure. A class is read in six
   queries when first met and after each compile, eighteen at most if it changes meanwhile.
   With no declarations ahead of it, an `Atelier` is also asked at each call on a `.cls`
   about the system include files every class includes: 46 requests on IRIS 2026.2.
6. **Failure.** A request that fails changes nothing ascot holds: the call answers from that,
   and the next call asks again. After two failed requests a call asks no more about what
   ascot holds; a name it meets for the first time is still asked once, and reported as taken
   on trust (`A4471`) until the server answers.
7. **Native builds.** None of this applies to the `ascot` command line or its LSP and MCP
   servers.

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
`requireDescription.minBodyLines`, which format `0.1.0` renamed `minBodyCommands`.

Load every file of a project into one `Workspace` so cross-file references resolve, and
call `open` again on each edit. `close(uri)` removes a document; a closed editor tab is
usually not a removal, so keep the on-disk text open instead.

## API

`createWorkspace(iris?, style?, diagnostics?)` returns a `Workspace` whose methods mirror the engine's
exports, all returning promises. Positions and ranges are zero-based line/character pairs,
as in the Language Server Protocol, and what `diagnostics`, `codeActions`, `documentSymbol` and
`workspaceSymbol` return is the protocol's own, for a server to pass on as it is: a severity
and a symbol kind are its numbers, a deprecated symbol has its `tags: [1]`, and a code action's
`edit.changes` is its map from uri to edits.

| Method                                          | Returns                                                                                     |
| ----------------------------------------------- | ------------------------------------------------------------------------------------------- |
| `open(uri, text)`                               | uris whose analysis is now stale                                                            |
| `close(uri)`                                    | uris whose analysis is now stale                                                            |
| `setEnv(iris?)`                                 | every uri: new sources stale all analysis; rejects for a declaration file that doesn't read |
| `setStyle(style, indentUnit?)`                  | every uri, none for the style in force; `undefined` is no style; rejects an invalid one     |
| `setInlayHints(options)`                        | every uri: a new spelling of the hints stales every check                                   |
| `setDiagnostics(filter)`                        | every uri: a new filter may change every report; none for the filter in force               |
| `processDocs(n)`                                | `Progress`: checks up to `n` documents that have no current check; `0` only reports         |
| `diagnostics(uri)`                              | LSP `Diagnostic[]`, their `source` `"ascot"`                                                |
| `inlayHint(uri, range)`                         | `InlayHint[]`                                                                               |
| `definition(uri, position)`                     | `LocationLink \| undefined`: the whole declaration to reveal, the name to select            |
| `references(uri, position, includeDeclaration)` | `Location[]`                                                                                |
| `hover(uri, position)`                          | markdown `string \| undefined`                                                              |
| `documentSymbol(uri)`                           | LSP `DocumentSymbol[] \| undefined`: the class or routine over its members or labels        |
| `workspaceSymbol(query)`                        | LSP `SymbolInformation[]`: what has the query in its name, ignoring ASCII case              |
| `format(uri)`                                   | `TextEdit[]`; `undefined` exactly when no style is in force, for the host to format itself  |
| `codeActions(uri, range)`                       | LSP `CodeAction[]`: a quick fix per style finding in the range the formatter would fix      |
| `queryCls(query)`                               | `[uri, ClassInfo][]` for classes by prefix                                                  |
| `queryMem(cls, query)`                          | `MemberInfo[]`: a class's members by prefix, the inherited ones included                    |

All result types (`Diagnostic`, `Location`, `ClassInfo`, `MemberInfo`, ...) are exported
from the package.

A `definition` whose `targetRange` ends at 0:0 has no place in the workspace: `targetUri` is
the server's document, as the host named it, and the host asks the server where in it the
declaration is.

`queryMem` takes a class in the workspace or outside it and needs no walk of `Extends` by the
host: each member has the class that declares it as its `origin` and that class's document, if
there is one, as its `uri`, and a member the class overrides is left out, as are the methods
IRIS generates. It answers from what ascot holds of a class on the server, and reads one it has
not met.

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
With an `Atelier`, the document's next call asks again.

Dispose of a workspace that is no longer needed, `workspace[Symbol.dispose]()`: one that is
only dropped is checked to the end first. Waiting for the 300 ms never keeps a Node process
alive, but checking that has begun can, until it is done.

## License

MIT or Apache-2.0, at your option.
