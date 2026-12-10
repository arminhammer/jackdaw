import { expect, test as base, type APIRequestContext, type Page } from '@playwright/test';

/**
 * The tests share one server and run at the same time, so each gives its runs ids that start with its own `prefix`, and
 * looks at the runs list through a search for it.
 */
export const test = base.extend<{ prefix: string; failOnPageErrors: void }>({
	prefix: async ({}, use) => {
		await use(`e2e.${Math.random().toString(36).slice(2, 8)}-`);
	},
	failOnPageErrors: [
		async ({ page }, use) => {
			const errors: string[] = [];
			page.on('pageerror', (error) => errors.push(String(error)));
			await use();
			expect(errors).toEqual([]);
		},
		{ auto: true }
	]
});

export { expect };

export async function submit(
	request: APIRequestContext,
	name: string,
	id: string,
	input: unknown
) {
	const response = await request.post('/v1/runs', {
		data: { workflow: { namespace: 'shop', name, version: '1' }, id, input }
	});
	expect(response.status()).toBe(201);
}

export const order = (request: APIRequestContext, id: string, amount: number, card = 'visa') =>
	submit(request, 'order', id, { amount, card });

export async function untilStatus(request: APIRequestContext, id: string, status: string) {
	await expect
		.poll(async () => (await (await request.get(`/v1/runs/${id}`)).json()).status)
		.toBe(status);
}

export const openRun = (page: Page, id: string) => page.goto(`/#/runs/${id}`);

/** The card at the top of a run's page: its state and where it stands. */
export const header = (page: Page) => page.locator('main header');

export const search = (page: Page, text: string) =>
	page.getByRole('searchbox', { name: 'Search by run id' }).fill(text);

export const tile = (page: Page, label: string) =>
	// A tile's accessible name is its count and word: the mark is hidden from it.
	page.getByRole('button', { name: new RegExp(`^\\d+\\s*${label}$`, 'i') });

export const lane = (page: Page, label: string) =>
	page
		.getByRole('region', { name: 'Board' })
		.locator('.lane')
		.filter({ has: page.getByRole('heading', { name: new RegExp(label, 'i') }) });
