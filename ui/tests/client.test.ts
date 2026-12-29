import { describe, expect, it, vi } from 'vitest';
import { ApiClient, ApiError, CONTROL_PLANE_HEADER, CSRF_HEADER, NAMESPACE_HEADER } from '@/api/client';
import { createApi } from '@/api/endpoints';
import { sessionRefusalText } from '@/api/refusals';
import { json, mockFetch, sessionDocument } from './helpers';

const csrf = CSRF_HEADER.toLowerCase();
const TOKEN = 'secret-token-value-1234';

function signedInClient(respond: Parameters<typeof mockFetch>[0], onUnauthorized = vi.fn()) {
  const mock = mockFetch(async (request) => {
    if (request.url.endsWith('/waterline/session') && request.method === 'POST') return json(200, sessionDocument());
    return respond(request);
  });
  const client = new ApiClient({ basePath: '/waterline/', fetch: mock.fetch, onUnauthorized });
  return { client, ...mock, onUnauthorized };
}

describe('ApiClient', () => {
  it('calls only {base}/session and {base}/api/* with same-origin credentials', async () => {
    const { client, requests } = signedInClient(() => json(200, { ok: true }));
    await client.signIn({ token: TOKEN });
    await client.get('/workflows', { page_size: 50, empty: '', none: null });
    await client.post('/workflows/a/signal/go', { input: [] });
    expect(requests.map((request) => `${request.method} ${request.url}`)).toEqual([
      'POST /waterline/session',
      'GET /waterline/api/workflows?page_size=50',
      'POST /waterline/api/workflows/a/signal/go',
    ]);
    for (const request of requests) expect(request.credentials).toBe('same-origin');
  });

  it('sends the CSRF header on mutating requests only', async () => {
    const { client, requests } = signedInClient(() => json(200, {}));
    await client.signIn({ token: TOKEN });
    await client.get('/workflows');
    await client.post('/workflows/a/cancel', { reason: null });
    await client.put('/x', {});
    await client.delete('/schedules/s');
    const [signIn, get, post, put, del] = requests;
    expect(signIn?.headers[csrf]).toBeUndefined();
    expect(get?.headers[csrf]).toBeUndefined();
    expect(post?.headers[csrf]).toBe('csrf-1');
    expect(put?.headers[csrf]).toBe('csrf-1');
    expect(del?.headers[csrf]).toBe('csrf-1');
  });

  it('names its origin on every request, for the Server to choose the session cookie', async () => {
    const { client, requests } = signedInClient(() => json(200, {}));
    await client.signIn({ token: TOKEN });
    await client.get('/workflows');
    expect(requests.map((request) => request.headers['x-dw-page-origin'])).toEqual([location.origin, location.origin]);
  });

  it('sends the control-plane and namespace headers on API requests but not session requests', async () => {
    const { client, requests } = signedInClient(() => json(200, {}));
    await client.signIn({ token: TOKEN });
    client.setNamespace('billing');
    await client.get('/workflows');
    expect(requests[0]?.headers[CONTROL_PLANE_HEADER.toLowerCase()]).toBeUndefined();
    expect(requests[1]?.headers[CONTROL_PLANE_HEADER.toLowerCase()]).toBe('2');
    expect(requests[1]?.headers[NAMESPACE_HEADER.toLowerCase()]).toBe('billing');
  });

  it('posts the sign-in token once in the body and never stores it', async () => {
    const setItem = vi.spyOn(Storage.prototype, 'setItem');
    const openDb = typeof indexedDB === 'undefined' ? null : vi.spyOn(indexedDB, 'open');
    const { client, requests } = signedInClient(() => json(200, {}));
    await client.signIn({ token: TOKEN, namespace: 'billing', access: 'read' });
    await client.get('/workflows');

    expect(requests[0]?.body).toEqual({ token: TOKEN, namespace: 'billing', access: 'read' });
    expect(requests[0]?.headers.authorization).toBeUndefined();
    // The token appears in no later request, header or URL.
    expect(JSON.stringify(requests.slice(1))).not.toContain(TOKEN);
    expect(setItem).not.toHaveBeenCalled();
    if (openDb) expect(openDb).not.toHaveBeenCalled();
    expect(window.localStorage.length).toBe(0);
    expect(window.sessionStorage.length).toBe(0);
    expect(document.cookie).not.toContain(TOKEN);
    // Nothing reachable from the client object holds the token.
    expect(JSON.stringify(Object.entries(client))).not.toContain(TOKEN);
  });

  it('reports a 401 to onUnauthorized and forgets the CSRF token', async () => {
    const { client, onUnauthorized, requests } = signedInClient(() => json(401, { reason: 'session_expired', message: 'Session expired.' }));
    await client.signIn({ token: TOKEN });
    expect(client.hasCsrfToken).toBe(true);
    await expect(client.get('/workflows')).rejects.toMatchObject({ status: 401, reason: 'session_expired' });
    expect(onUnauthorized).toHaveBeenCalledTimes(1);
    expect(client.hasCsrfToken).toBe(false);
    await client.post('/workflows/a/cancel').catch(() => undefined);
    expect(requests.at(-1)?.headers[csrf]).toBeUndefined();
  });

  it('does not treat a rejected sign-in as an expired session', async () => {
    const onUnauthorized = vi.fn();
    const { fetch } = mockFetch(() => json(401, { reason: 'unauthorized' }));
    const client = new ApiClient({ basePath: '/waterline/', fetch, onUnauthorized });
    await expect(client.signIn({ token: 'wrong' })).rejects.toMatchObject({ status: 401 });
    expect(onUnauthorized).not.toHaveBeenCalled();
  });

  it('reads Retry-After from a sign-in 429 and words each Server refusal', async () => {
    const answers = [
      json(429, { reason: 'too_many_sign_in_attempts', message: 'Too many.', retry_after_seconds: 120 }, { 'Retry-After': '120' }),
      json(429, { reason: 'too_many_sign_ins', message: 'Too many.', retry_after_seconds: 7 }),
      json(404, { reason: 'namespace_not_found', message: 'That namespace is not registered.' }),
      json(400, { reason: 'multiple_session_cookies', message: 'Clear cookies.' }),
      json(400, { reason: 'authorization_header_not_accepted', message: 'No bearer here.' }),
    ];
    const { fetch } = mockFetch(() => answers.shift() ?? json(500, {}));
    const client = new ApiClient({ basePath: '/waterline/', fetch });
    const errors: ApiError[] = [];
    for (let attempt = 0; attempt < 5; attempt += 1) {
      const caught: unknown = await client.signIn({ token: 'wrong' }).then(
        () => null,
        (error: unknown) => error,
      );
      if (!(caught instanceof ApiError)) throw new Error('expected an ApiError');
      errors.push(caught);
    }
    expect(errors.map((error) => [error.status, error.reason, error.retryAfterSeconds])).toEqual([
      [429, 'too_many_sign_in_attempts', 120],
      [429, 'too_many_sign_ins', 7],
      [404, 'namespace_not_found', null],
      [400, 'multiple_session_cookies', null],
      [400, 'authorization_header_not_accepted', null],
    ]);
    expect(sessionRefusalText(errors[0]!)).toBe('Too many failed sign-in attempts from this address. Try again in 2 minutes.');
    expect(sessionRefusalText(errors[1]!)).toBe('Too many sign-ins from this address. Try again in 7 seconds.');
    expect(sessionRefusalText(errors[2]!)).toBeNull();
    expect(sessionRefusalText(errors[3]!)).toContain('Clear the cookies for this site');
    expect(sessionRefusalText(errors[4]!)).toContain('Authorization header');
  });

  it('sends the CSRF token in the header the session document names', async () => {
    const { fetch, requests } = mockFetch((request) =>
      request.method === 'POST' && request.url.endsWith('/session')
        ? json(201, sessionDocument({ ui: { ...sessionDocument().ui, csrf_header: 'X-Other-Csrf' } }))
        : json(200, {}),
    );
    const client = new ApiClient({ basePath: '/waterline/', fetch });
    await client.signIn({ token: TOKEN });
    await client.post('/workflows/a/cancel', {});
    expect(requests[1]?.headers['x-other-csrf']).toBe('csrf-1');
    expect(requests[1]?.headers[csrf]).toBeUndefined();
  });

  it('refreshes the CSRF token and retries a mutation once after csrf_token_mismatch', async () => {
    let posts = 0;
    const { client, requests } = signedInClient((request) => {
      if (request.url.endsWith('/session')) return json(200, sessionDocument({ csrf_token: 'csrf-2' }));
      posts += 1;
      return posts === 1 ? json(403, { reason: 'csrf_token_mismatch' }) : json(200, { outcome: 'signaled' });
    });
    await client.signIn({ token: TOKEN });
    await expect(client.post('/workflows/a/signal/go', { input: [] })).resolves.toEqual({ outcome: 'signaled' });
    expect(requests.map((request) => request.method)).toEqual(['POST', 'POST', 'GET', 'POST']);
    expect(requests[3]?.headers[csrf]).toBe('csrf-2');
  });

  it('does not retry a second csrf_token_mismatch', async () => {
    const { client, requests } = signedInClient((request) =>
      request.url.endsWith('/session') ? json(200, sessionDocument()) : json(403, { reason: 'csrf_token_mismatch' }),
    );
    await client.signIn({ token: TOKEN });
    await expect(client.post('/workflows/a/cancel')).rejects.toMatchObject({ status: 403 });
    expect(requests.filter((request) => request.url.includes('/api/'))).toHaveLength(2);
  });

  it('clears the CSRF token on sign-out even when the request fails', async () => {
    const { client } = signedInClient(() => Promise.reject(new TypeError('offline')));
    await client.signIn({ token: TOKEN });
    await expect(client.signOut()).rejects.toBeInstanceOf(ApiError);
    expect(client.hasCsrfToken).toBe(false);
  });

  it('marks unanswered mutations as outcome unknown, and reads as not', async () => {
    const { client } = signedInClient(() => Promise.reject(new TypeError('offline')));
    await client.signIn({ token: TOKEN });
    const write = await client.post('/workflows/a/terminate').catch((error: unknown) => error);
    const read = await client.get('/workflows').catch((error: unknown) => error);
    expect(write).toMatchObject({ kind: 'network', outcomeUnknown: true });
    expect(read).toMatchObject({ kind: 'network', outcomeUnknown: false });
  });

  it('times out requests with its own budget', async () => {
    const { fetch } = mockFetch(
      (request) =>
        new Promise((_resolve, reject) => {
          void request;
          setTimeout(() => reject(new DOMException('aborted', 'AbortError')), 20);
        }),
    );
    const client = new ApiClient({ basePath: '/', fetch });
    await expect(client.get('/health', undefined, { timeoutMs: 1 })).rejects.toMatchObject({ kind: 'timeout' });
  });
});

describe('createApi', () => {
  it('sends bounded page sizes and the future paging parameters', async () => {
    const { fetch, requests } = mockFetch(() => json(200, { runs: [], activities: [], task_queues: [], events: [] }));
    const api = createApi(new ApiClient({ basePath: '/waterline/', fetch }));
    await api.runs('order 1', 'tok');
    await api.activities('order 1', 'run-1', null);
    await api.taskQueues(null);
    await api.history('order 1', 'run-1', null);
    const urls = requests.map((request) => new URL(request.url, 'https://ui.test'));
    expect(urls[0]?.pathname).toBe('/waterline/api/workflows/order%201/runs');
    expect(urls[0]?.searchParams.get('page_size')).toBe('100');
    expect(urls[0]?.searchParams.get('next_page_token')).toBe('tok');
    expect(urls[1]?.searchParams.get('page_size')).toBe('100');
    expect(urls[2]?.searchParams.get('page_size')).toBe('50');
    expect(urls[3]?.searchParams.get('page_size')).toBe('500');
  });

  it('asks for a bounded workflow count', async () => {
    const { fetch, requests } = mockFetch(() => json(200, { workflows: [], next_page_token: null, count: { value: 10000, exact: false, limit: 10000 } }));
    const api = createApi(new ApiClient({ basePath: '/waterline/', fetch }));
    const list = await api.workflows({ status: 'running' });
    const url = new URL(requests[0]!.url, 'https://ui.test');
    expect(url.searchParams.get('count')).toBe('bounded');
    expect(url.searchParams.get('page_size')).toBe('50');
    expect(list.count).toEqual({ value: 10000, exact: false, limit: 10000 });
  });

  it('builds the history export link with download=1', () => {
    const api = createApi(new ApiClient({ basePath: '/waterline/', fetch: vi.fn() as unknown as typeof fetch }));
    expect(api.historyExportUrl('a/b', 'r')).toBe('/waterline/api/workflows/a%2Fb/runs/r/history/export?download=1');
  });

  it('uses one request ID per redrive confirmation', async () => {
    const { fetch, requests } = mockFetch(() => json(200, { run_id: 'new' }));
    const api = createApi(new ApiClient({ basePath: '/', fetch }));
    await api.redrive('wf', 'run', 'req-1');
    await api.redrive('wf', 'run', 'req-1');
    expect(requests.map((request) => (request.body as { request_id: string }).request_id)).toEqual(['req-1', 'req-1']);
  });

  it('posts repair with optional wake and bulkRepair with filters', async () => {
    const { fetch, requests } = mockFetch(() =>
      json(200, {
        dry_run: true,
        wake: false,
        limit: 50,
        matched: 1,
        processed: 0,
        repaired: 0,
        not_needed: 0,
        refused: 0,
        remaining: 0,
        runs: [],
      }),
    );
    const api = createApi(new ApiClient({ basePath: '/waterline/', fetch }));
    await api.repair('wf-1', 'run-1', { wake: true });
    await api.bulkRepair({ workflow_type: 'orders', task_queue: 'default', dry_run: true, limit: 50 });
    expect(new URL(requests[0]!.url, 'https://ui.test').pathname).toBe('/waterline/api/workflows/wf-1/runs/run-1/repair');
    expect(requests[0]!.body).toEqual({ wake: true });
    expect(new URL(requests[1]!.url, 'https://ui.test').pathname).toBe('/waterline/api/workflows/repair');
    expect(requests[1]!.body).toEqual({ workflow_type: 'orders', task_queue: 'default', dry_run: true, limit: 50 });
  });
});
