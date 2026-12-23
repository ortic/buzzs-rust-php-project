<?php
class P { public $a = 1; protected $b = 'x'; private $c = [1]; public $n; public ?int $t; public static $s = 9;
  function un() { unset($this->a); return $this; } function refs(&$r) { $this->n = &$r; return $this; } }
class Q extends P { private $c = 'own'; public $z = 2.5; public $h { get => 5; } public $k = 3 { get => $this->k + 1; } }
class E0 {}
function show($l, $v) { echo $l, ': ', strtr(serialize($v), "\0", '~'), "\n"; }
function casts($v) { return [(int) $v, (float) $v, (string) $v, (array) $v]; }
$undef = 1; unset($undef);
foreach ([0, -7, PHP_INT_MAX, 1.5, -0.0, 1e100, '12abc', '', 'text', true, false, null] as $v) { show('scalar', @casts($v)); }
$x = 5; $r = &$x; show('ref', casts($r));
$s = 'str' . $x; $rs = &$s; $c = (string) $rs; $c .= '!'; show('copy', [$s, $c]);
$arr = [1, 'k' => 2]; $ra = &$arr; $d = (array) $ra; $d[] = 3; show('array copy', [$arr, $d]);
$o = new E0; var_dump((object) $o === $o); $ro = &$o; var_dump((object) $ro === $o);
var_dump((int) $undef, (string) $undef, (array) $undef);
show('float same', [(float) NAN === NAN, (float) 2.0, (string) strrev('abc'), (int) strlen('abc'), (array) array_keys(['q' => 1])]);
show('P', (array) new P); show('Q', (array) new Q); show('P unset', (array) (new P)->un());
$y = 'shared'; $p = (new P)->refs($y); $a = (array) $p; $y = 'changed'; show('live ref', $a); $a['n'] = 'by array'; show('object', $p->n);
function alone() { $z = 'gone'; return (new P)->refs($z); }
$p = alone(); $a = (array) $p; $a['n'] = 'array only'; show('dead ref', [$p->n, $a['n']]);
$p = new P; @$p->dyn = 1; @$p->{'12'} = 'twelve'; @$p->{'-3'} = 'minus'; @$p->{'007'} = 'bond'; @$p->{'-'} = 'dash';
$a = (array) $p; show('dynamic', $a); var_dump(isset($a[12]), isset($a[-3]), isset($a['007'])); $a['dyn'] = 2; show('kept', $p->dyn);
$p = (new P)->un(); $p->a = 'again'; show('set again', (array) $p);
$q = new stdClass; $q->x = 1; $a = (array) $q; $a['x'] = 2; $q->y = 3; show('std', [$q, $a]);
$q->{'5'} = 'five'; $a = (array) $q; show('std numeric', $a); var_dump(isset($a[5]));
unset($q->{'5'}); $a = (array) $q; show('std hole', $a);
$q = new stdClass; show('std empty', [(array) $q, get_object_vars($q)]);
$q->{''} = 'empty name'; show('std empty name', (array) $q);
foreach ([[], [1, 2], ['a' => 1, 'b' => 2], ['a' => 1, 7 => 2], ['7' => 1]] as $a) { $q = (object) $a; $q->new = 1; show('to object', [$a, $q]); }
$a = ['a' => 1, 4 => 2, 'b' => 3]; unset($a[4]); $q = (object) $a; $q->a = 9; show('hole to object', [$a, $q]);
$l = [1, 2, 3]; unset($l[0], $l[1], $l[2]); show('emptied', (object) $l);
show('closure', count((array) function () {})); show('array object', (array) new ArrayObject([3, 4]));
enum Suit: string { case H = 'h'; } show('enum', (array) Suit::H);
$lazy = (new ReflectionClass('P'))->newLazyGhost(function ($g) { echo "init\n"; }); show('lazy', (array) $lazy); 
$dt = (array) new DateTimeZone('UTC'); show('zone', $dt);
class D { public $p; function __construct($p) { $this->p = $p; } function __destruct() { echo "gone {$this->p}\n"; } }
$a = (array) new D('one'); show('after', $a); $a = (array) (object) ['k' => new D('two')]; unset($a); echo "end\n";
set_error_handler(function ($n, $m) { echo "handler: $m\n"; global $undef2; $undef2 = [1]; return true; });
var_dump((array) $undef2, (string) [1], (int) $undef3);
