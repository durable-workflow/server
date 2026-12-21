import { describe, expect, it, vi } from 'vitest';
import { defineComponent, h, nextTick, ref } from 'vue';
import { flushPromises, mount } from '@vue/test-utils';
import { createMemoryHistory, createRouter } from 'vue-router';
import AppDialog from '@/components/AppDialog.vue';
import ConfirmDialog from '@/components/ConfirmDialog.vue';
import JsonTree from '@/components/JsonTree.vue';
import TrendChart from '@/components/TrendChart.vue';
import { ApiError } from '@/api/client';
import { APP_CONTEXT } from '@/lib/context';
import SignInPage from '@/pages/SignInPage.vue';
import WorkersPage from '@/pages/WorkersPage.vue';
import { axeViolations, createTestContext, json, sessionDocument } from './helpers';

function press(element: Element, key: string, init: KeyboardEventInit = {}): void {
  element.dispatchEvent(new KeyboardEvent('keydown', { key, bubbles: true, cancelable: true, ...init }));
}

describe('JsonTree', () => {
  it('discloses nested values with buttons and labels protected payloads', async () => {
    const wrapper = mount(JsonTree, {
      props: { value: { order: { id: 7, items: ['a'] }, secret: { $type: 'protected' } }, expandDepth: 1 },
    });
    const nested = wrapper.findAll('button.json__toggle')[1]!;
    expect(nested.attributes('aria-expanded')).toBe('false');
    expect(wrapper.text()).toContain('Protected payload');
    await nested.trigger('click');
    expect(nested.attributes('aria-expanded')).toBe('true');
    expect(wrapper.text()).toContain('id:7');
  });

  it('renders large arrays in chunks', async () => {
    const wrapper = mount(JsonTree, { props: { value: Array.from({ length: 250 }, (_, index) => index) } });
    expect(wrapper.findAll('.json__leaf')).toHaveLength(100);
    await wrapper.find('li button.button').trigger('click');
    expect(wrapper.findAll('.json__leaf')).toHaveLength(200);
  });
});

describe('AppDialog', () => {
  const Host = defineComponent({
    setup() {
      const open = ref(false);
      const closed = vi.fn();
      return { open, closed };
    },
    render() {
      return h('div', [
        h('button', { id: 'opener', onClick: () => (this.open = true) }, 'Open'),
        h(
          AppDialog,
          { open: this.open, title: 'Edit things', onClose: () => { this.closed(); this.open = false; } },
          {
            default: () => h('input', { id: 'first', 'aria-label': 'First' }),
            actions: () => h('button', { id: 'last' }, 'Save'),
          },
        ),
      ]);
    },
  });

  it('moves focus in, traps Tab, closes on Escape and restores focus', async () => {
    const wrapper = mount(Host, { attachTo: document.body });
    const opener = wrapper.get('#opener').element as HTMLButtonElement;
    opener.focus();
    await wrapper.get('#opener').trigger('click');
    await flushPromises();
    await nextTick();
    const dialog = wrapper.get('dialog').element;
    expect(dialog.hasAttribute('open')).toBe(true);
    expect(dialog.getAttribute('aria-labelledby')).toBe(wrapper.get('h2').attributes('id'));
    expect(document.activeElement?.id).toBe('first');

    // Tab wraps from the last control to the first (the close button) and back.
    const close = wrapper.get('button[aria-label="Close dialog"]').element;
    (wrapper.get('#last').element as HTMLElement).focus();
    press(document.activeElement!, 'Tab');
    expect(document.activeElement).toBe(close);
    press(document.activeElement!, 'Tab', { shiftKey: true });
    expect(document.activeElement?.id).toBe('last');

    press(document.activeElement!, 'Escape');
    await flushPromises();
    expect((wrapper.vm as unknown as { closed: ReturnType<typeof vi.fn> }).closed).toHaveBeenCalledTimes(1);
    expect(dialog.hasAttribute('open')).toBe(false);
    expect(document.activeElement).toBe(opener);
    expect(await axeViolations(wrapper.element)).toEqual([]);
    wrapper.unmount();
  });
});

describe('ConfirmDialog', () => {
  it('passes the trimmed reason to the action and reports done', async () => {
    const action = vi.fn(async () => undefined);
    const wrapper = mount(ConfirmDialog, {
      props: { open: false, title: 'Cancel run?', message: 'This closes the run.', confirmLabel: 'Cancel run', reasonLabel: 'Reason', action },
      attachTo: document.body,
    });
    await wrapper.setProps({ open: true });
    await flushPromises();
    await wrapper.get('textarea').setValue('  customer asked  ');
    await wrapper.get('form').trigger('submit');
    await flushPromises();
    expect(action).toHaveBeenCalledWith('customer asked');
    expect(wrapper.emitted('done')).toHaveLength(1);
    expect(await axeViolations(wrapper.element.parentElement ?? document.body)).toEqual([]);
    wrapper.unmount();
  });

  it('says the outcome is unknown when a command got no answer', async () => {
    const action = vi.fn(async () => {
      throw new ApiError({ kind: 'network', method: 'POST', path: '/api/workflows/a/terminate' });
    });
    const wrapper = mount(ConfirmDialog, {
      props: { open: false, title: 'Terminate run?', message: 'm', confirmLabel: 'Terminate run', action },
      attachTo: document.body,
    });
    await wrapper.setProps({ open: true });
    await flushPromises();
    await wrapper.get('form').trigger('submit');
    await flushPromises();
    expect(wrapper.get('[role="alert"]').text()).toContain('outcome is unknown');
    expect(wrapper.emitted('done')).toBeUndefined();
    wrapper.unmount();
  });
});

describe('TrendChart', () => {
  it('reads points with the keyboard and keeps a data table', async () => {
    const wrapper = mount(TrendChart, {
      props: {
        title: 'Runs per hour',
        labels: ['2026-12-11T08:00:00Z', '2026-12-11T09:00:00Z', '2026-12-11T10:00:00Z'],
        series: [
          { name: 'Completed', values: [4, 6, 9], slot: 1 },
          { name: 'Failed', values: [0, 1, 2], slot: 2 },
        ],
      },
      attachTo: document.body,
    });
    const svg = wrapper.get('svg');
    expect(svg.attributes('role')).toBe('img');
    await svg.trigger('keydown', { key: 'End' });
    expect(wrapper.text()).toContain('9 completed');
    await svg.trigger('keydown', { key: 'ArrowLeft' });
    expect(wrapper.get('[aria-live="polite"]').text()).toContain('6 completed, 1 failed');
    await svg.trigger('keydown', { key: 'Escape' });
    expect(wrapper.find('.chart__crosshair').exists()).toBe(false);
    expect(wrapper.findAll('table tbody tr')).toHaveLength(3);
    expect(wrapper.html()).not.toMatch(/\sstyle=/);
    expect(await axeViolations(wrapper.element)).toEqual([]);
    wrapper.unmount();
  });
});

describe('SignInPage', () => {
  it('posts the token once, clears the field and stores nothing', async () => {
    const setItem = vi.spyOn(Storage.prototype, 'setItem');
    const { context, requests } = createTestContext((request) => {
      if (request.url.endsWith('/session') && request.method === 'POST') return json(200, sessionDocument());
      return json(200, { namespaces: [], capabilities: {} });
    });
    const router = createRouter({
      history: createMemoryHistory(),
      routes: [
        { path: '/sign-in', name: 'sign-in', component: SignInPage },
        { path: '/:rest(.*)*', component: { render: () => h('p', 'home') } },
      ],
    });
    await router.push('/sign-in?redirect=//evil.test/');
    const wrapper = mount(SignInPage, { global: { plugins: [router], provide: { [APP_CONTEXT as symbol]: context } }, attachTo: document.body });

    const field = wrapper.get('input[type="password"]');
    expect(wrapper.get('label[for="sign-in-token"]').text()).toBe('Server token');
    await field.setValue('tok-123-secret');
    await wrapper.get('form').trigger('submit');
    expect((field.element as HTMLInputElement).value).toBe('');
    await flushPromises();

    const signIn = requests.find((request) => request.method === 'POST');
    expect(signIn?.url).toBe('/waterline/session');
    expect(signIn?.body).toMatchObject({ token: 'tok-123-secret', access: 'write' });
    expect(requests.filter((request) => JSON.stringify(request).includes('tok-123-secret'))).toHaveLength(1);
    expect(setItem).not.toHaveBeenCalled();
    expect(context.session.state.status).toBe('signed-in');
    // A protocol-relative redirect is not followed.
    expect(router.currentRoute.value.fullPath).toBe('/');
    wrapper.unmount();
  });

  it('explains a role that cannot use the UI and passes axe', async () => {
    const { context } = createTestContext(() => json(403, { reason: 'role_not_permitted_for_ui', message: 'Forbidden' }));
    const router = createRouter({ history: createMemoryHistory(), routes: [{ path: '/:rest(.*)*', name: 'sign-in', component: SignInPage }] });
    await router.push('/');
    const wrapper = mount(SignInPage, { global: { plugins: [router], provide: { [APP_CONTEXT as symbol]: context } }, attachTo: document.body });
    await wrapper.get('input[type="password"]').setValue('worker-token');
    await wrapper.get('form').trigger('submit');
    await flushPromises();
    expect(wrapper.get('[role="alert"]').text()).toContain("role cannot use Waterline");
    expect(await axeViolations(wrapper.element)).toEqual([]);
    wrapper.unmount();
  });
});

describe('WorkersPage', () => {
  it('shows a worker without an SDK and its runtime detail as plain text', async () => {
    const detail = 'bash 5.2 <img src=x onerror=alert(1)>';
    const listed = { namespace: 'default', task_queue: 'jobs', build_id: null, status: 'active', last_heartbeat_at: null, registered_at: null };
    const workers = [
      { ...listed, worker_id: 'shell-1', runtime: 'other', runtime_detail: detail, sdk_version: null },
      { ...listed, worker_id: 'go-1', runtime: 'go', runtime_detail: null, sdk_version: '1.20.1' },
    ];
    const { context } = createTestContext((request) => {
      const { pathname } = new URL(request.url, 'http://localhost');
      if (pathname.endsWith('/session')) return json(200, sessionDocument());
      if (pathname.endsWith('/workers')) return json(200, { workers, stale_after_seconds: 30, next_page_token: null });
      if (pathname.endsWith('/task-queues')) return json(200, { task_queues: [], next_page_token: null });
      return json(403, { reason: 'forbidden', message: 'Forbidden' });
    });
    await context.session.load();
    const router = createRouter({ history: createMemoryHistory(), routes: [{ path: '/:rest(.*)*', component: { template: '<div />' } }] });
    const wrapper = mount(WorkersPage, { global: { plugins: [router], provide: { [APP_CONTEXT as symbol]: context } }, attachTo: document.body });
    await flushPromises();
    const [shell, go] = wrapper.findAll('table tr').filter((row) => /shell-1|go-1/.test(row.text()));
    expect(shell!.text()).toContain('other');
    expect(shell!.text()).toContain(detail);
    expect(shell!.find('img').exists()).toBe(false);
    expect(go!.text()).toContain('go 1.20.1');
    wrapper.unmount();
  });
});
