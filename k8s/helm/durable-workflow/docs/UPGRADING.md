# Upgrading the Durable Workflow Helm chart

The chart's own version (`Chart.yaml.version`) follows
[semver 2.0](https://semver.org/spec/v2.0.0.html) **independently** of the
server image version (`Chart.yaml.appVersion`). They are upgraded on separate
cadences; both should be pinned in production.

| Stream | What it controls | Where it lives |
| --- | --- | --- |
| `version` (chart semver) | The shape of the rendered manifests, the values contract, and the per-resource defaults. | `Chart.yaml`, this chart, this guide. |
| `appVersion` (image semver) | The Durable Workflow server image the chart targets. | `Chart.yaml`, [server release notes](https://github.com/durable-workflow/server/releases), and the engine [compatibility matrix](https://durable-workflow.com/docs/compatibility/). |

## Semver expectations for the chart

* **MAJOR (`x.0.0`)**: a values key was renamed or removed, a default was
  changed in a way that requires an operator action, or a previously-rendered
  resource changed kind/name/labels in a way that triggers Kubernetes to
  recreate it. Migration steps for every MAJOR are listed below.
* **MINOR (`0.x.0`)**: new optional values, new optional resources, or
  forward-compatible defaults. Existing values keep working without changes.
* **PATCH (`0.0.x`)**: bug fixes, doc updates, or template changes that
  cannot affect a rendered manifest's output.

The chart pins `appVersion` to the server image stream it was tested against
in CI. A patch chart bump is allowed to bump `appVersion` to a server patch.
Crossing a server MAJOR or MINOR (e.g. `0.2 → 0.3`) requires at least a
chart MINOR bump and an entry below.

## Universal upgrade procedure

1. Read this guide for every chart-version increment you are crossing
   (e.g. for a `0.1.0 → 0.3.0` upgrade, read `0.2.0` and `0.3.0`).
2. Back up the workflow database if your
   operator recovery packet requires it (see
   [Operator Operating Envelope](https://durable-workflow.com/docs/operator-operating-envelope/)).
3. Render a diff before applying:

   ```bash
   helm get values durable-workflow -n durable-workflow > current.yaml
   helm diff upgrade durable-workflow ./k8s/helm/durable-workflow \
     --version <new-chart-version> \
     -f my-values.yaml \
     --namespace durable-workflow
   ```
4. Apply:

   ```bash
   helm upgrade durable-workflow ./k8s/helm/durable-workflow \
     --version <new-chart-version> \
     -f my-values.yaml \
     --namespace durable-workflow \
     --atomic --wait --timeout 10m
   ```
   Each pod checks its own schema at startup. A release with a schema
   change also needs the [native schema upgrade](../README.md#native-schema-upgrades).
5. After the rollout, confirm the engine view matches the operator view:

   ```bash
   kubectl -n durable-workflow rollout status deploy/durable-workflow-server
   curl -H "Authorization: Bearer $DW_ADMIN_TOKEN" \
     http://workflow.example.com/api/cluster/info | jq '.topology'
   ```

   `topology.current_shape` should still be `standalone_server` or whatever
   shape your previous release advertised.

## Per-version migration notes

### Chart 6.33.0 / Server 3.85.0 (native)

Chart 6.33.0 selects [native Server 3.85.0](../../../../docs/releases/3.85.0.md). The
chart's values are unchanged, but **the database schema changes, and only a backup leads
back.** The Server upgrades the database at its start. For a backup and an upgrade before the
new pods start, see [Native schema upgrades](../README.md#native-schema-upgrades). Update your
workers together with the Server, and `dw` to 2.51.0. From a chart before 6.30.0, see
[Upgrading the Server](../../../../docs/upgrading.md) for the versions to start in between.

### Chart 6.32.0 / Server 3.84.0 (native)

Chart 6.32.0 selects [native Server 3.84.0](../../../../docs/releases/3.84.0.md). The
chart's values are unchanged. The database schema is that of Server 3.82.0, so the upgrade
needs no schema step. Update your workers first: an older SDK would answer a query of a run
with a large history from its first part. The release notes name the versions.

### Chart 6.31.0 / Server 3.83.0 (native)

Chart 6.31.0 selects [native Server 3.83.0](../../../../docs/releases/3.83.0.md). The
chart's values are unchanged. The database schema is that of Server 3.82.0, so the upgrade
needs no schema step.

### Chart 6.30.0 / Server 3.82.0 (native)

Chart 6.30.0 selects [native Server 3.82.0](../../../../docs/releases/3.82.0.md). The
chart's values are unchanged, but **the database schema changes, and only a backup leads
back to 3.81.0**.

- **From chart 6.25.0 or another one with Server 3.77.0 or later:** stop the Server, make
  a backup, and start the new version, as in
  [Native schema upgrades](../README.md#native-schema-upgrades). If you upgrade the
  release without that, the first new pod upgrades the database, and there is no backup.
  The step takes longer the more events the database has.
- **From an older chart:** see [Upgrading the Server](../../../../docs/upgrading.md) for the
  versions to start in between. If you skip that, the new version refuses the database
  without changing it, and its log says `native_schema_too_old`.

### Chart 6.29.0 / Server 3.81.0 (native)

Chart 6.29.0 selects [native Server 3.81.0](../../../../docs/releases/3.81.0.md). The
database schema and the chart's values stay as they are, so an upgrade needs no schema
step. **Update the Server and the workers together:** stop the workers, upgrade the chart,
and start the workers with the SDK versions that the release notes name.

### Chart 6.28.0 / Server 3.80.0 (native)

Chart 6.28.0 selects [native Server 3.80.0](../../../../docs/releases/3.80.0.md). The
database schema, the SDKs and the chart's values stay as they are, so an upgrade needs no
schema step. A cancellation now reaches a workflow that waits for a group of which a
member has already failed. It needs the newest SDK version, too.

### Chart 6.27.0 / Server 3.79.0 (native)

Chart 6.27.0 selects [native Server 3.79.0](../../../../docs/releases/3.79.0.md).
It uses the same database schema as 3.78.0 and works with the same SDKs, so an upgrade
from chart 6.26.0 needs no schema step, and the chart's values are unchanged. From an
older chart, go to 6.26.0 first.

- **A finished workflow keeps its result** if somebody cancels it in that moment.
- **A workflow that cancels one of its scopes no longer stands still** if no worker was
  there for 30 seconds. Workflows that already stand still go on by themselves with Go
  1.27.0 and TypeScript 0.7.0. With PHP, Python and Rust, their workers need the SDK
  release after this Server, too.

### Chart 6.26.0 / Server 3.78.0 (native)

Chart 6.26.0 selects [native Server 3.78.0](../../../../docs/releases/3.78.0.md).
It uses the same database schema and the same SDKs as 3.77.1, so an upgrade from
chart 6.25.0 needs no schema step and no new workers, and the chart's values are
unchanged. From an older chart, go to 6.25.0 first.

- **One workflow can't stop a task queue any more.** If the Server can't hand out a
  workflow's task, it goes on with the others, and the workflow says what is wrong.
- **Names, memos and search attributes with a NUL character are refused** with `422`.

### Chart 6.25.0 / Server 3.77.1 (native)

Chart 6.25.0 selects [native Server 3.77.1](../../../../docs/releases/3.77.1.md).
**It needs new SDKs, and only a backup leads back to 3.76.0.** Read the release
notes before you start. They list the settings to look at, and what changes for
activities and for `cancel`.

1. **Get the new workers ready** with Go 1.27.0, PHP 3.70.0, Python 2.64.0, Rust
   6.17.0 or TypeScript 0.7.0, but don't start them yet: they refuse 3.76.0.
2. **Upgrade the Server from chart 6.24.0:** stop it, make a backup, and start the
   new version, as in [Native schema upgrades](../README.md#native-schema-upgrades).
   From an older chart, go to 6.24.0 first.
3. **Start the new workers right after it.** Until then, open workflows wait.

- **Pods stop within seconds.** They used to wait for the polls of the workers, up to
  30 seconds. `native.terminationGracePeriodSeconds` is now 30 by default instead of
  70. If you set it yourself, you can remove it. If you set `image.tag` to 3.76.0,
  set it to 70.
- **A `DW_WORKER_POLL_TIMEOUT` in `config.extraEnv`** no longer needs a longer grace
  period.

### Chart 6.24.0 / Server 3.76.0 (native)

Chart 6.24.0 selects [native Server 3.76.0](../../../../docs/releases/3.76.0.md).
The chart's values are unchanged, but **the database schema changes, and only a
backup leads back to 3.75.x**.

1. **From chart 6.23.0 or another one with Server 3.59.0 or later:** stop the
   Server, make a backup, and start the new version, as in
   [Native schema upgrades](../README.md#native-schema-upgrades). If you upgrade
   the release without that, the first new pod upgrades the database, and there is
   no backup.
2. **From an older chart:** do the same with chart 6.23.0 first, and then with
   6.24.0. If you skip that, the new version refuses the database without changing
   it, and its log says `native_schema_too_old` with the image to use.

- **MySQL and MariaDB:** the triggers and their `schema-checkpoint-ddl` command are
  gone. The Server's own database user is enough for the upgrade.
- Read the release notes for what else changes, first of all for very old workers,
  which are now refused.

### Chart 6.23.0 / Server 3.75.1 (native)

Chart 6.23.0 selects [native Server 3.75.1](../../../../docs/releases/3.75.1.md).
It uses the same database schema as 3.75.0, so an upgrade from chart 6.22.0
needs no schema step, and the chart's values are unchanged.

- **Signals and updates before a time limit now count,** even when no worker runs
  at that time (#2109). Without a worker, such a wait stays open past its time
  limit and ends when a worker is back.
- **After you roll back a deploy, repair the runs that it blocked.** They don't
  go on by themselves.
- **MySQL and MariaDB with binary logging:** the Server starts without extra
  database rights (#2105). If a script expects `schema-bootstrap` to fail there,
  look for `"child_summary_triggers":"missing"` in its output instead.

### Chart 6.22.0 / Server 3.75.0 (native)

Chart 6.22.0 selects [native Server 3.75.0](../../../../docs/releases/3.75.0.md).
It uses the same database schema as 3.74.0, so an upgrade from chart 6.21.0
needs no schema step, and the chart's values are unchanged. Read the start of
the release notes before you upgrade.

- **Check workers that use a fixed `worker_id`,** Go workers first. An activity
  that a crash interrupts now waits for its lease, up to 5 minutes by default,
  and then follows its retry policy. Without a retry policy it fails (#2033).
- **Cancelled runs:** many that got stuck or closed without their cleanup now
  clean up. Upgrade before the cleanup time of a stuck run is over. The release
  notes list the SDK versions to use and the cases that are still open.
- A run no longer waits forever because an update was waiting (#2063). Runs that
  stopped this way continue by themselves.
- Go workflows with a local activity finish again (#2096).
- More blocked runs can be repaired (#2057, #2060). After a deploy that you
  rolled back, repair the runs it blocked before their time limits are over.

### Chart 6.21.0 / Server 3.74.0 (native)

Chart 6.21.0 selects [native Server 3.74.0](../../../../docs/releases/3.74.0.md).
It uses the same database schema as 3.73.0, so an upgrade from chart 6.20.0
needs no schema step, and the chart's values are unchanged.

- A worker's own heartbeat no longer ends its open polls. TypeScript workers
  on SDK 0.1.1 to 0.4.0 started their running activities again at every
  heartbeat (#2034). A poll after an outage now counts as a heartbeat (#2036).
- More open runs imported from the embedded package continue, and the import
  refuses the ones the Server can't continue. If you already imported open
  runs, check them as the release notes describe (#2037, #2041).
- Upgrade PHP workers to SDK 3.63.2 first. The release notes say what to
  change if you can't.
- Redrive accepts runs with more kinds of completed steps (#2012, #2032).
- A worker that isn't built on an SDK can register with `runtime: "other"`
  (#1984, #2031).

### Chart 6.20.0 / Server 3.73.0 (native)

Chart 6.20.0 selects [native Server 3.73.0](../../../../docs/releases/3.73.0.md).
It uses the same database schema as 3.72.0, so an upgrade from chart 6.19.0
needs no schema step, and the chart's values are unchanged.

- A continue-as-new refused as `promoted_build_unavailable` takes the
  workflow-task fault backoff instead of being retried at once. An accepted
  promote, resume, drain or rollback that leaves its task queue with a
  selected build wakes those retries in the same transaction (#2016, #2022).
- Each workflow step sends fewer statements on the writer path (#1683,
  #2025).

### Chart 6.19.0 / Server 3.72.0 (native)

Chart 6.19.0 selects [native Server 3.72.0](../../../../docs/releases/3.72.0.md).
It uses the same database schema as 3.71.0, so an upgrade from chart 6.18.1
needs no schema step, and the chart's values are unchanged.

- Takeover carries a PHP schedule's search attributes over: Native checks
  them as its own schedule creation does, describes them on the schedule and
  seeds every run it starts with them. Attributes that fail the check are
  refused as `schedule_search_attributes_invalid` (#2006, #2018).
- `GET /api/cluster/info` publishes `worker_protocol.answer_capabilities`,
  the object a worker answer's capabilities digest names, and
  `answer_capabilities_digest` (#2017, #2019).
- The published history event payload schema moves to protocol catalog 20
  and lists every event type a Native history can hold (#2020).

### Chart 6.18.1 / Server 3.71.0 (native)

Chart 6.18.1 still selects [native Server 3.71.0](../../../../docs/releases/3.71.0.md),
so an upgrade from chart 6.18.0 needs no schema step, and the chart's values
are unchanged. The chart's `home`, README, `values.yaml` comments, install
notes and this guide link to the unversioned docs at
`https://durable-workflow.com/docs/` instead of the retired `/docs/2.0/` paths.

### Chart 6.18.0 / Server 3.71.0 (native)

Chart 6.18.0 selects [native Server 3.71.0](../../../../docs/releases/3.71.0.md).
It uses the same database schema as 3.70.1, so an upgrade from chart 6.17.1
needs no schema step, and the chart's values are unchanged.

- Schedules accept `search_attributes` on create and update, validate them
  against the namespace registry, seed them on every run they start, and
  match them in schedule list queries (#1978, #2007).
- A message stream append refused by the pending-signal or payload-size limit
  answers `409 structural_limit_exceeded` with `limit_kind`, `current_value`,
  `configured_limit` and `message`, instead of `message_stream_not_supported`
  (#1979, #2004).
- Run diagnostics name why no live worker can take an accepted update, with
  `update_supported_in_fleet`, `update_fleet_reason` and the
  `no_update_capable_worker` finding (#1977, #2008).

### Chart 6.17.1 / Server 3.70.1 (native)

Chart 6.17.1 selects [native Server 3.70.1](../../../../docs/releases/3.70.1.md).
It uses the same database schema as 3.70.0, so an upgrade from chart 6.17.0
needs no schema step, and the chart's values are unchanged.

- A stop acknowledgement that arrives while the delivering workflow task is
  still leased wakes the held cancellation-scope delivery when that task
  completes or waits for history, instead of leaving the run waiting with no
  workflow task (#1990, #1992).
- A `wait_cancellation_completed` activity that finishes before it observes
  the cancellation releases its scope: its late `complete` or `fail` from the
  original owner still answers 409 `stale_attempt` and records the stop. A
  delivery still held past its authority deadline gets one workflow task with
  `resume_source_kind: cancellation_scope_authority_expired` (#1991, #1993).

### Chart 6.17.0 / Server 3.70.0 (native)

Chart 6.17.0 selects [native Server 3.70.0](../../../../docs/releases/3.70.0.md).
It uses the same database schema as 3.69.0, so an upgrade from chart 6.16.x
needs no schema step, and the chart's values are unchanged.

- A declared signal now wakes its run when the worker named a query or update
  without a handler contract, instead of waiting for an unrelated event
  (#1969, #1976).
- A workflow task resumed by an activity completion, failure or timeout
  carries its resume context, and every leased workflow task carries all
  documented resume fields, `null` when they don't apply (#1968, #1976).
- External payload routes refuse a disallowed role with the typed
  `external_payload_unauthorized` error, payload reads send
  `Cache-Control: immutable, max-age=60, private`, and `server_capabilities`
  advertises `workflow_task_poll_request_idempotency` (#1965, #1972).
- `GET /api/cluster/info` lists sdk-typescript (`>=0.1.1,<1.0.0`) (#1953).

### Chart 6.16.0 / Server 3.69.0 (native)

Chart 6.16.0 selects [native Server 3.69.0](../../../../docs/releases/3.69.0.md).
It uses the same database schema as 3.68.0, so an upgrade from chart 6.15.x
needs no schema step, and the chart's values are unchanged.

- A stop acknowledgement that arrives after the workflow task that prepared a
  held cancellation-scope delivery has ended now creates one workflow task,
  so the run no longer waits for an unrelated event (#1946, #1950).
- A run started before any worker registered its workflow type now uses the
  contract bound at registration for signal delivery, so a declared signal
  gets its own workflow task (#1947, #1951).
- `GET /api/cluster/info` lists sdk-go (`>=1.0.0,<2.0.0`) and advertises
  sdk-rust as `>=4.10.3,<7.0.0` (#1949). The published cluster-info schema
  now describes the served response (#1942, #1943).

### Chart 6.15.0 / Server 3.68.0 (native)

Chart 6.15.0 selects [native Server 3.68.0](../../../../docs/releases/3.68.0.md).
It uses the same database schema as 3.67.0, so an upgrade from chart 6.14.x
needs no schema step, and the chart's values are unchanged.

- Service calls bound to an invocable HTTP carrier are sent to the carriers
  listed in the file named by `DW_INVOCABLE_CARRIERS_PATH` (#1746, #1932).
  The chart sets no carrier file. To use carriers, mount the file and its
  secrets with `server.extraVolumes` and `server.extraVolumeMounts`, and set
  `DW_INVOCABLE_CARRIERS_PATH` in `config.extraEnv`. Without it, behaviour
  is unchanged.
- Service-call request payloads stored by reference now run (#1934), and a
  selection handle over a service call takes cooperative cancellation
  (#1935).
- Workflow-task claims make fewer database round trips (#1683, #1933).

### Chart 6.14.0 / Server 3.67.0 (native)

Chart 6.14.0 selects [native Server 3.67.0](../../../../docs/releases/3.67.0.md).
It uses the same database schema as 3.66.0, so an upgrade from chart 6.13.x
needs no schema step, and the chart's values are unchanged.

- A selection can race a child workflow or a group of child workflows against
  a timer, and a timer against a condition wait, in either order. The Server
  lists every pair it admits in `server_capabilities.selection_member_pairs`
  (#1808, #1927).
- An activity inside a cancellation scope can use the `abandon` cancellation
  policy, which `cancellation_scopes.activity_cancellation_policies` now
  lists. Like any abandoned activity, it needs a finite
  `schedule_to_close_timeout` (#1808, #1927).

### Chart 6.13.0 / Server 3.66.0 (native)

Chart 6.13.0 selects [native Server 3.66.0](../../../../docs/releases/3.66.0.md).
It uses the same database schema as 3.65.0, so an upgrade from chart 6.12.x
needs no schema step, and the chart's values are unchanged.

- Native builds the worker capabilities block once per configuration instead
  of on every answer, so a worker answer costs about 5 to 10 times less to
  build. Every answer's bytes are unchanged (#1877, #1915, #1916, #1918).
- `GET /api/workflows` lists runs pinned to a build instead of refusing the
  whole page with `409 unqualified_build_visibility` (#1791, #1919).
- Query, update-validation and activity continuation history give every
  event its `namespace`, and add a `SignalReceived` event's late
  `workflow_sequence` once the delivered history applies it (#1920, #1921,
  #1922, #1923).

### Chart 6.12.0 / Server 3.65.0 (native)

Chart 6.12.0 selects [native Server 3.65.0](../../../../docs/releases/3.65.0.md).
It uses the same database schema as 3.64.0, so an upgrade from chart 6.11.x
needs no schema step, and the chart's values are unchanged.

- With `DW_WORKFLOW_TURN_ENROLLMENT=true`, Native records a turn input when a
  service call or an external signal resumes a run, for workers that
  negotiate the `command_outcome_turn_inputs` capability (worker protocol
  1.24). Released SDKs don't, so their histories are unchanged (#1906,
  #1907).
- History import accepts six more event types Native records, and the
  embedded v2 import refuses event types it can't carry instead of dropping
  them (#1908, #1909, #1910, #1911).

### Chart 6.11.0 / Server 3.64.0 (native)

Chart 6.11.0 selects [native Server 3.64.0](../../../../docs/releases/3.64.0.md).
It uses the same database schema as 3.63.2, so an upgrade from chart 6.10.x
needs no schema step, and the chart's values are unchanged.

- Failed authentication is now rate-limited per client IP. After
  `DW_AUTH_FAILURE_LIMIT` failures (default 30) in
  `DW_AUTH_FAILURE_WINDOW_SECONDS` (default 60), a client gets
  `429 auth_rate_limited` until the window passes. Valid credentials always
  pass. Behind an ingress controller or load balancer, set
  `DW_TRUSTED_PROXIES` to its addresses or CIDR ranges through
  `config.extraEnv`. Otherwise every client counts as the proxy's IP.
  `DW_AUTH_FAILURE_LIMIT=0` turns the limit off (#1888, #1890, #1892).
- A Server whose only credential is `DW_AUTH_TOKEN` now warns at startup.
  Prefer the role tokens or runtime credentials. Behaviour is unchanged.
- Workflow code can call services in other namespaces (Nexus). Cluster info
  reports `capabilities.nexus: true` (#1746).

### Chart 6.10.1 / Server 3.63.2 (native)

Chart 6.10.1 selects [native Server 3.63.2](../../../../docs/releases/3.63.2.md).
It uses the same database schema as 3.63.0, so an upgrade from chart 6.10.0
needs no schema step, and the chart's values are unchanged. It carries three
fixes:

- A signal that a scope's cancellation kept on its wait is applied on its own
  workflow task. Native 3.63.0 could leave it undelivered (3.63.1, #1882).
- Only workers that opted in to worker sessions can hold a session (#1880).
- A worker's waiting acknowledgement is accepted while a run cancellation is
  pending (#1807).

### Chart 6.10.0 / Server 3.63.0 (native)

Chart 6.10.0 selects [native Server 3.63.0](../../../../docs/releases/3.63.0.md).
It uses the same database schema as 3.62.0, so an upgrade from chart 6.9.x
needs no schema step, and the chart's values are unchanged.

- A fix: a workflow task for a signal that was claimed before a child workflow
  won the same selection could still record the signal as the winner. Native
  now refuses that completion with `409 signal_queued_behind_selection`, and
  delivers the task again (#1875).
- Signal and condition waits can join cancellation scopes. The
  `cancellation_scopes` capability stays at version 1 and adds
  `delivery_call_kinds` (#1808).

### Chart 6.9.0 / Server 3.62.0 (native)

Chart 6.9.0 selects [native Server 3.62.0](../../../../docs/releases/3.62.0.md).
It uses the same database schema as 3.61.0, so an upgrade from chart 6.8.x
needs no schema step, and the chart's values are unchanged.

- A fix: workflow stream items that workflow code emits are now applied.
  Earlier releases accepted a `record_side_effect` command carrying a
  `workflow_stream` directive and dropped the directive, so those items,
  closes and errors were lost (#1870).
- Cluster info advertises `workflow_stream_directives: true`, which SDKs
  check before emitting from workflow code.

### Chart 6.8.1 / Server 3.61.0 (native)

Chart 6.8.1 is chart 6.8.0 with its Artifact Hub change notes corrected:
6.8.0 packaged Server 3.61.0 but carried the 3.60.1 notes. The templates,
values and image are the same, so 6.8.0 and 6.8.1 behave identically.

### Chart 6.8.0 / Server 3.61.0 (native)

Chart 6.8.0 selects [native Server 3.61.0](../../../../docs/releases/3.61.0.md).
It uses the same database schema as 3.60.1, so an upgrade from chart 6.7.x
needs no schema step, and the chart's values are unchanged.

- Groups of prepared local activities are served and advertised
  (`prepared_local_activity_groups: true`), so a PHP worker with prepared
  local activities can await local activities in an `all()` group (#1827).
- An empty token setting is now unset, and an empty bearer token never
  authenticates. If a token Secret holds an empty value, set a real token
  before upgrading.
- HTTP/1 request headers must arrive within
  `DW_HTTP_HEADER_READ_TIMEOUT_SECONDS` (default 30), and Waterline sign-in
  bodies within `DW_HTTP_BODY_READ_TIMEOUT_SECONDS` (#1863).
- A fix: a workflow or schedule list query with some non-ASCII text no
  longer closes its connection without a response (#1856).
- Long runs commit faster, because each transition resumes the run's
  summary fold instead of rereading its history (#1683).

### Chart 6.7.0 / Server 3.60.1 (native)

Chart 6.7.0 selects [native Server 3.60.1](../../../../docs/releases/3.60.1.md).
It uses the same database schema as 3.59.0, so an upgrade from chart 6.6.x
needs no schema step, and the chart's values are unchanged.

- The image installs `login` and `passwd` 1:4.13.1+dfsg1-0+deb12u1 for
  CVE-2026-150246 (HIGH), which the 3.59.0 image still carries. 3.60.0 was
  never promoted for that reason.
- Prepared local activities are served and advertised
  (`prepared_local_activities: true`), with the `try_cancel` and
  `wait_cancellation_completed` cancellation policies (#1827). Groups of
  local attempts are not served yet.
- Prepared local activities can be cancellation scope members, cleanup can
  run inside a delivered scope, and a scope can be delivered at an authored
  parallel boundary (#1808).
- A fix: a child workflow awaited in a mixed `all()` group with an activity
  or timer is admitted instead of refused with `422
  development_parallel_group_unqualified` (#1826).
- Machine-checked Lean proofs of the core safety rules, with conformance
  vectors replayed against the Server in CI (#1840).

### Chart 6.6.0 / Server 3.59.0 (native)

**Run an explicit native schema upgrade.** Chart 6.6.0 selects
[native Server 3.59.0](../../../../docs/releases/3.59.0.md). The chart's values
are unchanged, so chart 6.5.x values files work as they are.

Its schema adds one table, `dw_run_summary_outbox`, used by the opt-in
`DW_ASYNC_RUN_SUMMARY` setting, and changes no existing table:

| Backend | Schema step |
| --- | --- |
| SQLite | 28 to 29 |
| PostgreSQL | 30 to 31 |
| MySQL | 32 to 33 |
| MariaDB | 31 to 32 |

3.58.x and 3.59.0 Servers cannot share a database across this step. A 3.59.0
pod refuses the old schema with `native_schema_upgrade_required`, and a 3.58.x
pod refuses the upgraded one with `native_schema_newer_than_binary`.

1. Stop every Server replica sharing the database, including replicas outside
   this Helm release, with autoscaling off. Keep the database running.
2. Back up the database and every external payload root.
3. Run the 3.59.0 image's `schema-upgrade` once through the opt-in
   `native.schemaUpgrade.enabled` hook or the manual Job in
   [Native schema upgrades](../README.md#native-schema-upgrades).
4. Restart every replica on the new image and verify readiness and reported
   version 3.59.0. Turn `native.schemaUpgrade.enabled` off again afterwards.

To roll back, restore the backup taken in step 2 and run chart 6.5.0.

What else changes:

- A fix: cooperative cancellation cleanup accepts `record_local_activity`, so
  PHP cleanup through a local activity reaches `cancelled` (#1821).
- A fix: cancellation can be delivered at a `local_activity` boundary, and a
  stale owner's completion gets `409` instead of a payload error (#1824).
- A fix: closing a run settles its open update validations; the caller gets
  `409 rejected_not_active` (#1817).
- Shorter writer-lock holds (#1683).
- A new MySQL, MariaDB and PostgreSQL setting, `DW_ASYNC_RUN_SUMMARY`, off by
  default, set through `config.extraEnv` (#1683).

### Chart 6.5.0 / Server 3.58.0 (native)

Chart 6.5.0 selects [native Server 3.58.0](../../../../docs/releases/3.58.0.md).
It uses the same database schema as 3.57.0, so an upgrade from chart 6.4.x
needs no schema step, and the chart's values are unchanged.

- A fix: an update completed after the wait its worker saw had resolved is
  refused with `409 update_queued_behind_wake` and delivered again after the
  wake, instead of being recorded after the resolution (#1811).
- A fix: offloaded update and side-effect results are accepted when external
  storage is on without payload protection (#1802).
- Cancellation scopes run on Native and are advertised as
  `cancellation_scopes` version 1 (#1800).
- Held history long polls read the database far less (#1798).
- A new MySQL and MariaDB setting, `DW_MYSQL_GROUP_COMMIT`, off by default,
  set through `config.extraEnv`. The release notes say when to turn it on
  (#1683).

### Chart 6.4.0 / Server 3.57.0 (native)

Chart 6.4.0 selects [native Server 3.57.0](../../../../docs/releases/3.57.0.md).
It uses the same database schema as 3.56.0, so an upgrade from chart 6.3.x
needs no schema step, and the chart's values are unchanged.

- A fix for deployments that turned on an Avro JSON input switch (all off by
  default, set through `config.extraEnv`): Server 3.53.0 to 3.56.0 stored
  Avro JSON input maps in sorted key order. 3.57.0 keeps the writer's order.
  Stored rows are not rewritten. The release notes say who is affected and
  what to do (#1794).
- New response descriptors `avro_json_workflow_task_responses_v2` and
  `avro_json_activity_arguments_v2`, advertised beside `_v1` under the same
  switches.
- SDK behavior flag authoring is on in release builds, with no setting. No
  published SDK proposes a flag yet (#1784).

### Chart 6.3.0 / Server 3.56.0 (native)

Chart 6.3.0 selects [native Server 3.56.0](../../../../docs/releases/3.56.0.md).
It uses the same database schema as 3.55.0, so an upgrade from chart 6.2.x
needs no schema step, and the chart's values are unchanged.

- Avro JSON client input on the update routes and the message-stream append
  route, behind two new settings, both off by default:
  `DW_AVRO_JSON_UPDATE_INPUT_ENABLED` and
  `DW_AVRO_JSON_MESSAGE_STREAM_INPUT_ENABLED`. Set them through
  `config.extraEnv`. Each is independent of the other and of the signal
  switches. Turn one off to roll back; stored rows are already binary (#1598).
- A correction: `GET /api/cluster/info` now reports `capabilities.nexus:
  false`, because native does not yet run a Nexus service call written in
  workflow code. The new `capabilities.nexus_caller_history` covers the
  caller-history route it does serve (#1746).

### Chart 6.2.0 / Server 3.55.0 (native)

Chart 6.2.0 selects [native Server 3.55.0](../../../../docs/releases/3.55.0.md).
It uses the same database schema as 3.54.1, so an upgrade from chart 6.1.x
needs no schema step, and the chart's values are unchanged.

- Avro JSON for activity and workflow workers, and strict JSON-only workers,
  behind five new settings, all off by default:
  `DW_AVRO_JSON_ACTIVITY_WORKER_INPUT_ENABLED`,
  `DW_AVRO_JSON_STRICT_ACTIVITY_WORKERS_ENABLED`,
  `DW_AVRO_JSON_WORKFLOW_WORKER_INPUT_ENABLED`,
  `DW_AVRO_JSON_WORKFLOW_TASK_RESPONSES_ENABLED` and
  `DW_AVRO_JSON_STRICT_WORKFLOW_WORKERS_ENABLED`. Set them through
  `config.extraEnv`. Native refuses to start with a switch on and the
  switches it requires off. Turn them on in this order: the input switches,
  then the response switches, then the strict switches. Turn them off in the
  reverse order (#1598).
- Avro maps encode in UTF-8 key order; stored blobs are unchanged (#1767).
- Fewer MySQL and MariaDB statements per workflow (#1683).

### Chart 6.1.1 / Server 3.54.1 (native)

Chart 6.1.1 selects [native Server 3.54.1](../../../../docs/releases/3.54.1.md).
It uses the same database schema as 3.54.0, so an upgrade from chart 6.1.0
needs no schema step, and the chart's values are unchanged.

- `schema-upgrade` deletes the workflow poll receipts that Native 3.0.x and
  3.1.x kept for an hour. Before, every workflow poll after an upgrade from
  those releases was refused until the last receipt expired (#1749).

### Chart 6.1.0 / Server 3.54.0 (native)

Chart 6.1.0 selects [native Server 3.54.0](../../../../docs/releases/3.54.0.md).
It uses the same database schema as 3.53.0, so an upgrade from chart 6.0.0
needs no schema step, and the chart's values are unchanged. A release that
still runs PHP must first follow the chart 6.0.0 note below.

This is a minor chart bump because Server 3.54.0 adds three settings, all off
by default. They are read from the environment, so set them with
`config.extraEnv` if needed:

- `DW_ACTIVITY_FAILURE_CAUSES_ENABLED` admits activity failure cause chains
  (server#1477). Roll out readers first: every workflow worker of a queue
  registers `activity_failure_cause_chain_reader`. Then set it to `"true"`,
  then release producers that send causes. Turning it off later keeps
  retained chains and their reader restriction.
- `DW_AVRO_JSON_SELECTED_RUN_SIGNAL_INPUT_ENABLED` and
  `DW_AVRO_JSON_SIGNAL_WITH_START_INPUT_ENABLED` admit Avro JSON input on the
  selected-run signal route and on signal-with-start.

With `DW_ENV_AUDIT_STRICT=1`, the Server no longer refuses to start when
`DW_V2_WORKFLOW_TASK_LOST_LEASE_ATTENTION_THRESHOLD` is set (#1745).

### Chart 6.0.0 / Server 3.53.0 (native)

Chart 6.0.0 removes the PHP 2.x runtime. The chart now runs only the native
Server, still [3.53.0](../../../../docs/releases/3.53.0.md), with the same
database schema as chart 5.12.0. This is a major chart bump because values
and rendered resources were removed
([server#1721](https://github.com/durable-workflow/server/issues/1721)).

**A release that already runs native** (its server Deployment carries the
`workflows.durable-workflow.dev/runtime: native` annotation, which every
chart 1.x–5.x native release writes) upgrades with no other step: remove
`runtime` from your values or set it to `native`, then upgrade. An empty
`runtime` still checks the live Deployment for that annotation, so a
client-side dry run or a `helm template` render needs `runtime: native`.

**A release that still runs PHP must move to native before it upgrades to
6.0.0.** Chart 6.0.0 refuses to render for it:

- `runtime: php` fails with `runtime php was removed in chart 6.0.0`.
- An empty `runtime` fails on an upgrade whose live server Deployment has no
  native runtime marker (`Release ... runs the PHP 2.x Server`).
- An `image.tag` in the 2.x line fails with `selects the retired PHP 2.x
  Server`.

Stay on chart 5.x (5.12.0 is the last chart with `runtime: php`) and follow
the [PHP-to-native migration guide](https://durable-workflow.com/docs/polyglot/server/):
take the PHP database over with the backup-first
[native takeover runbook](../../../../docs/rust-server-upgrade-takeover.md),
using the steps under "Existing PHP installations that move to native" in
[Chart 1.0.0](#chart-100--server-301-native), then set `runtime: native` and
upgrade the native release through each later schema step listed here. Once
the release runs native on chart 5.x, upgrade to 6.0.0 as above. There is no
PHP rollback after the takeover.

**Removed values.** These now render nothing; remove them from your values
files: `externalRedis`, `worker`, `scheduler`, `bootstrap`, `flux`,
`argocd.bootstrapWave`, `image.memoPayloadStorage`, `config.appName`,
`config.appEnv`, `config.appDebug`, `config.appVersion`,
`config.auth.backwardCompatible`, `config.metrics` and `server.livenessProbe`
(native liveness is `native.livenessProbe`). `auth.principalTokens` still
refuses to render, as in native mode before. `config.extraEnv` no longer
defaults `LOG_CHANNEL`, which the native Server ignores.

**Removed resources.** The chart no longer renders the PHP worker
Deployment, HPA and PodDisruptionBudget, the scheduler CronJob, the
`*-migrate` bootstrap Job, or the Redis Secret. A
native release never had them, so its rendered manifests do not change
beyond the chart version labels.

**Examples.** `examples/values-dev.yaml` (PHP) is removed; use
`examples/values-native-dev.yaml`. The production and External Secrets
Operator examples now run native, with `DW_AUTH_TOKEN` in the app Secret and
a ReadWriteMany payload claim for more than one replica.

### Chart 5.12.0 / Server 3.53.0 (native)

Chart 5.12.0 selects [native Server 3.53.0](../../../../docs/releases/3.53.0.md).
It uses the same database schema as 3.52.1, so an upgrade from chart 5.11.0
needs no schema step, and the chart's values are unchanged. An upgrade from
chart 5.10.x still needs the 5.11.0 schema step below.

This is a minor chart bump because Server 3.53.0 adds two settings. Both
are read from the environment, so set them with `config.extraEnv` if needed:

- `DW_TRANSITION_RUN_SNAPSHOT`, on by default, serves repeated reads of the
  same run within one write transaction from the first read (#1714). Set
  `"false"` to read every time.
- `DW_AVRO_JSON_SIGNAL_INPUT_ENABLED`, off by default, admits Avro JSON input
  on keyed signals (#1716).

On MySQL and MariaDB the run summary is now updated in place instead of
replaced (#1712).

### Chart 5.11.0 / Server 3.52.1 (native)

**Run an explicit native schema upgrade.** Chart 5.11.0 selects
[native Server 3.52.1](../../../../docs/releases/3.52.1.md). The chart's values
are unchanged, so chart 5.10.x values files work as they are.

Server 3.52.1 builds in Waterline, the operator UI, off by default, and adds
a read-only `viewer` role and paged list reads. To turn the UI on, see
[Operator UI (Waterline)](../README.md#operator-ui-waterline). Its schema
adds one table, `dw_waterline_sessions`, and changes no existing table:

| Backend | Schema step |
| --- | --- |
| SQLite | 27 to 28 |
| PostgreSQL | 29 to 30 |
| MySQL | 31 to 32 |
| MariaDB | 30 to 31 |

3.51.x and 3.52.1 Servers cannot share a database across this step. A 3.52.1
pod refuses the old schema with `native_schema_upgrade_required`, and a 3.51.x
pod refuses the upgraded one with `native_schema_newer_than_binary`.

1. Stop every Server replica sharing the database, including replicas outside
   this Helm release, with autoscaling off. Keep the database running.
2. Back up the database and every external payload root.
3. Run the 3.52.1 image's `schema-upgrade` once through the opt-in
   `native.schemaUpgrade.enabled` hook or the manual Job in
   [Native schema upgrades](../README.md#native-schema-upgrades).
4. Restart every replica on the new image and verify readiness and reported
   version 3.52.1. Turn `native.schemaUpgrade.enabled` off again afterwards.

To roll back, restore the backup taken in step 2 and run chart 5.10.3.

### Chart 5.10.3 / Server 3.51.2 (native)

Chart 5.10.3 selects [native Server 3.51.2](../../../../docs/releases/3.51.2.md).
It uses the same database schema as 3.51.1, so an upgrade from any chart 5.10.x
needs no schema step, and the chart's values are unchanged.

- A local activity whose result or arguments use runtime external payload
  references is accepted instead of refused (#1684).
- `POST /api/workflows/{id}/repair` recovers a replay-blocked run that has a
  pending signal or accepted update (#1685).
- A signal that arrives after a completed update, while the run waits on a
  condition, no longer leaves the run `waiting` (#1688).

### Chart 5.10.2 / Server 3.51.1 (native)

Chart 5.10.2 selects [native Server 3.51.1](../../../../docs/releases/3.51.1.md).
It uses the same database schema as 3.51.0, so an upgrade from chart 5.10.0 or
5.10.1 needs no schema step, and the chart's values are unchanged.

- On SQLite, worker polling no longer slows down as retained task history
  grows (#1671).
- History import refuses a bundle whose failures carry an activity failure
  cause chain, before writing any row (`failure_causes.unsupported`).

### Chart 5.10.1 / Server 3.51.0 (native)

Documentation only. Chart 5.10.1 renders the same manifests as 5.10.0 and
keeps native Server 3.51.0. Upgrade without a schema step.

### Chart 5.10.0 / Server 3.51.0 (native)

**Run an explicit native schema upgrade.** Chart 5.10.0 selects
[native Server 3.51.0](../../../../docs/releases/3.51.0.md). The chart's values
are unchanged, so chart 5.9.x values files work as they are.

Server 3.51.0 adds PostgreSQL 18 support, stores the start API's full workflow
timeout range on every backend, and adds optional namespace maxima for
workflow timeouts. Its schema changes:

| Backend | Schema step |
| --- | --- |
| SQLite | 26 to 27 |
| PostgreSQL | 27 to 29 |
| MySQL | 29 to 31 |
| MariaDB | 28 to 30 |

3.50.x and 3.51.0 Servers cannot share a database across this step. A 3.51.0
pod refuses the old schema with `native_schema_upgrade_required`, and a 3.50.x
pod refuses the upgraded one with `native_schema_newer_than_binary`.

1. Stop every Server replica sharing the database, including replicas outside
   this Helm release, with autoscaling off. Keep the database running.
2. Back up the database and every external payload root.
3. Run the 3.51.0 image's `schema-upgrade` once through the opt-in
   `native.schemaUpgrade.enabled` hook or the manual Job in
   [Native schema upgrades](../README.md#native-schema-upgrades). On MySQL and
   MariaDB the step rewrites `workflow_runs` once to store run deadlines as UTC
   `DATETIME(6)`, which takes time proportional to the table's size. An
   interrupted upgrade there is refused with `native_schema_upgrade_incomplete`;
   keep the replicas stopped and run it again to resume.
4. Restart every replica on the new image and verify readiness and reported
   version 3.51.0. Turn `native.schemaUpgrade.enabled` off again afterwards.

To roll back, restore the backup taken in step 2 and run chart 5.9.1.

### Chart 5.9.1 / Server 3.50.3 (native)

Chart 5.9.1 selects [native Server 3.50.3](../../../../docs/releases/3.50.3.md).
It uses the same database schema as 3.50.1, so an upgrade from chart 5.9.0
needs no schema step, and the chart's values are unchanged.

- The image installs the Debian 12 security updates for glibc
  (CVE-2026-136270) and util-linux (CVE-2026-53613).
- Activity history records a session activity's worker-session routing. Rust
  SDK workflows with worker-session activities that stopped with
  `activity_worker_session_mismatch` on 3.50.1 recover once their workers run
  Rust SDK 5.12.0.

### Chart 5.9.0 / Server 3.50.1 (native)

**Upgrade every worker first, then run an explicit native schema upgrade.**
Chart 5.9.0 selects [native Server 3.50.1](../../../../docs/releases/3.50.1.md).
It replaces Server 3.31.2, which falls in the range of the published lease
authorization advisory fixed in [3.50.0](../../../../docs/releases/3.50.0.md).
The chart's values are unchanged, so chart 5.8.x values files work as they are.

**Workers.** Server 3.50 requires every worker to send the `registration_token`
that worker registration returned on its lease requests, history reads, fleet
heartbeats and worker-session requests. A worker that does not send it gets
`409 lease_credential_mismatch`. Before the Server rollout, move workers to
Go SDK v0.32.0, PHP SDK 3.49.0, Python SDK 2.42.0, Rust SDK 5.11.1 or later.
Use Rust SDK 5.11.1 rather than 5.11.0. For a temporary rollback window you
can set `config.extraEnv.DW_WORKER_LEASE_CREDENTIAL: "declared"`, which
requires the token only from workers that declare the capability. Remove it
once every worker sends the token.

**Schema.** Servers 3.35.0, 3.37.0, 3.40.0, 3.41.0 and 3.46.0 changed the schema.
One `schema-upgrade` run with the 3.50.1 image applies every step in order:

| Backend | Schema step |
| --- | --- |
| SQLite | 20 to 26 |
| PostgreSQL | 21 to 27 |
| MySQL | 23 to 29 |
| MariaDB | 22 to 28 |

3.31.2 and 3.50.1 Servers cannot share a database across this step, so the
usual rolling Helm upgrade does not work. A 3.50.1 pod refuses the old schema
with `native_schema_upgrade_required`, and a 3.31.2 pod refuses the upgraded one
with `native_schema_newer_than_binary`.

1. Upgrade the workers as described above.
2. Stop every Server replica sharing the database, including replicas outside
   this Helm release, with autoscaling off. Keep the database running.
3. Back up the database and every external payload root.
4. Run the 3.50.1 image's `schema-upgrade` once through the opt-in
   `native.schemaUpgrade.enabled` hook or the manual Job in
   [Native schema upgrades](../README.md#native-schema-upgrades). The hook
   requires live proof that all Server replicas are stopped. On MySQL and
   MariaDB, an interrupted upgrade is refused with
   `native_schema_upgrade_incomplete`; keep the replicas stopped and run it
   again to resume.
5. Restart every replica on the same new image and verify readiness and
   reported version 3.50.1. Turn `native.schemaUpgrade.enabled` off again in
   your next upgrade.

The same run also repairs MySQL checkpoint triggers so `mysqldump` backups
restore again ([3.35.1](../../../../docs/releases/3.35.1.md)). On a binlogged
MySQL or MariaDB writer, follow the 5.7.0 notes below if `schema-upgrade`
reports `native_child_checkpoint_trigger_privilege_required`.

**Behaviour changes to review before the rollout:**

- A newly scheduled activity without a start-to-close, schedule-to-close or
  heartbeat timeout gets a one-hour start-to-close timeout
  ([3.35.0](../../../../docs/releases/3.35.0.md#activity-timeout-default)). Set
  explicit timeouts for longer activities, or raise the namespace's
  `default_activity_start_to_close_timeout_seconds`.
- Request bodies must arrive within `DW_HTTP_BODY_READ_TIMEOUT_SECONDS`
  (default 60). A slower body is refused with `408 request_body_timeout`.
- Workflow turn enrollment, grouped turn inputs and trace context stay off by
  default and need their own qualification before you enable them.

### Chart 5.8.0 / Server 3.31.2 (native)

Chart 5.8.0 selects [native Server 3.31.2](../../../../docs/releases/3.31.2.md),
including the Debian PAM and Zstandard security fixes. It keeps the Server
3.30.0 database schema and worker protocol 1.20. Upgrade from chart 5.7.x with
the usual Helm rollout and keep `native.schemaUpgrade.enabled` off. If you
are upgrading from Server 3.29.0 or earlier, follow the stopped-node schema
upgrade below with the 3.31.2 image as your target.

Finish the rollout and upgrade the workers on the task queue before starting
workflows that use explicit parallel group policies. Activity workflow continuation
v2 remains opt-in pending its published performance qualification.

### Chart 5.7.0 / Server 3.30.0 (native)

**Every backend needs an explicit native schema upgrade from 3.29.0.** Chart
5.7.0 selects [native Server 3.30.0](../../../../docs/releases/3.30.0.md).
The chart's values and the worker protocol version (1.20) are unchanged, so
chart 5.6.x values files work as they are. The 3.29.0 schema is the schema of
every release since 3.22.0, so the same step applies from charts 5.4.0
through 5.6.x. From an older chart, also read the earlier notes below.

| Backend | Schema step |
| --- | --- |
| SQLite | 19 to 20 |
| PostgreSQL | 20 to 21 |
| MySQL | 21 to 23 |
| MariaDB | 20 to 22 |

3.29.0 and 3.30.0 Servers cannot share a database across this step, so the
usual rolling Helm upgrade does not work. Startup never upgrades the schema:
a 3.30.0 pod refuses the old schema with `native_schema_upgrade_required`,
and a 3.29.0 pod refuses the upgraded one with
`native_schema_newer_than_binary`.

1. Stop every Server replica sharing the database, including replicas outside
   this Helm release, with autoscaling off. Keep the database running.
2. Back up the database and every external payload root.
3. Run the 3.30.0 image's `schema-upgrade` once through the opt-in
   `native.schemaUpgrade.enabled` hook or the manual Job in
   [Native schema upgrades](../README.md#native-schema-upgrades). The hook
   requires live proof that all Server replicas are stopped.
4. Restart every replica on the same new image and verify readiness and
   reported version 3.30.0. Turn `native.schemaUpgrade.enabled` off again in
   your next upgrade.

The step adds the `dw_workflow_tasks_run_fence` index on `workflow_tasks`
on every backend and, on MySQL and MariaDB, replaces the checkpoint catalog
function. It rewrites no rows. The index build takes longer the more
`workflow_tasks` rows the database holds. For a large database, raise
`native.schemaUpgrade.activeDeadlineSeconds` (default 1800) and the
`helm upgrade --timeout` to match.

On a binlogged MySQL or MariaDB writer, or when an administrator installed
the checkpoint code from `schema-checkpoint-ddl`, the application account can
lack the privileges to create the new function. If `schema-upgrade` reports
`native_child_checkpoint_trigger_privilege_required`, use the manual path and
keep every Server stopped. Run `schema-checkpoint-ddl` from the 3.30.0 image
with the application `DB_*` settings, have your database administrator apply
its output on the writer, then rerun `schema-upgrade`. On MySQL and MariaDB,
pods refuse with `native_schema_upgrade_incomplete` until the upgrade
finishes. Run `schema-upgrade` again to resume an interrupted one.

To return to chart 5.6.x after the schema step, restore the pre-upgrade
backup before starting Server 3.29.0. Workflows recorded after the upgrade
are not in that backup.

Before starting runs with `timeout_cleanup_seconds`, upgrade every worker on
the task queue to an SDK that supports timeout cleanup. See the Server
release notes for the SDK versions.

### Chart 5.6.0 / Server 3.29.0 (native)

Chart 5.6.0 selects [native Server 3.29.0](../../../../docs/releases/3.29.0.md).
It crosses Server 3.28.0 and 3.29.0, neither of which changes the database
schema, the worker protocol version or the chart's values. Upgrade from chart
5.5.x with the usual Helm rollout. Signed task offers (3.28.0) stay off unless
`DW_TASK_DELIVERY_SEAL_KEYS` is set. To enable them, add it to
`server.extraEnv` from a Kubernetes Secret (`valueFrom.secretKeyRef`), not to
the `config.extraEnv` ConfigMap. Only 3.29.0 pods apply the one-lease-per-run
check, so finish the rollout before you rely on it.

### Chart 5.5.0 / Server 3.27.0 (native)

Chart 5.5.0 selects [native Server 3.27.0](../../../../docs/releases/3.27.0.md).
It crosses Server 3.23.0 through 3.27.0, none of which changes the database
schema or the chart's values. Upgrade from chart 5.4.x with the usual Helm
rollout. Before enabling the new workflow features, read each release's notes:
grouped condition waits (3.24.0), continue-as-new onto the promoted build
(3.25.0) and ordered timed conditions (3.27.0) need upgraded workers, and
ordered wait authoring stays off until every Server process sharing the
database runs 3.27.0.

### Chart 5.4.1 / Server 3.22.2 (native)

Chart 5.4.1 selects [native Server 3.22.2](../../../../docs/releases/3.22.2.md).
Upgrade from chart 5.4.0 with the usual Helm rollout. For an older
installation, check the database preparation and schema guidance below.

### Chart 5.4.0 / Server 3.22.1 (native)

Chart 5.4.0 selects [native Server 3.22.1](../../../../docs/releases/3.22.1.md).
Check the Server release notes for any schema boundaries between your
installed version and 3.22.1. For an older schema, stop the Server replicas,
disable autoscaling, back up the database, and follow the
[schema upgrade procedure](../README.md#native-schema-upgrades). When the
writer requires separate checkpoint DDL, keep the Server stopped until the
database administrator applies it and the scoped upgrade command succeeds.
To return to the earlier Server after the schema changes, restore its
pre-upgrade database backup before starting it.

For a new native install using a binlogged MySQL or MariaDB instance, follow
the [database preparation procedure](https://github.com/durable-workflow/server/blob/3.75.1/k8s/helm/durable-workflow/README.md#mysql-or-mariadb-with-binary-logging).

### Chart 5.3.0 / Server 3.17.1 (native)

The PHP workloads now mount their runtime files when their read-only root
filesystem setting is enabled. See [Read-only root filesystems](../README.md#read-only-root-filesystems)
for the supported settings in both runtimes. This chart still uses Server 3.17.1
and can be upgraded or rolled back with ordinary Helm commands.

### Chart 5.2.0 / Server 3.17.1 (native)

The native schema-upgrade hook can use an existing Secret through
`native.schemaUpgrade.existingSecret`. The Server Deployment uses
`externalDatabase`. On an initialized database, grant the runtime account
data access and reserve schema ownership or DDL privileges for the upgrade
account. See [Separate database accounts](../README.md#separate-database-accounts)
for the grants and keys. Leaving the new option empty preserves the shared
account. The default Server image and database schema stay the same.

### Chart 5.1.1 / Server 3.17.1 (native)

Chart 5.1.1 selects [native Server 3.17.1](../../../../docs/releases/3.17.1.md).
Run history can wait for a committed event when the caller sends
`wait_new_event=1`. The chart's values, database schema, and wire protocols
are unchanged. Upgrade or roll back between Chart 5.1.0 and 5.1.1 with
ordinary Helm commands. Follow the Chart 5.0.0 notes below when crossing
the Server 3.16.0 schema boundary.

### Chart 5.1.0 / Server 3.17.0 (native)

A drop-in upgrade from Chart 5.0.0. The chart selects native Server 3.17.0 and
keeps every value; Chart 5.0.x values files work unchanged. Server 3.17.0 has no
schema change, so there is no `schema-upgrade` step from 3.16.x and the default
`RollingUpdate` replaces pods in place. Rolling back to Chart 5.0.0 is an
ordinary Helm rollback. From Chart 4.x (Server 3.15.x or earlier), first follow
the Chart 5.0.0 notes below: the 3.16.0 schema step is still required.

Behavior changes to review (details in
[Server 3.17.0](../../../../docs/releases/3.17.0.md)):

- Response compression is on by default. JSON answers of 1024 bytes or more
  are gzip- or deflate-encoded when the client's `Accept-Encoding` allows it,
  with `Vary: Accept-Encoding` set, and cluster info advertises
  `response_compression: ["gzip", "deflate"]`.
- `DW_COMPRESSION_ENABLED` is now honoured instead of ignored. Set
  `config.extraEnv.DW_COMPRESSION_ENABLED: "false"` to turn compression off,
  for example when an ingress or proxy already compresses.
- Workers can send the opt-in `X-Durable-Workflow-Server-Capabilities-Digest`
  header to stop receiving the ~17 KB `server_capabilities` object in every
  answer. Workers that don't send it get the same bytes as before.

Worker protocol 1.20 and control plane version 2 are unchanged.

### Chart 5.0.0 / Server 3.16.0 (native)

**Every backend needs an explicit native schema upgrade from 3.15.x.** Chart
5.0.0 selects native Server 3.16.0 and retains the existing values and resource
contract; Chart 4.x values files work unchanged. The chart major advances
because changing its default image requires operator action on every backend
under this guide's existing semver rule, as for Chart 4.0.0. An explicit
`image.tag` or `image.digest` override must select the intended qualified image
too. The PHP Server remains 2.11.8.

| Backend | Schema step |
| --- | --- |
| SQLite | 16 to 17 |
| PostgreSQL | 17 to 18 |
| MariaDB | 17 to 18 |
| MySQL | 18 to 19 |

1. Stop every Server replica sharing the database, including replicas outside
   this Helm release. Keep the database running.
2. Back up the database and every external payload root.
3. Run the new image's `schema-upgrade` once through the opt-in upgrade hook or
   manual Job in [Native schema upgrades](../README.md#native-schema-upgrades).
   The hook requires live proof that all Server replicas are stopped.
4. Restart every replica on the same new image and verify readiness, reported
   version 3.16.0 and worker registration.

The step adds three native-only indexes and rewrites no rows:
`workflow_runs (status, cancellation_deadline_at)`,
`activity_executions (status)` and
`workflow_run_summaries (namespace, closed_at, id)`. Native's scheduler,
repair and retention passes seek them instead of reading every retained run;
idle CPU at 100,000 retained runs on a 1 vCPU Dev cell drops from 38.8% to
3.3%. Do not create these indexes by hand beforehand: a same-named index the
step did not create is refused.

**Build time.** It grows with retained runs, roughly 30 seconds per million.
Measured at 1,000,000 retained runs on 2 CPUs: MySQL 8.0 about 25 s and
MariaDB 10.11 about 20 s, both built online without blocking writes; PostgreSQL
17 about 5 s in one transaction, during which writes to the indexed tables wait
until it commits and reads are unaffected. Very small cells are slower per row
(11.8 s at 100,000 runs on the 1 vCPU Dev cell). For a large MySQL database,
raise `helm upgrade --timeout` above the 10 minutes in the
[universal procedure](#universal-upgrade-procedure); the hook Job allows
`native.schemaUpgrade.activeDeadlineSeconds: 1800`. Takeover of a PHP-schema
database now builds these indexes too.

**Interruption.** If `schema-upgrade` is interrupted, run it again to resume.
On MySQL, if the upgrade client died while an index was building, the database
keeps running that `CREATE INDEX` and its session keeps holding the upgrade
lock: wait for it to finish, or `KILL` the query (see `SHOW PROCESSLIST`),
before re-running. Otherwise the re-run waits 60 seconds and refuses with
`native_initialization_busy`.

Startup does not upgrade an older schema automatically. If the step is skipped,
a 3.16.0 pod on the older schema refuses with `native_schema_upgrade_required`
and stays unready; with the default `RollingUpdate` (`maxUnavailable: 0`) the
existing pods keep serving and `--atomic` rolls the release back. Until
`schema-upgrade` has run, rolling back to Chart 4.1.0 is an ordinary Helm
rollback. From Chart 3.x (Server 3.13.x or earlier), the same command also
applies the 3.14.0 step described under Chart 4.0.0 below.

**Rollback** after `schema-upgrade` requires restoring the pre-upgrade database
and payload storage backup: a 3.15.x binary does not ignore the new indexes, it
refuses the upgraded database with `native_schema_newer_than_binary`. Work
recorded after the upgrade is not in that backup and is lost. Do not run 3.15.x
and 3.16.0 replicas against one database.

Details are in [Server 3.16.0](../../../../docs/releases/3.16.0.md). Worker
protocol 1.20 and control plane version 2 are unchanged; there are no API or
behavior changes beyond the schema step.

### Chart 4.1.0 / Server 3.15.0 (native)

A drop-in upgrade from Chart 4.0.0. The chart selects native Server 3.15.0 and
keeps every value; Chart 4.0.x values files work unchanged. Server 3.15.0 has no
schema change, so there is no `schema-upgrade` step from 3.14.x and the default
`RollingUpdate` replaces pods in place. Rolling back to Chart 4.0.0 is an
ordinary Helm rollback. From Chart 3.x (Server 3.13.x or earlier), first follow
the Chart 4.0.0 notes below: the 3.14.0 schema step is still required.

Behavior changes to review (details in
[Server 3.15.0](../../../../docs/releases/3.15.0.md)):

- An HTTP signal or signal-with-start whose `request_id` starts with
  `workflow-signal:` is refused with `422 request_id_reserved`. The prefix is
  reserved for signals sent by workflow code.
- A worker holding a workflow task can signal any workflow in its namespace
  through the new `signal_external_workflow` command, without the operator or
  admin role an HTTP signal needs. Keep a workflow other workflows' code must
  not signal in a separate namespace.
- `POST /api/workflows/{id}/signal-with-start/{name}` starts or reuses a run
  and admits a signal atomically (`capabilities.signal_with_start`).
- Failed-run redrive follows Workflow 2.33.0's rules: runs whose failed
  activity exhausted its retries can now be redriven, and other refusals carry
  Core's reasons.

Worker protocol 1.20 and control plane version 2 are unchanged.

### Chart 4.0.0 / Server 3.14.0 (native)

**Every backend needs an explicit native schema upgrade from 3.13.x.** Chart
4.0.0 selects native Server 3.14.0 and retains the existing values and resource
contract; Chart 3.x values files work unchanged. The chart major advances
because changing its default image requires operator action on every backend
under this guide's existing semver rule, as for Chart 2.0.0 and 3.0.0. An
explicit `image.tag` or `image.digest` override must select the intended
qualified image too. The PHP Server remains 2.11.8.

| Backend | Schema step |
| --- | --- |
| SQLite | 15 to 16 |
| PostgreSQL | 16 to 17 |
| MariaDB | 16 to 17 |
| MySQL | 17 to 18 |

1. Stop every Server replica sharing the database, including replicas outside
   this Helm release. Keep the database running.
2. Back up the database and every external payload root.
3. Run the new image's `schema-upgrade` once through the opt-in upgrade hook or
   manual Job in [Native schema upgrades](../README.md#native-schema-upgrades).
   The hook requires live proof that all Server replicas are stopped.
4. Restart every replica on the same new image and verify readiness, reported
   version 3.14.0 and worker registration.

Startup does not upgrade an older schema automatically. If the step is skipped,
a 3.14.0 pod on the older schema refuses with `native_schema_upgrade_required`
and stays unready; with the default `RollingUpdate` (`maxUnavailable: 0`) the
existing pods keep serving and `--atomic` rolls the release back. Until
`schema-upgrade` has run, rolling back to Chart 3.1.0 is an ordinary Helm
rollback. From 3.11.x or earlier, the same command also applies the intervening
steps below. MySQL and MariaDB can resume an interrupted upgrade; SQLite and
PostgreSQL apply their step transactionally. After `schema-upgrade`, rolling
back requires restoring the pre-upgrade database and payload storage backup: a
3.13.x binary does not ignore the new table, it refuses the upgraded database
with `native_schema_newer_than_binary`. Work recorded after the upgrade is not in
that backup. Do not run 3.13.x and 3.14.0 replicas against one database.

The step creates the empty `dw_child_supervisions` table, which lets a run that
continues as new hand its open children to the continued run; the chain's final
run applies their parent-close policies. Chains continued before the upgrade
keep the earlier behavior.

Behavior changes to review (details in
[Server 3.14.0](../../../../docs/releases/3.14.0.md)):

- A standalone activity start for an id that is still running returns a typed
  `409 activity_already_started` instead of `422`; send
  `duplicate_policy: "use-existing"` to get the running activity back.
- Queries on failed, cancelled and terminated runs are answered; pruned or
  missing history returns `409 query_history_unavailable`.
- On MariaDB, completions up to the 32 MiB cap now record under the default
  16 MiB `max_allowed_packet`; Chart 3.1.0's 64 MiB advice is no longer needed.
- `GET /metrics` serves a Prometheus scrape for autoscalers behind a new
  `metrics` role. The chart has no first-class value for it yet; set
  `DW_METRICS_TOKEN` through `auth.extra` or `auth.existingSecret`, and see
  `k8s/helm/examples/autoscaling/`.
- Worker build and task queue retirement are guarded by a live inventory, and
  `DW_WORKER_LONG_POLL_MAX_CONCURRENT`, `DW_QUERY_TASK_POLL_MAX_CONCURRENT` and
  `DW_WORKER_LONG_POLL_RESERVED_HTTP_WORKERS` are honored when set.

Worker protocol 1.20 and control plane version 2 are unchanged.

### Chart 3.1.0 / Server 3.13.0 (native)

A drop-in upgrade from Chart 3.0.0. The chart selects native Server 3.13.0 and
keeps every value; Chart 3.0.x values files work unchanged. Server 3.13.0 has no
schema change, so there is no `schema-upgrade` step and the default
`RollingUpdate` replaces pods in place. Rolling back to Chart 3.0.0 is an
ordinary Helm rollback.

Behavior changes to review (details in
[Server 3.13.0](../../../../docs/releases/3.13.0.md)):

- When `DW_V2_LIMIT_HISTORY_TRANSACTION_BYTES` is unset, the per-transaction
  history budget defaults to four times the completion cap, so fan-outs within
  the documented 32 MiB completion size complete. On MariaDB, completions over
  about 16 MiB also need `max_allowed_packet` of at least 64 MiB.
- Stale worker registrations expire after `DW_WORKER_REGISTRATION_RETENTION_SECONDS`
  (default 24 hours), and `GET /api/workers` is paged at 100.
- Schedule occurrences start runs under deterministic ids.
- Storage permission failures return `external_payload_storage_access_denied`
  (424, not retryable).
- Over-long failure classes and operation names are refused with `422`.

### Chart 3.0.0 / Server 3.12.0 (native)

**Every backend needs an explicit native schema upgrade from 3.11.x.** Chart
3.0.0 selects native Server 3.12.0 and retains the existing values and resource
contract; Chart 2.x values files work unchanged. The chart major advances
because changing its default image requires operator action on every backend
under this guide's existing semver rule. An explicit `image.tag` or
`image.digest` override must select the intended qualified image too. The PHP
Server remains 2.11.8.

| Backend | Schema step |
| --- | --- |
| SQLite | 14 to 15 |
| PostgreSQL | 15 to 16 |
| MariaDB | 15 to 16 |
| MySQL | 16 to 17 |

1. Stop every Server replica sharing the database, including replicas outside
   this Helm release. Keep the database running.
2. Back up the database and every external payload root, including roots no
   longer selected for new uploads.
3. Run the new image's `schema-upgrade` once through the opt-in upgrade hook or
   manual Job in [Native schema upgrades](../README.md#native-schema-upgrades).
   The hook requires live proof that all Server replicas are stopped.
4. Restart every replica on the same new image and verify readiness, reported
   version 3.12.0 and worker registration.

Startup does not upgrade an older schema automatically. If the step is skipped,
a 3.12.0 pod on the older schema refuses with `native_schema_upgrade_required`
and stays unready; with the default `RollingUpdate` (`maxUnavailable: 0`) the
existing pods keep serving and `--atomic` rolls the release back. Until
`schema-upgrade` has run, rolling back to Chart 2.1.0 is an ordinary Helm
rollback. From 3.9.x or earlier, the same command also applies the intervening
steps below; 3.10.x and 3.11.x share one schema. MySQL and MariaDB can resume
an interrupted upgrade; SQLite and PostgreSQL apply their step transactionally.
After `schema-upgrade`, rolling back requires restoring the pre-upgrade
database and payload storage backup: an older binary, including 3.11.x, refuses
the upgraded database with `native_schema_newer_than_binary`. Objects written
and policy changes made after the upgrade are not in that backup.

The step adds a nullable payload storage binding and a namespace storage
generation without rewriting existing rows. Each native local external payload
now keeps the root it was admitted under, so reads, retention pruning,
abandoned-upload cleanup and namespace deletion still reach objects after a
namespace storage policy is disabled or moved. Keep every retained root mounted
on the Server pods (`native.storage.existingClaim`, or `server.extraVolumes`
and `server.extraVolumeMounts` for roots outside `/app/storage`) until its
objects and committed deletion records are reclaimed. A missing or substituted
root returns `external_payload_storage_binding_unavailable` (HTTP 409); the
runtime does not recreate an empty root. Objects already stranded by a policy
change under 3.11.x or earlier need the explicit-location repair in
[Objects written before the upgrade](../../../../docs/releases/3.12.0.md#objects-written-before-the-upgrade).

Server 3.12.0 also adds the read-only open-run version usage query, discovered
only through `capabilities.workflow_version_usage: true`. Worker protocol 1.20,
control plane version 2 and the 3.11.0 redrive rules are unchanged. This chart
does not establish CLI, Waterline or Cloud adoption, and does not resolve
Server #980 or #1204.

See [Server 3.12.0 release notes](../../../../docs/releases/3.12.0.md).

### Chart 2.1.0 / Server 3.11.0 (native)

Chart 2.1.0 selects native Server 3.11.0. From 3.10.x, no schema step is
required. The values and resource contracts remain compatible. Back up the
database and external payload storage under your recovery procedure, pin the
new image and update API replicas consistently before relying on the expanded
redrive eligibility. Verify readiness, reported version and worker registration.
An explicit `image.tag` or `image.digest` override must select the intended
qualified image too. PHP Server remains frozen at 2.11.8.

From 3.9.x or earlier, apply the intervening explicit schema steps below.
Those upgrades still require stopping all replicas sharing the database,
backing up database and storage, running `schema-upgrade` once and restoring
the pre-upgrade backup before rollback to the earlier schema. Server 3.11.0
retains schema versions SQLite 14, PostgreSQL and MariaDB 15, and MySQL 16.

A failed run can reuse an exact ordered plain `TimerScheduled` / `TimerFired`
pair before its failed activity. The successor records both events under one
new shared timer ID without creating a timer row or task or waiting again.
The immediate predecessor supplies lineage, while the original event supplies
the replay clock. Reused activities, markers and fired timers retain fractional
precision. The initial replay anchor retains the persisted source run start.
Repeated redrives preserve existing reuse timestamp strings. Fractions already
omitted by an earlier producer cannot be reconstructed. Deadline formatting
and the original source history remain unchanged.

Incomplete or mismatched pairs and non-plain timers remain refused under the
[Server 3.11.0 eligibility rules](../../../../docs/releases/3.11.0.md).
Worker protocol 1.20 and control plane version 2 are unchanged. The published
PHP, Python and Rust cold-process replay evidence remains separately
attributable under [Server #980](https://github.com/durable-workflow/server/issues/980).
This chart does not establish Cloud adoption or resolve the separate MariaDB
registration-timeout investigation in Server #1204.

### Chart 2.0.0 / Server 3.10.0 (native)

**Every backend needs an explicit native schema upgrade from 3.9.x.** Chart
2.0.0 selects native Server 3.10.0 and retains the existing values and resource
contract. The chart major advances because changing its default image requires
operator action on every backend under this guide's existing semver rule.
An explicit `image.tag` or `image.digest` override must select the
intended qualified image too. The PHP Server remains 2.11.8.

| Backend | Schema step |
| --- | --- |
| SQLite | 13 to 14 |
| PostgreSQL | 14 to 15 |
| MariaDB | 14 to 15 |
| MySQL | 15 to 16 |

1. Stop every Server replica sharing the database, including replicas outside
   this Helm release. Keep the database running.
2. Back up the database and external payload storage.
3. Run the new image's `schema-upgrade` once through the opt-in upgrade hook or
   manual Job in [Native schema upgrades](../README.md#native-schema-upgrades).
   The hook requires live proof that all Server replicas are stopped.
4. Restart every replica on the same new image and verify readiness, reported
   version 3.10.0 and worker registration.

Startup does not upgrade an older schema automatically. Earlier releases also
apply the intervening steps. MySQL and MariaDB can resume an interrupted
upgrade; SQLite and PostgreSQL apply their step transactionally. Rolling back
to an older image requires restoring the pre-upgrade database and storage
backup. Do not start an older binary against the upgraded database.

The new nullable schedule column is not backfilled from legacy action arrays.
Existing schedules return unavailable dispatch authority until an owning
transition records a valid summary. A known last dispatch outcome, current
buffered-action count and latest workflow execution status are separate facts.
A Started dispatch can point to a workflow that later Failed. Summary support
requires a complete valid v1 field; a version string or empty list is not proof.

Worker protocol 1.20, control plane version 2, command-key receipts and encoded
completion limits remain unchanged. Installed client and Waterline acceptance
are separate. This release grants no new upload or Cloud adoption authority;
MariaDB held-poll reliability work in #1204 remains open.

See [Server 3.10.0 release notes](../../../../docs/releases/3.10.0.md).

### Chart 1.7.1 / Server 3.9.2 (native)

Chart 1.7.1 selects the native Server 3.9.2 corrective image. From Server
3.9.0 or 3.9.1, no schema step is required: back up the database and external
payload storage, stop the Server replicas, apply the new chart/image and
verify readiness, reported version and worker registration. An explicit
`image.tag` or `image.digest` override must select the intended qualified image too.

From 3.8.x or earlier, follow the schema-upgrade procedure below using the
3.9.2 image. The backend versions and restore-required rollback boundary are
unchanged. A rollback to 3.9.1 uses the same schema but restores its Unicode-key
and receipt-metadata defects and removes the observation-owner hardening.

Server 3.9.2 accepts the existing 255-Unicode-code-point command-key boundary
for multibyte keys. Fresh keyed signal/accepted-update receipts echo the literal
`request_id` with `retained:false` and `intent_verified:true`; retained receipts
echo their key while preserving original identities and legacy unverified
intent. The body key remains distinct from the tracing header. Conflicts and
ambiguous identity matches still refuse without writes.

An enabled storage-admission observation must belong to root or the effective
Server UID. Check the actual container mapping before rollout. Trusted parent
directories remain an operator requirement; the runtime does not validate
ancestors. This patch adds no draining-upload allowance or Cloud adoption.
The encoded completion budget and bounded refusal delivery are unchanged.
Installed client/physical upgrade acceptance under shared #216 and #228 stays
separate. The MariaDB reliability investigation #1204 remains open.

See [Server 3.9.2 release notes](../../../../docs/releases/3.9.2.md).

### Chart 1.7.0 / Server 3.9.1 (native)

**From 3.8.x or earlier, every backend needs an explicit native schema upgrade.** Server 3.9.1 includes
one native-only table, `dw_command_intents`, created empty. It rewrites no
existing rows. From 3.9.0, there is no additional schema step:

| Backend | Schema |
| --- | --- |
| SQLite | 12 to 13 |
| PostgreSQL | 13 to 14 |
| MariaDB | 13 to 14 |
| MySQL | 14 to 15 |

1. Scale the Server to zero, including every replica sharing the database.
2. Back up the database and external payload storage.
3. Run `helm upgrade` with `native.schemaUpgrade.enabled=true` (or the manual
   schema-upgrade Job in the chart README) so the 3.9.1 image runs
   `schema-upgrade` once.
4. Scale every Server back up on 3.9.1 and confirm readiness and worker
   registration.

Rolling back to 3.8.x requires restoring the backup taken in step 2: 3.8.0
refuses the upgraded database with `native_schema_newer_than_binary`.
Started on the earlier schema, 3.9.1 refuses with
`native_schema_upgrade_required`. On MySQL and MariaDB an interrupted
upgrade resumes when `schema-upgrade` is run again; SQLite and PostgreSQL
upgrade in one transaction.

From an earlier release, the same command applies every earlier step. On
MySQL from Server 3.6.x or earlier this includes the Chart 1.5.0 JSON rebuild
below, with its downtime of about 2 minutes per million history rows.

**Behavior changes:**

- A signal or update `request_id` is a durable command key. The same key
  with different input returns `409 request_id_conflict` with zero writes.
  Do not retry that 409 unchanged. Use the original input to recover the
  receipt, or a new key for a new command. This differs from PHP 2.x.
- Compatible receipts retained from before intent recording return their original
  identities with `retained: true` and `intent_verified: false`. A changed
  explicit run target or name refuses; ambiguous raw/hashed identities and
  collation-only matches return nonretryable `409 request_id_ambiguous` with
  zero writes.
- Completion discovery exposes `limits.max_workflow_task_completion_bytes`
  (default 33,554,432 encoded JSON request bytes) for workflow-task and activity
  continuation completion. The per-value limit is unchanged. Oversized uploads
  use a bounded discard (64 MiB/two seconds) before typed 413 delivery; uploads
  beyond either bound can still get a transport error. This grants no new
  continuation command upload authority. See
  [shared #228](https://github.com/durable-workflow/.github/issues/228) for
  installed SDK within/over-cap worker qualification.
- A run's own complete, fail or continue-as-new now cancels its open
  activities and timers before its terminal event. A workflow that needs a
  select loser's effect must await it before returning. Workers must handle
  final `run_closed` refusals; sdk-php 3.17.0, sdk-python 2.17.0 and sdk-rust
  4.15.0 include the matching replay handling.
- Commands with names longer than their database columns now get a typed
  `422` before any write, including on SQLite, which previously stored them.

Native also honors `DW_STORAGE_ADMISSION_FILE`,
`DW_STORAGE_ADMISSION_SOURCE` and `DW_STORAGE_ADMISSION_MAX_AGE_SECONDS` when
configured. Draining refuses new work while existing leases can finish;
fenced or unavailable observations permit only reads. Completion uploads
during draining remain unavailable, so workers hold their results and retry
after pressure clears. See the
[storage-admission contract](../../../../docs/storage-admission.md#native-server)
and [Server 3.9.1 release notes](../../../../docs/releases/3.9.1.md).

### Chart 1.6.0 / Server 3.8.0 (native)

**Every backend needs an explicit native schema upgrade.** Server 3.8.0 adds
one native-only table, `dw_task_queue_pauses`, created empty: SQLite 11 to
12, PostgreSQL 12 to 13, MariaDB 12 to 13 and MySQL 13 to 14. The step
rewrites no rows and takes seconds. Started on the earlier schema, 3.8.0
refuses with `native_schema_upgrade_required`.

1. Scale the Server to zero.
2. Back up the database.
3. Run `helm upgrade` with `native.schemaUpgrade.enabled=true` (or the manual
   schema-upgrade Job in the chart README) so the 3.8.0 image runs
   `schema-upgrade` once.
4. Scale the Server back up.

Rolling back to 3.7.x requires restoring the backup taken in step 2: 3.7.0
refuses the upgraded database with `native_schema_newer_than_binary`.

From an earlier release, the 3.8.0 image's `schema-upgrade` applies every
earlier step in the same run. On MySQL from Server 3.5.x or 3.6.x that
includes the Chart 1.5.0 JSON rebuild below, with its downtime of about 2
minutes per million history rows.

**MySQL prepared statements.** Each MySQL, MariaDB and PostgreSQL pool
connection now caches up to 200 prepared statements. A native node has 4 pool
connections, so on MySQL keep `replicas × 4 × 200` plus other clients'
statements within `max_prepared_stmt_count` (default 16382, about 20 nodes),
or lower the cache with `DW_NATIVE_DB_STATEMENT_CACHE_CAPACITY` (0 to 4095)
in `config.extraEnv`.
See the [3.8.0 release notes](https://github.com/durable-workflow/server/releases/tag/3.8.0).

### Chart 1.5.0 / Server 3.7.0 (native)

**MySQL only: this upgrade needs an explicit native schema upgrade, 12 to 13.**
Server 3.7.0 stores MySQL JSON documents as exact text: its 75 `json` columns in
36 tables become `LONGTEXT` (`utf8mb4_bin`) with an enforced `json_valid`
check, one `ALTER TABLE` per table. The Server is down for the whole upgrade:
measured at about 2 minutes per million history rows (MySQL 8.0, 2 CPUs,
default buffer pool). A resumed upgrade continues table by table.

1. Scale the Server to zero.
2. Back up the database.
3. Run `helm upgrade` with `native.schemaUpgrade.enabled=true` (or the manual
   schema-upgrade Job in the chart README) so the 3.7.0 image runs
   `schema-upgrade` once.
4. Scale the Server back up.

Rolling back to 3.6.0 on MySQL requires restoring the backup taken in step 2.

**MariaDB, PostgreSQL and SQLite: no schema change.** MariaDB stays at 12 with
an unchanged checksum and PostgreSQL at 12, so `helm upgrade` only replaces the
image, and rolling back to 3.6.0 is an image change. From Server 3.4.x or
earlier, apply the Chart 1.3.0 schema upgrade below first. See the
[3.7.0 release notes](https://github.com/durable-workflow/server/releases/tag/3.7.0).

### Chart 1.4.0 / Server 3.6.0 (native)

No schema upgrade from Server 3.5.0: MySQL, MariaDB and PostgreSQL stay at
native schema 12, so `helm upgrade` only replaces the image, and rolling back
to 3.5.0 is an image change. From Server 3.4.x or earlier, apply the schema
upgrade in the Chart 1.3.0 notes below first. Server 3.6.0's runtime base
fixes CVE-2026-109518. See the
[3.6.0 release notes](https://github.com/durable-workflow/server/releases/tag/3.6.0).

### Chart 1.3.0 / Server 3.5.0 (native)

**This upgrade needs an explicit native schema upgrade.** Server 3.5.0 adds one
native-only table, so MySQL, MariaDB and PostgreSQL move from native schema 11
to 12. The upgrade creates the table and its index and rewrites no rows. A
3.5.0 server refuses a schema-11 database with `native_schema_upgrade_required`.

1. Scale the Server to zero.
2. Back up the database.
3. Run `helm upgrade` with `native.schemaUpgrade.enabled=true` (or the manual
   schema-upgrade Job in the chart README) so the 3.5.0 image runs
   `schema-upgrade` once.
4. Scale the Server back up.

From Server 3.2.x or earlier, the same command also applies the earlier steps;
see Chart 1.1.0 below for those versions' notes. Rolling back to 3.4.x requires
restoring the backup taken in step 2. See the
[3.5.0 release notes](https://github.com/durable-workflow/server/releases/tag/3.5.0).

### Chart 1.2.0 / Server 3.4.0 (native)

No schema upgrade from Server 3.3.x: MySQL, MariaDB and PostgreSQL stay at
native schema 11, so a plain `helm upgrade` is enough. From Server 3.2.x or
earlier, follow the Chart 1.1.0 / Server 3.3.2 steps below first (backup and
explicit `schema-upgrade`).

* The default image is native Server 3.4.0, which adds opt-in
  activity/workflow continuations. Existing workers are unaffected. See the
  [3.4.0 release notes](https://github.com/durable-workflow/server/releases/tag/3.4.0).

* Native server pods now run a `preStop` hook that sleeps
  `native.preStopSleepSeconds` (default 5) before `SIGTERM`, so Services stop
  routing to a terminating pod before its listener closes (server#608). Set
  it to `0` to remove the hook.
* `native.terminationGracePeriodSeconds` now defaults to 70 (was 65), so a
  60-second worker poll still drains after the sleep. If you set the grace
  period yourself, keep it above `preStopSleepSeconds` plus any
  `DW_WORKER_POLL_TIMEOUT`; the chart refuses a smaller value at render time.

### Chart 1.1.0 / Server 3.3.2 (native)

The default image changes from native Server 3.0.5 to 3.3.2
(`image.tag: "3.3.2"`), so the rendered Deployment runs the new image. If your
values pin `image.tag` or `image.digest`, change it to 3.3.2 yourself. No
template, values contract or values schema changes. The chart moves a minor
version because the Server crosses three minor releases (3.1, 3.2 and 3.3), and
**this upgrade changes the native database schema**.

#### Schema upgrade: 8 → 11

| Server | Native schema (MySQL, MariaDB, PostgreSQL) |
| --- | --- |
| 3.0.x (chart 1.0.0 to 1.0.3) | 8 |
| 3.1.0 | 8 |
| 3.2.0 | 10 |
| 3.3.0, 3.3.1, 3.3.2 | 11 |

A Server never upgrades its schema at startup. Server 3.3.2 started on a
version 8 database refuses with `native_schema_upgrade_required`, so changing
the image alone leaves the new pods unable to start. The 3.3.2 image's
`schema-upgrade` command upgrades a version 8 database directly to version 11.
It runs the version 9, 10 and 11 steps in order: a `ready_origin_at` column on
`workflow_tasks` (9), indexes on `dw_query_cache` and `dw_poll_receipts` (10),
and the scoped dispatch index on `workflow_tasks` (11). The chart doesn't run
on SQLite, so the SQLite notes in the Server releases don't apply.

To upgrade from chart 1.0.x:

1. With the chart version you run now, scale the Server to zero with
   autoscaling off, and wait for its pods to exit:

   ```bash
   helm upgrade durable-workflow <chart> --version <current 1.0.x> \
     -f my-values.yaml \
     --set server.replicaCount=0 --set server.autoscaling.enabled=false --wait
   ```
2. Back up the database with your usual procedure. This backup is the only
   way back to 3.0.x.
3. Upgrade to chart 1.1.0 with the schema-upgrade hook, your usual replica
   count and autoscaling still off:

   ```bash
   helm upgrade durable-workflow <chart> --version 1.1.0 \
     -f my-values.yaml \
     --set server.autoscaling.enabled=false \
     --set native.schemaUpgrade.enabled=true --wait --timeout 30m
   ```

   The `pre-upgrade` hook runs `schema-upgrade` once, before the new pods
   start. It renders only when Helm's `lookup` shows the live native
   Deployment at zero replicas with no autoscaler and no running server pod;
   otherwise the upgrade is refused (see
   [Native schema upgrades](../README.md#native-schema-upgrades)). Helm waits
   for the hook Job for at most `--timeout` (default 5m), and the Job itself
   stops after `native.schemaUpgrade.activeDeadlineSeconds` (default 1800).
   Raise both if the index builds on your database can take longer.
4. Check the hook Job's result, then turn `native.schemaUpgrade.enabled` off
   again, and autoscaling back on if you use it, in your next upgrade.

With Argo CD, Flux, `helm template` or any client that renders without the
cluster, the hook is refused; use the
[manual path](../README.md#manual-path-gitops-and-helm-template) with the
`docker.io/durableworkflow/server:3.3.2` image instead.

**PostgreSQL:** the version 11 step builds its index with a plain
`CREATE INDEX`, which blocks writes to `workflow_tasks` until the build
finishes; the version 10 indexes are plain `CREATE INDEX` as well. Every
Server is stopped during the upgrade anyway, so on a large `workflow_tasks`
table the build time adds to your downtime. Plan the window, and the timeouts
above, for it.

**MySQL and MariaDB:** DDL commits on its own there, so the upgrade marks the
database as upgrading until it finishes, and every node refuses it meanwhile
(`native_schema_upgrade_incomplete`). If an upgrade is interrupted, run
`schema-upgrade` again to resume it.

**Rollback needs the backup.** There is no schema downgrade. Once the database
is at version 11, a 3.0.x or 3.2.x Server refuses it with
`native_schema_newer_than_binary`, so a `helm rollback` to a chart 1.0.x
revision that starts Servers won't run. To go back to 3.0.x, restore the
backup taken in step 2, which discards everything written after it, and then
run chart 1.0.x.

The worker protocol stays at `1.20` and the control plane at version `2`.

#### Runtime changes from 3.0.5 to 3.3.2

Server 3.1.0
([release record](https://github.com/durable-workflow/server/blob/3.1.0/docs/releases/3.1.0.md)):

- Every worker-plane JSON answer carries `protocol_version` and
  `server_capabilities` in its body, so the published CLI's raw worker
  commands (for example `dw workflow-task:poll`) accept them. The activity
  heartbeat answer's `protocol_version` is now the Server's `1.20` instead of
  an echo of the worker's
  ([server#1001](https://github.com/durable-workflow/server/issues/1001)).
- `GET /api/cluster/info` serves `client_compatibility` and
  `supported_sdk_versions`, which the CLI's `server:info` and `doctor` read.
  Supported ranges: sdk-php `>=3.8.1,<4.0.0`, sdk-python `>=2.13.0,<3.0.0`,
  sdk-rust `>=4.10.3,<5.0.0`, cli `>=2.0.0,<3.0.0`
  ([server#1005](https://github.com/durable-workflow/server/issues/1005)).
- A `start_child_workflow` command may set `await: "started"`, so the parent
  gets a fresh workflow task with the child's committed identity while the
  child runs; the default `await: "result"` is unchanged. Advertised as
  `child_workflow_start_turn`
  ([server#966](https://github.com/durable-workflow/server/issues/966)).
- JSON doubles come back with the digits they were sent with, in memos,
  search attributes, heartbeat details and other JSON values
  ([server#1010](https://github.com/durable-workflow/server/issues/1010)).
  The 3.1.0 record lists MySQL `json` columns rounding doubles in history
  payloads as a known limitation
  ([server#1016](https://github.com/durable-workflow/server/issues/1016),
  still open).

Server 3.2.0 was published as an image without release notes. The change it
carries that this guide relies on is the move to native schema 10.

Server 3.3.0 ([release](https://github.com/durable-workflow/server/releases/tag/3.3.0)):

- An `open_condition_wait` command can opt in to one wall deadline for a
  condition-wait occurrence, so false wake-ups no longer restart its timeout.
  Advertised as `condition_wait_occurrence_deadline`. sdk-php 3.10.0 does not
  send the policy; SDK support ships in a later sdk-php release
  ([sdk-php#269](https://github.com/durable-workflow/sdk-php/issues/269)).
  The PHP Server does not support it.
- A non-waiting query poll that would find nothing is answered `empty` from
  one read snapshot, without the transition lock and without writing
  ([server#1057](https://github.com/durable-workflow/server/issues/1057)).
- Claims read candidates in bounded ranges through the new scoped dispatch
  index (MySQL, MariaDB and PostgreSQL) and try a fairness batch of 10 before
  the full 100-candidate page. The candidates and their order are unchanged
  ([server#1064](https://github.com/durable-workflow/server/issues/1064),
  [server#1065](https://github.com/durable-workflow/server/issues/1065),
  [server#1069](https://github.com/durable-workflow/server/issues/1069)).
- The first history page reuses the history total the claim already read
  ([server#1066](https://github.com/durable-workflow/server/issues/1066)).

Server 3.3.1 ([release](https://github.com/durable-workflow/server/releases/tag/3.3.1))
issues fewer database statements on workflow transitions, keeping the same
answers, transaction boundaries and lease authority
([server#1099](https://github.com/durable-workflow/server/pull/1099)).

Server 3.3.2 ([release](https://github.com/durable-workflow/server/releases/tag/3.3.2))
batches local activity execution, attempt and history records inside the
existing completion transaction
([server#1110](https://github.com/durable-workflow/server/pull/1110)), and
reads a workflow description through one consistent read-only snapshot
([server#1112](https://github.com/durable-workflow/server/pull/1112)).

No benchmark speedup or latency improvement is claimed for 3.3.1 or 3.3.2.
The 3.3.0 known limitation still applies: the MariaDB restart lane once failed
a cold-poll replay claim assertion after `SIGKILL` recovery, and the cause is
under investigation
([server#1096](https://github.com/durable-workflow/server/issues/1096)).

### Chart 1.0.3 / Server 3.0.5 (native)

The default image changes from native Server 3.0.4 to 3.0.5
(`image.tag: "3.0.5"`), so the rendered Deployment runs the new image. No
template, values contract or values schema changes, and the native schema is
unchanged (version 8), so an upgrade from chart 1.0.2, 1.0.1 or 1.0.0 needs no
schema-upgrade job.

Server 3.0.5 has two fixes:

- A schedule whose start always fails with a non-transient database error no
  longer stops every other due schedule, the repair pass and readiness. The
  failure is recorded on the schedule, which moves to its next occurrence;
  lock pressure and an unavailable database are still retried
  ([server#955](https://github.com/durable-workflow/server/issues/955)).
- A late or refused workflow-task report (`task_not_leased` or `run_closed`)
  is answered with the full not-recorded receipt: `recorded: false`, `task_id`,
  `workflow_task_attempt` and `run_id`
  ([server#994](https://github.com/durable-workflow/server/issues/994)). This
  is the Server side of the contract only. A worker treats the refusal as
  settled only if its SDK checks that receipt against the exact task, attempt
  and run it reported. Until an SDK release does that for a refusal, the
  worker's behavior on it is unchanged; for example, Rust SDK settlement of
  `run_closed` is not yet released
  ([sdk-rust#170](https://github.com/durable-workflow/sdk-rust/issues/170)).

See the [3.0.5 release](https://github.com/durable-workflow/server/releases/tag/3.0.5).

### Chart 1.0.2 / Server 3.0.4 (native)

The default image changes from native Server 3.0.2 to 3.0.4
(`image.tag: "3.0.4"`), so the rendered Deployment runs the new image. No
template, values contract or values schema changes, and the native schema is
unchanged (version 8), so an upgrade from chart 1.0.1 or 1.0.0 needs no
schema-upgrade job. Server 3.0.3 was stopped before it was published, so 3.0.4
follows 3.0.2 directly.

Server 3.0.4 fixes the known issue listed for 3.0.2 and 3.0.1
([server#979](https://github.com/durable-workflow/server/issues/979)): when a
namespace has external payload storage enabled, a signal whose arguments exceed
the storage threshold is now applied instead of leaving its run waiting, so
signal arguments no longer need to stay below the threshold. It also answers a
full query queue with HTTP 429 (`query_task_queue_full`), as the PHP Server
does ([server#975](https://github.com/durable-workflow/server/pull/975)), and
marks the history export of a run whose details retention cleanup pruned as
incomplete, instead of complete with no events
([server#977](https://github.com/durable-workflow/server/pull/977)). See the
[3.0.4 release](https://github.com/durable-workflow/server/releases/tag/3.0.4).

### Chart 1.0.1 / Server 3.0.2 (native)

The default image changes to native Server 3.0.2 (`image.tag: "3.0.2"`), so
the rendered Deployment runs the new image. No template, values contract or
values schema changes, and the native schema is unchanged (version 8), so an
upgrade from chart 1.0.0 needs no schema-upgrade job. Server 3.0.2 fixes
queries that stopped being answered after about 63 sequential queries, adds
the terminal failure to a failed run's describe, applies activity
cancellation policies on whole-run delivery, and adds the offline
`backup-hold release` and `backup-hold inspect` commands used during a
restore. See the
[3.0.2 release](https://github.com/durable-workflow/server/releases/tag/native-3.0.2).

Known issue in Server 3.0.2, also present in 3.0.1
([server#979](https://github.com/durable-workflow/server/issues/979), fixed in
3.0.3): when a namespace has external payload storage enabled, a signal whose
arguments exceed the storage threshold fails when it is applied and leaves its
run waiting. Until the chart moves to Server 3.0.3, keep signal arguments below
the threshold if your workflows send signals that large.

### Chart 1.0.0 / Server 3.0.1 (native)

The chart now runs the native 3.x Server by default. Native is one process
per pod: it creates its schema in an empty database, checks it on every start
and runs timers, repair, retention and schedules itself. Native mode renders
one server Deployment and no worker Deployment, scheduler CronJob, migration
Job or Redis wiring. PHP Server 2.x is frozen at 2.11.8, and the chart keeps
it available as `runtime: php` for existing installations.

New `runtime` value: `native`, `php`, or empty. Empty runs native on a new
install. On an upgrade it stays native only when the live server Deployment
carries the `workflows.durable-workflow.dev/runtime: native` annotation that
chart 1.x writes. Every release installed by chart 0.x runs PHP, so its first
upgrade to chart 1.x refuses to render until you choose. This also holds for
`helm upgrade --reuse-values`, which keeps the 0.x defaults. A client-side dry
run cannot read the live Deployment and refuses too. Use `--dry-run=server`
(Helm 3.13 or later) or set `runtime`.

**New installations.** Supply the database and a shared token
(`auth.authToken` or `DW_AUTH_TOKEN` in `auth.existingSecret`). Redis is not
needed. See the chart [README](../README.md).

**Existing PHP installations that stay on PHP.** Add these values before
upgrading the chart. Nothing else changes: PHP mode renders the same
resources as chart 0.3.9.

```yaml
runtime: php
image:
  tag: "2.11.8"   # or the 2.x release you run
```

The chart refuses a 3.x or `latest` tag in PHP mode, and a 2.x tag in native
mode. A digest pin is accepted in either mode, so pin a digest that matches
the runtime.

**Existing PHP installations that move to native.** Native takes over a PHP
database once, in place, through the backup-first
[native takeover runbook](../../../../docs/rust-server-upgrade-takeover.md).
Takeover ships in 3.0.x and is planned for deprecation in the 3.1.x line, so
move while running a 3.0.x native release. There is no PHP rollback after
the takeover: recovery restores the verified backup into a new database for
PHP. Native pods started on a PHP database refuse it and stay unready, so do
not set `runtime: native` before the takeover completes.

1. Upgrade to chart 1.x in PHP mode as above, with Server 2.5.14 or later
   (2.11.8 recommended), and confirm the release is healthy.
2. Stop every PHP role that can write and keep the chart from restarting
   them. Wait until no server, worker, scheduler or migration pod remains.

   ```bash
   helm upgrade durable-workflow <chart> -f my-values.yaml \
     --set runtime=php --set image.tag=2.11.8 \
     --set server.replicaCount=0 --set server.autoscaling.enabled=false \
     --set worker.replicaCount=0 --set worker.autoscaling.enabled=false \
     --set scheduler.enabled=false --set bootstrap.enabled=false --wait
   kubectl -n durable-workflow get pods
   ```
3. Follow the runbook's inspection, fingerprint, backup, restored-backup
   fingerprint and `upgrade-takeover` steps with one native image digest. Run
   each command as a one-off pod in the release namespace with the same
   `DB_*` settings, reading the password from the release's database Secret
   instead of a command line. For example:

   ```yaml
   apiVersion: batch/v1
   kind: Job
   metadata:
     name: native-upgrade-inspect
   spec:
     backoffLimit: 0
     template:
       spec:
         restartPolicy: Never
         securityContext: {runAsNonRoot: true, runAsUser: 1000}
         containers:
           - name: inspect
             image: docker.io/durableworkflow/server@sha256:<native index digest>
             args: ["upgrade-inspect"]
             envFrom:
               - configMapRef: {name: durable-workflow-config}
             env:
               - name: DB_USERNAME
                 valueFrom: {secretKeyRef: {name: durable-workflow-database, key: DB_USERNAME}}
               - name: DB_PASSWORD
                 valueFrom: {secretKeyRef: {name: durable-workflow-database, key: DB_PASSWORD}}
   ```

   Use your `externalDatabase.existingSecret` and its keys if you set one, and
   mount the database CA Secret when you use database TLS. The queue
   inspection and the takeover also need the `DW_RUST_UPGRADE_QUEUE_*`
   values the runbook lists, and the takeover needs
   `DW_UPGRADE_BACKUP_FINGERPRINT`.
4. Switch the release to native with the same image and restore the replica
   count. Set `auth.authToken` (or `DW_AUTH_TOKEN` in your existing Secret) and
   remove `auth.principalTokens` and `DW_PRINCIPAL_TOKENS`, which native
   refuses.

   ```bash
   helm upgrade durable-workflow <chart> -f my-values.yaml \
     --set runtime=native --set image.tag=3.0.1 \
     --set server.replicaCount=1 --wait
   ```

   More than one native replica needs `native.storage.existingClaim` on a
   ReadWriteMany volume.

   Helm removes the worker Deployment, scheduler CronJob, migration Job hook
   and Redis Secret and updates the server Deployment in place. PHP-only
   values such as `externalRedis`, `worker`, `scheduler` and `bootstrap` are
   ignored in native mode. Check `/api/ready` and run a workflow canary.

**GitOps.** Argo CD and other controllers that render with `helm template`
cannot see the live release, so an empty `runtime` always renders native for
them. Set `runtime` explicitly in GitOps values before you move to chart 1.x.

**Native settings.**
- A native install runs one replica by default. More than one replica, or
  autoscaling, needs `native.storage.existingClaim` on a ReadWriteMany
  volume, because payload objects are pod-local. The chart refuses it without
  one.
- `native.terminationGracePeriodSeconds` (default 65) outlasts the longest
  worker poll a client may request (60 seconds), so pods drain open polls on
  shutdown.
- Liveness is a TCP check on the `http` port (`native.livenessProbe`), because
  `/api/health` fails during a database outage. Readiness stays on
  `/api/ready`.
- `native.schemaUpgrade.enabled` runs the image's `schema-upgrade` command as
  an opt-in `pre-upgrade` hook during `helm upgrade` only, once live state
  proves every Server is stopped. GitOps and `helm template` users follow the
  manual path. See [Native schema upgrades](../README.md#native-schema-upgrades).
- The chart refuses SQLite in both runtimes.
- The chart refuses label and annotation values that set keys under
  `workflows.durable-workflow.dev/` or the `helm.sh/hook` keys, which it sets
  itself. Remove any such key from `commonAnnotations`, `commonLabels` or a
  role's `podAnnotations`/`podLabels` before upgrading. A user key that
  collides with another chart-set key is now dropped in favor of the chart's
  value instead of rendering twice.
- Native ignores `config.auth.backwardCompatible` and the metrics and
  application name settings, and accepts only the token auth driver.

### Chart 0.3.9 / Server 2.11.8

No change for existing installs: the default Server stays 2.11.8 and values
keep their shape. The chart now refuses, at render time, an `image.tag` of a
native 3.x Server: a 3.x version such as `3.0.0`, or the rolling tags `3`,
`3.0` and `latest`, which now point at native. This
chart's queue worker, scheduler and migration job need the PHP 2.x image, and
the native image would fail at runtime. For native 3.x, use
`docker-compose.published.yml` until the chart gains a native mode
([server#946](https://github.com/durable-workflow/server/issues/946)).

### Chart 0.3.0 / Server 2.11

This chart advances the default Server minor version. Existing values retain
their shape. Server adds the optional `activity_lease_renewal` capability and
reads `DW_ACTIVITY_TASK_TIMEOUT` as the activity-task lease duration, in seconds
from 1 to 86400, with the existing 300-second default.
Review any existing override before upgrading: values previously ignored by
the PHP Server now take effect.

Lease maintenance requires a compatible worker that discovers the capability.
It does not replace application heartbeats or extend an activity's authored
timeout, execution deadline or workflow deadline. See
[activity observation and lease maintenance](../../../../docs/worker-activity-observation.md)
before changing worker shutdown or lease settings. Complete the ordinary
database backup, bootstrap and worker rollout checks above.

### Chart 0.2.2 / Server 2.10

This historical release crossed a Server minor version under a chart patch
number, contrary to the policy above. Its published version stays immutable.
Chart 0.3.0 resumes the stated minor-version policy for the next Server minor.

This chart changes the default application image without removing or renaming
chart values. Server bootstrap adds Core's nullable context columns to runs,
commands and tasks, including installations with tracing disabled. Back up the
database before the ordinary bootstrap and verify migration completion.

The ordinary image keeps OpenTelemetry optional. Use an application image with
the supported API, configure the flag through the existing environment controls,
and require actual capability discovery before sending carriers. See
[PHP Server trace context](../../../../docs/observability-context.md) for setup
and the separate native migration boundary. This chart does not qualify native
catalog conversion or Cloud deployment.


### 0.2.0

Database TLS settings now affect the PHP connection. An old `sslMode` setting
that was previously ignored can cause a bootstrap or readiness refusal when
the database cannot meet that requirement. Check the complete mode contract in
[Database TLS](../README.md#database-tls) before applying the new chart.

For `verify-full`, create a CA bundle Secret before the bootstrap hook runs and
set `externalDatabase.tls.existingSecret` and `caKey`. The same read-only CA
mount is present in the API server, worker, migration Job and scheduler.
`DB_SSLMODE` and `DB_SSLROOTCERT` are canonical; `DB_SSL_MODE` and
`DB_SSL_ROOT_CERT` aliases remain accepted. Conflicting aliases/URL settings,
missing verifying CAs and unsupported driver modes refuse rather than
downgrade. MySQL/MariaDB support `disable`, `require` and `verify-full`.

The optional trust-bundle values are new. No database migration or package
dependency change is required by TLS enforcement. Verify readiness, certificate
identity and a workflow canary before returning traffic; preserve the earlier
stop-first upgrade boundaries below when crossing them from an older release.

### 0.1.183

Server 2.9.7 uses Core's corrected caller-key update receipts. New update rows
store bounded lookup tokens in the internal `workflow_commands.request_id`
column; read logical keys through the model accessor or command context.
Existing rows and retained receipts are preserved.

Use a coordinated stop-first upgrade for every direct database writer. Pause
ingress and drain workers, then stop all old Server/embedded writer processes
and prevent their controllers from restarting them before starting the new
version. After new-token rows are admitted, an old writer is an unsafe rollback
target. Remote SDK clients keep the same wire contract. The preceding
[0.1.182](#01182) history-reader boundary still applies when upgrading from an
older release.

### 0.1.182

The packaged Server uses Core's new `SignalRejected` history event to make an
accepted signal's non-delivery inspectable. Older Core readers cannot decode
that event. This boundary requires a coordinated stop-first upgrade; the normal
rolling procedure and automatic rollback are not qualified.

1. Take the complete recovery point described above. Pause ingress and drain
   external workers. Stop embedded processes and directly connected Waterline
   instances that read the same database.
2. Prevent an HPA or another reconciler from restarting the old workloads.
   Suspend the scheduler CronJob and scale the Server and worker Deployments
   to zero, using the commands shown under [0.1.45](#0145). Stop any separately
   deployed matching role too.
3. Verify that every old executable Pod is gone, including terminating Pods
   and in-flight scheduler Jobs. Desired replicas alone do not prove this.
4. Upgrade all database readers and apply the new chart with `--wait`, omitting
   `--atomic` for this boundary. Restore the intended replica counts, scheduler
   and autoscaling only with the new image, then confirm readiness and worker
   registration before reopening ingress.

The chart cannot check readers deployed outside its release. Keep older readers
stopped if startup fails. Repair forward or restore the complete pre-upgrade
database and payload recovery point before returning to old binaries; a Helm
rollback alone cannot remove a stored history event.

### 0.1.49

This release advances the chart Server identity to `2.0.0-rc.53` and the
default worker protocol to `1.19`. The HTTP and stream protocol documents use
fresh identities for the updated negotiation contract. Existing supported
1.x workers remain compatible, while workers newer than `1.19` fail closed.
No manual data migration is required.

### 0.1.48

This release advances the chart Server identity to `2.0.0-rc.52`, aligns HTTP
and stream protocol negotiation at `1.18`, and accepts both list- and map-shaped
local-activity heartbeat detail values. Existing values remain compatible, and
no manual data migration is required.

### 0.1.47

This release advances the chart Server identity to `2.0.0-rc.51` and the
worker protocol to `1.18`. Workers selecting protocol `1.18` must register a
structured capability manifest for local activities, worker sessions, and
sticky execution; each supported entry must exactly match its flat routing
capability. Workers selecting an older supported protocol remain eligible
without the new manifest, and the three portable worker-affinity features stay
opt-in.

Bootstrap adds a nullable capability-manifest column to worker registrations.
No manual data migration is required. Replacing a worker clears stale sticky
affinity and forces durable cold replay, so sticky execution remains an
optimization rather than a correctness dependency.

The release also narrows external-payload translation to declared runtime
payload positions, retains structured workflow-task failure diagnostics, and
preserves memo projections in run listings after continue-as-new. Existing
application values remain compatible.

### 0.1.45

The memo-transition guard now proves that an incompatible predecessor has
stopped by listing the chart-managed Pods and scheduler Jobs. Setting a
Deployment's desired replicas to zero or suspending the CronJob is only the
first step: a nonterminal Pod, a terminating Pod that is still held by a
finalizer, or a nonterminal scheduler Job still blocks the bootstrap. Completed
and failed Jobs and Pods may remain for history, and verified `raw-json-v1` and
`dual-v1` executions remain eligible for ordinary rolling upgrades.

The identity running `helm upgrade` must be able to get and list Deployments,
CronJobs, Pods, and Jobs in the release namespace so the `lookup` checks can
fail closed. For an envelope-only or unidentified predecessor:

1. Back up the database, drain external workers, and temporarily disable the
   Server or worker HPA.
2. Suspend the scheduler and scale both Deployments to zero.

   ```bash
   kubectl -n durable-workflow patch cronjob durable-workflow-scheduler \
     --type merge -p '{"spec":{"suspend":true}}'
   kubectl -n durable-workflow scale \
     deploy/durable-workflow-server deploy/durable-workflow-worker \
     --replicas=0
   ```

3. Inspect the managed executions. Wait for every nonterminal Server, worker,
   and scheduler Pod to disappear, and for each scheduler Job either to report
   a `Complete`/`Failed` condition or to be deleted. A Pod shown as
   `Terminating` is still executable for purposes of this guard.

   ```bash
   kubectl -n durable-workflow get pods \
     -l 'app.kubernetes.io/instance=durable-workflow'
   kubectl -n durable-workflow get jobs \
     -l 'app.kubernetes.io/instance=durable-workflow,app.kubernetes.io/component=scheduler'
   ```

4. Retry the Helm upgrade only after that quiescence check is satisfied. Restore
   the configured replica counts, autoscaling, and scheduler after bootstrap
   succeeds.

### 0.1.43

The memo-transition guard now reads each active Deployment or CronJob pod
template image instead of treating `app.kubernetes.io/version` as the running
Server identity. Official `docker.io/durableworkflow/server` release tags have
a chart-owned storage classification. Custom repositories, custom tags, and
digest pins are opaque to Helm and must declare their verified capability:

```yaml
image:
  digest: "sha256:<manifest-digest>"
  memoPayloadStorage: "dual-v1"
```

Use `raw-json-v1` only for an image verified to retain the raw JSON memo
representation. The chart rejects the envelope-only `2.0.0-rc.47` and
`2.0.0-rc.48` identities even if a contradictory capability is supplied.
Existing values that retain an opaque image fail closed until the declaration
is added; this prevents a retained override from silently becoming the target
of the dual-representation migration.

For an active envelope-only or unidentified predecessor, keep the target on a
verified raw-JSON or dual-representation image, then use the stop-the-world
procedure below: back up, drain external workers, disable either HPA, scale the
Server and worker Deployments to zero, and suspend the scheduler CronJob before
the upgrade. An active workload already marked `dual-v1` remains eligible for
ordinary rolling upgrades unless its pod template names a known incompatible
official image.

### 0.1.42

This release advances the chart Server identity to `2.0.0-rc.50`, requires
Workflow `2.0.0-rc.45`, and enforces the advertised `memo_upserts` and
`typed_search_attributes` worker capabilities during registration, workflow
task routing, and completion. No database migration is required. Mixed fleets
should upgrade and re-register capable workers before they resume workflows
whose history contains memo upserts or typed search-attribute upserts.
Protocol `1.17` also gates authoring and replay of durable condition-wait
occurrence identity; protocol `1.16` workers remain eligible for unaffected
workflow history.

An interrupted `2.0.0-rc.47` or `2.0.0-rc.48` envelope-only migration on
MySQL can leave a rewritten ID prefix without a completed migration record.
Bootstrap now fails closed before changing any memo rows when that source is
ambiguous. The safest recovery is to restore the pre-rewrite backup and run
bootstrap once with `DW_WORKFLOW_MEMO_MIGRATION_RECOVERY=raw-json`. If the
exact last converted row ID has instead been verified from the interrupted
migration, run bootstrap once with
`DW_WORKFLOW_MEMO_MIGRATION_RECOVERY=envelope-prefix:<last-converted-id>`.
Do not guess the cutoff, and clear the recovery setting after bootstrap
succeeds. PostgreSQL rolls an unrecorded migration back transactionally and
does not require this override.

### 0.1.41

This release advances the chart Server identity to `2.0.0-rc.49` and expands
workflow memo storage into a predecessor-readable JSON projection plus a
sequence-bound lossless payload. Upgrades directly from Server `2.0.0-rc.46`
can use the normal rolling procedure: both revisions read and write one logical
memo value while the restart-safe backfill runs.

Server `2.0.0-rc.47` and `2.0.0-rc.48` used the short-lived envelope-only
representation and cannot coexist with the dual representation. Before
upgrading either release, back up the database, suspend the scheduler CronJob,
drain external workers, temporarily disable either HPA, and scale the chart's
Server and worker Deployments to zero. The chart fails an upgrade when it can
see an active incompatible workload. Run the upgrade only after the old
revision is fully stopped, then restore the configured replica counts,
autoscaling, and scheduler after bootstrap succeeds.

Do not use an ordinary Helm rollback from `2.0.0-rc.49` to `2.0.0-rc.47` or
`2.0.0-rc.48`: those images cannot read the compatibility projection. Restore
the pre-upgrade database backup before starting either envelope-only revision.
Rollback to `2.0.0-rc.46` retains the readable JSON projection, but still drain
the successor first so only one runtime revision writes during rollback.

### 0.1.40

This release advances the chart Server identity to `2.0.0-rc.48` and separates
deterministic capacity schema source qualification from the fail-closed audit of
the canonical public schema routes. Existing `0.1.39` values remain compatible,
and no data migration is required.

### 0.1.39

This release advances the chart Server identity to `2.0.0-rc.47` and adds
portable workflow memo updates while advancing the advertised worker protocol
to 1.16. Memo updates remain available to compatible 1.14+ workers. The normal
database migration converts existing memo rows to their portable payload
envelopes; no manual memo rewrite is required.

### 0.1.37

This release advances the chart Server identity to `2.0.0-rc.46` and preserves
declared workflow search-attribute types across the worker command boundary.
Existing `0.1.36` values remain compatible.

### 0.1.36

This release advances the chart Server identity to `2.0.0-rc.45` and bounds
message-stream payload and terminal state retention. Apply the new inbound
stream retention-state migration before rollout. Existing `0.1.35` values
remain compatible.

### 0.1.35

This release advances the chart Server identity to `2.0.0-rc.44` and adds the
bounded external-payload reclamation pass to the maintenance runner. Apply the
new runtime external-payload migration before rollout. Existing `0.1.34` values
remain compatible.

### 0.1.34

This release advances the chart Server identity to `2.0.0-rc.43` and routes
external payload upload and fetch through the authenticated namespace runtime.
Existing `0.1.33` values remain compatible.

### 0.1.33

This release advances the chart Server identity to `2.0.0-rc.42` and adds
portable durable message streams through worker protocol 1.15. Apply the new
stream-state migration before accepting message input. Existing workflow
signals and histories require no migration.

### 0.1.32

This release advances the chart Server identity to `2.0.0-rc.41` and ships the
Fiber-backed straight-line PHP conformance workers for current service-mode
validation. Existing `0.1.31` values remain compatible.

### 0.1.31

This release advances the chart Server identity to `2.0.0-rc.40` and adds
replay-safe workflow-command emission for run-scoped Workflow Streams. Existing
`0.1.30` values remain compatible.

### 0.1.30

This release advances the chart Server identity to `2.0.0-rc.39` and accepts
deterministic parallel-group metadata from service-mode workers. Existing
`0.1.29` values remain compatible.

### 0.1.29

This release advances the chart Server identity to `2.0.0-rc.38` and publishes
the capacity schema inventory and qualification contract for canonical public
routes. Existing `0.1.28` values remain compatible.

### 0.1.28

This release advances the chart Server identity to `2.0.0-rc.37` and publishes
worker OpenAPI document version 9 for the cached-poll conflict response union.
Existing `0.1.27` values remain compatible.

### 0.1.27

This release advances the chart Server identity to `2.0.0-rc.36` and adds a
focused published-artifact PHP CLI signal diagnostic with bounded post-attempt
state evidence. Existing `0.1.26` values remain compatible.

### 0.1.26

This release advances the chart Server identity to `2.0.0-rc.35` and excludes
compound credential fields from retained portable signals/queries conformance
text evidence. Existing `0.1.25` values remain compatible.

### 0.1.25

This release advances the chart Server identity to `2.0.0-rc.34` and retains
bounded failed-client routing diagnostics in portable signals/queries
conformance evidence. Existing `0.1.24` values remain compatible.

### 0.1.24

This release advances the chart Server identity to `2.0.0-rc.33`. PHP
service-mode workflows must use direct `WorkflowContext` calls and ordinary
return values; generator-returning handlers are unsupported.

### 0.1.23

This release advances the chart Server identity to `2.0.0-rc.32`. Existing
`0.1.22` values remain compatible.

### 0.1.22

This release adds the namespace capacity-evidence contract for Server
`2.0.0-rc.31`. The contract is additive and does not change plans, billing, or
infrastructure. Existing `0.1.21` values remain compatible.

### 0.1.21

This release advances the chart Server identity to `2.0.0-rc.31` and derives
the embedded Workflow package from the Server Composer lock. The default
runtime image remains governed by the separately qualified compatibility
authority. Existing `0.1.20` values remain compatible.

### 0.1.20

This release routes the default runtime image through the passing public
compatibility authority. Existing `0.1.19` values remain compatible; operators
who explicitly retain a different image tag or digest keep that reproducible
override.

### 0.1.19

This release advances the default Server image to `2.0.0-rc.30`. Existing
`0.1.18` values remain compatible. The bootstrap hook inventories every
active or replay-relevant persisted payload codec and Avro frame before new
pods take traffic. If it reports `unsupported_payload_codec`, stop the rollout
and follow the emitted drain/export-and-re-encode remediation; customer
history is never deleted by the preflight.

### 0.1.18

This release advances the default Server image to `2.0.0-rc.29`. Existing
`0.1.17` values remain compatible.

### 0.1.16

This release advances the default Server image to `2.0.0-rc.28`. Existing
`0.1.15` values remain compatible.

### 0.1.15

This release advances the default Server image to `2.0.0-rc.27`. Existing
`0.1.14` values remain compatible.

### 0.1.14

This release advances the default Server image to `2.0.0-rc.25`. Existing
`0.1.13` values remain compatible.

### 0.1.13

This release advances the default Server image to `2.0.0-rc.24`. Existing
`0.1.12` values remain compatible.

### 0.1.12

This release advances the default Server image to `2.0.0-rc.23`. Existing
`0.1.11` values remain compatible.

### 0.1.10

This release advances the default Server image to `2.0.0-rc.21`. Existing
`0.1.9` values remain compatible.

### 0.1.9

This release advances the default Server image to `2.0.0-rc.19`. Existing
`0.1.8` values remain compatible.

### 0.1.8

This release advances the default Server image to `2.0.0-rc.18`. Existing
`0.1.7` values remain compatible.

### 0.1.7

This release advances the default Server image to `2.0.0-rc.17`. Existing
`0.1.6` values remain compatible.

### 0.1.6

This release advances the default Server image to `2.0.0-rc.16`. Existing
`0.1.5` values remain compatible.

### 0.1.5

This release advances the default Server image to `2.0.0-rc.15`. Existing
`0.1.4` values remain compatible.

### 0.1.4

This release advances the default Server image to `2.0.0-rc.14`. Existing
`0.1.3` values remain compatible.

### 0.1.3

This release advances the default Server image to `2.0.0-rc.13`. Existing
`0.1.2` values remain compatible.

### 0.1.2

This release advances the default Server image to `2.0.0-rc.12`. Existing
`0.1.1` values remain compatible.

### 0.1.1

This release establishes the immutable public OCI and HTTPS distribution
channels and pins the default Server image to `2.0.0-rc.11`. Existing `0.1.0`
values remain compatible.

### 0.1.0 (initial release)

No prior chart version. New deployments only. The published manifests
under `server/k8s/*.yaml` continue to be supported as a raw-manifest path;
they remain the explicit "no Helm" alternative. Migrating from the raw
manifests to the chart is a clean import:

```bash
# 1. Capture the live ConfigMap and Secrets so the chart can consume them.
kubectl -n durable-workflow get configmap durable-workflow-config -o yaml > existing-config.yaml
kubectl -n durable-workflow get secret durable-workflow-app-secrets -o yaml > existing-app-secret.yaml

# 2. Install the chart with auth.existingSecret pointing at the live Secret.
#    Set fullnameOverride: durable-workflow so the chart adopts the
#    existing resource names rather than introducing new ones.
helm install durable-workflow ./k8s/helm/durable-workflow \
  --namespace durable-workflow \
  --set fullnameOverride=durable-workflow \
  --set auth.existingSecret=durable-workflow-app-secrets \
  --set externalDatabase.existingSecret=durable-workflow-database \
  --set externalRedis.existingSecret=durable-workflow-redis \
  -f migrate-from-raw.yaml
```

The chart will adopt the existing names. Helm's "resource exists, was not
created by Helm" error is handled by `helm install --take-ownership` (Helm
3.16+) or by deleting the raw resources first.

## Upgrading the server image alone

Bumping the image without bumping the chart is supported when the image's
memo-storage capability and the running chart version permit it (see the table
at the top of this file). Official Server release tags are classified by the
chart. A digest or custom image must include `image.memoPayloadStorage` so a
later chart upgrade can validate the retained override:

```bash
helm upgrade durable-workflow ./k8s/helm/durable-workflow \
  --reuse-values \
  --set image.tag=2.0.0-rc.50

helm upgrade durable-workflow ./k8s/helm/durable-workflow \
  --reuse-values \
  --set image.digest=sha256:<manifest-digest> \
  --set image.memoPayloadStorage=dual-v1
```

Crossing a server MINOR/MAJOR may require a chart upgrade if the image
expects a new env var or migration. Check the server release notes and
this guide together.

## Rollback

```bash
helm rollback durable-workflow <revision> --namespace durable-workflow --wait
```

Helm rollback re-runs the bootstrap Job by default. If a database migration
is not safely reversible, restore from the backup taken in step 2 of the
upgrade procedure before rolling the workloads back. The single-node
upgrade order on the deployment guide also applies here:
back up first, then change image refs. A rollback that restores an opaque image
also restores its recorded `image.memoPayloadStorage`; correct or remove a
stale declaration before retrying. Never declare `dual-v1` for the
envelope-only `2.0.0-rc.47` or `2.0.0-rc.48` images.
