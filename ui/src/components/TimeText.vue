<script setup lang="ts">
import { formatTimestamp } from '@/lib/format';

defineProps<{ value: string | null | undefined }>();
</script>

<template>
  <time v-if="value" :datetime="value">{{ formatTimestamp(value) }}</time>
  <span v-else class="muted">–</span>
</template>
