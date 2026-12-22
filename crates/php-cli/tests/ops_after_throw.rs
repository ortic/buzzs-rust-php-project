// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! Handlers that go on while an exception is pending (C looks at
//! `EG(exception)` when the op is done), and the references a call holds.
//! Expected output: `/usr/bin/php8.5 -n`.

use std::io::Write;
use std::process::{Command, Stdio};

/// Runs `src` with our `php -n`, with the JIT's default threshold and with
/// every loop compiled at once.
fn assert_output(src: &str, expected: &str) {
    for hot in ["1000", "1"] {
        let mut child = Command::new(env!("CARGO_BIN_EXE_php"))
            .arg("-n")
            .env("BUZZS_JIT_HOT", hot)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("php runs");
        child
            .stdin
            .take()
            .expect("stdin")
            .write_all(src.as_bytes())
            .expect("write");
        let out = child.wait_with_output().expect("php ends");
        assert_eq!(String::from_utf8_lossy(&out.stdout), expected, "hot {hot}");
    }
}

/// `$o->undef++` and the like with an error handler that throws: the property
/// is added and changed, and the exception is thrown (it was lost).
#[test]
fn incdec_and_compound_property_writes_go_on_after_a_throw() {
    assert_output(
        r##"<?php
$o = new stdClass; $o->n++; $o->m--; ++$o->k; var_dump($o);
set_error_handler(function($n,$m){ echo "h:$m\n"; });
$o = new stdClass; $o->n++; $o->m--; ++$o->k; var_dump($o);
try { $o->z .= 'x'; $o->n2++; } catch (Exception $e) {}
set_error_handler(function($n,$m){ echo "h:$m\n"; throw new Exception($m); });
$o = new stdClass;
foreach (['a','b'] as $_) {
try { $o->n++; } catch (Exception $e) { echo "caught\n"; }
try { $x = $o->m--; } catch (Exception $e) { echo "caught\n"; }
try { $x = ++$o->k; } catch (Exception $e) { echo "caught\n"; }
try { $o->q .= 'x'; } catch (Exception $e) { echo "caught\n"; }
var_dump($o); }
try { $o->undef .= 'x'; } catch (Exception $e) { echo $e->getMessage(), "\n"; }
try { $o->nn++; } catch (Exception $e) { echo $e->getMessage(), "\n"; }
"##,
        r##"
Warning: Undefined property: stdClass::$n in Standard input code on line 2

Warning: Undefined property: stdClass::$m in Standard input code on line 2

Warning: Decrement on type null has no effect, this will change in the next major version of PHP in Standard input code on line 2

Warning: Undefined property: stdClass::$k in Standard input code on line 2
object(stdClass)#1 (3) {
  ["n"]=>
  int(1)
  ["m"]=>
  NULL
  ["k"]=>
  int(1)
}
h:Undefined property: stdClass::$n
h:Undefined property: stdClass::$m
h:Decrement on type null has no effect, this will change in the next major version of PHP
h:Undefined property: stdClass::$k
object(stdClass)#3 (3) {
  ["n"]=>
  int(1)
  ["m"]=>
  NULL
  ["k"]=>
  int(1)
}
h:Undefined property: stdClass::$z
h:Undefined property: stdClass::$n2
h:Undefined property: stdClass::$n
caught
h:Undefined property: stdClass::$m
caught
h:Undefined property: stdClass::$k
caught
h:Undefined property: stdClass::$q
caught
object(stdClass)#4 (4) {
  ["n"]=>
  int(1)
  ["m"]=>
  NULL
  ["k"]=>
  int(1)
  ["q"]=>
  string(1) "x"
}
h:Decrement on type null has no effect, this will change in the next major version of PHP
caught
object(stdClass)#4 (4) {
  ["n"]=>
  int(2)
  ["m"]=>
  NULL
  ["k"]=>
  int(2)
  ["q"]=>
  string(2) "xx"
}
h:Undefined property: stdClass::$undef
Undefined property: stdClass::$undef
h:Undefined property: stdClass::$nn
Undefined property: stdClass::$nn
"##,
    );
}

/// `$undef[k] op= v` with an error handler that throws at the undefined
/// variable: the array is made first (`ZEND_ASSIGN_DIM_OP`).
#[test]
fn compound_element_writes_go_on_after_a_throw() {
    assert_output(
        r##"<?php
set_error_handler(function (int $n, string $m) { echo "$m\n"; if ($m[0] === 'U') throw new Exception("h"); });
function t($f) { try { $f(); } catch (Throwable $e) { do { echo get_class($e), ':', $e->getMessage(), "\n"; } while ($e = $e->getPrevious()); } }
t(function () { try { $y[[]] .= 'a'; } finally { var_dump($y); } });
t(function () { try { $y[1] .= 'a'; } finally { var_dump($y); } });
t(function () { try { $y[] .= 'a'; } finally { var_dump($y); } });
t(function () { try { $y['a'] += 2; } finally { var_dump($y); } });
t(function () { $k = []; try { $y[$k] += 2; } finally { var_dump($y); } });
t(function () { $k = 1.5; try { $y[$k] += 2; } finally { var_dump($y); } });
t(function () { try { $y[$u] += 2; } finally { var_dump($y); } });
t(function () { $y = null; try { $y[$u] += 2; } finally { var_dump($y); } });
t(function () { $y = null; try { $y[[]] += 2; } finally { var_dump($y); } });
t(function () { $y = []; try { $y[$u] += 2; } finally { var_dump($y); } });
t(function () { $y = []; try { $y['k'] += $u; } finally { var_dump($y); } });
t(function () { $y = ['k'=>1]; try { $y['k'] += $u; } finally { var_dump($y); } });
t(function () { try { $y['k'] ??= $u; } finally { var_dump($y); } });
t(function () { try { $y['k']++; } finally { var_dump($y); } });
t(function () { try { $y['k']['l'] .= 'a'; } finally { var_dump($y); } });
"##,
        r##"Undefined variable $y
array(0) {
}
TypeError:Cannot access offset of type array on array
Exception:h
Undefined variable $y
array(0) {
}
Exception:h
Undefined variable $y
array(1) {
  [0]=>
  string(1) "a"
}
Exception:h
Undefined variable $y
array(0) {
}
Exception:h
Undefined variable $y
array(0) {
}
TypeError:Cannot access offset of type array on array
Exception:h
Undefined variable $y
array(0) {
}
Exception:h
Undefined variable $y
array(0) {
}
Exception:h
Undefined variable $u
array(0) {
}
Exception:h
array(0) {
}
TypeError:Cannot access offset of type array on array
Undefined variable $u
array(0) {
}
Exception:h
Undefined array key "k"
array(0) {
}
Exception:h
Undefined variable $u
array(1) {
  ["k"]=>
  int(1)
}
Exception:h
Undefined variable $u
array(1) {
  ["k"]=>
  NULL
}
Exception:h
Undefined variable $y
array(0) {
}
Exception:h
Undefined variable $y
array(0) {
}
Exception:h
"##,
    );
}

/// Every read-modify-write of something undefined, `false` or a missing
/// property, with an error handler that throws.
#[test]
fn read_modify_writes_go_on_after_a_throw() {
    assert_output(
        r##"<?php
set_error_handler(function (int $n, string $m) { echo "$m\n"; throw new Exception("h"); });
function t($n, $f) { echo "#$n\n"; try { $f(); } catch (Throwable $e) { do { echo get_class($e), ':', $e->getMessage(), "\n"; } while ($e = $e->getPrevious()); } }
#[AllowDynamicProperties] class P { public int $i; public ?int $j = null; }
class Q { public $z = 1; }
t(1, function () { try { $y->p++; } finally { var_dump($y); } });
t(2, function () { try { $r = --$y->p; } finally { var_dump($y, $r); } });
t(3, function () { try { $y->p .= 'x'; } finally { var_dump($y); } });
t(4, function () { $y = false; try { $y['k'] .= 'x'; } finally { var_dump($y); } });
t(5, function () { $y = false; try { $y[] .= 'x'; } finally { var_dump($y); } });
t(6, function () { $y = false; try { $y[[]] .= 'x'; } finally { var_dump($y); } });
t(7, function () { $y = false; try { $y[$u] .= 'x'; } finally { var_dump($y); } });
t(8, function () { $y = false; try { $y['k']++; } finally { var_dump($y); } });
t(9, function () { $y = false; try { $y['k'] = 1; } finally { var_dump($y); } });
t(10, function () { $o = new P; try { $o->i++; } finally { var_dump($o); } });
t(11, function () { $o = new P; try { $o->j--; } finally { var_dump($o); } });
t(12, function () { $o = new Q; try { $o->w++; } finally { var_dump($o); } });
t(13, function () { $o = new Q; try { $o->w--; } finally { var_dump($o); } });
t(14, function () { $o = new Q; try { $r = $o->w++; } finally { var_dump($o, $r); } });
t(15, function () { $o = new Q; try { $o->w .= 'a'; } finally { var_dump($o); } });
t(16, function () { $o = new Q; $n = 'w'; try { ++$o->$n; } finally { var_dump($o); } });
t(17, function () { $o = new stdClass; $n = 'w'; try { $o->$n++; } finally { var_dump($o); } });
t(18, function () { $o = new stdClass; try { $o->a['x']++; } finally { var_dump($o); } });
t(19, function () { $o = new stdClass; try { $o->a->b++; } finally { var_dump($o); } });
t(20, function () { try { $y[] .= $u; } finally { var_dump($y); } });
t(21, function () { try { $y[] /= 0; } finally { var_dump($y); } });
t(22, function () { try { $y[] += []; } finally { var_dump($y); } });
t(23, function () { try { $r = $y['a'] .= 'b' . rand(1,1); } finally { var_dump($y, $r); } });
t(24, function () { try { $y[1.5] .= 'b'; } finally { var_dump($y); } });
t(25, function () { try { $y[null] .= 'b'; } finally { var_dump($y); } });
t(26, function () { try { $y[new stdClass] .= 'b'; } finally { var_dump($y); } });
t(27, function () { try { $y[$y] .= 'b'; } finally { var_dump($y); } });
t(28, function () { $y = null; $r = &$y; try { $y['q'] .= 'b'; } finally { var_dump($y); } });
t(29, function () { try { $y['q'] = $u; } finally { var_dump($y); } });
t(30, function () { try { $y++; } finally { var_dump($y); } });
t(31, function () { try { $y .= 'x'; } finally { var_dump($y); } });
t(32, function () { try { $y .= $u; } finally { var_dump($y); } });
t(33, function () { try { $GLOBALS['nope'] .= 'x'; } finally { var_dump($GLOBALS['nope'] ?? 0); } });
t(34, function () { try { $GLOBALS['nope2']++; } finally { var_dump($GLOBALS['nope2'] ?? 0); } });
t(35, function () { $y = [1]; try { $y['q'] .= 'b'; } finally { var_dump($y); } });
t(36, function () { $y = [1]; try { $y['q']++; } finally { var_dump($y); } });
t(37, function () { $o = new P; try { $o->nn ??= $u; } finally { var_dump($o); } });
"##,
        r##"#1
Undefined variable $y
Undefined variable $y
Exception:h
Error:Attempt to increment/decrement property "p" on null
Exception:h
#2
Undefined variable $y
Undefined variable $y
Exception:h
Error:Attempt to increment/decrement property "p" on null
Exception:h
#3
Undefined variable $y
Undefined variable $y
Exception:h
Error:Attempt to assign property "p" on null
Exception:h
#4
Automatic conversion of false to array is deprecated
array(0) {
}
Exception:h
#5
Automatic conversion of false to array is deprecated
array(1) {
  [0]=>
  string(1) "x"
}
Exception:h
#6
Automatic conversion of false to array is deprecated
array(0) {
}
TypeError:Cannot access offset of type array on array
Exception:h
#7
Automatic conversion of false to array is deprecated
array(0) {
}
Exception:h
#8
Automatic conversion of false to array is deprecated
array(0) {
}
Exception:h
#9
Automatic conversion of false to array is deprecated
array(1) {
  ["k"]=>
  int(1)
}
Exception:h
#10
object(P)#3 (1) {
  ["i"]=>
  uninitialized(int)
  ["j"]=>
  NULL
}
Error:Typed property P::$i must not be accessed before initialization
#11
Decrement on type null has no effect, this will change in the next major version of PHP
object(P)#4 (1) {
  ["i"]=>
  uninitialized(int)
  ["j"]=>
  NULL
}
Exception:h
#12
Creation of dynamic property Q::$w is deprecated
object(Q)#3 (2) {
  ["z"]=>
  int(1)
  ["w"]=>
  int(1)
}
Exception:h
#13
Creation of dynamic property Q::$w is deprecated
object(Q)#4 (2) {
  ["z"]=>
  int(1)
  ["w"]=>
  NULL
}
Exception:h
#14
Creation of dynamic property Q::$w is deprecated
Undefined variable $r
Exception:h
Exception:h
#15
Creation of dynamic property Q::$w is deprecated
object(Q)#4 (2) {
  ["z"]=>
  int(1)
  ["w"]=>
  string(1) "a"
}
Exception:h
#16
Creation of dynamic property Q::$w is deprecated
object(Q)#5 (2) {
  ["z"]=>
  int(1)
  ["w"]=>
  int(1)
}
Exception:h
#17
Undefined property: stdClass::$w
object(stdClass)#4 (1) {
  ["w"]=>
  int(1)
}
Exception:h
#18
Undefined property: stdClass::$a
object(stdClass)#5 (1) {
  ["a"]=>
  NULL
}
Exception:h
#19
Undefined property: stdClass::$a
object(stdClass)#4 (1) {
  ["a"]=>
  NULL
}
Exception:h
#20
Undefined variable $y
array(1) {
  [0]=>
  string(0) ""
}
Exception:h
#21
Undefined variable $y
array(1) {
  [0]=>
  NULL
}
DivisionByZeroError:Division by zero
Exception:h
#22
Undefined variable $y
array(1) {
  [0]=>
  NULL
}
Exception:h
#23
Undefined variable $y
Undefined variable $r
Exception:h
Exception:h
#24
Undefined variable $y
array(0) {
}
Exception:h
#25
Undefined variable $y
array(0) {
}
Exception:h
#26
Undefined variable $y
array(0) {
}
TypeError:Cannot access offset of type stdClass on array
Exception:h
#27
Undefined variable $y
array(0) {
}
TypeError:Cannot access offset of type array on array
Exception:h
#28
Undefined array key "q"
array(0) {
}
Exception:h
#29
Undefined variable $u
array(1) {
  ["q"]=>
  NULL
}
Exception:h
#30
Undefined variable $y
int(1)
Exception:h
#31
Undefined variable $y
string(1) "x"
Exception:h
#32
Undefined variable $u
string(0) ""
Exception:h
#33
Undefined global variable $nope
int(0)
Exception:h
#34
Undefined global variable $nope2
int(0)
Exception:h
#35
Undefined array key "q"
array(1) {
  [0]=>
  int(1)
}
Exception:h
#36
Undefined array key "q"
array(1) {
  [0]=>
  int(1)
}
Exception:h
#37
Undefined variable $u
object(P)#4 (2) {
  ["i"]=>
  uninitialized(int)
  ["j"]=>
  NULL
  ["nn"]=>
  NULL
}
Exception:h
"##,
    );
}

/// `place = $undef` with an error handler that throws: null is assigned.
#[test]
fn assignments_of_an_undefined_variable_go_on_after_a_throw() {
    assert_output(
        r##"<?php
set_error_handler(function (int $n, string $m) { echo "$m\n"; throw new Exception("h"); });
function t($n, $f) { echo "#$n\n"; try { $f(); } catch (Throwable $e) { do { echo get_class($e), ':', $e->getMessage(), "\n"; } while ($e = $e->getPrevious()); } }
class P { public $q = 5; public ?int $j = 3; public int $k = 3; static $s = 4; public readonly int $ro; function __construct() { $this->ro = 1; } }
t(1, function () { try { $y->p = 1; } finally { var_dump($y); } });
t(2, function () { try { $y->p = $u; } finally { var_dump($y); } });
t(3, function () { $o = new stdClass; try { $o->p = $u; } finally { var_dump($o); } });
t(4, function () { $o = new P; try { $o->q = $u; } finally { var_dump($o->q); } });
t(5, function () { $o = new P; try { $o->j = $u; } finally { var_dump($o->j); } });
t(6, function () { $o = new P; try { $o->k = $u; } finally { var_dump($o->k); } });
t(7, function () { $o = new P; try { $o->ro = $u; } finally { var_dump($o->ro); } });
t(8, function () { try { P::$s = $u; } finally { var_dump(P::$s); } });
t(9, function () { $x = 1; try { $x = $u; } finally { var_dump($x); } });
t(10, function () { $x = [1]; try { $x[0] = $u; } finally { var_dump($x); } });
t(11, function () { $x = [1]; try { $x[] = $u; } finally { var_dump($x); } });
t(12, function () { $x = [1]; try { $x[$u] = 2; } finally { var_dump($x); } });
t(13, function () { $x = [1]; $r = &$x; try { $r[0] = $u; } finally { var_dump($x); } });
t(14, function () { $x = 'abc'; try { $x[0] = $u; } finally { var_dump($x); } });
t(15, function () { $o = new stdClass; $n = 'dyn'; try { $o->$n = $u; } finally { var_dump($o); } });
t(16, function () { try { P::$s .= $u; } finally { var_dump(P::$s); } });
t(17, function () { $o = new P; try { $o->q .= $u; } finally { var_dump($o->q); } });
t(18, function () { $o = new P; try { $o->j += $u; } finally { var_dump($o->j); } });
t(19, function () { $o = new stdClass; try { $o->p->q = 1; } finally { var_dump($o); } });
t(20, function () { $o = new stdClass; try { $o->p['q'] = 1; } finally { var_dump($o); } });
t(21, function () { $o = new stdClass; try { $o->p['q'] .= 1; } finally { var_dump($o); } });
t(22, function () { $o = new ArrayObject; try { $o['q'] = $u; } finally { var_dump(count($o)); } });
t(23, function () { $x = 1; $r = &$x; try { $r = $u; } finally { var_dump($x); } });
t(24, function () { $x = ['a' => ['b' => 1]]; try { $x['a']['c'] .= 'z'; } finally { var_dump($x); } });
t(25, function () { $x = ['a' => ['b' => 1]]; try { $x['q']['c'] .= 'z'; } finally { var_dump($x); } });
"##,
        r##"#1
Undefined variable $y
Exception:h
Error:Attempt to assign property "p" on null
#2
Undefined variable $u
Undefined variable $y
Exception:h
Error:Attempt to assign property "p" on null
Exception:h
#3
Undefined variable $u
object(stdClass)#3 (1) {
  ["p"]=>
  NULL
}
Exception:h
#4
Undefined variable $u
NULL
Exception:h
#5
Undefined variable $u
NULL
Exception:h
#6
Undefined variable $u
int(3)
Exception:h
#7
Undefined variable $u
int(1)
Error:Cannot modify readonly property P::$ro
Exception:h
#8
Undefined variable $u
NULL
Exception:h
#9
Undefined variable $u
NULL
Exception:h
#10
Undefined variable $u
array(1) {
  [0]=>
  NULL
}
Exception:h
#11
Undefined variable $u
array(2) {
  [0]=>
  int(1)
  [1]=>
  NULL
}
Exception:h
#12
Undefined variable $u
array(1) {
  [0]=>
  int(1)
}
Exception:h
#13
Undefined variable $u
array(1) {
  [0]=>
  NULL
}
Exception:h
#14
Undefined variable $u
string(3) "abc"
Error:Cannot assign an empty string to a string offset
Exception:h
#15
Undefined variable $u
object(stdClass)#4 (1) {
  ["dyn"]=>
  NULL
}
Exception:h
#16
Undefined variable $u
string(0) ""
Exception:h
#17
Undefined variable $u
string(1) "5"
Exception:h
#18
Undefined variable $u
int(3)
Exception:h
#19
object(stdClass)#5 (1) {
  ["p"]=>
  NULL
}
Error:Attempt to assign property "q" on null
#20
object(stdClass)#4 (1) {
  ["p"]=>
  array(1) {
    ["q"]=>
    int(1)
  }
}
#21
Undefined property: stdClass::$p
object(stdClass)#4 (1) {
  ["p"]=>
  NULL
}
Exception:h
#22
Undefined variable $u
int(1)
Exception:h
#23
Undefined variable $u
NULL
Exception:h
#24
Undefined array key "c"
array(1) {
  ["a"]=>
  array(1) {
    ["b"]=>
    int(1)
  }
}
Exception:h
#25
Undefined array key "q"
array(1) {
  ["a"]=>
  array(1) {
    ["b"]=>
    int(1)
  }
}
Exception:h
"##,
    );
}

/// `zend_assign_to_string_offset` separates the string before the offset is
/// reported: an equal string assigned meanwhile is another one.
#[test]
fn a_string_freed_by_the_offsets_handler_is_not_written() {
    assert_output(
        r##"<?php
set_error_handler(function($code, $msg) {
    echo "Err: $msg\n";
    $GLOBALS['a'] = null;
});
$a[$y] = $a .= ($y);
var_dump($a);
set_error_handler(function($code, $msg) {
    echo "Err: $msg\n";
    $GLOBALS['b'] = '';
});
$b = ['b'];
$b[0][$d] = 'c';
var_dump($b);
$x = ($b[$d] = 'z');
var_dump($x, $b);
"##,
        r##"Err: Undefined variable $y
Err: Undefined variable $y
Err: String offset cast occurred
NULL
Err: Undefined variable $d
Err: String offset cast occurred
string(0) ""
Err: Undefined variable $d
Err: String offset cast occurred
NULL
string(0) ""
"##,
    );
}

/// The cast offsets of a string write, shared and referenced strings too.
#[test]
fn string_offsets_are_cast_with_a_handler() {
    assert_output(
        r##"<?php set_error_handler(function($n,$m){ echo "$m\n"; });
$s='abc'; $t=$s; $s[true]='X'; var_dump($s,$t); $s="q"; $r=&$s; $s[0.5]='zz'; var_dump($s); $s=''; try { $s[null]='a'; } catch (Error $e) { echo $e->getMessage(); } var_dump($s);
$s='abc'; try { $s['x']='a'; } catch (Error $e) { echo $e->getMessage(); } $s['1']='é'; var_dump(bin2hex($s)); $s[-1]='L'; $s[[]]='1' ?? 0;
"##,
        r##"String offset cast occurred
string(3) "aXc"
string(3) "abc"
String offset cast occurred
Only the first byte will be assigned to the string offset
string(1) "z"
String offset cast occurred
string(1) "a"
Cannot access offset of type string on stringOnly the first byte will be assigned to the string offset
string(6) "61c363"

Fatal error: Uncaught TypeError: Cannot access offset of type array on string in Standard input code:3
Stack trace:
#0 {main}
  thrown in Standard input code on line 3
"##,
    );
}

/// `$this->m()` holds no reference on `$this`, so its end is no possible root;
/// any other call of a method or a closure is one (`gc_status()`).
#[test]
fn calls_root_what_c_roots() {
    assert_output(
        r##"<?php class A { function run() { echo gc_status()['roots']; $this->h(); echo gc_status()['roots']; $this->h(); $x = $this; echo gc_status()['roots'];  } function h() {}
 function p() { echo gc_status()['roots']; $this->q(1); echo gc_status()['roots']; } private function q($a) { return $a; }
 function s() { echo gc_status()['roots']; self::st(); $this->st(); A::h(); echo gc_status()['roots']; } static function st() {}
 function v() { echo gc_status()['roots']; $n = 'h'; $this->$n(); echo gc_status()['roots']; }
 function c() { echo gc_status()['roots']; call_user_func([$this, 'h']); echo gc_status()['roots']; }
 function w() { echo gc_status()['roots']; $f = fn() => 1; $f(); echo gc_status()['roots']; }
 function g() { echo gc_status()['roots']; foreach ($this->gen() as $_); echo gc_status()['roots']; } function gen() { yield 1; }
 function __call($n, $a) {} function mm() { echo gc_status()['roots']; $this->zork(); echo gc_status()['roots']; }
 function i() { echo gc_status()['roots']; $this->j($this); echo gc_status()['roots']; } function j($x) {}
}
foreach (['run','p','s','v','c','w','g','mm','i'] as $m) { echo "$m "; $a = new A; $a->$m(); echo gc_status()['roots'], "\n"; unset($a); gc_collect_cycles(); }
"##,
        r##"run 0001
p 112
s 112
v 112
c 122
w 122
g 122
mm 112
i 122
"##,
    );
}

/// The release of a called closure (`ZEND_CALL_CLOSURE`) is a possible root.
#[test]
fn closure_calls_root_the_closure() {
    assert_output(
        r##"<?php class A { public $s; function m() { return 1; } }
function r() { return gc_status()['roots']; }
$b = new A; $b->m(); $b->m(); echo r(), "\n"; gc_collect_cycles(); echo r(), "\n";
$c = function () { return 2; }; $c(); echo r(), "\n"; $c(); echo r(),"\n"; $b->m(); echo r(), "\n"; $c(); echo r(), "\n"; gc_collect_cycles(); echo r(), "|\n";
$a = new A; $a->s = $a; $a->m(); echo r(), "\n"; unset($a); echo r(), "\n"; gc_collect_cycles(); echo r(), "|\n";
$c = function () { return 2; }; echo r(), "\n"; $c(); echo r(), "\n"; $b->m(); echo r(), "\n"; $c(); echo r(), "\n"; $b->m(); echo r(), "\n";
$d = fn() => 3; $d(); echo r(), "\n"; $s = static fn() => 3; $s(); echo r(), "\n"; (function() {})(); echo r(), "\n"; $e = $d; $e(); unset($e); echo r(), "\n";
call_user_func($d); echo r(), "\n"; array_map($s, [1,2]); echo r(), "\n"; 
"##,
        r##"1
0
1
1
2
2
0|
1
1
0|
0
1
2
2
2
3
4
4
4
4
4
"##,
    );
}

/// `$this->m()` borrows the running frame's object: calls suspended in
/// generators and fibers, unwound, by name, trampolines and `exit`; the
/// objects destructed when C destructs them.
#[test]
fn this_calls_keep_the_object_alive() {
    assert_output(
        r##"<?php
class A { public $id; function __construct($i='x') { $this->id=$i; } function __destruct() { echo "~{$this->id} "; }
 function h($a=null) { return $a; }
 function __call($n,$a) { return $n.count($a); }
 static function __callStatic($n,$a) { return "s$n"; }
 function conv() { return [$this->h(...), $this->zork(...)]; }
 function gen() { $x = $this->h(yield 1); echo "g$x "; $y = $this->zz(yield 2, yield 3); echo $y; yield $this->h($this); }
 function mk() { return $this->gen(); }
 function lose() { $GLOBALS['a'] = null; unset($GLOBALS['a']); return $this->h($this->inner()); }
 function inner() { return $this->id; }
 function thr() { try { $this->h($this->boom()); } catch (Exception $e) { echo "c "; } $this->h($this->boom()); }
 function boom() { throw new Exception; }
 function dyn() { $n='h'; $this->$n(1); $n='nope'; return $this->$n(1,2); }
 function par() { return self::h(3) . A::h(4) . static::h(5) . $this->nope(...)(1); }
 function fib() { $this->h($this->h(Fiber::suspend(1))); echo "fdone "; }
 function named() { return $this->h(a: 7) . $this->foo(a: 7, b: 8); }
 function exc() { $e = [$this, 'h']; return $e(9) . call_user_func([$this,'q'], 1) . implode(array_map([$this,'h'], [1,2])); }
 function rec($n) { return $n ? $this->rec($n-1) : 'r'; }
 function clo() { return function() { return $this->h($this->id) . $this->nn(); }; }
 function set() { $this->id = 'new'; $this->h($this->id = 'n2'); return (new A('tmp'))->inner(); }
}
$a = new A('a'); $a->id='a'; echo $a->lose(), "\n";
foreach ((new A('c'))->conv() as $f) { echo $f(1), " "; } unset($f); echo "\n";
$g = (new A('g'))->mk(); $g->current(); $g->send(5); $g->send(6); $g->send(7); unset($g); echo "\n";
$g = (new A('g2'))->mk(); $g->current(); unset($g); echo "\n";
$g = (new A('g3'))->mk(); $g->current(); $g->send(1); $g->send(1); unset($g); echo "\n";
try { (new A('t'))->thr(); } catch (Exception $e) { echo "o "; } unset($e); echo "\n";
echo (new A('d'))->dyn(), "\n", (new A('p'))->par(), "\n", (new A('n'))->named(), "\n", (new A('e'))->exc(), "\n", (new A('r'))->rec(3), "\n";
$f = new Fiber([new A('f'), 'fib']); $f->start(); $f->resume(); unset($f); echo "\n";
$f = new Fiber([new A('f2'), 'fib']); $f->start(); unset($f); gc_collect_cycles(); echo "\n";
$c = (new A('cl'))->clo(); echo $c(), "\n"; unset($c); echo "\n"; echo (new A('s'))->set(), "\n";
class S extends ArrayObject { function c() { return $this->count() . count($this->getArrayCopy()) . $this->offsetExists(0); } } $s = new S([1]); for ($i=0;$i<3;$i++) echo $s->c(); 
class E2 extends Exception { function m() { return $this->getMessage() . $this->getLine(); } } echo (new E2('m'))->m(), "\n";
function ex() { $a = new A('ex'); return $a; } class X extends A { function q() { $this->h(ex()); $this->quit(); } function quit() { exit("bye\n"); } }
(new X('x'))->q();
"##,
        r##"~a a
1 zork1 ~c 
g5 zz2~g 
~g2 
g1 ~g3 
c ~t o 
~d nope2
~p 345nope1
~n 7foo2
~e 9q112
~r r
fdone ~f 
~f2 
clnn0
~cl 
~tmp ~n2 tmp
111111111m33
~ex bye
~x "##,
    );
}

/// A closure's `__invoke`, a method in any case, a missing one.
#[test]
fn is_callable_of_methods_outside_the_class_table() {
    assert_output(
        r#"<?php $c = fn() => 1; $a = new ArrayObject;
foreach ([[$c, '__invoke'], [$c, '__INVOKE'], [$c, 'x'], [$a, 'x'], [$a, 'COUNT']] as $f) echo is_callable($f) ? 'y' : 'n';"#,
        "yynny",
    );
}

/// `max`/`min` of two arguments compiled in place (`ZEND_FRAMELESS_FUNCTION`)
/// and called as a function give different answers for NaN, in C too.
#[test]
fn max_and_min_of_nan() {
    assert_output(
        r##"<?php
$n=NAN; foreach (['max','min'] as $f) { foreach ([[$n,1.0],[1.0,$n],[$n,1],[1,$n],[2,$n,1.0],[$n,2,1.0]] as $x) { var_dump(call_user_func_array($f,$x), call_user_func($f,...$x), $f($x)); } }
var_dump(max($n,1.0),max(1.0,$n),max($n,1),max(1,$n),min($n,1.0),min(1.0,$n),max($n,2,1.0));
function g($a,$b){ return [max($a,$b),min($a,$b)]; } var_dump(g($n,1.0),g(1.0,$n));
"##,
        r##"float(NAN)
float(NAN)
float(NAN)
float(1)
float(1)
float(1)
float(NAN)
float(NAN)
float(NAN)
int(1)
int(1)
int(1)
int(2)
int(2)
int(2)
float(NAN)
float(NAN)
float(NAN)
float(NAN)
float(NAN)
float(1)
float(1)
float(1)
float(NAN)
float(NAN)
float(NAN)
int(1)
int(1)
int(1)
float(NAN)
float(1)
float(1)
float(1)
float(NAN)
float(NAN)
float(1)
float(1)
float(NAN)
int(1)
float(NAN)
float(1)
float(NAN)
float(NAN)
array(2) {
  [0]=>
  float(1)
  [1]=>
  float(1)
}
array(2) {
  [0]=>
  float(NAN)
  [1]=>
  float(NAN)
}
"##,
    );
}

/// `min`/`max` of zeros of both signs, compiled in place and called.
#[test]
fn min_and_max_of_signed_zeros() {
    let src = r"<?php foreach ([min(0.0, -0.0), min(-0.0, 0.0), max(0.0, -0.0), max(-0.0, 0.0),
call_user_func('min', 0.0, -0.0), call_user_func('min', -0.0, 0.0), call_user_func('max', -0.0, 0.0)] as $v) echo $v, ' ';";
    assert_output(src, "-0 0 0 -0 0 -0 -0 ");
}
