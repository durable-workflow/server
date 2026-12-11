import { describe, expect, it } from 'vitest';
import { apiRoot, resolveBasePath } from '@/lib/base';
import { FilterError, compileListQuery, emptyFilters, filtersFromQuery, filtersToQuery, literal, looksLikeQuery } from '@/lib/visibility';
import { STORAGE_PREFIX, defaultViewFor, listSavedViews, readPref, saveView, setDefaultView, writePref } from '@/lib/storage';
import { formatDuration, formatTimestamp } from '@/lib/format';

function docWith(base: string, content: string | null): Document {
  const doc = document.implementation.createHTMLDocument('t');
  if (content !== null) {
    const meta = doc.createElement('meta');
    meta.name = 'dw-waterline-base';
    meta.content = content;
    doc.head.append(meta);
  }
  Object.defineProperty(doc, 'baseURI', { value: base });
  return doc;
}

describe('resolveBasePath', () => {
  it('reads the base the Server wrote into the page', () => {
    expect(resolveBasePath(docWith('https://ops.test/ops/ui/flows/instances/a', '/ops/ui/'))).toBe('/ops/ui/');
    expect(resolveBasePath(docWith('https://ops.test/waterline/', '/waterline'))).toBe('/waterline/');
  });

  it('resolves the build default ./ against the document URL', () => {
    expect(resolveBasePath(docWith('https://ops.test/waterline/', './'))).toBe('/waterline/');
    expect(resolveBasePath(docWith('https://ops.test/waterline/', null))).toBe('/waterline/');
  });

  it('refuses a cross-origin base', () => {
    expect(resolveBasePath(docWith('https://ops.test/waterline/', 'https://evil.test/x/'))).toBe('/');
    expect(resolveBasePath(docWith('https://ops.test/waterline/', '//evil.test/x/'))).toBe('/');
  });

  it('joins API paths without a double slash', () => {
    expect(apiRoot('/waterline/')).toBe('/waterline');
    expect(apiRoot('/')).toBe('');
  });
});

describe('visibility query builder', () => {
  it('quotes literals with backslash escapes', () => {
    expect(literal("it's \\ fine")).toBe("'it\\'s \\\\ fine'");
  });

  it('tells a structured query from free text like the Server does', () => {
    for (const query of ['WorkflowType = "Order"', 'a!=1', 'x<2', 'Status>=3', 'ExecutionStatus IN (1, 2)', 'status in(1)', '(Kind="x")']) {
      expect(looksLikeQuery(query), query).toBe(true);
    }
    for (const text of ['order 123', 'IN (1)', 'typeIN (1)', '9a = 1', '_a = 1', 'name', '', 'a b c']) {
      expect(looksLikeQuery(text), text).toBe(false);
    }
  });

  it('combines field filters, a time window and search attributes', () => {
    const filters = { ...emptyFilters(), workflowType: 'Order', workflowId: "o'1", startedWithin: '1h', attributes: [{ name: 'Region', value: 'eu' }] };
    const compiled = compileListQuery(filters, new Date('2026-12-11T12:00:00Z'));
    expect(compiled.workflow_type).toBe('Order');
    expect(compiled.query).toBe("WorkflowId = 'o\\'1' AND StartTime >= '2026-12-11T11:00:00.000Z' AND Region = 'eu'");
  });

  it('rejects free text combined with field filters and invalid attribute names', () => {
    expect(() => compileListQuery({ ...emptyFilters(), query: 'order', workflowId: 'a' })).toThrow(FilterError);
    expect(() => compileListQuery({ ...emptyFilters(), attributes: [{ name: 'bad name', value: 'x' }] })).toThrow(FilterError);
    expect(() => compileListQuery({ ...emptyFilters(), query: "WorkflowId = 'a' OR WorkflowId = 'b'", taskQueue: 'q' })).toThrow(FilterError);
  });

  it('round-trips filters through the route query', () => {
    const filters = { ...emptyFilters(), workflowType: 'Order', taskQueue: 'default', attributes: [{ name: 'Region', value: 'eu:west' }] };
    expect(filtersFromQuery(filtersToQuery(filters))).toEqual(filters);
  });
});

describe('preferences', () => {
  it('stores preferences under a prefix and ignores values of the wrong shape', () => {
    writePref('theme', 'light');
    expect(window.localStorage.getItem(`${STORAGE_PREFIX}theme`)).toBe('"light"');
    window.localStorage.setItem(`${STORAGE_PREFIX}auto-refresh`, '"yes"');
    expect(readPref('auto-refresh', false)).toBe(false);
    window.localStorage.setItem(`${STORAGE_PREFIX}theme`, '{not json');
    expect(readPref('theme', 'dark')).toBe('dark');
  });

  it('keeps one default saved view per list', () => {
    const first = saveView({ name: 'Failed orders', query: 'q1', bucket: 'failed', isDefault: true });
    const second = saveView({ name: 'Slow orders', query: 'q2', bucket: 'failed', isDefault: true });
    expect(defaultViewFor('failed')?.id).toBe(second.id);
    setDefaultView(first.id, 'failed');
    expect(defaultViewFor('failed')?.id).toBe(first.id);
    expect(listSavedViews()).toHaveLength(2);
  });
});

describe('formatting', () => {
  it('formats timestamps in UTC and durations compactly', () => {
    expect(formatTimestamp('2026-12-11T09:05:03Z')).toBe('2026-12-11 09:05:03 UTC');
    expect(formatTimestamp(null)).toBe('–');
    expect(formatDuration(3_723_000)).toBe('1h 02m');
  });
});
