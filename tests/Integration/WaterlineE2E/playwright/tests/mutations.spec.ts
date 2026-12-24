import { type Page } from '@playwright/test';
import { announcements, authFile, envelopeResult, expect, openRun, tableRegion, test } from './fixtures';

// Parity rows 46 to 51: an operator signals, updates, repairs, cancels,
// terminates and retries (redrives) runs from the run page. Each test acts on
// its own run, so the tests stay independent.
test.describe('operator commands', () => {
  test.use({ storageState: authFile('operator') });

  const status = (page: Page) => page.locator('.page__header .badge').first();

  /** Refresh the run page until its status badge matches. */
  async function refreshUntil(page: Page, expected: RegExp): Promise<void> {
    await expect.poll(async () => {
      await page.getByRole('button', { name: 'Refresh', exact: true }).click();
      await page.waitForTimeout(500);
      return status(page).textContent();
    }, { timeout: 30_000 }).toMatch(expected);
  }

  async function confirm(page: Page, button: string, title: string, confirmLabel: string, reason?: string): Promise<void> {
    await page.getByRole('group', { name: 'Run commands' }).getByRole('button', { name: button, exact: true }).click();
    const dialog = page.getByRole('dialog', { name: title });
    await expect(dialog).toBeVisible();
    if (reason !== undefined) await dialog.getByLabel(/Reason/).fill(reason);
    await dialog.getByRole('button', { name: confirmLabel }).click();
    await expect(dialog).toBeHidden();
  }

  test('signal a waiting Python run, which then completes', async ({ page }) => {
    await openRun(page, 'py-approval-signal');
    await expect(page.getByRole('list', { name: 'Steps of this run' })).toContainText('Waiting');
    await page.getByRole('group', { name: 'Run commands' }).getByRole('button', { name: 'Signal', exact: true }).click();
    const dialog = page.getByRole('dialog', { name: 'Signal run' });
    await expect(dialog.getByLabel('Signal name')).toHaveValue('approve');
    await dialog.getByLabel('Arguments (JSON array)').fill('["end-to-end operator"]');
    await dialog.getByRole('button', { name: 'Send signal' }).click();
    await expect(dialog).toBeHidden();
    await expect(announcements(page)).toContainText('Signal approve recorded.');
    await refreshUntil(page, /Completed/);

    await page.getByRole('tab', { name: 'Signals and updates' }).click();
    await expect(tableRegion(page, 'Received signals')).toContainText('approve');
    await page.getByRole('tab', { name: /Commands/ }).click();
    // The command log records who sent the signal and through which route.
    await expect(page.locator('#run-panel-commands')).toContainText(/Signal received\s*Operator[^]*\/signal\/approve/);
    await expect(page.getByRole('region', { name: 'Result' })).toContainText('end-to-end operator');
  });

  test('update a Go run, then read the change with a query', async ({ page }) => {
    await openRun(page, 'go-order-update');
    await expect(page.getByRole('region', { name: 'Declared signals, queries and updates' })).toContainText('add_item');
    await page.getByRole('group', { name: 'Run commands' }).getByRole('button', { name: 'Update', exact: true }).click();
    const dialog = page.getByRole('dialog', { name: 'Update run' });
    await expect(dialog.getByLabel('Update name')).toHaveValue('add_item');
    await dialog.getByLabel('Arguments (JSON array)').fill('[{"Item": "widget"}]');
    await dialog.getByLabel('Wait timeout in seconds').fill('20');
    const updated = page.waitForResponse((response) => response.url().endsWith('/update/add_item'));
    await dialog.getByRole('button', { name: 'Send update' }).click();
    // add_item returns the item count, projected from the Go worker's envelope.
    const count = await envelopeResult(await updated);
    expect(typeof count, JSON.stringify(count)).toBe('number');
    expect(count).toBeGreaterThanOrEqual(1);
    await expect(dialog).toBeHidden({ timeout: 30_000 });
    await expect(announcements(page)).toContainText('Update add_item completed.');

    await page.getByRole('tab', { name: 'Signals and updates' }).click();
    const updates = tableRegion(page, 'Updates');
    await expect(updates).toContainText('add_item');
    await updates.getByRole('button', { name: 'Details for update add_item' }).click();
    const detail = page.getByRole('dialog', { name: /^Update / });
    await expect(detail).toContainText('completed');
    await detail.getByRole('button', { name: 'Close', exact: true }).click();

    await page.getByRole('group', { name: 'Run commands' }).getByRole('button', { name: 'Query', exact: true }).click();
    const query = page.getByRole('dialog', { name: 'Query run' });
    await query.getByLabel('Query name').fill('items');
    // items takes dw.Unit, so the dialog sends its empty argument list.
    await expect(query.getByLabel('Arguments (JSON array)')).toHaveValue('[]');
    const answer = page.waitForResponse((response) => response.url().endsWith('/query/items'));
    await query.getByRole('button', { name: 'Run query' }).click();
    const response = await answer;
    expect(response.status()).toBe(200);
    const items = await envelopeResult(response);
    expect(typeof items, JSON.stringify(items)).toBe('string');
    expect(items).toContain('widget');
    await expect(query.getByRole('status')).toContainText('Result of items');
    await expect(query.getByRole('status')).toContainText('widget');
  });

  test('repair an open run', async ({ page }) => {
    await openRun(page, 'py-approval-repair');
    await confirm(page, 'Repair', 'Repair run?', 'Repair run');
    await expect(announcements(page)).toContainText(/Repair (recorded|recreated)/);
    await expect(status(page)).toHaveText(/Waiting|Running/);
  });

  test('cancel a run with a reason', async ({ page }) => {
    await openRun(page, 'py-approval-cancel');
    await confirm(page, 'Cancel', 'Cancel run?', 'Cancel run', 'cancelled by the end-to-end tests');
    await expect(announcements(page)).toContainText('Cancellation requested.');
    await refreshUntil(page, /Cancelled/);
    await expect(page.getByRole('group', { name: 'Run commands' }).getByRole('button', { name: 'Cancel', exact: true })).toHaveCount(0);
  });

  test('a cancelled run whose cleanup fails says so and shows the error', async ({ page }) => {
    await openRun(page, 'py-booking-refund');
    await confirm(page, 'Cancel', 'Cancel run?', 'Cancel run', 'the guest changed plans');
    await expect(announcements(page)).toContainText('Cancellation requested.');
    await refreshUntil(page, /Cancelled/);
    await expect(page.locator('.page__header')).toContainText('Cleanup failed');
    await expect(page.getByText('Reason: the guest changed plans')).toBeVisible();
    // The saga's error names the refund and says why it failed.
    const failure = page.getByRole('status').filter({ hasText: 'The cleanup failed' });
    await expect(failure).toContainText('e2e.refund');
    await expect(failure).toContainText('no refund for py-booking-refund');
    const refund = page.getByRole('list', { name: 'Steps of this run' }).getByRole('listitem').filter({ hasText: 'e2e.refund' });
    await expect(refund).toContainText('Failed');
  });

  test('terminate a run with a reason', async ({ page }) => {
    await openRun(page, 'py-approval-terminate');
    await confirm(page, 'Terminate', 'Terminate run?', 'Terminate run', 'terminated by the end-to-end tests');
    await expect(announcements(page)).toContainText('Terminate recorded.');
    await expect(status(page)).toHaveText(/Terminated/);
  });

  test('retry a failed run by redriving it', async ({ page }) => {
    await openRun(page, 'py-payment-redrive');
    const failedRun = (await page.locator('dt', { hasText: /^Run ID$/ }).locator('xpath=following-sibling::dd[1]').textContent())!.trim();
    await confirm(page, 'Redrive', 'Redrive run?', 'Redrive run');
    await expect(announcements(page)).toContainText('Redrive started a new run');
    // The page moves to the new run, which the run navigation lists second.
    await expect(page).not.toHaveURL(new RegExp(`/runs/${failedRun}$`));
    await expect(page).toHaveURL(/\/flows\/instances\/py-payment-redrive\/runs\/[0-9A-Z]+$/);
    const runs = page.getByRole('list', { name: 'Runs of this workflow' });
    await expect(runs.getByRole('listitem')).toHaveCount(2);
    await expect(runs.getByRole('link', { name: 'Run 2' })).toHaveAttribute('aria-current', 'page');
    // The redriven run reruns the failed step, which fails again.
    await refreshUntil(page, /Failed/);
  });
});
