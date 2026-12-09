import assert from 'node:assert/strict';
import {execFileSync, spawnSync} from 'node:child_process';
import {createHash} from 'node:crypto';
import {copyFileSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, symlinkSync, writeFileSync} from 'node:fs';
import {tmpdir} from 'node:os';
import {dirname, join, resolve} from 'node:path';
import test from 'node:test';
import {fileURLToPath} from 'node:url';
import {createArtifact, stagePostgresTests, verifyArtifact} from '../../scripts/ci/native-debug-artifact.mjs';

const repository = resolve(dirname(fileURLToPath(import.meta.url)), '../..');
const compiler = 'rustc 1.99.0 (test fixture)';
const digest = path => createHash('sha256').update(readFileSync(path)).digest('hex');
const workflow = readFileSync(join(repository, '.github/workflows/server-parity.yml'), 'utf8');
function workflowJob(id) {
  const match = new RegExp(`\\n  ${id}:\\n([\\s\\S]*?)(?=\\n  [a-z0-9-]+:|$)`).exec(workflow);
  assert.ok(match, `missing workflow job ${id}`);
  return match[1];
}

function fixture(t) {
  const root = mkdtempSync(join(tmpdir(), 'native-debug-artifact-'));
  t.after(() => rmSync(root, {recursive: true, force: true}));
  mkdirSync(join(root, 'src'), {recursive: true});
  writeFileSync(join(root, 'Cargo.lock'), '# fixture lock\n');
  writeFileSync(join(root, 'Cargo.toml'), '[package]\nname="fixture"\nversion="0.0.0"\n');
  writeFileSync(join(root, 'src/main.rs'), 'fn main() {}\n');
  mkdirSync(join(root, 'scripts/ci'), {recursive: true});
  for (const name of ['native-debug-artifact.mjs', 'native-debug-build.sh', 'native-crate-paths.txt']) {
    copyFileSync(join(repository, 'scripts/ci', name), join(root, 'scripts/ci', name));
  }
  const git = (...args) => execFileSync('/usr/bin/git', args, {cwd: root, encoding: 'utf8'}).trim();
  git('init', '-q');
  git('add', '.');
  git('-c', 'user.name=Fixture', '-c', 'user.email=fixture@example.invalid', 'commit', '-qm', 'fixture');
  const env = {...process.env, GITHUB_SHA: git('rev-parse', 'HEAD'), GITHUB_REPOSITORY: 'fixture/server',
    GITHUB_RUN_ID: '12345', GITHUB_RUN_ATTEMPT: '1', GITHUB_JOB: 'native-debug-build',
    RESOURCE_SCOPE: 'dw-native-debug-12345-1-native-debug-build',
    NATIVE_RUST_IMAGE: `mirror.gcr.io/library/rust@sha256:${'a'.repeat(64)}`, RUNNER_OS: 'Linux', RUNNER_ARCH: 'X64'};
  delete env.NATIVE_BUILD_RUN_ATTEMPT;
  delete env.NATIVE_DEBUG_ARTIFACT_KIND;
  const directory = join(root, 'artifact');
  mkdirSync(directory);
  writeFileSync(join(directory, 'server'), 'not an executable: artifact-integrity test fixture\n');
  const options = {root, env};
  createArtifact(directory, compiler, 7, options);
  return {root, directory, env, options};
}

test('a consumer accepts only the bound binary and identity files', t => {
  const {directory, options} = fixture(t);
  const actual = verifyArtifact(directory, options);
  assert.equal(actual.build_duration_seconds, 7);
  assert.equal(actual.profile, 'dev');
  assert.equal(actual.locked, true);
});

test('PostgreSQL artifact stages and binds both Cargo test executables', t => {
  const {root, directory, env, options} = fixture(t);
  const target = join(root, 'target');
  mkdirSync(join(target, 'debug/deps'), {recursive: true});
  for (const file of ['debug/durable-workflow-server', 'debug/deps/execution-a', 'debug/deps/lib-b']) {
    writeFileSync(join(target, file), file);
  }
  const artifact = (name, kind, file) => JSON.stringify({reason: 'compiler-artifact',
    target: {name, kind: [kind]}, profile: {test: true}, executable: `/target/debug/deps/${file}`});
  const execution = artifact('execution', 'test', 'execution-a');
  const qualification = artifact('durable_workflow_server', 'lib', 'lib-b');
  assert.throws(() => stagePostgresTests(directory, execution, target), /both PostgreSQL/);
  assert.throws(() => stagePostgresTests(directory, [execution, execution, qualification].join('\n'), target), /duplicate/);
  stagePostgresTests(directory, [execution, qualification].join('\n'), target);
  const testOptions = {root, env: {...env, NATIVE_DEBUG_ARTIFACT_KIND: 'postgres-tests'}};
  createArtifact(directory, compiler, 7, testOptions);
  assert.equal(verifyArtifact(directory, testOptions).profile, 'test');
  assert.throws(() => verifyArtifact(directory, options), /only the binary/);
  writeFileSync(join(directory, 'execution'), 'substituted test executable');
  assert.throws(() => verifyArtifact(directory, testOptions), /checksum list/);
});

test('PATH cannot replace the Git executable used for artifact identity', t => {
  const {root, directory, env} = fixture(t);
  const bin = join(root, 'fake-git');
  const marker = join(root, 'hijacked');
  mkdirSync(bin);
  writeFileSync(join(bin, 'git'), '#!/bin/sh\necho hijacked > "$GIT_HIJACK_MARKER"\nexit 99\n', {mode: 0o755});
  const run = spawnSync(process.execPath, ['scripts/ci/native-debug-artifact.mjs', 'verify', directory],
    {cwd: root, env: {...env, PATH: `${bin}:${env.PATH}`, GIT_HIJACK_MARKER: marker}, encoding: 'utf8'});
  assert.equal(run.status, 0, run.stderr);
  assert.equal(existsSync(marker), false);
});

for (const [name, key, value] of [
  ['another workflow run', 'GITHUB_RUN_ID', '54321'],
  ['another repository', 'GITHUB_REPOSITORY', 'other/server'],
  ['another compiler', 'NATIVE_RUST_IMAGE', `mirror.gcr.io/library/rust@sha256:${'b'.repeat(64)}`],
  ['another architecture', 'RUNNER_ARCH', 'ARM64'],
  ['another producer attempt', 'GITHUB_RUN_ATTEMPT', '2'],
  ['another checkout', 'GITHUB_SHA', '0'.repeat(40)],
]) {
  test(`refuses ${name}`, t => {
    const {directory, root, env} = fixture(t);
    assert.throws(() => verifyArtifact(directory, {root, env: {...env, [key]: value}}));
  });
}

test('a failed-job retry can use its successful producer output from this same run', t => {
  const {directory, root, env} = fixture(t);
  const retry = {...env, GITHUB_RUN_ATTEMPT: '2', NATIVE_BUILD_RUN_ATTEMPT: '1'};
  assert.equal(verifyArtifact(directory, {root, env: retry}).github_run_attempt, '1');
  assert.throws(() => verifyArtifact(directory, {root, env: {...retry, NATIVE_BUILD_RUN_ATTEMPT: '3'}}));
});

for (const [key, value] of [['native_tree', '0'.repeat(40)], ['cargo_lock_sha256', '0'.repeat(64)],
  ['profile', 'release'], ['locked', false], ['jobs', 1], ['compiler', ''],
  ['resources', {nano_cpus: 2000000000, memory_bytes: 128, memory_swap_bytes: 128}],
  ['build_duration_seconds', -1]]) {
  test(`refuses a changed ${key} even with a recomputed metadata checksum`, t => {
    const {directory, options} = fixture(t);
    const path = join(directory, 'build.json');
    const record = JSON.parse(readFileSync(path));
    record[key] = value;
    writeFileSync(path, `${JSON.stringify(record)}\n`);
    writeFileSync(join(directory, 'SHA256SUMS'),
      `${digest(join(directory, 'server'))}  server\n${digest(path)}  build.json\n`);
    const reason = key === 'build_duration_seconds' ? 'duration' : key;
    assert.throws(() => verifyArtifact(directory, options), new RegExp(reason));
  });
}

test('refuses an edited native working tree before creating or accepting an artifact', t => {
  const {directory, root, options} = fixture(t);
  writeFileSync(join(root, 'src/main.rs'), 'fn main() { panic!() }\n');
  assert.throws(() => verifyArtifact(directory, options), /committed native tree/);
  assert.throws(() => createArtifact(directory, compiler, 1, options), /committed native tree/);
});

test('refuses binary tampering, checksum-list tampering and compiler-cache payloads', t => {
  const {directory, options} = fixture(t);
  writeFileSync(join(directory, 'server'), 'substituted binary\n');
  assert.throws(() => verifyArtifact(directory, options), /binary checksum/);
  createArtifact(directory, compiler, 7, options);
  writeFileSync(join(directory, 'SHA256SUMS'), 'untrusted list\n');
  assert.throws(() => verifyArtifact(directory, options), /checksum list/);
  createArtifact(directory, compiler, 7, options);
  mkdirSync(join(directory, 'target'));
  assert.throws(() => verifyArtifact(directory, options), /only the binary/);
});

test('refuses symlinked binary and metadata files', t => {
  const {root, directory, options} = fixture(t);
  for (const name of ['server', 'build.json', 'SHA256SUMS']) {
    const path = join(directory, name);
    const outside = join(root, `${name}.outside`);
    copyFileSync(path, outside);
    rmSync(path);
    symlinkSync(outside, path);
    assert.throws(() => verifyArtifact(directory, options), /regular file/);
    rmSync(path);
    copyFileSync(outside, path);
  }
});

test('identity preflight and existing-output guard refuse before any container starts', t => {
  const {root, env, directory} = fixture(t);
  const bin = fakeDocker(root);
  const log = join(root, 'docker-calls.jsonl');
  const commandEnv = {...env, PATH: `${bin}:${env.PATH}`, FAKE_DOCKER_LOG: log};
  const args = ['scripts/ci/native-debug-build.sh', 'artifact'];
  const existing = readFileSync(join(directory, 'server'));
  const run = spawnSync('bash', args, {cwd: root, env: commandEnv, encoding: 'utf8'});
  assert.notEqual(run.status, 0);
  assert.deepEqual(readFileSync(join(directory, 'server')), existing);
  assert.equal(existsSync(log), false);
  const badIdentity = spawnSync('bash', ['scripts/ci/native-debug-build.sh', 'other'],
    {cwd: root, env: {...commandEnv, GITHUB_SHA: '0'.repeat(40)}, encoding: 'utf8'});
  assert.notEqual(badIdentity.status, 0);
  assert.match(badIdentity.stderr, /workflow checkout/);
  assert.equal(existsSync(log), false);
  const badScope = spawnSync('bash', ['scripts/ci/native-debug-build.sh', 'other'],
    {cwd: root, env: {...commandEnv, RESOURCE_SCOPE: 'another-job-scope'}, encoding: 'utf8'});
  assert.notEqual(badScope.status, 0);
  assert.equal(existsSync(log), false);
});

function fakeDocker(root) {
  const bin = join(root, 'fake-bin');
  mkdirSync(bin);
  writeFileSync(join(bin, 'docker'), `#!/usr/bin/env node
import('node:fs').then(async fs => {
  const args = process.argv.slice(2);
  fs.appendFileSync(process.env.FAKE_DOCKER_LOG, JSON.stringify(args) + '\\n');
  if (args[0] !== 'run') return;
  const testBuild = args.some(arg => arg.includes('cargo test'));
  if (!testBuild && !args.some(arg => arg.includes('cargo build'))) return;
  if (process.env.FAKE_BUILD_FAIL) process.exit(23);
  if (process.env.FAKE_CHECK_FAIL && args.some(arg => arg.includes('cargo check --locked --offline --all-targets'))) process.exit(24);
  const target = args.find(arg => arg.endsWith(':/target')).slice(0, -8);
  fs.mkdirSync(target + '/debug', {recursive: true});
  fs.writeFileSync(target + '/debug/durable-workflow-server', 'fake compiled server\\n');
  if (testBuild) {
    const output = args.find(arg => arg.endsWith(':/artifact')).slice(0, -10);
    fs.mkdirSync(target + '/debug/deps');
    const entries = [['execution', 'test'], ['durable_workflow_server', 'lib']].map(([name, kind]) => {
      const executable = '/target/debug/deps/' + name + '-fixture';
      fs.writeFileSync(target + executable.slice(7), name);
      return JSON.stringify({reason: 'compiler-artifact', executable, profile: {test: true}, target: {name, kind: [kind]}});
    });
    fs.writeFileSync(output + '/cargo-messages.jsonl', entries.join('\\n'));
  }
  process.stdout.write('rustc 1.99.0 (fixture)\\n');
});
`, {mode: 0o755});
  return bin;
}

for (const failure of [false, 'build', 'check']) {
  test(`the build helper ${failure ? `refuses ${failure} failure within scoped ephemeral containers` : 'exports only the thin artifact'}`, t => {
    const {root, env} = fixture(t);
    const bin = fakeDocker(root);
    const log = join(root, 'docker-calls.jsonl');
    const commandEnv = {...env, PATH: `${bin}:${env.PATH}`, FAKE_DOCKER_LOG: log};
    if (failure === 'build') commandEnv.FAKE_BUILD_FAIL = '1';
    if (failure === 'check') commandEnv.FAKE_CHECK_FAIL = '1';
    const run = spawnSync('bash', ['scripts/ci/native-debug-build.sh', 'bundle'], {cwd: root, env: commandEnv, encoding: 'utf8'});
    assert.equal(run.status === 0, !failure, run.stderr);
    const calls = readFileSync(log, 'utf8').trim().split('\n').map(JSON.parse);
    const builds = calls.filter(args => args[0] === 'run');
    assert.equal(builds.length, 2);
    for (const args of builds) {
      assert.ok(args.includes('--rm') && args.includes('--init') && args.includes('--network=none'));
      assert.ok(args.includes('--cpus=2') && args.includes(env.NATIVE_RUST_IMAGE));
      assert.ok(args.includes(`--user=${process.getuid()}:${process.getgid()}`));
    }
    assert.deepEqual(builds[0].slice(-6), ['cargo', 'clean', '--locked', '--offline', '--package', 'durable-workflow-server']);
    assert.ok(builds[1].some(arg => arg.includes('cargo build --locked --offline --bin durable-workflow-server')));
    assert.ok(builds[1].some(arg => arg.includes('cargo check --locked --offline --all-targets')));
    if (failure === 'check') assert.equal(existsSync(join(root, 'bundle', 'build.json')), false);
    assert.ok(builds[1].includes('--memory=6g') && builds[1].includes('--memory-swap=6g'));
    assert.deepEqual(builds.map(args => args[args.indexOf('--name') + 1]),
      [`${env.RESOURCE_SCOPE}-clean`, `${env.RESOURCE_SCOPE}-build`]);
    assert.equal(calls.some(args => args[0] === 'rm'), false, 'cleanup belongs to the workflow always-step');
    if (!failure) verifyArtifact(join(root, 'bundle'), {root, env});
  });
}

test('the build helper stages the PostgreSQL bundle in one serial compile', t => {
  const {root, env} = fixture(t);
  const bin = fakeDocker(root);
  const log = join(root, 'docker-calls.jsonl');
  const commandEnv = {...env, PATH: `${bin}:${env.PATH}`, FAKE_DOCKER_LOG: log,
    NATIVE_DEBUG_ARTIFACT_KIND: 'postgres-tests'};
  const run = spawnSync('bash', ['scripts/ci/native-debug-build.sh', 'bundle'], {cwd: root, env: commandEnv, encoding: 'utf8'});
  assert.equal(run.status, 0, run.stderr);
  const builds = readFileSync(log, 'utf8').trim().split('\n').map(JSON.parse);
  assert.equal(builds.length, 2);
  assert.ok(builds[1].includes('CARGO_BUILD_JOBS=1') && builds[1].includes('--memory=8g'));
  assert.ok(builds[1].some(arg => arg.includes('cargo test --locked --offline --lib --test execution --no-run')));
  assert.equal(verifyArtifact(join(root, 'bundle'), {root, env: commandEnv}).kind, 'postgres-tests');
});

test('the producer shares only three files with pinned actions and bounded retention', () => {
  const producer = workflowJob('native-debug-build');
  assert.match(producer, /needs: changes\n {4}if: \$\{\{ needs\.changes\.outputs\.run == 'true' && needs\.changes\.outputs\.full != 'false' \}\}/);
  assert.match(producer, /persist-credentials: false/);
  assert.match(producer, /RESOURCE_SCOPE: dw-native-debug-\$\{\{ github\.run_id \}\}-\$\{\{ github\.run_attempt \}\}-\$\{\{ github\.job \}\}/);
  assert.match(producer, /artifact_name: \$\{\{ steps\.artifact\.outputs\.name \}\}/);
  assert.match(producer, /producer_attempt: \$\{\{ steps\.artifact\.outputs\.attempt \}\}/);
  assert.match(producer, /native-debug-build-%s-%s/);
  assert.match(producer, /bash scripts\/ci\/native-debug-build\.sh native-debug-build/);
  assert.match(producer, /node scripts\/ci\/native-debug-artifact\.mjs verify native-debug-build/);
  assert.match(producer, /actions\/upload-artifact@043fb46d1a93c77aae656e7c1c64a875d1fc6a0a/);
  const paths = producer.match(/          path: \|\n((?: {12}.+\n)+)/g).at(-1);
  assert.equal(paths, '          path: |\n            native-debug-build/server\n'
    + '            native-debug-build/build.json\n            native-debug-build/SHA256SUMS\n');
  assert.match(producer, /retention-days: 1\n {10}if-no-files-found: error/);
  assert.doesNotMatch(producer, /cache\/save|contents: write|packages: write/);
  assert.match(producer, /- name: Retire the owned debug build containers\n {8}if: always\(\)\n {8}run: \|\n {10}docker rm -f "\$RESOURCE_SCOPE-clean" "\$RESOURCE_SCOPE-build"/);
});

test('all non-test consumers verify the same-run artifact before installing the executable', () => {
  for (const id of ['mysql-execution', 'postgres-storage', 'execution-and-codec']) {
    const block = workflowJob(id);
    assert.ok(block.includes('needs: [changes, published-sdk-adapters, native-debug-build]'));
    // Only execution-and-codec runs on a push to main the merge queue already
    // qualified; its native-tests part saves main's dependency cache.
    assert.match(block, id === 'execution-and-codec'
      ? /if: \$\{\{ !cancelled\(\) && needs\.published-sdk-adapters\.result == 'success' \}\}/
      : /if: \$\{\{ !cancelled\(\) && needs\.published-sdk-adapters\.result == 'success' && needs\.changes\.outputs\.full != 'false' \}\}/);
    const download = block.slice(block.indexOf("      - name: Fetch this run's native debug server"),
      block.indexOf("      - name: Verify and install this run's native debug server"));
    if (id !== 'execution-and-codec') assert.doesNotMatch(download, /matrix\.part/);
    else assert.match(download, /matrix\.part != 'native-tests' && matrix\.part != 'native-tests-b'/);
    assert.match(download, /actions\/download-artifact@3e5f45b2cfb9172054b4087a40e8e0b5a5461e7c/);
    assert.match(download, /name: \$\{\{ needs\.native-debug-build\.outputs\.artifact_name \}\}/);
    assert.match(download, /digest-mismatch: error/);
    assert.doesNotMatch(download, /continue-on-error|run-id:|repository:/);
    assert.match(block, /NATIVE_BUILD_RUN_ATTEMPT: \$\{\{ needs\.native-debug-build\.outputs\.producer_attempt \}\}/);
    const verify = block.indexOf('node scripts/ci/native-debug-artifact.mjs verify native-debug-build');
    const install = block.indexOf('install -m 0755 native-debug-build/server rust-target/debug/durable-workflow-server');
    assert.ok(verify > 0 && install > verify, id);
  }
});

test('consumer preflight refuses a failed producer or missing identity before download', () => {
  for (const id of ['mysql-execution', 'postgres-storage', 'execution-and-codec']) {
    const block = workflowJob(id);
    const guard = block.slice(block.indexOf('      - name: Require a successful native debug producer'),
      block.indexOf("      - name: Fetch this run's native debug server"));
    if (id !== 'execution-and-codec') assert.doesNotMatch(guard, /matrix\.part/);
    else assert.match(guard, /matrix\.part != 'native-tests' && matrix\.part != 'native-tests-b'/);
    assert.match(guard, /NATIVE_BUILD_RESULT: \$\{\{ needs\.native-debug-build\.result \}\}/);
    const body = guard.match(/        run: \|\n((?: {10}[^\n]*\n)+)/)?.[1]
      .split('\n').map(line => line.slice(10)).join('\n');
    assert.ok(body);
    const env = {...process.env, GITHUB_RUN_ID: '12345', GITHUB_RUN_ATTEMPT: '2',
      NATIVE_BUILD_RESULT: 'success', NATIVE_BUILD_ARTIFACT: 'native-debug-build-12345-1',
      NATIVE_BUILD_RUN_ATTEMPT: '1'};
    const run = changes => spawnSync('bash', ['-c', body], {env: {...env, ...changes}, encoding: 'utf8'});
    assert.equal(run({}).status, 0);
    for (const changes of [{NATIVE_BUILD_RESULT: 'failure'}, {NATIVE_BUILD_RESULT: 'skipped'},
      {NATIVE_BUILD_RESULT: 'cancelled'}, {NATIVE_BUILD_ARTIFACT: ''},
      {NATIVE_BUILD_ARTIFACT: 'native-debug-build-99999-1'}, {NATIVE_BUILD_RUN_ATTEMPT: ''},
      {NATIVE_BUILD_RUN_ATTEMPT: '3'}, {NATIVE_BUILD_RUN_ATTEMPT: '01'},
      {NATIVE_BUILD_RUN_ATTEMPT: '10000000000'}]) {
      assert.notEqual(run(changes).status, 0, `${id}: ${JSON.stringify(changes)}`);
    }
  }
});

function databaseCommand(id, part) {
  const workflow = workflowJob(id);
  if (id === 'postgres-storage') {
    const command = /<<'RUST_TESTS'\n([^]*?)\n\s+RUST_TESTS\n/.exec(workflow)?.[1];
    const preflight = /^\s*(test -x rust-target\/debug\/durable-workflow-server)$/m.exec(workflow)?.[1];
    assert.ok(command && preflight, id);
    return part === 'native-tests' || part === 'native-tests-b' ? `${command}\n${preflight}` : preflight;
  }
  const command = /"\$\{NATIVE_RUST_IMAGE\}" -c \\\n\s+'([^']+)'/.exec(workflow)?.[1];
  assert.ok(command, id);
  return command;
}

function runDatabaseCommand(t, id, part, binary = true, listExit = 0) {
  const root = mkdtempSync(join(tmpdir(), 'native-debug-cargo-'));
  t.after(() => rmSync(root, {recursive: true, force: true}));
  mkdirSync(join(root, 'bin'));
  mkdirSync(join(root, 'evidence'));
  mkdirSync(join(root, 'target/debug'), {recursive: true});
  if (binary) writeFileSync(join(root, 'target/debug/durable-workflow-server'), 'fixture\n', {mode: 0o755});
  const log = join(root, 'cargo.jsonl');
  writeFileSync(log, '');
  writeFileSync(join(root, 'bin/cargo'), `#!/usr/bin/env node
const fs = require('node:fs');
const args = process.argv.slice(2);
fs.appendFileSync(process.env.CARGO_CALL_LOG, JSON.stringify(args) + '\\n');
if(args.includes('--list')) {
  console.log('case_a: test\\ncase_b: test');
  process.exit(Number(process.env.CARGO_LIST_EXIT || 0));
}
`, {mode: 0o755});
  for (const name of ['execution', 'postgres-qualification']) {
    writeFileSync(join(root, 'target/debug', name), `#!/usr/bin/env node
const fs = require('node:fs');
const args = process.argv.slice(2);
fs.appendFileSync(process.env.CARGO_CALL_LOG, JSON.stringify(['${name}', ...args]) + '\\n');
if(args.includes('--list')) {
  console.log('case_a: test\\ncase_b: test');
  process.exit(Number(process.env.CARGO_LIST_EXIT || 0));
}
`, {mode: 0o755});
  }
  const script = databaseCommand(id, part)
    .replace('evidence=/evidence', `evidence="${root}/evidence"`)
    .replaceAll('/evidence/', `${root}/evidence/`).replaceAll('/target/', `${root}/target/`)
    .replaceAll('rust-target/', `${root}/target/`);
  const run = spawnSync('bash', ['-c', script], {encoding: 'utf8', env: {...process.env,
    PATH: `${root}/bin:${process.env.PATH}`, CARGO_CALL_LOG: log, CARGO_LIST_EXIT: String(listExit),
    DW_PARITY_PART: part, DW_EXECUTION_SHARDS: '2', DIRECT_ADDRESS: '192.0.2.10', RUNTIME_ADDRESS: '192.0.2.20'}});
  const calls = readFileSync(log, 'utf8').trim().split('\n').filter(Boolean).map(JSON.parse);
  const listed = join(root, 'evidence/execution-listed-tests.txt');
  const selected = join(root, `evidence/execution-shard${part === 'native-tests-b' ? '-b' : ''}.txt`);
  return {...run, calls, listed: existsSync(listed) ? readFileSync(listed, 'utf8') : null,
    selected: existsSync(selected) ? readFileSync(selected, 'utf8') : null};
}

for (const part of ['native-tests', 'native-tests-b']) {
  test(`MySQL ${part} runs the same qualified inventory from the verified bundle`, t => {
    const run = runDatabaseCommand(t, 'mysql-execution', part);
    assert.equal(run.status, 0, run.stderr);
    const expected = part === 'native-tests' ? [
      ['postgres-qualification', 'runtime::mysql::', '--ignored', '--skip',
        'runtime::mysql::tests::bootstrap_child', '--skip',
        'runtime::mysql::tests::binlogged_checkpoint_upgrade_resumes_with_scoped_trigger_definer',
        '--nocapture', '--test-threads=2'],
    ] : [];
    expected.push(['execution', '--list', '--format', 'terse'],
      ['execution', '--exact', '--nocapture', '--test-threads=2',
        part === 'native-tests' ? 'case_a' : 'case_b']);
    assert.deepEqual(run.calls, expected);
    assert.equal(run.listed, 'case_a\ncase_b\n');
    assert.equal(run.selected, part === 'native-tests' ? 'case_a\n' : 'case_b\n');
  });
  test(`MySQL ${part} refuses a failing test-list command even with partial output`, t => {
    const run = runDatabaseCommand(t, 'mysql-execution', part, true, 7);
    assert.notEqual(run.status, 0);
    assert.equal(run.calls.some(args => args.includes('--exact')), false);
    assert.equal(run.calls.some(args => args[0] === 'build'), false);
  });
}

for (const part of ['native-tests', 'native-tests-b']) {
  test(`PostgreSQL ${part} runs the same qualified inventory from the verified bundle`, t => {
    const run = runDatabaseCommand(t, 'postgres-storage', part);
    assert.equal(run.status, 0, run.stderr);
    const expected = part === 'native-tests' ? [
      ['postgres-qualification', 'runtime::postgres::tests::qualification_', '--ignored', '--nocapture'],
    ] : [];
    expected.push(['execution', '--list', '--format', 'terse'],
      ['execution', '--exact', '--nocapture', '--test-threads=2', part === 'native-tests' ? 'case_a' : 'case_b']);
    assert.deepEqual(run.calls, expected);
    assert.equal(run.listed, 'case_a\ncase_b\n');
    assert.equal(run.selected, part === 'native-tests' ? 'case_a\n' : 'case_b\n');
  });
  test(`PostgreSQL ${part} refuses a failing test-list command even with partial output`, t => {
    const run = runDatabaseCommand(t, 'postgres-storage', part, true, 7);
    assert.notEqual(run.status, 0);
    assert.equal(run.calls.some(args => args.includes('--exact')), false);
    assert.equal(run.calls.some(args => args[0] === 'build'), false);
  });
}

test('database corpus/profile parts never invoke Cargo and fail without their executable', t => {
  for (const id of ['postgres-storage']) {
    for (const part of ['corpus', 'restarts', 'cohorts', 'sdk-directions', 'corrected-markers']) {
      const present = runDatabaseCommand(t, id, part);
      assert.equal(present.status, 0, `${id}/${part}: ${present.stderr}`);
      assert.deepEqual(present.calls, []);
      const missing = runDatabaseCommand(t, id, part, false);
      assert.notEqual(missing.status, 0, `${id}/${part} must fail without the verified executable`);
      assert.deepEqual(missing.calls, [], 'there must be no fallback build');
    }
  }
});
