import assert from 'node:assert/strict';
import {nativeDivergence} from './native-divergences.mjs';

// Native run lists are paged (server#1691, divergence run-list-pages): each
// list_runs response carries `next_page_token` at the top level and in its
// control_plane projection. Published PHP 2.x has neither. Every recorded
// chain fits one page, so for the native target both must be null; they are
// then projected away so the rest compares exactly with the published
// recording. Paging itself is pinned by the native execution tests.
export function withoutNativeRunListPages(value, target, label) {
  if (!nativeDivergence(target, 'run-list-pages')) return value;
  return strip(value, label);
}

function strip(value, label) {
  if (Array.isArray(value)) return value.map(item => strip(item, label));
  if (!value || typeof value !== 'object') return value;
  const result = {};
  for (const [key, item] of Object.entries(value)) result[key] = strip(item, label);
  if (Array.isArray(result.runs) && Object.hasOwn(result, 'run_count')) {
    assert.ok(Object.hasOwn(result, 'next_page_token'), `${label}: native run list next_page_token`);
    assert.equal(result.next_page_token, null, `${label}: a recorded run list fits one page`);
    delete result.next_page_token;
    const plane = result.control_plane;
    if (plane && typeof plane === 'object' && plane.operation === 'list_runs') {
      assert.ok(Object.hasOwn(plane, 'next_page_token'), `${label}: native list_runs control_plane next_page_token`);
      assert.equal(plane.next_page_token, null, `${label}: control_plane next_page_token`);
      delete plane.next_page_token;
    }
  }
  return result;
}
