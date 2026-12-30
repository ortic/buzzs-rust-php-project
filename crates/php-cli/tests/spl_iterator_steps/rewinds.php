<?php // three wrappers around one another over sources of one or two elements, walked and walked again
class L { function __construct(public $n) { } function __toString(): string { return "L$this->n"; } }
class U implements Iterator { private $i = 0; function __construct(private $a) { } function rewind(): void { echo 'r'; $this->i = 0; } function valid(): bool { echo 'v'; return $this->i < count($this->a); } function current(): mixed { return $this->a[$this->i] ?? null; } function key(): mixed { return "u$this->i"; } function next(): void { echo 'n'; $this->i++; } }
function s($v) { return $v === null ? '-' : (string) $v; }
function storage(...$n) { $s = new SplObjectStorage; foreach ($n as $x) $s[new L($x)] = 1; return $s; }
function append(...$its) { $a = new AppendIterator; foreach ($its as $i) $a->append($i); return $a; }
$sources = ['a1' => fn() => new ArrayIterator([5]), 'a2' => fn() => new ArrayIterator(['x' => 5, 'y' => 6]), 's1' => fn() => storage(1), 'u1' => fn() => new U([8]), 'g2' => fn() => (function () { yield 'g' => 1; yield 'h' => 2; })(), 'none' => fn() => new EmptyIterator];
$wraps = ['no' => fn($i) => new NoRewindIterator($i), 'cache' => fn($i) => new CachingIterator($i, 0), 'full' => fn($i) => new CachingIterator($i, CachingIterator::FULL_CACHE), 'string' => fn($i) => new CachingIterator($i), 'append' => fn($i) => append($i, new ArrayIterator([7])), 'infinite' => fn($i) => new LimitIterator(new InfiniteIterator($i), 0, 4), 'it' => fn($i) => new IteratorIterator($i), 'limit' => fn($i) => new LimitIterator($i, 0, 3), 'filter' => fn($i) => new CallbackFilterIterator($i, fn($v) => (string) $v !== '6')];
foreach ($sources as $sn => $source) foreach ($wraps as $an => $a) foreach ($wraps as $bn => $b) foreach ($wraps as $cn => $c) {
    if (!in_array('no', [$an, $bn, $cn]) || $sn === 'none' && $cn !== 'infinite') continue;
    echo "$cn($bn($an($sn))):";
    try { $i = $c($b($a($source()))); foreach ($i as $k => $v) echo ' ', s($k), '=', s($v); echo ' |'; $n = 5; for ($i->rewind(); $i->valid() && $n--; $i->next()) echo ' ', s($i->key()), '=', s($i->current()); } catch (Exception $e) { echo ' !', $e->getMessage(); }
    echo "\n";
}
