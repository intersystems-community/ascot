// Checks the wasm binding against a live IRIS instance, given as `ASCOT_TEST_IRIS`
// (`http://user:password@host:port`); the live tests are skipped when it's unset.
import assert from "node:assert/strict";
import { describe, test } from "node:test";
import { gzipSync } from "node:zlib";
import * as ascot from "../dist/index.js";

const { Atelier, createWorkspace } = ascot;

// The two Atelier REST API requests over `fetch`, in the `%SYS` namespace.
class FetchAtelier extends Atelier {
  constructor(url, namespace = "%SYS") {
    super();
    const { username, password, origin, pathname } = new URL(url);
    const api = `${origin}${pathname.replace(/\/$/, "")}/api/atelier/v8`;
    this.base = `${api}/${encodeURIComponent(namespace)}`;
    this.headers = {
      Authorization: `Basic ${Buffer.from(`${decodeURIComponent(username)}:${decodeURIComponent(password)}`).toString("base64")}`,
      "Content-Type": "application/json",
    };
  }

  async query(sql, params) {
    const response = await fetch(`${this.base}/action/query`, {
      method: "POST",
      headers: this.headers,
      body: JSON.stringify({ query: sql, parameters: params }),
    });
    if (!response.ok) throw new Error(`query: HTTP ${response.status}`);
    const body = await response.json();
    return JSON.stringify(body.result?.content ?? []);
  }

  async getDoc(name, version) {
    const response = await fetch(`${this.base}/doc/${encodeURIComponent(name)}`, {
      headers: version === undefined ? this.headers : { ...this.headers, "If-None-Match": version },
    });
    if (response.status === 304) return { tag: "unchanged" };
    if (response.status === 404) return { tag: "absent" };
    if (!response.ok) throw new Error(`doc: HTTP ${response.status}`);
    const { content: lines = [], ts = "" } = (await response.json()).result ?? {};
    return { tag: "content", val: { text: lines.join("\n"), version: ts } };
  }

  async send(method, path, body) {
    const response = await fetch(`${this.base}/${path}`, {
      method,
      headers: this.headers,
      body: JSON.stringify(body),
    });
    const errors = (await response.json()).status?.errors;
    assert.ok(response.ok && !errors?.length, `${method} ${path}: HTTP ${response.status}`);
  }
}

class DeadAtelier extends Atelier {
  async query() {
    throw new Error("IRIS is down");
  }
  async getDoc() {
    throw new Error("IRIS is down");
  }
}

const uri = "Demo.Check.cls";
const text = [
  "Class Demo.Check",
  "{",
  "ClassMethod Run()",
  "{",
  " Set o = ##class(%DynamicObject).%New()",
  ' Write o.%Get("a")',
  " Do %SYSAPI^%SYS.API",
  " Do NoSuchLabel^%SYS.API",
  "}",
  "}",
  "",
].join("\n");

test("the diagnostics filter chooses what is reported", async () => {
  const workspace = await createWorkspace("none", undefined, ["off:all"]);
  await workspace.open("T.mac", "ROUTINE T\nTest() {\n Write x\n}\n");
  assert.deepEqual(await workspace.diagnostics("T.mac"), []);
  await workspace.setDiagnostics(["on:A7095"]);
  assert.deepEqual(
    (await workspace.diagnostics("T.mac")).map((d) => d.code),
    ["A7095"],
  );
  await assert.rejects(workspace.setDiagnostics(["off:Z1"]));
});

test("diagnostics, code actions and symbols come in LSP's shapes", async () => {
  const workspace = await createWorkspace("none", { command: { form: "long" } });
  const text = "Class Demo.Shapes\n{\nClassMethod Run() [ Deprecated ]\n{\n w 1\n}\n}\n";
  await workspace.open("file:///Shapes.cls", text);
  const [diagnostic, ...rest] = await workspace.diagnostics("file:///Shapes.cls");
  assert.deepEqual(rest, []);
  const range = { start: { line: 4, character: 1 }, end: { line: 4, character: 2 } };
  const lineStart = { line: 4, character: 0 };
  assert.deepEqual(diagnostic, {
    message: diagnostic.message,
    range,
    relatedInformation: [],
    severity: 2,
    code: "S2839",
    codeDescription: { href: diagnostic.codeDescription.href },
    source: "ascot",
    tags: [],
  });
  assert.match(diagnostic.codeDescription.href, /^https:.*\/S2839$/);
  await workspace.open(
    "Tags.mac",
    "ROUTINE Tags\nMain\n #if 0\n write 1\n #endif\n do $zu(68, 6), $zu(5)\n quit\n",
  );
  assert.deepEqual(
    (await workspace.diagnostics("Tags.mac")).map((d) => [d.code, d.tags]),
    [
      ["A4418", [2]],
      ["A4418", [2]],
      ["A5541", [1]],
    ],
  );
  assert.deepEqual(await workspace.codeActions("file:///Shapes.cls", range), [
    {
      title: diagnostic.message,
      kind: "quickfix",
      diagnostics: [diagnostic],
      edit: { changes: { "file:///Shapes.cls": [{ range, newText: "Write" }] } },
    },
    {
      title: "Turn off S2839 for this line",
      kind: "quickfix",
      diagnostics: [diagnostic],
      edit: {
        changes: {
          "file:///Shapes.cls": [
            { range: { start: lineStart, end: lineStart }, newText: " #; @ascot: off:S2839\n" },
          ],
        },
      },
    },
  ]);
  const [root, ...others] = await workspace.documentSymbol("file:///Shapes.cls");
  assert.deepEqual(others, []);
  assert.deepEqual([root.name, root.kind, root.tags], ["Demo.Shapes", 5, []]);
  assert.deepEqual(
    root.children.map(({ name, kind, tags }) => [name, kind, tags]),
    [["Run", 6, [1]]],
  );
  assert.equal(await workspace.documentSymbol("file:///None.cls"), undefined);
  const found = await workspace.workspaceSymbol("run");
  assert.deepEqual(found, [
    {
      name: "Run",
      kind: 6,
      tags: [1],
      location: { uri: "file:///Shapes.cls", range: root.children[0].selectionRange },
      containerName: "ClassMethod • Demo.Shapes",
    },
  ]);
});

test("a class name in an inlay hint's label is a part with the class's location", async () => {
  const workspace = await createWorkspace("none");
  const circle = 'Class Demo.Circle\n{\nClassMethod Make() As Demo.Circle\n{\n Quit ""\n}\n}\n';
  await workspace.open("file:///Circle.cls", circle);
  const use =
    "Class Demo.Use\n{\nClassMethod Run()\n{\n Set c = ##class(Demo.Circle).Make()\n}\n}\n";
  await workspace.open("file:///Use.cls", use);
  const start = { line: 0, character: 0 };
  const hints = await workspace.inlayHint("file:///Use.cls", { start, end: start });
  const range = { start: { line: 0, character: 6 }, end: { line: 0, character: 17 } };
  assert.deepEqual(
    hints.map((hint) => hint.label),
    [
      [
        { value: "As ", location: undefined },
        { value: "Demo.Circle", location: { uri: "file:///Circle.cls", range } },
      ],
    ],
  );
});

test("the member query lists the inherited members with their classes", async () => {
  class Host extends ascot.IrisContext {
    async getCls(name) {
      if (name !== "Lib.Stored") return undefined;
      const kind = { tag: "method", val: { normal: [] } };
      const member = { doc: "", name: "Save", aliases: [], deprecated: false, final: false, kind };
      return { doc: "", name, extends: [], members: [member], include: [], propertyClass: [] };
    }
  }
  const workspace = await createWorkspace(new Host());
  await workspace.open(
    "Base.cls",
    "Class Demo.Base Extends Lib.Stored\n{\nMethod Open()\n{\n}\n}\n",
  );
  await workspace.open(
    "Child.cls",
    "Class Demo.Child Extends Demo.Base\n{\nMethod Close()\n{\n}\n}\n",
  );
  const members = async (cls, query) =>
    (await workspace.queryMem(cls, query)).map((m) => [m.origin, m.name, m.uri]);
  assert.deepEqual(await members("Demo.Child", ""), [
    ["Demo.Child", "Close", "Child.cls"],
    ["Demo.Base", "Open", "Base.cls"],
    ["Lib.Stored", "Save", undefined],
  ]);
  assert.deepEqual(await members("Lib.Stored", "S"), [["Lib.Stored", "Save", undefined]]);
});

test("setting the style or the filter in force stales nothing", async () => {
  const style = () => ({ command: { form: "long" } });
  const workspace = await createWorkspace("none", style(), ["off:hint"]);
  await workspace.open("T.mac", "ROUTINE T\nTest() {\n w 1\n}\n");
  assert.deepEqual(await workspace.setStyle(style()), []);
  assert.deepEqual(await workspace.setDiagnostics(["off:hint"]), []);
  assert.deepEqual(await workspace.setStyle(style(), "\t"), ["T.mac"]);
  assert.deepEqual(await workspace.setDiagnostics([]), ["T.mac"]);
});

test("a style of another format version is refused and the style in force stays", async () => {
  const refused = /this style is format "0\.3\.0"; this ascot reads "0\.1\.0"/;
  await assert.rejects(
    createWorkspace("none", { version: "0.3.0", command: { form: "long" } }),
    refused,
  );
  const workspace = await createWorkspace("none", { version: "0.1.0", command: { form: "long" } });
  await assert.rejects(workspace.setStyle({ version: "0.3.0" }), refused);
  const renamed =
    /`requireDescription\.minBodyLines` was renamed `requireDescription\.minBodyCommands`/;
  await assert.rejects(workspace.setStyle({ requireDescription: { minBodyLines: 5 } }), renamed);
  // What a style file is refused for on the command line, in the same words.
  for (const [style, refused] of [
    [{ maxCommandsPerLine: "one" }, /invalid type: string "one", expected u32/],
    [{ requireDescription: {} }, /missing field `minBodyCommands`/],
    [["command"], /invalid length 1, expected struct Style/],
    [{ comand: { form: "long" } }, /unknown field `comand`/],
  ])
    await assert.rejects(workspace.setStyle(style), refused);
  await workspace.open("T.mac", "ROUTINE T\nTest() {\n w 1\n}\n");
  assert.deepEqual(
    (await workspace.diagnostics("T.mac")).map((d) => d.code),
    ["S2839"],
  );
});

// The second call validates what the first took from the server.
async function check(atelier) {
  const workspace = await createWorkspace(atelier);
  await workspace.open(uri, text);
  const diagnostics = async () =>
    (await workspace.diagnostics(uri)).map((d) => [d.severity, d.code, d.message]);
  const first = await diagnostics();
  assert.deepEqual(await diagnostics(), first);
  return first;
}

// The numbers are the README's; tests/iris.rs has the other properties live.
describe(
  "a live IRIS",
  { skip: !process.env.ASCOT_TEST_IRIS && "ASCOT_TEST_IRIS is unset" },
  () => {
    const url = process.env.ASCOT_TEST_IRIS;

    test("1. current answers: system classes and routines are asked about again at a second call", async () => {
      assert.deepEqual(await check(new FetchAtelier(url)), [
        [1, "A6851", "Cannot find label 'NoSuchLabel' in routine '%SYS.API'"],
      ]);
    });

    test("3. followed changes: a class compiled again on the server is checked against again", async () => {
      const atelier = new FetchAtelier(url, "USER");
      const name = "AscotLive.Wasm";
      const compiled = async (method) => {
        const content = [`Class ${name}`, "{", "", `ClassMethod ${method}()`, "{", "}", "", "}"];
        await atelier.send("PUT", `doc/${name}.cls?ignoreConflict=1`, { enc: false, content });
        await atelier.send("POST", "action/compile?flags=ck", [`${name}.cls`]);
      };
      try {
        await compiled("Foo");
        const workspace = await createWorkspace(["latest", atelier]);
        await workspace.open("Use.mac", `ROUTINE Use\n\tDo ##class(${name}).Foo()\n\tQuit\n`);
        const messages = async () => (await workspace.diagnostics("Use.mac")).map((d) => d.message);
        assert.deepEqual(await messages(), []);
        await compiled("Bar");
        assert.deepEqual(await messages(), [
          `Cannot find member 'Foo' in Class '${name}'; did you mean: Bar?`,
        ]);
      } finally {
        await atelier.send("DELETE", `doc/${name}.cls`).catch(() => {});
      }
    });

    test("what getDoc rests on: a ts, 304 to that ts, 404 without the document", async () => {
      const atelier = new FetchAtelier(url);
      const { tag, val } = await atelier.getDoc("%occStatus.inc");
      assert.equal(tag, "content");
      assert.deepEqual(await atelier.getDoc("%occStatus.inc", val.version), { tag: "unchanged" });
      assert.equal((await atelier.getDoc("%occStatus.inc", "another")).tag, "content");
      assert.deepEqual(await atelier.getDoc("NoSuch.inc"), { tag: "absent" });
    });
  },
);

// Without an env, the bundled pre-built declarations of the newest IRIS release stand in for a
// server; `"none"` is no environment at all, and a class outside the workspace is an error.
test("the bundled declarations are the default; none is the strictest check", async () => {
  const source = [
    "Class Demo.Status",
    "{",
    "ClassMethod M() As %Status",
    "{",
    " Quit $$$OK",
    "}",
    "}",
    "",
  ].join("\n");
  const run = async (...env) => {
    const workspace = await createWorkspace(...env);
    await workspace.open("Demo.Status.cls", source);
    return (await workspace.diagnostics("Demo.Status.cls")).map((d) => [d.severity, d.code]);
  };
  assert.match(ascot.LATEST_RELEASE, /^\d{4}\.\d+$/);
  assert.deepEqual(await run(), []);
  assert.deepEqual(await run("latest"), []);
  // Without an environment, the return type `%Status` is a class outside the workspace too.
  assert.deepEqual(await run("none"), [
    [1, "A8061"],
    [1, "A2797"],
  ]);
});

// A declaration file's bytes stand in for a server too, gzipped as the asset ships or not.
test("a declaration file's bytes are the environment; none is the strictest check", async () => {
  const declarations = JSON.stringify({
    version: "1.0.0",
    namespace: "%SYS",
    classes: {
      "%Library.String": { header: "Class %String [ ClassType = datatype ]", members: [] },
      "Demo.Lib": {
        header: "Class Demo.Lib",
        members: [{ header: "ClassMethod Hello() As %String" }],
      },
    },
    includes: {},
    routines: {},
  });
  const source = [
    "Class Demo.Use",
    "{",
    "ClassMethod M() As %String",
    "{",
    " Quit ##class(Demo.Lib).Hello()",
    "}",
    "}",
    "",
  ].join("\n");
  const run = async (env) => {
    const workspace = await createWorkspace(env);
    await workspace.open("Demo.Use.cls", source);
    return (await workspace.diagnostics("Demo.Use.cls")).map((d) => [d.severity, d.code]);
  };
  assert.deepEqual(await run(new Uint8Array(gzipSync(declarations))), []);
  assert.deepEqual(await run(new TextEncoder().encode(declarations)), []);
  assert.deepEqual(await run("none"), [
    [1, "A8061"],
    [1, "A8061"],
  ]);
});

test("a request that fails leaves what it was for taken on trust, saying why", async () => {
  const information = (what) => [
    3,
    "A4471",
    `Cannot look up ${what} on the IRIS instance (IRIS is down), so it is taken on trust`,
  ];
  // One for each call into the routine.
  assert.deepEqual((await check(new DeadAtelier())).sort(), [
    information("class '%Library.DynamicObject'"),
    information("routine '%SYS.API'"),
    information("routine '%SYS.API'"),
  ]);
  // A quick fix asked for first runs the check itself, and so is the call that waits for the host.
  const workspace = await createWorkspace(new DeadAtelier(), { command: { form: "long" } });
  await workspace.open(uri, text.replace("Set", "s"));
  const at = { line: 4, character: 1 };
  assert.equal((await workspace.codeActions(uri, { start: at, end: at })).length, 2);
  // So does a format asked for first.
  const fresh = await createWorkspace(new DeadAtelier(), { command: { form: "long" } });
  await fresh.open(uri, text.replace("Set", "s"));
  assert.equal((await fresh.format(uri)).length, 1);
  // No list only for no style: the host then formats its own way.
  assert.deepEqual(await fresh.format("NotOpen.cls"), []);
  assert.deepEqual(await fresh.setStyle(undefined), [uri]);
  assert.equal(await fresh.format(uri), undefined);
});

// Sources are asked in order, the first that holds a document answering for it; a declaration file
// that doesn't read is refused, and the sources in force stay.
test("a list of sources is asked in order; a bad declaration file is refused", async () => {
  const file = (method) =>
    new TextEncoder().encode(
      `{"version":"1.0.0","namespace":"%SYS","classes":{"%Library.String":{"header":"Class %String [ ClassType = datatype ]","members":[]},"Demo.Base":{"header":"Class Demo.Base","members":[{"header":"ClassMethod ${method}() As %String"}]}},"includes":{},"routines":{}}`,
    );
  const source =
    "Class Demo.Use\n{\nClassMethod M() As %String\n{\n Quit ##class(Demo.Base).Hello()\n}\n}\n";
  const codes = async (workspace) =>
    (await workspace.diagnostics("Demo.Use.cls")).map((d) => d.code);
  const workspace = await createWorkspace([file("Hello"), file("Hi")]);
  await workspace.open("Demo.Use.cls", source);
  assert.deepEqual(await codes(workspace), []);
  await workspace.setEnv([file("Hi"), file("Hello")]);
  assert.deepEqual(await codes(workspace), ["A3139"]);
  await assert.rejects(workspace.setEnv(new TextEncoder().encode("{}")), /declarations/);
  assert.deepEqual(await codes(workspace), ["A3139"]);
});
