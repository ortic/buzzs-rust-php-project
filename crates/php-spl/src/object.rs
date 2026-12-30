// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! SPL object state: one [`SplState`] variant per family of SPL classes,
//! stored by the VM next to the object's properties (the C `*_object`
//! structs that embed `zend_object`).

use crate::host::{missing_state, SplHost};
use php_runtime::{Obj, RtResult, RuntimeError};
use std::cell::RefCell;
use std::fmt;
use std::rc::Rc;

/// The internal state of one SPL object.
#[derive(Debug)]
#[non_exhaustive]
// The states live behind one `Rc` per object. The file state alone is
// boxed: inline, its ~800 bytes made every `ArrayObject`, `SplStack` and
// iterator that size (C's `spl_array_object` is ~200 bytes); the other
// variants are at most ~110 bytes and stay inline.
pub enum SplState {
    /// `SplFixedArray`.
    FixedArray(crate::fixedarray::FixedArray),
    /// `SplHeap`, `SplMinHeap`, `SplMaxHeap`, `SplPriorityQueue`.
    Heap(crate::heap::Heap),
    /// `SplDoublyLinkedList`, `SplQueue`, `SplStack`.
    DlList(crate::dllist::DlList),
    /// `SplObjectStorage`, `MultipleIterator`.
    Storage(crate::observer::ObjectStorage),
    /// `ArrayObject`, `ArrayIterator`, `RecursiveArrayIterator`.
    Array(crate::array::ArrayObject),
    /// `IteratorIterator` and all classes built on `spl_dual_it_object`.
    DualIt(crate::iterators::DualIt),
    /// `RecursiveIteratorIterator`, `RecursiveTreeIterator`.
    RecursiveIt(crate::iterators::RecursiveIt),
    /// `SplFileInfo` and its subclasses.
    File(Box<crate::directory::FileState>),
}

/// A shared, interior-mutable SPL state cell. SPL code borrows it only for
/// the duration of a state manipulation, never across calls into the host.
pub struct SplObject {
    base: &'static str,
    state: RefCell<SplState>,
}

impl fmt::Debug for SplObject {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.state.try_borrow() {
            Ok(s) => write!(f, "SplObject({}, {:?})", self.base, *s),
            Err(_) => write!(f, "SplObject({}, <borrowed>)", self.base),
        }
    }
}

fn reentrant() -> RuntimeError {
    RuntimeError::Error("SPL object state is already in use".to_string())
}

impl SplObject {
    /// Wraps a state.
    #[must_use]
    pub fn new(base: &'static str, state: SplState) -> Rc<Self> {
        Rc::new(SplObject {
            base,
            state: RefCell::new(state),
        })
    }

    /// The internal SPL class this state was created for (the nearest SPL
    /// ancestor of the object's class).
    #[must_use]
    pub fn base(&self) -> &'static str {
        self.base
    }

    /// Runs `f` on the state.
    pub fn with<R>(&self, f: impl FnOnce(&mut SplState) -> R) -> RtResult<R> {
        let mut b = self.state.try_borrow_mut().map_err(|_| reentrant())?;
        Ok(f(&mut b))
    }
}

macro_rules! accessor {
    ($name:ident, $var:ident, $ty:ty) => {
        impl SplObject {
            /// Runs `f` on the state of this variant (error for other variants).
            pub fn $name<R>(&self, f: impl FnOnce(&mut $ty) -> R) -> RtResult<R> {
                let mut b = self.state.try_borrow_mut().map_err(|_| reentrant())?;
                match &mut *b {
                    SplState::$var(x) => Ok(f(x)),
                    _ => Err(RuntimeError::Error(format!(
                        "Internal error: {} has no {} state",
                        self.base,
                        stringify!($var)
                    ))),
                }
            }
        }
    };
    ($name:ident, $ref_name:ident, $var:ident, $ty:ty) => {
        accessor!($name, $var, $ty);
        impl SplObject {
            /// Read-only access to the state of this variant (`None` if
            /// borrowed mutably or another variant).
            #[inline]
            pub(crate) fn $ref_name<R>(&self, f: impl FnOnce(&$ty) -> R) -> Option<R> {
                let b = self.state.try_borrow().ok()?;
                match &*b {
                    SplState::$var(x) => Some(f(x)),
                    _ => None,
                }
            }
        }
    };
}

impl SplObject {
    /// Whether the elements of an `ArrayObject` or `ArrayIterator` are its
    /// properties too (`ARRAY_AS_PROPS`), also said while the state is in
    /// use.
    #[must_use]
    pub fn has_array_as_props(&self) -> bool {
        match self.state.try_borrow().as_deref() {
            Ok(SplState::Array(a)) => a.flags & crate::array::ARRAY_AS_PROPS != 0,
            Ok(_) => false,
            Err(_) => true,
        }
    }

    /// A plain read of `$obj[$offset]` (`BP_VAR_R`) answered from the
    /// state alone: an element that is there, of an `ArrayObject` or
    /// `ArrayIterator` holding its own array or of an `SplFixedArray`.
    /// `None` for all else (other classes, other storage, a key that
    /// needs converting, no such element): the `read_dimension` handler
    /// answers those, with their notices and errors. The caller has seen
    /// to it that no `offsetGet()` of a subclass stands in the way.
    #[must_use]
    pub fn quick_dimension_read(&self, offset: &php_runtime::Value) -> Option<php_runtime::Value> {
        let state = self.state.try_borrow().ok()?;
        match &*state {
            SplState::Array(a) => crate::array::quick_element(a, offset),
            SplState::FixedArray(f) => crate::fixedarray::quick_element(f, offset),
            SplState::DlList(d) => crate::dllist::quick_element(d, offset),
            _ => None,
        }
    }

    /// `$obj[$offset] = $value` (`$obj[] = $value` without an offset)
    /// done on the state alone: an integer or string key of an
    /// `ArrayObject`'s or `ArrayIterator`'s own array, an index in range
    /// of an `SplFixedArray`, a value that is no reference. `false`:
    /// nothing was done, the `write_dimension` handler has to (with its
    /// conversions, notices and errors). The caller has seen to it that
    /// no `offsetSet()` of a subclass stands in the way.
    #[must_use]
    pub fn quick_dimension_write(
        &self,
        offset: Option<&php_runtime::Value>,
        value: &php_runtime::Value,
    ) -> bool {
        // What the element held goes once the state is released.
        let mut old = None;
        let Ok(mut state) = self.state.try_borrow_mut() else {
            return false;
        };
        let done = match (&mut *state, offset) {
            (SplState::Array(a), Some(k)) => crate::array::quick_store(a, k, value, &mut old),
            (SplState::Array(a), None) => crate::array::quick_append(a, value).is_some(),
            (SplState::FixedArray(f), Some(k)) => {
                old = crate::fixedarray::quick_store(f, k, value);
                old.is_some()
            }
            (SplState::DlList(d), k) => crate::dllist::quick_store(d, k, value),
            _ => false,
        };
        drop(state);
        drop(old);
        done
    }

    /// The number of elements of a doubly linked list; `None` for all else.
    #[must_use]
    pub fn list_len(&self) -> Option<i64> {
        self.dllist_ref(crate::dllist::DlList::len)
    }

    /// `isset($obj[$offset])`, `!empty($obj[$offset])` or
    /// `offsetExists($offset)` of an `ArrayObject`, `ArrayIterator` or
    /// `SplFixedArray` answered from the state alone; `None` where the
    /// `has_dimension` handler has to answer. The caller has seen to it
    /// that no `offsetExists()` (for `empty`, no `offsetGet()` either) of
    /// a subclass stands in the way.
    #[must_use]
    pub fn quick_has(&self, offset: &php_runtime::Value, what: crate::QuickHas) -> Option<bool> {
        let state = self.state.try_borrow().ok()?;
        match &*state {
            SplState::Array(a) => crate::array::quick_has(a, offset, what),
            SplState::FixedArray(f) => crate::fixedarray::quick_has(f, offset, what),
            SplState::DlList(d) => crate::dllist::quick_has(d, offset, what),
            _ => None,
        }
    }

    /// `$storage[$obj]` of an `SplObjectStorage` holding `$obj`, from the
    /// state alone; `None` for all else. The caller has seen to it that
    /// no `getHash()`, `offsetGet()` or `offsetExists()` of a subclass
    /// stands in the way.
    #[must_use]
    pub fn quick_storage_read(&self, offset: &php_runtime::Value) -> Option<php_runtime::Value> {
        if !self.is_object_storage() {
            return None;
        }
        crate::observer::quick_get(self, offset)
    }

    /// `isset($storage[$obj])` / `!empty($storage[$obj])` of an
    /// `SplObjectStorage`, under [`Self::quick_storage_read`]'s
    /// conditions.
    #[must_use]
    pub fn quick_storage_has(
        &self,
        offset: &php_runtime::Value,
        what: crate::QuickHas,
    ) -> Option<bool> {
        if !self.is_object_storage() {
            return None;
        }
        crate::observer::quick_has(self, offset, what)
    }

    /// `$storage[$obj] = $value` of an `SplObjectStorage` done on the state
    /// alone; `false`: nothing was done. The caller has seen to it that no
    /// `getHash()` or `offsetSet()` of a subclass stands in the way.
    #[must_use]
    pub fn quick_storage_write(
        &self,
        offset: &php_runtime::Value,
        value: &php_runtime::Value,
    ) -> bool {
        self.base() == "SplObjectStorage"
            && crate::observer::quick_set(self, offset, Some(value)).is_some()
    }

    /// Whether this is the state of an `SplObjectStorage` (the other
    /// class of that state, `MultipleIterator`, has no array access).
    fn is_object_storage(&self) -> bool {
        self.state
            .try_borrow()
            .is_ok_and(|s| matches!(&*s, SplState::Storage(_)))
            && self.base == "SplObjectStorage"
    }
}

accessor!(fixed, fixed_ref, FixedArray, crate::fixedarray::FixedArray);
accessor!(heap, Heap, crate::heap::Heap);
accessor!(dllist, dllist_ref, DlList, crate::dllist::DlList);
accessor!(
    storage,
    storage_ref,
    Storage,
    crate::observer::ObjectStorage
);
accessor!(array, array_ref, Array, crate::array::ArrayObject);
accessor!(dual, DualIt, crate::iterators::DualIt);
accessor!(recursive, RecursiveIt, crate::iterators::RecursiveIt);
/// See [`set_file_access_hook`].
pub type FileAccessHook = fn(&mut crate::directory::FileState, bool);

thread_local! {
    /// See [`set_file_access_hook`].
    static FILE_ACCESS_HOOK: std::cell::Cell<Option<FileAccessHook>> =
        const { std::cell::Cell::new(None) };
}

/// Installs a function run on an `SplFileInfo`-family state every time SPL
/// code accesses it, before the access (`false`) and, when the state then
/// holds a stream, after it (`true`). A
/// host that keeps the file streams elsewhere between calls (as PHP stream
/// resources) moves them back into the state before, and learns after
/// whether the state holds a stream to move out again.
pub fn set_file_access_hook(hook: Option<FileAccessHook>) {
    FILE_ACCESS_HOOK.with(|h| h.set(hook));
}

/// Runs a function on the directory stream a host keeps in its resource,
/// where it lies. `false`, and the function has not run, when the stream is
/// not there, in use, or runs PHP code (a user wrapper's): the state then
/// has to get it back first ([`SplObject::file`]).
pub type ParkedDirHook =
    fn(&php_runtime::Value, &mut dyn FnMut(&mut php_streams::stream::Stream)) -> bool;

thread_local! {
    static PARKED_DIR_HOOK: std::cell::Cell<Option<ParkedDirHook>> =
        const { std::cell::Cell::new(None) };
}

/// Installs the [`ParkedDirHook`] of a host that has a
/// [`FileAccessHook`].
pub fn set_parked_dir_hook(hook: Option<ParkedDirHook>) {
    PARKED_DIR_HOOK.with(|h| h.set(hook));
}

/// The hook's answer for the stream of `resource`.
pub(crate) fn with_parked_dir(
    resource: &php_runtime::Value,
    f: &mut dyn FnMut(&mut php_streams::stream::Stream),
) -> bool {
    PARKED_DIR_HOOK
        .with(std::cell::Cell::get)
        .is_some_and(|hook| hook(resource, f))
}

impl SplObject {
    /// [`SplObject::file`] for an `f` that touches no stream but a
    /// directory's, and that only to read or rewind it
    /// ([`crate::directory::FileState`] finds it in its resource): no
    /// stream moves. `None`, and `f` has not run, for a `glob://`
    /// directory (its path is the stream's).
    pub(crate) fn file_quick<R>(
        &self,
        f: impl FnOnce(&mut crate::directory::FileState) -> R,
    ) -> Option<R> {
        match &mut *self.state.try_borrow_mut().ok()? {
            SplState::File(x) if !x.glob => Some(f(x)),
            _ => None,
        }
    }

    /// [`SplObject::file_quick`], or [`SplObject::file`] where that
    /// declines.
    pub(crate) fn file_plain<R>(
        &self,
        f: impl FnOnce(&mut crate::directory::FileState) -> R,
    ) -> RtResult<R> {
        if self.file_quick(|_| ()).is_some() {
            if let Some(r) = self.file_quick(f) {
                return Ok(r);
            }
            return Err(reentrant());
        }
        self.file(f)
    }

    /// [`SplObject::file_plain`] for an `f` that reads or rewinds the
    /// directory, once its stream is at hand.
    pub(crate) fn file_dir<R>(
        &self,
        f: impl FnOnce(&mut crate::directory::FileState) -> R,
    ) -> RtResult<R> {
        if self.file_quick(crate::directory::FileState::dir_at_hand) == Some(true) {
            return self.file_plain(f);
        }
        self.file(f)
    }

    /// Runs `f` on the `SplFileInfo`-family state (error for other
    /// variants), after the file access hook.
    pub fn file<R>(&self, f: impl FnOnce(&mut crate::directory::FileState) -> R) -> RtResult<R> {
        let mut b = self.state.try_borrow_mut().map_err(|_| reentrant())?;
        match &mut *b {
            SplState::File(x) => {
                let hook = FILE_ACCESS_HOOK.with(std::cell::Cell::get);
                if let Some(hook) = hook {
                    hook(x, false);
                }
                let r = f(x);
                // (Only a state left holding a stream has anything to say
                // after the access.)
                if x.stream.is_some() || x.dirp.is_some() {
                    if let Some(hook) = hook {
                        hook(x, true);
                    }
                }
                Ok(r)
            }
            _ => Err(RuntimeError::Error(format!(
                "Internal error: {} has no File state",
                self.base
            ))),
        }
    }
}

/// The state of `obj`, or an error if it has none.
pub fn state_of(host: &mut dyn SplHost, obj: &Obj) -> RtResult<Rc<SplObject>> {
    host.spl_state(obj).ok_or_else(|| missing_state(obj))
}

/// The SPL classes that carry internal state, mapped to the canonical
/// spelling (the `create_object` handlers of ext/spl).
const STATEFUL: &[&str] = &[
    "SplFixedArray",
    "SplHeap",
    "SplMinHeap",
    "SplMaxHeap",
    "SplPriorityQueue",
    "SplDoublyLinkedList",
    "SplQueue",
    "SplStack",
    "SplObjectStorage",
    "MultipleIterator",
    "ArrayObject",
    "ArrayIterator",
    "RecursiveArrayIterator",
    "RecursiveIteratorIterator",
    "RecursiveTreeIterator",
    "IteratorIterator",
    "FilterIterator",
    "CallbackFilterIterator",
    "RecursiveFilterIterator",
    "RecursiveCallbackFilterIterator",
    "ParentIterator",
    "LimitIterator",
    "CachingIterator",
    "RecursiveCachingIterator",
    "NoRewindIterator",
    "AppendIterator",
    "InfiniteIterator",
    "RegexIterator",
    "RecursiveRegexIterator",
    "SplFileInfo",
    "DirectoryIterator",
    "FilesystemIterator",
    "RecursiveDirectoryIterator",
    "GlobIterator",
    "SplFileObject",
    "SplTempFileObject",
];

/// Canonical spelling of a stateful SPL class name.
#[must_use]
pub fn canonical_class(name: &str) -> Option<&'static str> {
    STATEFUL
        .iter()
        .copied()
        .find(|c| c.eq_ignore_ascii_case(name))
}

/// The `create_object` handler: creates the internal state for a new
/// object whose nearest SPL ancestor class (or own class) is `base`.
/// Returns `None` for classes without internal state (interfaces,
/// exceptions, `EmptyIterator`).
#[must_use]
pub fn create_state(base: &str) -> Option<Rc<SplObject>> {
    canonical_class(base).map(create_canonical_state)
}

/// [`create_state`] of a class name [`canonical_class`] gave.
#[must_use]
pub fn create_canonical_state(base: &'static str) -> Rc<SplObject> {
    let state = match base {
        "SplFixedArray" => SplState::FixedArray(crate::fixedarray::FixedArray::default()),
        "SplHeap" | "SplMinHeap" | "SplMaxHeap" | "SplPriorityQueue" => {
            SplState::Heap(crate::heap::Heap::new(base))
        }
        "SplDoublyLinkedList" | "SplQueue" | "SplStack" => {
            SplState::DlList(crate::dllist::DlList::new(base))
        }
        "SplObjectStorage" | "MultipleIterator" => {
            SplState::Storage(crate::observer::ObjectStorage::new(base))
        }
        "ArrayObject" | "ArrayIterator" | "RecursiveArrayIterator" => {
            SplState::Array(crate::array::ArrayObject::new(base))
        }
        "RecursiveIteratorIterator" | "RecursiveTreeIterator" => {
            SplState::RecursiveIt(crate::iterators::RecursiveIt::new(base))
        }
        "SplFileInfo"
        | "DirectoryIterator"
        | "FilesystemIterator"
        | "RecursiveDirectoryIterator"
        | "GlobIterator"
        | "SplFileObject"
        | "SplTempFileObject" => SplState::File(Box::new(crate::directory::FileState::new(base))),
        _ => SplState::DualIt(crate::iterators::DualIt::new(base)),
    };
    SplObject::new(base, state)
}

#[cfg(test)]
mod size_tests {
    /// Every SPL object carries one `SplState`: the file state is boxed so
    /// an `ArrayObject` or `SplStack` does not pay for it.
    #[test]
    fn spl_state_stays_small() {
        assert!(std::mem::size_of::<super::SplState>() <= 128);
    }
}
