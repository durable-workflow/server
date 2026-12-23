# Contributing

Thank you for helping. For a larger change, please open an issue first, so that we
can agree on the way before you spend time on it.

## Build and run

You need [Rust](https://rustup.rs/) and a C compiler. The right Rust version
installs itself. The first build takes several minutes.

```bash
DW_RUST_EXPERIMENTAL=1 DW_AUTH_TOKEN=dev-token \
  DB_CONNECTION=sqlite DB_DATABASE=/tmp/durable-workflow.sqlite \
  cargo run --locked
```

`DW_RUST_EXPERIMENTAL=1` is only for builds from source; releases don't need it. The
Server then answers at <http://127.0.0.1:8080/api/health>. A build from source has
no web page. To work on that, see [`ui/README.md`](ui/README.md).

## Test

Run the tests near your change, for example everything with "signal" in its name:

```bash
cargo test --locked --test execution signal
```

That uses SQLite. CI runs the rest, also on MySQL, MariaDB and PostgreSQL.

Every fix needs a test that fails without it. Most of them belong in
[`tests/execution/`](tests/execution/).

If a change touches the API, change its description in
[`resources/platform-protocol-specs/`](resources/platform-protocol-specs/) too.
If it touches the text of a page in [`docs/`](docs/), say what is true now, and
leave the history to the release notes.

Many modules in `src/runtime` depend on each other in circles, which makes them
hard to change. CI refuses a change that adds to that. To see what yours does,
commit it and run `python3 scripts/ci/module_dependencies.py origin/main`.

## Where things are

| Folder | What's in it |
| --- | --- |
| `src/runtime/` | The Server: API, tasks, timers, history |
| `migrations/` | The schema of each database. Released files never change |
| `ui/` | Waterline, the web page |
| `tests/` | Tests of the Server as a whole, and recorded examples |
| `resources/` | The descriptions of the API and the protocol |
| `k8s/` | The Helm chart |
| `docs/` | Documentation of the details, [with an index](docs/README.md) |

## Changes to how values are encoded

A value that one version wrote must be readable forever, in every language. A fix
in that area needs two more things:

1. A small recorded example in `tests/Fixtures/CodecRegression/`. Examples are only
   added, never changed.
2. A proof in `tests/Fixtures/NativeCodecRegressionProofs/` that names the example
   and the changed code. CI checks that the example fails without the fix.
   [Format of the proof](https://github.com/durable-workflow/.github/blob/main/regression-corpus/native-server-codec-counterfactual-schema.json)

Check them with:

```bash
python scripts/ci/validate-regression-corpus.py --base-ref origin/main
```

Limits, storage and transport of large values don't need a recorded example.
