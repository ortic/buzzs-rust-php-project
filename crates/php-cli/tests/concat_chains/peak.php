<?php
// Which blocks are alive together while a chain runs.
function t(int $n)
{
    return str_repeat('t', $n);
}
function same($v)
{
    return $v;
}
function peaks(int $n, string $a, string $b, string $c, string $x)
{
    $p = [];
    $r = null;
    for ($i = 0; $i < 6; $i++) {
        $r = null;
        memory_reset_peak_usage();
        $u = memory_get_usage();
        switch ($i) {
            case 0: $r = $a . $b . $c; break;
            case 1: $r = t($n) . $b . $c; break;
            case 2: $r = same($a) . $b . $c; break;
            case 3: $r = $b . t($n) . $c; break;
            case 4: $r = t($n) . $b . $c . $b . $a . $c . $x . $b; break;
            case 5: $r = $x . t($n) . $x; break;
        }
        $top = memory_get_peak_usage() - $u;
        $left = memory_get_usage() - $u;
        $p[] = [$top, $left];
    }
    return $p;
}
foreach ([30, 90, 480, 1000, 1500, 2600] as $n) {
    peaks($n, str_repeat('a', $n), str_repeat('b', 60), str_repeat('c', 210), '/');
    $p = peaks($n, str_repeat('a', $n), str_repeat('b', 60), str_repeat('c', 210), '/');
    echo $n, ':';
    foreach ($p as [$top, $left]) {
        echo ' ', $top, '/', $left;
    }
    echo "\n";
}
