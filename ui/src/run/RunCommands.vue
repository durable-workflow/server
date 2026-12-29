<script setup lang="ts">
import { computed, ref, useId, shallowRef } from 'vue';
import { useRouter } from 'vue-router';
import AppDialog from '@/components/AppDialog.vue';
import ConfirmDialog from '@/components/ConfirmDialog.vue';
import JsonTree from '@/components/JsonTree.vue';
import { ApiError, newRequestId } from '@/api/client';
import type { CommandResponse, Json, RunObservation, WorkflowDescribe } from '@/api/types';
import { useApp } from '@/lib/context';
import { errorText } from '@/lib/composables';

/**
 * Run commands (parity rows 45 to 52). A control is shown only when the
 * session's capabilities allow it and the Server's per-run `actions` say it
 * applies. The Server still authorizes every request.
 */
const props = defineProps<{ describe: WorkflowDescribe; observation: RunObservation | null }>();
const emit = defineEmits<{ changed: [] }>();

const { api, session, announce } = useApp();
const router = useRouter();

const actions = computed(() => props.describe.actions ?? {});
const canWrite = computed(() => session.can('write_workflows'));
const workflowId = computed(() => props.describe.workflow_id);
const runId = computed(() => props.describe.run_id);

const show = computed(() => ({
  query: session.can('query') && actions.value.can_query === true,
  signal: canWrite.value && actions.value.can_signal === true,
  update: canWrite.value && actions.value.can_update === true,
  repair: canWrite.value && actions.value.can_repair === true,
  wake: canWrite.value && actions.value.can_repair === true && props.describe.status === 'waiting',
  cancel: canWrite.value && actions.value.can_cancel === true && !props.describe.cancellation_request,
  terminate: canWrite.value && actions.value.can_terminate === true,
  archive: canWrite.value && actions.value.can_archive === true,
  redrive: canWrite.value && actions.value.can_redrive === true,
  export: session.serverHas('history_export'),
}));

const exportUrl = computed(() => api.historyExportUrl(workflowId.value, runId.value));

// Query, signal and update share one dialog with a name and JSON arguments.
type Interactive = 'query' | 'signal' | 'update';
const interactive = ref<Interactive | null>(null);
const targetName = ref('');
const argsText = ref('[]');
const waitFor = ref<'accepted' | 'completed'>('completed');
// v-model on a number input yields a number once the field holds one.
const waitTimeout = ref<string | number>('');
const requestId = ref('');
const busy = ref(false);
const formError = ref('');
const queryResult = shallowRef<{ name: string; result: Json } | null>(null);
const formId = useId();

const declared = computed(() => {
  const contract = props.observation?.command_contract;
  return {
    query: contract?.queries ?? [],
    signal: contract?.signals ?? [],
    update: contract?.updates ?? [],
  };
});

function openInteractive(kind: Interactive): void {
  interactive.value = kind;
  targetName.value = declared.value[kind][0] ?? '';
  argsText.value = '[]';
  waitFor.value = 'completed';
  waitTimeout.value = '';
  // One request ID per dialog, so resubmitting after an unknown outcome is
  // recognised by the Server as the same command.
  requestId.value = newRequestId();
  formError.value = '';
  queryResult.value = null;
}

function parseArgs(): Json[] | null {
  try {
    const parsed = JSON.parse(argsText.value.trim() === '' ? '[]' : argsText.value) as Json;
    if (!Array.isArray(parsed)) {
      formError.value = 'Arguments must be a JSON array, for example ["approved", 3].';
      return null;
    }
    return parsed;
  } catch {
    formError.value = 'Arguments are not valid JSON.';
    return null;
  }
}

function commandError(caught: unknown, kind: string): string {
  if (caught instanceof ApiError && caught.outcomeUnknown) {
    return 'The command outcome is unknown. Inspect the run before sending it again. Sending it from this dialog reuses the same request ID.';
  }
  if (caught instanceof ApiError && caught.reason === 'historical_run_command_rejected') {
    return 'Commands apply only to the current run. Open the current run and try again.';
  }
  return errorText(caught) || `The ${kind} was rejected.`;
}

async function submitInteractive(): Promise<void> {
  const kind = interactive.value;
  if (!kind || busy.value) return;
  formError.value = '';
  if (targetName.value.trim() === '') {
    formError.value = `Enter the ${kind} name.`;
    return;
  }
  const input = parseArgs();
  if (!input) return;
  let timeout: number | null = null;
  if (kind === 'update' && String(waitTimeout.value).trim() !== '') {
    timeout = Number(waitTimeout.value);
    if (!Number.isInteger(timeout) || timeout < 1) {
      formError.value = 'The wait timeout must be a whole number of seconds.';
      return;
    }
  }
  busy.value = true;
  try {
    let response: CommandResponse;
    if (kind === 'query') {
      response = await api.query(workflowId.value, runId.value, targetName.value.trim(), input);
      queryResult.value = { name: response.query_name ?? targetName.value, result: response.result ?? null };
      announce(`Query ${targetName.value} answered.`);
      return;
    }
    if (kind === 'signal') {
      response = await api.signal(workflowId.value, runId.value, targetName.value.trim(), input, requestId.value);
      announce(`Signal ${targetName.value} recorded.`);
    } else {
      response = await api.updateWorkflow(workflowId.value, runId.value, targetName.value.trim(), {
        input,
        wait_for: waitFor.value,
        wait_timeout_seconds: timeout,
        request_id: requestId.value,
      });
      announce(
        response.wait_timed_out
          ? `Update ${targetName.value} was accepted, and the wait ended before a worker completed it.`
          : `Update ${targetName.value} ${response.update_status === 'accepted' ? 'accepted' : 'completed'}.`,
      );
    }
    interactive.value = null;
    emit('changed');
  } catch (caught) {
    formError.value = commandError(caught, kind);
  } finally {
    busy.value = false;
  }
}

// Commands that only need a confirmation, and an optional reason.
type Confirmed = 'repair' | 'wake' | 'cancel' | 'terminate' | 'archive' | 'redrive';
const confirmed = ref<Confirmed | null>(null);
let redriveRequestId = '';

const copy: Record<Confirmed, { title: string; message: string; label: string; tone: 'primary' | 'danger' | 'warning'; reason: boolean }> = {
  repair: {
    title: 'Repair run?',
    message: 'The Server offers the run\'s next task to a worker now, and creates it again if it\'s missing. It does not restart an activity that is already running.',
    label: 'Repair run',
    tone: 'primary',
    reason: false,
  },
  wake: {
    title: 'Wake waiting run?',
    message: 'The Server schedules one new workflow task for this waiting run so a worker can re-evaluate its waits. Use this when a worker fix should unblock a waiting run.',
    label: 'Wake run',
    tone: 'primary',
    reason: false,
  },
  cancel: {
    title: 'Cancel run?',
    message: 'This asks the workflow to stop. It can clean up first and has 10 minutes for that, then the Server closes the run.',
    label: 'Cancel run',
    tone: 'warning',
    reason: true,
  },
  terminate: {
    title: 'Terminate run?',
    message: 'This closes the run at once. The workflow can\'t clean up. External side effects that already completed are not undone.',
    label: 'Terminate run',
    tone: 'danger',
    reason: true,
  },
  archive: {
    title: 'Archive run?',
    message: 'This marks the selected closed run as archived. Its durable history and command audit trail are kept.',
    label: 'Archive run',
    tone: 'primary',
    reason: true,
  },
  redrive: {
    title: 'Redrive run?',
    message: "This starts a new run that reuses the failed run's completed steps and runs again from the step that failed. Completed activities are not run again.",
    label: 'Redrive run',
    tone: 'primary',
    reason: false,
  },
};

function openConfirmed(kind: Confirmed): void {
  if (kind === 'redrive') redriveRequestId = newRequestId();
  confirmed.value = kind;
}

const lastResponse = shallowRef<CommandResponse | null>(null);

async function runConfirmed(reason: string | null): Promise<void> {
  const kind = confirmed.value;
  if (!kind) return;
  switch (kind) {
    case 'repair':
      lastResponse.value = await api.repair(workflowId.value, runId.value);
      break;
    case 'wake':
      lastResponse.value = await api.repair(workflowId.value, runId.value, { wake: true });
      break;
    case 'cancel':
      lastResponse.value = await api.cancel(workflowId.value, runId.value, reason);
      break;
    case 'terminate':
      lastResponse.value = await api.terminate(workflowId.value, runId.value, reason);
      break;
    case 'archive':
      lastResponse.value = await api.archive(workflowId.value, runId.value, reason);
      break;
    case 'redrive':
      lastResponse.value = await api.redrive(workflowId.value, runId.value, redriveRequestId);
      break;
  }
}

async function confirmedDone(): Promise<void> {
  const kind = confirmed.value;
  confirmed.value = null;
  const response = lastResponse.value;
  const messages: Record<Confirmed, string> = {
    repair: response?.outcome === 'repair_dispatched' ? 'The run\'s next task is offered now.' : 'Repair recorded. No new task was needed.',
    wake: response?.outcome === 'repair_dispatched' ? 'A new workflow task was scheduled for the waiting run.' : 'No new workflow task was needed.',
    // The Server says why no cleanup ran.
    cancel: response?.outcome === 'cancelled' ? ['Run cancelled.', response.message].filter(Boolean).join(' ') : 'Cancellation requested.',
    terminate: 'Terminate recorded.',
    archive: response?.outcome === 'archive_not_needed' ? 'The run was already archived.' : 'Run archived.',
    redrive: 'Redrive started a new run from the failed run\'s completed steps.',
  };
  if (kind) announce(messages[kind]);
  if (kind === 'redrive' && response?.run_id) {
    await router.push({ name: 'run-selected', params: { instanceId: workflowId.value, runId: response.run_id } });
    return;
  }
  emit('changed');
}

const anyControl = computed(() => Object.values(show.value).some(Boolean));
</script>

<template>
  <div v-if="anyControl" class="button-row" role="group" aria-label="Run commands">
    <button v-if="show.query" type="button" class="button button--small" @click="openInteractive('query')">Query</button>
    <button v-if="show.signal" type="button" class="button button--small" @click="openInteractive('signal')">Signal</button>
    <button v-if="show.update" type="button" class="button button--small" @click="openInteractive('update')">Update</button>
    <a v-if="show.export" class="button button--small" :href="exportUrl" download>Export history</a>
    <button v-if="show.repair" type="button" class="button button--small" @click="openConfirmed('repair')">Repair</button>
    <button v-if="show.wake" type="button" class="button button--small" @click="openConfirmed('wake')">Wake</button>
    <button v-if="show.redrive" type="button" class="button button--small" @click="openConfirmed('redrive')">Redrive</button>
    <button v-if="show.archive" type="button" class="button button--small" @click="openConfirmed('archive')">Archive</button>
    <button v-if="show.cancel" type="button" class="button button--small button--warning" @click="openConfirmed('cancel')">Cancel</button>
    <button v-if="show.terminate" type="button" class="button button--small button--danger" @click="openConfirmed('terminate')">Terminate</button>
  </div>
  <p v-if="!canWrite && session.can('read_workflows')" class="muted small">This session can read runs but not change them.</p>

  <AppDialog
    :open="interactive !== null"
    :title="interactive === 'query' ? 'Query run' : interactive === 'signal' ? 'Signal run' : 'Update run'"
    :busy="busy"
    size="wide"
    @close="interactive = null"
  >
    <form :id="formId" class="stack" @submit.prevent="submitInteractive">
      <div class="field">
        <label :for="`${formId}-name`">{{ interactive === 'query' ? 'Query' : interactive === 'signal' ? 'Signal' : 'Update' }} name</label>
        <input :id="`${formId}-name`" v-model="targetName" type="text" :list="`${formId}-names`" autocomplete="off" required data-autofocus />
        <datalist :id="`${formId}-names`">
          <option v-for="name in interactive ? declared[interactive] : []" :key="name" :value="name" />
        </datalist>
        <p v-if="interactive && declared[interactive].length" class="field__hint">Declared: {{ declared[interactive].join(', ') }}</p>
      </div>
      <div class="field">
        <label :for="`${formId}-args`">Arguments (JSON array)</label>
        <textarea :id="`${formId}-args`" v-model="argsText" rows="5" spellcheck="false" />
        <p class="field__hint">The Server encodes plain JSON arguments. Protected (encrypted) input cannot be written here.</p>
      </div>
      <template v-if="interactive === 'update'">
        <div class="field">
          <label :for="`${formId}-wait`">Wait for</label>
          <select :id="`${formId}-wait`" v-model="waitFor">
            <option value="completed">Completed by the worker</option>
            <option value="accepted">Accepted by the Server</option>
          </select>
        </div>
        <div class="field">
          <label :for="`${formId}-timeout`">Wait timeout in seconds <span class="muted">(optional)</span></label>
          <input :id="`${formId}-timeout`" v-model="waitTimeout" type="number" min="1" step="1" />
        </div>
      </template>
      <p v-if="interactive !== 'query'" class="field__hint">Request ID <code>{{ requestId }}</code></p>
      <p v-if="formError" class="notice notice--bad" role="alert">{{ formError }}</p>
      <div v-if="queryResult" role="status">
        <h3>Result of {{ queryResult.name }}</h3>
        <JsonTree :value="queryResult.result" :expand-depth="2" />
      </div>
    </form>
    <template #actions>
      <button type="button" class="button" :disabled="busy" @click="interactive = null">Close</button>
      <button type="submit" :form="formId" class="button button--primary" :disabled="busy">
        {{ busy ? 'Sending…' : interactive === 'query' ? 'Run query' : interactive === 'signal' ? 'Send signal' : 'Send update' }}
      </button>
    </template>
  </AppDialog>

  <ConfirmDialog
    :open="confirmed !== null"
    :title="confirmed ? copy[confirmed].title : ''"
    :message="confirmed ? copy[confirmed].message : ''"
    :confirm-label="confirmed ? copy[confirmed].label : ''"
    :tone="confirmed ? copy[confirmed].tone : 'primary'"
    :reason-label="confirmed && copy[confirmed].reason ? 'Reason' : null"
    :action="runConfirmed"
    @close="confirmed = null"
    @done="confirmedDone"
  />
</template>
