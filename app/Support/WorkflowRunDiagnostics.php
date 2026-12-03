<?php

namespace App\Support;

use App\Models\WorkerBuildIdRollout;
use App\Models\WorkerRegistration;
use Carbon\CarbonInterface;
use Illuminate\Support\Arr;
use Illuminate\Support\Carbon;
use Illuminate\Support\Collection;
use Illuminate\Support\Facades\Schema;
use Workflow\V2\Enums\ActivityAttemptStatus;
use Workflow\V2\Enums\ActivityStatus;
use Workflow\V2\Enums\HistoryEventType;
use Workflow\V2\Enums\TaskStatus;
use Workflow\V2\Enums\TaskType;
use Workflow\V2\Models\ActivityAttempt;
use Workflow\V2\Models\ActivityExecution;
use Workflow\V2\Models\WorkflowFailure;
use Workflow\V2\Models\WorkflowHistoryEvent;
use Workflow\V2\Models\WorkflowRun;
use Workflow\V2\Models\WorkflowRunSummary;
use Workflow\V2\Models\WorkflowTask;
use Workflow\V2\Support\CancellationCascadeView;
use Workflow\V2\Support\StandaloneWorkerVisibility;
use Workflow\V2\Support\TaskCompatibility;
use Workflow\V2\Support\TaskRepairPolicy;
use Workflow\V2\Support\WorkerCompatibility;
use Workflow\V2\Support\WorkerCompatibilityFleet;

class WorkflowRunDiagnostics
{
    private const TASK_LIMIT = 25;

    private const FAILURE_LIMIT = 10;

    private const FINDING_WORKER_LIMIT = 10;

    private const FINDING_WORKFLOW_TYPE_LIMIT = 20;

    private const LAST_EVENT_PAYLOAD_PREVIEW_BYTES = 4096;

    private const LAST_EVENT_PAYLOAD_KEY_LIMIT = 20;

    public function __construct(private readonly WorkflowDefinitionRouting $definitionRouting) {}

    /** @return array{task_id: string, available_at: string|null, consecutive_fault_count: int}|null */
    public function pendingFaultRetry(string $namespace, WorkflowRun $run): ?array
    {
        $task = WorkflowTask::query()
            ->select('workflow_tasks.id', 'workflow_tasks.available_at', 'workflow_tasks.payload')
            ->join('workflow_run_summaries as summaries', 'summaries.next_task_id', '=', 'workflow_tasks.id')
            ->where('summaries.id', $run->id)
            ->where('workflow_tasks.workflow_run_id', $run->id)
            ->where('workflow_tasks.namespace', $namespace)
            ->where('workflow_tasks.task_type', TaskType::Workflow->value)
            ->whereIn('workflow_tasks.status', [TaskStatus::Ready->value, TaskStatus::Leased->value])
            ->whereNotNull('workflow_tasks.payload->'.WorkflowTaskFaultBackoff::CONSECUTIVE_FAULTS)
            ->first();
        if (! $task instanceof WorkflowTask) {
            return null;
        }

        $faults = $task->payload[WorkflowTaskFaultBackoff::CONSECUTIVE_FAULTS] ?? null;
        if (! is_int($faults) || $faults < 1) {
            return null;
        }

        return [
            'task_id' => (string) $task->id,
            'available_at' => $this->timestamp($task->available_at),
            'consecutive_fault_count' => $faults,
        ];
    }

    /**
     * @return array<string, mixed>
     */
    public function forRun(string $namespace, WorkflowRun $run, bool $includeLastEventPayload = false): array
    {
        $summary = $this->summary($run);
        $taskRows = collect($this->pendingWorkflowTaskRows($namespace, $run, $summary));
        $pendingWorkflowTasks = $taskRows
            ->take(self::TASK_LIMIT)
            ->map(fn (array $task): array => $this->task($task))
            ->values()
            ->all();
        $pendingActivities = $this->pendingActivities($run);
        $taskQueue = is_string($run->queue) && $run->queue !== ''
            ? $this->taskQueue($namespace, $run->queue)
            : null;
        $activityTaskQueues = $this->activityTaskQueues($namespace, $pendingActivities);
        $lastEvent = $this->lastEvent($run, $includeLastEventPayload);
        $nextScheduledEvent = $this->nextScheduledEvent($summary, $taskRows->all());
        $failureRows = WorkflowFailure::query()
            ->where('workflow_run_id', $run->id)
            ->latest('created_at')
            ->orderByDesc('id')
            ->limit(self::FAILURE_LIMIT + 1)
            ->get();
        $recentFailures = $this->recentFailures($run, $failureRows->take(self::FAILURE_LIMIT));
        $latestWorkflowTaskFailure = $this->latestWorkflowTaskFailure($run);

        $payload = [
            'generated_at' => now()->toJSON(),
            'workflow_id' => $run->workflow_instance_id,
            'run_id' => $run->id,
            'namespace' => $namespace,
            'diagnostic_status' => $this->diagnosticStatus($run, $summary, $pendingWorkflowTasks, $pendingActivities, $taskQueue),
            'execution' => $this->execution($run, $summary, $lastEvent, $nextScheduledEvent),
            'pending_workflow_tasks' => $pendingWorkflowTasks,
            'pending_activities' => $pendingActivities,
            'task_queue' => $taskQueue,
            'activity_task_queues' => $activityTaskQueues,
            'recent_failures' => $recentFailures,
            'recent_failures_truncated' => $failureRows->count() > self::FAILURE_LIMIT,
            'latest_workflow_task_failure' => $latestWorkflowTaskFailure,
            'compatibility' => $this->compatibility($namespace, $run, $summary, $taskQueue),
            'definition_routing' => $this->definitionRouting->inspect($run),
            'cancellation_cascade_supported' => class_exists(CancellationCascadeView::class),
            'cancellation_cascade' => class_exists(CancellationCascadeView::class) && $run->namespace === $namespace
                ? CancellationCascadeView::forRun($run)
                : null,
        ];

        $payload['findings'] = [
            ...$this->findings($payload),
            ...$this->pendingWorkflowRoutingFindings($namespace, $run, $taskRows->all(), $taskQueue),
        ];

        if ($payload['definition_routing']['blocked']) {
            $payload['findings'][] = [
                'severity' => 'warning', 'code' => 'workflow_definition_routing_blocked',
                'message' => 'A ready workflow task has no eligible definition route.',
                'routing_status' => $payload['definition_routing']['status'],
                'expected_resolution' => $payload['definition_routing']['resolution'],
            ];
            $payload['diagnostic_status'] = 'needs_attention';
        }

        return $payload;
    }

    private function summary(WorkflowRun $run): ?WorkflowRunSummary
    {
        if ($run->relationLoaded('summary') && $run->summary instanceof WorkflowRunSummary) {
            return $run->summary;
        }

        return WorkflowRunSummary::query()->find($run->id);
    }

    /**
     * Protocol compatibility describes advertised code support. Routing also
     * requires a resumed build and an active worker that can execute this type.
     * Inspect only runnable work from this run, never the entire queue backlog.
     *
     * @param  list<array<string, mixed>>  $tasks
     * @param  array<string, mixed>|null  $taskQueue
     * @return list<array<string, mixed>>
     */
    private function pendingWorkflowRoutingFindings(
        string $namespace,
        WorkflowRun $run,
        array $tasks,
        ?array $taskQueue,
    ): array {
        if ($run->status?->isTerminal() === true || $run->namespace !== $namespace) {
            return [];
        }

        $findings = [];
        $checked = [];
        $queues = is_array($taskQueue) ? [(string) $run->queue => $taskQueue] : [];
        $hasRollouts = Schema::hasTable((new WorkerBuildIdRollout)->getTable());

        foreach ($tasks as $task) {
            $availableAt = $task['available_at'] ?? null;
            if (($task['status'] ?? null) !== TaskStatus::Ready->value
                || ($task['task_missing'] ?? false) === true
                || ($availableAt instanceof CarbonInterface && $availableAt->gt(now()))) {
                continue;
            }

            $queue = $this->stringValue($task['queue'] ?? null) ?? $this->stringValue($run->queue);
            $connection = $this->stringValue($task['connection'] ?? null) ?? $this->stringValue($run->connection);
            $build = $this->stringValue($task['compatibility'] ?? null);
            $scope = json_encode([$connection, $queue, $build], JSON_THROW_ON_ERROR);
            if ($queue === null || isset($checked[$scope])) {
                continue;
            }
            $checked[$scope] = true;

            $rollout = $hasRollouts ? WorkerBuildIdRollout::query()
                ->where('namespace', $namespace)
                ->where('task_queue', $queue)
                ->where('build_id', WorkerBuildIdRollout::buildIdKey($build))
                ->first() : null;
            $label = $build === null ? 'the unversioned build' : sprintf('build [%s]', $build);
            $context = [
                'severity' => 'warning',
                'task_id' => $this->stringValue($task['id'] ?? null),
                'task_queue' => $queue,
                'connection' => $connection,
                'required_build_id' => $build,
            ];

            if ($rollout?->isDraining() === true) {
                $findings[] = [
                    ...$context,
                    'code' => 'workflow_build_draining',
                    'routing_status' => 'draining',
                    'message' => sprintf('A ready workflow task is blocked because %s on task queue [%s] is drained. Resume the build and start a compatible workflow worker. Resume does not restart an exited process.', $label, $queue),
                    'next_event' => 'Delivery can resume after the build is resumed and a compatible workflow worker is running.',
                    'expected_resolution' => sprintf('Resume %s on task queue [%s] and start or restart a compatible workflow worker. Resume does not restart an exited process. The existing run keeps its build and history.', $label, $queue),
                ];

                continue;
            }

            // Unversioned workers retain the existing no-active-pollers finding.
            if ($build === null) {
                continue;
            }

            $compatibleIds = [];
            foreach (WorkerCompatibilityFleet::detailsForNamespace($namespace, $build, $connection, $queue) as $worker) {
                if (($worker['supports_required'] ?? false) === true) {
                    $compatibleIds[(string) $worker['worker_id']] = true;
                }
            }
            $queues[$queue] ??= $this->taskQueue($namespace, $queue);
            $eligible = array_filter(
                $this->activePollers($queues[$queue] ?? []),
                fn (array $worker): bool => $this->stringValue($worker['build_id'] ?? null) === $build
                    && isset($compatibleIds[(string) ($worker['worker_id'] ?? '')])
                    && $this->pollerSupportsWorkflow($worker, (string) $run->workflow_type),
            );

            if ($eligible === []) {
                $findings[] = [
                    ...$context,
                    'code' => 'no_eligible_workflow_worker',
                    'routing_status' => 'no_eligible_worker',
                    'message' => sprintf('A ready workflow task requires %s on task queue [%s], but no active compatible workflow worker can receive it. Start or restart a worker for this build and workflow type.', $label, $queue),
                    'next_event' => 'The task stays ready until a compatible workflow worker registers and polls.',
                    'expected_resolution' => sprintf('Start or restart a workflow worker for %s, task queue [%s] and workflow type [%s]. Resuming a build does not start a worker process. Keep the existing run and its recorded history.', $label, $queue, $run->workflow_type),
                ];
            }
        }

        return $findings;
    }

    /**
     * @return list<array<string, mixed>>
     */
    private function pendingWorkflowTaskRows(string $namespace, WorkflowRun $run, ?WorkflowRunSummary $summary): array
    {
        $tasks = WorkflowTask::query()
            ->where('workflow_run_id', $run->id)
            ->where('task_type', TaskType::Workflow->value)
            ->whereIn('status', [TaskStatus::Ready->value, TaskStatus::Leased->value])
            ->orderBy('available_at')
            ->orderBy('created_at')
            ->orderBy('id')
            ->limit(self::TASK_LIMIT)
            ->get();

        $rows = $tasks
            ->map(fn (WorkflowTask $task): array => $this->workflowTaskRow($namespace, $task, $run))
            ->values()
            ->all();

        if (count($rows) >= self::TASK_LIMIT) {
            return $rows;
        }

        $summaryRow = $this->summaryMissingWorkflowTaskRow($namespace, $run, $summary, array_column($rows, 'id'));

        if ($summaryRow !== null) {
            $rows[] = $summaryRow;
        }

        return array_slice($rows, 0, self::TASK_LIMIT);
    }

    /**
     * @return array<string, mixed>
     */
    private function workflowTaskRow(string $namespace, WorkflowTask $task, WorkflowRun $run): array
    {
        $compatibility = TaskCompatibility::resolve($task, $run);
        $faults = $task->payload[WorkflowTaskFaultBackoff::CONSECUTIVE_FAULTS] ?? null;

        return [
            'id' => $task->id,
            'type' => $this->enumValue($task->task_type),
            'status' => $this->enumValue($task->status),
            'transport_state' => $this->taskTransportState($task),
            'task_missing' => false,
            'synthetic' => false,
            'expected_task_id' => null,
            'summary' => $this->workflowTaskSummary($task),
            'compatibility' => $compatibility,
            'compatibility_supported' => WorkerCompatibility::supports($compatibility),
            'compatibility_reason' => WorkerCompatibility::mismatchReason($compatibility),
            'compatibility_supported_in_fleet' => $this->compatibilitySupportedInNamespaceFleet(
                $namespace,
                $compatibility,
                $task->connection ?? $run->connection,
                $task->queue ?? $run->queue,
            ),
            'compatibility_fleet_reason' => $this->compatibilityNamespaceFleetReason(
                $namespace,
                $compatibility,
                $task->connection ?? $run->connection,
                $task->queue ?? $run->queue,
            ),
            'dispatch_failed' => TaskRepairPolicy::dispatchFailed($task),
            'dispatch_overdue' => TaskRepairPolicy::dispatchOverdue($task),
            'claim_failed' => TaskRepairPolicy::claimFailed($task),
            'is_open' => true,
            'available_at' => $task->available_at,
            'last_dispatch_attempt_at' => $task->last_dispatch_attempt_at,
            'leased_at' => $task->leased_at,
            'last_dispatched_at' => $task->last_dispatched_at,
            'last_dispatch_error' => $task->last_dispatch_error,
            'last_claim_failed_at' => $task->last_claim_failed_at,
            'last_claim_error' => $task->last_claim_error,
            'repair_available_at' => $task->repair_available_at,
            'repair_backoff_seconds' => TaskRepairPolicy::failureBackoffSeconds($task),
            'lease_expired' => TaskRepairPolicy::leaseExpired($task),
            'lease_owner' => $task->lease_owner,
            'lease_expires_at' => $task->lease_expires_at,
            'attempt_count' => $task->attempt_count,
            ...(is_int($faults) && $faults > 0 ? ['consecutive_fault_count' => $faults] : []),
            'repair_count' => $task->repair_count,
            'last_error' => $task->last_error,
            'connection' => $task->connection,
            'queue' => $task->queue,
            'workflow_wait_kind' => $this->stringValue($task->payload['workflow_wait_kind'] ?? null),
            'workflow_open_wait_id' => $this->stringValue($task->payload['open_wait_id'] ?? null),
            'workflow_resume_source_kind' => $this->stringValue($task->payload['resume_source_kind'] ?? null),
            'workflow_resume_source_id' => $this->stringValue($task->payload['resume_source_id'] ?? null),
            'replay_blocked' => ($task->payload['replay_blocked'] ?? false) === true,
            'replay_blocked_reason' => $this->stringValue($task->payload['replay_blocked_reason'] ?? null),
            'created_at' => $task->created_at,
            'updated_at' => $task->updated_at,
        ];
    }

    /**
     * @param  list<string|null>  $loadedTaskIds
     * @return array<string, mixed>|null
     */
    private function summaryMissingWorkflowTaskRow(
        string $namespace,
        WorkflowRun $run,
        ?WorkflowRunSummary $summary,
        array $loadedTaskIds,
    ): ?array {
        if (! $summary instanceof WorkflowRunSummary) {
            return null;
        }

        $taskId = $this->stringValue($summary->next_task_id);
        $taskType = $this->stringValue($summary->next_task_type);
        $taskStatus = $this->stringValue($summary->next_task_status);

        if (
            $taskId === null
            || $taskType !== TaskType::Workflow->value
            || ! in_array($taskStatus, [TaskStatus::Ready->value, TaskStatus::Leased->value], true)
            || in_array($taskId, $loadedTaskIds, true)
        ) {
            return null;
        }

        $taskExists = WorkflowTask::query()
            ->whereKey($taskId)
            ->where('workflow_run_id', $run->id)
            ->exists();

        if ($taskExists) {
            return null;
        }

        $compatibility = $this->stringValue($summary->compatibility) ?? $this->stringValue($run->compatibility);
        $queue = $this->stringValue($summary->queue) ?? $this->stringValue($run->queue);
        $connection = $this->stringValue($summary->connection) ?? $this->stringValue($run->connection);

        return [
            'id' => sprintf('missing:workflow:%s', $taskId),
            'type' => TaskType::Workflow->value,
            'status' => 'missing',
            'transport_state' => 'missing',
            'task_missing' => true,
            'synthetic' => true,
            'expected_task_id' => $taskId,
            'summary' => 'Workflow task referenced by the run summary is missing.',
            'compatibility' => $compatibility,
            'compatibility_supported' => WorkerCompatibility::supports($compatibility),
            'compatibility_reason' => WorkerCompatibility::mismatchReason($compatibility),
            'compatibility_supported_in_fleet' => $this->compatibilitySupportedInNamespaceFleet($namespace, $compatibility, $connection, $queue),
            'compatibility_fleet_reason' => $this->compatibilityNamespaceFleetReason($namespace, $compatibility, $connection, $queue),
            'dispatch_failed' => false,
            'dispatch_overdue' => false,
            'claim_failed' => false,
            'is_open' => false,
            'available_at' => $summary->next_task_at,
            'lease_expires_at' => $summary->next_task_lease_expires_at,
            'lease_expired' => false,
            'lease_owner' => null,
            'attempt_count' => 0,
            'repair_count' => 0,
            'connection' => $connection,
            'queue' => $queue,
            'workflow_wait_kind' => $this->stringValue($summary->wait_kind),
            'workflow_open_wait_id' => $this->stringValue($summary->open_wait_id),
            'workflow_resume_source_kind' => $this->stringValue($summary->resume_source_kind),
            'workflow_resume_source_id' => $this->stringValue($summary->resume_source_id),
            'replay_blocked' => false,
        ];
    }

    private function taskTransportState(WorkflowTask $task): string
    {
        $status = $task->status instanceof TaskStatus
            ? $task->status
            : (is_string($task->status) ? TaskStatus::tryFrom($task->status) : null);

        if ($status === TaskStatus::Leased) {
            return TaskRepairPolicy::leaseExpired($task) ? 'lease_expired' : 'leased';
        }

        if ($status !== TaskStatus::Ready) {
            return $status?->value ?? 'unknown';
        }

        if ($task->available_at !== null && $task->available_at->isFuture()) {
            return TaskRepairPolicy::dispatchFailed($task) ? 'dispatch_failed' : 'scheduled';
        }

        if (TaskRepairPolicy::dispatchFailed($task)) {
            return TaskRepairPolicy::dispatchFailedNeedsRedispatch($task) ? 'dispatch_failed' : 'repair_backoff';
        }

        if (TaskRepairPolicy::claimFailed($task)) {
            return TaskRepairPolicy::claimFailedNeedsRedispatch($task) ? 'claim_failed' : 'repair_backoff';
        }

        if (TaskRepairPolicy::dispatchOverdue($task)) {
            return 'dispatch_overdue';
        }

        return 'ready';
    }

    private function workflowTaskSummary(WorkflowTask $task): string
    {
        $status = $task->status instanceof TaskStatus
            ? $task->status
            : (is_string($task->status) ? TaskStatus::tryFrom($task->status) : null);

        if (($task->payload['replay_blocked'] ?? false) === true) {
            return 'Workflow replay blocked.';
        }

        if (TaskRepairPolicy::leaseExpired($task)) {
            return 'Workflow task lease expired; waiting for recovery.';
        }

        if (TaskRepairPolicy::dispatchFailed($task)) {
            return 'Workflow task dispatch failed; waiting for recovery.';
        }

        if (TaskRepairPolicy::claimFailed($task)) {
            return 'Workflow task claim failed; worker backend capability is unsupported.';
        }

        if (TaskRepairPolicy::dispatchOverdue($task)) {
            return 'Workflow task is ready but dispatch is overdue.';
        }

        return match ($status) {
            TaskStatus::Ready => match ($this->stringValue($task->payload['workflow_wait_kind'] ?? null)) {
                'update' => 'Workflow task ready to apply accepted update.',
                'signal' => $this->stringValue($task->payload['resume_source_kind'] ?? null) === 'timer'
                    ? 'Workflow task ready to apply signal timeout.'
                    : 'Workflow task ready to apply accepted signal.',
                'condition' => 'Workflow task ready to apply condition timeout.',
                default => 'Workflow task ready to resume the selected run.',
            },
            TaskStatus::Leased => match ($this->stringValue($task->payload['workflow_wait_kind'] ?? null)) {
                'update' => 'Workflow task leased to apply accepted update.',
                'signal' => $this->stringValue($task->payload['resume_source_kind'] ?? null) === 'timer'
                    ? 'Workflow task leased to apply signal timeout.'
                    : 'Workflow task leased to apply accepted signal.',
                'condition' => 'Workflow task leased to apply condition timeout.',
                default => 'Workflow task leased to a worker.',
            },
            default => 'Workflow task is not pending.',
        };
    }

    /**
     * @return array<string, mixed>
     */
    private function execution(
        WorkflowRun $run,
        ?WorkflowRunSummary $summary,
        ?array $lastEvent,
        ?array $nextScheduledEvent,
    ): array {
        return $this->compact([
            'status' => $run->status?->value,
            'status_bucket' => $summary?->status_bucket,
            'is_terminal' => $run->status?->isTerminal() ?? false,
            'workflow_type' => $run->workflow_type,
            'task_queue' => $run->queue,
            'compatibility' => $run->compatibility,
            'run_number' => (int) $run->run_number,
            'started_at' => $this->timestamp($run->started_at),
            'closed_at' => $this->timestamp($run->closed_at),
            'last_progress_at' => $this->timestamp($run->last_progress_at),
            'wait_kind' => $summary?->wait_kind,
            'wait_reason' => $summary?->wait_reason,
            'liveness_state' => $summary?->liveness_state,
            'liveness_reason' => $summary?->liveness_reason,
            'repair_attention' => $summary === null ? null : (bool) $summary->repair_attention,
            'task_problem' => $summary === null ? null : (bool) $summary->task_problem,
            'task_problem_badge' => $summary?->task_problem_badge,
            'last_event' => $lastEvent,
            'next_scheduled_event' => $nextScheduledEvent,
        ]);
    }

    /**
     * @param  list<array<string, mixed>>  $tasks
     * @return array<string, mixed>|null
     */
    private function nextScheduledEvent(?WorkflowRunSummary $summary, array $tasks): ?array
    {
        if ($summary instanceof WorkflowRunSummary && $summary->next_task_id !== null) {
            $nextTask = Arr::first($tasks, static fn (array $task): bool => ($task['id'] ?? null) === $summary->next_task_id);

            return $this->compact([
                'source' => 'run_summary',
                'task_id' => $summary->next_task_id,
                'task_type' => $summary->next_task_type,
                'task_status' => $summary->next_task_status,
                'available_at' => $this->timestamp($summary->next_task_at),
                'consecutive_fault_count' => $nextTask['consecutive_fault_count'] ?? null,
                'lease_expires_at' => $this->timestamp($summary->next_task_lease_expires_at),
                'wait_deadline_at' => $this->timestamp($summary->wait_deadline_at),
            ]);
        }

        foreach ($tasks as $task) {
            $availableAt = $this->timestamp($task['available_at'] ?? null)
                ?? $this->timestamp($task['lease_expires_at'] ?? null)
                ?? $this->timestamp($task['timer_fire_at'] ?? null);

            if ($availableAt === null) {
                continue;
            }

            return $this->compact([
                'source' => 'open_task',
                'task_id' => $task['id'] ?? null,
                'task_type' => $task['type'] ?? null,
                'task_status' => $task['status'] ?? null,
                'available_at' => $availableAt,
                'consecutive_fault_count' => $task['consecutive_fault_count'] ?? null,
            ]);
        }

        return null;
    }

    /**
     * @return array<string, mixed>|null
     */
    private function lastEvent(WorkflowRun $run, bool $includePayload): ?array
    {
        /** @var WorkflowHistoryEvent|null $event */
        $event = WorkflowHistoryEvent::query()
            ->where('workflow_run_id', $run->id)
            ->orderByDesc('sequence')
            ->first();

        if (! $event instanceof WorkflowHistoryEvent) {
            return null;
        }

        $payload = is_array($event->payload) ? $event->payload : [];
        $payloadJson = $this->diagnosticPayloadJson($payload);

        return $this->compact([
            'sequence' => (int) $event->sequence,
            'event_type' => $event->event_type?->value ?? $event->event_type,
            'timestamp' => $this->timestamp($event->recorded_at),
            'payload_summary' => $this->lastEventPayloadSummary($payload, $payloadJson, $includePayload),
            'payload_preview' => $includePayload ? $this->lastEventPayloadPreview($payloadJson) : null,
        ]);
    }

    /**
     * @param  array<string, mixed>  $payload
     * @return array<string, mixed>
     */
    private function lastEventPayloadSummary(array $payload, string $payloadJson, bool $included): array
    {
        $keys = array_map(
            static fn (int|string $key): string => (string) $key,
            array_keys($payload),
        );

        return [
            'included' => $included,
            'encoding' => 'json',
            'size_bytes' => strlen($payloadJson),
            'top_level_type' => array_is_list($payload) ? 'list' : 'object',
            'top_level_key_count' => count($payload),
            'top_level_keys' => array_slice($keys, 0, self::LAST_EVENT_PAYLOAD_KEY_LIMIT),
            'top_level_keys_truncated' => count($keys) > self::LAST_EVENT_PAYLOAD_KEY_LIMIT,
            'preview_max_bytes' => self::LAST_EVENT_PAYLOAD_PREVIEW_BYTES,
        ];
    }

    /**
     * @return array<string, mixed>
     */
    private function lastEventPayloadPreview(string $payloadJson): array
    {
        return [
            'encoding' => 'json',
            'size_bytes' => strlen($payloadJson),
            'max_bytes' => self::LAST_EVENT_PAYLOAD_PREVIEW_BYTES,
            'truncated' => strlen($payloadJson) > self::LAST_EVENT_PAYLOAD_PREVIEW_BYTES,
            'data' => substr($payloadJson, 0, self::LAST_EVENT_PAYLOAD_PREVIEW_BYTES),
        ];
    }

    /**
     * @param  array<string, mixed>  $payload
     */
    private function diagnosticPayloadJson(array $payload): string
    {
        try {
            return json_encode(
                $payload,
                JSON_THROW_ON_ERROR | JSON_INVALID_UTF8_SUBSTITUTE | JSON_UNESCAPED_SLASHES,
            );
        } catch (\JsonException) {
            return '{}';
        }
    }

    /**
     * @param  array<string, mixed>  $task
     * @return array<string, mixed>
     */
    private function task(array $task): array
    {
        return $this->compact([
            'task_id' => $task['id'] ?? null,
            'task_type' => $task['type'] ?? null,
            'status' => $task['status'] ?? null,
            'transport_state' => $task['transport_state'] ?? null,
            'summary' => $task['summary'] ?? null,
            'queue' => $task['queue'] ?? null,
            'compatibility' => $task['compatibility'] ?? null,
            'compatibility_supported' => $task['compatibility_supported'] ?? null,
            'compatibility_reason' => $task['compatibility_reason'] ?? null,
            'compatibility_supported_in_fleet' => $task['compatibility_supported_in_fleet'] ?? null,
            'compatibility_fleet_reason' => $task['compatibility_fleet_reason'] ?? null,
            'available_at' => $this->timestamp($task['available_at'] ?? null),
            'leased_at' => $this->timestamp($task['leased_at'] ?? null),
            'lease_owner' => $task['lease_owner'] ?? null,
            'lease_expires_at' => $this->timestamp($task['lease_expires_at'] ?? null),
            'lease_expired' => $task['lease_expired'] ?? null,
            'attempt_count' => $task['attempt_count'] ?? null,
            'consecutive_fault_count' => $task['consecutive_fault_count'] ?? null,
            'repair_count' => $task['repair_count'] ?? null,
            'dispatch_failed' => $task['dispatch_failed'] ?? null,
            'dispatch_overdue' => $task['dispatch_overdue'] ?? null,
            'claim_failed' => $task['claim_failed'] ?? null,
            'last_error' => $task['last_error'] ?? null,
            'last_dispatch_error' => $task['last_dispatch_error'] ?? null,
            'last_claim_error' => $task['last_claim_error'] ?? null,
            'repair_available_at' => $this->timestamp($task['repair_available_at'] ?? null),
            'workflow_wait_kind' => $task['workflow_wait_kind'] ?? null,
            'workflow_open_wait_id' => $task['workflow_open_wait_id'] ?? null,
            'workflow_resume_source_kind' => $task['workflow_resume_source_kind'] ?? null,
            'workflow_resume_source_id' => $task['workflow_resume_source_id'] ?? null,
            'replay_blocked' => $task['replay_blocked'] ?? null,
            'replay_blocked_reason' => $task['replay_blocked_reason'] ?? null,
            'task_missing' => $task['task_missing'] ?? null,
            'expected_task_id' => $task['expected_task_id'] ?? null,
            'synthetic' => $task['synthetic'] ?? null,
        ]);
    }

    /**
     * @return list<array<string, mixed>>
     */
    private function pendingActivities(WorkflowRun $run): array
    {
        return ActivityExecution::query()
            ->where('workflow_run_id', $run->id)
            ->whereIn('status', [ActivityStatus::Pending->value, ActivityStatus::Running->value])
            ->orderBy('started_at')
            ->orderBy('sequence')
            ->orderBy('id')
            ->take(self::TASK_LIMIT)
            ->get()
            ->map(function (ActivityExecution $execution) use ($run): array {
                $attempt = $this->currentAttempt($execution);

                return $this->compact([
                    'activity_execution_id' => $execution->id,
                    'activity_type' => $execution->activity_type,
                    'activity_class' => $execution->activity_class,
                    'status' => $execution->status?->value,
                    'queue' => $this->stringValue($execution->queue) ?? $this->stringValue($run->queue),
                    'attempt_count' => (int) $execution->attempt_count,
                    'current_attempt_id' => $execution->current_attempt_id,
                    'started_at' => $this->timestamp($execution->started_at),
                    'last_heartbeat_at' => $this->timestamp($execution->last_heartbeat_at),
                    'schedule_deadline_at' => $this->timestamp($execution->schedule_deadline_at),
                    'close_deadline_at' => $this->timestamp($execution->close_deadline_at),
                    'schedule_to_close_deadline_at' => $this->timestamp($execution->schedule_to_close_deadline_at),
                    'heartbeat_deadline_at' => $this->timestamp($execution->heartbeat_deadline_at),
                    'current_attempt' => $attempt,
                ]);
            })
            ->values()
            ->all();
    }

    /**
     * @return array<string, mixed>|null
     */
    private function currentAttempt(ActivityExecution $execution): ?array
    {
        $attempt = null;

        if (is_string($execution->current_attempt_id) && $execution->current_attempt_id !== '') {
            /** @var ActivityAttempt|null $attempt */
            $attempt = ActivityAttempt::query()
                ->where('workflow_run_id', $execution->workflow_run_id)
                ->whereKey($execution->current_attempt_id)
                ->first();
        }

        if (! $attempt instanceof ActivityAttempt) {
            /** @var ActivityAttempt|null $attempt */
            $attempt = ActivityAttempt::query()
                ->where('workflow_run_id', $execution->workflow_run_id)
                ->where('activity_execution_id', $execution->id)
                ->orderByDesc('attempt_number')
                ->orderByDesc('started_at')
                ->orderByDesc('id')
                ->first();
        }

        if (! $attempt instanceof ActivityAttempt) {
            return null;
        }

        $leaseExpiresAt = $this->carbon($attempt->lease_expires_at);

        return $this->compact([
            'activity_attempt_id' => $attempt->id,
            'attempt_number' => (int) $attempt->attempt_number,
            'status' => $attempt->status?->value,
            'lease_owner' => $attempt->lease_owner,
            'started_at' => $this->timestamp($attempt->started_at),
            'last_heartbeat_at' => $this->timestamp($attempt->last_heartbeat_at),
            'lease_expires_at' => $this->timestamp($attempt->lease_expires_at),
            'lease_expired' => $attempt->status === ActivityAttemptStatus::Running
                ? ($leaseExpiresAt?->lte(now()) ?? false)
                : false,
            'closed_at' => $this->timestamp($attempt->closed_at),
        ]);
    }

    /**
     * @return array<string, mixed>|null
     */
    private function taskQueue(string $namespace, string $queue): ?array
    {
        $detail = StandaloneWorkerVisibility::queueDetail(
            $namespace,
            $queue,
            WorkerRegistration::class,
            now(),
            $this->workerStaleAfterSeconds(),
        )->toArray();

        return $this->withDiagnosticPollerCounts($detail);
    }

    /**
     * @param  list<array<string, mixed>>  $pendingActivities
     * @return array<string, array<string, mixed>>
     */
    private function activityTaskQueues(string $namespace, array $pendingActivities): array
    {
        $queues = [];

        foreach ($pendingActivities as $activity) {
            $queue = $this->stringValue($activity['queue'] ?? null);

            if ($queue === null || isset($queues[$queue])) {
                continue;
            }

            $taskQueue = $this->taskQueue($namespace, $queue);

            if ($taskQueue !== null) {
                $queues[$queue] = $taskQueue;
            }
        }

        return $queues;
    }

    /**
     * @param  Collection<int, WorkflowFailure>  $failures
     * @return list<array<string, mixed>>
     */
    private function recentFailures(WorkflowRun $run, Collection $failures): array
    {
        $events = $this->failureEvents($run, $failures->pluck('id')->all());

        return $failures
            ->map(function (WorkflowFailure $failure) use ($run, $events): array {
                $event = $events->get($failure->id);

                return $this->compact([
                    'failure_id' => $failure->id,
                    'source_kind' => $failure->source_kind,
                    'source_id' => $failure->source_id,
                    'propagation_kind' => $failure->propagation_kind,
                    'failure_category' => $this->enumValue($failure->failure_category),
                    'exception_class' => $failure->exception_class,
                    'message' => $failure->message,
                    'non_retryable' => (bool) $failure->non_retryable,
                    'handled' => (bool) $failure->handled,
                    'created_at' => $this->timestamp($failure->created_at),
                    'supporting_event' => $event instanceof WorkflowHistoryEvent ? [
                        'state' => 'retained',
                        'sequence' => (int) $event->sequence,
                        'event_type' => $this->enumValue($event->event_type),
                        'recorded_at' => $this->timestamp($event->recorded_at),
                        'next_page_token' => HistoryPageToken::encode(max(0, (int) $event->sequence - 1)),
                    ] : [
                        'state' => $run->details_pruned_at === null ? 'unavailable' : 'pruned',
                    ],
                ]);
            })
            ->all();
    }

    /**
     * @param  list<string>  $failureIds
     * @return Collection<string, WorkflowHistoryEvent>
     */
    private function failureEvents(WorkflowRun $run, array $failureIds): Collection
    {
        if ($failureIds === []) {
            return collect();
        }

        // Aggregate only the requested failure identities. The result contains
        // at most ten scalar rows, even when the retained history is large.
        $references = WorkflowHistoryEvent::query()->toBase()
            ->where('workflow_run_id', $run->id)
            ->whereIn('payload->failure_id', $failureIds)
            ->whereIn('event_type', [
                HistoryEventType::ActivityFailed->value,
                HistoryEventType::ActivityTimedOut->value,
                HistoryEventType::ChildRunFailed->value,
                HistoryEventType::ChildRunCancelled->value,
                HistoryEventType::ChildRunTerminated->value,
                HistoryEventType::WorkflowFailed->value,
                HistoryEventType::WorkflowTimedOut->value,
                HistoryEventType::WorkflowCancelled->value,
                HistoryEventType::WorkflowTerminated->value,
                HistoryEventType::UpdateCompleted->value,
            ])
            ->select('payload->failure_id as failure_id')
            ->selectRaw('MAX(sequence) as sequence')
            ->groupBy('payload->failure_id')
            ->get();
        $failureBySequence = $references->pluck('failure_id', 'sequence');

        return WorkflowHistoryEvent::query()
            ->where('workflow_run_id', $run->id)
            ->whereIn('sequence', $failureBySequence->keys()->all())
            ->select(['id', 'workflow_run_id', 'sequence', 'event_type', 'recorded_at'])
            ->get()
            ->keyBy(fn (WorkflowHistoryEvent $event): string => (string) $failureBySequence->get($event->sequence));
    }

    /**
     * @return array<string, mixed>|null
     */
    private function latestWorkflowTaskFailure(WorkflowRun $run): ?array
    {
        $task = WorkflowTask::query()
            ->where('workflow_run_id', $run->id)
            ->where('task_type', TaskType::Workflow->value)
            ->where('status', TaskStatus::Failed->value)
            ->latest('updated_at')
            ->first();

        if (! $task instanceof WorkflowTask) {
            return null;
        }

        $payload = is_array($task->payload) ? $task->payload : [];

        return $this->compact([
            'task_id' => $task->id,
            'message' => $task->last_error,
            'type' => $this->stringValue(
                $payload['failure_type'] ?? $payload['replay_blocked_failure_type'] ?? null,
            ),
            'reason' => $this->stringValue($payload['failure_reason'] ?? null),
            'sequence' => is_int($payload['failure_sequence'] ?? null)
                ? $payload['failure_sequence']
                : null,
            'replay_blocked' => ($payload['replay_blocked'] ?? false) === true,
            'recorded_at' => $this->timestamp($task->updated_at),
        ]);
    }

    /**
     * @param  array<string, mixed>|null  $taskQueue
     * @return array<string, mixed>
     */
    private function compatibility(
        string $namespace,
        WorkflowRun $run,
        ?WorkflowRunSummary $summary,
        ?array $taskQueue,
    ): array {
        $compatibility = $this->stringValue($summary?->compatibility) ?? $this->stringValue($run->compatibility);
        $connection = $this->stringValue($summary?->connection) ?? $this->stringValue($run->connection);
        $queue = $this->stringValue($summary?->queue) ?? $this->stringValue($run->queue);

        return $this->compact([
            'run' => [
                'compatibility' => $run->compatibility,
                'summary_compatibility' => $summary?->compatibility,
                'task_queue' => $run->queue,
                'compatibility_supported_in_fleet' => $this->compatibilitySupportedInNamespaceFleet(
                    $namespace,
                    $compatibility,
                    $connection,
                    $queue,
                ),
                'compatibility_fleet_reason' => $this->compatibilityNamespaceFleetReason(
                    $namespace,
                    $compatibility,
                    $connection,
                    $queue,
                ),
            ],
            'task_queue_pollers' => is_array($taskQueue) ? ($taskQueue['pollers'] ?? []) : [],
            'namespace_worker_fleet' => StandaloneWorkerVisibility::fleetSummary($namespace),
        ]);
    }

    private function compatibilitySupportedInNamespaceFleet(
        string $namespace,
        ?string $compatibility,
        ?string $connection,
        ?string $queue,
    ): bool {
        if ($compatibility === null) {
            return true;
        }

        foreach (WorkerCompatibilityFleet::detailsForNamespace($namespace, $compatibility, $connection, $queue) as $worker) {
            if (($worker['supports_required'] ?? false) === true) {
                return true;
            }
        }

        return false;
    }

    private function compatibilityNamespaceFleetReason(
        string $namespace,
        ?string $compatibility,
        ?string $connection,
        ?string $queue,
    ): ?string {
        if ($compatibility === null || $this->compatibilitySupportedInNamespaceFleet($namespace, $compatibility, $connection, $queue)) {
            return null;
        }

        $advertised = [];
        foreach (WorkerCompatibilityFleet::detailsForNamespace($namespace, $compatibility, $connection, $queue) as $worker) {
            foreach (($worker['supported'] ?? []) as $marker) {
                if (is_string($marker) && trim($marker) !== '') {
                    $advertised[trim($marker)] = true;
                }
            }
        }
        ksort($advertised);

        $suffix = $advertised === []
            ? ''
            : ' Active workers there advertise ['.implode(', ', array_keys($advertised)).'].';

        return sprintf(
            'No active worker heartbeat for task queue [%s] advertises compatibility [%s].%s',
            $queue ?? 'default',
            $compatibility,
            $suffix,
        );
    }

    /**
     * @param  list<array<string, mixed>>  $pendingWorkflowTasks
     * @param  list<array<string, mixed>>  $pendingActivities
     * @param  array<string, mixed>|null  $taskQueue
     */
    private function diagnosticStatus(
        WorkflowRun $run,
        ?WorkflowRunSummary $summary,
        array $pendingWorkflowTasks,
        array $pendingActivities,
        ?array $taskQueue,
    ): string {
        if ($run->status?->isTerminal() === true) {
            return 'terminal';
        }

        if (($summary?->task_problem ?? false) || ($summary?->repair_attention ?? false)) {
            return 'needs_attention';
        }

        if ($pendingWorkflowTasks !== [] || $pendingActivities !== []) {
            return 'pending_work';
        }

        if (is_string($summary?->wait_kind) && $summary->wait_kind !== '') {
            return 'waiting';
        }

        if ((int) data_get($taskQueue, 'stats.approximate_backlog_count', 0) > 0) {
            return 'queue_backlog';
        }

        return 'running';
    }

    /**
     * @param  array<string, mixed>  $payload
     * @return list<array<string, mixed>>
     */
    private function findings(array $payload): array
    {
        $findings = [];
        $pendingTasks = $payload['pending_workflow_tasks'] ?? [];
        $pendingActivities = $payload['pending_activities'] ?? [];
        $activityTaskQueues = is_array($payload['activity_task_queues'] ?? null)
            ? $payload['activity_task_queues']
            : [];
        $taskQueue = $payload['task_queue'] ?? null;
        $activePollers = is_array($taskQueue)
            ? count($this->activePollers($taskQueue))
            : (int) data_get($payload, 'task_queue.stats.pollers.active_count', 0);
        $expiredWorkflowLeases = (int) data_get($payload, 'task_queue.stats.workflow_tasks.expired_lease_count', 0);
        $expiredActivityLeases = (int) data_get($payload, 'task_queue.stats.activity_tasks.expired_lease_count', 0);

        if (($pendingTasks !== [] || $pendingActivities !== []) && $activePollers === 0) {
            $findings[] = [
                'severity' => 'warning',
                'code' => 'no_active_pollers',
                'message' => 'The run has pending work but no active pollers on its task queue.',
            ];
        }

        $workflowTypeFinding = $this->pendingWorkflowTypeFinding(
            $pendingTasks,
            $taskQueue,
            data_get($payload, 'execution.workflow_type'),
        );

        if ($workflowTypeFinding !== null) {
            $findings[] = $workflowTypeFinding;
        }

        if ($expiredWorkflowLeases + $expiredActivityLeases > 0) {
            $findings[] = [
                'severity' => 'warning',
                'code' => 'expired_leases',
                'message' => 'The task queue has expired workflow or activity leases.',
            ];
        }

        if ((bool) data_get($payload, 'execution.task_problem', false)) {
            $historical = data_get($payload, 'execution.task_problem_badge.code') === 'history';
            $findings[] = [
                'severity' => $historical ? 'info' : 'warning',
                'code' => $historical ? 'task_recovery_history' : 'task_problem',
                'message' => $historical
                    ? 'The run previously needed workflow-task repair or replay recovery.'
                    : 'The run summary has a task problem flag.',
            ];
        }

        if ((bool) data_get($payload, 'execution.repair_attention', false)) {
            $findings[] = [
                'severity' => 'warning',
                'code' => 'repair_attention',
                'message' => 'The run needs repair attention.',
            ];
        }

        if (data_get($payload, 'execution.liveness_state') === 'workflow_replay_blocked') {
            $findings[] = [
                'severity' => 'error',
                'code' => 'workflow_replay_blocked',
                'message' => data_get($payload, 'execution.liveness_reason', 'Workflow replay is blocked.'),
            ];
        }

        foreach ($pendingTasks as $task) {
            if (($task['replay_blocked'] ?? false) === true) {
                $findings[] = [
                    'severity' => 'error',
                    'code' => 'workflow_replay_blocked',
                    'message' => 'A pending workflow task is replay-blocked.',
                ];

                break;
            }
        }

        foreach ($pendingTasks as $task) {
            $compatibility = $this->stringValue($task['compatibility'] ?? null);

            if (
                $compatibility === null
                || ($task['compatibility_supported_in_fleet'] ?? true) === true
            ) {
                continue;
            }

            $findings[] = [
                'severity' => 'error',
                'code' => 'no_compatible_worker',
                'message' => sprintf(
                    'A workflow task requires compatibility [%s], but no active worker on its task queue advertises that marker.',
                    $compatibility,
                ),
                'task_id' => $this->stringValue($task['task_id'] ?? null),
                'task_queue' => $this->stringValue($task['queue'] ?? null),
                'compatibility' => $compatibility,
                'compatibility_fleet_reason' => $this->stringValue($task['compatibility_fleet_reason'] ?? null),
            ];

            break;
        }

        foreach ($this->pendingActivityQueueFindings($pendingActivities, $activityTaskQueues) as $finding) {
            $findings[] = $finding;
        }

        return $findings;
    }

    /**
     * @return array<string, mixed>|null
     */
    private function pendingWorkflowTypeFinding(
        mixed $pendingTasks,
        mixed $taskQueue,
        mixed $requestedWorkflowType,
    ): ?array {
        $workflowType = $this->stringValue($requestedWorkflowType);

        if ($workflowType === null || ! is_array($pendingTasks) || ! is_array($taskQueue)) {
            return null;
        }

        $activePollers = $this->activePollers($taskQueue);

        if ($activePollers === []) {
            return null;
        }

        foreach ($pendingTasks as $task) {
            if (! is_array($task) || ! $this->workflowTaskCanBeClaimed($task)) {
                continue;
            }

            $queue = $this->stringValue($task['queue'] ?? null)
                ?? $this->stringValue($taskQueue['name'] ?? null);

            if ($queue === null || $queue !== $this->stringValue($taskQueue['name'] ?? null)) {
                continue;
            }

            foreach ($activePollers as $poller) {
                if ($this->pollerSupportsWorkflow($poller, $workflowType)) {
                    return null;
                }
            }

            return [
                'severity' => 'warning',
                'code' => 'pending_workflow_type_unsupported',
                'message' => sprintf(
                    'Workflow type [%s] is pending on task queue [%s], but no active poller on that queue advertises that exact workflow type. Workflow type matching is exact and case-sensitive; register and start a worker that advertises [%s] on [%s].',
                    $workflowType,
                    $queue,
                    $workflowType,
                    $queue,
                ),
                'task_id' => $this->stringValue($task['task_id'] ?? null),
                'task_queue' => $queue,
                'workflow_type' => $workflowType,
                'workflow_type_match' => 'exact_case_sensitive',
                ...$this->boundedWorkflowWorkerSummary($activePollers),
            ];
        }

        return null;
    }

    /**
     * @param  array<string, mixed>  $task
     */
    private function workflowTaskCanBeClaimed(array $task): bool
    {
        return ($task['status'] ?? null) === TaskStatus::Ready->value
            && ($task['task_missing'] ?? false) !== true
            && ($task['dispatch_failed'] ?? false) !== true
            && ($task['claim_failed'] ?? false) !== true
            && ($task['lease_expired'] ?? false) !== true;
    }

    /**
     * @param  list<array<string, mixed>>  $activePollers
     * @return array<string, mixed>
     */
    private function boundedWorkflowWorkerSummary(array $activePollers): array
    {
        return [
            'active_worker_count' => count($activePollers),
            'active_worker_limit' => self::FINDING_WORKER_LIMIT,
            'active_workers_truncated' => count($activePollers) > self::FINDING_WORKER_LIMIT,
            'active_workers' => array_values(array_map(
                function (array $poller): array {
                    $supportedTypes = $this->stringList($poller['supported_workflow_types'] ?? null);

                    return array_filter([
                        'worker_id' => $this->stringValue($poller['worker_id'] ?? null),
                        'runtime' => $this->stringValue($poller['runtime'] ?? null),
                        'supported_workflow_types' => array_slice($supportedTypes, 0, self::FINDING_WORKFLOW_TYPE_LIMIT),
                        'supported_workflow_type_count' => count($supportedTypes),
                        'supported_workflow_type_limit' => self::FINDING_WORKFLOW_TYPE_LIMIT,
                        'supported_workflow_types_truncated' => count($supportedTypes) > self::FINDING_WORKFLOW_TYPE_LIMIT,
                    ], static fn (mixed $value): bool => $value !== null);
                },
                array_slice($activePollers, 0, self::FINDING_WORKER_LIMIT),
            )),
        ];
    }

    /**
     * @param  array<string, mixed>  $activityTaskQueues
     * @return list<array<string, mixed>>
     */
    private function pendingActivityQueueFindings(mixed $pendingActivities, array $activityTaskQueues): array
    {
        if (! is_array($pendingActivities)) {
            return [];
        }

        $findings = [];
        $seen = [];

        foreach ($pendingActivities as $activity) {
            if (! is_array($activity)) {
                continue;
            }

            $queue = $this->stringValue($activity['queue'] ?? null);
            $activityType = $this->stringValue($activity['activity_type'] ?? null);

            if ($queue === null || $activityType === null) {
                continue;
            }

            $key = $queue.'|'.$activityType;

            if (isset($seen[$key])) {
                continue;
            }

            $seen[$key] = true;
            $queueDetail = $activityTaskQueues[$queue] ?? null;
            $activePollers = is_array($queueDetail)
                ? $this->activePollers($queueDetail)
                : [];

            if ($activePollers === []) {
                $findings[] = [
                    'severity' => 'warning',
                    'code' => 'pending_activity_queue_without_active_pollers',
                    'message' => sprintf(
                        'Activity [%s] is pending on task queue [%s], but that queue has no active pollers.',
                        $activityType,
                        $queue,
                    ),
                    'task_queue' => $queue,
                    'activity_type' => $activityType,
                    'activity_execution_id' => $this->stringValue($activity['activity_execution_id'] ?? null),
                ];

                continue;
            }

            $supportingPollers = array_values(array_filter(
                $activePollers,
                fn (array $poller): bool => $this->pollerSupportsActivity($poller, $activityType),
            ));

            if ($supportingPollers !== []) {
                continue;
            }

            $findings[] = [
                'severity' => 'warning',
                'code' => 'pending_activity_type_unsupported',
                'message' => sprintf(
                    'Activity [%s] is pending on task queue [%s], but no active poller on that queue advertises that activity type.',
                    $activityType,
                    $queue,
                ),
                'task_queue' => $queue,
                'activity_type' => $activityType,
                'activity_execution_id' => $this->stringValue($activity['activity_execution_id'] ?? null),
                'active_workers' => array_values(array_map(
                    fn (array $poller): array => $this->compact([
                        'worker_id' => $this->stringValue($poller['worker_id'] ?? null),
                        'runtime' => $this->stringValue($poller['runtime'] ?? null),
                        'supported_activity_types' => $this->stringList($poller['supported_activity_types'] ?? null),
                    ]),
                    $activePollers,
                )),
            ];
        }

        return $findings;
    }

    /**
     * @param  array<string, mixed>  $queueDetail
     * @return list<array<string, mixed>>
     */
    private function activePollers(array $queueDetail): array
    {
        $pollers = $queueDetail['pollers'] ?? [];

        if (! is_array($pollers)) {
            return [];
        }

        return array_values(array_filter(
            $pollers,
            static fn (mixed $poller): bool => is_array($poller)
                && ($poller['is_stale'] ?? false) !== true
                && (($poller['status'] ?? 'active') === 'active'),
        ));
    }

    /**
     * @param  array<string, mixed>  $queueDetail
     * @return array<string, mixed>
     */
    private function withDiagnosticPollerCounts(array $queueDetail): array
    {
        $stats = $queueDetail['stats'] ?? [];

        if (! is_array($stats)) {
            return $queueDetail;
        }

        $pollerStats = $stats['pollers'] ?? [];

        if (! is_array($pollerStats)) {
            $pollerStats = [];
        }

        $pollerStats['active_count'] = count($this->activePollers($queueDetail));
        $stats['pollers'] = $pollerStats;
        $queueDetail['stats'] = $stats;

        return $queueDetail;
    }

    /**
     * @param  array<string, mixed>  $poller
     */
    private function pollerSupportsActivity(array $poller, string $activityType): bool
    {
        return in_array($activityType, $this->stringList($poller['supported_activity_types'] ?? null), true);
    }

    /**
     * @param  array<string, mixed>  $poller
     */
    private function pollerSupportsWorkflow(array $poller, string $workflowType): bool
    {
        return in_array($workflowType, $this->stringList($poller['supported_workflow_types'] ?? null), true);
    }

    /**
     * @return list<string>
     */
    private function stringList(mixed $value): array
    {
        if (! is_array($value)) {
            return [];
        }

        return array_values(array_filter(
            array_map(
                fn (mixed $entry): ?string => $this->stringValue($entry),
                $value,
            ),
            static fn (?string $entry): bool => $entry !== null,
        ));
    }

    private function workerStaleAfterSeconds(): int
    {
        $configured = config('server.workers.stale_after_seconds');
        $pollingTimeout = config('server.polling.timeout');

        return StandaloneWorkerVisibility::staleAfterSeconds(
            is_numeric($configured) ? (int) $configured : null,
            is_numeric($pollingTimeout) ? (int) $pollingTimeout : null,
        );
    }

    /**
     * @param  array<string, mixed>  $values
     * @return array<string, mixed>
     */
    private function compact(array $values): array
    {
        return array_filter($values, static fn (mixed $value): bool => $value !== null && $value !== []);
    }

    private function timestamp(mixed $value): ?string
    {
        return $this->carbon($value)?->toJSON();
    }

    private function enumValue(mixed $value): mixed
    {
        return $value instanceof \BackedEnum ? $value->value : $value;
    }

    private function carbon(mixed $value): ?CarbonInterface
    {
        if ($value instanceof CarbonInterface) {
            return $value;
        }

        if ($value instanceof \DateTimeInterface) {
            return Carbon::instance($value);
        }

        if (! is_string($value) || trim($value) === '') {
            return null;
        }

        try {
            return Carbon::parse($value);
        } catch (\Throwable) {
            return null;
        }
    }

    private function stringValue(mixed $value): ?string
    {
        if (! is_string($value)) {
            return null;
        }

        $value = trim($value);

        return $value === '' ? null : $value;
    }
}
