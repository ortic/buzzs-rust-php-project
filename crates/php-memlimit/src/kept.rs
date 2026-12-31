// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! The *kept heap*: where a PHP thread has what it keeps of its scripts
//! from one request to the next (decoded or compiled code, literal arrays,
//! linked classes), apart from what its requests allocate.
//!
//! In php-src all of that lies in opcache's segment, which a restart of the
//! cache empties as a whole. Here each thread has its own, made of ordinary
//! `Rc`s and `Box`es. In one heap with the requests' blocks it is what
//! keeps their memory apart: a run of a request's blocks with one kept block
//! in it never goes back, and once a restart gave the old scripts up, the
//! new ones filled the holes and the rest stayed.
//!
//! So every allocator that serves a thread has a second one beside it.
//! [`kept`] makes that the calling thread's while a closure runs. Nothing
//! else changes: a block goes back to the allocator that served it (its
//! chunk's header or its mimalloc heap names it, as with several PHP
//! threads, see `threads.rs`), so an allocation or a free of a request
//! tests nothing more than before.
//!
//! What is made in [`kept`] and lasts longer than the scripts (a table of
//! the thread's that grows) belongs in [`lasting`]. By mistake it only holds
//! memory: a restart ([`kept_restart`]) gives back what is free. A build with
//! debug assertions makes the memory of what was given up unreadable for
//! good (`sealed.rs`).

use crate::counting::CountingAlloc;
use crate::threads::{self, current, MiHeap, Served, MAX_THREADS};
use std::cell::Cell;

/// The kept heaps: of [`GLOBAL`](crate::GLOBAL), then of the pool's
/// allocators.
static KEPT: [CountingAlloc<MiHeap>; MAX_THREADS + 1] =
    [const { CountingAlloc::new(MiHeap::main()) }; MAX_THREADS + 1];

thread_local! {
    /// In [`kept`]: what served the thread before.
    static FROM: Cell<Option<Served>> = const { Cell::new(None) };
    /// In [`kept_compile`]: what the kept heap counts of the request's.
    static LENT: Cell<Option<crate::counting::Lent>> = const { Cell::new(None) };
}

/// The kept heap beside `ordinary`.
fn beside(ordinary: &CountingAlloc<MiHeap>) -> &'static CountingAlloc<MiHeap> {
    &KEPT[threads::pool_slot(ordinary).map_or(0, |slot| slot + 1)]
}

/// The calling thread's allocator for its requests.
fn ordinary() -> &'static CountingAlloc<MiHeap> {
    FROM.with(Cell::get).map_or_else(current, Served::allocator)
}

/// The calling thread's kept heap, if it has one already.
fn mine() -> Option<&'static CountingAlloc<MiHeap>> {
    Some(beside(ordinary())).filter(|k| k.is_owner())
}

/// The other allocator of the calling thread, which `cur` serves now.
pub(crate) fn other(cur: &CountingAlloc<MiHeap>) -> Option<&'static CountingAlloc<MiHeap>> {
    match FROM.with(Cell::get) {
        Some(from) => Some(from.allocator()),
        None => Some(beside(cur)).filter(|k| k.is_owner()),
    }
}

/// All kept heaps ([`threads`] looks for the one that served a block).
pub(crate) fn all() -> impl Iterator<Item = &'static CountingAlloc<MiHeap>> {
    KEPT.iter()
}

/// The thread of the pool's allocator `slot` ends.
pub(crate) fn thread_ends(slot: usize) {
    #[cfg(all(debug_assertions, target_os = "linux"))]
    crate::of_scripts::thread_ends();
    KEPT[slot + 1].unbind_current_thread();
}

/// The thread is served by its kept heap until this is dropped.
struct Within {
    /// Whether this one switched.
    switched: bool,
}

impl Within {
    fn new() -> Self {
        let switched = FROM.with(Cell::get).is_none() && Self::switch();
        Within { switched }
    }

    fn switch() -> bool {
        let cur = current();
        // (A thread without a heap of its own, or whose allocations an
        // observer is told about, goes on as it is.)
        if !cur.is_owner() {
            return false;
        }
        let kept = beside(cur);
        if !kept.is_owner() && !threads::take_kept(kept, cur) {
            return false;
        }
        FROM.with(|f| f.set(Some(threads::serve(Served::by(kept)))));
        true
    }
}

impl Drop for Within {
    fn drop(&mut self) {
        if self.switched {
            if let Some(from) = FROM.with(Cell::take) {
                threads::serve(from);
            }
        }
    }
}

/// Runs `f`, whose allocations are kept beyond the request with a script and
/// given up with it: they come from the thread's kept heap, and
/// `memory_get_usage()` and the limit do not count them (`zend_shared_alloc`).
///
/// Run no code of a script in `f`, unless in [`lasting`].
pub fn kept<R>(f: impl FnOnce() -> R) -> R {
    let _within = Within::new();
    of_a_script(true, f)
}

/// Runs `f`; what it makes in the kept heap is a script's, or lasts longer. (A
/// build with debug assertions lists the blocks of scripts, `of_scripts.rs`.)
#[inline(always)]
#[allow(clippy::inline_always)] // Nothing but the call of `f` in a release build.
fn of_a_script<R>(is: bool, f: impl FnOnce() -> R) -> R {
    #[cfg(all(debug_assertions, target_os = "linux"))]
    return crate::of_scripts::listing(is, f);
    #[cfg(not(all(debug_assertions, target_os = "linux")))]
    {
        let _ = is;
        f()
    }
}

/// [`kept`], for compiling: C compiles in the request's memory before the
/// script goes to the segment. So `memory_limit` holds for what `f` allocates
/// on top of what the request has, and the peak counts it.
pub fn kept_compile<R>(f: impl FnOnce() -> R) -> R {
    let of = current();
    let within = Within::new();
    if !within.switched {
        return f();
    }
    // (Ends before `within`.)
    let _account = Account::new(current(), of);
    of_a_script(true, f)
}

/// While this lives, `kept` counts on top of what `of` has ([`LENT`]).
struct Account {
    kept: &'static CountingAlloc<MiHeap>,
    of: &'static CountingAlloc<MiHeap>,
}

impl Account {
    fn new(kept: &'static CountingAlloc<MiHeap>, of: &'static CountingAlloc<MiHeap>) -> Self {
        LENT.with(|l| l.set(Some(kept.borrow_account(of))));
        Account { kept, of }
    }
}

impl Drop for Account {
    fn drop(&mut self) {
        if let Some(lent) = LENT.with(Cell::take) {
            self.kept.return_account(self.of, &lent);
        }
    }
}

/// Runs `f`, within [`kept_compile`] perhaps, as the request's, which counts
/// what it allocates: for what a compile makes that is not the script's. The
/// syntax tree is that: it goes when the request goes on with the script, and
/// the request then uses its memory.
pub fn as_request<R>(f: impl FnOnce() -> R) -> R {
    struct Again(
        &'static CountingAlloc<MiHeap>,
        &'static CountingAlloc<MiHeap>,
    );
    impl Drop for Again {
        fn drop(&mut self) {
            LENT.with(|l| l.set(Some(self.0.borrow_account(self.1))));
        }
    }
    let lent = if in_kept() {
        LENT.with(Cell::take)
    } else {
        None
    };
    let Some(lent) = lent else {
        return lasting(f);
    };
    let again = Again(current(), ordinary());
    again.0.return_account(again.1, &lent);
    lasting(f)
}

/// Whether the calling thread is in [`kept`].
#[inline]
pub fn in_kept() -> bool {
    FROM.with(Cell::get).is_some()
}

/// Runs `f`, within [`kept`] perhaps, as outside of it: for what lasts as
/// long as the thread, and for code of a script.
#[inline]
pub fn lasting<R>(f: impl FnOnce() -> R) -> R {
    struct Without(Served, Served);
    impl Drop for Without {
        fn drop(&mut self) {
            threads::serve(self.1);
            FROM.with(|f| f.set(Some(self.0)));
        }
    }
    let Some(from) = FROM.with(Cell::take) else {
        return f();
    };
    let _without = Without(from, threads::serve(from));
    f()
}

/// Runs `f`, whose allocations are a cache's of the thread (`pemalloc` in C):
/// `memory_get_usage()` does not count them. A thread that has a kept heap puts
/// them there at once. Among a request's blocks a few of them would hold many
/// pages, all of which [`adopt_what_lasts`] would then take over. What drops
/// them does so in here too.
///
/// As in [`kept`], run no code of a script in `f`.
pub fn cached<R>(f: impl FnOnce() -> R) -> R {
    at_once(f).unwrap_or_else(|f| lasting(|| crate::persistent(f)))
}

/// [`cached`] for what a script or an internal function has made of itself when
/// it is first needed: without a kept heap the request pays for it.
pub fn with_script<R>(f: impl FnOnce() -> R) -> R {
    at_once(f).unwrap_or_else(|f| f())
}

/// Runs `f` in the thread's kept heap, if it has one. What it makes there is no
/// script's.
fn at_once<R, F: FnOnce() -> R>(f: F) -> Result<R, F> {
    // (In `kept_compile` the request pays for what the kept heap serves.)
    let lent = LENT.with(Cell::take);
    let pays = lent.is_some();
    LENT.with(|l| l.set(lent));
    if pays || mine().is_none() {
        return Err(f);
    }
    let _within = Within::new();
    if !in_kept() {
        return Err(f);
    }
    Ok(of_a_script(false, f))
}

/// The bytes in use in the thread's kept heap.
pub fn kept_usage() -> usize {
    let usage = mine().map_or(0, CountingAlloc::raw_usage);
    #[cfg(all(debug_assertions, target_os = "linux"))]
    let usage = usage - mine().map_or(0, |k| crate::sealed::bytes(place(k)));
    usage
}

/// Gives what is free in the thread's kept heap back to the system, after `f`
/// dropped everything of the scripts the thread knows. A build with debug
/// assertions makes what `f` frees unreadable for good instead, and can tell
/// [what is left](left_of_scripts).
pub fn kept_restart(f: impl FnOnce()) {
    debug_assert!(!in_kept());
    #[cfg(all(debug_assertions, target_os = "linux"))]
    crate::sealed::sealing(f);
    #[cfg(not(all(debug_assertions, target_os = "linux")))]
    f();
    if let Some(heap) = mine() {
        heap.give_back();
        heap.inner().collect();
    }
}

/// The blocks made in [`kept`] that something still has, address and size,
/// each told once. Only a build with debug assertions for Linux knows any.
#[must_use]
pub fn left_of_scripts() -> Vec<(usize, usize)> {
    #[cfg(all(debug_assertions, target_os = "linux"))]
    return crate::of_scripts::told();
    #[cfg(not(all(debug_assertions, target_os = "linux")))]
    Vec::new()
}

/// The file [`tell_left_of_requests`] names.
#[cfg(debug_assertions)]
static LEFT: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

/// From here on every request that ends in a thread with a kept heap adds a
/// line to `file` for each block it leaves among its own: the size and what is
/// readable of its first bytes; then `end`. Such a block costs the
/// [start on an empty heap](crate::heap::Heap::request_ends).
#[cfg(debug_assertions)]
pub fn tell_left_of_requests(file: std::path::PathBuf) {
    let _ = LEFT.set(file);
}

/// The lines of [`tell_left_of_requests`], if it was asked for.
#[cfg(debug_assertions)]
pub(crate) fn tell_left() {
    use std::io::Write;
    let Some(file) = LEFT.get() else { return };
    let ends = current();
    // (Whatever this makes is made in the kept heap.)
    let _ = at_once(|| {
        let mut text = String::new();
        ends.blocks_in_use(|block, size| {
            // SAFETY: a block of `size` bytes in use in the thread's heap.
            // What its owner did not write yet are the bytes of an earlier one.
            let bytes = unsafe { std::slice::from_raw_parts(block, size.min(160)) };
            let shown = bytes.iter().filter(|b| b.is_ascii_graphic() || **b == b' ');
            text.push_str(&size.to_string());
            text.push(' ');
            text.extend(shown.map(|b| char::from(*b)));
            text.push('\n');
        });
        text.push_str("end\n");
        let to = std::fs::File::options()
            .create(true)
            .append(true)
            .open(file);
        let _ = to.and_then(|mut to| to.write_all(text.as_bytes()));
    });
}

/// Whether the buffer of `v` lies among the blocks of the thread's requests
/// though the thread has a kept heap: what lasts is made anew then, there.
pub fn is_of_requests<T>(v: &Vec<T>) -> bool {
    use crate::heap;
    if v.capacity() == 0 || size_of::<T>() == 0 || mine().is_none() {
        return false;
    }
    let block = v.as_ptr().cast::<u8>();
    // SAFETY: a live block of a heap's chunk.
    heap::is_heap_block(block) && unsafe { heap::chunk_heap(block) } == ordinary().heap_addr()
}

/// The place of `alloc` among the kept heaps, if it is the thread's.
#[cfg(all(debug_assertions, target_os = "linux"))]
pub(crate) fn my_place(alloc: &CountingAlloc<MiHeap>) -> Option<usize> {
    mine().filter(|k| std::ptr::eq(*k, alloc)).map(place)
}

/// The place of the kept heap `kept` among them.
#[cfg(all(debug_assertions, target_os = "linux"))]
fn place(kept: &CountingAlloc<MiHeap>) -> usize {
    let at = std::ptr::from_ref(kept).addr() - KEPT.as_ptr().addr();
    at / size_of::<CountingAlloc<MiHeap>>()
}

/// What the thread's requests left in use among their blocks (tables that
/// last, caches) becomes the kept heap's, so that the next request has a heap
/// without a block in it, as in C ([`Heap::request_ends`]). What is free in the
/// kept heap goes back to the system then: most of the pages that come with
/// those blocks, and what earlier ones among them left.
///
/// [`Heap::request_ends`]: crate::heap::Heap::request_ends
pub(crate) fn adopt_what_lasts() {
    let cur = current();
    if in_kept() || !cur.is_owner() || cur.is_observing() {
        return;
    }
    let kept = beside(cur);
    if kept.is_owner() || threads::take_kept(kept, cur) {
        kept.adopt_blocks(cur);
        kept.give_back();
    }
}

/// [`CountingAlloc::settle`] of the kept heap at a request's end; `loaded` if
/// this is the first that loaded no script after one that did.
pub(crate) fn settle(loaded: bool) -> bool {
    mine().is_some_and(|k| {
        let settled = k.settle(loaded);
        if settled {
            k.inner().collect();
        }
        settled
    })
}
