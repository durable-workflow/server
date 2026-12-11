import { authFile, expect, tableRegion, test } from './fixtures';

// Parity rows 53 to 56: the schedule list with filters, schedule detail and
// audit history, pause and resume, and trigger.
test.describe('schedules', () => {
  test.use({ storageState: authFile('operator') });

  test('the list shows both schedules and filters by status', async ({ page }) => {
    await page.goto('schedules');
    await expect(page.getByRole('heading', { level: 1, name: 'Schedules' })).toBeVisible();
    await expect(page.getByRole('link', { name: 'e2e-nightly-report' })).toBeVisible();
    await expect(page.getByRole('link', { name: 'e2e-weekly-cleanup' })).toBeVisible();

    await page.getByLabel('Status').selectOption('paused');
    await page.getByRole('form', { name: 'Schedule filters' }).getByRole('button', { name: /Apply|Filter/ }).click();
    await expect(page.getByRole('link', { name: 'e2e-weekly-cleanup' })).toBeVisible();
    await expect(page.getByRole('link', { name: 'e2e-nightly-report' })).toHaveCount(0);
  });

  test('pause, resume and trigger a schedule', async ({ page }) => {
    await page.goto('schedules/e2e-nightly-report');
    await expect(page.getByRole('heading', { level: 1, name: 'e2e-nightly-report' })).toBeVisible();
    await expect(page.getByRole('region', { name: 'Action' })).toContainText('e2e.greeting');
    const audit = tableRegion(page, 'Schedule audit history');
    await expect(audit).toBeVisible();
    const before = await audit.locator('tbody tr').count();

    await page.getByRole('button', { name: 'Pause', exact: true }).click();
    let dialog = page.getByRole('dialog', { name: 'Pause schedule?' });
    await dialog.getByLabel(/Note/).fill('paused by the end-to-end tests');
    await dialog.getByRole('button', { name: 'Pause schedule' }).click();
    await expect(dialog).toBeHidden();
    await expect(page.getByRole('button', { name: 'Resume', exact: true })).toBeVisible();
    await expect(page.getByRole('region', { name: 'Summary' })).toContainText(/Paused/i);

    await page.getByRole('button', { name: 'Resume', exact: true }).click();
    dialog = page.getByRole('dialog', { name: 'Resume schedule?' });
    await dialog.getByRole('button', { name: 'Resume schedule' }).click();
    await expect(dialog).toBeHidden();
    await expect(page.getByRole('button', { name: 'Pause', exact: true })).toBeVisible();

    await page.getByRole('button', { name: 'Trigger now' }).click();
    dialog = page.getByRole('dialog', { name: 'Trigger schedule now?' });
    await dialog.getByLabel('Overlap policy').selectOption('allow_all');
    await dialog.getByRole('button', { name: 'Trigger now' }).click();
    await expect(dialog).toBeHidden();

    // The audit history records the three commands.
    await expect.poll(async () => audit.locator('tbody tr').count()).toBeGreaterThanOrEqual(before + 3);
    await expect(audit).toContainText(/pause/i);
    await expect(audit).toContainText(/resume/i);
    await expect(audit).toContainText(/trigger/i);

    // The triggered run appears in the run list for the schedule's workflow.
    await page.goto('workflows?workflow_type=e2e.greeting');
    await expect.poll(async () => {
      await page.getByRole('button', { name: 'Refresh', exact: true }).click();
      return page.getByText(/^(\d+) runs match\.$/).textContent();
    }, { timeout: 30_000 }).toMatch(/^(5[6-9]|[6-9]\d) runs match\.$/);
  });

  test('resume a paused schedule', async ({ page }) => {
    await page.goto('schedules/e2e-weekly-cleanup');
    await page.getByRole('button', { name: 'Resume', exact: true }).click();
    const dialog = page.getByRole('dialog', { name: 'Resume schedule?' });
    await dialog.getByRole('button', { name: 'Resume schedule' }).click();
    await expect(dialog).toBeHidden();
    await expect(page.getByRole('button', { name: 'Pause', exact: true })).toBeVisible();
  });
});
