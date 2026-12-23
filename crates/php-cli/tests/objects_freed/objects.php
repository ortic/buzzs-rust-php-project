<?php
// Objects freed with what they hold: order of destructors, handles reused, possible roots, cycles.
class D { public $kids = []; public ?D $next = null; function __construct(public $n) {} function __destruct() { echo "~$this->n "; } }
class P { public $a; public $b; public $c; }
class S extends P { private $p1 = [1]; protected $p2; function set($x) { $this->p1[] = $x; $this->p2 = $x; return $this; } }
eval('class Big { ' . implode(' ', array_map(fn($i) => "public \$p$i;", range(0, 24))) . ' }');
function ids(...$o) { return implode(',', array_map('spl_object_id', $o)); }
function roots() { $s = gc_status(); return $s['collected'] . '/' . $s['runs']; }
gc_collect_cycles(); echo roots(), "\n";
$p = new P; $p->a = new D(1); $p->b = [new D(2), 'k' => [new D(3)]]; $p->c = 'str' . $p->a->n; $p = null; echo "| ", ids(new P, new P, new D('t')), "\n";
$shared = new D('shared'); $arr = [$shared, [1, 2, "x$shared->n"]]; $p = new P; $p->a = $shared; $p->b = $arr; $p->c = $arr[1]; $q = clone $p; unset($p); echo roots(), ' '; unset($q); echo roots(), ' ', count($arr), "\n";
$s = (new S)->set($shared); $s->a = $s; $s->b = fn() => $s; unset($s); echo roots(), ' ', gc_collect_cycles(), ' ', roots(), "\n";
$b = new Big; for ($i = 0; $i < 25; $i++) $b->{"p$i"} = $i % 5 == 0 ? new D("b$i") : ($i % 5 == 1 ? "s$i" . $i : ($i % 5 == 2 ? [$shared, [$i]] : ($i % 5 == 3 ? 1.5 : null))); $b2 = clone $b; unset($b); echo "| "; unset($b2); echo '| ', roots(), ' ', ids(new P), "\n";
$list = null; for ($i = 0; $i < 20000; $i++) { $n = new P; $n->a = $list; $n->b = "n$i"; $n->c = [$i, [$n->b]]; $list = $n; } unset($n); $list = null; echo ids(new P, new P), ' ', roots(), "\n";
for ($i = 0; $i < 12000; $i++) { $x = new P; $y = new P; $x->a = $y; $y->a = $x; $x->b = [$y, $shared]; } unset($x, $y); echo roots(), ' '; gc_collect_cycles(); echo roots(), "\n";
class W { public $o; public $t; function __destruct() { global $saved; $saved = $this->o; echo "W "; } }
$w = new W; $w->o = new D('in'); $w->t = [new D('in2')]; $h = new P; $h->a = $w; $h->b = new D('after'); unset($w); $h = null; echo '| ', $saved->n, ' '; $saved = null; echo "\n";
$wr = new P; $wr->a = new D('weak'); $ref = WeakReference::create($wr); $m = new WeakMap; $m[$wr] = new D('mapped'); unset($wr); var_dump($ref->get(), count($m));
$r = new P; $v = new D('byref'); $r->a = &$v; $r->b = &$r->a; unset($r); echo $v->n, ' '; $v = 1; echo "\n";
$dyn = new stdClass; $dyn->x = new D('dyn'); $dyn->{'5'} = [new D('dyn5')]; $o = new P; $o->a = $dyn; unset($dyn); $o = null; echo "\n";
function g() { $l = new P; $l->a = new D('gen'); yield $l; yield 2; } $o = new P; $o->a = g(); $o->b = $o->a->current(); $o = null; echo "\n";
$e = new P; $e->a = new class { function __destruct() { throw new Exception('from destructor'); } }; $e->b = new D('later'); try { $e = null; } catch (Exception $x) { echo $x->getMessage(), "\n"; } unset($x);
$res = new P; $res->a = fopen('php://memory', 'r'); $res->b = new ArrayObject([new D('ao')]); $res->c = new DateTime('2020-01-01'); $res = null; echo roots(), "\nend ";
