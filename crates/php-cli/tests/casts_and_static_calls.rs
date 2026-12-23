// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! Casts of values that need none, objects turned into arrays and back,
//! `error_reporting()` and its INI value, and the first call of a static
//! call site beside the ones after it (visibility, the called scope,
//! `$this`, magic methods, the errors). Property sites that see one class
//! after another, constructors, typed parameters taken by reference.
//! Expected: `/usr/bin/php8.5` with the same options.

use std::path::Path;
use std::process::Command;

fn check(script: &str, expected: &str) {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/casts_and_static_calls");
    let out = Command::new(env!("CARGO_BIN_EXE_php"))
        .args(["-n", "-d", "display_errors=1", "-d", "html_errors=0"])
        .arg(dir.join(script))
        .current_dir(&dir)
        .output()
        .expect("run php");
    let shown = String::from_utf8_lossy(&out.stdout).replace(&format!("{}/", dir.display()), "");
    for (n, (a, b)) in shown.lines().zip(expected.lines()).enumerate() {
        assert_eq!(a, b, "{script}, line {}", n + 1);
    }
    assert_eq!(shown, expected);
}

#[test]
fn casts_give_what_c_gives() {
    check(
        "casts.php",
        include_str!("casts_and_static_calls/casts.out"),
    );
}

#[test]
fn error_reporting_sets_the_level_and_its_directive() {
    check(
        "level.php",
        include_str!("casts_and_static_calls/level.out"),
    );
}

#[test]
fn a_static_call_finds_the_same_method_the_first_time() {
    check(
        "statics.php",
        include_str!("casts_and_static_calls/statics.out"),
    );
}

#[test]
fn property_sites_and_constructors_follow_the_class() {
    check(
        "props.php",
        include_str!("casts_and_static_calls/props.out"),
    );
}
