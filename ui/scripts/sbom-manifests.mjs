#!/usr/bin/env node
// Copies the manifest and license files of every production package in
// package-lock.json (the packages not marked "dev" or "devOptional", which
// can reach the shipped bundle) from node_modules into OUT_DIR, keeping their
// node_modules paths.
//
// The Server binary embeds the built UI, so an image scanner cannot see these
// packages. Dockerfile.native copies OUT_DIR into the runtime image, where
// SBOM generators and vulnerability scanners read the package.json files.
//
// usage: node scripts/sbom-manifests.mjs OUT_DIR
import { copyFileSync, existsSync, mkdirSync, readdirSync, readFileSync } from 'node:fs';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';

const out = process.argv[2];
if (!out || process.argv.length !== 3) {
  console.error('usage: node scripts/sbom-manifests.mjs OUT_DIR');
  process.exit(2);
}
const root = fileURLToPath(new URL('..', import.meta.url));
const lock = JSON.parse(readFileSync(join(root, 'package-lock.json'), 'utf8'));
const LICENSE_FILE = /^(licen[cs]e|copying|notice)(\.|-|$)/i;

const problems = [];
const copied = [];
for (const [path, meta] of Object.entries(lock.packages)) {
  if (path === '' || meta.dev || meta.devOptional || meta.link) continue;
  const manifest = join(root, path, 'package.json');
  if (!existsSync(manifest)) {
    problems.push(`${path}: not installed; run npm ci first`);
    continue;
  }
  const installed = JSON.parse(readFileSync(manifest, 'utf8'));
  if (installed.version !== meta.version) {
    problems.push(`${path}: installed ${installed.version}, locked ${meta.version}`);
    continue;
  }
  const target = join(out, path);
  mkdirSync(target, { recursive: true });
  copyFileSync(manifest, join(target, 'package.json'));
  for (const file of readdirSync(join(root, path))) {
    if (LICENSE_FILE.test(file)) copyFileSync(join(root, path, file), join(target, file));
  }
  copied.push(`${installed.name}@${installed.version}`);
}
for (const name of Object.keys(lock.packages[''].dependencies ?? {})) {
  if (!copied.some((entry) => entry.startsWith(`${name}@`))) problems.push(`${name}: a direct dependency was not copied`);
}
if (problems.length > 0) {
  console.error(problems.join('\n'));
  process.exit(1);
}
console.log(`Copied the manifests of ${copied.length} production packages to ${out}.`);
