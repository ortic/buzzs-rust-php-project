// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! Constant expressions are evaluated from their syntax tree
//! (`zend_ast_evaluate` in Zend/zend_ast.c), not compiled: unary plus and
//! minus are `0 + x` and `-1 * x`, operands keep their order, and the
//! deprecations of compiling an expression are not reported. The outputs
//! are PHP 8.5's.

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

/// The operand types of the errors.
#[test]
fn unary_plus_and_minus() {
    assert_eq!(
        run(r#"<?php
const K = 'self';
class T { const C = -K; const D = +K; const E = -'abc'; const F = -T::G; const G = 'x'; public $p = -K; const H = K; const I = -self::H; }
foreach (['C','D','E','F','I'] as $c) try { constant("T::$c"); } catch (Error $e) { echo $e->getMessage(), "\n"; }
function f($a = -K) {} try { f(); } catch (Error $e) { echo $e->getMessage(), "\n"; }
function g($a = -'x') {} try { g(); } catch (Error $e) { echo $e->getMessage(), "\n"; }
try { new T; } catch (Error $e) { echo $e->getMessage(), "\n"; }
try { echo -K; } catch (Error $e) { echo $e->getMessage(), "\n"; }
"#),
        r#"Unsupported operand types: int * string
Unsupported operand types: int + string
Unsupported operand types: int * string
Unsupported operand types: int * string
Unsupported operand types: int * string
Unsupported operand types: int * string
Unsupported operand types: int * string
Unsupported operand types: int * string
Unsupported operand types: string * int
"#
    );
}

/// Commutative operators.
#[test]
fn operands_keep_their_order() {
    assert_eq!(
        run(r#"<?php
const K = 'self'; const A = [1];
class T { const C = 2 * K; const D = 2 * A; const E = 1 | K; const F = 1 & A; const G = 2 ^ K; const H = K * 2; const I = 2 + K; const J = 3 * (K); }
foreach (['C','D','E','F','G','H','I','J'] as $c) try { constant("T::$c"); } catch (Error $e) { echo $e->getMessage(), "\n"; }
try { echo 2 * K; } catch (Error $e) { echo $e->getMessage(), "\n"; }
"#),
        r#"Unsupported operand types: int * string
Unsupported operand types: int * array
Unsupported operand types: int | string
Unsupported operand types: int & array
Unsupported operand types: int ^ string
Unsupported operand types: string * int
Unsupported operand types: int + string
Unsupported operand types: int * string
Unsupported operand types: string * int
"#
    );
}

/// `0 + -0.0` is `0.0`; compiled code multiplies.
#[test]
fn unary_plus_of_negative_zero() {
    assert_eq!(
        run(r#"<?php
const Z = -0.0; const Y = +Z; const M = -Z;
class T { const P = +Z; const Q = +self::R; const R = -0.0; public $p = +Z; }
function f($a = +Z) { return $a; }
#[Attribute] class A { function __construct(public $v) {} }
#[A(+Z)] function g() {}
$z = -0.0;
var_dump(Y, M, T::P, T::Q, (new T)->p, f(), (new ReflectionFunction('g'))->getAttributes()[0]->newInstance()->v, +$z, +Z);
"#),
        r#"float(0)
float(0)
float(0)
float(0)
float(0)
float(0)
float(0)
float(-0)
float(-0)
"#
    );
}

/// No deprecation before the error.
#[test]
fn backticks_in_a_constant() {
    assert_eq!(
        run(r#"<?php
const A = `echo hi`;
"#),
        r#"
Fatal error: Constant expression contains invalid operations in Standard input code on line 2
"#
    );
}

/// No deprecation before the error.
#[test]
fn dollar_brace_in_a_default() {
    assert_eq!(
        run(r#"<?php
function f($a = "${b}") {}
"#),
        r#"
Fatal error: Constant expression contains invalid operations in Standard input code on line 2
"#
    );
}

/// A closure's body is ordinary code.
#[test]
fn backticks_in_a_closure_in_a_constant() {
    assert_eq!(
        run(r#"<?php
const A = static function () { return `echo hi`; };
echo (A)();
"#),
        r#"
Deprecated: The backtick (`) operator is deprecated, use shell_exec() instead in Standard input code on line 2
hi
"#
    );
}

/// `zend_ensure_valid_class_fetch_type`.
#[test]
fn parent_in_a_default_outside_a_class() {
    assert_eq!(
        run(r#"<?php
function f($a = parent::class) {}
echo "ok";
"#),
        r#"
Fatal error: Cannot use "parent" when no class scope is active in Standard input code on line 2
"#
    );
}

/// `zend_ensure_valid_class_fetch_type` comes first.
#[test]
fn static_in_a_default_outside_a_class() {
    assert_eq!(
        run(r#"<?php
function f($a = static::class) {}
echo "ok";
"#),
        r#"
Fatal error: Cannot use "static" when no class scope is active in Standard input code on line 2
"#
    );
}

/// The scope is active here.
#[test]
fn static_in_a_default_in_a_class() {
    assert_eq!(
        run(r#"<?php
class C { function f($a = static::class) {} }
echo "ok";
"#),
        r#"
Fatal error: static::class cannot be used for compile-time class name resolution in Standard input code on line 2
"#
    );
}
