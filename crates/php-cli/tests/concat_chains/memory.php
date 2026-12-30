<?php
// The block of a chain's result is the one the steps leave.
function sizes(string $a, ?string $n)
{
    $out = [];
    foreach ([[8, 1], [9, 6], [16, 8], [20, 20], [100, 28], [300, 90], [1500, 30], [1519, 1], [3000, 20]] as [$l, $m]) {
        $x = str_repeat($a, $l);
        $y = str_repeat($a, $m);
        $before = memory_get_usage();
        $r = $x . '-' . $y . '-' . $n . $y;
        $one = memory_get_usage() - $before;
        $r .= $y;
        $two = memory_get_usage() - $before;
        $r = null;
        $r = $x . $y . $n . $n;
        $three = memory_get_usage() - $before;
        $r = null;
        $left = memory_get_usage() - $before;
        $out[] = "$one $two $three $left";
    }
    return $out;
}
sizes('a', null);
echo implode("\n", sizes('a', null)), "\n";
