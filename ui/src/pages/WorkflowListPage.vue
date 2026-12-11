<script setup lang="ts">
import { computed, onMounted, reactive, ref, watch } from 'vue';
import { RouterLink, useRoute, useRouter } from 'vue-router';
import AppDialog from '@/components/AppDialog.vue';
import CursorPager from '@/components/CursorPager.vue';
import LoadState from '@/components/LoadState.vue';
import StatusBadge from '@/components/StatusBadge.vue';
import TableRegion from '@/components/TableRegion.vue';
import TimeText from '@/components/TimeText.vue';
import type { SearchAttributes, WorkflowList } from '@/api/types';
import { useApp } from '@/lib/context';
import { usePolling, useResource } from '@/lib/composables';
import { durationBetween, formatNumber, humanize } from '@/lib/format';
import {
  type SavedView,
  defaultViewFor,
  deleteView,
  listSavedViews,
  readPref,
  saveView,
  setDefaultView,
  writePref,
} from '@/lib/storage';
import {
  FilterError,
  type ListFilters,
  STARTED_WITHIN,
  activeFilterCount,
  compileListQuery,
  emptyFilters,
  filtersFromQuery,
  filtersToQuery,
} from '@/lib/visibility';

const { api, session, announce } = useApp();
const route = useRoute();
const router = useRouter();

const bucket = computed(() => (typeof route.params.bucket === 'string' ? route.params.bucket : 'all'));
const heading = computed(() => (bucket.value === 'all' ? 'All runs' : `${humanize(bucket.value)} runs`));

const OPTIONAL_COLUMNS = [
  { key: 'type', label: 'Workflow type' },
  { key: 'status', label: 'Status' },
  { key: 'queue', label: 'Task queue' },
  { key: 'business_key', label: 'Business key' },
  { key: 'started', label: 'Started' },
  { key: 'closed', label: 'Closed' },
  { key: 'duration', label: 'Duration' },
] as const;
const DEFAULT_COLUMNS = ['type', 'status', 'queue', 'started', 'closed', 'duration'];
const columns = ref<string[]>(readPref('list-columns', DEFAULT_COLUMNS));
watch(columns, (value) => writePref('list-columns', value), { deep: true });
const show = (key: string) => columns.value.includes(key);

const applied = computed<ListFilters>(() => filtersFromQuery(route.query));
const draft = reactive<ListFilters>(emptyFilters());
const filterError = ref('');

function resetDraft(): void {
  Object.assign(draft, applied.value, { attributes: applied.value.attributes.map((item) => ({ ...item })) });
}

const cursor = computed(() => (typeof route.query.cursor === 'string' ? route.query.cursor : null));
const cursorStack = computed(() => {
  const stack = route.query.prev;
  return Array.isArray(stack) ? stack.filter((item): item is string => typeof item === 'string') : typeof stack === 'string' ? [stack] : [];
});

const list = useResource<WorkflowList>((signal) => {
  const compiled = compileListQuery(applied.value);
  return api.workflows(
    {
      status: bucket.value === 'all' ? null : bucket.value,
      workflow_type: compiled.workflow_type,
      query: compiled.query,
      task_attention: compiled.task_attention,
      next_page_token: cursor.value,
    },
    { signal },
  );
});

/** The Server's bounded count of every run the filters select. */
const matchCount = computed(() => {
  const count = list.data.value?.count;
  if (!count) return '';
  if (!count.exact) return `At least ${formatNumber(count.limit)} runs match.`;
  return count.value === 1 ? '1 run matches.' : `${formatNumber(count.value)} runs match.`;
});

const attributes = useResource<SearchAttributes>((signal) => api.searchAttributes({ signal }));
const attributeNames = computed(() => {
  const data = attributes.data.value;
  if (!data) return [] as string[];
  const custom = data.custom_attributes;
  const names = Array.isArray(custom)
    ? custom.map((item) => (typeof item === 'string' ? item : item.name))
    : Object.keys(custom ?? {});
  return names.filter((name) => typeof name === 'string').sort((a, b) => a.localeCompare(b));
});

function load(): void {
  filterError.value = '';
  try {
    compileListQuery(applied.value);
  } catch (error) {
    if (error instanceof FilterError) {
      filterError.value = error.message;
      return;
    }
    throw error;
  }
  void list.load();
}

watch(() => route.fullPath, () => {
  resetDraft();
  load();
});

onMounted(() => {
  void attributes.load();
  const hasFilters = Object.keys(route.query).length > 0;
  const defaultView = hasFilters ? null : defaultViewFor(bucket.value);
  if (defaultView && defaultView.query !== '') {
    void router.replace({ path: route.path, query: Object.fromEntries(new URLSearchParams(defaultView.query)) });
    return;
  }
  resetDraft();
  load();
});

usePolling(() => void list.load({ quiet: true }), 5000, () => cursor.value === null && !list.loading.value);

function apply(): void {
  filterError.value = '';
  try {
    compileListQuery(draft);
  } catch (error) {
    if (error instanceof FilterError) {
      filterError.value = error.message;
      return;
    }
    throw error;
  }
  void router.push({ path: route.path, query: filtersToQuery(draft) });
}

function clearFilters(): void {
  Object.assign(draft, emptyFilters());
  void router.push({ path: route.path, query: {} });
}

function nextPage(token: string): void {
  const query = { ...route.query, cursor: token, prev: [...cursorStack.value, cursor.value ?? ''] };
  void router.push({ path: route.path, query });
}

function previousPage(): void {
  const stack = [...cursorStack.value];
  const previous = stack.pop() ?? '';
  const query: Record<string, string | string[]> = { ...filtersToQuery(applied.value) };
  if (previous !== '') query.cursor = previous;
  if (stack.length > 0) query.prev = stack;
  void router.push({ path: route.path, query });
}

const rows = computed(() => list.data.value?.workflows ?? []);

// Saved views (parity row 18): a named copy of the list URL, kept in this browser.
const views = ref<SavedView[]>(listSavedViews());
const bucketViews = computed(() => views.value.filter((view) => view.bucket === bucket.value));
const selectedView = ref('');
const saveOpen = ref(false);
const saveName = ref('');
const saveDefault = ref(false);
const linkCopied = ref(false);

function currentQueryString(): string {
  return new URLSearchParams(
    Object.entries(filtersToQuery(applied.value)).flatMap(([key, value]) =>
      Array.isArray(value) ? value.map((item) => [key, item]) : [[key, value]],
    ),
  ).toString();
}

function openView(): void {
  const view = views.value.find((item) => item.id === selectedView.value);
  if (!view) return;
  void router.push({ path: view.bucket === 'all' ? '/workflows' : `/${view.bucket}`, query: Object.fromEntries(new URLSearchParams(view.query)) });
  announce(`Opened saved view ${view.name}.`);
}

function storeView(): void {
  if (saveName.value.trim() === '') return;
  const existing = bucketViews.value.find((view) => view.name === saveName.value.trim());
  const view = saveView({
    ...(existing ? { id: existing.id } : {}),
    name: saveName.value,
    query: currentQueryString(),
    bucket: bucket.value,
    isDefault: saveDefault.value,
  });
  views.value = listSavedViews();
  selectedView.value = view.id;
  saveOpen.value = false;
  announce(`Saved view ${view.name}.`);
}

function removeView(): void {
  const view = views.value.find((item) => item.id === selectedView.value);
  if (!view) return;
  deleteView(view.id);
  views.value = listSavedViews();
  selectedView.value = '';
  announce(`Deleted saved view ${view.name}.`);
}

function makeDefault(): void {
  const view = views.value.find((item) => item.id === selectedView.value);
  setDefaultView(view?.id ?? null, bucket.value);
  views.value = listSavedViews();
  announce(view ? `${view.name} opens by default for this list.` : 'No default view for this list.');
}

async function copyLink(): Promise<void> {
  try {
    await navigator.clipboard.writeText(window.location.href);
    linkCopied.value = true;
    announce('Link copied.');
  } catch {
    announce('The browser did not allow copying. Copy the address bar instead.');
  }
}
</script>

<template>
  <div class="page">
    <header class="page__header">
      <h1>{{ heading }}</h1>
      <div class="page__actions">
        <span v-if="list.loadedAt.value" class="muted">Updated <TimeText :value="list.loadedAt.value.toISOString()" /></span>
        <button type="button" class="button button--small" :disabled="list.loading.value" @click="load">Refresh</button>
      </div>
    </header>

    <section class="panel" aria-labelledby="filters-heading">
      <header class="panel__header">
        <h2 id="filters-heading" class="panel__title">
          Filters <span v-if="activeFilterCount(applied)" class="badge badge--info">{{ activeFilterCount(applied) }} active</span>
        </h2>
      </header>
      <form class="panel__body filters" @submit.prevent="apply">
        <div class="grid grid--filters">
          <div class="field">
            <label for="f-type">Workflow type</label>
            <input id="f-type" v-model="draft.workflowType" type="text" autocomplete="off" />
          </div>
          <div class="field">
            <label for="f-id">Workflow ID</label>
            <input id="f-id" v-model="draft.workflowId" type="text" autocomplete="off" />
          </div>
          <div class="field">
            <label for="f-run">Run ID</label>
            <input id="f-run" v-model="draft.runId" type="text" autocomplete="off" />
          </div>
          <div class="field">
            <label for="f-build">Build ID</label>
            <input id="f-build" v-model="draft.buildId" type="text" autocomplete="off" />
          </div>
          <div class="field">
            <label for="f-queue">Task queue</label>
            <input id="f-queue" v-model="draft.taskQueue" type="text" autocomplete="off" />
          </div>
          <div class="field">
            <label for="f-within">Started</label>
            <select id="f-within" v-model="draft.startedWithin">
              <option value="">Any time</option>
              <option v-for="(window, key) in STARTED_WITHIN" :key="key" :value="key">{{ window.label }}</option>
            </select>
          </div>
          <div class="field">
            <label for="f-from">Started at or after</label>
            <input id="f-from" v-model="draft.startedFrom" type="datetime-local" />
          </div>
          <div class="field">
            <label for="f-before">Started before</label>
            <input id="f-before" v-model="draft.startedBefore" type="datetime-local" />
          </div>
        </div>
        <div class="field">
          <label for="f-query">Search or visibility query</label>
          <input id="f-query" v-model="draft.query" type="search" autocomplete="off" aria-describedby="f-query-hint" />
          <p id="f-query-hint" class="field__hint">
            A plain term matches workflow IDs and business keys. A query such as
            <code>WorkflowType = 'orders.approval' AND Status = 'failed'</code> uses the Server's visibility query language.
          </p>
        </div>
        <fieldset class="field">
          <legend>Search attributes</legend>
          <p v-if="attributeNames.length === 0" class="field__hint">
            No custom search attributes are registered in this namespace.
          </p>
          <div v-for="(attribute, index) in draft.attributes" :key="index" class="inline-fields">
            <div class="field">
              <label :for="`f-sa-name-${index}`">Attribute</label>
              <select :id="`f-sa-name-${index}`" v-model="attribute.name">
                <option value="" disabled>Choose an attribute</option>
                <option v-for="name in attributeNames" :key="name" :value="name">{{ name }}</option>
              </select>
            </div>
            <div class="field">
              <label :for="`f-sa-value-${index}`">Equals</label>
              <input :id="`f-sa-value-${index}`" v-model="attribute.value" type="text" autocomplete="off" />
            </div>
            <button type="button" class="button button--small" @click="draft.attributes.splice(index, 1)">
              Remove<span class="visually-hidden"> attribute filter {{ index + 1 }}</span>
            </button>
          </div>
          <button
            v-if="attributeNames.length > 0"
            type="button"
            class="button button--small"
            @click="draft.attributes.push({ name: '', value: '' })"
          >
            Add attribute filter
          </button>
        </fieldset>
        <label v-if="session.serverHas('task_attention_workflow_list')" class="choice">
          <input v-model="draft.taskAttention" type="checkbox" /> Only runs whose tasks need attention
        </label>
        <p v-if="filterError" class="notice notice--bad" role="alert">{{ filterError }}</p>
        <div class="button-row">
          <button type="submit" class="button button--primary">Apply filters</button>
          <button type="button" class="button" @click="clearFilters">Clear</button>
        </div>
      </form>
    </section>

    <section class="panel" aria-labelledby="views-heading">
      <header class="panel__header">
        <h2 id="views-heading" class="panel__title">Saved views</h2>
      </header>
      <div class="panel__body button-row">
        <div class="field field--inline">
          <label for="saved-view">View</label>
          <select id="saved-view" v-model="selectedView">
            <option value="">Choose a saved view</option>
            <option v-for="view in bucketViews" :key="view.id" :value="view.id">
              {{ view.name }}{{ view.isDefault ? ' (default)' : '' }}
            </option>
          </select>
        </div>
        <button type="button" class="button button--small" :disabled="!selectedView" @click="openView">Open</button>
        <button type="button" class="button button--small" :disabled="!selectedView" @click="makeDefault">Open by default</button>
        <button type="button" class="button button--small" :disabled="!selectedView" @click="removeView">Delete</button>
        <button type="button" class="button button--small" @click="saveName = ''; saveDefault = false; saveOpen = true">Save current filters</button>
        <button type="button" class="button button--small" @click="copyLink">{{ linkCopied ? 'Link copied' : 'Copy link' }}</button>
        <p class="field__hint">Saved views stay in this browser. Share a view by copying its link.</p>
      </div>
    </section>

    <details class="columns-picker">
      <summary>Columns</summary>
      <fieldset class="button-row">
        <legend class="visually-hidden">Visible columns</legend>
        <label v-for="column in OPTIONAL_COLUMNS" :key="column.key" class="choice">
          <input v-model="columns" type="checkbox" :value="column.key" /> {{ column.label }}
        </label>
      </fieldset>
    </details>

    <LoadState
      :loading="list.loading.value"
      :error="list.error.value"
      :has-data="!!list.data.value"
      :empty="rows.length === 0"
      what="runs"
      :empty-text="activeFilterCount(applied) ? 'No runs match these filters.' : 'No runs in this list.'"
      @retry="load"
    >
      <TableRegion :label="heading">
        <table class="table">
          <caption class="visually-hidden">{{ heading }}, page {{ cursorStack.length + 1 }}</caption>
          <thead>
            <tr>
              <th scope="col">Workflow ID / run</th>
              <th v-if="show('type')" scope="col">Workflow type</th>
              <th v-if="show('status')" scope="col">Status</th>
              <th v-if="show('queue')" scope="col">Task queue</th>
              <th v-if="show('business_key')" scope="col">Business key</th>
              <th v-if="show('started')" scope="col">Started</th>
              <th v-if="show('closed')" scope="col">Closed</th>
              <th v-if="show('duration')" scope="col" class="numeric">Duration</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="row in rows" :key="row.run_id">
              <th scope="row">
                <RouterLink :to="{ name: 'run-selected', params: { instanceId: row.workflow_id, runId: row.run_id } }" class="mono">
                  {{ row.workflow_id }}
                </RouterLink>
                <div class="muted mono small">{{ row.run_id }}</div>
              </th>
              <td v-if="show('type')">{{ row.workflow_type }}</td>
              <td v-if="show('status')">
                <StatusBadge :status="row.status" />
                <span v-if="row.task_attention" class="badge badge--warn">Needs attention</span>
              </td>
              <td v-if="show('queue')" class="mono">{{ row.task_queue ?? '–' }}</td>
              <td v-if="show('business_key')">{{ row.business_key ?? '–' }}</td>
              <td v-if="show('started')"><TimeText :value="row.started_at" /></td>
              <td v-if="show('closed')"><TimeText :value="row.closed_at" /></td>
              <td v-if="show('duration')" class="numeric">{{ durationBetween(row.started_at, row.closed_at) }}</td>
            </tr>
          </tbody>
        </table>
      </TableRegion>
      <p v-if="matchCount" class="muted">
        {{ matchCount }}
      </p>
    </LoadState>
    <CursorPager
      label="Run list pages"
      :page-number="cursorStack.length + 1"
      :has-previous="cursor !== null"
      :has-next="!!list.data.value?.next_page_token"
      :disabled="list.loading.value"
      @previous="previousPage"
      @next="list.data.value?.next_page_token && nextPage(list.data.value.next_page_token)"
    />

    <AppDialog :open="saveOpen" title="Save view" @close="saveOpen = false">
      <form id="save-view-form" class="stack" @submit.prevent="storeView">
        <div class="field">
          <label for="save-view-name">Name</label>
          <input id="save-view-name" v-model="saveName" type="text" maxlength="120" required data-autofocus />
        </div>
        <label class="choice"><input v-model="saveDefault" type="checkbox" /> Open this view by default for {{ heading.toLowerCase() }}</label>
        <p class="field__hint">A view with the same name is replaced.</p>
      </form>
      <template #actions>
        <button type="button" class="button" @click="saveOpen = false">Cancel</button>
        <button type="submit" form="save-view-form" class="button button--primary" :disabled="saveName.trim() === ''">Save view</button>
      </template>
    </AppDialog>
  </div>
</template>
