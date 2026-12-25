import { describe, expect, it } from 'vitest';
import type { RunEvent } from './api.ts';
import { only, timeline, type Step } from './steps.ts';

const event = (kind: string, rest: Partial<RunEvent> = {}): RunEvent => ({ kind, at: null, ...rest });
const steps = (events: RunEvent[], ended = false) =>
	timeline(events, ended).filter((entry): entry is Step => entry.type === 'step');

describe('timeline', () => {
	it('joins a task’s start, retries and end into one step', () => {
		const [charge, ...rest] = steps([
			event('TaskStarted', { task: 'charge' }),
			event('TaskRetried', { task: 'charge', attempt: 1 }),
			event('TaskRetried', { task: 'charge', attempt: 2 }),
			event('TaskCompleted', { task: 'charge', data: 7 })
		]);
		expect(rest).toEqual([]);
		expect(charge).toMatchObject({ state: 'done', retries: 2, result: 7 });
	});

	it('keeps what the task was called with', () => {
		const [charge] = steps([
			event('TaskStarted', { task: 'charge', data: { amount: 5 } }),
			event('TaskCompleted', { task: 'charge', data: 7 })
		]);
		expect(charge).toMatchObject({ input: { amount: 5 }, result: 7 });
	});

	it('matches the ends of parallel calls of one task in order', () => {
		const found = steps([
			event('TaskStarted', { task: 'send' }),
			event('TaskStarted', { task: 'send' }),
			event('TaskFaulted', { task: 'send', error: 'no' })
		]);
		expect(found.map((step) => step.state)).toEqual(['failed', 'running']);
	});

	it('continues a step that was interrupted and started again', () => {
		const found = steps([
			event('TaskStarted', { task: 'ship' }),
			event('WorkflowResumed'),
			event('TaskStarted', { task: 'ship' }),
			event('TaskCompleted', { task: 'ship' })
		]);
		expect(found.map((step) => step.state)).toEqual(['done']);
	});

	it('says that a step still open when the run ended did not finish', () => {
		const [step] = steps([event('TaskStarted', { task: 'wait' }), event('WorkflowCancelled')], true);
		expect(step.state).toBe('unfinished');
	});
});

describe('only', () => {
	const entries = timeline([
		event('WorkflowStarted'),
		event('TaskStarted', { task: 'a' }),
		event('TaskCompleted', { task: 'a' }),
		event('TaskStarted', { task: 'b' }),
		event('TaskCompleted', { task: 'b' }),
		event('TaskStarted', { task: 'c' })
	], false);

	it('keeps the steps at those places, and leaves out the events about the run', () => {
		expect(only(entries, [0, 2]).map((entry) => (entry.type === 'step' ? entry.task : '·'))).toEqual(['a', 'c']);
	});

	it('keeps everything when nothing is chosen', () => {
		expect(only(entries, null)).toBe(entries);
	});
});
