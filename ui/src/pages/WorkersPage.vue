<script setup lang="ts">
import { computed, onMounted, ref, watch } from 'vue';
import ConfirmDialog from '@/components/ConfirmDialog.vue';
import CursorPager from '@/components/CursorPager.vue';
import JsonTree from '@/components/JsonTree.vue';
import LoadState from '@/components/LoadState.vue';
import PanelSection from '@/components/PanelSection.vue';
import StatusBadge from '@/components/StatusBadge.vue';
import TableRegion from '@/components/TableRegion.vue';
import TimeText from '@/components/TimeText.vue';
import { PAGE_SIZE } from '@/api/endpoints';
import type { Json, SystemHealth, TaskQueueList, TaskQueueView, WorkerList } from '@/api/types';
import { useApp } from '@/lib/context';
import { useCursorPager, usePolling, useResource } from '@/lib/composables';
import { formatNumber, humanize } from '@/lib/format';
import { readPref, writePref } from '@/lib/storage';

/** Who is working, what is waiting, and whether the Server is healthy. */
const { api, session, announce } = useApp();

const probes = useResource(async (signal) => {
  const [health, ready] = await Promise.allSettled([api.health({ signal }), api.ready({ signal })]);
  return {
    health: health.status === 'fulfilled' ? health.value.status : 'unavailable',
    ready: ready.status === 'fulfilled' ? ready.value.status : 'not ready',
  };
});

const canHealth = computed(() => session.can('read_system_health'));
const health = useResource<SystemHealth>((signal) => api.systemHealth({ signal }));

const checks = computed(() => health.data.value?.health.checks ?? []);
const failing = computed(() => checks.value.filter((check) => check.status !== 'ok'));

const view = ref(readPref('workers-view', { workerStatus: '', showStale: true }));
const workerStatus = ref(view.value.workerStatus);
const queueFilter = ref('');
const appliedQueue = ref('');
const workerPager = useCursorPager();
const workers = useResource<WorkerList>((signal) =>
  api.workers({ status: workerStatus.value || null, task_queue: appliedQueue.value || null, next_page_token: workerPager.token.value }, { signal }),
);

const queuePager = useCursorPager();
const queues = useResource<TaskQueueList>((signal) => api.taskQueues(queuePager.token.value, { signal }));
// Until the Server pages task queues (gap G11), show at most one page's worth.
const queueRows = computed(() => (queues.data.value?.task_queues ?? []).slice(0, PAGE_SIZE.taskQueues));
const queueOverflow = computed(() => (queues.data.value?.task_queues.length ?? 0) - queueRows.value.length);

function loadAll(quiet = false): void {
  void probes.load({ quiet });
  if (canHealth.value) void health.load({ quiet });
  void workers.load({ quiet });
  void queues.load({ quiet });
}

onMounted(() => loadAll());
usePolling(() => loadAll(true), 10000, () => workerPager.pageNumber.value === 1 && queuePager.pageNumber.value === 1);

watch(workerStatus, (status) => {
  view.value = { ...view.value, workerStatus: status };
  writePref('workers-view', view.value);
  workerPager.reset();
  void workers.load();
});

function applyQueueFilter(): void {
  appliedQueue.value = queueFilter.value.trim();
  workerPager.reset();
  void workers.load();
}

function workerPage(direction: 'next' | 'previous'): void {
  if (direction === 'next' && workers.data.value?.next_page_token) workerPager.next(workers.data.value.next_page_token);
  if (direction === 'previous') workerPager.previous();
  void workers.load();
}

function queuePage(direction: 'next' | 'previous'): void {
  if (direction === 'next' && queues.data.value?.next_page_token) queuePager.next(queues.data.value.next_page_token);
  if (direction === 'previous') queuePager.previous();
  void queues.load();
}

const canPause = computed(() => session.can('pause_activity_dispatch') && session.serverHas('task_queue_activity_dispatch_pause'));
const dispatchTarget = ref<{ queue: string; action: 'pause' | 'resume' } | null>(null);

async function runDispatch(reason: string | null): Promise<void> {
  const target = dispatchTarget.value;
  if (!target) return;
  if (target.action === 'pause') await api.pauseActivityDispatch(target.queue, reason);
  else await api.resumeActivityDispatch(target.queue);
}

function dispatchDone(): void {
  const target = dispatchTarget.value;
  dispatchTarget.value = null;
  if (target) announce(`Activity dispatch ${target.action === 'pause' ? 'paused' : 'resumed'} on ${target.queue}.`);
  void queues.load({ quiet: true });
}

function queueStats(queue: TaskQueueView) {
  const stats = queue.stats ?? {};
  return [
    { label: 'Workers', value: stats.pollers?.active_count ?? null },
    { label: 'Tasks waiting', value: stats.approximate_backlog_count ?? null },
    { label: 'Added in the last minute', value: stats.tasks_added_last_minute ?? null },
    { label: 'Handed out in the last minute', value: stats.tasks_dispatched_last_minute ?? null },
  ];
}

function typeList(value: Json | undefined): string {
  if (Array.isArray(value)) return value.length ? value.map(String).join(', ') : 'None';
  if (value && typeof value === 'object') return Object.keys(value).join(', ') || 'None';
  return 'Not reported';
}
</script>

<template>
  <div class="page">
    <header class="page__header">
      <h1>Workers and queues</h1>
      <div class="page__actions">
        <button type="button" class="button button--small" @click="loadAll()">Refresh</button>
      </div>
    </header>

    <PanelSection title="Workers">
      <template #actions>
        <form class="button-row" @submit.prevent="applyQueueFilter">
          <div class="field field--inline">
            <label for="worker-status">Status</label>
            <select id="worker-status" v-model="workerStatus">
              <option value="">All</option>
              <option value="active">Active</option>
              <option value="stale">Stale</option>
            </select>
          </div>
          <div class="field field--inline">
            <label for="worker-queue">Task queue</label>
            <input id="worker-queue" v-model="queueFilter" type="text" autocomplete="off" />
          </div>
          <button type="submit" class="button button--small">Filter</button>
        </form>
      </template>
      <LoadState
        :loading="workers.loading.value"
        :error="workers.error.value"
        :has-data="!!workers.data.value"
        :empty="(workers.data.value?.workers.length ?? 0) === 0"
        :empty-text="workerStatus || appliedQueue ? 'No workers match.' : 'No worker is connected to this Server.'"
        what="workers"
        @retry="workers.load()"
      >
        <p v-if="workers.data.value?.stale_after_seconds" class="muted small">
          A worker is stale after {{ workers.data.value.stale_after_seconds }} seconds without a heartbeat.
        </p>
        <TableRegion label="Workers">
          <table class="table">
            <thead>
              <tr>
                <th scope="col">Worker</th>
                <th scope="col">Task queue</th>
                <th scope="col">Runtime</th>
                <th scope="col">Build ID</th>
                <th scope="col">Status</th>
                <th scope="col">Last heartbeat</th>
                <th scope="col" class="numeric">Workflow slots free</th>
                <th scope="col" class="numeric">Activity slots free</th>
                <th scope="col">Supported types</th>
              </tr>
            </thead>
            <tbody>
              <tr v-for="worker in workers.data.value?.workers ?? []" :key="worker.worker_id">
                <th scope="row" class="mono">{{ worker.worker_id }}</th>
                <td class="mono">{{ worker.task_queue }}</td>
                <td>
                  {{ worker.runtime }} {{ worker.sdk_version ?? '' }}
                  <div v-if="worker.runtime_detail" class="muted small">{{ worker.runtime_detail }}</div>
                </td>
                <td class="mono">{{ worker.build_id ?? '–' }}</td>
                <td><StatusBadge :status="worker.status" /></td>
                <td><TimeText :value="worker.last_heartbeat_at" /></td>
                <td class="numeric">{{ formatNumber(worker.task_slots?.workflow_available ?? null) }} / {{ formatNumber(worker.max_concurrent_workflow_tasks) }}</td>
                <td class="numeric">{{ formatNumber(worker.task_slots?.activity_available ?? null) }} / {{ formatNumber(worker.max_concurrent_activity_tasks) }}</td>
                <td>
                  <details>
                    <summary>Types and process</summary>
                    <p><strong>Workflows:</strong> {{ typeList(worker.supported_workflow_types) }}</p>
                    <p><strong>Activities:</strong> {{ typeList(worker.supported_activity_types) }}</p>
                    <JsonTree v-if="worker.process_metrics" :value="worker.process_metrics" label="process_metrics" />
                  </details>
                </td>
              </tr>
            </tbody>
          </table>
        </TableRegion>
      </LoadState>
      <CursorPager
        label="Worker pages"
        :page-number="workerPager.pageNumber.value"
        :has-previous="workerPager.hasPrevious.value"
        :has-next="!!workers.data.value?.next_page_token"
        :disabled="workers.loading.value"
        @previous="workerPage('previous')"
        @next="workerPage('next')"
      />
    </PanelSection>

    <PanelSection title="Task queues">
      <LoadState
        :loading="queues.loading.value"
        :error="queues.error.value"
        :has-data="!!queues.data.value"
        :empty="queueRows.length === 0"
        empty-text="No task queues in this namespace."
        what="task queues"
        @retry="queues.load()"
      >
        <p v-if="queueOverflow > 0" class="notice notice--info">
          Showing the first {{ queueRows.length }} task queues. This Server returned {{ queueOverflow }} more in one response because it does not page task queues yet.
        </p>
        <div class="grid grid--cards">
          <section v-for="queue in queueRows" :key="queue.name" class="panel" :aria-label="`Task queue ${queue.name}`">
            <header class="panel__header">
              <h3 class="panel__title mono">{{ queue.name }}</h3>
              <span v-if="queue.stats?.pollers?.active_count === 0 && queue.stats.approximate_backlog_count" class="badge badge--bad">No worker</span>
              <span v-else-if="queue.repair?.needs_attention" class="badge badge--warn">Needs repair</span>
            </header>
            <div class="panel__body">
              <dl class="queue-card__stats details-list">
                <template v-for="stat in queueStats(queue)" :key="stat.label">
                  <dt>{{ stat.label }}</dt>
                  <dd class="numeric">{{ stat.value === null ? '–' : formatNumber(stat.value) }}</dd>
                </template>
              </dl>
              <div v-if="queue.activity_dispatch" class="stack">
                <p v-if="queue.activity_dispatch.paused">
                  Activity dispatch <StatusBadge status="paused" />
                  <span class="muted">since <TimeText :value="queue.activity_dispatch.paused_at" /></span>
                </p>
                <p v-if="queue.activity_dispatch.reason" class="muted">Reason: {{ queue.activity_dispatch.reason }}</p>
                <div v-if="canPause">
                  <button
                    v-if="!queue.activity_dispatch.paused"
                    type="button"
                    class="button button--small"
                    @click="dispatchTarget = { queue: queue.name, action: 'pause' }"
                  >
                    Pause activity dispatch<span class="visually-hidden"> on {{ queue.name }}</span>
                  </button>
                  <button
                    v-else
                    type="button"
                    class="button button--small"
                    @click="dispatchTarget = { queue: queue.name, action: 'resume' }"
                  >
                    Resume activity dispatch<span class="visually-hidden"> on {{ queue.name }}</span>
                  </button>
                </div>
              </div>
              <details>
                <summary>Details</summary>
                <JsonTree :value="queue.stats?.type_coverage ?? null" label="type_coverage" />
                <JsonTree :value="queue.admission ?? null" label="admission" />
              </details>
            </div>
          </section>
        </div>
      </LoadState>
      <CursorPager
        v-if="queuePager.hasPrevious.value || queues.data.value?.next_page_token"
        label="Task queue pages"
        :page-number="queuePager.pageNumber.value"
        :has-previous="queuePager.hasPrevious.value"
        :has-next="!!queues.data.value?.next_page_token"
        :disabled="queues.loading.value"
        @previous="queuePage('previous')"
        @next="queuePage('next')"
      />
    </PanelSection>

    <PanelSection title="Server">
      <LoadState :loading="probes.loading.value" :error="probes.error.value" :has-data="!!probes.data.value" what="Server probes" @retry="probes.load()">
        <dl v-if="probes.data.value" class="details-list">
          <dt>Health probe</dt>
          <dd><StatusBadge :status="probes.data.value.health" /></dd>
          <dt>Readiness probe</dt>
          <dd><StatusBadge :status="probes.data.value.ready === 'serving' || probes.data.value.ready === 'ready' ? 'ok' : probes.data.value.ready" :label="humanize(probes.data.value.ready)" /></dd>
          <dt>Server version</dt>
          <dd>{{ session.state.cluster?.version ?? session.state.document?.server.version ?? 'Not reported' }}</dd>
        </dl>
      </LoadState>
    </PanelSection>

    <PanelSection v-if="canHealth" title="Health checks">
      <LoadState :loading="health.loading.value" :error="health.error.value" :has-data="!!health.data.value" what="health checks" @retry="health.load()">
        <template v-if="health.data.value">
          <p v-if="failing.length === 0">All {{ checks.length }} checks passed.</p>
          <ul v-else class="stack">
            <li v-for="check in failing" :key="check.name">
              <StatusBadge :status="check.status" /> <strong>{{ humanize(check.name) }}:</strong> {{ check.message }}
            </li>
          </ul>
          <details>
            <summary>All {{ checks.length }} checks</summary>
            <TableRegion label="Health checks">
              <table class="table">
                <thead>
                  <tr><th scope="col">Check</th><th scope="col">Status</th><th scope="col">Message</th></tr>
                </thead>
                <tbody>
                  <tr v-for="check in checks" :key="check.name">
                    <th scope="row">{{ humanize(check.name) }}</th>
                    <td><StatusBadge :status="check.status" /></td>
                    <td>
                      {{ check.message }}
                      <details v-if="check.data">
                        <summary>Details</summary>
                        <JsonTree :value="check.data" />
                      </details>
                    </td>
                  </tr>
                </tbody>
              </table>
            </TableRegion>
          </details>
        </template>
      </LoadState>
    </PanelSection>
    <p v-else class="notice notice--info">This session's role cannot read the health snapshot. Worker and queue details are below.</p>

    <ConfirmDialog
      :open="dispatchTarget !== null"
      :title="dispatchTarget?.action === 'pause' ? 'Pause activity dispatch?' : 'Resume activity dispatch?'"
      :message="
        dispatchTarget?.action === 'pause'
          ? `Workers polling ${dispatchTarget?.queue} stop receiving activity tasks until dispatch resumes. Running activities continue, and workflow tasks are still dispatched.`
          : `Workers polling ${dispatchTarget?.queue} receive activity tasks again.`
      "
      :confirm-label="dispatchTarget?.action === 'pause' ? 'Pause dispatch' : 'Resume dispatch'"
      :tone="dispatchTarget?.action === 'pause' ? 'warning' : 'primary'"
      :reason-label="dispatchTarget?.action === 'pause' ? 'Reason' : null"
      :reason-max-length="1000"
      :action="runDispatch"
      @close="dispatchTarget = null"
      @done="dispatchDone"
    />
  </div>
</template>
