<script setup lang="ts">
import JsonTree from '@/components/JsonTree.vue';
import PanelSection from '@/components/PanelSection.vue';
import StatusBadge from '@/components/StatusBadge.vue';
import type { RunDebug } from '@/api/types';
import { humanize } from '@/lib/format';

/**
 * The Server's bounded run diagnostic (rows 24, 35, 36 and 41): liveness,
 * task problems, pending tasks and activities, routing, compatibility and the
 * cancellation cascade.
 */
defineProps<{ debug: RunDebug }>();
</script>

<template>
  <div class="stack">
    <p>
      Diagnostic status <StatusBadge :status="debug.diagnostic_status === 'healthy' ? 'ok' : debug.diagnostic_status" :label="humanize(debug.diagnostic_status)" />
    </p>
    <PanelSection title="Findings" :level="3">
      <p v-if="!debug.findings?.length" class="muted">No findings.</p>
      <ul v-else>
        <li v-for="(finding, index) in debug.findings" :key="index">
          <StatusBadge :status="finding.severity ?? 'info'" />
          <strong>{{ humanize(finding.summary ?? finding.code ?? finding.kind ?? 'finding') }}</strong>
          <span v-if="finding.message"> {{ finding.message }}</span>
        </li>
      </ul>
    </PanelSection>
    <PanelSection title="Task problems and liveness" :level="3">
      <dl class="details-list">
        <dt>Liveness</dt>
        <dd>{{ humanize(debug.execution?.liveness_state ?? null) }} <span class="muted">{{ debug.execution?.liveness_reason }}</span></dd>
        <dt>Repair attention</dt>
        <dd>{{ debug.execution?.repair_attention ? 'Yes' : 'No' }}</dd>
        <dt>Task problem</dt>
        <dd>{{ debug.execution?.task_problem ? 'Yes' : 'No' }}</dd>
      </dl>
      <template v-if="debug.latest_workflow_task_failure">
        <h4>Latest workflow task failure</h4>
        <JsonTree :value="debug.latest_workflow_task_failure" />
      </template>
    </PanelSection>
    <PanelSection title="Pending workflow tasks" :level="3">
      <p v-if="!debug.pending_workflow_tasks?.length" class="muted">None.</p>
      <JsonTree v-else :value="debug.pending_workflow_tasks" :expand-depth="2" />
    </PanelSection>
    <PanelSection title="Pending activities" :level="3">
      <p v-if="!debug.pending_activities?.length" class="muted">None.</p>
      <JsonTree v-else :value="debug.pending_activities" :expand-depth="2" />
    </PanelSection>
    <PanelSection title="Cancellation cascade" :level="3">
      <p v-if="!debug.cancellation_cascade_supported" class="muted">This Server does not report cancellation cascades.</p>
      <p v-else-if="!debug.cancellation_cascade" class="muted">No cancellation is in progress.</p>
      <JsonTree v-else :value="debug.cancellation_cascade" :expand-depth="3" />
    </PanelSection>
    <details class="panel">
      <summary class="panel__header">Task queue, routing and compatibility</summary>
      <div class="panel__body stack">
        <JsonTree :value="debug.task_queue ?? null" label="task_queue" />
        <JsonTree :value="debug.definition_routing ?? null" label="definition_routing" />
        <JsonTree :value="debug.compatibility ?? null" label="compatibility" />
      </div>
    </details>
  </div>
</template>
