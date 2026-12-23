// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! Steps of native iterators that are answered from their state without a
//! method call (a directory tree through `RegexIterator`), beside the ones
//! PHP code overrides; the stat functions, `file_get_contents()` and what
//! they leave behind (stat cache, realpath cache, resource numbers).
//! Expected: `/usr/bin/php8.5` with the same options.

use std::path::Path;
use std::process::Command;

fn check(script: &str, expected: &str) {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/quick_iterators");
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
fn a_directory_tree_gives_the_same_entries() {
    check("walk.php", include_str!("quick_iterators/walk.out"));
}

#[test]
fn overridden_steps_are_still_called() {
    check("calls.php", include_str!("quick_iterators/calls.out"));
}

#[test]
fn whole_files_are_read_as_streams_are() {
    check("read.php", include_str!("quick_iterators/read.out"));
}
