import { authFile, expect, test } from './fixtures';

// Parity rows 11 to 21: status lists, field filters, search, the visibility
// query, saved views and cursor pagination.
test.describe('run lists', () => {
  test.use({ storageState: authFile('viewer') });

  const runsTable = (page: import('@playwright/test').Page) => page.getByRole('table', { name: /runs, page \d+$/ });

  test('the full list pages forward and back with cursors', async ({ page }) => {
    await page.goto('workflows');
    const table = runsTable(page);
    await expect(table).toHaveAccessibleName('All runs, page 1');
    await expect(table.locator('tbody tr')).toHaveCount(50);
    await expect(page.getByText(/\d+ runs match\./)).toBeVisible();
    const pager = page.getByRole('navigation', { name: 'Run list pages' });
    await expect(pager.getByRole('button', { name: 'Previous' })).toBeDisabled();
    const firstPage = await table.locator('tbody tr th a').allTextContents();

    await pager.getByRole('button', { name: 'Next' }).click();
    await expect(table).toHaveAccessibleName('All runs, page 2');
    await expect(pager).toContainText('Page 2');
    await expect(table.locator('tbody tr').first()).toBeVisible();
    const secondPage = await table.locator('tbody tr th a').allTextContents();
    expect(secondPage.filter((id) => firstPage.includes(id))).toEqual([]);
    expect(firstPage.length + secondPage.length).toBeGreaterThanOrEqual(72);

    await pager.getByRole('button', { name: 'Previous' }).click();
    await expect(table).toHaveAccessibleName('All runs, page 1');
    await expect(pager.getByRole('button', { name: 'Previous' })).toBeDisabled();
  });

  test('status lists show only their status', async ({ page }) => {
    await page.goto('workflows');
    await page.getByRole('navigation', { name: 'Waterline' }).getByRole('link', { name: 'Failed' }).click();
    await expect(page).toHaveURL(/\/failed$/);
    await expect(page.getByRole('heading', { level: 1, name: 'Failed runs' })).toBeVisible();
    const table = runsTable(page);
    await expect(table.getByRole('link', { name: 'py-payment-declined' })).toBeVisible();
    await expect(table.locator('tbody tr').filter({ hasNotText: 'Failed' })).toHaveCount(0);

    await page.getByRole('navigation', { name: 'Waterline' }).getByRole('link', { name: 'Running' }).click();
    await expect(page.getByRole('heading', { level: 1, name: 'Running runs' })).toBeVisible();
    await expect(runsTable(page).getByRole('link', { name: 'go-order-timer' })).toBeVisible();
    await expect(runsTable(page).getByRole('link', { name: 'py-greeting-001' })).toHaveCount(0);
  });

  test('field filters, search and a visibility query narrow the list', async ({ page }) => {
    await page.goto('workflows');
    const table = runsTable(page);
    await expect(table.locator('tbody tr').first()).toBeVisible();

    // Workflow type and task queue fields.
    await page.getByText('Filters and views').click();
    await page.getByRole('textbox', { name: 'Workflow type' }).fill('e2e.go-order');
    await page.getByRole('textbox', { name: 'Task queue' }).fill('waterline-e2e-go');
    await page.getByRole('button', { name: 'Apply filters' }).click();
    await expect(page).toHaveURL(/workflow_type=e2e\.go-order/);
    await expect(page.getByText('2 active')).toBeVisible();
    await expect(table.locator('tbody tr')).toHaveCount(7);
    await expect(page.getByText('7 runs match.')).toBeVisible();
    await expect(table.locator('tbody tr').filter({ hasNotText: 'e2e.go-order' })).toHaveCount(0);

    // A plain search term matches workflow IDs.
    await page.getByRole('button', { name: 'Clear' }).click();
    await page.getByRole('searchbox', { name: 'Search' }).fill('py-long-history');
    await page.getByRole('button', { name: 'Apply filters' }).click();
    await expect(table.locator('tbody tr')).toHaveCount(1);
    await expect(table.getByRole('link', { name: 'py-long-history' })).toBeVisible();

    // A structured query in the Server's visibility language.
    await page.getByRole('searchbox', { name: 'Search' }).fill("WorkflowType = 'e2e.long-history' AND Status = 'completed'");
    await page.getByRole('button', { name: 'Apply filters' }).click();
    await expect(table.locator('tbody tr')).toHaveCount(1);
    await expect(table.getByRole('link', { name: 'py-long-history' })).toBeVisible();

    // The workflow ID field, then a filter that matches nothing.
    await page.getByRole('button', { name: 'Clear' }).click();
    await page.getByRole('textbox', { name: 'Workflow ID' }).fill('go-order-timer');
    await page.getByRole('button', { name: 'Apply filters' }).click();
    await expect(table.locator('tbody tr')).toHaveCount(1);
    await page.getByRole('textbox', { name: 'Workflow ID' }).fill('no-such-workflow');
    await page.getByRole('button', { name: 'Apply filters' }).click();
    await expect(page.getByText('No runs match these filters.')).toBeVisible();
  });

  test('a saved view keeps the filters in this browser', async ({ page }) => {
    await page.goto('workflows?workflow_type=e2e.payment');
    await expect(runsTable(page).locator('tbody tr').first()).toBeVisible();
    await page.getByText('Filters and views').click();
    await page.getByRole('button', { name: 'Save current filters' }).click();
    const dialog = page.getByRole('dialog', { name: 'Save view' });
    await expect(dialog.getByLabel('Name')).toBeFocused();
    await dialog.getByLabel('Name').fill('Payments');
    await dialog.getByRole('button', { name: 'Save view' }).click();
    await expect(dialog).toBeHidden();

    await page.goto('workflows');
    await page.getByText('Filters and views').click();
    await page.getByLabel('View', { exact: true }).selectOption({ label: 'Payments' });
    await page.getByRole('button', { name: 'Open', exact: true }).click();
    await expect(page).toHaveURL(/workflow_type=e2e\.payment/);
    await expect(runsTable(page).locator('tbody tr').filter({ hasNotText: 'e2e.payment' })).toHaveCount(0);
  });
});
