<?php

declare(strict_types=1);

namespace App\Support;

final class WorkflowTaskFaultBackoff
{
    public const CONSECUTIVE_FAULTS = 'workflow_task_consecutive_faults';

    /** @param array<string, mixed> $payload */
    public static function nextFaultCount(array $payload): int
    {
        $prior = $payload[self::CONSECUTIVE_FAULTS] ?? null;

        return is_int($prior) ? min(max(0, $prior), PHP_INT_MAX - 1) + 1 : 1;
    }

    public static function delayMilliseconds(string $runId, int $faults): int
    {
        $exponent = min(6, max(1, $faults) - 1);
        $jitter = ord(hash('sha256', $runId, true)[0]);

        return min(60_000, (1_000 << $exponent) + $jitter);
    }
}
