<?php
set_error_handler(function ($no, $msg, $f, $l) { echo "$msg @$l\n"; return true; });
class K { public $p; static $s; const C = 1; function __construct($a = 0) {} function m($x) { return $this; } static function st($x) {} }
function g(...$a) { return new K; }
function f1($n) {
  if (
    $u1
  ) {}
  elseif ($n &&
    $u2) {}
  while (
    $u3
  ) {}
  do { $n = 1; } while (
    $u4 );
  for ($i = 0, 
    $u5;
    $u6;
    $u7) {}
  foreach (
    $u8
    as $v) {}
  switch (
    $u9
  ) {
    case
      $u10: break;
    case 1:
  }
  echo 'a',
    $u11,
    'b' .
    $u12;
  $n = (int)
    $u13;
  $n = !
    $u14;
  $n = -
    $u15;
  $n +=
    $u16;
  $n = isset($n
    [$u17]);
  $n = $u18
    ?? $u19;
  $n = $u20
    ?: $u21;
  $n = "abc $n
    $u22 x
    {$u23}";
  $n = match (
    $u24) {
    $u25,
      $u26 => 1, default => 
      $u27 };
  $n = [];
  $n[
    $u28] =
    $u29;
  $n[0]
   [$u30]
   = $u31;
  $k = new K(
     $u32);
  $k
   ->p =
     $u33;
  $k
   ->m(1)
   ->m(
     $u34
   );
  K::$s =
    $u35;
  K::st(
    $u36,
    $n
      [$u37]
  );
  $z = $k
    ->q;
  $z = $k
    ->m(1)
    ->q2;
  $z = $n[
    'nokey'
  ];
  $z = clone
    $k;
  unset(
    $n
    [$u38]);
  $z = $n['aa']
    [
    'bb'];
  $f = fn($x) =>
    $x . 
    $u39;
  $f(
   1);
  list('a' => $a,
    'b' => $b) = 
     $n;
  [
    $c,
    [$d]] = [1, 
    $u40];
  static $st = 1;
  $z = $u41 instanceof
    K;
  $z = $u42
    <=>
    $u43;
  $z = print
    $u44;
  $n[] = &$k
    ->zz;
  $u45++
  ;
  $k
   ->r
   ++;
  $k->r2
    .= 
     'x';
  $n['z']
   [
   'y'] .=
     $u46;
  $z = $u47 |>
     strlen(...);
  $z = strlen(
    $u48
  );
  $z = in_array($u49,
    [1,
    $u50],
    true);
  return $z
    . $u51
  ;
}
f1(1);
function f2() { $x = yield
   $u1; 
   yield $u2 =>
     $u3;
   yield from [
     $u4];
  return
    $u5;
}
foreach (f2() as $_) {}
function &f3() { return
   $u1; }
f3();
function f4(): int { return
   
   $u1; }
try { f4(); } catch (Error $e) { echo $e->getLine(), "\n"; }
try { throw
   $u9; } catch (Error $e) { echo $e->getLine(), "\n"; }
try { throw new K(
   $u9); } catch (Error $e) { echo $e->getLine(), "\n"; }
try { g(1, 
  2)->x()
   ->y(
   1); } catch (Error $e) { echo $e->getLine(), "\n"; }
try { (new K)
   ->zzz(
     1); } catch (Error $e) { echo $e->getLine(), "\n"; }
return
  $u10;
