import type { HistoryEvent, Json, JsonObject, WaitRecord } from '@/api/types';
import { asText, durationBetween, humanize } from '@/lib/format';
import { standingEvents } from './derive';

/**
 * What a run did, one entry per step, from its history: activities, waits,
 * child workflows, service calls, and the signals and updates it received.
 */
export type StepState =
  | 'completed'
  | 'failed'
  | 'cancelled'
  | 'timed-out'
  | 'running'
  | 'waiting'
  | 'queued'
  | 'retrying'
  | 'received'
  | 'rejected'
  | 'unfinished';

export interface Step {
  id: string;
  name: string;
  /** What kind of step it is, when the name alone doesn't say so. */
  kind: string | null;
  state: StepState;
  /** The failure message, or what the step waits for. */
  detail: string | null;
  /** When an open wait ends. */
  until: string | null;
  start: string | null;
  end: string | null;
  attempt: number;
  child: { workflowId: string; runId: string | null } | null;
}

export const STEP_LABELS: Record<StepState, string> = {
  completed: 'Completed',
  failed: 'Failed',
  cancelled: 'Cancelled',
  'timed-out': 'Timed out',
  running: 'Running',
  waiting: 'Waiting',
  queued: 'Waiting for a worker',
  retrying: 'Retrying',
  received: 'Received',
  rejected: 'Rejected',
  unfinished: 'Not finished',
};

const OPEN: ReadonlySet<StepState> = new Set(['running', 'waiting', 'queued', 'retrying']);

function payloadOf(event: HistoryEvent): JsonObject {
  const value: Json | undefined = event.payload;
  return value && typeof value === 'object' && !Array.isArray(value) ? value : {};
}

/** `30 seconds`, `2 minutes`, `1 hour 30 minutes`. */
export function spokenDuration(seconds: number): string {
  const units: Array<[string, number]> = [['day', 86400], ['hour', 3600], ['minute', 60], ['second', 1]];
  const parts: string[] = [];
  let rest = Math.max(0, Math.round(seconds));
  for (const [unit, size] of units) {
    const count = Math.floor(rest / size);
    if (count === 0) continue;
    parts.push(`${count} ${unit}${count === 1 ? '' : 's'}`);
    rest -= count * size;
  }
  return parts.slice(0, 2).join(' ') || '0 seconds';
}

function number(value: Json | undefined): number | null {
  return typeof value === 'number' && Number.isFinite(value) ? value : null;
}

/** The wait's name before its key was recorded, or for a wait without one. */
const waitName = (key: string | null) => (key ? `Wait for ${key}` : 'Wait for a condition');

/**
 * Build the steps in the order they began. `closed` says the run is over: a
 * step still open then didn't finish.
 */
export function stepsFromHistory(events: HistoryEvent[], closed: boolean): Step[] {
  const steps = new Map<string, Step>();

  function step(id: string, name: string, kind: string | null, state: StepState, at: string | null): Step {
    const found = steps.get(id);
    if (found) return found;
    const created: Step = { id, name, kind, state, detail: null, until: null, start: at, end: null, attempt: 1, child: null };
    steps.set(id, created);
    return created;
  }

  function finish(target: Step, state: StepState, at: string | null, detail: string | null = null): void {
    target.state = state;
    target.end = at;
    target.until = null;
    target.detail = detail;
  }

  for (const event of standingEvents(events)) {
    const data = payloadOf(event);
    const at = event.timestamp;
    const type = event.event_type;
    const sequence = number(data.sequence);

    if (type.startsWith('Activity')) {
      const id = asText(data.activity_execution_id);
      const name = asText(data.activity_type);
      if (!id || !name) continue;
      const known = steps.has(`activity-${id}`);
      const activity = step(`activity-${id}`, name, null, 'queued', at);
      if (type === 'ActivityStarted') {
        const attempt = number(data.attempt_number) ?? 1;
        if (attempt === 1 || !known) activity.start = at;
        activity.attempt = attempt;
        activity.state = 'running';
        activity.until = null;
      } else if (type === 'ActivityRetryScheduled') {
        activity.state = 'retrying';
        activity.detail = asText(data.message);
        activity.until = asText(data.retry_available_at);
      } else if (type === 'ActivityCompleted') finish(activity, 'completed', at);
      else if (type === 'ActivityFailed') finish(activity, 'failed', at, asText(data.message));
      else if (type === 'ActivityTimedOut') finish(activity, 'timed-out', at, asText(data.message));
      else if (type === 'ActivityCancelled') finish(activity, 'cancelled', at);
      continue;
    }

    if (type.startsWith('Timer')) {
      const id = asText(data.timer_id);
      if (!id) continue;
      const kind = asText(data.timer_kind);
      // A timeout belongs to the wait it limits, which is already a step.
      if (kind && kind !== 'durable_timer') {
        const wait = steps.get(waitId(data)) ?? steps.get(`signal-wait-${sequence}`);
        if (wait && type === 'TimerScheduled') wait.until = asText(data.fire_at);
        if (wait && type === 'TimerFired' && OPEN.has(wait.state)) finish(wait, 'timed-out', at);
        continue;
      }
      const delay = number(data.delay_seconds);
      const timer = step(`timer-${id}`, delay === null ? 'Wait' : `Wait ${spokenDuration(delay)}`, null, 'waiting', at);
      if (type === 'TimerScheduled') timer.until = asText(data.fire_at);
      if (type === 'TimerFired') finish(timer, 'completed', at);
      if (type === 'TimerCancelled') finish(timer, 'cancelled', at);
      continue;
    }

    if (type.startsWith('ConditionWait')) {
      const wait = step(waitId(data), waitName(asText(data.condition_key)), null, 'waiting', at);
      if (type === 'ConditionWaitOpened') {
        // A signal that didn't satisfy the condition opens the same wait again.
        wait.state = 'waiting';
        wait.end = null;
      }
      if (type === 'ConditionWaitSatisfied') finish(wait, 'completed', at);
      if (type === 'ConditionWaitTimedOut') finish(wait, 'timed-out', at);
      if (type === 'ConditionWaitCancelled') finish(wait, 'cancelled', at);
      continue;
    }

    const signal = asText(data.signal_name);
    if (type === 'SignalWaitOpened') step(`signal-wait-${sequence}`, `Wait for signal ${signal ?? ''}`.trim(), null, 'waiting', at);
    if (type === 'SignalWaitCancelled' || (type === 'SignalApplied' && sequence !== null)) {
      const wait = steps.get(`signal-wait-${sequence}`);
      if (wait) finish(wait, type === 'SignalApplied' ? 'completed' : 'cancelled', at);
    }
    if (type === 'SignalReceived') {
      const received = step(`signal-${asText(data.signal_id) ?? event.sequence}`, signal ?? 'Signal', 'signal', 'received', at);
      received.end = at;
    }
    if (type === 'SignalRejected') {
      const rejected = steps.get(`signal-${asText(data.signal_id)}`);
      if (rejected) finish(rejected, 'rejected', at, humanize(asText(data.rejection_reason)));
    }

    if (type === 'UpdateAccepted' || type === 'UpdateApplied' || type === 'UpdateCompleted') {
      const id = `update-${asText(data.update_id) ?? asText(data.workflow_command_id) ?? event.sequence}`;
      const update = step(id, asText(data.update_name) ?? 'Update', 'update', 'waiting', at);
      if (type === 'UpdateCompleted') {
        const message = asText(data.message);
        finish(update, message ? 'failed' : 'completed', at, message);
      }
    }

    if (type === 'ChildWorkflowScheduled' || type.startsWith('ChildRun')) {
      const id = asText(data.child_call_id) ?? asText(data.workflow_link_id) ?? asText(data.child_workflow_run_id);
      if (!id) continue;
      const child = step(`child-${id}`, asText(data.child_workflow_type) ?? 'Child workflow', 'child workflow', 'running', at);
      const workflowId = asText(data.child_workflow_instance_id);
      if (workflowId) child.child = { workflowId, runId: asText(data.child_workflow_run_id) };
      if (type === 'ChildRunStarted') {
        child.state = 'running';
        child.end = null;
      }
      if (type === 'ChildRunCompleted') finish(child, 'completed', at);
      if (type === 'ChildRunFailed') finish(child, 'failed', at, asText(data.message));
      if (type === 'ChildRunCancelled' || type === 'ChildRunTerminated') finish(child, 'cancelled', at);
    }

    if (type.startsWith('ServiceCall') || type === 'ServiceOperationScheduled') {
      const name = [asText(data.service_name), asText(data.operation_name)].filter(Boolean).join('.') || 'Service call';
      const call = step(`service-${sequence ?? asText(data.service_call_id) ?? event.sequence}`, name, 'service call', 'running', at);
      if (type === 'ServiceCallCompleted') finish(call, 'completed', at);
      if (type === 'ServiceCallFailed') finish(call, 'failed', at, asText(data.message) ?? asText(data.failure_message));
      if (type === 'ServiceCallCancelled') finish(call, 'cancelled', at);
    }
  }

  const list = Array.from(steps.values());
  if (closed) {
    for (const item of list) {
      if (!OPEN.has(item.state)) continue;
      item.state = 'unfinished';
      item.until = null;
    }
  }
  return list;
}

/**
 * History holds an activity's first ten attempts. The wait of an activity that
 * is past them knows its latest attempt, its last error and when it goes on.
 */
export function withLatestAttempts(steps: Step[], waits: WaitRecord[]): Step[] {
  const byActivity = new Map(waits.map((wait) => [`activity-${wait.dependency_id}`, wait]));
  return steps.map((item) => {
    const wait = byActivity.get(item.id);
    const failure = wait?.last_failure;
    if (!wait || !failure || !OPEN.has(item.state)) return item;
    const retrying = wait.kind === 'activity_retry' && wait.task_status === 'ready';
    const attempt = (retrying ? failure.attempt : wait.attempt_number) ?? item.attempt;
    // The history was read after the observation, so it knows more.
    if (attempt < item.attempt || (attempt === item.attempt && !retrying)) return item;
    return {
      ...item,
      attempt,
      state: retrying ? 'retrying' : 'running',
      detail: failure.message ?? item.detail,
      until: retrying ? (failure.next_attempt_at ?? null) : null,
    };
  });
}

function waitId(data: JsonObject): string {
  return `wait-${asText(data.condition_wait_occurrence_id) ?? asText(data.condition_wait_id) ?? String(data.sequence)}`;
}

export interface StepBar {
  x: number;
  width: number;
}

/** Each step's place in the run's time, in hundredths of the whole. */
export function stepBars(steps: Step[], now: string | null): Map<string, StepBar> {
  const end = (item: Step) => Date.parse(item.end ?? now ?? new Date().toISOString());
  const timed = steps.filter((item) => item.start && !Number.isNaN(Date.parse(item.start)));
  const from = Math.min(...timed.map((item) => Date.parse(item.start!)));
  const span = Math.max(1, Math.max(...timed.map(end)) - from);
  return new Map(
    timed.map((item) => {
      const width = Math.min(100, Math.max(1.5, ((end(item) - Date.parse(item.start!)) / span) * 100));
      const x = Math.min(100 - width, ((Date.parse(item.start!) - from) / span) * 100);
      return [item.id, { x, width }];
    }),
  );
}

/** How long a step took, or has taken so far; nothing for a moment in time. */
export function stepDuration(item: Step, closed: boolean): string {
  if (item.state === 'received' || item.state === 'rejected' || !item.start) return '';
  if (item.state === 'unfinished' || (closed && !item.end)) return '';
  const text = durationBetween(item.start, item.end);
  return text === '0s' ? '<1s' : text;
}
