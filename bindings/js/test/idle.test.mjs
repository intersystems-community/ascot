// Documents are checked while no call is made. A test waits on the host's side for that: asking
// the workspace is a call, which would put the checking off.
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { test } from "node:test";
import { createWorkspace, IrisContext } from "../dist/index.js";

// A class whose check looks its superclass up outside the workspace, once.
const cls = (name) => [`${name}.cls`, `Class Demo.${name} Extends Lib.${name}\n{\n}\n`];

// Records the classes it is asked for: a document checked is a lookup made.
class Host extends IrisContext {
  lookups = [];
  // A promise here holds every lookup until it resolves.
  gate;
  async getCls(name) {
    this.lookups.push(name);
    await this.gate;
    return undefined;
  }
}

async function until(done) {
  const deadline = Date.now() + 10_000;
  while (!done() && Date.now() < deadline) {
    await new Promise((resolve) => setTimeout(resolve, 10));
  }
}

test("documents are checked while no call is made", async () => {
  const host = new Host();
  const workspace = await createWorkspace(host);
  for (const name of ["A", "B", "C", "D"]) await workspace.open(...cls(name));
  assert.deepEqual(await workspace.processDocs(0), { processed: 0, total: 4 });
  await until(() => host.lookups.length === 4);
  assert.deepEqual(await workspace.processDocs(0), { processed: 4, total: 4 });
});

test("a call waits for the one document being checked, and runs before the next", async () => {
  const host = new Host();
  let release;
  host.gate = new Promise((resolve) => (release = resolve));
  const workspace = await createWorkspace(host);
  for (const name of ["A", "B", "C", "D"]) await workspace.open(...cls(name));
  await until(() => host.lookups.length === 1);
  workspace.open(...cls("Late"));
  const diagnostics = workspace.diagnostics("Late.cls");
  // The call's own lookup outlasts the timer, which finds a call running and leaves it be.
  host.gate = new Promise((resolve) => setTimeout(resolve, 100));
  release();
  await diagnostics;
  // Checked by now: the document that was being checked, then the call's own.
  assert.deepEqual(await workspace.processDocs(0), { processed: 2, total: 5 });
  assert.deepEqual(host.lookups.slice(1), ["Lib.Late"]);
});

test("every workspace is checked, and one disposed is passed over", async () => {
  const host = new Host();
  const workspaces = [];
  for (const name of ["A", "B", "C"]) {
    const workspace = await createWorkspace(host);
    await workspace.open(...cls(name));
    await workspace.open(...cls(`${name}2`));
    workspaces.push(workspace);
  }
  await workspaces.shift()[Symbol.dispose]();
  await until(() => host.lookups.length === 4);
  for (const workspace of workspaces) {
    assert.deepEqual(await workspace.processDocs(0), { processed: 2, total: 2 });
  }
});

test("a workspace checked to the end, disposed, or whose check fails is left alone", async (t) => {
  const host = new Host();
  // The idle checks made on a workspace are the calls of its own `processDocs`.
  const done = await createWorkspace(host);
  const checked = t.mock.method(done, "processDocs");
  await done.open(...cls("A"));
  const gone = await createWorkspace(host);
  const disposed = t.mock.method(gone, "processDocs");
  await gone[Symbol.dispose]();
  const failing = await createWorkspace(host);
  const failed = t.mock.method(failing, "processDocs", () => {
    throw new Error("the check failed");
  });
  await failing.open(...cls("F"));
  // Three documents, so three turns in which the others would be taken again.
  const more = await createWorkspace(host);
  for (const name of ["B", "C", "D"]) await more.open(...cls(name));
  await until(() => host.lookups.length === 4);
  assert.deepEqual(host.lookups.toSorted(), ["Lib.A", "Lib.B", "Lib.C", "Lib.D"]);
  assert.deepEqual(
    [checked, disposed, failed].map((steps) => steps.mock.callCount()),
    [1, 0, 1],
  );
});

// With nothing else to do, the process ends before the documents are checked.
test("a document left to check does not keep the process alive", () => {
  const script = `
    import { createWorkspace, IrisContext } from ${JSON.stringify(new URL("../dist/index.js", import.meta.url).href)};
    let lookups = 0;
    class Host extends IrisContext {
      async getCls() {
        lookups++;
        return undefined;
      }
    }
    const workspace = await createWorkspace(new Host());
    for (let i = 0; i < 50; i++) await workspace.open(\`C\${i}.cls\`, \`Class Demo.C\${i} Extends Lib.C\${i}\\n{\\n}\\n\`);
    process.on("exit", () => console.log(lookups));
  `;
  const lookups = execFileSync(process.execPath, ["--input-type=module", "-e", script], {
    encoding: "utf8",
  });
  assert.ok(Number(lookups) < 50, lookups);
});
