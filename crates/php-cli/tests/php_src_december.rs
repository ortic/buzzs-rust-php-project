// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! What php-src's tests of December 2026 cover, and the cases beside them:
//! each script's output, then its standard error. Expected output:
//! `/usr/bin/php8.5 -n`, except where a case says otherwise.

use std::io::Write;
use std::process::{Command, Stdio};

fn check(src: &str, expected: &str) {
    for hot in ["1000", "1"] {
        let mut p = Command::new(env!("CARGO_BIN_EXE_php"))
            .args(["-n", "-d", "memory_limit=1G"])
            .env("BUZZS_JIT_HOT", hot)
            .env("LC_ALL", "C.UTF-8")
            .env_remove("LANGUAGE")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("run php");
        let mut stdin = p.stdin.take().expect("stdin");
        stdin.write_all(src.as_bytes()).expect("write the script");
        drop(stdin);
        let out = p.wait_with_output().expect("wait for php");
        let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&out.stderr));
        assert_eq!(text, expected, "BUZZS_JIT_HOT={hot}");
    }
}

#[test]
fn asgdim() {
    check(
        r##"<?php
function run($h, $dims) {
  set_error_handler($h);
  foreach ([false, null, [], [1], "abc", 5] as $c) foreach ($dims as $d) {
    try { $x = $c; $r = ($x[$d] = $undef); echo json_encode([$r, $x]), "\n"; } catch (Throwable $e) { do echo get_class($e), ": ", $e->getMessage(), "\n"; while ($e = $e->getPrevious()); echo json_encode($x), "\n"; }
  }
}
run(function($_, $m) { echo "[$m]\n"; }, [0, "k", "1", "1.5", 1.5, null, [], new stdClass]);
run(function($_, $m) { throw new Exception($m); }, [0, "k", 1.5]);
"##,
        r##"[Automatic conversion of false to array is deprecated]
[Undefined variable $undef]
[null,[null]]
[Automatic conversion of false to array is deprecated]
[Undefined variable $undef]
[null,{"k":null}]
[Automatic conversion of false to array is deprecated]
[Undefined variable $undef]
[null,{"1":null}]
[Automatic conversion of false to array is deprecated]
[Undefined variable $undef]
[null,{"1.5":null}]
[Automatic conversion of false to array is deprecated]
[Implicit conversion from float 1.5 to int loses precision]
[Undefined variable $undef]
[null,{"1":null}]
[Automatic conversion of false to array is deprecated]
[Using null as an array offset is deprecated, use an empty string instead]
[Undefined variable $undef]
[null,{"":null}]
[Automatic conversion of false to array is deprecated]
TypeError: Cannot access offset of type array on array
[]
[Automatic conversion of false to array is deprecated]
TypeError: Cannot access offset of type stdClass on array
[]
[Undefined variable $undef]
[null,[null]]
[Undefined variable $undef]
[null,{"k":null}]
[Undefined variable $undef]
[null,{"1":null}]
[Undefined variable $undef]
[null,{"1.5":null}]
[Implicit conversion from float 1.5 to int loses precision]
[Undefined variable $undef]
[null,{"1":null}]
[Using null as an array offset is deprecated, use an empty string instead]
[Undefined variable $undef]
[null,{"":null}]
TypeError: Cannot access offset of type array on array
[]
TypeError: Cannot access offset of type stdClass on array
[]
[Undefined variable $undef]
[null,[null]]
[Undefined variable $undef]
[null,{"k":null}]
[Undefined variable $undef]
[null,{"1":null}]
[Undefined variable $undef]
[null,{"1.5":null}]
[Implicit conversion from float 1.5 to int loses precision]
[Undefined variable $undef]
[null,{"1":null}]
[Using null as an array offset is deprecated, use an empty string instead]
[Undefined variable $undef]
[null,{"":null}]
TypeError: Cannot access offset of type array on array
[]
TypeError: Cannot access offset of type stdClass on array
[]
[Undefined variable $undef]
[null,[null]]
[Undefined variable $undef]
[null,{"0":1,"k":null}]
[Undefined variable $undef]
[null,[1,null]]
[Undefined variable $undef]
[null,{"0":1,"1.5":null}]
[Implicit conversion from float 1.5 to int loses precision]
[Undefined variable $undef]
[null,[1,null]]
[Using null as an array offset is deprecated, use an empty string instead]
[Undefined variable $undef]
[null,{"0":1,"":null}]
TypeError: Cannot access offset of type array on array
[1]
TypeError: Cannot access offset of type stdClass on array
[1]
[Undefined variable $undef]
Error: Cannot assign an empty string to a string offset
"abc"
TypeError: Cannot access offset of type string on string
"abc"
[Undefined variable $undef]
Error: Cannot assign an empty string to a string offset
"abc"
TypeError: Cannot access offset of type string on string
"abc"
[String offset cast occurred]
[Undefined variable $undef]
Error: Cannot assign an empty string to a string offset
"abc"
[String offset cast occurred]
[Undefined variable $undef]
Error: Cannot assign an empty string to a string offset
"abc"
TypeError: Cannot access offset of type array on string
"abc"
TypeError: Cannot access offset of type stdClass on string
"abc"
Error: Cannot use a scalar value as an array
5
Error: Cannot use a scalar value as an array
5
Error: Cannot use a scalar value as an array
5
Error: Cannot use a scalar value as an array
5
Error: Cannot use a scalar value as an array
5
Error: Cannot use a scalar value as an array
5
Error: Cannot use a scalar value as an array
5
Error: Cannot use a scalar value as an array
5
Exception: Automatic conversion of false to array is deprecated
[null]
Exception: Automatic conversion of false to array is deprecated
{"k":null}
Exception: Automatic conversion of false to array is deprecated
[]
Exception: Undefined variable $undef
[null]
Exception: Undefined variable $undef
{"k":null}
Exception: Implicit conversion from float 1.5 to int loses precision
[]
Exception: Undefined variable $undef
[null]
Exception: Undefined variable $undef
{"k":null}
Exception: Implicit conversion from float 1.5 to int loses precision
[]
Exception: Undefined variable $undef
[null]
Exception: Undefined variable $undef
{"0":1,"k":null}
Exception: Implicit conversion from float 1.5 to int loses precision
[1]
Error: Cannot assign an empty string to a string offset
Exception: Undefined variable $undef
"abc"
TypeError: Cannot access offset of type string on string
"abc"
Exception: String offset cast occurred
"abc"
Error: Cannot use a scalar value as an array
5
Error: Cannot use a scalar value as an array
5
Error: Cannot use a scalar value as an array
5
"##,
    );
}

// Expected: php-src master (GH-25756); 8.5 passes and yields the reference itself.
#[test]
fn assign_ref_value() {
    check(
        r##"<?php
class X { public static $p; public $q; public static $arr = [1, 2]; }
function a() { $b = 1; return X::$p = &$b; }
function b($o) { $b = 5; $r = ($o->q = &$b); $r++; var_dump($o->q, $r); }
function c() { $b = [1]; foreach ([1] as $_) { $x = [$c = &$b, $d[0] = &$b]; } $x[0][] = 2; $x[1][] = 3; var_dump($x, $b); }
var_dump(a()); b(new X); c();
for ($i = 0; $i < 2; $i = &$n) { $n = $i + 1; unset($i); $i = $n; }
if ($z = &$i) echo "t\n";
function &gen() { $v = 1; yield $w = &$v; }
foreach (gen() as &$q) var_dump($q);
function by(&$x) { $x++; }
$k = 1; by($m = &$k); var_dump($k);
echo ($k = &$i) . "\n";
"##,
        r##"int(1)
int(5)
int(6)
array(2) {
  [0]=>
  array(2) {
    [0]=>
    int(1)
    [1]=>
    int(2)
  }
  [1]=>
  array(2) {
    [0]=>
    int(1)
    [1]=>
    int(3)
  }
}
array(1) {
  [0]=>
  int(1)
}
t

Notice: Only variable references should be yielded by reference in Standard input code on line 9
int(1)

Fatal error: Uncaught Error: by(): Argument #1 ($x) could not be passed by reference in Standard input code:12
Stack trace:
#0 {main}
  thrown in Standard input code on line 12
"##,
    );
}

#[test]
fn callback_exits() {
    check(
        r##"<?php
ob_start(function ($b) { if (strlen($b) > 1) exit("bye"); return ""; }, 1);
$r = $undef . "x"; file_put_contents("php://stderr", "not reached?\n");
"##,
        r##"
Warning: Undefined variable $undef in Standard input code on line 3
bye"##,
    );
}

#[test]
fn callback_oom() {
    check(
        r##"<?php ini_set("memory_limit","16M");
$o = new stdClass;
ob_start(function ($buffer) use (&$storage) {
    str_repeat("x", 99999999);
    return '';
}, 1);
while ($o < 10);
?>
"##,
        r##"
Notice: Object of class stdClass could not be converted to int in Standard input code on line 7

Fatal error: Allowed memory size of 16777216 bytes exhausted (tried to allocate 100003840 bytes) in Standard input code on line 4
Stack trace:
#0 Standard input code(4): str_repeat('x', 99999999)
#1 {main}
"##,
    );
}

#[test]
fn callback_throws() {
    check(
        r##"<?php
ob_start(function ($b) { static $n = 0; if (++$n == 1) throw new Exception("cb"); return "[$b]"; }, 1);
try { $r = $undef . "x"; file_put_contents("php://stderr", "not reached?\n"); } catch (Exception $e) { fwrite(STDERR, "caught " . $e->getMessage() . "\n"); }
ob_end_clean();
var_dump(isset($r));
"##,
        r##"
Warning: Undefined variable $undef in Standard input code on line 3
bool(false)
caught cb
"##,
    );
}

// Expected: the line is the concatenation's; 8.5 gives the function's first (php-src's oom_stale_opline_001 allows both).
#[test]
fn concat_oom() {
    check(
        r##"<?php ini_set("memory_limit", "8M");
function f($a, $b) {
    $x = 1;
    return $a . $b;
}
$a = str_repeat('a', 3 * 1024 * 1024);
$a2 = str_repeat('a', 2 * 1024 * 1024);

$r = max(0, 0, f($a, $a2));
"##,
        r##"
Fatal error: Allowed memory size of 8388608 bytes exhausted (tried to allocate 5246976 bytes) in Standard input code on line 4
Stack trace:
#0 Standard input code(9): max(0, 0, 'aaaaaaaaaaaaaaa...')
#1 {main}
"##,
    );
}

// Expected: php-src master (8.5 does not refuse the pipe).
#[test]
fn dynamic_calls() {
    check(
        r##"<?php
namespace N;
function t() {
    $a = 1; $b = 2;
    foreach (['compact', 'extract', 'func_get_args', 'get_defined_vars'] as $f) {
        try { var_dump($f(...[[]])); } catch (\Error $e) { echo $e->getMessage(), "\n"; }
    }
    try { var_dump(['a'] |> 'compact'); } catch (\Error $e) { echo $e->getMessage(), "\n"; }
    try { var_dump(('comp' . 'act')('a')); } catch (\Error $e) { echo $e->getMessage(), "\n"; }
    try { var_dump(array_map('strlen', "x" . \strlen("abc"))); } catch (\Error $e) { echo $e->getMessage(), "\n"; }
}
t();
"##,
        r##"Cannot call compact() dynamically
Cannot call extract() dynamically
func_get_args() expects exactly 0 arguments, 1 given
get_defined_vars() expects exactly 0 arguments, 1 given
Cannot call compact() dynamically
array(1) {
  ["a"]=>
  int(1)
}
array_map(): Argument #2 ($array) must be of type array, string given
"##,
    );
}

// Expected: as `concat_oom` (oom_stale_opline_002).
#[test]
fn hard_limit() {
    check(
        r##"<?php ini_set("memory_limit", "32M");
function f($a) {
    return $a . $a;
}
$a = str_repeat('a', 24 * 1024 * 1024);

f($a);
"##,
        r##"Hard memory limit of 67108864 bytes exhausted (tried to allocate 50335744 bytes) in Standard input code on line 3
"##,
    );
}

// Expected: php-src master (8.5 lets `SEEK_CUR` go before the start and warns about `declare(encoding=)`).
#[test]
fn misc() {
    check(
        r##"<?php
declare(encoding='UTF-8');
$h = fopen('php://memory', 'w+'); fwrite($h, "abcdef"); rewind($h);
var_dump(fseek($h, -1, SEEK_CUR), ftell($h), fread($h, 2), fseek($h, -5, SEEK_CUR), ftell($h), fseek($h, -1, SEEK_CUR), ftell($h));
foreach (\PhpToken::tokenize("<?php\n__halt_compiler()\n?>\ndata\nmore") as $k) echo $k->line, ' ', $k->getTokenName(), "\n";
try { eval('?>x<?php $a = ?>y'); } catch (ParseError $e) { echo $e->getMessage(), "\n"; }
try { eval('class ?>y'); } catch (ParseError $e) { echo $e->getMessage(), "\n"; }
"##,
        r##"int(-1)
int(0)
string(2) "ab"
int(-1)
int(2)
int(0)
int(1)
1 T_OPEN_TAG
2 T_HALT_COMPILER
2 (
2 )
2 T_WHITESPACE
3 T_CLOSE_TAG
4 T_INLINE_HTML
syntax error, unexpected token ";"
syntax error, unexpected token ";", expecting identifier
"##,
    );
}

// Expected: php-src master names the parameter that differs only in case; 8.5 does not.
#[test]
fn named_hint() {
    check(
        r##"<?php
function f($fooBar, $x = 1) {}
class C { function m(int $value) {} static function s($name) {} function __construct($size = 0) {} }
foreach ([fn() => f(foobar: 1), fn() => f(1, X: 2), fn() => f(1, zz: 2), fn() => (new C)->m(Value: 1), fn() => C::s(NAME: 1), fn() => new C(Size: 1),
    fn() => strlen(String: "x"), fn() => call_user_func('f', foobar: 1), fn() => call_user_func_array('f', ['FOOBAR' => 1])] as $c)
    try { $c(); } catch (Error $e) { echo $e->getMessage(), "\n"; }
"##,
        r##"Unknown named parameter $foobar, the parameter $fooBar differs only in case
Unknown named parameter $X, the parameter $x differs only in case
Unknown named parameter $zz
Unknown named parameter $Value, the parameter $value differs only in case
Unknown named parameter $NAME, the parameter $name differs only in case
Unknown named parameter $Size, the parameter $size differs only in case
Unknown named parameter $String, the parameter $string differs only in case
Unknown named parameter $foobar, the parameter $fooBar differs only in case
Unknown named parameter $FOOBAR, the parameter $fooBar differs only in case
"##,
    );
}

#[test]
fn ref_this() {
    check(
        r##"<?php
class K { public $p = ['k' => 'v']; public $q = 1;
 function &self() { return $this; }
 function &selft(): static { return $this; }
 function &named($n) { return $$n; }
 function &gen() { yield $this; }
 function &expr() { return ($this); }
 function &thisp() { return $this->q; }
 function &fin() { try { return $this; } finally { echo "f "; } }
}
function &vv($n) { $a = [1]; $r = 'z'; return $$n; }
function &globg() { return $GLOBALS['g']; }
function &clo() { static $s = 1; return $s; }
$g = 5; $o = new K;
for ($i = 0; $i < 3; $i++) {
 var_dump($o->self() === $o, $o->selft() === $o, $o->expr() === $o, $o->fin() === $o);
 $r = &$o->self(); $r = 5; var_dump($o instanceof K, $r); unset($r);
 $r = &$o->self()->p; $r['k'] .= 'w'; unset($r); echo $o->self()->p['k'], "\n";
 var_dump(vv('a'), vv('r'), vv('undef')); $x = &vv('r'); $x = 1; var_dump($x);
 var_dump($o->named('n')); try { var_dump($o->named('this') === $o); } catch (Error $e) { echo $e->getMessage(), "\n"; }
 foreach ($o->gen() as $v) var_dump($v === $o);
 $t = &$o->thisp(); $t++; echo $o->q, "\n"; $h = &globg(); $h++; echo $g, "\n";
 $f = function &() { return $this; }; $f = Closure::bind($f, $o); var_dump($f() === $o);
 $z = &$f(); var_dump($z === $o); unset($z);
}
function &no() { return $this; }
try { no(); } catch (Error $e) { echo $e->getMessage(), "\n"; }
"##,
        r##"f bool(true)
bool(true)
bool(true)
bool(true)
bool(true)
int(5)
vw
array(1) {
  [0]=>
  int(1)
}
string(1) "z"
NULL
int(1)
string(1) "n"
Cannot re-assign $this
bool(true)
2
6
bool(true)
bool(true)
f bool(true)
bool(true)
bool(true)
bool(true)
bool(true)
int(5)
vww
array(1) {
  [0]=>
  int(1)
}
string(1) "z"
NULL
int(1)
string(1) "n"
Cannot re-assign $this
bool(true)
3
7
bool(true)
bool(true)
f bool(true)
bool(true)
bool(true)
bool(true)
bool(true)
int(5)
vwww
array(1) {
  [0]=>
  int(1)
}
string(1) "z"
NULL
int(1)
string(1) "n"
Cannot re-assign $this
bool(true)
4
8
bool(true)
bool(true)
Using $this when not in object context
"##,
    );
}

// Expected: php-src master (GHSA-8w5p).
#[test]
fn sh_esc() {
    check(
        r##"<?php
foreach (["a'b", "é'x", "\xff'x", "\xc3", "\xc3'", "日本 語;ls", "a\\b\"c", "\xe6\x97;x", "#&;`|*?~<>^()[]{}$\\,\x0A\xFF'\""] as $s) echo bin2hex(escapeshellarg($s)), ' ', bin2hex(escapeshellcmd($s)), "\n";
"##,
        r##"2761275c27276227 615c2762
27c3a9275c27277827 c3a927275c2778
27275c27277827 5c2778
2727 
27275c272727 5c27
27e697a5e69cac20e8aa9e3b6c7327 e697a5e69cac20e8aa9e27275c3b6c73
27615c62226327 615c5c625c2263
273b7827 5c3b78
2723263b607c2a3f7e3c3e5e28295b5d7b7d245c2c0a275c27272227 5c235c265c3b5c605c7c5c2a5c3f5c7e5c3c5c3e5c5e5c285c295c5b5c5d5c7b5c7d5c245c5c2c5c0a5c275c22
"##,
    );
}
