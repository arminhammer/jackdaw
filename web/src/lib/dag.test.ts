import { describe, expect, it } from 'vitest';
import { dag, toD2 } from './dag.ts';
import type { Step } from './steps.ts';

const at = (second: number) => new Date(Date.UTC(2026, 0, 1, 0, 0, second)).toISOString();
const step = (task: string, from: number | null, to: number | null, rest: Partial<Step> = {}): Step => ({
	type: 'step',
	task,
	state: to === null ? 'running' : 'done',
	startedAt: from === null ? null : at(from),
	endedAt: to === null ? null : at(to),
	retries: 0,
	...rest
});
const edges = (steps: Step[]) => dag(steps).edges.map(([a, b]) => `${a}>${b}`);

describe('dag', () => {
	it('chains steps that ran one after the other', () => {
		expect(edges([step('a', 0, 1), step('b', 1, 2), step('c', 2, 3)])).toEqual(['0>1', '1>2']);
	});

	it('forks into steps that overlap and joins after them', () => {
		const found = edges([step('plan', 0, 1), step('x', 1, 4), step('y', 2, 3), step('join', 4, 5)]);
		expect(found).toEqual(['0>1', '0>2', '1>3', '2>3']);
	});

	it('orders steps that ran in the same instant by the order they began, never both ways', () => {
		expect(edges([step('a', 1, 1), step('b', 1, 1)])).toEqual(['0>1']);
	});

	it('leaves out edges that the steps in between already imply', () => {
		expect(edges([step('a', 0, 1), step('b', 2, 3), step('c', 4, 5)])).not.toContain('0>2');
	});

	it('does not follow a step that is still running', () => {
		expect(edges([step('a', 0, null), step('b', 1, 2)])).toEqual([]);
	});

	it('keeps a step with no known start free of edges', () => {
		expect(edges([step('a', 0, 1), step('b', null, 2)])).toEqual([]);
	});

	it('numbers the nodes of a task that ran more than once', () => {
		const labels = dag([step('send', 0, 1), step('send', 0, 1), step('end', 2, 3)]).nodes.map(
			(node) => node.label
		);
		expect(labels).toEqual(['send #1', 'send #2', 'end']);
	});
});

describe('dag of a task that ran many times', () => {
	const shards = Array.from({ length: 40 }, (_, i) => step('shard', 1 + (i % 3) * 0.1, 2 + Math.floor(i / 3)));

	it('draws it once with its count, as a branch between what came before and after', () => {
		const graph = dag([step('plan', 0, 1), ...shards, step('merge', 20, 21)]);
		expect(graph.nodes.map((node) => node.label)).toEqual(['plan', 'shard ×40', 'merge']);
		expect(graph.edges).toEqual([
			[0, 1],
			[1, 2]
		]);
	});

	it('shows the worst state of its calls', () => {
		const calls = [step('shard', 1, 2), step('shard', 1, 2, { state: 'failed' }), step('shard', 1, 2), step('shard', 1, 2)];
		expect(dag(calls).nodes[0]?.state).toBe('failed');
	});

	it('stays quick with thousands of calls', () => {
		const many = Array.from({ length: 5000 }, (_, i) => step('shard', i, i + 2));
		const started = Date.now();
		expect(dag(many).nodes).toHaveLength(1);
		expect(Date.now() - started).toBeLessThan(500);
	});
});

describe('dag nodes', () => {
	it('say which steps they stand for, and a key that outlives new steps', () => {
		const many = Array.from({ length: 5 }, () => step('shard', 1, 2));
		const { nodes } = dag([step('plan', 0, 1), ...many, step('publish', 3, 4)]);
		expect(nodes.map((node) => node.members)).toEqual([[0], [1, 2, 3, 4, 5], [6]]);
		expect(nodes.map((node) => node.key)).toEqual(['#0', 'shard', '#6']);
	});
});

describe('toD2 as the run goes', () => {
	const source = (state: Step['state']) => toD2(dag([step('a', 0, 1), step('b', 1, state === 'running' ? null : 2, { state })]));

	it('gives each state its own color', () => {
		const fills = (['done', 'failed', 'running', 'unfinished'] as const).map((state) =>
			source(state).match(/n1: "b" \{\n {2}style.fill: "([^"]+)"/)?.[1]
		);
		expect(new Set(fills).size).toBe(4);
	});

	it('moves the edges that lead to a step that is running, and only those', () => {
		expect(source('running')).toMatch(/n0 -> n1 \{[^}]*style.animated: true/);
		expect(source('done')).not.toContain('animated');
	});
});

describe('toD2 of a template', () => {
	it('draws every node alike and moves nothing, whatever state the run it came from was in', () => {
		const graph = dag([step('a', 0, 1, { state: 'failed' }), step('b', 1, null)]);
		const source = toD2(graph, { plain: true });
		const fills = [...source.matchAll(/style.fill: "([^"]+)"/g)].map((found) => found[1]);
		expect(new Set(fills).size).toBe(1);
		expect(source).not.toContain('animated');
	});
});

describe('toD2', () => {
	it('draws a node and an edge for each, colored by state', () => {
		const source = toD2(dag([step('a', 0, 1), step('b', 1, null)]));
		expect(source).toContain('n0: "a"');
		expect(source).toContain('n1: "b"');
		expect(source).toContain('n0 -> n1');
		expect(source).not.toBe(toD2(dag([step('a', 0, 1, { state: 'failed' }), step('b', 1, null)])));
	});

	it('quotes labels that hold quotes and backslashes', () => {
		expect(toD2(dag([step('say "hi" \\ bye', 0, 1)]))).toContain('"say \\"hi\\" \\\\ bye"');
	});
});
