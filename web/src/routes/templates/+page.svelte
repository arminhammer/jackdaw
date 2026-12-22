<script lang="ts">
	import { goto } from '$app/navigation';
	import { api, runHref, workflowName, type Status, type Tally, type TemplateEntry } from '#lib/api.ts';
	import InputEditor from '#lib/components/InputEditor.svelte';
	import Modal from '#lib/components/Modal.svelte';
	import TemplateShape from '#lib/components/TemplateShape.svelte';
	import { dateTime, pretty } from '#lib/format.ts';
	import { live } from '#lib/live.svelte.ts';
	import { refresher } from '#lib/refresh.ts';
	import { skeleton } from '#lib/schema.ts';
	import { STATUSES } from '#lib/status.ts';
	import { total } from '#lib/tally.ts';

	let starting = $state<TemplateEntry | null>(null);
	let runName = $state('');
	let input = $state<unknown>(null);
	let invalid = $state(false);
	let busy = $state(false);
	let error = $state<string | null>(null);

	function start(entry: TemplateEntry) {
		starting = entry;
		runName = '';
		error = null;
		input = skeleton(entry.inputSchema);
		invalid = false;
	}

	async function submit(event: SubmitEvent) {
		event.preventDefault();
		if (!starting) return;
		busy = true;
		error = null;
		try {
			const id = await api.start(starting, input, runName.trim() || undefined);
			await goto(runHref(id));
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

	const count = (entry: TemplateEntry, status: string) =>
		total(
			tallies.filter(
				(tally) =>
					workflowName(tally.workflow) === entry.workflow && tally.workflow.version === entry.version
			),
			status as Status
		);

	/** How the pool stands, in a few words. */
	function pool(entry: TemplateEntry) {
		if (entry.desiredReplicas === 0 && entry.readyReplicas === 0) return 'scaled to zero';
		return `${entry.readyReplicas} of ${entry.desiredReplicas} ready`;
	}
</script>

<h1>Templates</h1>

{#if live.templates.length === 0}
	<div class="card">
		<h2>No templates</h2>
		<p>
			A template names a workflow and the pool of workers that runs it. Create one with
			<code>kubectl apply</code> of a <code>WorkflowTemplate</code>.
		</p>
	</div>
{:else}
	<section class="grid">
		{#each live.templates as entry (`${entry.namespace}/${entry.name}`)}
			<article class="card">
				<div>
					<h2>{entry.name}</h2>
					<span class="chip">{entry.workflow}</span>
					<span class="chip">version {entry.version}</span>
				</div>
				<div class="counts">
					<span class="chip">{pool(entry)}</span>
					<span class="chip">{entry.minReplicas}–{entry.maxReplicas} workers</span>
				</div>
				{#if entry.message}<p class="muted">{entry.message}</p>{/if}
				{#if entry.nextWakeTime}
					<p class="muted">Next timer due {dateTime(entry.nextWakeTime)}</p>
				{/if}
				<div class="counts">
					{#each STATUSES as s (s.status)}
						{@const n = count(entry, s.status)}
						{#if n}
							<span class="chip state-{s.status}">{s.mark} {n} {s.label.toLowerCase()}</span>
						{/if}
					{/each}
				</div>
				<TemplateShape {entry} />
				<details>
					<summary>Input schema</summary>
					{#if entry.schemaKnown}
						<pre>{pretty(entry.inputSchema)}</pre>
					{:else}
						<p class="muted">Not known yet: a worker has to start and publish it.</p>
					{/if}
				</details>
				<button
					class="btn purple"
					type="button"
					disabled={!entry.schemaKnown}
					title={entry.schemaKnown ? undefined : 'The input schema is not known yet'}
					onclick={() => start(entry)}
				>
					Start a run
				</button>
			</article>
		{/each}
	</section>
{/if}

{#if starting}
	<Modal title="Start {starting.name}" onclose={() => (starting = null)}>
		<form onsubmit={submit}>
			<div>
				<label for="name">Run name (optional)</label>
				<input id="name" bind:value={runName} placeholder="generated if left empty" />
				<p class="muted">
					The run is {starting.namespace}.<em>name</em>, and <code>kubectl get workflowruns</code> shows it.
				</p>
			</div>
			<InputEditor schema={starting.inputSchema} bind:value={input} bind:invalid />
			{#if error}<p class="banner" role="alert">{error}</p>{/if}
			<button class="btn purple" disabled={busy || invalid}>Start</button>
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
