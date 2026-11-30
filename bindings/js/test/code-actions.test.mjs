import assert from "node:assert/strict";
import { test } from "node:test";
import { IrisContext, createWorkspace } from "../dist/index.js";

const tick = () => new Promise((resolve) => setTimeout(resolve, 0));

// A host that answers after a real wait: the export that asked suspends until it does.
class SlowContext extends IrisContext {
  asked = [];
  async getCls(cls) {
    await tick();
    this.asked.push(cls);
    return undefined;
  }
  async getInc(name) {
    await tick();
    this.asked.push(name);
    return undefined;
  }
}

// No `diagnostics` call comes first: `codeActions` is what checks the document, and the check asks
// the host for the class the workspace lacks.
test("codeActions on a document not yet checked waits for the host's answers", async () => {
  const host = new SlowContext();
  const workspace = await createWorkspace(host, { command: { case: "pascal" } });
  const uri = "Demo.Fix.cls";
  await workspace.open(
    uri,
    "Class Demo.Fix\n{\nClassMethod Run()\n{\n set o = ##class(Demo.Lib).%New()\n}\n}\n",
  );
  const range = { start: { line: 4, character: 1 }, end: { line: 4, character: 4 } };
  const actions = await workspace.codeActions(uri, range);
  assert.deepEqual(
    actions.map((action) => action.title),
    ["Command keyword `set` should be written `Set`"],
  );
  assert.ok(host.asked.includes("Demo.Lib"));
});

// `format` is not listed as async in scripts/build.sh, so it may never ask the host: it reads the
// text as written, where a check would fetch the include file the workspace lacks.
test("format on a document not yet checked asks the host nothing", async () => {
  const host = new SlowContext();
  const workspace = await createWorkspace(host, { command: { case: "pascal" } });
  const uri = "Demo.mac";
  await workspace.open(uri, "ROUTINE Demo\n#include Missing\nRun() {\n set x = 1\n}\n");
  const edits = await workspace.format(uri, { tabSize: 4, insertSpaces: true });
  assert.deepEqual(
    edits.map((edit) => edit.newText),
    ["Set"],
  );
  assert.deepEqual(host.asked, []);
});
