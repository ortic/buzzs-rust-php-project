// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! PHP strings: [`ZStr`], the `zend_string` of this runtime.
//!
//! References: `Zend/zend_string.h`, `Zend/zend_string.c`,
//! `Zend/zend_smart_str.h`, the string parts of `Zend/zend_operators.c`.
//! The semantics are php-src's. The representation is not a port: it is
//! chosen for the fewest instructions per operation, and every operation is
//! measured against the C library by `perf/bench/string-bench` (its README
//! has the table and the workload data the choices rest on).
//!
//! # Representation
//!
//! A [`ZStr`] is one machine word. Its two low bits say what the word is:
//!
//! | bits | meaning | refcount |
//! |---|---|---|
//! | `00` | pointer to a *counted* block, 8-aligned | yes |
//! | `01` | pointer to an *uncounted* block (interned or static), at an odd address | never touched |
//! | `10` | the string itself: up to 7 bytes stored in the word (little-endian 64-bit targets) | none |
//!
//! A block is php-src's `zend_string`: a 24-byte header (`u32` refcount,
//! `u32` flags, `u64` hash, `usize` length), the bytes, a NUL. Three things
//! are added:
//!
//! * every byte from the length to the end of the block is zero, so strings
//!   are compared, hashed and lower-cased a word or sixteen bytes at a time
//!   with no tail handling;
//! * the flags' top byte names the block's size class when it was allocated
//!   with room to grow (`.=`);
//! * while a block has no hash, its hash field may hold its capacity. A hash
//!   has its top bit set, a capacity has not, so one signed comparison tells
//!   `.=` whether the bytes fit.
//!
//! Copying or releasing an uncounted or in-word string reads no memory: one
//! test of the word decides it. php-src gets the same from the zval's
//! `IS_TYPE_REFCOUNTED` flag; here the handle carries it, so it also holds
//! for array keys and every other holder.
//!
//! In-word strings are canonical: a string of 7 bytes or fewer is always
//! stored in the word, never in a block. Two of them are equal exactly when
//! the words are (bar one flag bit), their hash is a function of the word,
//! and they are never allocated, interned or freed. In the Symfony demo's
//! test run half of all hash computations and 46% of all byte comparisons
//! php-src performs are on such strings.
//!
//! # Hash
//!
//! The cached hash is CRC-32C over the content's 8-byte words (one
//! instruction a word where the CPU has it), seeded with the length, spread
//! by a multiplication, top bit set. It is not `zend_inline_hash_func`:
//! nothing observable depends on that value except where php-src uses it as
//! data, and [`zend_hash_bytes`] is the exact DJBX33A for those places. A
//! build that enables the instruction (`-C target-feature=+sse4.2`, or any
//! `x86-64-v2` and later CPU level) inlines it; otherwise the CPU is asked
//! once and the loop is called.
//!
//! # Interning
//!
//! php-src's model: an interned string is not counted and lives as long as
//! its table. The permanent table lives as long as the thread. An
//! [`InternScope`] is a request: strings interned while it is open are freed
//! together by [`InternScope::leave`], which is `unsafe` because nothing may
//! still hold one of them. A scope that is merely dropped keeps its strings
//! (they become permanent), which is always safe.

#![allow(unexpected_cfgs)]
#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_ptr_alignment,
    clippy::inline_always
)]
#![allow(clippy::cast_possible_wrap, clippy::cast_sign_loss)]

use std::alloc::{self, Layout};
use std::borrow::Cow;
use std::cell::UnsafeCell;
use std::cmp::Ordering;
use std::ffi::c_char;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::marker::PhantomData;
use std::mem::ManuallyDrop;
use std::ops::Deref;
use std::ptr::{self, NonNull};
use std::slice;
use std::sync::atomic::{AtomicPtr, Ordering as AtomicOrdering};

// ---------------------------------------------------------------------------
// Layout
// ---------------------------------------------------------------------------

/// Whether strings of up to [`INLINE_MAX`] bytes are stored in the handle.
/// On for 64-bit little-endian targets; `--cfg zstr_no_inline` turns it off
/// (the benchmark builds both). 32-bit targets (such as `wasm32`) always store
/// strings in heap/static blocks.
pub const INLINE_SHORT: bool =
    cfg!(all(target_pointer_width = "64", target_endian = "little")) && !cfg!(zstr_no_inline);

/// The longest string stored in the handle.
pub const INLINE_MAX: usize = 7;

const TAG_MASK: usize = 3;
const TAG_UNCOUNTED: usize = 1;
const TAG_INLINE: usize = 2;

/// In-word string: bits 2..5 are the length, bit 5 says it came from an
/// interning constructor (what `debug_zval_dump()` prints as `interned`).
const IN_LEN_SHIFT: u32 = 2;
const IN_INTERNED: usize = 1 << 5;
/// The bits of an in-word string that are not part of its value.
const IN_FLAGS: usize = IN_INTERNED;
// `ZStr::identity` builds the mask from the tag.
const _: () = assert!(IN_FLAGS == TAG_INLINE << 4);

/// `_ZSTR_HEADER_SIZE`.
const HDR: usize = 24;
const OFF_FLAGS: usize = 4;
const OFF_HASH: usize = 8;
const OFF_LEN: usize = 16;

/// `IS_STR_INTERNED` (`GC_IMMUTABLE`).
const F_INTERNED: u32 = 1 << 6;
/// `IS_STR_PERMANENT`.
const F_PERMANENT: u32 = 1 << 8;
/// `IS_STR_VALID_UTF8`.
const F_VALID_UTF8: u32 = 1 << 9;
/// The string has no ASCII upper-case byte.
const F_LOWER: u32 = 1 << 10;
/// The block is read-only memory: its header is never written.
const F_STATIC: u32 = 1 << 11;
/// The flags that describe the content, dropped when it changes.
const F_CONTENT: u32 = F_VALID_UTF8 | F_LOWER;
/// The size class of a block allocated with room to grow; 0 = exact.
const CAP_SHIFT: u32 = 24;
/// The size class of a block above [`MAX_SMALL_SIZE`] that holds whole
/// pages: [`pages_size`], what `zend_mm` gives the large or huge request
/// of `zend_string_extend`. A `.=` grows the length in place only while
/// `len + 32` fits those pages, so the size stays what it was allocated
/// with. (Classes of
/// [`class_size`] end at 232, the last one below 2^63.)
const K_PAGES: u32 = 255;
/// `ZEND_MM_PAGE_SIZE` (and `REAL_PAGE_SIZE`, which huge blocks round to).
const PAGE: usize = 4096;
/// What `zend_string_extend` and `zend_string_realloc` request beyond the
/// length: `safe_perealloc(s, len, 1, ZEND_MM_ALIGNED_SIZE(_ZSTR_STRUCT_SIZE(0)))`,
/// so `len + 32` bytes, where `zend_string_alloc` takes
/// `ZEND_MM_ALIGNED_SIZE(_ZSTR_STRUCT_SIZE(len))` ([`exact_size`]). A
/// `.=` therefore stays in place while `len + 32` fits the block's bin or
/// pages, and the capacity a block notes for it is its size less this.
const EXTEND_OVERHEAD: usize = 32;
const _: () = assert!(EXTEND_OVERHEAD == (HDR + 1 + 7) & !7);

/// The length a `.=` can grow a block of `size` bytes to in place.
#[inline(always)]
const fn extend_capacity(size: usize) -> usize {
    size.saturating_sub(EXTEND_OVERHEAD)
}

/// From this size on, [`ZStrBuilder::reserve_exact`] gets a page-rounded
/// block rather than a size class.
const EXACT_RESERVE_MIN: usize = 256 << 10;

/// `ZSTR_MAX_LEN`, kept below `isize::MAX` for `Layout`.
const MAX_LEN: usize = isize::MAX as usize - 4096;

const TOP: u64 = 1 << 63;
const MUL: u64 = 0x9E37_79B9_7F4A_7C15;
const SEED: u32 = 0x9E37_79B9;
const ONES: u64 = 0x0101_0101_0101_0101;

/// The content area of a block for `len` bytes: the bytes, the NUL and the
/// zero padding to the next word. `ZEND_MM_ALIGNED_SIZE(_ZSTR_STRUCT_SIZE(len))`
/// is this plus the header.
#[inline(always)]
const fn area(len: usize) -> usize {
    (len + 8) & !7
}

/// The size of the block `zend_string_alloc(len)` requests.
#[inline(always)]
const fn exact_size(len: usize) -> usize {
    HDR + area(len)
}

/// The size of a [`K_PAGES`] block for `len` bytes: the pages
/// `zend_string_extend(s, len)` gets.
#[inline(always)]
const fn pages_size(len: usize) -> usize {
    (len + EXTEND_OVERHEAD).next_multiple_of(PAGE)
}

/// Size class `k` (1..): `(4 + k % 4) << (3 + k / 4)`: 40, 48, 56, 64, 80,
/// 96, 112, 128, 160, ... (four steps to a doubling, as `zend_mm`'s bins).
#[inline(always)]
const fn class_size(k: u32) -> usize {
    (4 + (k as usize & 3)) << (3 + (k as usize >> 2))
}

/// The smallest class whose size is at least `size` (`size` > 32).
#[inline]
fn class_for(size: usize) -> u32 {
    let s = size - 1;
    let e = (usize::BITS - 1 - s.leading_zeros()) - 2;
    let m = (s >> e) - 4;
    // (4 + m) << e is the largest class size <= s; the next one fits.
    let (e, m) = if m == 3 { (e + 1, 0) } else { (e, m + 1) };
    (((e - 3) << 2) as usize | m) as u32
}

#[inline(always)]
unsafe fn rd16(p: *const u8) -> u16 {
    // SAFETY: the caller guarantees two readable bytes at `p`.
    unsafe { p.cast::<u16>().read_unaligned() }
}
#[inline(always)]
unsafe fn rd32(p: *const u8) -> u32 {
    // SAFETY: the caller guarantees four readable bytes at `p`.
    unsafe { p.cast::<u32>().read_unaligned() }
}
#[inline(always)]
unsafe fn rd64(p: *const u8) -> u64 {
    // SAFETY: the caller guarantees eight readable bytes at `p`.
    unsafe { p.cast::<u64>().read_unaligned() }
}
#[inline(always)]
unsafe fn wr32(p: *mut u8, v: u32) {
    // SAFETY: the caller guarantees four writable bytes at `p`.
    unsafe { p.cast::<u32>().write_unaligned(v) }
}
#[inline(always)]
unsafe fn wr64(p: *mut u8, v: u64) {
    // SAFETY: the caller guarantees eight writable bytes at `p`.
    unsafe { p.cast::<u64>().write_unaligned(v) }
}
#[inline(always)]
unsafe fn len_of(p: *const u8) -> usize {
    // SAFETY: `p` is a block header.
    unsafe { rd64(p.add(OFF_LEN)) as usize }
}
#[inline(always)]
unsafe fn flags_of(p: *const u8) -> u32 {
    // SAFETY: `p` is a block header.
    unsafe { rd32(p.add(OFF_FLAGS)) }
}

/// The 1..=7 bytes at `p` as a word holding them in memory order, the rest
/// zero (what a block's last word holds), without reading past them.
#[inline(always)]
unsafe fn load_tail(p: *const u8, n: usize) -> u64 {
    debug_assert!((1..=7).contains(&n));
    // SAFETY: the caller guarantees `n` readable bytes; every read below
    // lies inside them.
    unsafe {
        if cfg!(target_endian = "little") {
            if n >= 4 {
                u64::from(rd32(p)) | (u64::from(rd32(p.add(n - 4))) << ((n - 4) * 8))
            } else if n >= 2 {
                u64::from(rd16(p)) | (u64::from(rd16(p.add(n - 2))) << ((n - 2) * 8))
            } else {
                u64::from(*p)
            }
        } else {
            let mut b = [0u8; 8];
            ptr::copy_nonoverlapping(p, b.as_mut_ptr(), n);
            u64::from_ne_bytes(b)
        }
    }
}

/// Copies `len` bytes. Up to 32 are moved with two overlapping loads and
/// stores, which is most PHP strings; `memcpy` takes the rest.
#[inline(always)]
unsafe fn copy_bytes(src: *const u8, dst: *mut u8, len: usize) {
    // SAFETY: the caller guarantees `len` readable bytes at `src`, `len`
    // writable ones at `dst`, and that they do not overlap.
    unsafe {
        if len > 32 {
            ptr::copy_nonoverlapping(src, dst, len);
        } else if len >= 16 {
            let a = src.cast::<u128>().read_unaligned();
            let b = src.add(len - 16).cast::<u128>().read_unaligned();
            dst.cast::<u128>().write_unaligned(a);
            dst.add(len - 16).cast::<u128>().write_unaligned(b);
        } else if len >= 8 {
            let a = rd64(src);
            let b = rd64(src.add(len - 8));
            wr64(dst, a);
            wr64(dst.add(len - 8), b);
        } else if len >= 4 {
            let a = rd32(src);
            let b = rd32(src.add(len - 4));
            wr32(dst, a);
            wr32(dst.add(len - 4), b);
        } else if len >= 2 {
            let a = rd16(src);
            let b = rd16(src.add(len - 2));
            dst.cast::<u16>().write_unaligned(a);
            dst.add(len - 2).cast::<u16>().write_unaligned(b);
        } else if len == 1 {
            *dst = *src;
        }
    }
}

/// Whether the 16 bytes at `a` and at `b` are the same.
#[inline(always)]
unsafe fn eq16(a: *const u8, b: *const u8) -> bool {
    // SAFETY: the caller guarantees 16 readable bytes at both.
    #[cfg(target_arch = "x86_64")]
    unsafe {
        use core::arch::x86_64::{_mm_cmpeq_epi8, _mm_loadu_si128, _mm_movemask_epi8};
        _mm_movemask_epi8(_mm_cmpeq_epi8(
            _mm_loadu_si128(a.cast()),
            _mm_loadu_si128(b.cast()),
        )) == 0xffff
    }
    #[cfg(not(target_arch = "x86_64"))]
    unsafe {
        (rd64(a) ^ rd64(b)) | (rd64(a.add(8)) ^ rd64(b.add(8))) == 0
    }
}

/// 0x80 in every byte of `w` that is an ASCII upper-case letter.
#[inline(always)]
const fn upper_mask(w: u64) -> u64 {
    let hept = w & (0x7f * ONES);
    let ge_a = hept + (0x80 - b'A' as u64) * ONES;
    let gt_z = hept + (0x80 - (b'Z' as u64 + 1)) * ONES;
    ge_a & !gt_z & !w & (0x80 * ONES)
}

/// `w` with its ASCII upper-case letters lower-cased.
#[inline(always)]
const fn lower_word(w: u64) -> u64 {
    w | (upper_mask(w) >> 2)
}

// ---------------------------------------------------------------------------
// Hash
// ---------------------------------------------------------------------------

/// CRC-32C, one 64-bit word at a time: the `crc32` instruction, and its
/// software equivalents.
mod crc {
    /// One step, bit by bit. `const`, for strings built at compile time.
    pub(super) const fn word_const(crc: u32, w: u64) -> u32 {
        let mut c = crc as u64 ^ w;
        let mut i = 0;
        while i < 64 {
            c = (c >> 1) ^ (0x82F6_3B78 & 0u64.wrapping_sub(c & 1));
            i += 1;
        }
        c as u32
    }

    /// Slicing-by-8 tables for CPUs without the instruction.
    static TABLES: [[u32; 256]; 8] = {
        let mut t = [[0u32; 256]; 8];
        let mut i = 0;
        while i < 256 {
            let mut c = i as u32;
            let mut k = 0;
            while k < 8 {
                c = (c >> 1) ^ (0x82F6_3B78 & 0u32.wrapping_sub(c & 1));
                k += 1;
            }
            t[0][i] = c;
            i += 1;
        }
        let mut j = 1;
        while j < 8 {
            let mut i = 0;
            while i < 256 {
                t[j][i] = (t[j - 1][i] >> 8) ^ t[0][(t[j - 1][i] & 0xff) as usize];
                i += 1;
            }
            j += 1;
        }
        t
    };

    /// One step from the tables.
    #[inline]
    #[allow(dead_code)]
    pub(super) fn word_soft(crc: u32, w: u64) -> u32 {
        let x = (u64::from(crc) ^ w).to_le_bytes();
        let t = &TABLES;
        t[7][x[0] as usize]
            ^ t[6][x[1] as usize]
            ^ t[5][x[2] as usize]
            ^ t[4][x[3] as usize]
            ^ t[3][x[4] as usize]
            ^ t[2][x[5] as usize]
            ^ t[1][x[6] as usize]
            ^ t[0][x[7] as usize]
    }

    /// Whether the build has the instruction, so that [`word`] is it.
    pub(super) const INLINE: bool = cfg!(any(
        all(target_arch = "x86_64", target_feature = "sse4.2"),
        all(target_arch = "aarch64", target_feature = "crc")
    ));

    /// One step: the instruction where the build has it, else the tables.
    #[cfg(all(target_arch = "x86_64", target_feature = "sse4.2"))]
    #[inline(always)]
    #[allow(unused_unsafe)]
    pub(super) fn word(crc: u32, w: u64) -> u32 {
        // SAFETY: the build requires SSE4.2.
        unsafe { core::arch::x86_64::_mm_crc32_u64(u64::from(crc), w) as u32 }
    }
    #[cfg(all(target_arch = "aarch64", target_feature = "crc"))]
    #[inline(always)]
    #[allow(unused_unsafe)]
    pub(super) fn word(crc: u32, w: u64) -> u32 {
        // SAFETY: the build requires the CRC extension.
        unsafe { core::arch::aarch64::__crc32cd(crc, w) }
    }
    #[cfg(not(any(
        all(target_arch = "x86_64", target_feature = "sse4.2"),
        all(target_arch = "aarch64", target_feature = "crc")
    )))]
    #[inline(always)]
    pub(super) fn word(crc: u32, w: u64) -> u32 {
        word_soft(crc, w)
    }
}

/// Whether the hash loop is compiled into its callers (the build enables
/// the CRC instruction).
pub const HASH_INLINE: bool = crc::INLINE;

#[inline(always)]
const fn hash_finish(crc: u32) -> u64 {
    (crc as u64).wrapping_mul(MUL) | TOP
}

// The hash of a string of `len` bytes is defined over its `n = len / 8 + 1`
// words: the content, zero padded, always ending in a word that holds the
// NUL, which is how a block's area lies in memory. Seeded with the length,
// CRC-32C runs over words 0 and 1, the words in between, and the last two.
// A string of three words therefore takes its middle word twice: that is
// what lets strings of up to 31 bytes, nearly nine in ten, be hashed in
// straight-line code.

/// The CRC of the area at `a` of a block holding `len` bytes.
#[inline(always)]
unsafe fn block_crc(a: *const u8, len: usize, step: impl Fn(u32, u64) -> u32) -> u32 {
    let n = (len >> 3) + 1;
    let mut c = SEED ^ len as u32;
    // SAFETY: the caller guarantees an area of `n` words at `a`.
    unsafe {
        if n == 1 {
            return step(c, rd64(a));
        }
        c = step(step(c, rd64(a)), rd64(a.add(8)));
        if n > 2 {
            let mut i = 2;
            while i + 2 < n {
                c = step(c, rd64(a.add(i * 8)));
                i += 1;
            }
            c = step(step(c, rd64(a.add((n - 2) * 8))), rd64(a.add((n - 1) * 8)));
        }
    }
    c
}

/// [`block_crc`] of the block that would hold the `len` bytes at `p`.
#[inline(always)]
unsafe fn slice_crc(p: *const u8, len: usize, step: impl Fn(u32, u64) -> u32) -> u32 {
    let full = len >> 3;
    let mut c = SEED ^ len as u32;
    // SAFETY: the caller guarantees `len` readable bytes: `full` words and a
    // tail read through `load_tail`.
    unsafe {
        let tail = if len & 7 == 0 {
            0
        } else {
            load_tail(p.add(full * 8), len & 7)
        };
        if full == 0 {
            return step(c, tail);
        }
        c = step(c, rd64(p));
        c = step(c, if full >= 2 { rd64(p.add(8)) } else { tail });
        if full >= 2 {
            let n = full + 1;
            let mut i = 2;
            while i + 2 < n {
                c = step(c, rd64(p.add(i * 8)));
                i += 1;
            }
            c = step(step(c, rd64(p.add((full - 1) * 8))), tail);
        }
    }
    c
}

/// Asking the CPU, for builds that do not require the instruction.
#[cfg(any(
    all(target_arch = "x86_64", not(target_feature = "sse4.2")),
    all(target_arch = "aarch64", not(target_feature = "crc"))
))]
mod dynamic {
    use std::sync::atomic::{AtomicU8, Ordering::Relaxed};

    /// 0 = not asked yet, 1 = the CPU has the instruction, 2 = it has not.
    static HAVE: AtomicU8 = AtomicU8::new(0);

    #[cold]
    fn ask() -> bool {
        #[cfg(target_arch = "x86_64")]
        let have = std::arch::is_x86_feature_detected!("sse4.2");
        #[cfg(target_arch = "aarch64")]
        let have = std::arch::is_aarch64_feature_detected!("crc");
        HAVE.store(if have { 1 } else { 2 }, Relaxed);
        have
    }

    #[inline(always)]
    pub(super) fn have() -> bool {
        match HAVE.load(Relaxed) {
            1 => true,
            2 => false,
            _ => ask(),
        }
    }

    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "sse4.2")]
    #[allow(unused_unsafe)]
    pub(super) unsafe fn block_hw(a: *const u8, len: usize) -> u32 {
        // SAFETY: the CPU has the instruction, as this function requires; it
        // works on registers only.
        let step =
            |c: u32, w: u64| unsafe { core::arch::x86_64::_mm_crc32_u64(u64::from(c), w) as u32 };
        // SAFETY: forwarded.
        unsafe { super::block_crc(a, len, step) }
    }
    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "sse4.2")]
    #[allow(unused_unsafe)]
    pub(super) unsafe fn slice_hw(p: *const u8, len: usize) -> u32 {
        // SAFETY: the CPU has the instruction, as this function requires; it
        // works on registers only.
        let step =
            |c: u32, w: u64| unsafe { core::arch::x86_64::_mm_crc32_u64(u64::from(c), w) as u32 };
        // SAFETY: forwarded.
        unsafe { super::slice_crc(p, len, step) }
    }

    #[cfg(target_arch = "aarch64")]
    #[target_feature(enable = "crc")]
    #[allow(unused_unsafe)]
    pub(super) unsafe fn block_hw(a: *const u8, len: usize) -> u32 {
        // SAFETY: the CPU has the instruction, as this function requires; it
        // works on registers only.
        let step = |c: u32, w: u64| unsafe { core::arch::aarch64::__crc32cd(c, w) };
        // SAFETY: forwarded.
        unsafe { super::block_crc(a, len, step) }
    }
    #[cfg(target_arch = "aarch64")]
    #[target_feature(enable = "crc")]
    #[allow(unused_unsafe)]
    pub(super) unsafe fn slice_hw(p: *const u8, len: usize) -> u32 {
        // SAFETY: the CPU has the instruction, as this function requires; it
        // works on registers only.
        let step = |c: u32, w: u64| unsafe { core::arch::aarch64::__crc32cd(c, w) };
        // SAFETY: forwarded.
        unsafe { super::slice_crc(p, len, step) }
    }
}

/// Computes and stores the hash of a block.
#[cfg(not(any(
    all(target_arch = "x86_64", not(target_feature = "sse4.2")),
    all(target_arch = "aarch64", not(target_feature = "crc"))
)))]
#[inline(never)]
unsafe fn hash_block(p: *mut u8) -> u64 {
    // SAFETY: `p` is a writable block header; its area holds the words.
    unsafe {
        let h = hash_finish(block_crc(p.add(HDR), len_of(p), crc::word));
        wr64(p.add(OFF_HASH), h);
        h
    }
}

/// Computes and stores the hash of a block.
#[cfg(any(
    all(target_arch = "x86_64", not(target_feature = "sse4.2")),
    all(target_arch = "aarch64", not(target_feature = "crc"))
))]
#[inline(never)]
unsafe fn hash_block(p: *mut u8) -> u64 {
    // SAFETY: `p` is a writable block header; its area holds the words; the
    // instruction is used when the CPU has it.
    unsafe {
        let (a, len) = (p.add(HDR), len_of(p));
        let c = if dynamic::have() {
            dynamic::block_hw(a, len)
        } else {
            block_crc(a, len, crc::word_soft)
        };
        let h = hash_finish(c);
        wr64(p.add(OFF_HASH), h);
        h
    }
}

/// The hash a block holding `bytes` has.
#[cfg(not(any(
    all(target_arch = "x86_64", not(target_feature = "sse4.2")),
    all(target_arch = "aarch64", not(target_feature = "crc"))
)))]
#[inline]
fn hash_slice(bytes: &[u8]) -> u64 {
    // SAFETY: `bytes` is readable for its length.
    hash_finish(unsafe { slice_crc(bytes.as_ptr(), bytes.len(), crc::word) })
}

/// The hash a block holding `bytes` has.
#[cfg(any(
    all(target_arch = "x86_64", not(target_feature = "sse4.2")),
    all(target_arch = "aarch64", not(target_feature = "crc"))
))]
#[inline]
fn hash_slice(bytes: &[u8]) -> u64 {
    let (p, len) = (bytes.as_ptr(), bytes.len());
    // SAFETY: `bytes` is readable for its length; the instruction is used
    // when the CPU has it.
    hash_finish(unsafe {
        if dynamic::have() {
            dynamic::slice_hw(p, len)
        } else {
            slice_crc(p, len, crc::word_soft)
        }
    })
}

/// [`hash_slice`] through the tables, whatever the CPU has.
#[cfg(test)]
fn hash_slice_soft(bytes: &[u8]) -> u64 {
    // SAFETY: `bytes` is readable for its length.
    hash_finish(unsafe { slice_crc(bytes.as_ptr(), bytes.len(), crc::word_soft) })
}

/// `dst.copy_from_slice(src)` through [`copy_bytes`], for the short pieces
/// strings are mostly built of (a one-byte piece through `memcpy` was a
/// call of ~15 instructions).
///
/// # Panics
/// When `dst` and `src` differ in length, as `copy_from_slice` does.
#[inline(always)]
#[allow(clippy::inline_always)] // once per piece of a joined string
pub fn copy_short(dst: &mut [u8], src: &[u8]) {
    assert_eq!(dst.len(), src.len(), "copy_short: lengths differ");
    // SAFETY: both slices hold `src.len()` bytes, and a shared and a
    // mutable borrow never overlap.
    unsafe { copy_bytes(src.as_ptr(), dst.as_mut_ptr(), src.len()) };
}

/// Word `i` of the area a block holding `bytes` has.
const fn const_word(bytes: &[u8], i: usize) -> u64 {
    let mut w = [0u8; 8];
    let mut k = 0;
    while k < 8 && i * 8 + k < bytes.len() {
        w[k] = bytes[i * 8 + k];
        k += 1;
    }
    u64::from_ne_bytes(w)
}

/// [`hash_slice`] at compile time.
const fn hash_const(bytes: &[u8]) -> u64 {
    let len = bytes.len();
    let n = len / 8 + 1;
    let mut c = SEED ^ len as u32;
    if n == 1 {
        return hash_finish(crc::word_const(c, const_word(bytes, 0)));
    }
    c = crc::word_const(
        crc::word_const(c, const_word(bytes, 0)),
        const_word(bytes, 1),
    );
    if n > 2 {
        let mut i = 2;
        while i + 2 < n {
            c = crc::word_const(c, const_word(bytes, i));
            i += 1;
        }
        c = crc::word_const(
            crc::word_const(c, const_word(bytes, n - 2)),
            const_word(bytes, n - 1),
        );
    }
    hash_finish(c)
}

/// The hash of an in-word string: its value bits folded by a multiplication.
#[inline(always)]
const fn hash_inline(bits: usize) -> u64 {
    let m = ((bits & !IN_FLAGS) as u128).wrapping_mul(MUL as u128);
    ((m >> 64) as u64 ^ m as u64) | TOP
}

/// `zend_hash_func` / `zend_inline_hash_func`: DJBX33A, bit for bit, for the
/// places where php-src uses the value as data (a phar entry's inode). Bytes
/// are `char`s, so signed where C's are.
#[must_use]
pub fn zend_hash_bytes(s: &[u8]) -> u64 {
    #[inline(always)]
    fn c(b: u8) -> u64 {
        i64::from(b as c_char) as u64
    }
    let mut h: u64 = 5381;
    let mut chunks = s.chunks_exact(4);
    for q in &mut chunks {
        h = h
            .wrapping_mul(33 * 33 * 33 * 33)
            .wrapping_add(c(q[0]).wrapping_mul(33 * 33 * 33))
            .wrapping_add(c(q[1]).wrapping_mul(33 * 33))
            .wrapping_add(c(q[2]).wrapping_mul(33))
            .wrapping_add(c(q[3]));
    }
    for &b in chunks.remainder() {
        h = h.wrapping_mul(33).wrapping_add(c(b));
    }
    h | TOP
}

/// The hash a [`ZStr`] of `bytes` has ([`ZStr::hash_value`]), without
/// making one (`zend_hash_func` for `zend_hash_str_find`).
#[inline]
#[must_use]
pub fn hash_of(bytes: &[u8]) -> u64 {
    if INLINE_SHORT && bytes.len() <= INLINE_MAX {
        // SAFETY: `bytes` is readable for its length.
        return hash_inline(unsafe { inline_from(bytes.as_ptr(), bytes.len(), 0) });
    }
    hash_slice(bytes)
}

/// For `perf/bench/string-bench`: the hash a block holding `bytes` gets.
#[doc(hidden)]
#[inline]
#[must_use]
pub fn bench_hash_slice(bytes: &[u8]) -> u64 {
    hash_slice(bytes)
}

// ---------------------------------------------------------------------------
// Blocks
// ---------------------------------------------------------------------------

#[cold]
#[inline(never)]
fn too_long() -> ! {
    // More than any allocation can be: refused by the memory limit ("Hard
    // memory limit of ... exhausted"), else out of memory.
    let size = isize::MAX as usize & !7;
    // SAFETY: a non-zero multiple of 8, at most `isize::MAX`.
    // (`black_box`: an allocation nothing uses is one the compiler drops.)
    std::hint::black_box(unsafe { alloc::alloc(Layout::from_size_align_unchecked(size, 8)) });
    out_of_memory()
}

#[cold]
#[inline(never)]
fn out_of_memory() -> ! {
    // `zend_out_of_memory`.
    eprintln!("Out of memory");
    std::process::exit(1)
}

#[inline(always)]
unsafe fn raw_alloc(size: usize) -> *mut u8 {
    // SAFETY: `size` is a non-zero multiple of 8 below `isize::MAX`.
    unsafe {
        let p = alloc::alloc(Layout::from_size_align_unchecked(size, 8));
        if p.is_null() {
            out_of_memory();
        }
        p
    }
}

/// A counted block for `len` bytes (at most `MAX_LEN`, which the caller has
/// seen to), refcount 1, no hash, flags `flags`. The last word of the area
/// is zero; the caller writes exactly `len` bytes.
#[inline(always)]
unsafe fn new_block(len: usize, flags: u32) -> *mut u8 {
    debug_assert!(len <= MAX_LEN);
    let size = exact_size(len);
    // SAFETY: `size` >= 32; the stores lie inside the block.
    unsafe {
        let p = raw_alloc(size);
        wr64(p, 1 | (flags as u64) << 32);
        wr64(p.add(OFF_HASH), 0);
        wr64(p.add(OFF_LEN), len as u64);
        wr64(p.add(size - 8), 0);
        p
    }
}

/// `ZEND_MM_MAX_SMALL_SIZE`: the largest block `zend_mm` serves from a bin
/// (`php-memlimit`'s `heap::MAX_SMALL_SIZE`). From 32 bytes up to it, the
/// bins are exactly the size classes of [`class_size`].
const MAX_SMALL_SIZE: usize = 3072;
const _: () = assert!(class_size(26) == MAX_SMALL_SIZE);

/// The longest string whose block a bin serves.
const BIN_MAX_LEN: usize = MAX_SMALL_SIZE - HDR - 1;
const _: () = assert!(
    exact_size(BIN_MAX_LEN) == MAX_SMALL_SIZE && exact_size(BIN_MAX_LEN + 1) > MAX_SMALL_SIZE
);

/// The longest string whose block a bin still serves when it was extended
/// to its length ([`EXTEND_OVERHEAD`]): the longest [`ZStr::concat_steps`]
/// makes.
const STEPS_MAX_LEN: usize = MAX_SMALL_SIZE - EXTEND_OVERHEAD;

/// The bin of a request of `32 + 8 * i` bytes (`ZEND_MM_SMALL_SIZE_TO_BIN`
/// and `bin_data_size[]` in one load): its size in the low 16 bits, its
/// size class ([`class_size`]; 0 for the 32 bytes no class has) where a
/// block's flags hold it.
static BINS: [u32; (MAX_SMALL_SIZE - 32) / 8 + 1] = {
    let mut t = [32; (MAX_SMALL_SIZE - 32) / 8 + 1];
    let (mut i, mut k) = (1, 1);
    while i < t.len() {
        if class_size(k) < 32 + 8 * i {
            k += 1;
        }
        // (Both parts are far below 2^16.)
        #[allow(clippy::cast_possible_truncation)]
        let size = class_size(k) as u32;
        t[i] = size | (k << CAP_SHIFT);
        i += 1;
    }
    t
};

/// What `zend_mm` charges for a block of `size` (> 32) bytes: its bin up to
/// [`MAX_SMALL_SIZE`], whole pages above.
fn zend_charge(size: usize) -> usize {
    if size <= MAX_SMALL_SIZE {
        class_size(class_for(size))
    } else {
        size.next_multiple_of(4096)
    }
}

/// A counted block for `len` bytes that takes its whole allocator bin, as
/// `zend_string_alloc` gets a `zend_mm` bin and `zend_string_extend` then
/// keeps the block while the new length fits (`zend_mm_realloc_heap`): a
/// block of up to [`MAX_SMALL_SIZE`] bytes is allocated at its bin's size,
/// the size class recorded in the flags and the capacity in the hash field,
/// so a `.=` onto it appends in place. Larger ones are exact. Refcount 1,
/// flags `flags`; every byte from the end of the `len` bytes' last word to
/// the end of the block is zero, and the caller writes exactly `len` bytes.
/// `php-memlimit` charges the bin either way, so `memory_get_usage()` is the
/// same as for [`new_block`].
#[inline(always)]
unsafe fn new_block_bin(len: usize, flags: u32) -> *mut u8 {
    debug_assert!(len <= MAX_LEN);
    if crate::hint::unexpected(len > BIN_MAX_LEN) {
        // SAFETY: forwarded.
        return unsafe { new_block(len, flags) };
    }
    let exact = exact_size(len);
    let bin = BINS[len >> 3];
    let size = (bin & 0xffff) as usize;
    let k = if size == exact { 0 } else { bin & !0xffff };
    // SAFETY: a bin's size is a multiple of 8 from 32 to `MAX_SMALL_SIZE`,
    // and at least `exact`; the stores lie inside the block.
    unsafe {
        std::hint::assert_unchecked(size >= exact && size <= MAX_SMALL_SIZE);
        let p = raw_alloc(size);
        wr64(p, 1 | u64::from(flags | k) << 32);
        // No hash yet: the field holds the capacity, for a later `.=`.
        wr64(p.add(OFF_HASH), (size - EXTEND_OVERHEAD) as u64);
        wr64(p.add(OFF_LEN), len as u64);
        // The word holding the NUL, then the rest of the bin: one more word
        // at most where the bins are 16 bytes apart or less.
        wr64(p.add(exact - 8), 0);
        if size <= 128 {
            wr64(p.add(size - 8), 0);
        } else {
            let mut i = exact;
            if size - i <= 64 {
                while i < size {
                    wr64(p.add(i), 0);
                    i += 8;
                }
            } else {
                ptr::write_bytes(p.add(i), 0, size - i);
            }
        }
        p
    }
}

/// The block a string has that `zend_string_extend` brought to `len` bytes
/// (8 to [`STEPS_MAX_LEN`]; [`extend_target`]): the bin of a request of
/// `len + 32` bytes, so with eight bytes and more behind the string. The
/// caller writes those of the string and zeroes the eight behind it; the
/// rest is zero.
#[inline(always)]
unsafe fn new_block_extended(len: usize, flags: u32) -> *mut u8 {
    debug_assert!((8..=STEPS_MAX_LEN).contains(&len));
    let bin = BINS[(len + 7) >> 3];
    let size = (bin & 0xffff) as usize;
    // SAFETY: a bin's size is a multiple of 8 from `len + 32` to
    // `MAX_SMALL_SIZE`; the stores lie inside the block.
    unsafe {
        std::hint::assert_unchecked(size >= len + EXTEND_OVERHEAD && size <= MAX_SMALL_SIZE);
        let p = raw_alloc(size);
        wr64(p, 1 | u64::from(flags | (bin & !0xffff)) << 32);
        wr64(p.add(OFF_HASH), (size - EXTEND_OVERHEAD) as u64);
        wr64(p.add(OFF_LEN), len as u64);
        if size <= 128 {
            // (These bins are at most 16 bytes apart.)
            wr64(p.add(size - 16), 0);
            wr64(p.add(size - 8), 0);
        } else {
            let mut i = exact_size(len);
            if size - i <= 64 {
                while i < size {
                    wr64(p.add(i), 0);
                    i += 8;
                }
            } else {
                ptr::write_bytes(p.add(i), 0, size - i);
            }
        }
        p
    }
}

/// The length of `parts` together, and whether all of them are valid UTF-8
/// ([`F_VALID_UTF8`]) as far as that is known; `None` as soon as one is
/// empty.
#[inline(always)]
fn measure<const N: usize>(parts: &[&ZStr; N]) -> Option<(usize, u32)> {
    let (mut len, mut flags, mut words) = (0, F_VALID_UTF8, 0);
    for s in parts {
        if s.is_inline() {
            let n = (s.bits() >> IN_LEN_SHIFT) & 7;
            if n == 0 {
                return None;
            }
            words |= s.bits() as u64 >> 8;
            // (Strings in memory: no sum of a few lengths overflows.)
            len += n;
        } else {
            let p = s.0.as_ptr();
            // SAFETY: a block. (One in the handle is any that short.)
            unsafe {
                len += len_of(p);
                flags &= flags_of(p);
            }
        }
    }
    if words & (0x80 * ONES) != 0 {
        flags = 0;
    }
    Some((len, flags))
}

/// The bytes of `parts`, none of them empty, at `at` one behind the other.
/// A part of up to seven bytes is stored as its word and one of up to 16 as
/// two, whose other bytes the next part covers.
///
/// # Safety
/// The bytes of all the parts and eight more are writable at `at`, and no
/// part's own.
#[inline(always)]
unsafe fn write_parts<const N: usize>(mut at: *mut u8, parts: &[&ZStr; N]) {
    for s in parts {
        // SAFETY: a part in the handle has a byte or more and is stored as
        // eight; one in a block has eight or more and is stored as 16, which
        // its area holds as well (`area`), or as its length: at most eight
        // bytes behind the last part.
        unsafe {
            if s.is_inline() {
                wr64(at, s.bits() as u64 >> 8);
                at = at.add((s.bits() >> IN_LEN_SHIFT) & 7);
            } else {
                let p = s.0.as_ptr();
                let n = len_of(p);
                debug_assert!(n > INLINE_MAX);
                let src = p.add(HDR).cast_const();
                at.cast::<u128>()
                    .write_unaligned(src.cast::<u128>().read_unaligned());
                if n > 16 {
                    if n <= 32 {
                        at.add(n - 16)
                            .cast::<u128>()
                            .write_unaligned(src.add(n - 16).cast::<u128>().read_unaligned());
                    } else {
                        ptr::copy_nonoverlapping(src.add(16), at.add(16), n - 16);
                    }
                }
                at = at.add(n);
            }
        }
    }
    // SAFETY: the eight bytes behind the last part.
    unsafe { wr64(at, 0) }
}

/// The size a counted block was allocated with.
#[inline(always)]
unsafe fn block_size(p: *const u8) -> usize {
    // SAFETY: `p` is a counted block header.
    unsafe {
        let k = flags_of(p) >> CAP_SHIFT;
        if k == 0 {
            exact_size(len_of(p))
        } else if k == K_PAGES {
            pages_size(len_of(p))
        } else {
            class_size(k)
        }
    }
}

#[inline(never)]
pub unsafe fn free_block(p: *mut u8) {
    // SAFETY: the caller's.
    unsafe { free_block_here(p) }
}

/// [`free_block`] inline, for a loop over many handles.
///
/// # Safety
///
/// As [`free_block`].
#[inline(always)]
#[allow(clippy::inline_always)] // in the walk over the elements of an array
pub(crate) unsafe fn free_block_here(p: *mut u8) {
    // SAFETY: `p` is a counted block nobody references any more.
    unsafe {
        let size = block_size(p);
        alloc::dealloc(p, Layout::from_size_align_unchecked(size, 8));
    }
}

/// A new counted block holding the `len` bytes of a slice at `src` (a slice
/// that exists is short enough).
#[inline(always)]
unsafe fn block_of(src: *const u8, len: usize, flags: u32) -> *mut u8 {
    // SAFETY: the caller guarantees `len` readable bytes at `src`.
    unsafe {
        let p = new_block(len, flags);
        copy_bytes(src, p.add(HDR), len);
        p
    }
}

/// A new counted block holding `a` then `b` (`concat_function`'s
/// `zend_string_alloc` and two `memcpy`s), of its whole bin
/// ([`new_block_bin`]), so that a `.=` onto the result, or the next step of
/// an `a . b . c` chain, appends in place.
#[inline(always)]
unsafe fn block_of2(a: *const u8, la: usize, b: *const u8, lb: usize, flags: u32) -> *mut u8 {
    // Two slice lengths do not overflow.
    if la + lb > MAX_LEN {
        too_long();
    }
    // SAFETY: the caller guarantees the two byte ranges.
    unsafe {
        let p = new_block_bin(la + lb, flags);
        copy_bytes(a, p.add(HDR), la);
        copy_bytes(b, p.add(HDR + la), lb);
        p
    }
}

#[inline(always)]
const fn inline_bits(word: u64, len: usize, flags: usize) -> usize {
    ((word as usize) << 8) | (len << IN_LEN_SHIFT) | TAG_INLINE | flags
}

/// The in-word string of the `len` (<= 7) bytes at `p`.
#[inline(always)]
unsafe fn inline_from(p: *const u8, len: usize, flags: usize) -> usize {
    debug_assert!(len <= INLINE_MAX);
    let w = if len == 0 {
        0
    } else {
        // SAFETY: the caller guarantees `len` readable bytes.
        unsafe { load_tail(p, len) }
    };
    inline_bits(w, len, flags)
}

/// Whether bytes 16 .. `ar` - 16 of two areas of `ar` bytes (a multiple of
/// 8, at least 40) are equal.
#[inline(never)]
unsafe fn area_eq_mid(a: *const u8, b: *const u8, ar: usize) -> bool {
    // SAFETY: the caller guarantees `ar` readable bytes at both.
    unsafe {
        if ar > 128 {
            return slice::from_raw_parts(a.add(16), ar - 32)
                == slice::from_raw_parts(b.add(16), ar - 32);
        }
        let mut i = 16;
        while i < ar - 16 {
            if !eq16(a.add(i), b.add(i)) {
                return false;
            }
            i += 16;
        }
        true
    }
}

/// Whether the two blocks hold the same bytes (they are not the same block).
#[inline(always)]
unsafe fn blocks_eq(p: *const u8, q: *const u8) -> bool {
    // SAFETY: both are block headers. Their areas are zero padded, so whole
    // words are compared.
    unsafe {
        let len = len_of(p);
        if len != len_of(q) {
            return false;
        }
        let (a, b) = (p.add(HDR), q.add(HDR));
        if INLINE_SHORT {
            // A block holds 8 bytes or more: its area is at least 16.
            if !eq16(a, b) {
                return false;
            }
            if len < 16 {
                return true;
            }
            let ar = area(len);
            if !eq16(a.add(ar - 16), b.add(ar - 16)) {
                return false;
            }
            len < 32 || area_eq_mid(a, b, ar)
        } else {
            let mut i = 0;
            while i < area(len) {
                if rd64(a.add(i)) != rd64(b.add(i)) {
                    return false;
                }
                i += 8;
            }
            true
        }
    }
}

/// Whether the area at `a` (zero padded) holds the `len` bytes at `s`.
#[inline(always)]
unsafe fn area_eq_slice(a: *const u8, s: *const u8, len: usize) -> bool {
    // SAFETY: the caller guarantees an area for `len` bytes at `a` and `len`
    // readable bytes at `s`.
    unsafe {
        if len >= 16 {
            if len <= 32 {
                eq16(a, s) && eq16(a.add(len - 16), s.add(len - 16))
            } else {
                slice::from_raw_parts(a, len) == slice::from_raw_parts(s, len)
            }
        } else if len >= 8 {
            rd64(a) == rd64(s) && rd64(a.add(len - 8)) == rd64(s.add(len - 8))
        } else {
            len == 0 || rd64(a) == load_tail(s, len)
        }
    }
}

// ---------------------------------------------------------------------------
// ZStr
// ---------------------------------------------------------------------------

/// A PHP string: bytes, not text. One word; see the module documentation.
///
/// It is neither `Send` nor `Sync`: the refcount is not atomic, as in a
/// non-thread-safe php-src.
#[repr(transparent)]
pub struct ZStr(NonNull<u8>);

const _: () = assert!(
    size_of::<ZStr>() == size_of::<usize>() && size_of::<Option<ZStr>>() == size_of::<usize>()
);

impl ZStr {
    #[inline(always)]
    const fn from_bits(bits: usize) -> ZStr {
        // SAFETY: an in-word string has its tag bit set, so it is not zero.
        ZStr(unsafe { NonNull::new_unchecked(ptr::without_provenance_mut(bits)) })
    }

    #[inline(always)]
    unsafe fn from_block(p: *mut u8) -> ZStr {
        // SAFETY: the caller passes a block header, which is not null.
        ZStr(unsafe { NonNull::new_unchecked(p) })
    }

    /// [`from_block`](Self::from_block) of a block just allocated: counted,
    /// which whoever stores the string as a `Value` need not test again.
    ///
    /// # Safety
    /// `p` is what [`raw_alloc`] gave (not an uncounted block, whose handle
    /// is odd).
    #[inline(always)]
    unsafe fn from_new_block(p: *mut u8) -> ZStr {
        // SAFETY: an allocation aligned to 8 has neither tag bit set.
        unsafe {
            std::hint::assert_unchecked(p.addr() & TAG_MASK == 0);
            ZStr::from_block(p)
        }
    }

    #[inline(always)]
    pub(crate) fn bits(&self) -> usize {
        self.0.as_ptr().addr()
    }

    #[inline(always)]
    pub(crate) fn is_inline(&self) -> bool {
        INLINE_SHORT && self.bits() & TAG_INLINE != 0
    }

    /// The string of `bytes` (`zend_string_init`).
    #[inline(always)]
    #[must_use]
    pub fn new(bytes: impl AsRef<[u8]>) -> ZStr {
        ZStr::from_slice(bytes.as_ref())
    }

    #[inline(always)]
    fn from_slice(b: &[u8]) -> ZStr {
        let len = b.len();
        // SAFETY: `b` is `len` readable bytes.
        unsafe {
            if INLINE_SHORT && len <= INLINE_MAX {
                return ZStr::from_bits(inline_from(b.as_ptr(), len, 0));
            }
            ZStr::from_new_block(block_of(b.as_ptr(), len, 0))
        }
    }

    /// The string of `bytes`, which are ASCII: marked valid UTF-8
    /// (`zend_long_to_str`, `zend_double_to_str` results).
    #[inline(always)]
    #[must_use]
    pub fn from_ascii(bytes: &[u8]) -> ZStr {
        debug_assert!(bytes.is_ascii());
        let len = bytes.len();
        // SAFETY: `bytes` is `len` readable bytes.
        unsafe {
            if INLINE_SHORT && len <= INLINE_MAX {
                return ZStr::from_bits(inline_from(bytes.as_ptr(), len, 0));
            }
            ZStr::from_new_block(block_of(bytes.as_ptr(), len, F_VALID_UTF8))
        }
    }

    /// The empty string (`ZSTR_EMPTY_ALLOC()`): interned, never allocated.
    #[inline(always)]
    #[must_use]
    pub const fn empty() -> ZStr {
        if INLINE_SHORT {
            ZStr::from_bits(inline_bits(0, 0, IN_INTERNED))
        } else {
            ZStr::from_static(&EMPTY_STATIC)
        }
    }

    /// The one-byte string of `c` (`ZSTR_CHAR(c)`): interned, never allocated.
    #[inline(always)]
    #[must_use]
    pub fn from_byte(c: u8) -> ZStr {
        if INLINE_SHORT {
            ZStr::from_bits(inline_bits(c as u64, 1, IN_INTERNED))
        } else {
            ZStr::from_static(&ONE_BYTE_STATICS[c as usize])
        }
    }

    /// The handle of a string built at compile time (see [`zstr!`]); in the
    /// word when it fits.
    #[inline(always)]
    #[must_use]
    pub const fn from_static<const N: usize>(s: &'static StaticStr<N>) -> ZStr {
        if INLINE_SHORT && N == static_len(0) {
            // An array of this size holds a string of at most 7 bytes: its
            // length is the low byte of the header's length field.
            let n = s.0[1 + OFF_LEN] as usize;
            let mut w = 0u64;
            let mut i = 0;
            while i < n {
                w |= (s.0[1 + HDR + i] as u64) << (i * 8);
                i += 1;
            }
            return ZStr::from_bits(inline_bits(w, n, IN_INTERNED));
        }
        // SAFETY: the header is one byte into the array, at an odd address;
        // it is flagged static, so nothing writes through the pointer.
        ZStr(unsafe { NonNull::new_unchecked(s.0.as_ptr().add(1).cast_mut()) })
    }

    /// `ZSTR_LEN`.
    #[inline(always)]
    #[must_use]
    pub fn len(&self) -> usize {
        if self.is_inline() {
            (self.bits() >> IN_LEN_SHIFT) & 7
        } else {
            // SAFETY: not in-word, so a block.
            unsafe { len_of(self.0.as_ptr()) }
        }
    }

    #[inline(always)]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        if INLINE_SHORT {
            // The empty string is always in the word.
            self.bits() & !IN_FLAGS == TAG_INLINE
        } else {
            self.len() == 0
        }
    }

    /// `ZSTR_VAL`: the bytes. For a string kept in a block they are followed
    /// by a NUL.
    #[inline(always)]
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        // SAFETY: an in-word string's bytes are bytes 1.. of the handle
        // itself, borrowed with it; a block's follow its header.
        unsafe {
            if self.is_inline() {
                let len = (self.bits() >> IN_LEN_SHIFT) & 7;
                slice::from_raw_parts(ptr::from_ref(self).cast::<u8>().add(1), len)
            } else {
                let p = self.0.as_ptr();
                slice::from_raw_parts(p.add(HDR), len_of(p))
            }
        }
    }

    /// Whether the two handles are the same string object (`s1 == s2` on
    /// `zend_string*`); for in-word strings, the same value and origin.
    #[inline(always)]
    #[must_use]
    pub fn ptr_eq(a: &ZStr, b: &ZStr) -> bool {
        a.bits() == b.bits()
    }

    /// The string as a boolean (`i_zend_is_true`): false when it is empty or
    /// "0". An uncounted block is not read for it, a cache line often no
    /// longer there (a literal of a request long ago): what is so short is
    /// in the word.
    #[inline(always)]
    #[must_use]
    pub fn truth(&self) -> bool {
        if INLINE_SHORT && self.bits() & TAG_MASK == TAG_UNCOUNTED {
            debug_assert!(self.len() > INLINE_MAX, "a short uncounted block");
            return true;
        }
        let s = self.as_bytes();
        s.len() > 1 || s.first().is_some_and(|&c| c != b'0')
    }

    /// `ZSTR_IS_INTERNED`.
    #[inline(always)]
    #[must_use]
    pub fn is_interned(&self) -> bool {
        let b = self.bits();
        if INLINE_SHORT && b & TAG_INLINE != 0 {
            b & IN_INTERNED != 0
        } else {
            b & TAG_UNCOUNTED != 0
        }
    }

    /// Whether copies of this handle are counted. Copying or dropping one
    /// that is not touches no memory.
    #[inline(always)]
    #[must_use]
    pub fn is_counted(&self) -> bool {
        self.bits() & TAG_MASK == 0
    }

    /// Whether the handle's word ([`ZStr::identity`]) stands for this
    /// string as long as the thread lives: an in-word string, or a block of
    /// the permanent table or of static memory, which is never freed. (A
    /// request's interned string is not counted either, but after
    /// [`InternScope::leave`] its address may be another string's.)
    #[inline]
    #[must_use]
    pub fn is_permanent(&self) -> bool {
        // SAFETY: not in the word: a block.
        self.is_inline()
            || (!self.is_counted() && unsafe { flags_of(self.0.as_ptr()) } & F_PERMANENT != 0)
    }

    /// Whether this handle is the same string in every process that `same`
    /// answers for: it is one that lies in the handle, or not counted and at
    /// an address `same` holds for.
    pub fn is_same_at(&self, same: &dyn Fn(usize) -> bool) -> bool {
        self.is_inline() || (!self.is_counted() && same(self.bits() & !TAG_MASK))
    }

    /// `zend_string_refcount`: 1 for a string that is not counted.
    #[inline]
    #[must_use]
    pub fn refcount(&self) -> u32 {
        if self.is_counted() {
            // SAFETY: a counted block.
            unsafe { rd32(self.0.as_ptr()) }
        } else {
            1
        }
    }

    /// Whether this handle is the sole owner of a heap-allocated, counted
    /// string block (`is_counted() && refcount() == 1`). Mutating or shrinking
    /// such a string in place is invisible to all PHP observers, including
    /// `debug_zval_dump()`.
    #[inline(always)]
    #[must_use]
    pub fn is_unique_counted(&self) -> bool {
        self.is_counted() && {
            // SAFETY: `self.is_counted()` proves `self.0` points to a live block.
            unsafe { rd32(self.0.as_ptr()) == 1 }
        }
    }

    /// The handle as a word, and the mask under which two handles of the
    /// same string are equal words: for a table that tests a key by
    /// identity before it compares bytes. Handles that differ under the
    /// mask may still be equal strings (two blocks with the same bytes).
    #[inline(always)]
    #[must_use]
    pub fn identity(&self) -> (usize, usize) {
        let b = self.bits();
        // An in-word string says where it came from in one bit.
        (
            b,
            if INLINE_SHORT {
                !((b & TAG_INLINE) << 4)
            } else {
                usize::MAX
            },
        )
    }

    /// Pre-loaded-word string equality for tight loops (`in_array` strict
    /// search): rejects equal-length non-matches in one register compare on
    /// the first 8 bytes (already in the same cache line as `OFF_LEN`) and
    /// settles `<= 16`-byte blocks without calling `memcmp`.
    ///
    /// # Safety
    /// `word` is the raw bits of a live `ZStr` (inline or block); `needle_ptr`
    /// points to `needle_len` valid bytes of a heap `ZStr` with bits
    /// `needle_bits`; when `INLINE_SHORT` is true, `needle_w0` and `needle_w1`
    /// are the first two 8-byte words at `needle_ptr` (which is at least 16
    /// bytes, zero-padded).
    #[cold]
    #[inline(never)]
    unsafe fn eq_heap_tail_cold(hdr: *const u8, needle_ptr: *const u8, needle_len: usize) -> bool {
        // SAFETY: caller verified `len == needle_len > 16` and both buffers hold `needle_len` bytes.
        unsafe {
            std::slice::from_raw_parts(hdr.add(HDR + 16), needle_len - 16)
                == std::slice::from_raw_parts(needle_ptr.add(16), needle_len - 16)
        }
    }

    #[inline(always)]
    pub(crate) unsafe fn eq_heap_word_fast_le8(
        word: usize,
        needle_bits: usize,
        needle_len: usize,
        needle_w0: u64,
    ) -> bool {
        if word == needle_bits {
            return true;
        }
        if INLINE_SHORT && word & TAG_INLINE != 0 {
            return false;
        }
        let hdr = word as *const u8;
        // SAFETY: non-inline `ZStr` word is already the exact block header
        // pointer (counted blocks are 4-byte aligned; uncounted/interned
        // blocks live at an odd `base + 1` address — never mask off bit 0).
        unsafe { rd64(hdr.add(OFF_LEN)) as usize == needle_len && rd64(hdr.add(HDR)) == needle_w0 }
    }

    #[inline(always)]
    pub(crate) unsafe fn eq_heap_word_fast_le16(
        word: usize,
        needle_bits: usize,
        needle_len: usize,
        needle_w0: u64,
        needle_w1: u64,
    ) -> bool {
        if word == needle_bits {
            return true;
        }
        if INLINE_SHORT && word & TAG_INLINE != 0 {
            return false;
        }
        let hdr = word as *const u8;
        // SAFETY: non-inline `ZStr` word is already the exact block header
        // pointer (uncounted blocks live at an odd `base + 1` address).
        unsafe {
            rd64(hdr.add(OFF_LEN)) as usize == needle_len
                && rd64(hdr.add(HDR)) == needle_w0
                && rd64(hdr.add(HDR + 8)) == needle_w1
        }
    }

    #[inline(always)]
    pub(crate) unsafe fn eq_heap_word_fast(
        word: usize,
        needle_bits: usize,
        needle_ptr: *const u8,
        needle_len: usize,
        needle_w0: u64,
        needle_w1: u64,
    ) -> bool {
        if word == needle_bits {
            return true;
        }
        if INLINE_SHORT && word & TAG_INLINE != 0 {
            return false;
        }
        let hdr = word as *const u8;
        // SAFETY: non-inline `ZStr` word is already the exact block header
        // pointer (uncounted blocks live at an odd `base + 1` address); when
        // `INLINE_SHORT` is true every block's payload area is zero-padded to
        // at least 16 bytes (same invariant as `eq_quick`).
        unsafe {
            let len = rd64(hdr.add(OFF_LEN)) as usize;
            if len != needle_len {
                return false;
            }
            if INLINE_SHORT {
                if rd64(hdr.add(HDR)) != needle_w0 {
                    return false;
                }
                if needle_len <= 8 {
                    return true;
                }
                if rd64(hdr.add(HDR + 8)) != needle_w1 {
                    return false;
                }
                if needle_len <= 16 {
                    return true;
                }
                Self::eq_heap_tail_cold(hdr, needle_ptr, needle_len)
            } else {
                std::slice::from_raw_parts(hdr.add(HDR), len)
                    == std::slice::from_raw_parts(needle_ptr, needle_len)
            }
        }
    }

    /// Reads the first two 8-byte words of a heap string's zero-padded
    /// payload for [`eq_heap_word_fast`](Self::eq_heap_word_fast).
    #[inline(always)]
    pub(crate) fn heap_head_words(&self) -> (u64, u64) {
        if INLINE_SHORT && !self.is_inline() {
            // SAFETY: non-inline block pointer (`self.0`) is the exact block
            // header address (even for counted blocks, odd for uncounted
            // blocks) and has at least 16 zero-padded payload bytes (`len >= 8`).
            unsafe {
                let p = self.0.as_ptr().add(HDR);
                (rd64(p), rd64(p.add(8)))
            }
        } else {
            (0, 0)
        }
    }

    /// Whether the string is already known to contain no ASCII uppercase
    /// letters (`A..=Z`): checks `upper_mask` for inline strings or the cached
    /// `F_LOWER` flag for blocks.
    #[inline(always)]
    #[must_use]
    pub fn is_known_ascii_lowercase(&self) -> bool {
        if self.is_inline() {
            upper_mask(self.bits() as u64) == 0
        } else {
            // SAFETY: a block.
            unsafe { flags_of(self.0.as_ptr()) & F_LOWER != 0 }
        }
    }

    /// `ZSTR_IS_VALID_UTF8`: known to be valid UTF-8.
    #[inline(always)]
    #[must_use]
    pub fn is_valid_utf8(&self) -> bool {
        if self.is_inline() {
            // Seven bytes: cheaper to look than to remember.
            ((self.bits() as u64) >> 8) & (0x80 * ONES) == 0
                || std::str::from_utf8(self.as_bytes()).is_ok()
        } else {
            // SAFETY: a block.
            unsafe { flags_of(self.0.as_ptr()) & F_VALID_UTF8 != 0 }
        }
    }

    /// Whether the bytes are valid UTF-8, validated when not known yet and
    /// recorded when they are (`IS_STR_VALID_UTF8`, which an interned or
    /// static string keeps as built).
    #[must_use]
    pub fn check_valid_utf8(&self) -> bool {
        if self.is_valid_utf8() {
            return true;
        }
        let valid = std::str::from_utf8(self.as_bytes()).is_ok();
        if valid {
            self.mark_valid_utf8();
        }
        valid
    }

    /// The content flags this string is known to have, as a block's: for an
    /// in-word string, what one look at the word shows (ASCII is valid
    /// UTF-8).
    #[inline(always)]
    fn content_flags(&self) -> u32 {
        if self.is_inline() {
            let v = self.bits() as u64;
            let valid = if (v >> 8) & (0x80 * ONES) == 0 {
                F_VALID_UTF8
            } else {
                0
            };
            let lower = if upper_mask(v) == 0 { F_LOWER } else { 0 };
            valid | lower
        } else {
            // SAFETY: a block.
            unsafe { flags_of(self.0.as_ptr()) & F_CONTENT }
        }
    }

    /// `GC_ADD_FLAGS(s, IS_STR_VALID_UTF8)`: the caller has validated the
    /// bytes.
    #[inline]
    pub fn mark_valid_utf8(&self) {
        if !self.is_inline() {
            // SAFETY: a block; a static one has the flag from its build or
            // is left alone.
            unsafe { add_flags(self.0.as_ptr(), F_VALID_UTF8) }
        }
    }

    /// `ZSTR_HASH` (`zend_string_hash_val`): the cached hash, computed on
    /// first use. Never zero.
    #[inline(always)]
    #[must_use]
    pub fn hash_value(&self) -> u64 {
        if self.is_inline() {
            return hash_inline(self.bits());
        }
        // SAFETY: a block. An uncounted one always has its hash, so only a
        // counted (writable) one is hashed here. A hash has its top bit set;
        // anything else in the field is no hash.
        unsafe {
            let p = self.0.as_ptr();
            let h = rd64(p.add(OFF_HASH));
            if (h as i64) < 0 {
                return h;
            }
            if HASH_INLINE && INLINE_SHORT {
                let len = len_of(p);
                if len < 16 {
                    // Two words, which is one string in five: not worth a call.
                    let c = crc::word(
                        crc::word(SEED ^ len as u32, rd64(p.add(HDR))),
                        rd64(p.add(HDR + 8)),
                    );
                    let h = hash_finish(c);
                    wr64(p.add(OFF_HASH), h);
                    return h;
                }
            }
            hash_block(p)
        }
    }

    /// Zero-call inline variant of [`hash_value`](Self::hash_value): returns
    /// `Some(h)` for inline strings, strings with a cached hash, and short
    /// `< 16`-byte blocks; returns `None` only when an unhashed `>= 16`-byte
    /// block requires the out-of-line [`hash_block`] call.
    #[inline(always)]
    #[must_use]
    pub fn hash_value_fast(&self) -> Option<u64> {
        if self.is_inline() {
            return Some(hash_inline(self.bits()));
        }
        // SAFETY: a block; same invariants as `hash_value`.
        unsafe {
            let p = self.0.as_ptr();
            let h = rd64(p.add(OFF_HASH));
            if (h as i64) < 0 {
                return Some(h);
            }
            if HASH_INLINE && INLINE_SHORT {
                let len = len_of(p);
                if len < 16 {
                    let c = crc::word(
                        crc::word(SEED ^ len as u32, rd64(p.add(HDR))),
                        rd64(p.add(HDR + 8)),
                    );
                    let h = hash_finish(c);
                    wr64(p.add(OFF_HASH), h);
                    return Some(h);
                }
            }
            None
        }
    }

    /// First byte of the string, or `0` when empty (NUL-terminated block or
    /// zero-filled inline word), without constructing a slice.
    #[inline(always)]
    pub(crate) fn first_byte_or_zero(&self) -> u8 {
        let b = self.bits();
        if INLINE_SHORT && b & TAG_INLINE != 0 {
            (b >> 8) as u8
        } else {
            // SAFETY: every heap block is NUL-terminated at `HDR + len`, so `HDR` is readable.
            unsafe { *self.0.as_ptr().add(HDR) }
        }
    }

    /// Single-branch `(hash, bits, same)` lookup key for [`HashTable::get_str_fast`]:
    /// splits inline vs heap once instead of separately in `hash_value_fast` and `identity`.
    #[inline(always)]
    pub(crate) fn str_key_fast(&self) -> Option<(u64, usize, usize)> {
        let b = self.bits();
        if INLINE_SHORT && b & TAG_INLINE != 0 {
            return Some((hash_inline(b), b, !IN_FLAGS));
        }
        // SAFETY: a heap block; same invariants as `hash_value_fast`.
        unsafe {
            let p = self.0.as_ptr();
            let h = rd64(p.add(OFF_HASH));
            if (h as i64) < 0 {
                return Some((h, b, usize::MAX));
            }
            if HASH_INLINE && INLINE_SHORT {
                let len = len_of(p);
                if len < 16 {
                    let c = crc::word(
                        crc::word(SEED ^ len as u32, rd64(p.add(HDR))),
                        rd64(p.add(HDR + 8)),
                    );
                    let h = hash_finish(c);
                    wr64(p.add(OFF_HASH), h);
                    return Some((h, b, usize::MAX));
                }
            }
            None
        }
    }

    /// Single-branch non-numeric check + `(hash, bits, same)` for
    /// [`HashTable::get_sym_fast`]: rejects strings starting with `'0'..='9'`
    /// or `'-'` and splits inline vs heap once instead of three times.
    #[inline(always)]
    pub(crate) fn sym_key_fast(&self) -> Option<(u64, usize, usize)> {
        let b = self.bits();
        if INLINE_SHORT && b & TAG_INLINE != 0 {
            let c = (b >> 8) as u8;
            if c <= b'9' && (c >= b'0' || c == b'-') {
                return None;
            }
            return Some((hash_inline(b), b, !IN_FLAGS));
        }
        // SAFETY: a heap block; `HDR` is readable (NUL-terminated) and `OFF_HASH` is in header.
        unsafe {
            let p = self.0.as_ptr();
            let c = *p.add(HDR);
            if c <= b'9' && (c >= b'0' || c == b'-') {
                return None;
            }
            let h = rd64(p.add(OFF_HASH));
            if (h as i64) < 0 {
                return Some((h, b, usize::MAX));
            }
            if HASH_INLINE && INLINE_SHORT {
                let len = len_of(p);
                if len < 16 {
                    let c = crc::word(
                        crc::word(SEED ^ len as u32, rd64(p.add(HDR))),
                        rd64(p.add(HDR + 8)),
                    );
                    let h = hash_finish(c);
                    wr64(p.add(OFF_HASH), h);
                    return Some((h, b, usize::MAX));
                }
            }
            None
        }
    }

    /// For `perf/bench/string-bench`: `zend_string_forget_hash_val` on a
    /// counted string, so that the next [`hash_value`](Self::hash_value)
    /// computes it again.
    #[doc(hidden)]
    #[inline(always)]
    pub fn bench_forget_hash(&self) {
        if self.is_counted() {
            // SAFETY: a counted block's hash field.
            unsafe { wr64(self.0.as_ptr().add(OFF_HASH), 0) }
        }
    }

    /// The bytes as text, if they are valid UTF-8.
    #[inline]
    #[must_use]
    pub fn to_str(&self) -> Option<&str> {
        let bytes = self.as_bytes();
        let known = if self.is_inline() {
            ((self.bits() as u64) >> 8) & (0x80 * ONES) == 0
        } else {
            // SAFETY: a block.
            unsafe { flags_of(self.0.as_ptr()) & F_VALID_UTF8 != 0 }
        };
        if known {
            // SAFETY: all-ASCII inline bytes or `F_VALID_UTF8` block bytes are valid UTF-8.
            return Some(unsafe { std::str::from_utf8_unchecked(bytes) });
        }
        std::str::from_utf8(bytes).ok()
    }

    /// The string a text formatted from names stands for: the inverse of
    /// [`ZStr::to_string_lossy`] (see [`crate::message::bytes`]).
    #[must_use]
    pub fn from_message(text: &str) -> ZStr {
        ZStr::from(&*crate::message::bytes(text))
    }

    /// The bytes as text for a message: what is not valid UTF-8 is escaped
    /// ([`crate::message::text`]), and comes back where the message is
    /// reported.
    #[must_use]
    pub fn to_string_lossy(&self) -> String {
        crate::message::text(self.as_bytes()).into_owned()
    }

    /// The bytes, copied out.
    #[must_use]
    pub fn into_bytes(self) -> Vec<u8> {
        self.as_bytes().to_vec()
    }

    /// Whether the string holds exactly `bytes` (`zend_string_equals_cstr`).
    #[inline(always)]
    #[must_use]
    pub fn eq_bytes(&self, bytes: &[u8]) -> bool {
        let n = bytes.len();
        // SAFETY: `bytes` is readable for its length; a block's area holds
        // its length in zero-padded words.
        unsafe {
            if self.is_inline() {
                let len = (self.bits() >> IN_LEN_SHIFT) & 7;
                return n == len
                    && (n == 0 || load_tail(bytes.as_ptr(), n) == (self.bits() as u64) >> 8);
            }
            let p = self.0.as_ptr();
            n == len_of(p) && area_eq_slice(p.add(HDR), bytes.as_ptr(), n)
        }
    }

    // -- concatenation ------------------------------------------------------

    /// `zend_string_concat2`.
    #[inline(always)]
    #[must_use]
    pub fn concat(a: &[u8], b: &[u8]) -> ZStr {
        // SAFETY: both slices are readable for their lengths.
        unsafe {
            if INLINE_SHORT && a.len() + b.len() <= INLINE_MAX {
                return ZStr::from_bits(concat_inline(a, b));
            }
            ZStr::from_new_block(block_of2(a.as_ptr(), a.len(), b.as_ptr(), b.len(), 0))
        }
    }

    /// [`concat`](Self::concat) with the result's `IS_STR_VALID_UTF8`
    /// (`ZSTR_COPY_CONCAT_PROPERTIES_BOTH`).
    #[inline(always)]
    #[must_use]
    pub fn concat_utf8(a: &[u8], b: &[u8], valid_utf8: bool) -> ZStr {
        // SAFETY: both slices are readable for their lengths.
        unsafe {
            if INLINE_SHORT && a.len() + b.len() <= INLINE_MAX {
                return ZStr::from_bits(concat_inline(a, b));
            }
            let flags = if valid_utf8 { F_VALID_UTF8 } else { 0 };
            ZStr::from_new_block(block_of2(a.as_ptr(), a.len(), b.as_ptr(), b.len(), flags))
        }
    }

    /// `concat_function` on two strings.
    #[inline(always)]
    #[must_use]
    pub fn concat_str(a: &ZStr, b: &ZStr) -> ZStr {
        let (x, y) = (a.bits(), b.bits());
        if INLINE_SHORT && x & y & TAG_INLINE != 0 {
            let (la, lb) = ((x >> IN_LEN_SHIFT) & 7, (y >> IN_LEN_SHIFT) & 7);
            let (wa, wb) = ((x >> 8) as u64, (y >> 8) as u64);
            if la + lb <= INLINE_MAX {
                return ZStr::from_bits(inline_bits(wa | (wb << (la * 8)), la + lb, 0));
            }
            // 8 to 14 bytes: the two words, stored. The second lies wholly
            // inside the 16-byte area and brings its own zero padding.
            let flags = if (wa | wb) & (0x80 * ONES) == 0 {
                F_VALID_UTF8
            } else {
                0
            };
            // SAFETY: the area is 16 bytes; both stores lie in it. The
            // block is its bin (40 bytes), its capacity recorded.
            unsafe {
                let p = new_block_bin(la + lb, flags);
                wr64(p.add(HDR), wa);
                wr64(p.add(HDR + la), wb);
                return ZStr::from_new_block(p);
            }
        }
        let flags = a.content_flags() & b.content_flags() & F_VALID_UTF8;
        let (ab, bb) = (a.as_bytes(), b.as_bytes());
        // SAFETY: both slices are readable for their lengths; one of them is
        // a block's, so together they are more than fit in the word.
        unsafe {
            ZStr::from_new_block(block_of2(
                ab.as_ptr(),
                ab.len(),
                bb.as_ptr(),
                bb.len(),
                flags,
            ))
        }
    }

    /// `zend_string_concat3`.
    #[inline]
    #[must_use]
    pub fn concat3(a: &[u8], b: &[u8], c: &[u8]) -> ZStr {
        let (la, lb, lc) = (a.len(), b.len(), c.len());
        if la > MAX_LEN || lb > MAX_LEN || lc > MAX_LEN || la + lb + lc > MAX_LEN {
            too_long();
        }
        // SAFETY: the three slices are readable for their lengths.
        unsafe {
            if INLINE_SHORT && la + lb + lc <= INLINE_MAX {
                let mut buf = [0u8; 8];
                copy_bytes(a.as_ptr(), buf.as_mut_ptr(), la);
                copy_bytes(b.as_ptr(), buf.as_mut_ptr().add(la), lb);
                copy_bytes(c.as_ptr(), buf.as_mut_ptr().add(la + lb), lc);
                return ZStr::from_bits(inline_bits(u64::from_le_bytes(buf), la + lb + lc, 0));
            }
            let p = new_block_bin(la + lb + lc, 0);
            copy_bytes(a.as_ptr(), p.add(HDR), la);
            copy_bytes(b.as_ptr(), p.add(HDR + la), lb);
            copy_bytes(c.as_ptr(), p.add(HDR + la + lb), lc);
            ZStr::from_new_block(p)
        }
    }

    /// The parts joined, in one allocation (`ZEND_ROPE_END`, `implode`).
    #[must_use]
    pub fn concat_all(parts: &[&[u8]]) -> ZStr {
        let mut len = 0usize;
        for p in parts {
            let Some(n) = len.checked_add(p.len()) else {
                too_long()
            };
            len = n;
        }
        ZStr::fill_exact(len, false, |w| {
            for p in parts {
                w.push(p);
            }
        })
    }

    /// The length of `parts` together, and whether each is known to be
    /// valid UTF-8, for [`from_rope`](Self::from_rope).
    #[inline(always)]
    #[must_use]
    pub fn rope_size(parts: &[ZStr]) -> (usize, bool) {
        let (mut len, mut valid) = (0usize, true);
        for s in parts {
            // (Strings in memory: the sum does not overflow.)
            len += s.len();
            valid = valid && s.is_valid_utf8();
        }
        (len, valid)
    }

    /// The `n` strings at `parts` joined in one allocation
    /// (`ZEND_ROPE_END`: `zend_string_alloc` of the measured length, a
    /// `memcpy` per part) and released. `len` and `valid_utf8` are their
    /// [`rope_size`](Self::rope_size).
    ///
    /// # Safety
    /// `parts` holds `n` strings of `len` bytes together, which are moved
    /// out of it.
    #[inline(always)]
    #[must_use]
    pub unsafe fn from_rope(parts: *mut ZStr, n: usize, len: usize, valid_utf8: bool) -> ZStr {
        // SAFETY: the caller's; every part is read once. A part in the
        // handle is stored as its word and one in a block (eight bytes and
        // more, its area 16 at least) as two words where that much of the
        // string is left to write: the parts behind it cover the rest.
        unsafe {
            if INLINE_SHORT && len <= INLINE_MAX {
                // In the handle, as its parts are: 56 bits at most, and the
                // bytes behind a short string's end are zero.
                let (mut w, mut at) = (0u64, 0);
                for i in 0..n {
                    let s = &*parts.add(i);
                    if !s.is_inline() {
                        return ZStr::from_rope_slow(parts, n, len, valid_utf8);
                    }
                    w |= (s.bits() as u64 >> 8) << at;
                    at += 8 * ((s.bits() >> IN_LEN_SHIFT) & 7);
                }
                return ZStr::from_bits(inline_bits(w, len, 0));
            }
            if !INLINE_SHORT || len > MAX_LEN {
                return ZStr::from_rope_slow(parts, n, len, valid_utf8);
            }
            let p = new_block_bin(len, if valid_utf8 { F_VALID_UTF8 } else { 0 });
            let mut at = p.add(HDR);
            let mut left = len;
            for i in 0..n {
                let s = ptr::read(parts.add(i));
                let k;
                if s.is_inline() {
                    let w = s.bits() as u64 >> 8;
                    k = (s.bits() >> IN_LEN_SHIFT) & 7;
                    if left >= 8 {
                        wr64(at, w);
                    } else {
                        copy_bytes(w.to_le_bytes().as_ptr(), at, k);
                    }
                    std::mem::forget(s);
                } else {
                    let src = s.0.as_ptr().add(HDR).cast_const();
                    k = len_of(s.0.as_ptr());
                    if left >= 16 && k <= 16 {
                        at.cast::<u128>()
                            .write_unaligned(src.cast::<u128>().read_unaligned());
                    } else {
                        copy_bytes(src, at, k);
                    }
                    drop(s);
                }
                at = at.add(k);
                left -= k;
            }
            ZStr::from_new_block(p)
        }
    }

    /// [`from_rope`](Self::from_rope) of a string that is too long, or of
    /// short parts that aren't in their handles.
    ///
    /// # Safety
    /// As there.
    #[inline(never)]
    unsafe fn from_rope_slow(parts: *mut ZStr, n: usize, len: usize, valid_utf8: bool) -> ZStr {
        // SAFETY: the caller's.
        unsafe {
            let r = ZStr::fill_exact(len, valid_utf8, |w| {
                for s in slice::from_raw_parts(parts, n) {
                    w.push(s.as_bytes());
                }
            });
            for i in 0..n {
                ptr::drop_in_place(parts.add(i));
            }
            r
        }
    }

    /// A string of exactly `len` bytes that `fill` writes, part after part,
    /// into one allocation (`ZEND_ROPE_END`: `zend_string_alloc` of the
    /// measured length, then a `memcpy` per part). Nothing is zeroed first
    /// and no part grows the string. A result of up to [`INLINE_MAX`] bytes
    /// is built in the handle and allocates nothing; a block takes its
    /// whole bin, so a `.=` onto it appends in place. `valid_utf8` is
    /// `IS_STR_VALID_UTF8` for a block.
    ///
    /// # Panics
    /// When the parts come to more than `len` bytes ("String size
    /// overflow" when `len` itself is too long). Parts that come to fewer
    /// leave the rest zero.
    #[inline(always)]
    #[must_use]
    pub fn fill_exact(len: usize, valid_utf8: bool, fill: impl FnOnce(&mut ZStrFill<'_>)) -> ZStr {
        if INLINE_SHORT && len <= INLINE_MAX {
            let mut b = [0u8; 8];
            let mut w = ZStrFill {
                at: b.as_mut_ptr(),
                left: len,
                _buf: PhantomData,
            };
            fill(&mut w);
            return ZStr::from_bits(inline_bits(u64::from_le_bytes(b), len, 0));
        }
        if len > MAX_LEN {
            too_long();
        }
        let flags = if valid_utf8 { F_VALID_UTF8 } else { 0 };
        // SAFETY: the block has room for `len` bytes, which is all the
        // filler lets through. The handle owns it from here, so it is freed
        // if `fill` unwinds (a drop reads only the header). Bytes `fill`
        // leaves unwritten are zeroed before anyone reads them.
        unsafe {
            let p = new_block_bin(len, flags);
            let s = ZStr::from_new_block(p);
            let mut w = ZStrFill {
                at: p.add(HDR),
                left: len,
                _buf: PhantomData,
            };
            fill(&mut w);
            if w.left != 0 {
                w.zero_rest();
            }
            s
        }
    }

    /// A string of `len` bytes written by `fill`, which gets them zeroed
    /// (`zend_string_alloc` and writing into `ZSTR_VAL`).
    #[inline]
    #[must_use]
    pub fn build(len: usize, fill: impl FnOnce(&mut [u8])) -> ZStr {
        if INLINE_SHORT && len <= INLINE_MAX {
            let mut b = [0u8; 8];
            fill(&mut b[..len]);
            return ZStr::from_bits(inline_bits(u64::from_le_bytes(b), len, 0));
        }
        if len > MAX_LEN {
            too_long();
        }
        // SAFETY: the block's area is zeroed before `fill` sees it, and it
        // is freed if `fill` unwinds.
        unsafe {
            let p = new_block(len, 0);
            let s = ZStr::from_new_block(p);
            ptr::write_bytes(p.add(HDR), 0, len);
            fill(slice::from_raw_parts_mut(p.add(HDR), len));
            s
        }
    }

    /// `bytes` repeated `times` times, in one exactly sized string
    /// (`str_repeat()`: `zend_string_safe_alloc`, a `memset` for one byte,
    /// else copies doubling in size). Nothing is zeroed first.
    ///
    /// # Panics
    /// "String size overflow" when the result is too long for a string.
    #[must_use]
    pub fn repeat(bytes: &[u8], times: usize) -> ZStr {
        let unit = bytes.len();
        let Some(len) = unit.checked_mul(times).filter(|&n| n <= MAX_LEN) else {
            too_long();
        };
        if len <= INLINE_MAX {
            return ZStr::build(len, |out| {
                for (o, &b) in out.iter_mut().zip(bytes.iter().cycle()) {
                    *o = b;
                }
            });
        }
        // SAFETY: the block has room for `len` bytes, a multiple of `unit`
        // and not zero. The first `done` of them are always written; each
        // copy reads those and writes at most as many after them, up to
        // `len`, so all are written when the string is made.
        unsafe {
            let p = new_block(len, 0);
            let area = p.add(HDR);
            if let &[b] = bytes {
                ptr::write_bytes(area, b, len);
            } else {
                ptr::copy_nonoverlapping(bytes.as_ptr(), area, unit);
                let mut done = unit;
                while done < len {
                    let n = done.min(len - done);
                    ptr::copy_nonoverlapping(area.cast_const(), area.add(done), n);
                    done += n;
                }
            }
            ZStr::from_new_block(p)
        }
    }

    // -- mutation -----------------------------------------------------------

    /// `$s .= bytes`: appended in place when this is the only holder
    /// (`zend_string_extend`, which grows the block to what `zend_mm` gives
    /// the new length: see [`extend_block`]).
    #[inline(always)]
    pub fn append(&mut self, add: &[u8]) {
        self.append_with(add, 0);
    }

    /// `$s .= $n` for an integer `n`.
    #[inline]
    pub fn append_long(&mut self, n: i64) {
        let mut buf = [0u8; LONG_MAX_LEN];
        self.append_ascii(format_long(n, &mut buf));
    }

    /// `$s .= $t` for ASCII text `add` the caller formatted (a number's
    /// digits: `zend_long_to_str` and `zend_double_to_str` flag their
    /// strings `IS_STR_VALID_UTF8`, which the result keeps where this
    /// string had it).
    #[inline(always)]
    pub fn append_ascii(&mut self, add: &[u8]) {
        self.append_with(add, F_VALID_UTF8);
    }

    /// [`append_str`](Self::append_str).
    #[inline(always)]
    pub fn append_str_spare(&mut self, other: &ZStr) {
        self.append_str(other);
    }

    /// [`append_long`](Self::append_long).
    #[inline(always)]
    pub fn append_long_spare(&mut self, n: i64) {
        self.append_long(n);
    }

    /// `$s . $t` where the caller gives up `$s`: appended in place when it
    /// was the only holder.
    #[inline]
    #[must_use]
    pub fn concat_owned_str(mut self, other: &ZStr) -> ZStr {
        self.append_str(other);
        self
    }

    /// [`concat_owned_str`](Self::concat_owned_str).
    #[inline(always)]
    #[must_use]
    pub fn concat_owned_str_spare(self, other: &ZStr) -> ZStr {
        self.concat_owned_str(other)
    }

    /// `$s . $t` into `$s`, a temporary nobody else sees (`ZEND_CONCAT` and
    /// `ZEND_FAST_CONCAT` with a `TMP_VAR` left operand): a block this
    /// handle alone holds is extended to the size a new string of the
    /// result's length gets, and no further (`zend_string_extend`). The old
    /// and the new string are never alive together, and the result takes
    /// what [`concat_str`](Self::concat_str) would give it. Any other
    /// string is replaced by a new one.
    #[inline]
    pub fn extend_exact(&mut self, other: &ZStr) {
        // SAFETY: a counted block with refcount 1 is ours alone (`other`,
        // another handle, is then another block). After the growth it has
        // room for the new bytes and their NUL, and every byte behind the
        // old length is zero. The hash field takes the capacity, which
        // forgets a cached hash.
        unsafe {
            let mut p = self.0.as_ptr();
            if !self.is_counted() || rd32(p) != 1 {
                return self.extend_anew(other);
            }
            let (add, keep) = (other.as_bytes(), other.content_flags());
            let n = add.len();
            if n == 0 {
                return;
            }
            let len = len_of(p);
            if n > MAX_LEN - len {
                too_long();
            }
            let new_len = len + n;
            let mut size = block_size(p);
            if new_len + EXTEND_OVERHEAD > size {
                (p, size) = extend_block(p, size, new_len);
                self.0 = NonNull::new_unchecked(p);
            }
            copy_bytes(add.as_ptr(), p.add(HDR + len), n);
            wr64(p.add(OFF_LEN), new_len as u64);
            wr64(p.add(OFF_HASH), extend_capacity(size) as u64);
            wr32(p.add(OFF_FLAGS), flags_of(p) & (!F_CONTENT | keep));
        }
    }

    /// What the steps of `$a . $b . $c` make: the first two joined, the
    /// string extended by the others ([`extend_exact`](Self::extend_exact)),
    /// in the block they leave, allocated once. `None` when a part is empty
    /// (a step's result is then an operand's own string), or the result
    /// longer than a bin holds (`memory_limit` and
    /// `memory_get_peak_usage()` see the steps of those).
    #[inline(always)]
    #[must_use]
    pub fn concat_steps<const N: usize>(parts: [&ZStr; N]) -> Option<ZStr> {
        if !INLINE_SHORT {
            return None;
        }
        let (len, flags) = measure(&parts)?;
        if len <= INLINE_MAX {
            // Every part is in its handle.
            let (mut w, mut at) = (0, 0);
            for s in parts {
                w |= (s.bits() as u64 >> 8) << (at * 8);
                at += (s.bits() >> IN_LEN_SHIFT) & 7;
            }
            return Some(ZStr::from_bits(inline_bits(w, len, 0)));
        }
        if len > STEPS_MAX_LEN {
            return None;
        }
        // SAFETY: the block has room for the string and eight bytes more.
        unsafe {
            let p = new_block_extended(len, flags);
            write_parts(p.add(HDR), &parts);
            Some(ZStr::from_new_block(p))
        }
    }

    /// [`extend_exact`](Self::extend_exact) by each of `parts`, where this
    /// handle alone holds a block that has room for them all: `false`, and
    /// nothing done, where not or when one is empty.
    #[inline(always)]
    #[must_use]
    pub fn extend_steps<const N: usize>(&mut self, parts: [&ZStr; N]) -> bool {
        // SAFETY: a counted block with refcount 1 is ours alone (the parts,
        // other handles, are then other blocks). It has room for the new
        // bytes and eight more; those behind it are zero as they were.
        unsafe {
            let p = self.0.as_ptr();
            if !INLINE_SHORT || !self.is_counted() || rd32(p) != 1 {
                return false;
            }
            let Some((add, keep)) = measure(&parts) else {
                return false;
            };
            let (len, size) = (len_of(p), block_size(p));
            // (Strings in memory: the sum does not overflow.)
            if len + add + EXTEND_OVERHEAD > size {
                return false;
            }
            write_parts(p.add(HDR + len), &parts);
            wr64(p.add(OFF_LEN), (len + add) as u64);
            wr64(p.add(OFF_HASH), extend_capacity(size) as u64);
            wr32(p.add(OFF_FLAGS), flags_of(p) & (!F_CONTENT | keep));
            true
        }
    }

    /// [`extend_exact`](Self::extend_exact) of a string that is not this
    /// handle's alone, or is no block: a new one. Out of line, so that the
    /// growth in place keeps none of its registers and code.
    #[inline(never)]
    fn extend_anew(&mut self, other: &ZStr) {
        let s = ZStr::concat_str(self, other);
        *self = s;
    }

    /// `$s . $n` where the caller gives up `$s`.
    #[inline]
    #[must_use]
    pub fn concat_owned_long(mut self, n: i64) -> ZStr {
        self.append_long(n);
        self
    }

    /// [`concat_owned_long`](Self::concat_owned_long).
    #[inline(always)]
    #[must_use]
    pub fn concat_owned_long_spare(self, n: i64) -> ZStr {
        self.concat_owned_long(n)
    }

    /// [`concat_str`](Self::concat_str).
    #[inline(always)]
    #[must_use]
    pub fn concat_str_spare(a: &ZStr, b: &ZStr) -> ZStr {
        ZStr::concat_str(a, b)
    }

    /// `$s . $n`.
    #[inline]
    #[must_use]
    pub fn concat_long_spare(&self, n: i64) -> ZStr {
        let mut buf = [0u8; LONG_MAX_LEN];
        ZStr::concat(self.as_bytes(), format_long(n, &mut buf))
    }

    /// The interned string with these bytes.
    #[inline]
    #[must_use]
    pub fn interned(&self) -> ZStr {
        if self.is_interned() {
            self.clone()
        } else {
            self.clone().into_interned()
        }
    }

    /// A copy of `bytes` that `f` then changes in place.
    #[must_use]
    pub fn from_slice_mapped(bytes: &[u8], f: impl FnOnce(&mut [u8])) -> ZStr {
        let mut s = ZStr::fill_exact(bytes.len(), false, |w| w.push(bytes));
        f(s.make_mut());
        s
    }

    /// `parts` joined by `glue`, `total` bytes in all (`php_implode` of
    /// strings); `valid_utf8` is what the caller knows of the result.
    #[must_use]
    pub fn join_exact<'a, I>(glue: &[u8], total: usize, valid_utf8: bool, parts: I) -> ZStr
    where
        I: IntoIterator<Item = &'a [u8]>,
    {
        // A one-byte glue or part (`,`, a letter) is stored as a byte; any
        // other short piece is copied without a `memcpy` call
        // ([`copy_bytes`]).
        #[inline(always)]
        fn put(w: &mut ZStrFill<'_>, p: &[u8]) {
            if let [c] = p {
                w.push_byte(*c);
            } else {
                w.push(p);
            }
        }
        // One allocation of exactly `total` bytes, nothing zeroed first
        // (`zend_string_alloc` and a `memcpy` per piece).
        ZStr::fill_exact(total, valid_utf8, |w| {
            for (i, p) in parts.into_iter().enumerate() {
                if i > 0 {
                    put(w, glue);
                }
                put(w, p);
            }
            debug_assert_eq!(
                w.remaining(),
                0,
                "join_exact: the parts are not `total` bytes"
            );
        })
    }

    /// A string of these bytes (`zend_string_init_fast`).
    #[inline(always)]
    #[must_use]
    pub fn init_fast(bytes: &[u8]) -> ZStr {
        ZStr::new(bytes)
    }

    /// The string an extension wrote into a buffer of its own sizing
    /// (`zend_string_alloc()` or `zend_string_safe_realloc()`, then
    /// `RETURN_STR()`): `buf` holds room for the 24-byte header, then the
    /// string's `len` bytes. Its allocation becomes the string's block, so
    /// nothing is copied, and the block stays the size `buf` has, however
    /// much of it the string leaves unused, as C keeps such a buffer.
    ///
    /// The block's size must be one a block can record: its exact size, or
    /// a size class. Up to `ZEND_MM_MAX_SMALL_SIZE` (3072) bytes the size
    /// classes are php-src's bins, so a smaller `buf` is resized, within its
    /// bin, to the bin's size, and `memory_get_usage()` counts what C's heap
    /// counts. A larger one, which C rounds to whole pages, becomes whichever
    /// of the exact size and the size class holding it `zend_mm` would
    /// charge nearer to what it charges for `buf` (the exact size on a tie).
    /// Strings of 7 bytes or fewer are stored in the handle, as always, and
    /// `buf` is freed.
    ///
    /// # Panics
    /// When `buf` cannot hold the header and `len` bytes and their NUL.
    #[must_use]
    pub fn from_block_buffer(buf: Vec<u64>, len: usize) -> ZStr {
        let have = buf.capacity() * 8;
        assert!(
            have > HDR + len,
            "a block buffer holds its header, bytes and NUL"
        );
        let mut buf = ManuallyDrop::new(buf);
        let p = buf.as_mut_ptr().cast::<u8>();
        // SAFETY: `p` is the buffer's allocation of `have` bytes, 8-aligned
        // (a `Vec<u64>`'s, from the global allocator, as blocks are); `len`
        // bytes from `HDR` were written by the caller. It is either freed
        // here or becomes the block, with the layout `block_size()` gives.
        unsafe {
            let layout = Layout::from_size_align_unchecked(have, 8);
            if INLINE_SHORT && len <= INLINE_MAX {
                let bits = inline_from(p.add(HDR), len, 0);
                alloc::dealloc(p, layout);
                return ZStr::from_bits(bits);
            }
            let exact = exact_size(len);
            let class = class_size(class_for(have.max(40)));
            let target = zend_charge(have);
            let exact_nearer =
                zend_charge(exact).abs_diff(target) <= zend_charge(class).abs_diff(target);
            let size = if have == exact || (have > MAX_SMALL_SIZE && exact_nearer) {
                exact
            } else {
                class
            };
            let p = if size == have {
                p
            } else {
                let q = alloc::realloc(p, layout, size);
                if q.is_null() {
                    out_of_memory();
                }
                q
            };
            ptr::write_bytes(p.add(HDR + len), 0, size - HDR - len);
            let k = if size == exact { 0 } else { class_for(size) };
            wr64(p, 1 | u64::from(k << CAP_SHIFT) << 32);
            // No hash yet: the field holds the capacity, for a later `.=`.
            wr64(p.add(OFF_HASH), extend_capacity(size) as u64);
            wr64(p.add(OFF_LEN), len as u64);
            ZStr::from_block(p)
        }
    }

    /// A string of `len` bytes, byte `i` being `f(i)`, asked for from the
    /// last to the first.
    #[must_use]
    pub fn from_fn(len: usize, mut f: impl FnMut(usize) -> u8) -> ZStr {
        ZStr::build(len, |buf| {
            for i in (0..len).rev() {
                buf[i] = f(i);
            }
        })
    }

    /// Sets byte `i` (`$s[i] = c` in place, `zend_assign_to_string_offset`):
    /// the string becomes this handle's alone first, and an offset past the
    /// end extends it with spaces up to the byte.
    #[inline]
    pub fn set_byte(&mut self, i: usize, c: u8) {
        let len = self.len();
        if i >= len {
            self.pad_and_push(i - len, c);
        } else {
            self.make_mut()[i] = c;
        }
    }

    /// Appends `pad` spaces and `c`, in place in a grown block
    /// (`zend_string_extend`, then `memset`): the padding is not built
    /// anywhere else first, which would count against `memory_limit` too.
    #[cold]
    #[inline(never)]
    fn pad_and_push(&mut self, pad: usize, c: u8) {
        const SPACES: [u8; 256] = [b' '; 256];
        let len = self.len();
        if pad >= MAX_LEN - len {
            too_long();
        }
        let new_len = len + pad + 1;
        // SAFETY: a counted block with refcount 1 is ours alone, and its
        // bytes after the string are zero up to its end.
        unsafe {
            let mut p = self.0.as_ptr();
            if self.is_counted() && rd32(p) == 1 {
                let mut size = block_size(p);
                if new_len + EXTEND_OVERHEAD > size {
                    (p, size) = extend_block(p, size, new_len);
                    self.0 = NonNull::new_unchecked(p);
                }
                ptr::write_bytes(p.add(HDR + len), b' ', pad);
                *p.add(HDR + new_len - 1) = c;
                wr64(p.add(OFF_LEN), new_len as u64);
                wr64(p.add(OFF_HASH), extend_capacity(size) as u64);
                wr32(p.add(OFF_FLAGS), flags_of(p) & !F_CONTENT);
                return;
            }
        }
        let s = ZStr::fill_exact(new_len, false, |w| {
            w.push(self.as_bytes());
            let mut left = pad;
            while left > 0 {
                let n = left.min(SPACES.len());
                w.push(&SPACES[..n]);
                left -= n;
            }
            w.push_byte(c);
        });
        *self = s;
    }

    /// [`hash_value`](Self::hash_value): computed once, then kept.
    #[inline(always)]
    #[must_use]
    pub fn hash_now(&self) -> u64 {
        self.hash_value()
    }

    /// `$s .= $other` (`concat_function` with `result == op1`).
    #[inline(always)]
    pub fn append_str(&mut self, other: &ZStr) {
        if self.is_empty() {
            *self = other.clone();
            return;
        }
        self.append_with(other.as_bytes(), other.content_flags());
    }

    /// Appends `add`; `keep` are the content flags `add` has, which the
    /// result keeps where this string had them too.
    #[inline(always)]
    fn append_with(&mut self, add: &[u8], keep: u32) {
        let n = add.len();
        // SAFETY: a counted block with refcount 1 is ours alone. While it
        // has no hash its hash field is its capacity, or zero when that is
        // not known; a hash is negative as a signed number, so one
        // comparison covers all three. Every byte from the length to the
        // end of the block is zero, so writing the new bytes leaves the NUL
        // and the padding in place.
        unsafe {
            let p = self.0.as_ptr();
            if self.is_counted() && rd32(p) == 1 {
                let len = len_of(p);
                let new_len = len + n;
                if new_len as i64 <= rd64(p.add(OFF_HASH)) as i64 {
                    copy_bytes(add.as_ptr(), p.add(HDR + len), n);
                    wr64(p.add(OFF_LEN), new_len as u64);
                    wr32(p.add(OFF_FLAGS), flags_of(p) & (!F_CONTENT | keep));
                    return;
                }
            }
        }
        self.append_slow(add, keep);
    }

    #[inline(never)]
    fn append_slow(&mut self, add: &[u8], keep: u32) {
        let n = add.len();
        if n == 0 {
            return;
        }
        // SAFETY: as in `append_with`. The block is moved to a larger one if
        // the bytes do not fit, and its capacity is put in its hash field.
        unsafe {
            let mut p = self.0.as_ptr();
            if self.is_counted() && rd32(p) == 1 {
                let len = len_of(p);
                if n > MAX_LEN - len {
                    too_long();
                }
                let new_len = len + n;
                let mut size = block_size(p);
                let mut from = add.as_ptr();
                if new_len + EXTEND_OVERHEAD > size {
                    // `$s .= $s` appends this very block, which moves: its
                    // bytes are read where they are then (`concat_function`,
                    // "the realloc is done").
                    let own = from == p.add(HDR).cast_const();
                    (p, size) = extend_block(p, size, new_len);
                    self.0 = NonNull::new_unchecked(p);
                    if own {
                        from = p.add(HDR);
                    }
                }
                copy_bytes(from, p.add(HDR + len), n);
                wr64(p.add(OFF_LEN), new_len as u64);
                wr64(p.add(OFF_HASH), extend_capacity(size) as u64);
                wr32(p.add(OFF_FLAGS), flags_of(p) & (!F_CONTENT | keep));
                return;
            }
        }
        let valid = self.content_flags() & keep & F_VALID_UTF8 != 0;
        let s = ZStr::concat_utf8(self.as_bytes(), add, valid);
        *self = s;
    }

    /// The length this string can be resized to where it is: while
    /// `len + 32` fits its block, `zend_string_realloc` and
    /// `zend_string_extend` keep it. Its block's size less 32 when this
    /// handle alone holds a block, else 0.
    #[must_use]
    pub fn realloc_room(&self) -> usize {
        // SAFETY: a counted block's header is readable.
        unsafe {
            let p = self.0.as_ptr();
            if self.is_counted() && rd32(p) == 1 {
                extend_capacity(block_size(p))
            } else {
                0
            }
        }
    }

    /// `zend_string_realloc(s, len)`, which is `zend_string_extend` or
    /// `zend_string_truncate` by the direction: the string resized to
    /// `len` bytes, those past the old length zero, the cached hash
    /// forgotten. A block this handle alone holds becomes the block
    /// `zend_mm_realloc_heap` leaves for a request of `len + 32` bytes:
    /// the same one while that is in its bin or pages, else that bin or
    /// those pages. Any other string is copied into a new one
    /// (`zend_string_alloc`).
    pub fn realloc(&mut self, len: usize) {
        if len > MAX_LEN {
            too_long();
        }
        if !self.try_realloc(len) {
            out_of_memory();
        }
    }

    /// [`realloc`](Self::realloc), failing with the string as it was where
    /// a growth cannot allocate (`zend_string_frealloc(..., /* fallible */
    /// true)`): a length past `ZSTR_MAX_LEN`, or a block the allocator
    /// refuses. (A truncation that cannot move its block aborts, as
    /// [`realloc`](Self::realloc) does.) A result of up to [`INLINE_MAX`]
    /// bytes is held in the handle, as every such string is.
    #[must_use]
    pub fn try_realloc(&mut self, len: usize) -> bool {
        if len > MAX_LEN {
            return false;
        }
        if INLINE_SHORT && len <= INLINE_MAX {
            let b = self.as_bytes();
            let s = ZStr::fill_exact(len, false, |w| w.push(&b[..len.min(b.len())]));
            *self = s;
            return true;
        }
        // SAFETY: a counted block with refcount 1 is ours alone, and every
        // byte from its length to its end is zero. The bytes a truncation
        // drops are zeroed first, so a resized block keeps that, and its
        // length and capacity are stored before anyone reads them.
        unsafe {
            let mut p = self.0.as_ptr();
            if self.is_counted() && rd32(p) == 1 {
                let old = len_of(p);
                let mut size = block_size(p);
                if len > old {
                    if len + EXTEND_OVERHEAD > size {
                        let Some(grown) = try_resize_block(p, size, len) else {
                            return false;
                        };
                        (p, size) = grown;
                    }
                } else if len < old {
                    ptr::write_bytes(p.add(HDR + len), 0, old - len);
                    let k = flags_of(p) >> CAP_SHIFT;
                    // A class or the pages of `len` stay valid where the
                    // charge is the same; a block of the exact size is
                    // resized, as its size follows its length.
                    let keep = match k {
                        0 => false,
                        K_PAGES => pages_size(len) == size,
                        _ => zend_charge(extend_target(len).0) == size,
                    };
                    if !keep {
                        (p, size) = resize_block(p, size, len);
                    }
                }
                self.0 = NonNull::new_unchecked(p);
                wr64(p.add(OFF_LEN), len as u64);
                wr64(p.add(OFF_HASH), extend_capacity(size) as u64);
                wr32(p.add(OFF_FLAGS), flags_of(p) & !F_CONTENT);
                return true;
            }
        }
        let b = self.as_bytes();
        let s = ZStr::fill_exact(len, false, |w| w.push(&b[..len.min(b.len())]));
        *self = s;
        true
    }

    /// The bytes, writable: this handle becomes the only holder
    /// (`zend_string_separate`) and the cached hash is forgotten.
    #[must_use]
    pub fn make_mut(&mut self) -> &mut [u8] {
        // SAFETY: an in-word string is owned by its handle; a counted block
        // with refcount 1 is ours alone; anything else is copied first.
        unsafe {
            if self.is_inline() {
                self.0 =
                    NonNull::new_unchecked(ptr::without_provenance_mut(self.bits() & !IN_FLAGS));
                let len = (self.bits() >> IN_LEN_SHIFT) & 7;
                return slice::from_raw_parts_mut(ptr::from_mut(self).cast::<u8>().add(1), len);
            }
            if !self.is_counted() || rd32(self.0.as_ptr()) != 1 {
                let b = self.as_bytes();
                let copy = ZStr::from_new_block(block_of(b.as_ptr(), b.len(), 0));
                *self = copy;
            }
            let p = self.0.as_ptr();
            wr64(p.add(OFF_HASH), 0);
            wr32(p.add(OFF_FLAGS), flags_of(p) & !F_CONTENT);
            slice::from_raw_parts_mut(p.add(HDR), len_of(p))
        }
    }

    /// Shortens the string to `len` bytes (`zend_string_truncate`): a
    /// block this handle alone holds is resized where it is, to the block
    /// `zend_mm` leaves for a request of `len + 32` bytes; any other string
    /// is copied into a new one ([`realloc`](Self::realloc)).
    pub fn truncate(&mut self, len: usize) {
        if len < self.len() {
            self.realloc(len);
        }
    }

    /// Shortens an owned string to `len` bytes, returning the interned empty
    /// string when `len == 0` so `debug_zval_dump()` matches C PHP's
    /// `ZSTR_EMPTY_ALLOC()`. Keeps the existing allocation without `realloc`
    /// whenever its size is exact or a valid size class within 2× of
    /// `exact_size(len)`.
    #[inline]
    pub fn shrink_in_place(&mut self, len: usize) {
        if len == 0 {
            *self = ZStr::empty();
            return;
        }
        if INLINE_SHORT && len <= INLINE_MAX {
            let b = self.as_bytes();
            let n = len.min(b.len());
            // SAFETY: `n <= INLINE_MAX` and `b` is readable for `n` bytes.
            *self = ZStr::from_bits(unsafe { inline_from(b.as_ptr(), n, 0) });
            return;
        }
        if self.is_unique_counted() {
            // SAFETY: `self.is_unique_counted()` proves `self.0` is a live
            // counted block owned exclusively by `self`.
            unsafe {
                let p = self.0.as_ptr();
                let old = len_of(p);
                if len >= old {
                    return;
                }
                let fl = flags_of(p);
                let k = fl >> CAP_SHIFT;
                let size = block_size(p);
                let exact = exact_size(len);
                let keep_k = if exact == size {
                    Some(0u32)
                } else if k == K_PAGES {
                    (pages_size(len) == size).then_some(K_PAGES)
                } else if k != 0 {
                    (exact * 2 >= size).then_some(k)
                } else if (40..=MAX_SMALL_SIZE).contains(&size) && exact * 2 >= size {
                    let ck = class_for(size);
                    (class_size(ck) == size).then_some(ck)
                } else {
                    None
                };
                if let Some(new_k) = keep_k {
                    ptr::write_bytes(p.add(HDR + len), 0, old - len);
                    wr64(p.add(OFF_LEN), len as u64);
                    wr64(p.add(OFF_HASH), extend_capacity(size) as u64);
                    wr32(
                        p.add(OFF_FLAGS),
                        (fl & !(F_CONTENT | (0xff << CAP_SHIFT))) | (new_k << CAP_SHIFT),
                    );
                    return;
                }
            }
        }
        if len < self.len() {
            self.realloc(len);
        }
    }

    // -- case ---------------------------------------------------------------

    /// `zend_string_tolower`: this string when it has no upper-case ASCII
    /// letter, else a lower-cased copy.
    #[inline(always)]
    #[must_use]
    pub fn to_ascii_lowercase(&self) -> ZStr {
        let b = self.bits();
        if INLINE_SHORT && b & TAG_INLINE != 0 {
            let low = lower_word(b as u64) as usize;
            return ZStr::from_bits(if low == b { b } else { low & !IN_FLAGS });
        }
        // SAFETY: a block.
        unsafe {
            if flags_of(self.0.as_ptr()) & F_LOWER != 0 {
                return self.clone();
            }
        }
        lower_block(self)
    }

    /// Like [`Self::to_ascii_lowercase`], mutating a uniquely held counted
    /// block in place (zero allocation, zero copy, zero free).
    #[inline]
    #[must_use]
    pub fn to_ascii_lowercase_owned(self) -> ZStr {
        let b = self.bits();
        if INLINE_SHORT && b & TAG_INLINE != 0 {
            let low = lower_word(b as u64) as usize;
            return ZStr::from_bits(if low == b { b } else { low & !IN_FLAGS });
        }
        if self.is_unique_counted() {
            // SAFETY: `self.is_unique_counted()` proves `self.0` is a live
            // counted block owned exclusively by `self`.
            unsafe {
                let p = self.0.as_ptr();
                let fl = flags_of(p);
                if fl & F_LOWER != 0 {
                    return self;
                }
                let bytes = slice::from_raw_parts_mut(p.add(HDR), len_of(p));
                if let Some(pos) = bytes.iter().position(u8::is_ascii_uppercase) {
                    bytes[pos..].make_ascii_lowercase();
                    wr64(p.add(OFF_HASH), 0);
                    wr32(
                        p.add(OFF_FLAGS),
                        (fl & !F_CONTENT) | (fl & F_VALID_UTF8) | F_LOWER,
                    );
                } else {
                    wr32(p.add(OFF_FLAGS), fl | F_LOWER);
                }
            }
            return self;
        }
        self.to_ascii_lowercase()
    }

    /// `zend_string_toupper`.
    #[must_use]
    pub fn to_ascii_uppercase(&self) -> ZStr {
        let b = self.as_bytes();
        if !b.iter().any(u8::is_ascii_lowercase) {
            return self.clone();
        }
        let s = ZStr::build(b.len(), |out| {
            for (o, c) in out.iter_mut().zip(b) {
                *o = c.to_ascii_uppercase();
            }
        });
        if self.is_valid_utf8() {
            s.mark_valid_utf8();
        }
        s
    }

    /// Like [`Self::to_ascii_uppercase`], mutating a uniquely held counted
    /// block in place (zero allocation, zero copy, zero free).
    #[inline]
    #[must_use]
    pub fn to_ascii_uppercase_owned(self) -> ZStr {
        if self.is_unique_counted() {
            // SAFETY: `self.is_unique_counted()` proves `self.0` is a live
            // counted block owned exclusively by `self`.
            unsafe {
                let p = self.0.as_ptr();
                let fl = flags_of(p);
                let bytes = slice::from_raw_parts_mut(p.add(HDR), len_of(p));
                if let Some(pos) = bytes.iter().position(u8::is_ascii_lowercase) {
                    bytes[pos..].make_ascii_uppercase();
                    wr64(p.add(OFF_HASH), 0);
                    wr32(p.add(OFF_FLAGS), (fl & !F_CONTENT) | (fl & F_VALID_UTF8));
                }
            }
            return self;
        }
        self.to_ascii_uppercase()
    }

    /// `zend_string_equals_ci`.
    #[inline]
    #[must_use]
    pub fn eq_ignore_case(&self, other: &ZStr) -> bool {
        self.bits() == other.bits() || eq_ignore_ascii_case(self.as_bytes(), other.as_bytes())
    }

    // -- interning ----------------------------------------------------------

    /// `zend_string_init_interned`: the interned string of `bytes`, in the
    /// open [`InternScope`] if there is one, else permanent.
    #[inline(always)]
    #[must_use]
    pub fn intern(bytes: impl AsRef<[u8]>) -> ZStr {
        let b = bytes.as_ref();
        if INLINE_SHORT && b.len() <= INLINE_MAX {
            // SAFETY: `b` is readable for its length.
            return ZStr::from_bits(unsafe { inline_from(b.as_ptr(), b.len(), IN_INTERNED) });
        }
        intern_block(b, false)
    }

    /// The interned string of `bytes` in the permanent table, whatever
    /// scope is open.
    #[inline(always)]
    #[must_use]
    pub fn intern_permanent(bytes: impl AsRef<[u8]>) -> ZStr {
        let b = bytes.as_ref();
        if INLINE_SHORT && b.len() <= INLINE_MAX {
            // SAFETY: `b` is readable for its length.
            return ZStr::from_bits(unsafe { inline_from(b.as_ptr(), b.len(), IN_INTERNED) });
        }
        intern_block(b, true)
    }

    /// `zend_new_interned_string`: this string's interned equivalent.
    #[inline]
    #[must_use]
    pub fn into_interned(self) -> ZStr {
        let b = self.bits();
        if INLINE_SHORT && b & TAG_INLINE != 0 {
            return ZStr::from_bits(b | IN_INTERNED);
        }
        if b & TAG_UNCOUNTED != 0 {
            return self;
        }
        // (A block may hold a short string, an interned one never does:
        // [`ZStr::truth`].)
        if self.len() <= INLINE_MAX {
            return ZStr::intern(self.as_bytes());
        }
        let r = intern_block(self.as_bytes(), false);
        if self.is_valid_utf8() {
            r.mark_valid_utf8();
        }
        r
    }

    /// `zend_string_init_existing_interned`'s lookup: the interned string of
    /// `bytes` if this thread's tables have one.
    #[must_use]
    pub fn find_interned(bytes: &[u8]) -> Option<ZStr> {
        if INLINE_SHORT && bytes.len() <= INLINE_MAX {
            return Some(ZStr::intern(bytes));
        }
        let h = hash_slice(bytes);
        with_interner(|i| {
            let p = i.find(h, bytes);
            // SAFETY: a table entry is an uncounted block.
            (!p.is_null()).then(|| unsafe { ZStr::from_block(p) })
        })
    }

    /// The number of strings in this thread's intern tables.
    #[must_use]
    pub fn live_interned_count() -> usize {
        with_interner(|i| i.perm.len + i.req.len)
    }

    /// Opens a *literal generation*: while one is open, each string a
    /// compilation interns into the request table (see [`InternScope`]) is
    /// recorded under the generation's id, which this returns.
    #[must_use]
    pub fn begin_literal_generation() -> u32 {
        with_interner(|i| {
            // (The list of a compile whose unit was not registered: nothing
            // makes its strings permanent any more.)
            if i.gens.last().is_some_and(|(_, _, registered)| !registered) {
                i.gens.pop();
            }
            i.gen += 1;
            let gen = i.gen;
            // (The list is the thread's, whatever the compile is for.)
            lasting(&mut || i.gens.push((gen, Vec::new(), false)));
            i.compiling = true;
            gen
        })
    }

    /// Makes generation `gen`'s strings permanent, moving them out of the
    /// request table: their memory (and every handle to it, in the unit's
    /// pools and in the function and class tables alike) survives the
    /// scope. Called when a compiled unit is registered with the VM, the
    /// way `zend_compile_filename`'s op arrays are only destroyed if they
    /// declared nothing.
    pub fn permanentize_literals(gen: u32) {
        with_interner(|i| i.permanentize(gen));
    }

    /// The compilation that opened the current literal generation is over:
    /// a string interned from here on that the request already had is no
    /// literal of it. (The generation itself stays open.)
    pub fn end_literal_compile() {
        with_interner(|i| i.compiling = false);
    }

    /// Makes one interned string permanent: its memory (and every handle
    /// to it) outlives the [`InternScope`]. A counted or in-word string
    /// needs nothing. Call it when the VM files an interned string into
    /// state that outlives the request, like a user constant's name.
    pub fn permanentize(s: &ZStr) {
        if s.is_inline() || !s.is_interned() {
            return;
        }
        with_interner(|i| {
            let p = s.0.as_ptr();
            // SAFETY: `p` is an interned block; the interner hands out no
            // other address with these bytes, so nobody else frees it.
            unsafe {
                let f = rd32(p.add(OFF_FLAGS));
                if f & F_PERMANENT != 0 {
                    return;
                }
                wr32(p.add(OFF_FLAGS), f | F_PERMANENT);
                let hash = rd64(p.add(OFF_HASH));
                i.perm.insert(hash, p);
                i.kept.push(p as usize);
            }
        });
    }

    /// `zend_long_to_str`.
    #[inline]
    #[must_use]
    pub fn from_long(n: i64) -> ZStr {
        if (0..=9).contains(&n) {
            return ZStr::from_byte(b'0' + n as u8);
        }
        let mut buf = [0u8; LONG_MAX_LEN];
        ZStr::from_ascii(format_long(n, &mut buf))
    }
}

/// The in-word string of `a` then `b` (together at most 7 bytes).
#[inline(always)]
unsafe fn concat_inline(a: &[u8], b: &[u8]) -> usize {
    // SAFETY: both slices are readable for their lengths.
    unsafe {
        let (la, lb) = (a.len(), b.len());
        let wa = if la == 0 {
            0
        } else {
            load_tail(a.as_ptr(), la)
        };
        let wb = if lb == 0 {
            0
        } else {
            load_tail(b.as_ptr(), lb)
        };
        inline_bits(wa | (wb << (la * 8)), la + lb, 0)
    }
}

/// ORs `f` into a block's flags, unless the block is read-only.
#[inline(always)]
unsafe fn add_flags(p: *mut u8, f: u32) {
    // SAFETY: `p` is a block header; a static one is not written.
    unsafe {
        let old = flags_of(p);
        if old & F_STATIC == 0 && old & f != f {
            wr32(p.add(OFF_FLAGS), old | f);
        }
    }
}

/// `zend_string_extend` / `zend_string_realloc`: moves a block of `size`
/// bytes to the block `zend_mm` gives their request for `new_len` bytes
/// (`new_len + 32`, [`EXTEND_OVERHEAD`]), which is larger: its bin up to
/// [`MAX_SMALL_SIZE`] (the size class), whole pages above ([`K_PAGES`]).
/// Nothing more is reserved: like `zend_mm_realloc_heap`, the next `.=`
/// stays in place while it fits that bin or those pages, and moves on
/// otherwise.
/// Zeroed is the word that will hold the NUL and what is behind it, as in
/// [`new_block_bin`]: the caller writes every byte from the old length to
/// the new one. Returns the block and its size, which [`block_size`] gives
/// only once the new length is stored.
#[inline(never)]
unsafe fn extend_block(p: *mut u8, size: usize, new_len: usize) -> (*mut u8, usize) {
    if new_len > MAX_LEN {
        too_long();
    }
    debug_assert!(new_len + EXTEND_OVERHEAD > size);
    // (That word may be in the old block still, which is zero from its
    // length on.)
    let zero_from = size.max(exact_size(new_len) - 8);
    // SAFETY: forwarded; the request does not fit, so the block grows.
    unsafe { move_block(p, size, new_len, zero_from) }.unwrap_or_else(|| out_of_memory())
}

/// The block `zend_mm` gives a request of `len + 32` (> 32) bytes, and the
/// size class that records it: the bin that holds them (class 0 when that
/// is the size of a new string of `len` bytes), or their pages.
#[inline]
fn extend_target(len: usize) -> (usize, u32) {
    let want = len + EXTEND_OVERHEAD;
    if want <= MAX_SMALL_SIZE {
        let entry = BINS[(len + 7) >> 3];
        let bin = (entry & 0xffff) as usize;
        let k = if bin == exact_size(len) {
            0
        } else {
            entry >> CAP_SHIFT
        };
        (bin, k)
    } else {
        (pages_size(len), K_PAGES)
    }
}

/// [`extend_block`] in either direction: the block of `size` bytes moved
/// to [`extend_target`]`(new_len)`, the bytes past `size` zeroed (those
/// before it from `new_len` on are the caller's to have zeroed). Returns
/// the block and its size, which [`block_size`] gives once `new_len` is
/// stored.
#[inline(never)]
unsafe fn resize_block(p: *mut u8, size: usize, new_len: usize) -> (*mut u8, usize) {
    // SAFETY: forwarded.
    unsafe { try_resize_block(p, size, new_len) }.unwrap_or_else(|| out_of_memory())
}

/// [`resize_block`], or `None` with the block untouched when the allocator
/// refuses the new one.
#[inline(never)]
unsafe fn try_resize_block(p: *mut u8, size: usize, new_len: usize) -> Option<(*mut u8, usize)> {
    // SAFETY: forwarded.
    unsafe { move_block(p, size, new_len, size) }
}

/// The block of `size` bytes moved to [`extend_target`]`(new_len)`, zeroed
/// from `zero_from` on (a multiple of 8, `size` or more); `None` with the
/// block untouched when the allocator refuses the new one.
#[inline(always)]
unsafe fn move_block(
    p: *mut u8,
    size: usize,
    new_len: usize,
    zero_from: usize,
) -> Option<(*mut u8, usize)> {
    let (new_size, k) = extend_target(new_len);
    // SAFETY: `p` was allocated with `size`; the new block is `new_size`,
    // a multiple of 8: the words zeroed lie inside it.
    unsafe {
        let q = alloc::realloc(p, Layout::from_size_align_unchecked(size, 8), new_size);
        if q.is_null() {
            return None;
        }
        let mut i = zero_from;
        if i + 64 >= new_size {
            while i < new_size {
                wr64(q.add(i), 0);
                i += 8;
            }
        } else {
            ptr::write_bytes(q.add(i), 0, new_size - i);
        }
        wr32(
            q.add(OFF_FLAGS),
            (flags_of(q) & ((1 << CAP_SHIFT) - 1)) | (k << CAP_SHIFT),
        );
        Some((q, new_size))
    }
}

/// Added to a byte, moves `A`..=`Z` to the 26 lowest signed values, so that
/// one signed comparison with [`UPPER_LIMIT`] finds the upper-case letters.
#[cfg(target_arch = "x86_64")]
const UPPER_BIAS: i8 = 0x80u8.wrapping_sub(b'A') as i8;
#[cfg(target_arch = "x86_64")]
const UPPER_LIMIT: i8 = i8::MIN + 26;

/// A bit for each of the 16 bytes at `a` that is an upper-case letter.
#[cfg(target_arch = "x86_64")]
#[inline(always)]
unsafe fn upper16(a: *const u8) -> i32 {
    use core::arch::x86_64::{
        _mm_add_epi8, _mm_cmpgt_epi8, _mm_loadu_si128, _mm_movemask_epi8, _mm_set1_epi8,
    };
    // SAFETY: the caller guarantees 16 readable bytes.
    unsafe {
        let shifted = _mm_add_epi8(_mm_loadu_si128(a.cast()), _mm_set1_epi8(UPPER_BIAS));
        _mm_movemask_epi8(_mm_cmpgt_epi8(_mm_set1_epi8(UPPER_LIMIT), shifted))
    }
}

/// Copies the 16 bytes at `a` to `d`, lower-casing ASCII letters.
#[cfg(target_arch = "x86_64")]
#[inline(always)]
unsafe fn lower16(a: *const u8, d: *mut u8) {
    use core::arch::x86_64::{
        _mm_add_epi8, _mm_and_si128, _mm_cmpgt_epi8, _mm_loadu_si128, _mm_or_si128, _mm_set1_epi8,
        _mm_storeu_si128,
    };
    // SAFETY: the caller guarantees 16 bytes at both.
    unsafe {
        let v = _mm_loadu_si128(a.cast());
        let upper = _mm_cmpgt_epi8(
            _mm_set1_epi8(UPPER_LIMIT),
            _mm_add_epi8(v, _mm_set1_epi8(UPPER_BIAS)),
        );
        _mm_storeu_si128(
            d.cast(),
            _mm_or_si128(v, _mm_and_si128(upper, _mm_set1_epi8(0x20))),
        );
    }
}

/// Whether the area of `ar` bytes at `a` has an ASCII upper-case letter.
#[inline(always)]
unsafe fn area_has_upper(a: *const u8, ar: usize) -> bool {
    // SAFETY: the caller guarantees `ar` readable bytes, a multiple of 8.
    unsafe {
        #[cfg(target_arch = "x86_64")]
        if ar >= 16 {
            let mut i = 0;
            while i + 16 <= ar {
                if upper16(a.add(i)) != 0 {
                    return true;
                }
                i += 16;
            }
            // One word left: the last 16 bytes cover it.
            return i < ar && upper16(a.add(ar - 16)) != 0;
        }
        let mut i = 0;
        while i < ar {
            if upper_mask(rd64(a.add(i))) != 0 {
                return true;
            }
            i += 8;
        }
        false
    }
}

/// Copies the area of `ar` bytes at `a` to `d`, lower-casing ASCII letters.
#[inline(always)]
unsafe fn area_lower(a: *const u8, d: *mut u8, ar: usize) {
    // SAFETY: the caller guarantees `ar` bytes at both, a multiple of 8,
    // not overlapping.
    unsafe {
        #[cfg(target_arch = "x86_64")]
        if ar >= 16 {
            let mut i = 0;
            while i + 16 <= ar {
                lower16(a.add(i), d.add(i));
                i += 16;
            }
            if i < ar {
                lower16(a.add(ar - 16), d.add(ar - 16));
            }
            return;
        }
        let mut i = 0;
        while i < ar {
            wr64(d.add(i), lower_word(rd64(a.add(i))));
            i += 8;
        }
    }
}

/// [`ZStr::to_ascii_lowercase`] of a block without the lower-case flag: an
/// uncounted one's copy is looked up first.
#[inline(never)]
fn lower_block(s: &ZStr) -> ZStr {
    if !s.is_counted() {
        if let Some(hit) = lower_cache_get(s.0.as_ptr()) {
            return hit;
        }
    }
    lower_block_slow(s)
}

#[inline(never)]
#[cold]
fn lower_block_slow(s: &ZStr) -> ZStr {
    // SAFETY: `s` is a block; its area is whole zero-padded words, and a
    // zero byte is not a letter.
    unsafe {
        let p = s.0.as_ptr();
        let len = len_of(p);
        let ar = area(len);
        if !area_has_upper(p.add(HDR), ar) {
            add_flags(p, F_LOWER);
            return s.clone();
        }
        let q = new_block(len, F_LOWER | (flags_of(p) & F_VALID_UTF8));
        area_lower(p.add(HDR), q.add(HDR), ar);
        let out = ZStr::from_new_block(q);
        if !s.is_counted() {
            lower_cache_put(p, &out);
        }
        out
    }
}

impl Clone for ZStr {
    /// `zend_string_copy`.
    #[inline(always)]
    fn clone(&self) -> ZStr {
        let p = self.0.as_ptr();
        if p.addr() & TAG_MASK == 0 {
            // SAFETY: a counted block's refcount is its first field.
            unsafe {
                let rc = p.cast::<u32>();
                debug_assert!(*rc != u32::MAX, "string refcount overflow");
                *rc = (*rc).wrapping_add(1);
            }
        }
        ZStr(self.0)
    }
}

impl Drop for ZStr {
    /// `zend_string_release`.
    #[inline(always)]
    fn drop(&mut self) {
        let p = self.0.as_ptr();
        if p.addr() & TAG_MASK == 0 {
            // SAFETY: a counted block; freed when this was the last holder.
            unsafe {
                let rc = p.cast::<u32>();
                let n = *rc - 1;
                *rc = n;
                if n == 0 {
                    free_block(p);
                }
            }
        }
    }
}

/// For a hash probe: whether two strings are equal, when that is settled
/// without a call. `None` when both are blocks of the same length of 32
/// bytes or more, whose middle words are compared out of line
/// ([`PartialEq`]).
#[inline(always)]
#[must_use]
pub fn eq_quick(a: &ZStr, b: &ZStr) -> Option<bool> {
    let (x, y) = (a.bits(), b.bits());
    if x == y {
        return Some(true);
    }
    if INLINE_SHORT && (x | y) & TAG_INLINE != 0 {
        // In-word strings are canonical: only the origin bit may differ.
        return Some((x ^ y) & !IN_FLAGS == 0);
    }
    // SAFETY: both are blocks; a block's area is zero padded and, holding
    // 8 bytes or more, at least 16 bytes long.
    unsafe {
        let (p, q) = (a.0.as_ptr(), b.0.as_ptr());
        let len = len_of(p);
        if len != len_of(q) {
            return Some(false);
        }
        if !INLINE_SHORT || len >= 32 {
            return None;
        }
        let (a, b) = (p.add(HDR), q.add(HDR));
        if !eq16(a, b) {
            return Some(false);
        }
        if len < 16 {
            return Some(true);
        }
        let ar = area(len);
        Some(eq16(a.add(ar - 16), b.add(ar - 16)))
    }
}

impl PartialEq for ZStr {
    /// `zend_string_equals`.
    #[inline(always)]
    fn eq(&self, other: &ZStr) -> bool {
        let (a, b) = (self.bits(), other.bits());
        if a == b {
            return true;
        }
        if INLINE_SHORT && (a | b) & TAG_INLINE != 0 {
            // In-word strings are canonical: only the origin bit may differ.
            return (a ^ b) & !IN_FLAGS == 0;
        }
        // SAFETY: both are blocks.
        unsafe { blocks_eq(self.0.as_ptr(), other.0.as_ptr()) }
    }
}
impl Eq for ZStr {}

impl PartialEq<[u8]> for ZStr {
    #[inline(always)]
    fn eq(&self, other: &[u8]) -> bool {
        self.eq_bytes(other)
    }
}
impl PartialEq<&[u8]> for ZStr {
    #[inline(always)]
    fn eq(&self, other: &&[u8]) -> bool {
        self.eq_bytes(other)
    }
}
impl PartialEq<str> for ZStr {
    #[inline(always)]
    fn eq(&self, other: &str) -> bool {
        self.eq_bytes(other.as_bytes())
    }
}
impl PartialEq<&str> for ZStr {
    #[inline(always)]
    fn eq(&self, other: &&str) -> bool {
        self.eq_bytes(other.as_bytes())
    }
}

/// The bytes, as a `[u8]` hashes them: a map keyed by `ZStr` can then be
/// looked up with `&[u8]` ([`Borrow`](std::borrow::Borrow)).
impl Hash for ZStr {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.as_bytes().hash(state);
    }
}

impl std::borrow::Borrow<[u8]> for ZStr {
    #[inline(always)]
    fn borrow(&self) -> &[u8] {
        self.as_bytes()
    }
}

impl PartialOrd for ZStr {
    #[inline]
    fn partial_cmp(&self, other: &ZStr) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for ZStr {
    /// Bytewise, a prefix first (`zend_binary_strcmp`).
    #[inline]
    fn cmp(&self, other: &ZStr) -> Ordering {
        self.as_bytes().cmp(other.as_bytes())
    }
}

impl Default for ZStr {
    #[inline]
    fn default() -> ZStr {
        ZStr::empty()
    }
}

impl Deref for ZStr {
    type Target = [u8];
    #[inline(always)]
    fn deref(&self) -> &[u8] {
        self.as_bytes()
    }
}
impl AsRef<[u8]> for ZStr {
    #[inline(always)]
    fn as_ref(&self) -> &[u8] {
        self.as_bytes()
    }
}

impl fmt::Debug for ZStr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "\"{}\"", self.as_bytes().escape_ascii())
    }
}
/// As in a message ([`crate::message::text`]).
impl fmt::Display for ZStr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&crate::message::text(self.as_bytes()))
    }
}

impl From<&[u8]> for ZStr {
    #[inline(always)]
    fn from(b: &[u8]) -> ZStr {
        ZStr::from_slice(b)
    }
}
impl<const N: usize> From<&[u8; N]> for ZStr {
    #[inline(always)]
    fn from(b: &[u8; N]) -> ZStr {
        ZStr::from_slice(b)
    }
}
impl<const N: usize> From<[u8; N]> for ZStr {
    #[inline(always)]
    fn from(b: [u8; N]) -> ZStr {
        ZStr::from_slice(&b)
    }
}
impl From<&str> for ZStr {
    #[inline(always)]
    fn from(s: &str) -> ZStr {
        ZStr::from_slice(s.as_bytes())
    }
}
impl From<Vec<u8>> for ZStr {
    #[inline(always)]
    fn from(v: Vec<u8>) -> ZStr {
        ZStr::from_slice(&v)
    }
}
impl From<&Vec<u8>> for ZStr {
    #[inline(always)]
    fn from(v: &Vec<u8>) -> ZStr {
        ZStr::from_slice(v)
    }
}
impl From<String> for ZStr {
    #[inline(always)]
    fn from(s: String) -> ZStr {
        ZStr::from_slice(s.as_bytes())
    }
}
impl From<&String> for ZStr {
    #[inline(always)]
    fn from(s: &String) -> ZStr {
        ZStr::from_slice(s.as_bytes())
    }
}
impl From<Box<[u8]>> for ZStr {
    #[inline(always)]
    fn from(b: Box<[u8]>) -> ZStr {
        ZStr::from_slice(&b)
    }
}
impl From<Cow<'_, [u8]>> for ZStr {
    #[inline(always)]
    fn from(b: Cow<'_, [u8]>) -> ZStr {
        ZStr::from_slice(&b)
    }
}
impl From<Cow<'_, str>> for ZStr {
    #[inline(always)]
    fn from(s: Cow<'_, str>) -> ZStr {
        ZStr::from_slice(s.as_bytes())
    }
}
impl From<&ZStr> for ZStr {
    #[inline(always)]
    fn from(s: &ZStr) -> ZStr {
        s.clone()
    }
}

// ---------------------------------------------------------------------------
// Comparison and formatting helpers (`zend_operators.c`)
// ---------------------------------------------------------------------------

/// `zend_binary_strcmp`: `memcmp` over the common length, then the lengths.
/// Negative, zero or positive.
#[inline]
#[must_use]
pub fn binary_strcmp(a: &[u8], b: &[u8]) -> i32 {
    match a.cmp(b) {
        Ordering::Less => -1,
        Ordering::Equal => 0,
        Ordering::Greater => 1,
    }
}

/// Two words holding bytes in memory order, compared without regard to
/// ASCII case: 0 when equal, else the difference of the first two bytes
/// that differ, lower-cased.
#[inline(always)]
fn ci_word_diff(x: u64, y: u64) -> i32 {
    if x == y {
        return 0;
    }
    let (x, y) = (u64::from_le(lower_word(x)), u64::from_le(lower_word(y)));
    if x == y {
        return 0;
    }
    let at = (x ^ y).trailing_zeros() & !7;
    ((x >> at) & 0xff) as i32 - ((y >> at) & 0xff) as i32
}

/// `zend_binary_strcasecmp`: the difference of the first two bytes that
/// differ once ASCII letters are lower-cased, else the lengths compared.
#[must_use]
pub fn binary_strcasecmp(a: &[u8], b: &[u8]) -> i32 {
    let n = a.len().min(b.len());
    let (pa, pb) = (a.as_ptr(), b.as_ptr());
    // SAFETY: every read is below `n`, inside both slices.
    unsafe {
        if n >= 8 {
            let mut i = 0;
            while i + 8 <= n {
                let d = ci_word_diff(rd64(pa.add(i)), rd64(pb.add(i)));
                if d != 0 {
                    return d;
                }
                i += 8;
            }
            if i < n {
                // The last word, overlapping bytes already found equal.
                let d = ci_word_diff(rd64(pa.add(n - 8)), rd64(pb.add(n - 8)));
                if d != 0 {
                    return d;
                }
            }
        } else if n != 0 {
            let d = ci_word_diff(load_tail(pa, n), load_tail(pb, n));
            if d != 0 {
                return d;
            }
        }
    }
    match a.len().cmp(&b.len()) {
        Ordering::Less => -1,
        Ordering::Equal => 0,
        Ordering::Greater => 1,
    }
}

/// Whether the two byte strings are equal once ASCII letters are
/// lower-cased (`zend_string_equals_cstr_ci`).
#[inline]
#[must_use]
pub fn eq_ignore_ascii_case(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && binary_strcasecmp(a, b) == 0
}

/// `MAX_LENGTH_OF_LONG` without the NUL: the digits of `i64::MIN`.
pub const LONG_MAX_LEN: usize = 20;

/// The number of characters of `n` in decimal: its digits (`ilog10`, with
/// 0 counted as one digit) and a sign, without formatting it.
#[inline]
#[must_use]
pub fn long_str_len(n: i64) -> usize {
    let u = n.unsigned_abs();
    // Small numbers, the common ones, by comparison.
    let digits = if u < 10 {
        1
    } else if u < 100 {
        2
    } else if u < 1000 {
        3
    } else if u < 10_000 {
        4
    } else {
        u.ilog10() as usize + 1
    };
    digits + usize::from(n < 0)
}

static DIGIT_PAIRS: [u8; 200] = {
    let mut t = [0u8; 200];
    let mut i = 0;
    while i < 100 {
        t[i * 2] = b'0' + (i / 10) as u8;
        t[i * 2 + 1] = b'0' + (i % 10) as u8;
        i += 1;
    }
    t
};

/// Writes `n` in decimal into `dst`, which is exactly [`long_str_len`]`(n)`
/// bytes long (a join that knows its result's size writes each number in
/// place, with no buffer between).
///
/// # Panics
/// When `dst` is shorter than that.
#[allow(clippy::cast_possible_truncation)] // below 100
pub fn write_long_exact(n: i64, dst: &mut [u8]) {
    let mut u = n.unsigned_abs();
    let mut i = dst.len();
    while u >= 100 {
        let r = (u % 100) as usize * 2;
        u /= 100;
        i -= 2;
        dst[i..i + 2].copy_from_slice(&DIGIT_PAIRS[r..r + 2]);
    }
    if u >= 10 {
        let r = u as usize * 2;
        i -= 2;
        dst[i..i + 2].copy_from_slice(&DIGIT_PAIRS[r..r + 2]);
    } else {
        i -= 1;
        dst[i] = b'0' + u as u8;
    }
    if n < 0 {
        dst[i - 1] = b'-';
    }
}

/// `zend_print_long_to_buf`: the decimal text of `n`, right-aligned in
/// `buf`; the returned slice is the text.
#[inline]
pub fn format_long(n: i64, buf: &mut [u8; LONG_MAX_LEN]) -> &[u8] {
    let mut u = n.unsigned_abs();
    let mut i = LONG_MAX_LEN;
    let p = buf.as_mut_ptr();
    let pairs = DIGIT_PAIRS.as_ptr();
    // SAFETY: at most 19 digits and a sign are written, backwards from the
    // end of the 20 bytes; a pair's index is below 100.
    unsafe {
        while u >= 100 {
            let r = (u % 100) as usize;
            u /= 100;
            i -= 2;
            p.add(i)
                .cast::<u16>()
                .write_unaligned(pairs.add(r * 2).cast::<u16>().read_unaligned());
        }
        if u >= 10 {
            i -= 2;
            p.add(i)
                .cast::<u16>()
                .write_unaligned(pairs.add(u as usize * 2).cast::<u16>().read_unaligned());
        } else {
            i -= 1;
            *p.add(i) = b'0' + u as u8;
        }
        if n < 0 {
            i -= 1;
            *p.add(i) = b'-';
        }
        slice::from_raw_parts(p.add(i), LONG_MAX_LEN - i)
    }
}

// ---------------------------------------------------------------------------
// Interning
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct Entry {
    hash: u64,
    block: *mut u8,
}

/// An open-addressing table of interned blocks, linear probing.
struct Table {
    slots: Vec<Entry>,
    len: usize,
}

impl Table {
    const fn new() -> Table {
        Table {
            slots: Vec::new(),
            len: 0,
        }
    }

    #[inline(always)]
    fn find(&self, hash: u64, bytes: &[u8]) -> *mut u8 {
        if self.slots.is_empty() {
            return ptr::null_mut();
        }
        let mask = self.slots.len() - 1;
        let base = self.slots.as_ptr();
        let mut i = hash as usize & mask;
        loop {
            // SAFETY: `i` is masked into the table; an entry is a live
            // uncounted block.
            unsafe {
                let e = *base.add(i);
                if e.block.is_null() {
                    return ptr::null_mut();
                }
                if e.hash == hash
                    && len_of(e.block) == bytes.len()
                    && area_eq_slice(e.block.add(HDR), bytes.as_ptr(), bytes.len())
                {
                    return e.block;
                }
            }
            i = (i + 1) & mask;
        }
    }

    fn insert(&mut self, hash: u64, block: *mut u8) {
        if (self.len + 1) * 2 > self.slots.len() {
            self.grow();
        }
        Self::place(&mut self.slots, Entry { hash, block });
        self.len += 1;
    }

    fn place(slots: &mut [Entry], e: Entry) {
        let mask = slots.len() - 1;
        let mut i = e.hash as usize & mask;
        while !slots[i].block.is_null() {
            i = (i + 1) & mask;
        }
        slots[i] = e;
    }

    #[inline(never)]
    fn grow(&mut self) {
        let cap = (self.slots.len() * 2).max(1024);
        let mut slots = vec![
            Entry {
                hash: 0,
                block: ptr::null_mut()
            };
            cap
        ];
        for e in &self.slots {
            if !e.block.is_null() {
                Self::place(&mut slots, *e);
            }
        }
        self.slots = slots;
    }
}

const CHUNK: usize = 64 * 1024;

/// Bump storage for uncounted blocks: never freed one by one.
struct Arena {
    chunks: Vec<(*mut u8, usize)>,
    cur: *mut u8,
    end: *mut u8,
    /// Every block gets its own allocation, so an end-of-scope pass can
    /// keep some blocks and free the rest (the request arena).
    per_block: bool,
}

impl Arena {
    const fn new() -> Arena {
        Arena {
            chunks: Vec::new(),
            cur: ptr::null_mut(),
            end: ptr::null_mut(),
            per_block: false,
        }
    }

    /// An arena that gives every block its own allocation (the request
    /// arena: an end-of-scope pass keeps some blocks and frees the rest).
    const fn per_block() -> Arena {
        Arena {
            chunks: Vec::new(),
            cur: ptr::null_mut(),
            end: ptr::null_mut(),
            per_block: true,
        }
    }

    /// An uncounted block holding `bytes`: its header one byte into an
    /// 8-aligned slot, so at an odd address.
    fn block(&mut self, bytes: &[u8], hash: u64, flags: u32) -> *mut u8 {
        let len = bytes.len();
        if len > MAX_LEN {
            too_long();
        }
        let size = 8 + exact_size(len);
        // SAFETY: the slot is `size` bytes; the header and the area lie in it.
        unsafe {
            let slot = if self.per_block || size > CHUNK / 8 {
                let p = raw_alloc(size);
                self.chunks.push((p, size));
                p
            } else {
                if self.cur.is_null() || (self.end as usize) - (self.cur as usize) < size {
                    let p = raw_alloc(CHUNK);
                    self.chunks.push((p, CHUNK));
                    self.cur = p;
                    self.end = p.add(CHUNK);
                }
                let p = self.cur;
                self.cur = p.add(size);
                p
            };
            let p = slot.add(1);
            wr32(p, 1);
            wr32(p.add(OFF_FLAGS), flags);
            wr64(p.add(OFF_HASH), hash);
            wr64(p.add(OFF_LEN), len as u64);
            wr64(p.add(HDR + area(len) - 8), 0);
            ptr::copy_nonoverlapping(bytes.as_ptr(), p.add(HDR), len);
            p
        }
    }

    fn release(&mut self) {
        for (p, size) in self.chunks.drain(..) {
            // SAFETY: allocated by `raw_alloc(size)`.
            unsafe {
                if cfg!(debug_assertions) {
                    // A handle that outlived its scope reads this, not a
                    // reused block.
                    ptr::write_bytes(p, 0xDD, size);
                }
                alloc::dealloc(p, Layout::from_size_align_unchecked(size, 8));
            }
        }
        self.cur = ptr::null_mut();
        self.end = ptr::null_mut();
    }

    /// As [`release`](Self::release), but the blocks whose address is in
    /// sorted `keep` are handed to `dest` instead of being freed: their
    /// contents were made permanent and every handle to them stays valid.
    fn release_except(&mut self, keep: &[usize], dest: &mut Vec<(*mut u8, usize)>) {
        for (p, size) in self.chunks.drain(..) {
            // A block is handed out one byte past its slot's pad byte (see
            // `block`), so a per-block chunk matches at its base + 1.
            if keep.binary_search(&(p as usize)).is_ok()
                || keep.binary_search(&(p as usize + 1)).is_ok()
            {
                dest.push((p, size));
                continue;
            }
            // SAFETY: allocated by `raw_alloc(size)`.
            unsafe {
                if cfg!(debug_assertions) {
                    ptr::write_bytes(p, 0xDD, size);
                }
                alloc::dealloc(p, Layout::from_size_align_unchecked(size, 8));
            }
        }
        self.cur = ptr::null_mut();
        self.end = ptr::null_mut();
    }
}

struct Interner {
    perm: Table,
    req: Table,
    perm_arena: Arena,
    req_arena: Arena,
    /// Open [`InternScope`]s.
    depth: u32,
    /// The literal generation a compilation is filling (0: none), see
    /// [`ZStr::begin_literal_generation`].
    gen: u32,
    /// The entries interned per generation still open or uncollected,
    /// and whether that generation's unit was registered (or fataled):
    /// its leftovers go permanent with the rest at scope end.
    gens: Vec<(u32, Vec<(u64, *mut u8)>, bool)>,
    /// A compilation is running: the strings it finds in the request table
    /// are recorded under its generation like those it adds.
    compiling: bool,
    /// Addresses of request blocks a generation kept for good; the next
    /// `release_request` gives them to the permanent arena.
    kept: Vec<usize>,
}

impl Interner {
    const fn new() -> Interner {
        Interner {
            perm: Table::new(),
            req: Table::new(),
            perm_arena: Arena::new(),
            req_arena: Arena::per_block(),
            depth: 0,
            gen: 0,
            gens: Vec::new(),
            compiling: false,
            kept: Vec::new(),
        }
    }

    #[inline(always)]
    fn find(&self, hash: u64, bytes: &[u8]) -> *mut u8 {
        let p = self.perm.find(hash, bytes);
        if !p.is_null() || self.req.len == 0 {
            return p;
        }
        self.req.find(hash, bytes)
    }

    #[inline(always)]
    fn intern(&mut self, hash: u64, bytes: &[u8], permanent: bool) -> *mut u8 {
        let p = self.perm.find(hash, bytes);
        if !p.is_null() {
            return p;
        }
        if self.req.len != 0 {
            let p = self.req.find(hash, bytes);
            if !p.is_null() {
                // A literal of the code being compiled that the request had
                // interned before: it must live as long as that code.
                if permanent {
                    self.promote(hash, p);
                } else if self.compiling {
                    self.note_generation(hash, p);
                }
                return p;
            }
        }
        self.add(hash, bytes, permanent)
    }

    /// The string from opcache's segment, or else a new one of this thread.
    #[inline(never)]
    fn add(&mut self, hash: u64, bytes: &[u8], permanent: bool) -> *mut u8 {
        // One of the segment is not entered here: it is found there again,
        // and the tables of a process that runs an application's scripts
        // would hold all their names, a megabyte or two in each.
        if let Some(p) = shm_intern_hook().and_then(|hook| hook(hash, bytes)) {
            return p;
        }
        let mut p = ptr::null_mut();
        lasting(&mut || p = self.add_here(hash, bytes, permanent));
        p
    }

    fn add_here(&mut self, hash: u64, bytes: &[u8], permanent: bool) -> *mut u8 {
        // The thread now owns memory to give back when it ends.
        let _ = INTERNER_GUARD.try_with(|_| ());
        if permanent || self.depth == 0 {
            let p = self.perm_arena.block(bytes, hash, F_INTERNED | F_PERMANENT);
            self.perm.insert(hash, p);
            p
        } else {
            let p = self.req_arena.block(bytes, hash, F_INTERNED);
            self.req.insert(hash, p);
            self.note_generation(hash, p);
            p
        }
    }

    /// Makes `p`, a block of the request table, permanent where it is:
    /// every handle to it outlives the request.
    #[cold]
    fn promote(&mut self, hash: u64, p: *mut u8) {
        // SAFETY: `p` is a live block this interner handed out.
        unsafe {
            if rd32(p.add(OFF_FLAGS)) & F_PERMANENT != 0 {
                return;
            }
            wr32(p.add(OFF_FLAGS), rd32(p.add(OFF_FLAGS)) | F_PERMANENT);
        }
        lasting(&mut || {
            self.perm.insert(hash, p);
            self.kept.push(p as usize);
        });
    }

    /// Records that the current literal generation brought `bytes` (at
    /// `p`) into the request table, or found it there while compiling.
    fn note_generation(&mut self, hash: u64, p: *mut u8) {
        if self.gen == 0 {
            return;
        }
        if let Some((g, v, _)) = self.gens.last_mut() {
            if *g == self.gen {
                v.push((hash, p));
                return;
            }
        }
        if let Some((_, v, _)) = self.gens.iter_mut().find(|(g, _, _)| *g == self.gen) {
            v.push((hash, p));
        } else {
            self.gens.push((self.gen, vec![(hash, p)], false));
        }
    }

    /// Gives the entries a generation interned to the permanent table:
    /// their blocks (and every handle to them, wherever it is) become
    /// permanent, and [`release_request`](Self::release_request) leaves
    /// them allocated for the life of the thread. The generation stays
    /// open: an op array registered with the VM keeps interning from its
    /// literal pools as it runs, and those strings must go permanent too.
    fn permanentize(&mut self, gen: u32) {
        lasting(&mut || self.permanentize_here(gen));
    }

    fn permanentize_here(&mut self, gen: u32) {
        let Some((_, list, registered)) = self.gens.iter_mut().find(|(g, _, _)| *g == gen) else {
            return;
        };
        *registered = true;
        let list = std::mem::take(list);
        for (hash, p) in list {
            // SAFETY: `p` is a live block this interner handed out.
            unsafe {
                // (Recorded twice, or by another generation too.)
                if rd32(p.add(OFF_FLAGS)) & F_PERMANENT != 0 {
                    continue;
                }
                wr32(p.add(OFF_FLAGS), rd32(p.add(OFF_FLAGS)) | F_PERMANENT);
            }
            self.perm.insert(hash, p);
            self.kept.push(p as usize);
        }
    }

    /// Ends the request scope: its strings are freed, except those a
    /// compilation made permanent for a unit that outlives it.
    fn release_request(&mut self) {
        lower_cache_clear();
        // A registered unit keeps interning from its literal pools while
        // it runs, after the generation was already `permanentize`d: those
        // later entries go permanent here too, before anything is freed.
        for (_, list, registered) in self.gens.iter_mut() {
            if !*registered {
                continue;
            }
            for (hash, p) in list.drain(..) {
                // SAFETY: `p` is a live block this interner handed out.
                unsafe {
                    if rd32(p.add(OFF_FLAGS)) & F_PERMANENT != 0 {
                        continue;
                    }
                    wr32(p.add(OFF_FLAGS), rd32(p.add(OFF_FLAGS)) | F_PERMANENT);
                }
                self.perm.insert(hash, p);
                self.kept.push(p as usize);
            }
        }
        self.req = Table::new();
        if self.kept.is_empty() {
            self.req_arena.release();
        } else {
            self.kept.sort_unstable();
            self.req_arena
                .release_except(&self.kept, &mut self.perm_arena.chunks);
            self.kept.clear();
        }
        self.gens = Vec::new();
        self.gen = 0;
        self.compiling = false;
    }

    /// Ends the request scope keeping its strings: they become permanent.
    fn keep_request(&mut self) {
        let req = std::mem::replace(&mut self.req, Table::new());
        for e in &req.slots {
            if !e.block.is_null() {
                self.perm.insert(e.hash, e.block);
            }
        }
        self.perm_arena.chunks.append(&mut self.req_arena.chunks);
        self.req_arena.cur = ptr::null_mut();
        self.req_arena.end = ptr::null_mut();
        self.gens.clear();
        self.gen = 0;
        self.compiling = false;
        self.kept.clear();
    }

    /// Gives everything back: the thread is ending.
    fn free_all(&mut self) {
        lower_cache_clear();
        self.req_arena.release();
        self.perm_arena.release();
        self.perm = Table::new();
        self.req = Table::new();
        self.depth = 0;
        self.gen = 0;
        self.gens.clear();
        self.kept.clear();
    }
}

// The interner has no destructor of its own, so reaching it is one
// thread-pointer offset with no liveness check; `INTERNER_GUARD`, touched
// when the interner first takes memory, frees it when the thread ends.

thread_local! {
    static INTERNER: UnsafeCell<ManuallyDrop<Interner>> =
        const { UnsafeCell::new(ManuallyDrop::new(Interner::new())) };
    static INTERNER_GUARD: InternerGuard = const { InternerGuard };
}

struct InternerGuard;

impl Drop for InternerGuard {
    fn drop(&mut self) {
        with_interner(Interner::free_all);
    }
}

/// Runs `f` on this thread's interner.
#[inline(always)]
fn with_interner<R>(f: impl FnOnce(&mut Interner) -> R) -> R {
    // SAFETY: the interner is only reached through this function, on its
    // own thread, and `f` never re-enters it: the closures passed here call
    // no code outside this module.
    INTERNER.with(|c| f(unsafe { &mut **c.get() }))
}

/// Hook installed by `ext/opcache` to intern strings into opcache's shared
/// memory buffer (`accel_new_interned_string`), or to find them there: it is
/// asked each time for a string this thread has not interned itself. Returns
/// an uncounted block pointer (`slot + 1`) in SHM, or `None` to fall back to
/// the local arena.
pub type ShmInternFn = fn(u64, &[u8]) -> Option<*mut u8>;

static SHM_INTERN_HOOK: AtomicPtr<()> = AtomicPtr::new(ptr::null_mut());

#[inline]
fn shm_intern_hook() -> Option<ShmInternFn> {
    let p = SHM_INTERN_HOOK.load(AtomicOrdering::Acquire);
    if p.is_null() {
        None
    } else {
        // SAFETY: only ever set from a `ShmInternFn` function pointer via
        // `set_shm_intern_hook`.
        Some(unsafe { std::mem::transmute::<*mut (), ShmInternFn>(p) })
    }
}

/// Runs a closure's allocations as the thread's own, though the thread is
/// making something that is given up sooner (`php_memlimit::lasting`).
pub type LastingFn = fn(&mut dyn FnMut());

static LASTING_HOOK: std::sync::OnceLock<LastingFn> = std::sync::OnceLock::new();

/// Installs the hook for the memory of the interner and of other tables.
pub fn set_lasting_hook(hook: LastingFn) {
    let _ = LASTING_HOOK.set(hook);
}

/// `f`, which allocates for the interner or another table of the process.
pub(crate) fn lasting(f: &mut dyn FnMut()) {
    match LASTING_HOOK.get() {
        Some(hook) => hook(f),
        None => f(),
    }
}

/// Installs (or clears) opcache's SHM interned-string hook.
pub fn set_shm_intern_hook(hook: Option<ShmInternFn>) {
    let p = hook.map_or(ptr::null_mut(), |f| f as *mut ());
    SHM_INTERN_HOOK.store(p, AtomicOrdering::Release);
}

/// Byte size of an 8-aligned uncounted `ZStr` block slot for `len` bytes.
#[must_use]
pub const fn uncounted_block_size(len: usize) -> usize {
    8 + exact_size(len)
}

/// Fast `ZStr` hash for `bytes` (top bit set, matches `ZStr::hash`).
#[must_use]
pub fn hash_bytes_fast(bytes: &[u8]) -> u64 {
    hash_slice(bytes)
}

/// Writes an immutable, read-only uncounted `ZStr` block into an 8-aligned
/// `slot` of at least [`uncounted_block_size`]`(bytes.len())` bytes, returning
/// the odd uncounted block pointer (`slot + 1`).
///
/// # Safety
/// `slot` must point to at least `uncounted_block_size(bytes.len())`
/// writable bytes, and be 8-aligned and outlive every `ZStr` referencing the
/// returned block, if one is made of it.
pub unsafe fn write_uncounted_block(slot: *mut u8, bytes: &[u8], hash: u64) -> *mut u8 {
    let len = bytes.len();
    let flags = F_INTERNED | F_PERMANENT | F_STATIC;
    // SAFETY: caller guarantees `slot` holds `8 + exact_size(len)` bytes.
    unsafe {
        let p = slot.add(1);
        wr32(p, 1);
        wr32(p.add(OFF_FLAGS), flags);
        wr64(p.add(OFF_HASH), hash);
        wr64(p.add(OFF_LEN), len as u64);
        wr64(p.add(HDR + area(len) - 8), 0);
        ptr::copy_nonoverlapping(bytes.as_ptr(), p.add(HDR), len);
        p
    }
}

/// Where the bytes of a string begin in its block
/// ([`append_uncounted_block`]).
pub const UNCOUNTED_BLOCK_TEXT: usize = 1 + HDR;

/// Appends the block [`write_uncounted_block`] writes
/// ([`uncounted_block_size`] bytes) to `out`, whose bytes are to be copied
/// to a place where it is 8-aligned, for a string that lives there until the
/// place is given up: unlike a permanent one's, its address must not be kept
/// to stand for it ([`ZStr::is_permanent`] is false).
pub fn append_uncounted_block(out: &mut Vec<u8>, bytes: &[u8], valid_utf8: bool) {
    let at = out.len();
    out.resize(at + uncounted_block_size(bytes.len()), 0);
    let mut flags = F_INTERNED | F_STATIC;
    if valid_utf8 {
        flags |= F_VALID_UTF8;
    }
    // SAFETY: a place of the block's size. (Not aligned: the writes don't
    // ask for it, only the address of a string does, and none is made here.)
    unsafe {
        let p = write_uncounted_block(out[at..].as_mut_ptr(), bytes, hash_slice(bytes));
        wr32(p.add(OFF_FLAGS), flags);
    }
}

/// Reads the byte slice of a live uncounted block previously written by
/// [`write_uncounted_block`].
///
/// # Safety
/// `block` must point to a valid uncounted block for lifetime `'a`.
pub unsafe fn uncounted_block_bytes<'a>(block: *const u8) -> &'a [u8] {
    // SAFETY: caller guarantees `block` is a live uncounted block.
    unsafe {
        let len = len_of(block);
        slice::from_raw_parts(block.add(HDR), len)
    }
}

/// Reads the cached hash of a live uncounted block.
///
/// # Safety
/// `block` must point to a valid uncounted block.
pub unsafe fn uncounted_block_hash(block: *const u8) -> u64 {
    // SAFETY: caller guarantees `block` is a live uncounted block.
    unsafe { rd64(block.add(OFF_HASH)) }
}

/// Wraps an uncounted block pointer as a [`ZStr`].
///
/// # Safety
/// `block` must be an odd uncounted block pointer that outlives the returned
/// `ZStr`.
pub unsafe fn zstr_from_uncounted(block: *mut u8) -> ZStr {
    // SAFETY: caller upholds `ZStr::from_block` invariants.
    unsafe { ZStr::from_block(block) }
}

/// Returns `(hash, bytes)` for every permanent interned string in this
/// thread's interner (`accel_copy_permanent_strings`).
#[must_use]
pub fn permanent_interned_strings() -> Vec<(u64, Vec<u8>)> {
    with_interner(|i| {
        let mut out = Vec::with_capacity(i.perm.len);
        for e in &i.perm.slots {
            if !e.block.is_null() {
                // SAFETY: `e.block` is a live permanent uncounted block.
                let bytes = unsafe { uncounted_block_bytes(e.block) }.to_vec();
                out.push((e.hash, bytes));
            }
        }
        out
    })
}

/// Where the calling thread's permanent strings are, in ascending order.
#[must_use]
pub fn permanent_string_addresses() -> Vec<usize> {
    let mut at: Vec<usize> = with_interner(|i| {
        let blocks = i.perm.slots.iter().map(|e| e.block.addr());
        blocks.filter(|&a| a != 0).collect()
    });
    at.sort_unstable();
    at
}

/// Forgets what is known of strings by their address in opcache's segment,
/// after a restart that clears those interned since its start: other strings
/// may take their places. (The tables here have none of the segment's.)
pub fn forget_shm_string_addresses() {
    lower_cache_clear();
}

#[inline(never)]
fn intern_block(bytes: &[u8], permanent: bool) -> ZStr {
    let h = hash_slice(bytes);
    let p = with_interner(|i| i.intern(h, bytes, permanent));
    // SAFETY: the interner returns an uncounted block.
    unsafe { ZStr::from_block(p) }
}

// The lower-cased copies of uncounted blocks (class, function and constant
// names are interned and looked up lower-cased over and over). Keyed by the
// block's address, which is stable while its scope lives; the copies are
// ordinary counted strings, one reference held here.

const LOWER_SLOTS: usize = 64;

struct LowerCache {
    /// (the block's address, the copy's handle bits); 0 = empty.
    slots: [(usize, usize); LOWER_SLOTS],
}

thread_local! {
    static LOWER: UnsafeCell<LowerCache> = const { UnsafeCell::new(LowerCache { slots: [(0, 0); LOWER_SLOTS] }) };
}

#[inline(always)]
fn lower_slot(p: *const u8) -> usize {
    ((p.addr() as u64).wrapping_mul(MUL) >> 58) as usize
}

/// The handle a cache slot holds, without taking its reference.
#[inline(always)]
unsafe fn held(bits: usize) -> ManuallyDrop<ZStr> {
    // SAFETY: the caller passes the bits of a live counted string.
    ManuallyDrop::new(ZStr(unsafe {
        NonNull::new_unchecked(ptr::with_exposed_provenance_mut(bits))
    }))
}

#[inline(always)]
fn lower_cache_get(p: *const u8) -> Option<ZStr> {
    LOWER.with(|c| {
        // SAFETY: this thread's cache, not re-entered; a stored handle owns
        // one reference to a live string.
        unsafe {
            let (key, bits) = (*c.get()).slots[lower_slot(p)];
            if key != p.addr() {
                return None;
            }
            Some((*held(bits)).clone())
        }
    })
}

fn lower_cache_put(p: *const u8, s: &ZStr) {
    LOWER.with(|c| {
        // SAFETY: as in `lower_cache_get`; the slot's old handle is released.
        unsafe {
            let slot = &mut (*c.get()).slots[lower_slot(p)];
            let kept = ManuallyDrop::new(s.clone());
            let old = std::mem::replace(slot, (p.addr(), kept.0.as_ptr().expose_provenance()));
            if old.1 != 0 {
                drop(ManuallyDrop::into_inner(held(old.1)));
            }
        }
    });
}

/// Frees the lower-cased copies of names: at a request's end, as they lie among
/// its blocks.
pub fn forget_lower_cased_copies() {
    lower_cache_clear();
}

fn lower_cache_clear() {
    LOWER.with(|c| {
        // SAFETY: as in `lower_cache_put`.
        unsafe {
            for slot in &mut (*c.get()).slots {
                let old = std::mem::replace(slot, (0, 0));
                if old.1 != 0 {
                    drop(ManuallyDrop::into_inner(held(old.1)));
                }
            }
        }
    });
}

/// A request's interned strings (`zend_interned_strings_activate` ..
/// `zend_interned_strings_deactivate`).
///
/// While a scope is open, [`ZStr::intern`] puts new strings in the request
/// table. [`leave`](Self::leave) frees them all at once, as php-src does
/// when a request ends. Dropping the scope instead keeps them for the life
/// of the thread.
#[derive(Debug)]
pub struct InternScope {
    _thread: PhantomData<*mut ()>,
}

impl InternScope {
    /// Opens a scope on this thread.
    #[must_use]
    pub fn enter() -> InternScope {
        with_interner(|i| i.depth += 1);
        InternScope {
            _thread: PhantomData,
        }
    }

    /// Closes the scope and frees every string interned in it.
    ///
    /// # Safety
    ///
    /// No [`ZStr`] interned while the scope was open may still exist (a
    /// lower-cased copy handed out by [`ZStr::to_ascii_lowercase`] of one is
    /// an ordinary counted string and may). php-src has the same rule:
    /// nothing that outlives the request may hold a request string.
    pub unsafe fn leave(self) {
        with_interner(|i| {
            i.depth = i.depth.saturating_sub(1);
            if i.depth == 0 {
                i.release_request();
            }
        });
        std::mem::forget(self);
    }
}

impl Drop for InternScope {
    fn drop(&mut self) {
        with_interner(|i| {
            i.depth = i.depth.saturating_sub(1);
            if i.depth == 0 {
                i.keep_request();
            }
        });
    }
}

// ---------------------------------------------------------------------------
// Strings built at compile time
// ---------------------------------------------------------------------------

/// The memory of a string built at compile time: a pad byte, the header (so
/// at an odd address), the bytes, zeros.
#[repr(C, align(8))]
#[derive(Debug)]
pub struct StaticStr<const N: usize>(pub [u8; N]);

/// The array size of a [`StaticStr`] for `len` bytes.
#[must_use]
pub const fn static_len(len: usize) -> usize {
    8 + exact_size(len)
}

/// Builds a [`StaticStr`]: interned, permanent, hash computed.
///
/// # Panics
///
/// At compile time, when `N` is not [`static_len`] of the bytes.
#[must_use]
pub const fn static_str<const N: usize>(s: &[u8]) -> StaticStr<N> {
    assert!(N == static_len(s.len()));
    let mut b = [0u8; N];
    let mut flags = F_INTERNED | F_PERMANENT | F_STATIC | F_LOWER | F_VALID_UTF8;
    let mut i = 0;
    while i < s.len() {
        b[1 + HDR + i] = s[i];
        if s[i].is_ascii_uppercase() {
            flags &= !F_LOWER;
        }
        if !s[i].is_ascii() {
            flags &= !F_VALID_UTF8;
        }
        i += 1;
    }
    let rc = 1u32.to_ne_bytes();
    let fl = flags.to_ne_bytes();
    let h = hash_const(s).to_ne_bytes();
    let len = (s.len() as u64).to_ne_bytes();
    let mut i = 0;
    while i < 4 {
        b[1 + i] = rc[i];
        b[1 + OFF_FLAGS + i] = fl[i];
        i += 1;
    }
    let mut i = 0;
    while i < 8 {
        b[1 + OFF_HASH + i] = h[i];
        b[1 + OFF_LEN + i] = len[i];
        i += 1;
    }
    StaticStr(b)
}

/// For [`zstr!`]: a `&str` or byte-string literal as bytes.
#[doc(hidden)]
#[derive(Debug)]
pub struct Lit<T>(pub T);
impl Lit<&'static str> {
    #[must_use]
    pub const fn bytes(self) -> &'static [u8] {
        self.0.as_bytes()
    }
}
impl<const N: usize> Lit<&'static [u8; N]> {
    #[must_use]
    pub const fn bytes(self) -> &'static [u8] {
        self.0
    }
}

/// A [`ZStr`](crate::string::ZStr) of a literal, built at compile time: no
/// allocation, no hashing and no interning lookup at run time. `zstr!("name")`
/// or `zstr!(b"bytes")`.
#[macro_export]
macro_rules! zstr {
    ($s:expr) => {{
        const __ZSTR_BYTES: &[u8] = $crate::string::Lit($s).bytes();
        const __ZSTR_N: usize = $crate::string::static_len(__ZSTR_BYTES.len());
        static __ZSTR_STATIC: $crate::string::StaticStr<__ZSTR_N> =
            $crate::string::static_str::<__ZSTR_N>(__ZSTR_BYTES);
        const __ZSTR: $crate::string::ZStr = $crate::string::ZStr::from_static(&__ZSTR_STATIC);
        __ZSTR
    }};
}

static EMPTY_STATIC: StaticStr<{ static_len(0) }> = static_str(b"");

static ONE_BYTE_STATICS: [StaticStr<{ static_len(1) }>; 256] = {
    let mut t = [const { StaticStr([0u8; static_len(1)]) }; 256];
    let mut i = 0;
    while i < 256 {
        t[i] = static_str(&[i as u8]);
        i += 1;
    }
    t
};

// ---------------------------------------------------------------------------
// Exact fill (`ZEND_ROPE_END`)
// ---------------------------------------------------------------------------

/// The writer [`ZStr::fill_exact`] hands its `fill`: the parts are copied
/// one after another into a string whose length is known, with no growth
/// and no capacity to keep (the `memcpy`s of `ZEND_ROPE_END`). Only
/// [`ZStr::fill_exact`] makes one, and its closure is generic over the
/// lifetime, so a filler never outlives or trades places with the buffer
/// it writes.
pub struct ZStrFill<'a> {
    /// Where the next byte goes.
    at: *mut u8,
    /// The bytes still to write.
    left: usize,
    _buf: PhantomData<&'a mut &'a mut [u8]>,
}

impl std::fmt::Debug for ZStrFill<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ZStrFill")
            .field("left", &self.left)
            .finish_non_exhaustive()
    }
}

#[cold]
#[inline(never)]
fn fill_overflow() -> ! {
    panic!("ZStr::fill_exact: the parts are longer than the string");
}

impl ZStrFill<'_> {
    /// Appends `b`.
    ///
    /// # Panics
    /// When `b` is longer than the bytes still to write.
    #[inline(always)]
    pub fn push(&mut self, b: &[u8]) {
        let n = b.len();
        if n > self.left {
            fill_overflow();
        }
        // SAFETY: `at` has `left` >= `n` writable bytes, which `b` (a
        // borrowed slice) does not overlap.
        unsafe {
            copy_bytes(b.as_ptr(), self.at, n);
            self.at = self.at.add(n);
        }
        self.left -= n;
    }

    /// Appends one byte.
    ///
    /// # Panics
    /// When the string is full.
    #[inline(always)]
    pub fn push_byte(&mut self, c: u8) {
        if self.left == 0 {
            fill_overflow();
        }
        // SAFETY: `at` has at least one writable byte.
        unsafe {
            *self.at = c;
            self.at = self.at.add(1);
        }
        self.left -= 1;
    }

    /// Fills the rest of the string with `b` (`memset` of the tail: the
    /// one-byte input of `str_repeat`).
    #[inline(always)]
    pub fn fill_rest(&mut self, b: u8) {
        // SAFETY: `at` has `left` writable bytes.
        unsafe {
            ptr::write_bytes(self.at, b, self.left);
            self.at = self.at.add(self.left);
        }
        self.left = 0;
    }

    /// Appends the decimal text of `n` (`smart_str_append_long`).
    ///
    /// # Panics
    /// When the text is longer than the bytes still to write.
    #[inline]
    pub fn push_long(&mut self, n: i64) {
        let mut buf = [0u8; LONG_MAX_LEN];
        self.push(format_long(n, &mut buf));
    }

    /// The bytes still to write.
    #[inline(always)]
    #[must_use]
    pub fn remaining(&self) -> usize {
        self.left
    }

    /// Zeroes the bytes nobody wrote.
    #[cold]
    #[inline(never)]
    fn zero_rest(&mut self) {
        // SAFETY: `at` has `left` writable bytes.
        unsafe {
            ptr::write_bytes(self.at, 0, self.left);
            self.at = self.at.add(self.left);
        }
        self.left = 0;
    }
}

// ---------------------------------------------------------------------------
// Builder (`smart_str`)
// ---------------------------------------------------------------------------

/// A string under construction (`smart_str`): bytes are appended into the
/// block the finished [`ZStr`] keeps, so [`finish`](Self::finish) copies
/// nothing.
pub struct ZStrBuilder {
    /// The block, or null before the first allocation.
    block: *mut u8,
    len: usize,
    /// Content bytes the block has room for (its size less header and NUL).
    cap: usize,
}

impl ZStrBuilder {
    /// An empty builder; nothing is allocated until bytes arrive.
    #[inline(always)]
    #[must_use]
    pub const fn new() -> ZStrBuilder {
        ZStrBuilder {
            block: ptr::null_mut(),
            len: 0,
            cap: 0,
        }
    }

    /// A builder with room for `n` bytes: one block of the size class that
    /// holds them (`zend_string_safe_alloc`'s bin for up to
    /// `ZEND_MM_MAX_SMALL_SIZE` bytes), not the 64-byte floor a first
    /// [`push_bytes`](Self::push_bytes) takes.
    #[must_use]
    pub fn with_capacity(n: usize) -> ZStrBuilder {
        let mut b = ZStrBuilder::new();
        if n > INLINE_MAX || !INLINE_SHORT {
            if n > MAX_LEN {
                too_long();
            }
            // A size class, as `finish` and `grow` expect of the block.
            let size = class_size(class_for((HDR + n + 1).max(40)));
            // SAFETY: `size` is a size class, a non-zero multiple of 8; the
            // header is written when the string is finished.
            b.block = unsafe { raw_alloc(size) };
            b.cap = size - HDR - 1;
        }
        b
    }

    #[inline(always)]
    #[must_use]
    pub fn len(&self) -> usize {
        self.len
    }

    #[inline(always)]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The bytes so far.
    #[inline]
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        if self.block.is_null() {
            return &[];
        }
        // SAFETY: `len` bytes of the block's area are initialised.
        unsafe { slice::from_raw_parts(self.block.add(HDR), self.len) }
    }

    #[inline(never)]
    fn grow(&mut self, extra: usize) {
        self.grow_by(extra, true);
    }

    /// Moves the bytes to a block with room for `extra` more: half as large
    /// again as the current one when `amortised`, else the smallest that
    /// fits.
    fn grow_by(&mut self, extra: usize, amortised: bool) {
        let Some(need) = self.len.checked_add(extra) else {
            too_long()
        };
        if need > MAX_LEN {
            too_long();
        }
        let old = if self.block.is_null() {
            0
        } else {
            HDR + self.cap + 1
        };
        let want = if amortised {
            (HDR + need + 1).max(old + old / 2)
        } else {
            HDR + need + 1
        };
        // A large exact reservation gets the page-rounded size php-src's
        // large and huge blocks have (`zend_mm_alloc_pages`/`_huge`), not
        // the next size class: the room for later appends would show in
        // `memory_get_usage()` and the peak. `finish` trims such a block,
        // which is no size class, to exact (from 256 KiB on, where that
        // shrink is cheap beside the bytes written).
        let size = if !amortised && want > EXACT_RESERVE_MIN {
            want.next_multiple_of(4096)
        } else {
            class_size(class_for(want.max(64)))
        };
        // SAFETY: a first block is allocated, a later one moved; the header
        // is written when the string is finished.
        unsafe {
            self.block = if self.block.is_null() {
                raw_alloc(size)
            } else {
                let q = alloc::realloc(self.block, Layout::from_size_align_unchecked(old, 8), size);
                if q.is_null() {
                    out_of_memory();
                }
                q
            };
        }
        self.cap = size - HDR - 1;
    }

    /// The bytes the current block holds without growing.
    #[inline(always)]
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.cap
    }

    /// Room for `additional` more bytes, grown as appending grows it.
    pub fn reserve(&mut self, additional: usize) {
        if additional > self.cap - self.len {
            self.grow_by(additional, true);
        }
    }

    /// Room for `additional` more bytes in the smallest block that has it
    /// (`smart_str_alloc` with a caller-chosen size).
    pub fn reserve_exact(&mut self, additional: usize) {
        if additional > self.cap - self.len {
            self.grow_by(additional, false);
        }
    }

    /// The free room after the bytes, for a caller that writes it itself
    /// ([`advance`](Self::advance)).
    #[inline]
    pub fn spare(&mut self) -> &mut [std::mem::MaybeUninit<u8>] {
        if self.block.is_null() {
            return &mut [];
        }
        // SAFETY: the block has `cap` content bytes, `len` of them used.
        unsafe {
            slice::from_raw_parts_mut(self.block.add(HDR + self.len).cast(), self.cap - self.len)
        }
    }

    /// Counts the first `n` bytes of [`spare`](Self::spare) in.
    ///
    /// # Safety
    /// They are within it and initialised.
    #[inline]
    pub unsafe fn advance(&mut self, n: usize) {
        debug_assert!(n <= self.cap - self.len);
        self.len += n;
    }

    /// Drops the bytes from `len` on (`ZSTR_LEN(buf->s) = len`).
    #[inline]
    pub fn truncate(&mut self, len: usize) {
        if len < self.len {
            self.len = len;
        }
    }

    /// Removes and returns the last byte.
    #[inline]
    pub fn pop(&mut self) -> Option<u8> {
        let last = self.as_bytes().last().copied()?;
        self.len -= 1;
        Some(last)
    }

    /// `smart_str_appendl`.
    #[inline(always)]
    pub fn push_bytes(&mut self, b: &[u8]) {
        if b.len() > self.cap - self.len {
            self.grow(b.len());
        }
        // SAFETY: the block has room for `b` after `len`.
        unsafe { copy_bytes(b.as_ptr(), self.block.add(HDR + self.len), b.len()) };
        self.len += b.len();
    }

    /// `smart_str_appendc`.
    #[inline(always)]
    pub fn push(&mut self, c: u8) {
        if self.len == self.cap {
            self.grow(1);
        }
        // SAFETY: the block has room for one byte after `len`.
        unsafe { *self.block.add(HDR + self.len) = c };
        self.len += 1;
    }

    /// `smart_str_append_long`.
    #[inline]
    pub fn push_long(&mut self, n: i64) {
        let mut buf = [0u8; LONG_MAX_LEN];
        self.push_bytes(format_long(n, &mut buf));
    }

    /// `smart_str_extract`: the string. The block is kept as it is unless
    /// more than half of it is unused.
    #[must_use]
    pub fn finish(self) -> ZStr {
        self.finish_with(false)
    }

    /// `smart_str_extract` after `smart_str_trim_to_size`: the block is cut
    /// to the string's exact size, so the room it grew into is neither
    /// kept nor counted by `memory_get_usage()`.
    #[must_use]
    pub fn finish_trimmed(self) -> ZStr {
        self.finish_with(true)
    }

    fn finish_with(self, trim: bool) -> ZStr {
        let me = ManuallyDrop::new(self);
        let (p, len) = (me.block, me.len);
        if p.is_null() {
            return if INLINE_SHORT {
                ZStr::from_bits(inline_bits(0, 0, 0))
            } else {
                ZStr::empty()
            };
        }
        let size = HDR + me.cap + 1;
        // SAFETY: `p` is a block of `size` bytes with `len` content bytes.
        unsafe {
            if INLINE_SHORT && len <= INLINE_MAX {
                let bits = inline_from(p.add(HDR), len, 0);
                alloc::dealloc(p, Layout::from_size_align_unchecked(size, 8));
                return ZStr::from_bits(bits);
            }
            let exact = exact_size(len);
            // A block that is no size class (an exact huge reservation)
            // cannot record its capacity: it is trimmed to the exact size.
            let classless = size > EXACT_RESERVE_MIN && class_size(class_for(size)) != size;
            let (p, size) = if exact * 2 < size || ((trim || classless) && exact < size) {
                let q = alloc::realloc(p, Layout::from_size_align_unchecked(size, 8), exact);
                if q.is_null() {
                    out_of_memory();
                }
                (q, exact)
            } else {
                (p, size)
            };
            ptr::write_bytes(p.add(HDR + len), 0, size - HDR - len);
            let k = if size == exact { 0 } else { class_for(size) };
            wr64(p, 1 | u64::from(k << CAP_SHIFT) << 32);
            // No hash yet: the field holds the capacity, for a later `.=`.
            wr64(p.add(OFF_HASH), extend_capacity(size) as u64);
            wr64(p.add(OFF_LEN), len as u64);
            ZStr::from_block(p)
        }
    }
}

impl Default for ZStrBuilder {
    fn default() -> ZStrBuilder {
        ZStrBuilder::new()
    }
}

impl Drop for ZStrBuilder {
    fn drop(&mut self) {
        if !self.block.is_null() {
            // SAFETY: the block was allocated with this size.
            unsafe {
                alloc::dealloc(
                    self.block,
                    Layout::from_size_align_unchecked(HDR + self.cap + 1, 8),
                );
            }
        }
    }
}

impl fmt::Debug for ZStrBuilder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ZStrBuilder(\"{}\")", self.as_bytes().escape_ascii())
    }
}

impl fmt::Write for ZStrBuilder {
    #[inline]
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.push_bytes(s.as_bytes());
        Ok(())
    }
}

impl std::io::Write for ZStrBuilder {
    #[inline]
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.push_bytes(b);
        Ok(b.len())
    }
    #[inline]
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    /// A string is true or false whatever holds it, and the short ones that
    /// were blocks of their own are in the word once interned.
    #[test]
    fn truth_of_strings_in_words_and_blocks() {
        use super::ZStr;
        for s in [
            "",
            "0",
            "00",
            "a",
            "0.0",
            " ",
            "1234567",
            "12345678",
            "a longer string",
        ] {
            let want = !(s.is_empty() || s == "0");
            let mut long = ZStr::new([s, "a longer string"].concat());
            long.truncate(s.len());
            assert_eq!(long.as_bytes(), s.as_bytes());
            for z in [
                ZStr::new(s),
                ZStr::intern(s),
                ZStr::intern_permanent(s),
                long.clone(),
                long.into_interned(),
            ] {
                assert_eq!(z.truth(), want, "{s:?}");
            }
        }
    }

    /// The in-place writer against the buffered one, at every digit count
    /// and sign, the extremes included.
    #[test]
    fn write_long_exact_matches_format_long() {
        let mut cases = vec![0, i64::MIN, i64::MAX, i64::MIN + 1];
        let mut p: i64 = 1;
        for _ in 0..19 {
            for d in [-1, 0, 1] {
                cases.extend([p + d, -(p + d)]);
            }
            p = p.saturating_mul(10);
        }
        for n in cases {
            let mut buf = [0u8; LONG_MAX_LEN];
            let want = format_long(n, &mut buf).to_vec();
            let mut got = vec![0u8; long_str_len(n)];
            write_long_exact(n, &mut got);
            assert_eq!(got, want, "{n}");
        }
    }

    use super::*;

    /// xorshift: the tests need arbitrary but repeatable bytes.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn bytes(&mut self, len: usize) -> Vec<u8> {
            (0..len).map(|_| (self.next() >> 24) as u8).collect()
        }
        fn text(&mut self, len: usize) -> Vec<u8> {
            const A: &[u8] = b"abcXYZ_\\09 mnoPQR";
            (0..len)
                .map(|_| A[(self.next() % A.len() as u64) as usize])
                .collect()
        }
    }

    const LENS: [usize; 32] = [
        0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 15, 16, 17, 23, 24, 25, 31, 32, 33, 39, 40, 41, 47, 48, 64,
        65, 127, 128, 129, 255, 300, 5000,
    ];

    /// The invariants every string must hold.
    fn check(s: &ZStr) {
        if s.is_inline() {
            assert!(s.len() <= INLINE_MAX);
            // Canonical: nothing above the length.
            let v = (s.bits() as u64) >> 8;
            assert_eq!(v >> (s.len() * 8), 0);
            return;
        }
        assert!(
            !INLINE_SHORT || s.len() > INLINE_MAX,
            "short string in a block"
        );
        // SAFETY: `s` is not in-word, so it points to a live block, all of
        // which (to its size) is readable.
        unsafe {
            let p = s.0.as_ptr();
            let len = len_of(p);
            let end = if s.is_counted() {
                block_size(p)
            } else {
                exact_size(len)
            };
            for i in HDR + len..end {
                assert_eq!(*p.add(i), 0, "byte {i} past the length is not zero");
            }
            assert_eq!(!s.is_counted(), p.addr() & 1 == 1);
            let h = rd64(p.add(OFF_HASH)) as i64;
            if s.is_counted() {
                // No hash, a hash, or the capacity.
                assert!(
                    h <= 0 || h as usize == extend_capacity(end),
                    "hash field {h} of a block of {end}"
                );
            } else {
                assert!(h < 0, "an uncounted block has its hash");
            }
        }
    }

    #[test]
    fn round_trip_and_equality() {
        let mut r = Rng(0x1234_5678_9abc_def1);
        for len in LENS {
            let b = r.bytes(len);
            let s = ZStr::new(&b);
            check(&s);
            assert_eq!(s.as_bytes(), &b[..]);
            assert_eq!(s.len(), len);
            assert_eq!(s.is_empty(), len == 0);
            let t = ZStr::from(b.clone());
            check(&t);
            assert_eq!(s, t);
            assert_eq!(s.hash_value(), t.hash_value());
            assert_eq!(s.hash_value(), s.hash_value());
            assert_ne!(s.hash_value(), 0);
            assert!(s == b[..]);
            assert!(s.eq_bytes(&b));
            // Every single-byte change is seen, by the handle and by the slice.
            for at in (0..len.min(140)).chain(len.saturating_sub(40)..len) {
                let mut c = b.clone();
                c[at] ^= 0x40;
                let u = ZStr::new(&c);
                assert_ne!(s, u, "len {len} byte {at}");
                assert!(!s.eq_bytes(&c), "len {len} byte {at}");
                assert_ne!(s.hash_value(), u.hash_value(), "len {len} byte {at}");
            }
            let mut longer = b.clone();
            longer.push(0);
            assert_ne!(s, ZStr::new(&longer));
            assert!(!s.eq_bytes(&longer));
            assert_ne!(s.hash_value(), ZStr::new(&longer).hash_value());
            if len > 0 {
                assert!(!s.eq_bytes(&b[..len - 1]));
            }
        }
    }

    #[test]
    fn hash_of_block_slice_and_const_agree() {
        let mut r = Rng(7);
        for len in (0..80).chain(LENS) {
            let b = r.bytes(len);
            if !INLINE_SHORT || len > INLINE_MAX {
                assert_eq!(ZStr::new(&b).hash_value(), hash_slice(&b), "len {len}");
            }
            assert_eq!(hash_slice(&b), hash_const(&b), "len {len}");
            assert_eq!(hash_slice_soft(&b), hash_const(&b), "len {len}");
        }
        // The table step and the build's step are the instruction's.
        for w in [0u64, 1, 0xdead_beef_0bad_f00d, u64::MAX] {
            for c in [0u32, 1, SEED, u32::MAX] {
                assert_eq!(crc::word_soft(c, w), crc::word_const(c, w));
                assert_eq!(crc::word(c, w), crc::word_const(c, w));
            }
        }
        // CRC-32C("123456789") = 0xE3069283 with the usual inversions.
        let d = b"123456789";
        let c = crc::word_const(!0u32, u64::from_le_bytes(d[..8].try_into().unwrap()));
        let mut x = u64::from(c) ^ u64::from(d[8]);
        for _ in 0..8 {
            x = (x >> 1) ^ (0x82F6_3B78 & 0u64.wrapping_sub(x & 1));
        }
        assert_eq!(!(x as u32), 0xE306_9283);
    }

    #[test]
    fn djbx33a_is_php_srcs() {
        // zend_inline_hash_func("") and of ASCII strings, from the definition.
        assert_eq!(zend_hash_bytes(b""), 5381 | TOP);
        let naive = |s: &[u8]| {
            s.iter().fold(5381u64, |h, &b| {
                h.wrapping_mul(33).wrapping_add(u64::from(b))
            }) | TOP
        };
        for s in [
            &b"a"[..],
            b"ab",
            b"abc",
            b"abcd",
            b"hello world",
            b"0123456789abcdefghij",
        ] {
            assert_eq!(zend_hash_bytes(s), naive(s));
        }
    }

    #[test]
    fn refcounts() {
        let s = ZStr::new("a string long enough for a block");
        assert_eq!(s.refcount(), 1);
        assert!(!s.is_interned());
        assert!(s.is_counted());
        let t = s.clone();
        assert_eq!(s.refcount(), 2);
        assert!(ZStr::ptr_eq(&s, &t));
        drop(t);
        assert_eq!(s.refcount(), 1);
        let i = ZStr::intern("an interned string, long enough");
        assert!(i.is_interned());
        assert!(!i.is_counted());
        assert_eq!(i.refcount(), 1);
        let j = i.clone();
        assert_eq!(j.refcount(), 1);
        assert!(ZStr::ptr_eq(
            &i,
            &ZStr::intern("an interned string, long enough")
        ));
        assert_eq!(i, ZStr::new("an interned string, long enough"));
        assert_eq!(
            i.hash_value(),
            ZStr::new("an interned string, long enough").hash_value()
        );
        check(&i);
    }

    #[test]
    fn short_strings() {
        let e = ZStr::empty();
        assert!(e.is_interned() && e.is_empty());
        assert_eq!(e, ZStr::new(""));
        assert!(ZStr::new("").is_empty());
        assert!(!ZStr::new("a").is_empty());
        assert_eq!(ZStr::default(), e);
        for c in [0u8, b'a', 0x7f, 0x80, 0xff] {
            let s = ZStr::from_byte(c);
            assert_eq!(s.as_bytes(), &[c]);
            assert!(s.is_interned());
            assert!(!s.is_empty());
            assert_eq!(s, ZStr::new([c]));
            assert_eq!(s.hash_value(), ZStr::new([c]).hash_value());
            check(&s);
        }
        let lit = ZStr::intern(b"literal");
        let run = ZStr::new(b"literal".to_vec());
        assert!(lit.is_interned());
        assert!(!run.is_interned());
        assert_eq!(lit, run);
        assert_eq!(lit.hash_value(), run.hash_value());
        assert!(ZStr::ptr_eq(&lit, &ZStr::intern(b"literal")));
        assert!(ZStr::ptr_eq(&run, &run.clone()));
    }

    #[test]
    fn set_byte_past_the_end_pads_with_spaces() {
        for old in [0usize, 1, 7, 8, 30, 300] {
            for i in [0usize, 1, 9, 255, 256, 257, 600, 100_000, 3_000_000] {
                for shared in [false, true] {
                    let start = vec![b'a'; old];
                    let mut want = start.clone();
                    if i >= want.len() {
                        want.resize(i + 1, b' ');
                    }
                    want[i] = b'x';
                    let mut s = ZStr::new(&start);
                    let other = shared.then(|| s.clone());
                    s.set_byte(i, b'x');
                    assert!(s.as_bytes() == want, "{old} {i} {shared}");
                    // Still a string to append to, with a hash of its own.
                    s.append(b"tail");
                    want.extend_from_slice(b"tail");
                    assert!(s == ZStr::new(&want), "{old} {i} {shared}");
                    assert_eq!(s.hash_value(), ZStr::new(&want).hash_value());
                    if let Some(o) = other {
                        assert_eq!(o.as_bytes(), start);
                    }
                }
            }
        }
    }

    #[test]
    fn concat_and_append() {
        let mut r = Rng(99);
        for la in [0usize, 1, 3, 4, 7, 8, 13, 16, 40] {
            for lb in [0usize, 1, 3, 4, 7, 8, 13, 16, 40] {
                let (a, b) = (r.bytes(la), r.bytes(lb));
                let want: Vec<u8> = [&a[..], &b[..]].concat();
                let s = ZStr::concat(&a, &b);
                check(&s);
                assert_eq!(s.as_bytes(), &want[..]);
                assert_eq!(s, ZStr::new(&want));
                let (za, zb) = (ZStr::new(&a), ZStr::new(&b));
                let t = ZStr::concat_str(&za, &zb);
                check(&t);
                assert_eq!(t, s);
                assert_eq!(t.hash_value(), s.hash_value());
                let three = ZStr::concat3(&a, &b, &a);
                check(&three);
                assert_eq!(three.as_bytes(), &[&a[..], &b[..], &a[..]].concat()[..]);
                let mut t = ZStr::new(&a);
                let keep = t.clone();
                t.append(&b);
                check(&t);
                assert_eq!(t.as_bytes(), &want[..]);
                assert_eq!(
                    keep.as_bytes(),
                    &a[..],
                    "an append must not change another holder"
                );
                let mut u = ZStr::intern(&a);
                u.append_str(&zb);
                check(&u);
                assert_eq!(u.as_bytes(), &want[..]);
                let mut v = ZStr::new(&a);
                v.append_str(&zb);
                v.append_str(&za);
                check(&v);
                assert_eq!(v.as_bytes(), &[&a[..], &b[..], &a[..]].concat()[..]);
                // Hashing between appends takes the capacity out of the
                // hash field; the next append finds it again.
                let h = v.hash_value();
                assert_eq!(h, ZStr::new(v.as_bytes()).hash_value());
                v.append(b"!");
                v.append(b"?");
                check(&v);
                assert_eq!(v.as_bytes(), &[&a[..], &b[..], &a[..], b"!?"].concat()[..]);
                assert_eq!(v.hash_value(), ZStr::new(v.as_bytes()).hash_value());
            }
        }
    }

    #[test]
    fn append_loop_grows_in_place() {
        let mut model = Vec::new();
        let mut s = ZStr::new("");
        let mut r = Rng(5);
        let mut moves = 0;
        let mut last = 0usize;
        for i in 0..5000 {
            let piece = r.bytes(i % 9);
            model.extend_from_slice(&piece);
            s.append(&piece);
            if !s.is_inline() && s.bits() != last {
                moves += 1;
                last = s.bits();
            }
            if i % 97 == 0 {
                check(&s);
                assert_eq!(s.as_bytes(), &model[..]);
                assert_eq!(s.hash_value(), ZStr::new(&model).hash_value());
            }
        }
        assert_eq!(s.as_bytes(), &model[..]);
        check(&s);
        // 20 kB appended a few bytes at a time: a handful of moves.
        assert!(moves < 40, "{moves} reallocations");
    }

    #[test]
    fn make_mut_separates() {
        for text in ["tiny", "a string that needs a block"] {
            let a = ZStr::new(text);
            let mut b = a.clone();
            let h = a.hash_value();
            b.make_mut()[0] = b'X';
            assert_eq!(a.as_bytes(), text.as_bytes());
            assert_eq!(b.as_bytes()[0], b'X');
            assert_ne!(a, b);
            assert_eq!(a.hash_value(), h);
            assert_eq!(b.hash_value(), ZStr::new(b.as_bytes()).hash_value());
            let mut i = ZStr::intern(text);
            i.make_mut()[1] = b'!';
            assert_eq!(ZStr::intern(text).as_bytes(), text.as_bytes());
            assert!(!i.is_interned());
            check(&b);
            check(&i);
        }
        let mut t = ZStr::new("truncate me down to a few bytes");
        t.truncate(3);
        check(&t);
        assert_eq!(t.as_bytes(), b"tru");
        // `zend_string_truncate` keeps a block whose bin still holds
        // `len + 32` bytes and moves it to the bin that does otherwise: 200
        // bytes (bin 256) to 190 (222 bytes: bin 224) and to 100 (bin 160);
        // a longer length leaves the string as it is.
        for (to, bin) in [(190usize, 224usize), (100, 160), (300, 256)] {
            let mut u = ZStr::from(&vec![b'u'; 200][..]);
            u.truncate(to);
            check(&u);
            assert_eq!(u.len(), to.min(200));
            // SAFETY: a counted string's block.
            assert_eq!(charged(unsafe { block_size(u.0.as_ptr()) }), bin, "{to}");
        }
    }

    #[test]
    fn lowercase() {
        let mut r = Rng(3);
        for len in LENS {
            let b = r.text(len);
            let want = b.to_ascii_lowercase();
            for s in [ZStr::new(&b), ZStr::intern(&b)] {
                let l = s.to_ascii_lowercase();
                check(&l);
                assert_eq!(l.as_bytes(), &want[..], "len {len}");
                if b == want {
                    assert!(ZStr::ptr_eq(&l, &s), "already lower case: the same string");
                }
                // Again: the flag or the cache answers.
                assert_eq!(s.to_ascii_lowercase().as_bytes(), &want[..]);
                assert_eq!(l.to_ascii_lowercase().as_bytes(), &want[..]);
                assert!(s.eq_ignore_case(&l));
                assert_eq!(
                    s.to_ascii_uppercase().as_bytes(),
                    &b.to_ascii_uppercase()[..]
                );
            }
        }
        // Every byte value, in a block and in the word.
        let all: Vec<u8> = (0..=255u8).collect();
        assert_eq!(
            ZStr::new(&all).to_ascii_lowercase().as_bytes(),
            &all.to_ascii_lowercase()[..]
        );
        for c in 0..=255u8 {
            assert_eq!(
                ZStr::new([c, c]).to_ascii_lowercase().as_bytes(),
                [c, c].to_ascii_lowercase()
            );
            // One letter at each place of a block whose area ends in a
            // lone word.
            for at in 0..20 {
                let mut b = *b"lower case and digit";
                b[at] = c;
                assert_eq!(
                    ZStr::new(b).to_ascii_lowercase().as_bytes(),
                    b.to_ascii_lowercase()
                );
            }
        }
        assert_eq!(
            ZStr::new("\u{c9}A[`{@Z").to_ascii_lowercase().as_bytes(),
            "\u{c9}a[`{@z".as_bytes()
        );
    }

    #[test]
    fn comparisons() {
        assert_eq!(binary_strcmp(b"a", b"b"), -1);
        assert_eq!(binary_strcmp(b"b", b"a"), 1);
        assert_eq!(binary_strcmp(b"ab", b"a"), 1);
        assert_eq!(binary_strcmp(b"", b""), 0);
        assert_eq!(binary_strcasecmp(b"Hello", b"hELLO"), 0);
        assert_eq!(
            binary_strcasecmp(b"Hello World!", b"hello worlD?"),
            i32::from(b'!') - i32::from(b'?')
        );
        assert_eq!(binary_strcasecmp(b"abcdefgh1", b"ABCDEFGH2"), -1);
        assert_eq!(binary_strcasecmp(b"abc", b"ABCD"), -1);
        assert_eq!(binary_strcasecmp(b"", b"a"), -1);
        assert_eq!(
            binary_strcasecmp(b"[", b"{"),
            i32::from(b'[') - i32::from(b'{')
        );
        assert_eq!(
            binary_strcasecmp(b"abcdefghiJ", b"abcdefghIk"),
            i32::from(b'j') - i32::from(b'k')
        );
        assert_eq!(binary_strcasecmp(b"\xffa", b"\x01a"), 0xff - 1);
        // Against the definition, at every length and difference position.
        let mut r = Rng(21);
        for len in 0..40 {
            let a = r.text(len);
            assert_eq!(binary_strcasecmp(&a, &a.to_ascii_uppercase()), 0);
            for at in 0..len {
                let mut b = a.to_ascii_uppercase();
                b[at] = b'#';
                let want = i32::from(a[at].to_ascii_lowercase()) - i32::from(b'#');
                assert_eq!(binary_strcasecmp(&a, &b), want, "len {len} at {at}");
            }
        }
        assert!(eq_ignore_ascii_case(b"Content-Type", b"content-type"));
        assert!(ZStr::new("abc") < ZStr::new("abd"));
        assert!(ZStr::new("abc") < ZStr::new("abcd"));
        assert!(ZStr::new("a longer string one") < ZStr::new("a longer string two"));
    }

    #[test]
    fn longs() {
        let mut buf = [0u8; LONG_MAX_LEN];
        for n in [
            0i64,
            7,
            9,
            10,
            42,
            99,
            100,
            12345,
            -1,
            -10,
            1_234_567,
            12_345_678,
            i64::MAX,
            i64::MIN,
        ] {
            assert_eq!(format_long(n, &mut buf), n.to_string().as_bytes());
            let s = ZStr::from_long(n);
            check(&s);
            assert_eq!(s.as_bytes(), n.to_string().as_bytes());
            assert!(s.is_valid_utf8());
        }
        assert!(ZStr::from_long(5).is_interned());
    }

    #[test]
    fn builder() {
        use std::fmt::Write as _;
        let mut r = Rng(11);
        for total in [0usize, 3, 7, 8, 60, 61, 300, 9000] {
            let mut b = ZStrBuilder::new();
            let mut model = Vec::new();
            while model.len() < total {
                let want = 1 + (r.next() % 13) as usize;
                let piece = r.bytes((total - model.len()).min(want));
                b.push_bytes(&piece);
                model.extend_from_slice(&piece);
                assert_eq!(b.as_bytes(), &model[..]);
            }
            let s = b.finish();
            check(&s);
            assert_eq!(s.as_bytes(), &model[..]);
            assert_eq!(s, ZStr::new(&model));
            assert_eq!(s.hash_value(), ZStr::new(&model).hash_value());
            let mut t = s.clone();
            t.append(b"more");
            assert_eq!(s.as_bytes(), &model[..]);
            check(&t);
        }
        // A finished string is appended to in the room the builder left.
        let mut b = ZStrBuilder::new();
        b.push_bytes(b"a builder's string");
        let mut s = b.finish();
        let at = s.bits();
        s.append(b", appended to");
        check(&s);
        assert_eq!(s.as_bytes(), b"a builder's string, appended to");
        assert_eq!(s.bits(), at);
        let mut b = ZStrBuilder::with_capacity(16);
        write!(b, "{}-{}", "id", 42).unwrap();
        b.push(b'/');
        b.push_long(-7);
        assert_eq!(b.finish().as_bytes(), b"id-42/-7");
    }

    #[test]
    fn repeat_is_the_slices_repeat() {
        for unit in [&b""[..], b"a", b"ab", b"abc", b"0123456789", &[0, 255]] {
            for times in [0, 1, 2, 3, 5, 8, 31, 100, 4097] {
                let s = ZStr::repeat(unit, times);
                assert_eq!(s.as_bytes(), unit.repeat(times), "{unit:?} x {times}");
            }
        }
    }

    #[test]
    fn build_and_concat_all() {
        let s = ZStr::build(12, |b| b.copy_from_slice(b"hello, world"));
        check(&s);
        assert_eq!(s.as_bytes(), b"hello, world");
        assert_eq!(
            ZStr::build(3, |b| b.copy_from_slice(b"abc")),
            ZStr::new("abc")
        );
        assert_eq!(
            ZStr::concat_all(&[b"a", b"", b"bcdefgh", b"ij"]).as_bytes(),
            b"abcdefghij"
        );
    }

    #[test]
    fn bins_table() {
        for len in 0..=BIN_MAX_LEN {
            let (size, k) = (BINS[len >> 3] & 0xffff, BINS[len >> 3] >> CAP_SHIFT);
            let exact = exact_size(len);
            if exact == 32 {
                assert_eq!((size, k), (32, 0), "{len}");
            } else {
                assert_eq!(k, class_for(exact), "{len}");
                assert_eq!(size as usize, class_size(k), "{len}");
            }
        }
        // `extend_target`'s request is `len + 32`.
        for len in 1..=MAX_SMALL_SIZE - EXTEND_OVERHEAD {
            let bin = class_size(class_for(len + EXTEND_OVERHEAD));
            assert_eq!(extend_target(len).0, bin, "{len}");
        }
    }

    /// The bin a counted block of `len` bytes from `new_block_bin` has.
    fn bin_of(len: usize) -> usize {
        let exact = exact_size(len);
        if exact <= 32 || exact > MAX_SMALL_SIZE {
            exact
        } else {
            class_size(class_for(exact))
        }
    }

    #[test]
    fn concat_results_take_their_bin_and_grow_in_place() {
        let mut r = Rng(0x0bad_cafe_f00d_d00d);
        for la in LENS {
            for lb in [0, 1, 7, 8, 9, 33, 100, 3000] {
                let (a, b) = (r.text(la), r.text(lb));
                let want = [&a[..], &b[..]].concat();
                let za = ZStr::new(&a);
                let zb = ZStr::new(&b);
                let made = [
                    ZStr::concat(&a, &b),
                    ZStr::concat_utf8(&a, &b, true),
                    ZStr::concat_str(&za, &zb),
                    ZStr::concat3(&a, b"", &b),
                ];
                for s in made {
                    check(&s);
                    assert_eq!(s.as_bytes(), &want[..]);
                    if s.is_inline() {
                        continue;
                    }
                    let p = s.0.as_ptr();
                    // SAFETY: a counted block.
                    let size = unsafe { block_size(p) };
                    assert_eq!(size, bin_of(want.len()), "{la} + {lb}");
                    // A `.=` that keeps `len + 32` within the bin appends
                    // in place (`zend_string_extend`'s request).
                    let room = extend_capacity(size).saturating_sub(want.len());
                    let mut t = s;
                    t.append(&vec![b'q'; room]);
                    check(&t);
                    assert_eq!(t.0.as_ptr(), p, "{la} + {lb}: moved");
                    assert_eq!(t.len(), want.len() + room);
                    assert_eq!(&t.as_bytes()[..want.len()], &want[..]);
                }
            }
        }
        // The flags: valid UTF-8 kept only where both sides have it.
        assert!(ZStr::concat_utf8(b"abcdefgh", b"ijk", true).is_valid_utf8());
        let x = ZStr::concat_str(&ZStr::new("abcdefgh"), &ZStr::new(b"\xff\xfe"));
        assert!(!x.is_valid_utf8());
        let v = ZStr::concat_str(&ZStr::from_ascii(b"abcdefgh"), &ZStr::new("ijkl"));
        assert!(v.is_valid_utf8());
        // A copy for a shared string (`append_slow`'s `concat_utf8`) takes
        // its bin too, and the original is untouched.
        let base = ZStr::new("a string somebody else holds");
        let mut other = base.clone();
        other.append(b"!");
        check(&other);
        assert_eq!(base.as_bytes(), b"a string somebody else holds");
        assert_eq!(other.as_bytes(), b"a string somebody else holds!");
        // SAFETY: a counted block.
        assert_eq!(unsafe { block_size(other.0.as_ptr()) }, bin_of(29));
    }

    #[test]
    fn fill_exact_builds_what_concat_all_would() {
        let mut r = Rng(0x5eed_1234_dead_beef);
        for len in LENS {
            let whole = r.text(len);
            // Cut into up to four parts at arbitrary points.
            let mut cuts = [0, 0, 0, len, len];
            for c in &mut cuts[1..3] {
                *c = if len == 0 {
                    0
                } else {
                    (r.next() as usize) % (len + 1)
                };
            }
            cuts.sort_unstable();
            let parts: Vec<&[u8]> = cuts.windows(2).map(|w| &whole[w[0]..w[1]]).collect();
            for valid in [false, true] {
                let s = ZStr::fill_exact(len, valid, |w| {
                    for p in &parts {
                        w.push(p);
                    }
                    assert_eq!(w.remaining(), 0);
                });
                check(&s);
                assert_eq!(s.as_bytes(), &whole[..]);
                assert_eq!(s, ZStr::new(&whole));
                assert_eq!(s.hash_value(), ZStr::new(&whole).hash_value());
                assert_eq!(s.is_inline(), INLINE_SHORT && len <= INLINE_MAX);
                if !s.is_inline() {
                    assert_eq!(s.is_valid_utf8(), valid);
                    // SAFETY: a counted block.
                    assert_eq!(unsafe { block_size(s.0.as_ptr()) }, bin_of(len));
                }
            }
            assert_eq!(ZStr::concat_all(&parts), ZStr::new(&whole));
        }
        // Bytes and integers, as a rope of `"id=$n,"` parts.
        let s = ZStr::fill_exact(
            3 + long_str_len(-1234) + 1 + long_str_len(i64::MIN),
            false,
            |w| {
                w.push(b"id=");
                w.push_long(-1234);
                w.push_byte(b',');
                w.push_long(i64::MIN);
            },
        );
        check(&s);
        assert_eq!(s.as_bytes(), b"id=-1234,-9223372036854775808");
        // Short results live in the handle.
        let s = ZStr::fill_exact(5, false, |w| {
            w.push(b"ab");
            w.push_long(7);
            w.push(b"cd");
        });
        check(&s);
        assert!(!INLINE_SHORT || s.is_inline());
        assert_eq!(s, ZStr::new("ab7cd"));
        // Parts shorter than the length leave zeros, inline or in a block.
        for len in [5, 40] {
            let s = ZStr::fill_exact(len, false, |w| w.push(b"xyz"));
            check(&s);
            let mut want = b"xyz".to_vec();
            want.resize(len, 0);
            assert_eq!(s.as_bytes(), &want[..]);
        }
        // Nothing at all: the empty string.
        let s = ZStr::fill_exact(0, false, |_| {});
        assert!(s.is_empty());
        assert_eq!(s, ZStr::empty());
    }

    #[test]
    #[should_panic(expected = "the parts are longer than the string")]
    fn fill_exact_refuses_too_much() {
        let _ = ZStr::fill_exact(10, false, |w| {
            w.push(b"0123456789");
            w.push_byte(b'!');
        });
    }

    #[test]
    #[should_panic(expected = "the parts are longer than the string")]
    fn fill_exact_refuses_too_much_inline() {
        let _ = ZStr::fill_exact(3, false, |w| w.push(b"abcd"));
    }

    #[test]
    fn join_exact_joins() {
        let parts: [&[u8]; 4] = [b"a", b"", b"a longer part of the list", b"z"];
        let total = parts.iter().map(|p| p.len()).sum::<usize>() + 3 * 2;
        let s = ZStr::join_exact(b", ", total, true, parts.iter().copied());
        check(&s);
        assert_eq!(s.as_bytes(), b"a, , a longer part of the list, z");
        assert!(s.is_valid_utf8());
        let s = ZStr::join_exact(b",", 3, false, [&b"a"[..], b"b"]);
        assert_eq!(s, ZStr::new("a,b"));
        let s = ZStr::join_exact(b",", 0, false, std::iter::empty());
        assert!(s.is_empty());
    }

    #[test]
    fn long_str_len_counts_digits() {
        let mut ns = vec![0i64, i64::MIN, i64::MAX, i64::MIN + 1];
        let mut p = 1i64;
        for _ in 0..19 {
            for d in [-1, 0, 1] {
                ns.extend([p + d, -(p + d)]);
            }
            p = p.saturating_mul(10);
        }
        let mut r = Rng(42);
        ns.extend((0..1000).map(|_| r.next() as i64 >> (r.next() % 64)));
        for n in ns {
            let mut buf = [0u8; LONG_MAX_LEN];
            assert_eq!(long_str_len(n), format_long(n, &mut buf).len(), "{n}");
            assert_eq!(long_str_len(n), n.to_string().len(), "{n}");
        }
    }

    #[test]
    fn builder_with_capacity_takes_the_class_that_holds_it() {
        for n in [8usize, 15, 16, 40, 100, 1000, 3047, 3048, 5000] {
            let b = ZStrBuilder::with_capacity(n);
            let size = class_size(class_for(HDR + n + 1));
            assert_eq!(b.cap, size - HDR - 1, "{n}");
            assert!(b.cap >= n);
            let mut b = b;
            b.push_bytes(&vec![b'x'; n]);
            assert_eq!(b.cap, size - HDR - 1, "{n}: grew");
            let s = b.finish();
            check(&s);
            assert_eq!(s.len(), n);
        }
        assert_eq!(ZStrBuilder::with_capacity(8).cap, 40 - HDR - 1);
        let b = ZStrBuilder::with_capacity(3);
        assert_eq!(b.cap, if INLINE_SHORT { 0 } else { 40 - HDR - 1 });
    }

    #[test]
    fn statics_and_literals() {
        let a = zstr!("a literal that is kept in a block");
        check(&a);
        assert!(a.is_interned());
        assert_eq!(a.as_bytes(), b"a literal that is kept in a block");
        assert_eq!(a, ZStr::new("a literal that is kept in a block"));
        assert_eq!(
            a.hash_value(),
            ZStr::new("a literal that is kept in a block").hash_value()
        );
        assert!(a.is_valid_utf8());
        assert!(ZStr::ptr_eq(&a.to_ascii_lowercase(), &a));
        let b = zstr!(b"Mixed\xffCase bytes need a block");
        assert!(!b.is_valid_utf8());
        assert_eq!(
            b.to_ascii_lowercase().as_bytes(),
            b"mixed\xffcase bytes need a block"
        );
        b.mark_valid_utf8();
        for (lit, text) in [
            (zstr!(""), ""),
            (zstr!("id"), "id"),
            (zstr!("seven77"), "seven77"),
            (zstr!("eight888"), "eight888"),
        ] {
            check(&lit);
            assert!(lit.is_interned());
            assert_eq!(lit.as_bytes(), text.as_bytes());
            assert_eq!(lit, ZStr::new(text));
            assert_eq!(lit.hash_value(), ZStr::new(text).hash_value());
        }
        let c = a.clone();
        drop(c);
        assert_eq!(a.refcount(), 1);
    }

    #[test]
    fn valid_utf8_flag() {
        let s = ZStr::new("a plain string of some length");
        assert!(!s.is_valid_utf8());
        s.mark_valid_utf8();
        assert!(s.is_valid_utf8());
        let t = ZStr::concat_str(&s, &s);
        assert!(t.is_valid_utf8());
        let u = ZStr::concat_str(&s, &ZStr::new(b"\xff bytes that are not text....."));
        assert!(!u.is_valid_utf8());
        let mut v = s.clone();
        v.append(b"\xff");
        assert!(!v.is_valid_utf8());
        assert!(s.is_valid_utf8());
        let mut w = ZStr::concat_str(&s, &s);
        w.append_str(&s);
        w.append_str(&ZStr::from_ascii(b"ok"));
        assert!(w.is_valid_utf8());
        w.append_str(&ZStr::new(b"\xff"));
        assert!(!w.is_valid_utf8());
        assert!(ZStr::new("short").is_valid_utf8());
        assert!(!ZStr::new(b"\xff\xfe").is_valid_utf8());
        assert!(ZStr::from_ascii(b"an ASCII string of some length").is_valid_utf8());
        assert!(
            ZStr::concat_str(&ZStr::from_ascii(b"seven77"), &ZStr::from_ascii(b"more"))
                .is_valid_utf8()
        );
    }

    /// A string the request interned first and something permanent asks for
    /// next outlives the request, where it is.
    #[test]
    fn a_request_string_made_permanent_outlives_its_scope() {
        let scope = InternScope::enter();
        let a = ZStr::intern("interned by a request, then kept");
        let b = ZStr::intern_permanent("interned by a request, then kept");
        assert!(ZStr::ptr_eq(&a, &b));
        drop(a);
        // SAFETY: `b`, the only string left of the scope, is permanent.
        unsafe { scope.leave() };
        assert_eq!(b.as_bytes(), b"interned by a request, then kept");
        assert_eq!(
            ZStr::find_interned(b"interned by a request, then kept"),
            Some(b)
        );
    }

    #[test]
    fn intern_scopes() {
        let base = ZStr::live_interned_count();
        let p = ZStr::intern_permanent("a permanent interned string");
        assert_eq!(ZStr::live_interned_count(), base + 1);
        {
            let scope = InternScope::enter();
            let a = ZStr::intern("a request interned string 1");
            let b = ZStr::intern("a request interned string 2");
            assert!(ZStr::ptr_eq(
                &ZStr::intern("a permanent interned string"),
                &p
            ));
            assert!(ZStr::ptr_eq(
                &a,
                &ZStr::intern("a request interned string 1")
            ));
            assert_eq!(ZStr::live_interned_count(), base + 3);
            assert_eq!(
                ZStr::find_interned(b"a request interned string 2"),
                Some(b.clone())
            );
            assert_eq!(ZStr::find_interned(b"never interned, long enough"), None);
            let mixed = ZStr::intern("A Request String In MIXED case");
            let lower = mixed.to_ascii_lowercase();
            assert!(
                ZStr::ptr_eq(&lower, &mixed.to_ascii_lowercase()),
                "the cached copy"
            );
            drop((a, b, mixed));
            // SAFETY: the scope's strings are gone; `lower` is a counted copy.
            unsafe { scope.leave() };
            assert_eq!(lower.as_bytes(), b"a request string in mixed case");
            assert_eq!(lower.refcount(), 1);
        }
        assert_eq!(ZStr::live_interned_count(), base + 1);
        {
            let scope = InternScope::enter();
            let kept = ZStr::intern("a request string that is kept");
            drop(scope);
            assert_eq!(kept.as_bytes(), b"a request string that is kept");
            assert!(ZStr::ptr_eq(
                &kept,
                &ZStr::intern("a request string that is kept")
            ));
        }
        assert_eq!(ZStr::live_interned_count(), base + 2);
        let many: Vec<ZStr> = (0..5000)
            .map(|i| ZStr::intern(format!("interned number {i:06}")))
            .collect();
        for (i, s) in many.iter().enumerate() {
            assert!(ZStr::ptr_eq(
                s,
                &ZStr::intern(format!("interned number {i:06}"))
            ));
            check(s);
        }
        let counted = ZStr::new("becomes interned by into_interned");
        let i = counted.clone().into_interned();
        assert!(i.is_interned());
        assert_eq!(i, counted);
    }

    /// opcache's hook: a segment with one string, which is found there each
    /// time and takes no place in the thread's own tables.
    #[test]
    fn strings_of_the_segment_stay_there() {
        const SHARED: &[u8] = b"a string of the segment, for this test alone";
        static SLOT: AtomicPtr<u64> = AtomicPtr::new(ptr::null_mut());
        // (Other tests intern under the hook meanwhile: it knows nothing of
        // their strings.)
        fn segment(hash: u64, bytes: &[u8]) -> Option<*mut u8> {
            let slot = SLOT.load(AtomicOrdering::Acquire).cast::<u8>();
            (bytes == SHARED && !slot.is_null()).then(|| {
                assert_eq!(hash, hash_slice(SHARED));
                slot.wrapping_add(1)
            })
        }
        let mut slot = vec![0u64; uncounted_block_size(SHARED.len()) / 8];
        let at = slot.as_mut_ptr();
        // SAFETY: a slot of the block's size, 8-aligned, that outlives the
        // strings made of it below.
        unsafe { write_uncounted_block(at.cast(), SHARED, hash_slice(SHARED)) };
        let base = ZStr::live_interned_count();
        set_shm_intern_hook(Some(segment));
        SLOT.store(at, AtomicOrdering::Release);
        let block = at.cast::<u8>().wrapping_add(1);
        let scope = InternScope::enter();
        for s in [
            ZStr::intern(SHARED),
            ZStr::intern_permanent(SHARED),
            ZStr::new(SHARED).into_interned(),
        ] {
            assert_eq!(s.0.as_ptr(), block);
            check(&s);
        }
        let own = ZStr::intern("not a string of the segment");
        assert!(ZStr::ptr_eq(
            &own,
            &ZStr::intern("not a string of the segment")
        ));
        assert_eq!(ZStr::live_interned_count(), base + 1);
        // The segment gives its strings up: the next is the request's own.
        SLOT.store(ptr::null_mut(), AtomicOrdering::Release);
        let s = ZStr::intern(SHARED);
        assert!(s.0.as_ptr() != block && s.as_bytes() == SHARED);
        assert_eq!(ZStr::live_interned_count(), base + 2);
        // It is found first from then on.
        SLOT.store(at, AtomicOrdering::Release);
        assert!(ZStr::ptr_eq(&s, &ZStr::intern(SHARED)));
        set_shm_intern_hook(None);
        drop((own, s));
        // SAFETY: the scope's strings are gone.
        unsafe { scope.leave() };
        assert_eq!(ZStr::live_interned_count(), base);
    }

    #[test]
    fn builder_reserve_truncate_and_trimmed_finish() {
        for n in [100, 5000, 3 << 20] {
            let mut b = ZStrBuilder::new();
            b.reserve(10);
            b.push_bytes(b"xy");
            assert_eq!(b.pop(), Some(b'y'));
            b.reserve_exact(n);
            assert!(b.capacity() >= n + 1);
            b.push_bytes(&vec![b'a'; n]);
            b.push_bytes(b",,");
            b.truncate(n + 1);
            let s = b.finish_trimmed();
            assert_eq!(s.len(), n + 1);
            assert_eq!(&s.as_bytes()[..2], b"xa");
            // SAFETY: a counted string's block.
            let size = unsafe { block_size(s.0.as_ptr()) };
            assert_eq!(size, exact_size(n + 1), "{n}");
        }
    }

    /// What the allocator charges a block of `size` bytes: its bin, or its
    /// pages above the bins (`php-memlimit`'s `heap::charge`).
    fn charged(size: usize) -> usize {
        if size <= 32 {
            32
        } else if size <= MAX_SMALL_SIZE {
            class_size(class_for(size))
        } else {
            size.next_multiple_of(4096)
        }
    }

    /// `ZEND_CONCAT` onto a temporary (`zend_string_extend`): the string
    /// [`ZStr::concat_str`] makes, in the block `zend_mm_realloc_heap` leaves
    /// for a request of `len + 32` bytes: the old one while that fits it,
    /// else the bin or pages of the request.
    #[test]
    fn extend_exact_gives_what_zend_string_extend_gives() {
        let mut r = Rng(7);
        for la in [8usize, 9, 15, 16, 17, 40, 100, 3000, 3100, 5000, 70_000] {
            for lb in [0usize, 1, 7, 8, 100, 3072, 9000] {
                let (a, b) = (r.bytes(la), r.bytes(lb));
                let (za, zb) = (ZStr::new(&a), ZStr::new(&b));
                let want = ZStr::concat_str(&za, &zb);
                let mut s = ZStr::new(&a);
                // SAFETY: a counted string's block (`la` >= 8).
                let old = unsafe { block_size(s.0.as_ptr()) };
                s.extend_exact(&zb);
                check(&s);
                assert_eq!(s, want, "{la}+{lb}");
                assert_eq!(s.hash_value(), want.hash_value());
                if lb > 0 {
                    // SAFETY: a counted string's block.
                    let got = unsafe { block_size(s.0.as_ptr()) };
                    let expected = charged(old).max(charged(la + lb + EXTEND_OVERHEAD));
                    assert_eq!(charged(got), expected, "{la}+{lb}");
                }
                // And it can be appended to and extended again.
                s.append(b"!");
                s.extend_exact(&zb);
                check(&s);
                assert_eq!(s.as_bytes(), &[&a[..], &b[..], b"!", &b[..]].concat()[..]);
            }
        }
    }

    /// Steps of `ZEND_CONCAT` in one go: the string, what is known of it
    /// and its block are those of the steps, for a new string and for one
    /// extended in place.
    #[test]
    fn concat_steps_gives_what_the_steps_give() {
        let mut r = Rng(11);
        let sizes = [1usize, 2, 7, 8, 9, 15, 16, 17, 31, 32, 33, 40, 100, 1200];
        let mut in_place = 0;
        for i in 0..20_000 {
            let parts: [ZStr; 3] = std::array::from_fn(|_| {
                let l = sizes[(r.next() % sizes.len() as u64) as usize];
                let s = ZStr::new(r.bytes(l));
                if r.next() % 2 == 0 {
                    let _ = s.is_valid_utf8();
                }
                s
            });
            let [a, b, c] = &parts;
            let len: usize = parts.iter().map(ZStr::len).sum();
            let mut want = ZStr::concat_str(a, b);
            let counted = want.is_counted();
            want.extend_exact(c);
            let got = ZStr::concat_steps([a, b, c]);
            assert_eq!(got.is_some(), INLINE_SHORT && len <= STEPS_MAX_LEN);
            let own = || {
                let mut s = ZStr::new(a.as_bytes());
                if i % 2 == 0 {
                    s.append(&[b'x'; 90]);
                }
                s
            };
            let (mut stepped, mut at_once) = (own(), own());
            stepped.extend_exact(b);
            stepped.extend_exact(c);
            let done = at_once.extend_steps([b, c]);
            in_place += usize::from(done);
            for (g, w, same_block) in [
                (got, want, counted),
                (done.then_some(at_once), stepped, true),
            ] {
                let Some(g) = g else { continue };
                check(&g);
                assert_eq!(g, w);
                assert_eq!(g.hash_value(), w.hash_value());
                assert_eq!(g.is_inline(), w.is_inline());
                if g.is_counted() {
                    assert_eq!(
                        g.content_flags() & F_VALID_UTF8,
                        w.content_flags() & F_VALID_UTF8
                    );
                    // SAFETY: counted strings' blocks.
                    let (x, y) = unsafe { (block_size(g.0.as_ptr()), block_size(w.0.as_ptr())) };
                    if same_block {
                        assert_eq!(charged(x), charged(y), "{len}");
                    }
                    // SAFETY: a counted string's block.
                    let rest = unsafe {
                        slice::from_raw_parts(g.0.as_ptr().add(HDR + g.len()), x - HDR - g.len())
                    };
                    assert!(rest.iter().all(|&c| c == 0));
                    let mut g = g;
                    g.append(b"!");
                    check(&g);
                    assert_eq!(g.as_bytes(), [w.as_bytes(), b"!"].concat());
                }
            }
        }
        assert!(!INLINE_SHORT || in_place > 1000);
        // Left to the steps: an empty part, a shared block, one in the handle.
        let (x, y, e) = (
            ZStr::from("a string in a block"),
            ZStr::from("more"),
            ZStr::empty(),
        );
        assert!(ZStr::concat_steps([&x, &e, &y]).is_none());
        assert!(ZStr::concat_steps([&x, &y, &e]).is_none());
        let mut s = x.clone();
        assert!(!s.extend_steps([&y, &y]));
        let mut s = ZStr::from("abc");
        assert!(!s.extend_steps([&y, &y]));
        assert_eq!(x, "a string in a block");
    }

    /// `ZEND_ROPE_END`: the string of the parts, in the block of a new
    /// string that long, its parts released.
    #[test]
    fn a_rope_is_its_parts_joined() {
        let mut r = Rng(5);
        let sizes = [0usize, 1, 2, 7, 8, 9, 15, 16, 17, 32, 33, 100, 1500, 5000];
        let shared = ZStr::from("held by the test as well");
        for _ in 0..20_000 {
            let n = 1 + (r.next() % 7) as usize;
            let mut parts: Vec<ManuallyDrop<ZStr>> = (0..n)
                .map(|_| {
                    let l = sizes[(r.next() % sizes.len() as u64) as usize];
                    ManuallyDrop::new(if r.next() % 8 == 0 {
                        shared.clone()
                    } else {
                        ZStr::new(r.bytes(l))
                    })
                })
                .collect();
            let want: Vec<u8> = parts.iter().flat_map(|s| s.as_bytes().to_vec()).collect();
            // SAFETY: the strings are not used, nor dropped, again.
            let got = unsafe {
                let first = parts.as_mut_ptr().cast::<ZStr>();
                let (len, valid) = ZStr::rope_size(slice::from_raw_parts(first, n));
                ZStr::from_rope(first, n, len, valid)
            };
            check(&got);
            assert_eq!(got.as_bytes(), &want[..]);
            if got.is_counted() {
                // SAFETY: a counted string's block.
                let size = unsafe { block_size(got.0.as_ptr()) };
                assert_eq!(charged(size), charged(exact_size(want.len())));
                let mut got = got;
                got.append(b"!");
                check(&got);
                assert_eq!(got.as_bytes(), [&want[..], b"!"].concat());
            }
            assert_eq!(shared.refcount(), 1);
        }
    }

    /// Two and three parts of 0 to 8 bytes, with NUL and high bytes, are
    /// joined in the handle as the filler joins them; a part in a block too.
    #[test]
    fn a_short_rope_is_joined_in_the_handle() {
        let bytes = [0u8, 0x80, 0xff, b'a', 0, 0xc3, 0xa4, 1];
        let part = |l: usize, at: usize, block: bool| {
            let b: Vec<u8> = (0..l).map(|i| bytes[(at + i) % 8]).collect();
            ManuallyDrop::new(if block {
                // SAFETY: a new block with room for the bytes.
                unsafe {
                    let p = new_block(l, 0);
                    ptr::copy_nonoverlapping(b.as_ptr(), p.add(HDR), l);
                    ZStr::from_new_block(p)
                }
            } else {
                ZStr::new(b)
            })
        };
        for n in [2usize, 3] {
            for sizes in 0..9usize.pow(n as u32) {
                for kinds in 0..8 * (1usize << n) {
                    let make = || -> Vec<ManuallyDrop<ZStr>> {
                        (0..n)
                            .map(|i| {
                                let l = sizes / 9usize.pow(i as u32) % 9;
                                part(l, kinds / (1 << n) + 3 * i, kinds >> i & 1 != 0)
                            })
                            .collect()
                    };
                    let (mut a, mut b) = (make(), make());
                    let want: Vec<u8> = a.iter().flat_map(|s| s.as_bytes().to_vec()).collect();
                    // SAFETY: the strings are not used, nor dropped, again.
                    let (got, slow) = unsafe {
                        let first = a.as_mut_ptr().cast::<ZStr>();
                        let (len, valid) = ZStr::rope_size(slice::from_raw_parts(first, n));
                        (
                            ZStr::from_rope(first, n, len, valid),
                            ZStr::from_rope_slow(b.as_mut_ptr().cast::<ZStr>(), n, len, valid),
                        )
                    };
                    check(&got);
                    assert_eq!(got.as_bytes(), &want[..]);
                    assert_eq!(got, slow);
                    assert_eq!(got.is_inline(), slow.is_inline());
                    if got.is_inline() {
                        assert_eq!(got.bits(), slow.bits());
                    }
                }
            }
        }
    }

    #[test]
    fn extend_exact_copies_a_string_it_does_not_own() {
        // Another holder keeps its bytes.
        let mut s = ZStr::from("a shared string of some length");
        let other = s.clone();
        s.extend_exact(&ZStr::from("!"));
        assert_eq!(s, "a shared string of some length!");
        assert_eq!(other, "a shared string of some length");
        // An interned string and one held in the handle are copied too.
        let mut i = ZStr::intern(b"an interned string, long enough");
        i.extend_exact(&ZStr::from("?"));
        assert_eq!(i, "an interned string, long enough?");
        assert_eq!(
            ZStr::intern(b"an interned string, long enough"),
            "an interned string, long enough"
        );
        let mut w = ZStr::from("abc");
        w.extend_exact(&ZStr::from("defghij"));
        assert_eq!(w, "abcdefghij");
    }

    /// `zend_string_realloc`: a block the handle alone holds takes what
    /// `zend_mm_realloc_heap` leaves for `len + 32` bytes, both ways; the
    /// bytes past the old length are zero; a shared or literal string is
    /// copied into a new one (`zend_string_alloc`).
    #[test]
    fn realloc_resizes_as_zend_string_realloc() {
        let size_of = |s: &ZStr| {
            assert!(s.is_counted());
            // SAFETY: a counted string's block.
            charged(unsafe { block_size(s.0.as_ptr()) })
        };
        // (from, to, C's block): a bin kept, a bin step either way, a page
        // block, back to a bin, and 15 -> 14 bytes, which moves from bin
        // 40 to bin 48 as its request is 46 bytes.
        for (from, to, want) in [
            (100usize, 96, 128),
            (100, 97, 160),
            (100, 60, 96),
            (100, 5000, 8192),
            (5000, 4064, 4096),
            (5000, 100, 160),
            (15, 14, 48),
            (3 << 20, (3 << 20) + 100, (3 << 20) + 4096),
            ((3 << 20) + 100, 100_000, 102_400),
        ] {
            let mut s = ZStr::from(&vec![b'a'; from][..]);
            s.realloc(to);
            check(&s);
            assert_eq!(s.len(), to, "{from} -> {to}");
            assert_eq!(size_of(&s), want, "{from} -> {to}");
            let keep = from.min(to);
            assert!(s.as_bytes()[..keep].iter().all(|&c| c == b'a'));
            assert!(s.as_bytes()[keep..].iter().all(|&c| c == 0));
            // `realloc_room` is what the block holds in place.
            assert_eq!(s.realloc_room(), want - EXTEND_OVERHEAD, "{from} -> {to}");
        }
        let base = ZStr::from(&b"a string held twice, long enough"[..]);
        let mut other = base.clone();
        assert_eq!(other.realloc_room(), 0);
        other.realloc(40);
        assert_eq!(base, "a string held twice, long enough");
        assert_eq!(&other.as_bytes()[..32], base.as_bytes());
        assert_eq!(&other.as_bytes()[32..], &[0u8; 8]);
        let mut e = ZStr::empty();
        e.realloc(10);
        assert_eq!(e.as_bytes(), &[0u8; 10]);
        assert!(!e.try_realloc(MAX_LEN + 1));
        assert_eq!(e.len(), 10);
        // Down to a length the handle holds: in the handle, as any string
        // that short.
        let mut t = ZStr::from(&b"truncated to five"[..]);
        t.realloc(5);
        check(&t);
        assert_eq!(t, "trunc");
        assert_eq!(t.is_inline(), INLINE_SHORT);
    }

    /// A huge block keeps its pages while `len + 32` fits them
    /// (`zend_mm_realloc_huge` with an unchanged page count).
    #[test]
    fn extend_exact_of_a_huge_string_keeps_its_pages() {
        let mut s = ZStr::from(&vec![b'a'; 3 << 20][..]);
        s.extend_exact(&ZStr::from("b"));
        check(&s);
        // SAFETY: a counted string's block.
        let size = unsafe { block_size(s.0.as_ptr()) };
        assert_eq!(size, (3 << 20) + PAGE);
        assert_eq!(s.len(), (3 << 20) + 1);
        assert_eq!(s.as_bytes()[3 << 20], b'b');
    }

    /// A buffer of `bytes` bytes (rounded up to words) holding `content`
    /// after the header, as an extension fills one.
    fn block_buffer(bytes: usize, content: &[u8]) -> Vec<u64> {
        let mut buf = vec![0u64; bytes.div_ceil(8)];
        for (i, &b) in content.iter().enumerate() {
            let w = &mut buf[(HDR + i) / 8];
            *w |= u64::from(b) << (8 * ((HDR + i) % 8));
        }
        buf
    }

    /// `from_block_buffer` keeps the buffer as the block, at the size C's
    /// heap counts for it.
    #[test]
    fn block_buffers_keep_their_size() {
        let bytes = b"BZh4\x17rE8P\x90\0\0\0\0";
        // bzcompress(""): zend_string_alloc(600), 625 bytes, bin 640.
        let s = ZStr::from_block_buffer(block_buffer(625, bytes), bytes.len());
        check(&s);
        assert_eq!(s.as_bytes(), &bytes[..]);
        // SAFETY: a counted string's block.
        assert_eq!(unsafe { block_size(s.0.as_ptr()) }, 640);
        // The exact size is kept as it is.
        let s = ZStr::from_block_buffer(block_buffer(exact_size(14), bytes), 14);
        // SAFETY: as above.
        assert_eq!(unsafe { block_size(s.0.as_ptr()) }, 40);
        // A bin other than the exact one: bzdecompress()'s final
        // `zend_string_safe_realloc(dest, 1, 9, 1)`, 41 bytes, bin 48.
        let s = ZStr::from_block_buffer(block_buffer(41, b"ninebytes"), 9);
        check(&s);
        assert_eq!(s, "ninebytes");
        // SAFETY: as above.
        assert_eq!(unsafe { block_size(s.0.as_ptr()) }, 48);
        // Seven bytes or fewer live in the handle.
        let s = ZStr::from_block_buffer(block_buffer(40, b"hello"), 5);
        assert!(s.is_inline() || !INLINE_SHORT);
        assert_eq!(s, "hello");
        // A large buffer mostly unused takes the class that holds it ...
        let content = vec![b'x'; 177_579];
        let s = ZStr::from_block_buffer(block_buffer(1_515_632, &content), content.len());
        check(&s);
        assert_eq!(s.as_bytes(), &content[..]);
        // SAFETY: as above.
        assert_eq!(unsafe { block_size(s.0.as_ptr()) }, 1_572_864);
        // ... and one mostly used its exact size.
        let s = ZStr::from_block_buffer(block_buffer(177_579 + 32, &content), content.len());
        // SAFETY: as above.
        assert_eq!(unsafe { block_size(s.0.as_ptr()) }, exact_size(177_579));
        // bzdecompress() of 3047 bytes: `zend_string_safe_realloc(dest, 1,
        // 3047, 1)` is 3079 bytes, one page (4096) in C. The exact size
        // (3072) is a bin; the class 3584 is charged the page.
        let s = ZStr::from_block_buffer(block_buffer(3047 + 32, &content[..3047]), 3047);
        check(&s);
        // SAFETY: as above.
        assert_eq!(unsafe { block_size(s.0.as_ptr()) }, 3584);
        assert_eq!(zend_charge(3584), 4096);
    }

    #[test]
    fn large_appends_keep_no_spare_half() {
        let mut s = ZStr::from(&vec![b'a'; 3 << 20][..]);
        s.append_str(&ZStr::from("b"));
        // SAFETY: a counted string's block.
        let size = unsafe { block_size(s.0.as_ptr()) };
        assert!(size < (3 << 20) + (3 << 20) / 4, "{size}");
    }

    #[test]
    fn class_sizes() {
        let mut prev = 32;
        for k in 1..200u32 {
            let s = class_size(k);
            assert!(s > prev && s % 8 == 0);
            assert_eq!(class_for(s), k);
            assert_eq!(class_for(s - 7), k);
            assert_eq!(class_for(prev + 1), k);
            prev = s;
        }
    }

    #[test]
    fn std_traits() {
        use std::collections::{BTreeSet, HashMap};
        let mut m: HashMap<ZStr, usize> = HashMap::new();
        for (i, k) in [
            "a",
            "bb",
            "a key that is long enough",
            "another long enough key",
        ]
        .iter()
        .enumerate()
        {
            m.insert(ZStr::new(k), i);
        }
        assert_eq!(m[&ZStr::intern("a key that is long enough")], 2);
        assert_eq!(m[&ZStr::new("bb")], 1);
        let set: BTreeSet<ZStr> = ["b", "a", "ab"].iter().map(ZStr::new).collect();
        let order: Vec<_> = set.iter().map(ZStr::to_string_lossy).collect();
        assert_eq!(order, ["a", "ab", "b"]);
        assert_eq!(format!("{:?}", ZStr::new(b"a\"\xff")), "\"a\\\"\\xff\"");
        assert_eq!(ZStr::new("text").to_string(), "text");
        assert!(ZStr::new("prefix and more").starts_with(b"prefix"));
        assert_eq!(ZStr::new("abc").into_bytes(), b"abc");
        assert!(
            ZStr::new("abc") == "abc" && ZStr::new("a longer text here") == "a longer text here"
        );
        assert!(
            ZStr::new("abc") != "abd" && ZStr::new("a longer text here") != "a longer text herf"
        );
    }

    #[test]
    fn unique_owned_case_and_shrink_in_place() {
        // Unique counted heap string: lowercase/uppercase mutate in place,
        // invalidate cached hash, and preserve valid UTF-8 flag.
        let s = ZStr::new("HelloWorld_0123456789_ABC");
        assert!(s.is_unique_counted());
        s.mark_valid_utf8();
        let _old_h = s.hash_value();
        let low = s.to_ascii_lowercase_owned();
        assert_eq!(low.as_bytes(), b"helloworld_0123456789_abc");
        assert_eq!(
            low.hash_value(),
            ZStr::new("helloworld_0123456789_abc").hash_value()
        );
        assert!(low.is_valid_utf8());
        assert!(low.is_known_ascii_lowercase());

        let up = low.to_ascii_uppercase_owned();
        assert_eq!(up.as_bytes(), b"HELLOWORLD_0123456789_ABC");
        assert_eq!(
            up.hash_value(),
            ZStr::new("HELLOWORLD_0123456789_ABC").hash_value()
        );
        assert!(up.is_valid_utf8());
        assert!(!up.is_known_ascii_lowercase());

        // Shared string (rc == 2): must NOT mutate original.
        let shared = ZStr::new("SharedString_0123456789");
        let hold = shared.clone();
        assert!(!shared.is_unique_counted());
        let shared_low = shared.to_ascii_lowercase_owned();
        assert_eq!(hold.as_bytes(), b"SharedString_0123456789");
        assert_eq!(shared_low.as_bytes(), b"sharedstring_0123456789");

        // shrink_in_place on binned block whose exact size matches a size class
        // (224 bytes -> exact_size 256 == bin 256, k == 0 -> shrinks to 216
        // in place without realloc, zeroes tail, clears hash, remains valid on drop).
        let base = ZStr::new("a".repeat(216));
        let mut concat = ZStr::concat(&base, &ZStr::new("        "));
        assert_eq!(concat.len(), 224);
        assert!(concat.is_unique_counted());
        let _h = concat.hash_value();
        concat.shrink_in_place(216);
        assert_eq!(concat.len(), 216);
        assert_eq!(concat.as_bytes(), base.as_bytes());
        assert_eq!(concat.hash_value(), base.hash_value());

        // shrink_in_place > 2x shrink falls back cleanly, inline-short shrink
        // packs into inline handle, and shrink to 0 yields interned empty.
        let mut long = ZStr::new("x".repeat(200));
        long.shrink_in_place(20);
        assert_eq!(long.as_bytes(), b"xxxxxxxxxxxxxxxxxxxx");
        assert_eq!(long.hash_value(), ZStr::new("x".repeat(20)).hash_value());
        long.shrink_in_place(5);
        assert_eq!(long.as_bytes(), b"xxxxx");
        assert!(!long.is_interned());
        long.shrink_in_place(0);
        assert!(long.is_empty());
        assert!(long.is_interned());
    }
}
