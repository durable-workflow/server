<?php

declare(strict_types=1);

namespace Tests\Unit;

use App\Support\WorkflowTaskFaultBackoff;
use PHPUnit\Framework\TestCase;

final class WorkflowTaskFaultBackoffTest extends TestCase
{
    public function test_php_uses_the_same_fault_backoff_vector_as_native(): void
    {
        $raw = file_get_contents(__DIR__.'/../../rust/tests/fixtures/workflow-task-fault-backoff-v1.json');
        self::assertIsString($raw);
        $fixture = json_decode($raw, true, flags: JSON_THROW_ON_ERROR);
        $payload = [];
        $delays = [];

        foreach ($fixture['delay_milliseconds'] as $_) {
            $faults = WorkflowTaskFaultBackoff::nextFaultCount($payload);
            $payload[WorkflowTaskFaultBackoff::CONSECUTIVE_FAULTS] = $faults;
            $delays[] = WorkflowTaskFaultBackoff::delayMilliseconds($fixture['run_id'], $faults);
        }

        self::assertSame(10, $payload[WorkflowTaskFaultBackoff::CONSECUTIVE_FAULTS]);
        self::assertSame($fixture['delay_milliseconds'], $delays);
        self::assertSame(1, WorkflowTaskFaultBackoff::nextFaultCount([]));
        self::assertSame(PHP_INT_MAX, WorkflowTaskFaultBackoff::nextFaultCount([
            WorkflowTaskFaultBackoff::CONSECUTIVE_FAULTS => PHP_INT_MAX,
        ]));
    }
}
