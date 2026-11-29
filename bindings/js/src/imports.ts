// What the wasm imports from its host: jco's glue takes these two classes and the clock from here
// (see `--map` in scripts/build.sh), and `createWorkspace` wraps a caller's subclass in them.
import type { ClassInfo, RoutineInfo, Source } from "../generated/interfaces/iris-ascot-common.js";
import type { Doc } from "../generated/interfaces/iris-ascot-imported.js";

/** Milliseconds on a clock that never goes back, by which ascot ages what it looked up. */
export function nowMs(): bigint {
	return BigInt(Math.floor(performance.now()));
}

/** What ascot asks about code outside the workspace. A failed lookup throws; ascot then takes
 * what it looked for on trust and says why. */
export class IrisContext {
	/** A class's own members and metadata. */
	async getCls(_cls: string): Promise<ClassInfo | undefined> {
		return undefined;
	}
	/** The text of `name.inc`. */
	async getInc(_name: string): Promise<Source | undefined> {
		return undefined;
	}
	/** The labels of routine `name`, `undefined` if there is no such routine. */
	async getRtn(_name: string): Promise<RoutineInfo | undefined> {
		return { labels: undefined, uri: undefined };
	}
}

/** The two Atelier REST API requests, for ascot to make `IrisContext`'s lookups with. A failed
 * request throws, like a failed lookup. Each request goes to the server: ascot holds what it
 * learned and decides when to ask again. */
export class Atelier {
	/** The rows of `/action/query` as a JSON array, each an object keyed by column name. */
	async query(_sql: string, _params: string[]): Promise<string> {
		throw new Error("no IRIS connection");
	}
	/** The document `/doc/{name}`: `content` with its text and Atelier's `ts` as its version;
	 * `unchanged` when it still is `version`, what `content` last answered for it; `absent` when
	 * there is no such document, or no longer. */
	async getDoc(_name: string, _version: string | undefined): Promise<Doc> {
		throw new Error("no IRIS connection");
	}
	/** The uri the host opens the document under, if it has one: where a definition in it points. */
	async docUri(_name: string): Promise<string | undefined> {
		return undefined;
	}
}
