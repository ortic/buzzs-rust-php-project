// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! `[...$a, ...$b]` of arrays with string keys: order, replaced values and
//! their destructors, references, integer keys renumbered, an array unpacked
//! into itself. Expected output from php-src master (`array_unpack/values.out`).

use std::path::PathBuf;
use std::process::Command;

#[test]
fn unpacked_arrays_match_php() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/array_unpack");
    let expected = std::fs::read(dir.join("values.out")).expect("read the expected output");
    for opcache in ["0", "1"] {
        let out = Command::new(env!("CARGO_BIN_EXE_php"))
            .args(["-n", "-d", &format!("opcache.enable_cli={opcache}")])
            .arg(dir.join("values.php"))
            .output()
            .expect("spawn php");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&expected),
            "opcache.enable_cli={opcache}"
        );
    }
}
