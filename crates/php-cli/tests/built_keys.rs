// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! `isset()` and `empty()` with string keys built at run time (no hash yet,
//! numeric-looking, through references) of arrays, strings and objects, and
//! arrays made around the sizes their blocks grow at.
//! Expected: `/usr/bin/php8.5` with the same options.

use std::path::Path;
use std::process::Command;

#[test]
fn built_keys_and_block_sizes_behave_as_in_c() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/built_keys");
    let out = Command::new(env!("CARGO_BIN_EXE_php"))
        .args(["-n", "-d", "display_errors=1", "-d", "html_errors=0"])
        .arg(dir.join("keys.php"))
        .current_dir(&dir)
        .output()
        .expect("run php");
    let shown = String::from_utf8_lossy(&out.stdout).replace(&format!("{}/", dir.display()), "");
    let expected = include_str!("built_keys/expected.out");
    for (n, (a, b)) in shown.lines().zip(expected.lines()).enumerate() {
        assert_eq!(a, b, "line {}", n + 1);
    }
    assert_eq!(shown, expected);
}
