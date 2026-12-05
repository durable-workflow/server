import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import test from 'node:test';

const read = path => readFileSync(new URL(path, import.meta.url), 'utf8');

test('Native recognizes the structured replay failure reasons published by PHP', () => {
  const native = read('../../rust/src/runtime/task_failures.rs')
    .match(/const REPLAY_REASONS: &\[&str\] = &\[([\s\S]*?)\];/);
  const publishedReasons = JSON.parse(read('../Fixtures/ServerParityReplayFailureReasons.json'));
  assert.ok(native, 'the Native reason table is present');
  const nativeReasons = Array.from(native[1].matchAll(/"([a-z0-9_]+)"/g), entry => entry[1]);
  assert.ok(publishedReasons.length > 0);
  assert.deepEqual(nativeReasons.sort(), publishedReasons);
});
