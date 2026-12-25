<script lang="ts">
	import SchemaField from './SchemaField.svelte';
	import { pretty } from '#lib/format.ts';
	import { describe, type Schema } from '#lib/schema.ts';

	interface Props {
		/** What the input must look like, if it is known. */
		schema: unknown;
		/** The input; set it to start from another one. */
		value: unknown;
		/** Whether what is in the JSON view cannot be read. */
		invalid?: boolean;
		/** What the input is called in the form. */
		label?: string;
	}

	let { schema, value = $bindable(), invalid = $bindable(false), label = 'Input' }: Props = $props();

	const root = $derived((schema ?? {}) as Schema);
	// A form needs a schema to lay out; without one, JSON is all there is.
	const formable = $derived(describe(root, root).field.kind !== 'json');

	let mode = $state<'form' | 'json'>('form');
	let text = $state('');
	let problem = $state<string | null>(null);

	$effect(() => {
		if (!formable && mode !== 'json') {
			text = pretty(value);
			mode = 'json';
		}
	});

	function toJson() {
		text = pretty(value);
		problem = null;
		invalid = false;
		mode = 'json';
	}

	function toForm() {
		try {
			value = JSON.parse(text);
		} catch {
			problem = 'Not valid JSON, so the form cannot show it.';
			return;
		}
		problem = null;
		invalid = false;
		mode = 'form';
	}

	function edit(next: string) {
		text = next;
		try {
			value = JSON.parse(next);
			problem = null;
			invalid = false;
		} catch {
			problem = 'Not valid JSON.';
			invalid = true;
		}
	}
</script>

<div class="editor">
	{#if formable}
		<div class="modes" role="group" aria-label="How to edit the input">
			<button class="btn" type="button" aria-pressed={mode === 'form'} onclick={toForm}>Form</button>
			<button class="btn" type="button" aria-pressed={mode === 'json'} onclick={toJson}>JSON</button>
		</div>
	{/if}
	{#if mode === 'form'}
		<SchemaField {root} schema={root} {label} bind:value />
	{:else}
		<label for="input-json">{label} (JSON)</label>
		<textarea
			id="input-json"
			rows="10"
			aria-invalid={problem ? true : undefined}
			value={text}
			oninput={(event) => edit(event.currentTarget.value)}
		></textarea>
		{#if problem}<p class="problem">{problem}</p>{/if}
	{/if}
</div>

<style>
	.editor {
		display: flex;
		flex-direction: column;
		gap: 0.75rem;
	}
	.modes {
		display: flex;
		gap: 0.5rem;
	}
	.modes .btn {
		padding: 0.2rem 0.8rem;
		box-shadow: 2px 2px 0 var(--ink);
	}
	.modes .btn[aria-pressed='true'] {
		background: var(--purple);
		color: var(--white);
	}
	.problem {
		margin: 0;
		font-weight: 700;
		font-size: 0.85rem;
	}
</style>
