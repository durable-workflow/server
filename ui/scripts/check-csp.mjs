#!/usr/bin/env node
// Scans dist/ for anything the Server's Content-Security-Policy would block,
// and for anything that would reach a host other than the Server:
//
//   default-src 'none'; script-src 'self'; style-src 'self';
//   img-src 'self' data:; connect-src 'self'; font-src 'self';
//   base-uri 'none'; form-action 'self'; frame-ancestors 'none'
//
// It also prints the bundle size, raw and gzip.
import { readFileSync, readdirSync, statSync } from 'node:fs';
import { extname, join, relative } from 'node:path';
import { fileURLToPath } from 'node:url';
import { gzipSync } from 'node:zlib';

const dist = fileURLToPath(new URL('../dist/', import.meta.url));

// URLs that appear in the bundle as plain strings and are never fetched: XML
// namespace identifiers, and the link Vue prints in production error messages.
const ALLOWED_URL_PREFIXES = [
  'http://www.w3.org/2000/svg',
  'http://www.w3.org/1998/Math/MathML',
  'http://www.w3.org/1999/xlink',
  'http://www.w3.org/XML/1998/namespace',
  'https://vuejs.org/error-reference/',
];

/**
 * @param {string} dir
 * @returns {string[]}
 */
function walk(dir) {
  return readdirSync(dir).flatMap((name) => {
    const path = join(dir, name);
    return statSync(path).isDirectory() ? walk(path) : [path];
  });
}

/** @type {string[]} */
let files;
try {
  files = walk(dist);
} catch {
  console.error('dist/ is missing. Run npm run build first.');
  process.exit(1);
}

/** @type {string[]} */
const problems = [];
/** @type {(file: string, message: string) => void} */
const report = (file, message) => {
  problems.push(`${relative(dist, file)}: ${message}`);
};

/**
 * @param {string} file
 * @param {string} text
 */
function checkUrls(file, text) {
  for (const match of text.matchAll(/(?:https?:)?\/\/[a-z0-9.-]+\.[a-z]{2,}[^\s"'`)<>]*/gi)) {
    const url = match[0];
    if (!/^https?:/i.test(url) && !/^\/\/[a-z0-9-]+\.[a-z]/i.test(url)) continue;
    if (url.startsWith('//') && text[match.index - 1] !== '"' && text[match.index - 1] !== "'" && text[match.index - 1] !== '(') continue;
    if (ALLOWED_URL_PREFIXES.some((prefix) => url.startsWith(prefix))) continue;
    report(file, `external URL ${url}`);
  }
}

for (const file of files) {
  const ext = extname(file);
  const text = readFileSync(file, 'utf8');

  if (ext === '.html' || ext === '.svg') {
    // Every opening tag must load a file, and nothing may sit before its end
    // tag. End tags may carry whitespace or junk before ">" (</script >).
    for (const match of text.matchAll(/<script\b([^>]*)>/gi)) {
      const start = (match.index ?? 0) + match[0].length;
      const end = text.slice(start).search(/<\/script\b[^>]*>/i);
      const body = end === -1 ? text.slice(start) : text.slice(start, start + end);
      if (!/\bsrc\s*=/i.test(match[1] ?? '') || body.trim() !== '') report(file, 'inline <script>');
    }
    if (/<style\b/i.test(text)) report(file, 'inline <style> element');
    if (/\sstyle\s*=/i.test(text)) report(file, 'style= attribute');
    if (/\son[a-z]+\s*=/i.test(text)) report(file, 'inline event handler attribute');
    if (/javascript:/i.test(text)) report(file, 'javascript: URL');
    if (/<base\b/i.test(text)) report(file, '<base> element (blocked by base-uri none)');
    checkUrls(file, text);
  }

  if (relative(dist, file) === 'index.html') {
    if (!/<meta name="dw-waterline-base" content="\.\/"/.test(text)) report(file, 'missing <meta name="dw-waterline-base" content="./">');
    for (const match of text.matchAll(/\b(?:src|href)="([^"]*)"/g)) {
      if (!match[1]?.startsWith('./')) report(file, `asset reference "${match[1]}" must start with ./ so the Server can rewrite it`);
    }
  }

  if (ext === '.js') {
    if (/\beval\s*\(/.test(text)) report(file, 'eval(');
    if (/\bnew\s+Function\s*\(/.test(text)) report(file, 'new Function(');
    if (/\bsetTimeout\s*\(\s*["'`]/.test(text) || /\bsetInterval\s*\(\s*["'`]/.test(text)) report(file, 'string passed to setTimeout or setInterval');
    if (/document\.write\s*\(/.test(text)) report(file, 'document.write(');
    if (/\bsendBeacon\b/.test(text)) report(file, 'navigator.sendBeacon (telemetry)');
    if (/\bimportScripts\s*\(/.test(text)) report(file, 'importScripts(');
    if (/setAttribute\(\s*["'`]style["'`]/.test(text)) report(file, "setAttribute('style')");
    // Static HTML strings Vue inserts with innerHTML must not carry inline styles or handlers.
    if (/<[a-z][^<>`]*\sstyle=\\?["']/i.test(text)) report(file, 'style= attribute inside a static HTML string');
    if (/<[a-z][^<>`]*\son[a-z]+=\\?["']/i.test(text)) report(file, 'event handler attribute inside a static HTML string');
    checkUrls(file, text);
  }

  if (ext === '.css') {
    if (/@import\b/i.test(text)) report(file, '@import');
    if (/@font-face\b/i.test(text)) report(file, '@font-face (no web fonts are bundled)');
    for (const match of text.matchAll(/url\(\s*["']?([^"')]*)/gi)) {
      const target = match[1] ?? '';
      if (!target.startsWith('data:') && !target.startsWith('./') && !target.startsWith('#')) report(file, `url(${target})`);
    }
    checkUrls(file, text);
  }

  if (!['.html', '.js', '.css', '.svg'].includes(ext)) report(file, `unexpected file type ${ext || '(none)'}`);
}

if (problems.length > 0) {
  console.error(`CSP check failed with ${problems.length} problem(s):`);
  for (const problem of problems) console.error(`  - ${problem}`);
  process.exit(1);
}

let raw = 0;
let gzip = 0;
for (const file of files) {
  const bytes = readFileSync(file);
  raw += bytes.length;
  gzip += gzipSync(bytes, { level: 9 }).length;
}
/** @param {number} bytes */
const kib = (bytes) => `${(bytes / 1024).toFixed(1)} KiB`;
console.log(`CSP check passed for ${files.length} files. Bundle size: ${kib(raw)} raw, ${kib(gzip)} gzip.`);
