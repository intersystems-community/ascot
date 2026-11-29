// What ascot holds of a host's Atelier is trusted for five seconds, then validated against it:
// checked with a server the test changes, on a clock the test moves.
import assert from "node:assert/strict";
import { test } from "node:test";
import { Atelier, createWorkspace } from "../dist/index.js";

// A server holding classes (their `TimeChanged` and class methods) and documents (their `ts`
// and text), which lists the requests made of it.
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
    if (sql.startsWith("SELECT TimeChanged")) {
      this.request(`version ${name}`);
      if (cls) rows = [{ TimeChanged: cls.version }];
    } else if (sql.includes("FROM %Dictionary.CompiledClass WHERE Name")) {
      this.request(`class ${name}`);
      if (cls) rows = [{ Name: name, TimeChanged: cls.version }];
    } else if (sql.includes("FROM %Dictionary.CompiledMethod WHERE Parent")) {
      this.request(`members ${name}`);
      rows = (cls?.methods ?? []).map((method) => ({
        Parent: name,
        Name: method,
        MemberType: "method",
        Description: "",
        FormalSpec: "",
        ReturnType: "",
        ClassMethod: 1,
        Deprecated: 0,
      }));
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

// The clock ascot reads, moved by the test alone.
function clock(t) {
  let now = 0;
  t.mock.method(performance, "now", () => now);
  return (ms) => (now += ms);
}

const messages = async (workspace, uri) => (await workspace.diagnostics(uri)).map((d) => d.message);

const caller = "Class Demo.Use\n{\nClassMethod M()\n{\n Do ##class(Lib.A).Foo()\n}\n}\n";

test("a class changed on the server is checked against again, unedited", async (t) => {
  const wait = clock(t);
  const server = new FakeAtelier();
  server.classes.set("Lib.A", { version: "v1", methods: ["Foo"] });
  const workspace = await createWorkspace(server);
  await workspace.open("Use.cls", caller);
  assert.deepEqual(await messages(workspace, "Use.cls"), []);
  // Within the window the change is not seen, and nothing is asked.
  server.classes.set("Lib.A", { version: "v2", methods: ["Bar"] });
  server.asked();
  wait(4999);
  assert.deepEqual(await messages(workspace, "Use.cls"), []);
  assert.deepEqual(server.asked(), []);
  wait(1);
  assert.deepEqual(await messages(workspace, "Use.cls"), [
    "Cannot find member 'Foo' in Class 'Lib.A'; did you mean: Bar?",
  ]);
  server.classes.delete("Lib.A");
  wait(5000);
  assert.deepEqual(await messages(workspace, "Use.cls"), [
    "Cannot find class 'Lib.A' in the workspace or on the IRIS instance",
  ]);
  server.classes.set("Lib.A", { version: "v3", methods: ["Foo"] });
  wait(5000);
  assert.deepEqual(await messages(workspace, "Use.cls"), []);
  // Unchanged, the class costs its version alone.
  server.asked();
  wait(5000);
  assert.deepEqual(await messages(workspace, "Use.cls"), []);
  const asked = server.asked();
  assert.ok(asked.includes("version Lib.A"), asked.join());
  assert.ok(!asked.includes("class Lib.A"), asked.join());
});

test("getDoc is given the version it last answered, and may answer unchanged", async (t) => {
  const wait = clock(t);
  const server = new FakeAtelier();
  const include = (version, define) =>
    server.docs.set("Macros.inc", {
      version,
      text: `ROUTINE Macros [Type=INC]\n#define ${define}\n`,
    });
  include("t1", 'GREETING "hi"');
  const workspace = await createWorkspace(server);
  await workspace.open("Main.mac", "ROUTINE Main\n#include Macros\n\tWrite $$$GREETING\n\tQuit\n");
  assert.deepEqual(await messages(workspace, "Main.mac"), []);
  assert.deepEqual(server.asked(), ["doc Macros.inc"]);
  wait(5000);
  assert.deepEqual(await messages(workspace, "Main.mac"), []);
  assert.deepEqual(server.asked(), ["doc Macros.inc @t1"]);
  // Another version is another text, and the routine is expanded again.
  include("t2", "OTHER 1");
  wait(5000);
  assert.deepEqual(await messages(workspace, "Main.mac"), [
    "The macro 'GREETING' is undefined; did you mean: OTHER?",
  ]);
  assert.deepEqual(server.asked(), ["doc Macros.inc @t1"]);
  server.docs.delete("Macros.inc");
  wait(5000);
  const missing = await messages(workspace, "Main.mac");
  assert.ok(
    missing.some((m) => m.startsWith("Cannot find include file 'Macros'")),
    missing.join(),
  );
  assert.deepEqual(server.asked(), ["doc Macros.inc @t2"]);
});

test("a routine changed on the server has its labels read again", async (t) => {
  const wait = clock(t);
  const server = new FakeAtelier();
  const routine = (version, label) =>
    server.docs.set("Util.mac", { version, text: `ROUTINE Util\n${label}()\n\tQuit\n` });
  routine("t1", "Foo");
  const workspace = await createWorkspace(server);
  await workspace.open("Main.mac", "ROUTINE Main\n\tDo Foo^Util()\n\tQuit\n");
  assert.deepEqual(await messages(workspace, "Main.mac"), []);
  assert.deepEqual(server.asked(), ["doc Util.int", "doc Util.mac"]);
  routine("t2", "Bar");
  wait(5000);
  assert.deepEqual(await messages(workspace, "Main.mac"), [
    "Cannot find label 'Foo' in routine 'Util'",
  ]);
  assert.deepEqual(server.asked(), ["doc Util.int", "doc Util.mac @t1"]);
});

test("a validation that fails keeps the answer; a first lookup that fails says so", async (t) => {
  const wait = clock(t);
  const server = new FakeAtelier();
  server.classes.set("Lib.A", { version: "v1", methods: ["Foo"] });
  const workspace = await createWorkspace(server);
  await workspace.open("Use.cls", caller);
  assert.deepEqual(await messages(workspace, "Use.cls"), []);
  server.down = true;
  wait(5000);
  server.asked();
  assert.deepEqual(await messages(workspace, "Use.cls"), []);
  assert.ok(server.asked().includes("version Lib.A"));
  // Not asked again within the next window.
  wait(4999);
  assert.deepEqual(await messages(workspace, "Use.cls"), []);
  assert.deepEqual(server.asked(), []);
  await workspace.open("Use.cls", caller.replace("Lib.A", "Lib.B"));
  assert.deepEqual(await messages(workspace, "Use.cls"), [
    "Cannot look up class 'Lib.B' on the IRIS instance (IRIS is down), so it is taken on trust",
  ]);
});

test("a class a declaration file ahead answers is never asked of the server", async (t) => {
  const wait = clock(t);
  const server = new FakeAtelier();
  server.classes.set("Lib.A", { version: "v1", methods: ["Bar"] });
  const declarations = new TextEncoder().encode(
    '{"version":"1.0.0","namespace":"%SYS","classes":{"Lib.A":{"header":"Class Lib.A","members":[{"header":"ClassMethod Foo()"}]}},"includes":{},"routines":{}}',
  );
  const workspace = await createWorkspace([declarations, server]);
  await workspace.open("Use.cls", caller);
  assert.deepEqual(await messages(workspace, "Use.cls"), []);
  wait(5000);
  assert.deepEqual(await messages(workspace, "Use.cls"), []);
  const asked = server.asked();
  assert.ok(!asked.some((request) => request.includes("Lib.A")), asked.join());
});

// A code action reads the check, which asks the server when it is made and when it is validated.
test("a code action is answered when its check asks the server", async (t) => {
  const wait = clock(t);
  const server = new FakeAtelier();
  server.classes.set("Lib.A", { version: "v1", methods: ["Foo"] });
  const workspace = await createWorkspace(server, { command: { form: "long" } });
  await workspace.open("Use.cls", caller);
  const range = { start: { line: 4, character: 0 }, end: { line: 4, character: 30 } };
  assert.deepEqual(await workspace.codeActions("Use.cls", range), []);
  assert.ok(server.asked().includes("class Lib.A"));
  wait(5000);
  assert.deepEqual(await workspace.codeActions("Use.cls", range), []);
  assert.ok(server.asked().includes("version Lib.A"));
});
