// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! The virtual machine: global state, frames and request lifecycle.

use crate::class::{Class, NameMap};
use crate::compiler::CompiledUnit;
use crate::func::{Func, UserFunction};
use crate::opcode::{Code, OpArray};
use php_runtime::{HashTable, Obj, PhpRef, Value, ZStr};
use php_support::ini::IniRegistry;
use php_support::output::OutputStack;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::mem::ManuallyDrop;
use std::ptr::NonNull;
use std::rc::Rc;

/// Non-local exits of the interpreter.
#[derive(Debug, Clone)]
pub enum Throw {
    /// A PHP exception is being thrown.
    Exception(Obj),
    /// `exit()`: unwind everything, run shutdown functions.
    Exit,
    /// A fatal error was reported: bail out.
    Fatal,
    /// The running fiber suspended (unwinds to `Fiber::start`/`resume`).
    FiberSuspend,
}

/// Result type of VM operations.
pub type VmResult<T> = Result<T, Throw>;

/// The names of a variable table's slots (`op_array->vars`).
///
/// Every frame of a function shares the compiled-variable names of its op
/// array; a table copies them only when a variable is created at run time
/// (`$$name`, `extract()`, the variables of an included file), as php-src
/// builds a symbol table (`zend_rebuild_symbol_table`) only then. The
/// names read as one slice either way (`Deref<Target = [ZStr]>`).
#[derive(Default)]
pub struct VarNames {
    /// The op array whose compiled-variable names are the slots' names,
    /// while none was added at run time.
    shared: Option<Rc<Code>>,
    /// The table's own names, once a variable was added at run time
    /// (empty while `shared` is set).
    owned: Vec<ZStr>,
}

impl VarNames {
    /// The compiled-variable names of `code`, shared with it.
    #[must_use]
    pub fn shared(code: &Rc<Code>) -> Self {
        VarNames {
            shared: Some(code.clone()),
            owned: Vec::new(),
        }
    }

    /// Makes the names those of `code`'s compiled variables again, keeping
    /// a small owned buffer for the next run-time copy.
    fn share(&mut self, code: &Rc<Code>) {
        // A recycled frame of the same function still shares them
        // (`Frame::clear_for_reuse`): no reference count to move.
        if !self.shared.as_ref().is_some_and(|c| Rc::ptr_eq(c, code)) {
            self.shared = Some(code.clone());
        }
        self.owned.clear();
    }

    /// Drops all names; a small owned buffer keeps its capacity for reuse.
    /// Inline, and a no-op on names already dropped: every recycled frame
    /// calls it on its return.
    #[inline]
    fn clear(&mut self) {
        clear_opt(&mut self.shared);
        clear_frame_buffer(&mut self.owned);
    }

    /// The names as a list this table owns, copying shared ones first
    /// (once per table, like php-src's symbol-table rebuild).
    pub fn to_mut(&mut self) -> &mut Vec<ZStr> {
        if let Some(code) = self.shared.take() {
            self.owned.clear();
            self.owned.extend_from_slice(&code.cv_names);
        }
        &mut self.owned
    }

    /// The capacity of the owned list (0 while the names are shared and
    /// no buffer is kept).
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.owned.capacity()
    }
}

impl std::ops::Deref for VarNames {
    type Target = [ZStr];

    #[inline]
    fn deref(&self) -> &[ZStr] {
        match &self.shared {
            Some(code) => &code.cv_names,
            None => &self.owned,
        }
    }
}

impl std::fmt::Debug for VarNames {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.iter()).finish()
    }
}

/// The address of compiled variable `i` of `cvs` (null past the end).
#[inline]
fn cv_ptr(cvs: &[CvSlot], i: usize) -> *const CvSlot {
    cvs.get(i).map_or(std::ptr::null(), std::ptr::from_ref)
}

/// Makes table slot `slot` compiled variable `i` of `cvs`
/// (`zend_attach_symbol_table`). With `table_wins` (the table was written
/// last: [`Frame::sync_from_symbol_table`]) the variable takes the table's
/// value, defined or not; otherwise it keeps its own when it has one (the
/// table's own is dropped) and takes the table's when undefined. The
/// table's value is moved out of a value of its own, copied from a
/// variable of another frame's that the slot named.
fn point_cv(slots: &mut VarSlots, slot: usize, cvs: &[CvSlot], i: usize, table_wins: bool) {
    let Some(cv) = cvs.get(i) else {
        return;
    };
    let p = std::ptr::from_ref(cv);
    if slots.points_at(slot, p) {
        return;
    }
    if table_wins || cv.get().is_none() {
        let v = if slots.is_indirect(slot) {
            slots.get(slot).cloned().flatten()
        } else {
            slots.get_mut(slot).and_then(Option::take)
        };
        if v.is_some() || table_wins {
            // SAFETY: the variable's cell, written while no reference to
            // its value is held (the frame's syncs run between ops).
            drop(unsafe { std::mem::replace(&mut *cv.0.get(), v) });
        }
    }
    slots.point_at(slot, NonNull::from(cv));
}

/// Records slot `slot` of compiled variable `cv` (of `ncv`) in a frame's
/// [`Frame::symtab_slots`]. The list stays empty (nothing allocated) while
/// every variable is at its own index, as in a function's own table; the
/// first one elsewhere fills in the ones before it.
#[inline]
fn record_slot(slots: &mut Vec<u32>, cv: usize, slot: u32, ncv: usize) {
    if slots.is_empty() {
        if slot as usize == cv {
            return;
        }
        slots.reserve(ncv);
        slots.extend((0..cv).map(|i| u32::try_from(i).unwrap_or(u32::MAX)));
    }
    slots.push(slot);
}

/// The attached table's slot of compiled variable `cv` named `name`: from
/// `slots` (the frame's [`Frame::symtab_slots`]) when they are this
/// table's, else by name.
#[inline]
fn mapped_slot(
    slots: &[u32],
    valid: bool,
    st: &mut VarStore,
    cv: usize,
    name: &ZStr,
) -> Option<u32> {
    match slots.get(cv) {
        Some(&s) if valid && (s as usize) < st.slots.len() => Some(s),
        _ => st.find_cv_z(cv, name),
    }
}

/// The attached table's slot of each compiled variable
/// ([`FrameCold::symtab_slots`]) of a frame with the rare state `cold`,
/// and the table they are of (null: none). On the field, so that the
/// frame's slots stay free to change.
#[inline]
#[allow(clippy::borrowed_box, clippy::ref_option)] // the frame's field as it is
fn symtab_map(cold: &Option<Box<FrameCold>>) -> (&[u32], *const RefCell<VarStore>) {
    match cold {
        Some(c) => (&c.symtab_slots, c.symtab_slots_of),
        None => (&[], std::ptr::null()),
    }
}

/// Whether `a` and `b` are the same handle (or equal scalars): a frame's
/// compiled variable that already holds its symbol-table slot's value.
#[inline]
fn same_handle(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Null, Value::Null) => true,
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::Int(x), Value::Int(y)) => x == y,
        (Value::Float(x), Value::Float(y)) => x.to_bits() == y.to_bits(),
        (Value::Str(x), Value::Str(y)) => ZStr::ptr_eq(x, y),
        (Value::Array(x), Value::Array(y)) => php_runtime::ZArray::ptr_eq(x, y),
        (Value::Object(x), Value::Object(y)) => Obj::ptr_eq(x, y),
        (Value::Resource(x), Value::Resource(y)) => php_runtime::Resource::ptr_eq(x, y),
        (Value::Reference(x), Value::Reference(y)) => PhpRef::ptr_eq(x, y),
        _ => false,
    }
}

/// The values of a [`VarStore`] (`None` = undefined), reached only
/// through these methods: the one place that knows how a table's slot
/// holds its value, so that a slot can later stand for a running frame's
/// compiled variable (php-src's `IS_INDIRECT`, `zend_attach_symbol_table`;
/// see the end of `perf/REDESIGN-FRAMES.md`). Today each method is the
/// `Vec`'s own.
#[derive(Debug, Default)]
pub struct VarSlots(Vec<Slot>);

/// A [`VarSlots`] slot: a value of the table's own, or the compiled
/// variable of the frame the table is attached to (php-src's
/// `IS_INDIRECT`, written by `zend_attach_symbol_table`), whose value is
/// the variable's: reads and writes go to the frame's slot, and there is
/// no copy to keep in step. The frame turns its slots back into values
/// before its variables are released or left ([`Frame::leave_symtab`]),
/// so a pointer never outlives the variable it names.
#[derive(Debug)]
pub enum Slot {
    Val(Option<Value>),
    Ind(NonNull<CvSlot>),
}

impl Slot {
    #[inline(always)]
    fn get(&self) -> &Option<Value> {
        match self {
            Slot::Val(v) => v,
            // SAFETY: an `Ind` slot names a live compiled variable (see
            // the type), not mutably borrowed while the table is read.
            Slot::Ind(p) => unsafe { &*p.as_ref().0.get() },
        }
    }

    #[inline(always)]
    fn get_mut(&mut self) -> &mut Option<Value> {
        match self {
            Slot::Val(v) => v,
            // SAFETY: as in `get`; the table's `&mut` stands for the one
            // access to the variable while it lasts.
            Slot::Ind(p) => unsafe { &mut *p.as_ref().0.get() },
        }
    }
}

impl Clone for VarSlots {
    /// A copy holds values only: an `Ind` slot's variable value is copied.
    fn clone(&self) -> Self {
        VarSlots(self.0.iter().map(|s| Slot::Val(s.get().clone())).collect())
    }
}

type SlotRef<'a> = fn(&'a Slot) -> &'a Option<Value>;
type SlotMut<'a> = fn(&'a mut Slot) -> &'a mut Option<Value>;

impl VarSlots {
    /// `n` undefined slots.
    #[must_use]
    pub fn undefined(n: usize) -> Self {
        VarSlots((0..n).map(|_| Slot::Val(None)).collect())
    }

    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Slot `i`'s value, `None` past the end.
    #[inline]
    #[must_use]
    pub fn get(&self, i: usize) -> Option<&Option<Value>> {
        self.0.get(i).map(Slot::get)
    }

    /// Slot `i`'s value to change, `None` past the end.
    #[inline]
    pub fn get_mut(&mut self, i: usize) -> Option<&mut Option<Value>> {
        self.0.get_mut(i).map(Slot::get_mut)
    }

    #[inline]
    pub fn iter(&self) -> std::iter::Map<std::slice::Iter<'_, Slot>, SlotRef<'_>> {
        self.0.iter().map(Slot::get as SlotRef<'_>)
    }

    #[inline]
    pub fn iter_mut(&mut self) -> std::iter::Map<std::slice::IterMut<'_, Slot>, SlotMut<'_>> {
        self.0.iter_mut().map(Slot::get_mut as SlotMut<'_>)
    }

    /// The values the table holds itself (not its frames' variables): what
    /// the cycle collector visits through the table.
    pub(crate) fn owned(&self) -> impl Iterator<Item = &Value> {
        self.0.iter().filter_map(|s| match s {
            Slot::Val(v) => v.as_ref(),
            Slot::Ind(_) => None,
        })
    }

    /// Whether slot `i` is a frame's compiled variable.
    #[inline]
    #[must_use]
    pub fn is_indirect(&self, i: usize) -> bool {
        matches!(self.0.get(i), Some(Slot::Ind(_)))
    }

    /// Whether slot `i` is the compiled variable at `cv`.
    #[inline]
    pub(crate) fn points_at(&self, i: usize, cv: *const CvSlot) -> bool {
        matches!(self.0.get(i), Some(Slot::Ind(p)) if std::ptr::eq(p.as_ptr(), cv))
    }

    /// Makes slot `i` the compiled variable `cv` (its own value, if any,
    /// is the caller's to have taken first: dropped here).
    #[inline]
    pub(crate) fn point_at(&mut self, i: usize, cv: NonNull<CvSlot>) {
        if let Some(s) = self.0.get_mut(i) {
            *s = Slot::Ind(cv);
        }
    }

    /// Makes slot `i` a value of the table's own again, `v`.
    #[inline]
    pub(crate) fn set_own(&mut self, i: usize, v: Option<Value>) {
        if let Some(s) = self.0.get_mut(i) {
            *s = Slot::Val(v);
        }
    }

    /// Grows (with undefined slots) or shrinks to `n` slots.
    #[inline]
    pub fn resize(&mut self, n: usize) {
        self.0.resize_with(n, || Slot::Val(None));
    }

    #[inline]
    pub fn push(&mut self, v: Option<Value>) {
        self.0.push(Slot::Val(v));
    }

    #[inline]
    pub fn clear(&mut self) {
        self.0.clear();
    }

    /// The buffer's capacity (what a recycled table keeps).
    #[inline]
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.0.capacity()
    }

    /// The buffer itself, for the store's own life cycle (recycling a
    /// frame's table, refilling it for another function): never for
    /// reading or writing a variable's value.
    #[inline]
    pub(crate) fn buffer_mut(&mut self) -> &mut Vec<Slot> {
        &mut self.0
    }
}

impl From<Vec<Option<Value>>> for VarSlots {
    #[inline]
    fn from(v: Vec<Option<Value>>) -> Self {
        VarSlots(v.into_iter().map(Slot::Val).collect())
    }
}

impl std::ops::Index<usize> for VarSlots {
    type Output = Option<Value>;
    #[inline]
    fn index(&self, i: usize) -> &Option<Value> {
        self.0[i].get()
    }
}

impl std::ops::IndexMut<usize> for VarSlots {
    #[inline]
    fn index_mut(&mut self, i: usize) -> &mut Option<Value> {
        self.0[i].get_mut()
    }
}

impl<'a> IntoIterator for &'a VarSlots {
    type Item = &'a Option<Value>;
    type IntoIter = std::iter::Map<std::slice::Iter<'a, Slot>, SlotRef<'a>>;
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl<'a> IntoIterator for &'a mut VarSlots {
    type Item = &'a mut Option<Value>;
    type IntoIter = std::iter::Map<std::slice::IterMut<'a, Slot>, SlotMut<'a>>;
    fn into_iter(self) -> Self::IntoIter {
        self.iter_mut()
    }
}

/// A variable table (symbol table): compiled variables plus dynamically
/// created ones.
#[derive(Debug, Default)]
pub struct VarStore {
    /// Values (`None` = undefined).
    pub slots: VarSlots,
    /// Names, parallel to `slots`.
    pub names: VarNames,
    index: Option<NameMap<u32>>,
    /// The order the table lists its variables in, when it is not their
    /// slots' (`None`, nearly always): php-src deletes the variables an
    /// included file or `eval()`'d code leaves undefined from the table
    /// when that code ends (`zend_detach_symbol_table`), and the caller's
    /// reattach (`zend_attach_symbol_table`) adds its own missing ones
    /// back at the end, so `get_defined_vars()` and `$GLOBALS` list them
    /// after the others ([`VarStore::delete_undefined`]).
    order: Option<Box<SlotOrder>>,
}

/// [`VarStore`]'s listing order: the slots in the order of `seq`; a slot
/// left out (`listed` false) was deleted and is listed again, at the end,
/// once a lookup adds its name back ([`VarStore::find_or_add`]).
#[derive(Debug, Default)]
struct SlotOrder {
    seq: Vec<u32>,
    listed: Vec<bool>,
}

impl VarStore {
    /// A store for variables with the given names (its own copy).
    pub fn with_names(names: &[ZStr]) -> Self {
        VarStore {
            slots: VarSlots::undefined(names.len()),
            names: VarNames {
                shared: None,
                owned: names.to_vec(),
            },
            index: None,
            order: None,
        }
    }

    /// A store for the compiled variables of `code`, sharing their names
    /// with the op array (a php-src frame reads `op_array->vars`).
    #[must_use]
    pub fn for_code(code: &Rc<Code>) -> Self {
        VarStore {
            slots: VarSlots::undefined(code.cv_names.len()),
            names: VarNames::shared(code),
            index: None,
            order: None,
        }
    }

    /// Empties the table and gives it the compiled-variable names of
    /// `code` (a private table reused for the next walk, see
    /// `Vm::with_cv_symtab`).
    pub(crate) fn reset_for(&mut self, code: &Rc<Code>) {
        self.names.share(code);
        self.index = None;
        self.order = None;
        self.slots.clear();
        self.slots.resize(code.cv_names.len());
    }

    fn build_index(&mut self) {
        if self.index.is_none() {
            let mut m = NameMap::default();
            m.reserve(self.names.len());
            for (i, n) in self.names.iter().enumerate() {
                m.insert(n.clone(), u32::try_from(i).unwrap_or(0));
            }
            self.index = Some(m);
        }
    }

    /// Finds a variable slot by name.
    pub fn find(&mut self, name: &[u8]) -> Option<u32> {
        let p = if self.names.len() < 8 {
            self.names
                .iter()
                .position(|n| n.as_bytes() == name)
                .map(|p| u32::try_from(p).unwrap_or(0))
        } else {
            self.build_index();
            self.index.as_ref().and_then(|m| m.get(name).copied())
        };
        if let Some(idx) = p {
            if self.slots.len() <= idx as usize {
                self.slots.resize(self.names.len().max(idx as usize + 1));
            }
        }
        p
    }

    /// The slot of compiled variable `cv`, named `name`: `cv` itself when
    /// the table's names line up with the op array's there (every
    /// function's own table), else [`VarStore::find`] by name.
    #[inline]
    pub fn find_cv(&mut self, cv: usize, name: &[u8]) -> Option<u32> {
        if self.names.get(cv).is_some_and(|n| n.as_bytes() == name) {
            if self.slots.len() <= cv {
                self.slots.resize(self.names.len().max(cv + 1));
            }
            if let Ok(i) = u32::try_from(cv) {
                return Some(i);
            }
        }
        self.find(name)
    }

    /// [`VarStore::find_cv`] for a name that is usually the very string
    /// the table holds (the op array's own `cv_names`): compared by
    /// pointer before by bytes.
    #[inline]
    pub fn find_cv_z(&mut self, cv: usize, name: &ZStr) -> Option<u32> {
        if self
            .names
            .get(cv)
            .is_some_and(|n| ZStr::ptr_eq(n, name) || n.as_bytes() == name.as_bytes())
        {
            if self.slots.len() <= cv {
                self.slots.resize(self.names.len().max(cv + 1));
            }
            if let Ok(i) = u32::try_from(cv) {
                return Some(i);
            }
        }
        self.find(name.as_bytes())
    }

    /// [`VarStore::find_cv`], creating the slot when the name is missing.
    #[inline]
    pub fn find_or_add_cv(&mut self, cv: usize, name: &[u8]) -> u32 {
        match self.find_cv(cv, name) {
            Some(i) => {
                self.relist(i);
                i
            }
            None => self.find_or_add(name),
        }
    }

    /// Finds or creates a variable slot by name.
    pub fn find_or_add(&mut self, name: &[u8]) -> u32 {
        if let Some(i) = self.find(name) {
            self.relist(i);
            return i;
        }
        let i = u32::try_from(self.slots.len()).unwrap_or(0);
        self.slots.push(None);
        let z = ZStr::from(name);
        self.names.to_mut().push(z.clone());
        if let Some(m) = &mut self.index {
            m.insert(z, i);
        }
        if let Some(o) = &mut self.order {
            o.listed.resize(i as usize, false);
            o.listed.push(true);
            o.seq.push(i);
        }
        i
    }

    /// Lists a deleted slot again, at the end (php-src adds its name back
    /// to the table).
    #[inline]
    fn relist(&mut self, i: u32) {
        if let Some(o) = &mut self.order {
            let i_us = i as usize;
            if o.listed.len() <= i_us {
                o.listed.resize(i_us + 1, true);
            }
            if !o.listed[i_us] {
                o.listed[i_us] = true;
                o.seq.push(i);
            }
        }
    }

    /// Deletes the undefined slots among `slots` from the listing order
    /// (`zend_hash_del` of `zend_detach_symbol_table`): a name added back
    /// later is listed after the others.
    pub(crate) fn delete_undefined(&mut self, slots: &[u32]) {
        let n = self.names.len().max(self.slots.len());
        let o = self.order.get_or_insert_with(|| {
            Box::new(SlotOrder {
                seq: (0..u32::try_from(n).unwrap_or(u32::MAX)).collect(),
                listed: vec![true; n],
            })
        });
        let mut any = false;
        for &i in slots {
            let i_us = i as usize;
            if self.slots.get(i_us).is_some_and(Option::is_none)
                && o.listed.get(i_us).copied().unwrap_or(false)
            {
                o.listed[i_us] = false;
                any = true;
            }
        }
        if any {
            let listed = &o.listed;
            o.seq
                .retain(|&i| listed.get(i as usize).copied().unwrap_or(true));
        }
    }

    /// The defined variables in the table's order: their names and values.
    pub fn defined(&self) -> impl Iterator<Item = (&ZStr, &Value)> {
        let (seq, rest): (&[u32], &[bool]) = match &self.order {
            Some(o) => (&o.seq, &o.listed),
            None => (&[], &[]),
        };
        let plain = self.order.is_none();
        let natural = self
            .names
            .iter()
            .zip(&self.slots)
            .take(if plain { usize::MAX } else { 0 });
        let ordered = seq
            .iter()
            .filter_map(|&i| Some((self.names.get(i as usize)?, self.slots.get(i as usize)?)));
        // A deleted slot that holds a value again without its name having
        // been looked up (another frame's mapped slot): listed last.
        let unlisted = self
            .names
            .iter()
            .zip(&self.slots)
            .take(if plain { 0 } else { usize::MAX })
            .enumerate()
            .filter(move |(i, _)| !rest.get(*i).copied().unwrap_or(true))
            .map(|(_, e)| e);
        natural
            .chain(ordered)
            .chain(unlisted)
            .filter_map(|(n, v)| Some((n, v.as_ref()?)))
    }

    /// The variables as the array a `$GLOBALS` read yields
    /// (`ZEND_FETCH_GLOBALS` -> `zend_proptable_to_symtable(.., 1)`):
    /// undefined slots (php-src's UNDEF `INDIRECT` entries) are skipped, a
    /// reference only the table holds (refcount 1) is copied as its value
    /// (`zend_array_dup_value`), and canonical numeric names such as
    /// `${'1'}` become integer keys (`ZEND_HANDLE_NUMERIC`).
    pub fn to_array(&self) -> HashTable {
        let mut t = HashTable::new();
        for (n, v) in self.defined() {
            let v = match v {
                Value::Reference(r) if r.refcount() == 1 => r.get(),
                other => other.clone(),
            };
            t.insert(php_runtime::ArrayKey::from_zstr(n), v);
        }
        t
    }
}

/// State of a finally block in a frame.
#[derive(Debug, Clone, Default)]
pub enum FinState {
    /// Not active.
    #[default]
    None,
    /// Entered by `FastCall`: return to this op.
    Return(usize),
    /// Entered while unwinding an exception.
    Exception(Obj),
}

/// Where a frame's return value goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetTarget {
    /// Discarded.
    Discard,
    /// Stored in the caller's temporary.
    Tmp(u32),
}

/// The kind of a frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameKind {
    /// A user function, method or closure.
    Function,
    /// The main script.
    Main,
    /// An included file.
    Include,
    /// `eval()`'d code.
    Eval,
    /// A builtin function call (for backtraces).
    Builtin,
    /// Constant expression evaluation.
    ConstExpr,
}

/// A registered class loader: the callable as `spl_autoload_functions()`
/// reports it and the call it was resolved to when it was registered
/// (`zend_fcall_info_cache`). The resolution happens in the registering
/// scope, so a loader that names a method inaccessible from the code
/// triggering the autoload (or a `__call` trampoline) is still called
/// as registered.
#[derive(Debug, Clone)]
pub struct ClassLoader {
    /// The callable value.
    pub callable: Value,
    /// The resolved call; `None` resolves `callable` at call time.
    pub fcc: Option<PendingCall>,
}

impl ClassLoader {
    /// A loader resolved at call time.
    #[must_use]
    pub fn unresolved(callable: Value) -> Self {
        Self {
            callable,
            fcc: None,
        }
    }

    /// Whether both entries stand for the same registered callable
    /// (identical values).
    #[must_use]
    pub fn is_same(&self, other: &Self) -> bool {
        php_runtime::ops::is_identical(&self.callable, &other.callable).unwrap_or(false)
    }
}

/// A call being prepared (`INIT_FCALL` .. `DO_FCALL`).
#[derive(Debug, Clone)]
pub struct PendingCall {
    /// The function.
    pub func: Func,
    /// `$this`.
    pub this: Option<Obj>,
    /// The scope (declaring class of a method).
    pub scope: Option<Rc<Class>>,
    /// The called scope (`static::`).
    pub called: Option<Rc<Class>>,
    /// Arguments by position (`None` = not passed).
    pub args: Vec<Option<Value>>,
    /// Fast inline argument buffer avoiding temporary Vec allocation.
    pub inline_args: [Option<Value>; 6],
    /// Count of inline arguments stored in `inline_args`.
    pub inline_count: u8,
    /// Extra named arguments (collected by a variadic or `__call`).
    pub named: Vec<(ZStr, Value)>,
    /// The closure object being called.
    pub closure: Option<Obj>,
    /// The original method name when calling `__call`/`__callStatic`.
    pub magic_name: Option<ZStr>,
    /// Whether named arguments were used.
    pub has_named: bool,
    /// Whether `INIT_FCALL` resolved a statically named call.
    pub direct: bool,
    /// Whether this is a constructor call from `new`.
    pub is_ctor: bool,
    /// Placeholders of a partial application.
    pub pfa: Option<Box<crate::pfa::PfaArgs>>,
    /// Coerce arguments in strict mode (`ZEND_CALL_STRICT_TYPES` for calls
    /// made from Rust, e.g. attribute instantiation).
    pub strict: bool,
    /// Made by `ZEND_INIT_DYNAMIC_CALL` (`$f()`): `ZEND_CALL_DYNAMIC`.
    pub dynamic: bool,
}

/// What an internal function keeps of a closure of a plain user function
/// to call it again and again (`array_map()`'s callback): the handles of
/// the [`PendingCall`] [`Vm::prepare_call_value`] would build, without
/// that call's 216 bytes (built, moved twice and dropped per builtin call).
/// See [`Vm::prepare_plain_closure`], [`Vm::call_plain`].
#[derive(Debug)]
pub struct PlainClosure {
    pub(crate) uf: Rc<UserFunction>,
    pub(crate) this: Option<Obj>,
    pub(crate) scope: Option<Rc<Class>>,
    pub(crate) called: Option<Rc<Class>>,
    pub(crate) closure: Option<Obj>,
}

/// How many argument records [`CallBufs::args_pool`] keeps: the depth of
/// nested builtin calls (a callback's builtin call inside `array_map()`)
/// served without allocating.
const ARGS_POOL: usize = 8;

/// Reusable buffers of the call protocol (see [`Vm::call_bufs`]).
#[derive(Debug, Default)]
pub(crate) struct CallBufs {
    /// Pending-call argument vectors.
    pub(crate) args: Vec<Vec<Option<Value>>>,
    /// ZPP value vectors.
    pub(crate) values: Vec<Vec<Value>>,
    /// ZPP passed-flag vectors.
    pub(crate) passed: Vec<Vec<bool>>,
    /// The value vector lent to the handler of the newest builtin call
    /// ([`CallBufs::take_values`]): taken and put back whole, three words
    /// each way, where a pool `pop` and an out-of-line `push` cost ~30
    /// instructions a call. Empty (no capacity) while lent; a nested call
    /// meanwhile takes from [`CallBufs::values`].
    pub(crate) lent_values: Vec<Value>,
    /// The passed-flag vector lent alongside [`CallBufs::lent_values`].
    pub(crate) lent_passed: Vec<bool>,
    /// Boxed argument records for the tape's internal call
    /// (`exec/tape/calls.rs`, `call_native`; [`CallBufs::take_args`]):
    /// one is taken whole for a call, one pointer each way, its two
    /// vectors keeping their capacity, where lending the vectors one by
    /// one and building the record on the stack cost ~105 instructions a
    /// call. A nested call takes the next one.
    pub(crate) args_pool: Vec<Box<crate::func::Args>>,
    /// Prewarmed and pooled user function frames.
    pub(crate) user_frames: Vec<Frame>,
    /// The run-time cache of `ZEND_INIT_METHOD_CALL`.
    pub(crate) methods: crate::call::MethodCache,
}

impl CallBufs {
    /// Pools pre-filled at startup so that reaching steady state does not
    /// allocate while user code runs (`memory_get_usage()` deltas, e.g.
    /// Zend/tests/bug79514.phpt, must not see the pools grow).
    pub(crate) fn prewarmed(empty_code: &Rc<Code>) -> Self {
        let mut b = CallBufs {
            args: Vec::with_capacity(128),
            values: Vec::with_capacity(16),
            passed: Vec::with_capacity(16),
            lent_values: Vec::with_capacity(8),
            lent_passed: Vec::with_capacity(8),
            args_pool: Vec::with_capacity(ARGS_POOL),
            user_frames: Vec::with_capacity(8),
            methods: crate::call::MethodCache::default(),
        };
        for _ in 0..4 {
            b.args.push(Vec::with_capacity(8));
            b.values.push(Vec::with_capacity(8));
            b.passed.push(Vec::with_capacity(8));
            b.user_frames.push(Frame::new_pooled(empty_code.clone()));
            b.args_pool.push(CallBufs::new_args());
        }
        b
    }

    /// An empty argument record for a builtin call, taken whole from the
    /// pool ([`CallBufs::args_pool`]); a new one when the calls in progress
    /// hold them all.
    #[inline]
    pub(crate) fn take_args(&mut self) -> Box<crate::func::Args> {
        self.args_pool.pop().unwrap_or_else(CallBufs::new_args)
    }

    /// Gives back a record [`CallBufs::take_args`] lent, emptied by the
    /// caller (`Args::release_in_place`).
    #[inline(always)]
    #[allow(clippy::inline_always)] // a length test and a push, per builtin call
    pub(crate) fn put_args(&mut self, a: Box<crate::func::Args>) {
        debug_assert!(a.values.is_empty(), "the values were released");
        if self.args_pool.len() < ARGS_POOL {
            self.args_pool.push(a);
        } else {
            CallBufs::drop_args(a);
        }
    }

    /// A record with room for eight arguments. It outlives the request,
    /// as php-src's VM stack does: its memory is not the request's
    /// (`memory_get_usage()`).
    #[cold]
    #[inline(never)]
    fn new_args() -> Box<crate::func::Args> {
        php_memlimit::persistent(|| {
            Box::new(crate::func::Args {
                values: Vec::with_capacity(8),
                passed: Vec::with_capacity(8),
                ..crate::func::Args::default()
            })
        })
    }

    /// Releases a record the full pool has no room for.
    #[cold]
    #[inline(never)]
    fn drop_args(a: Box<crate::func::Args>) {
        php_memlimit::persistent(|| drop(a));
    }

    /// An empty value vector for a builtin's [`crate::func::Args`]: the
    /// lent one when it is home, else one from the pool (a nested call's,
    /// or the lent one was kept by a handler), else a new one.
    #[inline]
    pub(crate) fn take_values(&mut self) -> Vec<Value> {
        if self.lent_values.capacity() != 0 {
            std::mem::take(&mut self.lent_values)
        } else {
            self.values.pop().unwrap_or_default()
        }
    }

    /// An empty passed-flag vector, as [`CallBufs::take_values`].
    #[inline]
    pub(crate) fn take_passed(&mut self) -> Vec<bool> {
        if self.lent_passed.capacity() != 0 {
            std::mem::take(&mut self.lent_passed)
        } else {
            self.passed.pop().unwrap_or_default()
        }
    }

    /// Gives back a value vector [`CallBufs::take_values`] lent, emptied
    /// by the caller (its values released in their order): home when home
    /// is free, else to the pool, as `Vm::put_val_vec` returns one.
    #[inline]
    pub(crate) fn put_values(&mut self, v: Vec<Value>) {
        debug_assert!(v.is_empty(), "the values were released");
        let cap = v.capacity();
        if cap == 0 || cap > 256 {
            return;
        }
        if self.lent_values.capacity() == 0 {
            // The empty vector there owns nothing.
            std::mem::forget(std::mem::replace(&mut self.lent_values, v));
        } else if self.values.len() < 4 {
            self.values.push(v);
        }
    }

    /// Gives back a passed-flag vector, as [`CallBufs::put_values`].
    #[inline]
    pub(crate) fn put_passed(&mut self, mut v: Vec<bool>) {
        let cap = v.capacity();
        if cap == 0 || cap > 256 {
            return;
        }
        v.clear();
        if self.lent_passed.capacity() == 0 {
            std::mem::forget(std::mem::replace(&mut self.lent_passed, v));
        } else if self.passed.len() < 4 {
            self.passed.push(v);
        }
    }
}

impl PendingCall {
    /// A call without object context.
    pub fn new(func: Func) -> Self {
        PendingCall {
            func,
            this: None,
            scope: None,
            called: None,
            args: Vec::new(),
            closure: None,
            named: Vec::new(),
            magic_name: None,
            has_named: false,
            direct: false,
            is_ctor: false,
            pfa: None,
            strict: false,
            dynamic: false,
            inline_args: [None, None, None, None, None, None],
            inline_count: 0,
        }
    }

    /// Total number of arguments currently stored in this pending call.
    #[inline(always)]
    pub fn arg_count(&self) -> usize {
        if self.inline_count > 0 {
            self.inline_count as usize
        } else {
            self.args.len()
        }
    }

    /// Move any inline arguments into `args`.
    pub fn materialize_args(&mut self) {
        if self.inline_count > 0 {
            let n = self.inline_count as usize;
            self.args.reserve(n);
            for i in 0..n {
                self.args.push(self.inline_args[i].take());
            }
            self.inline_count = 0;
        }
    }

    /// Whether this is a magic `__call` or `__callStatic` trampoline.
    #[inline(always)]
    pub fn is_magic_trampoline(&self) -> bool {
        self.magic_name.is_some()
            && !self.func.is_closure()
            && !(self
                .magic_name
                .as_deref()
                .is_some_and(|m| m.eq_ignore_ascii_case(b"__invoke"))
                && (self.closure.is_some()
                    || self
                        .scope
                        .as_ref()
                        .is_some_and(|s| s.lc_name.as_bytes() == b"closure")))
    }
}

/// An active foreach loop.
#[derive(Debug)]
pub enum ForeachIter {
    /// By-value over an array snapshot.
    Array {
        /// The array.
        arr: php_runtime::ZArray,
        /// Next position.
        pos: u32,
    },
    /// By-reference over an array in a variable.
    ArrayRef {
        /// The reference holding the array.
        r: PhpRef,
        /// The registered iterator.
        id: php_runtime::IterId,
    },
    /// Over an object's properties.
    Props {
        /// The object, or the reference holding it for by-reference iteration.
        subject: Value,
        /// Identity of the last property target, without keeping it alive.
        target: php_runtime::ObjWeak,
        /// Snapshot of (key, name) pairs.
        keys: Vec<(Value, ZStr, Option<ZStr>)>,
        /// Next index.
        pos: usize,
        /// By reference.
        by_ref: bool,
    },
    /// An `Iterator` object.
    Iterator {
        /// The iterator.
        obj: Obj,
        /// Whether `rewind` has been done / first fetch.
        started: bool,
        /// The `zend_object_iterator`'s own handle, released after `obj`.
        handle: crate::object::HandleGuard,
    },
    /// A generator.
    Generator {
        /// The generator.
        obj: Obj,
        /// First fetch done.
        started: bool,
        /// The `zend_object_iterator`'s own handle, released after `obj`.
        handle: crate::object::HandleGuard,
    },
    /// A native iterator (extension `get_iterator` hook), whether the first
    /// fetch is done, and the iterator's own handle (released last).
    Native(NativeIter, bool, crate::object::HandleGuard),
    /// An empty iteration (non-iterable subject).
    Empty,
}

/// Wrapper for native iterators in `foreach`.
pub struct NativeIter(pub Box<dyn crate::ext::NativeIterator>);

impl std::fmt::Debug for NativeIter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("NativeIter")
    }
}

/// A call frame.
///
/// The fields are declared in the order php-src's `zend_leave_helper`
/// releases what a frame holds, so that dropping a `Frame` (unwinding,
/// `frames.truncate`, a generator destroyed with its suspended frame) and
/// recycling one ([`Frame::clear_for_pool`]) queue destructors in the same
/// order: temporaries, iterators, finally states and unfinished calls (all
/// empty after a normal return: an exception releases them before leaving
/// the frame), then the compiled variables in order
/// (`i_free_compiled_variables`), the extra named arguments
/// (`zend_free_extra_named_params`), the extra positional arguments
/// (`zend_vm_stack_free_extra_args_ex`), `$this` and the closure object
/// (`OBJ_RELEASE`), and last the state no PHP code can observe.
use std::cell::UnsafeCell;

/// An inline compiled variable slot in a frame.
///
/// Guaranteed zero-overhead `Option<Value>` representation (16 bytes,
/// identical to `Option<Value>`), so the tape interpreter and the JIT can
/// address slots by offset. Safe code reads through `&self` and writes
/// only through `&mut self`, so a reference from [`CvSlot::get`] can never
/// outlive the value it points to: a store while one is held (a
/// destructor or `__set` run by user code replacing the variable) does
/// not compile. The only shared-reference write is the `unsafe`
/// [`CvSlot::get_mut_unchecked`], whose callers must hold no such
/// reference.
#[repr(transparent)]
pub struct CvSlot(UnsafeCell<Option<Value>>);

impl CvSlot {
    #[inline(always)]
    pub fn new(val: Option<Value>) -> Self {
        Self(UnsafeCell::new(val))
    }

    #[inline(always)]
    pub fn get(&self) -> Option<&Value> {
        // SAFETY: writes need `&mut self` (or the `unsafe`
        // `get_mut_unchecked`, whose contract excludes live shared
        // references), so no write can happen while this borrow lives.
        unsafe { (*self.0.get()).as_ref() }
    }

    #[inline(always)]
    pub fn get_clone(&self) -> Option<Value> {
        self.get().cloned()
    }

    /// Stores `val`, returning the previous value (whose drop may run a
    /// destructor: callers drop it once they no longer borrow the frame).
    #[inline(always)]
    pub fn set(&mut self, val: Option<Value>) -> Option<Value> {
        std::mem::replace(self.0.get_mut(), val)
    }

    /// A mutable view through a shared reference, for the paths that hold
    /// the frame only by `&` (the tape interpreter's raw slot pointers).
    ///
    /// # Safety
    ///
    /// No reference from [`CvSlot::get`] (or another
    /// `get_mut_unchecked`) to this slot may be alive while the returned
    /// one is used.
    #[inline(always)]
    pub unsafe fn get_mut_unchecked(&self) -> &mut Option<Value> {
        // SAFETY: the caller guarantees exclusive access (see above).
        unsafe { &mut *self.0.get() }
    }

    #[inline(always)]
    pub fn as_mut(&mut self) -> &mut Option<Value> {
        self.0.get_mut()
    }

    #[inline(always)]
    pub fn is_none(&self) -> bool {
        self.get().is_none()
    }

    #[inline(always)]
    pub fn is_some(&self) -> bool {
        self.get().is_some()
    }
}

impl Clone for CvSlot {
    fn clone(&self) -> Self {
        Self::new(self.get_clone())
    }
}

impl std::fmt::Debug for CvSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.get().fmt(f)
    }
}

/// The execution stack of call frames.
///
/// Each frame is in a heap block of its own (`vec[..live]` holds the
/// pointers), which stays where it is for the frame's life: a generator's
/// frame, kept in the generator while it is suspended, goes on and off the
/// stack as a pointer (`FrameStack::push_boxed`, `FrameStack::pop_boxed`),
/// as a fiber's frames do when it switches (`php-src`'s generator
/// `execute_data` likewise stays in its own allocation,
/// `zend_generator_create_zval`). Released frames in `vec[live..]` are
/// retained in place (up to 128 spare) as the pool, for the next calls at
/// their depths.
#[derive(Debug, Default)]
pub struct FrameStack {
    /// The frames, each in a heap block of its own that never moves while
    /// the frame lives: pushing a generator's frame (or popping it) moves
    /// a pointer, not the frame (`perf/REDESIGN-FRAMES.md`, stage 2a).
    #[allow(clippy::vec_box)] // the boxes are the point: frames that never move
    vec: Vec<Box<Frame>>,
    live: usize,
}

impl FrameStack {
    pub fn new() -> Self {
        Self {
            vec: Vec::with_capacity(128),
            live: 0,
        }
    }

    pub fn with_capacity(cap: usize) -> Self {
        Self {
            vec: Vec::with_capacity(cap),
            live: 0,
        }
    }

    #[inline(always)]
    pub fn len(&self) -> usize {
        self.live
    }

    // ---- The call protocol's view of the pool (`perf/REDESIGN-FRAMES.md`) ----
    //
    // Outside this module the stack's storage (`vec`, `live`) is reached
    // only through these and the methods below: a call readies the
    // released frame right above the live ones (index `len()`), and enters
    // it. A later stage that moves the frames' headers onto a VM stack
    // replaces them here.

    /// Frames `i - 1` and `i` (the latter may be the released frame above
    /// the live ones): a call's caller and callee, or a return's.
    ///
    /// # Panics
    /// When `i` is past the frames kept (live and released).
    #[inline(always)]
    #[allow(clippy::inline_always)] // part of every call and return
    pub(crate) fn pair_mut(&mut self, i: usize) -> (Option<&mut Frame>, Option<&mut Frame>) {
        let (a, b) = self.vec.split_at_mut(i);
        (
            a.last_mut().map(|f| &mut **f),
            b.first_mut().map(|f| &mut **f),
        )
    }

    /// Frames `i - 1` and `i` (see [`FrameStack::pair_mut`]), when both
    /// exist.
    #[inline(always)]
    #[allow(clippy::inline_always)] // part of every call and return
    pub(crate) fn both_mut(&mut self, i: usize) -> Option<(&mut Frame, &mut Frame)> {
        if i == 0 || i >= self.vec.len() {
            return None;
        }
        let (a, b) = self.vec.split_at_mut(i);
        Some((&mut a[i - 1], &mut b[0]))
    }

    /// [`FrameStack::both_mut`], to read.
    #[inline(always)]
    #[allow(clippy::inline_always)] // part of builtin calls
    pub(crate) fn both(&self, i: usize) -> Option<(&Frame, &Frame)> {
        if i == 0 || i >= self.vec.len() {
            return None;
        }
        Some((&self.vec[i - 1], &self.vec[i]))
    }

    /// The frames below `i` and from `i` on (live, then released), in
    /// their boxes, for the planned call and the plain return alone
    /// (`exec::tape::calls`, `Vm::return_plain`), where
    /// [`FrameStack::both_mut`]'s pair costs a null test the compiler does
    /// not fold. A later stage that moves the frames onto a VM stack
    /// replaces it with that sequence's own view.
    ///
    /// # Panics
    /// When `i` is past the frames kept.
    #[inline(always)]
    #[allow(clippy::inline_always)] // part of every planned call and return
    pub(crate) fn split_pooled_mut(&mut self, i: usize) -> (&mut [Box<Frame>], &mut [Box<Frame>]) {
        self.vec.split_at_mut(i)
    }

    /// Frame `i`, live or the released one a call is readied in.
    #[inline(always)]
    #[allow(clippy::inline_always)] // a bounds test
    pub(crate) fn pooled(&self, i: usize) -> Option<&Frame> {
        self.vec.get(i).map(|f| &**f)
    }

    /// Frame `i`, live or released, to change.
    #[inline(always)]
    #[allow(clippy::inline_always)] // a bounds test
    pub(crate) fn pooled_mut(&mut self, i: usize) -> Option<&mut Frame> {
        self.vec.get_mut(i).map(|f| &mut **f)
    }

    /// Frame `i`, live or released.
    ///
    /// # Panics
    /// When there is no frame `i`.
    #[inline(always)]
    #[allow(clippy::inline_always)] // a bounds test
    pub(crate) fn pooled_at(&self, i: usize) -> &Frame {
        &self.vec[i]
    }

    /// Frame `i`, live or released, to change.
    ///
    /// # Panics
    /// When there is no frame `i`.
    #[inline(always)]
    #[allow(clippy::inline_always)] // a bounds test
    pub(crate) fn pooled_at_mut(&mut self, i: usize) -> &mut Frame {
        &mut self.vec[i]
    }

    /// Makes the released frame readied at index `live` (the number of
    /// live frames when the call started) the top frame: the call enters
    /// it.
    #[inline(always)]
    #[allow(clippy::inline_always)] // a store
    pub(crate) fn enter_pooled(&mut self, live: usize) {
        debug_assert!(live < self.vec.len());
        self.live = live + 1;
    }

    /// Takes the top frame, already released in place, off the live ones
    /// (it stays in the pool).
    #[inline(always)]
    #[allow(clippy::inline_always)] // a store
    pub(crate) fn leave_released(&mut self) {
        self.live -= 1;
    }

    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.live == 0
    }

    #[inline(always)]
    fn as_slice(&self) -> &[Box<Frame>] {
        &self.vec[..self.live]
    }

    #[inline(always)]
    fn as_mut_slice(&mut self) -> &mut [Box<Frame>] {
        &mut self.vec[..self.live]
    }

    /// The live frames, oldest first (`{main}` at index 0). An iterator
    /// of its own ([`FrameIter`]), not a slice: the frames need not lie
    /// side by side.
    #[inline(always)]
    #[allow(clippy::inline_always)] // a slice of the live frames
    pub fn iter(&self) -> FrameIter<'_> {
        FrameIter(self.as_slice().iter())
    }

    /// The live frames, oldest first, to change.
    #[inline(always)]
    #[allow(clippy::inline_always)] // a slice of the live frames
    pub fn iter_mut(&mut self) -> FrameIterMut<'_> {
        FrameIterMut(self.as_mut_slice().iter_mut())
    }

    /// The oldest live frame (`{main}`'s, or a nested run's base).
    #[inline(always)]
    #[allow(clippy::inline_always)] // a slice of the live frames
    pub fn first(&self) -> Option<&Frame> {
        self.as_slice().first().map(|f| &**f)
    }

    /// The oldest live frame, to change.
    #[inline(always)]
    #[allow(clippy::inline_always)] // a slice of the live frames
    pub fn first_mut(&mut self) -> Option<&mut Frame> {
        self.as_mut_slice().first_mut().map(|f| &mut **f)
    }

    #[inline]
    pub fn push(&mut self, frame: Frame) {
        if crate::callstats::enabled() {
            crate::callstats::note_frame(frame.code(), frame.kind());
        }
        if self.live < self.vec.len() {
            *self.vec[self.live] = frame;
        } else {
            self.vec.push(Box::new(frame));
        }
        self.live += 1;
    }

    #[inline]
    pub fn pop(&mut self) -> Option<Frame> {
        if self.live == 0 {
            return None;
        }
        self.live -= 1;
        Some(*self.vec.remove(self.live))
    }

    /// Pushes a boxed frame (a generator's) as it is: its box takes the
    /// place of the released frame kept for the next call at this depth,
    /// which comes back for [`FrameStack::pop_boxed`] to put back. Only
    /// the pointers move. With no frame kept there, the box is appended
    /// and `None` is returned.
    #[inline]
    pub(crate) fn push_boxed(&mut self, mut frame: Box<Frame>) -> Option<Box<Frame>> {
        if crate::callstats::enabled() {
            crate::callstats::note_frame(frame.code(), frame.kind());
        }
        if let Some(slot) = self.vec.get_mut(self.live) {
            std::mem::swap(slot, &mut frame);
            self.live += 1;
            return Some(frame);
        }
        self.vec.push(frame);
        self.live += 1;
        None
    }

    /// Pushes a frame in its box as it is (a generator's, lent for a
    /// backtrace or an exception made inside it), above the live ones: the
    /// released frames kept for the next calls stay, one place up.
    #[inline]
    pub(crate) fn push_box(&mut self, frame: Box<Frame>) {
        self.vec.insert(self.live, frame);
        self.live += 1;
    }

    /// Pops the top frame in its box, as it is
    /// ([`FrameStack::push_box`]'s converse).
    #[inline]
    pub(crate) fn pop_box(&mut self) -> Option<Box<Frame>> {
        self.live = self.live.checked_sub(1)?;
        Some(self.vec.remove(self.live))
    }

    /// Pops the top frame in its box, putting `spare` (the released frame
    /// [`FrameStack::push_boxed`] gave back) in its place; with none, the
    /// place is given up when it is the last one kept, and otherwise takes
    /// an empty frame, for the frames kept above to stay where they are.
    /// `None` when the stack is empty.
    #[inline]
    pub(crate) fn pop_boxed(
        &mut self,
        spare: Option<Box<Frame>>,
        empty_code: &Rc<Code>,
        empty_vars: &Rc<RefCell<VarStore>>,
    ) -> Option<Box<Frame>> {
        let top = self.live.checked_sub(1)?;
        self.live = top;
        Some(match spare {
            Some(b) => std::mem::replace(&mut self.vec[top], b),
            None if top + 1 == self.vec.len() => self.vec.pop()?,
            None => std::mem::replace(
                &mut self.vec[top],
                Box::new(Frame::empty_builtin(empty_code, empty_vars)),
            ),
        })
    }

    #[inline]
    pub fn truncate(&mut self, len: usize) {
        if len < self.live {
            self.live = len;
            self.vec.truncate(len);
        }
    }

    #[inline]
    pub fn clear(&mut self) {
        self.live = 0;
        self.vec.clear();
    }

    #[inline]
    pub fn last(&self) -> Option<&Frame> {
        self.as_slice().last().map(|f| &**f)
    }

    #[inline]
    pub fn last_mut(&mut self) -> Option<&mut Frame> {
        self.as_mut_slice().last_mut().map(|f| &mut **f)
    }

    #[inline]
    pub fn get(&self, index: usize) -> Option<&Frame> {
        if index < self.live {
            self.vec.get(index).map(|f| &**f)
        } else {
            None
        }
    }

    #[inline]
    pub fn get_mut(&mut self, index: usize) -> Option<&mut Frame> {
        if index < self.live {
            self.vec.get_mut(index).map(|f| &mut **f)
        } else {
            None
        }
    }

    /// Reinitializes and advances the callee frame at `self.live` in place.
    #[inline]
    pub fn push_in_place(&mut self, code: &Rc<Code>, kind: FrameKind) -> usize {
        if crate::callstats::enabled() {
            crate::callstats::note_frame(code, kind);
        }
        let idx = self.live;
        if idx < self.vec.len() {
            let f = &mut self.vec[idx];
            if f.slots.cvs().len() == code.cv_names.len()
                && f.slots.tmps().len() == code.num_tmps as usize
                && f.iters.len() == code.num_iters as usize
                && f.fins.len() == code.num_finally as usize
            {
                f.reinit_same_call(code, kind);
            } else {
                f.reinit_for_call(code, kind);
            }
        } else {
            self.vec.push(Box::new(Frame::new(code.clone(), kind)));
        }
        self.live += 1;
        idx
    }

    /// Pushes the frame of a builtin call (`zend_execute_internal`'s small
    /// call frame on the VM stack) and returns it, for the caller to set
    /// the call's parts: the function, arguments, `$this`, scopes and names.
    ///
    /// A pooled frame at this depth is readied in place
    /// ([`Frame::reinit_for_builtin`]): its buffers stay with it for the
    /// next user call made at this depth, and no `Frame` is built and
    /// copied. Otherwise an empty frame for `empty_code` sharing
    /// `empty_vars` is appended. Every field the caller does not set is
    /// in its released state (that of [`Frame::clear_for_reuse`]).
    #[inline]
    pub(crate) fn push_builtin(
        &mut self,
        empty_code: &Rc<Code>,
        empty_vars: &Rc<RefCell<VarStore>>,
    ) -> &mut Frame {
        let idx = self.live;
        if idx < self.vec.len() {
            self.vec[idx].reinit_for_builtin(empty_code);
        } else {
            self.vec
                .push(Box::new(Frame::empty_builtin(empty_code, empty_vars)));
        }
        self.live = idx + 1;
        &mut self.vec[idx]
    }

    /// Pushes the frame of an included file or `eval()` sharing `vars`
    /// ([`Frame::with_vars`]), readied in the pooled frame at this depth
    /// when there is one ([`Frame::reinit_with_vars`]).
    pub(crate) fn push_with_vars(
        &mut self,
        code: &Rc<Code>,
        kind: FrameKind,
        vars: Rc<RefCell<VarStore>>,
    ) -> &mut Frame {
        let idx = self.live;
        let reused = self
            .vec
            .get_mut(idx)
            .is_some_and(|f| f.reinit_with_vars(code, kind, &vars));
        if reused {
            self.live = idx + 1;
        } else {
            self.push(Frame::with_vars(code.clone(), kind, vars, None));
        }
        &mut self.vec[idx]
    }

    /// Makes sure a released frame sits right above the live ones: the
    /// frame a call made at this depth is readied in (`exec/tape/calls.rs`
    /// prepares its calls in place). The first call at a depth normally
    /// leaves one there; when none did (only calls that push no frame ran
    /// so far: frameless builtins), an empty one is appended, as
    /// [`FrameStack::push_builtin`] appends it.
    #[inline(always)]
    #[allow(clippy::inline_always)] // one length test per prepared call
    pub(crate) fn ensure_pooled(
        &mut self,
        empty_code: &Rc<Code>,
        empty_vars: &Rc<RefCell<VarStore>>,
    ) {
        if self.vec.len() <= self.live {
            self.grow_pool(empty_code, empty_vars);
        }
    }

    /// [`FrameStack::ensure_pooled`]'s append, out of line.
    #[cold]
    #[inline(never)]
    fn grow_pool(&mut self, empty_code: &Rc<Code>, empty_vars: &Rc<RefCell<VarStore>>) {
        self.vec
            .push(Box::new(Frame::empty_builtin(empty_code, empty_vars)));
    }

    /// Releases the builtin frame on top of the stack in place
    /// ([`Frame::clear_builtin_for_reuse`]), keeping it in the pool.
    #[inline]
    pub(crate) fn release_builtin_top(
        &mut self,
        empty_code: &Rc<Code>,
        empty_vars: &Rc<RefCell<VarStore>>,
    ) {
        if self.live > 0 {
            self.live -= 1;
            self.vec[self.live].clear_builtin_for_reuse(empty_code, empty_vars);
        }
    }

    /// Releases the topmost frame in place (retaining it in `vec[live..]` for pool reuse).
    #[inline]
    pub fn release_top(&mut self, empty_code: &Rc<Code>) {
        if self.live > 0 {
            let last_idx = self.live - 1;
            self.vec[last_idx].clear_for_reuse(empty_code);
            self.pop_cleared_top();
        }
    }

    /// [`FrameStack::release_top`] of a returning frame, with what
    /// [`crate::gc::frame_released`] records first, the calling frame's
    /// `$this` taken from the frame below ([`Frame::release_returning`]).
    #[inline]
    pub(crate) fn release_top_returning(&mut self, empty_code: &Rc<Code>) {
        if self.live > 0 {
            let (callers, rest) = self.vec.split_at_mut(self.live - 1);
            if let Some(frame) = rest.first_mut() {
                let caller_this = callers.last().and_then(|c| c.this.as_ref());
                frame.release_returning(caller_this, empty_code);
            }
            self.pop_cleared_top();
        }
    }

    /// The rest of [`FrameStack::release_top`] once the top frame has been
    /// released in place ([`Frame::clear_for_reuse`]) by a caller that
    /// already holds it (`Vm::return_simple`): the frame leaves the live
    /// ones and stays in the pool, which is cut back to 128 spare frames.
    ///
    /// Inline, with the cut out of line: as a call of its own it cost ~15
    /// instructions per return for a decrement and a comparison.
    #[inline(always)]
    #[allow(clippy::inline_always)] // once per return
    pub(crate) fn pop_cleared_top(&mut self) {
        if self.live > 0 {
            self.live -= 1;
            if self.vec.len() > self.live + 128 {
                self.trim_pool();
            }
        }
    }

    /// Cuts the pool of released frames back to 128 spare frames
    /// ([`FrameStack::pop_cleared_top`] after a deep recursion unwound).
    #[cold]
    #[inline(never)]
    fn trim_pool(&mut self) {
        self.vec.truncate(self.live + 128);
    }

    /// Frees the released frames kept in `vec[live..]` for reuse.
    ///
    /// php-src takes call frames from the VM stack, whose first page is
    /// allocated at startup, so calls never show in `memory_get_usage()`;
    /// the pooled frames' buffers do. Freeing the pool before reading the
    /// usage makes every reading see an empty pool, so that it does not
    /// depend on the calls made before (Symfony's
    /// NativeSessionStorageTest).
    ///
    /// The live builtin frames, which may sit in pooled frames that kept
    /// the buffers of an earlier user call ([`FrameStack::push_builtin`]),
    /// give those back too and share `empty_vars` again: they own what a
    /// builtin frame built afresh owns, and nothing more.
    pub fn drop_pool(&mut self, empty_vars: &Rc<RefCell<VarStore>>) {
        self.vec.truncate(self.live);
        for f in &mut self.vec {
            if f.kind == FrameKind::Builtin {
                f.shrink_builtin(empty_vars);
            }
        }
    }

    /// Frees the spare frames kept above the live ones (the stack of a
    /// fiber being suspended: its pool would otherwise live as long as the
    /// fiber does).
    pub(crate) fn drop_spare(&mut self) {
        self.vec.truncate(self.live);
    }

    /// Takes the live frames in `range` off the stack, in their boxes
    /// (a fiber's prefix stashed while it runs: they move as pointers).
    pub fn drain<R>(&mut self, range: R) -> std::vec::Drain<'_, Box<Frame>>
    where
        R: std::ops::RangeBounds<usize>,
    {
        let start = match range.start_bound() {
            std::ops::Bound::Included(&s) => s,
            std::ops::Bound::Excluded(&s) => s + 1,
            std::ops::Bound::Unbounded => 0,
        };
        let end = match range.end_bound() {
            std::ops::Bound::Included(&e) => (e + 1).min(self.live),
            std::ops::Bound::Excluded(&e) => e.min(self.live),
            std::ops::Bound::Unbounded => self.live,
        };
        let count = end.saturating_sub(start);
        self.live = self.live.saturating_sub(count);
        self.vec.drain(start..end)
    }

    /// Pushes frames in their boxes ([`FrameStack::drain`],
    /// [`FrameStack::split_off`]), each in the place of the released frame
    /// kept at its depth, as [`FrameStack::push`] puts a frame there.
    pub fn extend<I: IntoIterator<Item = Box<Frame>>>(&mut self, iter: I) {
        for f in iter {
            if self.live < self.vec.len() {
                self.vec[self.live] = f;
            } else {
                self.vec.push(f);
            }
            self.live += 1;
        }
    }

    /// Takes the live frames from `at` on off the stack, in their boxes.
    pub fn split_off(&mut self, at: usize) -> Vec<Box<Frame>> {
        if at >= self.live {
            return Vec::new();
        }
        let count = self.live - at;
        self.live = at;
        self.vec.drain(at..(at + count)).collect()
    }

    /// Replaces the live frames in `range` by `replace_with` (frames in
    /// their boxes), dropping the released ones kept above.
    pub fn splice<R, I>(&mut self, range: R, replace_with: I) -> Vec<Box<Frame>>
    where
        R: std::ops::RangeBounds<usize>,
        I: IntoIterator<Item = Box<Frame>>,
    {
        self.vec.truncate(self.live);
        let removed: Vec<Box<Frame>> = self.vec.splice(range, replace_with).collect();
        self.live = self.vec.len();
        removed
    }

    pub fn insert(&mut self, index: usize, element: Frame) {
        self.vec.truncate(self.live);
        self.vec.insert(index, Box::new(element));
        self.live += 1;
    }

    /// The live frames, in their boxes.
    pub fn into_vec(mut self) -> Vec<Box<Frame>> {
        self.vec.truncate(self.live);
        self.vec
    }
}

impl IntoIterator for FrameStack {
    type Item = Box<Frame>;
    type IntoIter = std::vec::IntoIter<Box<Frame>>;

    fn into_iter(self) -> Self::IntoIter {
        self.into_vec().into_iter()
    }
}

/// The live frames of a [`FrameStack`], oldest first
/// ([`FrameStack::iter`]).
#[derive(Clone, Debug)]
pub struct FrameIter<'a>(std::slice::Iter<'a, Box<Frame>>);

#[allow(clippy::inline_always)] // forwarding, a few instructions each
impl<'a> Iterator for FrameIter<'a> {
    type Item = &'a Frame;
    #[inline(always)]
    fn next(&mut self) -> Option<&'a Frame> {
        self.0.next().map(|f| &**f)
    }
    #[inline(always)]
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.0.size_hint()
    }
    #[inline(always)]
    fn nth(&mut self, n: usize) -> Option<&'a Frame> {
        self.0.nth(n).map(|f| &**f)
    }
    #[inline(always)]
    fn last(self) -> Option<&'a Frame> {
        self.0.last().map(|f| &**f)
    }
    #[inline(always)]
    fn count(self) -> usize {
        self.0.count()
    }
}

#[allow(clippy::inline_always)] // forwarding, a few instructions each
impl<'a> DoubleEndedIterator for FrameIter<'a> {
    #[inline(always)]
    fn next_back(&mut self) -> Option<&'a Frame> {
        self.0.next_back().map(|f| &**f)
    }
    #[inline(always)]
    fn nth_back(&mut self, n: usize) -> Option<&'a Frame> {
        self.0.nth_back(n).map(|f| &**f)
    }
}

impl ExactSizeIterator for FrameIter<'_> {}
impl std::iter::FusedIterator for FrameIter<'_> {}

/// [`Vm::walk_frames`]: the current stack's frames, then each resumer's,
/// newest first.
pub type FrameWalk<'a> = std::iter::Chain<
    std::iter::Rev<FrameIter<'a>>,
    std::iter::FlatMap<
        std::iter::Rev<std::slice::Iter<'a, FrameStack>>,
        std::iter::Rev<FrameIter<'a>>,
        fn(&'a FrameStack) -> std::iter::Rev<FrameIter<'a>>,
    >,
>;

/// [`Vm::walk_frames_mut`].
pub type FrameWalkMut<'a> = std::iter::Chain<
    std::iter::Rev<FrameIterMut<'a>>,
    std::iter::FlatMap<
        std::iter::Rev<std::slice::IterMut<'a, FrameStack>>,
        std::iter::Rev<FrameIterMut<'a>>,
        fn(&'a mut FrameStack) -> std::iter::Rev<FrameIterMut<'a>>,
    >,
>;

/// The live frames of a [`FrameStack`], oldest first, to change
/// ([`FrameStack::iter_mut`]).
#[derive(Debug)]
pub struct FrameIterMut<'a>(std::slice::IterMut<'a, Box<Frame>>);

#[allow(clippy::inline_always)] // forwarding, a few instructions each
impl<'a> Iterator for FrameIterMut<'a> {
    type Item = &'a mut Frame;
    #[inline(always)]
    fn next(&mut self) -> Option<&'a mut Frame> {
        self.0.next().map(|f| &mut **f)
    }
    #[inline(always)]
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.0.size_hint()
    }
    #[inline(always)]
    fn nth(&mut self, n: usize) -> Option<&'a mut Frame> {
        self.0.nth(n).map(|f| &mut **f)
    }
}

#[allow(clippy::inline_always)] // forwarding, a few instructions each
impl<'a> DoubleEndedIterator for FrameIterMut<'a> {
    #[inline(always)]
    fn next_back(&mut self) -> Option<&'a mut Frame> {
        self.0.next_back().map(|f| &mut **f)
    }
    #[inline(always)]
    fn nth_back(&mut self, n: usize) -> Option<&'a mut Frame> {
        self.0.nth_back(n).map(|f| &mut **f)
    }
}

impl ExactSizeIterator for FrameIterMut<'_> {}
impl std::iter::FusedIterator for FrameIterMut<'_> {}

impl<'a> IntoIterator for &'a FrameStack {
    type Item = &'a Frame;
    type IntoIter = FrameIter<'a>;
    #[inline]
    fn into_iter(self) -> FrameIter<'a> {
        self.iter()
    }
}

impl<'a> IntoIterator for &'a mut FrameStack {
    type Item = &'a mut Frame;
    type IntoIter = FrameIterMut<'a>;
    #[inline]
    fn into_iter(self) -> FrameIterMut<'a> {
        self.iter_mut()
    }
}

#[allow(clippy::inline_always)] // forwarding, a few instructions each
impl std::ops::Index<usize> for FrameStack {
    type Output = Frame;
    #[inline(always)]
    fn index(&self, index: usize) -> &Frame {
        &self.as_slice()[index]
    }
}

#[allow(clippy::inline_always)] // forwarding, a few instructions each
impl std::ops::IndexMut<usize> for FrameStack {
    #[inline(always)]
    fn index_mut(&mut self, index: usize) -> &mut Frame {
        &mut self.as_mut_slice()[index]
    }
}

impl From<Vec<Box<Frame>>> for FrameStack {
    fn from(v: Vec<Box<Frame>>) -> Self {
        let live = v.len();
        Self { vec: v, live }
    }
}

/// What few frames carry, behind one pointer of the [`Frame`]
/// ([`Frame::cold`]): a call with extra named arguments, a generator's
/// frame, one that caught an exception, one with an `@` open, and a frame
/// attached to a symbol table whose slots it has mapped.
#[derive(Debug)]
pub struct FrameCold {
    /// Extra named args.
    pub named: Vec<(ZStr, Value)>,
    /// The generator this frame belongs to.
    pub generator: Option<Obj>,
    /// The exception being matched by `Catch` ops.
    pub pending_exc: Option<Obj>,
    /// The `error_reporting` masks saved by the `@` operators active in
    /// this frame (`ZEND_BEGIN_SILENCE`), restored when an exception
    /// leaves them.
    pub silence_saved: Vec<i64>,
    /// The attached table's slot of each compiled variable, as
    /// [`Frame::attach_symbol_table`] found them, for the table at
    /// `symtab_slots_of` (a table's slots never move while it lives): an
    /// included file's variables are not where the global table has its
    /// names, and each synchronisation would look them up by name.
    pub(crate) symtab_slots: Vec<u32>,
    pub(crate) symtab_slots_of: *const RefCell<VarStore>,
}

impl Default for FrameCold {
    fn default() -> Self {
        FrameCold {
            named: Vec::new(),
            generator: None,
            pending_exc: None,
            silence_saved: Vec::new(),
            symtab_slots: Vec::new(),
            symtab_slots_of: std::ptr::null(),
        }
    }
}

impl FrameCold {
    /// Whether nothing is held: the frame could do without it.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.named.is_empty()
            && self.generator.is_none()
            && self.pending_exc.is_none()
            && self.silence_saved.is_empty()
            && self.symtab_slots.is_empty()
            && self.symtab_slots_of.is_null()
    }
}

/// The compiled variables and temporaries of a [`Frame`]
/// (`perf/REDESIGN-FRAMES.md`, stage 1). Outside this module they are
/// reached only through the accessors, as slices: stage 2 replaces the two
/// vectors with one contiguous block per call on a VM stack, and only this
/// type and the frame's readying and release change. Its own field of the
/// frame, so that a borrow of the slots leaves the frame's other fields
/// free.
pub struct FrameSlots {
    /// The temporaries: the first `ntmp` of `tmps`' elements.
    tmp_ptr: NonNull<Value>,
    ntmp: u32,
    /// The compiled variables: the first `ncv` of `cvs`' elements.
    cv_ptr: NonNull<CvSlot>,
    ncv: u32,
    /// Temporaries' buffer. Past the first `ntmp`, its elements are
    /// released slots kept for a later call that needs more (its high-water
    /// mark): fitting the slots to another function is a length store, not
    /// a loop over the vector (`perf/REDESIGN-FRAMES.md`, stage 2).
    tmps: Vec<Value>,
    /// Compiled variables' buffer (inline values), likewise.
    cvs: Vec<CvSlot>,
}

impl Default for FrameSlots {
    fn default() -> Self {
        FrameSlots::from_vecs(Vec::new(), Vec::new())
    }
}

impl std::fmt::Debug for FrameSlots {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FrameSlots")
            .field("tmps", &self.tmps())
            .field("cvs", &self.cvs())
            .finish()
    }
}

impl FrameSlots {
    /// The slots held in these vectors: a frame built afresh.
    #[inline]
    fn from_vecs(tmps: Vec<Value>, cvs: Vec<CvSlot>) -> Self {
        let mut s = FrameSlots {
            tmp_ptr: NonNull::dangling(),
            ntmp: 0,
            cv_ptr: NonNull::dangling(),
            ncv: 0,
            tmps,
            cvs,
        };
        s.sync_all();
        s
    }

    /// Points the view at the whole vectors (a frame built afresh).
    #[inline]
    fn sync_all(&mut self) {
        self.sync_tmps();
        self.sync_cvs();
    }

    /// Points the temporaries' view at the whole vector (after a change
    /// to it that leaves no released slot past the view).
    #[inline]
    fn sync_tmps(&mut self) {
        self.tmp_ptr = NonNull::from(self.tmps.as_mut_slice()).cast();
        self.ntmp = u32::try_from(self.tmps.len()).expect("temporaries");
    }

    /// The same for the compiled variables.
    #[inline]
    fn sync_cvs(&mut self) {
        self.cv_ptr = NonNull::from(self.cvs.as_mut_slice()).cast();
        self.ncv = u32::try_from(self.cvs.len()).expect("compiled variables");
    }

    /// The compiled variables (`ZEND_CALL_VAR_NUM(ex, 0..last_var)`).
    #[inline(always)]
    #[allow(clippy::inline_always)] // two field reads
    #[must_use]
    pub fn cvs(&self) -> &[CvSlot] {
        // SAFETY: the view is the first `ncv` elements of `cvs` (`ncv` is
        // at most its length, and `cv_ptr` its buffer: every change to the
        // vector updates both), borrowed with `self`.
        unsafe { std::slice::from_raw_parts(self.cv_ptr.as_ptr(), self.ncv as usize) }
    }

    /// The compiled variables, to change.
    #[inline(always)]
    #[allow(clippy::inline_always)] // two field reads
    pub fn cvs_mut(&mut self) -> &mut [CvSlot] {
        // SAFETY: as `cvs`, borrowed mutably with `self`.
        unsafe { std::slice::from_raw_parts_mut(self.cv_ptr.as_ptr(), self.ncv as usize) }
    }

    /// The temporaries (`ZEND_CALL_VAR_NUM(ex, last_var..)`).
    #[inline(always)]
    #[allow(clippy::inline_always)] // two field reads
    #[must_use]
    pub fn tmps(&self) -> &[Value] {
        // SAFETY: as `cvs`, for `tmps`.
        unsafe { std::slice::from_raw_parts(self.tmp_ptr.as_ptr(), self.ntmp as usize) }
    }

    /// The temporaries, to change.
    #[inline(always)]
    #[allow(clippy::inline_always)] // two field reads
    pub fn tmps_mut(&mut self) -> &mut [Value] {
        // SAFETY: as `cvs_mut`, for `tmps`.
        unsafe { std::slice::from_raw_parts_mut(self.tmp_ptr.as_ptr(), self.ntmp as usize) }
    }

    /// Empties the temporaries' vector for the pool (`clear_frame_buffer`).
    #[inline]
    fn clear_tmps_buffer(&mut self) {
        clear_frame_buffer(&mut self.tmps);
        self.sync_tmps();
    }

    /// Empties the compiled variables' vector for the pool.
    #[inline]
    fn clear_cvs_buffer(&mut self) {
        clear_frame_buffer(&mut self.cvs);
        self.sync_cvs();
    }

    /// Cuts the released temporaries to none (`cut_released`): they stay
    /// in the vector, past the view.
    #[inline]
    fn cut_tmps(&mut self) {
        self.ntmp = 0;
    }

    /// Cuts the released compiled variables to none.
    #[inline]
    fn cut_cvs(&mut self) {
        self.ncv = 0;
    }

    /// Fits the released temporaries to `n`: a length store when the
    /// vector has them (released slots past the view), else it grows.
    #[inline(always)]
    #[allow(clippy::inline_always)] // a test and a store
    // (`n` is at most the vector's length, which `sync_tmps` checks fits.)
    #[allow(clippy::cast_possible_truncation)]
    fn fit_tmps(&mut self, n: usize) {
        if n <= self.tmps.len() {
            self.ntmp = n as u32;
        } else {
            self.grow_tmps(n);
        }
    }

    #[cold]
    #[inline(never)]
    fn grow_tmps(&mut self, n: usize) {
        self.tmps.resize_with(n, || Value::Null);
        self.sync_tmps();
    }

    /// Fits the released compiled variables to `n`, likewise.
    #[inline(always)]
    #[allow(clippy::inline_always)] // a test and a store
    // (`n` is at most the vector's length, which `sync_cvs` checks fits.)
    #[allow(clippy::cast_possible_truncation)]
    fn fit_cvs(&mut self, n: usize) {
        if n <= self.cvs.len() {
            self.ncv = n as u32;
        } else {
            self.grow_cvs(n);
        }
    }

    #[cold]
    #[inline(never)]
    fn grow_cvs(&mut self, n: usize) {
        self.cvs.resize_with(n, || CvSlot::new(None));
        self.sync_cvs();
    }

    /// Gives back the temporaries' buffer when every slot is released.
    #[inline]
    fn shrink_released_tmps(&mut self) {
        if self.tmps.iter().all(|v| matches!(v, Value::Null)) {
            self.tmps = Vec::new();
            self.sync_tmps();
        }
    }

    /// Gives back the compiled variables' buffer when every slot is
    /// released.
    #[inline]
    fn shrink_released_cvs(&mut self) {
        if self.cvs.iter().all(CvSlot::is_none) {
            self.cvs = Vec::new();
            self.sync_cvs();
        }
    }

    /// Changes the temporaries' storage itself, for the tests of the frame
    /// pool (what a released frame keeps): not for the VM's own code,
    /// which sees slices only. The view becomes the whole vector.
    #[doc(hidden)]
    pub fn edit_tmps_storage<R>(&mut self, f: impl FnOnce(&mut Vec<Value>) -> R) -> R {
        let r = f(&mut self.tmps);
        self.sync_tmps();
        r
    }

    /// Both, to change at once (an op reading one kind of slot and
    /// writing the other).
    #[inline(always)]
    #[allow(clippy::inline_always)] // four field reads
    pub fn split_mut(&mut self) -> (&mut [CvSlot], &mut [Value]) {
        // SAFETY: as `cvs_mut` and `tmps_mut`; two vectors never overlap.
        unsafe {
            (
                std::slice::from_raw_parts_mut(self.cv_ptr.as_ptr(), self.ncv as usize),
                std::slice::from_raw_parts_mut(self.tmp_ptr.as_ptr(), self.ntmp as usize),
            )
        }
    }
}

/// [`Vm::global_main_cv`]: the global-scope frame has no compiled
/// variable of the name.
pub(crate) const NO_MAIN_CV: u32 = u32::MAX;

/// [`Vm::bind_global_cached`]'s miss of its memory of the main frame's
/// variable (`Vm::global_main_cv`): the variable found by name in the main
/// code and remembered under the literal's key, out of line.
#[cold]
#[inline(never)]
fn main_cv_miss(
    entry: &mut (usize, std::rc::Weak<Code>, u32),
    addr: usize,
    code: &Rc<Code>,
    name: &[u8],
) -> Option<u32> {
    let found = code.cv_named(name);
    *entry = (addr, Rc::downgrade(code), found.unwrap_or(NO_MAIN_CV));
    found
}

/// [`Frame`]'s `call_state` bits.
///
/// `CS_CTOR`: whether this is a constructor call (`new` result is the object).
const CS_CTOR: u64 = 1;
/// Whether arguments were passed from strict-types code.
const CS_CALLER_STRICT: u64 = 1 << 1;
/// Whether the call came from internal code (no "called in" suffix).
const CS_FROM_INTERNAL: u64 = 1 << 2;
/// Made current by the tape's call protocol (`exec::tape::calls`), which
/// leaves every field but the slots, the passed arguments and the resume
/// state as [`Frame::clear_for_reuse`] leaves them: released by
/// [`Frame::release_returning`].
const CS_DIRECT: u64 = 1 << 3;
/// A plain call's frame: entered through a call plan
/// (`exec::tape::calls::call_plain`) or by the prepared call of a plain
/// declaration (`calls::enter`), with nothing but its slots, a method's
/// `$this` and scopes to release. Its return is `Vm::return_plain`, which
/// releases it through [`Frame::release_plain`]. Cleared by every release.
const CS_PLAIN: u64 = 1 << 4;
/// Released by [`Frame::release_returning`] and untouched since: every
/// field is in its released state, the slot vectors are sized for the code
/// of `ufunc`, which the frame still holds (`keeps_function`), and the
/// variable store is empty ([`Frame::is_released_for`]). A call of that
/// same function readies it with nothing left to do
/// (`exec::tape::calls::ready_frame`). Cleared by every other release and
/// by every readying.
const CS_RELEASED: u64 = 1 << 5;
/// The passed-argument count of a frame the tape's call protocol made
/// current (`ZEND_CALL_NUM_ARGS`), in the high half: its arguments are all
/// in their compiled variables, so `args` stays empty instead of holding a
/// `None` per argument. See [`Frame::num_args`].
const CS_ARGC_SHIFT: u32 = 32;
/// Every bit below the argument count.
const CS_FLAGS: u64 = (1 << CS_ARGC_SHIFT) - 1;

#[derive(Debug)]
pub struct Frame {
    /// The compiled variables and temporaries ([`FrameSlots`]).
    pub slots: FrameSlots,
    /// Foreach iterators.
    iters: Vec<Option<ForeachIter>>,
    /// Finally states.
    fins: Vec<FinState>,
    /// Pending calls.
    calls: Vec<PendingCall>,
    /// Whether a symbol table has been attached.
    symtab_attached: bool,
    /// Variables / attached symbol table. Reached through [`Frame::vars`],
    /// which marks the store as looked at (`vars_used`); only the frame's
    /// own readying and release read the field itself.
    vars_store: Rc<RefCell<VarStore>>,
    /// Whether anything has reached the variable store since the frame
    /// was readied ([`Frame::vars`], [`Frame::set_vars`]). Unset, the
    /// store is as the readying left it: this frame's alone, without
    /// values, own names or a name index, so a return has nothing to test
    /// or release there (three loads and a loop a call otherwise).
    vars_used: std::cell::Cell<bool>,
    /// Arguments as passed (positional; `None` = skipped, or already moved
    /// into its compiled variable when the frame was pushed).
    args: Vec<Option<Value>>,
    /// `$this`.
    this: Option<Obj>,
    /// The closure being executed.
    closure: Option<Obj>,
    /// Static variable storage for this call (closures have their own).
    statics: Option<Rc<RefCell<Vec<Option<PhpRef>>>>>,
    /// The function (None for top-level code). Written through
    /// [`Frame::set_func`] and [`Frame::take_func`] only, which keep `ufn`
    /// in step.
    func: Option<Func>,
    /// The user function `func` holds, uncounted (stage 3.1,
    /// `perf/REDESIGN-FRAMES.md`): `func`'s own handle keeps it alive, so
    /// the frame holds one counted handle, not two. Read by
    /// [`Frame::ufn_addr`] and [`ufn_of`].
    ufn: Option<NonNull<UserFunction>>,
    /// The code. In a user frame readied for a changed callee it is the
    /// function's own handle, uncounted (`code_borrowed`, stage 3.2,
    /// `perf/REDESIGN-FRAMES.md`): `func` keeps it alive. Written through
    /// [`Frame::set_code`] and [`Frame::borrow_user_code`]; the frame's
    /// drop releases it only when owned.
    code: CodeHandle,
    /// Whether `code` is borrowed from the function `func` holds (not
    /// counted).
    code_borrowed: bool,
    /// Next instruction.
    ip: usize,
    /// Class scope (`self`).
    scope: Option<Rc<Class>>,
    /// Called scope (`static`).
    called: Option<Rc<Class>>,
    /// Whether `scope` and `called` are uncounted (php-src's
    /// `fbc->common.scope` and `Z_OBJCE(This)`, plain pointers): set by a
    /// planned method call ([`Frame::set_borrowed_scopes`]), whose `$this`
    /// keeps its class, and so the method's scope (an ancestor or the
    /// class itself), alive. Any mutable access makes them counted first
    /// ([`Frame::own_scopes`]); the frame's release forgets them.
    scopes_borrowed: bool,
    /// Where the return value goes.
    ret: RetTarget,
    /// Frame kind.
    kind: FrameKind,
    /// The state only rare frames have ([`FrameCold`]): `None` in a plain
    /// call's frame, so readying, testing and releasing one touch a single
    /// word for all of it (php-src keeps the like in `call_info` flags and
    /// side tables: `ZEND_CALL_HAS_EXTRA_NAMED_PARAMS`,
    /// `ZEND_CALL_GENERATOR`, the silence temporaries). Set through
    /// [`Frame::cold_mut`]; read through the accessors of the same names.
    ///
    /// The box outlives its use: a frame that needed it once keeps it,
    /// emptied, for the next call in its slot (as it kept the buffers when
    /// they were fields: an `@` in a loop's callee allocates once, and
    /// `memory_get_usage()` does not move), and `cold_used` says whether
    /// it holds anything. Not in use, it is empty.
    cold: Option<Box<FrameCold>>,
    /// Whether `cold` is in use: the one test of the rare state.
    cold_used: bool,
    /// Builtin being executed (for backtraces).
    builtin_name: Option<ZStr>,
    /// Original method name for `__call` frames.
    magic_name: Option<ZStr>,
    /// Whether this invocation has an active begin/end observation.
    observed: bool,
    /// VM implementation frames must not be exposed as PHP calls.
    observer_hidden: bool,
    /// The call state, one word that a planned call sets and a release
    /// clears with one store each: the flags `CS_*` (each one documented
    /// at its constant) in the low bits, the passed-argument count of a
    /// directly entered frame (`direct_argc`) in the high 32.
    call_state: u64,
}

/// The user function a frame's `func` holds ([`Frame::ufunc`]), from the
/// field alone: for code that borrows the frame's other fields meanwhile.
#[inline(always)]
#[allow(clippy::inline_always)] // a tag test and a load
#[must_use]
pub fn user_fn(func: Option<&Func>) -> Option<&Rc<UserFunction>> {
    match func {
        Some(Func::User(u)) => Some(u),
        _ => None,
    }
}

/// The user function of a frame from its `func` and `ufn` fields alone
/// ([`Frame::ufunc`] without the variant test), borrowed as long as
/// `func`: for code that borrows the frame's other fields meanwhile.
#[inline(always)]
#[allow(clippy::inline_always)] // a load
#[must_use]
pub(crate) fn ufn_of(
    func: Option<&Func>,
    ufn: Option<NonNull<UserFunction>>,
) -> Option<&UserFunction> {
    debug_assert_eq!(
        ufn.map_or(0, |p| p.as_ptr() as usize),
        user_fn(func).map_or(0, |u| Rc::as_ptr(u) as usize)
    );
    // SAFETY: `ufn` is the address of the function `func` holds (every
    // write of `func` sets it: `Frame::set_func`, `Frame::take_func`), and
    // `func` is borrowed for the result's lifetime, so the function lives
    // at least that long.
    ufn.map(|p| unsafe { &*p.as_ptr() })
}

/// What the shared compiled-variable names of a frame's variable store
/// (`VarNames::shared`) are, as [`Frame::clear_for_reuse`] found them, so
/// that the rest of the release goes back to the store only to change
/// them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SharedNames {
    /// Not looked at.
    Unknown,
    /// None.
    None,
    /// Those of the frame's code.
    Code,
    /// Those of another code.
    Other,
}

/// Keep small call buffers allocation-free without retaining exceptional frame sizes.
///
/// An empty buffer is left alone: `Vec::clear` of an empty vector still
/// calls the element type's out-of-line slice `drop_in_place` (measured on
/// every return for the named and positional argument buffers).
#[inline]
fn clear_frame_buffer<T>(buffer: &mut Vec<T>) {
    if buffer.capacity() > 256 {
        *buffer = Vec::new();
    } else if !buffer.is_empty() {
        buffer.clear();
    }
}

/// [`clear_frame_buffer`] of the passed-argument buffer of a recycled
/// frame, without the out-of-line slice drop glue of `Vec::clear`: a call
/// with arguments leaves one entry per argument, `None` once moved into its
/// compiled variable (`ZEND_CALL_NUM_ARGS`), so the buffer is usually
/// non-empty but owns nothing. The values left in it (extra arguments) are
/// released front to back, as `clear` releases them.
#[inline]
fn clear_arg_buffer(buffer: &mut Vec<Option<Value>>) {
    if buffer.capacity() > 256 {
        *buffer = Vec::new();
        return;
    }
    for arg in &mut *buffer {
        if let Some(v) = arg.take() {
            release_slot(v);
        }
    }
    // SAFETY: every element is `None` now, which owns nothing, so cutting
    // the length to zero forgets no value (the elements are initialised
    // and `0 <= capacity`).
    unsafe { buffer.set_len(0) };
}

/// [`clear_arg_buffer`] of a returning builtin's frame
/// ([`Frame::release_native`]): every entry holds a sent argument, which
/// the caller's variable usually still holds too, so each is released as
/// [`release_cv`] releases a compiled variable (a handle that is not the
/// last decremented inline, without `Value`'s out-of-line drop glue: ~30
/// instructions an argument), front to back.
#[inline(always)]
#[allow(clippy::inline_always)] // once per tape builtin call
fn clear_native_args(buffer: &mut Vec<Option<Value>>) {
    if buffer.capacity() > 256 {
        *buffer = Vec::new();
        return;
    }
    for arg in &mut *buffer {
        release_native_arg(arg);
    }
    // SAFETY: every element is `None` now, which owns nothing, so cutting
    // the length to zero forgets no value (the elements are initialised
    // and `0 <= capacity`).
    unsafe { buffer.set_len(0) };
}

/// Releases one argument of a builtin's frame, leaving `None`: a scalar
/// is forgotten, a handle is read out of its slot alone (`take` copied the
/// whole `Option<Value>` through the stack in two overlapping pieces, a
/// failed store forward on every argument).
#[inline(always)]
#[allow(clippy::inline_always)] // once per argument of a builtin call
fn release_native_arg(arg: &mut Option<Value>) {
    /// Moves the handle out of `slot` (a field of `*arg`), leaving `None`.
    macro_rules! release {
        ($arg:ident, $h:ident, $wrap:path) => {{
            // SAFETY: the handle is moved out of its slot, which is then
            // overwritten (without dropping the old value) with `None`, so
            // it is owned, and released, exactly once.
            let h = unsafe { std::ptr::read($h) };
            unsafe { std::ptr::write($arg, None) };
            if h.refcount() > 1 {
                drop(h);
            } else {
                drop($wrap(h));
            }
        }};
    }
    match arg {
        None => {}
        Some(Value::Null | Value::Bool(_) | Value::Int(_) | Value::Float(_)) => {
            // Owns nothing: only the slot's state changes.
            std::mem::forget(std::mem::replace(arg, None));
        }
        Some(Value::Str(s)) => {
            // SAFETY: as in `release!`.
            let h = unsafe { std::ptr::read(s) };
            unsafe { std::ptr::write(arg, None) };
            drop(h);
        }
        Some(Value::Array(a)) => {
            let a: *const php_runtime::ZArray = a;
            release!(arg, a, Value::Array);
        }
        Some(Value::Object(o)) => {
            let o: *const php_runtime::Obj = o;
            release!(arg, o, Value::Object);
        }
        Some(Value::Reference(r)) => {
            let r: *const php_runtime::PhpRef = r;
            release!(arg, r, Value::Reference);
        }
        Some(_) => {
            if let Some(v) = arg.take() {
                release_cv(v);
            }
        }
    }
}

/// Empties an `Option` field of a frame being recycled. Only a set field is
/// written: storing `None` over an unknown value calls the payload's
/// out-of-line `drop_in_place` (an object handle's) even when it was
/// already `None`, the common case for most fields of a returning frame.
#[inline(always)]
#[allow(clippy::inline_always)] // a dozen fields per return
fn clear_opt<T>(slot: &mut Option<T>) {
    if slot.is_some() {
        *slot = None;
    }
}

/// [`clear_opt`] of a name field (a builtin frame's): `ZStr`'s release is
/// in line, where storing `None` over the `Option` called the out-of-line
/// drop glue (~15 instructions a builtin call).
#[inline(always)]
#[allow(clippy::inline_always)] // once per builtin call
fn release_name_field(slot: &mut Option<ZStr>) {
    if let Some(name) = slot.take() {
        drop(name);
    }
}

/// Empties an object-handle field (`$this`, the closure) of a frame
/// being recycled: a handle that is not the object's last is released
/// inline (`GC_DELREF`), without the call into `Option<Obj>`'s
/// out-of-line drop glue (~18 instructions a method or closure return);
/// the last one, whose release may run a destructor, is left to that glue
/// in place, as [`clear_opt`] leaves it (the field still holds the handle
/// while it is released).
#[inline(always)]
#[allow(clippy::inline_always)] // twice per direct return
fn release_obj_field(slot: &mut Option<Obj>) {
    let last = match slot.as_ref() {
        None => return,
        Some(o) => o.refcount() <= 1,
    };
    if last {
        release_last_obj_field(slot);
    } else if let Some(o) = slot.take() {
        drop(o);
    }
}

/// [`release_obj_field`] of an object's last handle, out of line.
#[cold]
#[inline(never)]
fn release_last_obj_field(slot: &mut Option<Obj>) {
    *slot = None;
}

/// Releases a value taken out of a compiled variable of a frame being
/// released (`i_free_compiled_variables`): like [`release_slot`], and a
/// string, or a handle of an object, array or reference that is not the
/// last, is released inline, its count decremented (`GC_DELREF`), without
/// the call into `Value`'s out-of-line drop glue and its dispatch on the
/// tag again. A last handle, which frees, is left to the drop glue.
#[inline(always)]
#[allow(clippy::inline_always)] // once per compiled variable of a return
fn release_cv(v: Value) {
    match v {
        Value::Null | Value::Bool(_) | Value::Int(_) | Value::Float(_) => std::mem::forget(v),
        Value::Str(s) => drop(s),
        Value::Object(o) if o.refcount() > 1 => drop(o),
        Value::Array(a) if a.refcount() > 1 => drop(a),
        Value::Reference(r) if r.refcount() > 1 => drop(r),
        other => drop(other),
    }
}

/// Releases a value taken out of a recycled frame's slot: scalars own
/// nothing and are forgotten (no `drop_in_place` call); anything else is
/// dropped as before.
#[inline(always)]
#[allow(clippy::inline_always)] // once per temporary and compiled variable
fn release_slot(v: Value) {
    if matches!(
        v,
        Value::Null | Value::Bool(_) | Value::Int(_) | Value::Float(_)
    ) {
        std::mem::forget(v);
    } else {
        drop(v);
    }
}

/// Whether `v` is counted: anything but `null`, a boolean or a number.
#[inline(always)]
#[allow(clippy::inline_always)] // once per temporary of a return
fn is_counted(v: &Value) -> bool {
    !matches!(
        v,
        Value::Null | Value::Bool(_) | Value::Int(_) | Value::Float(_)
    )
}

/// Releases a temporary of a returning frame in place
/// ([`Frame::release_direct_tmps`]): `null` costs the test alone, a
/// scalar the store of `null`, and only a counted value is moved out and
/// dropped.
#[inline(always)]
#[allow(clippy::inline_always)] // once per temporary of a return
fn release_tmp_in_place(t: &mut Value) {
    match t {
        Value::Null => {}
        Value::Bool(_) | Value::Int(_) | Value::Float(_) => {
            std::mem::forget(std::mem::replace(t, Value::Null));
        }
        _ => drop(std::mem::take(t)),
    }
}

/// Releases a compiled variable of a returning frame in place
/// (`i_free_compiled_variables`, with its `gc_check_possible_root`): the
/// tag is tested where the value is, so a scalar costs the store of the
/// undefined state and nothing else (no move of the value to the stack,
/// no dispatch on its tag again, as [`release_cv`] after `take` did), a
/// string an inline count decrement, and an array, an object or a
/// reference one call ([`release_rooted_cv`]).
#[inline(always)]
#[allow(clippy::inline_always)] // once per compiled variable of a return
fn release_cv_in_place(slot: &mut Option<Value>) {
    match slot {
        None => {}
        Some(Value::Null | Value::Bool(_) | Value::Int(_) | Value::Float(_)) => {
            // Owns nothing: the value is forgotten, not dropped.
            std::mem::forget(slot.take());
        }
        Some(Value::Str(_)) => match slot.take() {
            Some(Value::Str(s)) => drop(s),
            // Not reached: the slot held a string just above.
            other => drop(other),
        },
        Some(_) => release_rooted_cv(slot),
    }
}

/// [`release_cv_in_place`] of an array, an object or a reference: what
/// `crate::gc::cvs_released` records for it ([`crate::gc::possible_root`]:
/// a handle released to a non-zero count, or the elements of an array
/// whose last handle goes), then its release. Out of line: the call is
/// that of `possible_root` it replaces.
#[inline(never)]
fn release_rooted_cv(slot: &mut Option<Value>) {
    if let Some(v) = slot.take() {
        match v {
            // The last handle of an array: destroyed in one pass, its
            // elements' roots buffered as they go.
            Value::Array(a) if a.refcount() == 1 => {
                crate::gc::release_rooted_value(Value::Array(a));
            }
            v => {
                crate::gc::possible_root(&v);
                release_cv(v);
            }
        }
    }
}

/// Empties `v` and fills it with `n` values made by `make` (the
/// temporaries, iterators, finally slots and compiled variables of one
/// function, in a pooled frame buffer that usually has the capacity
/// already).
#[inline]
pub(crate) fn refill_with<T>(v: &mut Vec<T>, n: usize, make: impl Fn() -> T) {
    // A recycled buffer is usually empty already (see `clear_frame_buffer`).
    if !v.is_empty() {
        v.clear();
    }
    if n != 0 {
        // `resize_with` stores the length once, after the loop; a `push`
        // per element stored it every time (~9 instructions an element).
        v.resize_with(n, make);
    }
}

/// Cuts or grows `v`, whose elements are all in their released state, to
/// `n` elements, making the new ones with `make`: the ones kept are not
/// written ([`Frame::reinit_for_call`]).
#[inline]
fn fit_released<T>(v: &mut Vec<T>, n: usize, make: impl Fn() -> T) {
    if v.len() > n {
        forget_released(v, n);
    } else if v.len() < n {
        v.resize_with(n, make);
    }
}

/// Empties `v`, whose elements are all in their released state
/// ([`fit_released`] to no element; [`Frame::reinit_for_builtin`]).
#[inline]
fn cut_released<T>(v: &mut Vec<T>) {
    forget_released(v, 0);
}

/// Cuts `v` to `n` elements without dropping the ones cut, which own
/// nothing (released slots, scalars): each is popped and forgotten, a
/// loop that reads nothing it uses and compiles to one store of the
/// length. `truncate` and `clear` run the drop glue of every element (a
/// jump on the tag of each temporary, or a call of the out-of-line glue:
/// ~10 instructions each), and a forgotten `drain` leaves a call of the
/// drain's own out-of-line drop (~22 instructions a cut).
#[inline(always)]
#[allow(clippy::inline_always)] // a store, in the callers' own loops
pub(crate) fn forget_released<T>(v: &mut Vec<T>, n: usize) {
    if v.len() > n {
        // SAFETY: `n` is below the length, and the elements cut are
        // released: they own nothing, so not dropping them forgets nothing
        // (the callers' contract, above).
        unsafe { v.set_len(n) };
    }
}

/// Moves the last frame of `from` onto the end of `to` with one copy.
///
/// php-src reuses the VM stack memory in place
/// (`zend_vm_stack_push_call_frame` / `zend_vm_stack_free_call_frame`); the
/// frame pool stands in for that, and a `Frame` is a few hundred bytes, so
/// how it travels matters: `Vec::pop` + `Vec::push` and `extend(drain(..))`
/// both copy it twice, through a temporary (measured at 227 instructions
/// per transfer). Returns `false`, moving nothing, when `from` is empty.
#[inline]
#[allow(dead_code)]
pub(crate) fn move_last_frame(from: &mut Vec<Frame>, to: &mut Vec<Frame>) -> bool {
    let Some(last) = from.len().checked_sub(1) else {
        return false;
    };
    to.reserve(1);
    let len = to.len();
    // SAFETY: `from[last]` is an initialised element, and `to` has room
    // for one more element after `reserve`. The frame's bytes are copied
    // once into that spare slot; `from` then stops owning the frame (its
    // length is cut below `last`) and `to` starts owning the copy (its
    // length is raised over it). Nothing between the copy and the two
    // length stores can panic, so the frame is owned by exactly one of the
    // two vectors at every point: this is `Vec::pop` followed by
    // `Vec::push` without the intermediate value.
    unsafe {
        std::ptr::copy_nonoverlapping(from.as_ptr().add(last), to.as_mut_ptr().add(len), 1);
        from.set_len(last);
        to.set_len(len + 1);
    }
    true
}

/// A frame's code handle ([`Frame::code`]): an `Rc` that the frame may
/// hold uncounted (borrowed from its function). Not `Clone`: `.clone()`
/// goes through `Deref` to `Rc::clone`, a counted handle of its own.
///
/// **The invariant of a borrowed code** (`Frame::code_borrowed`): the
/// function whose `code` handle it copies, which owns the counted handle,
/// outlives the borrow. The frame's `func` holds that function for as long
/// as the code is borrowed: every write of `func` other than
/// `Frame::borrow_user_code` makes the code owned first (`own_code`). The
/// function's code is also not mutated while borrowed: nothing changes an
/// op array a function holds once it is declared (the optimizer's
/// `Rc::get_mut` runs on a freshly compiled unit, before any frame can
/// borrow its code; [`code_is_borrowed`] asserts it in debug builds).
pub struct CodeHandle(ManuallyDrop<Rc<Code>>);

#[cfg(debug_assertions)]
thread_local! {
    /// The op arrays borrowed by frames, with the number of borrows (debug
    /// builds: `code_is_borrowed`).
    static BORROWED_CODE: std::cell::RefCell<HashMap<usize, usize>> =
        std::cell::RefCell::new(HashMap::new());
}

/// Counts a borrow of `code` taken (`+1`) or given up (`-1`), in debug
/// builds.
#[inline(always)]
#[allow(clippy::inline_always)] // nothing in a release build
fn note_borrow(code: &Rc<Code>, taken: bool) {
    // (Persistent memory: the table's growth is no request's, and counted
    // it showed in a debug build's `memory_get_usage()`.)
    #[cfg(debug_assertions)]
    php_memlimit::persistent(|| {
        BORROWED_CODE.with(|b| {
            let mut b = b.borrow_mut();
            let key = Rc::as_ptr(code) as usize;
            let n = b.entry(key).or_insert(0);
            if taken {
                *n += 1;
            } else {
                *n -= 1;
                if *n == 0 {
                    b.remove(&key);
                }
            }
        });
    });
    #[cfg(not(debug_assertions))]
    let _ = (code, taken);
}

/// Whether a frame holds `code` borrowed ([`CodeHandle`]): always `false`
/// in a release build, where it is not tracked. For the debug assertion of
/// code that mutates an op array in place.
#[must_use]
pub fn code_is_borrowed(code: *const Code) -> bool {
    #[cfg(debug_assertions)]
    {
        BORROWED_CODE.with(|b| b.borrow().contains_key(&(code as usize)))
    }
    #[cfg(not(debug_assertions))]
    {
        let _ = code;
        false
    }
}

impl CodeHandle {
    #[inline(always)]
    #[allow(clippy::inline_always)] // a move and a flag test
    fn new(code: Rc<Code>) -> Self {
        // Every frame takes its code here: what runs is marked, so that
        // clearing the caches skips the rest (`Code::clear_runtime_caches`).
        code.mark_used();
        CodeHandle(ManuallyDrop::new(code))
    }
}

impl std::ops::Deref for CodeHandle {
    type Target = Rc<Code>;
    #[inline(always)]
    #[allow(clippy::inline_always)] // a field read
    fn deref(&self) -> &Rc<Code> {
        &self.0
    }
}

impl std::fmt::Debug for CodeHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        (**self).fmt(f)
    }
}

/// A frame's parts a return reads apart ([`Frame::return_parts_mut`]).
pub(crate) struct ReturnParts<'a> {
    pub(crate) func: Option<&'a Func>,
    pub(crate) ufn: Option<NonNull<UserFunction>>,
    /// (The fields themselves: read only when a declared type is tested.)
    pub(crate) scope: &'a Option<Rc<Class>>,
    pub(crate) called: &'a Option<Rc<Class>>,
    pub(crate) slots: &'a mut FrameSlots,
    pub(crate) code: &'a OpArray,
}

/// Byte offsets of the header fields compiled traces read
/// (`exec::tape::jit`): the header's layout, kept with the fields.
pub(crate) const FRAME_THIS_OFFSET: usize = std::mem::offset_of!(Frame, this);
pub(crate) const FRAME_SCOPE_OFFSET: usize = std::mem::offset_of!(Frame, scope);
pub(crate) const FRAME_CALLED_OFFSET: usize = std::mem::offset_of!(Frame, called);

// ---- The header view (stage 3.4, `perf/REDESIGN-FRAMES.md`) ----
//
// Outside this module the frame's header fields are reached only through
// these, so that a later stage can move them into a block header on the
// VM stack.
impl Frame {
    /// The frame's variable store (see `perf/REDESIGN-FRAMES.md`, header
    /// view).
    #[inline(always)]
    #[allow(clippy::inline_always)] // a field access
    pub(crate) fn vars_store(&self) -> &Rc<RefCell<VarStore>> {
        &self.vars_store
    }

    /// The user function of a user frame, as the raw handle
    /// (`perf/REDESIGN-FRAMES.md`, stage 3.1).
    #[inline(always)]
    #[allow(clippy::inline_always)] // a field access
    pub(crate) fn ufn_ptr(&self) -> Option<NonNull<UserFunction>> {
        self.ufn
    }

    /// `released_direct` (a frame flag; see `perf/REDESIGN-FRAMES.md`,
    /// header view).
    #[inline(always)]
    #[allow(clippy::inline_always)] // a field access
    pub(crate) fn released_direct(&self) -> bool {
        self.call_state & CS_RELEASED != 0
    }

    /// Sets `released_direct`.
    #[inline(always)]
    #[allow(clippy::inline_always)] // a field access
    pub(crate) fn set_released_direct(&mut self, v: bool) {
        self.call_state = (self.call_state & !CS_RELEASED) | if v { CS_RELEASED } else { 0 };
    }

    /// The slots and the argument buffer at once (arguments are moved
    /// from the buffer into the compiled variables).
    #[inline(always)]
    #[allow(clippy::inline_always)] // two field accesses
    pub fn slots_args_mut(&mut self) -> (&mut FrameSlots, &mut Vec<Option<Value>>) {
        (&mut self.slots, &mut self.args)
    }

    /// The argument buffer (extra arguments; see `perf/REDESIGN-FRAMES.md`,
    /// header view).
    #[inline(always)]
    #[allow(clippy::inline_always)] // a field access
    pub fn args(&self) -> &Vec<Option<Value>> {
        &self.args
    }

    /// The argument buffer, writable.
    #[inline(always)]
    #[allow(clippy::inline_always)] // a field access
    pub fn args_mut(&mut self) -> &mut Vec<Option<Value>> {
        &mut self.args
    }

    /// The pending calls, the slots and the code at once (an argument is
    /// sent from a slot or a literal into the pending call).
    #[inline(always)]
    #[allow(clippy::inline_always)] // three field accesses
    pub fn calls_slots_code_mut(
        &mut self,
    ) -> (&mut Vec<PendingCall>, &mut FrameSlots, &CodeHandle) {
        (&mut self.calls, &mut self.slots, &self.code)
    }

    /// The closure and the slots at once (a closure's bound variables are
    /// copied into the slots).
    #[inline(always)]
    #[allow(clippy::inline_always)] // two field accesses
    pub fn closure_slots_mut(&mut self) -> (&Option<Obj>, &mut FrameSlots) {
        (&self.closure, &mut self.slots)
    }

    /// `calls` (see `perf/REDESIGN-FRAMES.md`, header view).
    #[inline(always)]
    #[allow(clippy::inline_always)] // a field access
    pub fn calls(&self) -> &Vec<PendingCall> {
        &self.calls
    }

    /// `calls`, writable.
    #[inline(always)]
    #[allow(clippy::inline_always)] // a field access
    pub fn calls_mut(&mut self) -> &mut Vec<PendingCall> {
        &mut self.calls
    }

    /// `closure` (see `perf/REDESIGN-FRAMES.md`, header view).
    #[inline(always)]
    #[allow(clippy::inline_always)] // a field access
    pub fn closure(&self) -> &Option<Obj> {
        &self.closure
    }

    /// `closure`, writable.
    #[inline(always)]
    #[allow(clippy::inline_always)] // a field access
    pub fn closure_mut(&mut self) -> &mut Option<Obj> {
        &mut self.closure
    }

    /// `statics` (see `perf/REDESIGN-FRAMES.md`, header view).
    #[inline(always)]
    #[allow(clippy::inline_always)] // a field access
    pub fn statics(&self) -> &Option<Rc<RefCell<Vec<Option<PhpRef>>>>> {
        &self.statics
    }

    /// `statics`, writable.
    #[inline(always)]
    #[allow(clippy::inline_always)] // a field access
    pub fn statics_mut(&mut self) -> &mut Option<Rc<RefCell<Vec<Option<PhpRef>>>>> {
        &mut self.statics
    }

    /// `symtab_attached` (a frame flag; see `perf/REDESIGN-FRAMES.md`, header view).
    #[inline(always)]
    #[allow(clippy::inline_always)] // a field read
    #[must_use]
    pub fn symtab_attached(&self) -> bool {
        self.symtab_attached
    }

    /// Sets `symtab_attached`.
    #[inline(always)]
    #[allow(clippy::inline_always)] // a field write
    pub fn set_symtab_attached(&mut self, v: bool) {
        self.symtab_attached = v;
    }

    /// `is_ctor` (a frame flag; see `perf/REDESIGN-FRAMES.md`, header view).
    #[inline(always)]
    #[allow(clippy::inline_always)] // a field read
    #[must_use]
    pub fn is_ctor(&self) -> bool {
        self.call_state & CS_CTOR != 0
    }

    /// Sets `is_ctor`.
    #[inline(always)]
    #[allow(clippy::inline_always)] // a field write
    pub fn set_is_ctor(&mut self, v: bool) {
        self.call_state = (self.call_state & !CS_CTOR) | if v { CS_CTOR } else { 0 };
    }

    /// `caller_strict` (a frame flag; see `perf/REDESIGN-FRAMES.md`, header view).
    #[inline(always)]
    #[allow(clippy::inline_always)] // a field read
    #[must_use]
    pub fn caller_strict(&self) -> bool {
        self.call_state & CS_CALLER_STRICT != 0
    }

    /// Sets `caller_strict`.
    #[inline(always)]
    #[allow(clippy::inline_always)] // a field write
    pub fn set_caller_strict(&mut self, v: bool) {
        self.call_state =
            (self.call_state & !CS_CALLER_STRICT) | if v { CS_CALLER_STRICT } else { 0 };
    }

    /// `called_from_internal` (a frame flag; see `perf/REDESIGN-FRAMES.md`, header view).
    #[inline(always)]
    #[allow(clippy::inline_always)] // a field read
    #[must_use]
    pub fn called_from_internal(&self) -> bool {
        self.call_state & CS_FROM_INTERNAL != 0
    }

    /// Sets `called_from_internal`.
    #[inline(always)]
    #[allow(clippy::inline_always)] // a field write
    pub fn set_called_from_internal(&mut self, v: bool) {
        self.call_state =
            (self.call_state & !CS_FROM_INTERNAL) | if v { CS_FROM_INTERNAL } else { 0 };
    }

    /// `observed` (a frame flag; see `perf/REDESIGN-FRAMES.md`, header view).
    #[inline(always)]
    #[allow(clippy::inline_always)] // a field read
    #[must_use]
    pub(crate) fn observed(&self) -> bool {
        self.observed
    }

    /// Sets `observed`.
    #[inline(always)]
    #[allow(clippy::inline_always)] // a field write
    pub(crate) fn set_observed(&mut self, v: bool) {
        self.observed = v;
    }

    /// `observer_hidden` (a frame flag; see `perf/REDESIGN-FRAMES.md`, header view).
    #[inline(always)]
    #[allow(clippy::inline_always)] // a field read
    #[must_use]
    pub(crate) fn observer_hidden(&self) -> bool {
        self.observer_hidden
    }

    /// Sets `observer_hidden`.
    #[inline(always)]
    #[allow(clippy::inline_always)] // a field write
    pub(crate) fn set_observer_hidden(&mut self, v: bool) {
        self.observer_hidden = v;
    }

    /// `direct` (a frame flag; see `perf/REDESIGN-FRAMES.md`, header view).
    #[inline(always)]
    #[allow(clippy::inline_always)] // a field read
    #[must_use]
    #[allow(dead_code)] // the header view's read of the flag, for stage 3.4's block header
    pub(crate) fn direct(&self) -> bool {
        self.call_state & CS_DIRECT != 0
    }

    /// Sets `direct`.
    #[inline(always)]
    #[allow(clippy::inline_always)] // a field write
    pub(crate) fn set_direct(&mut self, v: bool) {
        self.call_state = (self.call_state & !CS_DIRECT) | if v { CS_DIRECT } else { 0 };
    }

    /// `plain` (a frame flag; see `perf/REDESIGN-FRAMES.md`, header view).
    #[inline(always)]
    #[allow(clippy::inline_always)] // a field read
    #[must_use]
    pub(crate) fn plain(&self) -> bool {
        self.call_state & CS_PLAIN != 0
    }

    /// Sets `plain`.
    #[inline(always)]
    #[allow(clippy::inline_always)] // a field write
    pub(crate) fn set_plain(&mut self, v: bool) {
        self.call_state = (self.call_state & !CS_PLAIN) | if v { CS_PLAIN } else { 0 };
    }

    /// The foreach iterators.
    #[inline(always)]
    #[allow(clippy::inline_always)] // a field access (see `perf/REDESIGN-FRAMES.md`, header view)
    pub fn iters(&self) -> &Vec<Option<ForeachIter>> {
        &self.iters
    }

    /// The foreach iterators, writable.
    #[inline(always)]
    #[allow(clippy::inline_always)] // a field access
    pub fn iters_mut(&mut self) -> &mut Vec<Option<ForeachIter>> {
        &mut self.iters
    }

    /// The slots and the foreach iterators at once (the foreach steps
    /// write a variable while they hold the iterator).
    #[inline(always)]
    #[allow(clippy::inline_always)] // two field accesses
    pub fn slots_iters_mut(&mut self) -> (&mut FrameSlots, &mut Vec<Option<ForeachIter>>) {
        (&mut self.slots, &mut self.iters)
    }

    /// The finally states.
    #[inline(always)]
    #[allow(clippy::inline_always)] // a field access
    pub fn fins(&self) -> &Vec<FinState> {
        &self.fins
    }

    /// The finally states, writable.
    #[inline(always)]
    #[allow(clippy::inline_always)] // a field access
    pub fn fins_mut(&mut self) -> &mut Vec<FinState> {
        &mut self.fins
    }

    /// The function, the scopes, the slots and the code apart: for code that
    /// changes a slot while it tests a value against the scopes (a
    /// declared return type).
    #[inline(always)]
    #[allow(clippy::inline_always)] // field reads
    pub(crate) fn return_parts_mut(&mut self) -> ReturnParts<'_> {
        ReturnParts {
            func: self.func.as_ref(),
            ufn: self.ufn,
            scope: &self.scope,
            called: &self.called,
            slots: &mut self.slots,
            code: &self.code,
        }
    }

    /// The `ip` field.
    #[inline(always)]
    #[allow(clippy::inline_always)] // a field read
    #[must_use]
    pub fn ip(&self) -> usize {
        self.ip
    }

    /// Sets the `ip` field.
    #[inline(always)]
    #[allow(clippy::inline_always)] // a field write
    pub fn set_ip(&mut self, v: usize) {
        self.ip = v;
    }

    /// The `ret` field.
    #[inline(always)]
    #[allow(clippy::inline_always)] // a field read
    #[must_use]
    pub fn ret(&self) -> RetTarget {
        self.ret
    }

    /// Sets the `ret` field.
    #[inline(always)]
    #[allow(clippy::inline_always)] // a field write
    pub fn set_ret(&mut self, v: RetTarget) {
        self.ret = v;
    }

    /// The `kind` field.
    #[inline(always)]
    #[allow(clippy::inline_always)] // a field read
    #[must_use]
    pub fn kind(&self) -> FrameKind {
        self.kind
    }

    /// Sets the `kind` field.
    #[inline(always)]
    #[allow(clippy::inline_always)] // a field write
    pub fn set_kind(&mut self, v: FrameKind) {
        self.kind = v;
    }

    /// The `builtin_name` field.
    #[inline(always)]
    #[allow(clippy::inline_always)] // a field read
    #[must_use]
    pub fn builtin_name(&self) -> Option<&ZStr> {
        self.builtin_name.as_ref()
    }

    /// The `builtin_name` field itself.
    #[inline(always)]
    #[allow(clippy::inline_always)] // a field read
    #[must_use]
    pub fn builtin_name_ref(&self) -> &Option<ZStr> {
        &self.builtin_name
    }

    /// The `builtin_name` field, to change.
    #[inline(always)]
    #[allow(clippy::inline_always)] // a field read
    pub fn builtin_name_mut(&mut self) -> &mut Option<ZStr> {
        &mut self.builtin_name
    }

    /// The `magic_name` field.
    #[inline(always)]
    #[allow(clippy::inline_always)] // a field read
    #[must_use]
    pub fn magic_name(&self) -> Option<&ZStr> {
        self.magic_name.as_ref()
    }

    /// The `magic_name` field itself.
    #[inline(always)]
    #[allow(clippy::inline_always)] // a field read
    #[must_use]
    pub fn magic_name_ref(&self) -> &Option<ZStr> {
        &self.magic_name
    }

    /// The `magic_name` field, to change.
    #[inline(always)]
    #[allow(clippy::inline_always)] // a field read
    pub fn magic_name_mut(&mut self) -> &mut Option<ZStr> {
        &mut self.magic_name
    }

    /// The call state of a frame a call enters, in one store: made
    /// current by the tape's call protocol (`direct`), with the caller's
    /// strictness, whether native code called, whether it constructs,
    /// whether its return is the plain one, and the passed-argument count.
    /// Clears `released_direct`: the frame is in use.
    #[inline(always)]
    #[allow(clippy::inline_always)] // one store on every call
    #[allow(clippy::fn_params_excessive_bools)] // the flags it packs
    pub(crate) fn set_entered(
        &mut self,
        ctor: bool,
        strict: bool,
        from_internal: bool,
        plain: bool,
        argc: u32,
    ) {
        let bit = |b: bool, c: u64| if b { c } else { 0 };
        self.call_state = CS_DIRECT
            | bit(ctor, CS_CTOR)
            | bit(strict, CS_CALLER_STRICT)
            | bit(from_internal, CS_FROM_INTERNAL)
            | bit(plain, CS_PLAIN)
            | (u64::from(argc) << CS_ARGC_SHIFT);
    }

    /// Sets the `direct_argc` field.
    #[inline(always)]
    #[allow(clippy::inline_always)] // a field write
    pub(crate) fn set_direct_argc(&mut self, v: u32) {
        self.call_state = (self.call_state & CS_FLAGS) | (u64::from(v) << CS_ARGC_SHIFT);
    }

    /// The `this` field.
    #[inline(always)]
    #[allow(clippy::inline_always)] // a field read
    #[must_use]
    pub fn this(&self) -> Option<&Obj> {
        self.this.as_ref()
    }

    /// The `this` field itself.
    #[inline(always)]
    #[allow(clippy::inline_always)] // a field read
    #[must_use]
    pub fn this_ref(&self) -> &Option<Obj> {
        &self.this
    }

    /// The `this` field, to change.
    #[inline(always)]
    #[allow(clippy::inline_always)] // a field read
    pub fn this_mut(&mut self) -> &mut Option<Obj> {
        // (`$this` keeps borrowed scopes alive: once it may change, they
        // are counted.)
        self.own_scopes();
        &mut self.this
    }

    /// The `scope` field.
    #[inline(always)]
    #[allow(clippy::inline_always)] // a field read
    #[must_use]
    pub fn scope(&self) -> Option<&Rc<Class>> {
        self.scope.as_ref()
    }

    /// The `scope` field itself.
    #[inline(always)]
    #[allow(clippy::inline_always)] // a field read
    #[must_use]
    pub fn scope_ref(&self) -> &Option<Rc<Class>> {
        &self.scope
    }

    /// The `scope` field, to change.
    #[inline(always)]
    #[allow(clippy::inline_always)] // a field read
    pub fn scope_mut(&mut self) -> &mut Option<Rc<Class>> {
        self.own_scopes();
        &mut self.scope
    }

    /// The `called` field.
    #[inline(always)]
    #[allow(clippy::inline_always)] // a field read
    #[must_use]
    pub fn called(&self) -> Option<&Rc<Class>> {
        self.called.as_ref()
    }

    /// The `called` field itself.
    #[inline(always)]
    #[allow(clippy::inline_always)] // a field read
    #[must_use]
    pub fn called_ref(&self) -> &Option<Rc<Class>> {
        &self.called
    }

    /// The `called` field, to change.
    #[inline(always)]
    #[allow(clippy::inline_always)] // a field read
    pub fn called_mut(&mut self) -> &mut Option<Rc<Class>> {
        self.own_scopes();
        &mut self.called
    }

    /// Makes borrowed `scope` and `called` counted ([`Frame::scopes_borrowed`]).
    #[inline(always)]
    #[allow(clippy::inline_always)] // a flag test on every mutable access
    fn own_scopes(&mut self) {
        if self.scopes_borrowed {
            self.own_scopes_slow();
        }
    }

    #[cold]
    #[inline(never)]
    fn own_scopes_slow(&mut self) {
        self.scopes_borrowed = false;
        for c in [&self.scope, &self.called].into_iter().flatten() {
            // SAFETY: a borrowed handle points at a live class (see
            // `scopes_borrowed`); the count it lacked is added.
            unsafe { Rc::increment_strong_count(Rc::as_ptr(c)) };
        }
    }

    /// Empties `scope` and `called`: borrowed ones are forgotten, counted
    /// ones released.
    #[inline(always)]
    #[allow(clippy::inline_always)] // in each release path
    fn clear_scopes(&mut self) {
        if std::mem::replace(&mut self.scopes_borrowed, false) {
            std::mem::forget(self.scope.take());
            std::mem::forget(self.called.take());
        } else {
            clear_opt(&mut self.scope);
            clear_opt(&mut self.called);
        }
    }

    /// Sets `scope` and `called` of a frame holding neither, uncounted
    /// (php-src's plain pointers), for a call whose `$this` (already in the
    /// frame, or set right after with no access in between) is an object of
    /// `called`, and whose method's scope `scope` is `called` or an
    /// ancestor: alive as long as `$this` is.
    ///
    /// # Safety
    /// `scope` and `called` point at live classes kept alive by the frame's
    /// `$this`, as above.
    #[inline(always)]
    #[allow(clippy::inline_always)] // once per planned method call
    pub(crate) unsafe fn set_borrowed_scopes(&mut self, scope: *const Class, called: *const Class) {
        debug_assert!(self.scope.is_none() && self.called.is_none() && !self.scopes_borrowed);
        // SAFETY: the caller's contract; these handles are never released
        // as counted ones (`clear_scopes`, the frame's drop).
        unsafe {
            self.scope = Some(Rc::from_raw(scope));
            self.called = Some(Rc::from_raw(called));
        }
        self.scopes_borrowed = true;
    }
}

impl Drop for Frame {
    fn drop(&mut self) {
        // No table slot may name a variable about to be freed.
        self.leave_symtab();
        if self.scopes_borrowed {
            std::mem::forget(self.scope.take());
            std::mem::forget(self.called.take());
        }
        if self.code_borrowed {
            // Borrowed: not released (the function owns the counted
            // handle, and `func`, dropped after this, still holds it).
            note_borrow(&self.code, false);
        } else {
            // SAFETY: an owned `code` is dropped once, here; the field is
            // not used again.
            unsafe { ManuallyDrop::drop(&mut self.code.0) };
        }
    }
}

impl Frame {
    /// Makes `code` the frame's code, owned (counted).
    #[inline]
    pub fn set_code(&mut self, code: Rc<Code>) {
        let old = std::mem::replace(&mut self.code, CodeHandle::new(code));
        if std::mem::replace(&mut self.code_borrowed, false) {
            // Borrowed: forgotten, never counted.
            note_borrow(&old, false);
        } else {
            drop(ManuallyDrop::into_inner(old.0));
        }
    }

    /// Makes `uf` the frame's function and its code the frame's code,
    /// borrowed: no reference count changes for the code (the readying of
    /// a released frame for another function).
    #[inline(always)]
    #[allow(clippy::inline_always)] // once per changed callee
    pub(crate) fn borrow_user_code(&mut self, uf: &Rc<UserFunction>) {
        // SAFETY: a bitwise copy of the function's own code handle that is
        // never dropped (`CodeHandle` is `ManuallyDrop`, and
        // `code_borrowed` keeps the frame's drop and `set_code` from
        // releasing it): it stands for the handle the function owns. The
        // invariant of a borrowed code (`CodeHandle`): the function, which
        // owns the counted handle, outlives the borrow. `func` holds the
        // function from right below on, and `set_func`/`take_func` make
        // the code owned before `func` lets the function go.
        let borrowed = unsafe { std::ptr::read(&raw const uf.code) };
        note_borrow(&borrowed, true);
        let old = std::mem::replace(&mut self.code, CodeHandle::new(borrowed));
        if std::mem::replace(&mut self.code_borrowed, true) {
            note_borrow(&old, false);
        } else {
            drop(ManuallyDrop::into_inner(old.0));
        }
        let new = Func::User(Rc::clone(uf));
        self.ufn = Some(NonNull::from(&**uf));
        drop(self.func.replace(new));
    }

    /// Before `func` changes otherwise: a borrowed `code` becomes owned
    /// (counted), so that it does not outlive the function it was
    /// borrowed from.
    #[inline(always)]
    #[allow(clippy::inline_always)] // a test
    fn own_code(&mut self) {
        if self.code_borrowed {
            self.own_code_slow();
        }
    }

    #[cold]
    #[inline(never)]
    fn own_code_slow(&mut self) {
        let owned = Rc::clone(&self.code);
        note_borrow(&owned, false);
        // (The borrowed handle is forgotten: it was never counted.)
        self.code = CodeHandle::new(owned);
        self.code_borrowed = false;
    }
    /// The rare state, created empty when the frame has none yet.
    #[inline]
    pub fn cold_mut(&mut self) -> &mut FrameCold {
        self.cold_used = true;
        self.cold.get_or_insert_with(Box::default)
    }

    /// The variable store (the attached symbol table, or the frame's
    /// own). Marks it as looked at: what the caller does with the handle
    /// is not followed.
    #[inline]
    pub fn vars(&self) -> &Rc<RefCell<VarStore>> {
        self.vars_used.set(true);
        &self.vars_store
    }

    /// Replaces the variable store, returning the old one.
    #[inline]
    pub fn set_vars(&mut self, vars: Rc<RefCell<VarStore>>) -> Rc<RefCell<VarStore>> {
        self.vars_used.set(true);
        std::mem::replace(&mut self.vars_store, vars)
    }

    /// Whether the frame carries the rare state ([`FrameCold`]).
    #[inline]
    #[must_use]
    pub fn has_cold(&self) -> bool {
        self.cold_used
    }

    /// The rare state, when the frame has it.
    #[inline]
    fn cold_opt(&self) -> Option<&FrameCold> {
        if self.cold_used {
            self.cold.as_deref()
        } else {
            None
        }
    }

    /// The rare state to change, when the frame has it.
    #[inline]
    pub(crate) fn cold_opt_mut(&mut self) -> Option<&mut FrameCold> {
        if self.cold_used {
            self.cold.as_deref_mut()
        } else {
            None
        }
    }

    /// Extra named arguments of the call (`extra_named_params`).
    #[inline]
    #[must_use]
    pub fn named(&self) -> &[(ZStr, Value)] {
        match self.cold_opt() {
            Some(c) => &c.named,
            None => &[],
        }
    }

    /// The generator this frame belongs to.
    #[inline]
    #[must_use]
    pub fn generator(&self) -> Option<&Obj> {
        self.cold_opt()?.generator.as_ref()
    }

    /// The exception being matched by `Catch` ops.
    #[inline]
    #[must_use]
    pub fn pending_exc(&self) -> Option<&Obj> {
        self.cold_opt()?.pending_exc.as_ref()
    }

    /// The `error_reporting` masks saved by the `@` operators open in this
    /// frame, oldest first.
    #[inline]
    #[must_use]
    pub fn silence_saved(&self) -> &[i64] {
        match self.cold_opt() {
            Some(c) => &c.silence_saved,
            None => &[],
        }
    }

    /// Marks the rare state unused when it holds nothing; whether the
    /// frame has none now.
    #[cold]
    #[inline(never)]
    fn drop_empty_cold(&mut self) -> bool {
        if self.cold.as_ref().is_none_or(|c| c.is_empty()) {
            self.cold_used = false;
        }
        !self.cold_used
    }

    /// Empties what is left of the rare state (in the order the fields
    /// were released as the frame's own: named arguments, generator,
    /// caught exception, `@` masks) and marks it unused; the box stays
    /// for the slot's next call, without oversized buffers.
    #[cold]
    #[inline(never)]
    fn reset_cold(&mut self) {
        if let Some(c) = &mut self.cold {
            clear_frame_buffer(&mut c.named);
            c.generator = None;
            c.pending_exc = None;
            clear_frame_buffer(&mut c.silence_saved);
            clear_frame_buffer(&mut c.symtab_slots);
            c.symtab_slots_of = std::ptr::null();
        }
        self.cold_used = false;
    }

    /// The extra named arguments of [`Frame::clear_for_reuse`].
    #[cold]
    #[inline(never)]
    fn clear_cold_named(&mut self) {
        if let Some(c) = &mut self.cold {
            clear_frame_buffer(&mut c.named);
        }
    }

    /// Creates a pre-allocated empty frame for the pool.
    pub fn new_pooled(empty_code: Rc<Code>) -> Self {
        Frame {
            slots: FrameSlots::from_vecs(Vec::with_capacity(16), Vec::with_capacity(8)),
            iters: Vec::with_capacity(4),
            fins: Vec::with_capacity(2),
            calls: Vec::with_capacity(4),
            symtab_attached: false,
            vars_used: std::cell::Cell::new(true),
            vars_store: Rc::new(RefCell::new(VarStore {
                slots: Vec::with_capacity(8).into(),
                names: VarNames::default(),
                index: None,
                order: None,
            })),
            args: Vec::with_capacity(8),
            this: None,
            closure: None,
            statics: None,
            func: None,
            ufn: None,
            code: CodeHandle::new(empty_code),
            code_borrowed: false,
            scopes_borrowed: false,
            ip: 0,
            scope: None,
            called: None,
            ret: RetTarget::Discard,
            kind: FrameKind::Function,
            call_state: 0,
            // Allocated with the frame, as its buffers were: the first
            // `@` or named argument in the slot allocates nothing.
            cold: Some(Box::new(FrameCold {
                named: Vec::with_capacity(4),
                silence_saved: Vec::with_capacity(2),
                ..FrameCold::default()
            })),
            cold_used: false,
            builtin_name: None,
            magic_name: None,
            observed: false,
            observer_hidden: false,
        }
    }

    /// Releases everything the frame holds, in the order a dropped `Frame`
    /// releases it (see the type's documentation: php-src's
    /// `zend_leave_helper` order), and leaves it ready for the pool:
    /// ordinary buffers keep their capacity, oversized ones are released,
    /// and a variable store shared with another frame is left to that
    /// frame and replaced.
    pub fn clear_for_pool(&mut self, empty_code: &Rc<Code>) {
        self.leave_symtab();
        self.slots.clear_tmps_buffer();
        clear_frame_buffer(&mut self.iters);
        clear_frame_buffer(&mut self.fins);
        clear_frame_buffer(&mut self.calls);
        self.slots.clear_cvs_buffer();
        self.symtab_attached = false;
        if let Some(rc_mut) = Rc::get_mut(&mut self.vars_store) {
            let vs = rc_mut.get_mut();
            clear_frame_buffer(vs.slots.buffer_mut());
            vs.names.clear();
            vs.index = None;
        } else {
            drop(self.set_vars(Rc::new(RefCell::new(VarStore::default()))));
        }
        self.clear_cold_named();
        clear_frame_buffer(&mut self.args);
        self.this = None;
        self.closure = None;
        if let Some(c) = &mut self.cold {
            c.generator = None;
            c.pending_exc = None;
        }
        self.statics = None;
        drop(self.take_func());
        self.set_code(empty_code.clone());
        self.ip = 0;
        self.clear_scopes();
        self.ret = RetTarget::Discard;
        self.cold = None;
        self.cold_used = false;
        self.builtin_name = None;
        self.magic_name = None;
        self.observed = false;
        self.observer_hidden = false;
        self.call_state &= CS_PLAIN;
    }

    /// Clears a frame for pool reuse while retaining its compiled code and buffer sizes.
    ///
    /// Every PHP object, closure, generator, value in CVs and temporaries is dropped
    /// so no observable state or handles survive, but the allocated vectors (`tmps`, `cvs`,
    /// `iters`, `fins`) retain their capacity and element counts so that calling the same
    /// function requires zero reallocation.
    ///
    /// The values are released in the same order as before; only fields
    /// that hold something are written ([`clear_opt`], [`release_slot`]),
    /// which keeps the `drop_in_place` calls of empty fields off the
    /// return path.
    ///
    /// The variable store is reached once (one `Rc::get_mut`): what its
    /// shared names are is noted here for `clear_rest_for_reuse`, which
    /// only goes back to the store when they must change. Nothing reads or
    /// writes the store in between: the handles released there queue
    /// their destructors (no user code runs), and the frame's code is
    /// replaced only after its names are dealt with.
    #[inline]
    pub fn clear_for_reuse(&mut self, empty_code: &Rc<Code>) {
        self.clear_slots_for_reuse();
        let shared = if let Some(rc_mut) = Rc::get_mut(&mut self.vars_store) {
            let vs = rc_mut.get_mut();
            clear_frame_buffer(vs.slots.buffer_mut());
            // The shared names are dropped in `clear_rest_for_reuse`, with
            // the function handles (`keeps_function`): they are the code's.
            clear_frame_buffer(&mut vs.names.owned);
            clear_opt(&mut vs.index);
            match &vs.names.shared {
                None => SharedNames::None,
                Some(c) if Rc::ptr_eq(c, &self.code) => SharedNames::Code,
                Some(_) => SharedNames::Other,
            }
        } else {
            drop(self.set_vars(Rc::new(RefCell::new(VarStore::default()))));
            SharedNames::None
        };
        self.clear_rest_for_reuse(empty_code, shared);
    }

    /// [`Frame::clear_for_reuse`] of a frame a prepared call readied and
    /// never entered (`exec::tape::calls::materialize`, the call turned
    /// back into a pending one, which took the arguments sent into its
    /// compiled variables and the `$this`, scopes and closure readied
    /// with it): such a frame holds nothing, and when it still holds the
    /// function as a released frame keeps it (`keeps_function`), it is in
    /// exactly the state [`Frame::release_returning`] leaves, so it is marked
    /// so ([`Frame::released_direct`]) and the next call of that function
    /// in this slot readies nothing. The fields readying and sending could
    /// have set are tested; anything else (a frame that was entered, a
    /// function not kept) takes the full release. The full release of
    /// such an empty frame walked every slot and field again (~100
    /// instructions for each call whose argument started another call:
    /// `f(g($x))`).
    #[inline]
    pub(crate) fn release_unentered(&mut self, empty_code: &Rc<Code>) {
        if self.kind == FrameKind::Function
            && self.call_state & CS_DIRECT == 0
            && self.ip == 0
            && !self.symtab_attached
            && self.this.is_none()
            && self.closure.is_none()
            && self.scope.is_none()
            && self.called.is_none()
            && self.args.is_empty()
            && self.named().is_empty()
            && self.calls.is_empty()
            && self.silence_saved().is_empty()
            && matches!(self.ret, RetTarget::Discard)
            && self.call_state & CS_CTOR == 0
            && self.keeps_function()
        {
            debug_assert!(self.slots_released());
            debug_assert!(self.ufunc().is_some_and(|uf| self.is_released_for(uf)));
            self.call_state |= CS_RELEASED;
            return;
        }
        self.clear_for_reuse(empty_code);
    }

    /// [`Frame::clear_for_reuse`] of a builtin frame (the one
    /// [`FrameStack::push_builtin`] readied), whose variable store is
    /// either its own (kept from a pooled user frame, and emptied here) or
    /// the shared `empty_vars`, which is kept as it is: a frame left
    /// sharing it gets its own store from the next user call made in it
    /// ([`Frame::reinit_same_call`], [`Frame::reinit_for_call`]).
    #[inline]
    pub(crate) fn clear_builtin_for_reuse(
        &mut self,
        empty_code: &Rc<Code>,
        empty_vars: &Rc<RefCell<VarStore>>,
    ) {
        // Empty unless the handler used them: nothing to loop over.
        self.clear_slots_for_reuse();
        if let Some(rc_mut) = Rc::get_mut(&mut self.vars_store) {
            let vs = rc_mut.get_mut();
            clear_frame_buffer(vs.slots.buffer_mut());
            vs.names.clear();
            clear_opt(&mut vs.index);
        } else if !Rc::ptr_eq(&self.vars_store, empty_vars) {
            drop(self.set_vars(empty_vars.clone()));
        }
        self.clear_rest_for_reuse(empty_code, SharedNames::Unknown);
    }

    /// Readies a pooled frame (released by [`Frame::clear_for_reuse`] or
    /// [`Frame::clear_builtin_for_reuse`]) for a builtin call: the empty op
    /// array and no compiled variables, temporaries, iterators or finally
    /// slots (their buffers keep their capacity; the released slots own
    /// nothing). The variable store is kept: it is empty, either the
    /// frame's own or the shared `empty_vars`.
    ///
    /// Always inline: with the tape's builtin call as a second caller it
    /// came out of line, which cost every generic builtin call ~13
    /// instructions.
    #[inline(always)]
    #[allow(clippy::inline_always)]
    pub(crate) fn reinit_for_builtin(&mut self, empty_code: &Rc<Code>) {
        debug_assert!(self.slots_released());
        self.call_state &= !CS_RELEASED;
        self.kind = FrameKind::Builtin;
        debug_assert!(self.slots_released());
        // The slots of the user function called in this frame before are
        // released (they own nothing) and are cut as
        // [`Frame::reinit_for_call`] cuts them: `clear` ran the drop glue
        // of every temporary, out of line (490,000 times a request of a
        // framework application, where builtin and user calls alternate
        // at every depth).
        self.slots.cut_tmps();
        cut_released(&mut self.iters);
        cut_released(&mut self.fins);
        self.slots.cut_cvs();
        // Kept by `keeps_function` for a user function (`ufunc` is
        // derived from it).
        if self.func.is_some() {
            drop(self.take_func());
        }
        if !Rc::ptr_eq(&self.code, empty_code) {
            self.set_code(empty_code.clone());
        }
    }

    /// Readies a pooled frame (released) for the code of an included file
    /// or `eval()` sharing the variable store `vars`, as
    /// [`Frame::with_vars`] builds one: the slots fitted to the code, each
    /// compiled variable bound to its entry of the store (added when
    /// missing) and the entries recorded, the table attached. The buffers
    /// of the released frame are kept: dropping it and building a new one
    /// cost ~1,300 instructions an include. `false`, nothing changed, for a
    /// frame holding anything a release would have cleared, or another
    /// kind of frame.
    pub(crate) fn reinit_with_vars(
        &mut self,
        code: &Rc<Code>,
        kind: FrameKind,
        vars: &Rc<RefCell<VarStore>>,
    ) -> bool {
        if !matches!(kind, FrameKind::Include | FrameKind::Eval)
            || self.symtab_attached
            || self.this.is_some()
            || self.closure.is_some()
            || self.scope.is_some()
            || self.called.is_some()
            || self.statics.is_some()
            || !self.calls.is_empty()
            || !self.args.is_empty()
            || self.builtin_name.is_some()
            || self.magic_name.is_some()
            || self.cold.as_ref().is_some_and(|c| !c.is_empty())
        {
            return false;
        }
        debug_assert!(self.slots_released());
        let ncv = code.cv_names.len();
        self.slots.fit_tmps(code.num_tmps as usize);
        fit_released(&mut self.iters, code.num_iters as usize, || None);
        fit_released(&mut self.fins, code.num_finally as usize, || FinState::None);
        self.slots.fit_cvs(ncv);
        let mut symtab_slots = self
            .cold
            .as_mut()
            .map(|c| std::mem::take(&mut c.symtab_slots))
            .unwrap_or_default();
        symtab_slots.clear();
        {
            let mut st = vars.borrow_mut();
            let cvs = self.slots.cvs_mut();
            for (i, name) in code.cv_names.iter().enumerate() {
                let slot = st.find_or_add(name.as_bytes());
                record_slot(&mut symtab_slots, i, slot, ncv);
                let val = st.slots.get(slot as usize).cloned().flatten();
                if let Some(cv) = cvs.get_mut(i) {
                    *cv.as_mut() = val;
                }
            }
        }
        let of = Rc::as_ptr(vars);
        match &mut self.cold {
            Some(c) => {
                c.symtab_slots = symtab_slots;
                c.symtab_slots_of = of;
            }
            None => {
                self.cold = Some(Box::new(FrameCold {
                    symtab_slots,
                    symtab_slots_of: of,
                    ..FrameCold::default()
                }));
            }
        }
        self.cold_used = true;
        if self.func.is_some() {
            drop(self.take_func());
        }
        if !Rc::ptr_eq(&self.code, code) {
            self.set_code(code.clone());
        }
        if !Rc::ptr_eq(&self.vars_store, vars) {
            drop(self.set_vars(vars.clone()));
        }
        self.vars_used.set(true);
        self.symtab_attached = true;
        // (No scope or class is held: the caller sets counted ones.)
        self.scopes_borrowed = false;
        self.kind = kind;
        self.ip = 0;
        self.ret = RetTarget::Discard;
        self.observed = false;
        self.observer_hidden = false;
        self.call_state = 0;
        self.claim_symtab();
        true
    }

    /// The frame [`FrameStack::push_builtin`] appends when no pooled frame
    /// is left: the frame `Frame::with_vars` makes for the empty op array,
    /// built without allocating.
    fn empty_builtin(empty_code: &Rc<Code>, empty_vars: &Rc<RefCell<VarStore>>) -> Self {
        Frame {
            slots: FrameSlots::default(),
            iters: Vec::new(),
            fins: Vec::new(),
            calls: Vec::new(),
            symtab_attached: false,
            vars_used: std::cell::Cell::new(true),
            vars_store: empty_vars.clone(),
            args: Vec::new(),
            this: None,
            closure: None,
            statics: None,
            func: None,
            ufn: None,
            code: CodeHandle::new(empty_code.clone()),
            code_borrowed: false,
            scopes_borrowed: false,
            ip: 0,
            scope: None,
            called: None,
            ret: RetTarget::Discard,
            kind: FrameKind::Builtin,
            call_state: 0,
            cold: None,
            cold_used: false,
            builtin_name: None,
            magic_name: None,
            observed: false,
            observer_hidden: false,
        }
    }

    /// Gives back the buffers a live builtin frame kept from the pooled
    /// frame it was readied in, and makes it share `empty_vars` again
    /// ([`FrameStack::drop_pool`]).
    fn shrink_builtin(&mut self, empty_vars: &Rc<RefCell<VarStore>>) {
        fn shrink<T>(v: &mut Vec<T>) {
            if v.is_empty() && v.capacity() > 0 {
                *v = Vec::new();
            }
        }
        // A pooled frame keeps its cleared slots at their length for the
        // next call of the same function; a builtin frame uses none, and
        // the call paths resize them when the lengths do not match.
        self.slots.shrink_released_tmps();
        shrink(&mut self.iters);
        shrink(&mut self.fins);
        shrink(&mut self.calls);
        self.slots.shrink_released_cvs();
        if self.drop_empty_cold() {
            self.cold = None;
        }
        // The passed-argument buffer an earlier user call left behind.
        if self.args.iter().all(Option::is_none) {
            self.args = Vec::new();
        }
        // Only a store of its own that holds nothing (one kept from a
        // pooled frame, its slots cleared) is given back.
        let own_and_empty = Rc::get_mut(&mut self.vars_store)
            .is_some_and(|rc_mut| rc_mut.get_mut().slots.iter().all(Option::is_none));
        if own_and_empty {
            drop(self.set_vars(empty_vars.clone()));
        }
    }

    /// The compiled variables, temporaries, iterators, finally states and
    /// pending calls of [`Frame::clear_for_reuse`].
    #[inline(always)]
    #[allow(clippy::inline_always)] // part of every return
    fn clear_slots_for_reuse(&mut self) {
        self.leave_symtab();
        for t in self.slots.tmps_mut() {
            release_slot(std::mem::take(t));
        }
        // Foreach iterators, finally states and pending calls: absent from
        // most functions (`num_iters`/`num_finally` are zero) and empty
        // after a return.
        if !(self.iters.is_empty() && self.fins.is_empty() && self.calls.is_empty())
            || self.calls.capacity() > 256
        {
            self.clear_loop_state();
        }
        for slot in self.slots.cvs_mut() {
            if let Some(old) = slot.as_mut().take() {
                release_cv(old);
            }
        }
        self.symtab_attached = false;
    }

    /// The fields after the variable store of [`Frame::clear_for_reuse`].
    /// `shared` is what the store's shared names are, when the caller
    /// looked ([`SharedNames`]).
    #[inline(always)]
    #[allow(clippy::inline_always)] // part of every return
    fn clear_rest_for_reuse(&mut self, empty_code: &Rc<Code>, shared: SharedNames) {
        if self.cold_used {
            self.clear_cold_named();
        }
        clear_arg_buffer(&mut self.args);
        clear_opt(&mut self.this);
        clear_opt(&mut self.closure);
        // Generator, caught exception and static variables: one test for
        // the three fields a plain call leaves empty.
        if self.cold_used || self.statics.is_some() {
            self.clear_rare_handles();
        }
        if self.keeps_function() {
            // The variable store's names stay shared with the kept code,
            // which the next call of the same function shares again
            // (`VarNames::share`); a different code replaces them
            // (`reinit_same_call`, `reinit_for_call`). Known to be none or
            // the code's already (the common case): the store is left alone.
            if !matches!(shared, SharedNames::None | SharedNames::Code) {
                if let Some(rc_mut) = Rc::get_mut(&mut self.vars_store) {
                    let names = &mut rc_mut.get_mut().names;
                    if names
                        .shared
                        .as_ref()
                        .is_some_and(|c| !Rc::ptr_eq(c, &self.code))
                    {
                        names.shared = None;
                    }
                }
            }
        } else {
            if shared != SharedNames::None {
                if let Some(rc_mut) = Rc::get_mut(&mut self.vars_store) {
                    clear_opt(&mut rc_mut.get_mut().names.shared);
                }
            }
            if self.func.is_some() {
                drop(self.take_func());
            }
            if !Rc::ptr_eq(&self.code, empty_code) {
                self.set_code(empty_code.clone());
            }
        }
        self.ip = 0;
        self.clear_scopes();
        self.ret = RetTarget::Discard;
        // `@` masks, builtin and `__call` names: one test for the three.
        if self.cold_used || self.builtin_name.is_some() || self.magic_name.is_some() {
            self.clear_rare_names();
        }
        self.observed = false;
        self.observer_hidden = false;
        self.call_state = 0;
    }

    /// Whether a [`Frame::plain`] frame still is as its call left it but
    /// for its slots: no symbol table attached or looked at, no rare
    /// state, no pending call. (What [`Frame::direct_releasable`] tests,
    /// less what the mark already says: the frame is a direct one of a
    /// function that is kept and has no static variables.)
    #[inline(always)]
    #[allow(clippy::inline_always)] // part of every planned return
    pub(crate) fn plain_releasable(&self) -> bool {
        (self.call_state & CS_PLAIN != 0)
            && !self.symtab_attached
            && !self.cold_used
            && self.calls.is_empty()
            && !self.vars_used.get()
            // A closure's function is kept in the pooled frame only when
            // something else holds it too (`keeps_function`, as the direct
            // release requires): a named function's table always does.
            && (self.closure.is_none() || self.keeps_function())
    }

    /// The release of a [`Frame::plain_releasable`] frame at its return:
    /// the temporaries and the compiled variables (with their possible
    /// roots, in variable order), then a method's `$this` (its possible
    /// root first) and scopes, as [`Frame::release_returning`] releases
    /// them, then the call's fields. A plan's frame has no closure and no
    /// argument buffer to release.
    #[inline(always)]
    #[allow(clippy::inline_always)] // part of every planned return
    pub(crate) fn release_plain(&mut self, caller_this: Option<&Obj>) {
        self.release_direct_tmps();
        for slot in self.slots.cvs_mut() {
            release_cv_in_place(slot.as_mut());
        }
        // A variadic call's extra arguments, after the compiled variables
        // (`zend_leave_helper`'s `zend_vm_stack_free_extra_args_ex`).
        if !self.args.is_empty() {
            self.release_extra_args();
        }
        // The call's own handle: `$this`, or a closure's object (its
        // possible root first), as `release_direct_rest` releases them.
        if self.this.is_some() || self.closure.is_some() {
            crate::gc::call_handle_released(self, caller_this);
            release_obj_field(&mut self.this);
            release_obj_field(&mut self.closure);
        }
        self.clear_scopes();
        self.ip = 0;
        self.ret = RetTarget::Discard;
        self.call_state = CS_RELEASED;
    }

    /// The extra arguments of a variadic call ([`Frame::release_plain`]),
    /// released in order as the compiled variables are.
    #[cold]
    #[inline(never)]
    fn release_extra_args(&mut self) {
        for arg in &mut self.args {
            release_cv_in_place(arg);
        }
        self.args.clear();
    }

    /// [`Frame::clear_for_reuse`] of a frame the tape's call protocol made
    /// current ([`Frame::direct`]): every other field is as that release
    /// leaves it, and the function's code can only have changed a few of
    /// them since, which are tested; then the slots and the passed
    /// arguments are released (`zend_leave_helper`'s one test of
    /// `call_info`, then its loop over the compiled variables). `false`,
    /// having released nothing, for any other frame, or when the code left
    /// more behind (a symbol table attached or used, a caught exception
    /// held, an `@` still open, a pending call, a function nothing else
    /// holds): the full `clear_for_reuse` then runs.
    ///
    /// For the tests of the released mark: a return goes through
    /// [`Frame::release_returning`], which also records the possible roots.
    #[cfg(test)]
    pub(crate) fn release_direct(&mut self) -> bool {
        if !self.direct_releasable() {
            return false;
        }
        // In `clear_for_reuse`'s order: the temporaries, the compiled
        // variables, the passed arguments.
        self.release_direct_tmps();
        for slot in self.slots.cvs_mut() {
            if let Some(old) = slot.as_mut().take() {
                release_cv(old);
            }
        }
        self.release_direct_args();
        self.release_direct_rest();
        true
    }

    /// The tests of [`Frame::release_returning`]: whether the frame is a
    /// directly entered one whose code left nothing behind but its slots,
    /// passed arguments and call handles. Changes nothing.
    #[inline(always)]
    #[allow(clippy::inline_always)] // part of every direct return
    fn direct_releasable(&mut self) -> bool {
        if self.call_state & CS_DIRECT == 0
            || self.symtab_attached
            || (self.cold_used && !self.drop_empty_cold())
            || !self.calls.is_empty()
            || !self.keeps_function()
        {
            return false;
        }
        // The variable store: untouched since the frame was readied
        // (`vars_used`), it is as a release leaves it.
        if !self.vars_used.get() {
            debug_assert!(self.vars_store_is_clean());
            return true;
        }
        if !self.vars_store_is_clean() {
            return false;
        }
        // Left as a readying for another function wants it, so that one
        // tests nothing there (`ready_released_for`): no slots (they ran
        // parallel to the names of this code) and no shared names.
        if let Some(rc_mut) = Rc::get_mut(&mut self.vars_store) {
            let vs = rc_mut.get_mut();
            forget_released(vs.slots.buffer_mut(), 0);
            clear_opt(&mut vs.names.shared);
        }
        self.vars_used.set(false);
        true
    }

    /// Whether the variable store is this frame's alone and holds no
    /// value, no names of its own and no name index: what `vars_used`
    /// unset stands for.
    #[inline]
    fn vars_store_is_clean(&mut self) -> bool {
        let Some(rc_mut) = Rc::get_mut(&mut self.vars_store) else {
            return false;
        };
        let vs = rc_mut.get_mut();
        vs.names.owned.is_empty()
            && vs.index.is_none()
            && vs.order.is_none()
            && !vs.slots.iter().any(Option::is_some)
    }

    /// [`Frame::release_returning`]'s release of the temporaries.
    ///
    /// The tag is tested where the value is, as for the compiled
    /// variables ([`release_cv_in_place`]): most temporaries of a
    /// returning frame are `null` already (the op that read one took it),
    /// which costs the test alone, a scalar costs the store of `null`,
    /// and only a counted value is moved out and dropped. Taking every
    /// slot first moved each value to the stack and stored `null` before
    /// its tag was looked at (~11 instructions a temporary, a third of a
    /// return's instructions in a framework application's request).
    ///
    /// Four at a time: nearly nine in ten of a returning frame's
    /// temporaries are `null`, the rest scalars a test left behind, and a
    /// counted one is the exception (a `return` inside a `switch` or a
    /// `foreach`). Four tags are tested together and, when none is
    /// counted, `null` is stored in all four; one by one each temporary
    /// cost ten instructions of the loop.
    #[inline(always)]
    #[allow(clippy::inline_always)] // part of every direct return
    fn release_direct_tmps(&mut self) {
        let (fours, rest) = self.slots.tmps_mut().as_chunks_mut::<4>();
        for four in fours {
            if four.iter().fold(false, |any, t| any | is_counted(t)) {
                for t in four {
                    release_tmp_in_place(t);
                }
            } else {
                for t in four {
                    // A scalar owns nothing: overwritten, not dropped.
                    std::mem::forget(std::mem::replace(t, Value::Null));
                }
            }
        }
        for t in rest {
            release_tmp_in_place(t);
        }
    }

    /// [`Frame::release_returning`]'s release of the passed arguments.
    ///
    /// A direct frame's passed arguments are in its compiled variables
    /// and the buffer is empty (`calls::enter` keeps the count in
    /// `direct_argc`), except for a variadic call's extra arguments
    /// (`calls::variadic_extras`): it is emptied here, as
    /// `clear_arg_buffer` would, without the call (the drop of any value
    /// it held runs as there). Tested first: `clear` of the empty buffer
    /// still called the out-of-line slice drop glue (~12 instructions a
    /// return).
    #[inline(always)]
    #[allow(clippy::inline_always)] // part of every direct return
    fn release_direct_args(&mut self) {
        if self.args.capacity() > 256 {
            self.args = Vec::new();
        } else if !self.args.is_empty() {
            self.args.clear();
        }
    }

    /// The rest of [`Frame::release_returning`] once the slots and the passed
    /// arguments are released: a method's `$this` and scopes, a closure,
    /// in `clear_rest_for_reuse`'s order, and the call's fields.
    #[inline(always)]
    #[allow(clippy::inline_always)] // part of every direct return
    fn release_direct_rest(&mut self) {
        release_obj_field(&mut self.this);
        release_obj_field(&mut self.closure);
        self.ip = 0;
        self.clear_scopes();
        self.ret = RetTarget::Discard;
        // Every field is in its released state now, and the function's
        // handles and slot sizes are kept: the next call of the same
        // function in this slot readies nothing (`calls::ready_frame`).
        self.call_state = CS_RELEASED;
    }

    /// `zend_leave_helper` of a returning user frame in one step: what
    /// [`crate::gc::frame_released`] records, then the release
    /// ([`Frame::release_returning`], else [`Frame::clear_for_reuse`]).
    /// `caller_this` is the calling frame's `$this`.
    ///
    /// A directly entered frame ([`Frame::direct_releasable`]) is released
    /// in one pass over its compiled variables, as
    /// `i_free_compiled_variables` releases them: a scalar is a tag test
    /// and a store, a string an inline count decrement, and an array, an
    /// object or a reference calls out once ([`release_rooted_cv`]: its
    /// possible root, then its release), in variable order; then the
    /// passed arguments, then the call's own handle (`$this`, a closure:
    /// [`crate::gc::call_handle_released`], then its release), as
    /// `zend_leave_helper` releases them after the variables. The roots
    /// are buffered in php-src's order: variable order, then the call's
    /// handle (a shared reference's root, which its release buffers, came
    /// after the call's handle when every other root was buffered by a
    /// walk before the release). That walk was a second pass over the
    /// variables (~8 instructions a variable), and the
    /// release moved each value to the stack and dispatched on its tag
    /// again (~15). Destructors are queued by the release (no user code
    /// runs in it), so nothing can observe the roots of the later
    /// variables not being buffered yet.
    ///
    /// Any other frame takes the two steps: the roots of every variable
    /// and of the call's handle (and of an attached symbol table's
    /// values), then the release.
    #[inline(always)]
    #[allow(clippy::inline_always)] // part of every return
    pub(crate) fn release_returning(&mut self, caller_this: Option<&Obj>, empty_code: &Rc<Code>) {
        self.leave_symtab();
        if self.direct_releasable() {
            self.release_direct_tmps();
            for slot in self.slots.cvs_mut() {
                release_cv_in_place(slot.as_mut());
            }
            self.release_direct_args();
            crate::gc::call_handle_released(self, caller_this);
            self.release_direct_rest();
            return;
        }
        if self.symtab_attached {
            crate::gc::frame_released(self, caller_this);
        } else {
            crate::gc::cvs_released(self.slots.cvs());
            crate::gc::call_handle_released(self, caller_this);
        }
        self.clear_for_reuse(empty_code);
    }

    /// Whether the frame's variable store is its own and holds nothing:
    /// the store the last user call made in this pooled frame left (a
    /// released frame keeps its store for the next one,
    /// [`Frame::clear_for_reuse`]). A builtin's frame does not use it, and
    /// there is nothing in it to release.
    #[inline(always)]
    #[allow(clippy::inline_always)] // part of `release_native`
    fn holds_empty_store(&mut self) -> bool {
        Rc::get_mut(&mut self.vars_store).is_some_and(|rc| {
            let vs = rc.get_mut();
            vs.slots.is_empty()
                && vs.names.shared.is_none()
                && vs.names.owned.is_empty()
                && vs.index.is_none()
                && vs.order.is_none()
        })
    }

    /// [`Frame::clear_builtin_for_reuse`] of the builtin frame the tape's
    /// internal call made current (`exec/tape/calls.rs`, `call_native`):
    /// that call set only its function, name and passed arguments, which
    /// are released (`zend_vm_stack_free_args`); every other field is still
    /// in the released state [`Frame::reinit_for_builtin`] left, which is
    /// tested. `false`, having released nothing, when the handler left
    /// more behind (a pending call, a symbol table, an `@`, named
    /// arguments, a variable store that holds something): the full release
    /// then runs.
    ///
    /// The store is the shared empty one in a frame only builtins used,
    /// and the frame's own in one a user function was called in before
    /// ([`Frame::holds_empty_store`]): in an application nearly every
    /// frame is of the second kind, and refusing those sent every builtin
    /// call of a request through the full release (62,700 of 64,400).
    ///
    /// Always inline (its two callers, the tape's call and
    /// `Vm::call_builtin_pooled`, run it once a call): out of line its
    /// call, register saves and restores cost ~17 instructions a call.
    #[inline(always)]
    #[allow(clippy::inline_always)]
    pub(crate) fn release_native(&mut self, empty_vars: &Rc<RefCell<VarStore>>) -> bool {
        if self.kind != FrameKind::Builtin
            || self.symtab_attached
            || !self.calls.is_empty()
            || self.cold_used
            || self.magic_name.is_some()
            || self.this.is_some()
            || self.closure.is_some()
            || self.scope.is_some()
            || self.called.is_some()
            || self.statics.is_some()
            || !self.slots.tmps().is_empty()
            || !self.slots.cvs().is_empty()
            // The VM's shared empty store, or the frame's own that
            // nothing reached (`vars_used`) or that is found empty: the
            // one a user function's call left at this depth, which the
            // next one takes again (releasing it here, through the full
            // release, cost this call ~260 instructions and the next
            // user call a new store).
            || !(Rc::ptr_eq(&self.vars_store, empty_vars)
                || !self.vars_used.get()
                || self.holds_empty_store())
        {
            return false;
        }
        clear_native_args(&mut self.args);
        // The builtin's handle released in line (the function table holds
        // the function too), where `Option<Func>`'s drop glue is an
        // out-of-line call dispatching on the kind again.
        match self.take_func() {
            Some(Func::Builtin(b)) => drop(b),
            None => {}
            other => drop(other),
        }
        release_name_field(&mut self.builtin_name);
        self.ip = 0;
        self.ret = RetTarget::Discard;
        self.observed = false;
        self.observer_hidden = false;
        self.call_state &= CS_PLAIN;
        true
    }

    /// [`Frame::release_native`] of a builtin frame made by the generic
    /// call (`Vm::call_builtin_impl`): an internal method called from
    /// native code (`FilterIterator::valid()` for a `foreach`, ...) also
    /// holds `$this`, its scope and called class, released here as
    /// [`Frame::clear_builtin_for_reuse`] releases them (`$this` first).
    /// The caller has taken the passed arguments out (`Vm::pop_frames_to`
    /// releases them after the frame). `false`, having released nothing,
    /// for a frame the handler left more in: the full release then runs.
    /// (The full release cost each such call ~180 instructions.)
    #[inline]
    pub(crate) fn release_native_call(&mut self, empty_vars: &Rc<RefCell<VarStore>>) -> bool {
        if self.kind != FrameKind::Builtin
            || self.symtab_attached
            || !self.calls.is_empty()
            || self.cold_used
            || self.magic_name.is_some()
            || self.closure.is_some()
            || self.statics.is_some()
            || !self.slots.tmps().is_empty()
            || !self.slots.cvs().is_empty()
            || !self.args.is_empty()
            || !(Rc::ptr_eq(&self.vars_store, empty_vars)
                || !self.vars_used.get()
                || self.holds_empty_store())
        {
            return false;
        }
        release_obj_field(&mut self.this);
        match self.take_func() {
            Some(Func::Builtin(b)) => drop(b),
            None => {}
            other => drop(other),
        }
        clear_opt(&mut self.builtin_name);
        self.ip = 0;
        self.clear_scopes();
        self.ret = RetTarget::Discard;
        self.observed = false;
        self.observer_hidden = false;
        self.call_state = 0;
        true
    }

    /// The foreach iterators, finally states and pending calls of
    /// [`Frame::clear_for_reuse`], in that order.
    #[cold]
    #[inline(never)]
    fn clear_loop_state(&mut self) {
        for it in &mut self.iters {
            clear_opt(it);
        }
        for fin in &mut self.fins {
            if !matches!(fin, FinState::None) {
                *fin = FinState::None;
            }
        }
        clear_frame_buffer(&mut self.calls);
    }

    /// The generator, caught exception and static variables of
    /// [`Frame::clear_for_reuse`], in that order.
    #[cold]
    #[inline(never)]
    fn clear_rare_handles(&mut self) {
        if let Some(c) = &mut self.cold {
            clear_opt(&mut c.generator);
            clear_opt(&mut c.pending_exc);
        }
        clear_opt(&mut self.statics);
    }

    /// The `@` masks, builtin name and `__call` name of
    /// [`Frame::clear_for_reuse`], in that order.
    #[cold]
    #[inline(never)]
    fn clear_rare_names(&mut self) {
        // (The `@` masks and the symbol-table map: what is left of it.)
        if self.cold_used {
            self.reset_cold();
        }
        clear_opt(&mut self.builtin_name);
        clear_opt(&mut self.magic_name);
    }

    /// The function (`None` for top-level code). Written through
    /// [`Frame::set_func`] and [`Frame::take_func`].
    #[inline(always)]
    #[allow(clippy::inline_always)] // a field read
    #[must_use]
    pub fn func_ref(&self) -> &Option<Func> {
        &self.func
    }

    /// The op array the frame runs (owned, or borrowed from its function:
    /// [`CodeHandle`]). Written through [`Frame::set_code`].
    #[inline(always)]
    #[allow(clippy::inline_always)] // a field read
    #[must_use]
    pub fn code(&self) -> &Rc<Code> {
        &self.code
    }

    /// The slots and the code at once (an op's operands are read from the
    /// code while it writes a slot).
    #[inline(always)]
    #[allow(clippy::inline_always)] // two field accesses
    pub fn slots_code_mut(&mut self) -> (&mut FrameSlots, &Rc<Code>) {
        (&mut self.slots, &self.code)
    }

    /// The frame's code handle, writable (see `perf/REDESIGN-FRAMES.md`,
    /// header view).
    #[inline(always)]
    #[allow(clippy::inline_always)] // a field access
    pub fn code_mut(&mut self) -> &mut CodeHandle {
        &mut self.code
    }

    /// The user function of a user frame: the one `func` holds (stage
    /// 3.1, `perf/REDESIGN-FRAMES.md`: one counted handle, not two).
    #[inline(always)]
    #[allow(clippy::inline_always)] // a tag test and a load
    #[must_use]
    pub fn ufunc(&self) -> Option<&Rc<UserFunction>> {
        user_fn(self.func.as_ref())
    }

    /// Sets the function, returning the one it replaces.
    #[inline(always)]
    #[allow(clippy::inline_always)] // two stores
    pub fn set_func(&mut self, f: Option<Func>) -> Option<Func> {
        self.own_code();
        self.ufn = user_fn(f.as_ref()).map(|u| NonNull::from(&**u));
        std::mem::replace(&mut self.func, f)
    }

    /// Takes the function out.
    #[inline(always)]
    #[allow(clippy::inline_always)] // two stores
    pub fn take_func(&mut self) -> Option<Func> {
        self.own_code();
        self.ufn = None;
        self.func.take()
    }

    /// The address of the user function (0 when the frame has none): the
    /// planned call's test of the function a released frame holds.
    #[inline(always)]
    #[allow(clippy::inline_always)] // a load
    #[must_use]
    pub(crate) fn ufn_addr(&self) -> usize {
        debug_assert_eq!(
            self.ufn.map_or(0, |p| p.as_ptr() as usize),
            self.ufunc().map_or(0, |u| Rc::as_ptr(u) as usize)
        );
        self.ufn.map_or(0, |p| p.as_ptr() as usize)
    }

    /// The number of arguments passed to the call (`ZEND_CALL_NUM_ARGS`):
    /// the argument buffer's length, or the count a directly entered frame
    /// keeps instead (`direct_argc` in the call state).
    #[inline]
    pub(crate) fn num_args(&self) -> usize {
        self.args
            .len()
            .max((self.call_state >> CS_ARGC_SHIFT) as usize)
    }

    /// Whether the frame is in the state [`Frame::release_returning`] leaves
    /// for a later call of `uf` ([`Frame::released_direct`]): what
    /// `calls::ready_frame` would otherwise set up for that call
    /// (`reinit_same_call` of its code, the function handles) is already
    /// so. For the debug assertion of that path.
    pub(crate) fn is_released_for(&self, uf: &Rc<UserFunction>) -> bool {
        let code = &uf.code;
        let store_empty = self.vars_store.try_borrow().is_ok_and(|vs| {
            vs.slots.iter().all(Option::is_none) && vs.index.is_none() && vs.names.owned.is_empty()
        });
        self.kind == FrameKind::Function
            && self.ip == 0
            && self.call_state & CS_DIRECT == 0
            && self.call_state >> CS_ARGC_SHIFT == 0
            && !self.symtab_attached
            && self.calls.is_empty()
            && !self.cold_used
            && self.args.is_empty()
            && self.this.is_none()
            && self.closure.is_none()
            && self.scope.is_none()
            && self.called.is_none()
            && self.statics.is_none()
            && self.call_state & CS_CTOR == 0
            && matches!(self.ret, RetTarget::Discard)
            && Rc::ptr_eq(&self.code, code)
            && self.ufunc().is_some_and(|f| Rc::ptr_eq(f, uf))
            && matches!(&self.func, Some(Func::User(f)) if Rc::ptr_eq(f, uf))
            && self.slots.cvs().len() == code.cv_names.len()
            && self.slots.cvs().iter().all(CvSlot::is_none)
            && self.slots.tmps().len() == code.num_tmps as usize
            && self.iters.len() == code.num_iters as usize
            && self.fins.len() == code.num_finally as usize
            && store_empty
    }

    /// Whether a frame being recycled keeps its function handles (`func`,
    /// `ufunc` and `code`), so that the next call of the same function in
    /// this slot (a loop calling it) does not replace them: when they are
    /// one user function and its code, the function has no static
    /// variables (`statics` stays empty: the pool holds no PHP value
    /// through it) and something besides this frame holds the function
    /// (dropping the frame's handles would free nothing). The handles are
    /// overwritten by the next call made in the slot.
    ///
    /// Inline: out of line it cost every direct return a call (16
    /// instructions and the call's own).
    #[inline(always)]
    #[allow(clippy::inline_always)]
    fn keeps_function(&self) -> bool {
        match &self.func {
            // (The frame's own handle is one count: another holds it.)
            Some(Func::User(u)) => {
                Rc::ptr_eq(&u.code, &self.code)
                    // (A named function's or a method's static variables
                    // live with the function, which its table holds: the
                    // pool keeps none alive. A closure's are in `statics`.)
                    && (u.code.num_statics == 0
                        || (u.flags & crate::func::flags::CLOSURE == 0 && self.statics.is_none()))
                    && Rc::strong_count(u) > 1
            }
            _ => false,
        }
    }

    /// Readies a [`Frame::released_direct`] frame, which the last call of
    /// another function left, for a call of `uf`: what
    /// [`Frame::reinit_for_call`] and the function handles' exchange do,
    /// less what that release already guarantees (the kind, `ip`, no
    /// pending call, rare state or symbol table, a variable store without
    /// values, own names or index). The slot vectors are fitted to the
    /// code, the store forgets the shared names and slots of the previous
    /// code, and the code and both function handles are replaced.
    /// `false`, nothing changed, when the store is shared.
    #[inline(always)]
    #[allow(clippy::inline_always)] // once per call of a changed callee
    pub(crate) fn ready_released_for(&mut self, uf: &Rc<UserFunction>) -> bool {
        debug_assert!(self.call_state & CS_RELEASED != 0);
        // The variable store: untouched since the release that left it
        // without slots and shared names (`direct_releasable`), it is
        // ready as it is; else it is emptied the same way here.
        if self.vars_used.get() {
            let Some(rc_mut) = Rc::get_mut(&mut self.vars_store) else {
                return false;
            };
            let vs = rc_mut.get_mut();
            // Every slot is undefined (the release left the store clean).
            forget_released(vs.slots.buffer_mut(), 0);
            clear_opt(&mut vs.names.shared);
        } else {
            debug_assert!(Rc::get_mut(&mut self.vars_store).is_some_and(|vs| {
                let vs = vs.get_mut();
                vs.slots.is_empty() && vs.names.shared.is_none()
            }));
        }
        let code = &uf.code;
        self.slots.fit_tmps(code.num_tmps as usize);
        self.slots.fit_cvs(code.cv_names.len());
        fit_released(&mut self.iters, code.num_iters as usize, || None);
        fit_released(&mut self.fins, code.num_finally as usize, || FinState::None);
        // The released frame holds its last function's handles
        // (`keeps_function`): replaced, the code borrowed from the new one.
        let _ = code;
        self.borrow_user_code(uf);
        self.call_state &= !CS_RELEASED;
        debug_assert!(self.is_released_for(uf));
        true
    }

    /// Re-initializes an existing frame when `cvs` and `tmps` already have the right lengths.
    #[inline(always)]
    pub(crate) fn reinit_same_call(&mut self, code: &Rc<Code>, kind: FrameKind) {
        self.leave_symtab();
        self.call_state &= !CS_RELEASED;
        self.kind = kind;
        self.ip = 0;
        // Empty after a return: `clear` would still call the out-of-line
        // slice drop glue of `PendingCall`.
        if !self.calls.is_empty() {
            self.calls.clear();
        }
        if self.cold_used {
            self.reset_cold();
        }
        self.symtab_attached = false;
        // A recycled frame may still hold this code (`keeps_function`).
        let same_code = Rc::ptr_eq(&self.code, code);
        if !same_code {
            self.set_code(code.clone());
        }
        if let Some(rc_mut) = Rc::get_mut(&mut self.vars_store) {
            let vs = rc_mut.get_mut();
            if same_code {
                for slot in vs.slots.iter_mut() {
                    *slot = None;
                }
            } else {
                // Names kept shared with the previous code
                // (`clear_for_reuse`) are not this code's:
                // `attach_symbol_table` shares the new ones, and sizes the
                // slots for them (a store's slots run parallel to its
                // names: the previous code may have had more variables).
                if !vs.slots.is_empty() {
                    vs.slots.clear();
                }
                clear_opt(&mut vs.names.shared);
            }
        } else {
            // A pooled frame last used by a builtin may still share the
            // VM's `empty_vars` (`Frame::clear_builtin_for_reuse`): a
            // function without compiled variables passes the size checks
            // and must not write into that store.
            drop(self.set_vars(Rc::new(RefCell::new(VarStore::default()))));
        }
    }

    /// Re-initializes a pooled frame for a new user function call, leaving
    /// the compiled variables empty for the caller to fill (the arguments
    /// move into them, [`crate::call`]'s `init_cvs`).
    ///
    /// A pooled frame is released ([`Frame::slots_released`]: every
    /// temporary holds `null`, every compiled variable, iterator and
    /// finally state nothing), so only the lengths change: each slot vector
    /// is cut or grown to the code's count, and the slots it keeps are not
    /// written again (php-src's `i_init_func_execute_data` sets the
    /// variables after the arguments to undefined and leaves the
    /// temporaries alone). Emptying and refilling them cost ~250
    /// instructions a call of another function than the one the frame
    /// held (`Vec::clear` calls `Value`'s out-of-line drop glue for every
    /// temporary). The rest is [`Frame::reinit_same_call`]'s, which leaves
    /// the variable names to the first attach of a symbol table instead of
    /// sharing them on every call (`VarNames::share`).
    pub(crate) fn reinit_for_call(&mut self, code: &Rc<Code>, kind: FrameKind) {
        debug_assert!(self.slots_released());
        self.slots.fit_tmps(code.num_tmps as usize);
        fit_released(&mut self.iters, code.num_iters as usize, || None);
        fit_released(&mut self.fins, code.num_finally as usize, || FinState::None);
        self.slots.fit_cvs(code.cv_names.len());
        self.reinit_same_call(code, kind);
    }

    /// Whether every slot of the frame is in its released state: the
    /// temporaries `null`, the compiled variables undefined, the foreach
    /// iterators and finally states empty. Every release leaves a frame
    /// so ([`Frame::release_returning`], [`Frame::clear_for_reuse`],
    /// [`Frame::clear_builtin_for_reuse`], [`Frame::clear_for_pool`] and a
    /// newly built frame); [`Frame::reinit_for_call`] relies on it. For
    /// debug assertions.
    pub(crate) fn slots_released(&self) -> bool {
        self.slots.tmps().iter().all(Value::is_null)
            && self.slots.cvs().iter().all(CvSlot::is_none)
            && self.iters.iter().all(Option::is_none)
            && self.fins.iter().all(|f| matches!(f, FinState::None))
    }

    /// Re-initializes a pooled frame for a new user function call, with
    /// every compiled variable undefined.
    pub fn reinit_for_user(&mut self, code: Rc<Code>, kind: FrameKind) {
        self.reinit_for_call(&code, kind);
        let ncv = self.code.cv_names.len();
        if let Some(rc_mut) = Rc::get_mut(&mut self.vars_store) {
            let vs = rc_mut.get_mut();
            vs.slots.clear();
            vs.names.share(&code);
            refill_with(vs.slots.buffer_mut(), ncv, || Slot::Val(None));
            // (The store has slots and names now: `ready_released_for`
            // must look at it.)
            self.vars_used.set(true);
        } else {
            let mut vs = VarStore::for_code(&code);
            refill_with(vs.slots.buffer_mut(), ncv, || Slot::Val(None));
            drop(self.set_vars(Rc::new(RefCell::new(vs))));
        }
    }

    /// Creates a frame for `code` with its own variable store, whose
    /// compiled-variable names are shared with the op array.
    pub fn new(code: Rc<Code>, kind: FrameKind) -> Self {
        let vars = Rc::new(RefCell::new(VarStore::for_code(&code)));
        Frame::with_vars(code, kind, vars, None)
    }

    /// Creates a frame sharing an existing variable store.
    pub fn with_vars(
        code: Rc<Code>,
        kind: FrameKind,
        vars: Rc<RefCell<VarStore>>,
        _cv_map: Option<Rc<[u32]>>,
    ) -> Self {
        let ncv = code.cv_names.len();
        let symtab_attached = matches!(kind, FrameKind::Include | FrameKind::Eval);
        // The main script's compiled variables get their symbol-table
        // entries now, as `zend_attach_symbol_table` adds them to
        // `EG(symbol_table)` when the script starts (php-src's
        // `i_init_code_execute_data`): adding them on the first generic
        // access instead would grow the global table mid-script, which
        // `memory_get_usage()` sees (ext/openssl/tests/bug79881.phpt) and
        // which would order them after variables created before that.
        let add_names = symtab_attached || matches!(kind, FrameKind::Main);
        let mut cvs = Vec::with_capacity(ncv);
        // An attached frame's slots, as `attach_symbol_table` records them.
        let mut symtab_slots = Vec::new();
        let symtab_slots_of = if symtab_attached {
            Rc::as_ptr(&vars)
        } else {
            std::ptr::null()
        };
        {
            let mut st = vars.borrow_mut();
            for name in &code.cv_names {
                let val = if add_names {
                    let slot = st.find_or_add(name.as_bytes());
                    // The main script's slots too, though its table is
                    // attached later (`attach_symbol_table` reuses the
                    // list's room): recording them on the first generic
                    // access (an `unset()` at the top level) would
                    // allocate mid-script (bug79881).
                    record_slot(&mut symtab_slots, cvs.len(), slot, ncv);
                    let slot = slot as usize;
                    st.slots.get(slot).cloned().flatten()
                } else {
                    st.find(name.as_bytes())
                        .and_then(|slot| st.slots.get(slot as usize).cloned().flatten())
                };
                cvs.push(CvSlot::new(val));
            }
        }
        let ntmps = code.num_tmps as usize;
        let niters = code.num_iters as usize;
        let nfin = code.num_finally as usize;
        let mut f = Frame {
            slots: FrameSlots::from_vecs(
                if ntmps == 0 {
                    Vec::new()
                } else {
                    vec![Value::Null; ntmps]
                },
                cvs,
            ),
            iters: if niters == 0 {
                Vec::new()
            } else {
                (0..niters).map(|_| None).collect()
            },
            fins: if nfin == 0 {
                Vec::new()
            } else {
                vec![FinState::None; nfin]
            },
            calls: Vec::with_capacity(4),
            symtab_attached,
            vars_used: std::cell::Cell::new(true),
            vars_store: vars,
            args: Vec::with_capacity(8),
            this: None,
            closure: None,
            statics: None,
            func: None,
            ufn: None,
            code: CodeHandle::new(code),
            code_borrowed: false,
            scopes_borrowed: false,
            ip: 0,
            scope: None,
            called: None,
            ret: RetTarget::Discard,
            kind,
            call_state: 0,
            // A script's frame has the rare state from the start, like its
            // symbol-table entries above: the first generic access of a
            // variable must not allocate (bug79881, `memory_get_usage()`).
            cold_used: add_names || !symtab_slots.is_empty() || !symtab_slots_of.is_null(),
            cold: if !add_names && symtab_slots.is_empty() && symtab_slots_of.is_null() {
                None
            } else {
                Some(Box::new(FrameCold {
                    symtab_slots,
                    symtab_slots_of,
                    ..FrameCold::default()
                }))
            },
            builtin_name: None,
            magic_name: None,
            observed: false,
            observer_hidden: false,
        };
        // The table's slots become the variables (`zend_attach_symbol_table`).
        f.claim_symtab();
        f
    }

    /// Whether a slot of `st` (this frame's table) is compiled variable
    /// `i` itself (`IS_INDIRECT`): its value is then the table's one
    /// handle, not a second copy. Through the frame's slot map when it is
    /// the table's, else by a scan.
    pub(crate) fn cv_is_table_slot(&self, i: usize, st: &VarStore) -> bool {
        let p = cv_ptr(self.slots.cvs(), i);
        if p.is_null() {
            return false;
        }
        let (map, of) = symtab_map(&self.cold);
        if std::ptr::eq(of, Rc::as_ptr(&self.vars_store)) {
            if let Some(&s) = map.get(i) {
                return st.slots.points_at(s as usize, p);
            }
            if map.is_empty() {
                return st.slots.points_at(i, p);
            }
        }
        (0..st.slots.len()).any(|s| st.slots.points_at(s, p))
    }

    /// Points each table slot of this attached frame's compiled variables
    /// at the variable (the variables hold the table's values already, as
    /// `with_vars` copies them): from its first op on, the frame's writes
    /// are the table's, and no older frame's variable stands for a name
    /// this frame has.
    pub(crate) fn claim_symtab(&mut self) {
        if !self.symtab_attached {
            return;
        }
        let Ok(mut st) = self.vars_store.try_borrow_mut() else {
            return;
        };
        let (symtab_slots, symtab_slots_of) = symtab_map(&self.cold);
        let valid = std::ptr::eq(symtab_slots_of, Rc::as_ptr(&self.vars_store));
        let cvs = self.slots.cvs();
        for (i, name) in self.code.cv_names.iter().enumerate().take(cvs.len()) {
            if let Some(idx) = mapped_slot(symtab_slots, valid, &mut st, i, name) {
                if (idx as usize) < st.slots.len() {
                    point_cv(&mut st.slots, idx as usize, cvs, i, false);
                }
            }
        }
    }

    /// Turns the table's slots that are this frame's compiled variables
    /// back into values of the table's own, the variables' values moved
    /// there (`zend_detach_symbol_table`): before the variables are
    /// released, reused or dropped, so that no slot names a variable that
    /// is gone. The values stay the table's (an included file's variables
    /// are the caller's scope's).
    pub(crate) fn leave_symtab(&mut self) {
        if !self.symtab_attached {
            return;
        }
        let Ok(mut st) = self.vars_store.try_borrow_mut() else {
            debug_assert!(false, "symbol table borrowed while its frame is left");
            return;
        };
        let (symtab_slots, symtab_slots_of) = symtab_map(&self.cold);
        let valid = std::ptr::eq(symtab_slots_of, Rc::as_ptr(&self.vars_store));
        let cvs = self.slots.cvs_mut();
        for (i, name) in self.code.cv_names.iter().enumerate().take(cvs.len()) {
            let Some(idx) = mapped_slot(symtab_slots, valid, &mut st, i, name) else {
                continue;
            };
            let idx = idx as usize;
            if st.slots.points_at(idx, std::ptr::from_ref(&cvs[i])) {
                let v = cvs[i].as_mut().take();
                st.slots.set_own(idx, v);
            }
        }
    }

    /// Attaches the symbol table to this frame on demand (`zend_attach_symbol_table`),
    /// populating it from the current CV slots.
    pub fn attach_symbol_table(&mut self) {
        if self.symtab_attached {
            return;
        }
        self.symtab_attached = true;
        self.vars_used.set(true);
        let mut st = self.vars_store.borrow_mut();
        if st.names.is_empty() {
            st.names.share(&self.code);
            if st.slots.len() < self.code.cv_names.len() {
                st.slots.resize(self.code.cv_names.len());
            }
        }
        let mut symtab_slots = self
            .cold
            .as_mut()
            .map(|c| std::mem::take(&mut c.symtab_slots))
            .unwrap_or_default();
        symtab_slots.clear();
        for (i, name) in self.code.cv_names.iter().enumerate() {
            let slot = st.find_or_add_cv(i, name.as_bytes());
            record_slot(&mut symtab_slots, i, slot, self.code.cv_names.len());
            let slot = slot as usize;
            if slot < st.slots.len() {
                point_cv(&mut st.slots, slot, self.slots.cvs(), i, false);
            }
        }
        drop(st);
        let table = Rc::as_ptr(&self.vars_store);
        let cold = self.cold_mut();
        cold.symtab_slots = symtab_slots;
        cold.symtab_slots_of = table;
    }

    /// Undoes an [`Frame::attach_symbol_table`] that only a generic
    /// variable access needed (the place walk of `place.rs` works on the
    /// table's slots): the table's value of each compiled variable
    /// moves back into the CV slot (the table is authoritative while
    /// attached, as in [`Frame::sync_from_symbol_table`]) and the table
    /// keeps no duplicate handle, so later in-place writes see refcount 1
    /// and no write has to be mirrored. Variables the table holds that are
    /// not compiled variables stay in it. The next attach copies the CVs
    /// back in.
    pub fn detach_symbol_table(&mut self) {
        if !self.symtab_attached {
            return;
        }
        self.symtab_attached = false;
        let (symtab_slots, symtab_slots_of) = symtab_map(&self.cold);
        self.vars_used.set(true);
        let valid = std::ptr::eq(symtab_slots_of, Rc::as_ptr(&self.vars_store));
        let mut st = self.vars_store.borrow_mut();
        for (i, name) in self.code.cv_names.iter().enumerate() {
            let Some(idx) = mapped_slot(symtab_slots, valid, &mut st, i, name) else {
                continue;
            };
            if st.slots.is_indirect(idx as usize) {
                // The variable holds the value already: the table's slot
                // keeps none (as below), and names it no more.
                if st
                    .slots
                    .points_at(idx as usize, cv_ptr(self.slots.cvs(), i))
                {
                    st.slots.set_own(idx as usize, None);
                }
                continue;
            }
            let Some(sv) = st.slots.get_mut(idx as usize) else {
                continue;
            };
            let val = sv.take();
            if let Some(cv) = self.slots.cvs_mut().get_mut(i) {
                if let Some(old) = cv.set(val) {
                    crate::gc::release_duplicate(old);
                }
            }
        }
    }

    /// Synchronizes CV slots from the attached symbol table (`zend_detach_symbol_table`).
    /// A CV already holding the slot's value (the same handle) is left as
    /// it is: most are, when the table is synchronised after each write.
    pub fn sync_from_symbol_table(&mut self) {
        if !self.symtab_attached {
            return;
        }
        let (symtab_slots, symtab_slots_of) = symtab_map(&self.cold);
        self.vars_used.set(true);
        let valid = std::ptr::eq(symtab_slots_of, Rc::as_ptr(&self.vars_store));
        let mut st = self.vars_store.borrow_mut();
        // As in `sync_cvs_to_symtab`: the slots from the map while it is
        // the table's, the rest by name.
        let mut done = 0;
        if valid {
            let n = self.code.cv_names.len();
            let cvs = self.slots.cvs();
            for (i, &slot) in symtab_slots.iter().enumerate().take(n.min(cvs.len())) {
                if (slot as usize) >= st.slots.len() {
                    break;
                }
                done += 1;
                point_cv(&mut st.slots, slot as usize, cvs, i, true);
            }
        }
        for (i, name) in self.code.cv_names.iter().enumerate().skip(done) {
            if let Some(slot) = mapped_slot(symtab_slots, valid, &mut st, i, name) {
                if (slot as usize) < st.slots.len() {
                    point_cv(&mut st.slots, slot as usize, self.slots.cvs(), i, true);
                }
            }
        }
    }

    /// The former body of [`Frame::sync_from_symbol_table`], kept for
    /// reference while the indirection settles: unused.
    #[allow(dead_code)]
    fn sync_from_symbol_table_copying(&mut self) {
        let (symtab_slots, symtab_slots_of) = symtab_map(&self.cold);
        let valid = std::ptr::eq(symtab_slots_of, Rc::as_ptr(&self.vars_store));
        let mut st = self.vars_store.borrow_mut();
        let mut done = 0;
        if valid {
            let n = self.code.cv_names.len();
            for (&slot, cv) in symtab_slots.iter().zip(self.slots.cvs_mut()).take(n) {
                let Some(t) = st.slots.get(slot as usize) else {
                    break;
                };
                done += 1;
                let table = t.as_ref();
                match (cv.get(), table) {
                    (None, None) => continue,
                    (Some(a), Some(b)) if same_handle(a, b) => continue,
                    _ => {}
                }
                if let Some(old) = cv.set(table.cloned()) {
                    crate::gc::release_duplicate(old);
                }
            }
        }
        for (i, name) in self.code.cv_names.iter().enumerate().skip(done) {
            if let Some(slot) = mapped_slot(symtab_slots, valid, &mut st, i, name) {
                let Some(cv) = self.slots.cvs_mut().get_mut(i) else {
                    continue;
                };
                let table = st.slots.get(slot as usize).and_then(Option::as_ref);
                match (cv.get(), table) {
                    (None, None) => continue,
                    (Some(a), Some(b)) if same_handle(a, b) => continue,
                    _ => {}
                }
                if let Some(old) = cv.set(table.cloned()) {
                    crate::gc::release_duplicate(old);
                }
            }
        }
    }

    /// Synchronizes all CV slots into the attached symbol table.
    pub fn sync_cvs_to_symtab(&self) {
        if !self.symtab_attached {
            return;
        }
        let (symtab_slots, symtab_slots_of) = symtab_map(&self.cold);
        self.vars_used.set(true);
        let valid = std::ptr::eq(symtab_slots_of, Rc::as_ptr(&self.vars_store));
        let mut st = self.vars_store.borrow_mut();
        // While the map is the table's, each variable's slot is read from
        // it, without the name: `$GLOBALS` reads and writes sync the whole
        // global frame, so this runs once per variable of it. The first
        // slot out of the table's range goes on in the loop below.
        let cvs = self.slots.cvs();
        let mut done = 0;
        if valid {
            for (i, (&slot, cv)) in symtab_slots
                .iter()
                .zip(cvs)
                .enumerate()
                .take(self.code.cv_names.len())
            {
                if st.slots.is_indirect(slot as usize) {
                    // This frame's variable, or another frame's: claimed
                    // (the running frame's variable is the name's).
                    done += 1;
                    point_cv(&mut st.slots, slot as usize, cvs, i, false);
                    continue;
                }
                let Some(t) = st.slots.get_mut(slot as usize) else {
                    break;
                };
                done += 1;
                let Some(cv) = cv.get() else {
                    continue;
                };
                if t.as_ref().is_some_and(|t| same_handle(t, cv)) {
                    continue;
                }
                if let Some(old) = t.replace(cv.clone()) {
                    crate::gc::release_duplicate(old);
                }
            }
        }
        for (i, name) in self.code.cv_names.iter().enumerate().skip(done) {
            if let Some(slot) = mapped_slot(symtab_slots, valid, &mut st, i, name) {
                let slot = slot as usize;
                if slot < st.slots.len() && st.slots.is_indirect(slot) {
                    point_cv(&mut st.slots, slot, self.slots.cvs(), i, false);
                    continue;
                }
                if slot < st.slots.len() {
                    // A CV that is `None` was never assigned in this frame
                    // (e.g. cleared by `clear_cv_for_symtab_slot` ahead of an
                    // in-place mutation of the shared slot); it must not wipe
                    // a live global slot that another frame still owns.
                    let Some(cv) = self.slots.cvs().get(i).and_then(CvSlot::get) else {
                        continue;
                    };
                    if st.slots[slot].as_ref().is_some_and(|t| same_handle(t, cv)) {
                        continue;
                    }
                    if let Some(old) = std::mem::replace(&mut st.slots[slot], Some(cv.clone())) {
                        crate::gc::release_duplicate(old);
                    }
                }
            }
        }
    }

    /// Drops the duplicate handle held by the attached symbol table for `cv`
    /// before an in-place mutation of `self.slots.cvs_mut()[cv]`, so a value owned only by
    /// this variable sees refcount 1 (`is_unique_mutable` / `make_mut`).
    /// Call [`Frame::sync_cv_to_symtab`] once the mutation is complete.
    #[inline(always)]
    pub fn unsync_cv_from_symtab(&self, cv: u32) {
        if self.symtab_attached {
            self.unsync_cv_from_symtab_slow(cv);
        }
    }

    #[cold]
    #[inline(never)]
    fn unsync_cv_from_symtab_slow(&self, cv: u32) {
        if let Some(name) = self.code.cv_names.get(cv as usize) {
            let (symtab_slots, symtab_slots_of) = symtab_map(&self.cold);
            self.vars_used.set(true);
            let valid = std::ptr::eq(symtab_slots_of, Rc::as_ptr(&self.vars_store));
            let mut st = self.vars_store.borrow_mut();
            let idx = mapped_slot(symtab_slots, valid, &mut st, cv as usize, name);
            if let Some(idx) = idx {
                let idx = idx as usize;
                if idx < st.slots.len() && !st.slots.is_indirect(idx) {
                    if let Some(old) = std::mem::replace(&mut st.slots[idx], None) {
                        crate::gc::release_duplicate(old);
                    }
                }
            }
        }
    }

    /// Clears the CV slot mirroring `sym_idx` of `store` before an in-place
    /// mutation of `store.slots[sym_idx]` that will be followed by
    /// [`Frame::sync_from_symbol_table`].
    #[inline]
    pub fn clear_cv_for_symtab_slot(&mut self, store: &Rc<RefCell<VarStore>>, sym_idx: usize) {
        self.vars_used.set(true);
        if self.symtab_attached && Rc::ptr_eq(store, &self.vars_store) {
            let st = self.vars_store.borrow();
            if st.slots.is_indirect(sym_idx) {
                // The slot is a variable: no copy to clear.
                return;
            }
            if let Some(name) = st.names.get(sym_idx) {
                if self
                    .code
                    .cv_names
                    .get(sym_idx)
                    .is_some_and(|cv_name| cv_name.as_bytes() == name.as_bytes())
                {
                    if let Some(slot) = self.slots.cvs_mut().get_mut(sym_idx) {
                        if let Some(old) = slot.set(None) {
                            crate::gc::release_duplicate(old);
                        }
                    }
                } else if let Some(cv_idx) = self
                    .code
                    .cv_names
                    .iter()
                    .position(|cv_name| cv_name.as_bytes() == name.as_bytes())
                {
                    if let Some(slot) = self.slots.cvs_mut().get_mut(cv_idx) {
                        if let Some(old) = slot.set(None) {
                            crate::gc::release_duplicate(old);
                        }
                    }
                }
            }
        }
    }

    /// Synchronizes a single modified CV slot into the attached symbol table.
    #[inline(always)]
    pub fn sync_cv_to_symtab(&self, cv: u32, v: &Value) {
        if self.symtab_attached {
            self.sync_cv_to_symtab_slow(cv, v);
        }
    }

    #[cold]
    #[inline(never)]
    fn sync_cv_to_symtab_slow(&self, cv: u32, v: &Value) {
        if let Some(name) = self.code.cv_names.get(cv as usize) {
            let (symtab_slots, symtab_slots_of) = symtab_map(&self.cold);
            self.vars_used.set(true);
            let valid = std::ptr::eq(symtab_slots_of, Rc::as_ptr(&self.vars_store));
            let mut st = self.vars_store.borrow_mut();
            let idx = match mapped_slot(symtab_slots, valid, &mut st, cv as usize, name) {
                Some(i) => i,
                None => st.find_or_add(name.as_bytes()),
            };
            let idx = idx as usize;
            if st.slots.is_indirect(idx) {
                // The table's slot is a variable: this one, written
                // already, or another frame's, which this one replaces.
                point_cv(&mut st.slots, idx, self.slots.cvs(), cv as usize, false);
                return;
            }
            if let Some(slot) = st.slots.get_mut(idx) {
                // Every write of a compiled variable of an attached frame
                // (the top level of an included file, a function that used
                // `extract()`) comes here: a scalar is copied and the old
                // scalar forgotten inline, without the out-of-line
                // `Value::clone` and drop glue.
                if let Some(old) = slot.replace(crate::call::clone_value(v)) {
                    if matches!(
                        old,
                        Value::Null | Value::Bool(_) | Value::Int(_) | Value::Float(_)
                    ) {
                        std::mem::forget(old);
                    } else {
                        crate::gc::release_duplicate(old);
                    }
                }
            }
        }
    }

    /// The slot index of compiled variable `cv`.
    #[inline(always)]
    pub fn cv_idx(&self, cv: u32) -> usize {
        cv as usize
    }

    /// Looks at compiled variable `cv` in place (php-src's `EX_VAR(cv)`):
    /// `read` gets the slot's value (`None` = undefined), and what it
    /// returns cannot borrow from it.
    #[inline(always)]
    #[allow(clippy::inline_always)]
    pub(crate) fn peek_cv<R>(&self, cv: u32, read: impl FnOnce(Option<&Value>) -> R) -> R {
        let idx = cv as usize;
        read(self.slots.cvs().get(idx).and_then(CvSlot::get))
    }

    /// `$cv[i]` looked up for a 64-bit integer index on a packed array:
    /// zero-overhead fast path avoiding `ArrayKey` conversion or hashing.
    #[inline(always)]
    pub(crate) fn peek_cv_dim_int(&self, cv: u32, i: i64) -> Option<Value> {
        let idx = cv as usize;
        let slot = self.slots.cvs().get(idx).and_then(CvSlot::get)?;
        let guard;
        let arr = match slot {
            Value::Array(a) => a,
            Value::Reference(r) => {
                guard = r.try_borrow()?;
                match &*guard {
                    Value::Array(a) => a,
                    _ => return None,
                }
            }
            _ => return None,
        };
        let val = arr.get_packed(i)?;
        Some(val.deref())
    }

    /// The current line.
    pub fn line(&self) -> u32 {
        self.code.line(self.ip.saturating_sub(1))
    }
}

/// [`Frame::peek_cv`] on a mutably borrowed store: the panic
/// `RefCell::borrow` raises.
#[cold]
#[inline(never)]
#[track_caller]
#[allow(dead_code)]
fn store_mutably_borrowed() -> ! {
    panic!("already mutably borrowed: BorrowError")
}

/// An entry of the error handler stack.
#[derive(Debug, Clone)]
pub struct ErrorHandler {
    /// The callable (`Null` = none).
    pub callback: Value,
    /// The error types it handles.
    pub mask: i64,
}

/// Information about the last error (`error_get_last`).
#[derive(Debug, Clone)]
pub struct LastError {
    /// Type bits.
    pub level: i64,
    /// Message.
    pub message: Vec<u8>,
    /// File.
    pub file: ZStr,
    /// Line.
    pub line: u32,
}

/// A table whose every change is counted: anything borrowing it mutably
/// (an insert, a removal, a `retain()`) bumps [`Versioned::version`]
/// first, so a result worked out from it is reused while the version it
/// was made at is current. Reads go through `Deref` as they did on the
/// table itself.
#[derive(Debug, Default, Clone)]
pub struct Versioned<T> {
    inner: T,
    version: u64,
}

impl<T> Versioned<T> {
    /// A table at version 0.
    pub fn new(inner: T) -> Self {
        Self { inner, version: 0 }
    }

    /// The number of mutable borrows of the table so far.
    #[inline]
    #[must_use]
    pub fn version(&self) -> u64 {
        self.version
    }
}

impl<T> std::ops::Deref for Versioned<T> {
    type Target = T;
    #[inline]
    fn deref(&self) -> &T {
        &self.inner
    }
}

impl<T> std::ops::DerefMut for Versioned<T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut T {
        self.version = self.version.wrapping_add(1);
        &mut self.inner
    }
}

/// The PHP virtual machine (one request).
pub struct Vm {
    /// Call frames: the current stack (the running fiber's, or the main
    /// script's when no fiber runs).
    pub frames: FrameStack,
    /// The stacks of the contexts that resumed the running fibers, the
    /// main script's first, the innermost resumer's last (php-src's
    /// `stack_bottom->prev_execute_data` links, `zend_fiber_switch_to`):
    /// empty when no fiber runs. `fiber.rs` swaps `frames` with them.
    pub(crate) resumers: Vec<FrameStack>,
    /// Functions by lower-case name (`EG(function_table)`). A [`NameMap`],
    /// like php-src's tables hashed with the unseeded
    /// `zend_inline_hash_func`; nothing depends on its iteration order
    /// (declaration order is kept where it is observable).
    pub functions: NameMap<Func>,
    /// Classes by lower-case name (`EG(class_table)`, a [`NameMap`]).
    /// Every change to it is counted ([`Versioned`]).
    pub classes: Versioned<NameMap<Rc<Class>>>,
    /// Class declaration order (lower-case names) for `get_declared_classes`.
    /// Every change to it is counted ([`Versioned`]).
    pub class_order: Versioned<Vec<ZStr>>,
    /// The last lists `get_declared_classes()`, `get_declared_interfaces()`
    /// and `get_declared_traits()` returned, with the versions of
    /// [`Vm::classes`] and [`Vm::class_order`] they were made from.
    pub(crate) declared_lists: [Option<(u64, u64, Value)>; 3],
    /// Constants by name (`EG(zend_constants)`, a [`NameMap`]).
    pub constants: NameMap<Value>,
    /// User-defined constant names in definition order.
    pub user_constants: Vec<ZStr>,
    /// The global variable table.
    pub globals: Rc<RefCell<VarStore>>,
    /// INI settings.
    pub ini: IniRegistry,
    /// Complete startup configuration supplied by the SAPI, if available.
    pub(crate) configuration: Option<php_support::ini::IniMap>,
    /// Output buffering stack.
    pub output: OutputStack<Value>,
    /// Standard output.
    pub stdout: Box<dyn Write>,
    /// `error_reporting`.
    pub error_reporting: i64,
    /// User error handlers.
    pub error_handlers: Vec<ErrorHandler>,
    /// User exception handlers.
    pub exception_handlers: Vec<Value>,
    /// Included files (resolved paths), in order.
    pub included: Vec<ZStr>,
    /// Set of included files (`EG(included_files)`), probed by every
    /// `include_once`/`require_once`: hashed with [`FxHasher`], as the
    /// VM's name tables are, not SipHash (paths are the request's own,
    /// not chosen keys an attacker can collide).
    ///
    /// [`FxHasher`]: rustc_hash::FxHasher
    pub included_set: HashSet<ZStr, php_runtime::ZStrBuildHasher>,
    /// The VM's own script cache, used when no script-cache extension
    /// hooks includes: every file included while it was compiled is kept
    /// with the file's stat stamp, so re-including it (same request, or
    /// a later one on a persistent VM) skips the open, read, lex and
    /// compile until the file changes.
    pub(crate) script_cache: HashMap<ZStr, crate::include::CachedScript, rustc_hash::FxBuildHasher>,
    /// Registered class loaders, in call order
    /// (`zend_class_autoload_functions`).
    pub autoloaders: Vec<ClassLoader>,
    /// Classes currently being autoloaded.
    pub autoloading: HashSet<ZStr, php_runtime::ZStrBuildHasher>,
    /// The dummy call frames of `ReflectionAttribute::newInstance()`
    /// (`zend_get_attribute_object`): the index of the builtin frame and
    /// the attribute's file and line, which calls made from it report as
    /// their call site.
    pub attribute_call_sites: Vec<(usize, ZStr, u32)>,
    /// Exit status.
    pub exit_status: i32,
    /// Shutdown functions.
    pub shutdown_functions: Vec<(Value, Vec<Value>)>,
    /// The last error.
    pub last_error: Option<LastError>,
    /// `EG(last_fatal_error_backtrace)`: the stack recorded for the last
    /// fatal error under `fatal_error_backtraces` (cleared by every error).
    pub last_fatal_error_backtrace: Option<php_runtime::ZArray>,
    /// `EG(active)`: false once the executor has shut down
    /// (`shutdown_executor()`, see [`Vm::ini_deactivate`]) and in a VM
    /// that only judges INI values between requests. A fatal error then
    /// records and prints no backtrace (GHSA-2fjv-p558-g82m), and a
    /// `php_error_docref()` origin is `PHP Request Shutdown` (or `Unknown`
    /// before the first request).
    pub executor_active: bool,
    /// `zend_memory_usage(true)` when the request's accounting ended: what
    /// the request still holds while [`Vm::ini_deactivate`] restores the
    /// memory limits (C frees the last error message only after that).
    pub(crate) end_usage: usize,
    /// `EG_FLAGS_IN_SHUTDOWN`: `php_request_shutdown()` has begun (the
    /// shutdown functions, destructors, extension shutdowns and resource
    /// closing that follow). A docref error raised then with no function
    /// running comes from "PHP Request Shutdown".
    pub request_ending: bool,
    /// Exceptions/bailouts raised inside runtime callbacks.
    pub pending_throw: Option<Throw>,
    /// The last user output handler call threw (`retval` UNDEF), even if
    /// the user exception handler took the exception at shutdown.
    pub(crate) output_handler_threw: bool,
    /// The main script path.
    pub script_path: ZStr,
    /// `SG(request_info)`: the request as the SAPI describes it.
    pub request_info: php_sapi::RequestInfo,
    /// Command line arguments.
    pub argv: Vec<ZStr>,
    /// Class declarations already bound (by address; keyed with the
    /// address hasher: `SipHash` cost ~150 instructions a probe, two or three
    /// per class declared).
    pub(crate) bound_decls: crate::builtins::serial::AddrMap<Rc<Class>>,
    /// Compiled units that declare functions, closures, classes or
    /// attributed constants (Reflection finds closures here; preloading
    /// images them). Units declaring nothing are freed once run.
    pub units: Vec<Rc<CompiledUnit>>,
    /// `precision`.
    pub precision: i64,
    /// `serialize_precision`.
    pub serialize_precision: i64,
    /// Whether we are in shutdown.
    pub in_shutdown: bool,
    /// Nesting depth of user error handler calls.
    pub in_error_handler: u32,
    /// Set just before reporting a message that `php_verror` already
    /// HTML-escaped (and may have given a docref link) under `html_errors`;
    /// consumed by the next report so the display does not escape it again.
    pub(crate) error_msg_html_ready: bool,
    /// A delayed `memory_limit` fatal is being reported
    /// (`zend_handle_delayed_oom`, heap `overflow` set): user output
    /// handlers do not run while its buffers are discarded.
    pub(crate) reporting_oom: bool,
    /// Builtin-specific state.
    pub ext: crate::builtins::ExtState,
    /// Anonymous class counter.
    pub anon_counter: u32,
    /// Depth of nested `execute` calls (stack protection).
    pub depth: u32,
    /// Strings already reported by `E_DEPRECATED` once-only notices.
    pub once_flags: HashSet<String>,
    /// Ticks functions.
    pub tick_functions: Vec<Value>,
    /// Extension interrupt handlers (run when the interrupt flag is set).
    pub interrupt_handlers: Vec<crate::interrupt::InterruptFn>,
    /// Extension tick handlers (`php_add_tick_function`).
    pub tick_hooks: Vec<crate::interrupt::TickFn>,
    /// `register_tick_function()` entries.
    pub(crate) user_ticks: Vec<crate::interrupt::UserTick>,
    /// `EG(ticks_count)`.
    pub(crate) ticks_count: u32,
    /// `zend_fiber_switch_block()` depth.
    pub fiber_switch_block: u32,
    /// `EG(timeout_seconds)`.
    pub(crate) timeout_seconds: i64,
    /// Whether output has been flushed to the SAPI at least once.
    pub headers_sent: bool,
    /// First accepted response MIME type (`SG(sapi_headers).mimetype`).
    pub(crate) response_mimetype: Option<Vec<u8>>,
    /// Whether the SAPI still needs to supply its default content type.
    pub(crate) send_default_content_type: bool,
    /// Active non-CLI SAPI's header operation (`sapi_header_op`).
    pub response_header_hook: Option<crate::ext::ResponseHeaderFn>,
    /// Active non-CLI SAPI's `sapi_send_headers()` run with the VM at hand
    /// (`php_header()`): called when output first reaches the SAPI
    /// (`php_output_header`) and at request shutdown, before the CLI's own
    /// header state is marked sent; it runs the SAPI's
    /// `header_register_callback()` callable and sends its header list.
    /// Returning `false` disables output (a HEAD request).
    pub send_headers_hook: Option<crate::ext::SendHeadersFn>,
    /// Active non-CLI SAPI's `sapi_flush()`, run by the output layer after
    /// every write under `implicit_flush` / `ob_implicit_flush()`; the CLI
    /// flushes its stdout instead.
    pub sapi_flush_hook: Option<crate::ext::SapiFlushFn>,
    /// A SAPI running the execution timer itself (`zend_set_timeout` on a
    /// CPU-time clock, as `ITIMER_PROF` does): [`Vm::set_time_limit`] tells
    /// it the limit instead of arming the VM's wall-clock timer thread, and
    /// it reports expiry with [`crate::interrupt::sapi_timer_expired`].
    pub timer_hook: Option<crate::ext::TimerFn>,
    /// Observer of the SAPI's multipart parser (`php_rfc1867_callback`).
    pub rfc1867_callback: Option<crate::ext::Rfc1867Fn>,
    /// `SG(rfc1867_uploaded_files)`: the temporary files of this request's
    /// uploads, the only paths ext/standard's `is_uploaded_file()` and
    /// `move_uploaded_file()` accept. The multipart parser's caller (the
    /// SAPI, or `zend_test_handle_post_data()`) fills it and deletes the
    /// files still listed at request shutdown.
    pub rfc1867_uploaded_files: Vec<std::path::PathBuf>,
    /// Active web SAPI's request body parse for `request_parse_body()`
    /// ([`crate::ext::ParseBodyFn`]); `None` (the CLI) means the request
    /// has no content type.
    pub parse_body_hook: Option<crate::ext::ParseBodyFn>,
    /// Running fibers (innermost last).
    pub fibers: Vec<Obj>,
    /// Destination temporary of the builtin call in progress (fibers).
    pub pending_call_dst: Option<u32>,
    /// What a builtin the tape loop called threw (`exec::hot::THREW`),
    /// until `Vm::run` takes it.
    pub(crate) tape_throw: Option<Throw>,
    /// One more than the base of the nested execution whose base frame the
    /// tape is running from `Vm::run_base_on_tape` (0: none): that frame's
    /// plain return may end the execution on the tape
    /// ([`Vm::return_plain`], `exec::hot::BASE_RETURNED`).
    pub(crate) tape_base: usize,
    /// The value the base frame of a nested execution returned on the
    /// tape (`exec::hot::BASE_RETURNED`), until `Vm::run_base_on_tape`
    /// takes it.
    pub(crate) tape_base_value: Value,
    /// The slots of the light frame of a leaf call (`exec::tape::calls::light_call`):
    /// one at a time, compiled variables then temporaries.
    pub(crate) light_slots: Box<[std::mem::MaybeUninit<Value>]>,
    /// Set by `op_do_call_nodiscard` when it already reported a native
    /// function's deprecation (`call_builtin_impl` consumes it).
    pub(crate) builtin_deprecation_reported: bool,
    /// Names of registered extensions.
    pub loaded_extensions: Vec<String>,
    /// Request shutdown hooks of extensions.
    pub shutdown_hooks: Vec<fn(&mut Vm)>,
    /// Unix timestamp in seconds when the current request started
    /// (`(time_t)sapi_get_request_time()`).
    pub request_time: i64,
    /// Bailouts so far (fatal errors that end the script): a module's
    /// `RSHUTDOWN` that bails out ends the process (`zend_deactivate_modules`).
    pub bailouts: u32,
    /// Request startup hooks of extensions (`RINIT`).
    pub startup_hooks: Vec<fn(&mut Vm)>,
    /// Module startup hooks of extensions, run after registration.
    pub module_startup_hooks: Vec<fn(&mut Vm)>,
    /// Extension `on_modify` handlers by INI name (`ZEND_INI_MH`).
    pub ini_modify_hooks: HashMap<String, crate::ext::IniModifyFn>,
    /// `PHP_MINFO` callbacks by extension name.
    pub module_info: Vec<(String, crate::ext::ModuleInfoFn)>,
    /// Context of the running `read_dimension` hook.
    pub(crate) dim_ctx: crate::ext::DimensionCtx,
    /// Context of the running `read_property` hook.
    pub(crate) prop_ctx: crate::ext::PropCtx,
    /// Stage of the running INI `on_modify` handler.
    pub(crate) ini_stage: crate::ext::IniStage,
    /// Method name of the native `__call`/`__callStatic` being run.
    pub(crate) magic_call_name: Option<ZStr>,
    /// The builtin a JIT trace is calling without a frame of its own
    /// (`jit_site_call`): the function `php_error_docref()` names while it
    /// runs ([`Vm::docref_function_name`]). Null otherwise. It points into
    /// a call site the JIT leaked, so it is valid for the whole process.
    pub(crate) frameless_builtin: *const crate::func::Builtin,
    /// The `Closure` class, found once (the class table never replaces it).
    pub(crate) closure_cls: Option<Rc<Class>>,
    /// INI warnings raised while building the registry at startup (the
    /// SAPI reports them as "PHP Startup: ...").
    pub startup_diagnostics: Vec<php_support::Diagnostic>,
    /// INI warnings raised while the extensions registered their
    /// directives (`zend_register_ini_entries` in `MINIT`, e.g. an invalid
    /// quantity given with `-d`); the SAPI reports them once at startup.
    pub module_diagnostics: Vec<php_support::Diagnostic>,
    /// SAPI log sink for `log_errors` (`sapi_module.log_message`);
    /// `None` writes to stderr / the `error_log` file.
    pub log_hook: Option<Box<dyn FnMut(&[u8])>>,
    /// The value the main script `return`ed (a router's `false`).
    pub main_return: Value,
    /// Native stack address at the first execution (stack-limit checks).
    pub(crate) native_stack_base: usize,
    /// Size of the native stack the VM runs on.
    pub(crate) native_stack_size: usize,
    /// Cached `(zend.max_allowed_stack_size, zend.reserved_stack_size)`;
    /// both are `INI_SYSTEM`, so they never change after startup.
    pub(crate) stack_limit_ini: Option<(i64, usize)>,
    /// The native stack budget worked out for a stack size
    /// (`Vm::native_stack_exhausted`): `(size, budget)`.
    pub(crate) stack_budget: Option<(usize, usize)>,
    /// The nested-execution depth at which the native stack check last
    /// tripped, kept while unwinding from it: a later nested execution at
    /// that depth or deeper fails too, whatever native stack its own path
    /// uses (C's frames cost the same at every level, ours differ between
    /// the tape and `Vm::run`). Cleared once the executions unwind below it.
    pub(crate) stack_trip_depth: Option<u32>,
    /// `zend.max_allowed_stack_size` and `zend.reserved_stack_size` as set
    /// ([`Vm::stack_size_inis`]), read once.
    pub(crate) stack_size_inis: std::cell::Cell<Option<(i64, i64)>>,
    /// The OS thread's stack bounds as `crate::exec::os_thread_stack`
    /// first found them, read once: `pthread_getattr_np` re-reads
    /// `/proc/self/maps` (~20 syscalls, ~100us) and the bounds never change.
    pub(crate) os_thread_stack: std::cell::Cell<Option<(usize, usize)>>,
    /// Methods `Vm::call_method_by_name` found, by class and name (both
    /// held weakly: the addresses compared stay pinned, nothing is kept
    /// alive), replaced in turn.
    pub(crate) method_name_cache: Vec<(
        std::rc::Weak<crate::class::Class>,
        Box<str>,
        std::rc::Weak<crate::func::Method>,
    )>,
    /// The entry of `method_name_cache` replaced next.
    pub(crate) method_name_cache_next: usize,
    /// Internal reflection classes by the name `reflection::refl_class`
    /// was asked for (internal classes live as long as the VM).
    pub(crate) refl_classes: Vec<(Box<str>, Rc<Class>)>,
    /// The class the last `getAttributes($name, IS_INSTANCEOF)` filtered
    /// by, with the request it was found in (valid for the rest of that
    /// request: see `class::AttrClassCache`).
    pub(crate) attr_filter_class: Option<(u64, ZStr, std::rc::Weak<Class>)>,
    /// Reusable buffers of the call protocol (php-src keeps call frames and
    /// arguments on the VM stack; these pools avoid per-call mallocs).
    pub(crate) call_bufs: CallBufs,
    /// Named native output handlers (`ob_start('ob_gzhandler')`).
    pub output_handler_aliases:
        HashMap<ZStr, crate::ext::OutputHandlerAlias, php_runtime::ZStrBuildHasher>,
    /// Module conflict checks, keyed by exact handler name.
    pub output_handler_conflicts:
        HashMap<ZStr, crate::ext::OutputHandlerConflictFn, php_runtime::ZStrBuildHasher>,
    /// Request-setting refresh hooks for internal handlers.
    pub output_handler_hooks:
        HashMap<ZStr, crate::ext::OutputHandlerHookFn, php_runtime::ZStrBuildHasher>,
    /// `include` opener hook.
    pub include_opener: Option<crate::ext::IncludeOpenerFn>,
    /// The include the opener hook is running ([`Vm::frame_key`], kind, name):
    /// `php_verror` names `kind()` while the opline is on
    /// `ZEND_INCLUDE_OR_EVAL` and no function runs above it.
    pub(crate) including: Option<(usize, &'static str, ZStr)>,
    /// The `__call`/`__callStatic` frame entered with a `memory_limit`
    /// violation pending: backtraces show it as the trampoline it still is.
    pub(crate) trampoline_entry: Option<usize>,
    /// The compiled variable of the running function whose generic write
    /// walk works on a private one-slot table instead of the function's
    /// symbol table (see `Vm::with_cv_symtab`).
    pub(crate) cv_root: Option<crate::place::CvRoot>,
    /// The private table kept for the next [`Vm::cv_root`].
    pub(crate) cv_scratch: Option<Rc<RefCell<VarStore>>>,
    /// The resolution of the running builtin's callable argument, made by
    /// its parameter check, for `call_user_func[_array]()` to take.
    pub(crate) checked_callable: Option<(Value, PendingCall)>,
    /// `global $name` slots by the address of the name literal (see
    /// `Vm::global_ref_lit`): (address, slot of the global table).
    pub(crate) global_slot_cache: [(usize, u32); crate::place::GLOBAL_SLOT_CACHE],
    /// Beside each [`Vm::global_slot_cache`] entry: the global-scope
    /// frame's compiled variable of the entry's name, as
    /// [`Vm::bind_global_cached`] last found it: (the name literal's
    /// address, as the entry's own key, that frame's op array, variable,
    /// or [`NO_MAIN_CV`] when it has none). Saves the by-name
    /// search (`OpArray::cv_named`) on each `global` statement. The op
    /// array is held weakly: its allocation stays reserved, so no other
    /// op array can take its address while the entry names it.
    pub(crate) global_main_cv:
        Box<[(usize, std::rc::Weak<Code>, u32); crate::place::GLOBAL_SLOT_CACHE]>,
    /// The index [`Vm::scope_top_in`] found last: tried first, as a
    /// guess its check settles (a WordPress page runs its functions above
    /// several top-level `include` frames, and walked them on each
    /// `global` statement).
    pub(crate) global_top_hint: std::cell::Cell<usize>,
    /// Source filter hook.
    pub source_filter: Option<crate::ext::SourceFilterFn>,
    /// Which scripts the source filter may rewrite.
    pub source_filter_probe: Option<crate::ext::SourceFilterProbeFn>,
    /// Current mbstring encoding/substitution settings.
    pub(crate) script_encoding_provider: Option<crate::ext::ScriptEncodingFn>,
    /// Source ASTs retained with their original compile-time encoding semantics.
    pub(crate) parsed_sources:
        std::cell::RefCell<HashMap<ZStr, Rc<php_parser::Program>, php_runtime::ZStrBuildHasher>>,
    /// `#[\Deprecated]` suffixes (" since X, msg") of native functions,
    /// by lowercase name.
    pub builtin_deprecations: HashMap<ZStr, Vec<u8>, php_runtime::ZStrBuildHasher>,
    /// Attributes of native functions and methods declared by stubs
    /// (`zend_add_function_attribute`), by lowercase `name` or
    /// `class::method`.
    pub builtin_attributes:
        HashMap<ZStr, Rc<Vec<crate::class::AttributeInfo>>, php_runtime::ZStrBuildHasher>,
    /// Doc comments of native functions and methods exposed by stubs
    /// (`@genstubs-expose-comment-block`), keyed like
    /// [`Vm::builtin_attributes`].
    pub builtin_doc_comments: HashMap<ZStr, ZStr, php_runtime::ZStrBuildHasher>,
    /// Class constants whose `#[\Deprecated]` notice is being built.
    pub(crate) const_deprecation_guard: HashSet<usize>,
    /// Attributes of user constants declared with `const` (by name).
    pub const_attributes:
        HashMap<ZStr, Rc<Vec<crate::class::AttributeInfo>>, php_runtime::ZStrBuildHasher>,
    /// File that defined each user constant (`ReflectionConstant::getFileName`).
    pub const_files: HashMap<ZStr, ZStr, php_runtime::ZStrBuildHasher>,
    /// `zend_constant.name` of user constants whose name differs from
    /// their `EG(zend_constants)` key (`define()` lowercases the key's
    /// namespace part only; GH-11423).
    pub const_names: HashMap<ZStr, ZStr, php_runtime::ZStrBuildHasher>,
    /// Deprecated native constants: name → " since X, msg" suffix.
    pub deprecated_constants: HashMap<ZStr, Vec<u8>, php_runtime::ZStrBuildHasher>,
    /// `(entries, sorted hashes)` of the names in `deprecated_constants`
    /// and `const_attributes`, rebuilt when their size changes (entries
    /// are only ever added).
    pub(crate) const_deprecation_filter: std::cell::RefCell<(usize, Vec<u64>)>,
    /// The constants the compiler substitutes (`zend_try_ct_eval_const`),
    /// keyed by the number of internal and deprecated constants it was
    /// built from (see [`Vm::ct_constants`]).
    pub(crate) ct_constants: Option<((usize, usize), crate::compiler::CtConstants)>,
    /// `ZEND_COMPILE_NO_BUILTINS`: compile every builtin call as a call
    /// instead of the dedicated opcodes and constants of
    /// `zend_try_compile_special_func()` (see [`Vm::special_builtins`]).
    /// Off by default, as in php-src.
    pub compile_no_builtins: bool,
    /// Shared empty code for builtin frames.
    pub empty_code: Rc<Code>,
    /// Shared empty variable store for builtin frames.
    pub empty_vars: Rc<RefCell<VarStore>>,
    /// Active `__get`/`__set`/`__isset`/`__unset` guards and the
    /// readonly reinitialization markers of a clone in progress
    /// ([`PropGuards`]).
    pub prop_guards: PropGuards,
    /// Request-local observer initialization and callback state.
    pub(crate) observer: crate::observer::ObserverState,
    /// `zend_set_user_opcode_handler()` hooks: Zend opcode name and the
    /// handler run before each such opcode compiled after registration.
    pub(crate) user_opcode_handlers: Vec<(&'static str, crate::observer::UserOpcodeHandler)>,
    /// Dropped last (fields drop in declaration order), after the units and
    /// class tables above: releases this thread's kept class links that
    /// only the dropped VM's scripts held.  Read by nothing: the guard
    /// works through its `Drop`.
    #[allow(dead_code)]
    pub(crate) linked_guard: crate::classlink::LinkedGuard,
}

impl std::fmt::Debug for Vm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Vm")
            .field("frames", &self.frames.len())
            .finish_non_exhaustive()
    }
}

impl Vm {
    /// `zend_rebuild_symbol_table()` for native code that reads or writes
    /// the variables of frame `idx` by name (`extract()`, `compact()`,
    /// `$http_response_header`, `zend_set_local_var()`): attaches the
    /// frame's symbol table and copies its compiled variables into it.
    /// After writing, call [`Vm::sync_symbol_table_writes`].
    /// [`Vm::rebuild_symbol_table`] of frame `idx` of the chain
    /// ([`Vm::chain_len`]): for a frame found by a search down the chain
    /// (the nearest user frame), which may be below a fiber's stack.
    pub fn rebuild_chain_symbol_table(&mut self, idx: usize) -> Option<Rc<RefCell<VarStore>>> {
        let f = self.chain_frame_mut(idx)?;
        f.attach_symbol_table();
        f.sync_cvs_to_symtab();
        Some(f.vars().clone())
    }

    /// The nearest frame running PHP code (neither a builtin's nor a
    /// constant expression's), as a chain index ([`Vm::chain_len`]).
    pub fn nearest_code_frame(&self) -> Option<usize> {
        (0..self.chain_len()).rev().find(|&i| {
            !matches!(
                self.chain_frame(i).kind(),
                FrameKind::Builtin | FrameKind::ConstExpr
            )
        })
    }

    pub fn rebuild_symbol_table(&mut self, idx: usize) -> Option<Rc<RefCell<VarStore>>> {
        let f = self.frames.get_mut(idx)?;
        f.attach_symbol_table();
        f.sync_cvs_to_symtab();
        Some(f.vars().clone())
    }

    /// Refreshes the compiled variables of every frame attached to the global
    /// symbol table (the main script and top-level `include`/`eval` frames,
    /// which share it) after a write to it, as php-src's `IS_INDIRECT` slots
    /// would show the new value. Those frames form the bottom of the stack,
    /// so the walk stops at the first frame that is not one of them.
    ///
    /// The running frame is skipped: its compiled variables are live (a
    /// `foreach` value or a fast-path assignment writes them without
    /// mirroring the table), and callers that wrote the table refresh it
    /// themselves. Refreshing it here let `global $x` in an included file
    /// replace the loop variable with the table's stale copy.
    /// The frame stack the main script runs on, whose bottom frames are
    /// the global scope (the main script's, then top-level `include`/`eval`
    /// frames sharing the global table). Today the one stack there is;
    /// when fibers run on stacks of their own (`perf/REDESIGN-FRAMES.md`,
    /// stage 3.6), the outermost resumer's while a fiber runs. Every
    /// reader of the global scope's frames goes through it (the few that
    /// need a borrow apart from other fields read the field, marked
    /// `ROOT (stage 3.6)`).
    #[inline(always)]
    #[allow(clippy::inline_always)] // a field read on the global-variable paths
    pub(crate) fn root_frames(&self) -> &FrameStack {
        self.resumers.first().unwrap_or(&self.frames)
    }

    /// Every frame of the running code, newest first: the current stack's,
    /// then each resumer's, as php-src's `prev_execute_data` chain crosses
    /// from a fiber's bottom frame into the frame that resumed it. Searches
    /// for the nearest user frame, its scope or strict types, and
    /// backtraces walk this.
    #[inline]
    pub fn walk_frames(&self) -> FrameWalk<'_> {
        fn stack(s: &FrameStack) -> std::iter::Rev<FrameIter<'_>> {
            s.iter().rev()
        }
        self.frames.iter().rev().chain(
            self.resumers
                .iter()
                .rev()
                .flat_map(stack as fn(&FrameStack) -> std::iter::Rev<FrameIter<'_>>),
        )
    }

    /// The number of frames in the whole chain of the running code, for
    /// the readers that address frames by index across it (backtraces and
    /// the index keys they compare: `attribute_call_sites`,
    /// `trampoline_entry`). Chain index 0 is the root stack's bottom frame;
    /// each resumer's stack is numbered before the stack it resumed, the
    /// current stack last.
    #[inline]
    pub fn chain_len(&self) -> usize {
        self.chain_base() + self.frames.len()
    }

    /// Frame `i` of the chain ([`Vm::chain_len`]), mutably; `None` when
    /// out of range.
    pub fn chain_frame_mut(&mut self, mut i: usize) -> Option<&mut Frame> {
        for s in &mut self.resumers {
            if i < s.len() {
                return s.get_mut(i);
            }
            i -= s.len();
        }
        self.frames.get_mut(i)
    }

    /// The chain index ([`Vm::chain_len`]) of the current stack's bottom
    /// frame: a current-stack index plus this is a chain index.
    #[inline]
    pub(crate) fn chain_base(&self) -> usize {
        self.resumers.iter().map(FrameStack::len).sum()
    }

    /// Frame `i` of the chain ([`Vm::chain_len`]). Panics when out of
    /// range, as indexing `frames` did.
    pub fn chain_frame(&self, mut i: usize) -> &Frame {
        for s in &self.resumers {
            if i < s.len() {
                return &s[i];
            }
            i -= s.len();
        }
        &self.frames[i]
    }

    /// The chain indices ([`Vm::chain_len`]) of the bottom frames of the
    /// stacks above the root one, outermost first: where each running
    /// fiber's VM stack starts (`zend_fiber_execute`'s frame).
    #[must_use]
    pub fn fiber_stack_starts(&self) -> Vec<usize> {
        let mut at = 0;
        let mut out = Vec::with_capacity(self.resumers.len());
        for s in &self.resumers {
            at += s.len();
            out.push(at);
        }
        out
    }

    /// [`Vm::walk_frames`], mutably.
    #[inline]
    pub fn walk_frames_mut(&mut self) -> FrameWalkMut<'_> {
        fn stack(s: &mut FrameStack) -> std::iter::Rev<FrameIterMut<'_>> {
            s.iter_mut().rev()
        }
        self.frames.iter_mut().rev().chain(
            self.resumers
                .iter_mut()
                .rev()
                .flat_map(stack as fn(&mut FrameStack) -> std::iter::Rev<FrameIterMut<'_>>),
        )
    }

    /// [`Vm::root_frames`], mutably.
    #[inline(always)]
    #[allow(clippy::inline_always)] // as `root_frames`
    pub(crate) fn root_frames_mut(&mut self) -> &mut FrameStack {
        match self.resumers.first_mut() {
            Some(s) => s,
            None => &mut self.frames,
        }
    }

    /// The identity of the running frame (its address: frames never move
    /// while they live), for marks that must match only in the frame that
    /// set them. A depth would also match a frame of another fiber's stack
    /// at the same height after a switch.
    #[inline]
    pub(crate) fn frame_key(&self) -> usize {
        self.frames
            .last()
            .map_or(0, |f| std::ptr::from_ref(f) as usize)
    }

    /// Whether the running frame is on [`Vm::root_frames`] (no fiber runs).
    #[inline(always)]
    #[allow(clippy::inline_always)] // as `root_frames`
    pub(crate) fn root_is_current(&self) -> bool {
        self.resumers.is_empty()
    }

    pub(crate) fn sync_global_frames(&mut self) {
        let globals = self.globals.clone();
        let running = if self.root_is_current() {
            self.root_frames().len().saturating_sub(1)
        } else {
            self.root_frames().len()
        };
        for f in self
            .root_frames_mut()
            .iter_mut()
            .take(running)
            .take_while(|f| f.kind == FrameKind::Main || Rc::ptr_eq(&f.vars_store, &globals))
        {
            if f.symtab_attached {
                f.sync_from_symbol_table();
            }
        }
    }

    /// [`Vm::rebuild_symbol_table`] for the global symbol table (`&EG(symbol_table)`).
    pub fn rebuild_global_symbol_table(&mut self) -> Rc<RefCell<VarStore>> {
        self.attach_globals_symbol_table();
        self.globals.clone()
    }

    /// Makes writes that native code made to the symbol table `vars`
    /// visible to the compiled variables of every frame attached to it
    /// (php-src's attached tables hold `IS_INDIRECT` slots into the CVs).
    pub fn sync_symbol_table_writes(&mut self, vars: &Rc<RefCell<VarStore>>) {
        for f in self.walk_frames_mut() {
            if f.symtab_attached && Rc::ptr_eq(&f.vars_store, vars) {
                f.sync_from_symbol_table();
            }
        }
    }

    /// Whether the main script's frame is the newest frame of the global
    /// scope: no top-level `include` or `eval` runs above it (those frames
    /// share the global table and sit right above it, see
    /// [`Vm::sync_global_frames`]). Only then are the main frame's compiled
    /// variables the global variables' current values. php-src's symbol
    /// table points at the slots of the global-scope frame that is running
    /// (`zend_attach_symbol_table()` on entering an included file or an
    /// `eval`, `zend_detach_symbol_table()` on leaving it): while one runs,
    /// its variables are the current ones, mirrored into the table, and the
    /// main frame's are older until it resumes.
    #[inline]
    pub(crate) fn main_is_global_top(&self) -> bool {
        let root = self.root_frames();
        match root.pooled(1) {
            Some(f) if root.len() > 1 => {
                !std::ptr::eq(Rc::as_ptr(&f.vars_store), Rc::as_ptr(&self.globals))
            }
            _ => true,
        }
    }

    /// The index of the newest frame of the global scope: the main
    /// script's, or a top-level `include`/`eval` above it sharing the
    /// global table. Those frames form the bottom of the stack (see
    /// [`Vm::sync_global_frames`]). `None` when there is none.
    #[inline]
    pub(crate) fn global_scope_top(&self) -> Option<usize> {
        Self::scope_top_in(
            self.root_frames(),
            Rc::as_ptr(&self.globals),
            &self.global_top_hint,
        )
    }

    /// [`Vm::global_scope_top`] of `root`, the root stack.
    #[inline(always)]
    #[allow(clippy::inline_always)] // the `global` statement's fast path
    fn scope_top_in(
        root: &FrameStack,
        globals: *const RefCell<VarStore>,
        hint: &std::cell::Cell<usize>,
    ) -> Option<usize> {
        let global = |f: &Frame| {
            f.kind == FrameKind::Main || std::ptr::eq(Rc::as_ptr(&f.vars_store), globals)
        };
        // The global scope's frames are the bottom of the stack, so the
        // frame at `h` is the newest of them when it is one and the frame
        // above it (if any) is not: two tests for the last answer, where
        // the walk below set up an iterator and tested each frame.
        let h = hint.get();
        if root.get(h).is_some_and(global) && root.get(h + 1).is_none_or(|f| !global(f)) {
            return Some(h);
        }
        let top = root.iter().take_while(|f| global(f)).count().checked_sub(1);
        if let Some(t) = top {
            hint.set(t);
        }
        top
    }

    /// Attaches the global symbol table to the newest frame of the global
    /// scope ([`Vm::global_scope_top`]) if it is unattached, and syncs
    /// that frame's CV slots into `self.globals`, before the table is read
    /// or written by name.
    ///
    /// Only the newest one holds values the table may lack (a write of a
    /// fast path that is not mirrored): each frame below it synchronised
    /// its variables when it started the `include` or `eval` above it
    /// (`Vm::op_include`) and has not run since, so its compiled variables
    /// can only be older than the table. Copying the main frame's in here
    /// while a top-level `eval()` ran above it put the main script's old
    /// values back over the ones the `eval` had just written, which a
    /// function called from it then read through `$GLOBALS`.
    #[inline]
    pub(crate) fn attach_globals_symbol_table(&mut self) {
        let Some(top) = self.global_scope_top() else {
            return;
        };
        if let Some(f) = self.root_frames_mut().get_mut(top) {
            if !f.symtab_attached {
                f.attach_symbol_table();
            }
            f.sync_cvs_to_symtab();
        }
    }

    /// `ZEND_BIND_STATIC` of static variable `idx` into variable `cv` of
    /// the current frame once the variable was initialised (the op's
    /// branch that binds the stored reference and jumps over the
    /// initialiser: `Op::BindStatic`'s `skip`), without the generic arm's
    /// handle copies: the reference from the function's store
    /// (`UserFunction::statics`, or a closure's own, `Frame::statics`),
    /// bound as `Vm::cv_bind` binds it. The tape runs it in place
    /// (`exec/tape.rs`, `run_vm_op`). `false`, having changed nothing,
    /// when the slot is not initialised yet (or its store is in use): the
    /// generic op runs.
    #[inline(never)]
    pub(crate) fn bind_static_cached(&mut self, cv: u32, idx: u32) -> bool {
        let r = {
            let Some(f) = self.frames.last() else {
                return false;
            };
            let found = match (&f.statics, f.ufunc()) {
                (Some(s), _) => s
                    .try_borrow()
                    .ok()
                    .and_then(|b| b.get(idx as usize).cloned().flatten()),
                (None, Some(uf)) => uf
                    .statics
                    .try_borrow()
                    .ok()
                    .and_then(|b| b.get(idx as usize).cloned().flatten()),
                (None, None) => None,
            };
            let Some(r) = found else {
                return false;
            };
            r
        };
        self.cv_bind(cv, Value::Reference(r));
        true
    }

    /// `ZEND_BIND_GLOBAL` of `global $name` (`lit`, the name's literal in
    /// the running code) into compiled variable `cv` of a function frame,
    /// when its run-time cache slot is warm: the global slot the literal
    /// found last time (`Vm::global_slot_cache`, filled by
    /// `Vm::global_ref_lit`) still has that name and already holds a
    /// reference, and the global table is attached to the newest frame of
    /// the global scope ([`Vm::global_scope_top`], "the main frame" below:
    /// the main script's, or a top-level `include`/`eval`). The reference
    /// is bound as it is, as php-src binds `Z_REF_P` of the cached slot.
    ///
    /// The generic bind ([`Vm::attach_globals_symbol_table`]) first copies
    /// every compiled variable of the main frame into the global table,
    /// one comparison and possibly one store per variable on each
    /// `global` statement. Only this name's slot matters for the bind, and
    /// it is up to date when the main frame's own variable of that name
    /// is undefined (the copy skips it) or holds the same reference (the
    /// copy would change nothing); the other names stay as stale as the
    /// table is between any two generic accesses, each of which refreshes
    /// it first. `false`, nothing changed, otherwise: the generic bind
    /// runs.
    pub(crate) fn bind_global_cached(&mut self, cv: u32, lit: u32) -> bool {
        let r = {
            let Some(cur) = self.frames.last() else {
                return false;
            };
            let Some(lit_value @ Value::Str(name)) = cur.code.literals.get(lit as usize) else {
                return false;
            };
            let bytes = name.as_bytes();
            let addr = crate::place::global_slot_key(lit_value);
            let e = crate::place::global_slot_entry(addr);
            let (ca, ci) = self.global_slot_cache[e];
            if ca != addr {
                return false;
            }
            let idx = ci as usize;
            let Ok(st) = self.globals.try_borrow() else {
                return false;
            };
            // (`ZStr` equality: the same handle or in-word bits settle it
            // without the byte compare, a `memcmp` call each.)
            if st.names.get(idx).is_none_or(|n| n != name) {
                return false;
            }
            let Some(Some(Value::Reference(r))) = st.slots.get(idx) else {
                return false;
            };
            // Re-`global` of a variable already bound in this frame (a
            // `global` statement inside a loop): the cv's slot holds this
            // very reference, so there is nothing to re-bind. Without
            // this, every iteration released its own reference and bound a
            // fresh handle of the same slot.
            if matches!(
                cur.slots.cvs().get(cv as usize).and_then(CvSlot::get),
                Some(Value::Reference(m)) if PhpRef::ptr_eq(m, r)
            ) {
                return true;
            }
            // A slot that is a running frame's variable (`IS_INDIRECT`,
            // `Frame::claim_symtab`) has no copy in that frame to prove
            // unchanged: the frame's variable is the slot. Otherwise the
            // newest frame of the global scope may hold a newer value of
            // its own, which the generic bind would copy in first.
            if !st.slots.is_indirect(idx) {
                // (A `global` statement runs in a function: the global scope's
                // frame is below it, on the root stack.)
                if self.resumers.is_empty() && self.frames.len() < 2 {
                    return false;
                }
                // The frame the generic bind would synchronise, on the root
                // stack (by the fields: a borrow apart from `global_main_cv`).
                let root = self.resumers.first().unwrap_or(&self.frames);
                let Some(top) =
                    Self::scope_top_in(root, Rc::as_ptr(&self.globals), &self.global_top_hint)
                else {
                    return false;
                };
                let Some(main) = root.get(top) else {
                    return false;
                };
                // A `global` statement does not attach the main frame's
                // symbol table any more: the cold bind (`Vm::global_slot_lazy_ref`)
                // shares one reference between the global slot and main's
                // compiled variable, and the checks below prove that state
                // still holds. An attached frame (include/`eval`, or one
                // attached by an older path) keeps its own check.
                let attached = main.symtab_attached;
                if !Rc::ptr_eq(&main.vars_store, &self.globals)
                    || (attached
                        && !std::ptr::eq(symtab_map(&main.cold).1, Rc::as_ptr(&main.vars_store)))
                {
                    return false;
                }
                // The main frame's variable of this name, if it has one: the
                // one whose recorded slot is `idx` (none recorded: each
                // variable has the slot of its own number).
                //
                // A variable at another slot is found by its name: the slot
                // the table has under that name is `idx`, so the variable
                // recorded at `idx` is the one of that name, if any
                // (`OpArray::cv_named`, not a scan of the recorded slots).
                let names = &main.code.cv_names;
                let main_slots = symtab_map(&main.cold).0;
                let main_cv = if !attached {
                    // The unattached main frame's variable of this name, by
                    // its name: the table's slot under it is `idx`, and the
                    // frame's recorded slot list is not live until the
                    // attach (`Frame::with_vars` pre-records it, the map is
                    // checked at the attach). Remembered per cache entry for
                    // this main code; its name is compared below.
                    let entry = &mut self.global_main_cv[e];
                    if entry.0 == addr && std::ptr::eq(entry.1.as_ptr(), Rc::as_ptr(&main.code)) {
                        (entry.2 != NO_MAIN_CV).then_some(entry.2 as usize)
                    } else {
                        main_cv_miss(entry, addr, &main.code, bytes).map(|i| i as usize)
                    }
                } else if main_slots.is_empty() {
                    (idx < names.len()).then_some(idx)
                } else {
                    // The name's variable in this code, as found last time
                    // (`global_main_cv`), else by name.
                    let entry = &mut self.global_main_cv[e];
                    let cached = if entry.0 == addr
                        && std::ptr::eq(entry.1.as_ptr(), Rc::as_ptr(&main.code))
                    {
                        (entry.2 != NO_MAIN_CV).then_some(entry.2)
                    } else {
                        main_cv_miss(entry, addr, &main.code, bytes)
                    };
                    match cached {
                        Some(i)
                            if main_slots
                                .get(i as usize)
                                .is_some_and(|&s| s as usize == idx) =>
                        {
                            Some(i as usize)
                        }
                        // Recorded elsewhere: the generic bind.
                        Some(_) => return false,
                        None => None,
                    }
                };
                if let Some(i) = main_cv {
                    if names.get(i).is_none_or(|n| n != name) {
                        return false;
                    }
                    match main.slots.cvs().get(i).and_then(CvSlot::get) {
                        None => {}
                        Some(Value::Reference(m)) if PhpRef::ptr_eq(m, r) => {}
                        Some(_) => return false,
                    }
                }
            }
            r.clone()
        };
        // The commonest bind: a `global` statement at the top of a
        // function, into its undefined variable of a frame without a
        // symbol table: stored as it is (nothing to release, nothing to
        // mirror), without `cv_bind`'s generic store.
        if let Some(f) = self.frames.last_mut() {
            if !f.symtab_attached {
                if let Some(slot) = f.slots.cvs_mut().get_mut(cv as usize) {
                    if slot.get().is_none() {
                        // (`None` was there: nothing is dropped.)
                        std::mem::forget(slot.set(Some(Value::Reference(r))));
                        return true;
                    }
                }
            }
        }
        self.cv_bind(cv, Value::Reference(r));
        true
    }
}

#[cfg(test)]
mod tests {
    use super::{Frame, FrameKind};
    use crate::opcode::{Code, OpArray};
    use php_runtime::{Obj, PhpRef, Value, ZStr};
    use std::cell::RefCell;
    use std::rc::Rc;

    fn frame_with(names: &[&str]) -> Frame {
        let code = OpArray {
            cv_names: names.iter().map(|n| ZStr::from(*n)).collect(),
            ..OpArray::default()
        };
        Frame::new(Code::new(code), FrameKind::Function)
    }

    fn as_int(s: Option<&Value>) -> Option<i64> {
        match s {
            Some(Value::Int(i)) => Some(*i),
            _ => None,
        }
    }

    #[test]
    fn peek_cv_reads_slots_in_place_without_holding_a_borrow() {
        let mut f = frame_with(&["a", "b"]);
        f.slots.cvs[0].set(Some(Value::Int(7)));
        assert_eq!(f.peek_cv(0, as_int), Some(7));
        // Undefined.
        assert!(f.peek_cv(1, |s| s.is_none()));
    }

    #[test]
    fn detach_symbol_table_moves_values_back_into_the_cvs() {
        use php_runtime::ZArray;
        let mut f = frame_with(&["a", "b", "c"]);
        let arr = ZArray::from_values([Value::Int(1)]);
        f.slots.cvs[0].set(Some(Value::Array(arr.clone())));
        f.slots.cvs[1].set(Some(Value::Int(2)));
        f.attach_symbol_table();
        // Attached: the table holds a second handle of the array.
        assert_eq!(arr.refcount(), 3);
        // A write through the table (`write_place` on its slot) ...
        f.vars().borrow_mut().slots[1] = Some(Value::Int(5));
        // ... and a variable only the table has.
        let extra = f.vars().borrow_mut().find_or_add(b"extra");
        f.vars().borrow_mut().slots[extra as usize] = Some(Value::Int(9));
        f.detach_symbol_table();
        assert!(!f.symtab_attached);
        // The table's values moved into the CVs; it keeps no duplicate.
        assert_eq!(arr.refcount(), 2);
        assert_eq!(as_int(f.slots.cvs[1].get()), Some(5));
        assert!(f.slots.cvs[2].is_none());
        let st = f.vars().borrow();
        assert!(st.slots.iter().take(3).all(Option::is_none));
        assert!(matches!(st.slots[extra as usize], Some(Value::Int(9))));
        drop(st);
        // Detaching again is a no-op; attaching copies the CVs back in.
        f.detach_symbol_table();
        f.attach_symbol_table();
        assert!(matches!(f.vars().borrow().slots[1], Some(Value::Int(5))));
    }

    #[test]
    fn find_cv_uses_the_position_when_the_names_line_up() {
        let f = frame_with(&["a", "b"]);
        let mut st = f.vars().borrow_mut();
        assert_eq!(st.find_cv(1, b"b"), Some(1));
        // Not at that position: looked up by name.
        assert_eq!(st.find_cv(0, b"b"), Some(1));
        assert_eq!(st.find_cv(0, b"zz"), None);
        assert_eq!(st.find_or_add_cv(5, b"zz"), 2);
    }

    #[test]
    fn peek_cv_clones_share_the_string() {
        let mut f = frame_with(&["s"]);
        f.slots.cvs[0].set(Some(Value::Str(ZStr::from("abc"))));
        let v = f.peek_cv(0, |slot: Option<&Value>| slot.cloned());
        assert!(matches!(&v, Some(Value::Str(s)) if s.as_bytes() == b"abc"));
        // The slot still holds its value.
        assert!(f.peek_cv(0, |s| matches!(s, Some(Value::Str(_)))));
    }

    #[test]
    fn drop_pool_frees_released_frames_and_keeps_live_ones() {
        let empty = Code::new(OpArray::default());
        let mut stack = super::FrameStack::new();
        stack.push(frame_with(&["a"]));
        stack.push(frame_with(&["b"]));
        stack.push(frame_with(&["c"]));
        stack.release_top(&empty);
        stack.release_top(&empty);
        assert_eq!(stack.len(), 1);
        assert_eq!(stack.vec.len(), 3);
        let empty_vars = Rc::new(RefCell::new(super::VarStore::default()));
        stack.drop_pool(&empty_vars);
        assert_eq!(stack.len(), 1);
        assert_eq!(stack.vec.len(), 1);
        assert_eq!(stack.last().map(|f| f.code.cv_names.len()), Some(1));
        // Nothing pooled: nothing to free.
        stack.drop_pool(&empty_vars);
        assert_eq!(stack.vec.len(), 1);
    }

    #[test]
    fn clear_for_reuse_releases_every_value_and_keeps_slot_counts() {
        let mut f = frame_with(&["a", "b"]);
        let s = ZStr::from("a string held by the frame");
        f.slots.cvs[0].set(Some(Value::Str(s.clone())));
        f.slots.cvs[1].set(Some(Value::Int(3)));
        f.slots
            .edit_tmps_storage(|t| *t = vec![Value::Str(s.clone()), Value::Float(1.5)]);
        f.args.push(Some(Value::Str(s.clone())));
        f.magic_name = Some(s.clone());
        assert_eq!(s.refcount(), 5);
        let empty = Code::new(OpArray::default());
        f.clear_for_reuse(&empty);
        assert_eq!(s.refcount(), 1);
        assert_eq!(f.slots.cvs().len(), 2);
        assert!(f.slots.cvs().iter().all(super::CvSlot::is_none));
        assert_eq!(f.slots.tmps().len(), 2);
        assert!(f.slots.tmps().iter().all(|t| matches!(t, Value::Null)));
        assert!(f.args.is_empty());
        assert!(f.magic_name.is_none());
        assert!(Rc::ptr_eq(&f.code, &empty));
        // Recycling a recycled frame changes nothing.
        f.clear_for_reuse(&empty);
        assert_eq!(f.slots.cvs().len(), 2);
        assert!(Rc::ptr_eq(&f.code, &empty));
    }

    /// `release_returning` releases what `clear_for_reuse` does (it adds
    /// only the possible-root walk, which records nothing while the root
    /// buffer is protected, as in a fresh thread), and so does
    /// `release_top_returning` for the top frame, leaving the one below.
    #[test]
    fn release_returning_releases_like_clear_for_reuse() {
        let empty = Code::new(OpArray::default());
        let s = ZStr::from("a string held by the frame");
        let arr = php_runtime::ZArray::from_values(vec![Value::Int(1), Value::Str(s.clone())]);
        let mut f = frame_with(&["a", "b", "c"]);
        f.slots.cvs[0].set(Some(Value::Str(s.clone())));
        f.slots.cvs[1].set(Some(Value::Array(arr)));
        f.slots.cvs[2].set(Some(Value::Reference(PhpRef::new(Value::Int(2)))));
        f.slots
            .edit_tmps_storage(|t| *t = vec![Value::Str(s.clone())]);
        assert_eq!(s.refcount(), 4);
        f.release_returning(None, &empty);
        assert_eq!(s.refcount(), 1);
        assert_eq!(f.slots.cvs().len(), 3);
        assert!(f.slots.cvs().iter().all(super::CvSlot::is_none));
        assert!(f.slots.tmps().iter().all(|t| matches!(t, Value::Null)));
        assert!(Rc::ptr_eq(&f.code, &empty));

        let mut stack = super::FrameStack::new();
        let mut below = frame_with(&["x"]);
        below.slots.cvs[0].set(Some(Value::Str(s.clone())));
        stack.push(below);
        let mut top = frame_with(&["y"]);
        top.slots.cvs[0].set(Some(Value::Str(s.clone())));
        stack.push(top);
        assert_eq!(s.refcount(), 3);
        stack.release_top_returning(&empty);
        assert_eq!(stack.len(), 1);
        assert_eq!(s.refcount(), 2);
        assert!(stack.last().is_some_and(|f| f.slots.cvs[0].get().is_some()));
        stack.release_top_returning(&empty);
        assert_eq!(stack.len(), 0);
        assert_eq!(s.refcount(), 1);
        // Nothing live: nothing to release.
        stack.release_top_returning(&empty);
        assert_eq!(stack.len(), 0);
    }

    /// `release_cv` releases one handle of each kind: the shared ones keep
    /// their value with one count less, the last ones free it.
    #[test]
    fn release_cv_releases_shared_and_last_handles() {
        let s = ZStr::from("a string held twice, not interned");
        super::release_cv(Value::Str(s.clone()));
        assert_eq!(s.refcount(), 1);
        let a = php_runtime::ZArray::from_values(vec![Value::Str(s.clone())]);
        assert_eq!(s.refcount(), 2);
        super::release_cv(Value::Array(a.clone()));
        assert_eq!(a.refcount(), 1);
        super::release_cv(Value::Array(a));
        assert_eq!(s.refcount(), 1);
        let r = PhpRef::new(Value::Str(s.clone()));
        super::release_cv(Value::Reference(r.clone()));
        assert_eq!(r.refcount(), 1);
        super::release_cv(Value::Reference(r));
        assert_eq!(s.refcount(), 1);
        let o = Obj::dummy("C");
        let w = o.clone();
        super::release_cv(Value::Object(o));
        assert_eq!(w.refcount(), 1);
        for v in [
            Value::Null,
            Value::Bool(true),
            Value::Int(3),
            Value::Float(0.5),
        ] {
            super::release_cv(v);
        }
    }

    fn user_function(code: Rc<Code>) -> Rc<crate::func::UserFunction> {
        Rc::new(crate::func::UserFunction {
            name: ZStr::from("f"),
            params: Rc::default(),
            required: 0,
            return_type: None,
            flags: 0,
            code,
            line_start: 1,
            line_end: 1,
            doc_comment: None,
            statics: std::cell::RefCell::new(Vec::new()),
            uses: Vec::new(),
            class_name: None,
            attributes: Vec::new(),
            hook_prop: None,
            call_shape: crate::func::CallShape::default(),
        })
    }

    /// `release_direct` marks the frame ready for the next call of the same
    /// function (`calls::ready_frame` then sets nothing up), in exactly
    /// the state `is_released_for` describes; any other readying or
    /// release clears the mark.
    #[test]
    fn release_direct_marks_the_frame_ready_for_the_same_function() {
        let empty = Code::new(OpArray::default());
        let code = Code::new(OpArray::default());
        let uf = user_function(code.clone());
        let other = user_function(Code::new(OpArray::default()));
        let mut f = Frame::new_pooled(empty.clone());
        f.reinit_for_call(&code, FrameKind::Function);
        drop(f.set_func(Some(crate::func::Func::User(uf.clone()))));
        assert!(!f.released_direct());
        // Only a frame the tape's protocol entered is released directly.
        assert!(!f.release_direct());
        assert!(!f.released_direct());
        f.set_direct(true);
        f.set_direct_argc(1);
        f.ret = super::RetTarget::Tmp(0);
        f.ip = 3;
        assert!(f.release_direct());
        assert!(f.released_direct());
        assert!(f.is_released_for(&uf));
        assert!(!f.is_released_for(&other));
        f.reinit_same_call(&code, FrameKind::Function);
        assert!(!f.released_direct());
        f.set_direct(true);
        assert!(f.release_direct());
        assert!(f.released_direct());
        f.reinit_for_call(&code, FrameKind::Function);
        assert!(!f.released_direct());
        f.set_direct(true);
        assert!(f.release_direct());
        f.clear_for_reuse(&empty);
        assert!(!f.released_direct());
        f.reinit_for_call(&code, FrameKind::Function);
        drop(f.set_func(Some(crate::func::Func::User(uf.clone()))));
        f.set_direct(true);
        assert!(f.release_direct());
        f.reinit_for_builtin(&empty);
        assert!(!f.released_direct());
    }

    /// `release_returning` of a directly entered frame releases every
    /// variable in one pass (scalars, a string, a shared array, a shared
    /// reference, each released to its other holders' count), the
    /// temporaries and the extra arguments, and leaves the frame in the
    /// state `release_direct` leaves (`is_released_for`).
    #[test]
    fn release_returning_releases_a_direct_frame_in_one_pass() {
        let empty = Code::new(OpArray::default());
        let code = crate::opcode::Code::new(OpArray {
            cv_names: ["i", "f", "s", "a", "r", "u"]
                .iter()
                .map(|n| ZStr::from(*n))
                .collect(),
            num_tmps: 1,
            ..OpArray::default()
        });
        let uf = user_function(code.clone());
        let mut f = Frame::new_pooled(empty.clone());
        f.reinit_for_call(&code, FrameKind::Function);
        drop(f.set_func(Some(crate::func::Func::User(uf.clone()))));
        f.set_direct(true);
        f.set_direct_argc(3);
        f.ret = super::RetTarget::Tmp(0);
        f.ip = 4;
        let s = ZStr::from("a string held by the frame");
        let arr = php_runtime::ZArray::from_values(vec![Value::Int(1), Value::Str(s.clone())]);
        let held = Value::Array(arr);
        let r = PhpRef::new(Value::Int(2));
        f.slots.cvs[0].set(Some(Value::Int(7)));
        f.slots.cvs[1].set(Some(Value::Float(1.5)));
        f.slots.cvs[2].set(Some(Value::Str(s.clone())));
        f.slots.cvs[3].set(Some(held.clone()));
        f.slots.cvs[4].set(Some(Value::Reference(r.clone())));
        f.slots.tmps[0] = Value::Str(s.clone());
        f.args.push(Some(Value::Str(s.clone())));
        assert_eq!(s.refcount(), 5);
        assert_eq!(r.refcount(), 2);
        f.release_returning(None, &empty);
        assert_eq!(s.refcount(), 2, "the array keeps its element");
        assert_eq!(r.refcount(), 1);
        assert!(matches!(&held, Value::Array(a) if a.refcount() == 1));
        assert!(f.slots.cvs().iter().all(super::CvSlot::is_none));
        assert!(f.slots.tmps().iter().all(Value::is_null));
        assert!(f.args.is_empty());
        assert!(f.released_direct());
        assert!(f.is_released_for(&uf));
        drop(held);
        assert_eq!(s.refcount(), 1);
    }

    /// A frame a prepared call readied and never entered (the call turned
    /// back into a pending one) is marked released for that function when
    /// it keeps the function; with anything the readying left behind, or a
    /// function nothing else holds, it is released in full.
    #[test]
    fn release_unentered_marks_a_readied_frame_released_for_its_function() {
        let empty = Code::new(OpArray::default());
        let code = crate::opcode::Code::new(OpArray {
            cv_names: vec![ZStr::from("a"), ZStr::from("b")],
            num_tmps: 2,
            ..OpArray::default()
        });
        let uf = user_function(code.clone());
        let mut f = Frame::new_pooled(empty.clone());
        f.reinit_for_call(&code, FrameKind::Function);
        drop(f.set_func(Some(crate::func::Func::User(uf.clone()))));
        // An argument sent, then taken back by the turned-back call.
        f.slots.cvs[0].set(Some(Value::Int(1)));
        drop(f.slots.cvs[0].as_mut().take());
        f.release_unentered(&empty);
        assert!(f.released_direct());
        assert!(f.is_released_for(&uf));
        // A frame that went further than readying (a result target set):
        // the full release.
        f.reinit_same_call(&code, FrameKind::Function);
        f.ret = super::RetTarget::Tmp(1);
        let s = ZStr::from("held");
        f.slots.tmps[1] = Value::Str(s.clone());
        f.release_unentered(&empty);
        assert!(!f.released_direct());
        assert_eq!(f.ret, super::RetTarget::Discard);
        assert_eq!(s.refcount(), 1);
        // A function only the frame holds is let go.
        f.reinit_same_call(&code, FrameKind::Function);
        drop(uf);
        f.release_unentered(&empty);
        assert!(!f.released_direct());
        assert!(f.ufunc().is_none() && f.func.is_none());
        assert!(Rc::ptr_eq(&f.code, &empty));
    }

    #[test]
    fn clear_for_reuse_keeps_the_handles_of_a_function_held_elsewhere() {
        let empty = Code::new(OpArray::default());
        let code = Code::new(OpArray::default());
        let uf = user_function(code.clone());
        let mut f = Frame::new_pooled(empty.clone());
        f.reinit_for_call(&code, FrameKind::Function);
        drop(f.set_func(Some(crate::func::Func::User(uf.clone()))));
        f.clear_for_reuse(&empty);
        // Held by `uf` too: the frame keeps the function (one handle)
        // and its code.
        assert!(f.ufunc().is_some_and(|u| Rc::ptr_eq(u, &uf)));
        assert!(Rc::ptr_eq(&f.code, &code));
        assert_eq!(Rc::strong_count(&uf), 2);
        // Calling it again in the slot replaces nothing.
        f.reinit_same_call(&code, FrameKind::Function);
        assert!(Rc::ptr_eq(&f.code, &code));
        // Held by nothing else: the frame lets it go.
        drop(uf);
        f.clear_for_reuse(&empty);
        assert!(f.func.is_none() && f.ufunc().is_none());
        assert!(Rc::ptr_eq(&f.code, &empty));
        assert_eq!(Rc::strong_count(&code), 1);
    }

    #[test]
    fn a_kept_function_keeps_its_shared_names_and_another_code_replaces_them() {
        let empty = Code::new(OpArray::default());
        let named = |n: &str| {
            crate::opcode::Code::new(OpArray {
                cv_names: vec![ZStr::from(n)],
                ..OpArray::default()
            })
        };
        let code = named("a");
        let uf = user_function(code.clone());
        let mut f = Frame::new_pooled(empty.clone());
        f.reinit_for_call(&code, FrameKind::Function);
        drop(f.set_func(Some(crate::func::Func::User(uf.clone()))));
        // `code`, `uf.code` and `f.code`: the names are shared only by a
        // symbol table's attach.
        assert_eq!(Rc::strong_count(&code), 3);
        f.attach_symbol_table();
        assert_eq!(Rc::strong_count(&code), 4);
        f.clear_for_reuse(&empty);
        assert_eq!(Rc::strong_count(&code), 4);
        // The same function again: nothing to share anew.
        f.reinit_for_call(&code, FrameKind::Function);
        assert_eq!(Rc::strong_count(&code), 4);
        f.clear_for_reuse(&empty);
        // Another function of the same shape: its own names.
        let other = named("b");
        f.reinit_same_call(&other, FrameKind::Function);
        f.slots.cvs[0].set(Some(Value::Int(7)));
        f.attach_symbol_table();
        assert_eq!(
            f.vars().borrow().names.first().map(ZStr::as_bytes),
            Some(&b"b"[..])
        );
        assert_eq!(Rc::strong_count(&code), 2);
    }

    #[test]
    fn argument_records_are_lent_whole_and_the_pool_keeps_eight() {
        let code = Code::new(OpArray::default());
        let mut bufs = super::CallBufs::prewarmed(&code);
        let prewarmed = bufs.args_pool.len();
        assert_eq!(prewarmed, 4);
        // Calls nested ten deep: the prewarmed records, then new ones.
        let mut held: Vec<_> = (0..10).map(|_| bufs.take_args()).collect();
        assert!(bufs.args_pool.is_empty());
        for a in &held {
            assert!(a.values.is_empty() && a.values.capacity() >= 8);
            assert!(a.passed.is_empty() && a.passed.capacity() >= 8);
        }
        // Back in the reverse order; the pool keeps eight.
        while let Some(a) = held.pop() {
            bufs.put_args(a);
        }
        assert_eq!(bufs.args_pool.len(), super::ARGS_POOL);
        // A record goes back with the capacity it has.
        let mut a = bufs.take_args();
        a.values.push(Value::Int(1));
        a.passed.push(true);
        a.release_in_place();
        let ptr = a.values.as_ptr();
        bufs.put_args(a);
        assert_eq!(bufs.take_args().values.as_ptr(), ptr);
    }

    #[test]
    fn lent_call_buffers_go_home_and_nested_calls_take_pooled_ones() {
        let code = Code::new(OpArray::default());
        let mut bufs = super::CallBufs::prewarmed(&code);
        let pooled = bufs.values.len();
        // The first call borrows the lent pair.
        let outer = bufs.take_values();
        let outer_flags = bufs.take_passed();
        assert_eq!(outer.capacity(), 8);
        assert_eq!(bufs.lent_values.capacity(), 0);
        assert_eq!(bufs.values.len(), pooled);
        // A builtin called meanwhile (a callback's) takes a pooled pair.
        let inner = bufs.take_values();
        let inner_flags = bufs.take_passed();
        assert_eq!(bufs.values.len(), pooled - 1);
        assert_eq!(bufs.passed.len(), pooled - 1);
        // The inner one returns first, and goes home; the outer one then
        // finds home taken and goes to the pool.
        bufs.put_values(inner);
        bufs.put_passed(inner_flags);
        assert_eq!(bufs.lent_values.capacity(), 8);
        bufs.put_values(outer);
        bufs.put_passed(outer_flags);
        assert_eq!(bufs.values.len(), pooled);
        assert_eq!(bufs.passed.len(), pooled);
        // A vector a handler swapped for an empty one is not kept.
        let kept = bufs.take_values();
        bufs.put_values(Vec::new());
        assert_eq!(bufs.lent_values.capacity(), 0);
        assert_eq!(bufs.take_values().capacity(), 8);
        drop(kept);
        // Flags come back cleared.
        let mut flags = bufs.take_passed();
        flags.extend([true, false]);
        bufs.put_passed(flags);
        assert!(bufs.take_passed().is_empty());
    }

    #[test]
    fn clear_native_args_releases_every_argument_front_to_back() {
        let s = ZStr::from("a sent string");
        // (Not `ZArray::new()`: the empty array is one shared table, which
        // has a holder of its own.)
        let a = php_runtime::ZArray::from_values([Value::Int(1)]);
        let held = a.clone();
        let mut args = Vec::with_capacity(8);
        args.push(Some(Value::Str(s.clone())));
        args.push(Some(Value::Array(held)));
        args.push(Some(Value::Int(4)));
        args.push(None);
        assert_eq!(a.refcount(), 2);
        super::clear_native_args(&mut args);
        assert!(args.is_empty());
        assert_eq!(args.capacity(), 8);
        assert_eq!(s.refcount(), 1);
        assert_eq!(a.refcount(), 1);
        // The last handle of an array is released too.
        args.push(Some(Value::Array(php_runtime::ZArray::new())));
        super::clear_native_args(&mut args);
        assert!(args.is_empty());
    }

    #[test]
    fn clear_arg_buffer_releases_extra_arguments_and_keeps_the_capacity() {
        let s = ZStr::from("an extra argument");
        let mut args = Vec::with_capacity(8);
        args.push(None);
        args.push(Some(Value::Str(s.clone())));
        args.push(Some(Value::Int(4)));
        assert_eq!(s.refcount(), 2);
        super::clear_arg_buffer(&mut args);
        assert!(args.is_empty());
        assert_eq!(args.capacity(), 8);
        assert_eq!(s.refcount(), 1);
        // An oversized buffer is let go.
        let mut big: Vec<Option<Value>> = Vec::with_capacity(512);
        big.push(None);
        super::clear_arg_buffer(&mut big);
        assert!(big.is_empty());
        assert_eq!(big.capacity(), 0);
    }

    #[test]
    fn frame_stack_reuses_frames_in_place() {
        let code = Code::new(OpArray::default());
        let mut stack = super::FrameStack::new();
        let idx0 = stack.push_in_place(&code, FrameKind::Function);
        assert_eq!(idx0, 0);
        assert_eq!(stack.len(), 1);
        stack.release_top(&code);
        assert_eq!(stack.len(), 0);
        let idx1 = stack.push_in_place(&code, FrameKind::Function);
        assert_eq!(idx1, 0);
        assert_eq!(stack.len(), 1);
    }

    #[test]
    fn builtin_frames_reuse_pooled_frames_and_keep_the_pool_above() {
        let empty = Code::new(OpArray::default());
        let empty_vars = Rc::new(RefCell::new(super::VarStore::default()));
        let code = crate::opcode::Code::new(OpArray {
            cv_names: vec![ZStr::from("a"), ZStr::from("b")],
            num_tmps: 3,
            ..OpArray::default()
        });
        let mut stack = super::FrameStack::new();
        stack.push_in_place(&code, FrameKind::Function);
        stack.push_in_place(&code, FrameKind::Function);
        stack.release_top(&empty);
        stack.release_top(&empty);
        assert_eq!(stack.vec.len(), 2);
        let held = ZStr::from("this");
        {
            let f = stack.push_builtin(&empty, &empty_vars);
            assert_eq!(f.kind, FrameKind::Builtin);
            assert!(f.slots.cvs().is_empty() && f.slots.tmps().is_empty());
            assert!(Rc::ptr_eq(&f.code, &empty));
            assert!(f.ufunc().is_none());
            f.args.push(Some(Value::Str(held.clone())));
        }
        assert_eq!(stack.len(), 1);
        stack.release_builtin_top(&empty, &empty_vars);
        assert_eq!(stack.len(), 0);
        assert_eq!(held.refcount(), 1);
        // The pooled frame above the builtin's is still there.
        assert_eq!(stack.vec.len(), 2);
        assert_eq!(stack.vec[1].slots.cvs().len(), 2);
        // A user call in the builtin's frame gets the right slots back.
        let idx = stack.push_in_place(&code, FrameKind::Function);
        assert_eq!(idx, 0);
        assert_eq!(stack.vec[0].slots.cvs().len(), 2);
        assert_eq!(stack.vec[0].slots.tmps().len(), 3);
    }

    #[test]
    fn a_frame_released_by_a_builtin_gets_its_own_variable_store() {
        let empty = Code::new(OpArray::default());
        let empty_vars = Rc::new(RefCell::new(super::VarStore::default()));
        let mut stack = super::FrameStack::new();
        // A fresh builtin frame shares `empty_vars`.
        assert!(Rc::ptr_eq(
            stack.push_builtin(&empty, &empty_vars).vars(),
            &empty_vars
        ));
        stack.release_builtin_top(&empty, &empty_vars);
        assert!(Rc::ptr_eq(&stack.vec[0].vars_store, &empty_vars));
        // A function without variables or temporaries passes the size
        // checks of `push_in_place` and must not write into the shared store.
        let code = Code::new(OpArray::default());
        stack.push_in_place(&code, FrameKind::Function);
        assert!(!Rc::ptr_eq(&stack.vec[0].vars_store, &empty_vars));
        assert_eq!(Rc::strong_count(&stack.vec[0].vars_store), 1);
    }

    #[test]
    fn drop_pool_gives_back_what_a_live_builtin_frame_kept() {
        let empty = Code::new(OpArray::default());
        let empty_vars = Rc::new(RefCell::new(super::VarStore::default()));
        let code = crate::opcode::Code::new(OpArray {
            cv_names: vec![ZStr::from("a")],
            num_tmps: 2,
            ..OpArray::default()
        });
        let mut stack = super::FrameStack::new();
        stack.push_in_place(&code, FrameKind::Function);
        stack.release_top(&empty);
        stack.push_builtin(&empty, &empty_vars);
        assert!(stack.vec[0].slots.tmps.capacity() > 0);
        stack.drop_pool(&empty_vars);
        let f = &stack.vec[0];
        assert_eq!(f.slots.tmps.capacity(), 0);
        assert_eq!(f.slots.cvs.capacity(), 0);
        assert!(Rc::ptr_eq(&f.vars_store, &empty_vars));
    }

    #[test]
    fn move_last_frame_transfers_ownership_once() {
        let code = Code::new(OpArray::default());
        let mut pool = vec![
            Frame::new_pooled(code.clone()),
            Frame::new_pooled(code.clone()),
        ];
        let mut stack: Vec<Frame> = Vec::new();
        let held = ZStr::from("held by the moved frame");
        pool[1]
            .slots
            .edit_tmps_storage(|t| t.push(Value::Str(held.clone())));
        pool[1].ip = 7;
        // The op array: this handle plus one per frame.
        assert_eq!(Rc::strong_count(&code), 3);
        assert!(super::move_last_frame(&mut pool, &mut stack));
        assert_eq!((pool.len(), stack.len()), (1, 1));
        assert_eq!(stack[0].ip, 7);
        assert!(
            matches!(stack[0].slots.tmps(), [Value::Str(s)] if s.as_bytes() == held.as_bytes())
        );
        // Moved, not copied: one frame holds the string and the code.
        assert_eq!(held.refcount(), 2);
        assert_eq!(Rc::strong_count(&code), 3);
        // And back.
        assert!(super::move_last_frame(&mut stack, &mut pool));
        assert_eq!((pool.len(), stack.len()), (2, 0));
        assert_eq!(pool[1].ip, 7);
        assert_eq!(held.refcount(), 2);
        // An empty source moves nothing.
        assert!(!super::move_last_frame(&mut stack, &mut pool));
        assert_eq!((pool.len(), stack.len()), (2, 0));
        drop(pool);
        assert_eq!(held.refcount(), 1);
        assert_eq!(Rc::strong_count(&code), 1);
    }

    #[test]
    fn refill_with_reuses_the_buffer_and_fills_exactly_n() {
        let mut v: Vec<Value> = Vec::with_capacity(8);
        v.push(Value::Int(1));
        let p = v.as_ptr();
        super::refill_with(&mut v, 3, || Value::Null);
        assert_eq!(v.len(), 3);
        assert!(v.iter().all(Value::is_null));
        assert_eq!(v.as_ptr(), p);
        super::refill_with(&mut v, 0, || Value::Null);
        assert!(v.is_empty());
        assert_eq!(v.capacity(), 8);
        super::refill_with(&mut v, 20, || Value::Int(2));
        assert_eq!(v.len(), 20);
        assert!(v.iter().all(|x| matches!(x, Value::Int(2))));
    }

    /// Two functions of different shapes alternating in one pooled frame
    /// (the next call at a depth calling another function): each entry
    /// cuts or grows the slot vectors to the code's counts, keeps their
    /// buffers, and finds every slot released; the variable names follow
    /// the code that attaches a table.
    #[test]
    fn reinit_for_call_fits_the_slots_of_alternating_functions() {
        let empty = Code::new(OpArray::default());
        let big = crate::opcode::Code::new(OpArray {
            cv_names: ["a", "b", "c", "d"].map(ZStr::from).to_vec(),
            num_tmps: 6,
            num_iters: 2,
            num_finally: 1,
            ..OpArray::default()
        });
        let small = crate::opcode::Code::new(OpArray {
            cv_names: vec![ZStr::from("x")],
            num_tmps: 2,
            ..OpArray::default()
        });
        let mut f = Frame::new_pooled(empty.clone());
        for round in 0..3 {
            f.reinit_for_call(&big, FrameKind::Function);
            assert_eq!(
                (
                    f.slots.cvs().len(),
                    f.slots.tmps().len(),
                    f.iters.len(),
                    f.fins.len()
                ),
                (4, 6, 2, 1)
            );
            assert!(f.slots_released());
            let tmps_at = f.slots.tmps.as_ptr();
            let s = ZStr::from(format!("v{round}").as_str());
            f.slots.tmps[5] = Value::Str(s.clone());
            f.slots.cvs[3].set(Some(Value::Str(s.clone())));
            f.attach_symbol_table();
            assert_eq!(
                f.vars()
                    .borrow()
                    .names
                    .iter()
                    .map(ZStr::as_bytes)
                    .collect::<Vec<_>>(),
                [&b"a"[..], b"b", b"c", b"d"]
            );
            f.clear_for_reuse(&empty);
            assert_eq!(s.refcount(), 1);
            assert!(f.slots_released());
            f.reinit_for_call(&small, FrameKind::Function);
            assert_eq!(
                (
                    f.slots.cvs().len(),
                    f.slots.tmps().len(),
                    f.iters.len(),
                    f.fins.len()
                ),
                (1, 2, 0, 0)
            );
            assert_eq!(f.slots.tmps.as_ptr(), tmps_at);
            assert!(f.slots_released());
            assert!(Rc::ptr_eq(&f.code, &small));
            {
                let vars = f.vars().borrow();
                assert!(vars.slots.is_empty() && vars.names.is_empty());
            }
            f.slots.cvs[0].set(Some(Value::Int(round)));
            f.attach_symbol_table();
            {
                let vars = f.vars().borrow();
                assert_eq!(vars.names.len(), 1);
                assert_eq!(vars.slots.len(), 1);
                assert!(matches!(vars.slots[0], Some(Value::Int(r)) if r == round));
            }
            f.clear_for_reuse(&empty);
        }
    }

    /// `ready_released_for` readies a frame the direct release of one
    /// function's call left for another function: the slot vectors fitted,
    /// the store without the previous code's names and slots, the code and
    /// both handles exchanged, the other function's handles released; the
    /// frame is then as that function's own release leaves it.
    /// A changed callee's readying borrows its code from the function
    /// (stage 3.2): the code's count does not move, a change of `func`
    /// makes the code owned again before the function can go, and a frame
    /// dropped with a borrowed code releases nothing of it.
    #[test]
    fn borrowed_code_follows_the_function() {
        let empty = Code::new(OpArray::default());
        let code_a = Code::new(OpArray::default());
        let code_b = Code::new(OpArray::default());
        let ua = user_function(code_a.clone());
        let ub = user_function(code_b.clone());
        let mut f = Frame::new_pooled(empty.clone());
        f.reinit_for_call(&code_a, FrameKind::Function);
        drop(f.set_func(Some(crate::func::Func::User(ua.clone()))));
        f.set_direct(true);
        assert!(f.release_direct());
        let (a0, b0) = (Rc::strong_count(&code_a), Rc::strong_count(&code_b));
        assert!(f.ready_released_for(&ub));
        assert!(Rc::ptr_eq(&f.code, &code_b));
        // The code is borrowed: only the frame's old code was released.
        assert_eq!(Rc::strong_count(&code_b), b0);
        assert_eq!(Rc::strong_count(&code_a), a0 - 1);
        // `func` changes otherwise: the code becomes the frame's own.
        drop(f.set_func(None));
        assert_eq!(Rc::strong_count(&code_b), b0 + 1);
        drop(ub);
        assert!(Rc::ptr_eq(&f.code, &code_b));
        // Borrowed again from a function that is dropped with the frame.
        let uc = user_function(code_b.clone());
        f.set_direct(false);
        f.set_released_direct(true);
        let before = Rc::strong_count(&code_b);
        assert!(f.ready_released_for(&uc));
        assert_eq!(Rc::strong_count(&code_b), before - 1);
        drop(uc);
        drop(f);
        assert_eq!(Rc::strong_count(&code_b), before - 2);
        drop(ua);
        assert_eq!(Rc::strong_count(&code_a), 1);
    }

    #[test]
    fn ready_released_for_readies_a_frame_for_another_function() {
        let empty = Code::new(OpArray::default());
        let big = crate::opcode::Code::new(OpArray {
            cv_names: ["a", "b", "c"].map(ZStr::from).to_vec(),
            num_tmps: 5,
            num_iters: 1,
            num_finally: 1,
            ..OpArray::default()
        });
        let small = crate::opcode::Code::new(OpArray {
            cv_names: vec![ZStr::from("x")],
            num_tmps: 2,
            ..OpArray::default()
        });
        let ubig = user_function(big.clone());
        let usmall = user_function(small.clone());
        let mut f = Frame::new_pooled(empty.clone());
        // A symbol table attached by an earlier call leaves the store
        // sharing the code's names.
        f.reinit_for_call(&big, FrameKind::Function);
        f.slots.cvs[0].set(Some(Value::Int(1)));
        f.attach_symbol_table();
        f.clear_for_reuse(&empty);
        f.reinit_for_call(&big, FrameKind::Function);
        drop(f.set_func(Some(crate::func::Func::User(ubig.clone()))));
        f.set_direct(true);
        assert!(f.release_direct());
        assert!(f.released_direct() && f.is_released_for(&ubig));
        let big_count = Rc::strong_count(&ubig);
        for _ in 0..2 {
            assert!(f.ready_released_for(&usmall));
            assert!(!f.released_direct());
            assert!(f.is_released_for(&usmall));
            assert_eq!(
                (
                    f.slots.cvs().len(),
                    f.slots.tmps().len(),
                    f.iters.len(),
                    f.fins.len()
                ),
                (1, 2, 0, 0)
            );
            assert_eq!(Rc::strong_count(&ubig), big_count - 1);
            {
                let vars = f.vars().borrow();
                assert!(vars.slots.is_empty() && vars.names.is_empty());
            }
            f.slots.cvs[0].set(Some(Value::Int(2)));
            f.set_direct(true);
            assert!(f.release_direct());
            assert!(f.ready_released_for(&ubig));
            assert!(f.is_released_for(&ubig));
            assert_eq!(
                (
                    f.slots.cvs().len(),
                    f.slots.tmps().len(),
                    f.iters.len(),
                    f.fins.len()
                ),
                (3, 5, 1, 1)
            );
            f.set_direct(true);
            assert!(f.release_direct());
        }
        // A shared store is left to the general readying. (Shared as the
        // VM shares one: through `vars()`, which marks it used.)
        let shared = f.vars().clone();
        assert!(!f.ready_released_for(&usmall));
        assert!(f.released_direct() && f.is_released_for(&ubig));
        drop(shared);
    }

    #[test]
    fn reinit_for_call_leaves_the_compiled_variables_to_the_caller() {
        let empty = Code::new(OpArray::default());
        let code = crate::opcode::Code::new(OpArray {
            cv_names: vec![ZStr::from("a"), ZStr::from("b")],
            num_tmps: 3,
            num_iters: 1,
            num_finally: 1,
            ..OpArray::default()
        });
        let mut f = Frame::new_pooled(empty.clone());
        f.reinit_for_call(&code, FrameKind::Function);
        assert_eq!(f.slots.tmps().len(), 3);
        assert_eq!(f.iters.len(), 1);
        assert_eq!(f.fins.len(), 1);
        assert_eq!(f.kind, FrameKind::Function);
        assert!(Rc::ptr_eq(&f.code, &code));
        {
            // The names wait for a symbol table's attach.
            let vars = f.vars().borrow();
            assert!(vars.slots.is_empty());
            assert!(vars.names.is_empty());
        }
        f.attach_symbol_table();
        assert_eq!(f.vars().borrow().names.len(), 2);
        // `reinit_for_user` fills them as undefined.
        f.clear_for_pool(&empty);
        f.reinit_for_user(code.clone(), FrameKind::Function);
        let vars = f.vars().borrow();
        assert_eq!(vars.slots.len(), 2);
        assert!(vars.slots.iter().all(Option::is_none));
    }

    #[test]
    fn clear_for_pool_releases_every_handle() {
        let empty = Code::new(OpArray::default());
        let code = crate::opcode::Code::new(OpArray {
            cv_names: vec![ZStr::from("a")],
            num_tmps: 1,
            ..OpArray::default()
        });
        let mut f = Frame::new_pooled(empty.clone());
        f.reinit_for_user(code.clone(), FrameKind::Function);
        // Longer than 7 bytes: a counted block (a shorter string is kept in
        // its handle and has no count to watch).
        let s = ZStr::from("a counted value");
        f.vars().borrow_mut().slots[0] = Some(Value::Str(s.clone()));
        f.slots.tmps[0] = Value::Str(s.clone());
        f.args.push(Some(Value::Str(s.clone())));
        f.cold_mut()
            .named
            .push((ZStr::from("n"), Value::Str(s.clone())));
        f.ip = 5;
        f.ret = super::RetTarget::Tmp(2);
        f.set_caller_strict(true);
        assert_eq!(s.refcount(), 5);
        f.clear_for_pool(&empty);
        assert_eq!(s.refcount(), 1);
        assert_eq!(Rc::strong_count(&code), 1);
        assert!(Rc::ptr_eq(&f.code, &empty));
        assert_eq!(f.ip, 0);
        assert_eq!(f.ret, super::RetTarget::Discard);
        assert!(!f.caller_strict());
        assert!(f.slots.tmps().is_empty() && f.args.is_empty() && f.named().is_empty());
        assert!(f.vars().borrow().slots.is_empty());
    }
}

/// The property guards in effect: php-src's `zend_get_property_guard`
/// (`Zend/zend_object_handlers.c`), which keeps, per object, a flag word
/// for the name of a magic access in progress (`IN_GET`, `IN_SET`,
/// `IN_ISSET`, `IN_UNSET`) and a table only when several names are in
/// flight, plus the `IS_PROP_REINITABLE` state of a readonly property
/// during `__clone()`. Here one list holds (object handle, property name,
/// kind) for every guard in effect, innermost last: a magic access pushes
/// its guard and removes it when the method returns, and only the
/// accesses in progress are on it (a handful at most), so a push, a
/// compare of the handle and kind first, and a removal from the end cost
/// a few instructions where a hash set hashed the name twice.
#[derive(Debug, Default)]
pub struct PropGuards {
    /// The guards in effect, innermost last.
    active: Vec<(u32, ZStr, u8)>,
}

impl PropGuards {
    /// Whether no guard is in effect.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.active.is_empty()
    }

    /// Whether the guard `kind` of `name` on the object `handle` is in
    /// effect.
    #[inline]
    #[must_use]
    pub fn contains(&self, handle: u32, name: &ZStr, kind: u8) -> bool {
        self.active
            .iter()
            .any(|(h, n, k)| *h == handle && *k == kind && n.as_bytes() == name.as_bytes())
    }

    /// Puts the guard `kind` of `name` on the object `handle` in effect.
    #[inline]
    pub fn insert(&mut self, handle: u32, name: ZStr, kind: u8) {
        self.active.push((handle, name, kind));
    }

    /// Ends the innermost guard `kind` of `name` on the object `handle`
    /// (the last one put in effect: magic accesses nest, and a fiber
    /// suspended inside one may end it out of order). Nothing when none is
    /// in effect.
    #[inline]
    pub fn remove(&mut self, handle: u32, name: &ZStr, kind: u8) {
        if let Some(i) = self
            .active
            .iter()
            .rposition(|(h, n, k)| *h == handle && *k == kind && n.as_bytes() == name.as_bytes())
        {
            self.active.remove(i);
        }
    }

    /// Keeps only the guards `keep` accepts.
    pub fn retain(&mut self, keep: impl FnMut(&(u32, ZStr, u8)) -> bool) {
        self.active.retain(keep);
    }

    /// The guards in effect, outermost first.
    pub fn iter(&self) -> std::slice::Iter<'_, (u32, ZStr, u8)> {
        self.active.iter()
    }

    /// Ends every guard (request shutdown).
    pub fn clear(&mut self) {
        self.active.clear();
    }
}

impl<'a> IntoIterator for &'a PropGuards {
    type Item = &'a (u32, ZStr, u8);
    type IntoIter = std::slice::Iter<'a, (u32, ZStr, u8)>;

    fn into_iter(self) -> Self::IntoIter {
        self.active.iter()
    }
}
