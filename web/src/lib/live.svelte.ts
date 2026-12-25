/**
 * Tells the pages when to look again. The server's change feed says whether any run appeared, changed state or went, so
 * asking costs little and a page reloads only what it shows. A server whose store keeps no feed is simply looked at
 * again every few seconds.
 */
import { api, ApiError, type TemplateEntry, type Worker, type WorkflowEntry } from './api.ts';

const FEED_EVERY = 1000;
const WITHOUT_FEED_EVERY = 3000;
const CATALOG_EVERY = 5000;
/** How long a run is marked as just changed. */
const FRESH_FOR = 2500;

class Live {
	/** Goes up when runs may have changed: pages load again when it does. */
	version = $state(0);
	/** What live workers register: the signals of a workflow, while a worker runs. */
	workflows = $state<WorkflowEntry[]>([]);
	templates = $state<TemplateEntry[]>([]);
	workers = $state<Worker[]>([]);
	/** When each recently changed run changed. */
	changed = $state<Record<string, number>>({});
	error = $state<string | null>(null);
	now = $state(Date.now());

	fresh = (id: string) => this.now - (this.changed[id] ?? 0) < FRESH_FOR;

	/** Starts looking; returns how to stop. */
	start(): () => void {
		let stopped = false;
		let revision: number | undefined;
		let feed = true;
		let timer: ReturnType<typeof setTimeout>;
		let catalogAt = 0;

		const follow = async () => {
			if (!feed) {
				this.version++;
				return;
			}
			let page;
			try {
				page = await api.changes(revision);
			} catch (error) {
				if (!(error instanceof ApiError && error.status === 400)) throw error;
				// No feed on this server.
				feed = false;
				this.version++;
				return;
			}
			for (const change of page.changes) {
				if (change.run) this.changed[change.id] = Date.now();
				else delete this.changed[change.id];
			}
			// The first answer only says where to follow from.
			if (revision === undefined || page.revision !== revision) this.version++;
			revision = page.revision;
		};

		const look = async () => {
			try {
				await follow();
				if (Date.now() - catalogAt > CATALOG_EVERY) {
					[this.workflows, this.templates, this.workers] = await Promise.all([
						api.workflows(),
						api.templates(),
						api.workers()
					]);
					catalogAt = Date.now();
				}
				this.error = null;
			} catch (error) {
				this.error = error instanceof Error ? error.message : String(error);
				// Start over: the server may have come back with another store.
				revision = undefined;
				catalogAt = 0;
			}
			if (!stopped) timer = setTimeout(look, feed ? FEED_EVERY : WITHOUT_FEED_EVERY);
		};

		const tick = setInterval(() => {
			this.now = Date.now();
			for (const [id, at] of Object.entries(this.changed)) {
				if (this.now - at > FRESH_FOR) delete this.changed[id];
			}
		}, 500);
		look();
		return () => {
			stopped = true;
			clearTimeout(timer);
			clearInterval(tick);
		};
	}
}

export const live = new Live();
