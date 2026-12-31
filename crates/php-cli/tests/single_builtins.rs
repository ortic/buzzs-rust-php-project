// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! Builtins with a short way of their own, at its edges: the values it
//! takes, those it leaves to the handler, and the state it depends on
//! (`single_builtins/NAME.php`). `NAME.out` is the output of PHP master.

use std::path::Path;
use std::process::Command;

fn as_php(name: &str) {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/single_builtins");
    let expected = std::fs::read(dir.join(format!("{name}.out"))).expect("the expected output");
    for opcache in ["0", "1"] {
        let out = Command::new(env!("CARGO_BIN_EXE_php"))
            .args(["-n", "-d", "memory_limit=1G", "-d"])
            .arg(format!("opcache.enable_cli={opcache}"))
            .arg(dir.join(format!("{name}.php")))
            .output()
            .expect("run the script");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&expected),
            "{name}, opcache.enable_cli={opcache}"
        );
    }
}

/// `error_reporting()`: read and set, and what the handler refuses.
#[test]
fn level() {
    as_php("level");
}

/// `ctype_*()`.
#[test]
fn ctype() {
    as_php("ctype");
}
