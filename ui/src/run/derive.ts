import type {
  ActivityRecord,
  HistoryEvent,
  Json,
  JsonObject,
  RunDebug,
  RunObservation,
  WaitRecord,
  WorkflowDescribe,
} from '@/api/types';
import { formatTimestamp } from '@/lib/format';

/**
 * Pure helpers for the run page. They read only what the Server returned and
 * never infer a value the Server did not send.
 */

function obj(value: Json | undefined): JsonObject | null {
  return value && typeof value === 'object' && !Array.isArray(value) ? value : null;
}

function str(value: Json | undefined): string | null {
  return typeof value === 'string' && value !== '' ? value : null;
}

function num(value: Json | undefined): number | null {
  return typeof value === 'number' && Number.isFinite(value) ? value : null;
}

/** A one-line description of a history event (the event renderer, row 25). */
export function eventSummary(event: HistoryEvent): string {
  const payload = obj(event.payload) ?? {};
  const parts: string[] = [];
  const name =
    str(payload.activity_type) ??
    str(payload.signal_name) ??
    str(payload.update_name) ??
    str(payload.query_name) ??
    str(payload.child_workflow_type) ??
    str(payload.workflow_type);
  if (name && !event.event_type.startsWith('Workflow') && event.event_type !== 'StartAccepted') parts.push(name);
  const delay = num(payload.delay_seconds);
  if (delay !== null) parts.push(`${delay} s`);
  const timerKind = str(payload.timer_kind);
  if (timerKind) parts.push(timerKind.replaceAll('_', ' '));
  const condition = str(payload.condition_key);
  if (condition) parts.push(condition);
  const outcome = str(payload.outcome);
  if (outcome) parts.push(outcome.replaceAll('_', ' '));
  const exception = obj(payload.exception);
  const message = str(payload.message) ?? (exception ? str(exception.message) : null);
  if (message) parts.push(message);
  const reason = str(payload.reason);
  if (reason) parts.push(reason);
  const rejection = str(payload.rejection_reason);
  if (rejection) parts.push(rejection.replaceAll('_', ' '));
  return parts.join(' · ');
}

/**
 * The events that still count. A `SignalRejected` names those that it takes
 * back: the workflow couldn't read the signal, so its wait goes on.
 */
export function standingEvents(events: HistoryEvent[]): HistoryEvent[] {
  const withdrawn = new Set(
    events.flatMap((event) => {
      const listed = event.event_type === 'SignalRejected' ? obj(event.payload)?.withdrawn_history_sequences : null;
      return Array.isArray(listed) ? listed : [];
    }),
  );
  return events.filter((event) => event.event_type === 'SignalReceived' || !withdrawn.has(event.sequence));
}

export interface TimerView {
  id: string;
  status: 'scheduled' | 'fired' | 'cancelled';
  kind: string | null;
  delaySeconds: number | null;
  fireAt: string | null;
  scheduledAt: string | null;
  closedAt: string | null;
  sequence: number | null;
}

/** Timers from the loaded history events (row 29). */
export function timersFromHistory(events: HistoryEvent[]): TimerView[] {
  const timers = new Map<string, TimerView>();
  for (const event of standingEvents(events)) {
    const payload = obj(event.payload);
    if (!payload) continue;
    const id = str(payload.timer_id);
    if (!id || !event.event_type.startsWith('Timer')) continue;
    const current: TimerView = timers.get(id) ?? {
      id,
      status: 'scheduled',
      kind: str(payload.timer_kind),
      delaySeconds: num(payload.delay_seconds),
      fireAt: str(payload.fire_at),
      scheduledAt: null,
      closedAt: null,
      sequence: num(payload.sequence),
    };
    if (event.event_type === 'TimerScheduled') current.scheduledAt = event.timestamp;
    if (event.event_type === 'TimerFired') {
      current.status = 'fired';
      current.closedAt = str(payload.fired_at) ?? event.timestamp;
    }
    if (event.event_type === 'TimerCancelled') {
      current.status = 'cancelled';
      current.closedAt = event.timestamp;
    }
    timers.set(id, current);
  }
  return Array.from(timers.values());
}

export interface SignalView {
  sequence: number;
  name: string;
  at: string | null;
  eventType: string;
  /** Why the Server rejected the signal. */
  rejection: string | null;
  principal: string | null;
  input: Json | undefined;
}

/** Received signals from the loaded history events (row 30). */
export function signalsFromHistory(events: HistoryEvent[]): SignalView[] {
  return standingEvents(events)
    .filter((event) => /^Signal(Received|Applied|Recorded|Rejected)/.test(event.event_type))
    .map((event) => {
      const payload = obj(event.payload) ?? {};
      return {
        sequence: event.sequence,
        name: str(payload.signal_name) ?? str(payload.name) ?? 'Signal',
        at: event.timestamp,
        eventType: event.event_type,
        rejection: str(payload.rejection_reason),
        principal: event.principal?.label ?? null,
        input: payload.arguments ?? payload.input ?? payload.signal_input,
      };
    });
}

/** Thresholds that were Waterline settings, now fixed UI defaults (row 40). */
export const DIAGNOSTIC_DEFAULTS = {
  activityFailureRepeats: 3,
  workflowTaskFailureAttempts: 3,
  conditionWaitSlaSeconds: 300,
} as const;

export interface Diagnostic {
  id: string;
  severity: 'bad' | 'warn' | 'info';
  title: string;
  detail: string;
}

function waitOpenedAt(wait: WaitRecord): string | null {
  return wait.opened_at ?? wait.started_at ?? str(wait.wait_started_at as Json | undefined) ?? null;
}

/**
 * The run diagnostics banner. Server facts come first (findings, history
 * budget pressure, continue-as-new advice, replay blocks); three heuristics
 * Waterline computed in PHP are applied here with fixed thresholds.
 */
export function runDiagnostics(input: {
  describe: WorkflowDescribe | null;
  observation: RunObservation | null;
  debug: RunDebug | null;
  activities: ActivityRecord[] | null;
  now?: Date;
}): Diagnostic[] {
  const { describe, observation, debug, activities } = input;
  const now = input.now ?? new Date();
  const results: Diagnostic[] = [];

  for (const [index, finding] of (debug?.findings ?? []).entries()) {
    const severity = finding.severity === 'error' || finding.severity === 'critical' ? 'bad' : finding.severity === 'info' ? 'info' : 'warn';
    const code = finding.code ?? finding.kind ?? `finding-${index}`;
    results.push({
      id: `finding-${code}-${index}`,
      severity,
      title: (finding.summary ?? code).replaceAll('_', ' '),
      detail: finding.message ?? '',
    });
  }

  const cancellation = describe?.cancellation_request;
  if (cancellation) {
    results.push({
      id: 'cleaning-up',
      severity: 'info',
      title: cancellation.delivered_at ? 'Cleaning up' : 'Cancellation requested',
      detail: [
        cancellation.delivered_at ? null : 'No worker has taken the request yet.',
        `The run closes when its cleanup is done, at ${formatTimestamp(cancellation.cleanup_deadline_at)} at the latest. Terminate closes it now.`,
      ].filter(Boolean).join(' '),
    });
  }

  const pressure = describe?.history_budget_pressure ?? str(observation?.history_budget_pressure as Json | undefined);
  if (pressure && pressure !== 'ok') {
    results.push({
      id: 'history-budget',
      severity: pressure === 'exceeded' || pressure === 'critical' ? 'bad' : 'warn',
      title: 'History budget pressure',
      detail: `The run's history is ${pressure.replaceAll('_', ' ')} against the Server's history budget.`,
    });
  }

  if (describe?.continue_as_new_recommended === true) {
    results.push({
      id: 'continue-as-new',
      severity: 'warn',
      title: 'Continue as new recommended',
      detail: 'The run is close to the history limits. Have the workflow continue as new.',
    });
  }

  const refusal = observation?.continue_as_new_refusal;
  if (refusal) {
    results.push({
      id: 'continue-as-new-refused',
      severity: 'warn',
      title: 'Continue as new refused',
      detail: str(refusal.reason) ?? str(refusal.message) ?? 'The Server refused a continue-as-new request.',
    });
  }

  const attention = describe?.task_attention;
  const blocked = attention?.reason === 'workflow_replay_blocked';
  if (attention && blocked) {
    results.push({
      id: 'replay-blocked',
      severity: 'bad',
      title: `Replay blocked since ${formatTimestamp(attention.blocked_since)}`,
      detail: [
        attention.message,
        attention.next_step,
        `Failed tries: ${attention.consecutive ?? 1}.`,
        attention.next_try_at ? `Next try: ${formatTimestamp(attention.next_try_at)}.` : 'A worker is trying it now.',
      ].filter(Boolean).join(' '),
    });
  } else if (attention?.reason === 'task_hand_out_failed') {
    results.push({
      id: 'hand-out-failed',
      severity: 'bad',
      title: "The Server can't hand out a task of this run",
      detail: [
        attention.message,
        attention.next_try_at ? `Next try: ${formatTimestamp(attention.next_try_at)}.` : null,
        attention.next_step,
      ].filter(Boolean).join(' '),
    });
  } else if (attention) {
    results.push({
      id: 'lease-lost',
      severity: 'warn',
      title: 'Workers keep losing the workflow task',
      detail: `The task's lease ran out ${attention.consecutive ?? 'several'} times in a row before a worker finished it. Look for workers that crash or need too long for it.`,
    });
  }

  const latest = debug?.latest_workflow_task_failure;
  const failures = latest ? num(latest.attempt_count) ?? num(latest.attempt) : null;
  if (!blocked && failures !== null && failures >= DIAGNOSTIC_DEFAULTS.workflowTaskFailureAttempts) {
    results.push({
      id: 'workflow-task-failures',
      severity: 'bad',
      title: 'Workflow task keeps failing',
      detail: `The workflow task failed ${failures} times.`,
    });
  }

  for (const task of blocked ? [] : debug?.pending_workflow_tasks ?? []) {
    const attempts = num(task.attempt_count);
    if (attempts !== null && attempts >= DIAGNOSTIC_DEFAULTS.workflowTaskFailureAttempts && !results.some((item) => item.id === 'workflow-task-failures')) {
      results.push({
        id: 'workflow-task-failures',
        severity: 'bad',
        title: 'Workflow task keeps failing',
        detail: `A pending workflow task is on attempt ${attempts}.`,
      });
    }
  }

  for (const activity of activities ?? []) {
    const failed = (activity.attempts ?? []).filter((attempt) => attempt.status === 'failed').length;
    if (failed >= DIAGNOSTIC_DEFAULTS.activityFailureRepeats) {
      results.push({
        id: `activity-failures-${activity.id}`,
        severity: 'warn',
        title: 'Repeated activity failures',
        detail: `Activity #${activity.sequence} ${activity.type} failed ${failed} attempts.`,
      });
    }
  }

  for (const wait of observation?.current_waits?.waits ?? []) {
    const kind = wait.kind ?? wait.wait_kind;
    const opened = waitOpenedAt(wait);
    if (kind !== 'condition' || !opened) continue;
    const ageSeconds = (now.getTime() - Date.parse(opened)) / 1000;
    if (ageSeconds > DIAGNOSTIC_DEFAULTS.conditionWaitSlaSeconds) {
      results.push({
        id: `condition-wait-${wait.id ?? opened}`,
        severity: 'warn',
        title: 'Condition wait open for a long time',
        detail: `A condition wait${wait.condition_key ? ` on ${wait.condition_key}` : ''} has been open for more than ${DIAGNOSTIC_DEFAULTS.conditionWaitSlaSeconds / 60} minutes.`,
      });
    }
  }

  return results;
}
