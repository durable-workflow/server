<script setup lang="ts">
import { computed, ref } from 'vue';
import type { Json } from '@/api/types';

/**
 * A small JSON viewer that replaces vue-json-pretty, which needs
 * `new Function` and so breaks under the CSP. Objects and arrays are
 * disclosure buttons, so the tree works with Tab, Enter and Space. Server
 * preview markers (`$type`) are shown as typed values, and a protected
 * payload is labelled instead of shown.
 */
defineOptions({ name: 'JsonTree' });

const props = withDefaults(
  defineProps<{
    value: unknown;
    label?: string | null;
    depth?: number;
    expandDepth?: number;
  }>(),
  { label: null, depth: 0, expandDepth: 1 },
);

const CHUNK = 100;
const expanded = ref(props.depth < props.expandDepth);
const shown = ref(CHUNK);

const kind = computed(() => {
  const value = props.value as Json | undefined;
  if (value === undefined) return 'undefined';
  if (value === null) return 'null';
  if (Array.isArray(value)) return 'array';
  if (typeof value === 'object') {
    const marker = value.$type;
    if (typeof marker === 'string') return marker === 'protected' ? 'protected' : 'typed';
    return 'object';
  }
  return typeof value;
});

const entries = computed<[string, Json][]>(() => {
  const value = props.value as Json | undefined;
  if (Array.isArray(value)) return value.map((item, index) => [String(index), item]);
  if (value && typeof value === 'object') return Object.entries(value);
  return [];
});

const typedText = computed(() => {
  const value = props.value as Record<string, Json>;
  const marker = String(value.$type);
  const inner = value.value ?? value.base64 ?? value.data ?? null;
  return { marker, text: inner === null ? '' : typeof inner === 'string' ? inner : JSON.stringify(inner) };
});

const summary = computed(() => {
  const count = entries.value.length;
  return kind.value === 'array' ? `Array(${count})` : `{${count} ${count === 1 ? 'key' : 'keys'}}`;
});

function scalarText(value: unknown): string {
  if (value === undefined) return 'undefined';
  if (typeof value === 'string') return JSON.stringify(value);
  return String(value);
}
</script>

<template>
  <div class="json" :class="{ 'json--root': depth === 0 }">
    <template v-if="kind === 'object' || kind === 'array'">
      <button
        type="button"
        class="json__toggle"
        :aria-expanded="expanded ? 'true' : 'false'"
        @click="expanded = !expanded"
      >
        <span class="json__caret" aria-hidden="true">{{ expanded ? '▾' : '▸' }}</span>
        <span v-if="label !== null" class="json__key">{{ label }}:</span>
        <span class="json__summary">{{ summary }}</span>
      </button>
      <ul v-if="expanded && entries.length > 0" class="json__children">
        <li v-for="[key, child] in entries.slice(0, shown)" :key="key">
          <JsonTree :value="child" :label="key" :depth="depth + 1" :expand-depth="expandDepth" />
        </li>
        <li v-if="entries.length > shown">
          <button type="button" class="button button--small" @click="shown += CHUNK">
            Show {{ Math.min(CHUNK, entries.length - shown) }} more of {{ entries.length - shown }}
          </button>
        </li>
      </ul>
    </template>
    <div v-else class="json__leaf">
      <span v-if="label !== null" class="json__key">{{ label }}:</span>
      <span v-if="kind === 'protected'" class="badge badge--warn">Protected payload</span>
      <span v-else-if="kind === 'typed'" class="json__typed">
        <span class="badge badge--muted">{{ typedText.marker }}</span>
        <span class="json__value json__value--string">{{ typedText.text }}</span>
      </span>
      <span v-else class="json__value" :class="`json__value--${kind}`">{{ scalarText(value) }}</span>
    </div>
  </div>
</template>
