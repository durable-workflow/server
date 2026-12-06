#!/usr/bin/env php
<?php

declare(strict_types=1);

use DurableWorkflow\Server\Ci\OpenApiDocumentEvolution;
use Symfony\Component\Yaml\Yaml;

require_once __DIR__.'/OpenApiDocumentEvolution.php';

if ($argc !== 4 || $argv[1] !== '--files') {
    throw new InvalidArgumentException('Usage: check-worker-openapi-evolution.php --files PREVIOUS CANDIDATE');
}

require_once '/app/vendor/autoload.php';
$previousSource = file_get_contents($argv[2]);
$candidateSource = file_get_contents($argv[3]);

if ($previousSource === false || $candidateSource === false) {
    throw new UnexpectedValueException('Could not read both worker OpenAPI documents.');
}

$previous = Yaml::parse($previousSource);
$candidate = Yaml::parse($candidateSource);

if (! is_array($previous) || ! is_array($candidate)) {
    throw new UnexpectedValueException('Worker OpenAPI documents must parse as mappings.');
}

$result = OpenApiDocumentEvolution::assertVersionedChange($previous, $candidate);
$change = $result['semantic_shape_changed'] ? 'semantic shape changed' : 'description-only or equivalent shape';

fwrite(STDOUT, sprintf(
    "Worker OpenAPI evolution passed: version %s -> %s; %s.\n",
    $result['previous_version'],
    $result['candidate_version'],
    $change,
));
