// Documents are checked once the host has made no call for `QUIET_MS`. A test waits on the host's
// side for that: asking the workspace how far it is would start the checking at once.
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { test } from "node:test";
import { createWorkspace, IrisContext } from "../dist/index.js";

const QUIET_MS = 300;
// Whether the quiet time lies between two times; a timer fires up to a millisecond early.
const quiet = (from, to) => to - from > QUIET_MS - 1;

// A class whose check looks its superclass up outside the workspace, once.
const cls = (name) => [`${name}.cls`, `Class Demo.${name} Extends Lib.${name}\n{\n}\n`];

// Records the classes it is asked for, and when: a document checked is a lookup made.
class Host extends IrisContext {
  lookups = [];
  times = [];
  // A promise here holds every lookup until it resolves.
  gate;
  async getCls(name) {
    this.lookups.push(name);
    this.times.push(performance.now());
    await this.gate;
    return undefined;
  }
}

async function until(done, every = 10) {
  const deadline = Date.now() + 10_000;
  while (!(await done()) && Date.now() < deadline) {
    await new Promise((resolve) => setTimeout(resolve, every));
  }
}

test("documents are checked back to back once no call has been made for the quiet time", async () => {
  const host = new Host();
  const workspace = await createWorkspace(host);
  const start = performance.now();
  for (let i = 0; i < 40; i++) await workspace.open(...cls(`C${i}`));
  await until(() => host.lookups.length === 40);
  const [first, last] = [host.times[0], host.times.at(-1)];
  assert.ok(quiet(start, first));
  // A tenth of what the quiet time between every two would come to.
  assert.ok(last - first < (40 * QUIET_MS) / 10, `${last - first} ms`);
  assert.deepEqual(await workspace.processDocs(0), { processed: 40, total: 40 });
});

test("a call made during the pass waits for one document at most and puts the rest off", async () => {
  const host = new Host();
  let release;
  host.gate = new Promise((resolve) => (release = resolve));
  const workspace = await createWorkspace(host);
  for (const name of ["A", "B", "C", "D"]) await workspace.open(...cls(name));
  await until(() => host.lookups.length === 1);
  workspace.open(...cls("Late"));
  const diagnostics = workspace.diagnostics("Late.cls");
  // The call's own lookup outlasts the timer, which finds a call running and leaves it be.
  let ended;
  host.gate = new Promise((resolve) =>
    setTimeout(() => resolve((ended = performance.now())), QUIET_MS + 50),
  );
  release();
  await diagnostics;
  // Checked by now: the document that was being checked, then the call's own.
  assert.deepEqual(host.lookups.slice(1), ["Lib.Late"]);
  await until(() => host.lookups.length === 5);
  assert.ok(quiet(ended, host.times[2]));
  assert.deepEqual(await workspace.processDocs(0), { processed: 5, total: 5 });
});

test("asking how far the checking is does not put it off", async () => {
  const host = new Host();
  const workspace = await createWorkspace(host);
  for (let i = 0; i < 40; i++) await workspace.open(...cls(`C${i}`));
  let progress;
  await until(async () => {
    progress = await workspace.processDocs(0);
    return progress.processed === progress.total;
  }, 20);
  assert.deepEqual(progress, { processed: 40, total: 40 });
});

test("the pass goes on after a document the host checked itself", async () => {
  const host = new Host();
  let release;
  host.gate = new Promise((resolve) => (release = resolve));
  const workspace = await createWorkspace(host);
  for (const name of ["A", "B", "C", "D"]) await workspace.open(...cls(name));
  await until(() => host.lookups.length === 1);
  const ahead = workspace.processDocs(1);
  // The host's check outlasts the timer of the pass, so only its end can arm another.
  host.gate = new Promise((resolve) => setTimeout(resolve, 50));
  release();
  assert.deepEqual(await ahead, { processed: 2, total: 4 });
  await until(() => host.lookups.length === 4);
  assert.equal(host.lookups.length, 4);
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
test("the wait for the quiet time does not keep the process alive", () => {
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
