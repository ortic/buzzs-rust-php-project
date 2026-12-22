// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! References taken to properties (`ZEND_FETCH_OBJ_W` with
//! `ZEND_FETCH_REF`), at sites run again and again: typed, unset, readonly,
//! hooked, overloaded and lazy ones. Expected output: `/usr/bin/php8.5 -n`.

use std::io::Write;
use std::process::{Command, Stdio};

const SRC: &str = r##"<?php
class P { private $hid = 'P'; function &hid() { $r = &$this->hid; return $r; } }
class A extends P {
    public $u = 1; public int $i = 5; public ?array $a = [3, 1, 2]; public mixed $m = 'm'; protected $prot = 'x';
    public int $un; public readonly int $ro; public $n; public int|string $is = 1; public float $f = 1.5; public $hid = 'A';
    public int $asym { get => $this->asym; } public private(set) int $ps = 3; public $dyn;
    function __construct() { $this->ro = 1; }
    function self($p) { $r = &$this->u; $r = $p; $s = &$this->i; try { $s = $p; } catch (TypeError $e) { echo $e->getMessage(), "\n"; } return [$this->u, $this->i]; }
    function sorted() { sort($this->a); $this->each(); return $this->a; }
    function each() { foreach ($this->a as &$v) $v *= 2; }
    function drop() { unset($this->n); $r = &$this->n; $r = 'again'; return $this->n; }
}
class G { public $real = [1]; public int $typed = 1; function &__get($n) { echo "get $n\n"; static $x = 0; return $x; } function __set($n, $v) { echo "set $n\n"; } }
function inc(&$x) { $x++; } function str(&$x) { $x = 'text'; } function nul(&$x) { $x = null; }
function attempt($f) { try { $f(); } catch (Error $e) { echo get_class($e), ": ", $e->getMessage(), "\n"; } }
for ($k = 0; $k < 3; $k++) {
    $o = new A; $g = new G;
    foreach (['u', 'i', 'm', 'n', 'is', 'f', 'a', 'un', 'ro', 'prot', 'ps', 'asym', 'none'] as $_) {}
    attempt(function () use ($o) { inc($o->u); inc($o->i); inc($o->is); inc($o->f); inc($o->n); });
    attempt(function () use ($o) { str($o->u); str($o->is); str($o->m); str($o->i); });
    attempt(function () use ($o) { nul($o->a); nul($o->n); nul($o->f); });
    attempt(function () use ($o) { inc($o->un); }); attempt(function () use ($o) { inc($o->ro); });
    attempt(function () use ($o) { inc($o->prot); }); attempt(function () use ($o) { inc($o->ps); }); attempt(function () use ($o) { inc($o->asym); });
    attempt(function () use ($o) { inc($o->none); });
    var_dump($o); $o = new A;
    echo json_encode([$o->self(7), $o->self('8'), $o->sorted(), $o->drop()]), "\n"; attempt(fn() => $o->self('no'));
    $r1 = &$o->i; $r2 = &$o->i; $c = clone $o; $r1 = 50; attempt(function () use (&$r2) { $r2 = 'bad'; }); echo $o->i, $c->i, "\n";
    $h = &$o->hid(); $h = 'changed'; $h2 = &$o->hid; $h2 = 'a2'; var_dump($o->hid(), $o->hid); unset($h, $h2, $r1, $r2); var_dump($o);
    attempt(function () use ($g) { inc($g->real[0]); inc($g->typed); inc($g->nope); $x = &$g->typed; unset($g->typed); inc($g->typed); });
    $f = fn() => new A; inc($f()->i); inc($f()->u); $t = &$f()->a; $t[] = 1; echo count($t), "\n"; $t = null;
    $l = (new ReflectionClass('A'))->newLazyGhost(function ($o) { echo "init\n"; $o->u = 9; }); inc($l->u); echo $l->u, "\n";
    $l = (new ReflectionClass('A'))->newLazyProxy(function ($o) { echo "proxy\n"; return new A; }); inc($l->i); echo $l->i, "\n";
    $d = new stdClass; $d->q = 1; inc($d->q); inc($d->w); $z = &$d->q; $z = 'z'; var_dump($d); unset($z);
    preg_match('~b(.)~', 'abc', $o->u); preg_match('~b(.)~', 'abc', $o->a); echo json_encode([$o->u, $o->a]), "\n"; attempt(fn() => preg_match('~b(.)~', 'abc', $o->i));
}
"##;

const EXPECTED: &str = r##"TypeError: Cannot assign string to reference held by property A::$i of type int
TypeError: Cannot assign null to reference held by property A::$f of type float
Error: Cannot access uninitialized non-nullable property A::$un by reference
Error: Cannot indirectly modify readonly property A::$ro
Error: Cannot access protected property A::$prot
Error: Cannot indirectly modify private(set) property A::$ps from global scope
Error: Typed property A::$asym must not be accessed before initialization

Deprecated: Creation of dynamic property A::$none is deprecated in Standard input code on line 24
object(A)#1 (14) {
  ["hid":"P":private]=>
  string(1) "P"
  ["u"]=>
  string(4) "text"
  ["i"]=>
  int(6)
  ["a"]=>
  NULL
  ["m"]=>
  string(4) "text"
  ["prot":protected]=>
  string(1) "x"
  ["un"]=>
  uninitialized(int)
  ["ro"]=>
  int(1)
  ["n"]=>
  NULL
  ["is"]=>
  string(4) "text"
  ["f"]=>
  float(2.5)
  ["hid"]=>
  string(1) "A"
  ["asym"]=>
  uninitialized(int)
  ["ps"]=>
  int(3)
  ["dyn"]=>
  NULL
  ["none"]=>
  int(1)
}
[[7,7],["8",8],[2,4,6],"again"]
Cannot assign string to reference held by property A::$i of type int
TypeError: Cannot assign string to reference held by property A::$i of type int
5050
string(7) "changed"
string(2) "a2"
object(A)#4 (13) {
  ["hid":"P":private]=>
  string(7) "changed"
  ["u"]=>
  string(2) "no"
  ["i"]=>
  &int(50)
  ["a"]=>
  array(3) {
    [0]=>
    int(2)
    [1]=>
    int(4)
    [2]=>
    int(6)
  }
  ["m"]=>
  string(1) "m"
  ["prot":protected]=>
  string(1) "x"
  ["un"]=>
  uninitialized(int)
  ["ro"]=>
  int(1)
  ["n"]=>
  string(5) "again"
  ["is"]=>
  int(1)
  ["f"]=>
  float(1.5)
  ["hid"]=>
  string(2) "a2"
  ["asym"]=>
  uninitialized(int)
  ["ps"]=>
  int(3)
  ["dyn"]=>
  NULL
}
get nope
get typed
4
init
10
proxy
6
object(stdClass)#3 (2) {
  ["q"]=>
  &string(1) "z"
  ["w"]=>
  int(1)
}
[["bc","c"],["bc","c"]]
TypeError: Cannot assign array to reference held by property A::$i of type int
TypeError: Cannot assign string to reference held by property A::$i of type int
TypeError: Cannot assign null to reference held by property A::$f of type float
Error: Cannot access uninitialized non-nullable property A::$un by reference
Error: Cannot indirectly modify readonly property A::$ro
Error: Cannot access protected property A::$prot
Error: Cannot indirectly modify private(set) property A::$ps from global scope
Error: Typed property A::$asym must not be accessed before initialization

Deprecated: Creation of dynamic property A::$none is deprecated in Standard input code on line 24
object(A)#9 (14) {
  ["hid":"P":private]=>
  string(1) "P"
  ["u"]=>
  string(4) "text"
  ["i"]=>
  int(6)
  ["a"]=>
  NULL
  ["m"]=>
  string(4) "text"
  ["prot":protected]=>
  string(1) "x"
  ["un"]=>
  uninitialized(int)
  ["ro"]=>
  int(1)
  ["n"]=>
  NULL
  ["is"]=>
  string(4) "text"
  ["f"]=>
  float(2.5)
  ["hid"]=>
  string(1) "A"
  ["asym"]=>
  uninitialized(int)
  ["ps"]=>
  int(3)
  ["dyn"]=>
  NULL
  ["none"]=>
  int(1)
}
[[7,7],["8",8],[2,4,6],"again"]
Cannot assign string to reference held by property A::$i of type int
TypeError: Cannot assign string to reference held by property A::$i of type int
5050
string(7) "changed"
string(2) "a2"
object(A)#6 (13) {
  ["hid":"P":private]=>
  string(7) "changed"
  ["u"]=>
  string(2) "no"
  ["i"]=>
  &int(50)
  ["a"]=>
  array(3) {
    [0]=>
    int(2)
    [1]=>
    int(4)
    [2]=>
    int(6)
  }
  ["m"]=>
  string(1) "m"
  ["prot":protected]=>
  string(1) "x"
  ["un"]=>
  uninitialized(int)
  ["ro"]=>
  int(1)
  ["n"]=>
  string(5) "again"
  ["is"]=>
  int(1)
  ["f"]=>
  float(1.5)
  ["hid"]=>
  string(2) "a2"
  ["asym"]=>
  uninitialized(int)
  ["ps"]=>
  int(3)
  ["dyn"]=>
  NULL
}
get nope
get typed
4
init
10
proxy
6
object(stdClass)#8 (2) {
  ["q"]=>
  &string(1) "z"
  ["w"]=>
  int(1)
}
[["bc","c"],["bc","c"]]
TypeError: Cannot assign array to reference held by property A::$i of type int
TypeError: Cannot assign string to reference held by property A::$i of type int
TypeError: Cannot assign null to reference held by property A::$f of type float
Error: Cannot access uninitialized non-nullable property A::$un by reference
Error: Cannot indirectly modify readonly property A::$ro
Error: Cannot access protected property A::$prot
Error: Cannot indirectly modify private(set) property A::$ps from global scope
Error: Typed property A::$asym must not be accessed before initialization

Deprecated: Creation of dynamic property A::$none is deprecated in Standard input code on line 24
object(A)#1 (14) {
  ["hid":"P":private]=>
  string(1) "P"
  ["u"]=>
  string(4) "text"
  ["i"]=>
  int(6)
  ["a"]=>
  NULL
  ["m"]=>
  string(4) "text"
  ["prot":protected]=>
  string(1) "x"
  ["un"]=>
  uninitialized(int)
  ["ro"]=>
  int(1)
  ["n"]=>
  NULL
  ["is"]=>
  string(4) "text"
  ["f"]=>
  float(2.5)
  ["hid"]=>
  string(1) "A"
  ["asym"]=>
  uninitialized(int)
  ["ps"]=>
  int(3)
  ["dyn"]=>
  NULL
  ["none"]=>
  int(1)
}
[[7,7],["8",8],[2,4,6],"again"]
Cannot assign string to reference held by property A::$i of type int
TypeError: Cannot assign string to reference held by property A::$i of type int
5050
string(7) "changed"
string(2) "a2"
object(A)#3 (13) {
  ["hid":"P":private]=>
  string(7) "changed"
  ["u"]=>
  string(2) "no"
  ["i"]=>
  &int(50)
  ["a"]=>
  array(3) {
    [0]=>
    int(2)
    [1]=>
    int(4)
    [2]=>
    int(6)
  }
  ["m"]=>
  string(1) "m"
  ["prot":protected]=>
  string(1) "x"
  ["un"]=>
  uninitialized(int)
  ["ro"]=>
  int(1)
  ["n"]=>
  string(5) "again"
  ["is"]=>
  int(1)
  ["f"]=>
  float(1.5)
  ["hid"]=>
  string(2) "a2"
  ["asym"]=>
  uninitialized(int)
  ["ps"]=>
  int(3)
  ["dyn"]=>
  NULL
}
get nope
get typed
4
init
10
proxy
6
object(stdClass)#7 (2) {
  ["q"]=>
  &string(1) "z"
  ["w"]=>
  int(1)
}
[["bc","c"],["bc","c"]]
TypeError: Cannot assign array to reference held by property A::$i of type int
"##;

#[test]
fn references_to_properties() {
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
            .write_all(SRC.as_bytes())
            .expect("write");
        let out = child.wait_with_output().expect("php ends");
        assert_eq!(String::from_utf8_lossy(&out.stdout), EXPECTED, "hot {hot}");
    }
}
