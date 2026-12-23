import { describe, expect, it } from 'vitest';
import { flushPromises, mount } from '@vue/test-utils';
import { createMemoryHistory } from 'vue-router';
import App from '@/App.vue';
import { APP_CONTEXT, type AppContext } from '@/lib/context';
import { createAppRouter } from '@/router';
import { axeViolations, createTestContext, json, sessionDocument } from './helpers';

function respond(capabilities: Record<string, boolean> = {}) {
  return (request: { url: string; method: string }) => {
    const url = new URL(request.url, 'https://ui.test');
    if (url.pathname === '/waterline/session') return json(200, sessionDocument({ capabilities: { read_workflows: true, ...capabilities } }));
    if (url.pathname.endsWith('/cluster/info')) return json(200, { version: '1', capabilities: {} });
    if (url.pathname.endsWith('/namespaces')) return json(200, { namespaces: [{ name: 'default' }, { name: 'billing' }] });
    if (url.pathname.endsWith('/search-attributes')) return json(200, { system_attributes: {}, custom_attributes: {} });
    if (url.pathname.endsWith('/workflows')) {
      return json(200, {
        workflows: [
          { workflow_id: 'order-1', run_id: 'run-1', workflow_type: 'Order', status: 'running', start_time: '2026-12-11T10:00:00Z', close_time: null, task_queue: 'default' },
        ],
        next_page_token: 'next',
      });
    }
    return json(404, { reason: 'not_found' });
  };
}

async function mountAt(path: string, capabilities: Record<string, boolean> = {}) {
  const { context, requests } = createTestContext(respond(capabilities));
  const router = createAppRouter('/waterline/', context.session, createMemoryHistory('/waterline/'));
  await router.push(path);
  await router.isReady();
  const wrapper = mount(App, { global: { plugins: [router], provide: { [APP_CONTEXT as symbol]: context } }, attachTo: document.body });
  await flushPromises();
  return { wrapper, router, requests };
}

describe('app shell', () => {
  it('renders landmarks, a skip link and the runs list without axe violations', async () => {
    const { wrapper, requests } = await mountAt('/workflows');
    expect(wrapper.find('a[href="#main-content"]').exists()).toBe(true);
    expect(wrapper.find('header').exists()).toBe(true);
    expect(wrapper.find('nav[aria-label="Waterline"]').exists()).toBe(true);
    expect(wrapper.find('main#main-content').exists()).toBe(true);
    expect(wrapper.find('[aria-live="polite"]').exists()).toBe(true);
    expect(wrapper.text()).toContain('order-1');
    // Every list request is bounded.
    const list = requests.find((request) => new URL(request.url, 'https://ui.test').pathname.endsWith('/workflows'));
    expect(new URL(list!.url, 'https://ui.test').searchParams.get('page_size')).toBe('50');
    expect(wrapper.html()).not.toMatch(/\sstyle=/);
    expect(await axeViolations(document.body)).toEqual([]);
    wrapper.unmount();
  });

  it('leaves focus at the top on load and moves it to the page on navigation', async () => {
    const { wrapper, router } = await mountAt('/workflows');
    // The page load keeps focus at the top, so Tab reaches the skip link first.
    expect(document.activeElement?.id).not.toBe('main-content');
    await router.push('/failed');
    await flushPromises();
    expect(document.activeElement?.id).toBe('main-content');
    wrapper.unmount();
  });

  it('hides navigation the session cannot use', async () => {
    const { wrapper } = await mountAt('/workflows', { read_dashboard: false, read_workers: false, read_service_catalog: false });
    const nav = wrapper.get('nav[aria-label="Waterline"]').text();
    expect(nav).toContain('All runs');
    expect(nav).not.toContain('Dashboard');
    expect(nav).not.toContain('Service catalog');
    wrapper.unmount();
  });

  it('sends a signed-out visitor to sign-in with a redirect back', async () => {
    const { context } = createTestContext(() => json(401, { reason: 'session_required' }));
    const router = createAppRouter('/waterline/', context.session, createMemoryHistory('/waterline/'));
    await router.push('/failed');
    expect(router.currentRoute.value.name).toBe('sign-in');
    expect(router.currentRoute.value.query.redirect).toBe('/failed');
  });

  describe('says that a session ended only to someone who had one', () => {
    const notice = 'Your session ended';
    const signedOut = () => json(401, { reason: 'session_required' });

    async function openSignIn(context: AppContext) {
      const router = createAppRouter('/waterline/', context.session, createMemoryHistory('/waterline/'));
      await router.push('/failed');
      const wrapper = mount(App, { global: { plugins: [router], provide: { [APP_CONTEXT as symbol]: context } } });
      await flushPromises();
      const text = wrapper.text();
      wrapper.unmount();
      expect(text).toContain('Sign in to Waterline');
      return text;
    }

    it('not on a first visit', async () => {
      expect(await openSignIn(createTestContext(signedOut).context)).not.toContain(notice);
    });

    it('while the page is open, also when several requests are refused', async () => {
      let open = true;
      const { context } = createTestContext((request) => (open ? respond()(request) : signedOut()));
      await context.session.load();
      open = false;
      await Promise.allSettled([context.api.namespaces(), context.api.clusterInfo()]);
      expect(await openSignIn(context)).toContain(notice);
    });

    it('not after signing out', async () => {
      let open = true;
      const { context } = createTestContext((request) => (open ? respond()(request) : signedOut()));
      await context.session.load();
      open = false;
      await context.session.signOut().catch(() => undefined);
      expect(await openSignIn(context)).not.toContain(notice);
    });
  });
});
