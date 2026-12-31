// Derived from php-src Zend/zend_types.h, Zend/zend_gc.h. Similarity metric to original: 0%
//   Copyright © Zend Technologies Ltd., a subsidiary company of Perforce Software, Inc., and Contributors.
//   (Zend/zend_types.h) Authors: Andi Gutmans <andi@php.net>, Zeev Suraski <zeev@php.net>, Dmitry Stogov <dmitry@php.net>, Xinchen Hui <laruence@php.net>
//   (Zend/zend_gc.h) Authors: David Wang <planetbeing@gmail.com>, Dmitry Stogov <dmitry@php.net>
// Rust port: Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// SPDX-License-Identifier: BSD-3-Clause
//! PHP references: [`PhpRef`], the `zend_reference` of this runtime
//! (`Zend/zend_types.h`).
//!
//! As in php-src a reference is one block: a refcount and the value. The
//! handle is one pointer, the count is not atomic, and reading the value
//! through the handle is one load.
//!
//! php-src reads and writes `Z_REFVAL_P(ref)` with nothing in between, and
//! so does a release build here: [`PhpRef::borrow`] and
//! [`PhpRef::borrow_mut`] cost nothing. The rule C code follows without
//! writing it down (do not keep a pointer into a reference across something
//! that writes the reference) is checked in debug builds, where a word at
//! the end of the block counts the borrows and a violation panics, as a
//! `RefCell` would. Measured against C by `perf/bench/value-bench`.
//!
//! Releasing a handle while others remain is `gc_check_possible_root`: what
//! the reference holds may be a root now ([`crate::ref_roots`]).

use crate::value::Value;
#[allow(unused_imports)]
use crate::value::{Kind, KindMut, Owned};
use std::alloc::{self, Layout};
use std::any::Any;
use std::cell::{Cell, UnsafeCell};
use std::fmt;
use std::ops::{Deref, DerefMut};
use std::ptr::NonNull;
use std::rc::Rc;

/// `zend_reference`: the refcount and `GC_INFO`, then the value at offset 8.
#[repr(C)]
pub(crate) struct RefBox {
    count: Cell<u32>,
    /// `GC_INFO` of the header every counted block starts with: a reference
    /// is never a root, only what it holds is (`gc_check_possible_root`), so
    /// it is 0 but for the collector's own use ([`PhpRef::set_gc_info`]).
    gc: Cell<u32>,
    value: UnsafeCell<Value>,
    /// `sources`: what the VM keeps about the typed properties bound to
    /// the reference (`ZEND_REF_HAS_TYPE_SOURCES`), boxed to one word.
    sources: UnsafeCell<Option<Box<PropRefSource>>>,
    /// 0 = not borrowed, `u32::MAX` = borrowed writable, else the number of
    /// readers.
    #[cfg(debug_assertions)]
    borrows: Cell<u32>,
}

/// What [`PhpRef::meta`] holds.
pub type PropRefSource = Rc<dyn Any>;

/// The offset of a reference's value in its block (`Z_REFVAL`), which the
/// JIT reads directly.
pub const CELL_OFFSET: usize = std::mem::offset_of!(RefBox, value);
const _: () = assert!(CELL_OFFSET == 8);

#[cfg(debug_assertions)]
const WRITING: u32 = u32::MAX;

/// A PHP reference (`&$x`): a shared, mutable slot holding one [`Value`].
///
/// Not `Send` or `Sync`: the count is not atomic.
#[repr(transparent)]
pub struct PhpRef(NonNull<RefBox>);

const _: () = assert!(
    size_of::<PhpRef>() == size_of::<usize>() && size_of::<Option<PhpRef>>() == size_of::<usize>()
);

impl PhpRef {
    /// `ZVAL_NEW_REF`: a new reference holding `value`, count 1.
    #[inline]
    #[must_use]
    pub fn new(value: Value) -> PhpRef {
        let layout = Layout::new::<RefBox>();
        // SAFETY: `RefBox` is not zero-sized; the block is initialised
        // before the handle exists.
        unsafe {
            let p = alloc::alloc(layout).cast::<RefBox>();
            let Some(p) = NonNull::new(p) else {
                alloc::handle_alloc_error(layout)
            };
            p.as_ptr().write(RefBox {
                count: Cell::new(1),
                gc: Cell::new(0),
                value: UnsafeCell::new(value),
                sources: UnsafeCell::new(None),
                #[cfg(debug_assertions)]
                borrows: Cell::new(0),
            });
            PhpRef(p)
        }
    }

    #[inline(always)]
    fn inner(&self) -> &RefBox {
        // SAFETY: the block lives while a handle does.
        unsafe { self.0.as_ref() }
    }

    /// Debug builds: a writer may not start while the value is borrowed.
    #[inline(always)]
    fn check_writable(&self) {
        #[cfg(debug_assertions)]
        assert!(
            self.inner().borrows.get() == 0,
            "PHP reference written while it is borrowed"
        );
    }

    /// The value, readable (`Z_REFVAL_P`). Nothing may write this reference
    /// while the borrow lives; a debug build panics if something does.
    #[inline(always)]
    #[must_use]
    pub fn borrow(&self) -> RefBorrow<'_> {
        #[cfg(debug_assertions)]
        {
            let b = &self.inner().borrows;
            assert!(
                b.get() != WRITING,
                "PHP reference read while it is borrowed writable"
            );
            b.set(b.get() + 1);
        }
        RefBorrow {
            // SAFETY: no writer is active (checked in debug builds, the
            // caller's rule in release builds).
            value: unsafe { &*self.inner().value.get() },
            owner: self.inner(),
        }
    }

    /// The value, writable. Nothing else may read or write this reference
    /// while the borrow lives; a debug build panics if something does.
    #[inline(always)]
    #[must_use]
    pub fn borrow_mut(&self) -> RefBorrowMut<'_> {
        #[cfg(debug_assertions)]
        {
            let b = &self.inner().borrows;
            assert!(
                b.get() == 0,
                "PHP reference borrowed writable while it is borrowed"
            );
            b.set(WRITING);
        }
        RefBorrowMut {
            // SAFETY: nothing else has the value borrowed, as in `borrow`.
            value: unsafe { &mut *self.inner().value.get() },
            owner: self.inner(),
        }
    }

    /// [`borrow`](Self::borrow), or `None` where a debug build would panic
    /// (the value is borrowed writable). Only debug builds track borrows: a
    /// release build always gets `Some`, so this must never decide anything
    /// a program sees. To find out whether a value is the one in use, compare
    /// the references ([`ptr_eq`](Self::ptr_eq)).
    #[inline(always)]
    #[must_use]
    pub fn try_borrow(&self) -> Option<RefBorrow<'_>> {
        #[cfg(debug_assertions)]
        if self.inner().borrows.get() == WRITING {
            return None;
        }
        Some(self.borrow())
    }

    /// [`borrow_mut`](Self::borrow_mut), or `None` where a debug build would
    /// panic (the value is borrowed). As with [`try_borrow`](Self::try_borrow),
    /// a release build always gets `Some`: never a question to ask.
    #[inline(always)]
    #[must_use]
    pub fn try_borrow_mut(&self) -> Option<RefBorrowMut<'_>> {
        #[cfg(debug_assertions)]
        if self.inner().borrows.get() != 0 {
            return None;
        }
        Some(self.borrow_mut())
    }

    /// A copy of the value (`ZVAL_COPY(&v, Z_REFVAL_P(ref))`).
    #[inline(always)]
    #[must_use]
    pub fn get(&self) -> Value {
        // SAFETY: the copy is finished before anything else runs.
        unsafe { (*self.inner().value.get()).clone() }
    }

    /// Replaces the value; the old one is dropped after the new one is in
    /// place, so a destructor it runs sees the reference updated.
    #[inline(always)]
    pub fn set(&self, value: Value) {
        self.replace(value).release();
    }

    /// Replaces the value and returns the old one.
    #[inline(always)]
    #[must_use]
    pub fn replace(&self, value: Value) -> Value {
        self.check_writable();
        // SAFETY: a plain move in and out; nothing borrows the value.
        unsafe { std::ptr::replace(self.inner().value.get(), value) }
    }

    /// Takes the value, leaving `null`.
    #[inline(always)]
    #[must_use]
    pub fn take(&self) -> Value {
        self.replace(Value::Null)
    }

    /// Runs `f` on the value.
    #[inline(always)]
    pub fn with<R>(&self, f: impl FnOnce(&Value) -> R) -> R {
        f(&self.borrow())
    }

    /// Runs `f` on the value, writable.
    #[inline(always)]
    pub fn with_mut<R>(&self, f: impl FnOnce(&mut Value) -> R) -> R {
        f(&mut self.borrow_mut())
    }

    /// The address of the value slot (`Z_REFVAL_P`), for code that reads or
    /// writes through it directly.
    #[inline(always)]
    #[must_use]
    pub fn as_ptr(&self) -> *mut Value {
        self.inner().value.get()
    }

    /// `GC_REFCOUNT`.
    #[inline(always)]
    #[must_use]
    pub fn refcount(&self) -> u32 {
        self.inner().count.get()
    }

    /// Whether the two handles are the same reference.
    #[inline(always)]
    #[must_use]
    pub fn ptr_eq(a: &PhpRef, b: &PhpRef) -> bool {
        a.0 == b.0
    }

    /// The reference's address: its identity.
    #[inline(always)]
    #[must_use]
    pub fn addr(&self) -> usize {
        self.0.as_ptr() as usize
    }

    /// The offset of the value in the block (`Z_REFVAL`).
    pub const CELL_OFFSET: usize = CELL_OFFSET;

    /// Debug builds: the offset of the `u32` that counts the borrows (0
    /// none, `u32::MAX` one writer). Release builds keep no such word.
    #[cfg(debug_assertions)]
    pub const BORROWS_OFFSET: Option<usize> = Some(std::mem::offset_of!(RefBox, borrows));
    /// Debug builds: the offset of the `u32` that counts the borrows (0
    /// none, `u32::MAX` one writer). Release builds keep no such word.
    #[cfg(not(debug_assertions))]
    pub const BORROWS_OFFSET: Option<usize> = None;

    /// What the VM keeps about the typed properties bound to the reference
    /// (`ref->sources`), if anything.
    #[inline]
    #[must_use]
    pub fn meta(&self) -> Option<PropRefSource> {
        // SAFETY: the slot is only replaced by `set_meta`, which no borrow
        // of it outlives.
        unsafe { (*self.inner().sources.get()).as_deref().cloned() }
    }

    /// Whether the reference has no typed-property sources bound
    /// (`ZEND_REF_HAS_TYPE_SOURCES` false): its value is read and written
    /// with nothing checked, as php-src does.
    #[inline]
    #[must_use]
    pub fn is_untyped(&self) -> bool {
        // SAFETY: the slot is only replaced by `set_meta`, which no borrow
        // of it outlives.
        unsafe { (*self.inner().sources.get()).is_none() }
    }

    /// Sets (or clears) [`meta`](Self::meta).
    pub fn set_meta(&self, meta: Option<PropRefSource>) {
        // SAFETY: as in `meta`; the old one is dropped after the new one is
        // in place.
        let old = unsafe { std::ptr::replace(self.inner().sources.get(), meta.map(Box::new)) };
        drop(old);
    }

    /// Sets `GC_INFO` of the reference, which is in no root buffer
    /// ([`ZArray::set_gc_info`](crate::ZArray::set_gc_info)).
    #[inline]
    pub fn set_gc_info(&self, info: u32) {
        self.inner().gc.set(info);
    }

    /// `GC_INFO`: 0, or the reference's number in the graph of the running
    /// collection ([`GC_NODE`](crate::ref_roots::GC_NODE)).
    #[inline]
    #[must_use]
    pub fn gc_mark(&self) -> u32 {
        self.inner().gc.get()
    }

    /// The block's address as a pointer ([`Obj::as_raw`](crate::Obj::as_raw)).
    #[inline]
    #[must_use]
    pub fn as_raw(&self) -> NonNull<()> {
        self.0.cast()
    }

    /// `GC_MAY_LEAK` of what the reference holds (`gc_check_possible_root`
    /// looks through a reference): an object or an array that is neither
    /// buffered as a possible root yet nor one that never is.
    #[inline(always)]
    #[must_use]
    pub fn may_leak(&self) -> bool {
        // SAFETY: the tag of a live value and the header of what it holds
        // are read and nothing else; whoever borrows the value cannot
        // change it meanwhile, as nothing runs between these loads and
        // their use.
        unsafe { &*self.as_ptr() }.may_leak()
    }
}

/// A [`PhpRef`]'s value, borrowed for reading: a plain `&Value` in a
/// release build.
pub struct RefBorrow<'a> {
    value: &'a Value,
    #[cfg_attr(not(debug_assertions), allow(dead_code))]
    owner: &'a RefBox,
}

impl Deref for RefBorrow<'_> {
    type Target = Value;
    #[inline(always)]
    fn deref(&self) -> &Value {
        self.value
    }
}

impl Drop for RefBorrow<'_> {
    #[inline(always)]
    fn drop(&mut self) {
        #[cfg(debug_assertions)]
        {
            let b = &self.owner.borrows;
            b.set(b.get() - 1);
        }
    }
}

/// A [`PhpRef`]'s value, borrowed for writing: a plain `&mut Value` in a
/// release build.
pub struct RefBorrowMut<'a> {
    value: &'a mut Value,
    #[cfg_attr(not(debug_assertions), allow(dead_code))]
    owner: &'a RefBox,
}

impl Deref for RefBorrowMut<'_> {
    type Target = Value;
    #[inline(always)]
    fn deref(&self) -> &Value {
        self.value
    }
}

impl DerefMut for RefBorrowMut<'_> {
    #[inline(always)]
    fn deref_mut(&mut self) -> &mut Value {
        self.value
    }
}

impl Drop for RefBorrowMut<'_> {
    #[inline(always)]
    fn drop(&mut self) {
        #[cfg(debug_assertions)]
        self.owner.borrows.set(0);
    }
}

impl Clone for PhpRef {
    /// `GC_ADDREF`.
    #[inline(always)]
    fn clone(&self) -> PhpRef {
        let c = &self.inner().count;
        debug_assert!(c.get() != u32::MAX, "reference count overflow");
        c.set(c.get().wrapping_add(1));
        PhpRef(self.0)
    }
}

impl PhpRef {
    /// Buffers what this shared reference holds as a possible GC root if it
    /// can be one and is not yet (`gc_check_possible_root`).
    #[inline]
    pub(crate) fn check_possible_root(&self) {
        if self.may_leak() {
            crate::ref_roots::released(self);
        }
    }

    /// Drops a handle php-src does not have ([`Lent`](crate::Lent)): the
    /// reference does not become a possible root by it.
    #[inline]
    pub(crate) fn release_unnoted(self) {
        let this = std::mem::ManuallyDrop::new(self);
        let c = &this.inner().count;
        let n = c.get() - 1;
        c.set(n);
        if n == 0 {
            free_ref(this.0);
        }
    }
}

impl Drop for PhpRef {
    /// `GC_DELREF`, and `efree_size(ref, sizeof(zend_reference))` at zero.
    #[inline(always)]
    fn drop(&mut self) {
        let c = &self.inner().count;
        let n = c.get() - 1;
        c.set(n);
        if n == 0 {
            free_ref(self.0);
        } else if self.may_leak() {
            // `gc_check_possible_root`: only a reference to an array or an
            // object can close a cycle, which is seen here before the
            // recording flag is read.
            crate::ref_roots::released(self);
        }
    }
}

impl PhpRef {
    /// `rc_dtor_func` of the reference at `block`, whose count was taken to 0.
    ///
    /// # Safety
    /// `block` is a reference's; no handle of it is left.
    #[inline(always)]
    #[allow(clippy::inline_always)] // one call
    #[allow(clippy::cast_ptr_alignment)] // a block's address, 8-aligned
    pub(crate) unsafe fn free_last(block: *mut u32) {
        // SAFETY: the caller's.
        free_ref(unsafe { NonNull::new_unchecked(block.cast::<RefBox>()) });
    }
}

/// The value of the reference at `block` when this is its last handle and
/// it is bound to no typed property: moved out, the block freed ([`free_ref`]).
/// `None` leaves everything as it is.
///
/// # Safety
///
/// `block` is a live reference's; with `Some` the caller's handle is gone.
#[allow(clippy::cast_ptr_alignment)] // counted blocks and values are 8-aligned
pub(crate) unsafe fn into_inner(block: *mut u32) -> Option<Value> {
    let p = block.cast::<RefBox>();
    // SAFETY: the caller's; nobody else can reach the reference.
    unsafe {
        if (*p).count.get() != 1 || (*(*p).sources.get()).is_some() {
            return None;
        }
        let v = (*p).value.get().read();
        alloc::dealloc(p.cast(), Layout::new::<RefBox>());
        Some(v)
    }
}

/// `rc_dtor_func` of a reference (`zend_reference_destroy`:
/// `i_zval_ptr_dtor` of its value, then the block): out of line and cold, so
/// that the inline release stays the decrement and the possible-root check.
#[cold]
#[inline(never)]
fn free_ref(p: NonNull<RefBox>) {
    // SAFETY: the last handle is gone; the value is released, then what is
    // kept about typed properties, then the block. (Noting a root drops
    // nothing and runs nothing: `EngineRelease` says why that is safe
    // wherever a reference is dropped.)
    unsafe {
        // What others hold too becomes a possible root.
        crate::array::release_value((*p.as_ptr()).value.get());
        std::ptr::drop_in_place((*p.as_ptr()).sources.get());
        alloc::dealloc(p.as_ptr().cast(), Layout::new::<RefBox>());
    }
}

impl fmt::Debug for RefBorrow<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.value, f)
    }
}

impl fmt::Debug for RefBorrowMut<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&*self.value, f)
    }
}

impl fmt::Debug for PhpRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "PhpRef({:#x}, count {})", self.addr(), self.refcount())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::string::ZStr;

    #[test]
    fn get_set_and_counts() {
        let r = PhpRef::new(Value::Int(1));
        assert_eq!(r.refcount(), 1);
        let s = r.clone();
        assert_eq!(r.refcount(), 2);
        assert!(PhpRef::ptr_eq(&r, &s));
        s.set(Value::Str(ZStr::from("a value that needs a block")));
        assert!(matches!(r.get().into_owned(), Owned::Str(x) if x == "a value that needs a block"));
        assert!(r.borrow().ty_in(crate::tymask::STRING));
        *r.borrow_mut() = Value::Int(7);
        assert!(matches!(s.take().into_owned(), Owned::Int(7)));
        assert!(r.get().is_null());
        drop(s);
        assert_eq!(r.refcount(), 1);
        assert!(r.with(super::super::value::Value::is_null));
        r.with_mut(|v| *v = Value::Bool(true));
        assert!(matches!(
            r.replace(Value::Null).into_owned(),
            Owned::Bool(true)
        ));
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "written while it is borrowed")]
    fn a_write_under_a_borrow_is_caught_in_debug_builds() {
        let r = PhpRef::new(Value::Int(1));
        let held = r.borrow();
        r.set(Value::Int(2));
        drop(held);
    }

    #[test]
    fn only_a_counted_array_or_an_object_held_may_leak() {
        let scalar = PhpRef::new(Value::Int(42));
        assert!(!scalar.may_leak());
        let s = PhpRef::new(Value::Str(ZStr::from("a heap string longer than inline")));
        assert!(!s.may_leak());
        // The immutable empty array is not `Z_COLLECTABLE_P`.
        let empty = PhpRef::new(Value::Array(crate::ZArray::new()));
        assert!(!empty.may_leak());
        let mut tbl = crate::HashTable::new();
        let _ = tbl.push(Value::Int(1));
        let counted = PhpRef::new(Value::Array(crate::ZArray::from_table(tbl)));
        assert!(counted.may_leak());
    }
}
