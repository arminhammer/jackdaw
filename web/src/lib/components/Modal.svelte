<script lang="ts">
	import type { Snippet } from 'svelte';

	let {
		title,
		onclose,
		children
	}: { title: string; onclose: () => void; children: Snippet } = $props();

	// A native modal dialog traps focus and closes on Escape.
	const open = (dialog: HTMLDialogElement) => dialog.showModal();
</script>

<dialog use:open {onclose} aria-label={title}>
	<div class="head">
		<h2>{title}</h2>
		<button class="btn" type="button" onclick={onclose} aria-label="Close">✕</button>
	</div>
	<div class="body">{@render children()}</div>
</dialog>

<style>
	dialog {
		width: min(38rem, calc(100vw - 2rem));
		padding: 0;
		border: 4px solid var(--ink);
		box-shadow: 12px 12px 0 var(--ink);
		background: var(--paper);
	}
	dialog::backdrop {
		background: rgb(122 43 245 / 0.65);
	}
	.head {
		display: flex;
		align-items: center;
		justify-content: space-between;
		gap: 1rem;
		padding: 0.8rem 1.2rem;
		border-bottom: var(--border);
		background: var(--purple-soft);
	}
	.body {
		display: flex;
		flex-direction: column;
		gap: 1rem;
		padding: 1.2rem;
	}
</style>
