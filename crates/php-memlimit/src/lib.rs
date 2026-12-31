// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! PHP `memory_limit` accounting for phprust.
//!
//! [`CountingAlloc`] wraps a [`GlobalAlloc`](std::alloc::GlobalAlloc) and
//! keeps live/peak byte counters, each block charged its php-src size
//! class ([`zend_size`]: bin, pages or page-rounded huge block); [`GLOBAL`] is the process-wide instance,
//! and a threaded SAPI gives each PHP thread one of its own
//! ([`attach_thread`]). [`install_global_allocator!`] installs
//! [`ThreadAlloc`], which serves each thread from its instance. The free
//! functions in this crate operate on the calling thread's ([`current`]).
//!
//! The model mirrors `Zend/zend_alloc.c`'s delayed OOM handling:
//!
//! * an allocation that crosses the soft limit still succeeds but records an
//!   [`OverLimit`]; the VM polls [`is_pending`] at safe points and raises
//!   `Fatal error: Allowed memory size of N bytes exhausted (tried to
//!   allocate M bytes)` with the record obtained from [`take`]; recording
//!   stays suspended until [`clear`] at request shutdown;
//! * builtins about to allocate a known large amount call [`try_reserve`]
//!   first (PHP's fallible allocations + `RETURN_OOM()`), or wrap Rust's
//!   `try_reserve` APIs in [`fallible`];
//! * huge allocations made inside [`uncounted`] (an extension's library
//!   allocating through its own `malloc`, like libgmp under `ext/gmp`) are
//!   left out of usage and both limits for their whole lifetime;
//! * an allocation that crosses the hard ceiling (2× the limit by default)
//!   calls the [hard-limit handler](set_hard_limit_handler) or fails, which
//!   aborts the process — the backstop against runaway memory use;
//! * a [heap observer](set_heap_observer) can be told about each
//!   allocation and free of the request thread while
//!   [observing](observe_heap) is on (`ext/zend_test`'s custom `ZendMM`
//!   handlers); while it is off the fast paths do no extra work.
//!
//! The memory itself comes from a port of `zend_mm`'s heap for the request
//! thread (the thread [bound](bind_to_current_thread) by [`request_start`]:
//! size bins and large blocks carved out of 2 MiB chunks, unlocked free
//! lists, empty runs and chunks given back by [`gc_mem_caches`],
//! [`collect_heap`] and the end of a request-bound thread's request), from a
//! mapping of its own for a huge block, and from [`MiMalloc`] for other
//! threads; see [`CountingAlloc`].
//!
//! See `INTEGRATION.md` in this crate for how the VM and bindings use it.

#![feature(cfg_sanitize)]

mod counting;
mod heap;
mod huge_map;
mod huge_pages;
mod kept;
mod limit;
#[cfg(all(debug_assertions, target_os = "linux"))]
mod of_scripts;
#[cfg(all(debug_assertions, target_os = "linux"))]
mod sealed;
mod threads;

#[cfg(debug_assertions)]
pub use kept::tell_left_of_requests;
pub use kept::{
    as_request, cached, in_kept, is_of_requests, kept, kept_compile, kept_restart, kept_usage,
    lasting, left_of_scripts, with_script,
};
#[cfg(not(target_arch = "wasm32"))]
pub use mimalloc::MiMalloc;
#[cfg(debug_assertions)]
pub use threads::poison_freed;
pub use threads::{attach_thread, current, Attached, MiHeap, ThreadAlloc, MAX_THREADS};

pub use counting::{
    counted, fallible, uncounted, CountingAlloc, HardLimitHandler, HeapEvent, HeapObserver,
    PendingHook, Stats,
};
pub use heap::{zend_size, MAX_SMALL_ALIGN, MAX_SMALL_SIZE};
pub use limit::{
    clamp_to_max_warning, hard_limit_for, limit_from_ini, round_to_chunks, scale_by_percent,
    HardLimitExceeded, HardLimitPercentError, MemoryLimitIni, OverLimit, SetLimitError, CHUNK_SIZE,
    DEFAULT_LIMIT, LIMIT_MAX, PHP_BASELINE,
};

/// The process-wide accounting allocator: the request thread's small-block
/// heap, over mimalloc's main heap ([`MiHeap::main`]) for everything else.
/// Every thread uses it except the PHP threads a threaded SAPI
/// [attaches](attach_thread), which get one of their own (`threads.rs`).
///
/// It only sees allocations once installed with
/// [`install_global_allocator!`]; until then usage reads as
/// [`PHP_BASELINE`] and only [`try_reserve`] enforces the limit.
pub static GLOBAL: CountingAlloc<MiHeap> = CountingAlloc::new(MiHeap::main());

/// Declares [`ThreadAlloc`] (each thread's allocator: [`GLOBAL`] unless the
/// thread is [attached](attach_thread)) as the program's
/// `#[global_allocator]`. Invoke once, at item level, in the binary crate
/// (`php-cli`'s `main.rs`).
#[macro_export]
macro_rules! install_global_allocator {
    () => {
        #[global_allocator]
        static PHP_MEMLIMIT_GLOBAL_ALLOCATOR: $crate::ThreadAlloc = $crate::ThreadAlloc;
    };
}

/// `memory_get_usage(false)` on the calling thread's allocator ([`current`]).
pub fn usage() -> usize {
    current().usage()
}

/// `memory_get_usage(true)` on the calling thread's allocator ([`current`]).
pub fn real_usage() -> usize {
    current().real_usage()
}

/// [`CountingAlloc::uncounted_bytes`] on the calling thread's allocator ([`current`]).
pub fn uncounted_bytes() -> usize {
    current().uncounted_bytes()
}

/// `memory_get_usage($real_usage)` on the calling thread's allocator ([`current`]).
pub fn memory_get_usage(real_usage: bool) -> usize {
    current().memory_usage(real_usage)
}

/// [`CountingAlloc::set_tracked`] on the calling thread's allocator ([`current`]).
pub fn set_tracked(tracked: bool) {
    threads::all().for_each(|a| a.set_tracked(tracked));
}

/// Zend's allocator selection from the environment (`zend_mm_init` /
/// `alloc_globals_ctor`): tracked mode when `USE_ZEND_ALLOC` parses (like
/// `ZEND_ATOL`) to 0 and `USE_TRACKED_ALLOC` to non-zero.
pub fn tracked_from_env(use_zend_alloc: Option<&[u8]>, use_tracked_alloc: Option<&[u8]>) -> bool {
    use_zend_alloc.is_some_and(|v| php_support::atol(v) == 0)
        && use_tracked_alloc.is_some_and(|v| php_support::atol(v) != 0)
}

/// [`CountingAlloc::transient`] on the calling thread's allocator ([`current`]).
#[inline]
#[must_use]
pub fn transient(layout: std::alloc::Layout) -> bool {
    current().transient(layout)
}

/// `memory_get_peak_usage(false)` on the calling thread's allocator ([`current`]).
pub fn peak() -> usize {
    current().peak()
}

/// `memory_get_peak_usage($real_usage)` on the calling thread's allocator ([`current`]).
pub fn memory_get_peak_usage(real_usage: bool) -> usize {
    current().peak_usage(real_usage)
}

/// [`CountingAlloc::scratch`] on the calling thread's allocator ([`current`]).
pub fn scratch<R>(f: impl FnOnce() -> R) -> R {
    current().scratch(f)
}

/// `memory_reset_peak_usage()` on the calling thread's allocator ([`current`]).
pub fn reset_peak() {
    current().reset_peak();
}

/// [`CountingAlloc::gc_mem_caches`] on the calling thread's allocator ([`current`]) (`gc_mem_caches()`:
/// `zend_mm_gc`, the bytes of the heap's empty runs given back).
pub fn gc_mem_caches() -> usize {
    current().gc_mem_caches()
}

/// [`CountingAlloc::collect_heap`] on the calling thread's allocator ([`current`]): `zend_mm_gc` without the
/// observer report. [`request_end`] runs it for a thread that
/// [`request_start`] bound; a long-running SAPI that tears its `Vm` down
/// after `request_end` can call it again afterwards, so that the blocks the
/// teardown freed are collected too.
pub fn collect_heap() -> usize {
    current().collect_heap()
}

/// [`CountingAlloc::set_observer`] on the calling thread's allocator ([`current`]).
pub fn set_heap_observer(observer: HeapObserver) -> bool {
    threads::all().fold(false, |set, a| a.set_observer(observer) | set)
}

/// [`CountingAlloc::observe`] on the calling thread's allocator ([`current`]).
pub fn observe_heap(on: bool) {
    current().observe(on);
}

/// [`CountingAlloc::is_observing`] on the calling thread's allocator ([`current`]).
pub fn is_observing_heap() -> bool {
    current().is_observing()
}

/// [`CountingAlloc::bind_to_current_thread`] on the calling thread's allocator ([`current`]):
/// [`request_start`] binds the request thread for the request; a SAPI
/// that runs its requests on one thread (php-cli) calls this earlier, on
/// that thread (e.g. before module startup), so that startup allocations
/// use the heap too and the binding outlives [`request_end`] (the teardown
/// stays on the owner path). `false` while another thread owns it.
pub fn bind_to_current_thread() -> bool {
    current().bind_to_current_thread()
}

/// [`CountingAlloc::unbind_current_thread`] on the calling thread's allocator ([`current`]) ([`request_end`]
/// does it for a thread that [`request_start`] bound; an explicitly bound
/// thread calls it when it is done with the heap).
pub fn unbind_current_thread() {
    current().unbind_current_thread();
}

/// [`CountingAlloc::set_baseline`] on the calling thread's allocator ([`current`]).
pub fn set_baseline() {
    current().set_baseline();
}

/// [`CountingAlloc::persistent`] on the calling thread's allocator ([`current`]): runs `f` with the bytes it
/// allocates or frees (net) left out of `memory_get_usage()`, like
/// php-src's persistent (`pemalloc`) tables. Wrap only the buffer
/// operation (a `Vec`'s growth or release) in it.
pub fn persistent<R>(f: impl FnOnce() -> R) -> R {
    current().persistent(f)
}

/// The current soft limit of the calling thread's allocator (`None` =
/// unlimited).
pub fn limit() -> Option<usize> {
    current().limit()
}

/// [`CountingAlloc::set_limit`] on the calling thread's allocator ([`current`]).
pub fn set_limit(limit: Option<usize>) -> Result<(), SetLimitError> {
    current().set_limit(limit)
}

/// [`CountingAlloc::hard_limit`] on the calling thread's allocator ([`current`]).
pub fn hard_limit() -> Option<usize> {
    current().hard_limit()
}

/// [`CountingAlloc::set_hard_limit_percent`] on the calling thread's allocator ([`current`]).
pub fn set_hard_limit_percent(percent: i64) -> Result<(), HardLimitPercentError> {
    current().set_hard_limit_percent(percent)
}

/// [`CountingAlloc::apply_memory_limit_ini`] on the calling thread's allocator ([`current`]).
pub fn apply_memory_limit_ini(
    value: u64,
    max_memory_limit: u64,
) -> Result<MemoryLimitIni, SetLimitError> {
    current().apply_memory_limit_ini(value, max_memory_limit)
}

/// [`CountingAlloc::check`] on the calling thread's allocator ([`current`]).
#[inline]
pub fn check() -> Option<OverLimit> {
    current().check()
}

/// [`CountingAlloc::is_pending`] on the calling thread's allocator ([`current`]).
#[inline]
pub fn is_pending() -> bool {
    current().is_pending()
}

/// [`CountingAlloc::take`] on the calling thread's allocator ([`current`]).
pub fn take() -> Option<OverLimit> {
    current().take()
}

/// [`CountingAlloc::clear`] on the calling thread's allocator ([`current`]).
pub fn clear() {
    current().clear();
}

/// [`CountingAlloc::try_reserve`] on the calling thread's allocator ([`current`]).
pub fn try_reserve(bytes: usize) -> Result<(), OverLimit> {
    current().try_reserve(bytes)
}

/// [`CountingAlloc::try_reserve_n`] on the calling thread's allocator ([`current`]).
pub fn try_reserve_n(count: usize, elem_size: usize, extra: usize) -> Result<(), OverLimit> {
    current().try_reserve_n(count, elem_size, extra)
}

/// [`CountingAlloc::is_unlimited`] on the calling thread's allocator
/// ([`current`]): whether it enforces no memory limit (`memory_limit = -1`).
#[inline(always)]
#[expect(
    clippy::inline_always,
    reason = "two loads, before every direct builtin's result"
)]
pub fn is_unlimited() -> bool {
    current().is_unlimited()
}

#[inline]
pub fn would_fit(bytes: usize) -> bool {
    current().would_fit(bytes)
}

/// [`CountingAlloc::set_hard_limit_handler`] on the calling thread's allocator ([`current`]).
pub fn set_hard_limit_handler(handler: HardLimitHandler) -> bool {
    threads::all().fold(false, |set, a| a.set_hard_limit_handler(handler) | set)
}

/// [`CountingAlloc::set_pending_hook`] on the calling thread's allocator ([`current`]).
pub fn set_pending_hook(hook: PendingHook) -> bool {
    threads::all().fold(false, |set, a| a.set_pending_hook(hook) | set)
}

/// [`CountingAlloc::request_start`] on the calling thread's allocator ([`current`]).
pub fn request_start(limit: Option<usize>) -> Result<(), SetLimitError> {
    current().request_start(limit)
}

/// [`CountingAlloc::request_end`] on the calling thread's allocator ([`current`]).
pub fn request_end() {
    current().request_end();
}

/// [`CountingAlloc::collect_at_request_end`] on the calling thread's
/// allocator, and mimalloc's part of it: a freed large block stays with
/// mimalloc for a second and then until some later one is freed, so a worker
/// that waits for requests, or gets small ones, held it for good. (Zend
/// unmaps a huge block when it is freed.)
///
/// After requests that [loaded scripts](note_loading), the first that did not
/// gives back what loading took. Every request gives back what became free in
/// the kept heap, once that is much; where all load scripts (only the file
/// cache is on, say), the first [`EARLY`] do.
pub fn collect_at_request_end() {
    let (settled, loads) = LOADING.with(|l| {
        let n = l.get();
        l.set(n.saturating_sub(1));
        (n == 1, n > 1)
    });
    let mut collect = LARGE.with(|l| l.replace(false));
    collect |= current().collect_at_request_end(collect);
    #[cfg(debug_assertions)]
    kept::tell_left();
    if LASTING.with(|l| l.take_over(settled, current().small_blocks())) {
        kept::adopt_what_lasts();
    }
    let early = COLLECTED_EARLY.with(std::cell::Cell::get);
    if (!loads || early < EARLY) && kept::settle(settled) {
        collect = true;
        COLLECTED_EARLY.with(|n| n.set(early + u32::from(loads)));
    }
    if settled {
        current().settle_requests();
        COLLECTED_EARLY.with(|n| n.set(0));
        collect = true;
    }
    if collect {
        current().inner().collect();
    }
}

/// When the kept heap takes over what requests leave in use
/// ([`kept::adopt_what_lasts`]).
struct Lasting {
    /// Requests that ended with blocks in use since the last time.
    ended: std::cell::Cell<u32>,
    /// How many of them make it due.
    due: std::cell::Cell<u32>,
}

/// The first time comes after this many requests, and does again once one has
/// left nothing.
const DUE: u32 = 8;

/// So many requests that load scripts collect the kept heap; then it waits for
/// one that loads none.
const EARLY: u32 = 16;

impl Lasting {
    /// A request ended with `blocks` in use; `settled` as in
    /// [`collect_at_request_end`]. Each time takes the requests' chunks away
    /// from them, so it waits eight times as long after each one that new
    /// scripts are not the reason for: a cache that has another entry after
    /// every request keeps some blocks in use always.
    fn take_over(&self, settled: bool, blocks: usize) -> bool {
        if blocks == 0 {
            self.due.set(DUE);
            return false;
        }
        let ended = self.ended.get().saturating_add(1);
        let due = ended >= self.due.get();
        self.ended.set(if settled || due { 0 } else { ended });
        if due && !settled {
            self.due.set(self.due.get().saturating_mul(8));
        }
        settled || due
    }
}

thread_local! {
    static LASTING: Lasting = const {
        Lasting {
            ended: std::cell::Cell::new(0),
            due: std::cell::Cell::new(DUE),
        }
    };
    /// 2 in a request that loaded scripts, 1 in the next.
    static LOADING: std::cell::Cell<u8> = const { std::cell::Cell::new(0) };
    /// See [`EARLY`].
    static COLLECTED_EARLY: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// See [`note_large_freed`].
    static LARGE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Notes that the calling thread freed large blocks which the next requests do
/// not take again: they go back to the system at the end of this one.
pub fn note_large_freed() {
    LARGE.with(|l| l.set(true));
}

/// Notes that this request of the calling thread compiles a file or reads a
/// script from opcache's segment. Doing so, and letting go of the scripts a
/// restart of the cache made void, takes and frees much more than the
/// requests that come after will: what those do not use goes back to the
/// system once they come ([`collect_at_request_end`]). (`zend_mm_shutdown`
/// empties the heap after every request; what C keeps of a script is not in
/// it.)
pub fn note_loading() {
    LOADING.with(|l| l.set(2));
}

// ---- Hard-exit temporary file tracking (GHSA-626f-5vcj-8h2p / CVE-2024-8928) ----

static TRACKED_TEMP_FILES: std::sync::Mutex<Vec<std::ffi::CString>> =
    std::sync::Mutex::new(Vec::new());

/// Registers a temporary file (uploaded file or `php://temp` spill file) so it
/// is unlinked before `_exit()` on a hard memory limit or hard timeout
/// (`PHP_TMP_FILE_TRACK` / `zend_on_hard_exit`).
pub fn track_temp_file(path: &[u8]) {
    if let Ok(cstr) = std::ffi::CString::new(path) {
        if let Ok(mut list) = TRACKED_TEMP_FILES.lock() {
            list.push(cstr);
        }
    }
}

/// Unregisters a temporary file once it has been unlinked or moved (e.g. via
/// `move_uploaded_file()` or normal stream close).
pub fn untrack_temp_file(path: &[u8]) {
    if let Ok(mut list) = TRACKED_TEMP_FILES.lock() {
        if let Some(pos) = list.iter().rposition(|p| p.as_bytes() == path) {
            list.swap_remove(pos);
        }
    }
}

/// Unlinks every tracked temporary file without allocating. Safe to call right
/// before `libc::_exit()` on hard memory limit or hard timeout.
pub fn cleanup_tracked_temp_files() {
    if let Ok(list) = TRACKED_TEMP_FILES.try_lock() {
        for p in list.iter() {
            // SAFETY: `p` is a NUL-terminated path registered by `track_temp_file`.
            unsafe {
                libc::unlink(p.as_ptr());
            }
        }
    }
}

#[cfg(test)]
mod tests;
