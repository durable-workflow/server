// Shared fixture jobs use separate runners for their declared parts. The
// SQLite corpus has two disjoint selections; other checks retain one owner.
// Preparation and artifact verification cover every part that needs them.
import test from 'node:test';
import assert from 'node:assert/strict';
import {createHash} from 'node:crypto';
import {existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync} from 'node:fs';
import {spawnSync} from 'node:child_process';
import {tmpdir} from 'node:os';
import {join} from 'node:path';

const workflow = readFileSync('.github/workflows/server-parity.yml', 'utf8');
const PARTS = ['native-tests', 'corpus', 'restarts', 'cohorts', 'sdk-directions', 'corrected-markers'];
const SHARED_NODES = 'Start the published PHP and native nodes the corpus parts share';
const NATIVE_DEBUG_PREP = new Set(['Require a successful native debug producer',
  "Fetch this run's native debug server", "Verify and install this run's native debug server"]);
const POSTGRES_TEST_PREP = new Set(['Require a successful PostgreSQL test producer',
  "Fetch this run's PostgreSQL test executables", "Verify and install this run's PostgreSQL test executables"]);
const EVERY_PART = [/^actions\/checkout@/, /^Pull the pinned images, retrying registry errors$/, /^Fetch /,
  /^Restore native Cargo dependencies from trusted main$/, /^Discard restored native workspace outputs before rebuilding$/,
  /^Create TLS fixture certificates$/, /^Bootstrap published /, /^Collect /, /^Summarize /, /^Retain /];

test('fixture artifact manifests bind every embedded Composer lock', () => {
  const root = 'tests/Fixtures/ServerParityProfiles';
  let bound = 0;
  const digest = path => createHash('sha256').update(readFileSync(path)).digest('hex');
  for (const profile of readdirSync(root, {withFileTypes: true}).filter(entry => entry.isDirectory())) {
    const directory = join(root, profile.name);
    for (const name of readdirSync(directory).filter(entry => /^artifacts(?:-.+)?\.json$/.test(entry))) {
      const artifacts = JSON.parse(readFileSync(join(directory, name)));
      const suffix = /^artifacts(?:-(.+))?\.json$/.exec(name)[1];
      if (artifacts.embedded_composer_lock_sha256) {
        const lock = join(directory, suffix ? `embedded-${suffix}` : 'embedded', 'composer.lock');
        assert.equal(digest(lock), artifacts.embedded_composer_lock_sha256,
          `${profile.name}/${name}: current embedded lock`);
        bound++;
      }
      if (artifacts.embedded_original?.composer_lock_sha256) {
        const lock = join(directory, 'embedded-original', 'composer.lock');
        assert.equal(digest(lock), artifacts.embedded_original.composer_lock_sha256,
          `${profile.name}/${name}: original embedded lock`);
        bound++;
      }
    }
  }
  assert.ok(bound > 0, 'at least one embedded lock identity is bound');
});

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

// The parts a step runs in, read from its condition.
function partsOf(step, parts = PARTS) {
  if (NATIVE_DEBUG_PREP.has(step.name)) {
    const hasNativeTests = parts.includes('native-tests');
    assert.equal(step.condition, hasNativeTests
      ? "${{ matrix.part != 'native-tests' && matrix.part != 'native-tests-b' }}" : null, step.name);
    return parts.filter(part => part !== 'native-tests');
  }
  if (EVERY_PART.some(pattern => pattern.test(step.name))) return parts;
  const either = /^\$\{\{ (?:matrix\.part == '[a-z-]+' \|\| )+matrix\.part == '[a-z-]+' \}\}$/.test(step.condition ?? '');
  if (either) return [...step.condition.matchAll(/matrix\.part == '([a-z-]+)'/g)].map(match => match[1]);
  const only = /matrix\.part == '([a-z-]+)'/.exec(step.condition ?? '');
  if (only) return [only[1]];
  const except = /matrix\.part != '([a-z-]+)'/.exec(step.condition ?? '');
  if (except) return parts.filter(part => part !== except[1]);
  return parts;
}

for (const [name, key] of [['mysql-execution', 'Compare three runtimes'], ['postgres-storage', 'Compare three runtimes'],
  ['execution-and-codec', 'Execute and compare Rust']]) {
  test(`${name} keeps every check in its declared parts`, () => {
    const block = job(name);
    const matrixParts = name === 'execution-and-codec'
      ? ['native-tests', 'corpus', 'corpus-b', ...PARTS.slice(2)] : PARTS.slice(1);
    // A push to main the merge queue already qualified keeps only native-tests
    // in execution-and-codec, so it can save main's native dependency cache.
    const fullParts = name === 'execution-and-codec'
      ? `        part: \${{ fromJSON(needs.changes.outputs.full == 'false' && '["native-tests"]' || '${JSON.stringify(matrixParts)}') }}`
      : `        part: [${matrixParts.join(', ')}]`;
    assert.ok(block.split('\n').includes(fullParts), `${name}: ${fullParts}`);
    assert.match(block, /^ {6}DW_PARITY_PART: \$\{\{ matrix\.part \}\}$/m);
    assert.match(block, /^ {4}timeout-minutes: 60$/m);
    const all = steps(block);
    for (const step of all) {
      const parts = partsOf(step, matrixParts);
      if (NATIVE_DEBUG_PREP.has(step.name)) {
        assert.deepEqual(parts, matrixParts.filter(part => part !== 'native-tests'),
          `${name}: debug preparation runs in exactly the non-native-test parts`);
      } else if (parts.length === matrixParts.length) {
        assert.ok(EVERY_PART.some(pattern => pattern.test(step.name)), `${name}: "${step.name}" must belong to one part`);
      } else if (step.name === SHARED_NODES) {
        assert.deepEqual(parts, name === 'execution-and-codec' ? ['corpus', 'corpus-b', 'restarts'] : ['corpus', 'restarts'],
          `${name}: the shared nodes start for exactly the corpus parts`);
      } else if (name === 'execution-and-codec' && step.name.startsWith(key)) {
        assert.deepEqual(parts, ['corpus', 'corpus-b']);
      } else {
        assert.equal(parts.length, 1, `${name}: "${step.name}"`);
      }
    }
    const inPart = part => all.filter(step => partsOf(step, matrixParts).length === 1 && partsOf(step, matrixParts)[0] === part).map(step => step.name);
    assert.ok(partsOf(all.find(step => step.name.startsWith(key)), matrixParts).includes('corpus'),
      `${name}: the corpus comparison is in the corpus part`);
    assert.equal(all.filter(step => step.name === SHARED_NODES).length, 1, `${name}: one shared node start`);
    assert.equal(all.find(step => step.name === SHARED_NODES).id, 'prepare_runtime_comparison', name);
    // Both parts need every node the original step started, including the
    // published PHP maintenance loop the patch profiles pause and resume.
    assert.match(all.find(step => step.name === SHARED_NODES).text, /--name "\$RESOURCE_SCOPE-php-maintenance"/, name);
    // The profiles and restart cases run in their own part, against nodes the
    // part starts itself, so the corpus part no longer waits for them.
    const restarts = inPart('restarts');
    assert.equal(restarts.length, 1, `${name}: ${restarts}`);
    assert.match(restarts[0], /^Compare published patch, legacy-marker and range-repair profiles/, name);
    const profiles = all.find(step => step.name === restarts[0]).text;
    for (const profile of ['published-sdk-patch-profile.sh', 'legacy-marker-profile.sh', 'range-repair-profile.sh']) {
      assert.ok(profiles.includes(profile), `${name}: ${profile} runs in the restarts part`);
    }
    const corpus = all.find(step => step.name.startsWith(key)).text;
    assert.ok(!/published-sdk-patch-profile|legacy-marker-profile|range-repair-profile|docker kill/.test(corpus),
      `${name}: the corpus comparison no longer runs the profiles or restart cases`);
    // The published-SDK direction lanes run once, in their own part, so the
    // corpus part no longer waits for them.
    assert.deepEqual(inPart('sdk-directions'), ['Compare every published-SDK direction profile in three concurrent lanes'], name);
    const lanes = all.filter(step => step.text.includes('sdk-direction-lanes.sh')).map(step => step.name);
    assert.deepEqual(lanes, ['Compare every published-SDK direction profile in three concurrent lanes'], `${name}: lanes run in one step`);
    const cohorts = inPart('cohorts');
    for (const cohort of ['Start the shared native node the cohorts use', 'Compare separate configured role-token cohort',
      'Back up, take over and resume a separate published PHP upgrade source',
      'Back up, take over and resume a published PHP 2.9.7 upgrade source',
      'Compare installed local external payload consumers',
      'Compare published query deadlines and installed Worker authority',
      'Compare pinned PHP, embedded and native worker-fencing source cohort',
      'Compare SDK temporary database pressure with declared fault limits']) {
      assert.ok(cohorts.includes(cohort), `${name}: ${cohort} is in the cohorts part`);
    }
    // The corrected marker cohort runs alone in its part, against that part's
    // own native node, so the cohorts part no longer waits for it.
    assert.deepEqual(inPart('corrected-markers'), ['Start the native node the corrected marker cohort uses',
      'Compare corrected markers, ranges, clocks and activity expiry', 'Retire corrected cohort resources'], name);
    // Cleanups still run after a failure within their part.
    for (const step of all.filter(step => step.name.startsWith('Retire '))) {
      const part = {
        'Retire corrected cohort resources': 'corrected-markers',
        'Retire Native database TLS fixtures': 'native-tests',
      }[step.name] ?? 'cohorts';
      assert.equal(step.condition, `\${{ always() && matrix.part == '${part}' }}`, step.name);
    }
    const corrected = all.find(step => step.name.startsWith('Compare corrected markers'));
    assert.match(corrected.condition, /steps\.prepare_corrected\.outcome == 'success'/);
    assert.equal(all.find(step => step.name === 'Start the native node the corrected marker cohort uses').id, 'prepare_corrected');
    assert.doesNotMatch(block, /steps\.prepare_runtime_comparison\.outcome/);
    assert.equal(all.find(step => step.name === 'Start the shared native node the cohorts use').id, 'prepare_cohorts');
    // Each part retains its own summary.
    assert.match(block, /^ {10}name: [a-z-]+(?:-\$\{\{ matrix\.label \}\})?-\$\{\{ matrix\.part \}\}$/m);
    // The native database suites or the codec suite run once, in native-tests.
    if (name === 'execution-and-codec') {
      assert.ok(inPart('native-tests').some(step => /^(Verify TLS|Execute official Rust codec)/.test(step)), `${name}: native-tests checks`);
    }
    if (name === 'execution-and-codec') {
      const tls = all.find(step => step.text.includes('scripts/conformance/native-database-tls.sh'));
      assert.ok(tls);
      assert.deepEqual(partsOf(tls, matrixParts), ['native-tests']);
    }
  });
}

test('PostgreSQL execution runs only the native test parts with their existing bootstrap and evidence', () => {
  const fixtures = job('postgres-storage');
  const execution = job('postgres-native-execution');
  const executionSteps = steps(execution);
  const images = block => [...block.matchAll(/^ {12}image: (ghcr\.io\/durable-workflow\/ci-postgres@sha256:[a-f0-9]{64})$/gm)]
    .map(match => match[1]);
  assert.equal(images(fixtures).length, 2);
  // Native-only PostgreSQL majors run the native tests without the PHP
  // reference fixtures. PostgreSQL 18 is the first (server#1660).
  const nativeOnly = ['ghcr.io/durable-workflow/ci-postgres@sha256:64c8b0d31e4ab6ea665e8426ea406a94bf52de3c05b3a4a8bf713704eefa9328'];
  assert.deepEqual(images(execution), [...images(fixtures), ...nativeOnly]);
  assert.match(execution, /part: \[native-tests, native-tests-b\]/);
  assert.deepEqual(executionSteps.filter(step => POSTGRES_TEST_PREP.has(step.name)).map(step => step.name),
    [...POSTGRES_TEST_PREP]);
  assert.ok(executionSteps.filter(step => POSTGRES_TEST_PREP.has(step.name)).every(step => step.condition === null));
  assert.ok(steps(fixtures).every(step => !POSTGRES_TEST_PREP.has(step.name)));
  const names = ['bootstrap', 'pull', 'cleanup', 'summary'];
  for (const name of names) {
    assert.match(fixtures, new RegExp(`run: &postgres-${name} \\|`));
    assert.match(execution, new RegExp(`run: \\*postgres-${name}\\n`));
  }
  assert.equal(executionSteps.find(step => step.name.startsWith('Verify TLS')).condition, "${{ matrix.part == 'native-tests' }}");
  assert.ok(steps(fixtures).every(step => !step.name.startsWith('Verify TLS')));
  assert.match(execution, /name: postgres-storage-\$\{\{ matrix\.label \}\}-\$\{\{ matrix\.part \}\}/);
});

test('MySQL execution keeps all three database labels and both native shards', () => {
  const fixtures = job('mysql-execution');
  const execution = job('mysql-native-execution');
  const matrixImages = block => [...block.matchAll(/^ {12}image: (ghcr\.io\/durable-workflow\/ci-(?:mysql|mariadb)@sha256:[a-f0-9]{64})$/gm)]
    .map(match => match[1]);
  assert.equal(matrixImages(fixtures).length, 3);
  assert.deepEqual(matrixImages(execution), matrixImages(fixtures));
  assert.match(execution, /part: \[native-tests, native-tests-b\]/);
  for (const tag of ['pull', 'certificates', 'bootstrap', 'cleanup', 'summary']) {
    assert.ok(fixtures.includes(`run: &mysql-${tag} |`), tag);
    assert.ok(execution.includes(`run: *mysql-${tag}\n`), tag);
  }
  assert.equal(steps(execution).find(step => step.name.startsWith('Verify TLS')).condition, "${{ matrix.part == 'native-tests' }}");
  assert.ok(steps(fixtures).every(step => !step.name.startsWith('Verify TLS')));
  assert.doesNotMatch(execution, /published-sdk-adapters|cargo (test|build)/);
  assert.match(execution, /name: mysql-execution-\$\{\{ matrix\.label \}\}-\$\{\{ matrix\.part \}\}/);
});

test('the database bootstraps run the native suites only in the native-tests parts', () => {
  const postgres = steps(job('postgres-storage')).find(step => step.name.startsWith('Bootstrap published '));
  assert.match(postgres.text, /case "\$DW_PARITY_PART" in\n\s+native-tests\|native-tests-b\)\n[^]*?docker exec /);
  assert.match(postgres.text, /-e DW_PARITY_PART -e DW_EXECUTION_SHARDS \\\n/);
  assert.match(postgres.text, /docker network connect "\$runtime_network" "\$rust_runner"\n[^]*?docker exec [^\n]+"\$rust_runner" bash -s <<'RUST_TESTS'\n\s+set -o pipefail/);
  const mysql = steps(job('mysql-execution')).find(step => step.name.startsWith('Bootstrap published '));
  assert.match(mysql.text, /-e DW_PARITY_PART -e DW_EXECUTION_SHARDS \\\n/);
  assert.doesNotMatch(mysql.text, /cargo (test|build)/);
  assert.match(mysql.text, /\/target\/debug\/postgres-qualification runtime::mysql:: --ignored/);
  assert.match(mysql.text, /\/target\/debug\/execution --exact --nocapture --test-threads=2/);
});

for (const [family, sharded] of [
  ['mysql-native-execution', ['mysql-8.0', 'existing-php-mysql-matrix', 'mariadb-10.11']],
  ['postgres-native-execution', ['existing-php-matrix', 'postgres-17', 'postgres-18']],
]) {
  test(`${family} splits execution tests into two exhaustive disjoint parts`, () => {
    const block = job(family);
    assert.match(block, /^ {6}DW_EXECUTION_SHARDS: \$\{\{ matrix\.execution_shards \|\| 1 \}\}$/m);
    // Both parts receive their database settings from the label's include entry.
    const include = block.slice(block.indexOf('\n        include:\n'), block.indexOf('\n    env:\n'));
    const entries = include.split(/\n {10}- /).slice(1).map(text => Object.fromEntries(
      [...('label: ' + text.replace(/^label: /, '')).matchAll(/^\s*([a-z_]+): (\S+)$/gm)].map(match => match.slice(1))));
    for (const name of sharded) {
      const pair = entries.filter(entry => entry.label === name);
      assert.equal(pair.length, 1, JSON.stringify(entries));
      const [label] = pair;
      assert.equal(label.part, undefined);
      assert.equal(label.execution_shards, '2');
    }
    assert.ok(entries.filter(entry => !sharded.includes(entry.label)).every(entry => !entry.execution_shards && !entry.part));
    // The selection the bootstrap runs: list, sort bytewise, deal round-robin.
    const postgres = family === 'postgres-native-execution';
    const bootstrap = steps(job(postgres ? 'postgres-storage' : 'mysql-execution')).find(step => step.name.startsWith('Bootstrap published ')).text;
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
    // A label with one shard runs the whole suite in native-tests.
    assert.deepEqual(deal(1, 1), names);
  });
}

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
  const bootstrap = steps(job('postgres-storage')).find(step => step.name.startsWith('Bootstrap published '));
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
      env: {...process.env, PATH: `${bin}:${process.env.PATH}`, DW_PARITY_PART: part,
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

test('every readiness probe bounds each request, so one silent connection cannot stall a part', () => {
  const probes = workflow.match(/curl[^\n]*\n?[^\n]*\/api\/ready/g) ?? [];
  assert.ok(probes.length >= 20, `${probes.length} readiness probes`);
  for (const probe of probes) assert.match(probe, /--connect-timeout \d+ --max-time \d+ "?(http:|\$url\/)/, probe);
});
