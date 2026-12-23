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

pub use host::{ClassInfo, HostIterator, MethodIterator, NativeOp, ObjectIterator, SplHost};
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
    /// `SplFixedArray::getSize()` and `count()`.
    FixedSize,
    /// `SplObjectStorage::count()` (its `$mode` not passed).
    StorageCount,
    /// `ArrayObject::count()` / `ArrayIterator::count()` over an array of
    /// its own.
    ArrayCount,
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
    /// `RecursiveDirectoryIterator::hasChildren()` of an entry whose type
    /// reading the directory gave.
    DirHasChildren,
    /// `SplFileInfo::getPathname()` and `__toString()`.
    FilePathname,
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
        ("IteratorIterator", "valid") => Some(QuickRead::DualValid),
        ("IteratorIterator", "getInnerIterator") => Some(QuickRead::DualInner),
        ("RecursiveDirectoryIterator", "hasChildren") => Some(QuickRead::DirHasChildren),
        ("SplFileInfo", "getPathname" | "__toString") => Some(QuickRead::FilePathname),
        ("SplDoublyLinkedList", "top") => Some(QuickRead::ListTop),
        ("SplDoublyLinkedList", "bottom") => Some(QuickRead::ListBottom),
        ("SplDoublyLinkedList", "count") => Some(QuickRead::ListCount),
        ("SplFixedArray", "getSize" | "count") => Some(QuickRead::FixedSize),
        ("SplObjectStorage", "count") => Some(QuickRead::StorageCount),
        ("ArrayObject" | "ArrayIterator", "count") => Some(QuickRead::ArrayCount),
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
        QuickRead::FixedSize => fixedarray::quick_size(st),
        QuickRead::StorageCount => observer::quick_count(st),
        QuickRead::ArrayCount => array::quick_count(st),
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
        QuickRead::DirHasChildren => directory::quick_has_children(st),
        QuickRead::FilePathname => directory::quick_pathname(st),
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
        "arrayobject" => array::call(host, "ArrayObject", m, this, args),
        "arrayiterator" => array::call(host, "ArrayIterator", m, this, args),
        "recursivearrayiterator" => array::call(host, "RecursiveArrayIterator", m, this, args),
        lc => match classes::canonical_name(lc) {
            Some(c) if directory::is_file_class(c) => directory::call(host, c, m, this, args),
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
    let r = match class {
        "SplFixedArray" => fixedarray::call(host, m, this, args),
        "SplHeap" | "SplMinHeap" | "SplMaxHeap" | "SplPriorityQueue" => {
            heap::call(host, class, m, this, args)
        }
        "SplDoublyLinkedList" | "SplQueue" => dllist::call(host, class, m, this, args),
        "SplObjectStorage" | "MultipleIterator" => observer::call(host, class, m, this, args),
        "ArrayObject" | "ArrayIterator" | "RecursiveArrayIterator" => {
            array::call(host, class, m, this, args)
        }
        c if directory::is_file_class(c) => directory::call(host, c, m, this, args),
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
        assert_eq!(
            quick_reader("SplDoublyLinkedList", "top"),
            Some(QuickRead::ListTop)
        );
        assert_eq!(
            quick_reader("SplDoublyLinkedList", "bottom"),
            Some(QuickRead::ListBottom)
        );
        assert_eq!(
            quick_reader("SplDoublyLinkedList", "count"),
            Some(QuickRead::ListCount)
        );
        assert_eq!(
            quick_reader("SplFixedArray", "getSize"),
            Some(QuickRead::FixedSize)
        );
        assert_eq!(
            quick_reader("SplFixedArray", "count"),
            Some(QuickRead::FixedSize)
        );
        // `isEmpty()` may call a user `count()`; SplQueue's own methods
        // are only `enqueue`/`dequeue`; other names go the general way.
        assert_eq!(quick_reader("SplDoublyLinkedList", "isEmpty"), None);
        assert_eq!(quick_reader("SplQueue", "count"), None);
        assert_eq!(
            quick_reader("SplObjectStorage", "count"),
            Some(QuickRead::StorageCount)
        );
        assert_eq!(quick_reader("MultipleIterator", "count"), None);
        assert_eq!(
            quick_reader("ArrayObject", "count"),
            Some(QuickRead::ArrayCount)
        );
        assert_eq!(
            quick_reader("ArrayIterator", "count"),
            Some(QuickRead::ArrayCount)
        );
        assert_eq!(
            quick_reader("ArrayIterator", "current"),
            Some(QuickRead::ArrayCurrent)
        );
        assert_eq!(quick_reader("ArrayIterator", "next"), None);
        assert_eq!(quick_reader("ArrayObject", "current"), None);
        assert_eq!(quick_reader("SplHeap", "top"), None);
        assert_eq!(quick_reader("SplDoublyLinkedList", "pop"), None);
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
