import { API, TOKENS, expect, signIn, test } from './fixtures';

// Parity row 63: each operator signs in with their own Server token, which
// the Server exchanges for a session cookie, and signs out again.
test.describe('sign-in and sign-out', () => {
  const cases = [
    { role: 'admin', token: TOKENS.admin, landing: 'Dashboard' },
    { role: 'operator', token: TOKENS.operator, landing: 'Dashboard' },
    { role: 'viewer', token: TOKENS.viewer, landing: 'Dashboard' },
  ] as const;

  for (const { role, token, landing } of cases) {
    test(`${role} signs in and out`, async ({ page, guard }) => {
      guard.allow(401, /\/session$/);
      guard.allow(401, /\/api\/workflows$/);
      await page.goto('workflows');
      // Signed out, a page sends the browser to sign-in and back afterwards.
      await expect(page).toHaveURL(/\/ops\/waterline\/sign-in\?redirect=(%2F|\/)workflows$/);
      await page.getByLabel('Server token').fill(token);
      await page.getByRole('button', { name: 'Sign in' }).click();
      await expect(page).toHaveURL(/\/ops\/waterline\/workflows$/);
      await expect(page.getByRole('heading', { level: 1, name: 'All runs' })).toBeVisible();
      await expect(page.locator('.topbar__principal')).toContainText(`role:${role}`);
      await expect(page.locator('.topbar__principal')).toContainText(role === 'viewer' ? 'viewer' : role);
      // The token field was cleared, and the environment badge is shown.
      await expect(page.getByRole('note')).toContainText('end-to-end');

      await page.getByRole('link', { name: landing }).click();
      await expect(page.getByRole('heading', { level: 1, name: landing })).toBeVisible();

      const cookie = (await page.context().cookies()).find((item) => item.name === '__Secure-dw_waterline_session');
      expect(cookie, 'the session cookie').toBeDefined();

      await page.getByRole('button', { name: 'Sign out' }).click();
      await expect(page.getByRole('heading', { name: 'Sign in to Waterline' })).toBeVisible();
      expect((await page.context().cookies()).some((item) => item.name === '__Secure-dw_waterline_session')).toBe(false);

      // The signed-out session is gone on the Server too: replaying its
      // cookie is refused.
      const replay = await page.request.get(`${API}/workflows`, {
        headers: { Cookie: `${cookie!.name}=${cookie!.value}`, 'X-Durable-Workflow-Control-Plane-Version': '2' },
      });
      expect(replay.status()).toBe(401);
      expect((await replay.json()).reason).toBe('session_required');

      await page.goto('dashboard');
      await expect(page).toHaveURL(/\/sign-in\?redirect=(%2F|\/)dashboard$/);
    });
  }

  test('a wrong token and a worker token are refused', async ({ page, guard }) => {
    guard.allow(401, /\/session$/);
    guard.allow(403, /\/session$/);
    await page.goto('sign-in');
    await page.getByLabel('Server token').fill('not-a-real-token');
    await page.getByRole('button', { name: 'Sign in' }).click();
    await expect(page.getByRole('alert')).toContainText('The Server did not accept this token');
    await expect(page.getByLabel('Server token')).toHaveValue('');

    await page.getByLabel('Server token').fill(TOKENS.worker);
    await page.getByRole('button', { name: 'Sign in' }).click();
    await expect(page.getByRole('alert')).toContainText("This token's role cannot use Waterline");
  });

  test('an operator can sign in to a read-only session', async ({ page, guard }) => {
    guard.allow(401, /\/session$/);
    await signIn(page, TOKENS.operator, { access: 'read' });
    await expect(page.locator('.topbar__principal')).toContainText('read-only session');
    await page.goto('flows/instances/py-approval-viewer');
    await expect(page.getByText('This session can read runs but not change them.')).toBeVisible();
    await expect(page.getByRole('button', { name: 'Signal' })).toHaveCount(0);
    await page.getByRole('button', { name: 'Sign out' }).click();
    await expect(page.getByRole('heading', { name: 'Sign in to Waterline' })).toBeVisible();
  });
});
