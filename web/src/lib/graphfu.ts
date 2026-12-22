/**
 * graphfu's WebAssembly layout engine, if this build of the UI has it.
 *
 * The module is generated into `src/lib/graphfu/` by `mise run graphfu` and is not part of the repository, so a build
 * without it still works: `layout` is then `null` and the run page keeps to its timeline.
 */
interface Module {
	default: (input?: unknown) => Promise<unknown>;
	layout: (source: string, options?: Record<string, unknown>) => string;
}

const modules = import.meta.glob<Module>('./graphfu/graphfu.js');

let loading: Promise<Module['layout'] | null> | null = null;

/** Loads the engine once; resolves to `null` when it is not there or fails to start. */
export function graphfu(): Promise<Module['layout'] | null> {
	loading ??= (async () => {
		const load = Object.values(modules)[0];
		if (!load) return null;
		try {
			const module = await load();
			await module.default();
			return module.layout;
		} catch {
			return null;
		}
	})();
	return loading;
}
