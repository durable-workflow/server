import test from 'node:test';
import assert from 'node:assert/strict';
import {execFileSync} from 'node:child_process';
import {existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, symlinkSync, truncateSync, writeFileSync} from 'node:fs';
import {join} from 'node:path';
import {tmpdir} from 'node:os';
import {fileURLToPath} from 'node:url';
import {summarizeEvidence} from '../../scripts/ci/shared-server-fixtures/artifact-summary.mjs';

function fixture(t) {
  const root = mkdtempSync(join(tmpdir(), 'parity-summary-'));
  t.after(() => rmSync(root, {recursive: true, force: true}));
  const source = join(root, 'raw');
  const output = join(root, 'summary');
  mkdirSync(source);
  return {root, source, output};
}

test('successful summaries preserve exact reports and omit journals, DBs, payloads and symlinks', t => {
  const {root, source, output} = fixture(t);
  const comparison = '{"outcome":"pass","value":9007199254740993,"text":"rangeλ"}\n';
  writeFileSync(join(source, 'comparison.json'), comparison);
  writeFileSync(join(source, 'rust-tests.txt'), 'test result: ok. 105 passed\n');
  writeFileSync(join(source, 'artifact-summary-tests.txt'), 'tests 3\npass 3\n');
  writeFileSync(join(source, 'php-record.json'), 'x'.repeat(4 * 1024 * 1024));
  writeFileSync(join(source, 'workflow.sqlite'), 'database');
  writeFileSync(join(source, 'php-server.log'), 'unneeded successful HTTP log');
  mkdirSync(join(source, 'objects'));
  writeFileSync(join(source, 'objects', 'identity.json'), 'provider bytes');
  writeFileSync(join(root, 'outside.json'), 'outside input');
  symlinkSync(join(root, 'outside.json'), join(source, 'identity.json'));
  const summary = summarizeEvidence(source, output, {outcome: 'success', revision: 'qualified-source'});
  assert.equal(readFileSync(join(output, 'comparison.json'), 'utf8'), comparison);
  assert.equal(readFileSync(join(source, 'comparison.json'), 'utf8'), comparison);
  assert.deepEqual(summary.retained.map(file => file.path), ['artifact-summary-tests.txt', 'rust-tests.txt', 'comparison.json']);
  for (const name of ['php-record.json', 'workflow.sqlite', 'php-server.log', 'objects', 'identity.json']) {
    assert.equal(existsSync(join(output, name)), false, name);
  }
  assert.equal(summary.outcome, 'success');
  assert.equal(summary.revision, 'qualified-source');
  assert.equal(summary.omitted_files, 3);
  assert.throws(() => summarizeEvidence(source, output), /fresh empty directory/);
});

test('execution inventories retain exact bytes with explicit truncation and omit unrelated lists', t => {
  const {source, output} = fixture(t);
  const inventories = {'execution-listed-tests.txt': 'case_a\ncase_b\n',
    'execution-shard.txt': 'case_a\n', 'execution-shard-b.txt': 'case_b\n',
    'mysql-execution-tests-b.txt': 'test result: ok. 1 passed; 0 failed;\n',
    'postgres-execution-tests-b.txt': 'test result: ok. 1 passed; 0 failed;\n',
    'postgres-native-timings.tsv': 'stage\telapsed_seconds\texit_code\nexecution\t15\t0\n'};
  for (const [name, content] of Object.entries(inventories)) writeFileSync(join(source, name), content);
  writeFileSync(join(source, 'execution-unrelated.txt'), 'not a selected-test inventory');
  const summary = summarizeEvidence(source, output, {outcome: 'success'});
  for (const [name, content] of Object.entries(inventories)) {
    assert.equal(readFileSync(join(output, name), 'utf8'), content);
    assert.equal(summary.retained.find(entry => entry.path === name).tail_only, false);
  }
  assert.equal(existsSync(join(output, 'execution-unrelated.txt')), false);
  const other = fixture(t);
  writeFileSync(join(other.source, 'execution-listed-tests.txt'), 'x'.repeat(64 * 1024 + 1));
  const truncated = summarizeEvidence(other.source, other.output, {outcome: 'success'}).retained[0];
  assert.equal(truncated.retained_bytes, 64 * 1024);
  assert.equal(truncated.tail_only, true);
});

test('PostgreSQL barrier receipts attribute only connections in the witnessed runner lifetime', t => {
  const {source, output} = fixture(t);
  const path = name => join(source, name);
  const day = '2026-12-04';
  const candidates = [
    ['14:10:08.234', 110, '192.0.2.10', 'rust-test-runner'],
    ['14:10:09.741', 111, '192.0.2.20', 'other-client'],
    ['14:09:59.012', 112, '192.0.2.10', 'unattributed'],
    ['14:10:30.001', 113, '192.0.2.10', 'unattributed'],
    ['14:10:00.328', 114, '192.0.2.10', 'unattributed'],
  ];
  const received = candidates.map(([time, pid, address]) =>
    `${day} ${time} UTC [${pid}] LOG:  connection received: host=${address} port=23456`);
  received.push(`${day} 14:10:18.000 UTC [115] LOG:  connection received: host=192.0.2.10 port=23456`);
  received.push(`${day} 14:11:10.000 UTC [110] FATAL:  canceling authentication due to timeout`);
  writeFileSync(path('postgres.log'), `${received.join('\n')}\n`);
  writeFileSync(path('postgres-barrier-waits.tsv'), candidates.map(([, pid]) => `${day} 14:10:15.100 UTC\t370\t${pid}\n`).join(''));
  writeFileSync(path('postgres-native-runner.tsv'), `started\t${day} 14:10:00\naddresses\t192.0.2.10\nfinished\t${day} 14:10:30\n`);
  writeFileSync(path('postgres-execution-phases.tsv'), [
    `${day} 14:10:02.000\t1\tcreate\tstart`,
    `${day} 14:10:03.000\t2\tteardown\tstart`,
    `${day} 14:10:04.000\t3\topen-runtime\tstart`,
    `${day} 14:10:05.000\t4\texplicit-drop\tstart`,
    `${day} 14:10:08.234\t3\topen-runtime\tfinish`,
    `${day} 14:10:10.000\t1\tcreate\tfinish`,
    `${day} 14:10:13.000\t2\tteardown\tfinish`,
  ].join('\n') + '\n');
  const parser = fileURLToPath(new URL('../../scripts/ci/shared-server-fixtures/postgres-barrier-backends.awk', import.meta.url));
  const sources = path('postgres-barrier-client-sources.tsv');
  const phases = path('postgres-barrier-runner-phases.tsv');
  const args = ['-v', `sources=${sources}`, '-v', `phases=${phases}`, '-f', parser,
    path('postgres-barrier-waits.tsv'), path('postgres-native-runner.tsv'), path('postgres-execution-phases.tsv'), path('postgres.log')];
  const lifecycle = execFileSync('awk', args, {encoding: 'utf8'});
  writeFileSync(path('postgres-barrier-backends.tsv'), lifecycle);

  summarizeEvidence(source, output, {outcome: 'success'});
  assert.equal(readFileSync(join(output, 'postgres-barrier-client-sources.tsv'), 'utf8'),
    candidates.map(([time, pid, , label]) => `${day} ${time} UTC\t${pid}\t${label}\n`).join(''));
  assert.equal(lifecycle, candidates.map(([time, pid]) => `${day} ${time} UTC\t${pid}\treceived\n`).join('') +
    `${day} 14:11:10.000 UTC\t110\tauthentication_timeout\n`);
  const phaseHeader = 'time_utc\tbackend_pid\ttrace_available\tactive_phases\tactive_intervals\tincomplete_intervals\n';
  assert.equal(readFileSync(join(output, 'postgres-barrier-runner-phases.tsv'), 'utf8'),
    phaseHeader + `${day} 14:10:08.234\t110\tyes\tcreate teardown\t2\t1\n`);
  assert.equal(existsSync(join(output, 'postgres-native-runner.tsv')), false);
  assert.equal(existsSync(join(output, 'postgres-execution-phases.tsv')), false);
  assert.equal(existsSync(join(output, 'postgres.log')), false);

  writeFileSync(path('postgres-execution-phases.tsv'), '');
  execFileSync('awk', args);
  assert.equal(readFileSync(phases, 'utf8'), phaseHeader + `${day} 14:10:08.234\t110\tno\t\t0\t0\n`);

  writeFileSync(path('postgres-native-runner.tsv'), `started\t${day} 14:10:00\naddresses\t192.0.2.10\n`);
  execFileSync('awk', args);
  assert.equal(readFileSync(sources, 'utf8'),
    candidates.map(([time, pid]) => `${day} ${time} UTC\t${pid}\tunattributed\n`).join(''));
  assert.equal(readFileSync(phases, 'utf8'), phaseHeader);

  const splitWitness = executionStart => [
    `started\t${day} 14:10:00`,
    'direct_address\t192.0.2.10',
    'runtime_address\t192.0.2.20',
    `execution_started\t${day} ${executionStart}`,
    `finished\t${day} 14:10:30`,
  ].join('\n') + '\n';
  for (const [executionStart, directLabel] of [
    ['14:10:08', 'rust-test-runner'],
    ['14:10:07', 'direct-test-route'],
  ]) {
    writeFileSync(path('postgres-native-runner.tsv'), splitWitness(executionStart));
    execFileSync('awk', args);
    const expected = [directLabel, 'runtime-route', 'unattributed', 'unattributed', 'unattributed'];
    assert.equal(readFileSync(sources, 'utf8'), candidates.map(([time, pid], index) =>
      `${day} ${time} UTC\t${pid}\t${expected[index]}\n`).join(''));
    assert.equal(readFileSync(phases, 'utf8'), phaseHeader +
      `${day} 14:10:08.234\t110\tno\t\t0\t0\n${day} 14:10:09.741\t111\tno\t\t0\t0\n`);
  }
});

test('fixture inventories retain all three targets without retaining raw records', t => {
  const {source, output} = fixture(t);
  const content = '{"outcome":"pass","fixture_hashes":{"one.json":"hash"},"cases":[{"fixture_id":"one","outcome":"pass"}]}\n';
  for (const target of ['php', 'embedded', 'rust']) {
    writeFileSync(join(source, `${target}-fixtures.json`), content);
    writeFileSync(join(source, `${target}.json`), 'raw payload data');
  }
  const summary = summarizeEvidence(source, output, {outcome: 'success'});
  assert.equal(summary.retained.length, 3);
  for (const target of ['php', 'embedded', 'rust']) {
    assert.equal(readFileSync(join(output, `${target}-fixtures.json`), 'utf8'), content);
    assert.equal(summary.retained.find(file => file.path === `${target}-fixtures.json`).tail_only, false);
    assert.equal(existsSync(join(output, `${target}.json`)), false);
  }
});

test('failed summaries keep bounded diagnostic tails without truncating JSON into a false report', t => {
  const {source, output} = fixture(t);
  const diagnostic = `${'x'.repeat(128 * 1024)}\nHTTP 500 while installing pinned dependency\n`;
  writeFileSync(join(source, 'embedded-original-install.txt'), diagnostic);
  writeFileSync(join(source, 'php-server.log'), 'SQL lock refusal at original deadline\n');
  writeFileSync(join(source, 'final-actor.stderr'), 'HTTP 503 backend_lock_pressure during destroy\n');
  writeFileSync(join(source, 'sdk-profile.status'), '1\n');
  writeFileSync(join(source, 'comparison.json'), JSON.stringify({large: 'x'.repeat(128 * 1024)}));
  const summary = summarizeEvidence(source, output, {outcome: 'failure'});
  const tail = readFileSync(join(output, 'embedded-original-install.txt'));
  assert.equal(tail.length, 64 * 1024);
  assert.equal(tail.toString().endsWith('HTTP 500 while installing pinned dependency\n'), true);
  assert.equal(summary.retained.find(file => file.path.endsWith('install.txt')).tail_only, true);
  assert.equal(existsSync(join(output, 'php-server.log')), true);
  assert.equal(readFileSync(join(output, 'final-actor.stderr'), 'utf8'), 'HTTP 503 backend_lock_pressure during destroy\n');
  assert.equal(readFileSync(join(output, 'sdk-profile.status'), 'utf8'), '1\n');
  assert.equal(existsSync(join(output, 'comparison.json')), false);
  assert.equal(readFileSync(join(source, 'embedded-original-install.txt'), 'utf8'), diagnostic);
});

test('artifact contents and entry count remain bounded and omitted data stays explicit', t => {
  const {source, output, root} = fixture(t);
  for (let index = 0; index < 40; index++) {
    mkdirSync(join(source, `cell-${index}`));
    writeFileSync(join(source, `cell-${index}`, 'rust-tests.txt'), 'x'.repeat(64 * 1024));
  }
  const summary = summarizeEvidence(source, output, {outcome: 'failure'});
  assert.equal(summary.retained_bytes, 2 * 1024 * 1024);
  assert.equal(summary.retained.length, 32);
  assert.equal(summary.omitted_files, 8);
  const statuses = join(root, 'statuses');
  mkdirSync(statuses);
  for (let index = 0; index < 140; index++) writeFileSync(join(statuses, `case-${index}-status.txt`), '0');
  const second = summarizeEvidence(statuses, join(root, 'status-summary'), {outcome: 'success'});
  assert.equal(second.retained.length, 128);
  assert.equal(second.omitted_files, 12);
  assert.throws(() => summarizeEvidence(source, join(source, 'nested')), /outside raw evidence/);
});

test('empty actor diagnostics cannot hide failed profile status or the actual error', t => {
  const {source, output} = fixture(t);
  for (let index = 0; index < 200; index++) writeFileSync(join(source, `actor-${index}.stderr`), '');
  writeFileSync(join(source, 'sdk-profile.status'), '1\n');
  writeFileSync(join(source, 'z-final-actor.stderr'), 'HTTP 503 backend_lock_pressure during destroy\n');
  const summary = summarizeEvidence(source, output, {outcome: 'failure'});
  assert.equal(readFileSync(join(output, 'sdk-profile.status'), 'utf8'), '1\n');
  assert.equal(readFileSync(join(output, 'z-final-actor.stderr'), 'utf8'), 'HTTP 503 backend_lock_pressure during destroy\n');
  assert.equal(summary.retained.length, 2);
  assert.equal(summary.omitted_files, 200);
  assert.equal(summary.retained[0].path, 'sdk-profile.status');
});

test('query client failure survives a full collection of earlier successful setup logs', t => {
  const {source, output, root} = fixture(t);
  for (let index = 0; index < 140; index++) {
    writeFileSync(join(source, `completed-${index}-install.txt`), 'installed successfully\n');
  }
  const path = 'query-authority/clients/rust/python-late-poll-120';
  mkdirSync(join(source, path), {recursive: true});
  writeFileSync(join(source, path, 'client.stderr'), 'AssertionError: no original expiry reason\n');
  writeFileSync(join(source, path, 'observer.log'), 'observer error: upstream response closed\n');
  writeFileSync(join(source, 'query-authority/profile-status.txt'), '1\n');
  const summary = summarizeEvidence(source, output, {outcome: 'failure'});
  assert.equal(readFileSync(join(output, path, 'client.stderr'), 'utf8'), 'AssertionError: no original expiry reason\n');
  assert.equal(readFileSync(join(output, path, 'observer.log'), 'utf8'), 'observer error: upstream response closed\n');
  assert.equal(summary.retained.length, 128);
  assert.equal(summary.limits.content_bytes, 2 * 1024 * 1024);
  const success = join(root, 'success');
  summarizeEvidence(source, success, {outcome: 'success'});
  assert.equal(existsSync(join(success, path, 'client.stderr')), false);
  assert.equal(existsSync(join(success, path, 'observer.log')), false);
});

test('failed recorder diagnostic tails survive without retaining raw records or enlarging limits', t => {
  const {source, output, root} = fixture(t);
  const diagnostic = `${'x'.repeat(128 * 1024)}\nOriginal query observation failed\n`;
  writeFileSync(join(source, 'sdk-queries-profile.log'), 'recorder exited 1\n');
  writeFileSync(join(source, 'php-record.txt'), diagnostic);
  writeFileSync(join(source, 'embedded-record.txt'), 'embedded observation failed\n');
  writeFileSync(join(source, 'rust-record.txt'), 'native observation failed\n');
  writeFileSync(join(source, 'php-record.json'), 'raw responses');
  const summary = summarizeEvidence(source, output, {outcome: 'failure'});
  assert.equal(readFileSync(join(output, 'php-record.txt')).length, 64 * 1024);
  assert.equal(readFileSync(join(output, 'php-record.txt'), 'utf8').endsWith('Original query observation failed\n'), true);
  for (const name of ['embedded-record.txt', 'rust-record.txt', 'sdk-queries-profile.log']) {
    assert.equal(existsSync(join(output, name)), true, name);
  }
  assert.equal(existsSync(join(output, 'php-record.json')), false);
  assert.equal(summary.limits.content_bytes, 2 * 1024 * 1024);
  assert.equal(summary.limits.entries, 128);
  const success = join(root, 'success');
  summarizeEvidence(source, success, {outcome: 'success'});
  assert.equal(existsSync(join(success, 'php-record.txt')), false);
});

test('a failed record outline survives a full collection of setup logs and stays out of success summaries', t => {
  const {source, output, root} = fixture(t);
  for (let index = 0; index < 140; index++) {
    writeFileSync(join(source, `completed-${index}-install.txt`), 'installed successfully\n');
  }
  mkdirSync(join(source, 'legacy-marker/php'), {recursive: true});
  writeFileSync(join(source, 'legacy-marker/php/record.failure-excerpt.txt'), '== legacy-one-marker-control (product-fail)\n');
  writeFileSync(join(source, 'legacy-marker/php/record.json'), 'raw responses');
  summarizeEvidence(source, output, {outcome: 'failure'});
  assert.equal(readFileSync(join(output, 'legacy-marker/php/record.failure-excerpt.txt'), 'utf8'),
    '== legacy-one-marker-control (product-fail)\n');
  assert.equal(existsSync(join(output, 'legacy-marker/php/record.json')), false);
  const success = join(root, 'success');
  summarizeEvidence(source, success, {outcome: 'success'});
  assert.equal(existsSync(join(success, 'legacy-marker/php/record.failure-excerpt.txt')), false);
});

test('a tail-only test report also keeps its failing tests', t => {
  const {source, output} = fixture(t);
  const failure = [
    'not ok 59 - only the adapter job caches',
    '  ---',
    "  location: 'tests/Unit/ServerParityAdapterCacheTest.mjs:22:1'",
    "  error: 'Expected values to be strictly deep-equal'",
    '  ...',
  ].join('\n');
  const passing = Array.from({length: 4000}, (_, index) => `# Subtest: passing ${index}\nok ${index + 100} - passing ${index}\n  ---\n  duration_ms: 0.1\n  ...`).join('\n');
  writeFileSync(join(source, 'comparator-tests.txt'), `${failure}\n${passing}\n# pass 4000\n# fail 1\n`);
  writeFileSync(join(source, 'rust-tests.txt'), `${'ok 1 - fine\n'.repeat(10000)}# fail 0\n`);
  const small = 'not ok 1 - small failure\n  ---\n  ...\n# fail 1\n';
  writeFileSync(join(source, 'codec-load-tests.txt'), small);
  const summary = summarizeEvidence(source, output, {outcome: 'failure'});
  const tail = readFileSync(join(output, 'comparator-tests.txt'), 'utf8');
  assert.equal(tail.includes('not ok 59'), false, 'the failure is outside the retained tail');
  assert.equal(readFileSync(join(output, 'comparator-tests.txt.failures.txt'), 'utf8'), `${failure}\n`);
  const derived = summary.retained.find(file => file.path === 'comparator-tests.txt.failures.txt');
  assert.deepEqual([derived.derived_from, derived.failures, derived.tail_only], ['comparator-tests.txt', 1, false]);
  assert.equal(existsSync(join(output, 'rust-tests.txt.failures.txt')), false, 'a passing report has no failures file');
  assert.equal(readFileSync(join(output, 'codec-load-tests.txt'), 'utf8'), small);
  assert.equal(existsSync(join(output, 'codec-load-tests.txt.failures.txt')), false, 'a whole report needs no excerpt');
});

test('a failure excerpt is derived output and is read in bounded chunks', t => {
  const {source, output} = fixture(t);
  const failure = 'not ok 7 - early λ failure\n  ---\n  error: boom\n  ...\n';
  const report = join(source, 'comparator-tests.txt');
  writeFileSync(report, failure);
  // A sparse 256 MiB report: the scan must stream it, not load it whole.
  truncateSync(report, 256 * 1024 * 1024);
  const summary = summarizeEvidence(source, output, {outcome: 'failure'});
  assert.equal(readFileSync(join(output, 'comparator-tests.txt.failures.txt'), 'utf8'), failure);
  assert.deepEqual([summary.scanned_files, summary.retained.length, summary.omitted_files], [1, 2, 0],
    'derived output does not count against source omission');
  assert.equal(summary.retained.find(file => file.derived_from).failures, 1);
});
