#!/usr/bin/env node

import assert from 'node:assert/strict';
import {execFileSync, spawnSync} from 'node:child_process';
import {writeFileSync} from 'node:fs';
import {copyFile, lstat, mkdir, mkdtemp, readFile, readlink, rm, symlink, writeFile} from 'node:fs/promises';
import {tmpdir} from 'node:os';
import {dirname, join, resolve} from 'node:path';
import test from 'node:test';
import {fileURLToPath} from 'node:url';

import {generatedConsumerPaths} from './sync-source-release.mjs';

const repositoryRoot = resolve(fileURLToPath(new URL('../..', import.meta.url)));
const generator = join(repositoryRoot, 'scripts/ci/sync-source-release.mjs');
const remediation = 'node scripts/ci/sync-source-release.mjs --write';

function runGenerator(root, mode) {
  return spawnSync(process.execPath, [generator, ...mode, '--root', root], {
    cwd: repositoryRoot,
    encoding: 'utf8',
  });
}

// A version as a literal regular expression fragment.
function literal(version) {
  return version.replaceAll('.', String.raw`\.`);
}

function nextServerRelease(version) {
  const match = /^(.*-(?:alpha|beta|rc)\.)(\d+)$/.exec(version);
  if (match) {
    return `${match[1]}${Number(match[2]) + 1}`;
  }
  return nextPatch(version);
}

function nextPatch(version) {
  const match = /^(\d+)\.(\d+)\.(\d+)$/.exec(version);
  assert.ok(match, `chart version ${version} must be stable SemVer`);
  return `${match[1]}.${match[2]}.${Number(match[3]) + 1}`;
}

async function copyRepositoryFiles(destination) {
  const paths = execFileSync(
    'git',
    ['ls-files', '--cached', '-z'],
    {cwd: repositoryRoot, encoding: 'utf8'},
  ).split('\0').filter(path => path &&
    !['composer.json', 'composer.lock', 'docker-compose.php-source.yml'].includes(path));

  const copied = [];
  for (const path of paths) {
    const source = join(repositoryRoot, path);
    const target = join(destination, path);
    const stat = await lstat(source);
    if (!stat.isSymbolicLink() && !stat.isFile()) continue;
    await mkdir(dirname(target), {recursive: true});
    if (stat.isSymbolicLink()) {
      await symlink(await readlink(source), target);
    } else {
      await copyFile(source, target);
    }
    copied.push(path);
  }
  return copied;
}

test('only the Helm chart follows the source release', () => {
  // Server #1727 retired the PHP 2.x Compose files and raw Kubernetes
  // manifests that followed server.version.
  assert.deepEqual([...generatedConsumerPaths].sort((left, right) => left.localeCompare(right)), [
    'k8s/helm/durable-workflow/Chart.yaml',
    'k8s/helm/durable-workflow/README.md',
    'k8s/helm/durable-workflow/values.yaml',
  ]);
});

test('a record that still carries the PHP server.version is refused', async () => {
  const temporaryRoot = await mkdtemp(join(tmpdir(), 'server-retired-source-release-'));
  try {
    await copyRepositoryFiles(temporaryRoot);
    const manifestPath = join(temporaryRoot, 'resources/release/source-release.json');
    const current = JSON.parse(await readFile(manifestPath, 'utf8'));
    assert.equal(current.schema, 'durable-workflow.server.source-release/v2');
    assert.ok(!Object.hasOwn(current, 'server'), 'server.version was retired with the PHP Server');

    const cases = [
      [{...current, schema: 'durable-workflow.server.source-release/v1', server: {version: '2.11.8'}}, /retired PHP server\.version/],
      [{...current, server: {version: '2.11.8'}}, /unexpected field\(s\): server/],
      [{...current, helm_chart: {version: current.helm_chart.version}}, /helm_chart\.app_version must be an exact SemVer/],
      [{...current, schema: 'durable-workflow.server.source-release/v3'}, /schema must be durable-workflow\.server\.source-release\/v2/],
    ];
    for (const [record, message] of cases) {
      writeFileSync(manifestPath, `${JSON.stringify(record, null, 2)}\n`);
      for (const mode of [['--check'], ['--write'], ['--print', 'chart-app-version']]) {
        const result = runGenerator(temporaryRoot, mode);
        assert.equal(result.status, 1, `${mode.join(' ')} accepted ${JSON.stringify(record)}`);
        assert.match(result.stderr, message);
      }
    }

    await writeFile(manifestPath, `${JSON.stringify(current, null, 2)}\n`);
    const retiredField = runGenerator(temporaryRoot, ['--print', 'server-version']);
    assert.equal(retiredField.status, 2);
    assert.match(retiredField.stderr, /--print <chart-version\|chart-app-version>/);
    const appVersion = runGenerator(temporaryRoot, ['--print', 'chart-app-version']);
    assert.equal(appVersion.status, 0, appVersion.stderr);
    assert.equal(appVersion.stdout, `${current.helm_chart.app_version}\n`);
  } finally {
    await rm(temporaryRoot, {recursive: true, force: true});
  }
});

test('a simulated next release fans out without rewriting history or retaining stale current identity', async () => {
  const temporaryRoot = await mkdtemp(join(tmpdir(), 'server-source-release-'));
  try {
    const paths = await copyRepositoryFiles(temporaryRoot);
    const manifestPath = join(temporaryRoot, 'resources/release/source-release.json');
    const manifest = JSON.parse(await readFile(manifestPath, 'utf8'));
    const previousChart = manifest.helm_chart.version;
    const previousChartApp = manifest.helm_chart.app_version;
    const nextChart = nextServerRelease(previousChart);
    const nextChartApp = nextServerRelease(previousChartApp);
    manifest.helm_chart.version = nextChart;
    manifest.helm_chart.app_version = nextChartApp;
    await writeFile(manifestPath, `${JSON.stringify(manifest, null, 2)}\n`);

    const upgradingPath = 'k8s/helm/durable-workflow/docs/UPGRADING.md';
    const chartPath = 'k8s/helm/durable-workflow/Chart.yaml';
    const upgradingBefore = await readFile(join(temporaryRoot, upgradingPath), 'utf8');
    const chartBefore = await readFile(join(temporaryRoot, chartPath), 'utf8');
    assert.ok(
      upgradingBefore.includes('## Per-version migration notes'),
      'upgrade history must retain its versioned-record boundary',
    );
    const historyOffset = chartBefore.indexOf('  artifacthub.io/changes: |');
    assert.notEqual(historyOffset, -1, 'Chart.yaml must retain its historical changelog');
    const chartHistoryBefore = chartBefore.slice(historyOffset);

    const write = runGenerator(temporaryRoot, ['--write']);
    assert.equal(write.status, 0, write.stderr);
    assert.match(write.stdout, new RegExp(`Helm chart ${literal(nextChart)} and Server ${literal(nextChartApp)}`));

    assert.ok(
      write.stderr.includes(`name "Server ${nextChartApp}"`),
      'a pairing whose change log names another Server must be pointed at it',
    );
    const unannounced = runGenerator(temporaryRoot, ['--check']);
    assert.equal(unannounced.status, 1, 'the change log must name the Server the chart selects');
    assert.ok(unannounced.stderr.includes('artifacthub.io/changes'), unannounced.stderr);

    assert.equal(
      await readFile(join(temporaryRoot, upgradingPath), 'utf8'),
      upgradingBefore,
      'release generation must not rewrite immutable upgrade history',
    );
    const chartAfter = await readFile(join(temporaryRoot, chartPath), 'utf8');
    assert.equal(
      chartAfter.slice(chartAfter.indexOf('  artifacthub.io/changes: |')),
      chartHistoryBefore,
      'release generation must not rewrite the Artifact Hub changelog',
    );
    assert.match(chartAfter, new RegExp(`^version: ${literal(nextChart)}$`, 'm'));
    assert.match(chartAfter, new RegExp(`^appVersion: "${literal(nextChartApp)}"$`, 'm'));
    assert.ok(chartAfter.includes(`docker.io/durableworkflow/server:${nextChartApp}"`));
    const values = await readFile(join(temporaryRoot, 'k8s/helm/durable-workflow/values.yaml'), 'utf8');
    assert.match(values, new RegExp(String.raw`^ {2}tag: "${literal(nextChartApp)}"$`, 'm'));

    const stale = [];
    for (const path of paths) {
      const bytes = await readFile(join(temporaryRoot, path));
      if (bytes.includes(0)) {
        continue;
      }
      let source = bytes.toString('utf8');
      if (path === chartPath) {
        source = source.slice(0, source.indexOf('  artifacthub.io/changes: |'));
      } else if (path === upgradingPath) {
        source = source.slice(0, source.indexOf('## Per-version migration notes'));
      }
      if (source.includes(previousChartApp)) {
        stale.push(path);
      }
    }
    if (previousChartApp.includes('-')) {
      assert.deepEqual(
        stale,
        [],
        `prior-current Server identity remains outside immutable history: ${stale.join(', ')}`,
      );
    }

    // The release author writes the change log; then the pairing checks.
    await writeFile(
      join(temporaryRoot, chartPath),
      chartAfter.replace(
        /^( {6}description: ")/m,
        `$1Selects native Server ${nextChartApp}. `,
      ),
    );
    const check = runGenerator(temporaryRoot, ['--check']);
    assert.equal(check.status, 0, check.stderr);
    // A longer version that merely starts with the Server's is not a match.
    await writeFile(
      join(temporaryRoot, chartPath),
      chartAfter.replace(
        /^( {6}description: ")/m,
        `$1Selects native Server ${nextChartApp}0. `,
      ),
    );
    assert.equal(runGenerator(temporaryRoot, ['--check']).status, 1);
    await writeFile(
      join(temporaryRoot, chartPath),
      chartAfter.replace(
        /^( {6}description: ")/m,
        `$1Selects native Server ${nextChartApp}. `,
      ),
    );

    const valuesPath = join(temporaryRoot, 'k8s/helm/durable-workflow/values.yaml');
    await writeFile(
      valuesPath,
      (await readFile(valuesPath, 'utf8')).replace(nextChartApp, previousChartApp),
    );
    const drift = runGenerator(temporaryRoot, ['--check']);
    assert.equal(drift.status, 1);
    assert.match(drift.stderr, /k8s\/helm\/durable-workflow\/values\.yaml/);
    assert.ok(drift.stderr.includes(remediation));
  } finally {
    await rm(temporaryRoot, {recursive: true, force: true});
  }
});
