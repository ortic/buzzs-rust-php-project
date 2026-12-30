// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! `$list[...]` of `SplDoublyLinkedList`, `SplQueue` and `SplStack`: every
//! form of it on every kind of offset, for the classes and for children that
//! declare the methods behind it. `list_offsets/lists.out` is the output of PHP master.

use std::path::Path;
use std::process::Command;

#[test]
fn array_access_of_the_lists() {
    let expected = include_str!("list_offsets/lists.out");
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/list_offsets/lists.php");
    let out = Command::new(env!("CARGO_BIN_EXE_php"))
        .args(["-n", "-d", "memory_limit=1G"])
        .arg(script)
        .output()
        .expect("run the script");
    let stdout = String::from_utf8_lossy(&out.stdout);
    for (n, (ours, theirs)) in stdout.lines().zip(expected.lines()).enumerate() {
        assert_eq!(ours, theirs, "line {}", n + 1);
    }
    assert_eq!(stdout, expected);
}
