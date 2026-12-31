<?php
// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// SPDX-License-Identifier: BSD-3-Clause
// What isset(), empty(), === and !== answer, used in each of the three ways an answer is:
// stored, jumped on when false and jumped on when true; and a read of an element or a
// property beside its silent form. Handlers exist once for several of these.
set_error_handler(function (int $level, string $message): bool {
    echo "<$message> ";
    return true;
});

/** Says what it is asked. */
class Asked implements ArrayAccess
{
    public $v = 'v';
    public $null = null;
    public $zero = '0';
    public $list = ['a' => ['b' => 'c', 'n' => null], 's' => 'text'];
    protected $hidden = 'h';
    public function offsetExists(mixed $k): bool { echo 'exists ', json_encode($k), '; '; return $k !== 'no'; }
    public function offsetGet(mixed $k): mixed { echo 'get ', json_encode($k), '; '; return $k === 'zero' ? 0 : ($k === 'list' ? ['x' => 1] : $k); }
    public function offsetSet(mixed $k, mixed $v): void {}
    public function offsetUnset(mixed $k): void {}
    public function __isset(string $n): bool { echo "isset $n; "; return $n !== 'gone'; }
    public function __get(string $n): mixed { echo "get $n; "; return $n === 'zero2' ? 0 : ($n === 'more' ? ['k' => 1] : $n); }
}

/** Every use of the answers about one place, which is written as PHP code. */
function uses(string $place, string $setup): void
{
    $code = "return static function (\$o, \$a, \$s, \$k, \$i) { $setup
        \$r = [isset($place), empty($place), !isset($place), !empty($place)];
        \$r[] = isset($place) ? 'set' : 'not'; \$r[] = empty($place) ? 'empty' : 'full';
        if (isset($place)) { \$r[] = 'yes'; } if (!isset($place)) { \$r[] = 'no'; }
        if (empty($place)) { \$r[] = 'e'; } if (!empty($place)) { \$r[] = 'f'; }
        \$r[] = isset($place) || isset(\$never) ? 1 : 0; \$r[] = isset($place) && empty($place) ? 1 : 0;
        while (isset($place)) { \$r[] = 'loop'; break; } do { \$r[] = 'once'; } while (empty($place) && count(\$r) < 13);
        \$r[] = $place ?? 'default';
        return \$r; };";
    $array = ['a' => ['b' => 'c', 'n' => null, 'z' => 0, 1 => 'one'], 'n' => null, 'z' => '0', 's' => 'text', 1 => [2 => 3], '' => 'e', 'o' => new Asked()];
    try {
        $function = eval($code);
        echo $place, ': ', json_encode($function(new Asked(), $array, 'text', 'a', 1)), "\n";
    } catch (Throwable $e) {
        echo $place, ': ', get_class($e), ': ', $e->getMessage(), "\n";
    }
}

foreach ([
    '$a["a"]', '$a["n"]', '$a["z"]', '$a["none"]', '$a[$k]', '$a[$i]', '$a[$u]', '$u["a"]', '$u[$k]', '$u[$u2]', '$a[1.7]', '$a[true]', '$a[null]',
    '$a["a"]["b"]', '$a["a"]["n"]', '$a["a"]["z"]', '$a["a"]["none"]', '$a["none"]["b"]', '$a[$k]["b"]', '$a[$k][$i]', '$a["a"][$u]', '$a["n"][$u]', '$a["s"]["b"]', '$a["s"][1]', '$a["s"][$i]',
    '$a["a"]["b"][0]', '$a["a"]["b"]["c"]', '$a["none"]["x"]["y"]', '$a["o"]["list"]', '$a["o"]["list"]["x"]', '$a["o"]["no"]["x"]',
    '$s[0]', '$s[-1]', '$s[9]', '$s["0"]', '$s["x"]', '$s["1.0"]', '$s[$i]', '$s[$u]', '$s[0][0]', '$s[0][1]', '$s[1.2]', '$s[null]', '$i[0]', '$i["x"]["y"]',
    '$o["yes"]', '$o["no"]', '$o["zero"]', '$o[$k]', '$o[$u]', '$o["list"]["x"]', '$o["list"]["none"]', '$o[$k . "b"]', '$a[$k . ""]',
    '$o->v', '$o->null', '$o->zero', '$o->hidden', '$o->gone', '$o->zero2', '$o->made', '$o->{$k}', '$o->{"v"}', '$o->{$k . "b"}', '$o->{$u}',
    '$o->list["a"]', '$o->list["a"]["b"]', '$o->list["a"]["n"]', '$o->list["s"][0]', '$o->more["k"]', '$o->more["none"]', '$o->gone["k"]', '$o->v->w', '$o->null->w', '$u->v', '$u->{$k}', '$i->v', '$a["o"]->v', '$a["o"]->gone', '$a["none"]->v',
    '(clone $o)->v', '(clone $o)->null', '(clone $o)["yes"]', '[1, 0][$i]', '["a" => ["b" => 0]]["a"]["b"]',
] as $place) {
    uses($place, '');
}
uses('$r1["a"]', '$r1 = &$a;');
uses('$r1["a"]["b"]', '$r1 = &$a; $r2 = &$a["a"]["b"];');
uses('$r1->v', '$r1 = &$o;');
uses('$r1->v', '$r1 = $o; $r2 = &$r1->v; $r2 = 0;');

// === and !==, of every kind of value and operand.
function same($x) { return $x; }
$object = new Asked();
$values = ['null' => null, 'false' => false, 'true' => true, 'int' => 1, 'float' => 1.0, 'nan' => NAN, 'text' => '1', 'other' => 'other', 'list' => [1, '2'], 'map' => ['x' => 1.0], 'object' => $object, 'twin' => clone $object];
$identical = function ($x, $y) {
    $r = [$x === $y, $x !== $y];
    if ($x === $y) { $r[] = 'a'; }
    if ($x !== $y) { $r[] = 'b'; }
    if (!($x === $y)) { $r[] = 'c'; }
    if (!($x !== $y)) { $r[] = 'd'; }
    $r[] = $x === $y ? 'e' : 'f';
    $r[] = $x !== $y ? 'g' : 'h';
    $r[] = $x === $y || $x === null;
    $r[] = $x !== $y || $x === null;
    $r[] = $x === $y && $y !== null;
    $r[] = $x !== $y && $y !== null;
    $r[] = same($x) !== $y ? 'i' : 'j';
    $r[] = $x !== same($y) ? 'k' : 'l';
    $r[] = same($x) !== same($y) ? 'm' : 'n';
    $r[] = same($x) === same($y) ? 'o' : 'p';
    for ($n = 0; $x !== $y && $n < 2; $n++) { }
    $r[] = $n;
    for ($n = 0; $x === $y && $n < 2; $n++) { }
    $r[] = $n;
    return $r;
};
foreach ($values as $name => $x) {
    foreach ($values as $other => $y) {
        echo "$name $other ", strtr(json_encode($identical($x, $y)), ['true' => 1, 'false' => 0, '"' => '', ',' => ' ']), "\n";
    }
}
$constants = function ($x) {
    $r = [];
    if ($x !== null) { $r[] = 'null'; } if ($x === null) { $r[] = 'is null'; }
    if ($x !== false) { $r[] = 'false'; } if ($x === false) { $r[] = 'is false'; }
    if ($x !== true) { $r[] = 'true'; } if ('1' !== $x) { $r[] = 'text'; } if ('1' === $x) { $r[] = 'is text'; }
    if ($x !== 1) { $r[] = 'int'; } if ($x === 1) { $r[] = 'is int'; } if ($x !== []) { $r[] = 'array'; } if ($x !== 1.0) { $r[] = 'float'; }
    $r[] = $x !== 'other' || $x === 'other'; $r[] = $x !== '' && $x !== 'x';
    return $r;
};
foreach ($values as $name => $x) {
    echo $name, ' ', json_encode($constants($x)), "\n";
}
(function () {
    $r = [$u === $w, $u !== $w, $u === null, $u !== null];
    if ($u !== $w) { $r[] = 1; } if ($u === $w) { $r[] = 2; } if ($u !== null) { $r[] = 3; } if (null === $u) { $r[] = 4; } if ($u !== 'x') { $r[] = 5; }
    echo json_encode($r), "\n";
    $a = &$b; $b = 1; $c = 1;
    if ($a !== $c) { echo 'different '; } if ($a === $c) { echo 'the same '; } echo json_encode([$a !== $c, $c !== $a, $a === $b]), "\n";
})();

// A read and its silent form, in one function, of the same place.
function read($o, $a, $s, $k, $i)
{
    $r = [$a['a']['b'], $a['a']['b'] ?? 1, $a['none'] ?? 2, $a['none'], $a['a']['none'] ?? 3, $a['a']['none'], $a['none']['x'] ?? 4, $a['none']['x']];
    $r[] = [$a[$k][$i] ?? 5, $a[$k][$i], $a[$i][$i] ?? 6, $a[$i][$i], $u[$k] ?? 7, $u[$k], $a[$u] ?? 8, $a[$u], $a['n']['x'] ?? 9, $a['n']['x'], $i['x'] ?? 10, $i['x']];
    $r[] = [$s[0] ?? 11, $s[0], $s[9] ?? 12, $s[9], $a['s'][1] ?? 13, $a['s'][1], $a['s'][9] ?? 14, $a['s'][9]];
    $r[] = [$o['yes'] ?? 15, $o['yes'], $o['no'] ?? 16, $o['no'], $o['list']['x'] ?? 17, $o['list']['x'], $a['o']['list']['y'] ?? 18, $a['o']['list']['y']];
    $r[] = [$o->v ?? 19, $o->v, $o->null ?? 20, $o->null, $o->made ?? 21, $o->made, $o->gone ?? 22, $o->gone, $o->{$k} ?? 23, $o->{$k}, $o->list['a']['b'] ?? 24, $o->list['q'] ?? 25, $o->list['q']];
    $r[] = [$u->v ?? 26, $u->v, $i->v ?? 27, $i->v, $o->null->w ?? 28, $o->null->w, $a['o']->v ?? 29, $a['o']->v, $a['none']->v ?? 30, $a['none']->v, same($o)->v ?? 31, same($o)->v];
    [$x, , $y] = [1, 2, 3]; [$p, $q] = [1]; ['a' => ['b' => $m, 'none' => $n]] = $a; [$t] = null; [$z, [$l]] = [1, null]; [$h] = 5;
    $r[] = [$x, $y, $p, $q, $m, $n, $t, $z, $l, $h];
    $r[] = [same([1, 2])[1], same([1, 2])[5] ?? 32, same([1, 2])[5], same([[1]])[0][0], same([[1]])[0][1] ?? 33, same([[1]])[1][0], same('text')[1], same(null)[1] ?? 34, same(null)[1]];
    return $r;
}
for ($n = 0; $n < 2; $n++) {
    echo json_encode(read(new Asked(), ['a' => ['b' => 'c', 1 => 'one'], 'n' => null, 's' => 'text', 'o' => new Asked()], 'text', 'a', 1)), "\n";
}

// As an argument: by reference where the function takes it so, a read where not.
function &taken(array &$list, $k) { return $list[$k]; }
function by_ref(&$x) { $x = 'set'; }
function by_value($x) { return $x; }
class Calls { public $p = ['k' => 1]; public $q; function ref(&$x) { $x = 'set'; } function value($x) { return $x; } }
(function () {
    $a = ['k' => ['l' => 1]];
    $c = new Calls();
    foreach (['by_ref', 'by_value'] as $f) {
        echo json_encode([$f($a['k']['l']), $f($a['new']['l']), $f($c->p['k']), $f($c->q), $f($c->made), $a, $c]), "\n";
    }
    foreach (['ref', 'value'] as $m) {
        echo json_encode([$c->$m($a['k']['m']), $c->$m($a['other']), $c->$m($c->q), $c->$m($c->list['x']), $c->$m($c->list['none']['y']), $a, $c]), "\n";
    }
    foreach (['by_ref', 'by_value'] as $f) {
        try {
            echo json_encode([$f(by_value($a)['k']['m']), $f((new Calls())->p['k']), $f("text"[1])]), "\n";
        } catch (Error $e) {
            echo $e->getMessage(), "\n";
        }
    }
    foreach (['x', 'k'] as $key) { foreach ([$a] as [$key => $e]) { echo json_encode($e), ' '; } }
    foreach ([$a, []] as ['k' => ['l' => $e]]) { echo json_encode($e), "\n"; }
})();

// The operands are released once: destructors tell when.
class Last { public $p = ['k' => 'v']; public $n = null; function __construct(private $name) {} function __destruct() { echo "~$this->name "; } }
(function () {
    $r = [isset((new Last(1))->p), empty((new Last(2))->n), isset((new Last(3))->p['k']), (new Last(4))->p['k'], (new Last(5))->p['x'] ?? 'x', (new Last(6))->none ?? 'y', [new Last(7)][0]->n];
    if (isset((new Last(8))->p)) { echo 'in '; } if (!isset((new Last(9))->n)) { echo 'in '; }
    if (new Last(10) !== null) { echo 'in '; } if (new Last(11) === new Last(12)) { echo 'never '; } $r[] = [new Last(13)] !== [1];
    $r[] = [[new Last(14)]][0][0] ?? 1; $r[] = isset([[new Last(15)]][0][1]); echo json_encode($r), ' ';
})();
echo "\n";
