// Derived from php-src Zend/zend_gc.c, Zend/zend_gc.h. Similarity metric to original: 0%
//   Copyright © Zend Technologies Ltd., a subsidiary company of Perforce Software, Inc., and Contributors.
//   Authors: David Wang <planetbeing@gmail.com>, Dmitry Stogov <dmitry@php.net>
// Rust port: Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// SPDX-License-Identifier: BSD-3-Clause
//! The root buffer (`GC_G(buf)`, `gc_possible_root`, `GC_REMOVE_FROM_BUFFER`,
//! `gc_compact`, `Zend/zend_gc.c`): the arrays and objects that may be part
//! of an unreachable cycle, for the VM's cycle collector.
//!
//! It is php-src's: one list for both kinds, without a count of what is in
//! it. A slot holds the block's address, and the block's `GC_INFO` word holds
//! the number of the slot (an array's beside its count,
//! [`ZArray::gc_root_mark`]; an object's at [`OBJ_INFO_AT`]). So "is it in the
//! buffer" is one load in the block's own header, a root leaves the buffer
//! with one store, that links its slot into the list of the unused ones
//! (`GC_LINK_UNUSED`), and the next root takes the slot left last
//! (`GC_FETCH_UNUSED`), else the next one never used, while the collector's
//! threshold is not reached (`GC_HAS_NEXT_UNUSED_UNDER_THRESHOLD`). The slots'
//! order is the one a collection follows.
//!
//! A [`PhpRef`] is never in it: `gc_check_possible_root` looks through a
//! reference, to the array or object it holds. Nothing is recorded until the
//! collector turns recording on.
//!
//! **Roots that come late.** A root that reaches the threshold starts a
//! collection in php-src, there and then, over the roots before it, and is
//! buffered after it. Here the collection waits for the VM's next safe point:
//! [`set_aside`] leaves the roots where they are, and those that come until
//! then go on a second list, the late ones, whose `GC_INFO` has [`LATE`] set.
//! They are none of the collection's ([`run_starts`]) and are buffered after it
//! ([`add_late`]). All this is off the quick paths: their pointer to the slots
//! is null meanwhile.

use crate::array::{ArrBox, ZArray};
use crate::hint::unexpected;
use crate::reference::PhpRef;
use crate::value::{Kind, Obj, Value};
use std::alloc::{self, Layout};
use std::cell::{Cell, UnsafeCell};
use std::collections::BTreeMap;
use std::mem::ManuallyDrop;
use std::ptr;

/// Where an object of the VM's has its flags, from the start of its block (the
/// VM asserts these two offsets). Only its objects are ever in the buffer.
pub const OBJ_FLAGS_AT: usize = 16 + 4;
/// Where an object of the VM's has its `GC_INFO`: the number of its slot, 0
/// while it is not in the buffer.
pub const OBJ_INFO_AT: usize = 16 + 20 + 2 * size_of::<usize>();
/// The flag of an object that is in the buffer: releasing it changes nothing.
/// (Not of one set aside for a collection that is due, or late for one that
/// runs: [`set_aside`], [`run_starts`].)
pub const OBJ_ROOTED: u32 = 1 << 9;
/// The flag of an object that is or was in the buffer.
pub const OBJ_BUFFERED: u32 = 1 << 4;

/// The bit of an array's or a reference's `GC_INFO` that says that the rest
/// of it is no slot of the root buffer but the block's number in the graph of
/// the collection that is running. The collector sets it on blocks that are
/// not in the buffer, and clears it before anything is released.
pub const GC_NODE: u32 = 1 << 30;

/// The bit of a `GC_INFO` that says that the rest of it is the block's place
/// among the late roots (see the module's documentation).
const LATE: u32 = 1 << 29;

/// The number of slots there may be: their numbers stay below [`LATE`].
const MAX_SLOTS: u32 = LATE;

/// `GC_FIRST_ROOT`: slot 0 is none (`GC_INVALID`).
const FIRST_ROOT: u32 = 1;

/// The slots the buffer starts with.
const MIN_SLOTS: u32 = 1024;

/// A request that needed more slots than this gives them back.
const KEPT_SLOTS: u32 = 8192;

/// A slot (`gc_root_buffer`): the address of the block, and in its two low
/// bits (blocks are aligned to four bytes at least) one of the four below.
type Slot = *mut ();
/// An object.
const OBJECT: usize = 0;
/// An array.
const ARRAY: usize = 1;
/// No root: above the two bits is the next slot of the list of unused ones
/// (`GC_UNUSED`).
const UNUSED: usize = 2;
/// Garbage of the running collection that was no root (`GC_GARBAGE`): it only
/// holds its place.
const GARBAGE: usize = 3;
const KIND: usize = 3;

/// The slot that links to slot `next` in the list of unused ones.
#[inline(always)]
#[allow(clippy::inline_always)] // two instructions
fn unused_slot(next: u32) -> Slot {
    ptr::without_provenance_mut(((next as usize) << 2) | UNUSED)
}

/// The slot after `s` in the list of unused ones.
#[inline(always)]
#[allow(clippy::inline_always, clippy::cast_possible_truncation)] // a shift
fn next_unused(s: Slot) -> u32 {
    debug_assert_eq!(s.addr() & KIND, UNUSED);
    (s.addr() >> 2) as u32
}

/// Runs what it is given outside `memory_get_usage()`.
type Persistent = fn(&mut dyn FnMut());

/// What the quick paths read and write (`GC_G()`), in a thread-local without a
/// destructor: a load or store at a fixed offset from the thread pointer.
struct Hot {
    /// The slots, for a root that comes; null when it has to go the long way:
    /// nothing is recorded, or [`Hot::slots`] is null.
    note: Cell<*mut Slot>,
    /// The slots, for a root that leaves; null when it has to go the long way:
    /// there are none, or there are late roots, or may be.
    slots: Cell<*mut Slot>,
    /// `GC_G(unused)`: the slot left last, 0 for none.
    unused: Cell<u32>,
    /// `GC_G(first_unused)`: the slots from here on were never used.
    next: Cell<u32>,
    /// The first slot that may not be taken without asking: the smaller one of
    /// `granted` and `cap`.
    limit: Cell<u32>,
    /// `GC_G(num_roots)`.
    num: Cell<u32>,

    /// Whether roots are recorded (`!GC_G(gc_protected)`).
    recording: Cell<bool>,
    /// The roots in the buffer wait for a collection: those that come now are
    /// late ones.
    due: Cell<bool>,
    /// The slots, null before the first root and at the thread's end.
    base: Cell<*mut Slot>,
    /// How many there is room for.
    cap: Cell<u32>,
    /// The first slot the collector wants to be asked for ([`set_limit`]).
    granted: Cell<u32>,
    /// Called for a root that takes it (`gc_possible_root_when_full`).
    notify: Cell<Option<fn()>>,
    /// Runs the buffer's growth outside `memory_get_usage()`: php-src allocates
    /// its root buffer persistently (`pemalloc`).
    persistent: Cell<Option<Persistent>>,
    /// Sends every root the long way ([`without_quick_paths`]).
    long_way: Cell<bool>,
}

/// What is there while a collection is due or runs, and what frees the slots at
/// the thread's end.
struct Rest {
    /// The late roots in the order they came; null for one that is gone.
    late: Vec<Slot>,
    /// The late roots that are in the buffer too, by address: an object set
    /// aside that was released again. Its `GC_INFO` has its slot, and this its
    /// place in `late`.
    twice: BTreeMap<usize, u32>,
}

impl Drop for Rest {
    fn drop(&mut self) {
        HOT.with(|h| {
            h.next.set(FIRST_ROOT);
            h.unused.set(0);
            h.num.set(0);
            free_slots(h);
        });
    }
}

thread_local! {
    static HOT: Hot = const {
        Hot {
            note: Cell::new(ptr::null_mut()),
            slots: Cell::new(ptr::null_mut()),
            unused: Cell::new(0),
            next: Cell::new(FIRST_ROOT),
            limit: Cell::new(0),
            num: Cell::new(0),
            recording: Cell::new(false),
            due: Cell::new(false),
            base: Cell::new(ptr::null_mut()),
            cap: Cell::new(0),
            granted: Cell::new(MAX_SLOTS),
            notify: Cell::new(None),
            persistent: Cell::new(None),
            long_way: Cell::new(false),
        }
    };
    static REST: UnsafeCell<Rest> = const {
        UnsafeCell::new(Rest {
            late: Vec::new(),
            twice: BTreeMap::new(),
        })
    };
}

/// Runs `f` on [`REST`]; `None` at the thread's end, once it is gone.
fn with_rest<R>(f: impl FnOnce(&mut Rest) -> R) -> Option<R> {
    // SAFETY: it is reached through this function only, and none of the
    // closures passed to it calls anything that could reach it again: they
    // move addresses and numbers, and what they allocate or free runs no PHP
    // code and releases no value.
    REST.try_with(|r| f(unsafe { &mut *r.get() })).ok()
}

/// Sets what the quick paths go by; `plain` if no root is late, and none that
/// comes now is.
fn refresh(h: &Hot, plain: bool) {
    let slots = if plain && !h.long_way.get() {
        h.base.get()
    } else {
        ptr::null_mut()
    };
    h.slots.set(slots);
    h.note.set(if h.recording.get() {
        slots
    } else {
        ptr::null_mut()
    });
    h.limit.set(h.granted.get().min(h.cap.get()));
}

/// Runs `f` in the [`Hot::persistent`] scope.
fn persistent(h: &Hot, f: &mut dyn FnMut()) {
    match h.persistent.get() {
        Some(scope) => scope(f),
        None => f(),
    }
}

/// `gc_grow_root_buffer`: twice the slots. `false` if there can't be more, or
/// the thread ends.
#[cold]
#[inline(never)]
fn grow(h: &Hot) -> bool {
    let old = h.cap.get();
    let cap = (old * 2).clamp(MIN_SLOTS, MAX_SLOTS);
    let (Ok(was), Ok(layout)) = (
        Layout::array::<Slot>(old as usize),
        Layout::array::<Slot>(cap as usize),
    ) else {
        return false;
    };
    // (Its first use registers the destructor that frees the slots.)
    let Some(none_late) = with_rest(|r| r.late.is_empty()) else {
        return false;
    };
    if cap == old {
        return false;
    }
    persistent(h, &mut || {
        // SAFETY: the layouts are not empty, and `base` is what was allocated
        // here with `cap` slots, unless there are none yet.
        let p = unsafe {
            if old == 0 {
                alloc::alloc(layout)
            } else {
                alloc::realloc(h.base.get().cast(), was, layout.size())
            }
        };
        if p.is_null() {
            alloc::handle_alloc_error(layout);
        }
        #[allow(clippy::cast_ptr_alignment)] // the layout is a slot's
        h.base.set(p.cast());
    });
    h.cap.set(cap);
    refresh(h, none_late && !h.due.get());
    true
}

/// Gives the slots back, of which none is in use.
fn free_slots(h: &Hot) {
    let (base, cap) = (h.base.replace(ptr::null_mut()), h.cap.replace(0));
    refresh(h, true);
    if let (false, Ok(layout)) = (base.is_null(), Layout::array::<Slot>(cap as usize)) {
        // SAFETY: `grow` allocated them so.
        persistent(h, &mut || unsafe { alloc::dealloc(base.cast(), layout) });
    }
}

/// Puts `root` in a slot (`gc_possible_root` from `GC_HAS_UNUSED()` on); its
/// number, or 0 when it has to go the long way, with nothing changed.
#[inline(always)]
#[allow(clippy::inline_always)] // the body of its two users
fn take_slot(h: &Hot, root: Slot) -> u32 {
    let slots = h.note.get();
    if unexpected(slots.is_null()) {
        return 0;
    }
    let mut i = h.unused.get();
    // SAFETY: a slot on the list of unused ones was used before, and `next` is
    // below `cap`: both are among the slots.
    unsafe {
        if i != 0 {
            h.unused.set(next_unused(*slots.add(i as usize)));
        } else {
            i = h.next.get();
            if unexpected(i >= h.limit.get()) {
                return 0;
            }
            h.next.set(i + 1);
        }
        *slots.add(i as usize) = root;
    }
    h.num.set(h.num.get() + 1);
    i
}

/// `gc_remove_from_roots`: slot `i` of `slots`, which is in use, is the next one
/// taken.
#[inline(always)]
#[allow(clippy::inline_always)] // a few stores
fn leave_slot(h: &Hot, slots: *mut Slot, i: u32) {
    debug_assert!(i >= FIRST_ROOT && i < h.next.get());
    // SAFETY: a number in a block's `GC_INFO` is that of its slot.
    unsafe {
        let slot = slots.add(i as usize);
        debug_assert_ne!((*slot).addr() & KIND, UNUSED);
        *slot = unused_slot(h.unused.replace(i));
    }
    h.num.set(h.num.get() - 1);
}

/// A slot for `root`, whether roots are recorded or not and without asking the
/// collector (`gc_add_garbage`, and the roots that waited for a run to end);
/// 0 if there can't be more.
fn any_slot(h: &Hot, root: Slot) -> u32 {
    if h.unused.get() == 0 && h.next.get() >= h.cap.get() && !grow(h) {
        return 0;
    }
    let slots = h.base.get();
    let mut i = h.unused.get();
    // SAFETY: as in `take_slot`.
    unsafe {
        if i != 0 {
            h.unused.set(next_unused(*slots.add(i as usize)));
        } else {
            i = h.next.get();
            h.next.set(i + 1);
        }
        *slots.add(i as usize) = root;
    }
    h.num.set(h.num.get() + 1);
    i
}

/// A root that can't take a slot at once: what its `GC_INFO`, now `info`,
/// becomes. `None` if it is not recorded.
///
/// `info` is not 0 when the object is on one of the two lists already, but not
/// the one it goes to now.
#[cold]
#[inline(never)]
fn note_the_long_way(root: Slot, info: u32) -> Option<u32> {
    HOT.with(|h| {
        if !h.recording.get() {
            return None;
        }
        if !h.due.get() && h.unused.get() == 0 && h.next.get() >= h.granted.get() {
            // `gc_possible_root_when_full`: the buffer grows, or its roots are
            // set aside for a run before this one is added.
            if let Some(f) = h.notify.get() {
                f();
            }
            if !h.due.get() && h.next.get() >= h.granted.get() {
                return None;
            }
        }
        if h.due.get() {
            return late_root(root, info);
        }
        let i = any_slot(h, root);
        if info & LATE != 0 && i != 0 {
            // Late for the run that is on, whose destructors release it: a root
            // like any other until it is over.
            with_rest(|r| r.twice.insert(root.addr() & !KIND, info & !LATE));
        }
        (i != 0).then_some(i)
    })
}

/// Puts `root` on the list of the late ones.
fn late_root(root: Slot, info: u32) -> Option<u32> {
    with_rest(|r| {
        let k = u32::try_from(r.late.len()).ok().filter(|&k| k < LATE)?;
        if r.late.len() == r.late.capacity() {
            let more = r.late.len().max(MIN_SLOTS as usize);
            HOT.with(|h| persistent(h, &mut || r.late.reserve_exact(more)));
        }
        r.late.push(root);
        if info == 0 {
            return Some(LATE | k);
        }
        debug_assert_eq!(info & LATE, 0);
        r.twice.insert(root.addr() & !KIND, k);
        Some(info)
    })
    .flatten()
}

/// `gc_possible_root` of an array one of whose handles is being released while
/// others remain (the VM calls it at the release sites that check, never at the
/// `_nogc` ones). The callers test `GC_MAY_LEAK`: it is neither in the buffer
/// nor immutable ([`ZArray::gc_root_mark`] is 0).
#[inline(never)]
pub fn array_released(a: &ZArray) {
    debug_assert_eq!(a.gc_root_mark(), 0);
    let block = a.block();
    HOT.with(|h| {
        let i = take_slot(h, tagged(block, ARRAY));
        if unexpected(i == 0) {
            return array_released_the_long_way(a);
        }
        // SAFETY: `a` keeps the block alive.
        unsafe { ZArray::set_block_mark(block, i) };
    });
}

/// The slot of the array block `p`.
#[inline(always)]
#[allow(clippy::inline_always)] // an addition
fn tagged(p: *const ArrBox, kind: usize) -> Slot {
    p.cast_mut().cast::<()>().map_addr(|a| a | kind)
}

#[cold]
#[inline(never)]
fn array_released_the_long_way(a: &ZArray) {
    let block = a.block();
    if let Some(info) = note_the_long_way(tagged(block, ARRAY), 0) {
        // SAFETY: `a` keeps the block alive.
        unsafe { ZArray::set_block_mark(block, info) };
    }
}

/// `gc_possible_root` of an object that stays held by others. The callers test
/// `GC_MAY_LEAK`: it has not [`OBJ_ROOTED`], and can be a root.
///
/// # Safety
/// `o` is an object of the VM's: its block has the words at [`OBJ_FLAGS_AT`]
/// and [`OBJ_INFO_AT`].
#[inline(never)]
pub unsafe fn object_released(o: &Obj) {
    let p = o.as_raw().as_ptr();
    HOT.with(|h| {
        let i = take_slot(h, p);
        // SAFETY: the caller's.
        unsafe {
            if unexpected(i == 0) {
                return object_released_the_long_way(o);
            }
            // (On the quick path nothing is set aside, nor late.)
            debug_assert_eq!(obj_info(p).get(), 0);
            obj_info(p).set(i);
            let flags = obj_flags(p);
            flags.set(flags.get() | OBJ_ROOTED | OBJ_BUFFERED);
        }
    });
}

#[cold]
#[inline(never)]
unsafe fn object_released_the_long_way(o: &Obj) {
    let p = o.as_raw().as_ptr();
    // SAFETY: the caller's.
    unsafe {
        if let Some(info) = note_the_long_way(p, obj_info(p).get()) {
            obj_info(p).set(info);
            let flags = obj_flags(p);
            flags.set(flags.get() | OBJ_ROOTED | OBJ_BUFFERED);
        }
    }
}

/// `GC_INFO` of the object whose block is at `p`.
///
/// # Safety
/// `p` is the block of an object of the VM's, which lives while the word is
/// used.
#[inline(always)]
#[allow(clippy::inline_always)] // an addition
unsafe fn obj_info<'a>(p: Slot) -> &'a Cell<u32> {
    // SAFETY: the caller's; the VM asserts the offset.
    unsafe { &*p.byte_add(OBJ_INFO_AT).cast::<Cell<u32>>() }
}

/// The flags of the object whose block is at `p`.
///
/// # Safety
/// As [`obj_info`].
#[inline(always)]
#[allow(clippy::inline_always)] // an addition
unsafe fn obj_flags<'a>(p: Slot) -> &'a Cell<u32> {
    // SAFETY: the caller's; the VM asserts the offset.
    unsafe { &*p.byte_add(OBJ_FLAGS_AT).cast::<Cell<u32>>() }
}

/// `GC_REMOVE_FROM_BUFFER` of a block being freed whose `GC_INFO` is `info`
/// (not 0). (Its word is left as it is.)
#[inline(never)]
pub fn root_freed(info: u32) {
    leave(info);
}

/// [`root_freed`], where it is one of the things a function does.
#[inline(always)]
#[allow(clippy::inline_always)] // two users, and a few stores
pub(crate) fn leave(info: u32) {
    HOT.with(|h| {
        let slots = h.slots.get();
        if unexpected(slots.is_null()) {
            return leave_the_long_way(info);
        }
        leave_slot(h, slots, info);
    });
}

#[cold]
#[inline(never)]
fn leave_the_long_way(info: u32) {
    HOT.with(|h| {
        with_rest(|r| {
            if info & LATE != 0 {
                if let Some(root) = r.late.get_mut((info & !LATE) as usize) {
                    *root = ptr::null_mut();
                }
                return;
            }
            let slots = h.base.get();
            debug_assert!(info < h.next.get());
            if slots.is_null() || info >= h.next.get() {
                return;
            }
            // SAFETY: a slot in use.
            let block = unsafe { (*slots.add(info as usize)).addr() } & !KIND;
            if let Some(k) = r.twice.remove(&block) {
                r.late[k as usize] = ptr::null_mut();
            }
            leave_slot(h, slots, info);
        });
    });
}

/// `GC_REMOVE_FROM_BUFFER` of an array that lives on
/// (`zend_gc_remove_root_tmpvars`).
pub fn unroot_array(a: &ZArray) {
    let info = a.gc_root_mark();
    // (An immutable array's is past every slot.)
    if info != 0 && info < LATE {
        leave(info);
        // SAFETY: `a` keeps the block alive.
        unsafe { ZArray::set_block_mark(a.block(), 0) };
    }
}

/// [`unroot_array`] of an object.
///
/// # Safety
/// As [`object_released`].
pub unsafe fn unroot_object(o: &Obj) {
    let p = o.as_raw().as_ptr();
    // SAFETY: the caller's.
    unsafe {
        let info = obj_info(p).get();
        if info != 0 && info < LATE {
            leave(info);
            set_root(p, 0);
        }
    }
}

/// Tells the block of `root`, an object or an array that is alive, its
/// `GC_INFO`: it is in the buffer, or not (0).
///
/// # Safety
/// `root` was made of a block that is alive.
unsafe fn set_root(root: Slot, info: u32) {
    // SAFETY: the caller's.
    unsafe {
        if root.addr() & KIND == ARRAY {
            ZArray::set_block_mark(root.map_addr(|a| a & !KIND).cast(), info);
            return;
        }
        debug_assert_eq!(root.addr() & KIND, OBJECT);
        obj_info(root).set(info);
        set_rooted(root, info != 0);
    }
}

/// Sets or clears [`OBJ_ROOTED`] of `root`, if it is an object.
///
/// # Safety
/// As [`set_root`].
unsafe fn set_rooted(root: Slot, on: bool) {
    if root.addr() & KIND != OBJECT || root.is_null() {
        return;
    }
    // SAFETY: the caller's.
    let flags = unsafe { obj_flags(root) };
    flags.set(if on {
        flags.get() | OBJ_ROOTED
    } else {
        flags.get() & !OBJ_ROOTED
    });
}

/// The slots used so far (some of them may be unused again).
fn slots<'a>(h: &Hot) -> &'a [Cell<Slot>] {
    let base = h.base.get();
    if base.is_null() {
        return &[];
    }
    let n = (h.next.get() - FIRST_ROOT) as usize;
    // SAFETY: they were written, and the buffer does not grow while the callers
    // look at them. (Cells: some of them leave slots meanwhile.)
    unsafe { std::slice::from_raw_parts(base.add(FIRST_ROOT as usize).cast(), n) }
}

/// Whether `s` holds an object or an array.
#[inline]
fn is_root(s: Slot) -> bool {
    s.addr() & KIND <= ARRAY
}

/// What is in a slot, to look at: the handles are none of their own.
#[derive(Debug)]
pub enum Root {
    /// An object.
    Object(ManuallyDrop<Obj>),
    /// An array.
    Array(ManuallyDrop<ZArray>),
}

impl Root {
    fn of(s: Slot) -> Option<Root> {
        let p = ptr::NonNull::new(s.map_addr(|a| a & !KIND))?;
        // SAFETY: a handle of either is this one pointer
        // (`repr(transparent)`), and the block is alive: a root leaves the
        // buffer before it is freed. The copy is never dropped.
        unsafe {
            match s.addr() & KIND {
                OBJECT => Some(Root::Object(std::mem::transmute::<
                    ptr::NonNull<()>,
                    ManuallyDrop<Obj>,
                >(p))),
                ARRAY => Some(Root::Array(std::mem::transmute::<
                    ptr::NonNull<()>,
                    ManuallyDrop<ZArray>,
                >(p))),
                _ => None,
            }
        }
    }
}

/// The root in slot `i`.
#[must_use]
pub fn root(i: u32) -> Option<Root> {
    HOT.with(|h| {
        let i = i.checked_sub(FIRST_ROOT)?;
        Root::of(slots(h).get(i as usize)?.get())
    })
}

/// Calls `f` for the roots in the order of their slots. (`f` takes and leaves no
/// slot.)
pub fn for_each(f: &mut dyn FnMut(Root)) {
    HOT.with(|h| {
        slots(h)
            .iter()
            .map(Cell::get)
            .filter_map(Root::of)
            .for_each(f);
    });
}

/// `GC_G(num_roots)`: the slots in use.
#[must_use]
pub fn listed() -> u32 {
    HOT.with(|h| h.num.get())
}

/// `GC_G(first_unused)`: the slot after the last one ever used.
#[must_use]
pub fn first_unused() -> u32 {
    HOT.with(|h| h.next.get())
}

/// The roots, late ones too.
#[must_use]
pub fn len() -> usize {
    let late = |r: &mut Rest| r.late.iter().filter(|s| !s.is_null()).count() - r.twice.len();
    listed() as usize + with_rest(late).unwrap_or(0)
}

/// The collector wants to be told before a root takes slot `n` or one after it
/// ([`set_notify`]).
pub fn set_limit(n: usize) {
    HOT.with(|h| {
        let n = u32::try_from(n).unwrap_or(MAX_SLOTS).min(MAX_SLOTS);
        h.granted.set(n);
        h.limit.set(n.min(h.cap.get()));
    });
}

/// Sets the function called before a root takes the slot of [`set_limit`]: it
/// sets another limit, or the roots aside.
pub fn set_notify(f: Option<fn()>) {
    HOT.with(|h| h.notify.set(f));
}

/// Sets the function the buffer's growth runs in (the VM's
/// `php_memlimit::persistent`).
pub fn set_persistent_scope(f: Option<Persistent>) {
    HOT.with(|h| h.persistent.set(f));
}

/// Turns recording on or off; returns the previous setting.
pub fn set_recording(on: bool) -> bool {
    HOT.with(|h| {
        h.note.set(if on { h.slots.get() } else { ptr::null_mut() });
        h.recording.replace(on)
    })
}

/// Sends every root the long way, which leaves what the quick paths do: for the
/// test that says so.
#[doc(hidden)]
pub fn without_quick_paths(on: bool) {
    HOT.with(|h| {
        h.long_way.set(on);
        refresh(
            h,
            !h.due.get() && with_rest(|r| r.late.is_empty()) == Some(true),
        );
    });
}

/// A run is due over the roots there are: those that come from now on are late
/// for it. An object set aside that is released again is one of them; an array
/// is not (its mark is in the word a release tests).
pub fn set_aside() {
    HOT.with(|h| {
        h.due.set(true);
        refresh(h, false);
        for s in slots(h).iter().map(Cell::get) {
            // SAFETY: what is in the buffer is alive.
            unsafe { set_rooted(s, false) };
        }
    });
}

/// The run that was due starts: the roots set aside are the buffer's again, as
/// are those that come from now on. The late ones wait until it is over.
pub fn run_starts() {
    HOT.with(|h| {
        h.due.set(false);
        let late = with_rest(|r| {
            for &s in &r.late {
                // SAFETY: a late root that was freed is null.
                unsafe { set_rooted(s, false) };
            }
            !r.late.is_empty()
        });
        for s in slots(h).iter().map(Cell::get) {
            // SAFETY: what is in the buffer is alive.
            unsafe { set_rooted(s, true) };
        }
        refresh(h, late != Some(true));
    });
}

/// The run is over, or none is due any more: the late roots are buffered in the
/// order they came, those that are not in the buffer already.
pub fn add_late() {
    HOT.with(|h| {
        if h.due.replace(false) {
            for s in slots(h).iter().map(Cell::get) {
                // SAFETY: what is in the buffer is alive.
                unsafe { set_rooted(s, true) };
            }
        }
        let rest = with_rest(|r| (std::mem::take(&mut r.late), std::mem::take(&mut r.twice)));
        refresh(h, true);
        let Some((mut late, twice)) = rest else {
            return;
        };
        for k in twice.into_values() {
            late[k as usize] = ptr::null_mut();
        }
        for &s in late.iter().filter(|s| !s.is_null()) {
            // SAFETY: a late root that was freed is null.
            unsafe { set_root(s, any_slot(h, s)) };
        }
        persistent(h, &mut || drop(std::mem::take(&mut late)));
    });
}

/// `gc_compact`: the last roots move into the unused slots, the last one into
/// the first, until there are none. `moved` is told from where and where to.
pub fn compact(moved: &mut dyn FnMut(u32, u32)) {
    HOT.with(|h| {
        let n = h.num.get();
        if n + FIRST_ROOT == h.next.get() {
            return;
        }
        let all = slots(h);
        let kept = n as usize;
        let mut last = all.len();
        for free in 0..kept {
            if all[free].get().addr() & KIND != UNUSED {
                continue;
            }
            // (As many are in use past `kept` as are unused before it.)
            last = all[..last]
                .iter()
                .rposition(|s| s.get().addr() & KIND != UNUSED)
                .unwrap_or(free);
            let s = all[last].get();
            all[free].set(s);
            let (from, to) = (slot_number(last), slot_number(free));
            if is_root(s) {
                // SAFETY: what is in the buffer is alive. Its flags stay.
                unsafe {
                    if s.addr() & KIND == ARRAY {
                        set_root(s, to);
                    } else {
                        obj_info(s).set(to);
                    }
                }
            }
            moved(from, to);
        }
        h.unused.set(0);
        h.next.set(n + FIRST_ROOT);
    });
}

/// The number of the `i`-th slot.
#[allow(clippy::cast_possible_truncation)] // below `MAX_SLOTS`
fn slot_number(i: usize) -> u32 {
    i as u32 + FIRST_ROOT
}

/// The roots that `gone` names leave the buffer and live on (the black ones of
/// `gc_collect_roots`). [`compact`] comes next.
pub fn release_roots(mut gone: impl FnMut(u32) -> bool) {
    HOT.with(|h| {
        let base = h.base.get();
        for (s, i) in slots(h).iter().map(Cell::get).zip(FIRST_ROOT..) {
            if is_root(s) && gone(i) {
                release(h, base, s, i);
            }
        }
    });
}

/// `s`, the root in slot `i` of `base`, leaves the buffer and lives on.
fn release(h: &Hot, base: *mut Slot, s: Slot, i: u32) {
    leave_slot(h, base, i);
    let twice = if h.slots.get().is_null() {
        with_rest(|r| r.twice.remove(&(s.addr() & !KIND))).flatten()
    } else {
        None
    };
    // SAFETY: what is in the buffer is alive.
    unsafe {
        set_root(s, 0);
        if let Some(k) = twice {
            // It is a late root yet.
            obj_info(s).set(LATE | k);
        }
    }
}

/// Slot `i` is given back: its root lives on.
pub fn release_slot(i: u32) {
    HOT.with(|h| {
        let at = i.checked_sub(FIRST_ROOT).map(|i| i as usize);
        match at.and_then(|at| slots(h).get(at)).map(Cell::get) {
            Some(s) if is_root(s) => release(h, h.base.get(), s, i),
            Some(s) if s.addr() == GARBAGE => leave_slot(h, h.base.get(), i),
            _ => {}
        }
    });
}

/// Takes a slot for garbage that is no root (`gc_add_garbage`): it holds its
/// place in the buffer until [`release_garbage`]. 0 if there can't be more.
#[must_use]
pub fn add_garbage() -> u32 {
    HOT.with(|h| any_slot(h, ptr::without_provenance_mut(GARBAGE)))
}

/// Slot `i` is given back if [`add_garbage`] took it.
pub fn release_garbage(i: u32) {
    HOT.with(|h| {
        let at = i.wrapping_sub(FIRST_ROOT) as usize;
        if slots(h).get(at).is_some_and(|s| s.get().addr() == GARBAGE) {
            leave_slot(h, h.base.get(), i);
        }
    });
}

/// Buffers an object the running collection found to be garbage, as a root of
/// the next pass (`GC_DTOR_GARBAGE`); its slot. It is not in the buffer.
///
/// # Safety
/// As [`object_released`].
pub unsafe fn add_object(o: &Obj) -> u32 {
    let p = o.as_raw().as_ptr();
    HOT.with(|h| {
        let i = any_slot(h, p);
        // SAFETY: the caller's.
        unsafe {
            let info = obj_info(p).get();
            debug_assert!(info == 0 || info & LATE != 0);
            if i != 0 {
                if info & LATE != 0 {
                    with_rest(|r| r.twice.insert(p.addr(), info & !LATE));
                }
                set_root(p, i);
                let flags = obj_flags(p);
                flags.set(flags.get() | OBJ_BUFFERED);
            }
        }
        i
    })
}

/// What no pass can look at leaves the buffer: an object that is being freed
/// just now, and the garbage of a pass that was broken off.
pub fn drop_dead() {
    HOT.with(|h| {
        for (s, i) in slots(h).iter().map(Cell::get).zip(FIRST_ROOT..) {
            match Root::of(s) {
                Some(Root::Object(o)) if o.refcount() == 0 => release(h, h.base.get(), s, i),
                None if s.addr() == GARBAGE => leave_slot(h, h.base.get(), i),
                _ => {}
            }
        }
    });
}

/// Forgets every root, the late ones too (`gc_reset`, at a request's start).
/// What is in the buffer yet outlived its request.
pub fn clear() {
    HOT.with(|h| {
        h.due.set(false);
        with_rest(|r| {
            let late = std::mem::take(&mut r.late);
            r.twice.clear();
            for &s in late.iter().filter(|s| !s.is_null()) {
                // SAFETY: a late root that was freed is null.
                unsafe { set_root(s, 0) };
            }
            let mut late = late;
            persistent(h, &mut || drop(std::mem::take(&mut late)));
        });
        for s in slots(h).iter().map(Cell::get) {
            if is_root(s) {
                // SAFETY: what is in the buffer is alive.
                unsafe { set_root(s, 0) };
            }
        }
        h.unused.set(0);
        h.num.set(0);
        h.next.set(FIRST_ROOT);
        if h.cap.get() > KEPT_SLOTS {
            free_slots(h);
        }
        refresh(h, true);
    });
}

/// Takes the arrays out of the buffer, the late ones too, as handles of their
/// own.
#[must_use]
pub fn take() -> Vec<Value> {
    add_late();
    let mut out = Vec::new();
    for i in FIRST_ROOT..first_unused() {
        if let Some(Root::Array(a)) = root(i) {
            out.push(Value::Array(ZArray::clone(&a)));
            release_slot(i);
        }
    }
    out
}

/// Called by `PhpRef::drop` (and the inline value release) when a handle
/// is released, others remain, and the reference holds an object or an
/// array not buffered yet ([`PhpRef::may_leak`]: only those can close a
/// cycle, `Z_COLLECTABLE`), which the callers test inline. Costs one
/// thread-local load while recording is off.
#[inline]
pub(crate) fn released(r: &PhpRef) {
    if HOT.with(|h| h.recording.get()) {
        buffer(r);
    }
}

/// [`released`] while recording: the root is what the reference refers to
/// (`gc_check_possible_root` looks through it), never the reference. The
/// array or object keeps its place in the buffer when the reference is
/// freed or given another value.
#[inline(never)]
fn buffer(r: &PhpRef) {
    match r.borrow().kind() {
        Kind::Array(a) => array_released(a),
        Kind::Object(o) => o.note_possible_root(),
        _ => {}
    }
}

/// `gc_check_possible_root` for a reference a live temporary or loop
/// variable holds after a collection (`zend_gc_check_root_tmpvars`):
/// buffers what it holds like a release of one of its handles would.
pub fn check_possible_root(r: &PhpRef) {
    if r.may_leak() {
        released(r);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn arr() -> Value {
        Value::Array(ZArray::from_values([Value::Int(1)]))
    }

    fn list(n: i64) -> ZArray {
        ZArray::from_values([Value::Int(n)])
    }

    /// One handle of `a` of several goes, as the VM releases it.
    fn release_copy(a: &ZArray) {
        if a.gc_root_mark() == 0 {
            array_released(a);
        }
    }

    /// `GC_INFO` of the array `r` holds.
    fn mark(r: &PhpRef) -> u32 {
        r.borrow().as_array().map_or(0, ZArray::gc_root_mark)
    }

    /// The first elements of the arrays in the buffer, in slot order.
    fn listed_ints() -> Vec<i64> {
        let mut out = Vec::new();
        for_each(&mut |r| {
            if let Root::Array(a) = r {
                out.extend(a.values().next().and_then(Value::as_int));
            }
        });
        out
    }

    #[test]
    fn records_shared_releases_once() {
        set_recording(true);
        let r = PhpRef::new(arr());
        let r2 = r.clone();
        drop(r2);
        assert_eq!((len(), mark(&r)), (1, 1));
        // Buffered at most once.
        drop(r.clone());
        assert_eq!((len(), listed()), (1, 1));
        let taken = take();
        assert_eq!(taken.len(), 1);
        assert!(matches!(
            (taken[0].kind(), r.borrow().kind()),
            (Kind::Array(a), Kind::Array(b)) if ZArray::ptr_eq(a, b)
        ));
        drop(taken);
        assert_eq!((len(), mark(&r)), (0, 0));
        // It is one again after that.
        drop(r.clone());
        assert_eq!(len(), 1);
        clear();
        assert_eq!((len(), mark(&r), first_unused()), (0, 0, 1));
        set_recording(false);
    }

    #[test]
    fn a_reference_is_never_buffered_itself() {
        set_recording(true);
        let r = PhpRef::new(Value::Int(1));
        drop(r.clone());
        assert_eq!(len(), 0);
        let r = PhpRef::new(arr());
        let held = r.borrow().as_array().cloned();
        drop(r.clone());
        assert_eq!(len(), 1);
        // The array keeps its place when the reference goes.
        drop(r);
        assert_eq!(len(), 1);
        drop(held);
        assert_eq!(len(), 0);
        set_recording(false);
    }

    #[test]
    fn nothing_is_recorded_when_off() {
        let r = PhpRef::new(arr());
        drop(r.clone());
        let a = list(1);
        release_copy(&a);
        assert_eq!((len(), a.gc_root_mark()), (0, 0));
        assert!(!set_recording(true));
        release_copy(&a);
        assert!(set_recording(false));
        assert_eq!((len(), a.gc_root_mark()), (1, 1));
        // A root leaves the buffer whether any is recorded or not.
        drop(a);
        assert_eq!(len(), 0);
    }

    #[test]
    fn the_slot_left_last_is_taken_first() {
        set_recording(true);
        let a: Vec<ZArray> = (0..5).map(list).collect();
        a.iter().for_each(release_copy);
        assert_eq!(listed_ints(), [0, 1, 2, 3, 4]);
        let mut a: Vec<Option<ZArray>> = a.into_iter().map(Some).collect();
        a[1] = None;
        a[3] = None;
        assert_eq!((listed(), first_unused()), (3, 6));
        let (x, y, z) = (list(10), list(11), list(12));
        [&x, &y, &z].into_iter().for_each(release_copy);
        assert_eq!(listed_ints(), [0, 11, 2, 10, 4, 12]);
        assert_eq!((listed(), first_unused()), (6, 7));
        let marks = [&x, &y, &z].map(ZArray::gc_root_mark);
        assert_eq!(marks, [4, 2, 6]);
        clear();
        set_recording(false);
    }

    #[test]
    fn the_last_roots_move_into_the_holes() {
        set_recording(true);
        let mut a: Vec<Option<ZArray>> = (0..8).map(|n| Some(list(n))).collect();
        a.iter().flatten().for_each(release_copy);
        for gone in [1, 2, 6] {
            a[gone] = None;
        }
        let garbage = add_garbage();
        // It took the slot left last.
        assert_eq!(garbage, 7);
        let mut moves = Vec::new();
        compact(&mut |from, to| moves.push((from, to)));
        assert_eq!(moves, [(8, 2), (7, 3)]);
        assert_eq!(listed_ints(), [0, 7, 3, 4, 5]);
        assert_eq!((listed(), first_unused()), (6, 7));
        let marks: Vec<u32> = a.iter().flatten().map(ZArray::gc_root_mark).collect();
        assert_eq!(marks, [1, 4, 5, 6, 2]);
        release_garbage(1);
        assert_eq!(listed(), 6);
        release_garbage(3);
        assert_eq!((listed(), len()), (5, 5));
        // Dense but for that one; the roots named leave and live on.
        release_roots(|i| i == 1 || i == 6);
        compact(&mut |_, _| {});
        assert_eq!(listed_ints(), [4, 7, 3]);
        let marks: Vec<u32> = a.iter().flatten().map(ZArray::gc_root_mark).collect();
        assert_eq!(marks, [0, 3, 1, 0, 2]);
        clear();
        compact(&mut |_, _| panic!("nothing is there to move"));
        set_recording(false);
    }

    #[test]
    fn many_roots_come_and_go() {
        set_recording(true);
        let mut a: Vec<Option<ZArray>> = (0..5000).map(|n| Some(list(n))).collect();
        a.iter().flatten().for_each(release_copy);
        assert_eq!((listed(), first_unused()), (5000, 5001));
        for (i, slot) in a.iter_mut().enumerate() {
            if i % 3 != 0 {
                *slot = None;
            }
        }
        assert_eq!(listed(), 1667);
        compact(&mut |_, _| {});
        assert_eq!(first_unused(), 1668);
        let mut left = listed_ints();
        left.sort_unstable();
        assert!(left.iter().copied().eq((0..5000).step_by(3)));
        for (i, x) in a.iter().flatten().enumerate() {
            let slot = x.gc_root_mark();
            assert!(
                matches!(root(slot), Some(Root::Array(y)) if ZArray::ptr_eq(x, &y)),
                "{i}"
            );
        }
        drop(a);
        assert_eq!((len(), listed()), (0, 0));
        set_recording(false);
    }

    thread_local! {
        static ASKED: Cell<u32> = const { Cell::new(0) };
    }

    #[test]
    fn the_collector_is_asked_at_its_limit() {
        fn more() {
            ASKED.with(|n| n.set(n.get() + 1));
            set_limit(first_unused() as usize + 2);
        }
        set_recording(true);
        set_notify(Some(more));
        set_limit(3);
        let mut a: Vec<ZArray> = Vec::new();
        for n in 0..6 {
            a.push(list(n));
            release_copy(&a[a.len() - 1]);
        }
        // For slots 3 and 5.
        assert_eq!((ASKED.with(Cell::get), listed()), (2, 6));
        // Not for a slot that was used before.
        a.truncate(5);
        set_limit(0);
        a.push(list(6));
        release_copy(&a[5]);
        assert_eq!((ASKED.with(Cell::get), listed()), (2, 6));
        // A collector that has no more room: the root is not recorded.
        set_notify(None);
        let x = list(7);
        release_copy(&x);
        assert_eq!((x.gc_root_mark(), listed()), (0, 6));
        clear();
        set_recording(false);
    }

    #[test]
    #[allow(clippy::many_single_char_names)] // four arrays, by the order of their release
    fn late_roots_wait_for_the_run_that_is_due() {
        set_recording(true);
        set_notify(Some(|| {
            set_aside();
            set_limit(100);
        }));
        set_limit(3);
        let (a, b, c, d) = (list(1), list(2), list(3), list(4));
        [&a, &b, &c].into_iter().for_each(release_copy);
        assert_eq!((listed(), len()), (2, 3));
        assert_eq!(c.gc_root_mark(), LATE);
        release_copy(&d);
        // One of each goes meanwhile.
        drop(a);
        drop(c);
        assert_eq!((listed(), len()), (1, 2));
        run_starts();
        let (e, f) = (list(5), list(6));
        release_copy(&e);
        assert_eq!(listed_ints(), [5, 2]);
        release_roots(|_| true);
        compact(&mut |_, _| {});
        assert_eq!((listed(), len(), b.gc_root_mark()), (0, 1, 0));
        release_copy(&f);
        add_late();
        assert_eq!((listed_ints(), d.gc_root_mark()), (vec![6, 4], 2));
        // The run that was due does not come.
        set_aside();
        release_copy(&b);
        add_late();
        assert_eq!((listed_ints(), len()), (vec![6, 4, 2], 3));
        set_aside();
        release_copy(&e);
        clear();
        assert_eq!((len(), e.gc_root_mark(), b.gc_root_mark()), (0, 0, 0));
        set_recording(false);
    }

    #[test]
    fn the_empty_array_is_never_a_root() {
        set_recording(true);
        let e = ZArray::new();
        let r = PhpRef::new(Value::Array(e.clone()));
        drop(r.clone());
        unroot_array(&e);
        assert_eq!((len(), e.gc_root_mark()), (0, ZArray::GC_IMMUTABLE));
        set_recording(false);
    }

    #[test]
    fn buffering_leaves_copy_on_write_alone() {
        set_recording(true);
        let mut a = list(1);
        let b = a.clone();
        release_copy(&a);
        assert_eq!(a.refcount(), 2);
        // Separated: the copy is not buffered, the other keeps its place.
        let _ = a.make_mut().push(Value::Int(2));
        assert_eq!((a.gc_root_mark(), b.gc_root_mark(), len()), (0, 1, 1));
        drop(b);
        assert_eq!(len(), 0);
        set_recording(false);
    }

    #[test]
    fn a_watched_array_keeps_its_mark() {
        set_recording(true);
        let a = list(1);
        let w = a.watch();
        release_copy(&a);
        assert_eq!((a.gc_root_mark(), len()), (1, 1));
        assert!(w.is_alive());
        unroot_array(&a);
        assert_eq!((a.gc_root_mark(), len()), (0, 0));
        assert!(w.is_alive());
        drop(a);
        assert!(!w.is_alive());
        set_recording(false);
    }

    #[test]
    fn roots_are_forgotten_at_the_threads_end() {
        struct Last(std::cell::RefCell<Vec<ZArray>>);
        impl Drop for Last {
            fn drop(&mut self) {
                // The buffer is gone: nothing is noted, nothing leaves it.
                for a in self.0.take() {
                    release_copy(&a);
                    drop(a);
                }
                assert_eq!(listed(), 0);
            }
        }
        thread_local! {
            static LAST: Last = const { Last(std::cell::RefCell::new(Vec::new())) };
        }
        std::thread::spawn(|| {
            LAST.with(|l| l.0.borrow_mut().extend([list(1), list(2)]));
            set_recording(true);
            LAST.with(|l| release_copy(&l.0.borrow()[0]));
            assert_eq!(len(), 1);
        })
        .join()
        .unwrap();
    }
}
