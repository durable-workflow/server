<script setup lang="ts">
import { computed, useId } from 'vue';
import TableRegion from '@/components/TableRegion.vue';
import { durationBetween, formatTimestamp, humanize, statusTone } from '@/lib/format';

/**
 * Range bars for a run's activities and timers (parity row 26). Waterline's
 * service mode returned no chart data; the bars are derived on the client
 * from activity and history timestamps. Each bar is focusable and carries
 * its own SVG title, and the same rows are in the table view.
 */
export interface TimelineRow {
  id: string;
  label: string;
  start: string;
  end: string | null;
  status: string;
}

const props = defineProps<{ title: string; rows: TimelineRow[]; now?: string | null }>();

const ROW = 26;
const WIDTH = 720;
const LABEL = 200;
const PAD_RIGHT = 16;
const descriptionId = useId();

const range = computed(() => {
  const times = props.rows.flatMap((row) => [Date.parse(row.start), row.end ? Date.parse(row.end) : Date.parse(props.now ?? new Date().toISOString())]);
  const valid = times.filter((time) => !Number.isNaN(time));
  const start = Math.min(...valid);
  const end = Math.max(...valid);
  return { start, end: end > start ? end : start + 1000 };
});

const height = computed(() => props.rows.length * ROW + 24);

const bars = computed(() => {
  const span = range.value.end - range.value.start;
  const plot = WIDTH - LABEL - PAD_RIGHT;
  return props.rows.map((row, index) => {
    const start = Date.parse(row.start);
    const end = row.end ? Date.parse(row.end) : range.value.end;
    const x = LABEL + ((start - range.value.start) / span) * plot;
    const width = Math.max(4, ((end - start) / span) * plot);
    return {
      ...row,
      x,
      width,
      y: index * ROW + 4,
      tone: statusTone(row.status),
      tip: `${row.label}: ${humanize(row.status)}, ${durationBetween(row.start, row.end)}, from ${formatTimestamp(row.start)}${row.end ? ` to ${formatTimestamp(row.end)}` : ' (open)'}`,
      shortLabel: row.label.length > 28 ? `${row.label.slice(0, 27)}…` : row.label,
    };
  });
});
</script>

<template>
  <figure class="chart">
    <figcaption class="chart__caption">
      <span class="chart__title">{{ title }}</span>
      <span class="muted">Total span {{ durationBetween(new Date(range.start).toISOString(), new Date(range.end).toISOString()) }}</span>
    </figcaption>
    <p :id="descriptionId" class="visually-hidden">{{ rows.length }} timeline rows. Tab to each bar for its details, or open the data table.</p>
    <svg class="chart__svg" :viewBox="`0 0 ${WIDTH} ${height}`" role="group" :aria-label="title" :aria-describedby="descriptionId">
      <g v-for="bar in bars" :key="bar.id">
        <text :x="0" :y="bar.y + 14" class="chart__axis-text">{{ bar.shortLabel }}</text>
        <rect
          :x="bar.x"
          :y="bar.y"
          :width="bar.width"
          height="18"
          rx="4"
          class="chart__bar"
          :class="`tone-${bar.tone}`"
          tabindex="0"
          role="img"
          :aria-label="bar.tip"
        >
          <title>{{ bar.tip }}</title>
        </rect>
      </g>
    </svg>
    <details class="chart__table">
      <summary>Data table</summary>
      <TableRegion :label="`${title} data`">
        <table class="table table--compact">
          <thead>
            <tr><th scope="col">Item</th><th scope="col">Status</th><th scope="col">Started</th><th scope="col">Closed</th><th scope="col">Duration</th></tr>
          </thead>
          <tbody>
            <tr v-for="row in rows" :key="row.id">
              <th scope="row">{{ row.label }}</th>
              <td>{{ humanize(row.status) }}</td>
              <td>{{ formatTimestamp(row.start) }}</td>
              <td>{{ row.end ? formatTimestamp(row.end) : 'Open' }}</td>
              <td>{{ durationBetween(row.start, row.end) }}</td>
            </tr>
          </tbody>
        </table>
      </TableRegion>
    </details>
  </figure>
</template>
