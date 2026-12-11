/**
 * Browser-local preferences and saved views (parity rows 18 and 19).
 *
 * Only the keys below are ever written, under the `dw-waterline:` prefix.
 * None of them holds a token or session secret: the session lives in an
 * HttpOnly cookie that JavaScript cannot read.
 */

export const STORAGE_PREFIX = 'dw-waterline:';

export interface SavedView {
  id: string;
  name: string;
  /** The list route's query string, without the leading `?`. */
  query: string;
  /** The status bucket path segment, for example `failed`. */
  bucket: string;
  isDefault: boolean;
  updatedAt: string;
}

export interface PreferenceMap {
  theme: 'light' | 'dark';
  'auto-refresh': boolean;
  namespace: string;
  'list-columns': string[];
  'run-tab': string;
  'workers-view': { workerStatus: string; showStale: boolean };
  'saved-views': SavedView[];
  'dashboard-workflow-types': string[];
}

export type PreferenceKey = keyof PreferenceMap;

function store(): Storage | null {
  try {
    return typeof window !== 'undefined' ? window.localStorage : null;
  } catch {
    return null;
  }
}

export function readPref<K extends PreferenceKey>(key: K, fallback: PreferenceMap[K]): PreferenceMap[K] {
  const raw = store()?.getItem(STORAGE_PREFIX + key);
  if (raw === null || raw === undefined) return fallback;
  try {
    const value = JSON.parse(raw) as unknown;
    return sameShape(value, fallback) ? (value as PreferenceMap[K]) : fallback;
  } catch {
    return fallback;
  }
}

export function writePref<K extends PreferenceKey>(key: K, value: PreferenceMap[K]): void {
  try {
    store()?.setItem(STORAGE_PREFIX + key, JSON.stringify(value));
  } catch {
    // Storage can be full or disabled. Preferences are optional.
  }
}

export function removePref(key: PreferenceKey): void {
  try {
    store()?.removeItem(STORAGE_PREFIX + key);
  } catch {
    // Ignore unavailable storage.
  }
}

function sameShape(value: unknown, fallback: unknown): boolean {
  if (Array.isArray(fallback)) return Array.isArray(value);
  if (fallback === null) return true;
  return typeof value === typeof fallback;
}

export function listSavedViews(): SavedView[] {
  return readPref('saved-views', []).filter(
    (view): view is SavedView =>
      typeof view === 'object' && view !== null && typeof view.id === 'string' && typeof view.name === 'string'
      && typeof view.query === 'string' && typeof view.bucket === 'string',
  );
}

export function saveView(input: { id?: string; name: string; query: string; bucket: string; isDefault?: boolean }): SavedView {
  const views = listSavedViews();
  const id = input.id ?? `view-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 8)}`;
  const view: SavedView = {
    id,
    name: input.name.trim().slice(0, 120) || 'Untitled view',
    query: input.query,
    bucket: input.bucket,
    isDefault: input.isDefault ?? views.find((existing) => existing.id === id)?.isDefault ?? false,
    updatedAt: new Date().toISOString(),
  };
  const next = views.filter((existing) => existing.id !== id).map((existing) =>
    view.isDefault && existing.bucket === view.bucket ? { ...existing, isDefault: false } : existing,
  );
  next.push(view);
  next.sort((left, right) => left.name.localeCompare(right.name));
  writePref('saved-views', next.slice(0, 100));
  return view;
}

export function deleteView(id: string): void {
  writePref('saved-views', listSavedViews().filter((view) => view.id !== id));
}

export function setDefaultView(id: string | null, bucket: string): void {
  writePref(
    'saved-views',
    listSavedViews().map((view) => (view.bucket === bucket ? { ...view, isDefault: view.id === id } : view)),
  );
}

export function defaultViewFor(bucket: string): SavedView | null {
  return listSavedViews().find((view) => view.bucket === bucket && view.isDefault) ?? null;
}
