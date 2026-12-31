// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! Statements of ordinary PHP that are run where their values are: casts, `==`
//! of strings, dynamic properties, `clone`, `extract()`, references.
//! Expected: `/usr/bin/php8.5 -n` with the same options (the error for a
//! property without a set hook as php-src master words it).

use std::path::Path;
use std::process::Command;

fn check(name: &str, expected: &str) {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/ordinary_statements");
    let out = Command::new(env!("CARGO_BIN_EXE_php"))
        .args(["-n", "-d", "display_errors=1", "-d", "html_errors=0"])
        .arg(name)
        .current_dir(&dir)
        .output()
        .expect("run php");
    let shown = String::from_utf8_lossy(&out.stdout);
    for (n, (a, b)) in shown.lines().zip(expected.lines()).enumerate() {
        assert_eq!(a, b, "{name}, line {}", n + 1);
    }
    assert_eq!(shown, expected, "{name}");
}

#[test]
fn casts() {
    check("casts.php", include_str!("ordinary_statements/casts.out"));
}

#[test]
fn equal_strings() {
    check("equal.php", include_str!("ordinary_statements/equal.out"));
}

#[test]
fn dynamic_properties() {
    check(
        "dynamic.php",
        include_str!("ordinary_statements/dynamic.out"),
    );
}

#[test]
fn clones() {
    check("clone.php", include_str!("ordinary_statements/clone.out"));
}

#[test]
fn undefined_values() {
    check(
        "undefined.php",
        include_str!("ordinary_statements/undefined.out"),
    );
}

#[test]
fn reading_properties() {
    check(
        "reading.php",
        include_str!("ordinary_statements/reading.out"),
    );
}

#[test]
fn references_and_calls() {
    check("refs.php", include_str!("ordinary_statements/refs.out"));
}

#[test]
fn answers_and_reads() {
    check(
        "answers.php",
        include_str!("ordinary_statements/answers.out"),
    );
}

#[test]
fn arguments_of_unknown_functions() {
    check(
        "arguments.php",
        include_str!("ordinary_statements/arguments.out"),
    );
}

#[test]
fn foreach_over_generators_and_iterators() {
    check(
        "iterating.php",
        include_str!("ordinary_statements/iterating.out"),
    );
}
