// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! Writes to typed properties of a class with `__set`: one not set yet is
//! written, one that was unset goes to `__set` (`IS_PROP_UNINIT` in
//! `zend_std_write_property`). Expected output: `/usr/bin/php8.5 -n`.

use std::process::Command;

const SRC: &str = r#"<?php
class B {}
trait Guard { function __set($n, $v) { echo "__set($n) ", get_debug_type($v), "\n"; } }
class A {
    use Guard;
    private B $x; public int $i; public ?string $s; public mixed $m; public $u;
    function init($x, $i) { $r = $this->x = $x; $this->i = $i; $this->m = 1; $this->u = 2; return $r; }
    function drop() { unset($this->x, $this->i, $this->m, $this->u); }
    function text($v) { $this->s = $v; }
}
class C extends A { function outside($x) { $this->x = $x; } }
$b = new B;
for ($k = 0; $k < 3; $k++) {
    $a = new A;
    var_dump($a->init($b, $k) === $b);
    $a->text("t$k");
    $a->init($b, $k + 10);
    $a->drop();
    $a->init($b, $k + 20);
    var_dump($a);
    (new C)->outside($b);
}
foreach ([5, "7", "x", null] as $v) {
    $a = new A;
    try { $a->init(new B, $v); echo $a->i, "\n"; } catch (TypeError $e) { echo $e->getMessage(), "\n"; }
    try { $a->init(new A, 1); } catch (TypeError $e) { echo $e->getMessage(), "\n"; }
}
$l = (new ReflectionClass('A'))->newLazyGhost(function ($o) { echo "init\n"; $o->i = 1; });
$l->init($b, 3); var_dump($l->i);
$c = clone $a; $c->text("c"); var_dump($c->s);
$w = unserialize('O:1:"A":1:{s:1:"i";i:4;}'); $w->init($b, 9); $w->text("w"); var_dump($w->i, $w->s);
"#;

const EXPECTED: &str = r#"bool(true)
__set(x) B
__set(i) int
__set(m) int
__set(u) int
object(A)#2 (1) {
  ["x":"A":private]=>
  uninitialized(B)
  ["i"]=>
  uninitialized(int)
  ["s"]=>
  string(2) "t0"
  ["m"]=>
  uninitialized(mixed)
}
__set(x) B
bool(true)
__set(x) B
__set(i) int
__set(m) int
__set(u) int
object(A)#3 (1) {
  ["x":"A":private]=>
  uninitialized(B)
  ["i"]=>
  uninitialized(int)
  ["s"]=>
  string(2) "t1"
  ["m"]=>
  uninitialized(mixed)
}
__set(x) B
bool(true)
__set(x) B
__set(i) int
__set(m) int
__set(u) int
object(A)#2 (1) {
  ["x":"A":private]=>
  uninitialized(B)
  ["i"]=>
  uninitialized(int)
  ["s"]=>
  string(2) "t2"
  ["m"]=>
  uninitialized(mixed)
}
__set(x) B
5
Cannot assign A to property A::$x of type B
7
Cannot assign A to property A::$x of type B
Cannot assign string to property A::$i of type int
Cannot assign A to property A::$x of type B
Cannot assign null to property A::$i of type int
Cannot assign A to property A::$x of type B
init
int(3)
string(1) "c"
int(9)
string(1) "w"
"#;

#[test]
fn a_typed_property_not_set_yet_is_written_past_set() {
    for hot in ["1000", "1"] {
        let out = Command::new(env!("CARGO_BIN_EXE_php"))
            .args(["-n", "-r", SRC.trim_start_matches("<?php")])
            .env("BUZZS_JIT_HOT", hot)
            .output()
            .expect("php runs");
        assert_eq!(String::from_utf8_lossy(&out.stdout), EXPECTED, "hot {hot}");
    }
}
