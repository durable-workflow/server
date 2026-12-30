<script setup lang="ts">
import { computed, onMounted, ref, shallowRef, watch } from 'vue';
import { RouterLink, useRoute } from 'vue-router';
import AppDialog from '@/components/AppDialog.vue';
import JsonTree from '@/components/JsonTree.vue';
import LoadState from '@/components/LoadState.vue';
import PanelSection from '@/components/PanelSection.vue';
import PayloadView from '@/components/PayloadView.vue';
import StatusBadge from '@/components/StatusBadge.vue';
import TabList, { type TabItem } from '@/components/TabList.vue';
import TableRegion from '@/components/TableRegion.vue';
import TimeText from '@/components/TimeText.vue';
import type { ActivityRecord, HistoryEvent, Json, RunDebug, RunObservation, RunSummary, WorkflowDescribe } from '@/api/types';
import { useApp } from '@/lib/context';
import { errorText, usePolling, useResource } from '@/lib/composables';
import { durationBetween, formatBytes, formatNumber, humanize } from '@/lib/format';
import { readPref, writePref } from '@/lib/storage';
import ActivitiesPanel from '@/run/ActivitiesPanel.vue';
import DiagnosticsPanel from '@/run/DiagnosticsPanel.vue';
import HistoryPanel from '@/run/HistoryPanel.vue';
import RunCommands from '@/run/RunCommands.vue';
import StepsPanel from '@/run/StepsPanel.vue';
import StreamsPanel from '@/run/StreamsPanel.vue';
import { runDiagnostics, signalsFromHistory, timersFromHistory } from '@/run/derive';

/**
 * One run. The steps come first, then the input and result, and everything
 * else behind tabs. Describe, the bounded observation and the first page of
 * history load at once; activities and the diagnostic when they're needed.
 */
const { api, session } = useApp();
const route = useRoute();

const instanceId = computed(() => String(route.params.instanceId));
const requestedRunId = computed(() => (typeof route.params.runId === 'string' ? route.params.runId : null));

const main = useResource(async (signal) => {
  const describe = await api.describe(instanceId.value, requestedRunId.value, { signal });
  // The observation adds waits, lineage and recent failures. Its absence
  // leaves the page usable, so a failure here is not fatal.
  const observation: RunObservation | null = await api.observation(instanceId.value, describe.run_id, { signal }).catch(() => null);
  return { describe, observation };
});

const describe = computed<WorkflowDescribe | null>(() => main.data.value?.describe ?? null);
const observation = computed<RunObservation | null>(() => main.data.value?.observation ?? null);
const runId = computed(() => describe.value?.run_id ?? requestedRunId.value ?? '');
const terminal = computed(() => describe.value?.is_terminal ?? false);

// Run navigation (row 23).
const runs = shallowRef<RunSummary[]>([]);
const runsToken = ref<string | null>(null);
const runsError = ref<unknown>(null);
async function loadRuns(more = false): Promise<void> {
  runsError.value = null;
  try {
    const page = await api.runs(instanceId.value, more ? runsToken.value : null);
    runs.value = more ? [...runs.value, ...page.runs] : page.runs;
    runsToken.value = page.next_page_token ?? null;
  } catch (error) {
    runsError.value = error;
  }
}

// History (row 25), kept across Load more.
const events = shallowRef<HistoryEvent[]>([]);
const historyToken = ref<string | null>(null);
const historyLoading = ref(false);
const historyError = ref<unknown>(null);
const historyLoaded = ref(false);
let historyRequest = 0;
async function loadHistory(more = false): Promise<void> {
  if (!runId.value) return;
  const request = ++historyRequest;
  // A reload keeps as many events as are shown now.
  const wanted = more ? 0 : events.value.length;
  historyLoading.value = true;
  historyError.value = null;
  try {
    let page = await api.history(instanceId.value, runId.value, more ? historyToken.value : null);
    let loaded = more ? [...events.value, ...page.events] : page.events;
    while (page.next_page_token && loaded.length < wanted) {
      page = await api.history(instanceId.value, runId.value, page.next_page_token);
      loaded = [...loaded, ...page.events];
    }
    if (request !== historyRequest) return;
    events.value = loaded;
    historyToken.value = page.next_page_token;
    historyLoaded.value = true;
  } catch (error) {
    if (request === historyRequest) historyError.value = error;
  } finally {
    if (request === historyRequest) historyLoading.value = false;
  }
}

// Full details (row 24): diagnostic and activities.
const debug = shallowRef<RunDebug | null>(null);
const debugError = ref<unknown>(null);
const activities = shallowRef<ActivityRecord[] | null>(null);
const activitiesToken = ref<string | null>(null);
const activitiesLoading = ref(false);
const activitiesError = ref<unknown>(null);

async function loadDebug(): Promise<void> {
  if (!runId.value) return;
  debugError.value = null;
  try {
    debug.value = await api.debug(instanceId.value, runId.value);
  } catch (error) {
    debugError.value = error;
  }
}

async function loadActivities(more = false): Promise<void> {
  if (!runId.value) return;
  activitiesLoading.value = true;
  activitiesError.value = null;
  try {
    const page = await api.activities(instanceId.value, runId.value, more ? activitiesToken.value : null);
    activities.value = more ? [...(activities.value ?? []), ...page.activities] : page.activities;
    activitiesToken.value = page.next_page_token ?? null;
  } catch (error) {
    activitiesError.value = error;
  } finally {
    activitiesLoading.value = false;
  }
}

const TABS = ['details', 'history', 'activities', 'signals', 'commands', 'timers', 'streams', 'diagnostics'];
const storedTab = readPref('run-tab', 'details');
const tab = ref(TABS.includes(storedTab) ? storedTab : 'details');
const tabs = computed<TabItem[]>(() => [
  { key: 'details', label: 'Details' },
  { key: 'history', label: 'History', count: historyLoaded.value ? events.value.length : null },
  { key: 'activities', label: 'Activities', count: activities.value?.length ?? null },
  { key: 'signals', label: 'Signals and updates' },
  { key: 'commands', label: 'Commands', count: describe.value?.commands?.length ?? null },
  { key: 'timers', label: 'Timers' },
  ...(session.serverHas('workflow_streams') || session.serverHas('message_streams') ? [{ key: 'streams', label: 'Streams' }] : []),
  { key: 'diagnostics', label: 'Diagnostics' },
]);

function ensureTabData(key: string): void {
  if (!runId.value) return;
  if (key === 'activities' && activities.value === null && !activitiesLoading.value) void loadActivities();
  if (key === 'diagnostics' && debug.value === null) void loadDebug();
}

watch(tab, (key) => {
  writePref('run-tab', key);
  ensureTabData(key);
});

async function loadAll(): Promise<void> {
  await main.load();
  if (!describe.value) return;
  void loadRuns();
  void loadHistory();
  ensureTabData(tab.value);
  // Diagnostics feed the banner; load them up front for open runs.
  if (!terminal.value && debug.value === null) void loadDebug();
}

function refresh(): void {
  const seen = observation.value?.history_event_count;
  void main.load({ quiet: true }).then(() => {
    // Read the history again only when the Server recorded something new.
    const count = observation.value?.history_event_count;
    if (!historyLoading.value && (typeof count !== 'number' || count !== seen || historyError.value)) void loadHistory();
  });
  if (debug.value) void loadDebug();
  if (activities.value && !activitiesToken.value) void loadActivities();
}

onMounted(() => void loadAll());
usePolling(refresh, 5000, () => !terminal.value && !main.loading.value);

const timers = computed(() => timersFromHistory(events.value));
const signals = computed(() => signalsFromHistory(events.value));
const diagnostics = computed(() =>
  runDiagnostics({ describe: describe.value, observation: observation.value, debug: debug.value, activities: activities.value }),
);

const waits = computed(() => observation.value?.current_waits ?? null);
const failures = computed(() => {
  const list = [...(describe.value?.failures ?? [])];
  for (const failure of observation.value?.recent_failures?.failures ?? []) {
    if (!list.some((item) => item.id && item.id === failure.id)) list.push(failure);
  }
  return list;
});

const parents = computed(() => observation.value?.parents?.relationships ?? []);

function relLink(rel: Record<string, Json>) {
  const instance = String(rel.related_workflow_instance_id ?? rel.workflow_instance_id ?? rel.instance_id ?? rel.child_workflow_instance_id ?? rel.parent_workflow_instance_id ?? '');
  const run = String(rel.related_workflow_run_id ?? rel.workflow_run_id ?? rel.run_id ?? rel.child_workflow_run_id ?? rel.parent_workflow_run_id ?? '');
  if (!instance) return null;
  return run ? { name: 'run-selected', params: { instanceId: instance, runId: run } } : { name: 'run', params: { instanceId: instance } };
}

/** Whether a JSON object or list holds anything. */
const filled = (value: unknown) => typeof value === 'object' && value !== null && Object.keys(value).length > 0;

const hasRelatedRuns = computed(
  () => runs.value.length > 1 || !!describe.value?.continued_from_run_id || !!runsError.value
    || parents.value.length > 0,
);

const updateDetail = shallowRef<{ id: string; data: Json | null; error: string } | null>(null);
async function openUpdate(updateId: string): Promise<void> {
  updateDetail.value = { id: updateId, data: null, error: '' };
  try {
    const data = await api.update(instanceId.value, updateId);
    updateDetail.value = { id: updateId, data: data as Json, error: '' };
  } catch (error) {
    updateDetail.value = { id: updateId, data: null, error: errorText(error) };
  }
}
</script>

<template>
  <div class="page">
    <LoadState :loading="main.loading.value" :error="main.error.value" :has-data="!!describe" what="the run" @retry="loadAll">
      <template v-if="describe">
        <header class="page__header">
          <div>
            <h1>{{ describe.workflow_type }}</h1>
            <p class="button-row">
              <StatusBadge :status="describe.status" />
              <span v-if="describe.closed_reason && describe.closed_reason !== describe.status" class="muted">{{ humanize(describe.closed_reason) }}</span>
              <span class="mono small">{{ describe.workflow_id }}</span>
              <span class="muted small">
                {{ describe.closed_at ? 'took' : 'open for' }} {{ durationBetween(describe.started_at, describe.closed_at) }}
              </span>
              <span v-if="!describe.is_current_run" class="badge badge--warn">Not the current run</span>
            </p>
          </div>
          <div class="page__actions">
            <button type="button" class="button button--small" :disabled="main.loading.value" @click="loadAll">Refresh</button>
          </div>
        </header>

        <RunCommands :describe="describe" :observation="observation" @changed="loadAll" />

        <section v-if="diagnostics.length" class="stack" aria-label="Run diagnostics">
          <div
            v-for="item in diagnostics"
            :key="item.id"
            class="notice"
            :class="item.severity === 'bad' ? 'notice--bad' : item.severity === 'warn' ? 'notice--warn' : 'notice--info'"
            role="status"
          >
            <strong>{{ item.title }}.</strong> {{ item.detail }}
          </div>
        </section>

        <p v-if="describe.details_pruned_at" class="notice notice--info" role="status">
          History and error details were removed by retention at <TimeText :value="describe.details_pruned_at" />. The run's
          {{ humanize(describe.status).toLowerCase() }} status is kept. Its history export holds only the retained run record.
        </p>

        <p v-if="describe.error" class="notice notice--bad" role="status"><strong>{{ describe.error }}</strong></p>
        <p v-if="describe.stop_reason" class="notice notice--info" role="status"><strong>Reason:</strong> {{ describe.stop_reason }}</p>
        <p v-if="describe.cleanup_failure" class="notice notice--bad" role="status">
          <strong>The cleanup failed<template v-if="describe.cleanup_failure.activity_type"> in {{ describe.cleanup_failure.activity_type }}</template>:</strong>
          {{ describe.cleanup_failure.type ? `${describe.cleanup_failure.type}: ` : '' }}{{ describe.cleanup_failure.message }}
        </p>
        <p v-if="describe.cleanup_steps !== undefined" class="notice notice--info" role="status">
          <strong>Steps after the cancellation:</strong> {{ describe.cleanup_steps }}
        </p>

        <StepsPanel
          :events="events"
          :waits="waits?.waits"
          :loaded="historyLoaded"
          :loading="historyLoading"
          :error="historyError"
          :has-more="!!historyToken"
          :closed="terminal"
          :closed-at="describe.closed_at ?? null"
          :started-at="describe.started_at ?? null"
          :task-queue="describe.task_queue ?? null"
          @more="loadHistory(true)"
          @retry="loadHistory()"
        />

        <div class="grid grid--two">
          <PanelSection title="Input">
            <PayloadView :value="describe.input" :omitted="describe.payload_previews?.input_omitted" empty-text="No input." />
          </PanelSection>
          <PanelSection title="Result">
            <PayloadView :value="describe.output" :omitted="describe.payload_previews?.output_omitted" :empty-text="terminal ? 'No result.' : 'The run has not finished.'" />
          </PanelSection>
        </div>

        <PanelSection v-if="hasRelatedRuns" title="Related runs">
          <p v-if="describe.continued_from_run_id">
            Continued from
            <RouterLink class="mono" :to="{ name: 'run-selected', params: { instanceId: describe.workflow_id, runId: describe.continued_from_run_id } }">
              {{ describe.continued_from_run_id }}
            </RouterLink>
          </p>
          <div v-if="runsError" class="notice notice--bad" role="alert">
            <p>Could not load runs. {{ errorText(runsError) }}</p>
            <button type="button" class="button button--small" @click="loadRuns()">Retry</button>
          </div>
          <ol v-else-if="runs.length > 1" class="stack" aria-label="Runs of this workflow">
            <li v-for="run in runs" :key="run.run_id">
              <RouterLink
                :to="{ name: 'run-selected', params: { instanceId: describe.workflow_id, runId: run.run_id } }"
                :aria-current="run.run_id === describe.run_id ? 'page' : undefined"
                class="mono"
              >
                Run {{ run.run_number }}
              </RouterLink>
              <StatusBadge :status="run.status" />
              <span v-if="run.is_current_run" class="badge badge--info">Current</span>
              <span class="muted small"><TimeText :value="run.started_at" /></span>
            </li>
          </ol>
          <button v-if="runsToken" type="button" class="button button--small" @click="loadRuns(true)">Load more runs</button>
          <template v-if="parents.length">
            <h3>Started by</h3>
            <ul>
              <li v-for="(rel, index) in parents" :key="index">
                <RouterLink v-if="relLink(rel)" :to="relLink(rel)!">{{ relLink(rel)!.params.instanceId }}</RouterLink>
                <JsonTree v-else :value="rel" :expand-depth="0" />
              </li>
            </ul>
          </template>
        </PanelSection>

        <TabList v-model="tab" :tabs="tabs" label="Run details" base-id="run" />

        <section :id="`run-panel-${tab}`" role="tabpanel" :aria-labelledby="`run-tab-${tab}`" class="tabpanel stack" tabindex="0">
          <template v-if="tab === 'details'">
            <PanelSection title="Summary" :level="3">
              <dl class="details-list">
                <dt>Workflow ID</dt>
                <dd class="mono">{{ describe.workflow_id }}</dd>
                <dt>Run ID</dt>
                <dd class="mono">{{ describe.run_id }}</dd>
                <dt>Run number</dt>
                <dd>{{ describe.run_number ?? '–' }} <span v-if="describe.run_count" class="muted">of {{ describe.run_count }}</span></dd>
                <dt>Namespace</dt>
                <dd>{{ describe.namespace }}</dd>
                <dt>Task queue</dt>
                <dd class="mono">{{ describe.task_queue ?? '–' }}</dd>
                <dt v-if="describe.business_key">Business key</dt>
                <dd v-if="describe.business_key">{{ describe.business_key }}</dd>
                <dt>Started</dt>
                <dd><TimeText :value="describe.started_at" /></dd>
                <dt>Closed</dt>
                <dd><TimeText :value="describe.closed_at" /></dd>
                <dt>Duration</dt>
                <dd>{{ durationBetween(describe.started_at, describe.closed_at) }}{{ describe.closed_at ? '' : ' so far' }}</dd>
                <dt v-if="describe.last_progress_at">Last progress</dt>
                <dd v-if="describe.last_progress_at"><TimeText :value="describe.last_progress_at" /></dd>
                <dt v-if="describe.execution_deadline_at || describe.run_deadline_at">Deadlines</dt>
                <dd v-if="describe.execution_deadline_at || describe.run_deadline_at">
                  Execution <TimeText :value="describe.execution_deadline_at ?? null" />, run <TimeText :value="describe.run_deadline_at ?? null" />
                </dd>
                    <dt>Worker build</dt>
                <dd>{{ describe.compatibility ?? 'Any' }}
                  <span v-if="describe.compatibility_status && describe.compatibility_status !== 'compatible'" class="muted">{{ humanize(describe.compatibility_status) }}</span></dd>
                <dt v-if="describe.archived_at">Archived</dt>
                <dd v-if="describe.archived_at"><TimeText :value="describe.archived_at" /></dd>
                <dt v-if="typeof observation?.history_event_count === 'number'">History</dt>
                <dd v-if="typeof observation?.history_event_count === 'number'">
                  {{ formatNumber(observation.history_event_count) }} events, {{ formatBytes(observation.history_size_bytes) }}
                </dd>
              </dl>
            </PanelSection>

            <PanelSection v-if="waits && !terminal" title="Current waits" :level="3">
              <p v-if="waits.state === 'unavailable'" class="muted">Wait information is unavailable: {{ humanize(waits.unavailable_reason ?? null) }}.</p>
              <p v-else-if="!waits.waits?.length" class="muted">The run is not waiting.</p>
              <ul v-else class="stack">
                <li v-for="(wait, index) in waits.waits" :key="wait.id ?? index">
                  <strong>{{ humanize(wait.kind ?? wait.wait_kind ?? 'wait') }}</strong>
                  <span v-if="wait.summary ?? wait.reason">{{ `: ${wait.summary ?? wait.reason}` }}</span>
                  <span v-if="wait.opened_at ?? wait.started_at" class="muted"> · opened <TimeText :value="wait.opened_at ?? wait.started_at ?? null" /></span>
                  <span v-if="wait.deadline_at" class="muted"> · deadline <TimeText :value="wait.deadline_at" /></span>
                  <JsonTree :value="wait" :expand-depth="0" label="details" />
                </li>
              </ul>
              <p v-if="waits?.has_more" class="muted">More waits exist than the Server returned.</p>
            </PanelSection>
            <PanelSection v-if="failures.length || describe.failure || describe.exception" title="Failures" :level="3">
              <template v-if="describe.failure || describe.exception">
                <p v-if="describe.error"><strong>{{ describe.error }}</strong></p>
                <JsonTree :value="(describe.exception ?? describe.failure) as Json" :expand-depth="2" label="exception" />
              </template>
              <ul v-if="failures.length" class="stack">
                <li v-for="(failure, index) in failures" :key="failure.id ?? index">
                  <strong>{{ failure.exception_class ?? failure.exception_type ?? humanize(failure.failure_category ?? 'failure') }}</strong>
                  <span v-if="failure.message">: {{ failure.message }}</span>
                  <span v-if="failure.created_at ?? failure.recorded_at" class="muted"> · <TimeText :value="failure.created_at ?? failure.recorded_at ?? null" /></span>
                  <JsonTree :value="failure" :expand-depth="0" label="details" />
                </li>
              </ul>
            </PanelSection>
            <div v-if="filled(describe.search_attributes) || filled(describe.memo)" class="grid grid--two">
              <PanelSection v-if="filled(describe.search_attributes)" title="Search attributes" :level="3">
                <PayloadView :value="describe.search_attributes" empty-text="No search attributes." />
              </PanelSection>
              <PanelSection v-if="filled(describe.memo)" title="Memo" :level="3">
                <PayloadView :value="describe.memo" empty-text="No memo." />
              </PanelSection>
            </div>
            <PanelSection title="Declared signals, queries and updates" :level="3">
              <dl class="details-list">
                <dt>Signals</dt>
                <dd>{{ observation?.command_contract?.signals?.join(', ') || 'None declared' }}</dd>
                <dt>Queries</dt>
                <dd>{{ observation?.command_contract?.queries?.join(', ') || 'None declared' }}</dd>
                <dt>Updates</dt>
                <dd>{{ observation?.command_contract?.updates?.join(', ') || 'None declared' }}</dd>
              </dl>
            </PanelSection>
          </template>

          <HistoryPanel
            v-else-if="tab === 'history'"
            :events="events"
            :loading="historyLoading"
            :error="historyError"
            :has-more="!!historyToken"
            :terminal="terminal"
            @more="loadHistory(true)"
            @reload="loadHistory()"
          />

          <template v-else-if="tab === 'activities'">
            <div v-if="activitiesError" class="notice notice--bad" role="alert">
              <p>Could not load activities. {{ errorText(activitiesError) }}</p>
              <button type="button" class="button button--small" @click="loadActivities()">Retry</button>
            </div>
            <ActivitiesPanel
              v-else
              :workflow-id="describe.workflow_id"
              :run-id="describe.run_id"
              :activities="activities ?? []"
              :has-more="!!activitiesToken"
              :loading="activitiesLoading"
              @more="loadActivities(true)"
            />
          </template>

          <template v-else-if="tab === 'signals'">
            <PanelSection title="Received signals" :level="3">
              <p v-if="historyLoading && !historyLoaded" class="muted" role="status">Loading…</p>
              <p v-else-if="signals.length === 0" class="muted">No signals in the loaded history.</p>
              <TableRegion v-else label="Received signals">
                <table class="table">
                  <thead><tr><th scope="col" class="numeric">#</th><th scope="col">Signal</th><th scope="col">Event</th><th scope="col">At</th><th scope="col">Sent by</th><th scope="col">Input</th></tr></thead>
                  <tbody>
                    <tr v-for="signal in signals" :key="signal.sequence">
                      <td class="numeric">{{ signal.sequence }}</td>
                      <th scope="row">{{ signal.name }}</th>
                      <td>
                        {{ signal.eventType }}
                        <span v-if="signal.rejection" class="muted">{{ humanize(signal.rejection) }}</span>
                      </td>
                      <td><TimeText :value="signal.at" /></td>
                      <td>{{ signal.principal ?? '–' }}</td>
                      <td><PayloadView :value="signal.input" empty-text="–" :expand-depth="0" /></td>
                    </tr>
                  </tbody>
                </table>
              </TableRegion>
              <p v-if="historyToken" class="muted">Load more history to see older signals.</p>
            </PanelSection>
            <PanelSection title="Updates" :level="3">
              <p v-if="!describe.updates?.length" class="muted">No updates.</p>
              <TableRegion v-else label="Updates">
                <table class="table">
                  <thead><tr><th scope="col">Update</th><th scope="col">Status</th><th scope="col">Accepted</th><th scope="col">Closed</th><th scope="col"><span class="visually-hidden">Actions</span></th></tr></thead>
                  <tbody>
                    <tr v-for="(update, index) in describe.updates" :key="update.id ?? update.update_id ?? index">
                      <th scope="row">{{ update.update_name ?? update.name ?? '–' }}</th>
                      <td><StatusBadge :status="update.update_status ?? update.status ?? null" /></td>
                      <td><TimeText :value="update.accepted_at ?? null" /></td>
                      <td><TimeText :value="update.closed_at ?? update.applied_at ?? null" /></td>
                      <td>
                        <button v-if="update.id ?? update.update_id" type="button" class="button button--small" @click="openUpdate(String(update.id ?? update.update_id))">
                          Details<span class="visually-hidden"> for update {{ update.update_name ?? update.name }}</span>
                        </button>
                      </td>
                    </tr>
                  </tbody>
                </table>
              </TableRegion>
            </PanelSection>
          </template>

          <template v-else-if="tab === 'commands'">
            <p v-if="!describe.commands?.length" class="muted">No commands recorded.</p>
            <TableRegion v-else label="Command audit">
              <table class="table">
                <thead>
                  <tr><th scope="col" class="numeric">#</th><th scope="col">Command</th><th scope="col">Status</th><th scope="col">Issued by</th><th scope="col">Request</th><th scope="col">Accepted</th><th scope="col">Applied</th></tr>
                </thead>
                <tbody>
                  <tr v-for="command in describe.commands" :key="command.id">
                    <td class="numeric">{{ command.sequence }}</td>
                    <th scope="row">
                      {{ humanize(command.type) }}
                      <span v-if="command.signal_name ?? command.update_name" class="muted"> {{ command.signal_name ?? command.update_name }}</span>
                    </th>
                    <td>
                      <StatusBadge :status="command.status ?? null" />
                      <span v-if="command.outcome" class="muted"> {{ humanize(command.outcome) }}</span>
                      <span v-if="command.rejection_reason" class="muted"> {{ humanize(command.rejection_reason) }}</span>
                    </td>
                    <td>
                      {{ command.principal?.label ?? command.principal_label ?? '–' }}
                      <div class="muted small">{{ command.caller_label }} {{ command.auth_method ? `· ${command.auth_method}` : '' }}</div>
                    </td>
                    <td class="small">
                      <span class="mono">{{ command.request_method }} {{ command.request_path }}</span>
                      <div v-if="command.request_id" class="muted mono">request {{ command.request_id }}</div>
                    </td>
                    <td><TimeText :value="command.accepted_at ?? null" /></td>
                    <td><TimeText :value="command.applied_at ?? null" /></td>
                  </tr>
                </tbody>
              </table>
            </TableRegion>
          </template>

          <template v-else-if="tab === 'timers'">
            <p v-if="historyLoading && !historyLoaded" class="muted" role="status">Loading…</p>
            <p v-else-if="timers.length === 0" class="muted">No timers in the loaded history.</p>
            <TableRegion v-else label="Timers">
              <table class="table">
                <thead><tr><th scope="col">Timer</th><th scope="col">Kind</th><th scope="col">Status</th><th scope="col" class="numeric">Delay</th><th scope="col">Fires at</th><th scope="col">Closed</th></tr></thead>
                <tbody>
                  <tr v-for="timer in timers" :key="timer.id">
                    <th scope="row" class="mono">{{ timer.id }}</th>
                    <td>{{ humanize(timer.kind) }}</td>
                    <td><StatusBadge :status="timer.status === 'fired' ? 'completed' : timer.status === 'cancelled' ? 'cancelled' : 'waiting'" :label="humanize(timer.status)" /></td>
                    <td class="numeric">{{ timer.delaySeconds === null ? '–' : `${timer.delaySeconds} s` }}</td>
                    <td><TimeText :value="timer.fireAt" /></td>
                    <td><TimeText :value="timer.closedAt" /></td>
                  </tr>
                </tbody>
              </table>
            </TableRegion>
            <p v-if="historyToken" class="muted">Load more history to see older timers.</p>
          </template>

          <StreamsPanel v-else-if="tab === 'streams'" :workflow-id="describe.workflow_id" :run-id="describe.run_id" />

          <template v-else-if="tab === 'diagnostics'">
            <div v-if="debugError" class="notice notice--bad" role="alert">
              <p>Could not load the diagnostic. {{ errorText(debugError) }}</p>
              <button type="button" class="button button--small" @click="loadDebug">Retry</button>
            </div>
            <DiagnosticsPanel v-else-if="debug" :debug="debug" />
            <p v-else class="muted" role="status">Loading diagnostic…</p>
          </template>
        </section>
      </template>
    </LoadState>

    <AppDialog :open="updateDetail !== null" :title="`Update ${updateDetail?.id ?? ''}`" size="wide" @close="updateDetail = null">
      <p v-if="updateDetail?.error" class="notice notice--bad" role="alert">{{ updateDetail.error }}</p>
      <p v-else-if="!updateDetail?.data" class="muted" role="status">Loading…</p>
      <JsonTree v-else :value="updateDetail.data" :expand-depth="2" />
      <template #actions>
        <button type="button" class="button" @click="updateDetail = null">Close</button>
      </template>
    </AppDialog>
  </div>
</template>
