<?php

declare(strict_types=1);

namespace Tests\Unit;

use PHPUnit\Framework\TestCase;

/**
 * Enforces the DW_* operator-facing contract described in
 * config/dw-contract.php. These assertions catch drift between the
 * contract, config/server.php, docker-compose.php-source.yml, k8s/secret.yaml, and
 * .env.example.
 */
class EnvContractTest extends TestCase
{
    private static string $repoRoot;

    /** @var array<string, mixed> */
    private static array $contract;

    public static function setUpBeforeClass(): void
    {
        self::$repoRoot = dirname(__DIR__, 2);
        self::$contract = require self::$repoRoot.'/config/dw-contract.php';
    }

    public function test_every_dw_var_in_config_server_php_appears_in_the_contract(): void
    {
        $source = file_get_contents(self::$repoRoot.'/config/server.php');
        $this->assertNotFalse($source, 'config/server.php must be readable');

        preg_match_all(
            "/EnvAuditor::env\\(\\s*'(DW_[A-Z0-9_]+)'/",
            $source,
            $matches,
        );

        $dwNames = array_unique($matches[1] ?? []);
        sort($dwNames);

        $this->assertNotEmpty(
            $dwNames,
            'config/server.php does not call EnvAuditor::env with any DW_* names',
        );

        foreach ($dwNames as $name) {
            $this->assertArrayHasKey(
                $name,
                self::$contract['vars'],
                "Variable {$name} is read by config/server.php but missing from config/dw-contract.php",
            );
        }
    }

    public function test_every_legacy_alias_in_config_server_php_matches_the_contract(): void
    {
        $source = file_get_contents(self::$repoRoot.'/config/server.php');
        $this->assertNotFalse($source);

        preg_match_all(
            "/EnvAuditor::env\\(\\s*'(DW_[A-Z0-9_]+)'\\s*,\\s*'([A-Z0-9_]+)'/",
            $source,
            $matches,
            PREG_SET_ORDER,
        );

        $this->assertNotEmpty($matches, 'config/server.php must use EnvAuditor::env');

        foreach ($matches as [, $dw, $legacy]) {
            $this->assertArrayHasKey($dw, self::$contract['vars'], "{$dw} missing from contract");
            $contractLegacy = self::$contract['vars'][$dw]['legacy'] ?? null;
            $this->assertSame(
                $legacy,
                $contractLegacy,
                "Legacy alias for {$dw}: config/server.php uses {$legacy}, contract declares "
                .var_export($contractLegacy, true),
            );
        }
    }

    public function test_query_task_timeout_default_tracks_worker_poll_cadence(): void
    {
        $source = file_get_contents(self::$repoRoot.'/config/server.php');
        $this->assertNotFalse($source);

        $this->assertSame(
            'min(max(DW_WORKER_POLL_TIMEOUT + 15, 40), 55)',
            self::$contract['vars']['DW_QUERY_TASK_TIMEOUT']['default'] ?? null,
        );
        $this->assertMatchesRegularExpression(
            "/EnvAuditor::env\(\s*'DW_WORKER_POLL_TIMEOUT'/",
            $source,
            'The query-task timeout default must derive from the worker long-poll cadence.',
        );
        $this->assertStringContainsString(
            '+ 15',
            $source,
            'The query-task timeout default must retain dispatch grace beyond one worker poll.',
        );
        $this->assertStringContainsString(
            '55',
            $source,
            'The query-task timeout default must reserve time for a structured response before the client transport deadline.',
        );
    }

    public function test_worker_replacement_defaults_fit_inside_synchronous_query_deadline(): void
    {
        $this->assertSame(
            '10',
            self::$contract['vars']['DW_WORKER_HEARTBEAT_INTERVAL_SECONDS']['default'] ?? null,
        );
        $this->assertSame(
            'max(DW_WORKER_HEARTBEAT_INTERVAL_SECONDS * 3, 30)',
            self::$contract['vars']['DW_WORKER_STALE_AFTER_SECONDS']['default'] ?? null,
        );
        $this->assertSame(
            'min(max(DW_WORKER_POLL_TIMEOUT + 15, 40), 55)',
            self::$contract['vars']['DW_QUERY_TASK_TIMEOUT']['default'] ?? null,
        );

        $heartbeatSeconds = 10;
        $staleAfterSeconds = max($heartbeatSeconds * 3, 30);
        $queryTimeoutSeconds = min(max(30 + 15, 40), 55);

        $this->assertLessThan($queryTimeoutSeconds, $staleAfterSeconds);
        $this->assertLessThan(60, $queryTimeoutSeconds);
    }

    public function test_docker_compose_uses_only_dw_or_framework_names(): void
    {
        $source = file_get_contents(self::$repoRoot.'/docker-compose.php-source.yml');
        $this->assertNotFalse($source);

        // Only audit container runtime env vars (under an `environment:`
        // block). Build args under `build.args:` are a separate surface
        // and intentionally keep the `WORKFLOW_PACKAGE_*` names because
        // they reference the bundled workflow package, not the server's
        // runtime configuration contract.
        $envBlocks = self::yamlBlocks($source, 'environment:');

        $violations = [];

        foreach ($envBlocks as $block) {
            preg_match_all('/^\s{6,}([A-Z][A-Z0-9_]*):\s/m', $block, $matches);

            foreach (array_unique($matches[1] ?? []) as $name) {
                if (str_starts_with($name, 'DW_')) {
                    $this->assertArrayHasKey(
                        $name,
                        self::$contract['vars'],
                        "docker-compose.php-source.yml references {$name} which is not in the contract",
                    );

                    continue;
                }

                if (str_starts_with($name, 'WORKFLOW_') || str_starts_with($name, 'ACTIVITY_')) {
                    $violations[] = $name;
                }
            }
        }

        $this->assertSame(
            [],
            $violations,
            'docker-compose.php-source.yml still defines legacy runtime env keys; rename to DW_*: '
            .implode(', ', array_unique($violations)),
        );
    }

    /**
     * Extract the text under each `$header:` block using leading-space
     * indentation as the block boundary. Good enough for docker-compose
     * where every `environment:` key lives under a service with a
     * predictable indent.
     *
     * @return list<string>
     */
    private static function yamlBlocks(string $source, string $header): array
    {
        $lines = preg_split("/\r?\n/", $source) ?: [];
        $blocks = [];
        $current = null;
        $headerIndent = null;

        foreach ($lines as $line) {
            if ($current !== null) {
                if (trim($line) === '') {
                    $current .= "\n";

                    continue;
                }

                $indent = strlen($line) - strlen(ltrim($line));
                if ($indent <= $headerIndent) {
                    $blocks[] = $current;
                    $current = null;
                    $headerIndent = null;
                } else {
                    $current .= $line."\n";

                    continue;
                }
            }

            if (preg_match("/^(\s*){$header}\s*$/", $line, $m)) {
                $headerIndent = strlen($m[1]);
                $current = '';
            }
        }

        if ($current !== null) {
            $blocks[] = $current;
        }

        return $blocks;
    }

    public function test_k8s_secret_uses_only_dw_or_framework_names(): void
    {
        $source = file_get_contents(self::$repoRoot.'/k8s/secret.yaml');
        $this->assertNotFalse($source);

        preg_match_all('/^\s{2,}([A-Z][A-Z0-9_]*):\s/m', $source, $matches);

        $seen = array_unique($matches[1] ?? []);
        $violations = [];

        foreach ($seen as $name) {
            if (str_starts_with($name, 'DW_')) {
                $this->assertArrayHasKey(
                    $name,
                    self::$contract['vars'],
                    "k8s/secret.yaml references {$name} which is not in the contract",
                );

                continue;
            }

            if (str_starts_with($name, 'WORKFLOW_') || str_starts_with($name, 'ACTIVITY_')) {
                $violations[] = $name;
            }
        }

        $this->assertSame(
            [],
            $violations,
            'k8s/secret.yaml still defines legacy env keys; rename to DW_*: '
            .implode(', ', $violations),
        );
    }

    public function test_env_example_uses_only_dw_or_framework_names(): void
    {
        $source = file_get_contents(self::$repoRoot.'/.env.example');
        $this->assertNotFalse($source);

        preg_match_all('/^([A-Z][A-Z0-9_]*)=/m', $source, $matches);

        $seen = array_unique($matches[1] ?? []);
        $violations = [];

        foreach ($seen as $name) {
            if (str_starts_with($name, 'DW_')) {
                $this->assertArrayHasKey(
                    $name,
                    self::$contract['vars'],
                    ".env.example references {$name} which is not in the contract",
                );

                continue;
            }

            if (str_starts_with($name, 'WORKFLOW_') || str_starts_with($name, 'ACTIVITY_')) {
                $violations[] = $name;
            }
        }

        $this->assertSame(
            [],
            $violations,
            '.env.example still lists legacy env keys; rename to DW_*: '
            .implode(', ', $violations),
        );
    }

    public function test_local_docker_compose_pins_topology_identity_for_long_running_services(): void
    {
        $source = file_get_contents(self::$repoRoot.'/docker-compose.php-source.yml');
        $this->assertNotFalse($source);

        foreach ([
            'DW_SERVER_TOPOLOGY_SHAPE: standalone_server',
            'DW_SERVER_PROCESS_CLASS: server_http_node',
            'DW_SERVER_PROCESS_CLASS: worker_node',
            'DW_SERVER_PROCESS_CLASS: scheduler_node',
        ] as $needle) {
            $this->assertStringContainsString(
                $needle,
                $source,
                "docker-compose.php-source.yml must contain {$needle} so local role surfaces match the running service class",
            );
        }
    }

    public function test_env_example_documents_topology_identity_defaults(): void
    {
        $source = file_get_contents(self::$repoRoot.'/.env.example');
        $this->assertNotFalse($source);

        foreach ([
            'DW_SERVER_TOPOLOGY_SHAPE=standalone_server',
            'DW_SERVER_PROCESS_CLASS=server_http_node',
        ] as $needle) {
            $this->assertStringContainsString(
                $needle,
                $source,
                ".env.example must contain {$needle} so local operators can discover the topology identity contract",
            );
        }
    }

    public function test_every_contract_entry_has_required_shape(): void
    {
        $this->assertArrayHasKey('prefix', self::$contract);
        $this->assertArrayHasKey('vars', self::$contract);
        $this->assertArrayHasKey('framework', self::$contract);

        foreach (self::$contract['vars'] as $name => $meta) {
            $this->assertIsString($name);
            $this->assertStringStartsWith('DW_', $name);
            $this->assertIsArray($meta);
            $this->assertArrayHasKey('description', $meta, "{$name} must document a description");
            $this->assertArrayHasKey('since', $meta, "{$name} must declare the introducing version");

            if (array_key_exists('legacy', $meta) && $meta['legacy'] !== null) {
                $this->assertIsString($meta['legacy']);
                $this->assertNotSame('', $meta['legacy']);
                $this->assertDoesNotMatchRegularExpression(
                    '/^DW_/',
                    $meta['legacy'],
                    "{$name}'s legacy alias must not itself be a DW_* name",
                );
            }
        }
    }

    public function test_role_scoped_credential_contract_documents_worker_registration_permissions(): void
    {
        foreach ([
            'DW_WORKER_TOKEN',
            'DW_WORKER_SIGNATURE_KEY',
            'DW_OPERATOR_TOKEN',
            'DW_OPERATOR_SIGNATURE_KEY',
            'DW_ADMIN_TOKEN',
            'DW_ADMIN_SIGNATURE_KEY',
        ] as $name) {
            $description = self::$contract['vars'][$name]['description'] ?? '';

            $this->assertStringContainsString(
                'worker registration',
                $description,
                "{$name} must describe worker registration access",
            );
        }

        foreach ([
            'DW_OPERATOR_TOKEN',
            'DW_OPERATOR_SIGNATURE_KEY',
            'DW_ADMIN_TOKEN',
            'DW_ADMIN_SIGNATURE_KEY',
        ] as $name) {
            $description = self::$contract['vars'][$name]['description'] ?? '';

            $this->assertStringContainsString(
                'polling remains worker-only',
                $description,
                "{$name} must keep worker polling separate from diagnostic registration",
            );
        }
    }

    /**
     * DW_MAX_HISTORY_EVENTS is documented as having no effect (#504). No
     * Server release has read it. If code starts reading the variable or its
     * config key, this fails so the contract and docs change with it.
     */
    public function test_max_history_events_stays_unread(): void
    {
        $roots = ['app', 'bootstrap', 'config', 'database', 'routes', 'vendor/durable-workflow/workflow/src'];
        $found = [];

        foreach ($roots as $root) {
            $directory = self::$repoRoot.'/'.$root;
            if (! is_dir($directory)) {
                continue;
            }
            $files = new \RecursiveIteratorIterator(new \RecursiveDirectoryIterator($directory, \FilesystemIterator::SKIP_DOTS));
            foreach ($files as $file) {
                if ($file->getExtension() !== 'php') {
                    continue;
                }
                $source = (string) file_get_contents($file->getPathname());
                $count = preg_match_all('/max_events_per_run|(?:DW|WORKFLOW)_MAX_HISTORY_EVENTS/', $source);
                if ($count > 0) {
                    $found[substr($file->getPathname(), strlen(self::$repoRoot) + 1)] = $count;
                }
            }
        }

        // config/server.php maps both names to the key on one line; the
        // contract names the variable and its legacy alias. Nothing else.
        ksort($found);
        $this->assertSame(
            ['config/dw-contract.php' => 2, 'config/server.php' => 3],
            $found,
            'Something now reads DW_MAX_HISTORY_EVENTS; change its contract and docs with it (#504)',
        );
        $this->assertStringStartsWith('Has no effect.', self::$contract['vars']['DW_MAX_HISTORY_EVENTS']['description']);
    }
}
