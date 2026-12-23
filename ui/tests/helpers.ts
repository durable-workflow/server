import { vi } from 'vitest';
import axe from 'axe-core';
import { ApiClient } from '@/api/client';
import { createApi } from '@/api/endpoints';
import type { SessionDocument } from '@/api/session-types';
import { CAPABILITY_NAMES } from '@/api/session-types';
import { type AppContext, createUiState } from '@/lib/context';
import { createSessionStore } from '@/lib/session';

export interface RecordedRequest {
  url: string;
  method: string;
  headers: Record<string, string>;
  body: unknown;
  credentials: RequestCredentials | undefined;
}

export type Responder = (request: RecordedRequest) => Response | Promise<Response>;

export function json(status: number, body: unknown, headers: Record<string, string> = {}): Response {
  return new Response(body === undefined ? null : JSON.stringify(body), {
    status,
    headers: { 'Content-Type': 'application/json', ...headers },
  });
}

/** A fetch double that records every request and answers through `respond`. */
export function mockFetch(respond: Responder) {
  const requests: RecordedRequest[] = [];
  const fetchImpl = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const headers: Record<string, string> = {};
    new Headers(init?.headers).forEach((value, key) => {
      headers[key] = value;
    });
    const request: RecordedRequest = {
      url: String(input),
      method: init?.method ?? 'GET',
      headers,
      body: typeof init?.body === 'string' ? JSON.parse(init.body) : null,
      credentials: init?.credentials,
    };
    requests.push(request);
    return respond(request);
  });
  return { fetch: fetchImpl as unknown as typeof fetch, requests };
}

export function sessionDocument(overrides: Partial<SessionDocument> = {}): SessionDocument {
  const capabilities = Object.fromEntries(CAPABILITY_NAMES.map((name) => [name, true])) as SessionDocument['capabilities'];
  return {
    principal: { subject: 'role:operator', roles: ['operator'], tenant: null, method: 'token' },
    session: { created_at: '2026-12-11T10:00:00Z', expires_at: '2026-12-11T18:00:00Z', idle_expires_at: '2026-12-11T10:30:00Z', idle_timeout_seconds: 1800, access: 'write' },
    csrf_token: 'csrf-1',
    namespace: { current: 'default', fixed: false },
    capabilities,
    server: { version: '0.0.0-test', build: 'source' },
    ui: { base_path: '/waterline', api_base_path: '/waterline/api', csrf_header: 'X-DW-CSRF-Token', environment: null },
    ...overrides,
  };
}

/** A complete app context over a mocked fetch, for mounting pages and components. */
export function createTestContext(respond: Responder): { context: AppContext; requests: RecordedRequest[]; client: ApiClient } {
  const { fetch, requests } = mockFetch(respond);
  const client = new ApiClient({ basePath: '/waterline/', fetch, onUnauthorized: () => session.sessionRefused() });
  const api = createApi(client);
  const session = createSessionStore(api);
  return { context: { api, session, ...createUiState() }, requests, client };
}

/** Runs axe on an element. Color contrast needs real layout, so it is checked in the browser instead. */
export async function axeViolations(element: Element): Promise<string[]> {
  const result = await axe.run(element, {
    rules: { 'color-contrast': { enabled: false }, region: { enabled: false } },
  });
  return result.violations.map((violation) => `${violation.id}: ${violation.help} (${violation.nodes.length})`);
}
