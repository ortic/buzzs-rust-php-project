// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! `array_key_exists($name, $GLOBALS)`, which does not copy the whole
//! symbol table for the one entry it asks for, by its op and as a call;
//! other uses of `$GLOBALS` see all of it. Expected output from
//! `php8.5 -n`.

use std::process::Command;

const SCRIPT: &str = r#"<?php
namespace {
$set = 1; $null = null; $ref = &$set; ${'12'} = 'numeric'; $gone = 1; unset($gone); $obj = new stdClass;
function direct($n) { return array_key_exists($n, $GLOBALS); }
function show(...$a) { foreach ($a as $v) { echo $v === true ? 'y' : ($v === false ? 'n' : $v); } echo "\n"; }
}
namespace N {
function called($n) { return array_key_exists($n, $GLOBALS); }
function pre($p, $n) { return isset($GLOBALS[$p . $n]) || array_key_exists($p . $n, $GLOBALS); }
function named($n) { return array_key_exists(array: $GLOBALS, key: $n); }
function other($n) { return in_array($n, $GLOBALS, true); }
}
namespace {
foreach (['set', 'null', 'ref', '12', 12, '012', 'gone', 'none', 'GLOBALS', '', 1.0, true, '_GET'] as $n) {
    show(direct($n), N\called($n), N\named($n), N\pre('', $n));
}
show(array_key_exists('null', $GLOBALS), array_key_exists('nil', $GLOBALS), array_key_exists(12, $GLOBALS), array_key_exists('12', $GLOBALS));
show(N\other(null), count($GLOBALS) > 10);
set_error_handler(function ($no, $m) { echo $m, "\n"; return true; });
foreach (['direct', 'N\called'] as $f) { try { $f([]); } catch (TypeError $e) { echo $e->getMessage(), "\n"; } }
function undef() { return array_key_exists($u, $GLOBALS); }
show(undef());
$fn = 'array_key_exists'; show($fn('null', $GLOBALS), $fn('nil', $GLOBALS));
eval('namespace M; function array_key_exists($k, $a) { return count($a) > 5; } \show(array_key_exists("nil", $GLOBALS));');
function loc() { $loc = 1; return [array_key_exists('loc', $GLOBALS), array_key_exists('obj', $GLOBALS)]; }
show(...loc());
}
"#;

const EXPECTED: &str = r#"yyyy
yyyy
yyyy
yyyy
yyyy
nnnn
nnnn
nnnn
nnnn
nnnn
nnnn
nnnn
yyyy
ynyy
yy
Cannot access offset of type array on array
array_key_exists(): Argument #1 ($key) must be a valid array offset type
Undefined variable $u
n
yn
y
ny
"#;

#[test]
fn a_key_of_globals_is_asked_as_of_a_copy() {
    let out = Command::new(env!("CARGO_BIN_EXE_php"))
        .args(["-n", "-r", SCRIPT.trim_start_matches("<?php")])
        .output()
        .expect("run php");
    assert_eq!(String::from_utf8_lossy(&out.stdout), EXPECTED);
}
