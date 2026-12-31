<?php
class D { public $n; function __construct($n) { $this->n = $n; } function __destruct() { echo "[$this->n gone]"; } }
class T { function __destruct() { throw new Exception('thrown'); } }
#[AllowDynamicProperties] class A { }
#[AllowDynamicProperties] class M { function __set($n, $v) { echo "set $n "; $this->$n = $v; } function __unset($n) { echo "unset $n "; unset($this->$n); } function __get($n) { echo "get $n "; return null; } }
#[AllowDynamicProperties] class St { public static $s = 1; }
class B extends A { public $d = 1; }
class N { }
final class E { }
set_error_handler(function ($n, $m) { echo "<$m>"; return true; });
function put($o, $v) { $o->p = $v; $o->q = $v; return $o; }
function get($o) { return $o->p; }
function drop($o) { unset($o->p); return $o; }
foreach ([new stdClass, new A, new M, new St, new B, new N, new stdClass] as $o) {
    for ($i = 0; $i < 3; $i++) { put($o, $i); echo get($o), json_encode($o), ' '; }
    put($o, [1]); put($o, 'text'); $e = clone $o; drop($o); echo json_encode($o), json_encode($e), get($o); drop($o); put($o, 5); echo json_encode($o), "\n";
}
// The order of the properties, a position that is another one's by then.
$o = new stdClass; $o->a = 1; $o->b = 2; $o->c = 3; unset($o->a); $o->a = 4; $o->d = 5; unset($o->b, $o->nothing); echo json_encode($o), "\n";
for ($i = 0; $i < 4; $i++) { $k = new stdClass; if ($i & 1) $k->x = 0; $k->p = $i; if ($i & 2) unset($k->x); echo get($k), json_encode($k); } echo "\n";
// Old values, their destructors, what they throw.
$o = new stdClass; $o->p = new D(1); $o->p = new D(2); echo ' stored '; $o->p = null; echo ' null '; $o->p = new D(3); unset($o->p); echo " unset\n";
$o->p = new T; try { $o->p = 1; echo 'not reached'; } catch (Exception $e) { echo $e->getMessage(), json_encode($o); }
$o->p = new T; try { unset($o->p); echo 'not reached'; } catch (Exception $e) { echo $e->getMessage(), json_encode($o), "\n"; }
// References, shared tables, loops, results.
$v = 1; $o = new stdClass; $o->p = &$v; put($o, 2); echo $v; $w = &$o->q; put($o, 3); echo $w; drop($o); $v = 9; echo json_encode($o), "\n";
$t = (array) $o; $o->q = 4; $o->n = 5; echo json_encode($t), json_encode($o); $t = get_object_vars($o); unset($o->n); echo json_encode($t), json_encode($o), "\n";
$o = (object) ['a' => 1, 'b' => 2]; foreach ($o as $k => $x) { echo "$k=$x "; if ($k === 'a') { $o->c = 3; unset($o->b); } } echo "\n";
echo $o->z = 'result', $o->y = $o->x = 7, json_encode($o), "\n";
class R { public int $i = 1; } $r = new R; $o = new stdClass; $o->i = &$r->i; try { $o->i = 'x'; } catch (TypeError $e) { echo $e->getMessage(); } $o->i = '5'; var_dump($r->i);
// Names, undefined values, errors.
$o = new stdClass; $o->p = $undef; $o->{''} = 1; $o->{'5'} = 2; $o->{'a b'} = 3; echo json_encode($o), count((array) $o), "\n";
foreach (["\0x", "\0"] as $n) { try { $o->$n = 1; } catch (Error $e) { echo $e->getMessage(), ' '; } try { unset($o->$n); echo 'unset '; } catch (Error $e) { echo $e->getMessage(), ' '; } } try { $o->{"\0y"} = 1; } catch (Error $e) { echo $e->getMessage(), "\n"; }
try { $s = new St; $s->s = 2; $s->t = 3; unset($s->t); unset($s->s); echo json_encode($s), "\n"; } catch (Error $e) { echo $e->getMessage(), "\n"; }
set_error_handler(function ($n, $m) { throw new Exception($m); });
foreach ([fn($o) => get($o), fn($o) => $o->p = $o->q] as $f) { $o = new stdClass; try { $f($o); } catch (Exception $e) { echo $e->getMessage(), json_encode($o), ' '; } } echo "\n";
restore_error_handler();
readonly class Ro { function f() { $this->x = 1; } } try { (new Ro)->f(); } catch (Error $e) { echo $e->getMessage(), "\n"; }
enum En { case A; } try { $c = En::A; $c->x = 1; } catch (Error $e) { echo $e->getMessage(), "\n"; }
$g = function () { $this->own = 1; $this->own++; $x = $this->own; unset($this->own); return [$x, isset($this->own)]; }; echo json_encode($g->call(new stdClass)), "\n";
$z = (new ReflectionClass('A'))->newLazyGhost(function ($o) { echo 'init '; }); $z->p = 1; unset($z->p); echo json_encode($z), "\n";
$z = (new ReflectionClass('A'))->newLazyProxy(function ($o) { echo 'init '; return new A; }); unset($z->p); $z->p = 2; echo get($z), json_encode($z), "\n";
