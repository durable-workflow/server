import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import test from 'node:test';

const read = path => readFileSync(new URL(path, import.meta.url), 'utf8');

test('Native and PHP recognize the same structured replay failure reasons', () => {
  const native = read('../../rust/src/runtime/task_failures.rs')
    .match(/const REPLAY_REASONS: &\[&str\] = &\[([\s\S]*?)\];/);
  const php = read('../../app/Http/Controllers/Api/WorkerController.php')
    .match(/private const STRUCTURED_REPLAY_FAILURE_REASONS = \[([\s\S]*?)\];/);
  assert.ok(native, 'the Native reason table is present');
  assert.ok(php, 'the PHP reason table is present');
  const nativeReasons = Array.from(native[1].matchAll(/"([a-z0-9_]+)"/g), entry => entry[1]);
  const phpReasons = Array.from(php[1].matchAll(/'([a-z0-9_]+)'/g), entry => entry[1]);
  assert.ok(nativeReasons.length > 0);
  assert.deepEqual(nativeReasons.sort(), phpReasons.sort());
});
