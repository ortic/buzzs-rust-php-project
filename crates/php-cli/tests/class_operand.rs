// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! A class named by a constant expression (`zend_compile_class_ref`):
//! `new ("A")`, `new (self::class)`, `$x instanceof ("A")`, `"A"::K`,
//! `("A")::class`, also in constant expressions, and the errors of what
//! names none. Expected output: `/usr/bin/php8.5 -n`.

use std::io::Write;
use std::process::{Command, Stdio};

const SRC: &str = r##"<?php
namespace A\B;
class P { static function who() { return static::class; } }
class C extends P {
    const K = 7; const N = 'A\B\C';
    static $s = 8;
    public $v;
    function __construct($v = 1) { $this->v = $v; }
    static function f() { return 9; }
    function t() {
        return [new ('A\B\C')(5), new ('\A\B\C'), new ('A\\' . 'B\C'), new (self::class), new (C::class)(6),
            new (__CLASS__)(7), new (self::N), new (parent::class), new (static::class),
            (new ('A\B\C')(v: 4))->v, new ('stdClass'),
            $this instanceof ('A\B\C'), $this instanceof ('A\B' . '\P'), $this instanceof (self::class),
            $this instanceof (parent::class), $this instanceof (C::class), $this instanceof ('Nope'), $this instanceof ('C'),
            5 instanceof $this, null instanceof ('A\B\C'),
            'A\B\C'::K, ('\A\B\C')::K, (self::class)::K, (C::N)::K, ('A\B\C')::{'K'},
            'A\B\C'::f(), 'A\B\C'::$s, ('A\B\C')::class, ('self')::class, ('parent')::class, ('static')::class, \self::class,
            [new ('A\B\C'), 'who']()];
    }
}
var_dump((new C)->t());
function g($a = new ('A\B\C')(2), $b = new (C::class)(3), $c = ('A\B\C')::K, $d = 'A\B\C'::K) { var_dump($a, $b, $c, $d); }
g();
foreach (['new ("Nope")', 'new ("")', 'new ("C")', 'new ("self")', 'new ("\self")', 'new ("sta" . "tic")', 'new (5)', 'new (null)', 'new ([])',
    '$o instanceof ("self")', '$o instanceof (5)', '("self")::K', '("parent")::f()', '("static")::$s', '(5)::K', '(1.5)::f()', '("Nope")::K',
    '("self")::class', '("static")::class', '(5)::class', '(1 . 2)::K'] as $e) {
    echo $e, ': ';
    system(escapeshellarg(PHP_BINARY) . ' -n -d display_errors=1 -d html_errors=0 -r ' . escapeshellarg('class C { const K = 1; } $o = new C; var_dump(' . $e . ');') . ' 2>&1');
}
"##;

const EXPECTED: &str = r##"array(33) {
  [0]=>
  object(A\B\C)#2 (1) {
    ["v"]=>
    int(5)
  }
  [1]=>
  object(A\B\C)#3 (1) {
    ["v"]=>
    int(1)
  }
  [2]=>
  object(A\B\C)#4 (1) {
    ["v"]=>
    int(1)
  }
  [3]=>
  object(A\B\C)#5 (1) {
    ["v"]=>
    int(1)
  }
  [4]=>
  object(A\B\C)#6 (1) {
    ["v"]=>
    int(6)
  }
  [5]=>
  object(A\B\C)#7 (1) {
    ["v"]=>
    int(7)
  }
  [6]=>
  object(A\B\C)#8 (1) {
    ["v"]=>
    int(1)
  }
  [7]=>
  object(A\B\P)#9 (0) {
  }
  [8]=>
  object(A\B\C)#10 (1) {
    ["v"]=>
    int(1)
  }
  [9]=>
  int(4)
  [10]=>
  object(stdClass)#11 (0) {
  }
  [11]=>
  bool(true)
  [12]=>
  bool(true)
  [13]=>
  bool(true)
  [14]=>
  bool(true)
  [15]=>
  bool(true)
  [16]=>
  bool(false)
  [17]=>
  bool(false)
  [18]=>
  bool(false)
  [19]=>
  bool(false)
  [20]=>
  int(7)
  [21]=>
  int(7)
  [22]=>
  int(7)
  [23]=>
  int(7)
  [24]=>
  int(7)
  [25]=>
  int(9)
  [26]=>
  int(8)
  [27]=>
  string(5) "A\B\C"
  [28]=>
  string(5) "A\B\C"
  [29]=>
  string(5) "A\B\P"
  [30]=>
  string(5) "A\B\C"
  [31]=>
  string(5) "A\B\C"
  [32]=>
  string(5) "A\B\C"
}
object(A\B\C)#11 (1) {
  ["v"]=>
  int(2)
}
object(A\B\C)#10 (1) {
  ["v"]=>
  int(3)
}
int(7)
int(7)
new ("Nope"): 
Fatal error: Uncaught Error: Class "Nope" not found in Command line code:1
Stack trace:
#0 {main}
  thrown in Command line code on line 1
new (""): 
Fatal error: Uncaught Error: Class "" not found in Command line code:1
Stack trace:
#0 {main}
  thrown in Command line code on line 1
new ("C"): object(C)#2 (0) {
}
new ("self"): 
Fatal error: '\self' is an invalid class name in Command line code on line 1
Stack trace:
#0 {main}
new ("\self"): 
Fatal error: '\self' is an invalid class name in Command line code on line 1
Stack trace:
#0 {main}
new ("sta" . "tic"): 
Fatal error: '\static' is an invalid class name in Command line code on line 1
Stack trace:
#0 {main}
new (5): 
Fatal error: Illegal class name in Command line code on line 1
Stack trace:
#0 {main}
new (null): 
Fatal error: Illegal class name in Command line code on line 1
Stack trace:
#0 {main}
new ([]): 
Fatal error: Illegal class name in Command line code on line 1
Stack trace:
#0 {main}
$o instanceof ("self"): 
Fatal error: '\self' is an invalid class name in Command line code on line 1
Stack trace:
#0 {main}
$o instanceof (5): 
Fatal error: Illegal class name in Command line code on line 1
Stack trace:
#0 {main}
("self")::K: 
Fatal error: '\self' is an invalid class name in Command line code on line 1
Stack trace:
#0 {main}
("parent")::f(): 
Fatal error: '\parent' is an invalid class name in Command line code on line 1
Stack trace:
#0 {main}
("static")::$s: 
Fatal error: '\static' is an invalid class name in Command line code on line 1
Stack trace:
#0 {main}
(5)::K: 
Fatal error: Illegal class name in Command line code on line 1
Stack trace:
#0 {main}
(1.5)::f(): 
Fatal error: Illegal class name in Command line code on line 1
Stack trace:
#0 {main}
("Nope")::K: 
Fatal error: Uncaught Error: Class "Nope" not found in Command line code:1
Stack trace:
#0 {main}
  thrown in Command line code on line 1
("self")::class: 
Fatal error: Uncaught Error: Cannot use "self" in the global scope in Command line code:1
Stack trace:
#0 {main}
  thrown in Command line code on line 1
("static")::class: 
Fatal error: Uncaught Error: Cannot use "static" in the global scope in Command line code:1
Stack trace:
#0 {main}
  thrown in Command line code on line 1
(5)::class: 
Fatal error: Illegal class name in Command line code on line 1
Stack trace:
#0 {main}
(1 . 2)::K: 
Fatal error: Uncaught Error: Class "12" not found in Command line code:1
Stack trace:
#0 {main}
  thrown in Command line code on line 1
"##;

#[test]
fn constant_class_operands() {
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
