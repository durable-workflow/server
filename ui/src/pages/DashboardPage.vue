<script setup lang="ts">
import { computed, onMounted, ref } from 'vue';
import { RouterLink } from 'vue-router';
import JsonTree from '@/components/JsonTree.vue';
import LoadState from '@/components/LoadState.vue';
import PanelSection from '@/components/PanelSection.vue';
import StatusBadge from '@/components/StatusBadge.vue';
import TableRegion from '@/components/TableRegion.vue';
import TimeText from '@/components/TimeText.vue';
import TrendChart, { type TrendSeries } from '@/components/TrendChart.vue';
import type { DashboardResponse, Json, JsonObject, WorkflowTypeHealth } from '@/api/types';
import { useApp } from '@/lib/context';
import { usePolling, useResource } from '@/lib/composables';
import { formatDuration, formatNumber, humanize, statusTone } from '@/lib/format';
import { readPref, writePref } from '@/lib/storage';

/** The Server's bounded operator dashboard, for all or chosen workflow types. */
const { api } = useApp();

const selectedTypes = ref<string[]>(readPref('dashboard-workflow-types', []));
const draftTypes = ref<string[]>([...selectedTypes.value]);
const knownTypes = ref<string[]>([]);

const dashboard = useResource<DashboardResponse>((signal) => api.dashboard(selectedTypes.value, { signal }));
const data = computed(() => dashboard.data.value?.dashboard ?? null);

async function load(options: { quiet?: boolean } = {}): Promise<void> {
  await dashboard.load(options);
  const types = (data.value?.workflow_type_health ?? []).map((row) => row.workflow_type).filter(Boolean);
  if (selectedTypes.value.length === 0) knownTypes.value = types;
  else knownTypes.value = Array.from(new Set([...knownTypes.value, ...types, ...selectedTypes.value])).sort((a, b) => a.localeCompare(b));
}

onMounted(() => void load());
usePolling(() => void load({ quiet: true }), 15000, () => !dashboard.loading.value);

function applyTypes(): void {
  selectedTypes.value = [...draftTypes.value];
  writePref('dashboard-workflow-types', selectedTypes.value);
  void load();
}

function clearTypes(): void {
  draftTypes.value = [];
  applyTypes();
}

const tiles = computed(() => {
  const value = data.value;
  if (!value) return [];
  return [
    { label: 'Runs', value: value.flows },
    { label: 'Started in the past hour', value: value.flows_past_hour },
    { label: 'Errors in the past hour', value: value.exceptions_past_hour },
    { label: 'Failed in the past week', value: value.failed_flows_past_week },
  ];
});

const trend = computed(() => {
  const series = data.value?.fleet_trends_series;
  if (!series || !Array.isArray(series.timestamps) || series.timestamps.length === 0) return null;
  const labels = series.timestamps.map((stamp) => new Date(typeof stamp === 'number' ? stamp : String(stamp)).toISOString());
  const lines: TrendSeries[] = [
    { name: 'Completed', values: series.completed ?? [], slot: 1 },
    { name: 'Failed', values: series.failed ?? [], slot: 2 },
  ];
  return { labels, lines };
});

function num(object: Json | undefined, ...path: string[]): number | null {
  let current: Json | undefined = object;
  for (const key of path) {
    if (!current || typeof current !== 'object' || Array.isArray(current)) return null;
    current = (current as JsonObject)[key];
  }
  return typeof current === 'number' ? current : null;
}

const metrics = computed(() => data.value?.operator_metrics ?? null);

/** What an operator may have to act on. Only what isn't zero is shown. */
const problems = computed(() => {
  const m = metrics.value;
  if (!m) return [];
  const waiting = num(m, 'workers', 'active_workers') === 0 ? num(m, 'backlog', 'runnable_tasks') : null;
  return [
    { label: 'Tasks waiting while no worker is connected', value: waiting },
    { label: 'Runs that stopped making progress and need a repair', value: num(m, 'runs', 'repair_needed') },
    { label: 'Runs no worker can replay', value: num(m, 'runs', 'replay_blocked') },
    { label: 'Runs whose tasks have a problem', value: num(m, 'runs', 'task_attention') },
    { label: 'Runs waiting for a worker of their build', value: num(m, 'runs', 'compatibility_blocked') },
    { label: 'Activities being retried', value: num(m, 'activities', 'retrying') },
    { label: 'Runs close to their history limit', value: num(m, 'history', 'approaching_budget_runs') },
  ].filter((item) => item.value);
});

const longest = computed(() => {
  const value = data.value;
  if (!value) return [];
  return [
    { label: 'Longest run', run: value.max_duration_workflow, detail: (run: JsonObject) => formatDuration(num(run, 'duration_ms')) },
    { label: 'Longest wait', run: value.max_wait_time_workflow, detail: (run: JsonObject) => humanize(String(run.wait_kind ?? 'wait')) },
    { label: 'Most errors', run: value.max_exceptions_workflow, detail: (run: JsonObject) => `${formatNumber(num(run, 'exception_count'))} errors` },
  ].filter((item): item is { label: string; run: JsonObject; detail: (run: JsonObject) => string } => !!item.run);
});

/** The Server reports 0% for a type whose runs are all still open. */
function successRate(row: WorkflowTypeHealth): string {
  const closed = Object.values(row.status_breakdown ?? {}).some((count) => count > 0);
  return closed && typeof row.pass_rate === 'number' ? `${row.pass_rate.toFixed(1)}%` : '–';
}

function runLink(run: JsonObject) {
  const instance = String(run.workflow_instance_id ?? '');
  const id = String(run.id ?? '');
  return instance && id ? { name: 'run-selected', params: { instanceId: instance, runId: id } } : { name: 'run', params: { instanceId: instance } };
}
</script>

<template>
  <div class="page">
    <header class="page__header">
      <div>
        <h1>Dashboard</h1>
        <p class="muted">
          Namespace {{ dashboard.data.value?.namespace ?? '…' }}
          <template v-if="selectedTypes.length"> · {{ selectedTypes.length }} workflow {{ selectedTypes.length === 1 ? 'type' : 'types' }}</template>
          <template v-else> · all workflow types</template>
        </p>
      </div>
      <div class="page__actions">
        <span v-if="dashboard.loadedAt.value" class="muted">Updated <TimeText :value="dashboard.loadedAt.value.toISOString()" /></span>
        <button type="button" class="button button--small" :disabled="dashboard.loading.value" @click="load()">Refresh</button>
      </div>
    </header>

    <LoadState :loading="dashboard.loading.value" :error="dashboard.error.value" :has-data="!!data" what="the dashboard" @retry="load()">
      <template v-if="data">
        <section aria-label="Summary">
          <div class="grid grid--tiles">
            <div v-for="tile in tiles" :key="tile.label" class="tile">
              <div class="tile__label">{{ tile.label }}</div>
              <div class="tile__value">{{ formatNumber(tile.value) }}</div>
            </div>
          </div>
        </section>

        <PanelSection title="Needs attention">
          <p v-if="!data.needs_attention?.alerts?.length && !problems.length" class="muted">Nothing needs your attention.</p>
          <ul v-if="data.needs_attention?.alerts?.length" class="stack">
            <li v-for="(alert, index) in data.needs_attention.alerts" :key="index" class="notice" :class="alert.severity === 'error' ? 'notice--bad' : alert.severity === 'warning' ? 'notice--warn' : 'notice--info'">
              <StatusBadge :status="alert.severity === 'error' ? 'critical' : alert.severity" :label="humanize(alert.severity)" />
              <strong>{{ alert.message }}</strong>
              <p v-if="alert.action" class="muted">{{ alert.action }}</p>
            </li>
          </ul>
          <dl v-if="problems.length" class="details-list">
            <template v-for="item in problems" :key="item.label">
              <dt>{{ item.label }}</dt>
              <dd class="numeric">{{ formatNumber(item.value) }}</dd>
            </template>
          </dl>
        </PanelSection>

        <PanelSection title="Workflow types">
          <p v-if="!data.workflow_type_health?.length" class="muted">No runs yet. Start a workflow from your code or with <code>dw workflow:start</code>.</p>
          <TableRegion v-else label="Runs by workflow type">
            <table class="table">
              <thead>
                <tr>
                  <th scope="col">Workflow type</th>
                  <th scope="col" class="numeric">Runs</th>
                  <th scope="col" class="numeric">Success rate</th>
                  <th scope="col" class="numeric">Median duration</th>
                  <th scope="col" class="numeric">Errors</th>
                  <th scope="col">By status</th>
                </tr>
              </thead>
              <tbody>
                <tr v-for="row in data.workflow_type_health" :key="row.workflow_type">
                  <th scope="row">
                    <RouterLink :to="{ name: 'workflows', query: { workflow_type: row.workflow_type } }">{{ row.workflow_type }}</RouterLink>
                  </th>
                  <td class="numeric">{{ formatNumber(row.total_runs) }}</td>
                  <td class="numeric">{{ successRate(row) }}</td>
                  <td class="numeric">{{ formatDuration(row.median_duration_ms) }}</td>
                  <td class="numeric">{{ formatNumber(row.error_count) }}</td>
                  <td>
                    <span v-for="[status, count] in Object.entries(row.status_breakdown ?? {}).filter((entry) => entry[1] > 0)" :key="status" class="badge" :class="`badge--${statusTone(status)}`">
                      {{ humanize(status) }} {{ formatNumber(count) }}
                    </span>
                  </td>
                </tr>
              </tbody>
            </table>
          </TableRegion>
        </PanelSection>

        <PanelSection v-if="longest.length" title="Longest and most errors">
          <dl class="details-list">
            <template v-for="item in longest" :key="item.label">
              <dt>{{ item.label }}</dt>
              <dd>
                <RouterLink :to="runLink(item.run)" class="mono">{{ item.run.workflow_instance_id }}</RouterLink>
                <span class="muted"> · {{ item.run.workflow_type }} · {{ item.detail(item.run) }}</span>
              </dd>
            </template>
          </dl>
        </PanelSection>

        <PanelSection v-if="trend" title="Last 7 days">
          <TrendChart title="Completed and failed runs per hour" :labels="trend.labels" :series="trend.lines" />
        </PanelSection>

        <details v-if="knownTypes.length > 0" class="panel">
          <summary class="panel__header">Choose workflow types</summary>
          <form class="panel__body stack" @submit.prevent="applyTypes">
            <fieldset class="field">
              <legend class="visually-hidden">Workflow types</legend>
              <div class="button-row">
                <label v-for="type in knownTypes" :key="type" class="choice">
                  <input v-model="draftTypes" type="checkbox" :value="type" /> {{ type }}
                </label>
              </div>
            </fieldset>
            <div class="button-row">
              <button type="submit" class="button button--primary button--small">Apply</button>
              <button type="button" class="button button--small" @click="clearTypes">All workflow types</button>
            </div>
          </form>
        </details>

        <details class="panel">
          <summary class="panel__header">All metrics</summary>
          <div class="panel__body">
            <JsonTree :value="metrics" :expand-depth="1" />
          </div>
        </details>
      </template>
    </LoadState>
  </div>
</template>
