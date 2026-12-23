import { apiRoot } from '@/lib/base';
import type { SessionDocument, SignInRequest } from './session-types';

/**
 * The only module that talks to the Server. It calls `{base}/session` and
 * `{base}/api/*` with the session cookie, adds the CSRF header to mutating
 * requests and reports a 401 so the app can return to sign-in.
 *
 * It never stores the sign-in token: `signIn` sends it once in the request
 * body and keeps no reference to it. Nothing here touches localStorage,
 * sessionStorage or IndexedDB.
 */

export const CSRF_HEADER = 'X-DW-CSRF-Token';
/** This page's origin, by which the Server knows a page on http://localhost. */
export const PAGE_ORIGIN_HEADER = 'X-DW-Page-Origin';
export const CONTROL_PLANE_HEADER = 'X-Durable-Workflow-Control-Plane-Version';
export const CONTROL_PLANE_VERSION = '2';
export const NAMESPACE_HEADER = 'X-Namespace';

/** Fixed client budgets that replace `WATERLINE_BROWSER_REQUEST_TIMEOUT`. */
export const READ_TIMEOUT_MS = 65_000;
export const WRITE_TIMEOUT_MS = 65_000;

export type HttpMethod = 'GET' | 'POST' | 'PUT' | 'DELETE';
export type ErrorKind = 'http' | 'network' | 'timeout' | 'aborted';
export type QueryValue = string | number | boolean | null | undefined;
export type QueryParams = Record<string, QueryValue>;

interface ErrorBody {
  reason?: unknown;
  message?: unknown;
  retry_after_seconds?: unknown;
  errors?: unknown;
  validation_errors?: unknown;
}

export class ApiError extends Error {
  readonly kind: ErrorKind;
  readonly status: number | null;
  readonly reason: string | null;
  readonly body: unknown;
  readonly method: HttpMethod;
  readonly path: string;
  /** Seconds to wait before retrying, from a 429's `Retry-After`. */
  readonly retryAfterSeconds: number | null;

  constructor(init: {
    kind: ErrorKind;
    method: HttpMethod;
    path: string;
    status?: number | null;
    body?: unknown;
    message?: string;
    retryAfter?: string | null;
  }) {
    const body = (init.body ?? null) as ErrorBody | null;
    const serverMessage = body && typeof body.message === 'string' ? body.message : null;
    super(init.message ?? serverMessage ?? defaultMessage(init.kind, init.status ?? null));
    this.name = 'ApiError';
    this.kind = init.kind;
    this.status = init.status ?? null;
    this.body = init.body ?? null;
    this.reason = body && typeof body.reason === 'string' ? body.reason : null;
    this.method = init.method;
    this.path = init.path;
    this.retryAfterSeconds = retryAfterSeconds(init.retryAfter ?? null, body?.retry_after_seconds);
  }

  get mutating(): boolean {
    return this.method !== 'GET';
  }

  /**
   * A mutation that got no Server answer may still have been applied. The UI
   * must say so and must not retry it silently.
   */
  get outcomeUnknown(): boolean {
    if (!this.mutating) return false;
    if (this.kind === 'network' || this.kind === 'timeout') return true;
    return this.kind === 'http' && (this.status === 502 || this.status === 504);
  }

  /** Field validation messages from a Laravel-style `errors` object. */
  validationMessages(): string[] {
    const body = this.body as ErrorBody | null;
    const errors = body?.validation_errors ?? body?.errors;
    if (!errors || typeof errors !== 'object') return [];
    return Object.values(errors as Record<string, unknown>)
      .flatMap((messages) => (Array.isArray(messages) ? messages : [messages]))
      .filter((message): message is string => typeof message === 'string');
  }
}

/** `Retry-After` as delta seconds, else the body's `retry_after_seconds`. */
function retryAfterSeconds(header: string | null, fromBody: unknown): number | null {
  const parsed = header !== null && /^\d+$/.test(header.trim()) ? Number(header.trim()) : null;
  if (parsed !== null) return parsed;
  return typeof fromBody === 'number' && Number.isFinite(fromBody) && fromBody >= 0 ? Math.ceil(fromBody) : null;
}

function defaultMessage(kind: ErrorKind, status: number | null): string {
  switch (kind) {
    case 'network':
      return 'The Server could not be reached.';
    case 'timeout':
      return 'The Server did not answer in time.';
    case 'aborted':
      return 'The request was cancelled.';
    default:
      return status ? `The Server answered with HTTP ${status}.` : 'The request failed.';
  }
}

export interface RequestOptions {
  signal?: AbortSignal;
  timeoutMs?: number;
}

export interface ApiClientOptions {
  /** The UI base path with a trailing slash, from `resolveBasePath()`. */
  basePath: string;
  fetch?: typeof fetch;
  /** Called for a 401 on any request except the sign-in POST. */
  onUnauthorized?: (error: ApiError) => void;
}

export function newRequestId(): string {
  if (typeof crypto !== 'undefined' && typeof crypto.randomUUID === 'function') {
    return crypto.randomUUID();
  }
  const bytes = new Uint8Array(16);
  crypto.getRandomValues(bytes);
  return Array.from(bytes, (byte) => byte.toString(16).padStart(2, '0')).join('');
}

export function buildQuery(params: QueryParams | undefined): string {
  if (!params) return '';
  const search = new URLSearchParams();
  for (const [key, value] of Object.entries(params)) {
    if (value === null || value === undefined || value === '') continue;
    search.set(key, String(value));
  }
  const text = search.toString();
  return text ? `?${text}` : '';
}

export class ApiClient {
  private readonly root: string;
  private readonly fetchImpl: typeof fetch;
  private readonly onUnauthorized: ((error: ApiError) => void) | undefined;
  private csrfToken: string | null = null;
  private csrfHeader: string = CSRF_HEADER;
  private namespace: string | null = null;

  constructor(options: ApiClientOptions) {
    this.root = apiRoot(options.basePath);
    this.fetchImpl = options.fetch ?? ((input, init) => globalThis.fetch(input, init));
    this.onUnauthorized = options.onUnauthorized;
  }

  get hasCsrfToken(): boolean {
    return this.csrfToken !== null;
  }

  get currentNamespace(): string | null {
    return this.namespace;
  }

  setNamespace(namespace: string | null): void {
    this.namespace = namespace && namespace.trim() !== '' ? namespace.trim() : null;
  }

  /** An absolute same-origin URL for an API path, for links such as history export. */
  apiUrl(path: string, query?: QueryParams): string {
    return `${this.root}/api${normalizePath(path)}${buildQuery(query)}`;
  }

  async getSession(options: RequestOptions = {}): Promise<SessionDocument> {
    const document = await this.send<SessionDocument>('GET', `${this.root}/session`, undefined, options, {
      sessionRequest: true,
    });
    this.acceptSession(document);
    return document;
  }

  /**
   * Exchange a Server token for a session cookie. The token is only placed in
   * this request's body; the caller should clear its form field afterwards.
   */
  async signIn(request: SignInRequest, options: RequestOptions = {}): Promise<SessionDocument> {
    const body: Record<string, string> = { token: request.token };
    if (request.namespace) body.namespace = request.namespace;
    if (request.access) body.access = request.access;
    const document = await this.send<SessionDocument>('POST', `${this.root}/session`, body, options, {
      sessionRequest: true,
      signIn: true,
    });
    this.acceptSession(document);
    return document;
  }

  async signOut(options: RequestOptions = {}): Promise<void> {
    try {
      await this.send<void>('DELETE', `${this.root}/session`, undefined, options, { sessionRequest: true });
    } finally {
      this.csrfToken = null;
    }
  }

  /** Forget the CSRF token, for example after the Server reported a 401. */
  clearSession(): void {
    this.csrfToken = null;
  }

  get<T>(path: string, query?: QueryParams, options: RequestOptions = {}): Promise<T> {
    return this.send<T>('GET', this.apiUrl(path, query), undefined, options);
  }

  post<T>(path: string, body?: unknown, options: RequestOptions = {}): Promise<T> {
    return this.send<T>('POST', this.apiUrl(path), body ?? {}, options);
  }

  put<T>(path: string, body?: unknown, options: RequestOptions = {}): Promise<T> {
    return this.send<T>('PUT', this.apiUrl(path), body ?? {}, options);
  }

  delete<T>(path: string, options: RequestOptions = {}): Promise<T> {
    return this.send<T>('DELETE', this.apiUrl(path), undefined, options);
  }

  private acceptSession(document: SessionDocument): void {
    this.csrfToken = typeof document?.csrf_token === 'string' ? document.csrf_token : null;
    // The Server names its CSRF header in the document; accept only a plain
    // header name, and keep the documented one otherwise.
    const header = document?.ui?.csrf_header;
    this.csrfHeader = typeof header === 'string' && /^[A-Za-z0-9-]{1,64}$/.test(header) ? header : CSRF_HEADER;
  }

  private async send<T>(
    method: HttpMethod,
    url: string,
    body: unknown,
    options: RequestOptions,
    flags: { sessionRequest?: boolean; signIn?: boolean; retried?: boolean } = {},
  ): Promise<T> {
    const path = url.startsWith(this.root) ? url.slice(this.root.length) || '/' : url;
    const headers: Record<string, string> = { Accept: 'application/json', [PAGE_ORIGIN_HEADER]: globalThis.location.origin };
    if (body !== undefined) headers['Content-Type'] = 'application/json';
    if (!flags.sessionRequest) {
      headers[CONTROL_PLANE_HEADER] = CONTROL_PLANE_VERSION;
      if (this.namespace) headers[NAMESPACE_HEADER] = this.namespace;
    }
    if (method !== 'GET' && !flags.signIn && this.csrfToken) {
      headers[this.csrfHeader] = this.csrfToken;
    }

    const controller = new AbortController();
    let timedOut = false;
    const timeoutMs = options.timeoutMs ?? (method === 'GET' ? READ_TIMEOUT_MS : WRITE_TIMEOUT_MS);
    const timer = setTimeout(() => {
      timedOut = true;
      controller.abort();
    }, timeoutMs);
    const onAbort = () => controller.abort();
    if (options.signal) {
      if (options.signal.aborted) controller.abort();
      else options.signal.addEventListener('abort', onAbort, { once: true });
    }

    let response: Response;
    try {
      response = await this.fetchImpl(url, {
        method,
        headers,
        body: body === undefined ? null : JSON.stringify(body),
        credentials: 'same-origin',
        cache: 'no-store',
        redirect: 'error',
        signal: controller.signal,
      });
    } catch {
      const kind: ErrorKind = timedOut ? 'timeout' : controller.signal.aborted ? 'aborted' : 'network';
      throw new ApiError({ kind, method, path });
    } finally {
      clearTimeout(timer);
      options.signal?.removeEventListener('abort', onAbort);
    }

    const payload = await readBody(response);

    if (response.ok) {
      return payload as T;
    }

    const error = new ApiError({
      kind: 'http',
      method,
      path,
      status: response.status,
      body: payload,
      retryAfter: response.headers.get('Retry-After'),
    });

    if (response.status === 401 && !flags.signIn) {
      this.csrfToken = null;
      this.onUnauthorized?.(error);
      throw error;
    }

    // A CSRF refusal happens before the Server does anything, so one retry
    // with a freshly read token cannot apply a command twice.
    if (response.status === 403 && error.reason === 'csrf_token_mismatch' && !flags.retried && !flags.signIn && method !== 'GET') {
      await this.getSession();
      return this.send<T>(method, url, body, options, { ...flags, retried: true });
    }

    throw error;
  }
}

function normalizePath(path: string): string {
  return path.startsWith('/') ? path : `/${path}`;
}

async function readBody(response: Response): Promise<unknown> {
  if (response.status === 204) return undefined;
  const text = await response.text();
  if (text === '') return undefined;
  const type = response.headers.get('Content-Type') ?? '';
  if (type.includes('json') || text.startsWith('{') || text.startsWith('[')) {
    try {
      return JSON.parse(text) as unknown;
    } catch {
      return { message: 'The Server sent a response that is not valid JSON.' };
    }
  }
  return { message: text.slice(0, 500) };
}

/** Encode one path segment, such as a workflow ID or signal name. */
export function seg(value: string): string {
  return encodeURIComponent(value);
}
