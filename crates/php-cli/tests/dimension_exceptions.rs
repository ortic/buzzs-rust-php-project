// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! `$o[k] = v`, `$o[k] op= v` and friends on objects with native dimension
//! handlers when something throws on the way: php-src goes on with the
//! opcode (`zend_binary_assign_op_obj_dim` in Zend/zend_execute.c,
//! `get_hash_key` in ext/spl/spl_array.c). The outputs are PHP 8.5's.

use std::io::Write;
use std::process::{Command, Stdio};

/// The output of `source` under the CLI, read from standard input.
fn run(source: &str) -> String {
    let mut child = Command::new(env!("CARGO_BIN_EXE_php"))
        .args(["-n", "-d", "log_errors=0", "-d", "display_errors=1"])
        .args(["-d", "fatal_error_backtraces=0"])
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

/// Each kind of key whose conversion reports something.
#[test]
fn array_object_writes_go_on_after_a_key_diagnostic_throws() {
    assert_eq!(
        run(r#"<?php
function f($h) { try { $h(); } catch (Throwable $e) { echo get_class($e), ': ', $e->getMessage(), "\n"; } }
set_error_handler(function($n,$m){ throw new Exception($m); });
foreach ([1.5, null, NAN, 1e30] as $k) {
  $o = new ArrayObject([1 => 'a', 7 => 'b']);
  f(function() use ($o, $k) { $o[$k] = 2; });
  f(function() use ($o, $k) { $o[$k][] = 3; });
  f(function() use ($o, $k) { $r = &$o[$k]; $r = 5; });
  f(function() use ($o, $k) { $r = 9; $o[$k] = &$r; });
  f(function() use ($o, $k) { $o[$k] .= 'x'; });
  f(function() use ($o, $k) { $o->offsetSet($k, 'os'); });
  f(function() use ($o, $k) { var_dump($o[$k]); });
  f(function() use ($o, $k) { var_dump(isset($o[$k]), empty($o[$k])); });
  f(function() use ($o, $k) { var_dump($o[$k] ?? 'd'); });
  var_dump($o->getArrayCopy());
  f(function() use ($o, $k) { unset($o[$k]); });
  f(function() use ($o, $k) { unset($o[$k][1]); });
  f(function() use ($o, $k) { $o->offsetUnset($k); });
  var_dump($o->getArrayCopy());
}
"#),
        r#"Exception: Implicit conversion from float 1.5 to int loses precision
Exception: Implicit conversion from float 1.5 to int loses precision
Exception: Implicit conversion from float 1.5 to int loses precision
Exception: Implicit conversion from float 1.5 to int loses precision
Exception: Implicit conversion from float 1.5 to int loses precision
Exception: Implicit conversion from float 1.5 to int loses precision
Exception: Implicit conversion from float 1.5 to int loses precision
Exception: Implicit conversion from float 1.5 to int loses precision
Exception: Implicit conversion from float 1.5 to int loses precision
array(2) {
  [1]=>
  string(2) "os"
  [7]=>
  string(1) "b"
}
Exception: Implicit conversion from float 1.5 to int loses precision
Exception: Implicit conversion from float 1.5 to int loses precision
Exception: Implicit conversion from float 1.5 to int loses precision
array(1) {
  [7]=>
  string(1) "b"
}
Exception: Using null as an array offset is deprecated, use an empty string instead
Exception: Using null as an array offset is deprecated, use an empty string instead
Exception: Using null as an array offset is deprecated, use an empty string instead
Exception: Using null as an array offset is deprecated, use an empty string instead
Exception: Using null as an array offset is deprecated, use an empty string instead
Exception: Using null as an array offset is deprecated, use an empty string instead
Exception: Using null as an array offset is deprecated, use an empty string instead
array(6) {
  [1]=>
  string(1) "a"
  [7]=>
  string(1) "b"
  [8]=>
  int(2)
  [""]=>
  NULL
  [9]=>
  string(1) "x"
  [10]=>
  string(2) "os"
}
Exception: Using null as an array offset is deprecated, use an empty string instead
Exception: Using null as an array offset is deprecated, use an empty string instead
Exception: Using null as an array offset is deprecated, use an empty string instead
array(5) {
  [1]=>
  string(1) "a"
  [7]=>
  string(1) "b"
  [8]=>
  int(2)
  [9]=>
  string(1) "x"
  [10]=>
  string(2) "os"
}
Exception: The float NAN is not representable as an int, cast occurred
Exception: The float NAN is not representable as an int, cast occurred
Exception: The float NAN is not representable as an int, cast occurred
Exception: The float NAN is not representable as an int, cast occurred
Exception: The float NAN is not representable as an int, cast occurred
Exception: The float NAN is not representable as an int, cast occurred
Exception: The float NAN is not representable as an int, cast occurred
Exception: The float NAN is not representable as an int, cast occurred
Exception: The float NAN is not representable as an int, cast occurred
array(3) {
  [1]=>
  string(1) "a"
  [7]=>
  string(1) "b"
  [0]=>
  string(2) "os"
}
Exception: The float NAN is not representable as an int, cast occurred
Exception: The float NAN is not representable as an int, cast occurred
Exception: The float NAN is not representable as an int, cast occurred
array(2) {
  [1]=>
  string(1) "a"
  [7]=>
  string(1) "b"
}
Exception: The float 1.0E+30 is not representable as an int, cast occurred
Exception: The float 1.0E+30 is not representable as an int, cast occurred
Exception: The float 1.0E+30 is not representable as an int, cast occurred
Exception: The float 1.0E+30 is not representable as an int, cast occurred
Exception: The float 1.0E+30 is not representable as an int, cast occurred
Exception: The float 1.0E+30 is not representable as an int, cast occurred
Exception: The float 1.0E+30 is not representable as an int, cast occurred
Exception: The float 1.0E+30 is not representable as an int, cast occurred
Exception: The float 1.0E+30 is not representable as an int, cast occurred
array(3) {
  [1]=>
  string(1) "a"
  [7]=>
  string(1) "b"
  [5076964154930102272]=>
  string(2) "os"
}
Exception: The float 1.0E+30 is not representable as an int, cast occurred
Exception: The float 1.0E+30 is not representable as an int, cast occurred
Exception: The float 1.0E+30 is not representable as an int, cast occurred
array(2) {
  [1]=>
  string(1) "a"
  [7]=>
  string(1) "b"
}
"#
    );
}

/// Undefined elements, offsets and values.
#[test]
fn operations_go_on_after_the_error_handler_throws() {
    assert_eq!(
        run(r#"<?php
function f($h) { try { $h(); } catch (Throwable $e) { do echo get_class($e), ': ', $e->getMessage(), "\n"; while ($e = $e->getPrevious()); } }
set_error_handler(function($n,$m){ echo "<$m>\n"; throw new Exception($m); });
$o = new ArrayObject(['s' => 'v']);
f(function() use ($o) { $o['a'] .= 'x'; });
f(function() use ($o) { $o['b']++; });
f(function() use ($o) { $o['c'][] = 1; });
f(function() use ($o) { $o['d']['e'] ??= 1; });
f(function() use ($o) { $o['f']['g'] .= 1; });
f(function() use ($o) { $o[1.5] .= 'y'; });
f(function() use ($o) { $o[2.5]++; });
f(function() use ($o) { $o[3.5] ??= 7; });
f(function() use ($o) { $q = $u; $o['z'] = 1; });
f(function() use ($o) { $o[$u] = 1; });
f(function() use ($o) { $o['w'] = $u; });
f(function() use ($o) { [$o['l'], $o['m']] = $u; });
f(function() use ($o) { foreach ([1, 2] as $o[4.5]); });
var_dump($o);
$l = new SplDoublyLinkedList;
f(function() use ($l) { $l[] = $u; }); f(function() use ($l) { $l[$u] = 1; }); f(function() use ($l) { $l->push($u); });
var_dump(count($l));
class A2 extends ArrayObject { function offsetSet($k, $v): void { echo "set\n"; parent::offsetSet($k, $v); } }
$o = new A2; f(function() use ($o) { $o[1] = $u; }); f(function() use ($o) { $o['q'] .= 1; }); f(function() use ($o) { $o[$u] = 1; }); var_dump(count($o));
$c = new SplObjectStorage; $x = new stdClass; f(function() use ($c, $x) { $c[$x] = $u; }); var_dump(count($c));
$h = new SplFixedArray(3); f(function() use ($h) { $h[1.5] .= 'x'; }); f(function() use ($h) { $h[2] = $u; }); var_dump($h->toArray());
"#),
        r#"<Undefined array key "a">
Exception: Undefined array key "a"
<Undefined array key "b">
Exception: Undefined array key "b"
<Undefined array key "f">
Exception: Undefined array key "f"
<Implicit conversion from float 1.5 to int loses precision>
Exception: Implicit conversion from float 1.5 to int loses precision
<Implicit conversion from float 2.5 to int loses precision>
Exception: Implicit conversion from float 2.5 to int loses precision
<Implicit conversion from float 3.5 to int loses precision>
Exception: Implicit conversion from float 3.5 to int loses precision
<Undefined variable $u>
Exception: Undefined variable $u
<Undefined variable $u>
Exception: Undefined variable $u
<Undefined variable $u>
Exception: Undefined variable $u
<Undefined variable $u>
Exception: Undefined variable $u
<Implicit conversion from float 4.5 to int loses precision>
Exception: Implicit conversion from float 4.5 to int loses precision
object(ArrayObject)#2 (1) {
  ["storage":"ArrayObject":private]=>
  array(11) {
    ["s"]=>
    string(1) "v"
    ["a"]=>
    string(1) "x"
    ["b"]=>
    NULL
    ["c"]=>
    array(1) {
      [0]=>
      int(1)
    }
    ["d"]=>
    array(1) {
      ["e"]=>
      int(1)
    }
    ["f"]=>
    NULL
    [1]=>
    string(1) "y"
    [2]=>
    NULL
    [3]=>
    int(1)
    ["w"]=>
    NULL
    [4]=>
    int(1)
  }
}
<Undefined variable $u>
Exception: Undefined variable $u
<Undefined variable $u>
Exception: Undefined variable $u
<Undefined variable $u>
Exception: Undefined variable $u
int(0)
<Undefined variable $u>
Exception: Undefined variable $u
<Undefined array key "q">
Exception: Undefined array key "q"
<Undefined variable $u>
Exception: Undefined variable $u
int(0)
<Undefined variable $u>
Exception: Undefined variable $u
int(1)
<Implicit conversion from float 1.5 to int loses precision>
Error: Cannot use object of type SplFixedArray as array
Exception: Implicit conversion from float 1.5 to int loses precision
<Undefined variable $u>
Exception: Undefined variable $u
array(3) {
  [0]=>
  NULL
  [1]=>
  NULL
  [2]=>
  NULL
}
"#
    );
}

/// No error handler: the read fails, then the object is no array.
#[test]
fn a_failed_read_of_a_compound_assignment_uses_the_object_as_array() {
    assert_eq!(
        run(r#"<?php
function f($h) { try { $h(); } catch (Throwable $e) { do echo get_class($e), ': ', $e->getMessage(), "\n"; while ($e = $e->getPrevious()); } }
$h = new SplFixedArray(3);
f(function() use ($h) { $h[10] .= 'x'; }); f(function() use ($h) { $h[[]] .= 'x'; }); f(function() use ($h) { $h['a'] .= 'x'; });f(function() use ($h) { $h[10]++; });
$c = new SplObjectStorage; f(function() use ($c) { $c[new stdClass] .= 'x'; }); f(function() use ($c) { $c[1] .= 'x'; });
$w = new WeakMap; f(function() use ($w) { $w[new stdClass] .= 'x'; }); f(function() use ($w) { $w[1] .= 'x'; });
$o = new ArrayObject; f(function() use ($o) { $o[[]] .= 'x'; }); f(function() use ($o) { $o[[]]++; });
class G implements ArrayAccess { function offsetGet($k): mixed { throw new Exception('g'); } function offsetSet($k, $v): void {} function offsetExists($k): bool { return true; } function offsetUnset($k): void {} }
$g = new G; f(function() use ($g) { $g[1] .= 'x'; }); f(function() use ($g) { $g[1]++; }); f(function() use ($g) { $g[1] ??= 1; });f(function() use ($g) { $g[1][2] = 1; });
$l = new SplDoublyLinkedList; f(function() use ($l) { $l[4] .= 'x'; }); $q = new SplQueue; f(function() use ($q) { $q[1]->x = 'x'; });
class H extends SplFixedArray { function offsetGet($k): mixed { throw new Exception('h'); } } $g = new H(2); f(function() use ($g) { $g[1] .= 'x'; });
class I extends ArrayObject { function offsetGet($k): mixed { throw new Exception('i'); } } $g = new I([1,2]); f(function() use ($g) { $g[1] .= 'x'; });
"#),
        r#"Error: Cannot use object of type SplFixedArray as array
OutOfBoundsException: Index invalid or out of range
Error: Cannot use object of type SplFixedArray as array
TypeError: Cannot access offset of type array on SplFixedArray
Error: Cannot use object of type SplFixedArray as array
TypeError: Cannot access offset of type string on SplFixedArray
OutOfBoundsException: Index invalid or out of range
Error: Cannot use object of type SplObjectStorage as array
UnexpectedValueException: Object not found
Error: Cannot use object of type SplObjectStorage as array
TypeError: SplObjectStorage::offsetGet(): Argument #1 ($object) must be of type object, int given
Error: Cannot use object of type WeakMap as array
Error: Object stdClass#6 not contained in WeakMap
Error: Cannot use object of type WeakMap as array
TypeError: WeakMap key must be an object
TypeError: Cannot access offset of type array on ArrayObject
TypeError: Cannot access offset of type array on ArrayObject
TypeError: Cannot access offset of type array on ArrayObject
Error: Cannot use object of type G as array
Exception: g
Exception: g
Exception: g
Exception: g
Error: Cannot use object of type SplDoublyLinkedList as array
OutOfRangeException: SplDoublyLinkedList::offsetGet(): Argument #1 ($index) is out of range
OutOfRangeException: SplDoublyLinkedList::offsetGet(): Argument #1 ($index) is out of range
Exception: h
Exception: i
"#
    );
}

/// `zend_call_function()` calls nothing.
#[test]
fn no_offset_set_with_an_exception_pending() {
    assert_eq!(
        run(r#"<?php
set_error_handler(function($n,$m){ throw new Exception($m); });
$l = new SplDoublyLinkedList; try { $l[] = $u; } catch (Exception $e) { echo $e->getMessage(), count($l), "\n"; }
$l = new SplDoublyLinkedList; try { $l[$u] = 1; } catch (Exception $e) { echo $e->getMessage(), count($l), "\n"; }
$l = new SplDoublyLinkedList; try { (function() use($l) { $l[] = $u;})(); } catch (Exception $e) { echo $e->getMessage(), count($l), "\n"; }
$l = new SplQueue; $l[]=1; try { $l[0] = $u; } catch (Exception $e) { echo $e->getMessage(); var_dump($l[0]); }
$l = new SplObjectStorage; try { $l[$l] = $u; } catch (Exception $e) { echo $e->getMessage(), count($l), "\n"; }
"#),
        r#"Undefined variable $u0
Undefined variable $u0
Undefined variable $u0
Undefined variable $uint(1)
Undefined variable $u1
"#
    );
}
