// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! `SplDoublyLinkedList`, `SplQueue` and `SplStack` (`spl_dllist.c`).
//!
//! By default, elements live in a contiguous `VecDeque<Value>` (`Storage::Flat`)
//! for cache-local O(1) `push`/`pop`/`unshift`/`shift`/`top`/`bottom` and
//! random access without per-element `Rc<RefCell<Node>>` allocations or
//! `Weak::upgrade` traffic. Whenever detached-node iterator semantics can be
//! observed (e.g., removing an element pointed to by an active internal cursor
//! or mutating while a `foreach` iterator is alive), the list lazily
//! materializes (`#[cold]`) into reference-counted nodes (`Storage::Linked`,
//! matching `spl_ptr_llist_element`) before the mutation so PHP's traversal
//! quirks are reproduced byte-for-byte.

use crate::args::Args;
use crate::exceptions::{runtime, unexpected_value};
use crate::host::{ObjectIterator, QuickStep, SplHost};
use crate::object::{state_of, SplObject};
use crate::serial;
use crate::util::{private_prop, this_obj, to_long};
use php_runtime::{ArrayKey, HashTable, Obj, RtResult, RuntimeError, Value, ZArray};
use php_runtime::{Kind, Owned};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::{Rc, Weak};

/// `SPL_DLLIST_IT_LIFO`.
pub const IT_LIFO: i64 = 2;
/// `SPL_DLLIST_IT_FIFO`.
pub const IT_FIFO: i64 = 0;
/// `SPL_DLLIST_IT_DELETE`.
pub const IT_DELETE: i64 = 1;
/// `SPL_DLLIST_IT_KEEP`.
pub const IT_KEEP: i64 = 0;
/// `SPL_DLLIST_IT_FIX`: the LIFO/FIFO mode cannot be changed.
pub const IT_FIX: i64 = 4;
const IT_MASK: i64 = 3;

/// A list node (`spl_ptr_llist_element`).
#[derive(Debug)]
pub struct Node {
    prev: Option<Weak<RefCell<Node>>>,
    next: Option<NodeRef>,
    /// The data; `None` once the element was removed (`IS_UNDEF`).
    data: Option<Value>,
}

/// A shared node handle.
pub type NodeRef = Rc<RefCell<Node>>;

fn prev_of(n: &NodeRef) -> Option<NodeRef> {
    n.borrow().prev.as_ref().and_then(Weak::upgrade)
}

fn next_of(n: &NodeRef) -> Option<NodeRef> {
    n.borrow().next.clone()
}

/// Linked-node storage (`spl_ptr_llist`): materialized lazily (`#[cold]`) only
/// when detached-node semantics can be observed.
#[derive(Debug, Default)]
struct LinkedNodes {
    head: Option<NodeRef>,
    tail: Option<Weak<RefCell<Node>>>,
    count: usize,
}

impl Drop for LinkedNodes {
    fn drop(&mut self) {
        // As the object's free handler empties the list, from its end on
        // (and one by one: no deep recursion).
        while self.pop().is_some() {}
    }
}

impl LinkedNodes {
    fn tail(&self) -> Option<NodeRef> {
        self.tail.as_ref().and_then(Weak::upgrade)
    }

    fn for_each_value(&self, mut f: impl FnMut(&Value)) {
        let mut cur = self.head.clone();
        while let Some(n) = cur {
            if let Some(d) = &n.borrow().data {
                f(d);
            }
            cur = next_of(&n);
        }
    }

    fn values(&self) -> Vec<Value> {
        let mut out = Vec::with_capacity(self.count);
        let mut cur = self.head.clone();
        while let Some(n) = cur {
            if let Some(d) = &n.borrow().data {
                out.push(d.clone());
            }
            cur = next_of(&n);
        }
        out
    }

    /// `spl_ptr_llist_push`, returning the newly appended node handle.
    fn push_node(&mut self, data: Value) -> NodeRef {
        let node = Rc::new(RefCell::new(Node {
            prev: self.tail.clone(),
            next: None,
            data: Some(data),
        }));
        match self.tail() {
            Some(t) => t.borrow_mut().next = Some(node.clone()),
            None => self.head = Some(node.clone()),
        }
        self.tail = Some(Rc::downgrade(&node));
        self.count += 1;
        node
    }

    fn push(&mut self, data: Value) {
        let _ = self.push_node(data);
    }

    fn unshift(&mut self, data: Value) {
        let node = Rc::new(RefCell::new(Node {
            prev: None,
            next: self.head.clone(),
            data: Some(data),
        }));
        match &self.head {
            Some(h) => h.borrow_mut().prev = Some(Rc::downgrade(&node)),
            None => self.tail = Some(Rc::downgrade(&node)),
        }
        self.head = Some(node);
        self.count += 1;
    }

    fn pop(&mut self) -> Option<Value> {
        let tail = self.tail()?;
        let prev = prev_of(&tail);
        match &prev {
            Some(p) => p.borrow_mut().next = None,
            None => self.head = None,
        }
        self.tail = prev.as_ref().map(Rc::downgrade);
        self.count -= 1;
        let mut t = tail.borrow_mut();
        t.prev = None;
        t.data.take()
    }

    fn shift(&mut self) -> Option<Value> {
        let head = self.head.clone()?;
        let next = next_of(&head);
        match &next {
            Some(n) => n.borrow_mut().prev = None,
            None => self.tail = None,
        }
        self.head = next;
        self.count -= 1;
        let mut h = head.borrow_mut();
        h.next = None;
        h.data.take()
    }

    /// `spl_ptr_llist_offset`.
    fn offset(&self, offset: i64, backward: bool) -> Option<NodeRef> {
        let mut cur = if backward {
            self.tail()
        } else {
            self.head.clone()
        };
        let mut pos = 0;
        while let Some(c) = cur.clone() {
            if pos >= offset {
                break;
            }
            pos += 1;
            cur = if backward { prev_of(&c) } else { next_of(&c) };
        }
        cur
    }

    fn unlink(&mut self, element: &NodeRef) {
        let prev = prev_of(element);
        let next = next_of(element);
        if let Some(p) = &prev {
            p.borrow_mut().next.clone_from(&next);
        }
        if let Some(n) = &next {
            n.borrow_mut().prev = prev.as_ref().map(Rc::downgrade);
        }
        if self.head.as_ref().is_some_and(|h| Rc::ptr_eq(h, element)) {
            self.head = next;
        }
        if self.tail().is_some_and(|t| Rc::ptr_eq(&t, element)) {
            self.tail = prev.as_ref().map(Rc::downgrade);
        }
        let mut e = element.borrow_mut();
        e.prev = None;
        e.next = None;
        self.count -= 1;
    }

    fn insert_before(&mut self, element: &NodeRef, data: Value) {
        let prev = prev_of(element);
        let elem = Rc::new(RefCell::new(Node {
            prev: prev.as_ref().map(Rc::downgrade),
            next: Some(element.clone()),
            data: Some(data),
        }));
        match &prev {
            None => self.head = Some(elem.clone()),
            Some(p) => p.borrow_mut().next = Some(elem.clone()),
        }
        element.borrow_mut().prev = Some(Rc::downgrade(&elem));
        self.count += 1;
    }
}

/// Dual-mode backing storage for [`LinkedList`].
///
/// # Observability Invariant
/// `Storage::Flat(VecDeque<Value>)` is the default fast mode: `push`, `pop`,
/// `unshift`, `shift`, `top`, `bottom`, `offsetGet`, `offsetSet`,
/// `offsetExists`, `offsetUnset`, `add`, `count`, `isEmpty`, `clone`,
/// `__serialize`, `__debugInfo`, GC root traversal, and non-mutating (or
/// sole-cursor `IT_DELETE`) iteration run directly on the contiguous ring
/// buffer with zero per-element heap allocations and zero `Weak::upgrade`.
///
/// Every observable PHP channel matches C `spl_dllist.c`:
/// - **Detached-node cursor semantics:** When `pop()` or `shift()` removes the
///   element pointed to by `DlList::traverse`, or when any structural removal
///   or middle insertion (`pop`, `shift`, `unshift`, `offsetUnset`, `add`
///   before an element, or multi-cursor `IT_DELETE` advance) runs while an
///   external `foreach` iterator (`DlListIter`) is alive, [`DlList::materialize`]
///   lazily converts the list and every live cursor to `Storage::Linked`
///   *before* performing the mutation so `valid()`/`current()`/`next()`
///   reproduce C's detached-node behavior byte-for-byte.
/// - **Refcounts & destructor timing:** Values move without extra clones, and
///   removed/overwritten values are returned out of the `RefCell` borrow and
///   dropped afterwards so element destructors can re-enter the list safely
///   (GH-16464, bug #80111, GH-22062).
/// - **GC roots:** [`LinkedList::for_each_value`] visits every `Value` in
///   head-to-tail order by reference with zero temporary clones, matching
///   `spl_dllist_object_get_gc`.
/// - **Legacy `serialize()`:** Materializes before traversing whenever any
///   element may invoke user PHP (`Object`/`Array`/`Reference`), preserving
///   re-entrant mutation stop behavior (GH-16589, GH-23385).
/// - **Exceptions & `memory_limit`:** Out-of-range offsets and empty
///   `pop`/`shift`/`top`/`bottom` raise identical `OutOfRangeException` and
///   `RuntimeException` messages, and `VecDeque` allocates through the global
///   counting allocator.
#[derive(Debug)]
enum Storage {
    Flat(VecDeque<Value>),
    Linked(LinkedNodes),
}

/// The list itself (`spl_ptr_llist`).
#[derive(Debug)]
pub struct LinkedList {
    storage: Storage,
}

impl Drop for LinkedList {
    /// `spl_dllist_object_free_storage`: from the last element on (the
    /// linked nodes see to it themselves).
    fn drop(&mut self) {
        if let Storage::Flat(dq) = &mut self.storage {
            while let Some(v) = dq.pop_back() {
                drop(v);
            }
        }
    }
}

impl Default for LinkedList {
    fn default() -> Self {
        LinkedList {
            storage: Storage::Flat(VecDeque::new()),
        }
    }
}

impl LinkedList {
    /// Number of elements.
    #[must_use]
    #[inline]
    pub fn len(&self) -> usize {
        match &self.storage {
            Storage::Flat(dq) => dq.len(),
            Storage::Linked(ln) => ln.count,
        }
    }

    /// Whether the list is empty.
    #[must_use]
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline]
    fn is_flat(&self) -> bool {
        matches!(self.storage, Storage::Flat(_))
    }

    /// Calls `f` with each value in order, without copying them (the
    /// collector's traversal: a copy would count as one more holder).
    pub fn for_each_value(&self, mut f: impl FnMut(&Value)) {
        match &self.storage {
            Storage::Flat(dq) => {
                for v in dq {
                    f(v);
                }
            }
            Storage::Linked(ln) => ln.for_each_value(f),
        }
    }

    /// The values in order.
    #[must_use]
    pub fn values(&self) -> Vec<Value> {
        match &self.storage {
            Storage::Flat(dq) => dq.iter().cloned().collect(),
            Storage::Linked(ln) => ln.values(),
        }
    }

    /// `spl_ptr_llist_push`.
    #[inline]
    pub fn push(&mut self, data: Value) {
        match &mut self.storage {
            Storage::Flat(dq) => dq.push_back(data),
            Storage::Linked(ln) => ln.push(data),
        }
    }

    /// `spl_ptr_llist_unshift`.
    #[inline]
    pub fn unshift(&mut self, data: Value) {
        match &mut self.storage {
            Storage::Flat(dq) => dq.push_front(data),
            Storage::Linked(ln) => ln.unshift(data),
        }
    }

    /// `spl_ptr_llist_pop`.
    #[inline]
    pub fn pop(&mut self) -> Option<Value> {
        match &mut self.storage {
            Storage::Flat(dq) => dq.pop_back(),
            Storage::Linked(ln) => ln.pop(),
        }
    }

    /// `spl_ptr_llist_shift`.
    #[inline]
    pub fn shift(&mut self) -> Option<Value> {
        match &mut self.storage {
            Storage::Flat(dq) => dq.pop_front(),
            Storage::Linked(ln) => ln.shift(),
        }
    }
}

/// Position within a [`DlList`], mirroring the list's [`Storage`] mode.
#[derive(Debug, Clone)]
enum Cursor {
    /// Past either end or uninitialized (`NULL`).
    None,
    /// Valid physical index `0 <= idx < dq.len()` in `Storage::Flat`.
    Flat(usize),
    /// Reference-counted node handle in `Storage::Linked` (may be detached).
    Linked(NodeRef),
}

impl Cursor {
    #[inline]
    fn is_some(&self) -> bool {
        !matches!(self, Cursor::None)
    }
}

/// Physical index into `VecDeque` (`0` = bottom/head, `len - 1` = top/tail)
/// for a PHP logical offset `index` (`0 <= index < len`) under `lifo`.
#[inline]
fn flat_index(len: usize, index: i64, lifo: bool) -> Option<usize> {
    if index < 0 {
        return None;
    }
    let i = usize::try_from(index).ok()?;
    if i >= len {
        return None;
    }
    Some(if lifo { len - 1 - i } else { i })
}

/// The internal state of a list (`spl_dllist_object`).
#[derive(Debug)]
pub struct DlList {
    /// The list, stored contiguously in `Flat` mode until detached-node
    /// semantics can be observed.
    pub list: LinkedList,
    /// `traverse_pointer`.
    traverse: Cursor,
    /// `traverse_position`.
    position: i64,
    /// Iterator mode flags (`IT_*`).
    pub flags: i64,
    /// Live `foreach` iterator cursors registered while in `Flat` mode
    /// (empty when no `foreach` is active or once materialized to `Linked`).
    iterators: Vec<Weak<RefCell<Cursor>>>,
}

impl DlList {
    /// A new list for the internal class `base`.
    #[must_use]
    pub fn new(base: &str) -> Self {
        let flags = match base {
            "SplStack" => IT_FIX | IT_LIFO,
            "SplQueue" => IT_FIX,
            _ => 0,
        };
        DlList {
            list: LinkedList::default(),
            traverse: Cursor::None,
            position: 0,
            flags,
            iterators: Vec::new(),
        }
    }

    /// The number of elements.
    #[must_use]
    pub fn len(&self) -> i64 {
        to_long(self.list.len())
    }

    /// Whether there is none.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.list.is_empty()
    }

    /// A copy for `clone` (`spl_ptr_llist_copy`).
    #[must_use]
    pub fn duplicate(&self) -> Self {
        let dq: VecDeque<Value> = match &self.list.storage {
            Storage::Flat(dq) => dq.clone(),
            Storage::Linked(ln) => ln.values().into(),
        };
        let traverse = if dq.is_empty() {
            Cursor::None
        } else {
            Cursor::Flat(0)
        };
        DlList {
            list: LinkedList {
                storage: Storage::Flat(dq),
            },
            traverse,
            position: 0,
            flags: self.flags,
            iterators: Vec::new(),
        }
    }

    #[inline]
    fn has_live_iterators(&mut self) -> bool {
        if self.iterators.is_empty() {
            return false;
        }
        self.has_live_iterators_cold()
    }

    #[cold]
    #[inline(never)]
    fn has_live_iterators_cold(&mut self) -> bool {
        self.iterators.retain(|w| w.strong_count() > 0);
        !self.iterators.is_empty()
    }

    fn register_iterator(&mut self, cursor: &Rc<RefCell<Cursor>>) {
        self.iterators.retain(|w| w.strong_count() > 0);
        self.iterators.push(Rc::downgrade(cursor));
    }

    fn unregister_iterator(&mut self, ptr: *const RefCell<Cursor>) {
        if !self.iterators.is_empty() {
            self.iterators
                .retain(|w| w.strong_count() > 0 && !std::ptr::eq(w.as_ptr(), ptr));
        }
    }

    fn only_this_cursor_active(&mut self, cursor: &Rc<RefCell<Cursor>>) -> bool {
        if self.traverse.is_some() {
            return false;
        }
        let ptr = Rc::as_ptr(cursor);
        self.iterators.retain(|w| w.strong_count() > 0);
        self.iterators.iter().all(|w| std::ptr::eq(w.as_ptr(), ptr))
    }

    /// Lazily converts `Storage::Flat` into `Storage::Linked` and upgrades
    /// `self.traverse` plus all registered `foreach` iterator cursors to their
    /// corresponding `NodeRef`s.
    #[cold]
    #[inline(never)]
    fn materialize(&mut self) {
        let dq = match &mut self.list.storage {
            Storage::Flat(dq) => std::mem::take(dq),
            Storage::Linked(_) => return,
        };
        let mut linked = LinkedNodes::default();
        let mut nodes = Vec::with_capacity(dq.len());
        for v in dq {
            nodes.push(linked.push_node(v));
        }
        self.list.storage = Storage::Linked(linked);
        if let Cursor::Flat(i) = self.traverse {
            self.traverse = nodes.get(i).cloned().map_or(Cursor::None, Cursor::Linked);
        }
        for w in std::mem::take(&mut self.iterators) {
            if let Some(rc) = w.upgrade() {
                let mut cur = rc.borrow_mut();
                if let Cursor::Flat(i) = *cur {
                    *cur = nodes.get(i).cloned().map_or(Cursor::None, Cursor::Linked);
                }
            }
        }
    }

    #[inline]
    fn flat_get(&self, idx: usize) -> Option<&Value> {
        match &self.list.storage {
            Storage::Flat(dq) => dq.get(idx),
            Storage::Linked(_) => None,
        }
    }

    #[inline]
    fn push(&mut self, data: Value) {
        // Appending at the back never shifts or removes any existing element;
        // any cursor at the previous tail naturally sees the new element as
        // `idx + 1 < new_len`.
        match &mut self.list.storage {
            Storage::Flat(dq) => dq.push_back(data),
            Storage::Linked(ln) => ln.push(data),
        }
    }

    #[inline]
    fn unshift(&mut self, data: Value) {
        if self.list.is_flat() {
            if self.has_live_iterators() {
                self.materialize();
            } else if let Storage::Flat(dq) = &mut self.list.storage {
                dq.push_front(data);
                if let Cursor::Flat(i) = &mut self.traverse {
                    *i += 1;
                }
                return;
            }
        }
        match &mut self.list.storage {
            Storage::Linked(ln) => ln.unshift(data),
            Storage::Flat(_) => unreachable!("handled above"),
        }
    }

    #[inline]
    fn pop(&mut self) -> Option<Value> {
        let flat_last = match &self.list.storage {
            Storage::Flat(dq) => dq.len().checked_sub(1),
            Storage::Linked(_) => None,
        };
        if let Some(last) = flat_last {
            if matches!(self.traverse, Cursor::Flat(i) if i == last) || self.has_live_iterators() {
                self.materialize();
            } else if let Storage::Flat(dq) = &mut self.list.storage {
                return dq.pop_back();
            }
        } else if self.list.is_flat() {
            return None;
        }
        match &mut self.list.storage {
            Storage::Linked(ln) => ln.pop(),
            Storage::Flat(_) => unreachable!("handled above"),
        }
    }

    #[inline]
    fn shift(&mut self) -> Option<Value> {
        let is_flat_nonempty = match &self.list.storage {
            Storage::Flat(dq) => {
                if dq.is_empty() {
                    return None;
                }
                true
            }
            Storage::Linked(_) => false,
        };
        if is_flat_nonempty {
            if matches!(self.traverse, Cursor::Flat(0)) || self.has_live_iterators() {
                self.materialize();
            } else if let Storage::Flat(dq) = &mut self.list.storage {
                let v = dq.pop_front();
                if let Cursor::Flat(i) = &mut self.traverse {
                    *i -= 1;
                }
                return v;
            }
        }
        match &mut self.list.storage {
            Storage::Linked(ln) => ln.shift(),
            Storage::Flat(_) => unreachable!("handled above"),
        }
    }

    #[inline]
    fn peek(&self, tail: bool) -> Option<Value> {
        match &self.list.storage {
            Storage::Flat(dq) => {
                let v = if tail { dq.back()? } else { dq.front()? };
                Some(v.deref())
            }
            Storage::Linked(ln) => {
                if tail {
                    ln.tail()?.borrow().data.as_ref().map(Value::deref)
                } else {
                    ln.head.as_ref()?.borrow().data.as_ref().map(Value::deref)
                }
            }
        }
    }

    #[inline]
    fn offset_get(&self, index: i64) -> Result<Value, u8> {
        let lifo = self.flags & IT_LIFO != 0;
        match &self.list.storage {
            Storage::Flat(dq) => {
                let Some(phys) = flat_index(dq.len(), index, lifo) else {
                    return Err(0);
                };
                Ok(dq[phys].deref())
            }
            Storage::Linked(ln) => {
                if index < 0 || index >= to_long(ln.count) {
                    return Err(0);
                }
                match ln.offset(index, lifo) {
                    Some(n) => Ok(n.borrow().data.as_ref().map_or(Value::Null, Value::deref)),
                    None => Err(1),
                }
            }
        }
    }

    #[inline]
    fn offset_set(&mut self, index: Option<i64>, value: Value) -> Result<Option<Value>, u8> {
        let Some(index) = index else {
            self.push(value);
            return Ok(None);
        };
        let lifo = self.flags & IT_LIFO != 0;
        match &mut self.list.storage {
            Storage::Flat(dq) => {
                let Some(phys) = flat_index(dq.len(), index, lifo) else {
                    return Err(0);
                };
                Ok(Some(std::mem::replace(&mut dq[phys], value)))
            }
            Storage::Linked(ln) => {
                if index < 0 || index >= to_long(ln.count) {
                    return Err(0);
                }
                match ln.offset(index, lifo) {
                    Some(n) => Ok(n.borrow_mut().data.replace(value)),
                    None => Err(1),
                }
            }
        }
    }

    #[inline]
    fn offset_unset(&mut self, index: i64) -> Result<Option<Value>, u8> {
        let lifo = self.flags & IT_LIFO != 0;
        let flat_phys = match &self.list.storage {
            Storage::Flat(dq) => Some(flat_index(dq.len(), index, lifo).ok_or(0u8)?),
            Storage::Linked(_) => None,
        };
        if let Some(phys) = flat_phys {
            if self.has_live_iterators() {
                self.materialize();
            } else if let Storage::Flat(dq) = &mut self.list.storage {
                let garbage = dq.remove(phys);
                match &mut self.traverse {
                    Cursor::None | Cursor::Linked(_) => {}
                    // C clears `intern->traverse_pointer = NULL` directly on
                    // `offsetUnset` (no detached node for the internal cursor).
                    Cursor::Flat(i) if *i == phys => self.traverse = Cursor::None,
                    Cursor::Flat(i) if *i > phys => *i -= 1,
                    Cursor::Flat(_) => {}
                }
                return Ok(garbage);
            }
        }
        match &mut self.list.storage {
            Storage::Linked(ln) => {
                if index < 0 || index >= to_long(ln.count) {
                    return Err(0);
                }
                match ln.offset(index, lifo) {
                    Some(n) => {
                        ln.unlink(&n);
                        if matches!(&self.traverse, Cursor::Linked(t) if Rc::ptr_eq(t, &n)) {
                            self.traverse = Cursor::None;
                        }
                        let garbage = n.borrow_mut().data.take();
                        Ok(garbage)
                    }
                    None => Err(1),
                }
            }
            Storage::Flat(_) => unreachable!("handled above"),
        }
    }

    fn add(&mut self, index: i64, value: Value) -> bool {
        let len_i64 = to_long(self.list.len());
        if index < 0 || index > len_i64 {
            return false;
        }
        if index == len_i64 {
            self.push(value);
            return true;
        }
        let lifo = self.flags & IT_LIFO != 0;
        let flat_phys = match &self.list.storage {
            Storage::Flat(dq) => flat_index(dq.len(), index, lifo),
            Storage::Linked(_) => None,
        };
        if let Some(phys) = flat_phys {
            if self.has_live_iterators() {
                self.materialize();
            } else if let Storage::Flat(dq) = &mut self.list.storage {
                dq.insert(phys, value);
                if let Cursor::Flat(i) = &mut self.traverse {
                    if *i >= phys {
                        *i += 1;
                    }
                }
                return true;
            }
        }
        match &mut self.list.storage {
            Storage::Linked(ln) => {
                let Some(element) = ln.offset(index, lifo) else {
                    return false;
                };
                ln.insert_before(&element, value);
                true
            }
            Storage::Flat(_) => unreachable!("handled above"),
        }
    }

    #[inline]
    fn rewind_cursor(&self, flags: i64) -> (Cursor, i64) {
        match &self.list.storage {
            Storage::Flat(dq) => {
                let len = dq.len();
                if flags & IT_LIFO != 0 {
                    let cur = len.checked_sub(1).map_or(Cursor::None, Cursor::Flat);
                    (cur, to_long(len) - 1)
                } else {
                    let cur = if len == 0 {
                        Cursor::None
                    } else {
                        Cursor::Flat(0)
                    };
                    (cur, 0)
                }
            }
            Storage::Linked(ln) => {
                if flags & IT_LIFO != 0 {
                    (
                        ln.tail().map_or(Cursor::None, Cursor::Linked),
                        to_long(ln.count) - 1,
                    )
                } else {
                    (ln.head.clone().map_or(Cursor::None, Cursor::Linked), 0)
                }
            }
        }
    }

    #[inline]
    fn rewind(&mut self) {
        let (cur, pos) = self.rewind_cursor(self.flags);
        self.traverse = cur;
        self.position = pos;
    }

    #[inline]
    fn current_value(&self) -> Value {
        match (&self.traverse, &self.list.storage) {
            (Cursor::None, _) | (Cursor::Flat(_), Storage::Linked(_)) => Value::Null,
            (Cursor::Flat(idx), Storage::Flat(dq)) => {
                dq.get(*idx).map_or(Value::Null, Value::deref)
            }
            (Cursor::Linked(n), _) => n.borrow().data.as_ref().map_or(Value::Null, Value::deref),
        }
    }

    #[inline]
    fn move_forward(&mut self, is_prev: bool) -> Option<Value> {
        let flags = if is_prev {
            self.flags ^ IT_LIFO
        } else {
            self.flags
        };
        if let Cursor::Flat(idx) = self.traverse {
            if flags & IT_DELETE != 0 && self.has_live_iterators() {
                self.materialize();
            } else if let Storage::Flat(dq) = &mut self.list.storage {
                let (next_cur, garbage) = flat_move_forward(dq, idx, &mut self.position, flags);
                self.traverse = next_cur;
                return garbage;
            }
        }
        match &mut self.list.storage {
            Storage::Linked(ln) => {
                let Cursor::Linked(old) = std::mem::replace(&mut self.traverse, Cursor::None)
                else {
                    return None;
                };
                let mut ptr = Some(old);
                let g = linked_move_forward(ln, &mut ptr, &mut self.position, flags);
                self.traverse = ptr.map_or(Cursor::None, Cursor::Linked);
                g
            }
            Storage::Flat(_) => None,
        }
    }

    #[inline]
    fn move_forward_iter(
        &mut self,
        cursor: &Rc<RefCell<Cursor>>,
        pos: &mut i64,
        flags: i64,
    ) -> Option<Value> {
        let flat_idx = match &*cursor.borrow() {
            Cursor::None => return None,
            Cursor::Flat(idx) => Some(*idx),
            Cursor::Linked(_) => None,
        };
        if let Some(idx) = flat_idx {
            if flags & IT_DELETE != 0 && !self.only_this_cursor_active(cursor) {
                self.materialize();
            } else if let Storage::Flat(dq) = &mut self.list.storage {
                let (next_cur, garbage) = flat_move_forward(dq, idx, pos, flags);
                *cursor.borrow_mut() = next_cur;
                return garbage;
            }
        }
        match &mut self.list.storage {
            Storage::Linked(ln) => {
                let old = {
                    let mut c = cursor.borrow_mut();
                    match std::mem::replace(&mut *c, Cursor::None) {
                        Cursor::Linked(n) => n,
                        Cursor::None | Cursor::Flat(_) => return None,
                    }
                };
                let mut ptr = Some(old);
                let g = linked_move_forward(ln, &mut ptr, pos, flags);
                *cursor.borrow_mut() = ptr.map_or(Cursor::None, Cursor::Linked);
                g
            }
            Storage::Flat(_) => None,
        }
    }
}

/// `spl_dllist_it_helper_move_forward` on a `Storage::Flat` deque when no
/// other cursor can observe a detached node; returns any `IT_DELETE` removed
/// value for dropping after the state borrow ends.
#[inline]
fn flat_move_forward(
    dq: &mut VecDeque<Value>,
    idx: usize,
    pos: &mut i64,
    flags: i64,
) -> (Cursor, Option<Value>) {
    if flags & IT_LIFO != 0 {
        *pos -= 1;
        let next = idx.checked_sub(1).map_or(Cursor::None, Cursor::Flat);
        let garbage = if flags & IT_DELETE != 0 {
            dq.pop_back()
        } else {
            None
        };
        (next, garbage)
    } else {
        let len = dq.len();
        if flags & IT_DELETE != 0 {
            // `old->next` was at `idx + 1`; after `pop_front()` removes `0`,
            // that element sits at index `idx`.
            let next = if idx + 1 < len {
                Cursor::Flat(idx)
            } else {
                Cursor::None
            };
            (next, dq.pop_front())
        } else {
            *pos += 1;
            let next = if idx + 1 < len {
                Cursor::Flat(idx + 1)
            } else {
                Cursor::None
            };
            (next, None)
        }
    }
}

/// `spl_dllist_it_helper_move_forward` on `Storage::Linked`; returns the
/// removed value (to be dropped by the caller after releasing borrows).
fn linked_move_forward(
    list: &mut LinkedNodes,
    ptr: &mut Option<NodeRef>,
    pos: &mut i64,
    flags: i64,
) -> Option<Value> {
    let old = ptr.take()?;
    let mut garbage = None;
    if flags & IT_LIFO != 0 {
        *ptr = prev_of(&old);
        *pos -= 1;
        if flags & IT_DELETE != 0 {
            garbage = list.pop();
        }
    } else {
        *ptr = next_of(&old);
        if flags & IT_DELETE != 0 {
            garbage = list.shift();
        } else {
            *pos += 1;
        }
    }
    garbage
}

fn out_of_range(a: &Args<'_>) -> RuntimeError {
    a.arg_error("OutOfRangeException", 0, "is out of range")
}

fn invalid_offset(a: &Args<'_>) -> RuntimeError {
    a.arg_error("OutOfRangeException", 0, "is an invalid offset")
}

/// Whether `v` is a scalar that cannot invoke user PHP during `serialize()`.
fn is_plain_scalar(v: &Value) -> bool {
    matches!(
        v.kind(),
        Kind::Undef | Kind::Null | Kind::Bool(_) | Kind::Int(_) | Kind::Float(_) | Kind::Str(_)
    )
}

enum SerPlan {
    Flat(i64, Vec<Value>),
    Linked(i64, Option<NodeRef>),
}

/// Legacy `SplDoublyLinkedList::serialize()` encoding for scalar-only `Flat`
/// lists (`<flags>:<elem0>:<elem1>...`).
fn serialize_plain(
    flags: i64,
    vals: &[Value],
    ctx: &mut (impl php_runtime::RuntimeContext + ?Sized),
) -> RtResult<Vec<u8>> {
    let mut buf = php_runtime::serialize::serialize(&Value::Int(flags), ctx)?;
    for data in vals {
        buf.push(b':');
        buf.extend(php_runtime::serialize::serialize(data, ctx)?);
    }
    Ok(buf)
}

/// `top()` (`tail`) or `bottom()` of a non-empty list, as [`list_method`]
/// answers it; `None` otherwise.
pub(crate) fn quick_peek(st: &SplObject, tail: bool) -> Option<Value> {
    st.dllist_ref(|d| d.peek(tail)).flatten()
}

/// `push()` (`tail`) or `unshift()` of a value that is no reference, as
/// [`list_method`] does it; `None`: nothing was done.
pub(crate) fn quick_add(st: &SplObject, tail: bool, value: &Value) -> Option<Value> {
    if value.is_reference() {
        return None;
    }
    st.dllist(|d| {
        if tail {
            d.push(value.clone());
        } else {
            d.unshift(value.clone());
        }
    })
    .ok()?;
    Some(Value::Null)
}

/// `pop()` (`tail`) or `shift()` of a list that has an element, as
/// [`list_method`] does it; `None` for an empty one (its exception is
/// the handler's).
pub(crate) fn quick_take(st: &SplObject, tail: bool) -> Option<Value> {
    st.dllist(|d| if tail { d.pop() } else { d.shift() })
        .ok()
        .flatten()
}

/// `count()`, as [`list_method`] answers it.
pub(crate) fn quick_count(st: &SplObject) -> Option<Value> {
    st.dllist_ref(|d| Value::Int(to_long(d.list.len())))
}

/// `isEmpty()` when `count()` is not overridden by a user subclass (checked by
/// caller via [`crate::QuickRead::native_method`]).
pub(crate) fn quick_is_empty(st: &SplObject) -> Option<Value> {
    st.dllist_ref(|d| Value::Bool(d.list.is_empty()))
}

/// `valid()`, as [`list_method`] answers it.
pub(crate) fn quick_valid(st: &SplObject) -> Option<Value> {
    st.dllist_ref(|d| Value::Bool(d.traverse.is_some()))
}

/// `current()`, as [`list_method`] answers it.
pub(crate) fn quick_current(st: &SplObject) -> Option<Value> {
    st.dllist_ref(DlList::current_value)
}

/// `key()`, as [`list_method`] answers it.
pub(crate) fn quick_key(st: &SplObject) -> Option<Value> {
    st.dllist_ref(|d| Value::Int(d.position))
}

/// `rewind()`, as [`list_method`] does it.
pub(crate) fn quick_rewind(st: &SplObject) -> Option<Value> {
    st.dllist(DlList::rewind).ok()?;
    Some(Value::Null)
}

/// `next()`, as [`list_method`] does it; drops any `IT_DELETE` removed element
/// after releasing the state borrow.
pub(crate) fn quick_next(st: &SplObject) -> Option<Value> {
    let garbage = st.dllist(|d| d.move_forward(false)).ok()?;
    drop(garbage);
    Some(Value::Null)
}

/// `offsetExists($index)` for an integer index, as [`list_method`] answers it;
/// `None` for non-integer offsets (coercions and `TypeError` are the
/// handler's).
pub(crate) fn quick_exists(st: &SplObject, index: &Value) -> Option<Value> {
    let Kind::Int(index) = index.kind() else {
        return None;
    };
    st.dllist_ref(|d| Value::Bool(*index >= 0 && *index < to_long(d.list.len())))
}

/// `offsetGet($index)` for an in-range integer index, as [`list_method`]
/// answers it; `None` otherwise (`OutOfRangeException` and `TypeError` are
/// the handler's).
pub(crate) fn quick_get(st: &SplObject, index: &Value) -> Option<Value> {
    let Kind::Int(index) = index.kind() else {
        return None;
    };
    st.dllist_ref(|d| d.offset_get(*index).ok()).flatten()
}

/// `offsetSet($index, $value)` for an in-range integer index or `null`
/// (append) and a non-reference value; drops any replaced value after
/// releasing the state borrow. `None` otherwise (nothing done).
pub(crate) fn quick_set(st: &SplObject, index: &Value, value: &Value) -> Option<Value> {
    if value.is_reference() {
        return None;
    }
    let idx = match index.kind() {
        Kind::Null => None,
        Kind::Int(i) => Some(*i),
        _ => return None,
    };
    let garbage = st
        .dllist(|d| d.offset_set(idx, value.clone()).ok())
        .ok()
        .flatten()?;
    drop(garbage);
    Some(Value::Null)
}

/// Whether the element at `index` can be let go of here: no destructor runs,
/// which would see the call of the method. `false` also when there is none.
fn goes_quietly(d: &DlList, index: i64) -> bool {
    // (Its handle here and the list's: the only ones when it goes for good.)
    d.offset_get(index).is_ok_and(|v| match v.kind() {
        Kind::Object(o) => o.strong_count() > 2,
        Kind::Array(a) => a.refcount() > 2,
        Kind::Reference(_) => false,
        _ => true,
    })
}

/// `$list[$i]` for an integer index in range, as `offsetGet()` answers it.
pub(crate) fn quick_element(d: &DlList, index: &Value) -> Option<Value> {
    let Kind::Int(index) = index.kind() else {
        return None;
    };
    d.offset_get(*index).ok()
}

/// `$list[] = $v`, or `$list[$i] = $v` for an integer index in range, as
/// `offsetSet()` does it; `false`, and nothing done, otherwise. So for an
/// element whose destructor would run: it sees the call of `offsetSet()`.
pub(crate) fn quick_store(d: &mut DlList, index: Option<&Value>, value: &Value) -> bool {
    if value.is_reference() {
        return false;
    }
    let index = match index.map(Value::kind) {
        None | Some(Kind::Null) => None,
        Some(Kind::Int(i)) if goes_quietly(d, *i) => Some(*i),
        Some(_) => return false,
    };
    d.offset_set(index, value.clone()).is_ok()
}

/// `isset($list[$i])` (the index is in range, whatever is there) or
/// `!empty($list[$i])` for an integer index.
pub(crate) fn quick_has(d: &DlList, index: &Value, what: crate::QuickHas) -> Option<bool> {
    let Kind::Int(index) = index.kind() else {
        return None;
    };
    if *index < 0 || *index >= to_long(d.list.len()) {
        return Some(false);
    }
    match what {
        crate::QuickHas::NotEmpty => crate::plain_truth(&d.offset_get(*index).ok()?),
        _ => Some(true),
    }
}

/// `offsetUnset($index)` for an in-range integer index; drops the removed
/// value after releasing the state borrow. `None` otherwise (nothing done).
pub(crate) fn quick_unset(st: &SplObject, index: &Value) -> Option<Value> {
    let Kind::Int(index) = index.kind() else {
        return None;
    };
    let garbage = st.dllist(|d| d.offset_unset(*index).ok()).ok().flatten()?;
    drop(garbage);
    Some(Value::Null)
}

/// `SplDoublyLinkedList` / `SplQueue` methods. `method` is lowercase.
pub(crate) fn call(
    host: &mut dyn SplHost,
    class: &str,
    method: &str,
    this: Option<&Obj>,
    args: &[Value],
) -> Option<RtResult<Value>> {
    let this = match this_obj(this) {
        Ok(t) => t,
        Err(e) => return Some(Err(e)),
    };
    if class == "SplQueue" {
        let m = match method {
            "enqueue" => "push",
            "dequeue" => "shift",
            _ => return None,
        };
        let func = if m == "push" {
            "SplQueue::enqueue"
        } else {
            "SplQueue::dequeue"
        };
        return Some(list_method(host, this, m, func, args));
    }
    let func = match method {
        "push" => "SplDoublyLinkedList::push",
        "unshift" => "SplDoublyLinkedList::unshift",
        "pop" => "SplDoublyLinkedList::pop",
        "shift" => "SplDoublyLinkedList::shift",
        "top" => "SplDoublyLinkedList::top",
        "bottom" => "SplDoublyLinkedList::bottom",
        "count" => "SplDoublyLinkedList::count",
        "isempty" => "SplDoublyLinkedList::isEmpty",
        "setiteratormode" => "SplDoublyLinkedList::setIteratorMode",
        "getiteratormode" => "SplDoublyLinkedList::getIteratorMode",
        "offsetexists" => "SplDoublyLinkedList::offsetExists",
        "offsetget" => "SplDoublyLinkedList::offsetGet",
        "offsetset" => "SplDoublyLinkedList::offsetSet",
        "offsetunset" => "SplDoublyLinkedList::offsetUnset",
        "key" => "SplDoublyLinkedList::key",
        "prev" => "SplDoublyLinkedList::prev",
        "next" => "SplDoublyLinkedList::next",
        "valid" => "SplDoublyLinkedList::valid",
        "rewind" => "SplDoublyLinkedList::rewind",
        "current" => "SplDoublyLinkedList::current",
        "serialize" => "SplDoublyLinkedList::serialize",
        "unserialize" => "SplDoublyLinkedList::unserialize",
        "__serialize" => "SplDoublyLinkedList::__serialize",
        "__unserialize" => "SplDoublyLinkedList::__unserialize",
        "add" => "SplDoublyLinkedList::add",
        "__debuginfo" => "SplDoublyLinkedList::__debugInfo",
        _ => return None,
    };
    Some(list_method(host, this, method, func, args))
}

#[allow(clippy::too_many_lines)]
fn list_method(
    host: &mut dyn SplHost,
    this: &Obj,
    method: &str,
    func: &str,
    args: &[Value],
) -> RtResult<Value> {
    let st = state_of(host, this)?;
    match method {
        "push" | "unshift" => {
            let a = Args::new(func, args, &["value"], 1, Some(1))?;
            let v = a.raw(0);
            st.dllist(|d| {
                if method == "push" {
                    d.push(v);
                } else {
                    d.unshift(v);
                }
            })?;
            Ok(Value::Null)
        }
        "pop" | "shift" => {
            Args::none(func, args)?;
            let v = st.dllist(|d| if method == "pop" { d.pop() } else { d.shift() })?;
            v.ok_or_else(|| {
                runtime(if method == "pop" {
                    "Can't pop from an empty datastructure"
                } else {
                    "Can't shift from an empty datastructure"
                })
            })
        }
        "top" | "bottom" => {
            Args::none(func, args)?;
            let v = st.dllist(|d| d.peek(method == "top"))?;
            v.ok_or_else(|| runtime("Can't peek at an empty datastructure"))
        }
        "count" => {
            Args::none(func, args)?;
            st.dllist(|d| Value::Int(to_long(d.list.len())))
        }
        "isempty" => {
            Args::none(func, args)?;
            let n = count_elements(host, this, &st)?;
            Ok(Value::Bool(n == 0))
        }
        "setiteratormode" => {
            let a = Args::new(func, args, &["mode"], 1, Some(1))?;
            let value = a.long(host, 0)?;
            st.dllist(|d| {
                if d.flags & IT_FIX != 0 && (d.flags & IT_LIFO) != (value & IT_LIFO) {
                    return Err(runtime(
                        "Iterators' LIFO/FIFO modes for SplStack/SplQueue objects are frozen",
                    ));
                }
                d.flags = (value & IT_MASK) | (d.flags & IT_FIX);
                Ok(Value::Int(d.flags))
            })?
        }
        "getiteratormode" => {
            Args::none(func, args)?;
            st.dllist(|d| Value::Int(d.flags))
        }
        "offsetexists" => {
            let a = Args::new(func, args, &["index"], 1, Some(1))?;
            let index = a.long(host, 0)?;
            st.dllist(|d| Value::Bool(index >= 0 && index < to_long(d.list.len())))
        }
        "offsetget" => {
            let a = Args::new(func, args, &["index"], 1, Some(1))?;
            let index = a.long(host, 0)?;
            match st.dllist(|d| d.offset_get(index))? {
                Ok(v) => Ok(v),
                Err(0) => Err(out_of_range(&a)),
                Err(_) => Err(invalid_offset(&a)),
            }
        }
        "offsetset" => {
            let a = Args::new(func, args, &["index", "value"], 2, Some(2))?;
            let index = a.long_or_null(host, 0)?;
            let value = a.raw(1);
            match st.dllist(|d| d.offset_set(index, value))? {
                Ok(garbage) => {
                    drop(garbage);
                    Ok(Value::Null)
                }
                Err(0) => Err(out_of_range(&a)),
                Err(_) => Err(invalid_offset(&a)),
            }
        }
        "offsetunset" => {
            let a = Args::new(func, args, &["index"], 1, Some(1))?;
            let index = a.long(host, 0)?;
            match st.dllist(|d| d.offset_unset(index))? {
                Ok(garbage) => {
                    drop(garbage);
                    Ok(Value::Null)
                }
                Err(0) => Err(out_of_range(&a)),
                Err(_) => Err(invalid_offset(&a)),
            }
        }
        "key" => {
            Args::none(func, args)?;
            st.dllist(|d| Value::Int(d.position))
        }
        "prev" | "next" => {
            Args::none(func, args)?;
            let garbage = st.dllist(|d| d.move_forward(method == "prev"))?;
            drop(garbage);
            Ok(Value::Null)
        }
        "valid" => {
            Args::none(func, args)?;
            st.dllist(|d| Value::Bool(d.traverse.is_some()))
        }
        "rewind" => {
            Args::none(func, args)?;
            st.dllist(DlList::rewind)?;
            Ok(Value::Null)
        }
        "current" => {
            Args::none(func, args)?;
            st.dllist(|d| d.current_value())
        }
        "serialize" => {
            Args::none(func, args)?;
            let plan = st.dllist(|d| {
                let plain_flat = match &d.list.storage {
                    Storage::Flat(dq) => dq.iter().all(is_plain_scalar),
                    Storage::Linked(_) => false,
                };
                if plain_flat {
                    let vals = match &d.list.storage {
                        Storage::Flat(dq) => dq.iter().cloned().collect(),
                        Storage::Linked(_) => unreachable!("checked above"),
                    };
                    SerPlan::Flat(d.flags, vals)
                } else {
                    d.materialize();
                    let head = match &d.list.storage {
                        Storage::Linked(ln) => ln.head.clone(),
                        Storage::Flat(_) => unreachable!("materialized above"),
                    };
                    SerPlan::Linked(d.flags, head)
                }
            })?;
            match plan {
                SerPlan::Flat(flags, vals) => {
                    Ok(Value::Str(serialize_plain(flags, &vals, host)?.into()))
                }
                SerPlan::Linked(flags, head) => {
                    let mut buf = php_runtime::serialize::serialize(&Value::Int(flags), host)?;
                    let mut current = head;
                    while let Some(node) = current {
                        buf.push(b':');
                        let next = next_of(&node);
                        let data = node.borrow().data.clone().unwrap_or_default();
                        buf.extend(php_runtime::serialize::serialize(&data, host)?);
                        // Stop when the next element was removed meanwhile
                        // (`SPL_LLIST_CHECK_DELREF_EX(next, break)`).
                        if next.as_ref().is_some_and(|n| n.borrow().data.is_none()) {
                            break;
                        }
                        current = next;
                    }
                    Ok(Value::Str(buf.into()))
                }
            }
        }
        "unserialize" => {
            let a = Args::new(func, args, &["data"], 1, Some(1))?;
            let data = a.str(host, 0)?;
            unserialize_legacy(host, &st, data.as_bytes())?;
            Ok(Value::Null)
        }
        "__serialize" => {
            Args::none(func, args)?;
            let (flags, values) = st.dllist(|d| (d.flags, d.list.values()))?;
            let props = host.std_properties(this);
            Ok(Value::Array(ZArray::from_values([
                Value::Int(flags),
                Value::Array(ZArray::from_values(values)),
                Value::Array(ZArray::from_table(props.to_symtable())),
            ])))
        }
        "__unserialize" => {
            let a = Args::new(func, args, &["data"], 1, Some(1))?;
            let data = a.array(0)?;
            let flags = data.get_int(0).cloned();
            let storage = data.get_int(1).cloned();
            let members = data.get_int(2).cloned();
            let (Some(Kind::Int(&flags)), Some(Kind::Array(storage)), Some(Kind::Array(members))) = (
                flags.as_ref().map(Value::kind),
                storage.as_ref().map(Value::kind),
                members.as_ref().map(Value::kind),
            ) else {
                return Err(unexpected_value(
                    "Incomplete or ill-typed serialization data",
                ));
            };
            st.dllist(|d| {
                d.flags = flags;
                for v in storage.values() {
                    d.push(v.clone());
                }
            })?;
            host.properties_load(this, members)?;
            Ok(Value::Null)
        }
        "add" => {
            let a = Args::new(func, args, &["index", "value"], 2, Some(2))?;
            let index = a.long(host, 0)?;
            let value = a.raw(1);
            if st.dllist(|d| d.add(index, value))? {
                Ok(Value::Null)
            } else {
                Err(out_of_range(&a))
            }
        }
        "__debuginfo" => {
            Args::none(func, args)?;
            debug_info(host, this, &st).map(Value::Array)
        }
        _ => Err(RuntimeError::Error(format!(
            "Call to undefined method {func}()"
        ))),
    }
}

fn unserialize_legacy(host: &mut dyn SplHost, st: &SplObject, buf: &[u8]) -> RtResult<()> {
    if buf.is_empty() {
        return Ok(());
    }
    let old: Vec<Value> = st.dllist(|d| {
        let mut out = Vec::with_capacity(d.list.len());
        while let Some(v) = d.pop() {
            out.push(v);
        }
        out
    })?;
    drop(old);
    let err = |p: usize| unexpected_value(format!("Error at offset {p} of {} bytes", buf.len()));
    let mut p = 0usize;
    let (flags, np) = serial::unserialize_at(host, buf, p).map_err(err)?;
    let Owned::Int(flags) = flags.into_owned() else {
        return Err(err(np));
    };
    p = np;
    st.dllist(|d| d.flags = flags)?;
    while buf.get(p) == Some(&b':') {
        p += 1;
        let (elem, np) = serial::unserialize_at(host, buf, p).map_err(err)?;
        p = np;
        st.dllist(|d| d.push(elem))?;
    }
    if p < buf.len() {
        return Err(err(p));
    }
    Ok(())
}

/// `spl_dllist_object_get_debug_info`.
pub fn debug_info(host: &mut dyn SplHost, this: &Obj, st: &SplObject) -> RtResult<ZArray> {
    let props = host.std_properties(this);
    let mut out: HashTable = (*props).clone();
    let (flags, values) = st.dllist(|d| (d.flags, d.list.values()))?;
    out.insert(
        ArrayKey::Str(private_prop("SplDoublyLinkedList", "flags")),
        Value::Int(flags),
    );
    out.insert(
        ArrayKey::Str(private_prop("SplDoublyLinkedList", "dllist")),
        Value::Array(ZArray::from_values(values)),
    );
    Ok(ZArray::from_table(out))
}

/// `count_elements` handler.
pub fn count_elements(host: &mut dyn SplHost, obj: &Obj, st: &Rc<SplObject>) -> RtResult<i64> {
    if host.has_user_method(obj, "count") {
        let r = host.call_method(obj, "count", &[])?;
        return r.to_long(host);
    }
    st.dllist(|d| to_long(d.list.len()))
}

/// The `foreach` iterator (`spl_dllist_it`): starts at the object's
/// current traverse position with the object's mode.
#[derive(Debug)]
pub struct DlListIter {
    st: Rc<SplObject>,
    cursor: Rc<RefCell<Cursor>>,
    pos: i64,
    flags: i64,
}

impl DlListIter {
    /// Creates the iterator.
    pub fn new(st: Rc<SplObject>) -> RtResult<Self> {
        let (cursor, pos, flags) = st.dllist(|d| {
            let cursor = Rc::new(RefCell::new(d.traverse.clone()));
            if d.list.is_flat() {
                d.register_iterator(&cursor);
            }
            (cursor, d.position, d.flags & IT_MASK)
        })?;
        Ok(DlListIter {
            st,
            cursor,
            pos,
            flags,
        })
    }
}

impl DlListIter {
    /// The step over a list in one piece that keeps its elements: what
    /// [`DlList::move_forward_iter`] does there, and the element. `None`,
    /// and nothing done, for all else.
    #[inline]
    fn flat_step(&mut self, advance: bool, value: &mut Value) -> Option<QuickStep> {
        let mut cursor = self.cursor.try_borrow_mut().ok()?;
        let Cursor::Flat(at) = *cursor else {
            return None;
        };
        let lifo = self.flags & IT_LIFO != 0;
        let (at, item) = self.st.dllist_ref(|d| {
            let Storage::Flat(dq) = &d.list.storage else {
                return None;
            };
            let at = match (advance, lifo) {
                (false, _) => Some(at),
                (true, false) => Some(at + 1),
                (true, true) => at.checked_sub(1),
            };
            Some((at, at.and_then(|at| dq.get(at)).cloned()))
        })??;
        if advance {
            self.pos += if lifo { -1 } else { 1 };
        }
        Some(if let (Some(at), Some(item)) = (at, item) {
            *cursor = Cursor::Flat(at);
            *value = item;
            QuickStep::Item
        } else {
            if advance {
                *cursor = Cursor::None;
            }
            QuickStep::End
        })
    }
}

impl Drop for DlListIter {
    fn drop(&mut self) {
        let ptr = Rc::as_ptr(&self.cursor);
        let _ = self.st.dllist(|d| d.unregister_iterator(ptr));
    }
}

impl ObjectIterator for DlListIter {
    fn rewind(&mut self, _host: &mut dyn SplHost) -> RtResult<()> {
        let flags = self.flags;
        let (cur, pos) = self.st.dllist(|d| d.rewind_cursor(flags))?;
        *self.cursor.borrow_mut() = cur;
        self.pos = pos;
        Ok(())
    }
    fn valid(&mut self, _host: &mut dyn SplHost) -> RtResult<bool> {
        Ok(self.cursor.borrow().is_some())
    }
    fn current(&mut self, _host: &mut dyn SplHost) -> RtResult<Option<Value>> {
        let flat_idx = match &*self.cursor.borrow() {
            Cursor::None => return Ok(None),
            Cursor::Flat(idx) => *idx,
            Cursor::Linked(n) => return Ok(n.borrow().data.clone()),
        };
        self.st.dllist(|d| d.flat_get(flat_idx).cloned())
    }
    fn key(&mut self, _host: &mut dyn SplHost) -> RtResult<Option<Value>> {
        Ok(Some(Value::Int(self.pos)))
    }
    fn next(&mut self, _host: &mut dyn SplHost) -> RtResult<()> {
        let flags = self.flags;
        let mut pos = self.pos;
        let garbage = self
            .st
            .dllist(|d| d.move_forward_iter(&self.cursor, &mut pos, flags))?;
        self.pos = pos;
        drop(garbage);
        Ok(())
    }
    fn supports_fetch(&self) -> bool {
        true
    }
    fn quick_rewind(&mut self) -> bool {
        let flags = self.flags;
        let Ok((cur, pos)) = self.st.dllist(|d| d.rewind_cursor(flags)) else {
            return false;
        };
        *self.cursor.borrow_mut() = cur;
        self.pos = pos;
        true
    }
    /// The step on the list and the iterator's own cursor: nothing of it
    /// needs a host.
    fn quick_fetch(
        &mut self,
        advance: bool,
        value: &mut Value,
        key: Option<&mut Value>,
    ) -> QuickStep {
        let flags = self.flags;
        if flags & IT_DELETE == 0 {
            if let Some(step) = self.flat_step(advance, value) {
                if let (QuickStep::Item, Some(key)) = (step, key) {
                    *key = Value::Int(self.pos);
                }
                return step;
            }
        }
        if advance && flags & IT_DELETE != 0 {
            let mut pos = self.pos;
            let Ok(garbage) = self
                .st
                .dllist(|d| d.move_forward_iter(&self.cursor, &mut pos, flags))
            else {
                return QuickStep::No;
            };
            self.pos = pos;
            drop(garbage);
        }
        let mut pos = self.pos;
        let do_advance = advance && flags & IT_DELETE == 0;
        let res = self.st.dllist(|d| {
            if do_advance {
                let _ = d.move_forward_iter(&self.cursor, &mut pos, flags);
            }
            match &*self.cursor.borrow() {
                Cursor::None => None,
                Cursor::Flat(idx) => d.flat_get(*idx).cloned(),
                Cursor::Linked(n) => Some(n.borrow().data.clone().unwrap_or_default()),
            }
        });
        let Ok(item) = res else {
            return QuickStep::No;
        };
        self.pos = pos;
        let Some(item) = item else {
            return QuickStep::End;
        };
        *value = item;
        if let Some(key) = key {
            *key = Value::Int(pos);
        }
        QuickStep::Item
    }
}

#[cfg(test)]
mod tests {
    use super::{
        quick_add, quick_count, quick_current, quick_exists, quick_get, quick_is_empty, quick_key,
        quick_next, quick_peek, quick_rewind, quick_set, quick_take, quick_unset, quick_valid,
        serialize_plain, DlList, DlListIter, IT_DELETE, IT_FIFO, IT_LIFO,
    };
    use crate::host::{ObjectIterator, QuickStep};
    use crate::object::{create_canonical_state, SplObject};
    use php_runtime::serialize::{unserialize_partial, UnserializeOptions};
    use php_runtime::{CollectingContext, Kind, PhpRef, Value, ZArray};
    use std::rc::Rc;

    fn make_list(base: &'static str) -> Rc<SplObject> {
        create_canonical_state(base)
    }

    fn collect_iter_quick(st: &Rc<SplObject>) -> Vec<(i64, Value)> {
        let mut it = DlListIter::new(st.clone()).expect("iter");
        assert!(it.quick_rewind());
        let mut out = Vec::new();
        let mut advance = false;
        loop {
            let mut val = Value::Null;
            let mut key = Value::Null;
            match it.quick_fetch(advance, &mut val, Some(&mut key)) {
                QuickStep::Item => {
                    out.push((key.as_int().expect("int key"), val));
                    advance = true;
                }
                QuickStep::End => break,
                QuickStep::No => panic!("unexpected QuickStep::No"),
            }
        }
        out
    }

    #[test]
    fn flat_mode_core_operations_fifo_and_lifo() {
        let mut d = DlList::new("SplDoublyLinkedList");
        assert!(d.list.is_flat());
        assert!(d.list.is_empty());
        assert_eq!(d.pop(), None);
        assert_eq!(d.shift(), None);
        assert_eq!(d.peek(true), None);
        assert_eq!(d.peek(false), None);

        // push / unshift / top / bottom
        d.push(Value::Int(20));
        d.push(Value::Int(30));
        d.unshift(Value::Int(10));
        assert!(d.list.is_flat());
        assert_eq!(d.list.len(), 3);
        assert_eq!(d.peek(false), Some(Value::Int(10)));
        assert_eq!(d.peek(true), Some(Value::Int(30)));

        // FIFO offsetGet / offsetSet / add / offsetUnset
        assert_eq!(d.offset_get(0), Ok(Value::Int(10)));
        assert_eq!(d.offset_get(2), Ok(Value::Int(30)));
        assert_eq!(d.offset_get(-1), Err(0));
        assert_eq!(d.offset_get(3), Err(0));
        assert_eq!(
            d.offset_set(Some(1), Value::Int(25)),
            Ok(Some(Value::Int(20)))
        );
        assert_eq!(d.offset_set(None, Value::Int(40)), Ok(None));
        assert!(d.add(1, Value::Int(15)));
        assert!(d.add(5, Value::Int(50)));
        assert!(!d.add(-1, Value::Int(0)));
        assert!(!d.add(7, Value::Int(0)));
        assert_eq!(
            d.list.values(),
            vec![
                Value::Int(10),
                Value::Int(15),
                Value::Int(25),
                Value::Int(30),
                Value::Int(40),
                Value::Int(50),
            ]
        );
        assert_eq!(d.offset_unset(1), Ok(Some(Value::Int(15))));
        assert_eq!(d.offset_unset(99), Err(0));
        assert_eq!(d.pop(), Some(Value::Int(50)));
        assert_eq!(d.shift(), Some(Value::Int(10)));
        assert!(d.list.is_flat());

        // LIFO (SplStack) indexing and `add` semantics
        let mut s = DlList::new("SplStack");
        s.push(Value::from("a"));
        s.push(Value::from("b"));
        s.push(Value::from("c"));
        assert_eq!(s.offset_get(0), Ok(Value::from("c")));
        assert_eq!(s.offset_get(2), Ok(Value::from("a")));
        // LIFO add(0, x) inserts physically before tail ("c") -> [a, b, x, c]
        assert!(s.add(0, Value::from("before_c")));
        assert_eq!(
            s.list.values(),
            vec![
                Value::from("a"),
                Value::from("b"),
                Value::from("before_c"),
                Value::from("c"),
            ]
        );
        // LIFO add(len, x) appends at tail -> [a, b, before_c, c, top]
        assert!(s.add(4, Value::from("top")));
        assert_eq!(s.offset_get(0), Ok(Value::from("top")));
        assert_eq!(s.offset_unset(0), Ok(Some(Value::from("top"))));
        assert!(s.list.is_flat());
    }

    #[test]
    fn flat_mode_fifo_lifo_delete_iteration_stays_flat() {
        // FIFO keep
        let st = make_list("SplDoublyLinkedList");
        for i in 1..=4 {
            assert_eq!(quick_add(&st, true, &Value::Int(i)), Some(Value::Null));
        }
        assert_eq!(
            collect_iter_quick(&st),
            vec![
                (0, Value::Int(1)),
                (1, Value::Int(2)),
                (2, Value::Int(3)),
                (3, Value::Int(4)),
            ]
        );
        assert!(st.dllist(|d| d.list.is_flat()).unwrap());

        // LIFO keep
        st.dllist(|d| d.flags = IT_LIFO).unwrap();
        assert_eq!(
            collect_iter_quick(&st),
            vec![
                (3, Value::Int(4)),
                (2, Value::Int(3)),
                (1, Value::Int(2)),
                (0, Value::Int(1)),
            ]
        );
        assert!(st.dllist(|d| d.list.is_flat()).unwrap());

        // FIFO + IT_DELETE via foreach stays flat
        st.dllist(|d| d.flags = IT_FIFO | IT_DELETE).unwrap();
        assert_eq!(
            collect_iter_quick(&st),
            vec![
                (0, Value::Int(1)),
                (0, Value::Int(2)),
                (0, Value::Int(3)),
                (0, Value::Int(4)),
            ]
        );
        assert!(st
            .dllist(|d| d.list.is_flat() && d.list.is_empty())
            .unwrap());

        // LIFO + IT_DELETE via internal cursor stays flat
        let st2 = make_list("SplStack");
        st2.dllist(|d| d.flags |= IT_DELETE).unwrap();
        for i in [10, 20, 30] {
            quick_add(&st2, true, &Value::Int(i));
        }
        quick_rewind(&st2);
        let mut seen = Vec::new();
        while quick_valid(&st2) == Some(Value::Bool(true)) {
            seen.push((
                quick_key(&st2).unwrap().as_int().unwrap(),
                quick_current(&st2).unwrap(),
            ));
            quick_next(&st2);
        }
        assert_eq!(
            seen,
            vec![
                (2, Value::Int(30)),
                (1, Value::Int(20)),
                (0, Value::Int(10))
            ]
        );
        assert!(st2
            .dllist(|d| d.list.is_flat() && d.list.is_empty())
            .unwrap());
    }

    #[test]
    fn detached_cursor_materialization_matches_linked_mode() {
        // Case 1: shift() removes element under internal cursor -> detached node
        // (valid=true, current=null, next() ends iteration).
        let run_shift_detach = |pre_materialize: bool| {
            let mut d = DlList::new("SplDoublyLinkedList");
            d.push(Value::Int(10));
            d.push(Value::Int(20));
            if pre_materialize {
                d.materialize();
            }
            d.rewind();
            let shifted = d.shift();
            let after_shift = (d.traverse.is_some(), d.current_value(), d.position);
            let _ = d.move_forward(false);
            let after_next = (d.traverse.is_some(), d.current_value(), d.position);
            assert!(!d.list.is_flat());
            (shifted, after_shift, after_next)
        };
        assert_eq!(run_shift_detach(false), run_shift_detach(true));
        let (shifted, after_shift, after_next) = run_shift_detach(false);
        assert_eq!(shifted, Some(Value::Int(10)));
        assert_eq!(after_shift, (true, Value::Null, 0));
        assert_eq!(after_next, (false, Value::Null, 1));

        // Case 2: bug #79151 pattern — LIFO | DELETE, rewind, unshift, pop, next
        let run_bug79151 = |pre_materialize: bool| {
            let mut d = DlList::new("SplDoublyLinkedList");
            d.flags = IT_LIFO | IT_DELETE;
            d.push(Value::Int(1));
            if pre_materialize {
                d.materialize();
            }
            d.rewind();
            d.unshift(Value::Int(2));
            let popped = d.pop();
            let before_next = (d.traverse.is_some(), d.current_value(), d.position);
            let deleted = d.move_forward(false);
            let after_next = (
                d.traverse.is_some(),
                d.current_value(),
                d.position,
                d.list.len(),
            );
            (popped, before_next, deleted, after_next)
        };
        assert_eq!(run_bug79151(false), run_bug79151(true));

        // Case 3: offsetUnset on internal cursor clears cursor immediately and
        // stays in Flat mode when no foreach iterator is active.
        let mut d = DlList::new("SplDoublyLinkedList");
        d.push(Value::Int(1));
        d.push(Value::Int(2));
        d.rewind();
        assert_eq!(d.offset_unset(0), Ok(Some(Value::Int(1))));
        assert!(d.list.is_flat());
        assert!(!d.traverse.is_some());
        assert_eq!(d.current_value(), Value::Null);
        assert_eq!(d.position, 0);
    }

    #[test]
    fn foreach_mutation_materializes_and_matches_linked_mode() {
        // Pattern A (dllist_002): pop() while iterating in foreach
        let run_pop_during_foreach = |pre_materialize: bool| {
            let st = make_list("SplDoublyLinkedList");
            for i in [2, 3, 4] {
                st.dllist(|d| d.push(Value::Int(i))).unwrap();
            }
            if pre_materialize {
                st.dllist(DlList::materialize).unwrap();
            }
            let mut it = DlListIter::new(st.clone()).unwrap();
            assert!(it.quick_rewind());
            let mut log = Vec::new();
            let mut adv = false;
            loop {
                let mut v = Value::Null;
                let mut k = Value::Null;
                match it.quick_fetch(adv, &mut v, Some(&mut k)) {
                    QuickStep::Item => {
                        let popped = st.dllist(DlList::pop).unwrap();
                        log.push((k.as_int().unwrap(), v, popped));
                        adv = true;
                    }
                    QuickStep::End => break,
                    QuickStep::No => panic!("unexpected QuickStep::No"),
                }
            }
            (log, st.dllist(|d| d.list.values()).unwrap())
        };
        let flat = run_pop_during_foreach(false);
        let linked = run_pop_during_foreach(true);
        assert_eq!(flat, linked);
        assert_eq!(
            flat.0,
            vec![
                (0, Value::Int(2), Some(Value::Int(4))),
                (1, Value::Int(3), Some(Value::Int(3))),
            ]
        );

        // Pattern B: offsetUnset(0) (current element) stops foreach; offsetUnset(1) skips next
        let run_unset_during_foreach = |unset_idx: i64, pre_materialize: bool| {
            let st = make_list("SplDoublyLinkedList");
            for s in ["a", "b", "c"] {
                st.dllist(|d| d.push(Value::from(s))).unwrap();
            }
            if pre_materialize {
                st.dllist(DlList::materialize).unwrap();
            }
            let mut it = DlListIter::new(st.clone()).unwrap();
            assert!(it.quick_rewind());
            let mut out = Vec::new();
            let mut adv = false;
            loop {
                let mut v = Value::Null;
                let mut k = Value::Null;
                match it.quick_fetch(adv, &mut v, Some(&mut k)) {
                    QuickStep::Item => {
                        if out.is_empty() {
                            let _ = st.dllist(|d| d.offset_unset(unset_idx)).unwrap();
                        }
                        out.push((k.as_int().unwrap(), v));
                        adv = true;
                    }
                    QuickStep::End => break,
                    QuickStep::No => panic!("unexpected QuickStep::No"),
                }
            }
            out
        };
        assert_eq!(
            run_unset_during_foreach(0, false),
            run_unset_during_foreach(0, true)
        );
        assert_eq!(
            run_unset_during_foreach(0, false),
            vec![(0, Value::from("a"))]
        );
        assert_eq!(
            run_unset_during_foreach(1, false),
            run_unset_during_foreach(1, true)
        );
        assert_eq!(
            run_unset_during_foreach(1, false),
            vec![(0, Value::from("a")), (1, Value::from("c"))]
        );
    }

    #[test]
    fn duplicate_gc_and_serialize_roundtrip_parity() {
        // GC traversal visits every element in order without bumping refcounts.
        let shared = ZArray::from_values([Value::Int(1), Value::Int(2)]);
        let mut flat = DlList::new("SplDoublyLinkedList");
        flat.push(Value::Array(shared.clone()));
        flat.push(Value::Int(42));
        assert_eq!(shared.refcount(), 2);

        let mut flat_seen = Vec::new();
        flat.list.for_each_value(|v| {
            if let Kind::Array(a) = v.kind() {
                assert_eq!(a.refcount(), 2);
            }
            flat_seen.push(v.clone());
        });

        let mut linked = flat.duplicate();
        assert!(linked.list.is_flat());
        assert!(linked.traverse.is_some());
        assert_eq!(linked.position, 0);
        linked.materialize();
        assert!(!linked.list.is_flat());

        let mut linked_seen = Vec::new();
        linked.list.for_each_value(|v| {
            linked_seen.push(v.clone());
        });
        assert_eq!(flat_seen, linked_seen);

        // Cloning a materialized list produces an independent Flat copy.
        let cloned = linked.duplicate();
        assert!(cloned.list.is_flat());
        assert_eq!(cloned.list.values(), linked.list.values());
        assert_eq!(cloned.flags, linked.flags);

        // Legacy serialize / unserialize round-trip on scalar Flat list.
        let mut ctx = CollectingContext::new();
        let vals = vec![
            Value::Int(7),
            Value::from("hi"),
            Value::Bool(true),
            Value::Null,
        ];
        let payload = serialize_plain(IT_LIFO, &vals, &mut ctx).expect("serialize");
        let opts = UnserializeOptions::default();
        let (flags_v, mut pos) = unserialize_partial(&payload, 0, &opts, &mut ctx)
            .expect("rt")
            .expect("flags");
        assert_eq!(flags_v, Value::Int(IT_LIFO));
        let mut decoded = DlList::new("SplDoublyLinkedList");
        decoded.flags = flags_v.as_int().unwrap();
        while payload.get(pos) == Some(&b':') {
            pos += 1;
            let (elem, np) = unserialize_partial(&payload, pos, &opts, &mut ctx)
                .expect("rt")
                .expect("elem");
            pos = np;
            decoded.push(elem);
        }
        assert_eq!(pos, payload.len());
        assert!(decoded.list.is_flat());
        assert_eq!(decoded.list.values(), vals);
    }

    #[test]
    fn quick_helpers_cover_methods_and_bail_on_edge_cases() {
        let st = make_list("SplDoublyLinkedList");
        assert_eq!(quick_count(&st), Some(Value::Int(0)));
        assert_eq!(quick_is_empty(&st), Some(Value::Bool(true)));
        assert_eq!(quick_peek(&st, true), None);
        assert_eq!(quick_peek(&st, false), None);
        assert_eq!(quick_take(&st, true), None);
        assert_eq!(quick_take(&st, false), None);

        assert_eq!(quick_add(&st, true, &Value::Int(1)), Some(Value::Null));
        assert_eq!(quick_add(&st, true, &Value::Int(2)), Some(Value::Null));
        assert_eq!(quick_add(&st, false, &Value::Int(0)), Some(Value::Null));
        assert_eq!(quick_count(&st), Some(Value::Int(3)));
        assert_eq!(quick_is_empty(&st), Some(Value::Bool(false)));
        assert_eq!(quick_peek(&st, false), Some(Value::Int(0)));
        assert_eq!(quick_peek(&st, true), Some(Value::Int(2)));

        // offsetExists / offsetGet / offsetSet / offsetUnset
        assert_eq!(quick_exists(&st, &Value::Int(1)), Some(Value::Bool(true)));
        assert_eq!(quick_exists(&st, &Value::Int(-1)), Some(Value::Bool(false)));
        assert_eq!(quick_exists(&st, &Value::Int(3)), Some(Value::Bool(false)));
        assert_eq!(quick_exists(&st, &Value::from("1")), None);

        assert_eq!(quick_get(&st, &Value::Int(1)), Some(Value::Int(1)));
        assert_eq!(quick_get(&st, &Value::Int(3)), None);
        assert_eq!(quick_get(&st, &Value::from("1")), None);

        assert_eq!(
            quick_set(&st, &Value::Int(1), &Value::Int(11)),
            Some(Value::Null)
        );
        assert_eq!(quick_get(&st, &Value::Int(1)), Some(Value::Int(11)));
        assert_eq!(
            quick_set(&st, &Value::Null, &Value::Int(3)),
            Some(Value::Null)
        );
        assert_eq!(quick_count(&st), Some(Value::Int(4)));
        assert_eq!(quick_set(&st, &Value::Int(99), &Value::Int(0)), None);
        let r = Value::Reference(PhpRef::new(Value::Int(5)));
        assert_eq!(quick_set(&st, &Value::Int(0), &r), None);
        assert_eq!(quick_add(&st, true, &r), None);

        assert_eq!(quick_unset(&st, &Value::Int(1)), Some(Value::Null));
        assert_eq!(quick_unset(&st, &Value::Int(99)), None);
        assert_eq!(quick_unset(&st, &Value::from("0")), None);
        assert_eq!(quick_count(&st), Some(Value::Int(3)));

        // rewind / valid / current / key / next
        assert_eq!(quick_valid(&st), Some(Value::Bool(false)));
        assert_eq!(quick_current(&st), Some(Value::Null));
        assert_eq!(quick_rewind(&st), Some(Value::Null));
        assert_eq!(quick_valid(&st), Some(Value::Bool(true)));
        assert_eq!(quick_key(&st), Some(Value::Int(0)));
        assert_eq!(quick_current(&st), Some(Value::Int(0)));
        assert_eq!(quick_next(&st), Some(Value::Null));
        assert_eq!(quick_key(&st), Some(Value::Int(1)));
        assert_eq!(quick_current(&st), Some(Value::Int(2)));
    }
}
