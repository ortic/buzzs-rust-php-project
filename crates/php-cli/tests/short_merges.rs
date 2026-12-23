// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! `array_merge()` of hashes, `implode()` of no and one piece, `define()`
//! and the callbacks `usort()` and `array_walk()` check themselves: the short
//! ways give what the general ones do. Expected: `/usr/bin/php8.5` with the
//! same options.

use std::path::Path;
use std::process::Command;

fn check(script: &str, expected: &str) {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/short_merges");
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
fn hashes_and_pieces_are_joined() {
    check("merge.php", include_str!("short_merges/merge.out"));
}

#[test]
fn constants_are_defined_once() {
    check("define.php", include_str!("short_merges/define.out"));
}

#[test]
fn a_checked_callback_is_the_one_called() {
    check("callbacks.php", include_str!("short_merges/callbacks.out"));
}

#[test]
fn matches_are_collected_as_one_list_per_group() {
    check("preg.php", include_str!("short_merges/preg.out"));
}

#[test]
fn file_checks_answer_for_every_kind_of_path() {
    check("files.php", include_str!("short_merges/files.out"));
}
