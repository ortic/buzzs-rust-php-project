// Derived from php-src Zend/zend_types.h, Zend/zend_variables.h, Zend/zend_variables.c, Zend/zend_gc.h. Similarity metric to original: 2%
//   Copyright © Zend Technologies Ltd., a subsidiary company of Perforce Software, Inc., and Contributors.
//   (Zend/zend_types.h) Authors: Andi Gutmans <andi@php.net>, Zeev Suraski <zeev@php.net>, Dmitry Stogov <dmitry@php.net>, Xinchen Hui <laruence@php.net>
//   (Zend/zend_variables.h, Zend/zend_variables.c) Authors: Andi Gutmans <andi@php.net>, Zeev Suraski <zeev@php.net>, Dmitry Stogov <dmitry@php.net>
//   (Zend/zend_gc.h) Authors: David Wang <planetbeing@gmail.com>, Dmitry Stogov <dmitry@php.net>
// Rust port: Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// SPDX-License-Identifier: BSD-3-Clause
//! PHP values: [`Value`], the `zval` of this runtime (`Zend/zend_types.h`),
//! and the handles it holds: [`Obj`] (`zend_object*`), [`Resource`]
//! (`zend_resource*`) and, from `reference.rs`, [`PhpRef`]
//! (`zend_reference*`).
//!
//! # What is taken from php-src
//!
//! * **16 bytes.** A tag and one word, as a zval. Scalars are the word;
//!   everything else is one pointer to a counted block.
//! * **Copying is the tag test and one increment.** Scalars copy as bytes.
//!   A string that is interned, static or kept in its handle is not counted
//!   at all (php-src's `IS_TYPE_REFCOUNTED`; here the string handle says it).
//!   An array that is the shared empty array is not counted either
//!   (`zend_empty_array`).
//! * **Counts are plain 32-bit integers** in the first word of the block,
//!   never atomic, never behind a borrow flag.
//! * **Releasing is the tag test and one decrement**; the code that frees
//!   is out of line, as `rc_dtor_func` is.
//!
//! Every operation is measured against C by `perf/bench/value-bench`.
//!
//! The accessors are `inline(always)` in optimised builds only: a debug
//! build honours `inline(always)` too but never shares the stack slots of
//! inlined calls, and the interpreter loop (`run_tape`), which inlines its
//! handlers and through them these accessors, grew to a 256 KiB frame.

pub use crate::reference::PhpRef;

use crate::array::ZArray;
use crate::string::ZStr;
use std::alloc::{self, Layout};
use std::any::{Any, TypeId};
use std::cell::{Cell, UnsafeCell};
use std::fmt;
use std::mem::ManuallyDrop;
use std::ops::Deref;
use std::ptr::NonNull;
use std::rc::{Rc, Weak};

/// `zend_value`: the 8-byte value word of a [`Value`]. Which member is
/// live is the value's type (`u1.v.type`), as in C.
#[repr(C)]
#[derive(Clone, Copy)]
pub union ZendValue {
    /// `lval`
    pub lval: i64,
    /// `dval`
    pub dval: f64,
    /// `counted`, `str`, `arr`, `obj`, `res`, `ref`: the handle's word.
    pub ptr: *mut u8,
}

impl fmt::Debug for ZendValue {
    /// The raw word: which member is live is the owning value's type.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // SAFETY: every member is 8 plain bytes; reading them as `i64`
        // only shows the bits.
        write!(f, "ZendValue({:#018x})", unsafe { self.lval })
    }
}

/// The `zend_type` codes of `u1.v.type` (`Zend/zend_types.h`).
pub mod ty {
    /// `IS_UNDEF`
    pub const UNDEF: u8 = 0;
    /// `IS_NULL`
    pub const NULL: u8 = 1;
    /// `IS_FALSE`
    pub const FALSE: u8 = 2;
    /// `IS_TRUE`
    pub const TRUE: u8 = 3;
    /// `IS_LONG`
    pub const LONG: u8 = 4;
    /// `IS_DOUBLE`
    pub const DOUBLE: u8 = 5;
    /// `IS_STRING`
    pub const STRING: u8 = 6;
    /// `IS_ARRAY`
    pub const ARRAY: u8 = 7;
    /// `IS_OBJECT`
    pub const OBJECT: u8 = 8;
    /// `IS_RESOURCE`
    pub const RESOURCE: u8 = 9;
    /// `IS_REFERENCE`
    pub const REFERENCE: u8 = 10;
    /// `IS_INDIRECT`: a pointer to another zval (a fetch for writing's
    /// result, a symbol table's slot for a compiled variable).
    pub const INDIRECT: u8 = 12;
    /// `_IS_PLACEHOLDER` (C's value 20): an argument slot a
    /// `ZEND_SEND_PLACEHOLDER` has marked for partial function
    /// application — "leave unfilled". No type flags (never counted),
    /// never otherwise produced.
    pub const PLACEHOLDER: u8 = 20;
}

/// Sets of types for [`Value::ty_in`]: one bit per type code
/// (`1 << IS_*`), as php-src's `MAY_BE_*` masks are (`zend_type_info.h`),
/// so that a test of several types is a shift and an `and` on the type
/// byte rather than a switch.
pub mod tymask {
    use super::ty;
    /// `MAY_BE_UNDEF`
    pub const UNDEF: u16 = 1 << ty::UNDEF;
    /// `MAY_BE_NULL`
    pub const NULL: u16 = 1 << ty::NULL;
    /// `MAY_BE_FALSE | MAY_BE_TRUE`
    pub const BOOL: u16 = 1 << ty::FALSE | 1 << ty::TRUE;
    /// `MAY_BE_LONG`
    pub const LONG: u16 = 1 << ty::LONG;
    /// `MAY_BE_DOUBLE`
    pub const DOUBLE: u16 = 1 << ty::DOUBLE;
    /// `MAY_BE_STRING`
    pub const STRING: u16 = 1 << ty::STRING;
    /// `MAY_BE_ARRAY`
    pub const ARRAY: u16 = 1 << ty::ARRAY;
    /// `MAY_BE_OBJECT`
    pub const OBJECT: u16 = 1 << ty::OBJECT;
    /// `MAY_BE_RESOURCE`
    pub const RESOURCE: u16 = 1 << ty::RESOURCE;
    /// `MAY_BE_REF`
    pub const REFERENCE: u16 = 1 << ty::REFERENCE;
}

/// `IS_TYPE_REFCOUNTED`, in `u1.v.type_flags`.
pub const IS_TYPE_REFCOUNTED: u8 = 1;
/// `IS_TYPE_COLLECTABLE`, in `u1.v.type_flags`.
pub const IS_TYPE_COLLECTABLE: u8 = 2;
/// `Z_TYPE_FLAGS_SHIFT`
const FLAGS_SHIFT: u32 = 8;
/// `IS_STRING_EX`
pub const IS_STRING_EX: u32 = ty::STRING as u32 | (IS_TYPE_REFCOUNTED as u32) << FLAGS_SHIFT;
/// `IS_ARRAY_EX`
pub const IS_ARRAY_EX: u32 =
    ty::ARRAY as u32 | ((IS_TYPE_REFCOUNTED | IS_TYPE_COLLECTABLE) as u32) << FLAGS_SHIFT;
/// `IS_OBJECT_EX`
pub const IS_OBJECT_EX: u32 =
    ty::OBJECT as u32 | ((IS_TYPE_REFCOUNTED | IS_TYPE_COLLECTABLE) as u32) << FLAGS_SHIFT;
/// `IS_RESOURCE_EX`
pub const IS_RESOURCE_EX: u32 = ty::RESOURCE as u32 | (IS_TYPE_REFCOUNTED as u32) << FLAGS_SHIFT;
/// `IS_REFERENCE_EX`
pub const IS_REFERENCE_EX: u32 =
    ty::REFERENCE as u32 | ((IS_TYPE_REFCOUNTED | IS_TYPE_COLLECTABLE) as u32) << FLAGS_SHIFT;

/// A PHP value: php-src's `zval`, exactly. Sixteen bytes: the value word
/// (`zend_value`) at offset 0, `u1` (`type`, `type_flags`, `extra`) at 8,
/// `u2` at 12 (`Zend/zend_types.h`, `struct _zval_struct`; the offsets are
/// those `scripts/c_layout.c` prints for PHP 8.5 on x86-64). `IS_UNDEF`
/// (type 0) is an empty slot, as in C.
///
/// Whether the value holds a counted block is `u1.v.type_flags`'s
/// `IS_TYPE_REFCOUNTED` bit (`Z_REFCOUNTED`), set when the value is made:
/// an interned or short string, and the shared empty array, are stored
/// without it (`IS_INTERNED_STRING_EX`, `ZVAL_EMPTY_ARRAY`).
#[repr(C)]
pub struct Value {
    /// `value`
    value: ZendValue,
    /// `u1.v.type`. An enum of the type codes, so that the byte's other
    /// values are a niche: `Option<Value>` is 16 bytes, `None` a type
    /// byte no value has.
    ty: TypeCode,
    /// `u1.v.type_flags`
    flags: u8,
    /// `u1.v.u.extra`
    extra: u16,
    /// `u2`
    u2: u32,
}

/// The type codes a [`Value`] holds (`IS_UNDEF` to `IS_REFERENCE`), as the
/// type byte's own type.
#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // made by transmuting a code (`TypeCode::of`)
enum TypeCode {
    Undef = ty::UNDEF,
    Null = ty::NULL,
    False = ty::FALSE,
    True = ty::TRUE,
    Long = ty::LONG,
    Double = ty::DOUBLE,
    String = ty::STRING,
    Array = ty::ARRAY,
    Object = ty::OBJECT,
    Resource = ty::RESOURCE,
    Reference = ty::REFERENCE,
    Indirect = ty::INDIRECT,
    Placeholder = ty::PLACEHOLDER,
}

impl TypeCode {
    /// The code `t`, which is one of `IS_UNDEF` to `IS_REFERENCE`, or
    /// `IS_INDIRECT`.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[allow(clippy::inline_always)] // a byte
    const fn of(t: u8) -> TypeCode {
        assert!(
            t <= ty::REFERENCE || t == ty::INDIRECT || t == ty::PLACEHOLDER,
            "not a value type code"
        );
        // SAFETY: `t` is one of the discriminants (tested above).
        unsafe { std::mem::transmute::<u8, TypeCode>(t) }
    }
}

const _: () = {
    assert!(size_of::<Value>() == 16);
    assert!(size_of::<Option<Value>>() == 16);
    assert!(std::mem::offset_of!(Value, value) == 0);
    assert!(std::mem::offset_of!(Value, ty) == 8);
    assert!(std::mem::offset_of!(Value, flags) == 9);
    assert!(std::mem::offset_of!(Value, extra) == 10);
    assert!(std::mem::offset_of!(Value, u2) == 12);
    assert!(size_of::<ZendValue>() == 8);
};

/// The offset of `u1.v.type` in a [`Value`], for code that reads the bytes
/// (the JIT, [`addref_raw`], [`drop_raw`]).
pub const TYPE_OFFSET: usize = 8;
/// The offset of `u1.v.type_flags`.
pub const TYPE_FLAGS_OFFSET: usize = 9;

/// `Z_TRY_ADDREF`: raises the count of what the [`Value`] at `p` holds, if
/// it is counted (`Z_REFCOUNTED`: the `type_flags` bit).
///
/// # Safety
///
/// `p` points at a valid `Value`.
#[cfg_attr(not(debug_assertions), inline(always))]
#[cfg_attr(debug_assertions, inline)]
pub(crate) unsafe fn addref_raw(p: *const u8) {
    // SAFETY: `type_flags` is the byte at offset 9; a counted value's word
    // is a block that starts with its 32-bit count.
    unsafe {
        if *p.add(TYPE_FLAGS_OFFSET) & IS_TYPE_REFCOUNTED != 0 {
            let rc = p.cast::<*mut u32>().read();
            debug_assert!(*rc != u32::MAX, "refcount overflow");
            *rc = (*rc).wrapping_add(1);
        }
    }
}

/// `Z_TYPE_INFO_P(p) = _IS_PLACEHOLDER` of `ZEND_SEND_PLACEHOLDER`: marks
/// the argument slot at `p` a partial-function-application placeholder.
/// Only the type byte is written — the value word is left as it is (the
/// slot was `IS_UNDEF`, uncounted, so nothing is leaked or dropped).
///
/// # Safety
///
/// `p` points at a valid `Value` whose slot is empty (`IS_UNDEF`).
#[cfg_attr(not(debug_assertions), inline(always))]
#[cfg_attr(debug_assertions, inline)]
pub unsafe fn set_placeholder_raw(p: *mut u8) {
    // SAFETY: the caller's; the type byte is at TYPE_OFFSET.
    unsafe {
        *p.add(TYPE_OFFSET) = ty::PLACEHOLDER;
    }
}

/// [`addref_raw`] `n` times over, in one increment.
///
/// # Safety
///
/// As [`addref_raw`].
#[cfg_attr(not(debug_assertions), inline(always))]
#[cfg_attr(debug_assertions, inline)]
pub(crate) unsafe fn addref_raw_n(p: *const u8, n: u32) {
    // SAFETY: as in `addref_raw`.
    unsafe {
        if *p.add(TYPE_FLAGS_OFFSET) & IS_TYPE_REFCOUNTED != 0 {
            let rc = p.cast::<*mut u32>().read();
            *rc = (*rc).wrapping_add(n);
        }
    }
}

/// `i_zval_ptr_dtor`: releases what the [`Value`] at `p` holds. The bytes
/// are left as they were: the caller treats the slot as empty afterwards.
///
/// `Z_REFCOUNTED` (the `type_flags` bit), then the count, the first 32 bits
/// of every counted block: the last holder goes out of line to the cold
/// [`drop_last`] (`rc_dtor_func`), any other is one decrement and, for a
/// reference, `gc_check_possible_root`.
///
/// php-src decrements first and destroys at zero; here the test is for 1
/// before the decrement, because an object's last handle lets the object
/// act while it still counts that handle (`release_last`), and the cold
/// path's own release does the decrement.
///
/// # Safety
///
/// `p` points at a valid `Value` that is not used again.
#[cfg_attr(not(debug_assertions), inline(always))]
#[cfg_attr(debug_assertions, inline)]
#[allow(clippy::inline_always)] // `i_zval_ptr_dtor` is `zend_always_inline`
pub(crate) unsafe fn drop_raw(p: *mut u8) {
    // SAFETY: as in `addref_raw`; the last holder goes through the type's
    // own release.
    unsafe {
        if *p.add(TYPE_FLAGS_OFFSET) & IS_TYPE_REFCOUNTED != 0 {
            let rc = p.cast::<*mut u32>().read();
            if *rc == 1 {
                drop_last(p);
            } else {
                *rc -= 1;
                // `gc_check_possible_root` of what a reference holds, if
                // that is not buffered yet (its header's `GC_INFO`), out
                // of line so that every inline release stays the
                // decrement. Arrays and objects others hold are buffered by
                // the engine's release sites (`php_vm::gc`), not by the
                // release: php-src has two of them, `zval_ptr_dtor` and
                // `zval_ptr_dtor_nogc`, and native code drops handles
                // php-src never had. (What a last handle held is noted
                // whoever drops it: `rc_dtor_func` is one function.)
                if *p.add(TYPE_OFFSET) == ty::REFERENCE {
                    // SAFETY: the value word is a live `PhpRef`.
                    let r = &*p.cast::<PhpRef>();
                    if crate::hint::unexpected(r.may_leak()) {
                        ref_released(p);
                    }
                }
            }
        }
    }
}

/// The release of a counted value ([`drop_raw`] past its
/// `Z_REFCOUNTED_P` test), out of line for `Value`'s drop.
///
/// # Safety
///
/// `p` points at a valid refcounted `Value` (`is_refcounted() == true`)
/// that is not used again.
#[inline(never)]
unsafe fn drop_counted(p: *mut u8) {
    // SAFETY: the caller checked `is_refcounted()`; the payload word points
    // to a live refcount header.
    unsafe {
        let rc = p.cast::<*mut u32>().read();
        let c = *rc;
        if c == 1 {
            if *p.add(TYPE_OFFSET) == ty::STRING {
                crate::string::free_block(rc.cast());
            } else {
                drop_last(p);
            }
        } else {
            *rc = c - 1;
            if crate::hint::unexpected(*p.add(TYPE_OFFSET) == ty::REFERENCE) {
                let r = &*p.cast::<PhpRef>();
                if crate::hint::unexpected(r.may_leak()) {
                    ref_released(p);
                }
            }
        }
    }
}

/// `gc_check_possible_root` of a reference one holder let go of, others
/// still holding it: the array or object it holds is buffered as a possible
/// root when it is not yet.
///
/// # Safety
///
/// `p` points at a valid `Value` holding a reference.
#[inline(never)]
unsafe fn ref_released(p: *mut u8) {
    // SAFETY: the caller's: the value word is the reference's handle.
    let r = unsafe { &*p.cast::<PhpRef>() };
    if r.may_leak() {
        crate::ref_roots::released(r);
    }
}

/// `rc_dtor_func`: the last holder of a counted value lets go. Out of line
/// and cold, so that the inline release ([`drop_raw`]) stays a few
/// instructions wherever it is used; and it calls nothing but in its last
/// act: the type says which destroy function the block goes to.
///
/// # Safety
///
/// `p` points at a valid `Value` holding a counted handle whose count is
/// 1, and is not used again.
#[cold]
#[inline(never)]
#[allow(clippy::cast_ptr_alignment)] // counted blocks and values are 8-aligned
pub(crate) unsafe fn drop_last(p: *mut u8) {
    // SAFETY: the caller's: the type says whose block the payload word is
    // the address of. A handle is that address: no other is left, and this
    // one is given up here.
    unsafe {
        let block = p.cast::<*mut u32>().read();
        debug_assert_eq!(*block, 1);
        match *p.add(TYPE_OFFSET) {
            ty::STRING => crate::string::free_block(block.cast()),
            ty::ARRAY => {
                *block = 0;
                ZArray::free_last(block);
            }
            ty::OBJECT => {
                let o = &*p.cast::<Obj>();
                (o.head().meta.release)(o);
            }
            ty::REFERENCE => {
                *block = 0;
                PhpRef::free_last(block);
            }
            ty::RESOURCE => drop(std::mem::transmute::<*mut u32, Resource>(block)),
            _ => {}
        }
    }
}

impl Clone for Value {
    /// `ZVAL_COPY`: the 16 bytes, and one increment when what they hold is
    /// counted.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    fn clone(&self) -> Value {
        // `ZVAL_COPY` copies the value word and `u1.type_info`, not `u2`
        // (a bucket's chain link, a temporary's `fe_pos`): the copy's `u2`
        // is 0.
        let p = std::ptr::from_ref(self).cast::<u8>();
        let mut out = std::mem::MaybeUninit::<Value>::uninit();
        let o = out.as_mut_ptr().cast::<u8>();
        // SAFETY: the copy is a second holder, which the increment paid
        // for; the word at 0 and `type_info` at 8 are read whole and
        // written with `u2` 0 into a value's 16 bytes.
        unsafe {
            addref_raw(p);
            o.cast::<u64>().write(p.cast::<u64>().read());
            o.add(TYPE_OFFSET)
                .cast::<u32>()
                .write(p.add(TYPE_OFFSET).cast::<u32>().read());
            o.add(12).cast::<u32>().write(0);
            out.assume_init()
        }
    }
}

impl Value {
    /// `ZVAL_COPY_VALUE(dst, src)`: the value word and `u1.type_info`, `u2`
    /// neither read nor written.
    ///
    /// Two loads, not one of 16 bytes as a move of a `Value` compiles to: a
    /// value is mostly read right after it was written, in these two parts,
    /// and a load of both waits until the two stores have left for the
    /// cache (store forwarding takes a load from one store), a dozen cycles
    /// each time.
    ///
    /// # Safety
    /// `src` points at a value and `dst` at 16 bytes that are writable and
    /// hold nothing that needs releasing. What `src` holds is `dst`'s
    /// afterwards: only one of them may be released.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[allow(clippy::cast_ptr_alignment)] // the type info of an 8-aligned value
    pub unsafe fn copy_value(dst: *mut Value, src: *const Value) {
        // SAFETY: the caller's; the word is at 0 and `type_info` at 8 of a
        // value's 16 bytes, which are 8-aligned.
        unsafe {
            let word = src.cast::<u64>().read();
            let info = src.cast::<u8>().add(TYPE_OFFSET).cast::<u32>().read();
            dst.cast::<u64>().write(word);
            dst.cast::<u8>().add(TYPE_OFFSET).cast::<u32>().write(info);
        }
    }

    /// What `self` and `with` hold changes places, but for `u2`
    /// ([`Value::copy_value`] both ways).
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    pub fn exchange(&mut self, with: &mut Value) {
        let old = self.assign(std::mem::replace(with, Value::UNDEF));
        let old = std::mem::ManuallyDrop::new(old);
        // SAFETY: `with` holds nothing now, and `old` isn't released.
        unsafe { Value::copy_value(with, &raw const *old) };
    }
}

impl Drop for Value {
    /// `i_zval_ptr_dtor` of a value nothing uses again ([`drop_raw`]): the
    /// `Z_REFCOUNTED_P` test, the count decremented in line, and the last
    /// holder's release (`rc_dtor_func`) out of line.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[allow(clippy::inline_always)] // `i_zval_ptr_dtor` is `zend_always_inline`
    fn drop(&mut self) {
        // The `Z_REFCOUNTED_P` test inline (one byte test and a branch at
        // every drop site), the decrement and what follows it out of line
        // ([`drop_counted`]): the hot paths drop values at many sites, and
        // the whole release inline at each grew the interpreter's hot code
        // more than the call costs.
        if self.is_refcounted() {
            // SAFETY: `self` is a valid counted value, not used again.
            unsafe { drop_counted(std::ptr::from_mut(self).cast()) }
        }
    }
}

impl Default for Value {
    /// `IS_NULL`.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    fn default() -> Value {
        Value::Null
    }
}

impl fmt::Debug for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.kind() {
            Kind::Undef => f.write_str("Undef"),
            Kind::Null => f.write_str("Null"),
            Kind::Bool(b) => f.debug_tuple("Bool").field(&b).finish(),
            Kind::Int(i) => f.debug_tuple("Int").field(&i).finish(),
            Kind::Float(x) => f.debug_tuple("Float").field(&x).finish(),
            Kind::Str(s) => f.debug_tuple("Str").field(s).finish(),
            Kind::Array(a) => f.debug_tuple("Array").field(a).finish(),
            Kind::Object(o) => f.debug_tuple("Object").field(o).finish(),
            Kind::Resource(r) => f.debug_tuple("Resource").field(r).finish(),
            Kind::Reference(r) => f.debug_tuple("Reference").field(r).finish(),
        }
    }
}

/// A handle type [`Value::take_handle_unchecked`] moves out: one word, of
/// the value type `TYPE`.
pub trait TakenHandle: Sized {
    /// The value type whose word this handle is.
    const TYPE: u8;
}
impl TakenHandle for ZStr {
    const TYPE: u8 = ty::STRING;
}
impl TakenHandle for ZArray {
    const TYPE: u8 = ty::ARRAY;
}
impl TakenHandle for PhpRef {
    const TYPE: u8 = ty::REFERENCE;
}

/// A borrowed view of a [`Value`] by its type, for `match`
/// (`Z_TYPE_P` and the `Z_*_P` accessors). The discriminants are php-src's
/// type codes (`IS_FALSE` for both booleans), so the view's tag is the
/// value's type byte and a `match` on a view is one switch on that byte,
/// as C's `switch (Z_TYPE_P(zv))` is.
#[derive(Debug, Clone, Copy)]
#[repr(u8)]
pub enum Kind<'a> {
    /// `IS_UNDEF`
    Undef = ty::UNDEF,
    /// `IS_NULL`
    Null = ty::NULL,
    /// `IS_FALSE` / `IS_TRUE`
    Bool(&'a bool) = ty::FALSE,
    /// `IS_LONG`
    Int(&'a i64) = ty::LONG,
    /// `IS_DOUBLE`
    Float(&'a f64) = ty::DOUBLE,
    /// `IS_STRING`
    Str(&'a ZStr) = ty::STRING,
    /// `IS_ARRAY`
    Array(&'a ZArray) = ty::ARRAY,
    /// `IS_OBJECT`
    Object(&'a Obj) = ty::OBJECT,
    /// `IS_RESOURCE`
    Resource(&'a Resource) = ty::RESOURCE,
    /// `IS_REFERENCE`
    Reference(&'a PhpRef) = ty::REFERENCE,
}

/// What [`Kinds`] takes a view of, by reference to a slice element: a
/// value (`Kind`), a borrowed value (`Kind` of the value's own lifetime,
/// not the slice's), or an optional one (`Option<Kind>`, for a list of
/// optional arguments).
pub trait ToKind<'a> {
    /// The view.
    type Out: Copy + Default;
    /// The view of the element `self` refers to.
    fn to_kind(self) -> Self::Out;
}

impl<'a> ToKind<'a> for &'a Value {
    type Out = Kind<'a>;
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    fn to_kind(self) -> Kind<'a> {
        self.kind()
    }
}

impl<'a> ToKind<'a> for &&'a Value {
    type Out = Kind<'a>;
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    fn to_kind(self) -> Kind<'a> {
        (*self).kind()
    }
}

impl<'a> ToKind<'a> for &Option<&'a Value> {
    type Out = Option<Kind<'a>>;
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    fn to_kind(self) -> Option<Kind<'a>> {
        self.map(Value::kind)
    }
}

impl Kind<'_> {
    /// `IS_NULL`.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[must_use]
    pub const fn is_null(&self) -> bool {
        matches!(self, Kind::Null)
    }

    /// [`Value::type_name`] of the value this views.
    #[must_use]
    pub fn type_name(&self) -> std::borrow::Cow<'static, str> {
        match self {
            Kind::Object(o) => std::borrow::Cow::Owned(o.class_name().to_string_lossy()),
            Kind::Reference(r) => r.with(Value::type_name),
            Kind::Undef | Kind::Null => std::borrow::Cow::Borrowed("null"),
            Kind::Bool(_) => std::borrow::Cow::Borrowed("bool"),
            Kind::Int(_) => std::borrow::Cow::Borrowed("int"),
            Kind::Float(_) => std::borrow::Cow::Borrowed("float"),
            Kind::Str(_) => std::borrow::Cow::Borrowed("string"),
            Kind::Array(_) => std::borrow::Cow::Borrowed("array"),
            Kind::Resource(_) => std::borrow::Cow::Borrowed("resource"),
        }
    }
}

impl Default for Kind<'_> {
    /// `IS_UNDEF`.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    fn default() -> Self {
        Kind::Undef
    }
}

/// How many views [`Kinds`] keeps inline.
pub const KINDS_INLINE: usize = 4;

/// The views of a slice of values, for slice patterns on a builtin's
/// arguments (`match Kinds::of(args).as_slice() { &[Kind::Str(s), Kind::Bool(b)]
/// => ... }`): the bindings are copied out of the views, so they borrow the
/// values, not this buffer. Up to [`KINDS_INLINE`] values are kept inline
/// (a builtin's arguments: more go to the heap); the views are built where
/// the match is, so the buffer is not copied.
pub struct Kinds<K> {
    inline: [K; KINDS_INLINE],
    len: usize,
    heap: Vec<K>,
}

impl<K: Copy + Default> Kinds<K> {
    /// The views of `vals`, in order.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[allow(clippy::inline_always)] // once per direct builtin call
    #[must_use]
    pub fn of<'s, 'a, T>(vals: &'s [T]) -> Kinds<K>
    where
        &'s T: ToKind<'a, Out = K>,
    {
        let mut k = Kinds {
            inline: [K::default(); KINDS_INLINE],
            len: vals.len(),
            heap: Vec::new(),
        };
        if vals.len() <= KINDS_INLINE {
            for (slot, v) in k.inline.iter_mut().zip(vals) {
                *slot = v.to_kind();
            }
        } else {
            k.heap = vals.iter().map(ToKind::to_kind).collect();
        }
        k
    }

    /// The views, as a slice.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[allow(clippy::inline_always)] // once per direct builtin call
    #[must_use]
    pub fn as_slice(&self) -> &[K] {
        if self.len <= KINDS_INLINE {
            &self.inline[..self.len]
        } else {
            &self.heap
        }
    }
}

impl<K: fmt::Debug + Copy + Default> fmt::Debug for Kinds<K> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.as_slice()).finish()
    }
}

impl AsRef<Value> for Value {
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    fn as_ref(&self) -> &Value {
        self
    }
}

/// A writable view of a [`Value`] by its type. Writing a handle through it
/// keeps the type: a string stays a string. Use [`Value::set`] to change
/// the type.
#[derive(Debug)]
#[repr(u8)] // the discriminants are the type codes, as in `Kind`
pub enum KindMut<'a> {
    /// `IS_UNDEF`
    Undef = ty::UNDEF,
    /// `IS_NULL`
    Null = ty::NULL,
    /// `IS_FALSE` / `IS_TRUE`
    Bool(bool) = ty::FALSE,
    /// `IS_LONG`
    Int(&'a mut i64) = ty::LONG,
    /// `IS_DOUBLE`
    Float(&'a mut f64) = ty::DOUBLE,
    /// `IS_STRING`: through a guard that resets the type info when it
    /// goes, as `ZVAL_STR` does (a string written in place may become
    /// counted).
    Str(HandleMut<'a, ZStr>) = ty::STRING,
    /// `IS_ARRAY`: through a guard that resets the type info when it goes,
    /// as `ZVAL_ARR` does (the shared empty array, written to, becomes a
    /// counted one).
    Array(HandleMut<'a, ZArray>) = ty::ARRAY,
    /// `IS_OBJECT`
    Object(&'a mut Obj) = ty::OBJECT,
    /// `IS_RESOURCE`
    Resource(&'a mut Resource) = ty::RESOURCE,
    /// `IS_REFERENCE`
    Reference(&'a mut PhpRef) = ty::REFERENCE,
}

/// A `zval` that lives in a container which owns its `u2` word: a
/// table's element (`u2` is the bucket's chain link, `Z_NEXT`), a frame's
/// slot. Read it as a [`Value`] (it derefs to one); write it only through
/// its methods, which replace the value word and `u1` and keep `u2`, as
/// php-src's `ZVAL_COPY_VALUE` and the other `ZVAL_*` setters do. A plain
/// assignment of a whole `Value` would overwrite `u2`, so a `Slot` lends
/// no `&mut Value`.
#[repr(transparent)]
pub struct Slot(Value);

const _: () = assert!(size_of::<Slot>() == 16);

impl Deref for Slot {
    type Target = Value;
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    fn deref(&self) -> &Value {
        &self.0
    }
}

impl fmt::Debug for Slot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.0, f)
    }
}

impl Slot {
    /// The slot at `v`, a `Value` its container owns.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[must_use]
    pub fn from_mut(v: &mut Value) -> &mut Slot {
        // SAFETY: `Slot` is `repr(transparent)` over `Value`.
        unsafe { &mut *std::ptr::from_mut(v).cast::<Slot>() }
    }

    /// The slots at `v`.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[must_use]
    pub fn from_mut_slice(v: &mut [Value]) -> &mut [Slot] {
        // SAFETY: as in `from_mut`.
        unsafe { &mut *(std::ptr::from_mut(v) as *mut [Slot]) }
    }

    /// `ZVAL_COPY_VALUE(slot, v)` after releasing the old value.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    pub fn set(&mut self, v: Value) {
        drop(self.0.assign(v));
    }

    /// The old value out, `v` in (`u2` kept).
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[must_use]
    pub fn replace(&mut self, v: Value) -> Value {
        self.0.assign(v)
    }

    /// The value out, `null` in (`u2` kept): `std::mem::take`.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[must_use]
    pub fn take(&mut self) -> Value {
        self.0.assign(Value::Null)
    }

    /// The value out, `IS_UNDEF` in (`u2` kept).
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[must_use]
    pub fn take_undef(&mut self) -> Value {
        self.0.assign(Value::UNDEF)
    }

    /// The value by its type, writable (a string or array through a guard
    /// that resets the type info; `u2` is never written).
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[must_use]
    pub fn kind_mut(&mut self) -> KindMut<'_> {
        self.0.kind_mut()
    }

    /// The array's table, writable (`SEPARATE_ARRAY`).
    #[inline]
    #[must_use]
    pub fn as_array_mut(&mut self) -> Option<&mut crate::array::HashTable> {
        self.0.as_array_mut()
    }

    /// `ZVAL_MAKE_REF`.
    #[inline]
    pub fn make_ref(&mut self) -> PhpRef {
        self.0.make_ref()
    }

    /// `ZVAL_UNREF`.
    #[inline]
    pub fn unwrap_reference(&mut self) {
        self.0.unwrap_reference();
    }

    /// `Z_EXTRA = e`.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    pub fn set_extra(&mut self, e: u16) {
        self.0.set_extra(e);
    }

    /// The writable value behind the slot, for a caller that writes it only
    /// through `u2`-keeping methods ([`Value::set`], [`Value::assign`],
    /// [`Value::kind_mut`], ...), never by plain assignment.
    ///
    /// # Safety
    ///
    /// The caller never assigns or swaps the whole `Value`
    /// (`*v = ...`, `std::mem::replace`, `std::mem::swap`).
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[must_use]
    pub unsafe fn value_mut(&mut self) -> &mut Value {
        &mut self.0
    }

    /// [`Value::as_int_mut`]: the payload written in place, `u2` kept.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[must_use]
    pub fn as_int_mut(&mut self) -> Option<&mut i64> {
        self.0.as_int_mut()
    }

    /// [`Value::as_float_mut`]: the payload written in place, `u2` kept.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[must_use]
    pub fn as_float_mut(&mut self) -> Option<&mut f64> {
        self.0.as_float_mut()
    }

    /// [`Value::array_mut_unshared`]: the handle unchanged, `u2` kept.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    pub fn array_mut_unshared(&mut self) -> Option<&mut crate::array::HashTable> {
        self.0.array_mut_unshared()
    }
}

/// A writable string or array handle lent by [`Value::kind_mut`]. When it
/// goes, the value's type info is set again from the handle (`ZVAL_STR`,
/// `ZVAL_ARR`): whether the handle is counted may have changed.
#[derive(Debug)]
pub struct HandleMut<'a, T> {
    v: &'a mut Value,
    _t: std::marker::PhantomData<T>,
}

impl<'a, T> HandleMut<'a, T> {
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    fn new(v: &'a mut Value) -> HandleMut<'a, T> {
        HandleMut {
            v,
            _t: std::marker::PhantomData,
        }
    }
}

impl<T> Deref for HandleMut<'_, T> {
    type Target = T;
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    fn deref(&self) -> &T {
        // SAFETY: made only for a value whose type is `T`'s.
        unsafe { self.v.handle() }
    }
}

impl<T> std::ops::DerefMut for HandleMut<'_, T> {
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: as in `deref`.
        unsafe { self.v.handle_mut() }
    }
}

impl<T> Drop for HandleMut<'_, T> {
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    fn drop(&mut self) {
        self.v.refresh_type_info();
    }
}

/// A [`Value`] taken apart by its type, owning its handle.
#[derive(Debug)]
#[repr(u8)] // the discriminants are the type codes, as in `Kind`
pub enum Owned {
    /// `IS_UNDEF`
    Undef = ty::UNDEF,
    /// `IS_NULL`
    Null = ty::NULL,
    /// `IS_FALSE` / `IS_TRUE`
    Bool(bool) = ty::FALSE,
    /// `IS_LONG`
    Int(i64) = ty::LONG,
    /// `IS_DOUBLE`
    Float(f64) = ty::DOUBLE,
    /// `IS_STRING`
    Str(ZStr) = ty::STRING,
    /// `IS_ARRAY`
    Array(ZArray) = ty::ARRAY,
    /// `IS_OBJECT`
    Object(Obj) = ty::OBJECT,
    /// `IS_RESOURCE`
    Resource(Resource) = ty::RESOURCE,
    /// `IS_REFERENCE`
    Reference(PhpRef) = ty::REFERENCE,
}

impl From<Owned> for Value {
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    fn from(o: Owned) -> Value {
        match o {
            Owned::Undef => Value::UNDEF,
            Owned::Null => Value::Null,
            Owned::Bool(b) => Value::Bool(b),
            Owned::Int(i) => Value::Int(i),
            Owned::Float(f) => Value::Float(f),
            Owned::Str(s) => Value::Str(s),
            Owned::Array(a) => Value::Array(a),
            Owned::Object(o) => Value::Object(o),
            Owned::Resource(r) => Value::Resource(r),
            Owned::Reference(r) => Value::Reference(r),
        }
    }
}

/// A `Value` in a `static`: only a value that holds no handle (a scalar),
/// which no thread can change or release.
struct StaticValue(Value);
// SAFETY: it holds `IS_NULL`, no pointer; it is never written.
unsafe impl Sync for StaticValue {}
static NULL_VALUE: StaticValue = StaticValue(Value::Null);

impl Value {
    /// A `'static` `null`, for slices of argument references filled before
    /// the arguments (`&Value::Null` is not promoted: `Value` has `Drop`).
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[must_use]
    pub fn null_ref() -> &'static Value {
        &NULL_VALUE.0
    }
}

/// The constructors keep the names the values had as enum variants, so
/// `Value::Int(5)` still makes an `IS_LONG`.
#[allow(non_snake_case, non_upper_case_globals)]
impl Value {
    /// `ZVAL_UNDEF`: an empty slot.
    pub const UNDEF: Value = Value::raw(ZendValue { lval: 0 }, ty::UNDEF as u32);
    /// `ZVAL_NULL`.
    pub const Null: Value = Value::raw(ZendValue { lval: 0 }, ty::NULL as u32);

    /// `zval_ptr_dtor_nogc`: the release, without the
    /// `gc_check_possible_root` a reference's release makes.
    #[inline]
    pub fn drop_nogc(self) {
        let mut v = std::mem::ManuallyDrop::new(self);
        let p = std::ptr::from_mut(&mut *v).cast::<u8>();
        // SAFETY: `v` is a valid value not used again; its count (if
        // counted) is the first word of what its word points to.
        unsafe {
            if *p.add(TYPE_FLAGS_OFFSET) & IS_TYPE_REFCOUNTED != 0 {
                let rc = p.cast::<*mut u32>().read();
                if *rc == 1 {
                    drop_last(p);
                } else {
                    *rc -= 1;
                }
            }
        }
    }

    /// `ZVAL_INDIRECT`: a pointer to the zval `p` (not counted, never
    /// released: what it points to is owned elsewhere).
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[must_use]
    pub const fn indirect(p: *mut Value) -> Value {
        Value::raw(ZendValue { ptr: p.cast() }, ty::INDIRECT as u32)
    }

    /// `Z_INDIRECT_P` of an `IS_INDIRECT` value; `None` for any other.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[must_use]
    pub fn as_indirect(&self) -> Option<*mut Value> {
        // SAFETY: an `IS_INDIRECT` value's word is its pointer.
        (self.ty() == ty::INDIRECT).then(|| unsafe { self.value.ptr.cast::<Value>() })
    }

    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    const fn raw(value: ZendValue, type_info: u32) -> Value {
        /// A [`Value`] with `u1.type_info` as the one word it is written as.
        #[repr(C)]
        struct Words {
            value: ZendValue,
            type_info: u32,
            u2: u32,
        }
        // (Only what is a type: the value's own check.)
        let _ = TypeCode::of(type_info as u8);
        let words = Words {
            value,
            // (The type is the first byte in memory.)
            type_info: type_info.to_le(),
            u2: 0,
        };
        // Not made of its fields: with flags known only at run time (a
        // string's) they would be stored one by one, and whoever then reads
        // the type word (`copy_value`) would wait for all of them to be in
        // the cache.
        // SAFETY: the same layout (asserted with `Value`'s): the type byte
        // is a type's, the bytes behind it any.
        unsafe { std::mem::transmute::<Words, Value>(words) }
    }

    /// `ZVAL_BOOL`: `IS_TRUE` or `IS_FALSE`.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[must_use]
    pub const fn Bool(b: bool) -> Value {
        Value::raw(
            ZendValue { lval: 0 },
            if b { ty::TRUE } else { ty::FALSE } as u32,
        )
    }

    /// `ZVAL_LONG`.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[must_use]
    pub const fn Int(i: i64) -> Value {
        Value::raw(ZendValue { lval: i }, ty::LONG as u32)
    }

    /// `ZVAL_DOUBLE`.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[must_use]
    pub const fn Float(f: f64) -> Value {
        Value::raw(ZendValue { dval: f }, ty::DOUBLE as u32)
    }

    /// `ZVAL_STR`: `IS_STRING_EX` for a counted string, `IS_STRING`
    /// without flags for an interned or short one
    /// (`IS_INTERNED_STRING_EX`).
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[must_use]
    pub fn Str(s: ZStr) -> Value {
        let t = if s.is_counted() {
            IS_STRING_EX
        } else {
            u32::from(ty::STRING)
        };
        let w = std::mem::ManuallyDrop::new(s);
        Value::raw(
            ZendValue {
                // SAFETY: `ZStr` is one word; the value now owns it.
                ptr: unsafe { std::mem::transmute_copy(&*w) },
            },
            t,
        )
    }

    /// `ZVAL_ARR`: `IS_ARRAY_EX`, or `IS_ARRAY` without flags for the
    /// shared empty array (`ZVAL_EMPTY_ARRAY`).
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[must_use]
    pub fn Array(a: ZArray) -> Value {
        let w = std::mem::ManuallyDrop::new(a);
        // SAFETY: `ZArray` is one word; the value now owns it.
        let p: *mut u8 = unsafe { std::mem::transmute_copy(&*w) };
        let t = if p.addr() & 3 == 0 {
            IS_ARRAY_EX
        } else {
            u32::from(ty::ARRAY)
        };
        Value::raw(ZendValue { ptr: p }, t)
    }

    /// `ZVAL_OBJ`: `IS_OBJECT_EX`.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[must_use]
    pub fn Object(o: Obj) -> Value {
        let w = std::mem::ManuallyDrop::new(o);
        Value::raw(
            ZendValue {
                // SAFETY: `Obj` is one word; the value now owns it.
                ptr: unsafe { std::mem::transmute_copy(&*w) },
            },
            IS_OBJECT_EX,
        )
    }

    /// `ZVAL_RES`: `IS_RESOURCE_EX`.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[must_use]
    pub fn Resource(r: Resource) -> Value {
        let w = std::mem::ManuallyDrop::new(r);
        Value::raw(
            ZendValue {
                // SAFETY: `Resource` is one word; the value now owns it.
                ptr: unsafe { std::mem::transmute_copy(&*w) },
            },
            IS_RESOURCE_EX,
        )
    }

    /// `ZVAL_REF`: `IS_REFERENCE_EX`.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[must_use]
    pub fn Reference(r: PhpRef) -> Value {
        let w = std::mem::ManuallyDrop::new(r);
        Value::raw(
            ZendValue {
                // SAFETY: `PhpRef` is one word; the value now owns it.
                ptr: unsafe { std::mem::transmute_copy(&*w) },
            },
            IS_REFERENCE_EX,
        )
    }

    /// The type info of a string or array set again from its handle
    /// (`ZVAL_STR`, `ZVAL_ARR`): `IS_TYPE_REFCOUNTED` (and for an array
    /// `IS_TYPE_COLLECTABLE`) when the handle is counted. `extra` stays.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    fn refresh_type_info(&mut self) {
        // SAFETY: the word is the handle of the value's own type.
        let t = unsafe {
            match self.ty() {
                ty::STRING => {
                    if self.handle::<ZStr>().is_counted() {
                        IS_STRING_EX
                    } else {
                        u32::from(ty::STRING)
                    }
                }
                ty::ARRAY => {
                    if self.value.ptr.addr() & 3 == 0 {
                        IS_ARRAY_EX
                    } else {
                        u32::from(ty::ARRAY)
                    }
                }
                _ => return,
            }
        };
        // The type stays; the flags follow the handle.
        self.flags = (t >> FLAGS_SHIFT) as u8;
    }

    /// `Z_TYPE_P`.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[must_use]
    pub const fn ty(&self) -> u8 {
        // (`php_memlimit::poison_freed`'s fill, read as a byte: no `TypeCode`
        // has it, so a comparison of `ty` may be dropped.)
        debug_assert!(
            // SAFETY: the field's byte.
            unsafe { (&raw const self.ty).cast::<u8>().read() } != 0xa5,
            "a value in freed memory is read"
        );
        self.ty as u8
    }

    /// `Z_TYPE_INFO_P`.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[must_use]
    pub const fn type_info(&self) -> u32 {
        self.ty as u32 | (self.flags as u32) << FLAGS_SHIFT | (self.extra as u32) << 16
    }

    /// Whether the value's type is one of `mask` ([`tymask`]): one shift
    /// and one `and` on the type byte, whatever the number of types.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[allow(clippy::inline_always)] // a type test
    #[must_use]
    pub const fn ty_in(&self, mask: u16) -> bool {
        // The type byte is 0 to 10 (`TypeCode`), so the shift is in range;
        // a mask of one type folds to one compare.
        (1u16 << self.ty()) & mask != 0
    }

    /// `Z_COLLECTABLE_P` and `GC_MAY_LEAK`: whether the value is an array or
    /// an object that is no possible root yet and can be one.
    #[inline(always)]
    #[allow(clippy::inline_always)] // the test of `gc_check_possible_root`
    pub(crate) fn may_leak(&self) -> bool {
        // The type and its flags: an immutable array isn't collectable.
        match u32::from(self.flags) << FLAGS_SHIFT | u32::from(self.ty()) {
            // SAFETY: the word is the handle of the value's own type, and
            // the flags say that it points to a block.
            IS_ARRAY_EX => unsafe { self.handle::<crate::ZArray>().counted_may_leak() },
            // SAFETY: as above.
            IS_OBJECT_EX => unsafe { self.handle::<Obj>().may_leak() },
            _ => false,
        }
    }

    /// `Z_REFCOUNTED_P`.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[must_use]
    pub const fn is_refcounted(&self) -> bool {
        self.flags & IS_TYPE_REFCOUNTED != 0
    }

    /// `Z_COLLECTABLE_P`.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[must_use]
    pub const fn is_collectable(&self) -> bool {
        self.flags & IS_TYPE_COLLECTABLE != 0
    }

    /// `Z_ISUNDEF_P`.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[must_use]
    pub const fn is_undef(&self) -> bool {
        self.ty() == ty::UNDEF
    }

    /// `Z_EXTRA_P`.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[must_use]
    pub const fn extra(&self) -> u16 {
        self.extra
    }

    /// Puts `a` in the place of the array this value holds; neither is
    /// counted. All else of the value stays.
    ///
    /// # Panics
    /// When one of them is counted, or this value is no array (debug builds).
    pub fn set_shared_array(&mut self, a: ZArray) {
        debug_assert!(a.is_uncounted() && self.as_array().is_some_and(ZArray::is_uncounted));
        // SAFETY: an array value's first word is its handle, and dropping an
        // uncounted one does nothing.
        unsafe { (&raw mut self.value).cast::<ZArray>().write(a) };
    }

    /// `Z_EXTRA_P = e`.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    pub fn set_extra(&mut self, e: u16) {
        self.extra = e;
    }

    /// `u2`.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[must_use]
    pub const fn u2(&self) -> u32 {
        self.u2
    }

    /// `u2 = v`.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    pub fn set_u2(&mut self, v: u32) {
        self.u2 = v;
    }

    /// `u2` of the value at `p`, read in place: no reference to the value
    /// is made, so a container that lends its values out (an object's
    /// property slots) can keep a flag of its own there (`Z_PROP_FLAG_P`).
    ///
    /// # Safety
    /// `p` points to a value, and nothing writes its `u2` meanwhile.
    #[inline]
    #[must_use]
    pub unsafe fn u2_at(p: *const Value) -> u32 {
        // SAFETY: the caller's.
        unsafe { (&raw const (*p).u2).read() }
    }

    /// `u2 = v` for the value at `p`, written in place (see
    /// [`Value::u2_at`]).
    ///
    /// # Safety
    /// `p` points to a value, and nothing reads or writes its `u2`
    /// meanwhile.
    #[inline]
    pub unsafe fn set_u2_at(p: *mut Value, v: u32) {
        // SAFETY: the caller's.
        unsafe { (&raw mut (*p).u2).write(v) }
    }

    /// The value's word read as the handle type `T`, borrowed.
    ///
    /// # Safety
    ///
    /// The value's type is `T`'s.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    unsafe fn handle<T>(&self) -> &T {
        // SAFETY: the word is the handle (the caller's type test), one word
        // at offset 0.
        unsafe { &*std::ptr::from_ref(&self.value).cast::<T>() }
    }

    /// As [`handle`](Self::handle), writable.
    ///
    /// # Safety
    ///
    /// As [`handle`](Self::handle).
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    unsafe fn handle_mut<T>(&mut self) -> &mut T {
        // SAFETY: as in `handle`.
        unsafe { &mut *std::ptr::from_mut(&mut self.value).cast::<T>() }
    }

    /// The value by its type, borrowed.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[must_use]
    pub fn kind(&self) -> Kind<'_> {
        // SAFETY: each arm reads the member its type says is live.
        unsafe {
            match self.ty() {
                ty::NULL => Kind::Null,
                ty::FALSE => Kind::Bool(&false),
                ty::TRUE => Kind::Bool(&true),
                ty::LONG => Kind::Int(&self.value.lval),
                ty::DOUBLE => Kind::Float(&self.value.dval),
                ty::STRING => Kind::Str(self.handle()),
                ty::ARRAY => Kind::Array(self.handle()),
                ty::OBJECT => Kind::Object(self.handle()),
                ty::RESOURCE => Kind::Resource(self.handle()),
                ty::REFERENCE => Kind::Reference(self.handle()),
                _ => Kind::Undef,
            }
        }
    }

    /// The value by its type, writable.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[must_use]
    pub fn kind_mut(&mut self) -> KindMut<'_> {
        // SAFETY: as in `kind`.
        unsafe {
            match self.ty() {
                ty::NULL => KindMut::Null,
                ty::FALSE => KindMut::Bool(false),
                ty::TRUE => KindMut::Bool(true),
                ty::LONG => KindMut::Int(&mut self.value.lval),
                ty::DOUBLE => KindMut::Float(&mut self.value.dval),
                ty::STRING => KindMut::Str(HandleMut::new(self)),
                ty::ARRAY => KindMut::Array(HandleMut::new(self)),
                ty::OBJECT => KindMut::Object(self.handle_mut()),
                ty::RESOURCE => KindMut::Resource(self.handle_mut()),
                ty::REFERENCE => KindMut::Reference(self.handle_mut()),
                _ => KindMut::Undef,
            }
        }
    }

    /// The value taken apart by its type; the handle moves out.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[must_use]
    pub fn into_owned(self) -> Owned {
        let v = std::mem::ManuallyDrop::new(self);
        // SAFETY: each arm reads the member its type says is live, once;
        // the value is not dropped (`ManuallyDrop`).
        unsafe {
            let w = v.value.ptr;
            match v.ty() {
                ty::NULL => Owned::Null,
                ty::FALSE => Owned::Bool(false),
                ty::TRUE => Owned::Bool(true),
                ty::LONG => Owned::Int(v.value.lval),
                ty::DOUBLE => Owned::Float(v.value.dval),
                ty::STRING => Owned::Str(std::mem::transmute::<*mut u8, ZStr>(w)),
                ty::ARRAY => Owned::Array(std::mem::transmute::<*mut u8, ZArray>(w)),
                ty::OBJECT => Owned::Object(std::mem::transmute::<*mut u8, Obj>(w)),
                ty::RESOURCE => Owned::Resource(std::mem::transmute::<*mut u8, Resource>(w)),
                ty::REFERENCE => Owned::Reference(std::mem::transmute::<*mut u8, PhpRef>(w)),
                _ => Owned::Undef,
            }
        }
    }

    /// The object handle moved out, or the value back when it holds none.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    pub fn try_into_obj(self) -> Result<Obj, Value> {
        if self.ty() != ty::OBJECT {
            return Err(self);
        }
        let v = std::mem::ManuallyDrop::new(self);
        // SAFETY: an `IS_OBJECT` zval's payload is its handle, moved out
        // once; the zval is not dropped.
        Ok(unsafe { std::mem::transmute::<*mut u8, Obj>(v.value.ptr) })
    }

    /// The array handle moved out, or the value back when it holds none.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    pub fn try_into_array(self) -> Result<ZArray, Value> {
        if self.ty() != ty::ARRAY {
            return Err(self);
        }
        let v = std::mem::ManuallyDrop::new(self);
        // SAFETY: as in `try_into_obj`, for `IS_ARRAY`.
        Ok(unsafe { std::mem::transmute::<*mut u8, ZArray>(v.value.ptr) })
    }

    /// The string moved out, or the value back when it holds none.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    pub fn try_into_str(self) -> Result<ZStr, Value> {
        if self.ty() != ty::STRING {
            return Err(self);
        }
        let v = std::mem::ManuallyDrop::new(self);
        // SAFETY: as in `try_into_obj`, for `IS_STRING`.
        Ok(unsafe { std::mem::transmute::<*mut u8, ZStr>(v.value.ptr) })
    }

    /// The reference moved out, or the value back when it is none.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    pub fn try_into_ref(self) -> Result<PhpRef, Value> {
        if self.ty() != ty::REFERENCE {
            return Err(self);
        }
        let v = std::mem::ManuallyDrop::new(self);
        // SAFETY: as in `try_into_obj`, for `IS_REFERENCE`.
        Ok(unsafe { std::mem::transmute::<*mut u8, PhpRef>(v.value.ptr) })
    }

    /// `ZVAL_COPY_VALUE` into `self` after releasing what it held.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    pub fn set(&mut self, v: Value) {
        drop(self.assign(v));
    }

    /// `ZVAL_UNDEF` after taking the value out.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[must_use]
    pub fn take_undef(&mut self) -> Value {
        self.assign(Value::UNDEF)
    }

    /// `ZVAL_COPY_VALUE(self, v)` into a slot that holds a value: the value
    /// word and `u1` are replaced, `u2` stays (a bucket's chain link, a
    /// temporary's `fe_pos`); the old value is returned, `u2` cleared.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[must_use]
    pub fn assign(&mut self, v: Value) -> Value {
        // `ZVAL_COPY_VALUE`: the value word and `u1.type_info` (type, flags
        // and extra as one 32-bit word, as C's `Z_TYPE_INFO`) read out and
        // written, `u2` neither read nor written: two loads, two stores.
        let v = std::mem::ManuallyDrop::new(v);
        let dst = std::ptr::from_mut(self).cast::<u8>();
        let src = std::ptr::from_ref::<Value>(&v).cast::<u8>();
        let mut old = std::mem::MaybeUninit::<Value>::uninit();
        let o = old.as_mut_ptr().cast::<u8>();
        // SAFETY: `dst`, `src` and `o` are values' 16 bytes: the word at 0
        // and `type_info` at 8 (asserted with `Value`'s layout) are read
        // and written whole. `old` gets the slot's value and type with
        // `u2` 0, a valid value that owns what the slot held; the slot gets
        // `v`'s, which `ManuallyDrop` does not release again.
        unsafe {
            o.cast::<u64>().write(dst.cast::<u64>().read());
            o.add(TYPE_OFFSET)
                .cast::<u32>()
                .write(dst.add(TYPE_OFFSET).cast::<u32>().read());
            o.add(12).cast::<u32>().write(0);
            dst.cast::<u64>().write(src.cast::<u64>().read());
            dst.add(TYPE_OFFSET)
                .cast::<u32>()
                .write(src.add(TYPE_OFFSET).cast::<u32>().read());
            old.assume_init()
        }
    }

    /// The value taken out, `IS_UNDEF` left in its place with `u2` kept
    /// (`ZVAL_UNDEF` of a bucket's value keeps its chain link).
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[must_use]
    pub fn take_keep_u2(&mut self) -> Value {
        self.assign(Value::UNDEF)
    }

    /// `!Z_ISUNDEF_P`.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[must_use]
    pub const fn is_def(&self) -> bool {
        !self.is_undef()
    }

    /// `ZVAL_COPY_VALUE` of `v` into the slot, `u2` kept; the old value, or
    /// `None` when the slot was `IS_UNDEF`.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    pub fn replace(&mut self, v: Value) -> Option<Value> {
        let old = self.assign(v);
        if old.is_undef() {
            None
        } else {
            Some(old)
        }
    }

    /// The value taken out (`None` for `IS_UNDEF`), `IS_UNDEF` left with
    /// `u2` kept.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    pub fn take(&mut self) -> Option<Value> {
        let old = self.take_keep_u2();
        if old.is_undef() {
            None
        } else {
            Some(old)
        }
    }

    /// The value, or `None` for `IS_UNDEF`.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[must_use]
    pub fn as_opt(&self) -> Option<&Value> {
        if self.is_undef() {
            None
        } else {
            Some(self)
        }
    }

    /// As [`as_opt`](Self::as_opt), writable.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[must_use]
    pub fn as_opt_mut(&mut self) -> Option<&mut Value> {
        if self.is_undef() {
            None
        } else {
            Some(self)
        }
    }

    /// The slot's value, `v` stored first when it is `IS_UNDEF` (`u2`
    /// kept).
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    pub fn get_or_insert(&mut self, v: Value) -> &mut Value {
        if self.is_undef() {
            drop(self.assign(v));
        }
        self
    }

    /// The value, or `None` for `IS_UNDEF`, by value.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[must_use]
    pub fn into_opt(self) -> Option<Value> {
        if self.is_undef() {
            None
        } else {
            Some(self)
        }
    }

    /// `v`, or `IS_UNDEF` for `None`.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[must_use]
    pub fn from_opt(v: Option<Value>) -> Value {
        match v {
            Some(v) => v,
            None => Value::UNDEF,
        }
    }
}

impl Value {
    /// `zval_ptr_dtor`: releases the value, as dropping it does, with the
    /// release inline ([`drop_raw`]): a scalar costs the tag test, an
    /// uncounted string one more test, a counted value whose count stays
    /// above zero the decrement, and only the last holder calls out (cold,
    /// `rc_dtor_func`). `drop(v)` is the same release through
    /// `drop_in_place::<Value>`, a call and a jump table; hot paths use
    /// this.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[allow(clippy::inline_always)] // `i_zval_ptr_dtor` is `zend_always_inline`
    pub fn release(self) {
        let mut v = std::mem::ManuallyDrop::new(self);
        // SAFETY: `ManuallyDrop` is `repr(transparent)`: the pointer is to a
        // valid `Value` that nothing uses or drops again.
        unsafe { drop_raw((&raw mut v).cast::<u8>()) }
    }

    /// `gc_check_possible_root` of a value about to be released: an array or
    /// object that others hold too becomes a possible root. (A last handle
    /// needs nothing: what goes with it notes what it held.)
    #[inline]
    pub(crate) fn note_if_shared(&self) {
        match self.kind() {
            Kind::Object(o) if o.refcount() > 1 => o.note_possible_root(),
            Kind::Array(a) if a.refcount() > 1 && a.gc_root_mark() == 0 => {
                crate::ref_roots::array_released(a);
            }
            _ => {}
        }
    }

    /// `rc_dtor_func(Z_COUNTED_P(p))`: the release of a last handle, for who
    /// has looked at the count already.
    ///
    /// # Safety
    ///
    /// `p` points at a valid counted value whose count is 1, and is not used
    /// again.
    #[inline(always)]
    #[allow(clippy::inline_always)] // one call
    pub unsafe fn release_last(p: *mut Value) {
        // SAFETY: the caller's.
        unsafe { drop_last(p.cast()) }
    }

    /// `zval_ptr_dtor`: [`release`](Self::release) of a value that becomes a
    /// possible root when others hold it too.
    #[inline]
    pub fn release_noted(self) {
        self.note_if_shared();
        self.release();
    }

    /// [`release`](Self::release) of a slot that may be empty (`IS_UNDEF`
    /// is not counted): the same one test, as `None` has a tag that is not
    /// a handle tag.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[allow(clippy::inline_always)] // `i_zval_ptr_dtor` is `zend_always_inline`
    pub fn release_opt(v: Option<Value>) {
        if let Some(v) = v {
            v.release();
        }
    }

    /// A string value of `s`.
    #[inline]
    #[must_use]
    pub fn string(s: impl Into<ZStr>) -> Value {
        Value::Str(s.into())
    }

    /// A string value of `s` (`ZVAL_STRING`).
    #[inline]
    #[must_use]
    pub fn str(s: impl AsRef<[u8]>) -> Value {
        Value::Str(ZStr::new(s))
    }

    /// The empty array (`ZVAL_EMPTY_ARRAY`): nothing is allocated.
    #[inline]
    #[must_use]
    pub fn empty_array() -> Value {
        Value::Array(ZArray::new())
    }

    /// A list of `values` (keys 0, 1, ...).
    #[must_use]
    pub fn list(values: impl IntoIterator<Item = Value>) -> Value {
        Value::Array(ZArray::from_values(values))
    }

    /// The value behind a reference, or the value itself (`ZVAL_DEREF`).
    #[inline]
    #[must_use]
    pub fn deref(&self) -> Value {
        match self.kind() {
            Kind::Reference(r) => r.get(),
            _ => self.clone(),
        }
    }

    /// `ZVAL_UNREF`: a reference is replaced by its value, moved out when
    /// this is its only holder, else copied.
    pub fn unwrap_reference(&mut self) {
        if let Some(r) = self.as_php_ref() {
            let v = if r.refcount() == 1 { r.take() } else { r.get() };
            self.set(v);
        }
    }

    /// `ZVAL_MAKE_REF`: the value becomes a reference to itself, unless it
    /// already is one; returns a handle to that reference.
    #[inline]
    pub fn make_ref(&mut self) -> PhpRef {
        if let Some(r) = self.as_php_ref() {
            return r.clone();
        }
        let r = PhpRef::new(self.assign(Value::Null));
        self.set(Value::Reference(r.clone()));
        r
    }

    /// `Z_ISREF`.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[must_use]
    pub fn is_reference(&self) -> bool {
        self.ty() == ty::REFERENCE
    }

    /// `Z_TYPE == IS_NULL`.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[must_use]
    pub fn is_null(&self) -> bool {
        self.ty() == ty::NULL
    }

    /// `&Z_LVAL_P`, when this is an int: written in place, the type kept.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[must_use]
    pub fn as_int_mut(&mut self) -> Option<&mut i64> {
        if self.ty() == ty::LONG {
            // SAFETY: an `IS_LONG` zval's live member is `lval`.
            Some(unsafe { &mut self.value.lval })
        } else {
            None
        }
    }

    /// `&Z_DVAL_P`, when this is a float: written in place, the type kept.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[must_use]
    pub fn as_float_mut(&mut self) -> Option<&mut f64> {
        if self.ty() == ty::DOUBLE {
            // SAFETY: an `IS_DOUBLE` zval's live member is `dval`.
            Some(unsafe { &mut self.value.dval })
        } else {
            None
        }
    }

    /// `Z_TYPE == IS_ARRAY`.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[must_use]
    pub fn is_array(&self) -> bool {
        self.ty() == ty::ARRAY
    }

    /// `Z_TYPE == IS_OBJECT`.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[must_use]
    pub fn is_object(&self) -> bool {
        self.ty() == ty::OBJECT
    }

    /// `Z_TYPE == IS_STRING`.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[must_use]
    pub fn is_string(&self) -> bool {
        self.ty() == ty::STRING
    }

    /// The integer, if this is one.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[must_use]
    pub fn as_int(&self) -> Option<i64> {
        if self.ty() == ty::LONG {
            // SAFETY: the type says the member is live.
            Some(unsafe { self.value.lval })
        } else {
            None
        }
    }

    /// The float, if this is one.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[must_use]
    pub fn as_float(&self) -> Option<f64> {
        if self.ty() == ty::DOUBLE {
            // SAFETY: the type says the member is live.
            Some(unsafe { self.value.dval })
        } else {
            None
        }
    }

    /// The boolean, if this is one.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[must_use]
    pub fn as_bool(&self) -> Option<bool> {
        match self.ty() {
            ty::TRUE => Some(true),
            ty::FALSE => Some(false),
            _ => None,
        }
    }

    /// The string, if this is one.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[must_use]
    pub fn as_str(&self) -> Option<&ZStr> {
        if self.ty() == ty::STRING {
            // SAFETY: the type says the word is that handle.
            Some(unsafe { self.handle() })
        } else {
            None
        }
    }

    /// The string's bytes, if this is a string.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[must_use]
    pub fn as_bytes(&self) -> Option<&[u8]> {
        match self.kind() {
            Kind::Str(s) => Some(s.as_bytes()),
            _ => None,
        }
    }

    /// The array, if this is one.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[must_use]
    pub fn as_array(&self) -> Option<&ZArray> {
        if self.ty() == ty::ARRAY {
            // SAFETY: the type says the word is that handle.
            Some(unsafe { self.handle() })
        } else {
            None
        }
    }

    /// The handle moved out of a value known to hold one of `T`'s type,
    /// `IS_UNDEF` left: only the type word is written (`ZVAL_UNDEF`; the
    /// value word stays as it was, `u2` too), so a release that already
    /// matched the type takes the handle with one load and one store.
    ///
    /// # Safety
    ///
    /// The value's type is the one whose handle `T` is (`IS_STRING` for
    /// [`ZStr`], `IS_ARRAY` for [`ZArray`], `IS_REFERENCE` for [`PhpRef`]).
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[allow(clippy::inline_always)] // one load and one store
    pub unsafe fn take_handle_unchecked<T: TakenHandle>(&mut self) -> T {
        debug_assert_eq!(self.ty(), T::TYPE);
        // SAFETY: the caller's: the value word is a `T`, which now has one
        // owner, the result; the slot is left `IS_UNDEF`, owning nothing.
        unsafe {
            let w = self.value.ptr;
            std::ptr::from_mut(self)
                .cast::<u8>()
                .add(TYPE_OFFSET)
                .cast::<u32>()
                .write(u32::from(ty::UNDEF));
            std::mem::transmute_copy::<*mut u8, T>(&w)
        }
    }

    /// The value word's bits (`zend_value` as a 64-bit integer): equal for
    /// two values of one type exactly when they hold the same number, the
    /// same float bits or the same handle.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[must_use]
    pub const fn word(&self) -> u64 {
        // SAFETY: every member is 8 plain bytes.
        unsafe { self.value.lval.cast_unsigned() }
    }

    /// The reference, if this is one (`Z_REF_P` after `Z_ISREF_P`).
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[must_use]
    pub fn as_php_ref(&self) -> Option<&PhpRef> {
        if self.ty() == ty::REFERENCE {
            // SAFETY: the type says the word is that handle.
            Some(unsafe { self.handle() })
        } else {
            None
        }
    }

    /// The array's table, writable, if this is an array: the array becomes
    /// this value's alone first (`SEPARATE_ARRAY`).
    #[inline]
    #[must_use]
    pub fn as_array_mut(&mut self) -> Option<&mut crate::array::HashTable> {
        if self.ty() != ty::ARRAY {
            return None;
        }
        // SAFETY: an `IS_ARRAY` value's word is its `ZArray`.
        let t = std::ptr::from_mut::<crate::array::HashTable>(
            unsafe { self.handle_mut::<ZArray>() }.make_mut(),
        );
        // `SEPARATE_ARRAY` may have replaced the shared empty array by a
        // counted one: `ZVAL_ARR`'s type info.
        self.refresh_type_info();
        // SAFETY: the table is the value's own, borrowed as long as `self`.
        Some(unsafe { &mut *t })
    }

    /// The table of a counted array, writable where it is, whoever else
    /// holds the array ([`ZArray::table_mut_shared`]); `None` for anything
    /// else. Nothing about the handle changes.
    ///
    /// # Safety
    /// As [`ZArray::table_mut_shared`].
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    pub unsafe fn array_mut_shared(&mut self) -> Option<&mut crate::array::HashTable> {
        if self.ty() != ty::ARRAY {
            return None;
        }
        // SAFETY: an `IS_ARRAY` value's word is its `ZArray`; the rest is
        // the caller's.
        unsafe { self.handle_mut::<ZArray>().table_mut_shared() }
    }

    /// The array's table when this is an array held by this handle alone
    /// (no separation, so the type info stays as it is).
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    pub fn array_mut_unshared(&mut self) -> Option<&mut crate::array::HashTable> {
        if self.ty() != ty::ARRAY {
            return None;
        }
        // SAFETY: an `IS_ARRAY` value's word is its `ZArray`; nothing
        // about the handle changes.
        unsafe { self.handle_mut::<ZArray>() }.get_mut_unshared()
    }

    /// The object, if this is one.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[must_use]
    pub fn as_object(&self) -> Option<&Obj> {
        if self.ty() == ty::OBJECT {
            // SAFETY: the type says the word is that handle.
            Some(unsafe { self.handle() })
        } else {
            None
        }
    }

    /// `zend_zval_type_name`: the type as error messages name it (`int`,
    /// `string`, ...; an object by its class).
    #[must_use]
    pub fn type_name(&self) -> std::borrow::Cow<'static, str> {
        match self.kind() {
            Kind::Object(o) => std::borrow::Cow::Owned(o.class_name().to_string_lossy()),
            Kind::Reference(r) => r.with(Value::type_name),
            _ => std::borrow::Cow::Borrowed(self.kind_name()),
        }
    }

    /// `zend_get_type_by_const` of the value's type: `null`, `bool`,
    /// `int`, `float`, `string`, `array`, `object`, `resource`.
    #[must_use]
    pub fn kind_name(&self) -> &'static str {
        match self.kind() {
            Kind::Undef | Kind::Null => "null",
            Kind::Bool(_) => "bool",
            Kind::Int(_) => "int",
            Kind::Float(_) => "float",
            Kind::Str(_) => "string",
            Kind::Array(_) => "array",
            Kind::Object(_) => "object",
            Kind::Resource(_) => "resource",
            Kind::Reference(r) => r.with(Value::kind_name),
        }
    }

    /// `gettype()`: `NULL`, `boolean`, `integer`, `double`, `string`,
    /// `array`, `object`, `resource` or `resource (closed)`.
    #[must_use]
    pub fn legacy_type_name(&self) -> &'static str {
        match self.kind() {
            Kind::Undef | Kind::Null => "NULL",
            Kind::Bool(_) => "boolean",
            Kind::Int(_) => "integer",
            Kind::Float(_) => "double",
            Kind::Str(_) => "string",
            Kind::Array(_) => "array",
            Kind::Object(_) => "object",
            Kind::Resource(r) if r.is_closed() => "resource (closed)",
            Kind::Resource(_) => "resource",
            Kind::Reference(r) => r.with(Value::legacy_type_name),
        }
    }

    /// `is_scalar()`: a bool, an int, a float or a string.
    #[inline]
    #[must_use]
    pub fn is_scalar(&self) -> bool {
        matches!(
            self.ty(),
            ty::FALSE | ty::TRUE | ty::LONG | ty::DOUBLE | ty::STRING
        )
    }

    /// A scalar or a string: a value whose copy is its bytes or one
    /// string count, and whose release runs no PHP code and frees no
    /// possible cycle.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[must_use]
    pub fn is_plain(&self) -> bool {
        // The codes `IS_NULL` to `IS_STRING` are consecutive: one range
        // test.
        self.ty().wrapping_sub(ty::NULL) <= ty::STRING - ty::NULL
    }

    /// `zend_zval_value_name`: as [`type_name`](Self::type_name), but an
    /// object is its class and a boolean its value.
    #[must_use]
    pub fn value_name(&self) -> String {
        match self.kind() {
            Kind::Bool(true) => "true".to_string(),
            Kind::Bool(false) => "false".to_string(),
            Kind::Object(o) => o.class_name().to_string_lossy(),
            Kind::Reference(r) => r.with(Value::value_name),
            _ => self.type_name().into_owned(),
        }
    }
}

impl From<bool> for Value {
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    fn from(b: bool) -> Value {
        Value::Bool(b)
    }
}
impl From<i64> for Value {
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    fn from(i: i64) -> Value {
        Value::Int(i)
    }
}
impl From<i32> for Value {
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    fn from(i: i32) -> Value {
        Value::Int(i64::from(i))
    }
}
impl From<u32> for Value {
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    fn from(i: u32) -> Value {
        Value::Int(i64::from(i))
    }
}
impl From<f64> for Value {
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    fn from(f: f64) -> Value {
        Value::Float(f)
    }
}
impl From<ZStr> for Value {
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    fn from(s: ZStr) -> Value {
        Value::Str(s)
    }
}
impl From<&ZStr> for Value {
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    fn from(s: &ZStr) -> Value {
        Value::Str(s.clone())
    }
}
impl From<&str> for Value {
    #[inline]
    fn from(s: &str) -> Value {
        Value::Str(ZStr::from(s))
    }
}
impl From<String> for Value {
    #[inline]
    fn from(s: String) -> Value {
        Value::Str(ZStr::from(s))
    }
}
impl From<&[u8]> for Value {
    #[inline]
    fn from(s: &[u8]) -> Value {
        Value::Str(ZStr::from(s))
    }
}
impl<const N: usize> From<&[u8; N]> for Value {
    #[inline]
    fn from(s: &[u8; N]) -> Value {
        Value::Str(ZStr::from(s))
    }
}
impl From<Vec<u8>> for Value {
    #[inline]
    fn from(s: Vec<u8>) -> Value {
        Value::Str(ZStr::from(s))
    }
}
impl From<ZArray> for Value {
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    fn from(a: ZArray) -> Value {
        Value::Array(a)
    }
}
impl From<Obj> for Value {
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    fn from(o: Obj) -> Value {
        Value::Object(o)
    }
}
impl From<PhpRef> for Value {
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    fn from(r: PhpRef) -> Value {
        Value::Reference(r)
    }
}
impl<T: Into<Value>> From<Option<T>> for Value {
    #[inline]
    fn from(v: Option<T>) -> Value {
        v.map_or(Value::Null, Into::into)
    }
}

impl PartialEq for Value {
    /// The same type and the same content: what `===` tests
    /// (`zend_is_identical`) without looking through references. Objects and
    /// resources are equal when they are the same one; two references are
    /// equal when they are the same reference or hold equal values.
    fn eq(&self, other: &Value) -> bool {
        match (self.kind(), other.kind()) {
            (Kind::Undef, Kind::Undef) | (Kind::Null, Kind::Null) => true,
            (Kind::Bool(a), Kind::Bool(b)) => a == b,
            (Kind::Int(a), Kind::Int(b)) => a == b,
            (Kind::Float(a), Kind::Float(b)) => a == b,
            (Kind::Str(a), Kind::Str(b)) => a == b,
            (Kind::Array(a), Kind::Array(b)) => a == b,
            (Kind::Object(a), Kind::Object(b)) => Obj::ptr_eq(a, b),
            (Kind::Resource(a), Kind::Resource(b)) => Resource::ptr_eq(a, b),
            (Kind::Reference(a), Kind::Reference(b)) => {
                PhpRef::ptr_eq(a, b) || *a.borrow() == *b.borrow()
            }
            _ => false,
        }
    }
}

// ---------------------------------------------------------------------------
// Objects
// ---------------------------------------------------------------------------

/// What the runtime needs of an object. The VM's object type implements it;
/// everything else about an object (its class, its handlers) is reached
/// through [`RuntimeContext`](crate::RuntimeContext) or by downcasting.
pub trait PhpObject: Any {
    /// The object's handle: the number `var_dump()` shows after `#`.
    fn handle(&self) -> u32;
    /// The object's class name.
    fn class_name(&self) -> ZStr;
    /// The object, for downcasting.
    fn as_any(&self) -> &dyn Any;
    /// Called by the drop of the last handle `this`, before the count
    /// reaches zero (`zend_objects_store_del` calls the destructor there).
    /// A clone of `this` taken here keeps the object alive.
    fn release_last(&self, _this: &Obj) {}
    /// The whole release of the last handle, `o` (`zend_objects_store_del`):
    /// [`Obj::release_by_steps`], unless a type of which thousands come and
    /// go does the same in one function of its own.
    ///
    /// # Safety
    /// `o` is the last handle of an object whose payload is a `Self`; it is
    /// not used after.
    unsafe fn release(o: &Obj)
    where
        Self: Sized,
    {
        // SAFETY: the caller's.
        unsafe { Obj::release_by_steps(o) }
    }
    /// `gc_check_possible_root` of an object that stays held while one handle
    /// of it goes, `o` or the one it was read from: it may be garbage from now
    /// on. Nothing here: only the VM's objects have a collector.
    ///
    /// Called inside any release, whatever the code that releases something
    /// is in the middle of: an implementation writes the root down and no
    /// more. It drops no value, runs no PHP code and starts no collection.
    ///
    /// # Safety
    /// `o` is a live object whose payload is a `Self`.
    unsafe fn possible_root(_o: &Obj)
    where
        Self: Sized,
    {
    }
}

/// The block an [`Obj`] points to: a 16-byte header, then the object.
/// `zend_object` likewise starts with its refcount, and points at what
/// every object of its kind shares (`handlers`).
#[repr(C)]
struct ObjBox<T: ?Sized> {
    strong: Cell<u32>,
    weak: Cell<u32>,
    /// What every block holding a payload of this type shares.
    meta: &'static ObjMeta,
    /// Where a pointer is 4 bytes (wasm32): the header is 16 bytes there
    /// too, so every payload starts at [`PAYLOAD_OFFSET`].
    #[cfg(target_pointer_width = "32")]
    pad: u32,
    value: T,
}

/// What every block of one payload type shares, as every `zend_object`
/// of a kind points at the same `zend_object_handlers`: one static per
/// payload type, so the header holds one pointer to it.
struct ObjMeta {
    /// The vtable half of a `*const dyn PhpObject` to the payload.
    vtable: *const (),
    /// The type [`Obj::downcast_ref`] gives: the payload's own, or the
    /// header type its family shares ([`Obj::new_in_family`]).
    type_id: TypeId,
    /// The block's layout: what frees it, also once the payload is
    /// dropped and only weak handles keep the block.
    size: usize,
    align: usize,
    /// The payload's [`PhpObject::release`].
    release: unsafe fn(&Obj),
    /// The payload's [`PhpObject::possible_root`].
    possible_root: unsafe fn(&Obj),
    /// Where in the block the object says that it need not be asked for
    /// that ([`ObjFamily::ROOTED`]), and the bits; no bits: it always is.
    rooted_at: usize,
    rooted: u32,
}

/// The header type a family of payload types shares
/// ([`Obj::new_in_family`]).
pub trait ObjFamily: 'static {
    /// The offset in the payload of a 32-bit word (a `Cell<u32>` or
    /// `u32`), and its bits of which one is set while the object is a
    /// possible root already or can't be one: `GC_INFO`, which a release
    /// reads before it calls anything ([`PhpObject::possible_root`]).
    const ROOTED: (usize, u32);
}

/// The [`ObjMeta`] of the blocks holding a `T` that
/// [`Obj::downcast_ref`] sees as an `F`.
struct MetaOf<T, F>(std::marker::PhantomData<fn() -> (T, F)>);

/// [`MetaOf::META`] of a type that is its own family and has no such word.
struct MetaOfOne<T>(std::marker::PhantomData<fn() -> T>);

impl<T: PhpObject> MetaOfOne<T> {
    const META: ObjMeta = MetaOf::<T, T>::with_mark((0, 0));
}

impl<T: PhpObject, F: ObjFamily> MetaOf<T, F> {
    const META: ObjMeta = MetaOf::<T, F>::with_mark(F::ROOTED);
}

impl<T: PhpObject, F: 'static> MetaOf<T, F> {
    // `TypeId::of` is `const` since Rust 1.91; the workspace builds with
    // the nightly `rust-toolchain.toml` pins (it needs `become`), so the
    // declared `rust-version` is not one it can be built with.
    #[allow(clippy::incompatible_msrv)]
    const fn with_mark((at, bits): (usize, u32)) -> ObjMeta {
        assert!(bits == 0 || (at + 4 <= size_of::<F>() && at.is_multiple_of(4)));
        ObjMeta {
            vtable: vtable_of::<T>(),
            type_id: TypeId::of::<F>(),
            size: size_of::<ObjBox<T>>(),
            align: align_of::<ObjBox<T>>(),
            release: T::release,
            possible_root: T::possible_root,
            rooted_at: if bits == 0 { 0 } else { PAYLOAD_OFFSET + at },
            rooted: bits,
        }
    }
}

/// The vtable of `T` as a [`PhpObject`], taken from a fat pointer with no
/// value behind it.
const fn vtable_of<T: PhpObject>() -> *const () {
    let fat: *const dyn PhpObject = std::ptr::null::<T>();
    // SAFETY: a `*const dyn Trait` is a data pointer, then a vtable pointer
    // (asserted below); both halves are read as pointers.
    let [_, vtable]: [*const (); 2] = unsafe { std::mem::transmute(fat) };
    vtable
}

/// The [`ObjMeta`] of a header-only block ([`ObjWeak::new`]): no payload,
/// so no vtable, and a type no payload has.
#[allow(clippy::incompatible_msrv)] // as on `MetaOf::META`
const EMPTY_META: ObjMeta = ObjMeta {
    vtable: std::ptr::null(),
    type_id: TypeId::of::<ObjHead>(),
    size: size_of::<ObjHead>(),
    align: align_of::<ObjHead>(),
    release: Obj::release_by_steps,
    possible_root: |_| {},
    rooted_at: 0,
    rooted: 0,
};

/// The offset of an object of type `T` inside its block: 16 for every type
/// aligned to 16 bytes or less.
#[must_use]
pub const fn obj_payload_offset<T>() -> usize {
    std::mem::offset_of!(ObjBox<T>, value)
}

/// Where every payload starts (every object type is aligned to 16 bytes
/// at most).
const PAYLOAD_OFFSET: usize = 16;

const _: () = assert!(size_of::<ObjHead>() == PAYLOAD_OFFSET);
const _: () = assert!(obj_payload_offset::<u64>() == PAYLOAD_OFFSET);
const _: () = assert!(obj_payload_offset::<u128>() == PAYLOAD_OFFSET);
// A `*const dyn Trait` is a data pointer and a vtable pointer.
const _: () = assert!(size_of::<*const dyn PhpObject>() == 2 * size_of::<usize>());

/// The header of any object block.
type ObjHead = ObjBox<()>;

/// A PHP object handle (`zend_object*`): one pointer to a counted block.
///
/// Not `Send` or `Sync`: the count is not atomic.
#[repr(transparent)]
pub struct Obj(NonNull<ObjHead>);

const _: () = assert!(
    size_of::<Obj>() == size_of::<usize>() && size_of::<Option<Obj>>() == size_of::<usize>()
);

impl Obj {
    /// A new object, count 1.
    #[must_use]
    pub fn new<T: PhpObject>(value: T) -> Obj {
        assert!(
            align_of::<T>() <= 16,
            "object types are aligned to 16 bytes at most"
        );
        let layout = Layout::new::<ObjBox<T>>();
        // SAFETY: the block is not zero-sized and is initialised before the
        // handle exists.
        unsafe {
            let p = alloc::alloc(layout).cast::<ObjBox<T>>();
            if p.is_null() {
                alloc::handle_alloc_error(layout);
            }
            p.write(ObjBox {
                strong: Cell::new(1),
                weak: Cell::new(1),
                meta: &MetaOfOne::<T>::META,
                #[cfg(target_pointer_width = "32")]
                pad: 0,
                value,
            });
            Obj(NonNull::new_unchecked(p.cast()))
        }
    }

    /// A new object of type `T` that [`downcast_ref`](Self::downcast_ref)
    /// sees as an `F`: the header type a family of payload types shares
    /// (an object with its property slots inline is one type per slot
    /// count, all starting with the same fixed part).
    ///
    /// # Safety
    ///
    /// `T` is `repr(C)` and starts with an `F`.
    #[must_use]
    pub unsafe fn new_in_family<T: PhpObject, F: ObjFamily>(value: T) -> Obj {
        // SAFETY: the caller's; the closure writes the whole value.
        unsafe { Obj::new_in_family_with::<T, F>(|p| p.as_ptr().write(value)) }
    }

    /// [`new_in_family`](Self::new_in_family) with the object built in
    /// place: `init` writes the whole `T` at the pointer it is given.
    ///
    /// # Safety
    ///
    /// `T` is `repr(C)` and starts with an `F`, and `init` initialises the
    /// whole value (it must not unwind before it has).
    #[must_use]
    pub unsafe fn new_in_family_with<T: PhpObject, F: ObjFamily>(
        init: impl FnOnce(NonNull<T>),
    ) -> Obj {
        assert!(
            align_of::<T>() <= 16,
            "object types are aligned to 16 bytes at most"
        );
        let layout = Layout::new::<ObjBox<T>>();
        // SAFETY: the block is not zero-sized; the header is written, then
        // `init` writes the value (the caller's promise).
        unsafe {
            let p = alloc::alloc(layout).cast::<ObjBox<T>>();
            if p.is_null() {
                alloc::handle_alloc_error(layout);
            }
            (&raw mut (*p).strong).write(Cell::new(1));
            (&raw mut (*p).weak).write(Cell::new(1));
            (&raw mut (*p).meta).write(&MetaOf::<T, F>::META);
            let value = &raw mut (*p).value;
            init(NonNull::new_unchecked(value));
            Obj(NonNull::new_unchecked(p.cast()))
        }
    }

    /// The object's handle number (`spl_object_id`).
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[must_use]
    pub fn handle(&self) -> u32 {
        self.as_dyn().handle()
    }

    /// The object's class name.
    #[inline]
    #[must_use]
    pub fn class_name(&self) -> ZStr {
        self.as_dyn().class_name()
    }

    /// The object as an `F` (see [`downcast_ref`](Self::downcast_ref)), as
    /// a pointer that carries the provenance of the whole block.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[must_use]
    pub fn payload_ptr<F: 'static>(&self) -> Option<NonNull<F>> {
        // SAFETY: the payload is inside the block.
        (self.head().meta.type_id == TypeId::of::<F>())
            .then(|| unsafe { NonNull::new_unchecked(self.payload().cast_mut().cast()) })
    }

    /// The address of the block holding the object `payload` (what
    /// [`addr`](Self::addr) of its handles gives).
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[must_use]
    pub fn addr_of_payload<T>(payload: &T) -> usize {
        std::ptr::from_ref(payload) as usize - obj_payload_offset::<T>()
    }

    /// The number of weak handles (`Rc::weak_count`): those taken by
    /// [`downgrade`](Self::downgrade) and still held.
    #[inline]
    #[must_use]
    pub fn weak_count(&self) -> u32 {
        self.head().weak.get() - 1
    }

    /// An object of class `class` with no properties, for tests.
    #[must_use]
    pub fn dummy(class: impl Into<ZStr>) -> Obj {
        Obj::new(Dummy {
            class: class.into(),
        })
    }

    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    fn head(&self) -> &ObjHead {
        // SAFETY: the block lives while a handle does.
        unsafe { self.0.as_ref() }
    }

    /// The address of the object inside its block.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    fn payload(&self) -> *const () {
        // Every object type is aligned to 16 at most, so it starts at 16.
        // SAFETY: inside the block.
        unsafe { self.0.as_ptr().cast::<u8>().add(PAYLOAD_OFFSET).cast() }
    }

    /// The object as its trait.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[must_use]
    pub fn as_dyn(&self) -> &dyn PhpObject {
        // SAFETY: the two halves are those of the fat pointer `new` took
        // apart; the block has not moved.
        unsafe {
            let fat: *const dyn PhpObject =
                std::mem::transmute([self.payload(), self.head().meta.vtable]);
            &*fat
        }
    }

    /// The object as a `T`, if that is its type (or the header type of its
    /// family). One comparison, no call.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[must_use]
    pub fn downcast_ref<T: 'static>(&self) -> Option<&T> {
        if self.head().meta.type_id == TypeId::of::<T>() {
            // SAFETY: the block holds a `T` at its payload.
            Some(unsafe { &*self.payload().cast::<T>() })
        } else {
            None
        }
    }

    /// The `TypeId` of the payload, or of its family
    /// ([`Obj::new_in_family`]): what [`Obj::downcast_ref`] compares. A
    /// caller that keeps the `TypeId` it tests for in memory (in a
    /// `OnceLock`) compares with two loads instead of building the 128-bit
    /// constant in registers, then casts with
    /// [`Obj::downcast_ref_unchecked`]: the VM's property and method paths.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[must_use]
    pub fn header_type_id(&self) -> TypeId {
        self.head().meta.type_id
    }

    /// The payload as a `T` (the family type of [`Obj::new_in_family`]),
    /// without the type test of [`Obj::downcast_ref`].
    ///
    /// # Safety
    ///
    /// [`Obj::header_type_id`] is `TypeId::of::<T>()`.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[must_use]
    pub unsafe fn downcast_ref_unchecked<T: 'static>(&self) -> &T {
        debug_assert_eq!(self.head().meta.type_id, TypeId::of::<T>());
        // SAFETY: the caller has checked the type; the block holds a `T` at
        // its payload.
        unsafe { &*self.payload().cast::<T>() }
    }

    /// Whether the object is a `T` (or of the family of header `T`).
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[must_use]
    pub fn is<T: 'static>(&self) -> bool {
        self.head().meta.type_id == TypeId::of::<T>()
    }

    /// The block's address as a pointer: what a table that packs the kind
    /// of a block into a tagged word holds (the address is a multiple of
    /// 4 at least). A handle is this pointer and nothing else.
    #[inline]
    #[must_use]
    pub fn as_raw(&self) -> NonNull<()> {
        self.0.cast()
    }

    /// Whether the two handles are the same object.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[must_use]
    pub fn ptr_eq(a: &Obj, b: &Obj) -> bool {
        a.0 == b.0
    }

    /// The block's address: the object's identity.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[must_use]
    pub fn addr(&self) -> usize {
        self.0.as_ptr() as usize
    }

    /// `GC_REFCOUNT`.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[must_use]
    pub fn strong_count(&self) -> u32 {
        self.head().strong.get()
    }

    /// `GC_REFCOUNT`.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[must_use]
    pub fn refcount(&self) -> u32 {
        self.head().strong.get()
    }

    /// The release of the last handle `o` through the payload's trait: the
    /// object acts first ([`PhpObject::release_last`]; it may take a new
    /// handle), then the count drops and, at zero, the object is dropped
    /// and its block freed.
    ///
    /// # Safety
    /// `o` is the last handle of its object and is not used after.
    #[cold]
    #[inline(never)]
    pub unsafe fn release_by_steps(o: &Obj) {
        o.as_dyn().release_last(o);
        let c = &o.head().strong;
        let n = c.get() - 1;
        c.set(n);
        if n == 0 {
            free_obj(o.0);
        }
    }

    /// The last part of [`release_by_steps`](Self::release_by_steps) for a
    /// payload the caller knows to be a `T`, whose drop and layout are then
    /// the compiler's to know: the count at zero, the payload dropped, the
    /// block freed.
    ///
    /// # Safety
    /// `o` is the last handle of an object whose payload is a `T`, has
    /// nothing to do before it goes, and is not used after.
    #[inline]
    pub unsafe fn free_last<T: PhpObject>(o: &Obj) {
        let head = o.0.as_ptr();
        // SAFETY: the caller's: the block holds a `T` nobody else reaches
        // (a weak handle finds the count 0). As in `free_obj`.
        unsafe {
            debug_assert_eq!((*head).strong.get(), 1);
            (*head).strong.set(0);
            std::ptr::drop_in_place(&raw mut (*head.cast::<ObjBox<T>>()).value);
            give_block(head, Layout::new::<ObjBox<T>>());
        }
    }

    /// `GC_REFCOUNT` 0, before the object is taken apart: no weak handle
    /// finds it from here on. [`free_block`](Self::free_block) ends what
    /// this begins.
    ///
    /// # Safety
    /// This is the last handle of the object; it is neither cloned nor
    /// dropped after.
    #[inline]
    pub unsafe fn count_down_last(&self) {
        debug_assert_eq!(self.head().strong.get(), 1);
        self.head().strong.set(0);
    }

    /// Frees the block of an object taken apart, unless a weak handle still
    /// holds it (which frees it then).
    ///
    /// # Safety
    /// [`count_down_last`](Self::count_down_last) was called, everything
    /// the payload owned was released, and nothing reads the object after.
    #[inline]
    pub unsafe fn free_block(&self) {
        let head = self.0.as_ptr();
        // SAFETY: the caller's; the block's layout is its `ObjMeta`'s.
        unsafe { give_block(head, block_layout(head)) }
    }

    /// [`free_block`](Self::free_block) of a block the caller knows to be
    /// a `T`'s: its layout is the compiler's to know.
    ///
    /// # Safety
    /// As [`free_block`](Self::free_block); the payload was a `T`.
    #[inline]
    pub unsafe fn free_block_of<T: PhpObject>(&self) {
        // SAFETY: the caller's.
        unsafe { give_block(self.0.as_ptr(), Layout::new::<ObjBox<T>>()) }
    }

    /// Whether `p` is a weak handle of this object ([`ObjWeak::into_raw`]).
    #[inline]
    #[must_use]
    pub fn is_weak_raw(&self, p: *mut ()) -> bool {
        std::ptr::eq(self.0.as_ptr().cast::<()>(), p)
    }

    /// Gives back a weak handle of this object ([`ObjWeak::into_raw`]) that
    /// is not the last hold on its block: `self` is one.
    ///
    /// # Safety
    /// The handle existed and is not used again; the block has not been given
    /// up ([`free_block`](Self::free_block)).
    #[inline]
    pub unsafe fn forget_weak_raw(&self) {
        let w = &self.head().weak;
        debug_assert!(w.get() > 1);
        w.set(w.get() - 1);
    }

    /// A handle that does not keep the object alive (`WeakReference`).
    #[inline]
    #[must_use]
    pub fn downgrade(&self) -> ObjWeak {
        let w = &self.head().weak;
        w.set(w.get() + 1);
        ObjWeak(self.0)
    }
}

/// The same object (`===` on objects).
impl PartialEq for Obj {
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    fn eq(&self, other: &Obj) -> bool {
        Obj::ptr_eq(self, other)
    }
}
impl Eq for Obj {}

impl Deref for Obj {
    type Target = dyn PhpObject;
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    fn deref(&self) -> &(dyn PhpObject + 'static) {
        self.as_dyn()
    }
}

impl Clone for Obj {
    /// `GC_ADDREF`.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    fn clone(&self) -> Obj {
        let c = &self.head().strong;
        debug_assert!(c.get() != u32::MAX, "object refcount overflow");
        c.set(c.get().wrapping_add(1));
        Obj(self.0)
    }
}

impl Obj {
    /// [`PhpObject::possible_root`]: the object is a possible root of a cycle
    /// from now on.
    #[inline]
    pub(crate) fn note_possible_root(&self) {
        // SAFETY: the block's `ObjMeta` is its payload type's.
        unsafe { (self.head().meta.possible_root)(self) }
    }

    /// `GC_MAY_LEAK`: `false` if the object says that it is a possible root
    /// already, or never one ([`ObjFamily::ROOTED`]).
    #[inline(always)]
    #[allow(clippy::inline_always)] // four loads and a test, at releases
    pub(crate) fn may_leak(&self) -> bool {
        let meta = self.head().meta;
        // SAFETY: the word is the count in the header for a type without
        // bits, else a 32-bit word of the payload, which `F` starts
        // (`with_mark` checked the offset); nothing runs while it is read.
        let word = unsafe { self.0.as_ptr().cast::<u8>().add(meta.rooted_at) };
        // SAFETY: as above; blocks are aligned to 8 bytes and more.
        #[allow(clippy::cast_ptr_alignment)]
        let word = unsafe { word.cast::<u32>().read() };
        word & meta.rooted == 0
    }
}

impl Drop for Obj {
    /// `OBJ_RELEASE`; the last handle first lets the object act
    /// ([`PhpObject::release_last`]).
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    fn drop(&mut self) {
        let c = &self.head().strong;
        let n = c.get();
        if n == 1 {
            release_last_obj(self);
        } else {
            c.set(n - 1);
        }
    }
}

/// The last handle of an object lets go: the payload type's
/// [`PhpObject::release`]. Out of line and cold, as
/// `zend_objects_store_del` is behind `rc_dtor_func`: three loads and a
/// jump, for the many places that drop a handle.
#[cold]
#[inline(never)]
fn release_last_obj(o: &Obj) {
    // SAFETY: the one caller drops `o`, whose count it found to be 1; the
    // block's `ObjMeta` is its payload type's.
    unsafe { (o.head().meta.release)(o) }
}

/// Gives back the weak count the strong handles of the block at `head` held
/// together: they are gone and the payload is dropped. The block, of
/// `layout`, goes with it unless a weak handle is left.
///
/// # Safety
/// As said, once for a block.
#[inline]
unsafe fn give_block(head: *mut ObjHead, layout: Layout) {
    // SAFETY: the caller's.
    unsafe {
        let w = (*head).weak.get() - 1;
        (*head).weak.set(w);
        if w == 0 {
            alloc::dealloc(head.cast(), layout);
        }
    }
}

/// The layout of the block whose header is `head` (its [`ObjMeta`]'s).
///
/// # Safety
/// `head` is a live block's header.
unsafe fn block_layout(head: *const ObjHead) -> Layout {
    // SAFETY: the caller's; the size and alignment are a type's.
    unsafe {
        let meta = (*head).meta;
        Layout::from_size_align_unchecked(meta.size, meta.align)
    }
}

#[cold]
#[inline(never)]
fn free_obj(p: NonNull<ObjHead>) {
    // SAFETY: the last strong handle is gone. The object is dropped; the
    // block goes when no weak handle is left (the strong handles held one
    // weak count together). Its layout stays in its `ObjMeta` meanwhile.
    unsafe {
        let head = p.as_ptr();
        let fat: *mut dyn PhpObject = std::mem::transmute([
            p.as_ptr().cast::<u8>().add(PAYLOAD_OFFSET).cast::<()>(),
            (*head).meta.vtable.cast_mut(),
        ]);
        std::ptr::drop_in_place(fat);
        give_block(head, block_layout(head));
    }
}

impl fmt::Debug for Obj {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Obj({}#{})",
            self.class_name().to_string_lossy(),
            self.handle()
        )
    }
}

/// A handle that does not keep its object alive.
pub struct ObjWeak(NonNull<ObjHead>);

impl ObjWeak {
    /// A weak handle of no object (`Weak::new`): it never upgrades.
    #[must_use]
    pub fn new() -> ObjWeak {
        let layout = Layout::new::<ObjHead>();
        // SAFETY: a header-only block, no object in it: strong 0, one weak
        // count (this handle), as `free_obj` leaves a dead block.
        unsafe {
            let p = alloc::alloc(layout).cast::<ObjHead>();
            if p.is_null() {
                alloc::handle_alloc_error(layout);
            }
            (&raw mut (*p).strong).write(Cell::new(0));
            (&raw mut (*p).weak).write(Cell::new(1));
            (&raw mut (*p).meta).write(&EMPTY_META);
            ObjWeak(NonNull::new_unchecked(p))
        }
    }

    /// The handle as its block's address, its weak count kept: what a
    /// store that packs a handle into a tagged word holds (the address is
    /// a multiple of 8). [`ObjWeak::from_raw`] gives the handle back.
    #[inline]
    #[must_use]
    pub fn into_raw(self) -> NonNull<()> {
        let p = self.0.cast();
        std::mem::forget(self);
        p
    }

    /// The handle [`ObjWeak::into_raw`] gave `p` for.
    ///
    /// # Safety
    /// `p` came from [`ObjWeak::into_raw`], and each such address is given
    /// back once (the handle owns one weak count).
    #[inline]
    #[must_use]
    pub unsafe fn from_raw(p: NonNull<()>) -> ObjWeak {
        ObjWeak(p.cast())
    }

    /// The object, if it is still alive.
    #[inline]
    #[must_use]
    pub fn upgrade(&self) -> Option<Obj> {
        // SAFETY: the block lives while a weak handle does.
        let head = unsafe { self.0.as_ref() };
        let n = head.strong.get();
        if n == 0 {
            return None;
        }
        head.strong.set(n + 1);
        Some(Obj(self.0))
    }

    /// The block's address: the identity of the object it was taken from.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[must_use]
    pub fn addr(&self) -> usize {
        self.0.as_ptr() as usize
    }

    /// The block's address as a pointer ([`Obj::as_raw`]).
    #[inline]
    #[must_use]
    pub fn as_raw(&self) -> NonNull<()> {
        self.0.cast()
    }

    /// How many handles keep the object alive; 0 once it is gone.
    #[inline]
    #[must_use]
    pub fn strong_count(&self) -> u32 {
        // SAFETY: the block lives while a weak handle does.
        unsafe { self.0.as_ref().strong.get() }
    }

    /// Whether the two handles are of the same object.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[must_use]
    pub fn ptr_eq(a: &ObjWeak, b: &ObjWeak) -> bool {
        a.0 == b.0
    }
}

impl Clone for ObjWeak {
    #[inline]
    fn clone(&self) -> ObjWeak {
        // SAFETY: the block lives while a weak handle does.
        let w = unsafe { &self.0.as_ref().weak };
        w.set(w.get() + 1);
        ObjWeak(self.0)
    }
}

/// The block of an object already dropped, freed with its last weak handle.
///
/// # Safety
/// `head` is the header of a block no handle is left of.
#[cold]
#[inline(never)]
unsafe fn free_weak_block(head: *mut ObjHead) {
    // SAFETY: the caller's; the block's layout is its `ObjMeta`'s.
    unsafe { alloc::dealloc(head.cast(), block_layout(head)) }
}

impl ObjWeak {
    /// Gives the count of a handle back that is not the last one of its
    /// block (another weak one, or the object's own while it lives), with
    /// no test for the block's release. The caller forgets the handle.
    #[inline]
    pub fn release_not_last(&self) {
        // SAFETY: the block lives while a weak handle does.
        let w = unsafe { &(*self.0.as_ptr()).weak };
        debug_assert!(w.get() > 1);
        w.set(w.get() - 1);
    }
}

impl Drop for ObjWeak {
    #[inline]
    fn drop(&mut self) {
        // SAFETY: the block lives while a weak handle does. When this is the
        // last handle of either kind the object is already dropped; the
        // block's layout is its `ObjMeta`'s.
        unsafe {
            let head = self.0.as_ptr();
            let w = (*head).weak.get() - 1;
            (*head).weak.set(w);
            if w == 0 {
                free_weak_block(head);
            }
        }
    }
}

impl Default for ObjWeak {
    fn default() -> ObjWeak {
        ObjWeak::new()
    }
}

impl fmt::Debug for ObjWeak {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ObjWeak({:#x})", self.addr())
    }
}

/// [`Obj::dummy`]'s object.
struct Dummy {
    class: ZStr,
}

impl PhpObject for Dummy {
    fn handle(&self) -> u32 {
        0
    }
    fn class_name(&self) -> ZStr {
        self.class.clone()
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

// ---------------------------------------------------------------------------
// Resources
// ---------------------------------------------------------------------------

thread_local! {
    /// `zend_list_insert`'s next index.
    static NEXT_RESOURCE: Cell<i64> = const { Cell::new(1) };
    /// The type names this thread has looked up, with their index in
    /// [`KINDS`] (compared by address: callers pass the same constant).
    static KIND_CACHE: std::cell::RefCell<Vec<(&'static str, u32)>> =
        const { std::cell::RefCell::new(Vec::new()) };
    /// The type name [`kind_index`] found last, with its index: a request
    /// makes its resources mostly of one type (streams), and a hit is one
    /// compare instead of a scan of [`KIND_CACHE`].
    static KIND_LAST: Cell<Option<(&'static str, u32)>> = const { Cell::new(None) };
}

/// The list entry of block `p`: its address, with its provenance exposed
/// for [`Resource::find`].
#[inline]
fn list_entry(p: NonNull<ResBox>) -> u64 {
    p.as_ptr().expose_provenance() as u64
}

/// Bits of [`ResBox::meta`] holding the type index.
const KIND_BITS: u32 = 10;
/// The most resource types a process registers.
const MAX_KINDS: usize = 1 << KIND_BITS;
const KIND_MASK: u32 = (1 << KIND_BITS) - 1;
/// `zend_list_close` ran: the type reads as `Unknown`.
const CLOSED: u32 = 1 << KIND_BITS;
/// What the payload slot holds: a `Box` (or nothing), an `Rc` or a `Weak`.
const TAG_SHIFT: u32 = KIND_BITS + 1;
const TAG_MASK: u32 = 3 << TAG_SHIFT;
const TAG_BOX: u32 = 0;
const TAG_RC: u32 = 1 << TAG_SHIFT;
const TAG_WEAK: u32 = 2 << TAG_SHIFT;
/// The borrow state of the payload, in the bits above the tag: 0 when
/// free, the number of readers, or all ones while it is written.
const BORROW_SHIFT: u32 = TAG_SHIFT + 2;
const BORROW_ONE: u32 = 1 << BORROW_SHIFT;
const BORROW_MASK: u32 = u32::MAX << BORROW_SHIFT;

/// The type names (`list_destructors`, whose index `zend_resource.type`
/// holds): registered once per process, read without a lock.
static KINDS: [std::sync::OnceLock<&'static str>; MAX_KINDS] =
    [const { std::sync::OnceLock::new() }; MAX_KINDS];
/// How many of [`KINDS`] are taken.
static KINDS_LEN: std::sync::Mutex<usize> = std::sync::Mutex::new(0);

/// The index of type name `kind` (`zend_register_list_destructors_ex`
/// hands it out once per type).
#[allow(clippy::inline_always)] // in every resource's registration
#[inline(always)]
fn kind_index(kind: &'static str) -> u32 {
    if let Ok(Some((last, i))) = KIND_LAST.try_with(Cell::get) {
        if std::ptr::eq(last, kind) {
            return i;
        }
    }
    let i = kind_index_scan(kind);
    let _ = KIND_LAST.try_with(|c| c.set(Some((kind, i))));
    i
}

/// [`kind_index`] past its last hit: the thread's [`KIND_CACHE`], then the
/// process-wide [`KINDS`].
fn kind_index_scan(kind: &'static str) -> u32 {
    let cached = KIND_CACHE.try_with(|c| {
        c.borrow()
            .iter()
            .find(|(k, _)| std::ptr::eq(*k, kind))
            .map(|&(_, i)| i)
    });
    if let Ok(Some(i)) = cached {
        return i;
    }
    let i = register_kind(kind);
    let _ = KIND_CACHE.try_with(|c| c.borrow_mut().push((kind, i)));
    i
}

fn register_kind(kind: &'static str) -> u32 {
    let mut len = KINDS_LEN
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let found = KINDS[..*len]
        .iter()
        .position(|k| k.get().is_some_and(|k| *k == kind));
    let i = found.unwrap_or_else(|| {
        assert!(*len < MAX_KINDS, "more than {MAX_KINDS} resource types");
        let _ = KINDS[*len].set(kind);
        *len += 1;
        *len - 1
    });
    u32::try_from(i).unwrap_or(KIND_MASK)
}

/// What a resource holds for its extension (`zend_resource.ptr`): the tag
/// in [`ResBox::meta`] says which field is live.
union Payload {
    boxed: ManuallyDrop<Option<Box<dyn Any>>>,
    rc: ManuallyDrop<Rc<dyn Any>>,
    weak: ManuallyDrop<Weak<dyn Any>>,
}

/// A payload taken out of its slot, dropped as what it is.
enum Taken {
    Boxed(#[allow(dead_code)] Option<Box<dyn Any>>),
    Rc(#[allow(dead_code)] Rc<dyn Any>),
    Weak(#[allow(dead_code)] Weak<dyn Any>),
}

/// `zend_resource`: the count, the type and state, the number and the
/// extension's data, 32 bytes as in php-src.
#[repr(C)]
struct ResBox {
    count: Cell<u32>,
    /// The type index, the closed bit, the payload tag and its borrow
    /// state.
    meta: Cell<u32>,
    handle: i64,
    data: UnsafeCell<Payload>,
}

impl ResBox {
    fn tag(&self) -> u32 {
        self.meta.get() & TAG_MASK
    }

    fn borrow(&self) -> ResData<'_> {
        let m = self.meta.get();
        let b = m & BORROW_MASK;
        assert!(
            b != BORROW_MASK && b + BORROW_ONE != BORROW_MASK,
            "resource data already mutably borrowed"
        );
        self.meta.set(m + BORROW_ONE);
        ResData { b: self }
    }

    fn borrow_mut(&self) -> ResDataMut<'_> {
        let m = self.meta.get();
        assert!(m & BORROW_MASK == 0, "resource data already borrowed");
        self.meta.set(m | BORROW_MASK);
        ResDataMut { b: self }
    }

    /// Takes the payload out, leaving no data.
    fn take(&self) -> Taken {
        let m = self.meta.get();
        assert!(m & BORROW_MASK == 0, "resource data already borrowed");
        // SAFETY: no borrow is out; the tag names the live field, which is
        // read out once and replaced.
        let taken = unsafe {
            let p = &mut *self.data.get();
            match m & TAG_MASK {
                TAG_RC => Taken::Rc(ManuallyDrop::take(&mut p.rc)),
                TAG_WEAK => Taken::Weak(ManuallyDrop::take(&mut p.weak)),
                _ => Taken::Boxed(ManuallyDrop::take(&mut p.boxed)),
            }
        };
        // SAFETY: as above; the slot's old contents were moved out.
        unsafe {
            (*self.data.get()).boxed = ManuallyDrop::new(None);
        }
        self.meta.set((m & !TAG_MASK) | TAG_BOX);
        taken
    }
}

impl Drop for ResBox {
    fn drop(&mut self) {
        drop(self.take());
    }
}

/// No data, for a resource whose payload is not a `Box`.
const NO_DATA: Option<Box<dyn Any>> = None;

/// A read borrow of a resource's data ([`Resource::data`]).
pub struct ResData<'a> {
    b: &'a ResBox,
}

impl Deref for ResData<'_> {
    type Target = Option<Box<dyn Any>>;

    fn deref(&self) -> &Option<Box<dyn Any>> {
        if self.b.tag() == TAG_BOX {
            // SAFETY: a read borrow is out, so no writer; the tag says the
            // `Box` field is live.
            unsafe { &(*self.b.data.get()).boxed }
        } else {
            &NO_DATA
        }
    }
}

impl fmt::Debug for ResData<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&**self, f)
    }
}

impl Drop for ResData<'_> {
    fn drop(&mut self) {
        self.b.meta.set(self.b.meta.get() - BORROW_ONE);
    }
}

/// A write borrow of a resource's data ([`Resource::data_mut`]).
pub struct ResDataMut<'a> {
    b: &'a ResBox,
}

impl Deref for ResDataMut<'_> {
    type Target = Option<Box<dyn Any>>;

    fn deref(&self) -> &Option<Box<dyn Any>> {
        // SAFETY: `data_mut` checked that the `Box` field is live; this
        // borrow excludes all others.
        unsafe { &(*self.b.data.get()).boxed }
    }
}

impl std::ops::DerefMut for ResDataMut<'_> {
    fn deref_mut(&mut self) -> &mut Option<Box<dyn Any>> {
        // SAFETY: as in `deref`.
        unsafe { &mut (*self.b.data.get()).boxed }
    }
}

impl fmt::Debug for ResDataMut<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&**self, f)
    }
}

impl Drop for ResDataMut<'_> {
    fn drop(&mut self) {
        self.b.meta.set(self.b.meta.get() & !BORROW_MASK);
    }
}

/// A PHP resource handle (`zend_resource*`): one pointer to a counted block
/// holding the resource number, its type and the extension's data.
pub struct Resource(NonNull<ResBox>);

impl Resource {
    /// A new resource of type `kind` with the next free number.
    #[must_use]
    pub fn new(kind: &'static str, data: Option<Box<dyn Any>>) -> Resource {
        Resource::with_handle(Resource::take_number(), kind, data)
    }

    /// A resource with the number `handle`.
    #[must_use]
    pub fn with_handle(handle: i64, kind: &'static str, data: Option<Box<dyn Any>>) -> Resource {
        Resource::alloc(
            handle,
            kind,
            TAG_BOX,
            Payload {
                boxed: ManuallyDrop::new(data),
            },
        )
    }

    /// A new resource of type `kind` sharing `data` with its other holders.
    #[must_use]
    pub fn new_rc(kind: &'static str, data: Rc<dyn Any>) -> Resource {
        Resource::with_handle_rc(Resource::take_number(), kind, data)
    }

    /// A resource with the number `handle` sharing `data` with its other
    /// holders (the resource keeps no box of its own around it).
    #[must_use]
    pub fn with_handle_rc(handle: i64, kind: &'static str, data: Rc<dyn Any>) -> Resource {
        Resource::alloc(
            handle,
            kind,
            TAG_RC,
            Payload {
                rc: ManuallyDrop::new(data),
            },
        )
    }

    /// A new resource of type `kind` that refers to `data` without keeping
    /// it alive.
    #[must_use]
    pub fn new_weak(kind: &'static str, data: Weak<dyn Any>) -> Resource {
        Resource::with_handle_weak(Resource::take_number(), kind, data)
    }

    /// A resource with the number `handle` that refers to `data` without
    /// keeping it alive.
    #[must_use]
    pub fn with_handle_weak(handle: i64, kind: &'static str, data: Weak<dyn Any>) -> Resource {
        Resource::alloc(
            handle,
            kind,
            TAG_WEAK,
            Payload {
                weak: ManuallyDrop::new(data),
            },
        )
    }

    fn alloc(handle: i64, kind: &'static str, tag: u32, data: Payload) -> Resource {
        let b = Box::new(ResBox {
            count: Cell::new(1),
            meta: Cell::new(kind_index(kind) | tag),
            handle,
            data: UnsafeCell::new(data),
        });
        let p = NonNull::from(Box::leak(b));
        crate::rsrc_list::insert(handle, list_entry(p));
        Resource(p)
    }

    /// `zend_hash_index_find(&EG(regular_list), handle)`: the live resource
    /// numbered `handle`, as one more reference to it.
    #[must_use]
    pub fn find(handle: i64) -> Option<Resource> {
        let e = crate::rsrc_list::get(handle)?;
        let p = NonNull::new(std::ptr::with_exposed_provenance_mut::<ResBox>(
            usize::try_from(e).ok()?,
        ))?;
        // SAFETY: a listed block is live: `free_resource` takes its entry
        // out before it frees it. The handle made here is a borrowed one,
        // which is cloned and never dropped.
        let listed = ManuallyDrop::new(Resource(p));
        Some(Resource::clone(&listed))
    }

    /// The resources of `EG(regular_list)` in its order, by number
    /// (`get_resources()`), closed ones included.
    #[must_use]
    pub fn listed() -> Vec<(i64, Resource)> {
        crate::rsrc_list::entries()
            .into_iter()
            .filter_map(|(h, _)| Resource::find(h).map(|r| (h, r)))
            .collect()
    }

    /// `zend_destroy_rsrc_list(&EG(regular_list))` at the end of a request:
    /// the list's block is freed and the next request's starts empty. A
    /// resource that outlives the request is in no list.
    pub fn destroy_list() {
        crate::rsrc_list::destroy();
    }

    /// `zend_init_rsrc_list()`: a request starts, and its first resource
    /// makes the list's table (`rsrc_list`).
    pub fn begin_request() {
        crate::rsrc_list::begin_request();
    }

    /// Sets the scope the list's first block is made in when resources
    /// made before the request wait for it: one whose allocation does not
    /// count as the script's memory (`rsrc_list`). Once per process.
    pub fn set_list_prealloc(scope: fn(&mut dyn FnMut())) {
        crate::rsrc_list::set_prealloc(scope);
    }

    /// `zend_register_list_destructors_ex()`: registers the type name
    /// `kind`, as a module does at startup, so that `get_resources($kind)`
    /// knows it before a resource of it exists.
    pub fn register_type(kind: &'static str) {
        let _ = kind_index(kind);
    }

    /// `zend_fetch_list_dtor_id()`: whether a type named `name` is
    /// registered.
    #[must_use]
    pub fn type_registered(name: &[u8]) -> bool {
        let len = *KINDS_LEN
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        KINDS[..len]
            .iter()
            .any(|k| k.get().is_some_and(|k| k.as_bytes() == name))
    }

    /// Takes the number the next [`new`](Self::new) resource would get, so
    /// that no resource gets it (php-src uses up a resource number there).
    pub fn take_number() -> i64 {
        NEXT_RESOURCE.with(|n| {
            let h = n.get();
            n.set(h + 1);
            h
        })
    }

    /// Sets the number the next [`new`](Self::new) resource gets (a request
    /// starts again at 1).
    pub fn set_next_handle(next: i64) {
        NEXT_RESOURCE.with(|n| n.set(next));
    }

    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    fn inner(&self) -> &ResBox {
        // SAFETY: the block lives while a handle does.
        unsafe { self.0.as_ref() }
    }

    /// `Z_RES_HANDLE`: the resource number.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[must_use]
    pub fn handle(&self) -> i64 {
        self.inner().handle
    }

    /// The type name (`get_resource_type()`), `Unknown` once closed.
    #[must_use]
    pub fn kind(&self) -> &'static str {
        self.type_name().unwrap_or("Unknown")
    }

    /// The type name (`zend_rsrc_list_get_rsrc_type`): `None` once closed.
    #[must_use]
    pub fn type_name(&self) -> Option<&'static str> {
        let m = self.inner().meta.get();
        if m & CLOSED != 0 {
            return None;
        }
        KINDS[(m & KIND_MASK) as usize].get().copied()
    }

    /// The extension's data, if it gave the resource a `Box` of it.
    ///
    /// # Panics
    /// While the data is borrowed for writing.
    #[must_use]
    pub fn data(&self) -> ResData<'_> {
        self.inner().borrow()
    }

    /// The extension's data, writable.
    ///
    /// # Panics
    /// While the data is borrowed, or if the resource shares its data
    /// ([`with_handle_rc`](Self::with_handle_rc),
    /// [`with_handle_weak`](Self::with_handle_weak)).
    #[must_use]
    pub fn data_mut(&self) -> ResDataMut<'_> {
        assert!(
            self.inner().tag() == TAG_BOX,
            "data_mut on a resource that shares its data"
        );
        self.inner().borrow_mut()
    }

    /// The shared data ([`with_handle_rc`](Self::with_handle_rc)), if it
    /// is a `T`.
    #[must_use]
    pub fn rc<T: Any>(&self) -> Option<Rc<T>> {
        let b = self.inner();
        if b.tag() != TAG_RC {
            return None;
        }
        let _guard = b.borrow();
        // SAFETY: the tag says the `Rc` field is live; a read borrow is out.
        let rc = unsafe { Rc::clone(&(*b.data.get()).rc) };
        rc.downcast::<T>().ok()
    }

    /// Runs `f` on the shared data ([`with_handle_rc`](Self::with_handle_rc))
    /// of an open resource of type `kind`, if it is a `T`: [`rc`](Self::rc)
    /// without taking a reference. `f` must not close the resource.
    #[inline]
    pub fn with_rc_static<T: 'static, R>(
        &self,
        kind: &'static str,
        f: impl FnOnce(&T) -> R,
    ) -> Option<R> {
        let b = self.inner();
        if b.tag() != TAG_RC || self.type_name() != Some(kind) {
            return None;
        }
        let _guard = b.borrow();
        // SAFETY: the tag says the `Rc` field is live, and the read borrow
        // held until `f` returns keeps it in place.
        let data = unsafe { &(*b.data.get()).rc };
        (**data).downcast_ref::<T>().map(f)
    }

    /// The data referred to ([`with_handle_weak`](Self::with_handle_weak)),
    /// if it is a `T` that is still alive.
    #[must_use]
    pub fn upgrade<T: Any>(&self) -> Option<Rc<T>> {
        let b = self.inner();
        if b.tag() != TAG_WEAK {
            return None;
        }
        let _guard = b.borrow();
        // SAFETY: the tag says the `Weak` field is live; a read borrow is
        // out.
        let rc = unsafe { (*b.data.get()).weak.upgrade() }?;
        rc.downcast::<T>().ok()
    }

    /// Whether the resource refers to its data without keeping it alive
    /// ([`with_handle_weak`](Self::with_handle_weak)).
    #[must_use]
    pub fn is_weak(&self) -> bool {
        self.inner().tag() == TAG_WEAK
    }

    /// Whether the resource was closed (`zend_list_close`).
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.inner().meta.get() & CLOSED != 0
    }

    /// Closes the resource: its data is dropped, its handles stay valid.
    ///
    /// # Panics
    /// While the data is borrowed.
    pub fn close(&self) {
        let b = self.inner();
        b.meta.set(b.meta.get() | CLOSED);
        drop(b.take());
    }

    /// Runs `f` on the extension's data, if it is a boxed `T`.
    pub fn with_data<T: Any, R>(&self, f: impl FnOnce(&mut T) -> R) -> Option<R> {
        if self.inner().tag() != TAG_BOX {
            return None;
        }
        let mut d = self.inner().borrow_mut();
        d.as_mut().and_then(|b| b.downcast_mut::<T>()).map(f)
    }

    /// Whether the two handles are the same resource.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[must_use]
    pub fn ptr_eq(a: &Resource, b: &Resource) -> bool {
        a.0 == b.0
    }

    /// `GC_REFCOUNT`.
    #[must_use]
    pub fn refcount(&self) -> u32 {
        self.inner().count.get()
    }

    /// The block's address: the resource's identity.
    #[must_use]
    pub fn addr(&self) -> usize {
        self.0.as_ptr() as usize
    }
}

impl Clone for Resource {
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    fn clone(&self) -> Resource {
        let c = &self.inner().count;
        c.set(c.get().wrapping_add(1));
        Resource(self.0)
    }
}

impl Drop for Resource {
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    fn drop(&mut self) {
        let c = &self.inner().count;
        let n = c.get() - 1;
        c.set(n);
        if n == 0 {
            free_resource(self.0);
        }
    }
}

/// `zend_list_free` at zero: out of line and cold, as `rc_dtor_func`.
#[cold]
#[inline(never)]
fn free_resource(p: NonNull<ResBox>) {
    // SAFETY: the block is live until it is freed below.
    let handle = unsafe { p.as_ref() }.handle;
    // Out of the list first: dropping the data may free other resources.
    crate::rsrc_list::remove(handle, list_entry(p));
    // SAFETY: the last handle is gone; the block came from a `Box`.
    drop(unsafe { Box::from_raw(p.as_ptr()) });
}

impl fmt::Debug for Resource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Resource(#{} {})", self.handle(), self.kind())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Debug builds stop at a value read from a block that was filled when it
    /// was freed (`php_memlimit::poison_freed`).
    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "a value in freed memory is read")]
    fn a_filled_block_is_not_read_as_a_value() {
        let mut block = std::mem::MaybeUninit::<Value>::uninit();
        // SAFETY: the block's own bytes; `ty` looks at one of them first.
        unsafe {
            block.as_mut_ptr().write_bytes(0xa5, 1);
            let _ = (*block.as_ptr()).ty();
        }
    }

    /// `zend_resource` is 32 bytes: the counts and type in 8, the number,
    /// and the data pointer (here a fat one, 16).
    #[test]
    fn resource_block_is_32_bytes() {
        assert_eq!(std::mem::size_of::<ResBox>(), 32);
        assert_eq!(std::mem::size_of::<Resource>(), 8);
    }

    #[test]
    fn resource_keeps_its_type_until_closed() {
        let r = Resource::with_handle(7, "stream", Some(Box::new(5u32)));
        let s = Resource::with_handle(8, "stream-context", None);
        assert_eq!(
            (r.handle(), r.kind(), r.type_name()),
            (7, "stream", Some("stream"))
        );
        assert_eq!(s.kind(), "stream-context");
        // The same name from another constant is the same type.
        let t = Resource::with_handle(9, String::from("stream").leak(), None);
        assert_eq!(t.kind(), "stream");
        assert_eq!(
            r.data().as_ref().and_then(|d| d.downcast_ref::<u32>()),
            Some(&5)
        );
        assert_eq!(
            r.with_data(|n: &mut u32| {
                *n += 1;
                *n
            }),
            Some(6)
        );
        let c = r.clone();
        assert_eq!(r.refcount(), 2);
        c.close();
        assert!(r.is_closed());
        assert_eq!((r.kind(), r.type_name()), ("Unknown", None));
        assert!(r.data().is_none());
        assert_eq!(s.type_name(), Some("stream-context"));
    }

    #[test]
    fn resource_shares_or_refers_to_its_data() {
        let cell: Rc<std::cell::Cell<u8>> = Rc::new(std::cell::Cell::new(3));
        let r = Resource::with_handle_rc(1, "stream", Rc::clone(&cell) as Rc<dyn Any>);
        assert_eq!(Rc::strong_count(&cell), 2);
        assert!(r.data().is_none());
        assert!(r.rc::<u32>().is_none());
        let got = r.rc::<std::cell::Cell<u8>>().expect("shared data");
        assert!(Rc::ptr_eq(&got, &cell));
        drop(got);
        let w = Resource::with_handle_weak(2, "stream", Rc::downgrade(&cell) as Weak<dyn Any>);
        assert!(w.is_weak() && !r.is_weak());
        assert_eq!(Rc::strong_count(&cell), 2);
        assert!(w
            .upgrade::<std::cell::Cell<u8>>()
            .is_some_and(|c| c.get() == 3));
        assert!(w.rc::<std::cell::Cell<u8>>().is_none());
        drop(r);
        assert_eq!(Rc::strong_count(&cell), 1);
        drop(cell);
        assert!(w.upgrade::<std::cell::Cell<u8>>().is_none());
        w.close();
        assert!(!w.is_weak());
    }

    /// A resource has the type it was made with however the types of the
    /// resources made alternate: the last-hit cache of `kind_index`
    /// answers only for the name it holds.
    /// `EG(regular_list)` lists each resource under its number while a
    /// handle to it lives, closed or not; a second block made with a
    /// listed number is not listed. Resources made outside a request wait
    /// aside; the request's first resource builds the table with them, in
    /// the prealloc scope. After `zend_destroy_rsrc_list` a resource of the
    /// old list is in none.
    #[test]
    fn regular_list_holds_live_resources_by_number() {
        thread_local! {
            static HIDDEN: Cell<u32> = const { Cell::new(0) };
        }
        Resource::set_list_prealloc(|f| {
            HIDDEN.with(|h| h.set(h.get() + 1));
            f();
        });
        Resource::destroy_list();
        let a = Resource::with_handle(901, "list-test", None);
        let b = Resource::with_handle(902, "list-test", None);
        let dup = Resource::with_handle(901, "list-test", None);
        let found = Resource::find(901).expect("listed");
        assert!(Resource::ptr_eq(&found, &a) && !Resource::ptr_eq(&found, &dup));
        assert_eq!(a.refcount(), 2);
        drop(found);
        b.close();
        let numbers = || -> Vec<i64> { Resource::listed().into_iter().map(|(h, _)| h).collect() };
        assert_eq!(numbers(), [901, 902]);
        drop(b);
        assert!(Resource::find(902).is_none());
        drop(dup);
        assert!(Resource::find(901).is_some_and(|r| Resource::ptr_eq(&r, &a)));

        Resource::begin_request();
        let hidden = HIDDEN.with(Cell::get);
        let c = Resource::with_handle(903, "list-test", None);
        assert_eq!(HIDDEN.with(Cell::get), hidden + 1);
        let more: Vec<Resource> = (904..=920)
            .map(|h| Resource::with_handle(h, "list-test", None))
            .collect();
        assert_eq!(HIDDEN.with(Cell::get), hidden + 1);
        assert_eq!(
            numbers(),
            [901].into_iter().chain(903..=920).collect::<Vec<_>>()
        );
        assert!(Resource::find(910).is_some_and(|r| Resource::ptr_eq(&r, &more[6])));
        drop(more);
        assert_eq!(numbers(), [901, 903]);

        Resource::destroy_list();
        assert!(Resource::find(901).is_none());
        drop(a);
        let d = Resource::with_handle(901, "list-test", None);
        assert!(Resource::find(901).is_some_and(|r| Resource::ptr_eq(&r, &d)));
        drop((c, d));
        assert!(Resource::listed().is_empty());
        Resource::destroy_list();
    }

    /// A type a module registers is known before any resource of it.
    #[test]
    fn registered_types_are_known_before_use() {
        assert!(!Resource::type_registered(b"list-test-registered"));
        Resource::register_type("list-test-registered");
        assert!(Resource::type_registered(b"list-test-registered"));
    }

    #[test]
    fn resource_types_survive_alternating_kinds() {
        const A: &str = "kind-cache-test-a";
        const B: &str = "kind-cache-test-b";
        for (handle, kind) in (1..).zip([A, B, B, A, A, B, A]) {
            let r = Resource::with_handle(handle, kind, None);
            assert_eq!(r.kind(), kind);
            assert_eq!(r.handle(), handle);
        }
        // The same name at another address is the same type.
        let other: &'static str = String::from(A).leak();
        assert_eq!(Resource::with_handle(9, other, None).kind(), A);
    }

    #[test]
    fn resource_data_borrows_like_a_refcell() {
        let r = Resource::with_handle(1, "stream", None);
        {
            let a = r.data();
            let b = r.data();
            assert!(a.is_none() && b.is_none());
        }
        *r.data_mut() = Some(Box::new(1i64));
        let d = r.data();
        let p = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(r.data_mut())));
        assert!(p.is_err());
        drop(d);
        assert!(r.data().is_some());
        let shared = Resource::with_handle_rc(2, "stream", Rc::new(0u8) as Rc<dyn Any>);
        let p = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(shared.data_mut())));
        assert!(p.is_err());
        assert!(shared.with_data(|_: &mut u8| ()).is_none());
    }

    /// `GC_MAY_LEAK` reads the object's own mark, also through a reference:
    /// a marked object is not offered to its collector again; one of a type
    /// without a mark always is, and an array until it is buffered.
    #[test]
    fn a_marked_object_is_no_new_root() {
        #[repr(C)]
        struct Marked {
            other: u32,
            flags: Cell<u32>,
            offered: Cell<u32>,
        }
        impl ObjFamily for Marked {
            const ROOTED: (usize, u32) = (std::mem::offset_of!(Marked, flags), 0b110);
        }
        impl PhpObject for Marked {
            fn handle(&self) -> u32 {
                1
            }
            fn class_name(&self) -> ZStr {
                ZStr::from("Marked")
            }
            fn as_any(&self) -> &dyn Any {
                self
            }
            unsafe fn possible_root(o: &Obj) {
                let m = o.downcast_ref::<Marked>().expect("a Marked");
                m.offered.set(m.offered.get() + 1);
            }
        }
        let new = Marked {
            other: u32::MAX,
            flags: Cell::new(0b1001),
            offered: Cell::new(0),
        };
        // SAFETY: the type is its own family.
        let o = unsafe { Obj::new_in_family::<Marked, Marked>(new) };
        let m = o.downcast_ref::<Marked>().expect("a Marked");
        assert_eq!(m.other, u32::MAX);
        let v = Value::Object(o.clone());
        let r = PhpRef::new(v.clone());
        let was = crate::ref_roots::set_recording(true);
        for (flags, may_leak) in [(0b1001, true), (0b1011, false), (0b1101, false), (0, true)] {
            m.flags.set(flags);
            assert_eq!((v.may_leak(), r.may_leak()), (may_leak, may_leak));
            let before = m.offered.get();
            drop(r.clone());
            drop(Value::Reference(r.clone()));
            let offered = m.offered.get() - before;
            assert_eq!(offered, if may_leak { 2 } else { 0 }, "{flags:b}");
        }
        crate::ref_roots::set_recording(was);

        assert!(Value::Object(Obj::dummy("X")).may_leak());
        let list = ZArray::from_values([Value::Int(1)]);
        assert!(Value::Array(list.clone()).may_leak());
        for v in [
            Value::empty_array(),
            Value::Int(1),
            Value::from("s"),
            Value::Reference(r),
        ] {
            assert!(!v.may_leak(), "{v:?}");
        }
    }

    /// `ty_in` agrees with `kind()` for every type.
    #[test]
    fn ty_in_matches_kind() {
        let vals = [
            Value::UNDEF,
            Value::Null,
            Value::Bool(false),
            Value::Bool(true),
            Value::Int(1),
            Value::Float(1.0),
            Value::from("s"),
            Value::empty_array(),
            Value::Object(Obj::dummy("X")),
            Value::Reference(PhpRef::new(Value::Null)),
        ];
        for v in &vals {
            let k = v.kind();
            assert_eq!(v.ty_in(tymask::UNDEF), matches!(k, Kind::Undef));
            assert_eq!(
                v.ty_in(tymask::NULL | tymask::UNDEF),
                matches!(k, Kind::Null | Kind::Undef)
            );
            assert_eq!(v.ty_in(tymask::BOOL), matches!(k, Kind::Bool(_)));
            assert_eq!(
                v.ty_in(tymask::LONG | tymask::DOUBLE),
                matches!(k, Kind::Int(_) | Kind::Float(_))
            );
            assert_eq!(v.ty_in(tymask::STRING), matches!(k, Kind::Str(_)));
            assert_eq!(
                v.ty_in(tymask::ARRAY | tymask::OBJECT),
                matches!(k, Kind::Array(_) | Kind::Object(_))
            );
            assert_eq!(v.ty_in(tymask::REFERENCE), matches!(k, Kind::Reference(_)));
        }
    }

    /// The view of every type, with the payload read in place.
    #[test]
    fn kind_views_every_type() {
        assert!(Value::UNDEF.ty_in(crate::tymask::UNDEF));
        assert!(Value::Null.ty_in(crate::tymask::NULL));
        assert!(matches!(Value::Bool(false).kind(), Kind::Bool(false)));
        assert!(matches!(Value::Bool(true).kind(), Kind::Bool(true)));
        assert!(matches!(Value::Int(-7).kind(), Kind::Int(-7)));
        assert!(
            matches!(Value::Float(2.5).kind(), Kind::Float(x) if x.to_bits() == 2.5f64.to_bits())
        );
        let s = Value::Str(ZStr::from("a counted string, long enough"));
        assert!(
            matches!(s.kind(), Kind::Str(z) if z.as_bytes() == b"a counted string, long enough")
        );
        let a = Value::Array(ZArray::from_values([Value::Int(1), Value::Int(2)]));
        assert!(matches!(a.kind(), Kind::Array(x) if x.len() == 2));
        assert!(matches!(Value::empty_array().kind(), Kind::Array(x) if x.is_empty()));
        let r = Value::Reference(PhpRef::new(Value::Int(3)));
        assert!(matches!(r.kind(), Kind::Reference(p) if p.get().as_int() == Some(3)));
        let o = Value::Object(Obj::dummy("X"));
        assert!(o.ty_in(crate::tymask::OBJECT));
        // The tag is the type code (both booleans `IS_FALSE`).
        for (v, code) in [
            (Value::Int(1), ty::LONG),
            (Value::Bool(true), ty::FALSE),
            (Value::Null, ty::NULL),
        ] {
            // SAFETY: `Kind` is `repr(u8)`: its first byte is the tag.
            let tag = unsafe { *std::ptr::from_ref(&v.kind()).cast::<u8>() };
            assert_eq!(tag, code);
        }
    }

    #[test]
    fn header_type_id_is_the_payload_type() {
        let o = Obj::dummy("X");
        assert_eq!(o.header_type_id(), TypeId::of::<Dummy>());
        assert_ne!(o.header_type_id(), TypeId::of::<u32>());
        // SAFETY: tested just above.
        let p = unsafe { o.downcast_ref_unchecked::<Dummy>() };
        assert!(std::ptr::eq(p, o.downcast_ref::<Dummy>().expect("payload")));
        assert_eq!(p.class, "X");
    }

    /// The header is the two counts and one pointer to what every block of
    /// the payload's type shares; the payload follows it at 16.
    #[test]
    fn object_header_is_two_counts_and_one_pointer() {
        assert_eq!(size_of::<ObjHead>(), 16);
        assert_eq!(obj_payload_offset::<Dummy>(), 16);
        let a = Obj::dummy("A");
        let b = Obj::dummy("B");
        // One shared static per payload type.
        assert!(std::ptr::eq(a.head().meta, b.head().meta));
        assert_eq!(a.head().meta.size, size_of::<ObjBox<Dummy>>());
        assert_eq!(a.class_name(), "A");
        assert_eq!(
            Obj::addr_of_payload(a.downcast_ref::<Dummy>().expect("payload")),
            a.addr()
        );
    }

    /// A weak handle outlives the payload; the block goes with the last
    /// handle, of the size its type's static gives. A handle packed into a
    /// word and unpacked again is the same one.
    #[test]
    fn weak_handles_outlive_the_payload_and_pack_into_a_word() {
        let o = Obj::dummy("W");
        let w = o.downgrade();
        let raw = w.clone().into_raw();
        assert_eq!(raw.as_ptr() as usize % 8, 0);
        // SAFETY: from `into_raw`, given back once.
        let back = unsafe { ObjWeak::from_raw(raw) };
        assert!(ObjWeak::ptr_eq(&back, &w));
        assert_eq!(o.weak_count(), 2);
        drop(o);
        assert!(w.upgrade().is_none());
        assert_eq!(back.strong_count(), 0);
        drop((w, back));
        let empty = ObjWeak::new();
        assert!(empty.upgrade().is_none());
    }

    /// `Value::release` is `drop`: each counted type loses one count, the
    /// last holder is freed, and nothing uncounted is touched.
    #[test]
    fn release_matches_drop() {
        let text = "a string long enough to need a counted block";
        let s = Value::Str(ZStr::from(text));
        let t = s.clone();
        s.release();
        assert!(matches!(t.kind(), Kind::Str(x) if x.as_bytes() == text.as_bytes()));
        t.release();

        let a = ZArray::from_values([Value::Int(1)]);
        let v = Value::Array(a.clone());
        assert_eq!(a.refcount(), 2);
        v.release();
        assert_eq!(a.refcount(), 1);
        Value::Array(a).release();

        let o = Obj::dummy("X");
        let v = Value::Object(o.clone());
        assert_eq!(o.refcount(), 2);
        v.release();
        assert_eq!(o.refcount(), 1);
        let weak = o.downgrade();
        Value::Object(o).release();
        assert!(weak.upgrade().is_none());

        let r = PhpRef::new(Value::Int(3));
        let v = Value::Reference(r.clone());
        assert_eq!(r.refcount(), 2);
        v.release();
        assert_eq!(r.refcount(), 1);
        Value::Reference(r).release();

        let res = Resource::new("test", None);
        let v = Value::Resource(res.clone());
        assert_eq!(res.refcount(), 2);
        v.release();
        assert_eq!(res.refcount(), 1);
        Value::Resource(res).release();

        Value::Null.release();
        Value::Int(1).release();
        Value::Str(ZStr::from("x")).release();
        Value::empty_array().release();
        Value::release_opt(None);
        let o = Obj::dummy("Y");
        Value::release_opt(Some(Value::Object(o.clone())));
        assert_eq!(o.refcount(), 1);
    }
}
