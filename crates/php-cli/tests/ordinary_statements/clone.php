<?php
class D { public $n; function __construct($n) { $this->n = $n; } function __destruct() { echo "[$this->n gone]"; } }
class A { public $a = 1; public $b = 'text'; public ?A $c = null; public int $t; private $p = [1]; function p() { $this->p[] = 2; return count($this->p); } function __get($n) { return "get $n"; } }
class C extends A { public $k = 0; function __clone() { $this->k++; if ($this->c) $this->c = clone $this->c; } }
class V { private function __clone() { } } class Th { function __clone() { throw new Exception('no copy'); } }
class R { function __construct(public readonly int $x, public readonly ?array $y = null) { } function __clone() { $this->x = $this->x + 1; } }
readonly class R2 { function __construct(public int $x) { } function with($x) { return clone($this, ['x' => $x]); } }
foreach (['A', 'C'] as $n) {
    $o = new $n; $o->c = new $n; $o->c->a = 2; $q = clone $o; $q->a = 5; $q->c->a = 6; echo $o->a, $o->c->a, $q->a, $q->p(), $o->p(), json_encode($q), "\n";
    unset($o->a, $o->b); $q = clone $o; echo $q->a, ' ', $q->b, ' ', isset($q->a) ? 'set' : 'not set'; $q->a = 1; echo $q->a, $o->a; try { echo $q->t; } catch (Error $e) { echo $e->getMessage(); } unset($q->t); $w = clone $q; try { echo $w->t; } catch (TypeError $e) { echo get_class($e); } echo json_encode($w), "\n";
    $o = new $n; $v = 1; $o->a = &$v; $q = clone $o; $q->a = 2; echo $v; unset($v); $o = new $n; $x = &$o->b; unset($x); $q = clone $o; $q->b = 'n'; echo $o->b, "\n";
}
$o = new R(1, [2]); $q = clone $o; $z = clone $q; echo $o->x, $q->x, $z->x, "\n"; $o = new R2(1); echo $o->with(7)->x, $o->x, "\n";
$o = new stdClass; $o->a = new D(1); $q = clone $o; $q->b = 2; unset($o->a); echo json_encode($o); $q = null; echo "\n"; $o->l = [1]; $q = clone $o; $q->l[] = 2; echo json_encode([$o, $q]), "\n";
foreach ([new V, new Th, 5, null, fn() => 1, (function () { yield 1; })(), new ArrayObject([1, 2]), new DateTime('2026-01-02')] as $x) { try { $y = clone $x; echo get_class($y), $y == $x ? ' equal' : ' other', $y === $x ? ' same' : '', "\n"; } catch (Throwable $e) { echo get_class($e), ': ', $e->getMessage(), "\n"; } }
set_error_handler(function ($n, $m) { echo "<$m> "; }); try { $y = clone $undefined; } catch (Error $e) { echo $e->getMessage(), "\n"; } restore_error_handler();
$a = new A; $r = &$a; $y = clone $r; echo $y == $a, $y !== $a, "\n"; $f = function () { return clone $this; }; echo get_class($f->call(new A)), "\n"; echo (clone new D(4))->n, "\n";
