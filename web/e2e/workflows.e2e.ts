import { expect, header, test } from './support.ts';

test('a run is started from the workflows page, and a bad input is refused', async ({
	page,
	prefix
}) => {
	await page.goto('/#/workflows');
	const card = page.getByRole('article').filter({ hasText: 'shop/order' });
	await expect(card).toContainText('Signals: approve');
	await card.getByRole('button', { name: 'Start a run' }).click();
	const dialog = page.getByRole('dialog', { name: 'Start shop/order' });
	// The input starts as the shape the schema asks for.
	await expect(dialog.getByLabel('Input (JSON)')).toHaveValue(/"amount"[\s\S]*"card"/);
	await dialog.getByLabel('Run id (optional)').fill(`${prefix}from-ui`);

	await dialog.getByLabel('Input (JSON)').fill('{"amount": "lots", "card": "visa"}');
	await dialog.getByRole('button', { name: 'Start', exact: true }).click();
	await expect(dialog.getByRole('alert')).toContainText('/amount');

	await dialog.getByLabel('Input (JSON)').fill('{"amount": 30, "card": "visa"}');
	await dialog.getByRole('button', { name: 'Start', exact: true }).click();
	await expect(page).toHaveURL(new RegExp(`#/runs/${prefix}from-ui$`));
	await expect(header(page)).toContainText('Finished with a result.');
});

test('the workers page lists the worker and what it runs', async ({ page }) => {
	await page.goto('/#/workers');
	await expect(page.getByRole('main')).toContainText('e2e-worker');
	await expect(page.getByRole('main')).toContainText('shop/reminder');
});
