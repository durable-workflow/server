import { type Page, type Response, test as base, expect } from '@playwright/test';

/** The Server tokens compose.yml configures for this disposable stack. */
export const TOKENS = {
  admin: 'waterline-e2e-admin-token',
  operator: 'waterline-e2e-operator-token',
  viewer: 'waterline-e2e-viewer-token',
  worker: 'waterline-e2e-worker-token',
} as const;
export type Role = 'admin' | 'operator' | 'viewer';

export const BASE_PATH = '/ops/waterline';
export const API = `${BASE_PATH}/api`;

/** Signed-in browser state per role, written by auth.setup.ts. It holds a
 * session cookie, so it stays out of the uploaded results. */
export const authFile = (role: Role) => `/tmp/waterline-e2e-auth-${role}.json`;

/**
 * Checks every test makes of the page, whatever it does:
 *
 * - every request stays on the UI's origin (no CDN, telemetry or other host);
 * - no Content-Security-Policy violation is reported, through the
 *   `securitypolicyviolation` event or the console;
 * - no console error or uncaught exception occurs;
 * - every answer from the Server is a success, unless the test declared the
 *   refusal it provokes with `guard.allow()`.
 */
export interface Guard {
  allow(status: number, path: RegExp): void;
}

declare global {
  interface Window {
    __waterlineCsp?: (violation: string) => void;
  }
}

export const test = base.extend<{ guard: Guard }>({
  guard: [
    async ({ page, baseURL }, use) => {
      const origin = new URL(baseURL!).origin;
      const offOrigin: string[] = [];
      const consoleErrors: string[] = [];
      const cspViolations: string[] = [];
      const failures: string[] = [];
      const allowed: Array<{ status: number; path: RegExp }> = [];

      await page.exposeBinding('__waterlineCsp', (_source, violation: string) => {
        cspViolations.push(violation);
      });
      await page.addInitScript(() => {
        document.addEventListener('securitypolicyviolation', (event) => {
          window.__waterlineCsp?.(`${event.violatedDirective} blocked ${event.blockedURI || 'inline'} in ${event.sourceFile}:${event.lineNumber}`);
        });
      });
      page.on('request', (request) => {
        const url = request.url();
        if (url.startsWith('data:') || url.startsWith('blob:')) return;
        if (new URL(url).origin !== origin) offOrigin.push(`${request.method()} ${url}`);
      });
      page.on('response', (response: Response) => {
        if (response.status() < 400) return;
        const url = new URL(response.url());
        if (allowed.some((rule) => rule.status === response.status() && rule.path.test(url.pathname))) return;
        failures.push(`${response.status()} ${response.request().method()} ${url.pathname}${url.search}`);
      });
      page.on('console', (message) => {
        if (message.type() !== 'error') return;
        const text = message.text();
        // Chrome logs each refused request as "Failed to load resource";
        // the response check above decides whether that refusal was expected.
        if (/^Failed to load resource: the server responded with a status of \d+/.test(text)) return;
        consoleErrors.push(text);
      });
      page.on('pageerror', (error) => consoleErrors.push(`uncaught: ${error.message}`));

      await use({ allow: (status, path) => allowed.push({ status, path }) });

      expect(offOrigin, 'requests that left the UI origin').toEqual([]);
      expect(cspViolations, 'Content-Security-Policy violations').toEqual([]);
      expect(consoleErrors, 'console errors').toEqual([]);
      expect(failures, 'unexpected Server refusals').toEqual([]);
    },
    { auto: true },
  ],
});

export { expect };

/** Signs in through the sign-in page and waits for the first page. */
export async function signIn(page: Page, token: string, options: { access?: 'read' | 'write' } = {}): Promise<void> {
  await page.goto('sign-in');
  await expect(page.getByRole('heading', { name: 'Sign in to Waterline' })).toBeVisible();
  await page.getByLabel('Server token').fill(token);
  if (options.access === 'read') await page.getByLabel('Read only for this session').check();
  await page.getByRole('button', { name: 'Sign in' }).click();
  await expect(page.getByRole('button', { name: 'Sign out' })).toBeVisible();
}

/** The live session document, read from the page as the UI reads it. */
export async function sessionDocument(page: Page): Promise<{ csrf_token: string; principal: { roles: string[] } }> {
  return page.evaluate(async (path) => {
    const response = await fetch(`${path}/session`, { credentials: 'same-origin' });
    return response.json();
  }, BASE_PATH);
}

/** Sends one request from the page with the session cookie. */
/**
 * The JSON `result` of a query or update response that a Go worker answered
 * with only its Avro `result_envelope`. The Server projects the envelope into
 * `result` and returns the envelope unchanged beside it (#1701).
 */
export async function envelopeResult(response: Response): Promise<unknown> {
  expect(response.status()).toBe(200);
  const body = await response.json();
  expect(body.result_envelope?.codec, JSON.stringify(body)).toBe('avro');
  expect(body.control_plane?.result, JSON.stringify(body)).toEqual(body.result);
  return body.result;
}

export async function pageFetch(
  page: Page,
  method: string,
  path: string,
  options: { csrf?: string; body?: unknown } = {},
): Promise<{ status: number; body: { reason?: string } & Record<string, unknown> }> {
  return page.evaluate(
    async ({ method, path, csrf, body }) => {
      const headers: Record<string, string> = {
        'Content-Type': 'application/json',
        'X-Durable-Workflow-Control-Plane-Version': '2',
      };
      if (csrf) headers['X-DW-CSRF-Token'] = csrf;
      const response = await fetch(path, {
        method,
        headers,
        credentials: 'same-origin',
        body: body === undefined ? undefined : JSON.stringify(body),
      });
      const text = await response.text();
      let parsed: Record<string, unknown> = {};
      try {
        parsed = JSON.parse(text);
      } catch {
        parsed = { text };
      }
      return { status: response.status, body: parsed };
    },
    { method, path, csrf: options.csrf, body: options.body },
  );
}

/** Opens a run's detail page. */
export async function openRun(page: Page, workflowId: string): Promise<void> {
  await page.goto(`flows/instances/${encodeURIComponent(workflowId)}`);
  await expect(page.locator('main').getByText(workflowId, { exact: true }).first()).toBeVisible();
}

/** The polite live region where the UI announces command outcomes. */
export function announcements(page: Page) {
  return page.locator('[aria-live="polite"]');
}

/** The scrollable table region the UI labels for screen readers. */
export function tableRegion(page: Page, label: string) {
  return page.locator(`.table-region[aria-label="${label}"]`);
}
