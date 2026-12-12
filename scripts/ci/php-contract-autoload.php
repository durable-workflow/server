<?php

declare(strict_types=1);

// Loads symfony/yaml for the repository contract checks from the release
// tarball that php-contract-tools.sh verified and mounted at /tools/symfony-yaml.
spl_autoload_register(static function (string $class): void {
    $prefix = 'Symfony\\Component\\Yaml\\';
    if (! str_starts_with($class, $prefix)) {
        return;
    }
    $file = '/tools/symfony-yaml/'.str_replace('\\', '/', substr($class, strlen($prefix))).'.php';
    if (is_file($file)) {
        require_once $file;
    }
});
