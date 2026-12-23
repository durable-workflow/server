import { type Page, expect, test } from '@playwright/test';
import { BASE_PATH, TOKENS } from './fixtures';

// Server #2123: in every browser, a session lasts on http://localhost and
// over HTTPS, and a page on plain HTTP and another host says why it can't.
// waterline.test is this machine under another name (compose.yml).
const LOCAL = `http://localhost:8080${BASE_PATH}`;
const HTTPS = `https://waterline.test:8443${BASE_PATH}`;
const REMOTE = `http://waterline.test:8080${BASE_PATH}`;

test.use({ ignoreHTTPSErrors: true });

async function submit(page: Page, base: string): Promise<void> {
  await page.goto(`${base}/sign-in`);
  await page.getByLabel('Server token').fill(TOKENS.viewer);
  await page.getByRole('button', { name: 'Sign in' }).click();
}

const sessions = async (page: Page) =>
  (await page.context().cookies()).filter((cookie) => cookie.name.endsWith('dw_waterline_session'));

for (const [base, name, secure] of [
  [LOCAL, 'dw_waterline_session', false],
  // The proxy changes Host to localhost here.
  [HTTPS, '__Secure-dw_waterline_session', true],
] as const) {
  test(`the session at ${new URL(base).origin} lasts`, async ({ page }) => {
    await submit(page, base);
    await expect(page.getByRole('button', { name: 'Sign out' })).toBeVisible();
    // A new page load reads the session from the cookie alone.
    await page.goto(`${base}/workflows`);
    await expect(page.getByRole('heading', { level: 1, name: 'All runs' })).toBeVisible();
    expect(await sessions(page)).toMatchObject([{ name, secure }]);

    await page.getByRole('button', { name: 'Sign out' }).click();
    await expect(page.getByRole('heading', { name: 'Sign in to Waterline' })).toBeVisible();
    expect(await sessions(page)).toEqual([]);
  });
}

test('a page on plain HTTP and another host says that it needs HTTPS', async ({ page }) => {
  await submit(page, REMOTE);
  await expect(page.getByRole('alert')).toContainText('This page was opened over plain HTTP');
  expect(await sessions(page)).toEqual([]);
});
