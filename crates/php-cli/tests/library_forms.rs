// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// SPDX-License-Identifier: BSD-3-Clause
//! Functions of the library that have a short way for the usual call, in
//! all the forms they are called in: `strtr()`, `preg_match()` and the like
//! with names of groups, the properties of a `DateInterval`,
//! `get_defined_vars()`, `dirname()`, the files asked for by path, and
//! `Locale::composeLocale()`. Every expected output is C's
//! (php-src master).

use std::path::Path;
use std::process::Command;

fn same_as_c(script: &str, expected: &str) {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/library_forms");
    for opcache in ["0", "1"] {
        let out = Command::new(env!("CARGO_BIN_EXE_php"))
            .current_dir(&dir)
            .args(["-n", "-d", "display_errors=1", "-d", "html_errors=0"])
            .args(["-d", &format!("opcache.enable_cli={opcache}")])
            .arg(dir.join(script))
            .output()
            .expect("the php binary runs");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stdout = stdout.replace(&format!("{}/", dir.display()), "");
        for (n, (ours, theirs)) in stdout.lines().zip(expected.lines()).enumerate() {
            assert_eq!(ours, theirs, "{script}, line {}, opcache {opcache}", n + 1);
        }
        assert_eq!(stdout.lines().count(), expected.lines().count(), "{script}");
        assert!(out.status.success(), "{script}: {:?}", out.status);
    }
}

#[test]
fn strtr_of_bytes_and_pairs() {
    same_as_c("strtr.php", include_str!("library_forms/strtr.out"));
}

/// The names are strings made once with the pattern: no array that has them
/// as keys can change them, and they outlive the pattern in the cache.
#[test]
fn matches_with_names_of_groups() {
    same_as_c("names.php", include_str!("library_forms/names.out"));
}

/// Each `$o->y` sees intervals, one never constructed, one with `__get()`
/// and objects of other classes by turns.
#[test]
fn properties_of_an_interval() {
    same_as_c("interval.php", include_str!("library_forms/interval.out"));
}

#[test]
fn defined_vars() {
    same_as_c(
        "defined_vars.php",
        include_str!("library_forms/defined_vars.out"),
    );
}

#[test]
fn directories_and_files_by_path() {
    same_as_c("paths.php", include_str!("library_forms/paths.out"));
}

#[test]
fn locales_composed_of_subtags() {
    same_as_c("compose.php", include_str!("library_forms/compose.out"));
}
