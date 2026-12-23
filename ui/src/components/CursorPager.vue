<script setup lang="ts">
defineProps<{
  label: string;
  pageNumber: number;
  hasPrevious: boolean;
  hasNext: boolean;
  disabled?: boolean;
}>();

const emit = defineEmits<{ previous: []; next: [] }>();
</script>

<template>
  <nav v-if="hasPrevious || hasNext" class="pager" :aria-label="label">
    <button type="button" class="button button--small" :disabled="disabled || !hasPrevious" @click="emit('previous')">
      Previous
    </button>
    <span class="pager__page">Page {{ pageNumber }}</span>
    <button type="button" class="button button--small" :disabled="disabled || !hasNext" @click="emit('next')">
      Next
    </button>
  </nav>
</template>
