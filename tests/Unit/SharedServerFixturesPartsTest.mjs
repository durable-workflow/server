// The database jobs run the Native qualification and execution suites in two
// disjoint shards per supported image. Server #1721 retired the published PHP
// comparison parts that used to share these jobs.
import test from 'node:test';
import assert from 'node:assert/strict';
import {existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync} from 'node:fs';
import {spawnSync} from 'node:child_process';
import {tmpdir} from 'node:os';
import {join} from 'node:path';

const workflow = readFileSync('.github/workflows/shared-server-fixtures.yml', 'utf8');
const POSTGRES_TEST_PREP = ['Require a successful PostgreSQL test producer',
  "Fetch this run's PostgreSQL test executables", "Verify and install this run's PostgreSQL test executables"];

function job(name) {
  const start = workflow.indexOf(`\n  ${name}:\n`);
  assert.ok(start >= 0, name);
  const rest = workflow.slice(start + 1);
  const end = rest.slice(1).search(/\n {2}[a-z0-9-]+:\n/);
  return end < 0 ? rest : rest.slice(0, end + 2);
}

function steps(block) {
  return block.split(/\n(?= {6}- )/).slice(1).map(text => ({
    name: /^ {6}- (?:name: |uses: )(.*)$/m.exec(text)[1],
    id: /^ {8}id: (.*)$/m.exec(text)?.[1],
    condition: /^ {8}if: (.*)$/m.exec(text)?.[1] ?? null,
    text,
  }));
}

const images = (block, kind) => [...block.matchAll(new RegExp(`^ {12}image: (ghcr\\.io/durable-workflow/ci-(?:${kind})@sha256:[a-f0-9]{64})$`, 'gm'))]
  .map(match => match[1]);

for (const [family, labels, kind, tests] of [
  ['mysql-native-execution', ['mysql-8.0', 'mysql-8.4', 'mariadb-10.11'], 'mysql|mariadb', 'Start the MySQL database and run the native tests'],
  ['postgres-native-execution', ['postgres-16', 'postgres-17', 'postgres-18'], 'postgres', 'Start the PostgreSQL database and run the native tests'],
]) {
  test(`${family} runs both native shards on every supported image from the verified bundle`, () => {
    const block = job(family);
    assert.ok(block.split('\n').includes(`        label: [${labels.join(', ')}]`), family);
    assert.match(block, /^ {8}part: \[native-tests, native-tests-b\]$/m);
    assert.equal(images(block, kind).length, labels.length);
    assert.equal(new Set(images(block, kind)).size, labels.length);
    assert.match(block, /^ {6}DW_NATIVE_PART: \$\{\{ matrix\.part \}\}$/m);
    assert.match(block, /^ {6}DW_EXECUTION_SHARDS: 2$/m);
    assert.match(block, /^ {4}timeout-minutes: 60$/m);
    const all = steps(block);
    assert.deepEqual(all.filter(step => POSTGRES_TEST_PREP.includes(step.name)).map(step => step.name), POSTGRES_TEST_PREP);
    // Only the TLS checks are limited to one shard; every other step runs in both.
    for (const step of all) {
      if (step.name.startsWith('Verify TLS')) assert.equal(step.condition, "${{ matrix.part == 'native-tests' }}");
      else assert.ok(step.condition === null || step.condition === 'always()', `${family}: "${step.name}" runs in both shards`);
    }
    const run = all.find(step => step.name === tests);
    assert.ok(run, tests);
    assert.match(run.text, /-e DW_NATIVE_PART -e DW_EXECUTION_SHARDS \\\n/);
    assert.doesNotMatch(run.text, /cargo (test|build)/);
    assert.ok(run.text.includes('/target/debug/execution --exact --nocapture --test-threads=2'));
    assert.match(run.text, /schema-bootstrap > fixture-evidence\/native-bootstrap\.json/);
    assert.match(run.text, /schema-check > fixture-evidence\/native-check\.json/);
    // No published PHP Server bootstraps or compares a database here.
    assert.doesNotMatch(block, /artisan|durableworkflow\/server@|ServerParity|php_ref|published-sdk-adapters/);
  });

  test(`${family} splits execution tests into two exhaustive disjoint parts`, () => {
    const bootstrap = steps(job(family)).find(step => step.name === tests).text;
    assert.ok(bootstrap.includes('/target/debug/execution --list --format terse'));
    assert.match(bootstrap, /--list --format terse\s*\|\s*sed -n "s\/: test\\\$\/\/p" \| LC_ALL=C sort \| tee /);
    const selection = /awk -v count="\$DW_EXECUTION_SHARDS" -v shard="\$shard" "([^"]+)"/.exec(bootstrap);
    assert.ok(selection, 'the execution tests are selected by the listed round-robin');
    const names = Array.from({length: 489}, (_, index) => `suite::test_${String(index).padStart(3, '0')}`);
    const deal = (shard, count) => {
      const run = spawnSync('awk', ['-v', `count=${count}`, '-v', `shard=${shard}`, selection[1]], {input: names.join('\n') + '\n', encoding: 'utf8'});
      assert.equal(run.status, 0, run.stderr);
      return run.stdout.trim().split('\n');
    };
    const halves = [deal(1, 2), deal(2, 2)];
    assert.deepEqual([...halves[0], ...halves[1]].sort(), names);
    assert.equal(new Set([...halves[0], ...halves[1]]).size, names.length);
    assert.ok(Math.abs(halves[0].length - halves[1].length) <= 1);
  });
}

test('MySQL 8.4 runs the native tests with group commit on, and the other MySQL images with it off', () => {
  const block = job('mysql-native-execution');
  assert.equal([...block.matchAll(/^ {12}group_commit: 'true'$/gm)].length, 1);
  assert.match(block, /- label: mysql-8\.4\n(?: {12}.*\n)*? {12}group_commit: 'true'\n/);
  assert.match(block, /^ {6}DW_MYSQL_GROUP_COMMIT: \$\{\{ matrix\.group_commit \|\| 'false' \}\}$/m);
  const run = steps(block).find(step => step.name === 'Start the MySQL database and run the native tests');
  assert.match(run.text, /^ {12}-e DW_MYSQL_GROUP_COMMIT \\$/m);
});

test('MySQL 8.4 and PostgreSQL 16 keep the images the retired PHP matrix cells used', () => {
  assert.ok(job('mysql-native-execution').includes('          - label: mysql-8.4\n            image: ghcr.io/durable-workflow/ci-mysql@sha256:679e7e924f38a3cbb62a3d7df32924b83f7321a602d3f9f967c01b3df18495d6\n'));
  assert.ok(job('postgres-native-execution').includes('          - label: postgres-16\n            image: ghcr.io/durable-workflow/ci-postgres@sha256:f1c3376c26f2609ab9f29f71f824103fe2fcd8ee0346485cb6122a4f93df6f94\n'));
});

test('PostgreSQL native selection runs each half once and stops on discovery or suite failure', t => {
  const root = mkdtempSync(join(tmpdir(), 'postgres-selection-'));
  t.after(() => rmSync(root, {recursive: true, force: true}));
  const bin = join(root, 'bin');
  mkdirSync(bin);
  const testExecutable = `#!/usr/bin/env node
const {appendFileSync} = require('node:fs');
const args = process.argv.slice(2);
const name = require('node:path').basename(process.argv[1]);
appendFileSync(process.env.DW_SELECTION_CALLS, JSON.stringify([name, ...args]) + '\\n');
const kind = args.includes('--list') ? 'list' : name === 'postgres-qualification' ? 'database' : 'execution';
if (process.env.DW_SELECTION_FAIL === kind) process.exit(7);
if (kind === 'list') process.stdout.write(process.env.DW_SELECTION_LIST);
`;
  for (const name of ['execution', 'postgres-qualification']) {
    writeFileSync(join(bin, name), testExecutable, {mode: 0o755});
  }
  const bootstrap = steps(job('postgres-native-execution')).find(step => step.name === 'Start the PostgreSQL database and run the native tests');
  const literal = /<<'RUST_TESTS'\n([^]*?)\n\s+RUST_TESTS\n/.exec(bootstrap.text)?.[1];
  assert.ok(literal);
  const script = literal.replace('evidence=/evidence', 'evidence="$DW_SELECTION_EVIDENCE"')
    .replaceAll('/target/debug/postgres-qualification', 'postgres-qualification')
    .replaceAll('/target/debug/execution', 'execution');
  const names = ['suite::z', 'suite::b', 'suite::a', 'suite::x', 'suite::c'];
  const run = (part, {fail = '', empty = false} = {}) => {
    const evidence = mkdtempSync(join(root, 'case-'));
    const calls = join(evidence, 'calls.jsonl');
    const result = spawnSync('bash', ['-c', script], {encoding: 'utf8', timeout: 10000,
      env: {...process.env, PATH: `${bin}:${process.env.PATH}`, DW_NATIVE_PART: part,
        DW_EXECUTION_SHARDS: '2', DW_SELECTION_EVIDENCE: evidence, DW_SELECTION_CALLS: calls,
        DIRECT_ADDRESS: '192.0.2.10', RUNTIME_ADDRESS: '192.0.2.20', DW_SELECTION_FAIL: fail,
        DW_SELECTION_LIST: empty ? '' : names.map(name => `${name}: test\n`).join('')}});
    return {...result, evidence, calls: existsSync(calls)
      ? readFileSync(calls, 'utf8').trim().split('\n').map(line => JSON.parse(line)) : []};
  };
  const halves = ['native-tests', 'native-tests-b'].map(part => run(part));
  const selected = halves.map((half, index) => {
    assert.equal(half.status, 0, half.stderr);
    assert.equal(half.calls.filter(args => args[0] === 'postgres-qualification').length, index === 0 ? 1 : 0);
    const executions = half.calls.filter(args => args.includes('--exact'));
    assert.equal(executions.length, 1);
    const selectedNames = readFileSync(join(half.evidence, `execution-shard${index === 0 ? '' : '-b'}.txt`), 'utf8')
      .trim().split('\n');
    assert.deepEqual(executions[0].slice(executions[0].indexOf('--test-threads=2') + 1), selectedNames);
    const rows = readFileSync(join(half.evidence, 'postgres-native-timings.tsv'), 'utf8').trim().split('\n');
    assert.equal(rows.shift(), 'stage\telapsed_seconds\texit_code');
    const stages = rows.map(line => {
      const [stage, seconds, status] = line.split('\t');
      assert.match(seconds, /^\d+$/);
      assert.equal(status, '0');
      return stage;
    });
    assert.deepEqual(stages, [...(index === 0 ? ['qualification'] : []), 'list_execution', 'execution']);
    const witness = readFileSync(join(half.evidence, 'postgres-native-runner.tsv'), 'utf8');
    assert.match(witness, /^started\t[^\n]+\ndirect_address\t192\.0\.2\.10\nruntime_address\t192\.0\.2\.20\nexecution_started\t[^\n]+\nfinished\t[^\n]+\n$/);
    return selectedNames;
  });
  assert.deepEqual(selected, [['suite::a', 'suite::c', 'suite::z'], ['suite::b', 'suite::x']]);
  assert.deepEqual([...selected[0], ...selected[1]].sort(), [...names].sort());
  for (const options of [{empty: true}, {fail: 'list'}, {fail: 'execution'}, {fail: 'database'}]) {
    const refused = run('native-tests', options);
    assert.notEqual(refused.status, 0);
    if (options.empty || options.fail === 'list' || options.fail === 'database') {
      assert.equal(refused.calls.some(args => args.includes('--exact')), false);
    }
  }
});
