import assert from 'node:assert/strict';
import {execFileSync} from 'node:child_process';
import {createHash} from 'node:crypto';
import {copyFileSync, lstatSync, readFileSync, readdirSync, writeFileSync} from 'node:fs';
import {resolve} from 'node:path';
import {fileURLToPath} from 'node:url';

const digest = value => createHash('sha256').update(value).digest('hex');
const git = (root, ...args) => execFileSync('/usr/bin/git', args, {cwd: root, encoding: 'utf8'}).trim();
// The committed Native crate, as scripts/ci/native-tree.sh identifies it.
const nativeCratePaths = root => readFileSync(resolve(root, 'scripts/ci/native-crate-paths.txt'), 'utf8')
  .split('\n').filter(Boolean);
const nativeTree = (root, crate) => digest(execFileSync('/usr/bin/git',
  ['ls-tree', '-r', '--full-tree', 'HEAD', '--', ...crate], {cwd: root}));
const ARTIFACTS = {
  server: {files: ['server'], profile: 'dev', jobs: 2, memory: 6442450944},
  'postgres-tests': {files: ['execution', 'postgres-qualification', 'server'], profile: 'test', jobs: 1,
    memory: 8589934592},
};

function artifactKind(env) {
  const kind = env.NATIVE_DEBUG_ARTIFACT_KIND ?? 'server';
  assert.ok(Object.hasOwn(ARTIFACTS, kind), 'unknown native debug artifact kind');
  return kind;
}

const required = (env, key, pattern) => {
  const value = env[key];
  assert.equal(typeof value, 'string', `${key} is required`);
  assert.match(value, pattern, `${key} is invalid`);
  return value;
};

function identity(root, env, consumer) {
  const kind = artifactKind(env);
  const artifact = ARTIFACTS[kind];
  const source_revision = git(root, 'rev-parse', 'HEAD');
  assert.equal(required(env, 'GITHUB_SHA', /^[a-f0-9]{40}$/), source_revision,
    'native debug source does not match the workflow checkout');
  const crate = nativeCratePaths(root);
  assert.equal(git(root, 'status', '--porcelain', '--untracked-files=all', '--', ...crate), '',
    'native debug source must match the committed native tree');
  const attempt = required(env, 'GITHUB_RUN_ATTEMPT', /^[1-9]\d{0,9}$/);
  const producerAttempt = consumer && env.NATIVE_BUILD_RUN_ATTEMPT !== undefined
    ? required(env, 'NATIVE_BUILD_RUN_ATTEMPT', /^[1-9]\d{0,9}$/) : attempt;
  assert.ok(Number(producerAttempt) <= Number(attempt), 'native debug producer attempt is in the future');
  return {
    source_revision,
    native_tree: nativeTree(root, crate),
    cargo_lock_sha256: digest(readFileSync(resolve(root, 'Cargo.lock'))),
    compiler_image: required(env, 'NATIVE_RUST_IMAGE', /^mirror\.gcr\.io\/library\/rust@sha256:[a-f0-9]{64}$/),
    repository: required(env, 'GITHUB_REPOSITORY', /^[A-Za-z0-9_.-]+\/[A-Za-z0-9_.-]+$/),
    github_run_id: required(env, 'GITHUB_RUN_ID', /^[1-9]\d{0,19}$/),
    github_run_attempt: producerAttempt,
    runner_os: required(env, 'RUNNER_OS', /^Linux$/),
    runner_arch: required(env, 'RUNNER_ARCH', /^(X64|ARM64)$/),
    ...(kind === 'server' ? {} : {kind}),
    profile: artifact.profile,
    locked: true,
    jobs: artifact.jobs,
    resources: {nano_cpus: 2000000000, memory_bytes: artifact.memory, memory_swap_bytes: artifact.memory},
  };
}

function regularFile(path) {
  assert.ok(lstatSync(path).isFile(), `native debug artifact requires a regular file: ${path}`);
  return readFileSync(path);
}

export function stagePostgresTests(directory, cargoMessages, target) {
  const selected = new Map();
  for (const line of cargoMessages.trim().split('\n')) {
    const message = JSON.parse(line);
    if (message.reason !== 'compiler-artifact' || message.profile?.test !== true || !message.executable) continue;
    const name = message.target.name;
    let filename;
    if (name === 'execution' && message.target.kind.includes('test')) filename = 'execution';
    if (name === 'durable_workflow_server' && message.target.kind.includes('lib')) filename = 'postgres-qualification';
    if (!filename) continue;
    const executable = /^\/target\/(debug\/deps\/[A-Za-z0-9_-]+)$/.exec(message.executable);
    assert.ok(executable, `unexpected Cargo executable path for ${filename}`);
    assert.ok(!selected.has(filename), `duplicate Cargo executable for ${filename}`);
    selected.set(filename, resolve(target, executable[1]));
  }
  assert.equal(selected.size, 2, 'Cargo did not build both PostgreSQL test executables');
  selected.set('server', resolve(target, 'debug/durable-workflow-server'));
  for (const [name, source] of selected) {
    assert.ok(lstatSync(source).isFile(), `expected a regular Cargo executable for ${name}`);
    copyFileSync(source, resolve(directory, name));
  }
}

function checksums(directory, files) {
  return [...files, 'build.json'].map(file => `${digest(regularFile(resolve(directory, file)))}  ${file}\n`).join('');
}

export function createArtifact(directory, compiler, seconds, {root = process.cwd(), env = process.env} = {}) {
  assert.match(compiler, /^rustc \d+\.\d+\.\d+[^\r\n]{0,200}$/,
    'native debug artifact needs the actual compiler version');
  assert.ok(Number.isSafeInteger(seconds) && seconds >= 0, 'invalid native debug build duration');
  const record = {
    ...identity(root, env, false),
    compiler,
    binary_sha256: digest(regularFile(resolve(directory, 'server'))),
    build_duration_seconds: seconds,
  };
  writeFileSync(resolve(directory, 'build.json'), `${JSON.stringify(record, null, 2)}\n`);
  writeFileSync(resolve(directory, 'SHA256SUMS'), checksums(directory, ARTIFACTS[artifactKind(env)].files));
  return record;
}

export function verifyArtifact(directory, {root = process.cwd(), env = process.env} = {}) {
  assert.ok(lstatSync(directory).isDirectory(), 'native debug artifact must be a directory');
  const files = ARTIFACTS[artifactKind(env)].files;
  assert.deepEqual(new Set(readdirSync(directory)), new Set(['SHA256SUMS', 'build.json', ...files]),
    files.length === 1 ? 'native debug artifact must contain only the binary and its identity/checksums'
      : 'PostgreSQL test artifact must contain only the expected executables and identity/checksums');
  const record = JSON.parse(regularFile(resolve(directory, 'build.json')).toString('utf8'));
  const expected = identity(root, env, true);
  for (const [key, value] of Object.entries(expected)) {
    assert.deepEqual(record[key], value, `native debug artifact ${key} does not match this job`);
  }
  assert.match(record.compiler, /^rustc \d+\.\d+\.\d+[^\r\n]{0,200}$/,
    'invalid native debug compiler version');
  assert.ok(Number.isSafeInteger(record.build_duration_seconds) && record.build_duration_seconds >= 0,
    'invalid native debug build duration');
  assert.equal(record.binary_sha256, digest(regularFile(resolve(directory, 'server'))),
    'native debug binary checksum mismatch');
  assert.equal(regularFile(resolve(directory, 'SHA256SUMS')).toString('utf8'), checksums(directory, files),
    'native debug artifact checksum list mismatch');
  return record;
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  try {
    const [action, directory, compiler, seconds, ...extra] = process.argv.slice(2);
    assert.ok(extra.length === 0 && (directory || action === 'identity'),
      'usage: native-debug-artifact.mjs identity | create DIR COMPILER SECONDS | verify DIR | stage-postgres-tests DIR MESSAGES TARGET');
    let record;
    if (action === 'identity' && directory === undefined) {
      record = identity(process.cwd(), process.env, false);
    } else if (action === 'create') {
      record = createArtifact(directory, compiler, Number(seconds));
    } else if (action === 'verify' && compiler === undefined) {
      record = verifyArtifact(directory);
    } else if (action === 'stage-postgres-tests' && compiler && seconds) {
      stagePostgresTests(directory, readFileSync(compiler, 'utf8'), seconds);
      process.exit(0);
    } else {
      assert.fail('unknown native debug artifact operation');
    }
    process.stdout.write(`${JSON.stringify(record)}\n`);
  } catch (error) {
    process.stderr.write(`Native debug artifact refused: ${error.message}\n`);
    process.exitCode = 1;
  }
}
