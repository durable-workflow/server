# Contributing

For native Server changes, run focused Cargo tests from the repository root with
`cargo test --locked` and a test filter for the behavior you changed. Use
`rust-toolchain.toml` in that directory to select the toolchain. Run portable repository contracts with
`bash scripts/ci/portable-reference-contracts.sh`. It runs the schema, protocol,
compatibility and release checks in the official PHP CLI image, pinned by
digest, with PHPUnit and symfony/yaml pinned by checksum.

Many modules in `src/runtime` depend on each other in circles, which makes them
hard to change. CI therefore refuses a change that adds to these dependencies. To
see what yours does, commit it and run
`python3 scripts/ci/module_dependencies.py origin/main`.

The retired Laravel application and its PHP implementation suite are available
from a pinned source revision. Use its own contributing instructions and
workflow definitions when reproducing historical PHP behavior.
[Archived PHP Server source](https://github.com/durable-workflow/server/tree/e52fea43a70b490598732e27fabaf275bc823e24)

Payload-codec fixes also follow the organization
[regression-corpus contract](https://github.com/durable-workflow/.github/tree/main/regression-corpus).
Add the smallest cross-language wire fixture under
`tests/Fixtures/CodecRegression/`.

Fixtures are append-only and preserve protocol version, value and type,
framing, and stable failure policy. Run:

```bash
python scripts/ci/validate-regression-corpus.py --base-ref <target>
```

The Native codec suite executes each compatible fixture selected by
`regression-corpus-policy.json`. It checks encoded bytes, observable workflow
storage and the stable reasons for refused payloads.

A wire-codec defect needs a Native counterfactual manifest under
`tests/Fixtures/NativeCodecRegressionProofs/`. It identifies the exact portable
fixture and each changed, pre-existing Rust boundary. The official adapter
submits the fixture through the public API. Qualification runs the exact
candidate, the target revision, and a candidate with one claimed boundary
reverted at a time. Each run records the fixture's wire digest and the outcome
of its named public HTTP assertion. The assertion must pass on the candidate
and fail on the target revision and each single-boundary reversion.
[Native codec proof schema](https://github.com/durable-workflow/.github/blob/main/regression-corpus/native-server-codec-counterfactual-schema.json)

The historical PHP proof manifests retain their original fixture and source
paths. Their implementations are available from the immutable PHP source
revision recorded in `resources/release/retired-php-source.json`.

For a guarded Native codec change, add a proof under
`tests/Fixtures/NativeCodecRegressionProofs/`. Native qualification records the
fixture's wire digest and the outcome of its public HTTP assertion. The same
assertion must pass on the candidate and fail on the exact target and on each
single-boundary reversion.
[Native codec proof schema](https://github.com/durable-workflow/.github/blob/main/regression-corpus/native-server-codec-counterfactual-schema.json)

Transport and resource fixes are different: HTTP body limits, streaming storage,
reference retention and metadata-only reads need their real HTTP, integrity,
memory and recovery regressions. When no new wire fixture is appropriate, the
validator reports changed payload paths for maintainer review without requiring
artificial corpus growth. The PR must explain unchanged wire semantics and show
the original failure and the corrected behavior at the actual affected surface.
Review that evidence before merging. Existing fixtures remain immutable and run
in the normal suite; wire-format, type-identity, framing or codec acceptance
defects still require portable fixtures and the proof above. A green inventory
check alone is not qualification.
