// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// SPDX-License-Identifier: BSD-3-Clause
//! The steps of SPL's iterators inside one another: which methods are
//! called, in which order what they held is released, and what a backtrace
//! shows of them. Every expected output is C's (php-src master).

use std::path::Path;
use std::process::Command;

fn same_as_c(script: &str, args: &[&str], expected: &str) {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/spl_iterator_steps");
    let out = Command::new(env!("CARGO_BIN_EXE_php"))
        .current_dir(&dir)
        .args([
            "-n",
            "-d",
            "display_errors=1",
            "-d",
            "html_errors=0",
            script,
        ])
        .args(args)
        .output()
        .expect("the php binary runs");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stdout = stdout.replace(&format!("{}/", dir.display()), "");
    for (n, (ours, theirs)) in stdout.lines().zip(expected.lines()).enumerate() {
        assert_eq!(ours, theirs, "{script}, line {}", n + 1);
    }
    assert_eq!(stdout.lines().count(), expected.lines().count(), "{script}");
    assert!(out.status.success(), "{script}: {:?}", out.status);
}

/// Random chains of iterators (native ones, generators, user classes),
/// walked and called in random ways: `chains.php FROM TO` for more of them.
/// (Chain 32 has no end, in C neither.)
#[test]
fn chains() {
    same_as_c(
        "chains.php",
        &["33", "333"],
        include_str!("spl_iterator_steps/chains.out"),
    );
}

/// Three wrappers around one another over few elements, walked twice: what a
/// `rewind()` has done by the time it needs a method is not done again (a
/// `NoRewindIterator` below would be an element further).
#[test]
fn rewinds() {
    same_as_c(
        "rewinds.php",
        &[],
        include_str!("spl_iterator_steps/rewinds.out"),
    );
}

/// The directory iterators' values, keys and flags, a stream wrapper's
/// directory, and objects whose constructor didn't run.
#[test]
fn directories() {
    same_as_c("dirs.php", &[], include_str!("spl_iterator_steps/dirs.out"));
}

/// `glob://`: an entry's path is the folder that was found, not the pattern,
/// and there is none for a pattern without a slash.
#[test]
fn glob_patterns() {
    same_as_c("glob.php", &[], include_str!("spl_iterator_steps/glob.out"));
}

/// The order in which the containers release their elements, and what
/// becomes of an exception under a `MultipleIterator`.
#[test]
fn releases() {
    same_as_c(
        "release.php",
        &[],
        include_str!("spl_iterator_steps/release.out"),
    );
}

/// Whether an object is initialized is asked at the first call of a site,
/// not at the next one of the same class.
#[test]
fn uninitialized_objects_at_a_site() {
    same_as_c("site.php", &[], include_str!("spl_iterator_steps/site.out"));
}

/// Which cycles through iterators the collector frees, before, in and after
/// a walk, and that it leaves alone what a running `foreach` is over.
#[test]
fn cycles() {
    same_as_c("gc.php", &[], include_str!("spl_iterator_steps/gc.out"));
}

/// A temporary object as the key of an `ArrayAccess` is destroyed in the
/// step that uses it, before the container is.
#[test]
fn temporary_keys() {
    same_as_c(
        "tempkeys.php",
        &[],
        include_str!("spl_iterator_steps/tempkeys.out"),
    );
}

/// `next()` of a heap destroys the top before the others are compared, and
/// what its destructor may do to the heap.
#[test]
fn heap_tops() {
    same_as_c(
        "heaptop.php",
        &[],
        include_str!("spl_iterator_steps/heaptop.out"),
    );
}

/// `extract()` leaves the old top in its place while the others are compared:
/// a `compare()` that asks for it gets it.
#[test]
fn heap_tops_inside_compare() {
    same_as_c(
        "heaptopinside.php",
        &[],
        include_str!("spl_iterator_steps/heaptopinside.out"),
    );
}

/// `compare()` of a heap throws in `next()`: an iterator over it says that
/// the heap is corrupted.
#[test]
fn heaps_whose_compare_throws() {
    same_as_c(
        "heapthrow.php",
        &[],
        include_str!("spl_iterator_steps/heapthrow.out"),
    );
}

/// Random programs over heaps, priority queues, storages and lists, with
/// classes that override one method: `containers.php FROM TO` for more.
#[test]
fn containers() {
    same_as_c(
        "containers.php",
        &["0", "150"],
        include_str!("spl_iterator_steps/containers.out"),
    );
}

/// `SplFileInfo`'s questions about its file, its constructor and
/// `hasChildren($allowLinks)`: what the object and the file system answer,
/// and what has to go to the stream layer (a wrapper of the script's,
/// `open_basedir`) or gives an error.
#[test]
fn files() {
    let dir = std::env::temp_dir().join(format!("spl_iterator_steps_{}", std::process::id()));
    same_as_c(
        "files.php",
        &[dir.to_str().expect("a path in UTF-8")],
        include_str!("spl_iterator_steps/files.out"),
    );
}

/// The order in which iterators let go of what they hold.
#[test]
fn order_of_release() {
    same_as_c(
        "releases.php",
        &[],
        include_str!("spl_iterator_steps/releases.out"),
    );
}
