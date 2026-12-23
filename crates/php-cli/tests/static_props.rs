// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! A static property fetched through `static` or a class in a variable is
//! kept per class, reflection getters are answered from the object, and
//! delegating generators read their state in turns. Expected:
//! `/usr/bin/php8.5 -n` with the same options.

use std::path::Path;
use std::process::Command;

fn check(script: &str, expected: &str) {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/static_props");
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
fn a_kept_static_property_is_the_called_classs() {
    check("main.php", include_str!("static_props/main.out"));
}
