import { readFile } from 'node:fs/promises';
import { authFile, envelopeResult, expect, openRun, tableRegion, test } from './fixtures';

// Parity rows 22 to 45: the run summary, history and timeline with paging,
// activities with their attempts and retry policy, failures, queries and the
// history export.
test.describe('run detail', () => {
  test.use({ storageState: authFile('viewer') });

  test('history pages forward and the timeline charts the loaded events', async ({ page }) => {
    await openRun(page, 'py-long-history');
    await expect(page.getByRole('heading', { level: 1, name: 'e2e.long-history' })).toBeVisible();
    await expect(page.getByText(/Completed/).first()).toBeVisible();

    await page.getByRole('tab', { name: /History/ }).click();
    const history = page.getByRole('list', { name: 'History events' });
    await expect(page.getByText('100 events loaded')).toBeVisible();
    await expect(history.getByRole('listitem')).toHaveCount(100);
    await expect(history).toContainText('WorkflowStarted');

    await page.getByRole('button', { name: 'Load more events' }).click();
    await expect(page.getByText(/^(1\d\d) events loaded$/)).toBeVisible();
    const total = await history.getByRole('listitem').count();
    expect(total).toBeGreaterThan(100);
    // Loading more kept the first page and added the rest, ending the run.
    await expect(history.getByRole('listitem').first()).toContainText('#1');
    await expect(history.getByRole('listitem').last()).toContainText('WorkflowCompleted');
    await expect(page.getByRole('button', { name: 'Load more events' })).toHaveCount(0);

    // The timeline charts the forty activities from what is loaded.
    await page.getByRole('tab', { name: 'Timeline' }).click();
    const chart = page.getByRole('group', { name: 'Activities and timers' });
    await expect(chart).toBeVisible();
    await expect(chart.getByRole('img')).toHaveCount(40);
  });

  test('a fresh run page tells the timeline it has only the first history page', async ({ page }) => {
    await openRun(page, 'py-long-history');
    await page.getByRole('tab', { name: 'Timeline' }).click();
    await expect(page.getByText('The timeline uses the 100 history events loaded so far. Load more history to extend it.')).toBeVisible();
    await expect(page.getByRole('group', { name: 'Activities and timers' })).toBeVisible();
  });

  test('a failed run shows its failure, activity attempts and retry policy', async ({ page }) => {
    await openRun(page, 'py-payment-declined');
    await expect(page.getByRole('heading', { level: 1, name: 'e2e.payment' })).toBeVisible();
    const failures = page.getByRole('region', { name: 'Failures' });
    await expect(failures).toContainText('card declined for order-py-payment-declined');
    await expect(failures).toContainText('PaymentDeclined');

    await page.getByRole('tab', { name: /Activities/ }).click();
    const activities = tableRegion(page, 'Activities');
    const row = activities.getByRole('row', { name: /e2e\.charge-card/ });
    await expect(row).toContainText('Failed');
    await expect(row).toContainText('3 (3 failed)');
    await row.getByText('Attempts and retry policy').click();
    await expect(row.getByRole('heading', { name: 'Retry policy' })).toBeVisible();
    await expect(row.getByRole('heading', { name: 'Attempts' })).toBeVisible();
    for (const attempt of [1, 2, 3]) {
      await expect(row.getByText(new RegExp(`Attempt ${attempt}: Failed`))).toBeVisible();
    }
  });

  test('a Python run answers a query', async ({ page }) => {
    await openRun(page, 'py-approval-viewer');
    await expect(page.getByRole('region', { name: 'Declared signals, queries and updates' })).toContainText('status');
    await page.getByRole('button', { name: 'Query', exact: true }).click();
    const dialog = page.getByRole('dialog', { name: 'Query run' });
    await expect(dialog.getByLabel('Query name')).toHaveValue('status');
    await dialog.getByRole('button', { name: 'Run query' }).click();
    const result = dialog.getByRole('status');
    await expect(result).toContainText('Result of status');
    await expect(result).toContainText('approved');
    await expect(result).toContainText('false');
    await dialog.getByRole('button', { name: 'Close', exact: true }).click();
    await expect(dialog).toBeHidden();
  });

  test('a Go run waiting on a timer answers a query', async ({ page }) => {
    await openRun(page, 'go-order-timer');
    await expect(page.getByRole('heading', { level: 1, name: 'e2e.go-order' })).toBeVisible();
    await expect(page.getByRole('region', { name: 'Summary' })).toContainText('Timer');
    await page.getByRole('tab', { name: 'Timers' }).click();
    await expect(tableRegion(page, 'Timers')).toContainText('3600 s');

    await page.getByRole('button', { name: 'Query', exact: true }).click();
    const dialog = page.getByRole('dialog', { name: 'Query run' });
    await dialog.getByLabel('Query name').fill('items');
    // items takes dw.Unit, so the dialog sends its empty argument list.
    await expect(dialog.getByLabel('Arguments (JSON array)')).toHaveValue('[]');
    const answer = page.waitForResponse((response) => response.url().endsWith('/query/items'));
    await dialog.getByRole('button', { name: 'Run query' }).click();
    const response = await answer;
    expect(response.status()).toBe(200);
    // The Go worker answers with only the Avro envelope; the Server projects
    // it to JSON, so the dialog shows the decoded value (#1701).
    expect(await envelopeResult(response)).toBe('no items');
    const result = dialog.getByRole('status');
    await expect(result).toContainText('Result of items');
    await expect(result).toContainText('"no items"');
  });

  test('the history export downloads the run as JSON', async ({ page }) => {
    await openRun(page, 'go-order-completed-1');
    const download = page.waitForEvent('download');
    await page.getByRole('link', { name: 'Export history' }).click();
    const file = await download;
    expect(file.suggestedFilename()).toMatch(/^go-order-completed-1-.+-history\.json$/);
    const bundle = JSON.parse(await readFile((await file.path())!, 'utf8'));
    expect(JSON.stringify(bundle)).toContain('go-order-completed-1');
    expect(bundle.workflow?.workflow_type ?? JSON.stringify(bundle)).toContain('e2e.go-order');
  });
});
