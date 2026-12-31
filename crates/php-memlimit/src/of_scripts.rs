// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! For builds with debug assertions: the blocks the thread made in
//! [`kept`](crate::kept()) for its scripts and has not freed, one by one, so
//! that a restart can tell whether one is left. The kept heap's own count
//! can't: it has the thread's tables and caches, too, and they come and go.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

/// Blocks by address, open addressing, in memory of the C library's: what is
/// listed is the program's allocator itself.
#[derive(Clone, Copy)]
struct Table {
    /// Address and charged size; address 0: free. The slot of a block that was
    /// freed keeps the address, with size 0: the next block there takes the
    /// slot again. (With a mark in its place the block would get another slot
    /// each time, and the search for it pass all the marks before.)
    slots: *mut (usize, usize),
    /// A power of two, or 0.
    len: usize,
    /// The slots that are not 0.
    taken: usize,
    /// The bytes of the blocks listed.
    bytes: usize,
}

const EMPTY: Table = Table {
    slots: std::ptr::null_mut(),
    len: 0,
    taken: 0,
    bytes: 0,
};

thread_local! {
    static TABLE: Cell<Table> = const { Cell::new(EMPTY) };
    /// Whether what is made in the kept heap now is a script's.
    static LISTS: Cell<bool> = const { Cell::new(false) };
}

/// Runs `f`; what it makes in the kept heap is a script's, or is not.
pub(crate) fn listing<R>(on: bool, f: impl FnOnce() -> R) -> R {
    struct Back(bool);
    impl Drop for Back {
        fn drop(&mut self) {
            LISTS.with(|l| l.set(self.0));
        }
    }
    let _back = Back(LISTS.with(|l| l.replace(on)));
    f()
}

/// Whether a block made now is to be [listed](made).
pub(crate) fn lists() -> bool {
    LISTS.try_with(Cell::get).unwrap_or(false) && crate::kept::in_kept()
}

/// The blocks listed, which then are no more.
pub(crate) fn told() -> Vec<(usize, usize)> {
    let t = TABLE.replace(EMPTY);
    // (Made while the list is empty: no block of it is taken off meanwhile.)
    // SAFETY: `len` slots.
    let slots = (0..t.len).map(|i| unsafe { *t.slots.add(i) });
    let blocks = slots.filter(|b| b.1 != 0).collect();
    // SAFETY: the table's memory, which nothing has any more.
    unsafe { t.free() };
    blocks
}

/// The thread gives up its heaps.
pub(crate) fn thread_ends() {
    let t = TABLE.replace(EMPTY);
    // SAFETY: the table's memory, which nothing has any more.
    unsafe { t.free() };
}

/// Lists the block `ptr` of `layout`, if one was made.
#[cold]
pub(crate) fn made(ptr: *mut u8, layout: Layout) {
    if ptr.is_null() {
        return;
    }
    let mut t = TABLE.get();
    if (t.taken + 1) * 2 > t.len {
        t = t.larger();
    }
    let size = crate::heap::charge(layout.size(), layout.align());
    // SAFETY: a slot of the table, which has free ones.
    unsafe {
        let slot = t.find(ptr.addr());
        t.taken += usize::from((*slot).0 == 0);
        *slot = (ptr.addr(), size);
    }
    t.bytes += size;
    TABLE.set(t);
}

/// Takes the block at `ptr`, which is freed, off the list if it is on it.
#[inline]
pub(crate) fn freed(ptr: *mut u8) {
    if TABLE.get().bytes != 0 {
        take_off(ptr);
    }
}

#[cold]
fn take_off(ptr: *mut u8) {
    let mut t = TABLE.get();
    // SAFETY: a slot of the table.
    unsafe {
        let slot = t.find(ptr.addr());
        if (*slot).1 != 0 {
            t.bytes -= (*slot).1;
            (*slot).1 = 0;
            TABLE.set(t);
        }
    }
}

/// Whether the block at `ptr` is listed.
pub(crate) fn has(ptr: *mut u8) -> bool {
    let t = TABLE.get();
    // SAFETY: a slot of the table.
    t.bytes != 0 && unsafe { (*t.find(ptr.addr())).1 != 0 }
}

impl Table {
    fn layout(len: usize) -> Layout {
        Layout::array::<(usize, usize)>(len).expect("a table that fits in memory")
    }

    /// The slot of the block at `at`, or a free one for it.
    ///
    /// # Safety
    ///
    /// The table has memory, and a slot that is 0.
    unsafe fn find(&self, at: usize) -> *mut (usize, usize) {
        let mask = self.len - 1;
        let mut i = ((at >> 3).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 20) & mask;
        loop {
            // SAFETY: below the length.
            let slot = unsafe { self.slots.add(i) };
            // SAFETY: as above.
            let there = unsafe { (*slot).0 };
            if there == at || there == 0 {
                return slot;
            }
            i = (i + 1) & mask;
        }
    }

    /// This one's blocks in a table with room for more.
    // The slots are allocated with their own alignment.
    #[allow(clippy::cast_ptr_alignment)]
    fn larger(self) -> Table {
        // SAFETY: `len` slots.
        let old = (0..self.len).map(|i| unsafe { *self.slots.add(i) });
        let live = old.clone().filter(|b| b.1 != 0);
        let taken = live.clone().count();
        let len = (taken * 4).next_power_of_two().max(1 << 12);
        // SAFETY: not of size 0.
        let slots = unsafe { System.alloc_zeroed(Self::layout(len)) }.cast::<(usize, usize)>();
        assert!(!slots.is_null(), "no memory for the list of kept blocks");
        let t = Table {
            slots,
            len,
            taken,
            bytes: self.bytes,
        };
        for b in live {
            // SAFETY: the new table has room.
            unsafe { *t.find(b.0) = b };
        }
        // SAFETY: nothing has the old one any more.
        unsafe { self.free() };
        t
    }

    /// # Safety
    ///
    /// The table is not used any more.
    unsafe fn free(self) {
        if self.len != 0 {
            // SAFETY: allocated with this layout.
            unsafe { System.dealloc(self.slots.cast(), Self::layout(self.len)) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An address that is used again and again takes one slot, and a search
    /// doesn't pass one for each time it was used: the test
    /// `ext/opcache/tests/gh24319_001.phpt` went through 1,100 a block.
    #[test]
    fn a_block_at_an_address_used_before_takes_its_slot_again() {
        let layout = Layout::from_size_align(320, 8).unwrap();
        let at = |i: usize| std::ptr::without_provenance_mut(0x7f00_0020_0000 + i * 320);
        made(at(0), layout);
        for _ in 0..1_000 {
            made(at(1), layout);
            assert!(has(at(1)));
            freed(at(1));
            assert!(!has(at(1)));
        }
        assert_eq!(TABLE.get().taken, 2);
        assert_eq!(told(), [(at(0).addr(), 320)]);
    }

    /// Blocks stay listed when the table grows, freed ones don't come back.
    #[test]
    fn a_larger_table_has_the_blocks_that_are_left() {
        let layout = Layout::from_size_align(48, 8).unwrap();
        let at = |i: usize| std::ptr::without_provenance_mut(0x7f00_0020_0000 + i * 48);
        for i in 0..20_000 {
            made(at(i), layout);
            if i % 4 != 0 {
                freed(at(i));
            }
        }
        assert!((0..20_000).all(|i| has(at(i)) == (i % 4 == 0)));
        let mut left = told();
        left.sort_unstable();
        assert_eq!(left.len(), 5_000);
        assert_eq!(left[1], (at(4).addr(), 48));
        assert!(!has(at(4)));
    }
}
