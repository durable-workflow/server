<script setup lang="ts">
import { nextTick, ref } from 'vue';

/**
 * WAI-ARIA tabs: one tab stop for the list, arrow keys, Home and End move
 * between tabs and select them. Panels use `tabPanelId(baseId, key)`.
 */
export interface TabItem {
  key: string;
  label: string;
  count?: number | null;
}

const props = defineProps<{ tabs: TabItem[]; modelValue: string; label: string; baseId: string }>();
const emit = defineEmits<{ 'update:modelValue': [value: string] }>();
const buttons = ref<HTMLButtonElement[]>([]);

function select(index: number): void {
  const tab = props.tabs[index];
  if (!tab) return;
  emit('update:modelValue', tab.key);
  void nextTick(() => buttons.value[index]?.focus());
}

function onKey(event: KeyboardEvent, index: number): void {
  const last = props.tabs.length - 1;
  const target = { ArrowRight: index === last ? 0 : index + 1, ArrowLeft: index === 0 ? last : index - 1, Home: 0, End: last }[event.key];
  if (target === undefined) return;
  event.preventDefault();
  select(target);
}
</script>

<template>
  <div class="tabs" role="tablist" :aria-label="label">
    <button
      v-for="(tab, index) in tabs"
      :id="`${baseId}-tab-${tab.key}`"
      :key="tab.key"
      ref="buttons"
      type="button"
      role="tab"
      class="tabs__tab"
      :aria-selected="tab.key === modelValue ? 'true' : 'false'"
      :aria-controls="`${baseId}-panel-${tab.key}`"
      :tabindex="tab.key === modelValue ? 0 : -1"
      @click="select(index)"
      @keydown="onKey($event, index)"
    >
      {{ tab.label }}<span v-if="tab.count !== undefined && tab.count !== null" class="muted"> ({{ tab.count }})</span>
    </button>
  </div>
</template>
