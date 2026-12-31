// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! The handle of a user function, and what a process keeps of a function
//! apart from its declaration.
//!
//! php-src has a function's `zend_op_array` once, in the opcache segment,
//! and never writes to it there: it isn't counted (`ZEND_ACC_IMMUTABLE`),
//! and what each process writes is found by an offset in the function
//! (`ZEND_MAP_PTR`). Likewise here: [`Fun`] counts in front of the record,
//! but one value of the count says that nothing is counted, and a record has
//! a [`Number`], the place in the thread's table where the function's own
//! block is.

use crate::func::UserFunction;
use crate::zend_execute::OpArray;
use std::alloc::{alloc, dealloc, handle_alloc_error, Layout};
use std::cell::Cell;
use std::fmt;
use std::marker::PhantomData;
use std::ops::Deref;
use std::ptr::{self, NonNull};

/// The count of a function that isn't counted. (One that got there by
/// counting is never freed.)
const UNCOUNTED: u32 = u32::MAX;

/// A function as it lies in memory: its counts, as `Rc` has them (the
/// handles, all of them together, count as one of the weak ones), then the
/// declaration.
#[repr(C)]
struct Record {
    handles: Cell<u32>,
    weak: Cell<u32>,
    function: UserFunction,
}

/// The distance from a function to its counts.
const COUNTS: usize = std::mem::offset_of!(Record, function);

/// A user function, held: an `Rc` of it, but that a function may be one
/// nobody counts (in memory that is only read).
pub struct Fun {
    function: NonNull<UserFunction>,
    of: PhantomData<UserFunction>,
}

/// The address of a function, held without the function (`Weak`).
#[derive(Debug)]
pub struct WeakFun(NonNull<UserFunction>);

/// The record of a function at `f`.
///
/// # Safety
/// `f` is the address a [`Fun`] or [`WeakFun`] has.
#[inline(always)]
#[allow(clippy::inline_always)] // an address
unsafe fn record(f: NonNull<UserFunction>) -> *mut Record {
    // SAFETY: the caller's: the function is a field of its record.
    unsafe { f.as_ptr().byte_sub(COUNTS).cast() }
}

/// One more in `count`, if that counts.
#[inline(always)]
#[allow(clippy::inline_always)] // a few instructions
fn count_up(count: &Cell<u32>) {
    let n = count.get();
    if n != UNCOUNTED {
        count.set(n + 1);
    }
}

impl Fun {
    /// `function`, held once.
    #[must_use]
    pub fn new(function: UserFunction) -> Self {
        let layout = Layout::new::<Record>();
        // SAFETY: a record isn't empty; written whole before it is used.
        let function = unsafe {
            let at = alloc(layout).cast::<Record>();
            if at.is_null() {
                handle_alloc_error(layout);
            }
            at.write(Record {
                handles: Cell::new(1),
                weak: Cell::new(1),
                function,
            });
            NonNull::new_unchecked(&raw mut (*at).function)
        };
        Fun {
            function,
            of: PhantomData,
        }
    }

    /// The function's address.
    #[inline]
    #[must_use]
    pub fn as_ptr(this: &Self) -> *const UserFunction {
        this.function.as_ptr()
    }

    /// Whether both are the same function.
    #[inline]
    #[must_use]
    pub fn ptr_eq(a: &Self, b: &Self) -> bool {
        a.function == b.function
    }

    /// How many hold the function.
    #[inline]
    #[must_use]
    pub fn strong_count(this: &Self) -> usize {
        // SAFETY: the function lives.
        unsafe { (*record(this.function)).handles.get() as usize }
    }

    /// The function's address, held.
    #[must_use]
    pub fn downgrade(this: &Self) -> WeakFun {
        // SAFETY: the function lives.
        unsafe { count_up(&(*record(this.function)).weak) };
        WeakFun(this.function)
    }

    /// The function to change, while nothing else holds it or its address.
    pub fn get_mut(this: &mut Self) -> Option<&mut UserFunction> {
        // SAFETY: the function lives, and this is the only handle.
        unsafe {
            let r = record(this.function);
            ((*r).handles.get() == 1 && (*r).weak.get() == 1).then(|| this.function.as_mut())
        }
    }

    /// The address, the count left as it is.
    #[inline]
    #[must_use]
    pub fn into_raw(this: Self) -> *const UserFunction {
        std::mem::ManuallyDrop::new(this).function.as_ptr()
    }

    /// The handle whose count is the caller's.
    ///
    /// # Safety
    /// `f` is an address of [`Fun::into_raw`], or one counted with
    /// [`Fun::increment_strong_count`].
    #[inline]
    #[must_use]
    pub unsafe fn from_raw(f: *const UserFunction) -> Self {
        Fun {
            // SAFETY: the caller's.
            function: unsafe { NonNull::new_unchecked(f.cast_mut()) },
            of: PhantomData,
        }
    }

    /// Counts the function at `f` once more.
    ///
    /// # Safety
    /// `f` is [`Fun::as_ptr`]'s of a function that lives.
    #[inline]
    pub unsafe fn increment_strong_count(f: *const UserFunction) {
        // SAFETY: the caller's.
        unsafe { count_up(&(*record(NonNull::new_unchecked(f.cast_mut()))).handles) };
    }

    /// The last handle went.
    #[cold]
    #[inline(never)]
    unsafe fn free(f: NonNull<UserFunction>) {
        // SAFETY: nothing holds the function; its memory stays for those
        // who hold the address.
        unsafe {
            ptr::drop_in_place(f.as_ptr());
            drop(WeakFun(f));
        }
    }
}

impl Clone for Fun {
    #[inline]
    fn clone(&self) -> Self {
        // SAFETY: the function lives.
        unsafe { count_up(&(*record(self.function)).handles) };
        Fun {
            function: self.function,
            of: PhantomData,
        }
    }
}

impl Drop for Fun {
    #[inline]
    fn drop(&mut self) {
        // SAFETY: the function lives; it goes with its last handle.
        unsafe {
            let count = &(*record(self.function)).handles;
            let n = count.get();
            if n == UNCOUNTED {
                return;
            }
            count.set(n - 1);
            if n == 1 {
                Self::free(self.function);
            }
        }
    }
}

impl Deref for Fun {
    type Target = UserFunction;
    #[inline(always)]
    #[allow(clippy::inline_always)] // the address itself
    fn deref(&self) -> &UserFunction {
        // SAFETY: the handle holds the function.
        unsafe { self.function.as_ref() }
    }
}

impl fmt::Debug for Fun {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&**self, f)
    }
}

impl WeakFun {
    /// How many hold the function: 0 when it is gone.
    #[inline]
    #[must_use]
    pub fn strong_count(&self) -> usize {
        // SAFETY: the counts live as long as a held address.
        unsafe { (*record(self.0)).handles.get() as usize }
    }

    /// The function, unless it is gone.
    #[must_use]
    pub fn upgrade(&self) -> Option<Fun> {
        (self.strong_count() != 0).then(|| {
            // SAFETY: the function lives.
            unsafe { count_up(&(*record(self.0)).handles) };
            Fun {
                function: self.0,
                of: PhantomData,
            }
        })
    }

    /// The address.
    #[inline]
    #[must_use]
    pub fn as_ptr(&self) -> *const UserFunction {
        self.0.as_ptr()
    }
}

impl Drop for WeakFun {
    fn drop(&mut self) {
        // SAFETY: the counts live; the memory goes with the last who hold
        // the address (the handles together are one of them).
        unsafe {
            let r = record(self.0);
            let n = (*r).weak.get();
            if n == UNCOUNTED {
                return;
            }
            (*r).weak.set(n - 1);
            if n == 1 {
                dealloc(r.cast(), Layout::new::<Record>());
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

    /// Notes `own`, which lives as long as the function.
    pub(crate) fn note(&self, own: *const OpArray) {
        let n = match self.0.get() {
            0 => next_number(),
            n => n,
        };
        if n != 0 {
            self.0.set(n);
            // SAFETY: a number of this thread's table.
            unsafe { TABLE.get().add(n as usize).write(Slot(own)) };
        }
    }
}

impl Drop for Number {
    #[inline]
    fn drop(&mut self) {
        let n = self.0.get();
        if n != 0 {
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
    if ptr::eq(TABLE.get(), &raw const NONE) {
        let Some(table) = reserve() else { return 0 };
        TABLE.set(table);
    }
    let n = LOWEST.get() - 1;
    if n != 0 {
        LOWEST.set(n);
    }
    n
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
        let f = unit.main.code.decls.functions.borrow()[0].clone();
        f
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

    #[test]
    fn a_function_nobody_counts_is_only_read() {
        let f = std::mem::ManuallyDrop::new(function());
        // SAFETY: the function lives (and stays).
        let r = unsafe { &*record(f.function) };
        r.handles.set(UNCOUNTED);
        r.weak.set(UNCOUNTED);
        drop(((*f).clone(), Fun::downgrade(&f)));
        assert_eq!((r.handles.get(), r.weak.get()), (UNCOUNTED, UNCOUNTED));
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
