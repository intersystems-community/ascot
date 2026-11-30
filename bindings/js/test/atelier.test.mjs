// What ascot guarantees about the server behind a host's Atelier, through the wasm: the tests are
// grouped by the properties the README lists, under their numbers there. The server is one a test
// changes, which lists the requests made of it.
import assert from "node:assert/strict";
import { describe, test } from "node:test";
import { Atelier, createWorkspace } from "../dist/index.js";

// A server holding classes (their `TimeChanged`, their definition's as `defined`, and their class
// methods, `written` of them so far while a compile writes them; without a row while one is
// `compiling`) and documents (their `ts` and text).
class FakeAtelier extends Atelier {
  classes = new Map();
  docs = new Map();
  requests = [];
  down = false;

  request(request) {
    this.requests.push(request);
    if (this.down) throw new Error("IRIS is down");
  }

  // The requests made since this was last asked.
  asked() {
    return this.requests.splice(0);
  }

  async query(sql, params) {
    const [name] = params;
    const cls = this.classes.get(name);
    let rows = [];
    if (sql.startsWith("SELECT TimeChanged,")) {
      this.request(`state ${name}`);
      const members = cls?.written ?? cls?.methods.length;
      const state = { TimeChanged: cls?.version, Defined: cls?.defined ?? "", Members: members };
      if (cls && !cls.compiling) rows = [{ ...state, ClassCompileError: "" }];
    } else if (sql.startsWith("SELECT Name, TimeChanged")) {
      this.request(`versions ${params.join()}`);
      rows = [...new Set(params)]
        .filter((name) => this.classes.has(name) && !this.classes.get(name).compiling)
        .map((name) => ({ Name: name, TimeChanged: this.classes.get(name).version }));
    } else if (sql.includes("FROM %Dictionary.ClassDefinition")) {
      this.request(`defined ${name}`);
      if (cls) rows = [{ Name: name }];
    } else if (sql.includes("FROM %Dictionary.CompiledClass WHERE Name")) {
      this.request(`class ${name}`);
      if (cls) rows = [{ Name: name }];
    } else if (sql.includes("FROM %Dictionary.CompiledMethod WHERE Parent")) {
      this.request(`members ${name}`);
      rows = (cls?.methods ?? []).slice(0, cls?.written).map((method) => ({
        Parent: name,
        Name: method,
        MemberType: "method",
        Description: "",
        FormalSpec: "",
        ReturnType: "",
        ClassMethod: 1,
        Deprecated: 0,
      }));
      if (cls?.written < cls.methods.length) cls.written++;
    } else {
      this.request(`rows ${name}`);
    }
    return JSON.stringify(rows);
  }

  async getDoc(name, version) {
    this.request(version === undefined ? `doc ${name}` : `doc ${name} @${version}`);
    const doc = this.docs.get(name);
    if (!doc) return { tag: "absent" };
    if (doc.version === version) return { tag: "unchanged" };
    return { tag: "content", val: doc };
  }
}

const messages = async (workspace, uri) => (await workspace.diagnostics(uri)).map((d) => d.message);

const caller = "Class Demo.Use\n{\nClassMethod M()\n{\n Do ##class(Lib.A).Foo()\n}\n}\n";

// What reading a class asks: its rows, between two readings of its state.
const reading = (cls) =>
  ["state", "class", "members", "rows", "rows", "state"].map((request) => `${request} ${cls}`);

describe("1. current answers", () => {
  // The second document's first check meets the class as the first one's left it.
  test("a first check asks about the copy it met before it answers", async () => {
    const server = new FakeAtelier();
    server.classes.set("Lib.A", { version: "v1", methods: ["Foo"] });
    const workspace = await createWorkspace(server);
    await workspace.open("Use.cls", caller);
    assert.deepEqual(await messages(workspace, "Use.cls"), []);
    server.classes.set("Lib.A", { version: "v2", methods: ["Bar"] });
    await workspace.open("New.cls", caller.replace("Use", "New").replace("Foo", "Bar"));
    assert.deepEqual(await messages(workspace, "New.cls"), []);
  });
});

describe("2. whole classes", () => {
  // The compile has set `TimeChanged` and written one of the two methods; the other follows.
  test("a class whose members are being written is read again", async () => {
    const server = new FakeAtelier();
    server.classes.set("Lib.A", { version: "v1", methods: ["Bar", "Foo"], written: 1 });
    const workspace = await createWorkspace(server);
    await workspace.open("Use.cls", caller);
    assert.deepEqual(await messages(workspace, "Use.cls"), []);
    const twice = [...reading("Lib.A"), ...reading("Lib.A")];
    assert.deepEqual(server.asked(), ["doc %systemInclude.inc", ...twice]);
  });

  // The compile gives the class its definition's `TimeChanged` until its own members are written.
  test("a class whose own members a compile is writing is not taken", async () => {
    const server = new FakeAtelier();
    server.classes.set("Lib.A", { version: "saved", defined: "saved", methods: [] });
    const workspace = await createWorkspace(server);
    await workspace.open("Use.cls", caller);
    assert.deepEqual(await messages(workspace, "Use.cls"), [
      "Cannot look up class 'Lib.A' on the IRIS instance (it kept changing while it was read), so it is taken on trust",
    ]);
    server.classes.set("Lib.A", { version: "v1", defined: "saved", methods: ["Foo"] });
    assert.deepEqual(await messages(workspace, "Use.cls"), []);
  });
});

describe("3. followed changes", () => {
  test("a class changed on the server is checked against again, unedited", async () => {
    const server = new FakeAtelier();
    server.classes.set("Lib.A", { version: "v1", methods: ["Foo"] });
    const workspace = await createWorkspace(server);
    await workspace.open("Use.cls", caller);
    assert.deepEqual(await messages(workspace, "Use.cls"), []);
    assert.deepEqual(server.asked(), ["doc %systemInclude.inc", ...reading("Lib.A")]);
    // Unchanged, a call costs the class's version, and the include that may have appeared.
    assert.deepEqual(await messages(workspace, "Use.cls"), []);
    assert.deepEqual(server.asked(), ["versions Lib.A", "doc %systemInclude.inc"]);
    server.classes.set("Lib.A", { version: "v2", methods: ["Bar"] });
    assert.deepEqual(await messages(workspace, "Use.cls"), [
      "Cannot find member 'Foo' in Class 'Lib.A'; did you mean: Bar?",
    ]);
    assert.deepEqual(server.asked(), [
      "versions Lib.A",
      ...reading("Lib.A"),
      "doc %systemInclude.inc",
    ]);
    // One that is gone is a change, and one that is there again.
    server.classes.delete("Lib.A");
    assert.deepEqual(await messages(workspace, "Use.cls"), [
      "Cannot find class 'Lib.A' in the workspace or on the IRIS instance",
    ]);
    server.classes.set("Lib.A", { version: "v3", methods: ["Foo"] });
    assert.deepEqual(await messages(workspace, "Use.cls"), []);
  });

  test("a routine changed on the server has its labels read again", async () => {
    const server = new FakeAtelier();
    const routine = (version, label) =>
      server.docs.set("Util.mac", { version, text: `ROUTINE Util\n${label}()\n\tQuit\n` });
    routine("t1", "Foo");
    const workspace = await createWorkspace(server);
    await workspace.open("Main.mac", "ROUTINE Main\n\tDo Foo^Util()\n\tQuit\n");
    assert.deepEqual(await messages(workspace, "Main.mac"), []);
    assert.deepEqual(server.asked(), ["doc Util.int", "doc Util.mac"]);
    routine("t2", "Bar");
    assert.deepEqual(await messages(workspace, "Main.mac"), [
      "Cannot find label 'Foo' in routine 'Util'",
    ]);
    assert.deepEqual(server.asked(), ["doc Util.int", "doc Util.mac @t1"]);
  });
});

describe("4. not gone while compiling", () => {
  // A compile removes the row of its class until it ends.
  test("a class without a row is gone only if its definition is", async () => {
    const server = new FakeAtelier();
    server.classes.set("Lib.A", { version: "v1", methods: ["Foo"] });
    const workspace = await createWorkspace(server);
    await workspace.open("Use.cls", caller);
    assert.deepEqual(await messages(workspace, "Use.cls"), []);
    server.asked();
    const gone = ["versions Lib.A", "defined Lib.A", "doc %systemInclude.inc"];
    server.classes.get("Lib.A").compiling = true;
    assert.deepEqual(await messages(workspace, "Use.cls"), []);
    assert.deepEqual(server.asked(), gone);
    server.classes.delete("Lib.A");
    assert.deepEqual(await messages(workspace, "Use.cls"), [
      "Cannot find class 'Lib.A' in the workspace or on the IRIS instance",
    ]);
    assert.deepEqual(server.asked(), gone);
  });

  // A save removes the document for an instant.
  test("a document is gone only if a second request finds none either", async () => {
    const server = new FakeAtelier();
    server.docs.set("Macros.inc", { version: "t1", text: "ROUTINE Macros [Type=INC]\n" });
    const workspace = await createWorkspace(server);
    await workspace.open("Main.mac", "ROUTINE Main\n#include Macros\n\tQuit\n");
    assert.deepEqual(await messages(workspace, "Main.mac"), []);
    server.asked();
    server.docs.delete("Macros.inc");
    const missing = await messages(workspace, "Main.mac");
    assert.ok(
      missing.some((m) => m.startsWith("Cannot find include file 'Macros'")),
      missing.join(),
    );
    assert.deepEqual(server.asked(), ["doc Macros.inc @t1", "doc Macros.inc @t1"]);
  });
});

describe("5. bounded asking", () => {
  test("a call asks one query about all the classes a document took from the server", async () => {
    const server = new FakeAtelier();
    const classes = Array.from({ length: 30 }, (_, i) => `Lib.C${i + 1}`);
    for (const cls of classes) server.classes.set(cls, { version: "v1", methods: ["Foo"] });
    const calls = classes.map((cls) => `\tDo ##class(${cls}).Foo()\n`).join("");
    const workspace = await createWorkspace(server);
    await workspace.open("Many.mac", `ROUTINE Many\n${calls}\tQuit\n`);
    await workspace.open("More.mac", `ROUTINE More\n${calls}\tQuit\n`);
    await workspace.open("None.mac", "ROUTINE None\n\tQuit\n");
    assert.deepEqual(await messages(workspace, "Many.mac"), []);
    assert.equal(server.asked().length, 30 * 6);
    // The list is filled to 32 names with one of them again.
    assert.deepEqual(await messages(workspace, "Many.mac"), []);
    const [versions, ...more] = server.asked();
    const asked = versions.replace("versions ", "").split(",");
    assert.equal(asked.length, 32);
    assert.deepEqual([...new Set(asked)].sort(), classes.toSorted());
    assert.deepEqual(more, []);
    // Another document's first check takes the classes as they are held, then asks the one query.
    assert.deepEqual(await messages(workspace, "More.mac"), []);
    assert.equal(server.asked().length, 1);
    // Other calls are requests like it; a document that took nothing from the server asks nothing.
    const start = { line: 0, character: 0 };
    await workspace.inlayHint("Many.mac", { start, end: start });
    assert.equal(server.asked().length, 1);
    assert.deepEqual(await messages(workspace, "None.mac"), []);
    assert.deepEqual(server.asked(), []);
    // A class that changed is read again on top of the query.
    server.classes.set("Lib.C7", { version: "v2", methods: ["Foo", "Bar"] });
    assert.deepEqual(await messages(workspace, "Many.mac"), []);
    assert.deepEqual(server.asked().slice(1), reading("Lib.C7"));
  });

  test("getDoc is given the version it last answered, and may answer unchanged", async () => {
    const server = new FakeAtelier();
    const include = (version, define) =>
      server.docs.set("Macros.inc", {
        version,
        text: `ROUTINE Macros [Type=INC]\n#define ${define}\n`,
      });
    include("t1", 'GREETING "hi"');
    const workspace = await createWorkspace(server);
    await workspace.open(
      "Main.mac",
      "ROUTINE Main\n#include Macros\n\tWrite $$$GREETING\n\tQuit\n",
    );
    assert.deepEqual(await messages(workspace, "Main.mac"), []);
    assert.deepEqual(server.asked(), ["doc Macros.inc"]);
    assert.deepEqual(await messages(workspace, "Main.mac"), []);
    assert.deepEqual(server.asked(), ["doc Macros.inc @t1"]);
    // Another version is another text, and the routine is expanded again.
    include("t2", "OTHER 1");
    assert.deepEqual(await messages(workspace, "Main.mac"), [
      "The macro 'GREETING' is undefined; did you mean: OTHER?",
    ]);
    assert.deepEqual(server.asked(), ["doc Macros.inc @t1"]);
  });

  test("a class a declaration file ahead answers is never asked of the server", async () => {
    const server = new FakeAtelier();
    server.classes.set("Lib.A", { version: "v1", methods: ["Bar"] });
    const declarations = new TextEncoder().encode(
      '{"version":"1.0.0","namespace":"%SYS","classes":{"Lib.A":{"header":"Class Lib.A","members":[{"header":"ClassMethod Foo()"}]}},"includes":{},"routines":{}}',
    );
    const workspace = await createWorkspace([declarations, server]);
    await workspace.open("Use.cls", caller);
    assert.deepEqual(await messages(workspace, "Use.cls"), []);
    assert.deepEqual(await messages(workspace, "Use.cls"), []);
    const asked = server.asked();
    assert.ok(!asked.some((request) => request.includes("Lib.A")), asked.join());
  });
});

describe("6. failure", () => {
  test("a server that fails is asked twice in a call, and again at the next", async () => {
    const server = new FakeAtelier();
    server.classes.set("Lib.A", { version: "v1", methods: ["Foo"] });
    const workspace = await createWorkspace(server);
    await workspace.open("Use.cls", caller);
    assert.deepEqual(await messages(workspace, "Use.cls"), []);
    server.classes.set("Lib.A", { version: "v2", methods: ["Bar"] });
    server.down = true;
    server.asked();
    // The check stands.
    assert.deepEqual(await messages(workspace, "Use.cls"), []);
    assert.deepEqual(server.asked(), ["versions Lib.A", "doc %systemInclude.inc"]);
    // A check made meanwhile takes what it cannot look up on trust, until the server answers.
    await workspace.open("New.cls", caller.replace("Use", "New").replace("Lib.A", "Lib.B"));
    assert.deepEqual(await messages(workspace, "New.cls"), [
      "Cannot look up class 'Lib.B' on the IRIS instance (IRIS is down), so it is taken on trust",
    ]);
    server.down = false;
    assert.deepEqual(await messages(workspace, "New.cls"), [
      "Cannot find class 'Lib.B' in the workspace or on the IRIS instance",
    ]);
    assert.deepEqual(await messages(workspace, "Use.cls"), [
      "Cannot find member 'Foo' in Class 'Lib.A'; did you mean: Bar?",
    ]);
  });

  // A string, as a JavaScript host may answer by mistake: it would trap the wasm instance.
  test("an answer of getDoc that is no Doc is a failed lookup, and the workspace goes on", async () => {
    const text = "ROUTINE Macros [Type=INC]\n";
    class Loose extends Atelier {
      answer = text;
      async query() {
        return "[]";
      }
      async getDoc() {
        return this.answer;
      }
    }
    const host = new Loose();
    const workspace = await createWorkspace(host);
    await workspace.open("Main.mac", "ROUTINE Main\n#include Macros\n\tQuit\n");
    const failed = (await messages(workspace, "Main.mac")).join();
    assert.match(
      failed,
      /Cannot look up include file 'Macros' .*getDoc answered with other than a Doc/,
    );
    host.answer = { tag: "content", val: { text } };
    assert.equal((await messages(workspace, "Main.mac")).join(), failed);
    host.answer = { tag: "content", val: { text, version: "t1" } };
    assert.deepEqual(await messages(workspace, "Main.mac"), []);
  });
});
