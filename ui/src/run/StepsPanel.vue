<script setup lang="ts">
import { computed } from 'vue';
import { RouterLink } from 'vue-router';
import PanelSection from '@/components/PanelSection.vue';
import type { HistoryEvent, WaitRecord } from '@/api/types';
import { errorText } from '@/lib/composables';
import { formatClock, formatDay } from '@/lib/format';
import { STEP_LABELS, stepBars, stepDuration, stepsFromHistory, withLatestAttempts, type Step, type StepState } from './steps';

/** The run as a list of steps: what it did, what it's doing, and what failed. */
const props = defineProps<{
  events: HistoryEvent[];
  waits?: WaitRecord[];
  loaded: boolean;
  loading: boolean;
  error: unknown;
  hasMore: boolean;
  closed: boolean;
  closedAt: string | null;
  startedAt: string | null;
  taskQueue: string | null;
}>();
const emit = defineEmits<{ more: []; retry: [] }>();

const steps = computed(() => withLatestAttempts(stepsFromHistory(props.events, props.closed && !props.hasMore), props.waits ?? []));
const bars = computed(() => stepBars(steps.value, props.closedAt));
const firstDay = computed(() => formatDay(props.startedAt ?? steps.value[0]?.start ?? null));

const TONES: Record<StepState, string> = {
  completed: 'ok',
  received: 'ok',
  failed: 'bad',
  rejected: 'bad',
  'timed-out': 'warn',
  retrying: 'warn',
  cancelled: 'muted',
  unfinished: 'muted',
  running: 'info',
  waiting: 'info',
  queued: 'info',
};
const MARKS: Record<StepState, string> = {
  completed: 'M3.5 8.5l3 3 6-7',
  received: 'M8 3v9M4 8.5L8 12.5l4-4',
  failed: 'M4 4l8 8M12 4l-8 8',
  rejected: 'M4 4l8 8M12 4l-8 8',
  'timed-out': 'M8 4v5M8 12v.2',
  retrying: 'M12.5 8a4.5 4.5 0 1 1-1.5-3.4M12.5 2.5v3h-3',
  cancelled: 'M4 8h8',
  unfinished: 'M4 8h8',
  running: 'M6 4l6 4-6 4z',
  waiting: 'M8 1.8a6.2 6.2 0 1 0 0 12.4A6.2 6.2 0 0 0 8 1.8M8 4.8V8l2.2 1.4',
  queued: 'M8 1.8a6.2 6.2 0 1 0 0 12.4A6.2 6.2 0 0 0 8 1.8M8 4.8V8l2.2 1.4',
};

function clock(value: string | null): string {
  if (!value) return '';
  const day = formatDay(value);
  return day === firstDay.value ? formatClock(value) : `${day.replace(/ \d{4}$/, '')}, ${formatClock(value)}`;
}

function note(step: Step): string {
  if (step.until) return step.state === 'retrying' ? `next attempt ${clock(step.until)}` : `until ${clock(step.until)}`;
  return '';
}
</script>

<template>
  <PanelSection title="Steps">
    <template #actions>
      <span class="muted small">{{ firstDay }}, times in UTC</span>
    </template>
    <div v-if="error" class="notice notice--bad" role="alert">
      <p>Could not load the steps. {{ errorText(error) }}</p>
      <button type="button" class="button button--small" @click="emit('retry')">Retry</button>
    </div>
    <p v-else-if="!loaded" class="muted" role="status">Loading steps…</p>
    <p v-else-if="steps.length === 0 && closed" class="muted">The run closed without a step.</p>
    <p v-else-if="steps.length === 0" class="muted">
      No steps yet. The run starts when a worker on task queue <code>{{ taskQueue ?? 'default' }}</code> takes it.
    </p>
    <ol v-else class="steps" aria-label="Steps of this run">
      <li v-for="step in steps" :key="step.id" class="step" :class="`step--${TONES[step.state]}`">
        <svg class="step__mark" viewBox="0 0 16 16" aria-hidden="true"><path :d="MARKS[step.state]" /></svg>
        <div class="step__what">
          <RouterLink
            v-if="step.child"
            class="step__name"
            :to="step.child.runId
              ? { name: 'run-selected', params: { instanceId: step.child.workflowId, runId: step.child.runId } }
              : { name: 'run', params: { instanceId: step.child.workflowId } }"
          >{{ step.name }}</RouterLink>
          <span v-else class="step__name">{{ step.name }}</span>
          <span v-if="step.kind" class="muted small">{{ ` ${step.kind}` }}</span>
          <p v-if="step.detail" class="step__detail">{{ step.detail }}</p>
        </div>
        <div class="step__state">
          <span class="step__label">{{ STEP_LABELS[step.state] }}</span>
          <span v-if="step.attempt > 1" class="muted small">{{ ` attempt ${step.attempt}` }}</span>
          <span v-if="note(step)" class="muted small">{{ ` ${note(step)}` }}</span>
        </div>
        <svg class="step__bar" viewBox="0 0 100 8" preserveAspectRatio="none" aria-hidden="true">
          <rect v-if="bars.get(step.id)" :x="bars.get(step.id)!.x" y="0" :width="bars.get(step.id)!.width" height="8" />
        </svg>
        <time v-if="step.start" class="step__time" :datetime="step.start">{{ clock(step.start) }}</time>
        <span class="step__duration">{{ stepDuration(step, closed) }}</span>
      </li>
    </ol>
    <button v-if="hasMore" type="button" class="button button--small" :disabled="loading" @click="emit('more')">
      {{ loading ? 'Loading…' : 'Load more steps' }}
    </button>
  </PanelSection>
</template>
