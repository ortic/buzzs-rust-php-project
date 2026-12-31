<?php
class D { function __construct(public $n) {} function __destruct() { echo "~$this->n\n"; } }
function show($l, $a) { echo $l, ' ', json_encode($a), "\n"; }
function f() {
  $a = ['x' => 1, 'y' => 2, 5 => 3]; $b = ['y' => 9, 7 => 4, 'z' => 5]; $l = [1, 2, 3];
  show('two', [...$a, ...$b]); show('list', [...$l, ...$a, ...$l]); show('literal', ['x' => 0, 'q' => 1, ...$b, 'z' => 7, 8]); show('empty', [...[], ...$a, ...[]]);
  $r = 1; $c = ['k' => &$r, 'm' => 2]; $d = [...$c]; $r = 5; show('ref', $d); $e = ['k' => 0, ...$c]; $r = 6; show('ref over', $e); unset($r); $g = [...$c]; $c['k'] = 7; show('ref of one', $g);
  $q = &$a['x']; unset($q); $h = [...$a]; $a['x'] = 100; show('ref let go', $h);
  $o = (array) (object) ['1' => 'a', 'b' => 'c']; show('from object', [...$o, ...$o]);
  $p = json_decode('{"12":1,"a":2}', true); show('numeric', [...$p, '12' => 3]);
  unset($a['y']); show('hole', [...$a, ...$l]); $s = $a; $a = [...$a, 'x' => 1, ...$a]; show('itself', $a); show('kept', $s);
  try { $m = [PHP_INT_MAX => 1, ...$b]; } catch (Error $e) { echo $e->getMessage(), "\n"; }
  try { $m = [PHP_INT_MAX => 1, ...['s' => new D('in')], ...[3 => 3, 'y' => 1]]; } catch (Error $e) { echo $e->getMessage(), "\n"; }
  $m = ['o' => new D('one'), ...['o' => new D('two'), 'p' => new D('three')], ...['p' => 4]]; echo "made\n"; $m = null; echo "gone\n";
  $k = ['o' => new D('kept'), 'n' => [1, 2]]; $m = [...$k, ...$k]; $k = null; echo "still\n"; $m['n'][] = 3; show('n', $m['n']); $m = null;
  $v = $GLOBALS; show('globals', count([...$v]) > 3);
  $x = []; foreach (range(1, 40) as $i) $x["k$i"] = $i; show('many', array_sum([...$x, ...$x, ...['k1' => 0]]));
}
for ($i = 0; $i < 3; $i++) f();
