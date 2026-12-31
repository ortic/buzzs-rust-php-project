<?php
// When iterators let go of what they hold: an SplFixedArray's iterator with its array as soon as nothing has it, not once the destructors
// that are due run; a CachingIterator's cache at each rewind, also at one that the iterator in it refuses.
class L { function __construct(public $n) {} function __destruct() { echo "~{$this->n} "; } }
class Refuses extends ArrayIterator { public $on = false; function rewind(): void { if ($this->on) { throw new Exception('refused'); } parent::rewind(); } }
function objects($n = 3) { $a = []; for ($i = 1; $i <= $n; $i++) { $a[] = new L($i); } return $a; }
function fixed() { return SplFixedArray::fromArray(objects()); }
function s($v) { return is_object($v) ? get_class($v) . ($v->n ?? '') : json_encode($v); }
$cases = [
    'array' => function () { $f = fixed(); unset($f); },
    'iterator' => function () { $i = fixed()->getIterator(); unset($i); },
    'foreach array' => function () { foreach (fixed() as $v) { echo $v->n; } unset($v); echo '|'; },
    'foreach iterator' => function () { foreach (fixed()->getIterator() as $v) { echo $v->n; } echo '|'; unset($v); echo '|'; },
    'iterator end' => function () { $i = fixed()->getIterator(); foreach ($i as $v) { echo $v->n; } unset($v); echo '|'; unset($i); },
    'iterator in an iterator' => function () { $i = new IteratorIterator(fixed()->getIterator()); foreach ($i as $v) { echo $v->n; } unset($v); echo '|'; unset($i); },
    'caching' => function () { $i = new CachingIterator(fixed()->getIterator(), 0); foreach ($i as $v) { echo $v->n; } unset($v); echo '|'; unset($i); },
    'caching full' => function () { $i = new CachingIterator(fixed()->getIterator(), 256); foreach ($i as $v) { echo $v->n; } unset($v); echo '|'; unset($i); },
    'caching full rewound' => function () { $i = new CachingIterator(new ArrayIterator(objects()), 256); foreach ($i as $v) { echo $v->n; } unset($v); echo '|'; $i->rewind(); echo '|'; unset($i); },
    'array and iterator' => function () { $a = objects(); $i = SplFixedArray::fromArray($a)->getIterator(); $x = [$i, $a]; unset($i, $a); unset($x); echo '|'; },
    'array and iterator in one' => function () { $a = objects(); $f = new IteratorIterator(SplFixedArray::fromArray($a)->getIterator()); $x = [$f, $a]; unset($a, $f); echo '|'; unset($x); },
    'array and caching' => function () { $a = objects(); $f = new CachingIterator(SplFixedArray::fromArray($a)->getIterator(), 0); $x = [$f, $a]; unset($a, $f); echo '|'; unset($x); },
    'array and fixed' => function () { $a = objects(); $x = [SplFixedArray::fromArray($a), $a]; unset($a); echo '|'; unset($x); },
    'iterator, another' => function () { $f = fixed(); $i = $f->getIterator(); $w = WeakReference::create($f); unset($f); $x = [$i, new L(9)]; unset($i); unset($x); echo '|', s($w->get()); },
    'array iterator, another' => function () { $i = (new ArrayObject(objects()))->getIterator(); $x = [$i, new L(9)]; unset($i); unset($x); echo '|'; },
    'generator, another' => function () { $i = (function () { $k = new L(1); yield 1; })(); $i->current(); $x = [$i, new L(9)]; unset($i); unset($x); echo '|'; },
];
foreach ($cases as $n => $f) { echo "$n: "; $f(); echo "\n"; }
$wrap = ['IteratorIterator' => fn($i) => new IteratorIterator($i), 'LimitIterator' => fn($i) => new LimitIterator($i, 0, 5), 'CachingIterator' => fn($i) => new CachingIterator($i, 0), 'full' => fn($i) => new CachingIterator($i, 256),
    'CallbackFilterIterator' => fn($i) => new CallbackFilterIterator($i, fn($v) => true), 'InfiniteIterator' => fn($i) => new InfiniteIterator($i), 'NoRewindIterator' => fn($i) => new NoRewindIterator($i),
    'full of another' => fn($i) => new CachingIterator(new IteratorIterator($i), 256), 'around a full one' => fn($i) => new IteratorIterator(new CachingIterator($i, 256))];
foreach ($wrap as $w => $make) {
    echo "$w: "; $in = new Refuses(['a' => new L(1), 'b' => new L(2), 'c' => new L(3)]); $i = $make($in); $i->rewind(); $i->next(); $in->on = true;
    try { $i->rewind(); echo 'rewound'; } catch (Exception $e) { echo $e->getMessage(); unset($e); }
    echo ' ', s($i->valid()), ' ', s($i->key()), ' ', s($i->current()); if ($w === 'full') { echo ' ', count($i), s($i->hasNext()); }
    $i->next(); echo ' next ', s($i->valid()), ' ', s($i->key()), ' ', s($i->current()), '|'; unset($in, $i); echo "\n";
}
