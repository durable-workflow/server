<?php

namespace Tests\Unit;

use PHPUnit\Framework\AssertionFailedError;
use PHPUnit\Framework\Attributes\DataProvider;
use PHPUnit\Framework\TestCase;
use Symfony\Component\Yaml\Yaml;
use Tests\Support\OpenApiSchema;

require_once dirname(__DIR__).'/Support/OpenApiSchema.php';

class WorkerProtocolOpenApiContractTest extends TestCase
{
    /** @var array<string, mixed> */
    private array $spec;

    protected function setUp(): void
    {
        parent::setUp();

        $specPath = dirname(__DIR__, 2).'/resources/platform-protocol-specs/worker-protocol-api.openapi.yaml';
        $this->assertFileExists($specPath);

        $spec = Yaml::parseFile($specPath);
        $this->assertIsArray($spec);
        $this->spec = $spec;
    }

    public function test_completion_budget_schema_consumes_shared_positive_and_invalid_vectors(): void
    {
        $root = dirname(__DIR__, 2).'/resources/platform-protocol-specs/';
        $document = json_decode(file_get_contents($root.'cluster-info-envelope.schema.json'), true, flags: JSON_THROW_ON_ERROR);
        $vectors = json_decode(file_get_contents($root.'workflow-task-completion-limits-v1-vectors.json'), flags: JSON_THROW_ON_ERROR);
        $schema = OpenApiSchema::fromFile($root.'cluster-info-envelope.schema.json');
        $field = 'max_workflow_task_completion_bytes';
        $this->assertNotContains($field, $document['properties']['limits']['required'], 'Older producers may omit the field.');
        foreach ($vectors->negotiation_cases as $case) {
            if (! property_exists($case->limits, $field)) {
                continue;
            }
            $validate = fn () => $schema->assertReferenceMatches('#/properties/limits/properties/'.$field, $case->limits->{$field});
            if ($case->expected === 'completion_cap') {
                $validate();
                continue;
            }
            try {
                $validate();
                $this->fail('Invalid completion budget accepted: '.$case->id);
            } catch (AssertionFailedError $error) {
                $this->assertStringNotContainsString('Invalid completion budget accepted:', $error->getMessage());
            }
        }
    }

    public function test_avro_json_signal_input_descriptors_are_optional_and_exact(): void
    {
        $root = dirname(__DIR__, 2).'/resources/platform-protocol-specs/';
        $document = json_decode(file_get_contents($root.'cluster-info-envelope.schema.json'), true, flags: JSON_THROW_ON_ERROR);
        $schema = OpenApiSchema::fromFile($root.'cluster-info-envelope.schema.json');
        // Each admitted route set has its own member; none covers another.
        foreach (['avro_json_signal_input_v1', 'avro_json_selected_run_signal_input_v1', 'avro_json_signal_with_start_input_v1', 'avro_json_update_input_v1', 'avro_json_message_stream_input_v1', 'avro_json_activity_worker_input_v1', 'avro_json_workflow_worker_input_v1'] as $field) {
            $this->assertArrayHasKey($field, $document['properties']['capabilities']['properties']);
            $this->assertNotContains($field, $document['properties']['capabilities']['required'], 'A disabled instance omits the member.');
            $pointer = '#/properties/capabilities/properties/'.$field;
            $schema->assertReferenceMatches($pointer, (object) ['supported' => true, 'version' => 1]);
            $invalid = [
                'unsupported' => (object) ['supported' => false, 'version' => 1],
                'unknown version' => (object) ['supported' => true, 'version' => 2],
                'string version' => (object) ['supported' => true, 'version' => '1'],
                'missing version' => (object) ['supported' => true],
                'boolean flag' => true,
            ];
            foreach ($invalid as $case => $descriptor) {
                try {
                    $schema->assertReferenceMatches($pointer, $descriptor);
                    $this->fail('Invalid signal input descriptor accepted: '.$field.' '.$case);
                } catch (AssertionFailedError $error) {
                    $this->assertStringNotContainsString('Invalid signal input descriptor accepted:', $error->getMessage());
                }
            }
        }
    }

    public function test_activity_failure_cause_chain_descriptor_is_optional_and_exact(): void
    {
        $root = dirname(__DIR__, 2).'/resources/platform-protocol-specs/';
        $descriptor = (object) [
            'version' => 1, 'max_causes' => 8, 'max_encoded_bytes' => 16384,
            'max_type_bytes' => 128, 'max_message_bytes' => 2048,
        ];
        $cluster = json_decode(file_get_contents($root.'cluster-info-envelope.schema.json'), true, flags: JSON_THROW_ON_ERROR);
        $capabilities = $cluster['properties']['worker_protocol']['properties']['server_capabilities'];
        $this->assertNotContains('activity_failure_cause_chain', $capabilities['required'] ?? [], 'A disabled instance omits the member.');
        $pointers = [
            'cluster-info-envelope.schema.json' => '#/properties/worker_protocol/properties/server_capabilities/properties/activity_failure_cause_chain',
            'worker-protocol-api.openapi.yaml' => '#/components/schemas/ActivityFailureCauseChainCapability',
        ];
        foreach ($pointers as $file => $pointer) {
            $schema = OpenApiSchema::fromFile($root.$file);
            $schema->assertReferenceMatches($pointer, $descriptor);
            $invalid = [
                'unknown version' => (object) array_merge((array) $descriptor, ['version' => 2]),
                'string version' => (object) array_merge((array) $descriptor, ['version' => '1']),
                'larger list' => (object) array_merge((array) $descriptor, ['max_causes' => 9]),
                'missing bound' => (object) ['version' => 1, 'max_causes' => 8],
                'extra member' => (object) array_merge((array) $descriptor, ['supported' => true]),
                'boolean flag' => true,
            ];
            foreach ($invalid as $case => $value) {
                try {
                    $schema->assertReferenceMatches($pointer, $value);
                    $this->fail('Invalid cause chain descriptor accepted: '.$file.' '.$case);
                } catch (AssertionFailedError $error) {
                    $this->assertStringNotContainsString('Invalid cause chain descriptor accepted:', $error->getMessage());
                }
            }
        }
    }

    public function test_registration_accepts_workflow_command_declarations_and_legacy_omission(): void
    {
        $schema = OpenApiSchema::fromFile(dirname(__DIR__, 2).'/resources/platform-protocol-specs/worker-protocol-api.openapi.yaml');
        $ref = '#/components/schemas/WorkerRegistrationRequest';
        $request = [
            'task_queue' => 'ledger',
            'runtime' => 'go',
            'supported_workflow_types' => ['Ledger'],
            'capability_manifest' => (object) array_fill_keys(['local_activities', 'worker_sessions', 'sticky_execution'],
                (object) ['supported' => false, 'minimum_protocol_version' => '1.18']),
        ];
        $schema->assertReferenceMatches($ref, (object) $request);
        $declaration = (object) [
            'queries' => ['balance'],
            'signals' => ['posted'],
            'updates' => ['transfer'],
            'update_validators' => ['transfer'],
            'query_contracts' => [(object) ['name' => 'balance', 'parameters' => []]],
            'signal_contracts' => [(object) ['name' => 'posted']],
            'update_contracts' => [(object) ['name' => 'transfer', 'parameters' => [(object) [
                'name' => 'amount', 'position' => 0, 'type' => 'int', 'required' => true,
            ]]]],
        ];
        $vectors = json_decode(file_get_contents(dirname(__DIR__, 2).'/resources/platform-protocol-specs/worker-command-declaration-vectors.json'), flags: JSON_THROW_ON_ERROR);
        $longest = str_repeat('é', 255);
        foreach ([null, [], (object) [], (object) ['Ledger' => []],
            (object) ['Ledger' => (object) []], (object) ['Ledger' => $declaration],
            (object) ['Ledger' => $vectors->declaration],
            (object) ['Ledger' => (object) ['signals' => [$longest], 'signal_contracts' => [(object) ['name' => $longest]]]]] as $contracts) {
            $schema->assertReferenceMatches($ref, (object) ($request + ['workflow_command_contracts' => $contracts]));
        }
        foreach ([true, ['Ledger'], (object) ['Ledger' => null], (object) ['Ledger' => (object) ['signals' => 'posted']],
            (object) ['Ledger' => (object) ['query_contracts' => [(object) ['parameters' => []]]]],
            (object) ['Ledger' => (object) ['signals' => [$longest.'é']]],
            (object) ['Ledger' => (object) ['signal_contracts' => [(object) ['name' => $longest.'é']]]],
            (object) ['Ledger' => (object) ['queries' => ['   ']]]] as $contracts) {
            try {
                $schema->assertReferenceMatches($ref, (object) ($request + ['workflow_command_contracts' => $contracts]));
                $this->fail('Invalid command declarations passed schema validation.');
            } catch (AssertionFailedError $error) {
                $this->assertStringNotContainsString('Invalid command declarations passed schema validation.', $error->getMessage());
            }
        }
    }

    public function test_registration_requires_the_affinity_floor_only_for_supported_entries(): void
    {
        $schema = OpenApiSchema::fromFile(dirname(__DIR__, 2).'/resources/platform-protocol-specs/worker-protocol-api.openapi.yaml');
        $ref = '#/components/schemas/WorkerRegistrationRequest';
        $request = (object) [
            'task_queue' => 'test',
            'runtime' => 'go',
            'capability_manifest' => (object) [
                'local_activities' => (object) ['supported' => true, 'minimum_protocol_version' => '1.18'],
                'worker_sessions' => (object) ['supported' => false, 'minimum_protocol_version' => '1.13'],
                'sticky_execution' => (object) ['supported' => false],
            ],
            'capabilities' => ['local_activities'],
        ];
        $schema->assertReferenceMatches($ref, $request);

        unset($request->capability_manifest->local_activities->minimum_protocol_version);
        $this->expectException(AssertionFailedError::class);
        $this->expectExceptionMessage('$/capability_manifest/local_activities must match exactly one oneOf branch.');
        $schema->assertReferenceMatches($ref, $request);
    }

    public function test_workflow_claims_publish_an_additive_observation_clock(): void
    {
        $schema = OpenApiSchema::fromFile(dirname(__DIR__, 2).'/resources/platform-protocol-specs/worker-protocol-api.openapi.yaml');
        $schema->assertReferenceMatches('#/components/schemas/WorkerServerTime', '2026-11-06T17:00:00.123000Z');
        foreach (['WorkflowTaskClaim', 'MultiplexedWorkflowTaskClaim'] as $name) {
            $claim = $this->spec['components']['schemas'][$name]['allOf'][1];
            $this->assertSame('#/components/schemas/WorkerServerTime', $claim['properties']['server_time']['$ref']);
            $this->assertNotContains('server_time', $claim['required']);
        }
        $this->assertSame('1.20', $this->spec['x-durable-workflow-worker-protocol-negotiation']['default_advertised_version']);
    }

    public function test_carried_activity_poll_has_a_closed_shape_and_optional_result(): void
    {
        $schema = OpenApiSchema::fromFile(dirname(__DIR__, 2).'/resources/platform-protocol-specs/worker-protocol-api.openapi.yaml');
        $schema->assertReferenceMatches('#/components/schemas/CarriedActivityPollRequest', (object) [
            'worker_id' => 'owner', 'task_queue' => 'queue', 'poll_request_id' => 'original-request', 'timeout_seconds' => 0,
        ]);
        $schema->assertReferenceMatches('#/components/schemas/CarriedActivityPollRequest', (object) [
            'worker_id' => 'owner', 'task_queue' => 'queue', 'poll_request_id' => " original-request \t",
        ]);
        foreach ([false, true] as $leased) {
            $schema->assertReferenceMatches('#/components/schemas/CarriedActivityPollResult', (object) ['leased' => $leased]);
        }
        $request = $this->spec['components']['schemas']['WorkflowTaskCompleteRequest'];
        $this->assertSame('#/components/schemas/CarriedActivityPollRequest', $request['properties']['activity_poll']['$ref']);
        $this->assertNotContains('activity_poll', $request['required']);
        $result = $this->spec['components']['schemas']['WorkflowTaskCompletionResult']['allOf'][1];
        $this->assertSame('#/components/schemas/CarriedActivityPollResult', $result['properties']['activity_poll']['$ref']);
        $this->assertNotContains('activity_poll', $result['required']);
        $caps = $this->spec['components']['schemas']['WorkerServerCapabilities'];
        $this->assertSame('boolean', $caps['properties']['workflow_task_completion_activity_poll']['type']);
        $this->assertNotContains('workflow_task_completion_activity_poll', $caps['required']);
    }

    public function test_workflow_poll_normalization_pending_is_a_closed_retryable_refusal(): void
    {
        $schema = OpenApiSchema::fromFile(dirname(__DIR__, 2).'/resources/platform-protocol-specs/worker-protocol-api.openapi.yaml');
        $valid = self::normalizationPendingHttpExample();
        $schema->assertReferenceMatches('#/components/schemas/WorkflowPollNormalizationPending', $valid);
        $this->assertContains(
            ['$ref' => '#/components/schemas/WorkflowPollNormalizationPending'],
            $this->spec['components']['responses']['WorkerServiceUnavailable']['content']['application/json']['schema']['anyOf'],
        );
        $this->expectException(AssertionFailedError::class);
        $schema->assertReferenceMatches('#/components/schemas/WorkflowPollNormalizationPending', (object) [...(array) $valid, 'claim_admitted' => true]);
    }

    public static function invalidNormalizationPendingEnvelope(): iterable
    {
        $valid = (array) self::normalizationPendingHttpExample();
        foreach (['protocol_version', 'server_capabilities'] as $key) {
            $missing = $valid;
            unset($missing[$key]);
            yield 'missing '.$key => [$missing];
        }
        yield 'unknown field' => [$valid + ['unknown' => true]];
        yield 'wrong protocol' => [array_replace($valid, ['protocol_version' => 'v1.20'])];
        yield 'wrong capabilities' => [array_replace($valid, ['server_capabilities' => true])];
    }

    #[DataProvider('invalidNormalizationPendingEnvelope')]
    public function test_normalization_pending_wire_envelope_rejects_missing_or_unrelated_fields(array $value): void
    {
        $schema = OpenApiSchema::fromFile(dirname(__DIR__, 2).'/resources/platform-protocol-specs/worker-protocol-api.openapi.yaml');
        $schema->assertReferenceMatches('#/components/schemas/WorkflowPollNormalizationPending', self::normalizationPendingHttpExample());
        $this->expectException(AssertionFailedError::class);
        $schema->assertReferenceMatches('#/components/schemas/WorkflowPollNormalizationPending', (object) $value);
    }

    private static function normalizationPendingHttpExample(): \stdClass
    {
        $vectors = json_decode((string) file_get_contents(dirname(__DIR__, 2).'/resources/platform-protocol-specs/carried-poll-v1-vectors.json'), flags: JSON_THROW_ON_ERROR);
        if (!$vectors instanceof \stdClass
            || !$vectors->normalization_refusal_contract instanceof \stdClass
            || !$vectors->normalization_refusal_contract->http_example instanceof \stdClass) {
            throw new \UnexpectedValueException('Invalid normalization refusal wire fixture.');
        }

        return $vectors->normalization_refusal_contract->http_example;
    }

    public static function invalidCarriedActivityPoll(): iterable
    {
        $valid = ['worker_id' => 'owner', 'task_queue' => 'queue', 'poll_request_id' => 'original-request'];
        foreach ([null, true, '', " \t", "\u{200b}\u{feff}", "\u{0085}", str_repeat('a', 256)] as $index => $id) {
            yield 'request identity '.$index => [array_replace($valid, ['poll_request_id' => $id])];
        }
        yield 'missing request identity' => [['worker_id' => 'owner', 'task_queue' => 'queue']];
        yield 'unknown field' => [$valid + ['unknown' => true]];
    }

    #[DataProvider('invalidCarriedActivityPoll')]
    public function test_ineligible_carried_activity_shape_is_not_the_documented_request(mixed $value): void
    {
        $this->expectException(AssertionFailedError::class);
        OpenApiSchema::fromFile(dirname(__DIR__, 2).'/resources/platform-protocol-specs/worker-protocol-api.openapi.yaml')
            ->assertReferenceMatches('#/components/schemas/CarriedActivityPollRequest', (object) $value);
    }

    public function test_carried_workflow_poll_binds_actual_activity_completion_fields(): void
    {
        $schema = OpenApiSchema::fromFile(dirname(__DIR__, 2).'/resources/platform-protocol-specs/worker-protocol-api.openapi.yaml');
        $poll = (object) ['worker_id' => 'owner', 'task_queue' => 'queue', 'poll_request_id' => ' original-request ', 'task_kinds' => ['workflow'], 'history_page_size' => 1];
        $schema->assertReferenceMatches('#/components/schemas/CarriedWorkflowPollRequest', $poll);
        $schema->assertReferenceMatches('#/components/schemas/ActivityTaskCompleteRequest', (object) [
            'lease_owner' => 'owner', 'activity_attempt_id' => 'original-attempt',
            'result' => ['codec' => 'avro', 'blob' => 'AA=='], 'workflow_poll' => $poll,
        ]);
        $request = $this->spec['components']['schemas']['ActivityTaskCompleteRequest'];
        $this->assertNotContains('workflow_poll', $request['required']);
        $this->assertSame('#/components/schemas/CarriedWorkflowPollRequest', $request['properties']['workflow_poll']['$ref']);
        $result = $this->spec['components']['schemas']['ActivityTaskCompletionResult']['allOf'][1];
        $this->assertNotContains('workflow_poll', $result['required']);
        $this->assertSame('#/components/schemas/CarriedWorkflowPollResult', $result['properties']['workflow_poll']['$ref']);
        foreach ([false, true] as $leased) {
            $schema->assertReferenceMatches('#/components/schemas/CarriedWorkflowPollResult', (object) ['leased' => $leased]);
        }
    }

    private static function carriedAnswer(string $kind): object
    {
        $task = (object) [
            'task_id' => 'original-task', 'workflow_id' => 'original-workflow', 'run_id' => 'original-run',
            'lease_owner' => 'owner', 'lease_expires_at' => '2026-11-06T23:01:00.000000Z', 'payload_codec' => 'avro',
        ];
        if ($kind === 'Activity') {
            $task->activity_execution_id = 'original-execution';
            $task->activity_attempt_id = 'original-attempt';
            $task->activity_type = 'activity';
            $task->attempt_number = 1;
        } else {
            $task->task_kind = 'workflow';
            $task->workflow_task_attempt = 1;
            $task->history_events = [];
        }

        return (object) [
            'task' => $task, 'poll_status' => 'leased', 'protocol_version' => '1.20',
            'server_capabilities' => (object) [], 'server_time' => '2026-11-06T23:00:00.123000Z',
        ];
    }

    public static function invalidCarriedAnswer(): iterable
    {
        foreach (['Activity', 'Workflow'] as $kind) {
            foreach (['false-with-answer', 'missing-clock', 'missing-protocol', 'unknown-result-member', 'wrong-attempt-type'] as $fault) {
                yield $kind.' '.$fault => [$kind, $fault];
            }
        }
    }

    #[DataProvider('invalidCarriedAnswer')]
    public function test_carried_answers_preserve_the_closed_result_and_normal_authority(string $kind, string $fault): void
    {
        $schema = OpenApiSchema::fromFile(dirname(__DIR__, 2).'/resources/platform-protocol-specs/worker-protocol-api.openapi.yaml');
        $reference = '#/components/schemas/Carried'.$kind.'PollResult';
        $result = (object) ['leased' => true, 'answer' => self::carriedAnswer($kind)];
        $schema->assertReferenceMatches($reference, $result);
        switch ($fault) {
            case 'false-with-answer': $result->leased = false; break;
            case 'missing-clock': unset($result->answer->server_time); break;
            case 'missing-protocol': unset($result->answer->protocol_version); break;
            case 'unknown-result-member': $result->unknown = true; break;
            case 'wrong-attempt-type':
                $field = $kind === 'Activity' ? 'attempt_number' : 'workflow_task_attempt';
                $result->answer->task->{$field} = '1';
                break;
        }
        $this->expectException(AssertionFailedError::class);
        $schema->assertReferenceMatches($reference, $result);
    }

    public function test_ready_age_is_an_optional_bounded_actual_integer(): void
    {
        $schema = OpenApiSchema::fromFile(dirname(__DIR__, 2).'/resources/platform-protocol-specs/worker-protocol-api.openapi.yaml');
        foreach ([0, 1, 9007199254740991] as $value) {
            $schema->assertReferenceMatches('#/components/schemas/ClaimedTaskReadyAgeMs', $value);
        }
        $capabilities = $this->spec['components']['schemas']['WorkerServerCapabilities'];
        $this->assertSame('boolean', $capabilities['properties']['claimed_task_ready_age']['type']);
        $this->assertNotContains('claimed_task_ready_age', $capabilities['required']);
        $task = $this->spec['components']['schemas']['WorkflowTask'];
        $this->assertNotContains('ready_age_ms', $task['required']);
        $this->assertSame('#/components/schemas/ClaimedTaskReadyAgeMs', $task['properties']['ready_age_ms']['$ref']);
        $activity = $this->spec['components']['schemas']['ActivityTaskClaim']['allOf'][1]['properties']['task'];
        $this->assertNotContains('ready_age_ms', $activity['required']);
        $this->assertSame('#/components/schemas/ClaimedTaskReadyAgeMs', $activity['properties']['ready_age_ms']['$ref']);
    }

    public static function invalidReadyAge(): iterable
    {
        foreach ([null, true, false, '0', '1', 0.0, 1.5, -1, 9007199254740992] as $index => $value) {
            yield (string) $index => [$value];
        }
    }

    #[DataProvider('invalidReadyAge')]
    public function test_ready_age_refuses_coercion_negative_and_out_of_range_values(mixed $value): void
    {
        $this->expectException(AssertionFailedError::class);
        OpenApiSchema::fromFile(dirname(__DIR__, 2).'/resources/platform-protocol-specs/worker-protocol-api.openapi.yaml')
            ->assertReferenceMatches('#/components/schemas/ClaimedTaskReadyAgeMs', $value);
    }

    public function test_sdk_behavior_flag_authoring_is_a_separate_reader_bound_capability(): void
    {
        $contract = $this->spec['x-durable-workflow-sdk-behavior-flag-authoring'];
        $this->assertSame('sdk_behavior_flags_authoring', $contract['server_capability']);
        $this->assertNotSame($this->spec['x-durable-workflow-sdk-behavior-flag-replay']['server_capability'], $contract['server_capability']);
        $this->assertSame('sdk_behavior_flags_reader', $contract['requires_registration_acknowledgement']);
        $this->assertSame('1.24', $contract['request_version']);
        $this->assertSame('sdk_behavior_flags', $contract['request_member']);
        $this->assertArrayHasKey('sdk_behavior_flags_reader_required', $contract['refusals']);

        $schemas = $this->spec['components']['schemas'];
        $this->assertArrayHasKey('sdk_behavior_flags_authoring', $schemas['WorkerServerCapabilities']['properties']);
        $this->assertArrayNotHasKey('sdk_behavior_flags_authoring', $schemas['WorkerRegistrationCapabilityManifest']['properties']);
        $this->assertSame('1.24', $schemas['WorkflowTaskCompleteRequest']['properties']['sdk_behavior_flags']['x-durable-workflow-minimum-protocol-version']);
        $this->assertSame(
            '#/components/schemas/SdkBehaviorFlagsActivatedHistoryPayload',
            $schemas['WorkflowTaskCompletionResult']['allOf'][1]['properties']['sdk_behavior_flags_activation']['$ref'],
        );
    }

    public function test_sdk_behavior_flag_replay_has_typed_claim_history_and_reports(): void
    {
        $schema = OpenApiSchema::fromFile(dirname(__DIR__, 2).'/resources/platform-protocol-specs/worker-protocol-api.openapi.yaml');
        $contract = $this->spec['x-durable-workflow-sdk-behavior-flag-replay'];
        $this->assertSame('1.24', $contract['request_version']);
        $this->assertSame('sdk_behavior_flags_reader', $contract['server_capability']);
        $this->assertSame('SdkBehaviorFlagsActivated', $contract['activation_history_event']);

        $request = $this->spec['components']['schemas']['WorkflowTaskFailureRequest'];
        $this->assertSame(['sdk_behavior_flag_incompatibility'], $request['if']['required']);
        $this->assertSame('#/components/schemas/SdkBehaviorFlagIncompatibilityReport', $request['then']['$ref']);

        $schema->assertReferenceMatches('#/components/schemas/SdkBehaviorFlagsActivatedHistoryPayload', (object) [
            'schema_version' => 1,
            'turn_sequence' => 1,
            'effective_history_sequence' => 4,
            'added_sdk_behavior_flags' => ['go.timer-ceil-v1'],
        ]);
        $schema->assertReferenceMatches('#/components/schemas/SdkBehaviorFlagIncompatibilityReport', (object) [
            'lease_owner' => 'reader',
            'workflow_task_attempt' => 1,
            'registration_token' => str_repeat('a', 32),
            'sdk_behavior_flag_incompatibility' => (object) ['flag_id' => 'go.timer-ceil-v1', 'turn_sequence' => 2],
        ]);
        $schema->assertReferenceMatches('#/components/schemas/SdkBehaviorFlagIncompatibilityReceipt', (object) [
            'task_id' => 'task-1',
            'run_id' => 'run-1',
            'workflow_task_attempt' => 1,
            'outcome' => 'released',
            'recorded' => true,
            'reason' => 'unsupported_sdk_behavior_flag',
        ]);
    }

    public function test_sdk_behavior_flag_report_requires_the_registration_token(): void
    {
        $schema = OpenApiSchema::fromFile(dirname(__DIR__, 2).'/resources/platform-protocol-specs/worker-protocol-api.openapi.yaml');
        $this->expectException(AssertionFailedError::class);
        $schema->assertReferenceMatches('#/components/schemas/SdkBehaviorFlagIncompatibilityReport', (object) [
            'lease_owner' => 'reader',
            'workflow_task_attempt' => 1,
            'sdk_behavior_flag_incompatibility' => (object) ['flag_id' => 'go.timer-ceil-v1', 'turn_sequence' => 2],
        ]);
    }

    public function test_http_spec_publishes_the_runtime_negotiation_contract(): void
    {
        $negotiation = $this->spec['x-durable-workflow-worker-protocol-negotiation'];
        $version = $this->nativeAdvertisedVersion();
        $acceptedVersions = self::acceptedVersions($version);

        $this->assertSame($version, $negotiation['default_advertised_version']);
        $this->assertSame($acceptedVersions, $negotiation['accepted_request_versions_by_default']);
        $this->assertSame(
            $acceptedVersions,
            $this->spec['components']['schemas']['AcceptedWorkerProtocolRequestVersion']['enum'],
        );
        $this->assertSame(
            $version,
            $this->spec['components']['schemas']['AdvertisedWorkerProtocolVersion']['const'],
        );
    }

    public function test_prepared_cleanup_contract_preserves_root_shapes_and_requires_scoped_authority(): void
    {
        $schema = OpenApiSchema::fromFile(dirname(__DIR__, 2).'/resources/platform-protocol-specs/worker-protocol-api.openapi.yaml');
        $rootProof = ['request_id' => 'request', 'delivery_history_event_id' => 'delivery'];
        $rootSnapshot = [...$rootProof, 'root_request_id' => 'root-request', 'cleanup_deadline_at' => '2026-10-04T00:00:30.000000Z'];
        $scopedSnapshot = [...$rootSnapshot, 'scope_id' => 'scope', 'operation_scope_id' => 'child-scope',
            'preparation_history_event_id' => 'preparation', 'authority_deadline_at' => '2026-10-04T00:00:15.000000Z'];
        $schema->assertReferenceMatches('#/components/schemas/PreparedLocalCleanupProof', (object) $rootProof);
        $schema->assertReferenceMatches('#/components/schemas/PreparedLocalCleanupProof', (object) [...$rootProof, 'scope_id' => 'scope']);
        $schema->assertReferenceMatches('#/components/schemas/PreparedLocalCleanupSnapshot', null);
        $schema->assertReferenceMatches('#/components/schemas/PreparedLocalCleanupSnapshot', (object) $rootSnapshot);
        $schema->assertReferenceMatches('#/components/schemas/PreparedLocalCleanupSnapshot', (object) $scopedSnapshot);
    }

    public static function invalidPreparedCleanupAuthority(): iterable
    {
        $proof = ['scope_id' => 'scope', 'request_id' => 'request', 'delivery_history_event_id' => 'delivery'];
        $snapshot = [...$proof, 'root_request_id' => 'root-request', 'operation_scope_id' => 'child-scope',
            'preparation_history_event_id' => 'preparation', 'cleanup_deadline_at' => '2026-10-04T00:00:30.000000Z',
            'authority_deadline_at' => '2026-10-04T00:00:15.000000Z'];
        yield 'invented proof deadline' => ['PreparedLocalCleanupProof', [...$proof, 'cleanup_deadline_at' => 'later']];
        yield 'null scope' => ['PreparedLocalCleanupProof', [...$proof, 'scope_id' => null]];
        yield 'missing preparation' => ['PreparedLocalCleanupSnapshot', array_diff_key($snapshot, ['preparation_history_event_id' => true])];
        yield 'missing ceiling' => ['PreparedLocalCleanupSnapshot', array_diff_key($snapshot, ['authority_deadline_at' => true])];
    }

    #[DataProvider('invalidPreparedCleanupAuthority')]
    public function test_prepared_cleanup_contract_refuses_incomplete_or_worker_invented_authority(string $name, array $value): void
    {
        $this->expectException(AssertionFailedError::class);
        OpenApiSchema::fromFile(dirname(__DIR__, 2).'/resources/platform-protocol-specs/worker-protocol-api.openapi.yaml')
            ->assertReferenceMatches('#/components/schemas/'.$name, (object) $value);
    }

    public function test_http_and_stream_specs_publish_the_runtime_negotiation_floor(): void
    {
        $streamSpecPath = dirname(__DIR__, 2).'/resources/platform-protocol-specs/worker-protocol-stream.asyncapi.yaml';
        $this->assertFileExists($streamSpecPath);

        $streamSpec = Yaml::parseFile($streamSpecPath);
        $this->assertIsArray($streamSpec);
        $this->assertMatchesRegularExpression(
            '/^(?:0|[1-9][0-9]*)$/D',
            (string) $this->spec['info']['version'],
        );
        $this->assertMatchesRegularExpression(
            '/^(?:0|[1-9][0-9]*)$/D',
            (string) $streamSpec['info']['version'],
        );

        $httpNegotiation = $this->spec['x-durable-workflow-worker-protocol-negotiation'];
        $streamNegotiation = $streamSpec['x-durable-workflow-worker-protocol-negotiation'];
        $version = $this->nativeAdvertisedVersion();
        $this->assertSame($version, $httpNegotiation['default_advertised_version']);
        $this->assertSame($httpNegotiation, $streamNegotiation);
        $this->assertSame(
            $version,
            $streamSpec['components']['schemas']['ProtocolEnvelope']['properties']['protocol_version']['const'],
        );
    }

    public function test_worker_poll_routes_publish_typed_backpressure(): void
    {
        foreach ([
            '/worker/workflow-tasks/poll',
            '/worker/update-validation-tasks/poll',
            '/worker/query-tasks/poll',
            '/worker/activity-tasks/poll',
        ] as $path) {
            $this->assertSame(
                '#/components/responses/WorkerPollBackpressure',
                $this->spec['paths'][$path]['post']['responses']['429']['$ref'] ?? null,
                "{$path} must publish its transient long-poll refusal.",
            );
        }

        $schema = $this->spec['components']['schemas']['WorkerPollBackpressure'];
        $contract = $schema['allOf'][1];
        $this->assertContains('retryable', $contract['required']);
        $this->assertSame(true, $contract['properties']['retryable']['const']);
        $this->assertSame(
            'long_poll_capacity_exhausted',
            $contract['properties']['reason']['const'],
        );
        $this->assertSame(
            ['workflow_task', 'activity_task', 'query_task', 'update_validation_task'],
            $contract['properties']['task_kind']['enum'],
        );
    }

    public function test_worker_lifecycle_and_poll_routes_describe_unknown_database_outcomes(): void
    {
        foreach (['register', 'heartbeat', 'workflow-tasks/poll', 'activity-tasks/poll', 'query-tasks/poll', 'update-validation-tasks/poll'] as $path) {
            $this->assertSame('#/components/responses/WorkerServiceUnavailable',
                $this->spec['paths']['/worker/'.$path]['post']['responses']['503']['$ref'] ?? null);
        }
        $contract = $this->spec['components']['schemas']['WorkerBackendUnavailable']['allOf'][1];
        $this->assertSame('unknown', $contract['properties']['outcome']['const']);
        $this->assertContains('poll_request_id', $contract['then']['required']);
        $this->assertSame(true, $contract['then']['properties']['retry_same_poll_request_id']['const']);
    }

    public function test_portable_worker_affinity_is_machine_described_at_protocol_1_18(): void
    {
        $task = $this->spec['components']['schemas']['WorkflowTask'];
        foreach (['sticky_worker_id', 'sticky_until', 'sticky_replay_mode'] as $field) {
            $this->assertSame(['string', 'null'], $task['properties'][$field]['type']);
            $this->assertSame('1.18', $task['properties'][$field]['x-durable-workflow-minimum-protocol-version']);
        }
        $this->assertSame(
            ['cold_replay', 'sticky_hit_expected', 'forced_cold_replay', null],
            $task['properties']['sticky_replay_mode']['enum'],
        );
        $contract = $this->spec['x-durable-workflow-portable-worker-affinity-contract'];
        $this->assertSame('1.18', $contract['minimum_protocol_version']);
        $this->assertSame(
            ['local_activities', 'worker_sessions', 'sticky_execution'],
            $contract['worker_capabilities'],
        );
        $this->assertSame('contiguous_one_based', $contract['local_activities']['attempt_sequence']);
        $this->assertSame(
            '1.19',
            $contract['local_activities']['attempt_reports_required_from_protocol_version'],
        );
        $this->assertSame('ignore', $contract['local_activities']['retained_nested_object_unknown_fields']);
        $this->assertSame(
            '1.19',
            $contract['local_activities']['strict_nested_object_shape_from_protocol_version'],
        );
        $this->assertSame(100, $contract['local_activities']['maximum_attempts']);
        $this->assertSame(1000, $contract['local_activities']['maximum_total_heartbeats']);
        $this->assertSame('server', $contract['local_activities']['durable_attempt_id_authority']);

        $registration = $this->spec['components']['schemas']['WorkerRegistrationRequest'];
        $this->assertContains('capability_manifest', $registration['required']);
        $this->assertSame(
            '#/components/schemas/WorkerRegistrationCapabilityManifest',
            $registration['properties']['capability_manifest']['$ref'],
        );
        $this->assertSame(
            $contract['worker_capabilities'],
            $this->spec['components']['schemas']['WorkerRegistrationCapabilityManifest']['required'],
        );
        $registered = $this->spec['components']['schemas']['WorkerRegistrationEnvelope']['allOf'][1];
        $this->assertSame(
            '#/components/schemas/PortableWorkerCapabilityManifest',
            $registered['properties']['capability_manifest']['$ref'],
        );
        $this->assertSame(
            $contract['worker_capabilities'],
            $this->spec['components']['schemas']['PortableWorkerCapabilityManifest']['required'],
        );
        foreach ($contract['worker_capabilities'] as $capability) {
            $this->assertSame(
                '1.18',
                $registration['properties']['capabilities']['x-durable-workflow-version-gated-values'][$capability],
            );
        }

        $completion = $this->spec['components']['schemas']['WorkflowTaskCompleteRequest'];
        $this->assertSame(
            '#/components/schemas/StickyCacheClaim',
            $completion['properties']['sticky_cache']['$ref'],
        );

        $localActivityCommand = array_find(
            $this->spec['components']['schemas']['WorkflowCommand']['allOf'],
            static fn (array $condition): bool => ($condition['if']['properties']['type']['const'] ?? null) === 'record_local_activity',
        );
        $this->assertIsArray($localActivityCommand);
        $this->assertSame(
            ['activity_type', 'outcome', 'attempts'],
            $localActivityCommand['then']['required'],
        );
        $this->assertSame(100, $localActivityCommand['then']['properties']['attempts']['maxItems']);
        $this->assertSame(
            '1.19',
            $localActivityCommand['then']['properties']['attempts'][
                'x-durable-workflow-minimum-protocol-version'
            ],
        );
        $this->assertSame(
            '#/components/schemas/LocalActivityAttemptReport',
            $localActivityCommand['then']['properties']['attempts']['items']['$ref'],
        );

        $attempt = $this->spec['components']['schemas']['LocalActivityAttemptReport'];
        $this->assertSame(['attempt_number', 'outcome'], $attempt['required']);
        $this->assertSame('1.19', $attempt['x-durable-workflow-minimum-protocol-version']);
        $this->assertSame(1000, $attempt['properties']['heartbeats']['maxItems']);
        $this->assertSame(
            [
                ['type' => 'array'],
                ['type' => 'object', 'additionalProperties' => true],
            ],
            $this->spec['components']['schemas']['LocalActivityHeartbeatReport']['properties']['details']['oneOf'],
        );
        $this->assertSame(
            '1.19',
            $this->spec['components']['schemas']['LocalActivityHeartbeatReport'][
                'x-durable-workflow-minimum-protocol-version'
            ],
        );
        $this->assertSame(
            '1.19',
            $this->spec['components']['schemas']['LocalActivityRetryPolicy'][
                'x-durable-workflow-minimum-protocol-version'
            ],
        );

        $registrationFailures = $this->spec['components']['responses']['WorkerRegistrationFailure']['content']['application/json']['schema']['anyOf'];
        $completionFailures = $this->spec['components']['responses']['WorkflowTaskCompletionFailure']['content']['application/json']['schema']['anyOf'];
        $portableFailure = ['$ref' => '#/components/schemas/PortableWorkerAffinityFailure'];
        $this->assertContains($portableFailure, $registrationFailures);
        $this->assertContains($portableFailure, $completionFailures);
    }

    private function nativeAdvertisedVersion(): string
    {
        $runtime = file_get_contents(dirname(__DIR__, 2).'/src/runtime/mod.rs');
        $this->assertIsString($runtime);
        $this->assertSame(1, preg_match('/^pub const WORKER_PROTOCOL_VERSION: &str = "([0-9]+\.[0-9]+)";$/m', $runtime, $match));

        return $match[1];
    }

    /** @return list<string> */
    private static function acceptedVersions(string $version): array
    {
        [$major, $minor] = array_map('intval', explode('.', $version, 2));

        return array_map(
            static fn (int $acceptedMinor): string => sprintf('%d.%d', $major, $acceptedMinor),
            range(0, $minor),
        );
    }

    public function test_message_stream_completion_metadata_is_machine_described(): void
    {
        $contract = $this->spec['x-durable-workflow-message-streams-contract'];
        $this->assertSame('1.15', $contract['minimum_protocol_version']);
        $this->assertSame('message_streams', $contract['worker_capability']);
        $this->assertSame(
            ['message_stream_cursors', 'message_stream_waits'],
            $contract['completion_fields'],
        );

        $request = $this->spec['components']['schemas']['WorkflowTaskCompleteRequest'];
        $this->assertSame(
            '#/components/schemas/MessageStreamCursorAdvance',
            $request['properties']['message_stream_cursors']['items']['$ref'],
        );
        $this->assertSame(
            '#/components/schemas/MessageStreamWait',
            $request['properties']['message_stream_waits']['items']['$ref'],
        );
        $this->assertContains(
            'message_streams',
            $this->spec['components']['schemas']['WorkerServerCapabilities']['required'],
        );
    }

    public function test_workflow_memo_update_command_and_capability_are_machine_described(): void
    {
        $contract = $this->spec['x-durable-workflow-workflow-memo-update-contract'];
        $this->assertSame('1.14', $contract['minimum_protocol_version']);
        $this->assertSame('memo_upserts', $contract['worker_capability']);
        $this->assertSame(
            'workflow_metadata_capability_not_advertised',
            $contract['capability_enforcement']['completion_without_capability']['reason'],
        );
        $this->assertSame('upsert_memo', $contract['command']['type']);
        $this->assertSame(['sequence', 'entries'], $contract['history_event']['replay_identity']);
        $this->assertSame('runtime', $contract['external_payload_resolution_owner']);
        $this->assertFalse($contract['sdk_storage_drivers']);
        $this->assertSame(
            ['php', 'python', 'rust'],
            $contract['published_artifact_conformance']['worker_languages'],
        );
        $this->assertSame(
            ['standalone_server'],
            $contract['published_artifact_conformance']['runtime_targets'],
        );

        $capabilities = $this->spec['components']['schemas']['WorkerServerCapabilities'];
        $this->assertContains('workflow_memo_updates', $capabilities['required']);
        $this->assertSame(
            '#/components/schemas/WorkflowMemoUpdateCapability',
            $capabilities['properties']['workflow_memo_updates']['$ref'],
        );

        $commands = $this->spec['components']['schemas']['WorkflowTaskCompleteRequest']['properties']['commands'];
        $this->assertSame('#/components/schemas/WorkflowCommand', $commands['items']['$ref']);
        $memoCondition = $this->spec['components']['schemas']['WorkflowCommand']['allOf'][0];
        $this->assertSame('upsert_memo', $memoCondition['if']['properties']['type']['const']);
        $this->assertSame(['entries'], $memoCondition['then']['required']);
        $this->assertSame(
            '#/components/schemas/MemoEntriesPayloadEnvelope',
            $memoCondition['then']['properties']['entries']['$ref'],
        );
        $this->assertSame(
            'avro',
            $this->spec['components']['schemas']['InlineMemoEntriesPayloadEnvelope']['properties']['codec']['const'],
        );
        $this->assertSame(
            [
                ['$ref' => '#/components/schemas/InlineMemoEntriesPayloadEnvelope'],
                ['$ref' => './external-payload-transport.openapi.yaml#/components/schemas/RuntimeExternalPayloadEnvelope'],
                ['$ref' => '#/components/schemas/AvroJsonPayloadEnvelope'],
            ],
            $this->spec['components']['schemas']['MemoEntriesPayloadEnvelope']['oneOf'],
        );
    }

    public function test_typed_search_attribute_identity_and_version_gate_are_machine_described(): void
    {
        $contract = $this->spec['x-durable-workflow-typed-search-attributes-contract'];
        $this->assertSame('1.16', $contract['minimum_protocol_version']);
        $this->assertSame('typed_search_attributes', $contract['worker_capability']);
        $this->assertSame(
            'requires_active_lease_owner_registration_capability',
            $contract['capability_enforcement']['typed_history_routing'],
        );
        $this->assertSame(
            ['string', 'keyword', 'keyword_list', 'int', 'float', 'bool', 'datetime'],
            $contract['canonical_type_names'],
        );
        $this->assertSame('typed_search_attributes_unavailable', $contract['version_gate']['rejection_reason']);
        $this->assertSame(
            ['sequence', 'attributes', 'attribute_types'],
            $contract['history']['replay_identity'],
        );
        $this->assertSame(
            'unknown_type_identity_compare_value_only',
            $contract['history']['legacy_missing_metadata'],
        );

        $command = $this->spec['components']['schemas']['WorkflowCommand']['allOf'][1]['then']['properties'];
        $this->assertSame('1.16', $command['attribute_types']['x-durable-workflow-minimum-protocol-version']);
        $this->assertSame(
            ['string', 'keyword', 'keyword_list', 'int', 'float', 'bool', 'datetime'],
            $this->spec['components']['schemas']['SearchAttributeType']['enum'],
        );
        $this->assertContains(
            'typed_search_attributes',
            $this->spec['components']['schemas']['WorkerServerCapabilities']['required'],
        );
    }

    public function test_condition_wait_occurrence_identity_floor_and_replay_gate_are_machine_described(): void
    {
        $contract = $this->spec['x-durable-workflow-condition-wait-occurrence-identity-contract'];
        $this->assertSame('1.17', $contract['minimum_protocol_version']);
        $this->assertSame('condition_wait_occurrence_identity_unavailable', $contract['authoring_gate']['rejection_reason']);
        $this->assertFalse($contract['authoring_gate']['recorded']);
        $this->assertSame(
            ['cold_replay', 'cached_poll', 'redelivery'],
            $contract['replay_gate']['applies_to'],
        );
        $this->assertTrue(
            $contract['version_independence']['server_at_minimum_accepts_worker_1_16_for_unaffected_history'],
        );

        $capabilities = $this->spec['components']['schemas']['WorkerServerCapabilities'];
        // Optional: advertised by a server that enforces both gates.
        $this->assertNotContains('condition_wait_occurrence_identity', $capabilities['required']);
        $this->assertSame(
            '#/components/schemas/ConditionWaitOccurrenceIdentityCapability',
            $capabilities['properties']['condition_wait_occurrence_identity']['$ref'],
        );
        $conditionCapability = $this->spec['components']['schemas']['ConditionWaitOccurrenceIdentityCapability'];
        $this->assertSame('1.17', $conditionCapability['properties']['minimum_worker_protocol_version']['const']);

        $command = $this->spec['components']['schemas']['WorkflowCommand']['allOf'][2]['then']['properties'];
        $this->assertSame(
            '1.17',
            $command['condition_wait_occurrence_id']['x-durable-workflow-minimum-protocol-version'],
        );
        $this->assertSame(
            '#/components/responses/WorkerRegistrationFailure',
            $this->spec['paths']['/worker/register']['post']['responses']['409']['$ref'],
        );
        $this->assertSame(
            '#/components/responses/WorkflowTaskCompletionFailure',
            $this->spec['paths']['/worker/workflow-tasks/{taskId}/complete']['post']['responses']['409']['$ref'],
        );
    }

    #[DataProvider('pollRequestConflictTaskKindSetProvider')]
    public function test_same_poll_request_conflict_rejects_scalar_task_kind_sets(
        string $field,
        string $scalarValue,
    ): void {
        $conflict = $this->spec['components']['schemas']['PollRequestTaskKindsConflict'];
        $required = $conflict['allOf'][1]['required'];
        $properties = $conflict['allOf'][1]['properties'];

        $this->assertContains($field, $required);
        $this->assertArrayHasKey($field, $properties);
        $this->assertSame([
            'type' => 'array',
            'minItems' => 1,
            'maxItems' => 2,
            'uniqueItems' => true,
            'items' => [
                'type' => 'string',
                'enum' => ['workflow', 'update_validation'],
            ],
        ], $properties[$field]);

        $this->assertIsString($scalarValue);
        $this->assertNotSame(
            get_debug_type($scalarValue),
            $properties[$field]['type'],
            "A scalar {$field} must not match the published array type.",
        );
    }

    /**
     * @return array<string, array{field: string, scalarValue: string}>
     */
    public static function pollRequestConflictTaskKindSetProvider(): array
    {
        return [
            'requested task kinds' => [
                'field' => 'requested_task_kinds',
                'scalarValue' => 'workflow',
            ],
            'bound task kinds' => [
                'field' => 'bound_task_kinds',
                'scalarValue' => 'update_validation',
            ],
        ];
    }

    public function test_task_kind_sets_belong_to_the_poll_request_conflict_union_branch(): void
    {
        $response = $this->spec['components']['responses']['WorkflowTaskPollConflict'];
        $this->assertSame([
            ['$ref' => '#/components/schemas/PollRequestTaskKindsConflict'],
            ['$ref' => '#/components/schemas/CachedPollTaskKindConflict'],
            ['$ref' => '#/components/schemas/UpdateValidationCapabilityConflict'],
            ['$ref' => '#/components/schemas/DrainingPoll'],
            ['$ref' => '#/components/schemas/OtherWorkflowTaskPollConflict'],
        ], $response['content']['application/json']['schema']['oneOf']);

        $capabilityProperties = $this->spec['components']['schemas']['UpdateValidationCapabilityConflict']['allOf'][1]['properties'];
        $this->assertArrayNotHasKey('requested_task_kinds', $capabilityProperties);
        $this->assertArrayNotHasKey('bound_task_kinds', $capabilityProperties);
    }

    public function test_cached_task_kind_conflict_represents_legacy_discriminators_with_null(): void
    {
        $conflict = $this->spec['components']['schemas']['CachedPollTaskKindConflict']['allOf'][1];

        $this->assertContains('requested_task_kinds', $conflict['required']);
        $this->assertContains('cached_task_kind', $conflict['required']);
        $this->assertContains('cached_task_kind_state', $conflict['required']);
        $this->assertSame(
            ['type' => ['string', 'null'], 'minLength' => 1],
            $conflict['properties']['cached_task_kind'],
        );
        $this->assertSame([
            ['properties' => [
                'cached_task_kind' => ['type' => 'null'],
                'cached_task_kind_state' => ['const' => 'legacy_missing_discriminator'],
            ]],
            ['properties' => [
                'cached_task_kind' => ['type' => 'string', 'minLength' => 1],
                'cached_task_kind_state' => ['const' => 'unrequested_discriminator'],
            ]],
        ], $conflict['oneOf']);
    }
}
