<?php
// error_reporting() read and set: the level, the directive's text, what is
// reported meanwhile, other types, references, callbacks and `@`.
function now(string $what): void
{
    echo $what, ': ', error_reporting(), ' ', var_export(ini_get('error_reporting'), true), "\n";
}
ob_start(fn($text) => str_replace(__DIR__, '<here>', $text));
ini_set('display_errors', '1');
ini_set('html_errors', '0');
now('start');
foreach ([1, 2] as $_) {
    $old = error_reporting(0);
    now("off, was $old");
    echo $none1;
    echo error_reporting($old), "\n";
    now('on');
    echo error_reporting(error_reporting()), "\n";
}
foreach ([E_ALL, -1, 0, 8, 4437, 32767, 65536, 2147483647, 2147483648, 4294967295, 4294967296 + 5, -2147483649, PHP_INT_MAX, PHP_INT_MIN] as $n) {
    echo $n, ' -> ', error_reporting($n), "\n";
    now("  $n");
}
error_reporting(E_ALL);
$n = 5;
$r = &$n;
echo error_reporting($r), "\n";
now('reference');
foreach ([null, '8', '08', 7.0, true, false] as $v) {
    echo var_export($v, true), ' -> ', error_reporting($v), "\n";
    now('  then');
}
error_reporting(E_ALL);
foreach (['x', '9x', 7.5, [], new stdClass] as $v) {
    try {
        echo get_debug_type($v), ' -> ', error_reporting($v), "\n";
    } catch (Error $e) {
        echo $e::class, ': ', $e->getMessage(), "\n";
    }
    now('  then');
}
try { error_reporting(1, 2); } catch (Error $e) { echo $e::class, ': ', $e->getMessage(), "\n"; }
error_reporting(error_level: E_ALL & ~E_WARNING);
now('named');
echo $none2;
echo implode(' ', array_map('error_reporting', [1, 2, 3])), ' ', call_user_func('error_reporting', E_ALL), "\n";
now('callbacks');
set_error_handler(function ($no, $msg) { echo "  [$no at ", error_reporting(), "] $msg\n"; return true; });
echo $none3;
echo @$none4;
echo @error_reporting(), ' ', @error_reporting(E_ALL), "\n";
now('after @');
echo @(function () { $r = error_reporting(E_NOTICE); echo $none5; return $r; })(), "\n";
now('set within @');
ini_restore('error_reporting');
now('restored');
ini_set('error_reporting', '3');
now('ini_set');
error_reporting(3);
now('the same');
error_reporting(E_ALL);
echo ini_get_all('core')['error_reporting']['local_value'], "\n";
error_reporting();
now('unused result');
