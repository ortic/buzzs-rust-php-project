// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! One accounting allocator per PHP thread, as php-src ZTS has one
//! `zend_mm` heap per thread.
//!
//! A threaded SAPI (an application server running several VMs at once)
//! [attaches](attach_thread) each PHP thread: the thread gets an allocator
//! of its own from a static pool ([`MAX_THREADS`]), with its own
//! small-block heap, counters, `memory_limit` and pending violation, so
//! `memory_get_usage()` and the limit count that thread's request alone.
//! Every other thread (the process's main thread, a server's network
//! threads) keeps using [`GLOBAL`](crate::GLOBAL), and so does every thread
//! of a process that never attaches one (`php`, `php-cgi`), unchanged.
//!
//! Rust may free a block on another thread than the one that allocated it
//! (a server's network thread drops a response chunk its PHP thread made).
//! The block goes back to the allocator that owns it, which accounts the
//! free as one made by another thread (its counters, and its heap's remote
//! lists, already handle that):
//!
//! * a small heap block names its heap in its chunk's header
//!   ([`heap::chunk_heap`], `zend_mm_chunk.heap`);
//! * any other block came from mimalloc, where each pool allocator has a
//!   heap of its own ([`MiHeap`], `mi_heap_new`) and `mi_heap_of` names
//!   the heap that holds a block; blocks of mimalloc's main heap are
//!   [`GLOBAL`](crate::GLOBAL)'s.
//!
//! A small allocation or free of the thread that owns its allocator (the
//! request thread: php-cli's only thread, or an attached PHP thread)
//! reads one thread-local, `OWNED`, which names that allocator, as
//! `AG(mm_heap)` names the thread's heap in C: no owner test, no second
//! TLS access. Until the first thread attaches, the other paths of
//! [`ThreadAlloc`] forward straight to [`GLOBAL`](crate::GLOBAL) after one
//! load of a flag: the single-threaded SAPIs pay nothing else.

use crate::counting::CountingAlloc;
use crate::heap;
use crate::GLOBAL;
use std::alloc::{GlobalAlloc, Layout};
use std::cell::Cell;
use std::ffi::c_void;
use std::marker::PhantomData;
use std::ptr;
#[cfg(not(target_arch = "wasm32"))]
use std::sync::atomic::Ordering::Acquire;
use std::sync::atomic::{
    AtomicBool, AtomicPtr,
    Ordering::{AcqRel, Relaxed, Release},
};

/// The most PHP threads attached at a time.
pub const MAX_THREADS: usize = 128;

// mimalloc v3's heap API (`mimalloc.h`), linked through `libmimalloc-sys`
// with the rest of mimalloc.
#[cfg(not(target_arch = "wasm32"))]
unsafe extern "C" {
    fn mi_heap_new() -> *mut c_void;
    fn mi_heap_visit_blocks(
        heap: *const c_void,
        visit_all_blocks: bool,
        visitor: extern "C" fn(
            *const c_void,
            *const c_void,
            *mut c_void,
            usize,
            *mut c_void,
        ) -> bool,
        arg: *mut c_void,
    ) -> bool;
    fn mi_heap_main() -> *mut c_void;
    fn mi_heap_of(p: *const c_void) -> *mut c_void;
    fn mi_heap_malloc_aligned(heap: *mut c_void, size: usize, alignment: usize) -> *mut c_void;
    fn mi_heap_zalloc_aligned(heap: *mut c_void, size: usize, alignment: usize) -> *mut c_void;
    fn mi_heap_realloc_aligned(
        heap: *mut c_void,
        p: *mut c_void,
        newsize: usize,
        alignment: usize,
    ) -> *mut c_void;
    fn mi_malloc_aligned(size: usize, alignment: usize) -> *mut c_void;
    fn mi_zalloc_aligned(size: usize, alignment: usize) -> *mut c_void;
    fn mi_realloc_aligned(p: *mut c_void, newsize: usize, alignment: usize) -> *mut c_void;
    fn mi_free(p: *mut c_void);
}

/// mimalloc as an allocator's inner allocator: its main heap, or a heap of
/// its own once [`own_heap`](Self::own_heap) made one (a pool allocator's,
/// so that `mi_heap_of` tells its blocks from other threads').
#[derive(Debug)]
pub struct MiHeap {
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    heap: AtomicPtr<c_void>,
    /// Live blocks of the allocator's own heap (the bin heap's chunks are
    /// not among them: they come from mimalloc's main heap, so that
    /// [`renew`](Self::renew) leaves them alone).
    own_live: std::sync::atomic::AtomicUsize,
}

/// The alignment of the bin heap's chunks, which no other block has.
const CHUNK_ALIGN: usize = 1 << 21;

impl MiHeap {
    /// mimalloc's main heap (`mi_malloc`), as [`mimalloc::MiMalloc`].
    pub const fn main() -> Self {
        MiHeap {
            heap: AtomicPtr::new(ptr::null_mut()),
            own_live: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    /// Gives this allocator a mimalloc heap of its own, once; it is kept
    /// for the allocator's life (a pool slot outlives its threads).
    fn own_heap(&self) -> bool {
        #[cfg(target_arch = "wasm32")]
        {
            false
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            if !self.heap.load(Acquire).is_null() {
                return true;
            }
            // SAFETY: plain FFI call; mimalloc's heap structures come from its
            // own OS memory, not from the Rust allocator.
            let h = unsafe { mi_heap_new() };
            if h.is_null() {
                return false;
            }
            // One thread attaches a slot at a time, so no other heap races in.
            self.heap.store(h, Release);
            true
        }
    }

    /// Frees every block left in this allocator's own heap.
    ///
    /// # Safety
    ///
    /// No block of the heap is used or freed afterwards.
    #[cfg(not(target_arch = "wasm32"))]
    #[allow(clippy::items_after_statements)] // the visitor sits by its one use
    unsafe fn renew(&self) {
        // Nothing of the request is left in it: the heap stays.
        if self.own_live.swap(0, Relaxed) == 0 {
            return;
        }
        extern "C" fn collect(
            _heap: *const c_void,
            _area: *const c_void,
            block: *mut c_void,
            _size: usize,
            arg: *mut c_void,
        ) -> bool {
            if !block.is_null() {
                // SAFETY: `arg` is the `Vec` `renew` passes.
                unsafe { (*arg.cast::<Vec<*mut c_void>>()).push(block) };
            }
            true
        }
        let h = self.heap.load(Relaxed);
        if h.is_null() {
            return;
        }
        // The blocks are listed first: freeing one while mimalloc walks its
        // pages would change what it walks. (`mi_heap_destroy` and a new
        // heap cost some 200,000 instructions a request.)
        let mut left: Vec<*mut c_void> = Vec::new();
        // SAFETY: `h` is this allocator's heap, used by this thread; the
        // listed blocks are live and, by the contract, dead to the program.
        unsafe {
            mi_heap_visit_blocks(h, true, collect, (&raw mut left).cast());
            for p in left {
                mi_free(p);
            }
        }
    }

    /// Whether mimalloc's block `p` is this allocator's.
    #[cfg(not(target_arch = "wasm32"))]
    fn holds(&self, owner_heap: *mut c_void) -> bool {
        let h = self.heap.load(Relaxed);
        !h.is_null() && h == owner_heap
    }
}

// SAFETY: every method forwards to mimalloc's aligned API for the same
// layout (the heap variants allocate from this allocator's heap); `mi_free`
// releases a block of any heap, from any thread. On wasm32, forwards to
// `std::alloc::System` (Emscripten's allocator).
unsafe impl GlobalAlloc for MiHeap {
    #[inline]
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        #[cfg(target_arch = "wasm32")]
        // SAFETY: delegated to `std::alloc::System`.
        unsafe {
            std::alloc::System.alloc(layout)
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let h = self.heap.load(Relaxed);
            // SAFETY: as the impl comment says.
            unsafe {
                if h.is_null() || layout.align() >= CHUNK_ALIGN {
                    mi_malloc_aligned(layout.size(), layout.align()).cast()
                } else {
                    self.own_live.fetch_add(1, Relaxed);
                    mi_heap_malloc_aligned(h, layout.size(), layout.align()).cast()
                }
            }
        }
    }

    #[inline]
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        #[cfg(target_arch = "wasm32")]
        // SAFETY: delegated to `std::alloc::System`.
        unsafe {
            std::alloc::System.alloc_zeroed(layout)
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let h = self.heap.load(Relaxed);
            // SAFETY: as the impl comment says.
            unsafe {
                if h.is_null() || layout.align() >= CHUNK_ALIGN {
                    mi_zalloc_aligned(layout.size(), layout.align()).cast()
                } else {
                    self.own_live.fetch_add(1, Relaxed);
                    mi_heap_zalloc_aligned(h, layout.size(), layout.align()).cast()
                }
            }
        }
    }

    #[inline]
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        #[cfg(target_arch = "wasm32")]
        // SAFETY: delegated to `std::alloc::System`.
        unsafe {
            std::alloc::System.dealloc(ptr, layout);
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            if layout.align() < CHUNK_ALIGN && !self.heap.load(Relaxed).is_null() {
                self.own_live.fetch_sub(1, Relaxed);
            }
            // SAFETY: `ptr` is a live mimalloc block (contract).
            unsafe { mi_free(ptr.cast()) }
        }
    }

    #[inline]
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        #[cfg(target_arch = "wasm32")]
        // SAFETY: delegated to `std::alloc::System`.
        unsafe {
            std::alloc::System.realloc(ptr, layout, new_size)
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let h = self.heap.load(Relaxed);
            // SAFETY: as the impl comment says.
            unsafe {
                if h.is_null() {
                    mi_realloc_aligned(ptr.cast(), new_size, layout.align()).cast()
                } else {
                    mi_heap_realloc_aligned(h, ptr.cast(), new_size, layout.align()).cast()
                }
            }
        }
    }
}

/// The pool of per-thread allocators.
static POOL: [CountingAlloc<MiHeap>; MAX_THREADS] =
    [const { CountingAlloc::new(MiHeap::main()) }; MAX_THREADS];

/// Which pool slots a thread holds.
static TAKEN: [AtomicBool; MAX_THREADS] = [const { AtomicBool::new(false) }; MAX_THREADS];

/// Set when the first thread attaches, never cleared: from then on frees
/// and reallocations are routed to the block's owner.
static THREADED: AtomicBool = AtomicBool::new(false);

/// Whether [`ThreadAlloc`] is the process's global allocator: set by its
/// first allocation (which no thread owns a heap for yet). A process with
/// another one (a test binary) keeps its PHP values on that allocator too:
/// [`value_alloc`] serves them from here only when this is set.
static INSTALLED: AtomicBool = AtomicBool::new(false);

/// [`INSTALLED`].
#[inline]
fn installed() -> bool {
    INSTALLED.load(Relaxed)
}

/// Notes that [`ThreadAlloc`] serves the process ([`INSTALLED`]).
#[inline]
fn note_installed() {
    if !INSTALLED.load(Relaxed) {
        INSTALLED.store(true, Relaxed);
    }
}

thread_local! {
    /// The pool allocator the calling thread is attached to (an element
    /// of [`POOL`]), null for [`GLOBAL`]. Const-initialised and without a
    /// destructor, so the allocator can read it at any time without
    /// allocating.
    static ATTACHED: Cell<*const CountingAlloc<MiHeap>> = const { Cell::new(ptr::null()) };
    /// The calling thread's allocator ([`current`]) while the thread owns
    /// it ([`CountingAlloc::is_owner`]), [`NOT_OWNED`] otherwise:
    /// `AG(mm_heap)`, the heap `_emalloc` and `_efree` use without asking
    /// whose it is. [`ThreadAlloc`]'s fast paths read it and nothing else
    /// thread-local: one TLS load finds the allocator and proves that the
    /// thread may use its unlocked free lists. Same constraints as
    /// `ATTACHED`.
    ///
    /// Invariant: when it is not [`NOT_OWNED`], it is `current()` and the
    /// calling thread owns it. Ownership is only ever given up by the
    /// owner itself, and every place that does so ([`forget_owned`]: an
    /// unbind, observing) or that changes `current()` (attaching, the
    /// guard's drop) updates it first; every place that takes ownership
    /// for longer than one call ([`refresh_owned`]: an explicit bind,
    /// `request_start`, the end of observing, attaching) sets it after.
    static OWNED: Cell<*const CountingAlloc<MiHeap>> = const { Cell::new(NOT_OWNED) };
}

thread_local! {
    /// The calling thread's allocator for what outlives a request
    /// ([`persistent_heap`]), null without one.
    static PERSISTENT: Cell<*const CountingAlloc<MiHeap>> = const { Cell::new(ptr::null()) };
    /// What [`OWNED`] is outside [`outside_request`]: the request's
    /// allocator while the thread owns it, else [`NOT_OWNED`].
    static REQ_OWNED: Cell<*const CountingAlloc<MiHeap>> = const { Cell::new(NOT_OWNED) };
    /// [`OWNED`] for the blocks of PHP values ([`value_alloc`]): the same
    /// without a [`persistent_heap`]; with one, the request's allocator
    /// (the persistent one inside [`outside_request`]) while `OWNED` is
    /// the persistent one throughout.
    static VALUE_OWNED: Cell<*const CountingAlloc<MiHeap>> = const { Cell::new(NOT_OWNED) };
}

/// Whether `home` (a chunk's allocator, not the one [`OWNED`] names) is the
/// calling thread's other allocator, the request's or the persistent one:
/// the thread owns both, so it frees the block itself.
#[inline]
fn other_own(home: *const CountingAlloc<MiHeap>) -> bool {
    let p = PERSISTENT.with(Cell::get);
    !p.is_null() && (ptr::eq(home, p) || ptr::eq(home, REQ_OWNED.with(Cell::get)))
}

/// Gives the calling thread a second allocator, with a heap of its own,
/// for the blocks made inside [`outside_request`] (`pemalloc(.., 1)`
/// against `emalloc`): the request heap then holds only what a request
/// allocates. Whether the thread has one now. Not for attached threads.
pub fn persistent_heap() -> bool {
    if !PERSISTENT.with(Cell::get).is_null() {
        return true;
    }
    // The request's allocator becomes one of the pool's, with a bin heap
    // and a mimalloc heap of its own (large blocks too are then apart
    // from everything else in the process); what outlives a request goes
    // to `GLOBAL`, whose bin heap the thread takes as well.
    let Some(attached) = attach_thread() else {
        return false;
    };
    std::mem::forget(attached);
    if !GLOBAL.bind_to_current_thread() {
        return false;
    }
    PERSISTENT.with(|p| p.set(&raw const GLOBAL));
    refresh_owned();
    true
}

/// Runs `f` with the calling thread's new blocks served by its
/// [`persistent_heap`] (nothing changes without one): what is made here
/// to outlive the request does not sit among the request's blocks. One
/// thread-local store each way; frees go to the heap that holds the block.
pub fn outside_request<R>(f: impl FnOnce() -> R) -> R {
    struct Back(bool);
    impl Drop for Back {
        fn drop(&mut self) {
            if self.0 {
                VALUE_OWNED.with(|o| o.set(REQ_OWNED.with(Cell::get)));
            }
        }
    }
    let p = PERSISTENT.with(Cell::get);
    let entered = !p.is_null() && !ptr::eq(VALUE_OWNED.with(|o| o.replace(p)), p);
    let _back = Back(entered);
    f()
}

/// Runs `f`, code of the request, on the request's allocator again inside
/// an [`outside_request`] scope (an autoloader run while a class is linked).
pub fn inside_request<R>(f: impl FnOnce() -> R) -> R {
    struct Back(*const CountingAlloc<MiHeap>);
    impl Drop for Back {
        fn drop(&mut self) {
            if !self.0.is_null() {
                VALUE_OWNED.with(|o| o.set(self.0));
            }
        }
    }
    let p = PERSISTENT.with(Cell::get);
    let _back = if !p.is_null() && ptr::eq(VALUE_OWNED.with(Cell::get), p) {
        VALUE_OWNED.with(|o| o.set(REQ_OWNED.with(Cell::get)));
        Back(p)
    } else {
        Back(ptr::null())
    };
    f()
}

/// The end of a request for a thread with a [`persistent_heap`]: every
/// block of the request's allocator is gone at once (`zend_mm_shutdown()`),
/// the small ones with their pages, the others with their mimalloc heap.
/// `false`, and nothing done, without the two heaps.
///
/// # Safety
///
/// No block of a PHP value made outside [`outside_request`] is read,
/// written or freed afterwards.
pub unsafe fn discard_request_heap() -> bool {
    let (Some(a), false) = (attached(), PERSISTENT.with(Cell::get).is_null()) else {
        return false;
    };
    if !a.is_owner() {
        return false;
    }
    // SAFETY: forwarded contract; the thread owns `a`.
    unsafe {
        a.discard();
        #[cfg(not(target_arch = "wasm32"))]
        a.inner().renew();
    }
    true
}

/// Whether the calling thread is inside [`outside_request`].
pub fn is_outside_request() -> bool {
    let p = PERSISTENT.with(Cell::get);
    !p.is_null() && ptr::eq(VALUE_OWNED.with(Cell::get), p)
}

/// The allocator that serves the calling thread now: the one [`OWNED`]
/// names, else [`current`].
#[inline]
fn active() -> &'static CountingAlloc<MiHeap> {
    let a = owned();
    if ptr::eq(a, NOT_OWNED) {
        return current();
    }
    // SAFETY: not `NOT_OWNED`, so a static allocator (`OWNED`'s invariant).
    unsafe { &*a }
}

/// [`OWNED`] of a thread that owns no allocator `ThreadAlloc` serves it
/// from: a non-null address no allocator (a static) has and no chunk
/// header names ([`heap::chunk_home`] is a static allocator, or null for
/// the unit tests' bare heaps), so the free fast path needs one compare
/// and no null test.
const NOT_OWNED: *const CountingAlloc<MiHeap> = ptr::dangling();

/// [`OWNED`]: one TLS load.
#[inline(always)]
#[allow(clippy::inline_always)] // the one TLS load of every allocation and free
fn owned() -> *const CountingAlloc<MiHeap> {
    OWNED.with(Cell::get)
}

/// Re-derives the calling thread's [`OWNED`] after it took ownership of
/// an allocator or changed allocators: `current()` if the thread owns it.
pub(crate) fn refresh_owned() {
    let cur = current();
    let now = if cur.is_owner() {
        ptr::from_ref(cur)
    } else {
        NOT_OWNED
    };
    REQ_OWNED.with(|o| o.set(now));
    let p = PERSISTENT.with(Cell::get);
    if p.is_null() {
        OWNED.with(|o| o.set(now));
        // (Not in a process this allocator does not serve: see `INSTALLED`.)
        VALUE_OWNED.with(|o| o.set(if installed() { now } else { NOT_OWNED }));
    } else {
        OWNED.with(|o| o.set(p));
        VALUE_OWNED.with(|o| {
            if !ptr::eq(o.get(), p) {
                o.set(now);
            }
        });
    }
}

/// Clears the calling thread's [`OWNED`] if it is the allocator at
/// `alloc` (type-erased: any `CountingAlloc` may call it), before that
/// allocator's ownership is given up.
pub(crate) fn forget_owned(alloc: *const u8) {
    OWNED.with(|o| {
        if ptr::eq(o.get().cast::<u8>(), alloc) {
            o.set(NOT_OWNED);
        }
    });
    REQ_OWNED.with(|o| {
        if ptr::eq(o.get().cast::<u8>(), alloc) {
            o.set(NOT_OWNED);
        }
    });
    VALUE_OWNED.with(|o| {
        if ptr::eq(o.get().cast::<u8>(), alloc) {
            o.set(NOT_OWNED);
        }
    });
}

/// The pool allocator the calling thread is attached to, if any.
#[inline]
fn attached() -> Option<&'static CountingAlloc<MiHeap>> {
    let a = ATTACHED.with(Cell::get);
    // SAFETY: non-null only between `attach_thread` and the guard's drop,
    // and then `&POOL[slot]`: a static.
    unsafe { a.as_ref() }
}

/// The calling thread's allocator: its pool allocator once
/// [attached](attach_thread), otherwise [`GLOBAL`]. Every free function of
/// this crate acts on it.
#[inline]
pub fn current() -> &'static CountingAlloc<MiHeap> {
    attached().unwrap_or(&GLOBAL)
}

/// Every allocator: [`GLOBAL`] and the pool (process-wide settings are
/// applied to all of them).
pub(crate) fn all() -> impl Iterator<Item = &'static CountingAlloc<MiHeap>> {
    std::iter::once(&GLOBAL).chain(POOL.iter())
}

/// A PHP thread's hold on its pool allocator: the thread's allocations and
/// accounting are its own until this is dropped (on the same thread).
#[derive(Debug)]
pub struct Attached {
    slot: usize,
    /// Dropped on the thread that attached.
    _thread: PhantomData<*const ()>,
}

impl Attached {
    /// The pool slot (for diagnostics).
    pub fn slot(&self) -> usize {
        self.slot
    }
}

/// Gives the calling thread an allocator of its own for as long as the
/// returned guard lives (php-src ZTS's per-thread heap). Call it first
/// thing on a PHP thread, before the thread's VM exists, so that
/// everything the VM allocates is the thread's. `None` when the thread is
/// attached already, every slot is taken, or mimalloc gives no heap.
pub fn attach_thread() -> Option<Attached> {
    if attached().is_some() {
        return None;
    }
    for (slot, taken) in TAKEN.iter().enumerate() {
        if taken
            .compare_exchange(false, true, AcqRel, Relaxed)
            .is_err()
        {
            continue;
        }
        let alloc = &POOL[slot];
        if !alloc.inner().own_heap() || !alloc.bind_to_current_thread() {
            taken.store(false, Release);
            return None;
        }
        ATTACHED.with(|s| s.set(ptr::from_ref(alloc)));
        // `current()` is `alloc` now, which the thread owns.
        refresh_owned();
        THREADED.store(true, Release);
        return Some(Attached {
            slot,
            _thread: PhantomData,
        });
    }
    None
}

impl Drop for Attached {
    fn drop(&mut self) {
        let alloc = &POOL[self.slot];
        // What the thread frees from now on goes back through the remote
        // lists; the next thread that takes the slot takes them over.
        // The slot first, and `OWNED` with it: from here on the thread's
        // allocations go to `GLOBAL`, so none takes `ThreadAlloc`'s owner
        // fast path on an allocator being unbound.
        forget_owned(ptr::from_ref(alloc).cast::<u8>());
        ATTACHED.with(|s| s.set(ptr::null()));
        alloc.unbind_current_thread();
        // `GLOBAL`, should this thread own it.
        refresh_owned();
        TAKEN[self.slot].store(false, Release);
    }
}

/// The allocator that owns the live block `p` allocated with `layout`.
#[cold]
#[inline(never)]
fn owner_of(p: *mut u8, layout: Layout) -> &'static CountingAlloc<MiHeap> {
    if heap::small_bin(layout).is_some() && heap::is_heap_block(p) {
        // SAFETY: a block of a live heap chunk, held by the caller.
        let h = unsafe { heap::chunk_heap(p) };
        return all().find(|a| ptr::eq(a.heap_addr(), h)).unwrap_or(&GLOBAL);
    }
    #[cfg(target_arch = "wasm32")]
    {
        &GLOBAL
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        // SAFETY: `p` is a live mimalloc block; `mi_heap_main` is a plain
        // accessor.
        let (h, main) = unsafe { (mi_heap_of(p.cast()), mi_heap_main()) };
        if h == main {
            return &GLOBAL;
        }
        POOL.iter().find(|a| a.inner().holds(h)).unwrap_or(&GLOBAL)
    }
}

/// Whether the calling thread's allocator `cur` owns the live block `p`.
#[inline]
fn owns(cur: &CountingAlloc<MiHeap>, p: *mut u8, layout: Layout) -> bool {
    if heap::small_bin(layout).is_some() && heap::is_heap_block(p) {
        // SAFETY: a block of a live heap chunk, held by the caller.
        return ptr::eq(unsafe { heap::chunk_heap(p) }, cur.heap_addr());
    }
    #[cfg(target_arch = "wasm32")]
    {
        ptr::eq(cur, &raw const GLOBAL)
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        // SAFETY: `p` is a live mimalloc block.
        let h = unsafe { mi_heap_of(p.cast()) };
        if ptr::eq(cur, &raw const GLOBAL) {
            // `GLOBAL` allocates from mimalloc's main heap.
            // SAFETY: a plain accessor.
            return h == unsafe { mi_heap_main() };
        }
        cur.inner().holds(h)
    }
}

/// The program's global allocator ([`install_global_allocator!`]): the
/// calling thread's allocator ([`current`]) serves each allocation; frees
/// and reallocations go to the block's owner.
///
/// [`install_global_allocator!`]: crate::install_global_allocator
#[derive(Debug, Clone, Copy, Default)]
pub struct ThreadAlloc;

// SAFETY: every block is served by one of the allocators of `all()` and
// freed or resized by the one that served it (the chunk header's allocator
// for a heap block, `owns` / `owner_of` otherwise: its chunk's heap or its
// mimalloc heap); a block moved to the calling thread's allocator is a
// fresh allocation of its own, the bytes copied, the old block freed by
// its owner.
unsafe impl GlobalAlloc for ThreadAlloc {
    #[inline]
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // `_emalloc` on `AG(mm_heap)`: one TLS load gives the heap the
        // thread owns, if any; no owner test follows.
        let a = owned();
        if !ptr::eq(a, NOT_OWNED) {
            // SAFETY: forwarded contract; `OWNED` is `current()`, a static
            // allocator the calling thread owns (its invariant).
            return unsafe { (*a).alloc_owned(layout, false) };
        }
        note_installed();
        // SAFETY: forwarded contract.
        unsafe { alloc_unowned(layout, false) }
    }

    #[inline]
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let a = owned();
        if !ptr::eq(a, NOT_OWNED) {
            // SAFETY: as in `alloc`.
            return unsafe { (*a).alloc_owned(layout, true) };
        }
        note_installed();
        // SAFETY: forwarded contract.
        unsafe { alloc_unowned(layout, true) }
    }

    #[inline]
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // The commonest free: a small block of the heap the calling thread
        // owns. The bin and charged bytes come from `layout` (constant-folded
        // for fixed-size types like `ArrBox`, one L1-hot `SIZE_INFO` load for
        // dynamic small sizes), avoiding the `chunk->map[page]` and `BIN_SIZE`
        // loads on every free.
        if let Some(info) = heap::small_layout_info(layout) {
            if heap::is_heap_block(ptr) {
                // SAFETY: a block of a live heap chunk, held by the caller.
                let home = unsafe { heap::chunk_home(ptr) }.cast::<CountingAlloc<MiHeap>>();
                let a = owned();
                if ptr::eq(home, a) {
                    // SAFETY: `home` equals `OWNED`, so it is not `NOT_OWNED`
                    // (no chunk names that address) and, by `OWNED`'s
                    // invariant, a static allocator the calling thread owns;
                    // `ptr` is a live small block of its heap whose bin is a
                    // pure function of `layout`.
                    unsafe { (*a).free_small_owned(ptr, info) };
                    return;
                }
                // SAFETY: forwarded contract; `home` and `info` are the
                // block's.
                return unsafe { dealloc_other(ptr, layout, info, home) };
            }
        }
        // SAFETY: forwarded contract.
        unsafe { dealloc_slow(ptr, layout) }
    }

    #[inline]
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: forwarded contract.
        unsafe { realloc_on(owned(), ptr, layout, new_size) }
    }
}

/// [`ThreadAlloc`]'s `alloc`/`alloc_zeroed` on a thread that owns no
/// allocator it is served from: [`current`] in full (its own owner test
/// included, so a thread that owns it without [`OWNED`] saying so, as
/// during a [collection](CountingAlloc::collect_heap), stays correct).
///
/// # Safety
///
/// `GlobalAlloc::alloc`'s contract for `layout`.
#[cold]
#[inline(never)]
unsafe fn alloc_unowned(layout: Layout, zeroed: bool) -> *mut u8 {
    let a = current();
    // SAFETY: forwarded contract.
    unsafe {
        if zeroed {
            a.alloc_zeroed(layout)
        } else {
            a.alloc(layout)
        }
    }
}

/// [`ThreadAlloc`]'s `dealloc` for everything but a small block of the
/// heap [`OWNED`] names: blocks of mimalloc, and heap blocks of another
/// thread's heap (or of the observed thread, whose ownership is parked,
/// or of a heap the thread holds only for a collection), each given to
/// the allocator that served it, whose general path tests ownership
/// itself.
///
/// # Safety
///
/// `GlobalAlloc::dealloc`'s contract, for a block [`ThreadAlloc`] served.
/// `realloc` for a thread whose allocator of the block's kind is `a`
/// ([`OWNED`] or [`VALUE_OWNED`]).
///
/// # Safety
///
/// `GlobalAlloc::realloc`'s contract; `a` is one of the two thread-locals'
/// values.
#[inline]
unsafe fn realloc_on(
    a: *const CountingAlloc<MiHeap>,
    ptr: *mut u8,
    layout: Layout,
    new_size: usize,
) -> *mut u8 {
    // As in `dealloc`: a small block of the heap the calling thread
    // owns, resized to a small size, without the accounting layers.
    if let Some(info) = heap::small_layout_info(layout) {
        if heap::is_heap_block(ptr) {
            // SAFETY: a block of a live heap chunk, held by the caller.
            // (`home` is only compared, never read through.)
            #[allow(clippy::cast_ptr_alignment)]
            let home = unsafe { heap::chunk_home(ptr) }.cast::<CountingAlloc<MiHeap>>();
            if ptr::eq(home, a) {
                // SAFETY: `realloc`'s contract makes this a valid layout.
                let new_layout =
                    unsafe { Layout::from_size_align_unchecked(new_size, layout.align()) };
                // SAFETY: as in `dealloc`, `a` is the static allocator
                // the calling thread owns and `ptr` a live small block of
                // its heap of `layout`, whose info is `info`.
                let q = unsafe { (*a).realloc_small_owned(ptr, info, layout.size(), new_layout) };
                if !q.is_null() {
                    return q;
                }
            }
        }
    }
    if !THREADED.load(Relaxed) {
        // SAFETY: as in `dealloc_slow`.
        return unsafe { GLOBAL.realloc(ptr, layout, new_size) };
    }
    let cur = if ptr::eq(a, NOT_OWNED) {
        current()
    } else {
        // SAFETY: not `NOT_OWNED`, so a static allocator.
        unsafe { &*a }
    };
    if owns(cur, ptr, layout) {
        // SAFETY: `cur` served the block.
        return unsafe { cur.realloc(ptr, layout, new_size) };
    }
    // Another thread's block: the new one is the calling thread's.
    // SAFETY: `realloc`'s contract makes this a valid layout.
    let new_layout = unsafe { Layout::from_size_align_unchecked(new_size, layout.align()) };
    // SAFETY: `new_layout` has a non-zero size (contract).
    let q = unsafe { cur.alloc(new_layout) };
    if !q.is_null() {
        // SAFETY: both blocks are live and distinct and hold the bytes
        // copied; the old one goes back to the allocator that served it.
        unsafe {
            ptr::copy_nonoverlapping(ptr, q, layout.size().min(new_size));
            owner_of(ptr, layout).dealloc(ptr, layout);
        }
    }
    q
}

/// The allocation functions for the blocks of PHP values (strings, arrays,
/// objects, references), with `std::alloc`'s signatures: with a
/// [`persistent_heap`] they come from the request's allocator, which then
/// holds nothing else, and everything `GlobalAlloc` serves from the
/// persistent one.
pub mod value_alloc {
    use super::{
        alloc_unowned, dealloc_other, dealloc_slow, heap, installed, realloc_on, Cell,
        CountingAlloc, Layout, MiHeap, NOT_OWNED, VALUE_OWNED,
    };
    pub use std::alloc::handle_alloc_error;
    use std::ptr;

    /// `std::alloc::alloc`.
    ///
    /// # Safety
    ///
    /// As `GlobalAlloc::alloc`.
    #[inline]
    pub unsafe fn alloc(layout: Layout) -> *mut u8 {
        let a = VALUE_OWNED.with(Cell::get);
        if !ptr::eq(a, NOT_OWNED) {
            // SAFETY: forwarded contract; a static allocator the thread owns.
            return unsafe { (*a).alloc_owned(layout, false) };
        }
        // SAFETY: forwarded contract.
        unsafe { alloc_slow(layout) }
    }

    /// [`alloc`] on a thread that owns no heap for values: the process's
    /// own allocator when [`super::ThreadAlloc`] is not it.
    #[cold]
    #[inline(never)]
    unsafe fn alloc_slow(layout: Layout) -> *mut u8 {
        if !installed() {
            // SAFETY: forwarded contract.
            return unsafe { std::alloc::alloc(layout) };
        }
        // SAFETY: forwarded contract.
        unsafe { alloc_unowned(layout, false) }
    }

    /// [`dealloc`] of anything but a small block of one of the thread's
    /// heaps.
    #[inline(never)]
    unsafe fn dealloc_rest(ptr: *mut u8, layout: Layout) {
        if !installed() {
            // SAFETY: forwarded contract; `alloc` took it from there.
            return unsafe { std::alloc::dealloc(ptr, layout) };
        }
        // SAFETY: forwarded contract.
        unsafe { dealloc_slow(ptr, layout) }
    }

    /// `std::alloc::dealloc`.
    ///
    /// # Safety
    ///
    /// As `GlobalAlloc::dealloc`.
    #[inline]
    pub unsafe fn dealloc(ptr: *mut u8, layout: Layout) {
        if let Some(info) = heap::small_layout_info(layout) {
            if heap::is_heap_block(ptr) {
                // SAFETY: a block of a live heap chunk, held by the caller.
                // (`home` is only compared, never read through.)
                #[allow(clippy::cast_ptr_alignment)]
                let home = unsafe { heap::chunk_home(ptr) }.cast::<CountingAlloc<MiHeap>>();
                let a = VALUE_OWNED.with(Cell::get);
                if ptr::eq(home, a) {
                    // SAFETY: as in `ThreadAlloc::dealloc`.
                    unsafe { (*a).free_small_owned(ptr, info) };
                    return;
                }
                // SAFETY: forwarded contract.
                return unsafe { dealloc_other(ptr, layout, info, home) };
            }
        }
        // SAFETY: forwarded contract.
        unsafe { dealloc_rest(ptr, layout) }
    }

    /// `std::alloc::realloc`.
    ///
    /// # Safety
    ///
    /// As `GlobalAlloc::realloc`.
    #[inline]
    pub unsafe fn realloc(ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if !installed() {
            // SAFETY: forwarded contract; `alloc` took it from there.
            return unsafe { std::alloc::realloc(ptr, layout, new_size) };
        }
        // SAFETY: forwarded contract.
        unsafe { realloc_on(VALUE_OWNED.with(Cell::get), ptr, layout, new_size) }
    }
}

/// [`ThreadAlloc`]'s `dealloc` of a small heap block whose chunk is not
/// of the allocator [`OWNED`] names: the thread's other allocator (the
/// request's inside [`outside_request`], the persistent one outside it)
/// frees it on its own lists, anything else takes [`dealloc_slow`].
///
/// # Safety
///
/// `GlobalAlloc::dealloc`'s contract; `home` is [`heap::chunk_home`] of
/// `ptr` and `info` its layout's size info.
#[inline(never)]
unsafe fn dealloc_other(
    ptr: *mut u8,
    layout: Layout,
    info: u32,
    home: *const CountingAlloc<MiHeap>,
) {
    if other_own(home) {
        // SAFETY: `home` is a static allocator the calling thread owns;
        // `ptr` a live small block of its heap of `layout`.
        unsafe { (*home).free_small_owned(ptr, info) };
        return;
    }
    // SAFETY: forwarded contract.
    unsafe { dealloc_slow(ptr, layout) }
}

#[cold]
#[inline(never)]
unsafe fn dealloc_slow(ptr: *mut u8, layout: Layout) {
    if !THREADED.load(Relaxed) {
        // SAFETY: every block is `GLOBAL`'s while no thread attached.
        return unsafe { GLOBAL.dealloc_general(ptr, layout) };
    }
    let cur = active();
    let owner = if owns(cur, ptr, layout) {
        cur
    } else {
        owner_of(ptr, layout)
    };
    // SAFETY: `owner` served the block.
    unsafe { owner.dealloc(ptr, layout) }
}
