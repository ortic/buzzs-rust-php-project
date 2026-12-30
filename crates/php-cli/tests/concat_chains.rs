// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! A chain of concatenations (`$a . 'x' . $b . ...`) is done in one go up to
//! an operand whose conversion could run code or report something
//! (`concat_chain` in `zend_execute.rs`): the script sees the steps of
//! `ZEND_CONCAT` (`Zend/zend_vm_def.h`, `concat_function`). Expected: php-src
//! master and `/usr/bin/php8.5 -n`.

use std::path::Path;
use std::process::{Command, Stdio};

/// The output of `script`, with the JIT on and off and through opcache.
fn check(script: &str, expected: &str) {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/concat_chains");
    for (jit, opcache) in [("1", "0"), ("0", "0"), ("0", "1")] {
        let out = Command::new(env!("CARGO_BIN_EXE_php"))
            .args(["-n", "-d", "display_errors=1", "-d", "html_errors=0"])
            .args(["-d", &format!("opcache.enable_cli={opcache}")])
            .arg(dir.join(script))
            .env("BUZZS_JIT", jit)
            .stdin(Stdio::null())
            .output()
            .expect("run php");
        let shown =
            String::from_utf8_lossy(&out.stdout).replace(&format!("{}/", dir.display()), "");
        let how = format!("{script}, BUZZS_JIT={jit}, opcache {opcache}");
        for (n, (a, b)) in shown.lines().zip(expected.lines()).enumerate() {
            assert_eq!(a, b, "{how}, line {}", n + 1);
        }
        assert_eq!(shown, expected, "{how}");
    }
}

/// `main.php`: `__toString()` that changes a later operand or throws,
/// undefined variables with handlers that change others or throw,
/// references, numbers, `$a = $a . 'x' . $a`, empty and one-byte results,
/// temporaries, long chains, results past a bin, generators, UTF-8 and hash.
/// `memory.php`: the memory a result takes.
/// `peak.php`: the blocks alive together. `limit.php`: the line of a `memory_limit` error in a chain.
/// `parts.php`: every three of thirteen values, empty and long ones among them, sixteen ways.
/// `numbers.php`: ints, floats and what is neither, in every place.
#[test]
fn chains_are_as_their_steps() {
    check("main.php", include_str!("concat_chains/main.out"));
    check("memory.php", include_str!("concat_chains/memory.out"));
    check("peak.php", include_str!("concat_chains/peak.out"));
    check("limit.php", include_str!("concat_chains/limit.out"));
    check("parts.php", include_str!("concat_chains/parts.out"));
    check("numbers.php", include_str!("concat_chains/numbers.out"));
}
