<?php
set_error_handler(function ($no, $msg, $f, $l) { echo "$msg @$l\n"; return true; });
class K { public $p; function __construct(...$a) {} function m(...$x) { return $this; } static function st(...$x) { return 5; } function __toString() { return 'k'; } }
function g(...$a) { return 3; }
function t() { echo (new Exception)->getLine(), debug_backtrace()[0]['line'], "\n"; }
function f($n) {
 $k = new K; $u = [];
 $r = g(
   1) . $u1;
 $r = g(
   1,
   2
 ) / 0.5 . $u2;
 $r = $u[g(
   1)];
 $r = $u[strlen(
   'abc')
   ];
 $r = $u[$k->m(
   1)->p];
 $r = $u[K::st(
   1)];
 $r = $u[$n(
   1)];
 $r = $u[array_sum(
   [1,
   $u5])];
 $r = $u[call_user_func(
   'g',
   1)];
 $r = $u[call_user_func_array('g', [
   1,
   2])];
 $r = new K(
   1) . $u3;
 $r = [g(
   1), 2,
   strtoupper(
   $n)] + [
   $u9];
 $r = g(
   1) || $u8
   || g(
     3);
 echo g(
   1), $u6 . 'x', "\n";
 t(
 );
 g(t(),
   t(), g(
    t()
   ),
   t());
 $q = new K(
   t(),
   1)
   ->m(
    t());
 $u[g(
   1)]['x'] .= g(
   2);
 $s = strlen(...)(
   'x') . $u7;
 $s = "a" . g(
   1) . "b{$u7}" . match(true) { true => g(
    1) } . $u10;
 return g(
   1) + $u4;
}
f('g');
function r(): int { return g(
  2)
  . 'x'; }
try { r(); } catch (Error $e) { echo $e->getLine(), "\n"; }
function r2(): array { return g(
  2); }
try { r2(); } catch (Error $e) { echo $e->getLine(), "\n"; }
