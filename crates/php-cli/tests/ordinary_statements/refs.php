<?php
class D { public $n; function __construct($n) { $this->n = $n; } function __destruct() { echo "[$this->n gone]"; } }
class S { function __toString() { return ' s '; } } class T { public int $i = 1; function ref(&$r) { $r = 'set'; } function two(&$a, $b, &$c) { $c = $a . $b; $a = 1; } function __call($n, $a) { $a[0] = 'x'; return $n; } }
set_error_handler(function ($n, $m) { echo "<$m>"; return true; });
function f(&$r, $v) { $r = $v; $r = 'lit'; $r = [$v]; $r = $v; }
function g() { $a = 1; $b = &$a; $b = new D(1); echo 'a'; $b = new D(2); echo 'b'; $b = $b; $b = $a; echo 'c'; $b = 5; echo $a; $c = $b = 6; echo $a, $c; $b = $undef; var_dump($a); $b = &$b; $b = strtoupper('x'); echo $a, "\n"; }
g(); $x = 1; f($x, 'v'); echo $x; $o = new T; $o->ref($x); echo $x; $o->ref($new); echo $new; $y = &$x; $o->ref($y); $o->two($x, 2, $z); echo $x, $y, $z; $e = [1]; $o->two($e[0], 3, $e['n']); echo json_encode($e), $o->none($x), $x, "\n";
$i = &$o->i; $i = '7'; var_dump($o->i); try { $i = 'x'; } catch (TypeError $e) { echo $e->getMessage(), "\n"; } $o->ref2 = null;
class Th { function __destruct() { throw new Exception('thrown'); } } $a = new Th; $b = &$a; try { $b = 3; echo 'not reached'; } catch (Exception $e) { echo $e->getMessage(), $a, "\n"; }
$l = [1, 2, 3]; foreach ($l as $k => &$v) { $v = $v * 2; if ($k == 0) $l[] = 9; } unset($v); echo json_encode($l); foreach ($l as &$v) $v = 'c'; $v = 'last'; echo json_encode($l); $m = $l; unset($v); $m[3] = 0; echo json_encode($l), "\n";
echo json_encode(array_map('trim', [' a ', 'b', '', ' ', "\0c\0", 5, 1.5, true, new S, 'k' => 'v ']));
$q = ' r '; echo json_encode(array_map('trim', ['a' => &$q, 3 => "\tt"])), json_encode(array_map('trim', ['xax', 'x'], ['x', 'a'])), $q; try { array_map('trim', [[1]]); } catch (TypeError $e) { echo $e->getMessage(); } echo json_encode(array_map(null, [1, 2])), json_encode(array_map(fn($x) => $x . '!', ['a', 'k' => 'b'])), "\n";
function ex() { $a = new D(5); $r = 1; $s = &$r; $t = new T; $i = &$t->i; $arr = ['a' => 1, 'r' => 2, 'new' => 3, 'i' => '8', 'not valid' => 4, '1a' => 5, 6, '' => 7, 'é' => 8, 'arr' => 9, 'v' => null];
  echo extract($arr), json_encode([$a, $r, $s, $new, $t->i, $é, $arr, $v]); try { extract(['z' => 1, 'i' => 'no', 'y' => 2]); } catch (TypeError $e) { echo $e->getMessage(), isset($z), isset($y); } try { extract(['b' => 2, 'this' => 1, 'c' => 3]); } catch (Error $e) { echo $e->getMessage(), isset($b), isset($c), "\n"; } }
ex(); echo extract(['x' => 'global', 'y2' => [1]]), $x, count($y2), $GLOBALS['y2'][0]; $src = ['w' => 1, 'p' => [2]]; $u = &$src['p']; extract($src); $p[] = 3; echo json_encode($src), "\n";
class K { function f() { try { extract(['this' => 1]); } catch (Error $e) { echo $e->getMessage(); } $f = 'extract'; try { $f(['q' => 1]); } catch (Error $e) { echo $e->getMessage(); } return isset($q); } } var_dump((new K)->f());
foreach ([[3, 1, 2], [1, '1', 1.0], ['1', 1], [1.5, 2, '1.7'], ['a', 'b', 0], ['10', '9', 'x'], [null, false, 0], [[1, 2], [1, 3]], [PHP_INT_MAX, PHP_INT_MIN, 0.0], [NAN, 1], [1, NAN], [5], [-1, -5, 3, -5]] as $l) { var_dump(min($l), max($l)); }
$n = 4; $l = [5, &$n, 6]; var_dump(min($l), max(['k' => 1, 'j' => 2])); try { min([]); } catch (Error $e) { echo $e->getMessage(), "\n"; }
