// Derived from php-src Zend/zend_gc.c, Zend/zend_gc.h, Zend/zend_variables.h. Similarity metric to original: 16%
//   Copyright © Zend Technologies Ltd., a subsidiary company of Perforce Software, Inc., and Contributors.
//   Authors: David Wang <planetbeing@gmail.com>, Dmitry Stogov <dmitry@php.net>
//   (Zend/zend_variables.h) Authors: Andi Gutmans <andi@php.net>, Zeev Suraski <zeev@php.net>, Dmitry Stogov <dmitry@php.net>
// Rust port: Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// SPDX-License-Identifier: BSD-3-Clause
//! The cycle garbage collector (`Zend/zend_gc.c`).
//!
//! Values are reference counted with `Rc` ([`php_runtime::Obj`],
//! [`php_runtime::ZArray`], [`php_runtime::PhpRef`]), so reference cycles
//! (`$o->self = $o`, `$a[] = &$a`, a closure capturing the object it is
//! stored in, ...) never reach a zero count on their own. This module finds
//! and breaks them with the synchronous algorithm of Bacon & Rajan that
//! php-src implements:
//!
//! 1. **Candidates.** The subgraph reachable from the *possible roots*:
//!    nodes whose count was decremented to a non-zero value (recorded by
//!    [`possible_root`] and by registered [`RootProvider`]s). An explicit
//!    `gc_collect_cycles()` additionally scans every live object (the object
//!    store is enumerable, [`crate::object::live_objects`]), which makes
//!    collection robust against release sites that were never instrumented.
//!    Object roots are kept in php-src's root buffer layout ([`RootBuffer`]:
//!    freed slots are reused last-in first-out, `gc_compact` fills holes
//!    with the last entries), because the buffer order is the order in
//!    which garbage is destructed.
//! 2. **Trial deletion.** Rust cannot decrement an `Rc` without freeing, so
//!    instead of php-src's "mark grey" pass the collector counts, for every
//!    candidate node, the references that come from *other candidate nodes*
//!    (`internal`). A node whose `strong_count` exceeds its internal count
//!    (plus the collector's own handle) is referenced from outside the
//!    subgraph: it is live, and so is everything reachable from it ("scan
//!    black"). Every other node is garbage ("white"). In particular a shared
//!    array or reference is only ever freed when *all* its handles are
//!    owned by garbage.
//! 3. **Destructors.** Garbage objects whose `__destruct` has not run yet are
//!    handled with php-src's two-pass protocol: their destructors run first
//!    (through [`Vm::call_destructor`], setting `oflags::DESTRUCTED`), the
//!    data reachable from them is excluded from this pass (it may be
//!    resurrected), and the collection is re-run once afterwards
//!    (`GC_DTOR_GARBAGE`, `should_rerun_gc`).
//! 4. **Freeing.** Cycles are broken by emptying the garbage objects'
//!    property tables and native state and the garbage references' values;
//!    `Rc` then frees everything, running the usual `ObjectData` teardown
//!    (handle recycling, `weakref::object_freed`).
//!
//! Native state (`ObjectData::internal`) is enumerated through
//! [`GcTraverse`] implementations registered per state type with
//! [`register_traverse`] — the equivalent of the `get_gc` object handler.
//!
//! Collections are triggered explicitly (`gc_collect_cycles()`) or when the
//! root buffer reaches the threshold (10001 roots, adapted like
//! `gc_adjust_threshold`); the latter is only noted when the root arrives
//! (the collector cannot run inside `Drop`) and performed by the VM at the
//! next safe point through [`Vm::gc_safe_point`].

mod builtins;
mod collect;
mod dtor_fiber;
mod graph;
mod traverse;

#[cfg(test)]
mod tests;

pub use traverse::{register_traverse, register_traverse_with, GcTraverse, GcVisitor};

use crate::object::{oflags, ObjectData};
use crate::vm::{Vm, VmResult};
use php_runtime::Kind;
use php_runtime::{Obj, Value};
use std::cell::{Cell, RefCell};
use std::time::{Duration, Instant};

/// `GC_DEFAULT_BUF_SIZE`.
const DEFAULT_BUF_SIZE: usize = 16 * 1024;
/// `GC_BUF_GROW_STEP`.
const BUF_GROW_STEP: usize = 128 * 1024;
/// `GC_MAX_BUF_SIZE`.
const MAX_BUF_SIZE: usize = 0x4000_0000;
/// `GC_THRESHOLD_DEFAULT` (10000 roots + `GC_FIRST_ROOT`).
const THRESHOLD_DEFAULT: usize = 10_001;
/// `GC_THRESHOLD_STEP`.
const THRESHOLD_STEP: usize = 10_000;
/// `GC_THRESHOLD_MAX`.
const THRESHOLD_MAX: usize = 1_000_000_000;
/// `GC_THRESHOLD_TRIGGER`: a run collecting fewer nodes raises the threshold.
const THRESHOLD_TRIGGER: i64 = 100;
/// `GC_THRESHOLD_COST_RATIO`: a run may traverse this many live nodes per
/// root added since the last run.
const THRESHOLD_COST_RATIO: usize = 8;
/// `GC_FIRST_ROOT`.
const FIRST_ROOT: usize = 1;

/// An external source of possible roots (the reference counts it watches
/// live outside this crate, e.g. `PhpRef` handles in `php-runtime`).
#[derive(Clone, Copy)]
pub struct RootProvider {
    /// Takes the buffered possible roots (as strong values) and empties the
    /// buffer. Dead entries are skipped.
    pub take: fn() -> Vec<Value>,
    /// Number of buffered possible roots (`num_roots` contribution).
    pub len: fn() -> usize,
    /// Enables or disables recording; returns the previous setting. The
    /// collector disables recording while it clones and drops handles of
    /// its own, so that its bookkeeping never shows up as new roots.
    pub set_recording: fn(bool) -> bool,
}

impl std::fmt::Debug for RootProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RootProvider")
    }
}

/// The object root buffer (`GC_G(buf)`), laid out like php-src's: slot `i`
/// is php-src's `GC_FIRST_ROOT + i`.
///
/// * A slot holds a buffered object (`GC_ROOT`: its weak handle and its
///   object handle), a dead weak handle standing for garbage of the running
///   collection (`GC_GARBAGE`, see [`RootBuffer::push_garbage`]), or
///   nothing (`GC_UNUSED`).
/// * Removing a root (`gc_remove_from_roots`) puts its slot on the unused
///   list, and the next root takes the most recently freed slot
///   (`GC_FETCH_UNUSED`) before the buffer grows (`GC_FETCH_NEXT_UNUSED`).
/// * [`RootBuffer::compact`] (`gc_compact`) moves the last entries into the
///   holes.
///
/// A collection visits the roots in slot order, so this layout decides the
/// order in which garbage is destructed (`Zend/tests/fibers/destructors_005`).
/// Each object is buffered at most once (`GC_INFO != 0`): `by_handle` maps
/// a buffered object's handle to its slot, as php-src's `GC_INFO` does
/// from the object itself (no hashing). Handles are unique among live
/// objects, and an entry counts only while its slot holds that object
/// (same handle and address; a weak handle keeps the address from being
/// reused while it is buffered), so an entry left behind by a freed object
/// whose handle was reused is ignored.
///
/// php-src allocates the root buffer persistently (`pemalloc` in
/// `gc_init`/`gc_grow_root_buffer`), outside the Zend heap, so buffering
/// roots never shows in `memory_get_usage()`. The three vectors' capacity
/// changes (growth here, release in `Drop`) are made in
/// [`php_memlimit::persistent`] scopes for the same effect: otherwise the
/// first objects a script releases would move `memory_get_usage()` once
/// (ext/openssl/tests/bug79881.phpt, Symfony's
/// `NativeSessionStorageTest::testCreatingManyInstancesDoesNotLeakMemory`).
#[derive(Default)]
struct RootBuffer {
    /// Whether this is [`GcState::roots`], the buffer new roots go to: its
    /// objects carry [`oflags::GC_ROOTED`] (see [`RootBuffer::set_current`]).
    current: bool,
    slots: Vec<Option<Root>>,
    /// The unused list (`GC_G(unused)`): freed slots, the last freed on top.
    unused: Vec<usize>,
    /// Used slots (`GC_G(num_roots)`).
    num_roots: usize,
    /// Slot + 1 of the buffered object with each handle (0: none).
    by_handle: Vec<u32>,
}

/// A buffered object.
struct Root {
    weak: php_runtime::ObjWeak,
    /// Its handle (0 for a garbage placeholder: handles start at 1).
    handle: u32,
    /// Its data, for the [`oflags::GC_ROOTED`] mark (null for a
    /// placeholder): read only while `weak` says the object is alive.
    data: *const ObjectData,
    /// Its position in php-src's single buffer
    /// (`php_runtime::ref_roots::alloc_position`).
    pos: u32,
}

impl Root {
    /// Sets or clears the [`oflags::GC_ROOTED`] mark of the entry's object,
    /// if it is alive (without taking a handle of it).
    fn set_rooted(&self, on: bool) {
        if self.data.is_null() || self.weak.strong_count() == 0 {
            return;
        }
        // SAFETY: `data` points into the allocation `weak` keeps (it was
        // taken from the object's handle when the entry was made, and a
        // block reused for a new object keeps its data in place); a
        // strong count above zero means the object, so its data, is alive;
        // the collector runs on the object's thread only, and `flags` is
        // a `Cell`.
        let d = unsafe { &*self.data };
        set_rooted(d, on);
    }
}

/// Sets or clears [`oflags::GC_ROOTED`] on `d`.
#[inline]
fn set_rooted(d: &ObjectData, on: bool) {
    let f = d.flags.get();
    d.flags.set(if on {
        f | oflags::GC_ROOTED
    } else {
        f & !oflags::GC_ROOTED
    });
}

/// Whether `o` is in the current root buffer ([`oflags::GC_ROOTED`]):
/// buffering it again would change nothing.
#[inline]
pub(crate) fn is_rooted(o: &Obj) -> bool {
    o.downcast_ref::<ObjectData>()
        .is_some_and(|d| d.flags.get() & oflags::GC_ROOTED != 0)
}

/// `v.push(x)`, growing `v` outside the counted heap (see [`RootBuffer`]).
/// The growth is out of line: the push itself is a capacity test and a
/// store (php-src's `GC_LINK_UNUSED`/`GC_FETCH_NEXT_UNUSED`).
#[inline]
fn push_persistent<T>(v: &mut Vec<T>, x: T) {
    if v.len() == v.capacity() {
        reserve_persistent(v);
    }
    v.push(x);
}

/// Grows `v` (amortized doubling) outside the counted heap.
#[cold]
#[inline(never)]
fn reserve_persistent<T>(v: &mut Vec<T>) {
    php_memlimit::persistent(|| v.reserve(1));
}

impl Drop for RootBuffer {
    fn drop(&mut self) {
        // The weak handles go first, as ordinary memory: the last one of a
        // freed object releases its block.
        self.slots.clear();
        let bufs = (
            std::mem::take(&mut self.slots),
            std::mem::take(&mut self.unused),
            std::mem::take(&mut self.by_handle),
        );
        php_memlimit::persistent(|| drop(bufs));
    }
}

/// The address of a buffered weak handle ([`Obj::addr`]).
fn weak_addr(w: &php_runtime::ObjWeak) -> usize {
    w.addr()
}

impl RootBuffer {
    /// An empty buffer that is [`GcState::roots`].
    fn new_current() -> Self {
        let mut b = RootBuffer::default();
        b.current = true;
        b
    }

    /// Makes this buffer the current one (`on`) or sets it aside: the
    /// [`oflags::GC_ROOTED`] marks of its live objects follow. A buffer
    /// set aside is unmarked before the one replacing it is marked, so an
    /// object in both stays marked.
    fn set_current(&mut self, on: bool) {
        if self.current == on {
            return;
        }
        self.current = on;
        for r in self.slots.iter().flatten() {
            r.set_rooted(on);
        }
    }

    /// Debug check: [`oflags::GC_ROOTED`] says what [`RootBuffer::contains`]
    /// answers for the current buffer.
    #[cfg(debug_assertions)]
    fn check_rooted(&self, o: &Obj, d: &ObjectData) {
        if self.current {
            debug_assert_eq!(
                d.flags.get() & oflags::GC_ROOTED != 0,
                self.contains(d.handle.get(), o.addr()),
                "GC_ROOTED out of step with the root buffer"
            );
        }
    }

    /// `GC_HAS_UNUSED()`.
    fn has_unused(&self) -> bool {
        !self.unused.is_empty()
    }

    /// `GC_G(first_unused) - GC_FIRST_ROOT`: the slots handed out so far.
    fn first_unused(&self) -> usize {
        self.slots.len()
    }

    /// The slot of the buffered object with `handle` at `addr`
    /// (`GC_REF_ADDRESS`), if it is buffered.
    #[inline]
    fn slot_of(&self, handle: u32, addr: usize) -> Option<usize> {
        let i = (*self.by_handle.get(handle as usize)? as usize).checked_sub(1)?;
        match self.slots.get(i) {
            Some(Some(r)) if r.handle == handle && weak_addr(&r.weak) == addr => Some(i),
            _ => None,
        }
    }

    /// Whether the object with `handle` at `addr` is buffered.
    fn contains(&self, handle: u32, addr: usize) -> bool {
        self.slot_of(handle, addr).is_some()
    }

    /// Records slot `i` as the one of `handle` (`GC_REF_SET_INFO`).
    #[inline]
    fn set_index(&mut self, handle: u32, i: usize) {
        let h = handle as usize;
        if self.by_handle.len() <= h {
            self.grow_index(h);
        }
        if let Some(e) = self.by_handle.get_mut(h) {
            // `MAX_BUF_SIZE` keeps slot numbers far below `u32::MAX`.
            *e = u32::try_from(i + 1).unwrap_or(0);
        }
    }

    /// Makes room in the index for `handle` `h` (outside the counted heap;
    /// `resize` grows the capacity geometrically).
    #[cold]
    #[inline(never)]
    fn grow_index(&mut self, h: usize) {
        let by_handle = &mut self.by_handle;
        php_memlimit::persistent(|| by_handle.resize(h + 1, 0));
    }

    /// Forgets that `handle` is at slot `i` (if that is what is recorded).
    fn clear_index(&mut self, handle: u32, i: usize) {
        if let Some(e) = self.by_handle.get_mut(handle as usize) {
            if *e as usize == i + 1 {
                *e = 0;
            }
        }
    }

    /// `GC_FETCH_UNUSED()`, else `GC_FETCH_NEXT_UNUSED()`.
    #[inline]
    fn fetch(&mut self) -> usize {
        while let Some(i) = self.unused.pop() {
            if matches!(self.slots.get(i), Some(None)) {
                return i;
            }
        }
        push_persistent(&mut self.slots, None);
        self.slots.len() - 1
    }

    /// Buffers `o` (`gc_possible_root`); its slot, or `None` if it already
    /// is buffered.
    #[cfg(test)]
    fn push(&mut self, o: &Obj) -> Option<usize> {
        let d = crate::object::data(o);
        let handle = d.handle.get();
        if self.contains(handle, o.addr()) {
            return None;
        }
        Some(self.insert_new_with_data(o, d))
    }

    /// Buffers `o`, the object with `handle`, which is not buffered;
    /// returns its slot (`gc_possible_root`: a slot from the unused list or
    /// the next one, and the index recorded for the object).
    #[inline]
    fn insert_new_with_data(&mut self, o: &Obj, d: &ObjectData) -> usize {
        let i = self.fetch();
        let handle = d.handle.get();
        if let Some(slot) = self.slots.get_mut(i) {
            *slot = Some(Root {
                weak: o.downgrade(),
                handle,
                data: std::ptr::from_ref(d),
                pos: php_runtime::ref_roots::alloc_position(),
            });
        }
        self.set_index(handle, i);
        self.num_roots += 1;
        if self.current {
            set_rooted(d, true);
        }
        i
    }

    /// Puts back what [`ROOT_CACHE`] holds: its objects into the slots
    /// they took, the new slots no object took off the end of the buffer
    /// again, then the other slots back on top of the unused list.
    #[cold]
    #[inline(never)]
    fn flush_cache(&mut self, c: &RootCache) {
        for k in 0..ROOT_CACHE_SIZE {
            let p = c.obj[k].replace(std::ptr::null());
            if p.is_null() {
                continue;
            }
            // SAFETY: `p` came from `into_raw` in `cache_root` and was
            // taken out of the cache just now.
            let weak = unsafe { php_runtime::ObjWeak::from_raw(p) };
            let (i, handle) = (c.slot[k].get(), c.handle[k].get());
            if let Some(slot) = self.slots.get_mut(i) {
                *slot = Some(Root {
                    weak,
                    handle,
                    data: c.data[k].get(),
                    pos: c.pos[k].get(),
                });
            }
            self.set_index(handle, i);
            self.num_roots += 1;
        }
        let n = usize::from(c.free_len.replace(0));
        let fresh = usize::from(c.fresh_left.replace(0));
        // The untouched new slots are the bottom of the stack and the end
        // of the buffer (the highest first).
        if let Some(low) = c.free[..fresh].iter().map(Cell::get).min() {
            self.slots.truncate(low);
        }
        for f in &c.free[fresh..n] {
            push_persistent(&mut self.unused, f.get());
        }
    }

    /// Fills [`ROOT_CACHE`] with the slots the next roots would take: the
    /// top of the unused list (only slots that are free: `fetch` skips the
    /// others), then, when the list runs out, new slots, up to `fresh` of
    /// them; returns how many new slots it took. The slot handed out
    /// first is on top.
    fn fill_cache(&mut self, c: &RootCache, fresh: usize) -> usize {
        let mut taken = [0usize; ROOT_CACHE_SIZE];
        let mut n = 0;
        while n < ROOT_CACHE_SIZE {
            match self.unused.last() {
                Some(&i) if matches!(self.slots.get(i), Some(None)) => {
                    self.unused.pop();
                    taken[n] = i;
                    n += 1;
                }
                // A slot taken since (`fetch` skips it): left as it is,
                // and no new slot either, as the list is not empty.
                Some(_) => return Self::cache_taken(c, &taken[..n], 0),
                None => break,
            }
        }
        let mut new = 0;
        while n < ROOT_CACHE_SIZE && new < fresh {
            push_persistent(&mut self.slots, None);
            taken[n] = self.slots.len() - 1;
            n += 1;
            new += 1;
        }
        Self::cache_taken(c, &taken[..n], new)
    }

    /// Stores the slots [`RootBuffer::fill_cache`] took, in the order they
    /// are handed out, the last `new` of them new; returns `new`.
    fn cache_taken(c: &RootCache, taken: &[usize], new: usize) -> usize {
        for (k, &i) in taken.iter().rev().enumerate() {
            c.free[k].set(i);
        }
        c.free_len.set(u8::try_from(taken.len()).unwrap_or(0));
        c.fresh_left.set(u8::try_from(new).unwrap_or(0));
        new
    }

    /// Takes a slot for garbage that is no possible root (`gc_add_garbage`
    /// of an array, or of an object without destructor): it only holds its
    /// place in the buffer until the garbage is freed.
    fn push_garbage(&mut self) -> usize {
        let i = self.fetch();
        let empty: php_runtime::ObjWeak = php_runtime::ObjWeak::new();
        self.slots[i] = Some(Root {
            weak: empty,
            handle: 0,
            data: std::ptr::null(),
            pos: php_runtime::ref_roots::alloc_position(),
        });
        self.num_roots += 1;
        i
    }

    /// `gc_remove_from_roots`: slot `i` goes to the unused list.
    fn release(&mut self, i: usize) {
        let Some(Some(r)) = self.slots.get(i) else {
            return;
        };
        let handle = r.handle;
        if self.current {
            r.set_rooted(false);
        }
        php_runtime::ref_roots::release_position(r.pos);
        self.clear_index(handle, i);
        self.slots[i] = None;
        push_persistent(&mut self.unused, i);
        self.num_roots = self.num_roots.saturating_sub(1);
    }

    /// Releases slot `i` if it holds no live object: a garbage placeholder
    /// (or a root freed without notice), never a root buffered since.
    fn release_dead(&mut self, i: usize) {
        if matches!(self.slots.get(i), Some(Some(r)) if r.weak.strong_count() == 0) {
            self.release(i);
        }
    }

    /// `GC_REMOVE_FROM_BUFFER` of the object with `handle` at `addr`;
    /// `false` if it was not buffered. The index gives the slot (php-src's
    /// `GC_REF_ADDRESS`), which goes on the unused list.
    #[inline]
    fn remove(&mut self, addr: usize, handle: u32) -> bool {
        match self.take_slot(addr, handle) {
            Some(i) => {
                push_persistent(&mut self.unused, i);
                true
            }
            None => false,
        }
    }

    /// [`RootBuffer::remove`] but for the slot's place on the unused
    /// list: the emptied slot, for the caller to put there.
    fn take_slot(&mut self, addr: usize, handle: u32) -> Option<usize> {
        let Some(e) = self.by_handle.get_mut(handle as usize) else {
            return None;
        };
        let Some(i) = (*e as usize).checked_sub(1) else {
            return None;
        };
        let Some(slot) = self.slots.get_mut(i) else {
            return None;
        };
        if !matches!(slot, Some(r) if r.handle == handle && weak_addr(&r.weak) == addr) {
            return None;
        }
        // The object is being freed, or `reused` sets its marks itself.
        *e = 0;
        if let Some(r) = slot.take() {
            php_runtime::ref_roots::release_position(r.pos);
        }
        self.num_roots = self.num_roots.saturating_sub(1);
        Some(i)
    }

    /// Releases the slots of roots that were freed without notice.
    fn drop_dead(&mut self) {
        let dead: Vec<usize> = self
            .slots
            .iter()
            .enumerate()
            .filter(|(_, s)| s.as_ref().is_some_and(|r| r.weak.strong_count() == 0))
            .map(|(i, _)| i)
            .collect();
        for i in dead {
            self.release(i);
        }
    }

    /// `gc_compact`: moves the last entries into the holes (two fingers,
    /// the first hole gets the last entry) until the used slots are
    /// `0..num_roots`; empties the unused list.
    fn compact(&mut self) {
        let len = self.slots.len();
        if self.num_roots == len {
            return;
        }
        if self.num_roots > 0 {
            // `end = GC_IDX2PTR(GC_G(num_roots))`: the last slot kept.
            let end = self.num_roots - 1;
            let mut free = 0;
            let mut scan = len - 1;
            while free < scan {
                while free < len && self.slots[free].is_some() {
                    free += 1;
                }
                while scan > 0 && self.slots[scan].is_none() {
                    scan -= 1;
                }
                if scan > free && free < len {
                    let moved = self.slots[scan].take();
                    if let Some(r) = &moved {
                        let handle = r.handle;
                        if self.by_handle.get(handle as usize).copied()
                            == u32::try_from(scan + 1).ok()
                        {
                            self.set_index(handle, free);
                        }
                    }
                    self.slots[free] = moved;
                    free += 1;
                    scan -= 1;
                    if scan <= end {
                        break;
                    }
                }
            }
        }
        self.slots.truncate(self.num_roots);
        self.unused.clear();
    }

    /// The buffered objects in slot order, with their slots.
    fn roots(&self) -> Vec<(usize, Obj)> {
        self.slots
            .iter()
            .enumerate()
            .filter_map(|(i, s)| s.as_ref().and_then(|r| r.weak.upgrade()).map(|rc| (i, rc)))
            .collect()
    }

    /// The buffered objects with their slots and positions.
    fn root_positions(&self) -> Vec<(usize, u32)> {
        self.slots
            .iter()
            .enumerate()
            .filter_map(|(i, s)| s.as_ref().map(|r| (i, r.pos)))
            .collect()
    }

    /// Lays the entries out in the order of their new positions `map`
    /// gives (`gc_compact` over php-src's single buffer, whose order the
    /// collection follows): slots `0..num_roots`, no unused one.
    fn reorder(&mut self, map: &dyn Fn(u32) -> u32) {
        let mut all: Vec<Root> = self.slots.drain(..).flatten().collect();
        for r in &mut all {
            r.pos = map(r.pos);
        }
        all.sort_by_key(|r| r.pos);
        self.unused.clear();
        for (i, r) in all.into_iter().enumerate() {
            let handle = r.handle;
            self.slots.push(Some(r));
            if handle != 0 {
                self.set_index(handle, i);
            }
        }
        self.num_roots = self.slots.len();
    }

    /// Buffers `later`'s roots after these (roots buffered while a due run
    /// waited for its safe point: php-src buffers them after the run).
    fn append(&mut self, mut later: RootBuffer) {
        for r in later.slots.drain(..).flatten() {
            if r.weak.strong_count() == 0 {
                continue;
            }
            let handle = r.handle;
            if self.contains(handle, weak_addr(&r.weak)) {
                continue;
            }
            if self.current {
                r.set_rooted(true);
            }
            let i = self.fetch();
            self.slots[i] = Some(r);
            self.set_index(handle, i);
            self.num_roots += 1;
        }
    }
}

/// The roots buffered when the threshold was reached
/// (`gc_possible_root_when_full`): php-src collects exactly these, before
/// buffering the root that crossed the threshold. The run itself waits
/// for the next safe point, so the buffers are set aside (weakly) until
/// then and the roots released meanwhile are buffered separately.
#[derive(Default)]
struct Frozen {
    objs: RootBuffer,
    refs: php_runtime::ref_roots::Stash,
}

impl Frozen {
    fn len(&self) -> usize {
        self.objs.num_roots + self.refs.len()
    }
}

/// Collector state (`zend_gc_globals`).
#[allow(clippy::struct_excessive_bools)] // mirrors php-src's flags
struct GcState {
    /// `gc_enabled` (`zend.enable_gc`).
    enabled: bool,
    /// `gc_protected`: no roots are recorded (until the GC is first enabled,
    /// or after a fatal error).
    protected: bool,
    /// `gc_active`: a collection is running.
    active: bool,
    /// `gc_full`: the buffer overflowed.
    full: bool,
    /// `gc_runs`.
    runs: u64,
    /// `collected`.
    collected: u64,
    /// `gc_threshold`.
    threshold: usize,
    /// `gc_base_threshold`: the threshold from the collected counts, before
    /// the cost of the live graph is added (kept across requests).
    base_threshold: usize,
    /// `visited`: the nodes the last pass traversed.
    visited: usize,
    /// `buf_size`.
    buf_size: usize,
    /// Object roots.
    roots: RootBuffer,
    /// Possible roots buffered by providers (references) since their
    /// buffers were last emptied: with the object slots handed out, they
    /// drive the threshold.
    ref_pending: usize,
    /// Arrays that were made to contain themselves (see
    /// [`self_array_created`]), weakly; dead entries are pruned as it grows.
    self_arrays: Vec<php_runtime::WeakZArray>,
    /// Prune [`GcState::self_arrays`] when it grows past this.
    self_arrays_prune_at: usize,
    /// The buffer reached the threshold: an automatic run is due at the
    /// next safe point (`gc_possible_root_when_full`).
    due: bool,
    /// The roots of the due run, set aside when it became due.
    frozen: Option<Frozen>,
    /// External root providers.
    providers: Vec<RootProvider>,
    /// `activated_at`.
    activated_at: Instant,
    /// `collector_time`.
    collector_time: Duration,
    /// `dtor_time`.
    dtor_time: Duration,
    /// `free_time`.
    free_time: Duration,
}

impl Default for GcState {
    fn default() -> Self {
        GcState {
            enabled: false,
            protected: true,
            active: false,
            full: false,
            runs: 0,
            collected: 0,
            threshold: THRESHOLD_DEFAULT,
            base_threshold: THRESHOLD_DEFAULT,
            visited: 0,
            buf_size: DEFAULT_BUF_SIZE,
            roots: RootBuffer::new_current(),
            ref_pending: 0,
            self_arrays: Vec::new(),
            self_arrays_prune_at: 16,
            due: false,
            frozen: None,
            providers: Vec::new(),
            activated_at: Instant::now(),
            collector_time: Duration::ZERO,
            dtor_time: Duration::ZERO,
            free_time: Duration::ZERO,
        }
    }
}

thread_local! {
    static STATE: RefCell<GcState> = RefCell::new(GcState::default());
    /// Set when an automatic run is due; setting it also raises the
    /// executor's safe-point flag (`crate::interrupt::raise_safe_point`).
    static WANT_RUN: Cell<bool> = const { Cell::new(false) };
    /// [`GcState::protected`], readable without borrowing the state: the
    /// release of an unshared array tests it before walking its elements
    /// (`zend_array_destroy` of every local array of a returning frame).
    /// Written with the state's field, by [`mirror_protected`].
    static PROTECTED: Cell<bool> = const { Cell::new(true) };
    /// See [`RootCache`].
    static ROOT_CACHE: RootCache = const { RootCache::new() };
}

/// How many objects [`ROOT_CACHE`] holds: `$o = new C` makes the new
/// object before it frees the old one.
const ROOT_CACHE_SIZE: usize = 2;

/// How many free slots [`ROOT_CACHE`] holds: those it was filled with, and
/// those of buffered objects freed meanwhile ([`forget_root`]).
const ROOT_FREE_CAP: usize = 4;

/// The top of the root buffer's unused list, kept outside the borrowed
/// state for [`root_shared_obj`] and [`forget_root`]: a constructor's
/// `$this` still held by the result of `new` takes the top slot here, and
/// mostly leaves it again when that object is freed, without the state
/// (`$o = new C` in a loop). The cache is the logical top of the unused
/// list: its free slots are taken first, and a buffered object freed
/// meanwhile puts its slot on top of them. [`with_state`] puts everything
/// back before anything reads or changes the state
/// ([`RootBuffer::flush_cache`]): the objects into the slots they took,
/// the new slots no object took off the buffer's end, the others on top
/// of the unused list, so every reader sees what insertions and removals
/// in the buffer itself leave. It is refilled only where the state
/// handled a root it could not ([`refill_root_cache`]), with new slots
/// only as far as they change nothing but the slot count.
struct RootCache {
    /// The cached free slots; `free[free_len - 1]` is the top.
    free: [Cell<usize>; ROOT_FREE_CAP],
    free_len: Cell<u8>,
    /// How many entries at the bottom of `free` are new slots no object
    /// took yet (made by [`RootBuffer::fill_cache`] past the buffer's end).
    fresh_left: Cell<u8>,
    /// The cached objects' weak handles ([`php_runtime::ObjWeak::into_raw`];
    /// null: none), with their slots, handles and data.
    obj: [Cell<*const ()>; ROOT_CACHE_SIZE],
    slot: [Cell<usize>; ROOT_CACHE_SIZE],
    pos: [Cell<u32>; ROOT_CACHE_SIZE],
    handle: [Cell<u32>; ROOT_CACHE_SIZE],
    data: [Cell<*const ObjectData>; ROOT_CACHE_SIZE],
}

impl RootCache {
    const fn new() -> Self {
        Self {
            free: [const { Cell::new(0) }; ROOT_FREE_CAP],
            free_len: Cell::new(0),
            fresh_left: Cell::new(0),
            obj: [const { Cell::new(std::ptr::null()) }; ROOT_CACHE_SIZE],
            slot: [const { Cell::new(0) }; ROOT_CACHE_SIZE],
            pos: [const { Cell::new(0) }; ROOT_CACHE_SIZE],
            handle: [const { Cell::new(0) }; ROOT_CACHE_SIZE],
            data: [const { Cell::new(std::ptr::null()) }; ROOT_CACHE_SIZE],
        }
    }

    /// Whether a slot can be added on top of the cached free slots.
    #[inline]
    fn has_room(&self) -> bool {
        let objs = self.obj.iter().filter(|o| !o.get().is_null()).count();
        usize::from(self.free_len.get()) + objs < ROOT_FREE_CAP && self.in_use()
    }

    /// Puts slot `i` on top of the cached free slots.
    #[inline]
    fn push_free(&self, i: usize) {
        let n = self.free_len.get();
        self.free[usize::from(n)].set(i);
        self.free_len.set(n + 1);
    }

    /// Whether anything is cached (a slot or an object).
    #[inline]
    fn in_use(&self) -> bool {
        self.free_len.get() != 0 || self.obj.iter().any(|o| !o.get().is_null())
    }
}

/// Sets [`PROTECTED`] as [`GcState::protected`] is set.
#[inline]
fn mirror_protected(on: bool) {
    let _ = PROTECTED.try_with(|p| p.set(on));
}

/// Whether the root buffer is protected (no roots recorded).
#[inline]
fn is_protected() -> bool {
    PROTECTED.try_with(Cell::get).unwrap_or(true)
}

/// Runs `f` on the collector state. The roots `php-runtime` buffered in
/// new slots under the headroom [`note_possible_root`] granted are counted
/// first ([`GcState::ref_pending`], as one call each would have), and the
/// grant is withdrawn: whatever `f` reads or changes, it sees the state a
/// call per root would have left, and no grant outlives the state it was
/// computed from.
fn with_state<R>(f: impl FnOnce(&mut GcState) -> R) -> Option<R> {
    with_state_and_cache(|s| {
        ROOT_CACHE.with(|c| {
            if c.in_use() {
                s.roots.flush_cache(c);
            }
        });
        f(s)
    })
}

/// [`with_state`] leaving [`ROOT_CACHE`] as it is: for `f` that only
/// takes an object out of the buffer, handing its slot to the cache.
fn with_state_and_cache<R>(f: impl FnOnce(&mut GcState) -> R) -> Option<R> {
    STATE
        .try_with(|s| {
            s.try_borrow_mut().ok().map(|mut s| {
                s.ref_pending += php_runtime::ref_roots::take_deferred();
                f(&mut s)
            })
        })
        .ok()
        .flatten()
}

/// Root providers record while the buffer is not protected.
fn sync_recording() {
    let Some((providers, on)) = with_state(|s| (s.providers.clone(), !s.protected && !s.active))
    else {
        return;
    };
    for p in providers {
        (p.set_recording)(on);
    }
}

/// `gc_enable()`: turns the collector on or off; returns the old setting.
/// The first enabling unprotects the root buffer (`gc_reset`).
pub fn set_enabled(on: bool) -> bool {
    let old = with_state(|s| {
        let old = s.enabled;
        s.enabled = on;
        if on && s.protected && !s.active {
            s.protected = false;
            s.full = false;
            mirror_protected(false);
        }
        old
    });
    sync_recording();
    old.unwrap_or(false)
}

/// `gc_enabled()`.
#[must_use]
pub fn enabled() -> bool {
    with_state(|s| s.enabled).unwrap_or(false)
}

/// `gc_protect()`: stops (or resumes) recording roots, e.g. after a fatal
/// error. Returns the old setting.
pub fn set_protected(on: bool) -> bool {
    let old = with_state(|s| {
        mirror_protected(on);
        std::mem::replace(&mut s.protected, on)
    })
    .unwrap_or(true);
    sync_recording();
    old
}

/// Whether a collection is running (`gc_status()["running"]`).
#[must_use]
pub fn running() -> bool {
    with_state(|s| s.active).unwrap_or(false)
}

/// Registers an external source of possible roots (idempotent).
pub fn add_root_provider(p: RootProvider) {
    with_state(|s| {
        if !s
            .providers
            .iter()
            .any(|q| std::ptr::fn_addr_eq(q.take, p.take))
        {
            s.providers.push(p);
        }
    });
    sync_recording();
}

/// `gc_check_possible_root()`: records `v` — whose count is about to be
/// decremented to a non-zero value — as a possible cycle root.
///
/// Call it with the old value at the engine's release sites (assignment
/// overwrite, `unset`, scope exit, element/property overwrite or removal)
/// *before* dropping it; the `_nogc` sites of php-src (temporaries) do not
/// call it. Objects are buffered here; references by a `php-runtime`
/// [`RootProvider`], as are arrays: an array that stays held elsewhere is
/// buffered unless its header mark says it is buffered already or
/// immutable (`GC_MAY_LEAK`; [`php_runtime::ref_roots::array_released`]).
/// Releasing the last handle of an array releases its elements
/// (`zend_array_destroy`), which buffers those still held elsewhere.
/// Cheap when the value is not an object or an unshared non-empty array:
/// inline, the release of an object's last handle (the common case of an
/// overwritten variable) is a count test, and that of a shared array
/// already buffered a count test and a test of its mark.
#[inline]
pub fn possible_root(v: &Value) {
    match v.kind() {
        Kind::Object(o) => root_obj(o),
        // Releasing the last handle of a reference releases its value.
        Kind::Reference(r) if r.refcount() == 1 => released_ref(r),
        Kind::Array(a) => {
            if a.refcount() == 1 {
                if !a.is_empty() {
                    released_array(a);
                }
            } else if a.gc_root_mark() == 0 {
                php_runtime::ref_roots::array_released(a);
            }
        }
        _ => {}
    }
}

/// [`possible_root`] of an object.
#[inline]
pub(crate) fn possible_root_obj(o: &Obj) {
    root_obj(o);
}

/// [`possible_root_obj`] of an object whose count the caller knows to be 2
/// or more (it stays referenced after this handle's release): the test of
/// its mark inline, without the call and the count's second load.
#[inline(always)]
#[allow(clippy::inline_always)] // a flag test in a `foreach` step
pub(crate) fn possible_root_held_obj(o: &Obj) {
    debug_assert!(o.refcount() >= 2);
    if let Some(d) = o.downcast_ref::<ObjectData>() {
        if d.flags.get() & oflags::GC_ROOTED == 0 {
            with_state(|s| buffer_obj_data(s, o, d));
        }
    }
}

/// `GC_MAY_LEAK(ref)` and `gc_possible_root(ref)` of a value that changes
/// its holder with its count unchanged (`ZEND_RETURN` of a variable).
#[inline(always)]
#[allow(clippy::inline_always)] // a type and a flag test in each return
pub(crate) fn possible_root_moved(v: &Value) {
    match v.kind() {
        Kind::Array(a) if a.gc_root_mark() == 0 => php_runtime::ref_roots::array_released(a),
        Kind::Object(o) => {
            if let Some(d) = o.downcast_ref::<ObjectData>() {
                if d.flags.get() & oflags::GC_ROOTED == 0 {
                    with_state(|s| buffer_obj_data(s, o, d));
                }
            }
        }
        _ => {}
    }
}

/// Single-pass `zend_array_destroy` hook for `ZArray::release_last_with`:
/// buffers shared child arrays/objects and releases unshared nested arrays
/// in the same walk that frees the table (replacing the two-pass
/// `released_array` + `free_array_with::<PlainRelease>` path).
struct EngineRelease;

impl php_runtime::array::ElementRelease for EngineRelease {
    const BUFFER_ARRAY_ROOTS: bool = true;

    #[inline(always)]
    fn release_object(o: Obj) {
        possible_root_obj(&o);
        drop(o);
    }

    #[inline(always)]
    fn release_shared_object(o: &Obj) {
        if php_runtime::hint::unexpected(!is_rooted(o)) {
            root_shared_obj(o);
        }
    }

    #[inline(always)]
    fn release_reference(r: php_runtime::PhpRef) {
        if r.refcount() == 1 {
            released_ref(&r);
        }
        drop(r);
    }
}

/// Releases an array value (`zval_ptr_dtor`) in a single pass: buffers as a
/// possible GC root when shared, or destroys with [`EngineRelease`] when this
/// is the last handle.
#[inline]
pub(crate) fn release_array(a: php_runtime::ZArray) {
    if a.refcount() == 1 {
        if is_protected() {
            drop(a);
        } else {
            a.release_last_with::<EngineRelease>();
        }
    } else {
        if a.gc_root_mark() == 0 {
            php_runtime::ref_roots::array_released(&a);
        }
        drop(a);
    }
}

/// [`possible_root`] of an array handle.
pub(crate) fn possible_root_array(a: &php_runtime::ZArray) {
    if a.refcount() == 1 {
        if !a.is_empty() {
            released_array(a);
        }
    } else if a.gc_root_mark() == 0 {
        php_runtime::ref_roots::array_released(a);
    }
}

/// `GC_TRY_DTOR_NO_REF(pieces)` at the end of `php_implode()`
/// (ext/standard/string.c): the function holds its own reference on an
/// array of two or more elements while it joins them and drops it as a
/// release that buffers the array as a possible root, so an array that
/// outlives the call (a variable's, a literal's, which the call borrows
/// without counting) is one more root in `gc_status()`. A temporary's
/// root goes with it when it is freed.
#[inline]
pub fn implode_released(pieces: &php_runtime::ZArray) {
    if pieces.len() >= 2 && pieces.gc_root_mark() == 0 {
        php_runtime::ref_roots::array_released(pieces);
    }
}

/// [`possible_root`] of a reference handle.
pub(crate) fn possible_root_ref(r: &php_runtime::PhpRef) {
    if r.refcount() == 1 {
        released_ref(r);
    }
}

pub(crate) use traverse::{is_traversed, root_frame, root_native_state};

/// [`possible_root`] of the last handle of a reference: its value.
#[inline(never)]
fn released_ref(r: &php_runtime::PhpRef) {
    if let Some(inner) = r.try_borrow() {
        match inner.kind() {
            Kind::Object(o) => root_obj(o),
            // `zend_reference` freed: `i_zval_ptr_dtor` of its array.
            Kind::Array(a) if a.refcount() >= 2 && a.gc_root_mark() == 0 => {
                php_runtime::ref_roots::array_released(a);
            }
            _ => {}
        }
    }
}

/// `zend_array_destroy` → `i_zval_ptr_dtor` on every element of an array
/// whose last handle is being released: objects and arrays that stay
/// referenced become possible roots; unshared nested arrays are released
/// in turn.
#[inline(never)]
fn released_array(a: &php_runtime::ZArray) {
    // One load: the state is borrowed only to buffer a root.
    if is_protected() {
        return;
    }
    // The unshared arrays found inside that are still to walk: none in a
    // table of scalars and strings, for which nothing is allocated.
    let mut pending: Vec<&php_runtime::ZArray> = Vec::new();
    let mut arr = a;
    loop {
        // Only the elements that can be or hold a root: a table of scalars
        // and strings costs a tag test an element.
        arr.for_each_counted(|v| match v.kind() {
            Kind::Array(inner) if inner.refcount() == 1 => {
                if !inner.is_empty() {
                    pending.push(inner);
                }
            }
            Kind::Array(_) | Kind::Object(_) | Kind::Reference(_) => possible_root(v),
            _ => {}
        });
        let Some(next) = pending.pop() else {
            break;
        };
        arr = next;
    }
}

/// Drops `v`, an extra handle of a reference that stays bound elsewhere
/// (e.g. the unused result of `$a = &$b`), without buffering the
/// reference as a possible root: php-src never counted that handle, so
/// releasing it is no `GC_DELREF`.
#[inline]
pub(crate) fn release_duplicate(v: Value) {
    let quiet = match v.kind() {
        Kind::Reference(r) => {
            r.refcount() > 1
                && r.try_borrow().is_some_and(|x| {
                    x.ty_in(php_runtime::tymask::ARRAY | php_runtime::tymask::OBJECT)
                })
        }
        _ => false,
    };
    if quiet {
        let was = php_runtime::ref_roots::set_recording(false);
        v.release();
        php_runtime::ref_roots::set_recording(was);
    } else {
        v.release();
    }
}

/// `zend_gc_check_root_tmpvars` for one value: after a collection, the
/// collectable values held by the live temporaries and loop variables of
/// the running frames become possible roots again
/// (`gc_check_possible_root`, through a reference to its value). TMPVARs
/// are freed without a GC check (`zval_ptr_dtor_nogc`), so a root the run
/// found alive only through such a holder would otherwise leak once the
/// holder is released (`Zend/tests/gc/gc_047`).
pub(crate) fn root_live_value(v: &Value) {
    match v.kind() {
        Kind::Object(o) => root_live_obj(o),
        Kind::Array(a) => root_live_array(a),
        Kind::Reference(r) => match r.try_borrow().as_deref().map(Value::kind) {
            Some(Kind::Object(o)) => root_live_obj(o),
            // A reference to an array is the root in this model.
            Some(Kind::Array(_)) => php_runtime::ref_roots::check_possible_root(r),
            _ => {}
        },
        _ => {}
    }
}

/// [`root_live_value`] for an array held by a live temporary or a
/// `foreach` loop (`ZEND_LIVE_LOOP`): buffered whatever its count, as
/// `gc_check_possible_root` does, unless it is buffered already or
/// immutable.
pub(crate) fn root_live_array(a: &php_runtime::ZArray) {
    if a.gc_root_mark() == 0 {
        php_runtime::ref_roots::array_released(a);
    }
}

/// [`root_live_value`] for an object held by a live temporary.
pub(crate) fn root_live_obj(o: &Obj) {
    if o.downcast_ref::<ObjectData>().is_some() {
        with_state(|s| buffer_obj(s, o));
    }
}

/// Buffers `o`, one handle of which is about to be released.
#[inline]
fn root_obj(o: &Obj) {
    // A count of 1 drops to zero: the object is freed, not a root. An
    // object in the buffer already (most releases: the `$this` or closure
    // of calls returning in a loop, the elements of released arrays)
    // changes nothing: its mark tells, without borrowing the state
    // (php-src's `gc_check_possible_root` tests `GC_INFO` on the object).
    if o.refcount() >= 2 && !is_rooted(o) {
        root_shared_obj(o);
    }
}

/// [`root_obj`] for an object that stays referenced and is not in the
/// current buffer: the object's data is looked up once for the check and
/// the buffering.
#[inline(never)]
#[cold]
pub(crate) fn root_shared_obj(o: &Obj) {
    if let Some(d) = o.downcast_ref::<ObjectData>() {
        let flags = d.flags.get();
        if flags & oflags::GC_ROOTED == 0
            && !d.unregistered()
            && ROOT_CACHE.with(|c| cache_root(c, o, d))
        {
            // What `buffer_obj_data` does, the slot taken in the cache.
            d.flags.set(flags | oflags::GC_ROOTED | oflags::GC_BUFFERED);
            return;
        }
        with_state(|s| {
            buffer_obj_data(s, o, d);
            refill_root_cache(s);
        });
    }
}

/// `gc_possible_root` of an object: buffers `o` unless it already is
/// (`GC_MAY_LEAK`); returns its slot. Roots released by destructors during
/// a run are kept for the next one (they never trigger a nested run).
fn buffer_obj(s: &mut GcState, o: &Obj) -> Option<usize> {
    // Only the VM's own objects are buffered (the callers check).
    let d = o.downcast_ref::<ObjectData>()?;
    buffer_obj_data(s, o, d)
}

/// Refills [`ROOT_CACHE`] after the state handled a root the cache could
/// not: only while buffering takes a slot of the unused list or a new one
/// that makes no difference to the state but its count (no freed array
/// slot to reuse, no growth, no run due: [`headroom`], shared with the
/// headroom granted to `php-runtime`, which shrinks by the new slots).
#[inline(never)]
fn refill_root_cache(s: &mut GcState) {
    if s.protected || !s.roots.current {
        return;
    }
    let room = if php_runtime::ref_roots::has_freed_slot() {
        0
    } else {
        headroom(s)
    };
    let new = ROOT_CACHE.with(|c| s.roots.fill_cache(c, room));
    if new > 0 {
        php_runtime::ref_roots::shrink_headroom(new);
    }
}

/// Takes the top cached free slot for `o` (see [`RootCache`]), if there is
/// one and room.
#[inline]
fn cache_root(c: &RootCache, o: &Obj, d: &ObjectData) -> bool {
    let len = c.free_len.get();
    if len == 0 {
        return false;
    }
    let Some(k) = c.obj.iter().position(|p| p.get().is_null()) else {
        return false;
    };
    let top = len - 1;
    if top < c.fresh_left.get() {
        // A new slot: an array root freed meanwhile left a slot this one
        // would take instead (`buffer_obj_data`).
        if php_runtime::ref_roots::has_freed_slot() {
            return false;
        }
        c.fresh_left.set(top);
    }
    c.free_len.set(top);
    c.slot[k].set(c.free[usize::from(top)].get());
    c.handle[k].set(d.handle.get());
    c.data[k].set(std::ptr::from_ref(d));
    c.pos[k].set(php_runtime::ref_roots::alloc_position());
    c.obj[k].set(o.downgrade().into_raw());
    true
}

/// [`RootBuffer::remove`] of a cached object (see [`RootCache`]): its slot
/// goes back on top of the cached free slots.
#[inline]
fn uncache_root(c: &RootCache, addr: usize, handle: u32) -> bool {
    for k in 0..ROOT_CACHE_SIZE {
        let p = c.obj[k].get();
        if !p.is_null() && p as usize == addr && c.handle[k].get() == handle {
            c.obj[k].set(std::ptr::null());
            c.push_free(c.slot[k].get());
            php_runtime::ref_roots::release_position(c.pos[k].get());
            // SAFETY: `p` came from `into_raw` in `cache_root` and was
            // taken out of the cache just now.
            drop(unsafe { php_runtime::ObjWeak::from_raw(p) });
            return true;
        }
    }
    false
}

/// [`buffer_obj`] of `o`, whose data `d` the caller looked up. Inline: on
/// the hot path (a fresh object, a reusable slot) it is a few tests, a
/// slot taken from the unused list and the index stored, like php-src's
/// `gc_possible_root`.
#[inline]
fn buffer_obj_data(s: &mut GcState, o: &Obj, d: &ObjectData) -> Option<usize> {
    if s.protected {
        return None;
    }
    // An unregistered object (a `Closure::call` temporary) is not in the
    // store, so no handle names it: never buffered, like C's fake closure
    // with `GC_NULL`.
    if d.unregistered() {
        return None;
    }
    // php-src reads `GC_INFO` from the object itself; `GC_ROOTED` is it.
    #[cfg(debug_assertions)]
    s.roots.check_rooted(o, d);
    if d.flags.get() & oflags::GC_ROOTED != 0 {
        return None;
    }
    if !s.roots.has_unused() {
        if php_runtime::ref_roots::take_freed_slot() {
            // `GC_FETCH_UNUSED()`: the slot a buffered array or reference
            // left when it was freed (a `foreach` loop's array, buffered
            // again after a run, then freed with the loop): no new slot,
            // no threshold check. That root is still counted in
            // `ref_pending`; the object takes its place.
            s.ref_pending = s.ref_pending.saturating_sub(1);
        } else {
            // May set the buffered roots aside (the new root then starts
            // an empty buffer).
            note_new_slot(s);
        }
    }
    let i = s.roots.insert_new_with_data(o, d);
    d.flags.set(d.flags.get() | oflags::GC_BUFFERED);
    Some(i)
}

/// `a` was made to contain itself by value (`$t = &$a; $a[] = $t;`,
/// `ZArray::store_self_at`): a cycle of arrays alone. php-src finds it
/// through the array's root buffer entry (arrays are possible roots there);
/// here every run looks at the arrays registered by this call, and frees
/// those found unreachable by emptying them (`zend_hash_destroy` of a
/// garbage array whatever its count). Cold: call it where such an array
/// is made.
#[cold]
#[inline(never)]
pub fn self_array_created(a: &php_runtime::ZArray) {
    with_state(|s| {
        if s.self_arrays.len() >= s.self_arrays_prune_at {
            s.self_arrays.retain(php_runtime::WeakZArray::is_alive);
            s.self_arrays_prune_at = (s.self_arrays.len() * 2).max(16);
        }
        s.self_arrays.push(a.watch());
    });
}

/// The registered self-containing arrays still alive (pruning the others).
fn take_self_arrays(s: &mut GcState) -> Vec<php_runtime::ZArray> {
    s.self_arrays.retain(php_runtime::WeakZArray::is_alive);
    s.self_arrays_prune_at = (s.self_arrays.len() * 2).max(16);
    s.self_arrays
        .iter()
        .filter_map(php_runtime::WeakZArray::upgrade)
        .collect()
}

/// `OBJ_RELEASE(Z_OBJ(call->This))` after a native constructor called by
/// `new` (`ZEND_CALL_RELEASE_THIS`): the new object, still held by the
/// result of `new`, becomes a possible root. Call it before dropping the
/// call's handle.
pub(crate) fn released_ctor_this(o: &Obj) {
    root_obj(o);
}

impl RootBuffer {}

/// The buffered object (`oflags::GC_BUFFERED`) with `handle` at `addr` is
/// being freed: its root buffer entry goes (`GC_REMOVE_FROM_BUFFER`), and
/// its slot is the next one reused.
///
/// Inline: a constructed object freed while cached (most) leaves the cache
/// here; the rest is [`forget_root_slow`].
#[inline]
pub(crate) fn forget_root(addr: usize, handle: u32) {
    if !ROOT_CACHE.with(|c| uncache_root(c, addr, handle)) {
        forget_root_slow(addr, handle);
    }
}

/// [`forget_root`] of an object the cache does not hold.
#[cold]
#[inline(never)]
fn forget_root_slow(addr: usize, handle: u32) {
    if ROOT_CACHE.with(RootCache::has_room) {
        // The slot goes on top of the cached free slots, the top of the
        // unused list (see `RootCache`).
        let done = with_state_and_cache(|s| {
            if s.frozen.is_some() || !s.roots.current {
                return false;
            }
            if let Some(i) = s.roots.take_slot(addr, handle) {
                ROOT_CACHE.with(|c| c.push_free(i));
            }
            true
        });
        if done == Some(true) {
            return;
        }
    }
    with_state(|s| {
        s.roots.remove(addr, handle);
        if let Some(f) = &mut s.frozen {
            f.objs.remove(addr, handle);
        }
    });
}

/// Records the objects held by the variables of a frame being torn down
/// (`i_free_compiled_variables` → `gc_check_possible_root`), then the
/// handle the call held (`zend_leave_helper`): a closure's object
/// (`ZEND_CALL_CLOSURE`), or `$this` of `new` and of a method called on a
/// variable or a temporary (`ZEND_CALL_RELEASE_THIS`). `$this->m()`,
/// `parent::m()`/`self::m()` (same `$this` as `caller_this`, the calling
/// frame's) and calls made by internal code (`zend_call_function`) pass
/// `$this` without a reference of their own, so releasing it is no
/// possible root. Call it just before dropping a returning frame.
pub fn frame_released(f: &crate::vm::Frame, caller_this: Option<&Obj>) {
    cvs_released(f.slots.cvs());
    call_handle_released(f, caller_this);
}

/// The compiled variables' part of [`frame_released`]
/// (`i_free_compiled_variables`'s `gc_check_possible_root`, which php-src
/// reaches only for a refcounted value). Inline: a tag test per variable;
/// only an object, an array or a reference calls out ([`possible_root`]).
/// `possible_root` is not inlined, and calling it for every defined
/// variable cost a return ~10 instructions for each integer, float,
/// boolean, null or string it held (7.5 calls a return of a function of
/// eight variables).
#[inline(always)]
#[allow(clippy::inline_always)] // the loop of every returning frame with roots
pub(crate) fn cvs_released(cvs: &[crate::vm::CvSlot]) {
    for slot in cvs {
        if let Some(v) = slot.get() {
            if v.ty_in(
                php_runtime::tymask::OBJECT
                    | php_runtime::tymask::ARRAY
                    | php_runtime::tymask::REFERENCE,
            ) {
                possible_root(v);
            }
        }
    }
}

/// The call's own handle part of [`frame_released`]: a closure's object,
/// or `$this` unless the caller passed it without a reference of its own.
#[inline(always)]
#[allow(clippy::inline_always)] // two tests on every returning frame
pub(crate) fn call_handle_released(f: &crate::vm::Frame, caller_this: Option<&Obj>) {
    if let Some(c) = &f.closure() {
        root_obj(c);
    } else if let Some(this) = f.this_ref() {
        if !f.called_from_internal() && !caller_this.is_some_and(|t| Obj::ptr_eq(t, this)) {
            root_obj(this);
        }
    }
}

/// Called by root providers when they are about to buffer a new possible
/// root in a new slot (*before* adding it, so that a threshold run sees the
/// previous roots only, like `gc_possible_root_when_full`), unless a grant
/// from here lets them skip it.
///
/// Then grants `php-runtime` the headroom of the next new slots that would
/// change nothing here but `GcState::ref_pending` (php-src's inline
/// `GC_HAS_NEXT_UNUSED_UNDER_THRESHOLD()`): they neither grow the buffer
/// nor make a run due. `with_state` counts them and withdraws the grant
/// before anything else reads or changes the state, so the threshold, the
/// buffer size, `gc_status()` and the moment a run becomes due are what a
/// call per root gives.
pub fn note_possible_root() {
    with_state(|s| {
        if s.protected {
            return;
        }
        if !s.roots.has_unused() {
            note_new_slot(s);
        }
        s.ref_pending += 1;
        php_runtime::ref_roots::grant_headroom(headroom(s));
    });
}

/// How many more roots of `php-runtime` may take a new slot, one after
/// another with nothing else changing the state, before one of them would
/// make [`note_new_slot`] grow the buffer or make a run due: the `k`-th
/// (from 0) would count `used = first_unused + ref_pending + 1 + k`.
fn headroom(s: &GcState) -> usize {
    let next = s.roots.first_unused() + s.ref_pending + 1;
    // `grow_buffer` changes nothing once the buffer is at its maximum.
    let mut limit = if s.buf_size >= MAX_BUF_SIZE {
        usize::MAX
    } else {
        s.buf_size
    };
    if s.enabled && !s.active && !s.due {
        limit = limit.min(s.threshold);
    }
    limit.saturating_sub(next)
}

/// A new root is about to take a slot past those handed out (no freed slot
/// to reuse, `GC_HAS_UNUSED()` is false): the buffer grows when full, and
/// with `threshold - 1` slots handed out the new root triggers a run
/// (`GC_HAS_NEXT_UNUSED_UNDER_THRESHOLD`). The run cannot happen inside the
/// release (it may be in `Drop`): it is due at the next safe point, over
/// the roots buffered until now (frozen), not the new one.
#[inline]
fn note_new_slot(s: &mut GcState) {
    let used = s.roots.first_unused() + s.ref_pending + 1;
    if used >= s.buf_size {
        grow_buffer(s);
    }
    if used >= s.threshold && s.enabled && !s.active && !s.due {
        run_due(s);
    }
}

/// [`note_new_slot`] reached the threshold: the run is due.
#[cold]
#[inline(never)]
fn run_due(s: &mut GcState) {
    s.due = true;
    freeze(s);
    WANT_RUN.with(|w| w.set(true));
    crate::interrupt::raise_attention();
    crate::interrupt::raise_safe_point();
}

/// Sets the buffered roots aside for the due run (see [`Frozen`]); the
/// root about to be buffered goes to the emptied buffers.
#[cold]
#[inline(never)]
fn freeze(s: &mut GcState) {
    // Roots still frozen for a run that did not happen stay the oldest.
    thaw(s);
    let mut objs = std::mem::replace(&mut s.roots, RootBuffer::new_current());
    objs.set_current(false);
    let refs = php_runtime::ref_roots::stash();
    s.frozen = Some(Frozen { objs, refs });
    s.ref_pending = 0;
}

/// Puts frozen roots back into the buffers (ahead of the newer ones).
fn thaw(s: &mut GcState) {
    if let Some(f) = s.frozen.take() {
        let mut later = std::mem::replace(&mut s.roots, f.objs);
        later.set_current(false);
        s.roots.set_current(true);
        s.roots.append(later);
        php_runtime::ref_roots::unstash(f.refs);
        s.ref_pending = php_runtime::ref_roots::len();
    }
}

/// Runs `f`, the growth of a `php-runtime` root buffer, outside
/// `memory_get_usage()` (see [`RootBuffer`]).
fn persistent_scope(f: &mut dyn FnMut()) {
    php_memlimit::persistent(f);
}

/// `gc_grow_root_buffer`.
#[cold]
#[inline(never)]
fn grow_buffer(s: &mut GcState) {
    if s.buf_size >= MAX_BUF_SIZE {
        return;
    }
    let new = if s.buf_size < BUF_GROW_STEP {
        s.buf_size * 2
    } else {
        s.buf_size + BUF_GROW_STEP
    };
    s.buf_size = new.min(MAX_BUF_SIZE);
}

/// `gc_adjust_threshold`: the base threshold rises after unproductive
/// automatic runs and falls back after productive ones; the next run then
/// waits for enough new roots to pay for the live nodes this one
/// traversed (GH-9993).
fn adjust_threshold(s: &mut GcState, count: i64) {
    let mut base = s.base_threshold;
    if count < THRESHOLD_TRIGGER || s.roots.num_roots + s.ref_pending >= s.threshold {
        base = (base + THRESHOLD_STEP).min(THRESHOLD_MAX);
    } else if base > THRESHOLD_DEFAULT {
        base = base.saturating_sub(THRESHOLD_STEP).max(THRESHOLD_DEFAULT);
    }
    s.base_threshold = base;
    let live = s
        .visited
        .saturating_sub(usize::try_from(count).unwrap_or(0));
    let threshold = (live / THRESHOLD_COST_RATIO + FIRST_ROOT)
        .max(base)
        .min(THRESHOLD_MAX);
    grow_buffer_to(s, threshold);
    s.threshold = threshold;
}

/// `gc_grow_root_buffer_to`: doubles the buffer up to `GC_BUF_GROW_STEP`,
/// then grows it by whole steps, until it holds `min` roots.
fn grow_buffer_to(s: &mut GcState, min: usize) {
    let mut new = s.buf_size;
    if new >= min {
        return;
    }
    while new < min && new < BUF_GROW_STEP {
        new *= 2;
    }
    if new < min {
        new += (min - new).div_ceil(BUF_GROW_STEP) * BUF_GROW_STEP;
    }
    s.buf_size = new.min(MAX_BUF_SIZE);
}

/// Number of buffered possible roots (`num_roots`).
#[must_use]
pub fn num_roots() -> usize {
    let (mine, providers) = with_state(|s| {
        (
            s.roots.num_roots + s.frozen.as_ref().map_or(0, Frozen::len),
            s.providers.clone(),
        )
    })
    .unwrap_or_default();
    mine + providers.iter().map(|p| (p.len)()).sum::<usize>()
}

/// Whether an automatic collection is due. The VM checks this at its
/// safe point after an instruction and then calls [`Vm::gc_safe_point`].
#[inline]
#[must_use]
pub fn wants_run() -> bool {
    WANT_RUN.try_with(Cell::get).unwrap_or(false)
}

/// Holds back a due automatic collection while the destructors already
/// queued run (in C they ran at their objects' release, before the roots
/// that made the collection due were buffered): whether one was due, for
/// [`release_due_run`].
pub(crate) fn hold_due_run() -> bool {
    WANT_RUN.try_with(|w| w.replace(false)).unwrap_or(false)
}

/// Undoes [`hold_due_run`]: a collection that was due is due again.
pub(crate) fn release_due_run(was_due: bool) {
    if was_due {
        WANT_RUN.with(|w| w.set(true));
        crate::interrupt::raise_attention();
        crate::interrupt::raise_safe_point();
    }
}

/// `gc_compact` over positions: the roots at `used` (distinct) are
/// renumbered `0..used.len()`, those at a position past that moving into
/// the holes below it, the last root into the first hole (php-src's two
/// fingers). Returns each position's new one.
fn compact_positions(mut used: Vec<u32>) -> std::collections::HashMap<u32, u32> {
    used.sort_unstable();
    used.dedup();
    let m = u32::try_from(used.len()).unwrap_or(u32::MAX);
    let mut holes = Vec::new();
    let mut j = 0;
    for p in 0..m {
        while used.get(j).is_some_and(|&u| u < p) {
            j += 1;
        }
        if used.get(j) != Some(&p) {
            holes.push(p);
        }
    }
    let mut map = std::collections::HashMap::with_capacity(used.len());
    for &p in used.iter().take_while(|&&p| p < m) {
        map.insert(p, p);
    }
    for (&h, &p) in holes.iter().zip(used.iter().rev()) {
        map.insert(p, h);
    }
    map
}

/// `gc_compact` after a collection: the positions are dense again, the
/// objects' first (in buffer order), then the references' and arrays'.
fn renumber_positions(s: &mut GcState) {
    let mut n: u32 = 0;
    let frozen = s.frozen.as_mut().map(|f| &mut f.objs);
    let frozen_slots = frozen.into_iter().flat_map(|b| b.slots.iter_mut());
    for r in s.roots.slots.iter_mut().chain(frozen_slots).flatten() {
        r.pos = n;
        n += 1;
    }
    let mut others = php_runtime::ref_roots::positions();
    others.sort_unstable();
    let base = n;
    let rank = |p: u32| {
        let i = others.binary_search(&p).unwrap_or(0);
        base + u32::try_from(i).unwrap_or(0)
    };
    let next = base + u32::try_from(others.len()).unwrap_or(0);
    php_runtime::ref_roots::renumber_positions(&rank, next);
}

/// Resets the collector for a new request (`gc_reset`), with
/// `zend.enable_gc` as given.
pub(crate) fn request_startup(enable: bool) {
    // No array stays marked as buffered into the next request.
    php_runtime::ref_roots::clear_arrays();
    with_state(|s| {
        let providers = std::mem::take(&mut s.providers);
        // The objects that outlive the request are in no buffer.
        s.roots.set_current(false);
        // The buffer and the base threshold outlive the request; the run
        // cost depends on the live graph of the request.
        let (base, buf_size) = (s.base_threshold, s.buf_size);
        mirror_protected(true);
        *s = GcState {
            providers,
            threshold: base,
            base_threshold: base,
            buf_size,
            ..GcState::default()
        };
        renumber_positions(s);
    });
    WANT_RUN.with(|w| w.set(false));
    set_enabled(enable);
}

/// Starts `gc_status()['application_time']` at request startup, as
/// `gc_reset()` sets `GC_G(activated_at)` from `zend_activate()`; a worker
/// serving many requests would otherwise count from its first one.
pub(crate) fn mark_activated() {
    with_state(|s| s.activated_at = Instant::now());
}

/// Statistics reported by `gc_status()` (`zend_gc_status`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GcStatus {
    /// `running`.
    pub running: bool,
    /// `protected`.
    pub protected: bool,
    /// `full`.
    pub full: bool,
    /// `runs`.
    pub runs: u64,
    /// `collected`.
    pub collected: u64,
    /// `threshold`.
    pub threshold: usize,
    /// `buffer_size`.
    pub buffer_size: usize,
    /// `roots`.
    pub roots: usize,
    /// `application_time` (seconds).
    pub application_time: f64,
    /// `collector_time` (seconds).
    pub collector_time: f64,
    /// `destructor_time` (seconds).
    pub destructor_time: f64,
    /// `free_time` (seconds).
    pub free_time: f64,
}

/// `zend_gc_get_status`.
#[must_use]
pub fn status() -> GcStatus {
    let roots = num_roots();
    with_state(|s| GcStatus {
        running: s.active,
        protected: s.protected,
        full: s.full,
        runs: s.runs,
        collected: s.collected,
        threshold: s.threshold,
        buffer_size: s.buf_size,
        roots,
        application_time: s.activated_at.elapsed().as_secs_f64(),
        collector_time: s.collector_time.as_secs_f64(),
        destructor_time: s.dtor_time.as_secs_f64(),
        free_time: s.free_time.as_secs_f64(),
    })
    .unwrap_or(GcStatus {
        running: false,
        protected: true,
        full: false,
        runs: 0,
        collected: 0,
        threshold: THRESHOLD_DEFAULT,
        buffer_size: DEFAULT_BUF_SIZE,
        roots,
        application_time: 0.0,
        collector_time: 0.0,
        destructor_time: 0.0,
        free_time: 0.0,
    })
}

/// Registers the `gc_*` builtins, the `zend.enable_gc` modify handler and
/// the traversal of the engine's native object states.
pub(crate) fn register(vm: &mut Vm) {
    php_runtime::ref_roots::set_persistent_scope(Some(persistent_scope));
    builtins::register(vm);
    traverse::register_engine_traversals();
    let on = vm.ini.get_bool("zend.enable_gc");
    request_startup(on);
}

impl Vm {
    /// Runs a due automatic collection. The VM calls this at a safe point
    /// (between instructions) when [`wants_run`] is set.
    ///
    /// # Errors
    /// Propagates exceptions thrown by destructors of garbage objects.
    pub fn gc_safe_point(&mut self) -> VmResult<()> {
        WANT_RUN.with(|w| w.set(false));
        // The run looks at the frozen roots only: those buffered since
        // (`late`) are set aside until it is over.
        let due = with_state(|s| {
            let due = std::mem::take(&mut s.due) && !s.active && s.enabled;
            if !due {
                thaw(s);
                return None;
            }
            let Some(f) = s.frozen.take() else {
                return Some(Frozen::default());
            };
            let mut objs = std::mem::replace(&mut s.roots, f.objs);
            objs.set_current(false);
            s.roots.set_current(true);
            let late = Frozen {
                objs,
                refs: php_runtime::ref_roots::stash(),
            };
            php_runtime::ref_roots::unstash(f.refs);
            Some(late)
        });
        let Some(Some(late)) = due else {
            return Ok(());
        };
        let r = self.gc_run(collect::Mode::Auto);
        // php-src buffers the late roots after the run.
        with_state(|s| {
            s.roots.append(late.objs);
            php_runtime::ref_roots::unstash(late.refs);
            s.ref_pending = php_runtime::ref_roots::len();
            renumber_positions(s);
        });
        let count = r?;
        with_state(|s| adjust_threshold(s, count));
        Ok(())
    }

    /// `gc_collect_cycles()`: an explicit collection. Returns the number of
    /// freed objects and arrays.
    ///
    /// # Errors
    /// Propagates exceptions thrown by destructors of garbage objects.
    pub fn gc_collect_cycles(&mut self) -> VmResult<i64> {
        WANT_RUN.with(|w| w.set(false));
        with_state(|s| {
            s.due = false;
            thaw(s);
        });
        self.gc_run(collect::Mode::Full)
    }
}
