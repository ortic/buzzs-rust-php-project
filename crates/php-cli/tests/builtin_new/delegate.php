<?php
// Generators that delegate, several deep, with keys, sends and failures.
function leaf($n) { for ($i = 0; $i < $n; $i++) { $r = yield "k$i" => $i; if ($r) echo "got $r\n"; } return $n * 10; }
function mid($n) { $r = yield from leaf($n); echo "leaf $r\n"; yield 'm' => 'mid'; $q = yield from [7, 8]; var_dump($q); return $r + 1; }
function top($n) { $r = yield from mid($n); echo "mid $r\n"; yield from new ArrayIterator(['x' => 1]); return 'end'; }
$g = top(3);
foreach ($g as $k => $v) echo "$k=>$v\n";
echo $g->getReturn(), "\n";
$g = top(3); echo $g->current(), "\n"; echo $g->send('S'), "\n"; echo $g->key(), "\n"; $g->next(); $g->next(); echo $g->current(), "\n";
function catcher() { try { yield 1; yield 2; } catch (Exception $e) { echo 'caught ', $e->getMessage(), "\n"; yield 'c'; } finally { echo "fin\n"; } }
function wrap() { yield from catcher(); yield 'after'; }
$g = wrap(); $g->current(); echo $g->throw(new Exception('t')), "\n"; $g->next(); echo $g->current(), "\n"; unset($g);
$g = wrap(); $g->current(); unset($g); echo "dropped\n";
// One child shared by two parents.
function share($c, $n) { echo "start $n\n"; $r = yield from $c; echo "$n: "; var_dump($r); }
$c = leaf(4); $a = share($c, 'a'); $b = share($c, 'b');
while ($a->valid() || $b->valid()) { var_dump($a->current(), $b->current()); $a->next(); if ($b->valid()) $b->next(); }
function thrower() { yield 1; throw new Exception('inner'); }
function outer() { try { yield from thrower(); } catch (Exception $e) { echo $e->getTraceAsString(), "\n"; yield 'rest'; } }
foreach (outer() as $k => $v) echo "$k=>$v\n";
function deep($d) { if ($d) { yield $d; yield from deep($d - 1); yield -$d; } }
echo implode(',', iterator_to_array(deep(6), false)), "\n";
function selfy() { global $me; yield 1; yield from $me; }
$me = selfy(); try { foreach ($me as $x) echo $x, "\n"; } catch (Error $e) { echo $e->getMessage(), "\n"; }
