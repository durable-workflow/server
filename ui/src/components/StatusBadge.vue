<script setup lang="ts">
import { computed } from 'vue';
import { humanize, statusTone } from '@/lib/format';

const props = defineProps<{ status: string | null | undefined; label?: string }>();
const tone = computed(() => statusTone(props.status));
</script>

<template>
  <span class="badge" :class="`badge--${tone}`">{{ label ?? humanize(status) }}</span>
</template>
