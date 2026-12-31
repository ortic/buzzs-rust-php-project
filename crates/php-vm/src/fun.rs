// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! The handle of a user function and of what belongs to its declaration, and
//! what a process keeps of a function apart from that.
//!
//! php-src has a function's `zend_op_array` once, in the opcache segment,
//! and never writes to it there: it isn't counted (`ZEND_ACC_IMMUTABLE`),
//! and what each process writes is found by an offset in the function
//! (`ZEND_MAP_PTR`). Likewise here: a [`Handle`] counts who has it as an
//! `Rc` does, but not where the address says that it lies in memory that is
//! only read ([`COUNTED`]); and a function has a [`Number`], the place in the
//! thread's table where its own block is.

use crate::func::UserFunction;
use crate::zend_execute::OpArray;
use std::alloc::{alloc, dealloc, handle_alloc_error, Layout};
use std::cell::Cell;
use std::fmt;
use std::marker::PhantomData;
use std::ops::Deref;
use std::ptr::{self, NonNull};

/// What a [`Handle`] is of as it lies in this process's memory: the counts,
/// as `Rc` has them (the handles, all of them together, count as one of the
/// weak ones), then it.
#[repr(C, align(16))]
struct Record<T> {
    handles: Cell<u32>,
    weak: Cell<u32>,
    of: T,
}

/// The distance from it to its counts, which is also the bit that its address
/// has: a record begins at a multiple of 16. What isn't counted lies at one
/// itself.
///
/// So a handle is known to count or not without a look at what it is of. That
/// matters when one goes late: after a restart of opcache another script lies
/// there.
const COUNTED: usize = 8;

/// The first of the addresses handles have that nobody counts.
pub(crate) const UNCOUNTED_ALIGN: usize = 16;

/// A `T`, held: an `Rc` of it, but that it may be one nobody counts, in memory
/// that is only read.
pub struct Handle<T> {
    at: NonNull<T>,
    of: PhantomData<T>,
}

/// A user function, held.
pub type Fun = Handle<UserFunction>;

/// The address of a `T`, held without the `T` (`Weak`).
#[derive(Debug)]
pub struct WeakHandle<T>(NonNull<T>);

/// The address of a function, held without the function.
pub type WeakFun = WeakHandle<UserFunction>;

#[inline(always)]
#[allow(clippy::inline_always)] // a test of the address
fn is_counted<T>(at: NonNull<T>) -> bool {
    at.addr().get() & COUNTED != 0
}

/// The record of what is at `at`.
///
/// # Safety
/// `at` is an address a [`Handle`] or [`WeakHandle`] has, and
/// [`is_counted`].
#[inline(always)]
#[allow(clippy::inline_always)] // an address
unsafe fn record<T>(at: NonNull<T>) -> *mut Record<T> {
    // SAFETY: the caller's: it is a field of its record.
    unsafe { at.as_ptr().byte_sub(COUNTED).cast() }
}

/// One more in `count`.
#[inline(always)]
#[allow(clippy::inline_always)] // a few instructions
fn count_up(count: &Cell<u32>) {
    let n = count.get().wrapping_add(1);
    count.set(n);
    if n == 0 {
        // (Four billion handles, 32 GB: none is lost count of.)
        std::process::abort();
    }
}

impl<T> Handle<T> {
    /// `of`, held once.
    #[must_use]
    pub fn new(of: T) -> Self {
        const { assert!(std::mem::offset_of!(Record<T>, of) == COUNTED) };
        let layout = Layout::new::<Record<T>>();
        // SAFETY: a record isn't empty; written whole before it is used.
        let at = unsafe {
            let at = alloc(layout).cast::<Record<T>>();
            if at.is_null() {
                handle_alloc_error(layout);
            }
            at.write(Record {
                handles: Cell::new(1),
                weak: Cell::new(1),
                of,
            });
            NonNull::new_unchecked(&raw mut (*at).of)
        };
        Handle {
            at,
            of: PhantomData,
        }
    }

    /// The handle of what lies at `at`, which nobody counts.
    ///
    /// # Safety
    /// `at` is a multiple of [`UNCOUNTED_ALIGN`]. A `T` is there, and stays as
    /// it is, for as long as the result or a copy of it is looked at. (It may
    /// be dropped after that.)
    pub(crate) unsafe fn uncounted(at: NonNull<T>) -> Self {
        debug_assert!(at.addr().get().is_multiple_of(UNCOUNTED_ALIGN));
        Handle {
            at,
            of: PhantomData,
        }
    }

    /// The address.
    #[inline]
    #[must_use]
    pub fn as_ptr(this: &Self) -> *const T {
        this.at.as_ptr()
    }

    /// Whether both are of the same.
    #[inline]
    #[must_use]
    pub fn ptr_eq(a: &Self, b: &Self) -> bool {
        a.at == b.at
    }

    /// How many hold it; more than any number when nobody counts.
    #[inline]
    #[must_use]
    pub fn strong_count(this: &Self) -> usize {
        if !is_counted(this.at) {
            return usize::MAX;
        }
        // SAFETY: it lives.
        unsafe { (*record(this.at)).handles.get() as usize }
    }

    /// The address, held.
    #[must_use]
    pub fn downgrade(this: &Self) -> WeakHandle<T> {
        if is_counted(this.at) {
            // SAFETY: it lives.
            unsafe { count_up(&(*record(this.at)).weak) };
        }
        WeakHandle(this.at)
    }

    /// It to change, while nothing else holds it or its address.
    pub fn get_mut(this: &mut Self) -> Option<&mut T> {
        if !is_counted(this.at) {
            return None;
        }
        // SAFETY: it lives, and this is the only handle.
        unsafe {
            let r = record(this.at);
            if (*r).handles.get() != 1 || (*r).weak.get() != 1 {
                return None;
            }
            Some(this.at.as_mut())
        }
    }

    /// The address, the count left as it is.
    #[inline]
    #[must_use]
    pub fn into_raw(this: Self) -> *const T {
        std::mem::ManuallyDrop::new(this).at.as_ptr()
    }

    /// The handle whose count is the caller's.
    ///
    /// # Safety
    /// `at` is an address of [`Handle::into_raw`], or one counted with
    /// [`Handle::increment_strong_count`].
    #[inline]
    #[must_use]
    pub unsafe fn from_raw(at: *const T) -> Self {
        Handle {
            // SAFETY: the caller's.
            at: unsafe { NonNull::new_unchecked(at.cast_mut()) },
            of: PhantomData,
        }
    }

    /// Counts what is at `at` once more.
    ///
    /// # Safety
    /// `at` is [`Handle::as_ptr`]'s of what lives.
    #[inline]
    pub unsafe fn increment_strong_count(at: *const T) {
        // SAFETY: the caller's.
        unsafe {
            let at = NonNull::new_unchecked(at.cast_mut());
            if is_counted(at) {
                count_up(&(*record(at)).handles);
            }
        }
    }

    /// The last handle went.
    #[cold]
    #[inline(never)]
    unsafe fn free(at: NonNull<T>) {
        // SAFETY: nothing holds it; its memory stays for those who hold the
        // address.
        unsafe {
            ptr::drop_in_place(at.as_ptr());
            drop(WeakHandle(at));
        }
    }
}

impl<T> Clone for Handle<T> {
    #[inline]
    fn clone(&self) -> Self {
        if is_counted(self.at) {
            // SAFETY: it lives.
            unsafe { count_up(&(*record(self.at)).handles) };
        }
        Handle {
            at: self.at,
            of: PhantomData,
        }
    }
}

impl<T> Drop for Handle<T> {
    #[inline]
    fn drop(&mut self) {
        if !is_counted(self.at) {
            return;
        }
        // SAFETY: it lives; it goes with its last handle.
        unsafe {
            let count = &(*record(self.at)).handles;
            let n = count.get() - 1;
            count.set(n);
            if n == 0 {
                Self::free(self.at);
            }
        }
    }
}

impl<T> Deref for Handle<T> {
    type Target = T;
    #[inline(always)]
    #[allow(clippy::inline_always)] // the address itself
    fn deref(&self) -> &T {
        // SAFETY: the handle holds it.
        unsafe { self.at.as_ref() }
    }
}

impl<T: Default> Default for Handle<T> {
    fn default() -> Self {
        Handle::new(T::default())
    }
}

impl<T: fmt::Debug> fmt::Debug for Handle<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&**self, f)
    }
}

impl<T> WeakHandle<T> {
    /// How many hold it: 0 when it is gone. (What nobody counts goes with a
    /// restart of opcache, which its holders have to know of.)
    #[inline]
    #[must_use]
    pub fn strong_count(&self) -> usize {
        if !is_counted(self.0) {
            return usize::MAX;
        }
        // SAFETY: the counts live as long as a held address.
        unsafe { (*record(self.0)).handles.get() as usize }
    }

    /// It, unless it is gone.
    #[must_use]
    pub fn upgrade(&self) -> Option<Handle<T>> {
        (self.strong_count() != 0).then(|| {
            // SAFETY: it lives.
            unsafe {
                Handle::increment_strong_count(self.0.as_ptr());
                Handle::from_raw(self.0.as_ptr())
            }
        })
    }

    /// The address.
    #[inline]
    #[must_use]
    pub fn as_ptr(&self) -> *const T {
        self.0.as_ptr()
    }
}

impl<T> Drop for WeakHandle<T> {
    fn drop(&mut self) {
        if !is_counted(self.0) {
            return;
        }
        // SAFETY: the counts live; the memory goes with the last who hold
        // the address (the handles together are one of them).
        unsafe {
            let r = record(self.0);
            let n = (*r).weak.get() - 1;
            (*r).weak.set(n);
            if n == 0 {
                dealloc(r.cast(), Layout::new::<Record<T>>());
            }
        }
    }
}

/// How many functions of a thread can have a number. (One without a number
/// runs too: its op array is asked of its code each time.)
#[cfg(unix)]
const NUMBERS: u32 = 1 << 20;
#[cfg(not(unix))]
const NUMBERS: u32 = 1 << 16;

/// The numbers from here on are the thread's to give; those before are the
/// functions' that all processes read ([`crate::bytecode_cache::for_all`]),
/// which have them from the segment.
const OWN: u32 = NUMBERS / 2;
/// The last of these.
pub(crate) const LAST_FOR_ALL: u32 = OWN - 1;

/// The table before a thread has one: no function has another number than 0.
static NONE: Slot = Slot(ptr::null());

/// A place in the table: the function's own op array, or null. (Of a number
/// that isn't given out: the next such one.)
#[repr(transparent)]
struct Slot(*const OpArray);

// SAFETY: `NONE` is never written.
unsafe impl Sync for Slot {}

thread_local! {
    /// The thread's table.
    static TABLE: Cell<*mut Slot> = const { Cell::new((&raw const NONE).cast_mut()) };
    /// The lowest number ever given out, and the last one given back (0 for
    /// none).
    static LOWEST: Cell<u32> = const { Cell::new(NUMBERS) };
    static BACK: Cell<u32> = const { Cell::new(0) };
}

/// The place of a function's own block in the thread's table
/// (`ZEND_MAP_PTR`): 0 until it has one, given back with the function.
#[derive(Debug, Default)]
#[repr(transparent)]
pub(crate) struct Number(Cell<u32>);

impl Number {
    /// The function's own op array, once it is noted.
    #[inline(always)]
    #[allow(clippy::inline_always)] // three loads
    pub(crate) fn own(&self) -> *const OpArray {
        // SAFETY: a number of this thread's table (0 is always null).
        unsafe { (*TABLE.get().add(self.0.get() as usize)).0 }
    }

    /// That of a function all processes read. (A thread that has one has a
    /// table: [`has_table`].)
    pub(crate) fn of_all(number: u32) -> Self {
        assert!((1..=LAST_FOR_ALL).contains(&number), "a number for all");
        Number(Cell::new(number))
    }

    /// Whether it is one of these.
    #[inline(always)]
    #[allow(clippy::inline_always)] // a load and a comparison
    pub(crate) fn is_for_all(&self) -> bool {
        self.0.get().wrapping_sub(1) < LAST_FOR_ALL
    }

    pub(crate) fn get(&self) -> u32 {
        self.0.get()
    }

    /// Notes `own`, which lives as long as the function. (One that all
    /// processes read has its number: it isn't written, not even with that.)
    pub(crate) fn note(&self, own: *const OpArray) {
        let mut n = self.0.get();
        if n == 0 {
            n = next_number();
            if n == 0 {
                return;
            }
            self.0.set(n);
        }
        // SAFETY: a number of this thread's table.
        unsafe { TABLE.get().add(n as usize).write(Slot(own)) };
    }
}

impl Drop for Number {
    #[inline]
    fn drop(&mut self) {
        let n = self.0.get();
        if n >= OWN {
            let next = ptr::without_provenance(BACK.replace(n) as usize);
            // SAFETY: a number of this thread's table, not used any more.
            unsafe { TABLE.get().add(n as usize).write(Slot(next)) };
        }
    }
}

/// A number no function has, 0 when there is none left.
fn next_number() -> u32 {
    let back = BACK.get();
    if back != 0 {
        // SAFETY: a number given back, whose place has the next one's.
        let next = unsafe { (*TABLE.get().add(back as usize)).0.addr() };
        #[allow(clippy::cast_possible_truncation)] // a number
        BACK.set(next as u32);
        return back;
    }
    let n = LOWEST.get() - 1;
    if n < OWN || !has_table() {
        return 0;
    }
    LOWEST.set(n);
    n
}

/// Whether the thread has a table, which it is given if there is none.
pub(crate) fn has_table() -> bool {
    if ptr::eq(TABLE.get(), &raw const NONE) {
        let Some(table) = reserve() else { return false };
        TABLE.set(table);
    }
    true
}

/// What was noted for a function all processes read, whose place is empty
/// then.
pub(crate) fn take_back(number: u32) -> *const OpArray {
    assert!(
        (1..=LAST_FOR_ALL).contains(&number) && has_table(),
        "a number for all"
    );
    // SAFETY: a number of this thread's table.
    unsafe { TABLE.get().add(number as usize).replace(Slot(ptr::null())) }.0
}

/// Room for a table, all null. It stays: a thread's last functions may go
/// after everything else of it.
#[cfg(unix)]
fn reserve() -> Option<*mut Slot> {
    // SAFETY: new memory; only the pages that are written take any.
    let at = unsafe {
        libc::mmap(
            ptr::null_mut(),
            NUMBERS as usize * size_of::<Slot>(),
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE,
            -1,
            0,
        )
    };
    (at != libc::MAP_FAILED).then_some(at.cast())
}

/// As above.
#[cfg(not(unix))]
fn reserve() -> Option<*mut Slot> {
    let layout = Layout::array::<Slot>(NUMBERS as usize).ok()?;
    // SAFETY: a layout that isn't empty.
    let at = unsafe { std::alloc::alloc_zeroed(layout) };
    (!at.is_null()).then_some(at.cast())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compiler::{compile, CompileOptions};

    fn function() -> Fun {
        let src = b"<?php function f() { return 1; }";
        let program = php_parser::parse(src, &php_parser::ParseOptions::default()).expect("parses");
        let unit = compile(&program, src[..].into(), CompileOptions::default()).expect("compiles");
        unit.main.code.decls.functions[0].clone()
    }

    #[test]
    fn handles_are_counted_and_the_address_outlives_them() {
        let f = function();
        let n = Fun::strong_count(&f);
        let weak = Fun::downgrade(&f);
        let g = f.clone();
        assert_eq!((Fun::strong_count(&f), weak.strong_count()), (n + 1, n + 1));
        assert!(Fun::ptr_eq(&f, &g) && weak.as_ptr() == Fun::as_ptr(&g));
        drop((f, g));
        assert_eq!(weak.strong_count(), n - 1);
        assert_eq!(weak.upgrade().is_some(), n > 1);
    }

    /// Not even its counts are looked at: here there are none.
    #[test]
    fn what_nobody_counts_is_not_touched_by_its_handles() {
        #[repr(align(16))]
        struct There(#[allow(dead_code)] u64);
        let there = There(7);
        // SAFETY: aligned, and looked at before `there` goes.
        let h = unsafe { Handle::uncounted(NonNull::from(&there)) };
        let mut copies = (h.clone(), Handle::downgrade(&h));
        assert!(Handle::get_mut(&mut copies.0).is_none());
        assert!(copies.1.upgrade().is_some_and(|c| Handle::ptr_eq(&c, &h)));
        assert_eq!(Handle::strong_count(&h), usize::MAX);
        // SAFETY: as above. (An address without memory: read, it would crash.)
        let gone = unsafe { Handle::uncounted(NonNull::<There>::dangling()) };
        drop((gone.clone(), Handle::downgrade(&gone), gone));
        drop((copies, h));
        assert_eq!(there.0, 7);
    }

    #[test]
    fn a_number_given_back_is_the_next_one() {
        let (a, b) = (Number::default(), Number::default());
        assert!(a.own().is_null());
        let at = NonNull::<OpArray>::dangling().as_ptr().cast_const();
        a.note(at);
        b.note(at);
        assert!(a.own() == at && b.own() == at && a.0.get() != b.0.get());
        let was = a.0.get();
        drop(a);
        let c = Number::default();
        assert!(c.own().is_null());
        c.note(at);
        assert_eq!(c.0.get(), was);
        assert!(b.own() == at);
    }
}
