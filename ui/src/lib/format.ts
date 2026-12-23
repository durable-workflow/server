/** Display helpers. Times are shown in UTC so operators compare like for like. */

export function formatTimestamp(value: string | null | undefined): string {
  if (!value) return '–';
  const date = new Date(value);
  if (Number.isNaN(date.getTime())) return value;
  return `${date.toISOString().replace('T', ' ').replace(/\.\d+Z$/, '').replace(/Z$/, '')} UTC`;
}

/** The time of day in UTC, `23:43:20`. */
export function formatClock(value: string | null | undefined): string {
  const date = value ? new Date(value) : null;
  return date && !Number.isNaN(date.getTime()) ? date.toISOString().slice(11, 19) : '–';
}

/** The day in UTC, `22 Dec 2026`. */
export function formatDay(value: string | null | undefined): string {
  const date = value ? new Date(value) : null;
  if (!date || Number.isNaN(date.getTime())) return '–';
  return date.toLocaleDateString('en-GB', { day: 'numeric', month: 'short', year: 'numeric', timeZone: 'UTC' });
}

/** Short duration text: `<1s`, `42s`, `3m 05s`, `2h 10m`, `4d 03h`. */
export function formatDuration(ms: number | null | undefined): string {
  if (ms === null || ms === undefined || Number.isNaN(ms)) return '–';
  const total = Math.max(0, Math.floor(ms));
  if (total === 0) return '0s';
  if (total < 1000) return '<1s';
  const seconds = Math.floor(total / 1000);
  if (seconds < 60) return `${seconds}s`;
  const minutes = Math.floor(seconds / 60);
  const restSeconds = seconds % 60;
  if (minutes < 60) return restSeconds ? `${minutes}m ${String(restSeconds).padStart(2, '0')}s` : `${minutes}m`;
  const hours = Math.floor(minutes / 60);
  const restMinutes = minutes % 60;
  if (hours < 24) return restMinutes ? `${hours}h ${String(restMinutes).padStart(2, '0')}m` : `${hours}h`;
  const days = Math.floor(hours / 24);
  const restHours = hours % 24;
  return restHours ? `${days}d ${String(restHours).padStart(2, '0')}h` : `${days}d`;
}

export function durationBetween(start: string | null | undefined, end: string | null | undefined): string {
  if (!start) return '–';
  const startMs = new Date(start).getTime();
  const endMs = end ? new Date(end).getTime() : Date.now();
  if (Number.isNaN(startMs) || Number.isNaN(endMs)) return '–';
  return formatDuration(Math.max(0, endMs - startMs));
}

export function formatNumber(value: number | null | undefined): string {
  if (value === null || value === undefined || Number.isNaN(value)) return '–';
  return new Intl.NumberFormat('en').format(value);
}

export function formatBytes(value: number | null | undefined): string {
  if (value === null || value === undefined || Number.isNaN(value)) return '–';
  const units = ['B', 'KiB', 'MiB', 'GiB'];
  let size = value;
  let unit = 0;
  while (size >= 1024 && unit < units.length - 1) {
    size /= 1024;
    unit += 1;
  }
  return `${unit === 0 ? size : size.toFixed(1)} ${units[unit]}`;
}

/** `snake_case` or `kebab-case` reasons and states as readable words. */
export function humanize(value: string | null | undefined): string {
  if (!value) return '–';
  const text = value.replace(/[_-]+/g, ' ').trim();
  return text.charAt(0).toUpperCase() + text.slice(1);
}

export function statusTone(status: string | null | undefined): 'ok' | 'warn' | 'bad' | 'info' | 'muted' {
  switch ((status ?? '').toLowerCase()) {
    case 'completed':
    case 'ok':
    case 'active':
    case 'healthy':
    case 'serving':
    case 'current':
      return 'ok';
    case 'failed':
    case 'terminated':
    case 'error':
    case 'critical':
    case 'unhealthy':
      return 'bad';
    case 'cancelled':
    case 'warning':
    case 'warn':
    case 'paused':
    case 'stale':
    case 'legacy':
    case 'degraded':
      return 'warn';
    case 'running':
    case 'pending':
    case 'waiting':
      return 'info';
    default:
      return 'muted';
  }
}

/** A string field from loosely typed Server JSON, or null. */
export function asText(value: unknown): string | null {
  return typeof value === 'string' && value !== '' ? value : null;
}
