<script setup lang="ts">
import { computed, onMounted, reactive, ref, watch, shallowRef } from 'vue';
import { useRoute, useRouter } from 'vue-router';
import AppDialog from '@/components/AppDialog.vue';
import JsonTree from '@/components/JsonTree.vue';
import LoadState from '@/components/LoadState.vue';
import StatusBadge from '@/components/StatusBadge.vue';
import TabList from '@/components/TabList.vue';
import TableRegion from '@/components/TableRegion.vue';
import TimeText from '@/components/TimeText.vue';
import type { ServiceCatalogName } from '@/api/endpoints';
import type { Json, JsonObject, ServiceCatalogPage } from '@/api/types';
import { useApp } from '@/lib/context';
import { errorText, useResource } from '@/lib/composables';
import { asText, humanize } from '@/lib/format';

/**
 * Service catalog (parity row 57): endpoints, services, operations and calls,
 * each paged by the Server (`per_page` at most 100), with drill-down filters.
 */
const CATALOGS: { key: ServiceCatalogName; label: string }[] = [
  { key: 'endpoints', label: 'Endpoints' },
  { key: 'services', label: 'Services' },
  { key: 'operations', label: 'Operations' },
  { key: 'calls', label: 'Calls' },
];
const CHILD: Record<ServiceCatalogName, { catalog: ServiceCatalogName; filter: string; label: string } | null> = {
  endpoints: { catalog: 'services', filter: 'endpoint_id', label: 'View services' },
  services: { catalog: 'operations', filter: 'service_id', label: 'View operations' },
  operations: { catalog: 'calls', filter: 'operation_id', label: 'View calls' },
  calls: null,
};
const IDENTITY_FILTERS = ['endpoint_id', 'service_id', 'operation_id'];

const { api } = useApp();
const route = useRoute();
const router = useRouter();

const catalog = computed<ServiceCatalogName>(() => {
  const tab = route.query.tab;
  return CATALOGS.some((item) => item.key === tab) ? (tab as ServiceCatalogName) : 'endpoints';
});
const page = computed(() => Math.max(1, Number(route.query.page ?? 1) || 1));
const identity = computed(() => {
  const filters: Record<string, string> = {};
  for (const key of IDENTITY_FILTERS) {
    const value = route.query[key];
    if (typeof value === 'string' && value !== '') filters[key] = value;
  }
  return filters;
});
const callFilters = reactive({ status_bucket: '', outcome_bucket: '' });

const list = useResource<ServiceCatalogPage>((signal) => {
  const filters: Record<string, string | null> = { ...identity.value };
  if (catalog.value === 'calls') {
    filters.status_bucket = typeof route.query.status_bucket === 'string' ? route.query.status_bucket : null;
    filters.outcome_bucket = typeof route.query.outcome_bucket === 'string' ? route.query.outcome_bucket : null;
  }
  return api.serviceCatalog(catalog.value, page.value, filters, { signal });
});

onMounted(() => void list.load());
watch(() => route.fullPath, () => void list.load());

const tabModel = computed({
  get: () => catalog.value,
  set: (tab: string) => void router.push({ path: route.path, query: { tab } }),
});

function go(query: Record<string, string>): void {
  void router.push({ path: route.path, query });
}

function drill(row: JsonObject): void {
  const child = CHILD[catalog.value];
  if (!child) return;
  go({ ...identity.value, tab: child.catalog, [child.filter]: String(row.id) });
}

function setPage(next: number): void {
  go({ ...(route.query as Record<string, string>), page: String(next) });
}

function applyCallFilters(): void {
  const query: Record<string, string> = { ...identity.value, tab: 'calls' };
  if (callFilters.status_bucket) query.status_bucket = callFilters.status_bucket;
  if (callFilters.outcome_bucket) query.outcome_bucket = callFilters.outcome_bucket;
  go(query);
}

function title(row: JsonObject): string {
  for (const key of ['endpoint_name', 'service_name', 'operation_name', 'name']) {
    if (typeof row[key] === 'string' && row[key]) return row[key] as string;
  }
  return String(row.id ?? '–');
}

function text(value: Json | undefined): string {
  return value === null || value === undefined || value === '' ? '–' : String(value);
}

const detail = ref<{ id: string; catalog: ServiceCatalogName } | null>(null);
const detailData = shallowRef<Record<string, Json> | null>(null);
const detailError = ref('');

async function openDetail(row: JsonObject): Promise<void> {
  detail.value = { id: String(row.id), catalog: catalog.value };
  detailData.value = null;
  detailError.value = '';
  try {
    detailData.value = await api.serviceCatalogItem(catalog.value, String(row.id));
  } catch (error) {
    detailError.value = errorText(error);
  }
}
</script>

<template>
  <div class="page">
    <header class="page__header">
      <h1>Service catalog</h1>
      <button type="button" class="button button--small" :disabled="list.loading.value" @click="list.load()">Refresh</button>
    </header>

    <TabList v-model="tabModel" :tabs="CATALOGS" label="Catalog" base-id="catalog" />
    <section :id="`catalog-panel-${catalog}`" role="tabpanel" :aria-labelledby="`catalog-tab-${catalog}`" class="tabpanel stack">
      <p v-if="Object.keys(identity).length" class="notice notice--info">
        Filtered by
        <span v-for="(value, key) in identity" :key="key" class="badge badge--info">{{ humanize(String(key)) }} {{ value }}</span>
        <button type="button" class="button button--small" @click="go({ tab: catalog })">Clear filter</button>
      </p>
      <form v-if="catalog === 'calls'" class="button-row" aria-label="Call filters" @submit.prevent="applyCallFilters">
        <div class="field field--inline">
          <label for="call-status">Status</label>
          <select id="call-status" v-model="callFilters.status_bucket">
            <option value="">All</option>
            <option v-for="bucket in ['open', 'completed', 'failed', 'cancelled']" :key="bucket" :value="bucket">{{ humanize(bucket) }}</option>
          </select>
        </div>
        <div class="field field--inline">
          <label for="call-outcome">Outcome</label>
          <select id="call-outcome" v-model="callFilters.outcome_bucket">
            <option value="">All</option>
            <option v-for="bucket in ['open', 'completed', 'failed', 'cancelled', 'policy']" :key="bucket" :value="bucket">{{ humanize(bucket) }}</option>
          </select>
        </div>
        <button type="submit" class="button button--small">Filter</button>
      </form>

      <LoadState
        :loading="list.loading.value"
        :error="list.error.value"
        :has-data="!!list.data.value"
        :empty="(list.data.value?.data.length ?? 0) === 0"
        :empty-text="`No ${catalog} match this namespace and filter.`"
        :what="catalog"
        @retry="list.load()"
      >
        <TableRegion :label="humanize(catalog)">
          <table class="table">
            <thead>
              <tr>
                <th scope="col">Name</th>
                <th scope="col">ID</th>
                <th v-if="catalog === 'calls'" scope="col">Status</th>
                <th v-if="catalog === 'calls'" scope="col">Outcome</th>
                <th v-if="catalog === 'operations'" scope="col">Mode</th>
                <th scope="col">Created</th>
                <th scope="col"><span class="visually-hidden">Actions</span></th>
              </tr>
            </thead>
            <tbody>
              <tr v-for="row in list.data.value?.data ?? []" :key="String(row.id)">
                <th scope="row">{{ title(row) }}</th>
                <td class="mono">{{ text(row.id) }}</td>
                <td v-if="catalog === 'calls'"><StatusBadge :status="text(row.status)" /></td>
                <td v-if="catalog === 'calls'">{{ humanize(text(row.outcome)) }}</td>
                <td v-if="catalog === 'operations'">{{ humanize(text(row.operation_mode)) }}</td>
                <td><TimeText :value="asText(row.created_at)" /></td>
                <td class="button-row">
                  <button type="button" class="button button--small" @click="openDetail(row)">
                    Details<span class="visually-hidden"> for {{ title(row) }}</span>
                  </button>
                  <button v-if="CHILD[catalog]" type="button" class="button button--small" @click="drill(row)">
                    {{ CHILD[catalog]?.label }}<span class="visually-hidden"> for {{ title(row) }}</span>
                  </button>
                </td>
              </tr>
            </tbody>
          </table>
        </TableRegion>
        <nav v-if="list.data.value" class="pager" :aria-label="`${humanize(catalog)} pages`">
          <button type="button" class="button button--small" :disabled="page <= 1 || list.loading.value" @click="setPage(page - 1)">Previous</button>
          <span class="pager__page">Page {{ list.data.value.current_page }} of {{ list.data.value.last_page }} · {{ list.data.value.total }} total</span>
          <button
            type="button"
            class="button button--small"
            :disabled="page >= list.data.value.last_page || list.loading.value"
            @click="setPage(page + 1)"
          >
            Next
          </button>
        </nav>
      </LoadState>
    </section>

    <AppDialog :open="detail !== null" :title="`${humanize(detail?.catalog ?? '')} ${detail?.id ?? ''}`" size="wide" @close="detail = null">
      <p v-if="detailError" class="notice notice--bad" role="alert">{{ detailError }}</p>
      <p v-else-if="!detailData" class="muted" role="status">Loading…</p>
      <template v-else>
        <template v-if="detail?.catalog === 'calls'">
          <h3>Result</h3>
          <JsonTree v-if="detailData.result_preview !== undefined" :value="detailData.result_preview" :expand-depth="2" />
          <p v-else-if="detailData.result_envelope" class="muted">
            The result is an encoded payload, and this Server does not send a JSON preview for it yet.
          </p>
          <p v-else class="muted">No result recorded.</p>
        </template>
        <h3>Record</h3>
        <JsonTree :value="detailData" :expand-depth="1" />
      </template>
      <template #actions>
        <button type="button" class="button" @click="detail = null">Close</button>
      </template>
    </AppDialog>
  </div>
</template>
