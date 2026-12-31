// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! For builds with debug assertions: what a restart frees of the
//! [kept heap](crate::kept) becomes unreadable and is never handed out
//! again, so that whatever still used it ends the process there.

use std::cell::Cell;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

use crate::threads::MAX_THREADS;

thread_local! {
    /// In [`kept_restart`](crate::kept_restart).
    static SEALS: Cell<bool> = const { Cell::new(false) };
}

/// What the sealed blocks count in each kept heap, which has them in use: also
/// for the next thread that has the heap.
static BYTES: [AtomicUsize; MAX_THREADS + 1] = [const { AtomicUsize::new(0) }; MAX_THREADS + 1];

/// Whether the thread's kept blocks are sealed instead of freed.
pub(crate) fn seals() -> bool {
    SEALS.with(Cell::get)
}

/// Runs `f` with [`seals`].
pub(crate) fn sealing(f: impl FnOnce()) {
    struct End;
    impl Drop for End {
        fn drop(&mut self) {
            SEALS.with(|s| s.set(false));
        }
    }
    let _end = End;
    SEALS.with(|s| s.set(true));
    f();
}

/// What sealed blocks count in the kept heap `heap` (its place among them).
pub(crate) fn bytes(heap: usize) -> usize {
    BYTES[heap].load(Relaxed)
}

/// In the place of a free: fills the block with a pattern, as an address
/// nobody's, and makes the whole pages in it unreadable. (The kernel has a
/// limit of mappings, 65,530 by default: past a part of them the pattern has
/// to do.)
///
/// # Safety
///
/// A block of the thread's kept heap `heap`, never to be used again.
pub(crate) unsafe fn seal(heap: usize, block: *mut u8, layout: std::alloc::Layout) {
    static REGIONS: AtomicUsize = AtomicUsize::new(0);
    let size = crate::heap::charge(layout.size(), layout.align());
    BYTES[heap].fetch_add(size, Relaxed);
    let page = crate::limit::PAGE_SIZE;
    let from = block.addr().next_multiple_of(page);
    let end = (block.addr() + layout.size()) & !(page - 1);
    // SAFETY: the block, and whole pages of it.
    unsafe {
        block.write_bytes(0xA5, layout.size());
        if from < end && REGIONS.fetch_add(1, Relaxed) < 20_000 {
            let at = block.with_addr(from).cast();
            libc::madvise(at, end - from, libc::MADV_DONTNEED);
            libc::mprotect(at, end - from, libc::PROT_NONE);
        }
    }
}
