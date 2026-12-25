#!/usr/bin/env bash
# Print the failures in this job's Rust test output, so a failed test step is
# diagnosable from its own log. Reads fixture-evidence; changes nothing.
set -uo pipefail
for output in fixture-evidence/*tests*.txt; do
  [[ -f $output ]] && grep -q '^test result: FAILED' "$output" || continue
  echo "::group::Rust test failures in ${output#fixture-evidence/}"
  grep -E -A3 'panicked at' "$output" | cut -c1-600 | head -n 120
  # The explorer's findings, each with its steps and the command that repeats it.
  sed -n '/invariant(s) broken:$/,/^note: run with\|^failures:$/p' "$output" | cut -c1-600 | head -n 120
  # The closing summary names every failed test.
  sed -n '/^failures:$/,$p' "$output" | grep -E '^failures:$|^    [A-Za-z0-9_:]+$|^test result:' | tail -n 60
  echo "::endgroup::"
done
exit 0
