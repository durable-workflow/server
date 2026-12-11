<script setup lang="ts">
import { onMounted, ref, shallowRef } from 'vue';
import JsonTree from '@/components/JsonTree.vue';
import type { Json, StreamList, StreamSummary } from '@/api/types';
import { useApp } from '@/lib/context';
import { errorText } from '@/lib/composables';

/** Workflow streams and message streams (parity row 42). */
const props = defineProps<{ workflowId: string; runId: string }>();
const { api, session } = useApp();

const workflowStreams = shallowRef<StreamList | null>(null);
const messageStreams = shallowRef<StreamList | null>(null);
const error = ref('');
const opened = shallowRef<Record<string, Json | string>>({});

async function load(): Promise<void> {
  error.value = '';
  try {
    const [streams, messages] = await Promise.all([
      session.serverHas('workflow_streams') ? api.streams(props.workflowId, props.runId) : Promise.resolve(null),
      session.serverHas('message_streams') ? api.messageStreams(props.workflowId) : Promise.resolve(null),
    ]);
    workflowStreams.value = streams;
    messageStreams.value = messages;
  } catch (caught) {
    error.value = errorText(caught);
  }
}

function streamName(stream: StreamSummary): string {
  return String(stream.name ?? stream.stream ?? 'stream');
}

async function openStream(kind: 'workflow' | 'message', stream: StreamSummary): Promise<void> {
  const name = streamName(stream);
  const key = `${kind}:${name}`;
  try {
    opened.value = {
      ...opened.value,
      [key]: kind === 'workflow' ? await api.streamItems(props.workflowId, props.runId, name) : await api.messageStream(props.workflowId, name),
    };
  } catch (caught) {
    opened.value = { ...opened.value, [key]: errorText(caught) };
  }
}

onMounted(load);
</script>

<template>
  <div class="stack">
    <div v-if="error" class="notice notice--bad" role="alert">
      <p>Could not load streams. {{ error }}</p>
      <button type="button" class="button button--small" @click="load">Retry</button>
    </div>
    <template v-for="group in [{ kind: 'workflow' as const, title: 'Workflow streams', list: workflowStreams }, { kind: 'message' as const, title: 'Message streams', list: messageStreams }]" :key="group.kind">
      <h3>{{ group.title }}</h3>
      <p v-if="!group.list" class="muted">Not available from this Server.</p>
      <p v-else-if="group.list.streams.length === 0" class="muted">No {{ group.title.toLowerCase() }}.</p>
      <ul v-else class="stack">
        <li v-for="stream in group.list.streams" :key="streamName(stream)">
          <strong class="mono">{{ streamName(stream) }}</strong>
          <button type="button" class="button button--small" @click="openStream(group.kind, stream)">
            Show items<span class="visually-hidden"> of {{ streamName(stream) }}</span>
          </button>
          <JsonTree :value="stream" :expand-depth="0" label="summary" />
          <template v-if="opened[`${group.kind}:${streamName(stream)}`] !== undefined">
            <p v-if="typeof opened[`${group.kind}:${streamName(stream)}`] === 'string'" class="notice notice--bad" role="alert">
              {{ opened[`${group.kind}:${streamName(stream)}`] }}
            </p>
            <JsonTree v-else :value="opened[`${group.kind}:${streamName(stream)}`] as Json" :expand-depth="2" />
          </template>
        </li>
      </ul>
    </template>
  </div>
</template>
