<?php
// Overridden methods are still called, by whatever steps the iterator.
class R extends RegexIterator {
    function accept(): bool { $r = parent::accept(); echo 'accept:', var_export($r, true), ' '; return $r; }
}
class C extends RegexIterator {
    function current(): mixed { return '<' . parent::current() . '>'; }
    function key(): mixed { return 'k' . parent::key(); }
}
class S { function __construct(public $s) {} function __toString(): string { echo '(', count(debug_backtrace()), ' ', debug_backtrace()[1]['function'], ')'; return $this->s; } }
class Info extends SplFileInfo { function __toString(): string { return 'mine:' . parent::__toString(); } }
$a = ['x' => 'apple', 'y' => 'pear', 'z' => 'plum', 'n' => 12, 'f' => 1.5, 'u' => null];
foreach (['R', 'C', 'RegexIterator'] as $c) {
    echo $c, ': ', json_encode(iterator_to_array(new $c(new ArrayIterator($a), '/^p|1/'))), "\n";
}
foreach ([0, 1, 2, 3, 4] as $mode) {
    $i = new RegexIterator(new ArrayIterator($a), '/p(l)?/', $mode);
    $i->replacement = '[$0]';
    echo $mode, ': ', json_encode(iterator_to_array($i)), "\n";
}
$objs = [new S('one'), new S('two'), new SplFileInfo('/tmp/one'), new Info('/tmp/one'), new SplFileInfo('')];
foreach (new RegexIterator(new ArrayIterator($objs), '/one/') as $k => $v) echo $k, '=', get_class($v), "\n";
foreach (new RegexIterator(new ArrayIterator([[1], 'a1', new S('1')]), '/1/') as $k => $v) echo $k, "\n";
try {
    foreach (new RegexIterator(new ArrayIterator([new stdClass]), '/1/') as $v);
} catch (Error $e) { echo $e->getMessage(), "\n", $e->getTraceAsString(), "\n"; }
$bad = new RegexIterator(new ArrayIterator(["\xff", 'é', '']), '/^.?$/u');
echo json_encode(array_keys(iterator_to_array($bad))), preg_last_error(), "\n";
$rr = new RecursiveIteratorIterator(new RecursiveRegexIterator(new RecursiveArrayIterator(['test1', ['tet3', 'test4'], 'abc']), '/^t/'));
echo json_encode(iterator_to_array($rr, false)), "\n";

// The state readers, before and after the walk, and on the wrong calls.
$i = new IteratorIterator(new ArrayIterator([1, 2]));
var_dump($i->valid(), $i->current(), $i->key());
$i->rewind();
var_dump($i->valid(), $i->current(), $i->key(), get_class($i->getInnerIterator()));
try { $i->current(1); } catch (Error $e) { echo get_class($e), ' ', $e->getMessage(), "\n"; }
class Raw extends IteratorIterator { function __construct() {} }
foreach (['current', 'key', 'valid', 'getInnerIterator'] as $m) {
    try { (new Raw)->$m(); } catch (Error $e) { echo get_class($e), ' ', $e->getMessage(), "\n"; }
}
echo new SplFileInfo('/a/b'), ' ', (new SplFileInfo('/a/b/'))->getPathname(), ' ', new Info('q'), "\n";
echo json_encode(array_map('strval', [new SplFileInfo('x'), new Info('y')])), "\n";

function f($a, &$b, ...$c) { $a = 9; $b = 2; return [\func_get_args(), \func_num_args(), \FUNC_GET_ARGS()]; }
$z = 1;
echo json_encode(f(1, $z)), json_encode(f(1, $z, 3, 4)), json_encode((function () { return func_get_args(); })()), "\n";
try { array_map('func_get_args', [1]); } catch (Error $e) { echo $e->getMessage(), "\n"; }
foreach (['/x/', '/(a)(b)?/', '/(?<n>a)/', '//'] as $p) {
    var_dump(preg_match_all($p, 'abaa', $m)); echo json_encode($m), "\n";
}
foreach (['/p(x)?(l)(z)?/', '/(?<n>p)/', '/^/', '/(?=(p))/', '/(a)\Kp/'] as $p) {
    foreach ([0, PREG_OFFSET_CAPTURE, PREG_UNMATCHED_AS_NULL] as $pf) {
        foreach ([0, RegexIterator::USE_KEY, RegexIterator::INVERT_MATCH] as $f) {
            echo json_encode(iterator_to_array(new RegexIterator(new ArrayIterator($a + ['pl' => [1]]), $p, RegexIterator::GET_MATCH, $f, $pf))), ' ';
        }
    }
    echo "\n";
}
echo json_encode(iterator_to_array(new RegexIterator(new ArrayIterator($objs), '/o(n|w)/', RegexIterator::GET_MATCH))), "\n";
foreach (new RegexIterator(new ArrayIterator(["\xff"]), '/x/u', RegexIterator::GET_MATCH) as $v);
echo preg_last_error(), "\n";
foreach (new RegexIterator(new ArrayIterator(["ab"]), '/a(*MARK:q)b/', RegexIterator::GET_MATCH) as $v) echo json_encode($v), "\n";
