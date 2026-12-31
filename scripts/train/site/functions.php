<?php
// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// SPDX-License-Identifier: BSD-3-Clause
// Plain functions, as many programs have beside their classes.

/** Escapes text for HTML. */
function e(string|int|float|null $text): string
{
    return htmlspecialchars((string) $text, ENT_QUOTES | ENT_SUBSTITUTE | ENT_HTML5, 'UTF-8');
}

/** The entry of a nested array a dotted path leads to. */
function path_get(array $data, string $path, mixed $default = null): mixed
{
    if (array_key_exists($path, $data)) {
        return $data[$path];
    }
    foreach (explode('.', $path) as $part) {
        if (!is_array($data) || !isset($data[$part])) {
            return $default instanceof Closure ? $default() : $default;
        }
        $data = $data[$part];
    }
    return $data;
}

function path_set(array &$data, string $path, mixed $value): void
{
    $at = &$data;
    foreach (explode('.', $path) as $part) {
        if (!isset($at[$part]) || !is_array($at[$part])) {
            $at[$part] = [];
        }
        $at = &$at[$part];
    }
    $at = $value;
}

function slug(string $title, string $separator = '-'): string
{
    static $made = [];
    if (isset($made[$title])) {
        return $made[$title];
    }
    $slug = strtolower(trim($title));
    $slug = strtr($slug, ['ä' => 'ae', 'ö' => 'oe', 'ü' => 'ue', 'é' => 'e', '&' => ' and ']);
    $slug = preg_replace('/[^a-z0-9]+/', $separator, $slug);
    return $made[$title] = trim($slug, $separator);
}

function attributes(array $attributes): string
{
    $html = '';
    foreach ($attributes as $name => $value) {
        if ($value === false || $value === null) {
            continue;
        }
        $html .= $value === true ? ' ' . $name : sprintf(' %s="%s"', $name, e(is_array($value) ? implode(' ', $value) : $value));
    }
    return $html;
}

/** Merges defaults into options, given as an array, an object or a query string. */
function options(array|object|string|null $given, array $defaults): array
{
    if (is_object($given)) {
        $given = get_object_vars($given);
    } elseif (is_string($given)) {
        parse_str($given, $parsed);
        $given = $parsed;
    }
    return array_merge($defaults, $given ?? []);
}

function human_size(int|float $bytes): string
{
    $units = ['B', 'KB', 'MB', 'GB'];
    for ($i = 0; $bytes >= 1024 && $i < count($units) - 1; $i++) {
        $bytes /= 1024;
    }
    return number_format($bytes, $i === 0 ? 0 : 1) . ' ' . $units[$i];
}

function compare_by(string ...$keys): callable
{
    return function (array $a, array $b) use ($keys): int {
        foreach ($keys as $key) {
            $direction = 1;
            if ($key[0] === '-') {
                $direction = -1;
                $key = substr($key, 1);
            }
            $order = is_string($a[$key] ?? null) ? strcasecmp($a[$key], (string) $b[$key]) : ($a[$key] ?? 0) <=> ($b[$key] ?? 0);
            if ($order !== 0) {
                return $order * $direction;
            }
        }
        return 0;
    };
}

/** Calls through strings and arrays. */
function calls_page(Train\Request $request): Train\Response
{
    require_once __DIR__ . '/calls.php';
    return new Train\Response(calls_run());
}

/** The program scripts/train/operands.php wrote. */
function operands_page(Train\Request $request): Train\Response
{
    require_once TRAIN_WORK . '/operands.php';
    return new Train\Response(Operands::run());
}
