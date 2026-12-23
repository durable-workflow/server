import { authFile, expect, tableRegion, test } from './fixtures';

// Parity rows 1 to 10: the dashboard, the Server probes and health checks,
// the worker roster and the task queues, with workers from both SDKs.
test.describe('dashboard, workers and queues', () => {
  test.use({ storageState: authFile('operator') });

  test('the dashboard summarises runs from both SDKs', async ({ page }) => {
    await page.goto('dashboard');
    await expect(page.getByRole('heading', { level: 1, name: 'Dashboard' })).toBeVisible();
    await expect(page.getByText('Namespace default')).toBeVisible();
    await expect(page.getByRole('region', { name: 'Summary' }).locator('.tile').first()).toBeVisible();
    const health = tableRegion(page, 'Runs by workflow type');
    for (const type of ['e2e.greeting', 'e2e.payment', 'e2e.go-order']) {
      await expect(health.getByRole('link', { name: type, exact: true })).toBeVisible();
    }
    await expect(page.getByRole('img', { name: /Completed and failed runs per hour/ })).toBeVisible();

    // A workflow type opens the run list filtered to it.
    await health.getByRole('link', { name: 'e2e.payment', exact: true }).click();
    await expect(page).toHaveURL(/\/workflows\?workflow_type=e2e\.payment$/);
    const runs = page.getByRole('table', { name: /All runs/ });
    for (const id of ['py-payment-declined', 'py-payment-redrive']) {
      await expect(runs.getByRole('link', { name: id }).first()).toBeVisible();
    }
    await expect(runs.locator('tbody tr').filter({ hasNotText: 'e2e.payment' })).toHaveCount(0);
  });

  test('workers and queues show the Python and Go workers', async ({ page }) => {
    await page.goto('workers');
    await expect(page.getByRole('heading', { level: 1, name: 'Workers and queues' })).toBeVisible();
    await expect(page.getByRole('heading', { name: 'Health checks' })).toBeVisible();

    const workers = tableRegion(page, 'Workers');
    for (const [worker, queue] of [
      ['waterline-e2e-python-worker', 'waterline-e2e-python'],
      ['waterline-e2e-go-worker', 'waterline-e2e-go'],
    ]) {
      const row = workers.getByRole('row', { name: new RegExp(worker) });
      await expect(row).toContainText(queue);
      await expect(row).toContainText(/active/i);
    }
    await expect(workers.getByRole('row', { name: /waterline-e2e-python-worker/ })).toContainText(/python/i);
    await expect(workers.getByRole('row', { name: /waterline-e2e-go-worker/ })).toContainText(/go/i);

    // The worker filter narrows the roster to one queue.
    await page.getByLabel('Task queue', { exact: true }).fill('waterline-e2e-go');
    await page.getByRole('button', { name: 'Filter' }).click();
    await expect(workers.getByRole('row', { name: /waterline-e2e-python-worker/ })).toHaveCount(0);
    await expect(workers.getByRole('row', { name: /waterline-e2e-go-worker/ })).toBeVisible();

    for (const queue of ['waterline-e2e-python', 'waterline-e2e-go']) {
      await expect(page.getByRole('region', { name: `Task queue ${queue}` })).toBeVisible();
    }
  });

  test('an operator pauses and resumes activity dispatch on a queue', async ({ page }) => {
    await page.goto('workers');
    const queue = page.getByRole('region', { name: 'Task queue waterline-e2e-go' });
    await queue.getByRole('button', { name: 'Pause activity dispatch on waterline-e2e-go' }).click();
    const dialog = page.getByRole('dialog', { name: 'Pause activity dispatch?' });
    await dialog.getByLabel(/Reason/).fill('end-to-end pause');
    await dialog.getByRole('button', { name: 'Pause dispatch' }).click();
    await expect(dialog).toBeHidden();
    await expect(queue).toContainText('Reason: end-to-end pause');

    await queue.getByRole('button', { name: 'Resume activity dispatch on waterline-e2e-go' }).click();
    await page.getByRole('dialog', { name: 'Resume activity dispatch?' }).getByRole('button', { name: 'Resume dispatch' }).click();
    await expect(queue.getByRole('button', { name: 'Pause activity dispatch on waterline-e2e-go' })).toBeVisible();
  });
});
