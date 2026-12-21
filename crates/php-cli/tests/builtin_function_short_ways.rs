// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! Builtin functions that take a short way for common arguments:
//! `min()`/`max()` of three or more values compared where they are (no
//! copy; references take the general way), and the frameless loose
//! `in_array()` over arrays holding nulls, booleans, arrays and floats,
//! `compact()` of set variables named by strings, and `round()` with an
//! int precision, `class_exists()` of the name it found last, and
//! `get_class()` read in place, and callbacks with by-reference
//! parameters called like plain ones; `implode()`, `addslashes()`,
//! `nl2br()` and `base64_encode()` written at their size; dumps and
//! `array_push()` of several values.
//! Loops repeat the calls so the JIT's rounds run them too.
//! Expected output: PHP 8.5.

use std::io::Write;
use std::process::{Command, Stdio};

/// Runs `source` (read from standard input) with no php.ini, every error
/// shown and none logged.
fn run(source: &str) -> String {
    let mut child = Command::new(env!("CARGO_BIN_EXE_php"))
        .args([
            "-n",
            "-d",
            "memory_limit=1G",
            "-d",
            "log_errors=0",
            "-d",
            "display_errors=1",
            "-d",
            "error_reporting=-1",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start the CLI");
    child
        .stdin
        .take()
        .expect("CLI stdin")
        .write_all(source.as_bytes())
        .expect("write the script");
    let out = child.wait_with_output().expect("run the script");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn min_max_match_php() {
    assert_eq!(
        run(r#####"<?php
$x = 7; $r = &$x; $s = 'abc';
var_dump(max(1, 5, 3), min(1, 5, 3), max(1.5, 2, -1), min('10', 9, '9.5'), max($r, 3, 4), min($r, 8, 9), max('abc', 'abd', 'ab'), max([1, 2], [1, 3], 5), min(null, 0, false), max(true, 2, 1));
var_dump(max([4, 9, 2]), min([4, 9, 2]), max(['a' => 1, 'b' => 3]), max(NAN, 1, 2), max(1, NAN, 2), min(INF, -INF, 0));
function refs(&$a, &$b) { return [max($a, $b, 0), min($a, $b, 100)]; } $p = 3; $q = 50; var_dump(refs($p, $q));
$arr = [3, 1]; var_dump(max(...$arr, ...[7, 2]), min(...[5, 6, 4]));
try { max([]); } catch (ValueError $e) { echo $e->getMessage(), "\n"; }
try { max(5); } catch (TypeError $e) { echo $e->getMessage(), "\n"; }
try { max(); } catch (ArgumentCountError $e) { echo $e->getMessage(), "\n"; }
var_dump(max(new stdClass, 1, 2) instanceof stdClass, max('1e3', '999', 5));
$t = 0; for ($i = 0; $i < 3000; $i++) { $t += max($i % 7, 3, $i % 5) + min($i, 2, 9); } var_dump($t);
"#####),
        r#####"int(5)
int(1)
int(2)
int(9)
int(7)
int(7)
string(3) "abd"
array(2) {
  [0]=>
  int(1)
  [1]=>
  int(3)
}
NULL
bool(true)
int(9)
int(2)
int(3)
float(NAN)
int(2)
float(-INF)
array(2) {
  [0]=>
  int(50)
  [1]=>
  int(3)
}
int(7)
int(4)
max(): Argument #1 ($value) must contain at least one element
max(): Argument #1 ($value) must be of type array, int given
max() expects at least 1 argument, 0 given

Notice: Object of class stdClass could not be converted to int in Standard input code on line 10

Notice: Object of class stdClass could not be converted to int in Standard input code on line 10
bool(false)
string(3) "1e3"
int(17908)
"#####
    );
}

#[test]
fn loose_in_array_matches_php() {
    assert_eq!(
        run(r#####"<?php
$needles = ['', '0', '1', 'a', 'abc', '1.0', ' 1', '1 ', '1e0', 'null', 'false', 0, 1, -1, 2, PHP_INT_MAX, 9007199254740993];
$hays = [[], [null], [false], [true], [[]], [[1]], [0.0], [1.0], [-1.0], [0.5], [9007199254740992.0], [NAN], [INF], [null, false, [], 1.5], ['x', [1], null], [1, 'a', [2], true]];
foreach ($needles as $n) { $row = ''; foreach ($hays as $h) { $row .= in_array($n, $h) ? '1' : '0'; } echo var_export($n, true), ' ', $row, "\n"; }
$t = 0; for ($i = 0; $i < 3000; $i++) { foreach ($needles as $n) { $t += in_array($n, [null, [], false, 1.0]) ? 1 : 0; } } var_dump($t);
"#####),
        r#####"'' 0110000000000110
'0' 0010001000000100
'1' 0001000100000001
'a' 0001000000000001
'abc' 0001000000000001
'1.0' 0001000100000001
' 1' 0001000100000001
'1 ' 0001000100000001
'1e0' 0001000100000001
'null' 0001000000000001
'false' 0001000000000001
0 0110001000000110
1 0001000100000001
-1 0001000010000001
2 0001000000000001
9223372036854775807 0001000000000001
9007199254740993 0001000000100001
int(27000)
"#####
    );
}

#[test]
fn compact_matches_php() {
    assert_eq!(
        run(r#####"<?php
function f($x) {
    $a = 1; $b = "two"; $c = [3]; $r = &$a; $n = null;
    var_dump(compact('a', 'b', 'c', 'n'));
    var_dump(compact('a', 'a', 'r'));
    var_dump(compact('a', 'missing', 'b'));
    var_dump(compact(['a', ['b']], 'x'));
    var_dump(compact('this'));
    $r = 5;
    $arr = compact('a'); $a = 9; var_dump($arr);
    try { compact(); } catch (ArgumentCountError $e) { echo $e->getMessage(), "\n"; }
    ${'1'} = 'one'; var_dump(compact('1'));
}
f(42);
class K { public $p = 1; function m() { $q = 2; var_dump(compact('q', 'this')); } }
(new K)->m();
$g = 'glob'; var_dump(compact('g'));
function g() { $t = 0; for ($i = 0; $i < 3000; $i++) { $p = $i; $q = 'q'; $t += count(compact('p', 'q')); $u = compact('p'); $t += $u['p'] === $i ? 1 : 0; } var_dump($t); }
g();
"#####),
        r#####"array(4) {
  ["a"]=>
  int(1)
  ["b"]=>
  string(3) "two"
  ["c"]=>
  array(1) {
    [0]=>
    int(3)
  }
  ["n"]=>
  NULL
}
array(2) {
  ["a"]=>
  int(1)
  ["r"]=>
  int(1)
}

Warning: compact(): Undefined variable $missing in Standard input code on line 6
array(2) {
  ["a"]=>
  int(1)
  ["b"]=>
  string(3) "two"
}
array(3) {
  ["a"]=>
  int(1)
  ["b"]=>
  string(3) "two"
  ["x"]=>
  int(42)
}
array(0) {
}
array(1) {
  ["a"]=>
  int(5)
}
compact() expects at least 1 argument, 0 given
array(1) {
  ["1"]=>
  string(3) "one"
}
array(2) {
  ["q"]=>
  int(2)
  ["this"]=>
  object(K)#1 (1) {
    ["p"]=>
    int(1)
  }
}
array(1) {
  ["g"]=>
  string(4) "glob"
}
int(9000)
"#####
    );
}

#[test]
fn round_with_places_matches_php() {
    assert_eq!(
        run(r#####"<?php
function f() {
    $vals = [3.14159, -2.5, 2.5, 1.955, 5.045, 5.055, 0.285, -0.0, 1e15+0.5, 1e300, -1e-300, INF, -INF, NAN, 0, 7, -15, 1234567, PHP_INT_MAX, PHP_INT_MIN];
    $places = [0, 1, 2, 3, -1, -2, -3, 15, 16, 400, -400, PHP_INT_MAX, PHP_INT_MIN];
    foreach ($vals as $v) {
        $row = [];
        foreach ($places as $p) { $row[] = round($v, $p); }
        echo json_encode($row, JSON_PRESERVE_ZERO_FRACTION|JSON_PARTIAL_OUTPUT_ON_ERROR), "\n";
        var_dump(round($v, 2));
    }
    var_dump(round("3.14159", 2), round(2.5, "1"), round(true, 1), round(1.5, 1.0));
    try { round(1.5, "x"); } catch (TypeError $e) { echo $e->getMessage(), "\n"; }
    try { round([], 1); } catch (TypeError $e) { echo $e->getMessage(), "\n"; }
    try { round(1.5, null); } catch (TypeError $e) { echo $e->getMessage(), "\n"; }
}
f();
function h() { $t = 0.0; for ($i = 0; $i < 3000; $i++) { $t += round($i / 7, 2) + round($i, -1) + round(-$i * 0.005, 1); } var_dump($t); }
h();
"#####),
        r#####"[3.0,3.1,3.14,3.142,0.0,0.0,0.0,3.14159,3.14159,3.14159,0.0,3.14159,0.0]
float(3.14)
[-3.0,-2.5,-2.5,-2.5,-0.0,-0.0,-0.0,-2.5,-2.5,-2.5,0.0,-2.5,0.0]
float(-2.5)
[3.0,2.5,2.5,2.5,0.0,0.0,0.0,2.5,2.5,2.5,0.0,2.5,0.0]
float(2.5)
[2.0,2.0,1.96,1.955,0.0,0.0,0.0,1.955,1.955,1.955,0.0,1.955,0.0]
float(1.96)
[5.0,5.0,5.05,5.045,10.0,0.0,0.0,5.045000000000001,5.045,5.045,0.0,5.045,0.0]
float(5.05)
[5.0,5.1,5.06,5.055,10.0,0.0,0.0,5.055000000000001,5.055,5.055,0.0,5.055,0.0]
float(5.06)
[0.0,0.3,0.29,0.285,0.0,0.0,0.0,0.285,0.285,0.285,0.0,0.285,0.0]
float(0.29)
[-0.0,-0.0,-0.0,-0.0,-0.0,-0.0,-0.0,-0.0,-0.0,-0.0,-0.0,-0.0,-0.0]
float(-0)
[1000000000000001.0,1000000000000000.5,1000000000000000.5,1000000000000000.5,1000000000000000.0,1000000000000000.0,1000000000000000.0,1000000000000000.5,1000000000000000.5,1000000000000000.5,0.0,1000000000000000.5,0.0]
float(1000000000000000.5)
[1.0e+300,1.0e+300,1.0e+300,1.0e+300,1.0e+300,1.0e+300,1.0e+300,1.0e+300,1.0e+300,1.0e+300,0.0,1.0e+300,0.0]
float(1.0E+300)
[-0.0,-0.0,-0.0,-0.0,-0.0,-0.0,-0.0,-0.0,-0.0,-1.0e-300,0.0,-1.0e-300,0.0]
float(-0)
[0,0,0,0,0,0,0,0,0,0,0,0,0]
float(INF)
[0,0,0,0,0,0,0,0,0,0,0,0,0]
float(-INF)
[0,0,0,0,0,0,0,0,0,0,0,0,0]
float(NAN)
[0.0,0.0,0.0,0.0,0.0,0.0,0.0,0.0,0.0,0.0,0.0,0.0,0.0]
float(0)
[7.0,7.0,7.0,7.0,10.0,0.0,0.0,7.0,7.0,7.0,0.0,7.0,0.0]
float(7)
[-15.0,-15.0,-15.0,-15.0,-20.0,-0.0,-0.0,-15.0,-15.0,-15.0,0.0,-15.0,0.0]
float(-15)
[1234567.0,1234567.0,1234567.0,1234567.0,1234570.0,1234600.0,1235000.0,1234567.0,1234567.0,1234567.0,0.0,1234567.0,0.0]
float(1234567)
[9.223372036854776e+18,9.223372036854776e+18,9.223372036854776e+18,9.223372036854776e+18,9.223372036854776e+18,9.223372036854776e+18,9.223372036854776e+18,9.223372036854776e+18,9.223372036854776e+18,9.223372036854776e+18,0.0,9.223372036854776e+18,0.0]
float(9.223372036854776E+18)
[-9.223372036854776e+18,-9.223372036854776e+18,-9.223372036854776e+18,-9.223372036854776e+18,-9.223372036854776e+18,-9.223372036854776e+18,-9.223372036854776e+18,-9.223372036854776e+18,-9.223372036854776e+18,-9.223372036854776e+18,0.0,-9.223372036854776e+18,0.0]
float(-9.223372036854776E+18)
float(3.14)
float(2.5)
float(1)
float(1.5)
round(): Argument #2 ($precision) must be of type int, string given
round(): Argument #1 ($num) must be of type int|float, array given

Deprecated: round(): Passing null to parameter #2 ($precision) of type int is deprecated in Standard input code on line 14
float(5120142.859999997)
"#####
    );
}

/// The remembered last answer of `class_exists()` follows declarations,
/// aliases and autoloads.
#[test]
fn class_exists_matches_php() {
    assert_eq!(
        run(r#####"<?php
interface I {} trait T {} enum E { case A; } abstract class A {}
class Foo {}
class AVeryLongClassNameThatIsLongerThanThirtyTwoBytes {}
$names = ['Foo', 'foo', '\Foo', '\\\\Foo', 'I', 'T', 'E', 'A', 'Bar', '', 'stdClass', 'STDCLASS', 'AVeryLongClassNameThatIsLongerThanThirtyTwoBytes', 'Closure', 'Traversable'];
for ($r = 0; $r < 3; $r++) {
    foreach ($names as $n) { echo var_export($n, true), ' ', var_export(class_exists($n), true), ' ', var_export(class_exists($n, false), true), "\n"; }
}
function f() {
    $t = 0;
    for ($i = 0; $i < 3000; $i++) {
        $t += class_exists('Foo') ? 1 : 0;
        $t += class_exists('I') ? 1 : 0;
        $t += class_exists('Late', false) ? 100 : 0;
        if ($i == 1500) { eval('class Late {}'); }
        $t += class_exists('Foo', false) ? 1 : 0;
        $t += class_exists('Alias') ? 1000 : 0;
        if ($i == 2000) { class_alias('Foo', 'Alias'); }
    }
    return $t;
}
var_dump(f());
spl_autoload_register(function ($c) { echo "autoload $c\n"; if ($c === 'Auto') { eval('class Auto {}'); } });
for ($i = 0; $i < 3; $i++) { var_dump(class_exists('Auto'), class_exists('Nope'), class_exists('Nope', false)); }
try { class_exists(null); } catch (TypeError $e) { echo $e->getMessage(), "\n"; }
var_dump(class_exists(1));
"#####),
        r#####"'Foo' true true
'foo' true true
'\\Foo' true true
'\\\\Foo' false false
'I' false false
'T' false false
'E' true true
'A' true true
'Bar' false false
'' false false
'stdClass' true true
'STDCLASS' true true
'AVeryLongClassNameThatIsLongerThanThirtyTwoBytes' true true
'Closure' true true
'Traversable' false false
'Foo' true true
'foo' true true
'\\Foo' true true
'\\\\Foo' false false
'I' false false
'T' false false
'E' true true
'A' true true
'Bar' false false
'' false false
'stdClass' true true
'STDCLASS' true true
'AVeryLongClassNameThatIsLongerThanThirtyTwoBytes' true true
'Closure' true true
'Traversable' false false
'Foo' true true
'foo' true true
'\\Foo' true true
'\\\\Foo' false false
'I' false false
'T' false false
'E' true true
'A' true true
'Bar' false false
'' false false
'stdClass' true true
'STDCLASS' true true
'AVeryLongClassNameThatIsLongerThanThirtyTwoBytes' true true
'Closure' true true
'Traversable' false false
int(1154900)
autoload Auto
autoload Nope
bool(true)
bool(false)
bool(false)
autoload Nope
bool(true)
bool(false)
bool(false)
autoload Nope
bool(true)
bool(false)
bool(false)

Deprecated: class_exists(): Passing null to parameter #1 ($class) of type string is deprecated in Standard input code on line 25
autoload 1
bool(false)
"#####
    );
}

/// `get_class()` of a temporary runs its destructor before the next op.
#[test]
fn get_class_matches_php() {
    assert_eq!(
        run(r#####"<?php
namespace N { class Foo {} }
namespace {
class D { function __destruct() { echo "destruct\n"; } }
class Bar extends N\Foo { function m() { return get_class($this); } }
function f() {
    $o = new N\Foo; $r = &$o; $b = new Bar;
    var_dump(get_class($o), get_class($r), get_class($b), $b->m(), get_class(new D), get_class(function () {}), get_class(new ArrayObject([])));
    echo get_class(new D), "\n";
    $a = [new Bar]; var_dump(get_class($a[0]));
    foreach ([1, 'x', null, [], 1.5, true] as $v) {
        try { get_class($v); } catch (TypeError $e) { echo $e->getMessage(), "\n"; }
    }
    try { get_class($undef); } catch (TypeError $e) { echo $e->getMessage(), "\n"; }
    $t = 0; for ($i = 0; $i < 3000; $i++) { $t += strlen(get_class($o)) + strlen(get_class($b)); } var_dump($t);
    $e = enum_exists('E') ? null : 1; var_dump(get_class(new stdClass));
}
f();
}
"#####),
        r#####"destruct
string(5) "N\Foo"
string(5) "N\Foo"
string(3) "Bar"
string(3) "Bar"
string(1) "D"
string(7) "Closure"
string(11) "ArrayObject"
destruct
D
string(3) "Bar"
get_class(): Argument #1 ($object) must be of type object, int given
get_class(): Argument #1 ($object) must be of type object, string given
get_class(): Argument #1 ($object) must be of type object, null given
get_class(): Argument #1 ($object) must be of type object, array given
get_class(): Argument #1 ($object) must be of type object, float given
get_class(): Argument #1 ($object) must be of type object, true given

Warning: Undefined variable $undef in Standard input code on line 14
get_class(): Argument #1 ($object) must be of type object, null given
int(24000)
string(8) "stdClass"
"#####
    );
}

/// Callbacks with by-reference parameters (`array_walk()` closures, named
/// functions, `Closure::fromCallable`) bound to the references passed; a
/// value where a reference is wanted warns as in C.
#[test]
fn by_reference_callbacks_match_php() {
    assert_eq!(
        run(r#####"<?php
class K {
    public $n = 10;
    function run(array $a) { array_walk($a, function (&$v, $k) { $v = $v * $this->n + $k; }); return $a; }
}
function byref_fn(&$v, $k, $p) { $v = "$p$k=$v"; }
function f() {
    $a = [1, 2, 3, 'x' => 4];
    array_walk($a, function (&$v) { $v++; }); var_dump($a);
    array_walk($a, function (&$v, $k, $ud) { $v = [$k, $v, $ud]; }, 'U'); echo json_encode($a), "\n";
    $b = ['a' => 1, 'b' => 2]; array_walk($b, 'byref_fn', '>'); var_dump($b);
    $c = [5, 6]; array_walk($c, Closure::fromCallable('byref_fn'), '#'); var_dump($c);
    var_dump((new K)->run([1, 2, 3]));
    $d = [1, 2]; array_walk($d, static function (int &$v) { $v *= 3; }); var_dump($d);
    $e = [1, 'two']; try { array_walk($e, function (int &$v) { $v *= 3; }); } catch (TypeError $t) { echo $t->getMessage(), "\n"; } var_dump($e);
    $g = [1, 2]; $copy = $g; array_walk($g, function (&$v) { $v = 0; }); var_dump($g, $copy);
    $h = [[1, 2], [3, [4]]]; array_walk_recursive($h, function (&$v, $k) { $v = $v * 100 + $k; }); echo json_encode($h), "\n";
    $i = [1, 2]; array_walk($i, function (&$v, &$k) { $v = $k; }); var_dump($i);
    $j = [3, 1, 2]; usort($j, function (&$x, &$y) { return $x <=> $y; }); var_dump($j);
    var_dump(array_map(function (&$v) { return $v * 2; }, [1, 2]));
    $m = [1, 2, 3]; $r = &$m[1]; array_walk($m, function (&$v) { $v = -$v; }); var_dump($m, $r);
    $keep = []; $n = [1, 2]; array_walk($n, function (&$v) use (&$keep) { $keep[] = &$v; }); $keep[0] = 'changed'; var_dump($n);
    $o = [1, 2, 3]; array_walk($o, function (&$v, $k) use (&$o) { if ($k == 0) { $o[] = 9; } $v += 10; }); var_dump($o);
    $t = 0; $big = range(1, 50);
    for ($it = 0; $it < 200; $it++) { $w = $big; array_walk($w, function (&$v, $k) { $v = $v * 2 + $k; }); $t += $w[49]; }
    var_dump($t);
}
f();
"#####),
        r#####"array(4) {
  [0]=>
  int(2)
  [1]=>
  int(3)
  [2]=>
  int(4)
  ["x"]=>
  int(5)
}
{"0":[0,2,"U"],"1":[1,3,"U"],"2":[2,4,"U"],"x":["x",5,"U"]}
array(2) {
  ["a"]=>
  string(4) ">a=1"
  ["b"]=>
  string(4) ">b=2"
}
array(2) {
  [0]=>
  string(4) "#0=5"
  [1]=>
  string(4) "#1=6"
}
array(3) {
  [0]=>
  int(10)
  [1]=>
  int(21)
  [2]=>
  int(32)
}
array(2) {
  [0]=>
  int(3)
  [1]=>
  int(6)
}
{closure:f():15}(): Argument #1 ($v) must be of type int, string given
array(2) {
  [0]=>
  int(3)
  [1]=>
  string(3) "two"
}
array(2) {
  [0]=>
  int(0)
  [1]=>
  int(0)
}
array(2) {
  [0]=>
  int(1)
  [1]=>
  int(2)
}
[[100,201],[300,[400]]]

Warning: {closure:f():18}(): Argument #2 ($k) must be passed by reference, value given in Standard input code on line 18

Warning: {closure:f():18}(): Argument #2 ($k) must be passed by reference, value given in Standard input code on line 18
array(2) {
  [0]=>
  int(0)
  [1]=>
  int(1)
}

Warning: {closure:f():19}(): Argument #1 ($x) must be passed by reference, value given in Standard input code on line 19

Warning: {closure:f():19}(): Argument #2 ($y) must be passed by reference, value given in Standard input code on line 19

Warning: {closure:f():19}(): Argument #1 ($x) must be passed by reference, value given in Standard input code on line 19

Warning: {closure:f():19}(): Argument #2 ($y) must be passed by reference, value given in Standard input code on line 19

Warning: {closure:f():19}(): Argument #1 ($x) must be passed by reference, value given in Standard input code on line 19

Warning: {closure:f():19}(): Argument #2 ($y) must be passed by reference, value given in Standard input code on line 19
array(3) {
  [0]=>
  int(1)
  [1]=>
  int(2)
  [2]=>
  int(3)
}

Warning: {closure:f():20}(): Argument #1 ($v) must be passed by reference, value given in Standard input code on line 20

Warning: {closure:f():20}(): Argument #1 ($v) must be passed by reference, value given in Standard input code on line 20
array(2) {
  [0]=>
  int(2)
  [1]=>
  int(4)
}
array(3) {
  [0]=>
  int(-1)
  [1]=>
  &int(-2)
  [2]=>
  int(-3)
}
int(-2)
array(2) {
  [0]=>
  &string(7) "changed"
  [1]=>
  &int(2)
}
array(4) {
  [0]=>
  int(11)
  [1]=>
  int(12)
  [2]=>
  int(13)
  [3]=>
  int(19)
}
int(29800)
"#####
    );
}

/// `implode()` of ints written in place, `addslashes()` and `nl2br()`
/// built at their size, `base64_encode()` six bytes at a time.
#[test]
fn string_builders_match_php() {
    assert_eq!(
        run(r#####"<?php
function f() {
    $ints = [0, 1, -1, 9, 10, 99, 100, -100, 12345, PHP_INT_MAX, PHP_INT_MIN, 7];
    foreach ([',', '', ', ', "\0", 'é', "\xff"] as $g) { $r = implode($g, $ints); var_dump(bin2hex($r), strlen($r), mb_check_encoding($r, 'UTF-8')); }
    var_dump(implode([1, 2, 3]), implode(',', [5]), implode(',', ['k' => 3, 4]), implode(',', [1, 'a', 2.5, true, null]), implode('-', [-5, -50]));
    foreach (["O'Re\"il", "no quotes", "a\\b", "x\0y", "", "'''", str_repeat("ab'", 40)] as $s) { var_dump(addslashes($s)); }
    foreach (["a\nb\nc", "a\r\nb", "\n\r", "\r\r\n\n", "none", "", "end\n", str_repeat("l\r\n", 30)] as $s) { echo json_encode(nl2br($s)), ' ', json_encode(nl2br($s, false)), "\n"; }
    for ($n = 0; $n <= 40; $n++) { $s = substr(str_repeat("\x00\xff\x10abc\x80xyz", 8), $n % 7, $n); echo base64_encode($s), ' ', base64_decode(base64_encode($s)) === $s ? 'ok' : 'BAD', "\n"; }
    $t = 0; for ($i = 0; $i < 3000; $i++) { $t += strlen(implode(',', [$i, -$i, $i * 1000])) + strlen(addslashes("it's $i")) + strlen(nl2br("a\n$i")) + strlen(base64_encode("value $i!")); } var_dump($t);
}
f();
"#####),
        r#####"string(144) "302c312c2d312c392c31302c39392c3130302c2d3130302c31323334352c393232333337323033363835343737353830372c2d393232333337323033363835343737353830382c37"
int(72)
bool(true)
string(122) "30312d3139313039393130302d3130303132333435393232333337323033363835343737353830372d3932323333373230333638353437373538303837"
int(61)
bool(true)
string(166) "302c20312c202d312c20392c2031302c2039392c203130302c202d3130302c2031323334352c20393232333337323033363835343737353830372c202d393232333337323033363835343737353830382c2037"
int(83)
bool(true)
string(144) "300031002d31003900313000393900313030002d3130300031323334350039323233333732303336383534373735383037002d393232333337323033363835343737353830380037"
int(72)
bool(true)
string(166) "30c3a931c3a92d31c3a939c3a93130c3a93939c3a9313030c3a92d313030c3a93132333435c3a939323233333732303336383534373735383037c3a92d39323233333732303336383534373735383038c3a937"
int(83)
bool(true)
string(144) "30ff31ff2d31ff39ff3130ff3939ff313030ff2d313030ff3132333435ff39323233333732303336383534373735383037ff2d39323233333732303336383534373735383038ff37"
int(72)
bool(false)
string(3) "123"
string(1) "5"
string(3) "3,4"
string(10) "1,a,2.5,1,"
string(6) "-5--50"
string(9) "O\'Re\"il"
string(9) "no quotes"
string(4) "a\\b"
string(4) "x\0y"
string(0) ""
string(6) "\'\'\'"
string(160) "ab\'ab\'ab\'ab\'ab\'ab\'ab\'ab\'ab\'ab\'ab\'ab\'ab\'ab\'ab\'ab\'ab\'ab\'ab\'ab\'ab\'ab\'ab\'ab\'ab\'ab\'ab\'ab\'ab\'ab\'ab\'ab\'ab\'ab\'ab\'ab\'ab\'ab\'ab\'ab\'"
"a<br \/>\nb<br \/>\nc" "a<br>\nb<br>\nc"
"a<br \/>\r\nb" "a<br>\r\nb"
"<br \/>\n\r" "<br>\n\r"
"<br \/>\r<br \/>\r\n<br \/>\n" "<br>\r<br>\r\n<br>\n"
"none" "none"
"" ""
"end<br \/>\n" "end<br>\n"
"l<br \/>\r\nl<br \/>\r\nl<br \/>\r\nl<br \/>\r\nl<br \/>\r\nl<br \/>\r\nl<br \/>\r\nl<br \/>\r\nl<br \/>\r\nl<br \/>\r\nl<br \/>\r\nl<br \/>\r\nl<br \/>\r\nl<br \/>\r\nl<br \/>\r\nl<br \/>\r\nl<br \/>\r\nl<br \/>\r\nl<br \/>\r\nl<br \/>\r\nl<br \/>\r\nl<br \/>\r\nl<br \/>\r\nl<br \/>\r\nl<br \/>\r\nl<br \/>\r\nl<br \/>\r\nl<br \/>\r\nl<br \/>\r\nl<br \/>\r\n" "l<br>\r\nl<br>\r\nl<br>\r\nl<br>\r\nl<br>\r\nl<br>\r\nl<br>\r\nl<br>\r\nl<br>\r\nl<br>\r\nl<br>\r\nl<br>\r\nl<br>\r\nl<br>\r\nl<br>\r\nl<br>\r\nl<br>\r\nl<br>\r\nl<br>\r\nl<br>\r\nl<br>\r\nl<br>\r\nl<br>\r\nl<br>\r\nl<br>\r\nl<br>\r\nl<br>\r\nl<br>\r\nl<br>\r\nl<br>\r\n"
 ok
/w== ok
EGE= ok
YWJj ok
YmOAeA== ok
Y4B4eXo= ok
gHh5egD/ ok
AP8QYWJjgA== ok
/xBhYmOAeHk= ok
EGFiY4B4eXoA ok
YWJjgHh5egD/EA== ok
YmOAeHl6AP8QYWI= ok
Y4B4eXoA/xBhYmOA ok
gHh5egD/EGFiY4B4eQ== ok
AP8QYWJjgHh5egD/EGE= ok
/xBhYmOAeHl6AP8QYWJj ok
EGFiY4B4eXoA/xBhYmOAeA== ok
YWJjgHh5egD/EGFiY4B4eXo= ok
YmOAeHl6AP8QYWJjgHh5egD/ ok
Y4B4eXoA/xBhYmOAeHl6AP8QYQ== ok
gHh5egD/EGFiY4B4eXoA/xBhYmM= ok
AP8QYWJjgHh5egD/EGFiY4B4eXoA ok
/xBhYmOAeHl6AP8QYWJjgHh5egD/EA== ok
EGFiY4B4eXoA/xBhYmOAeHl6AP8QYWI= ok
YWJjgHh5egD/EGFiY4B4eXoA/xBhYmOA ok
YmOAeHl6AP8QYWJjgHh5egD/EGFiY4B4eQ== ok
Y4B4eXoA/xBhYmOAeHl6AP8QYWJjgHh5egA= ok
gHh5egD/EGFiY4B4eXoA/xBhYmOAeHl6AP8Q ok
AP8QYWJjgHh5egD/EGFiY4B4eXoA/xBhYmOAeA== ok
/xBhYmOAeHl6AP8QYWJjgHh5egD/EGFiY4B4eXo= ok
EGFiY4B4eXoA/xBhYmOAeHl6AP8QYWJjgHh5egD/ ok
YWJjgHh5egD/EGFiY4B4eXoA/xBhYmOAeHl6AP8QYQ== ok
YmOAeHl6AP8QYWJjgHh5egD/EGFiY4B4eXoA/xBhYmM= ok
Y4B4eXoA/xBhYmOAeHl6AP8QYWJjgHh5egD/EGFiY4B4 ok
gHh5egD/EGFiY4B4eXoA/xBhYmOAeHl6AP8QYWJjgHh5eg== ok
AP8QYWJjgHh5egD/EGFiY4B4eXoA/xBhYmOAeHl6AP8QYWI= ok
/xBhYmOAeHl6AP8QYWJjgHh5egD/EGFiY4B4eXoA/xBhYmOA ok
EGFiY4B4eXoA/xBhYmOAeHl6AP8QYWJjgHh5egD/EGFiY4B4eQ== ok
YWJjgHh5egD/EGFiY4B4eXoA/xBhYmOAeHl6AP8QYWJjgHh5egA= ok
YmOAeHl6AP8QYWJjgHh5egD/EGFiY4B4eXoA/xBhYmOAeHl6AP8Q ok
Y4B4eXoA/xBhYmOAeHl6AP8QYWJjgHh5egD/EGFiY4B4eXoA/xBhYg== ok
int(162046)
"#####
    );
}

/// `print_r()`/`var_dump()` write numbers without a string per number;
/// `array_push()` of several plain values moves them in.
#[test]
fn dumps_and_array_push_match_php() {
    assert_eq!(
        run(r#####"<?php
class P { public $a = 1; protected $b = [2, 'x' => null]; private $c = 3.5; public $d = PHP_INT_MIN; }
function f() {
    $h = ["k1" => 1, "k2" => "two", "k3" => [1, 2, [-7 => true, 0 => false]], 7 => 7, -3 => null, PHP_INT_MAX => 1.0, '' => ''];
    echo print_r($h, true), print_r(new P, true), print_r(42, true), "|", print_r("s", true), "|", print_r(-0.0, true), "|", print_r(false, true), "|\n";
    print_r($h); echo "\n"; var_dump($h, new P, PHP_INT_MIN, "", 1.5, [], [[]]);
    $big = range(-5, 300); $s = print_r($big, true); var_dump(strlen($s), md5($s));
    ob_start(); var_dump($big); $v = ob_get_clean(); var_dump(strlen($v), md5($v));
    $c = []; var_dump(array_push($c, 1, 2, 3), $c);
    $c = [5 => 'a']; var_dump(array_push($c, 'b', ['n'], null), $c);
    $c = [PHP_INT_MAX - 2 => 0]; var_dump(array_push($c, 1)); try { array_push($c, 2, 3); } catch (Error $e) { echo get_class($e), ': ', $e->getMessage(), "\n"; } var_dump(count($c));
    $c = [1]; var_dump(array_push($c, $c, $c), $c);
    $c = [1]; $r = 5; var_dump(array_push($c, $r, $r)); $r = 6; var_dump($c);
    $c = [1]; $alias = &$c; array_push($c, 2, 3); var_dump($alias);
    $c = [1]; $copy = $c; array_push($copy, 2, 3); var_dump($c, $copy);
    $c = 'str'; try { array_push($c, 1, 2); } catch (TypeError $e) { echo $e->getMessage(), "\n"; }
    $t = 0; for ($i = 0; $i < 3000; $i++) { $c = [$i]; $t += array_push($c, $i, 'x', [$i]) + strlen(print_r($c, true)); } var_dump($t);
}
f();
"#####),
        r#####"Array
(
    [k1] => 1
    [k2] => two
    [k3] => Array
        (
            [0] => 1
            [1] => 2
            [2] => Array
                (
                    [-7] => 1
                    [0] => 
                )

        )

    [7] => 7
    [-3] => 
    [9223372036854775807] => 1
    [] => 
)
P Object
(
    [a] => 1
    [b:protected] => Array
        (
            [0] => 2
            [x] => 
        )

    [c:P:private] => 3.5
    [d] => -9223372036854775808
)
42|s|-0||
Array
(
    [k1] => 1
    [k2] => two
    [k3] => Array
        (
            [0] => 1
            [1] => 2
            [2] => Array
                (
                    [-7] => 1
                    [0] => 
                )

        )

    [7] => 7
    [-3] => 
    [9223372036854775807] => 1
    [] => 
)

array(7) {
  ["k1"]=>
  int(1)
  ["k2"]=>
  string(3) "two"
  ["k3"]=>
  array(3) {
    [0]=>
    int(1)
    [1]=>
    int(2)
    [2]=>
    array(2) {
      [-7]=>
      bool(true)
      [0]=>
      bool(false)
    }
  }
  [7]=>
  int(7)
  [-3]=>
  NULL
  [9223372036854775807]=>
  float(1)
  [""]=>
  string(0) ""
}
object(P)#1 (4) {
  ["a"]=>
  int(1)
  ["b":protected]=>
  array(2) {
    [0]=>
    int(2)
    ["x"]=>
    NULL
  }
  ["c":"P":private]=>
  float(3.5)
  ["d"]=>
  int(-9223372036854775808)
}
int(-9223372036854775808)
string(0) ""
float(1.5)
array(0) {
}
array(1) {
  [0]=>
  array(0) {
  }
}
int(4987)
string(32) "8b4ca2614d0438713afff19194ce5515"
int(6216)
string(32) "c39d05aa71ad97f734a4767d848f3f38"
int(3)
array(3) {
  [0]=>
  int(1)
  [1]=>
  int(2)
  [2]=>
  int(3)
}
int(4)
array(4) {
  [5]=>
  string(1) "a"
  [6]=>
  string(1) "b"
  [7]=>
  array(1) {
    [0]=>
    string(1) "n"
  }
  [8]=>
  NULL
}
int(2)
Error: Cannot add element to the array as the next element is already occupied
int(3)
int(3)
array(3) {
  [0]=>
  int(1)
  [1]=>
  array(1) {
    [0]=>
    int(1)
  }
  [2]=>
  array(1) {
    [0]=>
    int(1)
  }
}
int(3)
array(3) {
  [0]=>
  int(1)
  [1]=>
  int(5)
  [2]=>
  int(5)
}
array(3) {
  [0]=>
  int(1)
  [1]=>
  int(2)
  [2]=>
  int(3)
}
array(1) {
  [0]=>
  int(1)
}
array(3) {
  [0]=>
  int(1)
  [1]=>
  int(2)
  [2]=>
  int(3)
}
array_push(): Argument #1 ($array) must be of type array, string given
int(359670)
"#####
    );
}

/// `<=>` of two ints or two floats without the generic comparison (NaN,
/// signed zeros, infinities), the other operand pairs as before.
#[test]
fn spaceship_matches_php() {
    assert_eq!(
        run(r#####"<?php
function f() {
    $vals = [0, 1, -1, PHP_INT_MAX, PHP_INT_MIN, 0.0, -0.0, 1.5, -1.5, NAN, INF, -INF, 1e308, "1", "abc", "", null, true, false, [], [1], 2.0];
    foreach ($vals as $x) { $row = ''; foreach ($vals as $y) { $row .= ($x <=> $y) + 1; } echo $row, "\n"; }
    $a = 5; var_dump($a <=> 3, 3 <=> $a, $a <=> $a, $a + 1 <=> $a * 2, NAN <=> NAN, $a <=> 5.0, 0.1 + 0.2 <=> 0.3);
    $u = [3, 1.5, -2, 10, 7, 1.5, PHP_INT_MIN, 0]; usort($u, fn($p, $q) => $p <=> $q); echo json_encode($u), "\n";
    usort($u, function ($p, $q) { return $q <=> $p; }); echo json_encode($u), "\n";
    try { var_dump($undef <=> 1); } catch (Error $e) { echo $e->getMessage(), "\n"; }
    $t = 0; for ($i = 0; $i < 5000; $i++) { $t += ($i <=> 2500) + ($i * 0.5 <=> 1000.25) * 3; } var_dump($t);
}
f();
"#####),
        r#####"1020211022020002101000
2120222022020102212000
0010200022020002212000
2221222222020202212002
0000100002020002212000
1020211022020002101000
1020211022020002101000
2220222122020202212000
0000200012020002212000
2222222222222222212002
2222222222122202212002
0000000002010002212000
2222222222021202212002
2120222022020102212000
2222222222222212212002
0000000002000001101000
1000011000000001101100
2111122111111112212211
1000011000000001101100
2222222222222222101102
2222222222222222212212
2220222222020202212001
int(1)
int(-1)
int(0)
int(-1)
int(1)
int(0)
int(1)
[-9223372036854775808,-2,0,1.5,1.5,3,7,10]
[10,7,3,1.5,1.5,0,-2,-9223372036854775808]

Warning: Undefined variable $undef in Standard input code on line 8
int(-1)
int(2993)
"#####
    );
}

/// `min()`/`max()` over int, float, string, NAN and mixed sets, the variadic form keeping the first of equal values.
#[test]
fn min_max_ties_match_php() {
    assert_eq!(
        run(r#####"<?php
function f() {
    $sets = [[1, 5, 3], [5, 5], [-1, -1, -2], [PHP_INT_MIN, PHP_INT_MAX, 0], [3, 3.0], [3.0, 3], [2, "10"], ["10", 2], [1, 2.5, 2], [1, NAN], [NAN, 1], [1, null], [0, false], [1, true], [[1], 2], [7, 7, 7, 7, 7, 8, 1, 9, -9]];
    foreach ($sets as $s) { var_dump(max(...$s), min(...$s)); }
    $a = 4; $b = 9; $r = &$a; var_dump(max($a, $b), min($r, $b), max($a, 1), min(2, 3));
    try { max(1); } catch (TypeError $e) { echo $e->getMessage(), "\n"; }
    var_dump(max([3, 8, 1]), min([3, 8, 1]));
    $t = 0; for ($i = 0; $i < 4000; $i++) { $t += max($i, 2000, $i % 7) - min($i, 1000) + max(-$i, -5); } var_dump($t);
}
f();
"#####),
        r#####"int(5)
int(1)
int(5)
int(5)
int(-1)
int(-2)
int(9223372036854775807)
int(-9223372036854775808)
int(3)
int(3)
float(3)
float(3)
string(2) "10"
int(2)
string(2) "10"
int(2)
float(2.5)
int(1)
int(1)
int(1)
float(NAN)
float(NAN)
int(1)
NULL
int(0)
int(0)
int(1)
int(1)
array(1) {
  [0]=>
  int(1)
}
int(2)
int(9)
int(-9)
int(9)
int(4)
int(4)
int(2)
max(): Argument #1 ($value) must be of type array, int given
int(8)
int(1)
int(6479515)
"#####
    );
}

/// The two-argument frameless form of `min()`/`max()` (ties give the second value) against every other way of calling them (the first).
#[test]
fn min_max_call_forms_match_php() {
    assert_eq!(
        run(r#####"<?php
namespace N { function t() { var_dump(min(3, 3.0), \min(3, 3.0), max(0, false)); } }
namespace {
var_dump(min(3, 3.0), max(3, 3.0), min(0, false), max(1, true), min(...[3, 3.0]), call_user_func('min', 3, 3.0), call_user_func_array('max', [1, true]));
$f = 'min'; var_dump($f(3, 3.0)); var_dump(array_map('min', [3], [3.0]));
N\t();
}
"#####),
        r#####"float(3)
int(3)
bool(false)
int(1)
int(3)
int(3)
int(1)
int(3)
array(1) {
  [0]=>
  int(3)
}
float(3)
float(3)
int(0)
"#####
    );
}

/// A frameless call that is an argument of a callee unknown at compile time (a namespaced or dynamic call, a method): compiled to the frameless form as C does, its result sent as a value (a by-reference parameter throws) or, through `ZEND_JMP_FRAMELESS`, as a variable (a notice).
#[test]
fn frameless_calls_as_unknown_callee_args_match_php() {
    assert_eq!(
        run(r#####"<?php
namespace N {
    function h(&$x) { var_dump($x); }
    function t($a) {
        var_dump(min($a, 3.0), \min($a, 3.0), max($a, 3.0), \max(0, false), min($a, 3.0, 5));
        echo strlen(min("ab", "abc")), " ", \strlen(\max("ab", "abc")), "\n";
        $f = 'N\h';
        try { $f(min($a, 3.0)); } catch (\Error $e) { echo get_class($e), ": ", $e->getMessage(), "\n"; }
        try { h(min($a, 3.0)); } catch (\Error $e) { echo get_class($e), ": ", $e->getMessage(), "\n"; }
        var_dump(in_array($a, [1, 2, 3]), \str_contains("abc", "b"), \substr("abcdef", 1, 2));
        var_dump(array_map(fn($x) => max($x, 3.0), [3, 4]));
    }
    t(3);
}
namespace M {
    function min($a, $b) { return "M\\min"; }
    function t($a) { var_dump(min($a, 3.0), \min($a, 3.0)); }
    t(3);
}
namespace {
    function g($x) { var_dump($x); }
    function h2(&$x) { var_dump($x); }
    $a = 3; $g = 'g'; $g(min($a, 3.0)); $g(max($a, 3.0));
    $h = 'h2';
    try { $h(min($a, 3.0)); } catch (Error $e) { echo get_class($e), ": ", $e->getMessage(), "\n"; }
    try { $h(strlen("x")); } catch (Error $e) { echo get_class($e), ": ", $e->getMessage(), "\n"; }
    $o = new class { function m($x) { var_dump($x); } function r(&$x) { var_dump($x); } };
    $o->m(min($a, 3.0)); $m = 'm'; $o->$m(max($a, 3.0));
    try { $o->r(min($a, 3.0)); } catch (Error $e) { echo get_class($e), ": ", $e->getMessage(), "\n"; }
    echo strlen(min("ab", "abc")), "\n";
    var_dump(min(...[3, 3.0]), call_user_func('min', 3, 3.0), call_user_func_array('max', [1, true]), array_map('min', [3], [3.0]));
}
"#####),
        r#####"float(3)
float(3)
int(3)
int(0)
int(3)
2 3

Notice: Only variables should be passed by reference in Standard input code on line 8
float(3)

Notice: Only variables should be passed by reference in Standard input code on line 9
float(3)
bool(true)
bool(true)
string(2) "bc"
array(2) {
  [0]=>
  int(3)
  [1]=>
  int(4)
}
string(5) "M\min"
float(3)
float(3)
int(3)
Error: h2(): Argument #1 ($x) could not be passed by reference
Error: h2(): Argument #1 ($x) could not be passed by reference
float(3)
int(3)
Error: class@anonymous(): Argument #1 ($x) could not be passed by reference
2
int(3)
int(3)
int(1)
array(1) {
  [0]=>
  int(3)
}
"#####
    );
}

/// The by-reference error and warning name an anonymous class's method as C does, cut at the NUL byte of the class name.
#[test]
fn by_ref_messages_of_anonymous_methods_match_php() {
    assert_eq!(
        run(r#####"<?php
$o = new class { function r(&$x) { var_dump($x); } static function s(&$x) {} };
try { $o->r(1); } catch (Error $e) { echo bin2hex($e->getMessage()), "\n"; }
$c = get_class($o);
try { $c::s(1); } catch (Error $e) { echo bin2hex($e->getMessage()), "\n"; }
call_user_func([$o, 'r'], 1);
call_user_func_array([$o, 'r'], [2]);
try { $o->zz(); } catch (Error $e) { echo bin2hex($e->getMessage()), "\n"; }
"#####),
        r#####"636c61737340616e6f6e796d6f757328293a20417267756d656e74202331202824782920636f756c64206e6f7420626520706173736564206279207265666572656e6365
636c61737340616e6f6e796d6f757328293a20417267756d656e74202331202824782920636f756c64206e6f7420626520706173736564206279207265666572656e6365

Warning: class@anonymous::r(): Argument #1 ($x) must be passed by reference, value given in Standard input code on line 6
int(1)

Warning: class@anonymous::r(): Argument #1 ($x) must be passed by reference, value given in Standard input code on line 7
int(2)
43616c6c20746f20756e646566696e6564206d6574686f6420636c61737340616e6f6e796d6f75733a3a7a7a2829
"#####
    );
}

/// A frameless function's call written through: no frameless form for a
/// reference assignment (`$x = &min(...)`, a notice at run time), the
/// frameless form for `return` and `yield` by reference (as C compiles them).
#[test]
fn frameless_calls_in_write_context_match_php() {
    assert_eq!(
        run(r#####"<?php
namespace N {
    function t($a) {
        $x = &min($a, 3.0); var_dump($x);
        $y = &\max($a, 3.0); var_dump($y);
        foreach (array_slice([1, 2], 0) as &$v) { $v++; } unset($v);
        [&$p] = array_values([7]); var_dump($p);
    }
    function &rn($a) { return min($a, 3.0); }
    function &gn($a) { yield max($a, 3.0); yield \min($a, 3.0); }
    t(3);
    $w = &rn(3); var_dump($w);
    foreach (gn(3) as &$v) { var_dump($v); }
}
namespace {
    function &r($a) { return min($a, 3.0); }
    function t2($a) {
        $x = &min($a, 3.0); var_dump($x);
        $z = &in_array($a, [1, 3]); var_dump($z);
        $w = &r($a); var_dump($w);
        $g = 'printf'; $g("%s\n", max($a, 3.0));
    }
    function &g2($a) { yield min($a, 3.0); }
    t2(3);
    foreach (g2(3) as &$v) { var_dump($v); }
    $o = new stdClass; $a = 3; $o->p = &max($a, 3.0); var_dump($o->p);
}
"#####),
        r#####"
Notice: Only variables should be assigned by reference in Standard input code on line 4
int(3)

Notice: Only variables should be assigned by reference in Standard input code on line 5
int(3)

Notice: Attempting to set reference to non referenceable value in Standard input code on line 7
int(7)

Notice: Only variable references should be returned by reference in Standard input code on line 9
float(3)

Notice: Only variable references should be yielded by reference in Standard input code on line 10
int(3)

Notice: Only variable references should be yielded by reference in Standard input code on line 10
float(3)

Notice: Only variables should be assigned by reference in Standard input code on line 18
int(3)

Notice: Only variables should be assigned by reference in Standard input code on line 19
bool(true)

Notice: Only variable references should be returned by reference in Standard input code on line 16
float(3)
3

Notice: Only variable references should be yielded by reference in Standard input code on line 23
float(3)

Notice: Only variables should be assigned by reference in Standard input code on line 26
int(3)
"#####
    );
}

/// `foreach` over SPL's array iterators (own arrays, wrapped objects, by
/// reference, changed while iterated, subclasses, `IteratorAggregate`s
/// returning SPL, generator and DOM iterators): the one-borrow step and the
/// SPL hook that skips the foreign-iterator check behave as before.
#[test]
fn spl_array_iteration_matches_php() {
    assert_eq!(
        run(r#####"<?php
function show($it) { $o = []; foreach ($it as $k => $v) { $o[] = "$k=" . json_encode($v); } echo implode(',', $o), "\n"; }
$ai = new ArrayIterator(['a' => 1, 'b' => [2], 3, null]);
show($ai); show($ai);
foreach ($ai as $v) { foreach ($ai as $w) {} } var_dump($ai->valid(), $ai->key());
$ai2 = new ArrayIterator([1, 2, 3]);
foreach ($ai2 as &$r) { $r *= 10; } unset($r); show($ai2);
foreach ($ai2 as $k => $v) { if ($k == 0) { $ai2[5] = 99; unset($ai2[1]); } echo "$k:$v "; } echo "\n";
$ao = new ArrayObject(['x' => 1, 'y' => 2]); show($ao);
foreach ($ao as $k => &$v) { $v = "$k!"; } unset($v); show($ao);
class P { public $p1 = 1; protected $p2 = 2; private $p3 = 3; public $p4 = [4]; }
$w = new ArrayObject(new P); show($w); show($w->getIterator());
$wi = new ArrayIterator(new P); show($wi);
$self = new ArrayObject([], ArrayObject::STD_PROP_LIST); $self->dyn = 5; show($self);
$ap = new ArrayObject(['q' => 1], ArrayObject::ARRAY_AS_PROPS); show($ap);
$nested = new ArrayObject(new ArrayObject(['n' => 7])); show($nested);
class MyIt extends ArrayIterator { function current(): mixed { return parent::current() * 2; } }
show(new MyIt([1, 2]));
class MyIt2 extends ArrayIterator {} show(new MyIt2(['z' => 1]));
class MyAo extends ArrayObject {} show(new MyAo([5, 6]));
class MyAo2 extends ArrayObject { function getIterator(): Iterator { return new ArrayIterator([9]); } } show(new MyAo2([5, 6]));
$aoc = new ArrayObject([1, 2], 0, 'MyIt'); show($aoc);
class Agg implements IteratorAggregate { function getIterator(): Iterator { return new ArrayIterator(['g' => 1, 'h' => 2]); } }
show(new Agg); foreach (new Agg as $v) { foreach (new Agg as $u) { echo $v, $u, ' '; } } echo "\n";
class AggGen implements IteratorAggregate { function getIterator(): Generator { yield 'k' => 'gen'; } } show(new AggGen);
$d = new DOMDocument; $d->loadXML('<r><a>1</a><b>2</b></r>');
class AggDom implements IteratorAggregate { function __construct(private $l) {} function getIterator(): Traversable { return $this->l; } }
foreach (new AggDom($d->documentElement->childNodes) as $k => $n) { echo $k, $n->nodeName, ' '; } echo "\n";
show(new IteratorIterator(new ArrayIterator([1, 2])));
show(new LimitIterator(new ArrayIterator(range(1, 6)), 2, 2));
$e = new ArrayIterator([]); show($e); foreach ($e as $v) { echo "never"; }
$ai3 = new ArrayIterator([1, 2, 3]); $ai3->seek(1); foreach ($ai3 as $v) { echo $v; } echo "\n";
$t = 0; $big = new ArrayIterator(range(1, 2000)); for ($i = 0; $i < 3; $i++) { foreach ($big as $k => $v) { $t += $k * $v; } } var_dump($t);
var_dump(iterator_to_array(new ArrayIterator(['a' => 1, 2])), iterator_count(new ArrayObject([1, 2, 3])));
try { foreach (new ArrayIterator(1) as $v) {} } catch (TypeError $x) { echo get_class($x), ': ', $x->getMessage(), "\n"; }
"#####),
        r#####"a=1,b=[2],0=3,1=null
a=1,b=[2],0=3,1=null
bool(false)
NULL
0=10,1=20,2=30
0:10 2:30 5:99 
x=1,y=2
x="x!",y="y!"

Deprecated: ArrayObject::__construct(): Using an object as a backing array for ArrayObject is deprecated, as it allows violating class constraints and invariants in Standard input code on line 12
p1=1,p4=[4]
p1=1,p4=[4]

Deprecated: ArrayIterator::__construct(): Using an object as a backing array for ArrayIterator is deprecated, as it allows violating class constraints and invariants in Standard input code on line 13
p1=1,p4=[4]

Deprecated: Creation of dynamic property ArrayObject::$dyn is deprecated in Standard input code on line 14

q=1

Deprecated: ArrayObject::__construct(): Using an object as a backing array for ArrayObject is deprecated, as it allows violating class constraints and invariants in Standard input code on line 16
n=7
0=2,1=4
z=1
0=5,1=6
0=9
0=2,1=4
g=1,h=2
11 12 21 22 
k="gen"
0a 1b 
0=1,1=2
2=3,3=4

123
int(7999998000)
array(2) {
  ["a"]=>
  int(1)
  [0]=>
  int(2)
}
int(3)
TypeError: ArrayIterator::__construct(): Argument #1 ($array) must be of type array, int given
"#####
    );
}

/// `array_search()` of an integer (in place among integers, generically as
/// soon as anything else is met: strings, floats, bools, null, holes,
/// references) and `substr_count()` of short and long subjects.
#[test]
fn array_search_and_substr_count_match_php() {
    assert_eq!(
        run(r#####"<?php
function f() {
    $sets = [[1, 2, 3], [], [3], ['a' => 1, 'b' => 3, 'c' => 3], [1, '3', 3], [1, 3.0, 3], [1, true, 3], [null, 0, 3], ['3x', 3],
             [PHP_INT_MAX, -1, 0], [0 => 5, 7 => 3, -2 => 3]];
    foreach ($sets as $s) { var_dump(array_search(3, $s), array_search(0, $s), array_search(-1, $s), array_search(3, $s, true)); }
    $h = [1, 2, 3, 4]; unset($h[0], $h[2]); var_dump(array_search(4, $h), array_search(3, $h), array_search(2, $h));
    $x = 3; $r = [1, &$x, 3]; var_dump(array_search(3, $r));
    $big = range(0, 99); unset($big[50]); var_dump(array_search(99, $big), array_search(50, $big));
    foreach (['abcabcabc', 'aaaa', 'ababab', '', 'a', str_repeat('abc', 30), str_repeat('xy', 40) . 'xyx'] as $s) {
        foreach (['bc', 'aa', 'aba', 'abc', 'xyx', 'xy', 'zz'] as $n) { echo substr_count($s, $n), ' '; }
        echo substr_count($s, 'ab', 1), ' ', strlen($s) > 3 ? substr_count($s, 'ab', 1, 3) : '-', "\n";
    }
    try { substr_count('abc', 'b', 5); } catch (ValueError $e) { echo $e->getMessage(), "\n"; }
}
f();
"#####),
        r#####"int(2)
bool(false)
bool(false)
int(2)
bool(false)
bool(false)
bool(false)
bool(false)
int(0)
bool(false)
bool(false)
int(0)
string(1) "b"
bool(false)
bool(false)
string(1) "b"
int(1)
bool(false)
bool(false)
int(2)
int(1)
bool(false)
bool(false)
int(2)
int(1)
bool(false)
int(1)
int(2)
int(2)
int(0)
bool(false)
int(2)
int(1)
bool(false)
bool(false)
int(1)
bool(false)
int(2)
int(1)
bool(false)
int(7)
bool(false)
bool(false)
int(7)
int(3)
bool(false)
int(1)
int(1)
int(99)
bool(false)
3 0 0 3 0 0 0 2 0
0 2 0 0 0 0 0 0 0
0 0 1 0 0 0 0 2 1
0 0 0 0 0 0 0 
Fatal error: Uncaught ValueError: substr_count(): Argument #3 ($offset) must be contained in argument #1 ($haystack) in Standard input code:11
Stack trace:
#0 Standard input code(11): substr_count('', 'ab', 1)
#1 Standard input code(15): f()
#2 {main}
  thrown in Standard input code on line 11
"#####
    );
}

/// `is_callable()` of function names in every case (a lower-case name is
/// looked up as it is), long, odd and qualified names, and other values.
#[test]
fn is_callable_names_match_php() {
    assert_eq!(
        run(r#####"<?php
function myfunc() {}
function f() {
    foreach (['strlen', 'StrLen', 'STRLEN', 'myfunc', 'MyFunc', 'nope', '', ':', 'a::b', '\\strlen', 'strlen ', "strlen\0", 'é', 'ArrayObject::count', 'Closure::fromCallable', str_repeat('a', 200), str_repeat('A', 200)] as $n) {
        var_dump(is_callable($n), is_callable($n, true));
    }
    var_dump(is_callable(fn() => 1), is_callable([new ArrayObject, 'count']), is_callable(null), is_callable(1.5));
}
f();
"#####),
        r#####"bool(true)
bool(true)
bool(true)
bool(true)
bool(true)
bool(true)
bool(true)
bool(true)
bool(true)
bool(true)
bool(false)
bool(true)
bool(false)
bool(true)
bool(false)
bool(true)
bool(false)
bool(true)
bool(true)
bool(true)
bool(false)
bool(true)
bool(false)
bool(true)
bool(false)
bool(true)
bool(false)
bool(true)
bool(true)
bool(true)
bool(false)
bool(true)
bool(false)
bool(true)
bool(true)
bool(true)
bool(false)
bool(false)
"#####
    );
}

/// `foreach` over `ArrayObject`s (the iterator object made without the
/// `getIterator()` call for `ArrayIterator`/`RecursiveArrayIterator`; a
/// user iterator class, an abstract one, a subclass overriding
/// `getIterator()`, a wrapped object, changes and references while
/// iterating, `yield from`).
#[test]
fn array_object_iteration_matches_php() {
    assert_eq!(
        run(r#####"<?php
function show($it) { $o = []; foreach ($it as $k => $v) { $o[] = "$k=" . json_encode($v); } echo implode(',', $o), "\n"; }
$ao = new ArrayObject(['a' => 1, 'b' => 2, 3]);
show($ao); show($ao);
foreach ($ao as $k => $v) { foreach ($ao as $k2 => $v2) { echo "$k$k2 "; } } echo "\n";
foreach ($ao as $k => $v) { if ($k === 'a') { $ao['z'] = 26; unset($ao['b']); } echo "$k "; } echo "\n";
foreach ($ao as $k => &$v) { if (is_int($v)) $v *= 2; } unset($v); show($ao);
$o1 = new stdClass; $id = spl_object_id($o1); unset($o1);
foreach (new ArrayObject([1]) as $v) {} $o2 = new stdClass; var_dump(spl_object_id($o2) === $id);
$r = new ArrayObject([1, [2, 3]], 0, 'RecursiveArrayIterator'); show($r);
foreach (new RecursiveIteratorIterator($r->getIterator()) as $k => $v) { echo "$k:$v "; } echo "\n";
abstract class AbsIt extends ArrayIterator {}
try { $x = new ArrayObject([1]); $x->setIteratorClass('AbsIt'); foreach ($x as $v) {} } catch (Error $e) { echo get_class($e), ': ', $e->getMessage(), "\n", $e->getTraceAsString(), "\n"; }
class CtorIt extends ArrayIterator { function __construct($a = []) { echo "ctor\n"; parent::__construct($a); } }
$c = new ArrayObject([4, 5], 0, 'CtorIt'); show($c);
class SubAo extends ArrayObject {} show(new SubAo(['s' => 1]));
class OvAo extends ArrayObject { function getIterator(): Iterator { echo "own getIterator\n"; return parent::getIterator(); } } show(new OvAo([7]));
$p = new ArrayObject(new ArrayObject(['n' => 1])); show($p);
class Pr { public $a = 1; protected $b = 2; } $w = @new ArrayObject(new Pr); show($w);
$e = new ArrayObject([]); show($e);
var_dump(iterator_to_array(new ArrayObject(['k' => 'v'])), iterator_count(new ArrayObject([1, 2])));
$gen = (function () { yield from new ArrayObject(['g' => 1, 'h' => 2]); })(); show($gen);
$t = 0; $big = new ArrayObject(range(1, 500)); for ($i = 0; $i < 3; $i++) { foreach ($big as $k => $v) { $t += $k + $v; } } var_dump($t);
"#####),
        r#####"a=1,b=2,0=3
a=1,b=2,0=3
aa ab a0 ba bb b0 0a 0b 00 
a 0 z 
a=2,0=6,z=52
bool(false)
0=1,1=[2,3]
0:1 0:2 1:3 
0=4,1=5
s=1
own getIterator
0=7

Deprecated: ArrayObject::__construct(): Using an object as a backing array for ArrayObject is deprecated, as it allows violating class constraints and invariants in Standard input code on line 18
n=1
a=1

array(1) {
  ["k"]=>
  string(1) "v"
}
int(2)
g=1,h=2
int(750000)
"#####
    );
}

/// An `ArrayObject`'s iterator stepping through the object's own array:
/// `exchangeArray()` and writes while iterating, iterators kept and
/// rewound, nested objects, flags, references, two iterators of one object.
#[test]
fn array_object_iterator_steps_match_php() {
    assert_eq!(
        run(r#####"<?php
$ao = new ArrayObject(['a' => 1, 'b' => 2, 'c' => 3]);
foreach ($ao as $k => $v) { echo "$k=$v "; if ($k === 'a') { $ao->exchangeArray(['x' => 9, 'y' => 8]); } } echo "\n";
$ao = new ArrayObject([1, 2, 3]);
$it = $ao->getIterator();
foreach ($it as $k => $v) { echo "$k=$v "; if ($k === 0) { $ao[] = 4; $ao->offsetUnset(1); } } echo "\n";
$it->rewind(); $it->next(); var_dump($it->current(), $it->key());
foreach ($it as $k => $v) { echo "$k=$v "; } echo "\n";
$ao2 = new ArrayObject(['p' => 'q']);
$it2 = $ao->getIterator(); foreach ($it2 as $v) { echo $v; } echo "\n";
$n = @new ArrayObject(new ArrayObject(new ArrayObject(['deep' => 1]))); foreach ($n as $k => $v) { echo "$k=$v\n"; }
foreach ([0, ArrayObject::STD_PROP_LIST, ArrayObject::ARRAY_AS_PROPS] as $fl) { $f = new ArrayObject(['m' => 1, 'n' => 2], $fl); foreach ($f as $k => $v) { echo "$k=$v "; } echo "\n"; }
$r = new ArrayObject([1, 2, 3]); foreach ($r as $k => &$v) { $v = $v * 100; } unset($v); var_dump($r->getArrayCopy());
$x = new ArrayObject([1, 2]); $i1 = $x->getIterator(); $i2 = $x->getIterator();
foreach ($i1 as $a) { foreach ($i2 as $b) { echo "$a$b "; } } echo "\n";
$y = new ArrayObject(['k' => 1]); $g = $y->getIterator(); unset($y); foreach ($g as $k => $v) { echo "$k=$v\n"; }
$big = new ArrayObject(range(0, 999)); $s = 0; foreach ($big as $k => $v) { $s += $v; if ($k == 500) { unset($big[999]); } } var_dump($s);
"#####),
        r#####"a=1 y=8 
0=1 2=3 3=4 
int(3)
int(2)
0=1 2=3 3=4 
134
deep=1
m=1 n=2 
m=1 n=2 
m=1 n=2 
array(3) {
  [0]=>
  int(100)
  [1]=>
  int(200)
  [2]=>
  int(300)
}
11 12 21 22 
k=1
int(498501)
"#####
    );
}

/// Closures freed with and without anything bound (`use`, `$this`,
/// `static` variables): cycles through them are still collected, and
/// destructors run when C runs them.
#[test]
fn closure_frees_and_cycles_match_php() {
    assert_eq!(
        run(r#####"<?php
class D { public $f; function __construct(public $n) {} function __destruct() { echo "destruct {$this->n}\n"; } function mk() { return function () { return $this->n; }; } }
function round1() {
    $d = new D(1); $d->f = function () use ($d) { return $d->n; }; unset($d);
    echo "unset 1\n"; var_dump(gc_collect_cycles() > 0);
    $d = new D(2); $d->f = $d->mk(); unset($d);
    echo "unset 2\n"; var_dump(gc_collect_cycles() > 0);
    $d = new D(3); $d->f = function () { static $keep; $keep = func_get_arg(0); }; ($d->f)($d); unset($d);
    echo "unset 3\n"; var_dump(gc_collect_cycles() >= 0);
    $d = new D(4); $d->f = static function () { return 1; }; unset($d); echo "unset 4\n";
    for ($i = 0; $i < 1000; $i++) { $f = function ($a) { return $a; }; $g = fn() => $i; $h = function () use ($i) { return $i; }; }
    var_dump($f(5), $g(), $h());
    $a = []; for ($i = 0; $i < 5; $i++) { $a[] = function () use (&$a) { return count($a); }; } var_dump($a[0]()); unset($a);
    var_dump(gc_collect_cycles());
}
round1(); echo "end\n";
"#####),
        r#####"unset 1
destruct 1
bool(true)
unset 2
destruct 2
bool(true)
unset 3
destruct 3
bool(true)
destruct 4
unset 4
int(5)
int(999)
int(999)
int(5)
int(6)
end
"#####
    );
}

/// A builtin callback named by a string (`array_map('intval', ...)`) takes
/// the direct internal call: the same results, errors, warnings and
/// backtraces as the generic call (expected output from php 8.5).
#[test]
fn function_name_callbacks_take_the_direct_call() {
    assert_eq!(
        run(r#####"<?php
function dbl($x) { return $x * 2; }
function boom($x) { throw new Exception("boom $x"); }
function bt($x) { $t = debug_backtrace(); foreach ($t as $f) echo $f['function'], isset($f['line']) ? ":".$f['line'] : "", " "; echo "\n"; return $x; }
function byref(&$x) { $x++; return $x; }
class K { static function s($x) { return "s$x"; } }
var_dump(array_map('intval', ["1", "2x", "3.5", "abc"]));
var_dump(array_map('dbl', [1, 2]));
var_dump(array_map('Intval', ["7"]));
var_dump(array_map('\intval', ["8"]));
var_dump(array_map('K::s', [1]));
var_dump(array_filter([1, "2", 3.0, null, "x"], 'is_int'));
var_dump(array_filter(["a" => 1, "b" => "2"], 'is_string'));
$a = ["b", "a", "C"]; usort($a, 'strcmp'); var_dump($a);
$a = ["b", "a", "C"]; usort($a, 'strcasecmp'); var_dump($a);
var_dump(call_user_func('strlen', "abcd"));
var_dump(call_user_func_array('str_repeat', ["ab", 2]));
var_dump(array_map('bt', [1]));
try { array_walk($arr, 'bt'); } catch (TypeError $e) { echo $e->getMessage(), "\n"; }
$arr = [1, 2]; array_walk($arr, 'byref'); var_dump($arr);
var_dump(array_map('byref', [5]));
try { array_map('boom', [1]); } catch (Exception $e) { echo $e->getMessage(), "\n", $e->getTraceAsString(), "\n"; }
try { array_map('nosuchfn', [1]); } catch (TypeError $e) { echo $e->getMessage(), "\n"; }
try { array_map('intval', 5); } catch (TypeError $e) { echo $e->getMessage(), "\n"; }
var_dump(array_map('intval', ["10", "11"], ["2", "16"]));
var_dump(array_reduce([1, 2, 3], 'max', 0));
try { var_dump(iterator_to_array(new CallbackFilterIterator(new ArrayIterator([1, "a", 2]), 'is_int'))); } catch (ArgumentCountError $e) { echo $e->getMessage(), "\n"; }
var_dump(preg_replace_callback('/\d/', 'bt', "a1"));
var_dump(array_map('strtoupper', ["k" => "v", 3 => "w"]));
function gen() { yield 1; }
var_dump(array_map('dbl', []));
var_dump(is_callable('intval'), array_map(null, [1]));
"#####),
        r#####"array(4) {
  [0]=>
  int(1)
  [1]=>
  int(2)
  [2]=>
  int(3)
  [3]=>
  int(0)
}
array(2) {
  [0]=>
  int(2)
  [1]=>
  int(4)
}
array(1) {
  [0]=>
  int(7)
}
array(1) {
  [0]=>
  int(8)
}
array(1) {
  [0]=>
  string(2) "s1"
}
array(1) {
  [0]=>
  int(1)
}
array(1) {
  ["b"]=>
  string(1) "2"
}
array(3) {
  [0]=>
  string(1) "C"
  [1]=>
  string(1) "a"
  [2]=>
  string(1) "b"
}
array(3) {
  [0]=>
  string(1) "a"
  [1]=>
  string(1) "b"
  [2]=>
  string(1) "C"
}
int(4)
string(4) "abab"
bt array_map:18 
array(1) {
  [0]=>
  int(1)
}
array_walk(): Argument #1 ($array) must be of type array, null given
array(2) {
  [0]=>
  int(2)
  [1]=>
  int(3)
}

Warning: byref(): Argument #1 ($x) must be passed by reference, value given in Standard input code on line 21
array(1) {
  [0]=>
  int(6)
}
boom 1
#0 [internal function]: boom(1)
#1 Standard input code(22): array_map('boom', Array)
#2 {main}
array_map(): Argument #1 ($callback) must be a valid callback or null, function "nosuchfn" not found or invalid function name
array_map(): Argument #2 ($array) must be of type array, int given
array(2) {
  [0]=>
  int(2)
  [1]=>
  int(17)
}
int(3)
is_int() expects exactly 1 argument, 3 given
bt preg_replace_callback:28 

Warning: Array to string conversion in Standard input code on line 28
string(6) "aArray"
array(2) {
  ["k"]=>
  string(1) "V"
  [3]=>
  string(1) "W"
}
array(0) {
}
bool(true)
array(1) {
  [0]=>
  int(1)
}
"#####
    );
    assert_eq!(
        run(r#####"<?php
declare(strict_types=1);
function f(int $x) { return $x; }
try { var_dump(array_map('f', ["1"])); } catch (TypeError $e) { echo $e->getMessage(), "\n"; }
try { var_dump(array_map('intval', [[1], null, true])); } catch (TypeError $e) { echo $e->getMessage(), "\n"; }
try { var_dump(array_map('strlen', [1])); } catch (TypeError $e) { echo $e->getMessage(), "\n"; }
try { var_dump(usort($a, 'strcmp')); } catch (TypeError $e) { echo $e->getMessage(), "\n"; }
"#####),
        r#####"array(1) {
  [0]=>
  int(1)
}
array(3) {
  [0]=>
  int(1)
  [1]=>
  int(0)
  [2]=>
  int(1)
}
array(1) {
  [0]=>
  int(1)
}
usort(): Argument #1 ($array) must be of type array, null given
"#####
    );
}

/// The callable check of the array functions' callback takes a declared
/// function's exact name at once; other names keep the full check and its
/// messages (expected output from php 8.5).
#[test]
fn array_callback_names_are_checked_as_php_does() {
    assert_eq!(
        run(r#####"<?php
$a = [3, 1, 2];
try { usort($a, 'nosuchfn'); } catch (TypeError $e) { echo $e->getMessage(), "\n"; }
usort($a, 'StrCmp'); var_dump($a);
try { usort($a, 'C::m'); } catch (TypeError $e) { echo $e->getMessage(), "\n"; }
try { usort($a, ''); } catch (TypeError $e) { echo $e->getMessage(), "\n"; }
var_dump(array_filter([1, 0, 2], 'boolval'));
uksort($a, 'strcmp'); var_dump($a);
var_dump(array_reduce([1, 2], 'max'));
"#####),
        r#####"usort(): Argument #2 ($callback) must be a valid callback, function "nosuchfn" not found or invalid function name
array(3) {
  [0]=>
  int(1)
  [1]=>
  int(2)
  [2]=>
  int(3)
}
usort(): Argument #2 ($callback) must be a valid callback, class "C" not found
usort(): Argument #2 ($callback) must be a valid callback, function "" not found or invalid function name
array(2) {
  [0]=>
  int(1)
  [2]=>
  int(2)
}
array(3) {
  [0]=>
  int(1)
  [1]=>
  int(2)
  [2]=>
  int(3)
}
int(2)
"#####
    );
}

/// A closure of a builtin (`$f = intval(...)`) as an array callback is
/// resolved as `zend_is_callable` resolves it, once: the same results,
/// errors and deprecations as php 8.5.
#[test]
fn builtin_closure_callbacks_match_php() {
    assert_eq!(
        run(r#####"<?php
var_dump(array_map(intval(...), ["1", "2x", "3.5", "abc", null, true, 1.9]));
var_dump(array_map(strtoupper(...), ["a" => "x", 5 => "y"]));
var_dump(array_map(trim(...), [" a ", "b\n"]));
var_dump(array_filter([1, "2", null, 3.0], is_int(...)));
var_dump(array_filter([1, "2", null, 3.0], is_numeric(...)));
var_dump(array_map(Closure::fromCallable('strlen'), ["ab", "cde"]));
"#####),
        r#####"array(7) {
  [0]=>
  int(1)
  [1]=>
  int(2)
  [2]=>
  int(3)
  [3]=>
  int(0)
  [4]=>
  int(0)
  [5]=>
  int(1)
  [6]=>
  int(1)
}
array(2) {
  ["a"]=>
  string(1) "X"
  [5]=>
  string(1) "Y"
}
array(2) {
  [0]=>
  string(1) "a"
  [1]=>
  string(1) "b"
}
array(1) {
  [0]=>
  int(1)
}
array(3) {
  [0]=>
  int(1)
  [1]=>
  string(1) "2"
  [3]=>
  float(3)
}
array(2) {
  [0]=>
  int(2)
  [1]=>
  int(3)
}
"#####
    );
    assert_eq!(
        run(r#####"<?php
try { var_dump(array_map(strlen(...), [[1]])); } catch (TypeError $e) { echo $e->getMessage(), "\n"; }
var_dump(array_map(str_repeat(...), ["a", "b"], [2, 3]));
var_dump(array_map(intdiv(...), [7], [2]));
try { var_dump(array_map(intdiv(...), [7], [0])); } catch (DivisionByZeroError $e) { echo $e->getMessage(), "\n"; }
var_dump(array_map(htmlspecialchars(...), ["<a>"]));
var_dump(array_map(str_contains(...), ["abc"], ["b"]));
var_dump(array_map(abs(...), [-1, -2.5, "-3"]));
var_dump(array_map(chr(...), [65, 321]));
var_dump(array_map(implode(...), [","], [[1, 2]]));
$o = new ArrayObject([1, 2]);
try { var_dump(array_map($o->count(...), [1])); } catch (ArgumentCountError $e) { echo $e->getMessage(), "\n"; }
var_dump(array_map(fn($x) => $o->count(), [1]));
var_dump(array_map(array_sum(...), [[1, 2], [3]]));
var_dump(array_map(json_encode(...), [[1], "x"]));
$c = Closure::bind(strlen(...), null, null);
var_dump(array_map($c, ["xyz"]));
var_dump(usort($arr, strcmp(...)) ?? 0);
"#####),
        r#####"strlen(): Argument #1 ($string) must be of type string, array given
array(2) {
  [0]=>
  string(2) "aa"
  [1]=>
  string(3) "bbb"
}
array(1) {
  [0]=>
  int(3)
}
Division by zero
array(1) {
  [0]=>
  string(9) "&lt;a&gt;"
}
array(1) {
  [0]=>
  bool(true)
}
array(3) {
  [0]=>
  int(1)
  [1]=>
  float(2.5)
  [2]=>
  int(3)
}

Deprecated: chr(): Providing a value not in-between 0 and 255 is deprecated, this is because a byte value must be in the [0, 255] interval. The value used will be constrained using % 256 in Standard input code on line 9
array(2) {
  [0]=>
  string(1) "A"
  [1]=>
  string(1) "A"
}
array(1) {
  [0]=>
  string(3) "1,2"
}
ArrayObject::count() expects exactly 0 arguments, 1 given
array(1) {
  [0]=>
  int(2)
}
array(2) {
  [0]=>
  int(3)
  [1]=>
  int(3)
}
array(2) {
  [0]=>
  string(3) "[1]"
  [1]=>
  string(3) ""x""
}
array(1) {
  [0]=>
  int(3)
}

Fatal error: Uncaught TypeError: usort(): Argument #1 ($array) must be of type array, null given in Standard input code:18
Stack trace:
#0 Standard input code(18): usort(NULL, Object(Closure))
#1 {main}
  thrown in Standard input code on line 18
"#####
    );
}

/// A named send keeps the parameter's position in its cache slots; one
/// call site reaching different functions, variadics, by-reference
/// parameters, methods, builtins and the errors stay as php 8.5 has them.
#[test]
fn named_sends_follow_the_callee() {
    assert_eq!(
        run(r#####"<?php
function na($a, $b = 2) { return "$a/$b"; }
function nb($b, $a = 9) { return "$b|$a"; }
function v($a, ...$rest) { var_dump($rest); return $a; }
function r(&$x, $y = 0) { $x++; return $y; }
class M { function m($p, $q = 1) { return $p + $q; } static function s($q, $p = 5) { return $p - $q; } }
// One call site, different functions (the cache must follow the callee).
foreach (['na', 'nb', 'na', 'nb'] as $f) { echo $f(b: 3, a: 1), "\n"; }
for ($i = 0; $i < 3; $i++) { echo na(b: $i, a: 1), " ", na(a: $i), "\n"; }
echo v(a: 1, x: 2, y: 3), "\n";
foreach ([1, 2] as $k) { echo v(1, z: $k), "\n"; }
$n = 0; for ($i = 0; $i < 3; $i++) { echo r(y: $i, x: $n), " $n\n"; }
$o = new M; for ($i = 0; $i < 3; $i++) { echo $o->m(q: $i, p: 10), " ", M::s(p: 1, q: $i), "\n"; }
try { na(c: 1); } catch (Error $e) { echo $e->getMessage(), "\n"; }
try { na(1, a: 2); } catch (Error $e) { echo $e->getMessage(), "\n"; }
try { na(a: 1, a: 2); } catch (Error $e) { echo get_class($e), ": ", $e->getMessage(), "\n"; }
try { na(b: 1); } catch (ArgumentCountError $e) { echo $e->getMessage(), "\n"; }
echo str_pad(string: "x", length: 4, pad_type: STR_PAD_LEFT, pad_string: "-"), "\n";
for ($i = 0; $i < 2; $i++) echo json_encode(value: [1], flags: JSON_PRETTY_PRINT), "\n";
$f = fn($a, $b = 0) => $a * 10 + $b; for ($i = 0; $i < 2; $i++) echo $f(b: $i, a: 2), "\n";
function g() { static $c = 0; $c++; return $c; }
echo na(b: g(), a: g()), "\n";
"#####),
        r#####"1/3
3|1
1/3
3|1
1/0 0/2
1/1 1/2
1/2 2/2
array(2) {
  ["x"]=>
  int(2)
  ["y"]=>
  int(3)
}
1
array(1) {
  ["z"]=>
  int(1)
}
1
array(1) {
  ["z"]=>
  int(2)
}
1
0 1
1 2
2 3
10 1
11 0
12 -1
Unknown named parameter $c
Named parameter $a overwrites previous argument
Error: Named parameter $a overwrites previous argument
na(): Argument #1 ($a) not passed
---x
[
    1
]
[
    1
]
20
21
2/1
"#####
    );
}

/// `ZEND_ROPE_END` joins the parts in one allocation of the measured
/// length: short and long results, conversions, exceptions and undefined
/// variables mid-rope, `.=` onto the result and its memory use as php 8.5.
#[test]
fn rope_end_joins_as_php_does() {
    assert_eq!(
        run(r#####"<?php
class S { function __toString(): string { return "obj"; } }
class T { function __toString(): string { throw new Exception("no"); } }
$e = ""; $one = "a"; $six = "bcdefg"; $sev = "hijklmn"; $i = 42; $f = 1.5; $n = null; $t = true; $o = new S;
foreach (["$e$e", "$one$e", "$one$six", "$one$sev", "$six$six$one", "x$i-$f-$n-$t", "<$o>", "é$one€"] as $s) {
    var_dump($s, strlen($s));
}
$r = "p $one q $i"; $r .= " more"; $r .= str_repeat("z", 50); var_dump($r);
$a = [1]; echo "arr: $a[0] {$a[0]}\n";
$arr = [1, 2]; echo @"conv $arr\n";
echo "conv2 $arr\n";
try { echo "start ", "x" . new T . "y", "\n"; } catch (Exception $ex) { echo "caught ", $ex->getMessage(), "\n"; }
try { $z = "a $one " . new T . " b $i"; } catch (Exception $ex) { echo "caught2\n"; }
try { $z = "a $one {${''}} b"; } catch (Error $ex) { echo get_class($ex), "\n"; }
echo "undef: $undefined!\n";
$m0 = memory_get_usage(); $s = "item 1 of $six and $sev"; var_dump(memory_get_usage() - $m0);
$big = str_repeat("w", 5000); $r2 = "[$big]"; var_dump(strlen($r2), $r2[0], $r2[5001]);
var_dump(preg_match('/^.$/u', "{$e}é"));
$h = "k$i"; $map = [$h => 1]; var_dump(isset($map["k42"]), "k$i" === "k42");
"#####),
        r#####"
Warning: Undefined variable $one€ in Standard input code on line 5
string(0) ""
int(0)
string(1) "a"
int(1)
string(7) "abcdefg"
int(7)
string(8) "ahijklmn"
int(8)
string(13) "bcdefgbcdefga"
int(13)
string(10) "x42-1.5--1"
int(10)
string(5) "<obj>"
int(5)
string(2) "é"
int(2)
string(63) "p a q 42 morezzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz"
arr: 1 1
conv Array

Warning: Array to string conversion in Standard input code on line 11
conv2 Array
start caught no
caught2

Warning: Undefined variable $ in Standard input code on line 14

Warning: Undefined variable $undefined in Standard input code on line 15
undef: !
int(56)
int(5002)
string(1) "["
string(1) "]"
int(1)
bool(true)
bool(true)
"#####
    );
}

/// `explode()` with a positive limit splits in one pass, at most
/// `limit - 1` times, then keeps the rest (`php_explode`); expected output
/// from php 8.5.
#[test]
fn explode_with_a_limit_matches_php() {
    assert_eq!(
        run(r#####"<?php
$cases = ["a b c", " a b ", "abc", "", "  ", "a  b", "x,y,,z,", ",", "é b ü"];
foreach ($cases as $s) {
    foreach ([PHP_INT_MAX, 1, 2, 3, 4, 10, 0, -1, -2] as $l) {
        echo json_encode([$s, $l, explode(" ", $s, $l), explode(",", $s, $l)]), "\n";
    }
}
foreach (["a::b::c", "::a::", "a:b", "a::::b"] as $s) {
    foreach ([2, 3, 5] as $l) { echo json_encode(explode("::", $s, $l)), "\n"; }
}
$long = str_repeat("ab,", 2000) . "end";
$p = explode(",", $long, 3); var_dump(count($p), strlen($p[2]));
$p = explode(",", $long, 2500); var_dump(count($p), $p[2000]);
$keep = explode(" ", "a b c d e f g h i j", 4); var_dump($keep);
$s = "one two"; $r = explode(" ", $s, 5); $r[] = "x"; var_dump($r, $s);
"#####),
        r#####"["a b c",9223372036854775807,["a","b","c"],["a b c"]]
["a b c",1,["a b c"],["a b c"]]
["a b c",2,["a","b c"],["a b c"]]
["a b c",3,["a","b","c"],["a b c"]]
["a b c",4,["a","b","c"],["a b c"]]
["a b c",10,["a","b","c"],["a b c"]]
["a b c",0,["a b c"],["a b c"]]
["a b c",-1,["a","b"],[]]
["a b c",-2,["a"],[]]
[" a b ",9223372036854775807,["","a","b",""],[" a b "]]
[" a b ",1,[" a b "],[" a b "]]
[" a b ",2,["","a b "],[" a b "]]
[" a b ",3,["","a","b "],[" a b "]]
[" a b ",4,["","a","b",""],[" a b "]]
[" a b ",10,["","a","b",""],[" a b "]]
[" a b ",0,[" a b "],[" a b "]]
[" a b ",-1,["","a","b"],[]]
[" a b ",-2,["","a"],[]]
["abc",9223372036854775807,["abc"],["abc"]]
["abc",1,["abc"],["abc"]]
["abc",2,["abc"],["abc"]]
["abc",3,["abc"],["abc"]]
["abc",4,["abc"],["abc"]]
["abc",10,["abc"],["abc"]]
["abc",0,["abc"],["abc"]]
["abc",-1,[],[]]
["abc",-2,[],[]]
["",9223372036854775807,[""],[""]]
["",1,[""],[""]]
["",2,[""],[""]]
["",3,[""],[""]]
["",4,[""],[""]]
["",10,[""],[""]]
["",0,[""],[""]]
["",-1,[],[]]
["",-2,[],[]]
["  ",9223372036854775807,["","",""],["  "]]
["  ",1,["  "],["  "]]
["  ",2,[""," "],["  "]]
["  ",3,["","",""],["  "]]
["  ",4,["","",""],["  "]]
["  ",10,["","",""],["  "]]
["  ",0,["  "],["  "]]
["  ",-1,["",""],[]]
["  ",-2,[""],[]]
["a  b",9223372036854775807,["a","","b"],["a  b"]]
["a  b",1,["a  b"],["a  b"]]
["a  b",2,["a"," b"],["a  b"]]
["a  b",3,["a","","b"],["a  b"]]
["a  b",4,["a","","b"],["a  b"]]
["a  b",10,["a","","b"],["a  b"]]
["a  b",0,["a  b"],["a  b"]]
["a  b",-1,["a",""],[]]
["a  b",-2,["a"],[]]
["x,y,,z,",9223372036854775807,["x,y,,z,"],["x","y","","z",""]]
["x,y,,z,",1,["x,y,,z,"],["x,y,,z,"]]
["x,y,,z,",2,["x,y,,z,"],["x","y,,z,"]]
["x,y,,z,",3,["x,y,,z,"],["x","y",",z,"]]
["x,y,,z,",4,["x,y,,z,"],["x","y","","z,"]]
["x,y,,z,",10,["x,y,,z,"],["x","y","","z",""]]
["x,y,,z,",0,["x,y,,z,"],["x,y,,z,"]]
["x,y,,z,",-1,[],["x","y","","z"]]
["x,y,,z,",-2,[],["x","y",""]]
[",",9223372036854775807,[","],["",""]]
[",",1,[","],[","]]
[",",2,[","],["",""]]
[",",3,[","],["",""]]
[",",4,[","],["",""]]
[",",10,[","],["",""]]
[",",0,[","],[","]]
[",",-1,[],[""]]
[",",-2,[],[]]
["\u00e9 b \u00fc",9223372036854775807,["\u00e9","b","\u00fc"],["\u00e9 b \u00fc"]]
["\u00e9 b \u00fc",1,["\u00e9 b \u00fc"],["\u00e9 b \u00fc"]]
["\u00e9 b \u00fc",2,["\u00e9","b \u00fc"],["\u00e9 b \u00fc"]]
["\u00e9 b \u00fc",3,["\u00e9","b","\u00fc"],["\u00e9 b \u00fc"]]
["\u00e9 b \u00fc",4,["\u00e9","b","\u00fc"],["\u00e9 b \u00fc"]]
["\u00e9 b \u00fc",10,["\u00e9","b","\u00fc"],["\u00e9 b \u00fc"]]
["\u00e9 b \u00fc",0,["\u00e9 b \u00fc"],["\u00e9 b \u00fc"]]
["\u00e9 b \u00fc",-1,["\u00e9","b"],[]]
["\u00e9 b \u00fc",-2,["\u00e9"],[]]
["a","b::c"]
["a","b","c"]
["a","b","c"]
["","a::"]
["","a",""]
["","a",""]
["a:b"]
["a:b"]
["a:b"]
["a","::b"]
["a","","b"]
["a","","b"]
int(3)
int(5997)
int(2001)
string(3) "end"
array(4) {
  [0]=>
  string(1) "a"
  [1]=>
  string(1) "b"
  [2]=>
  string(1) "c"
  [3]=>
  string(13) "d e f g h i j"
}
array(3) {
  [0]=>
  string(3) "one"
  [1]=>
  string(3) "two"
  [2]=>
  string(1) "x"
}
string(7) "one two"
"#####
    );
}

/// A loose `in_array()` of an integer scans an array of integers only
/// directly; any other element (a numeric string, null, a bool, a float,
/// a reference) keeps `zend_compare`'s rules (expected output from php 8.5).
#[test]
fn in_array_of_an_int_matches_php() {
    assert_eq!(
        run(r#####"<?php
$hays = [[1, 2, 3], [], [0], ["a" => 5, "b" => 6], [1, "4", 3], [1, 2, null], [true], [false, 0], [1.0, 2], [[4]], [1, 4.0], [-1, PHP_INT_MAX], [3 => 4]];
$x = 4; $y = [1, 2]; $y[] = &$x; $hays[] = $y;
$h = [1, 2, 3, 4]; unset($h[1]); $hays[] = $h;
foreach ([4, 0, 1, -1, PHP_INT_MAX, 6, 2] as $n) {
    foreach ($hays as $i => $hay) {
        echo $i, ":", (int) in_array($n, $hay), (int) in_array($n, $hay, false), " ";
    }
    echo "\n";
}
$big = range(1, 1000); var_dump(in_array(1000, $big), in_array(1001, $big), in_array("1000", $big));
"#####),
        r#####"0:00 1:00 2:00 3:00 4:11 5:00 6:11 7:00 8:00 9:00 10:11 11:00 12:11 13:11 14:11 
0:00 1:00 2:11 3:00 4:00 5:11 6:00 7:11 8:00 9:00 10:00 11:00 12:00 13:00 14:00 
0:11 1:00 2:00 3:00 4:11 5:11 6:11 7:00 8:11 9:00 10:11 11:00 12:00 13:11 14:11 
0:00 1:00 2:00 3:00 4:00 5:00 6:11 7:00 8:00 9:00 10:00 11:11 12:00 13:00 14:00 
0:00 1:00 2:00 3:00 4:00 5:00 6:11 7:00 8:00 9:00 10:00 11:11 12:00 13:00 14:00 
0:00 1:00 2:00 3:11 4:00 5:00 6:11 7:00 8:00 9:00 10:00 11:00 12:00 13:00 14:00 
0:11 1:00 2:00 3:00 4:00 5:11 6:11 7:00 8:11 9:00 10:00 11:00 12:00 13:11 14:00 
bool(true)
bool(false)
bool(true)
"#####
    );
}

/// `explode()` of a one-byte separator scans a short string a byte at a
/// time and a longer one by `memchr`: the same pieces on both sides of the
/// limit, with leading, trailing and repeated separators and any limit
/// (expected output from php 8.5).
#[test]
fn explode_of_long_strings_matches_php() {
    assert_eq!(
        run(r#####"<?php
foreach ([15, 16, 17, 40, 300] as $len) {
    $base = substr(str_repeat("ab,cd,,ef,", 40), 0, $len);
    foreach ([$base, ",$base", "$base,", str_repeat("x", $len), str_repeat(",", $len)] as $s) {
        foreach ([PHP_INT_MAX, 2, 3, 1, -1] as $l) {
            $r = explode(",", $s, $l);
            echo $len, " ", $l, " ", count($r), " ", md5(json_encode($r)), "\n";
        }
    }
}
$line = str_repeat("abcdefghij", 30) . "|" . str_repeat("k", 50) . "|end";
var_dump(explode("|", $line)[2], count(explode("|", $line)));
var_dump(explode("\0", "a\0b\0\0c"));
"#####),
        r#####"15 9223372036854775807 6 f04dca43d76ab4eb3e6540d1e9ec9847
15 2 2 0bc840dbe69fbb3ef6123a65ae0890cc
15 3 3 19cfe728d1717af91c0394ae9d24bed0
15 1 1 3d7e90fcc148c8102a5366d653176966
15 -1 5 a680d31389bcac2c5348f265707f578e
15 9223372036854775807 7 f41ce72673b058068d04fcaade90348f
15 2 2 05d838d94c194d6c5edd85701eb3996f
15 3 3 79ef11797d07400a8eb06fe343f380fb
15 1 1 7878eb8f42339829cdc31d564ab7991a
15 -1 6 c3371ab559a46414d2640a957b8b9747
15 9223372036854775807 7 dbb50a77770bdac9b28ad0fa419ac2e0
15 2 2 c5c7d0853611fb3710b0fce40e74623a
15 3 3 3a2e442220a58bad3316b514edd9b9e1
15 1 1 77c875cebb049657c632865a0b78a09b
15 -1 6 f04dca43d76ab4eb3e6540d1e9ec9847
15 9223372036854775807 1 dbeac93a3278d3d6bfe1740e1b476b6a
15 2 1 dbeac93a3278d3d6bfe1740e1b476b6a
15 3 1 dbeac93a3278d3d6bfe1740e1b476b6a
15 1 1 dbeac93a3278d3d6bfe1740e1b476b6a
15 -1 0 d751713988987e9331980363e24189ce
15 9223372036854775807 16 b8a4802404e755aad3a0edc88161f298
15 2 2 ef1167ac545dfd5447e6af5df256c902
15 3 3 bdc5f9c031bfd19ad753e558e858cf50
15 1 1 5211ba420f14cbd961f9eb43c144ed08
15 -1 15 e2e00f850a74395ed14b749bb82ed708
16 9223372036854775807 7 dbb50a77770bdac9b28ad0fa419ac2e0
16 2 2 c5c7d0853611fb3710b0fce40e74623a
16 3 3 3a2e442220a58bad3316b514edd9b9e1
16 1 1 77c875cebb049657c632865a0b78a09b
16 -1 6 f04dca43d76ab4eb3e6540d1e9ec9847
16 9223372036854775807 8 3f9cb2465200184c848e9ac544598442
16 2 2 35fa9618c166649e585937ec9f9cd855
16 3 3 94ef2801ceb432828d5d1c7f80b5dcb1
16 1 1 6237f7cae236d317980a8254835e3674
16 -1 7 f41ce72673b058068d04fcaade90348f
16 9223372036854775807 8 0894327435f57be371f34e5fc3857e24
16 2 2 0c93623b569e829e4d1c07e88f41ccdf
16 3 3 7e1bdc8207b1803808d7a3fbffbf90d2
16 1 1 0fe8ed8d6e7d39b917227237dbf4800b
16 -1 7 dbb50a77770bdac9b28ad0fa419ac2e0
16 9223372036854775807 1 69f1e0f569b73448b18ad908177d31f1
16 2 1 69f1e0f569b73448b18ad908177d31f1
16 3 1 69f1e0f569b73448b18ad908177d31f1
16 1 1 69f1e0f569b73448b18ad908177d31f1
16 -1 0 d751713988987e9331980363e24189ce
16 9223372036854775807 17 d374747412eb69b579c29f717b5579a6
16 2 2 8b84c7c62cac6a07c176488b54d1edc5
16 3 3 7b895832ccd948583fd5412732b3ce46
16 1 1 7b92f8a3c3e0de5a2eef96f4ca341d96
16 -1 16 b8a4802404e755aad3a0edc88161f298
17 9223372036854775807 8 0894327435f57be371f34e5fc3857e24
17 2 2 0c93623b569e829e4d1c07e88f41ccdf
17 3 3 7e1bdc8207b1803808d7a3fbffbf90d2
17 1 1 0fe8ed8d6e7d39b917227237dbf4800b
17 -1 7 dbb50a77770bdac9b28ad0fa419ac2e0
17 9223372036854775807 9 c518375cd1e75026198a22ec6048cb82
17 2 2 813b56e7bc8a41d9391329144e842237
17 3 3 08594d67e1d0f758ce726d2f37d94c43
17 1 1 d2cedb676a6325f05bec26d1a3215229
17 -1 8 3f9cb2465200184c848e9ac544598442
17 9223372036854775807 9 831b46c6bf4b70b11c14e5f71329ae03
17 2 2 012787b3766cb4c76152066b133550ab
17 3 3 3eebecd5455a66c86d4fa04f97aae574
17 1 1 d833ae069e9ec6dbdffa79f764986957
17 -1 8 0894327435f57be371f34e5fc3857e24
17 9223372036854775807 1 04ee8f92c2574f097696b43c0702387b
17 2 1 04ee8f92c2574f097696b43c0702387b
17 3 1 04ee8f92c2574f097696b43c0702387b
17 1 1 04ee8f92c2574f097696b43c0702387b
17 -1 0 d751713988987e9331980363e24189ce
17 9223372036854775807 18 2591fa7b9a917c8c6fd4e160ac1e2a0a
17 2 2 46be73f26c051d48e6ec29b74395dac9
17 3 3 9ceb5a446ae4013b9718af68d43cb041
17 1 1 fce6db1c183795a7d9e0bc8ad85587dd
17 -1 17 d374747412eb69b579c29f717b5579a6
40 9223372036854775807 17 36e80815c9e2a92f3b1e200f6a872dd6
40 2 2 2c061ba2df11d2d1a26edd532394c96c
40 3 3 f5daec6a5b963790667a09f1f1c0679b
40 1 1 0a64568e953d5d7fb1663d186f434c60
40 -1 16 4c39115aeb1f68c9ddb0cc2f7c55a40f
40 9223372036854775807 18 6772b0ff5f1fed38165f4cf3c55067a5
40 2 2 72b54e049333883b2333b6337c119093
40 3 3 9cc70cc0db2f800136cc87ed81b254a7
40 1 1 aa2ad3f64145291fc1cec2fc0aa3cada
40 -1 17 be51889cbe8377f58ca3514e71f12259
40 9223372036854775807 18 a088975bad5dac6bc5d1c6db7f51043f
40 2 2 376a2b615b8a45e9b974084cb4a32364
40 3 3 41f588d8f25413e501c4d5b3f545d794
40 1 1 0673e268f4f8c5f62e42a6306825147d
40 -1 17 36e80815c9e2a92f3b1e200f6a872dd6
40 9223372036854775807 1 784757cff651a75d7f7473a03c25f756
40 2 1 784757cff651a75d7f7473a03c25f756
40 3 1 784757cff651a75d7f7473a03c25f756
40 1 1 784757cff651a75d7f7473a03c25f756
40 -1 0 d751713988987e9331980363e24189ce
40 9223372036854775807 41 f667c293a5fbfd80d0c54b245d835074
40 2 2 673fc9a4a537f4b93c65444f250f24ca
40 3 3 57c5f21de4f541cbbbcf64ddead6c694
40 1 1 6b8d547fdc9f5c022044683de4592c7b
40 -1 40 f9e2f93f5f0431506f5d2e3f23176530
300 9223372036854775807 121 7ff48b0c84e05bbe125b7ba9d7e765e5
300 2 2 700e7812a953c023b46ed1cbd40c73c1
300 3 3 b97191188daf5fce4c7f543a99c9b588
300 1 1 8cc7b3f2d8d5483071083fd42105718d
300 -1 120 a3431ee556c08a329933094380b925c0
300 9223372036854775807 122 3c141805fc903d18d0c7c7cf73785dcb
300 2 2 1d41a21b12168518797f4b032218f91a
300 3 3 578b31060bbb2693da9cfab4bb5be63f
300 1 1 27ff564a104955dc8c72ae7e6e9b102a
300 -1 121 aaa6c74d0423943a6992c44b39747e70
300 9223372036854775807 122 bd2e4422edfdcd6caf9cb987de467534
300 2 2 36fbf209d9fa40a0f8cfd88fcbae0705
300 3 3 c9bf8104662c47d87e26ba823cbcaff1
300 1 1 0851f8d9adb7c74853d718e237e60643
300 -1 121 7ff48b0c84e05bbe125b7ba9d7e765e5
300 9223372036854775807 1 8c831efa39400e307e1e2ba0b0e10a33
300 2 1 8c831efa39400e307e1e2ba0b0e10a33
300 3 1 8c831efa39400e307e1e2ba0b0e10a33
300 1 1 8c831efa39400e307e1e2ba0b0e10a33
300 -1 0 d751713988987e9331980363e24189ce
300 9223372036854775807 301 227fd32877bf0e495e3dafa409983e12
300 2 2 bb24f597f9850abfc323ad6458fe2a95
300 3 3 97a6257010c27b54613d24b4b081c7d0
300 1 1 670d614675c7cbf7acf361d3062f15cd
300 -1 300 5a3be95743fc2d0da28b9a2d2c614a28
string(3) "end"
int(3)
array(4) {
  [0]=>
  string(1) "a"
  [1]=>
  string(1) "b"
  [2]=>
  string(0) ""
  [3]=>
  string(1) "c"
}
"#####
    );
}

/// `addslashes()`, `urlencode()` and `rawurlencode()` measure their result
/// word by word or past the unescaped prefix: every escaped byte counted
/// wherever it falls, on both sides of the short-string limit (expected
/// output from php 8.5).
#[test]
fn escaping_lengths_match_php() {
    assert_eq!(
        run(r#####"<?php
$chars = ["a", "'", "\"", "\\", "\0", " ", "~", "/", "é", "+", "%", "-", "_", ".", "\n"];
foreach ([1, 7, 8, 9, 16, 17, 40] as $len) {
    foreach ($chars as $c) {
        foreach ([0, 7, 8, $len - 1] as $at) {
            $s = str_repeat("x", $len);
            if ($at >= 0 && $at < $len) { $s[$at] = $c; }
            echo $len, " ", bin2hex($c), " ", $at, " ", md5(addslashes($s)), " ", md5(urlencode($s)), " ", md5(rawurlencode($s)), "\n";
        }
    }
}
var_dump(addslashes("it's \"q\" \\ \0"), urlencode("a b&c=d/é~"), rawurlencode("a b&c=d/é~"));
$s = "plain"; var_dump(addslashes($s) === $s, urlencode($s));
"#####),
        r#####"1 61 0 0cc175b9c0f1b6a831c399e269772661 0cc175b9c0f1b6a831c399e269772661 0cc175b9c0f1b6a831c399e269772661
1 61 7 9dd4e461268c8034f5c8564e155c67a6 9dd4e461268c8034f5c8564e155c67a6 9dd4e461268c8034f5c8564e155c67a6
1 61 8 9dd4e461268c8034f5c8564e155c67a6 9dd4e461268c8034f5c8564e155c67a6 9dd4e461268c8034f5c8564e155c67a6
1 61 0 0cc175b9c0f1b6a831c399e269772661 0cc175b9c0f1b6a831c399e269772661 0cc175b9c0f1b6a831c399e269772661
1 27 0 024c94d6e03b6f67a86b952b914816c7 ab4b499ad3dd7b29fa3c633f48f9f5be ab4b499ad3dd7b29fa3c633f48f9f5be
1 27 7 9dd4e461268c8034f5c8564e155c67a6 9dd4e461268c8034f5c8564e155c67a6 9dd4e461268c8034f5c8564e155c67a6
1 27 8 9dd4e461268c8034f5c8564e155c67a6 9dd4e461268c8034f5c8564e155c67a6 9dd4e461268c8034f5c8564e155c67a6
1 27 0 024c94d6e03b6f67a86b952b914816c7 ab4b499ad3dd7b29fa3c633f48f9f5be ab4b499ad3dd7b29fa3c633f48f9f5be
1 22 0 3bd864034f446da13581129bb17f9191 a9a4c409fc11b1f7e59a70fa3425890c a9a4c409fc11b1f7e59a70fa3425890c
1 22 7 9dd4e461268c8034f5c8564e155c67a6 9dd4e461268c8034f5c8564e155c67a6 9dd4e461268c8034f5c8564e155c67a6
1 22 8 9dd4e461268c8034f5c8564e155c67a6 9dd4e461268c8034f5c8564e155c67a6 9dd4e461268c8034f5c8564e155c67a6
1 22 0 3bd864034f446da13581129bb17f9191 a9a4c409fc11b1f7e59a70fa3425890c a9a4c409fc11b1f7e59a70fa3425890c
1 5c 0 7f8137798425a7fed2b8c5703b70d078 520a5a5ae1ce56a2df528b559a07bde5 520a5a5ae1ce56a2df528b559a07bde5
1 5c 7 9dd4e461268c8034f5c8564e155c67a6 9dd4e461268c8034f5c8564e155c67a6 9dd4e461268c8034f5c8564e155c67a6
1 5c 8 9dd4e461268c8034f5c8564e155c67a6 9dd4e461268c8034f5c8564e155c67a6 9dd4e461268c8034f5c8564e155c67a6
1 5c 0 7f8137798425a7fed2b8c5703b70d078 520a5a5ae1ce56a2df528b559a07bde5 520a5a5ae1ce56a2df528b559a07bde5
1 00 0 7309af63395717d5b9f8aa6619301937 0dbbdee11aef042394754c0375d6e074 0dbbdee11aef042394754c0375d6e074
1 00 7 9dd4e461268c8034f5c8564e155c67a6 9dd4e461268c8034f5c8564e155c67a6 9dd4e461268c8034f5c8564e155c67a6
1 00 8 9dd4e461268c8034f5c8564e155c67a6 9dd4e461268c8034f5c8564e155c67a6 9dd4e461268c8034f5c8564e155c67a6
1 00 0 7309af63395717d5b9f8aa6619301937 0dbbdee11aef042394754c0375d6e074 0dbbdee11aef042394754c0375d6e074
1 20 0 7215ee9c7d9dc229d2921a40e899ec5f 26b17225b626fb9238849fd60eabdf60 f82ad67405db06e99ae600ffbd0e8f7d
1 20 7 9dd4e461268c8034f5c8564e155c67a6 9dd4e461268c8034f5c8564e155c67a6 9dd4e461268c8034f5c8564e155c67a6
1 20 8 9dd4e461268c8034f5c8564e155c67a6 9dd4e461268c8034f5c8564e155c67a6 9dd4e461268c8034f5c8564e155c67a6
1 20 0 7215ee9c7d9dc229d2921a40e899ec5f 26b17225b626fb9238849fd60eabdf60 f82ad67405db06e99ae600ffbd0e8f7d
1 7e 0 4c761f170e016836ff84498202b99827 12854f5516ce8d7e9e3c32871869719b 4c761f170e016836ff84498202b99827
1 7e 7 9dd4e461268c8034f5c8564e155c67a6 9dd4e461268c8034f5c8564e155c67a6 9dd4e461268c8034f5c8564e155c67a6
1 7e 8 9dd4e461268c8034f5c8564e155c67a6 9dd4e461268c8034f5c8564e155c67a6 9dd4e461268c8034f5c8564e155c67a6
1 7e 0 4c761f170e016836ff84498202b99827 12854f5516ce8d7e9e3c32871869719b 4c761f170e016836ff84498202b99827
1 2f 0 6666cd76f96956469e7be39d750cc7d9 50b378a1674796e556f9be0c0afdf28d 50b378a1674796e556f9be0c0afdf28d
1 2f 7 9dd4e461268c8034f5c8564e155c67a6 9dd4e461268c8034f5c8564e155c67a6 9dd4e461268c8034f5c8564e155c67a6
1 2f 8 9dd4e461268c8034f5c8564e155c67a6 9dd4e461268c8034f5c8564e155c67a6 9dd4e461268c8034f5c8564e155c67a6
1 2f 0 6666cd76f96956469e7be39d750cc7d9 50b378a1674796e556f9be0c0afdf28d 50b378a1674796e556f9be0c0afdf28d

Warning: Only the first byte will be assigned to the string offset in Standard input code on line 7
1 c3a9 0 d78276f56f8ec8d4f8cca375e4534366 6312e29d1022c2f851429efaed5ae208 6312e29d1022c2f851429efaed5ae208
1 c3a9 7 9dd4e461268c8034f5c8564e155c67a6 9dd4e461268c8034f5c8564e155c67a6 9dd4e461268c8034f5c8564e155c67a6
1 c3a9 8 9dd4e461268c8034f5c8564e155c67a6 9dd4e461268c8034f5c8564e155c67a6 9dd4e461268c8034f5c8564e155c67a6

Warning: Only the first byte will be assigned to the string offset in Standard input code on line 7
1 c3a9 0 d78276f56f8ec8d4f8cca375e4534366 6312e29d1022c2f851429efaed5ae208 6312e29d1022c2f851429efaed5ae208
1 2b 0 26b17225b626fb9238849fd60eabdf60 dda9ba82b6526195897415f1c3a83997 dda9ba82b6526195897415f1c3a83997
1 2b 7 9dd4e461268c8034f5c8564e155c67a6 9dd4e461268c8034f5c8564e155c67a6 9dd4e461268c8034f5c8564e155c67a6
1 2b 8 9dd4e461268c8034f5c8564e155c67a6 9dd4e461268c8034f5c8564e155c67a6 9dd4e461268c8034f5c8564e155c67a6
1 2b 0 26b17225b626fb9238849fd60eabdf60 dda9ba82b6526195897415f1c3a83997 dda9ba82b6526195897415f1c3a83997
1 25 0 0bcef9c45bd8a48eda1b26eb0c61c869 92fac240ccde61f2d6ec0809f0540778 92fac240ccde61f2d6ec0809f0540778
1 25 7 9dd4e461268c8034f5c8564e155c67a6 9dd4e461268c8034f5c8564e155c67a6 9dd4e461268c8034f5c8564e155c67a6
1 25 8 9dd4e461268c8034f5c8564e155c67a6 9dd4e461268c8034f5c8564e155c67a6 9dd4e461268c8034f5c8564e155c67a6
1 25 0 0bcef9c45bd8a48eda1b26eb0c61c869 92fac240ccde61f2d6ec0809f0540778 92fac240ccde61f2d6ec0809f0540778
1 2d 0 336d5ebc5436534e61d16e63ddfca327 336d5ebc5436534e61d16e63ddfca327 336d5ebc5436534e61d16e63ddfca327
1 2d 7 9dd4e461268c8034f5c8564e155c67a6 9dd4e461268c8034f5c8564e155c67a6 9dd4e461268c8034f5c8564e155c67a6
1 2d 8 9dd4e461268c8034f5c8564e155c67a6 9dd4e461268c8034f5c8564e155c67a6 9dd4e461268c8034f5c8564e155c67a6
1 2d 0 336d5ebc5436534e61d16e63ddfca327 336d5ebc5436534e61d16e63ddfca327 336d5ebc5436534e61d16e63ddfca327
1 5f 0 b14a7b8059d9c055954c92674ce60032 b14a7b8059d9c055954c92674ce60032 b14a7b8059d9c055954c92674ce60032
1 5f 7 9dd4e461268c8034f5c8564e155c67a6 9dd4e461268c8034f5c8564e155c67a6 9dd4e461268c8034f5c8564e155c67a6
1 5f 8 9dd4e461268c8034f5c8564e155c67a6 9dd4e461268c8034f5c8564e155c67a6 9dd4e461268c8034f5c8564e155c67a6
1 5f 0 b14a7b8059d9c055954c92674ce60032 b14a7b8059d9c055954c92674ce60032 b14a7b8059d9c055954c92674ce60032
1 2e 0 5058f1af8388633f609cadb75a75dc9d 5058f1af8388633f609cadb75a75dc9d 5058f1af8388633f609cadb75a75dc9d
1 2e 7 9dd4e461268c8034f5c8564e155c67a6 9dd4e461268c8034f5c8564e155c67a6 9dd4e461268c8034f5c8564e155c67a6
1 2e 8 9dd4e461268c8034f5c8564e155c67a6 9dd4e461268c8034f5c8564e155c67a6 9dd4e461268c8034f5c8564e155c67a6
1 2e 0 5058f1af8388633f609cadb75a75dc9d 5058f1af8388633f609cadb75a75dc9d 5058f1af8388633f609cadb75a75dc9d
1 0a 0 68b329da9893e34099c7d8ad5cb9c940 97e52a942787ade57f8ed810a4ad91c0 97e52a942787ade57f8ed810a4ad91c0
1 0a 7 9dd4e461268c8034f5c8564e155c67a6 9dd4e461268c8034f5c8564e155c67a6 9dd4e461268c8034f5c8564e155c67a6
1 0a 8 9dd4e461268c8034f5c8564e155c67a6 9dd4e461268c8034f5c8564e155c67a6 9dd4e461268c8034f5c8564e155c67a6
1 0a 0 68b329da9893e34099c7d8ad5cb9c940 97e52a942787ade57f8ed810a4ad91c0 97e52a942787ade57f8ed810a4ad91c0
7 61 0 735fc44380500be406fc896432b4673d 735fc44380500be406fc896432b4673d 735fc44380500be406fc896432b4673d
7 61 7 04adb4e2f055c978c9bb101ee1bc5cd4 04adb4e2f055c978c9bb101ee1bc5cd4 04adb4e2f055c978c9bb101ee1bc5cd4
7 61 8 04adb4e2f055c978c9bb101ee1bc5cd4 04adb4e2f055c978c9bb101ee1bc5cd4 04adb4e2f055c978c9bb101ee1bc5cd4
7 61 6 96f52b09fb8f9d019e05e82f1987b297 96f52b09fb8f9d019e05e82f1987b297 96f52b09fb8f9d019e05e82f1987b297
7 27 0 eedb9b0fb24d39add8f193099a6552d3 3b1b5e7a9fe1b5ae59d75f7b1608c596 3b1b5e7a9fe1b5ae59d75f7b1608c596
7 27 7 04adb4e2f055c978c9bb101ee1bc5cd4 04adb4e2f055c978c9bb101ee1bc5cd4 04adb4e2f055c978c9bb101ee1bc5cd4
7 27 8 04adb4e2f055c978c9bb101ee1bc5cd4 04adb4e2f055c978c9bb101ee1bc5cd4 04adb4e2f055c978c9bb101ee1bc5cd4
7 27 6 4045183094f40627406469e8e000146f 59f7d95204c3bec0afc88cdf59ab46b0 59f7d95204c3bec0afc88cdf59ab46b0
7 22 0 4165a449f0a7538b2d53ddf96285368a 0077b28c66f72f0ebfbf1e7f2564aab3 0077b28c66f72f0ebfbf1e7f2564aab3
7 22 7 04adb4e2f055c978c9bb101ee1bc5cd4 04adb4e2f055c978c9bb101ee1bc5cd4 04adb4e2f055c978c9bb101ee1bc5cd4
7 22 8 04adb4e2f055c978c9bb101ee1bc5cd4 04adb4e2f055c978c9bb101ee1bc5cd4 04adb4e2f055c978c9bb101ee1bc5cd4
7 22 6 952847ba1c5e70532891cd0c19048dc2 01a5aaa2e44138a23b7cf221d11baf60 01a5aaa2e44138a23b7cf221d11baf60
7 5c 0 4a62818449dfb27c13bc5807f74a5b6b d581debf489d1581b4bbd5bea81eb6f9 d581debf489d1581b4bbd5bea81eb6f9
7 5c 7 04adb4e2f055c978c9bb101ee1bc5cd4 04adb4e2f055c978c9bb101ee1bc5cd4 04adb4e2f055c978c9bb101ee1bc5cd4
7 5c 8 04adb4e2f055c978c9bb101ee1bc5cd4 04adb4e2f055c978c9bb101ee1bc5cd4 04adb4e2f055c978c9bb101ee1bc5cd4
7 5c 6 9bf97e5740edf296176a5216db8b5bdd ec0065779de02473c4cb6edb903af57f ec0065779de02473c4cb6edb903af57f
7 00 0 5115d03b485fdecac502da2497badddf af169dcd31b26b7c3777ded8798b2d5f af169dcd31b26b7c3777ded8798b2d5f
7 00 7 04adb4e2f055c978c9bb101ee1bc5cd4 04adb4e2f055c978c9bb101ee1bc5cd4 04adb4e2f055c978c9bb101ee1bc5cd4
7 00 8 04adb4e2f055c978c9bb101ee1bc5cd4 04adb4e2f055c978c9bb101ee1bc5cd4 04adb4e2f055c978c9bb101ee1bc5cd4
7 00 6 f56e65172dee73c9a5147a25ac6c4a72 3d364d4d4446875b2b4e8d056fcb6c20 3d364d4d4446875b2b4e8d056fcb6c20
7 20 0 2e254b9bf7e069df5eedc0738f690ecb d7901701be525fe8c4b3bdbc7594445b 2b632641753b292e1cb86f717c35c404
7 20 7 04adb4e2f055c978c9bb101ee1bc5cd4 04adb4e2f055c978c9bb101ee1bc5cd4 04adb4e2f055c978c9bb101ee1bc5cd4
7 20 8 04adb4e2f055c978c9bb101ee1bc5cd4 04adb4e2f055c978c9bb101ee1bc5cd4 04adb4e2f055c978c9bb101ee1bc5cd4
7 20 6 914001a7205d697c24efd2f604176c5f 681bd5bdd164d0d5723ead7fae979f2a 7e0fdadea10acca4c2f02d3f766de4a9
7 7e 0 dbcd473609dad469a4f63dbea48c715d 6a0b057cbe72b93db6c68fc3131a145f dbcd473609dad469a4f63dbea48c715d
7 7e 7 04adb4e2f055c978c9bb101ee1bc5cd4 04adb4e2f055c978c9bb101ee1bc5cd4 04adb4e2f055c978c9bb101ee1bc5cd4
7 7e 8 04adb4e2f055c978c9bb101ee1bc5cd4 04adb4e2f055c978c9bb101ee1bc5cd4 04adb4e2f055c978c9bb101ee1bc5cd4
7 7e 6 7bc55956d991e3c4f820753360fd9316 83756b0d0ee6092a3e469343ff09e739 7bc55956d991e3c4f820753360fd9316
7 2f 0 f0b1f6777365d1320fd7d5029102109b 5a2c4171014c4014ac9dd5471c18be7f 5a2c4171014c4014ac9dd5471c18be7f
7 2f 7 04adb4e2f055c978c9bb101ee1bc5cd4 04adb4e2f055c978c9bb101ee1bc5cd4 04adb4e2f055c978c9bb101ee1bc5cd4
7 2f 8 04adb4e2f055c978c9bb101ee1bc5cd4 04adb4e2f055c978c9bb101ee1bc5cd4 04adb4e2f055c978c9bb101ee1bc5cd4
7 2f 6 0d3b69f72e71c68b42483997cedfbd5f aad5a4d9acee894642b8d267d86b1272 aad5a4d9acee894642b8d267d86b1272

Warning: Only the first byte will be assigned to the string offset in Standard input code on line 7
7 c3a9 0 c483ebd5241ca27cd7c256dc629c268e 082c0b9b05c3a83e562f7e5dd9d11710 082c0b9b05c3a83e562f7e5dd9d11710
7 c3a9 7 04adb4e2f055c978c9bb101ee1bc5cd4 04adb4e2f055c978c9bb101ee1bc5cd4 04adb4e2f055c978c9bb101ee1bc5cd4
7 c3a9 8 04adb4e2f055c978c9bb101ee1bc5cd4 04adb4e2f055c978c9bb101ee1bc5cd4 04adb4e2f055c978c9bb101ee1bc5cd4

Warning: Only the first byte will be assigned to the string offset in Standard input code on line 7
7 c3a9 6 c9f3a94e70e168aaf7eabf3848f009ff ba1d58c8c7341b29eaffcf95d97a061c ba1d58c8c7341b29eaffcf95d97a061c
7 2b 0 d7901701be525fe8c4b3bdbc7594445b a2617cf4b60b02b54b526fb27f60c94e a2617cf4b60b02b54b526fb27f60c94e
7 2b 7 04adb4e2f055c978c9bb101ee1bc5cd4 04adb4e2f055c978c9bb101ee1bc5cd4 04adb4e2f055c978c9bb101ee1bc5cd4
7 2b 8 04adb4e2f055c978c9bb101ee1bc5cd4 04adb4e2f055c978c9bb101ee1bc5cd4 04adb4e2f055c978c9bb101ee1bc5cd4
7 2b 6 681bd5bdd164d0d5723ead7fae979f2a 328c7b744619ae90991dba40dc736be0 328c7b744619ae90991dba40dc736be0
7 25 0 a90b3733b8f323fe4725cef3b1899458 2220551555358ee0b2ee7fb02c3f5498 2220551555358ee0b2ee7fb02c3f5498
7 25 7 04adb4e2f055c978c9bb101ee1bc5cd4 04adb4e2f055c978c9bb101ee1bc5cd4 04adb4e2f055c978c9bb101ee1bc5cd4
7 25 8 04adb4e2f055c978c9bb101ee1bc5cd4 04adb4e2f055c978c9bb101ee1bc5cd4 04adb4e2f055c978c9bb101ee1bc5cd4
7 25 6 8295b289bf2cf84ecc53262c6d4681f9 8b4a1a31e16decd50328e32774455f73 8b4a1a31e16decd50328e32774455f73
7 2d 0 1435c9552a47e81f99ff225755b8aba5 1435c9552a47e81f99ff225755b8aba5 1435c9552a47e81f99ff225755b8aba5
7 2d 7 04adb4e2f055c978c9bb101ee1bc5cd4 04adb4e2f055c978c9bb101ee1bc5cd4 04adb4e2f055c978c9bb101ee1bc5cd4
7 2d 8 04adb4e2f055c978c9bb101ee1bc5cd4 04adb4e2f055c978c9bb101ee1bc5cd4 04adb4e2f055c978c9bb101ee1bc5cd4
7 2d 6 bfd8ef9755a55b408624890578cda3b3 bfd8ef9755a55b408624890578cda3b3 bfd8ef9755a55b408624890578cda3b3
7 5f 0 293a31d1054b40705f422a2d152f5f7e 293a31d1054b40705f422a2d152f5f7e 293a31d1054b40705f422a2d152f5f7e
7 5f 7 04adb4e2f055c978c9bb101ee1bc5cd4 04adb4e2f055c978c9bb101ee1bc5cd4 04adb4e2f055c978c9bb101ee1bc5cd4
7 5f 8 04adb4e2f055c978c9bb101ee1bc5cd4 04adb4e2f055c978c9bb101ee1bc5cd4 04adb4e2f055c978c9bb101ee1bc5cd4
7 5f 6 df18b5bfcbf695efc36486d5bab2ce1a df18b5bfcbf695efc36486d5bab2ce1a df18b5bfcbf695efc36486d5bab2ce1a
7 2e 0 d10f3db4bb901b015babab73a87229ef d10f3db4bb901b015babab73a87229ef d10f3db4bb901b015babab73a87229ef
7 2e 7 04adb4e2f055c978c9bb101ee1bc5cd4 04adb4e2f055c978c9bb101ee1bc5cd4 04adb4e2f055c978c9bb101ee1bc5cd4
7 2e 8 04adb4e2f055c978c9bb101ee1bc5cd4 04adb4e2f055c978c9bb101ee1bc5cd4 04adb4e2f055c978c9bb101ee1bc5cd4
7 2e 6 518b0d38ce9d0add6cd038dce3fa9b74 518b0d38ce9d0add6cd038dce3fa9b74 518b0d38ce9d0add6cd038dce3fa9b74
7 0a 0 e9d92ee906222952fce559666d3f37e9 9814ef4373e3255706021fd4bda81ad8 9814ef4373e3255706021fd4bda81ad8
7 0a 7 04adb4e2f055c978c9bb101ee1bc5cd4 04adb4e2f055c978c9bb101ee1bc5cd4 04adb4e2f055c978c9bb101ee1bc5cd4
7 0a 8 04adb4e2f055c978c9bb101ee1bc5cd4 04adb4e2f055c978c9bb101ee1bc5cd4 04adb4e2f055c978c9bb101ee1bc5cd4
7 0a 6 0a9082478b1a1466f6e56fd5e48db8c4 ed78cca6e07310bdb26384f1564b13b6 ed78cca6e07310bdb26384f1564b13b6
8 61 0 5e4019c59a8985ecfb6b076fea97a0ae 5e4019c59a8985ecfb6b076fea97a0ae 5e4019c59a8985ecfb6b076fea97a0ae
8 61 7 2813d071566e76d8f52c0a7dea138afd 2813d071566e76d8f52c0a7dea138afd 2813d071566e76d8f52c0a7dea138afd
8 61 8 0b0cfc07fca81c956ab9181d8576f4a8 0b0cfc07fca81c956ab9181d8576f4a8 0b0cfc07fca81c956ab9181d8576f4a8
8 61 7 2813d071566e76d8f52c0a7dea138afd 2813d071566e76d8f52c0a7dea138afd 2813d071566e76d8f52c0a7dea138afd
8 27 0 da80c5fa86fa64ea8253daaddb3d8028 7cc48f6bb458036cb4b2f46b14cedafe 7cc48f6bb458036cb4b2f46b14cedafe
8 27 7 960ba975247eaebf9ed743d8ce3cdea0 81b035240868d2f8fd09079f5667e0b0 81b035240868d2f8fd09079f5667e0b0
8 27 8 0b0cfc07fca81c956ab9181d8576f4a8 0b0cfc07fca81c956ab9181d8576f4a8 0b0cfc07fca81c956ab9181d8576f4a8
8 27 7 960ba975247eaebf9ed743d8ce3cdea0 81b035240868d2f8fd09079f5667e0b0 81b035240868d2f8fd09079f5667e0b0
8 22 0 676992329dde076f7fac3d61374cf583 a0bac2d0d69c3165b3638cd015c53d8e a0bac2d0d69c3165b3638cd015c53d8e
8 22 7 5ce4fbba6b68ba3aa672b1d8969975c1 6fe686d25ffc38c5c851a5cc079c0984 6fe686d25ffc38c5c851a5cc079c0984
8 22 8 0b0cfc07fca81c956ab9181d8576f4a8 0b0cfc07fca81c956ab9181d8576f4a8 0b0cfc07fca81c956ab9181d8576f4a8
8 22 7 5ce4fbba6b68ba3aa672b1d8969975c1 6fe686d25ffc38c5c851a5cc079c0984 6fe686d25ffc38c5c851a5cc079c0984
8 5c 0 d83af863cac39330f6408fbf901b88e1 2be4326c9e180e04bae3a0b4f3f8ab32 2be4326c9e180e04bae3a0b4f3f8ab32
8 5c 7 fe0c85bcde2a482fdd110cbb4a8d1448 3d53e4d09185eba2f76081f262174db1 3d53e4d09185eba2f76081f262174db1
8 5c 8 0b0cfc07fca81c956ab9181d8576f4a8 0b0cfc07fca81c956ab9181d8576f4a8 0b0cfc07fca81c956ab9181d8576f4a8
8 5c 7 fe0c85bcde2a482fdd110cbb4a8d1448 3d53e4d09185eba2f76081f262174db1 3d53e4d09185eba2f76081f262174db1
8 00 0 3de302330d3b8d1bbe91779c75a4798e 4d3fae1a48de58d52de38ea6b8c6a95e 4d3fae1a48de58d52de38ea6b8c6a95e
8 00 7 9e8a623634a84d79379dbe8531c4ca63 560d0b959bc1da6b482db1931fd97df2 560d0b959bc1da6b482db1931fd97df2
8 00 8 0b0cfc07fca81c956ab9181d8576f4a8 0b0cfc07fca81c956ab9181d8576f4a8 0b0cfc07fca81c956ab9181d8576f4a8
8 00 7 9e8a623634a84d79379dbe8531c4ca63 560d0b959bc1da6b482db1931fd97df2 560d0b959bc1da6b482db1931fd97df2
8 20 0 ef9a1bd82aaa38288b17fa30c7b470ce c5ee520346bb92b372f16a3386b420b0 56cf9c4991a3c5ba5f2463067f09d5a2
8 20 7 0e2dd6eea4c262eb99e275f0e1bc87b3 60109026091137b4efa43e169dc31987 f374aaaa869f29a94a8c6314d981fcef
8 20 8 0b0cfc07fca81c956ab9181d8576f4a8 0b0cfc07fca81c956ab9181d8576f4a8 0b0cfc07fca81c956ab9181d8576f4a8
8 20 7 0e2dd6eea4c262eb99e275f0e1bc87b3 60109026091137b4efa43e169dc31987 f374aaaa869f29a94a8c6314d981fcef
8 7e 0 5c4f6afc79704df45278fba8a837f7a0 3c5445072f8b428610818b22511dcc52 5c4f6afc79704df45278fba8a837f7a0
8 7e 7 f27c61ebca01df6366067788b302d968 d19c0be96b8a82602323966dc287546a f27c61ebca01df6366067788b302d968
8 7e 8 0b0cfc07fca81c956ab9181d8576f4a8 0b0cfc07fca81c956ab9181d8576f4a8 0b0cfc07fca81c956ab9181d8576f4a8
8 7e 7 f27c61ebca01df6366067788b302d968 d19c0be96b8a82602323966dc287546a f27c61ebca01df6366067788b302d968
8 2f 0 9e12b660cba7c9f9aa41823cc5157fd0 a554a4ef0d2119ed68eaa04c0d62ebda a554a4ef0d2119ed68eaa04c0d62ebda
8 2f 7 f05ea88f21c880e18ed66cc60472d9ba 2a8d5b895ea7949c84554b9d81fab2f7 2a8d5b895ea7949c84554b9d81fab2f7
8 2f 8 0b0cfc07fca81c956ab9181d8576f4a8 0b0cfc07fca81c956ab9181d8576f4a8 0b0cfc07fca81c956ab9181d8576f4a8
8 2f 7 f05ea88f21c880e18ed66cc60472d9ba 2a8d5b895ea7949c84554b9d81fab2f7 2a8d5b895ea7949c84554b9d81fab2f7

Warning: Only the first byte will be assigned to the string offset in Standard input code on line 7
8 c3a9 0 3c1e339263fa41d1d295c3d74e03dc9d 54c5b2f487a3f52a08b35b6cb0b11f23 54c5b2f487a3f52a08b35b6cb0b11f23

Warning: Only the first byte will be assigned to the string offset in Standard input code on line 7
8 c3a9 7 37b4e24c48b29d8a87eb8c569f4c15c4 9adc22a12f94fe161b0eda4de8e628fe 9adc22a12f94fe161b0eda4de8e628fe
8 c3a9 8 0b0cfc07fca81c956ab9181d8576f4a8 0b0cfc07fca81c956ab9181d8576f4a8 0b0cfc07fca81c956ab9181d8576f4a8

Warning: Only the first byte will be assigned to the string offset in Standard input code on line 7
8 c3a9 7 37b4e24c48b29d8a87eb8c569f4c15c4 9adc22a12f94fe161b0eda4de8e628fe 9adc22a12f94fe161b0eda4de8e628fe
8 2b 0 c5ee520346bb92b372f16a3386b420b0 ca548a76c7bf5a032733e871bab5b522 ca548a76c7bf5a032733e871bab5b522
8 2b 7 60109026091137b4efa43e169dc31987 84e1d74db1811d48b8d714ef2a9cd5f3 84e1d74db1811d48b8d714ef2a9cd5f3
8 2b 8 0b0cfc07fca81c956ab9181d8576f4a8 0b0cfc07fca81c956ab9181d8576f4a8 0b0cfc07fca81c956ab9181d8576f4a8
8 2b 7 60109026091137b4efa43e169dc31987 84e1d74db1811d48b8d714ef2a9cd5f3 84e1d74db1811d48b8d714ef2a9cd5f3
8 25 0 75fc506039358ee8a27bedbbae48e56b 9c365cc46d9f18c5097b695f9f02060c 9c365cc46d9f18c5097b695f9f02060c
8 25 7 42cd12e3c73ed814532e3de0c6076129 c7821ee0cf2647a0398cca15759cef5d c7821ee0cf2647a0398cca15759cef5d
8 25 8 0b0cfc07fca81c956ab9181d8576f4a8 0b0cfc07fca81c956ab9181d8576f4a8 0b0cfc07fca81c956ab9181d8576f4a8
8 25 7 42cd12e3c73ed814532e3de0c6076129 c7821ee0cf2647a0398cca15759cef5d c7821ee0cf2647a0398cca15759cef5d
8 2d 0 6b2797506632b8714a53691b97093261 6b2797506632b8714a53691b97093261 6b2797506632b8714a53691b97093261
8 2d 7 8112b4e58d4470c3cb09a571166f4dbb 8112b4e58d4470c3cb09a571166f4dbb 8112b4e58d4470c3cb09a571166f4dbb
8 2d 8 0b0cfc07fca81c956ab9181d8576f4a8 0b0cfc07fca81c956ab9181d8576f4a8 0b0cfc07fca81c956ab9181d8576f4a8
8 2d 7 8112b4e58d4470c3cb09a571166f4dbb 8112b4e58d4470c3cb09a571166f4dbb 8112b4e58d4470c3cb09a571166f4dbb
8 5f 0 856a71db49c96de9b4ffc0445d0bcd6f 856a71db49c96de9b4ffc0445d0bcd6f 856a71db49c96de9b4ffc0445d0bcd6f
8 5f 7 ad7d1a403b6cf3b00bf388c4e089a58e ad7d1a403b6cf3b00bf388c4e089a58e ad7d1a403b6cf3b00bf388c4e089a58e
8 5f 8 0b0cfc07fca81c956ab9181d8576f4a8 0b0cfc07fca81c956ab9181d8576f4a8 0b0cfc07fca81c956ab9181d8576f4a8
8 5f 7 ad7d1a403b6cf3b00bf388c4e089a58e ad7d1a403b6cf3b00bf388c4e089a58e ad7d1a403b6cf3b00bf388c4e089a58e
8 2e 0 9c5ba51c764e72571d389b40c12b812e 9c5ba51c764e72571d389b40c12b812e 9c5ba51c764e72571d389b40c12b812e
8 2e 7 d403f94c86a7c727bf87c2a773875522 d403f94c86a7c727bf87c2a773875522 d403f94c86a7c727bf87c2a773875522
8 2e 8 0b0cfc07fca81c956ab9181d8576f4a8 0b0cfc07fca81c956ab9181d8576f4a8 0b0cfc07fca81c956ab9181d8576f4a8
8 2e 7 d403f94c86a7c727bf87c2a773875522 d403f94c86a7c727bf87c2a773875522 d403f94c86a7c727bf87c2a773875522
8 0a 0 100499bc296f707ebb12fd74cbc806c2 8c6af9de748cf3123408317850fe8d82 8c6af9de748cf3123408317850fe8d82
8 0a 7 3d1580923cfb2701b19875abc1024fc3 820276037b3379f8021abe2990d2283e 820276037b3379f8021abe2990d2283e
8 0a 8 0b0cfc07fca81c956ab9181d8576f4a8 0b0cfc07fca81c956ab9181d8576f4a8 0b0cfc07fca81c956ab9181d8576f4a8
8 0a 7 3d1580923cfb2701b19875abc1024fc3 820276037b3379f8021abe2990d2283e 820276037b3379f8021abe2990d2283e
9 61 0 9ec40a1fdbf2883c138ec8790497258c 9ec40a1fdbf2883c138ec8790497258c 9ec40a1fdbf2883c138ec8790497258c
9 61 7 fc3bbc2e81a0ed03152b3c6248e1ea50 fc3bbc2e81a0ed03152b3c6248e1ea50 fc3bbc2e81a0ed03152b3c6248e1ea50
9 61 8 3e468f7ed65213b49afe996155a302b1 3e468f7ed65213b49afe996155a302b1 3e468f7ed65213b49afe996155a302b1
9 61 8 3e468f7ed65213b49afe996155a302b1 3e468f7ed65213b49afe996155a302b1 3e468f7ed65213b49afe996155a302b1
9 27 0 1a8c1fdccde5f141bba2ddc34670b06d ae064dbcb5327e4ff9c555a4afba15b9 ae064dbcb5327e4ff9c555a4afba15b9
9 27 7 acf930a27e6b2796f4d10fa95688373f 9edc228373e0d22d6f9f9f651f568120 9edc228373e0d22d6f9f9f651f568120
9 27 8 54afc4c128f04cd8baebd6a0a0155852 341c0ed81ca923e98fee4ea80bed258d 341c0ed81ca923e98fee4ea80bed258d
9 27 8 54afc4c128f04cd8baebd6a0a0155852 341c0ed81ca923e98fee4ea80bed258d 341c0ed81ca923e98fee4ea80bed258d
9 22 0 e41de8c056ed904b6179601665f4a1cd 6d935f04aea8996962e06d2a46aba741 6d935f04aea8996962e06d2a46aba741
9 22 7 05986ff53627e9e368552633fe901d44 b5b02550d5dcd0df6d7fb3e0961f3cf5 b5b02550d5dcd0df6d7fb3e0961f3cf5
9 22 8 c3c11f59592f741016e11500ea970305 4dfc88fa59246956dc0bda7ce63aaebc 4dfc88fa59246956dc0bda7ce63aaebc
9 22 8 c3c11f59592f741016e11500ea970305 4dfc88fa59246956dc0bda7ce63aaebc 4dfc88fa59246956dc0bda7ce63aaebc
9 5c 0 3a9682e75a760f2cfa664b24f9a339a1 840e3c406318de9c7514f54fe2867011 840e3c406318de9c7514f54fe2867011
9 5c 7 7f0835da896caddabc35cbab33228b0d d712b835894eea25cccf60193094074a d712b835894eea25cccf60193094074a
9 5c 8 b43091f213c29bfa1e9a3017f4be444c 9b2adba61d4f1499636e50cb7a00314c 9b2adba61d4f1499636e50cb7a00314c
9 5c 8 b43091f213c29bfa1e9a3017f4be444c 9b2adba61d4f1499636e50cb7a00314c 9b2adba61d4f1499636e50cb7a00314c
9 00 0 dfd93836a76cc54698a742cf4378a209 fead7de54cdfcece144bf8cf27523b78 fead7de54cdfcece144bf8cf27523b78
9 00 7 b191344b086fd3261ace24cc3c2e68c6 e57fc1ae14a16c15b7987646f182a684 e57fc1ae14a16c15b7987646f182a684
9 00 8 edfed122938fac801b2c981c196a8188 2a30022101c391d2bc651ebd7419551e 2a30022101c391d2bc651ebd7419551e
9 00 8 edfed122938fac801b2c981c196a8188 2a30022101c391d2bc651ebd7419551e 2a30022101c391d2bc651ebd7419551e
9 20 0 97090bae62dbd6acc0419a2e24294db6 afad28240b862983de7d2519ce3f2af0 1a8563829398df415d88cfaca4b02c40
9 20 7 742cbf9f0532ee855e6c389edaae8ccc e7f182d90c913eed990834b617b91134 2a5c73b04e5091a4c2de459215d8bc40
9 20 8 c97a10234ffc7e8e183b71f2ecc87aa9 286dc6330fba9bd4c2cb1ef82a864afe 384d9250ea2c88868f6cf27f80ac74e0
9 20 8 c97a10234ffc7e8e183b71f2ecc87aa9 286dc6330fba9bd4c2cb1ef82a864afe 384d9250ea2c88868f6cf27f80ac74e0
9 7e 0 2db980bdbfe92acbf6db1e43157d67a8 8c323cae68df8750a575bec3acae0994 2db980bdbfe92acbf6db1e43157d67a8
9 7e 7 f1ddd5cd674d95dd8525f7538cbf7f9f ff566c28247c75a87a52d9303b473cbb f1ddd5cd674d95dd8525f7538cbf7f9f
9 7e 8 88bf35a16282477f8a65609841d3b17e c1697db205da5a8b707de4f9a405925e 88bf35a16282477f8a65609841d3b17e
9 7e 8 88bf35a16282477f8a65609841d3b17e c1697db205da5a8b707de4f9a405925e 88bf35a16282477f8a65609841d3b17e
9 2f 0 25579f3d5a281729b67067ec2e26c78b 64146e2b235151bb531977e0740b1853 64146e2b235151bb531977e0740b1853
9 2f 7 42d4e149a179c4affc199c636690817e c5b08f0689cdaed6e97fba15fd62ab06 c5b08f0689cdaed6e97fba15fd62ab06
9 2f 8 bce3d4a4230346cc66e64b7771bb98cc aec5fc56dac06c9107dcf61b48ab2e8f aec5fc56dac06c9107dcf61b48ab2e8f
9 2f 8 bce3d4a4230346cc66e64b7771bb98cc aec5fc56dac06c9107dcf61b48ab2e8f aec5fc56dac06c9107dcf61b48ab2e8f

Warning: Only the first byte will be assigned to the string offset in Standard input code on line 7
9 c3a9 0 25a523d37d92c659a7fab45f630f5761 7d90fe3b1d3e76880bc2575cd4a4d1c9 7d90fe3b1d3e76880bc2575cd4a4d1c9

Warning: Only the first byte will be assigned to the string offset in Standard input code on line 7
9 c3a9 7 dd01b7ebe36ebf4eafa0264c2f13d8dc bbcab74d2e01cfeb2d1cae741760fa2c bbcab74d2e01cfeb2d1cae741760fa2c

Warning: Only the first byte will be assigned to the string offset in Standard input code on line 7
9 c3a9 8 4dad1144066d2c40c85b60f5fc4bd713 c769d212b6da83f070f35d4dd7e034b5 c769d212b6da83f070f35d4dd7e034b5

Warning: Only the first byte will be assigned to the string offset in Standard input code on line 7
9 c3a9 8 4dad1144066d2c40c85b60f5fc4bd713 c769d212b6da83f070f35d4dd7e034b5 c769d212b6da83f070f35d4dd7e034b5
9 2b 0 afad28240b862983de7d2519ce3f2af0 98f76a44eb31663d1f25ad7fd3bbb749 98f76a44eb31663d1f25ad7fd3bbb749
9 2b 7 e7f182d90c913eed990834b617b91134 08a2fc2d57d006ba261bb94480e10642 08a2fc2d57d006ba261bb94480e10642
9 2b 8 286dc6330fba9bd4c2cb1ef82a864afe 0978c92ab6558bdc80baf80a74102c51 0978c92ab6558bdc80baf80a74102c51
9 2b 8 286dc6330fba9bd4c2cb1ef82a864afe 0978c92ab6558bdc80baf80a74102c51 0978c92ab6558bdc80baf80a74102c51
9 25 0 7f42df4547b9275298dca54039960f5f af04890c1df72183d53e4dc9d20c996b af04890c1df72183d53e4dc9d20c996b
9 25 7 7996cc4fb01c7aa22e6397c64269f638 1da0a82d495f568f783b081a21be186c 1da0a82d495f568f783b081a21be186c
9 25 8 9675b82567cf2c16be3a177fd1b96fbe ff3fc5aebde14d4e9c56754c384a5fbc ff3fc5aebde14d4e9c56754c384a5fbc
9 25 8 9675b82567cf2c16be3a177fd1b96fbe ff3fc5aebde14d4e9c56754c384a5fbc ff3fc5aebde14d4e9c56754c384a5fbc
9 2d 0 ce6ffb0c3d1fa825e8e3545b73109990 ce6ffb0c3d1fa825e8e3545b73109990 ce6ffb0c3d1fa825e8e3545b73109990
9 2d 7 028ec89a9dec83aa07dca2b21dc5d5f4 028ec89a9dec83aa07dca2b21dc5d5f4 028ec89a9dec83aa07dca2b21dc5d5f4
9 2d 8 b96cfcf5caff221046f153bb04705bcd b96cfcf5caff221046f153bb04705bcd b96cfcf5caff221046f153bb04705bcd
9 2d 8 b96cfcf5caff221046f153bb04705bcd b96cfcf5caff221046f153bb04705bcd b96cfcf5caff221046f153bb04705bcd
9 5f 0 dc4f4b13bd19883770f159e9832057a7 dc4f4b13bd19883770f159e9832057a7 dc4f4b13bd19883770f159e9832057a7
9 5f 7 4aa97d15aff919833924f0b7edb19c14 4aa97d15aff919833924f0b7edb19c14 4aa97d15aff919833924f0b7edb19c14
9 5f 8 f47440b831e4d3c63e2caddac9ee38b2 f47440b831e4d3c63e2caddac9ee38b2 f47440b831e4d3c63e2caddac9ee38b2
9 5f 8 f47440b831e4d3c63e2caddac9ee38b2 f47440b831e4d3c63e2caddac9ee38b2 f47440b831e4d3c63e2caddac9ee38b2
9 2e 0 807721230504f8ad8c799a56e2156b96 807721230504f8ad8c799a56e2156b96 807721230504f8ad8c799a56e2156b96
9 2e 7 2694a94d4fbd4b895c3a562e1282a140 2694a94d4fbd4b895c3a562e1282a140 2694a94d4fbd4b895c3a562e1282a140
9 2e 8 b0d928a4f87e8d4e6925411da24ff3d7 b0d928a4f87e8d4e6925411da24ff3d7 b0d928a4f87e8d4e6925411da24ff3d7
9 2e 8 b0d928a4f87e8d4e6925411da24ff3d7 b0d928a4f87e8d4e6925411da24ff3d7 b0d928a4f87e8d4e6925411da24ff3d7
9 0a 0 802656fc749afbda220c11e783900ab0 4bb4c640ad7560eb09c13aa6546f4bcd 4bb4c640ad7560eb09c13aa6546f4bcd
9 0a 7 532c3454ae48acb56948a9b0f12ecf11 b036546643d688136e789efa90a1f1c3 b036546643d688136e789efa90a1f1c3
9 0a 8 506c9a0ff25087c9152d33e91f50c800 154e6bcb9a1dde0c2150beaca52a1007 154e6bcb9a1dde0c2150beaca52a1007
9 0a 8 506c9a0ff25087c9152d33e91f50c800 154e6bcb9a1dde0c2150beaca52a1007 154e6bcb9a1dde0c2150beaca52a1007
16 61 0 e5b47aa4a78fccb139e5c9848ff568ab e5b47aa4a78fccb139e5c9848ff568ab e5b47aa4a78fccb139e5c9848ff568ab
16 61 7 747a924e0bc8d1880928511baa5fe86e 747a924e0bc8d1880928511baa5fe86e 747a924e0bc8d1880928511baa5fe86e
16 61 8 342751f37942e51a2fcc91a73fdc89d3 342751f37942e51a2fcc91a73fdc89d3 342751f37942e51a2fcc91a73fdc89d3
16 61 15 24f52584cf366a1e13005430c275fc2e 24f52584cf366a1e13005430c275fc2e 24f52584cf366a1e13005430c275fc2e
16 27 0 7e866be3b3b7e1106e2b1586471d5ea3 41b7b901015c26c6484f4dacb79c05f4 41b7b901015c26c6484f4dacb79c05f4
16 27 7 e10012738bc00d5526cd4047335b4880 608da3b7e70bcaf81be3a9e323dbdc4e 608da3b7e70bcaf81be3a9e323dbdc4e
16 27 8 89eb9ceaf31acfd3bac4ee3019014e84 dad2e8dcd4dc90920bcd237d42e9ddd4 dad2e8dcd4dc90920bcd237d42e9ddd4
16 27 15 2c6b814bf809510ea142fc6f6e23e5aa 611d263dc8f16be290ca5cc92fb19d7f 611d263dc8f16be290ca5cc92fb19d7f
16 22 0 7b5d809911ea8d843255ca70535ef8ce b4b7bb7c5a41df3e9bd86b032a7d2c5b b4b7bb7c5a41df3e9bd86b032a7d2c5b
16 22 7 3b25be36185a31b9131547bba25a9538 9ca57afd9117082c7875be5299f01da9 9ca57afd9117082c7875be5299f01da9
16 22 8 e6f7eb940865ac515fbbf3b312dcccdc 4ca005e45b1f80feecf19cb1b7e7f191 4ca005e45b1f80feecf19cb1b7e7f191
16 22 15 a963fe7abf5212cde24903b4126bf91b 06ad8f3752327f3701a9ad1d3fcd0c5b 06ad8f3752327f3701a9ad1d3fcd0c5b
16 5c 0 05e6a86a39b3a718857d4078c4b77e02 d0d1de7c2ddd232b8dfc78afe4e68c8f d0d1de7c2ddd232b8dfc78afe4e68c8f
16 5c 7 d998a5984530372fa09509958eccc9ad 7347babce3a17ae002260dad37b40247 7347babce3a17ae002260dad37b40247
16 5c 8 0a0c7f577a054f042224c7379fecca91 71fb2eab3b52d6b9c5fed4e5a14d4536 71fb2eab3b52d6b9c5fed4e5a14d4536
16 5c 15 21d88fc08d731ab0e8183e42bff85fa1 f6559226d16d3b260ee475ac29d6d1d1 f6559226d16d3b260ee475ac29d6d1d1
16 00 0 ee1aa0b17224439d3460b1830f0337f1 8ef324b5262397f8a09052cadcf7e277 8ef324b5262397f8a09052cadcf7e277
16 00 7 0f315de405a9c7aa7b4c233084e232c7 3e99d4c57be78b6aba913d11584ff27e 3e99d4c57be78b6aba913d11584ff27e
16 00 8 98c9f8b2753287ff64c5542a075e53a8 7e9e00182f067fa05b81a76c1fb0048c 7e9e00182f067fa05b81a76c1fb0048c
16 00 15 2ce2ece96bae8faaaa68c976ca0d0033 327b9cc2e084b0ed6c7e4ab63b0b59d5 327b9cc2e084b0ed6c7e4ab63b0b59d5
16 20 0 5568ce1a9c2f1dfbd353837d18524062 daf5792cb32cde7375daf34921c2ae77 b79fe2389087187d10a2f63b8cf9672a
16 20 7 abe1649a5b4e1bd32c826f275fb582d3 e43180de352fe0d1c02ca3fd7e217d99 3b6226a260c6e46b9c3b0e6b6eddfbd0
16 20 8 efac6e0afbaf0dd178872e943aa1990f d8d8f1b772b666d2d73a3879a40c0841 ced7d3b1da86b87ea979da576e0e9f5a
16 20 15 26aa69aa01208132a0b97a544c1a9758 4412dcca6f05a34fd57d7480c2da8da7 b7047c84dd7d81cf96dd68be4f9abcec
16 7e 0 fc294133ecb97d8512c21d0faaef8bce a65d6a3114079c057be8a07f8119c1d1 fc294133ecb97d8512c21d0faaef8bce
16 7e 7 1c6234e0e91500cf88d1a227e6f660a9 4f63bdbf7f24fe4550347e3f9a2e51f8 1c6234e0e91500cf88d1a227e6f660a9
16 7e 8 25ab34127afdf4cb4c0d583d7e6fb0bb 892cb395f8fce86b10f1a6a5761fc6c8 25ab34127afdf4cb4c0d583d7e6fb0bb
16 7e 15 8e4a4317cc5af5b14708dbb6bb126f51 6b8ba852b7157722b035d7b73f771c47 8e4a4317cc5af5b14708dbb6bb126f51
16 2f 0 482c6a41769bb1239eaffc363980d85d 7fe48e0e6cd3178922d909af3ede1d5c 7fe48e0e6cd3178922d909af3ede1d5c
16 2f 7 c127ea80d0b3a59abd814a3f47e8b6fe 02bf98866750dc3a07fd9cf2c569bbf5 02bf98866750dc3a07fd9cf2c569bbf5
16 2f 8 75cf446c664f60a171f81ba92b045b58 11e88e590507cf3503b111918815d272 11e88e590507cf3503b111918815d272
16 2f 15 925fe62621049220423b25db1b3080e5 05d127a0730b392bea4edf0d9680af6c 05d127a0730b392bea4edf0d9680af6c

Warning: Only the first byte will be assigned to the string offset in Standard input code on line 7
16 c3a9 0 4e1f0df595b3294de430017e346db50c 52b4bc6e58d1065214e0c3ea508c98b8 52b4bc6e58d1065214e0c3ea508c98b8

Warning: Only the first byte will be assigned to the string offset in Standard input code on line 7
16 c3a9 7 8df088dc88d5a3dcb55d3f25f69c2a2d d3b4057941f31ac9506c6feeeb78003f d3b4057941f31ac9506c6feeeb78003f

Warning: Only the first byte will be assigned to the string offset in Standard input code on line 7
16 c3a9 8 79091696e16f835f2627c7e4c7582145 8582e6fb02c845744a9455c72e45a704 8582e6fb02c845744a9455c72e45a704

Warning: Only the first byte will be assigned to the string offset in Standard input code on line 7
16 c3a9 15 b20b00a82ea248aac0229a74cd22bb09 9ea23fe9c52833553bfdd00b0c3df2a7 9ea23fe9c52833553bfdd00b0c3df2a7
16 2b 0 daf5792cb32cde7375daf34921c2ae77 264e2f4515b3da6879e9f19939f1ba0d 264e2f4515b3da6879e9f19939f1ba0d
16 2b 7 e43180de352fe0d1c02ca3fd7e217d99 bf7997de3c1b418bd5630bdddb0934a7 bf7997de3c1b418bd5630bdddb0934a7
16 2b 8 d8d8f1b772b666d2d73a3879a40c0841 fba26d8231b02ebf2320f11ed893ef93 fba26d8231b02ebf2320f11ed893ef93
16 2b 15 4412dcca6f05a34fd57d7480c2da8da7 5e4e54e8ec9f546ed71c1d80f6c191f7 5e4e54e8ec9f546ed71c1d80f6c191f7
16 25 0 24881ddc639040c7cab680b0406f574e 98abbdec880bae337ef23c72f097247f 98abbdec880bae337ef23c72f097247f
16 25 7 56b90e3f53bf790732cb6b35a04dc2cf 7ae3f85402598592fae56c5996667f2b 7ae3f85402598592fae56c5996667f2b
16 25 8 e0b6c5d4d551a34a98b4894017e8b39e 3b0860f85d12a74ec9076698e8a7a143 3b0860f85d12a74ec9076698e8a7a143
16 25 15 a2ed275a07fc91507b4cb3ad675c332c 197ba45277426cd27abe5803899850b0 197ba45277426cd27abe5803899850b0
16 2d 0 7f13078a1d65e418c959ffacbb53b668 7f13078a1d65e418c959ffacbb53b668 7f13078a1d65e418c959ffacbb53b668
16 2d 7 dd9aa4f790a864367805d6ca5c7059e8 dd9aa4f790a864367805d6ca5c7059e8 dd9aa4f790a864367805d6ca5c7059e8
16 2d 8 648460aed661dee696cf599a9c7f2784 648460aed661dee696cf599a9c7f2784 648460aed661dee696cf599a9c7f2784
16 2d 15 83eb29ea5b49cff5b51c075d44e006e5 83eb29ea5b49cff5b51c075d44e006e5 83eb29ea5b49cff5b51c075d44e006e5
16 5f 0 1e514c0de09c20342c128514d3352007 1e514c0de09c20342c128514d3352007 1e514c0de09c20342c128514d3352007
16 5f 7 8b532ac550e0d852306430ee29926a5a 8b532ac550e0d852306430ee29926a5a 8b532ac550e0d852306430ee29926a5a
16 5f 8 016255048a7c47a9acc9b2b5b8e8be9d 016255048a7c47a9acc9b2b5b8e8be9d 016255048a7c47a9acc9b2b5b8e8be9d
16 5f 15 a569a4c5c9d0a513d07bebedd3030045 a569a4c5c9d0a513d07bebedd3030045 a569a4c5c9d0a513d07bebedd3030045
16 2e 0 018162eef86708def93937d2f392d235 018162eef86708def93937d2f392d235 018162eef86708def93937d2f392d235
16 2e 7 9431592db3eac528be49b955768b5435 9431592db3eac528be49b955768b5435 9431592db3eac528be49b955768b5435
16 2e 8 31dc67332d3f803ff8d18f3a1c53c839 31dc67332d3f803ff8d18f3a1c53c839 31dc67332d3f803ff8d18f3a1c53c839
16 2e 15 f7eb8de8c3f0ae15d72c5bda7a39453a f7eb8de8c3f0ae15d72c5bda7a39453a f7eb8de8c3f0ae15d72c5bda7a39453a
16 0a 0 5ea4639d0b869d633107db5fb8318704 05cca55ec03f2e848e8a68343bc943da 05cca55ec03f2e848e8a68343bc943da
16 0a 7 76894d7003ba390515bcca35f0a7b9ee 66f70cd33fd8763165f8b0b133e0e752 66f70cd33fd8763165f8b0b133e0e752
16 0a 8 6f938b8b1bdea366a14b6deeb5daafaf 5dcee9e9404607c99b56cc0150a54a87 5dcee9e9404607c99b56cc0150a54a87
16 0a 15 89a4f0aa55852380f2739c656741d067 594326fcda5fcedcec54e2b7e0f41dda 594326fcda5fcedcec54e2b7e0f41dda
17 61 0 a3d88352139fbb4b51181364274d4d25 a3d88352139fbb4b51181364274d4d25 a3d88352139fbb4b51181364274d4d25
17 61 7 86c9f223451070141c3222e7f1c1e63f 86c9f223451070141c3222e7f1c1e63f 86c9f223451070141c3222e7f1c1e63f
17 61 8 fafdcd24cc5db597c62a24dd20099c47 fafdcd24cc5db597c62a24dd20099c47 fafdcd24cc5db597c62a24dd20099c47
17 61 16 8dc6f230d44a5bea6004861c4a9806e0 8dc6f230d44a5bea6004861c4a9806e0 8dc6f230d44a5bea6004861c4a9806e0
17 27 0 b1506f9bb500b97f38031282d4b5c97c fa321d9d826959710ed5300aba5190f6 fa321d9d826959710ed5300aba5190f6
17 27 7 6ef33b4dc121933d2754aca26eb0e737 43c34a1d07af0add81e521a2b755c8b0 43c34a1d07af0add81e521a2b755c8b0
17 27 8 8add4e9ba9280de23ae71e63c4e08ab5 329fd69f90b072b5054d637a23dd2d3b 329fd69f90b072b5054d637a23dd2d3b
17 27 16 f2aeaf258da076bb73a27add5c10407d 5f6a7aaf60584ea97cb089e29c081a89 5f6a7aaf60584ea97cb089e29c081a89
17 22 0 03ee5acd6bbfe4d1f451c3d376aee2bd b8e9542ad53ecb4f94eab9871a50059b b8e9542ad53ecb4f94eab9871a50059b
17 22 7 203c6c3c9cda938f7d85feec7ea34aed c8ea8119dfd83a0407e3a7e71e4b8948 c8ea8119dfd83a0407e3a7e71e4b8948
17 22 8 0a31374b8571277ffec47466729a666f 9a2864c21045f888f4a96cf7dd59aebc 9a2864c21045f888f4a96cf7dd59aebc
17 22 16 6c7970100743c468f5c4041bda80a8bb af1794ce7ee731204b4d44fcc07f4575 af1794ce7ee731204b4d44fcc07f4575
17 5c 0 7b90b99422d62a381691a663f94904d7 0905bb8162feb47e3355418686a72af6 0905bb8162feb47e3355418686a72af6
17 5c 7 9f624e9f4c3495344f6ecc11d1470825 06df504534d0c58ff4eb717b459667ad 06df504534d0c58ff4eb717b459667ad
17 5c 8 1fddbfdcc7609f8ebfa91bb12a7f48a4 eedaaaf32c716db0fdaee076d5909dd3 eedaaaf32c716db0fdaee076d5909dd3
17 5c 16 9d34f983d31b381407e79a7ba0b4c0bc a8c9c3b67f19b7ebe14cbfc4cdac0189 a8c9c3b67f19b7ebe14cbfc4cdac0189
17 00 0 aae956b9d4d372fb9abd71f8baecc38d e6d0a9c3edeef9e1eeb38c3a54f7520c e6d0a9c3edeef9e1eeb38c3a54f7520c
17 00 7 b57dc15ed729490e8954d1793c207c28 82edc2eaf8bf057dc7fddc139ac57ce5 82edc2eaf8bf057dc7fddc139ac57ce5
17 00 8 609e3f370208fd464ea75d872fa1e655 68da1f91bfde2b5250caa69fb2699b57 68da1f91bfde2b5250caa69fb2699b57
17 00 16 211fbb2794654a06cc312cc7e0c8743d 5e1467dc08a379a742d88a74c36636cf 5e1467dc08a379a742d88a74c36636cf
17 20 0 9f1fca7b0ded2677906682cdaf785015 e28783fe790720e90baea6830069aa17 6a60ab682e64c5a251709a794f3e0a43
17 20 7 afd3bdb7493c79721e55fdf5cab6cb52 9ed31fa861ac6cf472f31f035af82c94 67366e1c2e0ac0111b825e5dfca1cc57
17 20 8 67bf767f5602dca32ea30fa93e086926 d5ce075155cdfcc2585a1a0eba6b95cd c0e55ba307509589d14976e6e0b0c342
17 20 16 fc707cb60e5748ab61b659a81a2f62e9 9f300eb9c7becbe9208e5bfd788b7186 99b61cc1fc3201b711f6ac8ed77f7ae6
17 7e 0 7f8a5c960fcf5f5cab6da2a74ccd452e 2502cb3d7ee161f4098a111a6ce4e358 7f8a5c960fcf5f5cab6da2a74ccd452e
17 7e 7 1f69429cf0171837cc83b6a9a8681f23 17df992d3c798021ac4f347f78735f0d 1f69429cf0171837cc83b6a9a8681f23
17 7e 8 72ff5ec9c9628a26c5aac8843a82063e bcfae169076a3dc340f96a0eda9ac72b 72ff5ec9c9628a26c5aac8843a82063e
17 7e 16 d5a568b72c584d54950a05ad29aee450 0f4ac4a9d19cb3464812da65b0b08c4d d5a568b72c584d54950a05ad29aee450
17 2f 0 70606ede1aa4ae9ab1386ed9a70d539d b9330a9698d261d9be7972d7bf4dc3e2 b9330a9698d261d9be7972d7bf4dc3e2
17 2f 7 7d916cfc1c5f0a9a877b39d7ad24a782 5301b8b8e3fd87a4072b90314d99c861 5301b8b8e3fd87a4072b90314d99c861
17 2f 8 4b7334701e7131380eace283a130fc6b f5f3314d538986fe57c2e861e7862e85 f5f3314d538986fe57c2e861e7862e85
17 2f 16 28fd4ff2ade5d57f129b2f971c7094c8 ed354aee5f3613e8cdfa0cc3e5378327 ed354aee5f3613e8cdfa0cc3e5378327

Warning: Only the first byte will be assigned to the string offset in Standard input code on line 7
17 c3a9 0 46145f2d61034cc0f3917e2aba37dadb d1e5a9de250a8226c1159ae312874835 d1e5a9de250a8226c1159ae312874835

Warning: Only the first byte will be assigned to the string offset in Standard input code on line 7
17 c3a9 7 4f3255e9f8602ab590334ec029aea90c 6908ea826a5c50e2e7fff6af3af142c2 6908ea826a5c50e2e7fff6af3af142c2

Warning: Only the first byte will be assigned to the string offset in Standard input code on line 7
17 c3a9 8 87fa93c6ce897b8b60b2b8831947ebd0 bf328c4b0d17c566c39b74b9fa9e7492 bf328c4b0d17c566c39b74b9fa9e7492

Warning: Only the first byte will be assigned to the string offset in Standard input code on line 7
17 c3a9 16 6d1cff2b77bb68f34b8305d172747070 674d237d9094457b71a1cffc56d8278f 674d237d9094457b71a1cffc56d8278f
17 2b 0 e28783fe790720e90baea6830069aa17 4cf88e0bcf3de1210ec84eaf5b5887ec 4cf88e0bcf3de1210ec84eaf5b5887ec
17 2b 7 9ed31fa861ac6cf472f31f035af82c94 87034f198baec13effbc9fcfc009339f 87034f198baec13effbc9fcfc009339f
17 2b 8 d5ce075155cdfcc2585a1a0eba6b95cd 60412074c7513d3f583474cf1b093919 60412074c7513d3f583474cf1b093919
17 2b 16 9f300eb9c7becbe9208e5bfd788b7186 8dd3b23ffd39b0eab30adfc1c20f69bb 8dd3b23ffd39b0eab30adfc1c20f69bb
17 25 0 9b16a7a59f4f6d669ebd1efc0220c046 f1365c827f49072d0dcb788c228ddfa4 f1365c827f49072d0dcb788c228ddfa4
17 25 7 8e13f6151a5f1e540e3ae9ecd205e016 0da9cd7187bda885779056b3ba9639a4 0da9cd7187bda885779056b3ba9639a4
17 25 8 a95fee0068312187071480d0c7d89df3 c49efef6f6860413dab2b257e0e5c3d8 c49efef6f6860413dab2b257e0e5c3d8
17 25 16 b568fb5f7da6dd7a1719e3750f60c2d8 74124ebe56ec5b042b90931bbc5bc34a 74124ebe56ec5b042b90931bbc5bc34a
17 2d 0 c17c8a0a7b905eb0953607efb12aa848 c17c8a0a7b905eb0953607efb12aa848 c17c8a0a7b905eb0953607efb12aa848
17 2d 7 de7b5031f68ece694e38ffb5a918a25c de7b5031f68ece694e38ffb5a918a25c de7b5031f68ece694e38ffb5a918a25c
17 2d 8 a1012a0f88efc4f9e33d0c24252277a5 a1012a0f88efc4f9e33d0c24252277a5 a1012a0f88efc4f9e33d0c24252277a5
17 2d 16 82168193e830ef4cfbdc34c858e4cf3f 82168193e830ef4cfbdc34c858e4cf3f 82168193e830ef4cfbdc34c858e4cf3f
17 5f 0 8711a597f3bbe4c1d6e225af89db7c28 8711a597f3bbe4c1d6e225af89db7c28 8711a597f3bbe4c1d6e225af89db7c28
17 5f 7 d528bbd355dc6d5a72fbc2ef6d5533f5 d528bbd355dc6d5a72fbc2ef6d5533f5 d528bbd355dc6d5a72fbc2ef6d5533f5
17 5f 8 371262d99523dc087d59e1a829cba6f6 371262d99523dc087d59e1a829cba6f6 371262d99523dc087d59e1a829cba6f6
17 5f 16 c3e7b2feecf97fa967a52bef79a154c6 c3e7b2feecf97fa967a52bef79a154c6 c3e7b2feecf97fa967a52bef79a154c6
17 2e 0 7c5eae3e377d7300e431a9a91cda35cf 7c5eae3e377d7300e431a9a91cda35cf 7c5eae3e377d7300e431a9a91cda35cf
17 2e 7 ae213f9bd104b102b2a9e1d85b76505a ae213f9bd104b102b2a9e1d85b76505a ae213f9bd104b102b2a9e1d85b76505a
17 2e 8 d94a2b420ae04987d598bf2207325163 d94a2b420ae04987d598bf2207325163 d94a2b420ae04987d598bf2207325163
17 2e 16 c3d951650a335c26983a312d87794550 c3d951650a335c26983a312d87794550 c3d951650a335c26983a312d87794550
17 0a 0 9543a7fa6a18976d2ee470edd4c80912 dcc4d293510373654e7bc9cd684cedfd dcc4d293510373654e7bc9cd684cedfd
17 0a 7 d142cc5334cde971405c484e92c25856 5024c571bd126e3275939087b44764c9 5024c571bd126e3275939087b44764c9
17 0a 8 b396046bd46521afa0f2cd552ef1d588 7242f080cac2ee0ce47a2cad96343489 7242f080cac2ee0ce47a2cad96343489
17 0a 16 5ac64eaac06effeaeb4646bbb17f6315 968e033bb0291dd645b3bd30253c1dce 968e033bb0291dd645b3bd30253c1dce
40 61 0 75e9e2b45cebb969671f0218e964f406 75e9e2b45cebb969671f0218e964f406 75e9e2b45cebb969671f0218e964f406
40 61 7 6d66333f0fdc4ec474edce14de8df0e9 6d66333f0fdc4ec474edce14de8df0e9 6d66333f0fdc4ec474edce14de8df0e9
40 61 8 b9e3b8cdc87de35482523b003a5eace6 b9e3b8cdc87de35482523b003a5eace6 b9e3b8cdc87de35482523b003a5eace6
40 61 39 d66863a43ac79d2c27c11525b241a0e1 d66863a43ac79d2c27c11525b241a0e1 d66863a43ac79d2c27c11525b241a0e1
40 27 0 84bba278ec98397adbe9a60602387f30 c3d4b2d440657654c325e5d0fb365e5d c3d4b2d440657654c325e5d0fb365e5d
40 27 7 a18e4a6f125b35f4c9decacc5f7a4d5c 52f0a10f967eee5921ed3bff39761d95 52f0a10f967eee5921ed3bff39761d95
40 27 8 0b7487ae6360b85145445e5b3fb215c6 859699ed119400db7f459204255e1005 859699ed119400db7f459204255e1005
40 27 39 1fdf6e018a581566a9c5002f1ce30b99 2b548927e7fb0140fccc97579cd3a93e 2b548927e7fb0140fccc97579cd3a93e
40 22 0 1ca5b90a83f0b4dd64c27f6e74011aa3 0a9eff5d2196a801d718e802b46466d6 0a9eff5d2196a801d718e802b46466d6
40 22 7 8d4b0d561564b133522b307359f0b8a1 1933c3766df1dbf0e188d3313e921de5 1933c3766df1dbf0e188d3313e921de5
40 22 8 768156ecff3d96f2e191a5c466f8da64 69792fd2da06eac34242157a54069470 69792fd2da06eac34242157a54069470
40 22 39 78bd0f19c13bac8befb1655b817f9580 a8c0f3dfd9023b0d307cd630b9bd5113 a8c0f3dfd9023b0d307cd630b9bd5113
40 5c 0 272d62a18fcdddfa7b2362325a0af373 31032ab08dacd0ea7080e5317246d7ca 31032ab08dacd0ea7080e5317246d7ca
40 5c 7 332db0bdca83e6c38141dffe21fdff2b 59b386efb57fddb2b5c234bf88d4af0e 59b386efb57fddb2b5c234bf88d4af0e
40 5c 8 e5a5540cf0c12fe7c0c05213038016d1 9ccfca8310b5797c3be8b0157d399e7a 9ccfca8310b5797c3be8b0157d399e7a
40 5c 39 09604db8c0893d27e9458c1df57a2cac faf3e55ccafea26a846001cb449d7fb3 faf3e55ccafea26a846001cb449d7fb3
40 00 0 29231a458af45ad1b1e2ec5734300478 bd5ed71f2c8372471d692cc6a17e4366 bd5ed71f2c8372471d692cc6a17e4366
40 00 7 77e8c4dbb8387ce1db00766ec9c7fe7b fde6c90ff9c50df9ce321739f80c5b10 fde6c90ff9c50df9ce321739f80c5b10
40 00 8 ad3a6ea2477888954bdbde8db7ecad17 8c3af87acadbeb21456452978ffe3600 8c3af87acadbeb21456452978ffe3600
40 00 39 9a5677b4d4f981b8bc1cb029589d9ea8 581dbdb20a48af57c6ac948778b22041 581dbdb20a48af57c6ac948778b22041
40 20 0 f1ec03d793868a606e70cc7336d78530 e79cd766e94f12aeb32cb54ce4a9ba16 166858f125ca392dc4e978bd733fd71a
40 20 7 98966c29e35724706b5e868c6a06aa86 71b47f4dc23680c94e2b6fa6de652bc5 223b204ce106067b3ace21e8b44c7a36
40 20 8 b1e92723f51635944e43a0367073d0e5 ab4dd4870178d6bd55bb3c755ebea2e4 990a406c550cc6ebf323d7f3d7fb591f
40 20 39 980a67ac185f7d0cd08bca4fab5a23a1 89efb11a22776bf207bd1c4bfce8a79f 3d9fea65d2621737b4f4f585aaf76d97
40 7e 0 c98afcc2ed1e43638c7e2d761f5477a5 e5989c03d419c857bd3652ae4f0572f2 c98afcc2ed1e43638c7e2d761f5477a5
40 7e 7 2696fdc4ad5fdbfea5b1f0c0abe32db3 a1ff6dada1afc508b6c84b1960348022 2696fdc4ad5fdbfea5b1f0c0abe32db3
40 7e 8 39961d6976a3623d0cdfd56d347d2b6b 685dd2ee915309144d10887f0d37d465 39961d6976a3623d0cdfd56d347d2b6b
40 7e 39 c73f6395cc9a27732ec605e10d0712fc 4b4860b4ec237a6c82c1e616de09d898 c73f6395cc9a27732ec605e10d0712fc
40 2f 0 a08c23aeb35b9a9650661a4fe60c7cb0 3a51b00b4d30e4e7d107edab03535329 3a51b00b4d30e4e7d107edab03535329
40 2f 7 b8a79b3cc6adc0e601b3a243123f20b1 444fc41ea1d789e7ae91fbe14dd5c56f 444fc41ea1d789e7ae91fbe14dd5c56f
40 2f 8 5b150419e75f83e0387ef13ab28bee01 c3c04f3815f6f4f4e7d2e6bfca020f4b c3c04f3815f6f4f4e7d2e6bfca020f4b
40 2f 39 81c974ab1471a66801a5cdda47e55329 e63ce142a1ca6dbbcf03c2b1c5793164 e63ce142a1ca6dbbcf03c2b1c5793164

Warning: Only the first byte will be assigned to the string offset in Standard input code on line 7
40 c3a9 0 6b57494deb2d8ee1b7740b49f1b81be9 4f04554a1d0b42183e07e6753cadcec7 4f04554a1d0b42183e07e6753cadcec7

Warning: Only the first byte will be assigned to the string offset in Standard input code on line 7
40 c3a9 7 2dcb48f3f2042ba0a93d27364749439d c7ae257fd51376b441a80d2082298444 c7ae257fd51376b441a80d2082298444

Warning: Only the first byte will be assigned to the string offset in Standard input code on line 7
40 c3a9 8 984df319e7830a5a04eb7c79ca1a83b7 63a382b0ac5e71407b8a4105682612bc 63a382b0ac5e71407b8a4105682612bc

Warning: Only the first byte will be assigned to the string offset in Standard input code on line 7
40 c3a9 39 7992606721b2cab92224f42745ac88b8 ddf23641c69e05bdc5e1011ba8768ab3 ddf23641c69e05bdc5e1011ba8768ab3
40 2b 0 e79cd766e94f12aeb32cb54ce4a9ba16 0fe2d1163731d744e6202564a4828213 0fe2d1163731d744e6202564a4828213
40 2b 7 71b47f4dc23680c94e2b6fa6de652bc5 a97e7fe927387e9c1a3fba7489ac85e0 a97e7fe927387e9c1a3fba7489ac85e0
40 2b 8 ab4dd4870178d6bd55bb3c755ebea2e4 185b053ddb6111306236cdc8d2339bc3 185b053ddb6111306236cdc8d2339bc3
40 2b 39 89efb11a22776bf207bd1c4bfce8a79f 4ac4bcf013f26bc5c42cb33aa838b089 4ac4bcf013f26bc5c42cb33aa838b089
40 25 0 cd5c7cfc4f9801d41521f1da3e9f834b bb16f6f112cea17619a0bfbf6b3d8bb3 bb16f6f112cea17619a0bfbf6b3d8bb3
40 25 7 be1c28932c7cb7b15503fada6957c833 0ed00b1e898437579c764ea54a0efc1e 0ed00b1e898437579c764ea54a0efc1e
40 25 8 d4141064839fcb8df1b1767fe89865c0 79ed5b4400d7535d31fb25dbf19f0b06 79ed5b4400d7535d31fb25dbf19f0b06
40 25 39 3e08d5748f0418e4eede0f93f0a7f194 3a3984dc53ed76d277edd7f56cf46c82 3a3984dc53ed76d277edd7f56cf46c82
40 2d 0 0f06cf419f0ef2fa4350b70b43c548d8 0f06cf419f0ef2fa4350b70b43c548d8 0f06cf419f0ef2fa4350b70b43c548d8
40 2d 7 970887d3c78a31416a614f80e9823394 970887d3c78a31416a614f80e9823394 970887d3c78a31416a614f80e9823394
40 2d 8 bcefbc219f674c519efd5919eaa93b5d bcefbc219f674c519efd5919eaa93b5d bcefbc219f674c519efd5919eaa93b5d
40 2d 39 765369d8931cbed7df3427ee21a3a568 765369d8931cbed7df3427ee21a3a568 765369d8931cbed7df3427ee21a3a568
40 5f 0 a2aff4fe4cdf60712341a0ed0bc9d744 a2aff4fe4cdf60712341a0ed0bc9d744 a2aff4fe4cdf60712341a0ed0bc9d744
40 5f 7 49baad8972171a42f972e919d291d333 49baad8972171a42f972e919d291d333 49baad8972171a42f972e919d291d333
40 5f 8 666dfcd174bcd0d1a5adcbbbe8223a45 666dfcd174bcd0d1a5adcbbbe8223a45 666dfcd174bcd0d1a5adcbbbe8223a45
40 5f 39 d9865cc8d02786248e1cc9e2d0ce633c d9865cc8d02786248e1cc9e2d0ce633c d9865cc8d02786248e1cc9e2d0ce633c
40 2e 0 53a20f17c1c9f75c1172edc685c56510 53a20f17c1c9f75c1172edc685c56510 53a20f17c1c9f75c1172edc685c56510
40 2e 7 cad0609a8aad64eb8c00149f5cc03dba cad0609a8aad64eb8c00149f5cc03dba cad0609a8aad64eb8c00149f5cc03dba
40 2e 8 d7d0dc6a75e8d159871f4f6a8870c0bb d7d0dc6a75e8d159871f4f6a8870c0bb d7d0dc6a75e8d159871f4f6a8870c0bb
40 2e 39 581241d32cfcf847788212a52bfe5c2e 581241d32cfcf847788212a52bfe5c2e 581241d32cfcf847788212a52bfe5c2e
40 0a 0 6bed6e7d43e720067db3768723a7ac42 90efb927848b3f89125dc1f62a2ed418 90efb927848b3f89125dc1f62a2ed418
40 0a 7 fd8ca4f587fc84c3ab237c91e7d80b92 fe2cae2cd85f7a2da655bebc89a95ac4 fe2cae2cd85f7a2da655bebc89a95ac4
40 0a 8 ba8260da57638e1296da0ac6aaabe04e bd85bff8dfb2d896647bf926828c8c70 bd85bff8dfb2d896647bf926828c8c70
40 0a 39 c65e6adf4efa38642ff936046c9bf453 30e88a6a5cfce200cdfaef6f72a019e3 30e88a6a5cfce200cdfaef6f72a019e3
string(17) "it\'s \"q\" \\ \0"
string(23) "a+b%26c%3Dd%2F%C3%A9%7E"
string(23) "a%20b%26c%3Dd%2F%C3%A9~"
bool(true)
string(5) "plain"
"#####
    );
}

#[test]
fn substr_count_matches_php() {
    assert_eq!(
        run(r#####"<?php
foreach ([0, 1, 7, 8, 9, 100, 511, 512, 513, 1500] as $len) {
    $s = substr(str_repeat("abcjjx\xff\x80\0", 200), 0, $len);
    $out = [];
    foreach (["j", "\xff", "\x80", "\0", "z", "jj", "cj"] as $n) {
        $out[] = substr_count($s, $n);
        if ($len > 4) { $out[] = substr_count($s, $n, 2); $out[] = substr_count($s, $n, -3); $out[] = substr_count($s, $n, 1, $len - 3); }
    }
    echo $len, ": ", implode(",", $out), "\n";
}
try { substr_count("abc", "a", 5); } catch (ValueError $e) { echo $e->getMessage(), "\n"; }
try { substr_count("abc", ""); } catch (ValueError $e) { echo $e->getMessage(), "\n"; }
"#####),
        r#####"0: 0,0,0,0,0,0,0
1: 0,0,0,0,0,0,0
7: 2,2,1,2,1,1,1,0,0,0,0,0,0,0,0,0,0,0,0,0,1,1,0,1,1,1,0,1
8: 2,2,0,2,1,1,1,0,1,1,1,0,0,0,0,0,0,0,0,0,1,1,0,1,1,1,0,1
9: 2,2,0,2,1,1,1,1,1,1,1,0,1,1,1,0,0,0,0,0,1,1,0,1,1,1,0,1
100: 22,22,0,22,11,11,0,11,11,11,1,11,11,11,1,10,0,0,0,0,11,11,0,11,11,11,0,11
511: 114,114,1,114,57,57,1,56,56,56,0,56,56,56,0,56,0,0,0,0,57,57,0,57,57,57,0,57
512: 114,114,0,114,57,57,1,56,57,57,1,56,56,56,0,56,0,0,0,0,57,57,0,57,57,57,0,57
513: 114,114,0,114,57,57,1,57,57,57,1,56,57,57,1,56,0,0,0,0,57,57,0,57,57,57,0,57
1500: 334,334,2,333,166,166,0,166,166,166,0,166,166,166,0,166,0,0,0,0,167,167,1,166,167,167,0,167
substr_count(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
substr_count(): Argument #2 ($needle) must not be empty
"#####
    );
}

#[test]
fn str_replace_of_one_byte_matches_php() {
    assert_eq!(
        run(r#####"<?php
$subs = ["", "a", "e", "ee", "abcdefghij", str_repeat("abcdefghij", 30), str_repeat("e", 600), str_repeat("xy", 300) . "e", "e" . str_repeat("q", 700) . "e", "\0e\xffe\x80"];
$pairs = [["e", "E"], ["e", ""], ["e", "EEE"], ["\xff", "\0"], ["e", "e"], ["ef", "F"], ["q", "QQ"], ["ee", "e"], ["\0", "N"]];
foreach ($subs as $s) {
    foreach ($pairs as [$f, $t]) {
        $r = str_replace($f, $t, $s, $c);
        echo strlen($s), " ", bin2hex($f), ">", bin2hex($t), " ", $c, " ", md5($r), " ", strlen($r), "\n";
        $r2 = str_replace($f, $t, $s);
        echo $r2 === $r ? "=" : "!", ($s === "abcdefghij" ? " $r2" : ""), "\n";
    }
}
$s = str_repeat("abc", 5);
$t = str_replace("a", "A", $s);
echo $s, " ", $t, "\n";
echo str_replace(["a", "b"], ["b", "c"], "aabb"), "\n";
echo str_ireplace("E", "x", "eEe"), "\n";
var_dump(str_replace("x", "y", "x"));
"#####),
        r#####"0 65>45 0 d41d8cd98f00b204e9800998ecf8427e 0
=
0 65> 0 d41d8cd98f00b204e9800998ecf8427e 0
=
0 65>454545 0 d41d8cd98f00b204e9800998ecf8427e 0
=
0 ff>00 0 d41d8cd98f00b204e9800998ecf8427e 0
=
0 65>65 0 d41d8cd98f00b204e9800998ecf8427e 0
=
0 6566>46 0 d41d8cd98f00b204e9800998ecf8427e 0
=
0 71>5151 0 d41d8cd98f00b204e9800998ecf8427e 0
=
0 6565>65 0 d41d8cd98f00b204e9800998ecf8427e 0
=
0 00>4e 0 d41d8cd98f00b204e9800998ecf8427e 0
=
1 65>45 0 0cc175b9c0f1b6a831c399e269772661 1
=
1 65> 0 0cc175b9c0f1b6a831c399e269772661 1
=
1 65>454545 0 0cc175b9c0f1b6a831c399e269772661 1
=
1 ff>00 0 0cc175b9c0f1b6a831c399e269772661 1
=
1 65>65 0 0cc175b9c0f1b6a831c399e269772661 1
=
1 6566>46 0 0cc175b9c0f1b6a831c399e269772661 1
=
1 71>5151 0 0cc175b9c0f1b6a831c399e269772661 1
=
1 6565>65 0 0cc175b9c0f1b6a831c399e269772661 1
=
1 00>4e 0 0cc175b9c0f1b6a831c399e269772661 1
=
1 65>45 1 3a3ea00cfc35332cedf6e5e9a32e94da 1
=
1 65> 1 d41d8cd98f00b204e9800998ecf8427e 0
=
1 65>454545 1 e8d920ed9dcdfa798d5ddd0d2340e1ca 3
=
1 ff>00 0 e1671797c52e15f763380b45e841ec32 1
=
1 65>65 1 e1671797c52e15f763380b45e841ec32 1
=
1 6566>46 0 e1671797c52e15f763380b45e841ec32 1
=
1 71>5151 0 e1671797c52e15f763380b45e841ec32 1
=
1 6565>65 0 e1671797c52e15f763380b45e841ec32 1
=
1 00>4e 0 e1671797c52e15f763380b45e841ec32 1
=
2 65>45 2 a57b8491d1d8fc1014dd54bcf83b130a 2
=
2 65> 2 d41d8cd98f00b204e9800998ecf8427e 0
=
2 65>454545 2 a5b951eda78a94063f224a0fa853eee4 6
=
2 ff>00 0 08a4415e9d594ff960030b921d42b91e 2
=
2 65>65 2 08a4415e9d594ff960030b921d42b91e 2
=
2 6566>46 0 08a4415e9d594ff960030b921d42b91e 2
=
2 71>5151 0 08a4415e9d594ff960030b921d42b91e 2
=
2 6565>65 1 e1671797c52e15f763380b45e841ec32 1
=
2 00>4e 0 08a4415e9d594ff960030b921d42b91e 2
=
10 65>45 1 84613a7a1fe19d021352bbc36deff327 10
= abcdEfghij
10 65> 1 2a915568c7aa2c00cdc05aedcaafeaf7 9
= abcdfghij
10 65>454545 1 83a1dc953fa7b816af9ef7c25b3dc464 12
= abcdEEEfghij
10 ff>00 0 a925576942e94b2ef57a066101b48876 10
= abcdefghij
10 65>65 1 a925576942e94b2ef57a066101b48876 10
= abcdefghij
10 6566>46 1 f5a49d2d2d3c409834587ecea2bbcff8 9
= abcdFghij
10 71>5151 0 a925576942e94b2ef57a066101b48876 10
= abcdefghij
10 6565>65 0 a925576942e94b2ef57a066101b48876 10
= abcdefghij
10 00>4e 0 a925576942e94b2ef57a066101b48876 10
= abcdefghij
300 65>45 30 1a75702df47767672b59ebe85f49b284 300
=
300 65> 30 6704b722099ab66bbdbf401837c4068b 270
=
300 65>454545 30 3b8c5e0bf65d6c5f5693f719b2cd99f6 360
=
300 ff>00 0 4718ed95150a65426f23841cac8528f6 300
=
300 65>65 30 4718ed95150a65426f23841cac8528f6 300
=
300 6566>46 30 2e16619ee28cbab0eec1dc9d5c0d90d1 270
=
300 71>5151 0 4718ed95150a65426f23841cac8528f6 300
=
300 6565>65 0 4718ed95150a65426f23841cac8528f6 300
=
300 00>4e 0 4718ed95150a65426f23841cac8528f6 300
=
600 65>45 600 3462858ef1392325769a863bde4a8993 600
=
600 65> 600 d41d8cd98f00b204e9800998ecf8427e 0
=
600 65>454545 600 2d70c0eec4a859b2a80408257774b80d 1800
=
600 ff>00 0 371f88702c918895b0f85374968ecc2b 600
=
600 65>65 600 371f88702c918895b0f85374968ecc2b 600
=
600 6566>46 0 371f88702c918895b0f85374968ecc2b 600
=
600 71>5151 0 371f88702c918895b0f85374968ecc2b 600
=
600 6565>65 300 1157756af07b4319156729150b9422bc 300
=
600 00>4e 0 371f88702c918895b0f85374968ecc2b 600
=
601 65>45 1 dd29656f3e2843a784bbf4b91d3dbe87 601
=
601 65> 1 7e29979a8565fc730b08c42eabdef776 600
=
601 65>454545 1 05c8ed2de8654984329630c915fe5180 603
=
601 ff>00 0 be5025496bf1d499026d7e485ba85403 601
=
601 65>65 1 be5025496bf1d499026d7e485ba85403 601
=
601 6566>46 0 be5025496bf1d499026d7e485ba85403 601
=
601 71>5151 0 be5025496bf1d499026d7e485ba85403 601
=
601 6565>65 0 be5025496bf1d499026d7e485ba85403 601
=
601 00>4e 0 be5025496bf1d499026d7e485ba85403 601
=
702 65>45 2 82342bb52f1ee7e6ea3857a1c0c2db84 702
=
702 65> 2 1f9d25982611efae1b289457b78d0e5f 700
=
702 65>454545 2 3626144f9459bbeb00e0676a13b68b35 706
=
702 ff>00 0 b155c2897ed25f978bfdc8cbc35f84f1 702
=
702 65>65 2 b155c2897ed25f978bfdc8cbc35f84f1 702
=
702 6566>46 0 b155c2897ed25f978bfdc8cbc35f84f1 702
=
702 71>5151 700 dded2c65d889d1d7b92a624b5b87dd92 1402
=
702 6565>65 0 b155c2897ed25f978bfdc8cbc35f84f1 702
=
702 00>4e 0 b155c2897ed25f978bfdc8cbc35f84f1 702
=
5 65>45 2 f5fa360ef5b0eb5c2df646f53eb67c9a 5
=
5 65> 2 4fd64cb80c3f86e1e9d0f559af8b370f 3
=
5 65>454545 2 db3ecd050eabb1f734a1d2da5ad02dbe 9
=
5 ff>00 1 87119d326d788344f76b9a6d018d252f 5
=
5 65>65 2 87c25f8f7d426dc0db911aba5df008fa 5
=
5 6566>46 0 87c25f8f7d426dc0db911aba5df008fa 5
=
5 71>5151 0 87c25f8f7d426dc0db911aba5df008fa 5
=
5 6565>65 0 87c25f8f7d426dc0db911aba5df008fa 5
=
5 00>4e 1 b5b7c91b069da4c3d76e11b669a7bfd9 5
=
abcabcabcabcabc AbcAbcAbcAbcAbc
cccc
xxx
string(1) "y"
"#####
    );
}

#[test]
fn strrpos_matches_php() {
    assert_eq!(
        run(r#####"<?php
$subs = ["", "a", "abcabc", str_repeat("abcdefghij", 30), "\0x\xff" . str_repeat("q", 100)];
foreach ($subs as $s) {
    foreach (["a", "j", "z", "\0", "\xff", "ab", "ja", "q", "qq"] as $n) {
        foreach ([0, 1, 5, -1, -3, -100] as $o) {
            try {
                var_dump(strrpos($s, $n, $o));
            } catch (ValueError $e) {
                echo $e->getMessage(), "\n";
            }
        }
    }
}
"#####),
        r#####"bool(false)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
bool(false)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
bool(false)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
bool(false)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
bool(false)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
bool(false)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
bool(false)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
bool(false)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
bool(false)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
int(0)
bool(false)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
int(0)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
bool(false)
bool(false)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
bool(false)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
bool(false)
bool(false)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
bool(false)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
bool(false)
bool(false)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
bool(false)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
bool(false)
bool(false)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
bool(false)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
bool(false)
bool(false)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
bool(false)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
bool(false)
bool(false)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
bool(false)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
bool(false)
bool(false)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
bool(false)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
bool(false)
bool(false)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
bool(false)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
int(3)
int(3)
bool(false)
int(3)
int(3)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
bool(false)
bool(false)
bool(false)
bool(false)
bool(false)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
bool(false)
bool(false)
bool(false)
bool(false)
bool(false)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
bool(false)
bool(false)
bool(false)
bool(false)
bool(false)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
bool(false)
bool(false)
bool(false)
bool(false)
bool(false)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
int(3)
int(3)
bool(false)
int(3)
int(3)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
bool(false)
bool(false)
bool(false)
bool(false)
bool(false)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
bool(false)
bool(false)
bool(false)
bool(false)
bool(false)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
bool(false)
bool(false)
bool(false)
bool(false)
bool(false)
strrpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
int(290)
int(290)
int(290)
int(290)
int(290)
int(200)
int(299)
int(299)
int(299)
int(299)
int(289)
int(199)
bool(false)
bool(false)
bool(false)
bool(false)
bool(false)
bool(false)
bool(false)
bool(false)
bool(false)
bool(false)
bool(false)
bool(false)
bool(false)
bool(false)
bool(false)
bool(false)
bool(false)
bool(false)
int(290)
int(290)
int(290)
int(290)
int(290)
int(200)
int(289)
int(289)
int(289)
int(289)
int(289)
int(199)
bool(false)
bool(false)
bool(false)
bool(false)
bool(false)
bool(false)
bool(false)
bool(false)
bool(false)
bool(false)
bool(false)
bool(false)
bool(false)
bool(false)
bool(false)
bool(false)
bool(false)
bool(false)
bool(false)
bool(false)
bool(false)
bool(false)
bool(false)
bool(false)
bool(false)
bool(false)
bool(false)
bool(false)
bool(false)
bool(false)
int(0)
bool(false)
bool(false)
int(0)
int(0)
int(0)
int(2)
int(2)
bool(false)
int(2)
int(2)
int(2)
bool(false)
bool(false)
bool(false)
bool(false)
bool(false)
bool(false)
bool(false)
bool(false)
bool(false)
bool(false)
bool(false)
bool(false)
int(102)
int(102)
int(102)
int(102)
int(100)
int(3)
int(101)
int(101)
int(101)
int(101)
int(100)
int(3)
"#####
    );
}

#[test]
fn floats_print_as_php_does() {
    assert_eq!(
        run(r#####"<?php
$vals = [3.25, 0.1, 0.2, 0.30000000000000004, 0.1 + 0.2, 1/3, 2/3, 19.99, 1234567.891, 1.5e-7, 1e-5, 1.0e-4, 0.0001234,
    123456789012345.0, 999999999999999.9, 99999999999999.99, 1e15, 1.5e15, 1e22, 1e23, 123.456, 0.5, 2.5, 1e-300, 5e-324,
    1.7976931348623157e308, 4.35, 8.675309, 100.01, 0.07, 1.005, 2.675, 1.45, 9.995, 0.000001, 1e-7, 12.5e-8, M_PI, M_E,
    -3.25, -0.1, 7.0E-10, 299792.458, 6.02214076e23, 1.602176634e-19, 0.1 * 3, 1.1 * 1.1, 33.3333, 4.0e14 + 0.5];
for ($i = 1; $i < 300; $i += 7) { $vals[] = $i / 100; $vals[] = $i / 1000 + 0.001; $vals[] = $i * 1.1; }
foreach ([14, 17, -1] as $p) {
    ini_set("precision", $p);
    ini_set("serialize_precision", $p);
    foreach ($vals as $v) {
        echo $v, " ", var_export($v, true), " ", json_encode($v), " ", round($v, 3), " ", number_format($v, 4), " ", sprintf("%g|%e|%.3F", $v, $v, $v), "\n";
    }
    var_dump(array_slice($vals, 0, 8));
}
"#####),
        r#####"3.25 3.25 3.25 3.25 3.2500 3.25|3.250000e+0|3.250
0.1 0.1 0.1 0.1 0.1000 0.1|1.000000e-1|0.100
0.2 0.2 0.2 0.2 0.2000 0.2|2.000000e-1|0.200
0.3 0.3 0.3 0.3 0.3000 0.3|3.000000e-1|0.300
0.3 0.3 0.3 0.3 0.3000 0.3|3.000000e-1|0.300
0.33333333333333 0.33333333333333 0.33333333333333 0.333 0.3333 0.333333|3.333333e-1|0.333
0.66666666666667 0.66666666666667 0.66666666666667 0.667 0.6667 0.666667|6.666667e-1|0.667
19.99 19.99 19.99 19.99 19.9900 19.99|1.999000e+1|19.990
1234567.891 1234567.891 1234567.891 1234567.891 1,234,567.8910 1.23457e+6|1.234568e+6|1234567.891
1.5E-7 1.5E-7 1.5e-7 0 0.0000 1.5e-7|1.500000e-7|0.000
1.0E-5 1.0E-5 1.0e-5 0 0.0000 1.0e-5|1.000000e-5|0.000
0.0001 0.0001 0.0001 0 0.0001 0.0001|1.000000e-4|0.000
0.0001234 0.0001234 0.0001234 0 0.0001 0.0001234|1.234000e-4|0.000
1.2345678901234E+14 1.2345678901234E+14 1.2345678901234e+14 1.2345678901234E+14 123,456,789,012,345.0000 1.23457e+14|1.234568e+14|123456789012345.000
1.0E+15 1.0E+15 1.0e+15 1.0E+15 999,999,999,999,999.8750 1.0e+15|1.000000e+15|999999999999999.875
1.0E+14 1.0E+14 1.0e+14 1.0E+14 99,999,999,999,999.9844 1.0e+14|1.000000e+14|99999999999999.984
1.0E+15 1.0E+15 1.0e+15 1.0E+15 1,000,000,000,000,000.0000 1.0e+15|1.000000e+15|1000000000000000.000
1.5E+15 1.5E+15 1.5e+15 1.5E+15 1,500,000,000,000,000.0000 1.5e+15|1.500000e+15|1500000000000000.000
1.0E+22 1.0E+22 1.0e+22 1.0E+22 10,000,000,000,000,000,000,000.0000 1.0e+22|1.000000e+22|10000000000000000000000.000
1.0E+23 1.0E+23 1.0e+23 1.0E+23 99,999,999,999,999,991,611,392.0000 1.0e+23|1.000000e+23|99999999999999991611392.000
123.456 123.456 123.456 123.456 123.4560 123.456|1.234560e+2|123.456
0.5 0.5 0.5 0.5 0.5000 0.5|5.000000e-1|0.500
2.5 2.5 2.5 2.5 2.5000 2.5|2.500000e+0|2.500
1.0E-300 1.0E-300 1.0e-300 0 0.0000 1.0e-300|1.000000e-300|0.000
4.9406564584125E-324 4.9406564584125E-324 4.9406564584125e-324 0 0.0000 4.94066e-324|4.940656e-324|0.000
1.7976931348623E+308 1.7976931348623E+308 1.7976931348623e+308 1.7976931348623E+308 179,769,313,486,231,570,814,527,423,731,704,356,798,070,567,525,844,996,598,917,476,803,157,260,780,028,538,760,589,558,632,766,878,171,540,458,953,514,382,464,234,321,326,889,464,182,768,467,546,703,537,516,986,049,910,576,551,282,076,245,490,090,389,328,944,075,868,508,455,133,942,304,583,236,903,222,948,165,808,559,332,123,348,274,797,826,204,144,723,168,738,177,180,919,299,881,250,404,026,184,124,858,368.0000 1.79769e+308|1.797693e+308|179769313486231570814527423731704356798070567525844996598917476803157260780028538760589558632766878171540458953514382464234321326889464182768467546703537516986049910576551282076245490090389328944075868508455133942304583236903222948165808559332123348274797826204144723168738177180919299881250404026184124858368.000
4.35 4.35 4.35 4.35 4.3500 4.35|4.350000e+0|4.350
8.675309 8.675309 8.675309 8.675 8.6753 8.67531|8.675309e+0|8.675
100.01 100.01 100.01 100.01 100.0100 100.01|1.000100e+2|100.010
0.07 0.07 0.07 0.07 0.0700 0.07|7.000000e-2|0.070
1.005 1.005 1.005 1.005 1.0050 1.005|1.005000e+0|1.005
2.675 2.675 2.675 2.675 2.6750 2.675|2.675000e+0|2.675
1.45 1.45 1.45 1.45 1.4500 1.45|1.450000e+0|1.450
9.995 9.995 9.995 9.995 9.9950 9.995|9.995000e+0|9.995
1.0E-6 1.0E-6 1.0e-6 0 0.0000 1.0e-6|1.000000e-6|0.000
1.0E-7 1.0E-7 1.0e-7 0 0.0000 1.0e-7|1.000000e-7|0.000
1.25E-7 1.25E-7 1.25e-7 0 0.0000 1.25e-7|1.250000e-7|0.000
3.1415926535898 3.1415926535898 3.1415926535898 3.142 3.1416 3.14159|3.141593e+0|3.142
2.718281828459 2.718281828459 2.718281828459 2.718 2.7183 2.71828|2.718282e+0|2.718
-3.25 -3.25 -3.25 -3.25 -3.2500 -3.25|-3.250000e+0|-3.250
-0.1 -0.1 -0.1 -0.1 -0.1000 -0.1|-1.000000e-1|-0.100
7.0E-10 7.0E-10 7.0e-10 0 0.0000 7.0e-10|7.000000e-10|0.000
299792.458 299792.458 299792.458 299792.458 299,792.4580 299792|2.997925e+5|299792.458
6.02214076E+23 6.02214076E+23 6.02214076e+23 6.02214076E+23 602,214,075,999,999,987,023,872.0000 6.02214e+23|6.022141e+23|602214075999999987023872.000
1.602176634E-19 1.602176634E-19 1.602176634e-19 0 0.0000 1.60218e-19|1.602177e-19|0.000
0.3 0.3 0.3 0.3 0.3000 0.3|3.000000e-1|0.300
1.21 1.21 1.21 1.21 1.2100 1.21|1.210000e+0|1.210
33.3333 33.3333 33.3333 33.333 33.3333 33.3333|3.333330e+1|33.333
4.0E+14 4.0E+14 4.0e+14 4.0E+14 400,000,000,000,000.5000 4.0e+14|4.000000e+14|400000000000000.500
0.01 0.01 0.01 0.01 0.0100 0.01|1.000000e-2|0.010
0.002 0.002 0.002 0.002 0.0020 0.002|2.000000e-3|0.002
1.1 1.1 1.1 1.1 1.1000 1.1|1.100000e+0|1.100
0.08 0.08 0.08 0.08 0.0800 0.08|8.000000e-2|0.080
0.009 0.009 0.009 0.009 0.0090 0.009|9.000000e-3|0.009
8.8 8.8 8.8 8.8 8.8000 8.8|8.800000e+0|8.800
0.15 0.15 0.15 0.15 0.1500 0.15|1.500000e-1|0.150
0.016 0.016 0.016 0.016 0.0160 0.016|1.600000e-2|0.016
16.5 16.5 16.5 16.5 16.5000 16.5|1.650000e+1|16.500
0.22 0.22 0.22 0.22 0.2200 0.22|2.200000e-1|0.220
0.023 0.023 0.023 0.023 0.0230 0.023|2.300000e-2|0.023
24.2 24.2 24.2 24.2 24.2000 24.2|2.420000e+1|24.200
0.29 0.29 0.29 0.29 0.2900 0.29|2.900000e-1|0.290
0.03 0.03 0.03 0.03 0.0300 0.03|3.000000e-2|0.030
31.9 31.9 31.9 31.9 31.9000 31.9|3.190000e+1|31.900
0.36 0.36 0.36 0.36 0.3600 0.36|3.600000e-1|0.360
0.037 0.037 0.037 0.037 0.0370 0.037|3.700000e-2|0.037
39.6 39.6 39.6 39.6 39.6000 39.6|3.960000e+1|39.600
0.43 0.43 0.43 0.43 0.4300 0.43|4.300000e-1|0.430
0.044 0.044 0.044 0.044 0.0440 0.044|4.400000e-2|0.044
47.3 47.3 47.3 47.3 47.3000 47.3|4.730000e+1|47.300
0.5 0.5 0.5 0.5 0.5000 0.5|5.000000e-1|0.500
0.051 0.051 0.051 0.051 0.0510 0.051|5.100000e-2|0.051
55 55.0 55 55 55.0000 55|5.500000e+1|55.000
0.57 0.57 0.57 0.57 0.5700 0.57|5.700000e-1|0.570
0.058 0.058 0.058 0.058 0.0580 0.058|5.800000e-2|0.058
62.7 62.7 62.7 62.7 62.7000 62.7|6.270000e+1|62.700
0.64 0.64 0.64 0.64 0.6400 0.64|6.400000e-1|0.640
0.065 0.065 0.065 0.065 0.0650 0.065|6.500000e-2|0.065
70.4 70.4 70.4 70.4 70.4000 70.4|7.040000e+1|70.400
0.71 0.71 0.71 0.71 0.7100 0.71|7.100000e-1|0.710
0.072 0.072 0.072 0.072 0.0720 0.072|7.200000e-2|0.072
78.1 78.1 78.1 78.1 78.1000 78.1|7.810000e+1|78.100
0.78 0.78 0.78 0.78 0.7800 0.78|7.800000e-1|0.780
0.079 0.079 0.079 0.079 0.0790 0.079|7.900000e-2|0.079
85.8 85.8 85.8 85.8 85.8000 85.8|8.580000e+1|85.800
0.85 0.85 0.85 0.85 0.8500 0.85|8.500000e-1|0.850
0.086 0.086 0.086 0.086 0.0860 0.086|8.600000e-2|0.086
93.5 93.5 93.5 93.5 93.5000 93.5|9.350000e+1|93.500
0.92 0.92 0.92 0.92 0.9200 0.92|9.200000e-1|0.920
0.093 0.093 0.093 0.093 0.0930 0.093|9.300000e-2|0.093
101.2 101.2 101.2 101.2 101.2000 101.2|1.012000e+2|101.200
0.99 0.99 0.99 0.99 0.9900 0.99|9.900000e-1|0.990
0.1 0.1 0.1 0.1 0.1000 0.1|1.000000e-1|0.100
108.9 108.9 108.9 108.9 108.9000 108.9|1.089000e+2|108.900
1.06 1.06 1.06 1.06 1.0600 1.06|1.060000e+0|1.060
0.107 0.107 0.107 0.107 0.1070 0.107|1.070000e-1|0.107
116.6 116.6 116.6 116.6 116.6000 116.6|1.166000e+2|116.600
1.13 1.13 1.13 1.13 1.1300 1.13|1.130000e+0|1.130
0.114 0.114 0.114 0.114 0.1140 0.114|1.140000e-1|0.114
124.3 124.3 124.3 124.3 124.3000 124.3|1.243000e+2|124.300
1.2 1.2 1.2 1.2 1.2000 1.2|1.200000e+0|1.200
0.121 0.121 0.121 0.121 0.1210 0.121|1.210000e-1|0.121
132 132.0 132 132 132.0000 132|1.320000e+2|132.000
1.27 1.27 1.27 1.27 1.2700 1.27|1.270000e+0|1.270
0.128 0.128 0.128 0.128 0.1280 0.128|1.280000e-1|0.128
139.7 139.7 139.7 139.7 139.7000 139.7|1.397000e+2|139.700
1.34 1.34 1.34 1.34 1.3400 1.34|1.340000e+0|1.340
0.135 0.135 0.135 0.135 0.1350 0.135|1.350000e-1|0.135
147.4 147.4 147.4 147.4 147.4000 147.4|1.474000e+2|147.400
1.41 1.41 1.41 1.41 1.4100 1.41|1.410000e+0|1.410
0.142 0.142 0.142 0.142 0.1420 0.142|1.420000e-1|0.142
155.1 155.1 155.1 155.1 155.1000 155.1|1.551000e+2|155.100
1.48 1.48 1.48 1.48 1.4800 1.48|1.480000e+0|1.480
0.149 0.149 0.149 0.149 0.1490 0.149|1.490000e-1|0.149
162.8 162.8 162.8 162.8 162.8000 162.8|1.628000e+2|162.800
1.55 1.55 1.55 1.55 1.5500 1.55|1.550000e+0|1.550
0.156 0.156 0.156 0.156 0.1560 0.156|1.560000e-1|0.156
170.5 170.5 170.5 170.5 170.5000 170.5|1.705000e+2|170.500
1.62 1.62 1.62 1.62 1.6200 1.62|1.620000e+0|1.620
0.163 0.163 0.163 0.163 0.1630 0.163|1.630000e-1|0.163
178.2 178.2 178.2 178.2 178.2000 178.2|1.782000e+2|178.200
1.69 1.69 1.69 1.69 1.6900 1.69|1.690000e+0|1.690
0.17 0.17 0.17 0.17 0.1700 0.17|1.700000e-1|0.170
185.9 185.9 185.9 185.9 185.9000 185.9|1.859000e+2|185.900
1.76 1.76 1.76 1.76 1.7600 1.76|1.760000e+0|1.760
0.177 0.177 0.177 0.177 0.1770 0.177|1.770000e-1|0.177
193.6 193.6 193.6 193.6 193.6000 193.6|1.936000e+2|193.600
1.83 1.83 1.83 1.83 1.8300 1.83|1.830000e+0|1.830
0.184 0.184 0.184 0.184 0.1840 0.184|1.840000e-1|0.184
201.3 201.3 201.3 201.3 201.3000 201.3|2.013000e+2|201.300
1.9 1.9 1.9 1.9 1.9000 1.9|1.900000e+0|1.900
0.191 0.191 0.191 0.191 0.1910 0.191|1.910000e-1|0.191
209 209.0 209 209 209.0000 209|2.090000e+2|209.000
1.97 1.97 1.97 1.97 1.9700 1.97|1.970000e+0|1.970
0.198 0.198 0.198 0.198 0.1980 0.198|1.980000e-1|0.198
216.7 216.7 216.7 216.7 216.7000 216.7|2.167000e+2|216.700
2.04 2.04 2.04 2.04 2.0400 2.04|2.040000e+0|2.040
0.205 0.205 0.205 0.205 0.2050 0.205|2.050000e-1|0.205
224.4 224.4 224.4 224.4 224.4000 224.4|2.244000e+2|224.400
2.11 2.11 2.11 2.11 2.1100 2.11|2.110000e+0|2.110
0.212 0.212 0.212 0.212 0.2120 0.212|2.120000e-1|0.212
232.1 232.1 232.1 232.1 232.1000 232.1|2.321000e+2|232.100
2.18 2.18 2.18 2.18 2.1800 2.18|2.180000e+0|2.180
0.219 0.219 0.219 0.219 0.2190 0.219|2.190000e-1|0.219
239.8 239.8 239.8 239.8 239.8000 239.8|2.398000e+2|239.800
2.25 2.25 2.25 2.25 2.2500 2.25|2.250000e+0|2.250
0.226 0.226 0.226 0.226 0.2260 0.226|2.260000e-1|0.226
247.5 247.5 247.5 247.5 247.5000 247.5|2.475000e+2|247.500
2.32 2.32 2.32 2.32 2.3200 2.32|2.320000e+0|2.320
0.233 0.233 0.233 0.233 0.2330 0.233|2.330000e-1|0.233
255.2 255.2 255.2 255.2 255.2000 255.2|2.552000e+2|255.200
2.39 2.39 2.39 2.39 2.3900 2.39|2.390000e+0|2.390
0.24 0.24 0.24 0.24 0.2400 0.24|2.400000e-1|0.240
262.9 262.9 262.9 262.9 262.9000 262.9|2.629000e+2|262.900
2.46 2.46 2.46 2.46 2.4600 2.46|2.460000e+0|2.460
0.247 0.247 0.247 0.247 0.2470 0.247|2.470000e-1|0.247
270.6 270.6 270.6 270.6 270.6000 270.6|2.706000e+2|270.600
2.53 2.53 2.53 2.53 2.5300 2.53|2.530000e+0|2.530
0.254 0.254 0.254 0.254 0.2540 0.254|2.540000e-1|0.254
278.3 278.3 278.3 278.3 278.3000 278.3|2.783000e+2|278.300
2.6 2.6 2.6 2.6 2.6000 2.6|2.600000e+0|2.600
0.261 0.261 0.261 0.261 0.2610 0.261|2.610000e-1|0.261
286 286.0 286 286 286.0000 286|2.860000e+2|286.000
2.67 2.67 2.67 2.67 2.6700 2.67|2.670000e+0|2.670
0.268 0.268 0.268 0.268 0.2680 0.268|2.680000e-1|0.268
293.7 293.7 293.7 293.7 293.7000 293.7|2.937000e+2|293.700
2.74 2.74 2.74 2.74 2.7400 2.74|2.740000e+0|2.740
0.275 0.275 0.275 0.275 0.2750 0.275|2.750000e-1|0.275
301.4 301.4 301.4 301.4 301.4000 301.4|3.014000e+2|301.400
2.81 2.81 2.81 2.81 2.8100 2.81|2.810000e+0|2.810
0.282 0.282 0.282 0.282 0.2820 0.282|2.820000e-1|0.282
309.1 309.1 309.1 309.1 309.1000 309.1|3.091000e+2|309.100
2.88 2.88 2.88 2.88 2.8800 2.88|2.880000e+0|2.880
0.289 0.289 0.289 0.289 0.2890 0.289|2.890000e-1|0.289
316.8 316.8 316.8 316.8 316.8000 316.8|3.168000e+2|316.800
2.95 2.95 2.95 2.95 2.9500 2.95|2.950000e+0|2.950
0.296 0.296 0.296 0.296 0.2960 0.296|2.960000e-1|0.296
324.5 324.5 324.5 324.5 324.5000 324.5|3.245000e+2|324.500
array(8) {
  [0]=>
  float(3.25)
  [1]=>
  float(0.1)
  [2]=>
  float(0.2)
  [3]=>
  float(0.3)
  [4]=>
  float(0.3)
  [5]=>
  float(0.33333333333333)
  [6]=>
  float(0.66666666666667)
  [7]=>
  float(19.99)
}
3.25 3.25 3.25 3.25 3.2500 3.25|3.250000e+0|3.250
0.10000000000000001 0.10000000000000001 0.10000000000000001 0.10000000000000001 0.1000 0.1|1.000000e-1|0.100
0.20000000000000001 0.20000000000000001 0.20000000000000001 0.20000000000000001 0.2000 0.2|2.000000e-1|0.200
0.30000000000000004 0.30000000000000004 0.30000000000000004 0.29999999999999999 0.3000 0.3|3.000000e-1|0.300
0.30000000000000004 0.30000000000000004 0.30000000000000004 0.29999999999999999 0.3000 0.3|3.000000e-1|0.300
0.33333333333333331 0.33333333333333331 0.33333333333333331 0.33300000000000002 0.3333 0.333333|3.333333e-1|0.333
0.66666666666666663 0.66666666666666663 0.66666666666666663 0.66700000000000004 0.6667 0.666667|6.666667e-1|0.667
19.989999999999998 19.989999999999998 19.989999999999998 19.989999999999998 19.9900 19.99|1.999000e+1|19.990
1234567.8910000001 1234567.8910000001 1234567.8910000001 1234567.8910000001 1,234,567.8910 1.23457e+6|1.234568e+6|1234567.891
1.4999999999999999E-7 1.4999999999999999E-7 1.4999999999999999e-7 0 0.0000 1.5e-7|1.500000e-7|0.000
1.0000000000000001E-5 1.0000000000000001E-5 1.0000000000000001e-5 0 0.0000 1.0e-5|1.000000e-5|0.000
0.0001 0.0001 0.0001 0 0.0001 0.0001|1.000000e-4|0.000
0.00012339999999999999 0.00012339999999999999 0.00012339999999999999 0 0.0001 0.0001234|1.234000e-4|0.000
123456789012345 123456789012345.0 123456789012345 123456789012345 123,456,789,012,345.0000 1.23457e+14|1.234568e+14|123456789012345.000
999999999999999.88 999999999999999.88 999999999999999.88 999999999999999.88 999,999,999,999,999.8750 1.0e+15|1.000000e+15|999999999999999.875
99999999999999.984 99999999999999.984 99999999999999.984 99999999999999.984 99,999,999,999,999.9844 1.0e+14|1.000000e+14|99999999999999.984
1000000000000000 1000000000000000.0 1000000000000000 1000000000000000 1,000,000,000,000,000.0000 1.0e+15|1.000000e+15|1000000000000000.000
1500000000000000 1500000000000000.0 1500000000000000 1500000000000000 1,500,000,000,000,000.0000 1.5e+15|1.500000e+15|1500000000000000.000
1.0E+22 1.0E+22 1.0e+22 1.0E+22 10,000,000,000,000,000,000,000.0000 1.0e+22|1.000000e+22|10000000000000000000000.000
9.9999999999999992E+22 9.9999999999999992E+22 9.9999999999999992e+22 9.9999999999999992E+22 99,999,999,999,999,991,611,392.0000 1.0e+23|1.000000e+23|99999999999999991611392.000
123.456 123.456 123.456 123.456 123.4560 123.456|1.234560e+2|123.456
0.5 0.5 0.5 0.5 0.5000 0.5|5.000000e-1|0.500
2.5 2.5 2.5 2.5 2.5000 2.5|2.500000e+0|2.500
1.0E-300 1.0E-300 1.0e-300 0 0.0000 1.0e-300|1.000000e-300|0.000
4.9406564584124654E-324 4.9406564584124654E-324 4.9406564584124654e-324 0 0.0000 4.94066e-324|4.940656e-324|0.000
1.7976931348623157E+308 1.7976931348623157E+308 1.7976931348623157e+308 1.7976931348623157E+308 179,769,313,486,231,570,814,527,423,731,704,356,798,070,567,525,844,996,598,917,476,803,157,260,780,028,538,760,589,558,632,766,878,171,540,458,953,514,382,464,234,321,326,889,464,182,768,467,546,703,537,516,986,049,910,576,551,282,076,245,490,090,389,328,944,075,868,508,455,133,942,304,583,236,903,222,948,165,808,559,332,123,348,274,797,826,204,144,723,168,738,177,180,919,299,881,250,404,026,184,124,858,368.0000 1.79769e+308|1.797693e+308|179769313486231570814527423731704356798070567525844996598917476803157260780028538760589558632766878171540458953514382464234321326889464182768467546703537516986049910576551282076245490090389328944075868508455133942304583236903222948165808559332123348274797826204144723168738177180919299881250404026184124858368.000
4.3499999999999996 4.3499999999999996 4.3499999999999996 4.3499999999999996 4.3500 4.35|4.350000e+0|4.350
8.6753090000000004 8.6753090000000004 8.6753090000000004 8.6750000000000007 8.6753 8.67531|8.675309e+0|8.675
100.01000000000001 100.01000000000001 100.01000000000001 100.01000000000001 100.0100 100.01|1.000100e+2|100.010
0.070000000000000007 0.070000000000000007 0.070000000000000007 0.070000000000000007 0.0700 0.07|7.000000e-2|0.070
1.0049999999999999 1.0049999999999999 1.0049999999999999 1.0049999999999999 1.0050 1.005|1.005000e+0|1.005
2.6749999999999998 2.6749999999999998 2.6749999999999998 2.6749999999999998 2.6750 2.675|2.675000e+0|2.675
1.45 1.45 1.45 1.45 1.4500 1.45|1.450000e+0|1.450
9.9949999999999992 9.9949999999999992 9.9949999999999992 9.9949999999999992 9.9950 9.995|9.995000e+0|9.995
9.9999999999999995E-7 9.9999999999999995E-7 9.9999999999999995e-7 0 0.0000 1.0e-6|1.000000e-6|0.000
9.9999999999999995E-8 9.9999999999999995E-8 9.9999999999999995e-8 0 0.0000 1.0e-7|1.000000e-7|0.000
1.2499999999999999E-7 1.2499999999999999E-7 1.2499999999999999e-7 0 0.0000 1.25e-7|1.250000e-7|0.000
3.1415926535897931 3.1415926535897931 3.1415926535897931 3.1419999999999999 3.1416 3.14159|3.141593e+0|3.142
2.7182818284590451 2.7182818284590451 2.7182818284590451 2.718 2.7183 2.71828|2.718282e+0|2.718
-3.25 -3.25 -3.25 -3.25 -3.2500 -3.25|-3.250000e+0|-3.250
-0.10000000000000001 -0.10000000000000001 -0.10000000000000001 -0.10000000000000001 -0.1000 -0.1|-1.000000e-1|-0.100
6.9999999999999996E-10 6.9999999999999996E-10 6.9999999999999996e-10 0 0.0000 7.0e-10|7.000000e-10|0.000
299792.45799999998 299792.45799999998 299792.45799999998 299792.45799999998 299,792.4580 299792|2.997925e+5|299792.458
6.0221407599999999E+23 6.0221407599999999E+23 6.0221407599999999e+23 6.0221407599999999E+23 602,214,075,999,999,987,023,872.0000 6.02214e+23|6.022141e+23|602214075999999987023872.000
1.6021766339999999E-19 1.6021766339999999E-19 1.6021766339999999e-19 0 0.0000 1.60218e-19|1.602177e-19|0.000
0.30000000000000004 0.30000000000000004 0.30000000000000004 0.29999999999999999 0.3000 0.3|3.000000e-1|0.300
1.2100000000000002 1.2100000000000002 1.2100000000000002 1.21 1.2100 1.21|1.210000e+0|1.210
33.333300000000001 33.333300000000001 33.333300000000001 33.332999999999998 33.3333 33.3333|3.333330e+1|33.333
400000000000000.5 400000000000000.5 400000000000000.5 400000000000000.5 400,000,000,000,000.5000 4.0e+14|4.000000e+14|400000000000000.500
0.01 0.01 0.01 0.01 0.0100 0.01|1.000000e-2|0.010
0.002 0.002 0.002 0.002 0.0020 0.002|2.000000e-3|0.002
1.1000000000000001 1.1000000000000001 1.1000000000000001 1.1000000000000001 1.1000 1.1|1.100000e+0|1.100
0.080000000000000002 0.080000000000000002 0.080000000000000002 0.080000000000000002 0.0800 0.08|8.000000e-2|0.080
0.0090000000000000011 0.0090000000000000011 0.0090000000000000011 0.0089999999999999993 0.0090 0.009|9.000000e-3|0.009
8.8000000000000007 8.8000000000000007 8.8000000000000007 8.8000000000000007 8.8000 8.8|8.800000e+0|8.800
0.14999999999999999 0.14999999999999999 0.14999999999999999 0.14999999999999999 0.1500 0.15|1.500000e-1|0.150
0.016 0.016 0.016 0.016 0.0160 0.016|1.600000e-2|0.016
16.5 16.5 16.5 16.5 16.5000 16.5|1.650000e+1|16.500
0.22 0.22 0.22 0.22 0.2200 0.22|2.200000e-1|0.220
0.023 0.023 0.023 0.023 0.0230 0.023|2.300000e-2|0.023
24.200000000000003 24.200000000000003 24.200000000000003 24.199999999999999 24.2000 24.2|2.420000e+1|24.200
0.28999999999999998 0.28999999999999998 0.28999999999999998 0.28999999999999998 0.2900 0.29|2.900000e-1|0.290
0.030000000000000002 0.030000000000000002 0.030000000000000002 0.029999999999999999 0.0300 0.03|3.000000e-2|0.030
31.900000000000002 31.900000000000002 31.900000000000002 31.899999999999999 31.9000 31.9|3.190000e+1|31.900
0.35999999999999999 0.35999999999999999 0.35999999999999999 0.35999999999999999 0.3600 0.36|3.600000e-1|0.360
0.036999999999999998 0.036999999999999998 0.036999999999999998 0.036999999999999998 0.0370 0.037|3.700000e-2|0.037
39.600000000000001 39.600000000000001 39.600000000000001 39.600000000000001 39.6000 39.6|3.960000e+1|39.600
0.42999999999999999 0.42999999999999999 0.42999999999999999 0.42999999999999999 0.4300 0.43|4.300000e-1|0.430
0.043999999999999997 0.043999999999999997 0.043999999999999997 0.043999999999999997 0.0440 0.044|4.400000e-2|0.044
47.300000000000004 47.300000000000004 47.300000000000004 47.299999999999997 47.3000 47.3|4.730000e+1|47.300
0.5 0.5 0.5 0.5 0.5000 0.5|5.000000e-1|0.500
0.051000000000000004 0.051000000000000004 0.051000000000000004 0.050999999999999997 0.0510 0.051|5.100000e-2|0.051
55.000000000000007 55.000000000000007 55.000000000000007 55 55.0000 55|5.500000e+1|55.000
0.56999999999999995 0.56999999999999995 0.56999999999999995 0.56999999999999995 0.5700 0.57|5.700000e-1|0.570
0.058000000000000003 0.058000000000000003 0.058000000000000003 0.058000000000000003 0.0580 0.058|5.800000e-2|0.058
62.700000000000003 62.700000000000003 62.700000000000003 62.700000000000003 62.7000 62.7|6.270000e+1|62.700
0.64000000000000001 0.64000000000000001 0.64000000000000001 0.64000000000000001 0.6400 0.64|6.400000e-1|0.640
0.065000000000000002 0.065000000000000002 0.065000000000000002 0.065000000000000002 0.0650 0.065|6.500000e-2|0.065
70.400000000000006 70.400000000000006 70.400000000000006 70.400000000000006 70.4000 70.4|7.040000e+1|70.400
0.70999999999999996 0.70999999999999996 0.70999999999999996 0.70999999999999996 0.7100 0.71|7.100000e-1|0.710
0.071999999999999995 0.071999999999999995 0.071999999999999995 0.071999999999999995 0.0720 0.072|7.200000e-2|0.072
78.100000000000009 78.100000000000009 78.100000000000009 78.099999999999994 78.1000 78.1|7.810000e+1|78.100
0.78000000000000003 0.78000000000000003 0.78000000000000003 0.78000000000000003 0.7800 0.78|7.800000e-1|0.780
0.079000000000000001 0.079000000000000001 0.079000000000000001 0.079000000000000001 0.0790 0.079|7.900000e-2|0.079
85.800000000000011 85.800000000000011 85.800000000000011 85.799999999999997 85.8000 85.8|8.580000e+1|85.800
0.84999999999999998 0.84999999999999998 0.84999999999999998 0.84999999999999998 0.8500 0.85|8.500000e-1|0.850
0.086000000000000007 0.086000000000000007 0.086000000000000007 0.085999999999999993 0.0860 0.086|8.600000e-2|0.086
93.500000000000014 93.500000000000014 93.500000000000014 93.5 93.5000 93.5|9.350000e+1|93.500
0.92000000000000004 0.92000000000000004 0.92000000000000004 0.92000000000000004 0.9200 0.92|9.200000e-1|0.920
0.092999999999999999 0.092999999999999999 0.092999999999999999 0.092999999999999999 0.0930 0.093|9.300000e-2|0.093
101.2 101.2 101.2 101.2 101.2000 101.2|1.012000e+2|101.200
0.98999999999999999 0.98999999999999999 0.98999999999999999 0.98999999999999999 0.9900 0.99|9.900000e-1|0.990
0.10000000000000001 0.10000000000000001 0.10000000000000001 0.10000000000000001 0.1000 0.1|1.000000e-1|0.100
108.90000000000001 108.90000000000001 108.90000000000001 108.90000000000001 108.9000 108.9|1.089000e+2|108.900
1.0600000000000001 1.0600000000000001 1.0600000000000001 1.0600000000000001 1.0600 1.06|1.060000e+0|1.060
0.107 0.107 0.107 0.107 0.1070 0.107|1.070000e-1|0.107
116.60000000000001 116.60000000000001 116.60000000000001 116.59999999999999 116.6000 116.6|1.166000e+2|116.600
1.1299999999999999 1.1299999999999999 1.1299999999999999 1.1299999999999999 1.1300 1.13|1.130000e+0|1.130
0.114 0.114 0.114 0.114 0.1140 0.114|1.140000e-1|0.114
124.30000000000001 124.30000000000001 124.30000000000001 124.3 124.3000 124.3|1.243000e+2|124.300
1.2 1.2 1.2 1.2 1.2000 1.2|1.200000e+0|1.200
0.121 0.121 0.121 0.121 0.1210 0.121|1.210000e-1|0.121
132 132.0 132 132 132.0000 132|1.320000e+2|132.000
1.27 1.27 1.27 1.27 1.2700 1.27|1.270000e+0|1.270
0.128 0.128 0.128 0.128 0.1280 0.128|1.280000e-1|0.128
139.70000000000002 139.70000000000002 139.70000000000002 139.69999999999999 139.7000 139.7|1.397000e+2|139.700
1.3400000000000001 1.3400000000000001 1.3400000000000001 1.3400000000000001 1.3400 1.34|1.340000e+0|1.340
0.13500000000000001 0.13500000000000001 0.13500000000000001 0.13500000000000001 0.1350 0.135|1.350000e-1|0.135
147.40000000000001 147.40000000000001 147.40000000000001 147.40000000000001 147.4000 147.4|1.474000e+2|147.400
1.4099999999999999 1.4099999999999999 1.4099999999999999 1.4099999999999999 1.4100 1.41|1.410000e+0|1.410
0.14199999999999999 0.14199999999999999 0.14199999999999999 0.14199999999999999 0.1420 0.142|1.420000e-1|0.142
155.10000000000002 155.10000000000002 155.10000000000002 155.09999999999999 155.1000 155.1|1.551000e+2|155.100
1.48 1.48 1.48 1.48 1.4800 1.48|1.480000e+0|1.480
0.14899999999999999 0.14899999999999999 0.14899999999999999 0.14899999999999999 0.1490 0.149|1.490000e-1|0.149
162.80000000000001 162.80000000000001 162.80000000000001 162.80000000000001 162.8000 162.8|1.628000e+2|162.800
1.55 1.55 1.55 1.55 1.5500 1.55|1.550000e+0|1.550
0.156 0.156 0.156 0.156 0.1560 0.156|1.560000e-1|0.156
170.5 170.5 170.5 170.5 170.5000 170.5|1.705000e+2|170.500
1.6200000000000001 1.6200000000000001 1.6200000000000001 1.6200000000000001 1.6200 1.62|1.620000e+0|1.620
0.16300000000000001 0.16300000000000001 0.16300000000000001 0.16300000000000001 0.1630 0.163|1.630000e-1|0.163
178.20000000000002 178.20000000000002 178.20000000000002 178.19999999999999 178.2000 178.2|1.782000e+2|178.200
1.6899999999999999 1.6899999999999999 1.6899999999999999 1.6899999999999999 1.6900 1.69|1.690000e+0|1.690
0.17000000000000001 0.17000000000000001 0.17000000000000001 0.17000000000000001 0.1700 0.17|1.700000e-1|0.170
185.90000000000001 185.90000000000001 185.90000000000001 185.90000000000001 185.9000 185.9|1.859000e+2|185.900
1.76 1.76 1.76 1.76 1.7600 1.76|1.760000e+0|1.760
0.17699999999999999 0.17699999999999999 0.17699999999999999 0.17699999999999999 0.1770 0.177|1.770000e-1|0.177
193.60000000000002 193.60000000000002 193.60000000000002 193.59999999999999 193.6000 193.6|1.936000e+2|193.600
1.8300000000000001 1.8300000000000001 1.8300000000000001 1.8300000000000001 1.8300 1.83|1.830000e+0|1.830
0.184 0.184 0.184 0.184 0.1840 0.184|1.840000e-1|0.184
201.30000000000001 201.30000000000001 201.30000000000001 201.30000000000001 201.3000 201.3|2.013000e+2|201.300
1.8999999999999999 1.8999999999999999 1.8999999999999999 1.8999999999999999 1.9000 1.9|1.900000e+0|1.900
0.191 0.191 0.191 0.191 0.1910 0.191|1.910000e-1|0.191
209.00000000000003 209.00000000000003 209.00000000000003 209 209.0000 209|2.090000e+2|209.000
1.97 1.97 1.97 1.97 1.9700 1.97|1.970000e+0|1.970
0.19800000000000001 0.19800000000000001 0.19800000000000001 0.19800000000000001 0.1980 0.198|1.980000e-1|0.198
216.70000000000002 216.70000000000002 216.70000000000002 216.69999999999999 216.7000 216.7|2.167000e+2|216.700
2.04 2.04 2.04 2.04 2.0400 2.04|2.040000e+0|2.040
0.20499999999999999 0.20499999999999999 0.20499999999999999 0.20499999999999999 0.2050 0.205|2.050000e-1|0.205
224.40000000000001 224.40000000000001 224.40000000000001 224.40000000000001 224.4000 224.4|2.244000e+2|224.400
2.1099999999999999 2.1099999999999999 2.1099999999999999 2.1099999999999999 2.1100 2.11|2.110000e+0|2.110
0.21199999999999999 0.21199999999999999 0.21199999999999999 0.21199999999999999 0.2120 0.212|2.120000e-1|0.212
232.10000000000002 232.10000000000002 232.10000000000002 232.09999999999999 232.1000 232.1|2.321000e+2|232.100
2.1800000000000002 2.1800000000000002 2.1800000000000002 2.1800000000000002 2.1800 2.18|2.180000e+0|2.180
0.219 0.219 0.219 0.219 0.2190 0.219|2.190000e-1|0.219
239.80000000000001 239.80000000000001 239.80000000000001 239.80000000000001 239.8000 239.8|2.398000e+2|239.800
2.25 2.25 2.25 2.25 2.2500 2.25|2.250000e+0|2.250
0.22600000000000001 0.22600000000000001 0.22600000000000001 0.22600000000000001 0.2260 0.226|2.260000e-1|0.226
247.50000000000003 247.50000000000003 247.50000000000003 247.5 247.5000 247.5|2.475000e+2|247.500
2.3199999999999998 2.3199999999999998 2.3199999999999998 2.3199999999999998 2.3200 2.32|2.320000e+0|2.320
0.23300000000000001 0.23300000000000001 0.23300000000000001 0.23300000000000001 0.2330 0.233|2.330000e-1|0.233
255.20000000000002 255.20000000000002 255.20000000000002 255.19999999999999 255.2000 255.2|2.552000e+2|255.200
2.3900000000000001 2.3900000000000001 2.3900000000000001 2.3900000000000001 2.3900 2.39|2.390000e+0|2.390
0.23999999999999999 0.23999999999999999 0.23999999999999999 0.23999999999999999 0.2400 0.24|2.400000e-1|0.240
262.90000000000003 262.90000000000003 262.90000000000003 262.89999999999998 262.9000 262.9|2.629000e+2|262.900
2.46 2.46 2.46 2.46 2.4600 2.46|2.460000e+0|2.460
0.247 0.247 0.247 0.247 0.2470 0.247|2.470000e-1|0.247
270.60000000000002 270.60000000000002 270.60000000000002 270.60000000000002 270.6000 270.6|2.706000e+2|270.600
2.5299999999999998 2.5299999999999998 2.5299999999999998 2.5299999999999998 2.5300 2.53|2.530000e+0|2.530
0.254 0.254 0.254 0.254 0.2540 0.254|2.540000e-1|0.254
278.30000000000001 278.30000000000001 278.30000000000001 278.30000000000001 278.3000 278.3|2.783000e+2|278.300
2.6000000000000001 2.6000000000000001 2.6000000000000001 2.6000000000000001 2.6000 2.6|2.600000e+0|2.600
0.26100000000000001 0.26100000000000001 0.26100000000000001 0.26100000000000001 0.2610 0.261|2.610000e-1|0.261
286 286.0 286 286 286.0000 286|2.860000e+2|286.000
2.6699999999999999 2.6699999999999999 2.6699999999999999 2.6699999999999999 2.6700 2.67|2.670000e+0|2.670
0.26800000000000002 0.26800000000000002 0.26800000000000002 0.26800000000000002 0.2680 0.268|2.680000e-1|0.268
293.70000000000005 293.70000000000005 293.70000000000005 293.69999999999999 293.7000 293.7|2.937000e+2|293.700
2.7400000000000002 2.7400000000000002 2.7400000000000002 2.7400000000000002 2.7400 2.74|2.740000e+0|2.740
0.27500000000000002 0.27500000000000002 0.27500000000000002 0.27500000000000002 0.2750 0.275|2.750000e-1|0.275
301.40000000000003 301.40000000000003 301.40000000000003 301.39999999999998 301.4000 301.4|3.014000e+2|301.400
2.8100000000000001 2.8100000000000001 2.8100000000000001 2.8100000000000001 2.8100 2.81|2.810000e+0|2.810
0.28200000000000003 0.28200000000000003 0.28200000000000003 0.28199999999999997 0.2820 0.282|2.820000e-1|0.282
309.10000000000002 309.10000000000002 309.10000000000002 309.10000000000002 309.1000 309.1|3.091000e+2|309.100
2.8799999999999999 2.8799999999999999 2.8799999999999999 2.8799999999999999 2.8800 2.88|2.880000e+0|2.880
0.28899999999999998 0.28899999999999998 0.28899999999999998 0.28899999999999998 0.2890 0.289|2.890000e-1|0.289
316.80000000000001 316.80000000000001 316.80000000000001 316.80000000000001 316.8000 316.8|3.168000e+2|316.800
2.9500000000000002 2.9500000000000002 2.9500000000000002 2.9500000000000002 2.9500 2.95|2.950000e+0|2.950
0.29599999999999999 0.29599999999999999 0.29599999999999999 0.29599999999999999 0.2960 0.296|2.960000e-1|0.296
324.5 324.5 324.5 324.5 324.5000 324.5|3.245000e+2|324.500
array(8) {
  [0]=>
  float(3.25)
  [1]=>
  float(0.10000000000000001)
  [2]=>
  float(0.20000000000000001)
  [3]=>
  float(0.30000000000000004)
  [4]=>
  float(0.30000000000000004)
  [5]=>
  float(0.33333333333333331)
  [6]=>
  float(0.66666666666666663)
  [7]=>
  float(19.989999999999998)
}
3.25 3.25 3.25 3.25 3.2500 3.25|3.250000e+0|3.250
0.1 0.1 0.1 0.1 0.1000 0.1|1.000000e-1|0.100
0.2 0.2 0.2 0.2 0.2000 0.2|2.000000e-1|0.200
0.30000000000000004 0.30000000000000004 0.30000000000000004 0.3 0.3000 0.3|3.000000e-1|0.300
0.30000000000000004 0.30000000000000004 0.30000000000000004 0.3 0.3000 0.3|3.000000e-1|0.300
0.3333333333333333 0.3333333333333333 0.3333333333333333 0.333 0.3333 0.333333|3.333333e-1|0.333
0.6666666666666666 0.6666666666666666 0.6666666666666666 0.667 0.6667 0.666667|6.666667e-1|0.667
19.99 19.99 19.99 19.99 19.9900 19.99|1.999000e+1|19.990
1234567.891 1234567.891 1234567.891 1234567.891 1,234,567.8910 1.23457e+6|1.234568e+6|1234567.891
1.5E-7 1.5E-7 1.5e-7 0 0.0000 1.5e-7|1.500000e-7|0.000
1.0E-5 1.0E-5 1.0e-5 0 0.0000 1.0e-5|1.000000e-5|0.000
0.0001 0.0001 0.0001 0 0.0001 0.0001|1.000000e-4|0.000
0.0001234 0.0001234 0.0001234 0 0.0001 0.0001234|1.234000e-4|0.000
123456789012345 123456789012345.0 123456789012345 123456789012345 123,456,789,012,345.0000 1.23457e+14|1.234568e+14|123456789012345.000
999999999999999.9 999999999999999.9 999999999999999.9 999999999999999.9 999,999,999,999,999.8750 1.0e+15|1.000000e+15|999999999999999.875
99999999999999.98 99999999999999.98 99999999999999.98 99999999999999.98 99,999,999,999,999.9844 1.0e+14|1.000000e+14|99999999999999.984
1000000000000000 1000000000000000.0 1000000000000000 1000000000000000 1,000,000,000,000,000.0000 1.0e+15|1.000000e+15|1000000000000000.000
1500000000000000 1500000000000000.0 1500000000000000 1500000000000000 1,500,000,000,000,000.0000 1.5e+15|1.500000e+15|1500000000000000.000
1.0E+22 1.0E+22 1.0e+22 1.0E+22 10,000,000,000,000,000,000,000.0000 1.0e+22|1.000000e+22|10000000000000000000000.000
1.0E+23 1.0E+23 1.0e+23 1.0E+23 99,999,999,999,999,991,611,392.0000 1.0e+23|1.000000e+23|99999999999999991611392.000
123.456 123.456 123.456 123.456 123.4560 123.456|1.234560e+2|123.456
0.5 0.5 0.5 0.5 0.5000 0.5|5.000000e-1|0.500
2.5 2.5 2.5 2.5 2.5000 2.5|2.500000e+0|2.500
1.0E-300 1.0E-300 1.0e-300 0 0.0000 1.0e-300|1.000000e-300|0.000
5.0E-324 5.0E-324 5.0e-324 0 0.0000 4.94066e-324|4.940656e-324|0.000
1.7976931348623157E+308 1.7976931348623157E+308 1.7976931348623157e+308 1.7976931348623157E+308 179,769,313,486,231,570,814,527,423,731,704,356,798,070,567,525,844,996,598,917,476,803,157,260,780,028,538,760,589,558,632,766,878,171,540,458,953,514,382,464,234,321,326,889,464,182,768,467,546,703,537,516,986,049,910,576,551,282,076,245,490,090,389,328,944,075,868,508,455,133,942,304,583,236,903,222,948,165,808,559,332,123,348,274,797,826,204,144,723,168,738,177,180,919,299,881,250,404,026,184,124,858,368.0000 1.79769e+308|1.797693e+308|179769313486231570814527423731704356798070567525844996598917476803157260780028538760589558632766878171540458953514382464234321326889464182768467546703537516986049910576551282076245490090389328944075868508455133942304583236903222948165808559332123348274797826204144723168738177180919299881250404026184124858368.000
4.35 4.35 4.35 4.35 4.3500 4.35|4.350000e+0|4.350
8.675309 8.675309 8.675309 8.675 8.6753 8.67531|8.675309e+0|8.675
100.01 100.01 100.01 100.01 100.0100 100.01|1.000100e+2|100.010
0.07 0.07 0.07 0.07 0.0700 0.07|7.000000e-2|0.070
1.005 1.005 1.005 1.005 1.0050 1.005|1.005000e+0|1.005
2.675 2.675 2.675 2.675 2.6750 2.675|2.675000e+0|2.675
1.45 1.45 1.45 1.45 1.4500 1.45|1.450000e+0|1.450
9.995 9.995 9.995 9.995 9.9950 9.995|9.995000e+0|9.995
1.0E-6 1.0E-6 1.0e-6 0 0.0000 1.0e-6|1.000000e-6|0.000
1.0E-7 1.0E-7 1.0e-7 0 0.0000 1.0e-7|1.000000e-7|0.000
1.25E-7 1.25E-7 1.25e-7 0 0.0000 1.25e-7|1.250000e-7|0.000
3.141592653589793 3.141592653589793 3.141592653589793 3.142 3.1416 3.14159|3.141593e+0|3.142
2.718281828459045 2.718281828459045 2.718281828459045 2.718 2.7183 2.71828|2.718282e+0|2.718
-3.25 -3.25 -3.25 -3.25 -3.2500 -3.25|-3.250000e+0|-3.250
-0.1 -0.1 -0.1 -0.1 -0.1000 -0.1|-1.000000e-1|-0.100
7.0E-10 7.0E-10 7.0e-10 0 0.0000 7.0e-10|7.000000e-10|0.000
299792.458 299792.458 299792.458 299792.458 299,792.4580 299792|2.997925e+5|299792.458
6.02214076E+23 6.02214076E+23 6.02214076e+23 6.02214076E+23 602,214,075,999,999,987,023,872.0000 6.02214e+23|6.022141e+23|602214075999999987023872.000
1.602176634E-19 1.602176634E-19 1.602176634e-19 0 0.0000 1.60218e-19|1.602177e-19|0.000
0.30000000000000004 0.30000000000000004 0.30000000000000004 0.3 0.3000 0.3|3.000000e-1|0.300
1.2100000000000002 1.2100000000000002 1.2100000000000002 1.21 1.2100 1.21|1.210000e+0|1.210
33.3333 33.3333 33.3333 33.333 33.3333 33.3333|3.333330e+1|33.333
400000000000000.5 400000000000000.5 400000000000000.5 400000000000000.5 400,000,000,000,000.5000 4.0e+14|4.000000e+14|400000000000000.500
0.01 0.01 0.01 0.01 0.0100 0.01|1.000000e-2|0.010
0.002 0.002 0.002 0.002 0.0020 0.002|2.000000e-3|0.002
1.1 1.1 1.1 1.1 1.1000 1.1|1.100000e+0|1.100
0.08 0.08 0.08 0.08 0.0800 0.08|8.000000e-2|0.080
0.009000000000000001 0.009000000000000001 0.009000000000000001 0.009 0.0090 0.009|9.000000e-3|0.009
8.8 8.8 8.8 8.8 8.8000 8.8|8.800000e+0|8.800
0.15 0.15 0.15 0.15 0.1500 0.15|1.500000e-1|0.150
0.016 0.016 0.016 0.016 0.0160 0.016|1.600000e-2|0.016
16.5 16.5 16.5 16.5 16.5000 16.5|1.650000e+1|16.500
0.22 0.22 0.22 0.22 0.2200 0.22|2.200000e-1|0.220
0.023 0.023 0.023 0.023 0.0230 0.023|2.300000e-2|0.023
24.200000000000003 24.200000000000003 24.200000000000003 24.2 24.2000 24.2|2.420000e+1|24.200
0.29 0.29 0.29 0.29 0.2900 0.29|2.900000e-1|0.290
0.030000000000000002 0.030000000000000002 0.030000000000000002 0.03 0.0300 0.03|3.000000e-2|0.030
31.900000000000002 31.900000000000002 31.900000000000002 31.9 31.9000 31.9|3.190000e+1|31.900
0.36 0.36 0.36 0.36 0.3600 0.36|3.600000e-1|0.360
0.037 0.037 0.037 0.037 0.0370 0.037|3.700000e-2|0.037
39.6 39.6 39.6 39.6 39.6000 39.6|3.960000e+1|39.600
0.43 0.43 0.43 0.43 0.4300 0.43|4.300000e-1|0.430
0.044 0.044 0.044 0.044 0.0440 0.044|4.400000e-2|0.044
47.300000000000004 47.300000000000004 47.300000000000004 47.3 47.3000 47.3|4.730000e+1|47.300
0.5 0.5 0.5 0.5 0.5000 0.5|5.000000e-1|0.500
0.051000000000000004 0.051000000000000004 0.051000000000000004 0.051 0.0510 0.051|5.100000e-2|0.051
55.00000000000001 55.00000000000001 55.00000000000001 55 55.0000 55|5.500000e+1|55.000
0.57 0.57 0.57 0.57 0.5700 0.57|5.700000e-1|0.570
0.058 0.058 0.058 0.058 0.0580 0.058|5.800000e-2|0.058
62.7 62.7 62.7 62.7 62.7000 62.7|6.270000e+1|62.700
0.64 0.64 0.64 0.64 0.6400 0.64|6.400000e-1|0.640
0.065 0.065 0.065 0.065 0.0650 0.065|6.500000e-2|0.065
70.4 70.4 70.4 70.4 70.4000 70.4|7.040000e+1|70.400
0.71 0.71 0.71 0.71 0.7100 0.71|7.100000e-1|0.710
0.072 0.072 0.072 0.072 0.0720 0.072|7.200000e-2|0.072
78.10000000000001 78.10000000000001 78.10000000000001 78.1 78.1000 78.1|7.810000e+1|78.100
0.78 0.78 0.78 0.78 0.7800 0.78|7.800000e-1|0.780
0.079 0.079 0.079 0.079 0.0790 0.079|7.900000e-2|0.079
85.80000000000001 85.80000000000001 85.80000000000001 85.8 85.8000 85.8|8.580000e+1|85.800
0.85 0.85 0.85 0.85 0.8500 0.85|8.500000e-1|0.850
0.08600000000000001 0.08600000000000001 0.08600000000000001 0.086 0.0860 0.086|8.600000e-2|0.086
93.50000000000001 93.50000000000001 93.50000000000001 93.5 93.5000 93.5|9.350000e+1|93.500
0.92 0.92 0.92 0.92 0.9200 0.92|9.200000e-1|0.920
0.093 0.093 0.093 0.093 0.0930 0.093|9.300000e-2|0.093
101.2 101.2 101.2 101.2 101.2000 101.2|1.012000e+2|101.200
0.99 0.99 0.99 0.99 0.9900 0.99|9.900000e-1|0.990
0.1 0.1 0.1 0.1 0.1000 0.1|1.000000e-1|0.100
108.9 108.9 108.9 108.9 108.9000 108.9|1.089000e+2|108.900
1.06 1.06 1.06 1.06 1.0600 1.06|1.060000e+0|1.060
0.107 0.107 0.107 0.107 0.1070 0.107|1.070000e-1|0.107
116.60000000000001 116.60000000000001 116.60000000000001 116.6 116.6000 116.6|1.166000e+2|116.600
1.13 1.13 1.13 1.13 1.1300 1.13|1.130000e+0|1.130
0.114 0.114 0.114 0.114 0.1140 0.114|1.140000e-1|0.114
124.30000000000001 124.30000000000001 124.30000000000001 124.3 124.3000 124.3|1.243000e+2|124.300
1.2 1.2 1.2 1.2 1.2000 1.2|1.200000e+0|1.200
0.121 0.121 0.121 0.121 0.1210 0.121|1.210000e-1|0.121
132 132.0 132 132 132.0000 132|1.320000e+2|132.000
1.27 1.27 1.27 1.27 1.2700 1.27|1.270000e+0|1.270
0.128 0.128 0.128 0.128 0.1280 0.128|1.280000e-1|0.128
139.70000000000002 139.70000000000002 139.70000000000002 139.7 139.7000 139.7|1.397000e+2|139.700
1.34 1.34 1.34 1.34 1.3400 1.34|1.340000e+0|1.340
0.135 0.135 0.135 0.135 0.1350 0.135|1.350000e-1|0.135
147.4 147.4 147.4 147.4 147.4000 147.4|1.474000e+2|147.400
1.41 1.41 1.41 1.41 1.4100 1.41|1.410000e+0|1.410
0.142 0.142 0.142 0.142 0.1420 0.142|1.420000e-1|0.142
155.10000000000002 155.10000000000002 155.10000000000002 155.1 155.1000 155.1|1.551000e+2|155.100
1.48 1.48 1.48 1.48 1.4800 1.48|1.480000e+0|1.480
0.149 0.149 0.149 0.149 0.1490 0.149|1.490000e-1|0.149
162.8 162.8 162.8 162.8 162.8000 162.8|1.628000e+2|162.800
1.55 1.55 1.55 1.55 1.5500 1.55|1.550000e+0|1.550
0.156 0.156 0.156 0.156 0.1560 0.156|1.560000e-1|0.156
170.5 170.5 170.5 170.5 170.5000 170.5|1.705000e+2|170.500
1.62 1.62 1.62 1.62 1.6200 1.62|1.620000e+0|1.620
0.163 0.163 0.163 0.163 0.1630 0.163|1.630000e-1|0.163
178.20000000000002 178.20000000000002 178.20000000000002 178.2 178.2000 178.2|1.782000e+2|178.200
1.69 1.69 1.69 1.69 1.6900 1.69|1.690000e+0|1.690
0.17 0.17 0.17 0.17 0.1700 0.17|1.700000e-1|0.170
185.9 185.9 185.9 185.9 185.9000 185.9|1.859000e+2|185.900
1.76 1.76 1.76 1.76 1.7600 1.76|1.760000e+0|1.760
0.177 0.177 0.177 0.177 0.1770 0.177|1.770000e-1|0.177
193.60000000000002 193.60000000000002 193.60000000000002 193.6 193.6000 193.6|1.936000e+2|193.600
1.83 1.83 1.83 1.83 1.8300 1.83|1.830000e+0|1.830
0.184 0.184 0.184 0.184 0.1840 0.184|1.840000e-1|0.184
201.3 201.3 201.3 201.3 201.3000 201.3|2.013000e+2|201.300
1.9 1.9 1.9 1.9 1.9000 1.9|1.900000e+0|1.900
0.191 0.191 0.191 0.191 0.1910 0.191|1.910000e-1|0.191
209.00000000000003 209.00000000000003 209.00000000000003 209 209.0000 209|2.090000e+2|209.000
1.97 1.97 1.97 1.97 1.9700 1.97|1.970000e+0|1.970
0.198 0.198 0.198 0.198 0.1980 0.198|1.980000e-1|0.198
216.70000000000002 216.70000000000002 216.70000000000002 216.7 216.7000 216.7|2.167000e+2|216.700
2.04 2.04 2.04 2.04 2.0400 2.04|2.040000e+0|2.040
0.205 0.205 0.205 0.205 0.2050 0.205|2.050000e-1|0.205
224.4 224.4 224.4 224.4 224.4000 224.4|2.244000e+2|224.400
2.11 2.11 2.11 2.11 2.1100 2.11|2.110000e+0|2.110
0.212 0.212 0.212 0.212 0.2120 0.212|2.120000e-1|0.212
232.10000000000002 232.10000000000002 232.10000000000002 232.1 232.1000 232.1|2.321000e+2|232.100
2.18 2.18 2.18 2.18 2.1800 2.18|2.180000e+0|2.180
0.219 0.219 0.219 0.219 0.2190 0.219|2.190000e-1|0.219
239.8 239.8 239.8 239.8 239.8000 239.8|2.398000e+2|239.800
2.25 2.25 2.25 2.25 2.2500 2.25|2.250000e+0|2.250
0.226 0.226 0.226 0.226 0.2260 0.226|2.260000e-1|0.226
247.50000000000003 247.50000000000003 247.50000000000003 247.5 247.5000 247.5|2.475000e+2|247.500
2.32 2.32 2.32 2.32 2.3200 2.32|2.320000e+0|2.320
0.233 0.233 0.233 0.233 0.2330 0.233|2.330000e-1|0.233
255.20000000000002 255.20000000000002 255.20000000000002 255.2 255.2000 255.2|2.552000e+2|255.200
2.39 2.39 2.39 2.39 2.3900 2.39|2.390000e+0|2.390
0.24 0.24 0.24 0.24 0.2400 0.24|2.400000e-1|0.240
262.90000000000003 262.90000000000003 262.90000000000003 262.9 262.9000 262.9|2.629000e+2|262.900
2.46 2.46 2.46 2.46 2.4600 2.46|2.460000e+0|2.460
0.247 0.247 0.247 0.247 0.2470 0.247|2.470000e-1|0.247
270.6 270.6 270.6 270.6 270.6000 270.6|2.706000e+2|270.600
2.53 2.53 2.53 2.53 2.5300 2.53|2.530000e+0|2.530
0.254 0.254 0.254 0.254 0.2540 0.254|2.540000e-1|0.254
278.3 278.3 278.3 278.3 278.3000 278.3|2.783000e+2|278.300
2.6 2.6 2.6 2.6 2.6000 2.6|2.600000e+0|2.600
0.261 0.261 0.261 0.261 0.2610 0.261|2.610000e-1|0.261
286 286.0 286 286 286.0000 286|2.860000e+2|286.000
2.67 2.67 2.67 2.67 2.6700 2.67|2.670000e+0|2.670
0.268 0.268 0.268 0.268 0.2680 0.268|2.680000e-1|0.268
293.70000000000005 293.70000000000005 293.70000000000005 293.7 293.7000 293.7|2.937000e+2|293.700
2.74 2.74 2.74 2.74 2.7400 2.74|2.740000e+0|2.740
0.275 0.275 0.275 0.275 0.2750 0.275|2.750000e-1|0.275
301.40000000000003 301.40000000000003 301.40000000000003 301.4 301.4000 301.4|3.014000e+2|301.400
2.81 2.81 2.81 2.81 2.8100 2.81|2.810000e+0|2.810
0.28200000000000003 0.28200000000000003 0.28200000000000003 0.282 0.2820 0.282|2.820000e-1|0.282
309.1 309.1 309.1 309.1 309.1000 309.1|3.091000e+2|309.100
2.88 2.88 2.88 2.88 2.8800 2.88|2.880000e+0|2.880
0.289 0.289 0.289 0.289 0.2890 0.289|2.890000e-1|0.289
316.8 316.8 316.8 316.8 316.8000 316.8|3.168000e+2|316.800
2.95 2.95 2.95 2.95 2.9500 2.95|2.950000e+0|2.950
0.296 0.296 0.296 0.296 0.2960 0.296|2.960000e-1|0.296
324.5 324.5 324.5 324.5 324.5000 324.5|3.245000e+2|324.500
array(8) {
  [0]=>
  float(3.25)
  [1]=>
  float(0.1)
  [2]=>
  float(0.2)
  [3]=>
  float(0.30000000000000004)
  [4]=>
  float(0.30000000000000004)
  [5]=>
  float(0.3333333333333333)
  [6]=>
  float(0.6666666666666666)
  [7]=>
  float(19.99)
}
"#####
    );
}

#[test]
fn str_pad_and_str_repeat_match_php() {
    assert_eq!(
        run(r#####"<?php
foreach (["", "a", "ab", "abc", "héllo", "\xff\xfe", str_repeat("xyz", 11)] as $s) {
    foreach ([0, 1, 2, 3, 7, 8, 9, 31, 32, 33, 100, 1000] as $n) {
        $r = str_repeat($s, $n);
        echo strlen($r), " ", md5($r), " ", preg_match("//u", $r) ? "u" : "-", "\n";
    }
}
foreach (["", "x", "abc", "héllo"] as $s) {
    foreach ([-1, 0, 2, 5, 6, 7, 20, 33, 100] as $len) {
        foreach ([" ", "-", "ab", "xyz", "é", "0123456789"] as $p) {
            foreach ([STR_PAD_RIGHT, STR_PAD_LEFT, STR_PAD_BOTH] as $t) {
                $r = str_pad($s, $len, $p, $t);
                echo strlen($r) >= 40 ? md5($r) : (preg_match("//u", $r) ? "[$r]" : bin2hex($r)), " ";
            }
        }
        echo "|", str_pad($s, $len), "|\n";
    }
}
try { str_pad("a", 5, ""); } catch (ValueError $e) { echo $e->getMessage(), "\n"; }
try { str_pad("a", 5, "x", 7); } catch (ValueError $e) { echo $e->getMessage(), "\n"; }
try { str_repeat("a", -1); } catch (ValueError $e) { echo $e->getMessage(), "\n"; }
$s = str_repeat("é", 3); var_dump($s, strlen($s));
debug_zval_dump(str_repeat("ab", 1), str_pad("ab", 9, "-", STR_PAD_BOTH));
"#####),
        r#####"0 d41d8cd98f00b204e9800998ecf8427e u
0 d41d8cd98f00b204e9800998ecf8427e u
0 d41d8cd98f00b204e9800998ecf8427e u
0 d41d8cd98f00b204e9800998ecf8427e u
0 d41d8cd98f00b204e9800998ecf8427e u
0 d41d8cd98f00b204e9800998ecf8427e u
0 d41d8cd98f00b204e9800998ecf8427e u
0 d41d8cd98f00b204e9800998ecf8427e u
0 d41d8cd98f00b204e9800998ecf8427e u
0 d41d8cd98f00b204e9800998ecf8427e u
0 d41d8cd98f00b204e9800998ecf8427e u
0 d41d8cd98f00b204e9800998ecf8427e u
0 d41d8cd98f00b204e9800998ecf8427e u
1 0cc175b9c0f1b6a831c399e269772661 u
2 4124bc0a9335c27f086f24ba207a4912 u
3 47bce5c74f589f4867dbd57e9ca9f808 u
7 5d793fc5b00a2348c3fb9ab59e5ca98a u
8 3dbe00a167653a1aaee01d93e77e730e u
9 552e6a97297c53e592208cf97fbb3b60 u
31 3b0845db57c200be6052466f87b2198a u
32 5eca9bd3eb07c006cd43ae48dfde7fd3 u
33 b4f13cb081e412f44e99742cb128a1a5 u
100 36a92cc94a9e0fa21f625f8bfb007adf u
1000 cabe45dcc9ae5b66ba86600cca6b8ba8 u
0 d41d8cd98f00b204e9800998ecf8427e u
2 187ef4436122d1cc2f40dc2b92f0eba0 u
4 585adf88cdd3693831b0748f409ce846 u
6 a097897098930ad07bf6db97a8d10b83 u
14 c2f808faca595fbafa25ce2bae1710fc u
16 82f1d1ccea94d0333eabbb454eade27d u
18 1ca99f4f9747d1b73b65d64db7c2b341 u
62 28feff9350613f84828c3b8f2cf27a43 u
64 28cd73447ffe5d9912a2edbbb90742dd u
66 f96c281a16397fad0a8c1e5035516163 u
200 50a69e1b1fcea9d895ad2d9e3a7b203c u
2000 6e3d828871c0d78f4952331a6a7bba68 u
0 d41d8cd98f00b204e9800998ecf8427e u
3 900150983cd24fb0d6963f7d28e17f72 u
6 440ac85892ca43ad26d44c7ad9d47d3e u
9 97ac82a5b825239e782d0339e2d7b910 u
21 324380ba1af2af36e8fa3ff14b921404 u
24 0003663c916bda164ea51b1cb9fbacb1 u
27 a3de1332a4235e9a559cfacd9a74a835 u
93 eb90ba502217b29d74c639b3273ff054 u
96 ab1590acdfc7466e5bd19f2fd7d66709 u
99 29d94935fd873b6adbf5fe3602e53a17 u
300 f571117acbd8153c8dc3c81b8817773a u
3000 8f33d0ecfe648a745b169baf8a77658b u
0 d41d8cd98f00b204e9800998ecf8427e u
6 be50e8478cf24ff3595bc7307fb91b50 u
12 306b6e311d31f9ac16f60a361ec08990 u
18 c7ba6bc5bd76f2a097f8606fd49fd61c u
42 e625362616366043f265256997f5979f u
48 3d5ad6fc7f9a132654b330fe14b33b47 u
54 1435075af61603c28ee48dcc4818db85 u
186 9df5552aa41834ef2528f38cf7a4ada9 u
192 6b0c08a5a46161292e7801cde47636f1 u
198 12eb3aa862379349f0f2108b8fa27801 u
600 1e03078e501ff214659b421a4985c73c u
6000 c8310f2b0c952b91cc85bab22e3eca6a u
0 d41d8cd98f00b204e9800998ecf8427e u
2 f3b25701fe362ec84616a93a45ce9998 -
4 2aec8152b67aa89f12d7f00b46de73ce -
6 66d41c34288df9ae36b3963c509fbda5 -
14 4429c00e267ff28f13b6b02291c70f21 -
16 1e189aee7d33264c978cc063a8a92b7a -
18 3a6a203f2b867caed5190257b3b41377 -
62 8fb883b4de89b11499b0872567703909 -
64 c2f595c313e23789eb6dd89b2bcb662a -
66 57464a63170542abf859deee7fab388e -
200 2bd92f1cbb1eee99755daa1630355002 -
2000 d46c74723d9825c28415fb6c08e6bb4b -
0 d41d8cd98f00b204e9800998ecf8427e u
33 088d1268b1cf35a17ef7b28cc4fe0d1d u
66 6a8efdc3ab2cbd1d041aef2f3e4b8b33 u
99 6951062627c1ef38250c41ca50cbed91 u
231 0c0f69aef5c7f96bac6c2ee3122476b2 u
264 59dc4f5e5ebe7fd1b56f7482a0022ae3 u
297 aeb071a972cdba36bf76355c6493e4c0 u
1023 c1e51b7ac72375a3ea448467a75e8f31 u
1056 6574a43573e7845f29504a1246f182e5 u
1089 b2ba8abac902c7ff52f827843036e9b0 u
3300 fa5756d2d533dc24a76eac18560d04fd u
33000 14979136351b2c1013b140aeff691d89 u
[] [] [] [] [] [] [] [] [] [] [] [] [] [] [] [] [] [] ||
[] [] [] [] [] [] [] [] [] [] [] [] [] [] [] [] [] [] ||
[  ] [  ] [  ] [--] [--] [--] [ab] [ab] [aa] [xy] [xy] [xx] [é] [é] c3c3 [01] [01] [00] |  |
[     ] [     ] [     ] [-----] [-----] [-----] [ababa] [ababa] [ababa] [xyzxy] [xyzxy] [xyxyz] c3a9c3a9c3 c3a9c3a9c3 c3a9c3a9c3 [01234] [01234] [01012] |     |
[      ] [      ] [      ] [------] [------] [------] [ababab] [ababab] [abaaba] [xyzxyz] [xyzxyz] [xyzxyz] [ééé] [ééé] c3a9c3c3a9c3 [012345] [012345] [012012] |      |
[       ] [       ] [       ] [-------] [-------] [-------] [abababa] [abababa] [abaabab] [xyzxyzx] [xyzxyzx] [xyzxyzx] c3a9c3a9c3a9c3 c3a9c3a9c3a9c3 c3a9c3c3a9c3a9 [0123456] [0123456] [0120123] |       |
[                    ] [                    ] [                    ] [--------------------] [--------------------] [--------------------] [abababababababababab] [abababababababababab] [abababababababababab] [xyzxyzxyzxyzxyzxyzxy] [xyzxyzxyzxyzxyzxyzxy] [xyzxyzxyzxxyzxyzxyzx] [éééééééééé] [éééééééééé] [éééééééééé] [01234567890123456789] [01234567890123456789] [01234567890123456789] |                    |
[                                 ] [                                 ] [                                 ] [---------------------------------] [---------------------------------] [---------------------------------] [ababababababababababababababababa] [ababababababababababababababababa] [ababababababababababababababababa] [xyzxyzxyzxyzxyzxyzxyzxyzxyzxyzxyz] [xyzxyzxyzxyzxyzxyzxyzxyzxyzxyzxyz] [xyzxyzxyzxyzxyzxxyzxyzxyzxyzxyzxy] c3a9c3a9c3a9c3a9c3a9c3a9c3a9c3a9c3a9c3a9c3a9c3a9c3a9c3a9c3a9c3a9c3 c3a9c3a9c3a9c3a9c3a9c3a9c3a9c3a9c3a9c3a9c3a9c3a9c3a9c3a9c3a9c3a9c3 c3a9c3a9c3a9c3a9c3a9c3a9c3a9c3a9c3a9c3a9c3a9c3a9c3a9c3a9c3a9c3a9c3 [012345678901234567890123456789012] [012345678901234567890123456789012] [012345678901234501234567890123456] |                                 |
1e68934346ee57858834a205017af8b7 1e68934346ee57858834a205017af8b7 1e68934346ee57858834a205017af8b7 99ec81aa4ae34b42528d3631c7904d1c 99ec81aa4ae34b42528d3631c7904d1c 99ec81aa4ae34b42528d3631c7904d1c 3b9392ecd8959fa6d0c4aef498885706 3b9392ecd8959fa6d0c4aef498885706 3b9392ecd8959fa6d0c4aef498885706 131fa17456cdd24e82f6e7ddfbcf8263 131fa17456cdd24e82f6e7ddfbcf8263 d40d151ebf05de5bfed415e1f63f50bb 133177f28d5b3e82a57cc6db3d158382 133177f28d5b3e82a57cc6db3d158382 133177f28d5b3e82a57cc6db3d158382 7a08b07e84641703e5f2c836aa59a170 7a08b07e84641703e5f2c836aa59a170 7a08b07e84641703e5f2c836aa59a170 |                                                                                                    |
[x] [x] [x] [x] [x] [x] [x] [x] [x] [x] [x] [x] [x] [x] [x] [x] [x] [x] |x|
[x] [x] [x] [x] [x] [x] [x] [x] [x] [x] [x] [x] [x] [x] [x] [x] [x] [x] |x|
[x ] [ x] [x ] [x-] [-x] [x-] [xa] [ax] [xa] [xx] [xx] [xx] 78c3 c378 78c3 [x0] [0x] [x0] |x |
[x    ] [    x] [  x  ] [x----] [----x] [--x--] [xabab] [ababx] [abxab] [xxyzx] [xyzxx] [xyxxy] [xéé] [ééx] [éxé] [x0123] [0123x] [01x01] |x    |
[x     ] [     x] [  x   ] [x-----] [-----x] [--x---] [xababa] [ababax] [abxaba] [xxyzxy] [xyzxyx] [xyxxyz] 78c3a9c3a9c3 c3a9c3a9c378 c3a978c3a9c3 [x01234] [01234x] [01x012] |x     |
[x      ] [      x] [   x   ] [x------] [------x] [---x---] [xababab] [abababx] [abaxaba] [xxyzxyz] [xyzxyzx] [xyzxxyz] [xééé] [éééx] c3a9c378c3a9c3 [x012345] [012345x] [012x012] |x      |
[x                   ] [                   x] [         x          ] [x-------------------] [-------------------x] [---------x----------] [xabababababababababa] [abababababababababax] [ababababaxababababab] [xxyzxyzxyzxyzxyzxyzx] [xyzxyzxyzxyzxyzxyzxx] [xyzxyzxyzxxyzxyzxyzx] 78c3a9c3a9c3a9c3a9c3a9c3a9c3a9c3a9c3a9c3 c3a9c3a9c3a9c3a9c3a9c3a9c3a9c3a9c3a9c378 c3a9c3a9c3a9c3a9c378c3a9c3a9c3a9c3a9c3a9 [x0123456789012345678] [0123456789012345678x] [012345678x0123456789] |x                   |
[x                                ] [                                x] [                x                ] [x--------------------------------] [--------------------------------x] [----------------x----------------] [xabababababababababababababababab] [ababababababababababababababababx] [ababababababababxabababababababab] [xxyzxyzxyzxyzxyzxyzxyzxyzxyzxyzxy] [xyzxyzxyzxyzxyzxyzxyzxyzxyzxyzxyx] [xyzxyzxyzxyzxyzxxxyzxyzxyzxyzxyzx] [xéééééééééééééééé] [ééééééééééééééééx] [ééééééééxéééééééé] [x01234567890123456789012345678901] [01234567890123456789012345678901x] [0123456789012345x0123456789012345] |x                                |
e0fbae3352ff4564b566c17f346916b4 0fa98c6ec966c1fa8aa739c45b375a57 74f6bcec5fe91be88bd512bb2212d6cb c11adba341497f885bdf9a4f8538d932 7bce12e603ceaf90d18d638026b803e6 e8e45773e48735e6c0bd335cf6e24178 5da399ab511bd9aa8bfe7e6deddbeec0 d5fb23e2886ea24550e35fa189a159d1 067cc486f469dc0e9100fbb320d4ccef 395a2a1f85723c01dcb5255133953714 131fa17456cdd24e82f6e7ddfbcf8263 5854216a745ffe6126e098908847a04a 513077bfa7480a98dc9e05f95d69889a 7486a9842f1eb7ea7f120b8db97e93c3 3d666dbd7dc323205824ba9119e1252b 9ea111b9add8cc4a3b4a7271985babe6 8fec7a18815f9371b38ea147724b4390 4d0bf322874eb5f4f6c043549dce9d0d |x                                                                                                   |
[abc] [abc] [abc] [abc] [abc] [abc] [abc] [abc] [abc] [abc] [abc] [abc] [abc] [abc] [abc] [abc] [abc] [abc] |abc|
[abc] [abc] [abc] [abc] [abc] [abc] [abc] [abc] [abc] [abc] [abc] [abc] [abc] [abc] [abc] [abc] [abc] [abc] |abc|
[abc] [abc] [abc] [abc] [abc] [abc] [abc] [abc] [abc] [abc] [abc] [abc] [abc] [abc] [abc] [abc] [abc] [abc] |abc|
[abc  ] [  abc] [ abc ] [abc--] [--abc] [-abc-] [abcab] [ababc] [aabca] [abcxy] [xyabc] [xabcx] [abcé] [éabc] c3616263c3 [abc01] [01abc] [0abc0] |abc  |
[abc   ] [   abc] [ abc  ] [abc---] [---abc] [-abc--] [abcaba] [abaabc] [aabcab] [abcxyz] [xyzabc] [xabcxy] 616263c3a9c3 c3a9c3616263 c3616263c3a9 [abc012] [012abc] [0abc01] |abc   |
[abc    ] [    abc] [  abc  ] [abc----] [----abc] [--abc--] [abcabab] [abababc] [ababcab] [abcxyzx] [xyzxabc] [xyabcxy] [abcéé] [ééabc] [éabcé] [abc0123] [0123abc] [01abc01] |abc    |
[abc                 ] [                 abc] [        abc         ] [abc-----------------] [-----------------abc] [--------abc---------] [abcababababababababa] [ababababababababaabc] [abababababcababababa] [abcxyzxyzxyzxyzxyzxy] [xyzxyzxyzxyzxyzxyabc] [xyzxyzxyabcxyzxyzxyz] 616263c3a9c3a9c3a9c3a9c3a9c3a9c3a9c3a9c3 c3a9c3a9c3a9c3a9c3a9c3a9c3a9c3a9c3616263 c3a9c3a9c3a9c3a9616263c3a9c3a9c3a9c3a9c3 [abc01234567890123456] [01234567890123456abc] [01234567abc012345678] |abc                 |
[abc                              ] [                              abc] [               abc               ] [abc------------------------------] [------------------------------abc] [---------------abc---------------] [abcababababababababababababababab] [ababababababababababababababababc] [abababababababaabcabababababababa] [abcxyzxyzxyzxyzxyzxyzxyzxyzxyzxyz] [xyzxyzxyzxyzxyzxyzxyzxyzxyzxyzabc] [xyzxyzxyzxyzxyzabcxyzxyzxyzxyzxyz] [abcééééééééééééééé] [éééééééééééééééabc] c3a9c3a9c3a9c3a9c3a9c3a9c3a9c3616263c3a9c3a9c3a9c3a9c3a9c3a9c3a9c3 [abc012345678901234567890123456789] [012345678901234567890123456789abc] [012345678901234abc012345678901234] |abc                              |
77912daa18480d1160a18fe4906f8f17 4c52d67ddff0f3a95ff0adf6c173d4c6 0924513a81b6e4ded14319b9af507256 b62a7b5c7c3f4e17d8db1aa709b93827 e7b4defba66e0eaec86c7894378c7301 34cff8ef524ca068812bbfa9a5846328 1a0939538c8d66b64bdc3354208e13b8 cd717684894f28dc18117625a531a7de 4684d2d46f4df1bd50ee553dd6c4e602 e38319540b31c2298ad2b084c87fb887 e788c31de6a4f42bd1ff4af7c2004d2a 05bf99c7ee2ed6662f7cb47ea42cd46c 62cebb2415afbd6cc32dc67401e73479 888c9eae4399f078cd859a39aaf9af56 e51596a4953b02cc05f01424d153d699 393c917dac2f051b4fb46b79fd174b70 6a1145c6951a76b419516e2142387301 6ae60252d152f373725249d51e1bb34a |abc                                                                                                 |
[héllo] [héllo] [héllo] [héllo] [héllo] [héllo] [héllo] [héllo] [héllo] [héllo] [héllo] [héllo] [héllo] [héllo] [héllo] [héllo] [héllo] [héllo] |héllo|
[héllo] [héllo] [héllo] [héllo] [héllo] [héllo] [héllo] [héllo] [héllo] [héllo] [héllo] [héllo] [héllo] [héllo] [héllo] [héllo] [héllo] [héllo] |héllo|
[héllo] [héllo] [héllo] [héllo] [héllo] [héllo] [héllo] [héllo] [héllo] [héllo] [héllo] [héllo] [héllo] [héllo] [héllo] [héllo] [héllo] [héllo] |héllo|
[héllo] [héllo] [héllo] [héllo] [héllo] [héllo] [héllo] [héllo] [héllo] [héllo] [héllo] [héllo] [héllo] [héllo] [héllo] [héllo] [héllo] [héllo] |héllo|
[héllo] [héllo] [héllo] [héllo] [héllo] [héllo] [héllo] [héllo] [héllo] [héllo] [héllo] [héllo] [héllo] [héllo] [héllo] [héllo] [héllo] [héllo] |héllo|
[héllo ] [ héllo] [héllo ] [héllo-] [-héllo] [héllo-] [hélloa] [ahéllo] [hélloa] [héllox] [xhéllo] [héllox] 68c3a96c6c6fc3 c368c3a96c6c6f 68c3a96c6c6fc3 [héllo0] [0héllo] [héllo0] |héllo |
[héllo              ] [              héllo] [       héllo       ] [héllo--------------] [--------------héllo] [-------héllo-------] [hélloababababababab] [abababababababhéllo] [abababahélloabababa] [hélloxyzxyzxyzxyzxy] [xyzxyzxyzxyzxyhéllo] [xyzxyzxhélloxyzxyzx] [hélloééééééé] [éééééééhéllo] c3a9c3a9c3a9c368c3a96c6c6fc3a9c3a9c3a9c3 [héllo01234567890123] [01234567890123héllo] [0123456héllo0123456] |héllo              |
[héllo                           ] [                           héllo] [             héllo              ] [héllo---------------------------] [---------------------------héllo] [-------------héllo--------------] [hélloabababababababababababababa] [abababababababababababababahéllo] [ababababababahélloababababababab] [hélloxyzxyzxyzxyzxyzxyzxyzxyzxyz] [xyzxyzxyzxyzxyzxyzxyzxyzxyzhéllo] [xyzxyzxyzxyzxhélloxyzxyzxyzxyzxy] 68c3a96c6c6fc3a9c3a9c3a9c3a9c3a9c3a9c3a9c3a9c3a9c3a9c3a9c3a9c3a9c3 c3a9c3a9c3a9c3a9c3a9c3a9c3a9c3a9c3a9c3a9c3a9c3a9c3a9c368c3a96c6c6f c3a9c3a9c3a9c3a9c3a9c3a9c368c3a96c6c6fc3a9c3a9c3a9c3a9c3a9c3a9c3a9 [héllo012345678901234567890123456] [012345678901234567890123456héllo] [0123456789012héllo01234567890123] |héllo                           |
bab7ec61d5aaa41b6658e21e11851036 c49995b8b4d8d9bfca9049ba18e88418 42542592c390a94dc1bf4bfa844b7842 ff3f607a96b5e030e89b16ab54096a23 0c20866b58f97e1ecb2700f6475aa0e7 1818cd1cb72929a835dc8b0011fb7ab8 1d0ccc807f13f31a675c8d7c6e862048 1cf58c0ab0cce8aff78cca9a19080d82 55ce3797c0a26f96db89cd1c84ee2150 504b3c0faf9458cce6d83ec3d66ff8f2 7af1940b601818681b23348e3191c500 8f65acfbd5ed26ceafb707a131021f94 685bbb407c040fce6fbef4df04d66674 9abb1e32e29fab8956ad867cd6271f62 c65cf20698db75b680ad94a532987992 5a670afe4ebc9e96ae72f047bccd8c8a 61c6e7d440de7e2f41c461ef938861ba 9e62396bc5a81a9172310899fc90c712 |héllo                                                                                              |
str_pad(): Argument #3 ($pad_string) must not be empty
str_pad(): Argument #4 ($pad_type) must be STR_PAD_LEFT, STR_PAD_RIGHT, or STR_PAD_BOTH
str_repeat(): Argument #2 ($times) must be greater than or equal to 0
string(6) "ééé"
int(6)
string(2) "ab" refcount(1)
string(9) "---ab----" refcount(1)
"#####
    );
}

#[test]
fn sprintf_widths_and_bases_match_php() {
    assert_eq!(
        run(r#####"<?php
$ints = [0, 7, -7, 12345, -12345, PHP_INT_MAX, PHP_INT_MIN, 255, -1];
$fmts = ["%d", "%5d", "%05d", "%-5d", "%-05d", "%2d", "%02d", "%x", "%X", "%04x", "%8X", "%-6x|", "%o", "%b", "%016b", "%u", "%5u", "%s", "%5s", "%05s", "%-5s|", "%0-5d|", "%00d", "%010d", "%1d", "%0d"];
foreach ($fmts as $f) {
    echo $f, ":";
    foreach ($ints as $i) {
        echo " [", sprintf($f, $i), "]";
    }
    echo "\n";
}
foreach (["", "ab", "héllo", "abcdefghij", "-3"] as $s) {
    foreach (["%s", "%3s", "%03s", "%-3s|", "%10s", "%-10s|", "%010s"] as $f) {
        echo "[", sprintf($f, $s), "]";
    }
    echo "\n";
}
echo sprintf("%05d-%s|%-4s|%3d%%", 42, "ab", "x", 7), "\n";
echo sprintf("%300d", 1) === str_repeat(" ", 299) . "1" ? "ok" : "no", "\n";
echo sprintf("%1\$s %1\$05d", 3), "\n";
echo sprintf("%'*8s|%+d|%.2s|% 5d", "ab", 5, "abc", 3), "\n";
echo sprintf("%05.1f|%x", 3.14159, "255"), "\n";
var_dump(sprintf("%5s", null), sprintf("%3d", true));
try { echo sprintf("%d %d", 1); } catch (ArgumentCountError $e) { echo $e->getMessage(), "\n"; }
try { echo sprintf("%5"); } catch (ArgumentCountError|ValueError $e) { echo $e->getMessage(), "\n"; }
echo vsprintf("%04d-%02d-%02d", [2026, 12, 20]), "\n";
printf("%-8s|%08.3f|%3d\n", "name", 3.14159, 42);
"#####),
        r#####"%d: [0] [7] [-7] [12345] [-12345] [9223372036854775807] [-9223372036854775808] [255] [-1]
%5d: [    0] [    7] [   -7] [12345] [-12345] [9223372036854775807] [-9223372036854775808] [  255] [   -1]
%05d: [00000] [00007] [-0007] [12345] [-12345] [9223372036854775807] [-9223372036854775808] [00255] [-0001]
%-5d: [0    ] [7    ] [-7   ] [12345] [-12345] [9223372036854775807] [-9223372036854775808] [255  ] [-1   ]
%-05d: [0    ] [7    ] [-7   ] [12345] [-12345] [9223372036854775807] [-9223372036854775808] [255  ] [-1   ]
%2d: [ 0] [ 7] [-7] [12345] [-12345] [9223372036854775807] [-9223372036854775808] [255] [-1]
%02d: [00] [07] [-7] [12345] [-12345] [9223372036854775807] [-9223372036854775808] [255] [-1]
%x: [0] [7] [fffffffffffffff9] [3039] [ffffffffffffcfc7] [7fffffffffffffff] [8000000000000000] [ff] [ffffffffffffffff]
%X: [0] [7] [FFFFFFFFFFFFFFF9] [3039] [FFFFFFFFFFFFCFC7] [7FFFFFFFFFFFFFFF] [8000000000000000] [FF] [FFFFFFFFFFFFFFFF]
%04x: [0000] [0007] [fffffffffffffff9] [3039] [ffffffffffffcfc7] [7fffffffffffffff] [8000000000000000] [00ff] [ffffffffffffffff]
%8X: [       0] [       7] [FFFFFFFFFFFFFFF9] [    3039] [FFFFFFFFFFFFCFC7] [7FFFFFFFFFFFFFFF] [8000000000000000] [      FF] [FFFFFFFFFFFFFFFF]
%-6x|: [0     |] [7     |] [fffffffffffffff9|] [3039  |] [ffffffffffffcfc7|] [7fffffffffffffff|] [8000000000000000|] [ff    |] [ffffffffffffffff|]
%o: [0] [7] [1777777777777777777771] [30071] [1777777777777777747707] [777777777777777777777] [1000000000000000000000] [377] [1777777777777777777777]
%b: [0] [111] [1111111111111111111111111111111111111111111111111111111111111001] [11000000111001] [1111111111111111111111111111111111111111111111111100111111000111] [111111111111111111111111111111111111111111111111111111111111111] [1000000000000000000000000000000000000000000000000000000000000000] [11111111] [1111111111111111111111111111111111111111111111111111111111111111]
%016b: [0000000000000000] [0000000000000111] [1111111111111111111111111111111111111111111111111111111111111001] [0011000000111001] [1111111111111111111111111111111111111111111111111100111111000111] [111111111111111111111111111111111111111111111111111111111111111] [1000000000000000000000000000000000000000000000000000000000000000] [0000000011111111] [1111111111111111111111111111111111111111111111111111111111111111]
%u: [0] [7] [18446744073709551609] [12345] [18446744073709539271] [9223372036854775807] [9223372036854775808] [255] [18446744073709551615]
%5u: [    0] [    7] [18446744073709551609] [12345] [18446744073709539271] [9223372036854775807] [9223372036854775808] [  255] [18446744073709551615]
%s: [0] [7] [-7] [12345] [-12345] [9223372036854775807] [-9223372036854775808] [255] [-1]
%5s: [    0] [    7] [   -7] [12345] [-12345] [9223372036854775807] [-9223372036854775808] [  255] [   -1]
%05s: [00000] [00007] [000-7] [12345] [-12345] [9223372036854775807] [-9223372036854775808] [00255] [000-1]
%-5s|: [0    |] [7    |] [-7   |] [12345|] [-12345|] [9223372036854775807|] [-9223372036854775808|] [255  |] [-1   |]
%0-5d|: [0    |] [7    |] [-7   |] [12345|] [-12345|] [9223372036854775807|] [-9223372036854775808|] [255  |] [-1   |]
%00d: [0] [7] [-7] [12345] [-12345] [9223372036854775807] [-9223372036854775808] [255] [-1]
%010d: [0000000000] [0000000007] [-000000007] [0000012345] [-000012345] [9223372036854775807] [-9223372036854775808] [0000000255] [-000000001]
%1d: [0] [7] [-7] [12345] [-12345] [9223372036854775807] [-9223372036854775808] [255] [-1]
%0d: [0] [7] [-7] [12345] [-12345] [9223372036854775807] [-9223372036854775808] [255] [-1]
[][   ][000][   |][          ][          |][0000000000]
[ab][ ab][0ab][ab |][        ab][ab        |][00000000ab]
[héllo][héllo][héllo][héllo|][    héllo][héllo    |][0000héllo]
[abcdefghij][abcdefghij][abcdefghij][abcdefghij|][abcdefghij][abcdefghij|][abcdefghij]
[-3][ -3][0-3][-3 |][        -3][-3        |][00000000-3]
00042-ab|x   |  7%
ok
3 00003
******ab|+5|ab|    3
003.1|ff
string(5) "     "
string(3) "  1"
3 arguments are required, 2 given
2 arguments are required, 1 given
2026-12-20
name    |0003.142| 42
"#####
    );
}

#[test]
fn extract_overwrite_matches_php() {
    assert_eq!(
        run(r#####"<?php
class D { public $n; function __construct($n) { $this->n = $n; } function __destruct() { echo "destruct {$this->n}\n"; } }
function a() {
    $arr = ["p" => 1, "q" => "two", 5 => "int", "1bad" => 3, "ok_1" => [1, 2], "é" => "utf"];
    var_dump(extract($arr), $p, $q, $ok_1, ${"é"});
    var_dump(extract($arr, EXTR_OVERWRITE));
}
a();
function b() {
    $x = new D(1);
    $arr = ["x" => new D(2), "y" => 3];
    echo "before\n";
    var_dump(extract($arr));
    echo "after\n";
    var_dump($x->n, $y);
    unset($arr);
    echo "end\n";
}
b();
function c() {
    $v = 1; $r = &$v;
    $arr = ["r" => 5, "w" => 6];
    extract($arr);
    var_dump($v, $r, $w);
}
c();
class T { public int $i = 0; }
function d() {
    $t = new T; $i = &$t->i;
    try { extract(["i" => "notint"]); } catch (TypeError $e) { echo get_class($e), ": ", $e->getMessage(), "\n"; }
    var_dump($t->i, $i);
    extract(["i" => "42"]);
    var_dump($t->i);
}
d();
function e() {
    $a = 1;
    try { extract(["a" => 2, "this" => 3]); } catch (Error $e) { echo $e->getMessage(), "\n"; }
    var_dump($a);
    var_dump(extract(["GLOBALS" => 1, "b" => 2]), $b);
}
e();
function f() {
    $arr = ["k" => 1];
    $ref = &$arr["k"];
    extract($arr);
    $k = 9;
    var_dump($arr["k"]);
    var_dump(extract($arr, EXTR_REFS));
    $k = 10;
    var_dump($arr["k"]);
}
f();
function g() {
    $arr = ["m" => new D(3)];
    $m = new D(4);
    extract($arr);
    echo "g end\n";
}
g();
function h() {
    $arr = ["arr" => "replaced", "z" => "still"];
    var_dump(extract($arr), $arr, $z);
}
h();
$top = ["gv" => 7];
extract($top);
var_dump($gv);
var_dump(extract([]), extract([1, 2]));
try { extract("x"); } catch (TypeError $e) { echo $e->getMessage(), "\n"; }
"#####),
        r#####"int(4)
int(1)
string(3) "two"
array(2) {
  [0]=>
  int(1)
  [1]=>
  int(2)
}
string(3) "utf"
int(4)
before
destruct 1
int(2)
after
int(2)
int(3)
end
destruct 2
int(5)
int(5)
int(6)
TypeError: Cannot assign string to reference held by property T::$i of type int
int(0)
int(0)
int(42)
Cannot re-assign $this
int(2)
int(2)
int(2)
int(1)
int(1)
int(10)
destruct 4
g end
destruct 3
int(2)
string(8) "replaced"
string(5) "still"
int(7)
int(0)
int(0)
extract(): Argument #1 ($array) must be of type array, string given
"#####
    );
}

#[test]
fn microtime_as_a_float_matches_php() {
    assert_eq!(
        run(r#####"<?php
$a = microtime(true); $b = microtime(true); $s = microtime(); $t = time(); $g = gettimeofday(true);
var_dump(is_float($a), $b >= $a, abs($a - $t) < 2, abs($g - $a) < 2, preg_match('/^0\.\d{8} \d+$/', $s));
var_dump(floor($a * 1e6) == $a * 1e6 || abs(round($a * 1e6) - $a * 1e6) < 1);
var_dump(gettype(microtime(false)), gettype(microtime(1)), gettype(microtime(0)));
$r = new ReflectionFunction('microtime'); echo $r->getNumberOfParameters(), "\n";
try { microtime([]); } catch (TypeError $e) { echo $e->getMessage(), "\n"; }
"#####),
        r#####"bool(true)
bool(true)
bool(true)
bool(true)
int(1)
bool(true)
string(6) "string"
string(6) "double"
string(6) "string"
1
microtime(): Argument #1 ($as_float) must be of type bool, array given
"#####
    );
}

#[test]
fn loose_array_search_of_strings_matches_php() {
    assert_eq!(
        run(r#####"<?php
$hays = [["x", "y", "z"], ["1", "01", "1e0", " 1", "1 ", "abc", ""], [0, "a", null, false, "0", 1.0, "1.0", "ABC", "abc"], ["k" => "v", "w" => "V", 3 => "v"], [], ["", null, "0"]];
$needles = ["z", "v", "V", "1", "01", "1e0", " 1", "abc", "ABC", "", "0", "a", "1.0", "x", "zz", "\xff", "9", ":", "+1", "-0"];
foreach ($hays as $i => $h) {
    foreach ($needles as $n) {
        echo $i, " ", json_encode($n), " ", var_export(array_search($n, $h), true), " ", var_export(in_array($n, $h), true), "\n";
    }
}
"#####),
        r#####"0 "z" 2 true
0 "v" false false
0 "V" false false
0 "1" false false
0 "01" false false
0 "1e0" false false
0 " 1" false false
0 "abc" false false
0 "ABC" false false
0 "" false false
0 "0" false false
0 "a" false false
0 "1.0" false false
0 "x" 0 true
0 "zz" false false
0  false false
0 "9" false false
0 ":" false false
0 "+1" false false
0 "-0" false false
1 "z" false false
1 "v" false false
1 "V" false false
1 "1" 0 true
1 "01" 0 true
1 "1e0" 0 true
1 " 1" 0 true
1 "abc" 5 true
1 "ABC" false false
1 "" 6 true
1 "0" false false
1 "a" false false
1 "1.0" 0 true
1 "x" false false
1 "zz" false false
1  false false
1 "9" false false
1 ":" false false
1 "+1" 0 true
1 "-0" false false
2 "z" false false
2 "v" false false
2 "V" false false
2 "1" 5 true
2 "01" 5 true
2 "1e0" 5 true
2 " 1" 5 true
2 "abc" 8 true
2 "ABC" 7 true
2 "" 2 true
2 "0" 0 true
2 "a" 1 true
2 "1.0" 5 true
2 "x" false false
2 "zz" false false
2  false false
2 "9" false false
2 ":" false false
2 "+1" 5 true
2 "-0" 0 true
3 "z" false false
3 "v" 'k' true
3 "V" 'w' true
3 "1" false false
3 "01" false false
3 "1e0" false false
3 " 1" false false
3 "abc" false false
3 "ABC" false false
3 "" false false
3 "0" false false
3 "a" false false
3 "1.0" false false
3 "x" false false
3 "zz" false false
3  false false
3 "9" false false
3 ":" false false
3 "+1" false false
3 "-0" false false
4 "z" false false
4 "v" false false
4 "V" false false
4 "1" false false
4 "01" false false
4 "1e0" false false
4 " 1" false false
4 "abc" false false
4 "ABC" false false
4 "" false false
4 "0" false false
4 "a" false false
4 "1.0" false false
4 "x" false false
4 "zz" false false
4  false false
4 "9" false false
4 ":" false false
4 "+1" false false
4 "-0" false false
5 "z" false false
5 "v" false false
5 "V" false false
5 "1" false false
5 "01" false false
5 "1e0" false false
5 " 1" false false
5 "abc" false false
5 "ABC" false false
5 "" 0 true
5 "0" 2 true
5 "a" false false
5 "1.0" false false
5 "x" false false
5 "zz" false false
5  false false
5 "9" false false
5 ":" false false
5 "+1" false false
5 "-0" 2 true
"#####
    );
}

#[test]
fn array_union_matches_php() {
    assert_eq!(
        run(r#####"<?php
$a = ["a" => 1, "b" => 2]; $b = ["c" => 3, "b" => 4, 0 => 5];
var_dump($a + $b, $b + $a, $a + $a, [] + $a, $a + [], [1, 2] + [5, 6, 7]);
$r = &$a; var_dump($r + $b);
$c = $a; $c += $b; var_dump($c, $a);
try { var_dump($a + 1); } catch (TypeError $e) { echo $e->getMessage(), "\n"; }
try { var_dump(1 + $a); } catch (TypeError $e) { echo $e->getMessage(), "\n"; }
$x = [1]; $y = &$x; $y = $y + [5, 6]; var_dump($x);
debug_zval_dump($a + []);
"#####),
        r#####"array(4) {
  ["a"]=>
  int(1)
  ["b"]=>
  int(2)
  ["c"]=>
  int(3)
  [0]=>
  int(5)
}
array(4) {
  ["c"]=>
  int(3)
  ["b"]=>
  int(4)
  [0]=>
  int(5)
  ["a"]=>
  int(1)
}
array(2) {
  ["a"]=>
  int(1)
  ["b"]=>
  int(2)
}
array(2) {
  ["a"]=>
  int(1)
  ["b"]=>
  int(2)
}
array(2) {
  ["a"]=>
  int(1)
  ["b"]=>
  int(2)
}
array(3) {
  [0]=>
  int(1)
  [1]=>
  int(2)
  [2]=>
  int(7)
}
array(4) {
  ["a"]=>
  int(1)
  ["b"]=>
  int(2)
  ["c"]=>
  int(3)
  [0]=>
  int(5)
}
array(4) {
  ["a"]=>
  int(1)
  ["b"]=>
  int(2)
  ["c"]=>
  int(3)
  [0]=>
  int(5)
}
array(2) {
  ["a"]=>
  int(1)
  ["b"]=>
  int(2)
}
Unsupported operand types: array + int
Unsupported operand types: int + array
array(2) {
  [0]=>
  int(1)
  [1]=>
  int(6)
}
array(2) refcount(1){
  ["a"]=>
  int(1)
  ["b"]=>
  int(2)
}
"#####
    );
}

#[test]
fn class_of_temporaries_and_literal_globals_match_php() {
    assert_eq!(
        run(r#####"<?php
class Foo {
    const TEST = 7;
    public static $s = 's';
    function read() { return $this::TEST; }
    function __destruct() { echo "destruct ", static::class, "\n"; }
}
class Bar extends Foo { const TEST = 8; }
$f = new Foo();
echo $f->read(), "\n";
echo (new Bar)->read(), "\n";
echo "before\n";
echo (new Bar)::TEST, "\n";
echo "after\n";
$o = new Bar;
echo $o::TEST, " ", $o::$s, " ", $o::class, "\n";
$r = new Foo; $rr = &$r;
echo $rr::TEST, "\n";
unset($rr, $r);
echo "--\n";
function k() { return new Bar; }
echo k()::TEST, "\n";
echo "--\n";
try { $n = 5; echo $n::TEST; } catch (Error $e) { echo get_class($e), ": ", $e->getMessage(), "\n"; }
$cn = 'Bar';
echo $cn::TEST, "\n";

$g_var = 3;
$g_arr = [1, 2];
$g_ref = 1; $alias = &$g_ref;
function rd() {
    $a = $GLOBALS['g_var'];
    $b = $GLOBALS['g_arr'];
    $b[] = 9;
    $c = $GLOBALS['g_ref'];
    $GLOBALS['g_ref'] = 5;
    echo $a, " ", count($b), " ", count($GLOBALS['g_arr']), " ", $c, " ", $GLOBALS['alias'], "\n";
    $x = $_GET;
    var_dump($x, isset($GLOBALS['nope']), $GLOBALS['nope'] ?? 'dflt');
    echo @$GLOBALS['missing'] === null ? "null\n" : "set\n";
    echo $GLOBALS['missing2'];
    echo "\n";
}
rd();
$_GET['k'] = 'v';
rd();
$name = 'g_var';
echo $$name, "\n";
echo "end\n";
"#####),
        r#####"7
destruct Bar
8
before
destruct Bar
8
after
8 s Bar
7
destruct Foo
--
destruct Bar
8
--
Error: Class name must be a valid object or a string
8
3 3 2 1 5
array(0) {
}
bool(false)
string(4) "dflt"
null

Warning: Undefined global variable $missing2 in Standard input code on line 41

3 3 2 5 5
array(1) {
  ["k"]=>
  string(1) "v"
}
bool(false)
string(4) "dflt"
null

Warning: Undefined global variable $missing2 in Standard input code on line 41

3
end
destruct Bar
destruct Foo
"#####
    );
}

#[test]
fn array_element_writes_match_php() {
    assert_eq!(
        run(r#####"<?php
class D { function __construct(public $n) {} function __destruct() { echo "destruct {$this->n}\n"; } }
function show($a) { echo json_encode($a), "\n"; }
$a = [1, 2, 3, 4];
for ($i = 0; $i < 8; $i++) { $a[$i & 3] = $i; }
show($a);
$b = $a;              // shared: the write separates
$b[1] = 'x';
show($a); show($b);
$c = [0, 1, 2];
unset($c[1]);         // a hole
$c[1] = 9;
var_dump($c);
$d = [1, 2, 3];
$r = &$d[1];          // a reference slot
$d[1] = 7;
echo $r, "\n";
$e = [1.5, true, null, 'interned'];
$e[0] = 2; $e[1] = 2.5; $e[2] = 'str'; $e[3] = false;
var_dump($e);
$f = [new D(1), 2];
echo "before\n";
$f[0] = 5;            // old value is an object: destructor here
echo "after\n";
$f[1] = new D(2);     // new value refcounted
$f[1] = 3;
echo "after2\n";
$g = [1, 2];
$g[5] = 1; $g[-1] = 2; $g["1"] = 'one';
var_dump($g);
function local() {
    $h = array_fill(0, 4, 0);
    $k = 2;
    for ($i = 0; $i < 6; $i++) { $h[$i % 4] = $i * 2; $h[$k] = $i; }
    $t = [3, 4];
    $t[1 + 0] = 8;
    show($h); show($t);
    $s = "abc"; $s[1] = 'X'; echo $s, "\n";
    $n = null; $n[0] = 1; show($n);
}
local();
$big = range(0, 9);
$copy = $big;
foreach ($big as $k => $v) { $big[$k] = $v * 10; }
show($big); show($copy);
"#####),
        r#####"[4,5,6,7]
[4,5,6,7]
[4,"x",6,7]
array(3) {
  [0]=>
  int(0)
  [2]=>
  int(2)
  [1]=>
  int(9)
}
7
array(4) {
  [0]=>
  int(2)
  [1]=>
  float(2.5)
  [2]=>
  string(3) "str"
  [3]=>
  bool(false)
}
before
destruct 1
after
destruct 2
after2
array(4) {
  [0]=>
  int(1)
  [1]=>
  string(3) "one"
  [5]=>
  int(1)
  [-1]=>
  int(2)
}
[8,10,5,6]
[3,8]
aXc
[1]
[0,10,20,30,40,50,60,70,80,90]
[0,1,2,3,4,5,6,7,8,9]
"#####
    );
}

#[test]
fn increments_and_decrements_match_php() {
    assert_eq!(
        run(r#####"<?php
function f() {
    $a = 1; ++$a; $a++; --$a; $a--; echo $a, "\n";
    $b = 5; $r = &$b; ++$b; $b++; echo $r, " "; --$b; $b--; echo $r, " ", $b++, " ", $b--, " ", ++$b, " ", --$b, "\n";
    $m = PHP_INT_MAX; ++$m; var_dump($m);
    $m = PHP_INT_MAX; $rm = &$m; $m++; var_dump($rm);
    $n = PHP_INT_MIN; --$n; var_dump($n);
    $n = PHP_INT_MIN; $rn = &$n; $x = $n--; var_dump($x, $rn);
    $z = null; ++$z; var_dump($z);
    $z = null; --$z; var_dump($z);
    $s = "a"; ++$s; var_dump($s);
    $s = "Az"; $rs = &$s; $s++; var_dump($rs);
    $f = 1.5; ++$f; $f--; var_dump($f);
    $u = 0; for ($i = 0; $i < 5; $i++) { $u++; } echo $u, "\n";
    $arr = [1, 2]; foreach ($arr as &$v) { $v++; ++$v; } unset($v); echo json_encode($arr), "\n";
    $t = 3; $c = function () use (&$t) { $t++; return --$t + 1; }; echo $c(), " ", $t, "\n";
}
f();
class T { public int $p = 1; }
$o = new T; $tr = &$o->p; $tr++; ++$tr; echo $o->p, "\n";
$o->p = PHP_INT_MAX;
try { $tr++; } catch (TypeError $e) { echo $e->getMessage(), "\n"; }
try { ++$tr; } catch (TypeError $e) { echo $e->getMessage(), "\n"; }
$g = 1; $g++; ++$g; echo $g, "\n";
function u() { $q++; var_dump($q); }
u();
"#####),
        r#####"1
7 5 5 6 6 5
float(9.223372036854776E+18)
float(9.223372036854776E+18)
float(-9.223372036854776E+18)
int(-9223372036854775808)
float(-9.223372036854776E+18)
int(1)

Warning: Decrement on type null has no effect, this will change in the next major version of PHP in Standard input code on line 10
NULL

Deprecated: Increment on non-numeric string is deprecated, use str_increment() instead in Standard input code on line 11
string(1) "b"

Deprecated: Increment on non-numeric string is deprecated, use str_increment() instead in Standard input code on line 12
string(2) "Ba"
float(1.5)
5
[3,4]
4 3
3
Cannot increment a reference held by property T::$p of type int past its maximal value
Cannot increment a reference held by property T::$p of type int past its maximal value
3

Warning: Undefined variable $q in Standard input code on line 25
int(1)
"#####
    );
}

#[test]
fn compound_assignment_matches_php() {
    assert_eq!(
        run(r#####"<?php
function f() {
    $n = 0;
    for ($i = 0; $i < 5; $i++) { $n += $i; $n -= 1; $n += strlen("ab"); }
    var_dump($n);
    $m = PHP_INT_MAX; $m += 1; var_dump($m);
    $m = PHP_INT_MIN; $m -= 1; var_dump($m);
    $m = PHP_INT_MAX; $k = 1; $m += $k; var_dump($m);
    $f = 1.5; $f += 2.25; $f -= 0.5; var_dump($f);
    $f = 1.5; $f += 2; var_dump($f);
    $g = 2; $g += 0.5; var_dump($g);
    $g = 2; $g *= 3; $g -= 1; var_dump($g);
    $x = 10; $r = &$x; $x += 5; $r -= 2; var_dump($x, $r);
    $s = "5"; $s += 3; var_dump($s);
    $t = 5; $t += "3"; var_dump($t);
    $a = [1]; $a += [5, 6]; var_dump($a);
    $nul = null; $nul += 2; var_dump($nul);
    $b = true; $b += 1; var_dump($b);
    $e = 1; $e += $e; $e -= $e; var_dump($e);
    $y = 3; $z = ($y += 4); var_dump($y, $z);
    $nan = NAN; $nan -= 1.0; var_dump($nan);
    $inf = INF; $inf += INF; var_dump($inf);
    $q = 0.1; $q += 0.2; var_dump($q);
    $p = 7; $p += 1.0; var_dump($p);
    $big = 1; $big -= -PHP_INT_MAX; var_dump($big);
    try { $o = new stdClass; $o += 1; } catch (TypeError $ex) { echo $ex->getMessage(), "\n"; }
    $u += 1; var_dump($u);
    $w -= 1.5; var_dump($w);
}
f();
$gl = 1; $gl += 2; $gl -= 0.5; var_dump($gl);
class C { public int $i = 1; public float $fl = 1.0; }
$c = new C; $ri = &$c->i; $ri += 2; var_dump($c->i);
$ri = PHP_INT_MAX;
try { $ri += 1; } catch (TypeError $ex) { echo $ex->getMessage(), "\n"; }
$rf = &$c->fl; $rf += 1; var_dump($c->fl);
"#####),
        r#####"int(15)
float(9.223372036854776E+18)
float(-9.223372036854776E+18)
float(9.223372036854776E+18)
float(3.25)
float(3.5)
float(2.5)
int(5)
int(13)
int(13)
int(8)
int(8)
array(2) {
  [0]=>
  int(1)
  [1]=>
  int(6)
}
int(2)
int(2)
int(0)
int(7)
int(7)
float(NAN)
float(INF)
float(0.30000000000000004)
float(8)
float(9.223372036854776E+18)
Unsupported operand types: stdClass + int

Warning: Undefined variable $u in Standard input code on line 27
int(1)

Warning: Undefined variable $w in Standard input code on line 28
float(-1.5)
float(2.5)
int(3)
Cannot assign float to reference held by property C::$i of type int
float(2)
"#####
    );
}

#[test]
fn float_functions_of_one_argument_match_php() {
    assert_eq!(
        run(r#####"<?php
declare(strict_types=0);
foreach ([4, 2.25, -1, 0, -0.0, 1e308, INF, -INF, NAN, PHP_INT_MAX, "9", "2.5", true, null] as $v) {
    echo var_export($v, true), ": ";
    foreach (['sqrt', 'sin', 'cos', 'exp', 'log'] as $f) {
        try { echo json_encode(@$f($v), JSON_PRESERVE_ZERO_FRACTION|JSON_PARTIAL_OUTPUT_ON_ERROR), " "; }
        catch (TypeError $e) { echo "TE "; }
    }
    echo sqrt($v === null ? 0 : (is_string($v) ? (float)$v : $v)) <=> 1, "\n";
}
var_dump(sqrt(16), sin(0), cos(0), exp(1), log(M_E), log(8, 2), log(100, 10));
var_dump(sqrt(num: 9));
try { sqrt("abc"); } catch (TypeError $e) { echo $e->getMessage(), "\n"; }
try { sqrt([]); } catch (TypeError $e) { echo $e->getMessage(), "\n"; }
try { sqrt(); } catch (ArgumentCountError $e) { echo $e->getMessage(), "\n"; }
try { sqrt(1, 2); } catch (ArgumentCountError $e) { echo $e->getMessage(), "\n"; }
var_dump(sqrt(null));
var_dump(log(0), log(-1));
$f = 0.0;
for ($i = 1; $i <= 1000; $i++) { $f += sqrt($i) * sin($i) / ($i + 1.5) + cos($i) - exp(-$i) + log($i); }
printf("%.10f\n", $f);
var_dump(array_map('sqrt', [1, 4, 9]));
function strict_call() { return sqrt(2); }
var_dump(strict_call());
"#####),
        r#####"4: 2.0 -0.7568024953079282 -0.6536436208636119 54.598150033144236 1.3862943611198906 1
2.25: 1.5 0.7780731968879212 -0.6281736227227391 9.487735836358526 0.8109302162163288 1
-1: 0 -0.8414709848078965 0.5403023058681398 0.36787944117144233 0 1
0: 0.0 0.0 1.0 1.0 0 -1
-0.0: -0.0 -0.0 1.0 1.0 0 -1
1.0E+308: 1.0e+154 0.4533964905016491 -0.8913089376870335 0 709.1962086421661 1
INF: 0 0 0 0 0 1
-INF: 0 0 0 0.0 0 1
NAN: 0 0 0 0 0 1
9223372036854775807: 3037000499.97605 0.9999303766734422 0.011800076512800236 0 43.66827237527655 1
'9': 3.0 0.4121184852417566 -0.9111302618846769 8103.083927575384 2.1972245773362196 1
'2.5': 1.5811388300841898 0.5984721441039565 -0.8011436155469337 12.182493960703473 0.9162907318741551 1
true: 1.0 0.8414709848078965 0.5403023058681398 2.718281828459045 0.0 0
NULL: 0.0 0.0 1.0 1.0 0 -1
float(4)
float(0)
float(1)
float(2.718281828459045)
float(1)
float(3)
float(2)
float(3)
sqrt(): Argument #1 ($num) must be of type float, string given
sqrt(): Argument #1 ($num) must be of type float, array given
sqrt() expects exactly 1 argument, 0 given
sqrt() expects exactly 1 argument, 2 given

Deprecated: sqrt(): Passing null to parameter #1 ($num) of type float is deprecated in Standard input code on line 17
float(0)
float(-INF)
float(NAN)
5912.4687429744
array(3) {
  [0]=>
  float(1)
  [1]=>
  float(2)
  [2]=>
  float(3)
}
float(1.4142135623730951)
"#####
    );
}

#[test]
fn float_functions_under_strict_types_match_php() {
    assert_eq!(
        run(r#####"<?php
declare(strict_types=1);
var_dump(sqrt(4), sin(1));
try { sqrt("4"); } catch (TypeError $e) { echo $e->getMessage(), "\n"; }
try { log(true); } catch (TypeError $e) { echo $e->getMessage(), "\n"; }
try { exp(null); } catch (TypeError $e) { echo $e->getMessage(), "\n"; }
"#####),
        r#####"float(2)
float(0.8414709848078965)
sqrt(): Argument #1 ($num) must be of type float, string given
log(): Argument #1 ($num) must be of type float, true given
exp(): Argument #1 ($num) must be of type float, null given
"#####
    );
}

#[test]
fn compound_assignment_to_properties_and_elements_matches_php() {
    assert_eq!(
        run(r#####"<?php
class P {
    public $i = 1; public $f = 1.5; public $s = 'a'; public $m = null;
    public int $ti = 2; public float $tf = 0.5; public string $ts = 'x';
    public ?int $ni = 3; public int|string $u = 'u';
    public function __construct(public readonly int $ro = 9, public readonly string $rs = 'r') {}
    public function run() {
        $this->i += 2; $this->i -= 1; $this->i *= 5;
        $this->f += 1.25; $this->f -= 0.25; $this->f *= 2.0;
        $this->s .= 'b'; $this->s .= $this->s;
        $this->ti *= 3; $this->tf += 1.0; $this->ts .= 'y';
        var_dump($this->i, $this->f, $this->s, $this->ti, $this->tf, $this->ts);
    }
}
$p = new P;
$p->run();
$p->i += 0.5; var_dump($p->i);
$p->f += 1; var_dump($p->f);
$p->s .= 5; var_dump($p->s);
$p->m .= 'z'; var_dump($p->m);
$p->i = PHP_INT_MAX; $p->i += 1; var_dump($p->i);
$p->i = PHP_INT_MAX; $p->i *= 2; var_dump($p->i);
try { $p->ti = PHP_INT_MAX; $p->ti += 1; } catch (TypeError $e) { echo $e->getMessage(), "\n"; }
try { $p->ti *= 1.5; } catch (TypeError $e) { echo $e->getMessage(), "\n"; }
$p->ti = 4; $p->ti *= 1.0; var_dump($p->ti);
$p->tf *= 2; var_dump($p->tf);
$p->u .= 'v'; var_dump($p->u);
try { $p->ro += 1; } catch (Error $e) { echo $e->getMessage(), "\n"; }
try { $p->rs .= 's'; } catch (Error $e) { echo $e->getMessage(), "\n"; }
$r = &$p->s; $p->s .= '!'; var_dump($r);
$rf = &$p->f; $p->f *= 2.0; var_dump($rf);
unset($p->i); $p->i += 1; var_dump($p->i);
$t = 'q'; $p->s .= $t . 'w'; $p->s .= strtoupper($t); var_dump($p->s);
$x = $p->f += 0.5; $y = $p->s .= '#'; var_dump($x, $y);
class M { private $d = []; function __get($n) { echo "get $n\n"; return $this->d[$n] ?? 1.5; } function __set($n, $v) { echo "set $n\n"; $this->d[$n] = $v; } }
$mm = new M; $mm->z += 1.5; $mm->w .= 'k';
class H { public float $h = 1.0 { set => $value * 10; } }
$hh = new H; $hh->h += 1.0; var_dump($hh->h);
$o = new stdClass; $o->a = 1.5; $o->a *= 2.0; $o->b = 's'; $o->b .= 't'; var_dump($o);
$sh = new P; $sh2 = $sh; $sh->s .= 'shared'; var_dump($sh2->s);
// arrays
$a = [1, 2.5, 'x', 'k' => 's', '5' => 1.0, 7 => 3];
$a[0] += 4; $a[0] *= 3; $a[1] -= 0.5; $a[1] *= 4.0; $a[2] .= 'y'; $a['k'] .= 'z'; $a['5'] += 1.5; $a[7] -= 10;
var_dump($a);
$b = $a; $b[2] .= 'copy'; var_dump($a[2], $b[2]);
$a[0] += 0.5; $a[1] += 1; $a[2] .= 3; var_dump($a[0], $a[1], $a[2]);
$a[0] = PHP_INT_MAX; $a[0] += 1; var_dump($a[0]);
$a[0] = PHP_INT_MIN; $a[0] *= -1; var_dump($a[0]);
$ra = &$a[2]; $a[2] .= 'ref'; var_dump($ra);
$a[99] .= 'new'; var_dump($a[99]);
$a['nk'] += 1.5; var_dump($a['nk']);
$k = 'k'; $a[$k . ''] .= '!'; $a[1 + 6] *= 2; var_dump($a['k'], $a[7]);
$v = $a[2] .= '?'; var_dump($v);
function loc() { $s = ['', '']; for ($i = 0; $i < 5; $i++) { $s[$i & 1] .= $i; } $f = [0.0]; for ($i = 0; $i < 4; $i++) { $f[0] += 0.25; } var_dump($s, $f); }
loc();
$nan = [NAN]; $nan[0] -= 1.0; var_dump($nan[0]);
"#####),
        r#####"int(10)
float(5)
string(4) "abab"
int(6)
float(1.5)
string(2) "xy"
float(10.5)
float(6)
string(5) "abab5"
string(1) "z"
float(9.223372036854776E+18)
float(1.8446744073709552E+19)
Cannot assign float to property P::$ti of type int
Cannot assign float to property P::$ti of type int
int(4)
float(3)
string(2) "uv"
Cannot modify readonly property P::$ro
Cannot modify readonly property P::$rs
string(6) "abab5!"
float(12)

Warning: Undefined property: P::$i in Standard input code on line 32
int(1)
string(9) "abab5!qwQ"
float(12.5)
string(10) "abab5!qwQ#"
get z
set z
get w
set w
float(20)
object(stdClass)#5 (2) {
  ["a"]=>
  float(3)
  ["b"]=>
  string(2) "st"
}
string(7) "ashared"
array(6) {
  [0]=>
  int(15)
  [1]=>
  float(8)
  [2]=>
  string(2) "xy"
  ["k"]=>
  string(2) "sz"
  [5]=>
  float(2.5)
  [7]=>
  int(-7)
}
string(2) "xy"
string(6) "xycopy"
float(15.5)
float(9)
string(3) "xy3"
float(9.223372036854776E+18)
float(9.223372036854776E+18)
string(6) "xy3ref"

Warning: Undefined array key 99 in Standard input code on line 50
string(3) "new"

Warning: Undefined array key "nk" in Standard input code on line 51
float(1.5)
string(3) "sz!"
int(-14)
string(7) "xy3ref?"
array(2) {
  [0]=>
  string(3) "024"
  [1]=>
  string(2) "13"
}
array(1) {
  [0]=>
  float(1)
}
float(NAN)
"#####
    );
}

#[test]
fn compound_assignment_to_dynamic_properties_matches_php() {
    assert_eq!(
        run(r#####"<?php
function bump($o, $n) { for ($i = 0; $i < $n; $i++) { $o->c += 1; $o->f *= 1.5; $o->s .= $i; } }
$o = new stdClass; $o->c = 0; $o->f = 1.0; $o->s = '';
bump($o, 5); var_dump($o);
unset($o->c); $o->c = 10; bump($o, 2); var_dump($o->c, $o->s);   // stale position
for ($k = 0; $k < 40; $k++) { $o->{"p$k"} = $k; }                 // grow + rehash
bump($o, 3); var_dump($o->c, $o->f, $o->s, $o->p39);
unset($o->c);
try { bump($o, 1); } catch (Throwable $e) { echo get_class($e), "\n"; }
var_dump($o->c);
$r = &$o->c; bump($o, 2); var_dump($r);                          // reference
unset($r); $o->c = 1.5; bump($o, 1); var_dump($o->c);            // type change
$o->c = PHP_INT_MAX; bump($o, 1); var_dump($o->c);               // overflow
$o->s = 5; bump($o, 1); var_dump($o->s);
#[AllowDynamicProperties] class A { public $decl = 0; }
$a = new A; $a->c = 1; $a->f = 2.0; $a->s = 'x'; bump($a, 2); var_dump($a);
class S { private $d = ['c' => 0, 'f' => 1.0, 's' => '']; function __get($n) { echo "get $n\n"; return $this->d[$n]; } function __set($n, $v) { echo "set $n\n"; $this->d[$n] = $v; } }
bump(new S, 1);
$objs = [new stdClass, new A, new stdClass];
foreach ($objs as $x) { $x->c = 1; $x->f = 1.0; $x->s = 'a'; }
for ($j = 0; $j < 3; $j++) { foreach ($objs as $x) { bump($x, 1); } }
foreach ($objs as $x) { var_dump($x->c, $x->f, $x->s); }
$sh = new stdClass; $sh->c = 1; $sh->f = 1.0; $sh->s = 's'; $alias = $sh; bump($sh, 1); var_dump($alias->c, $alias->s);
$arr = ['x' => new stdClass]; $arr['x']->c = 0; for ($i = 0; $i < 3; $i++) { $arr['x']->c += 2; } var_dump($arr['x']->c);
class T { function run() { $this->c = 0; $this->s = ''; for ($i = 0; $i < 3; $i++) { $this->c += $i; $this->s .= 'ab'; } var_dump($this->c, $this->s); } }
#[AllowDynamicProperties] class T2 extends T {}
(new T2)->run();
$v = new stdClass; $v->{'1'} = 1; $v->{'1'} += 2; var_dump($v);
$n = new stdClass; $n->c = null; $n->c += 1; $n->c .= 'z'; var_dump($n->c);
"#####),
        r#####"object(stdClass)#1 (3) {
  ["c"]=>
  int(5)
  ["f"]=>
  float(7.59375)
  ["s"]=>
  string(5) "01234"
}
int(12)
string(7) "0123401"
int(15)
float(57.6650390625)
string(10) "0123401012"
int(39)

Warning: Undefined property: stdClass::$c in Standard input code on line 2
int(1)
int(3)
float(2.5)
float(9.223372036854776E+18)
string(2) "50"
object(A)#2 (4) {
  ["decl"]=>
  int(0)
  ["c"]=>
  int(3)
  ["f"]=>
  float(4.5)
  ["s"]=>
  string(3) "x01"
}
get c
set c
get f
set f
get s
set s
int(4)
float(3.375)
string(4) "a000"
int(4)
float(3.375)
string(4) "a000"
int(4)
float(3.375)
string(4) "a000"
int(2)
string(2) "s0"
int(6)
int(3)
string(6) "ababab"
object(stdClass)#8 (1) {
  ["1"]=>
  int(3)
}
string(2) "1z"
"#####
    );
}

#[test]
fn concat_assignment_of_variables_matches_php() {
    assert_eq!(
        run(r#####"<?php
function f() {
    $s = ''; for ($i = 0; $i < 30; $i++) { $s .= chr(65 + $i % 26); $s .= 'x'; $s .= $i; } var_dump($s);
    $a = 'lit'; $b = $a; $a .= '!'; var_dump($a, $b);
    $c = 'z'; $c .= $c; $c .= $c; var_dump($c);
    $n = 5; $n .= 'k'; var_dump($n);
    $f = 1.5; $f .= ''; var_dump($f);
    $u = null; $u .= 'q'; var_dump($u);
    $t = true; $t .= 'r'; var_dump($t);
    $r = 'base'; $ref = &$r; $r .= '+'; $ref .= '-'; var_dump($r);
    $x = 'a'; $y = ($x .= 'b'); var_dump($x, $y);
    $p = 'p'; $p .= 7; $p .= 1.25; $p .= null; $p .= false; var_dump($p);
    $big = str_repeat('a', 100); for ($i = 0; $i < 1000; $i++) { $big .= 'bc'; } var_dump(strlen($big), substr($big, -5));
    $arr = 'arr'; try { $arr .= []; } catch (Throwable $e) { echo get_class($e), "\n"; } var_dump($arr);
    $o = 'o'; $o .= new class { function __toString(): string { return 'TS'; } }; var_dump($o);
    $k = 'k'; $k .= sprintf('%d', 42) . strtoupper('ab'); var_dump($k);
    $q .= 'undef'; var_dump($q);
}
f();
$g = 'global'; $g .= ' scope'; for ($i = 0; $i < 3; $i++) { $g .= $i; } var_dump($g);
"#####),
        r#####"string(110) "Ax0Bx1Cx2Dx3Ex4Fx5Gx6Hx7Ix8Jx9Kx10Lx11Mx12Nx13Ox14Px15Qx16Rx17Sx18Tx19Ux20Vx21Wx22Xx23Yx24Zx25Ax26Bx27Cx28Dx29"
string(4) "lit!"
string(3) "lit"
string(4) "zzzz"
string(2) "5k"
string(3) "1.5"
string(1) "q"
string(2) "1r"
string(6) "base+-"
string(2) "ab"
string(2) "ab"
string(6) "p71.25"
int(2100)
string(5) "cbcbc"

Warning: Array to string conversion in Standard input code on line 14
string(8) "arrArray"
string(3) "oTS"
string(5) "k42AB"

Warning: Undefined variable $q in Standard input code on line 17
string(5) "undef"
string(15) "global scope012"
"#####
    );
}

#[test]
fn one_argument_builtins_match_php() {
    assert_eq!(
        run(r#####"<?php
$fh = fopen('php://memory', 'r'); $closed = fopen('php://memory', 'r'); fclose($closed);
$vals = [0, -5, PHP_INT_MIN, 2.5, -0.0, NAN, '12', ' 7', '1e3', 'abc', '', true, false, null, [1, 2], [], ['a' => 1], new ArrayObject([1]), new stdClass, $fh, $closed, (function () { yield 1; })()];
$fns = ['is_int', 'is_string', 'is_array', 'is_bool', 'is_null', 'is_float', 'is_object', 'is_resource', 'is_scalar', 'is_numeric', 'is_iterable', 'is_countable', 'gettype', 'intval', 'floatval', 'boolval'];
foreach ($vals as $k => $v) {
    $row = [];
    foreach ($fns as $f) { $row[] = json_encode(@$f($v), JSON_PARTIAL_OUTPUT_ON_ERROR); }
    echo $k, ': ', implode(' ', $row), "\n";
}
foreach ([0, -5, 2.5, -3.5, PHP_INT_MIN, '-4', '2.5', true, null, 'x', []] as $v) {
    try { var_dump(abs($v)); } catch (TypeError $e) { echo $e->getMessage(), "\n"; }
}
foreach (['', 'abc', 'é', 65, 3.9, null, true] as $v) {
    try { var_dump(strlen($v), ord($v)); } catch (TypeError $e) { echo $e->getMessage(), "\n"; }
}
foreach ([65, 256 + 66, -1, '67', 3.7, null, true] as $v) {
    try { var_dump(bin2hex(chr($v))); } catch (TypeError $e) { echo $e->getMessage(), "\n"; }
}
foreach ([[1, 2], [], new ArrayObject([1, 2, 3]), 'x', null] as $v) {
    try { var_dump(count($v)); } catch (TypeError $e) { echo $e->getMessage(), "\n"; }
}
$o = new ArrayObject; var_dump(get_class($o), spl_object_id($o) > 0, array_is_list([1, 2]), array_is_list([1 => 1]));
$arr = ['x' => 1, 'y' => 2]; next($arr); var_dump(current($arr), key($arr));
var_dump(array_map('abs', [-1, 2.5, -3]), array_map('is_int', [1, '1']), array_map('strlen', ['a', 'bb']));
var_dump(call_user_func('gettype', 1.5), call_user_func_array('is_numeric', ['5']));
try { is_int(); } catch (ArgumentCountError $e) { echo $e->getMessage(), "\n"; }
try { is_int(1, 2); } catch (ArgumentCountError $e) { echo $e->getMessage(), "\n"; }
try { abs(); } catch (ArgumentCountError $e) { echo $e->getMessage(), "\n"; }
$fn = 'abs'; var_dump($fn(-9), $fn(value: -8));
"#####),
        r#####"0: true false false false false false false false true true false false "integer" 0 0 false
1: true false false false false false false false true true false false "integer" -5 -5 true
2: true false false false false false false false true true false false "integer" -9223372036854775808 -9.223372036854776e+18 true
3: false false false false false true false false true true false false "double" 2 2.5 true
4: false false false false false true false false true true false false "double" 0 -0 false
5: false false false false false true false false true true false false "double" 0 0 true
6: false true false false false false false false true true false false "string" 12 12 true
7: false true false false false false false false true true false false "string" 7 7 true
8: false true false false false false false false true true false false "string" 1000 1000 true
9: false true false false false false false false true false false false "string" 0 0 true
10: false true false false false false false false true false false false "string" 0 0 false
11: false false false true false false false false true false false false "boolean" 1 1 true
12: false false false true false false false false true false false false "boolean" 0 0 false
13: false false false false true false false false false false false false "NULL" 0 0 false
14: false false true false false false false false false false true true "array" 1 1 true
15: false false true false false false false false false false true true "array" 0 0 false
16: false false true false false false false false false false true true "array" 1 1 true
17: false false false false false false true false false false true true "object" 1 1 true
18: false false false false false false true false false false false false "object" 1 1 true
19: false false false false false false false true false false false false "resource" 5 5 true
20: false false false false false false false false false false false false "resource (closed)" 6 6 true
21: false false false false false false true false false false true false "object" 1 1 true
int(0)
int(5)
float(2.5)
float(3.5)
float(9.223372036854776E+18)
int(4)
float(2.5)
int(1)

Deprecated: abs(): Passing null to parameter #1 ($num) of type int|float is deprecated in Standard input code on line 11
int(0)
abs(): Argument #1 ($num) must be of type int|float, string given
abs(): Argument #1 ($num) must be of type int|float, array given

Deprecated: ord(): Providing an empty string is deprecated in Standard input code on line 14
int(0)
int(0)

Deprecated: ord(): Providing a string that is not one byte long is deprecated. Use ord($str[0]) instead in Standard input code on line 14
int(3)
int(97)

Deprecated: ord(): Providing a string that is not one byte long is deprecated. Use ord($str[0]) instead in Standard input code on line 14
int(2)
int(195)

Deprecated: ord(): Providing a string that is not one byte long is deprecated. Use ord($str[0]) instead in Standard input code on line 14
int(2)
int(54)

Deprecated: ord(): Providing a string that is not one byte long is deprecated. Use ord($str[0]) instead in Standard input code on line 14
int(3)
int(51)

Deprecated: strlen(): Passing null to parameter #1 ($string) of type string is deprecated in Standard input code on line 14

Deprecated: ord(): Passing null to parameter #1 ($character) of type string is deprecated in Standard input code on line 14

Deprecated: ord(): Providing an empty string is deprecated in Standard input code on line 14
int(0)
int(0)
int(1)
int(49)
string(2) "41"

Deprecated: chr(): Providing a value not in-between 0 and 255 is deprecated, this is because a byte value must be in the [0, 255] interval. The value used will be constrained using % 256 in Standard input code on line 17
string(2) "42"

Deprecated: chr(): Providing a value not in-between 0 and 255 is deprecated, this is because a byte value must be in the [0, 255] interval. The value used will be constrained using % 256 in Standard input code on line 17
string(2) "ff"
string(2) "43"

Deprecated: Implicit conversion from float 3.7 to int loses precision in Standard input code on line 17
string(2) "03"

Deprecated: chr(): Passing null to parameter #1 ($codepoint) of type int is deprecated in Standard input code on line 17
string(2) "00"
string(2) "01"
int(2)
int(0)
int(3)
count(): Argument #1 ($value) must be of type Countable|array, string given
count(): Argument #1 ($value) must be of type Countable|array, null given
string(11) "ArrayObject"
bool(true)
bool(true)
bool(false)
int(2)
string(1) "y"
array(3) {
  [0]=>
  int(1)
  [1]=>
  float(2.5)
  [2]=>
  int(3)
}
array(2) {
  [0]=>
  bool(true)
  [1]=>
  bool(false)
}
array(2) {
  [0]=>
  int(1)
  [1]=>
  int(2)
}
string(6) "double"
bool(true)
is_int() expects exactly 1 argument, 0 given
is_int() expects exactly 1 argument, 2 given
abs() expects exactly 1 argument, 0 given

Fatal error: Uncaught Error: Unknown named parameter $value in Standard input code:29
Stack trace:
#0 {main}
  thrown in Standard input code on line 29
"#####
    );
}

#[test]
fn one_argument_builtins_under_strict_types_match_php() {
    assert_eq!(
        run(r#####"<?php
declare(strict_types=1);
foreach (['5', 5.0, true, null] as $v) { try { var_dump(abs($v)); } catch (TypeError $e) { echo $e->getMessage(), "\n"; } }
foreach ([5, 5.5, null] as $v) { try { var_dump(strlen($v)); } catch (TypeError $e) { echo $e->getMessage(), "\n"; } }
foreach (['A', 1.5] as $v) { try { var_dump(chr($v)); } catch (TypeError $e) { echo $e->getMessage(), "\n"; } }
var_dump(is_int('5'), intval('12abc'), gettype(1));
"#####),
        r#####"abs(): Argument #1 ($num) must be of type int|float, string given
float(5)
abs(): Argument #1 ($num) must be of type int|float, true given
abs(): Argument #1 ($num) must be of type int|float, null given
strlen(): Argument #1 ($string) must be of type string, int given
strlen(): Argument #1 ($string) must be of type string, float given
strlen(): Argument #1 ($string) must be of type string, null given
chr(): Argument #1 ($codepoint) must be of type int, string given
chr(): Argument #1 ($codepoint) must be of type int, float given
bool(false)
int(12)
string(7) "integer"
"#####
    );
}

#[test]
fn compound_assignment_to_keyed_elements_matches_php() {
    assert_eq!(
        run(r#####"<?php
$a = ['x' => 1, '5' => 2, 7 => 3.5, 's' => 'ab', '07' => 4];
$a['x'] += 1; $a['5'] += 10; $a[7] -= 1.5; $a['s'] .= 'cd'; $a['07'] *= 3;
$k = '5'; $a[$k] += 100; $k = 'x'; $a[$k] *= 7; $k = '07'; $a[$k] += 1; $k = 7; $a[$k] += 1;
$k = '-3'; $a[$k] = 1; $a[$k] += 1; $a[-3] += 1;
$a['nope'] ??= 9; @$a['missing'] += 1;
$r = ($a['x'] += 5); var_dump($r);
$b = $a; $b['x'] += 1; var_dump($a['x'], $b['x']);
$m = '9223372036854775807'; $a[$m] = PHP_INT_MAX; $a[$m] += 1;
$n = '9223372036854775808'; $a[$n] = 1; $a[$n] += 1;
var_dump($a);
"#####),
        r#####"int(19)
int(19)
int(20)
array(10) {
  ["x"]=>
  int(19)
  [5]=>
  int(112)
  [7]=>
  float(3)
  ["s"]=>
  string(4) "abcd"
  ["07"]=>
  int(13)
  [-3]=>
  int(3)
  ["nope"]=>
  int(9)
  ["missing"]=>
  int(1)
  [9223372036854775807]=>
  float(9.223372036854776E+18)
  ["9223372036854775808"]=>
  int(2)
}
"#####
    );
}

#[test]
fn integer_keys_added_to_hashes_match_php() {
    assert_eq!(
        run(r#####"<?php
for ($i = 20; $i >= 0; $i -= 3) { $y[$i] = $i * 2; }
$y[-5] = 'neg'; $y[] = 'next'; $y[7] = 'again'; $y[100] = 1; $y[] = 'after100';
var_dump($y);
$h = ['a' => 1]; $h[3] = 'x'; $h[2] = 'y'; $h[] = 'z'; $h[2] = 'w';
$r = &$h[3]; $h[3] = 'via-ref'; var_dump($r, $h);
$big = []; for ($i = 999; $i >= 0; $i--) { $big[$i] = $i; } var_dump(count($big), $big[0], $big[999], array_key_first($big));
$big[] = 'end'; var_dump(array_key_last($big));
"#####),
        r#####"array(12) {
  [20]=>
  int(40)
  [17]=>
  int(34)
  [14]=>
  int(28)
  [11]=>
  int(22)
  [8]=>
  int(16)
  [5]=>
  int(10)
  [2]=>
  int(4)
  [-5]=>
  string(3) "neg"
  [21]=>
  string(4) "next"
  [7]=>
  string(5) "again"
  [100]=>
  int(1)
  [101]=>
  string(8) "after100"
}
string(7) "via-ref"
array(4) {
  ["a"]=>
  int(1)
  [3]=>
  &string(7) "via-ref"
  [2]=>
  string(1) "w"
  [4]=>
  string(1) "z"
}
int(1000)
int(0)
int(999)
int(999)
int(1000)
"#####
    );
}

#[test]
fn builtin_call_protocol_matches_php() {
    assert_eq!(
        run(r#####"<?php
class D { function __construct(public $n) {} function __destruct() { echo "dtor {$this->n}\n"; } }
// unused results of native and legacy entries
abs(-3); strlen("abc"); sqrt(4); strcmp("a", "b"); max(1, 2); array_values([1, 2]); time();
// unused refcounted results
array_values([new D(1)]); echo "after 1\n";
array_reverse([new D(2), new D(3)]); echo "after 2-3\n";
var_dump(abs(-7), abs(-2.5), abs(PHP_INT_MIN), strlen("xyz"), sqrt(16), sin(0), round(2.567, 2), intval("12abc"), gettype(1.0));
var_dump(max([1, 5, 3]), min(4, 2), strcmp("b", "a"), array_key_last([1, 2, 3]), explode(",", "a,b"));
// declines and throws
try { abs("x"); } catch (TypeError $e) { echo get_class($e), ": ", $e->getMessage(), "\n"; }
try { strlen([]); } catch (TypeError $e) { echo $e->getMessage(), "\n"; }
try { sqrt(); } catch (ArgumentCountError $e) { echo $e->getMessage(), "\n"; }
try { array_map(function ($x) { throw new Exception("in cb $x"); }, [1]); } catch (Exception $e) { echo $e->getMessage(), "\n"; }
try { $r = array_map(function ($x) { return new D($x); }, [7, 8]); unset($r); echo "freed\n"; } catch (Exception $e) {}
var_dump(abs(num: -4), strlen(string: "ab"), str_pad(string: "a", length: 3, pad_string: "-"));
var_dump(abs("-5"), abs("1.5"), abs(null ?? -1), abs(true));
$a = [3, 1, 2]; sort($a); var_dump($a, count($a), current($a), key($a));
$o = new D(9); var_dump(spl_object_id($o) > 0, get_class($o)); $o = null; echo "end\n";
function f() { return array_values([new D(10)]); } f(); echo "after f\n";
var_dump(json_decode('{"a":1}', true), preg_match('/b/', 'abc'));
"#####),
        r#####"dtor 1
after 1
dtor 3
dtor 2
after 2-3
int(7)
float(2.5)
float(9.223372036854776E+18)
int(3)
float(4)
float(0)
float(2.57)
int(12)
string(6) "double"
int(5)
int(2)
int(1)
int(2)
array(2) {
  [0]=>
  string(1) "a"
  [1]=>
  string(1) "b"
}
TypeError: abs(): Argument #1 ($num) must be of type int|float, string given
strlen(): Argument #1 ($string) must be of type string, array given
sqrt() expects exactly 1 argument, 0 given
in cb 1
dtor 7
dtor 8
freed
int(4)
int(2)
string(3) "a--"
int(5)
float(1.5)
int(1)
int(1)
array(3) {
  [0]=>
  int(1)
  [1]=>
  int(2)
  [2]=>
  int(3)
}
int(3)
int(1)
int(0)
bool(true)
string(1) "D"
dtor 9
end
dtor 10
after f
array(1) {
  ["a"]=>
  int(1)
}
int(1)
"#####
    );
}

#[test]
fn builtin_call_protocol_under_strict_types_matches_php() {
    assert_eq!(
        run(r#####"<?php declare(strict_types=1);
try { abs("5"); } catch (TypeError $e) { echo $e->getMessage(), "\n"; }
try { sqrt("4"); } catch (TypeError $e) { echo $e->getMessage(), "\n"; }
try { strlen(5); } catch (TypeError $e) { echo $e->getMessage(), "\n"; }
var_dump(abs(-1), sqrt(9), strlen("ab"), max(1, 2.5));
"#####),
        r#####"abs(): Argument #1 ($num) must be of type int|float, string given
sqrt(): Argument #1 ($num) must be of type float, string given
strlen(): Argument #1 ($string) must be of type string, int given
int(1)
float(3)
int(2)
float(2.5)
"#####
    );
}

#[test]
fn specialised_builtin_entries_match_php() {
    assert_eq!(
        run(r#####"<?php
var_dump(strcmp("a", "b"), strcasecmp("HELLO", "hello"), strncmp("abcd", "abef", 2), strncasecmp("AB", "ab", 5));
var_dump(stripos("Hello", "LL"), strrpos("hello", "l"), strripos("HELLO", "l"), strspn("42 is", "1234567890"), strcspn("abcd", "cd"));
var_dump(substr_compare("Hello", "ello", 1), lcfirst("ABC"), ucfirst("abc"), levenshtein("kitten", "sitting"), soundex("Robert"));
var_dump(unpack("N", "\x00\x00\x01\x00"), urldecode("a%20b+c"), rawurldecode("a%20b+c"), explode(",", "a,,b", -1), implode("-", [1, 2.5, "x"]), join(",", []));
var_dump(max(1, 2.0), max("apple", "banana"), min([3, 1, 2]));
"#####),
        r#####"int(-1)
int(0)
int(0)
int(0)
int(2)
int(3)
int(3)
int(2)
int(2)
int(0)
string(3) "aBC"
string(3) "Abc"
int(3)
string(4) "R163"
array(1) {
  [1]=>
  int(256)
}
string(5) "a b c"
string(5) "a b+c"
array(2) {
  [0]=>
  string(1) "a"
  [1]=>
  string(0) ""
}
string(7) "1-2.5-x"
string(0) ""
float(2)
string(6) "banana"
int(1)
"#####
    );
}

#[test]
// explode()'s message follows php-src master (8.5 lacks its hint).
fn specialised_builtin_entries_on_arrays_match_php() {
    assert_eq!(
        run(r#####"<?php
try { var_dump(max([])); } catch (ValueError $e) { echo $e->getMessage(), "\n"; }
try { var_dump(explode("", "abc")); } catch (ValueError $e) { echo $e->getMessage(), "\n"; }
try { strcmp([], "a"); } catch (TypeError $e) { echo $e->getMessage(), "\n"; }
try { array_keys("x"); } catch (TypeError $e) { echo $e->getMessage(), "\n"; }
$a = [1, 2, 3, 'k' => 4]; var_dump(array_keys($a), array_values($a), array_merge($a, [5]), array_is_list($a), array_first($a), array_last($a), array_key_first($a), array_key_last($a));
var_dump(array_slice($a, 1, 2), array_slice($a, -1, 1, true), array_pad([1], 3, 0), array_reverse($a), array_replace([1, 2], [1 => 'b']), array_flip(['a', 'b']));
var_dump(array_column([['id' => 1, 'n' => 'x'], ['id' => 2, 'n' => 'y']], 'n', 'id'), array_diff_key(['a' => 1, 'b' => 2], ['a' => 0]), array_intersect_key(['a' => 1, 'b' => 2], ['a' => 0]));
var_dump(array_key_exists('k', $a), key_exists(9, $a));
$s = [3, 1, 2]; sort($s); rsort($s); $as = ['b' => 2, 'a' => 1]; asort($as); ksort($as); krsort($as); var_dump($s, $as);
$n = ['img12', 'img10', 'IMG2']; natsort($n); natcasesort($n); var_dump($n);
$u = [3, 1, 2]; usort($u, fn($x, $y) => $x <=> $y); var_dump($u);
try { usort($u, function ($x, $y) { throw new Exception("cmp"); }); } catch (Exception $e) { echo $e->getMessage(), "\n"; }
$st = [1, 2]; array_push($st, 3, 4); var_dump(array_pop($st), array_shift($st), array_unshift($st, 0), $st, array_splice($st, 1, 1, ['x']), $st);
$p = [1, 2, 3]; var_dump(next($p), next($p), next($p), prev($p), reset($p), end($p));
mt_srand(42); var_dump(mt_rand(1, 100), rand(1, 10) >= 1);
var_dump(json_decode('[1,{"a":2}]'), json_decode('{"a":', true), json_last_error());
var_dump(preg_match('/(b)(c)/', 'abcd', $m), $m, preg_match_all('/\d/', 'a1b2', $mm), $mm);
var_dump(defined('PHP_VERSION'), function_exists('strlen'), class_exists('stdClass'), method_exists('ArrayObject', 'count'), property_exists('Exception', 'message'));
var_dump(atan2(1, 1), fmod(10, 3), hypot(3, 4), fdiv(1, 0), ip2long("1.2.3.4"), hrtime() !== false, array_reduce([1, 2, 3], fn($c, $x) => $c + $x, 0));
var_dump(array_map(null, [1, 2], ['a', 'b']), array_filter([0, 1, 2, null]), array_find([1, 2, 3], fn($x) => $x > 1), array_any([1], fn($x) => $x > 5));
var_dump(get_mangled_object_vars(new ArrayObject([1])), date_get_last_errors());
"#####),
        r#####"max(): Argument #1 ($value) must contain at least one element
explode(): Argument #1 ($separator) must not be empty, use str_split() to split a string into characters
strcmp(): Argument #1 ($string1) must be of type string, array given
array_keys(): Argument #1 ($array) must be of type array, string given
array(4) {
  [0]=>
  int(0)
  [1]=>
  int(1)
  [2]=>
  int(2)
  [3]=>
  string(1) "k"
}
array(4) {
  [0]=>
  int(1)
  [1]=>
  int(2)
  [2]=>
  int(3)
  [3]=>
  int(4)
}
array(5) {
  [0]=>
  int(1)
  [1]=>
  int(2)
  [2]=>
  int(3)
  ["k"]=>
  int(4)
  [3]=>
  int(5)
}
bool(false)
int(1)
int(4)
int(0)
string(1) "k"
array(2) {
  [0]=>
  int(2)
  [1]=>
  int(3)
}
array(1) {
  ["k"]=>
  int(4)
}
array(3) {
  [0]=>
  int(1)
  [1]=>
  int(0)
  [2]=>
  int(0)
}
array(4) {
  ["k"]=>
  int(4)
  [0]=>
  int(3)
  [1]=>
  int(2)
  [2]=>
  int(1)
}
array(2) {
  [0]=>
  int(1)
  [1]=>
  string(1) "b"
}
array(2) {
  ["a"]=>
  int(0)
  ["b"]=>
  int(1)
}
array(2) {
  [1]=>
  string(1) "x"
  [2]=>
  string(1) "y"
}
array(1) {
  ["b"]=>
  int(2)
}
array(1) {
  ["a"]=>
  int(1)
}
bool(true)
bool(false)
array(3) {
  [0]=>
  int(3)
  [1]=>
  int(2)
  [2]=>
  int(1)
}
array(2) {
  ["b"]=>
  int(2)
  ["a"]=>
  int(1)
}
array(3) {
  [2]=>
  string(4) "IMG2"
  [1]=>
  string(5) "img10"
  [0]=>
  string(5) "img12"
}
array(3) {
  [0]=>
  int(1)
  [1]=>
  int(2)
  [2]=>
  int(3)
}
cmp
int(4)
int(1)
int(3)
array(3) {
  [0]=>
  int(0)
  [1]=>
  int(2)
  [2]=>
  int(3)
}
array(1) {
  [0]=>
  int(2)
}
array(3) {
  [0]=>
  int(0)
  [1]=>
  string(1) "x"
  [2]=>
  int(3)
}
int(2)
int(3)
bool(false)
bool(false)
int(1)
int(3)
int(43)
bool(true)
array(2) {
  [0]=>
  int(1)
  [1]=>
  object(stdClass)#2 (1) {
    ["a"]=>
    int(2)
  }
}
NULL
int(4)
int(1)
array(3) {
  [0]=>
  string(2) "bc"
  [1]=>
  string(1) "b"
  [2]=>
  string(1) "c"
}
int(2)
array(1) {
  [0]=>
  array(2) {
    [0]=>
    string(1) "1"
    [1]=>
    string(1) "2"
  }
}
bool(true)
bool(true)
bool(true)
bool(true)
bool(true)
float(0.7853981633974483)
float(1)
float(5)
float(INF)
int(16909060)
bool(true)
int(6)
array(2) {
  [0]=>
  array(2) {
    [0]=>
    int(1)
    [1]=>
    string(1) "a"
  }
  [1]=>
  array(2) {
    [0]=>
    int(2)
    [1]=>
    string(1) "b"
  }
}
array(2) {
  [1]=>
  int(1)
  [2]=>
  int(2)
}
int(2)
bool(false)
array(0) {
}
bool(false)
"#####
    );
}

#[test]
fn frameless_calls_match_php() {
    assert_eq!(
        run(r#####"<?php
class D { function __construct(public $n) {} function __destruct() { echo "dtor {$this->n}\n"; } }
$a = 1; $b = 2.5; $s = " Hello World "; $arr = [1, "2", 3];
var_dump(max($a, $b), min($a, $b), max("10", "9"), min([1], [0]), in_array("2", $arr), in_array("2", $arr, true));
var_dump(trim($s), rtrim($s), ltrim($s), trim($s, " Hd"), implode(",", $arr), implode($arr), strtoupper($s), strtolower($s));
var_dump(dirname("/a/b/c"), dirname("/a/b/c", 2), strstr("user@host", "@"), strstr("user@host", "@", true), strpos($s, "o"), strpos($s, "o", 6), strpos($s, "zz"));
var_dump(str_contains($s, "World"), str_starts_with($s, " H"), str_ends_with($s, "d "), substr($s, 1), substr($s, 1, 3), substr($s, -3, 2));
var_dump(strtr("abc", "ab", "xy"), strtr("hi all", ["hi" => "bye"]), str_replace("l", "L", $s), dechex(255), is_numeric("1e3"), is_numeric("x"));
var_dump(property_exists("D", "n"), class_exists("D"), class_exists("Nope", false), preg_match("/o/", $s), preg_replace("/o/", "0", $s));
// unused results and temporaries
max($a, $b); trim(" x "); strtolower("A" . $a); in_array("x", [new D(1)], true); echo "after\n";
$t = max(new D(2), new D(3)); var_dump($t->n); unset($t); echo "end max\n";
// references and undefined operands go to the full path
$r = &$s; var_dump(trim($r)); var_dump(@strtolower($undef));
try { strpos($s, "o", 100); } catch (ValueError $e) { echo $e->getMessage(), "\n"; }
try { var_dump(max([])); } catch (ValueError $e) { echo $e->getMessage(), "\n"; }
try { var_dump(in_array(1, "x")); } catch (TypeError $e) { echo $e->getMessage(), "\n"; }
try { var_dump(implode(",", "x")); } catch (TypeError $e) { echo $e->getMessage(), "\n"; }
var_dump(substr([] ?: "abc", 0, 1), trim(123), strtoupper(1.5), str_contains(12345, 34));
"#####),
        r#####"float(2.5)
int(1)
string(2) "10"
array(1) {
  [0]=>
  int(0)
}
bool(true)
bool(true)
string(11) "Hello World"
string(12) " Hello World"
string(12) "Hello World "
string(9) "ello Worl"
string(5) "1,2,3"
string(3) "123"
string(13) " HELLO WORLD "
string(13) " hello world "
string(4) "/a/b"
string(2) "/a"
string(5) "@host"
string(4) "user"
int(5)
int(8)
bool(false)
bool(true)
bool(true)
bool(true)
string(12) "Hello World "
string(3) "Hel"
string(2) "ld"
string(3) "xyc"
string(7) "bye all"
string(13) " HeLLo WorLd "
string(2) "ff"
bool(true)
bool(false)
bool(true)
bool(true)
bool(false)
int(1)
string(13) " Hell0 W0rld "
dtor 1
after
dtor 2
int(3)
dtor 3
end max
string(11) "Hello World"
string(0) ""
strpos(): Argument #3 ($offset) must be contained in argument #1 ($haystack)
max(): Argument #1 ($value) must contain at least one element
in_array(): Argument #2 ($haystack) must be of type array, string given
implode(): Argument #2 ($array) must be of type ?array, string given
string(1) "a"
string(3) "123"
string(3) "1.5"
bool(true)
"#####
    );
}

#[test]
fn frameless_calls_under_strict_types_match_php() {
    assert_eq!(
        run(r#####"<?php declare(strict_types=1);
try { var_dump(trim(123)); } catch (TypeError $e) { echo $e->getMessage(), "\n"; }
try { var_dump(strpos("abc", "b", "1")); } catch (TypeError $e) { echo $e->getMessage(), "\n"; }
try { var_dump(str_contains(12345, "3")); } catch (TypeError $e) { echo $e->getMessage(), "\n"; }
var_dump(max(1, 2), trim(" a "), in_array(1, [1]), substr("abc", 1));
"#####),
        r#####"trim(): Argument #1 ($string) must be of type string, int given
strpos(): Argument #3 ($offset) must be of type int, string given
str_contains(): Argument #1 ($haystack) must be of type string, int given
int(2)
string(1) "a"
bool(true)
string(2) "bc"
"#####
    );
}

#[test]
fn closure_calls_match_php() {
    assert_eq!(
        run(r#####"<?php
class A {
    public $v = 'a';
    function get() { return function ($x) { return $this->v . $x; }; }
    static function st() { return static function () { return static::class; }; }
    function __destruct() { echo "dtor A\n"; }
}
class B extends A { public $v = 'b'; }
$f = fn($x) => $x * 2;
for ($i = 0; $i < 3; $i++) { echo $f($i), " "; } echo "\n";
$o = new B; $g = $o->get(); echo $g(1), $g(2), "\n";
$s = B::st(); echo $s(), "\n";
$h = Closure::bind(function () { return $this->v; }, new A, A::class); echo $h(), "\n";
$k = $g->bindTo(new A); echo $k(3), "\n"; unset($k); echo "after unbind\n";
$n = 5; $u = function ($x) use ($n, &$total) { $total += $x + $n; return $total; }; $u(1); echo $u(2), " ", $total, "\n";
$fc = strlen(...); echo $fc("abcd"), "\n";
$fm = $o->get(...); echo $fm()("z"), "\n";
$fromc = Closure::fromCallable([$o, 'get']); echo get_class($fromc()), "\n";
$fact = function ($n) use (&$fact) { return $n <= 1 ? 1 : $n * $fact($n - 1); }; echo $fact(6), "\n";
$self = function () use (&$self) { $self = null; return "dropped self"; }; echo $self(), "\n"; var_dump($self);
$gen = function () { yield 1; yield 2; }; foreach ($gen() as $y) echo $y; echo "\n";
$byref = function (&$a) { $a++; }; $z = 1; $byref($z); $byref($z); echo $z, "\n";
$def = function ($a, $b = 10, ...$rest) { return $a + $b + count($rest); }; echo $def(1), " ", $def(1, 2, 3, 4), "\n";
$named = fn($a, $b) => "$a-$b"; echo $named(b: 2, a: 1), "\n";
$st = function () { static $c = 0; return ++$c; }; $st(); $st(); echo $st(), "\n";
$st2 = $st->bindTo(null); echo $st2(), "\n";
try { $thr = function () { throw new Exception("boom"); }; $thr(); } catch (Exception $e) { echo $e->getMessage(), "\n"; }
$typed = function (int $x): string { return "i$x"; }; echo $typed("5"), "\n";
try { $typed("x"); } catch (TypeError $e) { echo get_class($e), "\n"; }
$arr = [fn() => 'in array']; echo $arr[0](), "\n";
$obj = new class { public $cb; }; $obj->cb = fn() => 'prop'; echo ($obj->cb)(), "\n";
unset($g, $o, $fm, $fromc); echo "unset o\n";
$o2 = new A; $c2 = $o2->get(); unset($o2); echo $c2('!'), "\n"; unset($c2); echo "end\n";
"#####),
        r#####"0 2 4 
b1b2
B
a
a3
dtor A
after unbind
13 13
4
bz
Closure
720
dropped self
NULL
12
3
11 5
1-2
3
4
boom
i5
TypeError
in array
prop
dtor A
unset o
a!
dtor A
end
dtor A
"#####
    );
}

#[test]
fn constructed_objects_lifetimes_match_php() {
    assert_eq!(
        run(r#####"<?php
class N { public $peer; function __construct(public $id) { echo "ctor {$this->id}\n"; } function __destruct() { echo "dtor {$this->id}\n"; } }
class Keep { static $all = []; function __construct() { self::$all[] = $this; } }
$a = new N(1); $a = new N(2); echo "replaced\n";
for ($i = 3; $i < 6; $i++) { $o = new N($i); } echo "loop done\n";
$x = new N(6); $y = new N(7); $x->peer = $y; $y->peer = $x; unset($x, $y); echo "cycle made\n"; var_dump(gc_collect_cycles()); echo "collected\n";
new N(8); echo "temp\n";
$k = new Keep; $k2 = new Keep; var_dump(count(Keep::$all));
function make($i) { return new N($i); } $m = make(9); echo $m->id, "\n"; unset($m);
class P { function __construct() { $this->self = $this; } public $self; function __destruct() { echo "dtor P\n"; } }
$p = new P; unset($p); echo "P unset\n"; var_dump(gc_collect_cycles() >= 1);
$objs = []; for ($i = 0; $i < 3; $i++) { $objs[] = new N(10 + $i); } $objs = null; echo "array gone\n";
echo "end\n";
"#####),
        r#####"ctor 1
ctor 2
dtor 1
replaced
ctor 3
ctor 4
dtor 3
ctor 5
dtor 4
loop done
ctor 6
ctor 7
cycle made
dtor 7
dtor 6
int(2)
collected
ctor 8
dtor 8
temp
int(2)
ctor 9
9
dtor 9
P unset
dtor P
bool(true)
ctor 10
ctor 11
ctor 12
dtor 10
dtor 11
dtor 12
array gone
end
dtor 5
dtor 2
"#####
    );
}

#[test]
fn list_element_appends_match_php() {
    assert_eq!(
        run(r#####"<?php
$a = [0, 1, 2, 3]; unset($a[3], $a[2]); $a[2] = 'x'; $a[] = 'next'; var_dump($a);
$b = [0, 1, 2, 3]; unset($b[3], $b[2]); $k = 2; $b[$k] = 'y'; $b[] = 'n2'; var_dump($b);
$c = [0, 1, 2]; array_pop($c); $c[2] = 'z'; $c[] = 'n3'; var_dump($c);
$d = []; for ($i = 0; $i < 20; $i++) { $d[$i] = $i * 2; } $d[] = 'tail'; var_dump(count($d), array_key_last($d), $d[19]);
$e = [1, 2]; $e[2] = 3.5; $e[3] = true; $e[4] = null; $e[] = 'end'; var_dump($e);
$f = [1, 2]; $g = $f; $f[2] = 3; var_dump($f, $g);
$h = [1, 2]; $h[5] = 6; $h[] = 7; var_dump($h);
"#####),
        r#####"array(4) {
  [0]=>
  int(0)
  [1]=>
  int(1)
  [2]=>
  string(1) "x"
  [3]=>
  string(4) "next"
}
array(4) {
  [0]=>
  int(0)
  [1]=>
  int(1)
  [2]=>
  string(1) "y"
  [3]=>
  string(2) "n2"
}
array(4) {
  [0]=>
  int(0)
  [1]=>
  int(1)
  [2]=>
  string(1) "z"
  [3]=>
  string(2) "n3"
}
int(21)
int(20)
int(38)
array(6) {
  [0]=>
  int(1)
  [1]=>
  int(2)
  [2]=>
  float(3.5)
  [3]=>
  bool(true)
  [4]=>
  NULL
  [5]=>
  string(3) "end"
}
array(3) {
  [0]=>
  int(1)
  [1]=>
  int(2)
  [2]=>
  int(3)
}
array(2) {
  [0]=>
  int(1)
  [1]=>
  int(2)
}
array(4) {
  [0]=>
  int(1)
  [1]=>
  int(2)
  [5]=>
  int(6)
  [6]=>
  int(7)
}
"#####
    );
}

/// Root buffer counts, cycle collection and destructor order around
/// constructed objects, freed or kept, between array roots (`gc_status`).
#[test]
fn constructed_object_roots_match_php() {
    assert_eq!(
        run(r#####"<?php
class D2 { public $o; public $n; function __construct($n) { $this->n = $n; } function __destruct() { echo "d{$this->n} "; } }
class P { public $x; function __construct($x) { $this->x = $x; } }
function roots() { $s = gc_status(); return $s['roots']; }

// roots counted for constructed objects, freed or kept
$a = new P(1); echo roots(), "\n";
$b = new P(2); echo roots(), "\n";
$a = null; echo roots(), "\n";
$keep = [];
for ($i = 0; $i < 5; $i++) { $keep[] = new P($i); }
echo roots(), "\n";
for ($i = 0; $i < 5; $i++) { $t = new P($i); }
echo roots(), "\n";
unset($t, $keep, $b);
echo roots(), "\n";

// cycles made in constructors, collected in buffer order
for ($i = 0; $i < 4; $i++) { $x = new D2($i); $x->o = $x; }
unset($x);
echo "\n", gc_collect_cycles(), "\n";
$p = new D2(10); $q = new D2(11); $p->o = $q; $q->o = $p;
$r = new D2(12);
unset($p, $q);
echo roots(), " ", gc_collect_cycles(), "\n";
unset($r);
echo "\n";

// threshold runs with many constructed cyclic objects
gc_disable();
$d = new P(1); echo roots(), "\n";
gc_enable();
$e = new P(2); echo roots(), "\n";
$w = WeakReference::create($e);
$e = null; var_dump($w->get());
echo roots(), " ", gc_collect_cycles(), "\n";
class D { public $o; public $n; function __construct($n) { $this->n = $n; } function __destruct() { echo "d{$this->n} "; } }
function st() { $s = gc_status(); return $s['roots'] . '/' . $s['buffer_size']; }
function mk() { $a = [1]; $b = &$a; return [$a, &$b]; }

$o = null;
for ($i = 0; $i < 3; $i++) { $o = new P($i); echo st(), ' '; }
echo "\n";
// array roots between constructions
$arrs = [];
for ($i = 0; $i < 3; $i++) {
    $a = [$i]; $r = &$a; $arrs[] = &$r; unset($r, $a);
    $o = new P($i);
    echo st(), ' ';
}
echo "\n";
// arrays freed while buffered, then constructed objects
$t = []; for ($i = 0; $i < 4; $i++) { $x = [$i]; $y = &$x; $t[] = $x; unset($y, $x); }
echo st(), ' ';
$t = null;
echo st(), ' ';
$o = new P(1); echo st(), ' ';
$o2 = new P(2); echo st(), ' ';
$o = $o2 = null; echo st(), "\n";
// keep several, free in other orders
$k = [];
for ($i = 0; $i < 6; $i++) { $k[$i] = new D($i); }
echo st(), ' ';
unset($k[2], $k[0]); echo st(), ' ';
$k[] = new D(6); $k[] = new D(7); echo st(), ' ';
$k[5]->o = $k[6]; $k[6]->o = $k[5];
$k = null; echo st(), ' ', gc_collect_cycles(), ' ', st(), "\n";
"#####),
        r#####"1
2
1
6
7
0

d1 d0 d2 d3 4
3 d10 d11 2
d12 
1
2
NULL
2 0
1/16384 1/16384 1/16384 
2/16384 3/16384 4/16384 
8/16384 4/16384 4/16384 5/16384 3/16384
9/16384 d2 d0 7/16384 9/16384 d1 d3 d4 d7 5/16384 d6 d5 2 0/16384
"#####
    );
}

/// A collection compacts the one root buffer php-src has: live arrays
/// buffered between object roots leave holes that the last roots fill, so
/// their destructors run first.
#[test]
fn collection_order_with_array_roots_matches_php() {
    assert_eq!(
        run(r#####"<?php
class D { public $o; public $n; function __destruct() { echo "d{$this->n} "; } }
$keep = [];
for ($i = 0; $i < 8; $i++) {
    $c = new D; $c->o = $c; $c->n = $i;
    if ($i % 3 == 0) { $q = [$i]; $qq = &$q; $keep[] = $q; unset($qq, $q); }
}
$c = null;
gc_collect_cycles(); echo "\n";
"#####),
        r#####"d7 d0 d1 d2 d6 d3 d4 d5 
"#####
    );
}

/// A constructor whose `$this` crosses the root threshold collects right
/// there, before the next op releases anything else (php-src collects
/// inside `gc_possible_root_when_full`).
#[test]
fn threshold_runs_with_constructed_cycles_match_php() {
    assert_eq!(
        run(r#####"<?php
class P { public $x; function __construct($x) { $this->x = $x; } }
function roots() { $s = gc_status(); return $s['roots']; }
// threshold runs with many constructed cyclic objects
$s0 = gc_status();
for ($i = 0; $i < 25000; $i++) { $c = new P($i); $c->x = $c; }
$s1 = gc_status();
echo $s1['runs'] - $s0['runs'], " ", $s1['collected'] - $s0['collected'], " ", $s1['roots'], "\n";
gc_disable();
$d = new P(1); echo roots(), "\n";
gc_enable();
$e = new P(2); echo roots(), "\n";
$w = WeakReference::create($e);
$e = null; var_dump($w->get());
echo roots(), " ", gc_collect_cycles(), "\n";
"#####),
        r#####"2 19998 5002
5003
5004
NULL
5004 5001
"#####
    );
}

#[test]
fn extra_arguments_are_released_after_the_locals_like_php() {
    assert_eq!(
        run(r#####"<?php
class D { function __construct(public $n) {} function __destruct() { echo "d{$this->n} "; } }
function f($a) { $l = new D('l'); echo "in "; return count(func_get_args()); }
echo f(new D(1), new D(2), new D(3)), "\n";
function g($a) { $x = 'v'; $$x = new D('sym'); echo "g "; }
g(1, new D('e1'), [new D('e2')]);
echo "\n";
function h($a) { $r = func_get_args(); throw new Exception('x'); }
try { h(1, new D('h1'), 'str' . mt_rand(1, 1)); } catch (Exception $e) { echo "caught "; }
echo "\n";
$v = 5; function k($a) { return func_get_arg(1); }
$ref = &$v; echo k(1, $ref, [1, 2]), "\n";
class M { function m($a) { return func_num_args(); } }
$m = new M; echo $m->m(1, new D('m1'), new D('m2')), "\n";
echo "end\n";
"#####),
        r#####"in d1 dl d2 d3 3
g dsym de1 de2 
caught 
5
dm1 dm2 3
end
dh1 "#####
    );
}

#[test]
fn string_callables_resolve_like_php_when_reused_and_declared_later() {
    assert_eq!(
        run(r#####"<?php
$names = ['strtoupper', 'StrToLower', '\strrev', 'mine', 'Mine', '\MINE', 'later'];
function mine($x) { return "mine($x)"; }
foreach ([1, 2] as $round) {
    foreach ($names as $n) {
        if (is_callable($n)) {
            echo $n, ' => ', call_user_func($n, 'AbC'), "\n";
        } else {
            echo $n, " not callable\n";
            try { call_user_func($n, 1); } catch (TypeError $e) { echo get_class($e), ': ', $e->getMessage(), "\n"; }
        }
    }
    if ($round == 1) { eval('function later($x) { return "later($x)"; }'); }
}
$cb = 'mine';
for ($i = 0; $i < 3; $i++) { echo call_user_func_array($cb, [$i]), ' '; }
echo "\n";
$f = fn($x) => "arrow($x)";
echo call_user_func($f, 5), "\n";
echo implode(',', array_map('strrev', ['ab', 'cd'])), "\n";
"#####),
        r#####"strtoupper => ABC
StrToLower => abc
\strrev => CbA
mine => mine(AbC)
Mine => mine(AbC)
\MINE => mine(AbC)
later not callable
TypeError: call_user_func(): Argument #1 ($callback) must be a valid callback, function "later" not found or invalid function name
strtoupper => ABC
StrToLower => abc
\strrev => CbA
mine => mine(AbC)
Mine => mine(AbC)
\MINE => mine(AbC)
later => later(AbC)
mine(0) mine(1) mine(2) 
arrow(5)
ba,dc
"#####
    );
}

#[test]
fn static_property_writes_repeated_through_one_site_match_php() {
    assert_eq!(
        run(r#####"<?php
class A {
    public static $cache = [];
    protected static $p = [];
    private static $priv = 0;
    public static int $typed = 0;
    public static array $tarr = [];
    public static ?array $nul = null;
    public private(set) static array $ro = [];
    static function add($k, $v) { self::$cache[$k] = $v; static::$p[] = $k; self::$priv++; return self::$priv; }
    static function addRo($k) { self::$ro[$k] = 1; }
    static function ref() { $r = &self::$cache; $r['viaref'] = 1; }
}
class B extends A {
    static function addP($k) { parent::$p[$k] = 1; self::$p[] = 'b'; return count(parent::$p); }
}
trait T { public static $ts = []; static function tadd($k) { self::$ts[] = $k; return count(self::$ts); } }
class C { use T; }
for ($i = 0; $i < 4; $i++) { echo A::add("k$i", $i), ' '; }
echo "\n", json_encode(A::$cache), "\n";
for ($i = 0; $i < 3; $i++) { echo B::addP("x$i"), ' '; }
echo "\n";
for ($i = 0; $i < 3; $i++) { A::$tarr[] = $i; A::$tarr['k'] = 'v'; }
echo json_encode(A::$tarr), "\n";
for ($i = 0; $i < 2; $i++) { try { A::$typed[] = 1; } catch (Error $e) { echo get_class($e), ': ', $e->getMessage(), "\n"; } }
for ($i = 0; $i < 2; $i++) { A::$nul[] = $i; }
echo json_encode(A::$nul), "\n";
for ($i = 0; $i < 2; $i++) { A::addRo("r$i"); }
echo json_encode(A::$ro), "\n";
for ($i = 0; $i < 2; $i++) { try { A::$ro['out'] = 1; } catch (Error $e) { echo get_class($e), ': ', $e->getMessage(), "\n"; } }
for ($i = 0; $i < 2; $i++) { try { A::$priv++; } catch (Error $e) { echo get_class($e), ': ', $e->getMessage(), "\n"; } }
A::ref(); A::ref(); echo json_encode(A::$cache), "\n";
for ($i = 0; $i < 3; $i++) { echo C::tadd($i), ' '; }
echo "\n";
function byref(&$x) { $x[] = 'byref'; }
for ($i = 0; $i < 2; $i++) { byref(A::$cache); }
echo count(A::$cache), "\n";
for ($i = 0; $i < 2; $i++) { unset(A::$cache['k0']); }
echo count(A::$cache), "\n";
"#####),
        r#####"1 2 3 4 
{"k0":0,"k1":1,"k2":2,"k3":3}
6 8 10 
{"0":0,"k":"v","1":1,"2":2}
Error: Cannot use a scalar value as an array
Error: Cannot use a scalar value as an array
[0,1]
{"r0":1,"r1":1}
Error: Cannot indirectly modify private(set) property A::$ro from global scope
Error: Cannot indirectly modify private(set) property A::$ro from global scope
Error: Cannot access private property A::$priv
Error: Cannot access private property A::$priv
{"k0":0,"k1":1,"k2":2,"k3":3,"viaref":1}
1 2 3 
7
6
"#####
    );
}

#[test]
fn by_reference_send_errors_match_php() {
    assert_eq!(
        run(r#####"<?php
function f(&$a) { $a = 'set'; }
function v($x, &...$r) { foreach ($r as &$e) { $e = 'v'; } }
class K { function m(&$p) { $p++; } static function s(int $i, array &$arr) { $arr[] = $i; } }
$t = [];
try { f(1); } catch (Error $e) { echo $e->getMessage(), "\n"; }
try { f(strtoupper('x')); } catch (Error $e) { echo $e->getMessage(), "\n"; }
$x = 1; f($x); echo $x, "\n";
try { v(1, 2); } catch (Error $e) { echo $e->getMessage(), "\n"; }
$a = 1; $b = 2; v(0, $a, $b); echo "$a $b\n";
try { (new K)->m(5); } catch (Error $e) { echo $e->getMessage(), "\n"; }
try { K::s(1, [1]); } catch (Error $e) { echo $e->getMessage(), "\n"; }
K::s(2, $t); echo json_encode($t), "\n";
try { sort([3, 1]); } catch (Error $e) { echo $e->getMessage(), "\n"; }
try { array_push([], 1); } catch (Error $e) { echo $e->getMessage(), "\n"; }
$arr = [3, 1, 2];
for ($i = 0; $i < 3; $i++) { sort($arr); }
echo json_encode($arr), "\n";
echo json_encode(array_multisort($arr)), "\n";
function g() { return [2, 1]; }
echo @end(g()), "\n";
$s = 'a b'; preg_match('/(\w)/', $s, $m); echo $m[1], "\n";
try { preg_match('/x/', 'x', null); } catch (Error $e) { echo $e->getMessage(), "\n"; }
$cb = 'f';
try { $cb(1); } catch (Error $e) { echo $e->getMessage(), "\n"; }
try { call_user_func_array('f', [1]); echo "cufa ok\n"; } catch (Error $e) { echo $e->getMessage(), "\n"; }
"#####),
        r#####"f(): Argument #1 ($a) could not be passed by reference

Notice: Only variables should be passed by reference in Standard input code on line 7
set
v(): Argument #2 could not be passed by reference
v v
K::m(): Argument #1 ($p) could not be passed by reference
K::s(): Argument #2 ($arr) could not be passed by reference
[2]
sort(): Argument #1 ($array) could not be passed by reference
array_push(): Argument #1 ($array) could not be passed by reference
[1,2,3]
true
1
a
preg_match(): Argument #3 ($matches) could not be passed by reference
f(): Argument #1 ($a) could not be passed by reference

Warning: f(): Argument #1 ($a) must be passed by reference, value given in Standard input code on line 26
cufa ok
"#####
    );
}

#[test]
fn property_isset_by_visibility_and_scope_matches_php() {
    assert_eq!(
        run(r#####"<?php
class P { private $pp = 1; protected $pr = 2; public $pu = 3; public $nul = null;
  function chk($o) { return [isset($o->pp), isset($o->pr), isset($o->pu), empty($o->pr), isset($o->dyn)]; } }
class C extends P { private $pp = 'c'; function chkc($o) { return [isset($o->pp), isset($o->pr), empty($o->pp)]; } }
class M { private $hid = 5; function __isset($n) { echo "__isset($n) "; return $n !== 'no'; } function __get($n) { return 0; } }
$p = new P; $c = new C; $m = new M; $s = new stdClass; $s->a = 1; $s->z = 0;
$d = new P; $d->dyn = 'x'; unset($d->pu);
for ($i = 0; $i < 2; $i++) {
  echo json_encode([isset($p->pp), isset($p->pr), isset($p->pu), isset($p->nul), isset($p->nope), empty($p->pu)]), "\n";
  echo json_encode($p->chk($c)), json_encode($c->chkc($c)), json_encode($p->chk($d)), "\n";
  echo json_encode([isset($s->a), isset($s->b), empty($s->z), empty($s->a)]), "\n";
  echo json_encode([isset($m->hid), isset($m->no), empty($m->x), isset($m->x)]), "\n";
  $n = 'pu'; echo json_encode([isset($d->$n), isset($d->dyn), empty($d->dyn)]), "\n";
}
"#####),
        r#####"
Deprecated: Creation of dynamic property P::$dyn is deprecated in Standard input code on line 7
[false,false,true,false,false,false]
[true,true,true,false,false][true,true,false][true,true,false,false,true]
[true,false,true,false]
__isset(hid) __isset(no) __isset(x) __isset(x) [true,false,true,true]
[false,true,false]
[false,false,true,false,false,false]
[true,true,true,false,false][true,true,false][true,true,false,false,true]
[true,false,true,false]
__isset(hid) __isset(no) __isset(x) __isset(x) [true,false,true,true]
[false,true,false]
"#####
    );
}

#[test]
fn declared_properties_of_classes_with_magic_methods_match_php() {
    assert_eq!(
        run(r#####"<?php
class BT {
    public $name = 'n'; public $attrs = null; public $style = []; private $priv = 'p';
    function __construct(array $args) { foreach ($args as $k => $v) { $this->$k = $v; } }
    function __get($n) { echo "__get($n) "; return $this->$n ?? 'magic'; }
    function __set($n, $v) { echo "__set($n) "; if ($n === 'gone') { $this->gone2 = $v; } }
    function __isset($n) { echo "__isset($n) "; return $n === 'virt'; }
    function __unset($n) { echo "__unset($n) "; }
}
for ($i = 0; $i < 2; $i++) {
    $b = new BT(['name' => "b$i", 'attrs' => [1], 'style' => 's', 'priv' => 'x', 'other' => 1]);
    echo "\n", json_encode([$b->name, $b->attrs, $b->style]), "\n";
    echo json_encode([isset($b->name), isset($b->attrs), isset($b->virt), isset($b->none), empty($b->style)]), "\n";
    unset($b->style);
    echo json_encode(isset($b->style)), ' ', json_encode($b->style), "\n";
    $b->style = 'back';
    echo json_encode($b->style), "\n";
    unset($b->name);
    $b->name = 'again';
    echo $b->name, "\n";
    echo $b->priv, "\n";
    $b->priv = 'outside';
    echo "\n";
    $b->gone = 1;
    echo "\n", json_encode(get_object_vars($b)), "\n";
}
class Plain { public $a = 1; public $b; }
$p = new Plain; $p->a = 2; $p->b = 3; unset($p->b); $p->b = 4; echo json_encode([$p->a, $p->b, isset($p->b)]), "\n";
"#####),
        r#####"__set(other) 
["b0",[1],"s"]
__isset(virt) __isset(none) [true,true,true,false,false]
__isset(style) false __get(style) __isset(style) "magic"
__set(style) __get(style) __isset(style) "magic"
__set(name) __get(name) __isset(name) magic
__get(priv) x
__set(priv) 
__set(gone) __set(gone2) 
{"attrs":[1]}
__set(other) 
["b1",[1],"s"]
__isset(virt) __isset(none) [true,true,true,false,false]
__isset(style) false __get(style) __isset(style) "magic"
__set(style) __get(style) __isset(style) "magic"
__set(name) __get(name) __isset(name) magic
__get(priv) x
__set(priv) 
__set(gone) __set(gone2) 
{"attrs":[1]}
[2,4,true]
"#####
    );
}

#[test]
fn preg_match_named_groups_with_flags_match_php() {
    assert_eq!(
        run(r#####"<?php
$cases = [
  ['/(?<a>x)(?<b>y)?(z)?/', 'xq'],
  ['/(?<a>x)(?<b>y)?(?<c>z)/', 'xz'],
  ['/(?J)(?<n>a)|(?<n>b)/', 'b'],
  ['/(?J)(?<n>a)|(?<n>b)/', 'a'],
  ['/(?<w>\w+)(*MARK:m1)(?<d>\d)?/', 'ab'],
  ['/(?<a>é)(?<b>x)?/u', 'zé'],
  ['/(?<a>q)/', 'zz'],
  ['/(?<a>a)(b)?(?<c>c)?(?<d>d)?/', 'ac'],
];
foreach ($cases as [$re, $s]) foreach ([0, PREG_OFFSET_CAPTURE, PREG_UNMATCHED_AS_NULL, PREG_OFFSET_CAPTURE|PREG_UNMATCHED_AS_NULL] as $f) foreach ([0, 1] as $o) {
  $r = preg_match($re, $s, $m, $f, $o);
  echo "$re $f $o: "; var_export($r); echo " "; echo json_encode($m), "\n";
}
"#####),
        r#####"/(?<a>x)(?<b>y)?(z)?/ 0 0: 1 {"0":"x","a":"x","1":"x"}
/(?<a>x)(?<b>y)?(z)?/ 0 1: 0 []
/(?<a>x)(?<b>y)?(z)?/ 256 0: 1 {"0":["x",0],"a":["x",0],"1":["x",0]}
/(?<a>x)(?<b>y)?(z)?/ 256 1: 0 []
/(?<a>x)(?<b>y)?(z)?/ 512 0: 1 {"0":"x","a":"x","1":"x","b":null,"2":null,"3":null}
/(?<a>x)(?<b>y)?(z)?/ 512 1: 0 []
/(?<a>x)(?<b>y)?(z)?/ 768 0: 1 {"0":["x",0],"a":["x",0],"1":["x",0],"b":[null,-1],"2":[null,-1],"3":[null,-1]}
/(?<a>x)(?<b>y)?(z)?/ 768 1: 0 []
/(?<a>x)(?<b>y)?(?<c>z)/ 0 0: 1 {"0":"xz","a":"x","1":"x","b":"","2":"","c":"z","3":"z"}
/(?<a>x)(?<b>y)?(?<c>z)/ 0 1: 0 []
/(?<a>x)(?<b>y)?(?<c>z)/ 256 0: 1 {"0":["xz",0],"a":["x",0],"1":["x",0],"b":["",-1],"2":["",-1],"c":["z",1],"3":["z",1]}
/(?<a>x)(?<b>y)?(?<c>z)/ 256 1: 0 []
/(?<a>x)(?<b>y)?(?<c>z)/ 512 0: 1 {"0":"xz","a":"x","1":"x","b":null,"2":null,"c":"z","3":"z"}
/(?<a>x)(?<b>y)?(?<c>z)/ 512 1: 0 []
/(?<a>x)(?<b>y)?(?<c>z)/ 768 0: 1 {"0":["xz",0],"a":["x",0],"1":["x",0],"b":[null,-1],"2":[null,-1],"c":["z",1],"3":["z",1]}
/(?<a>x)(?<b>y)?(?<c>z)/ 768 1: 0 []
/(?J)(?<n>a)|(?<n>b)/ 0 0: 1 {"0":"b","n":"b","1":"","2":"b"}
/(?J)(?<n>a)|(?<n>b)/ 0 1: 0 []
/(?J)(?<n>a)|(?<n>b)/ 256 0: 1 {"0":["b",0],"n":["b",0],"1":["",-1],"2":["b",0]}
/(?J)(?<n>a)|(?<n>b)/ 256 1: 0 []
/(?J)(?<n>a)|(?<n>b)/ 512 0: 1 {"0":"b","n":"b","1":null,"2":"b"}
/(?J)(?<n>a)|(?<n>b)/ 512 1: 0 []
/(?J)(?<n>a)|(?<n>b)/ 768 0: 1 {"0":["b",0],"n":["b",0],"1":[null,-1],"2":["b",0]}
/(?J)(?<n>a)|(?<n>b)/ 768 1: 0 []
/(?J)(?<n>a)|(?<n>b)/ 0 0: 1 {"0":"a","n":"a","1":"a"}
/(?J)(?<n>a)|(?<n>b)/ 0 1: 0 []
/(?J)(?<n>a)|(?<n>b)/ 256 0: 1 {"0":["a",0],"n":["a",0],"1":["a",0]}
/(?J)(?<n>a)|(?<n>b)/ 256 1: 0 []
/(?J)(?<n>a)|(?<n>b)/ 512 0: 1 {"0":"a","n":"a","1":"a","2":null}
/(?J)(?<n>a)|(?<n>b)/ 512 1: 0 []
/(?J)(?<n>a)|(?<n>b)/ 768 0: 1 {"0":["a",0],"n":["a",0],"1":["a",0],"2":[null,-1]}
/(?J)(?<n>a)|(?<n>b)/ 768 1: 0 []
/(?<w>\w+)(*MARK:m1)(?<d>\d)?/ 0 0: 1 {"0":"ab","w":"ab","1":"ab","MARK":"m1"}
/(?<w>\w+)(*MARK:m1)(?<d>\d)?/ 0 1: 1 {"0":"b","w":"b","1":"b","MARK":"m1"}
/(?<w>\w+)(*MARK:m1)(?<d>\d)?/ 256 0: 1 {"0":["ab",0],"w":["ab",0],"1":["ab",0],"MARK":"m1"}
/(?<w>\w+)(*MARK:m1)(?<d>\d)?/ 256 1: 1 {"0":["b",1],"w":["b",1],"1":["b",1],"MARK":"m1"}
/(?<w>\w+)(*MARK:m1)(?<d>\d)?/ 512 0: 1 {"0":"ab","w":"ab","1":"ab","d":null,"2":null,"MARK":"m1"}
/(?<w>\w+)(*MARK:m1)(?<d>\d)?/ 512 1: 1 {"0":"b","w":"b","1":"b","d":null,"2":null,"MARK":"m1"}
/(?<w>\w+)(*MARK:m1)(?<d>\d)?/ 768 0: 1 {"0":["ab",0],"w":["ab",0],"1":["ab",0],"d":[null,-1],"2":[null,-1],"MARK":"m1"}
/(?<w>\w+)(*MARK:m1)(?<d>\d)?/ 768 1: 1 {"0":["b",1],"w":["b",1],"1":["b",1],"d":[null,-1],"2":[null,-1],"MARK":"m1"}
/(?<a>é)(?<b>x)?/u 0 0: 1 {"0":"\u00e9","a":"\u00e9","1":"\u00e9"}
/(?<a>é)(?<b>x)?/u 0 1: 1 {"0":"\u00e9","a":"\u00e9","1":"\u00e9"}
/(?<a>é)(?<b>x)?/u 256 0: 1 {"0":["\u00e9",1],"a":["\u00e9",1],"1":["\u00e9",1]}
/(?<a>é)(?<b>x)?/u 256 1: 1 {"0":["\u00e9",1],"a":["\u00e9",1],"1":["\u00e9",1]}
/(?<a>é)(?<b>x)?/u 512 0: 1 {"0":"\u00e9","a":"\u00e9","1":"\u00e9","b":null,"2":null}
/(?<a>é)(?<b>x)?/u 512 1: 1 {"0":"\u00e9","a":"\u00e9","1":"\u00e9","b":null,"2":null}
/(?<a>é)(?<b>x)?/u 768 0: 1 {"0":["\u00e9",1],"a":["\u00e9",1],"1":["\u00e9",1],"b":[null,-1],"2":[null,-1]}
/(?<a>é)(?<b>x)?/u 768 1: 1 {"0":["\u00e9",1],"a":["\u00e9",1],"1":["\u00e9",1],"b":[null,-1],"2":[null,-1]}
/(?<a>q)/ 0 0: 0 []
/(?<a>q)/ 0 1: 0 []
/(?<a>q)/ 256 0: 0 []
/(?<a>q)/ 256 1: 0 []
/(?<a>q)/ 512 0: 0 []
/(?<a>q)/ 512 1: 0 []
/(?<a>q)/ 768 0: 0 []
/(?<a>q)/ 768 1: 0 []
/(?<a>a)(b)?(?<c>c)?(?<d>d)?/ 0 0: 1 {"0":"ac","a":"a","1":"a","2":"","c":"c","3":"c"}
/(?<a>a)(b)?(?<c>c)?(?<d>d)?/ 0 1: 0 []
/(?<a>a)(b)?(?<c>c)?(?<d>d)?/ 256 0: 1 {"0":["ac",0],"a":["a",0],"1":["a",0],"2":["",-1],"c":["c",1],"3":["c",1]}
/(?<a>a)(b)?(?<c>c)?(?<d>d)?/ 256 1: 0 []
/(?<a>a)(b)?(?<c>c)?(?<d>d)?/ 512 0: 1 {"0":"ac","a":"a","1":"a","2":null,"c":"c","3":"c","d":null,"4":null}
/(?<a>a)(b)?(?<c>c)?(?<d>d)?/ 512 1: 0 []
/(?<a>a)(b)?(?<c>c)?(?<d>d)?/ 768 0: 1 {"0":["ac",0],"a":["a",0],"1":["a",0],"2":[null,-1],"c":["c",1],"3":["c",1],"d":[null,-1],"4":[null,-1]}
/(?<a>a)(b)?(?<c>c)?(?<d>d)?/ 768 1: 0 []
"#####
    );
}

#[test]
fn concat_of_temporary_strings_matches_php() {
    assert_eq!(
        run(r#####"<?php
function f($x){ return $x; }
$s = str_repeat("ab", 20);
$t = f($s) . "-x";            // tmp shared with $s: must not change $s
echo $s, "\n", $t, "\n";
$u = (str_repeat("q", 30) . "1") . "2" . f("3") . "é";
echo $u, " ", strlen($u), "\n";
$h = ['k'.str_repeat('z',20) => 1]; $k = 'k'.str_repeat('z',20);
$m = ($k . '') ; echo isset($h[$m]) ? "y":"n", "\n";
$a = []; for ($i=0;$i<5;$i++) { $a[] = (str_repeat('w',17) . $i) . '!'; } echo implode(',', $a), "\n";
echo preg_match("//u", str_repeat("é",10) . "\xff") ? "v":"i", preg_match("//u", str_repeat("é",10) . "x") ? "v":"i", "\n";
$x = str_repeat('a', 20); $y = ($x . 'b') . $x; echo $y, "\n";
"#####),
        r#####"abababababababababababababababababababab
abababababababababababababababababababab-x
qqqqqqqqqqqqqqqqqqqqqqqqqqqqqq123é 35
y
wwwwwwwwwwwwwwwww0!,wwwwwwwwwwwwwwwww1!,wwwwwwwwwwwwwwwww2!,wwwwwwwwwwwwwwwww3!,wwwwwwwwwwwwwwwww4!
iv
aaaaaaaaaaaaaaaaaaaabaaaaaaaaaaaaaaaaaaaa
"#####
    );
}

#[test]
fn string_callables_by_many_names_and_spellings_match_php() {
    assert_eq!(
        run(r#####"<?php
for ($i = 0; $i < 90; $i++) eval("function cb_$i(\$x) { return \$x + $i; }");
$t = 0;
for ($r = 0; $r < 3; $r++) for ($i = 0; $i < 90; $i++) { $n = "cb_" . $i; $t += call_user_func($n, 1); }
echo $t, "\n";
function ab($x) { return "ab:$x"; }
$names = ['ab', 'AB', '\ab', 'strlen', 'StrLen', str_repeat('a', 1) . 'b'];
foreach ($names as $n) echo call_user_func($n, 'xyz'), "\n";
$s = implode('', ['str', 'to', 'upper']); $u = 'strtoupper';
echo call_user_func($s, 'a'), call_user_func($u, 'b'), call_user_func(strrev('reppuotrts'), 'c'), "\n";
try { call_user_func('cb_' . 999, 1); } catch (Error $e) { echo get_class($e), ": ", $e->getMessage(), "\n"; }
var_dump(call_user_func_array('max', [3, 9, 2]));
"#####),
        r#####"12285
ab:xyz
ab:xyz
ab:xyz
3
3
ab:xyz
ABC
TypeError: call_user_func(): Argument #1 ($callback) must be a valid callback, function "cb_999" not found or invalid function name
int(9)
"#####
    );
}

#[test]
fn strspn_and_strcspn_by_set_size_match_php() {
    assert_eq!(
        run(r#####"<?php
$subs = ["", "a", "abc<def>", str_repeat("x", 40) . "<y", "<" . str_repeat("q", 30), str_repeat("ab", 20), "\xff\x00\x80z", str_repeat("é", 12) . "!"];
$sets = ["<", "<>", "a", "ab", "\x00", "\xff\x80", "xyz!", "", "é"];
foreach ($subs as $s) foreach ($sets as $c) {
  echo strspn($s, $c), ",", strcspn($s, $c), ",", strcspn($s, $c, 2), ",", strspn($s, $c, -5, 3), ",", strcspn($s, $c, 1, 20), " ";
  $p = strpbrk($s, $c === "" ? "z" : $c); echo $p === false ? "false" : bin2hex($p), "\n";
}
"#####),
        r#####"0,0,0,0,0 false
0,0,0,0,0 false
0,0,0,0,0 false
0,0,0,0,0 false
0,0,0,0,0 false
0,0,0,0,0 false
0,0,0,0,0 false
0,0,0,0,0 false
0,0,0,0,0 false
0,1,0,0,0 false
0,1,0,0,0 false
1,0,0,1,0 61
1,0,0,1,0 61
0,1,0,0,0 false
0,1,0,0,0 false
0,1,0,0,0 false
0,1,0,0,0 false
0,1,0,0,0 false
0,3,1,1,2 3c6465663e
0,3,1,1,2 3c6465663e
1,0,6,0,7 6162633c6465663e
2,0,6,0,0 6162633c6465663e
0,8,6,0,7 false
0,8,6,0,7 false
0,8,6,0,7 false
0,8,6,0,7 false
0,8,6,0,7 false
0,40,38,0,20 3c79
0,40,38,0,20 3c79
0,42,40,0,20 false
0,42,40,0,20 false
0,42,40,0,20 false
0,42,40,0,20 false
40,0,0,3,0 787878787878787878787878787878787878787878787878787878787878787878787878787878783c79
0,42,40,0,20 false
0,42,40,0,20 false
1,0,29,0,20 3c717171717171717171717171717171717171717171717171717171717171
1,0,29,0,20 3c717171717171717171717171717171717171717171717171717171717171
0,31,29,0,20 false
0,31,29,0,20 false
0,31,29,0,20 false
0,31,29,0,20 false
0,31,29,0,20 false
0,31,29,0,20 false
0,31,29,0,20 false
0,40,38,0,20 false
0,40,38,0,20 false
1,0,0,0,1 61626162616261626162616261626162616261626162616261626162616261626162616261626162
40,0,0,3,0 61626162616261626162616261626162616261626162616261626162616261626162616261626162
0,40,38,0,20 false
0,40,38,0,20 false
0,40,38,0,20 false
0,40,38,0,20 false
0,40,38,0,20 false
0,4,2,0,3 false
0,4,2,0,3 false
0,4,2,0,3 false
0,4,2,0,3 false
0,1,2,0,0 00807a
1,0,0,1,1 ff00807a
0,3,1,0,2 7a
0,4,2,0,3 7a
0,4,2,0,3 false
0,25,23,0,20 false
0,25,23,0,20 false
0,25,23,0,20 false
0,25,23,0,20 false
0,25,23,0,20 false
0,25,23,0,20 false
0,24,22,0,20 21
0,25,23,0,20 false
24,0,0,3,0 c3a9c3a9c3a9c3a9c3a9c3a9c3a9c3a9c3a9c3a9c3a9c3a921
"#####
    );
}

#[test]
fn typed_parameters_with_defaults_match_php() {
    assert_eq!(
        run(r#####"<?php
class A {} class B extends A {}
function f(int $a = 1, float $b = 2, ?string $c = null, bool $d = false, A $e = null, iterable $g = [], int|string $h = 5, true $t = true, object $o = new B) {
    var_dump($a, $b, $c, $d, $e, $g, $h, $t, get_class($o));
}
f(); f("7", 3, 4, 1, new B, [1], "x", true, new A);
f(2.0, "1e1", 5.5);
function g(float $x = 1, string ...$rest) { var_dump($x, $rest); }
g(); g(1, 2, 3.5, "z");
class C { function m(self $s = null, int $n = PHP_INT_SIZE) { var_dump($s === null, $n); } }
(new C)->m(); (new C)->m(new C, "12");
foreach ([fn() => f("abc"), fn() => f(1, []), fn() => g(1, []), fn() => (new C)->m(new A), fn() => f(1, 2, 3, 4, new stdClass)] as $k => $fn) {
    try { $fn(); } catch (TypeError $e) { echo $k, ": ", $e->getMessage(), "\n"; }
}
function h(int &$r = 3) { var_dump($r); $r = "9"; }
h(); $v = "4"; h($v); var_dump($v);
"#####),
        r#####"
Deprecated: f(): Implicitly marking parameter $e as nullable is deprecated, the explicit nullable type must be used instead in Standard input code on line 3

Deprecated: C::m(): Implicitly marking parameter $s as nullable is deprecated, the explicit nullable type must be used instead in Standard input code on line 10
int(1)
float(2)
NULL
bool(false)
NULL
array(0) {
}
int(5)
bool(true)
string(1) "B"
int(7)
float(3)
string(1) "4"
bool(true)
object(B)#1 (0) {
}
array(1) {
  [0]=>
  int(1)
}
string(1) "x"
bool(true)
string(1) "A"
int(2)
float(10)
string(3) "5.5"
bool(false)
NULL
array(0) {
}
int(5)
bool(true)
string(1) "B"
float(1)
array(0) {
}
float(1)
array(3) {
  [0]=>
  string(1) "2"
  [1]=>
  string(3) "3.5"
  [2]=>
  string(1) "z"
}
bool(true)
int(8)
bool(false)
int(12)
0: f(): Argument #1 ($a) must be of type int, string given, called in Standard input code on line 12
1: f(): Argument #2 ($b) must be of type float, array given, called in Standard input code on line 12
2: g(): Argument #2 must be of type string, array given, called in Standard input code on line 12
3: C::m(): Argument #1 ($s) must be of type ?C, A given, called in Standard input code on line 12
4: f(): Argument #5 ($e) must be of type ?A, stdClass given, called in Standard input code on line 12
int(3)
int(4)
string(1) "9"
"#####
    );
}

#[test]
fn typed_parameters_in_strict_mode_match_php() {
    assert_eq!(
        run(r#####"<?php declare(strict_types=1);
function f(int $a = 1, float $b = 2, ?string $c = null) { var_dump($a, $b, $c); }
f(); f(3, 4); f(3, 4.5, "s");
try { f("3"); } catch (TypeError $e) { echo $e->getMessage(), "\n"; }
try { f(1, "4"); } catch (TypeError $e) { echo $e->getMessage(), "\n"; }
function v(int ...$x) { var_dump($x); }
v(1, 2); try { v(1, 2.5); } catch (TypeError $e) { echo $e->getMessage(), "\n"; }
"#####),
        r#####"int(1)
float(2)
NULL
int(3)
float(4)
NULL
int(3)
float(4.5)
string(1) "s"
f(): Argument #1 ($a) must be of type int, string given, called in Standard input code on line 4
f(): Argument #2 ($b) must be of type float, string given, called in Standard input code on line 5
array(2) {
  [0]=>
  int(1)
  [1]=>
  int(2)
}
v(): Argument #2 must be of type int, float given, called in Standard input code on line 7
"#####
    );
}

#[test]
fn nested_dim_assign_of_reference_values_matches_php() {
    assert_eq!(
        run(r#####"<?php
class D { function __destruct() { echo "D gone\n"; } }
function t() {
    $a = ['g' => [1, 2]]; $x = 'g';
    foreach ([5, "s", 1.5, true, new stdClass] as $val) { $v = $val; $r = &$v; $a[$x][] = $v; $a[$x]['k'] = $v; $a[$x][0] = $v; unset($r); }
    var_dump($a);
    $n = null; $rn = &$n; $b = []; $b[$x]['k'] = $n; var_dump($b);
    $c = ['g' => []]; $rc = &$c; $c[$x]['self'] = $rc; var_dump($c);
    $e = ['g' => ['k' => 1]]; $re = &$e['g']['k']; $v = 7; $rv = &$v; $e[$x]['k'] = $v; var_dump($e, $re);
    $o = ['g' => ['k' => new D]]; $s = "str"; $rs = &$s; $o[$x]['k'] = $s; echo "after\n"; var_dump($o);
    $p = [[0, 0]]; $i = 0; $j = 1; $q = 3; $rq = &$q; $p[$i][$j] = $q; $q = 4; var_dump($p);
    $f = false; $rf = &$f; $h = ['g' => []]; $h[$x][1] = $f; var_dump($h);
}
t();
class P { public $d = ['g' => []]; function s($g, $k, &$v) { $this->d[$g][$k] = $v; } }
$pp = new P; $z = 9; $pp->s('g', 'a', $z); $z = 10; var_dump($pp->d);
"#####),
        r#####"array(1) {
  ["g"]=>
  array(8) {
    [0]=>
    object(stdClass)#1 (0) {
    }
    [1]=>
    int(2)
    [2]=>
    int(5)
    ["k"]=>
    object(stdClass)#1 (0) {
    }
    [3]=>
    string(1) "s"
    [4]=>
    float(1.5)
    [5]=>
    bool(true)
    [6]=>
    object(stdClass)#1 (0) {
    }
  }
}
array(1) {
  ["g"]=>
  array(1) {
    ["k"]=>
    NULL
  }
}
array(1) {
  ["g"]=>
  array(1) {
    ["self"]=>
    *RECURSION*
  }
}
array(1) {
  ["g"]=>
  array(1) {
    ["k"]=>
    &int(7)
  }
}
int(7)
D gone
after
array(1) {
  ["g"]=>
  array(1) {
    ["k"]=>
    string(3) "str"
  }
}
array(1) {
  [0]=>
  array(2) {
    [0]=>
    int(0)
    [1]=>
    int(3)
  }
}
array(1) {
  ["g"]=>
  array(1) {
    [1]=>
    bool(false)
  }
}
array(1) {
  ["g"]=>
  array(1) {
    ["a"]=>
    int(9)
  }
}
"#####
    );
}

#[test]
fn file_get_contents_and_stream_get_contents_by_size_match_php() {
    assert_eq!(
        run(r#####"<?php
$d = sys_get_temp_dir() . "/fgtest_" . getmypid(); @mkdir($d);
foreach ([0, 1, 2047, 2048, 6143, 6144, 8191, 8192, 8193, 30000, 70001] as $n) {
  $f = "$d/f$n"; file_put_contents($f, str_repeat("abcdefghij", intdiv($n, 10)) . substr("0123456789", 0, $n % 10));
  $all = file_get_contents($f);
  echo $n, " ", strlen($all), " ", md5($all) === md5_file($f) ? "ok" : "BAD", " ";
  foreach ([[0, null], [5, null], [0, 100], [3, 9000], [0, 40000], [$n, null], [$n + 5, null]] as [$off, $len]) {
    $r = $len === null ? file_get_contents($f, false, null, $off) : file_get_contents($f, false, null, $off, $len);
    echo var_export($r === false ? false : strlen($r), true), ",";
  }
  $h = fopen($f, "r"); fread($h, 7); $rest = stream_get_contents($h); echo " sgc=", strlen($rest), " ", strlen(stream_get_contents($h, 10, 2)), "\n"; fclose($h);
  unlink($f);
}
rmdir($d);
$m = fopen("php://memory", "w+"); fwrite($m, str_repeat("x", 9000)); rewind($m); fread($m, 100); echo strlen(stream_get_contents($m)), "\n";
echo strlen(file_get_contents("data://text/plain;base64," . base64_encode(str_repeat("q", 12345)))), "\n";
class W {
    public $context; static $data = ""; static $size = 0; static $nostat = false; private $pos = 0;
    function stream_open($p, $m, $o, &$op) { $this->pos = 0; return true; }
    function stream_read($n) { $r = substr(self::$data, $this->pos, $n); $this->pos += strlen($r); echo "[read $n]"; return $r; }
    function stream_eof() { return $this->pos >= strlen(self::$data); }
    function stream_stat() { return self::$nostat ? false : ['size' => self::$size]; }
}
stream_wrapper_register("wrapt", "W");
foreach ([[100, 10], [100, 100], [100, 5000], [20000, 30], [9000, 0], [70, -1]] as [$len, $sz]) {
    W::$data = str_repeat("z", $len); W::$size = $sz; W::$nostat = $sz < 0;
    $r = file_get_contents("wrapt://x"); echo " $len/$sz: ", strlen($r), "\n";
    $r = file_get_contents("wrapt://x", false, null, 0, 50); echo " max50: ", strlen($r), "\n";
}
"#####),
        r#####"0 0 ok 0,0,0,0,0,0,0, sgc=0 0
1 1 ok 1,0,1,0,1,0,0, sgc=0 0
2047 2047 ok 2047,2042,100,2044,2047,0,0, sgc=2040 10
2048 2048 ok 2048,2043,100,2045,2048,0,0, sgc=2041 10
6143 6143 ok 6143,6138,100,6140,6143,0,0, sgc=6136 10
6144 6144 ok 6144,6139,100,6141,6144,0,0, sgc=6137 10
8191 8191 ok 8191,8186,100,8188,8191,0,0, sgc=8184 10
8192 8192 ok 8192,8187,100,8189,8192,0,0, sgc=8185 10
8193 8193 ok 8193,8188,100,8190,8193,0,0, sgc=8186 10
30000 30000 ok 30000,29995,100,9000,30000,0,0, sgc=29993 10
70001 70001 ok 70001,69996,100,9000,40000,0,0, sgc=69994 10
8900
12345
[read 8192][read 8192] 100/10: 100
[read 8192] max50: 50
[read 8192][read 8192] 100/100: 100
[read 8192] max50: 50
[read 8192][read 8192] 100/5000: 100
[read 8192] max50: 50
[read 8192][read 8192][read 8192][read 8192] 20000/30: 20000
[read 8192] max50: 50
[read 8192][read 8192][read 8192] 9000/0: 9000
[read 8192] max50: 50
[read 8192][read 8192] 70/-1: 70
[read 8192] max50: 50
"#####
    );
}

#[test]
fn directory_walks_through_spl_iterators_match_php() {
    assert_eq!(
        run(r#####"<?php
$d = sys_get_temp_dir() . '/spl_walk_' . getmypid();
@mkdir("$d/a/b", 0777, true);
foreach (['a/x.json' => '{"a":1}', 'a/b/y.json' => str_repeat('ab', 40), 'a/b/z.txt' => "l1\nl2\nl3\n", 'w.JSON' => '[]'] as $f => $c) {
    file_put_contents("$d/$f", $c);
}
function walk($d) {
    $it = new RecursiveIteratorIterator(new RecursiveDirectoryIterator($d, FilesystemIterator::SKIP_DOTS));
    $r = iterator_to_array(new RegexIterator($it, '/^.+\.json$/i', RecursiveRegexIterator::GET_MATCH));
    $out = [];
    foreach ($r as $k => $v) { $out[substr($k, strlen($d))] = substr($v[0], strlen($d)); }
    ksort($out);
    return $out;
}
var_dump(walk($d));
class MyDir extends RecursiveDirectoryIterator {
    public static $seen = [];
    public function hasChildren(bool $allowLinks = false): bool { self::$seen[] = 'has ' . $this->getFilename(); return parent::hasChildren($allowLinks); }
    public function __toString(): string { return 'MY:' . $this->getFilename(); }
}
$it = new RecursiveIteratorIterator(new MyDir($d, FilesystemIterator::SKIP_DOTS));
$names = [];
foreach ($it as $f) { $names[] = substr((string)$f, strlen($d)) . '|' . $f->getFilename(); }
sort($names);
sort(MyDir::$seen);
var_dump($names, MyDir::$seen);
// The regex's backtrack limit is read again after ini_set().
$re = new RegexIterator(new ArrayIterator(['foobar foobar foobar', 'foo foo bar!']), '/(?:\D+|<\d+>)*[!?]/');
var_dump(iterator_count($re), preg_last_error_msg());
ini_set('pcre.backtrack_limit', '1'); ini_set('pcre.jit', '0');
var_dump(iterator_count($re), preg_last_error_msg());
ini_restore('pcre.backtrack_limit');
var_dump(iterator_count($re), preg_last_error_msg());
// File objects keep their streams across calls in between.
$fo = new SplFileObject("$d/a/b/z.txt");
$it = new RecursiveIteratorIterator(new RecursiveDirectoryIterator($d, FilesystemIterator::SKIP_DOTS));
$lines = [];
foreach ($it as $p => $f) { if (!$fo->eof()) { $lines[] = trim($fo->fgets()); } }
var_dump($lines, $fo->ftell());
$fo = null;
foreach (new RecursiveIteratorIterator(new RecursiveDirectoryIterator($d, FilesystemIterator::SKIP_DOTS), RecursiveIteratorIterator::CHILD_FIRST) as $p => $f) {
    $f->isDir() ? rmdir($p) : unlink($p);
}
rmdir($d);
var_dump(is_dir($d));
"#####),
        r#####"array(3) {
  ["/a/b/y.json"]=>
  string(11) "/a/b/y.json"
  ["/a/x.json"]=>
  string(9) "/a/x.json"
  ["/w.JSON"]=>
  string(7) "/w.JSON"
}
array(4) {
  [0]=>
  string(18) "/a/b/y.json|y.json"
  [1]=>
  string(16) "/a/b/z.txt|z.txt"
  [2]=>
  string(16) "/a/x.json|x.json"
  [3]=>
  string(14) "/w.JSON|w.JSON"
}
array(6) {
  [0]=>
  string(5) "has a"
  [1]=>
  string(5) "has b"
  [2]=>
  string(10) "has w.JSON"
  [3]=>
  string(10) "has x.json"
  [4]=>
  string(10) "has y.json"
  [5]=>
  string(9) "has z.txt"
}
int(1)
string(8) "No error"
int(0)
string(8) "No error"
int(1)
string(8) "No error"
array(4) {
  [0]=>
  string(2) "l1"
  [1]=>
  string(2) "l2"
  [2]=>
  string(2) "l3"
  [3]=>
  string(0) ""
}
int(9)
bool(false)
"#####
    );
}

#[test]
fn compact_reads_the_live_variables_like_php() {
    assert_eq!(
        run(r#####"<?php
function f($a, $b = null) {
    $c = [1, 2]; $d = 'x'; $u = null; $r = &$c;
    var_dump(compact('a', 'b', ['c', ['d', 'u']], 'r', 'missing', 'a'));
    set_error_handler(function ($no, $msg) use (&$d) { echo "handler: $msg\n"; $d = 'changed'; return true; });
    var_dump(compact('nope', 'd', 7));
    restore_error_handler();
}
f(1);
class K { public $p = 5; function m() { $x = 3; return compact('this', 'x', 'p'); } }
var_dump((new K)->m());
$g1 = 'glob'; $arr = ['g1', 'arr'];
var_dump(count(compact($arr)), compact('g1'));
"#####),
        r#####"
Warning: compact(): Undefined variable $missing in Standard input code on line 4
array(6) {
  ["a"]=>
  int(1)
  ["b"]=>
  NULL
  ["c"]=>
  array(2) {
    [0]=>
    int(1)
    [1]=>
    int(2)
  }
  ["d"]=>
  string(1) "x"
  ["u"]=>
  NULL
  ["r"]=>
  array(2) {
    [0]=>
    int(1)
    [1]=>
    int(2)
  }
}
handler: compact(): Undefined variable $nope
handler: compact(): Argument #3 must be string or array of strings, int given
array(1) {
  ["d"]=>
  string(7) "changed"
}

Warning: compact(): Undefined variable $p in Standard input code on line 10
array(2) {
  ["this"]=>
  object(K)#1 (1) {
    ["p"]=>
    int(5)
  }
  ["x"]=>
  int(3)
}
int(2)
array(1) {
  ["g1"]=>
  string(4) "glob"
}
"#####
    );
}

#[test]
fn compact_of_nested_name_arrays_matches_php() {
    assert_eq!(
        run(r#####"<?php
function f() {
    $a = 1; $b = [2]; $c = 'c'; $names = ['a', ['b', ['c']]];
    var_dump(compact($names), compact('a', ['b'], 'a'));
    $deep = ['a']; for ($i = 0; $i < 12; $i++) { $deep = [$deep]; }
    var_dump(compact($deep));
    $r = ['a']; $r[] = &$r;
    try { var_dump(compact($r)); } catch (Error $e) { echo get_class($e), ': ', $e->getMessage(), "\n"; }
    var_dump(compact(['a', 5, 'b']));
}
f();
$g = 'G'; $h = ['g'];
var_dump(compact($h, 'h'));
"#####),
        r#####"array(3) {
  ["a"]=>
  int(1)
  ["b"]=>
  array(1) {
    [0]=>
    int(2)
  }
  ["c"]=>
  string(1) "c"
}
array(2) {
  ["a"]=>
  int(1)
  ["b"]=>
  array(1) {
    [0]=>
    int(2)
  }
}
array(1) {
  ["a"]=>
  int(1)
}
Error: Recursion detected

Warning: compact(): Argument #1 must be string or array of strings, int given in Standard input code on line 9
array(2) {
  ["a"]=>
  int(1)
  ["b"]=>
  array(1) {
    [0]=>
    int(2)
  }
}
array(2) {
  ["g"]=>
  string(1) "G"
  ["h"]=>
  array(1) {
    [0]=>
    string(1) "g"
  }
}
"#####
    );
}

/// PHP 8.5 returns `false` for a path with a NUL byte; php-src master
/// (`Z_PARAM_PATH_STR` in `FileFunction`) throws, as we do.
#[test]
fn stat_family_on_paths_matches_php() {
    assert_eq!(
        run(r#####"<?php
$d = sys_get_temp_dir() . '/stat_' . getmypid();
@mkdir($d);
file_put_contents("$d/f.txt", "abc");
var_dump(file_exists("$d/f.txt"), is_dir($d), is_file("$d/f.txt"), is_readable("$d/f.txt"), filesize("$d/f.txt"), file_exists("$d/none"));
try { file_exists("a\0b"); } catch (ValueError $e) { echo $e->getMessage(), "\n"; }
try { is_dir("a\0b"); } catch (ValueError $e) { echo $e->getMessage(), "\n"; }
file_put_contents("$d/f.txt", "abcdef");
var_dump(filesize("$d/f.txt"));
clearstatcache();
var_dump(filesize("$d/f.txt"));
var_dump(file_exists(1), is_dir(''), is_file(new class { function __toString() { return '/'; } }));
ini_set('open_basedir', $d);
var_dump(file_exists("$d/f.txt"));
var_dump(@file_exists('/etc/passwd'));
echo str_replace($d, 'D', error_get_last()['message']), "\n";
unlink("$d/f.txt");
var_dump(file_exists("$d/f.txt"));
rmdir($d);
"#####),
        r#####"bool(true)
bool(true)
bool(true)
bool(true)
int(3)
bool(false)
file_exists(): Argument #1 ($filename) must not contain any null bytes
is_dir(): Argument #1 ($filename) must not contain any null bytes
int(6)
int(6)
bool(false)
bool(false)
bool(false)
bool(true)
bool(false)
file_exists(): open_basedir restriction in effect. File(/etc/passwd) is not within the allowed path(s): (D)
bool(false)
"#####
    );
}

#[test]
fn array_diff_of_strings_matches_php() {
    assert_eq!(
        run(r#####"<?php
$a = ['post', 'page', 'x' => 'attachment', 'revision', 7 => 'nav_menu_item', 'page'];
var_dump(array_diff($a, ['page', 'revision']), array_diff($a, ['page'], [], ['nav_menu_item']));
$ex = []; for ($i = 0; $i < 16; $i++) $ex[] = "s$i";
var_dump(array_diff(['s3', 's15', 's16', 'q'], $ex));
$ex[] = 's16';
var_dump(array_diff(['s3', 's15', 's16', 'q'], $ex));
$s = 'page'; $r = ['page', &$s];
var_dump(array_diff(['page', 'other'], $r), array_diff(['1', '01', 'a'], ['1.0', 1]), array_diff([1, 2, '2'], ['2']));
"#####),
        r#####"array(3) {
  [0]=>
  string(4) "post"
  ["x"]=>
  string(10) "attachment"
  [7]=>
  string(13) "nav_menu_item"
}
array(3) {
  [0]=>
  string(4) "post"
  ["x"]=>
  string(10) "attachment"
  [2]=>
  string(8) "revision"
}
array(2) {
  [2]=>
  string(3) "s16"
  [3]=>
  string(1) "q"
}
array(1) {
  [3]=>
  string(1) "q"
}
array(1) {
  [1]=>
  string(5) "other"
}
array(2) {
  [1]=>
  string(2) "01"
  [2]=>
  string(1) "a"
}
array(1) {
  [0]=>
  int(1)
}
"#####
    );
}

/// Warnings without the arguments: php-src master (`error_include_args`).
#[test]
fn file_paths_resolve_through_the_realpath_cache_like_php() {
    assert_eq!(
        run(r#####"<?php
$d = sys_get_temp_dir() . '/paths_' . getmypid();
@mkdir("$d/a/b", 0777, true);
file_put_contents("$d/a/b/f.txt", "F");
@symlink("$d/a/b", "$d/lnk");
@symlink("$d/a/b/f.txt", "$d/flink");
chdir("$d/a");
$cases = ["b/f.txt", "./b/f.txt", "b//f.txt", "../a/b/f.txt", "$d/lnk/f.txt", "$d/lnk/../b/f.txt", "$d/flink",
          "$d/a/./b/../b/f.txt", "nope/../b/f.txt", "b/f.txt/", "$d/missing/x", "b/../../a/b/f.txt"];
foreach ($cases as $c) {
    $r = @file_get_contents($c);
    $e = error_get_last();
    echo str_replace($d, 'D', $c), ' => ', var_export($r, true), $r === false && $e ? ' (' . str_replace($d, 'D', $e['message']) . ')' : '', "\n";
    error_clear_last();
}
$keys = array_map(fn($k) => str_replace($d, 'D', $k), array_keys(realpath_cache_get()));
$keys = array_values(array_filter($keys, fn($k) => str_starts_with($k, 'D')));
sort($keys);
var_dump($keys);
$fp = fopen('b/f.txt', 'r'); var_dump(str_replace($d, 'D', stream_get_meta_data($fp)['uri'])); fclose($fp);
chdir('/');
unlink("$d/flink"); unlink("$d/lnk"); unlink("$d/a/b/f.txt"); rmdir("$d/a/b"); rmdir("$d/a"); rmdir($d);
"#####),
        r#####"b/f.txt => 'F'
./b/f.txt => 'F'
b//f.txt => 'F'
../a/b/f.txt => 'F'
D/lnk/f.txt => 'F'
D/lnk/../b/f.txt => 'F'
D/flink => 'F'
D/a/./b/../b/f.txt => 'F'
nope/../b/f.txt => 'F'
b/f.txt/ => false (file_get_contents(): Failed to open stream: No such file or directory)
D/missing/x => false (file_get_contents(): Failed to open stream: No such file or directory)
b/../../a/b/f.txt => 'F'
array(20) {
  [0]=>
  string(1) "D"
  [1]=>
  string(3) "D/a"
  [2]=>
  string(8) "D/a/../a"
  [3]=>
  string(10) "D/a/../a/b"
  [4]=>
  string(16) "D/a/../a/b/f.txt"
  [5]=>
  string(7) "D/a/./b"
  [6]=>
  string(12) "D/a/./b/../b"
  [7]=>
  string(18) "D/a/./b/../b/f.txt"
  [8]=>
  string(13) "D/a/./b/f.txt"
  [9]=>
  string(5) "D/a/b"
  [10]=>
  string(13) "D/a/b/../../a"
  [11]=>
  string(15) "D/a/b/../../a/b"
  [12]=>
  string(21) "D/a/b/../../a/b/f.txt"
  [13]=>
  string(12) "D/a/b//f.txt"
  [14]=>
  string(11) "D/a/b/f.txt"
  [15]=>
  string(7) "D/flink"
  [16]=>
  string(5) "D/lnk"
  [17]=>
  string(10) "D/lnk/../b"
  [18]=>
  string(16) "D/lnk/../b/f.txt"
  [19]=>
  string(11) "D/lnk/f.txt"
}
string(7) "b/f.txt"
"#####
    );
}

#[test]
fn file_get_contents_with_a_length_matches_php() {
    assert_eq!(
        run(r#####"<?php
$f = tempnam(sys_get_temp_dir(), 'fgc');
file_put_contents($f, str_repeat("0123456789", 3000));
class W {
    public $context; static $f; private $done = 0;
    function stream_open($p, $m, $o, &$op) { return true; }
    function stream_read($n) {
        if ($this->done++ > 2) return '';
        return '[' . file_get_contents(self::$f, false, null, $this->done * 7, 12) . ']';
    }
    function stream_eof() { return $this->done > 3; }
    function stream_stat() { return []; }
}
W::$f = $f;
stream_wrapper_register('nest', 'W');
var_dump(file_get_contents('nest://x', false, null, 0, 100));
var_dump(file_get_contents('nest://x', false, null, 0, 5));
foreach ([1, 10, 8191, 8192, 8193, 30000, 32767, 40000] as $max) {
    $s = file_get_contents($f, false, null, 0, $max);
    echo $max, ' ', strlen($s), ' ', md5($s), "\n";
}
var_dump(file_get_contents($f, false, null, 29995, 100), file_get_contents($f, false, null, 30000, 10));
unlink($f);
"#####),
        r#####"string(42) "[789012345678][456789012345][123456789012]"
string(5) "[7890"
1 1 cfcd208495d565ef66e7dff9f98764da
10 10 781e5e245d69b566979b86e28d23f2c7
8191 8191 86508b737966b08ebe89d9dd1b25415c
8192 8192 bb36a7562217666b6eee3bc4b943f55c
8193 8193 aa94ada84ad42e8ed8d0c232dad8c035
30000 30000 9791c9785639e56c1054a266aefa5c2f
32767 30000 9791c9785639e56c1054a266aefa5c2f
40000 30000 9791c9785639e56c1054a266aefa5c2f
string(5) "56789"
string(0) ""
"#####
    );
}

/// php-src master: `builtin_default_value`, and the module found in any
/// case (`zend_hash_find_ptr_lc`); PHP 8.5 has neither.
#[test]
fn ini_get_all_matches_php() {
    assert_eq!(
        run(r#####"<?php
ini_set('precision', '10'); ini_set('date.timezone', 'Europe/Zurich');
$all = ini_get_all();
var_dump($all['precision'], $all['date.timezone']['local_value'], isset($all['pcre.jit']), count($all) > 100);
var_dump(ini_get_all('pcre'), ini_get_all('pcre', false));
var_dump(array_keys(ini_get_all('date', false)) === array_keys(ini_get_all('DATE', false)));
var_dump(count(ini_get_all('core')) === count($all), ini_get_all('nosuchext'));
$k = array_keys(ini_get_all(null, false)); $s = $k; usort($s, 'strcasecmp'); var_dump($k === $s);
"#####),
        r#####"array(4) {
  ["global_value"]=>
  string(2) "14"
  ["local_value"]=>
  string(2) "10"
  ["builtin_default_value"]=>
  string(2) "14"
  ["access"]=>
  int(7)
}
string(13) "Europe/Zurich"
bool(true)
bool(true)
array(3) {
  ["pcre.backtrack_limit"]=>
  array(4) {
    ["global_value"]=>
    string(7) "1000000"
    ["local_value"]=>
    string(7) "1000000"
    ["builtin_default_value"]=>
    string(7) "1000000"
    ["access"]=>
    int(7)
  }
  ["pcre.jit"]=>
  array(4) {
    ["global_value"]=>
    string(1) "1"
    ["local_value"]=>
    string(1) "1"
    ["builtin_default_value"]=>
    string(1) "1"
    ["access"]=>
    int(7)
  }
  ["pcre.recursion_limit"]=>
  array(4) {
    ["global_value"]=>
    string(6) "100000"
    ["local_value"]=>
    string(6) "100000"
    ["builtin_default_value"]=>
    string(6) "100000"
    ["access"]=>
    int(7)
  }
}
array(3) {
  ["pcre.backtrack_limit"]=>
  string(7) "1000000"
  ["pcre.jit"]=>
  string(1) "1"
  ["pcre.recursion_limit"]=>
  string(6) "100000"
}
bool(true)

Warning: ini_get_all(): Extension "nosuchext" cannot be found in Standard input code on line 7
bool(true)
bool(false)
bool(true)
"#####
    );
}

#[test]
fn is_callable_of_static_method_names_matches_php() {
    assert_eq!(
        run(r#####"<?php
namespace NS { class K { public static function s() {} function i() {} protected static function p() {} private static function q() {} } }
namespace {
abstract class A { abstract static function ab(); static function ok() {} public static function __callStatic($n, $a) {} }
interface I { static function im(); }
trait T { static function ts() {} }
class B extends A { static function ab() {} function inst() { return [is_callable(['A', 'inst']), is_callable('B::inst'), is_callable(['self', 'ok']), is_callable('parent::ok')]; } }
enum E { case X; static function es() {} }
spl_autoload_register(function ($c) { echo "autoload $c\n"; });
$cases = [['NS\K', 's'], ['ns\k', 'S'], ['\NS\K', 's'], ['NS\K', 'i'], ['NS\K', 'p'], ['NS\K', 'q'], ['NS\K', 'nope'],
  ['A', 'ab'], ['A', 'ok'], ['A', 'whatever'], ['B', 'ab'], ['I', 'im'], ['T', 'ts'], ['E', 'es'], ['Missing', 'x'], ['A', ''], ['A', 'a::b']];
foreach ($cases as [$c, $m]) {
    echo "$c $m: ", var_export(is_callable([$c, $m]), true), ' ', var_export(is_callable("$c::$m"), true), "\n";
}
var_dump((new B)->inst(), is_callable('A::'), is_callable('::ok'), is_callable('A::ok::x'), is_callable('A:ok'));
}
"#####),
        r#####"NS\K s: true true
ns\k S: true true
\NS\K s: true true
NS\K i: false false
NS\K p: false false
NS\K q: false false
NS\K nope: false false
A ab: false false
A ok: true true
A whatever: true true
B ab: true true
I im: false false
T ts: true true
E es: true true
Missing x: autoload Missing
false autoload Missing
false
A : true true
A a::b: 
Deprecated: Callables of the form ["A", "a::b"] are deprecated in Standard input code on line 13
true false

Deprecated: Use of "self" in callables is deprecated in Standard input code on line 7

Deprecated: Use of "parent" in callables is deprecated in Standard input code on line 7
array(4) {
  [0]=>
  bool(false)
  [1]=>
  bool(true)
  [2]=>
  bool(true)
  [3]=>
  bool(true)
}
bool(true)
bool(false)
bool(false)
bool(false)
"#####
    );
}

#[test]
fn stripos_in_long_strings_matches_php() {
    assert_eq!(
        run(r#####"<?php
$h = str_repeat('Lorem ipsum dolor SIT amet, ', 20) . '<!--More--> tail ÄÖ <a HREF="x">';
foreach (['<!--more', 'sit', 'SIT AMET', 'href', 'TAIL', 'ä', 'zzz', 'L', '-', ' ', 'amet, lorem'] as $n) {
    echo $n, ': ', var_export(stripos($h, $n), true), ' ', var_export(stripos($h, $n, 100), true), ' ', var_export(stripos($h, $n, -40), true), "\n";
}
var_dump(stripos(str_repeat('a', 100) . 'B', 'AB'), stripos(str_repeat('ab', 50), 'BA', 99), stripos(str_repeat('x', 64), 'X', 63));
"#####),
        r#####"<!--more: 560 560 560
sit: 18 102 false
SIT AMET: 18 102 false
href: 585 585 585
TAIL: 572 572 572
ä: false false false
zzz: false false false
L: 0 112 575
-: 562 562 562
 : 5 101 559
amet, lorem: 22 106 false
int(99)
bool(false)
int(63)
"#####
    );
}

#[test]
fn array_diff_of_a_short_array_against_long_ones_matches_php() {
    assert_eq!(
        run(r#####"<?php
$big = []; for ($i = 0; $i < 300; $i++) $big[] = $i % 3 ? "s$i" : $i;
var_dump(array_diff(['s1', 'x', 'k' => 3, 4, '6', 's1', 'x', 1.5 => 's298'], $big));
var_dump(array_diff([1, '01', 'a', 2], $big, ['a']), array_diff(['s1'], $big), array_diff(['z', 'y'], $big, [true]));
var_dump(array_diff(['a', 'b'], array_fill(0, 40, 'a')), array_diff(['a', [1]], $big));
var_dump(array_diff([5 => 'q', 'r'], [1, 2, 3, 'r', 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31, 32, 33]));
var_dump(array_diff(['s3', 's4'], array_merge($big, [new class { function __toString() { echo "toString\n"; return 's4'; } }])));
"#####),
        r#####"
Deprecated: Implicit conversion from float 1.5 to int loses precision in Standard input code on line 3
array(2) {
  [2]=>
  int(4)
  [5]=>
  string(1) "x"
}
array(3) {
  [0]=>
  int(1)
  [1]=>
  string(2) "01"
  [3]=>
  int(2)
}
array(0) {
}
array(2) {
  [0]=>
  string(1) "z"
  [1]=>
  string(1) "y"
}

Warning: Array to string conversion in Standard input code on line 5
array(1) {
  [1]=>
  string(1) "b"
}
array(2) {
  [0]=>
  string(1) "a"
  [1]=>
  array(1) {
    [0]=>
    int(1)
  }
}
array(1) {
  [5]=>
  string(1) "q"
}
toString
array(1) {
  [0]=>
  string(2) "s3"
}
"#####
    );
}

#[test]
fn spl_iterators_stepped_through_their_own_handlers_match_php() {
    // ArrayIterator, the directory iterators, RecursiveIteratorIterator, the
    // lists and heaps are stepped without a frame (no trace line names them),
    // the others call their methods.
    assert_eq!(
        run(r#####"<?php
function t($f) { try { var_dump($f()); } catch (Exception $e) { echo $e->getMessage(), "\n", $e->getTraceAsString(), "\n"; } }
class RU implements RecursiveIterator {
    private $i = 0;
    function rewind(): void { $this->i = 0; }
    function valid(): bool { return $this->i < 3; }
    function current(): mixed { return $this->i; }
    function key(): mixed { return $this->i; }
    function next(): void { if (++$this->i == 2) throw new Exception("rnext"); }
    function hasChildren(): bool { return false; }
    function getChildren(): ?RecursiveIterator { return null; }
}
t(fn() => iterator_to_array(new RecursiveIteratorIterator(new RU)));
class H extends SplMinHeap { function compare($a, $b): int { if ($a == 7 || $b == 7) throw new Exception("cmp"); return parent::compare($a, $b); } }
$h = new H; $h->insert(1); $h->insert(3); $h->insert(2);
t(function () use ($h) { $h->insert(7); return 0; });
$h2 = new SplMinHeap; foreach ([5, 1, 3] as $x) $h2->insert($x);
t(fn() => iterator_to_array(new IteratorIterator($h2), false));
$q = new SplQueue; $q->push(1); $q->push(2);
t(fn() => iterator_to_array(new LimitIterator($q, 1, 1), false));
t(fn() => iterator_to_array(new CachingIterator(new ArrayIterator(['a' => 1, 'b' => 2]))));
t(fn() => iterator_to_array(new RecursiveIteratorIterator(new RecursiveArrayIterator([1, [2, [3]], 4]), RecursiveIteratorIterator::SELF_FIRST), false));
t(fn() => iterator_to_array(new IteratorIterator(new RecursiveTreeIterator(new RecursiveArrayIterator(['a' => ['b' => 1], 'c' => 2])))));
class R extends RecursiveArrayIterator { function getChildren(): ?RecursiveArrayIterator { throw new Exception("kids"); } }
t(fn() => iterator_to_array(new RecursiveIteratorIterator(new R([1, [2]]))));
class MyAI extends ArrayIterator { function next(): void { echo "next\n"; parent::next(); } }
t(fn() => iterator_to_array(new LimitIterator(new MyAI([1, 2, 3]), 0, 2)));
$d = sys_get_temp_dir() . '/spl_frameless_' . getmypid();
mkdir("$d/sub/deep", 0777, true);
foreach (['a.json', 'b.txt', 'sub/c.json', 'sub/deep/d.JSON', 'sub/deep/e.php'] as $f) file_put_contents("$d/$f", 'x');
$it = new RecursiveIteratorIterator(new RecursiveDirectoryIterator($d, FilesystemIterator::SKIP_DOTS));
$m = iterator_to_array(new RegexIterator($it, '/^.+\.json$/i', RecursiveRegexIterator::GET_MATCH));
ksort($m);
foreach ($m as $k => $v) echo substr($k, strlen($d)), ' ', substr($v[0], strlen($d)), "\n";
$n = 0; foreach (new RecursiveIteratorIterator(new RecursiveDirectoryIterator($d)) as $k => $f) $n++;
echo $n, "\n";
foreach (['sub/deep/d.JSON', 'sub/deep/e.php', 'sub/c.json', 'a.json', 'b.txt'] as $f) unlink("$d/$f");
rmdir("$d/sub/deep"); rmdir("$d/sub"); rmdir($d);
"#####),
        r#####"rnext
#0 [internal function]: RU->next()
#1 Standard input code(13): iterator_to_array(Object(RecursiveIteratorIterator))
#2 Standard input code(2): {closure:Standard input code:13}()
#3 Standard input code(13): t(Object(Closure))
#4 {main}
cmp
#0 [internal function]: H->compare(3, 7)
#1 Standard input code(16): SplHeap->insert(7)
#2 Standard input code(2): {closure:Standard input code:16}()
#3 Standard input code(16): t(Object(Closure))
#4 {main}
array(3) {
  [0]=>
  int(1)
  [1]=>
  int(3)
  [2]=>
  int(5)
}
array(1) {
  [0]=>
  int(2)
}
array(2) {
  ["a"]=>
  int(1)
  ["b"]=>
  int(2)
}
array(6) {
  [0]=>
  int(1)
  [1]=>
  array(2) {
    [0]=>
    int(2)
    [1]=>
    array(1) {
      [0]=>
      int(3)
    }
  }
  [2]=>
  int(2)
  [3]=>
  array(1) {
    [0]=>
    int(3)
  }
  [4]=>
  int(3)
  [5]=>
  int(4)
}
array(3) {
  ["a"]=>
  string(7) "|-Array"
  ["b"]=>
  string(5) "| \-1"
  ["c"]=>
  string(3) "\-2"
}
kids
#0 [internal function]: R->getChildren()
#1 Standard input code(25): iterator_to_array(Object(RecursiveIteratorIterator))
#2 Standard input code(2): {closure:Standard input code:25}()
#3 Standard input code(25): t(Object(Closure))
#4 {main}
next
next
array(2) {
  [0]=>
  int(1)
  [1]=>
  int(2)
}
/a.json /a.json
/sub/c.json /sub/c.json
/sub/deep/d.JSON /sub/deep/d.JSON
11
"#####
    );
}

#[test]
fn interpolated_constant_locals_match_php() {
    // A local assigned a string literal and only read inside interpolations
    // is folded into the string at compile time; every other way of
    // reaching it keeps it a variable.
    assert_eq!(
        run(r#####"<?php
function hair($attr) {
    if ('' === $attr) return [];
    $regex = '(?:[_a-zA-Z][-_a-zA-Z0-9:.]*)(?:\s*=\s*(?:"[^"]*"|\'[^\']*\'|[^\s"\']+(?:\s|$))|(?:\s|$))\s*';
    $validation = "/^($regex)+$/x";
    $extraction = "/$regex/x";
    if (1 === preg_match($validation, $attr)) { preg_match_all($extraction, $attr, $m); return $m[0]; }
    return false;
}
var_dump(hair('a="b" c=d e'), hair(''), hair('"'));
function later() { $a = 'x'; $s = "<$a>"; $a = 'y'; return $s . "<$a>"; }
function byref() { $a = 'x'; $r = &$a; $r = 'z'; return "<$a>"; }
function viaclosure() { $a = 'x'; $f = function () use (&$a) { $a = 'q'; }; $f(); return "<$a>"; }
function viaextract() { $a = 'x'; extract(['a' => 'e']); return "<$a>"; }
function viavarvar() { $a = 'x'; $n = 'a'; $$n = 'v'; return "<$a>"; }
function viagoto() { goto l; $a = 'x'; l: return "<{$a}>"; }
function viastatic() { static $a = 's'; $a = 'x'; return "<$a>"; }
function nested() { if (true) { $a = 'x'; } return "<$a>"; }
function beforeuse() { $s = "<$a>"; $a = 'x'; return $s; }
function viainclude() { $a = 'x'; eval('$a = "ev";'); return "<$a>"; }
function viaglobal() { $a = 'x'; global $a; return "<$a>"; }
function dims() { $a = 'xyz'; return "<$a[1]> <{$a}> {$a}{$a}"; }
function viaforeach() { $a = 'x'; foreach ([1, 2] as $a) {} return "<$a>"; }
function onlyinterp() { $a = 'only'; $b = "$a"; return $b; }
function heredoc() { $a = 'h'; return <<<EOT
  [$a] {$a}
  EOT; }
class C { function m() { $p = 'meth'; return "<$p>" . self::class; } }
$g = 'glob'; echo "<$g>\n";
$fn = function () { $a = 'cl'; return "<$a>"; };
foreach (['later', 'byref', 'viaclosure', 'viaextract', 'viavarvar', 'viastatic', 'nested', 'beforeuse', 'viainclude', 'viaglobal', 'dims', 'viaforeach', 'onlyinterp', 'heredoc'] as $f) { echo $f, ': ', @$f(), "\n"; }
echo (new C)->m(), ' ', $fn(), "\n";
try { echo viagoto(), "\n"; } catch (Throwable $e) { echo get_class($e), "\n"; }
"#####),
        r#####"array(3) {
  [0]=>
  string(6) "a="b" "
  [1]=>
  string(4) "c=d "
  [2]=>
  string(1) "e"
}
array(0) {
}
bool(false)
<glob>
later: <x><y>
byref: <z>
viaclosure: <q>
viaextract: <e>
viavarvar: <v>
viastatic: <x>
nested: <x>
beforeuse: <>
viainclude: <ev>
viaglobal: <>
dims: <y> <xyz> xyzxyz
viaforeach: <2>
onlyinterp: only
heredoc: [h] h
<meth>C <cl>

Warning: Undefined variable $a in Standard input code on line 16
<>
"#####
    );
}

#[test]
fn class_typed_parameters_match_php() {
    // The declaring class is looked up only for `self`/`parent` and for
    // the message of a failed check.
    assert_eq!(
        run(r#####"<?php
interface I {} class A implements I {} class B extends A { function s(self $x) { return 's'; } function p(parent $x) { return 'p'; } function i(I $x) { return 'i'; } function n(?A $x) { return 'n'; } function u(A|int $x) { return 'u'; } }
class_alias('A', 'AA');
function f(A $a) { return get_class($a); } function g(AA $a) { return 'g'; } function h(I&Countable $x) { return 'h'; }
$b = new B; $a = new A;
foreach ([fn() => f($b), fn() => f($a), fn() => g($b), fn() => $b->s($b), fn() => $b->s($a), fn() => $b->p($a), fn() => $b->p(new stdClass), fn() => $b->i($a), fn() => $b->n(null), fn() => $b->u('5'), fn() => $b->u(new stdClass), fn() => f(new stdClass), fn() => f(1), fn() => h($a)] as $i => $c) {
    try { echo $i, ' ', $c(), "\n"; } catch (TypeError $e) { echo $i, ' ', $e->getMessage(), "\n"; }
}
"#####),
        r#####"0 B
1 A
2 g
3 s
4 4 B::s(): Argument #1 ($x) must be of type B, A given, called in Standard input code on line 6
5 p
6 6 B::p(): Argument #1 ($x) must be of type A, stdClass given, called in Standard input code on line 6
7 i
8 n
9 u
10 10 B::u(): Argument #1 ($x) must be of type A|int, stdClass given, called in Standard input code on line 6
11 11 f(): Argument #1 ($a) must be of type A, stdClass given, called in Standard input code on line 6
12 12 f(): Argument #1 ($a) must be of type A, int given, called in Standard input code on line 6
13 13 h(): Argument #1 ($x) must be of type I&Countable, A given, called in Standard input code on line 6
"#####
    );
}

#[test]
fn static_property_visibility_matches_php() {
    // The declaring class of a non-public static is found along the
    // accessed class's parents.
    assert_eq!(
        run(r#####"<?php
class A { private static $p = 'ap'; protected static $q = 'aq'; public static $r = 'ar'; static function get() { return [self::$p, static::$q, A::$p]; } }
class B extends A { private static $p = 'bp'; static function mine() { return [self::$p, self::$q, parent::$q]; } static function theirs() { return A::$p; } }
class C extends B { protected static $q = 'cq'; static function x() { return [static::$q, B::$q]; } }
trait T { private static $t = 'tt'; static function tt() { return self::$t; } }
class D { use T; static function d() { return self::$t; } }
class_alias('A', 'AL');
class E extends AL { static function e() { return self::$q; } }
$tests = [fn() => A::get(), fn() => B::get(), fn() => C::get(), fn() => B::mine(), fn() => B::theirs(), fn() => C::x(), fn() => D::tt(), fn() => D::d(), fn() => E::e(), fn() => A::$p, fn() => B::$q, fn() => A::$r, fn() => C::$r];
foreach ($tests as $i => $t) { try { echo $i, ' ', json_encode($t()), "\n"; } catch (Error $e) { echo $i, ' ', $e->getMessage(), "\n"; } }
"#####),
        r#####"0 ["ap","aq","ap"]
1 ["ap","aq","ap"]
2 ["ap","cq","ap"]
3 ["bp","aq","aq"]
4 4 Cannot access private property A::$p
5 ["cq","aq"]
6 "tt"
7 "tt"
8 "aq"
9 9 Cannot access private property A::$p
10 10 Cannot access protected property B::$q
11 "ar"
12 "ar"
"#####
    );
}

#[test]
fn protected_property_access_matches_php() {
    // The prototype class of a protected property is found along the
    // object's class and its parents.
    assert_eq!(
        run(r#####"<?php
class A { protected $x = 'ax'; protected $y = 'ay'; private $z = 'az'; public $w = 'aw'; function rd($o) { return [$o->x, $o->y]; } }
class B extends A { protected $x = 'bx'; function rd2($o) { return $o->x; } }
class C extends B { protected $y = 'cy'; }
class S extends A { }
class U { protected $x = 'ux'; function rd($o) { return $o->x; } }
class V extends U {}
$tests = [fn() => (new A)->rd(new C), fn() => (new C)->rd(new A), fn() => (new B)->rd2(new C), fn() => (new S)->rd(new B), fn() => (new C)->rd2(new S), fn() => (new U)->rd(new V), fn() => (new V)->rd(new A), fn() => (new A)->rd(new U), fn() => (new C)->x, fn() => (new C)->w];
foreach ($tests as $i => $t) { try { echo $i, ' ', json_encode($t()), "\n"; } catch (Error $e) { echo $i, ' ', $e->getMessage(), "\n"; } }
"#####),
        r#####"0 ["bx","cy"]
1 ["ax","ay"]
2 "bx"
3 ["bx","ay"]
4 "ax"
5 "ux"
6 6 Cannot access protected property A::$x
7 7 Cannot access protected property U::$x
8 8 Cannot access protected property C::$x
9 "aw"
"#####
    );
}

#[test]
fn increments_of_fetched_places_match_php() {
    // `$a[$k]++` and friends on a fetched (IS_VAR) operand: the in-place int
    // path and every fallback (overflow, non-int, typed and readonly
    // properties, references, ArrayAccess, __get).
    assert_eq!(
        run(r#####"<?php
$a = ['n' => 1, 's' => 'a9', 'z' => null, 'f' => 1.5, 'm' => PHP_INT_MAX, 'k' => PHP_INT_MIN];
$a['n']++; ++$a['n']; $a['n']--; --$a['n']; $x = $a['n']++; $y = ++$a['n']; $z = $a['n']--; $w = --$a['n'];
$a['s']++; $a['z']++; $a['f']++; $a['m']++; $a['k']--; @$a['new']++; $a['nested']['c'] = 5; $a['nested']['c']++;
$r = &$a['n']; $a['n']++; unset($r);
var_dump($a, $x, $y, $z, $w);
class T { public int $i = 1; public ?int $ni = null; public float $f = 1; public int $max = PHP_INT_MAX; public readonly int $ro; public static int $s = 7; private static $p = 1; public $plain = 3;
  function __construct() { $this->ro = 1; } static function p() { return ++self::$p; } }
$t = new T; $t->i++; ++$t->i; $t->i--; $t->ni++; $t->f++; $t->plain++; T::$s++; --T::$s; echo T::p(), T::p(), "\n";
try { $t->max++; } catch (Error $e) { echo get_class($e), ': ', $e->getMessage(), "\n"; }
try { $t->ro++; } catch (Error $e) { echo $e->getMessage(), "\n"; }
$ri = &$t->i; $ri++; unset($ri);
var_dump($t, T::$s);
class AA implements ArrayAccess { public $d = ['q' => 1]; function offsetExists($o): bool { return true; } function offsetGet($o): mixed { echo "get $o\n"; return $this->d[$o]; } function offsetSet($o, $v): void { echo "set $o\n"; $this->d[$o] = $v; } function offsetUnset($o): void {} }
$o = new AA; $o['q']++; var_dump($o->d);
class M { private $v = ['c' => 1]; function __get($n) { echo "__get $n\n"; return $this->v[$n]; } function __set($n, $v) { echo "__set $n\n"; $this->v[$n] = $v; } }
$m = new M; $m->c++; 
$list = [1, 2, 3]; foreach ($list as $k => $_) { $list[$k]++; } echo implode(',', $list), "\n";
$cnt = []; foreach (['a', 'b', 'a'] as $w) { $cnt[$w] = ($cnt[$w] ?? 0); $cnt[$w]++; } var_dump($cnt);
"#####),
        r#####"
Deprecated: Increment on non-numeric string is deprecated, use str_increment() instead in Standard input code on line 4
array(8) {
  ["n"]=>
  int(2)
  ["s"]=>
  string(2) "b0"
  ["z"]=>
  int(1)
  ["f"]=>
  float(2.5)
  ["m"]=>
  float(9.223372036854776E+18)
  ["k"]=>
  float(-9.223372036854776E+18)
  ["new"]=>
  int(1)
  ["nested"]=>
  array(1) {
    ["c"]=>
    int(6)
  }
}
int(1)
int(3)
int(3)
int(1)
23
TypeError: Cannot increment property T::$max of type int past its maximal value
Cannot modify readonly property T::$ro
object(T)#1 (6) {
  ["i"]=>
  int(3)
  ["ni"]=>
  int(1)
  ["f"]=>
  float(2)
  ["max"]=>
  int(9223372036854775807)
  ["ro"]=>
  int(1)
  ["plain"]=>
  int(4)
}
int(7)
get q

Notice: Indirect modification of overloaded element of AA has no effect in Standard input code on line 15
array(1) {
  ["q"]=>
  int(1)
}
__get c
__set c
2,3,4
array(2) {
  ["a"]=>
  int(2)
  ["b"]=>
  int(1)
}
"#####
    );
}

#[test]
fn dynamic_property_names_match_php() {
    // `$this->$k = v` / `$o->$k = v`: the direct store into a plain
    // declared slot and every case that needs the full write.
    assert_eq!(
        run(r#####"<?php
class P { public $a = 1; public $b; public int $t = 0; public readonly int $r; protected $p = 1; private $q = 2; public $u;
  function set($k, $v) { $this->$k = $v; return $this; }
  function setr($k, $v) { return $this->$k = $v; } }
$p = new P; unset($p->u);
foreach (['a' => 'x', 'b' => [1, 2], 'dyn' => 5, 'p' => 'pp', 'q' => 'qq', 'u' => 'back', 'a' => null] as $k => $v) { $p->set($k, $v); }
echo $p->setr('a', 'res'), "\n";
foreach ([['t', 'str'], ['t', '42'], ['r', 1], ['r', 2]] as [$k, $v]) { try { $p->set($k, $v); } catch (Error $e) { echo get_class($e), ': ', $e->getMessage(), "\n"; } }
$o = new P; $k = 'a'; $o->$k = 'cv'; $k = 'zz'; $o->$k = 'dyn2'; $r = &$k; $o->$k = 'viaref'; unset($r);
$k2 = 5; $o->$k2 = 'int'; $o->$undef = 'u';
class D { function __destruct() { echo "destruct\n"; } }
$o->a = new D; $k = 'a'; $o->$k = 1; echo "after\n";
class M { public $x = 1; function __set($n, $v) { echo "__set $n\n"; } }
$m = new M; unset($m->x); $k = 'x'; $m->$k = 3; $k = 'y'; $m->$k = 4; var_dump($m);
class S { public $s; function __toString(): string { return 'a'; } } $o->{new S} = 'tostr';
$arr = ['k' => 1]; $o->b = $arr; $o->b['k'] = 2; var_dump($arr, $p, $o);
"#####),
        r#####"
Deprecated: Creation of dynamic property P::$dyn is deprecated in Standard input code on line 3
res
TypeError: Cannot assign string to property P::$t of type int
Error: Cannot modify readonly property P::$r

Deprecated: Creation of dynamic property P::$zz is deprecated in Standard input code on line 9

Deprecated: Creation of dynamic property P::$5 is deprecated in Standard input code on line 10

Warning: Undefined variable $undef in Standard input code on line 10

Deprecated: Creation of dynamic property P::$ is deprecated in Standard input code on line 10
destruct
after
__set x
__set y
object(M)#4 (0) {
}
array(1) {
  ["k"]=>
  int(1)
}
object(P)#1 (8) {
  ["a"]=>
  string(3) "res"
  ["b"]=>
  array(2) {
    [0]=>
    int(1)
    [1]=>
    int(2)
  }
  ["t"]=>
  int(42)
  ["r"]=>
  int(1)
  ["p":protected]=>
  string(2) "pp"
  ["q":"P":private]=>
  string(2) "qq"
  ["u"]=>
  string(4) "back"
  ["dyn"]=>
  int(5)
}
object(P)#2 (9) {
  ["a"]=>
  string(5) "tostr"
  ["b"]=>
  array(1) {
    ["k"]=>
    int(2)
  }
  ["t"]=>
  int(0)
  ["r"]=>
  uninitialized(int)
  ["p":protected]=>
  int(1)
  ["q":"P":private]=>
  int(2)
  ["u"]=>
  NULL
  ["zz"]=>
  string(6) "viaref"
  ["5"]=>
  string(3) "int"
  [""]=>
  string(1) "u"
}
"#####
    );
}

#[test]
fn isset_of_dynamic_properties_matches_php() {
    // `isset()`/`empty()` of a dynamic property answered from the
    // object's own table, and the cases that still walk (magic, private
    // ancestors, lazy objects, cast handlers).
    assert_eq!(
        run(r#####"<?php
$o = new stdClass; $o->a = 1; $o->n = null; $o->z = 0; $o->s = '0'; $o->e = []; $o->{'12'} = 'num'; $x = 5; $o->r = &$x; $o->rn = &$nul; $o->obj = new ArrayObject([]);
foreach (['a', 'n', 'z', 's', 'e', '12', 'r', 'rn', 'obj', 'missing', 12] as $k) { var_dump([$k, isset($o->$k), empty($o->$k), isset($o?->$k)]); }
$k = 'a'; var_dump(isset($o->$k) ? 'y' : 'n', !empty($o->$k) ? 'y' : 'n');
class M { function __isset($n) { echo "__isset $n\n"; return true; } function __get($n) { echo "__get $n\n"; return 0; } }
$m = new M; $m->d = null; $m->e = 1; foreach (['d', 'e', 'x'] as $k) var_dump(isset($m->$k), empty($m->$k));
class W { public $data; function __construct() { $this->data = new stdClass; $this->data->ID = 3; } function has($k) { return isset($this->data->$k); } }
$w = new W; var_dump($w->has('ID'), $w->has('no'));
$x = simplexml_load_string('<r><a></a><b>t</b></r>'); $h = new stdClass; $h->sx = $x->a; $h->sb = $x->b; var_dump(empty($h->sx), empty($h->sb));
class PP { private $p = 1; } class C2 extends PP {} $c = new C2; $c->dyn = 1; var_dump(isset($c->p), isset($c->dyn));
$r = new ReflectionClass('stdClass'); $l = $r->newLazyGhost(function ($o) { echo "init\n"; $o->q = 1; }); $k = 'q'; var_dump(isset($l->$k));
"#####),
        r#####"array(4) {
  [0]=>
  string(1) "a"
  [1]=>
  bool(true)
  [2]=>
  bool(false)
  [3]=>
  bool(true)
}
array(4) {
  [0]=>
  string(1) "n"
  [1]=>
  bool(false)
  [2]=>
  bool(true)
  [3]=>
  bool(false)
}
array(4) {
  [0]=>
  string(1) "z"
  [1]=>
  bool(true)
  [2]=>
  bool(true)
  [3]=>
  bool(true)
}
array(4) {
  [0]=>
  string(1) "s"
  [1]=>
  bool(true)
  [2]=>
  bool(true)
  [3]=>
  bool(true)
}
array(4) {
  [0]=>
  string(1) "e"
  [1]=>
  bool(true)
  [2]=>
  bool(true)
  [3]=>
  bool(true)
}
array(4) {
  [0]=>
  string(2) "12"
  [1]=>
  bool(true)
  [2]=>
  bool(false)
  [3]=>
  bool(true)
}
array(4) {
  [0]=>
  string(1) "r"
  [1]=>
  bool(true)
  [2]=>
  bool(false)
  [3]=>
  bool(true)
}
array(4) {
  [0]=>
  string(2) "rn"
  [1]=>
  bool(false)
  [2]=>
  bool(true)
  [3]=>
  bool(false)
}
array(4) {
  [0]=>
  string(3) "obj"
  [1]=>
  bool(true)
  [2]=>
  bool(false)
  [3]=>
  bool(true)
}
array(4) {
  [0]=>
  string(7) "missing"
  [1]=>
  bool(false)
  [2]=>
  bool(true)
  [3]=>
  bool(false)
}
array(4) {
  [0]=>
  int(12)
  [1]=>
  bool(true)
  [2]=>
  bool(false)
  [3]=>
  bool(true)
}
string(1) "y"
string(1) "y"

Deprecated: Creation of dynamic property M::$d is deprecated in Standard input code on line 6

Deprecated: Creation of dynamic property M::$e is deprecated in Standard input code on line 6
bool(false)
bool(true)
bool(true)
bool(false)
__isset x
__isset x
__get x
bool(true)
bool(true)
bool(true)
bool(false)
bool(false)
bool(false)

Deprecated: Creation of dynamic property C2::$dyn is deprecated in Standard input code on line 10
bool(false)
bool(true)
bool(false)
"#####
    );
}

#[test]
fn deprecated_constants_fetched_again_match_php() {
    // A deprecated constant (internal, or `#[Deprecated]`) reports on every
    // fetch; the others are cached in the op's slot after the first.
    assert_eq!(
        run(r#####"<?php
namespace N;
#[\Deprecated("use B")] const A = 1;
const B = 2;
#[\Deprecated] const C = 3;
function f() { return [A, B, C, \E_ALL, PHP_VERSION_ID > 0, \N\B, SORT_STRING]; }
for ($i = 0; $i < 3; $i++) var_dump(f());
define('D', 4); function g() { return D; } echo g(), g(), "\n";
echo \E_STRICT ?? '', "\n";
function h() { return \MHASH_SHA1 ?? null; } var_dump(h(), h());
"#####),
        r#####"
Deprecated: Constant N\A is deprecated, use B in Standard input code on line 6

Deprecated: Constant N\C is deprecated in Standard input code on line 6
array(7) {
  [0]=>
  int(1)
  [1]=>
  int(2)
  [2]=>
  int(3)
  [3]=>
  int(30719)
  [4]=>
  bool(true)
  [5]=>
  int(2)
  [6]=>
  int(2)
}

Deprecated: Constant N\A is deprecated, use B in Standard input code on line 6

Deprecated: Constant N\C is deprecated in Standard input code on line 6
array(7) {
  [0]=>
  int(1)
  [1]=>
  int(2)
  [2]=>
  int(3)
  [3]=>
  int(30719)
  [4]=>
  bool(true)
  [5]=>
  int(2)
  [6]=>
  int(2)
}

Deprecated: Constant N\A is deprecated, use B in Standard input code on line 6

Deprecated: Constant N\C is deprecated in Standard input code on line 6
array(7) {
  [0]=>
  int(1)
  [1]=>
  int(2)
  [2]=>
  int(3)
  [3]=>
  int(30719)
  [4]=>
  bool(true)
  [5]=>
  int(2)
  [6]=>
  int(2)
}
44

Deprecated: Constant E_STRICT is deprecated since 8.4, the error level was removed in Standard input code on line 9
2048

Deprecated: Constant MHASH_SHA1 is deprecated since 8.5, as the mhash*() functions were deprecated in Standard input code on line 10

Deprecated: Constant MHASH_SHA1 is deprecated since 8.5, as the mhash*() functions were deprecated in Standard input code on line 10
int(2)
int(2)
"#####
    );
}

#[test]
fn defined_answers_cached_per_site_match_php() {
    // `defined('X')` (ZEND_DEFINED) cached in the op's slot with the
    // constant table's size: a define, a `const` and the session's `SID`
    // (defined, then removed) all change the answer.
    assert_eq!(
        run(r#####"<?php
ini_set("session.use_cookies", 0); ini_set("session.use_only_cookies", 0); ini_set("session.use_trans_sid", 1); ini_set("session.save_path", sys_get_temp_dir());
function s() { return defined('SID'); }
$r = [s()]; @session_start(); $r[] = s(); $r[] = SID !== ''; session_write_close(); $r[] = s(); @session_start(); $r[] = s(); session_destroy(); $r[] = s();
var_dump($r);
function d($i) { return [defined('X'), defined('PHP_VERSION'), defined('Y'), defined('true'), defined('E_STRICT')]; }
var_dump(d(0)); define('X', 1); var_dump(d(1)); const Y = 2; var_dump(d(2));
for ($i = 0; $i < 3; $i++) { if (defined('Z')) echo "Z\n"; else { echo "no Z\n"; define('Z', $i); } }
"#####),
        r#####"
Deprecated: ini_set(): Disabling session.use_only_cookies INI setting is deprecated in Standard input code on line 2

Warning: ini_set(): Session ini settings cannot be changed after headers have already been sent (sent from Standard input code on line 2) in Standard input code on line 2

Warning: ini_set(): Session ini settings cannot be changed after headers have already been sent (sent from Standard input code on line 2) in Standard input code on line 2

Deprecated: Constant SID is deprecated since 8.4, as GET/POST sessions were deprecated in Standard input code on line 4

Warning: session_destroy(): Trying to destroy uninitialized session in Standard input code on line 4
array(6) {
  [0]=>
  bool(false)
  [1]=>
  bool(true)
  [2]=>
  bool(true)
  [3]=>
  bool(true)
  [4]=>
  bool(true)
  [5]=>
  bool(true)
}
array(5) {
  [0]=>
  bool(false)
  [1]=>
  bool(true)
  [2]=>
  bool(false)
  [3]=>
  bool(true)
  [4]=>
  bool(true)
}
array(5) {
  [0]=>
  bool(true)
  [1]=>
  bool(true)
  [2]=>
  bool(false)
  [3]=>
  bool(true)
  [4]=>
  bool(true)
}
array(5) {
  [0]=>
  bool(true)
  [1]=>
  bool(true)
  [2]=>
  bool(true)
  [3]=>
  bool(true)
  [4]=>
  bool(true)
}
no Z
Z
Z
"#####
    );
}

#[test]
fn early_binding_with_class_typed_overrides_matches_php() {
    // A child class overriding methods whose signatures name classes
    // (same names, other case, its own name, `static`, a union with
    // itself) is bound early, as in C.
    assert_eq!(
        run(r#####"<?php
var_dump(class_exists('B1', false), class_exists('B3', false), class_exists('B4', false), class_exists('B5', false), class_exists('B7', false));
class A { public function f(X $x): Y { return new Y; } public function g(int $i): ?A { return null; } public function h(Iface $i) {} public function k(): A|B7 { return $this; } }
class B1 extends A { public function f(X $x): Y { return new Y; } }
class B3 extends A { public function g(int $i): ?B3 { return null; } }
class B4 extends A { public function h(IFACE $i) {} }
class B5 extends A { public function g(int $i): ?static { return null; } }
class B7 extends A { public function k(): B7 { return $this; } }
class X {} class Y {} interface Iface {} class Q {}
var_dump(get_class((new B7)->k()));
"#####),
        r#####"bool(true)
bool(true)
bool(true)
bool(true)
bool(true)
string(2) "B7"
"#####
    );
}

#[test]
fn object_cast_of_arrays_holding_lone_references_matches_php() {
    // `(object) $array` unwraps a reference only the array holds (as
    // `zend_symtable_to_proptable` and `zend_array_dup` do): writing the
    // object's property leaves the array alone, keys all strings or not.
    assert_eq!(
        run(r#####"<?php
function t($a) { $o = (object)$a; foreach ($o as $k => $_) { $o->$k = 'w'; } var_dump($a, $o); }
$r = 1; $a = ['x' => &$r, 'y' => 2]; unset($r); t($a);
$r = 1; $a = ['x' => &$r, 5 => 'five']; unset($r); t($a);
$r = 1; $a = ['x' => &$r]; t($a); var_dump($r);
$a = ['k' => [1, 2], 3 => new stdClass, 'n' => null]; $o = (object)$a; $o->k[] = 3; var_dump($a, $o, $o->{'3'});
$a = []; var_dump((object)$a);
$a = ['a' => 1]; unset($a['a']); $a['b'] = 2; $o = (object)$a; $o->c = 3; var_dump($o, $a);
"#####),
        r#####"array(2) {
  ["x"]=>
  int(1)
  ["y"]=>
  int(2)
}
object(stdClass)#1 (2) {
  ["x"]=>
  string(1) "w"
  ["y"]=>
  string(1) "w"
}
array(2) {
  ["x"]=>
  int(1)
  [5]=>
  string(4) "five"
}
object(stdClass)#1 (2) {
  ["x"]=>
  string(1) "w"
  ["5"]=>
  string(1) "w"
}
array(1) {
  ["x"]=>
  &string(1) "w"
}
object(stdClass)#1 (1) {
  ["x"]=>
  &string(1) "w"
}
string(1) "w"
array(3) {
  ["k"]=>
  array(2) {
    [0]=>
    int(1)
    [1]=>
    int(2)
  }
  [3]=>
  object(stdClass)#1 (0) {
  }
  ["n"]=>
  NULL
}
object(stdClass)#2 (3) {
  ["k"]=>
  array(3) {
    [0]=>
    int(1)
    [1]=>
    int(2)
    [2]=>
    int(3)
  }
  ["3"]=>
  object(stdClass)#1 (0) {
  }
  ["n"]=>
  NULL
}
object(stdClass)#1 (0) {
}
object(stdClass)#3 (0) {
}
object(stdClass)#3 (2) {
  ["b"]=>
  int(2)
  ["c"]=>
  int(3)
}
array(1) {
  ["b"]=>
  int(2)
}
"#####
    );
}

#[test]
fn return_types_of_objects_match_php() {
    // Object returns take the declared type's class check: named classes,
    // interfaces, `self`/`parent`/`static`, unions, references, coercion
    // and the error messages (the declaring class found only when needed).
    assert_eq!(
        run(r#####"<?php
interface I {} class A implements I { function me(): self { return $this; } function st(): static { return $this; } static function mk(): static { return new static; } }
class B extends A { function par(): parent { return new A; } function bad(): parent { return new stdClass; } }
function fa(): A { return new B; } function fi(): I { return new A; } function fu(): A|int { return new B; }
function fn_(): ?A { return null; } function fo(): object { return new A; } function fx(): A { return new stdClass; }
function fint(): int { return "42"; } function fstr(): string { return 5; } function fbad(): int { return "x"; }
function &fr(): A { static $a; $a = new B; return $a; } function fref(): A { $x = new B; $y = &$x; return $y; }
function fit(): iterable { return [1]; } function fcl(): Closure { return fn() => 1; } function fself_u(): A|B|null { return new B; }
function fdt(): DateTimeInterface { return new DateTimeImmutable('2020-01-01'); }
$b = new B;
foreach (['me','st','par'] as $m) echo get_class($b->$m()), "\n";
echo get_class(B::mk()), get_class(A::mk()), "\n";
foreach (['fa','fi','fu','fn_','fo','fint','fstr','fr','fref','fit','fcl','fself_u','fdt'] as $f) { $r = $f(); var_dump(is_object($r) ? get_class($r) : $r); }
foreach (['fx','fbad'] as $f) { try { $f(); } catch (TypeError $e) { echo $e->getMessage(), "\n"; } }
try { $b->bad(); } catch (TypeError $e) { echo $e->getMessage(), "\n"; }
class C { function s(): static { return new A; } } class D extends C {}
try { (new D)->s(); } catch (TypeError $e) { echo $e->getMessage(), "\n"; }
function gen(): Generator { yield 1; } foreach (gen() as $v) echo $v, "\n";
$o = new B; for ($i = 0; $i < 3000; $i++) { $o = $o->me(); fa(); fi(); } echo get_class($o), "\n";
"#####),
        r#####"B
B
A
BA
string(1) "B"
string(1) "A"
string(1) "B"
NULL
string(1) "A"
int(42)
string(1) "5"
string(1) "B"
string(1) "B"
array(1) {
  [0]=>
  int(1)
}
string(7) "Closure"
string(1) "B"
string(17) "DateTimeImmutable"
fx(): Return value must be of type A, stdClass returned
fbad(): Return value must be of type int, string returned
B::bad(): Return value must be of type A, stdClass returned
C::s(): Return value must be of type D, A returned
1
B
"#####
    );
    assert_eq!(
        run(r#####"<?php declare(strict_types=1);
function fint(): int { return "42"; } function ff(): float { return 1; }
var_dump(ff()); try { fint(); } catch (TypeError $e) { echo $e->getMessage(), "\n"; }
"#####),
        r#####"float(1)
fint(): Return value must be of type int, string returned
"#####
    );
}

#[test]
fn typed_property_writes_of_objects_match_php() {
    // Writes to class-typed properties: named classes, interfaces, `self`,
    // `parent`, nullable and union types, coercion, references and statics,
    // with their error messages.
    assert_eq!(
        run(r#####"<?php
interface I {} class A implements I { public ?self $me = null; public A $a; public I|int $u = 0; public ?A $n = null; public int $i = 0; public float $f = 0.0; public string $s = ''; }
class B extends A { public parent $p; public ?B $b = null; }
$b = new B; $b->me = $b; $b->a = new B; $b->u = new A; $b->u = 5; $b->n = null; $b->p = new A; $b->b = $b;
$b->i = "12"; $b->f = 3; $b->s = 4.5; var_dump($b->i, $b->f, $b->s, get_class($b->me), get_class($b->p));
foreach ([['me', new stdClass], ['a', new stdClass], ['u', 'x'], ['p', 1], ['b', new A], ['i', 'zz']] as [$k, $v]) {
  try { $b->$k = $v; } catch (TypeError $e) { echo $e->getMessage(), "\n"; }
}
$r = &$b->i; try { $r = "nope"; } catch (TypeError $e) { echo $e->getMessage(), "\n"; }
class S { public static ?S $inst = null; public static int $c = 0; } S::$inst = new S; S::$c = "7"; var_dump(S::$c);
try { S::$inst = new A; } catch (TypeError $e) { echo $e->getMessage(), "\n"; }
for ($k = 0; $k < 2000; $k++) { $b->a = new A; $b->me = $b; } echo "ok\n";
"#####),
        r#####"int(12)
float(3)
string(3) "4.5"
string(1) "B"
string(1) "A"
Cannot assign stdClass to property A::$me of type ?A
Cannot assign stdClass to property A::$a of type A
Cannot assign string to property A::$u of type I|int
Cannot assign int to property B::$p of type A
Cannot assign A to property B::$b of type ?B
Cannot assign string to property A::$i of type int
Cannot assign string to reference held by property A::$i of type int
int(7)
Cannot assign A to property S::$inst of type ?S
ok
"#####
    );
}

#[test]
fn polymorphic_method_call_sites_match_php() {
    // Call sites that see several classes: overridden, private (shadowed in
    // subclasses), protected, trait, static-via-object, deprecated,
    // `__call` and closure calls, resolved again on every class change.
    assert_eq!(
        run(r#####"<?php
trait T { function t() { return 'T:' . static::class; } }
class A { use T; private function p() { return 'A::p'; } protected function q() { return 'A::q'; } function m() { return 'A::m'; }
  static function s() { return 'A::s ' . static::class; } #[\Deprecated] function d() { return 'A::d'; }
  function callP(A $o) { return $o->p(); } function callQ(A $o) { return $o->q(); } }
class B extends A { private function p() { return 'B::p'; } protected function q() { return 'B::q'; } function m() { return 'B::m'; } }
class C extends B { function m() { return 'C::m'; } function __call($n, $a) { return "C::__call($n)"; } }
class D { function __call($n, $a) { return "D::__call($n)"; } function m() { return 'D::m'; } }
function run($objs) {
  $out = [];
  foreach ($objs as $o) { $out[] = $o->m(); $out[] = $o->t(); if ($o instanceof A) { $out[] = $o->s(); $out[] = $o->callP($o); $out[] = $o->callQ($o); } else { $out[] = $o->zz(); } }
  return implode(',', $out);
}
$objs = [new A, new B, new C, new D, new A, new C, new B, new D];
for ($i = 0; $i < 3; $i++) echo run($objs), "\n";
foreach ($objs as $o) { try { echo $o->p(), "\n"; } catch (Error $e) { echo $e->getMessage(), "\n"; } }
foreach ([new A, new B, new A] as $o) { echo @$o->d(), "\n"; }
set_error_handler(function ($n, $s) { echo "E: $s\n"; return true; }); foreach ([new A, new B] as $o) echo $o->d(), "\n";
$f = fn() => 'closure'; $g = new class { function m() { return 'anon'; } };
foreach ([$f, $g, $f] as $o) { echo $o instanceof Closure ? $o->__invoke() : $o->m(), "\n"; }
for ($i = 0; $i < 2000; $i++) { $o = $objs[$i % 8]; $o->m(); }
echo "done\n";
"#####),
        r#####"A::m,T:A,A::s A,A::p,A::q,B::m,T:B,A::s B,A::p,B::q,C::m,T:C,A::s C,A::p,B::q,D::m,D::__call(t),D::__call(zz),A::m,T:A,A::s A,A::p,A::q,C::m,T:C,A::s C,A::p,B::q,B::m,T:B,A::s B,A::p,B::q,D::m,D::__call(t),D::__call(zz)
A::m,T:A,A::s A,A::p,A::q,B::m,T:B,A::s B,A::p,B::q,C::m,T:C,A::s C,A::p,B::q,D::m,D::__call(t),D::__call(zz),A::m,T:A,A::s A,A::p,A::q,C::m,T:C,A::s C,A::p,B::q,B::m,T:B,A::s B,A::p,B::q,D::m,D::__call(t),D::__call(zz)
A::m,T:A,A::s A,A::p,A::q,B::m,T:B,A::s B,A::p,B::q,C::m,T:C,A::s C,A::p,B::q,D::m,D::__call(t),D::__call(zz),A::m,T:A,A::s A,A::p,A::q,C::m,T:C,A::s C,A::p,B::q,B::m,T:B,A::s B,A::p,B::q,D::m,D::__call(t),D::__call(zz)
Call to private method A::p() from global scope
Call to private method B::p() from global scope
C::__call(p)
D::__call(p)
Call to private method A::p() from global scope
C::__call(p)
Call to private method B::p() from global scope
D::__call(p)
A::d
A::d
A::d
E: Method A::d() is deprecated
A::d
E: Method A::d() is deprecated
A::d
closure
anon
closure
done
"#####
    );
}

#[test]
fn class_calls_of_instance_methods_match_php() {
    // `parent::`/`self::`/`static::`/`A::` calls of methods that are not
    // static, from subclasses' objects, an unrelated class, static context
    // and rebound closures: the site's remembered method is used only with
    // a `$this` that is an instance of the class.
    assert_eq!(
        run(r#####"<?php
class A { public $n = 'A'; function __construct() { $this->n .= '+A'; } function who() { return 'A::who ' . static::class . ' ' . get_class($this); }
  protected function prot() { return 'A::prot ' . static::class; } private function priv() { return 'A::priv'; }
  function viaSelf() { return self::who() . '|' . self::prot() . '|' . self::priv(); } function viaStatic() { return static::who(); }
  static function st() { return 'A::st ' . static::class; } function callA() { return A::who(); } }
class B extends A { function __construct() { parent::__construct(); $this->n .= '+B'; } function who() { return 'B::who>' . parent::who(); } function viaParentProt() { return parent::prot(); } }
class C extends B { function who() { return 'C::who>' . parent::who(); } }
class X { function tryA() { try { return A::who(); } catch (Error $e) { return get_class($e) . ': ' . $e->getMessage(); } } }
function run() {
  $r = [];
  foreach ([new A, new B, new C, new B, new A, new C] as $o) { $r[] = $o->n; $r[] = $o->who(); $r[] = $o->viaSelf(); $r[] = $o->viaStatic(); $r[] = $o->callA(); $r[] = $o->st(); if ($o instanceof B) $r[] = $o->viaParentProt(); }
  return implode("\n", $r);
}
echo run(), "\n", run() === run() ? "stable\n" : "unstable\n";
echo (new X)->tryA(), "\n", (new X)->tryA(), "\n";
try { A::who(); } catch (Error $e) { echo get_class($e), ': ', $e->getMessage(), "\n"; }
$f = function () { return A::who(); }; $g = Closure::bind($f, new C, C::class); echo $g(), "\n";
$h = Closure::bind($f, new X, X::class); try { echo $h(), "\n"; } catch (Error $e) { echo $e->getMessage(), "\n"; }
echo $g(), "\n";
for ($i = 0; $i < 3000; $i++) { (new C)->who(); } echo "done\n";
"#####),
        r#####"A+A
A::who A A
A::who A A|A::prot A|A::priv
A::who A A
A::who A A
A::st A
A+A+B
B::who>A::who B B
A::who B B|A::prot B|A::priv
B::who>A::who B B
A::who B B
A::st B
A::prot B
A+A+B
C::who>B::who>A::who C C
A::who C C|A::prot C|A::priv
C::who>B::who>A::who C C
A::who C C
A::st C
A::prot C
A+A+B
B::who>A::who B B
A::who B B|A::prot B|A::priv
B::who>A::who B B
A::who B B
A::st B
A::prot B
A+A
A::who A A
A::who A A|A::prot A|A::priv
A::who A A
A::who A A
A::st A
A+A+B
C::who>B::who>A::who C C
A::who C C|A::prot C|A::priv
C::who>B::who>A::who C C
A::who C C
A::st C
A::prot C
stable
Error: Non-static method A::who() cannot be called statically
Error: Non-static method A::who() cannot be called statically
Error: Non-static method A::who() cannot be called statically
A::who C C
Non-static method A::who() cannot be called statically
A::who C C
done
"#####
    );
}

#[test]
fn private_property_access_across_classes_matches_php() {
    // Private and protected properties read and written from their own
    // class, a subclass with a same-named private, an unrelated class,
    // a class named in another case and rebound closures.
    assert_eq!(
        run(r#####"<?php
class Base { private $p = 'Base:p'; protected $q = 'Base:q'; public $r = 'Base:r';
  function readBase($o) { return [$o->p ?? 'unset', $o->q, $o->r]; } function setP($o, $v) { $o->p = $v; } }
class Kid extends Base { private $p = 'Kid:p'; function readKid($o) { return [$o->p ?? 'unset', $o->q]; } }
class Other { function read($o) { try { return $o->p; } catch (Error $e) { return $e->getMessage(); } } function readQ($o) { try { return $o->q; } catch (Error $e) { return $e->getMessage(); } } }
class lowercase_name { private $x = 'lx'; function get(LOWERCASE_NAME $o) { return $o->x; } }
$b = new Base; $k = new Kid;
for ($i = 0; $i < 2; $i++) {
  echo implode(',', $b->readBase($b)), ' | ', implode(',', $b->readBase($k)), ' | ', implode(',', $k->readKid($k)), "\n";
  echo (new Other)->read($b), ' | ', (new Other)->read($k), ' | ', (new Other)->readQ($k), "\n";
  $b->setP($k, "set$i"); echo implode(',', $b->readBase($k)), ' ', implode(',', $k->readKid($k)), "\n";
  echo (new lowercase_name)->get(new LOWERCASE_NAME), "\n";
  var_dump(isset($k->p), isset($k->q), $k->r);
}
$f = function () { return $this->p; }; echo Closure::bind($f, $k, Base::class)(), ' ', Closure::bind($f, $k, Kid::class)(), "\n";
try { echo Closure::bind($f, $k, Other::class)(), "\n"; } catch (Error $e) { echo $e->getMessage(), "\n"; }
"#####),
        r#####"Base:p,Base:q,Base:r | Base:p,Base:q,Base:r | Kid:p,Base:q
Cannot access private property Base::$p | Cannot access private property Kid::$p | Cannot access protected property Kid::$q
set0,Base:q,Base:r Kid:p,Base:q
lx
bool(false)
bool(false)
string(6) "Base:r"
Base:p,Base:q,Base:r | set0,Base:q,Base:r | Kid:p,Base:q
Cannot access private property Base::$p | Cannot access private property Kid::$p | Cannot access protected property Kid::$q
set1,Base:q,Base:r Kid:p,Base:q
lx
bool(false)
bool(false)
string(6) "Base:r"
set1 Kid:p
Cannot access private property Kid::$p
"#####
    );
}

/// `$GLOBALS` is a copy of the symbol table: lone references unwrapped,
/// unset variables left out, numeric names as integer keys, and writes to
/// the copy reaching only what references share (php8.5's output; with no
/// numeric name the copy takes the bucket-copying way).
#[test]
fn globals_array_copies_match_php() {
    for (src, want) in [
        (
            r#####"<?php
$a = 1; $b = [1, 2]; $c = "x"; $r = 5; $rr = &$r;
${"12"} = "numeric"; $d = null; unset($c);
$o = new stdClass; $o->p = 1;
function f() {
    $g = $GLOBALS;
    $g['a'] = 99; $g['new'] = 1;
    var_dump($GLOBALS['a'], isset($GLOBALS['new']), isset($g['c']), array_key_exists('d', $g));
    $g['o']->p = 2;
    $g['rr'] = 7;
    var_dump($GLOBALS['r']);
    $keys = array_keys($g);
    var_dump(array_slice($keys, array_search('a', $keys, true)));
    var_dump($g['12'] ?? 'none', $g[12] ?? 'none');
}
f();
var_dump($o->p);
unset($rr);
function h() { $x = $GLOBALS; var_dump($x['r']); $x['r'] = 1; var_dump($GLOBALS['r']); }
h();
function k() { $n = 0; foreach ($GLOBALS as $k => $v) { if ($k === 'b') { var_dump($v); } $n++; } return $n > 5; }
var_dump(k());
"#####,
            r#####"int(1)
bool(false)
bool(false)
bool(true)
int(7)
array(8) {
  [0]=>
  string(1) "a"
  [1]=>
  string(1) "b"
  [2]=>
  string(1) "r"
  [3]=>
  string(2) "rr"
  [4]=>
  int(12)
  [5]=>
  string(1) "d"
  [6]=>
  string(1) "o"
  [7]=>
  string(3) "new"
}
string(7) "numeric"
string(7) "numeric"
int(2)
int(7)
int(7)
array(2) {
  [0]=>
  int(1)
  [1]=>
  int(2)
}
bool(true)
"#####,
        ),
        (
            r#####"<?php
$a = 1; $b = [1, 2]; $c = "x"; $r = 5; $rr = &$r;
$d = null; unset($c);
$o = new stdClass; $o->p = 1;
function f() {
    $g = $GLOBALS;
    $g['a'] = 99; $g['new'] = 1;
    var_dump($GLOBALS['a'], isset($GLOBALS['new']), isset($g['c']), array_key_exists('d', $g));
    $g['o']->p = 2;
    $g['rr'] = 7;
    var_dump($GLOBALS['r']);
    $keys = array_keys($g);
    var_dump(array_slice($keys, array_search('a', $keys, true)));
    var_dump($g['12'] ?? 'none', $g[12] ?? 'none');
}
f();
var_dump($o->p);
unset($rr);
function h() { $x = $GLOBALS; var_dump($x['r']); $x['r'] = 1; var_dump($GLOBALS['r']); }
h();
function k() { $n = 0; foreach ($GLOBALS as $k => $v) { if ($k === 'b') { var_dump($v); } $n++; } return $n > 5; }
var_dump(k());
"#####,
            r#####"int(1)
bool(false)
bool(false)
bool(true)
int(7)
array(7) {
  [0]=>
  string(1) "a"
  [1]=>
  string(1) "b"
  [2]=>
  string(1) "r"
  [3]=>
  string(2) "rr"
  [4]=>
  string(1) "d"
  [5]=>
  string(1) "o"
  [6]=>
  string(3) "new"
}
string(4) "none"
string(4) "none"
int(2)
int(7)
int(7)
array(2) {
  [0]=>
  int(1)
  [1]=>
  int(2)
}
bool(true)
"#####,
        ),
    ] {
        assert_eq!(run(src), want);
    }
}

/// `${'name'}` with a literal name is the variable `$name` (C's parser
/// builds the same `ZEND_AST_VAR` over the literal; `zend_try_compile_cv`
/// makes it a compiled variable): it takes its place in the frame's
/// variable order, and `${"this"} = 1` is the compile error `$this = 1` is
/// (php8.5's output).
#[test]
fn braced_literal_variable_names_are_plain_variables() {
    assert_eq!(
        run(r#####"<?php
function f() { ${"x y"} = 1; $q = 2; ${''} = 3; ${'z'} = 4; ${"q"}++; var_dump(get_defined_vars()); }
f();
$a = 1; ${"zz"} = 2; $b = 3; ${'12'} = 4;
var_dump(array_slice(array_keys(get_defined_vars()), -4));
class A { function m() { return ${"this"} instanceof A; } } var_dump((new A)->m());
$g = function () { $k = ${"k"} ?? 'unset'; return $k; }; var_dump($g());
"#####),
        r#####"array(4) {
  ["x y"]=>
  int(1)
  ["q"]=>
  int(3)
  [""]=>
  int(3)
  ["z"]=>
  int(4)
}
array(4) {
  [0]=>
  string(1) "a"
  [1]=>
  string(2) "zz"
  [2]=>
  string(1) "b"
  [3]=>
  string(2) "12"
}
bool(true)
string(5) "unset"
"#####
    );
    assert_eq!(
        run(r#####"<?php
echo "never\n";
function g() { ${"this"} = 1; }
"#####),
        r#####"
Fatal error: Cannot re-assign $this in Standard input code on line 3
Stack trace:
#0 {main}
"#####
    );
}

/// `getTraceAsString()` and `debug_print_backtrace()` write the names in a
/// trace as their bytes (a function named with byte 0xE9 stays 0xE9, not
/// U+FFFD), with every argument kind, named arguments, the parameter length
/// limit read from `zend.exception_string_param_max_len` (php8.5's output).
#[test]
fn trace_strings_keep_the_bytes_of_names_and_match_php() {
    assert_eq!(
        run(r#####"<?php
enum Suit { case Hearts; }
class K { function m($a, ...$r) { return new Exception("x"); } static function s($x) { return (new K)->m($x, 1.0, 2.5e30, NAN, null, true, [1], Suit::Hearts, fopen("php://memory","r"), "0123456789abcdefghij", "a\nb\\c\xff", new ArrayObject([])); } }
eval("function f\xe9t(\$v) { return K::s(\$v); }");
$e = ("f\xe9t")("long string here ok");
echo addcslashes($e->getTraceAsString(), "\x80..\xff"), "\n---\n";
function named(int $a, string $b) { return new LogicException("n"); }
echo named(b: "bee", a: 3)->getTraceAsString(), "\n---\n";
class MyE extends Exception { }
echo strlen((string) new MyE("m")), "\n";
ini_set("zend.exception_string_param_max_len", "3");
function g($s) { return new Exception; } echo g("abcdef")->getTraceAsString(), "\n";
debug_print_backtrace();
function dpb() { debug_print_backtrace(); } dpb("q\xfe");
"#####),
        r#####"#0 Standard input code(3): K->m('long string her...', 1.0, 2.5E+30, NAN, NULL, true, Array, Suit::Hearts, Resource id #5, '0123456789abcde...', 'a\nb\\c\xFF', Object(ArrayObject))
#1 Standard input code(4) : eval()'d code(1): K::s('long string her...')
#2 Standard input code(5): f\351t('long string her...')
#3 {main}
---
#0 Standard input code(8): named(3, 'bee')
#1 {main}
---
55
#0 Standard input code(12): g('abc...')
#1 {main}
#0 Standard input code(14): dpb('q\xFE')
"#####
    );
}

/// An undefined variable assigned to or unset in a dimension whose warning
/// handler throws: the assignment goes on with `null` (into an array, an
/// `ArrayAccess` object, a `null` variable), an object without array access
/// chains its "Cannot use object" error to the handler's exception, and a
/// scalar container is refused before the value is read (php8.5's output).
#[test]
fn dimension_writes_go_on_after_a_throwing_undefined_variable_warning() {
    assert_eq!(
        run(r#####"<?php
set_error_handler(function ($no, $msg) { throw new Exception("h: $msg"); });
function show($t) { echo get_class($t), ': ', $t->getMessage(), ' / prev: ', $t->getPrevious() ? $t->getPrevious()->getMessage() : 'none', "\n"; }
function f() {
  $a = []; try { $a[1] = $undef; } catch (Throwable $t) { show($t); } var_dump($a);
  $a = []; try { $a[] = $undef; } catch (Throwable $t) { show($t); } var_dump($a);
  $o = new ArrayObject([]); try { $o[1] = $undef; } catch (Throwable $t) { show($t); } var_dump(count($o));
  $o = new ArrayObject([]); try { $o[] = $undef; } catch (Throwable $t) { show($t); } var_dump(count($o));
  $o = new ArrayObject([1]); try { unset($o[$undef]); } catch (Throwable $t) { show($t); } var_dump(count($o));
  $s = new stdClass; try { $r = ($s[1] = $undef); } catch (Throwable $t) { show($t); }
  $s = new stdClass; try { $s[] = $undef; } catch (Throwable $t) { show($t); }
  $s = new stdClass; try { unset($s[$undef]); } catch (Throwable $t) { show($t); }
  $n = null; try { $n[1] = $undef; } catch (Throwable $t) { show($t); } var_dump($n);
  $i = 5; try { $i[1] = $undef; } catch (Throwable $t) { show($t); } var_dump($i);
}
f();
$i = 5; try { $i[1] = $undef; } catch (Error $e) { echo $e->getMessage(), "\n"; } $i = 5; try { $i[] = $undef; } catch (Error $e) { echo $e->getMessage(), "\n"; }
"#####),
        r#####"Exception: h: Undefined variable $undef / prev: none
array(1) {
  [1]=>
  NULL
}
Exception: h: Undefined variable $undef / prev: none
array(1) {
  [0]=>
  NULL
}
Exception: h: Undefined variable $undef / prev: none
int(1)
Exception: h: Undefined variable $undef / prev: none
int(1)
Exception: h: Undefined variable $undef / prev: none
int(1)
Error: Cannot use object of type stdClass as array / prev: h: Undefined variable $undef
Error: Cannot use object of type stdClass as array / prev: h: Undefined variable $undef
Error: Cannot use object of type stdClass as array / prev: h: Undefined variable $undef
Exception: h: Undefined variable $undef / prev: none
array(1) {
  [1]=>
  NULL
}
Error: Cannot use a scalar value as an array / prev: none
int(5)
Cannot use a scalar value as an array
Cannot use a scalar value as an array
"#####
    );
}

/// `$a[$a] = v`, `$a[$a][] = v` and `$a[$a] op= v`: C makes an undefined,
/// `null` or `false` container an array before it reads the offset (an
/// undefined one warned about first for `op=`), so the offset is that array
/// (php8.5's output).
#[test]
fn a_container_used_as_its_own_offset_is_an_array_first() {
    assert_eq!(
        run(r#####"<?php
function f() { $a = null; try { $a[$a] = 1; } catch (Error $e) { echo get_class($e), ": ", $e->getMessage(), "\n"; } var_dump($a); $b = false; try { $b[$b] = 1; } catch (Error $e) { echo $e->getMessage(), "\n"; } var_dump($b); try { $c[$c][] = 1; } catch (Error $e) { echo $e->getMessage(), "\n"; } var_dump($c); $r = &$d; try { $d[$d] = 2; } catch (Error $e) { echo $e->getMessage(), "\n"; } var_dump($d); }
f();
function t2($f) { try { $f(); } catch (Throwable $e) { echo get_class($e), ": ", $e->getMessage(), "\n"; } }
t2(function () { $a[$a] .= "x"; var_dump($a); });
t2(function () { $a = null; $a[$a] += 1; var_dump($a); });
t2(function () { $a[$a][$a] = 1; var_dump($a); });
t2(function () { $a = null; $a[$a][] = 1; var_dump($a); });
t2(function () { var_dump(isset($a[$a]), $a[$a] ?? "d"); });
t2(function () { $a = []; $a[$a] = 1; });
t2(function () { $a = "s"; $a[$a] = "q"; var_dump($a); });
"#####),
        r#####"TypeError: Cannot access offset of type array on array
array(0) {
}

Deprecated: Automatic conversion of false to array is deprecated in Standard input code on line 2
Cannot access offset of type array on array
array(0) {
}
Cannot access offset of type array on array
array(0) {
}
Cannot access offset of type array on array
array(0) {
}

Warning: Undefined variable $a in Standard input code on line 5
TypeError: Cannot access offset of type array on array
TypeError: Cannot access offset of type array on array
TypeError: Cannot access offset of type array on array
TypeError: Cannot access offset of type array on array

Warning: Undefined variable $a in Standard input code on line 9

Warning: Undefined variable $a in Standard input code on line 9
bool(false)
string(1) "d"
TypeError: Cannot access offset of type array on array
TypeError: Cannot access offset of type string on string
"#####
    );
}

/// Class-typed parameters, return values and properties (a union, an
/// alias, an intersection, a DNF type, `self` in a trait used by two
/// classes) given objects of several classes in turn: each check answers as
/// php8.5 does whatever class the type took before (the types remember the
/// classes they last accepted).
#[test]
fn class_types_given_objects_of_several_classes_in_turn_match_php() {
    assert_eq!(
        run(r#####"<?php
interface I {} interface J {} class A implements I {} class B extends A implements J {} class C {}
class_alias('C', 'CA');
function r(I $x): I { return $x; } function rc(CA $x): CA { return $x; } function ij(I&J $x): I&J { return $x; }
class P { public I $p; public ?CA $q = null; public (I&J)|C $u; }
trait T { function me(self $x): self { return $x; } }
class U1 { use T; } class U2 { use T; }
$p = new P;
foreach ([new A, new B, new C, new A, new C, new B] as $o) {
  foreach (['r', 'rc', 'ij'] as $f) {
    try { $f($o); echo "$f ok "; } catch (TypeError $e) { echo "$f no "; }
  }
  try { $p->p = $o; echo "p ok "; } catch (TypeError $e) { echo "p no "; }
  try { $p->q = $o; echo "q ok "; } catch (TypeError $e) { echo "q no "; }
  try { $p->u = $o; echo "u ok\n"; } catch (TypeError $e) { echo "u no\n"; }
}
$u1 = new U1; $u2 = new U2;
foreach ([[$u1, $u1], [$u1, $u2], [$u2, $u2], [$u2, $u1]] as [$a, $b]) {
  try { $a->me($b); echo "me ok\n"; } catch (TypeError $e) { echo $e->getMessage(), "\n"; }
}
function ret(): I { return new C; }
try { ret(); } catch (TypeError $e) { echo $e->getMessage(), "\n"; }
"#####),
        r#####"r ok rc no ij no p ok q no u no
r ok rc no ij ok p ok q no u ok
r no rc ok ij no p no q ok u ok
r ok rc no ij no p ok q no u no
r no rc ok ij no p no q ok u ok
r ok rc no ij ok p ok q no u ok
me ok
U1::me(): Argument #1 ($x) must be of type U1, U2 given, called in Standard input code on line 19
me ok
U2::me(): Argument #1 ($x) must be of type U2, U1 given, called in Standard input code on line 19
ret(): Return value must be of type I, C returned
"#####
    );
}

/// Property sites that see objects of several classes in turn (a parent's
/// method on subclasses, private properties shadowed in a subclass), the
/// same closure rebound to different scopes on one object, and `eval()`'d
/// closures naming different properties made and freed in turn (a new
/// run-time cache may take a freed one's address): each access resolves as
/// php8.5 does.
#[test]
fn property_sites_seeing_several_classes_and_scopes_match_php() {
    assert_eq!(
        run(r#####"<?php
class A { private $p = 'A'; protected $q = 'qA'; public int $n = 0; public readonly int $r;
  function get() { return $this->p . $this->q; } function put($v) { $this->p = $v; $this->q = $v; $this->n++; }
  function initR($v) { $this->r = $v; } }
class B extends A { private $p = 'B'; function getB() { return $this->p; } }
class C extends A { protected $q = 'qC'; public $extra; }
class D extends B {}
$objs = [new A, new B, new C, new D, new B, new A, new C];
foreach ($objs as $i => $o) { $o->put("v$i"); echo get_class($o), ' ', $o->get(), ' ', $o->n, "\n"; }
foreach ($objs as $i => $o) { if ($o instanceof B) echo $o->getB(), "\n"; }
$f = function () { return $this->p; };
$b = new B;
for ($i = 0; $i < 3; $i++) { echo Closure::bind($f, $b, A::class)(), Closure::bind($f, $b, B::class)(), "\n"; }
$g = function ($v) { $this->p = $v; };
for ($i = 0; $i < 2; $i++) { Closure::bind($g, $b, A::class)("a$i"); Closure::bind($g, $b, B::class)("b$i"); echo $b->get(), $b->getB(), "\n"; }
foreach ([new A, new C, new A] as $o) { $o->initR(1); try { $o->initR(2); } catch (Error $e) { echo $e->getMessage(), "\n"; } }
foreach ([new A, new C, new B, new C] as $o) { try { $o->n = "x"; } catch (TypeError $e) { echo $e->getMessage(), "\n"; } }
class P1 { public $a = 'a1'; public $b = 'b1'; } class P2 extends P1 { public $c = 'c2'; public $a = 'a2'; }
for ($i = 0; $i < 6; $i++) {
  $n = ['a', 'b', 'c'][$i % 3];
  $f = eval("return function () { return \$this->$n ?? '-'; };");
  echo Closure::bind($f, new P1, $i % 2 ? P1::class : P2::class)(), Closure::bind($f, new P2, P2::class)(), Closure::bind($f, new P1, P1::class)(), "\n";
  unset($f);
}
"#####),
        r#####"A v0v0 1
B v1v1 1
C v2v2 1
D v3v3 1
B v4v4 1
A v5v5 1
C v6v6 1
B
B
B
AB
AB
AB
a0qAb0
a1qAb1
Cannot modify readonly property A::$r
Cannot modify readonly property A::$r
Cannot modify readonly property A::$r
Cannot assign string to property A::$n of type int
Cannot assign string to property A::$n of type int
Cannot assign string to property A::$n of type int
Cannot assign string to property A::$n of type int
a1a2a1
b1b1b1
-c2-
a1a2a1
b1b1b1
-c2-
"#####
    );
}

/// `A::$p ?? d` reads the static property for `BP_VAR_IS`
/// (`zend_compile_coalesce`): an undeclared, inaccessible or uninitialized
/// typed one gives the default instead of an error, through a literal,
/// variable or `self`/`static`/`parent` class and a variable name
/// (php8.5's output).
#[test]
fn coalesce_reads_static_properties_quietly() {
    assert_eq!(
        run(r#####"<?php
class A { private static $priv = 7; protected static $prot = 8; public static $pub = 9; public static ?int $typed; private $inst = 1;
  static function inside() { var_dump(self::$priv ?? 0, static::$prot ?? 0, self::$typed ?? 'u'); } }
class B extends A { static function viaParent() { var_dump(parent::$prot ?? 'x', parent::$priv ?? 'y'); } }
var_dump(A::$priv ?? 'd1', A::$prot ?? 'd2', A::$pub ?? 'd3', A::$nope ?? 'd4', A::$typed ?? 'd5', A::$inst ?? 'd6');
$c = 'A'; $n = 'priv';
var_dump($c::$priv ?? 'e1', A::$$n ?? 'e2', $c::$pub ?? 'e3');
A::inside(); B::viaParent();
try { var_dump(Missing::$x ?? 'f'); } catch (Error $e) { echo $e->getMessage(), "\n"; }
A::$pub = null; var_dump(A::$pub ?? 'null-default');
"#####),
        r#####"string(2) "d1"
string(2) "d2"
int(9)
string(2) "d4"
string(2) "d5"
string(2) "d6"
string(2) "e1"
string(2) "e2"
int(9)
int(7)
int(8)
string(1) "u"
int(8)
string(1) "y"
Class "Missing" not found
string(12) "null-default"
"#####
    );
}

/// Method calls whose sites miss their cache: the calling scope's private
/// method before the object's own, the shared cache answering names spelled
/// in another case, and the visibility errors (expected from php8.5).
#[test]
fn method_calls_missing_their_site_cache_find_the_method_php_finds() {
    let out = run(r#####"<?php
class P {
    private function who() { return "P::who"; }
    public function callWho() { return $this->who(); }
    public function callWhoUpper() { return $this->WHO(); }
    private function own() { return "P::own"; }
    public function callOwn() { return $this->own() . "/" . $this->OWN(); }
    protected function prot() { return "P::prot"; }
    public function run($o) { return $o->prot(); }
}
class C extends P {
    public function who() { return "C::who"; }
    protected function prot() { return "C::prot"; }
}
class D extends C {}
class Q { public function who() { return "Q::who"; } }
foreach ([new P, new C, new D, new P, new C] as $o) {
    echo $o->callWho(), " ", $o->callWhoUpper(), " ", $o->callOwn(), " ", $o->run($o), "\n";
}
foreach ([new C, new D, new Q, new C] as $o) {
    echo $o->who(), " ", $o->Who(), "\n";
}
try { (new P)->who(); } catch (Error $e) { echo $e->getMessage(), "\n"; }
try { (new D)->own(); } catch (Error $e) { echo $e->getMessage(), "\n"; }
try { (new D)->prot(); } catch (Error $e) { echo $e->getMessage(), "\n"; }
"#####);
    assert_eq!(
        out,
        r#####"P::who P::who P::own/P::own P::prot
P::who P::who P::own/P::own C::prot
P::who P::who P::own/P::own C::prot
P::who P::who P::own/P::own P::prot
P::who P::who P::own/P::own C::prot
C::who C::who
C::who C::who
Q::who Q::who
C::who C::who
Call to private method P::who() from global scope
Call to private method P::own() from global scope
Call to protected method C::prot() from global scope
"#####
    );
}
