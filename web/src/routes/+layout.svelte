<script lang="ts">
	import '@fontsource/syne/800.css';
	import '@fontsource/space-grotesk/700.css';
	import '@fontsource/inter/400.css';
	import '@fontsource/inter/600.css';
	import '@fontsource/space-mono/400.css';
	import '../app.css';
	import { page } from '$app/state';
	import { onMount } from 'svelte';
	import { live } from '#lib/live.svelte.ts';

	let { children } = $props();

	onMount(() => live.start());

	const links = [
		{ href: '#/', label: 'Runs', here: (path: string) => path === '/' || path.startsWith('/runs') },
		{ href: '#/workflows', label: 'Workflows', here: (path: string) => path === '/workflows' },
		{ href: '#/workers', label: 'Workers', here: (path: string) => path === '/workers' }
	];
	// With the hash router, the page's path is in the fragment.
	const path = $derived(page.url.hash.slice(1).split('?')[0] || '/');
</script>

<header>
	<a class="logo" href="#/">jackdaw</a>
	<nav aria-label="Main">
		{#each links as link (link.href)}
			<a class="btn" href={link.href} aria-current={link.here(path) ? 'page' : undefined}>
				{link.label}
			</a>
		{/each}
	</nav>
	<span class="connection" class:down={live.error} role="status">
		<span class="dot" aria-hidden="true"></span>
		{live.error ? 'Offline' : 'Live'}
	</span>
</header>

<main>
	{#if live.error}
		<p class="banner">Cannot reach the server: {live.error}. Trying again.</p>
	{/if}
	{@render children()}
</main>

<style>
	header {
		display: flex;
		flex-wrap: wrap;
		align-items: center;
		gap: 1rem;
		padding: 0.9rem clamp(1rem, 3vw, 2rem);
		background: var(--ink);
		border-bottom: 6px solid var(--purple);
	}
	.logo {
		font: 800 1.6rem var(--display);
		text-decoration: none;
		background: var(--red);
		border: var(--border);
		box-shadow: 4px 4px 0 var(--purple);
		padding: 0 0.7rem;
		transform: rotate(-2deg);
	}
	nav {
		display: flex;
		gap: 0.75rem;
		flex: 1;
	}
	nav .btn {
		box-shadow: 3px 3px 0 var(--purple);
	}
	nav .btn[aria-current='page'] {
		background: var(--purple);
		color: var(--white);
		border-color: var(--white);
	}
	.connection {
		display: inline-flex;
		align-items: center;
		gap: 0.5rem;
		color: var(--white);
		font: 700 0.85rem var(--heading);
		text-transform: uppercase;
	}
	.dot {
		width: 0.8rem;
		height: 0.8rem;
		background: var(--purple);
		border: 2px solid var(--white);
		animation: blink 1.6s steps(2) infinite;
	}
	.down .dot {
		background: var(--red);
		animation: none;
	}
	@keyframes blink {
		50% {
			opacity: 0.25;
		}
	}
	main {
		display: flex;
		flex-direction: column;
		gap: 1.75rem;
		max-width: 90rem;
		margin: 0 auto;
		padding: clamp(1rem, 3vw, 2rem);
	}
</style>
