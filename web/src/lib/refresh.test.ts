import { describe, expect, it } from 'vitest';
import { refresher } from './refresh.ts';

/** A load that finishes when told to. */
function gate<T>() {
	let open!: (value: T) => void;
	const promise = new Promise<T>((resolve) => (open = resolve));
	return { load: () => promise, open };
}

const settle = () => new Promise((resolve) => setTimeout(resolve, 0));

describe('refresher', () => {
	it('drops what was asked for before something else', async () => {
		const seen: string[] = [];
		const ask = refresher<string>((value) => seen.push(value));
		const old = gate<string>();
		const current = gate<string>();
		ask('page 1', old.load);
		ask('page 2', current.load);
		old.open('one');
		await settle();
		current.open('two');
		await settle();
		expect(seen).toEqual(['two']);
	});

	it('shows a result while a newer look at the same thing waits', async () => {
		const seen: string[] = [];
		const ask = refresher<string>((value) => seen.push(value));
		const first = gate<string>();
		const skipped = gate<string>();
		const last = gate<string>();
		ask('page 1', first.load);
		ask('page 1', skipped.load);
		ask('page 1', last.load);
		first.open('a');
		last.open('c');
		await settle();
		expect(seen).toEqual(['a', 'c']);
	});
});
