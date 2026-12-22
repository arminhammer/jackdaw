<script lang="ts">
	import { goto } from '$app/navigation';
	import { page } from '$app/state';
	import { api, ApiError, workflowKey, workflowName, type RunDetails, type RunEvent } from '#lib/api.ts';
	import InputEditor from '#lib/components/InputEditor.svelte';
	import Modal from '#lib/components/Modal.svelte';
	import RunGraph from '#lib/components/RunGraph.svelte';
	import StatusBadge from '#lib/components/StatusBadge.svelte';
	import { clockTime, dateTime, plainError, pretty, since, span } from '#lib/format.ts';
	import { live } from '#lib/live.svelte.ts';
	import { skeleton } from '#lib/schema.ts';
	import { isActive } from '#lib/status.ts';
	import { only, timeline, type Entry, type Step } from '#lib/steps.ts';

	const id = $derived(page.params.id ?? '');

	let run = $state<RunDetails | null>(null);
	let events = $state<RunEvent[]>([]);
	let gone = $state(false);
	let problem = $state<string | null>(null);

	let dialog = $state<'signal' | 'cancel' | 'delete' | null>(null);
	let signalName = $state('');
	let argument = $state<unknown>(null);
	let argumentInvalid = $state(false);
	let busy = $state(false);
	let actionError = $state<string | null>(null);
	let notice = $state<string | null>(null);

	// Steps and timers are not in the change feed, so the open run is read again while it is active.
	$effect(() => {
		const wanted = id;
		let stopped = false;
		let timer: ReturnType<typeof setTimeout>;
		run = null;
		events = [];
		gone = false;
		const look = async () => {
			let missing = false;
			/** The next look: soon while the run is active, now and then once it has ended. */
			let wait = 1000;
			try {
				const [details, history] = await Promise.all([api.run(wanted), api.history(wanted)]);
				if (stopped) return;
				run = details;
				events = history;
				problem = null;
				if (!isActive(details.status)) wait = 5000;
			} catch (error) {
				if (stopped) return;
				if (error instanceof ApiError && error.status === 404) {
					missing = gone = true;
				} else {
					problem = error instanceof Error ? error.message : String(error);
				}
			}
			// A run that is gone stays gone.
			if (!stopped && !missing) timer = setTimeout(look, wait);
		};
		look();
		return () => {
			stopped = true;
			clearTimeout(timer);
		};
	});

	const ended = $derived(run ? !isActive(run.status) : false);
	const entries = $derived(timeline(events, ended));
	/** The steps the graph's chosen node stands for, or null for all of the timeline. */
	let places = $state<number[] | null>(null);
	const shown = $derived(only(entries, places));
	const outcome = $derived(
		[...events].reverse().find((e) => ['WorkflowCompleted', 'WorkflowFailed'].includes(e.kind))
	);
	const inFlight = $derived(
		entries.filter((e): e is Step => e.type === 'step' && e.state === 'running')
	);
	const workflow = $derived(
		run
			? live.workflows.find((entry) => workflowKey(entry.id) === workflowKey(run!.workflow))
			: undefined
	);
	const failedStep = $derived(
		entries.find((e): e is Step => e.type === 'step' && e.state === 'failed')
	);

	/** One sentence on where the run stands. */
	const summary = $derived.by(() => {
		if (!run) return '';
		if (run.deletion_requested_at) return 'Being cancelled so that it can be deleted.';
		switch (run.status) {
			case 'pending':
				if (workflow) return 'Waiting for a worker to pick it up.';
				return live.templates.some(
					(t) => t.workflow === workflowName(run!.workflow) && t.version === run!.workflow.version
				)
					? 'Waiting for a worker. The pool of its template starts one.'
					: `No live worker registers ${workflowKey(run.workflow)}, and no template runs it. It waits until one does.`;
			case 'running':
				if (inFlight.length) return `Running ${inFlight.map((s) => s.task).join(', ')}.`;
				if (run.timers.length) return 'Waiting on a timer.';
				return 'No task is in flight: it is probably waiting for a signal or an event.';
			case 'completed':
				return 'Finished with a result.';
			case 'faulted':
				return failedStep ? `Failed at ${failedStep.task}.` : 'Ended with an error.';
			case 'cancelled':
				return 'Cancelled before it finished.';
		}
	});

	const markers: Record<string, string> = {
		WorkflowStarted: 'Started',
		WorkflowResumed: 'Resumed by a worker',
		WorkflowCompleted: 'Completed',
		WorkflowFailed: 'Failed',
		WorkflowCancelled: 'Cancelled',
		ContinuedAsNew: 'Started over with new input',
		Emitted: 'Published an event'
	};

	const stepWords = { running: 'Running', done: 'Done', failed: 'Failed', unfinished: 'Not finished' };
	const stepMarks = { running: '▶', done: '✓', failed: '✕', unfinished: '⊘' };
	const stepTone = { running: 'running', done: 'completed', failed: 'faulted', unfinished: 'cancelled' };

	const took = (step: Step) => {
		if (!step.startedAt) return '';
		const end = step.endedAt ? Date.parse(step.endedAt) : step.state === 'running' ? live.now : null;
		return end === null ? '' : span(end - Date.parse(step.startedAt));
	};

	const key = (entry: Entry, index: number) =>
		entry.type === 'step' ? `${index}-${entry.task}` : `${index}-${entry.event.kind}`;

	function open(which: 'signal' | 'cancel' | 'delete') {
		actionError = null;
		notice = null;
		if (which === 'signal') {
			signalName = workflow?.signals[0]?.name ?? '';
			fillArgument();
		}
		dialog = which;
	}

	const signalSchema = $derived(workflow?.signals.find((s) => s.name === signalName)?.schema);

	function fillArgument() {
		argument = skeleton(signalSchema);
		argumentInvalid = false;
	}

	async function act(action: () => Promise<string>) {
		busy = true;
		actionError = null;
		try {
			notice = await action();
			dialog = null;
		} catch (error) {
			actionError = error instanceof Error ? error.message : String(error);
		} finally {
			busy = false;
		}
	}

	const send = (event: SubmitEvent) => {
		event.preventDefault();
		act(async () => {
			await api.signal(id, signalName, argument);
			return `Signal ${signalName} sent.`;
		});
	};

	const cancel = () =>
		act(async () => {
			await api.cancel(id);
			return 'Cancellation requested.';
		});

	const remove = () =>
		act(async () => {
			const { deleted } = await api.remove(id);
			if (deleted) {
				await goto('#/');
			}
			return 'The run is being cancelled, then deleted.';
		});
</script>

<a class="back" href="#/">← All runs</a>

{#if problem}
	<p class="banner">{problem}</p>
{/if}

{#if gone}
	<div class="card">
		<h2>This run does not exist</h2>
		<p>There is no run <span class="chip">{id}</span>. It may have been deleted.</p>
	</div>
{:else if !run}
	<p class="card">Loading…</p>
{:else}
	<header class="card top state-edge-{run.status}">
		<div class="title">
			<h1>{run.id}</h1>
			<p class="mono">{workflowName(run.workflow)} · version {run.workflow.version}</p>
		</div>
		<StatusBadge status={run.status} deleting={!!run.deletion_requested_at} big />
		{#if run.status === 'running'}<div class="stripe marching"></div>{/if}
		<p class="summary">{summary}</p>
		<div class="actions">
			{#if isActive(run.status)}
				<button class="btn purple" type="button" onclick={() => open('signal')}>Send signal</button>
				<button class="btn" type="button" onclick={() => open('cancel')}>Cancel</button>
			{/if}
			<button class="btn red" type="button" onclick={() => open('delete')}>Delete</button>
		</div>
	</header>

	{#if notice}<p class="banner calm" role="status">{notice}</p>{/if}

	{#if run.status === 'faulted' && outcome?.error}
		<section class="result failed">
			<h2>✕ Error</h2>
			<pre>{plainError(outcome.error)}</pre>
		</section>
	{:else if run.status === 'completed' && outcome}
		<section class="result">
			<h2>✓ Output</h2>
			<pre>{pretty(outcome.data)}</pre>
		</section>
	{/if}

	<RunGraph
		steps={entries.filter((e): e is Step => e.type === 'step')}
		onselect={(chosen) => (places = chosen)}
	/>

	<div class="columns">
		<section aria-label="What happened">
			<h2>What happened</h2>
			<ol class="timeline">
				{#if places === null}
					<li>
						<span class="node state-pending" aria-hidden="true">◌</span>
						<div class="item plain">
							<strong>Submitted</strong>
							<span class="muted">{dateTime(run.started_at)}</span>
						</div>
					</li>
				{/if}
				{#each shown as entry, index (key(entry, index))}
					<li>
						{#if entry.type === 'step'}
							<span class="node state-{stepTone[entry.state]}" aria-hidden="true">
								{stepMarks[entry.state]}
							</span>
							<div class="item" class:failed={entry.state === 'failed'}>
								<div class="line">
									<strong>{entry.task}</strong>
									<span class="chip">{stepWords[entry.state]}</span>
									{#if entry.retries}
										<span class="chip retry">retried {entry.retries}×</span>
									{/if}
									<span class="muted">{clockTime(entry.startedAt)} {took(entry)}</span>
								</div>
								{#if entry.state === 'running'}<div class="stripe marching"></div>{/if}
								{#if entry.error}<pre>{plainError(entry.error)}</pre>{/if}
								{#if entry.input !== undefined && entry.input !== null}
									<details class="input" open={places?.length === 1}>
										<summary>Input</summary>
										<pre>{pretty(entry.input)}</pre>
									</details>
								{/if}
								{#if entry.result !== undefined && entry.result !== null}
									<details class="result" open={places?.length === 1}>
										<summary>Result</summary>
										<pre>{pretty(entry.result)}</pre>
									</details>
								{:else if entry.state === 'running'}
									<p class="muted">No result yet.</p>
								{/if}
								<details class="context" open={places?.length === 1}>
									<summary>Context</summary>
									<dl>
										<dt>Run</dt>
										<dd class="mono">{run.id}</dd>
										<dt>Workflow</dt>
										<dd class="mono">{workflowName(run.workflow)}</dd>
										<dt>Started</dt>
										<dd>{entry.startedAt ? dateTime(entry.startedAt) : 'not recorded'}</dd>
										{#if entry.endedAt}
											<dt>Ended</dt>
											<dd>{dateTime(entry.endedAt)}</dd>
										{/if}
										<dt>Attempts</dt>
										<dd>{entry.retries + 1}</dd>
									</dl>
								</details>
							</div>
						{:else}
							<span class="node small" aria-hidden="true">•</span>
							<div class="item plain">
								<strong>{markers[entry.event.kind] ?? entry.event.kind}</strong>
								<span class="muted">{clockTime(entry.event.at)}</span>
								{#if entry.event.kind === 'Emitted' || entry.event.kind === 'ContinuedAsNew'}
									<details>
										<summary>Data</summary>
										<pre>{pretty(entry.event.data)}</pre>
									</details>
								{/if}
							</div>
						{/if}
					</li>
				{/each}
			</ol>
		</section>

		<aside>
			{#if run.timers.length && !ended}
				<section class="card timers">
					<h2>Timers</h2>
					{#each run.timers as [name, at] (name)}
						<p>
							<strong class="countdown">
								{Date.parse(at) > live.now ? span(Date.parse(at) - live.now) : 'due'}
							</strong>
							<span class="muted mono">{name} · {dateTime(at)}</span>
						</p>
					{/each}
				</section>
			{/if}
			<section class="card">
				<h2>Input</h2>
				<pre>{pretty(run.input)}</pre>
			</section>
			<section class="card">
				<h2>Details</h2>
				<dl>
					<dt>Submitted</dt>
					<dd>{since(run.started_at, live.now)}</dd>
					<dt>Last change</dt>
					<dd>{since(run.updated_at, live.now)}</dd>
					<dt>Run number</dt>
					<dd>{run.run}</dd>
					<dt>Recorded steps</dt>
					<dd>{run.steps}</dd>
				</dl>
				{#each Object.entries(run.labels) as [name, value] (name)}
					<span class="chip">{name}={value}</span>{' '}
				{/each}
			</section>
		</aside>
	</div>
{/if}

{#if dialog === 'signal' && run}
	<Modal title="Send a signal" onclose={() => (dialog = null)}>
		<form onsubmit={send}>
			<div>
				<label for="signal">Signal</label>
				{#if workflow?.signals.length}
					<select id="signal" bind:value={signalName} onchange={fillArgument}>
						{#each workflow.signals as signal (signal.name)}
							<option value={signal.name}>{signal.name}</option>
						{/each}
					</select>
				{:else}
					<input id="signal" bind:value={signalName} required />
					<p class="muted">
						{workflow ? 'This workflow declares no signals.' : 'No live worker lists the signals.'}
					</p>
				{/if}
			</div>
			{#key signalName}
				<InputEditor
					schema={signalSchema}
					bind:value={argument}
					bind:invalid={argumentInvalid}
					label="Argument"
				/>
			{/key}
			{#if actionError}<p class="banner" role="alert">{actionError}</p>{/if}
			<button class="btn purple" disabled={busy || !signalName || argumentInvalid}>Send</button>
		</form>
	</Modal>
{:else if dialog === 'cancel'}
	<Modal title="Cancel this run?" onclose={() => (dialog = null)}>
		<p><strong>{id}</strong> stops where it is. This cannot be undone.</p>
		{#if actionError}<p class="banner" role="alert">{actionError}</p>{/if}
		<button class="btn black" type="button" disabled={busy} onclick={cancel}>Cancel the run</button>
	</Modal>
{:else if dialog === 'delete'}
	<Modal title="Delete this run?" onclose={() => (dialog = null)}>
		<p>
			<strong>{id}</strong> and its history are removed for good.
			{#if run && isActive(run.status)}It is still active, so it is cancelled first.{/if}
		</p>
		{#if actionError}<p class="banner" role="alert">{actionError}</p>{/if}
		<button class="btn red" type="button" disabled={busy} onclick={remove}>Delete the run</button>
	</Modal>
{/if}

<style>
	.back {
		font: 700 0.9rem var(--heading);
		align-self: flex-start;
	}
	.top {
		display: flex;
		flex-wrap: wrap;
		align-items: center;
		justify-content: space-between;
		gap: 1rem;
		border-top-width: 14px;
		box-shadow: var(--shadow-lg);
	}
	.state-edge-running {
		border-top-color: var(--purple);
	}
	.state-edge-faulted {
		border-top-color: var(--red);
	}
	.title {
		min-width: 0;
	}
	.title p,
	.summary {
		margin: 0;
	}
	.summary {
		flex: 1 1 100%;
		font: 700 1.1rem var(--heading);
	}
	.actions {
		display: flex;
		flex-wrap: wrap;
		gap: 0.75rem;
	}
	.stripe {
		flex: 1 1 100%;
		height: 10px;
		border: var(--border-thin);
	}
	.result {
		border: var(--border);
		box-shadow: var(--shadow);
		background: var(--ink);
		color: var(--white);
		padding: 1rem 1.2rem;
	}
	.result.failed {
		background: var(--red);
		color: var(--ink);
	}
	.result pre {
		color: var(--ink);
		margin-top: 0.6rem;
	}
	.columns {
		display: grid;
		grid-template-columns: minmax(0, 2fr) minmax(0, 1fr);
		gap: 1.75rem;
		align-items: start;
	}
	@media (max-width: 55rem) {
		.columns {
			grid-template-columns: minmax(0, 1fr);
		}
	}
	aside {
		display: flex;
		flex-direction: column;
		gap: 1.25rem;
	}
	aside h2 {
		margin-bottom: 0.6rem;
	}
	.timeline {
		list-style: none;
		margin: 1rem 0 0;
		padding: 0;
	}
	.timeline li {
		display: grid;
		grid-template-columns: 2.4rem minmax(0, 1fr);
		gap: 0.9rem;
		position: relative;
		padding-bottom: 1.1rem;
	}
	/* The thread that joins the steps. */
	.timeline li:not(:last-child)::before {
		content: '';
		position: absolute;
		left: calc(1.2rem - 3px);
		top: 1.6rem;
		bottom: 0;
		width: 6px;
		background: var(--ink);
	}
	.node {
		display: grid;
		place-items: center;
		width: 2.4rem;
		height: 2.4rem;
		border: var(--border);
		font-weight: 700;
		z-index: 1;
	}
	.node.small {
		background: var(--white);
	}
	.item {
		background: var(--white);
		border: var(--border);
		box-shadow: var(--shadow-sm);
		padding: 0.65rem 0.85rem;
		display: flex;
		flex-direction: column;
		gap: 0.5rem;
	}
	.item.failed {
		background: var(--red-soft);
	}
	.item.plain {
		border: 0;
		box-shadow: none;
		background: none;
		flex-direction: row;
		flex-wrap: wrap;
		align-items: center;
		padding-inline: 0;
	}
	.line {
		display: flex;
		flex-wrap: wrap;
		align-items: center;
		gap: 0.6rem;
	}
	.item .stripe {
		flex: none;
	}
	.retry {
		background: var(--red);
	}
	summary {
		cursor: pointer;
		font: 700 0.85rem var(--heading);
		margin-bottom: 0.4rem;
	}
	.countdown {
		display: block;
		font: 800 1.8rem var(--display);
		color: var(--purple);
	}
	.timers p {
		margin: 0 0 0.6rem;
		overflow-wrap: anywhere;
	}
	dl {
		display: grid;
		grid-template-columns: auto 1fr;
		gap: 0.3rem 1rem;
		margin: 0 0 0.8rem;
	}
	dt {
		font: 700 0.85rem var(--heading);
	}
	dd {
		margin: 0;
	}
	form {
		display: flex;
		flex-direction: column;
		align-items: stretch;
		gap: 1rem;
	}
</style>
