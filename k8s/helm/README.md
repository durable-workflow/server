# Durable Workflow Helm

This directory holds the self-serve Helm chart for the Durable Workflow
standalone server, together with the example values files and CI fixtures.

* `durable-workflow/` — the chart itself. See its
  [README](durable-workflow/README.md) and
  [UPGRADING guide](durable-workflow/docs/UPGRADING.md).
* `examples/` — copy-and-adapt values files for the native Server:
  `values-native-dev.yaml` for development, production with
  externally-managed secrets, and an External Secrets Operator companion.
  Chart 6.0.0 removed the PHP 2.x runtime (`runtime: php`); see
  [UPGRADING](durable-workflow/docs/UPGRADING.md#chart-600--server-3530-native)
  before upgrading a release that still runs PHP.
* `examples/autoscaling/` — scale worker Deployments from zero on the native
  Server's `GET /metrics` backlog: a scrape-only credential, a
  `ServiceMonitor` or plain Prometheus scrape job, and a KEDA `ScaledObject`
  that also stays down while a queue is throttled.
* `durable-workflow/ci/` — minimum-viable values fixtures used by chart-CI
  (`helm lint`, `helm template`, `ct lint-and-install`).

The chart is the supported Kubernetes path for the deployment matrix at
<https://durable-workflow.github.io/docs/2.0/deployment>, and it runs only the
native Server. The raw PHP 2.x manifests that used to sit in `k8s/` were
removed ([server#1727](https://github.com/durable-workflow/server/issues/1727));
take a PHP 2.x deployment over with the native Server first, then manage it
with this chart.
