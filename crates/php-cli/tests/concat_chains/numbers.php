<?php
// Numbers in a chain of concatenations: the text two steps make, and what they say.
$said = ''; set_error_handler(function ($n, $m) { $GLOBALS['said'] .= "<$m>"; return true; });
class S { function __toString() { $GLOBALS['said'] .= '(asked)'; return 's'; } }
$v = [0, 7, -7, 12345678, PHP_INT_MAX, PHP_INT_MIN, 1.5, -0.0, 1e100, 0.1 + 0.2, INF, -INF, NAN, null, false, true, '', 'a', 'eight by', str_repeat('long ', 9), new S];
foreach ($v as $a) { foreach ($v as $b) { foreach ($v as $c) {
    $x = $a . $b . $c; $y = $a . $b; $y = $y . $c; $z = $a . '/' . $c; $t = $a . '' . $b . '-' . $c . 1.5 . $a; $u = strtolower('T') . $b . $c;
    if ($x !== $y || $z !== implode('/', [$a, $c]) || $u !== 't' . $x && !is_object($a) && $a === '') echo "differs\n";
    $h = md5(($h ?? '') . $x . $z . $t . $u);
} } echo $h, ' ', strlen($said), md5($said), "\n"; }
set_error_handler(function ($n, $m) { echo "<$m>"; return true; });
$i = 5; $f = 2.5; $n = NAN; $r = &$i; echo $i . ':' . $f . "\n", $f . $i . "\n", $r . '-' . $r . "\n", 'x' . $n . 'y' . "\n", $n . 'x' . $i . "\n", 'k' . $undefined . $i . "\n", 'k' . $i . $undefined . "\n";
ini_set('precision', '3'); echo 'p' . $f . 1.23456, "\n"; ini_set('precision', '17'); echo 0.1 . 'p' . $f, "\n";
$s = 'a'; for ($k = 0; $k < 5; $k++) { $s = $s . $k . '.'; $s = $s . '.' . $k; } echo $s, "\n";
set_error_handler(function ($n, $m) { throw new Exception($m); });
foreach ([fn() => 1 . $n . 'b', fn() => 'a' . 1 . $n, fn() => $f . [] . $i, fn() => 'a' . $i . $no] as $g) { try { echo $g(), 'no'; } catch (Exception $e) { echo $e->getMessage(), "\n"; } }
