// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! `tsrm_realpath()` and realpath cache tests (behaviour checked against
//! `/usr/bin/php8.5`: `realpath()`, `realpath_cache_get()`, `clearstatcache()`).

use super::*;
use crate::test_util::TempDir;

fn real(p: &[u8]) -> Option<Vec<u8>> {
    virtual_file_ex(b"", p, Resolve::RealPath)
}

#[test]
fn key_is_fnv1() {
    assert_eq!(cache_key(b""), 2_166_136_261);
    assert_eq!(
        cache_key(b"a"),
        2_166_136_261_u64.wrapping_mul(16_777_619) ^ 0x61
    );
}

#[test]
fn resolves_like_canonicalize() {
    cache_clean();
    let d = TempDir::new();
    std::fs::create_dir_all(os_path(&d.file("a/b"))).unwrap();
    std::fs::write(os_path(&d.file("a/f")), b"x").unwrap();
    assert_eq!(real(&d.file("a/b")), Some(d.file("a/b")));
    assert_eq!(real(&d.file("a//b/./")), Some(d.file("a/b")));
    assert_eq!(real(&d.file("a/b/..")), Some(d.file("a")));
    assert_eq!(real(&d.file("a/b/../f")), Some(d.file("a/f")));
    assert_eq!(real(b"/"), Some(b"/".to_vec()));
    // Missing components and a file used as a directory.
    assert_eq!(real(&d.file("a/nope")), None);
    assert_eq!(real(&d.file("a/f/")), None);
    assert_eq!(real(&d.file("a/f/x")), None);
    // CWD_FILEPATH keeps a missing tail.
    assert_eq!(
        virtual_file_ex(b"", &d.file("a/b/../x/y"), Resolve::FilePath),
        Some(d.file("a/x/y"))
    );
    // Relative to a given directory.
    assert_eq!(
        virtual_file_ex(&d.path(), b"a/../a/f", Resolve::RealPath),
        Some(d.file("a/f"))
    );
}

#[test]
fn relative_without_cwd_stays_relative() {
    assert_eq!(real(b"."), Some(b".".to_vec()));
    assert_eq!(real(b"./"), Some(b".".to_vec()));
    assert_eq!(real(b""), None);
}

#[test]
fn cache_keeps_resolved_symlinks_until_cleared() {
    cache_clean();
    let d = TempDir::new();
    std::fs::create_dir(os_path(&d.file("dir"))).unwrap();
    std::os::unix::fs::symlink(os_path(&d.file("dir")), os_path(&d.file("l1"))).unwrap();
    std::os::unix::fs::symlink(os_path(&d.file("l1")), os_path(&d.file("l2"))).unwrap();
    assert_eq!(real(&d.file("l2")), Some(d.file("dir")));
    let entries = cache_entries();
    let l2 = entries
        .iter()
        .find(|b| b.path == d.file("l2"))
        .expect("l2 cached");
    assert_eq!(l2.realpath, Some(d.file("dir")));
    assert!(l2.is_dir);
    assert_eq!(l2.key, cache_key(&d.file("l2")));
    let parent = entries
        .iter()
        .find(|b| b.path == d.path())
        .expect("parent cached");
    assert!(parent.is_dir);
    assert_eq!(parent.realpath, None);
    assert_eq!(parent.resolved(), d.path());
    assert!(cache_size() > 0);

    std::fs::remove_file(os_path(&d.file("l1"))).unwrap();
    // Still resolved from the cache.
    assert_eq!(real(&d.file("l2")), Some(d.file("dir")));
    cache_del(b"/foo/bar");
    assert_eq!(real(&d.file("l2")), Some(d.file("dir")));
    cache_del(&d.file("l2"));
    cache_del(&d.file("l1"));
    assert_eq!(real(&d.file("l2")), None);

    cache_clean();
    assert_eq!(cache_size(), 0);
    assert_eq!(cache_entries(), Vec::new());
}

#[test]
fn bucket_sizes_match_php() {
    let same = Bucket {
        key: 0,
        path: b"/tmp".to_vec(),
        realpath: None,
        is_dir: true,
        expires: 0,
    };
    assert_eq!(same.size(), 48 + 5);
    let other = Bucket {
        realpath: Some(b"/private/tmp".to_vec()),
        ..same
    };
    assert_eq!(other.size(), 48 + 5 + 13);
}

/// Resolves through the cache as `realpath()` does.
fn cached(path: &[u8]) -> Option<Vec<u8>> {
    tsrm_realpath_with(path, <[u8]>::to_vec)
}

/// Sets `realpath_cache_ttl` and `realpath_cache_size` for the thread.
fn configure(ttl: i64, limit: i64) {
    state::update_settings(|s| {
        s.realpath_cache_ttl = ttl;
        s.realpath_cache_size_limit = limit;
    });
    cache_clean();
}

#[test]
fn only_plain_absolute_paths_are_looked_up_whole() {
    for path in ["/a", "/a/b", "/.a/..b/c.", "/a/...", "/a b"] {
        let path = path.as_bytes();
        assert_eq!(direct_cache_key(path), Some(cache_key(path)));
    }
    for path in [
        "", "/", "a", "a/b", "/a/", "//a", "/a//b", "/.", "/a/.", "/a/./b", "/a/..", "/../a",
        "/a\0b",
    ] {
        assert_eq!(direct_cache_key(path.as_bytes()), None, "{path:?}");
    }
    let long = [b"/".as_slice(), &[b'a'; MAXPATHLEN]].concat();
    assert_eq!(direct_cache_key(&long[..MAXPATHLEN - 1]), None);
    assert!(direct_cache_key(&long[..MAXPATHLEN - 2]).is_some());
}

/// The one walk of [`direct_cache_key`] says what looking at the components,
/// then for a NUL, then at the hash says.
#[test]
fn direct_cache_key_of_all_short_paths() {
    let parts: [&[u8]; 9] = [b"/", b".", b"..", b"a", b"\0", b"-", b"!", b"\xff", b"/b"];
    for n in 0..9usize.pow(5) {
        let mut path = b"/".to_vec();
        let mut left = n;
        while left > 0 {
            path.extend_from_slice(parts[left % 9]);
            left /= 9;
        }
        let plain = path[1..]
            .split(|&c| c == b'/')
            .all(|component| !matches!(component, b"" | b"." | b".."));
        let want = (plain && !path.contains(&0)).then(|| cache_key(&path));
        assert_eq!(direct_cache_key(&path), want, "{path:?}");
    }
}

/// A cached path answers from the cache in its plain spelling, until it is
/// deleted from it (PHP 8.5's `realpath()` of a link removed by another
/// process).
#[test]
fn whole_path_hits_are_the_walks() {
    configure(120, 4096 * 1024);
    let d = TempDir::new();
    let (a, l) = (d.file("a"), d.file("l"));
    std::fs::write(os_path(&a), b"x").unwrap();
    std::os::unix::fs::symlink(os_path(&a), os_path(&l)).unwrap();
    let probe = |f: &dyn Fn(&[u8])| cache_probe_with(cache_key(&l), &l, f).is_ok();
    assert!(!probe(&|_| panic!("not cached yet")));
    assert_eq!(cached(&l), Some(a.clone()));
    assert!(probe(&|r| assert_eq!(r, a)));
    let size = cache_size();
    let entries = cache_entries();
    assert_eq!(size, entries.iter().map(Bucket::size).sum::<i64>());

    std::fs::remove_file(os_path(&l)).unwrap();
    assert_eq!(cached(&l), Some(a.clone()));
    assert_eq!(file_path_with(&l, <[u8]>::to_vec), Some(a.clone()));
    // Only its plain spelling is looked up whole; any other is walked, and the
    // walk finds no link.
    assert_eq!(cached(&[&d.path()[..], b"//l"].concat()), None);
    // A file is no directory.
    assert_eq!(cached(&d.file("l/")), None);
    // Hits add nothing.
    assert_eq!(cache_size(), size);
    assert_eq!(cache_entries(), entries);

    cache_del(&l);
    assert_eq!(cached(&l), None);
    assert_eq!(file_path_with(&l, <[u8]>::to_vec), Some(l.clone()));
    let link = Bucket {
        key: cache_key(&l),
        path: l.clone(),
        realpath: Some(a.clone()),
        is_dir: false,
        expires: 0,
    };
    assert_eq!(cache_size(), size - link.size());
    cache_clean();
}

/// Entries expire by the time of each resolution, in the request that made
/// them; without a TTL they never do, and without a size none is made.
#[test]
fn whole_path_hits_expire() {
    let d = TempDir::new();
    let (a, l) = (d.file("a"), d.file("l"));
    std::fs::write(os_path(&a), b"x").unwrap();
    let cache_removed_link = || {
        std::os::unix::fs::symlink(os_path(&a), os_path(&l)).unwrap();
        assert_eq!(cached(&l), Some(a.clone()));
        std::fs::remove_file(os_path(&l)).unwrap();
    };
    let age = |seconds: i64| {
        CACHE.with(|c| {
            for b in c.borrow_mut().chains.iter_mut().flatten() {
                b.expires -= seconds;
            }
        });
    };
    configure(120, 4096 * 1024);
    cache_removed_link();
    age(60);
    assert_eq!(cached(&l), Some(a.clone()));
    let size = cache_size();
    age(61);
    assert_eq!(cached(&l), None);
    assert!(cache_size() < size, "the expired entry is gone");

    configure(0, 4096 * 1024);
    cache_removed_link();
    age(1000);
    assert_eq!(cached(&l), Some(a.clone()));

    configure(120, 0);
    cache_removed_link();
    assert_eq!(cached(&l), None);
    assert_eq!(cache_size(), 0);
    configure(120, 4096 * 1024);
}

#[test]
fn realpath_of_nothing_and_of_the_root() {
    cache_clean();
    assert_eq!(cached(b"/"), Some(b"/".to_vec()));
    assert_eq!(cached(b"/."), Some(b"/".to_vec()));
    let cwd = sys::getcwd().unwrap();
    assert_eq!(cached(b""), cached(&cwd));
    assert_eq!(cached(b"."), cached(&cwd));
}
