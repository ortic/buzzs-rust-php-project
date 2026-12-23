<?php
function show($label, $v) { echo $label, ': '; var_dump($v); }
function mk($n, $p) { $r = []; for ($i = 0; $i < $n; $i++) { $r[$p . $i] = $i; } return $r; }
$dyn = 'k' . strtolower('EY');
$a = ['a' => 1, $dyn => [1, 2], 'c' => 'x' . $dyn];
$b = ['b' => 2, 'a' => 3.5, 7 => 'seven', 'c' => null];
show('strings', array_merge($a, $b));
show('mixed first', array_merge($b, $a));
show('list, strings', array_merge([1, 2], $a));
show('strings, list', array_merge($a, [1, 2]));
$h = $a; unset($h['a']); $h['z'] = true;
show('hole', array_merge($h, $a));
$l = [1, 2, 3]; unset($l[1]);
show('list hole', array_merge($l, $l));
show('list hole and strings', array_merge($l, $a));
$e = $a; foreach ($a as $k => $_) unset($e[$k]);
show('emptied', array_merge($e, $e));
show('emptied first', array_merge($e, $b));
show('int keyed, empty', array_merge([5 => 'q', 9 => 'r'], []));
show('three', array_merge($a, $b, [4 => 1]));
$x = 1; $y = 2;
$r = ['p' => &$x, 'q' => &$y, 's' => 3];
unset($y);
$m = array_merge($r, ['t' => &$x]);
$x = 'changed'; $r['q'] = 'other'; $r['s'] = 4;
show('references', $m);
$m['n'] = 1; $m[] = 2; unset($m['p']); $m['p'] = 'again';
show('grown', $m);
foreach ([1, 7, 8, 9, 16, 17, 100] as $n) {
    $u = array_merge(mk($n, 'a'), mk($n, 'b'), []);
    $v = array_merge(mk($n, 'a'), mk($n, 'b'));
    $w = array_merge(mk($n, 'a'), mk($n, 'a'));
    echo $n, ' ', count($v), ' ', count($w), ' ', var_export($u === $v, true), ' ', $v['b' . ($n - 1)], ' ',
        isset($v['a0']), isset($v['zz']) ? 'bad' : '', ' ', md5(serialize($v)), "\n";
    $v['new'] = 1; $v[] = 2; end($v); echo key($v), "\n";
}
class D { public function __construct(public $n) {} public function __destruct() { echo "~{$this->n}\n"; } }
$o = ['one' => new D(1), 'two' => new D(2)];
$m = array_merge($o, ['one' => new D(3)]);
unset($o); echo "unset\n"; unset($m); echo "end\n";

$s = 'pie' . $x;
foreach ([[], [$s], ['a'], [1], [1.5], [null], [true], [false], [''], ['a', 'b'], ['k' => $s], [3 => 'z']] as $p) {
    var_dump(implode(',', $p), implode($p), join('', $p));
}
$ref = 'r'; $p = [&$ref]; var_dump(implode(',', $p));
$p = [1, 2]; unset($p[0]); var_dump(implode(',', $p)); unset($p[1]); var_dump(implode(',', $p));
$p = ['a', 'b']; unset($p[0]); var_dump(implode(',', $p));
class S { public function __toString() { return 'S!'; } }
var_dump(implode(',', [new S]));
var_dump(implode(',', [[1]]));
try { implode(',', [new stdClass]); } catch (Error $e) { echo $e->getMessage(), "\n"; }
try { implode([], []); } catch (Error $e) { echo $e->getMessage(), "\n"; }
try { implode('a', 'b'); } catch (Error $e) { echo $e->getMessage(), "\n"; }
