import type { Step, StepState } from './steps.ts';

export interface DagNode {
	/** The step's index in the list the graph was made from. */
	index: number;
	/** Names the node across updates: a fan-out by its task, a single call by its place. */
	key: string;
	/** The places of its steps in the list the graph was made from. */
	members: number[];
	label: string;
	state: StepState;
}

export interface Dag {
	nodes: DagNode[];
	/** Pairs of node indexes: the first step ended before the second began, with nothing between them. */
	edges: [number, number][];
}

/**
 * The shape a run took, read from when its steps ran.
 *
 * The journal records when each step started and ended, not what it waited for, so an edge here means "ended before
 * this began, with nothing in between": steps that overlap are branches of a fork, and a step that began once they had
 * all ended is its join. A task that ran more than a few times is drawn once, with its count, so a fan-out over
 * thousands of items stays one node (and the lanes a concurrency limit makes of it do not show).
 */
export function dag(steps: Step[]): Dag {
	// A task that ran many times is a fan-out: drawn once, with how many calls it had.
	const calls = new Map<string, number[]>();
	steps.forEach((step, index) => calls.set(step.task, [...(calls.get(step.task) ?? []), index]));
	const groups: number[][] = [];
	const placed = new Set<string>();
	steps.forEach((step, index) => {
		const all = calls.get(step.task) ?? [index];
		if (all.length <= MANY) groups.push([index]);
		else if (!placed.has(step.task)) {
			placed.add(step.task);
			groups.push(all);
		}
	});

	const nodes = groups.map((members, node): DagNode => {
		const first = steps[members[0] ?? 0];
		const task = first?.task ?? '';
		const total = calls.get(task)?.length ?? 1;
		const label =
			members.length > 1
				? `${task} ×${members.length}`
				: total > 1
					? `${task} #${(calls.get(task) ?? []).indexOf(members[0] ?? 0) + 1}`
					: task;
		const states = members.map((member) => steps[member]?.state);
		const state = (['failed', 'running', 'unfinished'] as StepState[]).find((s) => states.includes(s)) ?? 'done';
		return { index: node, key: members.length > 1 ? task : `#${members[0] ?? 0}`, members, label, state };
	});

	// When each node began and ended: a fan-out from its first call to its last, and not at all while one is open.
	const times = groups.map((members) => {
		const begun = members.map((m) => (steps[m]?.startedAt ? Date.parse(steps[m].startedAt) : NaN));
		const ended = members.map((m) => (steps[m]?.endedAt ? Date.parse(steps[m].endedAt) : NaN));
		return { start: Math.min(...begun), end: ended.some(Number.isNaN) ? NaN : Math.max(...ended) };
	});
	const start = times.map((time) => time.start);
	const end = times.map((time) => time.end);
	/** Whether `from` ended before `to` began. */
	const before = (from: number, to: number) => {
		const [ended, began] = [end[from] ?? NaN, start[to] ?? NaN];
		// Steps that ran in the same instant keep the order they were journaled in.
		return ended < began || (ended === began && from < to);
	};

	const edges: [number, number][] = [];
	for (let to = 0; to < nodes.length; to++) {
		for (let from = 0; from < nodes.length; from++) {
			if (from === to || !before(from, to)) continue;
			const implied = nodes.some((_, via) => via !== from && via !== to && before(from, via) && before(via, to));
			if (!implied) edges.push([from, to]);
		}
	}
	edges.sort((a, b) => a[0] - b[0] || a[1] - b[1]);
	return { nodes, edges };
}

/** Past this many calls a task is drawn once. */
const MANY = 3;

/** Green when done, red when failed, blue while running, yellow when it was left unfinished. */
const fills: Record<StepState, string> = {
	done: '#a7f3b8',
	running: '#9cc8ff',
	failed: '#ff9a92',
	unfinished: '#ffe27a'
};

const quote = (text: string) => `"${text.replace(/\\/g, '\\\\').replace(/"/g, '\\"')}"`;

/** The graph as D2 source, for graphfu to lay out. `plain` leaves out what shows how a run is going. */
export function toD2(graph: Dag, options: { plain?: boolean } = {}): string {
	const lines = ['direction: right'];
	for (const node of graph.nodes) {
		lines.push(`n${node.index}: ${quote(node.label)} {`);
		lines.push(`  style.fill: "${options.plain ? '#ded0ff' : fills[node.state]}"`);
		lines.push('  style.stroke: "#000000"');
		lines.push('  style.stroke-width: 3');
		if (node.state === 'running' && !options.plain) lines.push('  style.animated: true');
		lines.push('}');
	}
	for (const [from, to] of graph.edges) {
		// What flows is the work reaching a step that is running now.
		if (graph.nodes[to]?.state === 'running' && !options.plain) lines.push(`n${from} -> n${to} { style.animated: true; style.stroke: "#1d4ed8" }`);
		else lines.push(`n${from} -> n${to}`);
	}
	return lines.join('\n');
}
