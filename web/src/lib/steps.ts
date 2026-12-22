import type { RunEvent } from './api.ts';

export type StepState = 'running' | 'done' | 'failed' | 'unfinished';

/** One task or child workflow of a run, put together from its events. */
export interface Step {
	type: 'step';
	task: string;
	state: StepState;
	startedAt: string | null;
	endedAt: string | null;
	retries: number;
	/** What the task was called with. */
	input?: unknown;
	result?: unknown;
	error?: string;
}

/** An event about the run itself. */
export interface Marker {
	type: 'marker';
	event: RunEvent;
}

export type Entry = Step | Marker;

/**
 * The run's events as a timeline: each task once, with how it went, between the events about the run.
 *
 * Events name tasks, not calls, so when the same task runs several times at once its ends are matched to its starts in
 * order. A task that starts again after the run was resumed continues the entry it left open. `ended` says that the run
 * is over, so a step still open will not finish.
 */
export function timeline(events: RunEvent[], ended: boolean): Entry[] {
	const entries: Entry[] = [];
	const open: Step[] = [];
	/** Steps left open by an engine that stopped: the next start of the same task is them again. */
	let interrupted = new Set<Step>();

	const oldest = (task: string) => open.find((step) => step.task === task);
	const close = (task: string, at: string | null): Step => {
		let step = oldest(task);
		if (step) {
			open.splice(open.indexOf(step), 1);
		} else {
			// An end without a start: show it anyway.
			step = { type: 'step', task, state: 'running', startedAt: null, endedAt: null, retries: 0 };
			entries.push(step);
		}
		step.endedAt = at;
		return step;
	};

	for (const event of events) {
		const task = event.task ?? '';
		switch (event.kind) {
			case 'TaskStarted': {
				const again = open.find((step) => step.task === task && interrupted.has(step));
				if (again) {
					interrupted.delete(again);
					break;
				}
				const step: Step = {
					type: 'step',
					task,
					state: 'running',
					startedAt: event.at,
					endedAt: null,
					retries: 0,
					input: event.data
				};
				entries.push(step);
				open.push(step);
				break;
			}
			case 'TaskRetried': {
				const step = oldest(task);
				if (step) step.retries = Math.max(step.retries, event.attempt ?? step.retries + 1);
				break;
			}
			case 'TaskCompleted': {
				const step = close(task, event.at);
				step.state = 'done';
				step.result = event.data;
				break;
			}
			case 'TaskFaulted': {
				const step = close(task, event.at);
				step.state = 'failed';
				step.error = event.error;
				break;
			}
			default:
				if (event.kind === 'WorkflowResumed') interrupted = new Set(open);
				entries.push({ type: 'marker', event });
		}
	}
	if (ended) for (const step of open) step.state = 'unfinished';
	return entries;
}

/** The steps at these places among the run's steps (counting only steps), without the events about the run. */
export function only(entries: Entry[], places: number[] | null): Entry[] {
	if (places === null) return entries;
	const wanted = new Set(places);
	let place = -1;
	return entries.filter((entry) => entry.type === 'step' && wanted.has(++place));
}
