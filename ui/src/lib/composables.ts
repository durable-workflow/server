import { type Ref, computed, onBeforeUnmount, ref, shallowRef, watch } from 'vue';
import { ApiError } from '@/api/client';
import { sessionRefusalText } from '@/api/refusals';
import { useApp } from './context';

/**
 * One async read with loading, error and retry state. A new load aborts the
 * previous one, and leaving the page aborts the last one.
 */
export function useResource<T>(loader: (signal: AbortSignal) => Promise<T>) {
  const data = shallowRef<T | null>(null) as Ref<T | null>;
  const error = shallowRef<Error | null>(null);
  const loading = ref(false);
  const loadedAt = ref<Date | null>(null);
  let controller: AbortController | null = null;

  async function load(options: { quiet?: boolean } = {}): Promise<void> {
    controller?.abort();
    const current = new AbortController();
    controller = current;
    if (!options.quiet) loading.value = true;
    try {
      const value = await loader(current.signal);
      if (controller !== current) return;
      data.value = value;
      error.value = null;
      loadedAt.value = new Date();
    } catch (caught) {
      if (controller !== current) return;
      if (caught instanceof ApiError && caught.kind === 'aborted') return;
      error.value = caught instanceof Error ? caught : new Error(String(caught));
    } finally {
      if (controller === current) loading.value = false;
    }
  }

  onBeforeUnmount(() => controller?.abort());

  return { data, error, loading, loadedAt, load };
}

/**
 * Refresh while auto refresh is on and the tab is visible (parity row 20).
 * `when` can pause polling, for example on a later list page.
 */
export function usePolling(refresh: () => void, intervalMs: number, when: () => boolean = () => true): void {
  const { ui } = useApp();
  let timer: ReturnType<typeof setInterval> | null = null;

  const stop = () => {
    if (timer) clearInterval(timer);
    timer = null;
  };
  const start = () => {
    stop();
    if (!ui.autoRefresh) return;
    timer = setInterval(() => {
      if (typeof document !== 'undefined' && document.visibilityState === 'hidden') return;
      if (when()) refresh();
    }, intervalMs);
  };

  watch(() => ui.autoRefresh, start, { immediate: true });
  onBeforeUnmount(stop);
}

/**
 * Next/Previous over opaque cursors (parity rows 11 and 53). The stack holds
 * the token that opened each visited page; page one has none.
 */
export function useCursorPager() {
  const stack = ref<(string | null)[]>([null]);
  const token = computed(() => stack.value[stack.value.length - 1] ?? null);
  const pageNumber = computed(() => stack.value.length);
  const hasPrevious = computed(() => stack.value.length > 1);

  return {
    token,
    pageNumber,
    hasPrevious,
    next(nextToken: string) {
      stack.value = [...stack.value, nextToken];
    },
    previous() {
      if (stack.value.length > 1) stack.value = stack.value.slice(0, -1);
    },
    reset() {
      stack.value = [null];
    },
  };
}

export function errorText(error: unknown): string {
  if (error instanceof ApiError) {
    const validation = error.validationMessages();
    if (validation.length > 0) return validation.join(' ');
    const refusal = sessionRefusalText(error);
    if (refusal !== null) return refusal;
    if (error.status === 403) {
      return error.reason === 'csrf_token_mismatch'
        ? 'The session security check failed. Reload the page and try again.'
        : 'This session is not allowed to read or change this. Sign in with a token whose role allows it.';
    }
    if (error.status === 404 && !error.reason) return 'Not found.';
    return error.message;
  }
  return error instanceof Error ? error.message : String(error);
}
