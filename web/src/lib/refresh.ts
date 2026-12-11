/**
 * Loads one thing at a time. While a load is running, only the latest request is kept and run after it. A result is
 * dropped if something else (another `key`) has been asked for meanwhile, and applied if only a newer look at the same
 * thing has, so a stream of changes cannot keep a slow page from ever showing.
 */
export function refresher<T>(
	apply: (value: T) => void,
	fail: (error: unknown) => void = () => {}
): (key: string, load: () => Promise<T>) => void {
	let next: { key: string; load: () => Promise<T> } | null = null;
	let busy = false;

	async function run() {
		busy = true;
		while (next) {
			const job = next;
			next = null;
			// `next` is set by calls made while this waits.
			const superseded = () => {
				const waiting = next as { key: string } | null;
				return waiting !== null && waiting.key !== job.key;
			};
			try {
				const value = await job.load();
				if (!superseded()) apply(value);
			} catch (error) {
				if (!superseded()) fail(error);
			}
		}
		busy = false;
	}

	return (key, load) => {
		next = { key, load };
		if (!busy) run();
	};
}
