// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! Objects freed with what they hold: the order of destructors, the handles
//! the next objects get, cycles found, properties of every kind, more of
//! them than an object's block has room for, a long chain of objects.
//! Expected: `/usr/bin/php8.5` with the same options.

use std::path::Path;
use std::process::Command;

#[test]
fn objects_let_go_of_what_they_hold_as_in_c() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/objects_freed");
    let out = Command::new(env!("CARGO_BIN_EXE_php"))
        .args(["-n", "-d", "display_errors=1", "-d", "html_errors=0"])
        .arg(dir.join("objects.php"))
        .current_dir(&dir)
        .output()
        .expect("run php");
    let shown = String::from_utf8_lossy(&out.stdout).replace(&format!("{}/", dir.display()), "");
    let expected = include_str!("objects_freed/expected.out");
    for (n, (a, b)) in shown.lines().zip(expected.lines()).enumerate() {
        assert_eq!(a, b, "line {}", n + 1);
    }
    assert_eq!(shown, expected);
}
