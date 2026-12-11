<script setup lang="ts">
/**
 * A keyboard-scrollable region for a wide table. It takes focus so arrow
 * keys scroll it, and its label names the table for screen readers.
 */
defineProps<{ label: string }>();
</script>

<template>
  <div class="table-region" role="region" :aria-label="label" tabindex="0">
    <slot />
  </div>
</template>
