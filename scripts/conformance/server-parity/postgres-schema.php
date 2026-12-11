<?php

declare(strict_types=1);

require_once __DIR__.'/ready-origin-schema.php';
require_once __DIR__.'/dispatch-summary-schema.php';
require_once __DIR__.'/storage-binding-schema.php';
require_once __DIR__.'/task-attention-schema.php';
require_once __DIR__.'/child-checkpoint-schema.php';

// Inspect PostgreSQL directly, without starting Laravel or either engine.
// The first database in compare mode must come from the frozen PHP image.
if (! in_array($argc, [3, 4], true) || ! in_array($argv[1], ['catalog', 'snapshot', 'compare'], true)) {
    throw new InvalidArgumentException('Usage: postgres-schema.php catalog|snapshot DATABASE | compare PHP_DATABASE NATIVE_DATABASE');
}

function connection(string $database): PDO
{
    if (! preg_match('/^[a-zA-Z0-9_]{1,63}$/D', $database)) {
        throw new InvalidArgumentException('Use an isolated development database name.');
    }
    $host = getenv('DB_HOST') ?: '127.0.0.1';
    $port = (int) (getenv('DB_PORT') ?: 5432);
    $pdo = new PDO("pgsql:host={$host};port={$port};dbname={$database}", getenv('DB_USERNAME') ?: '', getenv('DB_PASSWORD') ?: '', [PDO::ATTR_ERRMODE => PDO::ERRMODE_EXCEPTION]);
    $pdo->exec("SET search_path TO public; SET timezone TO 'UTC'; BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY");

    return $pdo;
}

function catalog(string $database): array
{
    $pdo = connection($database);
    $query = file_get_contents(__DIR__.'/../../../src/runtime/postgres-catalog.sql');
    $rows = $pdo->query($query)->fetchAll(PDO::FETCH_NUM);
    foreach ($rows as &$row) {
        // PHP's 64-bit integers preserve sequence maxima. Do not round-trip
        // this catalog through JavaScript's double-valued JSON numbers.
        $row[2] = json_decode($row[2], true, 512, JSON_THROW_ON_ERROR);
    }
    unset($row);
    $pdo->exec('ROLLBACK');

    return $rows;
}

if ($argv[1] === 'snapshot') {
    $pdo = connection($argv[2]);
    $result = [];
    $relations = $pdo->query("SELECT c.relname::text,c.relkind FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace WHERE n.nspname='public' AND c.relkind IN ('r','p','S') ORDER BY c.relname::text")->fetchAll(PDO::FETCH_NUM);
    foreach ($relations as [$name, $kind]) {
        $identifier = 'public."'.str_replace('"', '""', $name).'"';
        $sql = $kind === 'S' ? "SELECT row_to_json(t)::text FROM (SELECT last_value,is_called FROM {$identifier}) t"
            : "SELECT row_to_json(t)::text FROM {$identifier} t ORDER BY row_to_json(t)::text COLLATE \"C\"";
        $statement = $pdo->query($sql);
        $hash = hash_init('sha256');
        $count = 0;
        while (($row = $statement->fetchColumn()) !== false) {
            hash_update($hash, $row."\n");
            $count++;
        }
        $result[$name] = ['rows' => $count, 'sha256' => hash_final($hash)];
    }
    $pdo->exec('ROLLBACK');
    // The isolated engines must be stopped before these snapshots. Sequence
    // counters are not MVCC data; this is a refusal receipt, not a backup tool.
    echo json_encode($result, JSON_THROW_ON_ERROR)."\n";
    exit;
}

$php = catalog($argv[2]);
if ($argv[1] === 'catalog') {
    echo "[\n".implode(",\n", array_map(static fn (array $row): string => json_encode($row, JSON_THROW_ON_ERROR | JSON_UNESCAPED_SLASHES), $php))."\n]\n";
    exit;
}
if ($argc !== 4) {
    throw new InvalidArgumentException('Compare requires two independent databases.');
}
$native = projectPostgresChildCheckpoints(catalog($argv[3]));
$native = projectPostgresTaskAttention($native);
$native = projectPostgresStorageBindings(projectPostgresDispatchSummary(projectPostgresScopedDispatch(projectPostgresReadyOrigin($native))));
// Native 28 stores the start API's full timeout range (server#1486); the
// published PHP schema keeps signed integer durations.
$native = array_map(static function (array $row): array {
    if ($row[0] === 'column' && $row[2]['type'] === 'bigint'
        && (($row[1] === 'workflow_runs.23' && $row[2]['name'] === 'run_timeout_seconds')
            || ($row[1] === 'workflow_instances.8' && $row[2]['name'] === 'execution_timeout_seconds'))) {
        $row[2]['type'] = 'integer';
    }

    return $row;
}, $native);
$tables = ['_sqlx_migrations', 'dw_server_schema', 'dw_task_completions', 'dw_poll_receipts', 'dw_query_cache', 'dw_worker_registration_incarnations', 'dw_worker_session_holders', 'dw_stream_reclaims', 'dw_service_call_deadlines', 'dw_service_admission_counters', 'dw_external_payload_deletions', 'dw_run_command_contracts', 'dw_task_queue_pauses', 'dw_namespace_activity_defaults', 'dw_workflow_turns', 'dw_workflow_turn_inputs', 'dw_run_trace_origins', 'dw_command_trace_parents', 'dw_group_input_requirements', 'dw_sdk_behavior_flag_activations', 'dw_namespace_workflow_deadline_limits', 'dw_waterline_sessions', 'dw_staged_workflow_patch_markers', 'dw_staged_workflow_patches', 'dw_update_validation_replay', 'dw_command_intents', 'dw_child_supervisions'];
$indexes = ['_sqlx_migrations_pkey', 'dw_task_completions_pkey', 'dw_poll_receipts_pkey', 'dw_workflow_tasks_poll', 'dw_query_cache_expiration', 'dw_poll_receipts_expiration', 'dw_query_cache_pkey', 'dw_worker_registration_incarnations_pkey', 'dw_worker_incarnation_authority', 'dw_worker_incarnation_retention', 'dw_worker_session_holders_pkey', 'dw_stream_reclaims_pkey', 'dw_stream_reclaims_due', 'dw_service_call_deadlines_pkey', 'dw_service_call_deadlines_due', 'dw_service_admission_counters_pkey', 'dw_service_admission_counters_expiry', 'dw_external_payload_deletions_pkey', 'dw_external_payload_deletions_uri', 'dw_external_payload_deletions_due', 'dw_run_command_contracts_pkey', 'dw_run_command_contracts_namespace', 'dw_task_queue_pauses_pkey', 'dw_namespace_activity_defaults_pkey', 'dw_workflow_turns_pkey', 'dw_workflow_turns_workflow_run_id_open_guard_key', 'dw_workflow_turn_inputs_pkey', 'dw_workflow_turn_inputs_apply_order', 'dw_workflow_turn_inputs_turn', 'dw_run_trace_origins_pkey', 'dw_command_trace_parents_pkey', 'dw_group_input_requirements_pkey', 'dw_sdk_behavior_flag_activations_pkey', 'dw_namespace_workflow_deadline_limits_pkey', 'dw_waterline_sessions_pkey', 'dw_waterline_sessions_credential', 'dw_waterline_sessions_expiry', 'dw_waterline_sessions_idle_expiry', 'dw_staged_workflow_patch_markers_pkey', 'dw_staged_workflow_patches_pkey', 'dw_update_validation_replay_pkey', 'dw_command_intents_pkey', 'dw_command_intents_namespace', 'dw_child_supervisions_pkey', 'dw_child_supervisions_run_link', 'dw_child_supervisions_link', 'dw_child_supervisions_child', 'dw_child_supervisions_namespace', 'dw_workflow_runs_status_deadline', 'dw_activity_executions_status', 'dw_workflow_run_summaries_retention', 'dw_workflow_tasks_run_fence'];
$native = array_values(array_filter($native, static function (array $row) use ($tables, $indexes): bool {
    if (in_array($row[0], ['column', 'constraint'], true)) {
        return ! in_array(explode('.', $row[1], 2)[0], $tables, true);
    }

    return ! in_array($row[1], [...$tables, ...$indexes], true);
}));
if ($php !== $native) {
    $byKey = static function (array $rows): array {
        $result = [];
        foreach ($rows as $row) {
            $result[$row[0].':'.$row[1]] = $row[2];
        }

        return $result;
    };
    $expected = $byKey($php);
    $actual = $byKey($native);
    $different = array_filter(array_unique([...array_keys($expected), ...array_keys($actual)]),
        static fn (string $key): bool => ($expected[$key] ?? null) !== ($actual[$key] ?? null));
    throw new RuntimeException('Published PHP/native PostgreSQL physical catalog mismatch: '.implode(', ', array_slice($different, 0, 10)));
}
$counts = array_count_values(array_column($php, 0));
echo json_encode(['outcome' => 'pass', 'tables' => ($counts['relation'] ?? 0) - ($counts['sequence'] ?? 0),
    'indexes' => $counts['index'] ?? 0, 'constraints' => $counts['constraint'] ?? 0,
    'sequences' => $counts['sequence'] ?? 0,
    'catalog_sha256' => hash('sha256', json_encode($php, JSON_THROW_ON_ERROR))], JSON_THROW_ON_ERROR)."\n";
