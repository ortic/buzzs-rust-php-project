// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! `new` on built-in classes runs the constructor on a method's frame;
//! class loaders registered as `$this->load(...)` and nested `yield from`
//! take short routes. Expected: `/usr/bin/php8.5 -n` with the same options.

use std::path::Path;
use std::process::Command;

fn check(script: &str, expected: &str) {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/builtin_new");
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
fn constructors_of_builtin_classes() {
    check("main.php", include_str!("builtin_new/main.out"));
}

#[test]
fn class_loaders_of_every_kind() {
    check("loaders.php", include_str!("builtin_new/loaders.out"));
}

#[test]
fn nested_yield_from() {
    check("delegate.php", include_str!("builtin_new/delegate.out"));
}

#[test]
fn builtin_methods_from_the_first_call_on() {
    check("methods.php", include_str!("builtin_new/methods.out"));
}
