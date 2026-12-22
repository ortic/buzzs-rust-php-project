// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! Where a `memory_limit` fatal error says it happened. PHP records the
//! file and line while the block is allocated (`zend_mm_delayed_error`) and
//! raises the error at the next interrupt check, so code after the
//! allocation may still run. The line is that of the last operation that
//! saved its position (`SAVE_OPLINE`): joining two strings saves none and
//! gets the line of an operation before it. Expected values: PHP 8.5.

use std::io::Write;
use std::process::{Command, Stdio};

/// What `statement`, on line 5 of a function holding a 6 MB string and an
/// 8 MB array, gives under a 16M limit: the bytes it tried to allocate, the
/// line named, and whether the `echo` on the next line still ran.
fn outcome(n: usize, statement: &str) -> Option<(u64, u32, bool)> {
    let dir = std::env::temp_dir().join(format!("oom_location_{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let path = dir.join(format!("s{n}.php"));
    let source = format!(
        "<?php\nfunction t() {{\n$s = str_repeat(\"a\", 6000000); $r = range(1, 300000); $e = \"\";\n\n\
         {statement}\necho \"AFTER\\n\";\n}}\nt();\n"
    );
    std::fs::File::create(&path)
        .and_then(|mut f| f.write_all(source.as_bytes()))
        .expect("write the script");
    let out = Command::new(env!("CARGO_BIN_EXE_php"))
        .args(["-n", "-d", "memory_limit=16M", "-d", "display_errors=1"])
        .arg(&path)
        .stdin(Stdio::null())
        .output()
        .expect("run the script");
    let _ = std::fs::remove_file(&path);
    let text = String::from_utf8_lossy(&out.stdout);
    let (_, rest) = text.split_once("(tried to allocate ")?;
    let (bytes, rest) = rest.split_once(" bytes) in ")?;
    let (_, rest) = rest.split_once(" on line ")?;
    let line = rest.lines().next()?;
    Some((
        bytes.parse().ok()?,
        line.parse().ok()?,
        text.contains("AFTER"),
    ))
}

#[test]
fn a_memory_limit_error_names_the_line_php_names() {
    let cases: &[(&str, (u64, u32, bool))] = &[
        (
            r#"$q = $r; $q[] = 1; $w = $q; $w[] = 2;"#,
            (8_392_704, 5, true),
        ),
        (
            r#"$q = $r; $q[5] = 1; $w = $q; $w[7] = 2;"#,
            (8_392_704, 5, true),
        ),
        (
            r#"$q = $r; unset($q[5]); $w = $q; unset($w[6]);"#,
            (8_392_704, 5, true),
        ),
        (
            r#"$q = $r; foreach ($q as &$v) { break; } unset($v); $w = $q; foreach ($w as &$v) { break; }"#,
            (8_392_704, 5, false),
        ),
        (
            r#"$q = $r; $q[5]++; $w = $q; $w[6]++;"#,
            (8_392_704, 5, true),
        ),
        (
            r#"$q = [$r]; $w = $q; $w[0][5] = 1; $z = $w; $z[0][5] = 1;"#,
            (8_392_704, 5, true),
        ),
        (
            r#"$o = new stdClass; $o->p = $r; $o->p[4] = 1; $r2 = $o->p; $o->p[] = 1;"#,
            (8_392_704, 5, true),
        ),
        (r#"$s[17000000] = "x";"#, (11_001_856, 5, true)),
        (r#"$e = "x"; $e[17000000] = "x";"#, (17_002_496, 5, true)),
        (r#"$x = $s . $s;"#, (12_001_280, 3, true)),
        (r#"$x = "$s$s";"#, (12_001_280, 3, true)),
        (r#"[$a, $b] = [$s . "x", $s . "y"];"#, (6_000_640, 3, true)),
        (r#"$a = [$s]; $a[0] .= $s;"#, (12_001_280, 5, true)),
        (r#"$x = $s; $x .= $s;"#, (12_001_280, 5, true)),
        (
            r#"$o = new stdClass; $o->p = $s; $o->p .= $s;"#,
            (12_001_280, 5, true),
        ),
        (
            r#"class Q { static $p = ""; } Q::$p = $s; Q::$p .= $s;"#,
            (12_001_280, 5, true),
        ),
        (
            r#"$GLOBALS["z"] = $s; $GLOBALS["z"] .= $s;"#,
            (12_001_280, 5, true),
        ),
        (
            r#"$a = ["k" => $s]; $x = "v: {$a["k"]} w $a[k]";"#,
            (12_001_280, 5, true),
        ),
        (r#"$x = ~$s; $y = ~$s;"#, (6_000_640, 5, true)),
        (
            r#"$s[5999999] = "z"; $x = $s; $x++; $y = $x; $y++;"#,
            (6_000_640, 5, true),
        ),
        (
            r#"$f = fn() => $s . "x"; $x = $f(); $y = $f();"#,
            (6_000_640, 5, false),
        ),
        (
            r#"function g($s) { return $s . "x"; } $x = g($s); $y = g($s);"#,
            (6_000_640, 5, false),
        ),
        (
            r#"class T { function __construct(public $s) {} function __toString() { return $this->s . "1"; } } $x = "a" . new T($s); $y = "a" . new T($s);"#,
            (6_000_640, 5, false),
        ),
        (
            r#"$x = strrev($s); $y = strrev($s);"#,
            (6_000_640, 5, false),
        ),
    ];
    let mut wrong = Vec::new();
    for (n, (statement, want)) in cases.iter().enumerate() {
        let got = outcome(n, statement);
        if got != Some(*want) {
            wrong.push(format!("{statement}\n   ours {got:?}, PHP {want:?}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
