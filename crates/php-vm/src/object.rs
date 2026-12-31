// Derived from php-src Zend/zend_objects.c, Zend/zend_types.h. Similarity metric to original: 0%
//   Copyright © Zend Technologies Ltd., a subsidiary company of Perforce Software, Inc., and Contributors.
//   Authors: Andi Gutmans <andi@php.net>, Zeev Suraski <zeev@php.net>, Dmitry Stogov <dmitry@php.net>, Xinchen Hui <laruence@php.net>
// Rust port: Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// SPDX-License-Identifier: BSD-3-Clause
//! Objects (`zend_object`): property slots, dynamic properties, handles and
//! destructor scheduling.
//!
//! An object is one allocation, like php-src's `zend_object` with its
//! `properties_table` (ref: `Zend/zend_objects.c` `zend_objects_new`): the
//! [`Obj`] cell of `php-runtime` (counts, vtable), the fixed part
//! [`ObjectData`], then the declared property slots inline ([`Slots`]; the
//! payload type is an `ObjectBlock<N>` with room for `N` slots, `N` the
//! class's slot count rounded up to a size class). Every payload shares one
//! header type ([`Obj::new_in_family`]), so [`data`] is a type check plus a
//! constant offset; every `Obj` handle is one of php-src's `GC_REFCOUNT`
//! references, and an object keeps its address, handle and identity for its
//! whole life, destructor included.
//!
//! Destructor timing (`zend_objects_store_del`): when the last handle of an
//! object is dropped, `Obj::drop` calls [`PhpObject::release_last`] before
//! the count reaches zero. An object with an uncalled `__destruct` clones
//! that handle onto the pending queue and so stays alive at count 1
//! (php-src's `GC_SET_REFCOUNT(obj, 1)` around `dtor_obj`) until the
//! executor runs the queue at its next safe point and drops the handle
//! again, which frees it: the payload's `Drop` is `zend_object_std_dtor`
//! plus the tail of `zend_objects_store_del` (`GC_REMOVE_FROM_BUFFER`, the
//! store slot invalidated, the handle back on the free list).
//!
//! The object store (`EG(objects_store)`, ref: `Zend/zend_objects_API.c`)
//! holds a weak handle per live object, so a lookup by handle (shutdown
//! destructors, `WeakReference::get()`) yields the one object every other
//! holder has — the same identity for `===` and recursion guards, and the
//! same refcount — as php-src's one `zend_object *` per handle does.

use crate::class::{cflags, Class};
use crate::vm::{Vm, VmResult};
use php_runtime::{ArrayKey, HashTable, Obj, ObjWeak, PhpObject, Value, ZArray, ZStr};
use std::any::{Any, TypeId};
use std::cell::{Cell, RefCell, UnsafeCell};
use std::collections::HashMap;
use std::fmt;
use std::marker::PhantomData;
use std::mem::MaybeUninit;
use std::ops::{Deref, DerefMut};
use std::ptr::{self, NonNull};
use std::rc::Rc;

/// Object flags.
pub mod oflags {
    /// `__destruct` has been called (or must not be called).
    pub const DESTRUCTED: u32 = 1 << 0;
    /// Readonly properties may be modified (during clone `__clone`).
    pub const CLONING: u32 = 1 << 1;
    /// Object is an enum case.
    pub const ENUM_CASE: u32 = 1 << 2;
    /// The object has its own property order (see [`super::PropOrder`]).
    pub const PROP_ORDER: u32 = 1 << 3;
    /// The object is or was in the root buffer (its slot:
    /// [`super::ObjectData::gc_info`]).
    pub const GC_BUFFERED: u32 = php_runtime::ref_roots::OBJ_BUFFERED;
    /// The object has a materialized property table (`zobj->properties`,
    /// built by `rebuild_object_properties` for `var_dump`, `foreach`,
    /// `get_object_vars` & co.).
    pub const PROPS_TABLE: u32 = 1 << 5;
    /// `HASH_FLAG_HAS_EMPTY_IND` on that table: a declared slot it points
    /// to was undefined, so its element count is recalculated.
    pub const EMPTY_IND: u32 = 1 << 6;
    /// The properties table holds frozen copies of the declared
    /// properties (`lazy::stale_slots`).
    pub const STALE_PROPS: u32 = 1 << 7;
    /// A `WeakReference` was made of the object or it became a `WeakMap`
    /// key (`IS_OBJ_WEAKLY_REFERENCED`): its free tells the weak
    /// references (`weakref::object_freed`). Never cleared.
    pub const WEAKLY_REF: u32 = 1 << 8;
    /// The object is in the root buffer: releasing a handle of it changes
    /// nothing (the `GC_INFO` test of `gc_check_possible_root`, in the word
    /// that [`NOT_COLLECTABLE`] is in). Not set while the buffer is set aside
    /// for a collection that is due (`php_runtime::ref_roots::set_aside`).
    pub const GC_ROOTED: u32 = php_runtime::ref_roots::OBJ_ROOTED;
    /// The object has lazy-object state (`ObjectData::lazy` is `Some`), or
    /// it is being set or cleared: what [`super::ObjectData::not_lazy`]
    /// tests, as a flag (set before the state is stored, cleared once it
    /// has been taken away, by `reflection::lazy`'s `set_info`).
    pub const LAZY: u32 = 1 << 10;
    /// Native state is stored inline immediately after [`super::ObjectData`]
    /// inside a [`super::NativeBlock`] (C PHP's single-allocation
    /// `zend_object_alloc(sizeof(custom_obj), ce)`), with `slots.len == 0`
    /// and `slots.first` pointing at its static `InlineNativeOps` table.
    pub const INLINE_NATIVE: u32 = 1 << 11;
    /// The inline native state holds no PHP values/handles (C PHP's
    /// `handlers.get_gc == NULL`), so GC traversal and `root_native_state`
    /// on drop are skipped.
    pub const NATIVE_NO_GC: u32 = 1 << 18;
    /// The object is not in the object store and has no handle (0): it is
    /// never a GC root buffer entry (`gc::buffer_obj_data`), its free
    /// returns its handle slot to no one. C PHP's `Closure::call` fake
    /// closure (an `emalloc`'d `zend_closure` outside the store, with
    /// `GC_NULL`), so `spl_object_id`/handle reuse never sees it.
    pub const UNREGISTERED: u32 = 1 << 13;
    /// The object has an [`super::ObjectExtra`] in the side table
    /// [`super::EXTRAS`] (boxed internal state, lazy-object state).
    pub const EXTRA: u32 = 1 << 14;
    /// The object's block (a [`super::TailBlock`]) has room after its
    /// slots for the cell of its boxed internal state
    /// ([`super::StateCell`]): an instance of a class with
    /// `cflags::NATIVE_STATE`, as php-src allocates such an object inside
    /// its `reflection_object` & co. (`zend_object_alloc`).
    pub const TAIL_ROOM: u32 = 1 << 15;
    /// The cell in that room is in use (written, and holding the state
    /// unless it was taken out again): what [`EXTRA`] says of an object
    /// whose state is in the side table.
    pub const TAIL_STATE: u32 = 1 << 16;
    /// The running collection found the object to be garbage and frees it
    /// (`GC_MAKE_GARBAGE` of its root buffer entry). Never seen outside the
    /// collector.
    pub const GC_GARBAGE: u32 = 1 << 17;
    /// `GC_NOT_COLLECTABLE`: never a possible root (an enum case, which its
    /// enum keeps; a fake closure bound to no object, which holds nothing).
    /// (In the byte of [`GC_ROOTED`]: one instruction tests both.)
    pub const NOT_COLLECTABLE: u32 = 1 << 12;
    /// Either: `GC_MAY_LEAK` says no, the release of a handle is its count
    /// taken down.
    pub const NO_NEW_ROOT: u32 = GC_ROOTED | NOT_COLLECTABLE;
}

/// The cell of an object's boxed internal state: in its [`ObjectExtra`],
/// or in its block's own room ([`oflags::TAIL_ROOM`]).
pub type StateCell = RefCell<Option<Box<dyn Any>>>;

/// The slots' worth of room a [`StateCell`] takes after an object's slots.
const TAIL_SLOTS: usize = 2;

const _: () = assert!(
    std::mem::size_of::<StateCell>() <= TAIL_SLOTS * std::mem::size_of::<Value>()
        && std::mem::align_of::<StateCell>() <= std::mem::align_of::<Value>()
);

/// Rarely-used per-object state (lazy-object metadata and boxed `dyn Any`
/// internal state for non-inline builtin classes), kept in the side table
/// [`EXTRAS`] by the object's address ([`oflags::EXTRA`] says whether there
/// is an entry), as php-src keeps lazy-object state in
/// `EG(lazy_objects_store)` by handle: no word of every object pays for it.
#[derive(Debug)]
pub struct ObjectExtra {
    /// Internal state for builtin classes (non-inline), unless the
    /// object's block has room for it ([`oflags::TAIL_ROOM`]): read it
    /// through [`ObjectData::state_cell`].
    pub internal: StateCell,
    /// Lazy-object state (`ReflectionClass::newLazyGhost()` & co).
    pub lazy: RefCell<Option<Box<crate::lazy::LazyInfo>>>,
    /// The slots of untyped properties that were written by
    /// `ReflectionProperty::setRawValueWithoutLazyInitialization()` while they
    /// were lazy. php-src's writes to an untyped property leave the
    /// `IS_PROP_UNINIT` of the lazy slot where it is, so that a first
    /// `unset()` leaves the property uninitialized: no `__get()` & co.
    pub kept_uninit: RefCell<Vec<usize>>,
}

/// The state of a PHP object: the fixed part of its allocation (the
/// declared property slots follow it, see [`Slots`]).
#[repr(C)]
pub struct ObjectData {
    /// Handle number (`spl_object_id`).
    pub handle: Cell<u32>,
    /// `oflags`.
    pub flags: Cell<u32>,
    /// The class.
    pub class: Rc<Class>,
    /// Declared property slots (`None` = undefined/uninitialized), stored
    /// inline after this struct (`zend_object.properties_table`).
    pub slots: Slots,
    /// Dynamic properties (`zend_object.properties`): an array handle, so
    /// `get_object_vars()` and `(array)` of an object without declared
    /// properties can return the table itself, as C does, and a write
    /// separates it (`zend_array_dup`) while it is shared. Out of line:
    /// most objects have none, and an inline table added ~90 bytes to
    /// every object. (With the object's `GC_INFO`.)
    pub dynamic: Dynamic,
}

const _: () = {
    use php_runtime::ref_roots::{OBJ_FLAGS_AT, OBJ_INFO_AT};
    let payload = php_runtime::obj_payload_offset::<ObjectData>();
    let dynamic = std::mem::offset_of!(ObjectData, dynamic);
    assert!(OBJ_FLAGS_AT == payload + std::mem::offset_of!(ObjectData, flags));
    assert!(OBJ_INFO_AT == payload + dynamic + std::mem::offset_of!(Dynamic, gc_info));
};

#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<ObjectData>() == 48);

/// The cell of an object's dynamic properties, a `RefCell` whose count of
/// borrows is half as wide: the other four bytes are the object's `GC_INFO`,
/// which php-src has in the object's header.
#[derive(Debug)]
#[repr(C)]
pub struct Dynamic {
    /// `RefCell`'s borrow state: 0 unused, `n > 0` shared borrows, -1 the
    /// exclusive one.
    borrow: Cell<i32>,
    /// The object's slot in the root buffer, 0 while it is in none
    /// (`php_runtime::ref_roots`, which writes it).
    gc_info: Cell<u32>,
    table: std::cell::UnsafeCell<Option<ZArray>>,
}

impl Dynamic {
    /// No dynamic properties, of an object in no root buffer.
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Dynamic {
            borrow: Cell::new(0),
            gc_info: Cell::new(0),
            table: std::cell::UnsafeCell::new(None),
        }
    }

    /// `RefCell::borrow`.
    ///
    /// # Panics
    /// Panics if the table is mutably borrowed.
    #[inline]
    #[track_caller]
    pub fn borrow(&self) -> DynamicRef<'_> {
        self.try_borrow().expect("already mutably borrowed")
    }

    /// `RefCell::borrow_mut`.
    ///
    /// # Panics
    /// Panics if the table is borrowed.
    #[inline]
    #[track_caller]
    pub fn borrow_mut(&self) -> DynamicRefMut<'_> {
        self.try_borrow_mut().expect("already borrowed")
    }

    /// `RefCell::try_borrow`.
    ///
    /// # Errors
    /// [`SlotsBorrowError`] while the table is mutably borrowed.
    #[inline]
    pub fn try_borrow(&self) -> Result<DynamicRef<'_>, SlotsBorrowError> {
        let b = self.borrow.get();
        // Negative: mutably borrowed; `i32::MAX`: the count is full.
        if b < 0 || b == i32::MAX {
            return Err(SlotsBorrowError);
        }
        self.borrow.set(b + 1);
        Ok(DynamicRef(self))
    }

    /// `RefCell::try_borrow_mut`.
    ///
    /// # Errors
    /// [`SlotsBorrowError`] while the table is borrowed.
    #[inline]
    pub fn try_borrow_mut(&self) -> Result<DynamicRefMut<'_>, SlotsBorrowError> {
        if self.borrow.get() != 0 {
            return Err(SlotsBorrowError);
        }
        self.borrow.set(-1);
        Ok(DynamicRefMut(self))
    }

    /// `RefCell::try_borrow_unguarded`.
    ///
    /// # Safety
    /// Nothing borrows the table mutably while the reference is used.
    ///
    /// # Errors
    /// [`SlotsBorrowError`] while the table is mutably borrowed.
    #[inline(always)]
    #[allow(clippy::inline_always)] // two loads
    pub unsafe fn try_borrow_unguarded(&self) -> Result<&Option<ZArray>, SlotsBorrowError> {
        if self.borrow.get() < 0 {
            return Err(SlotsBorrowError);
        }
        // SAFETY: nothing writes it meanwhile (the caller's).
        Ok(unsafe { &*self.table.get() })
    }

    /// `RefCell::get_mut`.
    #[inline]
    pub fn get_mut(&mut self) -> &mut Option<ZArray> {
        self.table.get_mut()
    }

    /// `RefCell::as_ptr`.
    #[inline]
    #[must_use]
    pub fn as_ptr(&self) -> *mut Option<ZArray> {
        self.table.get()
    }
}

impl Default for Dynamic {
    fn default() -> Self {
        Self::new()
    }
}

/// [`Dynamic::borrow`]'s guard.
#[derive(Debug)]
pub struct DynamicRef<'a>(&'a Dynamic);

impl Deref for DynamicRef<'_> {
    type Target = Option<ZArray>;
    #[inline]
    fn deref(&self) -> &Self::Target {
        // SAFETY: counted as a shared borrow until the guard goes.
        unsafe { &*self.0.table.get() }
    }
}

impl Drop for DynamicRef<'_> {
    #[inline]
    fn drop(&mut self) {
        self.0.borrow.set(self.0.borrow.get() - 1);
    }
}

/// [`Dynamic::borrow_mut`]'s guard.
#[derive(Debug)]
pub struct DynamicRefMut<'a>(&'a Dynamic);

impl Deref for DynamicRefMut<'_> {
    type Target = Option<ZArray>;
    #[inline]
    fn deref(&self) -> &Self::Target {
        // SAFETY: the one borrow until the guard goes.
        unsafe { &*self.0.table.get() }
    }
}

impl DerefMut for DynamicRefMut<'_> {
    #[inline]
    fn deref_mut(&mut self) -> &mut Self::Target {
        // SAFETY: the one borrow until the guard goes.
        unsafe { &mut *self.0.table.get() }
    }
}

impl Drop for DynamicRefMut<'_> {
    #[inline]
    fn drop(&mut self) {
        self.0.borrow.set(0);
    }
}

impl php_runtime::ObjFamily for ObjectData {
    const ROOTED: (usize, u32) = (std::mem::offset_of!(ObjectData, flags), oflags::NO_NEW_ROOT);
}

impl Drop for ObjectData {
    #[inline]
    fn drop(&mut self) {
        if php_runtime::hint::unexpected(self.flags.get() & oflags::EXTRA != 0) {
            drop(self.take_extra());
        }
    }
}

/// [`Slots::prop_flags`] bit: the undefined declared slot was explicitly
/// unset, so `__get()` & co. apply (the opposite of php-src's
/// `IS_PROP_UNINIT`, which `unset()` clears). Kept in the slot's `u2`, as
/// php-src keeps its property flags (`Z_PROP_FLAG_P`); read only while the
/// slot is undefined.
const PROP_UNSET: u32 = 1;

/// The table behind [`EXTRAS`].
type ExtraTable = std::collections::HashMap<usize, Box<ObjectExtra>, rustc_hash::FxBuildHasher>;

thread_local! {
    /// The [`ObjectExtra`] of each object that has one, by the address of
    /// its [`ObjectData`] (which never moves while it lives): see
    /// [`oflags::EXTRA`]. An entry lives exactly as long as its object:
    /// the table is never dropped (`ManuallyDrop`, so the thread-local has
    /// no destructor and stays readable while other thread-locals' drops
    /// free objects at thread exit), as an object's own word kept it. Its
    /// storage grows in a [`php_memlimit::persistent`] scope and is left
    /// out of `memory_get_usage()`; the boxes in it are counted.
    static EXTRAS: RefCell<std::mem::ManuallyDrop<ExtraTable>> = const {
        RefCell::new(std::mem::ManuallyDrop::new(std::collections::HashMap::with_hasher(
            rustc_hash::FxBuildHasher,
        )))
    };
    /// The entry of [`EXTRAS`] read last, by its key: the reads of one
    /// object's state come in runs (a generator's, a closure's).
    static LAST_EXTRA: Cell<(usize, *const ObjectExtra)> = const { Cell::new((0, ptr::null())) };
}

impl ObjectData {
    /// Whether the object is not in the object store (handle 0,
    /// [`oflags::UNREGISTERED`]): a `Closure::call` temporary, never a GC
    /// root buffer entry and returned to no free list on drop.
    #[must_use]
    pub fn unregistered(&self) -> bool {
        self.flags.get() & oflags::UNREGISTERED != 0
    }

    /// `GC_INFO`: the object's slot in the root buffer, 0 while it is in none.
    #[inline]
    #[must_use]
    pub fn gc_info(&self) -> u32 {
        self.dynamic.gc_info.get()
    }

    /// Whether the object is not lazy (`zend_object_is_lazy` false) and its
    /// lazy state is not being changed: the property cache's hits apply.
    #[inline(always)]
    #[allow(clippy::inline_always)]
    #[must_use]
    pub fn not_lazy(&self) -> bool {
        // The flag says what the state's cell would: `Some` or being
        // changed (borrowed) only while it is set.
        let not_lazy = self.flags.get() & oflags::LAZY == 0;
        debug_assert!(
            !not_lazy
                || self
                    .extra()
                    .is_none_or(|e| e.lazy.try_borrow().is_ok_and(|l| l.is_none()))
        );
        not_lazy
    }

    /// The object's [`ObjectExtra`], if it has one.
    #[inline(always)]
    #[allow(clippy::inline_always)]
    #[must_use]
    pub fn extra(&self) -> Option<&ObjectExtra> {
        if php_runtime::hint::expected(self.flags.get() & oflags::EXTRA == 0) {
            None
        } else {
            self.extra_entry()
        }
    }

    /// The [`EXTRAS`] entry of an object with [`oflags::EXTRA`].
    #[cold]
    #[inline(never)]
    fn extra_entry(&self) -> Option<&ObjectExtra> {
        let key = self.extra_key();
        let (last, p) = LAST_EXTRA.get();
        if last == key {
            // SAFETY: as below; `take_extra` forgets the entry.
            return Some(unsafe { &*p });
        }
        let p = EXTRAS
            .try_with(|m| {
                m.try_borrow()
                    .ok()
                    .and_then(|m| m.get(&key).map(|b| ptr::from_ref(&**b)))
            })
            .ok()
            .flatten()?;
        LAST_EXTRA.set((key, p));
        // SAFETY: the entry's box is only freed by `take_extra`, which the
        // object's destruction calls (it takes `&mut self`, so no reference
        // from here outlives it); the box does not move when the table
        // grows.
        Some(unsafe { &*p })
    }

    /// The key of the object's [`EXTRAS`] entry: its address.
    #[inline]
    fn extra_key(&self) -> usize {
        ptr::from_ref(self) as usize
    }

    /// The object's [`ObjectExtra`], made on first use.
    #[cold]
    #[inline(never)]
    pub fn extra_or_init(&self) -> &ObjectExtra {
        if let Some(e) = self.extra() {
            return e;
        }
        let b = Box::new(ObjectExtra {
            internal: RefCell::new(None),
            lazy: RefCell::new(None),
            kept_uninit: RefCell::new(Vec::new()),
        });
        let p = ptr::from_ref(&*b);
        let key = self.extra_key();
        // The box is counted (C keeps this state in the object's own
        // block); the table's growth is not, as C has no such table and
        // never frees it: counted, the first object with an extra would
        // move `memory_get_usage()` for good (ext/openssl/tests/bug79881.phpt).
        EXTRAS.with(|m| {
            let mut m = m.borrow_mut();
            php_memlimit::persistent(|| m.insert(key, b));
        });
        self.flags.set(self.flags.get() | oflags::EXTRA);
        // SAFETY: as in `extra_entry`; the table owns the box now.
        unsafe { &*p }
    }

    /// Takes the object's [`ObjectExtra`] out of [`EXTRAS`] (its
    /// destruction).
    fn take_extra(&mut self) -> Option<Box<ObjectExtra>> {
        let f = self.flags.get();
        if f & oflags::EXTRA == 0 {
            return None;
        }
        self.flags.set(f & !oflags::EXTRA);
        let key = self.extra_key();
        if LAST_EXTRA.get().0 == key {
            LAST_EXTRA.set((0, ptr::null()));
        }
        EXTRAS
            .try_with(|m| m.try_borrow_mut().ok().and_then(|mut m| m.remove(&key)))
            .ok()
            .flatten()
    }

    /// Whether the object currently has boxed (non-inline) internal state.
    #[inline]
    #[must_use]
    pub fn has_boxed_internal(&self) -> bool {
        self.state_cell().is_some_and(|c| c.borrow().is_some())
    }

    /// Whether the object has state beside its properties: boxed internal
    /// state (now or before it was taken out) or lazy-object state. The
    /// shortcuts for objects with the standard handlers do not apply.
    #[inline]
    #[must_use]
    pub fn has_side_state(&self) -> bool {
        self.flags.get() & (oflags::EXTRA | oflags::TAIL_STATE) != 0
    }

    /// Where the cell of a block with [`oflags::TAIL_ROOM`] is: right
    /// after its slots.
    ///
    /// # Safety
    /// The block has that room (its slots are inline then).
    #[inline]
    unsafe fn tail_cell(&self) -> *mut StateCell {
        // SAFETY: the room follows the inline slots in the same block,
        // which the slot pointer reaches (see `Slots::first`).
        unsafe {
            self.slots
                .first
                .get()
                .as_ptr()
                .add(self.slots.len as usize)
                .cast::<StateCell>()
        }
    }

    /// The cell of the object's boxed internal state, if it has one: in
    /// the block's own room or in its [`ObjectExtra`].
    #[inline]
    #[must_use]
    pub fn state_cell(&self) -> Option<&StateCell> {
        if self.flags.get() & oflags::TAIL_STATE != 0 {
            // SAFETY: `TAIL_STATE` is only set on a block with the room,
            // once the cell is written; it lives as long as the object.
            return Some(unsafe { &*self.tail_cell() });
        }
        self.extra().map(|e| &e.internal)
    }

    /// [`Self::state_cell`], made on first use.
    #[inline]
    fn state_cell_or_init(&self) -> &StateCell {
        let f = self.flags.get();
        if f & oflags::TAIL_ROOM == 0 {
            return &self.extra_or_init().internal;
        }
        // SAFETY: the block has the room (`TAIL_ROOM`); the cell is
        // written before `TAIL_STATE` lets anything read it.
        unsafe {
            let cell = self.tail_cell();
            if f & oflags::TAIL_STATE == 0 {
                cell.write(RefCell::new(None));
                self.flags.set(f | oflags::TAIL_STATE);
            }
            &*cell
        }
    }

    /// The dynamic property table (`zobj->properties`), read without
    /// counting a borrow of its cell (C reads the pointer and nothing
    /// else): `None` when the object has none or the table is being
    /// changed.
    ///
    /// # Safety
    /// As [`Slots::peek`], for the table: nothing that can change it (PHP
    /// code, a destructor, the release of an object or array) may run
    /// while the reference is used; copying values out is fine.
    #[inline(always)]
    #[allow(clippy::inline_always)] // the dynamic property read's table access
    #[must_use]
    pub unsafe fn dynamic_peek(&self) -> Option<&HashTable> {
        // SAFETY: the caller's contract; a live exclusive borrow makes
        // this fail.
        unsafe { self.dynamic.try_borrow_unguarded() }
            .ok()?
            .as_deref()
    }

    /// Whether declared slot `idx` was explicitly unset (`unset()` on a
    /// declared property, or an unserialized uninitialized one): the
    /// opposite of `IS_PROP_UNINIT` for an undefined slot.
    #[inline]
    #[must_use]
    pub fn slot_unset(&self, idx: usize) -> bool {
        self.slots.prop_flags(idx) & PROP_UNSET != 0 || self.starts_unset(idx)
    }

    /// Whether declared slot `idx` starts undefined but not uninitialized
    /// ([`flags::DEFAULT_UNSET`]): it can only be defined or unset after.
    #[inline]
    fn starts_unset(&self, idx: usize) -> bool {
        self.class
            .props
            .get(idx)
            .is_some_and(|p| p.flags & crate::func::flags::DEFAULT_UNSET != 0)
    }

    /// Sets or clears the "explicitly unset" flag of declared slot `idx`.
    #[inline]
    pub fn set_slot_unset(&self, idx: usize, unset: bool) {
        let f = self.slots.prop_flags(idx);
        self.slots.set_prop_flags(
            idx,
            if unset {
                f | PROP_UNSET
            } else {
                f & !PROP_UNSET
            },
        );
    }

    /// php-src's `IS_PROP_UNINIT` of the undefined declared slot `idx`: no
    /// magic method is asked for it. `typed`: the property has a type.
    #[inline]
    pub fn slot_uninit(&self, idx: usize, typed: bool) -> bool {
        if typed {
            return !self.slot_unset(idx);
        }
        self.extra()
            .is_some_and(|e| e.kept_uninit.borrow().contains(&idx))
    }

    /// Notes or forgets the untyped slot `idx` in
    /// [`ObjectExtra::kept_uninit`].
    pub fn set_slot_kept_uninit(&self, idx: usize, kept: bool) {
        if let Some(e) = self.extra() {
            let mut slots = e.kept_uninit.borrow_mut();
            slots.retain(|s| *s != idx);
            if kept {
                slots.push(idx);
            }
        }
    }

    /// Copies the flags of all undefined slots from `from` (object clone,
    /// `zend_objects_clone_members` copying each slot's property flags).
    pub fn copy_unset_flags(&self, from: &ObjectData) {
        let n = self.slots.len().min(from.slots.len());
        // (Nearly always no slot of either has the flag.)
        let any = (0..n).fold(0, |f, i| {
            f | self.slots.prop_flags(i) | from.slots.prop_flags(i)
        });
        if any & PROP_UNSET != 0 {
            for idx in 0..n {
                self.set_slot_unset(idx, from.slots.prop_flags(idx) & PROP_UNSET != 0);
            }
        }
        if let Some(e) = from.extra() {
            let kept = e.kept_uninit.borrow();
            if !kept.is_empty() {
                self.extra_or_init()
                    .kept_uninit
                    .borrow_mut()
                    .clone_from(&kept);
            }
        }
    }
}

impl fmt::Debug for ObjectData {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Object({}#{})", self.class.name, self.handle.get())
    }
}

/// The declared property slots of an object (`zend_object.properties_table`):
/// a `RefCell`-like cell over a slice stored inline after the object's
/// fixed part, in the object's own allocation (a class with more than
/// `MAX_INLINE` (64) slots keeps them in a buffer of their own). The slot
/// count is fixed when the object is created.
///
/// [`Slots::borrow`] and [`Slots::borrow_mut`] (and their `try_` forms)
/// work as `RefCell`'s, with guards that dereference to `[Value]`.
pub struct Slots {
    /// `RefCell`'s borrow state: 0 unused, `n > 0` shared borrows, -1 the
    /// exclusive one.
    borrow: Cell<i32>,
    /// The slot count.
    len: u32,
    /// The first slot (inside the allocation, written while the block is
    /// built in place by [`Obj::new_in_family_with`]); the pointer carries
    /// the provenance of the whole allocation (or of the separate buffer),
    /// which a reference to the fixed part does not.
    first: Cell<NonNull<Value>>,
}

// Byte offsets of the `Slots` fields, mirroring what `RefCell::try_borrow`
// and slicing read: pinned by the `jit` layout tests so a renamed or
// reordered field breaks them, not a trace.

impl Slots {
    /// `len` slots at `first`.
    #[allow(clippy::cast_possible_truncation)]
    fn new(first: NonNull<Value>, len: usize) -> Self {
        debug_assert!(len <= u32::MAX as usize);
        Slots {
            borrow: Cell::new(0),
            len: len as u32,
            first: Cell::new(first),
        }
    }

    /// The number of declared slots.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.len as usize
    }

    /// Whether the object has no declared slots.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The property flags of slot `idx` (`Z_PROP_FLAG_P`, its `u2`), 0
    /// past the last slot. Read in place, without a borrow: a borrow lends
    /// the slots' values out, and their `u2` is the slots' own word,
    /// which no value carries with it (copies and assignments keep it).
    #[inline]
    #[must_use]
    pub fn prop_flags(&self, idx: usize) -> u32 {
        if idx >= self.len as usize {
            return 0;
        }
        debug_assert!(
            !self.is_mut_borrowed(),
            "property flags read while the slots are lent out"
        );
        // SAFETY: `idx` is in bounds of the allocation `first` points into;
        // only the `u2` word is read, and nothing writes it meanwhile (the
        // slots are not lent out mutably, and the flag writers are not
        // running).
        unsafe { Value::u2_at(self.first.get().as_ptr().add(idx)) }
    }

    /// Sets the property flags of slot `idx` (see [`Slots::prop_flags`]);
    /// nothing past the last slot.
    #[inline]
    pub fn set_prop_flags(&self, idx: usize, flags: u32) {
        if idx >= self.len as usize {
            return;
        }
        debug_assert!(
            self.borrow.get() == 0,
            "property flags written while the slots are lent out"
        );
        // SAFETY: as in `prop_flags`; nothing borrows the slots, so no
        // reference to the value whose `u2` is written exists.
        unsafe { Value::set_u2_at(self.first.get().as_ptr().add(idx), flags) }
    }

    #[inline]
    fn slice(&self) -> NonNull<[Value]> {
        NonNull::slice_from_raw_parts(self.first.get(), self.len as usize)
    }

    /// Slot `idx` for a read in place (`OBJ_PROP_NUM`), unless the slots
    /// are mutably borrowed: what a borrow would give, without counting it.
    ///
    /// # Safety
    /// The slot is read before anything can borrow the slots mutably.
    #[inline(always)]
    #[must_use]
    pub unsafe fn slot_for_read(&self, idx: usize) -> Option<*const Value> {
        if self.borrow.get() < 0 || idx >= self.len as usize {
            return None;
        }
        // SAFETY: `idx` is in bounds of the allocation `first` points into.
        Some(unsafe { self.first.get().as_ptr().add(idx).cast_const() })
    }

    /// Slot `idx` for a write in place, when nothing borrows the slots.
    ///
    /// # Safety
    /// The slot is written before anything can borrow the slots.
    #[inline(always)]
    #[must_use]
    pub unsafe fn slot_for_write(&self, idx: usize) -> Option<*mut Value> {
        if self.borrow.get() != 0 || idx >= self.len as usize {
            return None;
        }
        // SAFETY: as above.
        Some(unsafe { self.first.get().as_ptr().add(idx) })
    }

    /// Borrows the slots (`RefCell::borrow`).
    ///
    /// # Panics
    /// Panics if they are mutably borrowed.
    #[inline]
    #[track_caller]
    pub fn borrow(&self) -> SlotsRef<'_> {
        self.try_borrow().expect("already mutably borrowed")
    }

    /// Borrows the slots unless they are mutably borrowed
    /// (`RefCell::try_borrow`).
    ///
    /// # Errors
    /// [`SlotsBorrowError`] while the slots are mutably borrowed.
    #[inline]
    pub fn try_borrow(&self) -> Result<SlotsRef<'_>, SlotsBorrowError> {
        let b = self.borrow.get();
        // Negative: mutably borrowed; `i32::MAX`: the count is full.
        if b < 0 || b == i32::MAX {
            return Err(SlotsBorrowError);
        }
        self.borrow.set(b + 1);
        Ok(SlotsRef {
            slots: self.slice(),
            borrow: &self.borrow,
        })
    }

    /// The slots unless they are mutably borrowed, without counting a
    /// shared borrow (the test of [`Slots::try_borrow`] without its
    /// increment and decrement): for the plain property read, which copies
    /// one value out and is done with the slice.
    ///
    /// # Safety
    /// Nothing that can borrow these slots mutably may run while the slice
    /// is used: no PHP code, no destructor, no release of a value that may
    /// free an object or array (copying values out, the release of a string
    /// or a scalar, are fine). The mutable borrows of a property access
    /// (`__get`, hooks, by-reference iteration, an `ArrayAccess` on a
    /// property) that are live when this is called make it return `None`,
    /// as `try_borrow` fails; none can start while the slice is used.
    /// [`Slots::is_mut_borrowed`] lets the caller assert that in debug
    /// builds once it is done.
    #[inline(always)]
    #[allow(clippy::inline_always)] // the property read's slot access
    pub unsafe fn peek(&self) -> Option<&[Value]> {
        if self.borrow.get() < 0 {
            return None;
        }
        // SAFETY: no exclusive borrow is live (tested above) and none
        // starts while the slice is used (the caller's contract), so the
        // slots are not written meanwhile; they live as long as the object,
        // which `&self` keeps alive.
        Some(unsafe { self.slice().as_ref() })
    }

    /// The slots, writable, unless they are borrowed at all, without
    /// marking an exclusive borrow (the test of [`Slots::try_borrow_mut`]
    /// without its two writes of the flag): `OBJ_PROP(zobj, prop_offset)`
    /// of `ZEND_ASSIGN_OBJ`'s fast path (ref: `Zend/zend_vm_def.h`), which
    /// replaces one value and is done with the slice before the old value
    /// is released.
    ///
    /// # Safety
    /// As [`Slots::peek`], and stricter: while the slice is used nothing
    /// else may read or write these slots, and no value may be released
    /// that could run code (a destructor) or free an object (the caller
    /// releases the replaced value once it no longer uses the slice).
    /// Cloning a value (a count increment) is fine.
    /// [`Slots::is_mut_borrowed`] stays `false` meanwhile.
    #[inline(always)]
    #[allow(clippy::inline_always, clippy::mut_from_ref)] // the property write's slot access
    pub unsafe fn peek_mut(&self) -> Option<&mut [Value]> {
        if self.borrow.get() != 0 {
            return None;
        }
        // SAFETY: no borrow is live (tested above) and none starts while
        // the slice is used (the caller's contract), so this reference is
        // unique; the slots live as long as the object, which `&self`
        // keeps alive.
        Some(unsafe { self.slice().as_mut() })
    }

    /// Whether the slots are mutably borrowed now (for debug assertions).
    #[must_use]
    pub fn is_mut_borrowed(&self) -> bool {
        self.borrow.get() < 0
    }

    /// Mutably borrows the slots (`RefCell::borrow_mut`).
    ///
    /// # Panics
    /// Panics if they are borrowed.
    #[inline]
    #[track_caller]
    pub fn borrow_mut(&self) -> SlotsRefMut<'_> {
        self.try_borrow_mut().expect("already borrowed")
    }

    /// Mutably borrows the slots unless they are borrowed
    /// (`RefCell::try_borrow_mut`).
    ///
    /// # Errors
    /// [`SlotsBorrowError`] while the slots are borrowed.
    #[inline]
    pub fn try_borrow_mut(&self) -> Result<SlotsRefMut<'_>, SlotsBorrowError> {
        if self.borrow.get() != 0 {
            return Err(SlotsBorrowError);
        }
        self.borrow.set(-1);
        Ok(SlotsRefMut {
            slots: self.slice(),
            borrow: &self.borrow,
            _marker: PhantomData,
        })
    }
}

impl fmt::Debug for Slots {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Ok(s) = self.try_borrow() {
            fmt::Debug::fmt(&*s, f)
        } else {
            write!(f, "Slots(<borrowed>, {})", self.len)
        }
    }
}

/// The slots were borrowed in a conflicting way ([`Slots::try_borrow`],
/// [`Slots::try_borrow_mut`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlotsBorrowError;

impl fmt::Display for SlotsBorrowError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("object property slots already borrowed")
    }
}

impl std::error::Error for SlotsBorrowError {}

/// A shared borrow of an object's slots ([`Slots::borrow`]).
pub struct SlotsRef<'a> {
    slots: NonNull<[Value]>,
    borrow: &'a Cell<i32>,
}

impl SlotsRef<'_> {
    /// The slot values as a `Vec`, as `.clone()` of a borrow of the former
    /// `RefCell<Vec<_>>` slots gave it (a copy to work on once the borrow
    /// is released; the guard itself is not duplicated).
    // Named for the callers written against `Ref<Vec<_>>::clone`; a guard
    // implementing `Clone` would hold the borrow instead.
    #[allow(clippy::should_implement_trait)]
    #[must_use]
    pub fn clone(&self) -> Vec<Value> {
        self.to_vec()
    }
}

impl Deref for SlotsRef<'_> {
    type Target = [Value];

    #[inline]
    fn deref(&self) -> &[Value] {
        // SAFETY: `slots` is the object's initialized slot storage, which
        // lives as long as the object, kept alive by the `'a` borrow of its
        // data; the shared borrow counted in `borrow` keeps the only writer
        // (`SlotsRefMut`) away until this guard is dropped.
        unsafe { self.slots.as_ref() }
    }
}

impl Drop for SlotsRef<'_> {
    #[inline]
    fn drop(&mut self) {
        self.borrow.set(self.borrow.get() - 1);
    }
}

impl fmt::Debug for SlotsRef<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&**self, f)
    }
}

/// An exclusive borrow of an object's slots ([`Slots::borrow_mut`]).
pub struct SlotsRefMut<'a> {
    slots: NonNull<[Value]>,
    borrow: &'a Cell<i32>,
    _marker: PhantomData<&'a mut [Value]>,
}

impl Deref for SlotsRefMut<'_> {
    type Target = [Value];

    #[inline]
    fn deref(&self) -> &[Value] {
        // SAFETY: as for `SlotsRef`; the exclusive borrow (`borrow` is -1)
        // keeps every other guard away until this one is dropped.
        unsafe { self.slots.as_ref() }
    }
}

impl DerefMut for SlotsRefMut<'_> {
    #[inline]
    fn deref_mut(&mut self) -> &mut [Value] {
        // SAFETY: as for `deref`; `&mut self` makes the reference unique.
        unsafe { self.slots.as_mut() }
    }
}

impl Drop for SlotsRefMut<'_> {
    #[inline]
    fn drop(&mut self) {
        self.borrow.set(self.borrow.get() + 1);
    }
}

impl fmt::Debug for SlotsRefMut<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&**self, f)
    }
}

/// The largest inline slot storage: a class with more declared slots keeps
/// them in a buffer of their own.
const MAX_INLINE: usize = 64;

/// The payload of an object's allocation: the fixed part, then room for
/// `N` declared property slots, of which the first `data.slots.len()` are
/// initialized (`zend_object` and its `properties_table`). A block without
/// inline room (`N == 0`) keeps the slots of a class with more than
/// [`MAX_INLINE`] in a separate buffer.
#[repr(C)]
pub(crate) struct ObjectBlock<const N: usize> {
    data: ObjectData,
    /// Written through the [`Slots`] pointer while shared references to the
    /// payload exist, hence the `UnsafeCell`.
    inline: UnsafeCell<[MaybeUninit<Value>; N]>,
}

/// Where a block's inline slots start: behind the fixed part, whatever `N`.
const INLINE_AT: usize = std::mem::offset_of!(ObjectBlock<1>, inline);

const _: () = assert!(
    INLINE_AT == std::mem::offset_of!(ObjectBlock<0>, inline)
        && INLINE_AT == std::mem::offset_of!(ObjectBlock<MAX_INLINE>, inline)
);

/// Every object payload: [`data`] finds its [`ObjectData`] through the
/// family header ([`Obj::new_in_family`]).
impl<const N: usize> PhpObject for ObjectBlock<N> {
    #[inline]
    fn handle(&self) -> u32 {
        self.data.handle.get()
    }
    fn class_name(&self) -> ZStr {
        display_name(&self.data.class.name)
    }
    #[inline]
    fn as_any(&self) -> &dyn Any {
        &self.data
    }
    #[inline]
    fn release_last(&self, this: &Obj) {
        self.data.release_last(this);
    }
    unsafe fn release(o: &Obj) {
        // SAFETY: the caller's, for this type.
        unsafe { release_plain(o) }
    }
    unsafe fn possible_root(o: &Obj) {
        // SAFETY: the caller's: an object of this VM's.
        unsafe { crate::gc::possible_root_vm_obj(o) }
    }
}

/// The free (see [`free_object`]), once the last handle is gone for good.
impl<const N: usize> Drop for ObjectBlock<N> {
    fn drop(&mut self) {
        let len = self.data.slots.len();
        if len > N {
            // SAFETY: slots that do not fit inline (a block of `N == 0` for
            // more than `MAX_INLINE`) are the `len` of the buffer
            // `new_block` made with `Box::into_raw` (a separate
            // allocation, not under the drop glue's exclusive borrow of the
            // cell); nothing refers to it once the object is being freed.
            // (Its values are `free_object`'s to release, as inline ones.)
            let mut buf: Box<[MaybeUninit<Value>]> = unsafe {
                Box::from_raw(ptr::slice_from_raw_parts_mut(
                    self.data.slots.first.get().as_ptr().cast(),
                    len,
                ))
            };
            // SAFETY: the buffer's `len` values are initialized.
            let slots = unsafe { &mut *(ptr::from_mut(&mut *buf) as *mut [Value]) };
            free_object(&mut self.data, slots);
        } else {
            let inline = &mut self.inline.get_mut()[..len];
            // SAFETY: `new_block` initialized the first `len` entries (they
            // are only ever replaced by other values since). They are
            // reached through this drop's own exclusive reference, not the
            // `Slots` pointer, which may not be used while the drop glue
            // holds the cell (`Obj::payload_ptr`).
            let slots: &mut [Value] =
                unsafe { std::slice::from_raw_parts_mut(inline.as_mut_ptr().cast::<Value>(), len) };
            free_object(&mut self.data, slots);
        }
    }
}

/// An [`ObjectBlock`] of an instance of a class with
/// `cflags::NATIVE_STATE` ([`oflags::TAIL_ROOM`]): the slots are always
/// inline, and the [`TAIL_SLOTS`] of room after them are the cell of the
/// object's boxed internal state ([`ObjectData::state_cell`]), written on
/// first use ([`oflags::TAIL_STATE`]). A type of its own, so the free of
/// every other object knows nothing of that cell.
#[repr(C)]
struct TailBlock<const N: usize> {
    data: ObjectData,
    /// As [`ObjectBlock`]'s.
    inline: UnsafeCell<[MaybeUninit<Value>; N]>,
}

impl<const N: usize> PhpObject for TailBlock<N> {
    #[inline]
    fn handle(&self) -> u32 {
        self.data.handle.get()
    }
    fn class_name(&self) -> ZStr {
        display_name(&self.data.class.name)
    }
    #[inline]
    fn as_any(&self) -> &dyn Any {
        &self.data
    }
    #[inline]
    fn release_last(&self, this: &Obj) {
        self.data.release_last(this);
    }
    unsafe fn release(o: &Obj) {
        // SAFETY: the caller's, for this type.
        unsafe { release_tailed(o) }
    }
    unsafe fn possible_root(o: &Obj) {
        // SAFETY: the caller's: an object of this VM's.
        unsafe { crate::gc::possible_root_vm_obj(o) }
    }
}

/// [`ObjectBlock`]'s free, with the state taken out of the block's cell
/// first.
impl<const N: usize> Drop for TailBlock<N> {
    fn drop(&mut self) {
        let len = self.data.slots.len();
        let flags = self.data.flags.get();
        let (inline, rest) = self.inline.get_mut().split_at_mut(len);
        let state = if flags & oflags::TAIL_STATE == 0 {
            None
        } else {
            self.data.flags.set(flags & !oflags::TAIL_STATE);
            // SAFETY: with `TAIL_STATE` the room after the slots holds the
            // written cell (`ObjectData::state_cell_or_init`); it is moved
            // out through this drop's own exclusive reference and not read
            // again (the flag is cleared).
            unsafe { rest.as_mut_ptr().cast::<StateCell>().read() }.into_inner()
        };
        // SAFETY: as in `ObjectBlock`'s drop.
        let slots: &mut [Value] =
            unsafe { std::slice::from_raw_parts_mut(inline.as_mut_ptr().cast::<Value>(), len) };
        free_object_with(&mut self.data, slots, flags, false, state);
    }
}

/// Static operations table for an inline [`NativeBlock<T>`], stored in
/// `ObjectData::slots.first` (aligned to 8 bytes, `slots.len == 0`) while
/// [`oflags::INLINE_NATIVE`] is set.
#[repr(C, align(8))]
struct InlineNativeOps {
    type_id: TypeId,
    has_state: unsafe fn(*const ObjectData) -> bool,
    visit_gc: unsafe fn(*const ObjectData, &mut dyn FnMut(&dyn Any)) -> bool,
    clear_gc: unsafe fn(*const ObjectData, &mut dyn FnMut()),
    clear_shutdown: unsafe fn(*const ObjectData),
}

/// A zero-slot PHP object with its native extension state `T` stored inline
/// in the same allocation as [`ObjectData`], matching php-src's
/// `zend_object_alloc(sizeof(custom_obj), ce)`.
#[repr(C)]
struct NativeBlock<T: 'static> {
    data: ObjectData,
    state: RefCell<Option<T>>,
}

impl<T: 'static> NativeBlock<T> {
    const OPS: InlineNativeOps = InlineNativeOps {
        type_id: TypeId::of::<T>(),
        has_state: Self::has_state_raw,
        visit_gc: Self::visit_gc_raw,
        clear_gc: Self::clear_gc_raw,
        clear_shutdown: Self::clear_shutdown_raw,
    };

    unsafe fn from_data<'a>(d: *const ObjectData) -> &'a Self {
        // SAFETY: caller guarantees `d` is the `data` field of `NativeBlock<T>`.
        unsafe { &*d.cast::<Self>() }
    }

    unsafe fn has_state_raw(d: *const ObjectData) -> bool {
        // SAFETY: the caller's: `d` is the `data` field of a `NativeBlock<T>`.
        let b = unsafe { Self::from_data(d) };
        b.state.borrow().is_some()
    }

    unsafe fn visit_gc_raw(d: *const ObjectData, f: &mut dyn FnMut(&dyn Any)) -> bool {
        // SAFETY: the caller's: `d` is the `data` field of a `NativeBlock<T>`.
        let b = unsafe { Self::from_data(d) };
        match b.state.try_borrow() {
            Ok(s) => {
                if let Some(ref val) = *s {
                    f(val);
                }
                true
            }
            Err(_) => false,
        }
    }

    unsafe fn clear_gc_raw(d: *const ObjectData, release: &mut dyn FnMut()) {
        // SAFETY: the caller's: `d` is the `data` field of a `NativeBlock<T>`.
        let b = unsafe { Self::from_data(d) };
        // (A type test per `T`, folded away.)
        let traversed = |v: &T| {
            TypeId::of::<T>() == TypeId::of::<crate::closure::ClosureData>()
                || crate::gc::is_traversed(v)
        };
        let state = match b.state.try_borrow_mut() {
            Ok(mut s) if s.as_ref().is_some_and(traversed) => s.take(),
            _ => None,
        };
        release();
        drop(state);
    }

    unsafe fn clear_shutdown_raw(d: *const ObjectData) {
        // SAFETY: the caller's: `d` is the `data` field of a `NativeBlock<T>`.
        let b = unsafe { Self::from_data(d) };
        let taken = b.state.try_borrow_mut().ok().and_then(|mut s| s.take());
        drop(taken);
    }
}

impl<T: 'static> PhpObject for NativeBlock<T> {
    #[inline]
    fn handle(&self) -> u32 {
        self.data.handle.get()
    }
    fn class_name(&self) -> ZStr {
        display_name(&self.data.class.name)
    }
    #[inline]
    fn as_any(&self) -> &dyn Any {
        &self.data
    }
    #[inline]
    fn release_last(&self, this: &Obj) {
        self.data.release_last(this);
    }
    unsafe fn possible_root(o: &Obj) {
        // SAFETY: the caller's: an object of this VM's.
        unsafe { crate::gc::possible_root_vm_obj(o) }
    }
    unsafe fn release(o: &Obj) {
        // SAFETY: the caller's: the last handle of an object whose payload
        // is a `Self`; one with a destructor to run goes the long way.
        unsafe {
            // (A type test per `T`, folded away.)
            if TypeId::of::<T>() == TypeId::of::<crate::closure::ClosureData>() {
                return release_closure(o);
            }
            let d = data_unchecked(o);
            if d.flags.get() & oflags::DESTRUCTED == 0 && d.class.has_destructor() {
                Obj::release_by_steps(o);
            } else {
                Obj::free_last::<Self>(o);
            }
        }
    }
}

impl<T: 'static> Drop for NativeBlock<T> {
    fn drop(&mut self) {
        let flags = self.data.flags.get();
        let state = self.state.get_mut().take();
        // Fast path: no GC roots, no WeakRefs, no dynamic/stale/extra state
        // (the flags would say), and state cannot hold PHP objects
        // (`NATIVE_NO_GC`).
        if flags == (oflags::INLINE_NATIVE | oflags::NATIVE_NO_GC)
            && self.data.dynamic.get_mut().is_none()
        {
            drop(state);
            release_store_slot(self.data.handle.get(), None);
            return;
        }
        // `zend_weakrefs_notify`: purge WeakMap entries *before* dropping the
        // inline native state (e.g. a Closure's `use` bindings), matching
        // `free_object`.
        let handle = self.data.handle.get();
        if flags & oflags::WEAKLY_REF != 0 {
            self.data
                .flags
                .set(self.data.flags.get() & !oflags::WEAKLY_REF);
            crate::weakref::object_freed(handle);
        }
        if flags & oflags::NATIVE_NO_GC == 0 {
            if let Some(ref s) = state {
                // A closure, the commonest state by far, is traversed
                // directly, without the lookup by type and its erased
                // call; one that binds nothing (no `$this`, no `use`d or
                // `static` variables) offers nothing and is not traversed
                // at all. (A type check per `T`, folded away for every
                // other state type.)
                match (s as &dyn std::any::Any).downcast_ref::<crate::closure::ClosureData>() {
                    Some(c) if c.holds_nothing() => {}
                    Some(c) => crate::gc::root_closure_state(c),
                    None => crate::gc::root_native_state(s),
                }
            }
        }
        drop(state);
        if flags & (oflags::STALE_PROPS | oflags::EXTRA) == 0
            && self.data.dynamic.get_mut().is_none()
        {
            // All that is left of `free_object`, there being no slots.
            leave_root_buffer(&self.data);
            free_handle(handle, false);
        } else {
            free_object(&mut self.data, &mut []);
        }
    }
}

/// Visits an object's inline native state for GC graph construction; returns
/// `false` if the state is currently mutably borrowed (caller pins the node).
pub(crate) fn visit_inline_native(d: &ObjectData, f: &mut dyn FnMut(&dyn Any)) -> bool {
    if d.flags.get() & (oflags::INLINE_NATIVE | oflags::NATIVE_NO_GC) != oflags::INLINE_NATIVE {
        return true;
    }
    // SAFETY: `oflags::INLINE_NATIVE` guarantees `slots.first` points at a
    // static `InlineNativeOps` for the `NativeBlock<T>` containing `d`.
    unsafe {
        let ops = &*d.slots.first.get().as_ptr().cast::<InlineNativeOps>();
        (ops.visit_gc)(d, f)
    }
}

/// Takes the traversed inline native state out of a garbage object, if it
/// has one, runs `release` (what else the object held goes first), then
/// drops the state.
pub(crate) fn clear_inline_native(d: &ObjectData, release: &mut dyn FnMut()) {
    if d.flags.get() & (oflags::INLINE_NATIVE | oflags::NATIVE_NO_GC) != oflags::INLINE_NATIVE {
        return release();
    }
    // SAFETY: as in `visit_inline_native`.
    unsafe {
        let ops = &*d.slots.first.get().as_ptr().cast::<InlineNativeOps>();
        (ops.clear_gc)(d, release);
    }
}

thread_local! {
    static STORE: RefCell<ObjectStore> = RefCell::new(ObjectStore::default());
    static PENDING: RefCell<Vec<Due>> = const { RefCell::new(Vec::new()) };
    static HAS_PENDING: Cell<bool> = const { Cell::new(false) };
    /// Bumped whenever an object is queued on [`PENDING`]: lets
    /// `ObjectData::drop` see whether releasing its contents queued
    /// destructors.
    static PENDING_SEQ: Cell<u32> = const { Cell::new(0) };
    static DESTRUCTORS_ENABLED: Cell<bool> = const { Cell::new(true) };
    /// Per-object property orders by handle; an entry only counts while its
    /// object carries [`oflags::PROP_ORDER`].
    static PROP_ORDERS: RefCell<HashMap<u32, Rc<PropOrder>>> = RefCell::new(HashMap::new());
    /// Size of [`PROP_ORDERS`] at which entries of freed objects are pruned.
    static PROP_ORDERS_PRUNE_AT: Cell<usize> = const { Cell::new(PROP_ORDERS_MIN_PRUNE) };
    /// Handles of objects whose declared property is being unset while
    /// releasing its old value runs destructors (see
    /// [`begin_stale_count`]); one entry per pending unset.
    static STALE_COUNTS: RefCell<Vec<u32>> = const { RefCell::new(Vec::new()) };
}

/// The close of a released resource that runs PHP code.
pub type ReleasedClose = Box<dyn FnOnce(&mut Vm) -> VmResult<()>>;

/// What a release left for the next safe point: PHP code that php-src runs
/// inside the release. Queued in the order of the releases.
pub(crate) enum Due {
    /// The `__destruct` of an object whose last handle went.
    Destructor(Obj),
    /// The close of a resource whose last handle went.
    Close(ReleasedClose),
}

/// Smallest [`PROP_ORDERS`] size that triggers pruning.
const PROP_ORDERS_MIN_PRUNE: usize = 64;

/// `zend_objects_store_init(&EG(objects_store), 1024)`: the store's initial
/// size, allocated before any script runs.
const STORE_INITIAL: usize = 1024;

/// One slot of the object store (`object_buckets[handle]`), one word as
/// in php-src: null while its handle is taken but holds no object (yet, or
/// any more: a handle waiting behind another object's destructor); a live
/// object's weak handle (its block's address, a multiple of 8); or, on the
/// free list, the next free handle shifted left with the low bit set
/// (`SET_OBJ_BUCKET_NUMBER`, `OBJ_BUCKET_INVALID`), 0 ending the list.
struct StoreSlot(*mut ());

impl StoreSlot {
    /// A taken handle with no object.
    const EMPTY: StoreSlot = StoreSlot(ptr::null_mut());

    /// The slot of a live object: its weak handle.
    #[inline]
    fn live(w: ObjWeak) -> StoreSlot {
        StoreSlot(w.into_raw().as_ptr())
    }

    /// A free slot, `next` the free handle after it (0: none).
    #[inline]
    fn free(next: u32) -> StoreSlot {
        StoreSlot(ptr::without_provenance_mut(((next as usize) << 1) | 1))
    }

    /// Whether the slot is on the free list.
    #[inline]
    fn is_free(&self) -> bool {
        self.0.addr() & 1 != 0
    }

    /// The free handle after this free slot.
    #[inline]
    fn next_free(&self) -> u32 {
        debug_assert!(self.is_free());
        u32::try_from(self.0.addr() >> 1).unwrap_or(0)
    }

    /// The weak handle a live slot holds.
    #[inline]
    fn weak(&self) -> Option<NonNull<()>> {
        if self.is_free() {
            None
        } else {
            NonNull::new(self.0)
        }
    }

    /// Whether the slot's object has a cell for native state.
    #[inline]
    fn has_native_state(&self) -> bool {
        const NATIVE: u32 = oflags::INLINE_NATIVE | oflags::TAIL_STATE | oflags::EXTRA;
        self.upgrade().is_some_and(|o| {
            // SAFETY: the store holds this VM's objects only.
            let d = unsafe { data_unchecked(&o) };
            d.flags.get() & NATIVE != 0
        })
    }

    /// The live object, as a further handle of it.
    #[inline]
    fn upgrade(&self) -> Option<Obj> {
        let p = self.weak()?;
        // SAFETY: the slot owns the weak handle at `p`; it is lent here and
        // not dropped.
        let w = std::mem::ManuallyDrop::new(unsafe { ObjWeak::from_raw(p) });
        w.upgrade()
    }
}

impl Drop for StoreSlot {
    fn drop(&mut self) {
        if let Some(p) = self.weak() {
            // SAFETY: a live slot owns its weak handle, given back once here.
            drop(unsafe { ObjWeak::from_raw(p) });
        }
    }
}

struct ObjectStore {
    /// The slots by handle (index = handle - 1); a slot is cleared from
    /// inside the object's own `Drop`, when the object may not be read.
    objects: Vec<StoreSlot>,
    /// The free list's head (`free_list_head`), 0 when it is empty: LIFO,
    /// threaded through the free slots themselves, as php-src's.
    free_head: u32,
    /// `EG_FLAGS_OBJECT_STORE_NO_REUSE`: while shutdown destructors run,
    /// new objects take fresh handles past the end of the store.
    no_reuse: bool,
    /// Handles of freed objects whose release queued a destructor, keyed
    /// by the handle of the last object so queued: they join the free
    /// list once that object is freed (or survives its destructor). In
    /// php-src the nested object is destructed and freed inside
    /// `zend_object_std_dtor` of the outer one, before the outer handle
    /// goes on the free list, so the outer handle is reused first.
    followers: crate::builtins::serial::AddrMap<Vec<u32>>,
}

impl Default for ObjectStore {
    fn default() -> Self {
        Self {
            objects: Vec::with_capacity(STORE_INITIAL),
            free_head: 0,
            no_reuse: false,
            followers: HashMap::default(),
        }
    }
}

impl ObjectStore {
    /// `zend_objects_store_put`: the next handle — the head of the free
    /// list unless reuse is suspended, else a new slot at the end.
    #[inline]
    fn take_handle(&mut self) -> u32 {
        if !self.no_reuse && self.free_head != 0 {
            let h = self.free_head;
            if let Some(slot) = self.objects.get_mut(h as usize - 1) {
                self.free_head = slot.next_free();
                // A free slot owns nothing: no drop.
                std::mem::forget(std::mem::replace(slot, StoreSlot::EMPTY));
                return h;
            }
        }
        self.take_new_handle()
    }

    /// `EG(objects_store).object_buckets[handle] = object` for a handle
    /// [`ObjectStore::take_handle`] just gave: its slot is empty, so
    /// nothing in it is dropped.
    #[inline]
    fn put(&mut self, handle: u32, o: &Obj) {
        let slot = &mut self.objects[handle as usize - 1];
        debug_assert!(slot.0.is_null());
        std::mem::forget(std::mem::replace(slot, StoreSlot::live(o.downgrade())));
    }

    /// [`ObjectStore::take_handle`] with no free one: a slot at the end.
    #[inline(never)]
    fn take_new_handle(&mut self) -> u32 {
        if self.objects.len() == self.objects.capacity() {
            self.grow();
        }
        self.objects.push(StoreSlot::EMPTY);
        u32::try_from(self.objects.len()).unwrap_or(u32::MAX)
    }

    /// The handle [`ObjectStore::take_handle`] will give.
    fn next_handle(&self) -> u32 {
        if !self.no_reuse && self.free_head != 0 {
            self.free_head
        } else {
            u32::try_from(self.objects.len() + 1).unwrap_or(u32::MAX)
        }
    }

    /// The full store doubles (`zend_objects_store_put`'s `erealloc`).
    /// Freeing an object never allocates: the free list lives in the
    /// slots (no `memory_get_usage()` delta after a first object comes and
    /// goes, bug #79881).
    #[cold]
    #[inline(never)]
    fn grow(&mut self) {
        self.objects.reserve(self.objects.len().max(STORE_INITIAL));
    }

    /// `ZEND_OBJECTS_STORE_ADD_TO_FREE_LIST(handle)`: the slot (dropping
    /// the weak handle it may still hold) becomes the free list's head.
    #[inline]
    fn push_free(&mut self, handle: u32) {
        let next = self.free_head;
        let Some(slot) = self.objects.get_mut((handle as usize).wrapping_sub(1)) else {
            return;
        };
        debug_assert!(!slot.is_free(), "handle {handle} freed twice");
        *slot = StoreSlot::free(next);
        self.free_head = handle;
    }

    /// [`ObjectStore::push_free`] for the handle of `o`, whose last handle is
    /// gone and whose block is still there: the slot's weak handle is given
    /// back without a look whether it was the last. `false`, and nothing is
    /// done, when handles wait for others or the slot is not `o`'s.
    ///
    /// # Safety
    /// `o`'s block has not been given up.
    #[inline(always)]
    #[allow(clippy::inline_always)] // the end of the objects' releases
    unsafe fn push_free_of(&mut self, o: &Obj, handle: u32) -> bool {
        let next = self.free_head;
        let Some(slot) = self.objects.get_mut((handle as usize).wrapping_sub(1)) else {
            return false;
        };
        if !o.is_weak_raw(slot.0) || !self.followers.is_empty() {
            return false;
        }
        // SAFETY: the slot held the weak handle, which it forgets here.
        unsafe {
            std::mem::forget(std::mem::replace(slot, StoreSlot::free(next)));
            o.forget_weak_raw();
        }
        self.free_head = handle;
        true
    }

    /// The slot of `handle` cleared, then [`ObjectStore::release_handle`].
    #[cold]
    #[inline(never)]
    fn release_later(&mut self, handle: u32, anchor: Option<u32>) {
        if let Some(slot) = self.objects.get_mut((handle as usize).wrapping_sub(1)) {
            *slot = StoreSlot::EMPTY;
            self.release_handle(handle, anchor);
        }
    }

    /// `ZEND_OBJECTS_STORE_ADD_TO_FREE_LIST` for `handle` (then for the
    /// handles waiting on it), or, with `anchor`, defers them all until
    /// the object `anchor` is released.
    fn release_handle(&mut self, handle: u32, anchor: Option<u32>) {
        let waiting = if self.followers.is_empty() {
            None
        } else {
            self.followers.remove(&(handle as usize))
        };
        if let Some(a) = anchor {
            let dst = self.followers.entry(a as usize).or_default();
            dst.push(handle);
            if let Some(w) = waiting {
                dst.extend(w);
            }
        } else {
            self.push_free(handle);
            for h in waiting.into_iter().flatten() {
                self.push_free(h);
            }
        }
    }
}

/// Creates this thread's object store at its initial size (VM startup), so
/// the first object of a script does not allocate it.
pub(crate) fn prewarm_store() {
    STORE.with(|_| {});
}

/// `zend_objects_store_free_object_storage()` at the end of a request.
///
/// What is still alive once the request's variables, frames and tables are
/// released is what the request leaked to cycles. php-src frees it with
/// the request's memory; kept, it would grow a long-running worker by every
/// request, and the next request's collector would find (and count) it.
/// With destructors off (`zend_objects_store_mark_destructed`: the shutdown
/// destructors have run, or a fatal error skipped them), the properties and
/// native state of every live object are released in reverse handle order
/// (`free_obj`), which frees each cycle through an object; then the
/// references in the arrays the collector buffered are emptied, which frees
/// the cycles of arrays and references alone.
pub(crate) fn free_object_storage() {
    crate::closure::drop_cached_closures();
    crate::gc::forget_dtor_fiber();
    let live = live_objects();
    let arrays = php_runtime::ref_roots::take();
    if live.is_empty() && arrays.is_empty() {
        return;
    }
    for o in &live {
        let d = data(o);
        d.flags.set(d.flags.get() | oflags::DESTRUCTED);
    }
    let mut old = php_runtime::array::DeepRelease::new();
    let mut slots: Vec<Value> = Vec::new();
    for o in live.iter().rev() {
        let d = data(o);
        // Everything is taken out before anything is released; the
        // objects themselves are freed once `live` goes.
        if let Ok(mut s) = d.slots.try_borrow_mut() {
            slots.extend(s.iter_mut().map(Value::take_undef));
        }
        let dynamic = d.dynamic.try_borrow_mut().ok().and_then(|mut t| t.take());
        let lazy = d
            .extra()
            .and_then(|e| e.lazy.try_borrow_mut().ok().and_then(|mut t| t.take()));
        free_native_state(d);
        for v in slots.drain(..) {
            old.push(v);
        }
        if let Some(t) = dynamic {
            old.push(Value::Array(t));
        }
        drop(lazy);
    }
    old.finish();
    empty_references(arrays);
    drop(live);
    // The arrays the releases above buffered.
    drop(php_runtime::ref_roots::take());
}

/// Empties every reference that `arrays` lead to through arrays and
/// references, and releases what they held: a cycle of arrays and references
/// alone goes through a reference, as an array holds no array it is in.
fn empty_references(arrays: Vec<Value>) {
    let mut seen = std::collections::HashSet::new();
    let mut old = php_runtime::array::DeepRelease::new();
    let mut todo = arrays;
    while let Some(v) = todo.pop() {
        if let Some(a) = v.as_array().filter(|a| seen.insert(a.addr())) {
            for e in a.values() {
                match e.kind() {
                    php_runtime::Kind::Array(_) => todo.push(e.clone()),
                    php_runtime::Kind::Reference(r) => todo.push(r.take()),
                    _ => {}
                }
            }
        }
        old.push(v);
    }
    old.finish();
}

/// Releases the native state of `d` (`free_obj`), unless it is in use.
fn free_native_state(d: &ObjectData) {
    if d.flags.get() & oflags::INLINE_NATIVE != 0 {
        // SAFETY: `oflags::INLINE_NATIVE` guarantees `slots.first` holds `InlineNativeOps`.
        unsafe {
            let ops = &*d.slots.first.get().as_ptr().cast::<InlineNativeOps>();
            (ops.clear_shutdown)(d);
        }
    }
    if let Some(c) = d.state_cell() {
        let state = c.try_borrow_mut().ok().and_then(|mut t| t.take());
        drop(state);
    }
}

/// `zend_objects_store_free_object_storage()` as php-src's fast shutdown
/// runs it, once the destructors have run (or a fatal error skipped them)
/// and the resources are closed: every object left with a `free_obj` of its
/// own releases its native state, newest first, whatever still holds it. An
/// archive is written, a connection closed, a lock given back, also for an
/// object in a cycle and for one in the frame of a suspended generator or
/// fiber. The tables, the functions and the objects themselves are still
/// there: what a state refers to is valid while it goes.
///
/// A closure gives up its bound variables only. A frame of a generator or a
/// fiber may be one of its calls, and runs the op array it owns (php-src
/// frees no memory here).
pub(crate) fn free_native_states() {
    let mut i = store_len();
    if i == 0 {
        return;
    }
    loop {
        // (The store is not borrowed while a state is released: what is
        // freed gives its handle back.)
        let next = STORE.with(|s| {
            let s = s.borrow();
            let older = &s.objects[..i.min(s.objects.len())];
            i = older.iter().rposition(StoreSlot::has_native_state)?;
            older[i].upgrade()
        });
        let Some(o) = next else {
            break;
        };
        if !crate::closure::release_bound_variables(&o) {
            free_native_state(data(&o));
        }
    }
}

/// How many handles ahead [`empty_objects`] asks for the objects it is
/// about to come to.
const OBJECTS_AHEAD: usize = 8;

/// Takes the properties out of every object still alive when a request ends,
/// newest first, and releases them, before the tables that hold the objects
/// go: whatever its handles are in, an object is then freed without a
/// release within the release. php-src frees none of them, it drops the
/// request's memory; here the objects are come to in the store's order, so
/// that they can be asked for ahead, and what they held is released many
/// blocks at a time ([`DeepRelease`](php_runtime::array::DeepRelease)).
///
/// The destructors are off by then (see [`free_object_storage`]): nothing
/// can look at a property any more. Native state stays with its object: a
/// generator's or a fiber's frames may run the op array a closure's state
/// owns, and go before it as they always did.
pub(crate) fn empty_objects() {
    let mut i = store_len();
    if i == 0 {
        return;
    }
    let mut old = php_runtime::array::DeepRelease::new();
    while i != 0 {
        i -= 1;
        // (The store is not borrowed while a value is released: what is
        // freed gives its handle back.)
        let o = STORE.with(|s| {
            let s = s.borrow();
            if let Some(p) = i
                .checked_sub(OBJECTS_AHEAD)
                .and_then(|j| s.objects.get(j))
                .and_then(StoreSlot::weak)
            {
                // The block's head, the fixed part and the first slots.
                let p = p.as_ptr().cast::<u8>();
                for line in [0, 64, 128] {
                    php_runtime::hint::prefetch(p.wrapping_add(line));
                }
            }
            s.objects.get(i).and_then(StoreSlot::upgrade)
        });
        let Some(o) = o else {
            continue;
        };
        let d = data(&o);
        d.flags.set(d.flags.get() | oflags::DESTRUCTED);
        for i in 0..d.slots.len() {
            // (Not borrowed while a value is released.)
            let v = match d.slots.try_borrow_mut() {
                Ok(mut s) if s[i].is_refcounted() => s[i].take_undef(),
                _ => continue,
            };
            old.push(v);
        }
        let dynamic = d.dynamic.try_borrow_mut().ok().and_then(|mut t| t.take());
        if let Some(t) = dynamic {
            old.push(Value::Array(t));
        }
    }
    old.finish();
}

/// Debug builds: nothing holds an object of the request that ends. One
/// kept (by a thread-local, a cache of a kept script) would give its
/// handle back when a later request's object has it.
#[cfg(debug_assertions)]
pub(crate) fn assert_none_left() {
    let left: Vec<String> = live_objects()
        .iter()
        .map(|o| format!("{} #{}", data(o).class.name, data(o).handle.get()))
        .collect();
    assert!(left.is_empty(), "objects outlive their request: {left:?}");
}

/// Resets the thread-local object store and handle counters for a new request.
pub fn reset_store() {
    STORE.with(|s| {
        let mut s = s.borrow_mut();
        s.objects.clear();
        if s.objects.capacity() > STORE_INITIAL * 4 {
            s.objects = Vec::with_capacity(STORE_INITIAL);
        }
        s.free_head = 0;
        s.no_reuse = false;
        s.followers.clear();
    });
    PENDING.with(|p| p.borrow_mut().clear());
    HAS_PENDING.with(|p| p.set(false));
    PENDING_SEQ.with(|p| p.set(0));
    DESTRUCTORS_ENABLED.with(|d| d.set(true));
    PROP_ORDERS.with(|p| p.borrow_mut().clear());
    PROP_ORDERS_PRUNE_AT.with(|p| p.set(PROP_ORDERS_MIN_PRUNE));
    STALE_COUNTS.with(|s| s.borrow_mut().clear());
}

impl ObjectData {
    /// `zend_objects_store_del` on `GC_REFCOUNT == 0` (the payload's
    /// [`PhpObject::release_last`]): an object whose `__destruct` has not
    /// run keeps itself alive for it.
    #[inline]
    fn release_last(&self, this: &Obj) {
        if self.flags.get() & oflags::DESTRUCTED != 0 || !self.class.has_destructor() {
            return;
        }
        // A generator with nothing to unwind is closed here, without the
        // destructor call.
        if self.class.internal == crate::class::InternalKind::Generator
            && crate::generator::close_on_release(this)
        {
            return;
        }
        queue_destructor(self, this);
    }
}

/// `o` needs no destructor call (`GC_ADD_FLAGS(obj, IS_OBJ_DESTRUCTOR_CALLED)`).
pub fn mark_destructed(o: &Obj) {
    let d = data(o);
    d.flags.set(d.flags.get() | oflags::DESTRUCTED);
}

/// Queues `this` (the last handle of `d`, about to be dropped) for its
/// destructor: the clone keeps the object alive at count 1, the executor
/// calls `__destruct` on it at the next safe point and drops it, which frees
/// the object unless the destructor stored it somewhere (`DESTRUCTED` then
/// keeps it from running twice).
#[cold]
#[inline(never)]
fn queue_destructor(d: &ObjectData, this: &Obj) {
    if !DESTRUCTORS_ENABLED.with(Cell::get) {
        return;
    }
    d.flags.set(d.flags.get() | oflags::DESTRUCTED);
    // `try_with`/`try_borrow_mut`: the last handle may go during thread
    // teardown or while the queue is being taken; the object is then freed
    // without its destructor, as before.
    let _ = PENDING.try_with(|p| {
        if let Ok(mut p) = p.try_borrow_mut() {
            p.push(Due::Destructor(this.clone()));
            HAS_PENDING.with(|h| h.set(true));
            // The executor runs the queue at its next safe point.
            crate::interrupt::raise_safe_point();
            PENDING_SEQ.with(|c| c.set(c.get().wrapping_add(1)));
        }
    });
}

/// Queues the close of a resource whose last handle went outside a native
/// call, when closing it runs PHP code (a stream of a user wrapper, or one
/// with a user filter): it takes its turn among the destructors.
#[cold]
pub fn queue_close(close: ReleasedClose) {
    let _ = PENDING.try_with(|p| {
        if let Ok(mut p) = p.try_borrow_mut() {
            p.push(Due::Close(close));
            HAS_PENDING.with(|h| h.set(true));
            crate::interrupt::raise_safe_point();
        }
    });
}

/// Whether a slot value owns nothing (undefined, or a scalar: php-src's
/// non-refcounted zvals), so copying it is a bitwise copy and releasing it
/// a no-op.
#[inline(always)]
#[allow(clippy::inline_always)] // a tag test in the per-slot loops
fn owns_nothing(v: &Value) -> bool {
    !v.is_refcounted()
}

/// The free: `zend_object_std_dtor` and the tail of
/// `zend_objects_store_del`, once the last handle is gone for good (no
/// destructor left to run), from the payload's `Drop`. `slots` are the
/// object's initialized slots. Only `d` and `slots` (reached through the
/// payload's own exclusive reference) are touched: the block is under the drop
/// glue's exclusive borrow.
fn free_object(d: &mut ObjectData, slots: &mut [Value]) {
    let handle = d.handle.get();
    let flags = d.flags.get();
    // The common free: no side tables, no dynamic properties or native
    // state, and only slots that own nothing. Nothing is released then
    // (the slots are left as they are: they are never dropped again,
    // `MaybeUninit`). Slots that own something are [`free_slots`]' if they
    // are all there is, anything else is [`free_contents`]'s.
    let bare = flags & (oflags::STALE_PROPS | oflags::EXTRA) == 0 && d.dynamic.get_mut().is_none();
    let plain = bare && slots.iter().all(owns_nothing);
    if php_runtime::hint::expected(plain && flags & oflags::WEAKLY_REF == 0) {
        // An object that was `$this` of a constructor or of a method called on
        // a temporary is in the root buffer.
        leave_root_buffer(d);
        return free_handle(handle, false);
    }
    if bare && flags & oflags::WEAKLY_REF == 0 {
        let r = slots.as_mut_ptr_range();
        // SAFETY: the values of an object without a handle left, which
        // nobody else reads or drops.
        return unsafe { free_slots(handle, r.start, r.end, &raw const d.dynamic.gc_info) };
    }
    free_object_with(d, slots, flags, plain, None);
}

/// `GC_REMOVE_FROM_BUFFER` of an object being freed. It leaves the root buffer
/// once what it held was released (`zend_objects_store_del`: `free_obj`, then
/// this): the slots of its children are free before its own, and the roots that
/// take them later are collected in their order. (So its slot is read here, not
/// before: a collection may have moved it since.)
#[inline(always)]
#[allow(clippy::inline_always)] // a load and its test
fn leave_root_buffer(d: &ObjectData) {
    let info = d.gc_info();
    if info != 0 {
        php_runtime::ref_roots::root_freed(info);
    }
}

/// `ZEND_OBJECTS_STORE_PUT_FREE_LIST`: the handle of `o`, all of whose
/// contents are released, goes back on the free list, unless it waits for a
/// destructor ([`anchor_since`]): one that is due, or was `queued` by the
/// release. Without a call where nothing waits, as nearly always.
///
/// # Safety
/// The last handle of `o` is gone, and its block still there.
#[inline(always)]
#[allow(clippy::inline_always)] // the end of the objects' releases
unsafe fn give_handle_back(o: &Obj, handle: u32, queued: bool) {
    let done = !queued
        && !has_pending_destructors()
        && STORE
            .try_with(|s| match s.try_borrow_mut() {
                // SAFETY: the caller's.
                Ok(mut s) => unsafe { s.push_free_of(o, handle) },
                Err(_) => false,
            })
            .unwrap_or(false);
    if php_runtime::hint::unexpected(!done) {
        free_handle(handle, queued);
    }
}

/// [`give_handle_back`] where something may wait.
#[cold]
#[inline(never)]
fn free_handle(handle: u32, queued: bool) {
    let anchor = if queued || has_pending_destructors() {
        last_pending_handle()
    } else {
        None
    };
    release_store_slot(handle, anchor);
}

/// Whether the release of the last handle of `d` (its `flags` read before)
/// has nothing to do beyond what [`release_plain`] and [`release_tailed`]
/// do: no destructor to run and nothing beside the block
/// ([`is_all_in_block`]).
#[inline(always)]
#[allow(clippy::inline_always)] // a few tests in front of the two
fn is_simple_release(d: &ObjectData, flags: u32) -> bool {
    is_all_in_block(d, flags) && (flags & oflags::DESTRUCTED != 0 || !d.class.has_destructor())
}

/// Whether nothing is kept for `d` (its `flags` read before) outside its
/// block, and it has no dynamic properties and a handle in the store.
#[inline(always)]
#[allow(clippy::inline_always)] // two tests
fn is_all_in_block(d: &ObjectData, flags: u32) -> bool {
    const SIDE: u32 =
        oflags::STALE_PROPS | oflags::EXTRA | oflags::WEAKLY_REF | oflags::UNREGISTERED;
    flags & SIDE == 0
        // SAFETY: the reference is only tested, nothing runs meanwhile.
        && unsafe { d.dynamic.try_borrow_unguarded() }.is_ok_and(Option::is_none)
}

/// [`PhpObject::release`] of an [`ObjectBlock`]: `zend_objects_store_del` of
/// an object that has only its declared properties, in one function where
/// [`Obj::release_by_steps`] goes through the payload's trait, its drop glue
/// ([`free_object`]) and that of its fields. The same things in the same
/// order: the count at zero, the properties (`zend_object_std_dtor`), the
/// root buffer entry, the handle on the free list, the class, the block.
/// Anything else than such an object goes the long way.
///
/// (One body for every `N`, of which the compiler keeps one copy.)
///
/// # Safety
/// As [`PhpObject::release`]; the payload is an `ObjectBlock`.
#[inline(always)]
#[allow(clippy::inline_always)] // the body of `ObjectBlock::release`
unsafe fn release_plain(o: &Obj) {
    // SAFETY: the last handle of the object: nobody else reads or drops
    // what it holds, and a weak handle finds the count 0. The slot pointer
    // reaches the slots (`Slots::first`), of which there are `len`,
    // initialized; the references made here cover the fixed part alone.
    unsafe {
        // (What holds the handle may be gone before the object is.)
        let o = std::mem::ManuallyDrop::new(ptr::read(o));
        let d = data_unchecked(&o);
        let flags = d.flags.get();
        let first = d.slots.first.get().as_ptr();
        // Slots in a buffer of their own: `ObjectBlock`'s drop has it.
        let own_buffer = first.addr() != ptr::from_ref(d).addr() + INLINE_AT;
        if own_buffer || !is_simple_release(d, flags) {
            return Obj::release_by_steps(&o);
        }
        let handle = d.handle.get();
        o.count_down_last();
        let seq = PENDING_SEQ.with(Cell::get);
        // `zend_object_std_dtor`'s `i_zval_ptr_dtor` of each property, as a
        // returning function's variables are released.
        crate::zend_execute::release_cvs_range(first, first.add(d.slots.len()));
        leave_root_buffer(d);
        give_handle_back(&o, handle, PENDING_SEQ.with(Cell::get) != seq);
        drop(ptr::read(&raw const d.class));
        o.free_block();
    }
}

/// [`release_plain`] for a [`TailBlock`] (a reflection object, nearly
/// always) whose properties own nothing: its state is offered to the
/// collector and dropped where the properties would be released
/// ([`free_object_with`]).
///
/// # Safety
/// As [`PhpObject::release`]; the payload is a `TailBlock`.
#[inline(always)]
#[allow(clippy::inline_always)] // the body of `TailBlock::release`
unsafe fn release_tailed(o: &Obj) {
    // SAFETY: as in `release_plain`; with `TAIL_STATE` the room after the
    // slots holds the written cell, moved out here and not read again (the
    // flag is cleared).
    unsafe {
        let o = std::mem::ManuallyDrop::new(ptr::read(o));
        let d = data_unchecked(&o);
        let flags = d.flags.get();
        let first = d.slots.first.get().as_ptr();
        let end = first.add(d.slots.len());
        let mut p = first;
        while p != end && owns_nothing(&*p) {
            p = p.add(1);
        }
        if p != end || !is_simple_release(d, flags) {
            return Obj::release_by_steps(&o);
        }
        let handle = d.handle.get();
        o.count_down_last();
        let seq = PENDING_SEQ.with(Cell::get);
        if flags & oflags::TAIL_STATE != 0 {
            d.flags.set(flags & !oflags::TAIL_STATE);
            if let Some(state) = d.tail_cell().read().into_inner() {
                crate::gc::free_block_state(state);
            }
        }
        leave_root_buffer(d);
        give_handle_back(&o, handle, PENDING_SEQ.with(Cell::get) != seq);
        drop(ptr::read(&raw const d.class));
        o.free_block();
    }
}

/// [`release_plain`] for a closure (`zend_objects_store_del` and
/// `zend_closure_free_storage`): its data is released in place where the
/// drop of a [`NativeBlock`] moves it out first. The same things in the
/// same order: the count at zero, what the closure holds
/// ([`crate::closure::free_closure_data`]), the root buffer entry, the
/// handle, the class, the block. (`Closure` is final and has no destructor.)
///
/// # Safety
/// As [`PhpObject::release`]; the payload is a `NativeBlock<ClosureData>`.
#[inline(always)]
#[allow(clippy::inline_always)] // the body of that type's `release`
unsafe fn release_closure(o: &Obj) {
    type Block = NativeBlock<crate::closure::ClosureData>;
    // SAFETY: as in `release_plain`. The state is reached through its cell's
    // pointer: nobody is left to borrow it (a weak handle finds the count
    // 0), and it is not read again once released.
    unsafe {
        let o = std::mem::ManuallyDrop::new(ptr::read(o));
        let d = data_unchecked(&o);
        debug_assert!(!d.class.has_destructor());
        let flags = d.flags.get();
        if !is_all_in_block(d, flags) {
            return Obj::release_by_steps(&o);
        }
        let handle = d.handle.get();
        o.count_down_last();
        let state = Block::from_data(d).state.as_ptr();
        if let Some(c) = &mut *state {
            crate::closure::free_closure_data(c);
        }
        leave_root_buffer(d);
        give_handle_back(&o, handle, false);
        drop(ptr::read(&raw const d.class));
        o.free_block_of::<Block>();
    }
}

/// The boxed internal state and the lazy state of an object being freed:
/// `tail`, what the cell of its own block held ([`TailBlock`]'s drop took
/// it out), or what its [`ObjectExtra`] has.
#[inline(always)]
#[allow(clippy::inline_always)] // two callers, both out of line: no call, no tuple in memory
fn take_side_state(
    d: &mut ObjectData,
    tail: Option<Box<dyn Any>>,
) -> (Option<Box<dyn Any>>, Option<Box<crate::lazy::LazyInfo>>) {
    let (internal, lazy) = match d.take_extra() {
        Some(mut e) => (e.internal.get_mut().take(), e.lazy.get_mut().take()),
        None => (None, None),
    };
    (tail.or(internal), lazy)
}

/// `zval_ptr_dtor` of what the boxed state of an object being freed owns
/// ([`crate::gc::root_native_state`]); state that was `in_block` (a
/// reflection object's, nearly always) is not looked up in the registry
/// of traversals first.
#[inline(always)]
#[allow(clippy::inline_always)] // a flag test in front of one of two calls
fn root_state(state: &dyn Any, in_block: bool) {
    if in_block {
        crate::gc::root_block_state(state);
    } else {
        crate::gc::root_native_state(state);
    }
}

/// [`free_object`] of an object that holds nothing but its declared
/// properties: they are released in order (`zend_object_std_dtor`'s
/// `i_zval_ptr_dtor`), as a returning function's variables are, then the
/// root buffer entry ([`leave_root_buffer`]) and the handle are.
///
/// # Safety
/// `first` to `end` are values of an object without a handle left: nobody
/// else reads them, and nobody reads or drops them after. `gc_info` is that
/// object's.
#[cold]
#[inline(never)]
unsafe fn free_slots(handle: u32, first: *mut Value, end: *mut Value, gc_info: *const Cell<u32>) {
    let seq = PENDING_SEQ.with(Cell::get);
    // SAFETY: the caller's.
    let info = unsafe {
        crate::zend_execute::release_cvs_range(first, end);
        (*gc_info).get()
    };
    if info != 0 {
        php_runtime::ref_roots::root_freed(info);
    }
    free_handle(handle, PENDING_SEQ.with(Cell::get) != seq);
}

/// Whom a handle being freed waits for: a destructor queued since the count
/// `seq`, or still waiting for the next safe point, runs (and frees its
/// object) before the handle is reusable: php-src runs it inside the release
/// (`zend_object_std_dtor`, or `zend_objects_store_del` of an earlier
/// element of the same array), so that object's handle reaches the free
/// list first and this one is the next reused. Otherwise (`None`) the
/// handle goes straight back on the free list (`zend_objects_store_del`).
#[inline]
fn anchor_since(seq: u32) -> Option<u32> {
    if PENDING_SEQ.try_with(Cell::get).unwrap_or(0) == seq && !has_pending_destructors() {
        None
    } else {
        last_pending_handle()
    }
}

/// [`free_object`] of an object that holds something (not `plain`) or that
/// a weak reference or map knows.
#[inline(never)]
fn free_object_with(
    d: &mut ObjectData,
    slots: &mut [Value],
    flags: u32,
    plain: bool,
    tail: Option<Box<dyn Any>>,
) {
    let handle = d.handle.get();
    let seq = PENDING_SEQ.try_with(Cell::get).unwrap_or(0);
    // `zend_weakrefs_notify`: purge WeakMap entries before the handle can
    // be reused (a value released there may queue a destructor).
    if flags & oflags::WEAKLY_REF != 0 {
        crate::weakref::object_freed(handle);
    }
    if !plain {
        if flags & oflags::STALE_PROPS == 0
            && d.dynamic.get_mut().is_none()
            && slots.iter().all(owns_nothing)
        {
            // Only native/lazy state (a `DateTimeZone`, an `IntlTimeZone`, ...).
            let in_block = tail.is_some();
            let (state, _lazy) = take_side_state(d, tail);
            if let Some(state) = state {
                root_state(&*state, in_block);
            }
        } else {
            free_contents(d, slots, flags, tail);
        }
    }
    leave_root_buffer(d);
    release_store_slot(handle, anchor_since(seq));
}

/// `zend_object_std_dtor` of an object that holds something: the
/// properties (and objects they hold) are released before
/// `zend_objects_store_del` puts the handle on the free list, so that
/// handle is the next one reused: the dynamic table, then the declared
/// slots in order, the native state and the stale copies of a lazy
/// object's slots.
#[inline(never)]
fn free_contents(d: &mut ObjectData, slots: &mut [Value], flags: u32, tail: Option<Box<dyn Any>>) {
    let dynamic = d.dynamic.get_mut().take();
    let in_block = tail.is_some();
    let (internal, _lazy) = take_side_state(d, tail);
    let stale = if flags & oflags::STALE_PROPS == 0 {
        None
    } else {
        crate::lazy::take_stale_slots(d.handle.get())
    };
    // The dynamic properties first (`zend_object_dtor_dynamic_properties`,
    // then `zend_object_dtor_property` of each slot). What they hold can
    // become a possible root when this was the table's last holder
    // (`zend_array_destroy`): one shared with a clone or a
    // `get_object_vars()` result only loses a count (a plain `GC_DELREF`).
    drop(dynamic);
    for slot in slots {
        let v = slot.take_undef();
        // A scalar owns nothing: forgetting it skips the out-of-line
        // `drop_in_place` call (`zval_ptr_dtor` of a non-refcounted zval).
        if owns_nothing(&v) {
            std::mem::forget(v);
        } else {
            // `i_zval_ptr_dtor` of the property: a value that stays
            // referenced (an object in a cycle of its own, an array held
            // elsewhere) becomes a possible root, as when a variable
            // holding it is released. Without it the children of a freed
            // owner that refer to each other were never offered to the
            // collector: `MediaWiki`'s test suite kept 3.8 GB where
            // php-src keeps 1.2 GB.
            crate::gc::possible_root(&v);
            drop(v);
        }
    }
    // The native state (`free_obj` of the class: a closure's bound
    // variables, an `ArrayObject`'s storage).
    if let Some(state) = &internal {
        root_state(&**state, in_block);
    }
    drop((internal, stale));
}

/// The tail of `zend_objects_store_del`: the store slot of `handle` is
/// cleared and the handle goes on the free list (or waits behind
/// `anchor`, see [`ObjectStore::release_handle`]).
#[inline]
fn release_store_slot(handle: u32, anchor: Option<u32>) {
    // `try_with`: the store may already be gone during thread teardown.
    let _ = STORE.try_with(|s| {
        if let Ok(mut s) = s.try_borrow_mut() {
            let s = &mut *s;
            // (A handle past the end is an object's of a store emptied since,
            // by a request reset that an aborted shutdown left objects
            // behind for: none of this store's.)
            if anchor.is_none() && s.followers.is_empty() {
                // `ZEND_OBJECTS_STORE_ADD_TO_FREE_LIST`: the head of the
                // free list, threaded through the slot itself.
                s.push_free(handle);
            } else {
                s.release_later(handle, anchor);
            }
        }
    });
}

/// `ZEND_OBJECTS_STORE_ADD_TO_FREE_LIST` of a garbage object the cycle
/// collector has just emptied, which other garbage may still point at: its
/// handle goes on the free list now, in the collector's order, and its root
/// buffer entry with it; the block, freed when the last of those pointers
/// goes, then has no handle to give back (handle 0, as an unregistered
/// object's). An object with state kept under its handle (a lazy object's
/// stale slots) keeps it until it is freed.
pub(crate) fn gc_retire(o: &Obj) {
    let d = data(o);
    let handle = d.handle.get();
    let flags = d.flags.get();
    if handle == 0 || flags & oflags::STALE_PROPS != 0 {
        return;
    }
    leave_root_buffer(d);
    d.dynamic.gc_info.set(0);
    if flags & oflags::PROP_ORDER != 0 {
        // Its entry is under the handle the next object gets.
        d.flags.set(d.flags.get() & !oflags::PROP_ORDER);
        let _ = PROP_ORDERS.try_with(|m| m.borrow_mut().remove(&handle));
    }
    d.handle.set(0);
    release_store_slot(handle, None);
}

/// `object_properties_init`: the slots of a new object, copied from its
/// class's evaluated default properties (`ce->default_properties_table`).
#[inline]
#[must_use]
pub fn copy_slots(defaults: &[Value]) -> Vec<Value> {
    let mut slots = Vec::with_capacity(defaults.len());
    slots.extend_from_slice(defaults);
    slots
}

/// Allocates a handle and creates an object of `class` with the given slot
/// values (`zend_objects_new` + `zend_objects_store_put`): one allocation,
/// the slots moved in after the object's fixed part.
pub fn new_object(class: Rc<Class>, slots: Vec<Value>) -> Obj {
    create(class, Fill::Values(slots))
}

/// Creates an object that is NOT in the object store: handle 0, never
/// registered (`oflags::UNREGISTERED`), so handle numbering, `spl_object_id`
/// and the free lists never see it. C PHP's `Closure::call` fake closure
/// (`zend_closures.c`: an `emalloc`'d `zend_closure` with its `std`
/// `memset`-zeroed, `gc.refcount = 1`, `gc.u.type_info = GC_NULL`, never
/// given to `zend_objects_store_put`).
///
/// The slots move into a buffer of their own (the block has no inline
/// room); the object frees like any other (`ObjectBlock`'s drop glue,
/// [`free_object`]), whose store release returns handle 0 to nobody.
#[inline(never)]
pub fn new_unregistered_object(class: Rc<Class>, slots: Vec<Value>) -> Obj {
    let len = slots.len();
    let buf = if len == 0 {
        None
    } else {
        Some(NonNull::from(Box::leak(slots.into_boxed_slice())).cast::<Value>())
    };
    // SAFETY: `ObjectBlock` is `repr(C)` with its `ObjectData` first and
    // aligned like it; the closure initializes the whole block (the fixed
    // part; the slots, when any, live in the buffer `Slots` points at).
    unsafe {
        Obj::new_in_family_with::<ObjectBlock<0>, ObjectData>(|p| {
            let block = p.as_ptr();
            let inline = ptr::addr_of_mut!((*block).inline).cast::<Value>();
            let first = buf.unwrap_or_else(|| NonNull::new_unchecked(inline.cast::<Value>()));
            ptr::addr_of_mut!((*block).data).write(ObjectData {
                handle: Cell::new(0),
                flags: Cell::new(oflags::UNREGISTERED | oflags::NOT_COLLECTABLE),
                class,
                slots: Slots::new(first, len),
                dynamic: Dynamic::new(),
            });
        })
    }
}

/// [`new_object`] with the slots copied straight from `defaults`
/// (`object_properties_init` from `ce->default_properties_table`), with no
/// vector in between: `new` of a class whose defaults are evaluated.
pub fn new_object_from_defaults(class: Rc<Class>, defaults: &[Value]) -> Obj {
    new_object_from_defaults_fast(class, defaults, false)
}

/// [`new_object_from_defaults`] with a precomputed `all_plain` flag (true when
/// every default value is non-refcounted, skipping the per-slot clone loop).
pub fn new_object_from_defaults_fast(class: Rc<Class>, defaults: &[Value], all_plain: bool) -> Obj {
    // The exact size classes of `create`, each with its own function.
    macro_rules! exact {
        ($new:ident: $($n:literal)*) => {
            match defaults.len() {
                $($n => {
                    if let Ok(d) = <&[Value; $n]>::try_from(defaults) {
                        return $new::<$n>(class, d);
                    }
                })*
                _ => {}
            }
        };
    }
    if all_plain {
        exact!(new_defaults_plain: 0 1 2 3 4 5 6 7 8);
    } else {
        // (`Class::sync_defaults_raw` never says `all_plain` of such a
        // class: the plain `new` does not pay for this test.)
        if php_runtime::hint::unexpected(class.flags & cflags::NATIVE_STATE != 0) {
            return new_with_state_room(class, defaults);
        }
        exact!(new_defaults: 0 1 2 3 4 5 6 7 8);
    }
    create(class, Fill::Defaults(defaults))
}

/// [`new_object_from_defaults`] of a class whose instances carry boxed
/// internal state (`cflags::NATIVE_STATE`): in a block with room for the
/// state's cell after the slots ([`oflags::TAIL_ROOM`]), so the state
/// costs no entry in the side table ([`EXTRAS`]). With more slots than
/// the size classes here hold, a plain block: the state goes to the table.
#[inline(never)]
fn new_with_state_room(class: Rc<Class>, defaults: &[Value]) -> Obj {
    match defaults.len() + TAIL_SLOTS {
        2 => new_tail_block::<2>(class, defaults),
        3 => new_tail_block::<3>(class, defaults),
        4 => new_tail_block::<4>(class, defaults),
        5 => new_tail_block::<5>(class, defaults),
        6 => new_tail_block::<6>(class, defaults),
        7 => new_tail_block::<7>(class, defaults),
        8 => new_tail_block::<8>(class, defaults),
        9..=10 => new_tail_block::<10>(class, defaults),
        11..=12 => new_tail_block::<12>(class, defaults),
        13..=16 => new_tail_block::<16>(class, defaults),
        _ => create(class, Fill::Defaults(defaults)),
    }
}

/// [`new_defaults`] in a block of `N` slots' room for fewer slots: the
/// [`TAIL_SLOTS`] after them are the state cell's
/// ([`ObjectData::state_cell_or_init`] writes it).
#[inline(never)]
fn new_tail_block<const N: usize>(class: Rc<Class>, defaults: &[Value]) -> Obj {
    let len = defaults.len();
    assert!(len + TAIL_SLOTS <= N);
    STORE.with(|s| {
        let mut s = s.borrow_mut();
        let handle = s.take_handle();
        // SAFETY: as in `new_defaults` (`TailBlock` is laid out as
        // `ObjectBlock`), for the first `len` inline slots (which fit,
        // asserted above); the room after them stays uninitialized until
        // the cell is written.
        let o = unsafe {
            Obj::new_in_family_with::<TailBlock<N>, ObjectData>(|p| {
                let block = p.as_ptr();
                let inline = ptr::addr_of_mut!((*block).inline).cast::<Value>();
                ptr::copy_nonoverlapping(defaults.as_ptr(), inline, len);
                for (k, v) in defaults.iter().enumerate() {
                    if !owns_nothing(v) {
                        inline.add(k).write(v.clone());
                    }
                }
                ptr::addr_of_mut!((*block).data).write(ObjectData {
                    handle: Cell::new(handle),
                    flags: Cell::new(oflags::TAIL_ROOM),
                    class,
                    slots: Slots::new(NonNull::new_unchecked(inline), len),
                    dynamic: Dynamic::new(),
                });
            })
        };
        s.put(handle, &o);
        o
    })
}

/// [`new_with_state_room`] of an object whose boxed state and whose name
/// properties are known as it is made (a reflection object:
/// `reflection_instantiate()`, the `intern` pointer and
/// `ZVAL_STR_COPY(reflection_prop_name(object), ...)` in one go): the
/// state goes straight into the block's cell and each `(slot, string)` of
/// `names` over the default of its slot, with no borrow of the slots and no
/// second look at the block. With more slots than the size classes
/// hold, a plain block, the state in the side table and the names set
/// after, as [`set_internal`] and a write of the slots do.
pub(crate) fn new_with_state(
    class: Rc<Class>,
    defaults: &[Value],
    state: Box<dyn Any>,
    names: [Option<(u32, &ZStr)>; 2],
) -> Obj {
    match defaults.len() + TAIL_SLOTS {
        2 => new_tail_block_with::<2>(class, defaults, state, names),
        3 => new_tail_block_with::<3>(class, defaults, state, names),
        4 => new_tail_block_with::<4>(class, defaults, state, names),
        5 => new_tail_block_with::<5>(class, defaults, state, names),
        6 => new_tail_block_with::<6>(class, defaults, state, names),
        7 => new_tail_block_with::<7>(class, defaults, state, names),
        8 => new_tail_block_with::<8>(class, defaults, state, names),
        9..=10 => new_tail_block_with::<10>(class, defaults, state, names),
        11..=12 => new_tail_block_with::<12>(class, defaults, state, names),
        13..=16 => new_tail_block_with::<16>(class, defaults, state, names),
        _ => {
            let o = create(class, Fill::Defaults(defaults));
            let d = data(&o);
            if let Ok(mut slots) = d.slots.try_borrow_mut() {
                for (i, n) in names.into_iter().flatten() {
                    if let Some(s) = slots.get_mut(i as usize) {
                        *s = Value::Str(n.clone());
                    }
                }
            }
            *d.state_cell_or_init().borrow_mut() = Some(state);
            o
        }
    }
}

/// [`new_tail_block`] with the state's cell written ([`oflags::TAIL_STATE`])
/// and the slots of `names` set.
#[inline(never)]
fn new_tail_block_with<const N: usize>(
    class: Rc<Class>,
    defaults: &[Value],
    state: Box<dyn Any>,
    names: [Option<(u32, &ZStr)>; 2],
) -> Obj {
    let len = defaults.len();
    assert!(len + TAIL_SLOTS <= N);
    STORE.with(|s| {
        let mut s = s.borrow_mut();
        let handle = s.take_handle();
        // SAFETY: as in `new_tail_block`; a slot of `names` is one of the
        // `len` just initialized (checked), whose default is dropped as the
        // string takes its place; the cell is written in the room after the
        // slots (`ObjectData::tail_cell`) before `TAIL_STATE` says so.
        let o = unsafe {
            Obj::new_in_family_with::<TailBlock<N>, ObjectData>(|p| {
                let block = p.as_ptr();
                let inline = ptr::addr_of_mut!((*block).inline).cast::<Value>();
                ptr::copy_nonoverlapping(defaults.as_ptr(), inline, len);
                for (k, v) in defaults.iter().enumerate() {
                    if !owns_nothing(v) {
                        inline.add(k).write(v.clone());
                    }
                }
                for (i, n) in names.into_iter().flatten() {
                    if (i as usize) < len {
                        drop(inline.add(i as usize).replace(Value::Str(n.clone())));
                    }
                }
                inline
                    .add(len)
                    .cast::<StateCell>()
                    .write(RefCell::new(Some(state)));
                ptr::addr_of_mut!((*block).data).write(ObjectData {
                    handle: Cell::new(handle),
                    flags: Cell::new(oflags::TAIL_ROOM | oflags::TAIL_STATE),
                    class,
                    slots: Slots::new(NonNull::new_unchecked(inline), len),
                    dynamic: Dynamic::new(),
                });
            })
        };
        s.put(handle, &o);
        o
    })
}

/// Fast path of [`new_defaults`] when every default property is non-refcounted
/// (`null`, `int`, `float`, `bool`, `undef`, interned/inline string): a single
/// bitwise copy of `N` slots with no per-slot loop.
#[inline(never)]
fn new_defaults_plain<const N: usize>(class: Rc<Class>, defaults: &[Value; N]) -> Obj {
    STORE.with(|s| {
        let mut s = s.borrow_mut();
        let handle = s.take_handle();
        // SAFETY: `ObjectBlock<N>` is `repr(C)` with `ObjectData` first; every
        // element of `defaults` is non-refcounted so bitwise copy is complete.
        let o = unsafe {
            Obj::new_in_family_with::<ObjectBlock<N>, ObjectData>(|p| {
                let block = p.as_ptr();
                let inline = ptr::addr_of_mut!((*block).inline).cast::<Value>();
                if N > 0 {
                    ptr::copy_nonoverlapping(defaults.as_ptr(), inline, N);
                }
                ptr::addr_of_mut!((*block).data).write(ObjectData {
                    handle: Cell::new(handle),
                    flags: Cell::new(0),
                    class,
                    slots: Slots::new(NonNull::new_unchecked(inline), N),
                    dynamic: Dynamic::new(),
                });
            })
        };
        s.put(handle, &o);
        o
    })
}

/// [`new_block`] for the commonest `new`: an object whose `N` slots are
/// copies of its class's default properties (`zend_objects_new` +
/// `object_properties_init`), `N` an exact size class of [`create`].
/// Straight-line: the block is allocated, the defaults are copied in one
/// move of a size the compiler knows (a default that owns something is
/// then replaced by a real clone, as in [`Fill::write`]), the fixed part
/// is written and the handle's store slot filled. (`new_block` hands the
/// class, the fill and the buffer around as closure captures: 172
/// instructions for an object of one slot, a `memcpy` call for its 16
/// bytes among them.)
#[inline(never)]
fn new_defaults<const N: usize>(class: Rc<Class>, defaults: &[Value; N]) -> Obj {
    STORE.with(|s| {
        let mut s = s.borrow_mut();
        let handle = s.take_handle();
        // SAFETY: as in `new_block`: `ObjectBlock` is `repr(C)` with its
        // `ObjectData` first and aligned like it, and the closure
        // initializes the whole block (all `N` inline slots: bitwise
        // copies of the defaults, complete for those that own nothing;
        // the others are overwritten with clones before anything reads
        // them, the copies never dropped).
        let o = unsafe {
            Obj::new_in_family_with::<ObjectBlock<N>, ObjectData>(|p| {
                let block = p.as_ptr();
                let inline = ptr::addr_of_mut!((*block).inline).cast::<Value>();
                ptr::copy_nonoverlapping(defaults.as_ptr(), inline, N);
                for (k, v) in defaults.iter().enumerate() {
                    if !owns_nothing(v) {
                        inline.add(k).write(v.clone());
                    }
                }
                ptr::addr_of_mut!((*block).data).write(ObjectData {
                    handle: Cell::new(handle),
                    flags: Cell::new(0),
                    class,
                    slots: Slots::new(NonNull::new_unchecked(inline), N),
                    dynamic: Dynamic::new(),
                });
            })
        };
        s.put(handle, &o);
        o
    })
}

/// Where the slot values of a new object come from.
enum Fill<'a> {
    /// Moved out of a vector.
    Values(Vec<Value>),
    /// Copies of the class's default properties.
    Defaults(&'a [Value]),
}

impl Fill<'_> {
    fn len(&self) -> usize {
        match self {
            Fill::Values(values) => values.len(),
            Fill::Defaults(values) => values.len(),
        }
    }

    /// Writes the values into `dst`, which has room for exactly
    /// [`Fill::len`] of them. Inlined into each [`new_block`], where the
    /// length is known to fit `N`: the out-of-line call cost more than
    /// copying the one or two slots of a small object.
    ///
    /// Both sources are copied bitwise in one block move (php-src's
    /// `object_properties_init` loop of `ZVAL_COPY_VALUE_PROP`); a copied
    /// default that owns something (a string, an array, ...) is then
    /// overwritten with a real clone (`ZVAL_COPY_OR_DUP_PROP`'s refcount
    /// increment). Should a clone panic, `dst` keeps bitwise copies, which
    /// are never dropped (`MaybeUninit`).
    #[inline(always)]
    #[allow(clippy::inline_always)] // once per `new`, see above
    fn write(self, dst: &mut [MaybeUninit<Value>]) {
        debug_assert_eq!(dst.len(), self.len());
        let len = dst.len().min(self.len());
        let out = dst.as_mut_ptr().cast::<Value>();
        match self {
            Fill::Values(mut values) => {
                // SAFETY: `values` holds `len` initialized values and
                // `dst` room for them (separate allocations); the values
                // move into `dst`: the vector forgets them (`set_len(0)`)
                // before it is dropped.
                unsafe {
                    ptr::copy_nonoverlapping(values.as_ptr(), out, len);
                    values.set_len(0);
                }
            }
            Fill::Defaults(values) => {
                // SAFETY: as above; the copies of the values that own
                // nothing are complete, the others are replaced below
                // before anything reads them.
                unsafe { ptr::copy_nonoverlapping(values.as_ptr(), out, len) };
                for (d, v) in dst.iter_mut().zip(values) {
                    if !owns_nothing(v) {
                        // No drop of the bitwise copy: `MaybeUninit`.
                        *d = MaybeUninit::new(v.clone());
                    }
                }
            }
        }
    }

    /// The values in a buffer of their own.
    fn into_boxed(self) -> Box<[Value]> {
        match self {
            Fill::Values(values) => values.into_boxed_slice(),
            Fill::Defaults(values) => values.into(),
        }
    }
}

/// Creates the object in the smallest block that holds its slots (the size
/// classes waste at most a fifth of the room above eight slots).
#[inline]
fn create(class: Rc<Class>, fill: Fill<'_>) -> Obj {
    match fill.len() {
        1 => new_block::<1>(class, fill),
        2 => new_block::<2>(class, fill),
        3 => new_block::<3>(class, fill),
        4 => new_block::<4>(class, fill),
        5 => new_block::<5>(class, fill),
        6 => new_block::<6>(class, fill),
        7 => new_block::<7>(class, fill),
        8 => new_block::<8>(class, fill),
        9..=10 => new_block::<10>(class, fill),
        11..=12 => new_block::<12>(class, fill),
        13..=16 => new_block::<16>(class, fill),
        17..=20 => new_block::<20>(class, fill),
        21..=24 => new_block::<24>(class, fill),
        25..=32 => new_block::<32>(class, fill),
        33..=40 => new_block::<40>(class, fill),
        41..=48 => new_block::<48>(class, fill),
        49..=MAX_INLINE => new_block::<MAX_INLINE>(class, fill),
        // No slots, or more than fit inline (a buffer of their own).
        _ => new_block::<0>(class, fill),
    }
}

/// [`create`] in a block with room for `N` slots (`zend_objects_new` plus
/// `object_properties_init`): the block is allocated first and built in
/// place, the values written straight into its inline slots, so nothing is
/// assembled on the stack and copied into the heap.
#[inline(never)]
fn new_block<const N: usize>(class: Rc<Class>, fill: Fill<'_>) -> Obj {
    let len = fill.len();
    let (buf, fill) = if len <= N {
        (None, Some(fill))
    } else {
        let slots = NonNull::from(Box::leak(fill.into_boxed()));
        (Some(slots.cast::<Value>()), None)
    };
    STORE.with(|s| {
        let mut s = s.borrow_mut();
        let handle = s.take_handle();
        // SAFETY: `ObjectBlock` is `repr(C)` with its `ObjectData` first,
        // and aligned like it (the inline slots are 8-aligned values). The
        // closure initializes the whole block: the first `len` inline
        // slots (the rest stay `MaybeUninit`) and the fixed part.
        let o = unsafe {
            Obj::new_in_family_with::<ObjectBlock<N>, ObjectData>(|p| {
                let block = p.as_ptr();
                // `UnsafeCell` and arrays are laid out as their contents;
                // `p` reaches the whole allocation, so the slot pointer
                // keeps that provenance (see `Slots::first`).
                let inline = ptr::addr_of_mut!((*block).inline).cast::<MaybeUninit<Value>>();
                let first = match (buf, fill) {
                    (Some(buf), _) => buf,
                    (None, fill) => {
                        if let Some(fill) = fill {
                            fill.write(std::slice::from_raw_parts_mut(inline, len));
                        }
                        NonNull::new_unchecked(inline.cast::<Value>())
                    }
                };
                ptr::addr_of_mut!((*block).data).write(ObjectData {
                    handle: Cell::new(handle),
                    flags: Cell::new(0),
                    class,
                    slots: Slots::new(first, len),
                    dynamic: Dynamic::new(),
                });
            })
        };
        s.put(handle, &o);
        o
    })
}

/// Frees an object that `new` rejected after creating it (its
/// `get_constructor` threw: `new Generator`, `new Closure`). No destructor
/// runs for it (`zend_generator_dtor_storage` has no frame to close) and
/// its handle returns to the free list at once, as the `OBJ_RELEASE` of the
/// rejected object does in php-src.
pub(crate) fn discard_rejected(o: Obj) {
    let d = data(&o);
    d.flags.set(d.flags.get() | oflags::DESTRUCTED);
    drop(o);
}

/// An object handle taken from the store with no object behind it.
///
/// Zend's `zend_object_iterator` is itself an object: `zend_iterator_init`
/// takes a handle from the object store for every `get_iterator` iterator
/// (`foreach` over an `Iterator`, an `IteratorAggregate`, a generator or an
/// internal class), and `FE_FREE` returns it after the iterated object has
/// been released. The guard reproduces that numbering: the handle goes
/// back on the free list when it drops.
pub struct HandleGuard(u32);

impl HandleGuard {
    /// Takes the next free handle (`zend_objects_store_put`).
    #[must_use]
    pub fn reserve() -> Self {
        STORE.with(|s| {
            let handle = s.borrow_mut().take_handle();
            HandleGuard(handle)
        })
    }

    /// The reserved handle number.
    #[must_use]
    pub fn handle(&self) -> u32 {
        self.0
    }
}

impl Drop for HandleGuard {
    fn drop(&mut self) {
        let handle = self.0;
        // `try_with`: the store may already be gone during thread teardown.
        let _ = STORE.try_with(|s| {
            if let Ok(mut s) = s.try_borrow_mut() {
                s.push_free(handle);
            }
        });
    }
}

impl fmt::Debug for HandleGuard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "HandleGuard(#{})", self.0)
    }
}

/// Returns our object data for an `Obj` (`Z_OBJ_P`: a type check and an
/// offset into the one allocation).
///
/// Inlined everywhere: it is a type compare and an offset, and the
/// property handlers called it out of line (a call, and spills of the
/// operands around it, on every `$obj->p = v`).
///
/// # Panics
/// Panics if the object was not created by this VM.
#[inline(always)]
#[allow(clippy::inline_always)]
pub fn data(o: &Obj) -> &ObjectData {
    // aarch64 builds the 128-bit `TypeId` constant in registers (eight
    // instructions): there it is read from memory. x86-64 compares the
    // header with the constant in place (one SSE compare against the
    // constant pool), which the `OnceLock` read only lengthens (four more
    // instructions on every property access: `suite:props` +8%).
    #[cfg(target_arch = "aarch64")]
    if let Some(t) = object_data_type_id() {
        if o.header_type_id() == t {
            // SAFETY: tested just above.
            return unsafe { o.downcast_ref_unchecked::<ObjectData>() };
        }
    }
    #[cfg(not(target_arch = "aarch64"))]
    if let Some(d) = o.downcast_ref::<ObjectData>() {
        return d;
    }
    data_slow(o)
}

/// [`data`] without the test that the object is this VM's: the executor's
/// fast paths, where every object is (the test is [`data`]'s guard against
/// another kind of object reaching VM code, which would panic there).
///
/// # Safety
/// `o` was created by this VM.
#[inline(always)]
#[must_use]
pub unsafe fn data_unchecked(o: &Obj) -> &ObjectData {
    debug_assert!(o.downcast_ref::<ObjectData>().is_some());
    // SAFETY: the caller's.
    unsafe { o.downcast_ref_unchecked::<ObjectData>() }
}

/// `TypeId::of::<ObjectData>()` read from memory, for [`data`]'s test: two
/// loads (after the test that the cell is set) where the constant takes
/// eight instructions to build (see [`Obj::header_type_id`]); `None`
/// until the first [`data_slow`] sets it.
///
/// A `OnceLock`, read with `get` (no initialization path inline in each of
/// `data`'s many callers), because a `static` initialized by
/// `TypeId::of` needs Rust 1.91 (`const` `TypeId::of`; the workspace's
/// MSRV is 1.88). With 1.91 this body becomes
/// `Some(unsafe { std::ptr::read_volatile(&raw const OBJECT_DATA) })` over
/// `static OBJECT_DATA: TypeId = TypeId::of::<ObjectData>();` (volatile,
/// so that the compiler does not fold the static back into the constant):
/// measured -1.1% on the MW Api ruler and -0.9% on the Laravel unit
/// tests, about twice what this form gives.
#[cfg(target_arch = "aarch64")]
#[inline(always)]
#[allow(clippy::inline_always)]
fn object_data_type_id() -> Option<TypeId> {
    OBJECT_DATA_TYPE.get().copied()
}

/// The cell behind [`object_data_type_id`].
static OBJECT_DATA_TYPE: std::sync::OnceLock<TypeId> = std::sync::OnceLock::new();

/// [`data`] of an object whose header records another type.
#[cold]
#[inline(never)]
fn data_slow(o: &Obj) -> &ObjectData {
    OBJECT_DATA_TYPE.get_or_init(TypeId::of::<ObjectData>);
    match o.downcast_ref::<ObjectData>() {
        Some(d) => d,
        None => not_a_vm_object(),
    }
}

/// [`data`] of an object this VM did not create.
#[cold]
#[inline(never)]
fn not_a_vm_object() -> ! {
    panic!("phprust object")
}

/// Returns the class of an object.
pub fn class_of(o: &Obj) -> &Rc<Class> {
    &data(o).class
}

/// Whether destructors (or closes, [`queue_close`]) are pending.
pub fn has_pending_destructors() -> bool {
    HAS_PENDING.with(Cell::get)
}

/// The handle of the object queued last for its destructor.
#[cold]
#[inline(never)]
fn last_pending_handle() -> Option<u32> {
    PENDING
        .try_with(|p| {
            p.try_borrow().ok().and_then(|p| {
                p.iter().rev().find_map(|d| match d {
                    Due::Destructor(o) => Some(o.handle()),
                    Due::Close(_) => None,
                })
            })
        })
        .ok()
        .flatten()
}

/// Puts the handles deferred behind `handle` (see `ObjectStore::followers`)
/// on the free list: called once the destructor of the object `handle`
/// ran and the object survived it.
pub fn release_deferred_handles(handle: u32) {
    let _ = STORE.try_with(|s| {
        if let Ok(mut s) = s.try_borrow_mut() {
            // Nearly always empty: no lookup (a hash of the handle a
            // destructor) for nothing.
            if s.followers.is_empty() {
                return;
            }
            if let Some(w) = s.followers.remove(&(handle as usize)) {
                for h in w {
                    s.push_free(h);
                }
            }
        }
    });
}

/// Takes the destructors and closes that must run now.
pub(crate) fn take_pending_destructors() -> Vec<Due> {
    HAS_PENDING.with(|h| h.set(false));
    PENDING.with(|p| std::mem::take(&mut *p.borrow_mut()))
}

/// Gives the emptied buffer of [`take_pending_destructors`] back to the
/// queue when nothing was queued meanwhile, so that the next destructor
/// queued does not allocate a new one (an allocation and its growth per
/// destructor when objects are freed one at a time).
pub(crate) fn return_pending_buffer(buf: Vec<Due>) {
    if !buf.is_empty() || buf.capacity() == 0 || buf.capacity() > 256 {
        return;
    }
    let _ = PENDING.try_with(|p| {
        if let Ok(mut p) = p.try_borrow_mut() {
            if p.is_empty() && p.capacity() == 0 {
                *p = buf;
            }
        }
    });
}

/// After a fatal error: the objects of `due` go without their destructors
/// (`zend_objects_store_mark_destructed()`), the closes wait for the end of
/// the request (`zend_close_rsrc_list()`).
pub(crate) fn requeue_closes(due: impl Iterator<Item = Due>) {
    for d in due {
        if let Due::Close(close) = d {
            queue_close(close);
        }
    }
}

/// [`requeue_closes`] of what is queued.
pub fn discard_pending_destructors() {
    requeue_closes(take_pending_destructors().into_iter());
}

/// Marks `o` weakly referenced ([`oflags::WEAKLY_REF`]).
pub(crate) fn mark_weakly_referenced(o: &Obj) {
    let d = data(o);
    d.flags.set(d.flags.get() | oflags::WEAKLY_REF);
}

/// Enables or disables destructor scheduling (disabled after fatal errors).
pub fn set_destructors_enabled(on: bool) {
    DESTRUCTORS_ENABLED.with(|c| c.set(on));
}

/// Whether destructors are enabled.
pub fn destructors_enabled() -> bool {
    DESTRUCTORS_ENABLED.with(Cell::get)
}

/// All live objects in handle order (`gc_collect_cycles()`'s scan of the
/// object store), as further handles of them.
pub fn live_objects() -> Vec<Obj> {
    STORE.with(|s| {
        let s = s.borrow();
        if s.objects.is_empty() {
            return Vec::new();
        }
        s.objects.iter().filter_map(StoreSlot::upgrade).collect()
    })
}

/// The number of handle slots in the store (`objects->top - 1`).
pub fn store_len() -> usize {
    STORE.with(|s| s.borrow().objects.len())
}

/// The live object in store slot `i` (handle `i + 1`), if any, as the
/// `Obj` every other holder has (same identity and refcount).
pub fn live_obj_at(i: usize) -> Option<Obj> {
    STORE.with(|s| s.borrow().objects.get(i).and_then(StoreSlot::upgrade))
}

/// Suspends (`true`) or restores handle reuse
/// (`EG_FLAGS_OBJECT_STORE_NO_REUSE`, set by
/// `zend_objects_store_call_destructors`).
pub fn set_handle_no_reuse(on: bool) {
    STORE.with(|s| s.borrow_mut().no_reuse = on);
}

/// `rebuild_object_properties`: `d` now has a materialized property table
/// (`zobj->properties`). A declared slot that is undefined at that point
/// sets `HASH_FLAG_HAS_EMPTY_IND` on it.
#[inline]
/// `zend_objects_clone_members`' copy of `zobj->properties` for a clone
/// made by another handler (an internal class's): a table of its own when
/// there is anything to copy (each value copied, a reference only the
/// table held copied as its value), else none.
#[must_use]
pub fn dup_dynamic(src: Option<&ZArray>) -> Option<ZArray> {
    src.filter(|t| !t.is_empty())
        .map(|t| ZArray::from_table((**t).clone()))
}

/// `zend_objects_clone_members`' `zobj->properties` for `clone` of `d`: a
/// class without declared properties or `__clone()`, with the standard
/// handlers, shares the table (the "fast copy", `GC_ADDREF`); any other
/// gets a copy ([`dup_dynamic`]).
#[must_use]
pub fn clone_dynamic(d: &ObjectData) -> Option<ZArray> {
    let src = d.dynamic.borrow();
    let cls = &d.class;
    if cls.props.is_empty()
        && cls.magic.clone.is_none()
        && cls.hooks.is_none()
        && !d.has_side_state()
    {
        return src.clone();
    }
    dup_dynamic(src.as_ref())
}

/// `(array)` of an object with the standard handlers whose class declares no
/// property and which has dynamic ones: their table, shared
/// ([`shared_property_table`]). `None` for any other object.
#[must_use]
pub(crate) fn own_property_table(o: &Obj) -> Option<ZArray> {
    let d = data(o);
    let plain = d.class.props.is_empty()
        && d.class.hooks.is_none()
        && d.flags.get()
            & (oflags::PROP_ORDER
                | oflags::STALE_PROPS
                | oflags::INLINE_NATIVE
                | oflags::EXTRA
                | oflags::TAIL_STATE)
            == 0
        && d.not_lazy();
    if plain {
        shared_property_table(d, false)
    } else {
        None
    }
}

/// `zend_proptable_to_symtable(zobj->properties, false)` for an object of a
/// class that declares no property, with the standard handlers: the
/// object's own table, shared (`GC_ADDREF`), created empty first when the
/// object has none and `create` is set (`rebuild_object_properties`, as
/// `get_properties` does). `None` when the object has no table and
/// `create` is not set, when a key is a numeric string (the conversion
/// builds a new array), or while the table is borrowed.
#[must_use]
pub fn shared_property_table(d: &ObjectData, create: bool) -> Option<ZArray> {
    let mut t = d.dynamic.try_borrow_mut().ok()?;
    if t.is_none() {
        if !create {
            return None;
        }
        *t = Some(ZArray::init());
    }
    let t = t.as_ref()?;
    t.has_string_keys_only(true).then(|| t.clone())
}

/// `ZEND_FE_RESET_R`/`_RW` on a plain object: a properties table shared
/// with an array (`get_object_vars()`, `(array)`, a lazy object's
/// snapshot) is separated first (`GC_REFCOUNT(properties) > 1`:
/// `zend_array_dup`), so the loop walks the object's own.
pub fn separate_dynamic(d: &ObjectData) {
    if let Ok(mut t) = d.dynamic.try_borrow_mut() {
        if let Some(t) = t.as_mut() {
            if t.refcount() > 1 {
                t.make_mut();
            }
        }
    }
}

pub fn note_property_table(d: &ObjectData) {
    if d.flags.get() & oflags::PROPS_TABLE == 0 {
        build_property_table(d);
    }
}

/// [`note_property_table`] for an object with dynamic properties, whose
/// creation materialized the table (`zend_std_write_property` calls
/// `rebuild_object_properties`). The slots' state at the creation is not
/// recorded; the current one stands in for it.
pub fn note_dynamic_property_table(d: &ObjectData) {
    if d.flags.get() & oflags::PROPS_TABLE == 0 && d.dynamic.try_borrow().is_ok_and(|t| t.is_some())
    {
        build_property_table(d);
    }
}

#[cold]
#[inline(never)]
fn build_property_table(d: &ObjectData) {
    let mut f = d.flags.get() | oflags::PROPS_TABLE;
    let holes = d.slots.try_borrow().is_ok_and(|slots| {
        d.class
            .props
            .iter()
            .filter(|p| !p.is_virtual())
            .any(|p| slots.get(p.slot as usize).is_none_or(Value::is_undef))
    });
    if holes {
        f |= oflags::EMPTY_IND;
    }
    d.flags.set(f);
}

/// `zend_std_unset_property` on a defined declared slot of `d`: the slot is
/// `IS_UNDEF` already, but `HASH_FLAG_HAS_EMPTY_IND` is only set on the
/// property table after the old value was released. Destructors that
/// release runs synchronously (`zval_ptr_dtor`) therefore still see the
/// table's old element count (`zend_array_count`), e.g. in `var_dump`.
///
/// Returns whether that window applies (a property table exists and has
/// no empty indirect slot yet); the caller then runs the destructors and
/// calls [`end_stale_count`].
#[must_use]
pub fn begin_stale_count(d: &ObjectData) -> bool {
    let f = d.flags.get();
    if f & (oflags::PROPS_TABLE | oflags::EMPTY_IND) != oflags::PROPS_TABLE {
        return false;
    }
    STALE_COUNTS.with(|s| s.borrow_mut().push(d.handle.get()));
    true
}

/// Ends the window opened by [`begin_stale_count`]: the table is flagged
/// `HASH_FLAG_HAS_EMPTY_IND`, so counts are exact from now on.
pub fn end_stale_count(d: &ObjectData) {
    let _ = STALE_COUNTS.try_with(|s| {
        if let Ok(mut s) = s.try_borrow_mut() {
            if let Some(p) = s.iter().rposition(|&h| h == d.handle.get()) {
                s.remove(p);
            }
        }
    });
    d.flags.set(d.flags.get() | oflags::EMPTY_IND);
}

/// Unset declared properties `zend_array_count` still counts for the
/// object `handle` (see [`begin_stale_count`]).
#[must_use]
pub fn stale_count(handle: u32) -> usize {
    STALE_COUNTS.with(|s| {
        let s = s.borrow();
        if s.is_empty() {
            0
        } else {
            s.iter().filter(|&&h| h == handle).count()
        }
    })
}

/// `HASH_FLAG_HAS_EMPTY_IND` after a declared slot was unset with no
/// destructor in between (the table's count is recalculated from now on).
pub fn note_declared_unset(d: &ObjectData) {
    let f = d.flags.get();
    if f & oflags::PROPS_TABLE != 0 {
        d.flags.set(f | oflags::EMPTY_IND);
    }
}

/// The handle number the next object will get (`spl_object_id` tests).
pub fn next_handle() -> u32 {
    STORE.with(|s| s.borrow().next_handle())
}

/// Creates a zero-slot object of `class` with native state `state` stored
/// inline in the object's single allocation (`zend_object_alloc(sizeof(custom_obj), ce)`).
///
/// Pass `has_gc = false` when `T` holds no PHP values/handles (like C PHP's
/// `handlers.get_gc == NULL`, e.g., `DateTimeZone`, `IntlTimeZone`).
#[must_use]
pub fn new_native_object<T: 'static>(class: Rc<Class>, state: T, has_gc: bool) -> Obj {
    debug_assert!(class.props.is_empty());
    let flags = oflags::INLINE_NATIVE | if has_gc { 0 } else { oflags::NATIVE_NO_GC };
    // The handle under a borrow of its own, the object registered under
    // another: a borrow held across the allocation takes the state into
    // its closure by value, two more copies of it on the way to the block
    // (nothing between the two reaches the store: the allocation ran
    // inside the borrow before).
    // The state is not dropped on the way to its block (only a panic of
    // the store's borrow or of the allocator could ask for that, and both
    // end the process): with nothing to release on an unwind, it is copied
    // once, into the block, instead of twice more onto the stack.
    let state = std::mem::ManuallyDrop::new(state);
    let handle = STORE.with(|s| s.borrow_mut().take_handle());
    let ops_ptr = ptr::from_ref(&NativeBlock::<T>::OPS)
        .cast::<Value>()
        .cast_mut();
    // SAFETY: `NativeBlock<T>` is `repr(C)` starting with `ObjectData`,
    // `ops_ptr` is non-null and 8-aligned (`InlineNativeOps` is align(8)),
    // and the closure initializes every field of `NativeBlock<T>`.
    let o = unsafe {
        Obj::new_in_family_with::<NativeBlock<T>, ObjectData>(|p| {
            let block = p.as_ptr();
            ptr::addr_of_mut!((*block).data).write(ObjectData {
                handle: Cell::new(handle),
                flags: Cell::new(flags),
                class,
                slots: Slots::new(NonNull::new_unchecked(ops_ptr), 0),
                dynamic: Dynamic::new(),
            });
            ptr::addr_of_mut!((*block).state).write(RefCell::new(Some(
                std::mem::ManuallyDrop::into_inner(state),
            )));
        })
    };
    STORE.with(|s| s.borrow_mut().put(handle, &o));
    o
}

/// [`new_native_object`] of a state that `state` puts together of values
/// at hand, right in its place in the block: it is copied from nowhere, and
/// the store is borrowed once. (`state` runs with the store borrowed: it
/// makes and releases no object.)
#[inline(always)]
#[allow(clippy::inline_always)] // one user, `Vm::zend_new_closure`: a call would pass the state through memory
pub(crate) fn new_native_object_from<T: 'static>(
    class: Rc<Class>,
    has_gc: bool,
    state: impl FnOnce() -> T,
) -> Obj {
    debug_assert!(class.props.is_empty());
    let flags = oflags::INLINE_NATIVE | if has_gc { 0 } else { oflags::NATIVE_NO_GC };
    STORE.with(|s| {
        let mut s = s.borrow_mut();
        let handle = s.take_handle();
        let ops_ptr = ptr::from_ref(&NativeBlock::<T>::OPS)
            .cast::<Value>()
            .cast_mut();
        // SAFETY: as in `new_native_object`.
        let o = unsafe {
            Obj::new_in_family_with::<NativeBlock<T>, ObjectData>(|p| {
                let block = p.as_ptr();
                ptr::addr_of_mut!((*block).state).write(RefCell::new(Some(state())));
                ptr::addr_of_mut!((*block).data).write(ObjectData {
                    handle: Cell::new(handle),
                    flags: Cell::new(flags),
                    class,
                    slots: Slots::new(NonNull::new_unchecked(ops_ptr), 0),
                    dynamic: Dynamic::new(),
                });
            })
        };
        s.put(handle, &o);
        o
    })
}

/// Like [`new_native_object`], for an unregistered object (handle 0,
/// [`oflags::UNREGISTERED`]): C PHP's `Closure::call` temporary closure.
#[must_use]
pub fn new_unregistered_native_object<T: 'static>(class: Rc<Class>, state: T, has_gc: bool) -> Obj {
    debug_assert!(class.props.is_empty());
    let flags = oflags::UNREGISTERED
        | oflags::NOT_COLLECTABLE
        | oflags::INLINE_NATIVE
        | if has_gc { 0 } else { oflags::NATIVE_NO_GC };
    let ops_ptr = ptr::from_ref(&NativeBlock::<T>::OPS)
        .cast::<Value>()
        .cast_mut();
    // SAFETY: `NativeBlock<T>` is `repr(C)` starting with `ObjectData`,
    // `ops_ptr` is non-null and 8-aligned (`InlineNativeOps` is align(8)),
    // and the closure initializes every field of `NativeBlock<T>`.
    unsafe {
        Obj::new_in_family_with::<NativeBlock<T>, ObjectData>(|p| {
            let block = p.as_ptr();
            ptr::addr_of_mut!((*block).data).write(ObjectData {
                handle: Cell::new(0),
                flags: Cell::new(flags),
                class,
                slots: Slots::new(NonNull::new_unchecked(ops_ptr), 0),
                dynamic: Dynamic::new(),
            });
            ptr::addr_of_mut!((*block).state).write(RefCell::new(Some(state)));
        })
    }
}

/// [`internal_ref`] of an object whose [`data`] the caller holds, read
/// without writing the state's borrow flag: `None` if absent, of another
/// type, or currently mutably borrowed.
///
/// # Safety
/// No mutable borrow of the object's state may start while the returned
/// reference is in use (as [`RefCell::try_borrow_unguarded`]).
#[inline(always)]
#[allow(clippy::inline_always)] // a flag test and a load, on the closure call's fast path
pub(crate) unsafe fn internal_ref_unguarded<T: 'static>(d: &ObjectData) -> Option<&T> {
    if d.flags.get() & oflags::INLINE_NATIVE != 0 {
        // SAFETY: `oflags::INLINE_NATIVE` guarantees `slots.first` holds
        // `InlineNativeOps`, and `d` is the first field of `NativeBlock<T>`
        // when `type_id` matches; the borrow rule is the caller's.
        unsafe {
            let ops = &*d.slots.first.get().as_ptr().cast::<InlineNativeOps>();
            if ops.type_id == TypeId::of::<T>() {
                let block = &*ptr::from_ref(d).cast::<NativeBlock<T>>();
                return block.state.try_borrow_unguarded().ok()?.as_ref();
            }
        }
        return None;
    }
    // SAFETY: the caller's.
    let b = unsafe { d.state_cell()?.try_borrow_unguarded().ok()? };
    b.as_ref().and_then(|x| x.downcast_ref::<T>())
}

/// Shared (read-only) typed access to an object's internal state (returning
/// `None` if absent, of another type, or currently mutably borrowed).
#[inline]
pub fn internal_ref<T: 'static, R>(o: &Obj, f: impl FnOnce(&T) -> R) -> Option<R> {
    let d = data(o);
    if d.flags.get() & oflags::INLINE_NATIVE != 0 {
        // SAFETY: `oflags::INLINE_NATIVE` guarantees `slots.first` holds `InlineNativeOps`
        // and `d` is the first field of `NativeBlock<T>` when `type_id` matches.
        let ops = unsafe { &*d.slots.first.get().as_ptr().cast::<InlineNativeOps>() };
        if ops.type_id == TypeId::of::<T>() {
            // SAFETY: the block is a `NativeBlock<T>`, as its `type_id` says.
            let block = unsafe { &*ptr::from_ref(d).cast::<NativeBlock<T>>() };
            let b = block.state.try_borrow().ok()?;
            return b.as_ref().map(f);
        }
        return None;
    }
    let b = d.state_cell()?.try_borrow().ok()?;
    b.as_ref().and_then(|x| x.downcast_ref::<T>()).map(f)
}

/// Whether the inline native state `T` of `d` is borrowed right now.
pub(crate) fn inline_state_busy<T: 'static>(d: &ObjectData) -> bool {
    if d.flags.get() & oflags::INLINE_NATIVE == 0 {
        return false;
    }
    // SAFETY: as in `internal_ref`.
    unsafe {
        let ops = &*d.slots.first.get().as_ptr().cast::<InlineNativeOps>();
        ops.type_id == TypeId::of::<T>()
            && (*ptr::from_ref(d).cast::<NativeBlock<T>>())
                .state
                .try_borrow_mut()
                .is_err()
    }
}

/// The inline native state `T` of `o` (an object made with it inline),
/// read without a borrow guard: `None` for another kind of object, or
/// while the state is borrowed mutably.
///
/// # Safety
/// The reference is not held across code that may borrow the state
/// mutably ([`internal`]) or drop the object.
#[inline]
pub(crate) unsafe fn internal_peek<T: 'static>(o: &Obj) -> Option<&T> {
    let d = data(o);
    if d.flags.get() & oflags::INLINE_NATIVE == 0 {
        return None;
    }
    // SAFETY: as `internal_ref`; the caller's for the unguarded borrow.
    unsafe {
        let ops = &*d.slots.first.get().as_ptr().cast::<InlineNativeOps>();
        if ops.type_id != TypeId::of::<T>() {
            return None;
        }
        let block = &*ptr::from_ref(d).cast::<NativeBlock<T>>();
        block.state.try_borrow_unguarded().ok()?.as_ref()
    }
}

/// [`internal_peek`] to change the state: no borrow is counted.
///
/// # Safety
/// Nothing else holds a reference to the state while the one returned is in
/// use: nothing that could borrow it, or drop the object, runs meanwhile.
#[inline]
#[allow(clippy::mut_from_ref)] // a cell's contents, as `RefCell::borrow_mut`
pub(crate) unsafe fn internal_mut_unguarded<T: 'static>(o: &Obj) -> Option<&mut T> {
    let d = data(o);
    if d.flags.get() & oflags::INLINE_NATIVE == 0 {
        return None;
    }
    // SAFETY: as `internal_ref`; that no other borrow is live is the
    // caller's promise.
    unsafe {
        let ops = &*d.slots.first.get().as_ptr().cast::<InlineNativeOps>();
        if ops.type_id != TypeId::of::<T>() {
            return None;
        }
        let block = &*ptr::from_ref(d).cast::<NativeBlock<T>>();
        debug_assert!(block.state.try_borrow_mut().is_ok());
        let state: &mut Option<T> = &mut *block.state.as_ptr();
        state.as_mut()
    }
}

/// The state of an object made with one of type `T` inline
/// ([`new_native_object`]), by address: it stays there until the object is
/// freed (`None` once it was taken out at the end of the request, or by the
/// collector).
///
/// # Safety
/// `o` is such an object of a `T`.
#[inline]
pub(crate) unsafe fn native_state<T: 'static>(o: &Obj) -> *mut Option<T> {
    // SAFETY: the caller's.
    unsafe { native_cell(o) }.as_ptr()
}

/// [`native_state`] in its cell: what [`internal`] looks for, for who knows
/// what `o` is.
///
/// # Safety
/// `o` is an object made with a state of type `T` inline.
#[inline]
pub(crate) unsafe fn native_cell<T: 'static>(o: &Obj) -> &RefCell<Option<T>> {
    debug_assert!(is_native::<T>(o));
    // SAFETY: the caller's: `NativeBlock<T>` starts with the `ObjectData`.
    unsafe { &(*ptr::from_ref(data_unchecked(o)).cast::<NativeBlock<T>>()).state }
}

/// Whether `o` was made with a state of type `T` inline.
fn is_native<T: 'static>(o: &Obj) -> bool {
    let d = data(o);
    d.flags.get() & oflags::INLINE_NATIVE != 0
        // SAFETY: as in `internal`.
        && unsafe { &*d.slots.first.get().as_ptr().cast::<InlineNativeOps>() }.type_id
            == TypeId::of::<T>()
}

/// Typed access to an object's internal state.
pub fn internal<T: 'static, R>(o: &Obj, f: impl FnOnce(&mut T) -> R) -> Option<R> {
    let d = data(o);
    if d.flags.get() & oflags::INLINE_NATIVE != 0 {
        // SAFETY: `oflags::INLINE_NATIVE` guarantees `slots.first` holds `InlineNativeOps`
        // and `d` is the first field of `NativeBlock<T>` when `type_id` matches.
        let ops = unsafe { &*d.slots.first.get().as_ptr().cast::<InlineNativeOps>() };
        if ops.type_id == TypeId::of::<T>() {
            // SAFETY: the block is a `NativeBlock<T>`, as its `type_id` says.
            let block = unsafe { &*ptr::from_ref(d).cast::<NativeBlock<T>>() };
            let mut b = block.state.borrow_mut();
            return b.as_mut().map(f);
        }
        return None;
    }
    let mut b = d.state_cell()?.borrow_mut();
    b.as_mut().and_then(|x| x.downcast_mut::<T>()).map(f)
}

/// Sets an object's internal state.
pub fn set_internal<T: 'static>(o: &Obj, v: T) {
    let d = data(o);
    if d.flags.get() & oflags::INLINE_NATIVE != 0 {
        // SAFETY: as in `internal`.
        let ops = unsafe { &*d.slots.first.get().as_ptr().cast::<InlineNativeOps>() };
        if ops.type_id == TypeId::of::<T>() {
            // SAFETY: the block is a `NativeBlock<T>`, as its `type_id` says.
            let block = unsafe { &*ptr::from_ref(d).cast::<NativeBlock<T>>() };
            *block.state.borrow_mut() = Some(v);
            return;
        }
    }
    *d.state_cell_or_init().borrow_mut() = Some(Box::new(v));
}

/// Whether the object has internal state of type `T`.
pub fn has_internal<T: 'static>(o: &Obj) -> bool {
    let d = data(o);
    if d.flags.get() & oflags::INLINE_NATIVE != 0 {
        // SAFETY: as in `internal`.
        let ops = unsafe { &*d.slots.first.get().as_ptr().cast::<InlineNativeOps>() };
        // SAFETY: `ops` is the block's own, made for its type.
        return ops.type_id == TypeId::of::<T>() && unsafe { (ops.has_state)(d) };
    }
    d.state_cell()
        .is_some_and(|c| c.borrow().as_ref().is_some_and(|x| x.is::<T>()))
}

/// A class name as PHP prints it with `%s` (anonymous class names are cut
/// at the NUL byte).
pub fn display_name(name: &ZStr) -> ZStr {
    // Only an anonymous class's name holds a NUL: the test is core's
    // `memchr` (a word at a time) rather than a byte loop, as class
    // linking names both classes of every method it checks.
    if !name.as_bytes().contains(&0) {
        return name.clone();
    }
    match name.as_bytes().iter().position(|&c| c == 0) {
        Some(p) => ZStr::from(&name.as_bytes()[..p]),
        None => name.clone(),
    }
}

/// A property of an object in a [`PropOrder`]: a declared property by slot
/// or a dynamic property by key.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum PropKey {
    /// A declared property (`PropInfo::slot`).
    Slot(u32),
    /// A dynamic property.
    Dynamic(ArrayKey),
}

/// An object's own property order.
///
/// Zend lists properties from `zobj->properties`, a table rebuilt in
/// declaration order (then dynamic properties) and normally kept in that
/// order; `ArrayObject::asort()` & co. over an object storage sort that
/// table in place, and the new order then shows everywhere (`var_dump`,
/// `foreach`, `get_object_vars`, `(array)`, `serialize`, `json_encode`).
/// Objects keep values in their slots and dynamic table here, so the
/// override is the rank of each property; listings stable-sort by it.
/// Properties without a rank (added after the reorder) keep their default
/// order after the ranked ones, as appends to `zobj->properties` do. Only
/// objects flagged [`oflags::PROP_ORDER`] have one, so ordinary listings
/// pay a flag test.
#[derive(Clone, Debug, Default)]
pub struct PropOrder {
    slots: HashMap<u32, usize>,
    dynamic: HashMap<ArrayKey, usize>,
}

impl PropOrder {
    /// The order of `keys` (the first occurrence of a key counts).
    #[must_use]
    pub fn from_keys(keys: impl IntoIterator<Item = PropKey>) -> Self {
        let mut order = Self::default();
        for (i, k) in keys.into_iter().enumerate() {
            match k {
                PropKey::Slot(s) => {
                    order.slots.entry(s).or_insert(i);
                }
                PropKey::Dynamic(k) => {
                    order.dynamic.entry(k).or_insert(i);
                }
            }
        }
        order
    }

    /// The rank of a declared property (`slot`) or of the dynamic
    /// property `key`; unranked properties sort last.
    #[must_use]
    pub fn rank(&self, slot: Option<u32>, key: &ArrayKey) -> usize {
        match slot {
            Some(s) => self.slots.get(&s),
            None => self.dynamic.get(key),
        }
        .copied()
        .unwrap_or(usize::MAX)
    }

    /// Stable-sorts property entries (in default order) into this order;
    /// `key_of` gives an entry's slot (declared) and key.
    pub fn sort<T>(&self, items: &mut [T], key_of: impl Fn(&T) -> (Option<u32>, &ArrayKey)) {
        items.sort_by_key(|item| {
            let (slot, key) = key_of(item);
            self.rank(slot, key)
        });
    }
}

/// The property order of an object, when it has its own.
#[must_use]
pub fn prop_order(d: &ObjectData) -> Option<Rc<PropOrder>> {
    if d.flags.get() & oflags::PROP_ORDER == 0 {
        return None;
    }
    PROP_ORDERS.with(|m| m.borrow().get(&d.handle.get()).cloned())
}

/// Gives an object its own property order (`None` restores the default:
/// declaration order, then dynamic properties).
pub fn set_prop_order(d: &ObjectData, order: Option<PropOrder>) {
    match order {
        Some(order) => install_prop_order(d, Rc::new(order)),
        None => {
            if d.flags.get() & oflags::PROP_ORDER != 0 {
                d.flags.set(d.flags.get() & !oflags::PROP_ORDER);
                let _ = PROP_ORDERS.try_with(|m| m.borrow_mut().remove(&d.handle.get()));
            }
        }
    }
}

/// `clone`: the copy lists its properties in the original's order.
pub fn copy_prop_order(from: &ObjectData, to: &ObjectData) {
    match prop_order(from) {
        Some(order) => install_prop_order(to, order),
        None => set_prop_order(to, None),
    }
}

/// A dynamic property was removed: re-adding it appends it (Zend deletes
/// the `zobj->properties` bucket).
pub fn forget_dynamic_prop_order(d: &ObjectData, key: &ArrayKey) {
    if d.flags.get() & oflags::PROP_ORDER == 0 {
        return;
    }
    PROP_ORDERS.with(|m| {
        if let Some(order) = m.borrow_mut().get_mut(&d.handle.get()) {
            Rc::make_mut(order).dynamic.remove(key);
        }
    });
}

fn install_prop_order(d: &ObjectData, order: Rc<PropOrder>) {
    d.flags.set(d.flags.get() | oflags::PROP_ORDER);
    PROP_ORDERS.with(|m| {
        let mut m = m.borrow_mut();
        if !m.contains_key(&d.handle.get()) && m.len() >= PROP_ORDERS_PRUNE_AT.with(Cell::get) {
            prune_prop_orders(&mut m);
        }
        m.insert(d.handle.get(), order);
    });
}

/// Drops the orders of freed objects (their handles may since belong to
/// objects without the flag).
fn prune_prop_orders(m: &mut HashMap<u32, Rc<PropOrder>>) {
    STORE.with(|s| {
        let s = s.borrow();
        m.retain(|&h, _| {
            (h as usize)
                .checked_sub(1)
                .and_then(|i| s.objects.get(i))
                .and_then(StoreSlot::upgrade)
                .is_some_and(|o| data(&o).flags.get() & oflags::PROP_ORDER != 0)
        });
    });
    let next = (m.len() * 2).max(PROP_ORDERS_MIN_PRUNE);
    PROP_ORDERS_PRUNE_AT.with(|c| c.set(next));
}

/// Builds a property table in an object's property order: entries are
/// pushed in default order (declared, then dynamic).
#[derive(Debug)]
pub struct PropTableBuilder {
    order: Option<Rc<PropOrder>>,
    table: HashTable,
    ranked: Vec<(usize, ArrayKey, Value)>,
}

impl PropTableBuilder {
    /// A builder for the properties of `d`.
    #[must_use]
    pub fn new(d: &ObjectData) -> Self {
        Self {
            order: prop_order(d),
            table: HashTable::new(),
            ranked: Vec::new(),
        }
    }

    /// A builder for the properties of `d`, sized for `n` entries.
    #[must_use]
    pub fn with_capacity(d: &ObjectData, n: usize) -> Self {
        let order = prop_order(d);
        Self {
            ranked: if order.is_some() {
                Vec::with_capacity(n)
            } else {
                Vec::new()
            },
            table: HashTable::with_capacity(n),
            order,
        }
    }

    /// Adds a declared (`slot`) or dynamic property.
    pub fn push(&mut self, slot: Option<u32>, key: ArrayKey, value: Value) {
        match &self.order {
            None => {
                self.table.insert(key, value);
            }
            Some(order) => {
                let rank = order.rank(slot, &key);
                self.ranked.push((rank, key, value));
            }
        }
    }

    /// Adds a property under `key`, ranked as the property `prop` (its
    /// key in the object's table) is.
    pub fn push_renamed(
        &mut self,
        slot: Option<u32>,
        prop: &ArrayKey,
        key: ArrayKey,
        value: Value,
    ) {
        match &self.order {
            None => {
                self.table.insert(key, value);
            }
            Some(order) => {
                let rank = order.rank(slot, prop);
                self.ranked.push((rank, key, value));
            }
        }
    }

    /// The finished table.
    #[must_use]
    pub fn finish(mut self) -> HashTable {
        self.ranked.sort_by_key(|e| e.0);
        for (_, key, value) in self.ranked {
            self.table.insert(key, value);
        }
        self.table
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[allow(unused_imports)]
    use php_runtime::{KeyOwned, KeyRef, Kind, KindMut, Owned};

    /// [`block_layout`] is what the allocator was asked for an object of
    /// that many slots: the layout of its `Rc`'s block, counts and cell.
    #[test]
    fn peek_sees_the_slots_unless_they_are_mutably_borrowed() {
        let vm = crate::Vm::new(&crate::VmOptions::default(), Box::new(std::io::sink()));
        let class = vm.find_class(b"stdClass").expect("stdClass");
        let o = new_object(class, vec![Value::Int(7), Value::UNDEF]);
        let d = data(&o);
        // SAFETY: the closure only reads.
        let read = |d: &ObjectData| unsafe {
            d.slots.peek().map(|s| match s[0].kind() {
                Kind::Int(i) => *i,
                _ => -1,
            })
        };
        assert_eq!(read(d), Some(7));
        // A shared borrow does not stop a peek, and the peek counts none.
        {
            let shared = d.slots.borrow();
            assert_eq!(read(d), Some(7));
            drop(shared);
        }
        assert!(d.slots.try_borrow_mut().is_ok());
        // A live exclusive borrow (`__get`, a hook, by-reference iteration)
        // makes it decline.
        let excl = d.slots.borrow_mut();
        assert_eq!(read(d), None);
        drop(excl);
        assert_eq!(read(d), Some(7));
        drop(o);
        drop(vm);
    }

    fn key(s: &str) -> ArrayKey {
        ArrayKey::Str(ZStr::from(s))
    }

    /// One allocation per object: php-runtime's `Rc` counts (16 B), the
    /// `Obj` header (vtable `Rc` + `TypeId`, 32 B), this fixed part, then
    /// 16 B per declared slot (a zval's size).
    #[test]
    fn object_data_is_a_compact_cell_payload() {
        use std::mem::{align_of, offset_of, size_of};
        assert!(size_of::<ObjectData>() <= 64);
        assert_eq!(align_of::<ObjectData>(), 8);
        assert_eq!(size_of::<Value>(), 16);
        // The borrow flag and the slot count share a word with each other.
        assert_eq!(size_of::<Slots>(), 16);
        assert_eq!(offset_of!(ObjectBlock<3>, data), 0);
        assert_eq!(offset_of!(ObjectBlock<3>, inline), size_of::<ObjectData>());
        assert_eq!(
            size_of::<ObjectBlock<3>>(),
            size_of::<ObjectData>() + 3 * 16
        );
        assert_eq!(size_of::<ObjectBlock<0>>(), size_of::<ObjectData>());
        assert_eq!(align_of::<ObjectBlock<64>>(), align_of::<ObjectData>());
    }

    /// `len` slots over `storage` (which must outlive them).
    fn slots_over(storage: &mut [Value]) -> Slots {
        let len = storage.len();
        Slots::new(NonNull::from(storage).cast(), len)
    }

    #[test]
    fn slots_borrow_like_a_refcell() {
        let mut storage = [Value::Int(1), Value::UNDEF, Value::Int(3)];
        let slots = slots_over(&mut storage);
        assert_eq!((slots.len(), slots.is_empty()), (3, false));
        {
            let a = slots.borrow();
            let b = slots.try_borrow().expect("shared borrows stack");
            assert!(slots.try_borrow_mut().is_err());
            assert_eq!(a.len(), 3);
            assert_eq!(b[0].as_int(), Some(1));
            assert!(b.get(3).is_none());
            // `clone()` copies the values out, as `Ref<Vec<_>>` did.
            let copy: Vec<Value> = a.clone();
            assert_eq!(copy.len(), 3);
        }
        {
            let mut m = slots.borrow_mut();
            assert!(slots.try_borrow().is_err());
            assert!(slots.try_borrow_mut().is_err());
            m[1] = Value::Int(2);
            if let Some(n) = m.get_mut(2).and_then(Value::as_int_mut) {
                *n = 30;
            }
            m.swap(0, 2);
        }
        let values: Vec<i64> = slots
            .borrow()
            .iter()
            .map(|s| match s.kind() {
                Kind::Int(n) => *n,
                _ => -1,
            })
            .collect();
        assert_eq!(values, [30, 2, 1]);
        assert!(slots.try_borrow_mut().is_ok());
        drop(slots);
        assert_eq!(storage[1].as_int(), Some(2));
    }

    #[test]
    #[should_panic(expected = "already borrowed")]
    fn slots_borrow_mut_while_borrowed_panics() {
        let mut storage = [Value::UNDEF];
        let slots = slots_over(&mut storage);
        let _shared = slots.borrow();
        let _ = slots.borrow_mut();
    }

    #[test]
    #[should_panic(expected = "already mutably borrowed")]
    fn slots_borrow_while_mutably_borrowed_panics() {
        let mut storage = [Value::UNDEF];
        let slots = slots_over(&mut storage);
        let _exclusive = slots.borrow_mut();
        let _ = slots.borrow();
    }

    /// Objects of every size class (inline up to `MAX_INLINE`, then a
    /// buffer of their own) keep their values, take writes, copy their
    /// class defaults and release everything when freed.
    #[test]
    fn slots_live_inline_or_in_their_own_buffer() {
        let vm = crate::Vm::new(&crate::VmOptions::default(), Box::new(std::io::sink()));
        let cls = vm.find_class(b"stdClass").expect("stdClass");
        // A table of its own (`ZArray::new()` shares the empty one).
        let shared = php_runtime::ZArray::from_values([Value::Int(1)]);
        for n in [0usize, 1, 2, 8, 9, 13, 48, 49, 64, 65, 300] {
            let values: Vec<Value> = (0..n)
                .map(|i| match i % 3 {
                    0 => Value::UNDEF,
                    1 => Value::Int(i64::try_from(i).unwrap_or(0)),
                    _ => Value::Array(shared.clone()),
                })
                .collect();
            let held = n / 3;
            assert_eq!(shared.refcount() as usize, 1 + held);
            let o = new_object(cls.clone(), values);
            let d = data(&o);
            assert_eq!(d.slots.len(), n);
            assert_eq!(shared.refcount() as usize, 1 + held);
            let payload = o.payload_ptr::<ObjectData>().expect("object");
            let first = d.slots.borrow().as_ptr() as usize;
            let inline = payload.as_ptr() as usize + std::mem::size_of::<ObjectData>();
            if (1..=MAX_INLINE).contains(&n) {
                assert_eq!(first, inline, "{n} slots inline");
            } else if n > MAX_INLINE {
                assert_ne!(first, inline, "{n} slots in a buffer");
            }
            for (i, s) in d.slots.borrow().iter().enumerate() {
                match i % 3 {
                    0 => assert!(s.is_undef()),
                    1 => assert!(
                        matches!(s.kind(), Kind::Int(v) if *v == i64::try_from(i).unwrap_or(0))
                    ),
                    _ => assert!(s.ty_in(php_runtime::tymask::ARRAY)),
                }
            }
            if n > 0 {
                d.slots.borrow_mut()[n - 1] = Value::Int(-7);
                assert_eq!(d.slots.borrow()[n - 1].as_int(), Some(-7));
            }
            let held = held - usize::from(n > 0 && (n - 1) % 3 == 2);
            assert_eq!(shared.refcount() as usize, 1 + held);
            // A copy from the object's slots as class defaults.
            let defaults = d.slots.borrow().clone();
            let copy = new_object_from_defaults(cls.clone(), &defaults);
            drop(defaults);
            assert_eq!(shared.refcount() as usize, 1 + 2 * held);
            assert_eq!(data(&copy).slots.len(), n);
            if n > 0 {
                data(&copy).slots.borrow_mut()[0] = Value::Int(5);
                assert_ne!(d.slots.borrow()[0].as_int(), Some(5));
            }
            drop(o);
            assert_eq!(shared.refcount() as usize, 1 + held);
            drop(copy);
            assert_eq!(shared.refcount(), 1);
        }
        drop(vm);
    }

    /// An instance of a class with `cflags::NATIVE_STATE` keeps its boxed
    /// state in its own block, with no entry in the side table, for every
    /// number of slots a size class with the room holds; with more slots,
    /// and for any other class, the state goes to the side table. Either
    /// way it is read back, replaced, and dropped with the object, and the
    /// slots beside it keep their values.
    #[test]
    fn boxed_state_lives_in_the_block_of_a_class_with_native_state() {
        let vm = crate::Vm::new(&crate::VmOptions::default(), Box::new(std::io::sink()));
        let marked = vm.find_class(b"ReflectionClass").expect("ReflectionClass");
        assert_ne!(marked.flags & cflags::NATIVE_STATE, 0);
        let plain = vm.find_class(b"stdClass").expect("stdClass");
        assert_eq!(plain.flags & cflags::NATIVE_STATE, 0);
        let shared = php_runtime::ZArray::from_values([Value::Int(1)]);
        for n in [0usize, 1, 2, 6, 7, 8, 9, 14, 15, 40, 70] {
            let defaults: Vec<Value> = (0..n)
                .map(|i| {
                    if i % 2 == 0 {
                        Value::Int(i64::try_from(i).unwrap_or(0))
                    } else {
                        Value::Array(shared.clone())
                    }
                })
                .collect();
            let held = n / 2;
            for (cls, in_block) in [(&marked, n + TAIL_SLOTS <= 16), (&plain, false)] {
                let o = new_object_from_defaults(cls.clone(), &defaults);
                let d = data(&o);
                assert_eq!(d.slots.len(), n);
                assert_eq!(d.flags.get() & oflags::TAIL_ROOM != 0, in_block, "{n}");
                assert!(!d.has_side_state());
                assert!(!d.has_boxed_internal());
                assert!(!has_internal::<Rc<()>>(&o));
                assert!(internal_ref::<Rc<()>, _>(&o, |_| ()).is_none());
                let first = Rc::new(());
                set_internal(&o, Rc::clone(&first));
                assert_eq!(Rc::strong_count(&first), 2);
                assert!(d.has_side_state());
                assert_eq!(d.flags.get() & oflags::TAIL_STATE != 0, in_block, "{n}");
                assert_eq!(d.flags.get() & oflags::EXTRA == 0, in_block, "{n}");
                assert!(d.has_boxed_internal());
                assert!(has_internal::<Rc<()>>(&o));
                assert!(!has_internal::<u8>(&o));
                assert!(internal_ref::<u8, _>(&o, |_| ()).is_none());
                assert_eq!(internal_ref::<Rc<()>, _>(&o, Rc::strong_count), Some(2));
                // Replaced: the state before is dropped.
                let second = Rc::new(());
                set_internal(&o, Rc::clone(&second));
                assert_eq!(Rc::strong_count(&first), 1);
                assert_eq!(internal::<Rc<()>, _>(&o, |t| Rc::strong_count(t)), Some(2));
                // The slots beside the state.
                assert_eq!(shared.refcount() as usize, 1 + 2 * held);
                for (i, s) in d.slots.borrow().iter().enumerate() {
                    if i % 2 == 0 {
                        assert_eq!(s.as_int(), Some(i64::try_from(i).unwrap_or(0)));
                    } else {
                        assert!(s.ty_in(php_runtime::tymask::ARRAY));
                    }
                }
                if n > 0 {
                    d.slots.borrow_mut()[n - 1] = Value::Int(-7);
                    assert_eq!(internal_ref::<Rc<()>, _>(&o, Rc::strong_count), Some(2));
                }
                drop(o);
                assert_eq!(Rc::strong_count(&second), 1);
                assert_eq!(shared.refcount() as usize, 1 + held);
            }
            drop(defaults);
            assert_eq!(shared.refcount(), 1);
        }
        // The first instance of the class (its defaults not evaluated
        // yet) has the room as well.
        let mut vm = vm;
        let Ok(first) = vm.instantiate_unchecked(&marked) else {
            panic!("no instance");
        };
        assert_ne!(data(&first).flags.get() & oflags::TAIL_ROOM, 0);
        let Ok(next) = vm.instantiate_unchecked(&marked) else {
            panic!("no instance");
        };
        assert_ne!(data(&next).flags.get() & oflags::TAIL_ROOM, 0);
        drop((first, next));
        drop(vm);
    }

    /// Objects whose slots own nothing take the short free; either way the
    /// freed handles are reused last-freed first (Zend's free list), and
    /// defaults that own something are real copies.
    #[test]
    fn freed_handles_are_reused_last_freed_first() {
        let vm = crate::Vm::new(&crate::VmOptions::default(), Box::new(std::io::sink()));
        let cls = vm.find_class(b"stdClass").expect("stdClass");
        let shared = php_runtime::ZArray::from_values([Value::Int(1)]);
        let plain = [Value::UNDEF, Value::Int(3), Value::Float(0.5)];
        let owning = [Value::Bool(true), Value::Array(shared.clone())];
        let a = new_object_from_defaults(cls.clone(), &plain);
        let b = new_object_from_defaults(cls.clone(), &owning);
        assert_eq!(shared.refcount(), 3);
        assert_eq!(data(&a).slots.borrow()[1].as_int(), Some(3));
        assert_eq!(data(&b).slots.borrow()[0].as_bool(), Some(true));
        let (ha, hb) = (a.handle(), b.handle());
        assert_ne!(ha, hb);
        drop(a);
        drop(b);
        assert_eq!(shared.refcount(), 2);
        let c = new_object_from_defaults(cls.clone(), &plain);
        let d = new_object(cls.clone(), Vec::new());
        assert_eq!((c.handle(), d.handle()), (hb, ha));
        drop((c, d, owning));
        assert_eq!(shared.refcount(), 1);
        drop(vm);
    }

    #[test]
    fn store_free_list_lives_in_the_slots() {
        let mut s = ObjectStore::default();
        assert!(s.objects.capacity() >= STORE_INITIAL);
        for _ in 0..=STORE_INITIAL {
            let _ = s.take_handle();
        }
        assert!(s.objects.capacity() >= 2 * STORE_INITIAL);
        assert_eq!(size_of::<StoreSlot>(), 8);
        // Freeing every handle allocates nothing, and the last freed is
        // the first reused (LIFO, as php-src's free list).
        let cap = s.objects.capacity();
        let n = u32::try_from(s.objects.len()).unwrap();
        for h in 1..=n {
            s.push_free(h);
        }
        assert_eq!(s.objects.capacity(), cap);
        assert_eq!(s.next_handle(), n);
        assert_eq!(s.take_handle(), n);
        assert_eq!(s.take_handle(), n - 1);
        s.push_free(n);
        assert_eq!(s.take_handle(), n);
        // With reuse suspended, a new handle comes from past the end.
        s.no_reuse = true;
        assert_eq!(s.take_handle(), n + 1);
        s.no_reuse = false;
        assert_eq!(s.take_handle(), n - 2);
    }

    #[test]
    fn prop_order_ranks_slots_and_dynamic_keys() {
        let order = PropOrder::from_keys([
            PropKey::Dynamic(key("d")),
            PropKey::Slot(2),
            PropKey::Slot(0),
            PropKey::Slot(2),
        ]);
        assert_eq!(order.rank(None, &key("d")), 0);
        assert_eq!(order.rank(Some(2), &key("ignored")), 1);
        assert_eq!(order.rank(Some(0), &key("ignored")), 2);
        assert_eq!(order.rank(Some(1), &key("p1")), usize::MAX);
        assert_eq!(order.rank(None, &key("new")), usize::MAX);
    }

    #[test]
    fn prop_order_sort_is_stable_for_unranked_entries() {
        let order = PropOrder::from_keys([PropKey::Slot(1), PropKey::Dynamic(key("d"))]);
        let mut items = vec![
            (Some(0), key("a")),
            (Some(1), key("b")),
            (None, key("e")),
            (None, key("d")),
            (None, key("f")),
        ];
        order.sort(&mut items, |(slot, k)| (*slot, k));
        let names: Vec<_> = items.iter().map(|(_, k)| k.clone()).collect();
        assert_eq!(names, [key("b"), key("d"), key("a"), key("e"), key("f")]);
    }
}
