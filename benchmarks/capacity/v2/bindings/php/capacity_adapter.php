#!/usr/bin/env php
<?php

declare(strict_types=1);

use DurableWorkflow\Client;
use DurableWorkflow\Worker;
use DurableWorkflow\Worker\ActivityContext;
use DurableWorkflow\Worker\QueryContext;
use DurableWorkflow\Worker\WorkflowContext;
use DurableWorkflow\WorkflowHandle;

const CAPACITY_WORKFLOW_TYPES = [
    'simple-start-complete' => 'capacity.v1.simple',
    'one-activity' => 'capacity.v1.one_activity',
    'multiple-activities' => 'capacity.v1.multiple_activities',
    'timer' => 'capacity.v1.timer',
    'signal' => 'capacity.v1.signal',
    'child-workflow-fanout' => 'capacity.v1.child_parent',
    'replay-heavy-history' => 'capacity.v1.replay_heavy',
    'query-inspection' => 'capacity.v1.queryable_counter',
    'mixed' => 'capacity.v1.mixed_selector',
];

function capacityAdapterDescriptor(): array
{
    $path = __DIR__.'/adapter.json';
    $descriptor = json_decode((string) file_get_contents($path), true, flags: JSON_THROW_ON_ERROR);
    if (! is_array($descriptor)) {
        throw new RuntimeException("{$path} must contain an object.");
    }

    return $descriptor;
}

function capacityAutoload(): void
{
    foreach ([__DIR__.'/vendor/autoload.php', dirname(__DIR__, 5).'/vendor/autoload.php'] as $candidate) {
        if (is_file($candidate)) {
            require $candidate;

            return;
        }
    }

    throw new RuntimeException('Install the exact Composer artifacts before running the PHP adapter.');
}

function capacityEnvironment(string $name, ?string $fallback = null): ?string
{
    $value = getenv($name);
    if (is_string($value) && trim($value) !== '') {
        return trim($value);
    }

    return $fallback;
}

function capacityClient(bool $worker): Client
{
    $runtimeUrl = capacityEnvironment('DURABLE_WORKFLOW_RUNTIME_URL');
    if ($runtimeUrl === null) {
        throw new RuntimeException('Set DURABLE_WORKFLOW_RUNTIME_URL.');
    }
    $sharedToken = capacityEnvironment('DURABLE_WORKFLOW_TOKEN');

    return new Client(
        $runtimeUrl,
        namespace: capacityEnvironment('DURABLE_WORKFLOW_NAMESPACE', 'default') ?? 'default',
        token: $sharedToken,
        controlToken: $sharedToken === null && ! $worker
            ? capacityEnvironment('DURABLE_WORKFLOW_CLIENT_TOKEN')
            : null,
        workerToken: $sharedToken === null && $worker
            ? capacityEnvironment('DURABLE_WORKFLOW_WORKER_TOKEN')
            : null,
    );
}

/** @return array<string, mixed> */
function capacityRequest(mixed $value): array
{
    return is_array($value) ? $value : [];
}

function capacityBlob(array $request): string
{
    return is_string($request['blob'] ?? null) ? $request['blob'] : '';
}

function capacityResultBlob(array $request): string
{
    return is_string($request['result_blob'] ?? null)
        ? $request['result_blob']
        : capacityBlob($request);
}

/** @return array{workflow_input_bytes: int, workflow_result_bytes: int, activity_input_bytes: int, activity_result_bytes: int, signal_bytes: int} */
function capacityPayloadContract(array $request): array
{
    $candidate = $request['payload_contract'] ?? null;
    if (! is_array($candidate)) {
        throw new InvalidArgumentException('Capacity workload omitted its payload contract.');
    }
    $contract = [];
    foreach (['workflow_input_bytes', 'workflow_result_bytes', 'activity_input_bytes', 'activity_result_bytes', 'signal_bytes'] as $field) {
        $size = $candidate[$field] ?? null;
        if (! is_int($size) || $size < 0) {
            throw new InvalidArgumentException("Capacity payload contract has invalid {$field}.");
        }
        $contract[$field] = $size;
    }

    return $contract;
}

function capacityRequireUtf8Size(mixed $value, int $expected, string $boundary): string
{
    if (! is_string($value)) {
        throw new InvalidArgumentException("{$boundary} must be a string.");
    }
    $actual = strlen($value);
    if ($actual !== $expected) {
        throw new InvalidArgumentException("{$boundary} must contain {$expected} UTF-8 bytes; observed {$actual}.");
    }

    return $value;
}

function capacitySizedAscii(string $seed, int $size): string
{
    if ($seed === '' || preg_match('/[^\x20-\x7E]/', $seed) === 1) {
        throw new InvalidArgumentException('Capacity payload expansion requires a non-empty ASCII seed.');
    }

    return substr(str_repeat($seed, intdiv($size, strlen($seed)) + 1), 0, $size);
}

function capacityInitialActivityInput(array $request): string
{
    $contract = capacityPayloadContract($request);
    $workflowInput = capacityRequireUtf8Size(
        capacityBlob($request),
        $contract['workflow_input_bytes'],
        'Workflow input',
    );

    return capacityRequireUtf8Size($workflowInput, $contract['activity_input_bytes'], 'Activity input');
}

function capacityCheckedActivityResult(mixed $value, array $contract): string
{
    return capacityRequireUtf8Size($value, (int) $contract['activity_result_bytes'], 'Activity result');
}

function capacityOneActivityWorkflow(WorkflowContext $context, array $request): string
{
    $contract = capacityPayloadContract($request);
    $result = $context->activity('capacity.v1.echo', [capacityInitialActivityInput($request)]);

    return capacityCheckedActivityResult($result, $contract);
}

function capacityHashWorkflow(WorkflowContext $context, array $request): string
{
    $contract = capacityPayloadContract($request);
    $digest = capacityInitialActivityInput($request);
    for ($index = 0; $index < 5; $index++) {
        $digest = capacityCheckedActivityResult(
            $context->activity('capacity.v1.hash', [$digest]),
            $contract,
        );
        if ($index < 4) {
            $digest = capacitySizedAscii($digest, $contract['activity_input_bytes']);
        }
    }

    return $digest;
}

function capacitySignalWorkflow(WorkflowContext $context, array $request = []): int
{
    $context->waitCondition(
        static fn (): bool => count($context->signals('capacity.v1.append')) >= 4,
        'capacity.v1.four-ordered-signals',
    );
    $signals = $context->signals('capacity.v1.append');

    $sequences = array_map(
        static fn (array $arguments): int => (int) ($arguments[0] ?? -1),
        array_slice($signals, 0, 4),
    );
    if ($sequences !== [0, 1, 2, 3]) {
        throw new RuntimeException('capacity.v1.append signals must retain sequence 0 through 3.');
    }

    return count($signals);
}

function capacityReplayWorkflow(WorkflowContext $context, array $request = []): int
{
    for ($index = 0; $index < 500; $index++) {
        $context->sideEffect(static fn (): int => $index);
    }

    return 500;
}

function capacityQueryWorkflow(WorkflowContext $context, array $request = []): int
{
    $context->waitCondition(
        static fn (): bool => $context->signals('capacity.v1.finish') !== [],
        'capacity.v1.finish-query-workflow',
    );

    return 0;
}

function capacityChildFanoutWorkflow(WorkflowContext $context, array $request): int
{
    $taskQueue = is_string($request['task_queue'] ?? null) ? trim($request['task_queue']) : '';
    if ($taskQueue === '') {
        throw new InvalidArgumentException('Child fanout workload omitted its task queue.');
    }

    $children = [];
    for ($index = 0; $index < 10; $index++) {
        $children[] = $context->deferChildWorkflow(
            'capacity.v1.child_leaf',
            [$index],
            ['queue' => $taskQueue],
        );
    }

    return array_sum(array_map('intval', $context->all($children)));
}

function capacityMixedWorkflow(WorkflowContext $context, array $request): mixed
{
    $shape = is_string($request['shape'] ?? null) ? $request['shape'] : '';

    return match ($shape) {
        'simple-start-complete' => capacityResultBlob($request),
        'one-activity' => capacityOneActivityWorkflow($context, $request),
        'multiple-activities' => capacityHashWorkflow($context, $request),
        'timer' => capacityTimerWorkflow($context),
        'signal' => capacitySignalWorkflow($context),
        'child-workflow-fanout' => capacityChildFanoutWorkflow($context, $request),
        'replay-heavy-history' => capacityReplayWorkflow($context),
        'query-inspection' => capacityQueryWorkflow($context),
        default => throw new RuntimeException("Unsupported mixed workload shape: {$shape}"),
    };
}

function capacityTimerWorkflow(WorkflowContext $context, array $request = []): string
{
    $context->sleep(1);

    return 'capacity.timer';
}

function capacityConfiguredWorker(): Worker
{
    $taskQueue = capacityEnvironment('DURABLE_WORKFLOW_TASK_QUEUE');
    if ($taskQueue === null) {
        throw new RuntimeException('Set DURABLE_WORKFLOW_TASK_QUEUE.');
    }

    $worker = Worker::create(capacityClient(true), $taskQueue)
        ->registerWorkflow(
            'capacity.v1.simple',
            static fn (WorkflowContext $context, array $request): string => capacityResultBlob($request),
        )
        ->registerWorkflow(
            'capacity.v1.one_activity',
            capacityOneActivityWorkflow(...),
        )
        ->registerWorkflow('capacity.v1.multiple_activities', capacityHashWorkflow(...))
        ->registerWorkflow(
            'capacity.v1.timer',
            capacityTimerWorkflow(...),
        )
        ->registerWorkflow('capacity.v1.signal', capacitySignalWorkflow(...))
        ->declareSignal(
            'capacity.v1.signal',
            'capacity.v1.append',
            static fn (int $sequence, string $payload): int => $sequence,
        );

    $worker
        ->registerWorkflow('capacity.v1.child_parent', capacityChildFanoutWorkflow(...))
        ->registerWorkflow(
            'capacity.v1.child_leaf',
            static fn (WorkflowContext $context, int $index): int => $index,
        )
        ->registerWorkflow('capacity.v1.replay_heavy', capacityReplayWorkflow(...))
        ->registerWorkflow('capacity.v1.queryable_counter', capacityQueryWorkflow(...))
        ->declareSignal('capacity.v1.queryable_counter', 'capacity.v1.finish')
        ->registerQuery(
            'capacity.v1.queryable_counter',
            'capacity.v1.inspect_counter',
            static fn (QueryContext $context): int => count($context->events('CounterIncremented')),
        )
        ->registerWorkflow('capacity.v1.mixed_selector', capacityMixedWorkflow(...))
        ->declareSignal(
            'capacity.v1.mixed_selector',
            'capacity.v1.append',
            static fn (int $sequence, string $payload): int => $sequence,
        )
        ->declareSignal('capacity.v1.mixed_selector', 'capacity.v1.finish')
        ->registerQuery(
            'capacity.v1.mixed_selector',
            'capacity.v1.inspect_counter',
            static fn (QueryContext $context): int => count($context->events('CounterIncremented')),
        )
        ->registerActivity(
            'capacity.v1.echo',
            static fn (ActivityContext $context, string $payload): string => $payload,
        )
        ->registerActivity(
            'capacity.v1.hash',
            static fn (ActivityContext $context, string $payload): string => hash('sha256', $payload),
        );

    return $worker;
}

function capacityWorker(): void
{
    capacityConfiguredWorker()->run();
}

/**
 * @param  array<string, mixed>  $command
 * @param  array<string, WorkflowHandle>  $handles
 */
function capacityClientCommand(Client $client, array $command, array &$handles): array
{
    $operation = is_string($command['operation'] ?? null) ? $command['operation'] : '';
    $workflowId = is_string($command['workflow_id'] ?? null) ? $command['workflow_id'] : '';
    if ($workflowId === '') {
        throw new InvalidArgumentException('Every client operation requires workflow_id.');
    }
    $started = hrtime(true);
    $result = null;
    $runId = null;

    if ($operation === 'start') {
        $cellId = is_string($command['cell_id'] ?? null) ? $command['cell_id'] : '';
        $workflowType = CAPACITY_WORKFLOW_TYPES[$cellId] ?? null;
        $taskQueue = is_string($command['task_queue'] ?? null) ? $command['task_queue'] : '';
        if ($workflowType === null || $taskQueue === '') {
            throw new InvalidArgumentException('start requires a declared cell_id and task_queue.');
        }
        $payload = capacityRequest($command['payload'] ?? null);
        $payload['task_queue'] = $taskQueue;
        $handle = $client->startWorkflow($workflowType, $workflowId, $taskQueue, [$payload]);
        $handles[$workflowId] = $handle;
        $runId = $handle->selectedRunId;
    } elseif ($operation === 'signal') {
        $name = is_string($command['name'] ?? null) ? $command['name'] : '';
        $arguments = is_array($command['arguments'] ?? null) ? array_values($command['arguments']) : [];
        $client->workflowHandle($workflowId)->signal($name, $arguments);
    } elseif ($operation === 'query') {
        $name = is_string($command['name'] ?? null) ? $command['name'] : '';
        $arguments = is_array($command['arguments'] ?? null) ? array_values($command['arguments']) : [];
        $result = $client->workflowHandle($workflowId)->query($name, $arguments);
    } elseif ($operation === 'result') {
        $timeout = is_numeric($command['timeout_seconds'] ?? null) ? (int) $command['timeout_seconds'] : 300;
        $result = ($handles[$workflowId] ?? $client->workflowHandle($workflowId))->result($timeout, 1);
    } else {
        throw new InvalidArgumentException("Unsupported client operation: {$operation}");
    }

    return [
        'ok' => true,
        'operation' => $operation,
        'workflow_id' => $workflowId,
        'run_id' => $runId,
        'elapsed_ms' => round((hrtime(true) - $started) / 1_000_000, 3),
        'result' => $result,
    ];
}

function capacityClientLoop(): void
{
    $client = capacityClient(false);
    $handles = [];
    while (($line = fgets(STDIN)) !== false) {
        try {
            $command = json_decode($line, true, flags: JSON_THROW_ON_ERROR);
            if (! is_array($command)) {
                throw new InvalidArgumentException('Each client command must be a JSON object.');
            }
            $response = capacityClientCommand($client, $command, $handles);
        } catch (Throwable $error) {
            $response = [
                'ok' => false,
                'error_type' => $error::class,
                'error' => $error->getMessage(),
            ];
        }
        echo json_encode($response, JSON_THROW_ON_ERROR | JSON_UNESCAPED_SLASHES).PHP_EOL;
        flush();
    }
}

/** @param array<string, mixed> $fixtures @return array<string, mixed> */
function capacityConformanceEvidence(array $fixtures): array
{
    $cases = [];
    foreach (($fixtures['payload_cases'] ?? []) as $fixture) {
        if (! is_array($fixture) || ! is_array($fixture['payload'] ?? null)) {
            throw new InvalidArgumentException('Payload fixture must contain a contract object.');
        }
        $contract = $fixture['payload'];
        $request = [
            'blob' => capacitySizedAscii('payload', (int) ($contract['workflow_input_bytes'] ?? -1)),
            'payload_contract' => $contract,
        ];
        $current = capacityInitialActivityInput($request);
        $inputSizes = [];
        $resultSizes = [];
        $activityCount = (int) ($fixture['activity_count'] ?? 0);
        for ($index = 0; $index < $activityCount; $index++) {
            $inputSizes[] = strlen($current);
            $result = match ($fixture['activity_type'] ?? null) {
                'capacity.v1.echo' => $current,
                'capacity.v1.hash' => hash('sha256', $current),
                default => throw new InvalidArgumentException('Unsupported fixture activity type.'),
            };
            $result = capacityCheckedActivityResult($result, capacityPayloadContract($request));
            $resultSizes[] = strlen($result);
            if ($index + 1 < $activityCount) {
                $current = capacitySizedAscii($result, capacityPayloadContract($request)['activity_input_bytes']);
            }
        }
        $cases[] = [
            'id' => $fixture['id'] ?? null,
            'activity_input_bytes' => $inputSizes,
            'activity_result_bytes' => $resultSizes,
        ];
    }

    return [
        'schema' => 'durable-workflow.capacity-workload-conformance-evidence/v1',
        'cases' => $cases,
    ];
}

if (realpath($_SERVER['SCRIPT_FILENAME'] ?? '') !== __FILE__) {
    return;
}

$mode = $argv[1] ?? '';
if ($mode === 'describe') {
    echo json_encode(capacityAdapterDescriptor(), JSON_THROW_ON_ERROR | JSON_UNESCAPED_SLASHES).PHP_EOL;
    exit(0);
}
if ($mode === 'conformance') {
    $fixturePath = $argv[2] ?? '';
    $fixtures = $fixturePath !== ''
        ? json_decode((string) file_get_contents($fixturePath), true, flags: JSON_THROW_ON_ERROR)
        : null;
    if (! is_array($fixtures)) {
        throw new InvalidArgumentException('Conformance requires a fixture object path.');
    }
    echo json_encode(capacityConformanceEvidence($fixtures), JSON_THROW_ON_ERROR | JSON_UNESCAPED_SLASHES).PHP_EOL;
    exit(0);
}

capacityAutoload();
if ($mode === 'worker') {
    capacityWorker();
} elseif ($mode === 'client') {
    capacityClientLoop();
} elseif ($mode === 'check') {
    $contracts = capacityConfiguredWorker()->contracts();
    $expected = array_values(array_unique(array_values(CAPACITY_WORKFLOW_TYPES)));
    $expected[] = 'capacity.v1.child_leaf';
    $declared = $contracts['workflows'] ?? [];
    if (array_diff($expected, is_array($declared) ? $declared : []) !== []) {
        throw new RuntimeException('The PHP adapter must register every capacity workflow type.');
    }
    echo 'capacity PHP adapter definitions are valid'.PHP_EOL;
} else {
    fwrite(STDERR, "usage: capacity_adapter.php describe|conformance|check|worker|client\n");
    exit(2);
}
