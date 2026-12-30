<?php
// The line of a memory_limit error is that of the last op that saved its
// position: a concatenation of strings doesn't, one that converts does.
function chain(string $x, int $n)
{
    echo "in\n";
    $r = $x
        . '/'
        . $x
        . $n
        . $x;
    return memory_get_usage() > 0 ? $r : '';
}
$big = str_repeat('b', 5000000);
ini_set('memory_limit', '16M');
chain($big, 5);
