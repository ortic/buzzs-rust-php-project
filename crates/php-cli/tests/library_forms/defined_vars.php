<?php
// get_defined_vars(): each variable that is set, under its name, a copy.
function numeric() { ${'1'} = 'one'; ${'01'} = 'x'; ${''} = 'empty'; ${'-5'} = 'm'; $a = 1; $v = get_defined_vars(); var_dump($v, isset($v['1']), isset($v[1]), array_keys($v)); }
numeric();
function refs(&$byRef, $plain) { $one = 1; $alone = &$one; unset($one); $x = [1, 2]; $y = &$x; $never; unset($plain);
    $v = get_defined_vars(); $v['alone'] = 2; $v['x'][] = 3; $v['byRef'] = 'changed'; var_dump($alone, $x, $byRef, $v); return $v; }
$outer = 'outer'; $v = refs($outer, 5); var_dump($outer);
function none() { return get_defined_vars(); } var_dump(none());
function args($a, $b = 2, ...$c) { $a = strtoupper($a); return get_defined_vars(); }
for ($i = 0; $i < 3; $i++) var_dump(args("a$i", c: $i)); var_dump(args('x', 1, 2, 3));
class T { private $p = 1; function m($q) { static $s = [1]; $s[] = $q; return get_defined_vars(); } static function gen($n) { for ($i = 0; $i < $n; $i++) yield get_defined_vars(); } }
var_dump((new T)->m(3), (new T)->m(4), iterator_to_array(T::gen(2)));
$c = 5; $f = function ($x) use ($c, &$outer) { global $i; $v = get_defined_vars(); $outer = 'after'; return $v; }; var_dump($f(1));
var_dump((fn($x) => get_defined_vars())(8));
function extracted(array $data) { extract($data); unset($data); $o = new stdClass; $o->n = 1; $all = get_defined_vars(); $all['o']->n = 2; $k = 'k'; $$k = $o->n; return [$all, compact('k', 'title')]; }
var_dump(extracted(['title' => 't', 'items' => [1, [2]], 'o' => 0]));
function twice() { $a = 1; $x = get_defined_vars(); $b = 2; $y = get_defined_vars(); return [$x, $y]; } echo json_encode(twice()), "\n";
$here = array_keys(get_defined_vars()); echo implode(' ', array_diff($here, ['argv', 'argc', '_SERVER', '_ENV', '_REQUEST'])), "\n"; var_dump(isset(get_defined_vars()['GLOBALS']), get_defined_vars()['outer']);
