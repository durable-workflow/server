import { mount, RouterLinkStub } from '@vue/test-utils';
import { describe, expect, it } from 'vitest';
import type { HistoryEvent, JsonObject } from '@/api/types';
import StepsPanel from '@/run/StepsPanel.vue';
import { spokenDuration, stepBars, stepDuration, stepsFromHistory, withLatestAttempts } from '@/run/steps';
import { axeViolations } from './helpers';

/** History events at the given seconds after 10:00:00. */
function history(...entries: Array<[number, string, JsonObject]>): HistoryEvent[] {
  return entries.map(([seconds, event_type, payload], index) => ({
    sequence: index + 1,
    event_type,
    timestamp: new Date(Date.parse('2026-12-22T10:00:00Z') + seconds * 1000).toISOString(),
    payload,
  }));
}

const charge = { activity_execution_id: 'a1', activity_type: 'charge', sequence: 1 };
const ship = { activity_execution_id: 'a2', activity_type: 'ship', sequence: 3 };
const order: Array<[number, string, JsonObject]> = [
  [0, 'WorkflowStarted', { workflow_type: 'order' }],
  [0, 'ActivityScheduled', charge],
  [1, 'ActivityStarted', { ...charge, attempt_number: 1 }],
  [2, 'ActivityCompleted', { ...charge, attempt_number: 1 }],
  [2, 'TimerScheduled', { timer_id: 't1', sequence: 2, delay_seconds: 30, fire_at: '2026-12-22T10:00:32Z' }],
];

const summary = (events: HistoryEvent[], closed = false) => stepsFromHistory(events, closed).map((step) => [step.name, step.state]);

describe('steps from history', () => {
  it('names each step and says what is open', () => {
    const steps = stepsFromHistory(history(...order), false);
    expect(steps.map((step) => [step.name, step.state, step.until])).toEqual([
      ['charge', 'completed', null],
      ['Wait 30 seconds', 'waiting', '2026-12-22T10:00:32Z'],
    ]);
    expect(steps[0]).toMatchObject({ start: '2026-12-22T10:00:01.000Z', end: '2026-12-22T10:00:02.000Z' });
  });

  it('shows a scheduled activity as waiting for a worker', () => {
    expect(summary(history(...order, [32, 'TimerFired', { timer_id: 't1', sequence: 2 }], [32, 'ActivityScheduled', ship])).slice(1)).toEqual([
      ['Wait 30 seconds', 'completed'],
      ['ship', 'queued'],
    ]);
  });

  it('shows a signal that the workflow could not read, and the wait that goes on', () => {
    const timeout = { timer_id: 't1', timer_kind: 'signal_timeout', sequence: 1 };
    const events: Array<[number, string, JsonObject]> = [
      [0, 'SignalWaitOpened', { signal_name: 'approve', sequence: 1 }],
      [0, 'TimerScheduled', { ...timeout, fire_at: '2026-12-22T10:10:00Z' }],
      [1, 'SignalReceived', { signal_id: 's1', signal_name: 'approve' }],
      [1, 'SignalApplied', { signal_id: 's1', signal_name: 'approve', sequence: 1 }],
      [1, 'TimerCancelled', timeout],
      [2, 'SignalRejected', { signal_id: 's1', signal_name: 'approve', rejection_reason: 'invalid_signal_arguments', withdrawn_history_sequences: [3, 4, 5] }],
    ];
    expect(stepsFromHistory(history(...events), false)).toMatchObject([
      { name: 'Wait for signal approve', state: 'waiting', until: '2026-12-22T10:10:00Z' },
      { name: 'approve', state: 'rejected', detail: 'Invalid signal arguments' },
    ]);
    events.push([3, 'SignalReceived', { signal_id: 's2', signal_name: 'approve' }], [3, 'SignalApplied', { signal_id: 's2', signal_name: 'approve', sequence: 1 }]);
    expect(summary(history(...events))).toEqual([
      ['Wait for signal approve', 'completed'],
      ['approve', 'rejected'],
      ['approve', 'received'],
    ]);
  });

  it('keeps one step for an activity that is retried, and its error until it succeeds', () => {
    const events: Array<[number, string, JsonObject]> = [
      [0, 'ActivityScheduled', charge],
      [0, 'ActivityStarted', { ...charge, attempt_number: 1 }],
      [1, 'ActivityRetryScheduled', { ...charge, message: 'Card service is down', retry_available_at: '2026-12-22T10:00:03Z' }],
    ];
    expect(stepsFromHistory(history(...events), false)).toMatchObject([
      { state: 'retrying', detail: 'Card service is down', until: '2026-12-22T10:00:03Z' },
    ]);
    events.push([3, 'ActivityStarted', { ...charge, attempt_number: 2 }]);
    expect(stepsFromHistory(history(...events), false)).toMatchObject([{ state: 'running', attempt: 2, detail: 'Card service is down' }]);
    events.push([4, 'ActivityCompleted', { ...charge, attempt_number: 2 }]);
    expect(stepsFromHistory(history(...events), false)).toMatchObject([
      { state: 'completed', attempt: 2, detail: null, start: '2026-12-22T10:00:00.000Z', end: '2026-12-22T10:00:04.000Z' },
    ]);
  });

  it('folds a timeout into the wait it limits', () => {
    const wait = { condition_wait_occurrence_id: 'w0', condition_key: 'approved', sequence: 1 };
    const timeout = { ...wait, timer_id: 't9', timer_kind: 'condition_timeout', delay_seconds: 5, fire_at: '2026-12-22T10:00:05Z' };
    const open = history([0, 'ConditionWaitOpened', wait], [0, 'TimerScheduled', timeout]);
    expect(stepsFromHistory(open, false)).toMatchObject([{ name: 'Wait for approved', state: 'waiting', until: '2026-12-22T10:00:05Z' }]);
    expect(summary([...open, ...history([5, 'TimerFired', timeout])])).toEqual([['Wait for approved', 'timed-out']]);
    expect(
      summary([
        ...open,
        ...history([2, 'SignalReceived', { signal_id: 's1', signal_name: 'approve' }], [2, 'ConditionWaitSatisfied', wait], [2, 'TimerCancelled', timeout]),
      ]),
    ).toEqual([['Wait for approved', 'completed'], ['approve', 'received']]);
  });

  it('keeps a reopened wait as one step', () => {
    const wait = { condition_wait_occurrence_id: 'w0', condition_key: 'three votes' };
    expect(
      summary(history(
        [0, 'ConditionWaitOpened', { ...wait, condition_wait_id: 'c1' }],
        [1, 'SignalReceived', { signal_id: 's1', signal_name: 'vote' }],
        [1, 'ConditionWaitOpened', { ...wait, condition_wait_id: 'c2' }],
      )),
    ).toEqual([['Wait for three votes', 'waiting'], ['vote', 'received']]);
  });

  it('links a child workflow and shows its failure', () => {
    const child = { child_call_id: 'c1', child_workflow_type: 'invoice', child_workflow_instance_id: 'inv-1', child_workflow_run_id: 'r1' };
    expect(
      stepsFromHistory(history([0, 'ChildWorkflowScheduled', child], [0, 'ChildRunStarted', child], [1, 'ChildRunFailed', { ...child, message: 'No address' }]), false),
    ).toMatchObject([{ name: 'invoice', state: 'failed', detail: 'No address', child: { workflowId: 'inv-1', runId: 'r1' } }]);
  });

  it('says that an open step of a closed run did not finish', () => {
    const steps = stepsFromHistory(history(...order), true);
    expect(steps[1]).toMatchObject({ state: 'unfinished', until: null });
    expect(stepDuration(steps[1]!, true)).toBe('');
  });

  it('takes the attempts after the tenth from the wait', () => {
    const steps = stepsFromHistory(history(
      [0, 'ActivityScheduled', charge],
      [1, 'ActivityStarted', { ...charge, attempt_number: 10 }],
      [2, 'ActivityRetryScheduled', { ...charge, message: 'refused', retry_available_at: '2026-12-22T10:01:42Z' }],
    ), false);
    const failure = { attempt: 50, kind: 'failure', message: 'still refused', next_attempt_at: '2026-12-22T11:00:00Z' };
    const wait = { dependency_id: 'a1', kind: 'activity_retry', task_status: 'ready', attempt_number: 51, last_failure: failure };
    expect(withLatestAttempts(steps, [wait])[0]).toMatchObject({ state: 'retrying', attempt: 50, detail: 'still refused', until: '2026-12-22T11:00:00Z' });
    expect(withLatestAttempts(steps, [{ ...wait, task_status: 'leased' }])[0]).toMatchObject({ state: 'running', attempt: 51, detail: 'still refused', until: null });
    // A wait that is older than the history changes nothing.
    expect(withLatestAttempts(steps, [{ ...wait, last_failure: { ...failure, attempt: 9 } }])[0]).toEqual(steps[0]);
    expect(withLatestAttempts(steps, [{ ...wait, dependency_id: 'other' }])).toEqual(steps);
  });

  it('places the bars inside the run', () => {
    const bars = stepBars(stepsFromHistory(history(...order), false), '2026-12-22T10:00:21Z');
    expect(bars.get('activity-a1')).toEqual({ x: 0, width: 5 });
    expect(bars.get('timer-t1')).toEqual({ x: 5, width: 95 });
  });

  it('writes durations as words', () => {
    expect([30, 1, 60, 5400, 86400, 0].map(spokenDuration)).toEqual(['30 seconds', '1 second', '1 minute', '1 hour 30 minutes', '1 day', '0 seconds']);
  });
});

describe('StepsPanel', () => {
  const props = { loaded: true, loading: false, error: null, hasMore: false, closed: false, closedAt: null, startedAt: '2026-12-22T10:00:00Z', taskQueue: 'orders' };
  const global = { stubs: { RouterLink: RouterLinkStub } };

  it('shows the steps without axe violations or inline styles', async () => {
    const wrapper = mount(StepsPanel, { props: { ...props, events: history(...order) }, global, attachTo: document.body });
    expect(wrapper.findAll('li').map((item) => item.text())).toEqual([
      expect.stringMatching(/charge.*Completed.*10:00:01.*1s/s),
      expect.stringMatching(/Wait 30 seconds.*Waiting.*until 10:00:32.*10:00:02/s),
    ]);
    expect(wrapper.html()).not.toMatch(/\sstyle=/);
    expect(await axeViolations(document.body)).toEqual([]);
    wrapper.unmount();
  });

  it('says what a run without steps needs', () => {
    const wrapper = mount(StepsPanel, { props: { ...props, events: [] }, global });
    expect(wrapper.text()).toContain('The run starts when a worker on task queue orders takes it.');
  });

  it('gives the date for a step on another day', () => {
    const wrapper = mount(StepsPanel, { props: { ...props, events: history(...order, [172800, 'ActivityStarted', ship]) }, global });
    expect(wrapper.findAll('li')[2]!.text()).toContain('24 Dec, 10:00:00');
  });
});
