/** The server's JSON API (`/v1`), on the same origin as the UI. */

export type Status = 'pending' | 'running' | 'completed' | 'faulted' | 'cancelled';

export interface WorkflowId {
	namespace: string;
	name: string;
	version: string;
}

export interface RunSummary {
	id: string;
	workflow: WorkflowId;
	status: Status;
	started_at: string | null;
	updated_at: string | null;
	input: unknown;
	labels: Record<string, string>;
	annotations: Record<string, string>;
	deletion_requested_at: string | null;
}

export interface RunDetails extends RunSummary {
	run: number;
	steps: number;
	timers: [string, string][];
}

export interface RunEvent {
	kind: string;
	at: string | null;
	task?: string;
	attempt?: number;
	data?: unknown;
	error?: string;
}

export interface Handler {
	name: string;
	schema: unknown;
}

export interface WorkflowEntry {
	id: WorkflowId;
	input_schema: unknown;
	signals: Handler[];
	updates: Handler[];
	workers: number;
}

export interface Worker {
	engine_id: string;
	workflows: { id: WorkflowId }[];
	heartbeat_at: string;
}

export interface Changes {
	revision: number;
	changes: { kind: 'added' | 'modified' | 'deleted'; id: string; run: RunSummary | null }[];
}

export interface RunPage {
	items: RunSummary[];
	/** Where the next page starts; `null` after the last one. */
	next: string | null;
}

export interface Tally {
	workflow: WorkflowId;
	status: Status;
	count: number;
}

export interface RunQuery {
	status?: Status | null;
	workflow?: string;
	search?: string;
	limit?: number;
	after?: string;
}

/** `?name=value&…`, leaving out what is not set. */
function params(values: object): string {
	const found = new URLSearchParams();
	for (const [name, value] of Object.entries(values)) {
		if (value !== undefined && value !== null && value !== '') found.set(name, String(value));
	}
	const text = found.toString();
	return text && `?${text}`;
}

export class ApiError extends Error {
	constructor(
		readonly status: number,
		message: string
	) {
		super(message);
	}
}

async function call<T>(method: string, path: string, body?: unknown): Promise<T> {
	const response = await fetch(`/v1${path}`, {
		method,
		headers: body === undefined ? undefined : { 'content-type': 'application/json' },
		body: body === undefined ? undefined : JSON.stringify(body)
	});
	const text = await response.text();
	let value: unknown;
	try {
		value = text ? JSON.parse(text) : undefined;
	} catch {
		value = undefined;
	}
	if (!response.ok) {
		const message = (value as { error?: { message?: string } } | undefined)?.error?.message;
		throw new ApiError(response.status, message ?? `the server answered ${response.status}`);
	}
	return value as T;
}

const run = (id: string) => `/runs/${encodeURIComponent(id)}`;

export const api = {
	/** A page of runs, newest first. */
	runs: (query: RunQuery) =>
		call<RunPage>('GET', `/runs${params({ ...query, order: 'newest' })}`),
	counts: (search?: string) =>
		call<{ items: Tally[] }>('GET', `/counts${params({ search })}`).then((r) => r.items),
	run: (id: string) => call<RunDetails>('GET', run(id)),
	history: (id: string) =>
		call<{ items: RunEvent[] }>('GET', `${run(id)}/history`).then((r) => r.items),
	changes: (since?: number) =>
		call<Changes>('GET', since === undefined ? '/changes' : `/changes?since=${since}`),
	workflows: () => call<{ items: WorkflowEntry[] }>('GET', '/workflows').then((r) => r.items),
	workers: () => call<{ items: Worker[] }>('GET', '/workers').then((r) => r.items),
	submit: (request: { workflow: WorkflowId; id?: string; input: unknown }) =>
		call<{ id: string; created: boolean }>('POST', '/runs', request),
	signal: (id: string, name: string, argument: unknown) =>
		call<void>('POST', `${run(id)}/signals/${encodeURIComponent(name)}`, argument),
	cancel: (id: string) => call<void>('POST', `${run(id)}/cancel`),
	remove: (id: string) => call<{ deleted: boolean }>('DELETE', run(id))
};

export const workflowName = (id: WorkflowId) => `${id.namespace}/${id.name}`;
export const workflowKey = (id: WorkflowId) => `${id.namespace}/${id.name}@${id.version}`;
export const runHref = (id: string) => `#/runs/${encodeURIComponent(id)}`;
