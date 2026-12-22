import { type Raw, markRaw, reactive } from 'vue';
import { ApiError } from '@/api/client';
import type { Api } from '@/api/endpoints';
import type { CapabilityName, SessionDocument } from '@/api/session-types';
import type { ClusterInfo } from '@/api/types';
import { sessionRefusalText } from '@/api/refusals';
import { readPref, writePref } from './storage';

export type SessionStatus = 'unknown' | 'loading' | 'signed-out' | 'signed-in' | 'unavailable';

export interface SessionState {
  status: SessionStatus;
  document: SessionDocument | null;
  cluster: Raw<ClusterInfo> | null;
  namespace: string;
  namespaces: string[];
  error: string;
  /** Set when a 401 ended the session this page had, and not on a first visit. */
  expired: boolean;
}

/**
 * The signed-in session, from `GET {base}/session`, plus the Server's
 * cluster capabilities. Controls are shown only when `can()` and
 * `serverHas()` both allow them; the Server still enforces every route.
 */
export function createSessionStore(api: Api) {
  const state = reactive<SessionState>({
    status: 'unknown',
    document: null,
    cluster: null,
    namespace: '',
    namespaces: [],
    error: '',
    expired: false,
  });

  function accept(document: SessionDocument): void {
    state.document = document;
    state.status = 'signed-in';
    state.error = '';
    state.expired = false;
    const current = document.namespace?.current || 'default';
    const preferred = document.namespace?.fixed ? current : readPref('namespace', current) || current;
    applyNamespace(preferred);
    void loadServerContext();
  }

  function applyNamespace(namespace: string): void {
    state.namespace = namespace;
    api.client.setNamespace(namespace);
  }

  async function loadServerContext(): Promise<void> {
    try {
      state.cluster = markRaw(await api.clusterInfo());
    } catch {
      state.cluster = null;
    }
    if (state.document?.namespace?.fixed) {
      state.namespaces = [state.namespace];
      return;
    }
    try {
      const list = await api.namespaces();
      const names = list.namespaces.map((namespace) => namespace.name).slice(0, 500);
      state.namespaces = names.includes(state.namespace) ? names : [state.namespace, ...names];
    } catch {
      state.namespaces = [state.namespace];
    }
  }

  async function load(): Promise<void> {
    state.status = 'loading';
    try {
      accept(await api.client.getSession());
    } catch (error) {
      state.document = null;
      if (error instanceof ApiError && error.status === 401) {
        state.status = 'signed-out';
      } else {
        state.status = 'unavailable';
        state.error = error instanceof ApiError ? (sessionRefusalText(error) ?? error.message)
          : error instanceof Error ? error.message : 'The session could not be read.';
      }
    }
  }

  async function signIn(token: string, namespace: string, access: 'read' | 'write'): Promise<void> {
    const request: { token: string; namespace?: string; access: 'read' | 'write' } = { token, access };
    if (namespace.trim() !== '') request.namespace = namespace.trim();
    accept(await api.client.signIn(request));
  }

  async function signOut(): Promise<void> {
    try {
      await api.client.signOut();
    } finally {
      markSignedOut();
      state.expired = false;
    }
  }

  /**
   * A request got a 401. The Server answers alike for an ended session and for
   * no session, so only a page that had one says that it ended. Other requests
   * of the page can get a 401 too, and they keep what the first one found.
   */
  function sessionRefused(): void {
    state.expired = state.expired || state.document !== null;
    markSignedOut();
  }

  function markSignedOut(): void {
    state.document = null;
    state.cluster = null;
    state.status = 'signed-out';
    api.client.clearSession();
  }

  function setNamespace(namespace: string): void {
    if (state.document?.namespace?.fixed) return;
    applyNamespace(namespace);
    writePref('namespace', namespace);
  }

  function can(capability: CapabilityName): boolean {
    return state.document?.capabilities?.[capability] === true;
  }

  /**
   * Whether cluster discovery advertises a Server capability (parity row 60).
   * Unknown discovery counts as available: the route itself then answers.
   */
  function serverHas(capability: string): boolean {
    const capabilities = state.cluster?.capabilities;
    if (!capabilities) return true;
    const value = capabilities[capability];
    return value !== undefined && value !== null && value !== false;
  }

  return { state, load, signIn, signOut, sessionRefused, setNamespace, can, serverHas };
}

export type SessionStore = ReturnType<typeof createSessionStore>;
