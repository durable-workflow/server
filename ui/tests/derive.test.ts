import { describe, expect, it } from 'vitest';
import type { ActivityRecord, HistoryEvent, RunObservation } from '@/api/types';
import { eventSummary, runDiagnostics, signalsFromHistory, timelineRows, timersFromHistory } from '@/run/derive';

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

  it('lists received signals with their input', () => {
    expect(signalsFromHistory(events)).toEqual([expect.objectContaining({ name: 'approve', input: ['yes'], sequence: 3 })]);
  });

  it('builds timeline rows in start order', () => {
    const activities = [
      { id: 'a1', sequence: 5, type: 'Charge', status: 'completed', started_at: '2026-12-11T10:00:05Z', closed_at: '2026-12-11T10:00:06Z' },
    ] as ActivityRecord[];
    const rows = timelineRows(activities, timersFromHistory(events));
    expect(rows.map((row) => row.id)).toEqual(['timer-t1', 'activity-a1']);
  });
});

describe('runDiagnostics', () => {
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
