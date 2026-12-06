<?php

namespace Tests\Unit;

use DurableWorkflow\Server\Ci\OpenApiDocumentEvolution;
use PHPUnit\Framework\AssertionFailedError;
use PHPUnit\Framework\TestCase;
use RuntimeException;
use Symfony\Component\Yaml\Yaml;
use Tests\Support\OpenApiSchema;

require_once dirname(__DIR__, 2).'/scripts/ci/OpenApiDocumentEvolution.php';
require_once dirname(__DIR__).'/Support/OpenApiSchema.php';

class OpenApiDocumentEvolutionTest extends TestCase
{
    public function test_empty_poll_schema_accepts_the_published_wake_and_ordinary_empty_replies(): void
    {
        $schema = OpenApiSchema::fromFile(dirname(__DIR__, 2).'/resources/platform-protocol-specs/worker-protocol-api.openapi.yaml');
        foreach (['empty', 'timeout', 'task_queue_changed'] as $status) {
            $schema->assertReferenceMatches('#/components/schemas/EmptyPoll/allOf/1', (object) ['task' => null, 'poll_status' => $status]);
        }
    }

    public function test_empty_poll_wake_schema_does_not_grant_a_task(): void
    {
        $this->expectException(AssertionFailedError::class);
        OpenApiSchema::fromFile(dirname(__DIR__, 2).'/resources/platform-protocol-specs/worker-protocol-api.openapi.yaml')
            ->assertReferenceMatches('#/components/schemas/EmptyPoll/allOf/1', (object) [
                'task' => (object) ['task_id' => 'not-a-wake'], 'poll_status' => 'task_queue_changed',
            ]);
    }

    public function test_empty_poll_schema_preserves_unknown_status_refusal(): void
    {
        $this->expectException(AssertionFailedError::class);
        OpenApiSchema::fromFile(dirname(__DIR__, 2).'/resources/platform-protocol-specs/worker-protocol-api.openapi.yaml')
            ->assertReferenceMatches('#/components/schemas/EmptyPoll/allOf/1', (object) ['task' => null, 'poll_status' => 'unknown']);
    }

    public function test_native_source_checks_compare_the_candidate_to_the_exact_base_revision(): void
    {
        $root = dirname(__DIR__, 2);
        $workflow = Yaml::parseFile($root.'/.github/workflows/native-source.yml');
        $contracts = $workflow['jobs']['contracts'] ?? [];
        $steps = array_column($contracts['steps'] ?? [], 'run', 'name');

        $this->assertSame(
            '${{ github.event.pull_request.base.sha || github.event.merge_group.base_sha || github.event.before || inputs.base_sha }}',
            $contracts['env']['BASE_SHA'] ?? null,
        );
        $this->assertSame(
            'bash scripts/ci/check-worker-openapi-reference.sh "$BASE_SHA"',
            $steps['Require versioned worker OpenAPI evolution'] ?? null,
        );
        $this->assertSame(
            'bash scripts/ci/portable-reference-contracts.sh',
            $steps['Run portable repository contracts without Laravel source'] ?? null,
        );
        $this->assertStringContainsString(
            'OpenApiDocumentEvolutionTest.php',
            file_get_contents($root.'/scripts/ci/portable-reference-contracts.sh'),
        );
    }

    public function test_it_rejects_semantic_changes_that_reuse_a_document_version(): void
    {
        $candidate = $this->document();
        $candidate['paths']['/worker/poll']['post']['responses']['409'] = [
            'description' => 'Conflict',
        ];

        $this->expectException(RuntimeException::class);
        $this->expectExceptionMessage('Semantic OpenAPI changes require a new info.version');

        OpenApiDocumentEvolution::assertVersionedChange($this->document(), $candidate);
    }

    public function test_it_allows_semantic_changes_with_a_new_document_version(): void
    {
        $candidate = $this->document('9');
        $candidate['paths']['/worker/poll']['post']['responses']['409'] = [
            'description' => 'Conflict',
        ];

        $result = OpenApiDocumentEvolution::assertVersionedChange($this->document(), $candidate);

        $this->assertSame('8', $result['previous_version']);
        $this->assertSame('9', $result['candidate_version']);
        $this->assertTrue($result['semantic_shape_changed']);
    }

    public function test_it_allows_description_only_edits_without_a_version_change(): void
    {
        $candidate = $this->document();
        $candidate['info']['description'] = 'Reworded document description.';
        $candidate['paths']['/worker/poll']['post']['description'] = 'Reworded operation description.';
        $candidate['paths']['/worker/poll']['post']['responses']['200']['description'] = 'Reworded response description.';
        $candidate['components']['schemas']['PollResult']['description'] = 'Reworded schema description.';

        $result = OpenApiDocumentEvolution::assertVersionedChange($this->document(), $candidate);

        $this->assertFalse($result['semantic_shape_changed']);
        $this->assertSame('8', $result['candidate_version']);
    }

    public function test_a_description_key_inside_a_schema_const_remains_semantic(): void
    {
        $previous = $this->document();
        $previous['components']['schemas']['PollResult']['const'] = ['description' => 'old'];
        $candidate = $previous;
        $candidate['components']['schemas']['PollResult']['const'] = ['description' => 'new'];

        $this->expectException(RuntimeException::class);
        $this->expectExceptionMessage('Semantic OpenAPI changes require a new info.version');

        OpenApiDocumentEvolution::assertVersionedChange($previous, $candidate);
    }

    public function test_a_wire_property_named_description_remains_semantic(): void
    {
        $candidate = $this->document();
        $candidate['paths']['/worker/poll']['post']['responses']['200']['content'] = [
            'application/json' => [
                'schema' => [
                    'type' => 'object',
                    'properties' => [
                        'description' => ['type' => 'string'],
                    ],
                ],
            ],
        ];

        $this->expectException(RuntimeException::class);
        $this->expectExceptionMessage('Semantic OpenAPI changes require a new info.version');

        OpenApiDocumentEvolution::assertVersionedChange($this->document(), $candidate);
    }

    public function test_it_ignores_mapping_key_order_but_preserves_list_order(): void
    {
        $previous = $this->document();
        $candidate = $this->document();
        $candidate['info'] = array_reverse($candidate['info'], true);

        $this->assertFalse(
            OpenApiDocumentEvolution::assertVersionedChange($previous, $candidate)['semantic_shape_changed'],
        );

        $candidate['tags'] = array_reverse($candidate['tags']);

        $this->expectException(RuntimeException::class);
        OpenApiDocumentEvolution::assertVersionedChange($previous, $candidate);
    }

    public function test_it_rejects_a_document_version_rollback(): void
    {
        $this->expectException(RuntimeException::class);
        $this->expectExceptionMessage('must not move backwards');

        OpenApiDocumentEvolution::assertVersionedChange(
            $this->document('9'),
            $this->document('8'),
        );
    }

    /**
     * @return array<string, mixed>
     */
    private function document(string $version = '8'): array
    {
        return [
            'openapi' => '3.1.0',
            'info' => [
                'title' => 'durable-workflow.v2.worker-protocol-api',
                'version' => $version,
                'description' => 'Worker protocol.',
            ],
            'tags' => [
                ['name' => 'worker'],
                ['name' => 'workflow-task'],
            ],
            'paths' => [
                '/worker/poll' => [
                    'post' => [
                        'description' => 'Poll for work.',
                        'responses' => [
                            '200' => ['description' => 'Poll result.'],
                        ],
                    ],
                ],
            ],
            'components' => [
                'schemas' => [
                    'PollResult' => [
                        'description' => 'Poll result schema.',
                        'type' => 'object',
                    ],
                ],
            ],
        ];
    }
}
