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
use std::alloc::{self, Layout};
use std::borrow::Cow;
use std::cell::{Cell, UnsafeCell};
use std::fmt;
use std::hash::{BuildHasher, Hasher, RandomState};
use std::marker::PhantomData;
use std::ops::Deref;
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicPtr, AtomicU64, Ordering as Atomic};
use std::sync::OnceLock;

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
/// Sentinel chain link stored in the `u2` (`b_next`) of a [`KEYED`] table's
/// sentinel bucket: unreachable on normal tables, so lookups see it only on
/// chains of depth >= 2 or on a [`KEYED`] table.
const KEYED_END: u32 = u32::MAX - 1;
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
/// No slot below `used` holds a refcounted value (a hole and an `IS_INDIRECT`
/// are not): the values are freed without a walk ([`free_array_with`],
/// `HashTable::destroy`, [`DeepRelease`]) and copied by one `memcpy`
/// ([`HashTable::dup_into`]). It says nothing about holes or about the keys
/// ([`STATIC_KEYS`] does).
///
/// The flag starts set, on the empty table, and is sticky the other way: once
/// cleared it stays clear until the table is emptied, or built anew. A clear
/// flag over uncounted values costs a walk; a set flag over a counted value is
/// a leak, or a use after free once the array was copied. So every way a value
/// can get into a slot clears it, and the ways are these, all in this file, as
/// the fields of [`HashTable`] are private to it:
///
/// * A value stored: [`HashTable::note_value`] looks at it first. `push`,
///   `try_push`, `push_first`, `insert_int` and `insert_int_slow`, `append`
///   (under every insertion into a hash), `insert_str_raw`(`_ref`),
///   `append_packed_at`, `insert_int_if_not_ref`, `insert_sym_if_not_ref`,
///   `assign_packed_int`, `merge_next`, `unshift_iter`, `fill_packed`,
///   `fill_repeated`, `ZArray::from_value_slice`, `single_int_one`,
///   `pair_packed`, `pad_packed`.
/// * Whole runs of slots copied from another table: the flag of the source
///   goes with them. `dup_into` and its cold halves, `slice_packed`,
///   `reverse_packed`, `to_list`, `keys_to_packed`, `concat_lists`,
///   `append_list`, `append_string_keys`, `replace_with`, `splice_packed`,
///   `symtab_dup`.
/// * A slot lent for writing, whatever is then written:
///   [`HashTable::lend_slot`]. Each function here that returns a
///   `&mut Slot`, a `&mut Value`, a `&mut [Value]` or a `*mut Value`:
///   `get*_mut*`, `lean_find_mut`, `entry_at_str_mut`, `at_mut`, `last_mut`,
///   `iter_mut`, `values_mut`, `list_slots_mut`, `lookup*`, `*_lookup_ex`,
///   `push_mut`, `entry_int_or_null`, `entry_str_or_null`, `update_ind`, and
///   the symbol table's `symtab_*`. That is where `FETCH_DIM_W`/`RW`,
///   `ASSIGN_DIM_OP`, `foreach` by reference, `array_walk()`, the static and
///   property tables, `extract()` and `unserialize()` get their slots; the
///   sorts that take values apart from their slots go through
///   `list_slots_mut` or build the table anew.
///
/// Outside this file a slot is written through a pointer that was read from a
/// shared table in two places only: `ASSIGN_DIM`'s store into a list
/// (`zend_execute.rs`), which calls `note_value`, and a fetched element found
/// again after user code ran (`held.rs`), which asks for it with `get_mut`.
/// Moving values between the slots of one table, and taking them out, needs
/// nothing. Debug builds check the flag wherever it is relied on
/// (`HashTable::assert_uncounted`).
const UNCOUNTED_VALS: u32 = 1 << 17;
/// The chains are chosen by SipHash with a random per-process secret instead
/// of raw `h`; `mask == u32::MAX`, `cap == 1`, `used >= 1`, and `*(data - 4)`
/// holds `real_cap` (the index of the trailing sentinel bucket). Never set on
/// a packed table.
const KEYED: u32 = 1 << 18;
/// More buckets on one chain than uncrafted keys ever produce.
const CHAIN_LIMIT: u32 = 64;
/// Hash tables smaller than this (`8..=64`) can never exceed `CHAIN_LIMIT`
/// and skip virtual-cap checkpoints entirely.
const CHECK_CAP_THRESHOLD: u32 = 128;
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
        let mut keys: Box<[ArrayKey]> = Box::default();
        // (The process's, whatever the first list so long is made for.)
        crate::string::lasting(&mut || {
            keys = (base..).take(KEY_CHUNK).map(ArrayKey::Int).collect();
        });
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

/// Process-wide secret for [`KEYED`] tables (arrays move across threads).
fn keyed_hasher() -> impl Hasher {
    static SECRET: OnceLock<RandomState> = OnceLock::new();
    SECRET.get_or_init(RandomState::new).build_hasher()
}

/// The SipHash bucket selector for an integer key in a [`KEYED`] table.
fn keyed_int(k: u64) -> u32 {
    let mut h = keyed_hasher();
    h.write_u64(k);
    h.finish() as u32
}

/// The SipHash bucket selector for a string key in a [`KEYED`] table.
fn keyed_bytes(key: &[u8]) -> u32 {
    let mut h = keyed_hasher();
    h.write(key);
    h.finish() as u32
}

/// Next virtual inline-append ceiling for a normal hash table with `used`
/// buckets and allocation size `alloc_cap`. Tables with `alloc_cap < 128`
/// keep `cap == alloc_cap`; larger tables checkpoint every `32..=95` appends
/// (mean ~64) using a fast per-thread PRNG seeded from [`keyed_hasher`].
#[inline]
fn next_check_cap(used: u32, alloc_cap: u32) -> u32 {
    if alloc_cap < CHECK_CAP_THRESHOLD {
        return alloc_cap;
    }
    thread_local! {
        static RNG: Cell<u64> = Cell::new({
            let stack_addr = 0u8;
            let mut h = keyed_hasher();
            h.write_usize(std::ptr::from_ref(&stack_addr) as usize);
            h.finish() | 1
        });
    }
    let step = RNG.with(|c| {
        let mut x = c.get();
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        c.set(x);
        32 + ((x as u32) & 63)
    });
    used.saturating_add(step).min(alloc_cap).max(1)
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
    /// `HASH_FLAG_*` and ours. Beside the two fields above, as in C: a
    /// lookup reads these three, and an array's block (48 bytes) lies across
    /// two cache lines more often the further apart they are.
    flags: u32,
    /// `nNumUsed`: elements stored, holes included.
    used: u32,
    /// `nNumOfElements`.
    count: u32,
    /// `nInternalPointer`.
    pos: u32,
    /// `nTableSize`: elements there is room for; 0 before the first one.
    cap: u32,
    /// `nNextFreeElement`; `i64::MIN` until an integer key is used.
    next_free: i64,
}

const _: () = assert!(size_of::<HashTable>() == 40);

/// Whether two string blocks of the same length, 32 bytes or more
/// ([`string::eq_quick`]'s `None`), hold the same bytes: compared in place,
/// sixteen bytes at a time, so that a hash probe with a long key (a class
/// name built anew) needs no call.
#[inline(always)]
#[allow(clippy::inline_always)] // a loop in the probe, in place of a call
fn eq_long_in_place(a: &ZStr, b: &ZStr) -> bool {
    std::hint::cold_path();
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if !string::INLINE_SHORT {
        // (There `eq_quick` settles no block, whatever its length.)
        return a == b;
    }
    let n = a.len();
    debug_assert!(n == b.len() && n >= 16);
    // SAFETY: both hold `n` bytes, at least 16; `i + 16 < n` in the loop.
    unsafe {
        let word = |s: &[u8], at: usize| s.as_ptr().add(at).cast::<u128>().read_unaligned();
        let mut i = 0;
        while i + 16 < n {
            if word(a, i) != word(b, i) {
                return false;
            }
            i += 16;
        }
        // The last sixteen, some of them over again.
        word(a, n - 16) == word(b, n - 16)
    }
}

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

/// Layout of a [`KEYED`] hash block of `real_cap` elements:
/// `[keyed_heads: real_cap * 4][pad: 4][sentinel_head: 4][buckets: real_cap * 32][sentinel_bucket: 32]`.
/// `self.data` points at `buckets[0]`; `*(data - 4) == real_cap`.
#[inline(always)]
fn keyed_layout(real_cap: u32) -> Layout {
    // SAFETY: `real_cap <= MAX_SIZE`, so `40 + real_cap * 36` cannot overflow `isize::MAX`.
    unsafe { Layout::from_size_align_unchecked(40 + real_cap as usize * 36, 8) }
}

/// The address every table without a block points at: just past two empty
/// chain heads.
#[inline(always)]
const fn no_data() -> NonNull<u8> {
    // One past the end of the static.
    const {
        NonNull::new(
            (&raw const EMPTY_HEADS)
                .cast::<u8>()
                .wrapping_add(8)
                .cast_mut(),
        )
        .unwrap()
    }
}

/// `type_flags` in the word a value's type is read with (`Z_TYPE_INFO`):
/// not 0 if the value holds a counted block.
const COUNTED_INFO: u32 = 0xff << 8;

/// A value's `u1`: its type in the low byte, `type_flags` in the next.
///
/// # Safety
/// `p` is an initialised element slot.
#[inline(always)]
#[allow(clippy::inline_always)] // one load
#[allow(clippy::cast_ptr_alignment)] // a value is 8-aligned
unsafe fn type_info(p: *const u8) -> u32 {
    // SAFETY: inside the value.
    unsafe { p.add(crate::value::TYPE_OFFSET).cast::<u32>().read() }
}

/// Up to how many elements a copy looks at each one by itself: it is done
/// before a test for several at once has paid.
const SMALL: usize = 16;

/// The type in the word [`type_info`] reads (`Z_TYPE`).
#[inline(always)]
#[allow(clippy::inline_always)] // the low byte of a word
#[allow(clippy::cast_possible_truncation)] // meant: the byte
const fn type_of(info: u32) -> u8 {
    info as u8
}

/// How many elements the loops over a whole table look at in one go.
const GROUP: usize = 4;

/// Whether one of the [`GROUP`] elements from `p` on, `STEP` bytes each,
/// holds a counted block: one test for all of them.
///
/// # Safety
/// `p` is the first of as many initialised element slots.
#[inline(always)]
#[allow(clippy::inline_always)] // the test in front of a loop's body
unsafe fn any_counted<const STEP: usize>(p: *const u8) -> bool {
    // SAFETY: the caller's.
    unsafe {
        let infos = type_info(p)
            | type_info(p.add(STEP))
            | type_info(p.add(2 * STEP))
            | type_info(p.add(3 * STEP));
        infos & COUNTED_INFO != 0
    }
}

/// `zend_array_dup_value` of a reference whose bits were copied to `to`: one
/// more handle of it, or, when no one but the copied array (`source`) holds
/// it, its value, unless that is the copied array itself.
///
/// # Safety
/// `rc` is the block of a live reference; `to` holds a bitwise copy of its
/// value whose count is not raised yet.
#[inline(never)]
#[allow(clippy::cast_ptr_alignment)] // counted blocks and values are 8-aligned
unsafe fn dup_ref(to: *mut u8, rc: *mut u32, source: *const HashTable) {
    // SAFETY: the caller's. The value's first 12 bytes are the word and
    // `u1`; `u2` stays (a bucket's chain link is there).
    unsafe {
        let count = *rc;
        if count != 1 {
            *rc = count.wrapping_add(1);
            return;
        }
        let held = (*(&raw const rc).cast::<crate::PhpRef>())
            .as_ptr()
            .cast::<u8>()
            .cast_const();
        let info = type_info(held);
        if type_of(info) == ty::ARRAY && ptr::eq((*held.cast::<ZArray>()).table(), source) {
            *rc = 2;
            return;
        }
        ptr::copy_nonoverlapping(held, to, 8);
        to.add(crate::value::TYPE_OFFSET).cast::<u32>().write(info);
        if info & COUNTED_INFO != 0 {
            let counted = held.cast::<*mut u32>().read();
            *counted = (*counted).wrapping_add(1);
        }
    }
}

/// `zend_array_dup_value` for the element at `s` of the table `source`,
/// whose bits were copied to what `to` gives: what it holds gets one more
/// count; a reference with no other holder is copied as its value.
///
/// # Safety
///
/// `s` is an initialised element slot, and `to` gives a bitwise copy of it.
#[inline(always)]
#[allow(clippy::inline_always)] // the body of the loops over a table
#[allow(clippy::cast_ptr_alignment)] // counted blocks and values are 8-aligned
unsafe fn dup_count(s: *const u8, to: impl FnOnce() -> *mut u8, source: *const HashTable) {
    // SAFETY: the caller's. (Read from the source: the copy's bytes were
    // written in larger pieces, which a load of a smaller one waits for.)
    unsafe {
        let info = type_info(s);
        if info & COUNTED_INFO != 0 {
            let rc = s.cast::<*mut u32>().read();
            if unexpected(type_of(info) == ty::REFERENCE) {
                dup_ref(to(), rc, source);
            } else {
                *rc = (*rc).wrapping_add(1);
            }
        }
    }
}

/// [`dup_count`] of a value already copied to `p` alone.
///
/// # Safety
///
/// `p` holds a bitwise copy of an element of `source`.
#[inline(always)]
#[allow(clippy::inline_always)] // as `dup_count`
unsafe fn dup_value(p: *mut u8, source: *const HashTable) {
    // SAFETY: the caller's.
    unsafe { dup_count(p, || p, source) }
}

/// [`dup_counts`] of a small table, one element after the other, each one
/// copied first with `COPY`. (One pointer runs, the type is compared where it
/// lies: the fewest instructions for an element.)
///
/// # Safety
///
/// As [`dup_counts`], with `n` at least 1; with `COPY`, `dst` has room for the
/// elements and lies elsewhere.
#[inline(always)]
#[allow(clippy::inline_always)] // the loops of `dup_into`
#[allow(clippy::cast_ptr_alignment)] // counted blocks and values are 8-aligned
unsafe fn dup_each<const STEP: usize, const KEYS: bool, const COPY: bool>(
    src: *const u8,
    dst: *mut u8,
    n: usize,
    source: *const HashTable,
) {
    debug_assert!(n != 0);
    // SAFETY: the caller's; every element below `n` is visited once.
    unsafe {
        let end = src.add(n * STEP);
        let mut s = src;
        loop {
            let to = || dst.add(s.offset_from_unsigned(src));
            if COPY {
                ptr::copy_nonoverlapping(s, to(), STEP);
            }
            // (Read from the source, as in `dup_count`.)
            if *s.add(crate::value::TYPE_OFFSET + 1) != 0 {
                let rc = s.cast::<*mut u32>().read();
                if unexpected(*s.add(crate::value::TYPE_OFFSET) == ty::REFERENCE) {
                    dup_ref(to(), rc, source);
                } else {
                    *rc = (*rc).wrapping_add(1);
                }
            }
            if KEYS {
                key_addref_of(*b_key(s.cast_mut().cast()));
            }
            s = s.add(STEP);
            if s == end {
                return;
            }
        }
    }
}

/// Raises the counts of what the `n` elements from `src` on hold (`STEP`
/// bytes each: a list's or a hash's), whose bits were copied to `dst`, and
/// with `KEYS` those of their string keys. `n` is at least 1.
///
/// # Safety
///
/// `src` holds `n` initialised elements of `source`, `dst` a bitwise copy.
#[inline(always)]
#[allow(clippy::inline_always)] // the loops of `dup_into`
#[allow(clippy::cast_ptr_alignment)] // a bucket is 8-aligned
unsafe fn dup_counts<const STEP: usize, const KEYS: bool>(
    src: *const u8,
    dst: *mut u8,
    n: usize,
    source: *const HashTable,
) {
    // SAFETY: the caller's; every element below `n` is visited once.
    unsafe {
        if n <= SMALL {
            return dup_each::<STEP, KEYS, false>(src, dst, n, source);
        }
        let key = |s: *const u8| {
            if KEYS {
                key_addref_of(*b_key(s.cast_mut().cast()));
            }
        };
        let mut i = 0;
        while i + GROUP <= n {
            let (s, to) = (src.add(i * STEP), dst.add(i * STEP));
            if any_counted::<STEP>(s) {
                dup_count(s, || to, source);
                dup_count(s.add(STEP), || to.add(STEP), source);
                dup_count(s.add(2 * STEP), || to.add(2 * STEP), source);
                dup_count(s.add(3 * STEP), || to.add(3 * STEP), source);
            }
            key(s);
            key(s.add(STEP));
            key(s.add(2 * STEP));
            key(s.add(3 * STEP));
            i += GROUP;
        }
        while i < n {
            let s = src.add(i * STEP);
            dup_count(s, || dst.add(i * STEP), source);
            key(s);
            i += 1;
        }
    }
}

/// `zend_array_dup_packed_elements`: the `n` elements of a list from `src` on
/// copied to `dst` and their counts raised: a small list in one pass, a longer
/// one as a block first.
///
/// # Safety
///
/// `src` holds `n` initialised slots of `source`, at least 1; `dst` has room
/// for them and lies elsewhere.
#[inline(always)]
#[allow(clippy::inline_always)] // two loops
unsafe fn dup_packed_elements(src: *const u8, dst: *mut u8, n: usize, source: *const HashTable) {
    // SAFETY: the caller's; every slot below `n` is copied once.
    unsafe {
        if n > SMALL {
            ptr::copy_nonoverlapping(src, dst, n * 16);
            dup_counts::<16, false>(src, dst, n, source);
        } else {
            dup_each::<16, false, true>(src, dst, n, source);
        }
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

/// Raises the count of the string the key of a bucket holds, if there is one
/// and it is counted.
///
/// # Safety
/// `word` is the key of an initialised bucket.
#[inline(always)]
#[allow(clippy::inline_always)] // two tests in the loops over a table
unsafe fn key_addref_of(word: usize) {
    // (No key becomes 1, which has a bit an uncounted one has: one test.)
    let word = word + usize::from(word == 0);
    // SAFETY: the caller's.
    unsafe { key_addref(word as u64) }
}

/// Raises the counts of the keys of `n` buckets at `src`, whose values are
/// uncounted: the rest of [`dup_counts`]. Out of line: it is one loop
/// for the copies of [`HashTable::dup_into`], and takes as long as its walk.
///
/// # Safety
/// `src` holds `n` initialised buckets, just copied.
#[inline(never)]
#[allow(clippy::cast_ptr_alignment)] // a bucket is 8-aligned
unsafe fn dup_key_counts(src: *const u8, n: usize) {
    // SAFETY: the caller's; a key word is 0, or a string's (`key_addref`).
    unsafe {
        for i in 0..n {
            let kw = src.add(i * 32 + 24).cast::<u64>().read();
            if kw != 0 {
                key_addref(kw);
            }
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
            flags: PACKED | STATIC_KEYS | UNCOUNTED_VALS,
            next_free: i64::MIN,
        }
    }

    /// `v` is about to be stored in a slot: [`UNCOUNTED_VALS`] goes when it is
    /// refcounted. (The flag is looked at first: a table that has held a
    /// counted value is done after one test, and the flags' word is written
    /// once in its life, as in [`Self::has_counted_key`].)
    #[inline(always)]
    #[allow(clippy::inline_always)] // two tests in each store
    pub fn note_value(&mut self, v: &Value) {
        if self.flags & UNCOUNTED_VALS != 0 && v.is_refcounted() {
            self.flags &= !UNCOUNTED_VALS;
        }
    }

    /// A slot is lent for writing: anything may be in it afterwards
    /// ([`UNCOUNTED_VALS`]).
    #[inline(always)]
    #[allow(clippy::inline_always)] // one test in each fetch for writing
    fn lend_slot(&mut self) {
        if self.flags & UNCOUNTED_VALS != 0 {
            self.flags &= !UNCOUNTED_VALS;
        }
    }

    /// Says of a table just filled whether its values are all uncounted.
    #[inline(always)]
    #[allow(clippy::inline_always)] // one store
    fn set_uncounted(&mut self, all: bool) {
        if all {
            self.flags |= UNCOUNTED_VALS;
        } else {
            self.flags &= !UNCOUNTED_VALS;
        }
    }

    /// Debug builds, wherever [`UNCOUNTED_VALS`] is relied on: it is true.
    #[cfg(debug_assertions)]
    fn assert_uncounted(&self) {
        if self.flags & UNCOUNTED_VALS == 0 {
            return;
        }
        for i in 0..self.used {
            // SAFETY: every slot below `used` is initialised.
            let v = unsafe { &*self.value_at(i) };
            assert!(
                !v.is_refcounted(),
                "UNCOUNTED_VALS is set, but slot {i} of {} holds a counted {:?}",
                self.used,
                v.ty()
            );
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

    /// Whether the table is known to hold no refcounted value
    /// (`UNCOUNTED_VALS`), so that it can be part of no cycle. `false` says
    /// only that nobody knows.
    #[inline(always)]
    #[must_use]
    pub fn holds_only_uncounted(&self) -> bool {
        self.flags & UNCOUNTED_VALS != 0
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

    /// Real allocated capacity of an initialized hash-mode table.
    #[inline(always)]
    fn hash_cap(&self) -> u32 {
        debug_assert!(!self.is_packed() && self.cap != 0);
        if unexpected(self.flags & KEYED != 0) {
            // SAFETY: a `KEYED` block stores `real_cap` at `*(data - 4)`.
            unsafe { self.keyed_real_cap() }
        } else {
            self.mask.wrapping_neg()
        }
    }

    /// Real allocated capacity of a [`KEYED`] table (stored in `sentinel_head` at `data - 4`).
    #[inline(always)]
    unsafe fn keyed_real_cap(&self) -> u32 {
        debug_assert!(self.flags & KEYED != 0);
        // SAFETY: a `KEYED` block stores `real_cap` at `data - 4`.
        unsafe { *self.data.as_ptr().cast::<u32>().offset(-1) }
    }

    /// Chain head inside the `keyed_heads` array of a [`KEYED`] table.
    #[inline(always)]
    unsafe fn keyed_head(&self, h: u32) -> *mut u32 {
        // SAFETY: `keyed_heads` spans `[data - 8 - real_cap * 4 .. data - 8]`,
        // and `(h | real_mask) as i32` is in `[-real_cap, -1]`.
        unsafe {
            let real_cap = self.keyed_real_cap();
            let real_mask = (real_cap as i32).wrapping_neg() as u32;
            self.data
                .as_ptr()
                .sub(8)
                .cast::<u32>()
                .offset((h | real_mask) as i32 as isize)
        }
    }

    /// The head of the chain bucket `b` belongs to, whose `h` is `h`.
    ///
    /// # Safety
    /// `b` is a live bucket of this hash table.
    #[inline(always)]
    unsafe fn head_of(&self, b: *mut Bucket, h: u64) -> *mut u32 {
        // SAFETY: the caller's.
        unsafe {
            if unexpected(self.flags & KEYED != 0) {
                self.keyed_head_of(b)
            } else {
                self.head(h as u32)
            }
        }
    }

    #[cold]
    #[inline(never)]
    unsafe fn keyed_head_of(&self, b: *mut Bucket) -> *mut u32 {
        // SAFETY: `b` is a live bucket of this `KEYED` table.
        unsafe {
            let kh = if *b_key(b) == 0 {
                keyed_int(*b_h(b))
            } else {
                keyed_bytes((*b_key(b).cast::<ZStr>()).as_bytes())
            };
            self.keyed_head(kh)
        }
    }

    /// Resets all chain heads of a hash-mode table to `INVALID` (preserving
    /// a [`KEYED`] table's sentinel head at `data - 4`).
    #[inline]
    unsafe fn clear_hash_heads(&mut self) {
        // SAFETY: caller guarantees an initialized hash-mode table.
        unsafe {
            if unexpected(self.flags & KEYED != 0) {
                let real_cap = self.keyed_real_cap();
                ptr::write_bytes(
                    self.data.as_ptr().sub(8 + real_cap as usize * 4),
                    0xff,
                    real_cap as usize * 4,
                );
            } else {
                let real_cap = self.mask.wrapping_neg();
                Self::fill_empty_heads(self.data.as_ptr().sub(real_cap as usize * 4), real_cap);
            }
        }
    }

    /// Allocates a [`KEYED`] hash block of `real_cap` elements with all
    /// `keyed_heads` set to `INVALID`, `sentinel_head = real_cap`, and the
    /// trailing sentinel bucket initialised to `(h = 0, key = 1, next = KEYED_END)`.
    #[cold]
    #[inline(never)]
    fn keyed_alloc(real_cap: u32) -> NonNull<u8> {
        debug_assert!(real_cap.is_power_of_two() && real_cap >= MIN_SIZE);
        let layout = keyed_layout(real_cap);
        // SAFETY: non-zero-sized layout; all heads and the sentinel bucket are
        // written before anything reads them.
        unsafe {
            let p = alloc::alloc(layout);
            if p.is_null() {
                alloc::handle_alloc_error(layout);
            }
            let heads_bytes = real_cap as usize * 4;
            ptr::write_bytes(p, 0xff, heads_bytes);
            let data = p.add(8 + heads_bytes);
            data.cast::<u32>().offset(-2).write(0);
            data.cast::<u32>().offset(-1).write(real_cap);
            let s = data.cast::<Bucket>().add(real_cap as usize);
            ptr::write(&raw mut (*s).val, Value::UNDEF);
            *b_next(s) = KEYED_END;
            *b_h(s) = 0;
            *b_key(s) = 1;
            NonNull::new_unchecked(data)
        }
    }

    /// Frees a [`KEYED`] hash block without dropping elements.
    #[cold]
    #[inline(never)]
    unsafe fn free_keyed_block(&self) {
        // SAFETY: `self` owns a `KEYED` block allocated by `keyed_alloc`.
        unsafe {
            let real_cap = self.keyed_real_cap();
            alloc::dealloc(
                self.data.as_ptr().sub(8 + real_cap as usize * 4),
                keyed_layout(real_cap),
            );
        }
    }

    /// Resets a [`KEYED`] table whose `used` just dropped to `0` back into a
    /// small normal hash block so the `KEYED => used >= 1 && cap == 1` invariant
    /// always holds.
    #[cold]
    #[inline(never)]
    unsafe fn keyed_reset_empty(&mut self) {
        debug_assert!(self.flags & KEYED != 0 && self.used == 0 && self.count == 0);
        // SAFETY: all live elements have already been removed; replacing the
        // keyed block with a fresh `MIN_SIZE` normal hash block keeps
        // `is_initialized() == true` and `!is_packed()`.
        unsafe {
            self.free_keyed_block();
        }
        self.data = Self::hash_alloc(MIN_SIZE);
        self.cap = MIN_SIZE;
        self.mask = (MIN_SIZE as i32).wrapping_neg() as u32;
        self.flags &= !KEYED;
    }

    /// `find_int` in a [`KEYED`] table.
    #[cold]
    #[inline(never)]
    fn keyed_find_int(&self, k: i64) -> *mut Bucket {
        if self.is_packed() || self.flags & KEYED == 0 {
            return ptr::null_mut();
        }
        // SAFETY: `self` is a `KEYED` table; `keyed_heads` chains terminate at `INVALID`.
        unsafe {
            let mut i = *self.keyed_head(keyed_int(k as u64));
            while i != INVALID {
                let b = self.bucket(i);
                if *b_h(b) == k as u64 && *b_key(b) == 0 {
                    return b;
                }
                i = *b_next(b);
            }
        }
        ptr::null_mut()
    }

    /// `find_str` and `find_bytes` in a [`KEYED`] table.
    #[cold]
    #[inline(never)]
    fn keyed_find_bytes(&self, key: &[u8], h: u64) -> *mut Bucket {
        if self.is_packed() || self.flags & KEYED == 0 {
            return ptr::null_mut();
        }
        // SAFETY: `self` is a `KEYED` table; `keyed_heads` chains terminate at `INVALID`.
        unsafe {
            let mut i = *self.keyed_head(keyed_bytes(key));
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
                self.flags &= !(PACKED | KEYED);
            } else {
                self.packed_to_hash();
            }
        }
    }

    /// Whether C's table of `size` elements, a list with `count` of them,
    /// becomes a hash when integer key `h` past its end is added.
    fn list_ends_before(h: u64, size: u64, count: u64) -> bool {
        h >= size && !((h >> 1) < size && (size >> 1) < count)
    }

    /// To be called before integer key `k` is stored in a table C made with
    /// `zend_new_array_singleton()`, whose size starts at 1 instead of 8: a
    /// list becomes a hash where C's does, the key being too far past its
    /// end. (`array_rand()` and `debug_zval_dump()` show which it is.)
    pub fn singleton_key(&mut self, k: i64) {
        // C's size: it has doubled as often as the elements needed.
        let size = u64::from(self.used.max(1).next_power_of_two());
        if self.is_packed() && Self::list_ends_before(k as u64, size, u64::from(self.count)) {
            self.ensure_hash();
        }
    }

    /// [`singleton_key`](Self::singleton_key) for all the keys of a table at
    /// once, after nothing but additions to it.
    pub fn settle_singleton(&mut self) {
        if !self.is_packed() {
            return;
        }
        let (mut size, mut count) = (1u64, 0u64);
        for i in 0..self.used {
            // SAFETY: every slot below `used` is initialised.
            if unsafe { (*self.slots().add(i as usize)).is_undef() } {
                continue;
            }
            let h = u64::from(i);
            if Self::list_ends_before(h, size, count) {
                self.ensure_hash();
                return;
            }
            if h >= size {
                size *= 2;
            }
            count += 1;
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

    /// The size of the block of the elements.
    fn block_size(&self) -> usize {
        if self.cap == 0 {
            return 0;
        }
        let layout = if self.flags & PACKED != 0 {
            packed_layout(self.cap)
        } else if unexpected(self.flags & KEYED != 0) {
            // SAFETY: `KEYED` is set, so the table owns a `keyed_alloc` block.
            keyed_layout(unsafe { self.keyed_real_cap() })
        } else {
            // (Not `cap`: from 128 slots up that is the next checkpoint.)
            hash_layout(self.mask.wrapping_neg())
        };
        layout.size()
    }

    /// This table's block, if it has one and is not keyed, and its size.
    fn block(&self) -> (*const u8, usize) {
        debug_assert!(self.cap != 0 && self.flags & KEYED == 0);
        let (before, layout) = if self.is_packed() {
            (8, packed_layout(self.cap))
        } else {
            let cap = self.mask.wrapping_neg();
            (cap as usize * 4, hash_layout(cap))
        };
        (self.data.as_ptr().wrapping_sub(before), layout.size())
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
            } else if unexpected(self.flags & KEYED != 0) {
                self.free_keyed_block();
            } else {
                let real_cap = self.mask.wrapping_neg();
                alloc::dealloc(
                    self.data.as_ptr().sub(real_cap as usize * 4),
                    hash_layout(real_cap),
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

    /// `zend_hash_packed_to_hash`, with room for one more element. The
    /// holes of the list go, so an element's position can change.
    #[cold]
    #[inline(never)]
    fn packed_to_hash(&mut self) {
        // C ends in `zend_hash_rehash`, which squeezes the holes out and so
        // makes room; without holes a full block has to double.
        let double = self.used >= self.cap && self.used == self.count;
        self.packed_to_hash_sized(self.cap << u32::from(double));
    }

    /// [`Self::packed_to_hash`] for an integer key above the list's, as
    /// `_zend_hash_index_add_or_update_i` does it: a full block doubles even
    /// if it has holes. (The size decides later whether a table stays a list
    /// and when its holes go, which `array_rand()` can tell.)
    #[cold]
    #[inline(never)]
    fn packed_to_hash_for_int(&mut self) {
        let double = self.used >= self.cap;
        self.packed_to_hash_sized(self.cap << u32::from(double));
    }

    /// [`Self::packed_to_hash`] for a sort, which adds nothing: the size
    /// stays.
    #[cold]
    #[inline(never)]
    fn packed_to_hash_to_sort(&mut self) {
        self.packed_to_hash_sized(self.cap);
    }

    /// The conversion to a hash of `cap` buckets, at least as many as there
    /// are slots.
    fn packed_to_hash_sized(&mut self, cap: u32) {
        debug_assert!(self.is_packed() && cap >= self.cap);
        let (old, old_cap, used) = (self.slots(), self.cap, self.used);
        if old_cap == 0 {
            self.flags &= !(PACKED | KEYED);
            return;
        }
        let holes = used != self.count;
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
                ptr::write(&raw mut (*b).val, val);
                *b_h(b) = u64::from(i);
                *b_key(b) = 0;
                if !holes {
                    let head = heads.offset((i | mask) as i32 as isize);
                    *b_next(b) = *head;
                    *head = i;
                }
            }
            alloc::dealloc(old.cast::<u8>().sub(8), packed_layout(old_cap));
            self.data = data;
            self.cap = next_check_cap(used, cap);
            self.mask = mask;
        }
        self.flags &= !(PACKED | KEYED);
        if holes {
            self.rehash();
        }
    }

    /// `zend_hash_do_resize`: makes room for one more bucket, by squeezing
    /// out the holes when there are enough of them, else by doubling. (Three
    /// functions, reached by tail calls: none saves registers for another.)
    #[inline(never)]
    fn hash_grow(&mut self) {
        debug_assert!(!self.is_packed());
        if self.cap == 0 {
            self.hash_first_block();
        } else if self.used > self.count + (self.count >> 5) {
            self.rehash();
        } else {
            self.hash_double();
        }
    }

    /// `zend_hash_real_init_mixed`: the first block of a hash.
    #[inline(never)]
    fn hash_first_block(&mut self) {
        let cap = self.first_size();
        self.data = Self::hash_alloc(cap);
        self.mask = (cap as i32).wrapping_neg() as u32;
        self.cap = next_check_cap(0, cap);
    }

    /// [`Self::hash_grow`] of a hash without holes worth squeezing out: a
    /// block twice the size.
    #[inline(never)]
    fn hash_double(&mut self) {
        if unexpected(self.flags & KEYED != 0) {
            // SAFETY: `self` is a `KEYED` table with `used <= real_cap`.
            unsafe {
                let old_cap = self.keyed_real_cap();
                assert!(
                    old_cap < MAX_SIZE,
                    "Possible integer overflow in memory allocation"
                );
                let cap = old_cap * 2;
                let data = Self::keyed_alloc(cap);
                ptr::copy_nonoverlapping(
                    self.data.as_ptr(),
                    data.as_ptr(),
                    self.used as usize * 32,
                );
                self.free_keyed_block();
                self.data = data;
                self.mask = u32::MAX;
                self.cap = 1;
                self.keyed_rechain();
            }
            return;
        }
        let old_cap = self.mask.wrapping_neg();
        assert!(
            old_cap < MAX_SIZE,
            "Possible integer overflow in memory allocation"
        );
        let (old, cap) = (self.data, old_cap * 2);
        let data = Self::hash_alloc(cap);
        // SAFETY: the buckets move as bytes; the old block is freed without
        // dropping them.
        unsafe {
            ptr::copy_nonoverlapping(old.as_ptr(), data.as_ptr(), self.used as usize * 32);
            alloc::dealloc(old.as_ptr().sub(old_cap as usize * 4), hash_layout(old_cap));
        }
        self.data = data;
        self.mask = (cap as i32).wrapping_neg() as u32;
        self.cap = next_check_cap(self.used, cap);
        // SAFETY: the heads are empty and every bucket below `used` is
        // initialised.
        unsafe { self.rechain() };
    }

    /// Links every live bucket into its chain; the heads are empty.
    unsafe fn rechain(&mut self) {
        if unexpected(self.flags & KEYED != 0) {
            // SAFETY: the caller's.
            return unsafe { self.keyed_rechain() };
        }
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

    /// `rechain` for a [`KEYED`] table (`keyed_heads` are already `INVALID`).
    #[cold]
    #[inline(never)]
    unsafe fn keyed_rechain(&mut self) {
        // SAFETY: caller guarantees `self` is `KEYED`, buckets `0..used` are
        // initialized, and `keyed_heads` are empty (`INVALID`).
        unsafe {
            for i in 0..self.used {
                let b = self.bucket(i);
                if (*b).val.is_def() {
                    let head = self.keyed_head_of(b);
                    *b_next(b) = *head;
                    *head = i;
                }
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
            self.clear_hash_heads();
            let mut to = 0u32;
            let mut iter_pos = if iters {
                self.iterators_lower_pos(0)
            } else {
                u32::MAX
            };
            for from in 0..self.used {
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
                // So does the internal pointer. One past the last element
                // stays where it was, beyond the new end: an element appended
                // next is not the current one, as an iterator's is.
                if self.pos > to && self.pos <= from {
                    self.pos = to;
                }
                to += 1;
            }
            if to == 0 {
                self.pos = 0;
            }
            self.used = to;
            if iters {
                // Past-the-end iterators pick up elements appended next.
                self.iterators_update(old_used, to);
            }
            if unexpected(self.flags & KEYED != 0) {
                if to == 0 {
                    self.keyed_reset_empty();
                } else {
                    self.keyed_rechain();
                }
            } else {
                self.cap = next_check_cap(to, self.mask.wrapping_neg());
                self.rechain();
            }
        }
    }

    // -- lookup -------------------------------------------------------------

    /// `zend_hash_index_find_bucket`: null when there is none.
    #[inline(always)]
    fn find_int(&self, k: i64) -> *mut Bucket {
        // SAFETY: chain indices are below `used` (or `real_cap` for a `KEYED`
        // table's sentinel bucket, whose `key == 1 != 0` never matches and
        // whose `next == KEYED_END`); a table with no block reads `EMPTY_HEADS`.
        unsafe {
            let mut i = *self.head(k as u32);
            if i == INVALID {
                return ptr::null_mut();
            }
            loop {
                let b = self.bucket(i);
                // `p->h == h && !p->key`
                if *b_h(b) == k as u64 && *b_key(b) == 0 {
                    return b;
                }
                i = *b_next(b);
                if i == INVALID {
                    return ptr::null_mut();
                }
                if unexpected(i == KEYED_END) {
                    return self.keyed_find_int(k);
                }
            }
        }
    }

    /// Zero-call leaf variant of [`find_int`](Self::find_int): returns `Err(())`
    /// only on a [`KEYED`] table so callers stay leaf functions on normal paths.
    #[inline(always)]
    fn find_int_fast(&self, k: i64) -> Result<*mut Bucket, ()> {
        // SAFETY: as in `find_int`.
        unsafe {
            let mut i = *self.head(k as u32);
            if i == INVALID {
                return Ok(ptr::null_mut());
            }
            loop {
                let b = self.bucket(i);
                if *b_h(b) == k as u64 && *b_key(b) == 0 {
                    return Ok(b);
                }
                i = *b_next(b);
                if i == INVALID {
                    return Ok(ptr::null_mut());
                }
                if unexpected(i == KEYED_END) {
                    return Err(());
                }
            }
        }
    }

    /// `zend_hash_find_bucket`: null when there is none.
    #[inline(always)]
    fn find_str(&self, s: &ZStr, h: u64) -> *mut Bucket {
        let (bits, same) = s.identity();
        // SAFETY: as in `find_int`; every string hash has bit 63 set (`h != 0`),
        // so a `KEYED` table's sentinel bucket (`h == 0`) never matches.
        unsafe {
            let mut i = *self.head(h as u32);
            if i == INVALID {
                return ptr::null_mut();
            }
            loop {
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
                if i == INVALID {
                    return ptr::null_mut();
                }
                if unexpected(i == KEYED_END) {
                    return self.keyed_find_bytes(s.as_bytes(), h);
                }
            }
        }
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
        // SAFETY: as in `find_str`.
        unsafe {
            let mut i = *self.head(h as u32);
            if i == INVALID {
                return Ok(ptr::null_mut());
            }
            loop {
                let b = self.bucket(i);
                if *b_h(b) == h && *b_key(b) != 0 {
                    if (*b_key(b) ^ bits) & same == 0 {
                        return Ok(b);
                    }
                    if same == usize::MAX {
                        let key = &*b_key(b).cast::<ZStr>();
                        match string::eq_quick(key, s) {
                            Some(true) => return Ok(b),
                            Some(false) => {}
                            None => {
                                if eq_long_in_place(key, s) {
                                    return Ok(b);
                                }
                            }
                        }
                    }
                }
                i = *b_next(b);
                if i == INVALID {
                    return Ok(ptr::null_mut());
                }
                if unexpected(i == KEYED_END) {
                    return Err(());
                }
            }
        }
    }

    /// Zero-call inline variant of [`get_int`](Self::get_int): returns
    /// `Some(found)` on all normal tables (packed or hash), or `None` only on
    /// a [`KEYED`] table so leaf VM handlers emit no call instructions.
    #[inline(always)]
    #[must_use]
    pub fn get_int_fast(&self, k: i64) -> Option<Option<&Value>> {
        // SAFETY: as in `get_int`.
        unsafe {
            if self.is_packed() {
                if (k as u64) < u64::from(self.used) {
                    return Some((*self.slots().add(k as usize)).as_opt());
                }
                return Some(None);
            }
            let b = self.find_int_fast(k).ok()?;
            if b.is_null() {
                Some(None)
            } else {
                Some(Some(chained_val(b)))
            }
        }
    }

    /// Zero-call inline variant of [`get_int_mut`](Self::get_int_mut): returns
    /// `Some(slot)` when found inline on a normal table, or `None` when absent
    /// or on a [`KEYED`] table.
    #[inline(always)]
    #[must_use]
    pub fn get_int_mut_fast(&mut self, k: i64) -> Option<&mut Slot> {
        // SAFETY: as in `get_int_mut`.
        unsafe {
            if self.is_packed() {
                if (k as u64) < u64::from(self.used) {
                    self.lend_slot();
                    return (*self.slots().add(k as usize))
                        .as_opt_mut()
                        .map(Slot::from_mut);
                }
                return None;
            }
            let b = self.find_int_fast(k).ok()?;
            if b.is_null() {
                None
            } else {
                self.lend_slot();
                Some(Slot::from_mut(chained_val(b)))
            }
        }
    }

    /// Zero-call inline variant of [`get_str_mut`](Self::get_str_mut) for a
    /// [`ZStr`] key: returns `Some(slot)` when resolved inline, or `None` when
    /// absent or needing out-of-line work.
    #[inline(always)]
    #[must_use]
    pub fn get_str_mut_fast(&mut self, s: &ZStr) -> Option<&mut Slot> {
        let (h, bits, same) = s.str_key_fast()?;
        let b = self.find_str_fast_with(s, h, bits, same).ok()?;
        if b.is_null() {
            None
        } else {
            self.lend_slot();
            // SAFETY: a found bucket is live; `self` is borrowed mutably.
            Some(unsafe { Slot::from_mut(chained_val(b)) })
        }
    }

    /// Zero-call inline variant of [`get_sym_mut`](Self::get_sym_mut) for a
    /// [`ZStr`] key: returns `Some(slot)` when resolved inline, or `None` when
    /// numeric, absent, or needing out-of-line work.
    #[inline(always)]
    #[must_use]
    pub fn get_sym_mut_fast(&mut self, s: &ZStr) -> Option<&mut Slot> {
        let (h, bits, same) = s.sym_key_fast()?;
        let b = self.find_str_fast_with(s, h, bits, same).ok()?;
        if b.is_null() {
            None
        } else {
            self.lend_slot();
            // SAFETY: a found bucket is live; `self` is borrowed mutably.
            Some(unsafe { Slot::from_mut(chained_val(b)) })
        }
    }

    /// Zero-call inline variant of [`get_str`](Self::get_str) for a [`ZStr`]
    /// key: returns `Some(found)` when resolved completely inline, or `None`
    /// if the key needs out-of-line hashing or this table is [`KEYED`].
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
    /// or `-`), if hashing cannot stay inline, or if this table is [`KEYED`].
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
                if unexpected(i == KEYED_END) {
                    return self.keyed_find_bytes(s.as_bytes(), h);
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
        // SAFETY: as in `find_str`.
        unsafe {
            let mut i = *self.head(h as u32);
            if i == INVALID {
                return ptr::null_mut();
            }
            loop {
                let b = self.bucket(i);
                if *b_h(b) == h && *b_key(b) != 0 && (*b_key(b).cast::<ZStr>()).eq_bytes(key) {
                    return b;
                }
                i = *b_next(b);
                if i == INVALID {
                    return ptr::null_mut();
                }
                if unexpected(i == KEYED_END) {
                    return self.keyed_find_bytes(key, h);
                }
            }
        }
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
            self.lend_slot();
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
            if !matches!((&(*b).key).kind(), KeyRef::Str(k) if k == s) {
                return None;
            }
            self.lend_slot();
            Some(Slot::from_mut(&mut (*b).val))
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
                    self.lend_slot();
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
                self.lend_slot();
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
                if b.is_null() {
                    return None;
                }
                self.lend_slot();
                // SAFETY: a found bucket is live; `self` is borrowed mutably.
                Some(unsafe { Slot::from_mut(chained_val(b)) })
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
            self.note_value(&value);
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
        self.note_value(&value);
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
        self.note_value(&value);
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
        self.note_value(&value);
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
                    self.packed_to_hash_for_int();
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
        self.note_value(&value);
        if unexpected(self.used >= self.cap) {
            // SAFETY: caller guarantees `!self.is_packed()` and key is absent.
            unsafe { self.append_slow(h, key, value) };
            return;
        }
        let value = std::mem::ManuallyDrop::new(value);
        // SAFETY: there is room now in a normal hash block, and the value is
        // the table's.
        unsafe { self.append_in_room(h, key, &raw const *value) };
    }

    /// Out-of-line path of [`Self::append`] (which has noted the value):
    /// handles first allocation, real growth, virtual-cap collision
    /// checkpoints (`alloc_cap >= 128`), and appends into an already-[`KEYED`]
    /// table.
    #[cold]
    #[inline(never)]
    unsafe fn append_slow(&mut self, h: u64, key: usize, value: Value) {
        // SAFETY: caller guarantees `!self.is_packed()` and key is absent.
        unsafe {
            if self.flags & KEYED != 0 {
                self.keyed_append(h, key, value);
                return;
            }
            if self.cap == 0 {
                let alloc_cap = self.first_size();
                self.data = Self::hash_alloc(alloc_cap);
                self.mask = (alloc_cap as i32).wrapping_neg() as u32;
                self.cap = next_check_cap(0, alloc_cap);
                let value = std::mem::ManuallyDrop::new(value);
                self.append_in_room(h, key, &raw const *value);
                return;
            }
            let alloc_cap = self.mask.wrapping_neg();
            if self.used >= alloc_cap {
                self.hash_grow();
                if self.flags & KEYED != 0 {
                    self.keyed_append(h, key, value);
                    return;
                }
            }
            let i = self.used;
            let value = std::mem::ManuallyDrop::new(value);
            self.append_in_room(h, key, &raw const *value);
            let mut at = *b_next(self.bucket(i));
            let mut steps = 0u32;
            while at != INVALID {
                steps += 1;
                if steps >= CHAIN_LIMIT {
                    self.upgrade_to_keyed();
                    return;
                }
                at = *b_next(self.bucket(at));
            }
            let new_alloc_cap = self.mask.wrapping_neg();
            self.cap = next_check_cap(self.used, new_alloc_cap);
        }
    }

    /// Converts a normal hash table with `used >= 1` into a [`KEYED`] table
    /// whose chains are indexed by per-process random SipHash.
    #[cold]
    #[inline(never)]
    unsafe fn upgrade_to_keyed(&mut self) {
        debug_assert!(!self.is_packed() && self.flags & KEYED == 0 && self.used >= 1);
        // SAFETY: `self` is an initialized normal hash table; all buckets
        // `0..self.used` are copied bitwise into the new keyed block.
        unsafe {
            let old_cap = self.mask.wrapping_neg();
            let old_data = self.data;
            let new_data = Self::keyed_alloc(old_cap);
            ptr::copy_nonoverlapping(
                old_data.as_ptr(),
                new_data.as_ptr(),
                self.used as usize * 32,
            );
            alloc::dealloc(
                old_data.as_ptr().sub(old_cap as usize * 4),
                hash_layout(old_cap),
            );
            self.data = new_data;
            self.mask = u32::MAX;
            self.cap = 1;
            self.flags |= KEYED;
            self.keyed_rechain();
        }
    }

    /// Appends a new bucket to a [`KEYED`] hash table (growing or compacting
    /// first when `used >= real_cap`).
    #[cold]
    #[inline(never)]
    unsafe fn keyed_append(&mut self, h: u64, key: usize, value: Value) {
        debug_assert!(self.flags & KEYED != 0);
        // SAFETY: `self` is a `KEYED` table and `key` is absent.
        unsafe {
            if self.used >= self.keyed_real_cap() {
                self.hash_grow();
                // If `rehash` emptied a table of pure holes, `self` may have
                // reset to a normal hash block.
                if self.flags & KEYED == 0 {
                    let value = std::mem::ManuallyDrop::new(value);
                    self.append_in_room(h, key, &raw const *value);
                    return;
                }
            }
            let i = self.used;
            let b = self.bucket(i);
            ptr::write(&raw mut (*b).val, value);
            *b_h(b) = h;
            *b_key(b) = key;
            let head = self.keyed_head_of(b);
            *b_next(b) = *head;
            *head = i;
            self.used = i + 1;
            self.count += 1;
        }
    }

    /// [`Self::append`] to a hash with room (`used < cap`) of what `value`
    /// points to, which is the table's from then on. The caller has noted the
    /// value ([`Self::note_value`]).
    #[inline(always)]
    unsafe fn append_in_room(&mut self, h: u64, key: usize, value: *const Value) {
        let i = self.used;
        // SAFETY: `i` is below `cap`; the bucket is written whole.
        unsafe {
            let b = self.bucket(i);
            Value::copy_value(&raw mut (*b).val, value);
            let head = self.head(h as u32);
            *b_next(b) = *head;
            *b_h(b) = h;
            *b_key(b) = key;
            *head = i;
        }
        self.used = i + 1;
        self.count += 1;
    }

    /// A key is a counted string (`HASH_FLAG_STATIC_KEYS` off). Written only
    /// the first time: the compiler makes it a store of one byte, which the
    /// next reader of the flags' word would wait for.
    #[inline(always)]
    fn has_counted_key(&mut self) {
        if self.flags & STATIC_KEYS != 0 {
            self.flags &= !STATIC_KEYS;
        }
    }

    /// Appends a string key that is not in the table.
    #[inline(always)]
    unsafe fn append_str(&mut self, s: ZStr, h: u64, value: Value) {
        let bits = s.identity().0;
        if bits & 3 == 0 {
            self.has_counted_key();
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
            self.has_counted_key();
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
            self.note_value(&value);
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
            self.note_value(&value);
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
        self.lend_slot();
        if self.flags & PACKED != 0 {
            let used = self.used;
            if (k as u64) < u64::from(used) {
                // SAFETY: slot `k` is below `used`.
                let slot = unsafe { self.slots().add(k as usize) };
                // SAFETY: as above; every slot below `used` is initialised.
                if unsafe { (*slot).is_def() } {
                    return slot;
                }
            } else if k as u64 == u64::from(used) && used < self.cap {
                // SAFETY: slot `used` is inside the block and holds nothing.
                let slot = unsafe { self.slots().add(used as usize) };
                // SAFETY: as above.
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
        self.lend_slot();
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
            self.note_value(&value);
            // SAFETY: slot `used` is inside the block and holds nothing.
            unsafe { self.slots().add(used as usize).write(value) };
            self.used = used + 1;
            self.count += 1;
            self.next_free = k + 1;
            return Ok(());
        }
        Err(value)
    }

    /// `ZEND_ASSIGN_DIM`'s insertion of an integer key: `value` goes in and
    /// what the element held comes back in its place (`IS_UNDEF` for a new
    /// element). `false`, and nothing done, when the element is a reference.
    ///
    /// (In its place, not as an `Option<Value>`: that is returned through
    /// memory and read there in other parts than it was written in.)
    #[inline]
    pub fn insert_int_if_not_ref(&mut self, k: i64, value: &mut Value) -> bool {
        self.note_value(value);
        if self.flags & PACKED != 0 {
            let used = self.used;
            if (k as u64) < u64::from(used) {
                // SAFETY: slot `k` is below `used`.
                let slot = unsafe { &mut *self.slots().add(k as usize) };
                if slot.is_def() {
                    return Self::exchange_if_not_ref(slot, value);
                }
            } else if k as u64 == u64::from(used) && used < self.cap {
                // SAFETY: slot `used` is inside the block and holds nothing.
                unsafe {
                    self.slots()
                        .add(used as usize)
                        .write(std::mem::replace(value, Value::UNDEF));
                }
                self.used = used + 1;
                self.count += 1;
                self.next_free = k + 1;
                return true;
            }
        } else if let Ok(b) = self.find_int_fast(k) {
            if !b.is_null() {
                // SAFETY: live bucket; the exchange keeps `u2` intact.
                return Self::exchange_if_not_ref(unsafe { &mut (*b).val }, value);
            }
            // The probe just missed: `k` is not in this hash.
            self.insert_int_absent(k, std::mem::replace(value, Value::UNDEF));
            return true;
        } else {
            return self.insert_int_if_not_ref_keyed(k, value);
        }
        if let Some(old) = self.insert_int_slow(k, std::mem::replace(value, Value::UNDEF)) {
            *value = old;
        }
        true
    }

    /// Cold [`KEYED`] fallback of [`Self::insert_int_if_not_ref`], which has
    /// noted the value.
    #[cold]
    #[inline(never)]
    fn insert_int_if_not_ref_keyed(&mut self, k: i64, value: &mut Value) -> bool {
        let b = self.keyed_find_int(k);
        if !b.is_null() {
            // SAFETY: live bucket; the exchange keeps `u2` intact.
            return Self::exchange_if_not_ref(unsafe { &mut (*b).val }, value);
        }
        self.insert_int_absent(k, std::mem::replace(value, Value::UNDEF));
        true
    }

    /// `slot` and `value` exchanged unless `slot` is a reference; whether
    /// they were.
    #[inline(always)]
    fn exchange_if_not_ref(slot: &mut Value, value: &mut Value) -> bool {
        if slot.is_reference() {
            return false;
        }
        slot.exchange(value);
        true
    }

    /// Single-probe string/symtab insert for `ZEND_ASSIGN_DIM`:
    /// [`Self::insert_int_if_not_ref`] of key `s`.
    ///
    /// No call on the common path (a key of known hash in a hash with
    /// room), so no register is saved for the rest.
    #[inline(never)]
    pub fn insert_sym_if_not_ref(
        &mut self,
        s: &ZStr,
        numeric_check: bool,
        value: &mut Value,
    ) -> bool {
        self.note_value(value);
        if self.flags & PACKED == 0 {
            if let Some((h, bits, same)) = s.sym_key_fast() {
                if let Ok(b) = self.find_str_fast_with(s, h, bits, same) {
                    if !b.is_null() {
                        // SAFETY: live bucket; the exchange keeps `u2` intact.
                        return Self::exchange_if_not_ref(unsafe { &mut (*b).val }, value);
                    }
                    if self.used < self.cap {
                        if bits & 3 == 0 {
                            // SAFETY: as in `append_str_ref`.
                            unsafe {
                                let rc = bits as *mut u32;
                                *rc = (*rc).wrapping_add(1);
                            }
                            self.has_counted_key();
                        }
                        // SAFETY: key is absent, and there is room; `value` is
                        // the table's now.
                        unsafe {
                            self.append_in_room(h, bits, value);
                            ptr::write(value, Value::UNDEF);
                        }
                        return true;
                    }
                }
            }
        }
        self.insert_sym_if_not_ref_slow(s, numeric_check, value)
    }

    /// [`Self::insert_sym_if_not_ref`], which has noted the value, of any key
    /// into any table.
    #[inline(never)]
    fn insert_sym_if_not_ref_slow(
        &mut self,
        s: &ZStr,
        numeric_check: bool,
        value: &mut Value,
    ) -> bool {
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
        } else {
            let b = self.find_str(s, h);
            if !b.is_null() {
                // SAFETY: live bucket; the exchange keeps `u2` intact.
                return Self::exchange_if_not_ref(unsafe { &mut (*b).val }, value);
            }
        }
        // SAFETY: key is absent.
        unsafe { self.append_str_ref(s, h, std::mem::replace(value, Value::UNDEF)) };
        true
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
    /// the bucket value itself otherwise, indirect or not. To be read only
    /// ([`Self::symtab_find_slot`] lends the slot).
    #[inline]
    pub fn find_ind(&self, s: &ZStr) -> Option<*const Value> {
        let h = str_h(s);
        let b = self.find_str(s, h);
        if b.is_null() {
            return None;
        }
        // SAFETY: a found bucket is live.
        unsafe {
            let v = &(*b).val;
            match v.as_indirect() {
                Some(t) => (!(*t).is_undef()).then_some(t.cast_const()),
                None => Some(ptr::from_ref(v)),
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
        self.lend_slot();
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
            let head = self.head_of(b, h);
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
                if unexpected(self.used == 0 && self.flags & KEYED != 0) {
                    self.keyed_reset_empty();
                }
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
            let head = self.head_of(b, h);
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
                if unexpected(self.used == 0 && self.flags & KEYED != 0) {
                    self.keyed_reset_empty();
                }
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
    // destructors after releasing its borrow of the table. What stores into
    // the table or lends a slot of it gives `UNCOUNTED_VALS` up at once: such
    // a table holds anything.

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
        self.lend_slot();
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
            self.lend_slot();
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
    /// bucket (and any `IS_INDIRECT` target) is defined. To be read only
    /// ([`Self::symtab_bind_cached`] lends the slot).
    ///
    /// # Safety
    /// Any `IS_INDIRECT` entry in `self` points to a live CV slot.
    #[inline(always)]
    #[allow(clippy::inline_always)]
    pub unsafe fn symtab_bind_hit_fast(
        &self,
        name_word: usize,
        cache_word: usize,
    ) -> Option<*const Value> {
        let idx = cache_word.wrapping_sub(1);
        if crate::hint::expected(idx < self.used as usize && (self.flags & PACKED) == 0) {
            // SAFETY: `idx < self.used` and table is in hash mode.
            unsafe {
                let b = self.bucket(idx as u32);
                if crate::hint::expected(*b_key(b) == name_word && !(*b).val.is_undef()) {
                    let v = &(*b).val;
                    return match v.as_indirect() {
                        Some(t) => {
                            if crate::hint::expected(!(*t).is_undef()) {
                                Some(t.cast_const())
                            } else {
                                None
                            }
                        }
                        None => Some(ptr::from_ref(v)),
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
        self.lend_slot();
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
        self.lend_slot();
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
    pub fn symtab_find_slot(&mut self, name: &ZStr) -> Option<*mut Value> {
        self.lend_slot();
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
    pub fn symtab_find_slot_bytes(&mut self, name: &[u8]) -> Option<*mut Value> {
        self.lend_slot();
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
        self.lend_slot();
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
        let b = self.find_bytes(name);
        if b.is_null() {
            return None;
        }
        // SAFETY: `b` is a live bucket; any `IS_INDIRECT` target in a live
        // symbol table is live.
        unsafe {
            let v = &(*b).val;
            let v = v.as_indirect().map_or(v, |p| &*p);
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
        self.lend_slot();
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
        if self.is_packed() || self.count == 0 || self.flags & KEYED != 0 {
            return None;
        }
        // SAFETY: buckets `0..self.used` are initialised; the copy's block
        // is as large as the source's, and each bucket is linked into its
        // chain as it is written. On a numeric key the copy made so far is
        // dropped whole.
        unsafe {
            let real_cap = self.mask.wrapping_neg();
            let mut out = HashTable::with_capacity_mixed(self.used as usize);
            out.data = Self::hash_alloc(real_cap);
            out.mask = self.mask;
            out.cap = real_cap;
            out.set_uncounted(false);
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
            out.cap = next_check_cap(to, real_cap);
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
            if self.flags & UNCOUNTED_VALS != 0 {
                ptr::copy_nonoverlapping(src, dst, take * 16);
            } else {
                dup_packed_elements(src, dst, take, self);
                t.set_uncounted(false);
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
            let self_leaf = self.flags & UNCOUNTED_VALS != 0;
            if len > 0 {
                if self_leaf {
                    ptr::copy_nonoverlapping(self.data.as_ptr(), src_dst, len * 16);
                } else {
                    // `Z_TRY_ADDREF`: a reference nobody else holds stays one.
                    for i in 0..len {
                        let v = (*self.slots().add(i)).clone();
                        src_dst.cast::<Value>().add(i).write(v);
                    }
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
            t.set_uncounted(self_leaf && val_leaf);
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
            if self.flags & UNCOUNTED_VALS != 0 {
                for i in 0..n {
                    ptr::copy_nonoverlapping(src.add((n - 1 - i) * 16), dst.add(i * 16), 16);
                }
            } else {
                t.set_uncounted(false);
                for i in 0..n {
                    let s = src.add((n - 1 - i) * 16);
                    let d = dst.add(i * 16);
                    ptr::copy_nonoverlapping(s, d, 16);
                    dup_count(s, || d, self);
                }
            }
            t.used = n as u32;
            t.count = n as u32;
            t.next_free = n as i64;
        }
        ZArray::from_table(t)
    }

    /// Unwraps any lone `IS_REFERENCE` (`refcount == 1`) elements in a
    /// hole-free packed table, matching `dup_value` / `copy_elem` semantics
    /// when transforming a uniquely held array in place.
    fn unwrap_lone_refs_packed(&mut self) {
        if self.flags & UNCOUNTED_VALS != 0 {
            return;
        }
        let n = self.used as usize;
        let self_ptr = ptr::from_ref(self);
        // SAFETY: `self` is a hole-free packed table with `n` initialized
        // `Value` slots at `self.data`.
        unsafe {
            let slots = self.data.as_ptr().cast::<Value>();
            for i in 0..n {
                let slot = slots.add(i);
                if unexpected((*slot).ty() == ty::REFERENCE) {
                    let replacement = if let Kind::Reference(r) = (*slot).kind() {
                        if r.refcount() == 1 {
                            let inner = &*r.as_ptr();
                            if !matches!(inner.kind(), Kind::Array(a) if ptr::eq(a.table(), self_ptr))
                            {
                                Some(inner.clone())
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    if let Some(val) = replacement {
                        drop(ptr::replace(slot, val));
                    }
                }
            }
        }
    }

    /// Reverses a hole-free packed table in place (`array_reverse($tmp, false)`),
    /// unwrapping lone references and resetting `pos`/`next_free` to match C.
    pub fn reverse_packed_in_place(&mut self) {
        debug_assert!(self.is_packed() && self.is_without_holes());
        let n = self.used as usize;
        if n == 0 {
            return;
        }
        // SAFETY: `self` has `n` initialized packed `Value` slots.
        unsafe {
            std::slice::from_raw_parts_mut(self.data.as_ptr().cast::<Value>(), n).reverse();
        }
        self.unwrap_lone_refs_packed();
        self.pos = 0;
        self.next_free = n as i64;
    }

    /// Slices a hole-free packed table in place (`array_slice($tmp, skip, take)`),
    /// dropping only removed slots and shifting kept raw slots without touching
    /// their refcounts, unwrapping lone references, and resetting `pos`/`next_free`.
    pub fn slice_packed_in_place(&mut self, skip: usize, take: usize) {
        debug_assert!(self.is_packed() && self.is_without_holes());
        let n = self.used as usize;
        debug_assert!(take > 0 && skip + take <= n);
        let tail_start = skip + take;
        // SAFETY: `0..n` are initialized `Value` slots; `0..skip` and
        // `tail_start..n` are dropped once before moving `skip..tail_start`
        // down to `0..take`.
        unsafe {
            let slots = self.data.as_ptr().cast::<Value>();
            if self.flags & UNCOUNTED_VALS == 0 {
                for i in 0..skip {
                    ptr::drop_in_place(slots.add(i));
                }
                for i in tail_start..n {
                    ptr::drop_in_place(slots.add(i));
                }
            }
            if skip > 0 {
                ptr::copy(slots.add(skip), slots, take);
            }
        }
        self.used = take as u32;
        self.count = take as u32;
        self.pos = 0;
        self.next_free = take as i64;
        self.unwrap_lone_refs_packed();
    }

    /// Right-pads a hole-free packed table in place to `size > self.len()`
    /// (`array_pad($tmp, size, value)`), reusing the existing allocation when
    /// capacity permits and bumping `value`'s refcount once in bulk.
    pub fn pad_packed_right_in_place(&mut self, size: usize, value: &Value) {
        debug_assert!(self.is_packed() && self.is_without_holes());
        let len = self.used as usize;
        debug_assert!(size > len);
        let cap = size_for(size);
        if self.cap < cap {
            self.packed_resize(cap);
        }
        let pads = size - len;
        let val_leaf = !value.is_refcounted();
        // SAFETY: `self.cap >= size`; `slots[len..size]` are uninitialized and
        // writable; `value` is a live non-reference `Value`.
        unsafe {
            if !val_leaf {
                addref_raw_n(ptr::from_ref(value).cast::<u8>(), pads as u32);
                self.flags &= !UNCOUNTED_VALS;
            }
            let pad_slots = self.data.as_ptr().cast::<Value>().add(len);
            for i in 0..pads {
                pad_slots.add(i).write(ptr::read(value));
            }
        }
        self.used = size as u32;
        self.count = size as u32;
        self.pos = 0;
        self.next_free = size as i64;
    }

    /// Whether every value is uncounted or a string: such values can be
    /// moved from a dying argument into the result where C copies them and
    /// then frees the argument. (A counted array or object would be noted as
    /// a possible root by that release, `gc_status()`, and its destructor's
    /// turn depends on it.)
    fn holds_only_plain(&self) -> bool {
        self.flags & UNCOUNTED_VALS != 0
            || self
                .values()
                .all(|v| !v.is_refcounted() || v.ty() == ty::STRING)
    }

    /// An empty table for a selection of this one's elements under their own
    /// keys (`array_init`): it becomes a list or a hash by its first key, as
    /// in C, except that room is made at once for a selection of string keys.
    #[inline]
    #[must_use]
    pub fn new_for_selection(&self) -> HashTable {
        if !self.is_packed() && self.next_free == i64::MIN {
            HashTable::with_capacity_mixed(self.len().min(64))
        } else {
            HashTable::new()
        }
    }

    /// Squeezes the holes out of a hash that was filled as a list first:
    /// `zend_hash_packed_to_hash` ends in `zend_hash_rehash`, so a table C
    /// builds by insertions alone has holes only while it is a list, which
    /// `array_rand()` can tell.
    #[inline]
    pub fn squeeze_hash_holes(&mut self) {
        if !self.is_packed() && self.used != self.count {
            self.rehash();
        }
    }

    /// The array of a selection, all of it added to a
    /// [`Self::new_for_selection`]: as large as C's, which grew by doubling,
    /// and for no elements at all an array nothing was added to, which its
    /// first key makes a list or a hash.
    #[must_use]
    pub fn finish_selection(mut self) -> ZArray {
        if self.is_empty() {
            self = HashTable::new();
        } else if self.table_size() > size_for(self.len())
            && matches!(
                self.key_at(0).as_ref().map(ArrayKey::kind),
                Some(KeyRef::Str(_))
            )
        {
            // Room was made at once, for a first key that is a string: C has
            // a hash from the start then, without holes.
            let mut t = HashTable::with_capacity_mixed(self.len());
            for (k, v) in self {
                t.insert(k, v);
            }
            self = t;
        } else {
            self.squeeze_hash_holes();
        }
        ZArray::from_table(self)
    }

    /// `zend_is_true` of a value for which it reports nothing and runs no
    /// code; `None` for any other (an object, a reference, NAN).
    #[inline]
    fn plain_truth(v: &Value) -> Option<bool> {
        match v.kind() {
            Kind::Undef | Kind::Null => Some(false),
            Kind::Bool(b) => Some(*b),
            Kind::Int(i) => Some(*i != 0),
            Kind::Float(f) => (!f.is_nan()).then_some(*f != 0.0),
            Kind::Str(s) => Some(!matches!(s.as_bytes(), b"" | b"0")),
            Kind::Array(a) => Some(!a.is_empty()),
            Kind::Object(_) | Kind::Resource(_) | Kind::Reference(_) => None,
        }
    }

    /// `array_filter()` without a callback: a new array of the true elements
    /// under their keys (the shared empty one for no elements at all, as
    /// `RETURN_EMPTY_ARRAY`). `None` when testing an element could report or
    /// run something (an object, a reference, NAN).
    #[must_use]
    pub fn filter_true(&self) -> Option<ZArray> {
        if self.is_empty() {
            return Some(ZArray::new());
        }
        let mut out = self.new_for_selection();
        for (k, v) in self {
            if Self::plain_truth(v)? {
                match k.kind() {
                    KeyRef::Int(i) => drop(out.insert_int(*i, v.clone())),
                    KeyRef::Str(s) => drop(out.insert_str_raw_ref(s, v.clone())),
                }
            }
        }
        Some(out.finish_selection())
    }

    /// [`Self::filter_true`] in the table itself, which nobody else holds.
    /// `false`, nothing changed, unless what stays is laid out as the new
    /// array would be, in a table of the same size: a list that keeps everything, or a hash whose first
    /// kept key is a string (C's result is then a hash from the start and
    /// has no holes, whatever was left out).
    fn filter_true_in_place(&mut self) -> bool {
        if !self.holds_only_plain() {
            return false;
        }
        let (mut kept, mut next) = (0usize, i64::MIN);
        for (k, v) in self.iter() {
            match Self::plain_truth(v) {
                None => return false,
                Some(false) => {}
                Some(true) => {
                    if let KeyRef::Int(i) = k.kind() {
                        if kept == 0 && !self.is_packed() {
                            return false;
                        }
                        next = next.max(i.saturating_add(1));
                    }
                    kept += 1;
                }
            }
        }
        if kept == 0
            || (self.is_packed() && kept != self.used as usize)
            || self.table_size() != size_for(kept)
        {
            return false;
        }
        if kept != self.used as usize {
            // SAFETY: the buckets below `used` are initialised. One left out
            // becomes a hole as in `unlink_and_take`; its chain is not mended,
            // the rehash builds them all anew. What is dropped is uncounted
            // or a string.
            unsafe {
                for i in 0..self.used {
                    let b = self.bucket(i);
                    if (*b).val.is_def() && Self::plain_truth(&(*b).val) == Some(false) {
                        drop((*b).val.take_keep_u2());
                        ptr::drop_in_place(&raw mut (*b).key);
                        *b_h(b) = 0;
                        *b_key(b) = 0;
                        self.count -= 1;
                    }
                }
            }
            self.rehash();
        }
        self.pos = 0;
        self.next_free = next;
        true
    }

    /// `array_change_key_case()` in the table itself, which nobody else
    /// holds, when no key changes. `false`, nothing changed, when one does,
    /// or when the new array would be laid out otherwise: one with an integer
    /// for its first key may be a list to begin with, with holes.
    fn keeps_key_case(&mut self, upper: bool) -> bool {
        if self.is_empty() || self.used != self.count || !self.holds_only_plain() {
            return false;
        }
        let mut next = i64::from(self.used);
        if !self.is_packed() {
            next = i64::MIN;
            for (at, k) in self.keys().enumerate() {
                match k.kind() {
                    KeyRef::Int(_) if at == 0 => return false,
                    KeyRef::Int(i) => next = next.max(i.saturating_add(1)),
                    KeyRef::Str(s) => {
                        let other = if upper {
                            u8::is_ascii_lowercase
                        } else {
                            u8::is_ascii_uppercase
                        };
                        if s.as_bytes().iter().any(other) {
                            return false;
                        }
                    }
                }
            }
        }
        self.pos = 0;
        self.next_free = next;
        true
    }

    /// `array_count_values()` of integers and strings, one probe an element:
    /// a value seen before is counted where its count lies. `None` for any
    /// other element (a reference is read through and the rest reported by
    /// the caller).
    #[must_use]
    pub fn count_values_plain(&self) -> Option<ZArray> {
        // (`array_init`: a list or a hash by the first key; a hash for sure
        // when that is a string.)
        let names = self.values().next().is_some_and(
            |v| matches!(v.kind(), Kind::Str(s) if numeric_key(s.as_bytes()).is_none()),
        );
        let mut out = if names {
            HashTable::with_capacity_mixed(self.len().min(64))
        } else {
            HashTable::new()
        };
        for v in self.values() {
            let slot = match v.kind() {
                Kind::Int(i) => out.entry_int_or_null(*i),
                Kind::Str(s) => out.entry_str_or_null(s, true),
                _ => return None,
            };
            // SAFETY: the slot of a live element of `out`, written before
            // the table is touched again; an integer's word is its first.
            unsafe {
                if (*slot).ty() == ty::LONG {
                    *slot.cast::<i64>() += 1;
                } else {
                    (*slot).set(Value::Int(1));
                }
            }
        }
        out.squeeze_hash_holes();
        // (The slots lent above got integers.)
        out.set_uncounted(true);
        Some(ZArray::from_table(out))
    }

    /// `zend_hash_add_empty_element`: whether string `s` (never read as an
    /// integer) was not in the table yet; it is now, with one probe.
    #[inline]
    pub fn add_empty_element(&mut self, s: &ZStr) -> bool {
        let h = str_h(s);
        self.ensure_hash();
        if !self.find_str(s, h).is_null() {
            return false;
        }
        // SAFETY: a hash, and the key was just found absent.
        unsafe { self.append_str_ref(s, h, Value::Null) };
        true
    }

    /// Single-probe add for integer key `k`: clones and inserts `value` only
    /// when `k` is not already present (`zend_hash_index_add`).
    #[inline]
    pub fn add_int_if_absent(&mut self, k: i64, value: &Value) {
        if self.is_packed() {
            if (k as u64) < u64::from(self.used)
                // SAFETY: slot `k` is below `used`.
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
        // SAFETY: the caller's; a live bucket is on the chain of its hash, so
        // the walk from the head meets `b` before the chain ends.
        unsafe {
            let i = b.offset_from(self.bucket(0)) as u32;
            let head = self.head_of(b, h);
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
                if unexpected(self.used == 0 && self.flags & KEYED != 0) {
                    self.keyed_reset_empty();
                }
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
        Values {
            cur,
            // SAFETY: one past the last element stored, inside the block.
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
                self.lend_slot();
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
        self.lend_slot();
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
        self.lend_slot();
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

    /// `zend_hash_merge` with `zval_add_ref`: adds the elements of `other`
    /// under their keys; where a key exists it is replaced only if
    /// `overwrite`. A reference only `other` holds is added as its value.
    pub fn merge(&mut self, other: &HashTable, overwrite: bool) {
        for (k, v) in other {
            if overwrite || !self.contains_key(k) {
                // SAFETY: `v` is a live element of `other`.
                self.insert(k, unsafe { dup_merge_val(v) });
            }
        }
    }

    /// `zend_array_sort_ex` of a table of at most one element: whether that
    /// was all of the sort. Nothing is compared, but a list becomes a hash
    /// first (`debug_zval_dump()` tells), and only a sort that renumbers the
    /// element sets the internal pointer back to it. `false`, nothing done,
    /// for one that has to renumber more than a list's first element.
    #[must_use]
    pub fn sort_at_most_one(&mut self, renumber: bool) -> bool {
        debug_assert!(self.len() <= 1);
        if renumber && self.count != 0 {
            if !self.is_packed() || !self.is_without_holes() {
                return false;
            }
            self.pos = 0;
            self.next_free = 1;
        } else if self.is_packed_initialized() {
            self.packed_to_hash_to_sort();
        }
        true
    }

    /// Whether a program can tell that a copy (`zend_array_dup`) took this
    /// table's place: the copy's internal pointer is at the start where this
    /// one's is past the end, a hash is copied without its holes, which
    /// `array_rand()` counts, an emptied list is no list any more, a reference
    /// only this table holds is copied as its value, and the arrays and objects
    /// in it become possible roots when the table goes (`gc_status()`).
    #[must_use]
    pub fn copy_differs(&self) -> bool {
        if self.count == 0 {
            return self.is_initialized();
        }
        self.pos >= self.used
            || self.count != self.used && !self.is_packed()
            || self.flags & UNCOUNTED_VALS == 0
                && self.values().any(|v| v.is_refcounted() && !v.is_string())
    }

    /// Whether `slot` is an element of this table: its address is compared,
    /// nothing is read through it.
    #[must_use]
    pub fn holds_slot(&self, slot: *const Value) -> bool {
        let step = if self.is_packed() { 16 } else { 32 };
        slot.addr().wrapping_sub(self.data.as_ptr().addr()) < self.used as usize * step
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
        if n <= 1 && self.sort_at_most_one(renumber) {
            return;
        }
        let next_free = self.next_free;
        // (`zend_hash_sort_ex` keeps the size, which later decides whether
        // the table stays a list and when its holes go.)
        let size = self.table_size() as usize;
        // A table whose entries stay where they are: the order only ever
        // moves values between positions, never keys, so when no key is
        // added or renumbered (`sort()` of a list, every by-key sort) the
        // values/buckets can be permuted in place without allocating a new
        // table or rehashing keys (`zend_hash_sort_ex`).
        if n > 1 && self.is_without_holes() {
            if renumber && self.is_packed() {
                // A renumbering sort of a list leaves the keys where they
                // are, so only the values move between positions. (A hash
                // becomes a list, whatever its keys.)
                self.sort_values_in_place(&mut cmp);
                self.pos = 0;
                // `zend_hash_sort_ex`: the renumbering sets the next free
                // index, which holes at the end had left above.
                self.next_free = i64::from(self.used);
                return;
            } else if !renumber {
                // A sort that keeps the keys moves each key with its value,
                // so whole buckets swap. A list becomes a hash first, as in
                // `zend_hash_sort_ex` (`zend_hash_packed_to_hash`).
                if self.is_packed() {
                    self.packed_to_hash_to_sort();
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
            *self = fill_packed(size, items.into_iter().map(|it| it.val));
        } else {
            let mut t = HashTable::with_capacity_mixed(size);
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

    /// Permute the values between the positions of a list without holes with
    /// `cmp` (`zend_array_sort`: the buckets are moved, but moving only the
    /// values between positions is the same when the keys stay in place).
    fn sort_values_in_place(
        &mut self,
        cmp: &mut impl FnMut(&ArrayKey, &Value, &ArrayKey, &Value) -> i32,
    ) {
        debug_assert!(self.is_packed() && self.is_without_holes());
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
            let ka = ArrayKey::Int(i64::from(*a));
            let kb = ArrayKey::Int(i64::from(*b));
            let (Some((va, _)), Some((vb, _))) = (self.entry_at(*a), self.entry_at(*b)) else {
                return 0;
            };
            let r = cmp(&ka, va, &kb, vb);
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
            // SAFETY: as for `a`.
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
                if src.flags & UNCOUNTED_VALS == 0 {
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
        t.set_uncounted(all_leaf);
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
            // SAFETY: as above, `n` being at least 2.
            let v1 = match unsafe { &*self.value_at(1) }.as_opt().map(Value::kind) {
                Some(Kind::Int(v)) => *v,
                _ => return false,
            };
            if n == 2 {
                let swap = if reverse { v0 < v1 } else { v0 > v1 };
                if self.is_packed() {
                    self.packed_to_hash_to_sort();
                }
                self.pos = 0;
                if swap {
                    // SAFETY: hash table without holes, `used == 2`.
                    unsafe {
                        std::ptr::swap(self.bucket(0), self.bucket(1));
                        self.clear_hash_heads();
                        self.rechain();
                    }
                }
                return true;
            }
            // SAFETY: as above, `n` being 3.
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
                self.packed_to_hash_to_sort();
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
        if !matches!(
            // SAFETY: 0 is below `used` (at least 4) of a table without holes.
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
            self.packed_to_hash_to_sort();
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
            self.packed_to_hash_to_sort();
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
            // SAFETY: as above, `n` being at least 2.
            let b1 = match unsafe { &*self.value_at(1) }.as_opt().map(Value::kind) {
                Some(Kind::Str(s)) => s.as_bytes(),
                _ => return false,
            };
            if n == 2 {
                let swap = cmp(b0, b1).is_gt();
                if self.is_packed() {
                    self.packed_to_hash_to_sort();
                }
                self.pos = 0;
                if swap {
                    // SAFETY: hash table without holes, `used == 2`.
                    unsafe {
                        std::ptr::swap(self.bucket(0), self.bucket(1));
                        self.clear_hash_heads();
                        self.rechain();
                    }
                }
                return true;
            }
            // SAFETY: as above, `n` being 3.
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
                self.packed_to_hash_to_sort();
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
            // SAFETY: 0 is below `used` (at least 4) of a hole-free table.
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
        pairs.sort_unstable_by(|a, b| {
            // SAFETY: `self` is not mutated until after sorting finishes, so
            // all inline and heap `ZStr` byte pointers stay valid during
            // comparison.
            let sa = unsafe { std::slice::from_raw_parts(a.0, a.1) };
            // SAFETY: as above.
            let sb = unsafe { std::slice::from_raw_parts(b.0, b.1) };
            cmp(sa, sb).then(a.2.cmp(&b.2))
        });
        let mut stack_idx = [std::mem::MaybeUninit::<u32>::uninit(); 256];
        let mut heap_idx: Vec<u32>;
        let idx: &mut [u32] = if n <= 256 {
            for (dst, &(_, _, pos)) in stack_idx[..n].iter_mut().zip(pairs.iter()) {
                dst.write(pos);
            }
            // SAFETY: all `n` slots initialized above.
            unsafe { std::slice::from_raw_parts_mut(stack_idx.as_mut_ptr().cast(), n) }
        } else {
            heap_idx = pairs.iter().map(|&(_, _, pos)| pos).collect();
            &mut heap_idx
        };
        if self.is_packed() {
            self.packed_to_hash_to_sort();
        }
        self.permute_buckets(idx);
        self.pos = 0;
        true
    }

    /// Whether every value is a string and, with `not_numeric`, none that
    /// `zendi_smart_strcmp` could read as a number, so that `SORT_REGULAR`
    /// compares any two as bytes.
    fn all_strings(&self, not_numeric: bool) -> bool {
        self.values().all(|v| match v.kind() {
            Kind::Str(s) => {
                let b = s.as_bytes();
                !not_numeric
                    // (No number starts above '9'.)
                    || b.first().is_none_or(|&c| c > b'9')
                    || crate::numeric::is_numeric_string_ex(b, false).is_none()
            }
            _ => false,
        })
    }

    /// `asort()` / `arsort()` of a table of strings without holes, in byte
    /// order (`SORT_STRING`, and with `not_numeric` `SORT_REGULAR`), equal
    /// ones keeping their order. `false`, nothing changed, for any other
    /// table, or one with a numeric string where those matter.
    pub fn sort_strs_assoc(&mut self, reverse: bool, not_numeric: bool) -> bool {
        if not_numeric && !self.all_strings(true) {
            return false;
        }
        if reverse {
            self.sort_strs_assoc_by(|a, b| b.cmp(a))
        } else {
            self.sort_strs_assoc_by(<[u8] as Ord>::cmp)
        }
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
            let (b0, b1) = (self.bucket(0), self.bucket(1));
            // SAFETY: hash table without holes, `used == 2`.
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
                    self.clear_hash_heads();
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
            // SAFETY: as above.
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
        // SAFETY: a hash-mode table: clear its heads and rechain.
        unsafe {
            self.clear_hash_heads();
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
        t.note_value(&v);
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
        t.note_value(v);
        if v.is_refcounted() {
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

/// What [`HashTable::fe_next`] finds at a position.
#[derive(Clone, Copy, Debug)]
pub enum FeStep {
    /// An element: its value and its key, as the two words of a `Value`.
    Element(*const Value, (u64, u32)),
    /// A hole: the next element, if any, lies after it.
    Hole,
    /// The end of the table.
    End,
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

    /// What `php_array_data_shuffle` makes of a table before it swaps the
    /// elements: a list of them in order, in a table of the same size, with
    /// the iterators on the elements they were on.
    pub fn renumber_as_list(&mut self) {
        if !self.is_packed() || !self.is_without_holes() {
            let mut t = HashTable::new();
            t.packed_resize(self.table_size().max(MIN_SIZE));
            let mut from = self.take_contents().into_iter();
            let mut to = 0;
            while let Some((_, v)) = from.next() {
                self.iterators_update(from.i - 1, to);
                let _ = t.push(v);
                to += 1;
            }
            drop(self.replace_contents(t));
        }
        self.pos = 0;
        self.next_free = i64::from(self.used);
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
        if self.is_packed() || self.cap == 0 {
            self.cap
        } else {
            self.hash_cap()
        }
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
            self.lend_slot();
            // SAFETY: below `used`; the borrow of `self` covers the value.
            unsafe { (*self.value_at(pos)).as_opt_mut().map(Slot::from_mut) }
        } else {
            None
        }
    }

    /// SSE2 packed 16-byte `Value` scanner for `UNCOUNTED_VALS` packed arrays
    /// (`STRIDE == 16`).
    ///
    /// # Layout & Observability Invariant
    ///
    /// Every `Value` in a packed `HashTable` (`STRIDE == 16`, 8-byte aligned —
    /// so `_mm_loadu_si128` is used, never an aligned 16-byte load) has exact
    /// `#[repr(C)]` layout (verified by static assertions in `value.rs`):
    /// - bytes `0..8`: `ZendValue` (`i64` payload or `ZStr` handle word)
    /// - byte `8`: `ty` (`ty::LONG` = 4 or `ty::STRING` = 6)
    /// - byte `9`: `flags` (`type_flags`)
    /// - bytes `10..12`: `extra` (`u16`)
    /// - bytes `12..16`: `u2` (`u32`)
    ///
    /// `mask` keeps bytes `0..=8` (clearing bit 5 `IN_INTERNED = 0x20` of
    /// byte 0 for inline `<= 7`-byte `TAG_INLINE` strings) and zeroes bytes
    /// `9..16` (`flags`, `extra`, `u2`). Because the caller verified
    /// `UNCOUNTED_VALS`, no element can hold a `ty::REFERENCE` (references are
    /// always refcounted), and `Value::UNDEF` holes (`ty == 0`) never match
    /// `ty::LONG` or `ty::STRING`.
    ///
    /// Processes 4 slots (64 bytes = 1 cache line) per iteration using
    /// baseline SSE2 only, returning the index (`0..used`) of the first match.
    ///
    /// # Safety
    /// `base` must point to `used` initialised 16-byte `Value` slots.
    #[cfg(target_arch = "x86_64")]
    #[inline]
    #[allow(clippy::cast_ptr_alignment)] // `_mm_loadu_si128` handles unaligned 8-byte packed slots
    unsafe fn sse2_scan_packed_16(
        base: *const u8,
        used: usize,
        target: core::arch::x86_64::__m128i,
        mask: core::arch::x86_64::__m128i,
    ) -> Option<usize> {
        use core::arch::x86_64::{
            _mm_and_si128, _mm_cmpeq_epi32, _mm_loadu_si128, _mm_movemask_epi8, _mm_packs_epi16,
            _mm_packs_epi32, _mm_set1_epi32,
        };
        let mut i = 0usize;
        // SAFETY: caller guarantees `used` initialised 16-byte `Value` slots
        // at `base`; the main loop reads slots `i..i + 4` only while
        // `i + 4 <= used`, and the tail loop reads slot `i` only while
        // `i < used`. Baseline x86_64 guarantees SSE2.
        unsafe {
            let all_ones = _mm_set1_epi32(-1);
            while i + 4 <= used {
                let p = base.add(i * 16);
                let z0 = _mm_cmpeq_epi32(_mm_and_si128(_mm_loadu_si128(p.cast()), mask), target);
                let z1 = _mm_cmpeq_epi32(
                    _mm_and_si128(_mm_loadu_si128(p.add(16).cast()), mask),
                    target,
                );
                let z2 = _mm_cmpeq_epi32(
                    _mm_and_si128(_mm_loadu_si128(p.add(32).cast()), mask),
                    target,
                );
                let z3 = _mm_cmpeq_epi32(
                    _mm_and_si128(_mm_loadu_si128(p.add(48).cast()), mask),
                    target,
                );
                // Each `zk` holds four `i32` lanes of `-1` (match) or `0`
                // (mismatch). Packing 32->16->8 places slot `k`'s four lane
                // results into 32-bit lane `k` of `all`; lane `k == -1` iff
                // all four lanes of `zk` matched.
                let p01 = _mm_packs_epi32(z0, z1);
                let p23 = _mm_packs_epi32(z2, z3);
                let all = _mm_packs_epi16(p01, p23);
                let hit = _mm_movemask_epi8(_mm_cmpeq_epi32(all, all_ones));
                if hit != 0 {
                    // Each matching slot lights one 4-bit nibble (`0x000F`,
                    // `0x00F0`, `0x0F00`, `0xF000`), so `trailing_zeros() >> 2`
                    // gives the lowest matching offset `0..=3`.
                    return Some(i + (hit.trailing_zeros() >> 2) as usize);
                }
                i += 4;
            }
            while i < used {
                let v = _mm_loadu_si128(base.add(i * 16).cast());
                let z = _mm_cmpeq_epi32(_mm_and_si128(v, mask), target);
                if _mm_movemask_epi8(z) == 0xffff {
                    return Some(i);
                }
                i += 1;
            }
        }
        None
    }

    /// SSE2 packed `UNCOUNTED_VALS` scan for `Value::Int(n)`.
    ///
    /// # Safety
    /// `base` points to `used` initialised 16-byte `Value` slots from an
    /// `UNCOUNTED_VALS` packed `HashTable`.
    #[cfg(target_arch = "x86_64")]
    #[inline]
    unsafe fn sse2_find_int_packed(base: *const u8, used: usize, n: i64) -> Option<usize> {
        use core::arch::x86_64::_mm_set_epi64x;
        // SAFETY: baseline x86_64 supports SSE2; `base`/`used` upheld by caller.
        unsafe {
            let target = _mm_set_epi64x(i64::from(ty::LONG), n);
            let mask = _mm_set_epi64x(0xff, -1);
            Self::sse2_scan_packed_16(base, used, target, mask)
        }
    }

    /// SSE2 packed `UNCOUNTED_VALS` scan for an inline (`TAG_INLINE`,
    /// `<= 7`-byte) `ZStr`, masking out `IN_INTERNED` (bit 5 of byte 0) and
    /// bytes `9..16` (`flags`, `extra`, `u2`).
    ///
    /// # Safety
    /// `needle.is_inline()` must be true; `base` points to `used` initialised
    /// 16-byte `Value` slots from an `UNCOUNTED_VALS` packed `HashTable`.
    #[cfg(target_arch = "x86_64")]
    #[inline]
    #[allow(clippy::cast_possible_wrap)] // bit-preserving `usize` -> `i64` for `_mm_set_epi64x`
    unsafe fn sse2_find_inline_str_packed(
        base: *const u8,
        used: usize,
        needle: &ZStr,
    ) -> Option<usize> {
        use core::arch::x86_64::_mm_set_epi64x;
        debug_assert!(needle.is_inline());
        let (bits, same) = needle.identity();
        // SAFETY: baseline x86_64 supports SSE2; `base`/`used` upheld by caller.
        unsafe {
            let target = _mm_set_epi64x(i64::from(ty::STRING), (bits & same) as i64);
            let mask = _mm_set_epi64x(0xff, same as i64);
            Self::sse2_scan_packed_16(base, used, target, mask)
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
        if self.flags & PACKED != 0 {
            self.contains_int_strict_stride::<16>(n, used)
        } else {
            self.contains_int_strict_stride::<32>(n, used)
        }
    }

    #[cold]
    #[inline(never)]
    #[allow(clippy::cast_ptr_alignment)]
    unsafe fn contains_int_strict_ref(p: *const u8, n: i64) -> Option<bool> {
        // SAFETY: `p` points to a live `ty::REFERENCE` `Value`.
        let r = unsafe { &*p.cast::<crate::PhpRef>() };
        Some(r.try_borrow()?.as_int() == Some(n))
    }

    #[inline(always)]
    #[allow(clippy::inline_always, clippy::cast_ptr_alignment)]
    fn contains_int_strict_stride<const STRIDE: usize>(&self, n: i64, used: usize) -> Option<bool> {
        let mut p = self.data.as_ptr();
        let is_leaf = self.flags & UNCOUNTED_VALS != 0;
        if is_leaf {
            #[cfg(target_arch = "x86_64")]
            if STRIDE == 16 {
                // SAFETY: `used <= cap`, `STRIDE == 16`, and `UNCOUNTED_VALS`
                // guarantees no `ty::REFERENCE` slots.
                return Some(unsafe { Self::sse2_find_int_packed(p, used, n).is_some() });
            }
            // SAFETY: `used <= cap`; each slot at `p` is an initialised `Value`
            // (16 bytes, or `Bucket.val` at offset 0 of a 32-byte `Bucket`).
            unsafe {
                let end = p.add(used * STRIDE);
                while p != end {
                    if *p.add(crate::value::TYPE_OFFSET) == ty::LONG && p.cast::<i64>().read() == n
                    {
                        return Some(true);
                    }
                    p = p.add(STRIDE);
                }
            }
            return Some(false);
        }
        // SAFETY: `used <= cap`; each slot at `p` is an initialised `Value`
        // (16 bytes, or `Bucket.val` at offset 0 of a 32-byte `Bucket`).
        unsafe {
            let end = p.add(used * STRIDE);
            while p != end {
                let ty = *p.add(crate::value::TYPE_OFFSET);
                if ty == ty::LONG {
                    if p.cast::<i64>().read() == n {
                        return Some(true);
                    }
                } else if unexpected(ty == ty::REFERENCE) && Self::contains_int_strict_ref(p, n)? {
                    return Some(true);
                }
                p = p.add(STRIDE);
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
    #[allow(clippy::cast_ptr_alignment)]
    unsafe fn contains_str_strict_ref(p: *const u8, needle: &ZStr) -> Option<bool> {
        // SAFETY: `p` points to a live `ty::REFERENCE` `Value`.
        let r = unsafe { &*p.cast::<crate::PhpRef>() };
        Some(r.try_borrow()?.as_str().is_some_and(|s| s == needle))
    }

    #[inline(always)]
    #[allow(clippy::inline_always)]
    fn contains_str_strict_stride<const STRIDE: usize>(
        &self,
        needle: &ZStr,
        used: usize,
    ) -> Option<bool> {
        let is_leaf = self.flags & UNCOUNTED_VALS != 0;
        if needle.is_inline() {
            self.contains_str_strict_inline_stride::<STRIDE>(needle, used, is_leaf)
        } else {
            self.contains_str_strict_heap_stride::<STRIDE>(needle, used, is_leaf)
        }
    }

    #[inline(always)]
    #[allow(clippy::inline_always, clippy::cast_ptr_alignment)]
    fn contains_str_strict_inline_stride<const STRIDE: usize>(
        &self,
        needle: &ZStr,
        used: usize,
        is_leaf: bool,
    ) -> Option<bool> {
        let mut p = self.data.as_ptr();
        if is_leaf {
            #[cfg(target_arch = "x86_64")]
            if STRIDE == 16 {
                // SAFETY: `used <= cap`, `STRIDE == 16`, `needle.is_inline()`,
                // and `UNCOUNTED_VALS` guarantees no `ty::REFERENCE` slots.
                return Some(unsafe {
                    Self::sse2_find_inline_str_packed(p, used, needle).is_some()
                });
            }
            let (bits, same) = needle.identity();
            // SAFETY: `used <= cap`; each slot at `p` is an initialised `Value`.
            unsafe {
                let end = p.add(used * STRIDE);
                while p != end {
                    if *p.add(crate::value::TYPE_OFFSET) == ty::STRING {
                        let word = p.cast::<usize>().read();
                        if (word ^ bits) & same == 0 {
                            return Some(true);
                        }
                    }
                    p = p.add(STRIDE);
                }
            }
            return Some(false);
        }
        let (bits, same) = needle.identity();
        // SAFETY: `used <= cap`; each slot at `p` is an initialised `Value`.
        unsafe {
            let end = p.add(used * STRIDE);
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
        Some(false)
    }

    #[inline(always)]
    #[allow(clippy::inline_always, clippy::cast_ptr_alignment)]
    fn contains_str_strict_heap_stride<const STRIDE: usize>(
        &self,
        needle: &ZStr,
        used: usize,
        is_leaf: bool,
    ) -> Option<bool> {
        let mut p = self.data.as_ptr();
        let bits = needle.bits();
        let n_bytes = needle.as_bytes();
        let n_len = n_bytes.len();
        let (n_w0, n_w1) = needle.heap_head_words();
        // SAFETY: `used <= cap`; each slot at `p` is an initialised `Value`.
        unsafe {
            let end = p.add(used * STRIDE);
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
        Some(false)
    }

    /// Key at raw element pointer `p` given base pointer `base` and element stride.
    ///
    /// # Safety
    /// `p` must point to a live slot (`STRIDE == 16`) or live `Bucket` (`STRIDE == 32`)
    /// inside `self`'s data buffer starting at `base`.
    #[inline(always)]
    #[allow(clippy::cast_ptr_alignment)]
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
    #[allow(clippy::option_option)]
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
    #[allow(clippy::option_option)]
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

    /// [`HashTable::contains_int_strict`] for a loose (`==`) search of an
    /// integer needle in an array of integers (`in_array($int, $arr)`):
    /// `None` as soon as an element is anything but an integer (or a hole).
    #[inline]
    pub fn contains_int_in_ints(&self, n: i64) -> Option<bool> {
        let used = self.used as usize;
        if used == 0 {
            return Some(false);
        }
        if self.flags & PACKED != 0 {
            self.contains_int_in_ints_stride::<16>(n, used)
        } else {
            self.contains_int_in_ints_stride::<32>(n, used)
        }
    }

    #[inline(always)]
    #[allow(clippy::inline_always, clippy::cast_ptr_alignment)]
    fn contains_int_in_ints_stride<const STRIDE: usize>(
        &self,
        n: i64,
        used: usize,
    ) -> Option<bool> {
        let mut p = self.data.as_ptr();
        // SAFETY: `used <= cap`; each slot at `p` is an initialised `Value`.
        unsafe {
            let end = p.add(used * STRIDE);
            while p != end {
                let ty = *p.add(crate::value::TYPE_OFFSET);
                if ty == ty::LONG {
                    if p.cast::<i64>().read() == n {
                        return Some(true);
                    }
                } else if ty != ty::UNDEF {
                    return None;
                }
                p = p.add(STRIDE);
            }
        }
        Some(false)
    }

    #[inline(always)]
    #[allow(
        clippy::inline_always,
        clippy::cast_ptr_alignment,
        clippy::cast_possible_wrap,
        clippy::option_option
    )]
    fn find_int_strict_stride<const STRIDE: usize, const INTS_ONLY: bool>(
        &self,
        n: i64,
        used: usize,
    ) -> Option<Option<Value>> {
        let base = self.data.as_ptr();
        let mut p = base;
        if !INTS_ONLY && self.flags & UNCOUNTED_VALS != 0 {
            #[cfg(target_arch = "x86_64")]
            if STRIDE == 16 {
                // SAFETY: `used <= cap`, `STRIDE == 16`, and `UNCOUNTED_VALS`
                // guarantees no `ty::REFERENCE` slots.
                return Some(
                    unsafe { Self::sse2_find_int_packed(base, used, n) }
                        .map(|i| Value::Int(i as i64)),
                );
            }
            // SAFETY: `used <= cap`; each slot at `p` is an initialised `Value`.
            unsafe {
                let end = p.add(used * STRIDE);
                while p != end {
                    if *p.add(crate::value::TYPE_OFFSET) == ty::LONG && p.cast::<i64>().read() == n
                    {
                        return Some(Some(Self::key_at_ptr::<STRIDE>(base, p)));
                    }
                    p = p.add(STRIDE);
                }
            }
            return Some(None);
        }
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
                } else if !INTS_ONLY
                    && unexpected(ty == ty::REFERENCE)
                    && Self::contains_int_strict_ref(p, n)?
                {
                    return Some(Some(Self::key_at_ptr::<STRIDE>(base, p)));
                }
                p = p.add(STRIDE);
            }
        }
        Some(None)
    }

    /// Direct strict (`===`) key search for a string needle over raw packed or
    /// hash storage (`array_search($str, $arr, true)`).
    #[inline]
    #[allow(clippy::option_option)]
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
    #[allow(clippy::inline_always, clippy::option_option)]
    fn find_str_strict_stride<const STRIDE: usize>(
        &self,
        needle: &ZStr,
        used: usize,
    ) -> Option<Option<Value>> {
        let is_leaf = self.flags & UNCOUNTED_VALS != 0;
        if needle.is_inline() {
            self.find_str_strict_inline_stride::<STRIDE>(needle, used, is_leaf)
        } else {
            self.find_str_strict_heap_stride::<STRIDE>(needle, used, is_leaf)
        }
    }

    #[inline(always)]
    #[allow(
        clippy::inline_always,
        clippy::cast_ptr_alignment,
        clippy::cast_possible_wrap,
        clippy::option_option
    )]
    fn find_str_strict_inline_stride<const STRIDE: usize>(
        &self,
        needle: &ZStr,
        used: usize,
        is_leaf: bool,
    ) -> Option<Option<Value>> {
        let base = self.data.as_ptr();
        let mut p = base;
        if is_leaf {
            #[cfg(target_arch = "x86_64")]
            if STRIDE == 16 {
                // SAFETY: `used <= cap`, `STRIDE == 16`, `needle.is_inline()`,
                // and `UNCOUNTED_VALS` guarantees no `ty::REFERENCE` slots.
                return Some(
                    unsafe { Self::sse2_find_inline_str_packed(base, used, needle) }
                        .map(|i| Value::Int(i as i64)),
                );
            }
            let (bits, same) = needle.identity();
            // SAFETY: `used <= cap`; each slot at `p` is an initialised `Value`.
            unsafe {
                let end = p.add(used * STRIDE);
                while p != end {
                    if *p.add(crate::value::TYPE_OFFSET) == ty::STRING {
                        let word = p.cast::<usize>().read();
                        if (word ^ bits) & same == 0 {
                            return Some(Some(Self::key_at_ptr::<STRIDE>(base, p)));
                        }
                    }
                    p = p.add(STRIDE);
                }
            }
            return Some(None);
        }
        let (bits, same) = needle.identity();
        // SAFETY: `used <= cap`; each slot at `p` is an initialised `Value`.
        unsafe {
            let end = p.add(used * STRIDE);
            while p != end {
                let ty = *p.add(crate::value::TYPE_OFFSET);
                if ty == ty::STRING {
                    let word = p.cast::<usize>().read();
                    if (word ^ bits) & same == 0 {
                        return Some(Some(Self::key_at_ptr::<STRIDE>(base, p)));
                    }
                } else if unexpected(ty == ty::REFERENCE)
                    && Self::contains_str_strict_ref(p, needle)?
                {
                    return Some(Some(Self::key_at_ptr::<STRIDE>(base, p)));
                }
                p = p.add(STRIDE);
            }
        }
        Some(None)
    }

    #[inline(always)]
    #[allow(
        clippy::inline_always,
        clippy::cast_ptr_alignment,
        clippy::option_option
    )]
    fn find_str_strict_heap_stride<const STRIDE: usize>(
        &self,
        needle: &ZStr,
        used: usize,
        is_leaf: bool,
    ) -> Option<Option<Value>> {
        let base = self.data.as_ptr();
        let mut p = base;
        let bits = needle.bits();
        let n_bytes = needle.as_bytes();
        let n_len = n_bytes.len();
        let (n_w0, n_w1) = needle.heap_head_words();
        // SAFETY: `used <= cap`; each slot at `p` is an initialised `Value`.
        unsafe {
            let end = p.add(used * STRIDE);
            if crate::string::INLINE_SHORT && n_len <= 8 {
                while p != end {
                    let ty = *p.add(crate::value::TYPE_OFFSET);
                    if ty == ty::STRING {
                        let word = p.cast::<usize>().read();
                        if ZStr::eq_heap_word_fast_le8(word, bits, n_len, n_w0) {
                            return Some(Some(Self::key_at_ptr::<STRIDE>(base, p)));
                        }
                    } else if !is_leaf
                        && unexpected(ty == ty::REFERENCE)
                        && Self::contains_str_strict_ref(p, needle)?
                    {
                        return Some(Some(Self::key_at_ptr::<STRIDE>(base, p)));
                    }
                    p = p.add(STRIDE);
                }
            } else if crate::string::INLINE_SHORT && n_len <= 16 {
                while p != end {
                    let ty = *p.add(crate::value::TYPE_OFFSET);
                    if ty == ty::STRING {
                        let word = p.cast::<usize>().read();
                        if ZStr::eq_heap_word_fast_le16(word, bits, n_len, n_w0, n_w1) {
                            return Some(Some(Self::key_at_ptr::<STRIDE>(base, p)));
                        }
                    } else if !is_leaf
                        && unexpected(ty == ty::REFERENCE)
                        && Self::contains_str_strict_ref(p, needle)?
                    {
                        return Some(Some(Self::key_at_ptr::<STRIDE>(base, p)));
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
                            return Some(Some(Self::key_at_ptr::<STRIDE>(base, p)));
                        }
                    } else if !is_leaf
                        && unexpected(ty == ty::REFERENCE)
                        && Self::contains_str_strict_ref(p, needle)?
                    {
                        return Some(Some(Self::key_at_ptr::<STRIDE>(base, p)));
                    }
                    p = p.add(STRIDE);
                }
            }
        }
        Some(None)
    }

    /// `array_search($needle, $this)` (`==`) for a needle that is not empty
    /// and starts above `'9'`, so is no number: a string equals it byte for
    /// byte, `true` always (`zend_compare`: the needle's truth value), and an
    /// int, `null`, `false` or array never. Returns `None` at an element of
    /// another type (a float, an object, a resource, a reference) before any
    /// match: the caller's general comparison is for those.
    #[inline]
    #[must_use]
    #[allow(clippy::option_option)]
    pub fn find_text_loose(&self, needle: &ZStr) -> Option<Option<Value>> {
        debug_assert!(needle.as_bytes().first().is_some_and(|&c| c > b'9'));
        let used = self.used as usize;
        if used == 0 {
            return Some(None);
        }
        if self.flags & PACKED != 0 {
            self.find_text_loose_stride::<16>(needle, used)
        } else {
            self.find_text_loose_stride::<32>(needle, used)
        }
    }

    #[inline(always)]
    #[allow(
        clippy::inline_always,
        clippy::cast_ptr_alignment,
        clippy::option_option
    )]
    fn find_text_loose_stride<const STRIDE: usize>(
        &self,
        needle: &ZStr,
        used: usize,
    ) -> Option<Option<Value>> {
        let base = self.data.as_ptr();
        let mut p = base;
        // SAFETY: `used <= cap`; each slot at `p` is an initialised `Value`,
        // a string's word its handle.
        unsafe {
            let end = p.add(used * STRIDE);
            if needle.is_inline() {
                let (bits, same) = needle.identity();
                while p != end {
                    let t = *p.add(crate::value::TYPE_OFFSET);
                    if t == ty::STRING {
                        if (p.cast::<usize>().read() ^ bits) & same == 0 {
                            return Some(Some(Self::key_at_ptr::<STRIDE>(base, p)));
                        }
                    } else if t == ty::TRUE {
                        return Some(Some(Self::key_at_ptr::<STRIDE>(base, p)));
                    } else if t > ty::LONG && t != ty::ARRAY {
                        return None;
                    }
                    p = p.add(STRIDE);
                }
            } else {
                let bits = needle.bits();
                let n = needle.as_bytes();
                let (w0, w1) = needle.heap_head_words();
                while p != end {
                    let t = *p.add(crate::value::TYPE_OFFSET);
                    if t == ty::STRING {
                        let word = p.cast::<usize>().read();
                        if ZStr::eq_heap_word_fast(word, bits, n.as_ptr(), n.len(), w0, w1) {
                            return Some(Some(Self::key_at_ptr::<STRIDE>(base, p)));
                        }
                    } else if t == ty::TRUE {
                        return Some(Some(Self::key_at_ptr::<STRIDE>(base, p)));
                    } else if t > ty::LONG && t != ty::ARRAY {
                        return None;
                    }
                    p = p.add(STRIDE);
                }
            }
        }
        Some(None)
    }

    /// `in_array($needle, $this)` (`==`) for a needle that is not empty and
    /// starts above `'9'`, so is no number: a string equals it byte for
    /// byte, `true` always (`zend_compare`: the needle's truth value), an
    /// int, `null`, `false` and an array never. `None` at an element of
    /// another type (a float, an object, a resource, a reference) before
    /// any match: the caller's general comparison is for those.
    #[inline]
    #[must_use]
    pub fn contains_text_loose(&self, needle: &ZStr) -> Option<bool> {
        debug_assert!(needle.as_bytes().first().is_some_and(|&c| c > b'9'));
        let used = self.used as usize;
        if self.flags & PACKED != 0 {
            self.contains_text_loose_stride::<16>(needle, used)
        } else {
            self.contains_text_loose_stride::<32>(needle, used)
        }
    }

    #[inline(always)]
    #[allow(clippy::inline_always)] // one copy a stride
    #[allow(clippy::cast_ptr_alignment)] // slots are aligned `Value`s
    fn contains_text_loose_stride<const STRIDE: usize>(
        &self,
        needle: &ZStr,
        used: usize,
    ) -> Option<bool> {
        // What an element that is no string answers: `None` to go on.
        #[inline(always)]
        #[allow(clippy::inline_always, clippy::option_option)] // two tests in the scan
        fn other(t: u8) -> Option<Option<bool>> {
            if t == ty::TRUE {
                return Some(Some(true));
            }
            if t <= ty::LONG || t == ty::ARRAY {
                return None;
            }
            Some(None)
        }
        let mut p = self.data.as_ptr();
        // SAFETY: `used <= cap`; each slot at `p` is an initialised `Value`,
        // a string's word its handle.
        unsafe {
            let end = p.add(used * STRIDE);
            if needle.is_inline() {
                let (bits, same) = needle.identity();
                while p != end {
                    let t = *p.add(crate::value::TYPE_OFFSET);
                    if t == ty::STRING {
                        if (p.cast::<usize>().read() ^ bits) & same == 0 {
                            return Some(true);
                        }
                    } else if let Some(answer) = other(t) {
                        return answer;
                    }
                    p = p.add(STRIDE);
                }
            } else {
                let bits = needle.bits();
                let n = needle.as_bytes();
                let (w0, w1) = needle.heap_head_words();
                while p != end {
                    let t = *p.add(crate::value::TYPE_OFFSET);
                    if t == ty::STRING {
                        let word = p.cast::<usize>().read();
                        if ZStr::eq_heap_word_fast(word, bits, n.as_ptr(), n.len(), w0, w1) {
                            return Some(true);
                        }
                    } else if let Some(answer) = other(t) {
                        return answer;
                    }
                    p = p.add(STRIDE);
                }
            }
        }
        Some(false)
    }

    /// Builds a 1-element packed array `[1 => val]` directly (e.g. single-code
    /// `unpack()`), using packed storage (136 bytes instead of a 288-byte hash
    /// table).
    #[inline]
    #[must_use]
    pub fn single_int_one(val: Value) -> ZArray {
        let mut t = HashTable::new();
        t.packed_resize(MIN_SIZE);
        t.note_value(&val);
        // SAFETY: `MIN_SIZE >= 2`; slots 0 and 1 are inside the packed block.
        unsafe {
            let slots = t.slots();
            slots.write(Value::UNDEF);
            slots.add(1).write(val);
        }
        t.used = 2;
        t.count = 1;
        t.next_free = 2;
        ZArray::boxed(t)
    }

    /// Builds a 2-element packed array `[v0, v1]` directly (e.g. `hrtime(false)`).
    #[inline]
    #[must_use]
    pub fn pair_packed(v0: Value, v1: Value) -> ZArray {
        let mut t = HashTable::new();
        t.packed_resize(MIN_SIZE);
        t.note_value(&v0);
        t.note_value(&v1);
        // SAFETY: `MIN_SIZE >= 2`; slots 0 and 1 are inside the packed block.
        unsafe {
            let slots = t.slots();
            slots.write(v0);
            slots.add(1).write(v1);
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
                // SAFETY: the callers pass a slot of `t`, room for the two words of a
                // value.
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
                    // zero refcount updates, and the output array is uncounted.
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
        t.set_uncounted(all_leaf);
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
        if (self.flags | src.flags) & (PACKED | KEYED) != 0 || self.used != 0 {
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
            if src.flags & UNCOUNTED_VALS == 0 {
                self.lend_slot();
            }
            seen
        }
    }

    /// Direct `php_array_merge`: appends `src` into `self`, overwriting
    /// existing string keys in place (without cloning/dropping the key string)
    /// and renumbering integer keys.
    pub fn merge_next(&mut self, src: &HashTable) -> Result<(), NextIndexOccupied> {
        self.merge_next_with(src, drop)
    }

    /// [`Self::merge_next`] with every value a string key held before given
    /// to `released` (`ZEND_ADD_ARRAY_UNPACK`, whose replaced values the VM
    /// releases).
    #[inline]
    pub fn merge_next_with(
        &mut self,
        src: &HashTable,
        mut released: impl FnMut(Value),
    ) -> Result<(), NextIndexOccupied> {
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
                                self.note_value(&val);
                                if let Some(old) = (*found).val.replace(val) {
                                    released(old);
                                }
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

    /// `php_array_merge` of two lists (`ZEND_HASH_FILL_PACKED`): the
    /// elements of `src` written after the last place in use, the next index
    /// set after them and the internal pointer reset.
    fn append_list(&mut self, src: &HashTable) {
        debug_assert!(self.is_packed() && src.is_packed());
        let room = size_for(self.used as usize + src.len());
        if self.cap < room {
            self.packed_resize(room);
        }
        let mut at = self.used;
        // SAFETY: both are lists, `src` another table than `self`; there is
        // room for its elements from `at` on, and the places below its
        // `used` are initialised.
        unsafe {
            if src.flags & UNCOUNTED_VALS != 0 && src.is_without_holes() {
                let to = self.slots().add(at as usize);
                ptr::copy_nonoverlapping(src.slots(), to, src.used as usize);
                at += src.used;
            } else {
                if src.flags & UNCOUNTED_VALS == 0 {
                    self.lend_slot();
                }
                for i in 0..src.used {
                    let v = src.slots().add(i as usize);
                    if (*v).is_def() {
                        self.slots().add(at as usize).write(dup_merge_val(v));
                        at += 1;
                    }
                }
            }
        }
        self.count += at - self.used;
        self.used = at;
        self.next_free = i64::from(at);
        self.pos = 0;
    }

    /// `php_array_merge_wrapper` from the second array on, into the first
    /// ([`ZArray::may_merge_in_place`]). Into a list as C does it: the
    /// internal pointer, the next index and the references of the list stay
    /// as they are but for what [`Self::append_list`] sets. Into a hash, for
    /// which C makes a new one: the pointer goes to the start.
    fn merge_in_place<'a>(&mut self, srcs: impl Iterator<Item = &'a HashTable>) {
        let list = self.is_packed();
        if !list {
            self.pos = 0;
        }
        for src in srcs {
            if self.is_packed() && src.is_packed_initialized() {
                self.append_list(src);
            } else if !src.is_empty() {
                // (C ignores `zend_hash_next_index_insert_new` failing too;
                // the caller has bounded the number of elements.)
                let _ = self.merge_next(src);
            }
        }
        if list {
            self.squeeze_hash_holes();
        }
    }

    /// `zend_hash_merge(self, src, zval_add_ref, 1)`: every element of `src`
    /// goes in under its key, in place of what is there, which is released
    /// at once.
    pub fn replace_with(&mut self, src: &HashTable) {
        if src.is_empty() {
            return;
        }
        let list = self.is_packed();
        // SAFETY: `src` is another table than `self`, and its places below
        // `used` are initialised; no release runs PHP code (destructors are
        // queued), so nothing changes either table meanwhile.
        unsafe {
            if !src.is_packed() {
                for i in 0..src.used {
                    let b = src.bucket(i);
                    if (*b).val.is_undef() {
                        continue;
                    }
                    let val = dup_merge_val(&raw const (*b).val);
                    let old = match (*b).key.kind() {
                        KeyRef::Int(k) => self.insert_int(*k, val),
                        KeyRef::Str(s) => self.insert_str_raw_ref(s, val),
                    };
                    if let Some(old) = old {
                        old.release_noted();
                    }
                }
            } else if list && self.used == self.count && src.used == src.count {
                // Two lists without holes: slot for slot, and what is left
                // of a longer `src` after them.
                let (old, new) = (self.used, src.used);
                if self.cap < new {
                    self.packed_resize(size_for(new as usize));
                }
                let (from, to) = (src.slots(), self.slots());
                if self.flags & src.flags & UNCOUNTED_VALS != 0 {
                    ptr::copy_nonoverlapping(from, to, new as usize);
                } else {
                    if src.flags & UNCOUNTED_VALS == 0 {
                        self.lend_slot();
                    }
                    for i in 0..new {
                        let val = dup_merge_val(from.add(i as usize));
                        let slot = to.add(i as usize);
                        if i < old {
                            ptr::replace(slot, val).release_noted();
                        } else {
                            slot.write(val);
                        }
                    }
                }
                if new > old {
                    self.used = new;
                    self.count = new;
                    self.next_free = i64::from(new);
                }
            } else {
                for i in 0..src.used {
                    let v = src.slots().add(i as usize);
                    if (*v).is_def() {
                        if let Some(old) = self.insert_int(i64::from(i), dup_merge_val(v)) {
                            old.release_noted();
                        }
                    }
                }
            }
        }
        if list {
            self.squeeze_hash_holes();
        }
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
                // SAFETY: as above; every slot below `used` is initialised.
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
            // SAFETY: as above; every bucket below `used` is initialised.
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

    /// `ZEND_FE_FETCH_R`'s step over what lies at `pos`: its value and, when
    /// `WANT_KEY`, its key as the two words of a `Value` (the payload, the
    /// type info). The key is lent: who stores it counts the handle its type
    /// info tells of. Nothing is changed, so the caller may still leave the
    /// step to someone else, which is how a hole is passed
    /// ([`FeStep::Hole`]): an array without holes needs no loop here.
    #[inline(always)]
    #[allow(clippy::inline_always)] // one step of every `foreach`
    #[must_use]
    pub fn fe_next<const WANT_KEY: bool>(&self, pos: u32) -> FeStep {
        if pos >= self.used {
            return FeStep::End;
        }
        if self.flags & PACKED != 0 {
            // SAFETY: `pos < used <= cap`: an initialised slot.
            let v = unsafe { self.slots().add(pos as usize) };
            // SAFETY: as above.
            if unexpected(unsafe { (*v).is_undef() }) {
                return FeStep::Hole;
            }
            return FeStep::Element(v.cast_const(), (u64::from(pos), u32::from(ty::LONG)));
        }
        let b = self.bucket(pos);
        // SAFETY: `pos < used <= cap`: an initialised bucket.
        if unexpected(unsafe { (*b).val.is_undef() }) {
            return FeStep::Hole;
        }
        let key = if WANT_KEY {
            // SAFETY: a live bucket; `key == 0` means an integer key in `h`,
            // anything else is a `ZStr` handle, counted when its two low bits
            // are clear.
            let (kw, h) = unsafe { (*b_key(b), *b_h(b)) };
            if kw == 0 {
                (h, u32::from(ty::LONG))
            } else if kw & 3 == 0 {
                let counted = u32::from(crate::value::IS_TYPE_REFCOUNTED) << 8;
                (kw as u64, u32::from(ty::STRING) | counted)
            } else {
                (kw as u64, u32::from(ty::STRING))
            }
        } else {
            (0, 0)
        };
        // SAFETY: the live bucket's value.
        FeStep::Element(unsafe { ptr::from_ref(&(*b).val) }, key)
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

    /// The key of the element whose value lies at `p`; `None` when `p` points
    /// anywhere else.
    #[must_use]
    pub fn key_of_value(&self, p: *const Value) -> Option<ArrayKey> {
        if self.cap == 0 {
            return None;
        }
        let stride = if self.is_packed() {
            size_of::<Value>()
        } else {
            size_of::<Bucket>()
        };
        let offset = p.addr().checked_sub(self.data.as_ptr().addr())?;
        if offset % stride != 0 {
            return None;
        }
        self.key_at(u32::try_from(offset / stride).ok()?)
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
        self.lend_slot();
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

    /// `zend_hash_index_lookup`'s miss: `k` is not in the table. (The caller
    /// has said that it lends the slot, here and in the two below.)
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
        self.lend_slot();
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
        self.lend_slot();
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
            let self_leaf = self.flags & UNCOUNTED_VALS != 0;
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
                        let info = type_info(p);
                        if type_of(info) != ty::UNDEF {
                            ptr::copy_nonoverlapping(p, dst, 16);
                            all_leaf &= info & COUNTED_INFO == 0;
                            dup_count(p, || dst, self);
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
                        all_leaf &= type_info(b) & COUNTED_INFO == 0;
                        dup_count(b, || dst, self);
                        b = b.add(32);
                        dst = dst.add(16);
                    }
                } else {
                    while b != end {
                        let info = type_info(b);
                        if type_of(info) != ty::UNDEF {
                            ptr::copy_nonoverlapping(b, dst, 16);
                            all_leaf &= info & COUNTED_INFO == 0;
                            dup_count(b, || dst, self);
                            dst = dst.add(16);
                        }
                        b = b.add(32);
                    }
                }
            }
        }
        t.set_uncounted(all_leaf);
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
        self.lend_slot();
        self.list_slots_to_permute()
    }

    /// [`Self::list_slots_mut`] for a sort in this file, which only moves the
    /// values about: `UNCOUNTED_VALS` stays.
    fn list_slots_to_permute(&mut self) -> Option<&mut [Value]> {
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
        if let Some(slots) = self.list_slots_to_permute() {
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
        let t = fill_packed(self.table_size() as usize, ints.into_iter().map(Value::Int));
        drop(self.replace_contents(t));
        self.pos = 0;
        true
    }

    /// `sort()` / `rsort()` of a table of strings in byte order
    /// (`SORT_STRING`, and with `not_numeric` `SORT_REGULAR`): the handles
    /// are sorted, equal strings keeping their order, and the table
    /// renumbered. `false`, nothing changed, for any other table, or one
    /// with a numeric string where those matter.
    pub fn sort_strs(&mut self, reverse: bool, not_numeric: bool) -> bool {
        fn sort(values: &mut [Value], reverse: bool) {
            fn text(v: &Value) -> &[u8] {
                match v.kind() {
                    Kind::Str(s) => s.as_bytes(),
                    _ => &[],
                }
            }
            if reverse {
                values.sort_by(|a, b| text(b).cmp(text(a)));
            } else {
                values.sort_by(|a, b| text(a).cmp(text(b)));
            }
        }
        if self.len() < 2 || !self.all_strings(not_numeric) {
            return false;
        }
        if let Some(slots) = self.list_slots_to_permute() {
            sort(slots, reverse);
            self.next_free = i64::from(self.used);
        } else {
            let size = self.table_size() as usize;
            let mut values: Vec<Value> = self.take_contents().into_iter().map(|(_, v)| v).collect();
            sort(&mut values, reverse);
            let t = fill_packed(size, values.into_iter());
            drop(self.replace_contents(t));
        }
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
                        let v = values.next().unwrap_or(Value::Null);
                        self.note_value(&v);
                        base.add(i).write(v);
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
                r.set_uncounted(self.flags & UNCOUNTED_VALS != 0);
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
            // SAFETY: the range is below `used`; its values were moved out or
            // taken above, so nothing is overwritten that needs a drop.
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
                if repl.flags & UNCOUNTED_VALS == 0 {
                    self.lend_slot();
                }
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
        // SAFETY: as in `find_str`; a found bucket is live.
        unsafe {
            let mut i = *self.head(h as u32);
            if i == INVALID {
                return Some(None);
            }
            loop {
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
                if i == INVALID {
                    return Some(None);
                }
                if unexpected(i == KEYED_END) {
                    return None;
                }
            }
        }
    }

    /// [`lean_find`](Self::lean_find), writable.
    #[inline(always)]
    #[must_use]
    pub fn lean_find_mut(&mut self, s: &ZStr, h: u64) -> Option<&mut Slot> {
        let b = self.find_str(s, h);
        if b.is_null() {
            return None;
        }
        self.lend_slot();
        // SAFETY: a found bucket is live; `self` is borrowed mutably.
        Some(unsafe { Slot::from_mut(chained_val(b)) })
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
            self.lend_slot();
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
                self.note_value(&v);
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
    /// Debug builds, before a table is freed: each element stands on the
    /// chain of its hash, no chain leads anywhere else, and each ends. A
    /// value written over a whole bucket breaks it (the link is in `u2`).
    #[cfg(debug_assertions)]
    #[allow(clippy::cast_possible_truncation)] // the hash's low word picks the chain
    fn assert_chains(&self) {
        // (`index_reset` emptied the heads of a table being sorted.)
        if self.cap == 0 || self.is_packed() || self.flags & INDEX_RESET != 0 {
            return;
        }
        // SAFETY: a hash's heads and buckets, each index checked first.
        unsafe {
            let (mut steps, mut found) = (0, 0);
            if self.flags & KEYED != 0 {
                assert_eq!(self.mask, u32::MAX, "keyed table: mask must be u32::MAX");
                assert_eq!(self.cap, 1, "keyed table: cap must be 1");
                assert!(self.used >= 1, "keyed table: used must be >= 1");
                let real_cap = self.keyed_real_cap();
                let s = self.bucket(real_cap);
                assert_eq!(*b_h(s), 0, "keyed sentinel: h != 0");
                assert_eq!(*b_key(s), 1, "keyed sentinel: key != 1");
                assert_eq!(*b_next(s), KEYED_END, "keyed sentinel: next != KEYED_END");
                for slot in 0..real_cap {
                    let head: *const u32 = self.keyed_head(slot);
                    let mut i = *head;
                    while i != INVALID {
                        assert!(i < self.used, "keyed chain: a link to {i} of {}", self.used);
                        let b = self.bucket(i);
                        // (`IntoIter` takes the key with the value: there is
                        // nothing left to hash.)
                        if (*b).val.is_def() {
                            let own: *const u32 = self.keyed_head_of(b);
                            assert!(own == head, "keyed chain: element {i} on another's chain");
                        }
                        steps += 1;
                        assert!(steps <= self.used, "keyed chain: it never ends");
                        found += u32::from((*b).val.is_def());
                        i = *b_next(b);
                    }
                }
            } else {
                for slot in 0..self.mask.wrapping_neg() {
                    let head: *const u32 = self.head(slot);
                    let mut i = *head;
                    while i != INVALID {
                        assert!(i < self.used, "hash chain: a link to {i} of {}", self.used);
                        let b = self.bucket(i);
                        let own: *const u32 = self.head(*b_h(b) as u32);
                        assert!(own == head, "hash chain: element {i} on another's chain");
                        steps += 1;
                        assert!(steps <= self.used, "hash chain: it never ends");
                        found += u32::from((*b).val.is_def());
                        i = *b_next(b);
                    }
                }
            }
            let held = (0..self.used).filter(|&i| (*self.bucket(i)).val.is_def());
            assert_eq!(found as usize, held.count(), "hash chain: elements on none");
        }
    }

    #[inline(never)]
    fn destroy(&mut self) {
        #[cfg(debug_assertions)]
        {
            self.assert_chains();
            self.assert_uncounted();
        }
        // SAFETY: every element below `used` is initialised; each is
        // released once; the block has the layout it was allocated with.
        unsafe {
            let data = self.data.as_ptr();
            if self.flags & UNCOUNTED_VALS != 0 {
                // No value needs a release; a key may.
                if self.flags & (PACKED | STATIC_KEYS) == 0 {
                    release_keys(data, self.used as usize);
                }
            } else if self.is_packed() {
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
    /// A list or a hash without holes is copied by one `memcpy`, the chain
    /// heads as they are, and a pass that raises the counts, which a table of
    /// uncounted values does without ([`UNCOUNTED_VALS`]; its keys are then
    /// counted on their own, unless they are uncounted too); a hash with holes
    /// is packed (`zend_array_dup_elements` with holes).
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
                    flags: PACKED | STATIC_KEYS | UNCOUNTED_VALS,
                    next_free: self.next_free,
                });
                return;
            }
            let src = self.data.as_ptr();
            let source: *const HashTable = self;
            let pos = self.pos_in_copy();
            // (`UNCOUNTED_VALS` goes with the values: it is as true of the copy.)
            let flags = self.flags & !(ITER_MASK | INDEX_RESET);
            #[cfg(debug_assertions)]
            self.assert_uncounted();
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
                    pos,
                    flags,
                    next_free: self.next_free,
                });
                let n = self.used as usize;
                if self.flags & UNCOUNTED_VALS != 0 {
                    // `zend_array_dup` of an `IS_ARRAY_IMMUTABLE` list, here
                    // of any list of uncounted values: no count to raise.
                    ptr::copy_nonoverlapping(src, dst, n * 16);
                } else {
                    dup_packed_elements(src, dst, n, source);
                }
            } else if unexpected(self.flags & KEYED != 0) {
                self.dup_keyed_into(t, flags);
            } else if self.used == self.count {
                // No holes: one contiguous `memcpy` of `heads + buckets[0..used]`
                // (`HT_USED_SIZE(source)`), then refcount pass.
                let real_cap = self.mask.wrapping_neg();
                let layout = hash_layout(real_cap);
                let p = alloc::alloc(layout);
                if unexpected(p.is_null()) {
                    alloc::handle_alloc_error(layout);
                }
                let heads = real_cap as usize * 4;
                let dst = p.add(heads);
                t.write(HashTable {
                    data: NonNull::new_unchecked(dst),
                    mask: self.mask,
                    cap: next_check_cap(self.used, real_cap),
                    used: self.used,
                    count: self.count,
                    pos,
                    flags,
                    next_free: self.next_free,
                });
                let n = self.used as usize;
                ptr::copy_nonoverlapping(src.sub(heads), p, heads + n * 32);
                if self.flags & UNCOUNTED_VALS != 0 {
                    if self.flags & STATIC_KEYS == 0 {
                        dup_key_counts(src, n);
                    }
                } else if self.flags & STATIC_KEYS != 0 {
                    dup_counts::<32, false>(src, dst, n, source);
                } else {
                    dup_counts::<32, true>(src, dst, n, source);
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

    /// Where the internal pointer stands in a copy (`zend_array_dup`): on
    /// the same element, or on the first one when it was past the end.
    #[inline(always)]
    #[allow(clippy::inline_always)] // a compare
    fn pos_in_copy(&self) -> u32 {
        if self.pos < self.used {
            self.pos
        } else {
            0
        }
    }

    /// Cold duplication path of [`dup_into`](Self::dup_into) for [`KEYED`] tables.
    #[cold]
    #[inline(never)]
    unsafe fn dup_keyed_into(&self, t: *mut HashTable, flags: u32) {
        // SAFETY: `self` is a non-empty `KEYED` table (`count > 0`, `used >= 1`).
        unsafe {
            let pos = self.pos_in_copy();
            let real_cap = self.keyed_real_cap();
            let dst_data = Self::keyed_alloc(real_cap);
            let src = self.data.as_ptr();
            let dst = dst_data.as_ptr();
            if self.used == self.count {
                t.write(HashTable {
                    data: dst_data,
                    mask: u32::MAX,
                    cap: 1,
                    used: self.used,
                    count: self.count,
                    pos,
                    flags,
                    next_free: self.next_free,
                });
                let n = self.used as usize;
                ptr::copy_nonoverlapping(src, dst, n * 32);
                if self.flags & STATIC_KEYS != 0 {
                    dup_counts::<32, false>(src, dst, n, self);
                } else {
                    dup_counts::<32, true>(src, dst, n, self);
                }
                if unexpected(self.flags & INDEX_RESET != 0) {
                    (*t).keyed_rechain();
                } else {
                    let heads_bytes = real_cap as usize * 4;
                    ptr::copy_nonoverlapping(
                        src.sub(8 + heads_bytes),
                        dst.sub(8 + heads_bytes),
                        heads_bytes,
                    );
                }
            } else {
                t.write(HashTable {
                    data: dst_data,
                    mask: u32::MAX,
                    cap: 1,
                    used: 0,
                    count: 0,
                    pos,
                    flags,
                    next_free: self.next_free,
                });
                let t = &mut *t;
                let mut to = 0u32;
                for from in 0..self.used {
                    let b = self.bucket(from);
                    if (*b).val.is_undef() {
                        continue;
                    }
                    let d = t.bucket(to);
                    ptr::copy_nonoverlapping(b, d, 1);
                    dup_value(d.cast(), self);
                    let kw = *b_key(d);
                    if kw != 0 {
                        key_addref(kw as u64);
                    }
                    if t.pos > to && t.pos <= from {
                        t.pos = to;
                    }
                    to += 1;
                }
                t.used = to;
                t.count = to;
                t.keyed_rechain();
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
            let pos = self.pos_in_copy();
            let real_cap = self.mask.wrapping_neg();
            t.write(HashTable {
                data: Self::hash_alloc(real_cap),
                mask: self.mask,
                cap: next_check_cap(self.count, real_cap),
                used: 0,
                count: 0,
                pos,
                flags,
                next_free: self.next_free,
            });
            let t = &mut *t;
            let mut to = 0u32;
            let (mut from, mut at) = (self.bucket(0), t.bucket(0));
            // The elements before the internal pointer, then the others: it
            // stands where the second part begins.
            for part_end in [self.bucket(self.pos_in_copy()), self.bucket(self.used)] {
                t.pos = to;
                while from != part_end {
                    if type_of(type_info(from.cast())) != ty::UNDEF {
                        ptr::copy_nonoverlapping(from, at, 1);
                        dup_count(from.cast(), || at.cast(), self);
                        key_addref_of(*b_key(from));
                        // On its chain at once: the heads are empty at first.
                        let head = t.head(Self::full_hash(from));
                        *b_next(at) = *head;
                        *head = to;
                        to += 1;
                        at = at.add(1);
                    }
                    from = from.add(1);
                }
            }
            t.used = to;
            t.count = to;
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

/// The table size of an array literal of `size` elements, and the flags that
/// record it ([`HashTable::with_capacity`]).
#[inline(always)]
fn literal_size(size: usize) -> (u32, u32) {
    if size <= MIN_SIZE as usize {
        (MIN_SIZE, 0)
    } else {
        let cap = size_for(size);
        (cap, cap.trailing_zeros() << HINT_SHIFT)
    }
}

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
pub(crate) const WATCHED: u32 = 1 << 31;

thread_local! {
    /// The watched arrays' blocks.
    static WATCHED_BLOCKS: std::cell::RefCell<std::collections::HashSet<usize>> =
        std::cell::RefCell::new(std::collections::HashSet::new());
}

thread_local! {
    /// The arrays [`ZArray::to_immutable_kept`] made since the last
    /// [`free_kept_arrays`]: they are not counted, so nothing else knows when
    /// they are not needed any more.
    static KEPT_ARRAYS: std::cell::RefCell<Vec<NonNull<ArrBox>>> =
        const { std::cell::RefCell::new(Vec::new()) };
    /// Their memory.
    static KEPT_BYTES: Cell<usize> = const { Cell::new(0) };
}

/// The memory of the arrays [`free_kept_arrays`] would free.
#[must_use]
pub fn kept_array_bytes() -> usize {
    KEPT_BYTES.with(Cell::get)
}

/// How many arrays [`free_kept_arrays`] would free.
#[must_use]
pub fn kept_array_count() -> usize {
    KEPT_ARRAYS.with(|l| l.borrow().len())
}

/// Frees the arrays [`ZArray::to_immutable_kept`] made, but not the first
/// `keep` of them (what [`kept_array_count`] was when they were made).
///
/// # Safety
///
/// Of those freed: no value that is still used, or copied, is one of them or holds one.
/// (Dropping such a value is fine: it does not look at the array.)
pub unsafe fn free_kept_arrays(keep: usize) {
    let gone = KEPT_ARRAYS.with(|l| {
        let mut l = l.borrow_mut();
        if keep == 0 {
            std::mem::take(&mut *l)
        } else {
            let at = keep.min(l.len());
            l.split_off(at)
        }
    });
    // SAFETY: the caller's.
    unsafe { free_listed(gone) };
}

/// Frees the first `gone` of the arrays [`ZArray::to_immutable_kept`] made.
///
/// # Safety
///
/// As for [`free_kept_arrays`].
pub unsafe fn free_first_kept_arrays(gone: usize) {
    let gone: Vec<_> = KEPT_ARRAYS.with(|l| {
        let mut l = l.borrow_mut();
        let gone = gone.min(l.len());
        let rest = l.split_off(gone);
        std::mem::replace(&mut *l, rest)
    });
    // SAFETY: the caller's.
    unsafe { free_listed(gone) };
}

/// # Safety
///
/// As for [`free_kept_arrays`]; `gone` are off the list.
unsafe fn free_listed(gone: Vec<NonNull<ArrBox>>) {
    if !gone.is_empty() {
        // (It knows arrays by their address: that will be another's.)
        clear_in_array_side_index();
    }
    for b in gone {
        // SAFETY: a listed array lives until it is freed here.
        let bytes = size_of::<ArrBox>() + unsafe { b.as_ref() }.table.block_size();
        KEPT_BYTES.with(|b| b.set(b.get() - bytes));
        // SAFETY: leaked from a box by `to_immutable_persistent_depth`, and
        // nobody's (the contract). What it holds is not counted: an array in
        // it is on the list itself, and is not looked at here.
        drop(unsafe { Box::from_raw(b.as_ptr()) });
    }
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
        ZArray(const { NonNull::new(ptr::without_provenance_mut(EMPTY_HANDLE)).unwrap() })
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
        let b = Box::new(ArrBox {
            count: Cell::new(1),
            gc: Cell::new(0),
            table,
        });
        ZArray(NonNull::from(Box::leak(b)))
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

    /// The array of an array literal (`ZEND_INIT_ARRAY`) for `size` elements
    /// whose first is `value`, without a key: a list with room for them all
    /// (`zend_new_array`, `zend_hash_real_init_packed`,
    /// `zend_hash_next_index_insert`), made as it is to be, not empty first.
    #[inline(never)]
    #[must_use]
    pub fn literal_list(size: usize, value: Value) -> ZArray {
        let (cap, hint) = literal_size(size);
        let layout = packed_layout(cap);
        // SAFETY: the layout is not zero-sized: two heads, then `cap` slots,
        // of which the first is written.
        let data = unsafe {
            let p = alloc::alloc(layout);
            if p.is_null() {
                alloc::handle_alloc_error(layout);
            }
            p.cast::<[u32; 2]>().write([INVALID; 2]);
            let slots = p.add(8);
            slots.cast::<Value>().write(value);
            NonNull::new_unchecked(slots)
        };
        ZArray::boxed(HashTable {
            data,
            mask: MIN_MASK,
            flags: PACKED | STATIC_KEYS | hint,
            used: 1,
            count: 1,
            pos: 0,
            cap,
            next_free: 1,
        })
    }

    /// [`literal_list`](Self::literal_list) of a first element with the
    /// string key `s`: a hash (`zend_hash_real_init_mixed`,
    /// `zend_hash_update`). `numeric_check`: a key like an integer is that
    /// integer (`ZEND_HANDLE_NUMERIC_STR`; a literal key was handled when
    /// it was compiled).
    #[inline(never)]
    #[must_use]
    pub fn literal_hash(size: usize, s: &ZStr, numeric_check: bool, value: Value) -> ZArray {
        let Some((h, bits, _)) = s.sym_key_fast() else {
            std::hint::cold_path();
            let (mut a, mut value) = (ZArray::new_mutable(size, true), value);
            let new = a
                .make_mut()
                .insert_sym_if_not_ref(s, numeric_check, &mut value);
            debug_assert!(new && value.is_undef());
            return a;
        };
        let (cap, hint) = literal_size(size);
        let mut flags = STATIC_KEYS | hint;
        if bits & 3 == 0 {
            // SAFETY: a counted string's block, which the key holds now.
            unsafe {
                let rc = bits as *mut u32;
                *rc = (*rc).wrapping_add(1);
            }
            flags &= !STATIC_KEYS;
        }
        let mut t = HashTable {
            data: HashTable::hash_alloc(cap),
            #[allow(clippy::cast_possible_wrap, clippy::cast_sign_loss)] // as `hash_first_block`
            mask: (cap as i32).wrapping_neg() as u32,
            flags,
            used: 0,
            count: 0,
            pos: 0,
            cap: next_check_cap(0, cap),
            next_free: i64::MIN,
        };
        let value = std::mem::ManuallyDrop::new(value);
        // SAFETY: the table is empty, with room; `value` is its now.
        unsafe { t.append_in_room(h, bits, &raw const *value) };
        ZArray::boxed(t)
    }

    /// `zend_new_array(size)`: allocates a fresh unshared (`refcount == 1`)
    /// mutable array with the requested size hint (and mixed/packed layout),
    /// for `ZEND_INIT_ARRAY` so adding the first element never triggers
    /// `ZArray::separate` and preserves the compile-time size hint.
    #[inline]
    #[must_use]
    pub fn new_mutable(size: usize, mixed: bool) -> ZArray {
        let table = if mixed {
            // `zend_hash_real_init_mixed`: the block now, so that the
            // first element goes in as every other does (found absent in
            // a table with room) instead of through the insert's slow
            // path and its first allocation.
            let mut t = HashTable::with_capacity_mixed(size);
            t.hash_grow();
            t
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
                t.note_value(v);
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
                &mut (*self.0.as_ptr()).table
            } else {
                self.separate()
            }
        }
    }

    /// Looks whether the values of a finished constant array are all
    /// uncounted and marks it (`UNCOUNTED_VALS`) when they are: one built
    /// through slots lent for writing, or whose strings were interned since,
    /// has lost the mark. Nobody holds a slot of it for writing.
    pub fn try_mark_uncounted(&self) {
        if self.is_uncounted() {
            return;
        }
        // SAFETY: live non-empty mutable `ArrBox`, single-threaded.
        unsafe {
            let t = &mut (*self.0.as_ptr()).table;
            if t.flags & UNCOUNTED_VALS == 0
                && (0..t.used).all(|i| !(*t.value_at(i)).is_refcounted())
            {
                t.flags |= UNCOUNTED_VALS;
            }
        }
    }

    /// Recursively converts a constant/literal array (including nested arrays
    /// and counted strings) into a permanently allocated, uncounted
    /// `IS_ARRAY_IMMUTABLE` handle (`IMMUTABLE_TAG` + `UNCOUNTED_VALS` +
    /// `STATIC_KEYS`). Returns `None` if any descendant holds a non-constant
    /// value (`Object`, `Resource`, `Reference`) or exceeds recursion depth.
    ///
    /// Callers in the VM should wrap this in `php_memlimit::persistent` so
    /// cached script arrays are not billed to per-request `memory_limit`.
    #[must_use]
    pub fn to_immutable_persistent(&self) -> Option<ZArray> {
        self.to_immutable_persistent_depth(0, false)
    }

    /// [`to_immutable_persistent`](Self::to_immutable_persistent) for a
    /// script the thread keeps: the arrays made are listed, and last until
    /// [`free_kept_arrays`].
    #[must_use]
    pub fn to_immutable_kept(&self) -> Option<ZArray> {
        self.to_immutable_persistent_depth(0, true)
    }

    fn to_immutable_persistent_depth(&self, depth: u32, kept: bool) -> Option<ZArray> {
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
        // A list stays one, holes included (`[3 => 1, 5 => 2]`): the positions
        // of the holes and the layout show in `array_rand()` and
        // `debug_zval_dump()`.
        let mut out = if src.is_packed() {
            let mut t = HashTable::new();
            t.packed_resize(size_for(src.used as usize));
            t
        } else {
            HashTable::with_capacity_mixed(src.count as usize)
        };
        for (k, v) in src.iter() {
            let pv = Self::persist_value(v, depth + 1, kept)?;
            match k.kind() {
                KeyRef::Int(i) => {
                    out.insert_int(*i, pv);
                }
                KeyRef::Str(s) => {
                    out.insert_str_raw(Self::persist_str(s), pv);
                }
            }
        }
        out.next_free = src.next_free;
        debug_assert_eq!(out.is_packed(), src.is_packed());
        debug_assert_eq!(out.count, src.count);
        debug_assert!(out.flags & STATIC_KEYS != 0);
        out.flags |= UNCOUNTED_VALS;
        let b = Box::new(ArrBox {
            count: Cell::new(2),
            gc: Cell::new(0),
            table: out,
        });
        let raw = NonNull::from(Box::leak(b));
        if kept {
            KEPT_ARRAYS.with(|l| l.borrow_mut().push(raw));
            // SAFETY: the box just leaked.
            let bytes = size_of::<ArrBox>() + unsafe { raw.as_ref() }.table.block_size();
            KEPT_BYTES.with(|b| b.set(b.get() + bytes));
        }
        // (8-byte aligned, so the tag's bit is free.)
        let tagged = raw.map_addr(|a| a | IMMUTABLE_TAG);
        Some(ZArray(tagged))
    }

    /// The bytes [`share_into`](Self::share_into) writes for this array.
    /// `None` when other processes could not read it there: it is not a
    /// [persistent one](Self::to_immutable_persistent), or a string of it is
    /// at an address where `same` does not promise them the same string.
    #[must_use]
    pub fn shared_size(&self, same: &dyn Fn(usize) -> bool) -> Option<usize> {
        if self.is_empty_handle() {
            return Some(0);
        }
        let t = self.table();
        // (The chains of a keyed table are this process's own.)
        if !self.is_immutable() || t.cap == 0 || t.flags & KEYED != 0 {
            return None;
        }
        let mut size = size_of::<ArrBox>() + t.block().1.next_multiple_of(8);
        for (k, v) in t.iter() {
            if let KeyRef::Str(s) = k.kind() {
                if !s.is_same_at(same) {
                    return None;
                }
            }
            size += match v.kind() {
                Kind::Undef | Kind::Null | Kind::Bool(_) | Kind::Int(_) | Kind::Float(_) => 0,
                Kind::Str(s) if s.is_same_at(same) => 0,
                Kind::Array(a) => a.shared_size(same)?,
                _ => return None,
            };
        }
        Some(size)
    }

    /// Writes this array with those in it to `*to`, 8-byte aligned, and moves
    /// `*to` behind it: an immutable array like this one.
    ///
    /// # Safety
    /// [`shared_size`](Self::shared_size) bytes can be written at `*to`; the
    /// result is not used once they are written again.
    #[must_use]
    pub unsafe fn share_into(&self, to: &mut *mut u8) -> ZArray {
        if self.is_empty_handle() {
            return ZArray::new();
        }
        let t = self.table();
        let (block, size) = t.block();
        // SAFETY: the contract: there is room for the array's head, its
        // table's block and the same of each array in it. The copies hold
        // nothing that is counted.
        unsafe {
            let head = to.cast::<ArrBox>();
            let copy = to.add(size_of::<ArrBox>());
            *to = copy.add(size.next_multiple_of(8));
            ptr::copy_nonoverlapping(ptr::from_ref(t), &raw mut (*head).table, 1);
            (&raw mut (*head).count).write(Cell::new(2));
            (&raw mut (*head).gc).write(Cell::new(0));
            ptr::copy_nonoverlapping(block, copy, size);
            let data = copy.add(t.data.as_ptr().offset_from_unsigned(block));
            (&raw mut (*head).table.data).write(NonNull::new_unchecked(data));
            let stride = if t.is_packed() {
                size_of::<Value>()
            } else {
                size_of::<Bucket>()
            };
            for i in 0..t.used as usize {
                let v = data.add(i * stride).cast::<Value>();
                if let Kind::Array(a) = (*v).kind() {
                    let shared = a.share_into(to);
                    (*v).set_shared_array(shared);
                }
            }
            ZArray(NonNull::new_unchecked(head).map_addr(|a| a | IMMUTABLE_TAG))
        }
    }

    /// Frees an array [`to_immutable_persistent`](Self::to_immutable_persistent)
    /// made, with those in it, which nothing counts.
    ///
    /// # Safety
    /// This is the only handle to it, each array in it is in no other, and
    /// nothing has searched it ([`clear_in_array_side_index`]).
    pub unsafe fn free_immutable(self) {
        if !self.is_immutable() {
            return;
        }
        for (_, v) in self.table().iter() {
            if let Kind::Array(a) = v.kind() {
                // SAFETY: the contract; the handle in the table is not used
                // again, and dropping it does nothing.
                unsafe { ptr::read(a).free_immutable() };
            }
        }
        let head = self.0.as_ptr().map_addr(|a| a & !IMMUTABLE_TAG);
        // SAFETY: the box it was made in, given up by the only handle.
        drop(unsafe { Box::from_raw(head) });
    }

    fn persist_value(v: &Value, depth: u32, kept: bool) -> Option<Value> {
        match v.kind() {
            Kind::Undef => Some(Value::UNDEF),
            Kind::Null => Some(Value::Null),
            Kind::Bool(b) => Some(Value::Bool(*b)),
            Kind::Int(i) => Some(Value::Int(*i)),
            Kind::Float(f) => Some(Value::Float(*f)),
            Kind::Str(s) => Some(Value::Str(Self::persist_str(s))),
            Kind::Array(a) => a
                .to_immutable_persistent_depth(depth, kept)
                .map(Value::Array),
            Kind::Object(_) | Kind::Resource(_) | Kind::Reference(_) => None,
        }
    }

    /// `zend_accel_store_interned_string`: every string of a persisted
    /// array is interned, a short one kept in the handle too.
    fn persist_str(s: &ZStr) -> ZStr {
        if s.is_interned() {
            return s.clone();
        }
        let interned = ZStr::intern_permanent(s.as_bytes());
        if s.is_valid_utf8() {
            interned.mark_valid_utf8();
        }
        interned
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
    /// sole mutable owner (`!empty && !immutable && refcount == 1`), returns
    /// `&mut HashTable` without any separation call.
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
        let mut b = Box::<ArrBox>::new_uninit();
        let p = b.as_mut_ptr();
        // SAFETY: every field of the block is written before it is assumed
        // initialised; `dup_into` writes the whole table.
        let new = unsafe {
            (&raw mut (*p).count).write(Cell::new(1));
            (&raw mut (*p).gc).write(Cell::new(0));
            src.dup_into(&raw mut (*p).table);
            ZArray(NonNull::from(Box::leak(b.assume_init())))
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

    /// Whether this handle is the sole owner of a mutable, unrooted array
    /// (`!is_uncounted() && count == 1 && gc == 0`): transforming it in place
    /// is invisible to all PHP observers, including `debug_zval_dump()` and
    /// `gc_status()['roots']`.
    #[inline]
    #[must_use]
    pub fn is_unique_unrooted(&self) -> bool {
        !self.is_uncounted() && {
            // SAFETY: `!self.is_uncounted()` proves `self.0` points to a live `ArrBox`.
            let b = unsafe { &*self.0.as_ptr() };
            b.count.get() == 1 && b.gc.get() == 0
        }
    }

    /// Reverses a uniquely held, unrooted, hole-free packed array in place
    /// while preserving `UNCOUNTED_VALS`.
    #[inline]
    pub fn reverse_packed_in_place(&mut self) {
        debug_assert!(self.is_unique_unrooted());
        // SAFETY: sole mutable owner of `ArrBox`.
        unsafe { (*self.0.as_ptr()).table.reverse_packed_in_place() };
    }

    /// Slices a uniquely held, unrooted, hole-free packed array in place
    /// while preserving `UNCOUNTED_VALS`.
    #[inline]
    pub fn slice_packed_in_place(&mut self, skip: usize, take: usize) {
        debug_assert!(self.is_unique_unrooted());
        // SAFETY: sole mutable owner of `ArrBox`.
        unsafe { (*self.0.as_ptr()).table.slice_packed_in_place(skip, take) };
    }

    /// Right-pads a uniquely held, unrooted, hole-free packed array in place
    /// while preserving `UNCOUNTED_VALS` when `value` is uncounted.
    #[inline]
    pub fn pad_packed_right_in_place(&mut self, size: usize, value: &Value) {
        debug_assert!(self.is_unique_unrooted());
        // SAFETY: sole mutable owner of `ArrBox`.
        unsafe {
            (*self.0.as_ptr())
                .table
                .pad_packed_right_in_place(size, value);
        }
    }

    /// Whether the result of `array_merge()` can be built in this array, its
    /// first argument, which the call owns: for a list without holes as
    /// `php_array_merge_wrapper` does (`zend_may_modify_arg_in_place`); for a
    /// hash, which C copies, only when nobody can tell: its keys are all
    /// strings, so none is renumbered, and it has no holes and no counted
    /// value but strings (`HashTable::holds_only_plain`).
    #[must_use]
    pub fn may_merge_in_place(&self) -> bool {
        if self.is_packed() {
            self.refcount() == 1 && self.is_packed_initialized() && self.is_without_holes()
        } else {
            self.is_unique_unrooted()
                && self.next_free_element() == i64::MIN
                && self.is_without_holes()
                && self.holds_only_plain()
        }
    }

    /// `array_merge()` of this array, which the call owns and
    /// [`Self::may_merge_in_place`], and `srcs`.
    pub fn merge_in_place<'a>(&mut self, srcs: impl Iterator<Item = &'a HashTable>) {
        debug_assert!(self.may_merge_in_place());
        // SAFETY: `may_merge_in_place`: the only handle of a counted block,
        // so no `src` is this table.
        unsafe { (*self.0.as_ptr()).table.merge_in_place(srcs) };
    }

    /// [`HashTable::filter_true`] in this array, when nobody else holds it
    /// and nobody can tell; `false`, nothing changed, otherwise.
    #[must_use]
    pub fn filter_true_in_place(&mut self) -> bool {
        if !self.is_unique_unrooted() {
            return false;
        }
        // SAFETY: the only handle of a counted block.
        unsafe { (*self.0.as_ptr()).table.filter_true_in_place() }
    }

    /// Whether this array can be the result of `array_change_key_case()` of
    /// itself: nobody else holds it, and no key changes. Its internal pointer
    /// and next index are then those of the new array C makes.
    #[must_use]
    pub fn change_key_case_in_place(&mut self, upper: bool) -> bool {
        if !self.is_unique_unrooted() {
            return false;
        }
        // SAFETY: the only handle of a counted block.
        unsafe { (*self.0.as_ptr()).table.keeps_key_case(upper) }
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

    /// Whether a refcounted `ZArray` whose `ArrBox` pointer is `block` needs
    /// no GC root buffering when decremented while shared: it is buffered
    /// already. One without elements is buffered like any other, as only
    /// `zend_empty_array` is immutable in php-src, and so is an
    /// `UNCOUNTED_VALS` table: it is our flag, and php-src's literal arrays
    /// are refcounted and collectable unless opcache made them immutable.
    ///
    /// # Safety
    /// `block` points to a live heap `ArrBox` (never the static empty handle).
    #[inline(always)]
    pub unsafe fn block_skip_gc_root(block: *const u32) -> bool {
        // SAFETY: `count` is at offset 0 of `ArrBox`.
        let b = unsafe { &*block.cast::<ArrBox>() };
        b.gc.get() & !WATCHED != 0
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

    /// Whether a counted array is no possible root yet (`GC_INFO`).
    ///
    /// # Safety
    /// The array has a block ([`Self::is_uncounted`] says no).
    #[inline(always)]
    #[allow(clippy::inline_always)] // a load and a test, at releases
    pub(crate) unsafe fn counted_may_leak(&self) -> bool {
        debug_assert!(!self.is_uncounted());
        // SAFETY: the caller's; the block lives while a handle does.
        unsafe { (*self.0.as_ptr()).gc.get() & !WATCHED == 0 }
    }

    /// The block's address as a pointer ([`Obj::as_raw`](crate::Obj::as_raw)),
    /// for an array that is counted.
    #[inline]
    #[must_use]
    pub fn as_raw(&self) -> NonNull<()> {
        self.0.cast()
    }

    /// Sets `GC_INFO` of an array that is in no root buffer: the cycle
    /// collector keeps the array's node number there while it looks at the
    /// graph ([`GC_NODE`](crate::ref_roots::GC_NODE)), and puts the 0 back.
    #[inline]
    pub fn set_gc_info(&self, info: u32) {
        if !self.is_uncounted() {
            // SAFETY: the block lives while a handle does.
            unsafe { ZArray::set_block_mark(self.box_ptr(), info) };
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
            t.clear_hash_heads();
            t.flags |= INDEX_RESET;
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
        Some(unsafe { &mut (*self.0.as_ptr()).table })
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
                Some(&mut (*self.0.as_ptr()).table)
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

    // -- O(1) lazy side-index for `IMMUTABLE_TAG` arrays ---------------------

    /// Computes the stale-pointer-safe cache fingerprint for an
    /// `IMMUTABLE_TAG` array of length `>= SIDE_INDEX_MIN_LEN`.
    #[inline(always)]
    #[allow(clippy::inline_always, clippy::cast_ptr_alignment)]
    fn side_index_key(&self, t: &HashTable, epoch: u64) -> SideIndexKey {
        debug_assert!(self.is_immutable() && t.used >= SIDE_INDEX_MIN_LEN);
        let stride: usize = if t.flags & PACKED != 0 { 16 } else { 32 };
        let base = t.data.as_ptr();
        // SAFETY: `t.used >= SIDE_INDEX_MIN_LEN` (`8`), so slots `0` and
        // `t.used - 1` are initialised `Value`s aligned to 8 bytes.
        let (first_word, last_word) = unsafe {
            let p0 = base;
            let plast = base.add((t.used as usize - 1) * stride);
            let w0 = p0.cast::<u64>().read()
                ^ (u64::from(p0.add(crate::value::TYPE_OFFSET).cast::<u32>().read()) << 48);
            let wl = plast.cast::<u64>().read()
                ^ (u64::from(plast.add(crate::value::TYPE_OFFSET).cast::<u32>().read()) << 48);
            (w0, wl)
        };
        SideIndexKey {
            addr: self.0.as_ptr().addr(),
            used: t.used,
            count: t.count,
            first_word,
            last_word,
            epoch,
        }
    }

    /// Probes the 64-slot thread-local side-index for an `IMMUTABLE_TAG` array
    /// (`len >= 8`), applying the 2-hit promotion policy.
    ///
    /// # Observability Invariant
    ///
    /// - Only `IMMUTABLE_TAG` arrays (`self.is_immutable()`) with `used >= 8`
    ///   participate; mutable arrays and short arrays return `None` in 1-2
    ///   instructions without touching TLS.
    /// - All internal `SideIndex` heap allocations and deallocations run under
    ///   `run_in_array_persistent` (`php_memlimit::persistent` in the VM), so
    ///   `memory_get_usage()` and `memory_limit` observe zero change.
    /// - Every `ZStr` and `ArrayKey` stored in `SideIndex` comes from an
    ///   `IMMUTABLE_TAG` array (uncounted/interned/inline/int), so neither
    ///   refcounts nor GC root counts nor internal array pointers (`pos`) are
    ///   ever modified.
    #[inline(always)]
    #[allow(clippy::inline_always)]
    fn with_side_index<R>(&self, t: &HashTable, f: impl FnOnce(&SideIndex) -> R) -> Option<R> {
        if !self.is_immutable() || t.used < SIDE_INDEX_MIN_LEN {
            return None;
        }
        let cache_ptr = SIDE_INDEX_PTR.with(Cell::get);
        let cache_ptr = if unexpected(cache_ptr.is_null()) {
            init_side_index_cache()
        } else {
            cache_ptr
        };
        if unexpected(cache_ptr.is_null()) {
            return None;
        }
        let epoch = SIDE_INDEX_EPOCH.load(Atomic::Relaxed);
        let key = self.side_index_key(t, epoch);
        let slot_idx = side_index_slot(key.addr);
        // SAFETY: `cache_ptr` points to this thread's live `SideIndexCache`;
        // `f` only probes `SideIndex` and never re-enters `with_side_index`
        // or runs PHP code.
        let slot = unsafe { &mut (*cache_ptr).slots[slot_idx] };
        if slot.key == key {
            if let Some(idx) = slot.index.as_deref() {
                return Some(f(idx));
            }
        }
        side_index_miss_cold(slot, key, t).map(f)
    }

    /// Strict (`===`) integer membership test (`in_array($int, $arr, true)`),
    /// using the O(1) lazy side-index on `IMMUTABLE_TAG` arrays (`len >= 8`)
    /// and the const-stride / SSE2 packed scan otherwise.
    #[inline]
    pub fn contains_int_strict(&self, n: i64) -> Option<bool> {
        let t = self.table();
        if let Some(found) = self.with_side_index(t, |idx| idx.find_int(n).is_some()) {
            return Some(found);
        }
        t.contains_int_strict(n)
    }

    /// Strict (`===`) string membership test (`in_array($str, $arr, true)`),
    /// using the O(1) lazy side-index on `IMMUTABLE_TAG` arrays (`len >= 8`)
    /// and the const-stride / SSE2 packed scan otherwise.
    #[inline]
    pub fn contains_str_strict(&self, needle: &ZStr) -> Option<bool> {
        let t = self.table();
        if let Some(found) = self.with_side_index(t, |idx| idx.find_str(needle).is_some()) {
            return Some(found);
        }
        t.contains_str_strict(needle)
    }

    /// Strict (`===`) integer key lookup (`array_search($int, $arr, true)`),
    /// returning the first matching key in array iteration order.
    #[inline]
    #[allow(clippy::option_option)]
    pub fn find_int_strict(&self, n: i64) -> Option<Option<Value>> {
        let t = self.table();
        if let Some(res) = self.with_side_index(t, |idx| idx.find_int(n).map(ArrayKey::to_value)) {
            return Some(res);
        }
        t.find_int_strict(n)
    }

    /// Strict (`===`) string key lookup (`array_search($str, $arr, true)`),
    /// returning the first matching key in array iteration order.
    #[inline]
    #[allow(clippy::option_option)]
    pub fn find_str_strict(&self, needle: &ZStr) -> Option<Option<Value>> {
        let t = self.table();
        if let Some(res) =
            self.with_side_index(t, |idx| idx.find_str(needle).map(ArrayKey::to_value))
        {
            return Some(res);
        }
        t.find_str_strict(needle)
    }

    /// Loose (`==`) non-numeric string membership test (`in_array($str, $arr)`)
    /// for a needle whose first byte is `> b'9'`.
    ///
    /// Only consults the immutable-array side-index when `needle` starts above
    /// `'9'` AND the array contains exclusively non-numeric strings
    /// (`all_non_numeric_strings && !has_bool_true && !has_float_zero &&
    /// !has_null && !has_empty_str`), falling back to [`HashTable::contains_text_loose`]
    /// otherwise.
    #[inline]
    #[must_use]
    pub fn contains_text_loose(&self, needle: &ZStr) -> Option<bool> {
        debug_assert!(needle.as_bytes().first().is_some_and(|&c| c > b'9'));
        let t = self.table();
        if needle.first_byte_or_zero() > b'9' {
            if let Some(Some(found)) = self.with_side_index(t, |idx| {
                idx.can_loose_non_numeric_str()
                    .then(|| idx.find_str(needle).is_some())
            }) {
                return Some(found);
            }
        }
        t.contains_text_loose(needle)
    }

    /// Loose (`==`) non-numeric string key lookup (`array_search($str, $arr)`)
    /// for a needle whose first byte is `> b'9'`.
    ///
    /// Consults the immutable-array side-index under the exact same non-numeric
    /// guard as [`Self::contains_text_loose`], falling back to
    /// [`HashTable::find_text_loose`] otherwise.
    #[inline]
    #[must_use]
    #[allow(clippy::option_option)]
    pub fn find_text_loose(&self, needle: &ZStr) -> Option<Option<Value>> {
        debug_assert!(needle.as_bytes().first().is_some_and(|&c| c > b'9'));
        let t = self.table();
        if needle.first_byte_or_zero() > b'9' {
            if let Some(Some(res)) = self.with_side_index(t, |idx| {
                idx.can_loose_non_numeric_str()
                    .then(|| idx.find_str(needle).map(ArrayKey::to_value))
            }) {
                return Some(res);
            }
        }
        t.find_text_loose(needle)
    }

    /// Loose (`==`) integer key lookup (`array_search($int, $arr)`) when every
    /// element is an integer (`==` is identical to `===`).
    #[inline]
    #[allow(clippy::option_option)]
    pub fn find_int_in_ints(&self, n: i64) -> Option<Option<Value>> {
        let t = self.table();
        if let Some(Some(res)) = self.with_side_index(t, |idx| {
            idx.all_ints()
                .then(|| idx.find_int(n).map(ArrayKey::to_value))
        }) {
            return Some(res);
        }
        t.find_int_in_ints(n)
    }

    /// Loose (`==`) integer membership test (`in_array($int, $arr)`) when every
    /// element is an integer (`==` is identical to `===`).
    #[inline]
    pub fn contains_int_in_ints(&self, n: i64) -> Option<bool> {
        let t = self.table();
        if let Some(Some(found)) =
            self.with_side_index(t, |idx| idx.all_ints().then(|| idx.find_int(n).is_some()))
        {
            return Some(found);
        }
        t.contains_int_in_ints(n)
    }
}

// -- 64-slot thread-local immutable-array search side-index ------------------

/// Number of slots in the direct-mapped thread-local immutable-array
/// side-index cache (power of 2).
const SIDE_INDEX_SLOTS: usize = 64;

/// Minimum length of an `IMMUTABLE_TAG` array to enter the O(1) lazy
/// side-index; shorter arrays use the linear / SSE2 packed scan directly.
const SIDE_INDEX_MIN_LEN: u32 = 8;

/// `SideIndex::flags` bits recording element-type invariants for loose (`==`)
/// search eligibility.
const SIDE_ALL_NON_NUMERIC_STRINGS: u8 = 1 << 0;
const SIDE_HAS_BOOL_TRUE: u8 = 1 << 1;
const SIDE_HAS_FLOAT_ZERO: u8 = 1 << 2;
const SIDE_HAS_NULL: u8 = 1 << 3;
const SIDE_HAS_EMPTY_STR: u8 = 1 << 4;
const SIDE_ALL_INTS: u8 = 1 << 5;
const SIDE_LOOSE_STR_DISALLOWED: u8 =
    SIDE_HAS_BOOL_TRUE | SIDE_HAS_FLOAT_ZERO | SIDE_HAS_NULL | SIDE_HAS_EMPTY_STR;

/// Hook signature for running side-index heap allocations and deallocations
/// outside PHP's `memory_get_usage()` and `memory_limit`.
type PersistentScopeFn = fn(&mut dyn FnMut());

/// Process-wide persistent allocation scope installed by the VM
/// (`php_memlimit::persistent`). Null in standalone `php-runtime` unit tests.
static IN_ARRAY_PERSISTENT_SCOPE: AtomicPtr<()> = AtomicPtr::new(ptr::null_mut());

/// Global invalidation epoch incremented by [`clear_in_array_side_index`].
static SIDE_INDEX_EPOCH: AtomicU64 = AtomicU64::new(1);

/// Installs (or clears) the persistent-allocation scope (the VM's
/// `php_memlimit::persistent`) wrapping all heap allocations and deallocations
/// of the immutable-array `in_array()` / `array_search()` side-index so they
/// remain invisible to `memory_get_usage()` and `memory_limit`.
pub fn set_in_array_persistent_scope(f: Option<fn(&mut dyn FnMut())>) {
    let p = f.map_or(ptr::null_mut(), |g| g as *mut ());
    IN_ARRAY_PERSISTENT_SCOPE.store(p, Atomic::Release);
}

/// Runs `f` inside the installed persistent-allocation scope (if any).
#[inline]
fn run_in_array_persistent(f: impl FnOnce()) {
    let p = IN_ARRAY_PERSISTENT_SCOPE.load(Atomic::Acquire);
    if p.is_null() {
        f();
        return;
    }
    // SAFETY: `p` was stored by `set_in_array_persistent_scope` from a valid
    // `fn(&mut dyn FnMut())` function pointer.
    let scope: PersistentScopeFn = unsafe { std::mem::transmute::<*mut (), PersistentScopeFn>(p) };
    let mut f = Some(f);
    scope(&mut || {
        if let Some(func) = f.take() {
            func();
        }
    });
}

/// Clears this thread's immutable-array `in_array()` / `array_search()`
/// side-index cache and bumps the global epoch so all other threads invalidate
/// stale cached slots on their next lookup.
///
/// The index knows an immutable array by its address, its length and its first
/// and last element, and another array can come to lie in its place. So
/// [`free_kept_arrays`] and [`free_first_kept_arrays`] call this, and a thread
/// does before it runs code again after a restart (`opcache_reset`), with which
/// the strings of opcache's segment and the constant arrays of the scripts there
/// go ([`ZArray::share_into`]). Those of [`ZArray::to_immutable_persistent`] stay
/// for good, but for one nobody has searched yet ([`ZArray::free_immutable`]).
pub fn clear_in_array_side_index() {
    SIDE_INDEX_EPOCH.fetch_add(1, Atomic::AcqRel);
    let cache_ptr = SIDE_INDEX_PTR.with(Cell::get);
    if cache_ptr.is_null() {
        return;
    }
    // SAFETY: `cache_ptr` points to this thread's live `SideIndexCache` and
    // nothing else holds a borrow of it here. Any `Box<SideIndex>` drop runs
    // inside `run_in_array_persistent` so `memory_get_usage()` is unaffected.
    let cache = unsafe { &mut *cache_ptr };
    let mut any_index = false;
    for slot in &mut cache.slots {
        slot.key = SideIndexKey::EMPTY;
        slot.candidate_key = SideIndexKey::EMPTY;
        if slot.index.is_some() {
            any_index = true;
        }
    }
    if any_index {
        run_in_array_persistent(|| {
            for slot in &mut cache.slots {
                slot.index = None;
            }
        });
    }
}

/// Stale-pointer-safe fingerprint identifying an `IMMUTABLE_TAG` array at a
/// specific cache epoch.
#[derive(Clone, Copy, PartialEq, Eq)]
struct SideIndexKey {
    addr: usize,
    used: u32,
    count: u32,
    first_word: u64,
    last_word: u64,
    epoch: u64,
}

impl SideIndexKey {
    const EMPTY: Self = Self {
        addr: 0,
        used: 0,
        count: 0,
        first_word: 0,
        last_word: 0,
        epoch: 0,
    };
}

/// One open-addressed string entry in [`SideIndex`].
///
/// `hash == 0` marks an empty slot (every `ZStr::hash_value()` has bit 63 set
/// and is therefore always non-zero).
struct StrEntry {
    hash: u64,
    val: ZStr,
    key: ArrayKey,
}

/// One open-addressed integer entry in [`SideIndex`].
struct IntEntry {
    val: i64,
    key: ArrayKey,
    occupied: bool,
}

/// Lazily constructed O(1) lookup tables for an `IMMUTABLE_TAG` array
/// (`len >= 8`).
///
/// Strictly separates string values (`str_entries`) from integer values
/// (`int_entries`), records the first matching [`ArrayKey`] in iteration order
/// on duplicates, and compares full string bytes on probe (never pointer-only
/// equality, because `F_INTERNED | F_STATIC` opcache SHM strings can have
/// distinct addresses from request-interned or counted strings with identical
/// bytes).
struct SideIndex {
    str_entries: Box<[StrEntry]>,
    str_mask: usize,
    int_entries: Box<[IntEntry]>,
    int_mask: usize,
    flags: u8,
}

/// Full byte equality for two [`ZStr`] handles (inline, counted, request-
/// interned, permanent-interned, or `F_INTERNED | F_STATIC` SHM blocks).
#[inline(always)]
#[allow(clippy::inline_always)]
fn side_str_eq(a: &ZStr, b: &ZStr) -> bool {
    string::eq_quick(a, b).unwrap_or_else(|| eq_long_in_place(a, b))
}

#[inline(always)]
#[allow(
    clippy::inline_always,
    clippy::cast_sign_loss,
    clippy::cast_possible_truncation
)]
fn hash_int_val(n: i64) -> usize {
    let x = (n as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    (x ^ (x >> 32)) as usize
}

#[inline(always)]
#[allow(clippy::inline_always, clippy::cast_possible_truncation)]
fn side_index_slot(addr: usize) -> usize {
    (((addr as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 58) as usize) & (SIDE_INDEX_SLOTS - 1)
}

/// Pass 1 of [`SideIndex::build`]: counts string and integer elements and
/// computes the loose-mode eligibility flags.
fn scan_side_index_stats(t: &HashTable) -> (usize, usize, u8) {
    let mut str_count = 0usize;
    let mut int_count = 0usize;
    let mut all_non_numeric_strings = true;
    let mut all_ints = true;
    let mut flags = 0u8;

    for (_, v) in t.iter() {
        match v.kind() {
            Kind::Str(s) => {
                str_count += 1;
                all_ints = false;
                if s.is_empty() {
                    flags |= SIDE_HAS_EMPTY_STR;
                    all_non_numeric_strings = false;
                } else if s.first_byte_or_zero() <= b'9' {
                    all_non_numeric_strings = false;
                }
            }
            Kind::Int(_) => {
                int_count += 1;
                all_non_numeric_strings = false;
            }
            Kind::Bool(true) => {
                all_non_numeric_strings = false;
                all_ints = false;
                flags |= SIDE_HAS_BOOL_TRUE;
            }
            Kind::Bool(false) => {
                all_non_numeric_strings = false;
                all_ints = false;
            }
            Kind::Null | Kind::Undef => {
                all_non_numeric_strings = false;
                all_ints = false;
                flags |= SIDE_HAS_NULL;
            }
            Kind::Float(f) => {
                all_non_numeric_strings = false;
                all_ints = false;
                // Bit test matches IEEE-754 `+0.0` and `-0.0` without `float_cmp`.
                if (f.to_bits() & !(1u64 << 63)) == 0 {
                    flags |= SIDE_HAS_FLOAT_ZERO;
                }
            }
            _ => {
                all_non_numeric_strings = false;
                all_ints = false;
            }
        }
    }
    if all_non_numeric_strings {
        flags |= SIDE_ALL_NON_NUMERIC_STRINGS;
    }
    if all_ints {
        flags |= SIDE_ALL_INTS;
    }
    (str_count, int_count, flags)
}

impl SideIndex {
    /// Builds open-addressed string and integer tables for `t` in exact array
    /// iteration order (keeping the first key when duplicate values exist).
    /// Must be called inside [`run_in_array_persistent`].
    fn build(t: &HashTable) -> Option<Self> {
        let (str_count, int_count, flags) = scan_side_index_stats(t);
        let (mut str_entries, str_mask) = if str_count > 0 {
            let cap = str_count
                .checked_mul(2)
                .and_then(usize::checked_next_power_of_two)?
                .max(4);
            let mut v = Vec::with_capacity(cap);
            v.resize_with(cap, || StrEntry {
                hash: 0,
                val: ZStr::empty(),
                key: ArrayKey::Int(0),
            });
            (v.into_boxed_slice(), cap - 1)
        } else {
            (Box::default(), 0)
        };
        let (mut int_entries, int_mask) = if int_count > 0 {
            let cap = int_count
                .checked_mul(2)
                .and_then(usize::checked_next_power_of_two)?
                .max(4);
            let mut v = Vec::with_capacity(cap);
            v.resize_with(cap, || IntEntry {
                val: 0,
                key: ArrayKey::Int(0),
                occupied: false,
            });
            (v.into_boxed_slice(), cap - 1)
        } else {
            (Box::default(), 0)
        };

        if str_mask != 0 || int_mask != 0 {
            for (k, v) in t.iter() {
                match v.kind() {
                    Kind::Str(s) if str_mask != 0 => {
                        let h = s.hash_value();
                        #[allow(clippy::cast_possible_truncation)]
                        let mut idx = (h as usize) & str_mask;
                        loop {
                            let slot = &mut str_entries[idx];
                            if slot.hash == 0 {
                                slot.hash = h;
                                slot.val = s.clone();
                                slot.key = k.clone();
                                break;
                            }
                            if slot.hash == h && side_str_eq(&slot.val, s) {
                                // Duplicate value: preserve FIRST matching key.
                                break;
                            }
                            idx = (idx + 1) & str_mask;
                        }
                    }
                    Kind::Int(n) if int_mask != 0 => {
                        let mut idx = hash_int_val(*n) & int_mask;
                        loop {
                            let slot = &mut int_entries[idx];
                            if !slot.occupied {
                                slot.val = *n;
                                slot.key = k.clone();
                                slot.occupied = true;
                                break;
                            }
                            if slot.val == *n {
                                // Duplicate value: preserve FIRST matching key.
                                break;
                            }
                            idx = (idx + 1) & int_mask;
                        }
                    }
                    _ => {}
                }
            }
        }

        Some(Self {
            str_entries,
            str_mask,
            int_entries,
            int_mask,
            flags,
        })
    }

    #[inline(always)]
    #[allow(clippy::inline_always)]
    const fn can_loose_non_numeric_str(&self) -> bool {
        (self.flags & (SIDE_ALL_NON_NUMERIC_STRINGS | SIDE_LOOSE_STR_DISALLOWED))
            == SIDE_ALL_NON_NUMERIC_STRINGS
    }

    #[inline(always)]
    #[allow(clippy::inline_always)]
    const fn all_ints(&self) -> bool {
        self.flags & SIDE_ALL_INTS != 0
    }

    #[inline(always)]
    #[allow(clippy::inline_always, clippy::cast_possible_truncation)]
    fn find_str(&self, needle: &ZStr) -> Option<&ArrayKey> {
        let mask = self.str_mask;
        if mask == 0 {
            return None;
        }
        let h = needle.hash_value();
        let mut idx = (h as usize) & mask;
        // SAFETY: `mask != 0` guarantees `self.str_entries.len() == mask + 1`
        // with load factor <= 0.5, so every masked index is in bounds and at
        // least one empty slot (`hash == 0`) always terminates the probe.
        unsafe {
            loop {
                let slot = self.str_entries.get_unchecked(idx);
                if slot.hash == 0 {
                    return None;
                }
                if slot.hash == h && side_str_eq(&slot.val, needle) {
                    return Some(&slot.key);
                }
                idx = (idx + 1) & mask;
            }
        }
    }

    #[inline(always)]
    #[allow(clippy::inline_always)]
    fn find_int(&self, n: i64) -> Option<&ArrayKey> {
        let mask = self.int_mask;
        if mask == 0 {
            return None;
        }
        let mut idx = hash_int_val(n) & mask;
        // SAFETY: `mask != 0` guarantees `self.int_entries.len() == mask + 1`
        // with load factor <= 0.5, so every masked index is in bounds and at
        // least one unoccupied slot always terminates the probe.
        unsafe {
            loop {
                let slot = self.int_entries.get_unchecked(idx);
                if !slot.occupied {
                    return None;
                }
                if slot.val == n {
                    return Some(&slot.key);
                }
                idx = (idx + 1) & mask;
            }
        }
    }
}

/// One slot of the 64-slot direct-mapped cache. Keeping `candidate_key`
/// separate from `(key, index)` implements 2-hit promotion while preventing a
/// single cold colliding lookup from evicting an already-hot built index.
struct SideIndexSlot {
    key: SideIndexKey,
    candidate_key: SideIndexKey,
    index: Option<Box<SideIndex>>,
}

impl SideIndexSlot {
    const EMPTY: Self = Self {
        key: SideIndexKey::EMPTY,
        candidate_key: SideIndexKey::EMPTY,
        index: None,
    };
}

struct SideIndexCache {
    slots: [SideIndexSlot; SIDE_INDEX_SLOTS],
}

impl SideIndexCache {
    const fn new() -> Self {
        Self {
            slots: [const { SideIndexSlot::EMPTY }; SIDE_INDEX_SLOTS],
        }
    }
}

impl Drop for SideIndexCache {
    fn drop(&mut self) {
        let _ = SIDE_INDEX_PTR.try_with(|p| p.set(ptr::null_mut()));
        let any_index = self.slots.iter().any(|s| s.index.is_some());
        if any_index {
            run_in_array_persistent(|| {
                for slot in &mut self.slots {
                    slot.index = None;
                }
            });
        }
    }
}

thread_local! {
    /// Raw pointer to this thread's `SideIndexCache`, null before first use or
    /// after thread teardown. Because this thread-local has no destructor,
    /// reading it on the hot path is a single TLS load with no init check.
    static SIDE_INDEX_PTR: Cell<*mut SideIndexCache> = const { Cell::new(ptr::null_mut()) };
    static SIDE_INDEX_STORE: UnsafeCell<SideIndexCache> = const {
        UnsafeCell::new(SideIndexCache::new())
    };
}

#[cold]
#[inline(never)]
fn init_side_index_cache() -> *mut SideIndexCache {
    SIDE_INDEX_STORE
        .try_with(|c| {
            let p = c.get();
            SIDE_INDEX_PTR.with(|slot| slot.set(p));
            p
        })
        .unwrap_or(ptr::null_mut())
}

/// Cold miss/promotion handler for [`ZArray::with_side_index`]:
/// - Drops stale entries from an older epoch inside `run_in_array_persistent`.
/// - On 1st lookup: records `candidate_key` and returns `None` (caller runs
///   the fast linear / SSE2 scan).
/// - On 2nd lookup: builds [`SideIndex`] inside `run_in_array_persistent`,
///   installs it (dropping any evicted index persistently), and returns it.
#[cold]
#[inline(never)]
fn side_index_miss_cold<'a>(
    slot: &'a mut SideIndexSlot,
    key: SideIndexKey,
    t: &HashTable,
) -> Option<&'a SideIndex> {
    if slot.index.is_some() && slot.key.epoch != key.epoch {
        let stale = slot.index.take();
        slot.key = SideIndexKey::EMPTY;
        run_in_array_persistent(|| drop(stale));
    }
    if slot.candidate_key == key {
        let mut built: Option<Box<SideIndex>> = None;
        let evicted = slot.index.take();
        run_in_array_persistent(|| {
            drop(evicted);
            built = SideIndex::build(t).map(Box::new);
        });
        slot.candidate_key = SideIndexKey::EMPTY;
        if let Some(idx) = built {
            slot.key = key;
            slot.index = Some(idx);
            return slot.index.as_deref();
        }
        slot.key = SideIndexKey::EMPTY;
        return None;
    }
    slot.candidate_key = key;
    None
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
    /// Whether what others still hold becomes a possible root
    /// (`gc_check_possible_root`). What can't become one, because it is one
    /// already or no cycle goes through it, is then told apart in the
    /// destroy loop, without a call of a hook.
    const NOTES_ROOTS: bool = false;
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

/// [`ElementRelease`] of `zend_array_destroy`, which every last handle of an
/// array comes to ([`free_array`]): `i_zval_ptr_dtor` of each element, so what
/// others still hold becomes a possible root.
///
/// It runs wherever an array is dropped, also while the code that drops it has
/// something borrowed, and when a request or a thread ends. That is safe
/// because noting a root writes the root buffer and the mark of what is noted,
/// and nothing else: no value is dropped by it and no PHP code runs. A
/// collection that becomes due waits for the executor's next safe point. With
/// recording off (a request's end, a fatal error), and once a thread's buffers
/// are gone, it does nothing.
#[derive(Debug)]
pub struct EngineRelease;

impl ElementRelease for EngineRelease {
    const NOTES_ROOTS: bool = true;

    #[inline(always)]
    #[allow(clippy::inline_always)] // the body of the destroy loop
    fn release_object(o: crate::Obj) {
        drop(o);
    }
    #[inline(always)]
    #[allow(clippy::inline_always)] // the body of the destroy loop
    fn release_shared_object(o: &crate::Obj) {
        o.note_possible_root();
    }
    #[inline(always)]
    #[allow(clippy::inline_always)] // the body of the destroy loop
    fn release_reference(r: crate::PhpRef) {
        drop(r);
    }
}

/// [`ElementRelease`] without a root noted, for a copy of a table that
/// php-src does not make ([`Lent`](crate::Lent)): whatever is in it is held
/// by the original too.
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
    #[inline(always)]
    #[allow(clippy::inline_always)] // the body of the destroy loop
    fn release_shared_reference(_r: &crate::PhpRef) {}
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
/// `IS_UNDEF`) of a table being destroyed, in place: one test of the type
/// flags, and for a counted value its `GC_DELREF`. The last handle goes to
/// [`release_slot_last`]; one of an array, object or reference that others
/// hold to the hook `H`, unless it can't become a possible root.
///
/// # Safety
///
/// `slot` is an initialised element slot, not used again.
#[inline(always)]
#[allow(clippy::inline_always)] // the body of the destroy loops
#[allow(clippy::cast_ptr_alignment)] // counted blocks and values are 8-aligned
unsafe fn release_slot<H: ElementRelease>(slot: *mut u8) {
    // SAFETY: the caller's. Every refcounted handle's heap block starts with
    // its 32-bit refcount at offset 0.
    unsafe {
        let info = type_info(slot);
        if info & COUNTED_INFO != 0 {
            let rc = slot.cast::<*mut u32>().read();
            let n = (*rc).wrapping_sub(1);
            *rc = n;
            let t = type_of(info);
            if n == 0 {
                release_slot_last::<H>(slot, rc, info);
            } else if t == ty::ARRAY {
                H::on_array_visit();
                if H::NOTES_ROOTS && unexpected(*rc.add(1) & !WATCHED == 0) {
                    release_slot_shared_array(NonNull::new_unchecked(rc.cast()));
                }
            } else if t > ty::ARRAY && !(H::NOTES_ROOTS && no_new_root(rc, t)) {
                release_slot_shared_other::<H>(slot);
            }
        }
    }
}

// A string is told from what can become a possible root by one compare.
const _: () = assert!(ty::STRING < ty::ARRAY && ty::ARRAY < ty::OBJECT);
const _: () = assert!(ty::ARRAY < ty::REFERENCE && ty::ARRAY < ty::RESOURCE);

/// Whether the shared object, reference or resource (`t`) with the block
/// `rc` can't become a possible root by a handle that goes: a resource; an
/// object or, looked at through a reference, an object or array that is one
/// already or never one; a reference to anything else.
///
/// # Safety
///
/// `rc` is the block of a live value of the type `t`.
#[inline(always)]
#[allow(clippy::inline_always)] // a few instructions of the destroy loops
#[allow(clippy::cast_ptr_alignment)] // a block's address, 8-aligned
unsafe fn no_new_root(rc: *mut u32, t: u8) -> bool {
    // SAFETY: a handle is its block's address; the caller's block is alive,
    // and the handle made here is only looked through.
    unsafe {
        let handle = &raw const rc;
        if t == ty::OBJECT {
            !(*handle.cast::<crate::Obj>()).may_leak()
        } else if t == ty::REFERENCE {
            !(*handle.cast::<crate::PhpRef>()).may_leak()
        } else {
            true
        }
    }
}

/// `rc_dtor_func` of an element whose last handle went: a string's or an
/// array's block is freed, the rest goes to [`release_slot_last_other`].
///
/// # Safety
///
/// `slot` holds a counted value with the block `rc` and the type word
/// `info`; its count has just become 0.
#[inline(never)]
#[allow(clippy::cast_ptr_alignment)] // a block's address, 8-aligned
unsafe fn release_slot_last<H: ElementRelease>(slot: *mut u8, rc: *mut u32, info: u32) {
    // SAFETY: the caller's.
    unsafe {
        let t = type_of(info);
        if t == ty::STRING {
            crate::string::free_block(rc.cast());
        } else if t == ty::ARRAY {
            H::on_array_visit();
            free_array_with::<H>(NonNull::new_unchecked(rc.cast::<ArrBox>()));
        } else {
            release_slot_last_other::<H>(slot, rc);
        }
    }
}

/// Out-of-line `gc_possible_root` for an unbuffered shared array element.
#[cold]
#[inline(never)]
unsafe fn release_slot_shared_array(ptr: NonNull<ArrBox>) {
    crate::ref_roots::array_released(&std::mem::ManuallyDrop::new(ZArray(ptr)));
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
            if unexpected(r.may_leak()) {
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

/// Releases the keys of the `n` buckets at `data`, whose values are all
/// uncounted ([`UNCOUNTED_VALS`]).
///
/// # Safety
/// `data` holds `n` initialised buckets, not used again.
#[inline(never)]
unsafe fn release_keys(data: *mut u8, n: usize) {
    for i in 0..n {
        // SAFETY: the caller's.
        unsafe { release_key(data.add(i * 32)) };
    }
}

/// The number of elements up to which their blocks are not asked for ahead
/// of their release: they fit in the second-level cache, and the processor
/// has as many loads from there under way by itself.
const FAR: usize = 4096;

/// Releases the elements from `at` to `end`, `STEP` bytes each (a list's
/// or a hash's), and with `KEYS` their string keys: [`GROUP`] of them at a
/// time, passed by with one test when none holds a counted block.
///
/// In a table of more than [`FAR`] elements, a group that holds some asks for
/// the blocks of its later elements before it releases the first: a release
/// reads the block's count, and most blocks left the caches since they were
/// written.
///
/// # Safety
/// The elements of a table being destroyed: initialised, not used again.
#[inline(always)]
#[allow(clippy::inline_always)] // the loops of `free_array_with`
#[allow(clippy::cast_ptr_alignment)] // counted blocks and values are 8-aligned
unsafe fn release_slots<H: ElementRelease, const STEP: usize, const KEYS: bool>(
    mut at: *mut u8,
    end: *mut u8,
) {
    // SAFETY: the caller's; each element is released once. (An element's
    // first word is an address or a number: asking for a line that isn't
    // there does nothing.)
    unsafe {
        let far = (end as usize) - (at as usize) > FAR * STEP;
        while (end as usize) - (at as usize) >= GROUP * STEP {
            let slot = |i: usize| at.add(i * STEP);
            if any_counted::<STEP>(at) {
                if far {
                    crate::hint::prefetch(slot(1).cast::<*const u8>().read());
                    crate::hint::prefetch(slot(2).cast::<*const u8>().read());
                    crate::hint::prefetch(slot(3).cast::<*const u8>().read());
                }
                release_slot::<H>(at);
                release_slot::<H>(slot(1));
                release_slot::<H>(slot(2));
                release_slot::<H>(slot(3));
            }
            if KEYS {
                release_key(at);
                release_key(slot(1));
                release_key(slot(2));
                release_key(slot(3));
            }
            at = at.add(GROUP * STEP);
        }
        while at != end {
            release_slot::<H>(at);
            if KEYS {
                release_key(at);
            }
            at = at.add(STEP);
        }
    }
}

/// `zend_string_release` of the key of the bucket at `at`, if it has one
/// that is counted.
///
/// # Safety
/// An initialised bucket of a table being destroyed, its key not used again.
#[inline(always)]
#[allow(clippy::inline_always)] // a few instructions of the destroy loop
#[allow(clippy::cast_ptr_alignment)] // a bucket is 8-aligned
#[allow(clippy::verbose_bit_mask)] // the two low bits: a string without a count
unsafe fn release_key(at: *mut u8) {
    // SAFETY: a counted string's block starts with its count.
    unsafe {
        let word = *b_key(at.cast());
        if word & 3 == 0 && word != 0 {
            let rc = word as *mut u32;
            let n = (*rc).wrapping_sub(1);
            *rc = n;
            if unexpected(n == 0) {
                crate::string::free_block(rc.cast());
            }
        }
    }
}

/// `zend_array_destroy` of the block `p`, whose last handle is gone: out
/// of the root buffer only if it is in it (`GC_REMOVE_FROM_BUFFER`; no
/// root bookkeeping otherwise), the elements released in place by
/// [`release_slot`] with the hook `H` inlined ([`release_slots`], a loop
/// each for a list, a hash whose keys need no release and any other), the
/// data block freed, then the `ArrBox` (`FREE_HASHTABLE`). A table of
/// uncounted values ([`UNCOUNTED_VALS`]) has no elements to release: nothing
/// that C does for one can be seen, as `i_zval_ptr_dtor` does nothing for an
/// uncounted value (no destructor runs, no root is noted), and its keys go in
/// [`release_keys`]. Both release paths
/// come here: `Drop` ([`free_array`]) with [`EngineRelease`], and
/// [`ZArray::release_last_with`] with the hook it is given.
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
        #[cfg(debug_assertions)]
        {
            t.assert_chains();
            t.assert_uncounted();
        }
        let cap = t.cap;
        // `HASH_FLAG_UNINITIALIZED`: no data block, so nothing stored.
        if cap != 0 {
            let data = t.data.as_ptr();
            // `HT_GET_DATA_ADDR` and `HT_SIZE`: with them known before the
            // elements go, one `efree` serves lists and hashes.
            let (block, layout) = if t.flags & PACKED != 0 {
                (data.sub(8), packed_layout(cap))
            } else if unexpected(t.flags & KEYED != 0) {
                let real_cap = t.keyed_real_cap();
                (data.sub(8 + real_cap as usize * 4), keyed_layout(real_cap))
            } else {
                let real_cap = t.mask.wrapping_neg();
                (data.sub(real_cap as usize * 4), hash_layout(real_cap))
            };
            if t.count != 0 {
                let used = t.used as usize;
                if t.flags & UNCOUNTED_VALS != 0 {
                    // No value to look at. `HT_HAS_STATIC_KEYS_ONLY` of a
                    // hash: no key either.
                    if t.flags & (PACKED | STATIC_KEYS) == 0 {
                        release_keys(data, used);
                    }
                } else if t.flags & PACKED != 0 {
                    // `arPacked` (zvals only).
                    release_slots::<H, 16, false>(data, data.add(used * 16));
                } else if t.flags & STATIC_KEYS != 0 {
                    // `HT_HAS_STATIC_KEYS_ONLY`: no key is released.
                    release_slots::<H, 32, false>(data, data.add(used * 32));
                } else {
                    release_slots::<H, 32, true>(data, data.add(used * 32));
                }
            }
            alloc::dealloc(block, layout);
        }
        // `zend_hash_iterators_remove`, after the walk as in C.
        if unexpected(t.flags & ITER_MASK != 0) {
            iterators_remove(t.ident());
        }
        // `FREE_HASHTABLE`: the table's contents are released above.
        alloc::dealloc(b.cast::<u8>(), Layout::new::<ArrBox>());
    }
}

/// How many counted blocks are asked for ahead of their release.
const AHEAD: usize = 16;

/// How many arrays found after it an array's elements wait for.
const ARRAYS_AHEAD: usize = 8;

/// Releases values, but in no particular order and without noting a possible
/// root: for what a request leaves behind when nothing can
/// watch any more (its destructors have run, its output is gone). php-src
/// does not release that at all, it empties the heap (`zend_mm_shutdown`).
///
/// Dropping an array of arrays goes from block to block, each found through
/// the one before, and most of them left the caches long ago: the thread
/// waits for one line after the other. Here a counted block is asked for
/// ([`prefetch`](crate::hint::prefetch)) when its handle is found and
/// looked at [`AHEAD`] handles later, an array's elements likewise after
/// [`ARRAYS_AHEAD`] other arrays, so that many lines are under way at a time.
///
/// What was pushed is released by [`finish`](Self::finish) at the latest.
#[derive(Debug)]
pub struct DeepRelease {
    /// Handles taken over: the block's address (null: none) and the type
    /// word of the value that held it.
    ring: [(*mut u32, u32); AHEAD],
    at: usize,
    /// The last arrays whose last handle went (null: none), their elements
    /// just asked for.
    asked: [*mut ArrBox; ARRAYS_AHEAD],
    asked_at: usize,
    /// The arrays found before them, whose elements are to be released now.
    arrays: Vec<*mut ArrBox>,
}

impl Default for DeepRelease {
    fn default() -> Self {
        Self::new()
    }
}

impl DeepRelease {
    #[must_use]
    pub fn new() -> Self {
        DeepRelease {
            ring: [(ptr::null_mut(), 0); AHEAD],
            at: 0,
            asked: [ptr::null_mut(); ARRAYS_AHEAD],
            asked_at: 0,
            arrays: Vec::new(),
        }
    }

    /// Takes over a value.
    #[inline]
    pub fn push(&mut self, v: Value) {
        self.take(v);
        self.free_arrays();
    }

    /// [`push`](Self::push) without going on to the arrays found (inside a
    /// release).
    #[inline]
    #[allow(clippy::cast_ptr_alignment)] // counted blocks and values are 8-aligned
    fn take(&mut self, v: Value) {
        if v.is_refcounted() {
            let v = std::mem::ManuallyDrop::new(v);
            let p = ptr::from_ref(&*v).cast::<u8>();
            // SAFETY: a counted value's first word is its block's address,
            // its type word lies at `TYPE_OFFSET`; the handle is moved.
            unsafe {
                self.counted(
                    p.cast::<*mut u32>().read(),
                    p.add(crate::value::TYPE_OFFSET).cast::<u32>().read(),
                );
            }
        }
    }

    /// Takes over a table's elements and frees its data.
    pub fn push_table(&mut self, t: HashTable) {
        let t = std::mem::ManuallyDrop::new(t);
        // SAFETY: the table is not dropped again.
        unsafe { self.elements(&t) };
        self.free_arrays();
    }

    /// Empties mixed-mode `t` in place (pushing its counted elements and keys
    /// into this release batch), preserving its allocated data block when
    /// `t.cap <= max_cap`. Falls back to replacing `t` with a fresh 64-slot
    /// mixed table when `t` is packed, keyed, uninitialized, or oversized.
    #[allow(clippy::cast_ptr_alignment, clippy::verbose_bit_mask)]
    pub fn clear_mixed_table(&mut self, t: &mut HashTable, max_cap: u32) {
        if t.cap == 0 || t.flags & (PACKED | KEYED) != 0 || t.cap > max_cap {
            let old = std::mem::replace(t, HashTable::with_capacity_mixed(64));
            self.push_table(old);
            return;
        }
        #[cfg(debug_assertions)]
        {
            t.assert_chains();
            t.assert_uncounted();
        }
        if unexpected(t.flags & ITER_MASK != 0) {
            iterators_remove(t.ident());
        }
        if t.used != 0 {
            // SAFETY: `t` is a live initialized plain mixed table whose
            // buckets `0..t.used` are initialized; every counted handle is
            // moved into `self` once and `t.used` is reset to 0 right after.
            unsafe {
                let keys = t.flags & STATIC_KEYS == 0;
                if t.count != 0 && (keys || t.flags & UNCOUNTED_VALS == 0) {
                    let data = t.data.as_ptr();
                    for i in 0..t.used as usize {
                        let at = data.add(i * 32);
                        if *at.add(crate::value::TYPE_FLAGS_OFFSET) != 0 {
                            self.counted(
                                at.cast::<*mut u32>().read(),
                                at.add(crate::value::TYPE_OFFSET).cast::<u32>().read(),
                            );
                        }
                        if keys {
                            let kw = *b_key(at.cast());
                            if kw != 0 && kw & 3 == 0 {
                                self.counted(kw as *mut u32, u32::from(ty::STRING));
                            }
                        }
                    }
                }
                t.clear_hash_heads();
            }
        }
        t.used = 0;
        t.count = 0;
        t.pos = 0;
        t.next_free = i64::MIN;
        t.flags = STATIC_KEYS;
        self.free_arrays();
    }

    /// Releases everything pushed.
    pub fn finish(&mut self) {
        loop {
            self.free_arrays();
            // The handle taken over first, else the array found first; what
            // they held comes after them.
            if let Some((block, info)) = (0..AHEAD)
                .map(|_| self.next_in_ring((ptr::null_mut(), 0)))
                .find(|(block, _)| !block.is_null())
            {
                // SAFETY: a handle taken over, released once.
                unsafe { self.release(block, info) };
            } else if !(0..ARRAYS_AHEAD).any(|_| self.found(ptr::null_mut())) {
                return;
            }
        }
    }

    /// Releases the elements of the arrays found, but for the last few.
    #[inline]
    fn free_arrays(&mut self) {
        if !self.arrays.is_empty() {
            self.free_found();
        }
    }

    /// All of it in one loop: a call for each array and one for each handle
    /// cost more than what they did.
    #[inline(never)]
    fn free_found(&mut self) {
        while let Some(b) = self.arrays.pop() {
            // SAFETY: the array's last handle went; it was found once.
            unsafe { self.free_array(b) };
        }
    }

    /// Puts the array `b` (null: none) among the last found, in place of the
    /// one found [`ARRAYS_AHEAD`] ago; whether there was one, which is next
    /// then.
    #[inline]
    fn found(&mut self, b: *mut ArrBox) -> bool {
        let old = std::mem::replace(&mut self.asked[self.asked_at % ARRAYS_AHEAD], b);
        self.asked_at = self.asked_at.wrapping_add(1);
        if old.is_null() {
            return false;
        }
        self.arrays.push(old);
        true
    }

    /// [`free_array_with`], the elements taken over.
    ///
    /// # Safety
    ///
    /// The last handle of the array at `b` is gone.
    #[inline(always)]
    #[allow(clippy::inline_always)] // the body of one loop
    unsafe fn free_array(&mut self, b: *mut ArrBox) {
        // SAFETY: the caller's.
        unsafe {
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
            self.elements(&(*b).table);
            alloc::dealloc(b.cast::<u8>(), Layout::new::<ArrBox>());
        }
    }

    /// Puts `new` in the ring for the handle taken over [`AHEAD`] ago.
    #[inline(always)]
    #[allow(clippy::inline_always)] // in the walk over the elements
    fn next_in_ring(&mut self, new: (*mut u32, u32)) -> (*mut u32, u32) {
        let old = std::mem::replace(&mut self.ring[self.at % AHEAD], new);
        self.at = self.at.wrapping_add(1);
        old
    }

    /// Takes over the handle of `block` (a value with the type word `info`)
    /// and releases the one taken over [`AHEAD`] handles ago.
    ///
    /// # Safety
    ///
    /// `block` is a live counted block; the caller's handle is not used
    /// again.
    #[inline(always)]
    #[allow(clippy::inline_always)] // in the walk over the elements
    unsafe fn counted(&mut self, block: *mut u32, info: u32) {
        crate::hint::prefetch(block);
        let old = self.next_in_ring((block, info));
        if !old.0.is_null() {
            // SAFETY: a handle taken over, released once.
            unsafe { self.release(old.0, old.1) };
        }
    }

    /// Releases one handle.
    ///
    /// # Safety
    ///
    /// As [`counted`](Self::counted).
    #[inline(always)]
    #[allow(clippy::inline_always)] // in the walk over the elements
    unsafe fn release(&mut self, block: *mut u32, info: u32) {
        let t = info.to_le_bytes()[0];
        // SAFETY: a counted block starts with its count; the type word says
        // what it is.
        unsafe {
            if t == ty::STRING || t == ty::ARRAY {
                let n = (*block).wrapping_sub(1);
                *block = n;
                if n == 0 {
                    if t == ty::STRING {
                        crate::string::free_block_here(block.cast());
                    } else {
                        self.last_of_array(block.cast());
                    }
                }
            } else {
                self.release_other(block, info);
            }
        }
    }

    /// The last handle of the array at `b` went: its elements are next.
    ///
    /// # Safety
    ///
    /// `b` is not used again but by [`free_array`](Self::free_array).
    #[inline(never)]
    unsafe fn last_of_array(&mut self, b: *mut ArrBox) {
        // SAFETY: the block is there until its elements are released.
        unsafe { (*b).table.ask_for_elements() };
        self.found(b);
    }

    /// [`release`](Self::release) of what is neither a string nor an array.
    ///
    /// # Safety
    ///
    /// As [`counted`](Self::counted).
    #[inline(never)]
    #[allow(clippy::cast_ptr_alignment)] // counted blocks and values are 8-aligned
    unsafe fn release_other(&mut self, block: *mut u32, info: u32) {
        // SAFETY: a counted block starts with its count; the type word says
        // what it is.
        unsafe {
            if info.to_le_bytes()[0] == ty::REFERENCE {
                if let Some(v) = crate::reference::into_inner(block) {
                    self.take(v);
                    return;
                }
            }
            // Anything else as dropping the value does it.
            let mut value = [block.expose_provenance() as u64, u64::from(info)];
            crate::value::drop_raw(value.as_mut_ptr().cast());
        }
    }

    /// Takes over the elements and keys of `t` and frees its data
    /// ([`free_array_with`]).
    ///
    /// # Safety
    ///
    /// The table's last holder is gone: it is not read again.
    #[inline(always)]
    #[allow(clippy::inline_always)] // the body of one loop
    #[allow(clippy::cast_ptr_alignment, clippy::verbose_bit_mask)] // counted blocks and values are 8-aligned
    unsafe fn elements(&mut self, t: &HashTable) {
        #[cfg(debug_assertions)]
        {
            t.assert_chains();
            t.assert_uncounted();
        }
        if unexpected(t.flags & ITER_MASK != 0) {
            iterators_remove(t.ident());
        }
        let cap = t.cap;
        if cap == 0 {
            return;
        }
        // SAFETY: the caller's; every element below `used` is initialised
        // and its handles are taken over once, and the data block has the
        // layout of its kind and size.
        unsafe {
            let data = t.data.as_ptr();
            let (block, layout, step) = if t.flags & PACKED != 0 {
                (data.sub(8), packed_layout(cap), 16)
            } else if unexpected(t.flags & KEYED != 0) {
                let real_cap = t.keyed_real_cap();
                (
                    data.sub(8 + real_cap as usize * 4),
                    keyed_layout(real_cap),
                    32,
                )
            } else {
                let real_cap = t.mask.wrapping_neg();
                (data.sub(real_cap as usize * 4), hash_layout(real_cap), 32)
            };
            let keys = t.flags & (PACKED | STATIC_KEYS) == 0;
            if t.count != 0 && (keys || t.flags & UNCOUNTED_VALS == 0) {
                for i in 0..t.used as usize {
                    let at = data.add(i * step);
                    if *at.add(crate::value::TYPE_FLAGS_OFFSET) != 0 {
                        self.counted(
                            at.cast::<*mut u32>().read(),
                            at.add(crate::value::TYPE_OFFSET).cast::<u32>().read(),
                        );
                    }
                    if keys {
                        let kw = *b_key(at.cast());
                        if kw != 0 && kw & 3 == 0 {
                            self.counted(kw as *mut u32, u32::from(ty::STRING));
                        }
                    }
                }
            }
            alloc::dealloc(block, layout);
        }
    }
}

impl HashTable {
    /// Asks for the lines the release of the table's data is about to touch:
    /// where its block starts (the freed block's link goes there) and the
    /// elements, of which the processor finds the later ones itself.
    #[inline]
    fn ask_for_elements(&self) {
        let data = self.data.as_ptr();
        let (start, step) = if self.flags & PACKED != 0 {
            (8, 16)
        } else if unexpected(self.flags & KEYED != 0) {
            // SAFETY: `KEYED` is set, so the table owns a `keyed_alloc` block.
            (8 + unsafe { self.keyed_real_cap() } as usize * 4, 32)
        } else {
            (self.mask.wrapping_neg() as usize * 4, 32)
        };
        crate::hint::prefetch(data.wrapping_sub(start));
        for line in (0..(self.used as usize * step).min(256)).step_by(64) {
            crate::hint::prefetch(data.wrapping_add(line));
        }
    }
}

impl Drop for DeepRelease {
    fn drop(&mut self) {
        self.finish();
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
/// `i_zval_ptr_dtor` does ([`EngineRelease`]). Inline: the call is the
/// one to the out-of-line destroy itself.
#[inline(always)]
#[allow(clippy::inline_always)] // a direct call to the destroy
fn free_array(p: NonNull<ArrBox>) {
    free_array_with::<EngineRelease>(p);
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

    /// A value's address gives its key in packed and hashed tables; a hole, a
    /// key, the end of the table and another table's value give none.
    #[test]
    fn key_of_value_names_the_element_at_an_address() {
        let mut list = HashTable::new();
        let mut hash = HashTable::new();
        for i in 0..9 {
            assert!(list.push(Value::Int(i)).is_ok());
            hash.insert(ZStr::new(format!("k{i}").as_bytes()), Value::Int(i));
        }
        hash.insert(7, Value::Null);
        list.remove(&ArrayKey::Int(4));
        // Keys of one chain, until the table hashes them with a secret.
        let mut keyed = HashTable::new();
        for i in 0..5000 {
            keyed.insert(i << 24, Value::Int(i));
        }
        assert!(keyed.flags & KEYED != 0);
        keyed.remove(&ArrayKey::Int(9 << 24));
        assert!(HashTable::new().key_of_value(ptr::null()).is_none());
        for (t, other) in [(&list, &hash), (&hash, &keyed), (&keyed, &list)] {
            for (key, value) in t {
                assert_eq!(t.key_of_value(value).as_ref(), Some(key));
                assert!(other.key_of_value(value).is_none());
                // SAFETY: inside the element, or its end; never read.
                let inside = unsafe { ptr::from_ref(value).cast::<u8>().add(8) };
                assert!(t.key_of_value(inside.cast()).is_none());
            }
        }
        let first = ptr::from_ref(list.get(&ArrayKey::Int(0)).expect("the first"));
        assert!(list.key_of_value(first.wrapping_add(4)).is_none());
        assert!(list.key_of_value(first.wrapping_add(9)).is_none());
        assert!(list.key_of_value(first.wrapping_sub(1)).is_none());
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
            let (mut v, mut v2) = (Value::Int(n), Value::Int(n));
            let a = quick.insert_sym_if_not_ref(&s, true, &mut v);
            let b = full.insert_sym_if_not_ref_slow(&s2, true, &mut v2);
            // (What was there comes back, or the value itself.)
            assert_eq!((a, format!("{v:?}")), (b, format!("{v2:?}")), "{k}");
            assert_eq!(a, *k != *"ref", "{k}");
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
    /// arrays, objects and references to one of the two reach `release`, in
    /// order; strings are released in place, and so are references to
    /// anything else; a shared handle is not released early.
    #[test]
    fn release_last_with_hands_counted_containers_in_order() {
        let s = ZStr::from(String::from("a string that needs a block"));
        assert!(s.is_counted());
        let inner = ZArray::from_values([Value::Int(2)]);
        let r = crate::PhpRef::new(Value::Array(ZArray::from_values([Value::Int(3)])));
        let plain = crate::PhpRef::new(Value::Int(3));
        let a = ZArray::from_values([
            Value::Int(1),
            Value::Reference(plain.clone()),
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
        assert_eq!((r.refcount(), plain.refcount()), (1, 1));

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
        /// The objects noted as possible roots ([`LastNoted`]'s).
        static ROOTS: std::cell::RefCell<Vec<u32>> = const { std::cell::RefCell::new(Vec::new()) };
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
            if r.may_leak() {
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
        unsafe fn possible_root(o: &crate::Obj) {
            ROOTS.with(|s| s.borrow_mut().push(o.handle()));
        }
    }

    /// An object that says itself that it is a possible root.
    struct Marked {
        _other: u64,
        mark: Cell<u32>,
    }

    const MARK: u32 = 1 << 31;

    impl crate::ObjFamily for Marked {
        const ROOTED: (usize, u32) = (std::mem::offset_of!(Marked, mark), MARK);
    }

    impl crate::PhpObject for Marked {
        fn handle(&self) -> u32 {
            8
        }
        fn class_name(&self) -> ZStr {
            ZStr::from("Marked")
        }
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
        unsafe fn possible_root(o: &crate::Obj) {
            ROOTS.with(|s| s.borrow_mut().push(o.handle()));
        }
    }

    /// An object that is a possible root already isn't offered again, and
    /// only the bits it names say so.
    #[test]
    fn a_marked_object_is_not_offered_again() {
        let roots = || ROOTS.with(|s| std::mem::take(&mut *s.borrow_mut()));
        let marked = Marked {
            _other: u64::MAX,
            mark: Cell::new(!MARK),
        };
        // SAFETY: a type is its own header.
        let o = unsafe { crate::Obj::new_in_family::<Marked, Marked>(marked) };
        let held = || ZArray::from_values([Value::Object(o.clone())]);
        drop(held());
        assert_eq!(roots(), [8]);
        o.downcast_ref::<Marked>().unwrap().mark.set(MARK);
        drop(held());
        assert_eq!(roots(), [0_u32; 0]);
        o.downcast_ref::<Marked>().unwrap().mark.set(0);
        drop(held());
        assert_eq!(roots(), [8]);
        assert_eq!(o.refcount(), 1);
    }

    /// What an array or a reference held and others hold too is offered to
    /// its type's collector when the last handle is dropped, in the order of
    /// the elements, nested ones in turn; what only it held is not, nor
    /// anything while other handles stay or by a `Lent` handle. An object
    /// without a collector (`PhpObject::possible_root` is empty) is let go.
    #[test]
    fn a_last_handle_offers_what_stays_held() {
        let roots = || ROOTS.with(|s| std::mem::take(&mut *s.borrow_mut()));
        let held: Vec<_> = (1..=3).map(|n| crate::Obj::new(LastNoted(n))).collect();
        let shared = |i: usize| Value::Object(held[i].clone());
        let nested = || {
            ZArray::from_values([
                shared(0),
                Value::Array(ZArray::from_values([
                    Value::Object(crate::Obj::new(LastNoted(9))),
                    Value::Reference(crate::PhpRef::new(shared(1))),
                ])),
                Value::Object(crate::Obj::dummy("X")),
                shared(2),
            ])
        };
        let dummy = crate::Obj::dummy("X");
        drop(ZArray::from_values([Value::Object(dummy.clone())]));
        let a = nested();
        let b = a.clone();
        drop(a);
        assert_eq!(roots(), [0_u32; 0]);
        drop(b);
        assert_eq!(roots(), [1, 2, 3]);
        drop(crate::PhpRef::new(Value::Array(nested())));
        assert_eq!(roots(), [1, 2, 3]);
        // A copy the original outlives: nothing is said of what is in both.
        let a = nested();
        drop(crate::Lent::new(ZArray::from_table((*a).clone())));
        assert_eq!(roots(), [0_u32; 0]);
        drop(a);
        assert_eq!(roots(), [1, 2, 3]);
        assert!(held.iter().all(|o| o.refcount() == 1));
        take_last();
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

    /// [`DeepRelease`] releases what dropping does: nested arrays, strings
    /// as values and as keys, sole and shared references, objects, a list
    /// longer than its ring; what is held elsewhere keeps its count.
    #[test]
    fn deep_release_releases_what_dropping_does() {
        let s = ZStr::from(String::from("a string that needs a block"));
        let shared = ZArray::from_values([Value::Str(s.clone())]);
        let held = crate::PhpRef::new(Value::Str(s.clone()));
        let make = || {
            let mut inner = HashTable::new();
            inner.insert(ArrayKey::Str(s.clone()), Value::Str(s.clone()));
            inner.insert(ArrayKey::Int(7), Value::Array(shared.clone()));
            inner.insert(ArrayKey::Int(8), Value::Reference(held.clone()));
            let sole =
                crate::PhpRef::new(Value::Array(ZArray::from_values([Value::Str(s.clone())])));
            inner.insert(ArrayKey::Int(9), Value::Reference(sole));
            let mut list = vec![Value::Array(ZArray::from(inner)), Value::Int(3)];
            list.extend(
                (0..100).map(|_| Value::Array(ZArray::from_values([Value::Str(s.clone())]))),
            );
            ZArray::from_values(list)
        };
        let before = (s.refcount(), shared.refcount(), held.refcount());
        for _ in 0..3 {
            let (a, b) = (make(), make());
            assert!(s.refcount() > before.0 + 200);
            let mut deep = DeepRelease::new();
            deep.push(Value::Array(a.clone()));
            deep.push(Value::Int(1));
            deep.finish();
            assert_eq!(a.refcount(), 1);
            assert_eq!(a.len(), 102);
            deep.push(Value::Array(a));
            let mut t = HashTable::new();
            t.insert(ArrayKey::Str(s.clone()), Value::Array(b));
            deep.push_table(t);
            drop(deep);
            assert_eq!((s.refcount(), shared.refcount(), held.refcount()), before);
        }
    }

    /// [`DeepRelease`] takes the array of a reference, which the collector
    /// buffered, out of its buffer, and goes on with what it holds; arrays
    /// nested deeper than the stack could follow are released too.
    #[test]
    fn deep_release_of_buffered_roots_and_deep_nesting() {
        use crate::ref_roots;
        ref_roots::set_recording(true);
        drop(ref_roots::take());
        let s = ZStr::from(String::from("a string that needs a block"));
        let list = || ZArray::from_values([Value::Str(s.clone())]);
        let r = crate::PhpRef::new(Value::Array(list()));
        drop(r.clone());
        let other = crate::PhpRef::new(Value::Array(list()));
        drop(other.clone());
        assert_eq!((ref_roots::len(), s.refcount()), (2, 3));
        let mut deep = DeepRelease::new();
        deep.push(Value::Reference(r));
        deep.finish();
        assert_eq!((ref_roots::len(), s.refcount()), (1, 2));
        drop(ref_roots::take());
        ref_roots::set_recording(false);
        drop(other);

        let mut nested = Value::Str(s.clone());
        for i in 0..200_000 {
            nested = Value::Array(ZArray::from_values([nested]));
            if i % 3 == 0 {
                nested = Value::Reference(crate::PhpRef::new(nested));
            }
        }
        deep.push(nested);
        deep.finish();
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

        // `gc_check_possible_root` looks at what a reference holds: a string
        // makes no root, an array may.
        let list = ZArray::from_values([Value::Int(1)]);
        let to_list = crate::PhpRef::new(Value::Array(list));
        let a = ZArray::from_values([shared.clone(), to_list.clone()].map(Value::Reference));
        take_seen();
        a.release_last_with::<Recording>();
        assert_eq!(take_seen(), vec![ty::REFERENCE]);
        assert_eq!((shared.refcount(), to_list.refcount()), (1, 1));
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

    /// A value written over a whole bucket is noticed when the table goes.
    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "hash chain")]
    fn a_lost_link_is_noticed() {
        let mut t = HashTable::new();
        for k in [16, 3, 11, 19] {
            t.insert(k, Value::Int(k));
        }
        // SAFETY: a live bucket, its value an int.
        unsafe { ptr::write(&raw mut (*t.find_int(11)).val, Value::Int(0)) };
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

    /// Strings of 24 bytes with one hash: a CRC is linear, so differences
    /// it does not see can be combined at will.
    fn same_hash_strings(n: usize) -> Vec<ZStr> {
        let crc = |d: &[u8; 24]| {
            d.iter().fold(0u32, |c, &b| {
                (0..8).fold(c ^ u32::from(b), |c, _| {
                    (c >> 1) ^ if c & 1 == 1 { 0x82f6_3b78 } else { 0 }
                })
            })
        };
        let xor = |a: &mut [u8; 24], b: &[u8; 24]| a.iter_mut().zip(b).for_each(|(a, b)| *a ^= b);
        let mut basis: Vec<(u32, [u8; 24])> = Vec::new();
        let mut unseen = Vec::new();
        for bit in 0..96 {
            let mut d = [0u8; 24];
            d[bit / 4] = 1 << (bit % 4);
            let mut c = crc(&d);
            for (bc, bd) in &basis {
                if c ^ bc < c {
                    c ^= bc;
                    xor(&mut d, bd);
                }
            }
            if c == 0 {
                unseen.push(d);
            } else {
                basis.push((c, d));
                basis.sort_by_key(|b| std::cmp::Reverse(b.0));
            }
        }
        (0..n)
            .map(|i| {
                let mut s = [b'@'; 24];
                for (j, d) in unseen.iter().enumerate().take(32) {
                    if i >> j & 1 == 1 {
                        xor(&mut s, d);
                    }
                }
                ZStr::new(&s)
            })
            .collect()
    }

    /// The longest chain of a table.
    fn longest_chain(t: &HashTable) -> u32 {
        let mut longest = 0;
        let real_cap = t.hash_cap();
        for h in 0..real_cap {
            // SAFETY: chain indices are below `used`.
            unsafe {
                let mut n = 0;
                let mut i = if t.flags & KEYED != 0 {
                    *t.keyed_head(h)
                } else {
                    *t.head(h)
                };
                while i != INVALID {
                    n += 1;
                    i = *b_next(t.bucket(i));
                }
                longest = longest.max(n);
            }
        }
        longest
    }

    #[test]
    fn colliding_int_and_string_keys_switch_to_keyed() {
        let strings = same_hash_strings(2000);
        assert!(strings.iter().all(|s| str_h(s) == str_h(&strings[0])));
        let mut t = HashTable::new();
        for (i, s) in (0_i64..).zip(&strings) {
            t.insert_int(i << 32, Value::Int(i));
            t.insert_str_raw(s.clone(), Value::Int(-i));
        }
        assert!(t.flags & KEYED != 0 && !t.is_packed());
        assert!(longest_chain(&t) < 20);
        for t in [&t, &t.clone()] {
            for (i, s) in (0_i64..).zip(&strings) {
                let (int, neg) = (Some(i), Some(-i));
                let is = |v: Option<&Value>, want| assert_eq!(v.and_then(Value::as_int), want);
                is(t.get_int(i << 32), int);
                is(t.lean_find(s, str_h(s)), neg);
                is(t.get_str(s.as_bytes()), neg);
                let twin = ZStr::new(s.as_bytes());
                is(t.lean_find(&twin, str_h(&twin)), neg);
                // `quick_find` and `get_str_fast` bail (`None`) on KEYED tables
                // so they stay zero-call leaf functions on normal tables.
                assert!(t.quick_find(&twin, str_h(&twin)).is_none());
                assert!(t.get_str_fast(&twin).is_none());
            }
            assert!(t.get_int(0).is_some()); // i == 0 inserted `0 << 32 == 0`
            assert!(t.get_int(5).is_none() && t.get_int(3000 << 32).is_none());
            assert!(t.get_str(b"@".as_slice()).is_none());
            assert!(t.get_str([b'@'; 25].as_slice()).is_none());
        }
        let order: Vec<i64> = t.iter().take(4).filter_map(|(_, v)| v.as_int()).collect();
        assert_eq!(order, [0, 0, 1, -1]);
    }

    #[test]
    fn keyed_preallocated_delete_to_empty_and_sort() {
        // Pre-allocated `with_capacity_mixed(4096)` must still trigger KEYED
        // via virtual-cap checkpoints before `used` reaches `4096`.
        let mut t = HashTable::with_capacity_mixed(4096);
        for i in 1..=500_i64 {
            t.insert_int(i << 32, Value::Int(i));
        }
        assert!(t.flags & KEYED != 0);
        assert!(longest_chain(&t) < 20);
        // Clone with holes, sort, and index_reset on a KEYED table.
        assert_eq!(t.remove_int(250 << 32).and_then(|v| v.as_int()), Some(250));
        let mut cloned = t.clone();
        assert!(cloned.flags & KEYED != 0);
        assert!(cloned.get_int(250 << 32).is_none());
        assert_eq!(
            cloned.get_int(500 << 32).and_then(|v| v.as_int()),
            Some(500)
        );
        assert!(cloned.sort_int_keys(true));
        assert_eq!(cloned.get_int(1 << 32).and_then(|v| v.as_int()), Some(1));
        assert_eq!(
            cloned.get_int(500 << 32).and_then(|v| v.as_int()),
            Some(500)
        );
        // Deleting every element from a KEYED table cleanly resets it to empty normal hash.
        for i in (1..=500_i64).rev() {
            let _ = t.remove_int(i << 32);
        }
        assert_eq!(t.len(), 0);
        assert_eq!(t.flags & KEYED, 0);
        assert!(t.is_initialized());
        t.insert_int(42, Value::Int(99));
        assert_eq!(t.get_int(42).and_then(Value::as_int), Some(99));
    }

    /// A literal (`UNCOUNTED_VALS`) whose keys collide is [`KEYED`] as well,
    /// and so is the copy a write to it makes.
    #[test]
    fn a_literal_of_colliding_keys_is_copied_whole() {
        let mut ints = HashTable::new();
        let mut strings = HashTable::new();
        for (i, s) in (0_i64..).zip(same_hash_strings(300)) {
            ints.insert_int(i << 32, Value::Int(i));
            strings.insert(ArrayKey::Str(s), Value::Int(i));
        }
        for t in [ints, strings] {
            assert!(t.flags & KEYED != 0);
            let built = ZArray::from_table(t);
            let literal = built.to_immutable_persistent().expect("a constant");
            assert!(literal.table().flags & UNCOUNTED_VALS != 0);
            // (Integers are uncounted; the string keys built here are counted.)
            for leaf in [&built, &literal] {
                let mut copy = leaf.table().clone();
                assert_eq!(&copy, leaf.table());
                assert_eq!(
                    copy.flags & (KEYED | UNCOUNTED_VALS),
                    KEYED | UNCOUNTED_VALS
                );
                let third = copy.key_at(2).expect("the third key");
                assert_eq!(copy.remove(&third).and_then(|v| v.as_int()), Some(2));
                copy.insert(ArrayKey::Int(1), Value::Int(1000));
                assert_eq!(copy.get(&third).and_then(Value::as_int), None);
                assert_eq!(leaf.table().get(&third).and_then(Value::as_int), Some(2));
                assert_eq!((copy.len(), leaf.table().len()), (300, 300));
            }
        }
    }

    /// What `array_splice()`, `array_unshift()` and `shuffle()` do: the
    /// elements move out, all of them or some, and the table is freed.
    #[test]
    fn elements_move_out_of_a_keyed_table() {
        let mut t = HashTable::new();
        for (i, s) in (0_i64..).zip(same_hash_strings(300)) {
            t.insert(ArrayKey::Str(s), Value::Int(i));
        }
        assert!(t.flags & KEYED != 0);
        assert_eq!(t.clone().into_iter().take(7).count(), 7);
        let mut moved = HashTable::new();
        for (key, value) in t.clone() {
            moved.insert(key, value);
        }
        assert_eq!(moved, t);
    }

    /// [`DeepRelease`] of tables whose `cap` isn't what their block has room
    /// for: one between two checkpoints, and [`KEYED`] ones; with holes too.
    #[test]
    fn deep_release_of_checkpointed_and_keyed_tables() {
        let s = ZStr::from(String::from("a string that needs a block"));
        let keys = same_hash_strings(300);
        let table = |key: &dyn Fn(i64) -> ArrayKey, holes: bool| {
            let mut t = HashTable::new();
            for i in 0..300 {
                t.insert(key(i), Value::Str(s.clone()));
            }
            for i in (0..300).filter(|i| holes && i % 3 == 1) {
                assert!(t.remove(&key(i)).is_some());
            }
            t
        };
        let mut deep = DeepRelease::new();
        for holes in [false, true] {
            let ordinary = table(&|i| ArrayKey::Int(i * 7 + 3), holes);
            assert!(ordinary.flags & KEYED == 0 && ordinary.cap < ordinary.table_size());
            let ints = table(&|i| ArrayKey::Int(i << 32), holes);
            let strings = table(&|i| ArrayKey::Str(keys[i as usize].clone()), holes);
            assert!(ints.flags & strings.flags & KEYED != 0);
            deep.push_table(ordinary);
            deep.push_table(ints.clone());
            deep.push(Value::Array(ZArray::from_table(ints)));
            deep.push(Value::Array(ZArray::from_table(strings.clone())));
            drop(strings);
            deep.finish();
            assert_eq!(s.refcount(), 1);
            assert!(keys.iter().all(|k| k.refcount() == 1));
        }
    }

    #[test]
    fn a_table_of_colliding_keys_behaves_as_any() {
        let strings = same_hash_strings(700);
        let key = |n: usize| match n % 3 {
            0 => ArrayKey::Int((n as i64) << 32),
            1 => ArrayKey::Int(n as i64),
            _ => ArrayKey::Str(strings[n / 3].clone()),
        };
        let mut t = HashTable::new();
        let mut model: Vec<(ArrayKey, i64)> = Vec::new();
        let mut rnd = 1u64;
        let mut keyed = 0;
        for step in 0..12_000_i64 {
            rnd = rnd.wrapping_mul(0x5851_f42d_4c95_7f2d).wrapping_add(11);
            let n = (rnd >> 40) as usize;
            let k = key(n % 2100);
            let at = model.iter().position(|(m, _)| *m == k);
            if (n >> 12) % 10 < if step / 3000 % 2 == 0 { 9 } else { 2 } {
                t.insert(k.clone(), Value::Int(step));
                match at {
                    Some(at) => model[at].1 = step,
                    None => model.push((k, step)),
                }
            } else {
                let old = t.remove(&k).and_then(|v| v.as_int());
                assert_eq!(old, at.map(|at| model.remove(at).1));
            }
            if step % 1000 == 999 {
                keyed += u32::from(t.flags & KEYED != 0);
                if step % 2000 == 1999 {
                    t = t.clone();
                }
                let now: Vec<(ArrayKey, i64)> = t
                    .iter()
                    .map(|(k, v)| (k.clone(), v.as_int().unwrap()))
                    .collect();
                assert!(now == model, "step {step}");
                assert_eq!(t.len(), model.len());
            }
        }
        assert!(keyed > 5);
    }

    #[test]
    fn ordinary_keys_keep_their_chains() {
        let mut t = HashTable::new();
        for i in 0..50_000_i64 {
            t.insert_int(i * 7 + 3, Value::Null);
            t.insert_str_raw(ZStr::from(format!("key {i}").as_str()), Value::Null);
        }
        assert_eq!(t.flags & KEYED, 0);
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

    /// `zend_hash_packed_to_hash` ends in `zend_hash_rehash`.
    #[test]
    fn list_with_holes_becomes_a_hash_without() {
        // A full block and one with room; the pointer on an element.
        for n in [8i64, 6] {
            let mut t = HashTable::new();
            for i in 0..n {
                t.push(Value::from(counted(&format!("v{i}")))).unwrap();
            }
            for i in [0, 2, 3] {
                t.remove(&ArrayKey::Int(i));
            }
            let p = t.position_of(&ArrayKey::Int(4)).unwrap();
            t.set_internal_pointer(p);
            assert!(t.is_packed() && !t.is_without_holes());
            t.insert(ArrayKey::Str(ZStr::from("k")), Value::Int(1));
            assert!(!t.is_packed() && t.is_without_holes());
            assert_eq!(t.current_key(), Some(&ArrayKey::Int(4)));
            assert_eq!(t.len() as i64, n - 2);
            for i in 0..n {
                let there = t.get(&ArrayKey::Int(i)).is_some();
                assert_eq!(there, ![0, 2, 3].contains(&i), "{i} of {n}");
            }
        }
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

    /// The loops look at four elements at a time: a counted one is seen at
    /// every place in a group and after the last whole one, whatever it is,
    /// by the copy and by the release, in a list and in a hash.
    #[test]
    #[allow(clippy::cast_possible_wrap)] // ten at most
    fn dup_and_destroy_reach_every_element() {
        let long = counted("a string that needs a block");
        let list = ZArray::from_values([Value::Str(long.clone())]);
        let shared = crate::PhpRef::new(Value::Int(5));
        let object = crate::Obj::new(LastNoted(77));
        let key = |i: usize| counted(&format!("a key that needs a block, {i}"));
        let kinds: [(Value, &dyn Fn() -> u32); 4] = [
            (Value::Str(long.clone()), &|| long.refcount()),
            (Value::Array(list.clone()), &|| list.refcount()),
            (Value::Reference(shared.clone()), &|| shared.refcount()),
            (Value::Object(object.clone()), &|| object.refcount()),
        ];
        for n in 1..=10usize {
            for at in 0..n {
                for (value, count) in &kinds {
                    for form in 0..3 {
                        let keys: Vec<_> = (0..n).map(key).collect();
                        let mut t = HashTable::new();
                        for (i, k) in keys.iter().enumerate() {
                            let v = if i == at {
                                value.clone()
                            } else {
                                Value::Int(i as i64)
                            };
                            match form {
                                0 => drop(t.push(v)),
                                1 => drop(t.insert(-1 - i as i64, v)),
                                _ => drop(t.insert(k.clone(), v)),
                            }
                        }
                        let a = ZArray::from_table(t);
                        assert_eq!(a.is_packed(), form == 0);
                        let before = count();
                        let b = separated(&a);
                        assert_same_shape(&a, &b);
                        assert_eq!(count(), before + 1, "copy: {at} of {n}, form {form}");
                        let held = if form == 2 { 3 } else { 1 };
                        assert!(keys.iter().all(|k| k.refcount() == held));
                        drop(b);
                        assert_eq!(count(), before, "release: {at} of {n}, form {form}");
                        drop(a);
                        assert_eq!(count(), before - 1);
                        assert!(keys.iter().all(|k| k.refcount() == 1));
                    }
                }
            }
        }
    }

    /// A reference only the copied array holds becomes its value in the
    /// copy, at every place; one that holds the copied array itself stays.
    #[test]
    #[allow(clippy::cast_possible_wrap)] // ten at most
    fn dup_copies_lone_references_at_every_place() {
        let s = counted("referenced");
        for n in 1..=9usize {
            for at in 0..n {
                for text in [true, false] {
                    let held = if text {
                        Value::Str(s.clone())
                    } else {
                        Value::Int(-1)
                    };
                    let mut t = HashTable::new();
                    for i in 0..n {
                        let v = if i == at {
                            Value::Reference(crate::PhpRef::new(held.clone()))
                        } else {
                            Value::Int(i as i64)
                        };
                        let _ = t.push(v);
                    }
                    drop(held);
                    let a = ZArray::from_table(t);
                    let before = s.refcount();
                    let b = separated(&a);
                    assert_eq!(s.refcount(), before + u32::from(text));
                    for (i, v) in b.values().enumerate() {
                        match (i == at, text) {
                            (true, true) => assert_eq!(v.as_str(), Some(&s)),
                            (true, false) => assert_eq!(v.as_int(), Some(-1)),
                            _ => assert_eq!(v.as_int(), Some(i as i64)),
                        }
                    }
                    assert!(a.get_int(at as i64).is_some_and(Value::is_reference));
                    drop(b);
                    drop(a);
                    assert_eq!(s.refcount(), 1);
                }
            }
        }
    }

    #[test]
    fn a_table_knows_its_slots() {
        let list = ZArray::from_values([Value::Int(1), Value::Int(2)]);
        let mut hash = HashTable::new();
        hash.insert(ArrayKey::from("a"), Value::Int(1));
        hash.insert(ArrayKey::from("b"), Value::Int(2));
        for (t, other) in [(list.table(), &hash), (&hash, list.table())] {
            assert_eq!(t.values().count(), 2);
            for v in t.values() {
                assert!(t.holds_slot(v) && !other.holds_slot(v));
            }
        }
        let alone = Value::Int(1);
        assert!(
            !list.table().holds_slot(&raw const alone)
                && !HashTable::new().holds_slot(&raw const alone)
        );
    }

    #[test]
    fn what_a_copy_does_not_keep() {
        let list = |last: Value| ZArray::from_values([Value::Int(1), last]);
        let mut a = list(Value::from("a string"));
        assert!(!a.table().copy_differs() && !HashTable::new().copy_differs());
        a.make_mut().remove(&ArrayKey::Int(0));
        assert!(!a.table().copy_differs(), "a list keeps its holes");
        a.make_mut().set_internal_pointer(2);
        assert!(a.table().copy_differs());
        for last in [
            Value::Reference(crate::PhpRef::new(Value::Int(2))),
            Value::Array(list(Value::Int(2))),
        ] {
            assert!(list(last).table().copy_differs());
        }
        let mut hash = HashTable::new();
        for k in ["a", "b", "c"] {
            hash.insert(ArrayKey::from(k), Value::Int(1));
        }
        assert!(!hash.copy_differs());
        hash.remove(&ArrayKey::from("b"));
        assert!(hash.copy_differs());
        let mut emptied = list(Value::Int(2));
        emptied.make_mut().pop();
        emptied.make_mut().pop();
        assert!(emptied.is_empty() && emptied.table().copy_differs());
    }

    /// A hash with holes is copied without them: the keys are found, and
    /// the internal pointer stands on the element it stood on, on the next
    /// one when that is gone, and on the first when it was past the end.
    #[test]
    fn dup_packs_holes_out_under_the_internal_pointer() {
        let name = |i: u32| counted(&format!("name {i} of an element"));
        for holes in 0u32..64 {
            for pos in 0..=6u32 {
                let mut t = HashTable::new();
                for i in 0..6 {
                    t.insert(name(i), Value::Int(i64::from(i)));
                }
                for i in (0..6).filter(|i| holes >> i & 1 != 0) {
                    let _ = t.remove(&ArrayKey::from(name(i)));
                }
                t.pos = pos;
                let live: Vec<u32> = (0..6).filter(|i| holes >> i & 1 == 0).collect();
                let a = ZArray::from_table(t);
                let b = separated(&a);
                assert_eq!(b.len(), live.len());
                assert!(b.is_without_holes());
                for i in 0..6 {
                    let found = b.get(&ArrayKey::from(name(i))).and_then(Value::as_int);
                    assert_eq!(found, live.contains(&i).then_some(i64::from(i)));
                }
                if !live.is_empty() && a.used != a.count {
                    let from = if pos < a.used { pos } else { 0 };
                    let before = live.iter().filter(|&&i| i < from).count();
                    assert_eq!(b.pos as usize, before, "holes {holes:06b}, pointer {pos}");
                }
            }
        }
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
        assert_eq!(t.find_ind(&ZStr::from("b")), Some(b.cast_const()));
        assert!(t.find_ind(&ZStr::from("c")).is_none());
        // SAFETY: the boxes are freed; the table's entries were indirects,
        // which the table never releases.
        drop(unsafe { Box::from_raw(a) });
        // SAFETY: as above.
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
        // SAFETY: the slot `update_ind` just wrote, in the live table.
        assert_eq!(unsafe { (*w).as_int() }, Some(9));
        assert_eq!(t.find_ind(&ZStr::from("p")), Some(w.cast_const()));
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
        // SAFETY: as above.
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
            assert_eq!(w, targets[i as usize].cast_const());
            // SAFETY: the slot is live.
            assert_eq!(unsafe { (*w).as_int() }, Some(i as i64));
        }
        for p in targets {
            // SAFETY: made by `slot` (a leaked box), released once.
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
            // (Through `set`: the bucket's `u2` links its hash chain.)
            (*p3).set(Value::Int(77));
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
        assert!(imm.holds_only_uncounted());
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
        assert!(nested_a.holds_only_uncounted());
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

    /// `zend_accel_store_interned_string`: opcache interns every string of a
    /// persisted array, short ones too (`debug_zval_dump` says "interned"
    /// for `['abc', 'k' => 'def']` under opcache).
    #[test]
    fn immutable_persistent_interns_every_string() {
        let mut a = ZArray::new();
        let _ = a.make_mut().push(Value::Str(ZStr::from("abc")));
        a.make_mut()
            .insert(ZStr::from("key"), Value::Str(ZStr::from("def")));
        a.make_mut().insert(
            ZStr::from("a key longer than any kept in the handle"),
            Value::Str(ZStr::from("a value longer than any kept in the handle")),
        );
        assert!(!a.get_int(0).and_then(Value::as_str).unwrap().is_interned());
        let imm = a.to_immutable_persistent().expect("should persist");
        for (k, v) in imm.table() {
            if let KeyRef::Str(k) = k.kind() {
                assert!(k.is_interned(), "key {:?}", k.as_bytes());
            }
            let s = v.as_str().expect("a string");
            assert!(s.is_interned(), "value {:?}", s.as_bytes());
        }
    }

    #[test]
    fn unique_packed_in_place_ops() {
        // Lone reference unwrapping + shared reference preservation + pointer reset.
        let mut a = ZArray::new();
        let shared = crate::PhpRef::new(Value::Int(99));
        let lone = crate::PhpRef::new(Value::Int(42));
        {
            let t = a.make_mut();
            let _ = t.push(Value::Int(10));
            let _ = t.push(Value::Reference(lone));
            let _ = t.push(Value::Reference(shared.clone()));
            let _ = t.push(Value::Int(40));
            t.end();
            t.move_next(); // past-the-end pointer
        }
        assert!(a.is_unique_unrooted());
        let shared_copy = a.clone();
        assert!(!a.is_unique_unrooted());
        drop(shared_copy);
        assert!(a.is_unique_unrooted());

        a.reverse_packed_in_place();
        assert_eq!(a.current_key(), Some(&ArrayKey::Int(0)));
        assert_eq!(a.get_int(0), Some(&Value::Int(40)));
        assert!(a.get_int(1).is_some_and(Value::is_reference));
        assert_eq!(a.get_int(2), Some(&Value::Int(42)));
        assert!(!a.get_int(2).is_some_and(Value::is_reference));
        assert_eq!(a.get_int(3), Some(&Value::Int(10)));

        a.slice_packed_in_place(1, 2);
        assert_eq!(a.len(), 2);
        assert_eq!(a.current_key(), Some(&ArrayKey::Int(0)));
        assert!(a.get_int(0).is_some_and(Value::is_reference));
        assert_eq!(a.get_int(1), Some(&Value::Int(42)));

        let nested = ZArray::new();
        a.pad_packed_right_in_place(4, &Value::Array(nested));
        assert_eq!(a.len(), 4);
        assert_eq!(a.current_key(), Some(&ArrayKey::Int(0)));
        assert!(a.get_int(2).is_some_and(Value::is_array));
        assert!(a.get_int(3).is_some_and(Value::is_array));
        // Updating shared ref is still visible through slot 0.
        *shared.borrow_mut() = Value::Int(123);
        assert_eq!(a.get_int(0).unwrap().deref(), Value::Int(123));
    }

    /// Serialises side-index unit tests that inspect the global epoch or
    /// `IN_ARRAY_PERSISTENT_SCOPE` hook so parallel test threads do not
    /// invalidate each other's cache assertions.
    static TEST_SIDE_INDEX_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Returns the cached `SideIndex::flags` if `arr` currently has a live
    /// built side-index on this thread under the current global epoch.
    fn side_index_cached_flags(arr: &ZArray) -> Option<u8> {
        if !arr.is_immutable() || arr.table().used < SIDE_INDEX_MIN_LEN {
            return None;
        }
        let cache_ptr = SIDE_INDEX_PTR.with(Cell::get);
        if cache_ptr.is_null() {
            return None;
        }
        let epoch = SIDE_INDEX_EPOCH.load(Atomic::Relaxed);
        let key = arr.side_index_key(arr.table(), epoch);
        let slot_idx = side_index_slot(key.addr);
        // SAFETY: `cache_ptr` points to this thread's live `SideIndexCache`.
        let slot = unsafe { &(*cache_ptr).slots[slot_idx] };
        if slot.key == key {
            slot.index.as_deref().map(|idx| idx.flags)
        } else {
            None
        }
    }

    #[test]
    fn side_index_two_hit_promotion_and_clear() {
        // (The hook is the process's: another test's thread may call it too.)
        thread_local! {
            static PERSISTENT_CALLS: Cell<usize> = const { Cell::new(0) };
        }
        fn count_persistent_scope(f: &mut dyn FnMut()) {
            PERSISTENT_CALLS.set(PERSISTENT_CALLS.get() + 1);
            f();
        }
        struct ResetScope;
        impl Drop for ResetScope {
            fn drop(&mut self) {
                clear_in_array_side_index();
                set_in_array_persistent_scope(None);
            }
        }

        let _guard = TEST_SIDE_INDEX_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        clear_in_array_side_index();
        PERSISTENT_CALLS.set(0);
        set_in_array_persistent_scope(Some(count_persistent_scope));
        let _reset = ResetScope;

        // Short immutable array (`len == 7 < 8`) never enters the side-index.
        let short_raw =
            ZArray::from_values((0..7).map(|i| Value::Str(ZStr::from(format!("s{i}")))));
        let short_imm = short_raw.to_immutable_persistent().expect("short persist");
        for _ in 0..4 {
            assert_eq!(short_imm.contains_str_strict(&ZStr::from("s3")), Some(true));
        }
        assert_eq!(side_index_cached_flags(&short_imm), None);
        assert_eq!(PERSISTENT_CALLS.get(), 0);

        // Mutable `UNCOUNTED_VALS` array (`len == 12`) never enters the side-index.
        let mutable = ZArray::from_values((0..12).map(|i| Value::Int(i * 10)));
        mutable.try_mark_uncounted();
        assert!(!mutable.is_immutable());
        assert!(mutable.holds_only_uncounted());
        for _ in 0..4 {
            assert_eq!(mutable.contains_int_strict(70), Some(true));
        }
        assert_eq!(PERSISTENT_CALLS.get(), 0);

        // Immutable array (`len == 12 >= 8`): 1st hit scans without building,
        // 2nd hit builds inside the persistent scope, 3rd+ hit probes in O(1).
        let raw = ZArray::from_values((0..12).map(|i| Value::Str(ZStr::from(format!("item_{i}")))));
        let imm = raw.to_immutable_persistent().expect("persist");
        assert!(imm.is_immutable());

        // 1st hit: records candidate only (no allocation).
        assert_eq!(imm.contains_str_strict(&ZStr::from("item_9")), Some(true));
        assert_eq!(side_index_cached_flags(&imm), None);
        assert_eq!(PERSISTENT_CALLS.get(), 0);

        // 2nd hit: promotes and builds inside persistent scope.
        assert_eq!(
            imm.find_str_strict(&ZStr::from("item_4")),
            Some(Some(Value::Int(4)))
        );
        assert!(side_index_cached_flags(&imm).is_some());
        let builds_after_promote = PERSISTENT_CALLS.get();
        assert_eq!(builds_after_promote, 1);

        // 3rd+ hits: O(1) probe, zero persistent allocations.
        assert_eq!(imm.contains_str_strict(&ZStr::from("item_0")), Some(true));
        assert_eq!(imm.contains_str_strict(&ZStr::from("missing")), Some(false));
        assert_eq!(
            imm.find_str_strict(&ZStr::from("item_11")),
            Some(Some(Value::Int(11)))
        );
        assert_eq!(PERSISTENT_CALLS.get(), builds_after_promote);

        // `clear_in_array_side_index()` drops the built index inside the
        // persistent scope and requires fresh 2-hit promotion afterwards.
        clear_in_array_side_index();
        assert_eq!(side_index_cached_flags(&imm), None);
        assert_eq!(PERSISTENT_CALLS.get(), builds_after_promote + 1);

        assert_eq!(imm.contains_str_strict(&ZStr::from("item_2")), Some(true));
        assert_eq!(side_index_cached_flags(&imm), None);
        assert_eq!(imm.contains_str_strict(&ZStr::from("item_2")), Some(true));
        assert!(side_index_cached_flags(&imm).is_some());
    }

    #[test]
    fn side_index_strict_separation_and_duplicates() {
        let _guard = TEST_SIDE_INDEX_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        clear_in_array_side_index();

        let long_dup = ZStr::from("duplicate_long_string_value_over_32_bytes_here");
        let mut raw = ZArray::new();
        {
            let t = raw.make_mut();
            t.insert(ZStr::from("k_dup_first"), Value::Str(ZStr::from("dup_val")));
            t.insert(ZStr::from("k_str_one"), Value::Str(ZStr::from("1")));
            t.insert(ZStr::from("k_int_one"), Value::Int(1));
            t.insert(
                ZStr::from("k_dup_second"),
                Value::Str(ZStr::from("dup_val")),
            );
            t.insert(ZStr::from("k_int_first"), Value::Int(42));
            t.insert(ZStr::from("k_int_second"), Value::Int(42));
            t.insert(ZStr::from("k_zero"), Value::Int(0));
            t.insert(ZStr::from("k_min"), Value::Int(i64::MIN));
            t.insert(ZStr::from("k_max"), Value::Int(i64::MAX));
            t.insert(ZStr::from("k_long_1"), Value::Str(long_dup.clone()));
            t.insert(ZStr::from("k_long_2"), Value::Str(long_dup.clone()));
        }
        let imm = raw.to_immutable_persistent().expect("persist mixed");

        // Exercise 1st hit (linear), 2nd hit (promotion), and 3rd pass (cached O(1)).
        for pass in 0..3 {
            assert_eq!(
                imm.find_str_strict(&ZStr::from("1")),
                Some(Some(Value::Str(ZStr::from("k_str_one")))),
                "pass {pass}"
            );
            assert_eq!(
                imm.find_int_strict(1),
                Some(Some(Value::Str(ZStr::from("k_int_one")))),
                "pass {pass}"
            );
            assert_eq!(imm.contains_str_strict(&ZStr::from("42")), Some(false));
            assert_eq!(imm.contains_int_strict(999), Some(false));
            assert_eq!(
                imm.find_str_strict(&ZStr::from("dup_val")),
                Some(Some(Value::Str(ZStr::from("k_dup_first")))),
                "pass {pass}"
            );
            assert_eq!(
                imm.find_int_strict(42),
                Some(Some(Value::Str(ZStr::from("k_int_first")))),
                "pass {pass}"
            );
            assert_eq!(
                imm.find_str_strict(&long_dup),
                Some(Some(Value::Str(ZStr::from("k_long_1")))),
                "pass {pass}"
            );
            assert_eq!(
                imm.find_int_strict(0),
                Some(Some(Value::Str(ZStr::from("k_zero"))))
            );
            assert_eq!(
                imm.find_int_strict(i64::MIN),
                Some(Some(Value::Str(ZStr::from("k_min"))))
            );
            assert_eq!(
                imm.find_int_strict(i64::MAX),
                Some(Some(Value::Str(ZStr::from("k_max"))))
            );
        }
        assert!(side_index_cached_flags(&imm).is_some());
    }

    #[test]
    fn side_index_shm_distinct_address_full_byte_eq() {
        static SHM_SHORT: string::StaticStr<{ string::static_len(20) }> =
            string::static_str(b"shm_distinct_addr_01");
        static SHM_LONG: string::StaticStr<{ string::static_len(40) }> =
            string::static_str(b"shm_distinct_address_long_string_32plus!");

        let _guard = TEST_SIDE_INDEX_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        clear_in_array_side_index();

        let shm_short = ZStr::from_static(&SHM_SHORT);
        let shm_long = ZStr::from_static(&SHM_LONG);
        let mut raw = ZArray::new();
        {
            let t = raw.make_mut();
            for i in 0..6 {
                t.insert(
                    ZStr::from(format!("pad_{i}")),
                    Value::Str(ZStr::from(format!("pad_val_{i}"))),
                );
            }
            t.insert(ZStr::from("k_shm_short"), Value::Str(shm_short.clone()));
            t.insert(ZStr::from("k_shm_long"), Value::Str(shm_long.clone()));
            t.insert(ZStr::from("k_inline"), Value::Str(ZStr::from("abc")));
        }
        let imm = raw.to_immutable_persistent().expect("persist shm");

        // `F_INTERNED | F_STATIC` strings at a distinct address from
        // permanent-interned and counted strings with identical bytes must
        // match by full byte equality (both < 32B and >= 32B).
        let perm_short = ZStr::intern_permanent(b"shm_distinct_addr_01");
        let counted_short = ZStr::from("shm_distinct_addr_01");
        assert!(!ZStr::ptr_eq(&shm_short, &perm_short));
        assert!(!ZStr::ptr_eq(&shm_short, &counted_short));

        let perm_long = ZStr::intern_permanent(b"shm_distinct_address_long_string_32plus!");
        let counted_long = ZStr::from("shm_distinct_address_long_string_32plus!");
        assert!(!ZStr::ptr_eq(&shm_long, &perm_long));
        assert!(!ZStr::ptr_eq(&shm_long, &counted_long));

        for _ in 0..3 {
            assert_eq!(
                imm.find_str_strict(&perm_short),
                Some(Some(Value::Str(ZStr::from("k_shm_short"))))
            );
            assert_eq!(
                imm.find_str_strict(&counted_short),
                Some(Some(Value::Str(ZStr::from("k_shm_short"))))
            );
            assert_eq!(
                imm.find_str_strict(&perm_long),
                Some(Some(Value::Str(ZStr::from("k_shm_long"))))
            );
            assert_eq!(
                imm.find_str_strict(&counted_long),
                Some(Some(Value::Str(ZStr::from("k_shm_long"))))
            );
            assert_eq!(
                imm.find_str_strict(&ZStr::from("abc")),
                Some(Some(Value::Str(ZStr::from("k_inline"))))
            );
            assert_eq!(
                imm.find_str_strict(&ZStr::intern_permanent(b"abc")),
                Some(Some(Value::Str(ZStr::from("k_inline"))))
            );
        }
        assert!(side_index_cached_flags(&imm).is_some());
    }

    fn promote_immutable(arr: &ZArray) -> u8 {
        let _ = arr.contains_str_strict(&ZStr::from("alpha"));
        let _ = arr.contains_str_strict(&ZStr::from("alpha"));
        side_index_cached_flags(arr).expect("promoted on 2nd lookup")
    }

    #[test]
    fn side_index_loose_mode_strings_and_flags() {
        let _guard = TEST_SIDE_INDEX_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        clear_in_array_side_index();

        // Pure non-numeric strings: eligible for O(1) loose string lookup.
        let pure_strs = ZArray::from_values([
            Value::Str(ZStr::from("alpha")),
            Value::Str(ZStr::from("beta")),
            Value::Str(ZStr::from("gamma")),
            Value::Str(ZStr::from("delta")),
            Value::Str(ZStr::from("epsilon")),
            Value::Str(ZStr::from("zeta")),
            Value::Str(ZStr::from("eta")),
            Value::Str(ZStr::from("theta")),
            Value::Str(ZStr::from("alpha")),
        ])
        .to_immutable_persistent()
        .expect("pure_strs");
        assert_eq!(promote_immutable(&pure_strs), SIDE_ALL_NON_NUMERIC_STRINGS);
        assert_eq!(
            pure_strs.contains_text_loose(&ZStr::from("zeta")),
            Some(true)
        );
        assert_eq!(
            pure_strs.contains_text_loose(&ZStr::from("omega")),
            Some(false)
        );
        assert_eq!(
            pure_strs.find_text_loose(&ZStr::from("alpha")),
            Some(Some(Value::Int(0)))
        );
        assert_eq!(pure_strs.find_text_loose(&ZStr::from("omega")), Some(None));

        // Contains `bool(true)`: `"omega" == true` is true in PHP 8.5, so
        // loose side-index is disabled and fallback returns the key of `true`.
        let with_true = ZArray::from_values([
            Value::Str(ZStr::from("alpha")),
            Value::Str(ZStr::from("beta")),
            Value::Bool(true),
            Value::Str(ZStr::from("delta")),
            Value::Str(ZStr::from("epsilon")),
            Value::Str(ZStr::from("zeta")),
            Value::Str(ZStr::from("eta")),
            Value::Str(ZStr::from("theta")),
        ])
        .to_immutable_persistent()
        .expect("with_true");
        let f_true = promote_immutable(&with_true);
        assert_ne!(f_true & SIDE_HAS_BOOL_TRUE, 0);
        assert_eq!(f_true & SIDE_ALL_NON_NUMERIC_STRINGS, 0);
        assert_eq!(
            with_true.contains_text_loose(&ZStr::from("omega")),
            Some(true)
        );
        assert_eq!(
            with_true.find_text_loose(&ZStr::from("omega")),
            Some(Some(Value::Int(2)))
        );

        // Contains `null` and `""`: flags set, loose side-index disabled.
        let with_null_empty = ZArray::from_values([
            Value::Null,
            Value::Str(ZStr::from("")),
            Value::Str(ZStr::from("gamma")),
            Value::Str(ZStr::from("delta")),
            Value::Str(ZStr::from("epsilon")),
            Value::Str(ZStr::from("zeta")),
            Value::Str(ZStr::from("eta")),
            Value::Str(ZStr::from("theta")),
        ])
        .to_immutable_persistent()
        .expect("with_null_empty");
        let f_ne = promote_immutable(&with_null_empty);
        assert_ne!(f_ne & SIDE_HAS_NULL, 0);
        assert_ne!(f_ne & SIDE_HAS_EMPTY_STR, 0);
        assert_eq!(f_ne & SIDE_ALL_NON_NUMERIC_STRINGS, 0);
        assert_eq!(
            with_null_empty.contains_text_loose(&ZStr::from("omega")),
            Some(false)
        );
        assert_eq!(
            with_null_empty.find_text_loose(&ZStr::from("gamma")),
            Some(Some(Value::Int(2)))
        );
    }

    #[test]
    fn side_index_loose_mode_floats_numeric_and_ints() {
        let _guard = TEST_SIDE_INDEX_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        clear_in_array_side_index();

        // Contains `-0.0` or `INF`: loose side-index disabled; float elements
        // bail cleanly (`None`) to generic comparison (`"INF" == INF`).
        let with_fzero = ZArray::from_values([
            Value::Str(ZStr::from("alpha")),
            Value::Float(-0.0),
            Value::Str(ZStr::from("gamma")),
            Value::Str(ZStr::from("delta")),
            Value::Str(ZStr::from("epsilon")),
            Value::Str(ZStr::from("zeta")),
            Value::Str(ZStr::from("eta")),
            Value::Str(ZStr::from("theta")),
        ])
        .to_immutable_persistent()
        .expect("with_fzero");
        let f_fz = promote_immutable(&with_fzero);
        assert_ne!(f_fz & SIDE_HAS_FLOAT_ZERO, 0);
        assert_eq!(f_fz & SIDE_ALL_NON_NUMERIC_STRINGS, 0);
        assert_eq!(with_fzero.contains_text_loose(&ZStr::from("omega")), None);
        assert_eq!(with_fzero.find_text_loose(&ZStr::from("omega")), None);

        let with_inf = ZArray::from_values([
            Value::Float(f64::INFINITY),
            Value::Str(ZStr::from("beta")),
            Value::Str(ZStr::from("gamma")),
            Value::Str(ZStr::from("delta")),
            Value::Str(ZStr::from("epsilon")),
            Value::Str(ZStr::from("zeta")),
            Value::Str(ZStr::from("eta")),
            Value::Str(ZStr::from("INF")),
        ])
        .to_immutable_persistent()
        .expect("with_inf");
        assert_eq!(
            promote_immutable(&with_inf) & SIDE_ALL_NON_NUMERIC_STRINGS,
            0
        );
        assert_eq!(with_inf.find_text_loose(&ZStr::from("INF")), None);

        // Numeric strings (`"1e2"`, `" 42"`) and `int(0)`: `all_non_numeric_strings`
        // is false; `"foo" == 0` remains false.
        let with_numeric = ZArray::from_values([
            Value::Int(0),
            Value::Str(ZStr::from("1e2")),
            Value::Str(ZStr::from(" 42")),
            Value::Str(ZStr::from("delta")),
            Value::Str(ZStr::from("epsilon")),
            Value::Str(ZStr::from("zeta")),
            Value::Str(ZStr::from("eta")),
            Value::Str(ZStr::from("theta")),
        ])
        .to_immutable_persistent()
        .expect("with_numeric");
        assert_eq!(
            promote_immutable(&with_numeric) & SIDE_ALL_NON_NUMERIC_STRINGS,
            0
        );
        assert_eq!(
            with_numeric.contains_text_loose(&ZStr::from("foo")),
            Some(false)
        );
        assert_eq!(
            with_numeric.find_text_loose(&ZStr::from("delta")),
            Some(Some(Value::Int(3)))
        );

        // Pure all-int immutable array vs int + numeric-string array.
        let all_ints = ZArray::from_values([10, 20, 30, 40, 20, 60, 70, 80, 90].map(Value::Int))
            .to_immutable_persistent()
            .expect("all_ints");
        assert_ne!(promote_immutable(&all_ints) & SIDE_ALL_INTS, 0);
        assert_eq!(all_ints.contains_int_in_ints(20), Some(true));
        assert_eq!(all_ints.contains_int_in_ints(99), Some(false));
        assert_eq!(all_ints.find_int_in_ints(20), Some(Some(Value::Int(1))));

        let int_and_str = ZArray::from_values([
            Value::Str(ZStr::from("1")),
            Value::Int(1),
            Value::Int(2),
            Value::Int(3),
            Value::Int(4),
            Value::Int(5),
            Value::Int(6),
            Value::Int(7),
        ])
        .to_immutable_persistent()
        .expect("int_and_str");
        assert_eq!(promote_immutable(&int_and_str) & SIDE_ALL_INTS, 0);
        assert_eq!(int_and_str.find_int_in_ints(1), None);
        assert_eq!(int_and_str.contains_int_in_ints(1), None);
    }

    #[test]
    fn sse2_packed_int_and_inline_str_boundaries() {
        // Test boundary lengths around 4-slot SSE2 chunks (0, 1, 3, 4, 7, 8, 16, 33).
        for len in [0usize, 1, 3, 4, 7, 8, 16, 33] {
            let ints = ZArray::from_values(
                (0..len).map(|i| Value::Int(i64::try_from(i).unwrap() * 3 + 1)),
            );
            ints.try_mark_uncounted();
            if len > 0 {
                assert!(ints.holds_only_uncounted());
            }
            for i in [0, len / 2, len.saturating_sub(1)] {
                if i < len {
                    let idx = i64::try_from(i).unwrap();
                    let target = idx * 3 + 1;
                    assert_eq!(
                        ints.contains_int_strict(target),
                        Some(true),
                        "len={len} i={i}"
                    );
                    assert_eq!(
                        ints.find_int_strict(target),
                        Some(Some(Value::Int(idx))),
                        "len={len} i={i}"
                    );
                }
            }
            assert_eq!(ints.contains_int_strict(-999), Some(false), "len={len}");
            assert_eq!(ints.find_int_strict(-999), Some(None), "len={len}");

            // Packed `UNCOUNTED_VALS` inline `<= 7`-byte strings: alternate
            // non-interned and interned elements to verify `IN_INTERNED` bit 5 masking.
            let strs = ZArray::from_values((0..len).map(|i| {
                let text = format!("k{i}");
                let s = if i % 2 == 0 {
                    ZStr::from(text.as_str())
                } else {
                    ZStr::intern_permanent(text.as_bytes())
                };
                Value::Str(s)
            }));
            strs.try_mark_uncounted();
            for i in [0, len / 2, len.saturating_sub(1)] {
                if i < len {
                    let idx = i64::try_from(i).unwrap();
                    let text = format!("k{i}");
                    let non_interned = ZStr::from(text.as_str());
                    let interned = ZStr::intern_permanent(text.as_bytes());
                    assert_eq!(strs.contains_str_strict(&non_interned), Some(true));
                    assert_eq!(strs.contains_str_strict(&interned), Some(true));
                    assert_eq!(
                        strs.find_str_strict(&non_interned),
                        Some(Some(Value::Int(idx)))
                    );
                    assert_eq!(strs.find_str_strict(&interned), Some(Some(Value::Int(idx))));
                }
            }
            assert_eq!(strs.contains_str_strict(&ZStr::from("nope")), Some(false));
            assert_eq!(strs.find_str_strict(&ZStr::from("nope")), Some(None));
        }
    }

    #[test]
    fn sse2_packed_u2_extra_holes_refs_and_mixed() {
        // Duplicate values in packed SSE2 scan return FIRST matching slot,
        // and non-zero `u2` + `extra` bytes are cleanly masked out.
        let mut t = HashTable::new();
        for v in [
            Value::Null,
            Value::Bool(false),
            Value::Str(ZStr::from("1234567")),
            Value::Int(77),
            Value::Str(ZStr::intern_permanent(b"1234567")),
            Value::Int(77),
            Value::Str(ZStr::intern_permanent(b"12345678")),
            Value::Str(ZStr::from("")),
        ] {
            let _ = t.push(v);
        }
        // SAFETY: slots 2 and 3 are live packed `Value` slots.
        unsafe {
            (*t.slots().add(2)).set_u2(0xDEAD_BEEF);
            (*t.slots().add(2)).set_extra(0x1234);
            (*t.slots().add(3)).set_u2(0xCAFE_BABE);
            (*t.slots().add(3)).set_extra(0x5678);
        }
        let packed = ZArray::from_table(t);
        assert!(packed.holds_only_uncounted());
        assert_eq!(packed.find_int_strict(77), Some(Some(Value::Int(3))));
        assert_eq!(packed.contains_int_strict(0), Some(false));
        assert_eq!(
            packed.find_str_strict(&ZStr::intern_permanent(b"1234567")),
            Some(Some(Value::Int(2)))
        );
        assert_eq!(
            packed.find_str_strict(&ZStr::from("1234567")),
            Some(Some(Value::Int(2)))
        );
        assert_eq!(
            packed.find_str_strict(&ZStr::from("12345678")),
            Some(Some(Value::Int(6)))
        );
        assert_eq!(
            packed.find_str_strict(&ZStr::from("")),
            Some(Some(Value::Int(7)))
        );

        // Packed `UNCOUNTED_VALS` with `Value::UNDEF` hole at slot 0 (`[1 => 77]`).
        let holey = HashTable::single_int_one(Value::Int(77));
        assert!(holey.holds_only_uncounted());
        assert_eq!(holey.contains_int_strict(0), Some(false));
        assert_eq!(holey.find_int_strict(77), Some(Some(Value::Int(1))));

        // Non-leaf packed array holding `ty::REFERENCE` still matches via ref path.
        let with_ref = ZArray::from_values([
            Value::Reference(crate::PhpRef::new(Value::Int(55))),
            Value::Reference(crate::PhpRef::new(Value::Str(ZStr::from("via_ref")))),
        ]);
        assert!(!with_ref.holds_only_uncounted());
        assert_eq!(with_ref.contains_int_strict(55), Some(true));
        assert_eq!(with_ref.find_int_strict(55), Some(Some(Value::Int(0))));
        assert_eq!(
            with_ref.contains_str_strict(&ZStr::from("via_ref")),
            Some(true)
        );
        assert_eq!(
            with_ref.find_str_strict(&ZStr::from("via_ref")),
            Some(Some(Value::Int(1)))
        );

        // Mixed (`STRIDE == 32`) `UNCOUNTED_VALS` table.
        let mut mixed = ZArray::new();
        {
            let mt = mixed.make_mut();
            mt.insert(ZStr::intern_permanent(b"a"), Value::Int(11));
            mt.insert(ZStr::intern_permanent(b"b"), Value::Str(ZStr::from("hi")));
            mt.insert(ZStr::intern_permanent(b"c"), Value::Int(22));
        }
        mixed.try_mark_uncounted();
        assert!(mixed.holds_only_uncounted());
        assert_eq!(
            mixed.find_int_strict(22),
            Some(Some(Value::Str(ZStr::from("c"))))
        );
        assert_eq!(
            mixed.find_str_strict(&ZStr::intern_permanent(b"hi")),
            Some(Some(Value::Str(ZStr::from("b"))))
        );
    }

    /// `key=value` of every element in order.
    fn show(t: &HashTable) -> String {
        let text = |z: &ZStr| String::from_utf8_lossy(z.as_bytes()).into_owned();
        let all: Vec<String> = t
            .iter()
            .map(|(k, v)| {
                let v = match v.kind() {
                    Kind::Int(i) => i.to_string(),
                    Kind::Str(s) => format!("'{}'", text(s)),
                    _ => format!("{v:?}"),
                };
                format!("{}={v}", text(&k.to_zstr()))
            })
            .collect();
        all.join(" ")
    }

    fn int_list(vals: &[i64]) -> ZArray {
        ZArray::from_values(vals.iter().map(|&i| Value::Int(i)))
    }

    fn str_list(vals: &[&str]) -> ZArray {
        ZArray::from_values(vals.iter().map(|&s| Value::from(s)))
    }

    /// `function g() { $a = [1, 2, 3]; unset($a[2]); next($a); return $a; }`
    fn advanced_list() -> ZArray {
        let mut a = int_list(&[1, 2]);
        a.make_mut().set_next_free_element(3);
        a.make_mut().set_internal_pointer(1);
        a
    }

    /// `array_merge()` into a list the call owns: PHP 8.5 keeps its next
    /// index and internal pointer but when a list is appended.
    #[test]
    fn merge_in_place_into_a_list() {
        let tail = ZArray::from_pairs([
            (ArrayKey::from("k"), Value::Int(1)),
            (ArrayKey::Int(7), Value::Int(9)),
        ]);
        let mut a = advanced_list();
        let at = a.addr();
        assert!(a.may_merge_in_place());
        a.merge_in_place([tail.table()].into_iter());
        assert_eq!(show(&a), "0=1 1=2 k=1 3=9");
        assert_eq!((a.addr(), a.internal_pointer()), (at, 1));

        let mut a = advanced_list();
        a.merge_in_place([int_list(&[9]).table()].into_iter());
        assert_eq!(a.internal_pointer(), 0);
        assert!(a.make_mut().push(Value::Int(5)).is_ok());
        assert_eq!(show(&a), "0=1 1=2 2=9 3=5");

        let mut a = advanced_list();
        a.merge_in_place([ZArray::new().table()].into_iter());
        assert_eq!((a.internal_pointer(), a.next_free_element()), (1, 3));

        // Strings among the values, more than there is room for.
        let words = str_list(&["a", "b", "c", "d", "e", "f", "g", "h"]);
        let mut a = int_list(&[1, 2]);
        a.merge_in_place([words.table(), tail.table(), words.table()].into_iter());
        assert_eq!(
            show(&a),
            "0=1 1=2 2='a' 3='b' 4='c' 5='d' 6='e' 7='f' 8='g' 9='h' k=1 10=9 \
             11='a' 12='b' 13='c' 14='d' 15='e' 16='f' 17='g' 18='h'"
        );
    }

    /// `array_merge()` of four arrays into a hash the call owns: string keys
    /// overwritten where they are, integer keys renumbered.
    #[test]
    fn merge_in_place_into_a_hash() {
        let mut a = ZArray::from_pairs([("a", Value::Int(1)), ("b", Value::from("x"))]);
        a.make_mut().set_internal_pointer(1);
        assert!(a.may_merge_in_place());
        let c = ZArray::from_pairs([("c", Value::Int(1))]);
        let b = ZArray::from_pairs([
            (ArrayKey::from("b"), Value::Int(3)),
            (ArrayKey::Int(5), Value::from("y")),
        ]);
        a.merge_in_place([c.table(), b.table(), int_list(&[7]).table()].into_iter());
        assert_eq!(show(&a), "a=1 b=3 c=1 0='y' 1=7");
        assert_eq!((a.internal_pointer(), a.next_free_element()), (0, 2));
    }

    #[test]
    fn merge_in_place_needs_an_array_nobody_can_tell_from_a_copy() {
        let shared = int_list(&[1]);
        let other = shared.clone();
        assert!(!other.may_merge_in_place());
        assert!(!ZArray::new().may_merge_in_place());
        // A hole, an integer key to renumber, a counted value to release.
        let mut hole = int_list(&[1, 2, 3]);
        hole.make_mut().remove(&ArrayKey::Int(1));
        assert!(!hole.may_merge_in_place());
        let numbered = ZArray::from_pairs([
            (ArrayKey::from("a"), Value::Int(1)),
            (ArrayKey::Int(5), Value::Int(2)),
        ]);
        assert!(!numbered.may_merge_in_place());
        let nested = ZArray::from_pairs([("a", Value::Array(int_list(&[1])))]);
        assert!(!nested.may_merge_in_place());
    }

    /// Expected values from PHP 8.5's `array_replace()`.
    #[test]
    fn replace_with_overwrites_and_appends() {
        // The next index of the list was ahead of it: a longer list sets it.
        let mut t = (*int_list(&[0, 1])).clone();
        t.set_next_free_element(11);
        let mut u = t.clone();
        t.replace_with(&int_list(&[5, 6, 7, 8]));
        assert_eq!((show(&t).as_str(), t.next_index()), ("0=5 1=6 2=7 3=8", 4));
        u.replace_with(&int_list(&[5]));
        assert_eq!((show(&u).as_str(), u.next_index()), ("0=5 1=1", 11));

        let mut t = (*advanced_list()).clone();
        t.replace_with(&ZArray::from_pairs([
            (ArrayKey::from("a"), Value::from("s")),
            (ArrayKey::Int(1), Value::from("t")),
        ]));
        assert!(t.push(Value::Int(5)).is_ok());
        assert_eq!(show(&t), "0=1 1='t' a='s' 3=5");
        assert_eq!(t.internal_pointer(), 1);
        // (No hole stays when the list has become a hash.)
        t.replace_with(&int_list(&[7, 8, 9]));
        assert_eq!(show(&t), "0=7 1=8 a='s' 3=5 2=9");

        // A list with a hole as the source, strings among the values.
        let mut src = str_list(&["x", "y", "z"]);
        src.make_mut().remove(&ArrayKey::Int(1));
        let mut t = (*int_list(&[1, 2])).clone();
        t.replace_with(&src);
        assert_eq!(show(&t), "0='x' 1=2 2='z'");
    }

    #[test]
    fn count_values_plain_counts_by_key() {
        let of = |vals: Vec<Value>| ZArray::from_values(vals).count_values_plain();
        let out = of(vec![
            Value::from("1"),
            Value::Int(1),
            Value::from("a"),
            Value::Int(1),
            Value::from("a"),
            Value::from("01"),
        ])
        .unwrap();
        assert_eq!(show(&out), "1=3 a=2 01=1");
        // 5 makes a list with holes, and 4 a hash of it: none stays.
        let out = of(vec![Value::Int(5), Value::Int(4), Value::Int(5)]).unwrap();
        assert_eq!(show(&out), "5=2 4=1");
        assert!(out.is_without_holes() && !out.is_packed());
        assert_eq!(out.next_index(), 6);
        assert_eq!(out.get_int(4), Some(&Value::Int(1)));

        assert!(of(Vec::new()).unwrap().is_empty());
        for odd in [Value::Bool(true), Value::Null, Value::from(1.5)] {
            assert!(of(vec![Value::Int(1), odd]).is_none());
        }
        let r = crate::PhpRef::new(Value::Int(1));
        assert!(of(vec![Value::Reference(r)]).is_none());
    }

    /// `array_filter()` without a callback, in place and into a new array.
    #[test]
    fn filter_true_keeps_keys() {
        let mut a = ZArray::from_pairs([
            (ArrayKey::from("a"), Value::Int(0)),
            (ArrayKey::from("b"), Value::from("x")),
            (ArrayKey::Int(4), Value::Int(2)),
            (ArrayKey::from("c"), Value::from("0")),
        ]);
        a.make_mut().set_internal_pointer(2);
        assert_eq!(show(&a.filter_true().unwrap()), "b='x' 4=2");
        assert!(a.filter_true_in_place());
        assert_eq!(show(&a), "b='x' 4=2");
        assert!(a.is_without_holes());
        assert_eq!((a.internal_pointer(), a.next_index()), (0, 5));
        assert!(a.get(&ArrayKey::from("a")).is_none());
        assert_eq!(a.get(&ArrayKey::from("b")), Some(&Value::from("x")));

        let mut all = int_list(&[1, 2]);
        assert!(all.filter_true_in_place());
        assert_eq!(show(&all), "0=1 1=2");

        // A list with gaps, a hash that begins with an integer key, an array
        // with another holder, and one with a counted value: a new array.
        let gaps = int_list(&[1, 0, 2]);
        let numbered = ZArray::from_pairs([(1, Value::Int(5)), (0, Value::Int(4))]);
        let nested = ZArray::from_pairs([("a", Value::Array(int_list(&[1])))]);
        for (mut a, kept) in [(gaps, 2), (numbered, 2), (nested, 1)] {
            let before = show(&a);
            assert!(!a.filter_true_in_place());
            assert_eq!(show(&a), before);
            let out = a.filter_true().unwrap();
            assert_eq!(out.len(), kept);
            assert!(out.is_packed() || out.is_without_holes());
            let holder = a.clone();
            assert!(!a.filter_true_in_place());
            drop(holder);
        }

        // Testing these reports something or may run code.
        let nan = ZArray::from_values([Value::Int(1), Value::from(f64::NAN)]);
        assert!(nan.filter_true().is_none());
    }

    #[test]
    fn change_key_case_in_place_only_without_a_change() {
        let mut a = ZArray::from_pairs([
            (ArrayKey::from("a"), Value::Int(1)),
            (ArrayKey::from("b-1"), Value::from("x")),
            (ArrayKey::Int(4), Value::Int(2)),
        ]);
        a.make_mut().set_internal_pointer(1);
        a.make_mut().set_next_free_element(9);
        assert!(!a.change_key_case_in_place(true));
        assert_eq!((a.internal_pointer(), a.next_index()), (1, 9));
        assert!(a.change_key_case_in_place(false));
        assert_eq!((a.internal_pointer(), a.next_index()), (0, 5));
        assert_eq!(show(&a), "a=1 b-1='x' 4=2");

        let mut numbered = ZArray::from_pairs([
            (ArrayKey::Int(4), Value::Int(2)),
            (ArrayKey::from("a"), Value::Int(1)),
        ]);
        assert!(!numbered.change_key_case_in_place(false));
        let holder = a.clone();
        assert!(!a.change_key_case_in_place(false));
        drop(holder);
    }

    /// Expected orders from PHP 8.5's `sort()`, `rsort()`, `asort()` and
    /// `arsort()`.
    #[test]
    fn string_sorts_follow_the_flags() {
        let mixed = ["10", "9", "1e1", "x", " 9", "b10", "b9", "9 ", ""];
        let mut t = (*str_list(&mixed)).clone();
        let before = show(&t);
        // `SORT_REGULAR` compares numeric strings as numbers.
        assert!(!t.sort_strs(false, true) && !t.sort_strs_assoc(false, true));
        assert_eq!(show(&t), before);
        assert!(t.sort_strs(false, false));
        assert_eq!(
            show(&t),
            "0='' 1=' 9' 2='10' 3='1e1' 4='9' 5='9 ' 6='b10' 7='b9' 8='x'"
        );
        assert!(t.sort_strs(true, false));
        assert_eq!(
            show(&t),
            "0='x' 1='b9' 2='b10' 3='9 ' 4='9' 5='1e1' 6='10' 7=' 9' 8=''"
        );

        // None of them a number: bytes for `SORT_REGULAR` too.
        let mut t = (*str_list(&["x", "b9", "", "b10", "-"])).clone();
        t.set_internal_pointer(2);
        assert!(t.sort_strs(false, true));
        assert_eq!(show(&t), "0='' 1='-' 2='b10' 3='b9' 4='x'");
        assert_eq!(t.internal_pointer(), 0);

        let named = ZArray::from_pairs([
            ("x", Value::from("b")),
            ("y", Value::from("a")),
            ("z", Value::from("c")),
            ("w", Value::from("a")),
        ]);
        let mut t = (*named).clone();
        assert!(t.sort_strs(false, true));
        assert_eq!(
            (show(&t).as_str(), t.next_index()),
            ("0='a' 1='a' 2='b' 3='c'", 4)
        );
        let mut t = (*named).clone();
        assert!(t.sort_strs_assoc(false, true));
        assert_eq!(show(&t), "y='a' w='a' x='b' z='c'");
        // (Equal ones keep their order in the reverse sort as well.)
        let mut t = (*named).clone();
        assert!(t.sort_strs_assoc(true, false));
        assert_eq!(show(&t), "z='c' x='b' y='a' w='a'");

        let mut t = HashTable::new();
        assert!(t.push(Value::from("b")).is_ok() && t.push(Value::Int(1)).is_ok());
        assert!(!t.sort_strs(false, false) && !t.sort_strs_assoc(false, false));
        assert_eq!(show(&t), "0='b' 1=1");
    }

    /// Three integers, known to be uncounted.
    fn known_uncounted() -> HashTable {
        let mut t = HashTable::new();
        for i in 0..3 {
            t.push(Value::Int(i)).unwrap();
        }
        assert!(t.holds_only_uncounted());
        t
    }

    /// `UNCOUNTED_VALS` goes with the first counted value, whichever way it
    /// comes, and with every slot lent for writing; the copy and the release
    /// that follow count it right.
    #[test]
    fn every_writer_gives_up_the_uncounted_mark() {
        type Writer = fn(&mut HashTable, Value);
        let writers: [(&str, Writer); 13] = [
            ("push", |t, v| t.push(v).unwrap()),
            ("insert int", |t, v| {
                t.insert(1, v);
            }),
            ("insert far int", |t, v| {
                t.insert(1000, v);
            }),
            ("insert string", |t, v| {
                t.insert(ArrayKey::from("k"), v);
            }),
            ("get_mut", |t, v| {
                t.get_mut(&ArrayKey::Int(1)).unwrap().set(v);
            }),
            ("get_int_mut", |t, v| t.get_int_mut(1).unwrap().set(v)),
            ("get_int_mut_fast", |t, v| {
                t.get_int_mut_fast(1).unwrap().set(v);
            }),
            ("lookup", |t, v| t.lookup(ArrayKey::from("k")).set(v)),
            ("index_lookup_ex", |t, v| t.index_lookup_ex(7).0.set(v)),
            ("iter_mut", |t, v| {
                t.iter_mut().next().unwrap().1.set(v);
            }),
            ("values_mut", |t, v| t.values_mut().last().unwrap().set(v)),
            ("unshift", |t, v| t.unshift(vec![v])),
            ("merge", |t, v| {
                let mut other = HashTable::new();
                other.insert(ArrayKey::from("k"), v);
                t.merge(&other, true);
            }),
        ];
        for (name, write) in writers {
            let s = counted("written");
            let mut t = known_uncounted();
            write(&mut t, Value::Str(s.clone()));
            assert!(!t.holds_only_uncounted(), "{name}");
            assert_eq!(s.refcount(), 2, "{name}");
            let a = ZArray::from_table(t);
            let b = separated(&a);
            assert_eq!(s.refcount(), 3, "{name}: copied");
            drop(b);
            drop(a);
            assert_eq!(s.refcount(), 1, "{name}: released");
        }
    }

    /// What stores no counted value leaves the mark, also in a copy.
    #[test]
    fn uncounted_writes_keep_the_uncounted_mark() {
        let mut t = known_uncounted();
        t.push(Value::from("short")).unwrap();
        t.insert(1, Value::Null);
        t.remove(&ArrayKey::Int(0));
        t.insert(ArrayKey::from("k"), Value::Float(1.5));
        assert!(t.holds_only_uncounted());
        let a = ZArray::from_table(t);
        let b = separated(&a);
        assert!(b.holds_only_uncounted());
        // (A counted value replaced by an uncounted one does not bring it
        // back: nobody looked at the others.)
        let mut t = known_uncounted();
        t.insert(1, Value::Str(counted("x")));
        t.insert(1, Value::Int(1));
        assert!(!t.holds_only_uncounted());
    }

    /// Uncounted values say nothing about the keys.
    #[test]
    fn counted_keys_of_uncounted_values_are_copied_and_released() {
        let k = counted("key");
        let mut t = HashTable::new();
        t.insert(k.clone(), Value::Int(1));
        assert!(t.holds_only_uncounted());
        let a = ZArray::from_table(t);
        assert_eq!(k.refcount(), 2);
        let b = separated(&a);
        assert_eq!(k.refcount(), 3);
        drop(b);
        assert_eq!(k.refcount(), 2);
        drop(a);
        assert_eq!(k.refcount(), 1);
    }

    /// `zend_array_dup`: an internal pointer past the end goes to the start,
    /// any other stays.
    #[test]
    fn a_copy_sets_back_an_internal_pointer_past_the_end() {
        let hash = || {
            let mut t = HashTable::new();
            for k in ["a", "b", "c"] {
                t.insert(ArrayKey::from(k), Value::Int(1));
            }
            t
        };
        for mut t in [known_uncounted(), hash()] {
            t.set_internal_pointer(2);
            let a = ZArray::from_table(t);
            assert_eq!(separated(&a).internal_pointer(), 2);
            let mut t = (*a).clone();
            t.set_internal_pointer(3);
            let a = ZArray::from_table(t);
            assert_eq!(separated(&a).internal_pointer(), 0);
            assert_eq!(a.internal_pointer(), 3);
        }
    }

    #[test]
    fn foreach_steps_name_elements_holes_and_the_end() {
        /// One step: the value and the key's two words.
        fn step(t: &HashTable, pos: u32) -> Option<(Value, (u64, u32))> {
            match t.fe_next::<true>(pos) {
                // SAFETY: a live element of `t`, which nobody writes to.
                FeStep::Element(v, key) => Some((unsafe { (*v).clone() }, key)),
                FeStep::Hole | FeStep::End => None,
            }
        }
        let long = u32::from(ty::LONG);
        let mut t = known_uncounted();
        t.remove(&ArrayKey::Int(1));
        assert_eq!(step(&t, 0), Some((Value::Int(0), (0, long))));
        assert!(matches!(t.fe_next::<true>(1), FeStep::Hole));
        assert_eq!(step(&t, 2), Some((Value::Int(2), (2, long))));
        assert!(matches!(t.fe_next::<true>(3), FeStep::End));
        assert!(matches!(HashTable::new().fe_next::<false>(0), FeStep::End));

        let key = counted("key");
        let mut t = HashTable::new();
        t.insert(ArrayKey::from("gone"), Value::Null);
        t.insert(key.clone(), Value::Int(1));
        t.insert(-5, Value::Int(2));
        t.insert(ArrayKey::from("k"), Value::Int(3));
        t.remove(&ArrayKey::from("gone"));
        assert!(matches!(t.fe_next::<true>(0), FeStep::Hole));
        let counted_string =
            u32::from(ty::STRING) | (u32::from(crate::value::IS_TYPE_REFCOUNTED) << 8);
        assert_eq!(step(&t, 1).unwrap().1 .1, counted_string);
        assert_eq!(
            step(&t, 2),
            Some((Value::Int(2), ((-5_i64).cast_unsigned(), long)))
        );
        // A key kept in its handle has no count.
        assert_eq!(step(&t, 3).unwrap().1 .1, u32::from(ty::STRING));
        assert!(matches!(t.fe_next::<false>(1), FeStep::Element(_, (0, 0))));
        // (The key is lent: its count is as it was.)
        assert_eq!(key.refcount(), 2);
    }

    /// `zend_array_sort_ex` of one element: `sort()` leaves a list, `asort()`
    /// a hash.
    #[test]
    fn a_sort_of_one_element() {
        let mut t = HashTable::new();
        t.push(Value::Int(1)).unwrap();
        let mut kept = t.clone();
        assert!(t.sort_at_most_one(true) && t.is_packed());
        assert!(kept.sort_at_most_one(false) && !kept.is_packed());
        assert_eq!(show(&kept), "0=1");
        // An element to renumber is left to the whole sort.
        let mut t = HashTable::new();
        t.insert(3, Value::Int(1));
        assert!(!t.sort_at_most_one(true));
        t.sort_by(|_, _, _, _| 0, true);
        assert!(t.is_packed());
        assert_eq!((show(&t).as_str(), t.next_index()), ("0=1", 1));
    }

    /// `sort()` of a hash leaves a list, also when the keys are 0, 1, 2 ...
    /// already (`array_rand()` and `debug_zval_dump()` tell).
    #[test]
    fn a_renumbering_sort_leaves_a_list() {
        let mut t = HashTable::with_capacity_mixed(4);
        for (k, v) in [(0, 3), (1, 1), (2, 2)] {
            t.insert(k, Value::Int(v));
        }
        assert!(!t.is_packed());
        t.sort_by(|_, a, _, b| a.as_int().cmp(&b.as_int()) as i32, true);
        assert!(t.is_packed());
        assert_eq!(show(&t), "0=1 1=2 2=3");
    }

    /// `zend_persist_zval` keeps the form of the array: a list its holes and
    /// both its next index.
    #[test]
    fn immutable_persistent_keeps_the_layout() {
        let mut t = HashTable::new();
        for i in 0..5 {
            t.push(Value::Int(i)).unwrap();
        }
        t.remove(&ArrayKey::Int(1));
        t.remove(&ArrayKey::Int(4));
        let imm = ZArray::from_table(t).to_immutable_persistent().unwrap();
        assert!(imm.is_packed() && !imm.is_without_holes());
        assert_eq!((show(&imm).as_str(), imm.next_index()), ("0=0 2=2 3=3", 5));
    }

    /// An array C makes with `zend_new_array_singleton()` starts at size 1:
    /// a first key other than 0 makes it a hash.
    #[test]
    fn singleton_arrays_are_lists_only_from_zero() {
        for (keys, list) in [
            (&[0][..], true),
            (&[0, 1, 2, 3], true),
            (&[1], false),
            (&[3], false),
            (&[0, 5], false),
            (&[0, 1, 3], true),
        ] {
            let mut one_by_one = HashTable::new();
            let mut at_once = HashTable::new();
            for &k in keys {
                one_by_one.singleton_key(k);
                one_by_one.insert(k, Value::Null);
                at_once.insert(k, Value::Null);
            }
            at_once.settle_singleton();
            assert_eq!(one_by_one.is_packed(), list, "{keys:?}");
            assert_eq!(at_once.is_packed(), list, "{keys:?}");
            assert_eq!(at_once, one_by_one);
        }
    }

    /// The arrays of a kept script are listed, nested ones too, and freed
    /// together; those made to last are not.
    #[test]
    fn kept_arrays_are_freed_together() {
        // (Freeing clears the side-index of every thread.)
        let _guard = TEST_SIDE_INDEX_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(kept_array_count(), 0);
        let inner = ZArray::from_values([Value::Int(1), Value::Str(ZStr::from("a longer text"))]);
        let list = ZArray::from_values([Value::Array(inner), Value::Int(3)]);
        let lasts = list.to_immutable_persistent().expect("literal");
        assert_eq!(kept_array_count(), 0);
        let kept = list.to_immutable_kept().expect("literal");
        assert_eq!(kept_array_count(), 2);
        assert!(kept_array_bytes() >= 2 * (48 + 8 + 2 * 16));
        // (Kept already: nothing new.)
        assert!(ZArray::ptr_eq(
            &kept.to_immutable_kept().expect("it"),
            &kept
        ));
        assert_eq!(kept_array_count(), 2);
        assert_eq!(kept.table(), lasts.table());
        // (Those of a later one alone.)
        let bytes = kept_array_bytes();
        let later = ZArray::from_values([Value::Int(4)]).to_immutable_kept();
        assert!(kept_array_count() == 3 && kept_array_bytes() > bytes);
        // SAFETY: `later` is only dropped after this.
        unsafe { free_kept_arrays(2) };
        drop(later);
        assert_eq!((kept_array_count(), kept_array_bytes()), (2, bytes));
        // (The first ones without a later one.)
        let later = ZArray::from_values([Value::Int(4)]).to_immutable_kept();
        // SAFETY: `kept` is only dropped after this.
        unsafe { free_first_kept_arrays(2) };
        drop(kept);
        assert_eq!(kept_array_count(), 1);
        assert_eq!(later.as_ref().map(|a| a.len()), Some(1));
        // SAFETY: `later` is only dropped after this.
        unsafe { free_kept_arrays(0) };
        drop(later);
        assert_eq!((kept_array_count(), kept_array_bytes()), (0, 0));
        assert_eq!(lasts.len(), 2);
    }

    /// `in_array()` and `array_search()` know a literal array by its address,
    /// its length and its first and last element: another array that comes to
    /// lie where one of a script given up was is not answered for by its index.
    #[test]
    fn the_side_index_goes_with_a_kept_array() {
        fn list(middle: &str) -> ZArray {
            let of = |i| match i {
                5 => ZStr::from(middle),
                _ => ZStr::from(format!("side_index_{i}")),
            };
            let list = ZArray::from_values((0..12).map(|i| Value::Str(of(i))));
            list.to_immutable_kept().expect("a literal")
        }
        fn indexes() -> usize {
            let cache = SIDE_INDEX_PTR.with(Cell::get);
            assert!(!cache.is_null());
            // SAFETY: this thread's live cache, which nothing else borrows.
            let slots = unsafe { &(*cache).slots };
            slots.iter().filter(|s| s.index.is_some()).count()
        }
        let _guard = TEST_SIDE_INDEX_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(kept_array_count(), 0);
        let mut seen = Vec::new();
        let mut again = 0;
        for round in 0..20 {
            let middle = |round: usize| format!("side_{round}");
            let a = list(&middle(round));
            again += usize::from(seen.contains(&a.addr()));
            seen.push(a.addr());
            for old in 0..=round {
                let (text, here) = (ZStr::from(middle(old)), old == round);
                let key = here.then_some(Value::Int(5));
                assert_eq!(a.contains_str_strict(&text), Some(here));
                assert_eq!(a.contains_text_loose(&text), Some(here));
                assert_eq!(a.find_str_strict(&text), Some(key));
            }
            assert!(indexes() > 0);
            // SAFETY: `a` is only dropped after this.
            unsafe {
                if round % 3 == 0 {
                    free_first_kept_arrays(1);
                } else {
                    free_kept_arrays(0);
                }
            }
            drop(a);
        }
        assert_eq!(indexes(), 0);
        // (With glibc's `malloc()` nearly every one lies where the last was.)
        if cfg!(all(target_os = "linux", target_env = "gnu")) {
            assert!(again > 0);
        }
    }
}
