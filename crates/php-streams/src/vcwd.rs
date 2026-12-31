// Derived from php-src Zend/zend_virtual_cwd.c. Similarity metric to original: 15%
//   Copyright © The PHP Group and Contributors.
//   Authors: Andi Gutmans <andi@php.net>
//            Sascha Schumann <sascha@schumann.cx>
//            Pierre Joye <pierre@php.net>
// Rust port: Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// SPDX-License-Identifier: BSD-3-Clause
//! `tsrm_realpath()` and the realpath cache of `Zend/zend_virtual_cwd.c`.
//!
//! Path resolution walks the path from its end (`tsrm_realpath_r`), looking
//! every absolute prefix up in the realpath cache and saving what it
//! resolved there. Like PHP, cached results stay valid until their TTL
//! expires or the cache is cleared (`clearstatcache(true)`, `unlink()`,
//! `rename()`, `rmdir()`), so a symbolic link removed behind PHP's back
//! still resolves (`clearstatcache_001.phpt`).

use std::cell::RefCell;

use crate::paths::{is_absolute, MAXPATHLEN};
use crate::state;
use crate::sys;
use crate::util::{os_path, path_bytes};

/// `sizeof(realpath_cache_bucket)` on 64-bit POSIX.
const BUCKET_SIZE: i64 = 48;
/// Number of hash chains (`CWDG(realpath_cache)`).
const BUCKETS: usize = 1024;
/// [`BUCKETS`] for hashing.
const BUCKETS_U64: u64 = 1024;
/// `LINK_MAX` of `zend_virtual_cwd.c`.
const LINK_MAX: u32 = 32;

/// How far `virtual_file_ex` resolves (`CWD_EXPAND`, `CWD_FILEPATH`,
/// `CWD_REALPATH`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resolve {
    /// Lexical normalisation only.
    Expand,
    /// Resolve what exists, keep the rest.
    FilePath,
    /// Every component must exist.
    RealPath,
}

/// One `realpath_cache_bucket`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bucket {
    /// `realpath_cache_key()` of `path`.
    pub key: u64,
    /// The cached (absolute) path.
    pub path: Vec<u8>,
    /// What it resolved to, `None` when that is `path` itself (C stores the
    /// one string for both).
    pub realpath: Option<Vec<u8>>,
    /// Whether it is a directory.
    pub is_dir: bool,
    /// Expiry time (Unix seconds).
    pub expires: i64,
}

impl Bucket {
    /// What it resolved to.
    pub fn resolved(&self) -> &[u8] {
        self.realpath.as_deref().unwrap_or(&self.path)
    }

    /// The bytes PHP accounts for this bucket in `realpath_cache_size()`.
    fn size(&self) -> i64 {
        let realpath = self.realpath.as_ref().map_or(0, |rp| rp.len() + 1);
        BUCKET_SIZE + len_i64(self.path.len() + 1 + realpath)
    }
}

fn len_i64(n: usize) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

#[derive(Debug)]
struct Cache {
    chains: Vec<Vec<Bucket>>,
    size: i64,
}

impl Default for Cache {
    fn default() -> Self {
        Cache {
            chains: vec![Vec::new(); BUCKETS],
            size: 0,
        }
    }
}

thread_local! {
    static CACHE: RefCell<Cache> = RefCell::new(Cache::default());
}

/// The clock of one resolution (`t` of `virtual_file_ex()`): the time now, or -1
/// where cached paths do not expire. (C reads it for every resolution, so a
/// long-running script sees its entries expire.)
fn cache_clock(ttl: i64) -> i64 {
    if ttl == 0 {
        -1
    } else {
        sys::unix_time()
    }
}

/// `realpath_cache_key()`: FNV-1 over the path bytes.
pub fn cache_key(path: &[u8]) -> u64 {
    path.iter().fold(KEY_OF_NOTHING, |h, &c| key_step(h, c))
}

/// The [`cache_key`] of no bytes.
const KEY_OF_NOTHING: u64 = 2_166_136_261;

/// The [`cache_key`] of what `h` is the key of and the byte `c`.
#[inline(always)]
#[allow(clippy::inline_always)] // two instructions
fn key_step(h: u64, c: u8) -> u64 {
    h.wrapping_mul(16_777_619) ^ u64::from(c)
}

/// [`cache_key`] of an absolute `path` that `tsrm_realpath_r()` would look up as
/// it is: no empty, `.` or `..` component, no slash at its end, not too long.
/// `None` for any other path (and one with a NUL byte, which no file has).
fn direct_cache_key(path: &[u8]) -> Option<u64> {
    if !is_absolute(path) || path.len() >= MAXPATHLEN - 1 {
        return None;
    }
    let plain = |component: &[u8]| !matches!(component, b"" | b"." | b"..");
    let mut h = key_step(KEY_OF_NOTHING, b'/');
    // Where the component under way starts.
    let mut start = 1;
    for (i, &c) in path.iter().enumerate().skip(1) {
        h = key_step(h, c);
        // (NUL and the slash with one compare: few bytes of a path are below.)
        if c <= b'/' {
            if c == 0 || (c == b'/' && !plain(&path[start..i])) {
                return None;
            }
            if c == b'/' {
                start = i + 1;
            }
        }
    }
    plain(&path[start..]).then_some(h)
}

fn chain_of(key: u64) -> usize {
    // The remainder is below BUCKETS, so it always fits.
    usize::try_from(key % BUCKETS_U64).unwrap_or(0)
}

/// `realpath_cache_clean()`.
pub fn cache_clean() {
    CACHE.with(|c| *c.borrow_mut() = Cache::default());
}

/// `realpath_cache_del()`.
pub fn cache_del(path: &[u8]) {
    let key = cache_key(path);
    CACHE.with(|c| {
        let mut c = c.borrow_mut();
        let n = chain_of(key);
        if let Some(pos) = c.chains[n]
            .iter()
            .position(|b| b.key == key && b.path == path)
        {
            let b = c.chains[n].remove(pos);
            c.size -= b.size();
        }
    });
}

/// `realpath_cache_size()`.
pub fn cache_size() -> i64 {
    CACHE.with(|c| c.borrow().size)
}

/// The cached entries in `realpath_cache_get()` order (by hash chain,
/// newest first within a chain).
pub fn cache_entries() -> Vec<Bucket> {
    CACHE.with(|c| c.borrow().chains.iter().flatten().cloned().collect())
}

/// `realpath_cache_find()` for a whole path, `key` its [`cache_key`]: what it
/// resolved to, passed to `f` where it lies, or `f` back when it is not cached.
/// Expired entries of the chain go on the way, as in [`cache_find_into`].
fn cache_probe_with<R, F: FnOnce(&[u8]) -> R>(key: u64, path: &[u8], f: F) -> Result<R, F> {
    let (ttl, limit) = state::realpath_cache_config();
    if limit == 0 {
        return Err(f);
    }
    let t = cache_clock(ttl);
    CACHE.with(|c| {
        let mut c = c.borrow_mut();
        let n = chain_of(key);
        let mut i = 0;
        while let Some(b) = c.chains[n].get(i) {
            if ttl != 0 && b.expires < t {
                let size = b.size();
                c.chains[n].remove(i);
                c.size -= size;
            } else if b.key == key && b.path == path {
                return Ok(f(b.resolved()));
            } else {
                i += 1;
            }
        }
        Err(f)
    })
}

/// `realpath_cache_find()`: drops expired entries of the chain on the way.
#[allow(clippy::many_single_char_names)] // tsrm_realpath's names
/// The entry for `buf[..len]`, its real path copied over the start of
/// `buf`: whether it is a directory and the real path's length. (A clone
/// of the entry, its two paths allocated and copied, was then copied
/// into the buffer.) An entry that is no directory where `need_dir` wants
/// one is reported (`is_dir` false) without the copy.
fn cache_find_into(
    buf: &mut [u8],
    len: usize,
    need_dir: bool,
    t: i64,
    ttl: i64,
) -> Option<(bool, usize)> {
    let key = cache_key(&buf[..len]);
    CACHE.with(|c| {
        let mut c = c.borrow_mut();
        let n = chain_of(key);
        let mut i = 0;
        while i < c.chains[n].len() {
            if ttl != 0 && c.chains[n][i].expires < t {
                let b = c.chains[n].remove(i);
                c.size -= b.size();
            } else if c.chains[n][i].key == key && c.chains[n][i].path == buf[..len] {
                let b = &c.chains[n][i];
                if need_dir && !b.is_dir {
                    return Some((false, 0));
                }
                if let Some(rp) = &b.realpath {
                    let r = rp.len();
                    buf.get_mut(..r)?.copy_from_slice(rp);
                    return Some((b.is_dir, r));
                }
                return Some((b.is_dir, len));
            } else {
                i += 1;
            }
        }
        None
    })
}

/// `realpath_cache_add()`.
fn cache_add(path: &[u8], realpath: &[u8], is_dir: bool, t: i64, ttl: i64, limit: i64) {
    let bucket = Bucket {
        key: cache_key(path),
        path: path.to_vec(),
        realpath: (realpath != path).then(|| realpath.to_vec()),
        is_dir,
        expires: t.saturating_add(ttl),
    };
    let size = bucket.size();
    CACHE.with(|c| {
        let mut c = c.borrow_mut();
        if c.size + size <= limit {
            let n = chain_of(bucket.key);
            c.chains[n].insert(0, bucket);
            c.size += size;
        }
    });
}

/// What `php_sys_lstat()` tells `tsrm_realpath_r`.
#[derive(Clone, Copy)]
struct Lstat {
    is_link: bool,
    is_dir: bool,
}

fn lstat(path: &[u8]) -> Option<Lstat> {
    let m = std::fs::symlink_metadata(os_path(path)).ok()?;
    Some(Lstat {
        is_link: m.file_type().is_symlink(),
        is_dir: m.is_dir(),
    })
}

/// The resolution state shared by the recursive calls.
struct Walk {
    /// The `MAXPATHLEN` work buffer (`resolved_path`).
    path: Vec<u8>,
    /// Symbolic links followed so far.
    links: u32,
    /// The cache clock: 0 until first needed, -1 without a TTL.
    t: i64,
    /// `realpath_cache_ttl`.
    ttl: i64,
    /// `realpath_cache_size` (0 disables the cache).
    limit: i64,
}

impl Walk {
    /// `tsrm_realpath_r()`: resolves `path[..len]` (the first `start`
    /// bytes are already resolved); returns the new length.
    #[allow(clippy::too_many_lines)]
    fn resolve(
        &mut self,
        start: usize,
        mut len: usize,
        mode: Resolve,
        mut is_dir: bool,
        mut link_is_dir: Option<&mut bool>,
    ) -> Option<usize> {
        loop {
            if len <= start {
                if let Some(l) = link_is_dir.as_deref_mut() {
                    *l = true;
                }
                return Some(start);
            }
            let mut i = len;
            while i > start && self.path[i - 1] != b'/' {
                i -= 1;
            }
            if i == len || (i + 1 == len && self.path[i] == b'.') {
                // Remove double slashes and '.'.
                len = i.saturating_sub(1);
                is_dir = true;
                continue;
            } else if i + 2 == len && self.path[i] == b'.' && self.path[i + 1] == b'.' {
                // Remove '..' and the previous directory.
                if let Some(l) = link_is_dir.as_deref_mut() {
                    *l = true;
                }
                if i <= start + 1 {
                    return Some(if start != 0 { start } else { len });
                }
                return match self.resolve(start, i - 1, mode, true, None) {
                    Some(mut j) if j > start => {
                        j -= 1;
                        while j > start && self.path[j] != b'/' {
                            j -= 1;
                        }
                        if start == 0 {
                            let p = &mut self.path;
                            // A leading '..' of a relative path stays.
                            if j == 0 && p[0] == b'.' && p[1] == b'.' && p[2] == b'/' {
                                p[3] = b'.';
                                p[4] = b'.';
                                p[5] = b'/';
                                j = 5;
                            } else if j > 0
                                && p[j + 1] == b'.'
                                && p[j + 2] == b'.'
                                && p[j + 3] == b'/'
                            {
                                j += 4;
                                p[j] = b'.';
                                p[j + 1] = b'.';
                                p[j + 2] = b'/';
                                j += 2;
                            }
                        }
                        Some(j)
                    }
                    Some(0) if start == 0 => {
                        self.path[..3].copy_from_slice(b"../");
                        Some(2)
                    }
                    other => other,
                };
            }

            let mut save = mode != Resolve::Expand;
            if start != 0 && save && self.limit != 0 {
                // Cache lookup for an absolute path.
                if self.t == 0 {
                    self.t = cache_clock(self.ttl);
                }
                if let Some((b_is_dir, n)) =
                    cache_find_into(&mut self.path, len, is_dir, self.t, self.ttl)
                {
                    if is_dir && !b_is_dir {
                        // Not a directory.
                        return None;
                    }
                    if let Some(l) = link_is_dir.as_deref_mut() {
                        *l = b_is_dir;
                    }
                    return Some(n);
                }
            }

            let st = if save { lstat(&self.path[..len]) } else { None };
            if save && st.is_none() {
                if mode == Resolve::RealPath {
                    // File not found.
                    return None;
                }
                // Continue anyway, without saving the result in the cache.
                save = false;
            }
            let tmp = self.path[..len].to_vec();
            let mut directory = false;
            let j = match st {
                Some(st) if save && st.is_link => {
                    self.links += 1;
                    if self.links > LINK_MAX {
                        return None;
                    }
                    let target = std::fs::read_link(os_path(&tmp))
                        .ok()
                        .map(|t| path_bytes(&t))?;
                    let n = target.len();
                    if n >= MAXPATHLEN - 1 {
                        return None;
                    }
                    self.path[..n].copy_from_slice(&target);
                    let j = if is_absolute(&target) {
                        self.resolve(1, n, mode, is_dir, Some(&mut directory))?
                    } else {
                        if i + n >= MAXPATHLEN - 1 {
                            // Buffer overflow.
                            return None;
                        }
                        self.path.copy_within(0..n, i);
                        self.path[..i - 1].copy_from_slice(&tmp[..i - 1]);
                        self.path[i - 1] = b'/';
                        self.resolve(start, i + n, mode, is_dir, Some(&mut directory))?
                    };
                    if let Some(l) = link_is_dir.as_deref_mut() {
                        *l = directory;
                    }
                    j
                }
                _ => {
                    if let (true, Some(st)) = (save, st) {
                        directory = st.is_dir;
                        if let Some(l) = link_is_dir.as_deref_mut() {
                            *l = directory;
                        }
                        if is_dir && !directory {
                            // Not a directory.
                            return None;
                        }
                    }
                    let mut j = if i <= start + 1 {
                        start
                    } else {
                        // Some leading directories may be inaccessible.
                        let parent_mode = if save { Resolve::FilePath } else { mode };
                        let j = self.resolve(start, i - 1, parent_mode, true, None)?;
                        if j > start {
                            self.path[j] = b'/';
                            j + 1
                        } else {
                            j
                        }
                    };
                    if j + len >= MAXPATHLEN - 1 + i {
                        return None;
                    }
                    self.path[j..j + len - i].copy_from_slice(&tmp[i..len]);
                    j += len - i;
                    j
                }
            };
            if save && start != 0 && self.limit != 0 {
                // Save the absolute path in the cache.
                cache_add(
                    &tmp,
                    &self.path[..j],
                    directory,
                    self.t,
                    self.ttl,
                    self.limit,
                );
            }
            return Some(j);
        }
    }
}

/// [`virtual_file_ex`], the result passed to `f` where it lies.
fn virtual_file_ex_with<R>(
    cwd: &[u8],
    path: &[u8],
    mode: Resolve,
    f: impl FnOnce(&[u8]) -> R,
) -> Option<R> {
    if path.is_empty() || path.len() >= MAXPATHLEN - 1 {
        return None;
    }
    // php-src resolves in a `char[MAXPATHLEN]` on the stack, never
    // cleared; a zeroed vector per call cost ~5,500 instructions (one
    // resolution per include). Only the bytes written are read.
    let mut buf = PATH_SCRATCH.take();
    if buf.len() != MAXPATHLEN + 8 {
        buf = php_memlimit::persistent(|| vec![0u8; MAXPATHLEN + 8]);
    }
    let mut start = 1;
    let mut len = path.len();
    if is_absolute(path) {
        buf[..len].copy_from_slice(path);
    } else if cwd.is_empty() {
        // Resolve a relative path.
        start = 0;
        buf[..len].copy_from_slice(path);
    } else {
        if len + cwd.len() + 1 >= MAXPATHLEN - 1 {
            PATH_SCRATCH.set(buf);
            return None;
        }
        buf[..cwd.len()].copy_from_slice(cwd);
        if cwd.last() == Some(&b'/') {
            buf[cwd.len()..cwd.len() + len].copy_from_slice(path);
            len += cwd.len();
        } else {
            buf[cwd.len()] = b'/';
            buf[cwd.len() + 1..cwd.len() + 1 + len].copy_from_slice(path);
            len += cwd.len() + 1;
        }
    }
    // The walk looks a few bytes past a component (`p[j + 1..j + 4]`):
    // what an earlier resolution left after the input reads as before,
    // zero.
    let tail = (len + 8).min(buf.len());
    buf[len..tail].fill(0);
    let add_slash = mode != Resolve::RealPath && len > 0 && buf[len - 1] == b'/';
    let (ttl, limit) = state::realpath_cache_config();
    let mut walk = Walk {
        path: buf,
        links: 0,
        t: if ttl != 0 { 0 } else { -1 },
        ttl,
        limit,
    };
    let resolved = walk.resolve(start, len, mode, false, None);
    let mut out = walk.path;
    let Some(mut n) = resolved else {
        PATH_SCRATCH.set(out);
        return None;
    };
    if start == 0 && n == 0 {
        out[0] = b'.';
        n = 1;
    }
    if add_slash && n > 0 && out[n - 1] != b'/' {
        if n >= MAXPATHLEN - 1 {
            PATH_SCRATCH.set(out);
            return None;
        }
        out[n] = b'/';
        n += 1;
    }
    let res = out.get(..n).map(f);
    PATH_SCRATCH.set(out);
    res
}

/// `virtual_file_ex()` without a verify callback: resolves `path` against
/// `cwd` (empty when unknown). `None` for an empty, too long or (in
/// [`Resolve::RealPath`] mode) missing path.
pub fn virtual_file_ex(cwd: &[u8], path: &[u8], mode: Resolve) -> Option<Vec<u8>> {
    virtual_file_ex_with(cwd, path, mode, <[u8]>::to_vec)
}

thread_local! {
    /// [`virtual_file_ex`]'s work buffer, kept between calls (taken while
    /// in use, so a nested resolution makes its own). Outside the
    /// request's memory accounting, as php-src's stack buffer is.
    static PATH_SCRATCH: std::cell::Cell<Vec<u8>> = const { std::cell::Cell::new(Vec::new()) };
}

/// An absolute `path` resolved as `mode` says ([`Resolve::Expand`] excepted,
/// which has nothing to do with the cache), passed to `f` where it lies: in the
/// realpath cache when the whole path is there, which is what the walk would
/// look up first.
fn resolve_absolute_with<R>(path: &[u8], mode: Resolve, f: impl FnOnce(&[u8]) -> R) -> Option<R> {
    let f = match direct_cache_key(path) {
        Some(key) => match cache_probe_with(key, path, f) {
            Ok(r) => return Some(r),
            Err(f) => f,
        },
        None => f,
    };
    virtual_file_ex_with(b"", path, mode, f)
}

/// [`tsrm_realpath`], the resolved path passed to `f` where it lies. `f` must
/// not resolve another path: the realpath cache may be borrowed.
pub fn tsrm_realpath_with<R>(path: &[u8], f: impl FnOnce(&[u8]) -> R) -> Option<R> {
    if is_absolute(path) {
        return resolve_absolute_with(path, Resolve::RealPath, f);
    }
    if path.is_empty() {
        // realpath("") returns the current directory.
        return resolve_absolute_with(&sys::getcwd()?, Resolve::RealPath, f);
    }
    let cwd = sys::getcwd().unwrap_or_default();
    virtual_file_ex_with(&cwd, path, Resolve::RealPath, f)
}

/// `expand_filepath()` of an absolute `path`, passed to `f` where it lies; `f`
/// is under the same rule as [`tsrm_realpath_with`]'s.
pub(crate) fn file_path_with<R>(path: &[u8], f: impl FnOnce(&[u8]) -> R) -> Option<R> {
    debug_assert!(is_absolute(path));
    resolve_absolute_with(path, Resolve::FilePath, f)
}

/// `tsrm_realpath()`: the canonical path of an existing file; `""` means
/// the current directory. Relative paths resolve as relative when the
/// current directory is unknown (e.g. removed).
pub fn tsrm_realpath(path: &[u8]) -> Option<Vec<u8>> {
    tsrm_realpath_with(path, <[u8]>::to_vec)
}

#[cfg(test)]
mod tests;
