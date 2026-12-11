<script setup lang="ts">
import { reactive, ref } from 'vue';
import { RouterLink } from 'vue-router';
import TableRegion from '@/components/TableRegion.vue';
import StatusBadge from '@/components/StatusBadge.vue';
import type { VersionUsagePage } from '@/api/types';
import { useApp } from '@/lib/context';
import { errorText } from '@/lib/composables';
import { formatNumber, humanize } from '@/lib/format';

/**
 * Version usage (parity row 58): recorded version decisions in open runs for
 * one change point, paged with the Server's cursor.
 */
const STATES = ['legacy', 'current', 'unknown'] as const;
const REASONS: Record<string, string> = {
  marker_absent: 'No version marker recorded',
  history_unavailable: 'History or provenance unavailable',
  history_invalid: 'Invalid or conflicting version history',
};

const { api, session } = useApp();
const draft = reactive({ workflowType: '', changeId: '', minimum: '1', state: '' });
const query = ref<{ workflow_type: string; change_id: string; min_version: number; state: string | null } | null>(null);
const page = ref<VersionUsagePage | null>(null);
const cursors = ref<(string | null)[]>([null]);
const loading = ref(false);
const error = ref('');

async function run(cursor: string | null): Promise<void> {
  if (!query.value) return;
  loading.value = true;
  error.value = '';
  try {
    page.value = await api.versionUsage({ ...query.value, cursor });
  } catch (caught) {
    error.value = errorText(caught);
  } finally {
    loading.value = false;
  }
}

function search(): void {
  const minimum = Number(draft.minimum);
  if (draft.workflowType.trim() === '' || draft.changeId.trim() === '' || !Number.isSafeInteger(minimum)
    || minimum < -2147483648 || minimum > 2147483647) {
    error.value = 'Enter a workflow type, a change point and a whole-number minimum version.';
    return;
  }
  query.value = { workflow_type: draft.workflowType.trim(), change_id: draft.changeId.trim(), min_version: minimum, state: draft.state || null };
  cursors.value = [null];
  void run(null);
}

function next(): void {
  if (!page.value?.next_cursor) return;
  cursors.value = [...cursors.value, page.value.next_cursor];
  void run(page.value.next_cursor);
}

function previous(): void {
  if (cursors.value.length < 2) return;
  cursors.value = cursors.value.slice(0, -1);
  void run(cursors.value[cursors.value.length - 1] ?? null);
}
</script>

<template>
  <div class="page">
    <h1>Version usage</h1>
    <p>Find which open runs recorded which version at one change point, before you remove an old code branch.</p>
    <form class="panel panel__body stack" aria-label="Version usage query" @submit.prevent="search">
      <div class="grid grid--filters">
        <div class="field">
          <label for="vu-namespace">Namespace</label>
          <output id="vu-namespace">{{ session.state.namespace }}</output>
        </div>
        <div class="field">
          <label for="vu-type">Workflow type</label>
          <input id="vu-type" v-model="draft.workflowType" type="text" required autocomplete="off" />
        </div>
        <div class="field">
          <label for="vu-change">Change point</label>
          <input id="vu-change" v-model="draft.changeId" type="text" required autocomplete="off" />
        </div>
        <div class="field">
          <label for="vu-min">Minimum supported version</label>
          <input id="vu-min" v-model="draft.minimum" type="number" step="1" min="-2147483648" max="2147483647" required aria-describedby="vu-min-hint" />
        </div>
        <div class="field">
          <label for="vu-state">State</label>
          <select id="vu-state" v-model="draft.state">
            <option value="">All states</option>
            <option v-for="state in STATES" :key="state" :value="state">{{ humanize(state) }}</option>
          </select>
        </div>
      </div>
      <p id="vu-min-hint" class="field__hint">Use the minimum version you plan to keep. Use 1 for a legacy branch guarded by patched().</p>
      <p class="field__hint">Counts are live and can change between pages. Drain or fence new starts before a removal decision. Investigate every unknown run.</p>
      <div><button type="submit" class="button button--primary" :disabled="loading">Search</button></div>
    </form>

    <div v-if="error" class="notice notice--bad" role="alert">
      <p>{{ error }}</p>
      <button v-if="query" type="button" class="button button--small" :disabled="loading" @click="run(cursors[cursors.length - 1] ?? null)">Retry</button>
    </div>
    <p v-if="loading" class="muted" role="status">Loading version usage…</p>

    <template v-if="page">
      <dl class="grid grid--tiles" aria-label="Counts across all states">
        <div class="tile"><dt class="tile__label">Total</dt><dd class="tile__value">{{ formatNumber(page.counts.total) }}</dd></div>
        <div v-for="state in STATES" :key="state" class="tile">
          <dt class="tile__label">{{ humanize(state) }}</dt>
          <dd class="tile__value">{{ formatNumber(page.counts[state]) }}</dd>
        </div>
      </dl>
      <TableRegion label="Open runs">
        <table class="table">
          <thead>
            <tr><th scope="col">Workflow ID / run</th><th scope="col">Status</th><th scope="col">State</th><th scope="col" class="numeric">Recorded version</th><th scope="col">Unknown reason</th></tr>
          </thead>
          <tbody>
            <tr v-for="row in page.runs" :key="row.run_id">
              <th scope="row">
                <RouterLink class="mono" :to="{ name: 'run-selected', params: { instanceId: row.instance_id, runId: row.run_id } }">{{ row.instance_id }}</RouterLink>
                <div class="muted mono small">{{ row.run_id }}</div>
              </th>
              <td><StatusBadge :status="row.status" /></td>
              <td><StatusBadge :status="row.state" /></td>
              <td class="numeric">{{ row.recorded_version ?? '–' }}</td>
              <td>{{ row.unknown_reason ? REASONS[row.unknown_reason] ?? humanize(row.unknown_reason) : '–' }}</td>
            </tr>
            <tr v-if="page.runs.length === 0"><td colspan="5" class="muted">No matching open runs on this page.</td></tr>
          </tbody>
        </table>
      </TableRegion>
      <nav class="pager" aria-label="Version usage pages">
        <button type="button" class="button button--small" :disabled="loading || cursors.length < 2" @click="previous">Previous</button>
        <span class="pager__page">Page {{ cursors.length }}</span>
        <button type="button" class="button button--small" :disabled="loading || !page.has_more" @click="next">Next</button>
        <button type="button" class="button button--small" :disabled="loading" @click="search">Restart query</button>
      </nav>
    </template>
  </div>
</template>
