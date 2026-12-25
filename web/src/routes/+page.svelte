<script lang="ts">
	import { api, runHref, workflowName, type RunSummary, type Status, type Tally } from '#lib/api.ts';
	import StatusBadge from '#lib/components/StatusBadge.svelte';
	import { since, span } from '#lib/format.ts';
	import { live } from '#lib/live.svelte.ts';
	import { refresher } from '#lib/refresh.ts';
	import { isActive, STATUSES } from '#lib/status.ts';
	import { total } from '#lib/tally.ts';

	/** The most runs a lane of the board shows, and a page of the table. */
	const LANE = 15;
	const PAGE = 50;

	let view = $state<'board' | 'table'>('board');
	let only = $state<Status | null>(null);
	let workflow = $state('');
	let search = $state('');
	/** Where each page of the table after the first started: the last is the one shown. */
	let cursors = $state<string[]>([]);

	/** What the server last said: counts, and the runs of the board's lanes or of the table's page. */
	interface Shown {
		tallies: Tally[];
		lanes: Partial<Record<Status, RunSummary[]>>;
		rows: RunSummary[];
		next: string | null;
	}
	let shown = $state<Shown | null>(null);

	const refresh = refresher<Shown>((value) => {
		// A page emptied by deletions: go back one.
		if (view === 'table' && cursors.length && !value.rows.length && !value.next) cursors.pop();
		else shown = value;
	});

	$effect(() => {
		// Read here, not in the load, so that a change of any of them loads again.
		const asked = { view, only, workflow, search: search.trim(), after: cursors.at(-1) };
		void live.version;
		refresh(JSON.stringify(asked), async () => {
			const filter = { workflow: asked.workflow, search: asked.search };
			const tallies = api.counts(asked.search);
			if (asked.view === 'table') {
				const page = await api.runs({
					...filter,
					status: asked.only,
					after: asked.after,
					limit: PAGE
				});
				return { tallies: await tallies, lanes: {}, rows: page.items, next: page.next };
			}
			const wanted = STATUSES.filter((s) => !asked.only || s.status === asked.only);
			const lanes = await Promise.all(
				wanted.map(async (s) => {
					const page = await api.runs({ ...filter, status: s.status, limit: LANE });
					return [s.status, page.items] as const;
				})
			);
			return { tallies: await tallies, lanes: Object.fromEntries(lanes), rows: [], next: null };
		});
	});

	/** Filters apply from the first page. */
	function filtered() {
		cursors = [];
	}
	function pick(status: Status | null) {
		only = status;
		filtered();
	}

	const tallies = $derived(shown?.tallies ?? []);
	const names = $derived([...new Set(tallies.map((t) => workflowName(t.workflow)))].sort());
	const lanes = $derived(STATUSES.filter((s) => !only || s.status === only));
	const matching = $derived(total(tallies, only, workflow));
	const pages = $derived(Math.max(Math.ceil(matching / PAGE), cursors.length + 1));

	/**
	 * Whether nothing can run a pending run: no live worker registers its workflow and no template has a pool that
	 * would start one. A run whose pool is at zero is not orphaned: the pool starts a worker for it.
	 */
	const orphaned = (run: RunSummary) =>
		run.status === 'pending' &&
		!live.workers.some((worker) =>
			worker.workflows.some(
				(entry) =>
					workflowName(entry.id) === workflowName(run.workflow) &&
					entry.id.version === run.workflow.version
			)
		) &&
		!live.templates.some(
			(template) =>
				template.workflow === workflowName(run.workflow) && template.version === run.workflow.version
		);

	const age = (run: RunSummary) =>
		isActive(run.status) || !run.started_at || !run.updated_at
			? since(run.started_at, live.now)
			: `took ${span(Date.parse(run.updated_at) - Date.parse(run.started_at))}`;
</script>

<h1>Runs</h1>

<section class="tiles" aria-label="Runs by state; select one to filter">
	{#each STATUSES as s (s.status)}
		<button
			class="tile state-{s.status}"
			type="button"
			aria-pressed={only === s.status}
			onclick={() => pick(only === s.status ? null : s.status)}
		>
			<span class="count">{total(tallies, s.status, workflow)}</span>
			<span class="name"><span aria-hidden="true">{s.mark}</span> {s.label}</span>
		</button>
	{/each}
</section>

<section class="filters" aria-label="Filters">
	<input
		type="search"
		placeholder="Search by run id"
		aria-label="Search by run id"
		bind:value={search}
		oninput={filtered}
	/>
	<select aria-label="Workflow" bind:value={workflow} onchange={filtered}>
		<option value="">All workflows</option>
		{#each names as name (name)}
			<option value={name}>{name}</option>
		{/each}
	</select>
	<div class="views" role="group" aria-label="View">
		<button class="btn" type="button" aria-pressed={view === 'board'} onclick={() => (view = 'board')}>
			Board
		</button>
		<button class="btn" type="button" aria-pressed={view === 'table'} onclick={() => (view = 'table')}>
			Table
		</button>
	</div>
</section>

{#if !shown}
	<p class="card">Loading runs…</p>
{:else if tallies.length === 0 && !search.trim()}
	<div class="card empty">
		<h2>No runs yet</h2>
		<p>Start one from the Templates page.</p>
		<a class="btn purple" href="#/templates">Go to templates</a>
	</div>
{:else if view === 'board'}
	<section class="board" class:single={only} aria-label="Board">
		{#each lanes as s (s.status)}
			{@const runs = shown.lanes[s.status] ?? []}
			{@const all = total(tallies, s.status, workflow)}
			<div class="lane">
				<h2 class="state-{s.status}">
					<span><span aria-hidden="true">{s.mark}</span> {s.label}</span>
					<span class="mono">{all}</span>
				</h2>
				<ul>
					{#each runs as run (run.id)}
						<li>
							<a class="run" class:fresh={live.fresh(run.id)} href={runHref(run.id)}>
								{#if run.status === 'running'}<span class="stripe marching"></span>{/if}
								<strong>{run.id}</strong>
								<span class="mono">{workflowName(run.workflow)}</span>
								<span class="muted">{age(run)}</span>
								{#if orphaned(run)}<span class="chip warn">no worker for it</span>{/if}
								{#if run.deletion_requested_at}<span class="chip warn">deleting</span>{/if}
							</a>
						</li>
					{:else}
						<li class="none muted">None</li>
					{/each}
				</ul>
				{#if all > runs.length && runs.length}
					<button class="btn" type="button" onclick={() => (pick(s.status), (view = 'table'))}>
						{all - runs.length} more
					</button>
				{/if}
			</div>
		{/each}
	</section>
{:else}
	<div class="scroll">
		<table>
			<thead>
				<tr><th>State</th><th>Run</th><th>Workflow</th><th>Version</th><th>Time</th></tr>
			</thead>
			<tbody>
				{#each shown.rows as run (run.id)}
					<tr class:fresh={live.fresh(run.id)}>
						<td><StatusBadge status={run.status} deleting={!!run.deletion_requested_at} /></td>
						<td>
							<a href={runHref(run.id)}><strong>{run.id}</strong></a>
							{#if orphaned(run)}<span class="chip warn">no worker for it</span>{/if}
						</td>
						<td class="mono">{workflowName(run.workflow)}</td>
						<td class="mono">{run.workflow.version}</td>
						<td class="muted">{age(run)}</td>
					</tr>
				{:else}
					<tr><td colspan="5">No runs match.</td></tr>
				{/each}
			</tbody>
		</table>
	</div>
	<nav class="pages" aria-label="Pages">
		<button class="btn" type="button" disabled={!cursors.length} onclick={() => cursors.pop()}>
			← Newer
		</button>
		<span class="mono">
			Page {cursors.length + 1} of {pages} · {matching} run{matching === 1 ? '' : 's'}
		</span>
		<button
			class="btn"
			type="button"
			disabled={!shown.next}
			onclick={() => shown?.next && cursors.push(shown.next)}
		>
			Older →
		</button>
	</nav>
{/if}

<style>
	.tiles {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(9rem, 1fr));
		gap: 1rem;
	}
	.tile {
		display: flex;
		flex-direction: column;
		align-items: flex-start;
		border: var(--border);
		box-shadow: var(--shadow);
		padding: 0.6rem 1rem 0.8rem;
		cursor: pointer;
		text-align: left;
		transition:
			transform 0.1s,
			box-shadow 0.1s;
	}
	.tile:hover {
		transform: translate(-2px, -2px);
		box-shadow: var(--shadow-lg);
	}
	.tile[aria-pressed='true'] {
		transform: translate(4px, 4px);
		box-shadow: none;
		outline: 4px solid var(--ink);
		outline-offset: 3px;
	}
	.count {
		font: 800 2.6rem/1.1 var(--display);
	}
	.name {
		font: 700 0.85rem var(--heading);
		text-transform: uppercase;
	}
	.filters {
		display: flex;
		flex-wrap: wrap;
		gap: 1rem;
	}
	.filters input {
		flex: 2 1 14rem;
		width: auto;
	}
	.filters select {
		flex: 1 1 12rem;
		width: auto;
	}
	.views {
		display: flex;
		gap: 0.6rem;
	}
	.board {
		display: grid;
		grid-template-columns: repeat(5, minmax(12rem, 1fr));
		gap: 1rem;
		overflow-x: auto;
		/* Room for the shadows inside the scrolling box. */
		padding: 0 8px 8px 0;
		align-items: start;
	}
	.board.single {
		grid-template-columns: minmax(0, 32rem);
	}
	@media (max-width: 60rem) {
		.board {
			grid-template-columns: minmax(0, 1fr);
		}
	}
	.lane {
		display: flex;
		flex-direction: column;
		gap: 0.8rem;
		min-width: 0;
	}
	.lane h2 {
		display: flex;
		justify-content: space-between;
		align-items: center;
		border: var(--border);
		box-shadow: var(--shadow-sm);
		font-size: 1rem;
		text-transform: uppercase;
		padding: 0.45rem 0.7rem;
	}
	ul {
		list-style: none;
		margin: 0;
		padding: 0;
		display: flex;
		flex-direction: column;
		gap: 0.8rem;
	}
	.run {
		display: flex;
		flex-direction: column;
		align-items: flex-start;
		gap: 0.15rem;
		background: var(--white);
		border: var(--border);
		box-shadow: var(--shadow-sm);
		padding: 0.6rem 0.75rem;
		text-decoration: none;
		overflow-wrap: anywhere;
		transition:
			transform 0.1s,
			box-shadow 0.1s;
	}
	.run:hover {
		transform: translate(-2px, -2px);
		box-shadow: var(--shadow);
	}
	.stripe {
		align-self: stretch;
		height: 8px;
		border: 1px solid var(--ink);
		margin-bottom: 0.25rem;
	}
	/* A run that has just changed state. */
	.run.fresh {
		background: var(--purple-soft);
		box-shadow: 5px 5px 0 var(--purple);
		animation: pop 0.35s ease-out;
	}
	tr.fresh {
		background: var(--purple-soft);
	}
	@keyframes pop {
		from {
			transform: scale(1.06);
		}
	}
	.warn {
		background: var(--red);
	}
	.none {
		border: 2px dashed var(--ink);
		padding: 0.6rem;
		text-align: center;
	}
	.pages {
		display: flex;
		flex-wrap: wrap;
		align-items: center;
		justify-content: space-between;
		gap: 1rem;
	}
	.scroll {
		overflow-x: auto;
		padding: 0 8px 8px 0;
	}
	table {
		width: 100%;
		border-collapse: collapse;
		background: var(--white);
		border: var(--border);
		box-shadow: var(--shadow);
	}
	th {
		background: var(--ink);
		color: var(--white);
		font: 700 0.8rem var(--heading);
		text-transform: uppercase;
		text-align: left;
	}
	th,
	td {
		padding: 0.55rem 0.8rem;
		border-bottom: var(--border-thin);
	}
	.empty {
		display: flex;
		flex-direction: column;
		align-items: flex-start;
		gap: 0.5rem;
	}
</style>
