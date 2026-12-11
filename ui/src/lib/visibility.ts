/**
 * Workflow list filters (parity rows 12 to 17): the route query, and the
 * Server request compiled from it. Waterline compiled field filters and the
 * started-time window in PHP; the UI now writes the visibility query itself.
 */

export interface AttributeFilter {
  name: string;
  value: string;
}

export interface ListFilters {
  workflowType: string;
  workflowId: string;
  runId: string;
  buildId: string;
  taskQueue: string;
  startedWithin: string;
  startedFrom: string;
  startedBefore: string;
  query: string;
  attributes: AttributeFilter[];
  taskAttention: boolean;
}

export const STARTED_WITHIN: Record<string, { label: string; seconds: number }> = {
  '15m': { label: 'Last 15 minutes', seconds: 15 * 60 },
  '1h': { label: 'Last hour', seconds: 60 * 60 },
  '24h': { label: 'Last 24 hours', seconds: 24 * 60 * 60 },
  '7d': { label: 'Last 7 days', seconds: 7 * 24 * 60 * 60 },
  '30d': { label: 'Last 30 days', seconds: 30 * 24 * 60 * 60 },
};

export function emptyFilters(): ListFilters {
  return {
    workflowType: '',
    workflowId: '',
    runId: '',
    buildId: '',
    taskQueue: '',
    startedWithin: '',
    startedFrom: '',
    startedBefore: '',
    query: '',
    attributes: [],
    taskAttention: false,
  };
}

type RouteQuery = Record<string, string | null | (string | null)[] | undefined>;

function first(value: RouteQuery[string]): string {
  if (Array.isArray(value)) return value[0] ?? '';
  return value ?? '';
}

function all(value: RouteQuery[string]): string[] {
  if (Array.isArray(value)) return value.filter((item): item is string => typeof item === 'string');
  return typeof value === 'string' ? [value] : [];
}

export function filtersFromQuery(query: RouteQuery): ListFilters {
  return {
    workflowType: first(query.workflow_type),
    workflowId: first(query.workflow_id),
    runId: first(query.run_id),
    buildId: first(query.build_id),
    taskQueue: first(query.task_queue),
    startedWithin: Object.hasOwn(STARTED_WITHIN, first(query.started_within)) ? first(query.started_within) : '',
    startedFrom: first(query.started_from),
    startedBefore: first(query.started_before),
    query: first(query.q),
    attributes: all(query.sa)
      .map((pair) => {
        const index = pair.indexOf(':');
        return index > 0 ? { name: pair.slice(0, index), value: pair.slice(index + 1) } : null;
      })
      .filter((item): item is AttributeFilter => item !== null),
    taskAttention: first(query.attention) === '1',
  };
}

export function filtersToQuery(filters: ListFilters): Record<string, string | string[]> {
  const query: Record<string, string | string[]> = {};
  const set = (key: string, value: string) => {
    if (value.trim() !== '') query[key] = value.trim();
  };
  set('workflow_type', filters.workflowType);
  set('workflow_id', filters.workflowId);
  set('run_id', filters.runId);
  set('build_id', filters.buildId);
  set('task_queue', filters.taskQueue);
  set('started_within', filters.startedWithin);
  set('started_from', filters.startedFrom);
  set('started_before', filters.startedBefore);
  set('q', filters.query);
  const attributes = filters.attributes
    .filter((filter) => filter.name.trim() !== '' && filter.value.trim() !== '')
    .map((filter) => `${filter.name.trim()}:${filter.value.trim()}`);
  if (attributes.length > 0) query.sa = attributes;
  if (filters.taskAttention) query.attention = '1';
  return query;
}

export function activeFilterCount(filters: ListFilters): number {
  return Object.keys(filtersToQuery(filters)).length;
}

/** A string literal in the Server query language. */
export function literal(value: string): string {
  return `'${value.replaceAll('\\', '\\\\').replaceAll("'", "\\'")}'`;
}

const IDENTIFIER = /^[A-Za-z][A-Za-z0-9_]*$/;

const isLetter = (char: string | undefined) => char !== undefined && /^[A-Za-z]$/.test(char);
const isWordChar = (char: string | undefined) => char !== undefined && /^\w$/.test(char);
const isSpace = (char: string | undefined) => char !== undefined && /^\s$/.test(char);

/**
 * The Server's test for a structured query, `looksLikeVisibilityQuery`: an
 * identifier followed by `=`, `!=`, `<`, `>` or whitespace then `IN (`. It
 * scans once instead of using a backtracking regular expression.
 */
export function looksLikeQuery(text: string): boolean {
  for (let start = 0; start < text.length; start += 1) {
    if (!isLetter(text[start]) || isWordChar(text[start - 1])) continue;
    let index = start + 1;
    while (isWordChar(text[index])) index += 1;
    const end = index;
    while (isSpace(text[index])) index += 1;
    const next = text[index];
    if (next === '=' || next === '<' || next === '>' || text.startsWith('!=', index)) return true;
    if (index > end && text.slice(index, index + 2).toUpperCase() === 'IN') {
      index += 2;
      while (isSpace(text[index])) index += 1;
      if (text[index] === '(') return true;
    }
    start = end - 1;
  }
  return false;
}

export interface CompiledListQuery {
  workflow_type: string | null;
  query: string | null;
  task_attention: boolean;
}

export class FilterError extends Error {}

function toIso(value: string): string {
  const date = new Date(value);
  if (Number.isNaN(date.getTime())) throw new FilterError(`"${value}" is not a valid date and time.`);
  return date.toISOString();
}

export function compileListQuery(filters: ListFilters, now: Date = new Date()): CompiledListQuery {
  const predicates: string[] = [];
  const field = (name: string, value: string) => {
    if (value.trim() !== '') predicates.push(`${name} = ${literal(value.trim())}`);
  };
  field('WorkflowId', filters.workflowId);
  field('RunId', filters.runId);
  field('BuildId', filters.buildId);
  field('TaskQueue', filters.taskQueue);

  const window = STARTED_WITHIN[filters.startedWithin];
  if (window) {
    predicates.push(`StartTime >= ${literal(new Date(now.getTime() - window.seconds * 1000).toISOString())}`);
  }
  if (filters.startedFrom.trim() !== '') predicates.push(`StartTime >= ${literal(toIso(filters.startedFrom))}`);
  if (filters.startedBefore.trim() !== '') predicates.push(`StartTime < ${literal(toIso(filters.startedBefore))}`);

  for (const attribute of filters.attributes) {
    const name = attribute.name.trim();
    if (name === '' || attribute.value.trim() === '') continue;
    if (!IDENTIFIER.test(name)) throw new FilterError(`"${name}" is not a valid search attribute name.`);
    predicates.push(`${name} = ${literal(attribute.value.trim())}`);
  }

  const text = filters.query.trim();
  let query: string | null;
  if (text === '') {
    query = predicates.length > 0 ? predicates.join(' AND ') : null;
  } else if (!looksLikeQuery(text)) {
    if (predicates.length > 0) {
      throw new FilterError(
        'A free-text search cannot be combined with field filters. Clear the other filters, or write a visibility query such as WorkflowId = \'order-1\'.',
      );
    }
    query = text;
  } else {
    if (predicates.length > 0 && /\sOR\s/i.test(text)) {
      throw new FilterError('A visibility query with OR cannot be combined with field filters. Add the conditions to the query instead.');
    }
    query = [text, ...predicates].join(' AND ');
  }

  return {
    workflow_type: filters.workflowType.trim() || null,
    query,
    task_attention: filters.taskAttention,
  };
}
