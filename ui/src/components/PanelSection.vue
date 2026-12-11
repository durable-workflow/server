<script setup lang="ts">
import { useId } from 'vue';

withDefaults(defineProps<{ title: string; level?: 2 | 3 }>(), { level: 2 });
const headingId = useId();
</script>

<template>
  <section class="panel" :aria-labelledby="headingId">
    <header class="panel__header">
      <component :is="`h${level}`" :id="headingId" class="panel__title">{{ title }}</component>
      <div v-if="$slots.actions" class="panel__actions"><slot name="actions" /></div>
    </header>
    <div class="panel__body">
      <slot />
    </div>
  </section>
</template>
