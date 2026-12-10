import type { Page } from '@playwright/test';
import { expect, lane, search, submit, test, tile } from './support.ts';

const rows = (page: Page) => page.locator('tbody tr a strong');
const pages = (page: Page) => page.getByRole('navigation', { name: 'Pages' });

/** `count` runs that stay pending, submitted one after another: `<prefix>001` is the oldest. */
async function many(request: Parameters<typeof submit>[0], prefix: string, count: number) {
	for (let n = 1; n <= count; n++) {
		await submit(request, 'ghost', `${prefix}${String(n).padStart(3, '0')}`, n);
	}
}

test('the board shows the newest of a lane and the table pages through the rest', async ({
	page,
	request,
	prefix
}) => {
	await many(request, prefix, 60);
	await page.goto('/');
	await search(page, prefix);

	await expect(tile(page, 'Pending')).toContainText('60');
	const pending = lane(page, 'Pending');
	await expect(pending.getByRole('link')).toHaveCount(15);
	await expect(pending.getByRole('link').first()).toContainText(`${prefix}060`);

	await pending.getByRole('button', { name: '45 more' }).click();
	await expect(rows(page)).toHaveCount(50);
	await expect(rows(page).first()).toHaveText(`${prefix}060`);
	await expect(pages(page)).toContainText('Page 1 of 2 · 60 runs');
	await expect(page.getByRole('button', { name: '← Newer' })).toBeDisabled();

	await page.getByRole('button', { name: 'Older →' }).click();
	await expect(rows(page)).toHaveCount(10);
	await expect(rows(page).first()).toHaveText(`${prefix}010`);
	await expect(page.getByRole('button', { name: 'Older →' })).toBeDisabled();

	// A new run does not shift the page being read.
	await submit(request, 'ghost', `${prefix}new`, null);
	await expect(pages(page)).toContainText('61 runs');
	await expect(rows(page).first()).toHaveText(`${prefix}010`);

	await page.getByRole('button', { name: '← Newer' }).click();
	await expect(rows(page).first()).toHaveText(`${prefix}new`);
});

test('changing a filter goes back to the first page', async ({ page, request, prefix }) => {
	await many(request, prefix, 55);
	await page.goto('/');
	await search(page, prefix);
	await page.getByRole('button', { name: 'Table' }).click();
	await page.getByRole('button', { name: 'Older →' }).click();
	await expect(pages(page)).toContainText('Page 2 of 2');

	await search(page, `${prefix}00`);
	await expect(pages(page)).toContainText('Page 1 of 1 · 9 runs');
	await expect(rows(page)).toHaveCount(9);

	await search(page, `${prefix}nothing`);
	await expect(page.getByText('No runs match.')).toBeVisible();
});
