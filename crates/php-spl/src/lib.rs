// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! PHP's Standard PHP Library (`ext/spl`) for phprust.
//!
//! The crate implements the internal state and the methods of every SPL
//! class, the SPL object handlers, the exception hierarchy and the `spl_*`
//! / `iterator_*` / `class_*` functions, on top of `php-runtime` values.
//! User code (overridden methods, callbacks, `__toString`, foreign
//! iterators) is reached through the [`SplHost`] trait, which the VM
//! implements once.
//!
//! # Integration
//!
//! * Register the classes described by [`classes::class_table`] (names,
//!   parents, interfaces, constants, method signatures).
//! * When instantiating a class whose nearest SPL ancestor is `base`, store
//!   [`object::create_state`]`(base)` with the object and return it from
//!   [`SplHost::spl_state`].
//! * Route every call of an internal SPL method to [`call_method`] with the
//!   declaring class, and every SPL function to [`call_function`].
//! * Consult [`handlers`] for dimension access, `count()`, property tables,
//!   debug info, comparison, cloning and native `foreach` iteration.
//!
//! # Re-entrancy
//!
//! State lives in an [`object::SplObject`] (a `RefCell`) that SPL borrows
//! only briefly; it never holds a borrow while calling into the host, so
//! user callbacks may use the same object again (PHP's own guards such as
//! "Heap cannot be changed when it is already being modified." apply).

#![forbid(unsafe_code)]

pub mod args;
pub mod array;
pub mod classes;
pub mod directory;
pub mod dllist;
pub mod exceptions;
pub mod fixedarray;
pub mod functions;
pub mod handlers;
pub mod heap;
pub mod host;
pub mod iter;
pub mod iterators;
pub mod object;
pub mod observer;
pub mod serial;
pub mod util;

pub use host::{
    ClassInfo, Held, HostIterator, MethodIterator, NativeOp, ObjectIterator, QuickHint, QuickStep,
    SplHost,
};
pub use object::{create_state, SplObject, SplState};
pub use util::DimKind;

/// A method without arguments that reads the object's state and nothing
/// else (no user override, no callback, no error when it answers), chosen
/// once per method by [`quick_reader`] and answered by [`quick_read`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuickRead {
    /// `SplDoublyLinkedList::top()`.
    ListTop,
    /// `SplDoublyLinkedList::bottom()`.
    ListBottom,
    /// `SplDoublyLinkedList::count()`.
    ListCount,
    /// `SplDoublyLinkedList::isEmpty()` (when `count()` is native).
    ListIsEmpty,
    /// `SplDoublyLinkedList::valid()`.
    ListValid,
    /// `SplDoublyLinkedList::current()`.
    ListCurrent,
    /// `SplDoublyLinkedList::key()`.
    ListKey,
    /// `SplFixedArray::getSize()` and `count()`.
    FixedSize,
    /// `SplObjectStorage::count()` (its `$mode` not passed).
    StorageCount,
    /// `SplObjectStorage::valid()`.
    StorageValid,
    /// `SplObjectStorage::current()` when valid.
    StorageCurrent,
    /// `SplObjectStorage::key()`.
    StorageKey,
    /// `ArrayObject::count()` / `ArrayIterator::count()` over an array of
    /// its own.
    ArrayCount,
    /// `ArrayObject::getArrayCopy()` / `ArrayIterator::getArrayCopy()` over
    /// an array of its own.
    ArrayCopy,
    /// `ArrayIterator::current()` at an iterator already attached.
    ArrayCurrent,
    /// `ArrayIterator::key()` likewise.
    ArrayKey,
    /// `ArrayIterator::valid()` likewise.
    ArrayValid,
    /// `IteratorIterator::current()` of a constructed iterator
    /// (`FilterIterator` & co. inherit it, and the next three).
    DualCurrent,
    /// `IteratorIterator::key()` likewise.
    DualKey,
    /// `IteratorIterator::valid()` likewise.
    DualValid,
    /// `IteratorIterator::getInnerIterator()` likewise.
    DualInner,
    /// `LimitIterator::valid()` and `CachingIterator::valid()`.
    DualValidOwn,
    /// `RecursiveDirectoryIterator::hasChildren()` of an entry whose type
    /// reading the directory gave.
    DirHasChildren,
    /// `SplFileInfo::getPathname()` and `__toString()`.
    FilePathname,
    /// `SplFileInfo::getFilename()`.
    FileFilename,
    /// `SplFileInfo::getPath()`.
    FilePath,
    /// `SplFileInfo::getExtension()`.
    FileExtension,
    /// `DirectoryIterator::getFilename()` and `__toString()`.
    DirEntryName,
    /// `DirectoryIterator::isDot()`.
    DirIsDot,
    /// `SplFileInfo::isDir()` of a plain file's absolute path.
    FileIsDir,
    /// `SplFileInfo::isFile()` likewise.
    FileIsFile,
    /// `DirectoryIterator::key()`.
    DirIndex,
    /// `DirectoryIterator::valid()`.
    DirValid,
    /// `FilesystemIterator::key()`.
    DirKey,
    /// `RecursiveDirectoryIterator::getSubPath()`.
    DirSubPath,
}

impl QuickRead {
    /// The method this read hands part of its work to when a user subclass
    /// overrides it (`SplDoublyLinkedList::isEmpty()` dispatches through a
    /// subclass's `count()`): the quick read stands only while that method is
    /// native, which is the caller's to check.
    #[must_use]
    pub fn native_method(self) -> Option<&'static str> {
        match self {
            QuickRead::ListIsEmpty => Some("count"),
            _ => None,
        }
    }
}

/// The [`QuickRead`] of method `method` (as declared) of SPL class
/// `class` (the declaring one), if it is one.
#[must_use]
pub fn quick_reader(class: &str, method: &str) -> Option<QuickRead> {
    match (class, method) {
        ("ArrayIterator", "current") => Some(QuickRead::ArrayCurrent),
        ("ArrayIterator", "key") => Some(QuickRead::ArrayKey),
        ("ArrayIterator", "valid") => Some(QuickRead::ArrayValid),
        ("IteratorIterator", "current") => Some(QuickRead::DualCurrent),
        ("IteratorIterator", "key") => Some(QuickRead::DualKey),
        ("IteratorIterator" | "AppendIterator", "valid") => Some(QuickRead::DualValid),
        ("LimitIterator" | "CachingIterator", "valid") => Some(QuickRead::DualValidOwn),
        ("IteratorIterator", "getInnerIterator") => Some(QuickRead::DualInner),
        ("RecursiveDirectoryIterator", "hasChildren") => Some(QuickRead::DirHasChildren),
        ("SplFileInfo", "getPathname" | "__toString") => Some(QuickRead::FilePathname),
        ("SplFileInfo", "getFilename") => Some(QuickRead::FileFilename),
        ("SplFileInfo", "getPath") => Some(QuickRead::FilePath),
        ("SplFileInfo", "getExtension") => Some(QuickRead::FileExtension),
        ("SplFileInfo", "isDir") => Some(QuickRead::FileIsDir),
        ("SplFileInfo", "isFile") => Some(QuickRead::FileIsFile),
        ("DirectoryIterator", "getFilename" | "__toString") => Some(QuickRead::DirEntryName),
        ("DirectoryIterator", "isDot") => Some(QuickRead::DirIsDot),
        ("DirectoryIterator", "key") => Some(QuickRead::DirIndex),
        ("DirectoryIterator", "valid") => Some(QuickRead::DirValid),
        ("FilesystemIterator", "key") => Some(QuickRead::DirKey),
        ("RecursiveDirectoryIterator", "getSubPath") => Some(QuickRead::DirSubPath),
        ("SplDoublyLinkedList", "top") => Some(QuickRead::ListTop),
        ("SplDoublyLinkedList", "bottom") => Some(QuickRead::ListBottom),
        ("SplDoublyLinkedList", "count") => Some(QuickRead::ListCount),
        ("SplDoublyLinkedList", "isEmpty") => Some(QuickRead::ListIsEmpty),
        ("SplDoublyLinkedList", "valid") => Some(QuickRead::ListValid),
        ("SplDoublyLinkedList", "current") => Some(QuickRead::ListCurrent),
        ("SplDoublyLinkedList", "key") => Some(QuickRead::ListKey),
        ("SplFixedArray", "getSize" | "count") => Some(QuickRead::FixedSize),
        ("SplObjectStorage", "count") => Some(QuickRead::StorageCount),
        ("SplObjectStorage", "valid") => Some(QuickRead::StorageValid),
        ("SplObjectStorage", "current") => Some(QuickRead::StorageCurrent),
        ("SplObjectStorage", "key") => Some(QuickRead::StorageKey),
        ("ArrayObject" | "ArrayIterator", "count") => Some(QuickRead::ArrayCount),
        ("ArrayObject" | "ArrayIterator", "getArrayCopy") => Some(QuickRead::ArrayCopy),
        _ => None,
    }
}

/// What the [`QuickRead`] method returns for the object of state `st`
/// called without arguments, as [`call_method_canonical`] would; `None`
/// where that call would do more (throw, find another state): the caller
/// then makes it.
#[must_use]
pub fn quick_read(st: &SplObject, q: QuickRead) -> Option<Value> {
    match q {
        QuickRead::ListTop => dllist::quick_peek(st, true),
        QuickRead::ListBottom => dllist::quick_peek(st, false),
        QuickRead::ListCount => dllist::quick_count(st),
        QuickRead::ListIsEmpty => dllist::quick_is_empty(st),
        QuickRead::ListValid => dllist::quick_valid(st),
        QuickRead::ListCurrent => dllist::quick_current(st),
        QuickRead::ListKey => dllist::quick_key(st),
        QuickRead::FixedSize => fixedarray::quick_size(st),
        QuickRead::StorageCount => observer::quick_count(st),
        QuickRead::StorageValid => observer::quick_valid(st),
        QuickRead::StorageCurrent => observer::quick_current(st),
        QuickRead::StorageKey => observer::quick_key(st),
        QuickRead::ArrayCount => array::quick_count(st),
        QuickRead::ArrayCopy => array::quick_copy(st),
        QuickRead::ArrayCurrent => {
            array::quick_at(st, |ht, p| ht.at(p).map_or(Value::Null, |(_, v)| v.deref()))
        }
        QuickRead::ArrayKey => array::quick_at(st, |ht, p| {
            ht.at(p).map_or(Value::Null, |(k, _)| k.to_value())
        }),
        QuickRead::ArrayValid => array::quick_at(st, |ht, p| Value::Bool(ht.at(p).is_some())),
        QuickRead::DualCurrent => iterators::dual_read(st, iterators::DualRead::Current),
        QuickRead::DualKey => iterators::dual_read(st, iterators::DualRead::Key),
        QuickRead::DualValid => iterators::dual_read(st, iterators::DualRead::Valid),
        QuickRead::DualInner => iterators::dual_read(st, iterators::DualRead::Inner),
        QuickRead::DualValidOwn => iterators::dual_read(st, iterators::DualRead::ValidOwn),
        QuickRead::DirHasChildren => directory::quick_has_children(st),
        QuickRead::FilePathname => directory::quick_pathname(st),
        QuickRead::FileFilename => directory::quick_read(st, directory::FileRead::Filename),
        QuickRead::FilePath => directory::quick_read(st, directory::FileRead::Path),
        QuickRead::FileExtension => directory::quick_read(st, directory::FileRead::Extension),
        QuickRead::FileIsDir => directory::quick_is(st, php_streams::filestat::FsType::IsDir),
        QuickRead::FileIsFile => directory::quick_is(st, php_streams::filestat::FsType::IsFile),
        QuickRead::DirEntryName => directory::quick_read(st, directory::FileRead::EntryName),
        QuickRead::DirIsDot => directory::quick_read(st, directory::FileRead::IsDot),
        QuickRead::DirIndex => directory::quick_read(st, directory::FileRead::Index),
        QuickRead::DirValid => directory::quick_read(st, directory::FileRead::Valid),
        QuickRead::DirKey => directory::quick_read(st, directory::FileRead::Key),
        QuickRead::DirSubPath => directory::quick_read(st, directory::FileRead::SubPath),
    }
}

/// What a state-only `isset`, `empty` or `offsetExists()` asks
/// ([`SplObject::quick_has`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuickHas {
    /// `offsetExists()`: the element is there, whatever it holds.
    Exists,
    /// `isset($o[$k])`: there and not null.
    Isset,
    /// `!empty($o[$k])`: there and true.
    NotEmpty,
}

/// Whether `v` is true, where finding out needs no host: null, booleans,
/// numbers (NaN warns), strings and arrays; `None` for the rest (an
/// object may convert through a handler).
pub(crate) fn plain_truth(v: &Value) -> Option<bool> {
    match v.kind() {
        php_runtime::Kind::Null => Some(false),
        php_runtime::Kind::Bool(b) => Some(*b),
        php_runtime::Kind::Int(n) => Some(*n != 0),
        php_runtime::Kind::Float(f) if !f.is_nan() => Some(*f != 0.0),
        php_runtime::Kind::Str(s) => {
            let b = s.as_bytes();
            Some(!(b.is_empty() || b == b"0"))
        }
        php_runtime::Kind::Array(a) => Some(!a.is_empty()),
        _ => None,
    }
}

/// A method the object's state alone carries out for a call with plain
/// arguments ([`quick_call`]): what the general handler does when the
/// call needs no host (no diagnostic, no exception, no user code).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuickCall {
    /// `ArrayObject::offsetGet()`, `ArrayIterator::offsetGet()`.
    ArrayGet,
    /// `offsetSet()` of the same.
    ArraySet,
    /// `offsetExists()` of the same.
    ArrayExists,
    /// `offsetUnset()` of the same.
    ArrayUnset,
    /// `append()` of the same.
    ArrayAppend,
    /// `ArrayIterator::next()`.
    ArrayNext,
    /// `ArrayIterator::rewind()`.
    ArrayRewind,
    /// `ArrayObject::__construct()`, `ArrayIterator::__construct()`.
    ArrayConstruct,
    /// `IteratorIterator::next()`.
    DualNext,
    /// `IteratorIterator::rewind()`.
    DualRewind,
    /// `LimitIterator::next()`.
    LimitNext,
    /// `LimitIterator::rewind()`.
    LimitRewind,
    /// `CachingIterator::next()`.
    CachingNext,
    /// `CachingIterator::rewind()`.
    CachingRewind,
    /// `InfiniteIterator::next()`.
    InfiniteNext,
    /// `NoRewindIterator::next()`.
    NoRewindNext,
    /// `AppendIterator::next()`.
    AppendNext,
    /// `DirectoryIterator::next()`.
    DirNext,
    /// `DirectoryIterator::rewind()`.
    DirRewind,
    /// `FilesystemIterator::rewind()`.
    TreeRewind,
    /// `RecursiveDirectoryIterator::hasChildren()` told about links.
    DirHasChildren,
    /// `SplFileInfo::__construct()`.
    FileConstruct,
    /// `SplFixedArray::offsetGet()`.
    FixedGet,
    /// `SplFixedArray::offsetSet()`.
    FixedSet,
    /// `SplFixedArray::offsetExists()`.
    FixedExists,
    /// `SplFixedArray::offsetUnset()`.
    FixedUnset,
    /// `SplDoublyLinkedList::push()`, `SplQueue::enqueue()`.
    ListPush,
    /// `SplDoublyLinkedList::unshift()`.
    ListUnshift,
    /// `SplDoublyLinkedList::pop()`.
    ListPop,
    /// `SplDoublyLinkedList::shift()`, `SplQueue::dequeue()`.
    ListShift,
    /// `SplDoublyLinkedList::rewind()`.
    ListRewind,
    /// `SplDoublyLinkedList::next()`.
    ListNext,
    /// `SplDoublyLinkedList::offsetGet()`.
    ListGet,
    /// `SplDoublyLinkedList::offsetSet()`.
    ListSet,
    /// `SplDoublyLinkedList::offsetExists()`.
    ListExists,
    /// `SplDoublyLinkedList::offsetUnset()`.
    ListUnset,
    /// `SplHeap::insert()`.
    HeapInsert,
    /// `SplHeap::extract()`.
    HeapExtract,
    /// `SplPriorityQueue::insert()`.
    QueueInsert,
    /// `SplPriorityQueue::extract()`.
    QueueExtract,
    /// `SplHeap::isEmpty()`, `SplPriorityQueue::isEmpty()`.
    HeapEmpty,
    /// `valid()` of the same.
    HeapValid,
    /// `count()` of the same.
    HeapCount,
    /// `top()` and `current()` of the same.
    HeapTop,
    /// `SplObjectStorage::offsetGet()`.
    StorageGet,
    /// `SplObjectStorage::offsetExists()`.
    StorageExists,
    /// `SplObjectStorage::offsetSet()`.
    StorageSet,
    /// `SplObjectStorage::offsetUnset()`.
    StorageUnset,
    /// `SplObjectStorage::rewind()`.
    StorageRewind,
    /// `SplObjectStorage::next()`.
    StorageNext,
}

impl QuickCall {
    /// The method the call hands part of its work to when a subclass
    /// declares it in user code (`append()` assigns through
    /// `offsetSet()`, a heap orders by `compare()`, a storage keys by
    /// `getHash()`): the quick call stands only while that method is the
    /// class's own, which is the caller's to see to.
    #[must_use]
    pub fn native_method(self) -> Option<&'static str> {
        match self {
            QuickCall::ArrayAppend => Some("offsetSet"),
            QuickCall::HeapInsert
            | QuickCall::HeapExtract
            | QuickCall::QueueInsert
            | QuickCall::QueueExtract => Some("compare"),
            QuickCall::StorageGet
            | QuickCall::StorageExists
            | QuickCall::StorageSet
            | QuickCall::StorageUnset => Some("getHash"),
            _ => None,
        }
    }
}

/// The [`QuickCall`] of method `method` (as declared) of SPL class
/// `class` (the declaring one), if it is one.
#[must_use]
pub fn quick_caller(class: &str, method: &str) -> Option<QuickCall> {
    Some(match (class, method) {
        ("ArrayObject" | "ArrayIterator", "offsetGet") => QuickCall::ArrayGet,
        ("ArrayObject" | "ArrayIterator", "offsetSet") => QuickCall::ArraySet,
        ("ArrayObject" | "ArrayIterator", "offsetExists") => QuickCall::ArrayExists,
        ("ArrayObject" | "ArrayIterator", "offsetUnset") => QuickCall::ArrayUnset,
        ("ArrayObject" | "ArrayIterator", "append") => QuickCall::ArrayAppend,
        ("ArrayIterator", "next") => QuickCall::ArrayNext,
        ("ArrayIterator", "rewind") => QuickCall::ArrayRewind,
        ("ArrayObject" | "ArrayIterator", "__construct") => QuickCall::ArrayConstruct,
        ("IteratorIterator", "next") => QuickCall::DualNext,
        ("IteratorIterator", "rewind") => QuickCall::DualRewind,
        ("LimitIterator", "next") => QuickCall::LimitNext,
        ("LimitIterator", "rewind") => QuickCall::LimitRewind,
        ("CachingIterator", "next") => QuickCall::CachingNext,
        ("CachingIterator", "rewind") => QuickCall::CachingRewind,
        ("InfiniteIterator", "next") => QuickCall::InfiniteNext,
        ("NoRewindIterator", "next") => QuickCall::NoRewindNext,
        ("AppendIterator", "next") => QuickCall::AppendNext,
        ("DirectoryIterator", "next") => QuickCall::DirNext,
        ("DirectoryIterator", "rewind") => QuickCall::DirRewind,
        ("FilesystemIterator", "rewind") => QuickCall::TreeRewind,
        ("RecursiveDirectoryIterator", "hasChildren") => QuickCall::DirHasChildren,
        ("SplFileInfo", "__construct") => QuickCall::FileConstruct,
        ("SplFixedArray", "offsetGet") => QuickCall::FixedGet,
        ("SplFixedArray", "offsetSet") => QuickCall::FixedSet,
        ("SplFixedArray", "offsetExists") => QuickCall::FixedExists,
        ("SplFixedArray", "offsetUnset") => QuickCall::FixedUnset,
        ("SplDoublyLinkedList", "push") | ("SplQueue", "enqueue") => QuickCall::ListPush,
        ("SplDoublyLinkedList", "unshift") => QuickCall::ListUnshift,
        ("SplDoublyLinkedList", "pop") => QuickCall::ListPop,
        ("SplDoublyLinkedList", "shift") | ("SplQueue", "dequeue") => QuickCall::ListShift,
        ("SplDoublyLinkedList", "rewind") => QuickCall::ListRewind,
        ("SplDoublyLinkedList", "next") => QuickCall::ListNext,
        ("SplDoublyLinkedList", "offsetGet") => QuickCall::ListGet,
        ("SplDoublyLinkedList", "offsetSet") => QuickCall::ListSet,
        ("SplDoublyLinkedList", "offsetExists") => QuickCall::ListExists,
        ("SplDoublyLinkedList", "offsetUnset") => QuickCall::ListUnset,
        ("SplHeap", "insert") => QuickCall::HeapInsert,
        ("SplHeap", "extract") => QuickCall::HeapExtract,
        ("SplPriorityQueue", "insert") => QuickCall::QueueInsert,
        ("SplPriorityQueue", "extract") => QuickCall::QueueExtract,
        ("SplHeap" | "SplPriorityQueue", "isEmpty") => QuickCall::HeapEmpty,
        ("SplHeap" | "SplPriorityQueue", "valid") => QuickCall::HeapValid,
        ("SplHeap" | "SplPriorityQueue", "count") => QuickCall::HeapCount,
        ("SplHeap" | "SplPriorityQueue", "top" | "current") => QuickCall::HeapTop,
        ("SplObjectStorage", "offsetGet") => QuickCall::StorageGet,
        ("SplObjectStorage", "offsetExists") => QuickCall::StorageExists,
        ("SplObjectStorage", "offsetSet") => QuickCall::StorageSet,
        ("SplObjectStorage", "offsetUnset") => QuickCall::StorageUnset,
        ("SplObjectStorage", "rewind") => QuickCall::StorageRewind,
        ("SplObjectStorage", "next") => QuickCall::StorageNext,
        _ => return None,
    })
}

/// [`iterators::quick_move`] as a call's answer.
fn dual_move(st: &SplObject, what: iterators::DualMove) -> Option<Value> {
    iterators::quick_move(st, what).then_some(Value::Null)
}

/// Carries out the [`QuickCall`] method on the object of state `st` with
/// the arguments as passed, and returns what the call returns, as
/// [`call_method_named`] would; `None` where that call would do more
/// (other arguments, a diagnostic, an exception, another kind of
/// storage): nothing was done then, and the caller makes the call.
#[inline]
#[must_use]
pub fn quick_call(st: &SplObject, q: QuickCall, args: &[Value]) -> Option<Value> {
    match (q, args) {
        (QuickCall::ArrayGet | QuickCall::FixedGet, [k]) => {
            st.quick_dimension_read(k).filter(|v| !v.is_reference())
        }
        (QuickCall::ArraySet | QuickCall::FixedSet, [k, v]) => {
            st.quick_dimension_write(Some(k), v).then_some(Value::Null)
        }
        (QuickCall::ArrayUnset, [k]) => array::quick_unset(st, k),
        (QuickCall::FixedUnset, [k]) => fixedarray::quick_unset(st, k),
        (QuickCall::ArrayAppend, [v]) => st.quick_dimension_write(None, v).then_some(Value::Null),
        (QuickCall::ArrayExists | QuickCall::FixedExists, [k]) => {
            st.quick_has(k, QuickHas::Exists).map(Value::Bool)
        }
        (QuickCall::ArrayNext, []) => array::quick_step(st, false),
        (QuickCall::ArrayRewind, []) => array::quick_step(st, true),
        (QuickCall::DualNext, []) => dual_move(st, iterators::DualMove::Next),
        (QuickCall::DualRewind, []) => dual_move(st, iterators::DualMove::Rewind),
        (QuickCall::LimitNext, []) => dual_move(st, iterators::DualMove::LimitNext),
        (QuickCall::LimitRewind, []) => dual_move(st, iterators::DualMove::LimitRewind),
        (QuickCall::CachingNext, []) => dual_move(st, iterators::DualMove::CachingNext),
        (QuickCall::CachingRewind, []) => dual_move(st, iterators::DualMove::CachingRewind),
        (QuickCall::InfiniteNext, []) => dual_move(st, iterators::DualMove::InfiniteNext),
        (QuickCall::NoRewindNext, []) => dual_move(st, iterators::DualMove::NoRewindNext),
        (QuickCall::AppendNext, []) => dual_move(st, iterators::DualMove::AppendNext),
        (QuickCall::DirNext, []) => directory::quick_move(st, false, true).then_some(Value::Null),
        (QuickCall::DirRewind, []) => directory::quick_move(st, true, false).then_some(Value::Null),
        (QuickCall::TreeRewind, []) => directory::quick_move(st, true, true).then_some(Value::Null),
        (QuickCall::DirHasChildren, [links]) if links.as_bool().is_some() => {
            directory::quick_has_children(st)
        }
        (QuickCall::FileConstruct, [name]) => directory::quick_construct(st, name),
        (QuickCall::ArrayConstruct, [array]) => array::quick_construct(st, array),
        (QuickCall::ListPush, [v]) => dllist::quick_add(st, true, v),
        (QuickCall::ListUnshift, [v]) => dllist::quick_add(st, false, v),
        (QuickCall::ListPop, []) => dllist::quick_take(st, true),
        (QuickCall::ListShift, []) => dllist::quick_take(st, false),
        (QuickCall::ListRewind, []) => dllist::quick_rewind(st),
        (QuickCall::ListNext, []) => dllist::quick_next(st),
        (QuickCall::ListGet, [k]) => dllist::quick_get(st, k),
        (QuickCall::ListSet, [k, v]) => dllist::quick_set(st, k, v),
        (QuickCall::ListExists, [k]) => dllist::quick_exists(st, k),
        (QuickCall::ListUnset, [k]) => dllist::quick_unset(st, k),
        (QuickCall::HeapInsert, [v]) => heap::quick_insert(st, v, None),
        (QuickCall::QueueInsert, [v, p]) => heap::quick_insert(st, v, Some(p)),
        (QuickCall::HeapExtract, []) => heap::quick_extract(st, false),
        (QuickCall::QueueExtract, []) => heap::quick_extract(st, true),
        (QuickCall::HeapEmpty, []) => heap::quick_count(st).map(|n| Value::Bool(n == 0)),
        (QuickCall::HeapValid, []) => heap::quick_count(st).map(|n| Value::Bool(n != 0)),
        (QuickCall::HeapCount, []) => heap::quick_count(st).map(Value::Int),
        (QuickCall::HeapTop, []) => heap::quick_top(st),
        (QuickCall::StorageGet, [o]) => observer::quick_get(st, o),
        (QuickCall::StorageExists, [o]) => {
            observer::quick_has(st, o, QuickHas::Exists).map(Value::Bool)
        }
        (QuickCall::StorageSet, [o]) => observer::quick_set(st, o, None),
        (QuickCall::StorageSet, [o, inf]) => observer::quick_set(st, o, Some(inf)),
        (QuickCall::StorageUnset, [o]) => observer::quick_unset(st, o),
        (QuickCall::StorageRewind, []) => observer::quick_rewind(st),
        (QuickCall::StorageNext, []) => observer::quick_next(st),
        _ => None,
    }
}

use php_runtime::{Obj, RtResult, RuntimeError, Value};

/// Calls the internal implementation of `class::method` (the declaring SPL
/// class and the method name, any case). `this` is `None` for static
/// methods.
pub fn call_method(
    host: &mut dyn SplHost,
    class: &str,
    method: &str,
    this: Option<&Obj>,
    args: &[Value],
) -> RtResult<Value> {
    // Lower-cased in buffers on the stack: this runs for every SPL method
    // call (each step of a `foreach` over an SPL iterator makes several),
    // and two `String`s a call were two allocations.
    let mut mbuf = [0u8; 64];
    let mut cbuf = [0u8; 64];
    let m_owned;
    let m: &str = if let Some(m) = lower_in(&mut mbuf, method) {
        m
    } else {
        m_owned = method.to_ascii_lowercase();
        &m_owned
    };
    let c_owned;
    let lc_class: &str = if let Some(c) = lower_in(&mut cbuf, class) {
        c
    } else {
        c_owned = class.to_ascii_lowercase();
        &c_owned
    };
    let r = match lc_class {
        "splfixedarray" => fixedarray::call(host, m, this, args),
        "splheap" => heap::call(host, "SplHeap", m, this, args),
        "splminheap" => heap::call(host, "SplMinHeap", m, this, args),
        "splmaxheap" => heap::call(host, "SplMaxHeap", m, this, args),
        "splpriorityqueue" => heap::call(host, "SplPriorityQueue", m, this, args),
        "spldoublylinkedlist" => dllist::call(host, "SplDoublyLinkedList", m, this, args),
        "splqueue" => dllist::call(host, "SplQueue", m, this, args),
        "splobjectstorage" => observer::call(host, "SplObjectStorage", m, this, args),
        "multipleiterator" => observer::call(host, "MultipleIterator", m, this, args),
        "arrayobject" => array::call(host, "ArrayObject", m, None, this, args),
        "arrayiterator" => array::call(host, "ArrayIterator", m, None, this, args),
        "recursivearrayiterator" => {
            array::call(host, "RecursiveArrayIterator", m, None, this, args)
        }
        lc => match classes::canonical_name(lc) {
            Some(c) if directory::is_file_class(c) => directory::call(host, c, m, None, this, args),
            Some(c) => iterators::call(host, c, m, this, args),
            None => None,
        },
    };
    r.unwrap_or_else(|| {
        Err(RuntimeError::Error(format!(
            "Call to undefined method {class}::{method}()"
        )))
    })
}

/// [`call_method`] of a method `php-ext-spl` registered: `class` is the
/// declaring SPL class's canonical name and `method` the method's name as
/// declared, so neither is looked up again. (Every step of a `foreach`
/// over an SPL iterator calls several: the lookups by name were most of
/// each call.)
pub fn call_method_canonical(
    host: &mut dyn SplHost,
    class: &'static str,
    method: &'static str,
    this: Option<&Obj>,
    args: &[Value],
) -> RtResult<Value> {
    let mut buf = [0u8; 64];
    let lowered;
    let m: &str = if !method.bytes().any(|b| b.is_ascii_uppercase()) {
        method
    } else if let Some(m) = lower_in(&mut buf, method) {
        m
    } else {
        lowered = method.to_ascii_lowercase();
        &lowered
    };
    call_declared(host, class, m, method, None, this, args)
}

/// The names of a method `php-ext-spl` registered, each made once per
/// method and process ([`method_names`]) where every call lower-cased the
/// method's name and looked its declaration up again for the name an
/// argument error shows (~500 instructions of an
/// `ArrayObject::offsetGet()` call).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MethodNames {
    /// The declaring SPL class's canonical name.
    pub class: &'static str,
    /// The method's name as declared.
    pub method: &'static str,
    /// The method's name in lower case.
    pub lower: &'static str,
    /// `Class::method`, as an argument error names the function.
    pub func: &'static str,
}

/// The [`MethodNames`] of `method` as `class` declares it (both as
/// [`call_method_canonical`] takes them). They live for the process: one
/// set per method, however many threads ask.
///
/// # Panics
/// Never: a poisoned table is used as it is.
#[must_use]
pub fn method_names(class: &'static str, method: &'static str) -> &'static MethodNames {
    type Table = rustc_hash::FxHashMap<(usize, usize), &'static MethodNames>;
    static NAMES: std::sync::OnceLock<std::sync::Mutex<Table>> = std::sync::OnceLock::new();
    let mut table = NAMES
        .get_or_init(std::sync::Mutex::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // (The addresses of `'static` strings name their text for good.)
    let key = (class.as_ptr() as usize, method.as_ptr() as usize);
    if let Some(names) = table.get(&key).copied() {
        return names;
    }
    let lower: &'static str = if method.bytes().any(|b| b.is_ascii_uppercase()) {
        Box::leak(method.to_ascii_lowercase().into_boxed_str())
    } else {
        method
    };
    let names: &'static MethodNames = Box::leak(Box::new(MethodNames {
        class,
        method,
        lower,
        func: Box::leak(format!("{class}::{method}").into_boxed_str()),
    }));
    table.insert(key, names);
    names
}

/// [`call_method_canonical`] of a method whose [`MethodNames`] are made.
pub fn call_method_named(
    host: &mut dyn SplHost,
    names: &MethodNames,
    this: Option<&Obj>,
    args: &[Value],
) -> RtResult<Value> {
    call_declared(
        host,
        names.class,
        names.lower,
        names.method,
        Some(names.func),
        this,
        args,
    )
}

/// [`call_method_canonical`], the method's name lower-cased (`m`) and,
/// when its [`MethodNames`] are made, the name its argument errors show.
fn call_declared(
    host: &mut dyn SplHost,
    class: &'static str,
    m: &str,
    method: &'static str,
    func: Option<&'static str>,
    this: Option<&Obj>,
    args: &[Value],
) -> RtResult<Value> {
    let r = match class {
        "SplFixedArray" => fixedarray::call(host, m, this, args),
        "SplHeap" | "SplMinHeap" | "SplMaxHeap" | "SplPriorityQueue" => {
            heap::call(host, class, m, this, args)
        }
        "SplDoublyLinkedList" | "SplQueue" => dllist::call(host, class, m, this, args),
        "SplObjectStorage" | "MultipleIterator" => observer::call(host, class, m, this, args),
        "ArrayObject" | "ArrayIterator" | "RecursiveArrayIterator" => {
            array::call(host, class, m, func, this, args)
        }
        c if directory::is_file_class(c) => directory::call(host, c, m, func, this, args),
        c => Some(iterators::call_named(host, c, m, method, this, args)),
    };
    r.unwrap_or_else(|| {
        Err(RuntimeError::Error(format!(
            "Call to undefined method {class}::{method}()"
        )))
    })
}

/// `s` lower-cased into `buf`, or `None` when it does not fit.
fn lower_in<'b>(buf: &'b mut [u8; 64], s: &str) -> Option<&'b str> {
    let out = buf.get_mut(..s.len())?;
    out.copy_from_slice(s.as_bytes());
    out.make_ascii_lowercase();
    // ASCII lower-casing keeps UTF-8 valid.
    std::str::from_utf8(out).ok()
}

/// Calls an SPL function (`spl_object_id`, `iterator_to_array`, ...).
/// Returns `None` for names that are not SPL functions.
pub fn call_function(
    host: &mut dyn SplHost,
    name: &str,
    args: &[Value],
) -> Option<RtResult<Value>> {
    if name.bytes().any(|b| b.is_ascii_uppercase()) {
        functions::call(host, &name.to_ascii_lowercase(), args)
    } else {
        functions::call(host, name, args)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn quick_readers_are_the_state_only_methods() {
        use super::{quick_reader, QuickRead};
        let cases = [
            ("SplDoublyLinkedList", "top", Some(QuickRead::ListTop)),
            ("SplDoublyLinkedList", "bottom", Some(QuickRead::ListBottom)),
            ("SplDoublyLinkedList", "count", Some(QuickRead::ListCount)),
            (
                "SplDoublyLinkedList",
                "isEmpty",
                Some(QuickRead::ListIsEmpty),
            ),
            ("SplDoublyLinkedList", "valid", Some(QuickRead::ListValid)),
            (
                "SplDoublyLinkedList",
                "current",
                Some(QuickRead::ListCurrent),
            ),
            ("SplDoublyLinkedList", "key", Some(QuickRead::ListKey)),
            ("SplFixedArray", "getSize", Some(QuickRead::FixedSize)),
            ("SplFixedArray", "count", Some(QuickRead::FixedSize)),
            // SplQueue's own methods are only `enqueue`/`dequeue`; inherited
            // methods are asked about under `SplDoublyLinkedList`.
            ("SplQueue", "count", None),
            ("SplObjectStorage", "count", Some(QuickRead::StorageCount)),
            ("SplObjectStorage", "valid", Some(QuickRead::StorageValid)),
            (
                "SplObjectStorage",
                "current",
                Some(QuickRead::StorageCurrent),
            ),
            ("SplObjectStorage", "key", Some(QuickRead::StorageKey)),
            ("MultipleIterator", "count", None),
            ("ArrayObject", "count", Some(QuickRead::ArrayCount)),
            ("ArrayIterator", "count", Some(QuickRead::ArrayCount)),
            ("ArrayObject", "getArrayCopy", Some(QuickRead::ArrayCopy)),
            ("ArrayIterator", "getArrayCopy", Some(QuickRead::ArrayCopy)),
            ("ArrayIterator", "current", Some(QuickRead::ArrayCurrent)),
            ("SplFileInfo", "getPathname", Some(QuickRead::FilePathname)),
            ("SplFileInfo", "__toString", Some(QuickRead::FilePathname)),
            ("SplFileInfo", "getFilename", Some(QuickRead::FileFilename)),
            (
                "DirectoryIterator",
                "getFilename",
                Some(QuickRead::DirEntryName),
            ),
            (
                "DirectoryIterator",
                "__toString",
                Some(QuickRead::DirEntryName),
            ),
            ("SplFileObject", "__toString", None),
            ("ArrayIterator", "next", None),
            ("ArrayObject", "current", None),
            ("SplHeap", "top", None),
            ("SplDoublyLinkedList", "pop", None),
        ];
        for (cls, meth, expected) in cases {
            assert_eq!(quick_reader(cls, meth), expected, "{cls}::{meth}");
        }
        assert_eq!(QuickRead::ListIsEmpty.native_method(), Some("count"));
        assert_eq!(QuickRead::ListCount.native_method(), None);
        assert_eq!(QuickRead::FilePathname.native_method(), None);
    }

    #[test]
    fn quick_callers_are_the_declared_methods() {
        use super::{quick_caller, QuickCall};
        let cases = [
            ("ArrayObject", "offsetSet", Some(QuickCall::ArraySet)),
            ("ArrayObject", "offsetUnset", Some(QuickCall::ArrayUnset)),
            ("ArrayIterator", "offsetUnset", Some(QuickCall::ArrayUnset)),
            ("ArrayIterator", "offsetGet", Some(QuickCall::ArrayGet)),
            ("ArrayIterator", "next", Some(QuickCall::ArrayNext)),
            ("ArrayObject", "next", None),
            ("SplFixedArray", "offsetUnset", Some(QuickCall::FixedUnset)),
            // A method is asked about under the class that declares it.
            ("SplQueue", "enqueue", Some(QuickCall::ListPush)),
            ("SplQueue", "push", None),
            ("SplDoublyLinkedList", "rewind", Some(QuickCall::ListRewind)),
            ("SplDoublyLinkedList", "next", Some(QuickCall::ListNext)),
            ("SplDoublyLinkedList", "offsetGet", Some(QuickCall::ListGet)),
            ("SplDoublyLinkedList", "offsetSet", Some(QuickCall::ListSet)),
            (
                "SplDoublyLinkedList",
                "offsetExists",
                Some(QuickCall::ListExists),
            ),
            (
                "SplDoublyLinkedList",
                "offsetUnset",
                Some(QuickCall::ListUnset),
            ),
            ("SplHeap", "insert", Some(QuickCall::HeapInsert)),
            ("SplMinHeap", "insert", None),
            ("SplPriorityQueue", "extract", Some(QuickCall::QueueExtract)),
            ("SplObjectStorage", "offsetSet", Some(QuickCall::StorageSet)),
            (
                "SplObjectStorage",
                "offsetUnset",
                Some(QuickCall::StorageUnset),
            ),
            ("SplObjectStorage", "rewind", Some(QuickCall::StorageRewind)),
            ("SplObjectStorage", "next", Some(QuickCall::StorageNext)),
            // Deprecated PHP 8.5 aliases (`attach`/`detach`/`contains`) and
            // classes sharing a state (`MultipleIterator`) must stay out so
            // `E_DEPRECATED` and class-specific handlers still run.
            ("SplObjectStorage", "attach", None),
            ("SplObjectStorage", "detach", None),
            ("SplObjectStorage", "contains", None),
            ("MultipleIterator", "offsetExists", None),
            ("MultipleIterator", "rewind", None),
            ("SplDoublyLinkedList", "top", None),
        ];
        for (cls, meth, expected) in cases {
            assert_eq!(quick_caller(cls, meth), expected, "{cls}::{meth}");
        }
        assert_eq!(QuickCall::ArrayAppend.native_method(), Some("offsetSet"));
        assert_eq!(QuickCall::QueueInsert.native_method(), Some("compare"));
        assert_eq!(QuickCall::HeapExtract.native_method(), Some("compare"));
        assert_eq!(QuickCall::StorageGet.native_method(), Some("getHash"));
        assert_eq!(QuickCall::StorageSet.native_method(), Some("getHash"));
        assert_eq!(QuickCall::StorageUnset.native_method(), Some("getHash"));
        assert_eq!(QuickCall::StorageRewind.native_method(), None);
        assert_eq!(QuickCall::ListPop.native_method(), None);
        assert_eq!(QuickCall::ListUnset.native_method(), None);
        assert_eq!(QuickCall::ArraySet.native_method(), None);
        assert_eq!(QuickCall::ArrayUnset.native_method(), None);
    }

    #[test]
    fn quick_read_file_and_dir_info() {
        use super::{create_state, directory, quick_read, QuickRead};
        use php_runtime::{Value, ZStr};

        let fi = create_state("SplFileInfo").unwrap();
        // Uninitialized SplFileInfo bails so slow path handles error/empty string.
        assert_eq!(quick_read(&fi, QuickRead::FilePathname), None);
        assert_eq!(quick_read(&fi, QuickRead::FileFilename), None);
        fi.file(|f| {
            f.file_name = Some(ZStr::from("/var/log/app.log"));
            f.path = Some(ZStr::from("/var/log"));
        })
        .unwrap();
        assert_eq!(
            quick_read(&fi, QuickRead::FilePathname),
            Some(Value::from("/var/log/app.log"))
        );
        assert_eq!(
            quick_read(&fi, QuickRead::FileFilename),
            Some(Value::from("app.log"))
        );
        // Bare filename (empty path) returns file_name copy directly.
        fi.file(|f| {
            f.file_name = Some(ZStr::from("plain.txt"));
            f.path = Some(ZStr::empty());
        })
        .unwrap();
        assert_eq!(
            quick_read(&fi, QuickRead::FileFilename),
            Some(Value::from("plain.txt"))
        );
        // A DirectoryIterator without an open directory bails.
        let di = create_state("DirectoryIterator").unwrap();
        assert_eq!(quick_read(&di, QuickRead::DirEntryName), None);
        di.file(|f| {
            f.kind = directory::FsKind::Dir;
            f.file_name = Some(ZStr::from("/tmp/x"));
            f.entry = b"x".to_vec();
        })
        .unwrap();
        assert_eq!(quick_read(&di, QuickRead::DirEntryName), None);
    }

    #[test]
    fn quick_call_fixed_array_and_array_object() {
        use super::{array, create_state, quick_call, quick_read, QuickCall, QuickRead};
        use php_runtime::{Kind, Value, ZArray};

        // SplFixedArray: count & offsetUnset
        let fa = create_state("SplFixedArray").unwrap();
        fa.fixed(|f| {
            f.elements = vec![Value::Int(10), Value::Int(20)];
        })
        .unwrap();
        assert_eq!(quick_read(&fa, QuickRead::FixedSize), Some(Value::Int(2)));
        assert_eq!(
            quick_call(&fa, QuickCall::FixedUnset, &[Value::Int(0)]),
            Some(Value::Null)
        );
        assert_eq!(
            quick_call(&fa, QuickCall::FixedGet, &[Value::Int(0)]),
            Some(Value::Null)
        );
        assert_eq!(
            quick_call(&fa, QuickCall::FixedUnset, &[Value::Int(5)]),
            None
        );
        assert_eq!(
            quick_call(&fa, QuickCall::FixedUnset, &[Value::from("0")]),
            None
        );

        // ArrayObject: offsetSet, getArrayCopy (fresh refcount == 1 copy), offsetUnset
        let ao = create_state("ArrayObject").unwrap();
        ao.array(|a| {
            a.array = Value::Array(ZArray::from_values([Value::Int(10), Value::Int(20)]));
        })
        .unwrap();
        assert_eq!(
            quick_call(&ao, QuickCall::ArraySet, &[Value::from("k"), Value::Int(9)]),
            Some(Value::Null)
        );
        let copy = quick_read(&ao, QuickRead::ArrayCopy).expect("array copy");
        if let Kind::Array(z) = copy.kind() {
            assert_eq!(z.refcount(), 1);
            assert_eq!(z.len(), 3);
        } else {
            panic!("expected array");
        }
        assert_eq!(
            quick_call(&ao, QuickCall::ArrayUnset, &[Value::Int(0)]),
            Some(Value::Null)
        );
        assert_eq!(quick_read(&ao, QuickRead::ArrayCount), Some(Value::Int(2)));
        // Guard bailouts: non-int/str key, active sort, IS_SELF
        assert_eq!(quick_call(&ao, QuickCall::ArrayUnset, &[Value::Null]), None);
        ao.array(|a| a.apply_count = 1).unwrap();
        assert_eq!(
            quick_call(&ao, QuickCall::ArrayUnset, &[Value::Int(1)]),
            None
        );
        ao.array(|a| {
            a.apply_count = 0;
            a.flags |= array::IS_SELF;
        })
        .unwrap();
        assert_eq!(quick_read(&ao, QuickRead::ArrayCopy), None);
        assert_eq!(
            quick_call(&ao, QuickCall::ArrayUnset, &[Value::Int(1)]),
            None
        );
    }

    #[test]
    fn quick_read_and_call_object_storage() {
        use super::{create_state, quick_call, quick_read, QuickCall, QuickRead};
        use php_runtime::{Kind, Obj, PhpObject, PhpRef, Value, ZStr};
        use std::any::Any;

        struct HandleObj(u32);
        impl PhpObject for HandleObj {
            fn handle(&self) -> u32 {
                self.0
            }
            fn class_name(&self) -> ZStr {
                ZStr::from("stdClass")
            }
            fn as_any(&self) -> &dyn Any {
                self
            }
        }

        // SplObjectStorage: offsetSet (1 & 2 args), offsetUnset, rewind/valid/current/key/next
        let os = create_state("SplObjectStorage").unwrap();
        let o1 = Value::Object(Obj::new(HandleObj(1)));
        let o2 = Value::Object(Obj::new(HandleObj(2)));
        assert_eq!(
            quick_read(&os, QuickRead::StorageValid),
            Some(Value::Bool(false))
        );
        assert_eq!(quick_read(&os, QuickRead::StorageCurrent), None);
        assert_eq!(
            quick_call(&os, QuickCall::StorageSet, &[o1.clone(), Value::from("a")]),
            Some(Value::Null)
        );
        assert_eq!(
            quick_call(&os, QuickCall::StorageSet, std::slice::from_ref(&o2)),
            Some(Value::Null)
        );
        assert_eq!(
            quick_read(&os, QuickRead::StorageCount),
            Some(Value::Int(2))
        );
        assert_eq!(
            quick_call(&os, QuickCall::StorageGet, std::slice::from_ref(&o2)),
            Some(Value::Null)
        );
        assert_eq!(
            quick_call(&os, QuickCall::StorageRewind, &[]),
            Some(Value::Null)
        );
        assert_eq!(
            quick_read(&os, QuickRead::StorageValid),
            Some(Value::Bool(true))
        );
        assert_eq!(quick_read(&os, QuickRead::StorageKey), Some(Value::Int(0)));
        assert!(quick_read(&os, QuickRead::StorageCurrent)
            .is_some_and(|v| matches!(v.kind(), Kind::Object(o) if o.handle() == 1)));
        assert_eq!(
            quick_call(&os, QuickCall::StorageNext, &[]),
            Some(Value::Null)
        );
        assert_eq!(quick_read(&os, QuickRead::StorageKey), Some(Value::Int(1)));
        assert_eq!(
            quick_call(&os, QuickCall::StorageUnset, std::slice::from_ref(&o1)),
            Some(Value::Null)
        );
        assert_eq!(
            quick_read(&os, QuickRead::StorageCount),
            Some(Value::Int(1))
        );
        assert_eq!(quick_read(&os, QuickRead::StorageKey), Some(Value::Int(0)));
        // Type/ref/arity bailouts on SplObjectStorage
        assert_eq!(
            quick_call(&os, QuickCall::StorageSet, &[Value::Int(1)]),
            None
        );
        let r = Value::Reference(PhpRef::new(Value::Int(1)));
        assert_eq!(quick_call(&os, QuickCall::StorageSet, &[o2, r]), None);
        assert_eq!(
            quick_call(&os, QuickCall::StorageUnset, &[Value::Null]),
            None
        );
        assert_eq!(quick_call(&os, QuickCall::StorageSet, &[]), None);
    }

    #[test]
    fn quick_read_and_call_dllist() {
        use super::{create_state, quick_call, quick_read, QuickCall, QuickRead};
        use php_runtime::Value;

        // SplDoublyLinkedList through top-level quick_read / quick_call
        let dl = create_state("SplDoublyLinkedList").unwrap();
        assert_eq!(
            quick_read(&dl, QuickRead::ListIsEmpty),
            Some(Value::Bool(true))
        );
        assert_eq!(
            quick_call(&dl, QuickCall::ListPush, &[Value::Int(10)]),
            Some(Value::Null)
        );
        assert_eq!(
            quick_call(&dl, QuickCall::ListSet, &[Value::Int(0), Value::Int(15)]),
            Some(Value::Null)
        );
        assert_eq!(
            quick_call(&dl, QuickCall::ListGet, &[Value::Int(0)]),
            Some(Value::Int(15))
        );
        assert_eq!(
            quick_call(&dl, QuickCall::ListExists, &[Value::Int(0)]),
            Some(Value::Bool(true))
        );
        assert_eq!(
            quick_call(&dl, QuickCall::ListRewind, &[]),
            Some(Value::Null)
        );
        assert_eq!(
            quick_read(&dl, QuickRead::ListValid),
            Some(Value::Bool(true))
        );
        assert_eq!(
            quick_read(&dl, QuickRead::ListCurrent),
            Some(Value::Int(15))
        );
        assert_eq!(quick_read(&dl, QuickRead::ListKey), Some(Value::Int(0)));
        assert_eq!(quick_call(&dl, QuickCall::ListNext, &[]), Some(Value::Null));
        assert_eq!(
            quick_read(&dl, QuickRead::ListValid),
            Some(Value::Bool(false))
        );
        assert_eq!(
            quick_call(&dl, QuickCall::ListUnset, &[Value::Int(0)]),
            Some(Value::Null)
        );
        assert_eq!(
            quick_read(&dl, QuickRead::ListIsEmpty),
            Some(Value::Bool(true))
        );
    }

    #[test]
    fn plain_truth_is_what_needs_no_host() {
        use super::plain_truth;
        use php_runtime::Value;
        assert_eq!(plain_truth(&Value::Null), Some(false));
        assert_eq!(plain_truth(&Value::Bool(true)), Some(true));
        assert_eq!(plain_truth(&Value::Int(0)), Some(false));
        assert_eq!(plain_truth(&Value::Int(-1)), Some(true));
        assert_eq!(plain_truth(&Value::Float(0.0)), Some(false));
        assert_eq!(plain_truth(&Value::Float(0.5)), Some(true));
        // NaN is true with a warning: the handler's.
        assert_eq!(plain_truth(&Value::Float(f64::NAN)), None);
        assert_eq!(plain_truth(&Value::from("")), Some(false));
        assert_eq!(plain_truth(&Value::from("0")), Some(false));
        assert_eq!(plain_truth(&Value::from("0.0")), Some(true));
        assert_eq!(plain_truth(&Value::empty_array()), Some(false));
    }

    use super::lower_in;

    /// The stack lower-casing `call_method` uses: names that fit come back
    /// lower-cased, longer ones are left to the allocating path.
    #[test]
    fn lower_in_lower_cases_names_that_fit() {
        let mut buf = [0u8; 64];
        assert_eq!(lower_in(&mut buf, "FilterIterator"), Some("filteriterator"));
        assert_eq!(
            lower_in(&mut buf, "getInnerIterator"),
            Some("getinneriterator")
        );
        assert_eq!(lower_in(&mut buf, ""), Some(""));
        let long = "A".repeat(65);
        assert_eq!(lower_in(&mut buf, &long), None);
        assert_eq!(
            lower_in(&mut buf, &"B".repeat(64)),
            Some("b".repeat(64).as_str())
        );
    }
}
