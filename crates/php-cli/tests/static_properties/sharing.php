<?php
// Whose property a site writes to: that of a parent, of a trait's user, of the
// class called, of the class a closure is bound to; from a generator, a fiber,
// a destructor; and what may be written from there. Each site runs several
// times, with one class and with another.
set_error_handler(function ($no, $m) { echo "<$m> "; return true; });
function look($f, ...$a) { try { $r = $f(...$a); return json_encode($r, JSON_PARTIAL_OUTPUT_ON_ERROR); } catch (Error $e) { return get_class($e) . ': ' . $e->getMessage(); } }
function add(&$r, $n = 1) { $r += $n; } function push(array &$a, $v) { $a[] = $v; } function both(&$a, &$b) { $a++; $b += 10; }

echo "# shared with the parent, or the child's own\n";
class P { public static int $i = 1; public static array $a = []; public static $u = 0; protected static ?string $s = null; static function all() { return [P::$i, P::$a, P::$u, P::$s]; }
    static function write($v) { static::$i++; static::$i += $v; static::$a[] = $v; static::$u .= $v; static::$s ??= "s$v"; static::$s .= '+'; $r = &static::$i; $r++; add(static::$i); add(static::$u); push(static::$a, "p$v"); static::$a['k']['n'][] = $v; unset(static::$a[0]); return static::class; }
    static function own() { self::$i++; self::$a['own'] = self::$i; self::$s = 'own'; return self::$i--; } }
class Shares extends P { }
class Own extends P { public static int $i = 100; public static array $a = ['own']; public static $u = '9'; protected static ?string $s = 'own'; static function all() { return [self::$i, self::$a, self::$u, self::$s, parent::$i, parent::$u]; } static function up() { parent::$i += 5; parent::$a[] = 'up'; ++parent::$u; parent::$s = null; return parent::$i; } }
class Half extends Shares { public static array $a = []; static function all() { return [static::$i, static::$a, static::$u, static::$s]; } }
foreach ([1, 2] as $round) foreach (['P', 'Shares', 'Own', 'Half', 'P'] as $c) echo $c::write($round), ' ', json_encode($c::all()), "\n";
foreach (['P', 'Shares', 'Own'] as $c) echo $c::own(), ' ', json_encode($c::all()), "\n";
echo Own::up(), Own::up(), ' ', json_encode(Own::all()), "\n";

echo "# a trait's users have their own\n";
trait T { public static int $n = 1; private static array $l = []; public static ?T1 $o = null; static function next() { self::$n++; self::$l[] = self::$n; static::$n += 10; return [self::$n, static::$n, self::$l]; } }
class T1 { use T; } class T2 { use T; } class T3 extends T1 { use T; } class T4 extends T1 { }
foreach ([1, 2, 3] as $_) foreach (['T1', 'T2', 'T3', 'T4'] as $c) echo $c, json_encode($c::next()), ' '; echo "\n";
T1::$o = new T1; echo json_encode([T1::$o, T2::$o, T3::$o, T4::$o]), look(function () { T2::$o = new T2; }), "\n";

echo "# closures bound to one class after the other\n";
$f = function ($v) { self::$i += $v; static::$i++; self::$a[] = $v; add(self::$i); return [self::class, static::class, self::$i, static::$i, count(self::$a)]; };
foreach ([1, 2] as $_) foreach ([['P', 'P'], ['Own', 'Own'], ['P', 'Own'], ['P', 'Shares'], ['Half', 'Half']] as [$scope, $called]) echo json_encode(Closure::bind($f, null, $scope === $called ? $scope : $called)($_)), json_encode(Closure::bind($f, new $called, $scope)($_)), "\n";

echo "# one site, several classes\n";
class D1 { public static int $v = 1; } class D2 { public static string $v = 'a'; } class D3 { public static $v = null; } class D4 { public static float $v = 0.5; } class D5 { public static array $v = []; } class D6 { private static int $v = 1; } class D7 { public static int $v; } class D8 { }
foreach ([1, 2] as $_) foreach (['D1', 'D2', 'D3', 'D4', 'D5', 'D6', 'D7', 'D8', 'DNone'] as $c) echo $c, ' ', implode(' ', array_map(fn($g) => look($g, $c), [function ($c) { return $c::$v++; }, function ($c) { return $c::$v += 2; }, function ($c) { $r = &$c::$v; $r = '7'; return $c::$v; }, function ($c) { return $c::$v = 3; }, function ($c) { add($c::$v); return $c::$v; }, function ($c) { return $c::$v[1] = 1; }, function ($c) { return $c::$v .= '1'; }, function ($c) { return [isset($c::$v), empty($c::$v), $c::$v ?? 'none']; }])), "\n";

echo "# what is not visible, or only for reading\n";
class V { private static int $p = 1; protected static array $q = [1]; public private(set) static int $r = 1; public protected(set) static array $s = [1]; private(set) static ?V $o = null; static function in() { self::$p++; self::$q[] = 2; self::$r++; self::$s[] = 2; self::$r += 2; $x = &self::$r; $x++; add(self::$r); self::$o = new self; return [self::$p, self::$q, self::$r, self::$s]; } public $x = 1; }
class VC extends V { static function in() { return [look(fn() => self::$p++), look(fn() => self::$q[] = 3), look(fn() => self::$r++), look(fn() => self::$s[] = 3), look(fn() => self::$r += 1), look(function () { $x = &self::$r; }), look(function () { $x = &self::$s; $x = [9]; return self::$s; })]; } }
$out = [fn() => V::$p++, fn() => V::$q[] = 1, fn() => V::$r, fn() => V::$r++, fn() => ++V::$r, fn() => V::$r += 1, fn() => V::$r = 5, function () { $x = &V::$r; }, function () { add(V::$r); }, fn() => V::$s[] = 1, fn() => V::$s[0], fn() => V::$s['x']['y'] = 1, function () { unset(V::$s[0]); }, fn() => V::$r ??= 1, function () { V::$o->x = 5; return V::$o->x; }, function () { foreach (V::$s as &$v) { } }, function () { V::$r = &$x; }, function () { [V::$r] = [1]; }, fn() => isset(V::$p), fn() => V::$p ?? 'no', fn() => isset(V::$r), function () { unset(V::$r); return 1; }];
foreach ([1, 2] as $_) { echo look('V::in'), "\n"; foreach ($out as $k => $g) if ($k < 21) echo look($g), "\n"; echo implode("\n", VC::in()), "\n"; }

echo "# generators and fibers\n";
class G { public static int $i = 0; public static array $a = []; public static $u = 1; static function gen($t) { for ($k = 0; $k < 3; $k++) { self::$i += yield self::$i++; self::$a["$t$k"] = yield static::$a; $r = &self::$u; $r .= yield $r; unset($r); } } }
$x = G::gen('x'); $y = G::gen('y'); for ($k = 1; $x->valid() || $y->valid(); $k++) { echo json_encode([$x->current(), $y->current()]), ' '; $x->send($k); $y->send($k * 2); G::$i *= 2; } echo json_encode([G::$i, G::$a, G::$u]), "\n";
class F { public static int $i = 0; public static array $a = []; public static string $s = ''; static function run($n) { for ($k = 0; $k < 3; $k++) { self::$i += Fiber::suspend(self::$i); self::$a[$n][] = Fiber::suspend(self::$i++); self::$s .= Fiber::suspend($n) . $n; both(self::$i, self::$a[$n][$k]); } return self::$i; } }
$fs = []; foreach (['a', 'b', 'c'] as $n) { $fs[$n] = new Fiber('F::run'); echo json_encode($fs[$n]->start($n)); } for ($k = 0; $k < 9; $k++) foreach ($fs as $n => $fb) if (!$fb->isTerminated()) echo json_encode($fb->resume($k)), ' '; echo json_encode([F::$i, F::$a, F::$s]), "\n";

echo "# what runs while the value is replaced\n";
class E { public static ?E $o = null; public static int $n = 0; public static $m = null; public static array $l = []; function __construct(public $w) { } function __destruct() { echo "~$this->w", json_encode([E::$o?->w, E::$n, is_object(E::$m) ? E::$m->w : E::$m]), ' '; E::$n++; if ($this->w === 'late') { E::$m = 'from the destructor'; E::$o = null; } if ($this->w === 'list') E::$l = ['new']; } function __toString(): string { E::$n += 100; E::$m = 'from __toString'; return "[$this->w]"; } }
foreach ([1, 2, 3] as $_) { E::$o = new E("o$_"); E::$m = new E("m$_"); } E::$m = new E('late'); E::$m = new E('next'); echo json_encode(E::$m), ' '; E::$m = 1; E::$o = new E('late'); E::$o = new E('next'); echo json_encode(E::$o), ' '; E::$o = null;
foreach ([1, 2] as $_) { E::$m = 'x'; E::$m .= new E("cat$_"); echo json_encode([E::$m, E::$n]), ' '; E::$l = [new E('list')]; E::$l[0] = 5; echo json_encode(E::$l), ' '; E::$l = [new E('list')]; unset(E::$l[0]); echo json_encode(E::$l), ' '; }
set_error_handler(function ($n, $m) { echo "<$m> "; E::$n = 1000; E::$m = 'handled'; E::$l = ['h' => 1]; return true; });
foreach ([1, 2] as $_) { E::$n = 1; E::$n += $undefined; echo E::$n, ' '; E::$m = 'a'; E::$m .= $undefined; echo E::$m, ' '; E::$m = 'a'; E::$m .= [1]; echo E::$m, ' '; E::$l = ['a' => 1]; E::$l['b']++; echo json_encode(E::$l), ' '; E::$l = ['a' => 1]; E::$l['b'] .= 'x'; echo json_encode(E::$l), ' '; E::$n = 1.5; echo E::$n, ' '; E::$n = 5; E::$n -= 1.5; echo E::$n, ' '; $q = E::$l['b'] = $undefined; echo json_encode(E::$l), ' '; E::$n = 5; E::$n = $undefined ?? 1.5; echo E::$n, "\n"; }
restore_error_handler();

echo "# by a function known only when it runs\n";
foreach (['add', 'json_encode', 'sort', 'add', 'intval', 'sort'] as $fn) { P::$i = 5; P::$a = [3, 1, 2]; P::$u = [9, 8]; if ($fn === 'sort') { $fn(P::$a); $fn(P::$u); $fn(Own::$a['k']['n']); } else { $r = $fn(P::$i); $k = 'i'; $fn(P::$$k); } echo $fn, json_encode([P::$i, P::$a, P::$u, Own::$a]), ' '; } echo "\n";

echo "# taken by reference and let go\n";
foreach ([1, 2] as $_) { P::$i = 1; $r = &P::$i; $r = 5; P::$i++; P::$i += 2; echo P::$i, $r, look(function () use (&$r) { $r = 'x'; }), ' '; $copy = [&$r]; unset($r); P::$i = 7; P::$i++; echo json_encode($copy), look(fn() => $copy[0] = []), ' '; unset($copy); echo look(fn() => P::$i = '8'), look(fn() => P::$i .= '1'), look(fn() => P::$i .= 'x'), look(fn() => P::$i = PHP_INT_MAX), look(fn() => P::$i++), look(fn() => ++P::$i), look(fn() => P::$i += 1), look(fn() => P::$i -= -1), look(function () { $q = &P::$i; $q++; }), P::$i, ' '; P::$i = 1; P::$u = 1; $z = &P::$u; P::$u = PHP_INT_MAX; P::$u++; echo json_encode($z), ' '; unset($z); P::$u = &P::$i; echo look(fn() => P::$u = 'no'), look(fn() => P::$u = '44'), P::$i, look(fn() => P::$u .= 5), P::$i, "\n"; $null = null; P::$u = &$null; }

echo "# a reference that two properties give a type\n";
class R1 { public string $s = '9'; public mixed $m = '9'; public int $i = 9; public ?float $f = 9.0; public static string $ss = '9'; public static mixed $sm = '9'; } class R2 { public int|string|null $x; public ?bool $b; public mixed $m; }
$uses = ['$r++' => function (&$r) { $r++; }, '--$r' => function (&$r) { return --$r; }, '$r += 1' => function (&$r) { $r += 1; }, '$r = 5' => function (&$r) { $r = 5; }, '$r = "5"' => function (&$r) { $r = '5'; }, '$r = 1.5' => function (&$r) { $r = 1.5; }, '$r .= 1' => function (&$r) { $r .= 1; }, '$r -= []' => function (&$r) { $r -= []; }];
foreach (['s', 'm', 'i', 'f', 'ss', 'sm'] as $p) foreach (['x', 'b', 'm'] as $q) foreach ([...$uses, 'itself++' => null, 'itself += 1' => null, 'itself = 5' => null] as $k => $u) {
    $a = new R1; $b = new R2; R1::$ss = R1::$sm = '9'; $static = $p[0] === 's' && $p !== 's';
    echo look(function () use ($a, $b, $p, $q, $static, $k, $u) { if ($static) $r = &R1::$$p; else $r = &$a->$p; $b->$q = &$r; if ($u) { $u($r); return $r; } match ([$k, $static]) { ['itself++', true] => R1::$$p++, ['itself++', false] => $a->$p++, ['itself += 1', true] => R1::$$p += 1, ['itself += 1', false] => $a->$p += 1, ['itself = 5', true] => R1::$$p = 5, default => $a->$p = 5 }; return $r; }), " $p $q $k\n"; unset($a, $b); }
$a = new R1; $b = new R2; $b->x = &$a->s; foreach ([1, 2] as $_) echo look(function () use ($a) { $a->s++; }), look(function () use ($a) { return ++$a->s; }), look(function () use ($a) { $a->s += 1; }), look(function () use ($a) { $a->s = 1; }), $a->s, "\n";

echo "# a destructor that replaces the new value\n";
class Re { static $made = 0; function __construct(public $w, public $p) { } function __destruct() { echo '[', json_encode($this->w), ']'; $p = $this->p; try { match ($p) { 'u' => RA::$u = $this->w, 't' => RA::$t = $this->w, 'm' => RA::$m = $this->w }; } catch (Error $e) { echo $e->getMessage(); } } }
class RA { public static $u; public static int|string|Re|null $t = null; public static mixed $m = null; }
function u0() { RA::$u = new Re(9, 'u'); echo 1; RA::$u = new Re(null, 'u'); echo 2; RA::$u = 'last'; echo json_encode(RA::$u), ' '; } function u1() { $r = &RA::$u; RA::$u = new Re(9, 'u'); echo 1; RA::$u = new Re(null, 'u'); echo 2; RA::$u = 'last'; echo json_encode($r), ' '; }
function t0() { RA::$t = new Re(9, 't'); echo 1; RA::$t = new Re(null, 't'); echo 2; RA::$t = 'last'; echo json_encode(RA::$t), ' '; } function t1() { $r = &RA::$t; RA::$t = new Re(9, 't'); echo 1; RA::$t = new Re(null, 't'); echo 2; RA::$t = 'last'; echo json_encode($r), ' '; }
function m1() { $r = &RA::$m; $x = RA::$m = new Re(9, 'm'); unset($x); echo 1; $x = RA::$m = new Re(null, 'm'); echo 2; RA::$m = 'last'; echo json_encode($r), ' '; unset($x); echo json_encode($r), ' '; }
foreach ([1, 2, 3] as $_) foreach (['u1', 'u0', 't1', 't0', 'm1'] as $f) $f(); echo "\n";

echo "# an int where a float is wanted\n";
class F1 { public static float $f = 0.5; public static ?float $n = 0.5; public static float|string $s = 0.5; public static float|bool $b = 0.5; public static int|float $i = 0.5; public static float $r = 0.5; public static string|bool $o = 'o'; }
class F2 { public int|float|null $x; public ?float $y; }
function widened($v, $w) { foreach ([$v, $w] as $x) foreach (['f', 'n', 's', 'b', 'i', 'o'] as $p) { $r = F1::$$p = $x; var_dump($r === F1::$$p, F1::$$p); }
    foreach ([$v, $w] as $x) { $l = [$r = F1::$f = $x, $r, F1::$n = $x, F1::$n, F1::$s = $x, F1::$s, F1::$b = $x, F1::$i = $x, F1::$r = $x + 1, F1::$r, F1::$o = $x]; var_dump($l === [F1::$f, F1::$f, F1::$n, F1::$n, F1::$s, F1::$s, F1::$b, F1::$i, F1::$r, F1::$r, F1::$o]); echo json_encode($l, JSON_PRESERVE_ZERO_FRACTION), "\n"; } }
widened(3, -4); $keep = &F1::$f; $also = &F1::$s; widened(PHP_INT_MAX, 0); var_dump($keep, $also); $h = new F2; $h->x = &F1::$n; $g = new F2; $g->y = &F1::$r;
foreach ([5, 6] as $x) echo look(fn() => F1::$n = $x), look(fn() => F1::$r = $x), look(fn() => F1::$f = '7'), look(fn() => F1::$f = 'x'), look(fn() => F1::$f = $undefined), "\n";
eval('declare(strict_types=1); foreach ([1, 2] as $x) echo look(fn() => F1::$f = $x), look(fn() => F1::$s = $x), look(fn() => F1::$b = $x), look(fn() => F1::$f = "8"), look(fn() => F1::$f = true), "\n";');
