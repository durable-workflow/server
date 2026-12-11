<script setup lang="ts">
import { computed, onMounted, ref, shallowRef } from 'vue';
import { RouterLink, useRoute, useRouter } from 'vue-router';
import ConfirmDialog from '@/components/ConfirmDialog.vue';
import JsonTree from '@/components/JsonTree.vue';
import LoadState from '@/components/LoadState.vue';
import PanelSection from '@/components/PanelSection.vue';
import StatusBadge from '@/components/StatusBadge.vue';
import TableRegion from '@/components/TableRegion.vue';
import TimeText from '@/components/TimeText.vue';
import type { Json, JsonObject, ScheduleDescribe, ScheduleHistoryEvent } from '@/api/types';
import { useApp } from '@/lib/context';
import { errorText, usePolling, useResource } from '@/lib/composables';
import { asText, formatNumber, humanize } from '@/lib/format';

/**
 * Schedule detail, audit history and commands (parity rows 54 to 56).
 */
const OVERLAP_POLICIES = ['skip', 'buffer_one', 'buffer_all', 'cancel_other', 'terminate_other', 'allow_all'];

const { api, session, announce } = useApp();
const route = useRoute();
const router = useRouter();
const scheduleId = computed(() => String(route.params.scheduleId));

const schedule = useResource<ScheduleDescribe>((signal) => api.schedule(scheduleId.value, { signal }));

const historyEvents = shallowRef<ScheduleHistoryEvent[]>([]);
const historyCursor = ref<number | null>(null);
const historyMore = ref(false);
const historyLoading = ref(false);
const historyError = ref<unknown>(null);

async function loadHistory(more = false): Promise<void> {
  historyLoading.value = true;
  historyError.value = null;
  try {
    const page = await api.scheduleHistory(scheduleId.value, more ? historyCursor.value : null);
    historyEvents.value = more ? [...historyEvents.value, ...page.events] : page.events;
    historyCursor.value = page.next_cursor;
    historyMore.value = page.has_more;
  } catch (error) {
    historyError.value = error;
  } finally {
    historyLoading.value = false;
  }
}

onMounted(() => {
  void schedule.load();
  void loadHistory();
});
usePolling(() => void schedule.load({ quiet: true }), 10000, () => !schedule.loading.value);

const canManage = computed(() => session.can('manage_schedules'));
const data = computed(() => schedule.data.value);
const dispatch = computed(() => {
  const summary = data.value?.dispatch_summary;
  if (!summary || typeof summary !== 'object') return null;
  const outcome = summary.last_outcome && typeof summary.last_outcome === 'object' && !Array.isArray(summary.last_outcome)
    ? (summary.last_outcome as JsonObject)
    : null;
  return { state: String(summary.state ?? 'unavailable'), outcome, buffered: summary.buffered_actions_count as number | null };
});

type Command = 'pause' | 'resume' | 'trigger' | 'backfill' | 'delete';
const command = ref<Command | null>(null);
const overlap = ref('');
const backfillFrom = ref('');
const backfillTo = ref('');
const commandResult = shallowRef<Json | null>(null);

const copy = computed(() => {
  switch (command.value) {
    case 'pause':
      return { title: 'Pause schedule?', message: 'The schedule stops starting runs until it is resumed. Runs already started continue.', label: 'Pause schedule', tone: 'warning' as const, reason: 'Note' };
    case 'resume':
      return { title: 'Resume schedule?', message: 'The schedule starts runs again from its next fire time.', label: 'Resume schedule', tone: 'primary' as const, reason: 'Note' };
    case 'trigger':
      return { title: 'Trigger schedule now?', message: 'This starts one run now, outside the schedule\'s spec.', label: 'Trigger now', tone: 'primary' as const, reason: null };
    case 'backfill':
      return { title: 'Backfill schedule?', message: 'This starts the runs the spec would have started between the two times.', label: 'Start backfill', tone: 'warning' as const, reason: null };
    case 'delete':
      return { title: 'Delete schedule?', message: 'The schedule is deleted and starts no more runs. Runs it already started are not changed.', label: 'Delete schedule', tone: 'danger' as const, reason: null };
    default:
      return { title: '', message: '', label: '', tone: 'primary' as const, reason: null };
  }
});

function open(next: Command): void {
  overlap.value = '';
  backfillFrom.value = '';
  backfillTo.value = '';
  commandResult.value = null;
  command.value = next;
}

async function runCommand(note: string | null): Promise<void> {
  const id = scheduleId.value;
  switch (command.value) {
    case 'pause':
      await api.pauseSchedule(id, note);
      break;
    case 'resume':
      await api.resumeSchedule(id, note);
      break;
    case 'trigger':
      commandResult.value = (await api.triggerSchedule(id, overlap.value || null)) as Json;
      break;
    case 'backfill': {
      const from = new Date(backfillFrom.value);
      const to = new Date(backfillTo.value);
      if (Number.isNaN(from.getTime()) || Number.isNaN(to.getTime())) throw new Error('Enter both backfill times.');
      if (to <= from) throw new Error('The end of the backfill must be after its start.');
      commandResult.value = (await api.backfillSchedule(id, from.toISOString(), to.toISOString(), overlap.value || null)) as Json;
      break;
    }
    case 'delete':
      await api.deleteSchedule(id);
      break;
  }
}

async function commandDone(): Promise<void> {
  const done = command.value;
  command.value = null;
  announce(`${humanize(done ?? 'command')} accepted for schedule ${scheduleId.value}.`);
  if (done === 'delete') {
    await router.push({ name: 'schedules' });
    return;
  }
  void schedule.load({ quiet: true });
  void loadHistory();
}
</script>

<template>
  <div class="page">
    <header class="page__header">
      <div>
        <p class="muted"><RouterLink :to="{ name: 'schedules' }">Schedules</RouterLink></p>
        <h1 class="mono">{{ scheduleId }}</h1>
      </div>
      <div v-if="data && canManage" class="page__actions">
        <button v-if="!data.paused" type="button" class="button button--small button--warning" @click="open('pause')">Pause</button>
        <button v-else type="button" class="button button--small" @click="open('resume')">Resume</button>
        <button type="button" class="button button--small" @click="open('trigger')">Trigger now</button>
        <button type="button" class="button button--small" @click="open('backfill')">Backfill</button>
        <button type="button" class="button button--small button--danger" @click="open('delete')">Delete</button>
      </div>
    </header>

    <LoadState :loading="schedule.loading.value" :error="schedule.error.value" :has-data="!!data" what="the schedule" @retry="schedule.load()">
      <template v-if="data">
        <div class="grid grid--two">
          <PanelSection title="Summary">
            <dl class="details-list">
              <dt>Status</dt>
              <dd><StatusBadge :status="data.paused ? 'paused' : data.status" /></dd>
              <dt v-if="data.note">Note</dt>
              <dd v-if="data.note">{{ data.note }}</dd>
              <dt>Overlap policy</dt>
              <dd>{{ humanize(data.overlap_policy) }}</dd>
              <dt>Next fire</dt>
              <dd><TimeText :value="data.info?.next_fire ?? null" /></dd>
              <dt>Last fire</dt>
              <dd><TimeText :value="data.info?.last_fire ?? null" /></dd>
              <dt>Fires</dt>
              <dd class="numeric">{{ formatNumber(data.info?.fires_count) }}</dd>
              <dt>Failures</dt>
              <dd class="numeric">{{ formatNumber(data.info?.failures_count) }}</dd>
              <dt>Skipped triggers</dt>
              <dd class="numeric">{{ formatNumber(data.info?.skipped_trigger_count) }}</dd>
              <dt v-if="data.info?.last_skip_reason">Last skip</dt>
              <dd v-if="data.info?.last_skip_reason">{{ data.info.last_skip_reason }} · <TimeText :value="data.info.last_skipped_at" /></dd>
              <dt v-if="data.jitter_seconds">Jitter</dt>
              <dd v-if="data.jitter_seconds">{{ data.jitter_seconds }} s</dd>
              <dt>Created</dt>
              <dd><TimeText :value="data.created_at" /></dd>
            </dl>
          </PanelSection>
          <PanelSection title="Last result">
            <p v-if="!dispatch" class="muted">This Server does not report a dispatch summary.</p>
            <p v-else-if="dispatch.state === 'never'" class="muted">The schedule has not started a run yet.</p>
            <p v-else-if="dispatch.state === 'unavailable' || !dispatch.outcome" class="muted">The last dispatch outcome is unavailable.</p>
            <dl v-else class="details-list">
              <dt>Outcome</dt>
              <dd><StatusBadge :status="String(dispatch.outcome.outcome)" /></dd>
              <dt>Recorded</dt>
              <dd><TimeText :value="asText(dispatch.outcome.recorded_at)" /></dd>
              <dt v-if="dispatch.outcome.reason !== null">Reason</dt>
              <dd v-if="dispatch.outcome.reason !== null">{{ dispatch.outcome.reason }}</dd>
              <dt v-if="dispatch.outcome.workflow_instance_id">Run</dt>
              <dd v-if="dispatch.outcome.workflow_instance_id">
                <RouterLink
                  class="mono"
                  :to="dispatch.outcome.workflow_run_id
                    ? { name: 'run-selected', params: { instanceId: String(dispatch.outcome.workflow_instance_id), runId: String(dispatch.outcome.workflow_run_id) } }
                    : { name: 'run', params: { instanceId: String(dispatch.outcome.workflow_instance_id) } }"
                >
                  {{ dispatch.outcome.workflow_instance_id }}
                </RouterLink>
              </dd>
              <dt>Buffered actions</dt>
              <dd class="numeric">{{ formatNumber(dispatch.buffered) }}</dd>
            </dl>
          </PanelSection>
        </div>
        <div class="grid grid--two">
          <PanelSection title="Spec">
            <JsonTree :value="data.spec ?? null" :expand-depth="3" />
          </PanelSection>
          <PanelSection title="Action">
            <JsonTree :value="data.action ?? null" :expand-depth="2" />
          </PanelSection>
        </div>
        <PanelSection title="Recent fires">
          <p v-if="!data.info?.recent_actions?.length" class="muted">No recent fires.</p>
          <ul v-else class="stack">
            <li v-for="(action, index) in data.info.recent_actions" :key="index"><JsonTree :value="action" :expand-depth="1" /></li>
          </ul>
        </PanelSection>
      </template>
    </LoadState>

    <PanelSection title="Audit history">
      <div v-if="historyError" class="notice notice--bad" role="alert">
        <p>Could not load the schedule history. {{ errorText(historyError) }}</p>
        <button type="button" class="button button--small" @click="loadHistory()">Retry</button>
      </div>
      <p v-else-if="!historyLoading && historyEvents.length === 0" class="muted">No history events.</p>
      <TableRegion v-if="historyEvents.length" label="Schedule audit history">
        <table class="table">
          <thead>
            <tr><th scope="col" class="numeric">#</th><th scope="col">Event</th><th scope="col">Recorded</th><th scope="col">Run</th><th scope="col">Payload</th></tr>
          </thead>
          <tbody>
            <tr v-for="event in historyEvents" :key="event.id">
              <td class="numeric">{{ event.sequence }}</td>
              <th scope="row">{{ event.event_type }}</th>
              <td><TimeText :value="event.recorded_at" /></td>
              <td>
                <RouterLink v-if="event.workflow_instance_id" class="mono" :to="{ name: 'run', params: { instanceId: event.workflow_instance_id } }">
                  {{ event.workflow_instance_id }}
                </RouterLink>
                <span v-else class="muted">–</span>
              </td>
              <td><JsonTree :value="event.payload ?? null" :expand-depth="0" /></td>
            </tr>
          </tbody>
        </table>
      </TableRegion>
      <p v-if="historyLoading" class="muted" role="status">Loading history…</p>
      <button v-if="historyMore" type="button" class="button button--small" :disabled="historyLoading" @click="loadHistory(true)">Load more</button>
    </PanelSection>

    <ConfirmDialog
      :open="command !== null"
      :title="copy.title"
      :message="copy.message"
      :confirm-label="copy.label"
      :tone="copy.tone"
      :reason-label="copy.reason"
      :action="runCommand"
      @close="command = null"
      @done="commandDone"
    >
      <div v-if="command === 'trigger' || command === 'backfill'" class="field">
        <label for="schedule-overlap">Overlap policy</label>
        <select id="schedule-overlap" v-model="overlap">
          <option value="">The schedule's policy ({{ humanize(data?.overlap_policy) }})</option>
          <option v-for="policy in OVERLAP_POLICIES" :key="policy" :value="policy">{{ humanize(policy) }}</option>
        </select>
      </div>
      <template v-if="command === 'backfill'">
        <div class="field">
          <label for="backfill-from">From</label>
          <input id="backfill-from" v-model="backfillFrom" type="datetime-local" required />
        </div>
        <div class="field">
          <label for="backfill-to">To</label>
          <input id="backfill-to" v-model="backfillTo" type="datetime-local" required />
        </div>
        <p class="field__hint">Times are in your browser's time zone and are sent to the Server in UTC.</p>
      </template>
    </ConfirmDialog>
  </div>
</template>
