// What the wasm imports from its host: jco's glue takes these two classes from here (see
// `--map` in scripts/build.sh), and `createWorkspace` wraps a caller's subclass in them.
import type { ClassInfo, RoutineInfo, Source } from "../generated/interfaces/iris-ascot-common.js";
import type { Doc } from "../generated/interfaces/iris-ascot-imported.js";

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
 * request throws, like a failed lookup, and quickly. Each answer is the server's, from no cache:
 * ascot holds what it learned, and a call that reads a check asks whether it has changed. */
export class Atelier {
	/** The rows of `/action/query` as a JSON array, each an object keyed by column name. */
	async query(_sql: string, _params: string[]): Promise<string> {
		throw new Error("no IRIS connection");
	}
	/** The document `/doc/{name}`: `content` with its text and Atelier's `ts` as its version;
	 * `unchanged` when it still is `version`, what `content` last answered for it, which only
	 * saves sending the text again; `absent` when there is no such document, or no longer. */
	async getDoc(_name: string, _version: string | undefined): Promise<Doc> {
		throw new Error("no IRIS connection");
	}
	/** The uri the host opens the document under, if it has one: where a definition in it points. */
	async docUri(_name: string): Promise<string | undefined> {
		return undefined;
	}
}
