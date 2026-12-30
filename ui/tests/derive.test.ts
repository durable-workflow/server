import { describe, expect, it } from 'vitest';
import type { ActivityRecord, HistoryEvent, RunDebug, RunObservation, WorkflowDescribe } from '@/api/types';
import { formatTimestamp } from '@/lib/format';
import { eventSummary, runDiagnostics, signalsFromHistory, timersFromHistory } from '@/run/derive';

const events: HistoryEvent[] = [
  { sequence: 1, event_type: 'WorkflowStarted', timestamp: '2026-12-11T10:00:00Z', payload: { workflow_type: 'Order' } },
  { sequence: 2, event_type: 'TimerScheduled', timestamp: '2026-12-11T10:00:01Z', payload: { timer_id: 't1', delay_seconds: 30, timer_kind: 'durable_timer' } },
  { sequence: 3, event_type: 'SignalReceived', timestamp: '2026-12-11T10:00:10Z', payload: { signal_name: 'approve', arguments: ['yes'] } },
  { sequence: 4, event_type: 'TimerFired', timestamp: '2026-12-11T10:00:31Z', payload: { timer_id: 't1' } },
] as HistoryEvent[];

describe('history derivations', () => {
  it('summarises events from their payload', () => {
    expect(eventSummary(events[1]!)).toBe('30 s · durable timer');
    expect(eventSummary(events[2]!)).toBe('approve');
  });

  it('pairs timer events', () => {
    expect(timersFromHistory(events)).toEqual([
      expect.objectContaining({ id: 't1', status: 'fired', delaySeconds: 30, scheduledAt: '2026-12-11T10:00:01Z', closedAt: '2026-12-11T10:00:31Z' }),
    ]);
  });

  it('says that a signal was rejected and leaves out what the rejection takes back', () => {
    const event = (sequence: number, event_type: string, payload: HistoryEvent['payload']): HistoryEvent =>
      ({ sequence, event_type, timestamp: '2026-12-11T10:00:00Z', payload });
    const timer = { timer_id: 't1', timer_kind: 'signal_timeout' };
    const rejected = event(5, 'SignalRejected', { signal_name: 'approve', rejection_reason: 'invalid_signal_arguments', withdrawn_history_sequences: [2, 3, 4] });
    const history = [event(1, 'TimerScheduled', timer), event(2, 'SignalReceived', { signal_name: 'approve' }),
      event(3, 'SignalApplied', { signal_name: 'approve' }), event(4, 'TimerCancelled', timer), rejected];
    expect(signalsFromHistory(history).map((signal) => [signal.eventType, signal.rejection])).toEqual([
      ['SignalReceived', null], ['SignalRejected', 'invalid_signal_arguments'],
    ]);
    expect(timersFromHistory(history)).toMatchObject([{ id: 't1', status: 'scheduled' }]);
    expect(eventSummary(rejected)).toBe('approve · invalid signal arguments');
  });

  it('lists received signals with their input', () => {
    expect(signalsFromHistory(events)).toEqual([expect.objectContaining({ name: 'approve', input: ['yes'], sequence: 3 })]);
  });
});

describe('runDiagnostics', () => {
  it('says why a run is blocked, since when, and when the next try is', () => {
    const describe = {
      task_attention: {
        reason: 'workflow_replay_blocked', message: 'replay failed at sequence 1', blocked_since: '2026-12-11T10:00:00Z',
        consecutive: 4, next_try_at: '2026-12-11T10:09:00Z', next_step: 'Run a worker with code that can replay this run.',
      },
    } as unknown as WorkflowDescribe;
    const debug = { latest_workflow_task_failure: { attempt_count: 4 }, pending_workflow_tasks: [{ attempt_count: 4 }] } as unknown as RunDebug;
    const shown = runDiagnostics({ describe, observation: null, debug, activities: [] });
    expect(shown.map((item) => item.id)).toEqual(['replay-blocked']);
    expect(shown[0]!.title).toContain(formatTimestamp('2026-12-11T10:00:00Z'));
    expect(shown[0]!.detail).toBe(
      `replay failed at sequence 1 Run a worker with code that can replay this run. Failed tries: 4. Next try: ${formatTimestamp('2026-12-11T10:09:00Z')}.`,
    );
  });

  it('says why a task cannot be handed out, and when the next try is', () => {
    const attention = { reason: 'task_hand_out_failed', message: "The Server can't hand out the workflow task.", next_try_at: '2026-12-11T10:09:00Z', next_step: 'Terminate the run.' };
    const shown = runDiagnostics({ describe: { task_attention: attention } as unknown as WorkflowDescribe, observation: null, debug: null, activities: [] });
    expect(shown.map((item) => [item.id, item.detail])).toEqual([
      ['hand-out-failed', `The Server can't hand out the workflow task. Next try: ${formatTimestamp('2026-12-11T10:09:00Z')}. Terminate the run.`],
    ]);
  });

  it('says until when a cancelled run may clean up', () => {
    const request = { requested_at: '2026-12-11T10:00:00Z', cleanup_deadline_at: '2026-12-11T10:10:00Z', delivered_at: null as string | null };
    const shown = () => runDiagnostics({
      describe: { cancellation_request: request } as unknown as WorkflowDescribe, observation: null, debug: null, activities: [],
    })[0]!;
    const end = `The run closes when its cleanup is done, at ${formatTimestamp('2026-12-11T10:10:00Z')} at the latest. Terminate closes it now.`;
    expect(shown()).toMatchObject({ title: 'Cancellation requested', detail: `No worker has taken the request yet. ${end}` });
    request.delivered_at = '2026-12-11T10:00:01Z';
    expect(shown()).toMatchObject({ title: 'Cleaning up', detail: end });
  });

  it('does not call an ordinary failure a replay failure', () => {
    const debug = { latest_workflow_task_failure: { attempt_count: 1, replay_blocked: false }, pending_workflow_tasks: [] } as unknown as RunDebug;
    expect(runDiagnostics({ describe: null, observation: null, debug, activities: [] })).toEqual([]);
  });

  it('flags repeated activity failures and long condition waits with the fixed thresholds', () => {
    const activities = [
      { id: 'a1', sequence: 2, type: 'Charge', status: 'running', attempts: [1, 2, 3].map((n) => ({ id: `x${n}`, attempt_number: n, status: 'failed' })) },
    ] as unknown as ActivityRecord[];
    const observation = {
      current_waits: { waits: [{ kind: 'condition', opened_at: '2026-12-11T10:00:00Z', condition_key: 'paid' }] },
    } as unknown as RunObservation;
    const ids = runDiagnostics({ describe: null, observation, debug: null, activities, now: new Date('2026-12-11T10:06:00Z') }).map((item) => item.id);
    expect(ids).toContain('activity-failures-a1');
    expect(ids.some((id) => id.startsWith('condition-wait'))).toBe(true);
  });

  it('stays quiet under the thresholds', () => {
    const observation = { current_waits: { waits: [{ kind: 'condition', opened_at: '2026-12-11T10:00:00Z' }] } } as unknown as RunObservation;
    expect(runDiagnostics({ describe: null, observation, debug: null, activities: [], now: new Date('2026-12-11T10:04:00Z') })).toEqual([]);
  });
});
