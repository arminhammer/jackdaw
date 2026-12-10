<script lang="ts">
	import type { Status } from '#lib/api.ts';
	import { statusInfo } from '#lib/status.ts';

	let {
		status,
		deleting = false,
		big = false
	}: { status: Status; deleting?: boolean; big?: boolean } = $props();
	const info = $derived(statusInfo(status));
</script>

<span class="badge state-{status}" class:big title={info.meaning}>
	<span aria-hidden="true">{info.mark}</span>
	{info.label}
</span>
{#if deleting}
	<span class="badge deleting" class:big title="Being cancelled, then removed">Deleting</span>
{/if}

<style>
	.badge {
		display: inline-flex;
		align-items: center;
		gap: 0.35rem;
		border: var(--border-thin);
		box-shadow: 2px 2px 0 var(--ink);
		font: 700 0.75rem var(--heading);
		text-transform: uppercase;
		padding: 0.1rem 0.5rem;
		white-space: nowrap;
	}
	.big {
		border: var(--border);
		box-shadow: var(--shadow);
		font: 800 1.3rem var(--display);
		padding: 0.4rem 1rem;
		transform: rotate(-1.5deg);
	}
	.deleting {
		background: var(--red-soft);
	}
</style>
