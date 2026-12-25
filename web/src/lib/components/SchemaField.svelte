<script lang="ts">
	import Self from './SchemaField.svelte';
	import { pretty } from '#lib/format.ts';
	import { blank, describe, variantIndex, type Schema } from '#lib/schema.ts';

	interface Props {
		/** The whole schema, which `$ref`s point into. */
		root: Schema;
		schema: Schema;
		value: unknown;
		label?: string;
		/** An optional property can be left out. */
		required?: boolean;
	}

	let { root, schema, value = $bindable(), label = '', required = true }: Props = $props();

	const id = $props.id();
	const info = $derived(describe(root, schema));
	const field = $derived(info.field);
	const name = $derived(label || info.title || '');

	/** The variant of a choice that is showing. */
	let picked = $state<number | null>(null);
	const variant = $derived(
		field.kind === 'choice' ? (picked ?? variantIndex(root, field.variants, value)) : 0
	);

	/** The text of a JSON field, and what is wrong with it. */
	let text = $state<string | null>(null);
	let problem = $state<string | null>(null);

	function edit(next: string) {
		text = next;
		try {
			value = JSON.parse(next);
			problem = null;
		} catch {
			problem = 'Not valid JSON: the last valid value is kept.';
		}
	}

	function toggleNone(none: boolean) {
		// A value of its own kind to start from, not another `null`.
		value = none ? null : (blank(root, { ...schema, default: undefined }) ?? blank(root, schema));
	}

	const object = $derived(
		value !== null && typeof value === 'object' && !Array.isArray(value)
			? (value as Record<string, unknown>)
			: null
	);
	const list = $derived(Array.isArray(value) ? (value as unknown[]) : null);
	const inputType = $derived(
		field.kind === 'string'
			? field.format === 'date'
				? 'date'
				: field.format === 'email'
					? 'email'
					: field.format === 'uri'
						? 'url'
						: 'text'
			: 'text'
	);
</script>

<div class="field" class:nested={field.kind === 'object' || field.kind === 'array'}>
	{#if field.kind === 'boolean'}
		<label class="check" for={id}>
			<input {id} type="checkbox" bind:checked={value as boolean} />
			{name}
		</label>
	{:else if name}
		<label for={id}>
			{name}{#if !required}<span class="muted"> (optional)</span>{/if}
		</label>
	{/if}
	{#if info.description}<p class="muted help">{info.description}</p>{/if}

	{#if info.nullable}
		<label class="check none">
			<input
				type="checkbox"
				checked={value === null}
				onchange={(event) => toggleNone(event.currentTarget.checked)}
			/>
			no value
		</label>
	{/if}

	{#if value === null && info.nullable}
		<!-- Nothing to edit. -->
	{:else if field.kind === 'string'}
		<input
			{id}
			type={inputType}
			value={typeof value === 'string' ? value : ''}
			minlength={field.minLength}
			maxlength={field.maxLength}
			pattern={field.pattern}
			oninput={(event) => (value = event.currentTarget.value)}
		/>
	{:else if field.kind === 'number'}
		<input
			{id}
			type="number"
			step={field.integer ? 1 : 'any'}
			min={field.minimum}
			max={field.maximum}
			value={typeof value === 'number' ? value : ''}
			oninput={(event) => {
				const text = event.currentTarget.value;
				value = text === '' ? null : Number(text);
			}}
		/>
	{:else if field.kind === 'boolean'}
		<!-- The checkbox is in the label. -->
	{:else if field.kind === 'enum'}
		<select
			{id}
			value={field.options.findIndex((option) => option === value)}
			onchange={(event) => (value = field.options[Number(event.currentTarget.value)])}
		>
			{#each field.options as option, index (index)}
				<option value={index}>{String(option)}</option>
			{/each}
		</select>
	{:else if field.kind === 'object'}
		{#if object}
			{#each field.properties as property (property.name)}
				{#if property.required || property.name in object}
					<div class="property">
						<Self
							{root}
							schema={property.schema}
							label={property.name}
							required={property.required}
							bind:value={object[property.name]}
						/>
						{#if !property.required}
							<button
								class="link"
								type="button"
								onclick={() => delete object[property.name]}
							>
								Remove {property.name}
							</button>
						{/if}
					</div>
				{/if}
			{/each}
			{#each field.properties.filter((p) => !p.required && !(p.name in object)) as property (property.name)}
				<button
					class="link"
					type="button"
					onclick={() => (object[property.name] = blank(root, property.schema))}
				>
					Add {property.name}
				</button>
			{/each}
		{:else}
			<p class="muted">No value.</p>
		{/if}
	{:else if field.kind === 'array'}
		{#if list}
			{#each list as _, index (index)}
				<div class="item">
					<Self {root} schema={field.items} label={`${index + 1}`} bind:value={list[index]} />
					<button class="link" type="button" onclick={() => list.splice(index, 1)}>Remove</button>
				</div>
			{/each}
			<button class="link" type="button" onclick={() => list.push(blank(root, field.items))}>
				Add item
			</button>
		{:else}
			<p class="muted">No value.</p>
		{/if}
	{:else if field.kind === 'choice'}
		<select
			{id}
			value={variant}
			onchange={(event) => {
				picked = Number(event.currentTarget.value);
				value = blank(root, field.variants[picked].schema);
			}}
		>
			{#each field.variants as option, index (index)}
				<option value={index}>{option.label}</option>
			{/each}
		</select>
		<Self {root} schema={field.variants[variant].schema} bind:value />
	{:else}
		<textarea
			{id}
			rows="4"
			aria-invalid={problem ? true : undefined}
			value={text ?? pretty(value)}
			oninput={(event) => edit(event.currentTarget.value)}
		></textarea>
		{#if problem}<p class="problem">{problem}</p>{/if}
	{/if}
</div>

<style>
	.field {
		display: flex;
		flex-direction: column;
		gap: 0.4rem;
	}
	.nested {
		border-left: 4px solid var(--purple-soft);
		padding-left: 0.9rem;
	}
	.property,
	.item {
		display: flex;
		flex-direction: column;
		gap: 0.3rem;
	}
	.help,
	.problem {
		margin: 0;
		font-size: 0.85rem;
	}
	.problem {
		font-weight: 700;
	}
	.check {
		display: flex;
		align-items: center;
		gap: 0.5rem;
		margin: 0;
	}
	.check input {
		width: auto;
		box-shadow: none;
	}
	.none {
		font-weight: 400;
	}
	.link {
		align-self: flex-start;
		background: none;
		border: none;
		padding: 0;
		font: 700 0.85rem var(--heading);
		color: var(--purple);
		text-decoration: underline;
		cursor: pointer;
	}
</style>
