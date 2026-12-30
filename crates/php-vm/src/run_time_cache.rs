// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! The run-time cache of an op array (`RUN_TIME_CACHE(op_array)`), held by
//! one address, and what else a request writes of the op array.

use rustc_hash::FxHashMap;
use std::alloc::{alloc_zeroed, dealloc, handle_alloc_error, Layout};
use std::cell::{Cell, RefCell};
use std::ptr::NonNull;

/// What a request writes of an op array, but for the slots of its cache:
/// it stands right before the first of them, so that a request writes the
/// packed blocks and never the op array, whose memory holds kept code.
#[derive(Debug, Default)]
#[repr(C, align(8))]
pub struct RequestState {
    epoch: Cell<usize>,
    scope: Cell<usize>,
    code_scope: Cell<usize>,
    kept_from: Cell<u16>,
}

#[allow(clippy::inline_always)] // loads and stores of a word
impl RequestState {
    /// The request the cache was filled in
    /// ([`crate::zend_execute::request_epoch`]), 0 before the first: as C's
    /// run-time caches are, it is the request's alone (but for the slots
    /// from `kept_from` on), cleared when a frame of a new request enters
    /// it.
    #[inline(always)]
    pub fn epoch(&self) -> usize {
        self.epoch.get()
    }

    /// `scope`: the class the op array's `scope_lc` names, found once a
    /// request (a class stays in the class table until the request ends;
    /// cleared with the run-time cache); 0 while it is not known.
    #[inline(always)]
    pub fn scope(&self) -> usize {
        self.scope.get()
    }

    /// A file's code: the class scope the cache was filled in this request
    /// (its first includer's; 0 for none),
    /// [`crate::zend_execute::CODE_SCOPE_OPEN`] before its first run. A run
    /// from another scope has a cache of its own.
    #[inline(always)]
    pub fn code_scope(&self) -> usize {
        self.code_scope.get()
    }

    /// The number of the cache's first slot whose entry may stay for the
    /// next requests ([`crate::kept_cache`]): those from it on are not
    /// cleared when the cache was last filled under the same generation.
    /// With [`crate::zend_execute::KEPT_VOID`] added the next request clears
    /// them with the others, a site's entry being this one's only;
    /// [`crate::zend_execute::NO_KEPT`] when all are the request's.
    #[inline(always)]
    pub fn kept_from(&self) -> u16 {
        self.kept_from.get()
    }
}

/// The [`RequestState`] of a cache that has its block: the only way to
/// write to one.
#[derive(Clone, Copy, Debug)]
pub struct OwnState<'a>(&'a RequestState);

#[allow(clippy::inline_always)] // loads and stores of a word
impl OwnState<'_> {
    #[inline(always)]
    pub fn set_epoch(self, e: usize) {
        self.0.epoch.set(e);
    }
    #[inline(always)]
    pub fn set_scope(self, class: usize) {
        self.0.scope.set(class);
    }
    #[inline(always)]
    pub fn set_code_scope(self, class: usize) {
        self.0.code_scope.set(class);
    }
    #[inline(always)]
    pub fn set_kept_from(self, slot: u16) {
        self.0.kept_from.set(slot);
    }
}

#[allow(clippy::inline_always)] // loads and stores of a word
impl std::ops::Deref for OwnState<'_> {
    type Target = RequestState;

    #[inline(always)]
    fn deref(&self) -> &RequestState {
        self.0
    }
}

/// `cache_size` bytes of 8-byte slots (`alloc_cache_slot`'s stride on
/// 64-bit and 32-bit targets), cleared, and the [`RequestState`] before
/// them. The address is the first slot's (a frame's `run_time_cache`).
///
/// The cache of a function kept from one request to the next
/// ([`RunTimeCache::kept`]) has no block before the function's first call:
/// until then the address is that of [`NEVER`], a state no request ever
/// was in, which nothing may write to. That call gives it one in the
/// thread's [`Slab`]s, one after the other as functions are first called.
/// So the caches a page needs lie together, as C's do
/// (`zend_arena_alloc(&CG(arena), op_array->cache_size)`), and not each on
/// a page of memory of its own between what is only read; those of
/// functions never called take no memory.
#[repr(C)]
pub struct RunTimeCache {
    first: Cell<NonNull<Cell<u64>>>,
    slots: u32,
    /// [`RequestState::kept_from`] of a new block.
    kept_from: u16,
    /// Whether the block, once there, is one of [`Slab`]'s.
    in_slab: bool,
}

/// The words before the first slot.
const HEAD: usize = size_of::<RequestState>() / size_of::<u64>();

/// The state of the functions not called yet: all zero, in memory that
/// cannot be written.
static NEVER: [u64; HEAD + 1] = [0; HEAD + 1];

/// The words of one piece of memory [`Slab`] hands out.
const SLAB: usize = 8192;
/// Up to this many slots, dropped blocks are found without hashing.
const FEW: usize = 64;

/// Where the blocks of kept functions lie: the rest of the last piece, and
/// what dropped caches left, by their number of slots. The pieces stay for
/// the thread's life.
struct Slab {
    rest: &'static mut [u64],
    freed: [Vec<NonNull<Cell<u64>>>; FEW],
    freed_large: FxHashMap<usize, Vec<NonNull<Cell<u64>>>>,
}

thread_local! {
    static KEPT: RefCell<Slab> = RefCell::new(Slab {
        rest: &mut [],
        freed: [const { Vec::new() }; FEW],
        freed_large: FxHashMap::default(),
    });
}

impl Slab {
    fn freed(&mut self, slots: usize) -> &mut Vec<NonNull<Cell<u64>>> {
        match self.freed.get_mut(slots) {
            Some(few) => few,
            None => self.freed_large.entry(slots).or_default(),
        }
    }

    /// The first of `slots` empty slots, a state all zero before them.
    fn take(&mut self, slots: usize) -> NonNull<Cell<u64>> {
        let words = HEAD + slots;
        if let Some(p) = self.freed(slots).pop() {
            // SAFETY: the block of a dropped cache of that many slots.
            unsafe { p.cast::<u64>().sub(HEAD).write_bytes(0, words) };
            return p;
        }
        if self.rest.len() < words {
            self.rest = Box::leak(vec![0; SLAB.max(words)].into_boxed_slice());
        }
        let (block, rest) = std::mem::take(&mut self.rest).split_at_mut(words);
        self.rest = rest;
        // SAFETY: the slots begin after the block's head (behind its last
        // word, where there are none).
        unsafe { NonNull::from(block).cast::<u64>().add(HEAD).cast() }
    }
}

#[allow(clippy::inline_always)] // loads and stores of a word
impl RunTimeCache {
    fn waiting(slots: usize, kept_from: u16) -> Self {
        // SAFETY: the end of the state's words, inside the array.
        let first = unsafe { NonNull::from(&NEVER).cast::<u64>().add(HEAD).cast() };
        Self {
            first: Cell::new(first),
            slots: u32::try_from(slots).expect("a run-time cache's size"),
            kept_from,
            in_slab: true,
        }
    }

    /// A cache of `slots` empty slots, those from `kept_from` on for more
    /// than one request ([`RequestState::kept_from`]).
    #[must_use]
    #[allow(clippy::cast_ptr_alignment)] // allocated with the layout of words
    pub fn new(slots: usize, kept_from: u16) -> Self {
        let mut c = Self::waiting(slots, kept_from);
        if slots != 0 {
            let layout = c.layout();
            // SAFETY: the layout has a size (the state's at least); zeros
            // are slots and a state, which stands before the first slot.
            unsafe {
                let Some(p) = NonNull::new(alloc_zeroed(layout).cast::<u64>()) else {
                    handle_alloc_error(layout)
                };
                c.first.set(p.add(HEAD).cast());
            }
            c.in_slab = false;
            c.own_state().set_kept_from(kept_from);
        }
        c
    }

    /// [`Self::new`] for a function that stays for the next requests: it
    /// gets the slots when it is first called.
    #[must_use]
    pub fn kept(slots: usize, kept_from: u16) -> Self {
        Self::waiting(slots, kept_from)
    }

    /// What the request wrote of the op array; all zero before the
    /// function's first call.
    #[inline(always)]
    pub fn state(&self) -> &RequestState {
        // SAFETY: a state stands before the first slot of every block, and
        // is all of `NEVER`; a block stays as long as the cache.
        unsafe { self.first.get().cast::<RequestState>().sub(1).as_ref() }
    }

    /// [`Self::state`] to write to, in a block of the cache's own.
    #[inline(always)]
    pub fn own_state(&self) -> OwnState<'_> {
        if self.is_waiting() {
            self.take_block();
        }
        OwnState(self.state())
    }

    #[cold]
    #[inline(never)]
    fn take_block(&self) {
        let slots = self.slots();
        // (The pieces are the thread's: they outlive the scripts.)
        self.first.set(php_memlimit::lasting(|| {
            php_memlimit::persistent(|| KEPT.with_borrow_mut(|k| k.take(slots)))
        }));
        self.state().kept_from.set(self.kept_from);
    }

    #[inline(always)]
    fn is_waiting(&self) -> bool {
        std::ptr::eq(self.first.get().as_ptr().cast(), &raw const NEVER[HEAD])
    }

    /// The address of the first slot: a frame's `run_time_cache`, once the
    /// cache is this request's, and what a closure's copy of an op array
    /// shares with its declaration.
    #[inline(always)]
    pub fn first(&self) -> *mut Cell<u64> {
        self.first.get().as_ptr()
    }

    /// The number of slots, there already or not.
    #[inline(always)]
    #[must_use]
    pub fn slots(&self) -> usize {
        self.slots as usize
    }

    /// The first slot whose entry may stay, as the compiler numbered them
    /// ([`RequestState::kept_from`]).
    #[must_use]
    pub fn first_kept(&self) -> u16 {
        self.kept_from
    }

    /// The bytes of a block, its state's and its slots'.
    fn layout(&self) -> Layout {
        Layout::array::<u64>(HEAD + self.slots()).expect("a run-time cache's size")
    }

    /// Clears the first `n` slots, for the function's first call in a
    /// request. Where `n` is 0, as mostly, the slots, long out of the
    /// processor's cache, are only asked for, and the call goes on to its
    /// first op while they come.
    ///
    /// # Safety
    /// The cache has its block, of `n` slots at least.
    #[inline]
    pub(crate) unsafe fn clear_first(&self, n: usize) {
        let first = self.first();
        php_runtime::hint::prefetch(first);
        php_runtime::hint::prefetch(first.wrapping_add(n));
        for i in 0..n {
            // SAFETY: the caller's.
            unsafe { (*first.add(i)).set(0) };
        }
    }
}

impl Default for RunTimeCache {
    fn default() -> Self {
        Self::waiting(0, crate::zend_execute::NO_KEPT)
    }
}

impl std::ops::Deref for RunTimeCache {
    type Target = [Cell<u64>];

    #[inline]
    fn deref(&self) -> &[Cell<u64>] {
        self.own_state();
        // SAFETY: that many slots are there as long as the cache is.
        unsafe { std::slice::from_raw_parts(self.first(), self.slots()) }
    }
}

impl Drop for RunTimeCache {
    fn drop(&mut self) {
        if self.is_waiting() {
            return;
        }
        if self.in_slab {
            // (Nothing to do when the thread ends: its pieces stay.)
            let _ = KEPT.try_with(|k| {
                let give = || k.borrow_mut().freed(self.slots()).push(self.first.get());
                php_memlimit::lasting(|| php_memlimit::persistent(give));
            });
        } else {
            // SAFETY: `new` made the block, with this layout.
            unsafe {
                let block = self.first.get().cast::<u64>().sub(HEAD);
                dealloc(block.as_ptr().cast(), self.layout());
            }
        }
    }
}

impl std::fmt::Debug for RunTimeCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "RunTimeCache({})", self.slots())
    }
}

#[cfg(test)]
mod tests {
    use super::{RunTimeCache, HEAD};

    #[test]
    fn a_cache_has_the_slots_it_was_made_with() {
        for n in [0, 1, 7, 1000] {
            let c = RunTimeCache::new(n, 5);
            assert_eq!((c.len(), c.is_empty()), (n, n == 0));
            assert!(c.iter().all(|s| s.get() == 0));
            c.iter().for_each(|s| s.set(u64::MAX));
            let s = c.state();
            assert_eq!((c.len(), s.epoch(), s.scope(), s.kept_from()), (n, 0, 0, 5));
        }
    }

    #[test]
    fn a_kept_cache_gets_its_slots_when_it_is_first_written_to() {
        let sizes = [3, 0, 1, 8191, 8192, 20_000, 3, 0];
        let made = sizes.map(|n| RunTimeCache::kept(n, 1));
        for (c, n) in made.iter().zip(sizes) {
            assert_eq!((c.slots(), c.state().epoch(), c.is_waiting()), (n, 0, true));
        }
        for (i, (c, n)) in made.iter().zip(sizes).enumerate() {
            c.own_state().set_scope(i + 1);
            c.own_state().set_epoch(7);
            assert_eq!((c.len(), c.is_waiting()), (n, false));
            assert!(c.iter().all(|s| s.get() == 0));
            c.iter().for_each(|s| s.set(u64::MAX));
        }
        for (i, (c, n)) in made.iter().zip(sizes).enumerate() {
            let s = c.state();
            assert_eq!((s.scope(), s.epoch(), s.kept_from()), (i + 1, 7, 1));
            assert!(c.len() == n && c.iter().all(|s| s.get() == u64::MAX));
        }
    }

    #[test]
    fn kept_caches_lie_together_and_a_dropped_ones_block_serves_again() {
        for n in [5, 0, 100] {
            let make = |slots| RunTimeCache::kept(slots, 2);
            let (a, unused, b) = (make(n), make(n), make(n + 2));
            a.own_state().set_scope(9);
            b.own_state();
            assert_eq!(b.first() as usize - a.first() as usize, (HEAD + n) * 8);
            assert!(unused.is_waiting());
            a.iter().for_each(|s| s.set(9));
            let was = a.first();
            drop((a, unused));
            let (other, again) = (make(n + 1), make(n));
            other.own_state();
            again.own_state();
            assert_eq!(again.first(), was);
            assert_eq!((again.state().scope(), again.state().kept_from()), (0, 2));
            assert!(again.iter().all(|s| s.get() == 0));
        }
    }
}
