<script setup lang="ts">
import { computed } from 'vue';
import JsonTree from './JsonTree.vue';
import type { Json } from '@/api/types';

/**
 * A payload preview (parity row 43). An omitted preview and a protected
 * payload are stated in text; the browser never decodes payload envelopes.
 */
const props = withDefaults(
  defineProps<{ value: unknown; omitted?: boolean; emptyText?: string; expandDepth?: number }>(),
  { omitted: false, emptyText: 'No value.', expandDepth: 2 },
);

const isEnvelope = computed(() => {
  const value = props.value as Json | undefined;
  return !!value && typeof value === 'object' && !Array.isArray(value) && typeof value.codec === 'string' && 'blob' in value;
});
</script>

<template>
  <p v-if="omitted" class="muted">The preview was omitted because the payload is larger than the Server's preview limit. Export the history to read it.</p>
  <p v-else-if="value === undefined || value === null" class="muted">{{ emptyText }}</p>
  <p v-else-if="isEnvelope" class="muted">
    Encoded {{ (value as Record<string, Json>).codec }} payload. The Server did not send a JSON preview for it.
  </p>
  <JsonTree v-else :value="value" :expand-depth="expandDepth" />
</template>
