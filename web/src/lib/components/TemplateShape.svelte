<script lang="ts">
	import { api, type RunEvent, type TemplateEntry } from '#lib/api.ts';
	import RunGraph from '#lib/components/RunGraph.svelte';
	import { timeline, type Step } from '#lib/steps.ts';

	let { entry }: { entry: TemplateEntry } = $props();

	let steps = $state<Step[]>([]);
	let looked = $state(false);

	/**
	 * What a workflow does is code, so the shape of a template is the one of its newest finished run: the steps that
	 * run took, with forks and joins read from when they ran.
	 */
	$effect(() => {
		// The list filters by `namespace/name`, so a run of another version of the workflow can stand in.
		const workflow = entry.workflow;
		let current = true;
		looked = false;
		(async () => {
			try {
				const page = await api.runs({ workflow, status: 'completed', limit: 1 });
				const newest = page.items[0];
				const events: RunEvent[] = newest ? await api.history(newest.id) : [];
				if (current) steps = timeline(events, true).filter((e): e is Step => e.type === 'step');
			} catch {
				if (current) steps = [];
			} finally {
				if (current) looked = true;
			}
		})();
		return () => {
			current = false;
		};
	});
</script>

{#if steps.length > 0}
	<RunGraph {steps} plain title="Shape, from the latest finished run" />
{:else if looked}
	<p class="muted">The shape shows once a run of this workflow has finished.</p>
{/if}
