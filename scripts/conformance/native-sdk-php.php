<?php

declare(strict_types=1);

// Application fixture for native-sdk-published-artifacts.sh, run with the
// published durable-workflow/sdk package that the probe image installed from
// Packagist. `worker <queue>` serves the Counter workflow, the Nexus caller
// workflow and the Nexus service activity; `client` reads one JSON request on
// stdin and prints one JSON result.

require '/opt/php/vendor/autoload.php';

use DurableWorkflow\Client;
use DurableWorkflow\Codec\AvroPayloadCodec;
use DurableWorkflow\Model\ServiceOperationOptions;
use DurableWorkflow\Worker;
use DurableWorkflow\Worker\ActivityContext;
use DurableWorkflow\Worker\QueryContext;
use DurableWorkflow\Worker\WorkflowContext;

const COUNTER = 'conformance.native.counter';
const CALLER = 'conformance.native.nexus-caller';
const INVOICE = 'conformance.native.invoice';

function client(?string $namespace = null): Client
{
    return new Client(getenv('DW_NATIVE_SERVER_URL'), namespace: $namespace ?? (getenv('DW_NATIVE_NAMESPACE') ?: 'default'),
        token: getenv('DW_NATIVE_AUTH_TOKEN') ?: 'dev-token');
}

/** @return list<mixed> */
function arguments(AvroPayloadCodec $codec, mixed $raw): array
{
    if ($raw === null || $raw === '') {
        return [];
    }
    $decoded = (is_array($raw) || is_string($raw)) ? $codec->decodeEnvelope($raw) : $raw;

    return is_array($decoded) && array_is_list($decoded) ? $decoded : [$decoded];
}

/** The fixture's state from committed signals, in history order. */
function counterState(QueryContext $context, AvroPayloadCodec $codec): array
{
    $increments = [];
    $sets = [];
    foreach ($context->events('SignalReceived') as $event) {
        $payload = is_array($event['payload'] ?? null) ? $event['payload'] : [];
        $values = arguments($codec, $payload['arguments'] ?? $payload['value'] ?? $payload['input'] ?? null);
        match ($payload['signal_name'] ?? null) {
            'increment' => $increments[] = $values,
            'set' => $sets[] = $values[0],
            default => null,
        };
    }

    return state($increments, $sets);
}

function state(array $increments, array $sets): array
{
    $count = $sets === [] ? 0 : (int) end($sets);
    foreach ($increments as [$by]) {
        $count += (int) $by;
    }

    return ['count' => $count, 'increments' => $increments, 'sets' => $sets, 'runtime' => 'sdk-php'];
}

/** A failure as the published SDK surfaced it, with its HTTP status and reason. */
function failure(Throwable $error): array
{
    $view = ['ok' => false, 'error_class' => (new ReflectionClass($error))->getShortName(), 'message' => $error->getMessage()];
    for ($cause = $error; $cause !== null; $cause = $cause->getPrevious()) {
        foreach (['status', 'reason'] as $field) {
            if (!isset($view[$field]) && property_exists($cause, $field) && is_scalar($cause->{$field} ?? null)) {
                $view[$field] = $cause->{$field};
            }
        }
    }

    return $view;
}

function serviceView(DurableWorkflow\Model\ServiceOperationDescription $description): array
{
    return ['ok' => true, 'service_call_id' => $description->serviceCallId, 'status' => $description->status,
        'outcome' => $description->outcome, 'accepted' => $description->accepted, 'reason' => $description->reason, 'raw' => $description->raw];
}

function handleRequest(array $request): array
{
    $api = client($request['namespace'] ?? null);
    $handle = static fn () => $api->workflowHandle($request['workflow_id'], $request['run_id'] ?? null);
    $options = static fn (): ServiceOperationOptions => new ServiceOperationOptions(
        idempotencyKey: $request['idempotency_key'] ?? null);

    return match ($request['action']) {
        'start' => (static function () use ($api, $request): array {
            $started = $api->startWorkflow($request['workflow_type'] ?? COUNTER, $request['workflow_id'], $request['task_queue'],
                $request['input'] ?? []);

            return ['ok' => true, 'workflow_id' => $started->workflowId, 'run_id' => $started->selectedRunId];
        })(),
        'signal' => (static function () use ($handle, $request): array {
            $handle()->signal($request['signal'], $request['arguments'] ?? []);

            return ['ok' => true];
        })(),
        'query' => ['ok' => true, 'value' => $handle()->query($request['query'], $request['arguments'] ?? [])],
        'result' => ['ok' => true, 'value' => $handle()->result(timeoutSeconds: (float) ($request['timeout'] ?? 30))],
        'describe' => ['ok' => true, 'status' => $handle()->describe()->status ?? null],
        'service-start' => (static function () use ($api, $request, $options): array {
            $started = $api->startServiceOperation($request['endpoint'], $request['service'], $request['operation'],
                $request['arguments'] ?? null, $options());

            return serviceView($started->describe()) + ['handle_call_id' => $started->serviceCallId];
        })(),
        'service-execute' => serviceView($api->executeServiceOperation($request['endpoint'], $request['service'],
            $request['operation'], $request['arguments'] ?? null, $options())),
        'service-describe' => serviceView($api->describeServiceOperation($request['endpoint'], $request['service'],
            $request['operation'], $request['service_call_id'])),
        'service-cancel' => serviceView($api->cancelServiceOperation($request['endpoint'], $request['service'],
            $request['operation'], $request['service_call_id'], $request['reason'] ?? null)),
        'catalog' => ['ok' => true,
            'endpoints' => array_column($api->listServiceCatalogEndpoints()['data'] ?? [], 'endpoint_name'),
            'operations' => array_column($api->listServiceCatalogOperations()['data'] ?? [], 'operation_name')],
        default => throw new InvalidArgumentException('unknown client action '.$request['action']),
    };
}

if (($argv[1] ?? '') === 'client') {
    $request = json_decode(stream_get_contents(STDIN), true, flags: JSON_THROW_ON_ERROR);
    try {
        $result = handleRequest($request);
    } catch (Throwable $error) {
        $result = failure($error);
    }
    echo json_encode($result + ['sdk_version' => Composer\InstalledVersions::getPrettyVersion('durable-workflow/sdk')],
        JSON_THROW_ON_ERROR | JSON_PRESERVE_ZERO_FRACTION), "\n";
    exit(0);
}

if (($argv[1] ?? '') !== 'worker' || !isset($argv[2])) {
    fwrite(STDERR, "usage: native-sdk-php.php worker <queue> | client\n");
    exit(2);
}

$codec = new AvroPayloadCodec();
$worker = new Worker(client(), $argv[2], workerId: $argv[3] ?? null,
    diagnosticListener: static function (string $event, array $details): void {
        if ($event === 'worker.registered') {
            echo json_encode(['registered' => true, 'pid' => getmypid(),
                'sdk_version' => Composer\InstalledVersions::getPrettyVersion('durable-workflow/sdk')], JSON_THROW_ON_ERROR), "\n";
            fflush(STDOUT);
        }
        if (str_contains($event, 'fail')) {
            $details = array_map(static fn (mixed $value): mixed => $value instanceof Throwable ? failure($value) : $value, $details);
            fwrite(STDERR, json_encode(['event' => $event, 'details' => $details], JSON_PARTIAL_OUTPUT_ON_ERROR)."\n");
        }
    });
$worker->registerWorkflow(COUNTER, static function (WorkflowContext $context): array {
    $context->waitCondition(static fn (): bool => $context->signals('finish') !== [], key: 'counter-finish');
    $sets = array_map(static fn (array $values): mixed => $values[0], $context->signals('set'));

    return state($context->signals('increment'), $sets);
});
$worker->declareSignal(COUNTER, 'increment', static fn (int $by, string $label): null => null);
$worker->declareSignal(COUNTER, 'set', static fn (int $value): null => null);
$worker->declareSignal(COUNTER, 'finish');
$worker->registerQuery(COUNTER, 'current', static fn (QueryContext $context): array => counterState($context, $codec));
// An authored cross-namespace service call, as the docs-site guide shows.
// The operation defaults to the scope's activity_execution operation.
$worker->registerWorkflow(CALLER, static function (WorkflowContext $context, string $order, string $operation = 'create'): array {
    $result = $context->serviceOperation('billing', 'invoices', $operation, [['order' => $order]], ['namespace' => 'billing']);

    return ['result' => $result->responsePayload, 'service_call_id' => $result->serviceCallId, 'caller_runtime' => 'sdk-php'];
});
// The service: the activity an activity_execution operation runs in the
// target namespace. Each invocation is logged once, so the probe counts them.
$worker->registerActivity(INVOICE, static function (ActivityContext $context, array $request): array {
    fwrite(STDERR, json_encode(['event' => 'service-invoked', 'activity' => INVOICE, 'order' => $request['order'] ?? null,
        'pid' => getmypid()], JSON_THROW_ON_ERROR)."\n");

    return ['order' => $request['order'] ?? null, 'service_runtime' => 'sdk-php'];
});
$worker->run(1);
