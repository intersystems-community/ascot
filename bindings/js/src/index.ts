import * as fs from "node:fs";
import type * as wit from "../generated/interfaces/iris-ascot-common.js";
import type {
	ClassInfo,
	RoutineInfo,
	Source,
	Style,
	TextEdit,
} from "../generated/interfaces/iris-ascot-common.js";
import type { Doc } from "../generated/interfaces/iris-ascot-imported.js";
// Written by scripts/build.sh: the bundled declarations, as a `new URL("./file", import.meta.url)`,
// the one form of asset reference a bundler resolves at build time and carries into its output.
import { file as declarations, release } from "../lib/declarations.js";
import { Atelier, IrisContext } from "./imports.js";

export type * from "../generated/interfaces/iris-ascot-common.js";
export type { Doc, DocText } from "../generated/interfaces/iris-ascot-imported.js";
export { Atelier, IrisContext };

type Root = typeof import("../generated/ascot.js");
type RawWorkspace = InstanceType<Root["exported"]["Workspace"]>;

/** Every method of the wasm `Workspace`, as `createWorkspace` hands it out: all async, since
 * `serialize` below queues each call behind the previous one. */
export type Workspace = {
	[
		K in Exclude<keyof RawWorkspace, "setEnv" | "setStyle" | keyof typeof LSP>
	]: RawWorkspace[K] extends (...args: infer A) => infer R
		? (...args: A) => Promise<Awaited<R>>
		: RawWorkspace[K];
} & {
	[K in keyof typeof LSP]: (
		...args: Parameters<RawWorkspace[K]>
	) => Promise<ReturnType<(typeof LSP)[K]>>;
} & {
	/** Replaces the sources; every uri comes back stale. Takes what `createWorkspace` takes, and
	 * rejects for a declaration file that doesn't read, the sources in force staying. */
	setEnv(iris?: Env | Env[]): Promise<string[]>;
	/** Replaces the style; every uri comes back stale, or none when the style and unit equal those
	 * in force. `indentUnit` is the host's indentation, spaces or a tab: it indents a line a fix
	 * adds when the style states no `indent.unit`. */
	setStyle(style?: Style, indentUnit?: string): Promise<string[]>;
};

/** LSP's `DiagnosticSeverity`: 1 error, 2 warning, 3 information, 4 hint. */
export type DiagnosticSeverity = (typeof SEVERITIES)[wit.DiagnosticSeverity];
const SEVERITIES = { error: 1, warning: 2, information: 3, hint: 4 } as const;

/** LSP's `DiagnosticTag`: 1 for unused code, which an editor fades, 2 for deprecated code. */
export type DiagnosticTag = (typeof TAGS)[wit.DiagnosticTag];
const TAGS = { unnecessary: 1, deprecated: 2 } as const;

/** LSP's `Diagnostic`. */
export type Diagnostic = Omit<wit.Diagnostic, "severity" | "codeDescription" | "tags"> & {
	severity: DiagnosticSeverity;
	codeDescription: { href: string };
	tags: DiagnosticTag[];
	source: "ascot";
};

/** LSP's `WorkspaceEdit`. */
export type WorkspaceEdit = { changes: Record<string, TextEdit[]> };

/** LSP's `CodeAction`. */
export type CodeAction = Omit<wit.CodeAction, "diagnostics" | "edit"> & {
	diagnostics: Diagnostic[];
	edit?: WorkspaceEdit;
};

/** LSP's `SymbolKind`. */
export type SymbolKind = (typeof SYMBOL_KINDS)[wit.SymbolKind];
const SYMBOL_KINDS = {
	module: 2,
	class: 5,
	method: 6,
	property: 7,
	interface: 11,
	function: 12,
	constant: 14,
	array: 18,
	object: 19,
	key: 20,
	struct: 23,
	event: 24,
} as const;

type Symbol<T> = Omit<T, "kind" | "deprecated"> & {
	kind: SymbolKind;
	/** LSP's `SymbolTag`: `[1]` when deprecated. */
	tags: 1[];
};

/** LSP's `DocumentSymbol`. */
export type DocumentSymbol = Symbol<wit.SymbolInfo> & { children?: DocumentSymbol[] };

/** LSP's `SymbolInformation`. */
export type WorkspaceSymbol = Symbol<wit.WorkspaceSymbol>;

const toDiagnostic = (d: wit.Diagnostic): Diagnostic => ({
	...d,
	severity: SEVERITIES[d.severity],
	codeDescription: { href: d.codeDescription },
	tags: d.tags.map((tag) => TAGS[tag]),
	source: "ascot",
});

function toSymbol<T extends { kind: wit.SymbolKind; deprecated: boolean }>({
	kind,
	deprecated,
	...rest
}: T): Symbol<T> {
	return { ...rest, kind: SYMBOL_KINDS[kind], tags: deprecated ? [1] : [] };
}

// What these calls return, made LSP's: a host passes it to its client as it is.
const LSP = {
	diagnostics: (found: wit.Diagnostic[]): Diagnostic[] => found.map(toDiagnostic),
	codeActions: (actions: wit.CodeAction[]): CodeAction[] =>
		actions.map((action) => ({
			...action,
			diagnostics: action.diagnostics.map(toDiagnostic),
			edit: action.edit && { changes: Object.fromEntries(action.edit.changes) },
		})),
	documentSymbol: (symbol?: wit.DocumentSymbol): DocumentSymbol[] | undefined =>
		symbol && [{ ...toSymbol(symbol.root), children: symbol.members.map(toSymbol) }],
	workspaceSymbol: (symbols: wit.WorkspaceSymbol[]): WorkspaceSymbol[] => symbols.map(toSymbol),
};

/** Where ascot resolves what the workspace doesn't contain: `"latest"` (the default), the
 * pre-built declarations of the newest IRIS release this package knows, bundled with it; the
 * host's own lookups; an Atelier connection; a declaration file's bytes, gzipped or not; or
 * `"none"`, no environment at all, so that everything outside the workspace is an error. A list
 * of these is asked in order, the first that holds a document answering for it: a declaration
 * file before an `Atelier` reads the system classes from the file and your own from the server. */
export type Env = "latest" | IrisContext | Atelier | Uint8Array | "none";

let bundled: Uint8Array | undefined;
function bundledDeclarations(): Uint8Array {
	bundled ??= fs.readFileSync(declarations);
	return bundled;
}

/** The IRIS release whose declarations `"latest"` stands for, e.g. `"2026.2"`. */
export const LATEST_RELEASE: string = release;

// jco's glue instantiates the wasm as it loads, from its own `new URL("./ascot.core.wasm",
// import.meta.url)`, with the classes above as the host; loaded lazily so that a failure is
// `createWorkspace`'s to report, not this module's.
const wasm: Promise<Root> = import("../generated/ascot.js");
wasm.catch(() => {});

// jco's jspi glue allows only one in-flight suspended call per component instance --
// overlapping calls (e.g. diagnostics() and hover() both awaiting a REST round trip)
// trip its exclusive-lock check. Every `Workspace` this package creates shares the same
// wasm instance, so this queue is module-wide, not per-Workspace.
let tail: Promise<void> = Promise.resolve();

async function queued<T>(call: () => T): Promise<Awaited<T>> {
	const prev = tail;
	let release!: () => void;
	tail = new Promise<void>((resolve) => (release = resolve));
	await prev;
	try {
		return await call();
	} finally {
		release();
	}
}

// The workspaces that may hold a document without a current check. `QUIET_MS` after the host's
// last call their documents are checked one after another, a timer of 0 between two letting a
// call in: a later request finds the work done, and waits for one document at most.
const unchecked = new Set<RawWorkspace>();
const QUIET_MS = 300;
const BUSY = Symbol();
let timer: ReturnType<typeof setTimeout> | undefined;

function arm(ms: number) {
	clearTimeout(timer);
	timer = setTimeout(checkOne, ms);
	// The quiet time never keeps a Node process alive. A pass under way can, to its end: a check
	// that suspended on a lookup leaves jco's timers referenced for some 10 ms, and the next
	// begins within them. A browser's timer is a number.
	timer.unref?.();
}

async function checkOne() {
	// `tail` still pending is a call queued or running, which arms the timer as it completes.
	if ((await Promise.race([tail, BUSY])) === BUSY) return;
	const [workspace] = unchecked;
	if (!workspace) return;
	unchecked.delete(workspace);
	try {
		const { processed, total } = await queued(() => workspace.processDocs(1));
		if (processed < total) unchecked.add(workspace);
	} catch {
		// Disposed, or the check failed: the workspace stays out.
	}
	if (unchecked.size) arm(0);
}

function serialize(instance: RawWorkspace): Workspace {
	return new Proxy(instance, {
		get(target, prop, receiver) {
			const value = Reflect.get(target, prop, receiver);
			if (typeof value !== "function") return value;
			return async (...args: unknown[]) => {
				if (prop === "setEnv") args = [envsOf((args[0] as Env | Env[] | undefined) ?? "latest")];
				try {
					const result = await queued(async () => {
						// jco's own lowering takes a wrong value for a default: a count that is a word reads as 0.
						if (prop === "setStyle" && args[0] != null)
							args[0] = (await wasm).exported.parseStyle(JSON.stringify(args[0]));
						return value.apply(target, args);
					});
					return Object.hasOwn(LSP, prop) ? LSP[prop as keyof typeof LSP](result) : result;
				} finally {
					// Left in, a disposed workspace would take a turn only to throw.
					if (prop === Symbol.dispose) unchecked.delete(target);
					else unchecked.add(target);
					// `processDocs` is the host asking how far the checking is, or sharing in it.
					arm(prop === "processDocs" ? 0 : QUIET_MS);
				}
			};
		},
	}) as unknown as Workspace;
}

/** A workspace whose calls run one at a time, resolving what it doesn't contain through `iris`.
 * While no call is made, its documents that have no current check are checked one at a time. */
export async function createWorkspace(
	iris: Env | Env[] = "latest",
	style?: Style,
	diagnostics?: string[],
): Promise<Workspace> {
	const root = await wasm;
	const workspace = serialize(new root.exported.Workspace());
	await workspace.setEnv(iris);
	if (style) await workspace.setStyle(style);
	if (diagnostics) await workspace.setDiagnostics(diagnostics);
	return workspace;
}

function envsOf(iris: Env | Env[]) {
	return (Array.isArray(iris) ? iris : [iris]).flatMap((env) =>
		env === "none" ? [] : [envOf(env)],
	);
}

function envOf(iris: Exclude<Env, "none">) {
	if (iris === "latest") return { tag: "declarations" as const, val: bundledDeclarations() };
	if (iris instanceof Uint8Array) return { tag: "declarations" as const, val: iris };
	return iris instanceof Atelier
		? { tag: "atelier" as const, val: new FailingAtelier(iris) }
		: { tag: "context" as const, val: new FailingContext(iris) };
}

// jco rethrows a thrown `Error` to the caller, and hands ascot only a thrown `{ payload }` as the
// failure; so what the host throws becomes one.
class FailingContext extends IrisContext {
	constructor(private readonly inner: IrisContext) {
		super();
	}
	override getCls(cls: string): Promise<ClassInfo | undefined> {
		return payload(() => this.inner.getCls(cls));
	}
	override getInc(name: string): Promise<Source | undefined> {
		return payload(() => this.inner.getInc(name));
	}
	override getRtn(name: string): Promise<RoutineInfo | undefined> {
		return payload(() => this.inner.getRtn(name));
	}
}

class FailingAtelier extends Atelier {
	constructor(private readonly inner: Atelier) {
		super();
	}
	override query(sql: string, params: string[]): Promise<string> {
		return payload(() => this.inner.query(sql, params));
	}
	// An answer that is no `Doc` would trap the wasm instance, for every workspace.
	override getDoc(name: string, version: string | undefined): Promise<Doc> {
		return payload(async () => {
			const doc = await this.inner.getDoc(name, version);
			if (!isDoc(doc)) throw new Error("getDoc answered with other than a Doc");
			return doc;
		});
	}
	override docUri(name: string): Promise<string | undefined> {
		return this.inner.docUri(name);
	}
}

function isDoc(doc: Doc): boolean {
	if (doc?.tag !== "content") return doc?.tag === "unchanged" || doc?.tag === "absent";
	return typeof doc.val?.text === "string" && typeof doc.val.version === "string";
}

async function payload<T>(request: () => Promise<T>): Promise<T> {
	try {
		return await request();
	} catch (e) {
		throw { payload: e instanceof Error ? e.message : String(e) };
	}
}
