<?php
class T { public static int $i=-1; public static ?float $f=-1.5; public static $u=-1; public static array $a=[1]; public static int|string $is='x'; }
foreach (['i','f','u','a','is'] as $p) { try { T::$$p *= []; } catch (Throwable $e) { echo $e->getMessage(), "\n"; } var_dump(T::$$p); }
$r=&T::$i; T::$i=4; try { T::$i -= []; } catch (Throwable $e) { echo $e->getMessage(), "\n"; } var_dump(T::$i); 
class S { public $v = 1; public $n; public static $st = 3; public $arr=['a'=>['b'=>2]]; function me() { return $this; } }
function r(&$x) { $x = 'w'; } function v($x) { var_dump($x); }
$n = null; $s = new S;
v($n?->a['b']); v($n?->a->b); v($n?->a::$st); v($n?->me()['x']); v($s?->arr['a']['b']); v($s?->me()::$st); v($s?->v);
$f='v'; $f($n?->a['b']); $f($s?->arr['a']); $f($n?->a::$st); $f($s?->me()::$st);
foreach ([fn() => r($n?->a['b']), fn() => r($s?->arr['a']), fn() => r($s?->v), fn() => r($n?->a::$st)] as $c) try { $c(); echo "ok\n"; } catch (Error $e) { echo $e->getMessage(), "\n"; }
$g='r'; foreach ([fn() => $g($n?->a['b']), fn() => $g($s?->arr['a']), fn() => $g($s?->v), fn() => $g($s?->me()::$st)] as $c) try { $c(); echo "ok\n"; } catch (Error $e) { echo $e->getMessage(), "\n"; }
var_dump($s->v, $s->arr, S::$st); new ArrayObject($s?->arr['a']); $s->me($n?->q['a'], $n?->z->y['b']);
function &gen() { $x = 5; yield $x; yield 1; echo "x=$x\n"; } $g = gen(); foreach ($g as &$v) { $v = 7; var_dump($g->current()); }
var_dump(defined(1), defined(1.5));
class K { public $o; public $q = null;
 function r() { echo \var_export($this->o?->p['x'], true), "\n"; echo var_export($this->o?->p['x'], true), "\n"; $n=null; echo var_export($n?->p['x'], true), "\n"; echo var_export($n?->p->q, true), "\n"; echo foo($n?->p['x']), "\n"; echo foo($n?->m()['x']['y']), "\n"; $f='foo'; echo $f($n?->p['x']), "\n"; echo (new K)->z($n?->p['x']['z']), "\n"; echo K::s($this->q?->p['x']), "\n"; }
 function z($x) { return gettype($x); } static function s($x) { return gettype($x); }
}
function foo($x) { return gettype($x); }
function later($x) { return gettype($x); }
(new K)->r();
