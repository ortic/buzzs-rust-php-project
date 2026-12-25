// Derived from php-src Zend/zend_hash.c, Zend/zend_variables.h. Similarity metric to original: 6%
//   Copyright © Zend Technologies Ltd., a subsidiary company of Perforce Software, Inc., and Contributors.
//   Authors: Andi Gutmans <andi@php.net>, Zeev Suraski <zeev@php.net>, Dmitry Stogov <dmitry@php.net>
// Rust port: Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// SPDX-License-Identifier: BSD-3-Clause
//! PHP arrays: [`HashTable`], the ordered hash table of `Zend/zend_hash.c`,
//! and [`ZArray`], the counted copy-on-write handle a [`Value`] holds
//! (`zend_array*`).
//!
//! # The memory is php-src's
//!
//! A table is one block. For a hash it is `nTableSize` 32-bit chain heads,
//! then `nTableSize` 32-byte buckets; the table points at the first bucket
//! and the heads are at negative offsets (`HT_HASH`), so that the head for a
//! hash `h` is the word at index `(int32_t)(h | nTableMask)` and nothing
//! else is computed. A bucket is the value (16 bytes) and the key (16
//! bytes). php-src keeps the chain link in the value's spare word
//! (`Z_NEXT`) and the hash beside the key; here both live in the seven
//! bytes of the key that hold nothing, so a bucket reads as an ordinary
//! `(Option<Value>, ArrayKey)` and still costs 32 bytes:
//!
//! ```text
//! bucket   0        8        16   17      20       24       32
//!          | value tag, word | tag | h:24 | next:32 | integer or string |
//! ```
//!
//! One 32-bit compare of the word at 16 tests "is this kind of key" and
//! "are 24 bits of the hash the same"; one more compare of the word at 24
//! is the integer, or the string by identity (an interned string, a
//! literal, a string of 7 bytes or fewer). Only then are bytes compared.
//!
//! A list (keys 0, 1, 2 ...) is packed: a plain vector of 16-byte values
//! with no keys (`HASH_FLAG_PACKED`). Two empty chain heads stand in front
//! of it, as in php-src (`HT_MIN_MASK`), so a string lookup in a list, or
//! in a table that has no block yet, misses without testing what it is in.
//!
//! # What else is taken from php-src
//!
//! * Insertion order is storage order; a deleted element leaves a hole
//!   (`IS_UNDEF`) that the next rehash squeezes out (`zend_hash_rehash`).
//! * A new table allocates nothing until its first element says whether it
//!   is a list or a hash (`HASH_FLAG_UNINITIALIZED`); the size asked for is
//!   remembered until then.
//! * A table whose keys are all integers or uncounted strings says so
//!   (`HASH_FLAG_STATIC_KEYS`): copying and destroying it never looks at a
//!   key.
//! * A copy is the block copied and the counts raised in one pass
//!   (`zend_array_dup`); a list of known length is filled through a pointer
//!   and the counters written once (`ZEND_HASH_FILL`).
//! * A key known to be new is appended without a probe
//!   (`zend_hash_add_new`).
//! * The empty array is not allocated (`zend_empty_array`).
//! * Integer-like string keys are integers (`ZEND_HANDLE_NUMERIC_STR`), the
//!   first byte deciding almost every time.
//! * The next free index starts unset (`ZEND_LONG_MIN`), so `$a[-5] = 1;
//!   $a[] = 2;` gives key -4.
//!
//! One thing differs: iterating hands out `&ArrayKey`, and a packed array
//! stores no keys, so its keys are borrowed from a table of the integers
//! 0, 1, 2 ... that all packed arrays share ([`int_key`]).
//!
//! Every operation is measured against C by `perf/bench/array-bench`.

use crate::hint::unexpected;
use crate::numeric::handle_numeric_str;
use crate::string::{self, ZStr};
use crate::value::{addref_raw_n, drop_raw, ty, Slot, Value};
#[allow(unused_imports)]
use crate::value::{Kind, KindMut, Owned};
use php_memlimit::value_alloc as alloc;
use std::alloc::Layout;
use std::borrow::Cow;
use std::cell::Cell;
use std::fmt;
use std::marker::PhantomData;
use std::ops::Deref;
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicPtr, Ordering as Atomic};

/// An array key: an integer or a string that is not integer-like.
///
/// The last 16 bytes of php-src's `Bucket`, exactly: `h` (the integer, or
/// the string's hash) at offset 0 and `key` (the string, or null for an
/// integer) at offset 8 (`Zend/zend_types.h`, `struct _Bucket`), so a
/// bucket's key is borrowed in place. Matched through [`ArrayKey::kind`].
#[repr(C)]
pub struct ArrayKey {
    /// `h`: the integer key, or the string key's hash (`ZSTR_H`).
    h: u64,
    /// `key`: the string key, or null for an integer key.
    key: Option<ZStr>,
}

const _: () = {
    assert!(size_of::<ArrayKey>() == 16 && align_of::<ArrayKey>() == 8);
    assert!(std::mem::offset_of!(ArrayKey, h) == 0);
    assert!(std::mem::offset_of!(ArrayKey, key) == 8);
};

/// An [`ArrayKey`] by its kind, borrowed: for `match`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyRef<'a> {
    /// An integer key (`key == NULL`).
    Int(&'a i64),
    /// A string key.
    Str(&'a ZStr),
}

/// An [`ArrayKey`] taken apart, owning its string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyOwned {
    /// An integer key.
    Int(i64),
    /// A string key.
    Str(ZStr),
}

/// The constructors keep the names the keys had as enum variants.
#[allow(non_snake_case)]
impl ArrayKey {
    /// An integer key: `h` is the integer, `key` null.
    #[inline(always)]
    #[must_use]
    pub const fn Int(i: i64) -> ArrayKey {
        ArrayKey {
            h: i as u64,
            key: None,
        }
    }

    /// A string key: `h` is the string's hash (`ZSTR_H`), `key` the string.
    #[inline(always)]
    #[must_use]
    pub fn Str(s: ZStr) -> ArrayKey {
        ArrayKey {
            h: s.hash_value(),
            key: Some(s),
        }
    }

    /// The key by its kind.
    #[inline(always)]
    #[must_use]
    pub fn kind(&self) -> KeyRef<'_> {
        match &self.key {
            None => {
                // SAFETY: `i64` and `u64` have the same layout.
                KeyRef::Int(unsafe { &*std::ptr::from_ref(&self.h).cast::<i64>() })
            }
            Some(s) => KeyRef::Str(s),
        }
    }

    /// The key taken apart.
    #[inline(always)]
    #[must_use]
    pub fn into_owned(self) -> KeyOwned {
        match self.key {
            None => KeyOwned::Int(self.h as i64),
            Some(s) => KeyOwned::Str(s),
        }
    }

    /// `h`: the integer key, or the string key's hash.
    #[inline(always)]
    #[must_use]
    pub const fn h(&self) -> u64 {
        self.h
    }

    /// Whether this is an integer key (`key == NULL`).
    #[inline(always)]
    #[must_use]
    pub const fn is_int(&self) -> bool {
        self.key.is_none()
    }
}

impl From<KeyOwned> for ArrayKey {
    #[inline(always)]
    fn from(k: KeyOwned) -> ArrayKey {
        match k {
            KeyOwned::Int(i) => ArrayKey::Int(i),
            KeyOwned::Str(s) => ArrayKey::Str(s),
        }
    }
}

impl Clone for ArrayKey {
    #[inline(always)]
    fn clone(&self) -> ArrayKey {
        ArrayKey {
            h: self.h,
            key: self.key.clone(),
        }
    }
}

impl PartialEq for ArrayKey {
    #[inline]
    fn eq(&self, other: &ArrayKey) -> bool {
        self.h == other.h && self.key == other.key
    }
}

impl Eq for ArrayKey {}

impl std::hash::Hash for ArrayKey {
    fn hash<S: std::hash::Hasher>(&self, state: &mut S) {
        self.kind().hash(state);
    }
}

impl std::hash::Hash for KeyRef<'_> {
    fn hash<S: std::hash::Hasher>(&self, state: &mut S) {
        match self {
            KeyRef::Int(i) => {
                0u8.hash(state);
                i.hash(state);
            }
            KeyRef::Str(s) => {
                1u8.hash(state);
                s.as_bytes().hash(state);
            }
        }
    }
}

impl fmt::Debug for ArrayKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.kind() {
            KeyRef::Int(i) => f.debug_tuple("Int").field(i).finish(),
            KeyRef::Str(s) => f.debug_tuple("Str").field(s).finish(),
        }
    }
}

impl ArrayKey {
    /// The key a string names: its integer when it is one in canonical
    /// decimal form (`ZEND_HANDLE_NUMERIC_STR`), else the string.
    #[inline]
    #[must_use]
    pub fn from_zstr(s: &ZStr) -> ArrayKey {
        match numeric_key(s.as_bytes()) {
            Some(i) => ArrayKey::Int(i),
            None => ArrayKey::Str(s.clone()),
        }
    }

    /// As [`from_zstr`](Self::from_zstr), consuming an owned [`ZStr`] without
    /// cloning when the key is not a canonical integer string.
    #[inline]
    #[must_use]
    pub fn from_zstr_owned(s: ZStr) -> ArrayKey {
        match numeric_key(s.as_bytes()) {
            Some(i) => ArrayKey::Int(i),
            None => ArrayKey::Str(s),
        }
    }

    /// As [`from_zstr`](Self::from_zstr), from bytes.
    #[inline]
    #[must_use]
    pub fn from_bytes(s: &[u8]) -> ArrayKey {
        match numeric_key(s) {
            Some(i) => ArrayKey::Int(i),
            None => ArrayKey::Str(ZStr::new(s)),
        }
    }

    /// The key as a value (`ZVAL_LONG` / `ZVAL_STR_COPY`).
    #[inline]
    #[must_use]
    pub fn to_value(&self) -> Value {
        match self.kind() {
            KeyRef::Int(i) => Value::Int(*i),
            KeyRef::Str(s) => Value::Str(s.clone()),
        }
    }

    /// The key as a string: an integer in decimal (`zend_long_to_str`).
    #[inline]
    #[must_use]
    pub fn to_zstr(&self) -> ZStr {
        match self.kind() {
            KeyRef::Int(i) => ZStr::from_long(*i),
            KeyRef::Str(s) => s.clone(),
        }
    }

    /// The key's bytes, an integer in decimal.
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        match self.kind() {
            KeyRef::Int(i) => {
                let mut buf = [0u8; string::LONG_MAX_LEN];
                string::format_long(*i, &mut buf).to_vec()
            }
            KeyRef::Str(s) => s.as_bytes().to_vec(),
        }
    }
}

impl fmt::Display for ArrayKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.kind() {
            KeyRef::Int(i) => write!(f, "{i}"),
            KeyRef::Str(s) => fmt::Display::fmt(s, f),
        }
    }
}

/// `ZEND_HANDLE_NUMERIC_STR`: the integer a string key stands for. As in
/// php-src the first byte settles almost every key without a call.
#[inline(always)]
fn numeric_key(b: &[u8]) -> Option<i64> {
    match b.first() {
        Some(&c) if c <= b'9' && (c >= b'0' || c == b'-') => handle_numeric_str(b),
        _ => None,
    }
}

impl From<i64> for ArrayKey {
    #[inline(always)]
    fn from(i: i64) -> ArrayKey {
        ArrayKey::Int(i)
    }
}
impl From<i32> for ArrayKey {
    #[inline(always)]
    fn from(i: i32) -> ArrayKey {
        ArrayKey::Int(i64::from(i))
    }
}
impl From<usize> for ArrayKey {
    #[inline(always)]
    fn from(i: usize) -> ArrayKey {
        ArrayKey::Int(i as i64)
    }
}
impl From<ZStr> for ArrayKey {
    #[inline]
    fn from(s: ZStr) -> ArrayKey {
        match numeric_key(s.as_bytes()) {
            Some(i) => ArrayKey::Int(i),
            None => ArrayKey::Str(s),
        }
    }
}
impl From<&ZStr> for ArrayKey {
    #[inline]
    fn from(s: &ZStr) -> ArrayKey {
        ArrayKey::from_zstr(s)
    }
}
impl From<&str> for ArrayKey {
    #[inline]
    fn from(s: &str) -> ArrayKey {
        ArrayKey::from_bytes(s.as_bytes())
    }
}
impl From<&[u8]> for ArrayKey {
    #[inline]
    fn from(s: &[u8]) -> ArrayKey {
        ArrayKey::from_bytes(s)
    }
}
impl From<String> for ArrayKey {
    #[inline]
    fn from(s: String) -> ArrayKey {
        ArrayKey::from_bytes(s.as_bytes())
    }
}
impl From<&ArrayKey> for ArrayKey {
    #[inline]
    fn from(k: &ArrayKey) -> ArrayKey {
        k.clone()
    }
}

/// A string key as a lookup takes it: bytes (`zend_hash_str_find`, hashed
/// on the spot) or a string handle (`zend_hash_find`, whose cached hash and
/// identity are used).
pub trait StrKey {
    /// The key's bytes.
    fn key_bytes(&self) -> &[u8];
    /// The key's handle, when it is one.
    #[inline(always)]
    fn key_zstr(&self) -> Option<&ZStr> {
        None
    }
}
impl StrKey for [u8] {
    #[inline(always)]
    fn key_bytes(&self) -> &[u8] {
        self
    }
}
impl<const N: usize> StrKey for [u8; N] {
    #[inline(always)]
    fn key_bytes(&self) -> &[u8] {
        self
    }
}
impl StrKey for str {
    #[inline(always)]
    fn key_bytes(&self) -> &[u8] {
        self.as_bytes()
    }
}
impl StrKey for String {
    #[inline(always)]
    fn key_bytes(&self) -> &[u8] {
        self.as_bytes()
    }
}
impl StrKey for Vec<u8> {
    #[inline(always)]
    fn key_bytes(&self) -> &[u8] {
        self
    }
}
impl StrKey for Box<[u8]> {
    #[inline(always)]
    fn key_bytes(&self) -> &[u8] {
        self
    }
}
impl StrKey for Cow<'_, [u8]> {
    #[inline(always)]
    fn key_bytes(&self) -> &[u8] {
        self
    }
}
impl StrKey for Cow<'_, str> {
    #[inline(always)]
    fn key_bytes(&self) -> &[u8] {
        self.as_bytes()
    }
}
impl StrKey for ZStr {
    #[inline(always)]
    fn key_bytes(&self) -> &[u8] {
        self.as_bytes()
    }
    #[inline(always)]
    fn key_zstr(&self) -> Option<&ZStr> {
        Some(self)
    }
}
impl<T: StrKey + ?Sized> StrKey for &T {
    #[inline(always)]
    fn key_bytes(&self) -> &[u8] {
        (**self).key_bytes()
    }
    #[inline(always)]
    fn key_zstr(&self) -> Option<&ZStr> {
        (**self).key_zstr()
    }
}

/// `HT_MIN_SIZE`.
const MIN_SIZE: u32 = 8;
/// `HT_INVALID_IDX`.
const INVALID: u32 = u32::MAX;
/// `HT_MAX_SIZE`.
const MAX_SIZE: u32 = 0x4000_0000;
/// `HT_MIN_MASK`: the mask of a table with two chain heads, both empty.
const MIN_MASK: u32 = (-2i32) as u32;

/// `HASH_FLAG_PACKED`.
const PACKED: u32 = 1;
/// `HASH_FLAG_STATIC_KEYS`: no key is a counted string.
const STATIC_KEYS: u32 = 2;
/// `nIteratorsCount`: `foreach`-by-reference positions registered with
/// the table, in bits 2 to 7; [`ITER_OVERFLOW`] is sticky
/// (`HT_ITERATORS_OVERFLOW`).
const ITER_SHIFT: u32 = 2;
const ITER_MASK: u32 = 0x3f << ITER_SHIFT;
const ITER_OVERFLOW: u32 = 0x3f;
/// The chain heads are reset (`HT_HASH_RESET`): every key lookup misses,
/// iteration sees the elements ([`ZArray::index_reset`]). A copy relinks.
/// `HASH_FLAG_HAS_EMPTY_IND`: some `IS_INDIRECT` entry points at a value
/// now `IS_UNDEF`, so the stored element count is too high until the next
/// count reads it. C sets this when a symbol is unset through its table
/// (`zend_hash_del_ind`, `Zend/zend_hash.c`) and recomputes lazily in
/// `zend_array_count` (its `zend_array_recalc_elements`). Our symbol
/// tables never shrink their count, so a consumer must not read `count`
/// past such a table without this check.
const HAS_EMPTY_IND: u32 = 1 << 13;
const INDEX_RESET: u32 = 1 << 16;
/// Non-empty, hole-free read-only literal array with static keys and zero
/// refcounted element values (`IS_ARRAY_IMMUTABLE` fast path in `dup_into`
/// and `free_array_with`). Cleared on any mutable access or `dup_into`.
const IMMUTABLE_LEAF: u32 = 1 << 17;
/// The size asked for at creation, as a power of two, until the first
/// element allocates the block.
const HINT_SHIFT: u32 = 8;

/// The two empty chain heads every table without a block of its own reads.
static EMPTY_HEADS: [u32; 2] = [INVALID; 2];

// -- the keys of packed arrays -----------------------------------------------

const KEY_CHUNK: usize = 4096;

/// A run of consecutive integer keys.
#[repr(transparent)]
struct IntKeys([ArrayKey; KEY_CHUNK]);
// SAFETY: it holds only `ArrayKey::Int`s, which are plain integers, and it
// is never written once built.
unsafe impl Sync for IntKeys {}

/// The keys 0 .. 4095, built into the program: most lists are shorter.
static FIRST_KEYS: IntKeys = {
    // Newer compilers refuse a drop of the array in a constant, so it is
    // written through a pointer and never dropped.
    let mut a = std::mem::ManuallyDrop::new([const { ArrayKey::Int(0) }; KEY_CHUNK]);
    let p = (&raw mut a).cast::<ArrayKey>();
    let mut i = 0;
    while i < KEY_CHUNK {
        // SAFETY: `i` is in bounds, and an integer key owns nothing, so the
        // old value needs no drop.
        unsafe { p.add(i).write(ArrayKey::Int(i as i64)) };
        i += 1;
    }
    IntKeys(std::mem::ManuallyDrop::into_inner(a))
};

/// The runs after the first, built when a list that long is first walked
/// and kept for the life of the process.
static MORE_KEYS: [AtomicPtr<IntKeys>; MAX_SIZE as usize / KEY_CHUNK] =
    [const { AtomicPtr::new(ptr::null_mut()) }; MAX_SIZE as usize / KEY_CHUNK];

/// The key of element `i` of a packed array.
#[inline(always)]
fn int_key(i: u32) -> &'static ArrayKey {
    if (i as usize) < KEY_CHUNK {
        &FIRST_KEYS.0[i as usize]
    } else {
        int_key_far(i)
    }
}

#[inline(never)]
fn int_key_far(i: u32) -> &'static ArrayKey {
    let chunk = i as usize / KEY_CHUNK;
    let slot = &MORE_KEYS[chunk];
    let mut p = slot.load(Atomic::Acquire);
    if p.is_null() {
        let base = (chunk * KEY_CHUNK) as i64;
        let keys: Box<[ArrayKey]> = (0..KEY_CHUNK as i64)
            .map(|j| ArrayKey::Int(base + j))
            .collect();
        let fresh = Box::into_raw(keys).cast::<IntKeys>();
        match slot.compare_exchange(ptr::null_mut(), fresh, Atomic::AcqRel, Atomic::Acquire) {
            Ok(_) => p = fresh,
            Err(theirs) => {
                // SAFETY: `fresh` came from the box above and nobody saw it.
                drop(unsafe {
                    Box::from_raw(ptr::slice_from_raw_parts_mut(
                        fresh.cast::<ArrayKey>(),
                        KEY_CHUNK,
                    ))
                });
                p = theirs;
            }
        }
    }
    // SAFETY: a published run is never freed or written.
    unsafe { &(*p).0[i as usize % KEY_CHUNK] }
}

// -- buckets -----------------------------------------------------------------

/// A hash element: php-src's `Bucket`, exactly (`Zend/zend_types.h`,
/// `struct _Bucket`): `val` (a [`Value`], the `zval`) at offset 0, `h` at
/// 16, `key` at 24. A deleted element's value is `IS_UNDEF`. The chain link
/// is `Z_NEXT(p->val)`, the value's `u2` (offset 12), as in C; so a value
/// is written into a bucket only through [`b_set_val`], which keeps `u2`
/// as `ZVAL_COPY_VALUE` does.
#[repr(C)]
struct Bucket {
    val: Value,
    key: ArrayKey,
}

const _: () = {
    assert!(size_of::<Bucket>() == 32);
    assert!(std::mem::offset_of!(Bucket, val) == 0);
    assert!(std::mem::offset_of!(Bucket, key) == 16);
};

/// The value of a bucket a hash chain led to: always an element, as a
/// removed one leaves its chain before it becomes a hole (as in php-src,
/// whose lookups return `&p->val` untested).
///
/// # Safety
///
/// `b` is a live bucket found through a chain, borrowed for `'a`.
#[inline(always)]
unsafe fn chained_val<'a>(b: *mut Bucket) -> &'a mut Value {
    // SAFETY: the caller's.
    unsafe {
        debug_assert!(!(*b).val.is_undef());
        &mut (*b).val
    }
}

/// `Z_NEXT(p->val)`: the next element of the chain, in the value's `u2`.
#[inline(always)]
unsafe fn b_next(b: *mut Bucket) -> *mut u32 {
    // SAFETY: inside the bucket: `u2` of `val`.
    unsafe { b.cast::<u8>().add(12).cast() }
}

/// `p->h`: the integer key, or the string key's hash.
#[inline(always)]
unsafe fn b_h(b: *mut Bucket) -> *mut u64 {
    // SAFETY: inside the bucket.
    unsafe { b.cast::<u8>().add(16).cast() }
}

/// `p->key`: the string key's handle, or 0 (`NULL`) for an integer key.
#[inline(always)]
unsafe fn b_key(b: *mut Bucket) -> *mut usize {
    // SAFETY: inside the bucket.
    unsafe { b.cast::<u8>().add(24).cast() }
}

/// `ZVAL_COPY_VALUE(&p->val, v)`: the value word and `u1`, not `u2` (the
/// chain link). The old value is not released.
///
/// # Safety
///
/// `b` is a bucket of a live table whose old value needs no release.
#[inline(always)]
unsafe fn b_set_val(b: *mut Bucket, v: Value) {
    // SAFETY: the first 12 bytes of the value replace the bucket's; `u2`
    // stays; the bucket owns what `v` held.
    unsafe {
        let v = std::mem::ManuallyDrop::new(v);
        ptr::copy_nonoverlapping(ptr::from_ref(&*v).cast::<u8>(), b.cast::<u8>(), 12);
    }
}

/// A string key's hash (`ZSTR_H`): what its bucket's `h` holds.
#[inline(always)]
fn str_h(s: &ZStr) -> u64 {
    s.hash_value()
}

/// Returned by [`HashTable::push`] when the next index is taken
/// ("Cannot add element to the array as the next element is already
/// occupied").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NextIndexOccupied;

impl fmt::Display for NextIndexOccupied {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Cannot add element to the array as the next element is already occupied")
    }
}

impl std::error::Error for NextIndexOccupied {}

/// The number of a `foreach`-by-reference position registered with a table
/// (`zend_hash_iterator_add`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct IterId(pub u32);

/// PHP's ordered hash table (`HashTable` / `zend_array` without its count).
#[repr(C)]
pub struct HashTable {
    /// `arData` / `arPacked`: the first element. Chain heads lie in front.
    data: NonNull<u8>,
    /// `nTableMask`: minus the number of chain heads.
    mask: u32,
    /// `nTableSize`: elements there is room for; 0 before the first one.
    cap: u32,
    /// `nNumUsed`: elements stored, holes included.
    used: u32,
    /// `nNumOfElements`.
    count: u32,
    /// `nInternalPointer`.
    pos: u32,
    flags: u32,
    /// `nNextFreeElement`; `i64::MIN` until an integer key is used.
    next_free: i64,
}

const _: () = assert!(size_of::<HashTable>() == 40);

/// The layout a JIT reads a table at (from the table's address).
impl HashTable {
    /// `arData`: the address of the first element (16 bytes each in a
    /// list, a value at its position; holes read as `None`).
    pub const DATA_OFFSET: usize = std::mem::offset_of!(HashTable, data);
    /// `nTableSize`, a `u32`: elements there is room for.
    pub const CAP_OFFSET: usize = std::mem::offset_of!(HashTable, cap);
    /// `nNumUsed`, a `u32`: elements stored, holes included.
    pub const USED_OFFSET: usize = std::mem::offset_of!(HashTable, used);
    /// `nNumOfElements`, a `u32`.
    pub const NUM_ELEMENTS_OFFSET: usize = std::mem::offset_of!(HashTable, count);
    /// The flags, a `u32`; [`PACKED_FLAG`](Self::PACKED_FLAG) says a list.
    pub const FLAGS_OFFSET: usize = std::mem::offset_of!(HashTable, flags);
    /// `HASH_FLAG_PACKED`.
    pub const PACKED_FLAG: u32 = PACKED;
    /// `nNextFreeElement`, an `i64` (`i64::MIN` until an integer key is
    /// used).
    pub const NEXT_FREE_OFFSET: usize = std::mem::offset_of!(HashTable, next_free);
}

/// The table size for `n` elements: `zend_hash_check_size`.
fn size_for(n: usize) -> u32 {
    assert!(
        n <= MAX_SIZE as usize,
        "Possible integer overflow in memory allocation"
    );
    (n as u32).max(MIN_SIZE).next_power_of_two()
}

#[inline(always)]
fn packed_layout(cap: u32) -> Layout {
    // SAFETY: `cap` is at most `MAX_SIZE`: the size cannot overflow.
    unsafe { Layout::from_size_align_unchecked(8 + cap as usize * 16, 8) }
}

#[inline(always)]
fn hash_layout(cap: u32) -> Layout {
    // SAFETY: as above, 36 bytes an element.
    unsafe { Layout::from_size_align_unchecked(cap as usize * 36, 8) }
}

/// The address every table without a block points at: just past two empty
/// chain heads.
#[inline(always)]
const fn no_data() -> NonNull<u8> {
    // SAFETY: one past the end of a static.
    unsafe { NonNull::new_unchecked((&raw const EMPTY_HEADS).cast::<u8>().add(8).cast_mut()) }
}

/// `zend_array_dup_value` for the 16 bytes at `p`, copied from a table
/// of `source`: a reference with no other holder is copied as its value
/// (unless it holds `source` itself), anything else gets one more count.
///
/// # Safety
///
/// `p` holds a bitwise copy of a live `Value` or `Option<Value>` of the
/// table at `source`, whose count is not raised yet.
#[cold]
#[inline(never)]
unsafe fn dup_value_ref(p: *mut u8, source: *const HashTable) -> bool {
    // SAFETY: `p` holds a `Kind::Reference` copied from `source`.
    unsafe {
        if let Kind::Reference(r) = (*p.cast::<Value>()).kind() {
            if r.refcount() == 1 {
                let inner = &*r.as_ptr();
                if !matches!(inner.kind(), Kind::Array(a) if std::ptr::eq(a.table(), source)) {
                    b_set_val(p.cast::<Bucket>(), inner.clone());
                    return true;
                }
            }
        }
        false
    }
}

#[inline(always)]
unsafe fn dup_value(p: *mut u8, source: *const HashTable) {
    // SAFETY: the caller's; a lone reference's copy is replaced without a
    // drop (it took no count), by a copy of its value, which takes one.
    unsafe {
        // Single `u32` load of `type_info` (type byte at +0, type_flags at +1).
        let ti = p.add(crate::value::TYPE_OFFSET).cast::<u32>().read();
        if ti & ((crate::value::IS_TYPE_REFCOUNTED as u32) << 8) == 0 {
            return;
        }
        if unexpected((ti as u8) == ty::REFERENCE) && dup_value_ref(p, source) {
            return;
        }
        let rc = p.cast::<*mut u32>().read();
        *rc = (*rc).wrapping_add(1);
    }
}

/// Duplicates an element for `array_merge` (`zval_add_ref` / `copy_elem`):
/// unwraps a refcount-1 `IS_REFERENCE`, keeps shared references, and copies
/// every other value with a single `type_info` load.
#[inline(always)]
unsafe fn dup_merge_val(vp: *const Value) -> Value {
    // SAFETY: `vp` points to a live, defined `Value` slot.
    unsafe {
        let ti = ptr::read(vp.cast::<u8>().add(crate::value::TYPE_OFFSET).cast::<u32>());
        if ti & (u32::from(crate::value::IS_TYPE_REFCOUNTED) << 8) != 0 {
            if unexpected((ti as u8) == ty::REFERENCE) {
                let r = &*vp.cast::<crate::PhpRef>();
                if r.refcount() == 1 {
                    return r.get();
                }
            }
            let rc = ptr::read(vp.cast::<*mut u32>());
            *rc = (*rc).wrapping_add(1);
        }
        let mut out = std::mem::MaybeUninit::<Value>::uninit();
        let dst = out.as_mut_ptr().cast::<u8>();
        ptr::copy_nonoverlapping(vp.cast::<u8>(), dst, 12);
        ptr::write(dst.add(12).cast::<u32>(), 0);
        out.assume_init()
    }
}

/// Copies `n` packed elements (16 bytes each) from `src` to `dst` in one
/// pass while raising refcounts (`zend_array_dup_packed_elements`).
#[inline(always)]
unsafe fn dup_packed_elements(src: *const u8, dst: *mut u8, n: usize, source: *const HashTable) {
    // SAFETY: `src` holds `n` initialised 16-byte slots; `dst` is non-overlapping.
    unsafe {
        ptr::copy_nonoverlapping(src, dst, n * 16);
        let end = src.add(n * 16);
        let mut s = src;
        while s != end {
            if *s.add(crate::value::TYPE_FLAGS_OFFSET) != 0 {
                if unexpected(*s.add(crate::value::TYPE_OFFSET) == ty::REFERENCE)
                    && dup_value_ref(dst.add(s as usize - src as usize), source)
                {
                    // Unwrapped lone reference already copied its target.
                } else {
                    let rc = s.cast::<*mut u32>().read();
                    *rc = (*rc).wrapping_add(1);
                }
            }
            s = s.add(16);
        }
    }
}

/// Raises refcounts on `n` already-copied hash buckets in `dst`, reading
/// type tags, refcount pointers, and key words from `src` to avoid
/// store-to-load forwarding stalls right after `memcpy`.
#[inline(always)]
unsafe fn dup_hash_counts<const STR_KEYS: bool>(
    src: *const u8,
    dst: *mut u8,
    n: usize,
    source: *const HashTable,
) {
    // SAFETY: the caller copied `n` initialised 32-byte buckets from `src` to `dst`.
    unsafe {
        let end = src.add(n * 32);
        let mut s = src;
        while s != end {
            if *s.add(crate::value::TYPE_FLAGS_OFFSET) != 0 {
                if unexpected(*s.add(crate::value::TYPE_OFFSET) == ty::REFERENCE)
                    && dup_value_ref(dst.add(s as usize - src as usize), source)
                {
                    // Unwrapped lone reference already copied its target into `dst`.
                } else {
                    let rc = s.cast::<*mut u32>().read();
                    *rc = (*rc).wrapping_add(1);
                }
            }
            if STR_KEYS {
                let kw = s.add(24).cast::<u64>().read();
                if (kw & 3) == 0 && kw != 0 {
                    let rc = kw as usize as *mut u32;
                    *rc = (*rc).wrapping_add(1);
                }
            }
            s = s.add(32);
        }
    }
}

/// Raises the count of the string a key word holds, if it is counted.
#[inline(always)]
unsafe fn key_addref(bits: u64) {
    if bits & 3 == 0 {
        // SAFETY: a counted string block starts with its 32-bit count.
        unsafe {
            let rc = bits as usize as *mut u32;
            *rc = (*rc).wrapping_add(1);
        }
    }
}

impl HashTable {
    /// An empty table (`zend_hash_init`): nothing is allocated until the
    /// first element.
    #[inline]
    #[must_use]
    pub const fn new() -> HashTable {
        HashTable {
            data: no_data(),
            mask: MIN_MASK,
            cap: 0,
            used: 0,
            count: 0,
            pos: 0,
            flags: PACKED | STATIC_KEYS,
            next_free: i64::MIN,
        }
    }

    /// An empty table that will hold about `n` elements (`zend_new_array`):
    /// the block is allocated, that large, by the first element, as a list
    /// or as a hash according to its key.
    #[inline]
    #[must_use]
    pub fn with_capacity(n: usize) -> HashTable {
        let mut t = HashTable::new();
        if n > MIN_SIZE as usize {
            t.flags |= size_for(n).trailing_zeros() << HINT_SHIFT;
        }
        t
    }

    /// As [`with_capacity`](Self::with_capacity), for a table known to get
    /// string keys (`zend_hash_real_init_mixed`).
    #[inline]
    #[must_use]
    pub fn with_capacity_mixed(n: usize) -> HashTable {
        let mut t = HashTable::with_capacity(n);
        t.flags &= !PACKED;
        t
    }

    /// The size the first block gets.
    #[inline(always)]
    fn first_size(&self) -> u32 {
        (1u32 << ((self.flags >> HINT_SHIFT) & 31)).max(MIN_SIZE)
    }

    /// `zend_hash_num_elements`.
    #[inline(always)]
    #[must_use]
    pub fn len(&self) -> usize {
        self.count as usize
    }

    #[inline(always)]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// `HT_IS_PACKED`.
    #[inline(always)]
    #[must_use]
    pub fn is_packed(&self) -> bool {
        self.flags & PACKED != 0
    }

    /// Whether the table has its block (`HASH_FLAG_UNINITIALIZED` clear):
    /// it has held an element, or `zend_hash_real_init` gave it one.
    #[inline(always)]
    #[must_use]
    pub fn is_initialized(&self) -> bool {
        self.cap != 0
    }

    /// `HT_IS_PACKED` as php-src reads it on a table without its block:
    /// false, since such a table carries `HASH_FLAG_UNINITIALIZED` alone.
    /// (Here an uninitialized table keeps the list layout its first
    /// integer key will get.) `debug_zval_dump()` prints `packed` by this.
    #[inline(always)]
    #[must_use]
    pub fn is_packed_initialized(&self) -> bool {
        self.is_packed() && self.is_initialized()
    }

    /// `zend_hash_real_init_packed`: gives a table without its block a
    /// list block of the size it was made for.
    pub fn real_init_packed(&mut self) {
        if self.cap == 0 {
            self.flags |= PACKED;
            self.packed_resize(self.first_size());
        }
    }

    /// Whether this table is a read-only leaf literal (`IMMUTABLE_LEAF`):
    /// static keys, no holes, and zero refcounted elements (cannot form a GC cycle).
    #[inline(always)]
    #[must_use]
    pub fn is_immutable_leaf(&self) -> bool {
        self.flags & IMMUTABLE_LEAF != 0
    }

    /// `zend_array_is_list`: the keys are 0, 1, 2 ... in order.
    #[must_use]
    pub fn is_list(&self) -> bool {
        if self.is_packed() && self.used == self.count {
            return true;
        }
        let mut want = 0i64;
        for k in self.keys() {
            if !matches!(k.kind(), KeyRef::Int(i) if *i == want) {
                return false;
            }
            want += 1;
        }
        true
    }

    /// `nNextFreeElement`: one past the largest integer key used so far,
    /// `i64::MIN` when there has been none.
    #[inline(always)]
    #[must_use]
    pub fn next_free_element(&self) -> i64 {
        self.next_free
    }

    /// The key the next `$a[] =` gets.
    #[inline(always)]
    #[must_use]
    pub fn next_index(&self) -> i64 {
        if self.next_free == i64::MIN {
            0
        } else {
            self.next_free
        }
    }

    // -- raw access ---------------------------------------------------------

    #[inline(always)]
    fn slots(&self) -> *mut Value {
        self.data.as_ptr().cast()
    }

    /// Raw pointer to the packed `Value` slot array (`arPacked`).
    /// Caller must ensure `self.is_packed()` and stay within `0..self.used()`.
    #[inline(always)]
    #[must_use]
    pub fn packed_slots(&self) -> *const Value {
        self.slots().cast_const()
    }

    #[inline(always)]
    fn bucket(&self, i: u32) -> *mut Bucket {
        // SAFETY: the caller keeps `i` at or below `cap`.
        unsafe { self.data.as_ptr().cast::<Bucket>().add(i as usize) }
    }

    /// `HT_HASH`: the chain head for hash `h`.
    #[inline(always)]
    unsafe fn head(&self, h: u32) -> *mut u32 {
        // SAFETY: `h | mask` is between minus the number of heads and -1.
        unsafe {
            self.data
                .as_ptr()
                .cast::<u32>()
                .offset((h | self.mask) as i32 as isize)
        }
    }

    /// The whole hash of the key in bucket `b`.
    #[inline(always)]
    unsafe fn full_hash(b: *mut Bucket) -> u32 {
        // SAFETY: a live bucket: `h` is the integer or the string's hash.
        unsafe { *b_h(b) as u32 }
    }

    /// Fills `cap` empty hash heads (`INVALID` = `0xffff_ffff`) at `p`,
    /// avoiding a libc `memset` call for the commonest small capacities.
    #[inline(always)]
    unsafe fn fill_empty_heads(p: *mut u8, cap: u32) {
        let heads = cap as usize * 4;
        // SAFETY: caller owns `heads` bytes at `p` (8-byte aligned).
        unsafe {
            // (Volatile: as plain stores LLVM makes both cases a `memset`
            // and joins them with the general one.)
            if heads == 32 {
                for i in 0..4 {
                    p.cast::<u64>().add(i).write_volatile(u64::MAX);
                }
            } else if heads == 64 {
                for i in 0..8 {
                    p.cast::<u64>().add(i).write_volatile(u64::MAX);
                }
            } else {
                ptr::write_bytes(p, 0xff, heads);
            }
        }
    }

    /// Ensures the table is in hash mode; for an uninitialized empty table
    /// (`cap == 0`), clears `PACKED` inline without jumping to `#[cold] packed_to_hash`.
    #[inline(always)]
    fn ensure_hash(&mut self) {
        if self.flags & PACKED != 0 {
            if self.cap == 0 {
                self.flags &= !PACKED;
            } else {
                self.packed_to_hash();
            }
        }
    }

    /// Allocates the block of an empty hash of `cap` elements.
    fn hash_alloc(cap: u32) -> NonNull<u8> {
        debug_assert!(cap.is_power_of_two() && cap >= MIN_SIZE);
        let layout = hash_layout(cap);
        // SAFETY: the layout is not zero-sized; the heads are set to
        // "empty" before anything reads them.
        unsafe {
            let p = alloc::alloc(layout);
            if p.is_null() {
                alloc::handle_alloc_error(layout);
            }
            Self::fill_empty_heads(p, cap);
            NonNull::new_unchecked(p.add(cap as usize * 4))
        }
    }

    /// Frees this table's block, whatever it is, without dropping elements.
    unsafe fn free_block(&mut self) {
        if self.cap == 0 {
            return;
        }
        // SAFETY: the block has the layout of its kind and size.
        unsafe {
            if self.is_packed() {
                alloc::dealloc(self.data.as_ptr().sub(8), packed_layout(self.cap));
            } else {
                alloc::dealloc(
                    self.data.as_ptr().sub(self.cap as usize * 4),
                    hash_layout(self.cap),
                );
            }
        }
    }

    /// A table with packed room for `n` elements, none there yet: the
    /// smallest block, which nearly every list fits, allocated inline.
    #[inline(always)]
    fn packed_with_room(n: usize) -> HashTable {
        let mut t = HashTable::new();
        if n > MIN_SIZE as usize {
            t.packed_resize(size_for(n));
            return t;
        }
        // SAFETY: a new block of `MIN_SIZE` slots, its two heads in front
        // of them written.
        unsafe {
            let p = alloc::alloc(packed_layout(MIN_SIZE));
            if p.is_null() {
                alloc::handle_alloc_error(packed_layout(MIN_SIZE));
            }
            p.cast::<[u32; 2]>().write([INVALID; 2]);
            t.data = NonNull::new_unchecked(p.add(8));
        }
        t.cap = MIN_SIZE;
        t
    }

    /// `zend_hash_real_init_packed` / `zend_hash_packed_grow`: a packed
    /// block of `cap` slots, the elements kept.
    fn packed_resize(&mut self, cap: u32) {
        let layout = packed_layout(cap);
        // SAFETY: the old block, if any, has the old layout; the two heads
        // in front of the slots are written for a new block and survive a
        // reallocation.
        unsafe {
            let p = if self.cap == 0 {
                let p = alloc::alloc(layout);
                if !p.is_null() {
                    p.cast::<[u32; 2]>().write([INVALID; 2]);
                }
                p
            } else {
                alloc::realloc(
                    self.data.as_ptr().sub(8),
                    packed_layout(self.cap),
                    layout.size(),
                )
            };
            if p.is_null() {
                alloc::handle_alloc_error(layout);
            }
            self.data = NonNull::new_unchecked(p.add(8));
        }
        self.cap = cap;
    }

    /// `zend_hash_packed_to_hash`, with room for one more element.
    #[cold]
    #[inline(never)]
    fn packed_to_hash(&mut self) {
        debug_assert!(self.is_packed());
        let (old, old_cap, used) = (self.slots(), self.cap, self.used);
        if old_cap == 0 {
            self.flags &= !PACKED;
            return;
        }
        let cap = if used >= old_cap {
            old_cap * 2
        } else {
            old_cap
        };
        assert!(
            cap <= MAX_SIZE,
            "Possible integer overflow in memory allocation"
        );
        let data = Self::hash_alloc(cap);
        // SAFETY: the values move, slot for slot, into buckets of the same
        // index; the old block is then freed without dropping them.
        unsafe {
            let heads = data.as_ptr().cast::<u32>();
            let mask = (cap as i32).wrapping_neg() as u32;
            for i in 0..used {
                let b = data.as_ptr().cast::<Bucket>().add(i as usize);
                let val = old.add(i as usize).read();
                let live = !val.is_undef();
                ptr::write(&raw mut (*b).val, val);
                *b_h(b) = u64::from(i);
                *b_key(b) = 0;
                if live {
                    let head = heads.offset((i | mask) as i32 as isize);
                    *b_next(b) = *head;
                    *head = i;
                }
            }
            alloc::dealloc(old.cast::<u8>().sub(8), packed_layout(old_cap));
            self.data = data;
            self.cap = cap;
            self.mask = mask;
        }
        self.flags &= !PACKED;
    }

    /// `zend_hash_do_resize`: makes room for one more bucket, by squeezing
    /// out the holes when there are enough of them, else by doubling.
    #[inline(never)]
    fn hash_grow(&mut self) {
        debug_assert!(!self.is_packed());
        if self.cap == 0 {
            let cap = self.first_size();
            self.data = Self::hash_alloc(cap);
            self.cap = cap;
            self.mask = (cap as i32).wrapping_neg() as u32;
            return;
        }
        if self.used > self.count + (self.count >> 5) {
            self.rehash();
            return;
        }
        assert!(
            self.cap < MAX_SIZE,
            "Possible integer overflow in memory allocation"
        );
        let (old, old_cap, cap) = (self.data, self.cap, self.cap * 2);
        let data = Self::hash_alloc(cap);
        // SAFETY: the buckets move as bytes; the old block is freed without
        // dropping them.
        unsafe {
            ptr::copy_nonoverlapping(old.as_ptr(), data.as_ptr(), self.used as usize * 32);
            alloc::dealloc(old.as_ptr().sub(old_cap as usize * 4), hash_layout(old_cap));
        }
        self.data = data;
        self.cap = cap;
        self.mask = (cap as i32).wrapping_neg() as u32;
        // SAFETY: the heads are empty and every bucket below `used` is
        // initialised.
        unsafe { self.rechain() };
    }

    /// Links every live bucket into its chain; the heads are empty.
    unsafe fn rechain(&mut self) {
        // The 24 bits a bucket keeps are the whole chain index of a table
        // this small.
        // SAFETY: the caller guarantees initialised buckets and empty heads.
        unsafe {
            for i in 0..self.used {
                let b = self.bucket(i);
                if (*b).val.is_undef() {
                    continue;
                }
                let head = self.head(Self::full_hash(b));
                *b_next(b) = *head;
                *head = i;
            }
        }
    }

    /// `zend_hash_rehash`: squeezes the holes out and rebuilds the chains.
    fn rehash(&mut self) {
        let iters = self.flags & ITER_MASK != 0;
        let old_used = self.used;
        // SAFETY: live buckets slide down over holes, whose keys own
        // nothing; the chains are rebuilt from scratch.
        unsafe {
            Self::fill_empty_heads(self.data.as_ptr().sub(self.cap as usize * 4), self.cap);
            let mut to = 0u32;
            let mut iter_pos = if iters {
                self.iterators_lower_pos(0)
            } else {
                u32::MAX
            };
            for from in 0..self.used {
                if self.pos == from {
                    self.pos = to;
                }
                // An iterator at this element, or at a hole before it,
                // moves with it (`zend_hash_rehash`).
                while iter_pos <= from {
                    self.iterators_update(iter_pos, to);
                    iter_pos = self.iterators_lower_pos(iter_pos + 1);
                }
                let b = self.bucket(from);
                if (*b).val.is_undef() {
                    continue;
                }
                if to != from {
                    ptr::copy_nonoverlapping(b, self.bucket(to), 1);
                }
                to += 1;
            }
            if self.pos > to {
                self.pos = to;
            }
            self.used = to;
            if iters {
                // Past-the-end iterators pick up elements appended next.
                self.iterators_update(old_used, to);
            }
            self.rechain();
        }
    }

    // -- lookup -------------------------------------------------------------

    /// `zend_hash_index_find_bucket`: null when there is none.
    #[inline(always)]
    fn find_int(&self, k: i64) -> *mut Bucket {
        // SAFETY: chain indices are below `used`; a table with no block
        // reads the two empty heads.
        unsafe {
            let mut i = *self.head(k as u32);
            while i != INVALID {
                let b = self.bucket(i);
                // `p->h == h && !p->key`
                if *b_h(b) == k as u64 && *b_key(b) == 0 {
                    return b;
                }
                i = *b_next(b);
            }
        }
        ptr::null_mut()
    }

    /// `zend_hash_find_bucket`: null when there is none.
    #[inline(always)]
    fn find_str(&self, s: &ZStr, h: u64) -> *mut Bucket {
        let (bits, same) = s.identity();
        // SAFETY: as in `find_int`.
        unsafe {
            let mut i = *self.head(h as u32);
            while i != INVALID {
                let b = self.bucket(i);
                // `p->h == h && p->key`
                if *b_h(b) == h && *b_key(b) != 0 {
                    // The same string by identity, which is every interned
                    // or short one (a short string is never a block, so a
                    // short key that differs is another string).
                    if (*b_key(b) ^ bits) & same == 0 {
                        return b;
                    }
                    // A block may equal another block by content
                    // (`zend_string_equal_content`): a short one is compared
                    // here, a long one out of line.
                    if same == usize::MAX {
                        match string::eq_quick(&*b_key(b).cast::<ZStr>(), s) {
                            Some(true) => return b,
                            Some(false) => {}
                            None => return self.find_str_by_content(s, h, i),
                        }
                    }
                }
                i = *b_next(b);
            }
        }
        ptr::null_mut()
    }

    /// Zero-call inline variant of [`find_str`](Self::find_str) taking pre-split
    /// `(h, bits, same)` from [`ZStr::str_key_fast`] / [`ZStr::sym_key_fast`].
    #[inline(always)]
    fn find_str_fast_with(
        &self,
        s: &ZStr,
        h: u64,
        bits: usize,
        same: usize,
    ) -> Result<*mut Bucket, ()> {
        // SAFETY: as in `find_int`.
        unsafe {
            let mut i = *self.head(h as u32);
            while i != INVALID {
                let b = self.bucket(i);
                if *b_h(b) == h && *b_key(b) != 0 {
                    if (*b_key(b) ^ bits) & same == 0 {
                        return Ok(b);
                    }
                    if same == usize::MAX {
                        match string::eq_quick(&*b_key(b).cast::<ZStr>(), s) {
                            Some(true) => return Ok(b),
                            Some(false) => {}
                            None => return Err(()),
                        }
                    }
                }
                i = *b_next(b);
            }
        }
        Ok(ptr::null_mut())
    }

    /// Zero-call inline variant of [`get_str`](Self::get_str) for a [`ZStr`]
    /// key: returns `Some(found)` when resolved completely inline, or `None`
    /// if the key needs out-of-line hashing or `>= 32`-byte content compare.
    #[inline(always)]
    #[must_use]
    pub fn get_str_fast(&self, s: &ZStr) -> Option<Option<&Value>> {
        let (h, bits, same) = s.str_key_fast()?;
        let b = self.find_str_fast_with(s, h, bits, same).ok()?;
        if b.is_null() {
            Some(None)
        } else {
            // SAFETY: a found bucket is live.
            Some(Some(unsafe { chained_val(b) }))
        }
    }

    /// Zero-call inline variant of [`get_sym`](Self::get_sym) for a [`ZStr`]
    /// key: bails (`None`) if the key might be numeric (starts with `0`..=`9`
    /// or `-`) or if hashing / `>= 32`-byte content compare cannot stay inline.
    #[inline(always)]
    #[must_use]
    pub fn get_sym_fast(&self, s: &ZStr) -> Option<Option<&Value>> {
        let (h, bits, same) = s.sym_key_fast()?;
        let b = self.find_str_fast_with(s, h, bits, same).ok()?;
        if b.is_null() {
            Some(None)
        } else {
            // SAFETY: a found bucket is live.
            Some(Some(unsafe { chained_val(b) }))
        }
    }

    /// [`find_str`](Self::find_str) from bucket `i` on, whose key word is
    /// `want`, comparing a block key by content (`zend_string_equal_content`).
    #[inline(never)]
    fn find_str_by_content(&self, s: &ZStr, h: u64, mut i: u32) -> *mut Bucket {
        // SAFETY: as in `find_int`; `i` is a bucket of the chain.
        unsafe {
            loop {
                let b = self.bucket(i);
                if *b_h(b) == h && *b_key(b) != 0 && *b_key(b).cast::<ZStr>() == *s {
                    return b;
                }
                i = *b_next(b);
                if i == INVALID {
                    return ptr::null_mut();
                }
            }
        }
    }

    /// `zend_hash_str_find_bucket`: the key as bytes.
    #[inline]
    fn find_bytes(&self, key: &[u8]) -> *mut Bucket {
        if string::INLINE_SHORT && key.len() <= string::INLINE_MAX {
            // Such a string is its handle: nothing is allocated, and the
            // probe compares handles.
            let s = ZStr::new(key);
            return self.find_str(&s, str_h(&s));
        }
        let h = string::hash_of(key);
        // SAFETY: as in `find_int`.
        unsafe {
            let mut i = *self.head(h as u32);
            while i != INVALID {
                let b = self.bucket(i);
                if *b_h(b) == h && *b_key(b) != 0 && (*b_key(b).cast::<ZStr>()).eq_bytes(key) {
                    return b;
                }
                i = *b_next(b);
            }
        }
        ptr::null_mut()
    }

    #[inline(always)]
    fn find_key(&self, key: &(impl StrKey + ?Sized)) -> *mut Bucket {
        match key.key_zstr() {
            Some(s) => self.find_str(s, str_h(s)),
            None => self.find_bytes(key.key_bytes()),
        }
    }

    /// `zend_hash_index_find`.
    #[inline(always)]
    #[must_use]
    pub fn get_int(&self, k: i64) -> Option<&Value> {
        // SAFETY: an index below `used` is an initialised slot; a found
        // bucket is live.
        unsafe {
            if self.is_packed() {
                if (k as u64) < u64::from(self.used) {
                    return (*self.slots().add(k as usize)).as_opt();
                }
                return None;
            }
            let b = self.find_int(k);
            if b.is_null() {
                None
            } else {
                Some(chained_val(b))
            }
        }
    }

    /// `zend_hash_index_find` with an index.
    #[inline(always)]
    #[must_use]
    pub fn get_index(&self, i: usize) -> Option<&Value> {
        self.get_int(i as i64)
    }

    /// `zend_hash_find` / `zend_hash_str_find`: the element with exactly
    /// this string key (no integer-like conversion). A string handle is
    /// looked up by its cached hash; bytes are hashed.
    #[inline(always)]
    #[must_use]
    pub fn get_str(&self, key: impl StrKey) -> Option<&Value> {
        let b = self.find_key(&key);
        if b.is_null() {
            None
        } else {
            // SAFETY: a found bucket is live.
            Some(unsafe { chained_val(b) })
        }
    }

    /// [`get_str`](Self::get_str), writable.
    #[inline(always)]
    #[must_use]
    pub fn get_str_mut(&mut self, key: impl StrKey) -> Option<&mut Slot> {
        let b = self.find_key(&key);
        if b.is_null() {
            None
        } else {
            // SAFETY: a found bucket is live; `self` is borrowed mutably.
            Some(unsafe { Slot::from_mut(chained_val(b)) })
        }
    }

    /// [`get_str`](Self::get_str) with the bucket's position, in one
    /// lookup: for caching where a dynamic property lives (a property
    /// table is never a list; `zend_std_read_property`'s
    /// `CACHE_PTR_EX(cache + 1, ZEND_ENCODE_DYN_PROP_OFFSET(idx))`).
    #[inline(always)]
    #[must_use]
    pub fn get_str_pos(&self, s: &ZStr) -> Option<(u32, &Value)> {
        if self.is_packed() {
            return None;
        }
        let b = self.find_str(s, str_h(s));
        if b.is_null() {
            None
        } else {
            // SAFETY: a found bucket is live and one of this table's.
            unsafe { Some((b.offset_from(self.bucket(0)) as u32, chained_val(b))) }
        }
    }

    /// The element at position `pos` of a table that is not a list, when
    /// its value is live and its key is exactly the string `s`: the
    /// cached dynamic property's position revalidated by key, as
    /// `ZEND_FETCH_OBJ_R`'s `IS_DYNAMIC_PROPERTY_OFFSET` bucket test
    /// (`p->key == name`, else equal hash and content). A [`Slot`]: the
    /// bucket's `u2` is its collision chain's link (`Z_NEXT`), which a
    /// write of the whole `Value` would overwrite, losing every key after
    /// it in the chain.
    #[inline(always)]
    #[must_use]
    pub fn entry_at_str_mut(&mut self, pos: u32, s: &ZStr) -> Option<&mut Slot> {
        if pos >= self.used || self.is_packed() {
            return None;
        }
        // SAFETY: below `used`; `self` is borrowed mutably.
        unsafe {
            let b = self.bucket(pos);
            if (*b).val.as_opt().is_none() {
                return None;
            }
            let matches = matches!((&(*b).key).kind(), KeyRef::Str(k) if k == s);
            matches.then(|| Slot::from_mut(&mut (*b).val))
        }
    }

    /// The element with key `key`.
    #[inline(always)]
    #[must_use]
    pub fn get(&self, key: &ArrayKey) -> Option<&Value> {
        match key.kind() {
            KeyRef::Int(k) => self.get_int(*k),
            // `zend_hash_find_known_hash`: the key carries its hash.
            KeyRef::Str(s) => {
                let b = self.find_str(s, key.h());
                // SAFETY: a found bucket is live.
                (!b.is_null()).then(|| unsafe { &*chained_val(b) })
            }
        }
    }

    /// `zend_symtable_find`: the element a string names, integer-like
    /// strings as integers.
    #[inline(always)]
    #[must_use]
    pub fn get_sym(&self, key: impl StrKey) -> Option<&Value> {
        match numeric_key(key.key_bytes()) {
            Some(k) => self.get_int(k),
            None => self.get_str(key),
        }
    }

    /// The element with integer key `k`, writable.
    #[inline(always)]
    #[must_use]
    pub fn get_int_mut(&mut self, k: i64) -> Option<&mut Slot> {
        // SAFETY: as in `get_int`.
        unsafe {
            if self.is_packed() {
                if (k as u64) < u64::from(self.used) {
                    return (*self.slots().add(k as usize))
                        .as_opt_mut()
                        .map(Slot::from_mut);
                }
                return None;
            }
            let b = self.find_int(k);
            if b.is_null() {
                None
            } else {
                Some(Slot::from_mut(chained_val(b)))
            }
        }
    }

    /// The element with key `key`, writable.
    #[inline(always)]
    #[must_use]
    pub fn get_mut(&mut self, key: &ArrayKey) -> Option<&mut Slot> {
        match key.kind() {
            KeyRef::Int(k) => self.get_int_mut(*k),
            // `zend_hash_find_known_hash`: the key carries its hash.
            KeyRef::Str(s) => {
                let b = self.find_str(s, key.h());
                // SAFETY: a found bucket is live; `self` is borrowed mutably.
                (!b.is_null()).then(|| unsafe { Slot::from_mut(chained_val(b)) })
            }
        }
    }

    /// `zend_hash_exists`.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    #[allow(clippy::inline_always)] // the lookup itself, under another name
    #[must_use]
    pub fn contains_key(&self, key: &ArrayKey) -> bool {
        self.get(key).is_some()
    }

    // -- insertion ----------------------------------------------------------

    /// `zend_hash_next_index_insert`: `$a[] = value`.
    ///
    /// # Errors
    ///
    /// When the next index is `PHP_INT_MAX` and that key is taken.
    #[inline(always)]
    pub fn push(&mut self, value: Value) -> Result<(), NextIndexOccupied> {
        match self.push_packed_fast(value) {
            Ok(()) => Ok(()),
            Err(value) => self.push_slow(value),
        }
    }

    /// The append of `_zend_hash_index_add_or_update_i` with
    /// `HASH_ADD_NEXT` to a packed table with room at its end, as
    /// `ZEND_ADD_ARRAY_ELEMENT` meets it in a literal sized by
    /// `zend_new_array(size)` + `zend_hash_real_init_packed`: the next
    /// index (`nNextFreeElement`, 0 while it is `ZEND_LONG_MIN`, so a
    /// fresh table's first element is no exception) is `nNumUsed`.
    /// `Err(value)` for every other case, nothing changed.
    #[inline(always)]
    #[allow(clippy::inline_always)] // a few tests in each append
    fn push_packed_fast(&mut self, value: Value) -> Result<(), Value> {
        let used = self.used;
        let k = self.next_index();
        if self.flags & PACKED != 0 && k == i64::from(used) && used < self.cap {
            // SAFETY: slot `used` is inside the block and holds nothing.
            unsafe { self.slots().add(used as usize).write(value) };
            self.used = used + 1;
            self.count += 1;
            self.next_free = k + 1;
            Ok(())
        } else {
            Err(value)
        }
    }

    /// The first element of a list without a block yet
    /// (`zend_hash_real_init_packed`, then the append).
    #[inline(always)]
    fn push_first(&mut self, value: Value) {
        self.packed_resize(self.first_size());
        // SAFETY: the new block has at least one slot, none initialised.
        unsafe { self.slots().write(value) };
        self.used = 1;
        self.count = 1;
        self.next_free = 1;
    }

    #[inline(never)]
    #[cold]
    fn push_slow(&mut self, value: Value) -> Result<(), NextIndexOccupied> {
        if self.cap == 0 && self.flags & PACKED != 0 && self.next_index() == 0 {
            self.push_first(value);
            return Ok(());
        }
        let k = self.next_index();
        if k == i64::MAX && self.get_int(k).is_some() {
            return Err(NextIndexOccupied);
        }
        self.insert_int_slow(k, value);
        Ok(())
    }

    /// `zend_hash_index_update`: returns the value it replaced.
    #[inline(always)]
    pub fn insert_int(&mut self, k: i64, value: Value) -> Option<Value> {
        if self.flags & PACKED != 0 {
            let used = self.used;
            if (k as u64) < u64::from(used) {
                // SAFETY: an initialised slot.
                let slot = unsafe { &mut *self.slots().add(k as usize) };
                if slot.is_def() {
                    return slot.replace(value);
                }
            } else if k as u64 == u64::from(used) && used < self.cap {
                // SAFETY: slot `used` is inside the block and holds nothing.
                unsafe { self.slots().add(used as usize).write(value) };
                self.used = used + 1;
                self.count += 1;
                self.next_free = k + 1;
                return None;
            }
        }
        self.insert_int_slow(k, value)
    }

    /// `_zend_hash_index_add_or_update_i`, the cases the callers above do
    /// not settle.
    #[inline(never)]
    fn insert_int_slow(&mut self, k: i64, value: Value) -> Option<Value> {
        if self.is_packed() {
            let (h, used, cap) = (k as u64, u64::from(self.used), u64::from(self.cap));
            // SAFETY: every index written is below `cap` after the growth.
            unsafe {
                if h < used {
                    let slot = &mut *self.slots().add(h as usize);
                    if slot.is_def() {
                        return slot.replace(value);
                    }
                    // A hole: the element would come back out of order.
                    self.packed_to_hash();
                    // Key `k` was a hole in the packed table, so it is absent.
                    self.append(k as u64, 0, value);
                    if k >= self.next_free {
                        self.next_free = k.saturating_add(1);
                    }
                    return None;
                } else if h < cap
                    || (self.cap == 0 && h < u64::from(self.first_size()))
                    || (self.cap != 0 && (h >> 1) < cap && (cap >> 1) < u64::from(self.count))
                {
                    if h >= cap {
                        self.packed_resize(if self.cap == 0 {
                            self.first_size()
                        } else {
                            self.cap * 2
                        });
                    }
                    for i in self.used..h as u32 {
                        self.slots().add(i as usize).write(Value::UNDEF);
                    }
                    self.slots().add(h as usize).write(value);
                    self.used = h as u32 + 1;
                    self.next_free = h as i64 + 1;
                    self.count += 1;
                    return None;
                } else {
                    self.packed_to_hash();
                    // `h >= used` (including negative keys), so `k` cannot
                    // exist in the packed table: append directly without probing.
                    self.append(k as u64, 0, value);
                    if k >= self.next_free {
                        self.next_free = k.saturating_add(1);
                    }
                    return None;
                }
            }
        }
        let b = self.find_int(k);
        if !b.is_null() {
            // SAFETY: a found bucket is live.
            return unsafe { (*b).val.replace(value) };
        }
        // SAFETY: the key is not in the table.
        unsafe { self.append(k as u64, 0, value) };
        if k >= self.next_free {
            self.next_free = k.saturating_add(1);
        }
        None
    }

    /// Appends a bucket to a hash (`_zend_hash_add_or_update_i`'s add):
    /// `h`, `key` (a string handle, or 0 for an integer key), the value,
    /// linked at the head of its chain. The key is not in the table.
    #[inline(always)]
    unsafe fn append(&mut self, h: u64, key: usize, value: Value) {
        if self.used >= self.cap {
            self.hash_grow();
        }
        // SAFETY: there is room now.
        unsafe { self.append_in_room(h, key, value) };
    }

    /// [`Self::append`] to a hash with room (`used < cap`).
    #[inline(always)]
    unsafe fn append_in_room(&mut self, h: u64, key: usize, value: Value) {
        let i = self.used;
        // SAFETY: `i` is below `cap`; the bucket is written whole.
        unsafe {
            let b = self.bucket(i);
            ptr::write(&raw mut (*b).val, value);
            let head = self.head(h as u32);
            *b_next(b) = *head;
            *b_h(b) = h;
            *b_key(b) = key;
            *head = i;
        }
        self.used = i + 1;
        self.count += 1;
    }

    /// Appends a string key that is not in the table.
    #[inline(always)]
    unsafe fn append_str(&mut self, s: ZStr, h: u64, value: Value) {
        let bits = s.identity().0;
        if bits & 3 == 0 {
            self.flags &= !STATIC_KEYS;
        }
        // The bucket takes the handle over.
        std::mem::forget(s);
        // SAFETY: the caller guarantees the key is new.
        unsafe { self.append(h, bits, value) };
    }

    /// Appends a new string key by borrow (addrefs counted strings in place
    /// without a temporary `ZStr::clone` + `forget`).
    #[inline(always)]
    unsafe fn append_str_ref(&mut self, s: &ZStr, h: u64, value: Value) {
        let bits = s.identity().0;
        if bits & 3 == 0 {
            // SAFETY: counted string block starts with its 32-bit refcount.
            unsafe {
                let rc = bits as *mut u32;
                *rc = (*rc).wrapping_add(1);
            }
            self.flags &= !STATIC_KEYS;
        }
        // SAFETY: the caller guarantees the key is new.
        unsafe { self.append(h, bits, value) };
    }

    /// `zend_hash_update`: the element with exactly this string key (no
    /// integer-like conversion); returns the value it replaced.
    #[inline]
    pub fn insert_str_raw(&mut self, s: ZStr, value: Value) -> Option<Value> {
        let h = str_h(&s);
        if self.flags & PACKED != 0 {
            self.ensure_hash();
            // SAFETY: packed table contained no string keys.
            unsafe { self.append_str(s, h, value) };
            return None;
        }
        let b = self.find_str(&s, h);
        if !b.is_null() {
            // SAFETY: a found bucket is live.
            return unsafe { (*b).val.replace(value) };
        }
        // SAFETY: key is absent.
        unsafe { self.append_str(s, h, value) };
        None
    }

    /// Like [`Self::insert_str_raw`], borrowing `s` so replacing an existing
    /// entry avoids cloning the key string.
    #[inline]
    pub fn insert_str_raw_ref(&mut self, s: &ZStr, value: Value) -> Option<Value> {
        let h = str_h(s);
        if self.flags & PACKED != 0 {
            self.ensure_hash();
            // SAFETY: packed table contained no string keys.
            unsafe { self.append_str(s.clone(), h, value) };
            return None;
        }
        let b = self.find_str(s, h);
        if !b.is_null() {
            // SAFETY: a found bucket is live.
            return unsafe { (*b).val.replace(value) };
        }
        // SAFETY: key is absent.
        unsafe { self.append_str(s.clone(), h, value) };
        None
    }

    /// `zend_hash_index_lookup` / `zend_hash_index_add_empty_element`:
    /// returns a raw pointer to the slot for integer key `k`, inserting
    /// `Value::Null` when absent.
    #[inline]
    pub fn entry_int_or_null(&mut self, k: i64) -> *mut Value {
        if self.flags & PACKED != 0 {
            let used = self.used;
            if (k as u64) < u64::from(used) {
                // SAFETY: slot `k` is below `used`.
                let slot = unsafe { self.slots().add(k as usize) };
                if unsafe { (*slot).is_def() } {
                    return slot;
                }
            } else if k as u64 == u64::from(used) && used < self.cap {
                // SAFETY: slot `used` is inside the block and holds nothing.
                let slot = unsafe { self.slots().add(used as usize) };
                unsafe { slot.write(Value::Null) };
                self.used = used + 1;
                self.count += 1;
                self.next_free = k + 1;
                return slot;
            }
        } else {
            let b = self.find_int(k);
            if !b.is_null() {
                // SAFETY: live bucket.
                return unsafe { ptr::from_mut(chained_val(b)) };
            }
        }
        self.insert_int_slow(k, Value::Null);
        // SAFETY: key `k` was just inserted.
        unsafe {
            if self.is_packed() {
                self.slots().add(k as usize)
            } else {
                ptr::from_mut(chained_val(self.bucket(self.used - 1)))
            }
        }
    }

    /// `zend_hash_lookup` / `zend_hash_add_empty_element`: returns a raw
    /// pointer to the slot for string key `s` (applying PHP's numeric-key
    /// conversion when `numeric_check` is true), inserting `Value::Null`
    /// when absent.
    #[inline]
    pub fn entry_str_or_null(&mut self, s: &ZStr, numeric_check: bool) -> *mut Value {
        if numeric_check {
            if let Some(k) = numeric_key(s.as_bytes()) {
                return self.entry_int_or_null(k);
            }
        }
        let h = str_h(s);
        // A packed or uninitialized table holds no string keys: convert and
        // append directly without probing the empty/newly-built hash chains.
        if self.flags & PACKED != 0 {
            self.ensure_hash();
            // SAFETY: packed table contained no string keys.
            unsafe {
                self.append_str_ref(s, h, Value::Null);
                return ptr::from_mut(chained_val(self.bucket(self.used - 1)));
            }
        }
        let b = self.find_str(s, h);
        // SAFETY: `b` is a live bucket when non-null; `used - 1` is the
        // bucket `append_str_ref` just pushed.
        unsafe {
            if !b.is_null() {
                return ptr::from_mut(chained_val(b));
            }
            self.append_str_ref(s, h, Value::Null);
            ptr::from_mut(chained_val(self.bucket(self.used - 1)))
        }
    }

    /// `ZEND_ASSIGN_DIM` filling a list in place: `k` the next slot of a
    /// packed table with room, `value` appended there as
    /// [`Self::insert_int_if_not_ref`] appends it (`add_to_packed` in
    /// `_zend_hash_index_add_or_update_i`: `nNextFreeElement = nNumUsed =
    /// h + 1`), so that `$a[$i] = $i` makes no call. Gives `value` back
    /// otherwise, the table untouched.
    ///
    /// # Errors
    /// `value` itself when `k` is not that slot.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    pub fn append_packed_at(&mut self, k: i64, value: Value) -> Result<(), Value> {
        let used = self.used;
        if self.flags & PACKED != 0 && k.cast_unsigned() == u64::from(used) && used < self.cap {
            // SAFETY: slot `used` is inside the block and holds nothing.
            unsafe { self.slots().add(used as usize).write(value) };
            self.used = used + 1;
            self.count += 1;
            self.next_free = k + 1;
            return Ok(());
        }
        Err(value)
    }

    /// Single-probe integer insert for `ZEND_ASSIGN_DIM`: if key `k` already
    /// holds a `Value::Reference`, returns `Err(value)` without modifying the
    /// table; otherwise inserts/replaces in place and returns `Ok(old)`.
    #[inline]
    pub fn insert_int_if_not_ref(&mut self, k: i64, value: Value) -> Result<Option<Value>, Value> {
        if self.flags & PACKED != 0 {
            let used = self.used;
            if (k as u64) < u64::from(used) {
                // SAFETY: slot `k` is below `used`.
                let slot = unsafe { &mut *self.slots().add(k as usize) };
                if slot.is_def() {
                    if slot.is_reference() {
                        return Err(value);
                    }
                    return Ok(slot.replace(value));
                }
            } else if k as u64 == u64::from(used) && used < self.cap {
                // SAFETY: slot `used` is inside the block and holds nothing.
                unsafe { self.slots().add(used as usize).write(value) };
                self.used = used + 1;
                self.count += 1;
                self.next_free = k + 1;
                return Ok(None);
            }
        } else {
            let b = self.find_int(k);
            if !b.is_null() {
                // SAFETY: live bucket; `replace` keeps `u2` intact.
                let slot = unsafe { &mut (*b).val };
                if slot.is_reference() {
                    return Err(value);
                }
                return Ok(slot.replace(value));
            }
            // The probe just missed: `k` is not in this hash.
            self.insert_int_absent(k, value);
            return Ok(None);
        }
        Ok(self.insert_int_slow(k, value))
    }

    /// Single-probe string/symtab insert for `ZEND_ASSIGN_DIM`: if key `s`
    /// already holds a `Value::Reference`, returns `Err(value)` without
    /// modifying the table; otherwise inserts/replaces in place and returns
    /// `Ok(old)`.
    ///
    /// No call on the common path (a key of known hash in a hash with
    /// room), so no register is saved for the rest.
    #[inline(never)]
    pub fn insert_sym_if_not_ref(
        &mut self,
        s: &ZStr,
        numeric_check: bool,
        value: Value,
    ) -> Result<Option<Value>, Value> {
        if self.flags & PACKED == 0 {
            if let Some((h, bits, same)) = s.sym_key_fast() {
                if let Ok(b) = self.find_str_fast_with(s, h, bits, same) {
                    if !b.is_null() {
                        // SAFETY: live bucket; `replace` keeps `u2` intact.
                        let slot = unsafe { &mut (*b).val };
                        if slot.is_reference() {
                            return Err(value);
                        }
                        return Ok(slot.replace(value));
                    }
                    if self.used < self.cap {
                        if bits & 3 == 0 {
                            // SAFETY: as in `append_str_ref`.
                            unsafe {
                                let rc = bits as *mut u32;
                                *rc = (*rc).wrapping_add(1);
                            }
                            self.flags &= !STATIC_KEYS;
                        }
                        // SAFETY: key is absent, and there is room.
                        unsafe { self.append_in_room(h, bits, value) };
                        return Ok(None);
                    }
                }
            }
        }
        self.insert_sym_if_not_ref_slow(s, numeric_check, value)
    }

    /// [`Self::insert_sym_if_not_ref`] of any key into any table.
    #[inline(never)]
    fn insert_sym_if_not_ref_slow(
        &mut self,
        s: &ZStr,
        numeric_check: bool,
        value: Value,
    ) -> Result<Option<Value>, Value> {
        if numeric_check {
            let c = s.first_byte_or_zero();
            if unexpected(c <= b'9' && (c >= b'0' || c == b'-')) {
                if let Some(k) = numeric_key(s.as_bytes()) {
                    return self.insert_int_if_not_ref(k, value);
                }
            }
        }
        let h = str_h(s);
        // A packed or uninitialized table holds no string keys: skip `find_str`.
        if self.flags & PACKED != 0 {
            self.ensure_hash();
            // SAFETY: packed table contained no string keys.
            unsafe { self.append_str_ref(s, h, value) };
            return Ok(None);
        }
        let b = self.find_str(s, h);
        if !b.is_null() {
            // SAFETY: live bucket; `replace` keeps `u2` intact.
            let slot = unsafe { &mut (*b).val };
            if slot.is_reference() {
                return Err(value);
            }
            return Ok(slot.replace(value));
        }
        // SAFETY: key is absent.
        unsafe { self.append_str_ref(s, h, value) };
        Ok(None)
    }

    /// `_zend_hash_add_or_update_i`'s add: `s`, whose hash is `h`, is not
    /// in the table.
    #[inline(never)]
    fn str_add_new(&mut self, s: ZStr, h: u64, value: Value) {
        self.ensure_hash();
        // SAFETY: the caller's probe found no such key.
        unsafe { self.append_str(s, h, value) };
    }

    /// `zend_hash_add_new`: appends a string key the caller knows is absent,
    /// without looking for it.
    #[inline]
    pub fn add_new_str(&mut self, s: ZStr, value: Value) {
        self.ensure_hash();
        let h = str_h(&s);
        // SAFETY: the caller's promise.
        unsafe { self.append_str(s, h, value) };
    }

    // -- integer keys that collide ------------------------------------------
    //
    // An integer key is its own hash, as in php-src, so whoever chooses the
    // keys can put all of them on one chain (multiples of 65536, say), and
    // each lookup walks it. A builder fed with keys from outside notices
    // that with `int_chain_exceeds` and from then on finds its keys by other
    // means: it adds new ones without a lookup and replaces by position.

    /// Whether a lookup of `k` passes more than `limit` buckets.
    #[must_use]
    pub fn int_chain_exceeds(&self, k: i64, limit: u32) -> bool {
        if self.flags & PACKED != 0 {
            return false;
        }
        // SAFETY: as in `find_int`.
        unsafe {
            let mut i = *self.head(k as u32);
            for _ in 0..limit {
                if i == INVALID {
                    return false;
                }
                i = *b_next(self.bucket(i));
            }
            i != INVALID
        }
    }

    /// The integer keys with their positions ([`HashTable::replace_at`]);
    /// empty for a list.
    #[must_use]
    pub fn int_key_positions(&self) -> Vec<(i64, u32)> {
        if self.flags & PACKED != 0 {
            return Vec::new();
        }
        (0..self.used)
            .filter_map(|i| {
                // SAFETY: `i` is below `used`; a removed bucket's value is
                // undefined and its key is not looked at.
                unsafe {
                    let b = self.bucket(i);
                    ((*b).val.is_def() && *b_key(b) == 0).then(|| (*b_h(b) as i64, i))
                }
            })
            .collect()
    }

    /// `zend_hash_index_add_new`: appends an integer key the caller knows is
    /// absent, without looking for it. Returns its position, which holds
    /// until an element is removed.
    pub fn add_new_int(&mut self, k: i64, value: Value) -> u32 {
        self.ensure_hash();
        // SAFETY: the caller's promise.
        unsafe { self.append(k as u64, 0, value) };
        if k >= self.next_free {
            self.next_free = k.saturating_add(1);
        }
        self.used - 1
    }

    /// Replaces the value at a position of a hash; returns the old one, or
    /// `None` (and drops `value`) when there is no element.
    pub fn replace_at(&mut self, at: u32, value: Value) -> Option<Value> {
        if self.flags & PACKED != 0 || at >= self.used {
            return None;
        }
        // SAFETY: `at` is below `used`: an initialised bucket.
        let slot = unsafe { &mut (*self.bucket(at)).val };
        if slot.is_def() {
            slot.replace(value)
        } else {
            None
        }
    }

    // -- indirect entries (`zend_hash_*_ind`: the symbol table's) ----------
    //
    // A compiled scope binds its variables into `EG(symbol_table)` as
    // `IS_INDIRECT` entries pointing at cache slots in the frame
    // (`BIND_GLOBAL`, `Zend/zend_vm_def.h`): the entry keeps its place in
    // the table's order, while the value it names lives elsewhere. These
    // four are the entry-point helpers the C VM handlers call; they are
    // written for that table, which has no `pDestructor` and so releases
    // nothing when an entry is replaced or removed.

    /// `zend_hash_find_ind`: the bucket's value, unwrapped when it is an
    /// `IS_INDIRECT` whose target is defined. `None` when the key is
    /// absent, or an indirect's target is `IS_UNDEF` (C's `NULL` there);
    /// the bucket value itself otherwise, indirect or not.
    #[inline]
    pub fn find_ind(&self, s: &ZStr) -> Option<*mut Value> {
        let h = str_h(s);
        let b = self.find_str(s, h);
        if b.is_null() {
            return None;
        }
        // SAFETY: a found bucket is live.
        unsafe {
            let v = &mut (*b).val;
            match v.as_indirect() {
                Some(t) => (!(*t).is_undef()).then_some(t),
                None => Some(ptr::from_mut(v)),
            }
        }
    }

    /// `_zend_hash_append_ind`: appends the key pointing at `target` —
    /// `ZVAL_INDIRECT(&p->val, ptr)` — with room for one more element.
    ///
    /// The key's handle goes to the bucket (the table's convention: C
    /// instead addrefs the non-interned key and releases it with the
    /// bucket; an interned key is uncounted either way, and every
    /// caller's key here is interned or short).
    #[inline]
    pub fn append_ind(&mut self, s: ZStr, target: *mut Value) {
        debug_assert!(!target.is_null());
        if self.flags & PACKED != 0 {
            self.packed_to_hash();
        }
        let h = str_h(&s);
        // SAFETY: the caller knows the key is new.
        unsafe { self.append_str(s, h, Value::indirect(target)) };
    }

    /// `zend_hash_update_ind`'s in-place half (`_zend_hash_add_or_update_i`
    /// with `HASH_UPDATE | HASH_UPDATE_INDIRECT`): the element with this
    /// string key, unwrapped when it is an `IS_INDIRECT` (the new value is
    /// written *through* to the target, C's `ZVAL_COPY_VALUE`, which
    /// releases nothing — a table without a `pDestructor` abandons the old
    /// value even when it is counted; a plain element is replaced the same
    /// way and its old value handed back to drop). An absent key is
    /// appended with the plain value. Returns the written-to value when
    /// the key was there (an indirect's target, else the bucket's own
    /// slot), or `None` when it was appended.
    #[inline]
    pub fn update_ind(&mut self, s: ZStr, value: Value) -> Option<*mut Value> {
        let h = str_h(&s);
        if self.flags & PACKED != 0 {
            self.packed_to_hash();
        }
        let b = self.find_str(&s, h);
        if !b.is_null() {
            // SAFETY: a found bucket is live; a reallocation below would
            // invalidate it, so `b` is not read after `str_add_new`.
            return unsafe {
                let v = &mut (*b).val;
                match v.as_indirect() {
                    Some(t) => {
                        // `ZVAL_COPY_VALUE(data, pData)`: overwrite, no
                        // release of the old — C's contract for this path.
                        ptr::write(t, value);
                        Some(t)
                    }
                    None => {
                        // Abandoned, not released (C's `ZVAL_COPY_VALUE`
                        // with no `pDestructor`): the old value stays the
                        // caller's to release.
                        std::mem::forget((*b).val.replace(value));
                        Some(ptr::from_mut(v))
                    }
                }
            };
        }
        self.str_add_new(s, h, value);
        None
    }

    /// `zend_hash_del_ind`: unsets one entry.
    ///
    /// An `IS_INDIRECT` entry stays in the table, its target set
    /// `IS_UNDEF` (C's `ZVAL_UNDEF(data)`, no release: the value is owned
    /// elsewhere) and `HAS_EMPTY_IND` flagged — `count` is *not*
    /// decremented, as in C, whose `zend_array_count` recomputes lazily
    /// from the flag. A plain element is unlinked as [`remove`](Self::remove)
    /// does, but its old value is abandoned without release, C's
    /// `_zend_hash_del_el_ex` on a table without a `pDestructor`.
    ///
    /// Returns whether the entry was unset: `false` when the key is
    /// absent, or an indirect's target is already `IS_UNDEF`.
    pub fn del_ind(&mut self, s: &ZStr) -> bool {
        let h = str_h(s);
        // SAFETY: a found bucket is live; unlinking it before it becomes a
        // hole is checked as in `remove`.
        unsafe {
            let b = self.find_str(s, h);
            if b.is_null() {
                return false;
            }
            let v = &(*b).val;
            if let Some(t) = v.as_indirect() {
                if (*t).is_undef() {
                    return false;
                }
                ptr::write(t, Value::UNDEF);
                self.flags |= HAS_EMPTY_IND;
                return true;
            }
            let i = b.offset_from(self.bucket(0)) as u32;
            let head = self.head(h as u32);
            if *head == i {
                *head = *b_next(b);
            } else {
                let mut p = self.bucket(*head);
                while *b_next(p) != i {
                    p = self.bucket(*b_next(p));
                }
                *b_next(p) = *b_next(b);
            }
            // `_zend_hash_del_el_ex`: the value taken out and left
            // `IS_UNDEF` (u2 kept: the chain link is already relinked).
            // It is abandoned, not released, as above; the symbol table's
            // values are all owned elsewhere.
            std::mem::forget((*b).val.take_keep_u2());
            ptr::drop_in_place(&raw mut (*b).key);
            *b_h(b) = 0;
            *b_key(b) = 0;
            self.count -= 1;
            if i == self.used - 1 {
                while self.used > 0 && (*self.bucket(self.used - 1)).val.is_undef() {
                    self.used -= 1;
                }
                self.pos = self.pos.min(self.used);
                self.iterators_clamp_max();
            }
            true
        }
    }

    /// Unlinks string bucket `b` (hash `h`) from its chain, frees its key,
    /// clamps `used`/`pos`, and returns its old value (with `u2` stripped).
    ///
    /// # Safety
    /// `b` is a live string bucket in `self` (`!self.is_packed()`, `b` in
    /// `0..self.used`, `*b_key(b) != 0`).
    #[inline]
    unsafe fn unlink_str_bucket(&mut self, b: *mut Bucket, h: u64) -> Value {
        // SAFETY: the caller's.
        unsafe {
            let i = b.offset_from(self.bucket(0)) as u32;
            let head = self.head(h as u32);
            if *head == i {
                *head = *b_next(b);
            } else {
                let mut p = self.bucket(*head);
                while *b_next(p) != i {
                    p = self.bucket(*b_next(p));
                }
                *b_next(p) = *b_next(b);
            }
            let old = (*b).val.take_keep_u2();
            ptr::drop_in_place(&raw mut (*b).key);
            *b_h(b) = 0;
            *b_key(b) = 0;
            self.count -= 1;
            if i == self.used - 1 {
                while self.used > 0 && (*self.bucket(self.used - 1)).val.is_undef() {
                    self.used -= 1;
                }
                self.pos = self.pos.min(self.used);
                self.iterators_clamp_max();
            }
            old
        }
    }

    // -- symbol-table operations (`EG(symbol_table)` / `EX(symbol_table)`) --
    //
    // A PHP symbol table is a `zend_array` with `pDestructor = ZVAL_PTR_DTOR`
    // whose entries for the attached frame's compiled variables are
    // `IS_INDIRECT` zvals pointing at the frame's CV slots. Replaced or
    // removed values are returned so the VM can release them and run
    // destructors after releasing its borrow of the table.

    /// `zend_attach_symbol_table` for one compiled variable (`name`, CV slot
    /// `var`): moves any existing value from the table into `*var` and points
    /// the bucket at `var` via `IS_INDIRECT` (appending a new `IS_INDIRECT`
    /// bucket with `*var = IS_UNDEF` when absent).
    ///
    /// # Safety
    /// `var` points to an uninitialised or `IS_UNDEF` CV slot, or to the
    /// slot the bucket of `name` already points at, that stays live until
    /// [`symtab_detach_cv`](Self::symtab_detach_cv) (or the table's
    /// destruction after the frame frees its CVs).
    #[inline]
    pub unsafe fn symtab_attach_cv(&mut self, name: ZStr, var: *mut Value) {
        debug_assert!(!var.is_null());
        if self.flags & PACKED != 0 {
            self.packed_to_hash();
        }
        let h = str_h(&name);
        let b = self.find_str(&name, h);
        // SAFETY: `b` is a live bucket when non-null; `var` is live.
        unsafe {
            if !b.is_null() {
                if let Some(target) = (*b).val.as_indirect() {
                    ptr::write(var, ptr::replace(target, Value::UNDEF));
                } else {
                    let v = (*b).val.take_keep_u2();
                    ptr::write(var, v);
                }
                let _ = (*b).val.replace(Value::indirect(var));
                if (*var).is_undef() {
                    self.flags |= HAS_EMPTY_IND;
                }
            } else {
                ptr::write(var, Value::UNDEF);
                self.append_str(name, h, Value::indirect(var));
                self.flags |= HAS_EMPTY_IND;
            }
        }
    }

    /// `zend_detach_symbol_table` for one compiled variable (`name`, CV slot
    /// `var`): deletes the bucket when `*var` is `IS_UNDEF`, else moves `*var`
    /// back into the bucket (leaving `*var = IS_UNDEF`). Returns any direct
    /// non-indirect value that was replaced or removed.
    ///
    /// # Safety
    /// `var` is the live CV slot attached to `self`.
    #[inline]
    pub unsafe fn symtab_detach_cv(&mut self, name: &ZStr, var: *mut Value) -> Option<Value> {
        let h = str_h(name);
        // SAFETY: `var` is live; `b` is a live bucket when non-null.
        unsafe {
            if (*var).is_undef() {
                if self.is_packed() {
                    return None;
                }
                let b = self.find_str(name, h);
                if b.is_null() {
                    return None;
                }
                let old = self.unlink_str_bucket(b, h);
                return (!old.is_undef() && old.as_indirect().is_none()).then_some(old);
            }
            let v = ptr::replace(var, Value::UNDEF);
            if self.flags & PACKED != 0 {
                self.packed_to_hash();
            }
            let b = self.find_str(name, h);
            if !b.is_null() {
                let old = (*b).val.replace(v);
                return old.filter(|o| o.as_indirect().is_none());
            }
            self.append_str(name.clone(), h, v);
            None
        }
    }

    /// Whether the table holds nothing but the entries of the compiled
    /// variables `names`, in their order, each an `IS_INDIRECT`: what
    /// [`append_ind`](Self::append_ind) of each leaves, and what a
    /// function's symbol table is again when the code that ran with it
    /// left no variable of its own behind. Such a table serves another
    /// frame of the function once
    /// [`symtab_point_at`](Self::symtab_point_at) has given it that
    /// frame's slots (`EG(symtable_cache)` keeps emptied tables instead;
    /// here the entries stay, so the next frame appends none).
    #[must_use]
    pub fn symtab_holds_only(&self, names: &[ZStr]) -> bool {
        if self.is_packed()
            || self.used as usize != names.len()
            || self.count as usize != names.len()
            || self.flags & ITER_MASK != 0
        {
            return false;
        }
        names.iter().zip(0..self.used).all(|(name, i)| {
            // SAFETY: a bucket below `used`, which holds a value and a key.
            unsafe {
                let b = self.bucket(i);
                // (The key is the name's own handle when the table was
                // made for this function: seen without reading either.)
                let (bits, same) = name.identity();
                (*b).val.as_indirect().is_some()
                    && ((*b_key(b) != 0 && (*b_key(b) ^ bits) & same == 0)
                        || (*b)
                            .key
                            .key
                            .as_ref()
                            .is_some_and(|k| k.as_bytes() == name.as_bytes()))
            }
        })
    }

    /// Points the entries of a table that
    /// [`symtab_holds_only`](Self::symtab_holds_only) `n` compiled
    /// variables at the slots of another frame: entry `i` at `first + i`.
    ///
    /// # Safety
    /// The table holds only those `n` entries; `first` is the first of `n`
    /// slots that stay live as [`append_ind`](Self::append_ind)'s targets
    /// must.
    pub unsafe fn symtab_point_at(&mut self, first: *mut Value, n: usize) {
        debug_assert!(self.used as usize == n && self.count as usize == n);
        for i in 0..self.used {
            // SAFETY: a bucket below `used`; an `IS_INDIRECT` owns nothing,
            // so the old one is only overwritten (`u2`, the chain link, kept).
            unsafe {
                let b = self.bucket(i);
                let _ = (*b).val.replace(Value::indirect(first.add(i as usize)));
            }
        }
    }

    /// Zero-call fast-path probe for `ZEND_BIND_GLOBAL` when the cached
    /// bucket index hits by string identity (`p->key == varname`) and the
    /// bucket (and any `IS_INDIRECT` target) is defined.
    ///
    /// # Safety
    /// Any `IS_INDIRECT` entry in `self` points to a live CV slot.
    #[inline(always)]
    #[allow(clippy::inline_always)]
    pub unsafe fn symtab_bind_hit_fast(
        &mut self,
        name_word: usize,
        cache_word: usize,
    ) -> Option<*mut Value> {
        let idx = cache_word.wrapping_sub(1);
        if crate::hint::expected(idx < self.used as usize && (self.flags & PACKED) == 0) {
            // SAFETY: `idx < self.used` and table is in hash mode.
            unsafe {
                let b = self.bucket(idx as u32);
                if crate::hint::expected(*b_key(b) == name_word && !(*b).val.is_undef()) {
                    let v = &mut (*b).val;
                    return match v.as_indirect() {
                        Some(t) => {
                            if crate::hint::expected(!(*t).is_undef()) {
                                Some(t)
                            } else {
                                None
                            }
                        }
                        None => Some(ptr::from_mut(v)),
                    };
                }
            }
        }
        None
    }

    /// `ZEND_BIND_GLOBAL` lookup with one run-time cache slot (`*cache` stores
    /// bucket index + 1): returns a pointer to the variable's unwrapped value
    /// slot (initializing a missing entry or an `IS_UNDEF` indirect target to
    /// `null`, matching C's `EG(uninitialized_zval)` / `ZVAL_NULL`).
    ///
    /// # Safety
    /// Any `IS_INDIRECT` entry in `self` points to a live CV slot.
    #[inline(always)]
    #[allow(clippy::inline_always)]
    pub unsafe fn symtab_bind_cached(&mut self, name: &ZStr, cache: &mut usize) -> *mut Value {
        let idx = (*cache).wrapping_sub(1);
        if crate::hint::expected(idx < self.used as usize && (self.flags & PACKED) == 0) {
            // SAFETY: `idx < self.used` and table is in hash mode; `ZStr` is a
            // single non-zero word (interned/counted pointer or tagged short
            // bytes), so word equality implies identical string content.
            unsafe {
                let b = self.bucket(idx as u32);
                let key = *b_key(b);
                let name_word = *ptr::from_ref(name).cast::<usize>();
                // `EXPECTED(p->key == varname) || (p->h == ZSTR_H(varname) && p->key && equal_content)`
                // (`Zend/zend_vm_def.h:8797`). Both `oa.vars` and `BIND_GLOBAL`
                // literals are interned, so `key == name_word` hits in one
                // compare; the fallback handles buckets created dynamically
                // with a non-interned key.
                if (crate::hint::expected(key == name_word)
                    || (crate::hint::unexpected(key != 0)
                        && *b_h(b) == str_h(name)
                        && &*b_key(b).cast::<ZStr>() == name))
                    && crate::hint::expected(!(*b).val.is_undef())
                {
                    let v = &mut (*b).val;
                    return match v.as_indirect() {
                        Some(t) => {
                            if crate::hint::unexpected((*t).is_undef()) {
                                ptr::write(t, Value::Null);
                            }
                            t
                        }
                        None => ptr::from_mut(v),
                    };
                }
            }
        }
        // SAFETY: slow path.
        unsafe { self.symtab_bind_cached_slow(name, cache) }
    }

    #[cold]
    #[inline(never)]
    unsafe fn symtab_bind_cached_slow(&mut self, name: &ZStr, cache: &mut usize) -> *mut Value {
        if self.flags & PACKED != 0 {
            self.packed_to_hash();
        }
        let h = str_h(name);
        let b = self.find_str(name, h);
        // SAFETY: `b` is a live bucket when non-null.
        unsafe {
            if !b.is_null() {
                let idx = b.offset_from(self.bucket(0)) as usize;
                *cache = idx + 1;
                let v = &mut (*b).val;
                return match v.as_indirect() {
                    Some(t) => {
                        if (*t).is_undef() {
                            ptr::write(t, Value::Null);
                        }
                        t
                    }
                    None => ptr::from_mut(v),
                };
            }
            self.append_str(name.clone(), h, Value::Null);
            let idx = (self.used - 1) as usize;
            *cache = idx + 1;
            ptr::from_mut(&mut (*self.bucket(idx as u32)).val)
        }
    }

    /// Finds variable `name` in the symbol table, unwrapping `IS_INDIRECT`
    /// even when its target is `IS_UNDEF`. Returns `None` only when the key
    /// is absent from the table.
    #[inline]
    pub fn symtab_find_slot(&self, name: &ZStr) -> Option<*mut Value> {
        let h = str_h(name);
        let b = self.find_str(name, h);
        if b.is_null() {
            return None;
        }
        // SAFETY: `b` is a live bucket.
        unsafe {
            let v = &mut (*b).val;
            Some(v.as_indirect().unwrap_or_else(|| ptr::from_mut(v)))
        }
    }

    /// Byte-slice variant of [`symtab_find_slot`](Self::symtab_find_slot).
    #[inline]
    pub fn symtab_find_slot_bytes(&self, name: &[u8]) -> Option<*mut Value> {
        let b = self.find_bytes(name);
        if b.is_null() {
            return None;
        }
        // SAFETY: `b` is a live bucket.
        unsafe {
            let v = &mut (*b).val;
            Some(v.as_indirect().unwrap_or_else(|| ptr::from_mut(v)))
        }
    }

    /// Finds variable `name` (unwrapping `IS_INDIRECT` even when `IS_UNDEF`),
    /// or inserts `init` (must NOT be `Value::UNDEF`) if absent.
    #[inline]
    pub fn symtab_find_or_add_slot(&mut self, name: ZStr, init: Value) -> *mut Value {
        debug_assert!(!init.is_undef());
        if self.flags & PACKED != 0 {
            self.packed_to_hash();
        }
        let h = str_h(&name);
        let b = self.find_str(&name, h);
        // SAFETY: `b` is a live bucket when non-null.
        unsafe {
            if !b.is_null() {
                let v = &mut (*b).val;
                return v.as_indirect().unwrap_or_else(|| ptr::from_mut(v));
            }
            self.append_str(name, h, init);
            ptr::from_mut(&mut (*self.bucket(self.used - 1)).val)
        }
    }

    /// Reads variable `name` from the symbol table, unwrapping `IS_INDIRECT`
    /// and returning `None` when absent or `IS_UNDEF`.
    #[inline]
    pub fn symtab_get(&self, name: &[u8]) -> Option<&Value> {
        let p = self.symtab_find_slot_bytes(name)?;
        // SAFETY: any `IS_INDIRECT` target in a live symbol table is live.
        unsafe {
            let v = &*p;
            (!v.is_undef()).then_some(v)
        }
    }

    /// `zend_hash_update_ind` with `ZVAL_PTR_DTOR`: writes `value` (must NOT
    /// be `Value::UNDEF`) into the variable's unwrapped slot (or inserts it if
    /// absent) and returns any overwritten defined value for the caller to
    /// release.
    #[inline]
    pub fn symtab_set(&mut self, name: ZStr, value: Value) -> Option<Value> {
        debug_assert!(!value.is_undef());
        if self.flags & PACKED != 0 {
            self.packed_to_hash();
        }
        let h = str_h(&name);
        let b = self.find_str(&name, h);
        // SAFETY: `b` is a live bucket when non-null.
        unsafe {
            if !b.is_null() {
                let v = &mut (*b).val;
                return match v.as_indirect() {
                    Some(t) => {
                        let old = ptr::replace(t, value);
                        (!old.is_undef()).then_some(old)
                    }
                    None => v.replace(value),
                };
            }
            self.append_str(name, h, value);
            None
        }
    }

    /// `zend_hash_del_ind` with `ZVAL_PTR_DTOR`: unsets variable `name`
    /// (setting an `IS_INDIRECT` target to `IS_UNDEF` and flagging
    /// `HAS_EMPTY_IND`, or unlinking a direct bucket) and returns the removed
    /// defined value for the caller to release.
    #[inline]
    pub fn symtab_del(&mut self, name: &ZStr) -> Option<Value> {
        if self.is_packed() {
            return None;
        }
        let h = str_h(name);
        let b = self.find_str(name, h);
        if b.is_null() {
            return None;
        }
        // SAFETY: `b` is a live bucket.
        unsafe {
            if let Some(t) = (*b).val.as_indirect() {
                if (*t).is_undef() {
                    return None;
                }
                let old = ptr::replace(t, Value::UNDEF);
                self.flags |= HAS_EMPTY_IND;
                return Some(old);
            }
            let old = self.unlink_str_bucket(b, h);
            (!old.is_undef()).then_some(old)
        }
    }

    /// Visits every defined variable in the symbol table in insertion order,
    /// unwrapping `IS_INDIRECT` entries and skipping `IS_UNDEF` targets.
    ///
    /// # Safety
    /// Any `IS_INDIRECT` entry in `self` points to a live CV slot.
    pub unsafe fn symtab_for_each(&self, mut f: impl FnMut(&ZStr, &Value)) {
        if self.is_packed() {
            return;
        }
        // SAFETY: buckets `0..self.used` are initialised.
        unsafe {
            for i in 0..self.used {
                let b = self.bucket(i);
                if (*b).val.is_undef() || *b_key(b) == 0 {
                    continue;
                }
                let v = match (*b).val.as_indirect() {
                    Some(t) => &*t,
                    None => &(*b).val,
                };
                if v.is_undef() {
                    continue;
                }
                let k = &*b_key(b).cast::<ZStr>();
                f(k, v);
            }
        }
    }

    /// Visits every direct (non-`IS_INDIRECT`, non-`IS_UNDEF`) bucket value in
    /// the symbol table — used by GC traversal, since `IS_INDIRECT` targets
    /// are traced directly via their owning frame's CV slots.
    pub fn symtab_for_each_direct(&self, mut f: impl FnMut(&Value)) {
        if self.is_packed() {
            return;
        }
        // SAFETY: buckets `0..self.used` are initialised.
        unsafe {
            for i in 0..self.used {
                let b = self.bucket(i);
                let v = &(*b).val;
                if v.is_undef() || v.as_indirect().is_some() {
                    continue;
                }
                f(v);
            }
        }
    }

    /// `zend_proptable_to_symtable(&EG(symbol_table), 1)` (`ZEND_FETCH_GLOBALS`
    /// and `get_defined_vars`): copies every defined variable in insertion
    /// order, unwrapping `IS_INDIRECT` entries, unwrapping refcount-1
    /// `Reference`s (`zend_array_dup`), and converting canonical numeric names
    /// to integer keys.
    ///
    /// # Safety
    /// Any `IS_INDIRECT` entry in `self` points to a live CV slot.
    #[must_use]
    pub unsafe fn symtab_to_array(&self) -> HashTable {
        // SAFETY: the caller's.
        if let Some(t) = unsafe { self.symtab_dup() } {
            return t;
        }
        let mut out = HashTable::with_capacity_mixed(self.used as usize);
        // SAFETY: the caller's.
        unsafe {
            self.symtab_for_each(|k, v| {
                let v = match v.kind() {
                    Kind::Reference(r) if r.refcount() == 1 => r.get(),
                    _ => v.clone(),
                };
                if ArrayKey::surely_str(k.as_bytes()) {
                    out.add_new_str(k.clone(), v);
                } else {
                    out.insert(ArrayKey::from_zstr(k), v);
                }
            });
        }
        out
    }

    /// [`symtab_to_array`](Self::symtab_to_array) when no name is numeric
    /// (`zend_proptable_to_symtable` going to `zend_array_dup`): each
    /// defined variable's bucket is copied with its key and hash and
    /// linked into its chain in the same pass. `None` when a key is numeric or an
    /// integer, or the table is empty.
    ///
    /// # Safety
    /// Any `IS_INDIRECT` entry in `self` points to a live CV slot.
    unsafe fn symtab_dup(&self) -> Option<HashTable> {
        if self.is_packed() || self.count == 0 {
            return None;
        }
        // SAFETY: buckets `0..self.used` are initialised; the copy's block
        // is as large as the source's, and each bucket is linked into its
        // chain as it is written. On a numeric key the copy made so far is
        // dropped whole.
        unsafe {
            let mut out = HashTable::with_capacity_mixed(self.used as usize);
            out.data = Self::hash_alloc(self.cap);
            out.mask = self.mask;
            out.cap = self.cap;
            let mut to = 0u32;
            for from in 0..self.used {
                let src = self.bucket(from);
                if (*src).val.is_undef() {
                    continue;
                }
                let val = match (*src).val.as_indirect() {
                    Some(p) => &*p,
                    None => &(*src).val,
                };
                if val.is_undef() {
                    continue;
                }
                let key = *b_key(src);
                if key == 0 || !ArrayKey::surely_str((*b_key(src).cast::<ZStr>()).as_bytes()) {
                    out.used = to;
                    out.count = to;
                    return None;
                }
                let dst = out.bucket(to);
                // `zend_array_dup_value`: the value copied, its count
                // raised, a lone reference unwrapped.
                ptr::copy_nonoverlapping(ptr::from_ref(val), &raw mut (*dst).val, 1);
                dup_value(dst.cast(), self);
                let hash = *b_h(src);
                *b_h(dst) = hash;
                *b_key(dst) = key;
                key_addref(key as u64);
                if key.trailing_zeros() >= 2 {
                    out.flags &= !STATIC_KEYS;
                }
                #[allow(clippy::cast_possible_truncation)]
                let head = out.head(hash as u32);
                *b_next(dst) = *head;
                *head = to;
                to += 1;
            }
            out.used = to;
            out.count = to;
            Some(out)
        }
    }

    /// Scans backwards from `limit.min(self.used as usize)` down to `0` for
    /// the first live entry holding a sole-owned object (`refcount == 1`),
    /// removes it from the table (unlinking direct buckets, setting indirect
    /// targets to `IS_UNDEF`), and returns `(bucket_index, value)` so request
    /// shutdown can run `__destruct()` in reverse declaration order without
    /// holding a borrow on the table.
    ///
    /// # Safety
    /// Any `IS_INDIRECT` entry in `self` points to a live CV slot.
    pub unsafe fn symtab_take_sole_object_rev(&mut self, limit: usize) -> Option<(usize, Value)> {
        if self.is_packed() {
            return None;
        }
        let end = limit.min(self.used as usize);
        // SAFETY: `i < self.used` and table is in hash mode.
        unsafe {
            for i in (0..end).rev() {
                let b = self.bucket(i as u32);
                if (*b).val.is_undef() || *b_key(b) == 0 {
                    continue;
                }
                if let Some(t) = (*b).val.as_indirect() {
                    if let Kind::Object(o) = (*t).kind() {
                        if o.refcount() == 1 {
                            let old = ptr::replace(t, Value::UNDEF);
                            self.flags |= HAS_EMPTY_IND;
                            return Some((i, old));
                        }
                    }
                } else if let Kind::Object(o) = (*b).val.kind() {
                    if o.refcount() == 1 {
                        let h = *b_h(b);
                        let old = self.unlink_str_bucket(b, h);
                        return Some((i, old));
                    }
                }
            }
        }
        None
    }

    /// Sets the element with key `key` (`zend_hash_update` /
    /// `zend_hash_index_update`); returns the value it replaced.
    #[inline]
    pub fn insert(&mut self, key: impl Into<ArrayKey>, value: Value) -> Option<Value> {
        match key.into().into_owned() {
            KeyOwned::Int(k) => self.insert_int(k, value),
            KeyOwned::Str(s) => self.insert_str_raw(s, value),
        }
    }

    /// `zend_hash_add` / `zend_hash_index_add`: stores the element unless
    /// the key is taken. Returns whether it was stored.
    #[inline]
    /// Slices `take` elements starting at `skip` from a hole-free packed table
    /// (`array_slice`), using one allocation and a contiguous copy + refcount pass.
    #[must_use]
    pub fn slice_packed(&self, skip: usize, take: usize) -> ZArray {
        debug_assert!(self.is_packed() && self.is_without_holes());
        if take == 0 {
            return ZArray::new();
        }
        debug_assert!(skip + take <= self.used as usize);
        let mut t = HashTable::new();
        let cap = size_for(take);
        t.packed_resize(cap);
        // SAFETY: `skip + take <= self.used`; `t` has `cap >= take` packed slots.
        unsafe {
            let src = self.data.as_ptr().add(skip * 16);
            let dst = t.data.as_ptr();
            if self.flags & IMMUTABLE_LEAF != 0 {
                ptr::copy_nonoverlapping(src, dst, take * 16);
                t.flags |= IMMUTABLE_LEAF;
            } else {
                dup_packed_elements(src, dst, take, self);
            }
            t.used = take as u32;
            t.count = take as u32;
            t.next_free = take as i64;
        }
        ZArray::from_table(t)
    }

    /// Pads a hole-free packed table to `size` elements with copies of `value`
    /// (`array_pad`), using a single allocation, raw copy, and a single bulk
    /// refcount increment for the pad value.
    #[must_use]
    pub fn pad_packed(&self, size: usize, pad_left: bool, value: &Value) -> ZArray {
        debug_assert!(self.is_packed() && self.is_without_holes());
        let len = self.used as usize;
        debug_assert!(size > len);
        let pads = size - len;
        let mut t = HashTable::new();
        t.packed_resize(size_for(size));
        // SAFETY: `t` has room for `size` packed slots; `self` has `len` live
        // packed slots.
        unsafe {
            let base = t.data.as_ptr();
            let (src_dst, pad_dst) = if pad_left {
                (base.add(pads * 16), base)
            } else {
                (base, base.add(len * 16))
            };
            let self_leaf = self.flags & IMMUTABLE_LEAF != 0;
            if len > 0 {
                if self_leaf {
                    ptr::copy_nonoverlapping(self.data.as_ptr(), src_dst, len * 16);
                } else {
                    dup_packed_elements(self.data.as_ptr(), src_dst, len, self);
                }
            }
            let val_leaf = !value.is_refcounted();
            if !val_leaf {
                addref_raw_n(ptr::from_ref(value).cast::<u8>(), pads as u32);
            }
            let pad_slots = pad_dst.cast::<Value>();
            for i in 0..pads {
                pad_slots.add(i).write(ptr::read(value));
            }
            if self_leaf && val_leaf {
                t.flags |= IMMUTABLE_LEAF;
            }
            t.used = size as u32;
            t.count = size as u32;
            t.next_free = size as i64;
        }
        ZArray::from_table(t)
    }

    /// Reverses a hole-free packed table (`array_reverse($a, false)`), using
    /// one allocation and a direct reverse copy + refcount bump.
    #[must_use]
    pub fn reverse_packed(&self) -> ZArray {
        debug_assert!(self.is_packed() && self.is_without_holes());
        let n = self.used as usize;
        if n == 0 {
            return ZArray::new();
        }
        let mut t = HashTable::new();
        t.packed_resize(size_for(n));
        // SAFETY: `self` has `n` initialised packed slots; `t` has `cap >= n`.
        unsafe {
            let src = self.data.as_ptr();
            let dst = t.data.as_ptr();
            if self.flags & IMMUTABLE_LEAF != 0 {
                for i in 0..n {
                    ptr::copy_nonoverlapping(src.add((n - 1 - i) * 16), dst.add(i * 16), 16);
                }
                t.flags |= IMMUTABLE_LEAF;
            } else {
                for i in 0..n {
                    let s = src.add((n - 1 - i) * 16);
                    let d = dst.add(i * 16);
                    ptr::copy_nonoverlapping(s, d, 16);
                    let ti = s.add(crate::value::TYPE_OFFSET).cast::<u32>().read();
                    if ti & ((crate::value::IS_TYPE_REFCOUNTED as u32) << 8) != 0 {
                        if unexpected((ti as u8) == ty::REFERENCE) && dup_value_ref(d, self) {
                            // Unwrapped lone reference already copied its target.
                        } else {
                            let rc = s.cast::<*mut u32>().read();
                            *rc = (*rc).wrapping_add(1);
                        }
                    }
                }
            }
            t.used = n as u32;
            t.count = n as u32;
            t.next_free = n as i64;
        }
        ZArray::from_table(t)
    }

    /// Single-probe add for integer key `k`: clones and inserts `value` only
    /// when `k` is not already present (`zend_hash_index_add`).
    #[inline]
    pub fn add_int_if_absent(&mut self, k: i64, value: &Value) {
        if self.is_packed() {
            if (k as u64) < u64::from(self.used)
                && unsafe { !(*self.slots().add(k as usize)).is_undef() }
            {
                return;
            }
            self.insert_int(k, value.clone());
            return;
        }
        if self.find_int(k).is_null() {
            // SAFETY: key is absent in hash mode.
            unsafe { self.append(k as u64, 0, value.clone()) };
            if k >= self.next_free {
                self.next_free = k.saturating_add(1);
            }
        }
    }

    /// Single-probe symtable add for string key `s`: normalizes numeric string
    /// keys, clones and inserts `value` only when the key is absent.
    #[inline]
    pub fn add_sym_if_absent(&mut self, s: &ZStr, value: &Value) {
        if let Some(k) = numeric_key(s.as_bytes()) {
            self.add_int_if_absent(k, value);
            return;
        }
        let h = str_h(s);
        if self.is_packed() {
            self.ensure_hash();
            // SAFETY: packed table had no string keys.
            unsafe { self.append_str_ref(s, h, value.clone()) };
            return;
        }
        if self.find_str(s, h).is_null() {
            // SAFETY: key is absent.
            unsafe { self.append_str_ref(s, h, value.clone()) };
        }
    }

    pub fn add(&mut self, key: impl Into<ArrayKey>, value: Value) -> bool {
        let key = key.into();
        if self.contains_key(&key) {
            return false;
        }
        self.insert(key, value);
        true
    }

    // -- removal ------------------------------------------------------------

    /// Removes integer key `k`, returning its old value if present.
    #[inline]
    pub fn remove_int(&mut self, k: i64) -> Option<Value> {
        // SAFETY: indices are checked; unlinking maintains chain integrity.
        unsafe {
            if self.is_packed() {
                if (k as u64) >= u64::from(self.used) {
                    return None;
                }
                let old = (*self.slots().add(k as usize)).take()?;
                self.count -= 1;
                if k as u64 == u64::from(self.used) - 1 {
                    while self.used > 0 && (*self.slots().add(self.used as usize - 1)).is_undef() {
                        self.used -= 1;
                    }
                    self.pos = self.pos.min(self.used);
                    self.iterators_clamp_max();
                }
                return Some(old);
            }
            let b = self.find_int(k);
            if b.is_null() {
                return None;
            }
            Some(self.unlink_and_take(b, k as u64))
        }
    }

    /// Removes string key `s` (applying PHP's numeric-key conversion when
    /// `numeric_check` is true), returning its old value if present.
    #[inline]
    pub fn remove_sym(&mut self, s: &ZStr, numeric_check: bool) -> Option<Value> {
        if numeric_check {
            if let Some(k) = numeric_key(s.as_bytes()) {
                return self.remove_int(k);
            }
        }
        if self.is_packed() {
            return None;
        }
        let h = str_h(s);
        let b = self.find_str(s, h);
        if b.is_null() {
            return None;
        }
        // SAFETY: `b` is a live bucket in chain `h`.
        Some(unsafe { self.unlink_and_take(b, h) })
    }

    /// Unlinks live bucket `b` (hash `h`) from its chain and returns its value.
    ///
    /// # Safety
    /// `b` is a live bucket in this hash-mode table at hash `h`.
    #[inline]
    unsafe fn unlink_and_take(&mut self, b: *mut Bucket, h: u64) -> Value {
        unsafe {
            let i = b.offset_from(self.bucket(0)) as u32;
            let head = self.head(h as u32);
            if *head == i {
                *head = *b_next(b);
            } else {
                let mut p = self.bucket(*head);
                while *b_next(p) != i {
                    p = self.bucket(*b_next(p));
                }
                *b_next(p) = *b_next(b);
            }
            // `_zend_hash_del_el_ex`: `ZVAL_UNDEF(&p->val)`, the key released.
            let old = (*b).val.take_keep_u2();
            ptr::drop_in_place(&raw mut (*b).key);
            *b_h(b) = 0;
            *b_key(b) = 0;
            self.count -= 1;
            if i == self.used - 1 {
                while self.used > 0 && (*self.bucket(self.used - 1)).val.is_undef() {
                    self.used -= 1;
                }
                self.pos = self.pos.min(self.used);
                self.iterators_clamp_max();
            }
            old
        }
    }

    /// `zend_hash_del` / `zend_hash_index_del`.
    pub fn remove(&mut self, key: &ArrayKey) -> Option<Value> {
        match key.kind() {
            KeyRef::Int(k) => self.remove_int(*k),
            KeyRef::Str(s) => {
                if self.is_packed() {
                    return None;
                }
                let h = key.h();
                let b = self.find_str(s, h);
                if b.is_null() {
                    return None;
                }
                // SAFETY: `b` is a live bucket in chain `h`.
                Some(unsafe { self.unlink_and_take(b, h) })
            }
        }
    }

    /// Removes and returns the last element (`array_pop`), the next free
    /// index stepping back when it was the element's.
    pub fn pop(&mut self) -> Option<(ArrayKey, Value)> {
        // A list without holes or iterators: the last slot is read out and
        // the table shrinks by one; no hole can lead the table, so the
        // pointer reset lands on 0.
        if self.is_packed() && self.used == self.count && self.count > 0 && !self.has_iterators() {
            let k = i64::from(self.used) - 1;
            // SAFETY: slot `used - 1` is below `used` and holds a value
            // (no holes); it is taken out and `used` steps back over it.
            let v = unsafe { (*self.slots().add(k as usize)).take() }?;
            self.used -= 1;
            self.count -= 1;
            if k == self.next_free.wrapping_sub(1) {
                self.next_free -= 1;
            }
            self.pos = 0;
            return Some((ArrayKey::Int(k), v));
        }
        let k = if self.is_packed() && self.count > 0 {
            ArrayKey::Int(i64::from(self.used) - 1)
        } else {
            self.iter().next_back()?.0.clone()
        };
        let v = self.remove(&k)?;
        if matches!(k.kind(), KeyRef::Int(i) if *i == self.next_free.wrapping_sub(1)) {
            self.next_free -= 1;
        }
        // `zend_hash_internal_pointer_reset`.
        self.reset();
        Some((k, v))
    }

    /// `zend_hash_clean`.
    pub fn clear(&mut self) {
        drop(self.replace_contents(HashTable::new()));
    }

    // -- iteration ----------------------------------------------------------

    /// The elements in order.
    #[inline(always)]
    #[must_use]
    pub fn iter(&self) -> Iter<'_> {
        Iter {
            t: self,
            i: 0,
            end: self.used,
        }
    }

    /// The keys in order.
    #[inline]
    pub fn keys(&self) -> impl DoubleEndedIterator<Item = &ArrayKey> + '_ {
        self.iter().map(|(k, _)| k)
    }

    /// Whether every key is a string, and with `names` none of them one
    /// array access takes for an integer (`"12"`).
    #[must_use]
    pub fn has_string_keys_only(&self, names: bool) -> bool {
        if self.is_packed() {
            return self.is_empty();
        }
        (0..self.used).all(|i| {
            // SAFETY: indices below `used` are initialised elements.
            let b = unsafe { &*self.bucket(i) };
            match &b.key.key {
                Some(s) => {
                    !names
                        || s.as_bytes().first().is_none_or(|&c| c > b'9')
                        || b.val.is_undef()
                        || crate::numeric::handle_numeric_str(s.as_bytes()).is_none()
                }
                None => b.val.is_undef(),
            }
        })
    }

    /// The values in order (`ZEND_HASH_FOREACH_VAL`).
    #[inline(always)]
    #[must_use]
    pub fn values(&self) -> Values<'_> {
        let step = if self.is_packed() { 16 } else { 32 };
        let cur = self.data.as_ptr().cast_const();
        // SAFETY: one past the last element stored.
        Values {
            cur,
            end: unsafe { cur.add(self.used as usize * step) },
            step,
            life: PhantomData,
        }
    }

    /// The first element.
    #[must_use]
    pub fn first(&self) -> Option<(&ArrayKey, &Value)> {
        self.iter().next()
    }

    /// The last element.
    #[must_use]
    pub fn last(&self) -> Option<(&ArrayKey, &Value)> {
        self.iter().next_back()
    }

    /// The last element's value, writable.
    #[must_use]
    pub fn last_mut(&mut self) -> Option<&mut Slot> {
        let mut i = self.used;
        while i > 0 {
            i -= 1;
            // SAFETY: indices below `used` are initialised elements; the
            // value is the first field of a bucket.
            if let Some(v) = unsafe { (*self.value_at(i)).as_opt_mut() } {
                return Some(Slot::from_mut(v));
            }
        }
        None
    }

    /// The value of the element at storage index `i`.
    #[inline(always)]
    fn value_at(&self, i: u32) -> *mut Value {
        let step = if self.is_packed() { 16 } else { 32 };
        // SAFETY: the caller keeps `i` below `used`.
        unsafe { self.data.as_ptr().add(i as usize * step).cast() }
    }

    /// The element at storage index `i`, if it is not a hole.
    #[inline(always)]
    fn elem(&self, i: u32) -> Option<(&ArrayKey, &Value)> {
        // SAFETY: the caller keeps `i` below `used`.
        unsafe {
            if self.is_packed() {
                (*self.slots().add(i as usize))
                    .as_opt()
                    .map(|v| (int_key(i), v))
            } else {
                let b = &*self.bucket(i);
                b.val.as_opt().map(|v| (&b.key, v))
            }
        }
    }

    /// The elements in order, values writable.
    pub fn iter_mut(&mut self) -> impl Iterator<Item = (&ArrayKey, &mut Slot)> + '_ {
        let (packed, used, data) = (self.is_packed(), self.used, self.data.as_ptr());
        (0..used).filter_map(move |i| {
            // SAFETY: each index is visited once; `self` is borrowed mutably
            // for the iterator's life; a bucket's key and value are
            // different fields.
            unsafe {
                if packed {
                    (*data.cast::<Value>().add(i as usize))
                        .as_opt_mut()
                        .map(|v| (int_key(i), Slot::from_mut(v)))
                } else {
                    let b = data.cast::<Bucket>().add(i as usize);
                    (*b).val
                        .as_opt_mut()
                        .map(|v| (&(*b).key, Slot::from_mut(v)))
                }
            }
        })
    }

    /// The values in order, writable.
    pub fn values_mut(&mut self) -> impl Iterator<Item = &mut Slot> + '_ {
        let (step, used, data) = (
            if self.is_packed() { 16 } else { 32 },
            self.used as usize,
            self.data.as_ptr(),
        );
        // SAFETY: each element is visited once, under the mutable borrow.
        (0..used).filter_map(move |i| unsafe {
            (*data.add(i * step).cast::<Value>())
                .as_opt_mut()
                .map(Slot::from_mut)
        })
    }

    // -- the internal pointer (`zend_hash_*_ex` on `nInternalPointer`) ------

    /// `_zend_hash_get_valid_pos`: `pos`, moved forward over holes.
    #[inline]
    #[must_use]
    pub fn valid_pos(&self, mut pos: u32) -> u32 {
        // SAFETY: only indices below `used` are read.
        while pos < self.used && unsafe { (*self.value_at(pos)).is_undef() } {
            pos += 1;
        }
        pos
    }

    /// `nInternalPointer`: a storage index, at or past the number of stored
    /// elements when there is no current element.
    #[inline]
    #[must_use]
    pub fn internal_pointer(&self) -> u32 {
        self.pos
    }

    /// Sets `nInternalPointer`.
    #[inline]
    pub fn set_internal_pointer(&mut self, pos: u32) {
        self.pos = pos;
    }

    /// The storage index of the element with key `key`, for
    /// [`set_internal_pointer`](Self::set_internal_pointer).
    #[must_use]
    pub fn position_of(&self, key: &ArrayKey) -> Option<u32> {
        if self.is_packed() {
            let KeyRef::Int(k) = key.kind() else {
                return None;
            };
            self.get_int(*k).map(|_| *k as u32)
        } else {
            let b = match key.kind() {
                KeyRef::Int(k) => self.find_int(*k),
                KeyRef::Str(s) => self.find_str(s, key.h()),
            };
            // SAFETY: a found bucket is one of this table's.
            (!b.is_null()).then(|| unsafe { b.offset_from(self.bucket(0)) as u32 })
        }
    }

    /// `zend_hash_internal_pointer_reset`.
    pub fn reset(&mut self) {
        self.pos = self.valid_pos(0);
    }

    /// `zend_hash_internal_pointer_end`.
    pub fn end(&mut self) {
        let mut i = self.used;
        while i > 0 {
            i -= 1;
            // SAFETY: below `used`.
            if unsafe { (*self.value_at(i)).is_def() } {
                self.pos = i;
                return;
            }
        }
        self.pos = self.used;
    }

    /// `zend_hash_move_forward`.
    pub fn move_next(&mut self) {
        let i = self.valid_pos(self.pos);
        if i < self.used {
            self.pos = self.valid_pos(i + 1);
        }
    }

    /// `zend_hash_move_backwards`.
    pub fn move_prev(&mut self) {
        let mut i = self.pos;
        if i < self.used {
            while i > 0 {
                i -= 1;
                // SAFETY: below `used`.
                if unsafe { (*self.value_at(i)).is_def() } {
                    self.pos = i;
                    return;
                }
            }
            self.pos = self.used;
        }
    }

    /// `zend_hash_get_current_data`.
    #[must_use]
    pub fn current(&self) -> Option<&Value> {
        let i = self.valid_pos(self.pos);
        if i < self.used {
            // SAFETY: below `used`.
            unsafe { (*self.value_at(i)).as_opt() }
        } else {
            None
        }
    }

    /// `zend_hash_get_current_key`.
    #[must_use]
    pub fn current_key(&self) -> Option<&ArrayKey> {
        let i = self.valid_pos(self.pos);
        if i < self.used {
            self.elem(i).map(|(k, _)| k)
        } else {
            None
        }
    }

    // -- whole-table operations ---------------------------------------------

    /// `zend_hash_merge`: adds the elements of `other` under their keys;
    /// where a key exists it is replaced only if `overwrite`.
    pub fn merge(&mut self, other: &HashTable, overwrite: bool) {
        for (k, v) in other {
            if overwrite || !self.contains_key(k) {
                self.insert(k, v.clone());
            }
        }
    }

    /// `zend_hash_sort`: reorders the elements with php-src's sort
    /// (`zend_sort`), `cmp` comparing two elements as `(key, value, key,
    /// value)` and only its sign mattering. Elements that compare equal keep
    /// their order, as php-src arranges by numbering them first (`Z_EXTRA`).
    /// With `renumber` the result is a list (keys 0, 1, 2 ...).
    pub fn sort_by(
        &mut self,
        mut cmp: impl FnMut(&ArrayKey, &Value, &ArrayKey, &Value) -> i32,
        renumber: bool,
    ) {
        struct Item {
            key: ArrayKey,
            val: Value,
            pos: u32,
        }
        let n = self.len();
        // `zend_hash_sort_internal`: nothing to sort; one element of a list
        // already has its index.
        if n <= 1 {
            if !renumber || n == 0 {
                return;
            }
            if self.is_packed() && self.is_without_holes() {
                self.pos = 0;
                self.next_free = 1;
                return;
            }
        }
        let next_free = self.next_free;
        // A table whose entries stay where they are: the order only ever
        // moves values between positions, never keys, so when no key is
        // added or renumbered (`sort()` of a list, every by-key sort) the
        // values/buckets can be permuted in place without allocating a new
        // table or rehashing keys (`zend_hash_sort_ex`).
        if n > 1 && self.is_without_holes() {
            if renumber && self.keys_are_sequential() {
                // A renumbering sort over sequential keys leaves the
                // keys where they are, so only the values move between
                // positions.
                if self.sort_values_in_place(&mut cmp) {
                    self.pos = 0;
                    // `zend_hash_sort_ex`: the renumbering sets the next
                    // free index, which holes at the end had left above.
                    self.next_free = i64::from(self.used);
                    return;
                }
            } else if !renumber {
                // A sort that keeps the keys moves each key with its value,
                // so whole buckets swap. A list becomes a hash first, as in
                // `zend_hash_sort_ex` (`zend_hash_packed_to_hash`).
                if self.is_packed() {
                    self.packed_to_hash();
                }
                if self.sort_buckets_in_place(&mut cmp) {
                    self.pos = 0;
                    return;
                }
            }
        }
        let mut items: Vec<Item> = Vec::with_capacity(n);
        for (key, val) in self.take_contents() {
            let pos = items.len() as u32;
            items.push(Item { key, val, pos });
        }
        crate::sort::zend_sort(&mut items, &mut |a: &Item, b: &Item| {
            let r = cmp(&a.key, &a.val, &b.key, &b.val);
            if r != 0 {
                r
            } else if a.pos > b.pos {
                1
            } else {
                -1
            }
        });
        let iters = self.flags & ITER_MASK;
        self.flags &= !ITER_MASK;
        if renumber {
            *self = fill_packed(n, items.into_iter().map(|it| it.val));
        } else {
            let mut t = HashTable::with_capacity_mixed(n);
            for it in items {
                // SAFETY: the keys came out of one table: each is new here.
                unsafe {
                    match it.key.into_owned() {
                        KeyOwned::Int(k) => t.append(k as u64, 0, it.val),
                        KeyOwned::Str(s) => {
                            let h = str_h(&s);
                            t.append_str(s, h, it.val);
                        }
                    }
                }
            }
            t.next_free = next_free;
            *self = t;
        }
        self.flags |= iters;
        // The internal pointer is reset, whatever it was.
        self.pos = 0;
    }

    /// Whether the keys are 0, 1, ... `used - 1` in place: a map already
    /// in list shape, which a renumbering sort leaves as it is.
    fn keys_are_sequential(&self) -> bool {
        if self.is_packed() {
            return true;
        }
        for i in 0..self.used {
            let b = self.bucket(i);
            // SAFETY: a live bucket.
            let ok = unsafe { *b_key(b) == 0 && *b_h(b) as i64 == i64::from(i) };
            if !ok {
                return false;
            }
        }
        true
    }

    /// Permute the values between the positions of a hole-free table with
    /// `cmp`, leaving keys, buckets and the map alone (`zend_array_sort`:
    /// the buckets are moved, but moving only the values between positions
    /// is the same when the keys stay in place). Returns false if `cmp`
    /// needs keys the packed form does not store and cannot synthesise.
    fn sort_values_in_place(
        &mut self,
        cmp: &mut impl FnMut(&ArrayKey, &Value, &ArrayKey, &Value) -> i32,
    ) -> bool {
        let packed = self.is_packed();
        let used = self.used as usize;
        let mut stack_buf = [0u32; 256];
        let mut heap_buf = Vec::new();
        let idx: &mut [u32] = if used <= stack_buf.len() {
            &mut stack_buf[..used]
        } else {
            heap_buf.resize(used, 0);
            &mut heap_buf
        };
        for (i, slot) in idx.iter_mut().enumerate() {
            *slot = i as u32;
        }
        crate::sort::zend_sort(&mut *idx, &mut |a: &u32, b: &u32| {
            let ka = if packed {
                ArrayKey::Int(i64::from(*a))
            } else {
                ArrayKey::Int(0)
            };
            let kb = if packed {
                ArrayKey::Int(i64::from(*b))
            } else {
                ArrayKey::Int(0)
            };
            let ea = self.entry_at(*a);
            let eb = self.entry_at(*b);
            let (va, oa) = match ea {
                Some(x) => x,
                None => return 0,
            };
            let (vb, ob) = match eb {
                Some(x) => x,
                None => return 0,
            };
            // (`unwrap_or`'s argument would be eager: the synthesised
            // keys are named only when the table is packed.)
            let ra = match oa {
                Some(k) => k,
                None if packed => &ka,
                None => return 0,
            };
            let rb = match ob {
                Some(k) => k,
                None if packed => &kb,
                None => return 0,
            };
            let r = cmp(ra, va, rb, vb);
            if r != 0 {
                r
            } else if a > b {
                1
            } else {
                -1
            }
        });
        // Rotate each cycle through a temporary: the value belonging at
        // a position moves in from where it stands, the hole it leaves
        // walks on, and the cycle's first value closes the last hole.
        let mut pos = 0usize;
        while pos < idx.len() {
            if idx[pos] as usize == pos {
                pos += 1;
                continue;
            }
            // SAFETY: below the hole-free `used`; `value_at` is the
            // value slot of a position, whatever the table's layout.
            // The read leaves one hole at a time, and every path out of
            // the loop fills a hole again, so no value is lost or held
            // twice.
            unsafe {
                let tmp = std::ptr::read(self.value_at(pos as u32));
                let mut cur = pos;
                loop {
                    let src = idx[cur] as usize;
                    // Mark the position done: the walk's own cycle must
                    // not be found again by the positions after it.
                    idx[cur] = cur as u32;
                    if src == pos {
                        break;
                    }
                    std::ptr::copy_nonoverlapping(
                        self.value_at(src as u32),
                        self.value_at(cur as u32),
                        1,
                    );
                    cur = src;
                }
                std::ptr::write(self.value_at(cur as u32), tmp);
            }
            pos += 1;
        }
        true
    }

    /// Permute whole buckets (key and value together) between the
    /// positions of a hole-free hash table with `cmp`, leaving the map
    /// alone until the chains are built again: each key keeps its value,
    /// which is what a by-key sort (`asort()`, `ksort()`) of a table that
    /// stays in place needs.
    fn sort_buckets_in_place(
        &mut self,
        cmp: &mut impl FnMut(&ArrayKey, &Value, &ArrayKey, &Value) -> i32,
    ) -> bool {
        let used = self.used as usize;
        let mut stack_buf = [0u32; 256];
        let mut heap_buf = Vec::new();
        let idx: &mut [u32] = if used <= stack_buf.len() {
            &mut stack_buf[..used]
        } else {
            heap_buf.resize(used, 0);
            &mut heap_buf
        };
        for (i, slot) in idx.iter_mut().enumerate() {
            *slot = i as u32;
        }
        // Raw buckets for the comparator: the sort moves nothing.
        let buckets = self.bucket(0);
        crate::sort::zend_sort(&mut *idx, &mut |a: &u32, b: &u32| {
            // SAFETY: below `used` of a hole-free table, so live `Some`
            // buckets, borrowed only for the comparison.
            let (ka, va) = unsafe {
                let ba = &*buckets.add(*a as usize);
                (&ba.key, ba.val.as_opt().unwrap_unchecked())
            };
            let (kb, vb) = unsafe {
                let bb = &*buckets.add(*b as usize);
                (&bb.key, bb.val.as_opt().unwrap_unchecked())
            };
            let r = cmp(ka, va, kb, vb);
            if r != 0 {
                r
            } else if a > b {
                1
            } else {
                -1
            }
        });
        self.permute_buckets(idx);
        true
    }

    /// The list of the values of `lists` in order, `n` of them in all, each
    /// a list without holes or empty (`array_merge()` of lists: the result filled as
    /// `ZEND_HASH_FILL_PACKED` does). A reference nobody else holds is
    /// copied as its value.
    #[must_use]
    pub fn concat_lists<'a>(n: usize, mut lists: impl Iterator<Item = &'a HashTable>) -> HashTable {
        let mut t = HashTable::new();
        if n == 0 {
            // `php_array_merge_wrapper`: the result gets its block by the
            // first array's layout, even with nothing to copy
            // (`zend_hash_real_init_packed` after a list).
            if lists.next().is_some_and(HashTable::is_packed_initialized) {
                t.real_init_packed();
            }
            return t;
        }
        t.packed_resize(size_for(n));
        let mut at = 0usize;
        let mut all_leaf = true;
        for src in lists {
            if src.is_empty() {
                continue;
            }
            assert!(src.is_packed() && src.used == src.count);
            let len = src.used as usize;
            assert!(at + len <= n);
            // SAFETY: the block holds at least `n` slots, `len` more than
            // `at` are in it, and `src` holds `len` live values; the copied
            // bits take a count each (a lone reference is replaced, without
            // a drop, by a copy of its value).
            unsafe {
                let dst = t.data.as_ptr().add(at * 16);
                ptr::copy_nonoverlapping(src.data.as_ptr(), dst, len * 16);
                if src.flags & IMMUTABLE_LEAF == 0 {
                    all_leaf = false;
                    for i in 0..len {
                        let p = dst.add(i * 16);
                        let ti = p.add(crate::value::TYPE_OFFSET).cast::<u32>().read();
                        if ti & ((crate::value::IS_TYPE_REFCOUNTED as u32) << 8) != 0 {
                            if unexpected((ti as u8) == ty::REFERENCE) {
                                let r = &*p.cast::<crate::PhpRef>();
                                if r.refcount() == 1 {
                                    let inner = (*r.as_ptr()).clone();
                                    b_set_val(p.cast::<Bucket>(), inner);
                                    continue;
                                }
                            }
                            let rc = p.cast::<*mut u32>().read();
                            *rc = (*rc).wrapping_add(1);
                        }
                    }
                }
            }
            at += len;
        }
        if all_leaf {
            t.flags |= IMMUTABLE_LEAF;
        }
        t.used = at as u32;
        t.count = at as u32;
        t.next_free = at as i64;
        t
    }

    /// `asort()` / `arsort()` of a table of integers without holes: the buckets
    /// are ordered by value (equal values keep their order) with each key
    /// staying with its value. `false`, nothing changed, for any other table.
    pub fn sort_ints_assoc(&mut self, reverse: bool) -> bool {
        let n = self.used as usize;
        if n < 2 || self.used != self.count {
            return false;
        }
        // Fast path for tiny 2- and 3-element integer tables (zero stack array
        // initialization or general sort overhead).
        if n <= 3 {
            // SAFETY: `0..n` are below `used` of a hole-free table.
            let v0 = match unsafe { &*self.value_at(0) }.as_opt().map(Value::kind) {
                Some(Kind::Int(v)) => *v,
                _ => return false,
            };
            let v1 = match unsafe { &*self.value_at(1) }.as_opt().map(Value::kind) {
                Some(Kind::Int(v)) => *v,
                _ => return false,
            };
            if n == 2 {
                let swap = if reverse { v0 < v1 } else { v0 > v1 };
                if self.is_packed() {
                    self.packed_to_hash();
                }
                self.pos = 0;
                if swap {
                    // SAFETY: hash table without holes, `used == 2`.
                    unsafe {
                        std::ptr::swap(self.bucket(0), self.bucket(1));
                        for h in 0..self.cap {
                            *self.head(h) = INVALID;
                        }
                        self.rechain();
                    }
                }
                return true;
            }
            let v2 = match unsafe { &*self.value_at(2) }.as_opt().map(Value::kind) {
                Some(Kind::Int(v)) => *v,
                _ => return false,
            };
            let mut a = [(v0, 0u32), (v1, 1u32), (v2, 2u32)];
            let gt = |x: (i64, u32), y: (i64, u32)| {
                if reverse {
                    x.0 < y.0
                } else {
                    x.0 > y.0
                }
            };
            if gt(a[0], a[1]) {
                a.swap(0, 1);
            }
            if gt(a[1], a[2]) {
                a.swap(1, 2);
                if gt(a[0], a[1]) {
                    a.swap(0, 1);
                }
            }
            if self.is_packed() {
                self.packed_to_hash();
            }
            self.pos = 0;
            if a[0].1 == 0 && a[1].1 == 1 && a[2].1 == 2 {
                return true;
            }
            let mut idx = [a[0].1, a[1].1, a[2].1];
            self.permute_buckets(&mut idx);
            return true;
        }
        // A first value that is no integer settles it before the buffer
        // is set up.
        // SAFETY: 0 is below `used` (at least 4) of a table without holes.
        if !matches!(
            unsafe { &*self.value_at(0) }.as_opt().map(Value::kind),
            Some(Kind::Int(_))
        ) {
            return false;
        }
        let mut stack_pairs = [std::mem::MaybeUninit::<(i64, u32)>::uninit(); 256];
        let mut heap_pairs: Vec<(i64, u32)>;
        let pairs: &mut [(i64, u32)] = if n <= 256 {
            for (i, slot) in stack_pairs[..n].iter_mut().enumerate() {
                // SAFETY: below `used` of a table without holes.
                match unsafe { &*self.value_at(i as u32) }
                    .as_opt()
                    .map(Value::kind)
                {
                    Some(Kind::Int(v)) => {
                        slot.write((*v, i as u32));
                    }
                    _ => return false,
                }
            }
            // SAFETY: all `n` slots were initialized above.
            unsafe { std::slice::from_raw_parts_mut(stack_pairs.as_mut_ptr().cast(), n) }
        } else {
            heap_pairs = Vec::with_capacity(n);
            for i in 0..n {
                // SAFETY: below `used` of a table without holes.
                match unsafe { &*self.value_at(i as u32) }
                    .as_opt()
                    .map(Value::kind)
                {
                    Some(Kind::Int(v)) => heap_pairs.push((*v, i as u32)),
                    _ => return false,
                }
            }
            &mut heap_pairs
        };
        // A total order (the position breaks ties), so the unstable sort
        // gives the stable result.
        if reverse {
            pairs.sort_unstable_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        } else {
            pairs.sort_unstable();
        }
        // A list becomes a hash first, as in `zend_hash_sort_ex`
        // (`zend_hash_packed_to_hash`).
        if self.is_packed() {
            self.packed_to_hash();
        }
        self.pos = 0;
        if pairs.iter().zip(0u32..).all(|(p, i)| p.1 == i) {
            return true;
        }
        let mut stack_idx = [std::mem::MaybeUninit::<u32>::uninit(); 256];
        let mut heap_idx: Vec<u32>;
        let idx: &mut [u32] = if n <= 256 {
            for (slot, p) in stack_idx[..n].iter_mut().zip(pairs.iter()) {
                slot.write(p.1);
            }
            // SAFETY: all `n` slots initialized above.
            unsafe { std::slice::from_raw_parts_mut(stack_idx.as_mut_ptr().cast(), n) }
        } else {
            heap_idx = pairs.iter().map(|p| p.1).collect();
            &mut heap_idx
        };
        self.permute_buckets(idx);
        true
    }

    /// `ksort()` / `krsort()` of a table of integer keys without holes: the
    /// buckets are ordered by key (keys are distinct, so the order is total).
    /// `false`, nothing changed, for any other table. A list becomes a hash
    /// first, as in `zend_hash_sort_ex`; buckets already in order are left
    /// where they are.
    pub fn sort_int_keys(&mut self, reverse: bool) -> bool {
        let n = self.used as usize;
        if n < 2 || self.used != self.count {
            return false;
        }
        // A string first key settles it before the buffer is set up: a
        // list's keys are integers; a hash with a string key is left to
        // the string-key or general sort.
        if !self.is_packed() && !matches!(self.elem(0), Some((k, _)) if k.is_int()) {
            return false;
        }
        let mut stack_pairs = [std::mem::MaybeUninit::<(i64, u32)>::uninit(); 256];
        let mut heap_pairs: Vec<(i64, u32)>;
        let pairs: &mut [(i64, u32)] = if n <= 256 {
            for (i, slot) in (0u32..).zip(stack_pairs[..n].iter_mut()) {
                match self.elem(i) {
                    Some((k, _)) if k.is_int() => {
                        slot.write((k.h() as i64, i));
                    }
                    _ => return false,
                }
            }
            // SAFETY: all `n` slots initialized above.
            unsafe { std::slice::from_raw_parts_mut(stack_pairs.as_mut_ptr().cast(), n) }
        } else {
            heap_pairs = Vec::with_capacity(n);
            for i in 0..n as u32 {
                match self.elem(i) {
                    Some((k, _)) if k.is_int() => heap_pairs.push((k.h() as i64, i)),
                    _ => return false,
                }
            }
            &mut heap_pairs
        };
        if reverse {
            pairs.sort_unstable_by(|a, b| b.0.cmp(&a.0));
        } else {
            pairs.sort_unstable();
        }
        if self.is_packed() {
            self.packed_to_hash();
        }
        self.pos = 0;
        if pairs.iter().zip(0u32..).all(|(p, i)| p.1 == i) {
            return true;
        }
        let mut stack_idx = [std::mem::MaybeUninit::<u32>::uninit(); 256];
        let mut heap_idx: Vec<u32>;
        let idx: &mut [u32] = if n <= 256 {
            for (slot, p) in stack_idx[..n].iter_mut().zip(pairs.iter()) {
                slot.write(p.1);
            }
            // SAFETY: all `n` slots initialized above.
            unsafe { std::slice::from_raw_parts_mut(stack_idx.as_mut_ptr().cast(), n) }
        } else {
            heap_idx = pairs.iter().map(|p| p.1).collect();
            &mut heap_idx
        };
        self.permute_buckets(idx);
        true
    }

    /// `ksort()` / `krsort()` (`SORT_REGULAR`) of a hash table whose keys are
    /// all guaranteed non-numeric strings (empty or first byte `> b'9'`, so
    /// PHP's regular comparison is pure bytewise lexicographical order).
    /// Returns `false` (leaving the table unchanged) for any other table.
    /// Sorts a hole-free table whose values are all strings using comparator
    /// `cmp`, preserving keys (`natsort()`, `natcasesort()`, `asort(..., SORT_STRING)`).
    /// Returns `false` (leaving `self` untouched) if any value is not a string
    /// or the table has holes / `< 2` elements.
    pub fn sort_strs_assoc_by(&mut self, cmp: impl Fn(&[u8], &[u8]) -> std::cmp::Ordering) -> bool {
        let n = self.used as usize;
        if n < 2 || self.used != self.count {
            return false;
        }
        if n <= 3 {
            // SAFETY: `0..n` are below `used` of a hole-free table.
            let b0 = match unsafe { &*self.value_at(0) }.as_opt().map(Value::kind) {
                Some(Kind::Str(s)) => s.as_bytes(),
                _ => return false,
            };
            let b1 = match unsafe { &*self.value_at(1) }.as_opt().map(Value::kind) {
                Some(Kind::Str(s)) => s.as_bytes(),
                _ => return false,
            };
            if n == 2 {
                let swap = cmp(b0, b1).is_gt();
                if self.is_packed() {
                    self.packed_to_hash();
                }
                self.pos = 0;
                if swap {
                    // SAFETY: hash table without holes, `used == 2`.
                    unsafe {
                        std::ptr::swap(self.bucket(0), self.bucket(1));
                        for h in 0..self.cap {
                            *self.head(h) = INVALID;
                        }
                        self.rechain();
                    }
                }
                return true;
            }
            let b2 = match unsafe { &*self.value_at(2) }.as_opt().map(Value::kind) {
                Some(Kind::Str(s)) => s.as_bytes(),
                _ => return false,
            };
            let mut a = [(b0, 0u32), (b1, 1u32), (b2, 2u32)];
            if cmp(a[0].0, a[1].0).is_gt() {
                a.swap(0, 1);
            }
            if cmp(a[1].0, a[2].0).is_gt() {
                a.swap(1, 2);
                if cmp(a[0].0, a[1].0).is_gt() {
                    a.swap(0, 1);
                }
            }
            let order = [a[0].1, a[1].1, a[2].1];
            if self.is_packed() {
                self.packed_to_hash();
            }
            self.pos = 0;
            if order == [0, 1, 2] {
                return true;
            }
            let mut idx = order;
            self.permute_buckets(&mut idx);
            return true;
        }
        // Check first value before setting up buffer.
        if !matches!(
            unsafe { &*self.value_at(0) }.as_opt().map(Value::kind),
            Some(Kind::Str(_))
        ) {
            return false;
        }
        let mut stack_pairs = [std::mem::MaybeUninit::<(*const u8, usize, u32)>::uninit(); 256];
        let mut heap_pairs: Vec<(*const u8, usize, u32)>;
        let pairs: &mut [(*const u8, usize, u32)] = if n <= 256 {
            for (i, slot) in (0u32..).zip(stack_pairs[..n].iter_mut()) {
                // SAFETY: below `used` of a hole-free table.
                let bytes = match unsafe { &*self.value_at(i) }.as_opt().map(Value::kind) {
                    Some(Kind::Str(s)) => s.as_bytes(),
                    _ => return false,
                };
                slot.write((bytes.as_ptr(), bytes.len(), i));
            }
            // SAFETY: all `n` slots initialized above.
            unsafe { std::slice::from_raw_parts_mut(stack_pairs.as_mut_ptr().cast(), n) }
        } else {
            heap_pairs = Vec::with_capacity(n);
            for i in 0..n as u32 {
                // SAFETY: below `used` of a hole-free table.
                let bytes = match unsafe { &*self.value_at(i) }.as_opt().map(Value::kind) {
                    Some(Kind::Str(s)) => s.as_bytes(),
                    _ => return false,
                };
                heap_pairs.push((bytes.as_ptr(), bytes.len(), i));
            }
            &mut heap_pairs
        };
        // SAFETY: `self` is not mutated until after sorting finishes, so all
        // inline and heap `ZStr` byte pointers stay valid during comparison.
        pairs.sort_unstable_by(|a, b| {
            let sa = unsafe { std::slice::from_raw_parts(a.0, a.1) };
            let sb = unsafe { std::slice::from_raw_parts(b.0, b.1) };
            cmp(sa, sb).then(a.2.cmp(&b.2))
        });
        let mut stack_idx = [std::mem::MaybeUninit::<u32>::uninit(); 256];
        let mut heap_idx: Vec<u32>;
        let idx: &mut [u32] = if n <= 256 {
            for (dst, &(_, _, pos)) in stack_idx[..n].iter_mut().zip(pairs.iter()) {
                dst.write(pos);
            }
            unsafe { std::slice::from_raw_parts_mut(stack_idx.as_mut_ptr().cast(), n) }
        } else {
            heap_idx = pairs.iter().map(|&(_, _, pos)| pos).collect();
            &mut heap_idx
        };
        if self.is_packed() {
            self.packed_to_hash();
        }
        self.permute_buckets(idx);
        self.pos = 0;
        true
    }

    /// Sorts a hole-free hash table whose keys are all string keys under pure
    /// byte-order comparison (`ksort`/`krsort` with `SORT_STRING`).
    pub fn sort_str_keys_lex(&mut self, reverse: bool) -> bool {
        self.sort_str_keys_inner(reverse, false)
    }

    pub fn sort_str_keys(&mut self, reverse: bool) -> bool {
        self.sort_str_keys_inner(reverse, true)
    }

    fn sort_str_keys_inner(&mut self, reverse: bool, reject_numeric: bool) -> bool {
        let n = self.used as usize;
        if n < 2 || self.is_packed() || self.used != self.count {
            return false;
        }
        // Fast path for 2-element associative arrays (no index buffer or sort).
        if n == 2 {
            // SAFETY: hash table without holes, `used == 2`.
            let (b0, b1) = (self.bucket(0), self.bucket(1));
            let (s0, s1) = unsafe {
                let (KeyRef::Str(s0), KeyRef::Str(s1)) = ((*b0).key.kind(), (*b1).key.kind())
                else {
                    return false;
                };
                (s0.as_bytes(), s1.as_bytes())
            };
            if reject_numeric
                && (s0.first().is_some_and(|&c| c <= b'9')
                    || s1.first().is_some_and(|&c| c <= b'9'))
            {
                return false;
            }
            let swap = if reverse { s0 < s1 } else { s0 > s1 };
            if swap {
                // SAFETY: `b0` and `b1` are distinct live buckets; swap moves
                // their raw bytes without dropping or duplicating handles, then
                // rechains all hash heads.
                unsafe {
                    std::ptr::swap(b0, b1);
                    for h in 0..self.cap {
                        *self.head(h) = INVALID;
                    }
                    self.rechain();
                }
            }
            self.pos = 0;
            return true;
        }
        let mut stack_pairs = [std::mem::MaybeUninit::<(*const u8, usize, u32)>::uninit(); 256];
        let mut heap_pairs: Vec<(*const u8, usize, u32)>;
        let pairs: &mut [(*const u8, usize, u32)] = if n <= 256 {
            for (i, slot) in (0u32..).zip(stack_pairs[..n].iter_mut()) {
                // SAFETY: hash table without holes, `i < used`.
                let bytes = unsafe {
                    let KeyRef::Str(s) = (*self.bucket(i)).key.kind() else {
                        return false;
                    };
                    s.as_bytes()
                };
                if reject_numeric && !bytes.first().is_none_or(|&c| c > b'9') {
                    return false;
                }
                slot.write((bytes.as_ptr(), bytes.len(), i));
            }
            // SAFETY: all `n` slots initialized above.
            unsafe { std::slice::from_raw_parts_mut(stack_pairs.as_mut_ptr().cast(), n) }
        } else {
            heap_pairs = Vec::with_capacity(n);
            for i in 0..n as u32 {
                // SAFETY: hash table without holes, `i < used`.
                let bytes = unsafe {
                    let KeyRef::Str(s) = (*self.bucket(i)).key.kind() else {
                        return false;
                    };
                    s.as_bytes()
                };
                if reject_numeric && !bytes.first().is_none_or(|&c| c > b'9') {
                    return false;
                }
                heap_pairs.push((bytes.as_ptr(), bytes.len(), i));
            }
            &mut heap_pairs
        };
        let cmp = |a: &(*const u8, usize, u32), b: &(*const u8, usize, u32)| {
            // SAFETY: all key `ZStr`s remain alive and immovable in `self`
            // until `permute_buckets` runs below.
            let sa = unsafe { std::slice::from_raw_parts(a.0, a.1) };
            let sb = unsafe { std::slice::from_raw_parts(b.0, b.1) };
            if reverse {
                sb.cmp(sa)
            } else {
                sa.cmp(sb)
            }
        };
        pairs.sort_unstable_by(cmp);
        self.pos = 0;
        if pairs.iter().zip(0u32..).all(|(p, i)| p.2 == i) {
            return true;
        }
        let mut stack_idx = [std::mem::MaybeUninit::<u32>::uninit(); 256];
        let mut heap_idx: Vec<u32>;
        let idx: &mut [u32] = if n <= 256 {
            for (slot, p) in stack_idx[..n].iter_mut().zip(pairs.iter()) {
                slot.write(p.2);
            }
            // SAFETY: all `n` slots initialized above.
            unsafe { std::slice::from_raw_parts_mut(stack_idx.as_mut_ptr().cast(), n) }
        } else {
            heap_idx = pairs.iter().map(|p| p.2).collect();
            &mut heap_idx
        };
        self.permute_buckets(idx);
        true
    }

    /// Moves the bucket at position `idx[i]` to position `i`, for every
    /// `i`, of a table without holes, and links the chains again.
    fn permute_buckets(&mut self, idx: &mut [u32]) {
        // Rotate each cycle of buckets through a temporary: key, hash
        // bits, chain link and value all move together.
        let mut pos = 0usize;
        while pos < idx.len() {
            if idx[pos] as usize == pos {
                pos += 1;
                continue;
            }
            // SAFETY: below the hole-free `used`; a bucket moves as the
            // bytes it is, never dropped or held twice: the read leaves
            // one hole at a time and every path out of the loop fills a
            // hole again.
            unsafe {
                let tmp = std::ptr::read(self.bucket(pos as u32));
                let mut cur = pos;
                loop {
                    let src = idx[cur] as usize;
                    // Mark the position done: the walk's own cycle must
                    // not be found again by the positions after it.
                    idx[cur] = cur as u32;
                    if src == pos {
                        break;
                    }
                    std::ptr::copy_nonoverlapping(
                        self.bucket(src as u32),
                        self.bucket(cur as u32),
                        1,
                    );
                    cur = src;
                }
                std::ptr::write(self.bucket(cur as u32), tmp);
            }
            pos += 1;
        }
        // The chains linked the old positions: empty the heads and link
        // every bucket at its new one.
        unsafe {
            for h in 0..self.cap {
                *self.head(h) = INVALID;
            }
            self.rechain();
        }
    }

    /// `zend_proptable_to_symtable`: integer-like string keys become
    /// integers (`(array) $object`).
    #[must_use]
    pub fn to_symtable(&self) -> HashTable {
        let mut t = HashTable::with_capacity_mixed(self.len());
        for (k, v) in self {
            match k.kind() {
                KeyRef::Str(s) => t.insert(ArrayKey::from_zstr(s), v.clone()),
                KeyRef::Int(i) => t.insert_int(*i, v.clone()),
            };
        }
        t
    }

    /// `zend_symtable_to_proptable`: integer keys become strings
    /// (`(object) $array`). A table whose keys are all strings is shared
    /// by C until a write separates it (`zend_array_dup`); here it is
    /// duplicated at once, the block in one copy. Either way a reference
    /// only the array holds is unwrapped, unless it holds the array itself,
    /// so a write to the object's property does not reach the array.
    #[must_use]
    pub fn to_proptable(&self) -> HashTable {
        if self.flags & PACKED == 0 && self.iter().all(|(k, _)| matches!(k.kind(), KeyRef::Str(_)))
        {
            return self.clone();
        }
        let mut t = HashTable::with_capacity_mixed(self.len());
        for (k, v) in self {
            let v = match v.kind() {
                Kind::Reference(r)
                    if r.refcount() == 1
                        && !matches!((*r.borrow()).kind(), Kind::Array(a) if std::ptr::eq(a.table(), self)) =>
                {
                    r.get()
                }
                _ => v.clone(),
            };
            match k.kind() {
                KeyRef::Int(i) => t.insert_str_raw(ZStr::from_long(*i), v),
                KeyRef::Str(s) => t.insert_str_raw(s.clone(), v),
            };
        }
        t
    }
}

/// `ZEND_HASH_FILL`: a list of the values of `it`, about `n` of them,
/// written through a pointer with the counters stored once at the end.
fn fill_packed(n: usize, it: impl Iterator<Item = Value>) -> HashTable {
    let mut t = HashTable::new();
    let mut it = it;
    if n == 0 {
        for v in it {
            let _ = t.push(v);
        }
        return t;
    }
    let cap = size_for(n);
    t.packed_resize(cap);
    let base = t.slots();
    let mut len = 0usize;
    while len < cap as usize {
        let Some(v) = it.next() else { break };
        // SAFETY: `len` is below `cap`. (Should `it` panic, the values
        // written so far are not dropped: they leak.)
        unsafe { base.add(len).write(v) };
        len += 1;
    }
    t.used = len as u32;
    t.count = len as u32;
    if len > 0 {
        t.next_free = len as i64;
    }
    for v in it {
        let _ = t.push(v);
    }
    t
}

/// A list of `n` copies of `v` (`array_fill(0, n, v)`): the 16 bytes stored
/// `n` times and the count of what they hold raised once by `n`, where
/// `ZVAL_COPY` per element did the test and the increment `n` times.
fn fill_repeated(n: usize, v: &Value) -> HashTable {
    let mut t = HashTable::new();
    if n == 0 {
        return t;
    }
    let cap = size_for(n);
    t.packed_resize(cap);
    let base = t.slots();
    // SAFETY: `n` is at most `cap`, which `packed_resize` made room for; the
    // copies are bitwise, and the one increment below pays for all of them
    // (`addref_raw_n`).
    unsafe {
        if !v.is_refcounted() {
            t.flags |= IMMUTABLE_LEAF;
        } else {
            addref_raw_n(std::ptr::from_ref(v).cast::<u8>(), n as u32);
        }
        for i in 0..n {
            base.add(i).cast::<Value>().write(std::ptr::read(v));
        }
    }
    t.used = n as u32;
    t.count = n as u32;
    t.next_free = n as i64;
    t
}

// -- positions, iterators and the ext/standard restructurings ----------------

/// `EG(ht_iterators)`: the positions of `foreach` by reference (and of
/// `array_walk`) over tables, by table address. An address is never read
/// through: a table that moved or was freed simply no longer matches.
#[derive(Clone, Copy)]
struct HtIter {
    /// The table's address; 0 for a free slot, [`POISONED`] once its table
    /// was destroyed.
    ht: usize,
    pos: u32,
    /// `next_copy`: a circular list of the copies made when the iterated
    /// table was separated (`zend_array_dup_ht_iterators`).
    next_copy: u32,
}

/// `HT_POISONED_PTR`.
const POISONED: usize = 1;

thread_local! {
    static ITERS: std::cell::RefCell<Vec<HtIter>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Runs `f` on the iterator table; `None` while it is borrowed or gone.
fn with_iters<R>(f: impl FnOnce(&mut Vec<HtIter>) -> R) -> Option<R> {
    ITERS
        .try_with(|t| t.try_borrow_mut().ok().map(|mut t| f(&mut t)))
        .ok()
        .flatten()
}

/// [`with_iters`], inlined into its caller.
#[inline(always)]
#[allow(clippy::inline_always)]
fn with_iters_here<R>(f: impl FnOnce(&mut Vec<HtIter>) -> R) -> Option<R> {
    ITERS
        .try_with(|t| t.try_borrow_mut().ok().map(|mut t| f(&mut t)))
        .ok()
        .flatten()
}

/// `zend_hash_iterators_remove`: the iterators of the destroyed table at
/// `ht` match nothing any more.
#[cold]
#[inline(never)]
fn iterators_remove(ht: usize) {
    with_iters(|t| {
        for it in t.iter_mut().filter(|it| it.ht == ht) {
            it.ht = POISONED;
        }
    });
}

/// `zend_hash_remove_iterator_copies`.
fn remove_iterator_copies(t: &mut [HtIter], idx: u32) {
    let mut next = t[idx as usize].next_copy;
    while next != idx {
        let cur = next;
        next = t[cur as usize].next_copy;
        t[cur as usize].next_copy = cur;
        t[cur as usize].ht = 0;
    }
    t[idx as usize].next_copy = idx;
}

/// `zend_hash_iterator_add` on the table at `ht`.
fn iterator_add_at(t: &mut Vec<HtIter>, ht: usize, pos: u32) -> u32 {
    let idx = if let Some(i) = t.iter().position(|it| it.ht == 0) {
        i
    } else {
        t.push(HtIter {
            ht: 0,
            pos: 0,
            next_copy: 0,
        });
        t.len() - 1
    };
    let idx = u32::try_from(idx).unwrap_or(u32::MAX);
    t[idx as usize] = HtIter {
        ht,
        pos,
        next_copy: idx,
    };
    idx
}

/// `zend_hash_iterator_del`: releases a `foreach`-by-reference position.
/// The count of the table it is registered with stays as it was when that
/// table is not at hand ([`HashTable::iterator_del`] lowers it).
pub fn iterator_del(id: IterId) {
    with_iters(|t| {
        if (id.0 as usize) < t.len() {
            t[id.0 as usize].ht = 0;
            if t[id.0 as usize].next_copy != id.0 {
                remove_iterator_copies(t, id.0);
            }
            while t.last().is_some_and(|it| it.ht == 0) {
                t.pop();
            }
        }
    });
}

impl HashTable {
    /// The table's identity for the iterator table.
    #[inline(always)]
    fn ident(&self) -> usize {
        std::ptr::from_ref(self) as usize
    }

    #[inline(always)]
    fn iters_count(&self) -> u32 {
        (self.flags & ITER_MASK) >> ITER_SHIFT
    }

    /// `HT_INC_ITERATORS_COUNT`, unless overflowed.
    fn iters_inc(&mut self) {
        let n = self.iters_count();
        if n != ITER_OVERFLOW {
            self.flags = (self.flags & !ITER_MASK) | ((n + 1) << ITER_SHIFT);
        }
    }

    /// `HT_DEC_ITERATORS_COUNT`, unless overflowed.
    fn iters_dec(&mut self) {
        let n = self.iters_count();
        if n != ITER_OVERFLOW && n != 0 {
            self.flags = (self.flags & !ITER_MASK) | ((n - 1) << ITER_SHIFT);
        }
    }

    /// `HT_HAS_ITERATORS`.
    #[inline]
    #[must_use]
    pub fn has_iterators(&self) -> bool {
        self.flags & ITER_MASK != 0
    }

    /// The contents of the table, which is left empty; iterators stay
    /// registered with it.
    fn take_contents(&mut self) -> HashTable {
        let iters = self.flags & ITER_MASK;
        self.flags &= !ITER_MASK;
        let t = std::mem::take(self);
        self.flags |= iters;
        t
    }

    /// Replaces the contents of the table by those of `t`, which are
    /// returned (to be dropped when the caller chooses); the iterators of
    /// `foreach` by reference registered with it stay (`*self = t` would
    /// drop them with the old contents).
    pub fn replace_contents(&mut self, t: HashTable) -> HashTable {
        let iters = self.flags & ITER_MASK;
        self.flags &= !ITER_MASK;
        let old = std::mem::replace(self, t);
        self.flags = (self.flags & !ITER_MASK) | iters;
        old
    }

    /// `zend_hash_iterator_add`: registers a position in this table
    /// (`foreach` by reference, `array_walk`).
    pub fn iterator_add(&mut self, pos: u32) -> IterId {
        self.iters_inc();
        let ht = self.ident();
        IterId(with_iters(|t| iterator_add_at(t, ht, pos)).unwrap_or(u32::MAX))
    }

    /// `zend_hash_iterator_pos`: the position of iterator `id` in this
    /// table. An iterator of another table (this one is a copy of it, or
    /// it was replaced) takes the position of the copy registered for this
    /// table, else this table's internal pointer.
    pub fn iterator_pos(&mut self, id: IterId) -> u32 {
        let ht = self.ident();
        let current = self.valid_pos(self.pos);
        let (pos, attached) = with_iters(|t| {
            let Some(it) = t.get(id.0 as usize).copied() else {
                return (current, false);
            };
            if it.ht == ht {
                return (it.pos, false);
            }
            // `zend_hash_iterator_find_copy_pos`.
            let mut next = it.next_copy;
            let mut found = None;
            while next != id.0 {
                let c = t[next as usize];
                if c.ht == ht {
                    found = Some(c.pos);
                    break;
                }
                next = c.next_copy;
            }
            remove_iterator_copies(t, id.0);
            let pos = found.unwrap_or(current);
            t[id.0 as usize].ht = ht;
            t[id.0 as usize].pos = pos;
            (pos, true)
        })
        .unwrap_or((current, false));
        if attached {
            self.iters_inc();
        }
        pos
    }

    /// The position of iterator `id` for a caller that reads
    /// `EG(ht_iterators)[idx].pos` itself instead of asking
    /// `zend_hash_iterator_pos()` (`spl_array_get_pos_ptr`): the
    /// iterator's own position, whichever table it was registered with.
    /// An iterator of another table (this one is a copy of it, or took
    /// its place) is attached to this one as [`Self::iterator_pos`]
    /// attaches it, with the position it has.
    pub fn iterator_pos_kept(&mut self, id: IterId) -> u32 {
        let ht = self.ident();
        let found = with_iters_here(|t| {
            let it = t.get(id.0 as usize).copied()?;
            if it.ht == ht {
                return Some((it.pos, false));
            }
            remove_iterator_copies(t, id.0);
            t[id.0 as usize].ht = ht;
            Some((it.pos, true))
        })
        .flatten();
        match found {
            Some((pos, attached)) => {
                if attached {
                    self.iters_inc();
                }
                pos
            }
            None => self.valid_pos(self.pos),
        }
    }

    /// Whether iterator `id` is attached to this table or has a copy
    /// registered for it (`iter->ht == ht`, else
    /// `zend_hash_iterator_find_copy_pos`): [`Self::iterator_pos`] then
    /// answers without php-src separating the array first.
    #[must_use]
    pub fn iterator_knows(&self, id: IterId) -> bool {
        let ht = self.ident();
        with_iters(|t| {
            let Some(it) = t.get(id.0 as usize) else {
                return false;
            };
            if it.ht == ht {
                return true;
            }
            let mut next = it.next_copy;
            while next != id.0 {
                let c = t[next as usize];
                if c.ht == ht {
                    return true;
                }
                next = c.next_copy;
            }
            false
        })
        .unwrap_or(false)
    }

    /// The position of iterator `id` when it is attached to this table;
    /// `None` where [`Self::iterator_pos`] would look for a copy's position
    /// or attach it.
    #[must_use]
    pub fn iterator_pos_here(&self, id: IterId) -> Option<u32> {
        let ht = self.ident();
        with_iters(|t| {
            t.get(id.0 as usize)
                .filter(|it| it.ht == ht)
                .map(|it| it.pos)
        })
        .flatten()
    }

    /// Sets the position of iterator `id` (`EG(ht_iterators)[idx].pos`).
    pub fn iterator_set_pos(&mut self, id: IterId, pos: u32) {
        with_iters(|t| {
            if let Some(it) = t.get_mut(id.0 as usize) {
                it.pos = pos;
            }
        });
    }

    /// `zend_hash_iterator_del` of an iterator of this table.
    pub fn iterator_del(&mut self, id: IterId) {
        let ht = self.ident();
        let mine =
            with_iters(|t| t.get(id.0 as usize).is_some_and(|it| it.ht == ht)).unwrap_or(false);
        if mine {
            self.iters_dec();
        }
        iterator_del(id);
    }

    /// `zend_hash_iterators_lower_pos`: the lowest iterator position at or
    /// after `start`, or the number of stored elements.
    #[must_use]
    pub fn iterators_lower_pos(&self, start: u32) -> u32 {
        self.iters_lower(start, self.used)
    }

    /// [`iterators_lower_pos`](Self::iterators_lower_pos) with `used` as
    /// the table's number of stored elements.
    fn iters_lower(&self, start: u32, used: u32) -> u32 {
        let ht = self.ident();
        with_iters(|t| {
            t.iter()
                .filter(|it| it.ht == ht && it.pos >= start)
                .map(|it| it.pos)
                .fold(used, u32::min)
        })
        .unwrap_or(used)
    }

    /// `zend_hash_iterators_update`: iterators at `from` move to `to`.
    pub fn iterators_update(&self, from: u32, to: u32) {
        if !self.has_iterators() {
            return;
        }
        let ht = self.ident();
        with_iters(|t| {
            for it in t.iter_mut().filter(|it| it.ht == ht && it.pos == from) {
                it.pos = to;
            }
        });
    }

    /// `zend_hash_iterators_advance`: every iterator moves `step` on.
    pub fn iterators_advance(&self, step: u32) {
        if !self.has_iterators() {
            return;
        }
        let ht = self.ident();
        with_iters(|t| {
            for it in t.iter_mut().filter(|it| it.ht == ht) {
                it.pos = it.pos.wrapping_add(step);
            }
        });
    }

    /// `zend_hash_iterators_clamp_max`.
    #[inline]
    fn iterators_clamp_max(&self) {
        if self.has_iterators() {
            let (ht, max) = (self.ident(), self.used);
            with_iters(|t| {
                for it in t.iter_mut().filter(|it| it.ht == ht) {
                    it.pos = it.pos.min(max);
                }
            });
        }
    }

    /// `zend_array_dup_ht_iterators`: the copy `target` of this table gets
    /// a copy of each of its iterators, at the same element. `squeezed`
    /// says the copy left the holes out.
    fn dup_iterators(&self, target: &mut HashTable, squeezed: bool) {
        let (src, dst) = (self.ident(), target.ident());
        let live_before = |p: u32| -> u32 {
            if !squeezed {
                return p;
            }
            (0..p.min(self.used))
                .filter(|&i| self.elem(i).is_some())
                .count() as u32
        };
        let added = with_iters(|t| {
            let mut added = 0;
            for i in 0..t.len() {
                if t[i].ht != src {
                    continue;
                }
                let pos = live_before(t[i].pos);
                let c = iterator_add_at(t, dst, pos);
                t[c as usize].next_copy = t[i].next_copy;
                t[i].next_copy = c;
                added += 1;
            }
            added
        })
        .unwrap_or(0);
        for _ in 0..added {
            target.iters_inc();
        }
    }

    /// `nNumUsed`: elements stored, holes included; the end of the
    /// positions.
    #[inline(always)]
    #[must_use]
    pub fn used(&self) -> u32 {
        self.used
    }

    /// An empty list with room for `n` elements, allocated now.
    #[must_use]
    pub fn with_capacity_packed(n: usize) -> HashTable {
        let mut t = HashTable::new();
        if n > 0 {
            t.packed_resize(size_for(n));
        }
        t
    }

    /// `nTableSize`: elements there is room for (0 before the first).
    #[inline]
    #[must_use]
    pub fn table_size(&self) -> u32 {
        self.cap
    }

    /// `HT_IS_WITHOUT_HOLES`.
    #[inline(always)]
    #[must_use]
    pub fn is_without_holes(&self) -> bool {
        self.used == self.count
    }

    /// The element at position `pos`, if there is one and it is not a hole.
    #[inline]
    #[must_use]
    pub fn at(&self, pos: u32) -> Option<(&ArrayKey, &Value)> {
        if pos < self.used {
            self.elem(pos)
        } else {
            None
        }
    }

    /// The value at position `pos`, writable.
    #[inline]
    #[must_use]
    pub fn at_mut(&mut self, pos: u32) -> Option<&mut Slot> {
        if pos < self.used {
            // SAFETY: below `used`; the borrow of `self` covers the value.
            unsafe { (*self.value_at(pos)).as_opt_mut().map(Slot::from_mut) }
        } else {
            None
        }
    }

    /// Direct strict (`===`) search for an integer needle over raw packed or
    /// hash storage without iterator dispatch (`in_array($int, $arr, true)`).
    #[inline]
    pub fn contains_int_strict(&self, n: i64) -> Option<bool> {
        let used = self.used as usize;
        if used == 0 {
            return Some(false);
        }
        let stride: usize = if self.flags & PACKED != 0 { 16 } else { 32 };
        let mut p = self.data.as_ptr();
        // SAFETY: `used <= cap`; each slot at `p` is an initialised `Value`
        // (16 bytes, or `Bucket.val` at offset 0 of a 32-byte `Bucket`).
        unsafe {
            let end = p.add(used * stride);
            while p != end {
                let ty = *p.add(crate::value::TYPE_OFFSET);
                if ty == ty::LONG {
                    if p.cast::<i64>().read() == n {
                        return Some(true);
                    }
                } else if unexpected(ty == ty::REFERENCE) {
                    let r = &*p.cast::<crate::PhpRef>();
                    if r.try_borrow()?.as_int() == Some(n) {
                        return Some(true);
                    }
                }
                p = p.add(stride);
            }
        }
        Some(false)
    }

    /// Direct strict (`===`) search for a string needle over raw packed or
    /// hash storage without iterator dispatch (`in_array($str, $arr, true)`).
    #[inline]
    pub fn contains_str_strict(&self, needle: &ZStr) -> Option<bool> {
        let used = self.used as usize;
        if used == 0 {
            return Some(false);
        }
        if self.flags & PACKED != 0 {
            self.contains_str_strict_stride::<16>(needle, used)
        } else {
            self.contains_str_strict_stride::<32>(needle, used)
        }
    }

    #[cold]
    #[inline(never)]
    unsafe fn contains_str_strict_ref(p: *const u8, needle: &ZStr) -> Option<bool> {
        // SAFETY: `p` points to a live `ty::REFERENCE` `Value`.
        let r = unsafe { &*p.cast::<crate::PhpRef>() };
        Some(r.try_borrow()?.as_str().is_some_and(|s| s == needle))
    }

    #[inline(always)]
    fn contains_str_strict_stride<const STRIDE: usize>(
        &self,
        needle: &ZStr,
        used: usize,
    ) -> Option<bool> {
        let mut p = self.data.as_ptr();
        let is_leaf = self.flags & IMMUTABLE_LEAF != 0;
        // SAFETY: `used <= cap`; each slot at `p` is an initialised `Value`.
        unsafe {
            let end = p.add(used * STRIDE);
            if needle.is_inline() {
                let (bits, same) = needle.identity();
                if is_leaf {
                    while p != end {
                        let ty = *p.add(crate::value::TYPE_OFFSET);
                        if ty == ty::STRING {
                            let word = p.cast::<usize>().read();
                            if (word ^ bits) & same == 0 {
                                return Some(true);
                            }
                        }
                        p = p.add(STRIDE);
                    }
                } else {
                    while p != end {
                        let ty = *p.add(crate::value::TYPE_OFFSET);
                        if ty == ty::STRING {
                            let word = p.cast::<usize>().read();
                            if (word ^ bits) & same == 0 {
                                return Some(true);
                            }
                        } else if unexpected(ty == ty::REFERENCE)
                            && Self::contains_str_strict_ref(p, needle)?
                        {
                            return Some(true);
                        }
                        p = p.add(STRIDE);
                    }
                }
            } else {
                let bits = needle.bits();
                let n_bytes = needle.as_bytes();
                let n_len = n_bytes.len();
                let (n_w0, n_w1) = needle.heap_head_words();
                if crate::string::INLINE_SHORT && n_len <= 8 {
                    while p != end {
                        let ty = *p.add(crate::value::TYPE_OFFSET);
                        if ty == ty::STRING {
                            let word = p.cast::<usize>().read();
                            if ZStr::eq_heap_word_fast_le8(word, bits, n_len, n_w0) {
                                return Some(true);
                            }
                        } else if !is_leaf
                            && unexpected(ty == ty::REFERENCE)
                            && Self::contains_str_strict_ref(p, needle)?
                        {
                            return Some(true);
                        }
                        p = p.add(STRIDE);
                    }
                } else if crate::string::INLINE_SHORT && n_len <= 16 {
                    while p != end {
                        let ty = *p.add(crate::value::TYPE_OFFSET);
                        if ty == ty::STRING {
                            let word = p.cast::<usize>().read();
                            if ZStr::eq_heap_word_fast_le16(word, bits, n_len, n_w0, n_w1) {
                                return Some(true);
                            }
                        } else if !is_leaf
                            && unexpected(ty == ty::REFERENCE)
                            && Self::contains_str_strict_ref(p, needle)?
                        {
                            return Some(true);
                        }
                        p = p.add(STRIDE);
                    }
                } else {
                    let n_ptr = n_bytes.as_ptr();
                    while p != end {
                        let ty = *p.add(crate::value::TYPE_OFFSET);
                        if ty == ty::STRING {
                            let word = p.cast::<usize>().read();
                            if ZStr::eq_heap_word_fast(word, bits, n_ptr, n_len, n_w0, n_w1) {
                                return Some(true);
                            }
                        } else if !is_leaf
                            && unexpected(ty == ty::REFERENCE)
                            && Self::contains_str_strict_ref(p, needle)?
                        {
                            return Some(true);
                        }
                        p = p.add(STRIDE);
                    }
                }
            }
        }
        Some(false)
    }

    /// Key at raw element pointer `p` given base pointer `base` and element stride.
    ///
    /// # Safety
    /// `p` must point to a live slot (`STRIDE == 16`) or live `Bucket` (`STRIDE == 32`)
    /// inside `self`'s data buffer starting at `base`.
    #[inline(always)]
    unsafe fn key_at_ptr<const STRIDE: usize>(base: *const u8, p: *const u8) -> Value {
        if STRIDE == 16 {
            #[allow(clippy::cast_possible_wrap)]
            Value::Int(((p as usize - base as usize) / 16) as i64)
        } else {
            // SAFETY: `STRIDE == 32` implies `Bucket` storage.
            unsafe { (*p.cast::<Bucket>()).key.to_value() }
        }
    }

    /// Direct strict (`===`) key search for an integer needle over raw packed
    /// or hash storage (`array_search($int, $arr, true)`).
    /// Returns `Some(Some(key))` if found, `Some(None)` if not found, or `None`
    /// if a reference could not be borrowed.
    #[inline]
    pub fn find_int_strict(&self, n: i64) -> Option<Option<Value>> {
        let used = self.used as usize;
        if used == 0 {
            return Some(None);
        }
        if self.flags & PACKED != 0 {
            self.find_int_strict_stride::<16, false>(n, used)
        } else {
            self.find_int_strict_stride::<32, false>(n, used)
        }
    }

    /// [`HashTable::find_int_strict`] for a loose (`==`) search of an
    /// integer needle in an array of integers (`array_search($int, $arr)`):
    /// `None` as soon as an element is anything but an integer (or a hole),
    /// whose loose comparison has rules of its own (the caller compares
    /// generically then).
    #[inline]
    pub fn find_int_in_ints(&self, n: i64) -> Option<Option<Value>> {
        let used = self.used as usize;
        if used == 0 {
            return Some(None);
        }
        if self.flags & PACKED != 0 {
            self.find_int_strict_stride::<16, true>(n, used)
        } else {
            self.find_int_strict_stride::<32, true>(n, used)
        }
    }

    #[inline(always)]
    fn find_int_strict_stride<const STRIDE: usize, const INTS_ONLY: bool>(
        &self,
        n: i64,
        used: usize,
    ) -> Option<Option<Value>> {
        let base = self.data.as_ptr();
        let mut p = base;
        // SAFETY: `used <= cap`; each slot at `p` is an initialised `Value`
        // (16 bytes, or `Bucket.val` at offset 0 of a 32-byte `Bucket`).
        unsafe {
            let end = p.add(used * STRIDE);
            while p != end {
                let ty = *p.add(crate::value::TYPE_OFFSET);
                if ty == ty::LONG {
                    if p.cast::<i64>().read() == n {
                        return Some(Some(Self::key_at_ptr::<STRIDE>(base, p)));
                    }
                } else if INTS_ONLY && ty != ty::UNDEF {
                    return None;
                } else if unexpected(ty == ty::REFERENCE) {
                    let r = &*p.cast::<crate::PhpRef>();
                    if r.try_borrow()?.as_int() == Some(n) {
                        return Some(Some(Self::key_at_ptr::<STRIDE>(base, p)));
                    }
                }
                p = p.add(STRIDE);
            }
        }
        Some(None)
    }

    /// Direct strict (`===`) key search for a string needle over raw packed or
    /// hash storage (`array_search($str, $arr, true)`).
    #[inline]
    pub fn find_str_strict(&self, needle: &ZStr) -> Option<Option<Value>> {
        let used = self.used as usize;
        if used == 0 {
            return Some(None);
        }
        if self.flags & PACKED != 0 {
            self.find_str_strict_stride::<16>(needle, used)
        } else {
            self.find_str_strict_stride::<32>(needle, used)
        }
    }

    #[inline(always)]
    fn find_str_strict_stride<const STRIDE: usize>(
        &self,
        needle: &ZStr,
        used: usize,
    ) -> Option<Option<Value>> {
        let base = self.data.as_ptr();
        let mut p = base;
        // SAFETY: `used <= cap`; each slot at `p` is an initialised `Value`.
        unsafe {
            let end = p.add(used * STRIDE);
            if needle.is_inline() {
                let (bits, same) = needle.identity();
                while p != end {
                    let ty = *p.add(crate::value::TYPE_OFFSET);
                    if ty == ty::STRING {
                        let word = p.cast::<usize>().read();
                        if (word ^ bits) & same == 0 {
                            return Some(Some(Self::key_at_ptr::<STRIDE>(base, p)));
                        }
                    } else if unexpected(ty == ty::REFERENCE) {
                        let r = &*p.cast::<crate::PhpRef>();
                        if r.try_borrow()?.as_str().is_some_and(|s| s == needle) {
                            return Some(Some(Self::key_at_ptr::<STRIDE>(base, p)));
                        }
                    }
                    p = p.add(STRIDE);
                }
            } else {
                let bits = needle.bits();
                let n_bytes = needle.as_bytes();
                let n_ptr = n_bytes.as_ptr();
                let n_len = n_bytes.len();
                let (n_w0, n_w1) = needle.heap_head_words();
                while p != end {
                    let ty = *p.add(crate::value::TYPE_OFFSET);
                    if ty == ty::STRING {
                        let word = p.cast::<usize>().read();
                        if ZStr::eq_heap_word_fast(word, bits, n_ptr, n_len, n_w0, n_w1) {
                            return Some(Some(Self::key_at_ptr::<STRIDE>(base, p)));
                        }
                    } else if unexpected(ty == ty::REFERENCE) {
                        let r = &*p.cast::<crate::PhpRef>();
                        if r.try_borrow()?.as_str().is_some_and(|s| s == needle) {
                            return Some(Some(Self::key_at_ptr::<STRIDE>(base, p)));
                        }
                    }
                    p = p.add(STRIDE);
                }
            }
        }
        Some(None)
    }

    /// Marks a newly-built table whose elements and keys are all non-refcounted
    /// as `IMMUTABLE_LEAF`, skipping element release loops on drop.
    #[inline(always)]
    pub fn mark_immutable_leaf(&mut self) {
        self.flags |= IMMUTABLE_LEAF;
    }

    /// Builds a 1-element packed array `[1 => val]` directly (e.g. single-code
    /// `unpack()`), using packed storage (136 bytes instead of a 288-byte hash
    /// table) and setting `IMMUTABLE_LEAF` when `val` is non-refcounted.
    #[inline]
    #[must_use]
    pub fn single_int_one(val: Value) -> ZArray {
        let mut t = HashTable::new();
        t.packed_resize(MIN_SIZE);
        let is_leaf = !val.is_refcounted();
        // SAFETY: `MIN_SIZE >= 2`; slots 0 and 1 are inside the packed block.
        unsafe {
            let slots = t.slots();
            slots.write(Value::UNDEF);
            slots.add(1).write(val);
        }
        if is_leaf {
            t.flags |= IMMUTABLE_LEAF;
        }
        t.used = 2;
        t.count = 1;
        t.next_free = 2;
        ZArray::boxed(t)
    }

    /// Builds a 2-element packed array `[v0, v1]` directly (e.g. `hrtime(false)`),
    /// setting `IMMUTABLE_LEAF` when both values are non-refcounted.
    #[inline]
    #[must_use]
    pub fn pair_packed(v0: Value, v1: Value) -> ZArray {
        let mut t = HashTable::new();
        t.packed_resize(MIN_SIZE);
        let is_leaf = !v0.is_refcounted() && !v1.is_refcounted();
        // SAFETY: `MIN_SIZE >= 2`; slots 0 and 1 are inside the packed block.
        unsafe {
            let slots = t.slots();
            slots.write(v0);
            slots.add(1).write(v1);
        }
        if is_leaf {
            t.flags |= IMMUTABLE_LEAF;
        }
        t.used = 2;
        t.count = 2;
        t.next_free = 2;
        ZArray::boxed(t)
    }

    /// Direct `array_keys($array)` without a filter value: writes all live
    /// keys straight into a pre-sized packed `ZArray` without constructing
    /// an iterator or intermediate `ArrayKey` values.
    #[must_use]
    pub fn keys_to_packed(&self) -> ZArray {
        let count = self.count as usize;
        if count == 0 {
            return ZArray::new();
        }
        let mut t = HashTable::packed_with_room(count);
        let mut all_leaf = true;
        // SAFETY: `t` has packed room for `count` elements; `self.used <= self.cap`.
        unsafe {
            #[inline(always)]
            unsafe fn write_raw_zval(dst: *mut Value, payload: u64, type_info: u32) {
                let words = dst.cast::<u64>();
                unsafe {
                    words.write(payload);
                    words.add(1).write(u64::from(type_info));
                }
            }

            let mut dst = t.slots();
            if self.flags & PACKED != 0 {
                if self.used == self.count {
                    for i in 0..count {
                        write_raw_zval(dst.add(i), i as u64, u32::from(ty::LONG));
                    }
                } else {
                    let src = self.slots();
                    for i in 0..self.used {
                        if !(*src.add(i as usize)).is_undef() {
                            write_raw_zval(dst, u64::from(i), u32::from(ty::LONG));
                            dst = dst.add(1);
                        }
                    }
                }
            } else {
                let mut b = self.bucket(0);
                let end = self.bucket(self.used);
                let no_holes = self.used == self.count;
                if self.flags & STATIC_KEYS != 0 {
                    // Every string key is non-counted (static/interned/inline):
                    // zero refcount updates, and the output array is an `IMMUTABLE_LEAF`.
                    if no_holes {
                        while b != end {
                            let kword = *b_key(b);
                            if kword == 0 {
                                write_raw_zval(dst, *b_h(b), u32::from(ty::LONG));
                            } else {
                                write_raw_zval(dst, kword as u64, u32::from(ty::STRING));
                            }
                            b = b.add(1);
                            dst = dst.add(1);
                        }
                    } else {
                        while b != end {
                            if !(*b).val.is_undef() {
                                let kword = *b_key(b);
                                if kword == 0 {
                                    write_raw_zval(dst, *b_h(b), u32::from(ty::LONG));
                                } else {
                                    write_raw_zval(dst, kword as u64, u32::from(ty::STRING));
                                }
                                dst = dst.add(1);
                            }
                            b = b.add(1);
                        }
                    }
                } else if no_holes {
                    while b != end {
                        let kword = *b_key(b);
                        if kword == 0 {
                            write_raw_zval(dst, *b_h(b), u32::from(ty::LONG));
                        } else if (kword & 3) == 0 {
                            let rc = kword as *mut u32;
                            *rc = (*rc).wrapping_add(1);
                            write_raw_zval(dst, kword as u64, crate::value::IS_STRING_EX);
                            all_leaf = false;
                        } else {
                            write_raw_zval(dst, kword as u64, u32::from(ty::STRING));
                        }
                        b = b.add(1);
                        dst = dst.add(1);
                    }
                } else {
                    while b != end {
                        if !(*b).val.is_undef() {
                            let kword = *b_key(b);
                            if kword == 0 {
                                write_raw_zval(dst, *b_h(b), u32::from(ty::LONG));
                            } else if (kword & 3) == 0 {
                                let rc = kword as *mut u32;
                                *rc = (*rc).wrapping_add(1);
                                write_raw_zval(dst, kword as u64, crate::value::IS_STRING_EX);
                                all_leaf = false;
                            } else {
                                write_raw_zval(dst, kword as u64, u32::from(ty::STRING));
                            }
                            dst = dst.add(1);
                        }
                        b = b.add(1);
                    }
                }
            }
        }
        t.used = self.count;
        t.count = self.count;
        t.next_free = i64::from(self.count);
        if all_leaf {
            t.flags |= IMMUTABLE_LEAF;
        }
        ZArray::from_table(t)
    }

    /// Direct `array_merge` first-table copy: copies every live element of
    /// `src` into an empty `self`, renumbering integer keys and appending
    /// string keys with their stored hashes (`_zend_hash_append`) without
    /// iterator or `ArrayKey` overhead.
    pub fn merge_first(&mut self, src: &HashTable) {
        // SAFETY: `src.used <= src.cap`.
        unsafe {
            let done = self.append_string_keys(src);
            if src.flags & PACKED != 0 {
                let slots = src.slots();
                for i in 0..src.used {
                    let vp = slots.add(i as usize);
                    if !(*vp).is_undef() {
                        let _ = self.push(dup_merge_val(vp));
                    }
                }
            } else {
                for i in done..src.used {
                    let b = src.bucket(i);
                    let vp = ptr::from_ref(&(*b).val);
                    if (*vp).is_undef() {
                        continue;
                    }
                    let val = dup_merge_val(vp);
                    if *b_key(b) != 0 {
                        let s = &*b_key(b).cast::<ZStr>();
                        let h = *b_h(b);
                        if self.flags & PACKED != 0 {
                            self.packed_to_hash();
                        }
                        self.append_str_ref(s, h, val);
                    } else {
                        let _ = self.push(val);
                    }
                }
            }
        }
    }

    /// [`Self::merge_first`] up to the first integer key, into an empty
    /// hash made for `src`: the buckets written one after the other
    /// (`_zend_hash_append`), the counts once. The number of places of
    /// `src` it saw to: none for anything else.
    ///
    /// # Safety
    /// `src.used <= src.cap`, and the two tables are not the same.
    #[inline]
    unsafe fn append_string_keys(&mut self, src: &HashTable) -> u32 {
        if (self.flags | src.flags) & PACKED != 0 || self.used != 0 {
            return 0;
        }
        if self.cap == 0 {
            self.hash_grow();
        }
        let n = src.used;
        if n > self.cap {
            return 0;
        }
        // SAFETY: the buckets below `src.used` are initialised, there is
        // room for as many here, and what is written is counted at the end
        // (nothing in between can panic or drop).
        unsafe {
            let mut seen = n;
            let mut used = 0;
            let mut counted_key = false;
            for i in 0..n {
                let from = src.bucket(i);
                let vp = ptr::from_ref(&(*from).val);
                if (*vp).is_undef() {
                    continue;
                }
                let (key, h) = (*b_key(from), *b_h(from));
                if key == 0 {
                    seen = i;
                    break;
                }
                if key & 3 == 0 {
                    // (A counted string: its block starts with the count.)
                    let rc = key as *mut u32;
                    *rc = (*rc).wrapping_add(1);
                    counted_key = true;
                }
                let to = self.bucket(used);
                ptr::write(&raw mut (*to).val, dup_merge_val(vp));
                let head = self.head(h as u32);
                *b_next(to) = *head;
                *b_h(to) = h;
                *b_key(to) = key;
                *head = used;
                used += 1;
            }
            self.used = used;
            self.count = used;
            if counted_key {
                self.flags &= !STATIC_KEYS;
            }
            seen
        }
    }

    /// Direct `php_array_merge`: appends `src` into `self`, overwriting
    /// existing string keys in place (without cloning/dropping the key string)
    /// and renumbering integer keys.
    pub fn merge_next(&mut self, src: &HashTable) -> Result<(), NextIndexOccupied> {
        // SAFETY: `src.used <= src.cap`.
        unsafe {
            if src.flags & PACKED != 0 {
                let slots = src.slots();
                for i in 0..src.used {
                    let vp = slots.add(i as usize);
                    if !(*vp).is_undef() {
                        self.push(dup_merge_val(vp))?;
                    }
                }
            } else {
                for i in 0..src.used {
                    let b = src.bucket(i);
                    let vp = ptr::from_ref(&(*b).val);
                    if (*vp).is_undef() {
                        continue;
                    }
                    let val = dup_merge_val(vp);
                    if *b_key(b) != 0 {
                        let s = &*b_key(b).cast::<ZStr>();
                        let h = *b_h(b);
                        if self.flags & PACKED != 0 {
                            self.packed_to_hash();
                            self.append_str_ref(s, h, val);
                        } else {
                            let found = self.find_str(s, h);
                            if !found.is_null() {
                                drop((*found).val.replace(val));
                            } else {
                                self.append_str_ref(s, h, val);
                            }
                        }
                    } else {
                        self.push(val)?;
                    }
                }
            }
        }
        Ok(())
    }

    /// `ZEND_FE_FETCH_R` direct iteration step: advances `*pos` over holes,
    /// returning a pointer to the element's `Value` and (only when `want_key`)
    /// the key as a `Value` without constructing an intermediate `ArrayKey`.
    #[inline(always)]
    #[allow(clippy::inline_always)]
    pub fn fe_fetch_r(
        &self,
        pos: &mut u32,
        want_key: bool,
    ) -> Option<(*const Value, Option<Value>)> {
        let used = self.used;
        let mut p = *pos;
        if self.flags & PACKED != 0 {
            let slots = self.slots();
            while p < used {
                // SAFETY: `p < used <= cap`.
                let v = unsafe { slots.add(p as usize) };
                if unsafe { !(*v).is_undef() } {
                    *pos = p + 1;
                    let key = if want_key {
                        Some(Value::Int(i64::from(p)))
                    } else {
                        None
                    };
                    return Some((v.cast_const(), key));
                }
                p += 1;
            }
            return None;
        }
        let buckets = self.bucket(0);
        while p < used {
            // SAFETY: `p < used <= cap`.
            let b = unsafe { buckets.add(p as usize) };
            if unsafe { !(*b).val.is_undef() } {
                *pos = p + 1;
                let key = if want_key {
                    // SAFETY: live bucket; `key == 0` means integer key in `h`,
                    // non-zero is a `ZStr` handle.
                    let k = unsafe {
                        let kw = *b_key(b);
                        if kw == 0 {
                            Value::Int(*b_h(b) as i64)
                        } else {
                            Value::Str((*b_key(b).cast::<ZStr>()).clone())
                        }
                    };
                    Some(k)
                } else {
                    None
                };
                // SAFETY: live bucket's value slot.
                return Some((unsafe { ptr::from_ref(&(*b).val) }, key));
            }
            p += 1;
        }
        None
    }

    /// Direct `ZEND_FE_FETCH_R` step writing the key (when `WANT_KEY`) straight
    /// into `key_out` without constructing an intermediate `Option<Value>`.
    ///
    /// # Safety
    /// When `WANT_KEY` is `true`, `key_out` must be valid for writing a `Value`.
    #[inline(always)]
    pub unsafe fn fe_fetch_r_into<const WANT_KEY: bool>(
        &self,
        pos: &mut u32,
        key_out: *mut Value,
    ) -> Option<*const Value> {
        let used = self.used;
        let mut p = *pos;
        if self.flags & PACKED != 0 {
            let slots = self.slots();
            while p < used {
                // SAFETY: `p < used <= cap`.
                let v = unsafe { slots.add(p as usize) };
                if unsafe { !(*v).is_undef() } {
                    *pos = p + 1;
                    if WANT_KEY {
                        // SAFETY: caller guarantees `key_out` is writable.
                        unsafe {
                            key_out.cast::<i64>().write(i64::from(p));
                            key_out
                                .cast::<u8>()
                                .add(crate::value::TYPE_OFFSET)
                                .cast::<u32>()
                                .write(u32::from(ty::LONG));
                        }
                    }
                    return Some(v.cast_const());
                }
                p += 1;
            }
            return None;
        }
        let buckets = self.bucket(0);
        while p < used {
            // SAFETY: `p < used <= cap`.
            let b = unsafe { buckets.add(p as usize) };
            if unsafe { !(*b).val.is_undef() } {
                *pos = p + 1;
                if WANT_KEY {
                    // SAFETY: live bucket; `key == 0` means integer key in `h`,
                    // non-zero is a `ZStr` handle.
                    unsafe {
                        let kw = *b_key(b);
                        if kw == 0 {
                            key_out.cast::<i64>().write(*b_h(b) as i64);
                            key_out
                                .cast::<u8>()
                                .add(crate::value::TYPE_OFFSET)
                                .cast::<u32>()
                                .write(u32::from(ty::LONG));
                        } else {
                            let ti = if (kw & 3) == 0 {
                                let rc = kw as *mut u32;
                                *rc = (*rc).wrapping_add(1);
                                u32::from(ty::STRING)
                                    | (u32::from(crate::value::IS_TYPE_REFCOUNTED) << 8)
                            } else {
                                u32::from(ty::STRING)
                            };
                            key_out.cast::<usize>().write(kw);
                            key_out
                                .cast::<u8>()
                                .add(crate::value::TYPE_OFFSET)
                                .cast::<u32>()
                                .write(ti);
                        }
                    }
                }
                // SAFETY: live bucket's value slot.
                return Some(unsafe { ptr::from_ref(&(*b).val) });
            }
            p += 1;
        }
        None
    }

    /// The value at position `pos` and, for a table that is no list, its
    /// key (a list's key is the position). In line everywhere: a bounds
    /// test and one load per branch, which as a call cost each `foreach`
    /// step over a hash ~19 instructions.
    #[inline(always)]
    #[allow(clippy::inline_always)]
    #[must_use]
    pub fn entry_at(&self, pos: u32) -> Option<(&Value, Option<&ArrayKey>)> {
        if pos >= self.used {
            return None;
        }
        // SAFETY: below `used`; a list's key is never looked up.
        unsafe {
            if self.is_packed() {
                (*self.slots().add(pos as usize))
                    .as_opt()
                    .map(|v| (v, None))
            } else {
                let b = &*self.bucket(pos);
                b.val.as_opt().map(|v| (v, Some(&b.key)))
            }
        }
    }

    /// The key at position `pos`.
    #[inline]
    #[must_use]
    pub fn key_at(&self, pos: u32) -> Option<ArrayKey> {
        self.at(pos).map(|(k, _)| k.clone())
    }

    /// `zend_hash_move_forward_ex`: the position after the element at or
    /// after `pos`; `pos` itself at the end.
    #[must_use]
    pub fn pos_forward(&self, pos: u32) -> u32 {
        let i = self.valid_pos(pos);
        if i < self.used {
            self.valid_pos(i + 1)
        } else {
            pos
        }
    }

    /// `zend_hash_move_backwards_ex`: the element before the one at `pos`;
    /// the end when there is none.
    #[must_use]
    pub fn pos_backward(&self, pos: u32) -> u32 {
        let mut i = pos;
        if i < self.used {
            while i > 0 {
                i -= 1;
                if self.elem(i).is_some() {
                    return i;
                }
            }
            return self.used;
        }
        pos
    }

    /// `zend_hash_lookup` / `zend_hash_index_lookup`: the element with key
    /// `key`, added as `null` when there is none.
    #[inline]
    pub fn lookup(&mut self, key: impl Into<ArrayKey>) -> &mut Slot {
        self.lookup_ex(key).0
    }

    /// `zend_hash_index_lookup`: the element with integer key `k`, added as
    /// `null` when there is none, and whether it was added. One probe.
    #[inline]
    pub fn index_lookup_ex(&mut self, k: i64) -> (&mut Slot, bool) {
        // SAFETY: an index below `used` is an initialised slot; a found
        // bucket is live. The references come from raw pointers into the
        // block, so they end no borrow of `self` early, and live as long as
        // the borrow of `self` the result keeps.
        unsafe {
            if self.flags & PACKED != 0 {
                if (k as u64) < u64::from(self.used) {
                    if let Some(v) = (*self.slots().add(k as usize)).as_opt_mut() {
                        return (Slot::from_mut(v), false);
                    }
                }
            } else {
                let b = self.find_int(k);
                if !b.is_null() {
                    return (Slot::from_mut(chained_val(b)), false);
                }
            }
        }
        (Slot::from_mut(self.index_add_null(k)), true)
    }

    /// `zend_hash_index_lookup`'s miss: `k` is not in the table.
    #[inline(never)]
    fn index_add_null(&mut self, k: i64) -> &mut Value {
        if self.flags & PACKED != 0 {
            // Positions, not a search: the list's own paths, which may make
            // the table a hash.
            self.insert_int(k, Value::Null);
            // SAFETY: the slot is the table's; the caller writes it only
            // through `u2`-keeping methods.
            return unsafe {
                self.get_int_mut(k)
                    .unwrap_or_else(|| unreachable!("the element was just added"))
                    .value_mut()
            };
        }
        // SAFETY: the key is not in the table (the caller's probe); the
        // appended bucket is the last one and live.
        unsafe {
            self.append(k as u64, 0, Value::Null);
            if k >= self.next_free {
                self.next_free = k.saturating_add(1);
            }
            chained_val(self.bucket(self.used - 1))
        }
    }

    /// `zend_hash_lookup`: the element with exactly the string key `s` (no
    /// integer-like conversion), added as `null` when there is none, and
    /// whether it was added. One probe, by the string's cached hash.
    #[inline]
    pub fn str_lookup_ex(&mut self, s: &ZStr) -> (&mut Slot, bool) {
        let h = str_h(s);
        // A list, or a table with no block, reads two empty heads: a miss.
        let b = self.find_str(s, h);
        if !b.is_null() {
            // SAFETY: a found bucket is live; `self` is borrowed mutably.
            return (unsafe { Slot::from_mut(chained_val(b)) }, false);
        }
        (Slot::from_mut(self.str_add_null(s.clone(), h)), true)
    }

    /// [`str_lookup_ex`](Self::str_lookup_ex) with a key the table may keep.
    #[inline]
    fn str_lookup_own(&mut self, s: ZStr) -> (&mut Value, bool) {
        let h = str_h(&s);
        let b = self.find_str(&s, h);
        if !b.is_null() {
            // SAFETY: a found bucket is live; `self` is borrowed mutably.
            return (unsafe { chained_val(b) }, false);
        }
        (self.str_add_null(s, h), true)
    }

    /// `zend_symtable_lookup` (`ZEND_HANDLE_NUMERIC_STR`, then
    /// `zend_hash_index_lookup` or `zend_hash_lookup`): the element a string
    /// offset names, integer-like strings as integers, added as `null` when
    /// there is none, and whether it was added. One probe.
    #[inline]
    pub fn sym_lookup_ex(&mut self, s: &ZStr) -> (&mut Slot, bool) {
        match numeric_key(s.as_bytes()) {
            Some(k) => self.index_lookup_ex(k),
            None => self.str_lookup_ex(s),
        }
    }

    /// `zend_hash_lookup`'s miss: `s`, whose hash is `h`, is not in the
    /// table.
    #[inline(never)]
    fn str_add_null(&mut self, s: ZStr, h: u64) -> &mut Value {
        if self.flags & PACKED != 0 {
            self.packed_to_hash();
        }
        // SAFETY: the key is not in the table (the caller's probe); the
        // appended bucket is the last one and live.
        unsafe {
            self.append_str(s, h, Value::Null);
            chained_val(self.bucket(self.used - 1))
        }
    }

    /// `zend_hash_next_index_insert`, returning the new element.
    ///
    /// # Errors
    ///
    /// When the next index is taken (see [`push`](Self::push)).
    pub fn push_mut(&mut self, value: Value) -> Result<&mut Slot, NextIndexOccupied> {
        self.push(value)?;
        Ok(self
            .last_mut()
            .unwrap_or_else(|| unreachable!("the element was just added")))
    }

    /// Sets `nNextFreeElement`.
    #[inline]
    pub fn set_next_free_element(&mut self, n: i64) {
        self.next_free = n;
    }

    /// The values, renumbered from 0 (`array_values`; ref:
    /// `zend_array_to_list`). A reference only this table holds is copied
    /// as its value: copied as the reference, a write to the list wrote
    /// into this table's element.
    #[must_use]
    pub fn to_list(&self) -> HashTable {
        let count = self.count as usize;
        if count == 0 {
            return HashTable::new();
        }
        let mut t = HashTable::new();
        t.packed_resize(size_for(count));
        let mut all_leaf = true;
        // SAFETY: `t` has packed room for `count` elements; `self.used <= self.cap`.
        unsafe {
            let mut dst = t.data.as_ptr();
            let self_leaf = self.flags & IMMUTABLE_LEAF != 0;
            let no_holes = self.used == self.count;
            if self.flags & PACKED != 0 {
                if no_holes {
                    if self_leaf {
                        ptr::copy_nonoverlapping(self.data.as_ptr(), dst, count * 16);
                    } else {
                        dup_packed_elements(self.data.as_ptr(), dst, count, self);
                        all_leaf = false;
                    }
                } else {
                    let mut p = self.data.as_ptr();
                    let end = p.add(self.used as usize * 16);
                    while p != end {
                        let ti = p.add(crate::value::TYPE_OFFSET).cast::<u32>().read();
                        if (ti as u8) != ty::UNDEF {
                            ptr::copy_nonoverlapping(p, dst, 16);
                            if !self_leaf
                                && ti & ((crate::value::IS_TYPE_REFCOUNTED as u32) << 8) != 0
                            {
                                all_leaf = false;
                                if unexpected((ti as u8) == ty::REFERENCE)
                                    && dup_value_ref(dst, self)
                                {
                                    // Unwrapped lone reference already copied its target.
                                } else {
                                    let rc = p.cast::<*mut u32>().read();
                                    *rc = (*rc).wrapping_add(1);
                                }
                            }
                            dst = dst.add(16);
                        }
                        p = p.add(16);
                    }
                }
            } else {
                let mut b = self.data.as_ptr();
                let end = b.add(self.used as usize * 32);
                if self_leaf && no_holes {
                    while b != end {
                        ptr::copy_nonoverlapping(b, dst, 16);
                        b = b.add(32);
                        dst = dst.add(16);
                    }
                } else if no_holes {
                    while b != end {
                        ptr::copy_nonoverlapping(b, dst, 16);
                        let ti = b.add(crate::value::TYPE_OFFSET).cast::<u32>().read();
                        if ti & ((crate::value::IS_TYPE_REFCOUNTED as u32) << 8) != 0 {
                            all_leaf = false;
                            if unexpected((ti as u8) == ty::REFERENCE) && dup_value_ref(dst, self) {
                                // Unwrapped lone reference already copied its target.
                            } else {
                                let rc = b.cast::<*mut u32>().read();
                                *rc = (*rc).wrapping_add(1);
                            }
                        }
                        b = b.add(32);
                        dst = dst.add(16);
                    }
                } else {
                    while b != end {
                        let ti = b.add(crate::value::TYPE_OFFSET).cast::<u32>().read();
                        if (ti as u8) != ty::UNDEF {
                            ptr::copy_nonoverlapping(b, dst, 16);
                            if !self_leaf
                                && ti & ((crate::value::IS_TYPE_REFCOUNTED as u32) << 8) != 0
                            {
                                all_leaf = false;
                                if unexpected((ti as u8) == ty::REFERENCE)
                                    && dup_value_ref(dst, self)
                                {
                                    // Unwrapped lone reference already copied its target.
                                } else {
                                    let rc = b.cast::<*mut u32>().read();
                                    *rc = (*rc).wrapping_add(1);
                                }
                            }
                            dst = dst.add(16);
                        }
                        b = b.add(32);
                    }
                }
            }
        }
        if all_leaf {
            t.flags |= IMMUTABLE_LEAF;
        }
        t.used = self.count;
        t.count = self.count;
        t.next_free = i64::from(self.count);
        t
    }

    /// The slots of a non-empty list without holes (keys 0, 1, ... in
    /// order), to permute in place; `None` for any other table. The keys
    /// stay as they are, so a permutation of the slots is a renumbering
    /// sort: the caller sets [`Self::set_next_free_element`] and the
    /// internal pointer when it is done.
    pub fn list_slots_mut(&mut self) -> Option<&mut [Value]> {
        if self.is_packed() && self.used == self.count && self.used > 0 {
            // SAFETY: a packed table holds `used` initialised slots, all
            // values here (no holes), and `&mut self` is their only owner.
            Some(unsafe { std::slice::from_raw_parts_mut(self.slots(), self.used as usize) })
        } else {
            None
        }
    }

    /// `sort()` / `rsort()` of a table holding only integers: the numbers
    /// are sorted and the table renumbered. `false`, nothing changed, when
    /// a value is not an integer.
    pub fn sort_ints(&mut self, reverse: bool) -> bool {
        // A list without holes: its keys are its positions, so sorting the
        // slots in place is the sort and the renumbering both. Nothing is
        // allocated; equal integers cannot be told apart.
        if let Some(slots) = self.list_slots_mut() {
            let int = |s: &Value| match s.kind() {
                Kind::Int(i) => Some(*i),
                _ => None,
            };
            if !slots.iter().all(|s| int(s).is_some()) {
                return false;
            }
            let key = |s: &Value| int(s).unwrap_or(0);
            if reverse {
                slots.sort_unstable_by_key(|s| std::cmp::Reverse(key(s)));
            } else {
                slots.sort_unstable_by_key(key);
            }
            self.next_free = i64::from(self.used);
            self.pos = 0;
            return true;
        }
        let mut ints = Vec::with_capacity(self.len());
        for v in self.values() {
            match v.kind() {
                Kind::Int(i) => ints.push(*i),
                _ => return false,
            }
        }
        if reverse {
            ints.sort_unstable_by(|a, b| b.cmp(a));
        } else {
            ints.sort_unstable();
        }
        let t = fill_packed(ints.len(), ints.into_iter().map(Value::Int));
        drop(self.replace_contents(t));
        self.pos = 0;
        true
    }

    /// `array_shift`'s table work: the first element is taken out, the
    /// integer keys renumbered from 0 and the internal pointer reset.
    pub fn shift(&mut self) -> Option<Value> {
        // A list without holes or iterators: the first value moves out and
        // the rest slides down one slot.
        if self.is_packed() && self.used == self.count && self.used > 0 && !self.has_iterators() {
            let used = self.used as usize;
            // SAFETY: every slot below `used` holds a value; the first is
            // read out, the others copied down over it and the last slot,
            // now a duplicate, is overwritten with nothing without
            // dropping it.
            let first = unsafe {
                let base = self.slots();
                let first = ptr::read(base);
                ptr::copy(base.add(1), base, used - 1);
                ptr::write(base.add(used - 1), Value::UNDEF);
                first
            };
            self.used -= 1;
            self.count -= 1;
            self.next_free = i64::from(self.used);
            self.reset();
            return Some(first);
        }
        let first = self.valid_pos(0);
        let key = self.key_at(first)?;
        let val = self.remove(&key)?;
        if self.is_packed() {
            let iters = self.has_iterators();
            let mut iter_pos = if iters {
                self.iterators_lower_pos(0)
            } else {
                u32::MAX
            };
            let mut k = 0u32;
            for idx in 0..self.used {
                // SAFETY: below `used`; a value moves down into a hole.
                unsafe {
                    if (*self.slots().add(idx as usize)).is_undef() {
                        continue;
                    }
                    if idx != k {
                        let v = (*self.slots().add(idx as usize)).take_undef();
                        self.slots().add(k as usize).write(v);
                        if idx == iter_pos {
                            self.iterators_update(idx, k);
                            iter_pos = self.iterators_lower_pos(iter_pos + 1);
                        }
                    }
                }
                k += 1;
            }
            self.used = k;
            self.next_free = i64::from(k);
        } else {
            let mut k = 0i64;
            let mut should_rehash = false;
            for i in 0..self.used {
                let b = self.bucket(i);
                // SAFETY: below `used`; an integer key is rewritten in place
                // (its `h`), which the rehash relinks.
                unsafe {
                    if (*b).val.is_undef() || *b_key(b) != 0 {
                        continue;
                    }
                    if *b_h(b) as i64 != k {
                        *b_h(b) = k as u64;
                        should_rehash = true;
                    }
                }
                k += 1;
            }
            self.next_free = k;
            if should_rehash {
                self.rehash();
            }
        }
        self.reset();
        Some(val)
    }

    /// `array_unshift`'s table work: `values` go first, the integer keys
    /// are renumbered after them and the internal pointer is reset.
    pub fn unshift(&mut self, values: Vec<Value>) {
        self.unshift_iter(values.into_iter());
    }

    /// [`unshift`](Self::unshift) of values an iterator yields.
    pub fn unshift_iter(&mut self, values: impl ExactSizeIterator<Item = Value>) {
        let argc = values.len();
        // A list without holes or iterators stays a list: its values move
        // over without keys to look at.
        if self.is_packed() && self.used == self.count && !self.has_iterators() {
            let used = self.used as usize;
            // Room in the block: the values slide up and the new ones are
            // written in front, nothing is allocated.
            if used > 0 && used + argc <= self.cap as usize {
                let mut values = values;
                // SAFETY: every slot below `used` holds a value and the
                // block has room for `argc` more; the tail is moved up
                // bitwise, then the vacated front slots are overwritten
                // without dropping (they hold stale copies).
                unsafe {
                    let base = self.slots();
                    ptr::copy(base, base.add(argc), used);
                    for i in 0..argc {
                        base.add(i).write(values.next().unwrap_or(Value::Null));
                    }
                }
                self.used += argc as u32;
                self.count += argc as u32;
                self.next_free = i64::from(self.used);
                self.reset();
                return;
            }
            let mut old = self.take_contents();
            let mut t = HashTable::with_capacity_packed(old.len() + argc);
            for v in values {
                let _ = t.push(v);
            }
            for i in 0..old.used as usize {
                // SAFETY: below `used`; the slot is emptied, so the old
                // table releases nothing twice.
                if let Some(v) = unsafe { (*old.slots().add(i)).take() } {
                    let _ = t.push(v);
                }
            }
            old.count = 0;
            drop(old);
            drop(self.replace_contents(t));
            self.reset();
            return;
        }
        let mut t = HashTable::with_capacity(self.len() + argc);
        for v in values {
            let _ = t.push(v);
        }
        for (k, v) in self.take_contents() {
            match k.into_owned() {
                KeyOwned::Str(s) => t.add_new_str(s, v),
                KeyOwned::Int(_) => {
                    let _ = t.push(v);
                }
            }
        }
        self.iterators_advance(u32::try_from(argc).unwrap_or(u32::MAX));
        drop(self.replace_contents(t));
        self.reset();
    }

    /// `php_splice`: `length` elements from `offset` (both as
    /// `array_splice` takes them, negative counting from the end) are
    /// replaced by the values of `replacement`, integer keys renumbered.
    /// The removed elements, when `want_removed`.
    pub fn splice(
        &mut self,
        offset: i64,
        length: i64,
        replacement: Option<&HashTable>,
        want_removed: bool,
    ) -> Option<HashTable> {
        let num_in = self.len() as i64;
        let mut offset = offset;
        if offset > num_in {
            offset = num_in;
        } else if offset < 0 {
            offset += num_in;
            if offset < 0 {
                offset = 0;
            }
        }
        let mut length = length;
        if length < 0 {
            length = (num_in - offset).wrapping_add(length);
        } else if (offset as u32).wrapping_add(length as u32) > num_in as u32 {
            length = num_in - offset;
        }
        // A packed table spliced without active iterators: the removed
        // elements are one slice and the tail slides over them in place,
        // with optional replacement values copied directly into the gap.
        let length = length.max(0);
        if self.is_packed() && self.used == self.count && !self.has_iterators() {
            let length = length.min(num_in - offset);
            return self.splice_packed(offset as u32, length as u32, replacement, want_removed);
        }

        // `num_in - MAX(length, 0)` and the replacement, as php-src counts.
        let size = (num_in - length.max(0)).max(0) + replacement.map_or(0, |r| r.len() as i64);
        let mut out = HashTable::with_capacity(usize::try_from(size).unwrap_or(0));
        let mut removed = want_removed.then(HashTable::new);
        let mut garbage: Vec<Value> = Vec::new();
        let iters = self.has_iterators();
        // The positions are those of the table as it is now, whose
        // contents leave it below.
        let in_used = self.used;
        let mut iter_pos = if iters {
            self.iters_lower(0, in_used)
        } else {
            u32::MAX
        };
        let packed = self.is_packed();
        let mut src = self.take_contents().into_iter();
        let add = |t: &mut HashTable, k: ArrayKey, v: Value| match k.into_owned() {
            KeyOwned::Str(s) if !packed => t.add_new_str(s, v),
            _ => {
                let _ = t.push(v);
            }
        };
        let mut pos: i64 = 0;
        let next = |src: &mut IntoIter| -> Option<(u32, ArrayKey, Value)> {
            let (k, v) = src.next()?;
            Some((src.i - 1, k, v))
        };
        // The elements before `offset`.
        while pos < offset {
            let Some((idx, k, v)) = next(&mut src) else {
                break;
            };
            add(&mut out, k, v);
            if idx == iter_pos {
                if i64::from(idx) != pos {
                    self.iterators_update(idx, pos as u32);
                }
                iter_pos = self.iters_lower(iter_pos + 1, in_used);
            }
            pos += 1;
        }
        // The removed elements.
        let mut pos2 = pos;
        while pos2.wrapping_sub(offset) < length {
            let Some((idx, k, v)) = next(&mut src) else {
                break;
            };
            pos2 += 1;
            match &mut removed {
                Some(r) => add(r, k, v),
                None => garbage.push(v),
            }
            if idx == iter_pos {
                self.iterators_update(idx, offset.wrapping_add(length) as u32);
                iter_pos = self.iters_lower(iter_pos + 1, in_used);
            }
        }
        if removed.is_some() {
            pos = pos2;
        }
        if let Some(r) = replacement {
            for v in r.values() {
                let _ = out.push(v.clone());
                pos += 1;
            }
        }
        // The rest.
        while let Some((idx, k, v)) = next(&mut src) {
            add(&mut out, k, v);
            if idx == iter_pos {
                if i64::from(idx) != pos {
                    self.iterators_update(idx, pos as u32);
                }
                iter_pos = self.iters_lower(iter_pos + 1, in_used);
            }
            pos += 1;
        }
        drop(src);
        drop(self.replace_contents(out));
        self.reset();
        drop(garbage);
        removed
    }

    /// [`splice`](Self::splice) of a packed table without active iterators:
    /// `length` elements from `offset` (both already clamped into the
    /// table) move out as the removed table, optional `replacement` values
    /// fill the gap, and the tail slides into place.
    fn splice_packed(
        &mut self,
        offset: u32,
        length: u32,
        replacement: Option<&HashTable>,
        want_removed: bool,
    ) -> Option<HashTable> {
        let used = self.used;
        debug_assert!(self.is_packed() && u64::from(offset) + u64::from(length) <= u64::from(used));
        // The table is a list: every slot below `used` holds a value, so
        // `count` equals `used` and follows it.
        debug_assert_eq!(self.count, used);
        let rlen = replacement.map_or(0u32, |r| r.len() as u32);
        // The removed elements move out as one block (the list a
        // `ZEND_HASH_FILL` makes), or are dropped when not wanted; their
        // slots are overwritten by the slide below or cleared after it.
        let removed = if want_removed {
            let mut r = HashTable::new();
            if length > 0 {
                r.packed_resize(size_for(length as usize));
                // SAFETY: the range is below `used`; the block is large
                // enough; the values are moved, and the slots they leave
                // are overwritten before anything reads or drops them.
                unsafe {
                    ptr::copy_nonoverlapping(
                        self.slots().add(offset as usize),
                        r.slots(),
                        length as usize,
                    );
                }
                r.used = length;
                r.count = length;
                r.next_free = i64::from(length);
            }
            Some(r)
        } else {
            // SAFETY: the range is below `used`.
            unsafe {
                for i in offset..offset + length {
                    (*self.slots().add(i as usize)).take();
                }
            }
            None
        };
        let new_used = used - length + rlen;
        if new_used > self.cap {
            // Clear the already-moved/taken removed slots first so resize
            // copies only valid values if anything inspects `0..used`.
            unsafe {
                let base = self.slots();
                for i in offset..offset + length {
                    base.add(i as usize).write(Value::UNDEF);
                }
            }
            self.packed_resize(size_for(new_used as usize));
        }
        // SAFETY: `new_used <= self.cap`, `offset + length <= used`, and
        // `offset + rlen + tail == new_used`.
        unsafe {
            let base = self.slots();
            let tail = (used - offset - length) as usize;
            if rlen != length && tail > 0 {
                ptr::copy(
                    base.add((offset + length) as usize),
                    base.add((offset + rlen) as usize),
                    tail,
                );
            }
            if let Some(repl) = replacement {
                let mut dst = offset as usize;
                for v in repl.values() {
                    base.add(dst).write(v.clone());
                    dst += 1;
                }
            }
            if new_used < used {
                for i in new_used..used {
                    base.add(i as usize).write(Value::UNDEF);
                }
            }
            self.used = new_used;
            self.count = new_used;
            self.next_free = i64::from(new_used);
        }
        self.reset();
        removed
    }
}

// -- the executor's fast paths ------------------------------------------------

impl ArrayKey {
    /// Whether a string key of these bytes is surely no integer in digits
    /// (`ZEND_HANDLE_NUMERIC_STR`'s first test): its first byte is neither
    /// a digit nor a `-` followed by a digit.
    #[inline(always)]
    #[must_use]
    pub fn surely_str(b: &[u8]) -> bool {
        match b.first() {
            None => true,
            Some(c) if c.is_ascii_digit() => false,
            Some(b'-') => !b.get(1).is_some_and(u8::is_ascii_digit),
            Some(_) => true,
        }
    }

    /// The integer a string key of these bytes is, if it is one
    /// (`ZEND_HANDLE_NUMERIC_STR`).
    #[inline]
    #[must_use]
    pub fn small_int(b: &[u8]) -> Option<i64> {
        numeric_key(b)
    }

    /// `ZSTR_H` of a string key when it costs no call: an in-word string's
    /// hash is computed from the handle, a block's is read if it has one
    /// (an interned or literal string always has). `None` for a block not
    /// hashed yet ([`ZStr::hash_value`] hashes it).
    #[inline(always)]
    #[must_use]
    pub fn known_hash(s: &ZStr) -> Option<u64> {
        if s.identity().1 != usize::MAX {
            // An in-word string (`identity` leaves its origin bit out of
            // the mask): `hash_value` computes it without a call.
            return Some(s.hash_value());
        }
        // SAFETY: a block, whose handle is the address of its header (one
        // past it when uncounted, which `ZStr::hash_value` reads the same
        // way, unaligned); the hash is the word at offset 8 and has its top
        // bit set, anything else there is no hash. `ZStr` is a transparent
        // pointer.
        let h = unsafe {
            ptr::from_ref(s)
                .cast::<*const u8>()
                .read()
                .add(8)
                .cast::<u64>()
                .read_unaligned()
        };
        ((h as i64) < 0).then_some(h)
    }
}

impl HashTable {
    /// The element with exactly the string key `s` (no integer-like
    /// conversion), found by its hash `h` (`zend_hash_find_known_hash`).
    #[inline(always)]
    #[must_use]
    pub fn lean_find(&self, s: &ZStr, h: u64) -> Option<&Value> {
        let b = self.find_str(s, h);
        // SAFETY: a found bucket is live.
        (!b.is_null()).then(|| unsafe { &*chained_val(b) })
    }

    /// [`lean_find`](Self::lean_find) without a call: `None` when the
    /// answer needs one, which is a block key of 32 bytes or more as long
    /// as `s` and not the same block (compared out of line).
    #[inline(always)]
    #[must_use]
    pub fn quick_find(&self, s: &ZStr, h: u64) -> Option<Option<&Value>> {
        let (bits, same) = s.identity();
        // SAFETY: as in `find_int`; a found bucket is live.
        unsafe {
            let mut i = *self.head(h as u32);
            while i != INVALID {
                let b = self.bucket(i);
                if *b_h(b) == h && *b_key(b) != 0 {
                    if (*b_key(b) ^ bits) & same == 0 {
                        return Some(Some(&*chained_val(b)));
                    }
                    if same == usize::MAX {
                        match string::eq_quick(&*b_key(b).cast::<ZStr>(), s) {
                            Some(true) => return Some(Some(&*chained_val(b))),
                            Some(false) => {}
                            None => return None,
                        }
                    }
                }
                i = *b_next(b);
            }
        }
        Some(None)
    }

    /// [`lean_find`](Self::lean_find), writable.
    #[inline(always)]
    #[must_use]
    pub fn lean_find_mut(&mut self, s: &ZStr, h: u64) -> Option<&mut Slot> {
        let b = self.find_str(s, h);
        // SAFETY: a found bucket is live; `self` is borrowed mutably.
        (!b.is_null())
            .then(|| unsafe { chained_val(b) })
            .map(Slot::from_mut)
    }

    /// `zend_hash_index_find`.
    #[inline(always)]
    #[must_use]
    pub fn lean_get_int(&self, k: i64) -> Option<&Value> {
        self.get_int(k)
    }

    /// `zend_hash_index_find`, writable.
    #[inline(always)]
    #[must_use]
    pub fn lean_get_int_mut(&mut self, k: i64) -> Option<&mut Slot> {
        self.get_int_mut(k)
    }

    /// `zend_symtable_find`, writable.
    #[inline(always)]
    #[must_use]
    pub fn lean_zstr_probe_mut(&mut self, key: &ZStr) -> Option<&mut Slot> {
        self.get_sym_mut(key)
    }

    /// `zend_hash_index_add_new`: the integer key `k` is not in the table.
    ///
    /// # Errors
    ///
    /// Never; the form is that of the other `lean_` stores.
    #[inline(always)]
    pub fn lean_add_int(&mut self, k: i64, v: Value) -> Result<(), Value> {
        self.insert_int_absent(k, v);
        Ok(())
    }

    /// `_zend_hash_append`: the string key `s`, with hash `h`, is not in
    /// the table and is no integer in digits.
    ///
    /// # Errors
    ///
    /// Never; the form lets a caller keep the key and value of a store it
    /// could not make.
    #[inline(always)]
    pub fn lean_append(&mut self, s: ZStr, h: u64, v: Value) -> Result<(), (ZStr, Value)> {
        let _ = h;
        self.add_new_str(s, v);
        Ok(())
    }

    /// `zend_hash_next_index_insert`, the value given back when the next
    /// index is taken.
    ///
    /// # Errors
    ///
    /// The value, when the next index is `PHP_INT_MAX` and taken.
    #[inline(always)]
    pub fn try_push(&mut self, v: Value) -> Result<(), Value> {
        // The packed append first: its next index is `nNumUsed`, below
        // `PHP_INT_MAX`, so the taken-index test belongs to the other side.
        match self.push_packed_fast(v) {
            Ok(()) => Ok(()),
            Err(v) => self.try_push_slow(v),
        }
    }

    /// [`try_push`](Self::try_push) of anything but a packed table's
    /// append with room.
    #[inline(never)]
    fn try_push_slow(&mut self, v: Value) -> Result<(), Value> {
        if self.cap == 0 && self.flags & PACKED != 0 && self.next_index() == 0 {
            self.push_first(v);
            return Ok(());
        }
        let k = self.next_index();
        if k == i64::MAX && self.get_int(k).is_some() {
            return Err(v);
        }
        self.insert_int_slow(k, v);
        Ok(())
    }

    /// [`try_push`](Self::try_push).
    ///
    /// # Errors
    ///
    /// As [`try_push`](Self::try_push).
    #[inline(always)]
    pub fn lean_push(&mut self, v: Value) -> Result<(), Value> {
        self.try_push(v)
    }

    /// `$a[$k] = v` with symbol-table semantics where the element is new
    /// or holds a scalar or a string, which is released.
    ///
    /// # Errors
    ///
    /// `v`, when the element holds anything else.
    pub fn set_sym_plain(&mut self, key: &ZStr, v: Value) -> Result<(), Value> {
        if let Some(i) = numeric_key(key.as_bytes()) {
            self.set_int_plain(i, v)
        } else {
            if let Some(slot) = self.get_str_mut(key) {
                if !slot.is_plain() {
                    return Err(v);
                }
                drop(slot.replace(v));
                return Ok(());
            }
            self.add_new_str(key.clone(), v);
            Ok(())
        }
    }

    /// `$a[$i] = v` where the element is new or holds a scalar or a
    /// string, which is released.
    ///
    /// # Errors
    ///
    /// `v`, when the element holds anything else.
    pub fn set_int_plain(&mut self, i: i64, v: Value) -> Result<(), Value> {
        if let Some(slot) = self.get_int_mut(i) {
            if !slot.is_plain() {
                return Err(v);
            }
            drop(slot.replace(v));
            return Ok(());
        }
        self.insert_int_absent(i, v);
        Ok(())
    }

    /// `zend_hash_index_add_new`: stores integer key `k`, which the caller
    /// has just looked for and not found, without looking for it again.
    #[inline]
    fn insert_int_absent(&mut self, k: i64, value: Value) {
        if self.flags & PACKED != 0 {
            // Positions, not a search: the list's own paths.
            self.insert_int(k, value);
            return;
        }
        // SAFETY: the key is not in the table (the caller's lookup).
        unsafe { self.append(k as u64, 0, value) };
        if k >= self.next_free {
            self.next_free = k.saturating_add(1);
        }
    }

    /// `zend_symtable_find`, writable.
    #[inline]
    #[must_use]
    pub fn get_sym_mut(&mut self, key: impl StrKey) -> Option<&mut Slot> {
        match numeric_key(key.key_bytes()) {
            Some(k) => self.get_int_mut(k),
            None => self.get_str_mut(key),
        }
    }

    /// The element `i` of a packed table; `None` for a hole, an index out
    /// of range, or a table that is no list (`ZEND_HASH_INDEX_FIND`'s
    /// packed branch).
    #[inline(always)]
    #[must_use]
    pub fn get_packed(&self, i: i64) -> Option<&Value> {
        if self.is_packed() && (i as u64) < u64::from(self.used) {
            // SAFETY: below `used`.
            unsafe { (*self.slots().add(i as usize)).as_opt() }
        } else {
            None
        }
    }

    /// [`get_packed`](Self::get_packed), writable.
    #[inline(always)]
    #[must_use]
    pub fn get_packed_mut(&mut self, i: i64) -> Option<&mut Slot> {
        if self.is_packed() && (i as u64) < u64::from(self.used) {
            // SAFETY: below `used`; `self` is borrowed mutably.
            unsafe {
                (*self.slots().add(i as usize))
                    .as_opt_mut()
                    .map(Slot::from_mut)
            }
        } else {
            None
        }
    }

    /// `$a[i] = v` on a packed table, where `i` is an element of it or the
    /// next one: the old value (`None` for an append). `v` is given back
    /// for anything else (a hole, a table that is no list, any other key).
    ///
    /// # Errors
    ///
    /// `v` itself, when the store is not one of those.
    #[inline(always)]
    pub fn assign_packed_int(&mut self, i: i64, v: Value) -> Result<Option<Value>, Value> {
        if !self.is_packed() {
            return Err(v);
        }
        if (i as u64) < u64::from(self.used) {
            // SAFETY: below `used`.
            let slot = unsafe { &mut *self.slots().add(i as usize) };
            return if slot.is_def() {
                Ok(Some(slot.assign(v)))
            } else {
                Err(v)
            };
        }
        if i as u64 == u64::from(self.used) && i == self.next_index() {
            return match self.push(v) {
                Ok(()) => Ok(None),
                Err(NextIndexOccupied) => unreachable!("the next index of a list is free"),
            };
        }
        Err(v)
    }

    /// `zend_hash_lookup` / `zend_hash_index_lookup`, also saying whether
    /// the element was added: one probe, and on a miss one append.
    #[inline]
    pub fn lookup_ex(&mut self, key: impl Into<ArrayKey>) -> (&mut Slot, bool) {
        match key.into().into_owned() {
            KeyOwned::Int(k) => self.index_lookup_ex(k),
            KeyOwned::Str(s) => {
                let (v, added) = self.str_lookup_own(s);
                (Slot::from_mut(v), added)
            }
        }
    }

    /// The key at position `pos`, as a value.
    #[inline]
    #[must_use]
    pub fn key_value_at(&self, pos: u32) -> Option<Value> {
        self.at(pos).map(|(k, _)| k.to_value())
    }

    /// `ZEND_FE_FETCH_R`'s step: the first element at or after position
    /// `pos`, and its position.
    #[inline(always)]
    #[must_use]
    pub fn fe_fetch(&self, pos: u32) -> Option<(u32, &Value)> {
        let p = self.valid_pos(pos);
        self.at(p).map(|(_, v)| (p, v))
    }

    /// [`fe_fetch`](Self::fe_fetch) with the key as a value.
    #[inline(always)]
    #[must_use]
    pub fn fe_fetch_with_key(&self, pos: u32) -> Option<(u32, &Value, Value)> {
        let p = self.valid_pos(pos);
        self.at(p).map(|(k, v)| (p, v, k.to_value()))
    }

    /// `ZEND_FE_FETCH_RW`'s step for iterator `id`: the position of the
    /// next element, the iterator moved past it; `None` at the end.
    pub fn iterator_fetch(&mut self, id: IterId) -> Option<u32> {
        let pos = self.iterator_pos(id);
        let p = self.valid_pos(pos);
        if p >= self.used {
            self.iterator_set_pos(id, p);
            return None;
        }
        self.iterator_set_pos(id, p + 1);
        Some(p)
    }

    /// `ZEND_FE_FETCH_R`'s step over an object's properties table for
    /// iterator `id` when it is attached to this table: the position of
    /// the next element, the iterator moved past it, or `Some(None)` at
    /// the end. The table is only read, as php-src reads a properties
    /// table others share. `None` for an iterator of another table, which
    /// [`Self::iterator_fetch`] attaches to this one.
    ///
    /// (Inlined with its access to the iterator table: it is a loop's
    /// step, and as a call of its own it costs half of that again.)
    #[inline(always)]
    #[allow(clippy::inline_always)]
    #[must_use]
    pub fn iterator_fetch_here(&self, id: IterId) -> Option<Option<u32>> {
        let ht = self.ident();
        with_iters_here(|t| {
            let it = t.get_mut(id.0 as usize).filter(|it| it.ht == ht)?;
            let p = self.valid_pos(it.pos);
            if p >= self.used {
                return Some(None);
            }
            it.pos = p + 1;
            Some(Some(p))
        })
        .flatten()
    }

    /// Moves the iterators of `foreach` by reference registered with
    /// `other` over to this table, which takes `other`'s place (both are
    /// tables in their arrays' blocks, which do not move).
    pub fn take_iterators_from(&mut self, other: &mut HashTable) {
        if !other.has_iterators() {
            return;
        }
        let (from, to) = (other.ident(), self.ident());
        let n = with_iters(|t| {
            let mut n = 0;
            for it in t.iter_mut().filter(|it| it.ht == from) {
                it.ht = to;
                n += 1;
            }
            n
        })
        .unwrap_or(0);
        other.flags &= !ITER_MASK;
        for _ in 0..n {
            self.iters_inc();
        }
    }

    /// Makes the counted string keys interned strings (the keys of a
    /// compile-time array, as php-src's are).
    pub fn intern_str_keys(&mut self) {
        if self.is_packed() || self.flags & STATIC_KEYS != 0 {
            return;
        }
        let mut counted = false;
        for i in 0..self.used {
            let b = self.bucket(i);
            // SAFETY: below `used`; a live string key is replaced by its
            // interned copy, which hashes the same, so the chain stays.
            unsafe {
                if (*b).val.is_undef() || *b_key(b) == 0 {
                    continue;
                }
                let key = &mut (*b).key;
                if let Some(s) = key.key.as_mut() {
                    if !s.is_interned() {
                        *s = s.clone().into_interned();
                    }
                    counted |= s.is_counted();
                }
            }
        }
        if !counted {
            self.flags |= STATIC_KEYS;
        }
    }
}

impl Default for HashTable {
    fn default() -> HashTable {
        HashTable::new()
    }
}

impl Drop for HashTable {
    /// `zend_hash_destroy`.
    #[inline]
    fn drop(&mut self) {
        if self.flags & ITER_MASK != 0 {
            iterators_remove(self.ident());
        }
        if self.cap != 0 {
            self.destroy();
        }
    }
}

impl HashTable {
    #[inline(never)]
    fn destroy(&mut self) {
        // SAFETY: every element below `used` is initialised; each is
        // released once; the block has the layout it was allocated with.
        unsafe {
            let data = self.data.as_ptr();
            if self.is_packed() {
                for i in 0..self.used as usize {
                    drop_raw(data.add(i * 16));
                }
            } else if self.flags & STATIC_KEYS != 0 {
                for i in 0..self.used as usize {
                    drop_raw(data.add(i * 32));
                }
            } else {
                for i in 0..self.used as usize {
                    drop_raw(data.add(i * 32));
                    ptr::drop_in_place(data.add(i * 32 + 16).cast::<ArrayKey>());
                }
            }
            self.free_block();
        }
    }
}

impl Clone for HashTable {
    /// `zend_array_dup`: the block copied, the counts of what it holds
    /// raised in one pass.
    fn clone(&self) -> HashTable {
        let mut t = std::mem::MaybeUninit::<HashTable>::uninit();
        // SAFETY: `dup_into` writes the whole table.
        unsafe {
            self.dup_into(t.as_mut_ptr());
            t.assume_init()
        }
    }
}

impl HashTable {
    /// `zend_array_dup` into the table at `t`, which holds nothing: the
    /// header is written there directly (a copy-on-write writes it into the
    /// new array's block, [`ZArray::separate`], not onto the stack first).
    /// A list or a hash without holes is copied element by element in the
    /// pass that raises the counts, the chain heads as they are; a hash with
    /// holes is packed (`zend_array_dup_elements` with holes).
    ///
    /// # Safety
    ///
    /// `t` is valid for writing a `HashTable`; what it held is not dropped.
    #[inline(always)]
    #[allow(clippy::inline_always)] // the body of `clone` and of `ZArray::separate`
    unsafe fn dup_into(&self, t: *mut HashTable) {
        // SAFETY: the new block is as large as the old one; raising a count
        // cannot fail, so the copy is complete whenever control leaves.
        unsafe {
            // `zend_array_dup`: an empty table (`nNumOfElements == 0`) stays
            // uninitialized (`cap == 0`, no data block allocated).
            if self.count == 0 {
                t.write(HashTable {
                    data: no_data(),
                    mask: MIN_MASK,
                    cap: 0,
                    used: 0,
                    count: 0,
                    pos: 0,
                    flags: PACKED | STATIC_KEYS,
                    next_free: self.next_free,
                });
                return;
            }
            let src = self.data.as_ptr();
            let source: *const HashTable = self;
            let flags = self.flags & !(ITER_MASK | INDEX_RESET | IMMUTABLE_LEAF);
            if self.flags & IMMUTABLE_LEAF != 0 {
                // `IS_ARRAY_IMMUTABLE` (`Zend/zend_hash.c:2702`): static keys,
                // no holes, no refcounted values — one `memcpy`, zero element walk.
                if self.is_packed() {
                    let layout = packed_layout(self.cap);
                    let p = alloc::alloc(layout);
                    if unexpected(p.is_null()) {
                        alloc::handle_alloc_error(layout);
                    }
                    let dst = p.add(8);
                    t.write(HashTable {
                        data: NonNull::new_unchecked(dst),
                        mask: MIN_MASK,
                        cap: self.cap,
                        used: self.used,
                        count: self.count,
                        pos: self.pos,
                        flags,
                        next_free: self.next_free,
                    });
                    ptr::copy_nonoverlapping(src.sub(8), p, 8 + self.used as usize * 16);
                } else {
                    let layout = hash_layout(self.cap);
                    let p = alloc::alloc(layout);
                    if unexpected(p.is_null()) {
                        alloc::handle_alloc_error(layout);
                    }
                    let heads = self.cap as usize * 4;
                    let dst = p.add(heads);
                    t.write(HashTable {
                        data: NonNull::new_unchecked(dst),
                        mask: self.mask,
                        cap: self.cap,
                        used: self.used,
                        count: self.count,
                        pos: self.pos,
                        flags,
                        next_free: self.next_free,
                    });
                    ptr::copy_nonoverlapping(src.sub(heads), p, heads + self.used as usize * 32);
                }
                return;
            }
            if self.is_packed() {
                // `zend_array_dup_packed_elements`: holes are copied too.
                let layout = packed_layout(self.cap);
                let p = alloc::alloc(layout);
                if unexpected(p.is_null()) {
                    alloc::handle_alloc_error(layout);
                }
                p.cast::<[u32; 2]>().write(EMPTY_HEADS);
                let dst = p.add(8);
                t.write(HashTable {
                    data: NonNull::new_unchecked(dst),
                    mask: MIN_MASK,
                    cap: self.cap,
                    used: self.used,
                    count: self.count,
                    pos: self.pos,
                    flags,
                    next_free: self.next_free,
                });
                dup_packed_elements(src, dst, self.used as usize, source);
            } else if self.used == self.count {
                // No holes: one contiguous `memcpy` of `heads + buckets[0..used]`
                // (`HT_USED_SIZE(source)`), then refcount pass.
                let layout = hash_layout(self.cap);
                let p = alloc::alloc(layout);
                if unexpected(p.is_null()) {
                    alloc::handle_alloc_error(layout);
                }
                let heads = self.cap as usize * 4;
                let dst = p.add(heads);
                t.write(HashTable {
                    data: NonNull::new_unchecked(dst),
                    mask: self.mask,
                    cap: self.cap,
                    used: self.used,
                    count: self.count,
                    pos: self.pos,
                    flags,
                    next_free: self.next_free,
                });
                let n = self.used as usize;
                ptr::copy_nonoverlapping(src.sub(heads), p, heads + n * 32);
                if self.flags & STATIC_KEYS != 0 {
                    dup_hash_counts::<false>(src, dst, n, source);
                } else {
                    dup_hash_counts::<true>(src, dst, n, source);
                }
                if unexpected(self.flags & INDEX_RESET != 0) {
                    // The heads copied are all empty: the copy's are linked.
                    (*t).rechain();
                }
            } else {
                self.dup_into_holes(t, flags);
            }
        }
    }

    /// Cold compaction path of [`dup_into`](Self::dup_into) for hash tables
    /// with holes (`zend_array_dup` packs holes out).
    #[cold]
    #[inline(never)]
    unsafe fn dup_into_holes(&self, t: *mut HashTable, flags: u32) {
        // SAFETY: as in `dup_into`.
        unsafe {
            t.write(HashTable {
                data: Self::hash_alloc(self.cap),
                mask: self.mask,
                cap: self.cap,
                used: 0,
                count: 0,
                pos: self.pos,
                flags,
                next_free: self.next_free,
            });
            let t = &mut *t;
            let mut to = 0u32;
            for from in 0..self.used {
                if self.pos == from {
                    t.pos = to;
                }
                let b = self.bucket(from);
                if (*b).val.is_undef() {
                    continue;
                }
                let d = t.bucket(to);
                ptr::copy_nonoverlapping(b, d, 1);
                dup_value(d.cast(), self);
                if *b_key(d) != 0 {
                    key_addref(*b_key(d) as u64);
                }
                to += 1;
            }
            t.used = to;
            t.count = to;
            t.pos = t.pos.min(to);
            t.rechain();
        }
    }
}

impl PartialEq for HashTable {
    /// The same keys and values in the same order (`===` on arrays).
    fn eq(&self, other: &HashTable) -> bool {
        self.len() == other.len()
            && self
                .iter()
                .zip(other.iter())
                .all(|((k1, v1), (k2, v2))| k1 == k2 && v1 == v2)
    }
}

impl fmt::Debug for HashTable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_map().entries(self.iter()).finish()
    }
}

/// The elements of a [`HashTable`] in order.
#[derive(Clone)]
pub struct Iter<'a> {
    t: &'a HashTable,
    i: u32,
    end: u32,
}

impl<'a> Iterator for Iter<'a> {
    type Item = (&'a ArrayKey, &'a Value);

    #[inline(always)]
    fn next(&mut self) -> Option<Self::Item> {
        let t = self.t;
        // SAFETY: indices below `used` are initialised elements.
        unsafe {
            if t.is_packed() {
                while self.i < self.end {
                    let i = self.i;
                    self.i = i + 1;
                    if let Some(v) = (*t.slots().add(i as usize)).as_opt() {
                        return Some((int_key(i), v));
                    }
                }
            } else {
                while self.i < self.end {
                    let b = &*t.bucket(self.i);
                    self.i += 1;
                    if let Some(v) = b.val.as_opt() {
                        return Some((&b.key, v));
                    }
                }
            }
        }
        None
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        (0, Some((self.end - self.i) as usize))
    }
}

impl DoubleEndedIterator for Iter<'_> {
    fn next_back(&mut self) -> Option<Self::Item> {
        while self.i < self.end {
            self.end -= 1;
            if let Some(e) = self.t.elem(self.end) {
                return Some(e);
            }
        }
        None
    }
}

impl fmt::Debug for Iter<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Iter({}..{})", self.i, self.end)
    }
}

impl<'a> IntoIterator for &'a HashTable {
    type Item = (&'a ArrayKey, &'a Value);
    type IntoIter = Iter<'a>;
    #[inline(always)]
    fn into_iter(self) -> Iter<'a> {
        self.iter()
    }
}

/// The values of a [`HashTable`] in order: a pointer stepping over the
/// elements, 16 bytes at a time in a list and 32 in a hash.
#[derive(Clone)]
pub struct Values<'a> {
    cur: *const u8,
    end: *const u8,
    step: usize,
    life: PhantomData<&'a HashTable>,
}

impl<'a> Iterator for Values<'a> {
    type Item = &'a Value;

    #[inline(always)]
    fn next(&mut self) -> Option<&'a Value> {
        while self.cur != self.end {
            // SAFETY: an initialised element; its value is its first field.
            let v = unsafe { (*self.cur.cast::<Value>()).as_opt() };
            // SAFETY: at most one past the last element.
            self.cur = unsafe { self.cur.add(self.step) };
            if let Some(v) = v {
                return Some(v);
            }
        }
        None
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        (0, Some((self.end as usize - self.cur as usize) / self.step))
    }
}

impl DoubleEndedIterator for Values<'_> {
    fn next_back(&mut self) -> Option<Self::Item> {
        while self.cur != self.end {
            // SAFETY: the element before `end` is initialised.
            unsafe {
                self.end = self.end.sub(self.step);
                if let Some(v) = (*self.end.cast::<Value>()).as_opt() {
                    return Some(v);
                }
            }
        }
        None
    }
}

impl fmt::Debug for Values<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Values({} left)",
            (self.end as usize - self.cur as usize) / self.step
        )
    }
}

/// The elements of a consumed [`HashTable`].
pub struct IntoIter {
    t: HashTable,
    i: u32,
}

impl Iterator for IntoIter {
    type Item = (ArrayKey, Value);
    fn next(&mut self) -> Option<(ArrayKey, Value)> {
        while self.i < self.t.used {
            let i = self.i;
            self.i += 1;
            // SAFETY: `i` is below `used`; the value is taken out, leaving
            // a hole the table's drop skips, and the key with it.
            unsafe {
                if self.t.is_packed() {
                    let slot = &mut *self.t.slots().add(i as usize);
                    if !slot.is_undef() {
                        return Some((ArrayKey::Int(i64::from(i)), slot.take_undef()));
                    }
                } else {
                    let b = self.t.bucket(i);
                    if !(*b).val.is_undef() {
                        let v = (*b).val.take_keep_u2();
                        let key = ptr::read(&raw const (*b).key);
                        *b_key(b) = 0;
                        return Some((key, v));
                    }
                }
            }
        }
        None
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (0, Some((self.t.used - self.i) as usize))
    }
}

impl fmt::Debug for IntoIter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "IntoIter({}..{})", self.i, self.t.used)
    }
}

impl IntoIterator for HashTable {
    type Item = (ArrayKey, Value);
    type IntoIter = IntoIter;
    fn into_iter(self) -> IntoIter {
        IntoIter { t: self, i: 0 }
    }
}

// ---------------------------------------------------------------------------
// ZArray
// ---------------------------------------------------------------------------

/// `zend_array`: the count and `GC_INFO`, then the table.
#[repr(C)]
pub(crate) struct ArrBox {
    count: Cell<u32>,
    /// `GC_INFO`: the root-buffer slot + 1 while buffered, else 0; the
    /// top bit says a [`WeakZArray`] watches the array ([`ZArray::watch`]).
    gc: Cell<u32>,
    table: HashTable,
}

const _: () = assert!(size_of::<ArrBox>() == 48);

/// The bit of an array's `GC_INFO` word that says it is watched.
const WATCHED: u32 = 1 << 31;

thread_local! {
    /// The watched arrays' blocks.
    static WATCHED_BLOCKS: std::cell::RefCell<std::collections::HashSet<usize>> =
        std::cell::RefCell::new(std::collections::HashSet::new());
}

/// The table every empty [`ZArray`] reads (`zend_empty_array`).
struct EmptyTable(HashTable);
// SAFETY: it is never written: `make_mut` allocates before it hands out a
// writable table.
unsafe impl Sync for EmptyTable {}
static EMPTY: EmptyTable = EmptyTable(HashTable::new());

/// The handle of the empty array: not an address, and odd, which is how a
/// handle says "not counted" (as a string handle does).
const EMPTY_HANDLE: usize = 1;

/// Tag bit on an immutable persistent `ArrBox` pointer (`IS_ARRAY_IMMUTABLE`):
/// `addr & 3 == 2`, so `Value::Array` automatically sets `type_flags = 0`
/// (`IS_TYPE_REFCOUNTED = 0`, `IS_TYPE_COLLECTABLE = 0`), skipping all
/// refcount traffic, `free_array_with`, and GC root checks.
const IMMUTABLE_TAG: usize = 2;

/// A PHP array value (`zend_array*`): a counted handle to a [`HashTable`],
/// copied on write. The empty array and immutable opcache arrays carry a low
/// tag bit (`addr & 3 != 0`) and are never counted.
///
/// Not `Send` or `Sync`: the count is not atomic.
#[repr(transparent)]
pub struct ZArray(NonNull<ArrBox>);

const _: () = assert!(
    size_of::<ZArray>() == size_of::<usize>() && size_of::<Option<ZArray>>() == size_of::<usize>()
);

impl ZArray {
    /// The empty array: nothing is allocated.
    #[inline(always)]
    #[must_use]
    pub const fn new() -> ZArray {
        // SAFETY: not null.
        ZArray(unsafe { NonNull::new_unchecked(ptr::without_provenance_mut(EMPTY_HANDLE)) })
    }

    #[inline(always)]
    pub fn is_empty_handle(&self) -> bool {
        self.0.as_ptr().addr() == EMPTY_HANDLE
    }

    /// Whether this handle points to an immutable persistent array (`addr & 2 != 0`).
    #[inline(always)]
    #[must_use]
    pub fn is_immutable(&self) -> bool {
        self.0.as_ptr().addr() & IMMUTABLE_TAG != 0
    }

    /// Whether this handle is uncounted (either the empty sentinel or an
    /// immutable persistent array: `addr & 3 != 0`).
    #[inline(always)]
    #[must_use]
    pub fn is_uncounted(&self) -> bool {
        self.0.as_ptr().addr() & 3 != 0
    }

    /// The untagged `ArrBox` pointer (valid only when `!self.is_empty_handle()`).
    #[inline(always)]
    fn box_ptr(&self) -> *mut ArrBox {
        self.0.as_ptr().map_addr(|a| a & !IMMUTABLE_TAG)
    }

    #[inline]
    fn boxed(table: HashTable) -> ZArray {
        let b = arr_box_uninit();
        // SAFETY: a fresh block of `ArrBox`'s layout, written whole.
        unsafe {
            b.as_ptr().write(ArrBox {
                count: Cell::new(1),
                gc: Cell::new(0),
                table,
            });
        }
        ZArray(b)
    }

    /// A new array holding `table`, even an empty one (`array_init`):
    /// php-src returns the shared empty array (`ZVAL_EMPTY_ARRAY`, here
    /// [`ZArray::new`]) only where its code says so, and a script sees the
    /// difference (`debug_zval_dump()` prints `interned` for one and a
    /// refcount for the other).
    #[inline]
    #[must_use]
    pub fn from_table(table: HashTable) -> ZArray {
        ZArray::boxed(table)
    }

    /// `array_init`: a new empty array, not the shared one.
    #[inline]
    #[must_use]
    pub fn init() -> ZArray {
        ZArray::boxed(HashTable::new())
    }

    /// `zend_new_array(size)`: allocates a fresh unshared (`refcount == 1`)
    /// mutable array with the requested size hint (and mixed/packed layout),
    /// for `ZEND_INIT_ARRAY` so adding the first element never triggers
    /// `ZArray::separate` and preserves the compile-time size hint.
    #[inline]
    #[must_use]
    pub fn new_mutable(size: usize, mixed: bool) -> ZArray {
        let table = if mixed {
            HashTable::with_capacity_mixed(size)
        } else {
            HashTable::with_capacity(size)
        };
        ZArray::boxed(table)
    }

    /// Creates a mutable packed array copied from `src` in a single allocation
    /// (for `ZEND_RECV_VARIADIC` and packed slice copies).
    #[inline]
    #[must_use]
    pub fn from_value_slice(src: &[Value]) -> ZArray {
        let len = src.len();
        if len == 0 {
            return ZArray::new();
        }
        let mut t = HashTable::packed_with_room(len);
        // SAFETY: the table has room for `len` elements.
        unsafe {
            let dst = t.slots();
            for (i, v) in src.iter().enumerate() {
                dst.add(i).write(v.clone());
            }
            #[allow(clippy::cast_possible_truncation)]
            let n = len as u32;
            t.used = n;
            t.count = n;
            t.next_free = i64::from(n);
        }
        ZArray::boxed(t)
    }

    /// A new empty array that will hold about `n` elements
    /// (`array_init_size`), even for `n` 0.
    #[inline]
    #[must_use]
    pub fn with_capacity(n: usize) -> ZArray {
        ZArray::boxed(HashTable::with_capacity(n))
    }

    /// A list of `values` (keys 0, 1, 2 ...).
    #[inline]
    #[must_use]
    pub fn from_values(values: impl IntoIterator<Item = Value>) -> ZArray {
        let it = values.into_iter();
        let n = it.size_hint().0;
        ZArray::from_table(fill_packed(n, it))
    }

    /// A list of `values`, `n` of them.
    #[inline]
    #[must_use]
    pub fn from_list_sized(n: usize, values: impl IntoIterator<Item = Value>) -> ZArray {
        ZArray::from_table(fill_packed(n, values.into_iter()))
    }

    /// A list of `n` copies of `v` (`n` below 2^31): its count is raised
    /// once, by `n`.
    #[must_use]
    pub fn from_repeated(n: usize, v: &Value) -> ZArray {
        ZArray::from_table(fill_repeated(n, v))
    }

    /// An array of `pairs`, a later pair replacing an earlier one with the
    /// same key.
    #[must_use]
    pub fn from_pairs<K: Into<ArrayKey>>(pairs: impl IntoIterator<Item = (K, Value)>) -> ZArray {
        let it = pairs.into_iter();
        let mut t = HashTable::with_capacity(it.size_hint().0);
        for (k, v) in it {
            t.insert(k, v);
        }
        ZArray::from_table(t)
    }

    /// The table.
    #[inline(always)]
    #[must_use]
    pub fn table(&self) -> &HashTable {
        if self.is_empty_handle() {
            &EMPTY.0
        } else {
            // SAFETY: the block lives while a handle does (`box_ptr` clears `IMMUTABLE_TAG`).
            unsafe { &(*self.box_ptr()).table }
        }
    }

    /// The table, writable: this handle becomes its only holder
    /// (`SEPARATE_ARRAY`).
    #[inline(always)]
    pub fn make_mut(&mut self) -> &mut HashTable {
        // SAFETY: after this the block is ours alone (`!is_uncounted()` proves
        // `self.0` is an untagged mutable `ArrBox`).
        unsafe {
            if !self.is_uncounted() && (*self.0.as_ptr()).count.get() == 1 {
                let t = &mut (*self.0.as_ptr()).table;
                t.flags &= !IMMUTABLE_LEAF;
                t
            } else {
                self.separate()
            }
        }
    }

    /// Marks this array with `IMMUTABLE_LEAF` when it is a non-empty,
    /// hole-free array with static keys, no active iterators or reset index,
    /// and zero refcounted element values (enabling C's `IS_ARRAY_IMMUTABLE`
    /// zero-walk `memcpy` in `dup_into` and `free_array_with`). Any mutable
    /// access clears the bit.
    pub fn try_mark_immutable_leaf(&self) {
        if self.is_uncounted() {
            return;
        }
        // SAFETY: live non-empty mutable `ArrBox`, single-threaded.
        unsafe {
            let t = &mut (*self.0.as_ptr()).table;
            if t.count == 0
                || t.used != t.count
                || t.flags & STATIC_KEYS == 0
                || t.flags & (ITER_MASK | INDEX_RESET | IMMUTABLE_LEAF) != 0
            {
                return;
            }
            if t.flags & PACKED != 0 {
                let slots = t.slots();
                for i in 0..t.used {
                    if (*slots.add(i as usize)).is_refcounted() {
                        return;
                    }
                }
            } else {
                for i in 0..t.used {
                    if (*t.bucket(i)).val.is_refcounted() {
                        return;
                    }
                }
            }
            t.flags |= IMMUTABLE_LEAF;
        }
    }

    /// Recursively converts a constant/literal array (including nested arrays
    /// and counted strings) into a permanently allocated, uncounted
    /// `IS_ARRAY_IMMUTABLE` handle (`IMMUTABLE_TAG` + `IMMUTABLE_LEAF` +
    /// `STATIC_KEYS`). Returns `None` if any descendant holds a non-constant
    /// value (`Object`, `Resource`, `Reference`) or exceeds recursion depth.
    ///
    /// Callers in the VM should wrap this in `php_memlimit::persistent` so
    /// cached script arrays are not billed to per-request `memory_limit`.
    #[must_use]
    pub fn to_immutable_persistent(&self) -> Option<ZArray> {
        self.to_immutable_persistent_depth(0)
    }

    fn to_immutable_persistent_depth(&self, depth: u32) -> Option<ZArray> {
        if depth > 64 {
            return None;
        }
        if self.is_empty_handle() || self.is_immutable() {
            return Some(self.clone());
        }
        let src = self.table();
        if src.is_empty() {
            return Some(ZArray::new());
        }
        // Quick pre-check: reject non-constant values before allocating.
        for (_, v) in src.iter() {
            if matches!(
                v.kind(),
                Kind::Object(_) | Kind::Resource(_) | Kind::Reference(_)
            ) {
                return None;
            }
        }
        let mut out = if src.is_packed() && src.used == src.count {
            let mut t = HashTable::new();
            t.packed_resize(size_for(src.count as usize));
            for (_, v) in src.iter() {
                let pv = Self::persist_value(v, depth + 1)?;
                let _ = t.push(pv);
            }
            t
        } else {
            let mut t = HashTable::with_capacity_mixed(src.count as usize);
            for (k, v) in src.iter() {
                let pv = Self::persist_value(v, depth + 1)?;
                match k.kind() {
                    KeyRef::Int(i) => {
                        t.insert_int(*i, pv);
                    }
                    KeyRef::Str(s) => {
                        let pk = if s.is_counted() {
                            let interned = ZStr::intern_permanent(s.as_bytes());
                            if s.is_valid_utf8() {
                                interned.mark_valid_utf8();
                            }
                            interned
                        } else {
                            s.clone()
                        };
                        t.insert_str_raw(pk, pv);
                    }
                }
            }
            t
        };
        debug_assert_eq!(out.used, out.count);
        debug_assert!(out.flags & STATIC_KEYS != 0);
        out.flags |= IMMUTABLE_LEAF;
        let b = arr_box_uninit();
        // SAFETY: a fresh block of `ArrBox`'s layout, written whole.
        unsafe {
            b.as_ptr().write(ArrBox {
                count: Cell::new(2),
                gc: Cell::new(0),
                table: out,
            });
        }
        let raw = b.as_ptr();
        // SAFETY: `raw` is 8-byte aligned and non-null, so `addr | IMMUTABLE_TAG` is non-null.
        let tagged = unsafe { NonNull::new_unchecked(raw.map_addr(|a| a | IMMUTABLE_TAG)) };
        Some(ZArray(tagged))
    }

    fn persist_value(v: &Value, depth: u32) -> Option<Value> {
        match v.kind() {
            Kind::Undef => Some(Value::UNDEF),
            Kind::Null => Some(Value::Null),
            Kind::Bool(b) => Some(Value::Bool(*b)),
            Kind::Int(i) => Some(Value::Int(*i)),
            Kind::Float(f) => Some(Value::Float(*f)),
            Kind::Str(s) => {
                if s.is_counted() {
                    let interned = ZStr::intern_permanent(s.as_bytes());
                    if s.is_valid_utf8() {
                        interned.mark_valid_utf8();
                    }
                    Some(Value::Str(interned))
                } else {
                    Some(Value::Str(s.clone()))
                }
            }
            Kind::Array(a) => a.to_immutable_persistent_depth(depth).map(Value::Array),
            Kind::Object(_) | Kind::Resource(_) | Kind::Reference(_) => None,
        }
    }

    /// `zend_hash_iterator_del(id)` of an iterator registered with this
    /// array's table: the table's iterator count is lowered in place,
    /// whoever else holds the table, as php-src lowers `nIteratorsCount`
    /// of a shared `HashTable` (separating it would copy the whole array
    /// to change one counter). An iterator of another table is released
    /// and no count changes ([`HashTable::iterator_del`]).
    pub fn iterator_del_in_place(&self, id: IterId) {
        if self.is_uncounted() {
            iterator_del(id);
            return;
        }
        // SAFETY: the block lives while this handle does. The VM is single
        // threaded and the other handles of a shared table hold the block
        // by pointer: no reference into the table is live while its
        // iterator count (and the global iterator table, which is not in
        // the block) is updated; nothing else of the table is touched.
        unsafe { (*self.0.as_ptr()).table.iterator_del(id) }
    }

    /// Zero-call fast path for unique mutable access: if this handle is the
    /// sole mutable owner (`!empty && !immutable && refcount == 1`), clears
    /// `IMMUTABLE_LEAF` (since the caller may write a refcounted element) and
    /// returns `&mut HashTable` without any separation call.
    #[inline(always)]
    pub fn table_mut_if_unique(&mut self) -> Option<&mut HashTable> {
        if self.is_empty_handle() || self.is_immutable() {
            return None;
        }
        // SAFETY: live non-empty mutable `ArrBox`.
        unsafe {
            let b = self.0.as_ptr();
            if (*b).count.get() != 1 {
                return None;
            }
            (*b).table.flags &= !IMMUTABLE_LEAF;
            Some(&mut (*b).table)
        }
    }

    #[inline(never)]
    fn separate(&mut self) -> &mut HashTable {
        if unexpected(self.is_empty_handle()) {
            // The empty array's first write (`$a = []; $a[] = 1;`, a null
            // container made an array on a write): a new table
            // (`zend_array_dup` of an empty source), with nothing to copy
            // and no iterator to carry over (the shared empty table has
            // none). The empty handle owns nothing, so overwrite directly
            // without running `Drop`.
            let new = ZArray::boxed(HashTable::new());
            self.0 = new.0;
            std::mem::forget(new);
            // SAFETY: just allocated, count 1.
            return unsafe { &mut (*self.0.as_ptr()).table };
        }
        let src = self.table();
        // `zend_array_dup`: the array's block first, the table copied into
        // it in place.
        let b = arr_box_uninit();
        let p = b.as_ptr();
        // SAFETY: every field of the block is written before it is assumed
        // initialised; `dup_into` writes the whole table.
        let new = unsafe {
            (&raw mut (*p).count).write(Cell::new(1));
            (&raw mut (*p).gc).write(Cell::new(0));
            src.dup_into(&raw mut (*p).table);
            ZArray(b)
        };
        if unexpected(src.has_iterators()) {
            let squeezed = !src.is_packed() && !src.is_without_holes();
            // SAFETY: just allocated, count 1.
            src.dup_iterators(unsafe { &mut (*new.0.as_ptr()).table }, squeezed);
        }
        // SAFETY: `separate` is called only when `is_immutable()` or `count >= 2`,
        // so decrementing a mutable old handle can never reach 0.
        unsafe {
            if !self.is_immutable() {
                let c = &(*self.0.as_ptr()).count;
                c.set(c.get() - 1);
            }
            self.0 = new.0;
            std::mem::forget(new);
            &mut (*self.0.as_ptr()).table
        }
    }

    /// `zend_symtable_to_proptable` as `convert_to_object` uses it: an
    /// array whose keys are all strings becomes the object's property table
    /// itself (`GC_ADDREF`), an immutable one a copy of it
    /// (`zend_array_dup`); a list, or an array with an integer key, is
    /// converted into a new table, the integer keys becoming strings and a
    /// reference only the array holds its value.
    #[must_use]
    pub fn symtable_to_proptable(&self) -> ZArray {
        let t = self.table();
        if !t.is_packed_initialized() && t.has_string_keys_only(false) {
            return if self.is_uncounted() {
                ZArray::from_table(t.clone())
            } else {
                self.clone()
            };
        }
        let mut out = HashTable::with_capacity_mixed(t.len());
        for (k, v) in t {
            let v = match v.kind() {
                Kind::Reference(r) if r.refcount() == 1 => r.get(),
                _ => v.clone(),
            };
            match k.kind() {
                KeyRef::Int(i) => out.insert_str_raw(ZStr::from_long(*i), v),
                KeyRef::Str(s) => out.insert_str_raw(s.clone(), v),
            };
        }
        ZArray::from_table(out)
    }

    /// `GC_REFCOUNT`; 2 for uncounted (empty or immutable) arrays, which are
    /// never written in place.
    #[inline]
    #[must_use]
    pub fn refcount(&self) -> u32 {
        if self.is_uncounted() {
            2
        } else {
            // SAFETY: the block lives while a handle does.
            unsafe { (*self.0.as_ptr()).count.get() }
        }
    }

    /// Whether the two handles are the same array object.
    #[inline(always)]
    #[must_use]
    pub fn ptr_eq(a: &ZArray, b: &ZArray) -> bool {
        a.0 == b.0
    }

    /// The array's identity: the address of its table, which is what
    /// `std::ptr::from_ref` of the dereferenced array gives too, so that a
    /// recursion guard keyed by either finds the other. Every empty array
    /// has the shared empty table's address.
    #[inline(always)]
    #[must_use]
    pub fn addr(&self) -> usize {
        std::ptr::from_ref(self.table()) as usize
    }

    /// `GC_INFO` of the empty array: it is immutable and never buffered.
    pub const GC_IMMUTABLE: u32 = u32::MAX;

    /// The handle word of the empty array: odd, unlike every block's
    /// address, and never read through.
    pub const EMPTY_HANDLE: usize = EMPTY_HANDLE;

    /// The offset of the table in an array's block, after its 32-bit
    /// count and `GC_INFO` (`zend_array`).
    pub const TABLE_OFFSET: usize = std::mem::offset_of!(ArrBox, table);

    /// The offset of `GC_INFO` in an array's block, which the JIT tests.
    pub const GC_ROOT_OFFSET: usize = std::mem::offset_of!(ArrBox, gc);

    /// Whether a refcounted (non-empty) `ZArray` whose `ArrBox` pointer is
    /// `block` needs no GC root buffering when decremented while shared
    /// (already buffered, or empty: the shared `zend_empty_array` is
    /// immutable in php-src). An `IMMUTABLE_LEAF` table is buffered like
    /// any other: it is our flag, and php-src's literal arrays are
    /// refcounted and collectable unless opcache made them immutable.
    ///
    /// # Safety
    /// `block` points to a live heap `ArrBox` (never the static empty handle).
    #[inline(always)]
    pub unsafe fn block_skip_gc_root(block: *const u32) -> bool {
        // SAFETY: `count` is at offset 0 of `ArrBox`.
        let b = unsafe { &*block.cast::<ArrBox>() };
        (b.gc.get() & !WATCHED != 0) || b.table.count == 0
    }

    /// `GC_INFO`: the array's root-buffer slot + 1, 0 while it is not
    /// buffered, [`GC_IMMUTABLE`](Self::GC_IMMUTABLE) for uncounted arrays.
    #[inline(always)]
    #[must_use]
    pub fn gc_root_mark(&self) -> u32 {
        if self.is_uncounted() {
            ZArray::GC_IMMUTABLE
        } else {
            // SAFETY: the block lives while a handle does.
            unsafe { (*self.0.as_ptr()).gc.get() & !WATCHED }
        }
    }

    /// The block, as the root buffer records it.
    #[inline(always)]
    pub(crate) fn block(&self) -> *const ArrBox {
        self.box_ptr()
    }

    /// A new handle to the buffered array at `p` (`GC_ADDREF`).
    ///
    /// # Safety
    ///
    /// `p` is the block of a live array (not the empty array).
    #[inline]
    pub(crate) unsafe fn from_block(p: *const ArrBox) -> ZArray {
        // SAFETY: the caller's.
        unsafe {
            let c = &(*p).count;
            c.set(c.get() + 1);
            ZArray(NonNull::new_unchecked(p.cast_mut()))
        }
    }

    /// Sets `GC_INFO` of the array at `p`.
    ///
    /// # Safety
    ///
    /// `p` is the block of a live array (not the empty array).
    #[inline]
    pub(crate) unsafe fn set_block_mark(p: *const ArrBox, mark: u32) {
        // SAFETY: the caller's; only a `Cell` is written.
        unsafe {
            let gc = &(*p).gc;
            gc.set((gc.get() & WATCHED) | mark);
        }
    }

    /// The identity of this array, which does not keep it alive.
    #[must_use]
    pub fn downgrade(&self) -> WeakZArray {
        WeakZArray(self.addr())
    }

    /// A weak handle that knows whether the array is still alive
    /// ([`WeakZArray::is_alive`], [`WeakZArray::upgrade`]): the array is
    /// watched until it is freed. The empty array is never freed.
    #[must_use]
    pub fn watch(&self) -> WeakZArray {
        if !self.is_uncounted() {
            // SAFETY: the block lives while a handle does.
            unsafe {
                let gc = &(*self.0.as_ptr()).gc;
                if gc.get() & WATCHED == 0 {
                    gc.set(gc.get() | WATCHED);
                    let _ = WATCHED_BLOCKS
                        .try_with(|w| w.borrow_mut().insert(self.0.as_ptr() as usize));
                }
            }
        }
        WeakZArray(self.addr())
    }

    /// `HT_HASH_RESET` of the table while it is being sorted from a copy
    /// (`zend_hash_sort_internal`): key lookups find nothing, iteration
    /// still sees the elements, a copy of the table is whole. Lists, which
    /// have no index, are left alone.
    ///
    /// # Safety
    ///
    /// No borrow into the table is alive, and the table is not written
    /// before [`index_restore`](Self::index_restore) or until it is freed
    /// (the caller holds a second handle, so a write separates it).
    pub unsafe fn index_reset(&self) {
        if self.is_uncounted() {
            return;
        }
        // SAFETY: the caller's; the heads are plain words of the block.
        unsafe {
            let t = &mut (*self.0.as_ptr()).table;
            if t.is_packed() || t.cap == 0 {
                return;
            }
            ptr::write_bytes(
                t.data.as_ptr().sub(t.cap as usize * 4),
                0xff,
                t.cap as usize * 4,
            );
            t.flags = (t.flags & !IMMUTABLE_LEAF) | INDEX_RESET;
        }
    }

    /// Relinks a table [`index_reset`](Self::index_reset) left.
    ///
    /// # Safety
    ///
    /// As for [`index_reset`](Self::index_reset).
    pub unsafe fn index_restore(&self) {
        if self.is_uncounted() {
            return;
        }
        // SAFETY: the caller's; the heads are empty, which `rechain` needs.
        unsafe {
            let t = &mut (*self.0.as_ptr()).table;
            if t.flags & INDEX_RESET != 0 {
                t.flags &= !INDEX_RESET;
                t.rechain();
            }
        }
    }

    /// The table, writable where it is, whoever else holds the array;
    /// `None` for an uncounted (empty or immutable) one. A walk by
    /// reference writes an array others share as long as its iterator is
    /// attached to it: php-src's `zend_hash_iterator_pos_ex` separates only
    /// an array the iterator knows nothing of.
    ///
    /// # Safety
    /// No borrow of the table through another handle of the array is
    /// alive, and none is taken while the returned one is.
    #[inline(always)]
    #[allow(clippy::inline_always)]
    #[must_use]
    pub unsafe fn table_mut_shared(&mut self) -> Option<&mut HashTable> {
        if self.is_uncounted() {
            return None;
        }
        // SAFETY: a counted handle's block is live; the caller's rule
        // makes this the only borrow of its table.
        let t = unsafe { &mut (*self.0.as_ptr()).table };
        t.flags &= !IMMUTABLE_LEAF;
        Some(t)
    }

    /// The table a walk by reference with iterator `id` writes
    /// (`zend_hash_iterator_pos_ex`): where it is, whoever else holds the
    /// array, when the iterator is attached to it or has a copy registered
    /// for it; else this handle's own (`SEPARATE_ARRAY`), which
    /// [`HashTable::iterator_pos`] then attaches the iterator to.
    ///
    /// # Safety
    /// As [`Self::table_mut_shared`].
    pub unsafe fn walk_table_mut(&mut self, id: IterId) -> &mut HashTable {
        if !self.is_uncounted() {
            // SAFETY: a counted handle's block is live; the caller's rule
            // makes this the only borrow of its table.
            let t = unsafe { &mut (*self.0.as_ptr()).table };
            if t.iterator_knows(id) {
                t.flags &= !IMMUTABLE_LEAF;
                return t;
            }
        }
        self.make_mut()
    }

    /// The table, writable, if this handle is its only one (`Rc::get_mut`):
    /// never for uncounted (empty or immutable) arrays.
    #[inline(always)]
    #[must_use]
    pub fn get_mut_unshared(&mut self) -> Option<&mut HashTable> {
        // SAFETY: a block whose count is 1 is this handle's alone.
        unsafe {
            if !self.is_uncounted() && (*self.0.as_ptr()).count.get() == 1 {
                let t = &mut (*self.0.as_ptr()).table;
                t.flags &= !IMMUTABLE_LEAF;
                Some(t)
            } else {
                None
            }
        }
    }

    /// Whether this is the shared empty array that nothing has written.
    #[inline(always)]
    #[must_use]
    pub fn is_untouched(&self) -> bool {
        self.is_empty_handle()
    }

    /// An empty list with room for `n` elements, allocated now.
    #[must_use]
    pub fn packed_sized(n: usize) -> ZArray {
        let mut t = HashTable::new();
        if n > 0 {
            t.packed_resize(size_for(n));
        }
        ZArray::boxed(t)
    }

    /// An empty hash with room for `n` elements (allocated by the first).
    #[must_use]
    pub fn mixed_sized(n: usize) -> ZArray {
        ZArray::boxed(HashTable::with_capacity_mixed(n))
    }

    /// Runs `f` on every element that is counted and can hold a possible
    /// cycle (an array, an object or a reference).
    pub fn for_each_counted<'a>(&'a self, mut f: impl FnMut(&'a Value)) {
        for v in self.table().values() {
            if v.ty_in(crate::tymask::ARRAY | crate::tymask::OBJECT | crate::tymask::REFERENCE) {
                f(v);
            }
        }
    }

    /// Takes the table's contents out, leaving it empty, whatever its
    /// count (the collector empties a garbage array: `zend_hash_destroy`).
    ///
    /// # Safety
    ///
    /// Nothing else reads or writes the table meanwhile, and no borrow
    /// into it is alive.
    #[must_use]
    pub unsafe fn gc_take_contents(&self) -> HashTable {
        if self.is_uncounted() {
            return HashTable::new();
        }
        // SAFETY: the caller's.
        unsafe { (*self.0.as_ptr()).table.take_contents() }
    }

    /// Makes the array contain itself: the element `path` leads to becomes
    /// a handle to this very array, written in place with no separation.
    ///
    /// This is what `$t = &$a; $a[] = $t;` does in php-src: the container is
    /// tested for sharing before the value's count is raised, so it is not
    /// separated and ends up holding itself (a cycle only the collector
    /// frees). The caller has already stored the element; each step of
    /// `path` is the key of an element, or `None` for the last element (the
    /// one `[]` appended). Arrays on the way down are separated as usual.
    ///
    /// Returns `None`, storing nothing, when the path leads nowhere.
    pub fn store_self_at(&mut self, path: &[Option<ArrayKey>]) -> Option<()> {
        if self.is_uncounted() {
            return None;
        }
        let (last, down) = path.split_last()?;
        // SAFETY: the block lives while this handle does. The table is
        // written while other handles to it may exist: that is the point.
        let mut table = unsafe { &mut (*self.0.as_ptr()).table };
        table.flags &= !IMMUTABLE_LEAF;
        for step in down {
            let slot = match step {
                Some(k) => table.get_mut(k)?,
                None => table.last_mut()?,
            };
            table = match slot.ty() {
                ty::ARRAY => slot.as_array_mut()?,
                ty::REFERENCE => {
                    let KindMut::Reference(r) = slot.kind_mut() else {
                        return None;
                    };
                    // SAFETY: nothing else reads the reference meanwhile.
                    unsafe { &mut *r.as_ptr() }.as_array_mut()?
                }
                _ => return None,
            };
        }
        let slot = match last {
            Some(k) => table.get_mut(k)?,
            None => table.last_mut()?,
        };
        // The old value is dropped after the handle is in place.
        drop(slot.replace(Value::Array(self.clone())));
        Some(())
    }
}

impl Deref for ZArray {
    type Target = HashTable;
    #[inline(always)]
    fn deref(&self) -> &HashTable {
        self.table()
    }
}

impl Clone for ZArray {
    /// `GC_ADDREF`, or nothing for uncounted (empty or immutable) arrays.
    #[inline(always)]
    fn clone(&self) -> ZArray {
        if !self.is_uncounted() {
            // SAFETY: the block lives while a handle does.
            let c = unsafe { &(*self.0.as_ptr()).count };
            debug_assert!(c.get() != u32::MAX, "array refcount overflow");
            c.set(c.get().wrapping_add(1));
        }
        ZArray(self.0)
    }
}

impl Drop for ZArray {
    /// `GC_DELREF` and `zend_array_destroy` at zero.
    #[inline(always)]
    fn drop(&mut self) {
        if !self.is_uncounted() {
            // SAFETY: the block lives while a handle does.
            let c = unsafe { &(*self.0.as_ptr()).count };
            let n = c.get() - 1;
            c.set(n);
            if n == 0 {
                free_array(self.0);
            }
        }
    }
}

/// The engine's part of `i_zval_ptr_dtor` for the elements of an array
/// being destroyed (`zend_array_destroy`): what is done with a counted
/// array, object or reference element, `gc_check_possible_root` included.
/// The destroy loop does the `Z_REFCOUNTED` test and releases strings and
/// resources itself; each method gets the element's handle, read out of
/// its slot (no move of the 16-byte value), and owns it.
///
/// Implemented by zero-sized types whose methods are `#[inline(always)]`:
/// the destroy loop is monomorphised per implementation, so the hook is
/// inlined into it as `i_zval_ptr_dtor` is in C, never a call per element.
/// A nested array whose last handle this is goes back through
/// [`ZArray::release_last_with`] with the same hook (the destroy itself is
/// out of line, so the recursion is a call per nested array, as
/// `rc_dtor_func` → `zend_array_destroy` is).
pub trait ElementRelease {
    /// Whether releasing a shared (`refcount > 1`) nested array should buffer
    /// it as a possible cyclic GC root (`gc_check_possible_root`).
    const BUFFER_ARRAY_ROOTS: bool = false;
    /// Optional hook called when visiting a counted array element (no-op in
    /// production implementations; used by tests to observe traversal order).
    #[inline(always)]
    #[allow(clippy::inline_always)]
    fn on_array_visit() {}
    /// An object element whose last handle is being released (`refcount == 1`).
    fn release_object(o: crate::Obj);
    /// A shared object element whose refcount was already decremented from
    /// `>= 2` to `>= 1` (`gc_check_possible_root`).
    #[inline(always)]
    #[allow(clippy::inline_always)]
    fn release_shared_object(_o: &crate::Obj) {}
    /// A reference element whose last handle is being released (`refcount == 1`).
    fn release_reference(r: crate::PhpRef);
    /// A shared reference element whose refcount was already decremented from
    /// `>= 2` to `>= 1` (`gc_check_possible_root`).
    #[inline(always)]
    #[allow(clippy::inline_always)]
    fn release_shared_reference(r: &crate::PhpRef) {
        r.check_possible_root();
    }
}

/// [`ElementRelease`] as dropping does it (`Drop` of the last handle of an
/// array): no root buffering beyond what the handles' own releases do.
#[derive(Debug)]
pub struct PlainRelease;

impl ElementRelease for PlainRelease {
    #[inline(always)]
    #[allow(clippy::inline_always)] // the body of the destroy loop
    fn release_object(o: crate::Obj) {
        drop(o);
    }
    #[inline(always)]
    #[allow(clippy::inline_always)] // the body of the destroy loop
    fn release_reference(r: crate::PhpRef) {
        drop(r);
    }
}

impl ZArray {
    /// Releases this handle as dropping it does; when it is the last, the
    /// table is destroyed as `zend_array_destroy` does it: out of the root
    /// buffer if it is in it (`GC_REMOVE_FROM_BUFFER`), then
    /// `i_zval_ptr_dtor` of each element in order. An element that is not
    /// counted costs one test; a counted string or resource is released in
    /// place; a counted array, object or reference is handed to `H`, which
    /// owns it and releases it (the collector's root buffering:
    /// `gc_check_possible_root`, or the nested array's own destruction).
    #[inline(always)]
    #[allow(clippy::inline_always)] // a count test in front of the destroy
    pub fn release_last_with<H: ElementRelease>(self) {
        let this = std::mem::ManuallyDrop::new(self);
        if this.is_uncounted() {
            return;
        }
        // SAFETY: the block lives while a handle does.
        let c = unsafe { &(*this.0.as_ptr()).count };
        let n = c.get() - 1;
        c.set(n);
        if n == 0 {
            free_array_with::<H>(this.0);
        }
    }
}

/// `i_zval_ptr_dtor` of the element slot at `slot` (a `zval`; a hole is
/// `IS_UNDEF`) of a table being destroyed, in place. `Z_REFCOUNTED` is the
/// one test (the `type_flags` byte, offset 9); nothing else is done for the
/// rest. A string or resource is `GC_DELREF`'d here (`rc_dtor_func` out of
/// line at zero; neither is collectable); an array, object or reference
/// goes to `H`, inline, with its handle word (offset 0).
///
/// Releases the value in `slot`, following C's `i_zval_ptr_dtor`
/// (`Zend/zend_variables.h`): one refcounted bit test, one refcount
/// decrement, and out-of-line slow paths for last-handle destruction or
/// collectable root buffering so the destroy loops stay compact in L1i.
///
/// # Safety
///
/// `slot` is an initialised element slot, not used again.
#[inline(always)]
unsafe fn release_slot<H: ElementRelease>(slot: *mut u8) {
    // SAFETY: the caller's. Every refcounted handle's heap block starts with
    // its 32-bit refcount at offset 0.
    unsafe {
        let flags = *slot.add(crate::value::TYPE_FLAGS_OFFSET);
        if flags != 0 {
            let rc = slot.cast::<*mut u32>().read();
            let n = (*rc).wrapping_sub(1);
            *rc = n;
            if n == 0 {
                let t = *slot.add(crate::value::TYPE_OFFSET);
                if t == ty::STRING {
                    crate::string::free_block(rc.cast());
                } else if t == ty::ARRAY {
                    H::on_array_visit();
                    free_array_with::<H>(NonNull::new_unchecked(rc.cast::<ArrBox>()));
                } else {
                    release_slot_last_other::<H>(slot, rc);
                }
            } else if flags & crate::value::IS_TYPE_COLLECTABLE != 0 {
                if *slot.add(crate::value::TYPE_OFFSET) == ty::ARRAY {
                    H::on_array_visit();
                    if H::BUFFER_ARRAY_ROOTS {
                        let arr = rc.cast::<ArrBox>();
                        if (*arr).table.count != 0 && unexpected((*arr).gc.get() & !WATCHED == 0) {
                            release_slot_shared_array(NonNull::new_unchecked(arr));
                        }
                    }
                } else {
                    release_slot_shared_other::<H>(slot);
                }
            }
        }
    }
}

/// Out-of-line `gc_possible_root` for an unbuffered shared array element.
#[cold]
#[inline(never)]
unsafe fn release_slot_shared_array(ptr: NonNull<ArrBox>) {
    let a = std::mem::ManuallyDrop::new(ZArray(ptr));
    crate::ref_roots::array_released(&a);
}

/// Out-of-line `gc_possible_root` for a shared object or reference element.
#[cold]
#[inline(never)]
unsafe fn release_slot_shared_other<H: ElementRelease>(slot: *mut u8) {
    // SAFETY: `slot` holds a shared collectable non-array value (object or ref).
    unsafe {
        let t = *slot.add(crate::value::TYPE_OFFSET);
        if t == ty::OBJECT {
            H::release_shared_object(&*slot.cast::<crate::Obj>());
        } else if t == ty::REFERENCE {
            let r = &*slot.cast::<crate::PhpRef>();
            if unexpected(r.gc_mark() == 0) {
                H::release_shared_reference(r);
            }
        }
    }
}

/// Out-of-line `rc_dtor_func` for a non-string, non-array element whose last
/// handle went (object, reference, or resource).
#[cold]
#[inline(never)]
unsafe fn release_slot_last_other<H: ElementRelease>(slot: *mut u8, rc: *mut u32) {
    // SAFETY: `slot` holds a refcounted value whose refcount just reached 0;
    // restore to 1 so typed `Drop`/`release_*` observes the last handle.
    unsafe {
        *rc = 1;
        match *slot.add(crate::value::TYPE_OFFSET) {
            ty::OBJECT => H::release_object(slot.cast::<crate::Obj>().read()),
            ty::REFERENCE => H::release_reference(slot.cast::<crate::PhpRef>().read()),
            _ => crate::value::drop_last(slot),
        }
    }
}

/// `zend_array_destroy` of the block `p`, whose last handle is gone: out
/// of the root buffer only if it is in it (`GC_REMOVE_FROM_BUFFER`; no
/// root bookkeeping otherwise), the elements released in place by
/// [`release_slot`] with the hook `H` inlined, in one loop per storage kind
/// with the packed / static-keys tests hoisted out of it, the data block
/// freed in the same branch (no second test of the kind or the size), then
/// the `ArrBox` (`FREE_HASHTABLE`). Both release paths come here:
/// [`ZArray::release_last_with`] with the engine's root-buffering hook,
/// and `Drop` ([`free_array`]) with [`PlainRelease`].
#[inline(never)]
fn free_array_with<H: ElementRelease>(p: NonNull<ArrBox>) {
    // SAFETY: the last handle is gone; the block came from a `Box` of an
    // `ArrBox`, and nothing else reaches its table. Every element below
    // `used` is initialised and is released once; the data block has the
    // layout of its kind and size. The table is not used after its data is
    // freed, and the `ArrBox` is freed without its `Drop` running again.
    unsafe {
        let b = p.as_ptr();
        // `GC_REMOVE_FROM_BUFFER`: one test of `GC_INFO`, which is 0 unless
        // the array is buffered (or watched).
        let gc = (*b).gc.get();
        if gc != 0 {
            if unexpected(gc & WATCHED != 0) {
                array_unwatch(b);
            }
            let mark = gc & !WATCHED;
            if mark != 0 {
                crate::ref_roots::array_freed(b, mark);
            }
            (*b).gc.set(0);
        }
        let t = &(*b).table;
        let cap = t.cap;
        // `HASH_FLAG_UNINITIALIZED`: no data block, so nothing stored.
        if cap != 0 {
            let data = t.data.as_ptr();
            let used = t.used as usize;
            if t.flags & PACKED != 0 {
                // `arPacked`: zvals only, then `efree(HT_GET_DATA_ADDR)`.
                if t.count != 0 && t.flags & IMMUTABLE_LEAF == 0 {
                    let mut zv = data;
                    let end = data.add(used * 16);
                    while zv != end {
                        release_slot::<H>(zv);
                        zv = zv.add(16);
                    }
                }
                alloc::dealloc(data.sub(8), packed_layout(cap));
            } else {
                if t.count != 0 && t.flags & IMMUTABLE_LEAF == 0 {
                    let mut bk = data;
                    let end = data.add(used * 32);
                    if t.flags & STATIC_KEYS != 0 {
                        // `HT_HAS_STATIC_KEYS_ONLY`: no key is released.
                        while bk != end {
                            release_slot::<H>(bk);
                            bk = bk.add(32);
                        }
                    } else {
                        while bk != end {
                            release_slot::<H>(bk);
                            let kw = *b_key(bk.cast());
                            if kw != 0 && (kw & 3) == 0 {
                                let rc = kw as *mut u32;
                                let c = (*rc).wrapping_sub(1);
                                *rc = c;
                                if unexpected(c == 0) {
                                    crate::string::free_block(rc.cast());
                                }
                            }
                            bk = bk.add(32);
                        }
                    }
                }
                alloc::dealloc(data.sub(cap as usize * 4), hash_layout(cap));
            }
        }
        // `zend_hash_iterators_remove`, after the walk as in C.
        if unexpected(t.flags & ITER_MASK != 0) {
            iterators_remove(t.ident());
        }
        // `FREE_HASHTABLE`: the table's contents are released above.
        alloc::dealloc(b.cast::<u8>(), Layout::new::<ArrBox>());
    }
}

/// [`free_array_with`] of a watched array: no longer watched.
#[cold]
#[inline(never)]
fn array_unwatch(b: *mut ArrBox) {
    let _ = WATCHED_BLOCKS.try_with(|w| w.borrow_mut().remove(&(b as usize)));
}

/// `rc_dtor_func` of an array (`zend_array_destroy`) whose last handle is
/// dropped: [`free_array_with`] with each counted element released as
/// `i_zval_ptr_dtor` does ([`PlainRelease`]). Inline: the call is the
/// one to the out-of-line destroy itself.
#[inline(always)]
#[allow(clippy::inline_always)] // a direct call to the destroy
fn free_array(p: NonNull<ArrBox>) {
    free_array_with::<PlainRelease>(p);
}

impl Default for ZArray {
    fn default() -> ZArray {
        ZArray::new()
    }
}

impl From<HashTable> for ZArray {
    fn from(table: HashTable) -> ZArray {
        ZArray::from_table(table)
    }
}

impl PartialEq for ZArray {
    fn eq(&self, other: &ZArray) -> bool {
        ZArray::ptr_eq(self, other) || self.table() == other.table()
    }
}

impl fmt::Debug for ZArray {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.table().fmt(f)
    }
}

impl FromIterator<Value> for ZArray {
    fn from_iter<I: IntoIterator<Item = Value>>(iter: I) -> ZArray {
        ZArray::from_values(iter)
    }
}

impl<'a> IntoIterator for &'a ZArray {
    type Item = (&'a ArrayKey, &'a Value);
    type IntoIter = Iter<'a>;
    #[inline(always)]
    fn into_iter(self) -> Iter<'a> {
        self.table().iter()
    }
}

/// The identity of an array, without keeping it alive: for recursion
/// guards and caches that must not hold what they describe.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WeakZArray(usize);

impl WeakZArray {
    /// Whether `a` is the array this was taken from (it may since have been
    /// freed and its address reused: this is identity, not liveness).
    #[must_use]
    pub fn is(&self, a: &ZArray) -> bool {
        self.0 == a.addr()
    }

    /// The block of a watched array, from its table's address.
    fn block(&self) -> usize {
        self.0 - std::mem::offset_of!(ArrBox, table)
    }

    /// Whether the array is still alive; only for a handle from
    /// [`ZArray::watch`] (any other says `false`).
    #[must_use]
    pub fn is_alive(&self) -> bool {
        WATCHED_BLOCKS
            .try_with(|w| w.borrow().contains(&self.block()))
            .unwrap_or(false)
    }

    /// A handle to the array if it is still alive (see
    /// [`is_alive`](Self::is_alive)).
    #[must_use]
    pub fn upgrade(&self) -> Option<ZArray> {
        if self.is_alive() {
            // SAFETY: a watched block is alive until it leaves the set.
            Some(unsafe { ZArray::from_block(self.block() as *const ArrBox) })
        } else {
            None
        }
    }
}

/// An array's block, uninitialised: a value's block (`emalloc(sizeof(zend_array))`),
/// freed by `free_array_with`.
#[inline]
fn arr_box_uninit() -> NonNull<ArrBox> {
    let layout = Layout::new::<ArrBox>();
    // SAFETY: `ArrBox` is not zero-sized.
    // (The allocator returns a block aligned for `layout`.)
    #[allow(clippy::cast_ptr_alignment)]
    let p = unsafe { alloc::alloc(layout) }.cast::<ArrBox>();
    match NonNull::new(p) {
        Some(p) => p,
        None => alloc::handle_alloc_error(layout),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A value's `u1.v.type` (offset 8) and `u1.v.type_flags` (offset 9),
    /// as `release_slot` reads them.
    fn type_of(v: &Value) -> (u8, u8) {
        // SAFETY: `Value` is C's 16-byte `zval`.
        unsafe {
            let p = ptr::from_ref(v).cast::<u8>();
            (*p.add(8), *p.add(9))
        }
    }

    /// The type bytes `release_slot` tests are C's (`Zend/zend_types.h`):
    /// `IS_STRING_EX`, `IS_RESOURCE_EX`, `IS_ARRAY_EX`, `IS_OBJECT_EX`,
    /// `IS_REFERENCE_EX`; a scalar, a short string, the empty array and a
    /// hole (`IS_UNDEF`) carry no `IS_TYPE_REFCOUNTED`.
    /// The call-free path of `insert_sym_if_not_ref` answers what the full
    /// one does, for keys of every kind, hits, misses and growth.
    #[test]
    fn insert_sym_if_not_ref_agrees_with_its_full_path() {
        let long = "k".repeat(40);
        let keys = [
            "a",
            "7",
            "-7",
            "-",
            "07",
            "",
            "short",
            "a longer key",
            "a",
            "7",
            &long,
            "ref",
            &long,
            "b",
            "c",
            "d",
            "e",
            "f",
            "g",
            "short",
            "ref",
        ];
        let (mut quick, mut full) = (HashTable::new(), HashTable::new());
        let r = Value::Reference(crate::reference::PhpRef::new(Value::Int(1)));
        for t in [&mut quick, &mut full] {
            t.insert_str_raw(ZStr::new(b"ref"), r.clone());
        }
        for (n, k) in (0i64..).zip(keys) {
            // A new block each time: a long key is found by its content.
            let (s, s2) = (ZStr::new(k.as_bytes()), ZStr::new(k.as_bytes()));
            let a = quick.insert_sym_if_not_ref(&s, true, Value::Int(n));
            let b = full.insert_sym_if_not_ref_slow(&s2, true, Value::Int(n));
            assert_eq!(format!("{a:?}"), format!("{b:?}"), "{k}");
            assert_eq!(quick.count, full.count, "{k}");
        }
        let list = |t: &HashTable| {
            t.iter()
                .map(|(k, v)| format!("{k:?} {v:?}"))
                .collect::<Vec<_>>()
        };
        assert_eq!(list(&quick), list(&full));
    }

    #[test]
    fn type_layout_is_what_free_array_with_tests() {
        let rc = crate::value::IS_TYPE_REFCOUNTED;
        let gc = crate::value::IS_TYPE_COLLECTABLE;
        assert_eq!(
            type_of(&Value::Str(ZStr::from(
                "a counted string that needs a block"
            ))),
            (6, rc)
        );
        assert_eq!(
            type_of(&Value::Resource(crate::Resource::new("test", None))),
            (9, rc)
        );
        assert_eq!(
            type_of(&Value::Array(ZArray::from_values([Value::Int(1)]))),
            (7, rc | gc)
        );
        assert_eq!(
            type_of(&Value::Object(crate::Obj::dummy("X"))),
            (8, rc | gc)
        );
        assert_eq!(
            type_of(&Value::Reference(crate::PhpRef::new(Value::Null))),
            (10, rc | gc)
        );
        assert_eq!(type_of(&Value::Null), (1, 0));
        assert_eq!(type_of(&Value::Bool(false)), (2, 0));
        assert_eq!(type_of(&Value::Bool(true)), (3, 0));
        assert_eq!(type_of(&Value::Int(-1)), (4, 0));
        assert_eq!(type_of(&Value::Float(1.5)), (5, 0));
        assert_eq!(type_of(&Value::Str(ZStr::from("ab"))), (6, 0));
        assert_eq!(type_of(&Value::Array(ZArray::new())), (7, 0));
        assert_eq!(type_of(&Value::UNDEF), (0, 0));
    }

    /// `zend_array_destroy` through `release_last_with`: only counted
    /// arrays, objects and references reach `release`, in order; strings
    /// are released in place; a shared handle is not released early.
    #[test]
    fn release_last_with_hands_counted_containers_in_order() {
        let s = ZStr::from(String::from("a string that needs a block"));
        assert!(s.is_counted());
        let inner = ZArray::from_values([Value::Int(2)]);
        let r = crate::PhpRef::new(Value::Int(3));
        let a = ZArray::from_values([
            Value::Int(1),
            Value::Str(s.clone()),
            Value::Array(inner.clone()),
            Value::Array(ZArray::new()),
            Value::Null,
            Value::Reference(r.clone()),
        ]);
        assert_eq!(s.refcount(), 2);
        assert_eq!(inner.refcount(), 2);
        take_seen();
        a.release_last_with::<Recording>();
        assert_eq!(take_seen(), vec![ty::ARRAY, ty::REFERENCE]);
        assert_eq!(s.refcount(), 1);
        assert_eq!(inner.refcount(), 1);
        assert_eq!(r.refcount(), 1);

        // A hash with counted string keys, and one with a hole.
        let mut h = ZArray::new();
        {
            let t = h.make_mut();
            let _ = t.insert("k1", Value::Array(inner.clone()));
            let key = ZStr::from(String::from("a long counted key"));
            let _ = t.insert(key, Value::Str(s.clone()));
            let _ = t.insert(7i64, Value::Int(7));
            let _ = t.remove(&ArrayKey::from(7i64));
        }
        h.release_last_with::<Recording>();
        assert_eq!(take_seen(), vec![ty::ARRAY]);
        assert_eq!(s.refcount(), 1);
        assert_eq!(inner.refcount(), 1);

        // Not the last handle: only the count goes down.
        let shared = ZArray::from_values([Value::Array(inner.clone())]);
        let other = shared.clone();
        shared.release_last_with::<Recording>();
        assert!(take_seen().is_empty());
        assert_eq!(other.refcount(), 1);
        assert_eq!(inner.refcount(), 2);
    }

    thread_local! {
        /// The tags [`Recording`] was handed, in order.
        static SEEN: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
        /// The objects whose last handle went ([`LastNoted::release_last`]).
        static LAST: std::cell::RefCell<Vec<u32>> = const { std::cell::RefCell::new(Vec::new()) };
    }

    fn take_seen() -> Vec<u8> {
        SEEN.with(|s| std::mem::take(&mut *s.borrow_mut()))
    }

    fn take_last() -> Vec<u32> {
        LAST.with(|s| std::mem::take(&mut *s.borrow_mut()))
    }

    /// An [`ElementRelease`] that notes each element it is handed and
    /// destroys a nested array whose last handle it is with itself, as the
    /// engine's hook does.
    struct Recording;

    impl ElementRelease for Recording {
        fn on_array_visit() {
            SEEN.with(|s| s.borrow_mut().push(ty::ARRAY));
        }
        fn release_object(o: crate::Obj) {
            SEEN.with(|s| s.borrow_mut().push(ty::OBJECT));
            drop(o);
        }
        fn release_shared_object(_o: &crate::Obj) {
            SEEN.with(|s| s.borrow_mut().push(ty::OBJECT));
        }
        fn release_reference(r: crate::PhpRef) {
            SEEN.with(|s| s.borrow_mut().push(ty::REFERENCE));
            drop(r);
        }
        fn release_shared_reference(r: &crate::PhpRef) {
            SEEN.with(|s| s.borrow_mut().push(ty::REFERENCE));
            if r.gc_mark() == 0 && r.holds_collectable() {
                crate::ref_roots::released(r);
            }
        }
    }

    /// An object that notes when its last handle goes (where the VM
    /// queues the destructor), by its handle number.
    struct LastNoted(u32);

    impl crate::PhpObject for LastNoted {
        fn handle(&self) -> u32 {
            self.0
        }
        fn class_name(&self) -> ZStr {
            ZStr::from("LastNoted")
        }
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
        fn release_last(&self, _this: &crate::Obj) {
            LAST.with(|s| s.borrow_mut().push(self.0));
        }
    }

    /// A packed array of nested arrays whose last handles it holds: each
    /// is destroyed in turn (depth first, in order), and what they hold is
    /// released; through `Drop` and through the hook alike.
    #[test]
    fn destroy_frees_nested_arrays() {
        let s = ZStr::from(String::from("a string that needs a block"));
        let make = || {
            ZArray::from_values([
                Value::Array(ZArray::from_values([
                    Value::Str(s.clone()),
                    Value::Array(ZArray::from_values([Value::Str(s.clone())])),
                ])),
                Value::Int(1),
                Value::Array(ZArray::from_values([Value::Str(s.clone())])),
            ])
        };
        let a = make();
        assert_eq!(s.refcount(), 4);
        drop(a);
        assert_eq!(s.refcount(), 1);

        let a = make();
        take_seen();
        a.release_last_with::<Recording>();
        assert_eq!(take_seen(), vec![ty::ARRAY, ty::ARRAY, ty::ARRAY]);
        assert_eq!(s.refcount(), 1);
    }

    /// An element array held elsewhere too: its count goes down, it is not
    /// destroyed, and what it holds stays.
    #[test]
    fn destroy_decrements_shared_nested_array() {
        let s = ZStr::from(String::from("a string that needs a block"));
        let inner = ZArray::from_values([Value::Str(s.clone())]);
        let a = ZArray::from_values([Value::Array(inner.clone()), Value::Array(inner.clone())]);
        assert_eq!(inner.refcount(), 3);
        drop(a);
        assert_eq!(inner.refcount(), 1);
        assert_eq!(s.refcount(), 2);

        let a = ZArray::from_values([Value::Array(inner.clone())]);
        take_seen();
        a.release_last_with::<Recording>();
        assert_eq!(take_seen(), vec![ty::ARRAY]);
        assert_eq!(inner.refcount(), 1);
        assert_eq!(s.refcount(), 2);
    }

    /// A reference element: a shared one loses a count; the last handle
    /// of one frees it and releases its value (an array it held alone).
    #[test]
    fn destroy_releases_reference_elements() {
        let s = ZStr::from(String::from("a string that needs a block"));
        let shared = crate::PhpRef::new(Value::Str(s.clone()));
        let only = crate::PhpRef::new(Value::Array(ZArray::from_values([Value::Str(s.clone())])));
        let a = ZArray::from_values([Value::Reference(shared.clone()), Value::Reference(only)]);
        assert_eq!(shared.refcount(), 2);
        assert_eq!(s.refcount(), 3);
        drop(a);
        assert_eq!(shared.refcount(), 1);
        assert_eq!(s.refcount(), 2);

        let a = ZArray::from_values([Value::Reference(shared.clone())]);
        take_seen();
        a.release_last_with::<Recording>();
        assert_eq!(take_seen(), vec![ty::REFERENCE]);
        assert_eq!(shared.refcount(), 1);
    }

    /// An object element: a shared one loses a count, the last handle of
    /// one lets the object act (the VM queues its destructor there), in
    /// element order, after the walk has reached it.
    #[test]
    fn destroy_releases_object_elements() {
        let kept = crate::Obj::new(LastNoted(1));
        let a = ZArray::from_values([
            Value::Object(crate::Obj::new(LastNoted(2))),
            Value::Object(kept.clone()),
            Value::Object(crate::Obj::new(LastNoted(3))),
        ]);
        assert_eq!(kept.refcount(), 2);
        take_last();
        drop(a);
        assert_eq!(take_last(), vec![2, 3]);
        assert_eq!(kept.refcount(), 1);

        let a = ZArray::from_values([
            Value::Object(kept.clone()),
            Value::Object(crate::Obj::new(LastNoted(4))),
        ]);
        take_seen();
        a.release_last_with::<Recording>();
        assert_eq!(take_seen(), vec![ty::OBJECT, ty::OBJECT]);
        assert_eq!(take_last(), vec![4]);
        assert_eq!(kept.refcount(), 1);
        drop(kept);
        assert_eq!(take_last(), vec![1]);
    }

    /// `zend_array_destroy` through `Drop` (the same destroy as
    /// `release_last_with`): every counted element of a packed list, a
    /// hash with string keys (static and counted), a nested array and an
    /// empty table, allocated or not, is released once.
    #[test]
    fn drop_of_last_handle_releases_every_element() {
        let s = ZStr::from(String::from("a string that needs a block"));
        let r = crate::PhpRef::new(Value::Int(3));
        let leaf = ZArray::from_values([Value::Str(s.clone())]);

        // Packed, counted elements; a nested array whose last handle this
        // is, holding another that stays held.
        let nested = ZArray::from_values([Value::Array(leaf.clone()), Value::Str(s.clone())]);
        let packed = ZArray::from_values([
            Value::Int(1),
            Value::Str(s.clone()),
            Value::Array(nested),
            Value::Reference(r.clone()),
            Value::Array(ZArray::new()),
        ]);
        assert_eq!(s.refcount(), 4);
        assert_eq!(leaf.refcount(), 2);
        assert_eq!(r.refcount(), 2);
        drop(packed);
        assert_eq!(s.refcount(), 2);
        assert_eq!(leaf.refcount(), 1);
        assert_eq!(r.refcount(), 1);

        // Hash: an interned-style short key and a counted key.
        let key = ZStr::from(String::from("a long counted key for a hash"));
        let mut h = ZArray::new();
        {
            let t = h.make_mut();
            let _ = t.insert("k", Value::Str(s.clone()));
            let _ = t.insert(key.clone(), Value::Array(leaf.clone()));
            let _ = t.insert(3i64, Value::Reference(r.clone()));
        }
        assert!(!h.is_packed());
        assert_eq!(key.refcount(), 2);
        drop(h);
        assert_eq!(s.refcount(), 2);
        assert_eq!(leaf.refcount(), 1);
        assert_eq!(r.refcount(), 1);
        assert_eq!(key.refcount(), 1);

        // A shared handle: nothing released.
        let a = ZArray::from_values([Value::Str(s.clone())]);
        let b = a.clone();
        drop(a);
        assert_eq!(s.refcount(), 3);
        drop(b);
        assert_eq!(s.refcount(), 2);

        // Empty tables: never allocated, allocated and empty, and a hash
        // whose only element was removed (a hole).
        drop(ZArray::new());
        drop(ZArray::packed_sized(4));
        drop(ZArray::mixed_sized(4));
        let mut holes = ZArray::new();
        {
            let t = holes.make_mut();
            let _ = t.insert(key.clone(), Value::Str(s.clone()));
            let _ = t.remove(&ArrayKey::Str(key.clone()));
        }
        assert_eq!(s.refcount(), 2);
        drop(holes);
        assert_eq!(key.refcount(), 1);
        assert_eq!(s.refcount(), 2);
    }

    /// `ZEND_INIT_ARRAY` + `ZEND_ADD_ARRAY_ELEMENT`: a literal's sized
    /// packed table takes its first element at key 0 by the append itself,
    /// and the next ones after it; a table whose next index is not
    /// `nNumUsed` (a negative key, a removed last element) still gets the
    /// key `/usr/bin/php8.5` gives (`$a = [-5 => 1]; $a[] = 2;` → -4;
    /// `$b = [1, 2]; unset($b[1]); $b[] = 3;` → 2).
    #[test]
    fn literal_appends_take_next_keys() {
        let mut a = ZArray::packed_sized(2);
        {
            let t = a.make_mut();
            assert!(t.lean_push(Value::Int(1)).is_ok());
            assert!(t.try_push(Value::Int(2)).is_ok());
            assert!(t.is_packed());
            assert_eq!(t.used(), 2);
            assert_eq!(t.next_free_element(), 2);
            assert!(t.push(Value::Int(3)).is_ok());
        }
        assert_eq!(key_order(&a), vec![(0, 1), (1, 2), (2, 3)]);

        let mut neg = HashTable::new();
        let _ = neg.insert(-5i64, Value::Int(1));
        assert!(neg.try_push(Value::Int(2)).is_ok());
        assert_eq!(key_order(&neg), vec![(-5, 1), (-4, 2)]);

        let mut b = HashTable::with_capacity_packed(4);
        assert!(b.push(Value::Int(1)).is_ok());
        assert!(b.push(Value::Int(2)).is_ok());
        let _ = b.remove(&ArrayKey::from(1i64));
        assert!(b.try_push(Value::Int(3)).is_ok());
        assert_eq!(key_order(&b), vec![(0, 1), (2, 3)]);

        let mut full = HashTable::new();
        let _ = full.insert(i64::MAX, Value::Int(1));
        assert!(full.try_push(Value::Int(2)).is_err());
        assert!(full.push(Value::Int(2)).is_err());
    }

    /// The keys and integer values of `t` in order.
    fn key_order(t: &HashTable) -> Vec<(i64, i64)> {
        t.iter()
            .map(|(k, v)| match (k.kind(), v.kind()) {
                (KeyRef::Int(k), Kind::Int(v)) => (*k, *v),
                _ => (i64::MIN, i64::MIN),
            })
            .collect()
    }

    /// `ksort()` / `krsort()` of integer keys (`sort_int_keys`): the
    /// orders and next free key `/usr/bin/php8.5` gives for
    /// `$a = [3, 1, 2]; krsort($a);` (twice) and for
    /// `$b = [5 => 1, -2 => 2, 9 => 3, 0 => 4]; ksort($b); krsort($b); $b[] = 5;`.
    #[test]
    fn int_key_sorts() {
        let mut a = HashTable::new();
        for v in [3, 1, 2] {
            let _ = a.push(Value::Int(v));
        }
        assert!(a.sort_int_keys(true));
        assert_eq!(key_order(&a), [(2, 2), (1, 1), (0, 3)]);
        assert!(a.sort_int_keys(true));
        assert_eq!(key_order(&a), [(2, 2), (1, 1), (0, 3)]);

        let mut b = HashTable::new();
        for (k, v) in [(5, 1), (-2, 2), (9, 3), (0, 4)] {
            let _ = b.insert(ArrayKey::Int(k), Value::Int(v));
        }
        assert!(b.sort_int_keys(false));
        assert_eq!(key_order(&b), [(-2, 2), (0, 4), (5, 1), (9, 3)]);
        assert!(b.sort_int_keys(true));
        assert_eq!(key_order(&b), [(9, 3), (5, 1), (0, 4), (-2, 2)]);
        let _ = b.push(Value::Int(5));
        assert_eq!(key_order(&b), [(9, 3), (5, 1), (0, 4), (-2, 2), (10, 5)]);

        // A string key, or a single element, is left to the general sort.
        let mut c = HashTable::new();
        let _ = c.insert(ArrayKey::Int(1), Value::Int(1));
        assert!(!c.sort_int_keys(false));
        let _ = c.insert(k("x"), Value::Int(2));
        assert!(!c.sort_int_keys(false));
    }

    fn k(s: &str) -> ArrayKey {
        ArrayKey::Str(ZStr::from(s))
    }

    fn ints(t: &HashTable) -> Vec<i64> {
        t.values().filter_map(Value::as_int).collect()
    }

    /// The chain link lives in each element's `u2` (`Z_NEXT`): writing
    /// values through every writable path keeps every key findable.
    #[test]
    fn writes_keep_the_chains() {
        let mut t = HashTable::new();
        // Many keys in a small table share chains.
        for i in 0..200_i64 {
            t.insert(ArrayKey::Str(ZStr::from(format!("key{i}"))), Value::Int(i));
            t.insert(i * 1000, Value::Int(-i));
        }
        for i in 0..200_i64 {
            let k = ArrayKey::Str(ZStr::from(format!("key{i}")));
            t.get_mut(&k)
                .expect("present")
                .set(Value::Str(ZStr::from(format!("v{i}"))));
            let _ = t
                .get_int_mut(i * 1000)
                .expect("present")
                .replace(Value::Float(0.5));
        }
        for (_, v) in t.iter_mut() {
            v.make_ref();
        }
        for v in t.values_mut() {
            v.unwrap_reference();
        }
        let (slot, added) = t.lookup_ex(ArrayKey::Str(ZStr::from("key7")));
        assert!(!added);
        slot.set(Value::Int(77));
        for i in 0..200_i64 {
            let k = ArrayKey::Str(ZStr::from(format!("key{i}")));
            let want = if i == 7 {
                Value::Int(77)
            } else {
                Value::Str(ZStr::from(format!("v{i}")))
            };
            assert_eq!(t.get(&k), Some(&want), "string key {i}");
            assert_eq!(
                t.get(&ArrayKey::Int(i * 1000)),
                Some(&Value::Float(0.5)),
                "int key {i}"
            );
        }
        assert_eq!(t.len(), 400);
    }

    #[test]
    fn key_layout() {
        // C's `Bucket`: `val` at 0, `h` at 16, `key` at 24 (null for an
        // integer key); the chain link in `val.u2` (offset 12).
        let key = ArrayKey::Int(0x1122_3344_5566_7788);
        // SAFETY: an `ArrayKey` is 16 bytes; only initialised ones are read.
        unsafe {
            let p = std::ptr::from_ref(&key).cast::<u8>();
            assert_eq!(p.cast::<u64>().read(), 0x1122_3344_5566_7788);
            assert_eq!(p.add(8).cast::<usize>().read(), 0);
            let s = ZStr::from("a string that needs a block");
            let key = ArrayKey::Str(s.clone());
            let p = std::ptr::from_ref(&key).cast::<u8>();
            assert_eq!(p.cast::<u64>().read(), s.hash_value());
            assert_eq!(p.add(8).cast::<usize>().read(), s.identity().0);
        }
        assert_eq!(std::mem::offset_of!(Bucket, val), 0);
        assert_eq!(std::mem::offset_of!(Bucket, key), 16);
        assert_eq!(size_of::<Bucket>(), 32);
    }

    /// An iterator released through a shared handle lowers the shared
    /// table's count (`zend_hash_iterator_del`): many register/release
    /// cycles leave it at zero rather than saturated (`HT_ITERATORS_OVERFLOW`,
    /// after which every write scans the global iterator table).
    #[test]
    fn iterator_del_in_place_lowers_a_shared_tables_count() {
        let mut a = ZArray::from_list_sized(2, [Value::Int(1), Value::Int(2)]);
        for _ in 0..300 {
            let id = a.make_mut().iterator_add(0);
            let shared = a.clone();
            assert!(shared.has_iterators());
            shared.iterator_del_in_place(id);
            assert!(!a.has_iterators());
            drop(shared);
        }
        assert!(!a.has_iterators());
        // An iterator of another table leaves this one's count alone.
        let mut other = ZArray::from_list_sized(1, [Value::Int(3)]);
        let mine = a.make_mut().iterator_add(0);
        let theirs = other.make_mut().iterator_add(0);
        a.iterator_del_in_place(theirs);
        assert!(a.has_iterators());
        a.iterator_del_in_place(mine);
        assert!(!a.has_iterators());
        other.make_mut().iterator_del(theirs);
    }

    /// The read-only step of a `foreach` over an object's properties
    /// table: holes are passed over, what is appended after the end is
    /// met, and an iterator of another table is left for
    /// `iterator_fetch` to attach.
    #[test]
    fn iterator_fetch_here_steps_an_attached_iterator_only() {
        let mut a = ZArray::new();
        for (i, name) in ["a", "b", "c", "d"].into_iter().enumerate() {
            let v = Value::Int(i64::try_from(i).unwrap_or(0));
            a.make_mut().insert(ArrayKey::Str(ZStr::from(name)), v);
        }
        let id = a.make_mut().iterator_add(0);
        let shared = a.clone();
        assert_eq!(shared.iterator_fetch_here(id), Some(Some(0)));
        drop(shared);
        a.make_mut().remove(&ArrayKey::Str(ZStr::from("b")));
        assert_eq!(a.iterator_fetch_here(id), Some(Some(2)));
        assert_eq!(a.iterator_fetch_here(id), Some(Some(3)));
        assert_eq!(a.iterator_fetch_here(id), Some(None));
        assert_eq!(a.iterator_fetch_here(id), Some(None));
        a.make_mut()
            .insert(ArrayKey::Str(ZStr::from("e")), Value::Int(9));
        assert_eq!(a.iterator_fetch_here(id), Some(Some(4)));
        assert_eq!(a.iterator_fetch_here(id), Some(None));
        // Another table: nothing is stepped until the iterator is
        // attached to it, at its internal pointer.
        let mut b = ZArray::from_list_sized(1, [Value::Int(3)]);
        assert_eq!(b.iterator_fetch_here(id), None);
        assert_eq!(b.make_mut().iterator_fetch(id), Some(0));
        assert_eq!(b.iterator_fetch_here(id), Some(None));
        assert_eq!(a.iterator_fetch_here(id), None);
        b.make_mut().iterator_del(id);
        assert!(!b.has_iterators());
    }

    /// `iterator_pos_kept`: an iterator met by a table it was not
    /// registered with keeps its position (`iterator_pos` moves it to that
    /// table's internal pointer), and belongs to that table from then on.
    #[test]
    fn iterator_pos_kept_keeps_the_position_in_another_table() {
        let mut a = ZArray::from_list_sized(3, [Value::Int(1), Value::Int(2), Value::Int(3)]);
        let kept = a.make_mut().iterator_add(2);
        let moved = a.make_mut().iterator_add(2);
        assert_eq!(a.make_mut().iterator_pos_kept(kept), 2);
        let mut b = ZArray::from_list_sized(3, [Value::Int(7), Value::Int(8), Value::Int(9)]);
        assert_eq!(b.make_mut().iterator_pos_kept(kept), 2);
        assert_eq!(b.make_mut().iterator_pos(moved), 0);
        assert_eq!(b.iterator_pos_here(kept), Some(2));
        assert_eq!(a.iterator_pos_here(kept), None);
        b.make_mut().iterator_set_pos(kept, 1);
        assert_eq!(b.make_mut().iterator_pos_kept(kept), 1);
        // A position past the end of the table it meets is kept as it is:
        // the caller finds nothing there.
        let mut c = ZArray::from_list_sized(1, [Value::Int(0)]);
        b.make_mut().iterator_set_pos(kept, 2);
        assert_eq!(c.make_mut().iterator_pos_kept(kept), 2);
        assert!(c.table().valid_pos(2) >= c.table().used());
        c.make_mut().iterator_del(kept);
        b.make_mut().iterator_del(moved);
        assert!(!c.has_iterators());
    }

    /// A walk by reference writes the array where it is while its
    /// iterator is attached to it or has a copy registered for it, whoever
    /// else holds the array (`zend_hash_iterator_pos_ex`); only an array
    /// the iterator knows nothing of is separated first.
    #[test]
    fn walk_table_mut_separates_only_an_array_the_iterator_does_not_know() {
        let mut walked = ZArray::from_list_sized(3, [Value::Int(1), Value::Int(2), Value::Int(3)]);
        let id = walked.make_mut().iterator_add(0);
        assert!(walked.table().iterator_knows(id));
        // A second holder: the attached iterator's table is written in
        // place, so the other holder sees the write.
        let holder = walked.clone();
        assert!(ZArray::ptr_eq(&walked, &holder));
        // SAFETY: no borrow of the table is alive.
        let t = unsafe { walked.walk_table_mut(id) };
        assert_eq!(t.iterator_fetch(id), Some(0));
        t.at_mut(0).unwrap().set(Value::Int(10));
        assert!(ZArray::ptr_eq(&walked, &holder));
        assert!(matches!(
            holder.get_int(0).map(Value::kind),
            Some(Kind::Int(10))
        ));
        // SAFETY: as above.
        assert!(unsafe { walked.table_mut_shared() }.is_some());
        // The holder that writes gets a copy, with a copy of the iterator
        // registered for it: that one is walked in place too, from the
        // position the iterator had.
        let mut grown = walked.clone();
        grown.make_mut().push(Value::Int(4)).unwrap();
        assert!(!ZArray::ptr_eq(&walked, &grown) && grown.table().iterator_knows(id));
        let keeper = grown.clone();
        // SAFETY: as above.
        let t = unsafe { grown.walk_table_mut(id) };
        assert_eq!(t.iterator_fetch(id), Some(1));
        assert!(ZArray::ptr_eq(&grown, &keeper));
        assert!(!walked.table().iterator_knows(id));
        // An array the iterator knows nothing of is this handle's own
        // first, and walked from its internal pointer.
        let mut fresh = ZArray::from_list_sized(2, [Value::Int(7), Value::Int(8)]);
        let other = fresh.clone();
        assert!(!fresh.table().iterator_knows(id));
        // SAFETY: as above.
        let t = unsafe { fresh.walk_table_mut(id) };
        assert_eq!(t.iterator_fetch(id), Some(0));
        assert!(!ZArray::ptr_eq(&fresh, &other));
        // Nothing uncounted is written.
        let mut empty = ZArray::new();
        // SAFETY: as above.
        assert!(unsafe { empty.table_mut_shared() }.is_none());
        fresh.make_mut().iterator_del(id);
        assert!(!fresh.has_iterators());
    }

    #[test]
    fn packed_and_hash() {
        let mut t = HashTable::new();
        assert_eq!((t.next_free_element(), t.next_index()), (i64::MIN, 0));
        assert!(t.get_str("x").is_none() && t.get_int(0).is_none());
        for i in 0..100 {
            t.push(Value::Int(i)).unwrap();
        }
        assert!(t.is_packed() && t.is_list() && t.len() == 100);
        assert!(matches!(
            t.get_int(57).map(Value::kind),
            Some(Kind::Int(57))
        ));
        assert!(t.get_int(100).is_none() && t.get_int(-1).is_none());
        // A string lookup in a list reads the two empty heads.
        assert!(t.get_str("name").is_none() && t.get_str("a longer name").is_none());
        t.insert(k("name"), Value::Int(-1));
        assert!(!t.is_packed());
        assert!(matches!(
            t.get_int(57).map(Value::kind),
            Some(Kind::Int(57))
        ));
        assert!(matches!(
            t.get(&k("name")).map(Value::kind),
            Some(Kind::Int(-1))
        ));
        assert!(matches!(
            t.get_str(b"name").map(Value::kind),
            Some(Kind::Int(-1))
        ));
        assert!(matches!(
            t.get_str("name").map(Value::kind),
            Some(Kind::Int(-1))
        ));
        assert!(matches!(
            t.get_str(ZStr::from("name")).map(Value::kind),
            Some(Kind::Int(-1))
        ));
        assert!(matches!(
            t.get_str(ZStr::intern("name")).map(Value::kind),
            Some(Kind::Int(-1))
        ));
        assert!(t.get_str("nam").is_none());
        assert_eq!(t.next_index(), 100);
        t.push(Value::Null).unwrap();
        assert!(t.get_int(100).is_some());
        let keys: Vec<ArrayKey> = t.keys().cloned().collect();
        assert_eq!(keys.len(), 102);
        assert_eq!(keys[100], k("name"));
        assert_eq!(keys[101], ArrayKey::Int(100));
    }

    #[test]
    fn colliding_int_keys_by_position() {
        let mut t = HashTable::new();
        t.insert(ArrayKey::from_bytes(b"x"), Value::Int(-1));
        for i in 1..=100_i64 {
            t.insert_int(i << 32, Value::Int(i));
        }
        assert!(t.int_chain_exceeds(1 << 32, 64));
        assert!(!t.int_chain_exceeds(1 << 32, 200));
        assert!(!t.int_chain_exceeds(1, 64));
        let at = t.int_key_positions();
        assert_eq!(at.len(), 100);
        assert_eq!(at[0], (1 << 32, 1));
        let p = t.add_new_int(101 << 32, Value::Int(101));
        assert_eq!(
            t.replace_at(p, Value::Int(7)).and_then(|v| v.as_int()),
            Some(101)
        );
        assert_eq!(
            t.replace_at(1, Value::Int(8)).and_then(|v| v.as_int()),
            Some(1)
        );
        assert!(t.replace_at(p + 1, Value::Null).is_none());
        assert_eq!(t.len(), 102);
        // An ordinary table from here on, across a growth.
        for i in 102..=300_i64 {
            t.insert_int(i << 32, Value::Int(i));
        }
        assert_eq!(
            t.insert_int(101 << 32, Value::Int(9))
                .and_then(|v| v.as_int()),
            Some(7)
        );
        assert_eq!(t.push(Value::Null).ok(), Some(()));
        assert!(t.insert_int((300 << 32) + 1, Value::Null).is_some());
        assert_eq!(t.len(), 302);
    }

    #[test]
    fn string_keys_remove_and_rehash() {
        let mut t = HashTable::new();
        let mut model: Vec<(String, i64)> = Vec::new();
        for round in 0..6 {
            for i in 0..500 {
                let key = if i % 3 == 0 {
                    format!("k{i}")
                } else {
                    format!("key number {i} of a table")
                };
                t.insert(k(&key), Value::Int(i + round));
                match model.iter_mut().find(|(m, _)| *m == key) {
                    Some(e) => e.1 = i + round,
                    None => model.push((key, i + round)),
                }
            }
            for i in (0..500).step_by(4) {
                let key = if i % 3 == 0 {
                    format!("k{i}")
                } else {
                    format!("key number {i} of a table")
                };
                assert!(t.remove(&k(&key)).is_some());
                model.retain(|(m, _)| *m != key);
            }
            assert_eq!(t.len(), model.len());
            let got: Vec<(String, i64)> = t
                .iter()
                .map(|(key, v)| match (key.kind(), v.kind()) {
                    (KeyRef::Str(s), Kind::Int(n)) => (s.to_string_lossy(), *n),
                    other => panic!("{other:?}"),
                })
                .collect();
            assert_eq!(got, model, "round {round}");
            for (key, n) in &model {
                assert!(matches!(t.get(&k(key)).map(Value::kind), Some(Kind::Int(x)) if x == n));
                assert!(
                    matches!(t.get_str(key.as_bytes()).map(Value::kind), Some(Kind::Int(x)) if x == n)
                );
                assert!(
                    matches!(t.get_str(ZStr::intern(key)).map(Value::kind), Some(Kind::Int(x)) if x == n)
                );
            }
            let copy = t.clone();
            assert_eq!(copy, t);
            assert_eq!(copy.len(), model.len());
            for (key, n) in &model {
                assert!(
                    matches!(copy.get_str(key.as_bytes()).map(Value::kind), Some(Kind::Int(x)) if x == n)
                );
            }
        }
    }

    #[test]
    fn numeric_string_keys() {
        let mut t = HashTable::new();
        t.insert("5", Value::Int(1));
        t.insert("05", Value::Int(2));
        t.insert(5, Value::Int(3));
        assert_eq!(t.len(), 2);
        assert!(matches!(t.get_int(5).map(Value::kind), Some(Kind::Int(3))));
        assert!(matches!(
            t.get(&k("05")).map(Value::kind),
            Some(Kind::Int(2))
        ));
        assert!(matches!(
            t.get_sym("5").map(Value::kind),
            Some(Kind::Int(3))
        ));
        assert!(matches!(
            t.get_sym(b"05").map(Value::kind),
            Some(Kind::Int(2))
        ));
        assert!(t.get_str("5").is_none());
        assert_eq!(t.next_index(), 6);
        assert!(!t.add(5, Value::Null) && t.add(6, Value::Null) && t.len() == 3);
    }

    /// `zend_hash_lookup` / `zend_hash_index_lookup` / `zend_symtable`'s:
    /// one probe, a miss added as null at the end, a hit left in place.
    #[test]
    fn lookups_add_null_once() {
        // A list: a hit, the next slot, a hole (the table becomes a hash),
        // a key far past the end.
        let mut t = HashTable::new();
        t.push(Value::Int(10)).unwrap();
        t.push(Value::Int(11)).unwrap();
        let (v, added) = t.index_lookup_ex(1);
        assert!(!added && matches!(v.kind(), Kind::Int(11)));
        let (v, added) = t.index_lookup_ex(2);
        assert!(added && v.ty_in(crate::tymask::NULL));
        v.set(Value::Int(12));
        assert!(t.is_packed() && t.len() == 3 && t.next_index() == 3);
        let _ = t.remove(&ArrayKey::Int(1));
        let (v, added) = t.index_lookup_ex(1);
        assert!(added && v.ty_in(crate::tymask::NULL));
        v.set(Value::Int(21));
        let keys: Vec<_> = t.keys().cloned().collect();
        assert_eq!(keys, [ArrayKey::Int(0), ArrayKey::Int(2), ArrayKey::Int(1)]);
        let (_, added) = t.index_lookup_ex(-7);
        assert!(added && t.len() == 4 && t.next_index() == 3);

        // Strings: a string of digits is the int key, anything else the
        // string; a list turns into a hash for its first string key.
        let mut t = HashTable::new();
        t.push(Value::Int(1)).unwrap();
        let s = ZStr::from("0");
        let (v, added) = t.sym_lookup_ex(&s);
        assert!(!added && matches!(v.kind(), Kind::Int(1)));
        let s = ZStr::from("05");
        let (v, added) = t.sym_lookup_ex(&s);
        assert!(added && v.ty_in(crate::tymask::NULL));
        v.set(Value::Int(5));
        assert!(!t.is_packed());
        let (v, added) = t.sym_lookup_ex(&ZStr::from("05"));
        assert!(!added && matches!(v.kind(), Kind::Int(5)));
        let (_, added) = t.str_lookup_ex(&ZStr::from("1"));
        assert!(added && t.get_str("1").is_some() && t.get_int(1).is_none());
        let (_, added) = t.sym_lookup_ex(&ZStr::from("1"));
        assert!(added && t.get_int(1).is_some() && t.len() == 4);

        // `lookup` / `lookup_ex` over either kind of key.
        let mut t = HashTable::new();
        t.lookup("a").set(Value::Int(1));
        let (v, added) = t.lookup_ex("a");
        assert!(!added && matches!(v.kind(), Kind::Int(1)));
        let (v, added) = t.lookup_ex(9);
        assert!(added && v.ty_in(crate::tymask::NULL));
        assert_eq!(t.len(), 2);
        assert!(matches!(
            t.insert_str_raw(ZStr::from("a"), Value::Int(2))
                .map(Value::into_owned),
            Some(Owned::Int(1))
        ));
        assert!(t.insert_str_raw(ZStr::from("b"), Value::Int(3)).is_none());
        assert!(matches!(t.get_str("b").map(Value::kind), Some(Kind::Int(3))) && t.len() == 3);
    }

    /// The first write of the empty array makes a table of its own, count
    /// 1, as a fresh list (packed, next key 0); the empty array it came
    /// from stays empty, and a list built from it keeps counting from 0.
    #[test]
    fn empty_array_first_write_is_a_new_table() {
        let shared = ZArray::new();
        let mut e = shared.clone();
        let t = e.make_mut();
        assert!(t.is_packed() && t.is_empty() && !t.has_iterators());
        t.push(Value::Int(7)).unwrap();
        t.push(Value::Int(8)).unwrap();
        assert_eq!(e.refcount(), 1);
        assert!(!ZArray::ptr_eq(&e, &shared));
        assert!(shared.is_empty() && shared.addr() == ZArray::new().addr());
        assert!(matches!(
            e.get(&ArrayKey::Int(0)).map(Value::kind),
            Some(Kind::Int(7))
        ));
        assert!(matches!(
            e.get(&ArrayKey::Int(1)).map(Value::kind),
            Some(Kind::Int(8))
        ));
        // A second write is in place.
        let before = e.addr();
        e.make_mut().insert(k("x"), Value::Null);
        assert_eq!((e.addr(), e.len()), (before, 3));
        assert_eq!(*e.table(), {
            let mut t = HashTable::new();
            t.push(Value::Int(7)).unwrap();
            t.push(Value::Int(8)).unwrap();
            t.insert(k("x"), Value::Null);
            t
        });
    }

    #[test]
    fn copy_on_write() {
        let a = ZArray::from_values((0..10).map(Value::Int));
        let mut b = a.clone();
        assert!(ZArray::ptr_eq(&a, &b));
        assert_eq!(a.refcount(), 2);
        b.make_mut().push(Value::Int(10)).unwrap();
        assert!(!ZArray::ptr_eq(&a, &b));
        assert_eq!((a.len(), b.len()), (10, 11));
        assert_eq!(a.refcount(), 1);
        let mut e = ZArray::new();
        assert!(e.is_empty() && e.addr() == ZArray::new().addr());
        e.make_mut().insert(k("x"), Value::Null);
        assert_eq!(e.len(), 1);
        let s = ZArray::from_pairs([
            ("a", Value::Int(1)),
            ("b", Value::Str(ZStr::from("a string value"))),
        ]);
        let mut c = s.clone();
        c.make_mut().insert(k("c"), Value::Int(3));
        assert_eq!((s.len(), c.len()), (2, 3));
        assert!(
            matches!(c.get(&k("b")).map(Value::kind), Some(Kind::Str(x)) if x == "a string value")
        );
        assert_eq!(
            s,
            ZArray::from_pairs([
                ("a", Value::Int(1)),
                ("b", Value::Str(ZStr::from("a string value")))
            ])
        );
        assert_ne!(s, c);
        // Counted keys and values survive the copy and both releases.
        let long = ZStr::from("a key too long for a word");
        let mut one = HashTable::new();
        one.insert_str_raw(long.clone(), Value::Str(long.clone()));
        let two = one.clone();
        assert_eq!(long.refcount(), 5);
        drop(one);
        assert!(matches!(two.get_str(&long).map(Value::kind), Some(Kind::Str(x)) if x == &long));
        drop(two);
        assert_eq!(long.refcount(), 1);
    }

    #[test]
    fn sparse_integers_holes_and_pop() {
        let mut t = HashTable::new();
        t.insert(3, Value::Int(3));
        assert!(t.is_packed());
        assert_eq!(t.len(), 1);
        assert!(t.get_int(0).is_none());
        t.insert(1_000_000, Value::Int(1));
        assert!(!t.is_packed());
        t.insert(-7, Value::Int(-7));
        assert_eq!(
            t.keys().cloned().collect::<Vec<_>>(),
            [
                ArrayKey::Int(3),
                ArrayKey::Int(1_000_000),
                ArrayKey::Int(-7)
            ]
        );
        assert_eq!(t.next_index(), 1_000_001);
        let (key, _) = t.pop().unwrap();
        assert_eq!(key, ArrayKey::Int(-7));
        let mut p = HashTable::new();
        for i in 0..5 {
            p.push(Value::Int(i)).unwrap();
        }
        p.remove(&ArrayKey::Int(1));
        assert!(!p.is_list() && p.is_packed() && p.len() == 4);
        assert_eq!(ints(&p), [0, 2, 3, 4]);
        // Storing into the hole keeps the order of insertion.
        p.insert(1, Value::Int(11));
        assert!(!p.is_packed());
        assert_eq!(ints(&p), [0, 2, 3, 4, 11]);
        p.sort_by(|_, a, _, b| b.as_int().cmp(&a.as_int()) as i32, true);
        assert_eq!(ints(&p), [11, 4, 3, 2, 0]);
        assert!(p.is_list());
        // A negative first key (PHP 8.3): the next index follows it.
        let mut n = HashTable::new();
        n.insert(-5, Value::Int(1));
        n.push(Value::Int(2)).unwrap();
        assert_eq!(
            n.keys().cloned().collect::<Vec<_>>(),
            [ArrayKey::Int(-5), ArrayKey::Int(-4)]
        );
    }

    #[test]
    fn long_lists_borrow_their_keys() {
        let n = 3 * KEY_CHUNK as i64 + 17;
        let a = ZArray::from_values((0..n).map(Value::Int));
        assert!(a.is_packed());
        let mut want = 0;
        for (key, v) in &a {
            assert_eq!(key, &ArrayKey::Int(want));
            assert_eq!(v.as_int(), Some(want));
            want += 1;
        }
        assert_eq!(want, n);
        assert_eq!(
            a.last().map(|(key, _)| key.clone()),
            Some(ArrayKey::Int(n - 1))
        );
        assert_eq!(a.values().next_back().and_then(Value::as_int), Some(n - 1));
    }

    #[test]
    fn packed_shift_and_unshift_keep_a_list() {
        let mut t = HashTable::new();
        for i in 1..=3 {
            t.push(Value::Int(i)).unwrap();
        }
        t.unshift_iter(vec![Value::Int(8), Value::Int(9)].into_iter());
        assert_eq!(ints(&t), [8, 9, 1, 2, 3]);
        assert_eq!(t.next_index(), 5);
        assert_eq!(t.shift().and_then(|v| v.as_int()), Some(8));
        assert_eq!(ints(&t), [9, 1, 2, 3]);
        assert_eq!(t.next_index(), 4);
        assert_eq!(t.get_int(3).and_then(Value::as_int), Some(3));
        while t.shift().is_some() {}
        assert_eq!(t.len(), 0);
    }

    #[test]
    fn internal_pointer() {
        let mut t = HashTable::new();
        for i in 0..4 {
            t.push(Value::Int(i)).unwrap();
        }
        t.remove(&ArrayKey::Int(1));
        assert_eq!(t.current().and_then(Value::as_int), Some(0));
        t.move_next();
        assert_eq!(
            (t.current().and_then(Value::as_int), t.current_key()),
            (Some(2), Some(&ArrayKey::Int(2)))
        );
        t.end();
        assert_eq!(t.current().and_then(Value::as_int), Some(3));
        t.move_next();
        assert!(t.current().is_none() && t.current_key().is_none());
        t.move_prev();
        assert!(t.current().is_none());
        t.reset();
        assert_eq!(t.current().and_then(Value::as_int), Some(0));
        let p = t.position_of(&ArrayKey::Int(3)).unwrap();
        t.set_internal_pointer(p);
        t.move_prev();
        assert_eq!(t.current().and_then(Value::as_int), Some(2));
    }

    /// A counted string (one that needs a block).
    fn counted(s: &str) -> ZStr {
        let z = ZStr::from(format!("{s} -- long enough for a block"));
        assert!(z.is_counted());
        z
    }

    /// The array `a` separated from a second holder (`SEPARATE_ARRAY`):
    /// the copy, and `a` left as it was.
    fn separated(a: &ZArray) -> ZArray {
        let mut b = a.clone();
        assert_eq!(a.refcount(), 2);
        b.make_mut();
        assert_eq!(a.refcount(), 1);
        assert!(!ZArray::ptr_eq(a, &b));
        b
    }

    /// What a copy must keep of its source (`zend_array_dup`): elements,
    /// order, form, size, next index and internal pointer.
    fn assert_same_shape(a: &HashTable, b: &HashTable) {
        assert_eq!(a, b);
        assert_eq!(a.keys().collect::<Vec<_>>(), b.keys().collect::<Vec<_>>());
        assert_eq!(a.is_packed(), b.is_packed());
        assert_eq!(a.table_size(), b.table_size());
        assert_eq!(a.next_free_element(), b.next_free_element());
        assert_eq!(a.current_key(), b.current_key());
    }

    #[test]
    fn dup_packed_raises_counts_and_keeps_the_shape() {
        let s = counted("element");
        let inner = ZArray::from_values([Value::Int(7)]);
        let mut t = HashTable::new();
        t.push(Value::Int(1)).unwrap();
        t.push(Value::Str(s.clone())).unwrap();
        t.push(Value::Array(inner.clone())).unwrap();
        t.push(Value::Str(ZStr::from("short"))).unwrap();
        t.push(Value::Null).unwrap();
        t.move_next();
        let a = ZArray::from_table(t);
        assert_eq!((s.refcount(), inner.refcount()), (2, 2));
        let b = separated(&a);
        assert_same_shape(&a, &b);
        assert!(b.is_packed());
        assert_eq!(b.current().and_then(Value::as_str), Some(&s));
        assert_eq!((s.refcount(), inner.refcount()), (3, 3));
        drop(b);
        assert_eq!((s.refcount(), inner.refcount()), (2, 2));
        drop(a);
        assert_eq!((s.refcount(), inner.refcount()), (1, 1));
    }

    #[test]
    fn dup_packed_with_holes_keeps_them() {
        let mut t = HashTable::new();
        for i in 0..5 {
            t.push(Value::Str(counted(&i.to_string()))).unwrap();
        }
        t.remove(&ArrayKey::Int(1));
        t.remove(&ArrayKey::Int(4));
        assert!(t.is_packed());
        let a = ZArray::from_table(t);
        let b = separated(&a);
        assert_same_shape(&a, &b);
        assert!(b.is_packed());
        assert_eq!(b.len(), 3);
        assert_eq!(b.next_index(), 5);
        assert!(b.get_int(1).is_none() && b.get_int(4).is_none());
        let mut b = b;
        b.make_mut().push(Value::Int(9)).unwrap();
        assert_eq!(b.get_int(5).and_then(Value::as_int), Some(9));
        assert_eq!(a.len(), 3);
    }

    #[test]
    fn dup_large_packed_copies_in_one_block() {
        let s = counted("shared");
        let a = ZArray::from_values((0..40).map(|_| Value::Str(s.clone())));
        assert_eq!(s.refcount(), 41);
        let b = separated(&a);
        assert_same_shape(&a, &b);
        assert_eq!(s.refcount(), 81);
        drop(b);
        assert_eq!(s.refcount(), 41);
    }

    #[test]
    fn dup_hash_with_string_keys_raises_key_counts() {
        for n in [2usize, 8, 40] {
            let keys: Vec<ZStr> = (0..n).map(|i| counted(&format!("key{i}"))).collect();
            let v = counted("value");
            let mut t = HashTable::new();
            for k in &keys {
                t.insert(k.clone(), Value::Str(v.clone()));
            }
            t.insert(ZStr::from("short"), Value::Int(-1));
            t.move_next();
            let a = ZArray::from_table(t);
            assert!(!a.is_packed());
            assert!(keys.iter().all(|k| k.refcount() == 2));
            let b = separated(&a);
            assert_same_shape(&a, &b);
            assert!(keys.iter().all(|k| k.refcount() == 3));
            assert_eq!(v.refcount() as usize, 1 + 2 * n);
            // The chains were copied: every key is found in the copy.
            for k in &keys {
                assert!(b.get_str(k).is_some());
            }
            assert_eq!(b.get_str("short").and_then(Value::as_int), Some(-1));
            drop(b);
            assert!(keys.iter().all(|k| k.refcount() == 2));
            assert_eq!(v.refcount() as usize, 1 + n);
        }
    }

    #[test]
    fn dup_hash_with_int_keys_keeps_chains_and_next_index() {
        let mut t = HashTable::new();
        for k in [10i64, 5, 100, -3, 64] {
            t.insert(k, Value::Int(k * 2));
        }
        t.move_next();
        t.move_next();
        let a = ZArray::from_table(t);
        assert!(!a.is_packed());
        let b = separated(&a);
        assert_same_shape(&a, &b);
        assert_eq!(b.next_index(), 101);
        for k in [10i64, 5, 100, -3, 64] {
            assert_eq!(b.get_int(k).and_then(Value::as_int), Some(k * 2));
        }
        assert_eq!(b.current_key(), Some(&ArrayKey::Int(100)));
    }

    #[test]
    fn dup_hash_with_holes_packs_them_out() {
        let mut t = HashTable::new();
        let keys: Vec<ZStr> = (0..6).map(|i| counted(&format!("k{i}"))).collect();
        for (i, k) in (0i64..).zip(&keys) {
            t.insert(k.clone(), Value::Int(i));
        }
        t.remove(&ArrayKey::Str(keys[1].clone()));
        t.remove(&ArrayKey::Str(keys[4].clone()));
        let p = t.position_of(&ArrayKey::Str(keys[3].clone())).unwrap();
        t.set_internal_pointer(p);
        let a = ZArray::from_table(t);
        assert!(!a.is_without_holes());
        let b = separated(&a);
        assert_same_shape(&a, &b);
        assert!(b.is_without_holes());
        assert_eq!(b.current().and_then(Value::as_int), Some(3));
        assert_eq!(keys[0].refcount(), 3);
        assert_eq!(keys[1].refcount(), 1);
    }

    #[test]
    fn dup_copies_a_lone_reference_as_its_value() {
        let s = counted("referenced");
        let lone = crate::PhpRef::new(Value::Str(s.clone()));
        let shared = crate::PhpRef::new(Value::Int(5));
        let other = shared.clone();
        for packed in [true, false] {
            let mut t = HashTable::new();
            if !packed {
                t.insert(ZStr::from("x"), Value::Null);
            }
            t.push(Value::Reference(lone.clone())).unwrap();
            t.push(Value::Reference(shared.clone())).unwrap();
            let a = ZArray::from_table(t);
            assert_eq!(a.is_packed(), packed);
            assert_eq!(lone.refcount(), 2);
            let b = separated(&a);
            // `lone` has this handle too: it is no lone reference here.
            assert!(b.get_int(0).is_some_and(Value::is_reference));
            assert!(b.get_int(1).is_some_and(Value::is_reference));
            assert_eq!(lone.refcount(), 3);
            assert_eq!(shared.refcount(), 4);
            drop(b);
            drop(a);
        }
        assert_eq!(shared.refcount(), 2);
        drop(other);
        // A reference held by the array alone: the copy holds its value.
        let mut t = HashTable::new();
        t.push(Value::Reference(crate::PhpRef::new(Value::Str(s.clone()))))
            .unwrap();
        t.insert(
            ZStr::from("key"),
            Value::Reference(crate::PhpRef::new(Value::Int(3))),
        );
        drop(lone);
        let a = ZArray::from_table(t);
        assert_eq!(s.refcount(), 2);
        let b = separated(&a);
        assert!(a.get_int(0).is_some_and(Value::is_reference));
        assert_eq!(b.get_int(0).and_then(Value::as_str), Some(&s));
        assert_eq!(b.get_str("key").and_then(Value::as_int), Some(3));
        assert!(a.get_str("key").is_some_and(Value::is_reference));
        assert_eq!(s.refcount(), 3);
    }

    #[test]
    fn dup_nested_arrays_share_the_inner_ones() {
        let inner = ZArray::from_values([Value::Int(1), Value::Int(2)]);
        let mut t = HashTable::new();
        t.insert(ZStr::from("in"), Value::Array(inner.clone()));
        t.insert(ZStr::from("empty"), Value::Array(ZArray::new()));
        let a = ZArray::from_table(t);
        assert_eq!(inner.refcount(), 2);
        let b = separated(&a);
        assert_same_shape(&a, &b);
        assert_eq!(inner.refcount(), 3);
        assert!(b
            .get_str("in")
            .and_then(Value::as_array)
            .is_some_and(|x| ZArray::ptr_eq(x, &inner)));
        // A write to the inner array of the copy separates it in turn.
        let mut b = b;
        if let Some(KindMut::Array(mut x)) = b.make_mut().get_str_mut("in").map(Slot::kind_mut) {
            x.make_mut().push(Value::Int(3)).unwrap();
        }
        assert_eq!(inner.len(), 2);
        assert_eq!(inner.refcount(), 2);
        drop(b);
        assert_eq!(inner.refcount(), 2);
    }

    #[test]
    fn known_hash_is_the_hash_when_known() {
        let short = ZStr::from("ab");
        assert_eq!(ArrayKey::known_hash(&short), Some(short.hash_value()));
        let interned = ZStr::intern("an interned key long enough");
        assert_eq!(ArrayKey::known_hash(&interned), Some(interned.hash_value()));
        let fresh = counted("fresh");
        assert!(ArrayKey::known_hash(&fresh).is_none_or(|h| h == fresh.hash_value()));
        let h = fresh.hash_value();
        assert_eq!(ArrayKey::known_hash(&fresh), Some(h));
    }

    #[test]
    fn quick_find_finds_by_identity_and_short_content() {
        let mut t = HashTable::new();
        let mid = counted("mid");
        let long = ZStr::from(String::from(
            "a key of thirty-two bytes or more, compared out of line",
        ));
        t.insert(mid.clone(), Value::Int(1));
        t.insert(long.clone(), Value::Int(2));
        t.insert(ZStr::from("abc"), Value::Int(3));
        let q = |s: &ZStr| {
            t.quick_find(s, s.hash_value())
                .map(|v| v.and_then(Value::as_int))
        };
        assert_eq!(q(&mid), Some(Some(1)));
        assert_eq!(q(&long), Some(Some(2)));
        assert_eq!(q(&ZStr::from("abc")), Some(Some(3)));
        // Another block of the same bytes: compared in line when short,
        // left to the caller when long.
        assert_eq!(q(&ZStr::new(mid.as_bytes())), Some(Some(1)));
        assert_eq!(q(&ZStr::new(long.as_bytes())), None);
        assert_eq!(q(&ZStr::from("abd")), Some(None));
        assert_eq!(q(&counted("missing")), Some(None));
    }

    // -- indirect entries (`find_ind` / `append_ind` / `update_ind` /
    //    `del_ind`) -------------------------------------------------------

    /// A slot the table points an `IS_INDIRECT` entry at, as `BIND_GLOBAL`
    /// points one at a frame's cache slot. Its value is the caller's; the
    /// table never releases it.
    fn slot(v: Value) -> *mut Value {
        Box::into_raw(Box::new(v))
    }

    #[test]
    fn append_and_find_ind_roundtrip() {
        let mut t = HashTable::new();
        let a = slot(Value::Int(11));
        let b = slot(Value::Null);
        // Appending through a packed table converts it first, as C's
        // append paths do when the caller knows the key.
        t.append_ind(ZStr::from("a"), a);
        t.append_ind(ZStr::from("b"), b);
        assert_eq!(t.flags & PACKED, 0);
        let got = t.find_ind(&ZStr::from("a")).expect("a");
        // SAFETY: `a` is live and defined.
        assert_eq!(unsafe { (*got).as_int() }, Some(11));
        // An indirect's target is what `find_ind` unwraps to.
        assert_eq!(t.find_ind(&ZStr::from("b")), Some(b));
        assert!(t.find_ind(&ZStr::from("c")).is_none());
        // SAFETY: the boxes are freed; the table's entries were indirects,
        // which the table never releases.
        drop(unsafe { Box::from_raw(a) });
        drop(unsafe { Box::from_raw(b) });
    }

    #[test]
    fn update_ind_writes_through_an_indirect_even_an_undef_target() {
        let mut t = HashTable::new();
        let a = slot(Value::UNDEF);
        t.append_ind(ZStr::from("a"), a);
        // A plain element, as an unset-then-rebound key would be.
        t.insert_str_raw(ZStr::from("p"), Value::Int(7));
        // The target of an indirect is written through, `IS_UNDEF` and
        // all: C's `ZVAL_COPY_VALUE` checks nothing (BIND_GLOBAL's
        // re-bind).
        let w = t.update_ind(ZStr::from("a"), Value::Int(5)).expect("a");
        assert_eq!(w, a);
        // SAFETY: `a` is live.
        assert_eq!(unsafe { (*a).as_int() }, Some(5));
        // A plain element is replaced where it stands; the written slot
        // is the bucket's value, and the old one abandoned, not released.
        let w = t.update_ind(ZStr::from("p"), Value::Int(9)).expect("p");
        assert_eq!(unsafe { (*w).as_int() }, Some(9));
        assert_eq!(t.find_ind(&ZStr::from("p")), Some(w));
        // An absent key is appended with the plain value, not an indirect.
        assert!(t.update_ind(ZStr::from("q"), Value::Int(3)).is_none());
        assert!(!t
            .find_str(&ZStr::from("q"), str_h(&ZStr::from("q")))
            .is_null());
        // SAFETY: the box is freed.
        drop(unsafe { Box::from_raw(a) });
    }

    #[test]
    fn del_ind_keeps_an_indirect_entry_and_flags_the_empty_target() {
        let mut t = HashTable::new();
        let a = slot(Value::Int(1));
        let p = slot(Value::Int(2));
        t.append_ind(ZStr::from("a"), a);
        t.append_ind(ZStr::from("p"), p);
        // A plain element beside them, whose unlink must move the count.
        t.insert_str_raw(ZStr::from("q"), Value::Int(3));
        let count = t.count;
        assert!(t.del_ind(&ZStr::from("a")));
        // SAFETY: `a` is live.
        assert!(unsafe { (*a).is_undef() });
        // The entry stays, the count does not move, and the flag says the
        // count is stale (C recomputes it lazily in `zend_array_count`).
        assert_eq!(t.count, count);
        assert_ne!(t.flags & HAS_EMPTY_IND, 0);
        // An already-undef target is a failure; the key is still there.
        assert!(!t.del_ind(&ZStr::from("a")));
        assert!(t.find_ind(&ZStr::from("a")).is_none());
        // A plain element unlinks as `remove` does, its old value
        // abandoned (a counted one here would leak by contract, as C's
        // would on a table without a `pDestructor`).
        assert!(t.del_ind(&ZStr::from("q")));
        assert!(t.find_ind(&ZStr::from("q")).is_none());
        assert_eq!(t.count, count - 1_u32);
        // SAFETY: the boxes are freed.
        drop(unsafe { Box::from_raw(a) });
        drop(unsafe { Box::from_raw(p) });
    }

    #[test]
    fn ind_entries_survive_a_resize_pointing_at_their_targets() {
        let mut t = HashTable::new();
        let targets: Vec<*mut Value> = (0..40).map(|i| slot(Value::Int(i))).collect();
        for i in 0..40 {
            let key = ZStr::from(format!("k{i}"));
            t.append_ind(key, targets[i as usize]);
        }
        // Growth moved the buckets, not the targets: every entry still
        // unwraps to its slot, with its value.
        for i in 0..40 {
            let key = ZStr::from(format!("k{i}"));
            let w = t.find_ind(&key).expect("entry");
            assert_eq!(w, targets[i as usize]);
            // SAFETY: the slot is live.
            assert_eq!(unsafe { (*w).as_int() }, Some(i as i64));
        }
        // SAFETY: the boxes are freed.
        for p in targets {
            drop(unsafe { Box::from_raw(p) });
        }
    }

    #[test]
    fn a_symbol_table_left_with_its_compiled_variables_serves_another_frame() {
        let names = [ZStr::from("file"), ZStr::from("n")];
        let (a0, a1) = (slot(Value::Int(1)), slot(Value::UNDEF));
        let mut t = HashTable::with_capacity_mixed(names.len());
        t.append_ind(names[0].clone(), a0);
        t.append_ind(names[1].clone(), a1);
        assert!(t.symtab_holds_only(&names));
        assert!(!t.symtab_holds_only(&names[..1]));
        assert!(!t.symtab_holds_only(&[names[1].clone(), names[0].clone()]));

        // A variable of the code that ran with it: not while it is there,
        // again once it is gone.
        t.symtab_set(ZStr::from("extra"), Value::Int(5));
        assert!(!t.symtab_holds_only(&names));
        assert!(t.symtab_del(&ZStr::from("extra")).is_some());
        assert!(t.symtab_holds_only(&names));

        // An included file's variable of the same name takes the entry
        // over and leaves a value in it, or takes it away.
        let inc = slot(Value::UNDEF);
        // SAFETY: the slots live through the test.
        unsafe {
            t.symtab_attach_cv(names[0].clone(), inc);
            assert_eq!((*inc).as_int(), Some(1));
            assert!(t.symtab_detach_cv(&names[0], inc).is_none());
            assert!(!t.symtab_holds_only(&names), "a value, not an indirect");
            t.symtab_attach_cv(names[0].clone(), a0);
            assert!(t.symtab_holds_only(&names));

            // The frame of the next call.
            let (b0, b1) = (slot(Value::Int(7)), slot(Value::Int(8)));
            let both = [std::ptr::read(b0), std::ptr::read(b1)];
            let block = Box::leak(Box::new(both)).as_mut_ptr();
            t.symtab_point_at(block, 2);
            assert!(t.symtab_holds_only(&names));
            assert_eq!(t.symtab_find_slot(&names[0]), Some(block));
            assert_eq!(t.symtab_find_slot(&names[1]), Some(block.add(1)));
            assert_eq!(t.symtab_get(b"n").and_then(Value::as_int), Some(8));
            drop(Box::from_raw(block.cast::<[Value; 2]>()));
        }
        // No compiled variables at all.
        let empty = HashTable::with_capacity_mixed(0);
        assert!(empty.symtab_holds_only(&[]));
    }

    #[test]
    fn symtab_attach_detach_bind_cached_and_del() {
        let mut t = HashTable::with_capacity_mixed(8);
        assert!(t.symtab_set(ZStr::from("pre"), Value::Int(10)).is_none());

        let cv_pre = slot(Value::UNDEF);
        let cv_new = slot(Value::UNDEF);
        let cv_unset = slot(Value::UNDEF);
        // SAFETY: slots live through the test.
        unsafe {
            t.symtab_attach_cv(ZStr::from("pre"), cv_pre);
            t.symtab_attach_cv(ZStr::from("new"), cv_new);
            t.symtab_attach_cv(ZStr::from("unset"), cv_unset);

            // Existing value moved into CV slot; absent ones are UNDEF.
            assert_eq!((*cv_pre).as_int(), Some(10));
            assert!((*cv_new).is_undef());
            assert!((*cv_unset).is_undef());

            // symtab_bind_cached hits, populates cache, and initializes UNDEF target to null.
            let mut cache_pre = 0usize;
            let p1 = t.symtab_bind_cached(&ZStr::from("pre"), &mut cache_pre);
            assert_eq!(p1, cv_pre);
            assert_ne!(cache_pre, 0);
            assert_eq!(
                t.symtab_bind_cached(&ZStr::from("pre"), &mut cache_pre),
                cv_pre
            );

            let mut cache_new = 0usize;
            let p2 = t.symtab_bind_cached(&ZStr::from("new"), &mut cache_new);
            assert_eq!(p2, cv_new);
            assert!((*cv_new).is_null());

            // Missing dynamic global is added as null and cached.
            let mut cache_dyn = 0usize;
            let p3 = t.symtab_bind_cached(&ZStr::from("dyn"), &mut cache_dyn);
            assert!((*p3).is_null());
            *p3 = Value::Int(77);
            assert_eq!(
                (*t.symtab_bind_cached(&ZStr::from("dyn"), &mut cache_dyn)).as_int(),
                Some(77)
            );

            // symtab_set writes through IS_INDIRECT and returns old value.
            let old = t.symtab_set(ZStr::from("pre"), Value::Int(20));
            assert_eq!(old.and_then(|v| v.as_int()), Some(10));
            assert_eq!((*cv_pre).as_int(), Some(20));

            // symtab_del unsets IS_INDIRECT target and returns old value.
            let del = t.symtab_del(&ZStr::from("pre"));
            assert_eq!(del.and_then(|v| v.as_int()), Some(20));
            assert!((*cv_pre).is_undef());
            assert!(t.symtab_get(b"pre").is_none());

            // symtab_to_array skips UNDEF indirects and includes live ones in order.
            *cv_new = Value::Int(42);
            let snap = t.symtab_to_array();
            assert_eq!(snap.len(), 2);
            assert_eq!(snap.get_str(b"new").and_then(Value::as_int), Some(42));
            assert_eq!(snap.get_str(b"dyn").and_then(Value::as_int), Some(77));

            // Detach moves live CVs back to table and deletes UNDEF ones.
            assert!(t.symtab_detach_cv(&ZStr::from("pre"), cv_pre).is_none());
            assert!(t.symtab_detach_cv(&ZStr::from("new"), cv_new).is_none());
            assert!(t.symtab_detach_cv(&ZStr::from("unset"), cv_unset).is_none());
            assert!((*cv_new).is_undef());
            assert!(t.symtab_get(b"pre").is_none());
            assert!(t.symtab_get(b"unset").is_none());
            assert_eq!(t.symtab_get(b"new").and_then(Value::as_int), Some(42));
            assert_eq!(t.symtab_get(b"dyn").and_then(Value::as_int), Some(77));

            drop(Box::from_raw(cv_pre));
            drop(Box::from_raw(cv_new));
            drop(Box::from_raw(cv_unset));
        }
    }

    #[test]
    fn immutable_persistent_recursive_and_cow() {
        let mut inner = ZArray::new();
        inner
            .make_mut()
            .insert(ZStr::from("k_inner"), Value::Str(ZStr::from("v_inner")));
        let _ = inner.make_mut().push(Value::Int(42));

        let mut outer = ZArray::new();
        outer
            .make_mut()
            .insert(ZStr::from("nested"), Value::Array(inner));
        outer
            .make_mut()
            .insert(ZStr::from("str"), Value::Str(ZStr::from("hello")));
        outer.make_mut().insert_int(7, Value::Bool(true));

        let imm = outer.to_immutable_persistent().expect("should persist");
        assert!(imm.is_immutable());
        assert!(imm.is_uncounted());
        assert!(imm.is_immutable_leaf());
        assert_ne!(imm.table().flags & STATIC_KEYS, 0);

        // Value wrapping an immutable array must be non-refcounted & non-collectable.
        let v = Value::Array(imm.clone());
        assert!(!v.is_refcounted());
        assert_eq!(v.type_info(), crate::ty::ARRAY as u32);

        // Nested array and string values are also immutable / non-refcounted.
        let nested_v = imm.get_str(b"nested").expect("nested");
        assert!(!nested_v.is_refcounted());
        let nested_a = nested_v.as_array().expect("nested array");
        assert!(nested_a.is_immutable());
        assert!(nested_a.is_immutable_leaf());
        let inner_s = nested_a.get_str(b"k_inner").expect("k_inner");
        assert!(!inner_s.is_refcounted());
        assert_eq!(inner_s.as_str().unwrap().as_bytes(), b"v_inner");

        // Cloning and dropping does not mutate or free the immutable array.
        let v2 = v.clone();
        drop(v2);
        assert_eq!(imm.len(), 3);

        // Mutating via Value::as_array_mut performs COW and upgrades type_info to refcounted.
        let mut mv = v.clone();
        mv.as_array_mut().unwrap().insert_int(99, Value::Int(123));
        assert!(mv.is_refcounted());
        assert!(!mv.as_array().unwrap().is_immutable());
        assert_eq!(mv.as_array().unwrap().len(), 4);
        assert_eq!(imm.len(), 3);
        assert!(imm.get_int(99).is_none());

        // Non-constant values (e.g. Reference) must refuse to persist.
        let mut with_ref = ZArray::new();
        let _ = with_ref
            .make_mut()
            .push(Value::Reference(crate::PhpRef::new(Value::Int(1))));
        assert!(with_ref.to_immutable_persistent().is_none());
    }
}
