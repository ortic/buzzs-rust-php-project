<?php
// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// SPDX-License-Identifier: BSD-3-Clause
// foreach over generators, `yield from` and iterators: into every kind of variable, with
// keys and without, when values are released, and generators that others share or resume.
set_error_handler(function (int $level, string $message): bool {
    echo "<$message> ";
    return true;
});

class D
{
    public function __construct(public string $name) {}
    public function __destruct() { echo "~$this->name "; }
}

function values() { yield 1; yield 'text' . mt_rand(5, 5); yield [1, 2]; yield new D('v'); yield null; yield 2.5; return 'r'; }
function keys() { yield 'a' => 1; yield 5 => 'x'; yield 'l' . mt_rand(1, 1) => [3]; yield [7] => new D('k'); yield 8; return 'kr'; }
function outer() { yield 'first'; $r = yield from values(); yield $r; $r = yield from [10, 'k' => 20]; yield from keys(); $r = yield from new ArrayIterator(['i' => 1, 2]); yield $r; return 'or'; }
function three($n) { if ($n > 0) { yield from three($n - 1); } yield $n => str_repeat('n', $n); if ($n > 1) { yield from three($n - 2); } return $n; }
function objects($n) { for ($i = 0; $i < $n; $i++) { yield new D("o$i"); echo "after $i "; } }
function &refs(array &$list) { foreach ($list as $k => &$v) { yield $k => $v; } }
function show($v) { return $v instanceof D ? "D($v->name)" : json_encode($v); }

foreach (['values', 'keys', 'outer', 'three', 'objects'] as $f) {
    $make = fn () => $f(3);
    echo "\n$f value: ";
    foreach ($make() as $v) { echo show($v), ' '; }
    echo "\n$f key: ";
    foreach ($make() as $k => $v) { echo show($k), '=', show($v), ' '; }
    unset($v, $k);
    echo "\n$f reference: ";
    $x = 'before'; $v = &$x; $y = 'k'; $k = &$y;
    foreach ($make() as $k => $v) { echo show($y), '=', show($x), ' '; }
    unset($v, $k); $x = $y = null;
    echo "\n$f element, property: ";
    $a = []; $o = new stdClass();
    foreach ($make() as $a['k'] => $a['v']) { echo show($a['v']), ' '; }
    foreach ($make() as $o->v) { echo show($o->v), ' '; }
    foreach ($make() as $a[]) { }
    echo count($a), ' '; $a = $o = null;
    echo "\n$f list: ";
    foreach ((function () use ($make) { foreach ($make() as $k => $v) { yield [$k, [$v]]; } })() as [$p, [$q]]) { echo show($p), show($q), ' '; }
    unset($p, $q);
    echo "\n$f kept: ";
    $kept = [];
    foreach ($make() as $v) { $kept[] = $v; $w = $v; $v = 'other'; }
    echo count($kept), ' '; $kept = $w = $v = null;
    echo "\n$f left: ";
    foreach ($make() as $v) { echo show($v), ' '; if (++$n >= 2) { break; } }
    $n = 0; $v = null; echo '| ';
    echo implode(',', array_map('show', iterator_to_array($make(), false))), ' ', iterator_count($make());
}

echo "\n\nshared: ";
$g = values();
$both = [(function () use ($g) { $r = yield from $g; echo "one $r "; })(), (function () use ($g) { $r = yield from $g; echo "two $r "; })()];
foreach ($both[0] as $v) { echo show($v), ' '; $both[1]->next(); if ($both[1]->valid()) { echo '/', show($both[1]->current()), ' '; } }
unset($v, $g, $both);

echo "\nresumed inside: ";
$g = (function () { global $g; yield 1; try { $g->next(); } catch (Error $e) { echo $e->getMessage(), ' '; } yield 2; foreach ($g as $x) { echo 'never '; } yield 3; })();
try { foreach ($g as $v) { echo $v, ' '; } } catch (Throwable $e) { echo get_class($e), ' ', $e->getMessage(), ' '; }

echo "\nthrowing: ";
$t = function ($at) { try { for ($i = 0; $i < 4; $i++) { if ($i == $at) { throw new Exception("at $i"); } yield $i => new D("t$i"); } } finally { echo "finally "; } };
$from = function ($at) use ($t) { try { yield from $t($at); } catch (Exception $e) { echo 'caught ', $e->getMessage(), ' '; yield 'more'; throw $e; } };
foreach ([$t, $from] as $f) { foreach ([0, 2, 9] as $at) { try { foreach ($f($at) as $k => $v) { echo $k, show($v), ' '; } } catch (Exception $e) { echo $e->getMessage(), ' '; } $v = null; } }
try { foreach ($from(9) as $v) { throw new Exception('body'); } } catch (Exception $e) { echo $e->getMessage(), ' '; } $v = null;

echo "\nby reference: ";
$list = ['a' => 1, 'b' => 2];
foreach (refs($list) as $k => &$v) { $v = "$k$v"; } unset($v); echo json_encode($list), ' ';
foreach (refs($list) as $v) { $v = 'no'; } echo json_encode($list), ' ';
try { foreach (values() as &$v) { } } catch (Exception $e) { echo $e->getMessage(); } unset($v);

echo "\nsend and nested loops: ";
$g = (function () { $x = 0; while ($x < 6) { $s = yield $x++; if ($s) { $x += $s; echo "sent $s "; } } })();
foreach ($g as $v) { echo $v, ' '; if ($v == 1) { echo '[', $g->send(2), '] '; } }
$pairs = function () { foreach (three(2) as $a => $b) { foreach (keys() as $c => $d) { foreach (['p', 'q'] as $e) { yield $a . $e => $d; } } } };
$count = 0; foreach ($pairs() as $k => $v) { $count += strlen($k); } unset($v); echo $count, ' ';
try { $g = values(); $g->next(); $g->next(); foreach ($g as $v) { } } catch (Exception $e) { echo $e->getMessage(), ' '; }
foreach ((function () { return; yield; })() as $v) { echo 'never '; }
foreach ((function () { yield from []; yield from (function () { return 1; yield; })(); })() as $v) { echo 'never '; }

echo "\niterators: ";
class It implements Iterator { private $i = 0; function __construct(private $n) {} function current(): mixed { return new D("i$this->i"); } function key(): mixed { return "k$this->i"; } function next(): void { $this->i++; } function rewind(): void { $this->i = 0; } function valid(): bool { return $this->i < $this->n; } }
class Agg implements IteratorAggregate { function getIterator(): Iterator { yield from new It(2); yield 'a' => 1; } }
foreach ([new It(2), new Agg(), new ArrayIterator([1, 'x' => 2]), new LimitIterator(new InfiniteIterator(new ArrayIterator([1, 2])), 0, 3), new IteratorIterator(three(2)), new Agg()] as $it) {
    foreach ($it as $v) { echo show($v), ' '; }
    if (!$it instanceof IteratorIterator || $it instanceof LimitIterator) { foreach ($it as $k => $v) { echo $k, '=', show($v), ' '; } }
    unset($v, $k);
}
$o = new D('props'); foreach ($o as $k => $v) { echo $k, $v, ' '; } unset($o);

echo "\nin a fiber: ";
$make = fn ($name) => (function () use ($name) { yield 1; Fiber::suspend("$name inside"); yield 2; })();
$fibers = array_map(fn ($name) => new Fiber(function () use ($make, $name) { foreach ((function () use ($make, $name) { yield from $make($name); })() as $v) { echo "$name$v "; Fiber::suspend($name); } }), ['A', 'B']);
foreach ($fibers as $f) { echo $f->start(), ' '; }
while (array_filter($fibers, fn ($f) => !$f->isTerminated())) { foreach ($fibers as $f) { if (!$f->isTerminated()) { echo $f->resume(), ' '; } } }
echo "\n";
