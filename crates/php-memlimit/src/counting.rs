// Derived from php-src Zend/zend_alloc.c. Similarity metric to original: 3%
//   Copyright © Zend Technologies Ltd., a subsidiary company of Perforce Software, Inc., and Contributors.
//   Authors: Andi Gutmans <andi@php.net>, Zeev Suraski <zeev@php.net>, Dmitry Stogov <dmitry@php.net>
// Rust port: Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// SPDX-License-Identifier: BSD-3-Clause
//! [`CountingAlloc`]: the accounting [`GlobalAlloc`] wrapper.
//!
//! ref: `Zend/zend_alloc.c` (`zend_mm_alloc_small`, `zend_mm_free_small`,
//! `zend_mm_free_heap`, `_emalloc`, `_efree`): the small-block fast paths
//! keep what `ZEND_MM_STAT` keeps (`heap->size`, `heap->peak`) and
//! nothing more.

use std::alloc::{GlobalAlloc, Layout};
use std::cell::Cell;
use std::fmt;
use std::ptr;
use std::sync::atomic::{
    AtomicBool, AtomicI64, AtomicU8, AtomicUsize,
    Ordering::{Acquire, Relaxed, Release},
};
use std::sync::OnceLock;

use crate::heap::{self, Heap};
use crate::huge_map;
use crate::limit::{
    chunk_floor, clamp_to_max_warning, hard_limit_for, limit_from_ini, round_to_chunks,
    zend_limit_allows, HardLimitExceeded, HardLimitPercentError, MemoryLimitIni, OverLimit,
    SetLimitError, LIMIT_MAX, MAX_LARGE_SIZE, PHP_BASELINE,
};

/// Signature of the hard-ceiling handler (see
/// [`CountingAlloc::set_hard_limit_handler`]). It must not return.
pub type HardLimitHandler = fn(HardLimitExceeded) -> !;

/// Signature of the pending hook (see [`CountingAlloc::set_pending_hook`]).
pub type PendingHook = fn();

/// One heap operation reported to the [heap observer](CountingAlloc::set_observer)
/// while [observing](CountingAlloc::observe) is on (the custom heap handlers
/// of `zend_mm_set_custom_handlers_ex`, as `ext/zend_test`'s
/// `zend_mm_custom_handlers.c` installs them). Addresses are plain
/// integers: the observer only prints them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeapEvent {
    /// `size` bytes were allocated at `addr` (0 if the allocation failed).
    Alloc {
        /// Requested bytes.
        size: usize,
        /// Address of the new block.
        addr: usize,
    },
    /// The block at `addr` was freed.
    Free {
        /// Address of the freed block.
        addr: usize,
    },
    /// The block at `old` was resized to `size` bytes, now at `new` (0 if
    /// the reallocation failed).
    Realloc {
        /// New size in bytes.
        size: usize,
        /// Address before.
        old: usize,
        /// Address after.
        new: usize,
    },
    /// The heap's garbage collection (`zend_mm_gc`, run by
    /// `gc_mem_caches()`) released `freed` bytes.
    Gc {
        /// Bytes released.
        freed: usize,
    },
}

/// Signature of the heap observer (see [`CountingAlloc::set_observer`]).
/// It runs inside the allocator: it must not panic, and the allocations
/// and frees it makes itself are not reported.
pub type HeapObserver = fn(HeapEvent);

/// `over_state` values.
const NONE: u8 = 0;
const RECORDING: u8 = 1;
const PENDING: u8 = 2;
const HANDLED: u8 = 3;

/// Sentinel for "no limit" in the `limit` and threshold atomics.
const UNLIMITED: usize = usize::MAX;

/// Whether a block of `size` bytes is a large block of more than half the
/// pages a chunk hands out (`ZEND_MM_PAGES - ZEND_MM_FIRST_PAGE` = 511):
/// two of them never share a chunk.
#[inline]
fn is_big(size: usize) -> bool {
    size > 255 * crate::limit::PAGE_SIZE && size <= MAX_LARGE_SIZE
}

/// `sizeof(zend_mm_huge_list)` (`ptr`, `size`, `next` and `prev` in
/// php-src master; PHP 8.5's has no `prev` and is 24 bytes): the node
/// `zend_mm_add_huge_block()` takes from the small bins for each huge
/// block, without a limit check (`heap->fallible = false`), and
/// `zend_mm_del_huge_block()` frees before the block. It shows in
/// `memory_get_usage()` as a small block of a chunk, not among the huge
/// block's own pages.
pub(crate) const HUGE_NODE: usize = 32;

/// The "tried to allocate %zu bytes" figure of a limit error for a request
/// charged `size` bytes ([`heap::charge`]): `zend_mm_check_limit`'s
/// `add_size`, which is the huge block's page-rounded size (or, for a huge
/// block growing in place, the growth: `zend_mm_realloc_huge`) and, for
/// every small or large request, the new chunk it would need
/// (`zend_mm_alloc_pages`: `ZEND_MM_CHUNK_SIZE`); a request served from a
/// chunk the heap already has never checks the limit. In
/// [tracked mode](CountingAlloc::set_tracked) `tracked_malloc` checks each
/// request itself: the figure is the (charged) request.
#[inline]
fn zend_tried(size: usize, huge: bool, tracked: bool) -> usize {
    if size > isize::MAX as usize {
        // The greatest size a `Layout` has, in whole pages: it stands for a
        // string past it (`php-runtime`'s `too_long`), `ZEND_LONG_MAX`
        // bytes with its header.
        size + 4096
    } else if huge || tracked {
        size
    } else {
        crate::limit::CHUNK_SIZE
    }
}

/// Increments a statistics counter with a plain load/store instead of a
/// locked read-modify-write: concurrent bumps from several threads may be
/// lost (the counts are informational), but the operation stays sound and
/// keeps the allocation fast path down to a single locked instruction.
#[inline]
fn bump(counter: &AtomicUsize) {
    counter.store(counter.load(Relaxed).wrapping_add(1), Relaxed);
}

/// Capacity of the registry of [uncounted](crate::uncounted) blocks. Huge
/// allocations made in an uncounted scope while it is full are counted
/// as usual.
const UNCOUNTED_SLOTS: usize = 64;

/// Registry slot states besides a block address.
const SLOT_FREE: usize = 0;
/// Reserved for a block being (re)allocated; never a block address.
const SLOT_CLAIMED: usize = usize::MAX;

thread_local! {
    /// Nesting depth of [`crate::fallible`] on this thread. Const-initialised
    /// and without a destructor, so reading it from inside the allocator
    /// never allocates.
    static FALLIBLE_DEPTH: Cell<u32> = const { Cell::new(0) };
    /// Nesting depth of [`crate::uncounted`] on this thread (same
    /// constraints as `FALLIBLE_DEPTH`).
    static UNCOUNTED_DEPTH: Cell<u32> = const { Cell::new(0) };
    /// Nesting depth of [`CountingAlloc::persistent`] on this thread (same
    /// constraints as `FALLIBLE_DEPTH`).
    static PERSISTENT_DEPTH: Cell<u32> = const { Cell::new(0) };
    /// That of the thread's other allocator ([`other_allocator`]).
    static OTHER_PERSISTENT_DEPTH: Cell<u32> = const { Cell::new(0) };
    /// Nesting depth of [`CountingAlloc::scratch`] on this thread (same
    /// constraints as `FALLIBLE_DEPTH`).
    static SCRATCH_DEPTH: Cell<u32> = const { Cell::new(0) };
    /// Whether the [heap observer](CountingAlloc::set_observer) is running
    /// on this thread (its own allocations are not reported).
    static IN_OBSERVER: Cell<bool> = const { Cell::new(false) };
}

/// Runs `f` with soft-limit-exceeding allocations made *fallible*: instead
/// of being granted (and flagged), they return null, which Rust's
/// `try_reserve`/`try_with_capacity` APIs turn into an `Err`. The violation
/// is still recorded, exactly like PHP's `zend_*_falloc` + `RETURN_OOM()`.
///
/// Only use fallible collection APIs inside `f`: any other allocation that
/// fails there aborts the process (`handle_alloc_error`).
pub fn fallible<R>(f: impl FnOnce() -> R) -> R {
    struct Guard;
    impl Drop for Guard {
        fn drop(&mut self) {
            FALLIBLE_DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
        }
    }
    FALLIBLE_DEPTH.with(|d| d.set(d.get().saturating_add(1)));
    let _guard = Guard;
    f()
}

/// Runs `f` with *huge* allocations (above `ZEND_MM_MAX_LARGE_SIZE`,
/// 2 MiB − 4 KiB) left out of
/// the accounting: they neither count toward `memory_get_usage()` and the
/// peak nor are checked against the soft limit or the hard ceiling, for
/// their whole lifetime — reallocations and the final free stay uncounted
/// wherever they happen. Smaller allocations are counted as usual.
///
/// This models memory a PHP extension obtains from a library's own
/// `malloc` rather than from the Zend heap: `ext/gmp` leaves libgmp on the
/// system allocator (it never calls `mp_set_memory_functions`), so a GMP
/// number of any size is invisible to `memory_limit`. Only the address
/// space limit (`RLIMIT_AS`, set by `php-cli`) bounds such blocks.
///
/// At most 64 uncounted blocks are live at a time; beyond that, huge
/// allocations made in the scope are counted normally.
pub fn uncounted<R>(f: impl FnOnce() -> R) -> R {
    struct Guard;
    impl Drop for Guard {
        fn drop(&mut self) {
            UNCOUNTED_DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
        }
    }
    UNCOUNTED_DEPTH.with(|d| d.set(d.get().saturating_add(1)));
    let _guard = Guard;
    f()
}

/// Runs `f` outside any enclosing [`uncounted`] scope: huge allocations
/// made in `f` are counted and limited as usual, and the enclosing scope
/// resumes when `f` returns. A library whose own allocations run
/// [`uncounted`] uses it around its callbacks into PHP code (libxml2's SAX
/// handlers, I/O callbacks and entity loader under `ext/xml`, `ext/dom`
/// and the rest), which in C allocate from the Zend heap.
pub fn counted<R>(f: impl FnOnce() -> R) -> R {
    struct Guard(u32);
    impl Drop for Guard {
        fn drop(&mut self) {
            UNCOUNTED_DEPTH.with(|d| d.set(self.0));
        }
    }
    let _guard = Guard(UNCOUNTED_DEPTH.with(|d| d.replace(0)));
    f()
}

fn in_scratch_scope() -> bool {
    SCRATCH_DEPTH.try_with(|d| d.get() > 0).unwrap_or(false)
}

fn in_uncounted_scope() -> bool {
    UNCOUNTED_DEPTH.try_with(|d| d.get() > 0).unwrap_or(false)
}

/// What [`CountingAlloc::admit`] decided about an allocation.
enum Admit {
    /// Counted; proceed.
    Counted,
    /// Must fail (hard ceiling, or a fallible soft overrun).
    Refused,
    /// Huge and [uncounted](uncounted): not accounted; the registry slot
    /// reserved for it.
    Uncounted(usize),
    /// Counted, and the [heap observer](CountingAlloc::set_observer) wants
    /// to hear about it once the block exists.
    Observed,
}

/// Outcome of [`CountingAlloc::bind`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Bind {
    /// The heap was free and is now the calling thread's.
    Taken,
    /// The calling thread already owned it.
    Owner,
    /// Another thread owns it.
    Foreign,
}

/// A non-zero value unique to each live thread: the address of this
/// thread's (destructor-free, const-initialised) `FALLIBLE_DEPTH` slot.
#[inline]
fn thread_token() -> usize {
    FALLIBLE_DEPTH.with(|d| ptr::from_ref(d).addr())
}

fn in_fallible_scope() -> bool {
    FALLIBLE_DEPTH.try_with(|d| d.get() > 0).unwrap_or(false)
}

/// Raw counter snapshot of a [`CountingAlloc`] (bytes are requested
/// `Layout` sizes, not the inner allocator's usable sizes). The byte counts
/// are exact; the call counts may under-count when several threads allocate
/// concurrently.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// Live bytes.
    pub current: usize,
    /// Highest `current` since the last peak reset.
    pub peak: usize,
    /// Successful `alloc`/`alloc_zeroed` calls that took the general
    /// path. The small-block fast paths, like `zend_mm_alloc_small`,
    /// count bytes only; the first allocation from every bin takes the
    /// general path, so this is non-zero once anything was allocated.
    pub allocs: usize,
    /// `dealloc` calls that took the general path (not the small-block
    /// fast path of the owner thread, which, like `zend_mm_free_small`,
    /// counts bytes only).
    pub frees: usize,
    /// Successful `realloc` calls.
    pub reallocs: usize,
}

/// How much more than its requests usually take a thread may hold between
/// them ([`CountingAlloc::collect_at_request_end`]).
const REQUEST_SLACK: usize = 32 << 20;

/// A [`GlobalAlloc`] wrapper that counts live bytes and enforces PHP's
/// `memory_limit`.
///
/// # Accounting
///
/// The hot path on the request's thread (see
/// [`bind_to_current_thread`](Self::bind_to_current_thread)) uses no locked
/// instructions at all: a thread-local address compare (under
/// [`ThreadAlloc`](crate::ThreadAlloc), one thread-local load that names
/// the owned allocator, and no owner test), relaxed
/// loads/stores of the live-byte counter, a relaxed load of the
/// precomputed soft threshold and a relaxed peak compare and store. Other
/// threads pay one `fetch_add`/`fetch_sub` on a separate counter and a
/// `fetch_max` for the peak; everything about limits happens on a
/// `#[cold]` path. All atomics are `Relaxed` except the over-limit record,
/// which is published with release/acquire so [`check`](Self::check) sees
/// consistent fields.
///
/// The small-block fast paths of `alloc`/`alloc_zeroed`/`dealloc`
/// ([`alloc_fast`](Self::alloc_fast) and the head of `dealloc`) are
/// straight-line code without calls, so that the allocator entry points
/// need no callee-saved registers; everything else is a tail call into the
/// `#[cold]` general paths, which hold the complete logic (limits, huge and
/// uncounted blocks, other threads, the observer).
///
/// "Reported" usage (what `memory_get_usage()` returns) is
/// `raw − baseline + PHP_BASELINE` (saturating at 0), where `baseline` is the
/// raw usage captured by [`set_baseline`](Self::set_baseline) at request
/// start; the limit applies to reported usage, so the VM's own startup
/// structures do not count against a script's `memory_limit`.
///
/// "Real" usage (`memory_get_usage(true)`) approximates Zend's
/// `heap->real_size` — memory obtained from the OS in 2 MiB chunks — as the
/// reported usage rounded up to whole chunks (minimum one chunk). Zend maps
/// huge (> 2 MiB) blocks page-granular and caches freed chunks, so its real
/// figure can be a few chunks off ours; tests only compare these with `%d`
/// or relative to each other.
///
/// # Over-limit handling
///
/// Allocation sites cannot unwind, so crossing the soft limit does **not**
/// fail the allocation: it records an [`OverLimit`] (first one wins until
/// [`clear`](Self::clear)) that the VM raises as a fatal error at its next
/// safe point via [`check`](Self::check) — the same "delayed OOM" model as
/// `zend_mm_delayed_error()`. Builtins that know they are about to allocate
/// a lot call [`try_reserve`](Self::try_reserve) first (PHP's fallible
/// allocations) so the fatal is raised before anything is allocated.
///
/// Crossing the *hard* ceiling ([`hard_limit_for`]: 2× the limit, or the
/// limit plus 1 GiB above 1 GiB, tunable via `memory_hard_limit_percent`)
/// calls the
/// [hard-limit handler](Self::set_hard_limit_handler) if one is installed
/// (PHP prints "Hard memory limit …" and exits 137), otherwise returns null,
/// whereupon Rust's `handle_alloc_error` prints
/// `memory allocation of N bytes failed` and aborts. That is the backstop
/// that keeps a runaway builtin from taking the machine down.
///
/// # The request thread's heap
///
/// Small requests (up to 3072 bytes, alignment up to 16) made by the owner
/// thread are served from a `zend_mm`-style heap (see `heap.rs`: per-size
/// bins carved out of 2 MiB chunks obtained from `inner`, with unlocked
/// free lists); everything else, and every request of another thread, goes
/// to `inner`. Ownership is exclusive: [`bind_to_current_thread`]
/// only takes a heap nobody owns (so does
/// [`collect_heap`](Self::collect_heap), for the duration of a
/// collection), and only the owner gives it up
/// ([`request_end`](Self::request_end)), so the unlocked lists are never
/// touched by two threads at once. The accounting is the same whichever
/// allocator serves a block. Free blocks stay on their bins until the heap
/// is collected (`zend_mm_gc`; see [`collect_heap`](Self::collect_heap)).
///
/// [`bind_to_current_thread`]: Self::bind_to_current_thread
pub struct CountingAlloc<A> {
    inner: A,
    /// The owner thread's small-block heap.
    heap: Heap,
    /// Live bytes allocated/freed by the owner thread (written only by it,
    /// with plain load/store), and by every other thread (locked RMW). Both
    /// wrap; their wrapping sum is the exact live-byte count.
    owned: AtomicUsize,
    shared: AtomicUsize,
    /// [`thread_token`] of the owner thread, 0 for none. The owner also
    /// owns [`heap`](Self::heap): it is taken with an acquire CAS from 0
    /// and given back with a release CAS by the owner itself.
    owner: AtomicUsize,
    /// Whether the owner was bound by [`request_start`](Self::request_start)
    /// (so [`request_end`](Self::request_end) unbinds it) rather than
    /// explicitly by [`bind_to_current_thread`](Self::bind_to_current_thread)
    /// (then it keeps the heap through teardown). Owner only.
    request_bound: AtomicBool,
    peak: AtomicUsize,
    allocs: AtomicUsize,
    frees: AtomicUsize,
    reallocs: AtomicUsize,
    /// Raw usage at request start.
    baseline: AtomicUsize,
    /// Soft limit in reported bytes, `UNLIMITED` for none.
    limit: AtomicUsize,
    /// `memory_hard_limit_percent` (-1 = PHP default policy).
    hard_percent: AtomicI64,
    /// Raw-usage thresholds derived from limit/baseline (`UNLIMITED` = none).
    soft_raw: AtomicUsize,
    hard_raw: AtomicUsize,
    over_state: AtomicU8,
    over_limit: AtomicUsize,
    over_tried: AtomicUsize,
    /// Bytes of the allocation that recorded the request's memory-limit
    /// violation. Zend never makes that allocation (the fatal unwinds
    /// first); we must grant it, so it is left out of later limit checks.
    forgiven: AtomicUsize,
    /// Of [`forgiven`](Self::forgiven), the part that was a huge block.
    forgiven_huge: AtomicUsize,
    /// Live counted bytes in huge blocks (requests over
    /// `ZEND_MM_MAX_LARGE_SIZE`), which Zend maps on their own instead of
    /// carving out of chunks.
    huge: AtomicUsize,
    /// [`huge`](Self::huge) at the baseline: huge blocks allocated before
    /// the request (VM structures) do not count, like the rest of the
    /// baseline.
    huge_base: AtomicUsize,
    /// Live counted large blocks of more than half a chunk's pages
    /// ([`is_big`]): no two of them fit in one chunk, so Zend has at least
    /// that many chunks.
    big: AtomicUsize,
    /// [`big`](Self::big) at the baseline.
    big_base: AtomicUsize,
    /// Of the [forgiven](Self::forgiven) allocations, the big ones.
    forgiven_big: AtomicUsize,
    /// The highest [`peak`](Self::peak) of the request, also where the
    /// script reset it, for [`outgrown`](Self::outgrown).
    top: AtomicUsize,
    /// What the largest request since the last collection took and freed,
    /// and what requests usually do (each counts for half of what the next
    /// one does, as `zend_mm_shutdown`'s `avg_chunks_count`).
    held: AtomicUsize,
    usual: AtomicUsize,
    hard_handler: OnceLock<HardLimitHandler>,
    in_hard_handler: AtomicBool,
    /// Called when a violation becomes pending.
    pending_hook: OnceLock<PendingHook>,
    /// Zend's tracked allocator (`USE_ZEND_ALLOC=0 USE_TRACKED_ALLOC=1`):
    /// real usage is the exact live-byte count, not whole chunks.
    tracked: AtomicBool,
    /// Addresses of live [uncounted](uncounted) blocks (`SLOT_FREE`,
    /// `SLOT_CLAIMED` or an address).
    uncounted_slots: [AtomicUsize; UNCOUNTED_SLOTS],
    /// Slots not `SLOT_FREE`: lets frees of huge counted blocks skip the
    /// registry scan while no uncounted block is live.
    uncounted_used: AtomicUsize,
    /// Bytes held by live uncounted blocks.
    uncounted_bytes: AtomicUsize,
    /// The [heap observer](Self::set_observer).
    observer: OnceLock<HeapObserver>,
    /// [`thread_token`] of the thread being [observed](Self::observe), 0
    /// for none. While non-zero the soft threshold is 0 (every allocation
    /// takes the slow path) and the observed thread is not the owner (its
    /// frees take the non-owner path), so observing costs the fast paths
    /// nothing while it is off.
    observing: AtomicUsize,
    /// Whether [`observe`](Self::observe) took ownership away from the
    /// observed thread (to give it back when observing stops).
    observed_owner: AtomicBool,
}

/// The calling thread goes on with the other one of its two allocators (the
/// kept heap beside its own): a [persistent](CountingAlloc::persistent) scope
/// around the change moves the baseline of the one it was opened on, so one
/// opened from now on is not a part of it.
#[inline]
pub(crate) fn other_allocator() {
    PERSISTENT_DEPTH.with(|d| OTHER_PERSISTENT_DEPTH.with(|o| d.swap(o)));
}

/// Lowers `counter` by `n`, stopping at zero: the compare-exchange loop
/// `fetch_update()` (`try_update()` from Rust 1.95) runs.
fn saturating_sub(counter: &AtomicUsize, n: usize) {
    let mut cur = counter.load(Relaxed);
    while let Err(now) = counter.compare_exchange_weak(cur, cur.saturating_sub(n), Relaxed, Relaxed)
    {
        cur = now;
    }
}

/// What an allocator counts of another one's
/// ([`CountingAlloc::borrow_account`]).
#[derive(Debug)]
pub(crate) struct Lent {
    usage: usize,
    huge: usize,
    big: usize,
}

impl<A> CountingAlloc<A> {
    /// Wraps `inner` with no limit and a zero baseline.
    pub const fn new(inner: A) -> Self {
        Self {
            inner,
            heap: Heap::new(),
            owned: AtomicUsize::new(0),
            shared: AtomicUsize::new(0),
            owner: AtomicUsize::new(0),
            request_bound: AtomicBool::new(false),
            peak: AtomicUsize::new(0),
            allocs: AtomicUsize::new(0),
            frees: AtomicUsize::new(0),
            reallocs: AtomicUsize::new(0),
            baseline: AtomicUsize::new(0),
            limit: AtomicUsize::new(UNLIMITED),
            hard_percent: AtomicI64::new(-1),
            soft_raw: AtomicUsize::new(UNLIMITED),
            hard_raw: AtomicUsize::new(UNLIMITED),
            over_state: AtomicU8::new(NONE),
            over_limit: AtomicUsize::new(0),
            over_tried: AtomicUsize::new(0),
            forgiven: AtomicUsize::new(0),
            forgiven_huge: AtomicUsize::new(0),
            huge: AtomicUsize::new(0),
            huge_base: AtomicUsize::new(0),
            big: AtomicUsize::new(0),
            big_base: AtomicUsize::new(0),
            forgiven_big: AtomicUsize::new(0),
            top: AtomicUsize::new(0),
            held: AtomicUsize::new(0),
            usual: AtomicUsize::new(0),
            hard_handler: OnceLock::new(),
            in_hard_handler: AtomicBool::new(false),
            pending_hook: OnceLock::new(),
            tracked: AtomicBool::new(false),
            uncounted_slots: [const { AtomicUsize::new(SLOT_FREE) }; UNCOUNTED_SLOTS],
            uncounted_used: AtomicUsize::new(0),
            uncounted_bytes: AtomicUsize::new(0),
            observer: OnceLock::new(),
            observing: AtomicUsize::new(0),
            observed_owner: AtomicBool::new(false),
        }
    }

    /// The wrapped allocator.
    pub const fn inner(&self) -> &A {
        &self.inner
    }

    // ---- accounting -------------------------------------------------

    /// Raw counter snapshot.
    pub fn stats(&self) -> Stats {
        Stats {
            current: self.raw_usage(),
            peak: self.peak.load(Relaxed),
            allocs: self.allocs.load(Relaxed),
            frees: self.frees.load(Relaxed),
            reallocs: self.reallocs.load(Relaxed),
        }
    }

    /// 2 MiB chunks the request thread's heap holds, obtained from the
    /// inner allocator. The first is kept for the life of the allocator;
    /// others go back once [collecting](Self::collect_heap) finds them
    /// without a live block.
    pub fn heap_chunks(&self) -> usize {
        self.heap.chunks()
    }

    /// The pages of those chunks that are in use; the thread owns the heap.
    #[cfg(test)]
    pub(crate) fn heap_used_pages(&self) -> usize {
        assert!(self.is_owner());
        // SAFETY: just asserted.
        unsafe { self.heap.used_pages() }
    }

    /// The small-block heap, as chunk headers record it
    /// ([`heap::chunk_heap`]).
    pub(crate) fn heap_addr(&self) -> *const Heap {
        ptr::from_ref(&self.heap)
    }

    /// Bytes held by live [uncounted](uncounted) blocks (not part of any
    /// usage figure).
    pub fn uncounted_bytes(&self) -> usize {
        self.uncounted_bytes.load(Relaxed)
    }

    /// Whether this allocator has served any allocation, i.e. whether it is
    /// actually installed as the global allocator. When it is not, usage
    /// stays at [`PHP_BASELINE`] and only [`try_reserve`](Self::try_reserve)
    /// enforces the limit.
    pub fn is_active(&self) -> bool {
        self.allocs.load(Relaxed) != 0
    }

    fn reported(&self, raw: usize) -> usize {
        raw.saturating_add(PHP_BASELINE)
            .saturating_sub(self.baseline.load(Relaxed))
    }

    /// `memory_get_usage(false)`: live bytes since the baseline plus
    /// [`PHP_BASELINE`].
    #[inline]
    pub fn usage(&self) -> usize {
        self.reported(self.raw_usage())
    }

    /// `memory_get_usage(true)`: [`usage`](Self::usage) rounded up to 2 MiB
    /// chunks, or exactly [`usage`](Self::usage) in
    /// [tracked mode](Self::set_tracked).
    pub fn real_usage(&self) -> usize {
        if self.is_tracked() {
            return self.usage();
        }
        // `heap->real_size`: whole chunks for small/large blocks plus the
        // huge blocks' own pages.
        let huge = self.request_huge();
        round_to_chunks(self.usage().saturating_sub(huge)).saturating_add(huge)
    }

    fn to_real(&self, bytes: usize) -> usize {
        if self.is_tracked() {
            bytes
        } else {
            round_to_chunks(bytes)
        }
    }

    /// Emulates Zend's tracked allocator (`tracked_malloc`, selected by
    /// `USE_ZEND_ALLOC=0` plus `USE_TRACKED_ALLOC=1`): `heap->real_size`
    /// equals `heap->size`, so real usage — which `memory_limit` changes are
    /// checked against — is no longer rounded to [`CHUNK_SIZE`](crate::CHUNK_SIZE).
    pub fn set_tracked(&self, tracked: bool) {
        self.tracked.store(tracked, Relaxed);
        self.update_thresholds();
    }

    /// Whether [tracked mode](Self::set_tracked) is on.
    pub fn is_tracked(&self) -> bool {
        self.tracked.load(Relaxed)
    }

    /// `memory_get_peak_usage(false)`.
    pub fn peak(&self) -> usize {
        self.reported(self.peak.load(Relaxed))
    }

    /// `memory_get_peak_usage(true)`.
    pub fn real_peak(&self) -> usize {
        self.to_real(self.peak())
    }

    /// `memory_get_usage($real_usage)`.
    pub fn memory_usage(&self, real_usage: bool) -> usize {
        if real_usage {
            self.real_usage()
        } else {
            self.usage()
        }
    }

    /// `memory_get_peak_usage($real_usage)`.
    pub fn peak_usage(&self, real_usage: bool) -> usize {
        if real_usage {
            self.real_peak()
        } else {
            self.peak()
        }
    }

    /// Runs `f`, the engine's own bookkeeping (the cycle collector's
    /// graph), outside the soft limit and the peak: its blocks are counted
    /// while they live, but an allocation in it is never refused for the
    /// limit (the hard ceiling still applies), and afterwards the peak is
    /// what it was or the usage then, whichever is higher. php-src's
    /// collector works in the nodes' own headers and its root buffer, so a
    /// run needs no memory that grows with the heap it walks. Run no user
    /// code in `f`, and free what it builds in it to leave no trace.
    pub fn scratch<R>(&self, f: impl FnOnce() -> R) -> R {
        struct Guard<'a, A>(&'a CountingAlloc<A>, usize);
        impl<A> Drop for Guard<'_, A> {
            fn drop(&mut self) {
                SCRATCH_DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
                let now = self.0.raw_usage();
                self.0.peak.store(self.1.max(now), Relaxed);
            }
        }
        let _guard = Guard(self, self.peak.load(Relaxed));
        SCRATCH_DEPTH.with(|d| d.set(d.get().saturating_add(1)));
        f()
    }

    /// `memory_reset_peak_usage()`: the peak becomes the current usage.
    pub fn reset_peak(&self) {
        self.top
            .store(self.top.load(Relaxed).max(self.peak.load(Relaxed)), Relaxed);
        self.peak.store(self.raw_usage(), Relaxed);
    }

    /// Makes the current raw usage the zero point of reported usage (which
    /// then equals [`PHP_BASELINE`]) and resets the peak.
    pub fn set_baseline(&self) {
        let now = self.raw_usage();
        self.baseline.store(now, Relaxed);
        self.huge_base.store(self.huge.load(Relaxed), Relaxed);
        self.big_base.store(self.big.load(Relaxed), Relaxed);
        self.peak.store(now, Relaxed);
        self.update_thresholds();
    }

    /// Runs `f` with the bytes it allocates or frees, net, left out of
    /// reported usage, the peak and the limits: the
    /// [baseline](Self::set_baseline) moves by the change of raw usage `f`
    /// causes, so [`usage`](Self::usage) reads the same before and after.
    ///
    /// This models php-src's *persistent* allocations (`pemalloc`), which
    /// never reach the Zend heap and so never show in
    /// `memory_get_usage()`, and the startup-sized tables a request carves
    /// from without allocating (the GC root buffer, run-time caches in the
    /// compiler arena): the VM wraps the growth *and* the release of such
    /// buffers in it, so that their size never shows. Only the buffer
    /// operation itself belongs inside `f`: anything else it allocates or
    /// frees (dropping a value that frees an object) would be hidden too.
    /// Bytes allocated here and freed outside it (or the reverse) do show,
    /// as that change. A scope inside another is part of the outer one: its
    /// change is already in the outer one's, so only the outermost moves
    /// the baseline (a persistent stream's filter, created in one, runs a
    /// library's own persistent allocations).
    pub fn persistent<R>(&self, f: impl FnOnce() -> R) -> R {
        struct Guard;
        impl Drop for Guard {
            fn drop(&mut self) {
                PERSISTENT_DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
            }
        }
        if PERSISTENT_DEPTH.with(Cell::get) > 0 {
            return f();
        }
        PERSISTENT_DEPTH.with(|d| d.set(d.get().saturating_add(1)));
        let guard = Guard;
        let before = self.raw_usage();
        let peak = self.peak.load(Relaxed);
        let r = f();
        drop(guard);
        let after = self.raw_usage();
        // (A peak that only blocks freed again in the scope raised goes back.)
        if after != before || self.peak.load(Relaxed) != peak {
            let base = self.baseline.load(Relaxed);
            let (base, peak) = if after > before {
                let d = after - before;
                (base.saturating_add(d), peak.saturating_add(d).max(after))
            } else {
                let d = before - after;
                (base.saturating_sub(d), peak.saturating_sub(d).max(after))
            };
            self.baseline.store(base, Relaxed);
            self.peak.store(peak, Relaxed);
            self.update_thresholds();
        }
        r
    }

    /// Counts what is allocated here from now on as what `of` has beyond its
    /// baseline and more: under its limit, in its peak
    /// ([`kept_compile`](crate::kept_compile)). Owner of both only.
    pub(crate) fn borrow_account(&self, of: &Self) -> Lent {
        let lent = Lent {
            usage: of.raw_usage().saturating_sub(of.baseline.load(Relaxed)),
            huge: of.request_huge(),
            big: of.request_big(),
        };
        self.baseline.store(self.raw_usage(), Relaxed);
        self.huge_base.store(self.huge.load(Relaxed), Relaxed);
        self.big_base.store(self.big.load(Relaxed), Relaxed);
        let owned = self.owned.load(Relaxed).wrapping_add(lent.usage);
        self.owned.store(owned, Relaxed);
        self.huge.fetch_add(lent.huge, Relaxed);
        self.big.fetch_add(lent.big, Relaxed);
        self.peak.store(self.raw_usage(), Relaxed);
        self.hard_percent
            .store(of.hard_percent.load(Relaxed), Relaxed);
        self.tracked.store(of.is_tracked(), Relaxed);
        self.limit.store(of.limit.load(Relaxed), Relaxed);
        self.update_thresholds();
        lent
    }

    /// Ends [`borrow_account`](Self::borrow_account): `of` has the peak that
    /// was reached and the violation of the limit there was.
    pub(crate) fn return_account(&self, of: &Self, lent: &Lent) {
        let peak = self.peak.load(Relaxed);
        let top = peak.saturating_sub(self.baseline.load(Relaxed));
        let over = self.check();
        let owned = self.owned.load(Relaxed).wrapping_sub(lent.usage);
        self.owned.store(owned, Relaxed);
        self.huge.fetch_sub(lent.huge, Relaxed);
        self.big.fetch_sub(lent.big, Relaxed);
        for c in [
            &self.baseline,
            &self.huge_base,
            &self.big_base,
            &self.forgiven,
            &self.forgiven_huge,
            &self.forgiven_big,
        ] {
            c.store(0, Relaxed);
        }
        self.clear();
        self.force_limit(None);
        let top = of.baseline.load(Relaxed).saturating_add(top);
        of.peak.fetch_max(top, Relaxed);
        if let Some(over) = over {
            of.record(over);
        }
    }

    /// Has the handlers of `of` for violations of the limit.
    pub(crate) fn take_hooks(&self, of: &Self) {
        if let Some(h) = of.hard_handler.get() {
            let _ = self.hard_handler.set(*h);
        }
        if let Some(h) = of.pending_hook.get() {
            let _ = self.pending_hook.set(*h);
        }
    }

    // ---- limits -----------------------------------------------------

    /// The soft limit in bytes, `None` when unlimited.
    #[inline]
    pub fn limit(&self) -> Option<usize> {
        match self.limit.load(Relaxed) {
            UNLIMITED => None,
            l => Some(l),
        }
    }

    /// The hard ceiling in bytes, `None` when unlimited.
    pub fn hard_limit(&self) -> Option<usize> {
        self.limit()
            .map(|l| hard_limit_for(l, self.hard_percent.load(Relaxed)))
    }

    /// `zend_set_memory_limit()`: sets the soft limit (`None` = unlimited;
    /// values ≥ [`LIMIT_MAX`] also mean unlimited). Fails, leaving the limit
    /// unchanged, if the new limit is below the current real usage.
    pub fn set_limit(&self, limit: Option<usize>) -> Result<(), SetLimitError> {
        if let Some(requested) = limit.filter(|&l| l < LIMIT_MAX) {
            let current = self.real_usage();
            if requested < current {
                return Err(SetLimitError { requested, current });
            }
        }
        self.force_limit(limit);
        Ok(())
    }

    /// Sets the soft limit without the current-usage check (for request
    /// shutdown, where PHP ignores the failure too).
    pub fn force_limit(&self, limit: Option<usize>) {
        let l = limit.filter(|&l| l < LIMIT_MAX).unwrap_or(UNLIMITED);
        self.limit.store(l, Relaxed);
        self.update_thresholds();
    }

    /// `memory_hard_limit_percent` (`-1` = PHP's default policy, otherwise
    /// ≥ 100). Fails like `OnChangeMemoryHardLimitPercent`.
    pub fn set_hard_limit_percent(&self, percent: i64) -> Result<(), HardLimitPercentError> {
        if percent < 100 && percent != -1 {
            return Err(HardLimitPercentError::Invalid(percent));
        }
        if self.limit().is_some_and(|l| self.real_usage() > l) {
            return Err(HardLimitPercentError::OverSoftLimit(percent));
        }
        self.hard_percent.store(percent, Relaxed);
        self.update_thresholds();
        Ok(())
    }

    /// `OnChangeMemoryLimit` for an already-parsed `memory_limit` value
    /// (`php_support::ini::parse_uquantity`, so `-1` is `u64::MAX`) against
    /// `max_memory_limit` (likewise parsed; `u64::MAX` when unset).
    ///
    /// Divergence: on clamping PHP updates only the INI value and leaves the
    /// heap limit as it was; we apply `max_memory_limit` as the limit.
    pub fn apply_memory_limit_ini(
        &self,
        value: u64,
        max_memory_limit: u64,
    ) -> Result<MemoryLimitIni, SetLimitError> {
        if value > max_memory_limit {
            self.force_limit(limit_from_ini(max_memory_limit));
            let warning =
                (value != u64::MAX).then(|| clamp_to_max_warning(value, max_memory_limit));
            return Ok(MemoryLimitIni::ClampedToMax {
                max: max_memory_limit,
                warning,
            });
        }
        self.set_limit(limit_from_ini(value))?;
        Ok(MemoryLimitIni::Applied)
    }

    fn update_thresholds(&self) {
        let (soft, hard) = match self.limit() {
            None => (UNLIMITED, UNLIMITED),
            Some(l) => {
                // reported > limit  <=>  raw > limit + baseline - PHP_BASELINE
                let base = self.baseline.load(Relaxed);
                let to_raw = |v: usize| v.saturating_add(base).saturating_sub(PHP_BASELINE);
                let hard = hard_limit_for(l, self.hard_percent.load(Relaxed));
                // Small and large blocks only fail when a new chunk would
                // pass the limit (`zend_limit_allows`); huge ones are routed
                // to the slow path by size in `admit`.
                // The forgiven block does not exist for Zend: it counts
                // against neither the soft limit nor the hard ceiling.
                let forgiven = self.forgiven.load(Relaxed);
                let soft = if self.is_tracked() {
                    l.saturating_add(forgiven)
                } else {
                    // A small block fails once the small/large usage would
                    // need a chunk past what the huge blocks leave free.
                    let huge = self.request_huge();
                    let forgiven_huge = self.forgiven_huge.load(Relaxed);
                    let huge_eff = huge.saturating_sub(forgiven_huge);
                    chunk_floor(l.saturating_sub(huge_eff))
                        .saturating_add(huge)
                        .saturating_add(forgiven.saturating_sub(forgiven_huge))
                };
                (to_raw(soft), to_raw(hard).saturating_add(forgiven))
            }
        };
        // While observing, every allocation takes the slow path, which
        // decides whether to report it.
        let soft = if self.observing.load(Relaxed) == 0 {
            soft
        } else {
            0
        };
        self.soft_raw.store(soft, Relaxed);
        self.hard_raw.store(hard, Relaxed);
    }

    // ---- over-limit record -------------------------------------------

    /// Records `over` unless a violation is already recorded or handled;
    /// whether it was recorded.
    fn record(&self, over: OverLimit) -> bool {
        if self
            .over_state
            .compare_exchange(NONE, RECORDING, Acquire, Relaxed)
            .is_ok()
        {
            self.over_limit.store(over.limit, Relaxed);
            self.over_tried.store(over.tried, Relaxed);
            self.over_state.store(PENDING, Release);
            if let Some(hook) = self.pending_hook.get() {
                hook();
            }
            true
        } else {
            false
        }
    }

    /// The pending soft-limit violation, if any, without consuming it.
    /// Cheap (one load). The VM uses [`take`](Self::take) to report it.
    #[inline]
    pub fn check(&self) -> Option<OverLimit> {
        if self.over_state.load(Acquire) == PENDING {
            Some(OverLimit {
                limit: self.over_limit.load(Relaxed),
                tried: self.over_tried.load(Relaxed),
            })
        } else {
            None
        }
    }

    /// Whether a violation is pending and not yet taken. One relaxed load:
    /// this is the per-opcode poll.
    #[inline]
    pub fn is_pending(&self) -> bool {
        self.over_state.load(Relaxed) == PENDING
    }

    /// Takes the pending violation for reporting (`zend_handle_delayed_oom`):
    /// returns it and moves to the *handled* state, in which
    /// [`check`](Self::check) and [`is_pending`](Self::is_pending) report
    /// nothing and no new violation is recorded — PHP raises at most one
    /// memory-limit fatal per request phase, so the unwinding that follows
    /// the fatal cannot trigger another. [`clear`](Self::clear) (at the
    /// start of request shutdown) re-arms recording.
    pub fn take(&self) -> Option<OverLimit> {
        let over = self.check()?;
        self.over_state
            .compare_exchange(PENDING, HANDLED, Relaxed, Relaxed)
            .ok()
            .map(|_| over)
    }

    /// Whether a violation was taken and recording is suspended until
    /// [`clear`](Self::clear).
    pub fn is_handled(&self) -> bool {
        self.over_state.load(Relaxed) == HANDLED
    }

    /// Forgets any pending or handled violation so the next one can be
    /// recorded (`EG(delayed_oom).state = ZEND_OOM_STATE_NONE` at the start
    /// of `php_request_shutdown`).
    pub fn clear(&self) {
        for from in [PENDING, HANDLED] {
            let _ = self
                .over_state
                .compare_exchange(from, NONE, Release, Relaxed);
        }
    }

    /// Whether no memory limit is enforced (`memory_limit = -1`).
    #[inline(always)]
    #[expect(
        clippy::inline_always,
        reason = "two loads, before every direct builtin's result"
    )]
    pub fn is_unlimited(&self) -> bool {
        self.limit().is_none()
    }

    #[inline(always)]
    #[allow(clippy::inline_always)] // a few loads, before every direct builtin's result
    pub fn would_fit(&self, bytes: usize) -> bool {
        // Below the soft threshold every small or large allocation is
        // admitted (`alloc_fast`'s test; it is zero while observing): with a
        // chunk to spare there, no need to ask the limit.
        if bytes <= 255 * crate::limit::PAGE_SIZE
            && self
                .owned
                .load(Relaxed)
                .wrapping_add(self.shared.load(Relaxed))
                .saturating_add(bytes)
                .saturating_add(crate::limit::CHUNK_SIZE)
                <= self.soft_raw.load(Relaxed)
        {
            return true;
        }
        self.would_fit_slow(bytes)
    }

    /// [`would_fit`](Self::would_fit) against the limit itself.
    #[inline(never)]
    fn would_fit_slow(&self, bytes: usize) -> bool {
        let Some(l) = self.limit() else {
            return true;
        };
        // A small or large request with a whole chunk to spare passes
        // `zend_limit_allows` (`round_to_chunks(x) < x + CHUNK_SIZE`) and
        // the tracked-mode sum alike: no need for the exact check.
        if bytes <= 255 * crate::limit::PAGE_SIZE {
            let spare = self
                .usage()
                .saturating_add(self.request_huge())
                .saturating_add(bytes)
                .saturating_add(crate::limit::CHUNK_SIZE);
            if spare <= l {
                return true;
            }
        }
        self.limit_allows(
            self.usage(),
            bytes,
            bytes > MAX_LARGE_SIZE,
            is_big(bytes),
            l,
        )
    }

    /// Whether `size` more bytes at reported usage `usage` (not counting
    /// them) pass `zend_mm_check_limit` under `limit` (see
    /// [`zend_limit_allows`]; exact bytes in [tracked mode](Self::set_tracked)).
    fn limit_allows(
        &self,
        usage: usize,
        size: usize,
        huge_request: bool,
        big_request: bool,
        limit: usize,
    ) -> bool {
        let usage = usage.saturating_sub(self.forgiven.load(Relaxed));
        if self.is_tracked() {
            return usage.saturating_add(size) <= limit;
        }
        let huge = self
            .request_huge()
            .saturating_sub(self.forgiven_huge.load(Relaxed));
        let small = usage.saturating_sub(huge);
        // A block of more than half a chunk's pages needs a chunk no other
        // such block uses (`zend_mm_alloc_pages` finds no room for it
        // next to one): Zend has at least one chunk per big block.
        if big_request && !huge_request {
            let chunks = self
                .request_big()
                .saturating_add(1)
                .saturating_mul(crate::limit::CHUNK_SIZE);
            if chunks.saturating_add(huge) > limit {
                return false;
            }
        }
        // A realloc growing into a huge block is checked as a huge request.
        let size_class = if huge_request && size <= MAX_LARGE_SIZE {
            MAX_LARGE_SIZE + 1
        } else {
            size
        };
        if size_class != size {
            let block = size.div_ceil(crate::limit::PAGE_SIZE) * crate::limit::PAGE_SIZE;
            return round_to_chunks(small)
                .saturating_add(huge)
                .saturating_add(block)
                <= limit;
        }
        zend_limit_allows(small, huge, size, limit)
    }

    /// Fallible-allocation check for builtins: if allocating `bytes` more
    /// would exceed the soft limit, records the violation (so the VM's next
    /// [`check`](Self::check) raises the fatal) and returns it; the builtin
    /// should then return without allocating (PHP's `RETURN_OOM()`).
    pub fn try_reserve(&self, bytes: usize) -> Result<(), OverLimit> {
        match self.limit() {
            Some(limit) if !self.would_fit(bytes) => {
                let over = OverLimit {
                    limit,
                    tried: self.reserve_tried(bytes),
                };
                self.record(over);
                Err(over)
            }
            _ => Ok(()),
        }
    }

    /// The "tried to allocate" figure for a reservation of `bytes` that
    /// fails the limit: what php-src's `emalloc(bytes)` would have asked
    /// `zend_mm_check_limit` for ([`zend_tried`] of the charged size). A
    /// size so large that its page rounding overflows (an overflowing
    /// [`try_reserve_n`](Self::try_reserve_n)) is reported as it is.
    fn reserve_tried(&self, bytes: usize) -> usize {
        if self.is_tracked() {
            bytes
        } else if bytes > MAX_LARGE_SIZE {
            bytes
                .checked_next_multiple_of(crate::limit::PAGE_SIZE)
                .unwrap_or(bytes)
        } else {
            crate::limit::CHUNK_SIZE
        }
    }

    /// [`try_reserve`](Self::try_reserve) for `count` elements of
    /// `elem_size` bytes plus `extra`, treating arithmetic overflow as a
    /// violation of `usize::MAX` bytes.
    pub fn try_reserve_n(
        &self,
        count: usize,
        elem_size: usize,
        extra: usize,
    ) -> Result<(), OverLimit> {
        let bytes = count
            .checked_mul(elem_size)
            .and_then(|b| b.checked_add(extra))
            .unwrap_or(usize::MAX);
        self.try_reserve(bytes)
    }

    /// Installs the function called (once) when an allocation would cross
    /// the hard ceiling. It runs inside the allocator with the ceiling
    /// disabled, may allocate, and must terminate the process — the PHP
    /// behaviour is to print `"{exceeded} in {file} on line {line}\n"` to
    /// stderr and exit with status 137. Returns `false` if a handler was
    /// already installed.
    pub fn set_hard_limit_handler(&self, handler: HardLimitHandler) -> bool {
        self.hard_handler.set(handler).is_ok()
    }

    /// Installs the function called each time a memory-limit violation is
    /// recorded, i.e. becomes [pending](Self::is_pending): by an allocation
    /// crossing the soft limit or by [`try_reserve`](Self::try_reserve).
    /// The VM can use it to raise its combined interrupt flag (php-src's
    /// `EG(vm_interrupt)`) instead of polling [`is_pending`](Self::is_pending)
    /// on every opcode. It runs once per recorded violation (none is
    /// recorded again until the pending one is [taken](Self::take) and
    /// [cleared](Self::clear)), after the violation is visible to
    /// [`check`](Self::check), on the thread that recorded it and possibly
    /// inside the allocator: it must not panic or block and should not
    /// allocate (setting an atomic flag is the intended use). Installed
    /// once; returns `false` if a hook was already installed.
    pub fn set_pending_hook(&self, hook: PendingHook) -> bool {
        self.pending_hook.set(hook).is_ok()
    }

    // ---- heap observer ------------------------------------------------

    /// Installs the heap observer (once; returns `false` if one was already
    /// installed). It hears nothing until [`observe`](Self::observe) turns
    /// observing on.
    pub fn set_observer(&self, observer: HeapObserver) -> bool {
        self.observer.set(observer).is_ok()
    }

    /// Starts (`true`) or stops (`false`) reporting the calling thread's
    /// heap operations to the [observer](Self::set_observer): allocations,
    /// frees, reallocations and [`gc_mem_caches`](Self::gc_mem_caches)
    /// (`zend_mm_set_heap()` of an observed heap and back). Other threads
    /// are never reported, nor are huge [uncounted](uncounted) blocks. Without an
    /// observer, or when another thread is already observed, starting does
    /// nothing.
    pub fn observe(&self, on: bool) {
        let token = thread_token();
        if on {
            if self.observer.get().is_none()
                || self
                    .observing
                    .compare_exchange(0, token, Relaxed, Relaxed)
                    .is_err()
            {
                return;
            }
            // Route this thread's frees through the non-owner path (and
            // its allocations off `ThreadAlloc`'s owner fast path, first).
            // Release: whoever takes the heap next must see its lists.
            crate::threads::forget_owned(ptr::from_ref(self).cast::<u8>());
            if self
                .owner
                .compare_exchange(token, 0, Release, Relaxed)
                .is_ok()
            {
                self.observed_owner.store(true, Relaxed);
            }
        } else {
            if self
                .observing
                .compare_exchange(token, 0, Relaxed, Relaxed)
                .is_err()
            {
                return;
            }
            if self.observed_owner.swap(false, Relaxed) {
                let _ = self.owner.compare_exchange(0, token, Acquire, Relaxed);
            }
        }
        self.update_thresholds();
        crate::threads::refresh_owned();
    }

    /// Whether some thread's heap operations are being
    /// [observed](Self::observe).
    pub fn is_observing(&self) -> bool {
        self.observing.load(Relaxed) != 0
    }

    /// Whether an operation of the calling thread is to be reported now.
    #[inline]
    fn observed_here(&self) -> bool {
        let observed = self.observing.load(Relaxed);
        observed != 0
            && observed == thread_token()
            && !IN_OBSERVER.try_with(Cell::get).unwrap_or(true)
    }

    /// Reports `event` to the observer if the calling thread is observed
    /// (and not already inside the observer).
    #[cold]
    #[inline(never)]
    fn notify(&self, event: HeapEvent) {
        struct Guard;
        impl Drop for Guard {
            fn drop(&mut self) {
                let _ = IN_OBSERVER.try_with(|c| c.set(false));
            }
        }
        if !self.observed_here() {
            return;
        }
        let Some(observer) = self.observer.get() else {
            return;
        };
        if IN_OBSERVER.try_with(|c| c.replace(true)).unwrap_or(true) {
            return;
        }
        let _guard = Guard;
        observer(event);
    }

    /// The release half of a free made by a thread that is not the owner
    /// (other threads, and the [observed](Self::observe) one).
    #[cold]
    #[inline(never)]
    fn release_foreign(&self, ptr: *mut u8, size: usize) {
        self.shared.fetch_sub(size, Relaxed);
        if self.is_observing() {
            self.notify(HeapEvent::Free { addr: ptr.addr() });
        }
    }

    // ---- request lifecycle ------------------------------------------

    /// Request startup: baseline the counters, clear any stale violation and
    /// apply the INI `memory_limit`. On error the limit is left unlimited
    /// and the caller should warn and fall back to [`DEFAULT_LIMIT`]
    /// (PHP keeps the previous value, which at startup is the default).
    ///
    /// [`DEFAULT_LIMIT`]: crate::DEFAULT_LIMIT
    pub fn request_start(&self, limit: Option<usize>) -> Result<(), SetLimitError> {
        // A thread that binds here is unbound by `request_end`; one that
        // bound itself explicitly before keeps the heap (php-cli: through
        // the teardown that follows its single request).
        if self.bind() == Bind::Taken {
            self.request_bound.store(true, Relaxed);
        }
        crate::threads::refresh_owned();
        self.forgiven.store(0, Relaxed);
        self.forgiven_huge.store(0, Relaxed);
        self.force_limit(None);
        self.set_baseline();
        self.clear();
        self.set_limit(limit)
    }

    // ---- allocator hot path -----------------------------------------

    /// Accounts `size` more live bytes, unless the allocation must fail or
    /// is a huge one made in an [uncounted](uncounted) scope.
    ///
    /// `owner` is [`is_owner`](Self::is_owner), computed once by the caller.
    #[inline]
    fn admit(&self, size: usize, huge: bool, big: bool, owner: bool) -> Admit {
        let new = self.add_live_as(size, owner);
        if new > self.soft_raw.load(Relaxed) || huge || big {
            return self.admit_slow(new, size, huge, big);
        }
        self.raise_peak(new, owner);
        Admit::Counted
    }

    /// Raises the peak to `new` if that is higher. The owner thread stores
    /// it plainly (`fetch_max` was a locked CAS on every allocation while
    /// usage grew); other threads use `fetch_max`. A peak another thread
    /// raises between the owner's load and store is overwritten: the peak
    /// is informational, like the call counters (see [`bump`]), and PHP runs
    /// a request on one thread.
    #[inline]
    fn raise_peak(&self, new: usize, owner: bool) {
        if new > self.peak.load(Relaxed) {
            if owner {
                self.peak.store(new, Relaxed);
            } else {
                self.peak.fetch_max(new, Relaxed);
            }
        }
    }

    /// Accounts for a block of `layout` that would be allocated now and
    /// freed right away, without the block: `true` when that leaves the
    /// counts as they are and the peak where the allocation would have
    /// put it. The owner thread asks, the block would come off its bin's
    /// free list (no new run, no new chunk) and its bytes stay under the
    /// soft threshold (no limit to check), as
    /// [`alloc_fast`](Self::alloc_fast) tests them. `false`, nothing
    /// recorded, otherwise. What a caller asks before it uses a block it
    /// holds again instead of taking a new one and freeing the old
    /// (php-vm's `new` over a variable's last object). Plain loads and
    /// one store.
    #[inline]
    pub fn transient(&self, layout: Layout) -> bool {
        let Some(info) = heap::small_layout_info(layout) else {
            return false;
        };
        if !self.is_owner() || !self.heap.has_free(heap::size_info_bin(info)) {
            return false;
        }
        let new = self
            .owned
            .load(Relaxed)
            .wrapping_add(heap::size_info_charge(info))
            .wrapping_add(self.shared.load(Relaxed));
        if new > self.soft_raw.load(Relaxed) {
            return false;
        }
        if new > self.peak.load(Relaxed) {
            self.peak.store(new, Relaxed);
        }
        true
    }

    /// [`admit`](Self::admit) past the soft threshold or for a huge block.
    #[cold]
    #[inline(never)]
    fn admit_slow(&self, new: usize, size: usize, huge: bool, big: bool) -> Admit {
        if size > MAX_LARGE_SIZE && in_uncounted_scope() {
            if let Some(slot) = self.claim_uncounted_slot() {
                self.release(size);
                return Admit::Uncounted(slot);
            }
        }
        if !self.admit_over_soft(new, size, huge, big) {
            self.release(size);
            return Admit::Refused;
        }
        self.raise_peak(new, self.is_owner());
        if self.observed_here() {
            return Admit::Observed;
        }
        Admit::Counted
    }

    #[cold]
    #[inline(never)]
    fn admit_over_soft(&self, new: usize, size: usize, huge: bool, big: bool) -> bool {
        let in_handler = self.in_hard_handler.load(Relaxed);
        if !in_handler
            && (new > self.hard_raw.load(Relaxed) || (huge && self.huge_past_hard(new, size, big)))
        {
            if in_fallible_scope() {
                // zend_mm_check_limit() raises the hard limit error only for
                // `!heap->fallible`: a fallible allocation past the hard limit
                // fails as one past the soft limit does, the soft limit's
                // error queued (bzcompress() of a buffer that would cross it:
                // "Allowed memory size of N bytes exhausted").
                let limit = self.limit.load(Relaxed);
                if limit != UNLIMITED {
                    self.record(OverLimit {
                        limit,
                        tried: zend_tried(size, huge, self.is_tracked()),
                    });
                }
                return false;
            }
            if let Some(handler) = self.hard_handler.get() {
                if !self.in_hard_handler.swap(true, Relaxed) {
                    let hard_limit = self.hard_limit().unwrap_or(LIMIT_MAX);
                    handler(HardLimitExceeded {
                        hard_limit,
                        tried: zend_tried(size, huge, self.is_tracked()),
                    });
                }
            }
            return false;
        }
        if in_handler || in_scratch_scope() {
            return true;
        }
        let limit = self.limit.load(Relaxed);
        if limit == UNLIMITED {
            return true;
        }
        let before = self.reported(new).saturating_sub(size);
        if self.limit_allows(before, size, huge, big, limit) {
            return true;
        }
        let recorded = self.record(OverLimit {
            limit,
            tried: zend_tried(size, huge, self.is_tracked()),
        });
        let granted = !in_fallible_scope();
        if recorded && granted {
            // Zend's failing allocation never happens; ours does, so leave
            // it out of the checks for the rest of the request (shutdown
            // functions and destructors still run under the limit).
            self.forgiven.fetch_add(size, Relaxed);
            if huge {
                self.forgiven_huge.fetch_add(size, Relaxed);
            }
            if big && !huge {
                self.forgiven_big.fetch_add(1, Relaxed);
            }
            self.update_thresholds();
        }
        granted
    }

    /// Whether a huge request of `size` bytes (a huge block, or a huge
    /// block's growth) that takes usage to `new` raw bytes passes the hard
    /// limit as `zend_mm_check_limit` counts it: `heap->real_size` (whole
    /// chunks and the huge blocks' pages) and the request's pages, where
    /// the raw usage leaves the chunks' free pages out. (Under 13M,
    /// php-src's move of an 8392704-byte block to 16781312 bytes passes
    /// its 27262976-byte hard limit by 8192 bytes.)
    fn huge_past_hard(&self, new: usize, size: usize, big: bool) -> bool {
        if self.is_tracked() {
            return false;
        }
        let Some(hard) = self.hard_limit() else {
            return false;
        };
        let before = self.reported(new).saturating_sub(size);
        !self.limit_allows(before, size, true, big, hard)
    }

    /// Bookkeeping for huge blocks (cold: they are 2 MiB or more): `add`
    /// and `sub` live bytes, then re-derive the thresholds.
    #[cold]
    #[inline(never)]
    fn huge_change(&self, add: usize, sub: usize) {
        if add >= sub {
            self.huge.fetch_add(add - sub, Relaxed);
        } else {
            saturating_sub(&self.huge, sub - add);
        }
        self.update_thresholds();
    }

    /// Live big large blocks ([`is_big`]) allocated since the baseline,
    /// the forgiven ones left out.
    fn request_big(&self) -> usize {
        self.big
            .load(Relaxed)
            .saturating_sub(self.big_base.load(Relaxed))
            .saturating_sub(self.forgiven_big.load(Relaxed))
    }

    /// Big-block bookkeeping: `add` and `sub` live blocks.
    fn big_change(&self, add: usize, sub: usize) {
        if add > sub {
            self.big.fetch_add(add - sub, Relaxed);
        } else if sub > add {
            saturating_sub(&self.big, sub - add);
        }
    }

    /// Live huge-block bytes allocated since the baseline.
    #[inline]
    fn request_huge(&self) -> usize {
        self.huge
            .load(Relaxed)
            .saturating_sub(self.huge_base.load(Relaxed))
    }

    // ---- uncounted-block registry ------------------------------------

    /// Reserves a free registry slot (`SLOT_CLAIMED`), `None` when full.
    fn claim_uncounted_slot(&self) -> Option<usize> {
        let slot = self.uncounted_slots.iter().position(|s| {
            s.compare_exchange(SLOT_FREE, SLOT_CLAIMED, Relaxed, Relaxed)
                .is_ok()
        })?;
        self.uncounted_used.fetch_add(1, Relaxed);
        Some(slot)
    }

    /// Returns `slot` to the free pool.
    fn free_uncounted_slot(&self, slot: usize) {
        self.uncounted_slots[slot].store(SLOT_FREE, Relaxed);
        self.uncounted_used.fetch_sub(1, Relaxed);
    }

    /// Records the uncounted block `p` of `size` bytes in its claimed
    /// `slot`, or frees the slot if the inner allocation failed.
    fn register_uncounted(&self, slot: usize, p: *mut u8, size: usize) {
        if p.is_null() {
            self.free_uncounted_slot(slot);
        } else {
            self.uncounted_slots[slot].store(p.addr(), Relaxed);
            self.uncounted_bytes.fetch_add(size, Relaxed);
        }
    }

    /// The registry slot holding block `p`, if it is uncounted.
    fn uncounted_slot_of(&self, p: *mut u8) -> Option<usize> {
        if self.uncounted_used.load(Relaxed) == 0 {
            return None;
        }
        let addr = p.addr();
        self.uncounted_slots
            .iter()
            .position(|s| s.load(Relaxed) == addr)
    }

    /// If the huge block `p` of `size` bytes about to be freed is
    /// uncounted, drops it from the registry and returns `true`.
    #[cold]
    #[inline(never)]
    fn forget_uncounted(&self, p: *mut u8, size: usize) -> bool {
        let Some(slot) = self.uncounted_slot_of(p) else {
            return false;
        };
        self.free_uncounted_slot(slot);
        self.uncounted_bytes.fetch_sub(size, Relaxed);
        true
    }

    /// Accounts `size` live bytes without any limit check (a block that
    /// leaves the registry by shrinking).
    fn count_granted(&self, size: usize) {
        let owner = self.is_owner();
        let new = self.add_live_as(size, owner);
        self.raise_peak(new, owner);
    }

    /// The free fast path for a small heap block of this allocator, on
    /// its owner thread: `zend_mm_free_heap`'s small-block branch and
    /// `zend_mm_free_small` (the bin from the run's page-map entry, one
    /// free-list push, `heap->size -= bin_data_size[bin_num]`). No call
    /// counter: `ZEND_MM_STAT` keeps the size and the peak only.
    ///
    /// # Safety
    ///
    /// The calling thread is the owner ([`is_owner`](Self::is_owner));
    /// `ptr` is a live block of this allocator's heap
    /// ([`heap::is_heap_block`]: the caller guarantees the block is this
    /// allocator's, or found the allocator from its chunk), and the caller
    /// gives it up.
    #[inline(always)]
    #[allow(clippy::inline_always)] // the hot half of every small free
    pub(crate) unsafe fn free_small_owned(&self, ptr: *mut u8, info: u32) {
        // SAFETY: forwarded contract; `info` came from `heap::small_layout_info(layout)`.
        unsafe { self.heap.push(ptr, heap::size_info_bin(info)) };
        let size = heap::size_info_charge(info);
        self.owned
            .store(self.owned.load(Relaxed).wrapping_sub(size), Relaxed);
    }

    /// Whether the small block `p` is surely one of this allocator's heap
    /// ([`heap::Heap::holds`]). Asked by the owner only.
    #[inline(always)]
    #[allow(clippy::inline_always)] // in every small free
    pub(crate) fn holds_small(&self, p: *const u8) -> bool {
        self.heap.holds(p)
    }

    /// Has [`holds_small`](Self::holds_small) know the chunk of `p`, a block
    /// of this allocator's heap, whose owner the calling thread is.
    pub(crate) fn note_near(&self, p: *const u8) {
        self.heap.note_near(p);
    }

    /// Whether the calling thread owns this allocator and its heap: one
    /// load and a compare with the thread's token (`AG(mm_heap)` is the
    /// thread's own heap in C, so `_efree` needs no such test).
    #[inline(always)]
    #[allow(clippy::inline_always)] // in every fast path
    pub(crate) fn is_owner(&self) -> bool {
        self.owner.load(Relaxed) == thread_token()
    }

    /// Adds `size` live bytes, returning the new total; `owner` is
    /// [`is_owner`](Self::is_owner).
    #[inline]
    fn add_live_as(&self, size: usize, owner: bool) -> usize {
        if owner {
            let owned_now = self.owned.load(Relaxed).wrapping_add(size);
            self.owned.store(owned_now, Relaxed);
            owned_now.wrapping_add(self.shared.load(Relaxed))
        } else {
            let shared = self.shared.fetch_add(size, Relaxed).wrapping_add(size);
            shared.wrapping_add(self.owned.load(Relaxed))
        }
    }

    #[inline]
    fn release(&self, size: usize) {
        if self.is_owner() {
            self.owned
                .store(self.owned.load(Relaxed).wrapping_sub(size), Relaxed);
        } else {
            self.shared.fetch_sub(size, Relaxed);
        }
    }

    /// Live bytes, exact.
    pub fn raw_usage(&self) -> usize {
        self.owned
            .load(Relaxed)
            .wrapping_add(self.shared.load(Relaxed))
    }

    /// How much the usage can grow before it is the peak.
    pub(crate) fn below_peak(&self) -> usize {
        self.peak.load(Relaxed).saturating_sub(self.raw_usage())
    }

    /// Makes the calling thread the *owner*, unless another thread owns
    /// the allocator: its allocations and frees are accounted with plain
    /// loads/stores instead of locked instructions, and its small blocks
    /// come from the request thread's heap (PHP runs a request on one
    /// thread, so this is the fast path). Other threads keep using atomic
    /// read-modify-writes and the inner allocator, so totals stay exact.
    /// [`request_start`](Self::request_start) calls this.
    ///
    /// Ownership never moves away from a live owner (its heap's free lists
    /// are not locked): it is free again once the owner calls
    /// [`unbind_current_thread`](Self::unbind_current_thread), and binding
    /// returns `false` until then. A thread bound this way (explicitly)
    /// keeps the heap across [`request_end`](Self::request_end): php-cli
    /// binds before module startup and so tears the request down on the
    /// owner path; a thread that [`request_start`](Self::request_start)
    /// bound is unbound by `request_end`.
    pub fn bind_to_current_thread(&self) -> bool {
        match self.bind() {
            Bind::Taken | Bind::Owner => {
                self.request_bound.store(false, Relaxed);
                crate::threads::refresh_owned();
                true
            }
            Bind::Foreign => false,
        }
    }

    /// Takes the heap for the calling thread unless another thread owns it.
    fn bind(&self) -> Bind {
        // Before the heap can make its first chunk (only an owner
        // allocates from it, and every owner binds first): the chunk
        // headers name this allocator ([`heap::chunk_home`]). Always the
        // same value, so a binder that loses the race writes nothing new.
        self.heap.set_home(ptr::from_ref(self).cast::<u8>());
        let me = thread_token();
        if self.observing.load(Relaxed) == me {
            return self.bind_observed();
        }
        // Acquire: see the heap as the previous owner left it.
        match self.owner.compare_exchange(0, me, Acquire, Relaxed) {
            Ok(_) => Bind::Taken,
            Err(current) if current == me => Bind::Owner,
            Err(_) => Bind::Foreign,
        }
    }

    /// [`bind`](Self::bind) on the [observed](Self::observe) thread, which
    /// holds no ownership while it is observed (its frees take the
    /// non-owner path, where they are reported): the heap is marked to be
    /// given to it when observing stops, as when observing took it. Without
    /// this a request started after observing began (php-src's `zend_test`
    /// installs its observed heap at module startup when its directive is
    /// given on the command line) took the heap back, and its frees went
    /// unreported.
    #[cold]
    #[inline(never)]
    fn bind_observed(&self) -> Bind {
        if self.observed_owner.load(Relaxed) {
            return Bind::Owner;
        }
        if self.owner.load(Acquire) != 0 {
            return Bind::Foreign;
        }
        self.observed_owner.store(true, Relaxed);
        Bind::Taken
    }

    /// Gives up ownership if the calling thread is the owner (see
    /// [`bind_to_current_thread`](Self::bind_to_current_thread)). Its
    /// later frees of heap blocks go to the heap's remote lists, its
    /// allocations to the inner allocator. On the thread being
    /// [observed](Self::observe) (which holds no ownership while observed)
    /// it cancels the give-back that stopping the observer would do.
    pub fn unbind_current_thread(&self) {
        let me = thread_token();
        if self.observing.load(Relaxed) == me {
            self.observed_owner.store(false, Relaxed);
        }
        // `ThreadAlloc`'s fast paths stop using the heap before it is
        // given up.
        crate::threads::forget_owned(ptr::from_ref(self).cast::<u8>());
        // Release: the next owner must see the heap's lists.
        if self.owner.compare_exchange(me, 0, Release, Relaxed).is_ok() {
            self.request_bound.store(false, Relaxed);
        }
    }

    /// Whether the calling thread is the owner.
    pub fn is_bound_to_current_thread(&self) -> bool {
        self.is_owner()
    }
}

impl<A: GlobalAlloc> CountingAlloc<A> {
    // ---- block layer: the heap or the inner allocator ------------------
    //
    // These serve and release blocks without any accounting. A block comes
    // from the heap when the owner thread asks for a size the heap serves;
    // `heap::is_heap_block` tells the two kinds apart when it is freed or
    // reallocated.

    /// A block for `layout` outside the heap: a mapping of its own for a
    /// huge block ([`huge_map`], as `zend_mm_alloc_huge`), else from
    /// `inner`.
    ///
    /// # Safety
    ///
    /// `GlobalAlloc::alloc`'s contract for `layout`.
    #[inline]
    unsafe fn phys_alloc(&self, layout: Layout) -> *mut u8 {
        if huge_map::serves(layout) {
            // SAFETY: `layout` is huge; the block is released by
            // `phys_dealloc`/`phys_realloc`, which route it back by layout.
            // It is charged to this allocator, which frees it.
            return unsafe { huge_map::alloc(layout.size(), ptr::from_ref(self).addr()) };
        }
        // SAFETY: caller upholds `GlobalAlloc::alloc`'s contract.
        unsafe { self.inner.alloc(layout) }
    }

    /// [`phys_alloc`](Self::phys_alloc), zero-filled (a new mapping is).
    ///
    /// # Safety
    ///
    /// As [`phys_alloc`](Self::phys_alloc).
    #[inline]
    unsafe fn phys_alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        if huge_map::serves(layout) {
            // SAFETY: as in `phys_alloc`; anonymous mappings are zeroed.
            return unsafe { huge_map::alloc(layout.size(), ptr::from_ref(self).addr()) };
        }
        // SAFETY: caller upholds `GlobalAlloc::alloc_zeroed`'s contract.
        unsafe { self.inner.alloc_zeroed(layout) }
    }

    /// Releases a block [`phys_alloc`](Self::phys_alloc) gave for `layout`.
    ///
    /// # Safety
    ///
    /// `ptr` is such a live block, allocated with `layout`.
    #[inline]
    unsafe fn phys_dealloc(&self, ptr: *mut u8, layout: Layout) {
        if huge_map::serves(layout) {
            // SAFETY: a huge layout's block is a mapping of its own.
            unsafe { huge_map::dealloc(ptr, layout.size()) };
        } else {
            // SAFETY: any other layout's block came from `inner`.
            unsafe { self.inner.dealloc(ptr, layout) };
        }
    }

    /// Resizes a block [`phys_alloc`](Self::phys_alloc) gave: a huge block
    /// staying huge keeps its pages when it shrinks or the pages after it
    /// are free, else moves ([`huge_map::realloc`]; the counted growth of a
    /// huge block goes through [`realloc_huge_grow`](Self::realloc_huge_grow)
    /// instead, which checks the limit for a move); one crossing the huge
    /// threshold moves between a mapping and `inner`; anything else is
    /// `inner`'s. Null, with `ptr` untouched, on failure.
    ///
    /// # Safety
    ///
    /// `GlobalAlloc::realloc`'s contract; `ptr` came from `phys_alloc`.
    #[inline]
    unsafe fn phys_realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: `realloc`'s contract makes this a valid layout.
        let new_layout = unsafe { Layout::from_size_align_unchecked(new_size, layout.align()) };
        match (huge_map::serves(layout), huge_map::serves(new_layout)) {
            // SAFETY: an `inner` block, resized by `inner` (contract).
            (false, false) => unsafe { self.inner.realloc(ptr, layout, new_size) },
            // SAFETY: a mapping of `layout.size()` bytes charged to this
            // allocator, to a huge size.
            (true, true) => unsafe {
                huge_map::realloc(ptr, layout.size(), new_size, ptr::from_ref(self).addr())
            },
            // SAFETY: forwarded contract.
            _ => unsafe { self.phys_move(ptr, layout, new_size) },
        }
    }

    /// Moves a block [`phys_alloc`](Self::phys_alloc) gave to a new one of
    /// `new_size` bytes (`zend_mm_realloc_slow`'s allocation, copy and
    /// free), or returns null with `ptr` untouched.
    ///
    /// # Safety
    ///
    /// `GlobalAlloc::realloc`'s contract; `ptr` came from `phys_alloc`.
    unsafe fn phys_move(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: `realloc`'s contract makes this a valid layout.
        let new_layout = unsafe { Layout::from_size_align_unchecked(new_size, layout.align()) };
        // SAFETY: `new_layout` has a non-zero size (contract).
        let q = unsafe { self.phys_alloc(new_layout) };
        if !q.is_null() {
            // SAFETY: both blocks are live and distinct and hold the bytes
            // copied; then the old one is released where it came from.
            unsafe {
                ptr::copy_nonoverlapping(ptr, q, layout.size().min(new_size));
                self.phys_dealloc(ptr, layout);
            }
        }
        q
    }

    /// A block for `layout`: from the heap on the owner thread when it
    /// serves the size, otherwise (or when the heap cannot get a chunk)
    /// from `inner`.
    ///
    /// # Safety
    ///
    /// `GlobalAlloc::alloc`'s contract for `layout`; `owner` is
    /// [`is_owner`](Self::is_owner).
    #[inline]
    unsafe fn raw_alloc(&self, layout: Layout, owner: bool) -> *mut u8 {
        if owner {
            if let Some(bin) = heap::small_bin(layout) {
                // SAFETY: the calling thread owns the heap, `bin` comes from
                // `small_bin` and the heap's chunks always come from `inner`.
                let p = unsafe { self.heap.alloc(&self.inner, bin) };
                if !p.is_null() {
                    return p;
                }
            } else if let Some(pages) = heap::large_pages(layout) {
                // SAFETY: as above; `large_pages` gives at most a chunk's.
                let p = unsafe { self.heap.alloc_large(&self.inner, pages) };
                if !p.is_null() {
                    return p;
                }
            }
        }
        // SAFETY: caller upholds `GlobalAlloc::alloc`'s contract.
        unsafe { self.phys_alloc(layout) }
    }

    /// [`raw_alloc`](Self::raw_alloc), zero-filled.
    ///
    /// # Safety
    ///
    /// As [`raw_alloc`](Self::raw_alloc).
    #[inline]
    unsafe fn raw_alloc_zeroed(&self, layout: Layout, owner: bool) -> *mut u8 {
        if owner {
            if let Some(bin) = heap::small_bin(layout) {
                // SAFETY: as in `raw_alloc`.
                let p = unsafe { self.heap.alloc(&self.inner, bin) };
                if !p.is_null() {
                    // SAFETY: the block holds at least `layout.size()` bytes
                    // (its bin's size) and is ours alone.
                    unsafe { ptr::write_bytes(p, 0, layout.size()) };
                    return p;
                }
            } else if let Some(pages) = heap::large_pages(layout) {
                // SAFETY: as in `raw_alloc`; the pages hold `layout.size()`
                // bytes and are ours alone.
                unsafe {
                    let p = self.heap.alloc_large(&self.inner, pages);
                    if !p.is_null() {
                        ptr::write_bytes(p, 0, layout.size());
                        return p;
                    }
                }
            }
        }
        // SAFETY: caller upholds `GlobalAlloc::alloc_zeroed`'s contract.
        unsafe { self.phys_alloc_zeroed(layout) }
    }

    /// Releases the block `ptr` to whichever allocator served it.
    ///
    /// # Safety
    ///
    /// `GlobalAlloc::dealloc`'s contract; `owner` is
    /// [`is_owner`](Self::is_owner).
    #[inline]
    unsafe fn raw_dealloc(&self, ptr: *mut u8, layout: Layout, owner: bool) {
        if let Some(bin) = heap::small_bin(layout) {
            if heap::is_heap_block(ptr) {
                // SAFETY: `ptr` lies in a heap chunk, so it is a block of
                // this allocator's heap (the caller guarantees it was
                // allocated here, and `inner`'s own blocks cannot overlap a
                // chunk, itself a live `inner` block), of the bin its
                // layout maps to.
                unsafe { self.heap.free(ptr, bin, owner) };
                return;
            }
        } else if heap::large_pages(layout).is_some() && heap::is_heap_block(ptr) {
            // SAFETY: as above, a large block of this allocator's heap.
            unsafe { self.heap.free_large(&self.inner, ptr, owner) };
            return;
        }
        // SAFETY: not a heap block, so `phys_alloc` gave it for `layout`.
        unsafe { self.phys_dealloc(ptr, layout) };
    }

    /// Resizes the block `ptr` without accounting. A heap block stays in
    /// place when the new size maps to the same bin, or both are large and the
    /// pages it needs more are free (`zend_mm_realloc_heap`); otherwise it
    /// moves to a block from
    /// [`raw_alloc`](Self::raw_alloc) and is freed. An `inner` block is
    /// resized by `inner`. On failure the old block is left untouched and
    /// null is returned.
    ///
    /// # Safety
    ///
    /// `GlobalAlloc::realloc`'s contract; `owner` is
    /// [`is_owner`](Self::is_owner).
    #[inline]
    unsafe fn raw_realloc(
        &self,
        ptr: *mut u8,
        layout: Layout,
        new_size: usize,
        owner: bool,
    ) -> *mut u8 {
        if let Some(bin) = heap::small_bin(layout) {
            if heap::is_heap_block(ptr) {
                // SAFETY: `realloc`'s contract makes this a valid layout.
                let new_layout =
                    unsafe { Layout::from_size_align_unchecked(new_size, layout.align()) };
                if heap::small_bin(new_layout) == Some(bin) {
                    return ptr;
                }
                // SAFETY: `new_layout` has a non-zero size (contract).
                let q = unsafe { self.raw_alloc(new_layout, owner) };
                if !q.is_null() {
                    // SAFETY: both blocks are live and distinct, each holds
                    // at least the bytes copied; then `ptr` (a heap block
                    // of `bin`, see `raw_dealloc`) is released.
                    unsafe {
                        ptr::copy_nonoverlapping(ptr, q, layout.size().min(new_size));
                        self.heap.free(ptr, bin, owner);
                    }
                }
                return q;
            }
        } else if heap::large_pages(layout).is_some() && heap::is_heap_block(ptr) {
            // SAFETY: `realloc`'s contract makes this a valid layout.
            let new_layout = unsafe { Layout::from_size_align_unchecked(new_size, layout.align()) };
            if let Some(pages) = heap::large_pages(new_layout).filter(|_| owner) {
                // SAFETY: the calling thread owns the heap, whose large block
                // `ptr` is.
                if unsafe { self.heap.resize_large(ptr, pages) } {
                    return ptr;
                }
            }
            // SAFETY: as for a small block.
            unsafe {
                let q = self.raw_alloc(new_layout, owner);
                if !q.is_null() {
                    ptr::copy_nonoverlapping(ptr, q, layout.size().min(new_size));
                    self.heap.free_large(&self.inner, ptr, owner);
                }
                return q;
            }
        }
        // SAFETY: not a heap block, so `phys_alloc` gave it for `layout`.
        unsafe { self.phys_realloc(ptr, layout, new_size) }
    }

    /// `realloc` when the old or the new size is huge: keeps uncounted
    /// blocks out of the accounting, moves a counted block that grows huge
    /// inside an [uncounted](uncounted) scope into the registry, and
    /// otherwise defers to [`realloc_counted`](Self::realloc_counted).
    ///
    /// # Safety
    ///
    /// The caller upholds `GlobalAlloc::realloc`'s contract.
    #[cold]
    #[inline(never)]
    unsafe fn realloc_huge(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let old_size = layout.size();
        if old_size > MAX_LARGE_SIZE {
            if let Some(slot) = self.uncounted_slot_of(ptr) {
                // Park the slot while the block moves, so a concurrent free
                // of a counted block reusing the old address cannot match.
                self.uncounted_slots[slot].store(SLOT_CLAIMED, Relaxed);
                // SAFETY: caller upholds `GlobalAlloc::realloc`'s contract.
                let p = unsafe { self.phys_realloc(ptr, layout, new_size) };
                if p.is_null() {
                    self.uncounted_slots[slot].store(ptr.addr(), Relaxed);
                    return p;
                }
                bump(&self.reallocs);
                self.uncounted_bytes.fetch_sub(old_size, Relaxed);
                if new_size > MAX_LARGE_SIZE {
                    self.register_uncounted(slot, p, new_size);
                } else {
                    // `dealloc` only consults the registry for huge sizes.
                    self.free_uncounted_slot(slot);
                    self.count_granted(heap::charge(new_size, layout.align()));
                    if is_big(new_size) {
                        self.big_change(1, 0);
                    }
                }
                return p;
            }
        }
        if new_size > old_size && new_size > MAX_LARGE_SIZE && in_uncounted_scope() {
            if let Some(slot) = self.claim_uncounted_slot() {
                // SAFETY: caller upholds `GlobalAlloc::realloc`'s contract
                // (the old block may be a small heap block).
                let p = unsafe { self.raw_realloc(ptr, layout, new_size, self.is_owner()) };
                self.register_uncounted(slot, p, new_size);
                if !p.is_null() {
                    let old_charged = heap::charge(old_size, layout.align());
                    self.release(old_charged);
                    bump(&self.reallocs);
                    if old_size > MAX_LARGE_SIZE {
                        self.huge_change(0, old_charged);
                        self.release(HUGE_NODE);
                    }
                    if is_big(old_size) {
                        self.big_change(0, 1);
                    }
                }
                return p;
            }
        }
        if old_size <= MAX_LARGE_SIZE && !self.is_tracked() {
            // SAFETY: forwarded unchanged.
            return unsafe { self.realloc_into_huge(ptr, layout, new_size) };
        }
        if new_size > old_size && huge_map::serves(layout) && !self.is_tracked() {
            // SAFETY: forwarded unchanged; the block is a huge mapping.
            return unsafe { self.realloc_huge_grow(ptr, layout, new_size) };
        }
        // SAFETY: forwarded unchanged.
        unsafe { self.realloc_counted(ptr, layout, new_size, self.is_owner()) }
    }

    /// `zend_mm_realloc_huge` growing a counted huge block: the growth
    /// alone is checked against the limit (`zend_mm_check_limit(heap,
    /// new_size - old_size)`), then the block grows where it is if the
    /// pages after it are free (`zend_mm_chunk_extend`). Otherwise
    /// `zend_mm_realloc_slow` moves it, as
    /// [`realloc_into_huge`](Self::realloc_into_huge) does, with the limit
    /// checked for the whole new block while the old one still counts. So
    /// the size a refusal names follows the address layout, as php-src's
    /// does.
    ///
    /// # Safety
    ///
    /// The caller upholds `GlobalAlloc::realloc`'s contract; `ptr` is a
    /// counted huge block of a mapping of its own ([`huge_map::serves`]).
    #[cold]
    #[inline(never)]
    unsafe fn realloc_huge_grow(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let owner = self.is_owner();
        let old_charged = heap::charge(layout.size(), layout.align());
        let charged = heap::charge(new_size, layout.align());
        if charged <= old_charged {
            // SAFETY: forwarded unchanged.
            return unsafe { self.realloc_counted(ptr, layout, new_size, owner) };
        }
        let grow = charged - old_charged;
        let peak = self.peak.load(Relaxed);
        let forgiven = (
            self.forgiven.load(Relaxed),
            self.forgiven_huge.load(Relaxed),
        );
        match self.admit(grow, true, false, owner) {
            Admit::Counted => {}
            Admit::Refused => return ptr::null_mut(),
            Admit::Observed => {
                // SAFETY: caller upholds `GlobalAlloc::realloc`'s contract.
                return unsafe { self.realloc_observed(ptr, layout, new_size) };
            }
            // A huge growth in an uncounted scope whose registry was full
            // a moment ago: count it after all.
            Admit::Uncounted(slot) => {
                self.free_uncounted_slot(slot);
                self.count_granted(grow);
            }
        }
        // SAFETY: `ptr` is a live huge mapping of `layout.size()` bytes and
        // `new_size` is huge.
        if unsafe { huge_map::grow_in_place(ptr, layout.size(), new_size) } {
            bump(&self.reallocs);
            self.huge_realloc(old_charged, charged);
            return ptr;
        }
        // The growth was only checked (`zend_mm_check_limit` takes
        // nothing): give it back, the peak with it, and move the block.
        // A growth past the soft limit keeps its delayed error, but not
        // its pass on the hard limit: the move's whole block is checked
        // against that as `zend_mm_alloc_huge` checks it (under 11M,
        // php-src stops there with "Hard memory limit of 23068672 bytes
        // exhausted (tried to allocate 16781312 bytes)"). A move that is
        // made holds the growth, and takes its pass over.
        self.release(grow);
        self.peak.store(peak.max(self.raw_usage()), Relaxed);
        let passed = (
            self.forgiven.load(Relaxed).saturating_sub(forgiven.0),
            self.forgiven_huge.load(Relaxed).saturating_sub(forgiven.1),
        );
        if passed != (0, 0) {
            saturating_sub(&self.forgiven, passed.0);
            saturating_sub(&self.forgiven_huge, passed.1);
            self.update_thresholds();
        }
        // SAFETY: forwarded unchanged.
        let p = unsafe { self.realloc_into_huge(ptr, layout, new_size) };
        if !p.is_null() && passed != (0, 0) {
            self.forgiven.fetch_add(passed.0, Relaxed);
            self.forgiven_huge.fetch_add(passed.1, Relaxed);
            self.update_thresholds();
        }
        p
    }

    /// `realloc` of a counted small or large block to a huge size, or of a
    /// huge one that cannot grow where it is
    /// ([`realloc_huge_grow`](Self::realloc_huge_grow)).
    /// `zend_mm_realloc_heap` cannot grow a small or large block in place,
    /// so `zend_mm_realloc_slow` allocates the huge block, whose
    /// `zend_mm_alloc_huge` checks the limit for its whole page-aligned
    /// size (and reports that size) while the old block still holds its
    /// place in its chunk; then it copies, frees the old block and puts the
    /// peak back, so that only the new usage counts toward it. (The
    /// tracked allocator checks the growth alone, as
    /// [`realloc_counted`](Self::realloc_counted) does.)
    ///
    /// # Safety
    ///
    /// The caller upholds `GlobalAlloc::realloc`'s contract; the old size
    /// is at most [`MAX_LARGE_SIZE`] and `new_size` above it.
    #[cold]
    #[inline(never)]
    unsafe fn realloc_into_huge(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let owner = self.is_owner();
        let old_charged = heap::charge(layout.size(), layout.align());
        let charged = heap::charge(new_size, layout.align());
        let peak = self.peak.load(Relaxed);
        let restore_peak = || self.peak.store(peak.max(self.raw_usage()), Relaxed);
        match self.admit(charged, true, false, owner) {
            Admit::Counted => {}
            Admit::Refused => {
                restore_peak();
                return ptr::null_mut();
            }
            Admit::Observed => {
                // `realloc_observed` takes the growth alone as counted.
                self.release(old_charged);
                restore_peak();
                // SAFETY: caller upholds `GlobalAlloc::realloc`'s contract.
                return unsafe { self.realloc_observed(ptr, layout, new_size) };
            }
            // A huge block in an uncounted scope whose registry was full a
            // moment ago: count it after all.
            Admit::Uncounted(slot) => {
                self.free_uncounted_slot(slot);
                self.count_granted(charged);
            }
        }
        let p = if huge_map::serves(layout) {
            // A huge block whose pages after it are taken: moved, not
            // tried in place again.
            // SAFETY: caller upholds `GlobalAlloc::realloc`'s contract.
            unsafe { self.phys_move(ptr, layout, new_size) }
        } else {
            // SAFETY: caller upholds `GlobalAlloc::realloc`'s contract.
            unsafe { self.raw_realloc(ptr, layout, new_size, owner) }
        };
        if p.is_null() {
            self.release(charged);
        } else {
            bump(&self.reallocs);
            // The new block's `zend_mm_huge_list` node is taken before the
            // old block is freed.
            self.huge_realloc(old_charged, charged);
            self.release(old_charged);
        }
        restore_peak();
        p
    }

    /// `realloc` of a counted block.
    ///
    /// # Safety
    ///
    /// The caller upholds `GlobalAlloc::realloc`'s contract; `owner` is
    /// [`is_owner`](Self::is_owner).
    #[inline]
    unsafe fn realloc_counted(
        &self,
        ptr: *mut u8,
        layout: Layout,
        new_size: usize,
        owner: bool,
    ) -> *mut u8 {
        // What php-src's heap charges for each size: a resize within one
        // size class changes no count (`zend_mm_realloc_heap` keeps the
        // block), one across classes moves the count by the difference.
        let old_size = heap::charge(layout.size(), layout.align());
        let charged = heap::charge(new_size, layout.align());
        if charged > old_size {
            let grow = charged - old_size;
            let becomes_big = is_big(charged) && !is_big(old_size);
            match self.admit(grow, charged > MAX_LARGE_SIZE, becomes_big, owner) {
                Admit::Counted => {}
                Admit::Refused => return ptr::null_mut(),
                Admit::Observed => {
                    // SAFETY: caller upholds `GlobalAlloc::realloc`'s contract.
                    return unsafe { self.realloc_observed(ptr, layout, new_size) };
                }
                // Only a huge growth in an uncounted scope whose registry
                // was full a moment ago gets here: count it after all.
                Admit::Uncounted(slot) => {
                    self.free_uncounted_slot(slot);
                    self.count_granted(grow);
                }
            }
            // SAFETY: caller upholds `GlobalAlloc::realloc`'s contract.
            let p = unsafe { self.raw_realloc(ptr, layout, new_size, owner) };
            if p.is_null() {
                self.release(grow);
            } else {
                bump(&self.reallocs);
                self.huge_realloc(old_size, charged);
            }
            p
        } else {
            if charged < old_size && old_size <= heap::MAX_SMALL_SIZE {
                // A truncation to a smaller bin: `zend_mm_realloc_heap`
                // allocates the new block before it frees the old one, and
                // the peak keeps that moment (a larger bin, or a large or
                // huge block, puts the peak back).
                let both = self
                    .owned
                    .load(Relaxed)
                    .wrapping_add(self.shared.load(Relaxed))
                    .wrapping_add(charged);
                self.raise_peak(both, owner);
            }
            // SAFETY: caller upholds `GlobalAlloc::realloc`'s contract.
            let p = unsafe { self.raw_realloc(ptr, layout, new_size, owner) };
            if !p.is_null() {
                self.release(old_size - charged);
                bump(&self.reallocs);
                self.huge_realloc(old_size, charged);
            }
            // zend_test's `observe_realloc` prints every `erealloc`, the
            // ones that shrink a block or keep it in its bin too. (The
            // observed thread is never the owner: `observe` parks it.)
            if !owner && self.observing.load(Relaxed) != 0 {
                self.notify(HeapEvent::Realloc {
                    size: new_size,
                    old: ptr.addr(),
                    new: p.addr(),
                });
            }
            p
        }
    }

    /// Huge- and big-block bookkeeping after a counted realloc from a block
    /// charged `old_size` bytes to one charged `new_size` bytes (see
    /// [`heap::charge`]).
    #[inline]
    fn huge_realloc(&self, old_size: usize, new_size: usize) {
        let old_huge = old_size > MAX_LARGE_SIZE;
        let new_huge = new_size > MAX_LARGE_SIZE;
        if old_huge || new_huge {
            self.huge_change(
                if new_huge { new_size } else { 0 },
                if old_huge { old_size } else { 0 },
            );
            // A block that becomes huge gets its node, one that stops being
            // huge loses it (`zend_mm_realloc_slow` allocates the new block
            // and frees the old); a huge block resized in place, or moved,
            // keeps one.
            if new_huge && !old_huge {
                self.count_granted(HUGE_NODE);
            } else if old_huge && !new_huge {
                self.release(HUGE_NODE);
            }
        }
        let (old_big, new_big) = (is_big(old_size), is_big(new_size));
        if old_big != new_big {
            self.big_change(usize::from(new_big), usize::from(old_big));
        }
    }

    /// `alloc`/`alloc_zeroed` of an [uncounted](uncounted) block whose
    /// registry `slot` [`admit`](Self::admit) reserved.
    ///
    /// # Safety
    ///
    /// The caller upholds `GlobalAlloc::alloc`'s contract for `layout`.
    #[cold]
    #[inline(never)]
    unsafe fn alloc_uncounted(&self, layout: Layout, slot: usize, zeroed: bool) -> *mut u8 {
        // SAFETY: caller upholds `GlobalAlloc::alloc`'s contract.
        let p = unsafe {
            if zeroed {
                self.phys_alloc_zeroed(layout)
            } else {
                self.phys_alloc(layout)
            }
        };
        self.register_uncounted(slot, p, layout.size());
        if !p.is_null() {
            bump(&self.allocs);
        }
        p
    }
}

impl<A: GlobalAlloc> CountingAlloc<A> {
    /// `alloc`/`alloc_zeroed` of a counted block that is reported to the
    /// [observer](Self::set_observer) (`observe_malloc`).
    ///
    /// # Safety
    ///
    /// The caller upholds `GlobalAlloc::alloc`'s contract for `layout`.
    #[cold]
    #[inline(never)]
    unsafe fn alloc_observed(&self, layout: Layout, zeroed: bool) -> *mut u8 {
        let owner = self.is_owner();
        // SAFETY: caller upholds `GlobalAlloc::alloc`'s contract.
        let p = unsafe {
            if zeroed {
                self.raw_alloc_zeroed(layout, owner)
            } else {
                self.raw_alloc(layout, owner)
            }
        };
        let charged = heap::charge(layout.size(), layout.align());
        if p.is_null() {
            self.release(charged);
        } else {
            bump(&self.allocs);
            if layout.size() > MAX_LARGE_SIZE {
                self.huge_change(charged, 0);
                self.count_granted(HUGE_NODE);
            }
        }
        self.notify(HeapEvent::Alloc {
            size: layout.size(),
            addr: p.addr(),
        });
        p
    }

    /// The growing half of [`realloc_counted`](Self::realloc_counted) once
    /// the growth was admitted and is to be reported (`observe_realloc`).
    ///
    /// # Safety
    ///
    /// The caller upholds `GlobalAlloc::realloc`'s contract.
    #[cold]
    #[inline(never)]
    unsafe fn realloc_observed(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let old_size = layout.size();
        // SAFETY: caller upholds `GlobalAlloc::realloc`'s contract.
        let p = unsafe { self.raw_realloc(ptr, layout, new_size, self.is_owner()) };
        let (old_charged, charged) = (
            heap::charge(old_size, layout.align()),
            heap::charge(new_size, layout.align()),
        );
        if p.is_null() {
            self.release(charged - old_charged);
        } else {
            bump(&self.reallocs);
            self.huge_realloc(old_charged, charged);
        }
        self.notify(HeapEvent::Realloc {
            size: new_size,
            old: ptr.addr(),
            new: p.addr(),
        });
        p
    }

    // ---- request end and heap collection ----------------------------------

    /// Request shutdown: lift the limit, clear any violation, reset baseline
    /// and peak, and give the heap up if [`request_start`](Self::request_start)
    /// took it (a thread that bound itself with
    /// [`bind_to_current_thread`](Self::bind_to_current_thread) keeps it, so
    /// its teardown frees stay on the owner path).
    ///
    /// A thread that `request_start` bound (a SAPI whose requests move
    /// between threads) first [collects](Self::collect_heap) the heap: `zend_mm`
    /// resets its whole heap at the end of every request
    /// (`zend_mm_shutdown`), which Rust's object lifetimes do not allow,
    /// so a long-running SAPI gives back at least the runs and chunks its
    /// request freed. php-cli, bound explicitly and ending with its one
    /// request, skips that.
    pub fn request_end(&self) {
        self.forgiven.store(0, Relaxed);
        self.forgiven_huge.store(0, Relaxed);
        self.forgiven_big.store(0, Relaxed);
        self.force_limit(None);
        self.clear();
        self.baseline.store(0, Relaxed);
        self.huge_base.store(0, Relaxed);
        self.big_base.store(0, Relaxed);
        self.reset_peak();
        self.update_thresholds();
        // Also while observed (ownership parked, see `observe`): the
        // give-back is cancelled so the heap is free for the next request.
        if self.request_bound.load(Relaxed) {
            if self.is_owner() {
                // SAFETY: the calling thread owns the heap, whose chunks
                // all come from `inner`.
                unsafe { self.heap.gc(&self.inner) };
            }
            self.unbind_current_thread();
        }
    }

    /// The end of a request, after its teardown, for a thread that keeps its
    /// heap across requests (an [attached](crate::attach_thread) PHP
    /// thread): the heap starts anew
    /// ([`request_ends`](heap::Heap::request_ends)), and its empty chunks go
    /// back when the thread holds much more than its requests usually take. A
    /// request that freed large blocks it had `for_once`
    /// ([`crate::note_large_freed`]) doesn't count for what they take.
    /// Whether that was so: the caller then has the inner allocator give
    /// back what it holds for the larger blocks.
    pub fn collect_at_request_end(&self, for_once: bool) -> bool {
        if !self.is_owner() {
            return false;
        }
        let outgrown = self.outgrown();
        // SAFETY: the calling thread owns the heap, whose chunks all come
        // from `inner`.
        unsafe {
            if outgrown {
                self.heap.request_ends();
                self.heap.gc(&self.inner);
            } else {
                self.heap.gc_at_request_end(&self.inner, for_once);
            }
        }
        outgrown
    }

    /// Gives back what the thread's heap holds beyond what is in use, once the
    /// thread has loaded what its requests need ([`crate::note_loading`]).
    /// After the [end of the request](Self::collect_at_request_end).
    pub(crate) fn settle_requests(&self) {
        if self.is_owner() {
            self.give_back();
        }
    }

    /// [`Heap::blocks_in_use`] of the thread's heap at the request's end.
    #[cfg(debug_assertions)]
    pub(crate) fn blocks_in_use(&self, f: impl FnMut(*const u8, usize)) {
        if self.is_owner() {
            // SAFETY: the calling thread owns the heap, whose remote lists
            // the end of the request took.
            unsafe { self.heap.blocks_in_use(f) };
        }
    }

    /// Small blocks in use in the thread's heap.
    pub(crate) fn small_blocks(&self) -> usize {
        self.heap.live_blocks()
    }

    /// Takes over the small blocks in use of `from`, the calling thread's
    /// other allocator, with the chunks they are in: they are this one's from
    /// here on, in its counts too. Returns their bytes. Between two requests
    /// only.
    pub(crate) fn adopt_blocks(&self, from: &Self) -> usize {
        debug_assert!(self.is_owner() && from.is_owner());
        // SAFETY: the calling thread owns both. (Any mimalloc heap frees the
        // chunks of another.)
        let bytes = unsafe { self.heap.adopt(&from.heap) };
        let owned = from.owned.load(Relaxed).wrapping_sub(bytes);
        from.owned.store(owned, Relaxed);
        let owned = self.owned.load(Relaxed).wrapping_add(bytes);
        self.owned.store(owned, Relaxed);
        bytes
    }

    /// Gives back what the thread's kept heap holds beyond what is in use,
    /// after scripts were `loaded`, or if that is much more than after the last
    /// collection; whether it was.
    pub(crate) fn settle(&self, loaded: bool) -> bool {
        // SAFETY: the calling thread owns the heap.
        let settles = self.is_owner() && (loaded || unsafe { self.heap.has_loosened() });
        if settles {
            self.give_back();
        }
        settles
    }

    /// Gives back what is free in the thread's heap.
    pub(crate) fn give_back(&self) {
        debug_assert!(self.is_owner());
        // SAFETY: the calling thread owns the heap, whose chunks all come
        // from `inner`.
        unsafe {
            self.heap.gc(&self.inner);
            self.heap.trim();
        }
    }

    /// Whether some request since the last time took over
    /// [`REQUEST_SLACK`] more than requests usually do. Asked once at each
    /// request's end. Where all are large, all of it is kept for the next;
    /// what one took among small ones is not, as `zend_mm_shutdown` keeps
    /// the average number of chunks.
    fn outgrown(&self) -> bool {
        let took = self.top.swap(0, Relaxed).saturating_sub(self.raw_usage());
        let held = self.held.load(Relaxed).max(took);
        let usual = usize::midpoint(self.usual.load(Relaxed), took);
        self.usual.store(usual, Relaxed);
        let outgrown = held > usual.saturating_add(REQUEST_SLACK);
        self.held.store(if outgrown { 0 } else { held }, Relaxed);
        outgrown
    }

    /// `gc_mem_caches()` (`zend_mm_gc`): [collects](Self::collect_heap) the
    /// request thread's heap and returns the bytes of the runs given back,
    /// like `zend_mm_gc`. Usage figures do not change (they count live
    /// bytes, which collecting leaves alone), so neither do the limits.
    /// Reported to the [observer](Self::set_observer).
    pub fn gc_mem_caches(&self) -> usize {
        let freed = self.collect_heap();
        if self.is_observing() {
            self.notify(HeapEvent::Gc { freed });
        }
        freed
    }

    /// `zend_mm_gc` on the request thread's heap: runs whose every block is
    /// free leave the free lists and give their pages back to their chunk
    /// (any bin reuses them), and chunks left without a used page go back
    /// to the inner allocator, except the first. Returns the bytes of the
    /// runs given back. Blocks freed by other threads are collected too.
    ///
    /// The owner collects. A thread that does not own the heap collects it
    /// only while nobody does, taking it for the duration: the
    /// [observed](Self::observe) thread (its ownership is parked), or a
    /// SAPI's request thread after its request's teardown (`request_end`
    /// has given the heap up; collecting then also takes the blocks the
    /// teardown freed). While another thread owns the heap nothing happens
    /// and 0 is returned; a thread that binds during the collection runs
    /// on the inner allocator until it binds again, as when the heap is
    /// owned.
    pub fn collect_heap(&self) -> usize {
        match self.bind() {
            // SAFETY: the calling thread owns the heap, whose chunks all
            // come from `inner`.
            Bind::Owner => unsafe { self.heap.gc(&self.inner) },
            Bind::Taken => {
                // SAFETY: as above, for the duration of the collection.
                let freed = unsafe { self.heap.gc(&self.inner) };
                // Release: the next owner sees the lists as they are now.
                let _ = self
                    .owner
                    .compare_exchange(thread_token(), 0, Release, Relaxed);
                freed
            }
            Bind::Foreign => 0,
        }
    }

    // ---- the entry points' fast and general paths -----------------------

    /// `alloc`/`alloc_zeroed` when nothing is special: the owner thread
    /// asks for a small block, the bin's free list is not empty and the
    /// allocation stays under the soft threshold (`zend_mm_alloc_small`'s
    /// fast half plus the accounting). Returns null otherwise, with
    /// nothing changed, and [`alloc_general`](Self::alloc_general) takes
    /// over. Straight-line code without calls; see the type's docs.
    ///
    /// # Safety
    ///
    /// The caller upholds `GlobalAlloc::alloc`'s contract for `layout`.
    #[inline]
    unsafe fn alloc_fast(&self, layout: Layout, zeroed: bool) -> *mut u8 {
        // SAFETY: forwarded contract.
        unsafe { self.alloc_fast_as::<true>(layout, zeroed) }
    }

    /// `alloc`/`alloc_zeroed` of the thread that owns this allocator, as
    /// `ThreadAlloc` knows from its one TLS load (`threads.rs`, `OWNED`):
    /// `_emalloc` on `AG(mm_heap)`, the fast path without the owner test,
    /// else the general one (a tail call).
    ///
    /// # Safety
    ///
    /// The caller upholds `GlobalAlloc::alloc`'s contract, and the calling
    /// thread owns this allocator ([`is_owner`](Self::is_owner)).
    #[inline(always)]
    #[allow(clippy::inline_always)] // the hot half of every allocation
    pub(crate) unsafe fn alloc_owned(&self, layout: Layout, zeroed: bool) -> *mut u8 {
        // SAFETY: forwarded contract; the thread owns the allocator.
        let p = unsafe { self.alloc_fast_as::<false>(layout, zeroed) };
        if p.is_null() {
            // SAFETY: as above.
            return unsafe { self.alloc_general(layout, zeroed) };
        }
        p
    }

    /// `realloc` of a small heap block by the thread that owns this
    /// allocator, to a size a bin serves (`zend_mm_realloc_heap` of a small
    /// block): the same block when the bin stays, otherwise the new bin's
    /// free head ([`alloc_fast_as`](Self::alloc_fast_as)), the bytes
    /// copied and the old block pushed on its list
    /// ([`free_small_owned`](Self::free_small_owned)). Null, nothing
    /// changed, when the new size is not small or the fast allocation
    /// declines (an empty list, the soft threshold): the general path takes
    /// over. A string grown by appends came through three layers of
    /// accounting here (~200 instructions a call more than C's).
    ///
    /// The peak is C's: a block moving to a larger bin ("small extension")
    /// leaves it where it was or at the new usage (`ZEND_MM_STAT`'s
    /// `heap->peak = MAX(orig_peak, heap->size)`), not at the moment both
    /// blocks were live; one moving to a smaller bin ("truncation") keeps
    /// the peak that allocating the new block before freeing the old reached.
    ///
    /// # Safety
    ///
    /// The calling thread owns this allocator; `ptr` is a live small block
    /// of its heap allocated with a layout of size `old_size` whose
    /// [`heap::small_layout_info`] is `info`; `new_layout` has a non-zero
    /// size and that layout's alignment.
    #[inline(always)]
    #[allow(clippy::inline_always)] // the body of `ThreadAlloc::realloc`'s fast path
    pub(crate) unsafe fn realloc_small_owned(
        &self,
        ptr: *mut u8,
        info: u32,
        old_size: usize,
        new_layout: Layout,
    ) -> *mut u8 {
        let Some(new_info) = heap::small_layout_info(new_layout) else {
            return ptr::null_mut();
        };
        let (bin, new_bin) = (heap::size_info_bin(info), heap::size_info_bin(new_info));
        if new_bin == bin {
            bump(&self.reallocs);
            return ptr;
        }
        let orig_peak = self.peak.load(Relaxed);
        // SAFETY: forwarded contract; the calling thread owns the allocator.
        let q = unsafe { self.alloc_fast_as::<false>(new_layout, false) };
        if q.is_null() {
            return q;
        }
        // SAFETY: two live, distinct blocks, each holding the bytes copied;
        // then `ptr` (a small block of this heap whose bin `info` gives)
        // goes back to its list.
        unsafe {
            ptr::copy_nonoverlapping(ptr, q, old_size.min(new_layout.size()));
            self.free_small_owned(ptr, info);
        }
        if new_bin > bin {
            let now = self
                .owned
                .load(Relaxed)
                .wrapping_add(self.shared.load(Relaxed));
            self.peak.store(orig_peak.max(now), Relaxed);
        }
        bump(&self.reallocs);
        q
    }

    /// [`alloc_fast`](Self::alloc_fast), the owner test made only when
    /// `CHECK_OWNER` (`ThreadAlloc` knows the owner from its `OWNED`
    /// thread-local: [`alloc_owned`](Self::alloc_owned)).
    ///
    /// `zend_mm_alloc_small` with `ZEND_MM_STAT`: the bin and its element
    /// size from one table load (`ZEND_MM_SMALL_SIZE_TO_BIN`,
    /// `bin_data_size[]`), `heap->size` and `heap->peak` raised, the head
    /// of the bin's free list popped. Before anything is written, the new
    /// size is tested against the soft threshold (the `memory_limit`
    /// accounting C does only when it maps a chunk, see the type's docs);
    /// past it, or with an empty list, nothing has changed and null sends
    /// the caller to the general path. No call counter.
    #[inline(always)]
    #[allow(clippy::inline_always)] // the body of both fast paths
    unsafe fn alloc_fast_as<const CHECK_OWNER: bool>(
        &self,
        layout: Layout,
        zeroed: bool,
    ) -> *mut u8 {
        // The bin and the charge in one load.
        let Some(info) = heap::small_layout_info(layout) else {
            return ptr::null_mut();
        };
        if CHECK_OWNER && !self.is_owner() {
            return ptr::null_mut();
        }
        // SAFETY: `size_info_bin` of a `SIZE_INFO` entry is below `BINS`.
        let head = unsafe { self.heap.free_head(heap::size_info_bin(info)) };
        let p = head.load(Relaxed);
        if p.is_null() {
            heap::cold_path();
            return p;
        }
        let owned = self
            .owned
            .load(Relaxed)
            .wrapping_add(heap::size_info_charge(info));
        let new = owned.wrapping_add(self.shared.load(Relaxed));
        if new > self.soft_raw.load(Relaxed) {
            // Over the soft threshold: the general path decides (and pops
            // this block itself).
            heap::cold_path();
            return ptr::null_mut();
        }
        // SAFETY: `p` heads the bin's free list, which only the owner (the
        // calling thread: tested above, or guaranteed by `alloc_owned`'s
        // caller) touches: a free block holding the next link
        // (`zend_mm_get_next_free_slot`).
        let next = unsafe { heap::read_next(p) };
        head.store(next, Relaxed);
        heap::prefetch(next);
        // SAFETY: the owner's heap and a bin below `BINS`, as above.
        unsafe { self.heap.count_live(heap::size_info_bin(info)) };
        self.owned.store(owned, Relaxed);
        if new > self.peak.load(Relaxed) {
            self.peak.store(new, Relaxed);
        }
        if zeroed {
            // SAFETY: the block holds at least `layout.size()` bytes (its
            // bin's size) and is ours alone.
            unsafe { ptr::write_bytes(p, 0, layout.size()) };
        }
        p
    }

    /// `alloc`/`alloc_zeroed` in full: limits, huge and uncounted blocks,
    /// other threads, the observer, large blocks from `inner`, and small
    /// blocks whose bin needs a new run.
    ///
    /// # Safety
    ///
    /// The caller upholds `GlobalAlloc::alloc`'s contract for `layout`.
    #[cold]
    #[inline(never)]
    unsafe fn alloc_general(&self, layout: Layout, zeroed: bool) -> *mut u8 {
        let size = heap::charge(layout.size(), layout.align());
        let huge = size > MAX_LARGE_SIZE;
        let big = is_big(size);
        let owner = self.is_owner();
        match self.admit(size, huge, big, owner) {
            Admit::Counted => {}
            Admit::Refused => return ptr::null_mut(),
            // SAFETY: caller upholds `GlobalAlloc::alloc`'s contract.
            Admit::Uncounted(slot) => return unsafe { self.alloc_uncounted(layout, slot, zeroed) },
            // SAFETY: caller upholds `GlobalAlloc::alloc`'s contract.
            Admit::Observed => return unsafe { self.alloc_observed(layout, zeroed) },
        }
        // SAFETY: caller upholds `GlobalAlloc::alloc`'s contract for `layout`.
        let p = unsafe {
            if zeroed {
                self.raw_alloc_zeroed(layout, owner)
            } else {
                self.raw_alloc(layout, owner)
            }
        };
        if p.is_null() {
            self.release(size);
        } else {
            bump(&self.allocs);
            if huge {
                self.huge_change(size, 0);
                // Admitted on its pages alone, as `zend_mm_check_limit()`
                // checks them; the node follows.
                self.count_granted(HUGE_NODE);
            }
            if big {
                self.big_change(1, 0);
            }
        }
        p
    }

    /// `dealloc` in full, for everything the fast path in `dealloc` does
    /// not cover: blocks of `inner`, other threads (and the observed one),
    /// huge and uncounted blocks.
    ///
    /// # Safety
    ///
    /// The caller upholds `GlobalAlloc::dealloc`'s contract.
    #[cold]
    #[inline(never)]
    pub(crate) unsafe fn dealloc_general(&self, ptr: *mut u8, layout: Layout) {
        // Uncounted blocks are registered with their exact size, counted
        // ones are charged their size class.
        let raw = layout.size();
        let size = heap::charge(raw, layout.align());
        let owner = self.is_owner();
        // Unregister before the block can be reused by another thread.
        let uncounted = raw > MAX_LARGE_SIZE && self.forget_uncounted(ptr, raw);
        // SAFETY: caller guarantees `ptr` was allocated by this allocator
        // with `layout`.
        unsafe { self.raw_dealloc(ptr, layout, owner) };
        if !uncounted {
            // A huge block's node goes with it.
            let live = if size > MAX_LARGE_SIZE {
                size + HUGE_NODE
            } else {
                size
            };
            if owner {
                self.owned
                    .store(self.owned.load(Relaxed).wrapping_sub(live), Relaxed);
            } else {
                self.release_foreign(ptr, live);
            }
            if size > MAX_LARGE_SIZE {
                self.huge_change(0, size);
            }
            if is_big(size) {
                self.big_change(0, 1);
            }
        }
        bump(&self.frees);
    }
}

impl<A> fmt::Debug for CountingAlloc<A> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CountingAlloc")
            .field("stats", &self.stats())
            .field("usage", &self.usage())
            .field("limit", &self.limit())
            .field("pending", &self.check())
            .finish_non_exhaustive()
    }
}

// SAFETY: every method serves the request from the heap or forwards it to
// `inner` (the block layer above, `raw_*`), or returns null (a permitted
// "allocation failed" result). Heap blocks are distinct elements of runs
// inside chunks that are live `inner` blocks, sized and aligned for their
// layout by `heap::small_bin`; a block is only reused after it was freed.
// Each free or resize goes to the allocator that served the block, told
// apart by the chunk map. The counters never affect the memory handed out.
unsafe impl<A: GlobalAlloc> GlobalAlloc for CountingAlloc<A> {
    #[inline]
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: caller upholds `GlobalAlloc::alloc`'s contract.
        let p = unsafe { self.alloc_fast(layout, false) };
        if p.is_null() {
            // SAFETY: as above.
            return unsafe { self.alloc_general(layout, false) };
        }
        p
    }

    #[inline]
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: caller upholds `GlobalAlloc::alloc_zeroed`'s contract.
        let p = unsafe { self.alloc_fast(layout, true) };
        if p.is_null() {
            // SAFETY: as above.
            return unsafe { self.alloc_general(layout, true) };
        }
        p
    }

    #[inline]
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // Fast path: a small heap block freed by the owner (`_efree`:
        // `zend_mm_free_small` plus accounting), without calls. Using Rust's
        // `layout` avoids loading `chunk->map[page]` and `BIN_SIZE[bin]` and
        // constant-folds `(bin, charge)` for fixed-size types like `ArrBox`.
        if let Some(info) = heap::small_layout_info(layout) {
            if heap::is_heap_block(ptr) && self.is_owner() {
                // SAFETY: `ptr` lies in a heap chunk, so it is a small block of
                // this allocator's heap whose bin is a pure function of `layout`;
                // the calling thread owns the heap.
                unsafe { self.free_small_owned(ptr, info) };
                return;
            }
        }
        heap::cold_path();
        // SAFETY: caller upholds `GlobalAlloc::dealloc`'s contract.
        unsafe { self.dealloc_general(ptr, layout) }
    }

    #[inline]
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if layout.size().max(new_size) > MAX_LARGE_SIZE {
            // SAFETY: caller upholds `GlobalAlloc::realloc`'s contract.
            return unsafe { self.realloc_huge(ptr, layout, new_size) };
        }
        // SAFETY: caller upholds `GlobalAlloc::realloc`'s contract.
        unsafe { self.realloc_counted(ptr, layout, new_size, self.is_owner()) }
    }
}

// SAFETY: forwards to the `GlobalAlloc` impl of `CountingAlloc<A>` above.
// This impl lets `#[global_allocator]` name a `&'static` to a shared
// instance such as `crate::GLOBAL`.
unsafe impl<A: GlobalAlloc> GlobalAlloc for &CountingAlloc<A> {
    #[inline]
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: same contract, forwarded.
        unsafe { (**self).alloc(layout) }
    }

    #[inline]
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: same contract, forwarded.
        unsafe { (**self).alloc_zeroed(layout) }
    }

    #[inline]
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: same contract, forwarded.
        unsafe { (**self).dealloc(ptr, layout) }
    }

    #[inline]
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: same contract, forwarded.
        unsafe { (**self).realloc(ptr, layout, new_size) }
    }
}
