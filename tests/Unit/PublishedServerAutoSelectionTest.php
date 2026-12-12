<?php

namespace Tests\Unit;

use PHPUnit\Framework\TestCase;

/**
 * The PHP 2.x Server is retired (Server #1727): a published-artifact runner
 * that picks a server tag on its own must pick a native 3.x release, so a
 * retired PHP release never silently becomes the server it qualifies.
 */
class PublishedServerAutoSelectionTest extends TestCase
{
    private const RUNNERS = [
        'scripts/conformance/replay-published-artifacts.sh',
    ];

    public function test_every_tag_listing_runner_is_known(): void
    {
        $listing = [];
        foreach (glob($this->root().'/scripts/conformance/*') ?: [] as $path) {
            if (! is_file($path)) {
                continue;
            }
            $source = (string) file_get_contents($path);
            if (str_contains($source, 'repositories/durableworkflow/server/tags?')) {
                $listing[] = 'scripts/conformance/'.basename($path);
            }
        }
        sort($listing);
        $known = self::RUNNERS;
        sort($known);

        $this->assertSame($known, $listing, 'a runner that lists durableworkflow/server tags must restrict its choice to the native line');
    }

    public function test_python_runners_choose_only_native_3_tags(): void
    {
        foreach (self::RUNNERS as $runner) {
            $source = (string) file_get_contents($this->root().'/'.$runner);
            $this->assertMatchesRegularExpression(
                '/(?:is_exact_server_patch_tag|exact_server_tag)\([^\n]*\)\s+and\s+[^\n]*\.startswith\("3\."\)/',
                $source,
                "$runner must restrict automatic server selection to 3.x",
            );
            $this->assertDoesNotMatchRegularExpression(
                '/\.startswith\("2\."\)/',
                $source,
                "$runner must not select a PHP 2.x server",
            );
        }
    }

    private function root(): string
    {
        return dirname(__DIR__, 2);
    }
}
