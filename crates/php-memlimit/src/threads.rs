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
use crate::huge_map;
use crate::GLOBAL;
use std::alloc::{GlobalAlloc, Layout};
use std::cell::Cell;
use std::ffi::c_void;
use std::marker::PhantomData;
use std::ptr;
#[cfg(not(any(target_arch = "wasm32", sanitize = "address")))]
use std::sync::atomic::Ordering::Acquire;
use std::sync::atomic::{
    AtomicBool, AtomicPtr,
    Ordering::{AcqRel, Relaxed, Release},
};

/// The most PHP threads attached at a time, each counted from its
/// [`attach_thread`] until it ends.
pub const MAX_THREADS: usize = 128;

// mimalloc v3's heap API (`mimalloc.h`), linked through `libmimalloc-sys`
// with the rest of mimalloc.
#[cfg(not(any(target_arch = "wasm32", sanitize = "address")))]
unsafe extern "C" {
    fn mi_collect(force: bool);
    fn mi_heap_collect(heap: *mut c_void, force: bool);
    fn mi_heap_new() -> *mut c_void;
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
    #[cfg_attr(any(target_arch = "wasm32", sanitize = "address"), allow(dead_code))]
    heap: AtomicPtr<c_void>,
}

/// In the place of a heap that is made when a block needs it
/// ([`MiHeap::own_heap_later`]).
#[cfg(not(target_arch = "wasm32"))]
const LATER: *mut c_void = ptr::without_provenance_mut(1);

impl MiHeap {
    /// mimalloc's main heap (`mi_malloc`), as [`mimalloc::MiMalloc`].
    pub const fn main() -> Self {
        MiHeap {
            heap: AtomicPtr::new(ptr::null_mut()),
        }
    }

    /// Gives this allocator a mimalloc heap of its own, once; it is kept
    /// for the allocator's life (a pool slot outlives its threads).
    fn own_heap(&self) -> bool {
        #[cfg(any(target_arch = "wasm32", sanitize = "address"))]
        {
            false
        }
        #[cfg(not(any(target_arch = "wasm32", sanitize = "address")))]
        {
            !self.make_heap().is_null()
        }
    }

    /// Has [`own_heap`](Self::own_heap) wait for the first block that needs
    /// it: mimalloc takes 200 KB for a heap's books, and all that a kept heap
    /// serves is in its chunks or in a mapping of its own, as a rule, which say
    /// whose they are. (The chunks come from mimalloc's main heap until then.)
    pub(crate) fn own_heap_later(&self) -> bool {
        #[cfg(any(target_arch = "wasm32", sanitize = "address"))]
        {
            false
        }
        #[cfg(not(any(target_arch = "wasm32", sanitize = "address")))]
        {
            let none = ptr::null_mut();
            // (One that is there stays.)
            let _ = self.heap.compare_exchange(none, LATER, AcqRel, Relaxed);
            true
        }
    }

    /// This allocator's own heap, made if it isn't there; null if mimalloc has
    /// no memory for it.
    #[cfg(not(any(target_arch = "wasm32", sanitize = "address")))]
    #[cold]
    fn make_heap(&self) -> *mut c_void {
        let h = self.heap.load(Acquire);
        if !h.is_null() && h != LATER {
            return h;
        }
        // SAFETY: plain FFI call; mimalloc's heap structures come from its
        // own OS memory, not from the Rust allocator.
        let h = unsafe { mi_heap_new() };
        if !h.is_null() {
            // One thread has an allocator at a time, so no other heap races in.
            self.heap.store(h, Release);
        }
        h
    }

    /// The mimalloc heap for a block of `layout` (null: the main one); `None`
    /// if there is no memory for it.
    #[cfg(not(any(target_arch = "wasm32", sanitize = "address")))]
    #[inline]
    fn heap_for(&self, layout: Layout) -> Option<*mut c_void> {
        let h = self.heap.load(Relaxed);
        if h != LATER {
            return Some(h);
        }
        if layout == heap::CHUNK_LAYOUT {
            return Some(ptr::null_mut());
        }
        Some(self.make_heap()).filter(|h| !h.is_null())
    }

    /// Gives the free memory mimalloc holds back to the system: the calling
    /// thread's empty pages of this heap, and every heap's free areas.
    pub(crate) fn collect(&self) {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let h = self.heap.load(Relaxed);
            // SAFETY: plain FFI calls; `h` is a heap of `mi_heap_new`, never
            // deleted. Blocks in use stay as they are.
            unsafe {
                if h.is_null() || h == LATER {
                    mi_collect(true);
                } else {
                    mi_heap_collect(h, true);
                }
            }
        }
    }

    /// Whether mimalloc's block `p` is this allocator's.
    #[cfg(not(any(target_arch = "wasm32", sanitize = "address")))]
    fn holds(&self, owner_heap: *mut c_void) -> bool {
        let h = self.heap.load(Relaxed);
        !h.is_null() && h == owner_heap
    }
}

// SAFETY: every method forwards to mimalloc's aligned API for the same
// layout (the heap variants allocate from this allocator's heap); `mi_free`
// releases a block of any heap, from any thread. On wasm32, forwards to
// `std::alloc::System` (Emscripten's allocator); under AddressSanitizer
// too, whose `malloc` replaces it (`fuzz/README.md`).
unsafe impl GlobalAlloc for MiHeap {
    #[inline]
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        #[cfg(any(target_arch = "wasm32", sanitize = "address"))]
        // SAFETY: delegated to `std::alloc::System`.
        unsafe {
            std::alloc::System.alloc(layout)
        }
        #[cfg(not(any(target_arch = "wasm32", sanitize = "address")))]
        {
            let Some(h) = self.heap_for(layout) else {
                return ptr::null_mut();
            };
            // SAFETY: as the impl comment says.
            unsafe {
                if h.is_null() {
                    mi_malloc_aligned(layout.size(), layout.align()).cast()
                } else {
                    mi_heap_malloc_aligned(h, layout.size(), layout.align()).cast()
                }
            }
        }
    }

    #[inline]
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        #[cfg(any(target_arch = "wasm32", sanitize = "address"))]
        // SAFETY: delegated to `std::alloc::System`.
        unsafe {
            std::alloc::System.alloc_zeroed(layout)
        }
        #[cfg(not(any(target_arch = "wasm32", sanitize = "address")))]
        {
            let Some(h) = self.heap_for(layout) else {
                return ptr::null_mut();
            };
            // SAFETY: as the impl comment says.
            unsafe {
                if h.is_null() {
                    mi_zalloc_aligned(layout.size(), layout.align()).cast()
                } else {
                    mi_heap_zalloc_aligned(h, layout.size(), layout.align()).cast()
                }
            }
        }
    }

    #[inline]
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        #[cfg(any(target_arch = "wasm32", sanitize = "address"))]
        // SAFETY: delegated to `std::alloc::System`.
        unsafe {
            std::alloc::System.dealloc(ptr, layout);
        }
        #[cfg(not(any(target_arch = "wasm32", sanitize = "address")))]
        {
            let _ = layout;
            // SAFETY: `ptr` is a live mimalloc block (contract).
            unsafe { mi_free(ptr.cast()) }
        }
    }

    #[inline]
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        #[cfg(any(target_arch = "wasm32", sanitize = "address"))]
        // SAFETY: delegated to `std::alloc::System`.
        unsafe {
            std::alloc::System.realloc(ptr, layout, new_size)
        }
        #[cfg(not(any(target_arch = "wasm32", sanitize = "address")))]
        {
            let Some(h) = self.heap_for(layout) else {
                return ptr::null_mut();
            };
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

/// Which pool slots a thread holds: from its [`attach_thread`] until the
/// thread ends ([`Departure`]), or until its guard drops if it no longer
/// has thread-locals then.
static TAKEN: [AtomicBool; MAX_THREADS] = [const { AtomicBool::new(false) }; MAX_THREADS];

/// No slot, in [`Departure`].
const NO_SLOT: usize = usize::MAX;

/// The slot of a thread that [detached](Attached) and has not ended yet,
/// [`NO_SLOT`] otherwise. Its destructor gives the slot back to the pool.
///
/// A thread's thread-locals are destroyed after its guard (a SAPI drops
/// the guard where its thread's function returns), and they free what
/// they hold then: a VM's stack, its interned strings, the extensions'
/// state, all blocks of the slot. php-src ZTS frees a thread's heap with
/// the thread, so nothing of it reaches another thread. Were the slot
/// back in the pool at the guard's drop, a thread that took it meanwhile
/// (php-server's replacement for a thread that panicked, started before
/// the old one has ended) would have those frees come off its own
/// request's `memory_get_usage()` and `memory_limit`. Destructors of
/// thread-locals run in the reverse order of their registration, and
/// [`attach_thread`] registers this one before the thread's VM exists:
/// it runs after every thread-local the VM made, so the slot comes back
/// with nothing of the thread left to free.
struct Departure(Cell<usize>);

impl Drop for Departure {
    fn drop(&mut self) {
        let slot = self.0.replace(NO_SLOT);
        if slot != NO_SLOT {
            TAKEN[slot].store(false, Release);
        }
    }
}

/// Set when the first thread attaches, never cleared: from then on frees
/// and reallocations are routed to the block's owner.
static THREADED: AtomicBool = AtomicBool::new(false);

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
    /// The calling thread's [`Departure`]. The allocator never reads it.
    static DEPARTING: Departure = const { Departure(Cell::new(NO_SLOT)) };
}

/// [`OWNED`] of a thread that owns no allocator `ThreadAlloc` serves it
/// from: an allocator nobody is served by, whose heap has no chunk, so the
/// free fast path asks it as any other and needs no test for it.
const NOT_OWNED: *const CountingAlloc<MiHeap> = &raw const NOBODY;

static NOBODY: CountingAlloc<MiHeap> = CountingAlloc::new(MiHeap::main());

/// [`OWNED`]: one TLS load.
#[inline(always)]
#[allow(clippy::inline_always)] // the one TLS load of every allocation and free
fn owned() -> *const CountingAlloc<MiHeap> {
    OWNED.with(Cell::get)
}

/// Whether the calling thread can allocate a small block
/// ([`heap::MAX_SMALL_SIZE`] bytes at most) without a new peak: then no
/// `memory_get_peak_usage()` tells whether a block about to be freed is
/// freed before it or after it. `false` when that isn't known.
#[inline(always)]
#[allow(clippy::inline_always)] // two loads and a compare in `ZEND_CONCAT`
#[must_use]
pub fn is_below_peak() -> bool {
    let a = owned();
    if ptr::eq(a, NOT_OWNED) {
        return false;
    }
    // SAFETY: `OWNED` is `current()`, a static.
    unsafe { &*a }.below_peak() >= heap::MAX_SMALL_SIZE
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
    OWNED.with(|o| o.set(now));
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
}

/// What serves the calling thread: [`ATTACHED`] and [`OWNED`].
#[derive(Clone, Copy)]
pub(crate) struct Served {
    attached: *const CountingAlloc<MiHeap>,
    owned: *const CountingAlloc<MiHeap>,
}

impl Served {
    /// By `alloc`, which the thread owns.
    pub(crate) fn by(alloc: &'static CountingAlloc<MiHeap>) -> Self {
        debug_assert!(alloc.is_owner());
        Served {
            attached: alloc,
            owned: alloc,
        }
    }

    /// The allocator.
    pub(crate) fn allocator(self) -> &'static CountingAlloc<MiHeap> {
        // SAFETY: `ATTACHED`'s, null or a static.
        unsafe { self.attached.as_ref() }.unwrap_or(&GLOBAL)
    }
}

/// Has the calling thread served as `served` says, by the other one of its
/// two allocators (its requests' and the kept heap); what served it before.
/// (Of what the thread was served by or [`Served::by`] an allocator it owns,
/// so that [`OWNED`]'s invariant holds.)
#[inline]
pub(crate) fn serve(served: Served) -> Served {
    // `OWNED` first, as elsewhere: it is `current()` or `NOT_OWNED`. (No
    // allocation comes between the two.)
    let owned = OWNED.with(|o| o.replace(served.owned));
    let attached = ATTACHED.with(|a| a.replace(served.attached));
    crate::counting::other_allocator();
    Served { attached, owned }
}

/// Makes the calling thread the owner of `kept`, the kept heap beside its
/// allocator `of`.
#[cold]
pub(crate) fn take_kept(kept: &CountingAlloc<MiHeap>, of: &CountingAlloc<MiHeap>) -> bool {
    if !kept.inner().own_heap_later() || !kept.bind_to_current_thread() {
        return false;
    }
    kept.take_hooks(of);
    // From now on a block may be another allocator's.
    THREADED.store(true, Release);
    true
}

/// The place of `alloc` in the pool; `None` of [`GLOBAL`].
pub(crate) fn pool_slot(alloc: &CountingAlloc<MiHeap>) -> Option<usize> {
    let offset = ptr::from_ref(alloc)
        .addr()
        .checked_sub(POOL.as_ptr().addr())?;
    let slot = offset / size_of::<CountingAlloc<MiHeap>>();
    (slot < MAX_THREADS).then_some(slot)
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
/// everything the VM allocates is the thread's, and so that the slot is
/// given back only once the thread's thread-locals are gone (they are
/// destroyed after the guard, and free what they hold). A thread that attaches again before it ends gets its
/// slot back. `None` when the thread is attached already, every slot is
/// taken, or mimalloc gives no heap.
pub fn attach_thread() -> Option<Attached> {
    if attached().is_some() {
        return None;
    }
    // The first use registers `DEPARTING`'s destructor, before any
    // thread-local of the VM to come. `Err` while the thread's
    // thread-locals are being destroyed: then the guard gives the slot
    // back itself.
    let kept = DEPARTING
        .try_with(|d| d.0.replace(NO_SLOT))
        .unwrap_or(NO_SLOT);
    let slot = if kept == NO_SLOT {
        TAKEN
            .iter()
            .position(|taken| taken.compare_exchange(false, true, AcqRel, Relaxed).is_ok())?
    } else {
        kept
    };
    let alloc = &POOL[slot];
    if !alloc.inner().own_heap() || !alloc.bind_to_current_thread() {
        TAKEN[slot].store(false, Release);
        return None;
    }
    ATTACHED.with(|s| s.set(ptr::from_ref(alloc)));
    // `current()` is `alloc` now, which the thread owns.
    refresh_owned();
    THREADED.store(true, Release);
    Some(Attached {
        slot,
        _thread: PhantomData,
    })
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
        crate::kept::thread_ends(self.slot);
        // `GLOBAL`, should this thread own it.
        refresh_owned();
        // The slot stays the thread's until the thread ends, when its
        // thread-locals have freed what they hold ([`Departure`]); at once
        // if they are being destroyed already.
        if DEPARTING.try_with(|d| d.0.set(self.slot)).is_err() {
            TAKEN[self.slot].store(false, Release);
        }
    }
}

/// The allocator that owns the live block `p` allocated with `layout`.
#[cold]
#[inline(never)]
fn owner_of(p: *mut u8, layout: Layout) -> &'static CountingAlloc<MiHeap> {
    if heap::may_serve(layout) && heap::is_heap_block(p) {
        #[allow(clippy::cast_ptr_alignment)] // the allocator's own address
        // SAFETY: a block of a live heap chunk, held by the caller.
        let home = unsafe { heap::chunk_home(p) }.cast::<CountingAlloc<MiHeap>>();
        // SAFETY: the allocator whose heap the chunk is of; `ThreadAlloc`'s
        // are statics.
        return unsafe { home.as_ref() }.unwrap_or(&GLOBAL);
    }
    if huge_map::serves(layout) {
        // SAFETY: a live huge block, which has a mapping of its own.
        let owner = unsafe { huge_map::owner(p) };
        return all()
            .chain(crate::kept::all())
            .find(|a| ptr::from_ref(*a).addr() == owner)
            .unwrap_or(&GLOBAL);
    }
    #[cfg(any(target_arch = "wasm32", sanitize = "address"))]
    {
        &GLOBAL
    }
    #[cfg(not(any(target_arch = "wasm32", sanitize = "address")))]
    {
        // SAFETY: `p` is a live mimalloc block; `mi_heap_main` is a plain
        // accessor.
        let (h, main) = unsafe { (mi_heap_of(p.cast()), mi_heap_main()) };
        if h == main {
            return &GLOBAL;
        }
        POOL.iter()
            .chain(crate::kept::all())
            .find(|a| a.inner().holds(h))
            .unwrap_or(&GLOBAL)
    }
}

/// Whether the calling thread's allocator `cur` owns the live block `p`.
#[inline]
fn owns(cur: &CountingAlloc<MiHeap>, p: *mut u8, layout: Layout) -> bool {
    if heap::may_serve(layout) && heap::is_heap_block(p) {
        // SAFETY: a block of a live heap chunk, held by the caller.
        return ptr::eq(unsafe { heap::chunk_heap(p) }, cur.heap_addr());
    }
    if huge_map::serves(layout) {
        // SAFETY: a live huge block, which has a mapping of its own.
        return unsafe { huge_map::owner(p) } == ptr::from_ref(cur).addr();
    }
    #[cfg(any(target_arch = "wasm32", sanitize = "address"))]
    {
        ptr::eq(cur, &raw const GLOBAL)
    }
    #[cfg(not(any(target_arch = "wasm32", sanitize = "address")))]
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

/// Freed blocks filled with a byte no live value starts with, so that a use
/// after the free shows (debug builds, [`poison_freed`]).
#[cfg(debug_assertions)]
mod poison {
    pub(super) static ON: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    pub(super) const BYTE: u8 = 0xa5;
}

/// Fills every block freed from now on with `0xa5` (debug builds).
#[cfg(debug_assertions)]
pub fn poison_freed() {
    poison::ON.store(true, Relaxed);
}

/// Whether the block at `ptr` is a script's, or would be if it was made now.
#[cfg(all(debug_assertions, target_os = "linux"))]
fn lists(ptr: *mut u8) -> bool {
    crate::of_scripts::lists() || crate::of_scripts::has(ptr)
}

#[cfg(all(debug_assertions, not(target_os = "linux")))]
fn lists(_: *mut u8) -> bool {
    false
}

// SAFETY: every block is served by one of the allocators of `all()` and
// freed or resized by the one that served it (the chunk header's allocator
// for a heap block, `owns` / `owner_of` otherwise: its chunk's heap, the
// owner a huge block's mapping records, or its mimalloc heap); a block
// moved to the calling thread's allocator is a fresh allocation of its
// own, the bytes copied, the old block freed by its owner.
unsafe impl GlobalAlloc for ThreadAlloc {
    #[inline]
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // `_emalloc` on `AG(mm_heap)`: one TLS load gives the heap the
        // thread owns, if any; no owner test follows.
        let a = owned();
        if !ptr::eq(a, NOT_OWNED) {
            // SAFETY: forwarded contract; `OWNED` is `current()`, a static
            // allocator the calling thread owns (its invariant).
            let p = unsafe { (*a).alloc_owned(layout, false) };
            #[cfg(all(debug_assertions, target_os = "linux"))]
            if crate::of_scripts::lists() {
                crate::of_scripts::made(p, layout);
            }
            return p;
        }
        // SAFETY: forwarded contract.
        unsafe { alloc_unowned(layout, false) }
    }

    #[inline]
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let a = owned();
        if !ptr::eq(a, NOT_OWNED) {
            // SAFETY: as in `alloc`.
            let p = unsafe { (*a).alloc_owned(layout, true) };
            #[cfg(all(debug_assertions, target_os = "linux"))]
            if crate::of_scripts::lists() {
                crate::of_scripts::made(p, layout);
            }
            return p;
        }
        // SAFETY: forwarded contract.
        unsafe { alloc_unowned(layout, true) }
    }

    #[inline]
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        #[cfg(all(debug_assertions, target_os = "linux"))]
        crate::of_scripts::freed(ptr);
        #[cfg(debug_assertions)]
        if poison::ON.load(Relaxed) {
            // SAFETY: the caller's block, which nothing uses any more.
            unsafe { ptr.write_bytes(poison::BYTE, layout.size()) };
        }
        // The commonest free: a small block of the heap the calling thread
        // owns. The bin and charged bytes come from `layout` (constant-folded
        // for fixed-size types like `ArrBox`, one L1-hot `SIZE_INFO` load for
        // dynamic small sizes), avoiding the `chunk->map[page]` and `BIN_SIZE`
        // loads on every free; the heap itself knows its chunks, so their
        // headers aren't read either.
        if let Some(info) = heap::small_layout_info(layout) {
            // SAFETY: `OWNED` is a static allocator.
            let a = unsafe { &*owned() };
            if a.holds_small(ptr) {
                // SAFETY: a heap that holds a chunk is not `NOT_OWNED`'s, so
                // by `OWNED`'s invariant the calling thread owns `a`; `ptr`
                // is a live small block of its heap whose bin is a pure
                // function of `layout`.
                unsafe { a.free_small_owned(ptr, info) };
                return;
            }
        }
        // SAFETY: forwarded contract.
        unsafe { dealloc_slow(ptr, layout) }
    }

    #[inline]
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        #[cfg(debug_assertions)]
        if poison::ON.load(Relaxed) || lists(ptr) {
            // Always moved, so that a pointer into the old block is seen (and
            // a block of a script is listed anew).
            // SAFETY: the caller's block and sizes.
            unsafe {
                let new = self.alloc(Layout::from_size_align_unchecked(new_size, layout.align()));
                if !new.is_null() {
                    ptr::copy_nonoverlapping(ptr, new, layout.size().min(new_size));
                    self.dealloc(ptr, layout);
                }
                return new;
            }
        }
        // As in `dealloc`: a small block of the heap the calling thread
        // owns, resized to a small size, without the accounting layers.
        if let Some(info) = heap::small_layout_info(layout) {
            // SAFETY: `OWNED` is a static allocator.
            let a = unsafe { &*owned() };
            if a.holds_small(ptr) {
                // SAFETY: `realloc`'s contract makes this a valid layout.
                let new_layout =
                    unsafe { Layout::from_size_align_unchecked(new_size, layout.align()) };
                // SAFETY: as in `dealloc`, `a` is the static allocator
                // the calling thread owns and `ptr` a live small block of
                // its heap of `layout`, whose info is `info`.
                let q = unsafe { a.realloc_small_owned(ptr, info, layout.size(), new_layout) };
                if !q.is_null() {
                    return q;
                }
            }
        }
        if !THREADED.load(Relaxed) {
            // SAFETY: as in `dealloc_slow`.
            return unsafe { GLOBAL.realloc(ptr, layout, new_size) };
        }
        let cur = current();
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
#[cold]
#[inline(never)]
unsafe fn dealloc_slow(ptr: *mut u8, layout: Layout) {
    #[cfg(all(debug_assertions, target_os = "linux"))]
    if crate::sealed::seals() {
        if let Some(heap) = crate::kept::my_place(owner_of(ptr, layout)) {
            // SAFETY: a block being freed.
            unsafe { crate::sealed::seal(heap, ptr, layout) };
            return;
        }
    }
    // Mostly a block of the thread's other heap: of its scripts while a
    // request runs, or of the request while a script is made. Or one of the
    // same heap, in a chunk whose place in `Heap::near` another has.
    if let Some(info) = heap::small_layout_info(layout) {
        if heap::is_heap_block(ptr) {
            #[allow(clippy::cast_ptr_alignment)] // the allocator's own address
            // SAFETY: a block of a live heap chunk, held by the caller, which
            // names its allocator: `ThreadAlloc`'s are statics.
            let home = unsafe {
                heap::chunk_home(ptr)
                    .cast::<CountingAlloc<MiHeap>>()
                    .as_ref()
            };
            if let Some(a) = home.filter(|a| a.is_owner()) {
                a.note_near(ptr);
                // SAFETY: as in `dealloc`: the thread owns `a`, whose block
                // of `layout` it is.
                unsafe { a.free_small_owned(ptr, info) };
                return;
            }
        }
    }
    if !THREADED.load(Relaxed) {
        // SAFETY: every block is `GLOBAL`'s while no thread attached.
        return unsafe { GLOBAL.dealloc_general(ptr, layout) };
    }
    let cur = current();
    let owner = if owns(cur, ptr, layout) {
        cur
    } else {
        crate::kept::other(cur)
            .filter(|o| owns(o, ptr, layout))
            .unwrap_or_else(|| owner_of(ptr, layout))
    };
    // SAFETY: `owner` served the block.
    unsafe { owner.dealloc(ptr, layout) }
}

#[cfg(all(test, not(any(target_arch = "wasm32", sanitize = "address"))))]
mod tests {
    use super::*;

    /// A heap's chunks don't need a mimalloc heap of the allocator's own, whose
    /// books take 200 KB; the first other block has it made.
    #[test]
    fn a_heap_of_its_own_waits_for_a_block_that_needs_it() {
        let inner = MiHeap::main();
        assert!(inner.own_heap_later() && inner.heap.load(Relaxed) == LATER);
        let other = Layout::from_size_align(1000, 256).expect("a layout");
        // SAFETY: the blocks are freed below with their layouts;
        // `mi_heap_of` and `mi_heap_main` are plain accessors of live blocks.
        unsafe {
            let chunk = inner.alloc(heap::CHUNK_LAYOUT);
            assert!(!chunk.is_null() && mi_heap_of(chunk.cast()) == mi_heap_main());
            assert_eq!(inner.heap.load(Relaxed), LATER);
            let block = inner.alloc(other);
            assert!(!block.is_null() && inner.holds(mi_heap_of(block.cast())));
            assert!(!inner.holds(mi_heap_of(chunk.cast())));
            assert!(inner.own_heap_later() && inner.own_heap());
            assert!(inner.holds(mi_heap_of(block.cast())));
            inner.dealloc(block, other);
            inner.dealloc(chunk, heap::CHUNK_LAYOUT);
        }
    }
}
