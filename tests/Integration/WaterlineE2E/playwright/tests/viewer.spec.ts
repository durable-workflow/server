import { API, authFile, expect, openRun, pageFetch, sessionDocument, test } from './fixtures';

// Parity row 64 and gap G7: a viewer reads everything an operator reads and
// may query, but sees no mutation controls, and the Server refuses its
// mutations even when the request is made by hand.
test.describe('viewer role', () => {
  test.use({ storageState: authFile('viewer') });

  test('a viewer sees no mutation controls', async ({ page }) => {
    await openRun(page, 'py-approval-viewer');
    const commands = page.getByRole('group', { name: 'Run commands' });
    await expect(commands.getByRole('button', { name: 'Query', exact: true })).toBeVisible();
    await expect(commands.getByRole('link', { name: 'Export history' })).toBeVisible();
    for (const name of ['Signal', 'Update', 'Repair', 'Cancel', 'Terminate', 'Archive', 'Redrive']) {
      await expect(commands.getByRole('button', { name, exact: true })).toHaveCount(0);
    }
    await expect(page.getByText('This session can read runs but not change them.')).toBeVisible();

    await openRun(page, 'py-payment-declined');
    await expect(page.getByRole('button', { name: 'Redrive', exact: true })).toHaveCount(0);

    await page.goto('schedules/e2e-nightly-report');
    await expect(page.getByRole('heading', { level: 1, name: 'e2e-nightly-report' })).toBeVisible();
    await expect(page.getByRole('region', { name: 'Summary' })).toBeVisible();
    for (const name of ['Pause', 'Resume', 'Trigger now', 'Backfill', 'Delete']) {
      await expect(page.getByRole('button', { name, exact: true })).toHaveCount(0);
    }

    await page.goto('workers');
    await expect(page.getByRole('region', { name: 'Task queue waterline-e2e-go' })).toBeVisible();
    await expect(page.getByRole('button', { name: /activity dispatch/ })).toHaveCount(0);
  });

  test('the Server refuses a viewer mutation sent by hand', async ({ page, guard }) => {
    guard.allow(403, /\/api\//);
    await openRun(page, 'py-approval-viewer');
    const { csrf_token: csrf, principal } = await sessionDocument(page);
    expect(principal.roles).toEqual(['viewer']);

    const attempts: Array<[string, unknown]> = [
      [`${API}/workflows/py-approval-viewer/signal/approve`, { input: ['viewer'] }],
      [`${API}/workflows/py-approval-viewer/cancel`, {}],
      [`${API}/workflows/py-approval-viewer/terminate`, {}],
      [`${API}/workflows/py-approval-viewer/repair`, {}],
      [`${API}/workflows/go-order-timer/update/add_item`, { input: [{ Item: 'viewer' }], wait_for: 'accepted' }],
      [`${API}/schedules/e2e-nightly-report/pause`, {}],
      [`${API}/schedules/e2e-nightly-report/trigger`, {}],
    ];
    for (const [path, body] of attempts) {
      const response = await pageFetch(page, 'POST', path, { csrf, body });
      expect(response.status, path).toBe(403);
      expect(response.body.reason, path).toBe('forbidden');
    }

    // A query is a read, which the viewer role allows.
    const query = await pageFetch(page, 'POST', `${API}/workflows/py-approval-viewer/query/status`, { csrf, body: { input: [] } });
    expect(query.status).toBe(200);
    const describe = await pageFetch(page, 'GET', `${API}/workflows/py-approval-viewer`);
    expect(describe.body.status).toBe('waiting');
  });
});
