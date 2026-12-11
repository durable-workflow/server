#!/usr/bin/env node
// Checks every package in package-lock.json against a license allowlist.
//
// Packages that can reach the shipped bundle (not marked "dev") must use a
// permissive license compatible with MIT. Build and test tooling may also use
// BlueOak-1.0.0 (permissive). MPL-2.0 is allowed only for the named
// development packages below, which never ship in dist/.
import { readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';

const PERMISSIVE = new Set(['MIT', 'ISC', 'BSD-2-Clause', 'BSD-3-Clause', 'Apache-2.0', '0BSD']);
const DEV_ONLY = new Set(['BlueOak-1.0.0']);
const DEV_EXCEPTIONS = new Map([
  // Accessibility checks in the unit tests.
  ['axe-core', 'MPL-2.0'],
  // The CSS minifier Vite uses at build time, and its native binaries.
  ['lightningcss', 'MPL-2.0'],
]);

const lockPath = fileURLToPath(new URL('../package-lock.json', import.meta.url));
const lock = JSON.parse(readFileSync(lockPath, 'utf8'));
if (lock.lockfileVersion < 2 || !lock.packages) {
  console.error('package-lock.json must be lockfile version 2 or later.');
  process.exit(1);
}

/** @type {string[]} */
const problems = [];
let checked = 0;
for (const [path, meta] of Object.entries(lock.packages)) {
  if (path === '' || meta.link) continue;
  checked += 1;
  const name = path.slice(path.lastIndexOf('node_modules/') + 'node_modules/'.length);
  const license = typeof meta.license === 'string' ? meta.license : null;
  const resolvedFromRegistry = typeof meta.resolved === 'string' && meta.resolved.startsWith('https://registry.npmjs.org/');
  if (!resolvedFromRegistry) problems.push(`${name}: not resolved from registry.npmjs.org (${meta.resolved ?? 'no resolved URL'})`);
  if (typeof meta.integrity !== 'string' || !meta.integrity.startsWith('sha512-')) problems.push(`${name}: no sha512 integrity hash`);
  if (!license) {
    problems.push(`${name}: no license recorded in the lockfile`);
    continue;
  }
  if (PERMISSIVE.has(license)) continue;
  if (meta.dev === true) {
    if (DEV_ONLY.has(license)) continue;
    const base = name.startsWith('lightningcss') ? 'lightningcss' : name;
    if (DEV_EXCEPTIONS.get(base) === license) continue;
  }
  problems.push(`${name}@${meta.version}: ${license}${meta.dev ? ' (dev)' : ' (can ship)'} is not allowed`);
}

if (problems.length > 0) {
  console.error(`License check failed for ${problems.length} package(s):`);
  for (const problem of problems) console.error(`  - ${problem}`);
  process.exit(1);
}
console.log(`License check passed for ${checked} packages.`);
