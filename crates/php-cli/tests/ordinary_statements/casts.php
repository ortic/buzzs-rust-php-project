<?php
class D { public $n; function __construct($n) { $this->n = $n; } function __destruct() { echo "[$this->n gone]"; } }
class S { function __toString() { return "s"; } }
class P { private $a = 1; protected $b = 2; public $c = 3; private $u; public int $t; }
class Q extends P { private $a = 4; private $z = 5; public $e = 6; }
set_error_handler(function ($n, $m) { echo "<$m>"; return true; });
$r = 'ref'; $ra = [1, 2]; $h = fopen('php://memory', 'r');
$v = ['null' => null, 'false' => false, 'true' => true, '0' => 0, '9' => 9, '10' => 10, '-1' => -1, 'min' => PHP_INT_MIN, 'max' => PHP_INT_MAX, '1.5' => 1.5, '-0.0' => -0.0, '1e30' => 1e30, 'nan' => NAN, 'inf' => INF,
  'empty' => '', 's0' => '0', 's12' => '12', 's12x' => '12x', 's 7' => ' 7', 's7 ' => '7 ', 's1e3' => '1e3', 's1.9' => '1.9', 's.5' => '.5', 'sx' => 'x', 'sbig' => '99999999999999999999', 's-big' => '-99999999999999999999', 'long' => str_repeat('ab', 20),
  'arr0' => [], 'arr' => [3, 'k' => 4], 'obj' => new S, 'q' => new Q, 'std' => (object) ['a' => 1, '5' => 2], 'closure' => fn() => 1, 'refs' => &$r, 'refa' => &$ra];
function show($x) { return is_object($x) ? get_class($x) . count((array) $x) : str_replace(["\n", ' '], '', var_export($x, true)); }
foreach ($v as $k => $x) {
    echo $k, ':';
    try { echo ' int ', show((int) $x); } catch (Error $e) { echo $e->getMessage(); }
    try { echo ' float ', show((float) $x); } catch (Error $e) { echo $e->getMessage(); }
    try { echo ' bool ', show((bool) $x); } catch (Error $e) { echo $e->getMessage(); }
    try { echo ' string ', show((string) $x); } catch (Error $e) { echo $e->getMessage(); }
    echo ' array ', str_replace("\0", '~', json_encode(array_keys((array) $x))), count((array) $x);
    echo ' object ', get_class((object) $x), "\n";
}
// Temporaries, which go with the cast.
echo (int) [new D(1)], '|', (int) [], '|', (string) ('a' . $r), '|', (int) ('4' . '2'), "\n";
try { echo (string) [new D(2)], "\n"; } catch (Error $e) { echo get_class($e); }
function tmp() { return [new D(3), 1]; }
echo count((array) tmp()), "\n", (float) tmp(), "|\n";
class T { function __destruct() { throw new Exception('from the destructor'); } }
try { $i = 'before'; $i = (int) [new T]; echo 'not reached'; } catch (Exception $e) { echo $e->getMessage(), ' ', $i, "\n"; }
// Undefined variables, references, constants.
echo show((string) $no), show((int) $no), show((array) $no), show((float) $no), "\n";
$a = 5; $b = &$a; $c = (string) $b; $b .= 'x'; echo $a, $c, "\n";
$x = 7; $w = (array) $x; $w[0]++; echo $x, $w[0], "\n";
$l = (array) $ra; $l[] = 3; echo count($ra), count($l), "\n";
echo (string) true, (string) null, (int) '0x1A', (int) '012', (int) 1e3, (string) 1.0, (string) 0.1, "\n";
// The array of an object, its names and what it shares.
foreach ([new P, new Q] as $o) { foreach ((array) $o as $k => $e) echo str_replace("\0", '~', $k), '=', $e, ' '; echo "\n"; }
$o = (object) ['x' => 1, 'y' => [1]]; $m = (array) $o; $m['x'] = 2; $m['y'][] = 2; $o->z = 3; echo json_encode($o), json_encode($m), "\n";
$s = ['x' => 1, 3 => 2]; $o = (object) $s; $o->x = 9; $o->{'3'}++; echo json_encode($s), json_encode($o), "\n";
$q = new Q; $z = 1; $q->c = &$z; $m = (array) $q; unset($z); $m['c'] = 8; echo $q->c, "\n";
ini_set('precision', 5); echo (string) 1.23456789, "\n";
