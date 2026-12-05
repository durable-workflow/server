// The Actions checks a GitHub merge queue waits for must run on merge_group.
// Queue activation is a separate repository setting. Sonar scans synthetic
// commits through default-branch workflow_run controls; the terminal Shared
// Server fixtures result is covered by ServerParityAggregateTest.mjs.
import test from 'node:test';
import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import {spawnSync} from 'node:child_process';

const workflow = name => readFileSync(`.github/workflows/${name}`, 'utf8');
// The top-level `on:` block, up to the next top-level key.
const triggers = text => {
  const start = text.indexOf('\non:\n');
  assert.notEqual(start, -1, 'workflow has an on: block');
  const rest = text.slice(start + 5);
  const end = rest.search(/\n[a-z_-]+:/);
  return end === -1 ? rest : rest.slice(0, end);
};

for (const name of ['phpunit-feature.yml', 'native-source.yml', 'server-parity.yml', 'public-boundary.yml']) {
  test(`${name} runs for merge queue groups`, () => {
    assert.match(triggers(workflow(name)), /^ {2}merge_group:\s*$/m);
  });
}

// The Sonar job receives SONAR_TOKEN and its fork guard is always true for a
// merge group, so candidate source must not reach it through the queue.
test('candidate-controlled merge_group workflows never receive the Sonar token', () => {
  assert.doesNotMatch(triggers(workflow('sonar.yml')), /merge_group/);
});

test('PHPUnit Feature diffs a queue group against its base', () => {
  const text = workflow('phpunit-feature.yml');
  const bases = text.match(/github\.event_name == 'merge_group' && github\.event\.merge_group\.base_sha/g) ?? [];
  assert.equal(bases.length, 3, 'OpenAPI and both corpus base revisions');
  assert.match(text, /github\.event\.pull_request\.base\.sha \|\| github\.event\.merge_group\.base_sha \|\| github\.event\.before/);
});

test('the Native source result requires applicable proofs on the exact queue base', () => {
  const text = workflow('native-source.yml');
  assert.match(text, /BASE_SHA: \$\{\{ github\.event\.pull_request\.base\.sha \|\| github\.event\.merge_group\.base_sha \|\|/);
  assert.match(text, /--verify-native-counterfactual --fetch-native-dependencies/);
  assert.match(text, /name: Native source result\n    needs: \[action-policy, contracts, codec-counterfactual\]\n    if: \$\{\{ always\(\) \}\}/);
  assert.match(text, /name: Require the central action policy result\n +env:\n +ACTION_POLICY_RESULT: \$\{\{ needs\.action-policy\.result \}\}\n +run: test "\$ACTION_POLICY_RESULT" = success/);
  const script = text.split('      - name: Require every applicable Native source check\n')[1]
    .split('\n').slice(1).map(line => line.slice(10)).join('\n');
  for (const [contracts, required, proofs, expected] of [
    ['success', 'true', 'success', 0],
    ['success', 'false', 'skipped', 0],
    ['success', 'true', 'failure', 1],
    ['success', 'true', 'skipped', 1],
    ['success', '', 'skipped', 1],
    ['failure', 'false', 'skipped', 1],
  ]) {
    const run = spawnSync('bash', ['-euc', script], {env: {...process.env,
      CONTRACTS_RESULT: contracts, NEEDS_CODEC_PROOFS: required, PROOFS_RESULT: proofs}});
    assert.equal(run.status, expected, `${contracts}/${required}/${proofs}`);
  }
});

test('Public Boundary scans a queue group over its exact range and still scans every push', () => {
  const text = workflow('public-boundary.yml');
  assert.match(text, /"merge_group" \]\]; then\n\s+range="\$\{\{ github\.event\.merge_group\.base_sha \}\}\.\.\$\{\{ github\.event\.merge_group\.head_sha \}\}"/);
  assert.match(triggers(text), /^ {2}push:\s*$/m);
  assert.doesNotMatch(triggers(text), /branches-ignore|branches:|paths/);
});

// A workflow the queue waits for may cancel only a superseded pull request
// run. PHPUnit Feature has no concurrency group (its required gate runs with
// always(), per the central action policy), so it never cancels anything.
test('superseded-run cancellation never cancels a queue group', () => {
  for (const name of ['phpunit-feature.yml', 'native-source.yml', 'server-parity.yml', 'public-boundary.yml']) {
    for (const line of workflow(name).match(/^ *cancel-in-progress:.*$/gm) ?? []) {
      assert.match(line, /^ {2}cancel-in-progress: \$\{\{ github\.event_name == 'pull_request' \}\}$/, name);
    }
  }
  assert.match(workflow('server-parity.yml'), /^ {2}cancel-in-progress: \$\{\{ github\.event_name == 'pull_request' \}\}$/m);
});
