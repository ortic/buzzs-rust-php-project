// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! The kept heap behind the program's allocator.

use php_memlimit::{
    as_request, cached, collect_heap, in_kept, kept, kept_compile, kept_usage, lasting, limit,
    persistent, usage,
};

/// Whether the build knows what a script left.
const TOLD: bool = cfg!(all(debug_assertions, target_os = "linux"));

/// What 32 bytes a script left count.
const LEFT: usize = if TOLD { 32 } else { 0 };

/// A restart that frees what `f` drops: the bytes left of scripts since the
/// last one.
fn kept_restart(f: impl FnOnce()) -> usize {
    php_memlimit::kept_restart(f);
    php_memlimit::left_of_scripts().iter().map(|b| b.1).sum()
}

#[test]
fn a_thread_keeps_scripts_apart_from_its_requests() {
    let _memlimit_guard = crate::lock();
    let attached = php_memlimit::attach_thread().expect("a slot");
    let before = usage();
    // What an earlier thread with this heap made for the whole process (the
    // first VM's registries, say) is in it for good.
    let there = kept(kept_usage);

    // Kept blocks, small and large, are not the request's.
    let (small, large) = kept(|| {
        assert!(in_kept());
        let small: Vec<Box<[u64; 8]>> = (0..10_000).map(|i| Box::new([i; 8])).collect();
        (small, vec![7u8; 100_000])
    });
    assert!(!in_kept());
    assert_eq!(usage(), before);
    let held = kept_usage();
    assert!(held >= 10_000 * 64 + 100_000 + 10_000 * 8, "{held}");

    // Freed outside, they go back to the heap that served them; a block grown
    // there is the request's from then on.
    let mut large = large;
    large.resize(200_000, 7);
    drop(small);
    assert!(kept_usage() < held);
    let grown = usage() - before;
    drop(large);
    assert_eq!(usage(), before, "{grown}");

    // So does a huge one, which has a mapping of its own.
    let held = kept_usage();
    let mut huge = kept(|| vec![7u8; 3 << 20]);
    assert!(usage() == before && kept_usage() >= held + (3 << 20));
    huge.resize(5 << 20, 7);
    assert!(usage() >= before + (5 << 20));
    assert_eq!(kept_usage(), held);
    drop(huge);
    assert_eq!(usage(), before);

    // And one that is aligned as no block of a chunk is.
    #[repr(align(256))]
    struct Wide([u8; 1024]);
    let wide = kept(|| std::hint::black_box(Box::new(Wide([7; 1024]))));
    assert_eq!((usage(), kept_usage()), (before, held + 1024));
    assert!(wide.0 == [7; 1024] && std::ptr::from_ref(&*wide).addr() % 256 == 0);
    drop(wide);
    assert_eq!((usage(), kept_usage()), (before, held));

    // What a cache keeps is there at once, and a restart does not take it for
    // a script's that is still in use, whoever frees what.
    kept_restart(|| ());
    let (one, two) = kept(|| (vec![1u8; 1000], vec![1u8; 1000]));
    cached(|| drop(one));
    let three = cached(|| kept(|| vec![1u8; 1000]));
    drop((two, three));
    let mut list = cached(|| vec![1u64; 10]);
    cached(|| list.resize(100, 1));
    assert_eq!(kept_restart(|| ()), 0);
    let grown = kept(|| {
        list.resize(300, 1);
        list
    });
    // (Told once.)
    assert_eq!(kept_restart(|| ()) != 0, TOLD);
    assert_eq!(kept_restart(|| ()), 0);
    drop(grown);
    let entries = cached(|| vec![vec![1u8; 100]; 50]);
    assert_eq!(usage(), before);
    assert!(kept_usage() >= held + 50 * 100);
    assert_eq!(kept_restart(|| ()), 0);
    cached(|| drop(entries));
    assert_eq!(kept_usage(), held);

    // A persistent scope is one of the allocator it was opened on.
    let scopes = [
        kept(|| persistent(|| lasting(|| persistent(|| vec![1u8; 50_000])))),
        persistent(|| kept(|| lasting(|| vec![1u8; 50_000]))),
        persistent(|| kept(|| persistent(|| lasting(|| persistent(|| vec![1u8; 50_000]))))),
    ];
    assert_eq!(usage(), before);
    assert_eq!(kept_usage(), held);
    persistent(|| drop(scopes));
    assert_eq!(usage(), before);

    // What lasts goes elsewhere, also when something panics.
    let table = kept(|| {
        let r = std::panic::catch_unwind(|| lasting(|| panic!("in between")));
        assert!(r.is_err() && in_kept());
        lasting(|| {
            assert!(!in_kept());
            vec![1u8; 50_000]
        })
    });
    assert!(usage() >= before + 50_000);
    drop(table);

    // A compile counts against the request's limit, and leaves its peak.
    let used = usage();
    php_memlimit::set_limit(Some(64 << 20)).expect("a limit");
    let mine = vec![0u8; 1 << 20];
    kept_compile(|| {
        assert!(usage() >= used + (1 << 20), "goes on counting");
        assert_eq!(limit(), Some(64 << 20));
        drop(vec![0u8; 20 << 20]);
        assert!(php_memlimit::check().is_none());
        drop(std::hint::black_box(vec![0u8; 70 << 20]));
        assert!(php_memlimit::check().is_some());
    });
    assert_eq!(usage(), used + mine.capacity().next_multiple_of(4096));
    // What a compile makes for the request is the request's, and counts in
    // the rest of the compile too.
    let kept_before = kept_usage();
    let (tree, script) = kept_compile(|| {
        let at = usage();
        let tree = as_request(|| {
            assert!(!in_kept());
            vec![Box::new([3u64; 8]); 50_000]
        });
        assert!(in_kept() && usage() >= at + 50_000 * 72);
        (tree, vec![1u8; 30_000])
    });
    assert!(kept_usage() >= kept_before + 30_000 && kept_usage() < kept_before + 60_000);
    assert!(usage() >= used + 50_000 * 72);
    drop((tree, script));
    assert_eq!(usage(), used + mine.capacity().next_multiple_of(4096));
    assert_eq!(kept_usage(), kept_before);
    let over = php_memlimit::take().expect("the request's violation");
    assert_eq!(over.limit, 64 << 20);
    assert!(php_memlimit::peak() >= used + (21 << 20));
    drop(mine);

    // A restart: all goes back when nothing is in use, else what is free.
    let left = kept(|| std::hint::black_box(Box::new([1u64; 4])));
    assert_eq!(kept_restart(|| ()), LEFT);
    assert_eq!(left[3], 1);
    assert_eq!(kept_restart(move || drop(left)), 0);
    assert_eq!(kept_usage(), there);
    let again = kept(|| vec![Box::new(5u64); 1000]);
    assert!(again.iter().all(|b| **b == 5));
    drop(again);
    assert_eq!(kept_usage(), there);
    collect_heap();
    php_memlimit::set_limit(None).expect("no limit");
    drop(attached);
}

/// A request that makes and frees 500 blocks, and leaves one more in `keep` if
/// it is to `leave` one. The address of its first block.
fn request(keep: &mut Vec<Box<[u64; 6]>>, leave: bool) -> usize {
    php_memlimit::request_start(None).expect("no limit");
    let before = usage();
    let blocks: Vec<Box<[u64; 6]>> = (0..500).map(|i| Box::new([i; 6])).collect();
    assert_eq!(usage() - before, 500 * 48 + 4096);
    let first = std::ptr::from_ref(&*blocks[0]).addr();
    if leave {
        keep.push(Box::new([keep.len() as u64; 6]));
    }
    drop(blocks);
    php_memlimit::request_end();
    php_memlimit::collect_at_request_end();
    first
}

/// What the requests leave in use is the kept heap's after a while: the
/// requests' heap is empty again when one ends.
#[test]
fn what_outlives_requests_moves_to_the_kept_heap() {
    let _memlimit_guard = crate::lock();
    let attached = php_memlimit::attach_thread().expect("a slot");
    let mut lasting: Vec<Box<[u64; 6]>> = Vec::new();
    lasting.reserve(16);
    // (The thread has its kept heap from here on, with whatever is in it.)
    kept(|| ());
    let held = kept_usage();
    // Bytes in use, not `usage()`: that is relative to a baseline, which is
    // only this thread's from its first request on. Before, it is where the
    // last thread with the slot left it, by 32 bytes elsewhere after a VM
    // (a persistent list that grew after its last request).
    let total = || php_memlimit::current().raw_usage() + kept_usage();
    let before = total();
    request(&mut lasting, true);
    assert_eq!(total(), before + 48);
    assert_eq!(kept_usage(), held);
    for _ in 0..8 {
        request(&mut lasting, false);
    }
    // (With the vector's own block, and what the thread's tables have.)
    assert!(kept_usage() >= held + 48 + 128);
    assert_eq!(total(), before + 48);
    // From now on each request has the same pages.
    let first = request(&mut lasting, false);
    assert!((0..5).all(|_| request(&mut lasting, false) == first));
    // A restart of the cache tells it from what is left of the scripts.
    let script = kept(|| std::hint::black_box(Box::new([1u64; 4])));
    assert_eq!(kept_restart(|| ()), LEFT);
    assert_eq!(kept_restart(move || drop(script)), 0);
    assert!(kept_usage() >= held + 48 + 128);
    // The block is what it was, and goes back to the heap that has it now.
    assert_eq!(*lasting[0], [0; 6]);
    let held = kept_usage();
    lasting.clear();
    assert_eq!(kept_usage(), held - 48);
    assert_eq!(total(), before);
    drop(lasting);
    drop(attached);
}

/// A thread that takes over the heaps of another one is told of what its own
/// scripts leave.
#[test]
fn a_restart_does_not_count_what_another_thread_had_left() {
    let _memlimit_guard = crate::lock();
    let one = std::thread::spawn(|| {
        let _attached = php_memlimit::attach_thread().expect("a slot");
        let mut lasting: Vec<Box<[u64; 6]>> = Vec::with_capacity(16);
        (0..9).for_each(|i| _ = request(&mut lasting, i == 0));
        assert!(kept_usage() >= 48 + 128);
    });
    one.join().expect("the first thread");
    let next = std::thread::spawn(|| {
        let _attached = php_memlimit::attach_thread().expect("a slot");
        let script = kept(|| std::hint::black_box(Box::new([1u64; 4])));
        assert_eq!(kept_restart(|| ()), LEFT);
        assert_eq!(kept_restart(move || drop(script)), 0);
    });
    next.join().expect("the next thread");
}

/// What becomes free in the kept heap after the scripts were loaded goes back
/// to the system at the end of a request, once it is much. So does what a
/// request frees that loads some, but not if all requests do.
#[cfg(target_os = "linux")]
#[test]
fn what_is_freed_in_the_kept_heap_goes_back() {
    let _memlimit_guard = crate::lock();
    let attached = php_memlimit::attach_thread().expect("a slot");
    let mut none = Vec::new();
    // `n` entries of a cache, of 256 bytes, of which every 400th stays.
    let entries = |n| {
        let mut all: Vec<Option<Box<[u64; 32]>>> =
            cached(|| (0..n).map(|i| Some(Box::new([i; 32]))).collect());
        let at: Vec<usize> = (all.iter().flatten())
            .map(|b| std::ptr::from_ref(&**b).addr() & !4095)
            .collect();
        let of = all.iter_mut().enumerate();
        of.filter(|(i, _)| i % 400 != 0)
            .for_each(|(_, b)| *b = None);
        (all, at)
    };
    // Pages of `at` that still are in memory.
    let resident = |at: &[usize]| {
        let mut pages = at.to_vec();
        pages.sort_unstable();
        pages.dedup();
        let of = pages.iter().filter(|&&page| {
            let mut is = 0u8;
            // SAFETY: tells about a page; one that is not mapped is an error.
            let rc = unsafe { libc::mincore(page as *mut libc::c_void, 4096, &raw mut is) };
            rc == 0 && is & 1 != 0
        });
        (of.count(), pages.len())
    };
    request(&mut none, false);
    php_memlimit::note_loading();
    // (The thread has a kept heap from its first script on.)
    let script = kept(|| Box::new([1u64; 4]));
    let (mut loaded, at) = entries(16_000);
    request(&mut none, false);
    let (are, were) = resident(&at);
    assert!(were > 900 && are < were / 4, "{are} of {were}");
    // The first request that loads none, then a later one.
    for _ in 0..2 {
        request(&mut none, false);
        let (are, were) = resident(&at);
        assert!(are < were / 4, "{are} of {were}");
    }
    // (Much is 256 KB: this is 600. The first of them fill the 40 pages of
    // `loaded` again, which stay.)
    let (stay, at) = entries(2_400);
    request(&mut none, false);
    let (are, were) = resident(&at);
    assert!(were > 140 && are < were / 3, "{are} of {were}");
    // Large blocks, of which every tenth stays, so that no chunk is empty: the
    // pages of the others are no run's.
    let (large, at) = cached(|| {
        let mut large: Vec<Option<Vec<u8>>> = (1..=40).map(|i| Some(vec![i; 100_000])).collect();
        let mut at = Vec::with_capacity(36 * 24);
        for (_, block) in large.iter_mut().enumerate().filter(|(i, _)| i % 10 != 0) {
            let first = block
                .take()
                .map(|b| b.as_ptr().addr().next_multiple_of(4096));
            at.extend(
                first
                    .into_iter()
                    .flat_map(|p| (0..24).map(move |i| p + i * 4096)),
            );
        }
        (large, at)
    });
    let (are, were) = resident(&at);
    assert!(were == 36 * 24 && are > were * 9 / 10, "{are} of {were}");
    request(&mut none, false);
    let (are, were) = resident(&at);
    assert!(are < were / 4, "{are} of {were}");
    let whole = large.iter().flatten().all(|b| b.iter().all(|&x| x == b[0]));
    assert!(whole && large.iter().flatten().count() == 4);
    drop((large, script));
    // Requests that all load scripts: 16 of them give back what they freed.
    // (One entry more stays each time: with as many bytes in use as before
    // nothing is looked at.)
    for i in 0..20 {
        php_memlimit::note_loading();
        let (few, at) = entries(4_000 + 400 * i);
        request(&mut none, false);
        let (are, were) = resident(&at);
        let back = are < were / 3;
        assert!(were > 200 && back == (i < 16), "{i}: {are} of {were}");
        drop(few);
    }
    for i in 0..2 {
        request(&mut none, false);
        php_memlimit::note_loading();
        let (few, at) = entries(4_000 + 400 * i);
        request(&mut none, false);
        let (are, were) = resident(&at);
        assert!(are < were / 3, "{i} again: {are} of {were}");
        drop(few);
    }
    let left = loaded.iter().chain(&stay).flatten();
    assert!(left
        .enumerate()
        .all(|(i, b)| b[31] == (i as u64 % 40) * 400));
    cached(|| loaded.clear());
    cached(|| drop(stay));
    drop((loaded, attached));
}
