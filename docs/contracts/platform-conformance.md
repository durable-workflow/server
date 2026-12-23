# Platform Conformance — Server Claim

The standalone `durable-workflow/server` participates in the platform
conformance suite specified in
the public
[Platform Conformance Suite](https://durable-workflow.com/docs/platform-conformance)
and mirrored by `Workflow\V2\Support\PlatformConformanceSuite`. This
document is the per-repo claim: it lists the conformance targets the
server claims, the fixture sources it serves, and the release gate that
blocks publication when conformance is broken.

## Claimed targets

The server claims three targets from the suite's matrix:

- `standalone_server` — implements the `server_api`, `worker_protocol`,
  and `cluster_info_manifests` surface families.
- `worker_protocol_implementation` — implements the worker plane and
  the frozen history-event wire formats.
- `repair_actionability_surface` — emits the failure / repair /
  actionability shapes consumed by operators and AI clients.

## Fixture sources served by this repo

The server publishes or serves source material for these conformance
categories and runtime contracts. PHP Server 2.x also published a
`*_contract` manifest in `GET /api/cluster/info` for most of them. Of those,
the native Server publishes only `principal_attribution_contract` and
`nexus_contract`; `resources/platform-protocol-specs/cluster-info-envelope.schema.json`
lists every member it serves. For the other categories, the public scenario
manifests under `static/platform-conformance/` hold the scenario definitions.
A row that names a script no longer in `scripts/conformance/` describes a
runner retired with the PHP stack; see
[Retired PHP-stack host runners](#retired-php-stack-host-runners).

| Category | Source path | Status |
| --- | --- | --- |
| `worker_task_lifecycle` (server side) | `tests/Fixtures/` plus the per-route examples in `docs/contracts/external-task-input.md` and `docs/contracts/external-task-result.md` | stable |
| `activity_runtime_contract` (server side handoff) | the public scenario manifest at `static/platform-conformance/activity-runtime-scenarios.json`, `scripts/conformance/activities-published-artifacts.sh`, the standalone activity routes, worker activity-task poll/complete/fail/heartbeat routes, timeout enforcement routes, and Waterline operator attempt-state evidence | stable |
| `signal_query_runtime_contract` (server side) | the public scenario manifest at `static/platform-conformance/signal-query-runtime-scenarios.json`, `scripts/conformance/native-sdk-published-artifacts.sh --scope signals-queries` (see [Native published SDK runner](#native-published-sdk-runner)), plus the signal/query control-plane routes documented in the protocol catalog | stable |
| `search_attribute_runtime_contract` (server side) | the search-attribute control-plane routes, workflow start metadata, workflow-task upsert command, workflow list query parser, and operator visibility surfaces | stable |
| `schedules_runtime_contract` (server side) | the schedule control-plane routes, scheduler tick entrypoint, schedule history, CLI/SDK/PHP client surfaces, and cross-language dispatch behavior | stable |
| `timer_runtime_contract` (server side handoff) | the public scenario manifest at `static/platform-conformance/timer-runtime-scenarios.json`, and `scripts/conformance/timers-published-artifacts.sh`, which proves normal sleep completion, worker restart while sleeping, server restart while sleeping, replay after timer fire, concurrent timers with distinct deadlines, cancellation while waiting, and operator-visible waiting state from the published server image | stable |
| `child_workflow_runtime_contract` (server side) | the public scenario manifest at `static/platform-conformance/child-workflow-runtime-scenarios.json`, plus the child scheduling, completion, failure, cancellation, replay, fan-out, and namespace behavior recorded by the worker protocol and history surfaces | stable |
| `saga_runtime_contract` (server side) | the public scenario manifest at `static/platform-conformance/saga-runtime-scenarios.json`, and `scripts/conformance/sagas-published-artifacts.sh`, which is the host-runner handoff for published-artifact saga compensation evidence | stable |
| `heartbeat_runtime_contract` (server side handoff) | the public scenario manifest at `static/platform-conformance/heartbeat-runtime-scenarios.json`, which define the host-runner handoff for SDK heartbeat loops, stale-worker transitions, stale routing exclusion, API/CLI/Waterline operator visibility, adversarial heartbeat refusal, and cross-namespace isolation | stable |
| `principal_attribution_contract` (server side) | `GET /api/cluster/info`'s `principal_attribution_contract` manifest, the public scenario manifest at `static/platform-conformance/principal-attribution-scenarios.json`, and `scripts/conformance/principal-attribution-published-artifacts.sh`, which is the host-runner handoff for source-free principal attribution evidence | stable |
| `python_sdk_published_artifact_parity` (host-runner handoff) | `scripts/conformance/python-published-artifacts.sh`, which was the source-free host-runner handoff for the official CLI install/start/result path, cold first-user setup, Python worker restart evidence, protocol traces, no-PHP audit, and the complete Python capability table accepted by `durable_workflow.python_conformance` | stable |
| `skew_refusal_matrix_contract` (server side) | the public scenario manifest at `static/platform-conformance/skew-refusal-matrix-scenarios.json`, and `scripts/conformance/skew-published-artifacts.sh`, which is the host-runner handoff for the CLI/Python/PHP worker/Waterline skew matrix, worker registration skew classifications, Waterline render classifications, and request/response evidence requirements | stable |
| `worker_versioning_runtime_contract` (server side) | the public scenario manifest at `static/platform-conformance/worker-versioning-runtime-scenarios.json`, `scripts/conformance/worker-versioning-published-artifacts.sh`, worker registration/build-id rollout APIs, workflow start pinning, compatible polling, history/visibility pin surfaces, and CLI/Waterline operator visibility | stable |
| `workflow_lifecycle_contract` (server side handoff) | the public scenario manifest at `static/platform-conformance/workflow-lifecycle-scenarios.json`, which require published-artifact provenance, lifecycle cell outcomes, findings, explicit source policy, and explicit refusal of local product source checkout pass evidence | stable |
| `workflow_update_runtime_contract` (server side handoff) | the public scenario manifest at `static/platform-conformance/workflow-update-runtime-scenarios.json`, and `scripts/conformance/workflow-updates-published-artifacts.sh`, which executes focused published-server workflow update cells, PHP and Python SDK shards, and the official CLI plus Waterline operator diagnostics shard | stable |
| `migration_runtime_contract` (server side) | the public scenario manifest at `static/platform-conformance/migration-runtime-scenarios.json`, the host-runner handoff requirements for full published-artifact v1-to-v2 upgrade evidence, and `scripts/conformance/native-sdk-published-artifacts.sh --scope migration` for the two paths onto native (PHP 2.x takeover and native schema-upgrade) | stable |
| `prerelease_readiness_contract` (server side handoff) | the public scenario manifest at `static/platform-conformance/prerelease-readiness-scenarios.json`, which define the full published-artifact 2.0 readiness matrix for installability, Workflow and Waterline feature completeness, migration, API stability, configuration, documentation, quickstart completion, and cross-component coupling | stable |
| `namespace_runtime_contract` (server side) | the public scenario manifest at `static/platform-conformance/namespace-runtime-scenarios.json`, `scripts/conformance/namespaces-published-artifacts.sh`, plus namespace, workflow, worker, schedule, search-attribute, Nexus, and operator routes documented in the protocol catalog | stable |
| `nexus_runtime_contract` (server side handoff) | `GET /api/cluster/info`'s `nexus_contract.host_runner_contract`, `docs/contracts/nexus.md`, and `scripts/conformance/native-sdk-published-artifacts.sh --scope nexus`, which drives the native service-call surface through the published PHP and Python SDK clients. The PHP-stack `nexus-published-artifacts.sh` handoff was retired in Server #1727 | stable |
| `single_region_failover_contract` (server side handoff) | `docker-compose.failover-rehearsal.yml` and `scripts/conformance/single-region-failover-published-artifacts.sh`, which produce exact-image Native single-region recovery evidence without local product runtime. Native publishes no `single_region_failover_contract` in cluster info; the runner owns the run-status table and verifies the configured lease from a claim | stable |
| `failure_repair_actionability` | `docs/contracts/external-task-result.md` and `docs/contracts/replay-verification.md`. PHP Server 2.x also published the result fixtures under `worker_protocol.external_task_result_contract.fixtures` in `GET /api/cluster/info`; the native Server doesn't | stable |

Several categories the server is graded against also span client,
runtime, observer, and documentation behavior in the `cli`, `sdk-python`,
`workflow`, and `durable-workflow.github.io` repositories. The harness
loads those companion fixtures alongside the server-owned manifests.

### Retired PHP-stack host runners

Server #1727 retired the PHP 2.x Server, and with it the host runners that
started that stack: activities, child workflows, heartbeats, migration,
namespaces, Nexus, principal attribution, the Python SDK parity runner, sagas,
schedules, signals/queries, timers, workflow updates, worker versioning
(PHP stack) and the workflow lifecycle host runner. Their scripts are no longer
in `scripts/conformance/`. The native Server does not publish the matching
`/api/cluster/info` manifests (it reports them as `false` capabilities). The
public scenario manifests under `static/platform-conformance/` remain as the
scenario definitions. Each `host_runner_contract` now names the current native
runner in `runner_repository`, `runner_path` and `runner_command`, lists every
native runner that covers the category in `native_runners`, and keeps the
retired script under `retired_runner`. A `result_files_describe` value of
`retired_runner` means the listed result files are the retired runner's, not
the native runner's. `tests/Unit/Support/platform_conformance_runners_test.py`
fails if a manifest names a Server path that does not exist.

| Manifest | Native runners |
| --- | --- |
| `activity-runtime-scenarios.json` | .github `conformance/polyglot/scripts/sdk-activity-recovery.sh`, `polyglot.sh` |
| `heartbeat-runtime-scenarios.json` | .github `sdk-worker-presence.sh`, `sdk-activity-recovery.sh` |
| `namespace-runtime-scenarios.json` | .github `sdk-namespaces.sh` |
| `principal-attribution-scenarios.json` and the served `principal_attribution_contract` | .github `sdk-namespaces.sh`, `sdk-children.sh` |
| `saga-runtime-scenarios.json` | .github `sdk-saga-effect-recovery.sh` |
| `signal-query-runtime-scenarios.json` | `scripts/conformance/native-sdk-published-artifacts.sh --scope signals-queries` |
| `timer-runtime-scenarios.json` | .github `sdk-timers.sh` |
| `worker-versioning-runtime-scenarios.json` | `scripts/conformance/worker-versioning-rust-host-published-artifacts.sh` |
| `php-sdk-conformance.json` | `scripts/conformance/php-sdk-published-artifacts.sh` against a running native Server |

The .github runners live in `durable-workflow/.github` under
`conformance/polyglot/scripts/`. The paragraphs below describe the retired
handoffs as they were. Native published-artifact evidence comes
from `replay-published-artifacts.sh`, the `worker-versioning-rust-*` Rust and
mixed-cohort runner, `skew-published-artifacts.sh` (which now requires
`DW_SKEW_SERVER_URL` pointing at a running native Server, and proves each
fixture worker's heartbeat and leases with the registration token its
registration returned),
`single-region-failover-published-artifacts.sh`,
`timeout-cleanup/`, `native-sdk-published-artifacts.sh` (below) and the PHP SDK
runners against a native Server.

### Native published SDK runner

`scripts/conformance/native-sdk-published-artifacts.sh --scope SCOPE
--result-dir DIR` replaces the retired signals/queries, Nexus SDK caller and
migration runners on a native Server (Server #1741). It starts the published
native image by digest and drives it only through published clients: the PHP
SDK (Packagist), the Python SDK (PyPI) and the official `dw` CLI. The CLI is
the standalone release binary at an exact version (`DW_CLI_VERSION`),
downloaded from the durable-workflow/cli GitHub release and refused unless its
SHA-256 is the one the release's `SHA256SUMS` lists. Raw HTTP is used only for
catalog and credential setup, history reads and malformed-body requests. The
`Published native SDK coverage` workflow
(`.github/workflows/published-native-sdk.yml`) runs every scope. Each scope
writes `<scope>-result.json` (schema
`durable-workflow.server.native-sdk-published-artifacts.result`), with one
record per check, and exits non-zero on any failed check. The record's
`artifacts` names the exact Server image, SDK versions, CLI release asset and
SHA-256, and the Waterline that served the reads.

Every scope also reads its runs through Waterline as an operator would. The
native image serves Waterline itself (`DW_WATERLINE_ENABLED`; the standalone
`durableworkflow/waterline` image is deprecated), so the runner turns it on for
the release under test. It signs in twice: with an `operator` runtime
credential bound to the scope's namespace, and with the read-only `viewer`
token. It then reads the run list, the run detail, the history and a query
through the cookie-authenticated `{path}/api/*`, as the UI does. The operator
session holds `write_workflows`, `manage_schedules` and
`pause_activity_dispatch`; the viewer session holds none of them and its
signal is refused `403 forbidden` without changing history.

- `signals-queries`: PHP and Python SDK workers, each driven by both SDK
  clients. It covers ordered delivery from three clients (both SDKs and
  `dw workflow:signal`), queries from both SDKs and `dw workflow:query`,
  signals accepted while no worker runs, and a cold replacement worker that
  replays history and answers the query. Undeclared signals, mistyped signal
  arguments, undeclared queries and an unparseable body are all refused and
  leave no history; `dw workflow:signal` reports the Server's status and
  reason for an undeclared and a late signal with a non-zero exit. It then
  completes the original run, refuses a signal to the completed run, and
  checks that queries on the completed run return the final state.
  `dw workflow:describe` and `dw workflow:history` read the open and the
  completed run, and the history matches the Server's. Waterline's run list
  and run detail show each run's status and history event count, its signal
  rows in order, its declared signals and queries, and a viewer's query
  result. The Rust worker and client directions, and queries after SIGKILL in
  all nine PHP/Python/Rust directions, are covered by durable-workflow/.github
  `conformance/polyglot/scripts/sdk-updates.sh` on a native Server.
- `nexus`: the PHP and Python SDK service-call clients against the native
  catalog. It covers catalog reads, admission, idempotent replay of one call
  from the other SDK, describe, durable cancellation, and a call that fails
  `timed_out` past its operation deadline. `dw service-call:describe` and
  Waterline's service-call rows (operator and viewer) show the admitted,
  cancelled and timed-out calls as the SDK clients do, and Waterline's call
  list has all three. A workflow-bound handler starts its bound run. On an
  image that lists `start_service_operation` in its worker protocol (Server
  #1746), the scope checks `capabilities.nexus` and `nexus_contract`, then
  runs authored caller workflows for PHP→PHP, PHP→Python, Python→PHP and
  Python→Python against an `activity_execution` service in another
  namespace. Each caller's worker is SIGKILLed once its call is admitted, the
  service runs the call, and a fresh worker replays the caller and completes
  it with the service's result: one `ServiceCallStarted`, one
  `ServiceCallCompleted`, one caller-history row and exactly one service
  invocation. An earlier image is checked for its explicit refusal: the PHP
  SDK refuses locally (`service_operations_unavailable`), Python SDK 2.46.0
  and later fail the run with `ServiceOperationsUnavailable`, and earlier
  Python SDKs send the command. Rust-involving Nexus directions are covered
  by the Rust SDK's `tests/nexus/run.sh`.
- `migration`: in-flight runs written through both SDKs before an upgrade.
  Each run has a signal applied, a signal accepted while no worker ran, and a
  completed run beside it. The scope takes two paths. The first is
  `upgrade-takeover` of a published PHP 2.11.8 SQLite database, run through
  prepare, inspect, queue-inspect, fingerprint, a byte-copy backup with a
  matching fingerprint, and takeover. The second is `schema-upgrade` of the
  PostgreSQL database of each published native release in
  `DW_SCHEMA_SOURCE_IMAGE` (3.0.5 and 3.1.0), after the current release has
  refused it. Both paths run the image of 3.75.1 first and then the
  `schema-upgrade` of the current release, as
  [Upgrading the Server](../upgrading.md) shows. After each upgrade,
  workflow polls must claim the carried runs within 30 s (Server #1749).
  `dw workflow:describe` reads each migrated run, and `dw workflow:history`
  reads the completed run's history exactly as the source server recorded it
  and each carried run's recorded history as its prefix. The current SDK
  workers then replay the original runs, apply the pre-upgrade signal, accept
  more signals and complete each run once; the extra signal and `finish` are
  sent back to back (Server #1750). The completed run's result reads back
  unchanged, and a new run completes. Waterline on the upgraded server lists
  and shows every migrated run and the new run. After takeover, PHP 2.11.8
  refuses the converted database. The v1-to-v2 Workflow package migration
  cells in `migration-runtime-scenarios.json` belong to the embedded package
  and are not part of this runner.

Until Server #1727, the server repo shipped a source-free activity runner at
`scripts/conformance/activities-published-artifacts.sh`. Host conformance
runners could discover that handoff from PHP Server 2.x's `GET /api/cluster/info` under
`activity_runtime_contract.host_runner_contract` and invoke it against the
current published server image, CLI release, Python SDK, PHP workflow runtime,
and Waterline package versions. A passing result must report every activity
scenario as `pass`: workflow-embedded and standalone execution, durable result
recording across worker restart, retry attempt and backoff behavior,
start-to-close or schedule-to-close timeout behavior, typed failure
propagation, heartbeat and cancellation observation, idempotent completion,
PHP/Python parity where both published runtimes support the surface, and
operator-visible activity attempt state. If the host reaches the handoff but
has not executed a required cell, the result records `not_covered` with a
`coverage-gap` classification and a focused conformance-harness finding. Product
failures, stale artifact tuples, runner gaps, and pipeline churn use their own
classifications instead of being collapsed into a generic non-pass row.

Until Server #1727, the server repo also shipped a source-free signals/queries runner at
`scripts/conformance/signals-queries-published-artifacts.sh`. Host
conformance runners could discover that handoff from PHP Server 2.x's `GET /api/cluster/info`
under `signal_query_runtime_contract.host_runner_contract` and invoke it
against the current published server image, CLI release, Python SDK, PHP
workflow runtime, and Waterline package versions. The runner records the
published-artifact install cell only when install evidence contains passing
source-free proof entries for the server image, official CLI release, and PyPI
Python SDK, explicitly reports no local product source checkouts, and records
the exact version tuple and expected source label for every artifact in the
tuple. It records the Python worker CLI/SDK baseline when the baseline probe
starts a real worker from the published Python SDK, matches that SDK version to
the run tuple, and carries the exact advertised fields for Python worker query
routing, CLI signal/query, SDK signal/query, and repeat query consistency.
Without that evidence, `published_artifact_install_only` and
`python_worker_cli_and_sdk_baseline` remain non-passing `not_covered` scenario
results with focused findings. The runner's baseline probe may independently
record ordered delivery, dedup contract observation, and unknown signal/query
error evidence when those behaviors are exercised. Remaining unexecuted parity
cells also remain non-passing with focused findings for the PHP worker mirror,
cross-language client matrix, replay timing, completed-run handling,
malformed-payload errors, and Waterline observer comparison. Product behavior
failures route to the owning surface through the manifest's `finding_policy`;
coverage gaps route to the conformance harness instead of being counted as
product passes.

Until Server #1727, the server repo shipped a source-free timer handoff at
`scripts/conformance/timers-published-artifacts.sh`. Host conformance runners
could discover that handoff from PHP Server 2.x's `GET /api/cluster/info` under
`timer_runtime_contract.host_runner_contract` and invoke it from the pinned
published server image with the current CLI, Python SDK, PHP workflow runtime,
and Waterline artifact versions. When the handoff runs from the published
server image root, it executes the focused normal sleep completion, worker
restart while sleeping, server restart while sleeping, replay after timer fire,
concurrent timers with distinct deadlines, cancellation while waiting, and
operator-visible waiting-state shards. The normal
sleep shard records `sleep_requested_at`, `wake_up_at`, `completed_at`, the
workflow result, and an early-resume observation. The worker restart shard
records the restart window, completion after `wake_up_at`, exactly one timer
fire, and no duplicate resume after the worker restarts while the workflow is
sleeping. The server restart shard records the server restart window, recovered
waiting timer state, completion after `wake_up_at`, exactly one timer fire, and
no duplicate resume. The replay-after-fire shard starts a fresh worker after
the recorded `TimerFired` event, replays the history, and records
`replayed_event_types` containing `TimerFired` plus
`duplicate_timer_commands=0` so a replay cannot count as passing if it skips the
timer-fire history or schedules a second timer. The concurrent timers shard
records timer IDs, distinct `wake_up_times`, `observed_resume_order`,
`fired_at_times`, and `fire_counts` to prove deadline order with no early or
duplicate fires. The cancellation shard records `cancellation_requested_at`
before `wake_up_at`, `fired_after_cancel=false`, the terminal workflow status,
and the cancelled timer/task states after the original timer task is invoked
post-cancel. The operator-visible shard records `status=waiting`,
`surface=public_api`, the public workflow response fields, and the timer
deadline observed before wake-up. The record names the exact public artifact
sources and states that a local product source checkout is not pass evidence.

Until Server #1727, the server image also shipped a source-free host workflow lifecycle runner at
`scripts/conformance/workflow-lifecycle-host-published-artifacts.sh`. Host
conformance runners could discover that runner from PHP Server 2.x's `GET /api/cluster/info`
under `workflow_lifecycle_contract.host_runner_contract`, extract it from the
exact image under test, and invoke it on a Docker-capable host
against the current published server image, CLI release, PHP SDK, Python SDK,
Rust SDK, embedded Workflow engine, and Waterline artifact versions. The runner
accepts host runtime evidence through `DW_WORKFLOW_LIFECYCLE_EVIDENCE`,
`DW_WORKFLOW_LIFECYCLE_EVIDENCE_PATH`, or
`<result-dir>/workflow-lifecycle-evidence.json`. The runner can also merge
generated `<result-dir>/php-sdk-lifecycle-evidence.json`,
`<result-dir>/python-sdk-lifecycle-evidence.json`, and mandatory
`<result-dir>/rust-sdk-lifecycle-evidence.json` sidecars for SDK lifecycle
surfaces. The PHP sidecar runs the exact Packagist SDK in separate client and
worker processes inside the published server image, with explicit
`DW_WORKFLOW_LIFECYCLE_PHP_BIN` / `DW_WORKFLOW_LIFECYCLE_COMPOSER_BIN` binary
paths available for equivalent local execution.
The Python sidecar can be produced from a temporary venv that installs the
pinned PyPI `durable-workflow` artifact, or with an explicit
`DW_WORKFLOW_LIFECYCLE_PYTHON_BIN` binary whose environment already contains
that published package. The Rust sidecar resolves an exact `durable-workflow`
requirement from crates.io into `Cargo.lock`, records the registry checksum for it and the
official `apache-avro` dependency, and executes against the matching published
server HTTP and scheduler processes on an isolated network. It requires Rust
SDK 0.1.15 or a later lifecycle successor so deterministic continue-as-new,
side effects, version markers, and server-enforced run deadlines are all
exercised through the published SDK. The Rust compiler
and probe run outside the server container; runner scripts are copied from the
exact published image, so neither Cargo nor Docker is required in that image.
Its required cells cover instance and selected-run lifecycle
commands, historical-run rejection, typed terminal outcomes, cancellation
heartbeats, late activity completion refusal, and worker restart during
cancellation. The continue-as-new cell runs the predecessor and successor in
different worker processes, retries the predecessor's exact committed
completion, and retains both public histories. Passing evidence requires one
successor, one predecessor side-effect event, one predecessor version-marker
event, a callback count of one, bidirectional run-history links, current and
selected-run visibility, and final result routing. A successor side effect or
version marker intentionally emitted by successor code is counted only in the
new run. A missing, mismatched, incomplete, or unsuccessful Rust shard is
always non-passing. The runner then records artifact versions, public
artifact sources, source policy, local source checkout usage, and per-cell
outcomes. A cell can pass only when host runtime evidence marks
`published_artifact_cell_executed=true`; a status string alone is not execution
evidence. Required cells cover continue-as-new run-chain
visibility, logical workflow identity, history continuity, duplicate side-effect
prevention, public cancellation, public termination, workflow id reuse /
duplicate start policy, workflow timeout terminal state, workflow-level
retry/backoff or typed refusal, PHP SDK coverage, Python SDK coverage, Rust SDK
coverage, and CLI/API/history/Waterline diagnostics. Missing cells remain `not_covered` with
focused coverage findings; unsupported cells remain non-passing and must carry
documented typed refusal evidence. A pass is recorded only when every required
published-artifact cell passes and no local product source checkout is used as
pass evidence.

Until Server #1727, the server repo also shipped the workflow updates handoff at
`scripts/conformance/workflow-updates-published-artifacts.sh`. Host conformance
runners could discover the contract from PHP Server 2.x's `GET /api/cluster/info` under
`workflow_update_runtime_contract`. The current handoff includes a focused
published-server probe that registers an external worker command contract,
starts update-capable workflows through the public control-plane API, drives
accepted, waiting, completed, failed, duplicate/idempotent, unknown update,
invalid input, payload-envelope, terminal-workflow, and authenticated-principal
attribution cells, then records API and history evidence with
`runner_blocked=false`. The handoff also installs the exact Packagist
`durable-workflow/sdk` package in a disposable Composer project and runs its
PHP client and worker in separate processes before importing the update shard
evidence. It also installs the pinned PyPI
`durable-workflow` package in a disposable virtual environment and imports its
Python client/worker update shard evidence. The result remains non-passing
until the full matrix is covered: official CLI JSON and Waterline selected-run
update/history views are recorded as typed coverage gaps with focused
acceptance criteria. Local product source
checkouts, branch source, and local vendor trees cannot count as passing
workflow-update evidence.

Until Server #1727, the server repo also shipped a source-free saga runner at
`scripts/conformance/sagas-published-artifacts.sh`. Host conformance
runners could discover that handoff from PHP Server 2.x's `GET /api/cluster/info` under
`saga_runtime_contract.host_runner_contract` and invoke it to exercise
`saga_runtime_contract` against the current published server image, CLI
release artifact, Python SDK, PHP workflow runtime, and Waterline package
install. Saga evidence records the PHP package under the runtime key
`workflow-php` and the platform release key `workflow` so both the runtime
contract and release coverage compare the same published artifact. The
runner also creates a disposable Laravel host app from published packages,
boots Waterline against the shared saga run database, and captures Waterline
selected-run/list evidence while the saga is paused mid-compensation. The script emits
`durable-workflow.v2.saga-runtime-conformance.result` evidence with every
required saga scenario reported as `pass`, `fail`, `unsupported`,
`not_covered`, or `runner_blocked`; a partial or runner-blocked run is
therefore non-passing instead of being recorded as green.

Host conformance runners discovered the heartbeat runtime handoff from PHP
Server 2.x's `GET /api/cluster/info` under
`heartbeat_runtime_contract.host_runner_contract.runner_id=heartbeats` and
exercised it against the current published server image, CLI release, PHP
SDK, Python SDK, Rust worker artifact, and Waterline package
versions. A passing result must record PHP, Python, and Rust SDK heartbeat
loops; heartbeat-shape uniformity; cadence drift; stale transition timing;
stale-worker exclusion from task and query routing; worker list/detail API
output; CLI worker list/describe output; Waterline Worker Status visibility;
malformed and unregistered heartbeat refusal; cross-namespace isolation; and
focused product finding routing. If a host reaches the handoff but omits a
required cell, the result is `not_covered` with a conformance-runner finding and
`runnerBlocked=false` instead of a smoke-only pass.

Until Server #1727, the server repo also shipped a source-free principal-attribution runner at
`scripts/conformance/principal-attribution-published-artifacts.sh`. Host
conformance runners could discover that handoff from PHP Server 2.x's `GET /api/cluster/info`
under `principal_attribution_contract.host_runner_contract` and invoke it
against the current published server image plus public CLI, Python SDK, PHP
SDK, Workflow engine, and Waterline packages. Principal-attribution evidence
must record
the server-derived actor for workflow start, signal, query, cancellation,
completion, failure, anonymous, and server-originated history surfaces, plus
adversarial payload/header spoofing attempts. The SDK parity cells must execute
authenticated operations through the published Python client and the published
`DurableWorkflow\Client`, then compare their history API
principal samples with equivalent raw HTTP operations. Any missing public
surface is non-passing unless it links a focused root-cause finding.

Until Server #1727, the server repo also shipped a source-free namespace runner at
`scripts/conformance/namespaces-published-artifacts.sh`. Host conformance
runners could discover that handoff from PHP Server 2.x's `GET /api/cluster/info` under
`namespace_runtime_contract.host_runner_contract` and invoke it against the
current published server image, CLI release, Python SDK, PHP SDK, embedded
Workflow engine, and Waterline package versions. The runner exercises namespace creation,
workflow read/mutation isolation, same-queue worker matching, search-attribute
schema and value isolation, schedule isolation, namespace deletion cleanup and
recreate, explicit Nexus crossing, CLI default-scope behavior, SDK namespace
selection, and adversarial namespace-name refusal. The exact Packagist PHP SDK
namespace shard is required for a passing result and is run automatically in a
separate process from the exact published server image unless
`DW_NAMESPACES_SDK_PHP_RESULT` points at a pre-generated
`php-sdk-published-artifacts` report for the same artifact tuple; the aggregated
evidence records the shard report as executed before the PHP worker task-queue
cell can pass. A published Waterline shard is run
automatically from a disposable Laravel app unless
`DW_NAMESPACES_WATERLINE_RESULT` points at a pre-generated
`waterline:namespace-conformance` report for the same artifact tuple. When a
required or expected shard is absent or cannot be executed, the result remains
non-passing and carries a focused surface finding instead of silently treating
the cell as covered.

Until Server #1727, the server repo also shipped a source-free Nexus runner at
`scripts/conformance/nexus-published-artifacts.sh`. Host conformance
runners could discover that handoff from PHP Server 2.x's `GET /api/cluster/info` under
`nexus_contract.host_runner_contract` and invoke it against the current
published server image, GitHub CLI release asset, Packagist PHP SDK, PyPI
Python SDK, Packagist Workflow service runtime, and Packagist Waterline package
versions.
The runner composes host evidence for
cross-namespace calls from `tenant-a` and `tenant-b` into `shared`,
activity-style retry, typed failure propagation, replay without duplicate
issuance after caller-worker restart, cancellation propagation,
PHP-to-Python and Python-to-PHP service calls, permission-denied
non-disclosure, malformed payload refusal, non-existent endpoint refusal,
and caller-history attempt visibility. If the host reaches the handoff but
has not covered a required cell, the result records that cell as
`not_covered` with a focused conformance-runner finding and
`runnerBlocked=false` instead of emitting another runner-blocked ledger row.
The two shared-service tenant cells require the concrete invocation
request, invocation response, durable service-call record, and
caller-history record for each caller namespace before they can count as
covered.
The handoff cannot emit `pass` unless every required artifact version is
concrete and pinned and the evidence shows no local product source checkout
usage through the published channel for each artifact. It also requires
per-artifact host resolution evidence showing that each exact source under
test was downloadable from the public release channel before the scenario can
count as passing published-artifact evidence.

Until Server #1727, the server repo also shipped a source-free Python SDK parity runner at
`scripts/conformance/python-published-artifacts.sh`. Host conformance
runners could discover that handoff from PHP Server 2.x's `GET /api/cluster/info` under
`python_sdk_parity_contract.host_runner_contract` and invoke it against the
current published server image, official CLI installer, PyPI
`durable-workflow` package, and matching workflow/Waterline artifacts. The
runner writes host evidence, composes it with the installed SDK's
`durable_workflow.python_conformance` contract, and evaluates the resulting
`durable-workflow.v2.python-sdk-parity.result` document. Smoke-only Python
worker evidence remains non-passing because the SDK result gate requires the
official CLI start/result path, cold first-user setup, control and worker
protocol traces, a no-PHP-assumption audit, and the complete capability
table before rollup can count the Python parity result as passing.

PHP Server 2.x also exposed a prerelease readiness handoff under
`GET /api/cluster/info` as `prerelease_readiness_contract`; the native Server
doesn't. That contract mirrored the public prerelease readiness scenario
manifest and required the host runner to report every required cell as `pass`, `fail`, `unsupported`,
`not_covered`, or `runner_blocked` with focused findings for every non-pass
cell. Installability smoke, docs route discovery, or quickstart discovery
alone remain non-passing. A passing result requires separate Workflow and
Waterline GO verdicts, published artifact versions and sources for the full
ecosystem tuple, versioned prerelease docs URLs, stable 1.x as the default
docs line, completed local-server and Laravel quickstart branches, and
recorded migration, API-stability, configuration, documentation, and
cross-component observations.

## Release gate

A release of `durable-workflow/server` must produce a passing harness
result document before tag, with the conformance level at `full` or
`provisional` (provisional categories enumerated in release notes).

| Field | Value |
| --- | --- |
| Required claimed targets | `standalone_server`, `worker_protocol_implementation`, `repair_actionability_surface` |
| Required suite version | The `version` of the published [`platform-conformance-contract.json`](https://durable-workflow.com/platform-conformance-contract.json) the release qualifies against, recorded as the result document's `suite_version`. The native Server does not expose a suite version from `GET /api/cluster/info` |
| CI job | No `platform-conformance` job runs the harness. The server release reviewer checks the native execution tests under `tests/execution/` and the published-artifact workflows (`published-native-sdk.yml`, `published-workflow-lifecycle.yml`, `published-rust-worker-versioning.yml`, `published-go-replay.yml`, `published-compose.yml`, `published-release-recovery.yml`) |
| Block on `nonconforming` | yes |
| Artifact attached to release | harness result document, schema `durable-workflow.v2.platform-conformance.result` |

A `nonconforming` result blocks the release. A failure in a provisional
category emits a warning and does not block.

## Cross-references

- Authority spec: <https://durable-workflow.com/docs/platform-conformance>
- Authority manifest class: `Workflow\V2\Support\PlatformConformanceSuite`
- Surface stability authority: `Workflow\V2\Support\SurfaceStabilityContract`,
  published at <https://durable-workflow.com/docs/compatibility/>
  with its JSON mirror at
  <https://durable-workflow.com/compatibility-contract.json>. The
  conformance suite manifest, with the target matrix, fixture catalog,
  pass / fail rules, harness contract, and release gate set of
  `Workflow\V2\Support\PlatformConformanceSuite`, is published at
  <https://durable-workflow.github.io/platform-conformance-contract.json>.
  The native Server re-exports neither from `GET /api/cluster/info`, so
  harnesses load both published documents or vendored copies, as the
  suite's `harness_contract.load_manifest` (suite 49) says.
- Native publishes worker negotiation under `worker_protocol.negotiation`.
  The default list describes worker request headers for registration, polling
  and ordinary worker operations. `workflow_task_report_maximum_version`
  describes the higher header version accepted on workflow task completion
  and failure reports. Workers negotiate the continuation capability separately
  at registration. A future-version refusal probe must exceed both advertised
  limits.
- Activity runtime contract: PHP Server 2.x published
  `activity_runtime_contract`, schema
  `durable-workflow.v2.activity-runtime.contract`, from `GET /api/cluster/info`;
  the native Server doesn't. It names the required
  published-artifact install policy, workflow-embedded and standalone
  activity modes, PHP/Python runtime matrix, durable result recording across
  worker restart, retry/backoff behavior, timeout behavior, typed failure
  propagation, heartbeat and cancellation observation, idempotent completion,
  PHP/Python parity, and operator-visible activity attempt state. Its
  `host_runner_contract` names
  `scripts/conformance/activities-published-artifacts.sh` as the executable
  handoff and requires every non-pass cell to carry one of the product-gap,
  coverage-gap, runner-gap, stale-artifact, or pipeline-churn classifications.
- Signals/queries runtime contract: PHP Server 2.x published
  `signal_query_runtime_contract`, schema
  `durable-workflow.v2.signal-query-runtime.contract`, from `GET /api/cluster/info`;
  the native Server doesn't. It names the
  required published-artifact install policy with concrete pinned
  artifact versions, PHP/Python runtime matrix, CLI and SDK client
  paths, replay timing scenarios, terminal-run behavior,
  missing-workflow and malformed-payload error diagnostics, Waterline
  comparison against server, CLI, and SDK observations, the public runtime
  scenario-manifest pointer, run-record fields, the coverage gate that
  keeps a smoke-only subset non-passing, and a result-gate evaluator that
  rejects incomplete, placeholder, or finding-free non-pass scenario
  records. A run record that reports
  placeholder or unresolved artifact versions such as `latest`,
  `current`, `head`, `unresolved`, `placeholder`, `<latest>`,
  `${VERSION}`, or `{{ version }}` is non-passing even when those tokens
  are embedded in image, Composer, or PyPI install strings and every
  scenario result is green.
- Search-attributes runtime contract: PHP Server 2.x published
  `search_attribute_runtime_contract`, schema
  `durable-workflow.v2.search-attribute-runtime.contract`, from `GET /api/cluster/info`;
  the native Server doesn't. It names the
  required published-artifact install policy, PHP/Python worker matrix,
  CLI query and error surface, Waterline operator visibility, cross-language
  codec round trips with encoded-payload or wire-value context,
  equality/range/bool and OR/NOT grammar, keyword-list membership,
  type-safety probes, undefined-key refusal, indexing latency distribution,
  load profile,
  namespace isolation, query-injection hardening, run-record fields, the
  coverage gate that keeps smoke-only search-attribute evidence non-passing,
  and source-free host-runner shards for Waterline and PHP. The PHP cell runs
  `php-sdk-published-artifacts.sh --scope search-attributes` from the exact
  server image, installs the exact Packagist `durable-workflow/sdk` release,
  and starts separate SDK client and worker processes. It does not load the
  embedded `durable-workflow/workflow` package as a standalone client or
  worker. Its bounded shard records typed start/upsert values, query and
  namespace visibility, the PHP reader result for a Python-written fixture,
  and a PHP writer handoff for the published Python SDK observer. The aggregate
  remains non-passing until both codec directions and the CLI readers are
  verified. The result-gate evaluator rejects incomplete, placeholder, or
  finding-free non-pass scenario records.
- Schedules runtime contract: PHP Server 2.x published
  `schedules_runtime_contract`, schema
  `durable-workflow.v2.schedules-runtime.contract`, from `GET /api/cluster/info`;
  the native Server doesn't. It names the required
  published-artifact install policy, cron and fixed-rate cadence evidence,
  list/describe/pause/resume/delete controls, the documented missed-fire
  policy, restart survival, CLI/Python/PHP client surfaces, cross-language
  schedule-to-workflow cells, invalid cron refusal, and non-existent workflow
  type behavior. The result gate keeps schedule CRUD smoke non-passing until
  every required scenario has concrete evidence or a linked root-cause finding.
  The published host-runner contract splits the run into cadence, controls,
  missed-fire/restart, public-client, cross-language, and adversarial shards;
  any shard the trusted runner has not executed is recorded as `not_covered`
  with a conformance-harness finding instead of being treated as passing
  schedule evidence. The source-free runner at
  `scripts/conformance/schedules-published-artifacts.sh` writes
  `schedules-runtime-result.json` and `schedules-runtime-record.json` with one
  result per required scenario, so Python-smoke evidence can pass only the
  Python SDK and invalid-cron cells while cadence, restart, CLI, PHP, and
  cross-language gaps remain linked to focused findings.
- Child-workflow runtime contract: PHP Server 2.x published
  `child_workflow_runtime_contract`, schema
  `durable-workflow.v2.child-workflow-runtime.contract`, from `GET /api/cluster/info`;
  the native Server doesn't. It names the
  required published-artifact install policy, PHP/Python parent-child
  matrix, typed child failure propagation, parent and direct child
  cancellation evidence, replay across parent-worker restart, N=5
  fan-out concurrency evidence, namespace behavior, published artifact
  versions including the crates.io Rust SDK and Waterline, run timestamps and outcome, the coverage
  gate that keeps a Python-only smoke subset non-passing, and a
  source-free runner at
  `scripts/conformance/child-workflows-published-artifacts.sh` that emits
  one result per required scenario. The runner installs or resolves every
  exact artifact itself, executes PHP tasks through the published Workflow
  fiber runtime and Python tasks through the pinned PyPI replay engine, and
  rejects caller-authored install or scenario JSON. The result-gate evaluator
  rejects incomplete, placeholder, provenance-free, or finding-free non-pass scenario records. A
  child-workflow result whose scenario matrix is green but whose declared
  outcome is non-passing
  remains non-passing; every declared outcome alias (`outcome`, `status`,
  `verdict`) and the evaluated gate status must agree before rollup can
  count the evidence as passing.
- Saga runtime contract: PHP Server 2.x published
  `saga_runtime_contract`, schema
  `durable-workflow.v2.saga-runtime.contract`, from `GET /api/cluster/info`;
  the native Server doesn't. It names the required
  published-artifact install policy, the source-free host runner script,
  PHP/Python workflow and activity matrices, reverse compensation order,
  early-failure, retry idempotence, compensation failure visibility,
  worker-restart replay, cross-language compensation, typed compensation
  error, and operator visibility evidence. A result with
  `runner_blocked=true`, an incomplete release asset handoff, a smoke-only
  subset, missing Waterline selected-run/list visibility evidence, or any non-pass scenario
  without a root-cause finding is non-passing and cannot be counted as
  saga product evidence.
- Skew-refusal matrix contract: PHP Server 2.x published
  `skew_refusal_matrix_contract`, schema
  `durable-workflow.v2.skew-refusal-matrix.contract`, from `GET /api/cluster/info`;
  the native Server doesn't. It names the
  published-artifact install policy, required CLI, Python SDK, PHP worker,
  and Waterline surfaces, compatible/backward-skew/forward-skew/outside-window
  pairing classes, workflow, worker, schedule, cluster-info, and Waterline
  operation groups, and the wire evidence required for every skewed operation.
  Worker skew is classified as `register_refused`, `register_and_serve`, or
  `register_and_drop`; `register_and_drop` is blocking. Waterline skew is
  classified as `banner`, `render_refused`, or `stale_render`; `stale_render`
  is blocking. Its result gate rejects cluster-info smoke as passing evidence
  and requires current published artifact versions, every required surface,
  every pairing class, every operation group, request/response evidence, and
  focused linked findings for any non-pass cell before rollup can count the
  result. Its `host_runner_contract` names
  `scripts/conformance/skew-published-artifacts.sh` as the executable handoff
  and lists the CLI, Python SDK, PHP worker, Waterline, future-version
  boundary, and request/response evidence shards a runner must execute against
  published artifacts; uncovered cells must be recorded as `not_covered` with
  `conformance_runner_coverage_gap` findings owned by the conformance harness,
  while `register_and_drop` and `stale_render` route as blocking product gaps.
- Worker-versioning runtime contract: PHP Server 2.x published
  `worker_versioning_runtime_contract`, schema
  `durable-workflow.v2.worker-versioning-runtime.contract`, from `GET /api/cluster/info`;
  the native Server doesn't. It names the
  required published-artifact install policy, PHP/Python worker matrix,
  CLI/Python/PHP/Waterline operator surfaces, pin-on-start evidence,
  compatible replay after cache eviction or restart, new-start promotion,
  explicit no-compatible-worker behavior, cross-language PHP/Python
  pinning, adversarial no-version-bump capture, history API pin evidence,
  and a result-gate evaluator that rejects smoke-only rollout evidence or
  uncovered required scenarios as non-passing unless linked findings name
  the owning public surface. Its `host_runner_contract` names
  `scripts/conformance/worker-versioning-published-artifacts.sh` as the
  executable handoff and requires the runner to record v1 and v2 workflow-task
  delivery counts for the same v1-pinned run, including the cache-eviction or
  worker-restart replay cell, the no-compatible-worker diagnostic cell after
  stopping the compatible cohort, both PHP/Python cross-language pinning
  directions, and the adversarial no-version-bump cell; any incompatible
  delivery count above zero is blocking product evidence. When no external
  published-worker evidence shard is supplied, the handoff attempts to install
  the published PyPI Python SDK and Packagist PHP SDK and generate
  Python replay/cache/adversarial plus PHP/Python cross-language shards itself.
- Migration runtime contract: PHP Server 2.x published
  `migration_runtime_contract`, schema
  `durable-workflow.v2.migration-runtime.contract`, contract version 2, from `GET /api/cluster/info`;
  the native Server doesn't. It
  requires each run to inventory the selected v1 artifact's
  `source_capabilities` before continuity is evaluated. Completed histories,
  in-flight workflows, retrying activities, and durable queue state are
  required preservation cells for every supported v1 source. Schedule and
  worker-registration continuity is required only when the source inventory
  reports those capabilities as supported. For the embedded Laravel v1
  profile, the corresponding preservation scenarios are `not_applicable`
  with the stable reasons
  `v1_embedded_runtime_no_durable_schedule_surface` and
  `v1_embedded_runtime_no_worker_registration_projection`; each record must
  identify the absent source capability and state that no durable-state
  mutation was attempted. A source-absent control-plane cell is therefore not
  a continuity failure, while missing or changed v1 durable queue state
  remains blocking product-loss evidence.

  It also names the published-artifact install policy for the latest supported
  v1 source release set and current v2 target release set, the public guide steps,
  completed-history replay, in-flight progress, mid-activity retry and queue
  state, capability-aware schedule cadence and worker registration projection,
  CLI and Waterline visibility, new v2 starts, rollback behavior, and
  version-skew refusal. After upgrade, the v2 CLI and operator APIs must return
  typed responses while inspecting migrated v1-origin workflow state. The
  target runtime must also pass `new_v2_schedule_after_upgrade` and
  `new_v2_worker_registration_after_upgrade`; an absent v1 source capability
  never waives these v2-only scenarios.

  Rollback evidence must classify the documented post-migration behavior as
  supported, refused, or irreversible and include the exact public
  operator-visible signal. A version-skew cell runs only when both artifacts
  expose its required endpoint. Applicable cells must include old/new CLI and
  worker request/response captures, operator diagnostics, and
  no-partial-state-mutation observations for refusals. An impossible embedded
  v1 combination is recorded as a capability-backed `not_applicable` preflight
  refusal, with stable reasons and `durable_state_mutation_attempted=false`,
  instead of attempting a request against a nonexistent endpoint.

  Its result gate records the storage-connection smoke as useful context
  but keeps that smoke-only result non-passing until every required upgrade
  scenario passes or has a valid capability-backed `not_applicable` record,
  and until every required install channel records its published artifact
  source. Missing or placeholder v1/v2 install prerequisites are recorded as
  scenario `fail` results with
  `missing_or_invalid_published_migration_artifact` findings routed to the
  owning artifact surface instead of being collapsed into a generic
  uncovered-cell result. Its
  `host_runner_contract` names
  `scripts/conformance/migration-published-artifacts.sh` as the executable
  handoff; the runner writes `migration-conformance-result.json` and
  `migration-conformance-record.json`, accepts host-supplied full-migration
  evidence through `DW_MIGRATION_EVIDENCE_JSON` or sorted shards under
  `DW_MIGRATION_EVIDENCE_DIR`. That evidence may be a full result document,
  a runbook-shaped host record with sections such as pinned versions,
  guide execution, before/after state snapshots, rollback, and skew, or
  individual scenario shards. When storage-connection smoke is the only
  product evidence, the handoff audits the live public migration guide,
  records the guide revision and extracted migration-plan observations, and
  keeps unexecuted required cells as `not_covered` with
  `conformance_runner_coverage_gap` findings instead of treating
  storage-connection smoke as passing evidence.
- Namespace runtime contract: the public suite's
  `namespace_runtime_contract` category is the load-bearing namespace
  parity gate. It requires published-artifact evidence for namespace
  lifecycle cleanup and recreate, cross-namespace workflow visibility
  and mutation isolation, PHP worker task-queue isolation, CLI and SDK
  namespace selection, schedule isolation, Waterline/operator scoped
  visibility, explicit Nexus crossing, reserved-name refusal, and
  search-attribute schema and value query isolation. A namespace smoke
  that omits those cells is nonconforming.
- Nexus contract: `GET /api/cluster/info` serves `nexus_contract`,
  schema `durable-workflow.v2.nexus.contract`, version 2. It names the durable
  endpoint/service/operation addressing model, namespace ACL enforcement,
  retry and crash-recovery semantics, caller-history route, required Nexus
  scenarios, and the `host_runner_contract` that points at
  `scripts/conformance/native-sdk-published-artifacts.sh --scope nexus`. The handoff requires
  published artifacts only and records uncovered cells as focused coverage
  findings with `runnerBlocked=false` once the host reaches the handoff; a
  pass also requires concrete pinned artifact versions, complete published
  artifact sources, explicit source-free evidence, and no local product
  source checkout usage.
- Public docs page: <https://durable-workflow.com/docs/compatibility>
- Migration runtime scenarios:
  <https://durable-workflow.github.io/platform-conformance/migration-runtime-scenarios.json>
- Normative protocol spec catalog:
  <https://durable-workflow.com/docs/platform-protocol-specs>.
  The catalog links the server-owned OpenAPI documents for the control-plane
  API and worker protocol and the JSON Schema for `cluster_info`. It also names the object families each server
  surface governs and the schema/version authority for those families.
  Server route docs are explanatory; the catalog is the machine-readable
  authority for SDKs and validation tooling.
- Existing per-route contract docs: `docs/contracts/external-task-input.md`,
  `docs/contracts/external-task-result.md`, `docs/contracts/replay-verification.md`,
  `docs/contracts/external-execution-surface.md`,
  `docs/contracts/auth-composition.md`, `docs/contracts/bridge-adapters.md`.
