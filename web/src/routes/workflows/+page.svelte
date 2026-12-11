<script lang="ts">
	import { goto } from '$app/navigation';
	import {
		api,
		runHref,
		workflowKey,
		workflowName,
		type Status,
		type Tally,
		type WorkflowEntry
	} from '#lib/api.ts';
	import Modal from '#lib/components/Modal.svelte';
	import { pretty } from '#lib/format.ts';
	import { live } from '#lib/live.svelte.ts';
	import { refresher } from '#lib/refresh.ts';
	import { skeleton } from '#lib/schema.ts';
	import { STATUSES } from '#lib/status.ts';
	import { total } from '#lib/tally.ts';

	let starting = $state<WorkflowEntry | null>(null);
	let runId = $state('');
	let input = $state('null');
	let busy = $state(false);
	let error = $state<string | null>(null);

	function start(entry: WorkflowEntry) {
		starting = entry;
		runId = '';
		error = null;
		input = pretty(skeleton(entry.input_schema));
	}

	async function submit(event: SubmitEvent) {
		event.preventDefault();
		if (!starting) return;
		busy = true;
		error = null;
		try {
			let value: unknown;
			try {
				value = JSON.parse(input);
			} catch {
				throw new Error('The input is not valid JSON.');
			}
			const submitted = await api.submit({
				workflow: starting.id,
				id: runId.trim() || undefined,
				input: value
			});
			if (!submitted.created) throw new Error(`A run with the id ${submitted.id} already exists.`);
			await goto(runHref(submitted.id));
		} catch (failure) {
			error = failure instanceof Error ? failure.message : String(failure);
		} finally {
			busy = false;
		}
	}

	let tallies = $state<Tally[]>([]);
	const refresh = refresher<Tally[]>((value) => (tallies = value));
	$effect(() => {
		void live.version;
		refresh('counts', () => api.counts());
	});

	const count = (entry: WorkflowEntry, status: string) =>
		total(
			tallies.filter((tally) => workflowKey(tally.workflow) === workflowKey(entry.id)),
			status as Status
		);
</script>

<h1>Workflows</h1>

{#if live.workflows.length === 0}
	<div class="card">
		<h2>No workflows</h2>
		<p>Workflows are listed while a worker that registers them is serving.</p>
	</div>
{:else}
	<section class="grid">
		{#each live.workflows as entry (workflowKey(entry.id))}
			<article class="card">
				<div>
					<h2>{workflowName(entry.id)}</h2>
					<span class="chip">version {entry.id.version}</span>
					<span class="chip">{entry.workers} worker{entry.workers === 1 ? '' : 's'}</span>
				</div>
				<div class="counts">
					{#each STATUSES as s (s.status)}
						{@const n = count(entry, s.status)}
						{#if n}
							<span class="chip state-{s.status}">{s.mark} {n} {s.label.toLowerCase()}</span>
						{/if}
					{/each}
				</div>
				{#if entry.signals.length}
					<p class="muted">Signals: {entry.signals.map((s) => s.name).join(', ')}</p>
				{/if}
				<details>
					<summary>Input schema</summary>
					<pre>{pretty(entry.input_schema)}</pre>
				</details>
				<button class="btn purple" type="button" onclick={() => start(entry)}>Start a run</button>
			</article>
		{/each}
	</section>
{/if}

{#if starting}
	<Modal title="Start {workflowName(starting.id)}" onclose={() => (starting = null)}>
		<form onsubmit={submit}>
			<div>
				<label for="id">Run id (optional)</label>
				<input id="id" bind:value={runId} placeholder="generated if left empty" />
				<p class="muted">Use namespace.name, such as shop.order-1, to see it in kubectl.</p>
			</div>
			<div>
				<label for="input">Input (JSON)</label>
				<textarea id="input" rows="10" bind:value={input}></textarea>
			</div>
			{#if error}<p class="banner" role="alert">{error}</p>{/if}
			<button class="btn purple" disabled={busy}>Start</button>
		</form>
	</Modal>
{/if}

<style>
	.grid {
		display: grid;
		grid-template-columns: repeat(auto-fill, minmax(min(21rem, 100%), 1fr));
		gap: 1.5rem;
		align-items: start;
	}
	article {
		display: flex;
		flex-direction: column;
		align-items: flex-start;
		gap: 0.75rem;
	}
	article h2 {
		margin-bottom: 0.4rem;
		overflow-wrap: anywhere;
	}
	article p {
		margin: 0;
	}
	.counts {
		display: flex;
		flex-wrap: wrap;
		gap: 0.4rem;
	}
	details {
		align-self: stretch;
	}
	summary {
		cursor: pointer;
		font: 700 0.85rem var(--heading);
		margin-bottom: 0.4rem;
	}
	form {
		display: flex;
		flex-direction: column;
		gap: 1rem;
	}
</style>
