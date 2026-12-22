import { existsSync } from 'node:fs';
import { expect, header, order, test, untilStatus } from './support.ts';

test('a run is started from the templates page, and a bad input is refused', async ({
	page,
	prefix
}) => {
	await page.goto('/#/templates');
	const card = page.getByRole('article').filter({ hasText: 'shop/order' });
	await expect(card).toContainText('order');
	await card.getByRole('button', { name: 'Start a run' }).click();
	const dialog = page.getByRole('dialog', { name: 'Start order' });
	// The form has a field for each property the schema asks for.
	await expect(dialog.getByLabel('amount')).toBeVisible();
	await expect(dialog.getByLabel('card')).toBeVisible();
	await dialog.getByLabel('Run name (optional)').fill(`${prefix}from-ui`);

	// An amount that is missing is refused by the server, which checks the input against the schema.
	await dialog.getByLabel('amount').clear();
	await dialog.getByLabel('card').fill('visa');
	await dialog.getByRole('button', { name: 'Start', exact: true }).click();
	await expect(dialog.getByRole('alert')).toContainText('amount');

	await dialog.getByLabel('amount').fill('30');
	await dialog.getByRole('button', { name: 'Start', exact: true }).click();
	await expect(page).toHaveURL(new RegExp(`#/runs/shop\\.${prefix.replace('.', '\\.')}from-ui$`));
	await expect(header(page)).toContainText('Finished with a result.');
});

test('the form and the JSON view show the same input', async ({ page }) => {
	await page.goto('/#/templates');
	const card = page.getByRole('article').filter({ hasText: 'shop/order' });
	await card.getByRole('button', { name: 'Start a run' }).click();
	const dialog = page.getByRole('dialog', { name: 'Start order' });
	await dialog.getByLabel('amount').fill('150');
	await dialog.getByLabel('card').fill('amex');
	await dialog.getByRole('button', { name: 'JSON' }).click();
	await expect(dialog.getByLabel('Input (JSON)')).toHaveValue(/"amount": 150[\s\S]*"card": "amex"/);
	await dialog.getByLabel('Input (JSON)').fill('{"amount": 7, "card": "visa"');
	await expect(dialog.getByText('Not valid JSON.')).toBeVisible();
	await expect(dialog.getByRole('button', { name: 'Start', exact: true })).toBeDisabled();
	await dialog.getByLabel('Input (JSON)').fill('{"amount": 7, "card": "visa"}');
	await dialog.getByRole('button', { name: 'Form' }).click();
	await expect(dialog.getByLabel('amount')).toHaveValue('7');
});

test('a template whose schema is not known cannot be started', async ({ page }) => {
	await page.goto('/#/templates');
	const card = page.getByRole('article').filter({ hasText: 'unlearned' });
	await expect(card.getByRole('button', { name: 'Start a run' })).toBeDisabled();
});

test('the workers page lists the worker and what it runs', async ({ page }) => {
	await page.goto('/#/workers');
	await expect(page.getByRole('main')).toContainText('e2e-worker');
	await expect(page.getByRole('main')).toContainText('shop/reminder');
});

test('a template draws the shape of the workflow from its latest finished run', async ({
	page,
	request,
	prefix
}) => {
	// The shape needs graphfu in the build (`mise run graphfu`).
	test.skip(!existsSync('src/lib/graphfu/graphfu_bg.wasm'), 'graphfu is not built in');
	await order(request, `${prefix}shape`, 10);
	await untilStatus(request, `${prefix}shape`, 'completed');
	await page.goto('/#/templates');
	const card = page.getByRole('article').filter({ hasText: 'shop/order' });
	const graph = card.getByTestId('run-graph');
	await expect(graph.locator('svg')).toContainText('shop.charge_card');
	// A template's shape is only a picture: it is not a filter, and nothing in it is running.
	await expect(graph.getByRole('button')).toHaveCount(0);
});
