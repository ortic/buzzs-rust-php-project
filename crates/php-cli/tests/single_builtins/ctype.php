<?php
// ctype_*() of every byte: alone, first, last, in the middle, and next to one
// the locale decides; the empty string, other types, callbacks.
setlocale(LC_ALL, 'C');
$all = ['alnum', 'alpha', 'cntrl', 'digit', 'graph', 'lower', 'print', 'punct', 'space', 'upper', 'xdigit'];
$good = ['a1', 'aZ', "\0\x7f", '01', '!a', 'az', ' a', '!~', " \t", 'AZ', 'fF'];
foreach ($all as $i => $name) {
    $f = "ctype_$name";
    $bits = $bad = '';
    for ($c = 0; $c < 256; $c++) {
        $r = [];
        foreach ([chr($c), chr($c) . $good[$i], $good[$i] . chr($c), str_repeat($good[$i], 9) . chr($c) . $good[$i]] as $s) {
            $r[] = $f($s);
        }
        $bits .= (int) $r[0];
        if (count(array_unique($r)) != 1) {
            $bad .= " $c";
        }
    }
    echo $name, ': ', implode(' ', array_map(fn($b) => dechex(bindec($b)), str_split($bits, 32))), $bad, "\n";
    var_dump($f(''), $f($good[$i]), $f($good[$i] . "\xe9"), $f("\xe9" . $good[$i]), $f("\n\xe9\x01"));
}
$s = 'abc';
$r = &$s;
var_dump(ctype_alpha($r), ctype_alpha(text: 'x'), array_map('ctype_digit', ['1', 'a', '']), array_filter(['1', 'b'], 'ctype_digit'));
set_error_handler(function ($no, $msg) { echo "  [$no] $msg\n"; return true; });
foreach ([5, 48, -1, 300, 1.5, null, true, [], new stdClass] as $v) {
    var_dump(ctype_digit($v), ctype_alnum($v));
}
try { ctype_alpha(); } catch (Error $e) { echo $e::class, ': ', $e->getMessage(), "\n"; }
try { ctype_alpha('a', 'b'); } catch (Error $e) { echo $e::class, ': ', $e->getMessage(), "\n"; }
