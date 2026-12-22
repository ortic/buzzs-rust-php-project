// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! `new $class(...)` at one site for many classes: with and without a
//! constructor, abstract, private, throwing, builtin, autoloaded and
//! missing ones. Expected output: `/usr/bin/php8.5 -n`.

use std::io::Write;
use std::process::{Command, Stdio};

const SRC: &str = r##"<?php
interface I {} abstract class Ab {} enum En { case A; } trait T {}
class Plain { public $p = [1]; } class Late { public $c = self::X . K; const X = 'x'; }
class Ctor { public $v; function __construct($v = 'd', ...$r) { $this->v = [$v, count($r)]; } }
class Priv { private function __construct() { echo "priv\n"; } static function mk() { $c = static::class; return new $c; } } class PrivSub extends Priv {}
class Prot { protected function __construct(public int $x = 1) {} static function mk($n) { return new $n(5); } } class ProtSub extends Prot {}
class Thr { function __construct() { throw new Exception("ctor"); } function __destruct() { echo "never\n"; } }
class Dst { function __construct(public $n) {} function __destruct() { echo "~{$this->n} "; } }
class Ty { function __construct(int $i) { var_dump($i); } }
class St { public static $n = 0; public ?St $next = null; function __construct(int $d = 0) { self::$n++; if ($d) { $c = $this::class; $this->next = new $c($d - 1); } } }
class Rf { function __construct(&$r) { $r .= '!'; } }
define('K', 'k'); spl_autoload_register(function ($c) { echo "[$c]"; if ($c === 'Auto') { eval('class Auto { function __construct(public $z = 3) {} }'); } });
function mk($c, ...$a) { try { return new $c(...$a); } catch (Throwable $e) { return get_class($e) . ': ' . $e->getMessage(); } }
function mk0($c) { try { return new $c; } catch (Throwable $e) { return get_class($e) . ': ' . $e->getMessage(); } }
function mk1($c, $x) { try { return new $c($x); } catch (Throwable $e) { return get_class($e) . ': ' . $e->getMessage(); } }
for ($i = 0; $i < 3; $i++) {
    foreach (['Plain', 'plain', '\Plain', 'Late', 'Ctor', 'I', 'Ab', 'En', 'T', 'Priv', 'PrivSub', 'Prot', 'Thr', 'Ty', 'St', 'Rf', 'Auto', 'Nope', 'stdClass', 'ArrayObject', 'Exception', 'Closure', 'DateTime', new Ctor(1), 5, null] as $c) {
        foreach ([mk0($c), mk1($c, '7'), mk($c, 'a', 2, 3)] as $o) echo is_object($o) ? get_class($o) . ':' . ($o instanceof DateTime || $o instanceof Exception ? '' : json_encode($o)) : var_export($o, true), ' ';
        echo "\n";
    }
    echo get_class(Priv::mk()), json_encode(Prot::mk('ProtSub')), json_encode(Prot::mk('Prot')), "\n";
    $n = 'Dst'; new $n(1); $k = new $n(2); $k = new $n(3); mk1('Dst', 4); unset($k); echo "\n";
    $n = 'St'; new $n(3); echo St::$n, "\n"; $s = 'r'; $n = 'Rf'; new $n($s); echo $s, "\n";
    echo json_encode(new ('Ct' . 'or')(v: 'named')), json_encode(new (get_class($c ?? new Ctor))(1, 2)), "\n";
}
"##;

const EXPECTED: &str = r##"Plain:{"p":[1]} Plain:{"p":[1]} Plain:{"p":[1]} 
Plain:{"p":[1]} Plain:{"p":[1]} Plain:{"p":[1]} 
Plain:{"p":[1]} Plain:{"p":[1]} Plain:{"p":[1]} 
Late:{"c":"xk"} Late:{"c":"xk"} Late:{"c":"xk"} 
Ctor:{"v":["d",0]} Ctor:{"v":["7",0]} Ctor:{"v":["a",2]} 
'Error: Cannot instantiate interface I' 'Error: Cannot instantiate interface I' 'Error: Cannot instantiate interface I' 
'Error: Cannot instantiate abstract class Ab' 'Error: Cannot instantiate abstract class Ab' 'Error: Cannot instantiate abstract class Ab' 
'Error: Cannot instantiate enum En' 'Error: Cannot instantiate enum En' 'Error: Cannot instantiate enum En' 
'Error: Cannot instantiate trait T' 'Error: Cannot instantiate trait T' 'Error: Cannot instantiate trait T' 
'Error: Call to private Priv::__construct() from global scope' 'Error: Call to private Priv::__construct() from global scope' 'Error: Call to private Priv::__construct() from global scope' 
'Error: Call to private Priv::__construct() from global scope' 'Error: Call to private Priv::__construct() from global scope' 'Error: Call to private Priv::__construct() from global scope' 
'Error: Call to protected Prot::__construct() from global scope' 'Error: Call to protected Prot::__construct() from global scope' 'Error: Call to protected Prot::__construct() from global scope' 
'Exception: ctor' 'Exception: ctor' 'Exception: ctor' 
int(7)
'ArgumentCountError: Too few arguments to function Ty::__construct(), 0 passed in Standard input code on line 14 and exactly 1 expected' Ty:{} 'TypeError: Ty::__construct(): Argument #1 ($i) must be of type int, string given, called in Standard input code on line 13' 
St:{"next":null} St:{"next":{"next":{"next":{"next":{"next":{"next":{"next":{"next":null}}}}}}}} 'TypeError: St::__construct(): Argument #1 ($d) must be of type int, string given, called in Standard input code on line 13' 
'ArgumentCountError: Too few arguments to function Rf::__construct(), 0 passed in Standard input code on line 14 and exactly 1 expected' Rf:{} Rf:{} 
[Auto]Auto:{"z":3} Auto:{"z":"7"} Auto:{"z":"a"} 
[Nope][Nope][Nope]'Error: Class "Nope" not found' 'Error: Class "Nope" not found' 'Error: Class "Nope" not found' 
stdClass:{} stdClass:{} stdClass:{} 
ArrayObject:{} 'TypeError: ArrayObject::__construct(): Argument #1 ($array) must be of type array, string given' 'TypeError: ArrayObject::__construct(): Argument #1 ($array) must be of type array, string given' 
Exception: Exception: 'TypeError: Exception::__construct(): Argument #3 ($previous) must be of type ?Throwable, int given' 
'Error: Instantiation of class Closure is not allowed' 'Error: Instantiation of class Closure is not allowed' 'Error: Instantiation of class Closure is not allowed' 
DateTime: 'DateMalformedStringException: Failed to parse time string (7) at position 0 (7): Unexpected character' 'ArgumentCountError: DateTime::__construct() expects at most 2 arguments, 3 given' 
Ctor:{"v":["d",0]} Ctor:{"v":["7",0]} Ctor:{"v":["a",2]} 
'Error: Class name must be a valid object or a string' 'Error: Class name must be a valid object or a string' 'Error: Class name must be a valid object or a string' 
'Error: Class name must be a valid object or a string' 'Error: Class name must be a valid object or a string' 'Error: Class name must be a valid object or a string' 
priv
Priv{"x":5}{"x":5}
~1 ~2 ~4 ~3 
13
r!
{"v":["named",0]}{"v":[1,1]}
Plain:{"p":[1]} Plain:{"p":[1]} Plain:{"p":[1]} 
Plain:{"p":[1]} Plain:{"p":[1]} Plain:{"p":[1]} 
Plain:{"p":[1]} Plain:{"p":[1]} Plain:{"p":[1]} 
Late:{"c":"xk"} Late:{"c":"xk"} Late:{"c":"xk"} 
Ctor:{"v":["d",0]} Ctor:{"v":["7",0]} Ctor:{"v":["a",2]} 
'Error: Cannot instantiate interface I' 'Error: Cannot instantiate interface I' 'Error: Cannot instantiate interface I' 
'Error: Cannot instantiate abstract class Ab' 'Error: Cannot instantiate abstract class Ab' 'Error: Cannot instantiate abstract class Ab' 
'Error: Cannot instantiate enum En' 'Error: Cannot instantiate enum En' 'Error: Cannot instantiate enum En' 
'Error: Cannot instantiate trait T' 'Error: Cannot instantiate trait T' 'Error: Cannot instantiate trait T' 
'Error: Call to private Priv::__construct() from global scope' 'Error: Call to private Priv::__construct() from global scope' 'Error: Call to private Priv::__construct() from global scope' 
'Error: Call to private Priv::__construct() from global scope' 'Error: Call to private Priv::__construct() from global scope' 'Error: Call to private Priv::__construct() from global scope' 
'Error: Call to protected Prot::__construct() from global scope' 'Error: Call to protected Prot::__construct() from global scope' 'Error: Call to protected Prot::__construct() from global scope' 
'Exception: ctor' 'Exception: ctor' 'Exception: ctor' 
int(7)
'ArgumentCountError: Too few arguments to function Ty::__construct(), 0 passed in Standard input code on line 14 and exactly 1 expected' Ty:{} 'TypeError: Ty::__construct(): Argument #1 ($i) must be of type int, string given, called in Standard input code on line 13' 
St:{"next":null} St:{"next":{"next":{"next":{"next":{"next":{"next":{"next":{"next":null}}}}}}}} 'TypeError: St::__construct(): Argument #1 ($d) must be of type int, string given, called in Standard input code on line 13' 
'ArgumentCountError: Too few arguments to function Rf::__construct(), 0 passed in Standard input code on line 14 and exactly 1 expected' Rf:{} Rf:{} 
Auto:{"z":3} Auto:{"z":"7"} Auto:{"z":"a"} 
[Nope][Nope][Nope]'Error: Class "Nope" not found' 'Error: Class "Nope" not found' 'Error: Class "Nope" not found' 
stdClass:{} stdClass:{} stdClass:{} 
ArrayObject:{} 'TypeError: ArrayObject::__construct(): Argument #1 ($array) must be of type array, string given' 'TypeError: ArrayObject::__construct(): Argument #1 ($array) must be of type array, string given' 
Exception: Exception: 'TypeError: Exception::__construct(): Argument #3 ($previous) must be of type ?Throwable, int given' 
'Error: Instantiation of class Closure is not allowed' 'Error: Instantiation of class Closure is not allowed' 'Error: Instantiation of class Closure is not allowed' 
DateTime: 'DateMalformedStringException: Failed to parse time string (7) at position 0 (7): Unexpected character' 'ArgumentCountError: DateTime::__construct() expects at most 2 arguments, 3 given' 
Ctor:{"v":["d",0]} Ctor:{"v":["7",0]} Ctor:{"v":["a",2]} 
'Error: Class name must be a valid object or a string' 'Error: Class name must be a valid object or a string' 'Error: Class name must be a valid object or a string' 
'Error: Class name must be a valid object or a string' 'Error: Class name must be a valid object or a string' 'Error: Class name must be a valid object or a string' 
priv
Priv{"x":5}{"x":5}
~1 ~2 ~4 ~3 
26
r!
{"v":["named",0]}{"v":[1,1]}
Plain:{"p":[1]} Plain:{"p":[1]} Plain:{"p":[1]} 
Plain:{"p":[1]} Plain:{"p":[1]} Plain:{"p":[1]} 
Plain:{"p":[1]} Plain:{"p":[1]} Plain:{"p":[1]} 
Late:{"c":"xk"} Late:{"c":"xk"} Late:{"c":"xk"} 
Ctor:{"v":["d",0]} Ctor:{"v":["7",0]} Ctor:{"v":["a",2]} 
'Error: Cannot instantiate interface I' 'Error: Cannot instantiate interface I' 'Error: Cannot instantiate interface I' 
'Error: Cannot instantiate abstract class Ab' 'Error: Cannot instantiate abstract class Ab' 'Error: Cannot instantiate abstract class Ab' 
'Error: Cannot instantiate enum En' 'Error: Cannot instantiate enum En' 'Error: Cannot instantiate enum En' 
'Error: Cannot instantiate trait T' 'Error: Cannot instantiate trait T' 'Error: Cannot instantiate trait T' 
'Error: Call to private Priv::__construct() from global scope' 'Error: Call to private Priv::__construct() from global scope' 'Error: Call to private Priv::__construct() from global scope' 
'Error: Call to private Priv::__construct() from global scope' 'Error: Call to private Priv::__construct() from global scope' 'Error: Call to private Priv::__construct() from global scope' 
'Error: Call to protected Prot::__construct() from global scope' 'Error: Call to protected Prot::__construct() from global scope' 'Error: Call to protected Prot::__construct() from global scope' 
'Exception: ctor' 'Exception: ctor' 'Exception: ctor' 
int(7)
'ArgumentCountError: Too few arguments to function Ty::__construct(), 0 passed in Standard input code on line 14 and exactly 1 expected' Ty:{} 'TypeError: Ty::__construct(): Argument #1 ($i) must be of type int, string given, called in Standard input code on line 13' 
St:{"next":null} St:{"next":{"next":{"next":{"next":{"next":{"next":{"next":{"next":null}}}}}}}} 'TypeError: St::__construct(): Argument #1 ($d) must be of type int, string given, called in Standard input code on line 13' 
'ArgumentCountError: Too few arguments to function Rf::__construct(), 0 passed in Standard input code on line 14 and exactly 1 expected' Rf:{} Rf:{} 
Auto:{"z":3} Auto:{"z":"7"} Auto:{"z":"a"} 
[Nope][Nope][Nope]'Error: Class "Nope" not found' 'Error: Class "Nope" not found' 'Error: Class "Nope" not found' 
stdClass:{} stdClass:{} stdClass:{} 
ArrayObject:{} 'TypeError: ArrayObject::__construct(): Argument #1 ($array) must be of type array, string given' 'TypeError: ArrayObject::__construct(): Argument #1 ($array) must be of type array, string given' 
Exception: Exception: 'TypeError: Exception::__construct(): Argument #3 ($previous) must be of type ?Throwable, int given' 
'Error: Instantiation of class Closure is not allowed' 'Error: Instantiation of class Closure is not allowed' 'Error: Instantiation of class Closure is not allowed' 
DateTime: 'DateMalformedStringException: Failed to parse time string (7) at position 0 (7): Unexpected character' 'ArgumentCountError: DateTime::__construct() expects at most 2 arguments, 3 given' 
Ctor:{"v":["d",0]} Ctor:{"v":["7",0]} Ctor:{"v":["a",2]} 
'Error: Class name must be a valid object or a string' 'Error: Class name must be a valid object or a string' 'Error: Class name must be a valid object or a string' 
'Error: Class name must be a valid object or a string' 'Error: Class name must be a valid object or a string' 'Error: Class name must be a valid object or a string' 
priv
Priv{"x":5}{"x":5}
~1 ~2 ~4 ~3 
39
r!
{"v":["named",0]}{"v":[1,1]}
"##;

#[test]
fn objects_of_a_class_in_a_variable() {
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
