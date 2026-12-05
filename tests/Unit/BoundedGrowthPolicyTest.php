<?php

declare(strict_types=1);

namespace Tests\Unit;

use App\Database\PhpDatabaseOwnership;
use App\Support\WorkerCompatibilityHeartbeatRecorder;
use FilesystemIterator;
use PHPUnit\Framework\TestCase;
use RecursiveDirectoryIterator;
use RecursiveIteratorIterator;

class BoundedGrowthPolicyTest extends TestCase
{
    private static string $repoRoot;

    /** @var array<string, mixed> */
    private static array $policy;

    public static function setUpBeforeClass(): void
    {
        self::$repoRoot = dirname(__DIR__, 2);
        self::$policy = require self::$repoRoot.'/config/dw-bounded-growth.php';
    }

    public function test_every_server_cache_prefix_literal_in_app_source_is_declared(): void
    {
        $declared = $this->declaredCachePrefixes();
        $seen = $this->serverCachePrefixesInAppSource();

        $this->assertNotEmpty($seen, 'No server cache prefixes were found in app source.');

        foreach ($seen as $prefix) {
            $this->assertTrue(
                $this->sourcePrefixHasPolicy($prefix, $declared),
                "{$prefix} appears in app source but is missing from config/dw-bounded-growth.php cache_keys.",
            );
        }
    }

    public function test_every_declared_cache_prefix_is_still_used_by_app_source(): void
    {
        $seen = $this->serverCachePrefixesInAppSource();

        foreach ($this->declaredCachePrefixes() as $prefix) {
            $this->assertTrue(
                $this->policyPrefixAppearsInSource($prefix, $seen),
                "{$prefix} is declared in config/dw-bounded-growth.php but was not found in app source.",
            );
        }
    }

    public function test_every_dw_metric_literal_in_bounded_growth_source_is_declared(): void
    {
        $declared = array_keys($this->policyMetrics());
        $seen = $this->metricNamesInBoundedGrowthSource();

        $this->assertNotEmpty($seen, 'No dw_* metric names were found in bounded-growth source.');

        foreach ($seen as $metric) {
            $this->assertContains(
                $metric,
                $declared,
                "{$metric} appears in bounded-growth source but is missing from config/dw-bounded-growth.php metrics.",
            );
        }
    }

    public function test_every_declared_metric_is_still_used_by_bounded_growth_source(): void
    {
        $seen = $this->metricNamesInBoundedGrowthSource();

        foreach (array_keys($this->policyMetrics()) as $metric) {
            $this->assertContains(
                $metric,
                $seen,
                "{$metric} is declared in config/dw-bounded-growth.php but was not found in bounded-growth source.",
            );
        }
    }

    public function test_command_names_are_not_cache_keys_but_dynamic_prefixes_still_need_policy(): void
    {
        $commands = $this->serverCommandLiterals();
        $this->assertNull($this->normalizeServerCacheLiteral('server:bootstrap', $commands));
        $this->assertNull($this->normalizeServerCacheLiteral('server:assert-php-database', $commands));
        $prefix = $this->normalizeServerCacheLiteral('server:bootstrap:worker:%s', $commands);
        $this->assertSame('server:bootstrap:worker:', $prefix);
        $this->assertFalse($this->sourcePrefixHasPolicy($prefix, $this->declaredCachePrefixes()));
    }

    public function test_schema_marker_is_not_a_metric_but_unknown_metrics_still_need_policy(): void
    {
        $metrics = $this->metricNamesFromSource('SELECT dw_server_schema; dw_unregistered_counter_total{namespace="x"} 1');
        $this->assertSame(['dw_unregistered_counter_total'], $metrics);
        $this->assertArrayNotHasKey($metrics[0], $this->policyMetrics());
    }

    public function test_cache_policy_entries_have_review_fields(): void
    {
        $required = [
            'owner',
            'prefix',
            'dimensions',
            'ttl',
            'bound',
            'admission',
            'eviction',
        ];

        foreach ($this->policyCacheKeys() as $id => $entry) {
            $this->assertIsString($id);
            $this->assertNotSame('', $id);

            foreach ($required as $field) {
                $this->assertArrayHasKey($field, $entry, "{$id} is missing {$field}");
            }

            $this->assertIsString($entry['owner'], "{$id}.owner must be a class string");
            $this->assertNotSame('', $entry['owner'], "{$id}.owner must not be empty");
            $this->assertIsString($entry['prefix'], "{$id}.prefix must be a string");
            $this->assertStringStartsWith('server:', $entry['prefix'], "{$id}.prefix must use the server: namespace");
            $this->assertIsArray($entry['dimensions'], "{$id}.dimensions must be an array");
            $this->assertNotEmpty($entry['dimensions'], "{$id}.dimensions must list key dimensions");

            foreach (['ttl', 'bound', 'admission', 'eviction'] as $field) {
                $this->assertIsString($entry[$field], "{$id}.{$field} must be a string");
                $this->assertNotSame('', trim($entry[$field]), "{$id}.{$field} must not be empty");
            }
        }
    }

    public function test_policy_owners_reference_existing_code(): void
    {
        foreach ($this->policyCacheKeys() as $id => $entry) {
            $this->assertPolicyOwnerExists((string) ($entry['owner'] ?? ''), $id);
        }

        foreach ($this->policyMetrics() as $metric => $entry) {
            $this->assertPolicyOwnerExists((string) ($entry['owner'] ?? ''), $metric);
        }
    }

    public function test_worker_compatibility_heartbeat_throttle_has_a_draining_per_worker_bound(): void
    {
        $policy = $this->policyCacheKeys()['worker_compatibility_heartbeat'] ?? null;

        $this->assertIsArray($policy);
        $this->assertSame(WorkerCompatibilityHeartbeatRecorder::class, $policy['owner'] ?? null);
        $this->assertSame('server:worker-compatibility-heartbeat:', $policy['prefix'] ?? null);
        $this->assertSame(['namespace_hash', 'worker_id_hash'], $policy['dimensions'] ?? null);
        $this->assertSame('workflows.v2.compatibility.heartbeat_ttl_seconds', $policy['ttl_config'] ?? null);
        $this->assertSame(3, $policy['ttl_divisor'] ?? null);
        $this->assertSame(1, $policy['active_keys_per_scope'] ?? null);
        $this->assertTrue($policy['drains_to_zero'] ?? false);
    }

    public function test_metric_policy_entries_have_cardinality_fields(): void
    {
        $required = [
            'owner',
            'surface',
            'dimensions',
            'cardinality',
            'selection',
            'suppression',
        ];

        foreach ($this->policyMetrics() as $metric => $entry) {
            $this->assertMatchesRegularExpression('/^dw_[a-z0-9_]+$/', $metric);

            foreach ($required as $field) {
                $this->assertArrayHasKey($field, $entry, "{$metric} is missing {$field}");
            }

            $this->assertIsString($entry['owner'], "{$metric}.owner must be a class string");
            $this->assertIsString($entry['surface'], "{$metric}.surface must be a string");
            $this->assertIsArray($entry['dimensions'], "{$metric}.dimensions must be an array");

            foreach ($entry['dimensions'] as $dimension => $cardinalityClass) {
                $this->assertIsString($dimension, "{$metric}.dimensions keys must be label names");
                $this->assertNotSame('', trim($dimension), "{$metric}.dimensions must not contain empty label names");
                $this->assertIsString($cardinalityClass, "{$metric}.dimensions.{$dimension} must describe the cardinality policy");
                $this->assertNotSame('', trim($cardinalityClass), "{$metric}.dimensions.{$dimension} must not be empty");

                if (in_array($dimension, $this->userControlledMetricDimensions(), true)) {
                    $this->assertMatchesRegularExpression(
                        '/(^|_)(bounded|finite|request_scope|no_label)($|_)/',
                        $cardinalityClass,
                        "{$metric}.dimensions.{$dimension} is user-controlled and must be explicitly bounded or kept out of labels.",
                    );
                }
            }

            foreach (['cardinality', 'selection', 'suppression'] as $field) {
                $this->assertIsString($entry[$field], "{$metric}.{$field} must be a string");
                $this->assertNotSame('', trim($entry[$field]), "{$metric}.{$field} must not be empty");
            }
        }
    }

    public function test_every_metric_dimension_uses_bounded_growth_taxonomy(): void
    {
        foreach ($this->policyMetrics() as $metric => $entry) {
            $dimensions = $entry['dimensions'] ?? [];
            $this->assertIsArray($dimensions, "{$metric}.dimensions must be an array");

            foreach ($dimensions as $dimension => $cardinalityClass) {
                $this->assertIsString(
                    $cardinalityClass,
                    "{$metric}.dimensions.{$dimension} cardinality class must be a string",
                );
                $this->assertMatchesRegularExpression(
                    '/(^|_)(bounded|finite|request_scope|no_label)($|_)/',
                    $cardinalityClass,
                    "{$metric}.dimensions.{$dimension} must declare a bounded, finite, request_scope, "
                    .'or no_label cardinality class so future scrape/export metrics cannot ship with '
                    .'unbounded labels even when the dimension name is not on the user-controlled list.',
                );
            }
        }
    }

    public function test_prometheus_labels_in_bounded_growth_source_match_metric_policy_dimensions(): void
    {
        $declared = $this->policyMetrics();

        foreach ($this->prometheusLabelsInBoundedGrowthSource() as $metric => $labels) {
            $this->assertArrayHasKey($metric, $declared, "{$metric} exposes Prometheus labels but has no metric policy.");

            $declaredLabels = array_keys($declared[$metric]['dimensions'] ?? []);
            sort($declaredLabels);

            $this->assertSame(
                $declaredLabels,
                $labels,
                "{$metric} Prometheus labels must exactly match config/dw-bounded-growth.php dimensions.",
            );
        }
    }

    public function test_bounded_growth_document_references_each_declared_surface(): void
    {
        $document = file_get_contents(self::$repoRoot.'/docs/bounded-growth.md');
        $this->assertNotFalse($document, 'docs/bounded-growth.md must be readable');

        foreach ($this->policyCacheKeys() as $id => $entry) {
            $this->assertStringContainsString($id, $document, "docs/bounded-growth.md must mention {$id}");
            $this->assertStringContainsString($entry['prefix'], $document, "docs/bounded-growth.md must mention {$entry['prefix']}");
        }

        foreach (array_keys($this->policyMetrics()) as $metric) {
            $this->assertStringContainsString($metric, $document, "docs/bounded-growth.md must mention {$metric}");
        }
    }

    public function test_polling_scan_limit_entries_have_review_fields(): void
    {
        $required = [
            'owner',
            'config',
            'default',
            'scope',
            'bound',
        ];

        foreach ($this->policyPollingScanLimits() as $id => $entry) {
            $this->assertIsString($id);
            $this->assertNotSame('', $id);

            foreach ($required as $field) {
                $this->assertArrayHasKey($field, $entry, "{$id} is missing {$field}");
            }

            $this->assertPolicyOwnerExists((string) ($entry['owner'] ?? ''), $id);
            $this->assertMatchesRegularExpression(
                '/^server\.polling\.[a-z0-9_]+_scan_limit$/',
                (string) ($entry['config'] ?? ''),
                "{$id}.config must name a server polling scan-limit key.",
            );
            $this->assertIsInt($entry['default'], "{$id}.default must be an integer");
            $this->assertGreaterThan(0, $entry['default'], "{$id}.default must be positive");

            foreach (['scope', 'bound'] as $field) {
                $this->assertIsString($entry[$field], "{$id}.{$field} must be a string");
                $this->assertNotSame('', trim($entry[$field]), "{$id}.{$field} must not be empty");
            }
        }
    }

    public function test_worker_polling_scan_limits_are_declared_and_documented(): void
    {
        $declared = [];
        $document = file_get_contents(self::$repoRoot.'/docs/bounded-growth.md');
        $this->assertNotFalse($document, 'docs/bounded-growth.md must be readable');

        foreach ($this->policyPollingScanLimits() as $id => $entry) {
            $config = (string) ($entry['config'] ?? '');
            $declared[] = $config;

            $this->assertStringContainsString($id, $document, "docs/bounded-growth.md must mention {$id}");
            $this->assertStringContainsString($config, $document, "docs/bounded-growth.md must mention {$config}");
        }

        foreach ($this->pollingScanLimitConfigsInAppSource() as $config) {
            $this->assertContains(
                $config,
                $declared,
                "{$config} appears in app source but is missing from config/dw-bounded-growth.php polling_scan_limits.",
            );
        }
    }

    /**
     * @return array<string, array<string, mixed>>
     */
    private function policyCacheKeys(): array
    {
        $cacheKeys = self::$policy['cache_keys'] ?? null;

        $this->assertIsArray($cacheKeys, 'config/dw-bounded-growth.php must define cache_keys.');

        return $cacheKeys;
    }

    /**
     * @return array<string, array<string, mixed>>
     */
    private function policyMetrics(): array
    {
        $metrics = self::$policy['metrics'] ?? null;

        $this->assertIsArray($metrics, 'config/dw-bounded-growth.php must define metrics.');

        return $metrics;
    }

    /**
     * @return array<string, array<string, mixed>>
     */
    private function policyPollingScanLimits(): array
    {
        $scanLimits = self::$policy['polling_scan_limits'] ?? null;

        $this->assertIsArray($scanLimits, 'config/dw-bounded-growth.php must define polling_scan_limits.');
        $this->assertNotEmpty($scanLimits, 'config/dw-bounded-growth.php polling_scan_limits must not be empty.');

        return $scanLimits;
    }

    /**
     * @return list<string>
     */
    private function pollingScanLimitConfigsInAppSource(): array
    {
        $configs = [];

        foreach ($this->phpFiles(self::$repoRoot.'/app') as $file) {
            $source = file_get_contents($file);
            $this->assertNotFalse($source, "{$file} must be readable");

            preg_match_all('/config\(\s*[\'"](server\.polling\.[a-z0-9_]+_scan_limit)[\'"]/', $source, $matches);

            foreach ($matches[1] ?? [] as $config) {
                $configs[$config] = $config;
            }
        }

        $configs = array_values($configs);
        sort($configs);

        return $configs;
    }

    /**
     * @return list<string>
     */
    private function declaredCachePrefixes(): array
    {
        $prefixes = array_map(
            static fn (array $entry): string => (string) ($entry['prefix'] ?? ''),
            array_values($this->policyCacheKeys()),
        );

        $prefixes = array_values(array_filter($prefixes, static fn (string $prefix): bool => $prefix !== ''));
        sort($prefixes);

        return $prefixes;
    }

    /**
     * @return list<string>
     */
    private function serverCachePrefixesInAppSource(): array
    {
        $prefixes = [];
        $commands = $this->serverCommandLiterals();

        foreach ($this->phpFiles(self::$repoRoot.'/app') as $file) {
            $source = file_get_contents($file);
            $this->assertNotFalse($source, "{$file} must be readable");

            preg_match_all('/[\'"]((?:server:)[^\'"]+)/', $source, $matches);

            foreach ($matches[1] ?? [] as $literal) {
                $prefix = $this->normalizeServerCacheLiteral($literal, $commands);

                if ($prefix !== null) {
                    $prefixes[$prefix] = $prefix;
                }
            }
        }

        $prefixes = array_values($prefixes);
        sort($prefixes);

        return $prefixes;
    }

    /** @return list<string> */
    private function serverCommandLiterals(): array
    {
        $commands = [];
        foreach ([...$this->phpFiles(self::$repoRoot.'/app'), self::$repoRoot.'/routes/console.php'] as $file) {
            $source = file_get_contents($file);
            preg_match_all('/(?:\$signature\s*=|Artisan::command\()\s*[\'\"](server:[^\'\"]+)[\'\"]/', $source, $matches);
            foreach ($matches[1] ?? [] as $signature) {
                $commands[] = trim($signature);
                $commands[] = preg_split('/\s+/', trim($signature))[0];
            }
        }

        return array_values(array_unique($commands));
    }

    private function normalizeServerCacheLiteral(string $literal, array $commands = []): ?string
    {
        if (in_array(trim($literal), $commands, true)) {
            return null;
        }

        $literal = preg_replace('/%[a-zA-Z].*$/', '', $literal) ?? $literal;
        $lastColon = strrpos($literal, ':');

        if ($lastColon === false) {
            return null;
        }

        $prefix = substr($literal, 0, $lastColon + 1);

        return str_starts_with($prefix, 'server:') ? $prefix : null;
    }

    /**
     * @param  list<string>  $candidates
     */
    private function sourcePrefixHasPolicy(string $sourcePrefix, array $candidates): bool
    {
        foreach ($candidates as $candidate) {
            if (str_starts_with($sourcePrefix, $candidate)) {
                return true;
            }
        }

        return false;
    }

    /**
     * @param  list<string>  $sourcePrefixes
     */
    private function policyPrefixAppearsInSource(string $policyPrefix, array $sourcePrefixes): bool
    {
        foreach ($sourcePrefixes as $sourcePrefix) {
            if (str_starts_with($sourcePrefix, $policyPrefix)) {
                return true;
            }
        }

        return false;
    }

    /**
     * @return list<string>
     */
    private function metricNamesInBoundedGrowthSource(): array
    {
        $metrics = [];

        foreach ($this->metricSourceFiles() as $file) {
            $source = file_get_contents($file);
            $this->assertNotFalse($source, "{$file} must be readable");

            foreach ($this->metricNamesFromSource($source) as $metric) {
                $metrics[$metric] = $metric;
            }
        }

        $metrics = array_values($metrics);
        sort($metrics);

        return $metrics;
    }

    /** @return list<string> */
    private function metricNamesFromSource(string $source): array
    {
        preg_match_all('/\bdw_[a-z0-9_]+\b/', $source, $matches);

        // The reserved persistence relation is not emitted telemetry. Every
        // other dw_* identifier still needs a metric policy.
        return array_values(array_filter($matches[0] ?? [], static fn (string $name): bool => $name !== PhpDatabaseOwnership::MARKER_TABLE));
    }

    /**
     * @return array<string, list<string>>
     */
    private function prometheusLabelsInBoundedGrowthSource(): array
    {
        $labelsByMetric = [];

        foreach ($this->metricSourceFiles() as $file) {
            $source = file_get_contents($file);
            $this->assertNotFalse($source, "{$file} must be readable");

            preg_match_all('/\b(dw_[a-z0-9_]+)\{+([^}\n]*)\}+/m', $source, $matches, PREG_SET_ORDER);

            foreach ($matches as $match) {
                $metric = $match[1];
                $labels = $labelsByMetric[$metric] ?? [];

                preg_match_all('/(?:^|,)\s*([a-zA-Z_:][a-zA-Z0-9_:]*)\s*=/', $match[2], $labelMatches);

                foreach ($labelMatches[1] ?? [] as $label) {
                    $labels[$label] = $label;
                }

                $labelsByMetric[$metric] = $labels;
            }
        }

        foreach ($labelsByMetric as $metric => $labels) {
            $labels = array_values($labels);
            sort($labels);
            $labelsByMetric[$metric] = $labels;
        }

        ksort($labelsByMetric);

        return $labelsByMetric;
    }

    /**
     * @return list<string>
     */
    private function userControlledMetricDimensions(): array
    {
        return [
            'activity_type',
            'build_id',
            'namespace',
            'queue',
            'run_id',
            'task_queue',
            'worker_id',
            'workflow_id',
            'workflow_type',
        ];
    }

    private function assertPolicyOwnerExists(string $owner, string $policyId): void
    {
        $this->assertNotSame('', trim($owner), "{$policyId}.owner must not be empty");

        if (class_exists($owner)) {
            return;
        }

        $path = self::$repoRoot.'/'.ltrim($owner, '/');

        $this->assertFileExists(
            $path,
            "{$policyId}.owner must be an autoloadable class or repo-relative file path.",
        );
    }

    /**
     * @return list<string>
     */
    private function metricSourceFiles(): array
    {
        return [
            ...$this->filesWithExtensions(self::$repoRoot.'/app', ['php']),
            ...$this->filesWithExtensions(self::$repoRoot.'/routes', ['php']),
            self::$repoRoot.'/resources/server-environment-contract.json',
            self::$repoRoot.'/rust/src/runtime/http_request_metrics.rs',
            ...$this->filesWithExtensions(self::$repoRoot.'/scripts/perf', ['py', 'sh']),
        ];
    }

    /**
     * @return list<string>
     */
    private function phpFiles(string $directory): array
    {
        return $this->filesWithExtensions($directory, ['php']);
    }

    /**
     * @param  list<string>  $extensions
     * @return list<string>
     */
    private function filesWithExtensions(string $directory, array $extensions): array
    {
        $files = [];
        $iterator = new RecursiveIteratorIterator(
            new RecursiveDirectoryIterator($directory, FilesystemIterator::SKIP_DOTS),
        );

        foreach ($iterator as $file) {
            if (! $file->isFile() || ! in_array($file->getExtension(), $extensions, true)) {
                continue;
            }

            $files[] = $file->getPathname();
        }

        sort($files);

        return $files;
    }
}
