<script setup lang="ts">
import JsonTree from '@/components/JsonTree.vue';
import TimeText from '@/components/TimeText.vue';
import type { HistoryEvent } from '@/api/types';
import { errorText } from '@/lib/composables';
import { eventSummary } from './derive';

/**
 * History events with Load more (parity row 25). Loading more appends to the
 * events already shown; nothing loaded is dropped.
 */
defineProps<{
  events: HistoryEvent[];
  loading: boolean;
  error: unknown;
  hasMore: boolean;
  terminal: boolean;
}>();
const emit = defineEmits<{ more: []; reload: [] }>();
</script>

<template>
  <div class="stack">
    <div class="button-row">
      <span class="muted">{{ events.length }} events loaded</span>
      <button type="button" class="button button--small" :disabled="loading" @click="emit('reload')">
        {{ terminal ? 'Reload history' : 'Reload, including new events' }}
      </button>
    </div>
    <div v-if="error" class="notice notice--bad" role="alert">
      <p>Could not load history. {{ errorText(error) }}</p>
      <button type="button" class="button button--small" @click="hasMore ? emit('more') : emit('reload')">Retry</button>
    </div>
    <p v-if="!loading && !error && events.length === 0" class="muted">No history events are retained for this run.</p>
    <ol class="history" aria-label="History events">
      <li v-for="event in events" :key="event.sequence" class="history-event">
        <div class="history-event__head">
          <span class="mono muted">#{{ event.sequence }}</span>
          <strong>{{ event.event_type }}</strong>
          <span>{{ eventSummary(event) }}</span>
          <span class="muted small"><TimeText :value="event.timestamp" /></span>
          <span v-if="event.principal?.label" class="muted small">by {{ event.principal.label }}</span>
        </div>
        <details>
          <summary>Payload<span class="visually-hidden"> of event {{ event.sequence }}</span></summary>
          <JsonTree :value="event.payload ?? null" :expand-depth="1" />
        </details>
      </li>
    </ol>
    <p v-if="loading" class="muted" role="status">Loading history…</p>
    <button v-if="hasMore" type="button" class="button button--small" :disabled="loading" @click="emit('more')">Load more events</button>
  </div>
</template>
