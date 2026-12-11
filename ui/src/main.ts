import { createApp } from 'vue';
import App from './App.vue';
import { ApiClient } from '@/api/client';
import { createApi } from '@/api/endpoints';
import { resolveBasePath } from '@/lib/base';
import { APP_CONTEXT, createUiState } from '@/lib/context';
import { createSessionStore } from '@/lib/session';
import { createAppRouter } from './router';
import './styles/app.css';

const basePath = resolveBasePath();

// A 401 from any request (other than a sign-in attempt) means the session
// ended. Return to sign-in and come back to the same page afterwards.
const client = new ApiClient({
  basePath,
  onUnauthorized: () => {
    session.markSignedOut(true);
    const current = router.currentRoute.value;
    if (current.name !== 'sign-in') {
      void router.replace({ name: 'sign-in', query: { redirect: current.fullPath } });
    }
  },
});
const api = createApi(client);
const session = createSessionStore(api);
const router = createAppRouter(basePath, session);

const app = createApp(App);
app.provide(APP_CONTEXT, { api, session, ...createUiState() });
app.use(router);
app.mount('#app');
