<script setup lang="ts">
import { errorText } from '@/lib/composables';

/**
 * Loading, failed and empty states for one read. Failed reads keep a Retry
 * action (parity row 21); an empty result is stated, never shown as zero.
 */
withDefaults(
  defineProps<{
    loading: boolean;
    error: unknown;
    empty?: boolean;
    emptyText?: string;
    hasData?: boolean;
    what?: string;
  }>(),
  { empty: false, emptyText: 'Nothing to show.', hasData: false, what: 'this data' },
);

const emit = defineEmits<{ retry: [] }>();
</script>

<template>
  <div class="load-state">
    <div v-if="error" class="notice notice--bad" role="alert">
      <p><strong>Could not load {{ what }}.</strong> {{ errorText(error) }}</p>
      <button type="button" class="button button--small" @click="emit('retry')">Retry</button>
    </div>
    <p v-if="loading && !hasData" class="muted" role="status">Loading {{ what }}…</p>
    <p v-else-if="!loading && !error && empty" class="muted empty">{{ emptyText }}</p>
    <slot v-if="!empty && (hasData || (!loading && !error))" />
  </div>
</template>
