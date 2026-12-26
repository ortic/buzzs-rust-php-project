// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! The run-time cache of an op array (`RUN_TIME_CACHE(op_array)`), held by
//! one word: what a function's first call of a request reads and writes of
//! its op array fits in one cache line that way.

use std::alloc::{alloc_zeroed, dealloc, handle_alloc_error, Layout};
use std::cell::Cell;
use std::ptr::NonNull;

/// `cache_size` bytes of 8-byte slots (`alloc_cache_slot`'s stride on
/// 64-bit and 32-bit targets), cleared. The pointer is the first slot's (a
/// frame's `run_time_cache`, and what generated code loads); the word
/// before it is their number.
pub struct RunTimeCache(NonNull<Cell<u64>>);

/// The number of an empty cache's slots, and the end of them.
static EMPTY: [u64; 2] = [0; 2];

impl RunTimeCache {
    /// A cache of `slots` empty slots.
    #[must_use]
    #[allow(clippy::cast_ptr_alignment)] // allocated with the layout of words
    pub fn new(slots: usize) -> Self {
        if slots == 0 {
            return Self::default();
        }
        let layout = Self::layout(slots);
        // SAFETY: the layout has a size (the number's word at least); zeros
        // are slots, and the block has a word before the first of them.
        unsafe {
            let Some(p) = NonNull::new(alloc_zeroed(layout).cast::<u64>()) else {
                handle_alloc_error(layout)
            };
            p.write(slots as u64);
            Self(p.add(1).cast())
        }
    }

    fn layout(slots: usize) -> Layout {
        Layout::array::<u64>(slots + 1).expect("a run-time cache's size")
    }

    #[inline]
    #[allow(clippy::cast_possible_truncation)] // a `usize` was put there
    fn slots(&self) -> usize {
        // SAFETY: the number stands before the first slot.
        unsafe { self.0.cast::<u64>().sub(1).read() as usize }
    }
}

impl RunTimeCache {
    /// Clears the first `n` slots, for the function's first call in a
    /// request. Their number is not read: where `n` is 0, as mostly, the
    /// slots, long out of the cache, are only asked for, and the call goes
    /// on to its first op while they come.
    ///
    /// # Safety
    /// The cache has `n` slots at least.
    #[inline]
    pub(crate) unsafe fn clear_first(&self, n: usize) {
        let first = self.0.as_ptr();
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
        // (No slot of it is ever written: it has none.)
        Self(NonNull::from(&EMPTY[1]).cast())
    }
}

impl std::ops::Deref for RunTimeCache {
    type Target = [Cell<u64>];

    #[inline]
    fn deref(&self) -> &[Cell<u64>] {
        // SAFETY: that many slots are there as long as the cache is.
        unsafe { std::slice::from_raw_parts(self.0.as_ptr(), self.slots()) }
    }
}

impl Drop for RunTimeCache {
    fn drop(&mut self) {
        let slots = self.slots();
        if slots != 0 {
            // SAFETY: `new` made the block, with this layout.
            unsafe {
                dealloc(
                    self.0.cast::<u64>().sub(1).as_ptr().cast(),
                    Self::layout(slots),
                );
            };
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
    use super::RunTimeCache;

    #[test]
    fn a_cache_has_the_slots_it_was_made_with() {
        for n in [0, 1, 7, 1000] {
            let c = RunTimeCache::new(n);
            assert_eq!((c.len(), c.is_empty()), (n, n == 0));
            assert!(c.iter().all(|s| s.get() == 0));
            c.iter().for_each(|s| s.set(u64::MAX));
            assert_eq!(c.len(), n);
        }
    }
}
