# Helm Chart Validation

This note records the operator-side contract for the self-serve Helm path.
It is the server-side view of the engine contract in
[`durable-workflow/workflow#docs/deployment/helm.md`](https://github.com/durable-workflow/workflow/blob/main/docs/deployment/helm.md):
the library doc names what the chart can promise without weakening any
existing engine guarantee; this doc names the operator topology, validation
harness, distribution path, and recovery-packet evidence required to claim
the self-serve Helm contract on the standalone Durable Workflow Server image.

The chart itself lives at
[`k8s/helm/durable-workflow/`](../k8s/helm/durable-workflow/) with
[install/upgrade docs](../k8s/helm/durable-workflow/README.md) and a
[chart-version upgrading guide](../k8s/helm/durable-workflow/docs/UPGRADING.md).

## Published image database TLS

The Shared Server fixtures run verifies Native database TLS against PostgreSQL,
MySQL and MariaDB using the candidate binary. It covers CA and hostname
verification, required encryption, certificate and configuration refusals, and
explicit plaintext behavior.

For verification of an existing PHP Server release, dispatch
`published-release-recovery.yml` from `main` with the exact `release_tag` and
full `release_commit`. The workflow checks the published registry identities
and runs the probes packaged in the verified image digest. Once verification
passes, the chart job can recover the matching immutable Helm chart. Follow the
[retired PHP Server notice](security/retired-php-server-2026-11-13.md) for
migration guidance.

For a local repeat of the historical PHP probes, set
`TLS_TEST_IMAGE` to an immutable `repository@sha256:...` reference, and unique
`TLS_TEST_PROJECT` and `TLS_TEST_ROOT` values. Then run
`scripts/ci/qualify-database-tls.sh`.

## Decision

Promote Helm from "support-led" to the self-serve Kubernetes contract. It is
the only supported Kubernetes path.

The chart runs only the native 3.x Server. Chart 6.0.0 removed the PHP 2.x
runtime (`runtime: php`) with its worker, singleton scheduler, bootstrap Job
and Redis, and refuses `runtime: php` at render time
([server#1721](https://github.com/durable-workflow/server/issues/1721)). The
raw PHP 2.x manifests that used to sit in `k8s/` were removed
([server#1727](https://github.com/durable-workflow/server/issues/1727)).

The Helm shape:

- Renders one native API Deployment + Service, with an optional
  PodDisruptionBudget, HPA, Ingress and NetworkPolicy. Each pod checks its
  schema at startup and runs timers, repair, retention and schedules itself.
- Encodes the engine invariants (readiness on `/api/ready`, externals-first
  persistence, schema upgrades only while every Server is stopped) as
  defaults that cannot be silently subverted via values.
- Distributes versioned chart releases via OCI at
  `oci://ghcr.io/durable-workflow/charts/durable-workflow`.
- Has chart CI: `helm lint`, `helm template` against multiple values
  fixtures, `kubeconform` against every Kubernetes version in the support
  matrix, and `chart-testing` (`ct lint-and-install`) against a kind
  cluster on every PR that touches `k8s/helm/**`.
- Carries a chart-side semver and an upgrading guide. The chart's `version`
  is independent of the server image's `appVersion`; both follow semver,
  and breaking chart changes require a chart-MAJOR bump and a documented
  migration step.

Active/active multi-region, hands-free regional failover, duplicate
scheduler runners as a steady-state topology, and provider-specific
managed-Kubernetes validation remain support-led — the same boundary that
applies to the single-region HA contract. Helm is a packaging and rollout
contract, not a new engine topology.

## Rationale

Three observations make a narrow self-serve Helm contract possible:

1. **The engine's existing single-region HA contract is independent of how
   manifests are produced.** It cares about the resulting workloads —
   readiness probes, shared substrate — not whether
   they were rendered by `kustomize`, `helm template`, or copy-pasted YAML.
   The chart's job is to ensure those rendered workloads keep matching the
   contract; nothing in the chart relaxes any engine guarantee.

2. **External persistence is already the contract.** The Server has never
   bundled a production database; the chart inherits that. This avoids the
   common Helm-chart pitfall of shipping a "convenient" embedded database
   that becomes load-bearing in production and can't be rolled forward
   safely.

3. **The native Server owns its own startup ordering.** Each pod refuses
   readiness until its schema check passes, so there is no bootstrap Job to
   order ahead of workloads, and `helm install` / `helm upgrade` and GitOps
   controllers roll out the same way. A schema upgrade runs from an opt-in
   pre-upgrade hook that renders only when live state proves every Server
   stopped.

## Engine invariants the chart enforces

| Invariant | Where the chart enforces it | Why it can't be relaxed |
| --- | --- | --- |
| Native runtime only. | `runtime` must be empty or `native`; `runtime: php` and image tags in the 2.x line refuse to render, and an upgrade with an empty `runtime` refuses unless the live server Deployment carries the native runtime marker. | A PHP 2.x release must be taken over by the native Server before this chart manages it; see the chart's UPGRADING notes for Chart 6.0.0. |
| Readiness checked on `/api/ready` (schema and maintenance loop), not `/api/health`. | `server.readinessProbe` defaults to `/api/ready`; example values and the README call out the consequence of changing it. | A load balancer routing on `/api/health` would not drain a node whose database had failed over. |
| Schema upgrades run only while every Server is stopped. | The `native.schemaUpgrade` pre-upgrade hook renders only during `helm upgrade` when the live Deployment is native, scaled to zero, has no autoscaler and no running pod. | A schema upgrade under a running Server can race its reads and writes. |
| External persistence is the contract. | The chart `fail`s during render when `externalDatabase.host` is empty; no in-cluster database template exists in the chart. | Bundling the database silently moves it into the chart's lifecycle and breaks the recovery-packet contract from [Operator Operating Envelope](https://durable-workflow.github.io/docs/2.0/operator-operating-envelope). |
| `RollingUpdate` defaults to `maxUnavailable: 0`. | `server.strategy.rollingUpdate.maxUnavailable` defaults to `0`. | Matches the [rolling-upgrade contract](https://durable-workflow.github.io/docs/2.0/rolling-upgrades); operators who haven't met that contract should set `strategy.type: Recreate` instead. |

## Configurable knobs (the table-stakes contract)

The chart exposes — and CI exercises — the knobs the deployment matrix
calls out as table-stakes for a serious Helm path:

* **Liveness/readiness probes** are first-class values
  (`native.livenessProbe`, `server.readinessProbe`, `server.startupProbe`).
* **Deployment strategy** is explicit (`server.strategy`) and defaults to
  the rolling-upgrade contract.
* **Rollout pacing** lives in `server.minReadySeconds`,
  `progressDeadlineSeconds`, `revisionHistoryLimit`,
  `topologySpreadConstraints`, and HPA settings.
* **PodDisruptionBudget** is a values toggle for the server
  (`server.pdb.enabled`, `server.pdb.minAvailable`,
  `server.pdb.maxUnavailable`) and renders when more than one replica runs.
* **Resource knobs** (`server.resources.requests`,
  `server.resources.limits`) and pod-level scheduling controls
  (`nodeSelector`, `tolerations`, `affinity`, `priorityClassName`) are
  exposed.
* **Secret-management paths** support the existing-secret pattern for the
  app secret and the database secret. The example
  `examples/values-external-secrets-operator.yaml` shows the External
  Secrets Operator companion shape; equivalent patterns work for Vault
  Secret Operator and the Secrets Store CSI Driver.
* **External persistence** is the contract: no bundled database, no
  in-cluster default the operator ends up depending on.

## Validation harness

`.github/workflows/helm-chart-checks.yml` runs on every PR that
touches `k8s/helm/**` or the chart smoke script. The harness has two jobs:

1. **`lint-and-template`** — runs `helm lint` over the chart and over
   every CI fixture, renders each fixture with `helm template`, and runs
   `kubeconform` over the rendered output against every Kubernetes version
   in `KUBE_VERSIONS` (currently 1.27 — 1.30).
2. **`ct-lint-install`** — runs `chart-testing`'s `ct lint`, then
   provisions a kind cluster and runs
   `scripts/helm-chart-native-kind-smoke.sh`, which installs the native
   Server from the chart's default published image against a fresh
   in-cluster MySQL database and:
   - waits for the single server Deployment to become ready and runs
     `helm test`;
   - asserts that no worker, scheduler, migration Job or Redis Secret exists;
   - upgrades with an empty `runtime` and confirms the release stays native;
   - confirms that the schema-upgrade hook refuses unless live state proves
     every Server stopped (replicas above zero, a client-side render,
     autoscaling in the values, a live autoscaler, a live server pod, an
     unmarked or PHP-marked predecessor), then renders and runs it, and the
     hook verifies the current schema;
   - confirms that an upgrade of a release whose server Deployment lacks the
     native runtime marker refuses an empty `runtime` and refuses
     `runtime: php`;
   - runs `helm uninstall` and asserts no chart-owned resources remain.

The CI fixtures intentionally cover three shapes:

| Fixture | Purpose |
| --- | --- |
| `ci/native-inline-secrets-values.yaml` | Native Server with inline secrets: one Deployment, no PHP roles. |
| `ci/native-ingress-and-hpa-values.yaml` | Native with Ingress, HPA, NetworkPolicy, PDB and the shared payload claim that more than one replica needs. |
| `ci/database-tls-values.yaml` | External CA Secret, canonical TLS settings and read-only mounts. |

A chart change that affects rendered manifests must keep every fixture green,
and the kind smoke must end with a clean uninstall.

`scripts/ci/test_helm_runtime_modes.py` checks what the chart renders, that
`runtime: php`, an unknown runtime and a 2.x image tag are refused with the
upgrade notes, that leftover PHP-only values render nothing, that an upgrade
with an empty `runtime` must find a native release, and the native
render-time refusals that mirror native startup refusals.

`scripts/ci/test_database_tls_chart.py` also checks CA delivery to the native
Server and its schema-upgrade hook, CA path/key consistency, and preservation of
application volumes with or without a database CA. A rendered mount proves
wiring, not a successful authenticated connection; actual database handshake
and published-image qualification remain separate checks.

## Distribution

Releases are cut from `Chart.yaml.version`. Each release publishes an OCI
artifact at `oci://ghcr.io/durable-workflow/charts/durable-workflow` with the
chart's version as the OCI tag.

`scripts/ci/helm_chart_release.py` records the chart version, appVersion,
chart-source revision, package digest, default image reference, and resolved
image digest. The Server chart-release workflow rejects changed package
content under an existing chart version and proves anonymous OCI installation.

The "install/upgrade from released charts, not only from a checkout" line
on the deployment guide is satisfied by the OCI distribution path; the
checkout install (`helm install ./k8s/helm/durable-workflow/`) remains
supported for chart development and air-gapped review.

## Recovery-packet additions

A deployment claiming the self-serve Helm contract MUST extend its
recovery packet (per the
[Operator Operating Envelope](https://durable-workflow.github.io/docs/2.0/operator-operating-envelope))
with two pieces of evidence on top of the single-region packet:

* the **chart version + values revision** that produced the running
  manifests (`helm get values <release> --revision <n>`), so a recovery
  rebuild reproduces the same manifests;
* the **chart-upgrade rehearsal** for the most recent chart MINOR or
  MAJOR boundary the deployment crossed, including a successful
  `helm rollback` from the new version to the previous version, with
  `/api/ready` returning 200 at both ends.

A deployment that has not run that chart-upgrade rehearsal is not yet
self-serve under this contract; it remains support-led until the rehearsal
evidence is recorded and refreshed on the cadence the Operator Operating
Envelope publishes.

## Boundary against unsupported claims

The Helm contract is the same boundary as the single-region HA contract,
narrowed to the rollout/packaging surface the chart owns. The following
remain outside it and continue to require a support-led design pass:

- active/active multi-writer database topologies;
- automatic or hands-free regional failover (active/passive with
  operator-driven failover stays the
  [next contract over](https://durable-workflow.github.io/docs/2.0/deployment#activepassive-multi-region));
- duplicate scheduler/maintenance runners as a steady-state topology;
- engine-enforced region-pinned task queues;
- provider-specific managed-Kubernetes validation (EKS, GKE, AKS, OpenShift);
- broad "five-nines" or "zero-downtime" SLA promises beyond the bounded
  recovery times in the
  [single-region HA failover contract](https://durable-workflow.github.io/docs/2.0/deployment#single-region-high-availability-and-failover).

The contract is *self-serve install, upgrade, and rollback of a Durable
Workflow deployment using published Helm charts*, not an uptime promise
that depends on the operator's database, network, or orchestrator choices.
Marketing or SLA language for self-hosted Helm deployments MUST NOT cross
that line without dedicated validation.
