<script setup lang="ts">
import { computed, ref, useId } from 'vue';
import TableRegion from '@/components/TableRegion.vue';
import { vFocusable } from '@/lib/focusable';
import { formatNumber, formatTimestamp } from '@/lib/format';

/**
 * A small SVG line chart that replaces ApexCharts (parity row 8). Everything
 * is SVG attributes and CSS classes, so it needs no inline style. The
 * crosshair follows the pointer or the arrow keys, and a data table is
 * always available below the plot.
 */
export interface TrendSeries {
  name: string;
  values: number[];
  /** Categorical slot, from the stylesheet's `--series-N` colors. */
  slot: 1 | 2 | 3;
}

const props = defineProps<{
  title: string;
  labels: string[];
  series: TrendSeries[];
}>();

const WIDTH = 720;
const HEIGHT = 220;
const PAD = { top: 16, right: 92, bottom: 28, left: 44 };
const plotWidth = WIDTH - PAD.left - PAD.right;
const plotHeight = HEIGHT - PAD.top - PAD.bottom;

const descriptionId = useId();
const active = ref<number | null>(null);

const count = computed(() => props.labels.length);
const maxValue = computed(() => {
  const max = Math.max(0, ...props.series.flatMap((series) => series.values));
  if (max <= 4) return 4;
  const magnitude = 10 ** Math.floor(Math.log10(max));
  return Math.ceil(max / magnitude) * magnitude;
});

function x(index: number): number {
  return count.value <= 1 ? PAD.left + plotWidth / 2 : PAD.left + (index / (count.value - 1)) * plotWidth;
}
function y(value: number): number {
  return PAD.top + plotHeight - (value / maxValue.value) * plotHeight;
}

const paths = computed(() =>
  props.series.map((series) => ({
    ...series,
    d: series.values.map((value, index) => `${index === 0 ? 'M' : 'L'}${x(index).toFixed(1)},${y(value).toFixed(1)}`).join(' '),
    last: series.values[series.values.length - 1] ?? 0,
  })),
);

/** Direct end labels, nudged apart when the two lines end close together. */
const endLabels = computed(() => {
  const labels = paths.value.map((path) => ({ name: path.name, slot: path.slot, y: y(path.last) }));
  labels.sort((left, right) => left.y - right.y);
  for (let index = 1; index < labels.length; index += 1) {
    const previous = labels[index - 1]!;
    const current = labels[index]!;
    if (current.y - previous.y < 14) current.y = previous.y + 14;
  }
  return labels;
});

const ticks = computed(() => [0, 0.25, 0.5, 0.75, 1].map((fraction) => Math.round(maxValue.value * fraction)));

const xTicks = computed(() => {
  if (count.value === 0) return [];
  const step = Math.max(1, Math.ceil(count.value / 6));
  const indices: number[] = [];
  for (let index = 0; index < count.value; index += step) indices.push(index);
  return indices.map((index) => ({ index, text: shortLabel(props.labels[index] ?? '') }));
});

function shortLabel(value: string): string {
  const date = new Date(value);
  if (Number.isNaN(date.getTime())) return value;
  return `${String(date.getUTCMonth() + 1).padStart(2, '0')}-${String(date.getUTCDate()).padStart(2, '0')} ${String(date.getUTCHours()).padStart(2, '0')}h`;
}

const tooltip = computed(() => {
  if (active.value === null) return null;
  const index = active.value;
  const lines = props.series.map((series) => `${formatNumber(series.values[index] ?? 0)} ${series.name.toLowerCase()}`);
  const left = x(index) > WIDTH / 2;
  return {
    x: x(index),
    boxX: left ? x(index) - 178 : x(index) + 8,
    heading: formatTimestamp(props.labels[index]),
    lines,
  };
});

const totals = computed(() =>
  props.series.map((series) => `${formatNumber(series.values.reduce((sum, value) => sum + value, 0))} ${series.name.toLowerCase()}`).join(', '),
);

function onPointer(event: PointerEvent): void {
  const svg = event.currentTarget as SVGSVGElement;
  const rect = svg.getBoundingClientRect();
  if (rect.width === 0 || count.value === 0) return;
  const svgX = ((event.clientX - rect.left) / rect.width) * WIDTH;
  const ratio = (svgX - PAD.left) / plotWidth;
  active.value = Math.min(count.value - 1, Math.max(0, Math.round(ratio * (count.value - 1))));
}

function onKey(event: KeyboardEvent): void {
  if (count.value === 0) return;
  const current = active.value ?? count.value - 1;
  const moves: Record<string, number> = {
    ArrowLeft: current - 1,
    ArrowRight: current + 1,
    Home: 0,
    End: count.value - 1,
  };
  const target = moves[event.key];
  if (target === undefined) {
    if (event.key === 'Escape') active.value = null;
    return;
  }
  event.preventDefault();
  active.value = Math.min(count.value - 1, Math.max(0, target));
}
</script>

<template>
  <figure class="chart">
    <figcaption class="chart__caption">
      <span class="chart__title">{{ title }}</span>
      <span class="chart__legend">
        <span v-for="item in series" :key="item.name" class="chart__legend-item">
          <span class="chart__swatch" :class="`series-${item.slot}`" aria-hidden="true" />{{ item.name }}
        </span>
      </span>
    </figcaption>
    <p :id="descriptionId" class="visually-hidden">
      {{ title }} over {{ count }} points: {{ totals }}. Use the left and right arrow keys to read each point, or open the data table.
    </p>
    <p class="visually-hidden" aria-live="polite" aria-atomic="true">{{ tooltip ? `${tooltip.heading}: ${tooltip.lines.join(', ')}` : '' }}</p>
    <svg
      class="chart__svg"
      :viewBox="`0 0 ${WIDTH} ${HEIGHT}`"
      role="img"
      :aria-label="title"
      v-focusable
      :aria-describedby="descriptionId"
      @pointermove="onPointer"
      @pointerleave="active = null"
      @keydown="onKey"
      @blur="active = null"
    >
      <g class="chart__grid">
        <g v-for="tick in ticks" :key="tick">
          <line :x1="PAD.left" :x2="PAD.left + plotWidth" :y1="y(tick)" :y2="y(tick)" />
          <text :x="PAD.left - 6" :y="y(tick) + 4" text-anchor="end" class="chart__axis-text">{{ formatNumber(tick) }}</text>
        </g>
        <text v-for="tick in xTicks" :key="tick.index" :x="x(tick.index)" :y="HEIGHT - 8" text-anchor="middle" class="chart__axis-text">
          {{ tick.text }}
        </text>
      </g>
      <path v-for="path in paths" :key="path.name" :d="path.d" class="chart__line" :class="`series-${path.slot}`" />
      <text
        v-for="label in endLabels"
        :key="label.name"
        :x="PAD.left + plotWidth + 8"
        :y="label.y + 4"
        class="chart__end-label"
      >{{ label.name }}</text>
      <g v-if="tooltip" class="chart__crosshair" aria-hidden="true">
        <line :x1="tooltip.x" :x2="tooltip.x" :y1="PAD.top" :y2="PAD.top + plotHeight" />
        <circle
          v-for="path in paths"
          :key="path.name"
          :cx="tooltip.x"
          :cy="y(path.values[active ?? 0] ?? 0)"
          r="4"
          class="chart__dot"
          :class="`series-${path.slot}`"
        />
        <rect :x="tooltip.boxX" :y="PAD.top" width="170" :height="22 + tooltip.lines.length * 16" rx="4" class="chart__tooltip-box" />
        <text :x="tooltip.boxX + 8" :y="PAD.top + 16" class="chart__tooltip-heading">{{ tooltip.heading }}</text>
        <text v-for="(line, index) in tooltip.lines" :key="index" :x="tooltip.boxX + 8" :y="PAD.top + 34 + index * 16" class="chart__tooltip-text">
          {{ line }}
        </text>
      </g>
    </svg>
    <details class="chart__table">
      <summary>Data table</summary>
      <TableRegion :label="`${title} data`">
        <table class="table table--compact">
          <thead>
            <tr>
              <th scope="col">Time (UTC)</th>
              <th v-for="item in series" :key="item.name" scope="col" class="numeric">{{ item.name }}</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="(label, index) in labels" :key="label">
              <th scope="row">{{ formatTimestamp(label) }}</th>
              <td v-for="item in series" :key="item.name" class="numeric">{{ formatNumber(item.values[index] ?? 0) }}</td>
            </tr>
          </tbody>
        </table>
      </TableRegion>
    </details>
  </figure>
</template>
