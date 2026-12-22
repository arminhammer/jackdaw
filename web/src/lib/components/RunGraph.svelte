<script lang="ts">
	import { dag, toD2 } from '#lib/dag.ts';
	import { graphfu } from '#lib/graphfu.ts';
	import type { Step } from '#lib/steps.ts';

	let {
		steps,
		onselect,
		plain = false,
		title = 'Shape'
	}: {
		steps: Step[];
		/** Told which steps the chosen node stands for (their places among `steps`), or `null` when none is chosen. */
		onselect?: (places: number[] | null) => void;
		/** Draws the shape alone, without how a run is going or a choice of steps. */
		plain?: boolean;
		title?: string;
	} = $props();

	/** More nodes than this are not drawn: they would be unreadable, and the layout would take its time. */
	const LIMIT = 150;

	let svg = $state<string | null>(null);
	let failed = $state(false);
	let chosen = $state<string | null>(null);
	let canvas = $state<HTMLElement>();
	/** What the page was last told, so that a redraw of the same choice is not announced again. */
	let told: string | null = null;

	const graph = $derived(steps.length > 0 ? dag(steps) : null);
	const source = $derived(graph && graph.nodes.length <= LIMIT ? toD2(graph, { plain }) : null);
	const node = $derived(graph?.nodes.find((n) => n.key === chosen));

	$effect(() => {
		const d2 = source;
		let current = true;
		if (d2 === null) {
			svg = null;
			return;
		}
		graphfu().then((layout) => {
			if (!current || !layout) return;
			try {
				svg = layout(d2, {
					strategy: 'layered',
					svg: { edgeCornerRadius: 6, fontFamily: 'Space Grotesk, sans-serif' }
				});
				failed = false;
			} catch {
				failed = true;
			}
		});
		return () => {
			current = false;
		};
	});

	// The page follows the choice, and the steps of a fan-out that grows.
	$effect(() => {
		const members = node?.members ?? null;
		if (chosen !== null && !node) chosen = null;
		const next = members?.join(',') ?? null;
		if (next !== told) {
			told = next;
			onselect?.(members);
		}
	});

	// Mark the chosen node, and fade the rest, in the drawing.
	$effect(() => {
		if (!canvas || !svg || !graph || plain) return;
		const id = node ? `n${node.index}` : null;
		for (const element of canvas.querySelectorAll<SVGGElement>('[data-node-id]')) {
			const nodeId = element.dataset.nodeId ?? '';
			const target = graph.nodes[Number(nodeId.slice(1))];
			element.setAttribute('tabindex', '0');
			element.setAttribute('role', 'button');
			element.setAttribute('aria-label', `Show only ${target?.label ?? nodeId}`);
			element.setAttribute('aria-pressed', String(nodeId === id));
			element.toggleAttribute('data-chosen', nodeId === id);
			element.style.opacity = id === null || nodeId === id ? '' : '0.35';
		}
		for (const element of canvas.querySelectorAll<SVGGElement>('[data-edge-id]')) {
			const touches = element.dataset.edgeSrc === id || element.dataset.edgeDst === id;
			element.style.opacity = id === null || touches ? '' : '0.2';
		}
	});

	function choose(event: Event) {
		if (plain) return;
		const target = (event.target as Element).closest<SVGGElement>('[data-node-id]');
		if (!target) return;
		const picked = graph?.nodes[Number((target.dataset.nodeId ?? '').slice(1))];
		if (!picked) return;
		chosen = chosen === picked.key ? null : picked.key;
	}

	function key(event: KeyboardEvent) {
		if (event.key === 'Enter' || event.key === ' ') {
			event.preventDefault();
			choose(event);
		}
	}
</script>

{#if svg}
	<section class="graph card" class:plain aria-label={title} data-testid="run-graph">
		<div class="head">
			<h2>{title}</h2>
			{#if !plain}
				<ul class="legend" aria-label="Colors">
					<li><i class="done"></i>Done</li>
					<li><i class="running"></i>Running</li>
					<li><i class="failed"></i>Failed</li>
					<li><i class="unfinished"></i>Not finished</li>
				</ul>
				<span class="hint">
					{#if node}
						Showing {node.label}
						<button type="button" onclick={() => (chosen = null)}>Show all</button>
					{:else}
						Click a step to show only it.
					{/if}
				</span>
			{/if}
		</div>
		<!-- svelte-ignore a11y_no_static_element_interactions -->
		<div class="canvas" bind:this={canvas} onclick={choose} onkeydown={key}>{@html svg}</div>
	</section>
{:else if failed}
	<p class="muted">The graph of this run could not be drawn.</p>
{/if}

<style>
	.graph {
		margin-bottom: 1.5rem;
		overflow-x: auto;
	}
	.graph.plain {
		margin: 0;
		box-shadow: none;
		border-width: 2px;
	}
	.head {
		display: flex;
		flex-wrap: wrap;
		align-items: baseline;
		gap: 0.5rem 1.5rem;
	}
	.head h2 {
		margin: 0;
	}
	.legend {
		display: flex;
		gap: 1rem;
		list-style: none;
		margin: 0;
		padding: 0;
		font-size: 0.85rem;
	}
	.legend i {
		display: inline-block;
		width: 0.8rem;
		height: 0.8rem;
		margin-right: 0.35rem;
		border: 2px solid var(--ink);
		vertical-align: -0.1rem;
	}
	.legend .done {
		background: #a7f3b8;
	}
	.legend .running {
		background: #9cc8ff;
	}
	.legend .failed {
		background: #ff9a92;
	}
	.legend .unfinished {
		background: #ffe27a;
	}
	.hint {
		margin-left: auto;
		font-size: 0.85rem;
		opacity: 0.8;
	}
	.hint button {
		margin-left: 0.5rem;
		font: inherit;
		cursor: pointer;
		border: var(--border-thin);
		background: var(--white);
	}
	.canvas :global(svg) {
		max-width: 100%;
		height: auto;
		display: block;
		margin: 0 auto;
	}
	.canvas :global([data-node-id]) {
		cursor: pointer;
		transition: opacity 0.15s;
	}
	.canvas :global([data-node-id]:focus-visible) {
		outline: 3px solid var(--purple);
	}
	.canvas :global([data-node-id][data-chosen] > :first-child) {
		stroke-width: 6;
	}
	.muted {
		opacity: 0.7;
	}
</style>
