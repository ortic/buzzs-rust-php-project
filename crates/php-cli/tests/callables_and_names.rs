// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! Calls of first-class callables (`f(...)`, `$o->m(...)`): they run the
//! function itself, with its static variables, and the call holds the
//! closure (`ZEND_CALL_FAKE_CLOSURE`). Reads of a property by a name the
//! code computes and by `__get()`: from every scope, twice each (the second
//! read is answered from what the first one found). Static calls by a computed
//! name and `__callStatic()`. Expected output from php-src master (`callables_and_names/*.out`).

use std::path::PathBuf;
use std::process::Command;

fn matches_php(name: &str) {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/callables_and_names");
    let expected =
        std::fs::read(dir.join(format!("{name}.out"))).expect("read the expected output");
    for opcache in ["0", "1"] {
        let out = Command::new(env!("CARGO_BIN_EXE_php"))
            .args(["-n", "-d", &format!("opcache.enable_cli={opcache}")])
            .arg(dir.join(format!("{name}.php")))
            .output()
            .expect("spawn php");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&expected),
            "{name}, opcache.enable_cli={opcache}"
        );
    }
}

#[test]
fn a_first_class_callable_runs_the_function_and_is_held_by_the_call() {
    matches_php("callables");
}

#[test]
fn reads_by_a_computed_name_and_by_get_match_php() {
    matches_php("names");
}

#[test]
fn static_calls_by_name_and_by_call_static_match_php() {
    matches_php("statics");
}
