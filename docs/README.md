# Server documentation

New here? Start with the [five-minute example](../README.md#try-it), then the
[guides on durable-workflow.com](https://durable-workflow.com/docs/). This folder
goes into detail for people who run the Server, write a worker without an SDK, or
change the Server's code.

## Run the Server

- [Server reference](server-reference.md): installation, every setting, tokens,
  metrics and upgrades
- [Upgrading the Server](upgrading.md): the steps, backups, and the way from the
  PHP Server
- [Database](database.md): what an upgrade does, connection use
- [Backup and restore](self-hosted-backup-and-restore.md)
- [When the database is full](database-storage-recovery.md) and
  [stopping new work before it is](storage-admission.md)
- [Several Servers on one database](small-cluster-validation.md)
- [Failover](ha-failover-validation.md), [several regions](multi-region-validation.md)
  and [MySQL InnoDB Cluster](mysql-innodb-cluster-validation.md)
- [Helm chart checks](helm-validation.md) and [one-click templates](deploy-templates.md)
- [Large payloads](contracts/external-payload-storage.md) and
  [history archives](history-archives.md)
- [Workflow tasks](workflow-tasks.md): blocked runs, tasks that lose their worker,
  staged patches, ordered waits
- [Retiring an old worker build](worker-build-retirement.md)
- [Which open runs use an old version](workflow-version-usage.md)
- [Tracing fields](observability-context.md)
- [Security notice for the PHP Server 2.x](security/retired-php-server-2026-11-13.md)

## Write a worker

The protocol itself is in three files:
[worker API](../resources/platform-protocol-specs/worker-protocol-api.openapi.yaml),
[control API](../resources/platform-protocol-specs/control-plane-api.openapi.yaml)
and [cluster info](../resources/platform-protocol-specs/cluster-info-envelope.schema.json).
The [contracts](contracts/) explain single parts of it.

- **Tasks:** [delivery](contracts/task-delivery-offers.md),
  [replay clock](contracts/worker-replay-entry-clock.md),
  [capabilities](contracts/server-capabilities-digest.md),
  [poll progress](worker-poll-progress.md),
  [command declarations](worker-command-contracts.md),
  [leaving](worker-deregistration-contract.md)
- **Waits:** [signals with a time limit](contracts/timed-signal-waits.md),
  [conditions with a time limit](contracts/timed-condition-waits.md),
  [repeated conditions](contracts/condition-wait-occurrences.md),
  [the clock after a condition](contracts/condition-wait-resolution-clock.md),
  [late signals](contracts/signal-received-late-sequence.md),
  [parallel groups](contracts/parallel-all-groups.md)
- **Activities:** [delivery](contracts/activity-delivery-admission.md),
  [handing work on](contracts/activity-workflow-continuation-v2.md),
  [failure causes](contracts/activity-failure-cause-chain.md),
  [status and lease](worker-activity-observation.md)
- **Children, cancellation, endings:** [child start](contracts/child-start-turn.md),
  [cancellation scopes](contracts/cancellation-scope-execution.md),
  [workflow failure](contracts/workflow-failure-command.md),
  [updates of a closed run](contracts/terminal-update-closure.md),
  [signals to other workflows](contracts/signal-external-workflow.md),
  [streams](contracts/workflow-streams.md)
- **JSON instead of Avro:** [workflow workers](contracts/avro-json-workflow-workers.md),
  [workflow task answers](contracts/avro-json-workflow-task-responses.md),
  [activity polls](contracts/avro-json-activity-poll.md),
  [input](contracts/avro-json-ingress.md),
  [strict mode](contracts/avro-json-strict-mode.md)

## Use the API without an SDK

- Read: [a run](contracts/workflow-run-observation.md),
  [an update's result](contracts/update-outcome-reads.md),
  [an activity's result](contracts/workflow-activity-result-inspection.md),
  [the activity list](contracts/activity-metadata-listing.md),
  [queries](query-task-authority.md),
  [the service catalog](contracts/service-catalog-reads.md)
- Act: [redrive a failed run](contracts/redrive-eligibility.md),
  [pause a queue's activities](contracts/task-queue-activity-dispatch-pause.md),
  [call a service in another namespace](contracts/nexus.md),
  [webhooks and other bridges](contracts/bridge-adapters.md),
  [import a run from the Laravel package](contracts/embedded-v2-import.md)
- Handlers outside a worker: [input](contracts/external-task-input.md),
  [result](contracts/external-task-result.md),
  [sign-in](contracts/auth-composition.md)

## Change the Server

- [Contributing](../CONTRIBUTING.md)
- [How changes to one run are ordered](rust-server-transition-locking.md)
- [Limits on growth](bounded-growth.md)
- Tests that search for faults: [task order](interleaving-explorer.md),
  [simulated failures](deterministic-simulation.md),
  [fuzzing](fuzzing-and-kani.md), [proofs](formal-verification.md)
- [Performance tests](perf-runner.md)
- [Making a release](native-release-promotion.md),
  [Docker Hub tags](dockerhub-tag-retention.md) and the
  [notes of all releases](releases/)
- [Design notes](design/): why some parts are built the way they are
