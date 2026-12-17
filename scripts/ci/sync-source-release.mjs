#!/usr/bin/env node

import {readFile, writeFile} from 'node:fs/promises';
import {resolve} from 'node:path';
import {fileURLToPath} from 'node:url';

const scriptPath = fileURLToPath(import.meta.url);
const defaultRepositoryRoot = resolve(fileURLToPath(new URL('../..', import.meta.url)));
const schema = 'durable-workflow.server.source-release/v2';
// v1 also carried server.version, the frozen PHP 2.x release that the raw
// Kubernetes manifests and PHP Compose files followed. Server #1727 removed
// those files, so v2 holds only the Helm chart and the native image it packages.
const retiredSchema = 'durable-workflow.server.source-release/v1';
const prerelease = String.raw`(?:0|[1-9]\d*)\.(?:0|[1-9]\d*)\.(?:0|[1-9]\d*)-(?:alpha|beta|rc)\.(?:0|[1-9]\d*)`;
const stableVersion = String.raw`(?:0|[1-9]\d*)\.(?:0|[1-9]\d*)\.(?:0|[1-9]\d*)`;
const version = `(?:${prerelease}|${stableVersion})`;
const remediation = 'node scripts/ci/sync-source-release.mjs --write';

function fail(message) {
  throw new Error(message);
}

function object(value, label) {
  if (value === null || typeof value !== 'object' || Array.isArray(value)) {
    fail(`${label} must be a JSON object`);
  }
  return value;
}

function exact(value, pattern, label) {
  if (typeof value !== 'string' || !new RegExp(`^${pattern}$`).test(value)) {
    fail(`${label} must be an exact SemVer value`);
  }
  return value;
}

export async function sourceRelease(repositoryRoot = defaultRepositoryRoot) {
  const path = resolve(repositoryRoot, 'resources/release/source-release.json');
  let record;
  try {
    record = JSON.parse(await readFile(path, 'utf8'));
  } catch (error) {
    fail(`resources/release/source-release.json is not valid JSON: ${error.message}`);
  }
  object(record, 'source release');
  if (record.schema === retiredSchema) {
    fail(`source release schema ${retiredSchema} carried the retired PHP server.version; use ${schema} with helm_chart only`);
  }
  if (record.schema !== schema) {
    fail(`source release schema must be ${schema}`);
  }
  const unexpected = Object.keys(record).filter((key) => !['schema', 'helm_chart'].includes(key));
  if (unexpected.length > 0) {
    fail(`source release has unexpected field(s): ${unexpected.join(', ')}; server.version was retired with the PHP 2.x Server`);
  }

  const chart = object(record.helm_chart, 'source release helm_chart');
  return {
    chartVersion: exact(chart.version, version, 'source release helm_chart.version'),
    // The native Server image the Helm chart packages.
    chartAppVersion: exact(chart.app_version, version, 'source release helm_chart.app_version'),
  };
}

function replaceExactly(source, pattern, replacement, expectedCount, path, label) {
  let count = 0;
  const rendered = source.replace(pattern, (...args) => {
    count += 1;
    return typeof replacement === 'function' ? replacement(...args) : replacement;
  });
  if (count !== expectedCount) {
    fail(`${path}: expected ${expectedCount} ${label}, found ${count}`);
  }
  return rendered;
}

const consumers = [
  {
    path: 'k8s/helm/durable-workflow/Chart.yaml',
    render(source, release) {
      let rendered = replaceExactly(
        source,
        new RegExp(String.raw`^(version:\s*)${version}\s*$`, 'm'),
        (_match, prefix) => `${prefix}${release.chartVersion}`,
        1,
        this.path,
        'top-level chart version',
      );
      rendered = replaceExactly(
        rendered,
        new RegExp(String.raw`^(appVersion:\s*["'])${version}(["']\s*)$`, 'm'),
        (_match, prefix, suffix) => `${prefix}${release.chartAppVersion}${suffix}`,
        1,
        this.path,
        'top-level appVersion',
      );
      return replaceExactly(
        rendered,
        new RegExp(String.raw`^(  dev\.durable-workflow\.image-reference:\s*["']docker\.io/durableworkflow/server:)${version}(["']\s*)$`, 'm'),
        (_match, prefix, suffix) => `${prefix}${release.chartAppVersion}${suffix}`,
        1,
        this.path,
        'release image annotation',
      );
    },
  },
  // The chart default and its README name the image the chart packages.
  ...[
    'k8s/helm/durable-workflow/values.yaml',
    'k8s/helm/durable-workflow/README.md',
  ].map((path) => ({
    path,
    render(source, release) {
      return replaceExactly(
        source,
        new RegExp(String.raw`^( {2}tag:\s*["'])${version}(["']\s*)$`, 'gm'),
        (_match, prefix, suffix) => `${prefix}${release.chartAppVersion}${suffix}`,
        1,
        path,
        'generated image tag',
      );
    },
  })),
];

export const generatedConsumerPaths = Object.freeze(consumers.map(({path}) => path));

export async function renderSourceRelease(repositoryRoot, release) {
  const rendered = new Map();
  const errors = [];
  for (const consumer of consumers) {
    try {
      const source = rendered.has(consumer.path)
        ? rendered.get(consumer.path)
        : await readFile(resolve(repositoryRoot, consumer.path), 'utf8');
      rendered.set(consumer.path, consumer.render(source, release));
    } catch (error) {
      errors.push(error.message);
    }
  }
  if (errors.length > 0) {
    fail(
      `source release consumer contract errors:\n - ${errors.join('\n - ')}\nRemediation: ${remediation}`,
    );
  }
  return rendered;
}

const chartPath = 'k8s/helm/durable-workflow/Chart.yaml';

// Artifact Hub shows the chart's `artifacthub.io/changes` block as the
// release's change log. The generator never writes that prose, so a pairing
// that forgets it ships the previous Server's notes in an immutable package
// (chart 6.8.0 described Server 3.60.1). Its latest entries must name the
// Server the chart now selects.
export function changesNameServer(chartSource, appVersion) {
  const lines = chartSource.split('\n');
  const start = lines.findIndex((line) => /^ {2}artifacthub\.io\/changes: \|\s*$/.test(line));
  if (start === -1) {
    return false;
  }
  const block = [];
  for (const line of lines.slice(start + 1)) {
    if (!/^ {4}/.test(line)) {
      break;
    }
    block.push(line);
  }
  const escaped = appVersion.replaceAll('.', String.raw`\.`);
  return new RegExp(String.raw`Server ${escaped}(?!\.?[0-9A-Za-z])`).test(block.join('\n'));
}

function changesRefusal(release) {
  return `${chartPath} artifacthub.io/changes must describe the Server it selects: name "Server ${release.chartAppVersion}" in its entries (the generator does not write this prose)`;
}

async function synchronize(repositoryRoot, write) {
  const release = await sourceRelease(repositoryRoot);
  const rendered = await renderSourceRelease(repositoryRoot, release);
  const changesCurrent = changesNameServer(rendered.get(chartPath), release.chartAppVersion);
  const stale = [];
  for (const [path, expected] of rendered) {
    const current = await readFile(resolve(repositoryRoot, path), 'utf8');
    if (current !== expected) {
      stale.push(path);
    }
  }

  if (!write && stale.length > 0) {
    fail(
      `source release metadata drift:\n - ${stale.join('\n - ')}\nRemediation: ${remediation}`,
    );
  }
  if (!write && !changesCurrent) {
    fail(changesRefusal(release));
  }
  if (write) {
    for (const path of stale) {
      await writeFile(resolve(repositoryRoot, path), rendered.get(path));
    }
    process.stdout.write(
      `Synchronized ${stale.length} source release consumer(s) for Helm chart ${release.chartVersion} and Server ${release.chartAppVersion}.\n`,
    );
    if (!changesCurrent) {
      process.stderr.write(`Next: ${changesRefusal(release)}.\n`);
    }
    return;
  }
  process.stdout.write(
    `Helm chart ${release.chartVersion} and Server ${release.chartAppVersion} source release consumers are synchronized.\n`,
  );
}

function usage() {
  process.stderr.write(
    'Usage: node scripts/ci/sync-source-release.mjs (--check | --write | --print <chart-version|chart-app-version>) [--root <repository>]\n',
  );
}

async function main() {
  const args = process.argv.slice(2);
  let repositoryRoot = defaultRepositoryRoot;
  const rootOffset = args.indexOf('--root');
  if (rootOffset !== -1) {
    if (!args[rootOffset + 1]) {
      usage();
      process.exitCode = 2;
      return;
    }
    repositoryRoot = resolve(args[rootOffset + 1]);
    args.splice(rootOffset, 2);
  }

  if (args.length === 1 && args[0] === '--check') {
    await synchronize(repositoryRoot, false);
    return;
  }
  if (args.length === 1 && args[0] === '--write') {
    await synchronize(repositoryRoot, true);
    return;
  }
  if (args.length === 2 && args[0] === '--print') {
    const release = await sourceRelease(repositoryRoot);
    const fields = {
      'chart-version': release.chartVersion,
      'chart-app-version': release.chartAppVersion,
    };
    if (!Object.hasOwn(fields, args[1])) {
      usage();
      process.exitCode = 2;
      return;
    }
    process.stdout.write(`${fields[args[1]]}\n`);
    return;
  }
  usage();
  process.exitCode = 2;
}

if (resolve(process.argv[1] ?? '') === resolve(scriptPath)) {
  main().catch((error) => {
    process.stderr.write(`error: ${error.message}\n`);
    process.exitCode = 1;
  });
}
