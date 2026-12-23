import { type InjectionKey, inject, nextTick, reactive } from 'vue';
import type { Api } from '@/api/endpoints';
import type { SessionStore } from './session';
import { readPref, writePref } from './storage';

export interface UiState {
  theme: 'light' | 'dark';
  autoRefresh: boolean;
  /** Text for the polite `aria-live` region in the app shell. */
  liveMessage: string;
}

export interface AppContext {
  api: Api;
  session: SessionStore;
  ui: UiState;
  announce(message: string): void;
  setTheme(theme: 'light' | 'dark'): void;
  setAutoRefresh(enabled: boolean): void;
}

export const APP_CONTEXT: InjectionKey<AppContext> = Symbol('waterline-app');

/** The stored choice, or what the system asks for. */
function firstTheme(): 'light' | 'dark' {
  const light = typeof window !== 'undefined' && window.matchMedia?.('(prefers-color-scheme: light)').matches;
  return readPref('theme', light ? 'light' : 'dark') === 'light' ? 'light' : 'dark';
}

export function createUiState(): Omit<AppContext, 'api' | 'session'> {
  const ui = reactive<UiState>({
    theme: firstTheme(),
    autoRefresh: readPref('auto-refresh', true),
    liveMessage: '',
  });

  function applyTheme(): void {
    if (typeof document !== 'undefined') document.documentElement.dataset.theme = ui.theme;
  }
  applyTheme();

  return {
    ui,
    announce(message: string) {
      // Clear first so repeating the same message is announced again.
      ui.liveMessage = '';
      void nextTick(() => {
        ui.liveMessage = message;
      });
    },
    setTheme(theme) {
      ui.theme = theme;
      writePref('theme', theme);
      applyTheme();
    },
    setAutoRefresh(enabled) {
      ui.autoRefresh = enabled;
      writePref('auto-refresh', enabled);
    },
  };
}

export function useApp(): AppContext {
  const context = inject(APP_CONTEXT);
  if (!context) throw new Error('Waterline app context is not provided.');
  return context;
}
