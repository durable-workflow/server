import { API, BASE_PATH, TOKENS, authFile, expect, openRun, pageFetch, sessionDocument, signIn, test } from './fixtures';

const CSP = "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' data:; connect-src 'self'; font-src 'self'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'";

test.describe('browser storage and cookies', () => {
  test('no token or session secret is kept in browser storage', async ({ page, guard }) => {
    guard.allow(401, /\/session$/);
    await signIn(page, TOKENS.operator);
    // Visit pages that keep preferences and saved views, then look.
    await page.goto('workflows');
    await expect(page.getByRole('heading', { level: 1, name: 'All runs' })).toBeVisible();
    await openRun(page, 'py-long-history');
    await page.getByRole('tab', { name: /History/ }).click();
    await expect(page.getByText(/events loaded/)).toBeVisible();

    const cookie = (await page.context().cookies()).find((item) => item.name === '__Secure-dw_waterline_session')!;
    const { csrf_token: csrf } = await sessionDocument(page);
    const stored = await page.evaluate(async () => {
      const dump = (storage: Storage) =>
        Array.from({ length: storage.length }, (_, index) => storage.key(index)!).map((key) => `${key}=${storage.getItem(key)}`);
      const databases = typeof indexedDB.databases === 'function' ? await indexedDB.databases() : [];
      return {
        local: dump(localStorage),
        session: dump(sessionStorage),
        indexedDb: databases.map((database) => database.name ?? ''),
        documentCookie: document.cookie,
        caches: 'caches' in window ? await caches.keys() : [],
      };
    });

    const everything = [...stored.local, ...stored.session].join('\n');
    for (const secret of [...Object.values(TOKENS), cookie.value, csrf]) {
      expect(everything).not.toContain(secret);
    }
    expect(stored.indexedDb).toEqual([]);
    expect(stored.caches).toEqual([]);
    expect(stored.session).toEqual([]);
    // The session cookie is HttpOnly, so scripts never see it.
    expect(stored.documentCookie).not.toContain('dw_waterline_session');
    expect(cookie).toMatchObject({ httpOnly: true, secure: true, sameSite: 'Strict', path: BASE_PATH });

    await page.getByRole('button', { name: 'Sign out' }).click();
    await expect(page.getByRole('heading', { name: 'Sign in to Waterline' })).toBeVisible();
  });
});

test.describe('headers and refusals', () => {
  test.use({ storageState: authFile('operator') });

  test('every answer under the base path carries the strict CSP', async ({ page, request }) => {
    const pageResponse = await page.goto('workflows');
    expect(pageResponse!.headers()['content-security-policy']).toBe(CSP);
    expect(pageResponse!.headers()['x-content-type-options']).toBe('nosniff');
    expect(pageResponse!.headers()['referrer-policy']).toBe('no-referrer');
    expect(pageResponse!.headers()['cross-origin-opener-policy']).toBe('same-origin');
    await expect(page.getByRole('heading', { level: 1, name: 'All runs' })).toBeVisible();

    // The assets the page loaded and an API answer carry it as well.
    const script = await page.locator('script[src]').first().getAttribute('src');
    for (const path of [script!, `${API}/workflows`, `${BASE_PATH}/session`]) {
      const response = await request.get(path, { headers: { 'X-Durable-Workflow-Control-Plane-Version': '2' } });
      expect(response.headers()['content-security-policy'], path).toBe(CSP);
    }
  });

  test('a request without the session cookie gets 401', async ({ playwright, baseURL }) => {
    // The test runner would otherwise hand the new context the signed-in state.
    const anonymous = await playwright.request.newContext({ baseURL, storageState: { cookies: [], origins: [] } });
    try {
      for (const path of [`${API}/workflows`, `${API}/workflows/py-approval-csrf`, `${BASE_PATH}/session`]) {
        const response = await anonymous.get(path, { headers: { 'X-Durable-Workflow-Control-Plane-Version': '2' } });
        expect(response.status(), path).toBe(401);
        expect((await response.json()).reason).toBe('session_required');
      }
      const mutation = await anonymous.post(`${API}/workflows/py-approval-csrf/cancel`, {
        headers: { 'X-Durable-Workflow-Control-Plane-Version': '2' },
        data: {},
      });
      expect(mutation.status()).toBe(401);
    } finally {
      await anonymous.dispose();
    }
  });

  test('a mutation without the CSRF header gets 403', async ({ page, guard }) => {
    guard.allow(403, /\/cancel$/);
    guard.allow(403, /\/signal\/approve$/);
    await openRun(page, 'py-approval-csrf');
    const { csrf_token: csrf } = await sessionDocument(page);

    const missing = await pageFetch(page, 'POST', `${API}/workflows/py-approval-csrf/cancel`, { body: {} });
    expect(missing.status).toBe(403);
    expect(missing.body.reason).toBe('csrf_token_mismatch');

    const wrong = await pageFetch(page, 'POST', `${API}/workflows/py-approval-csrf/signal/approve`, {
      csrf: `${csrf.slice(0, -2)}xx`,
      body: { input: ['nobody'] },
    });
    expect(wrong.status).toBe(403);
    expect(wrong.body.reason).toBe('csrf_token_mismatch');

    // Both refusals left the run untouched.
    const describe = await pageFetch(page, 'GET', `${API}/workflows/py-approval-csrf`);
    expect(describe.body.status).toBe('waiting');
  });

  test('the mount refuses a bearer token and the worker protocol', async ({ page, guard }) => {
    guard.allow(400, /\/api\/workflows$/);
    await page.goto('workflows');
    await expect(page.getByRole('heading', { level: 1, name: 'All runs' })).toBeVisible();
    const status = await page.evaluate(async (path) => {
      const response = await fetch(path, {
        headers: { Authorization: 'Bearer waterline-e2e-admin-token', 'X-Durable-Workflow-Control-Plane-Version': '2' },
      });
      return { status: response.status, reason: (await response.json()).reason };
    }, `${API}/workflows`);
    expect(status).toEqual({ status: 400, reason: 'authorization_header_not_accepted' });
  });
});
