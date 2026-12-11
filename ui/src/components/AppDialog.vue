<script setup lang="ts">
import { nextTick, onBeforeUnmount, ref, useId, watch } from 'vue';

/**
 * A modal built on the native `<dialog>` element, replacing SweetAlert2.
 * `showModal()` makes the page behind it inert; Tab and Shift+Tab are also
 * kept inside the dialog, Escape closes it unless an action is running, and
 * focus returns to the control that opened it.
 */
const props = withDefaults(
  defineProps<{
    open: boolean;
    title: string;
    busy?: boolean;
    size?: 'normal' | 'wide';
  }>(),
  { busy: false, size: 'normal' },
);

const emit = defineEmits<{ close: [] }>();

const dialog = ref<HTMLDialogElement | null>(null);
const titleId = useId();
let opener: HTMLElement | null = null;

const FOCUSABLE =
  'a[href], button:not([disabled]), input:not([disabled]):not([type="hidden"]), select:not([disabled]), textarea:not([disabled]), [tabindex]:not([tabindex="-1"])';

function focusable(): HTMLElement[] {
  return Array.from(dialog.value?.querySelectorAll<HTMLElement>(FOCUSABLE) ?? []).filter(
    (element) => !element.closest('[hidden]'),
  );
}

async function show(): Promise<void> {
  const element = dialog.value;
  if (!element || element.open) return;
  opener = document.activeElement instanceof HTMLElement ? document.activeElement : null;
  if (typeof element.showModal === 'function') element.showModal();
  else element.setAttribute('open', '');
  await nextTick();
  const autofocus = element.querySelector<HTMLElement>('[autofocus], [data-autofocus]');
  // Prefer the first control in the body over the header's close button.
  const firstInBody = focusable().find((item) => item.closest('.dialog__body'));
  (autofocus ?? firstInBody ?? focusable()[0] ?? element).focus();
}

function hide(): void {
  const element = dialog.value;
  if (!element) return;
  if (element.open) {
    if (typeof element.close === 'function') element.close();
    else element.removeAttribute('open');
  }
  if (opener && document.contains(opener)) opener.focus();
  opener = null;
}

function requestClose(): void {
  if (!props.busy) emit('close');
}

function onCancel(event: Event): void {
  // The browser fires `cancel` for Escape. Closing goes through the parent.
  event.preventDefault();
  requestClose();
}

function onKeydown(event: KeyboardEvent): void {
  if (event.key === 'Escape') {
    event.preventDefault();
    requestClose();
    return;
  }
  if (event.key !== 'Tab') return;
  const items = focusable();
  if (items.length === 0) {
    event.preventDefault();
    return;
  }
  const firstItem = items[0]!;
  const lastItem = items[items.length - 1]!;
  const active = document.activeElement;
  if (event.shiftKey && (active === firstItem || active === dialog.value)) {
    event.preventDefault();
    lastItem.focus();
  } else if (!event.shiftKey && active === lastItem) {
    event.preventDefault();
    firstItem.focus();
  }
}

watch(
  () => props.open,
  (open) => {
    if (open) void show();
    else hide();
  },
  { flush: 'post' },
);

onBeforeUnmount(hide);
defineExpose({ titleId });
</script>

<template>
  <dialog
    ref="dialog"
    class="dialog"
    :class="{ 'dialog--wide': size === 'wide' }"
    :aria-labelledby="titleId"
    :aria-busy="busy ? 'true' : undefined"
    @cancel="onCancel"
    @keydown="onKeydown"
  >
    <div v-if="open" class="dialog__panel">
      <header class="dialog__header">
        <h2 :id="titleId" class="dialog__title">{{ title }}</h2>
        <button type="button" class="button button--ghost dialog__close" :disabled="busy" aria-label="Close dialog" @click="requestClose">
          <span aria-hidden="true">×</span>
        </button>
      </header>
      <div class="dialog__body">
        <slot />
      </div>
      <footer v-if="$slots.actions" class="dialog__actions">
        <slot name="actions" />
      </footer>
    </div>
  </dialog>
</template>
