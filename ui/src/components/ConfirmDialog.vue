<script setup lang="ts">
import { ref, useId, watch } from 'vue';
import AppDialog from './AppDialog.vue';
import { ApiError } from '@/api/client';
import { errorText } from '@/lib/composables';

/**
 * Confirmation for one command. `action` runs while the dialog shows a busy
 * state; a refusal stays in the dialog with the entered text preserved. A
 * mutation without a Server answer is reported as an unknown outcome and is
 * never retried automatically.
 */
const props = withDefaults(
  defineProps<{
    open: boolean;
    title: string;
    message: string;
    confirmLabel: string;
    tone?: 'primary' | 'danger' | 'warning';
    reasonLabel?: string | null;
    reasonMaxLength?: number;
    action: (reason: string | null) => Promise<void>;
  }>(),
  { tone: 'primary', reasonLabel: null, reasonMaxLength: 1000 },
);

const emit = defineEmits<{ close: []; done: [] }>();

const reason = ref('');
const busy = ref(false);
const error = ref('');
const reasonId = useId();
const errorId = useId();

watch(
  () => props.open,
  (open) => {
    if (open) {
      reason.value = '';
      error.value = '';
      busy.value = false;
    }
  },
);

async function confirm(): Promise<void> {
  if (busy.value) return;
  busy.value = true;
  error.value = '';
  try {
    await props.action(reason.value.trim() === '' ? null : reason.value.trim());
    busy.value = false;
    emit('done');
  } catch (caught) {
    busy.value = false;
    error.value =
      caught instanceof ApiError && caught.outcomeUnknown
        ? 'The command outcome is unknown. Inspect the run before sending it again.'
        : errorText(caught);
  }
}
</script>

<template>
  <AppDialog :open="open" :title="title" :busy="busy" @close="emit('close')">
    <form :id="`${reasonId}-form`" class="stack" @submit.prevent="confirm">
      <p>{{ message }}</p>
      <div v-if="reasonLabel" class="field">
        <label :for="reasonId">{{ reasonLabel }} <span class="muted">(optional)</span></label>
        <textarea
          :id="reasonId"
          v-model="reason"
          rows="3"
          :maxlength="reasonMaxLength"
          :aria-describedby="error ? errorId : undefined"
          data-autofocus
        />
        <p class="field__hint">{{ reason.length }} / {{ reasonMaxLength }} characters</p>
      </div>
      <slot />
      <p v-if="error" :id="errorId" class="notice notice--bad" role="alert">{{ error }}</p>
    </form>
    <template #actions>
      <button type="button" class="button" :disabled="busy" @click="emit('close')">Close</button>
      <button
        type="submit"
        :form="`${reasonId}-form`"
        class="button"
        :class="`button--${tone}`"
        :disabled="busy"
        :data-autofocus="reasonLabel ? undefined : ''"
      >
        {{ busy ? 'Working…' : confirmLabel }}
      </button>
    </template>
  </AppDialog>
</template>
