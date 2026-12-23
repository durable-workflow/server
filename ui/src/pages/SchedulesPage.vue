<script setup lang="ts">
import { computed, onMounted, reactive } from 'vue';
import { RouterLink } from 'vue-router';
import CursorPager from '@/components/CursorPager.vue';
import LoadState from '@/components/LoadState.vue';
import StatusBadge from '@/components/StatusBadge.vue';
import TableRegion from '@/components/TableRegion.vue';
import TimeText from '@/components/TimeText.vue';
import type { ScheduleList } from '@/api/types';
import { useApp } from '@/lib/context';
import { useCursorPager, usePolling, useResource } from '@/lib/composables';
import { asText, formatNumber, humanize } from '@/lib/format';

/** Schedule list (parity row 53) with Server filters and cursor paging. */
const { api } = useApp();

const draft = reactive({ status: '', workflowType: '', query: '' });
const applied = reactive({ status: '', workflowType: '', query: '' });
const pager = useCursorPager();

const list = useResource<ScheduleList>((signal) =>
  api.schedules(
    {
      status: applied.status || null,
      workflow_type: applied.workflowType.trim() || null,
      query: applied.query.trim() || null,
      next_page_token: pager.token.value,
    },
    { signal },
  ),
);

const rows = computed(() => list.data.value?.schedules ?? []);
const filtered = computed(() => !!(applied.status || applied.workflowType || applied.query));

onMounted(() => void list.load());
usePolling(() => void list.load({ quiet: true }), 10000, () => pager.pageNumber.value === 1 && !list.loading.value);

function apply(): void {
  Object.assign(applied, draft);
  pager.reset();
  void list.load();
}

function clear(): void {
  Object.assign(draft, { status: '', workflowType: '', query: '' });
  apply();
}

function page(direction: 'next' | 'previous'): void {
  if (direction === 'next' && list.data.value?.next_page_token) pager.next(list.data.value.next_page_token);
  if (direction === 'previous') pager.previous();
  void list.load();
}
</script>

<template>
  <div class="page">
    <header class="page__header">
      <h1>Schedules</h1>
      <button type="button" class="button button--small" :disabled="list.loading.value" @click="list.load()">Refresh</button>
    </header>

    <form v-if="rows.length > 0 || filtered" class="panel panel__body" aria-label="Schedule filters" @submit.prevent="apply">
      <div class="grid grid--filters">
        <div class="field">
          <label for="s-status">Status</label>
          <select id="s-status" v-model="draft.status">
            <option value="">All</option>
            <option value="active">Active</option>
            <option value="paused">Paused</option>
          </select>
        </div>
        <div class="field">
          <label for="s-type">Workflow type</label>
          <input id="s-type" v-model="draft.workflowType" type="text" autocomplete="off" />
        </div>
        <div class="field">
          <label for="s-query">Query</label>
          <input id="s-query" v-model="draft.query" type="search" autocomplete="off" aria-describedby="s-query-hint" />
          <p id="s-query-hint" class="field__hint">For example <code>TaskQueue = 'billing'</code>. Join several with AND.</p>
        </div>
      </div>
      <div class="button-row">
        <button type="submit" class="button button--primary">Apply filters</button>
        <button type="button" class="button" @click="clear">Clear</button>
      </div>
    </form>

    <LoadState
      :loading="list.loading.value"
      :error="list.error.value"
      :has-data="!!list.data.value"
      :empty="rows.length === 0"
      :empty-text="filtered ? 'No schedules match these filters.' : 'No schedules in this namespace.'"
      what="schedules"
      @retry="list.load()"
    >
      <TableRegion label="Schedules">
        <table class="table">
          <thead>
            <tr>
              <th scope="col">Schedule</th>
              <th scope="col">Workflow type</th>
              <th scope="col">Status</th>
              <th scope="col">Next fire</th>
              <th scope="col">Last fire</th>
              <th scope="col">Overlap policy</th>
              <th scope="col" class="numeric">Fires</th>
              <th scope="col">Note or last skip</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="row in rows" :key="row.schedule_id">
              <th scope="row">
                <RouterLink :to="{ name: 'schedule', params: { scheduleId: row.schedule_id } }" class="mono">{{ row.schedule_id }}</RouterLink>
              </th>
              <td>{{ row.workflow_type ?? '–' }}</td>
              <td><StatusBadge :status="row.paused ? 'paused' : row.status" /></td>
              <td><TimeText :value="row.next_fire ?? asText(row.next_fire_at)" /></td>
              <td><TimeText :value="row.last_fire ?? asText(row.last_fired_at)" /></td>
              <td>{{ humanize(row.overlap_policy) }}</td>
              <td class="numeric">{{ formatNumber(row.fires_count) }}</td>
              <td>
                <span v-if="row.note">{{ row.note }}</span>
                <span v-else-if="row.last_skip_reason" class="muted">Skipped: {{ row.last_skip_reason }}</span>
                <span v-else class="muted">–</span>
              </td>
            </tr>
          </tbody>
        </table>
      </TableRegion>
    </LoadState>
    <CursorPager
      label="Schedule pages"
      :page-number="pager.pageNumber.value"
      :has-previous="pager.hasPrevious.value"
      :has-next="!!list.data.value?.next_page_token"
      :disabled="list.loading.value"
      @previous="page('previous')"
      @next="page('next')"
    />
  </div>
</template>
