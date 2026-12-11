<script setup lang="ts">
/**
 * A keyboard-scrollable region for a wide table. It takes focus so arrow
 * keys scroll it, and its label names the table for screen readers.
 */
import { vFocusable } from '@/lib/focusable';

defineProps<{ label: string }>();
</script>

<template>
  <div v-focusable class="table-region" role="region" :aria-label="label">
    <slot />
  </div>
</template>
