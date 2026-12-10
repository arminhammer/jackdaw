import { describe, expect, it } from 'vitest';
import type { RunEvent } from './api.ts';
import { timeline, type Step } from './steps.ts';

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
