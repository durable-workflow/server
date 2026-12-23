<script setup lang="ts">
import { ref, shallowRef } from 'vue';
import AppDialog from '@/components/AppDialog.vue';
import JsonTree from '@/components/JsonTree.vue';
import StatusBadge from '@/components/StatusBadge.vue';
import TableRegion from '@/components/TableRegion.vue';
import TimeText from '@/components/TimeText.vue';
import type { ActivityRecord, ActivityResult } from '@/api/types';
import { useApp } from '@/lib/context';
import { errorText } from '@/lib/composables';
import { durationBetween, humanize } from '@/lib/format';

/**
 * Activities with attempts, retry policy, heartbeats and failures (rows 33
 * and 35), and result inspection (row 34). The browser cannot decode an Avro
 * result envelope, so it shows the Server's JSON preview when there is one.
 */
const props = defineProps<{
  workflowId: string;
  runId: string;
  activities: ActivityRecord[];
  hasMore: boolean;
  loading: boolean;
}>();
const emit = defineEmits<{ more: [] }>();

const { api, session } = useApp();
const resultFor = shallowRef<ActivityRecord | null>(null);
const result = shallowRef<ActivityResult | null>(null);
const resultError = ref('');

async function openResult(activity: ActivityRecord): Promise<void> {
  resultFor.value = activity;
  result.value = null;
  resultError.value = '';
  try {
    result.value = await api.activityResult(props.workflowId, props.runId, activity.id);
  } catch (error) {
    resultError.value = errorText(error);
  }
}

function failedAttempts(activity: ActivityRecord): number {
  const failed = (activity.attempts ?? []).filter((attempt) => attempt.status === 'failed' || attempt.status === 'expired').length;
  // The Server lists the first and the latest attempts of a long row.
  return Math.max(failed, activity.last_failure?.attempt ?? 0);
}

function unlimited(activity: ActivityRecord): boolean {
  const policy = activity.retry_policy;
  return !!policy && typeof policy === 'object' && !Array.isArray(policy) && policy.max_attempts === null;
}
</script>

<template>
  <div class="stack">
    <p v-if="activities.length === 0 && !loading" class="muted">This run has no activities.</p>
    <TableRegion v-else label="Activities">
      <table class="table">
        <thead>
          <tr>
            <th scope="col" class="numeric">#</th>
            <th scope="col">Activity</th>
            <th scope="col">Status</th>
            <th scope="col" class="numeric">Attempts</th>
            <th scope="col">Task queue</th>
            <th scope="col">Started</th>
            <th scope="col" class="numeric">Duration</th>
            <th scope="col">Last heartbeat</th>
            <th scope="col">Details</th>
          </tr>
        </thead>
        <tbody>
          <tr v-for="activity in activities" :key="activity.id">
            <td class="numeric">{{ activity.sequence }}</td>
            <th scope="row">
              {{ activity.type }}
              <span v-if="activity.local_activity" class="badge badge--muted">Local</span>
            </th>
            <td><StatusBadge :status="activity.status" /></td>
            <td class="numeric">
              {{ activity.attempt_count ?? activity.attempts?.length ?? 0 }}
              <span v-if="failedAttempts(activity)" class="muted">({{ failedAttempts(activity) }} failed)</span>
            </td>
            <td class="mono">{{ activity.queue ?? '–' }}</td>
            <td><TimeText :value="activity.started_at ?? null" /></td>
            <td class="numeric">{{ durationBetween(activity.started_at, activity.closed_at) }}</td>
            <td><TimeText :value="activity.last_heartbeat_at ?? null" /></td>
            <td>
              <p v-if="activity.last_failure">
                Attempt {{ activity.last_failure.attempt }} failed: {{ activity.last_failure.message ?? humanize(activity.last_failure.kind ?? 'failure') }}
                <span v-if="activity.last_failure.next_attempt_at" class="muted">· next attempt <TimeText :value="activity.last_failure.next_attempt_at" /></span>
              </p>
              <details>
                <summary>Attempts and retry policy<span class="visually-hidden"> for activity {{ activity.sequence }}</span></summary>
                <h3>Retry policy</h3>
                <p v-if="unlimited(activity)">No limit on attempts.</p>
                <JsonTree :value="activity.retry_policy ?? null" />
                <h3>Attempts</h3>
                <ul>
                  <li v-for="attempt in activity.attempts ?? []" :key="attempt.id">
                    Attempt {{ attempt.attempt_number }}: {{ humanize(attempt.status) }}
                    <span v-if="attempt.failure_reason" class="muted">· {{ attempt.failure_reason }}</span>
                    <span v-if="attempt.stop_reason" class="muted">· {{ humanize(attempt.stop_reason) }}</span>
                    <span class="muted">· <TimeText :value="attempt.started_at ?? null" /></span>
                  </li>
                </ul>
                <template v-if="activity.failure">
                  <h3>Failure</h3>
                  <JsonTree :value="activity.failure" />
                </template>
                <template v-if="activity.last_heartbeat_progress">
                  <h3>Last heartbeat progress</h3>
                  <JsonTree :value="activity.last_heartbeat_progress" />
                </template>
              </details>
              <button
                v-if="activity.status === 'completed' && session.serverHas('workflow_activity_result_inspection')"
                type="button"
                class="button button--small"
                @click="openResult(activity)"
              >
                View result<span class="visually-hidden"> of activity {{ activity.sequence }}</span>
              </button>
            </td>
          </tr>
        </tbody>
      </table>
    </TableRegion>
    <p v-if="loading" class="muted" role="status">Loading activities…</p>
    <button v-if="hasMore" type="button" class="button button--small" :disabled="loading" @click="emit('more')">Load more activities</button>

    <AppDialog :open="resultFor !== null" :title="`Result of activity #${resultFor?.sequence ?? ''} ${resultFor?.type ?? ''}`" size="wide" @close="resultFor = null">
      <p v-if="resultError" class="notice notice--bad" role="alert">{{ resultError }}</p>
      <p v-else-if="!result" class="muted" role="status">Loading…</p>
      <template v-else>
        <p v-if="result.available === false" class="muted">The result is not available: {{ humanize(result.reason ?? result.state ?? 'unavailable') }}.</p>
        <template v-else-if="result.result_preview !== undefined">
          <p v-if="result.result_preview_truncated" class="notice notice--info">The preview is shortened. Export the history for the full value.</p>
          <JsonTree :value="result.result_preview" :expand-depth="2" />
        </template>
        <p v-else-if="result.result_preview_unavailable_reason" class="muted">
          No preview: {{ humanize(result.result_preview_unavailable_reason) }}.
        </p>
        <p v-else class="muted">
          The result is an encoded payload, and this Server does not send a JSON preview for it yet. Export the history to read it.
        </p>
      </template>
      <template #actions>
        <button type="button" class="button" @click="resultFor = null">Close</button>
      </template>
    </AppDialog>
  </div>
</template>
