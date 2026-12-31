// Derived from php-src Zend/zend_alloc.c. Similarity metric to original: 8%
//   Copyright © Zend Technologies Ltd., a subsidiary company of Perforce Software, Inc., and Contributors.
//   Authors: Andi Gutmans <andi@php.net>, Zeev Suraski <zeev@php.net>, Dmitry Stogov <dmitry@php.net>
// Rust port: Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// SPDX-License-Identifier: BSD-3-Clause
//! The request thread's small-block heap: a port of the small-size part of
//! `Zend/zend_alloc.c` (`zend_mm`).
//!
//! # Design (as in `zend_mm`)
//!
//! * Memory comes in 2 MiB *chunks* ([`CHUNK_SIZE`], aligned to their own
//!   size), divided into [`PAGES`] pages of 4 KiB. The first page holds
//!   the chunk's header ([`Chunk`], `zend_mm_chunk`: the page map, the
//!   bitmap of pages in use and the list link), so [`USABLE_PAGES`] pages
//!   are handed out (`ZEND_MM_FIRST_PAGE`).
//! * Requests up to [`MAX_SMALL_SIZE`] (3072 bytes) are rounded up to one
//!   of [`BINS`] size classes (`ZEND_MM_BINS_INFO` in
//!   `Zend/zend_alloc_sizes.h`). Each bin carves *runs* of
//!   `bin_pages` pages out of a chunk and threads the run's
//!   elements onto the bin's free list (`zend_mm_alloc_small_slow`).
//! * Allocation pops the bin's free list and freeing pushes onto it
//!   (`zend_mm_alloc_small` / `zend_mm_free_small`): a load and a store
//!   each, no locked instruction, because only the thread that owns the
//!   heap (the request thread) touches the lists.
//! * The pages of a run come from the chunk that provided the previous
//!   run if it has room, else from the first chunk of the list that has
//!   (`zend_mm_alloc_pages`, which always starts at the first chunk):
//!   the chunk's never-used tail while it has no hole, otherwise the
//!   first fit over its page bitmap (`zend_mm` searches best-fit). A new
//!   chunk is obtained only when no chunk has room.
//! * [`Heap::gc`] is `zend_mm_gc` (`gc_mem_caches()`, `collect_heap()`,
//!   and the end of a request whose thread `request_start` bound): it
//!   counts the free elements of every run
//!   through the page map, unlinks the elements of runs that are entirely
//!   free, returns their pages to the chunk (any bin reuses them) and
//!   gives chunks left without a used page back to the inner allocator,
//!   except the first chunk.
//! * A large block (up to `ZEND_MM_MAX_LARGE_SIZE`) is a run of its own of
//!   whole pages (`zend_mm_alloc_large`, [`Heap::alloc_large`]), beside the
//!   small ones and on the pages those gave back. It grows where it is if the
//!   pages after it are free (`zend_mm_realloc_heap`). A general allocator
//!   keeps pages for every size class; a page of HTML put together from
//!   strings that grow then has pages in all of them. Huge blocks have a
//!   mapping of their own ([`crate::huge_map`]).
//!
//! # Differences forced by Rust
//!
//! * `GlobalAlloc::dealloc` passes the block's `Layout`, so the bin of a
//!   freed block is computed from its size, as `_efree_<size>` does; the
//!   page map is consulted only by [`Heap::gc`].
//! * Rust code allocates on every thread and may free a block on a thread
//!   other than the one that allocated it. Only the owner thread allocates
//!   from the heap; other threads use the inner allocator. A heap block
//!   freed by another thread is pushed onto the bin's *remote* list (a
//!   lock-free stack), which the owner takes over in one swap when the
//!   bin's own list runs dry.
//! * A freed pointer may belong to the heap or to the inner allocator. The
//!   global chunk map (one bit per 2 MiB of address space, set when a
//!   chunk is obtained) tells them apart. The bit is cleared when `gc`
//!   gives the chunk back, which it does only once no block of the chunk
//!   is live (every element of every run was on a free list and has been
//!   unlinked), so no free can look the chunk up any more; the inner
//!   allocator may then hand the same addresses out again as its own
//!   blocks, which the clear bit routes back to it. Another thread sees
//!   the cleared bit before it can hold such a block: the block reaches it
//!   through the inner allocator's own synchronisation, which follows the
//!   release-ordered clear.
//! * Freed small blocks stay on their bin's list until `gc` runs. `zend_mm`
//!   keeps them too, and in addition resets the whole heap at request end
//!   (`zend_mm_shutdown`), which Rust's object lifetimes do not allow;
//!   collecting at request end is the closest equivalent. php-cli, whose
//!   process ends with its request, does not collect.
//!
//! The accounting (`memory_get_usage()`, `memory_limit`) is not affected:
//! [`crate::CountingAlloc`] counts the requested bytes as before.

use std::alloc::{GlobalAlloc, Layout};
use std::ptr;
use std::sync::atomic::{
    AtomicPtr, AtomicU32, AtomicU64, AtomicUsize,
    Ordering::{Acquire, Relaxed, Release},
};

use crate::limit::{CHUNK_SIZE, MAX_LARGE_SIZE, PAGE_SIZE};

/// `ZEND_MM_MAX_SMALL_SIZE`: the largest request served from a bin.
pub const MAX_SMALL_SIZE: usize = 3072;

/// `ZEND_MM_BINS`: the number of small size classes.
pub const BINS: usize = 30;

/// The largest alignment a bin element is guaranteed to have for a
/// request rounded up to it: runs start on a page, and every bin size that
/// a multiple of 16, 32 or 64 rounds to is itself one. (Op arrays are aligned
/// to 64 bytes, classes to 32.)
pub const MAX_SMALL_ALIGN: usize = 64;

const _: () = {
    let (mut size, mut bin) = (16, 0);
    while size <= MAX_SMALL_SIZE {
        while (BIN_SIZE[bin] as usize) < size {
            bin += 1;
        }
        // The largest power of two in `size`, at most `MAX_SMALL_ALIGN`.
        let align = 1 << (size | MAX_SMALL_ALIGN).trailing_zeros();
        assert!((BIN_SIZE[bin] as usize).is_multiple_of(align));
        size += 16;
    }
};

/// `ZEND_MM_MIN_USEABLE_BIN_SIZE` with `ZEND_MM_HEAP_PROTECTION`, which
/// is on by default (`Zend/zend_alloc.c` lines 150-168): two pointers.
/// A smaller request is served and charged at this size
/// (`zend_mm_alloc_heap` and `zend_mm_realloc_heap` raise it, and
/// `_emalloc_8` forwards to `_emalloc_16`), so bin 0 holds no blocks.
pub const MIN_USEABLE_BIN_SIZE: usize = 16;

/// `bin_data_size[]`: the element size of each bin.
pub const BIN_SIZE: [u16; BINS] = [
    8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384, 448, 512, 640,
    768, 896, 1024, 1280, 1536, 1792, 2048, 2560, 3072,
];

/// `bin_elements[]`: elements per run.
pub const BIN_ELEMENTS: [u16; BINS] = [
    512, 256, 170, 128, 102, 85, 73, 64, 51, 42, 36, 32, 25, 21, 18, 16, 64, 32, 9, 8, 32, 16, 9,
    8, 16, 8, 16, 8, 8, 4,
];

/// `bin_pages[]`: pages per run.
pub const BIN_PAGES: [u8; BINS] = [
    1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 5, 3, 1, 1, 5, 3, 2, 2, 5, 3, 7, 4, 5, 3,
];

/// `ZEND_MM_PAGES`: pages per chunk.
pub const PAGES: usize = CHUNK_SIZE / PAGE_SIZE;

/// `ZEND_MM_FIRST_PAGE`: the first page runs are carved from; page 0
/// holds the chunk's header.
pub const FIRST_PAGE: usize = 1;

/// Pages of a chunk available for runs.
pub const USABLE_PAGES: usize = PAGES - FIRST_PAGE;

/// Words of a chunk's page bitmap (`ZEND_MM_PAGE_MAP_LEN`).
const BITMAP_WORDS: usize = PAGES / 64;

/// `zend_mm_small_size_to_bin()` (the bit-twiddling variant), for
/// `size <= MAX_SMALL_SIZE`.
pub const fn small_size_to_bin(size: usize) -> usize {
    if size == 0 {
        // "we need to support size == 0 ..."
        0
    } else if size <= 64 {
        (size - 1) >> 3
    } else {
        let t1 = size - 1;
        // zend_mm_small_size_to_bit(): 1-based index of the highest set bit.
        let bit = (usize::BITS - t1.leading_zeros()) as usize;
        let t2 = bit - 3;
        (t1 >> t2) + ((t2 - 3) << 2)
    }
}

/// For every multiple of 8 up to [`MAX_SMALL_SIZE`], indexed by
/// `size.div_ceil(8)`: [`small_size_to_bin`] in the low 8 bits and that
/// bin's element size (`bin_data_size[]`, `Zend/zend_alloc.c` lines
/// 380-383) above them, so that one load gives a request both the bin
/// that serves it and the bytes php-src charges for it. All bin sizes are
/// multiples of 8, so a size and its next multiple of 8 share a bin. A
/// size under [`MIN_USEABLE_BIN_SIZE`] takes that size's bin.
// Bins are below 30 and bin sizes below 2^16: the narrowing cannot
// truncate (and `u32::from` is not usable in a constant).
#[allow(clippy::cast_possible_truncation, clippy::cast_lossless)]
const SIZE_INFO: [u32; MAX_SMALL_SIZE / 8 + 1] = {
    let mut t = [0u32; MAX_SMALL_SIZE / 8 + 1];
    let mut i = 0;
    while i < t.len() {
        let size = if i * 8 < MIN_USEABLE_BIN_SIZE {
            MIN_USEABLE_BIN_SIZE
        } else {
            i * 8
        };
        let bin = small_size_to_bin(size);
        t[i] = bin as u32 | (BIN_SIZE[bin] as u32) << INFO_SIZE_SHIFT;
        i += 1;
    }
    t
};

/// Where the element size sits in a [`SIZE_INFO`] entry.
const INFO_SIZE_SHIFT: u32 = 8;

/// The [`SIZE_INFO`] entry of a request of `size` bytes aligned to
/// `align` (a power of two), or `None` when the heap does not serve it
/// (larger than [`MAX_SMALL_SIZE`] once rounded up to its alignment, or
/// aligned to more than [`MAX_SMALL_ALIGN`]).
///
/// The table index is the size rounded up to its alignment and then to
/// 8 bytes, in eighths. For an alignment of 8 or less (php-src's every
/// request, and nearly all of Rust's) that is `(size + 7) >> 3`, an add
/// and a shift; the table's bounds check is the size test
/// (`(size + 7) >> 3 <= MAX_SMALL_SIZE / 8` exactly when `size <=
/// MAX_SMALL_SIZE`). A larger alignment rounds to itself first.
#[inline(always)]
#[allow(clippy::inline_always)] // in every allocation's fast path
fn small_info(size: usize, align: usize) -> Option<u32> {
    // A `Layout`'s size rounded up to its alignment does not overflow
    // `isize`, so none of this can wrap.
    let index = if align <= 8 {
        (size + 7) >> 3
    } else if align <= MAX_SMALL_ALIGN {
        ((size + (align - 1)) & !(align - 1)) >> 3
    } else {
        return None;
    };
    SIZE_INFO.get(index).copied()
}

/// The bin of a [`SIZE_INFO`] entry.
#[inline]
pub fn size_info_bin(info: u32) -> usize {
    (info & 0xff) as usize
}

/// The charged bytes ([`charge`]) of a [`SIZE_INFO`] entry.
#[inline]
pub fn size_info_charge(info: u32) -> usize {
    (info >> INFO_SIZE_SHIFT) as usize
}

/// The [`SIZE_INFO`] entry of a layout the heap serves: its bin
/// ([`size_info_bin`]) and charge ([`size_info_charge`]) in one load.
#[inline(always)]
#[allow(clippy::inline_always)] // in every allocation's fast path
pub fn small_layout_info(layout: Layout) -> Option<u32> {
    // Under AddressSanitizer the heap serves nothing: each block is one of
    // the sanitizer's `malloc`, with its redzones and quarantine. What a
    // block is charged ([`charge`]) stays the same.
    #[cfg(sanitize = "address")]
    {
        let _ = layout;
        None
    }
    #[cfg(not(sanitize = "address"))]
    small_info(layout.size(), layout.align())
}

/// The bin serving `layout`, or `None` when the heap does not serve it
/// (larger than [`MAX_SMALL_SIZE`] once rounded up to its alignment, or
/// aligned to more than [`MAX_SMALL_ALIGN`]).
///
/// A pure function of the layout, so the bin found when a block is freed
/// or reallocated is the one it was allocated from.
#[inline]
pub fn small_bin(layout: Layout) -> Option<usize> {
    small_layout_info(layout).map(size_info_bin)
}

/// The pages of the run that a large block of `layout` is (`ZEND_MM_LRUN`), or
/// `None` when the block is a bin's or huge, or aligned to more than a page.
#[inline]
pub fn large_pages(layout: Layout) -> Option<usize> {
    let size = layout.size();
    let large = !cfg!(sanitize = "address")
        && size > MAX_SMALL_SIZE
        && size <= MAX_LARGE_SIZE
        && layout.align() <= PAGE_SIZE;
    large.then(|| size.div_ceil(PAGE_SIZE))
}

/// Whether a block of `layout` may be the heap's ([`is_heap_block`] tells).
#[inline]
pub fn may_serve(layout: Layout) -> bool {
    small_bin(layout).is_some() || large_pages(layout).is_some()
}

/// The bytes php-src's allocator charges to `heap->size` (what
/// `memory_get_usage()` reports) for an `emalloc(size)`:
///
/// * up to `ZEND_MM_MAX_SMALL_SIZE` (3072), the element size of the
///   request's bin (`zend_mm_alloc_small`: `heap->size +=
///   bin_data_size[bin_num]`, the bin from `zend_mm_small_size_to_bin`,
///   lines 1451-1480), at least [`MIN_USEABLE_BIN_SIZE`];
/// * up to `ZEND_MM_MAX_LARGE_SIZE`, whole 4 KiB pages
///   (`zend_mm_alloc_large_ex`: `pages_count * ZEND_MM_PAGE_SIZE`);
/// * above, the request rounded up to `REAL_PAGE_SIZE`, also 4 KiB here
///   (`zend_mm_alloc_huge`: `ZEND_MM_ALIGNED_SIZE_EX(size, REAL_PAGE_SIZE)`).
///
/// Large and huge blocks round the same way, so the function has one
/// branch: a table load below 3072 bytes, an add and a mask above. Every
/// threshold the accounting tests a size against (`MAX_SMALL_SIZE`,
/// `MAX_LARGE_SIZE`, the big-block bound) is a fixed point of it, so a
/// size and its class fall on the same side of each.
///
/// `size` is at most `isize::MAX` (a `Layout` size), so the rounding
/// cannot overflow.
#[inline]
#[must_use]
pub fn zend_size(size: usize) -> usize {
    if size <= MAX_SMALL_SIZE {
        size_info_charge(SIZE_INFO[(size + 7) >> 3])
    } else {
        (size + (PAGE_SIZE - 1)) & !(PAGE_SIZE - 1)
    }
}

/// The bytes a block of `size` bytes aligned to `align` (a `Layout`'s)
/// is charged: [`zend_size`] of the size the heap serves it at (rounded
/// up to its alignment) when the heap serves it, of `size` otherwise.
/// The same for requests aligned to 8 bytes or less, which php-src's
/// are; a pure function of the layout, so the bytes a block is charged
/// when allocated are the bytes released when it is freed, and the fast
/// paths read them from the entry that gives them the bin.
#[inline]
#[must_use]
pub fn charge(size: usize, align: usize) -> usize {
    match small_info(size, align) {
        Some(info) => size_info_charge(info),
        None => zend_size(size),
    }
}

// ---- chunk map --------------------------------------------------------

/// `log2(CHUNK_SIZE)`.
const CHUNK_SHIFT: u32 = CHUNK_SIZE.trailing_zeros();

/// Chunks are tracked for addresses below `2^ADDRESS_BITS`: the whole
/// 48-bit user address space. x86-64 gives user space the lower half of
/// it (47 bits), but `AArch64` Linux with 48-bit virtual addresses gives
/// user space all of it and maps from the top down, so with 47 bits every
/// chunk there was refused and each small allocation cost a fresh 2 MiB
/// mapping. A chunk the inner allocator places above that (52-bit
/// addressing, which the kernel only uses for a mapping asked for with
/// such a hint) is not used.
const ADDRESS_BITS: u32 = 48;

/// Words of the chunk map (one bit per possible chunk): 16 MiB of zeroed
/// static memory, of which only the pages covering chunks in use are ever
/// touched.
const MAP_WORDS: usize = 1 << (ADDRESS_BITS - CHUNK_SHIFT - 6);

/// One bit per 2 MiB of address space: set for every chunk any heap in
/// the process holds. Shared by all heaps (a pointer handed to an
/// allocator's `dealloc` was allocated by that allocator, so a set bit
/// means "a block of *this* heap"). A bit is cleared only when
/// [`Heap::gc`] gives a chunk without live blocks back (module docs).
static CHUNK_MAP: [AtomicU64; MAP_WORDS] = [const { AtomicU64::new(0) }; MAP_WORDS];

/// `std::hint::cold_path()` for the crate's MSRV (the hint is stable from
/// 1.95): a call to an empty `#[cold]` function marks the path that makes
/// it as unlikely, and the branch is laid out as the hint lays it out.
#[cold]
#[inline]
pub(crate) fn cold_path() {}

/// Whether `p` lies in a heap chunk.
#[inline]
pub fn is_heap_block(p: *const u8) -> bool {
    let chunk = p.addr() >> CHUNK_SHIFT;
    let word_idx = chunk >> 6;
    if word_idx >= MAP_WORDS {
        cold_path();
        return false;
    }
    // SAFETY: `word_idx < MAP_WORDS`.
    unsafe { CHUNK_MAP.get_unchecked(word_idx) }.load(Relaxed) & (1u64 << (chunk & 63)) != 0
}

/// The allocator whose heap holds the heap block `p`, as its chunk's
/// header records it ([`Heap::set_home`]); null for a heap without one
/// (only this module's unit tests make such heaps). The pointer carries
/// the whole allocator's provenance, so the free fast path reaches the
/// allocator's owner token and counters from it (`zend_mm_chunk.heap`,
/// which `zend_mm_free_heap` follows to the heap).
///
/// # Safety
///
/// As [`chunk_heap`].
#[inline(always)]
#[allow(clippy::inline_always, clippy::cast_ptr_alignment)] // the free fast path
pub(crate) unsafe fn chunk_home(p: *const u8) -> *const u8 {
    let chunk = p.map_addr(|a| a & !(CHUNK_SIZE - 1)).cast::<Chunk>();
    // SAFETY: as in `chunk_heap`: an atomic, written before any block of the
    // chunk was handed out.
    unsafe { (*ptr::addr_of!((*chunk).home)).load(Relaxed) }
}

/// The heap that holds the heap block `p`: the owner recorded in its
/// chunk's header (`zend_mm_chunk.heap`).
///
/// # Safety
///
/// `p` lies in a live heap chunk ([`is_heap_block`]): the caller holds a
/// live block of it, so the chunk is not given back meanwhile.
#[inline]
// Chunks are aligned to their size, far more than the header needs.
#[allow(clippy::cast_ptr_alignment)]
pub(crate) unsafe fn chunk_heap(p: *const u8) -> *const Heap {
    let chunk = p.map_addr(|a| a & !(CHUNK_SIZE - 1)).cast::<Chunk>();
    // SAFETY: the header starts the live chunk (contract). Only this field
    // is read, an atomic, so the owner's concurrent writes to
    // the other fields are not touched. It was written before any block
    // of the chunk was handed out, and the caller got its block through
    // synchronisation that follows that.
    unsafe { (*ptr::addr_of!((*chunk).heap)).load(Relaxed) }
}

/// Records the chunk starting at `chunk`; `false` if its address is beyond
/// the map.
fn mark_chunk(chunk: *const u8) -> bool {
    let c = chunk.addr() >> CHUNK_SHIFT;
    let Some(w) = CHUNK_MAP.get(c >> 6) else {
        return false;
    };
    // Relaxed suffices: every thread that later frees a block of this
    // chunk got the block from the owner through some synchronisation that
    // happens after this store.
    w.fetch_or(1u64 << (c & 63), Relaxed);
    true
}

/// Forgets the chunk starting at `chunk` (marked before), as it goes back
/// to the inner allocator.
fn unmark_chunk(chunk: *const u8) {
    let c = chunk.addr() >> CHUNK_SHIFT;
    if let Some(w) = CHUNK_MAP.get(c >> 6) {
        // Release: ordered before the inner allocator can hand the memory
        // out again (module docs).
        w.fetch_and(!(1u64 << (c & 63)), Release);
    }
}

/// Layout of a chunk obtained from the inner allocator.
pub(crate) const CHUNK_LAYOUT: Layout = match Layout::from_size_align(CHUNK_SIZE, CHUNK_SIZE) {
    Ok(l) => l,
    Err(_) => panic!("chunk layout"),
};

// ---- free-list links ---------------------------------------------------

/// The next-block link stored in the first word of a free block
/// (`zend_mm_free_slot.next_free_slot`).
///
/// # Safety
///
/// `p` is a free heap block the caller has exclusive access to (or one
/// published to it through a remote list's acquire swap): at least 8
/// bytes, 8-aligned (bin sizes are multiples of 8 and runs start on a
/// page), holding a link written by [`write_next`].
#[inline]
#[allow(clippy::cast_ptr_alignment)] // heap blocks are 8-aligned, see above
pub(crate) unsafe fn read_next(p: *mut u8) -> *mut u8 {
    // SAFETY: see the function's contract.
    unsafe { p.cast::<*mut u8>().read() }
}

/// Asks for the cache line of the free block `p` (null: nothing), which the
/// bin's next allocation hands out. The blocks a request frees lie scattered
/// over the chunks, so the links lead to memory that left the caches, and
/// the pop that reads one waits for it; `zend_mm` starts every request with
/// runs carved in order of address, which the hardware fetches ahead by
/// itself. A hint: no memory is read as far as the program can tell.
#[inline(always)]
#[allow(clippy::inline_always)] // one instruction in every allocation's fast path
pub(crate) fn prefetch(p: *const u8) {
    #[cfg(target_arch = "x86_64")]
    // SAFETY: a prefetch never faults, whatever the address.
    unsafe {
        std::arch::x86_64::_mm_prefetch::<{ std::arch::x86_64::_MM_HINT_T0 }>(p.cast());
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = p;
}

/// Stores the next-block link in the free block `p`.
///
/// # Safety
///
/// `p` is a heap block that is free (being freed or never handed out) and
/// that the caller has exclusive access to; see [`read_next`].
#[inline]
#[allow(clippy::cast_ptr_alignment)] // heap blocks are 8-aligned, see above
unsafe fn write_next(p: *mut u8, next: *mut u8) {
    // SAFETY: see the function's contract.
    unsafe { p.cast::<*mut u8>().write(next) }
}

// ---- chunk header and page map -------------------------------------------

/// The chunk header (`zend_mm_chunk`), at the start of every chunk's first
/// page. Owner only, reached through raw pointers into the chunk's own
/// memory (never two references at a time).
#[repr(C)]
struct Chunk {
    /// The heap the chunk belongs to (`zend_mm_chunk.heap`), written when
    /// the chunk is made and when another heap of the thread [takes it
    /// over](Heap::adopt): with one heap per PHP thread, a block freed
    /// on any thread goes back to the heap that holds it ([`chunk_heap`]).
    heap: AtomicPtr<Heap>,
    /// The allocator that embeds [`heap`](Self::heap) ([`Heap::home`]),
    /// written with it: the free fast path's way to the heap's owner and
    /// counters ([`chunk_home`]).
    home: AtomicPtr<u8>,
    /// The next chunk of the heap's list, null for the last.
    next: *mut Chunk,
    /// Pages not in use (`free_pages`).
    free_pages: u32,
    /// Every page from this index on is free (`free_tail`: the never-used
    /// tail, lowered when the run ending there is given back). Exact: the
    /// page below it is in use, unless it is [`FIRST_PAGE`].
    free_tail: u32,
    /// One bit per page, set while the page is in use (`free_map`).
    free_map: [u64; BITMAP_WORDS],
    /// What each page holds (`map`); see [`srun`], [`nrun`], [`lrun`].
    map: [u32; PAGES],
}

const _: () = assert!(std::mem::size_of::<Chunk>() <= PAGE_SIZE);

/// Page map entries (`zend_mm_page_info`). The first page of a small run
/// holds [`srun`]`(bin, count)`, where `count` is the number of its free
/// elements while [`Heap::gc`] runs (0 otherwise); the run's other pages
/// hold [`nrun`]`(bin, offset)` with their distance from the first page;
/// the header page holds [`lrun`]`(1)`; a free page holds 0.
const IS_SRUN: u32 = 0x8000_0000;
const IS_LRUN: u32 = 0x4000_0000;
const INFO_BIN_MASK: u32 = 0x1f;
const INFO_COUNT_SHIFT: u32 = 16;
const INFO_COUNT_MASK: u32 = 0x3ff;
const INFO_PAGES_MASK: u32 = 0x3ff;

/// `ZEND_MM_SRUN_EX`: the first page of a small run of `bin` with `count`
/// free elements counted.
// `bin < BINS` and `count <= 512`: nothing is truncated.
#[allow(clippy::cast_possible_truncation)]
const fn srun(bin: usize, count: usize) -> u32 {
    IS_SRUN | bin as u32 | ((count as u32) << INFO_COUNT_SHIFT)
}

/// `ZEND_MM_NRUN`: page `offset` of a small run of `bin`.
// `bin < BINS` and `offset < 8`: nothing is truncated.
#[allow(clippy::cast_possible_truncation)]
const fn nrun(bin: usize, offset: usize) -> u32 {
    IS_SRUN | IS_LRUN | bin as u32 | ((offset as u32) << INFO_COUNT_SHIFT)
}

/// `ZEND_MM_LRUN`: the first page of a run of `pages` pages that is not a
/// small run (today only the header page).
// `pages <= PAGES`: nothing is truncated.
#[allow(clippy::cast_possible_truncation)]
const fn lrun(pages: usize) -> u32 {
    IS_LRUN | pages as u32
}

/// `ZEND_MM_SRUN_BIN_NUM`.
const fn info_bin(info: u32) -> usize {
    (info & INFO_BIN_MASK) as usize
}

/// `ZEND_MM_SRUN_FREE_COUNTER` and `ZEND_MM_NRUN_OFFSET` (the same bits).
const fn info_count(info: u32) -> usize {
    ((info >> INFO_COUNT_SHIFT) & INFO_COUNT_MASK) as usize
}

/// `ZEND_MM_LRUN_PAGES`.
const fn info_pages(info: u32) -> usize {
    (info & INFO_PAGES_MASK) as usize
}

/// `zend_mm_panic("zend_mm_heap corrupted")`: a free list or page map that
/// cannot be right (a block freed twice, a write past a block's end into a
/// header). Nothing sensible can follow, and this runs inside the
/// allocator, where unwinding is not an option.
#[cold]
#[inline(never)]
fn heap_corrupted() -> ! {
    std::process::abort()
}

/// Whether page `page` of `map` is in use.
fn bitmap_is_set(map: &[u64; BITMAP_WORDS], page: usize) -> bool {
    map[page / 64] & (1u64 << (page % 64)) != 0
}

/// `zend_mm_bitset_set_range`: marks `n` pages from `page` in use.
fn bitmap_set(map: &mut [u64; BITMAP_WORDS], page: usize, n: usize) {
    for (word, mask) in bitmap_masks(page, n) {
        map[word] |= mask;
    }
}

/// The words of a bitmap that hold the bits of the `n` pages from `page`, each
/// with those bits.
#[inline]
fn bitmap_masks(page: usize, n: usize) -> impl Iterator<Item = (usize, u64)> {
    let end = page + n;
    let mut at = page;
    std::iter::from_fn(move || {
        if at >= end {
            return None;
        }
        let (word, bit) = (at / 64, at % 64);
        let bits = (end - at).min(64 - bit);
        at += bits;
        Some((word, (u64::MAX >> (64 - bits)) << bit))
    })
}

/// `zend_mm_bitset_reset_range`: marks `n` pages from `page` free.
fn bitmap_clear(map: &mut [u64; BITMAP_WORDS], page: usize, n: usize) {
    for (word, mask) in bitmap_masks(page, n) {
        map[word] &= !mask;
    }
}

/// The first page of `n` consecutive free pages in `map`, or `None`
/// (`zend_mm_alloc_pages`'s search, first fit; runs may span words).
// The low half of the window is a word: nothing is lost.
#[allow(clippy::cast_possible_truncation)]
fn find_free_run(map: &[u64; BITMAP_WORDS], n: usize) -> Option<usize> {
    if n > 64 {
        let mut from = 0;
        while let Some(run) = next_free_run(map, from) {
            if run.len() >= n {
                return Some(run.start);
            }
            from = run.end;
        }
        return None;
    }
    for (i, &used) in map.iter().enumerate() {
        if used == u64::MAX {
            continue;
        }
        let after = map.get(i + 1).copied().unwrap_or(u64::MAX);
        let mut free = !(u128::from(used) | u128::from(after) << 64);
        // A page keeps its bit while the `len` pages from it on are free.
        let mut len = 1;
        while len < n {
            let more = len.min(n - len);
            free &= free >> more;
            len += more;
        }
        let first = free as u64;
        if first != 0 {
            return Some(i * 64 + first.trailing_zeros() as usize);
        }
    }
    None
}

/// The first run of free pages from page `from` on.
fn next_free_run(map: &[u64; BITMAP_WORDS], from: usize) -> Option<std::ops::Range<usize>> {
    // The first page from `at` on whose bit is set once `flip` is applied.
    let edge = |mut at: usize, flip: u64| {
        while at < PAGES {
            let word = (map[at / 64] ^ flip) >> (at % 64);
            if word != 0 {
                return at + word.trailing_zeros() as usize;
            }
            at = (at / 64 + 1) * 64;
        }
        PAGES
    };
    let start = edge(from, u64::MAX);
    (start < PAGES).then(|| start..edge(start, 0))
}

/// `zend_mm_alloc_pages` within one chunk: marks `n` consecutive free
/// pages in use and returns the first, preferring a hole left by
/// [`Heap::gc`] (first fit) to the never-used tail.
///
/// # Safety
///
/// `chunk` is a live chunk of the heap the calling thread owns, with no
/// reference to its header outstanding; `1 <= n <= USABLE_PAGES`.
// Page counts are at most `PAGES`: nothing is truncated.
#[allow(clippy::cast_possible_truncation)]
unsafe fn chunk_take(chunk: *mut Chunk, n: usize) -> Option<usize> {
    // SAFETY: see the function's contract.
    let c = unsafe { &mut *chunk };
    let free_pages = c.free_pages as usize;
    if free_pages < n {
        return None;
    }
    let tail = c.free_tail as usize;
    // Free pages below the tail: holes `gc` left (every page from the tail
    // on is free, so this cannot underflow).
    let holes = free_pages - (PAGES - tail);
    let page = if holes < n {
        if PAGES - tail < n {
            return None;
        }
        tail
    } else {
        find_free_run(&c.free_map, n)?
    };
    bitmap_set(&mut c.free_map, page, n);
    c.free_pages = (free_pages - n) as u32;
    if page + n > tail {
        c.free_tail = (page + n) as u32;
    }
    Some(page)
}

/// `zend_mm_free_pages_ex`: the run of `n` pages at `page` becomes free.
///
/// # Safety
///
/// As [`chunk_take`]; the pages are a run of this chunk that is in use.
// Page counts are at most `PAGES`: nothing is truncated.
#[allow(clippy::cast_possible_truncation)]
unsafe fn chunk_release(chunk: *mut Chunk, page: usize, n: usize) {
    // SAFETY: see the function's contract.
    let c = unsafe { &mut *chunk };
    bitmap_clear(&mut c.free_map, page, n);
    c.map[page..page + n].fill(0);
    c.free_pages += n as u32;
    if c.free_tail as usize == page + n {
        // Everything from `page` on is free now, and so are the free pages
        // right below it: the tail is kept exact (`zend_mm_alloc_pages`
        // corrects zend_mm's "may be not accurate" tail while searching),
        // so a chunk whose holes all join the tail is carved from the tail
        // again, without a bitmap search.
        let mut tail = page;
        while tail > FIRST_PAGE && !bitmap_is_set(&c.free_map, tail - 1) {
            tail -= 1;
        }
        c.free_tail = tail as u32;
    }
}

/// Every page of the chunk but its header becomes free
/// (`zend_mm_shutdown` on a chunk it keeps).
///
/// # Safety
///
/// As [`chunk_take`]; no block of the chunk is in use or on a list.
// `USABLE_PAGES` and `FIRST_PAGE` fit a `u32`.
#[allow(clippy::cast_possible_truncation)]
unsafe fn chunk_empty(chunk: *mut Chunk) {
    // SAFETY: see the function's contract.
    let c = unsafe { &mut *chunk };
    c.map[FIRST_PAGE..c.free_tail as usize].fill(0);
    c.free_map = [0; BITMAP_WORDS];
    c.free_map[0] = (1u64 << FIRST_PAGE) - 1;
    c.free_pages = USABLE_PAGES as u32;
    c.free_tail = FIRST_PAGE as u32;
}

/// The runs of the chunk whose bin is among `bins` become free.
///
/// # Safety
///
/// As [`chunk_take`]; no block of those bins is in use or on a list.
unsafe fn chunk_release_bins(chunk: *mut Chunk, bins: &[bool; BINS]) {
    let mut i = FIRST_PAGE;
    // (Re-read: releasing the run that ends at the tail lowers it.)
    // SAFETY: a live chunk of the calling thread's heap, here and below.
    while i < unsafe { (*chunk).free_tail } as usize {
        // SAFETY: as above.
        let info = unsafe { (*chunk).map[i] };
        if info & (IS_SRUN | IS_LRUN) != IS_SRUN {
            // A free page (a run's further pages are skipped with it).
            i += 1;
            continue;
        }
        let bin = info_bin(info);
        let Some(&idle) = bins.get(bin) else {
            heap_corrupted();
        };
        let pages = usize::from(BIN_PAGES[bin]);
        if idle {
            // SAFETY: a run of this chunk without a block in use.
            unsafe { chunk_release(chunk, i, pages) };
        }
        i += pages;
    }
}

/// The chunk holding the large block `p`, its first page and how many it has.
///
/// # Safety
///
/// `p` is a large block of a live chunk of the heap the calling thread owns.
// The chunk base is 2 MiB-aligned, far more than the header needs.
#[allow(clippy::cast_ptr_alignment)]
unsafe fn large_run_of(p: *mut u8) -> (*mut Chunk, usize, usize) {
    let chunk = p.map_addr(|a| a & !(CHUNK_SIZE - 1)).cast::<Chunk>();
    let at = p.addr() & (CHUNK_SIZE - 1);
    // SAFETY: a page of the live chunk.
    let info = unsafe { (*chunk).map[at / PAGE_SIZE] };
    if info & (IS_SRUN | IS_LRUN) != IS_LRUN || !at.is_multiple_of(PAGE_SIZE) {
        heap_corrupted();
    }
    (chunk, at / PAGE_SIZE, info_pages(info))
}

/// The chunk holding the heap block `p` and the first page of its run.
///
/// # Safety
///
/// `p` is a block of a live chunk of the heap the calling thread owns.
// The chunk base is 2 MiB-aligned, far more than the header needs.
#[allow(clippy::cast_ptr_alignment)]
unsafe fn run_of(p: *mut u8) -> (*mut Chunk, usize) {
    // Chunks are aligned to their size: the header is at the aligned base
    // (`ZEND_MM_ALIGNED_BASE`), inside the same allocation as `p`.
    let chunk = p.map_addr(|a| a & !(CHUNK_SIZE - 1)).cast::<Chunk>();
    let mut page = (p.addr() & (CHUNK_SIZE - 1)) / PAGE_SIZE;
    // SAFETY: `chunk` is the live chunk holding `p`, see above.
    let info = unsafe { (*chunk).map[page] };
    if info & IS_LRUN != 0 {
        // Not the run's first page: its offset leads there.
        let offset = info_count(info);
        if offset > page {
            heap_corrupted();
        }
        page -= offset;
    }
    (chunk, page)
}

/// Pushes the block `p`, which another thread's heap has, onto its list `head`
/// (a Treiber stack: pushes from any thread, the owner only ever takes the
/// whole stack, so there is no ABA problem).
///
/// # Safety
///
/// `p` is a block of that heap that is not used again.
unsafe fn push_remote(head: &AtomicPtr<u8>, p: *mut u8) {
    let mut cur = head.load(Relaxed);
    loop {
        // SAFETY: `p` is being freed: nobody else accesses it until the CAS
        // below publishes it.
        unsafe { write_next(p, cur) };
        match head.compare_exchange_weak(cur, p, Release, Relaxed) {
            Ok(_) => return,
            Err(now) => cur = now,
        }
    }
}

// ---- the heap ------------------------------------------------------------

/// The small-block heap (`zend_mm_heap`, small part). See the module docs.
///
/// Every field is an atomic so that the type is `Sync` without `unsafe
/// impl`; the owner-only fields are accessed with relaxed loads and stores,
/// which compile to plain moves. Which thread is the owner is decided by
/// [`crate::CountingAlloc`]; ownership is handed over with release/acquire
/// ordering, so the next owner sees the lists as the previous one left
/// them.
#[derive(Debug)]
pub(crate) struct Heap {
    /// `free_slot[]`: per-bin free lists. Owner only.
    free: [AtomicPtr<u8>; BINS],
    /// Per-bin stacks of blocks freed by other threads (push: any thread,
    /// release CAS; take-all: the owner, acquire swap).
    remote: [AtomicPtr<u8>; BINS],
    /// Per-bin counts of the blocks handed out and not on [`free`](Self::free)
    /// again (one on a remote list counts still). Owner only. A bin that has
    /// none when a request ends gives all its runs back without a look at
    /// their blocks ([`request_ends`](Self::request_ends)).
    live: [AtomicU32; BINS],
    /// The heap's chunks by number (address / 2 MiB), each at its number's low
    /// bits; 0 for none. What tells a free that the block is this heap's
    /// ([`holds`](Self::holds)), beside the lists: a look at the chunk's header
    /// takes a page of its own for each chunk. Of two chunks with one place
    /// the later has it. Owner only.
    near: [AtomicUsize; NEAR],
    /// Large blocks freed by other threads, as [`remote`](Self::remote).
    remote_large: AtomicPtr<u8>,
    /// Pages of the large blocks in use; the most since the last request
    /// ended or, in a kept heap, since it was last [trimmed](Self::trim).
    /// Owner only.
    large: AtomicUsize,
    large_top: AtomicUsize,
    /// The chunk a large block was last taken from or freed in, where the
    /// search for the next one starts; null for the first. Owner only.
    roomy: AtomicPtr<Chunk>,
    /// The first chunk (`main_chunk`), head of the chunk list; null before
    /// the first chunk is obtained. Never given back. Owner only.
    first: AtomicPtr<Chunk>,
    /// The last chunk of the list, where new chunks are appended. Owner
    /// only.
    last: AtomicPtr<Chunk>,
    /// The chunk that most recently provided pages: tried first. Owner
    /// only.
    current: AtomicPtr<Chunk>,
    /// Chunks held.
    chunks: AtomicUsize,
    /// Chunks held when the last [`gc`](Self::gc) finished. Owner only.
    gc_chunks: AtomicUsize,
    /// Pages in use when the last [`gc`](Self::gc) finished. Owner only.
    gc_pages: AtomicUsize,
    /// The pages the last request had in use. Owner only.
    last_pages: AtomicUsize,
    /// Bytes in use as [`has_loosened`](Self::has_loosened) was last asked, and
    /// those the last collection left free in runs with a block in use.
    seen_live: AtomicUsize,
    gc_free: AtomicUsize,
    /// How many pages requests usually take, and how many of the first chunks
    /// have the memory of what they took
    /// ([`keep_the_usual`](Self::keep_the_usual)).
    usual_pages: AtomicUsize,
    held_chunks: AtomicUsize,
    /// The allocator this heap is a field of, type-erased, with the whole
    /// allocator's provenance ([`set_home`](Self::set_home)); copied into
    /// every chunk header ([`chunk_home`]). Null until set.
    home: AtomicPtr<u8>,
}

/// How many pages (beyond those in use after the last collection) the
/// request-end collection lets the free lists hold before it runs
/// ([`Heap::gc_at_request_end`]): 32 MiB (sixteen 2 MiB chunks of steady-state
/// opcache + request working set, matching `zend_mm_shutdown`'s cached-chunk
/// reuse so WordPress/MediaWiki requests do not scan free lists on cached
/// responses).
const GC_SLACK_PAGES: usize = 16384;
/// Extra 2 MiB chunks (beyond the baseline left by the last collection) that
/// [`Heap::gc_at_request_end`] keeps cached for subsequent requests before
/// walking free lists.
const GC_SLACK_CHUNKS: usize = 32;
/// The bytes that may become free in a kept heap before it is collected.
const LOOSE_BYTES: usize = 256 << 10;
/// The bytes the few blocks a request left in its heap may hold
/// ([`Heap::start_anew`]).
const HELD_BYTES: usize = 256 << 10;
/// The pages in use of a chunk from which on it counts as one a request took
/// ([`Heap::keep_the_usual`]), not as one with only a few blocks left in it.
const TAKEN_PAGES: usize = 64;

/// Places of [`Heap::near`]: chunks that lie within 256 MiB have one each. (Of
/// two with one place, every free in one of them after a free in the other goes
/// the long way.)
const NEAR: usize = 128;

/// Gives the memory of the pages of `chunk` that no run has back to the system.
///
/// # Safety
///
/// `chunk` is a live chunk of a heap the calling thread owns.
unsafe fn trim_chunk(chunk: *mut Chunk) {
    // SAFETY: the owner's header.
    let c = unsafe { &*chunk };
    let mut from = FIRST_PAGE;
    while let Some(run) = next_free_run(&c.free_map, from) {
        from = run.end;
        // SAFETY: pages of the chunk that no run has: nothing reads them
        // before a run is carved there, which writes them first.
        unsafe {
            crate::huge_pages::give_back(
                chunk.cast::<u8>().add(run.start * PAGE_SIZE),
                run.len() * PAGE_SIZE,
            );
        }
    }
}

/// Empty chunks a heap keeps when a freed large block leaves one more
/// (`heap->cached_chunks`); that goes back to the inner allocator.
const CACHED_CHUNKS: usize = 2;

impl Heap {
    pub(crate) const fn new() -> Self {
        Self {
            free: [const { AtomicPtr::new(ptr::null_mut()) }; BINS],
            remote: [const { AtomicPtr::new(ptr::null_mut()) }; BINS],
            live: [const { AtomicU32::new(0) }; BINS],
            near: [const { AtomicUsize::new(0) }; NEAR],
            remote_large: AtomicPtr::new(ptr::null_mut()),
            large: AtomicUsize::new(0),
            large_top: AtomicUsize::new(0),
            roomy: AtomicPtr::new(ptr::null_mut()),
            first: AtomicPtr::new(ptr::null_mut()),
            last: AtomicPtr::new(ptr::null_mut()),
            current: AtomicPtr::new(ptr::null_mut()),
            chunks: AtomicUsize::new(0),
            gc_chunks: AtomicUsize::new(0),
            gc_pages: AtomicUsize::new(0),
            seen_live: AtomicUsize::new(0),
            gc_free: AtomicUsize::new(0),
            usual_pages: AtomicUsize::new(0),
            held_chunks: AtomicUsize::new(0),
            last_pages: AtomicUsize::new(0),
            home: AtomicPtr::new(ptr::null_mut()),
        }
    }

    /// Records `home`, the allocator this heap is a field of, for the
    /// chunk headers made from now on ([`chunk_home`]). The allocator
    /// sets it whenever a thread takes the heap, so before any chunk
    /// exists; it never changes (the heap never moves: allocators are
    /// statics).
    pub(crate) fn set_home(&self, home: *const u8) {
        self.home.store(home.cast_mut(), Relaxed);
    }

    /// Whether the block `p` is surely one of this heap (`false`: ask its
    /// chunk's header, [`chunk_home`]). Asked by the owner only.
    #[inline(always)]
    #[allow(clippy::inline_always)] // in every small free
    pub(crate) fn holds(&self, p: *const u8) -> bool {
        let number = p.addr() >> CHUNK_SHIFT;
        self.near[number % NEAR].load(Relaxed) == number
    }

    /// Has [`holds`](Self::holds) know the heap's chunk with `p` in it.
    pub(crate) fn note_near(&self, p: *const u8) {
        let number = p.addr() >> CHUNK_SHIFT;
        self.near[number % NEAR].store(number, Relaxed);
    }

    /// The chunk with `p` in it leaves the heap.
    fn forget_near(&self, p: *const u8) {
        let number = p.addr() >> CHUNK_SHIFT;
        let place = &self.near[number % NEAR];
        if place.load(Relaxed) == number {
            place.store(0, Relaxed);
        }
    }

    /// Chunks held.
    pub(crate) fn chunks(&self) -> usize {
        self.chunks.load(Relaxed)
    }

    /// The fast half of `zend_mm_alloc_small()`: pops the head of bin
    /// `bin`'s free list, or returns null when the list is empty (the
    /// caller then goes to [`alloc`](Self::alloc), which carves a run).
    /// A load, a dependent load and a store; no call.
    ///
    /// # Safety
    ///
    /// The calling thread owns the heap and `bin < BINS`.
    #[inline]
    pub(crate) unsafe fn pop(&self, bin: usize) -> *mut u8 {
        // SAFETY: `bin < BINS` (contract).
        let head = unsafe { self.free_head(bin) };
        let p = head.load(Relaxed);
        if !p.is_null() {
            // SAFETY: `p` heads this bin's free list, which only the owner
            // (the caller) touches, so it is a free block holding a link.
            let next = unsafe { read_next(p) };
            head.store(next, Relaxed);
            prefetch(next);
            // SAFETY: forwarded contract.
            unsafe { self.count_live(bin) };
        }
        p
    }

    /// Counts a block of bin `bin` as handed out.
    ///
    /// # Safety
    ///
    /// The calling thread owns the heap and `bin < BINS`.
    #[inline(always)]
    #[allow(clippy::inline_always)] // one instruction in every allocation's fast path
    pub(crate) unsafe fn count_live(&self, bin: usize) {
        debug_assert!(bin < BINS);
        // SAFETY: `bin < BINS` (contract).
        let live = unsafe { self.live.get_unchecked(bin) };
        live.store(live.load(Relaxed).wrapping_add(1), Relaxed);
    }

    /// Whether bin `bin`'s free list holds a block ([`pop`](Self::pop)
    /// would give one).
    #[inline]
    pub(crate) fn has_free(&self, bin: usize) -> bool {
        self.free
            .get(bin)
            .is_some_and(|head| !head.load(Relaxed).is_null())
    }

    /// `zend_mm_free_small()` on the owner thread: pushes `p` onto bin
    /// `bin`'s free list. A load and two stores; no call.
    ///
    /// # Safety
    ///
    /// The calling thread owns the heap; `p` is a block of this heap
    /// allocated from bin `bin` (its layout maps to `bin` through
    /// [`small_bin`]) that is not used again.
    #[inline(always)]
    #[allow(clippy::inline_always)] // the hot half of every small free
    pub(crate) unsafe fn push(&self, p: *mut u8, bin: usize) {
        // SAFETY: a block's bin is below `BINS` (contract).
        let head = unsafe { self.free_head(bin) };
        // SAFETY: the block is being freed, so the caller has exclusive
        // access to it; the list is the owner's.
        unsafe { write_next(p, head.load(Relaxed)) };
        head.store(p, Relaxed);
        // SAFETY: as for the list.
        let live = unsafe { self.live.get_unchecked(bin) };
        live.store(live.load(Relaxed).wrapping_sub(1), Relaxed);
    }

    /// Bin `bin`'s free-list head (`heap->free_slot[bin_num]`), without
    /// the bounds check: every caller's bin comes from [`SIZE_INFO`] or a
    /// run's page-map entry, both below [`BINS`].
    ///
    /// # Safety
    ///
    /// `bin < BINS`.
    #[inline(always)]
    #[allow(clippy::inline_always)] // one address computation
    pub(crate) unsafe fn free_head(&self, bin: usize) -> &AtomicPtr<u8> {
        debug_assert!(bin < BINS);
        // SAFETY: `bin < BINS` (contract).
        unsafe { self.free.get_unchecked(bin) }
    }

    /// `zend_mm_alloc_small()`: a block of bin `bin`, or null when no
    /// chunk could be obtained (the caller then falls back to the inner
    /// allocator).
    ///
    /// # Safety
    ///
    /// The calling thread owns the heap, `bin < BINS`, and `inner` is the
    /// allocator this heap has always obtained its chunks from.
    #[inline]
    pub(crate) unsafe fn alloc<A: GlobalAlloc>(&self, inner: &A, bin: usize) -> *mut u8 {
        // SAFETY: forwarded contract.
        let p = unsafe { self.pop(bin) };
        if p.is_null() {
            // SAFETY: forwarded contract.
            return unsafe { self.alloc_slow(inner, bin) };
        }
        p
    }

    /// `zend_mm_alloc_small_slow()`: takes over the bin's remote frees, or
    /// carves a new run.
    ///
    /// # Safety
    ///
    /// As [`alloc`](Self::alloc), with the bin's free list empty.
    #[cold]
    #[inline(never)]
    unsafe fn alloc_slow<A: GlobalAlloc>(&self, inner: &A, bin: usize) -> *mut u8 {
        // SAFETY: forwarded contract.
        if unsafe { self.take_remote(bin) } {
            // SAFETY: forwarded contract.
            return unsafe { self.pop(bin) };
        }
        let size = usize::from(BIN_SIZE[bin]);
        let count = usize::from(BIN_ELEMENTS[bin]);
        // SAFETY: forwarded contract.
        let Some(run) = (unsafe { self.take_run(inner, bin) }) else {
            return ptr::null_mut();
        };
        // Element 0 is returned; 1..count become the free list, in address
        // order like zend_mm's.
        let mut next = ptr::null_mut();
        for i in (1..count).rev() {
            // SAFETY: `i * size < pages * PAGE_SIZE` (`count * size` fits the
            // run by construction of the tables), so the element lies in
            // the run, which nothing else references yet.
            unsafe {
                let e = run.add(i * size);
                write_next(e, next);
                next = e;
            }
        }
        self.free[bin].store(next, Relaxed);
        // SAFETY: forwarded contract.
        unsafe { self.count_live(bin) };
        run
    }

    /// `zend_mm_alloc_large()`: a block of `pages` pages, or null when no chunk
    /// could be obtained.
    ///
    /// # Safety
    ///
    /// The calling thread owns the heap; `1 <= pages <= USABLE_PAGES`; `inner`
    /// as in [`alloc`](Self::alloc).
    // Page counts are at most `PAGES`: nothing is truncated.
    #[inline(never)]
    pub(crate) unsafe fn alloc_large<A: GlobalAlloc>(&self, inner: &A, pages: usize) -> *mut u8 {
        // SAFETY: forwarded contract, for the whole function; a chunk found or
        // made is a live chunk of this heap without a reference to its header,
        // and `page..page + pages` are its pages, just marked in use.
        unsafe {
            self.take_remote_large();
            let (chunk, page) = if let Some(found) = self.find_large(pages) {
                found
            } else {
                let chunk = self.new_chunk(inner);
                if chunk.is_null() {
                    return ptr::null_mut();
                }
                let Some(page) = chunk_take(chunk, pages) else {
                    return ptr::null_mut();
                };
                (chunk, page)
            };
            self.roomy.store(chunk, Relaxed);
            (*chunk).map[page] = lrun(pages);
            self.count_large(self.large.load(Relaxed) + pages);
            chunk.cast::<u8>().add(page * PAGE_SIZE)
        }
    }

    /// The large blocks in use have `pages` pages now.
    fn count_large(&self, pages: usize) {
        self.large.store(pages, Relaxed);
        if pages > self.large_top.load(Relaxed) {
            self.large_top.store(pages, Relaxed);
        }
    }

    /// `pages` consecutive free pages from the chunk where a large block came
    /// or went last, else from the next one that has them.
    ///
    /// # Safety
    ///
    /// The calling thread owns the heap.
    unsafe fn find_large(&self, pages: usize) -> Option<(*mut Chunk, usize)> {
        let first = self.first.load(Relaxed);
        let roomy = self.roomy.load(Relaxed);
        let start = if roomy.is_null() { first } else { roomy };
        let mut chunk = start;
        while !chunk.is_null() {
            // SAFETY: a live chunk of this heap's list.
            if let Some(page) = unsafe { chunk_take(chunk, pages) } {
                return Some((chunk, page));
            }
            // SAFETY: as above.
            chunk = unsafe { (*chunk).next };
        }
        chunk = first;
        while chunk != start {
            // SAFETY: as above; `start` is on the list, after these.
            if let Some(page) = unsafe { chunk_take(chunk, pages) } {
                return Some((chunk, page));
            }
            // SAFETY: as above.
            chunk = unsafe { (*chunk).next };
        }
        None
    }

    /// `zend_mm_free_large()`. On a thread that is not the owner the block goes
    /// onto a list, as a small one does ([`free`](Self::free)).
    ///
    /// # Safety
    ///
    /// `p` is a live large block of this heap that is not used again, and
    /// `owner` is true only on the thread owning the heap; `inner` as in
    /// [`alloc`](Self::alloc).
    #[inline(never)]
    pub(crate) unsafe fn free_large<A: GlobalAlloc>(&self, inner: &A, p: *mut u8, owner: bool) {
        if !owner {
            // SAFETY: forwarded contract.
            unsafe { push_remote(&self.remote_large, p) };
            return;
        }
        // SAFETY: forwarded contract.
        let chunk = unsafe { self.release_large(p) };
        // SAFETY: a live chunk of this heap.
        let empty = unsafe { (*chunk).free_pages } as usize == USABLE_PAGES;
        if empty && chunk != self.first.load(Relaxed) && self.empty_chunks() > CACHED_CHUNKS {
            let mut prev = self.first.load(Relaxed);
            // SAFETY: the chunks of the list are live, and `chunk` is one of
            // them, not the first, without a page in use.
            unsafe {
                while (*prev).next != chunk {
                    prev = (*prev).next;
                }
                self.remove_chunk(inner, prev, chunk);
            }
        }
    }

    /// Chunks without a page in use.
    fn empty_chunks(&self) -> usize {
        let mut empty = 0;
        let mut chunk = self.first.load(Relaxed);
        while !chunk.is_null() {
            // SAFETY: `chunk` is a live chunk of this heap's list.
            unsafe {
                empty += usize::from((*chunk).free_pages as usize == USABLE_PAGES);
                chunk = (*chunk).next;
            }
        }
        empty
    }

    /// The pages of the large block `p` become free. Returns its chunk.
    ///
    /// # Safety
    ///
    /// The calling thread owns the heap; `p` as in [`free_large`](Self::free_large).
    unsafe fn release_large(&self, p: *mut u8) -> *mut Chunk {
        // SAFETY: forwarded contract; the run is in use.
        let chunk = unsafe {
            let (chunk, page, pages) = large_run_of(p);
            chunk_release(chunk, page, pages);
            self.large.store(self.large.load(Relaxed) - pages, Relaxed);
            chunk
        };
        self.roomy.store(chunk, Relaxed);
        chunk
    }

    /// `zend_mm_realloc_heap()` of a large block to `pages` pages where it is:
    /// it gives its last pages back, or takes those after it if they are free.
    /// Whether it could.
    ///
    /// # Safety
    ///
    /// The calling thread owns the heap; `p` is a live large block of it, and
    /// `1 <= pages <= USABLE_PAGES`.
    // Page counts are at most `PAGES`: nothing is truncated.
    #[allow(clippy::cast_possible_truncation)]
    pub(crate) unsafe fn resize_large(&self, p: *mut u8, pages: usize) -> bool {
        // SAFETY: forwarded contract; no other reference to the header is made
        // while `c` lives.
        unsafe {
            let (chunk, page, had) = large_run_of(p);
            if pages < had {
                chunk_release(chunk, page + pages, had - pages);
            } else if pages > had {
                let c = &mut *chunk;
                let (from, more) = (page + had, pages - had);
                if page + pages > PAGES
                    || bitmap_masks(from, more).any(|(word, mask)| c.free_map[word] & mask != 0)
                {
                    return false;
                }
                bitmap_set(&mut c.free_map, from, more);
                c.free_pages -= more as u32;
                c.free_tail = c.free_tail.max((page + pages) as u32);
            }
            (*chunk).map[page] = lrun(pages);
            self.count_large(self.large.load(Relaxed) + pages - had);
        }
        true
    }

    /// Frees the large blocks other threads gave back.
    ///
    /// # Safety
    ///
    /// The calling thread owns the heap.
    unsafe fn take_remote_large(&self) {
        if self.remote_large.load(Relaxed).is_null() {
            return;
        }
        let mut p = self.remote_large.swap(ptr::null_mut(), Acquire);
        while !p.is_null() {
            // SAFETY: the acquire swap gave the owner the whole stack, large
            // blocks of this heap that nobody uses.
            unsafe {
                let next = read_next(p);
                self.release_large(p);
                p = next;
            }
        }
    }

    /// The pages of a new run of bin `bin` (`zend_mm_alloc_pages`),
    /// recorded in the page map, or `None` when no chunk could be
    /// obtained.
    ///
    /// # Safety
    ///
    /// The calling thread owns the heap; `inner` as in [`alloc`](Self::alloc).
    unsafe fn take_run<A: GlobalAlloc>(&self, inner: &A, bin: usize) -> Option<*mut u8> {
        let pages = usize::from(BIN_PAGES[bin]);
        // SAFETY: forwarded contract.
        let (chunk, page) = if let Some(found) = unsafe { self.find_pages(pages) } {
            found
        } else {
            // SAFETY: forwarded contract.
            let chunk = unsafe { self.new_chunk(inner) };
            if chunk.is_null() {
                return None;
            }
            // A fresh chunk has every usable page free, more than any
            // run needs.
            // SAFETY: a live chunk of this heap, no header reference
            // outstanding.
            let page = unsafe { chunk_take(chunk, pages) }?;
            (chunk, page)
        };
        self.current.store(chunk, Relaxed);
        // SAFETY: `chunk` is a live chunk of this heap and `page..page +
        // pages` are its pages, just marked in use, below `PAGES`.
        unsafe {
            (*chunk).map[page] = srun(bin, 0);
            for i in 1..pages {
                (*chunk).map[page + i] = nrun(bin, i);
            }
            Some(chunk.cast::<u8>().add(page * PAGE_SIZE))
        }
    }

    /// `pages` consecutive free pages from the chunk that last provided
    /// some, else from the first chunk that has them.
    ///
    /// # Safety
    ///
    /// The calling thread owns the heap.
    unsafe fn find_pages(&self, pages: usize) -> Option<(*mut Chunk, usize)> {
        let current = self.current.load(Relaxed);
        if !current.is_null() {
            // SAFETY: `current` is a live chunk of this heap.
            if let Some(page) = unsafe { chunk_take(current, pages) } {
                return Some((current, page));
            }
        }
        let mut chunk = self.first.load(Relaxed);
        while !chunk.is_null() {
            if chunk != current {
                // SAFETY: a live chunk of this heap's list.
                if let Some(page) = unsafe { chunk_take(chunk, pages) } {
                    return Some((chunk, page));
                }
            }
            // SAFETY: as above.
            chunk = unsafe { (*chunk).next };
        }
        None
    }

    /// A new chunk from `inner`, initialised (`zend_mm_chunk_init`) and
    /// appended to the list; null when none could be obtained.
    ///
    /// # Safety
    ///
    /// The calling thread owns the heap; `inner` as in [`alloc`](Self::alloc).
    // `USABLE_PAGES` and `FIRST_PAGE` fit a `u32`.
    #[allow(clippy::cast_possible_truncation, clippy::cast_ptr_alignment)]
    unsafe fn new_chunk<A: GlobalAlloc>(&self, inner: &A) -> *mut Chunk {
        // SAFETY: `CHUNK_LAYOUT` has a non-zero size.
        let raw = unsafe { inner.alloc(CHUNK_LAYOUT) };
        if raw.is_null() {
            return ptr::null_mut();
        }
        if !mark_chunk(raw) {
            // SAFETY: allocated just above with this layout.
            unsafe { inner.dealloc(raw, CHUNK_LAYOUT) };
            return ptr::null_mut();
        }
        // The chunk is aligned to 2 MiB, far more than the header needs.
        let chunk = raw.cast::<Chunk>();
        // SAFETY: `chunk` is a fresh 2 MiB block that holds the header, and
        // the list's chunks are live.
        unsafe {
            chunk.write(Chunk {
                heap: AtomicPtr::new(ptr::from_ref(self).cast_mut()),
                home: AtomicPtr::new(self.home.load(Relaxed)),
                next: ptr::null_mut(),
                free_pages: USABLE_PAGES as u32,
                free_tail: FIRST_PAGE as u32,
                free_map: [0; BITMAP_WORDS],
                map: [0; PAGES],
            });
            // The header page is in use.
            (*chunk).free_map[0] = (1u64 << FIRST_PAGE) - 1;
            (*chunk).map[0] = lrun(FIRST_PAGE);
            self.append(chunk);
        }
        chunk
    }

    /// `zend_mm_free_small()`: puts the block `p` of bin `bin` back. On
    /// the owner thread it goes onto the bin's free list; on any other
    /// thread onto the bin's remote list.
    ///
    /// # Safety
    ///
    /// `p` is a live block of this heap allocated from bin `bin` (its
    /// layout maps to `bin` through [`small_bin`]) that is not used again,
    /// and `owner` is true only on the thread owning the heap.
    #[inline]
    pub(crate) unsafe fn free(&self, p: *mut u8, bin: usize, owner: bool) {
        if owner {
            // SAFETY: forwarded contract.
            unsafe { self.push(p, bin) };
        } else {
            // SAFETY: forwarded contract.
            unsafe { self.free_remote(p, bin) };
        }
    }

    /// Pushes `p` onto bin `bin`'s remote list.
    ///
    /// # Safety
    ///
    /// As [`free`](Self::free).
    #[cold]
    #[inline(never)]
    unsafe fn free_remote(&self, p: *mut u8, bin: usize) {
        // SAFETY: forwarded contract.
        unsafe { push_remote(&self.remote[bin], p) };
    }

    /// `zend_mm_gc()`: gives the pages of runs without a live element back
    /// to their chunks, and chunks left without a used page (except the
    /// first) back to `inner`. Returns the bytes released (the freed
    /// runs' pages).
    ///
    /// Blocks on the remote lists are free too: they are taken over
    /// first. Nothing a live block refers to is touched: a run is released
    /// only when every one of its elements was found on a free list.
    ///
    /// # Safety
    ///
    /// The calling thread owns the heap; `inner` as in [`alloc`](Self::alloc).
    pub(crate) unsafe fn gc<A: GlobalAlloc>(&self, inner: &A) -> usize {
        // SAFETY: forwarded contract.
        let freed = unsafe {
            self.gc_take_remote();
            self.gc_count_and_unlink();
            let freed = self.gc_release_runs();
            self.gc_release_chunks(inner);
            freed
        };
        self.gc_chunks.store(self.chunks(), Relaxed);
        let live = self.live_bytes();
        self.seen_live.store(live, Relaxed);
        // SAFETY: forwarded contract.
        let (pages, free) = unsafe { (self.used_pages(), self.free_bytes(live)) };
        self.gc_pages.store(pages, Relaxed);
        self.gc_free.store(free, Relaxed);
        freed
    }

    /// The end of a request: [`request_ends`](Self::request_ends), then
    /// [`gc`](Self::gc) if the heap still holds more than
    /// [`GC_SLACK_CHUNKS`] chunks or [`GC_SLACK_PAGES`] pages beyond what the
    /// last collection left. (Usage figures count live bytes, so none of it
    /// changes what `memory_get_usage()` reports.) Returns the bytes
    /// released by the collection.
    ///
    /// # Safety
    ///
    /// As for [`gc`](Self::gc).
    pub(crate) unsafe fn gc_at_request_end<A: GlobalAlloc>(
        &self,
        inner: &A,
        for_once: bool,
    ) -> usize {
        // SAFETY: forwarded contract.
        let used = unsafe {
            self.request_ends();
            self.start_anew();
            self.keep_the_usual(for_once);
            self.used_pages()
        };
        let gc_chunks = self.gc_chunks.load(Relaxed);
        // Before the first collection (`gc_chunks == 0`, `gc_pages == 0`), a
        // fresh worker thread still gets the same steady-state slack budget
        // (`1 + GC_SLACK_CHUNKS` chunks, `GC_SLACK_PAGES` pages) so normal
        // requests never pay a multi-million-instruction free-list walk.
        let base_chunks = if gc_chunks == 0 { 1 } else { gc_chunks };
        if self.chunks() <= base_chunks.saturating_add(GC_SLACK_CHUNKS)
            && used <= self.gc_pages.load(Relaxed).saturating_add(GC_SLACK_PAGES)
        {
            return 0;
        }
        // SAFETY: forwarded contract.
        unsafe { self.gc(inner) }
    }

    /// `zend_mm_shutdown(heap, false, false)`: every bin without a live block
    /// gives its runs back to their chunks, so that the next request carves
    /// them anew: from the first pages on, in order of address, on the
    /// memory the last one used. Free lists carried over would hand out
    /// blocks in the order the last request freed them, all over the pages
    /// any request ever used; a table's elements then lie on a page each,
    /// which costs the processor a translation and a cache line each time
    /// it walks them.
    ///
    /// The chunks are kept (`cached_chunks`). A bin with blocks that outlive
    /// the request keeps its runs and its list, until another heap [takes
    /// them over](Self::adopt).
    ///
    /// # Safety
    ///
    /// The calling thread owns the heap.
    pub(crate) unsafe fn request_ends(&self) {
        // SAFETY: forwarded contract.
        let used = unsafe {
            self.gc_take_remote();
            self.used_pages()
        };
        // (Runs of small blocks are all still there; large blocks are not,
        // and may have been in any chunk.)
        let large = self.large.load(Relaxed);
        let top = self.large_top.swap(large, Relaxed);
        let used = used + top - large;
        self.roomy.store(ptr::null_mut(), Relaxed);
        self.last_pages.store(used, Relaxed);
        // SAFETY: forwarded contract.
        #[cfg(debug_assertions)]
        unsafe {
            self.check_live();
        }
        let mut idle = [false; BINS];
        let mut all = large == 0;
        for (bin, idle) in idle.iter_mut().enumerate() {
            *idle = self.live[bin].load(Relaxed) == 0;
            all &= *idle;
            if *idle {
                self.free[bin].store(ptr::null_mut(), Relaxed);
            }
        }
        let mut chunk = self.first.load(Relaxed);
        self.current.store(chunk, Relaxed);
        let (mut place, mut held) = (0, self.held_chunks.load(Relaxed));
        while !chunk.is_null() {
            // SAFETY: `chunk` is a live chunk of this heap's list, and no
            // block of an idle bin is in use or on a list.
            unsafe {
                place += 1;
                if top > large || PAGES - (*chunk).free_pages as usize > TAKEN_PAGES {
                    held = held.max(place);
                }
                if all {
                    chunk_empty(chunk);
                } else {
                    chunk_release_bins(chunk, &idle);
                }
                chunk = (*chunk).next;
            }
        }
        self.held_chunks.store(held, Relaxed);
    }

    /// Gives back the memory of the chunks beyond those that requests usually
    /// take: half of that is what the last one took, half what it was before
    /// (`avg_chunks_count` in `zend_mm_shutdown`). Requests that take as much
    /// as the ones before them keep all of it, and one that took it `for_once`
    /// doesn't count. The chunks stay in the heap.
    ///
    /// # Safety
    ///
    /// The calling thread owns the heap, whose [request ended](Self::request_ends).
    unsafe fn keep_the_usual(&self, for_once: bool) {
        let took = self.last_pages.load(Relaxed);
        let usual = match self.usual_pages.load(Relaxed) {
            0 => took,
            before if for_once => before,
            before => usize::midpoint(before, took),
        };
        self.usual_pages.store(usual, Relaxed);
        let keep = usual.div_ceil(PAGES).max(1);
        if self.held_chunks.load(Relaxed) <= keep {
            return;
        }
        let held = self.held_chunks.swap(keep, Relaxed);
        let mut chunk = self.first.load(Relaxed);
        for place in 0..held {
            if chunk.is_null() {
                break;
            }
            // SAFETY: `chunk` is a live chunk of this heap's list.
            unsafe {
                if place >= keep {
                    trim_chunk(chunk);
                }
                chunk = (*chunk).next;
            }
        }
    }

    /// The rest of [`request_ends`](Self::request_ends) where a few blocks
    /// that outlive the request hold more than [`HELD_BYTES`]: one of a bin is
    /// enough for all its runs to stay. Those without a block in use go back
    /// to their chunks. Otherwise each bin would keep the most any request
    /// needed of it, in the order the last one freed it, and every request
    /// write to all of that. The memory stays with the chunks: the next request
    /// takes no page fault for it.
    ///
    /// Where much is in use nothing happens: the walk over the free blocks
    /// would come after every request.
    ///
    /// # Safety
    ///
    /// The calling thread owns the heap; nothing is on a remote list.
    unsafe fn start_anew(&self) {
        let live = self.live_bytes();
        // SAFETY: forwarded contract.
        unsafe {
            let free = self.free_bytes(live);
            if free > HELD_BYTES && live < free / 8 {
                self.gc_count_and_unlink();
                self.gc_release_runs();
                self.current.store(self.first.load(Relaxed), Relaxed);
            }
        }
    }

    /// Compares the count of the blocks in use of every bin with its runs and
    /// its free list: giving back a run with a block in use would hand that
    /// out a second time. A build with debug assertions does it at every
    /// request's end.
    ///
    /// # Safety
    ///
    /// The calling thread owns the heap; nothing is on a remote list.
    #[cfg(debug_assertions)]
    unsafe fn check_live(&self) {
        let mut blocks = [0usize; BINS];
        let mut large = 0;
        let mut chunk = self.first.load(Relaxed);
        while !chunk.is_null() {
            // SAFETY: `chunk` is a live chunk of this heap's list.
            unsafe {
                for page in FIRST_PAGE..PAGES {
                    let info = (*chunk).map[page];
                    if info & (IS_SRUN | IS_LRUN) == IS_SRUN {
                        blocks[info_bin(info)] += usize::from(BIN_ELEMENTS[info_bin(info)]);
                    } else if info & (IS_SRUN | IS_LRUN) == IS_LRUN {
                        large += info_pages(info);
                    }
                }
                chunk = (*chunk).next;
            }
        }
        assert_eq!(large, self.large.load(Relaxed), "pages of large blocks");
        for (bin, blocks) in blocks.into_iter().enumerate() {
            let mut free = 0;
            let mut p = self.free[bin].load(Relaxed);
            while !p.is_null() && free <= blocks {
                free += 1;
                // SAFETY: a free block on the owner's list.
                p = unsafe { read_next(p) };
            }
            let live = self.live[bin].load(Relaxed) as usize;
            assert!(
                free + live == blocks,
                "blocks of {} bytes: {free} free and {live} in use of {blocks}",
                BIN_SIZE[bin]
            );
        }
    }

    /// The small blocks in use, address and size: those of the runs that are on
    /// no free list. For a build with debug assertions; `f` gets them one by
    /// one and must leave the heap alone.
    ///
    /// # Safety
    ///
    /// The calling thread owns the heap; nothing is on a remote list.
    #[cfg(debug_assertions)]
    pub(crate) unsafe fn blocks_in_use(&self, mut f: impl FnMut(*const u8, usize)) {
        for bin in 0..BINS {
            if self.live[bin].load(Relaxed) == 0 {
                continue;
            }
            let mut free = std::collections::HashSet::new();
            let mut p = self.free[bin].load(Relaxed);
            while !p.is_null() {
                free.insert(p.addr());
                // SAFETY: a free block on the owner's list.
                p = unsafe { read_next(p) };
            }
            let size = usize::from(BIN_SIZE[bin]);
            let mut chunk = self.first.load(Relaxed);
            while !chunk.is_null() {
                // SAFETY: `chunk` is a live chunk of this heap's list, and the
                // blocks lie in a run of it.
                unsafe {
                    for page in FIRST_PAGE..PAGES {
                        let info = (*chunk).map[page];
                        if info & (IS_SRUN | IS_LRUN) != IS_SRUN || info_bin(info) != bin {
                            continue;
                        }
                        let run = chunk.cast::<u8>().add(page * PAGE_SIZE);
                        for i in 0..usize::from(BIN_ELEMENTS[bin]) {
                            let block = run.add(i * size);
                            if !free.contains(&block.addr()) {
                                f(block, size);
                            }
                        }
                    }
                    chunk = (*chunk).next;
                }
            }
        }
    }

    /// Blocks handed out and not freed.
    pub(crate) fn live_blocks(&self) -> usize {
        let small: usize = self.live.iter().map(|n| n.load(Relaxed) as usize).sum();
        small + self.large.load(Relaxed)
    }

    /// Takes over the chunks of `from` that have a block in use, with those
    /// blocks and the free ones beside them, and returns the bytes in use
    /// there. `from` keeps its empty chunks.
    ///
    /// What outlives the requests lies among their blocks otherwise, and
    /// each bin it is in goes on with its free list
    /// ([`request_ends`](Self::request_ends)).
    ///
    /// # Safety
    ///
    /// The calling thread owns both heaps, which are statics' (another
    /// thread that frees a block meanwhile reaches either), and which obtain
    /// their chunks from allocators that may give back one another's.
    pub(crate) unsafe fn adopt(&self, from: &Heap) -> usize {
        // SAFETY: forwarded contract.
        unsafe {
            from.gc_take_remote();
            from.gc_count_and_unlink();
            from.gc_release_runs();
        }
        let large = from.large.swap(0, Relaxed);
        from.large_top.store(0, Relaxed);
        from.roomy.store(ptr::null_mut(), Relaxed);
        self.count_large(self.large.load(Relaxed) + large);
        let mut bytes = large * PAGE_SIZE;
        for bin in 0..BINS {
            let live = from.live[bin].swap(0, Relaxed);
            bytes += live as usize * usize::from(BIN_SIZE[bin]);
            let mine = self.live[bin].load(Relaxed).wrapping_add(live);
            self.live[bin].store(mine, Relaxed);
            let head = from.free[bin].swap(ptr::null_mut(), Relaxed);
            if head.is_null() {
                continue;
            }
            let mut tail = head;
            // SAFETY: the list of free blocks, its owner's; now one list
            // with this heap's.
            unsafe {
                loop {
                    let next = read_next(tail);
                    if next.is_null() {
                        break;
                    }
                    tail = next;
                }
                write_next(tail, self.free[bin].load(Relaxed));
            }
            self.free[bin].store(head, Relaxed);
        }
        let mut chunk = from.first.swap(ptr::null_mut(), Relaxed);
        from.last.store(ptr::null_mut(), Relaxed);
        from.chunks.store(0, Relaxed);
        while !chunk.is_null() {
            // SAFETY: a live chunk of the list `from` had; its header is
            // the owner's, but for the two atomics.
            unsafe {
                let next = (*chunk).next;
                from.forget_near(chunk.cast());
                let to = if (*chunk).free_pages as usize == USABLE_PAGES {
                    from
                } else {
                    (*chunk).heap.store(ptr::from_ref(self).cast_mut(), Relaxed);
                    (*chunk).home.store(self.home.load(Relaxed), Relaxed);
                    self
                };
                to.append(chunk);
                chunk = next;
            }
        }
        from.current.store(from.first.load(Relaxed), Relaxed);
        bytes
    }

    /// Appends `chunk` to the list.
    ///
    /// # Safety
    ///
    /// The calling thread owns the heap; `chunk` is a live chunk of it that
    /// is on no list.
    unsafe fn append(&self, chunk: *mut Chunk) {
        let last = self.last.load(Relaxed);
        // SAFETY: the list's chunks are live, as is `chunk`.
        unsafe {
            (*chunk).next = ptr::null_mut();
            if last.is_null() {
                self.first.store(chunk, Relaxed);
            } else {
                (*last).next = chunk;
            }
        }
        self.last.store(chunk, Relaxed);
        self.chunks.fetch_add(1, Relaxed);
        self.note_near(chunk.cast());
    }

    /// Whether [`LOOSE_BYTES`] more are free among the blocks in use than the
    /// last collection left there: what it could not give back is not looked
    /// for again. Or whether large blocks took that much more since then than
    /// they do now: their pages are no run's (what compiling a pattern takes for
    /// a moment). For the end of each request, most of which change nothing in
    /// the heap.
    ///
    /// # Safety
    ///
    /// The calling thread owns the heap.
    pub(crate) unsafe fn has_loosened(&self) -> bool {
        let live = self.live_bytes();
        let changed = self.seen_live.swap(live, Relaxed) != live;
        let top = self.large_top.load(Relaxed);
        let freed = top.saturating_sub(self.large.load(Relaxed)) * PAGE_SIZE;
        if freed > LOOSE_BYTES {
            return true;
        }
        // SAFETY: forwarded contract.
        changed && unsafe { self.free_bytes(live) } > self.gc_free.load(Relaxed) + LOOSE_BYTES
    }

    /// Bytes of the blocks handed out and not freed.
    fn live_bytes(&self) -> usize {
        let small: usize = (0..BINS)
            .map(|bin| self.live[bin].load(Relaxed) as usize * usize::from(BIN_SIZE[bin]))
            .sum();
        small + self.large.load(Relaxed) * PAGE_SIZE
    }

    /// Bytes in runs beside the `live` ones in use.
    ///
    /// # Safety
    ///
    /// The calling thread owns the heap.
    unsafe fn free_bytes(&self, live: usize) -> usize {
        // SAFETY: forwarded contract.
        let used = unsafe { self.used_pages() } - self.chunks() * FIRST_PAGE;
        (used * PAGE_SIZE).saturating_sub(live)
    }

    /// Gives the memory of the pages not in use back to the system; the
    /// chunks keep their places.
    ///
    /// # Safety
    ///
    /// The calling thread owns the heap.
    pub(crate) unsafe fn trim(&self) {
        self.large_top.store(self.large.load(Relaxed), Relaxed);
        let mut chunk = self.first.load(Relaxed);
        while !chunk.is_null() {
            // SAFETY: `chunk` is a live chunk of this heap's list.
            unsafe {
                trim_chunk(chunk);
                chunk = (*chunk).next;
            }
        }
    }

    /// Pages in use over all chunks, the header pages included.
    ///
    /// # Safety
    ///
    /// The calling thread owns the heap.
    pub(crate) unsafe fn used_pages(&self) -> usize {
        let mut used = 0;
        let mut chunk = self.first.load(Relaxed);
        while !chunk.is_null() {
            // SAFETY: `chunk` is a live chunk of this heap's list, read
            // through the raw pointer.
            unsafe {
                used += PAGES - (*chunk).free_pages as usize;
                chunk = (*chunk).next;
            }
        }
        used
    }

    /// The first step of [`gc`](Self::gc): takes over what other threads
    /// freed, of every bin.
    ///
    /// # Safety
    ///
    /// The calling thread owns the heap.
    unsafe fn gc_take_remote(&self) {
        // SAFETY: forwarded contract.
        unsafe { self.take_remote_large() };
        for bin in 0..BINS {
            // SAFETY: forwarded contract.
            unsafe { self.take_remote(bin) };
        }
    }

    /// Puts the blocks on bin `bin`'s remote list on its free list. Whether
    /// there were any.
    ///
    /// # Safety
    ///
    /// The calling thread owns the heap and `bin < BINS`.
    unsafe fn take_remote(&self, bin: usize) -> bool {
        if self.remote[bin].load(Relaxed).is_null() {
            return false;
        }
        let mut p = self.remote[bin].swap(ptr::null_mut(), Acquire);
        let mut any = false;
        while !p.is_null() {
            // SAFETY: the acquire swap made the pushers' links visible and
            // gave the owner exclusive access to the whole stack, whose
            // blocks lie in live chunks.
            unsafe {
                let next = read_next(p);
                let heap = chunk_heap(p);
                if ptr::eq(heap, self) {
                    self.push(p, bin);
                    any = true;
                } else {
                    // Its chunk changed hands ([`adopt`](Self::adopt)) while
                    // the other thread was freeing it.
                    (*heap).free_remote(p, bin);
                }
                p = next;
            }
        }
        any
    }

    /// The second step of [`gc`](Self::gc): counts the free elements of
    /// every run in its first page's map entry, then unlinks the elements
    /// of runs that are entirely free.
    ///
    /// # Safety
    ///
    /// The calling thread owns the heap.
    unsafe fn gc_count_and_unlink(&self) {
        for (bin, free) in self.free.iter().enumerate() {
            let head = free.load(Relaxed);
            if head.is_null() {
                continue;
            }
            let elements = usize::from(BIN_ELEMENTS[bin]);
            let single_page = BIN_PAGES[bin] == 1;
            let mut has_empty = false;
            let mut p = head;
            while !p.is_null() {
                // SAFETY: `p` is a free block of this heap on the owner's
                // list; its chunk is live. Single-page bins (`BIN_PAGES[bin] == 1`,
                // covering bins 0..16, 18, 19) always live on their run's first
                // page, avoiding the `IS_LRUN` branch in `run_of`.
                let (chunk, page) = if single_page {
                    #[expect(
                        clippy::cast_ptr_alignment,
                        reason = "a chunk's address is CHUNK_SIZE-aligned"
                    )]
                    let chunk = p.map_addr(|a| a & !(CHUNK_SIZE - 1)).cast::<Chunk>();
                    let page = (p.addr() & (CHUNK_SIZE - 1)) / PAGE_SIZE;
                    (chunk, page)
                } else {
                    // SAFETY: as above.
                    unsafe { run_of(p) }
                };
                // SAFETY: `page` is a page of the live chunk.
                let info = unsafe { (*chunk).map[page] };
                let count = info_count(info) + 1;
                // The run's first page must say "small run of this bin". A
                // block is on its free list once, so more free elements
                // than the run holds means a corrupted list (most likely a
                // cycle, which would loop here forever).
                if info & (IS_SRUN | IS_LRUN) != IS_SRUN
                    || info_bin(info) != bin
                    || count > elements
                {
                    heap_corrupted();
                }
                has_empty |= count == elements;
                // SAFETY: as above.
                unsafe {
                    (*chunk).map[page] = srun(bin, count);
                    p = read_next(p);
                }
            }
            if !has_empty {
                continue;
            }
            let mut new_head: *mut u8 = ptr::null_mut();
            let mut tail_next: *mut *mut u8 = &raw mut new_head;
            let mut p = head;
            while !p.is_null() {
                // SAFETY: as in the counting pass.
                let next = unsafe { read_next(p) };
                let (chunk, page) = if single_page {
                    #[expect(
                        clippy::cast_ptr_alignment,
                        reason = "a chunk's address is CHUNK_SIZE-aligned"
                    )]
                    let chunk = p.map_addr(|a| a & !(CHUNK_SIZE - 1)).cast::<Chunk>();
                    let page = (p.addr() & (CHUNK_SIZE - 1)) / PAGE_SIZE;
                    (chunk, page)
                } else {
                    // SAFETY: as in the counting pass.
                    unsafe { run_of(p) }
                };
                // SAFETY: as in the counting pass.
                if info_count(unsafe { (*chunk).map[page] }) != elements {
                    #[expect(
                        clippy::cast_ptr_alignment,
                        reason = "heap blocks are 8-aligned, see above"
                    )]
                    // SAFETY: `tail_next` points to either `new_head` or the
                    // `next` word of the previous retained free block.
                    unsafe {
                        *tail_next = p;
                        tail_next = p.cast::<*mut u8>();
                    }
                }
                p = next;
            }
            // SAFETY: terminate the retained chain and store the new head once.
            unsafe { *tail_next = ptr::null_mut() };
            free.store(new_head, Relaxed);
        }
    }

    /// Gives `chunk`, which comes after `prev` in the list, back to `inner`.
    ///
    /// # Safety
    ///
    /// The calling thread owns the heap; both are live chunks of its list, and
    /// `chunk` has no page in use; `inner` as in [`alloc`](Self::alloc).
    unsafe fn remove_chunk<A: GlobalAlloc>(&self, inner: &A, prev: *mut Chunk, chunk: *mut Chunk) {
        // SAFETY: forwarded contract.
        unsafe { (*prev).next = (*chunk).next };
        if self.last.load(Relaxed) == chunk {
            self.last.store(prev, Relaxed);
        }
        if self.current.load(Relaxed) == chunk {
            self.current.store(self.first.load(Relaxed), Relaxed);
        }
        if self.roomy.load(Relaxed) == chunk {
            self.roomy.store(ptr::null_mut(), Relaxed);
        }
        self.chunks.fetch_sub(1, Relaxed);
        let raw = chunk.cast::<u8>();
        self.forget_near(raw);
        unmark_chunk(raw);
        // SAFETY: obtained from `inner` with this layout; no block of it is
        // live.
        unsafe { inner.dealloc(raw, CHUNK_LAYOUT) };
    }

    /// The third step of [`gc`](Self::gc): frees the pages of the empty
    /// runs and resets the counters. Returns the bytes released.
    ///
    /// # Safety
    ///
    /// The calling thread owns the heap.
    unsafe fn gc_release_runs(&self) -> usize {
        let mut collected = 0;
        let mut chunk = self.first.load(Relaxed);
        while !chunk.is_null() {
            // (`chunk` is a live chunk of this heap's list; the header is
            // reached through the raw pointer, one access at a time.)
            let mut i = FIRST_PAGE;
            loop {
                // Re-read: releasing the run that ends at the tail lowers
                // it.
                // SAFETY: as above.
                let free_tail = unsafe { (*chunk).free_tail } as usize;
                if i >= free_tail {
                    break;
                }
                // SAFETY: as above.
                if !bitmap_is_set(unsafe { &(*chunk).free_map }, i) {
                    i += 1;
                    continue;
                }
                // SAFETY: as above.
                let info = unsafe { (*chunk).map[i] };
                if info & IS_SRUN == 0 {
                    // A large block's run (`ZEND_MM_LRUN`).
                    i += info_pages(info).max(1);
                    continue;
                }
                if info & IS_LRUN != 0 {
                    // The walk goes from run to run, so this is a run's
                    // first page: it cannot hold an `nrun` offset.
                    heap_corrupted();
                }
                let bin = info_bin(info);
                let pages = usize::from(BIN_PAGES[bin]);
                if info_count(info) == usize::from(BIN_ELEMENTS[bin]) {
                    // All elements are free (and were unlinked).
                    // SAFETY: a run in use of this live chunk.
                    unsafe { chunk_release(chunk, i, pages) };
                    collected += pages;
                } else {
                    // Reset the counter.
                    // SAFETY: as above.
                    unsafe { (*chunk).map[i] = srun(bin, 0) };
                }
                i += pages;
            }
            // SAFETY: as above.
            chunk = unsafe { (*chunk).next };
        }
        collected * PAGE_SIZE
    }

    /// The last step of [`gc`](Self::gc): gives chunks without a used page
    /// back to `inner` (except the first).
    ///
    /// # Safety
    ///
    /// The calling thread owns the heap; `inner` as in [`alloc`](Self::alloc).
    unsafe fn gc_release_chunks<A: GlobalAlloc>(&self, inner: &A) {
        let mut prev: *mut Chunk = ptr::null_mut();
        let mut chunk = self.first.load(Relaxed);
        while !chunk.is_null() {
            // SAFETY: `chunk` is a live chunk of this heap's list.
            let next = unsafe { (*chunk).next };
            // SAFETY: as above.
            let free_pages = unsafe { (*chunk).free_pages } as usize;
            if free_pages == USABLE_PAGES && !prev.is_null() {
                // SAFETY: `prev` is the live predecessor of `chunk`, which has
                // no page in use.
                unsafe { self.remove_chunk(inner, prev, chunk) };
            } else {
                prev = chunk;
            }
            chunk = next;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::alloc::System;

    fn layout(size: usize, align: usize) -> Layout {
        Layout::from_size_align(size, align).expect("layout")
    }

    /// The owner's free list of `bin`, head first.
    fn free_list(heap: &Heap, bin: usize) -> Vec<*mut u8> {
        let mut list = Vec::new();
        let mut p = heap.free[bin].load(Relaxed);
        while !p.is_null() {
            list.push(p);
            // SAFETY: a free block on the owner's list (this thread's).
            p = unsafe { read_next(p) };
        }
        list
    }

    /// `System`, logging the chunks given back to it: the address, and
    /// whether the chunk map still marked it. The map is read before the
    /// chunk is freed, while no other heap can have obtained the address
    /// (tests run in parallel, and `System` reuses freed chunks at once).
    #[derive(Debug, Default)]
    struct ChunkLog {
        given_back: std::sync::Mutex<Vec<(usize, bool)>>,
    }

    impl ChunkLog {
        /// The chunks given back so far, sorted.
        fn chunks_given_back(&self) -> Vec<(usize, bool)> {
            let mut chunks = self.given_back.lock().expect("log").clone();
            chunks.sort_unstable();
            chunks
        }
    }

    // SAFETY: every call is forwarded to `System` unchanged; logging only
    // reads the chunk map and allocates through the test binary's own
    // allocator.
    unsafe impl GlobalAlloc for ChunkLog {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            // SAFETY: the caller upholds `alloc`'s contract.
            unsafe { System.alloc(layout) }
        }

        unsafe fn dealloc(&self, p: *mut u8, layout: Layout) {
            if layout == CHUNK_LAYOUT {
                let marked = is_heap_block(p);
                self.given_back
                    .lock()
                    .expect("log")
                    .push((p.addr(), marked));
            }
            // SAFETY: the caller upholds `dealloc`'s contract.
            unsafe { System.dealloc(p, layout) }
        }
    }

    #[test]
    fn bin_tables_match_zend_alloc_sizes() {
        for (b, &size) in BIN_SIZE.iter().enumerate() {
            let size = usize::from(size);
            let pages = usize::from(BIN_PAGES[b]);
            assert_eq!(
                usize::from(BIN_ELEMENTS[b]),
                pages * PAGE_SIZE / size,
                "bin {b}: elements per run"
            );
            assert_eq!(size % 8, 0, "bin {b}");
            assert_eq!(small_size_to_bin(size), b, "bin {b}");
            if b > 0 {
                assert!(BIN_SIZE[b - 1] < BIN_SIZE[b], "bin {b}");
            }
        }
        assert_eq!(usize::from(BIN_SIZE[BINS - 1]), MAX_SMALL_SIZE);
        assert_eq!(PAGES, 512);
        assert_eq!(USABLE_PAGES, 511);
    }

    #[test]
    fn every_small_size_maps_to_the_smallest_fitting_bin() {
        for size in 0..=MAX_SMALL_SIZE {
            let b = small_size_to_bin(size);
            assert!(usize::from(BIN_SIZE[b]) >= size, "{size}");
            assert!(b == 0 || usize::from(BIN_SIZE[b - 1]) < size, "{size}");
            // `ZEND_MM_HEAP_PROTECTION` serves a smaller request from the
            // bin of `ZEND_MM_MIN_USEABLE_BIN_SIZE`.
            let served = small_size_to_bin(size.max(MIN_USEABLE_BIN_SIZE));
            assert_eq!(small_bin(layout(size, 1)), Some(served), "{size}");
        }
        assert_eq!(small_bin(layout(MAX_SMALL_SIZE + 1, 1)), None);
        assert_eq!(small_bin(layout(1 << 20, 8)), None);
    }

    #[test]
    fn aligned_requests_get_bins_of_aligned_elements() {
        for align in [1, 2, 4, 8, 16, 32, 64] {
            for size in 1..=MAX_SMALL_SIZE {
                let b = small_bin(layout(size, align)).expect("served");
                let elem = usize::from(BIN_SIZE[b]);
                assert!(elem >= size, "{size}/{align}");
                // Runs start on a page, so element `i` sits at `i * elem`.
                assert_eq!(elem % align, 0, "{size}/{align}");
            }
        }
        assert_eq!(small_bin(layout(8, 128)), None, "over-aligned");
        assert_eq!(small_bin(layout(64, 4096)), None, "page-aligned");
    }

    #[test]
    fn chunk_map_tracks_marked_chunks() {
        assert!(!is_heap_block(ptr::null()));
        let beyond = ptr::without_provenance::<u8>(1 << ADDRESS_BITS);
        assert!(!is_heap_block(beyond));
        assert!(!mark_chunk(beyond), "beyond the map");
        unmark_chunk(beyond);
        // A real chunk, so that no other allocation can live there; it is
        // leaked on purpose, marked.
        // SAFETY: non-zero size.
        let chunk = unsafe { System.alloc(CHUNK_LAYOUT) };
        assert!(!chunk.is_null());
        assert_eq!(chunk.addr() % CHUNK_SIZE, 0);
        assert!(!is_heap_block(chunk));
        assert!(mark_chunk(chunk));
        assert!(is_heap_block(chunk));
        assert!(is_heap_block(chunk.wrapping_add(CHUNK_SIZE / 2)));
        assert!(is_heap_block(chunk.wrapping_add(CHUNK_SIZE - 1)));
        unmark_chunk(chunk);
        assert!(!is_heap_block(chunk), "given back: no longer a heap block");
        assert!(!is_heap_block(chunk.wrapping_add(CHUNK_SIZE - 1)));
        assert!(mark_chunk(chunk));
        assert!(is_heap_block(chunk));
    }

    #[test]
    fn page_info_encoding_round_trips() {
        for bin in 0..BINS {
            let elements = usize::from(BIN_ELEMENTS[bin]);
            let info = srun(bin, elements);
            assert!(info & IS_SRUN != 0 && info & IS_LRUN == 0);
            assert_eq!((info_bin(info), info_count(info)), (bin, elements));
            assert_eq!(info_count(srun(bin, 0)), 0);
            for offset in 1..usize::from(BIN_PAGES[bin]) {
                let n = nrun(bin, offset);
                assert!(n & IS_SRUN != 0 && n & IS_LRUN != 0);
                assert_eq!((info_bin(n), info_count(n)), (bin, offset));
            }
        }
        let header = lrun(FIRST_PAGE);
        assert!(header & IS_SRUN == 0 && header & IS_LRUN != 0);
        assert_eq!(info_pages(header), FIRST_PAGE);
        assert!(std::mem::size_of::<Chunk>() <= PAGE_SIZE);
    }

    #[test]
    fn find_free_run_scans_across_words() {
        let mut map = [0u64; BITMAP_WORDS];
        map[0] = 1; // the header page
        assert_eq!(find_free_run(&map, 1), Some(1));
        assert_eq!(find_free_run(&map, USABLE_PAGES), Some(1));
        assert_eq!(find_free_run(&map, PAGES), None);
        // Pages 0..=61 in use: a 2-page hole at 62, then word 1 is free.
        map[0] = (1u64 << 62) - 1;
        assert_eq!(find_free_run(&map, 2), Some(62));
        assert_eq!(find_free_run(&map, 3), Some(62), "spans the word boundary");
        // Page 64 in use: 3 pages first fit at 65.
        map[1] = 1;
        assert_eq!(find_free_run(&map, 2), Some(62));
        assert_eq!(find_free_run(&map, 3), Some(65));
        // Everything in use but the last page.
        let mut full = [u64::MAX; BITMAP_WORDS];
        full[BITMAP_WORDS - 1] = u64::MAX >> 1;
        assert_eq!(find_free_run(&full, 1), Some(PAGES - 1));
        assert_eq!(find_free_run(&full, 2), None);
        assert_eq!(find_free_run(&[u64::MAX; BITMAP_WORDS], 1), None);
        // The bitmap helpers agree with the search.
        let mut m = [0u64; BITMAP_WORDS];
        bitmap_set(&mut m, 0, 70);
        assert!(bitmap_is_set(&m, 69) && !bitmap_is_set(&m, 70));
        assert_eq!(find_free_run(&m, 1), Some(70));
        bitmap_clear(&mut m, 60, 5);
        assert!(!bitmap_is_set(&m, 60) && !bitmap_is_set(&m, 64) && bitmap_is_set(&m, 65));
        assert_eq!(find_free_run(&m, 5), Some(60));
        assert_eq!(find_free_run(&m, 6), Some(70));
    }

    /// The searches say what a look at every page says.
    #[test]
    fn free_runs_are_found_as_page_by_page() {
        let mut seed = 88_172_645_463_325_252u64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for round in 0..400 {
            let mut map = [0u64; BITMAP_WORDS];
            for word in &mut map {
                *word = match (next() % 4, round % 3) {
                    (0, _) => 0,
                    (1, _) => u64::MAX,
                    (_, 0) => next() & next(),
                    (_, 1) => next() | next(),
                    _ => next() | (next() << (next() % 64)),
                };
            }
            let mut runs = Vec::new();
            let mut at = 0;
            while at < PAGES {
                let from = at;
                while at < PAGES && !bitmap_is_set(&map, at) {
                    at += 1;
                }
                if at > from {
                    runs.push(from..at);
                }
                at += 1;
            }
            let mut found = Vec::new();
            while let Some(run) = next_free_run(
                &map,
                found.last().map_or(0, |r: &std::ops::Range<usize>| r.end),
            ) {
                found.push(run);
            }
            assert_eq!(found, runs);
            for n in (1..=70).chain([100, 128, 129, 300, PAGES]) {
                let want = runs.iter().find(|r| r.len() >= n).map(|r| r.start);
                assert_eq!(find_free_run(&map, n), want, "{n} pages in {map:x?}");
            }
        }
    }

    #[test]
    fn chunk_pages_keep_an_exact_tail() {
        let mut free_map = [0u64; BITMAP_WORDS];
        free_map[0] = 1; // the header page
        let mut map = [0u32; PAGES];
        map[0] = lrun(FIRST_PAGE);
        let c = Box::into_raw(Box::new(Chunk {
            heap: AtomicPtr::new(ptr::null_mut()),
            home: AtomicPtr::new(ptr::null_mut()),
            next: ptr::null_mut(),
            free_pages: u32::try_from(USABLE_PAGES).expect("pages"),
            free_tail: u32::try_from(FIRST_PAGE).expect("page"),
            free_map,
            map,
        }));
        // SAFETY: `c` is a live header owned by this test; the helpers keep
        // no reference to it beyond their call.
        unsafe {
            // Runs A = 1-2, B = 3-5 and C = 6, from the tail.
            assert_eq!(chunk_take(c, 2), Some(1));
            assert_eq!(chunk_take(c, 3), Some(3));
            assert_eq!(chunk_take(c, 1), Some(6));
            assert_eq!(((*c).free_tail, (*c).free_pages), (7, 505));
            // B leaves a hole; releasing C, which ends at the tail, lowers
            // the tail over the hole down to A.
            chunk_release(c, 3, 3);
            assert_eq!((*c).free_tail, 7);
            chunk_release(c, 6, 1);
            assert_eq!(((*c).free_tail, (*c).free_pages), (3, 509));
            // No hole is left: carved from the tail again.
            assert_eq!(chunk_take(c, 4), Some(3));
            // A's two pages become a hole: a 3-page run goes past it, a
            // 1-page run fills it, first fit.
            chunk_release(c, 1, 2);
            assert_eq!(chunk_take(c, 3), Some(7));
            assert_eq!(chunk_take(c, 1), Some(1));
            assert_eq!((*c).free_tail, 10);
            // Back down, one exact step at a time.
            chunk_release(c, 7, 3);
            assert_eq!((*c).free_tail, 7, "page 6 is in use");
            chunk_release(c, 3, 4);
            assert_eq!((*c).free_tail, 2, "over A's free second page");
            assert!((&(*c).map)[3..7].iter().all(|&info| info == 0));
            chunk_release(c, 1, 1);
            assert_eq!(((*c).free_tail, (*c).free_pages), (1, 511));
            assert_eq!(chunk_take(c, USABLE_PAGES), Some(1));
            assert_eq!(chunk_take(c, 1), None, "full");
            drop(Box::from_raw(c));
        }
    }

    #[test]
    fn heap_carves_runs_and_reuses_freed_blocks() {
        let heap = Heap::new();
        let bin = small_size_to_bin(40);
        let per_run = usize::from(BIN_ELEMENTS[bin]);
        // SAFETY: this thread is the only user of `heap`; `bin < BINS`.
        let blocks: Vec<*mut u8> = (0..=per_run)
            .map(|_| unsafe { heap.alloc(&System, bin) })
            .collect();
        assert!(blocks.iter().all(|p| !p.is_null() && is_heap_block(*p)));
        assert_eq!(heap.chunks(), 1);
        // The first run starts right after the header page and is handed
        // out in address order, 40 bytes apart.
        assert_eq!(blocks[0].addr() % CHUNK_SIZE, FIRST_PAGE * PAGE_SIZE);
        for w in blocks[..per_run].windows(2) {
            assert_eq!(w[1].addr() - w[0].addr(), 40);
        }
        // The extra block starts the next run, one page further.
        assert_eq!(blocks[per_run].addr() - blocks[0].addr(), PAGE_SIZE);
        for &p in &blocks {
            // SAFETY: allocated above from `bin`, freed once, by the owner.
            unsafe { heap.free(p, bin, true) };
        }
        // LIFO: the last block freed is the next one handed out.
        // SAFETY: as above.
        let again = unsafe { heap.alloc(&System, bin) };
        assert_eq!(again, blocks[per_run]);
        // SAFETY: as above.
        unsafe { heap.free(again, bin, true) };
    }

    #[test]
    fn remote_frees_are_taken_over_when_the_list_runs_dry() {
        let heap = Heap::new();
        let bin = small_size_to_bin(3072);
        let per_run = usize::from(BIN_ELEMENTS[bin]);
        // SAFETY: this thread owns `heap`; `bin < BINS`.
        let run: Vec<*mut u8> = (0..per_run)
            .map(|_| unsafe { heap.alloc(&System, bin) })
            .collect();
        // Freed "by another thread": onto the remote list.
        for &p in &run {
            // SAFETY: allocated above, freed once.
            unsafe { heap.free(p, bin, false) };
        }
        // The owner's list is empty, so the next allocation takes the
        // remote list over instead of carving a new run.
        // SAFETY: as above.
        let reused: Vec<*mut u8> = (0..per_run)
            .map(|_| unsafe { heap.alloc(&System, bin) })
            .collect();
        let mut a: Vec<usize> = run.iter().map(|p| p.addr()).collect();
        let mut b: Vec<usize> = reused.iter().map(|p| p.addr()).collect();
        a.sort_unstable();
        b.sort_unstable();
        assert_eq!(a, b);
        assert_eq!(heap.chunks(), 1);
        for &p in &reused {
            // SAFETY: allocated above, freed once.
            unsafe { heap.free(p, bin, true) };
        }
    }

    #[test]
    fn heap_takes_a_new_chunk_when_the_current_one_is_full() {
        let heap = Heap::new();
        let bin = small_size_to_bin(2048);
        let pages = usize::from(BIN_PAGES[bin]);
        let elements = usize::from(BIN_ELEMENTS[bin]);
        // 511 usable pages per chunk, 4 pages (8 blocks) per run: 127 runs
        // fill a chunk (3 pages stay unused), one more run needs a second.
        let runs = USABLE_PAGES / pages;
        let n = runs * elements;
        // SAFETY: this thread owns `heap`; `bin < BINS`.
        let blocks: Vec<*mut u8> = (0..=n)
            .map(|_| unsafe { heap.alloc(&System, bin) })
            .collect();
        assert!(blocks.iter().all(|p| !p.is_null() && is_heap_block(*p)));
        assert_eq!(heap.chunks(), 2);
        assert_eq!(
            blocks[n - 1].addr() - blocks[0].addr(),
            (runs - 1) * pages * PAGE_SIZE + (elements - 1) * 2048
        );
        assert_eq!(blocks[n].addr() % CHUNK_SIZE, FIRST_PAGE * PAGE_SIZE);
        assert_ne!(blocks[n].addr() / CHUNK_SIZE, blocks[0].addr() / CHUNK_SIZE);
        for &p in &blocks {
            // SAFETY: allocated above, freed once.
            unsafe { heap.free(p, bin, true) };
        }
    }

    #[test]
    fn gc_frees_empty_runs_and_returns_empty_chunks() {
        let heap = Heap::new();
        let log = ChunkLog::default();
        let bin = small_size_to_bin(3072); // 4 elements per 3-page run
        let per_run = usize::from(BIN_ELEMENTS[bin]);
        let pages = usize::from(BIN_PAGES[bin]);
        let runs_per_chunk = USABLE_PAGES / pages;
        // Two chunks' worth of runs plus one run in a third chunk.
        let runs = 2 * runs_per_chunk + 1;
        // SAFETY: this thread owns `heap`, whose chunks all come from
        // `log`; `bin < BINS`.
        let blocks: Vec<*mut u8> = (0..runs * per_run)
            .map(|_| unsafe { heap.alloc(&log, bin) })
            .collect();
        assert!(blocks.iter().all(|p| !p.is_null()));
        assert_eq!(heap.chunks(), 3);
        // The chunk holding run `r`.
        let chunk_of = |r: usize| blocks[r * per_run].addr() & !(CHUNK_SIZE - 1);
        let (first, second, third) = (
            chunk_of(0),
            chunk_of(runs_per_chunk),
            chunk_of(2 * runs_per_chunk),
        );
        assert!(first != second && second != third && first != third);
        // SAFETY: as above. Nothing is free yet, so nothing is collected.
        assert_eq!(unsafe { heap.gc(&log) }, 0);
        assert_eq!(log.chunks_given_back(), [] as [(usize, bool); 0]);
        // The middle chunk's blocks are freed: its runs come back and the
        // chunk goes back; the list now runs from the first to the third.
        let middle = runs_per_chunk * per_run..2 * runs_per_chunk * per_run;
        for &p in &blocks[middle.clone()] {
            // SAFETY: allocated above, freed once, by the owner.
            unsafe { heap.free(p, bin, true) };
        }
        // SAFETY: as above.
        let freed = unsafe { heap.gc(&log) };
        assert_eq!(freed, runs_per_chunk * pages * PAGE_SIZE);
        assert_eq!(heap.chunks(), 2);
        assert_eq!(
            log.chunks_given_back(),
            vec![(second, false)],
            "unmarked before it went back"
        );
        assert_eq!(free_list(&heap, bin), [] as [*mut u8; 0]);
        // Then everything else: the third chunk goes too, the first stays.
        for (i, &p) in blocks.iter().enumerate() {
            if !middle.contains(&i) {
                // SAFETY: as above.
                unsafe { heap.free(p, bin, true) };
            }
        }
        let rest = runs - runs_per_chunk;
        assert_eq!(free_list(&heap, bin).len(), rest * per_run);
        // SAFETY: as above.
        let freed = unsafe { heap.gc(&log) };
        assert_eq!(freed, rest * pages * PAGE_SIZE);
        assert_eq!(heap.chunks(), 1);
        assert!(free_list(&heap, bin).is_empty(), "no free element left");
        let mut both = vec![(second, false), (third, false)];
        both.sort_unstable();
        assert_eq!(log.chunks_given_back(), both);
        assert!(is_heap_block(blocks[0]), "the first chunk is kept");
        // The first chunk's pages are reused from the start (its tail came
        // down to the first page).
        // SAFETY: as above.
        let again = unsafe { heap.alloc(&log, bin) };
        assert_eq!(again, blocks[0]);
        assert_eq!(free_list(&heap, bin).len(), per_run - 1);
        // SAFETY: as above.
        assert_eq!(unsafe { heap.gc(&log) }, 0, "a run in use is kept");
        assert_eq!(free_list(&heap, bin).len(), per_run - 1);
        // Once the first chunk is full, a new chunk is appended to it (the
        // list's end moved back to the first chunk).
        // SAFETY: as above.
        let more: Vec<*mut u8> = (0..runs_per_chunk * per_run)
            .map(|_| unsafe { heap.alloc(&log, bin) })
            .collect();
        assert_eq!(heap.chunks(), 2);
        for &p in more.iter().chain([again].iter()) {
            // SAFETY: allocated above, freed once, by the owner.
            unsafe { heap.free(p, bin, true) };
        }
        // SAFETY: as above.
        let freed = unsafe { heap.gc(&log) };
        assert_eq!(freed, (runs_per_chunk + 1) * pages * PAGE_SIZE);
        assert_eq!(heap.chunks(), 1, "the first chunk is never given back");
        assert_eq!(log.chunks_given_back().len(), 3);
    }

    #[test]
    fn gc_keeps_runs_with_live_blocks() {
        let heap = Heap::new();
        let bin = small_size_to_bin(1024); // 8 elements per 2-page run
        let per_run = usize::from(BIN_ELEMENTS[bin]);
        // SAFETY: this thread owns `heap`; `bin < BINS`.
        let first: Vec<*mut u8> = (0..per_run)
            .map(|_| unsafe { heap.alloc(&System, bin) })
            .collect();
        // SAFETY: as above.
        let second: Vec<*mut u8> = (0..per_run)
            .map(|_| unsafe { heap.alloc(&System, bin) })
            .collect();
        // All of the second run and all but one block of the first are
        // freed.
        for &p in second.iter().chain(&first[1..]) {
            // SAFETY: allocated above, freed once, by the owner.
            unsafe { heap.free(p, bin, true) };
        }
        // SAFETY: this thread owns `heap`.
        assert_eq!(unsafe { heap.gc(&System) }, 2 * PAGE_SIZE);
        // The first run's free blocks are still on the list, LIFO.
        let list = free_list(&heap, bin);
        assert_eq!(list.len(), per_run - 1);
        assert!(list.iter().all(|p| first[1..].contains(p)));
        assert_eq!(list[0], first[per_run - 1]);
        // The second run's pages are free again: the next 2-page run of a
        // different bin lands there, before the never-used tail.
        let other = small_size_to_bin(896);
        assert_eq!(BIN_PAGES[other], 2);
        // SAFETY: as above.
        let q = unsafe { heap.alloc(&System, other) };
        assert_eq!(q, second[0]);
        assert_eq!(heap.chunks(), 1);
        // SAFETY: allocated above, freed once.
        unsafe {
            heap.free(q, other, true);
            heap.free(first[0], bin, true);
        }
        // SAFETY: as above.
        assert_eq!(unsafe { heap.gc(&System) }, 4 * PAGE_SIZE);
        assert_eq!(free_list(&heap, bin), [] as [*mut u8; 0]);
        assert_eq!(free_list(&heap, other), [] as [*mut u8; 0]);
    }

    /// `n` blocks of bin `bin`.
    fn take(heap: &Heap, bin: usize, n: usize) -> Vec<*mut u8> {
        // SAFETY: this thread owns the test's heap; `bin < BINS`.
        (0..n)
            .map(|_| unsafe { heap.alloc(&System, bin) })
            .collect()
    }

    fn give(heap: &Heap, bin: usize, blocks: &[*mut u8]) {
        for &p in blocks {
            // SAFETY: a block of `take`, freed once, by the owner.
            unsafe { heap.free(p, bin, true) };
        }
    }

    /// A request finds the heap as the one before it did: it carves the same
    /// pages in the same order, whatever order the blocks were freed in, and
    /// the chunks stay unless there are many.
    #[test]
    fn a_request_starts_on_the_first_pages_again() {
        let heap = Heap::new();
        let (small, large) = (small_size_to_bin(48), small_size_to_bin(1024));
        let request = || [take(&heap, small, 1000), take(&heap, large, 600)];
        let first = request();
        assert!(first[0][..85]
            .windows(2)
            .all(|w| w[1].addr() == w[0].addr() + 48));
        let chunks = heap.chunks();
        assert!(chunks > 1 || heap.live_blocks() == 1600);
        for round in 0..3 {
            let blocks = if round == 0 { first.clone() } else { request() };
            assert_eq!(blocks, first);
            assert_eq!(heap.live_blocks(), 1600);
            // Freed in an order of their own.
            let shuffled = |v: &[*mut u8]| -> Vec<_> {
                (0..v.len()).map(|i| v[(i * 7 + round) % v.len()]).collect()
            };
            give(&heap, small, &shuffled(&blocks[0]));
            give(&heap, large, &shuffled(&blocks[1]));
            assert_eq!(heap.live_blocks(), 0);
            // SAFETY: this thread owns `heap`.
            assert_eq!(unsafe { heap.gc_at_request_end(&System, false) }, 0);
            assert_eq!(free_list(&heap, small), [] as [*mut u8; 0]);
            assert_eq!(heap.chunks(), chunks);
            // SAFETY: as above.
            assert_eq!(unsafe { heap.used_pages() }, chunks * FIRST_PAGE);
        }
        // Many more chunks than the last collection left go back.
        let runs = (GC_SLACK_CHUNKS + 2) * USABLE_PAGES / usize::from(BIN_PAGES[large]);
        let big = take(&heap, large, runs * usize::from(BIN_ELEMENTS[large]));
        give(&heap, large, &big);
        // SAFETY: as above.
        unsafe { heap.gc_at_request_end(&System, false) };
        assert_eq!(heap.chunks(), 1);
    }

    /// A bin with a block that outlives the request keeps its runs and free
    /// blocks; the others start anew.
    #[test]
    fn bins_of_lasting_blocks_keep_their_runs() {
        let heap = Heap::new();
        let (a, b, c) = (small_size_to_bin(48), small_size_to_bin(320), 0);
        let mut blocks = take(&heap, a, 200);
        let others = take(&heap, b, 40);
        let more = take(&heap, c, 600);
        let lasts = blocks.remove(150);
        // SAFETY: a block of 48 bytes in use.
        unsafe { lasts.write_bytes(7, 48) };
        give(&heap, a, &blocks);
        give(&heap, b, &others);
        give(&heap, c, &more);
        // SAFETY: this thread owns `heap`, here and below.
        unsafe { heap.gc_at_request_end(&System, false) };
        assert_eq!(heap.live_blocks(), 1);
        let kept = free_list(&heap, a);
        assert!(blocks.iter().all(|p| kept.contains(p)) && !kept.contains(&lasts));
        assert!(heap.free[b].load(Relaxed).is_null());
        // The runs of `a` stay where they are; the pages between are taken
        // again, by any bin.
        // SAFETY: as above.
        assert_eq!(unsafe { heap.used_pages() }, FIRST_PAGE + 3);
        let again = take(&heap, b, 40);
        assert_eq!(again, others);
        // SAFETY: still in use.
        assert!((0..48).all(|i| unsafe { lasts.add(i).read() } == 7));
        give(&heap, b, &again);
        give(&heap, a, &[lasts]);
        // SAFETY: as above.
        unsafe { heap.gc_at_request_end(&System, false) };
        assert_eq!(heap.live_blocks(), 0);
        // SAFETY: as above.
        assert_eq!(unsafe { heap.used_pages() }, FIRST_PAGE);
        assert_eq!(take(&heap, a, 1)[0].addr() % CHUNK_SIZE, PAGE_SIZE);
    }

    /// What another thread freed counts as in use until the owner has it.
    #[test]
    fn a_request_ends_with_blocks_other_threads_freed() {
        let heap = Heap::new();
        let bin = small_size_to_bin(64);
        let blocks = take(&heap, bin, 10);
        give(&heap, bin, &blocks[1..]);
        // SAFETY: a block in use, freed once, not on the owner's thread.
        unsafe { heap.free(blocks[0], bin, false) };
        assert_eq!(heap.live_blocks(), 1);
        // SAFETY: this thread owns `heap`.
        unsafe { heap.gc_at_request_end(&System, false) };
        assert_eq!(heap.live_blocks(), 0);
        assert_eq!(take(&heap, bin, 10), blocks);
    }

    /// Requests that leave another block in use each time, in the place of the
    /// one before: whatever number of times those go to another heap, it holds
    /// no more for it, and no more memory than their pages.
    #[cfg(target_os = "linux")]
    #[test]
    fn taking_over_again_and_again_holds_no_more() {
        let (requests, lasting) = (Heap::new(), Heap::new());
        let bins = [2, 5, 9, 16, 24, 29];
        let mut last: Vec<(*mut u8, usize)> = Vec::new();
        let resident = |heap: &Heap| {
            let mut n = 0;
            let mut chunk = heap.first.load(Relaxed);
            while !chunk.is_null() {
                let mut pages = [0u8; PAGES];
                // SAFETY: a live chunk, one byte for each of its pages.
                unsafe {
                    assert_eq!(
                        libc::mincore(chunk.cast(), PAGES * PAGE_SIZE, pages.as_mut_ptr()),
                        0
                    );
                    chunk = (*chunk).next;
                }
                n += pages.iter().filter(|&&p| p & 1 != 0).count();
            }
            n
        };
        for round in 0..200usize {
            let mut blocks: Vec<_> = bins
                .iter()
                .map(|&bin| (bin, take(&requests, bin, 400)))
                .collect();
            for (p, bin) in last.drain(..) {
                // SAFETY: a block in use.
                let mine = ptr::eq(unsafe { chunk_heap(p) }, &raw const lasting);
                let of = if mine { &lasting } else { &requests };
                give(of, bin, &[p]);
            }
            for (bin, blocks) in &mut blocks {
                last.push((blocks.swap_remove((round * 37) % 400), *bin));
                for &p in blocks.iter() {
                    // SAFETY: a block in use, of 24 bytes or more.
                    unsafe { p.write_bytes(1, 24) };
                }
                give(&requests, *bin, blocks);
            }
            // SAFETY: this thread owns both heaps, whose chunks are `System`'s.
            unsafe {
                requests.gc_at_request_end(&System, false);
                assert_eq!(requests.live_blocks(), bins.len());
                lasting.adopt(&requests);
                lasting.gc(&System);
                lasting.trim();
            }
            assert_eq!(
                (requests.live_blocks(), lasting.live_blocks()),
                (0, bins.len())
            );
            let chunks = lasting.chunks();
            assert!(chunks <= 3, "{chunks} chunks in round {round}");
            let pages: usize = bins.iter().map(|&b| usize::from(BIN_PAGES[b])).sum();
            assert!(resident(&lasting) <= chunks + pages, "round {round}");
        }
    }

    /// A heap knows its chunks without a look at their headers; of two with
    /// one place it knows the later until the other is asked about again.
    #[test]
    fn a_heap_knows_its_chunks() {
        let heap = Heap::new();
        let at = |number: usize| ptr::without_provenance::<u8>((number << CHUNK_SHIFT) + 48);
        assert!(!heap.holds(at(5)));
        heap.note_near(at(5));
        heap.note_near(at(6 + NEAR));
        assert!(heap.holds(at(5)) && heap.holds(at(6 + NEAR)) && !heap.holds(at(6)));
        heap.note_near(at(5 + NEAR));
        assert!(heap.holds(at(5 + NEAR)) && !heap.holds(at(5)));
        heap.forget_near(at(5));
        assert!(heap.holds(at(5 + NEAR)));
        heap.forget_near(at(5 + NEAR));
        assert!(!heap.holds(at(5 + NEAR)));
        // A chunk given back is nobody's.
        let bin = small_size_to_bin(3072);
        let blocks = take(&heap, bin, 1200);
        assert!(heap.chunks() == 2 && heap.holds(blocks[0]) && heap.holds(blocks[1199]));
        give(&heap, bin, &blocks);
        // SAFETY: this thread owns `heap`.
        unsafe { heap.gc(&System) };
        assert!(heap.chunks() == 1 && heap.holds(blocks[0]) && !heap.holds(blocks[1199]));
    }

    /// Another heap takes the blocks that outlive the requests: they stay
    /// where they are and are freed there, and the requests' heap has none.
    #[test]
    fn lasting_blocks_go_to_another_heap() {
        let (requests, lasting) = (Heap::new(), Heap::new());
        let (a, b) = (small_size_to_bin(48), small_size_to_bin(3072));
        let was = take(&lasting, a, 1);
        let blocks = take(&requests, a, 300);
        let others = take(&requests, b, 800);
        assert_eq!(requests.chunks(), 2);
        // One block of the first chunk lasts, none of the second.
        give(&requests, a, &blocks[..299]);
        give(&requests, b, &others);
        // SAFETY: this thread owns both heaps, here and below; `System` serves
        // the chunks of both.
        unsafe { requests.gc_at_request_end(&System, false) };
        // SAFETY: as above.
        assert_eq!(unsafe { lasting.adopt(&requests) }, 48);
        assert_eq!((requests.live_blocks(), lasting.live_blocks()), (0, 2));
        assert_eq!((requests.chunks(), lasting.chunks()), (1, 2));
        // SAFETY: a block in use.
        let heap = unsafe { chunk_heap(blocks[299]) };
        assert!(ptr::eq(heap, &raw const lasting));
        assert!(lasting.holds(blocks[299]) && !requests.holds(blocks[299]));
        assert!(requests.holds(others[799]) && !lasting.holds(others[799]));
        // The requests' heap has the empty chunk and its first pages.
        let next = take(&requests, a, 86);
        assert_eq!(next[0].addr() % CHUNK_SIZE, PAGE_SIZE);
        // SAFETY: as above.
        assert!(ptr::eq(unsafe { chunk_heap(next[0]) }, &raw const requests));
        // A free by another thread that took the old heap for its owner.
        // SAFETY: a block in use, freed once.
        unsafe { requests.free(blocks[299], a, false) };
        give(&requests, a, &next);
        // SAFETY: as above.
        unsafe { requests.gc_at_request_end(&System, false) };
        assert_eq!((requests.live_blocks(), lasting.live_blocks()), (0, 2));
        // SAFETY: as above.
        unsafe { lasting.gc(&System) };
        assert_eq!((lasting.live_blocks(), lasting.chunks()), (1, 1));
        give(&lasting, a, &was);
        assert_eq!(lasting.live_blocks(), 0);
    }

    /// The chunks of `heap` with memory for more than half their pages.
    #[cfg(target_os = "linux")]
    fn held_chunks(heap: &Heap) -> usize {
        let mut chunk = heap.first.load(Relaxed);
        let mut held = 0;
        while !chunk.is_null() {
            let mut pages = [0u8; PAGES];
            // SAFETY: a mapped chunk, one byte for each page.
            unsafe {
                let at = chunk.cast::<libc::c_void>();
                assert_eq!(libc::mincore(at, CHUNK_SIZE, pages.as_mut_ptr()), 0);
                chunk = (*chunk).next;
            }
            held += usize::from(pages.iter().filter(|&&p| p & 1 != 0).count() > PAGES / 2);
        }
        held
    }

    /// As `zend_mm_shutdown` does it: what one large request took goes back
    /// after some small ones, and requests that are all as large keep it.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_heap_keeps_what_requests_usually_take() {
        const MB: usize = 1 << 20;
        let heap = Heap::new();
        let bin = small_size_to_bin(3072);
        let request = |bytes: usize| {
            let blocks: Vec<*mut u8> = (0..bytes / 3072)
                .map(|_| {
                    // SAFETY: this thread owns `heap`; a block of 3072 bytes.
                    unsafe {
                        let p = heap.alloc(&System, bin);
                        p.write_bytes(1, 3072);
                        p
                    }
                })
                .collect();
            for p in blocks {
                // SAFETY: a block in use, freed once, by the owner.
                unsafe { heap.free(p, bin, true) };
            }
            // SAFETY: as above.
            assert_eq!(unsafe { heap.gc_at_request_end(&System, false) }, 0);
            held_chunks(&heap)
        };
        assert!((0..5).all(|_| request(3 * MB) == 2));
        assert_eq!(request(9 * MB), 4);
        let after: Vec<usize> = (0..5).map(|_| request(3 * MB)).collect();
        assert_eq!(after, [3, 2, 2, 2, 2]);
        // Now all are large: from the second on nothing goes back.
        (0..6).for_each(|_| _ = request(9 * MB));
        assert!((0..5).all(|_| request(9 * MB) == 5));
        assert_eq!(heap.chunks(), 5);
    }

    /// The pages of large blocks are part of what requests usually take, though
    /// none is left when a request ends. One that had them for once gives them
    /// back and counts for nothing.
    #[cfg(target_os = "linux")]
    #[test]
    fn large_blocks_are_part_of_what_requests_usually_take() {
        let heap = Heap::new();
        // Each block takes a chunk of its own.
        let request = |blocks: usize, for_once: bool| {
            let blocks: Vec<*mut u8> = (0..blocks)
                .map(|_| {
                    // SAFETY: this thread owns the heap; the block's pages.
                    unsafe {
                        let p = heap.alloc_large(&System, 400);
                        p.write_bytes(1, 400 * PAGE_SIZE);
                        p
                    }
                })
                .collect();
            for p in blocks {
                // SAFETY: a block in use, freed once, by the owner.
                unsafe { heap.free_large(&System, p, true) };
            }
            // SAFETY: as above.
            unsafe { heap.gc_at_request_end(&System, for_once) };
            held_chunks(&heap)
        };
        assert!((0..5).all(|_| request(1, false) == 1));
        assert_eq!(request(2, true), 1);
        assert_eq!(request(1, false), 1);
        assert_eq!((0..5).map(|_| request(2, false)).last(), Some(2));
        assert_eq!(request(2, true), 2);
        assert_eq!((0..8).map(|_| request(1, false)).last(), Some(1));
    }

    /// One block that outlives the request does not keep the pages of its bin
    /// from the next: that one starts on the first pages, and writes to no more
    /// than it needs.
    #[test]
    fn a_block_left_does_not_hold_what_the_request_used() {
        let heap = Heap::new();
        let bin = small_size_to_bin(320);
        let take = |n: usize| -> Vec<*mut u8> {
            (0..n)
                // SAFETY: this thread owns `heap`, here and below.
                .map(|_| unsafe { heap.alloc(&System, bin) })
                .collect()
        };
        let give = |blocks: &[*mut u8]| {
            for &p in blocks {
                // SAFETY: a block in use, freed once, by the owner.
                unsafe { heap.free(p, bin, true) };
            }
        };
        let page = |p: *mut u8| p.addr() / PAGE_SIZE;
        // 3 MB, the block in the middle stays.
        let blocks = take(10_000);
        let left = blocks[5000];
        // SAFETY: a block of 320 bytes in use.
        unsafe { left.write_bytes(7, 320) };
        give(&blocks[..5000]);
        give(&blocks[5001..]);
        let chunks = heap.chunks();
        // SAFETY: as above.
        assert_eq!(unsafe { heap.gc_at_request_end(&System, false) }, 0);
        assert_eq!((heap.live_blocks(), heap.chunks()), (1, chunks));
        // The free blocks beside it are served first, then the first pages.
        let next = take(1000);
        let first = page(heap.first.load(Relaxed).cast());
        assert!(next
            .iter()
            .all(|&p| page(p) - first < 100 || page(p).abs_diff(page(left)) < 5));
        give(&next);
        // SAFETY: as above; the block is still in use.
        unsafe {
            assert!(std::slice::from_raw_parts(left, 320)
                .iter()
                .all(|&b| b == 7));
            heap.gc_at_request_end(&System, false);
        }
        give(&[left]);
        // SAFETY: as above.
        unsafe { heap.gc_at_request_end(&System, false) };
        assert_eq!(page(take(1)[0]), first + 1);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn what_loading_took_goes_back_to_the_system() {
        let heap = Heap::new();
        let bin = 29;
        let per_run = usize::from(BIN_ELEMENTS[bin]);
        let runs = 1024 / usize::from(BIN_PAGES[bin]);
        // Written to, as blocks in use are.
        let blocks: Vec<*mut u8> = (0..runs * per_run)
            .map(|i| {
                // SAFETY: this thread owns `heap`; the block has 3072 bytes.
                unsafe {
                    let p = heap.alloc(&System, bin);
                    p.write_bytes(i.to_le_bytes()[0], 3072);
                    p
                }
            })
            .collect();
        let resident = || resident(&heap);
        assert!(resident() > PAGES - 8);
        // One block of every eighth run stays.
        let stays = |i: usize| i.is_multiple_of(8 * per_run);
        for (i, &p) in blocks.iter().enumerate() {
            if !stays(i) {
                // SAFETY: allocated above, freed once, by the owner.
                unsafe { heap.free(p, bin, true) };
            }
        }
        // SAFETY: this thread owns `heap`, here and below.
        unsafe {
            // (Asked again, with nothing changed, it does not count anew.)
            assert!(heap.has_loosened() && !heap.has_loosened());
            heap.gc(&System);
            assert!(!heap.has_loosened());
            heap.trim();
        }
        assert!(resident() < PAGES / 4, "{}", resident());
        for (i, &p) in blocks.iter().enumerate() {
            if stays(i) {
                // SAFETY: still allocated, 3072 bytes.
                let bytes = unsafe { std::slice::from_raw_parts(p, 3072) };
                assert!(bytes.iter().all(|&b| b == i.to_le_bytes()[0]));
            }
        }
        // The pages given back serve again.
        // SAFETY: as above.
        unsafe { heap.alloc(&System, bin).write_bytes(1, 3072) };
    }

    /// The page of `p` in its chunk.
    fn page(p: *mut u8) -> usize {
        (p.addr() & (CHUNK_SIZE - 1)) / PAGE_SIZE
    }

    /// Large blocks are runs of whole pages beside the small ones: they grow
    /// and shrink where they are, and what they leave any other block takes.
    #[test]
    fn large_blocks_share_the_pages_of_the_small_ones() {
        let heap = Heap::new();
        let bin = small_size_to_bin(48);
        // SAFETY: this thread owns `heap`, whose chunks come from `System`; the
        // blocks are used as long as they are live.
        unsafe {
            let a = heap.alloc_large(&System, 3);
            let small = heap.alloc(&System, bin);
            assert_eq!((page(a), page(small)), (1, 4));
            assert!(!heap.resize_large(a, 4), "the next page is in use");
            let b = heap.alloc_large(&System, 2);
            assert!(heap.resize_large(b, 200) && heap.resize_large(b, 100));
            assert_eq!((page(b), heap.used_pages()), (5, 1 + 3 + 1 + 100));
            heap.free_large(&System, a, true);
            // Its pages: for a large block, or a run of small ones.
            let c = heap.alloc_large(&System, 2);
            assert_eq!(page(c), 1);
            assert_eq!(page(heap.alloc(&System, small_size_to_bin(1024))), 105);
            heap.free_large(&System, b, true);
            assert_eq!(heap.used_pages(), 1 + 2 + 1 + 2);
            // A collection leaves what is in use where it is.
            c.write_bytes(7, 2 * PAGE_SIZE);
            heap.gc(&System);
            heap.trim();
            assert!(std::slice::from_raw_parts(c, 2 * PAGE_SIZE)
                .iter()
                .all(|&b| b == 7));
            assert_eq!(heap.used_pages(), 1 + 2 + 1 + 2);
            // A block that fits nowhere gets a chunk, as much as one holds.
            let whole = heap.alloc_large(&System, USABLE_PAGES);
            assert_eq!((page(whole), heap.chunks()), (1, 2));
            assert!(!heap.resize_large(whole, USABLE_PAGES + 1));
            heap.free_large(&System, whole, true);
            // Many empty chunks do not stay.
            let many: Vec<_> = (0..20)
                .map(|_| heap.alloc_large(&System, USABLE_PAGES))
                .collect();
            assert_eq!(heap.chunks(), 21);
            for p in many {
                heap.free_large(&System, p, true);
            }
            assert_eq!(heap.chunks(), 1 + CACHED_CHUNKS);
            assert_eq!(page(heap.alloc_large(&System, 450)), 1);
            assert_eq!(heap.chunks(), 1 + CACHED_CHUNKS);
        }
    }

    /// Strings that grow beside others that do, freed and made again, stay on
    /// the pages the largest of them take.
    #[test]
    fn blocks_that_grow_take_no_more_than_what_is_in_use() {
        let heap = Heap::new();
        let mut last = 0;
        for round in 0..50 {
            // SAFETY: as above.
            unsafe {
                let [mut a, mut b] = [1, 1].map(|n| heap.alloc_large(&System, n));
                for n in 2..=60 {
                    for p in [&mut a, &mut b] {
                        if !heap.resize_large(*p, n + round % 7) {
                            let q = heap.alloc_large(&System, n + round % 7);
                            heap.free_large(&System, *p, true);
                            *p = q;
                        }
                    }
                }
                last = last.max(page(a)).max(page(b));
                heap.free_large(&System, a, true);
                heap.free_large(&System, b, true);
            }
        }
        assert!(heap.chunks() == 1 && last < 4 * 66, "{last}");
    }

    /// Pages of the heap's first chunk that are in memory.
    #[cfg(target_os = "linux")]
    fn resident(heap: &Heap) -> usize {
        let first = heap.first.load(Relaxed).cast::<libc::c_void>();
        let mut pages = [0u8; PAGES];
        // SAFETY: the first chunk is mapped, one byte for each page.
        let rc = unsafe { libc::mincore(first, PAGES * PAGE_SIZE, pages.as_mut_ptr()) };
        assert_eq!(rc, 0);
        pages.iter().filter(|&&p| p & 1 != 0).count()
    }

    /// The pages of large blocks another thread freed serve the owner again.
    #[test]
    fn large_blocks_other_threads_freed() {
        let heap = Heap::new();
        // SAFETY: this thread owns the heap; the blocks given to the other
        // thread are used there only.
        unsafe {
            let [a, b, stays] = [10, 20, 30].map(|n| heap.alloc_large(&System, n));
            stays.write_bytes(7, 30 * PAGE_SIZE);
            let at = [a, b].map(|p| p.expose_provenance());
            std::thread::scope(|s| {
                s.spawn(|| {
                    for p in at {
                        heap.free_large(&System, ptr::with_exposed_provenance_mut(p), false);
                    }
                });
            });
            assert_eq!(heap.used_pages(), 1 + 60, "the owner has not looked yet");
            assert_eq!(page(heap.alloc_large(&System, 30)), page(a));
            assert_eq!(heap.used_pages(), 1 + 60);
            assert!(std::slice::from_raw_parts(stays, 30 * PAGE_SIZE)
                .iter()
                .all(|&b| b == 7));
        }
    }

    #[test]
    fn freed_pages_are_reused_first_fit_by_any_bin() {
        let heap = Heap::new();
        let bin = small_size_to_bin(1024); // 2-page runs
        let per_run = usize::from(BIN_ELEMENTS[bin]);
        let runs: Vec<Vec<*mut u8>> = (0..3)
            .map(|_| {
                (0..per_run)
                    // SAFETY: this thread owns `heap`; `bin < BINS`.
                    .map(|_| unsafe { heap.alloc(&System, bin) })
                    .collect()
            })
            .collect();
        for &p in &runs[1] {
            // SAFETY: allocated above, freed once, by the owner.
            unsafe { heap.free(p, bin, true) };
        }
        // SAFETY: this thread owns `heap`.
        assert_eq!(unsafe { heap.gc(&System) }, 2 * PAGE_SIZE);
        // A 1-page run of another bin takes the hole's first page; a
        // 2-page run does not fit the page left and goes to the tail; the
        // next 1-page run takes the hole's second page.
        let one = small_size_to_bin(40);
        assert_eq!(BIN_PAGES[one], 1);
        // SAFETY: as above.
        let a = unsafe { heap.alloc(&System, one) };
        assert_eq!(a, runs[1][0]);
        // SAFETY: as above (the bin's list is empty: its runs are in use
        // or were unlinked by gc).
        let b = unsafe { heap.alloc(&System, bin) };
        assert_eq!(b.addr(), runs[2][0].addr() + 2 * PAGE_SIZE);
        let other_one = small_size_to_bin(56);
        assert_eq!(BIN_PAGES[other_one], 1);
        // SAFETY: as above.
        let c = unsafe { heap.alloc(&System, other_one) };
        assert_eq!(c.addr(), runs[1][0].addr() + PAGE_SIZE);
        assert_eq!(heap.chunks(), 1);
    }

    #[test]
    fn gc_counts_remote_frees() {
        let heap = Heap::new();
        let bin = small_size_to_bin(512); // 8 elements per page
        let per_run = usize::from(BIN_ELEMENTS[bin]);
        // SAFETY: this thread owns `heap`; `bin < BINS`.
        let run: Vec<*mut u8> = (0..per_run)
            .map(|_| unsafe { heap.alloc(&System, bin) })
            .collect();
        for (i, &p) in run.iter().enumerate() {
            // Half "by another thread": onto the remote list.
            // SAFETY: allocated above, freed once.
            unsafe { heap.free(p, bin, i % 2 == 0) };
        }
        assert_eq!(free_list(&heap, bin).len(), per_run / 2);
        // SAFETY: this thread owns `heap`.
        assert_eq!(unsafe { heap.gc(&System) }, PAGE_SIZE);
        assert_eq!(free_list(&heap, bin), [] as [*mut u8; 0]);
        assert!(heap.remote[bin].load(Relaxed).is_null());
        // Remote frees of a run that stays in use join the owner's list.
        // SAFETY: as above.
        let run: Vec<*mut u8> = (0..per_run)
            .map(|_| unsafe { heap.alloc(&System, bin) })
            .collect();
        for &p in &run[1..] {
            // SAFETY: allocated above, freed once.
            unsafe { heap.free(p, bin, false) };
        }
        // SAFETY: as above.
        assert_eq!(unsafe { heap.gc(&System) }, 0);
        let list = free_list(&heap, bin);
        assert_eq!(list.len(), per_run - 1);
        assert!(list.iter().all(|p| run[1..].contains(p)));
        assert!(heap.remote[bin].load(Relaxed).is_null());
        // SAFETY: as above.
        let again = unsafe { heap.alloc(&System, bin) };
        assert!(run[1..].contains(&again), "taken from the spliced list");
    }
}
