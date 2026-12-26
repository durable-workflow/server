import { flushPromises, mount } from '@vue/test-utils';
import { describe, expect, it } from 'vitest';
import { createMemoryHistory } from 'vue-router';
import App from '@/App.vue';
import { APP_CONTEXT } from '@/lib/context';
import { createAppRouter } from '@/router';
import { axeViolations, createTestContext, json, sessionDocument } from './helpers';

const operator = { read_workflows: true, read_dashboard: true, read_workers: true, read_system_health: true };

async function open(path: string, answers: Record<string, unknown>) {
  const { context } = createTestContext((request) => {
    const url = new URL(request.url, 'https://ui.test');
    if (url.pathname === '/waterline/session') return json(200, sessionDocument({ capabilities: operator }));
    const answer = Object.entries(answers).find(([suffix]) => url.pathname.endsWith(suffix));
    if (answer) return json(200, answer[1]);
    if (url.pathname.endsWith('/cluster/info')) return json(200, { version: '1', capabilities: {} });
    if (url.pathname.endsWith('/namespaces')) return json(200, { namespaces: [{ name: 'default' }] });
    if (url.pathname.endsWith('/search-attributes')) return json(200, { system_attributes: {}, custom_attributes: {} });
    return json(404, { reason: 'not_found' });
  });
  const router = createAppRouter('/waterline/', context.session, createMemoryHistory('/waterline/'));
  await router.push(path);
  await router.isReady();
  const wrapper = mount(App, { global: { plugins: [router], provide: { [APP_CONTEXT as symbol]: context } }, attachTo: document.body });
  await flushPromises();
  return wrapper;
}

const dashboard = (metrics: Record<string, unknown>) => ({
  '/system/operator-dashboard/bounded': {
    namespace: 'default',
    dashboard: {
      flows: 6,
      workflow_type_health: [{ workflow_type: 'order', total_runs: 6, pass_rate: 0, status_breakdown: { completed: 0, failed: 0 } }],
      operator_metrics: metrics,
    },
  },
});

describe('dashboard', () => {
  it('says when tasks wait and no worker is connected', async () => {
    const wrapper = await open('/dashboard', dashboard({ backlog: { runnable_tasks: 3 }, workers: { active_workers: 0 } }));
    expect(wrapper.text()).toMatch(/Tasks waiting while no worker is connected\s*3/);
    expect(await axeViolations(document.body)).toEqual([]);
    wrapper.unmount();
  });

  it('shows no success rate while every run is open, and no problem that is zero', async () => {
    const wrapper = await open('/dashboard', dashboard({ backlog: { runnable_tasks: 3 }, workers: { active_workers: 1 }, runs: { repair_needed: 0 } }));
    expect(wrapper.text()).toContain('Nothing needs your attention.');
    expect(wrapper.text()).not.toContain('0.0%');
    wrapper.unmount();
  });
});

describe('run list', () => {
  it('says how to begin when there are no runs', async () => {
    const wrapper = await open('/workflows', { '/workflows': { workflows: [], next_page_token: null } });
    expect(wrapper.text()).toContain('No runs yet. Start a workflow from your code or with dw workflow:start.');
    expect(wrapper.find('main table').exists()).toBe(false);
    expect(await axeViolations(document.body)).toEqual([]);
    wrapper.unmount();
  });
});

describe('workers page', () => {
  it('names a queue whose tasks have no worker', async () => {
    const wrapper = await open('/workers', {
      '/workers': { workers: [], next_page_token: null },
      '/task-queues': { task_queues: [{ name: 'orders', stats: { approximate_backlog_count: 3, pollers: { active_count: 0 } } }] },
      '/system/health': { health: { status: 'warning', checks: [{ name: 'task_transport', status: 'warning', message: 'Tasks wait.' }, { name: 'scheduler_role', status: 'ok' }] } },
    });
    expect(wrapper.get('[aria-label="Task queue orders"]').text()).toContain('No worker');
    expect(wrapper.text()).toContain('No worker is connected to this Server.');
    expect(wrapper.text()).toMatch(/Task transport: Tasks wait\./);
    wrapper.unmount();
  });
});

describe('run page', () => {
  it('says why a run was cancelled, beside a cleanup that took too long', async () => {
    const run = {
      workflow_id: 'order-1', run_id: 'RUN', workflow_type: 'order', namespace: 'default', task_queue: 'orders',
      status: 'cancelled', status_bucket: 'failed', is_current_run: true, is_terminal: true,
      closed_reason: 'cleanup_timed_out', stop_reason: 'The customer changed their mind',
      started_at: '2026-12-23T12:00:00Z', closed_at: '2026-12-23T12:10:00Z',
    };
    const wrapper = await open('/flows/instances/order-1', { '/workflows/order-1': run });
    expect(wrapper.text()).toContain('Cleanup timed out');
    expect(wrapper.text()).toContain('Reason: The customer changed their mind');
    wrapper.unmount();
  });

  it('says which error ended the cleanup of a cancelled run', async () => {
    const run = {
      workflow_id: 'order-1', run_id: 'RUN', workflow_type: 'order', namespace: 'default', task_queue: 'orders',
      status: 'cancelled', status_bucket: 'failed', is_current_run: true, is_terminal: true,
      closed_reason: 'cleanup_failed', cleanup_failure: { type: 'CardError', message: 'declined', activity_type: 'refund' }, cleanup_steps: 0,
      started_at: '2026-12-23T12:00:00Z', closed_at: '2026-12-23T12:10:00Z',
    };
    const wrapper = await open('/flows/instances/order-1', { '/workflows/order-1': run });
    expect(wrapper.text()).toContain('Cleanup failed');
    expect(wrapper.text()).toMatch(/The cleanup failed in refund:\s*CardError: declined/);
    expect(wrapper.text()).toMatch(/Steps after the cancellation:\s*0/);
    wrapper.unmount();
  });
});
