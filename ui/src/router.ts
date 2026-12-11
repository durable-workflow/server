import { type RouteRecordRaw, type Router, type RouterHistory, createRouter, createWebHistory } from 'vue-router';
import type { CapabilityName } from '@/api/session-types';
import type { SessionStore } from '@/lib/session';

declare module 'vue-router' {
  interface RouteMeta {
    title?: string;
    public?: boolean;
    capability?: CapabilityName;
  }
}

const BUCKETS = 'running|completed|failed|cancelled|terminated';

/**
 * Route paths keep Waterline's (`/dashboard`, `/workers`, `/schedules`,
 * `/services`, `/version-usage`, `/flows/instances/:id[/runs/:run]`,
 * `/:bucket`, `/:bucket/:flowId`) so existing bookmarks still open.
 */
export const routes: RouteRecordRaw[] = [
  { path: '/', name: 'home', component: { render: () => null } },
  { path: '/sign-in', name: 'sign-in', component: () => import('@/pages/SignInPage.vue'), meta: { title: 'Sign in', public: true } },
  { path: '/dashboard', name: 'dashboard', component: () => import('@/pages/DashboardPage.vue'), meta: { title: 'Dashboard', capability: 'read_dashboard' } },
  { path: '/workers', name: 'workers', component: () => import('@/pages/WorkersPage.vue'), meta: { title: 'Workers and queues', capability: 'read_workers' } },
  { path: '/schedules', name: 'schedules', component: () => import('@/pages/SchedulesPage.vue'), meta: { title: 'Schedules', capability: 'read_workflows' } },
  { path: '/schedules/:scheduleId', name: 'schedule', component: () => import('@/pages/ScheduleDetailPage.vue'), meta: { title: 'Schedule', capability: 'read_workflows' } },
  { path: '/services', name: 'services', component: () => import('@/pages/ServicesPage.vue'), meta: { title: 'Service catalog', capability: 'read_service_catalog' } },
  { path: '/version-usage', name: 'version-usage', component: () => import('@/pages/VersionUsagePage.vue'), meta: { title: 'Version usage', capability: 'read_version_usage' } },
  { path: '/workflows', name: 'workflows', component: () => import('@/pages/WorkflowListPage.vue'), meta: { title: 'All runs', capability: 'read_workflows' } },
  { path: '/flows/instances/:instanceId', name: 'run', component: () => import('@/pages/RunDetailPage.vue'), meta: { title: 'Workflow run', capability: 'read_workflows' } },
  { path: '/flows/instances/:instanceId/runs/:runId', name: 'run-selected', component: () => import('@/pages/RunDetailPage.vue'), meta: { title: 'Workflow run', capability: 'read_workflows' } },
  { path: `/:bucket(${BUCKETS})`, name: 'bucket', component: () => import('@/pages/WorkflowListPage.vue'), meta: { title: 'Runs', capability: 'read_workflows' } },
  { path: `/:bucket(${BUCKETS})/:flowId`, redirect: (to) => ({ name: 'run', params: { instanceId: String(to.params.flowId) } }) },
  { path: '/:pathMatch(.*)*', name: 'not-found', component: () => import('@/pages/NotFoundPage.vue'), meta: { title: 'Page not found' } },
];

export function createAppRouter(basePath: string, session: SessionStore, history: RouterHistory = createWebHistory(basePath)): Router {
  const router = createRouter({
    history,
    routes,
    scrollBehavior: (_to, _from, saved) => saved ?? { top: 0 },
  });

  router.beforeEach(async (to) => {
    if (session.state.status === 'unknown') await session.load();
    const status = session.state.status;

    if (to.meta.public) {
      if (status === 'signed-in' && to.name === 'sign-in') {
        const redirect = typeof to.query.redirect === 'string' && to.query.redirect.startsWith('/') && !to.query.redirect.startsWith('//') ? to.query.redirect : '/';
        return redirect;
      }
      return true;
    }

    if (status === 'signed-out') {
      return { name: 'sign-in', query: to.fullPath !== '/' ? { redirect: to.fullPath } : {} };
    }

    if (to.name === 'home' && status === 'signed-in') {
      return session.can('read_dashboard') ? { name: 'dashboard' } : { name: 'workflows' };
    }

    return true;
  });

  router.afterEach((to) => {
    if (typeof document !== 'undefined') {
      document.title = to.meta.title ? `${to.meta.title} · Waterline` : 'Waterline';
    }
  });

  return router;
}
