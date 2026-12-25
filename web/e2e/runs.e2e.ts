import { existsSync } from 'node:fs';
import { expect, header, lane, openRun, order, search, submit, test, tile, untilStatus } from './support.ts';

test('the board follows a run that waits for a signal sent from its page', async ({
	page,
	context,
	request,
	prefix
}) => {
	const id = `${prefix}big`;
	await page.goto('/');
	await order(request, id, 250);
	await search(page, prefix);
	await expect(lane(page, 'Running').getByRole('link', { name: id })).toBeVisible();
	await expect(tile(page, 'Running')).toContainText('1');

	// The signal is sent from a second tab; the board in the first moves without a reload.
	const detail = await context.newPage();
	await openRun(detail, id);
	await expect(header(detail)).toContainText('waiting for a signal');
	await detail.getByRole('button', { name: 'Send signal' }).click();
	const dialog = detail.getByRole('dialog', { name: 'Send a signal' });
	await expect(dialog.getByLabel('Signal')).toHaveValue('approve');
	await dialog.getByLabel('Argument', { exact: true }).fill('armin');
	await dialog.getByRole('button', { name: 'Send', exact: true }).click();

	await expect(header(detail)).toContainText('Finished with a result.');
	await expect(detail.getByRole('heading', { name: 'Output' })).toBeVisible();
	// With graphfu built in (`mise run graphfu`) the run's steps are also drawn as a graph.
	if (existsSync('src/lib/graphfu/graphfu_bg.wasm')) {
		const graph = detail.getByTestId('run-graph');
		await expect(graph.locator('svg')).toContainText('charge_card');
		// Choosing a step in the graph narrows the timeline to it; choosing it again brings the rest back.
		const names = detail.getByRole('region', { name: 'What happened' }).locator('li strong');
		const total = await names.count();
		await graph.getByRole('button', { name: 'Show only shop.charge_card' }).click();
		await expect(names).toHaveText(['shop.charge_card']);
		// One step in view shows what it was called with, what it returned, and where it ran.
		const step = detail.getByRole('region', { name: 'What happened' });
		await expect(step.locator('details.input pre')).toContainText('visa');
		await expect(step.locator('details.result')).toBeVisible();
		await expect(step.locator('details.context')).toContainText('Attempts');
		await graph.getByRole('button', { name: 'Show only shop.charge_card' }).click();
		await expect(names).toHaveCount(total);
	}
	await expect(lane(page, 'Completed').getByRole('link', { name: id })).toBeVisible();
	await expect(lane(page, 'Running').getByRole('link', { name: id })).toHaveCount(0);
});

test('a signal argument of the wrong type is refused in the dialog', async ({
	page,
	request,
	prefix
}) => {
	const id = `${prefix}waiting`;
	await order(request, id, 250);
	await untilStatus(request, id, 'running');
	await openRun(page, id);
	await page.getByRole('button', { name: 'Send signal' }).click();
	const dialog = page.getByRole('dialog');
	// The form offers a text field for a string; JSON lets a number be tried.
	await dialog.getByRole('button', { name: 'JSON' }).click();
	await dialog.getByLabel('Argument (JSON)').fill('7');
	await dialog.getByRole('button', { name: 'Send', exact: true }).click();
	await expect(dialog.getByRole('alert')).toContainText('not valid');
});

test('a retried task and a failed run say what happened', async ({ page, request, prefix }) => {
	await order(request, `${prefix}retry`, 10, `flaky-${prefix}`);
	await order(request, `${prefix}declined`, 10, 'declined');

	await openRun(page, `${prefix}retry`);
	await expect(header(page)).toContainText('Finished with a result.');
	const timeline = page.getByRole('region', { name: 'What happened' });
	const charge = timeline.getByRole('listitem').filter({ hasText: 'charge_card' });
	await expect(charge).toContainText('retried 1×');

	await openRun(page, `${prefix}declined`);
	await expect(header(page)).toContainText('Failed at shop.charge_card.');
	await expect(page.getByText('the card was declined').first()).toBeVisible();
	await expect(page.getByRole('button', { name: 'Send signal' })).toHaveCount(0);
});

test('a sleeping run shows its timer, and can be cancelled', async ({ page, request, prefix }) => {
	const id = `${prefix}nap`;
	await submit(request, 'reminder', id, 48);
	await openRun(page, id);
	await expect(header(page)).toContainText('Waiting on a timer.');
	await expect(page.getByRole('heading', { name: 'Timers' })).toBeVisible();

	await page.getByRole('button', { name: 'Cancel', exact: true }).click();
	await page.getByRole('dialog').getByRole('button', { name: /cancel the run/i }).click();
	await expect(header(page)).toContainText('Cancelled before it finished.');
});

test('a running run can be deleted from its page', async ({ page, request, prefix }) => {
	const id = `${prefix}doomed`;
	await order(request, id, 500);
	await untilStatus(request, id, 'running');
	await openRun(page, id);
	await page.getByRole('button', { name: 'Delete', exact: true }).click();
	await page.getByRole('dialog').getByRole('button', { name: 'Delete the run' }).click();
	// It is cancelled first and removed when it has ended.
	await expect
		.poll(async () => (await request.get(`/v1/runs/${id}`)).status())
		.toBe(404);
	await openRun(page, id);
	await expect(page.getByRole('heading', { name: 'This run does not exist' })).toBeVisible();
});

test('a run no worker registers is marked as waiting', async ({ page, request, prefix }) => {
	const id = `${prefix}ghost`;
	await submit(request, 'ghost', id, null);
	await page.goto('/');
	await search(page, prefix);
	await expect(lane(page, 'Pending').getByRole('link', { name: id })).toContainText(
		'no worker for it'
	);
	await lane(page, 'Pending').getByRole('link', { name: id }).click();
	await expect(header(page)).toContainText('No live worker registers shop/ghost@1');
});
