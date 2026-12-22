<script lang="ts">
	import { workflowKey } from '#lib/api.ts';
	import { since } from '#lib/format.ts';
	import { live } from '#lib/live.svelte.ts';
</script>

<h1>Workers</h1>

{#if live.workers.length === 0}
	<div class="banner">
		No worker is running. A template whose pool is at zero starts one when a run is waiting for it.
	</div>
{:else}
	<section class="grid">
		{#each live.workers as worker (worker.engine_id)}
			<article class="card">
				<h2>{worker.engine_id}</h2>
				<p class="muted">Last heard from {since(worker.heartbeat_at, live.now)}</p>
				<ul>
					{#each worker.workflows as workflow (workflowKey(workflow.id))}
						<li class="chip">{workflowKey(workflow.id)}</li>
					{/each}
				</ul>
			</article>
		{/each}
	</section>
{/if}

<style>
	.grid {
		display: grid;
		grid-template-columns: repeat(auto-fill, minmax(min(20rem, 100%), 1fr));
		gap: 1.5rem;
		align-items: start;
	}
	h2 {
		overflow-wrap: anywhere;
	}
	ul {
		list-style: none;
		display: flex;
		flex-wrap: wrap;
		gap: 0.5rem;
		margin: 0;
		padding: 0;
	}
</style>
