// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! `pack()`'s number conversions (`zval_try_get_long()`,
//! `zval_try_get_double()`), `version_compare()` of odd strings and what the
//! error of a variadic argument is called.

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
fn numbers_of_strings_keep_their_value() {
    // The values are PHP 8.5's; its master adds the diagnostics.
    let out = run(r#"<?php foreach ([["E", " -0"], ["E", "-0"], ["J", null], ["J", true], ["J", "12 "], ["C", 300]] as $x) {
    echo bin2hex(pack(...$x)), "\n";
}"#);
    assert_eq!(
        out,
        "8000000000000000\n8000000000000000\n0000000000000000\n0000000000000001\n000000000000000c\n2c\n"
    );
}

#[test]
fn a_value_that_is_no_number_names_its_format_code() {
    let out = run(r#"<?php foreach ([["N", "x"], ["a2d", "ab", []]] as $x) {
    try { pack(...$x); } catch (TypeError $e) { echo $e->getMessage(), "\n"; }
}"#);
    assert_eq!(
        out,
        "pack(): Argument #2 must be of type int for format code 'N', string given\n\
         pack(): Argument #3 must be of type float for format code 'd', array given\n"
    );
}

#[test]
fn versions_of_only_separators_are_empty() {
    let out = run(r##"<?php foreach ([["#1.2", "1.2"], [".", "1"], [".", "."], ["#", "#"], ["1.0\0rc1", "1.0RC1"]] as [$a, $b]) {
    echo version_compare($a, $b), " ", version_compare($b, $a), "\n";
}"##);
    assert_eq!(out, "0 0\n-1 1\n0 0\n0 0\n0 0\n");
}
