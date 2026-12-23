<script setup lang="ts">
import { computed, nextTick, onBeforeUnmount, ref } from 'vue';
import { RouterLink, RouterView, START_LOCATION, useRoute, useRouter } from 'vue-router';
import { ENVIRONMENT_COLORS } from '@/api/session-types';
import { STATUS_BUCKETS } from '@/api/types';
import { useApp } from '@/lib/context';
import { humanize } from '@/lib/format';

const { session, ui, setTheme, setAutoRefresh, announce } = useApp();
const route = useRoute();
const router = useRouter();
const main = ref<HTMLElement | null>(null);

const signedIn = computed(() => session.state.status === 'signed-in');
const doc = computed(() => session.state.document);

/** The Server's name for the one token set with DW_AUTH_TOKEN. */
const subject = computed(() => {
  const name = doc.value?.principal.subject ?? '';
  return name === 'legacy-token' ? 'Shared token' : name;
});

const menuOpen = ref(false);

const environment = computed(() => {
  const env = doc.value?.ui?.environment;
  if (!env || !env.name) return null;
  const color = (ENVIRONMENT_COLORS as readonly string[]).includes(env.color) ? env.color : 'neutral';
  return { name: env.name, color };
});

const roleText = computed(() => {
  const document = doc.value;
  if (!document) return '';
  const roles = document.principal.roles.join(', ') || 'no role';
  const access = document.session.access === 'read' ? 'read-only session' : 'read and write';
  return `${roles} · ${access}`;
});

const navOverview = computed(() =>
  [
    { to: '/dashboard', label: 'Dashboard', show: session.can('read_dashboard') },
    { to: '/workers', label: 'Workers and queues', show: session.can('read_workers') },
    { to: '/schedules', label: 'Schedules', show: session.can('read_workflows') && session.serverHas('schedules') },
    {
      to: '/services',
      label: 'Service catalog',
      show: session.can('read_service_catalog') && session.serverHas('service_catalog'),
    },
  ].filter((item) => item.show),
);

const navRuns = computed(() => {
  if (!session.can('read_workflows')) return [];
  return [
    { to: '/workflows', label: 'All runs' },
    ...STATUS_BUCKETS.map((bucket) => ({ to: `/${bucket}`, label: humanize(bucket) })),
    ...(session.can('read_version_usage') && session.serverHas('workflow_version_usage')
      ? [{ to: '/version-usage', label: 'Version usage' }]
      : []),
  ];
});

const namespaceModel = computed({
  get: () => session.state.namespace,
  set: (value: string) => {
    session.setNamespace(value);
    announce(`Namespace ${value} selected.`);
    // Cursors and filters belong to the old namespace; the page remounts
    // because its key includes the namespace.
    if (Object.keys(route.query).length > 0) void router.replace({ path: route.path, query: {} });
  },
});

async function signOut(): Promise<void> {
  await session.signOut();
  await router.replace({ name: 'sign-in' });
  announce('Signed out.');
}

function toggleTheme(): void {
  setTheme(ui.theme === 'dark' ? 'light' : 'dark');
}

function toggleAutoRefresh(): void {
  setAutoRefresh(!ui.autoRefresh);
  announce(ui.autoRefresh ? 'Auto refresh on.' : 'Auto refresh off.');
}

// Move focus to the page on navigation so keyboard and screen-reader users
// start at the new content, as a full page load would. The first navigation
// is the page load itself: focus stays at the top, so Tab reaches the skip
// link first.
const stopFocusing = router.afterEach(async (to, from, failure) => {
  if (!failure) menuOpen.value = false;
  if (failure || from === START_LOCATION || to.fullPath === from.fullPath) return;
  await nextTick();
  main.value?.focus({ preventScroll: true });
});
onBeforeUnmount(stopFocusing);
</script>

<template>
  <a class="skip-link" href="#main-content">Skip to main content</a>
  <div v-if="environment" class="env-banner" :class="`env-banner--${environment.color}`" role="note">
    Environment: <strong>{{ environment.name }}</strong>
  </div>
  <div class="shell" :class="{ 'shell--signed-out': !signedIn }">
    <header class="topbar">
      <RouterLink to="/" class="brand" aria-label="Waterline home">
        <svg class="brand__logo" viewBox="0 0 30 30" aria-hidden="true">
          <path d="M5.26 26.41A15 15 0 1 1 15 30a14.94 14.94 0 0 1-9.74-3.59zM4.04 15.92C5.7 14.46 6.87 12.5 10 12.5c5 0 5 5 10 5 3.13 0 4.3-1.96 5.96-3.42A11 11 0 0 0 4 15c0 .31.01.62.04.92z" />
        </svg>
        <span class="brand__name">Waterline</span>
      </RouterLink>
      <button
        v-if="signedIn"
        type="button"
        class="button button--small topbar__menu"
        aria-controls="main-menu"
        :aria-expanded="menuOpen ? 'true' : 'false'"
        @click="menuOpen = !menuOpen"
      >
        Menu
      </button>
      <div class="topbar__actions" :class="{ 'is-open': menuOpen || !signedIn }">
        <template v-if="signedIn && doc">
          <div class="topbar__field">
            <label for="namespace-select">Namespace</label>
            <select
              v-if="!doc.namespace.fixed && session.state.namespaces.length > 1"
              id="namespace-select"
              v-model="namespaceModel"
            >
              <option v-for="name in session.state.namespaces" :key="name" :value="name">{{ name }}</option>
            </select>
            <output v-else id="namespace-select" class="topbar__value">{{ session.state.namespace }}</output>
          </div>
          <button type="button" class="button button--small" :aria-pressed="ui.autoRefresh ? 'true' : 'false'" @click="toggleAutoRefresh">
            Auto refresh
          </button>
        </template>
        <button type="button" class="button button--small" :aria-pressed="ui.theme === 'dark' ? 'true' : 'false'" @click="toggleTheme">
          Dark theme
        </button>
        <template v-if="signedIn && doc">
          <span class="topbar__principal" :title="subject">
            <span class="visually-hidden">Signed in as</span> {{ subject }}
            <span class="muted">({{ roleText }})</span>
          </span>
          <button type="button" class="button button--small" @click="signOut">Sign out</button>
        </template>
      </div>
    </header>

    <nav v-if="signedIn" id="main-menu" class="sidebar" :class="{ 'is-open': menuOpen }" aria-label="Waterline">
      <template v-if="navOverview.length">
        <h2 class="sidebar__label">Overview</h2>
        <ul class="sidebar__list">
          <li v-for="item in navOverview" :key="item.to">
            <RouterLink :to="item.to" class="sidebar__link" active-class="is-active">{{ item.label }}</RouterLink>
          </li>
        </ul>
      </template>
      <template v-if="navRuns.length">
        <h2 class="sidebar__label">Runs</h2>
        <ul class="sidebar__list">
          <li v-for="item in navRuns" :key="item.to">
            <RouterLink :to="item.to" class="sidebar__link" active-class="is-active">{{ item.label }}</RouterLink>
          </li>
        </ul>
      </template>
    </nav>

    <main id="main-content" ref="main" class="main" tabindex="-1">
      <div v-if="session.state.status === 'unavailable'" class="notice notice--bad" role="alert">
        <p><strong>The Server session could not be read.</strong> {{ session.state.error }}</p>
        <button type="button" class="button button--small" @click="session.load()">Retry</button>
      </div>
      <RouterView v-slot="{ Component, route: current }">
        <div
          v-if="current.meta.capability && signedIn && !session.can(current.meta.capability)"
          class="notice notice--warn"
          role="status"
        >
          <h1>{{ current.meta.title }}</h1>
          <p>This session's role cannot open this page. Sign in with a token whose role allows it.</p>
        </div>
        <component :is="Component" v-else :key="`${session.state.namespace}:${current.path}`" />
      </RouterView>
    </main>
  </div>
  <div class="visually-hidden" aria-live="polite" aria-atomic="true">{{ ui.liveMessage }}</div>
</template>
