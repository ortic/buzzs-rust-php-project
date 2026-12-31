// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! `var_dump()`, `debug_zval_dump()`, `print_r()` and `var_export()`
//! (`ext/standard/var.c`, `Zend/zend.c`).
//!
//! Unlike the context-free printers in `php_runtime::dump`, these use the
//! process-wide recursion guards ([`RecursionGuard`]), so a nested call made
//! from `__debugInfo()` (or from a `jsonSerialize()` it triggers) sees the
//! objects already being dumped, and they stream their output like
//! `php_printf()`: everything produced so far is written before user code
//! (`__debugInfo()`) runs.

use crate::class::ConstExpr;
use crate::vm::{Vm, VmResult};
use php_runtime::dump::{broken_property_name, export_string, unmangle_property_name};
use php_runtime::float::{format_double, format_double_h};
use php_runtime::ops::{GuardKind, RecursionGuard};
use php_runtime::{
    ArrayKey, ErrorLevel, Obj, ObjectDump, ObjectKind, PropertyPurpose, PropertySlot,
    RuntimeContext, Value,
};
use php_runtime::{KeyRef, Kind, Owned};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

thread_local! {
    /// An exception a native `get_properties_for` / `get_debug_info`
    /// handler raised while still returning its table (php-src handlers
    /// leave it in `EG(exception)`, e.g. `dom_get_debug_info` reading a
    /// property of an unconstructed `DOMXPath`): the dump is printed in
    /// full and the dumping function throws it when it returns.
    static DEFERRED_THROW: RefCell<Option<crate::vm::Throw>> = const { RefCell::new(None) };
}

/// Parks `t` for the running dump (see [`DEFERRED_THROW`]); the first
/// exception wins, like a handler that stops reading once
/// `EG(exception)` is set.
pub(crate) fn defer_throw(t: crate::vm::Throw) {
    // A losing exception is dropped outside the borrow (its destructor may
    // run user code that dumps).
    let rejected = DEFERRED_THROW.with(|d| {
        let mut d = d.borrow_mut();
        if d.is_none() {
            *d = Some(t);
            None
        } else {
            Some(t)
        }
    });
    drop(rejected);
}

thread_local! {
    /// Nesting depth of the dumping builtins (`var_dump()` called from a
    /// `__debugInfo()` of an object being dumped).
    static DUMP_DEPTH: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// Marks a running dumping builtin; see [`begin_dump`].
pub(crate) struct DumpScope(());

impl Drop for DumpScope {
    fn drop(&mut self) {
        DUMP_DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
    }
}

/// Enters a dumping builtin. The outermost one drops an exception parked
/// outside any dump (a handler called for another purpose), so it does
/// not surface from an unrelated call.
#[must_use]
pub(crate) fn begin_dump() -> DumpScope {
    let outermost = DUMP_DEPTH.with(|d| {
        let n = d.get();
        d.set(n.saturating_add(1));
        n == 0
    });
    if outermost {
        clear_deferred_throw();
    }
    DumpScope(())
}

/// `EG(exception)` during a dump: an exception is parked for it.
pub(crate) fn has_deferred_throw() -> bool {
    DEFERRED_THROW.with(|d| d.borrow().is_some())
}

/// The table `zend_std_get_debug_info()` gives for a `__debugInfo()`
/// return: an array as is, `null` deprecated (empty), anything else a
/// `TypeError` parked for the end of the dump and an empty table
/// (php-src master: no longer a fatal error).
pub(crate) fn debug_info_table(
    vm: &mut Vm,
    class_name: &php_runtime::ZStr,
    r: &Value,
) -> VmResult<php_runtime::ZArray> {
    Ok(match r.deref().into_owned() {
        Owned::Array(a) => a,
        Owned::Undef | Owned::Null => {
            vm.deprecated(&format!(
                "Returning null from {}::__debugInfo() is deprecated, return an empty array instead",
                crate::object::display_name(class_name)
            ))?;
            php_runtime::ZArray::new()
        }
        other => {
            let t = vm.throw_error(
                "TypeError",
                &format!(
                    "{}::__debugInfo() must return an array, {} returned",
                    crate::object::display_name(class_name),
                    Value::from(other).value_name()
                ),
            );
            defer_throw(t);
            php_runtime::ZArray::new()
        }
    })
}

/// Drops the parked exception (the dump failed with its own).
pub(crate) fn clear_deferred_throw() {
    if let Some(t) = DEFERRED_THROW.with(|d| d.borrow_mut().take()) {
        drop(t);
    }
}

/// Throws the exception parked during the dump that just ended, if any.
pub(crate) fn take_deferred_throw() -> VmResult<()> {
    match DEFERRED_THROW.with(|d| d.borrow_mut().take()) {
        Some(t) => Err(t),
        None => Ok(()),
    }
}

/// The first size of a dump's buffer (a `smart_str` starts at 256 bytes,
/// `SMART_STR_START_SIZE`): no regrowth for a small dump.
const OUT_START: usize = 256;

/// Output of a dump: streamed through the output layer, or collected
/// (`print_r($v, true)`, `var_export($v, true)`).
pub(crate) struct Out {
    buf: Vec<u8>,
    stream: bool,
}

impl Out {
    /// Output written with `echo` semantics.
    pub(crate) fn stream() -> Self {
        Out {
            buf: Vec::with_capacity(OUT_START),
            stream: true,
        }
    }

    /// Output collected into a string.
    pub(crate) fn collect() -> Self {
        Out {
            buf: Vec::with_capacity(OUT_START),
            stream: false,
        }
    }

    fn put(&mut self, b: &[u8]) {
        self.buf.extend_from_slice(b);
    }

    /// An integer in decimal, with no string made for it.
    fn put_long(&mut self, n: i64) {
        let mut buf = [0u8; php_runtime::string::LONG_MAX_LEN];
        self.put(php_runtime::string::format_long(n, &mut buf));
    }

    /// A length or count in decimal.
    fn put_len(&mut self, n: usize) {
        self.put_long(i64::try_from(n).unwrap_or(i64::MAX));
    }

    fn spaces(&mut self, n: usize) {
        self.buf.extend(std::iter::repeat_n(b' ', n));
    }

    /// Writes what has been produced so far (before user code runs).
    pub(crate) fn flush(&mut self, vm: &mut Vm) {
        if self.stream && !self.buf.is_empty() {
            let b = std::mem::take(&mut self.buf);
            vm.echo(&b);
        }
    }

    /// The collected bytes (streamed output is flushed instead).
    pub(crate) fn finish(mut self, vm: &mut Vm) -> Vec<u8> {
        self.flush(vm);
        self.buf
    }
}

/// Bytes up to the first NUL (`%s` semantics).
fn cstr(b: &[u8]) -> &[u8] {
    b.iter().position(|&c| c == 0).map_or(b, |p| &b[..p])
}

/// The properties or elements a dump walks. php-src reads them in their table:
/// that these handles go makes no value a possible root of a cycle.
struct Walked(Vec<(ArrayKey, PropertySlot)>);

impl Drop for Walked {
    fn drop(&mut self) {
        for (_, slot) in self.0.drain(..) {
            if let PropertySlot::Value(v) = slot {
                v.drop_nogc();
            }
        }
    }
}

fn object_dump(
    vm: &mut Vm,
    out: &mut Out,
    o: &Obj,
    purpose: PropertyPurpose,
) -> VmResult<ObjectDump> {
    out.flush(vm);
    if purpose == PropertyPurpose::Debug {
        if let Some(d) = debug_info(vm, o)? {
            return Ok(d);
        }
    }
    vm.object_dump(o, purpose).map_err(|e| vm.rt_throw(e))
}

/// `zend_std_get_debug_info()` for classes with a user `__debugInfo()`:
/// a returned reference is unwrapped, `null` is deprecated (empty table),
/// anything else a `TypeError` (see [`debug_info_table`]). With an
/// exception already thrown the method is not called ("Method call will
/// fail"): the table is empty.
fn debug_info(vm: &mut Vm, o: &Obj) -> VmResult<Option<ObjectDump>> {
    let cls = crate::object::class_of(o).clone();
    if cls
        .hooks
        .as_ref()
        .is_some_and(|h| h.properties_for.is_some())
    {
        return Ok(None);
    }
    let Some(m) = cls.magic.debug_info.clone() else {
        return Ok(None);
    };
    let table = if has_deferred_throw() || vm.pending_throw.is_some() {
        php_runtime::ZArray::new()
    } else {
        let r = vm.call_method(o, &m, Vec::new())?;
        debug_info_table(vm, &cls.name, &r)?
    };
    let kind = if cls.is_enum() {
        ObjectKind::Enum {
            case_name: vm.enum_case_name(o).unwrap_or_default(),
            backing_type: cls.backing.map(|b| {
                if b == crate::types::mask::LONG {
                    "int"
                } else {
                    "string"
                }
            }),
            has_debug_info: true,
        }
    } else if cls.lc_name.as_bytes() == b"stdclass" {
        ObjectKind::StdClass
    } else {
        ObjectKind::Regular {
            lazy_prefix: vm.lazy_prefix(o),
        }
    };
    let properties = table
        .iter()
        .map(|(k, v)| (k.clone(), PropertySlot::Value(v.clone())))
        .collect();
    Ok(Some(ObjectDump {
        kind,
        properties: Some(properties),
    }))
}

/// The property table of an enum case (`name`, `value`) for printers that
/// show it (`print_r`, `debug_zval_dump`).
fn enum_props(vm: &mut Vm, o: &Obj) -> VmResult<Vec<(ArrayKey, PropertySlot)>> {
    let t = vm
        .object_properties(o, PropertyPurpose::Debug)
        .map_err(|e| vm.rt_throw(e))?;
    Ok(t.map(|t| {
        t.iter()
            .map(|(k, v)| (k.clone(), PropertySlot::Value(v.clone())))
            .collect()
    })
    .unwrap_or_default())
}

// ---------------------------------------------------------------------------
// Native stack limit (`ZEND_CHECK_STACK_LIMIT`)
// ---------------------------------------------------------------------------

/// Approximate C stack bytes PHP uses per nesting level of the printers.
const FRAME_BYTES: i64 = 128;
/// The stack PHP assumes when `zend.max_allowed_stack_size` is 0 (auto).
const DEFAULT_STACK: i64 = 8 << 20;

thread_local! {
    static DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

thread_local! {
    /// [`stack_budget`]'s answer and the INI generation it is for.
    static STACK_BUDGET: Cell<(u64, i64)> = const { Cell::new((0, 0)) };
}

/// The stack `zend.max_allowed_stack_size` less `zend.reserved_stack_size`
/// leaves, in bytes (`None` when `-1`, unlimited).
fn stack_budget(vm: &Vm) -> Option<i64> {
    let generation = vm.ini.generation();
    STACK_BUDGET.with(|c| {
        let (g, budget) = c.get();
        if g == generation && g != 0 {
            return (budget >= 0).then_some(budget);
        }
        let budget = match vm.call_stack_usable_size() {
            None => -1,
            Some(sz) => i64::try_from(sz).unwrap_or(i64::MAX).max(FRAME_BYTES),
        };
        c.set((generation, budget));
        (budget >= 0).then_some(budget)
    })
}

/// The nesting a native recursion of `frame_bytes` a level reaches before
/// PHP's C stack would overflow (`zend_call_stack_overflowed()`).
pub(crate) fn recursion_limit(vm: &Vm, frame_bytes: i64) -> usize {
    match stack_budget(vm) {
        None => usize::MAX,
        Some(b) => usize::try_from(b / frame_bytes.max(1)).unwrap_or(usize::MAX),
    }
}

/// One nesting level of a printer; `None` when the real native stack has
/// overflowed (`zend_call_stack_overflowed()`).
pub(super) struct Depth;

impl Depth {
    pub(super) fn enter(vm: &mut Vm) -> Option<Depth> {
        if vm.native_stack_exhausted() {
            return None;
        }
        DEPTH.with(|d| {
            d.set(d.get() + 1);
            Some(Depth)
        })
    }
}

impl Drop for Depth {
    fn drop(&mut self) {
        DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
    }
}

/// `zend_call_stack_size_error()`.
#[cold]
pub(crate) fn stack_size_error(vm: &mut Vm) -> crate::vm::Throw {
    let size = stack_budget(vm).unwrap_or(DEFAULT_STACK);
    vm.make_throw(
        "Error",
        &format!(
            "Maximum call stack size of {size} bytes (zend.max_allowed_stack_size - zend.reserved_stack_size) reached. Infinite recursion?"
        ),
    )
}

// ---------------------------------------------------------------------------
// var_dump / debug_zval_dump
// ---------------------------------------------------------------------------

/// Refcount bookkeeping for `debug_zval_dump()` (`None` for `var_dump()`):
/// the number of handles held by the dumper/VM beyond the ones PHP counts.
#[derive(Clone, Copy)]
pub(crate) struct Zval {
    extra: usize,
    /// The value `debug_zval_dump()` was sent (its argument slot is one
    /// of php-src's holders).
    sent: bool,
}

fn put_key(out: &mut Out, k: &ArrayKey, level: usize) {
    out.spaces(level + 1);
    match k.kind() {
        KeyRef::Int(i) => {
            out.put(b"[");
            out.put_long(*i);
            out.put(b"]=>\n");
        }
        KeyRef::Str(s) => {
            out.put(b"[\"");
            out.put(s.as_bytes());
            out.put(b"\"]=>\n");
        }
    }
}

/// The notice of `zend_unmangle_property_name_ex()` about a property whose
/// name starts like a mangled one and is none. The dump goes on: what a
/// handler throws comes out at its end, and nothing more is said until then.
fn check_name(vm: &mut Vm, out: &mut Out, k: &ArrayKey) -> VmResult<()> {
    let KeyRef::Str(s) = k.kind() else {
        return Ok(());
    };
    let Some(what) = broken_property_name(s.as_bytes()) else {
        return Ok(());
    };
    if has_deferred_throw() || vm.pending_throw.is_some() {
        return Ok(());
    }
    out.flush(vm);
    match vm.diagnostic(ErrorLevel::Notice, what) {
        Ok(()) => Ok(()),
        Err(e) => match vm.rt_throw(e) {
            t @ crate::vm::Throw::Exception(_) => {
                defer_throw(t);
                Ok(())
            }
            t => Err(t),
        },
    }
}

fn put_property_key(out: &mut Out, k: &ArrayKey, level: usize) {
    out.spaces(level + 1);
    match k.kind() {
        KeyRef::Int(i) => {
            out.put(b"[");
            out.put_long(*i);
            out.put(b"]=>\n");
        }
        KeyRef::Str(s) => {
            out.put(b"[\"");
            match unmangle_property_name(s.as_bytes()) {
                (Some(class), prop) => {
                    out.put(cstr(prop));
                    if class.first() == Some(&b'*') {
                        out.put(b"\":protected");
                    } else {
                        out.put(b"\":\"");
                        out.put(cstr(class));
                        out.put(b"\":private");
                    }
                }
                (None, prop) => {
                    out.put(prop);
                    out.put(b"\"");
                }
            }
            out.put(b"]=>\n");
        }
    }
}

fn rc(count: usize, z: Zval) -> usize {
    count.saturating_sub(z.extra).max(1)
}

/// Per-call state of `debug_zval_dump()`: where this VM's ownership of a
/// refcounted value differs from php-src's, by value identity.
struct DzState {
    /// Handles kept by compiled class metadata that php-src does not
    /// have (see [`class_handles`]).
    hidden: HashMap<usize, usize>,
    /// Handles php-src's class entries hold that this VM has not
    /// materialised yet (see [`class_handles`]).
    missing: HashMap<usize, usize>,
    /// Identities of the values in the property lists that the dumper
    /// frames hold (each list holds a handle to each of its values, where
    /// php-src walks the object's own table), innermost last.
    held: Vec<usize>,
    /// Occurrence counts of `held`.
    held_count: HashMap<usize, usize>,
    /// Handles of each value kept in a handle (`in_word_holders`), by the
    /// value's own identity: such a value has no count to read.
    in_word: HashMap<(usize, usize), usize>,
}

/// How many live PHP slots hold each value this VM keeps in a handle.
///
/// A short string stored in the word carries no refcount, and nothing
/// shares it: what php-src would read from the block such a string lives
/// in is the number of handles of it, and for a value that is the number
/// of slots holding that value. So the count `debug_zval_dump()` shows is
/// read out of the running program instead: every compiled variable of
/// every live frame but the dumping function's own (whose slot is the
/// argument slot the count adds itself).
///
/// A reference such a variable holds is one holder of its value, however
/// many variables share the reference (php-src's `zend_reference` holds the
/// string once).
///
/// Not counted here: the elements of an array (which php-src shares only
/// when the very same block is stored twice, something an uncounted value
/// cannot show), what an object holds, and two separately built short
/// strings that are equal, which php-src keeps as two blocks and this VM
/// as one value.
fn in_word_holders(vm: &Vm) -> HashMap<(usize, usize), usize> {
    fn note(map: &mut HashMap<(usize, usize), usize>, refs: &mut HashSet<usize>, v: &Value) {
        if let Some(s) = v.as_str() {
            if !s.is_interned() && !s.is_empty() && !s.is_counted() {
                *map.entry(s.identity()).or_insert(0) += 1;
            }
        } else if let Kind::Reference(r) = v.kind() {
            if refs.insert(r.addr()) {
                let target = r.get();
                if !target.is_reference() {
                    note(map, refs, &target);
                }
            }
        }
    }
    let mut map = HashMap::new();
    let mut refs = HashSet::new();
    // The innermost frame, when a builtin's, is the dumping function's: its
    // slots are the argument slots, and `rc()` adds the one a sent argument
    // is in.
    let own = vm
        .frames
        .last()
        .is_some_and(|f| f.kind() == crate::vm::FrameKind::Builtin);
    for idx in 0..vm.frames.len().saturating_sub(usize::from(own)) {
        let Some(frame) = vm.frames.get(idx) else {
            continue;
        };
        for slot in frame.slots.cvs() {
            if let Some(v) = crate::vm::CvSlot::get(slot) {
                note(&mut map, &mut refs, v);
            }
        }
    }
    // The compiled variables of the frames on C's ops: the running chain
    // and those the old frames were bridged from, each frame once.
    let mut seen = HashSet::new();
    let starts =
        std::iter::once(vm.current_execute_data).chain(vm.zend_bridges.iter().map(|b| b.1));
    for ex in starts {
        // SAFETY: the chains of live frames on C's ops.
        unsafe {
            let mut ex = crate::zend_execute::shown_frame(ex);
            while !ex.is_null() && seen.insert(ex as usize) {
                if crate::zend_execute::is_user_code((*ex).func) {
                    let oa: &crate::zend_execute::OpArray = &*(*ex).func.cast();
                    for i in 0..oa.last_var as usize {
                        note(
                            &mut map,
                            &mut refs,
                            &*crate::vm_stack::ExecuteData::var_num(ex, i),
                        );
                    }
                }
                ex = crate::zend_execute::caller_frame(ex);
            }
        }
    }
    map
}

/// php-src's count of a string sent to a builtin, as `debug_zval_dump()`
/// shows it: a counted string's count less `extra` handles of ours, an
/// unshared short string's holders in the running program plus the
/// argument slot.
pub(crate) fn sent_string_refcount(vm: &Vm, s: &php_runtime::ZStr, extra: usize) -> usize {
    if s.is_counted() {
        (s.refcount() as usize).saturating_sub(extra).max(1)
    } else {
        in_word_holders(vm).get(&s.identity()).copied().unwrap_or(0) + 1
    }
}

thread_local! {
    static DZ_STATE: RefCell<Option<DzState>> = const { RefCell::new(None) };
}

/// Resets dumping recursion and exception state for a new request.
pub(crate) fn reset() {
    DEFERRED_THROW.with(|d| *d.borrow_mut() = None);
    DUMP_DEPTH.with(|d| d.set(0));
    DEPTH.with(|d| d.set(0));
    DZ_STATE.with(|d| *d.borrow_mut() = None);
}

/// The identity of a refcounted value (`None` for scalars and interned or
/// empty strings).
fn identity(v: &Value) -> Option<usize> {
    match v.kind() {
        Kind::Array(a) => Some(a.addr()),
        Kind::Resource(r) => Some(r.addr()),
        Kind::Str(s) if !s.is_interned() && !s.is_empty() => Some(s.as_bytes().as_ptr() as usize),
        Kind::Object(o) => Some(o.addr()),
        Kind::Reference(r) => Some(r.addr()),
        _ => None,
    }
}

/// `rc()` for the value with identity `id`, corrected for the handles
/// php-src does not have (class metadata, the dumper's property lists)
/// and for the ones it has that this VM does not (see [`DzState`]).
fn rc_of(count: usize, z: Zval, id: usize) -> usize {
    let (hidden, missing) = DZ_STATE.with(|s| {
        s.borrow().as_ref().map_or((0, 0), |st| {
            let at = |m: &HashMap<usize, usize>| m.get(&id).copied().unwrap_or(0);
            (at(&st.hidden) + at(&st.held_count), at(&st.missing))
        })
    });
    rc(
        count + missing,
        Zval {
            extra: z.extra + hidden,
            sent: z.sent,
        },
    )
}

/// Handles to the refcounted literals of class declarations that this
/// VM's metadata keeps and php-src does not (`hidden`), and the ones
/// php-src's class entries keep that this VM has not materialised yet
/// (`missing`), by value identity.
struct ClassHandles {
    hidden: HashMap<usize, usize>,
    missing: HashMap<usize, usize>,
}

/// Counts one handle in `map` when `e` is a refcounted literal.
fn note(map: &mut HashMap<usize, usize>, e: Option<&ConstExpr>) {
    if let Some(ConstExpr::Value(v)) = e {
        if let Some(id) = identity(v) {
            *map.entry(id).or_insert(0) += 1;
        }
    }
}

/// Where this VM's class metadata and php-src's class entries own the
/// literals of declarations differently, over every declared class (an
/// alias is the same class).
///
/// Held here and not by php-src:
/// - an instance property default: `PropDecl::default` and
///   `PropInfo::default` (each once, however many classes share them);
///   php-src keeps it only in `default_properties_table`;
/// - a static property default: `PropDecl::default`, and the copies of
///   the `StaticProp` that inheriting classes get; php-src's
///   `default_static_members_table` entry is the declaring (or
///   trait-using) class's `StaticProp::default`, an inheriting class
///   holds `IS_INDIRECT`, and the storage cell is `static_members_table`;
/// - a class constant: `ConstDecl::value` and `ClassConst::expr`;
///   php-src keeps `zend_class_constant.value` only (our
///   `ClassConst::value`), one per declaring class shared with its
///   subclasses and copied per trait-using class, as `Rc<ClassConst>`s
///   are.
///
/// Held by php-src and not here yet:
/// - `default_properties_table` is filled when a class is linked, for
///   every class of a hierarchy (abstract classes and traits included);
///   `Class::defaults` is built on first instantiation, so a class never
///   instantiated holds none of its literal defaults;
/// - `zend_class_constant.value` exists from the declaration on; the
///   `ClassConst::value` of a typed constant or of a trait's copy is set
///   on first use.
fn class_handles(vm: &Vm) -> ClassHandles {
    let mut seen_classes = HashSet::new();
    let mut seen_props = HashSet::new();
    let mut seen_decls = HashSet::new();
    let mut seen_consts = HashSet::new();
    let mut seen_cells = HashSet::new();
    let mut hidden: HashMap<usize, usize> = HashMap::new();
    let mut missing: HashMap<usize, usize> = HashMap::new();
    for cls in vm.classes.values() {
        if !seen_classes.insert(Rc::as_ptr(cls)) {
            continue;
        }
        for pi in cls.props.iter().chain(cls.prop_map.values()) {
            if seen_props.insert(Rc::as_ptr(pi)) {
                note(&mut hidden, pi.default.as_ref());
            }
        }
        if cls
            .extra()
            .is_none_or(|x| x.defaults.try_borrow().is_ok_and(|d| d.is_none()))
        {
            for pi in &cls.props {
                note(&mut missing, pi.default.as_ref());
            }
        }
        for sp in &cls.static_props {
            if !seen_cells.insert(Rc::as_ptr(&sp.cell)) {
                note(&mut hidden, sp.default.as_ref());
            }
        }
        for c in &cls.consts {
            if seen_consts.insert(Rc::as_ptr(c)) {
                note(&mut hidden, Some(&c.expr));
                if c.value.try_borrow().is_ok_and(|v| v.is_none()) {
                    note(&mut missing, Some(&c.expr));
                }
            }
        }
        if let Some(decl) = &cls.decl {
            if seen_decls.insert(Rc::as_ptr(decl)) {
                for pd in &decl.props {
                    note(&mut hidden, pd.default.as_ref());
                }
                for cd in &decl.consts {
                    note(&mut hidden, Some(&cd.value));
                }
            }
        }
    }
    ClassHandles { hidden, missing }
}

/// A dumper frame's entries in [`DzState::held`], removed when dropped.
struct HeldMark(usize);

impl HeldMark {
    fn new() -> Self {
        HeldMark(DZ_STATE.with(|s| s.borrow().as_ref().map_or(0, |st| st.held.len())))
    }
}

/// Records that the current dumper frame holds a handle to `v` (until its
/// [`HeldMark`] drops).
fn hold(v: &Value) {
    let Some(id) = identity(v) else {
        return;
    };
    DZ_STATE.with(|s| {
        if let Some(st) = s.borrow_mut().as_mut() {
            st.held.push(id);
            *st.held_count.entry(id).or_insert(0) += 1;
        }
    });
}

impl Drop for HeldMark {
    fn drop(&mut self) {
        let _ = DZ_STATE.try_with(|s| {
            if let Some(st) = s.borrow_mut().as_mut() {
                while st.held.len() > self.0 {
                    let Some(id) = st.held.pop() else {
                        break;
                    };
                    if let Some(c) = st.held_count.get_mut(&id) {
                        *c -= 1;
                        if *c == 0 {
                            st.held_count.remove(&id);
                        }
                    }
                }
            }
        });
    }
}

/// `php_var_dump()` (`zv == None`) / `php_debug_zval_dump()` of one value.
#[allow(clippy::too_many_lines)]
pub(crate) fn var_dump(
    vm: &mut Vm,
    out: &mut Out,
    value: &Value,
    level: usize,
    zv: Option<Zval>,
) -> VmResult<()> {
    if level > 1 {
        out.spaces(level - 1);
    }
    let mut common: &[u8] = b"";
    let deref;
    let value = match value.kind() {
        Kind::Reference(r) => {
            if let Some(z) = zv {
                let n = rc_of(r.refcount() as usize, z, r.addr());
                out.put(format!("reference refcount({n}) {{\n").as_bytes());
                let inner = r.get();
                var_dump(
                    vm,
                    out,
                    &inner,
                    level + 2,
                    Some(Zval {
                        extra: 1,
                        sent: false,
                    }),
                )?;
                if level > 1 {
                    out.spaces(level - 1);
                }
                out.put(b"}\n");
                return Ok(());
            }
            if r.refcount() > 1 {
                common = b"&";
            }
            deref = r.get();
            &deref
        }
        _ => value,
    };
    match value.kind() {
        // A reference to a place `unserialize()` has yet to write.
        Kind::Undef if !common.is_empty() => {
            out.put(common);
            out.put(b"UNKNOWN:0\n");
        }
        Kind::Undef | Kind::Null => {
            out.put(common);
            out.put(b"NULL\n");
        }
        Kind::Bool(b) => {
            out.put(common);
            out.put(if *b {
                b"bool(true)\n"
            } else {
                b"bool(false)\n"
            });
        }
        Kind::Int(i) => {
            out.put(common);
            out.put(b"int(");
            out.put_long(*i);
            out.put(b")\n");
        }
        Kind::Float(f) => {
            out.put(common);
            let s = format_double_h(*f, vm.serialize_precision());
            out.put(format!("float({s})\n").as_bytes());
        }
        Kind::Str(s) => {
            out.put(common);
            out.put(b"string(");
            out.put_len(s.len());
            out.put(b") \"");
            out.put(s.as_bytes());
            match zv {
                Some(z) if !s.is_interned() => {
                    // A string kept in the handle is never counted: no
                    // other handle shares it, so the count php-src would
                    // read is the number of places the value is held, read
                    // out of the running program (see `in_word_holders`),
                    // plus the argument slot the value was sent in — a
                    // temporary is moved there, so it holds nothing else.
                    let n = if s.is_counted() {
                        match identity(value) {
                            Some(id) => rc_of(s.refcount() as usize, z, id),
                            None => rc(s.refcount() as usize, z),
                        }
                    } else {
                        let holders = DZ_STATE.with(|st| {
                            st.borrow()
                                .as_ref()
                                .and_then(|d| d.in_word.get(&s.identity()))
                                .copied()
                                .unwrap_or(0)
                        });
                        if z.sent {
                            holders + 1
                        } else {
                            holders.max(1)
                        }
                    };
                    out.put(format!("\" refcount({n})\n").as_bytes());
                }
                Some(_) => out.put(b"\" interned\n"),
                None => out.put(b"\"\n"),
            }
        }
        Kind::Array(a) => {
            let Some(_guard) = RecursionGuard::try_enter(GuardKind::Debug, a.addr()) else {
                out.put(b"*RECURSION*\n");
                return Ok(());
            };
            out.put(common);
            match zv {
                Some(z) => {
                    // An empty array is the shared one (`zend_empty_array`,
                    // never packed) or a new one, counted like any other.
                    let packed = if a.is_packed_initialized() {
                        "packed "
                    } else {
                        ""
                    };
                    if a.is_empty_handle() {
                        out.put(b"array(0) interned {\n");
                    } else if a.is_immutable() {
                        out.put(format!("array({}) {packed}interned {{\n", a.len()).as_bytes());
                    } else {
                        let n = rc_of(a.refcount() as usize, z, a.addr());
                        out.put(format!("array({}) {packed}refcount({n}){{\n", a.len()).as_bytes());
                    }
                }
                None => {
                    out.put(b"array(");
                    out.put_len(a.len());
                    out.put(b") {\n");
                }
            }
            let a = a.clone();
            for (k, v) in &a {
                let Some(_depth) = Depth::enter(vm) else {
                    out.spaces(level + 1);
                    out.put(b"nesting level too deep");
                    continue;
                };
                put_key(out, k, level);
                var_dump(
                    vm,
                    out,
                    v,
                    level + 2,
                    zv.map(|_| Zval {
                        extra: 0,
                        sent: false,
                    }),
                )?;
            }
            // `GC_DTOR_NO_REF` of the handle taken for the dump: an array
            // still held elsewhere becomes a possible root (an immutable
            // one, or one buffered already, is not buffered again).
            if a.refcount() > 1 && !a.is_empty_handle() {
                php_runtime::ref_roots::array_released(&a);
            }
            if level > 1 {
                out.spaces(level - 1);
            }
            out.put(b"}\n");
        }
        Kind::Object(o) => var_dump_object(vm, out, o, common, level, zv)?,
        Kind::Resource(r) => {
            out.put(common);
            let t = r
                .type_name()
                .map_or_else(|| b"Unknown".to_vec(), |t| t.as_bytes().to_vec());
            out.put(format!("resource({}) of type (", r.handle()).as_bytes());
            out.put(&t);
            match zv {
                // `GC_REFCOUNT()` of the `zend_resource`, which counts the
                // references extensions hold too (GH-10885: a stream keeps
                // its context's resource).
                Some(z) => {
                    let n = rc_of(r.refcount() as usize, z, r.addr());
                    out.put(format!(") refcount({n})\n").as_bytes());
                }
                None => out.put(b")\n"),
            }
        }
        Kind::Reference(_) => out.put(b"UNKNOWN:0\n"),
    }
    Ok(())
}

fn var_dump_object(
    vm: &mut Vm,
    out: &mut Out,
    o: &Obj,
    common: &[u8],
    level: usize,
    zv: Option<Zval>,
) -> VmResult<()> {
    let cls = crate::object::class_of(o).clone();
    if zv.is_none() && cls.is_enum() && cls.magic.debug_info.is_none() {
        let case = vm.enum_case_name(o).unwrap_or_default();
        out.put(common);
        out.put(b"enum(");
        out.put(cls.name.as_bytes());
        out.put(b"::");
        out.put(case.as_bytes());
        out.put(b")\n");
        return Ok(());
    }
    // Protect before `__debugInfo()` runs (GH-8044).
    let Some(_guard) = RecursionGuard::try_enter(GuardKind::Debug, o.addr()) else {
        out.put(b"*RECURSION*\n");
        return Ok(());
    };
    let refs_before = o.refcount();
    let ObjectDump { kind, properties } = object_dump(vm, out, o, PropertyPurpose::Debug)?;
    // `php_debug_zval_dump` prints the refcount after
    // `zend_get_properties_for()`: a table a native handler builds
    // (`SplFixedArray`) holds its own references to the values, the
    // standard property table does not (GH-8044).
    let refs = if crate::ext::hooks_of(o).is_some_and(|h| h.properties_for.is_some()) {
        o.refcount()
    } else {
        refs_before
    };
    let properties = match (&kind, properties) {
        (ObjectKind::Enum { .. }, None) if zv.is_some() => Some(enum_props(vm, o)?),
        (_, p) => p,
    };
    // `php_debug_zval_dump` walks the object's own table: a reference
    // only the property holds is printed as one (`reference refcount(1)`),
    // where `var_dump` and `print_r` show its value (which is what
    // `object_dump` hands out, for them).
    let properties = match properties {
        Some(mut p)
            if zv.is_some()
                && cls.magic.debug_info.is_none()
                && crate::ext::hooks_of(o).is_none_or(|h| h.properties_for.is_none())
                && !cls.is_enum()
                && !vm.has_internal_array(o)
                && crate::reflection::lazy::proxy_instance(o).is_none() =>
        {
            for (k, v, _) in vm.object_prop_table(o, false) {
                let Some(Owned::Reference(r)) = v.map(Value::into_owned) else {
                    continue;
                };
                if r.refcount() <= 2 {
                    if let Some((_, slot)) = p.iter_mut().find(|(pk, _)| *pk == k) {
                        *slot = PropertySlot::Value(Value::Reference(r));
                    }
                }
            }
            Some(p)
        }
        p => p,
    };
    let mut count = properties.as_ref().map_or(0, |p| {
        p.iter()
            .filter(|(_, s)| matches!(s, PropertySlot::Value(_)))
            .count()
    });
    // `zend_array_count` of the object's own table while an unset of one
    // of its declared properties runs destructors (see
    // `object::begin_stale_count`).
    if cls.magic.debug_info.is_none()
        && crate::ext::hooks_of(o).is_none_or(|h| h.properties_for.is_none())
    {
        count += crate::object::stale_count(o.handle());
    }
    out.put(common);
    // `%pS`: the full name (anonymous classes include `\0file:line$n`).
    let class = cls.name.clone();
    if let (ObjectKind::Enum { case_name, .. }, None) = (&kind, zv) {
        out.put(b"enum(");
        out.put(class.as_bytes());
        out.put(b"::");
        out.put(case_name.as_bytes());
        out.put(format!(") ({count}) {{\n").as_bytes());
    } else {
        if let ObjectKind::Regular { lazy_prefix } = &kind {
            out.put(lazy_prefix.as_bytes());
        }
        out.put(b"object(");
        out.put(class.as_bytes());
        out.put(format!(")#{} ({count}) ", o.handle()).as_bytes());
        match zv {
            Some(z) => {
                out.put(format!("refcount({}){{\n", rc_of(refs as usize, z, o.addr())).as_bytes());
            }
            None => out.put(b"{\n"),
        }
    }
    // Our copy of the property table holds a handle to each value until
    // the dump of this object ends; php-src walks the object's own table,
    // or the one a native handler built, which holds one too.
    // (The synthetic proxy instance table owns a PHP-visible reference.)
    let _held = zv.map(|_| HeldMark::new());
    if zv.is_some()
        && crate::ext::hooks_of(o).is_none_or(|h| h.properties_for.is_none())
        && !crate::object::data(o).extra().is_some_and(|e| {
            e.lazy
                .borrow()
                .as_ref()
                .is_some_and(|info| info.proxy && info.initialized)
        })
    {
        for (_, slot) in properties.iter().flatten() {
            if let PropertySlot::Value(v) = slot {
                hold(v);
            }
        }
    }
    let properties = Walked(properties.unwrap_or_default());
    for (k, slot) in &properties.0 {
        let Some(_depth) = Depth::enter(vm) else {
            out.spaces(level + 1);
            out.put(b"nesting level too deep");
            continue;
        };
        check_name(vm, out, k)?;
        put_property_key(out, k, level);
        match slot {
            PropertySlot::Value(v) => {
                var_dump(
                    vm,
                    out,
                    v,
                    level + 2,
                    zv.map(|_| Zval {
                        extra: 0,
                        sent: false,
                    }),
                )?;
            }
            PropertySlot::Uninitialized(t) => {
                out.spaces(level + 1);
                out.put(b"uninitialized(");
                out.put(t.as_bytes());
                out.put(b")\n");
            }
        }
    }
    if level > 1 {
        out.spaces(level - 1);
    }
    out.put(b"}\n");
    Ok(())
}

/// `debug_zval_dump()` of one argument; `extra` is the number of handles
/// held beyond PHP's own (the variable and the argument slot). A nested
/// call (from `__debugInfo()`) shares the enclosing call's [`DzState`].
pub(crate) fn debug_zval_dump(
    vm: &mut Vm,
    out: &mut Out,
    value: &Value,
    extra: usize,
) -> VmResult<()> {
    let outermost = DZ_STATE.with(|s| s.borrow().is_none());
    if outermost {
        let ClassHandles { hidden, missing } = class_handles(vm);
        let state = DzState {
            hidden,
            missing,
            held: Vec::new(),
            held_count: HashMap::new(),
            in_word: in_word_holders(vm),
        };
        DZ_STATE.with(|s| *s.borrow_mut() = Some(state));
    }
    let r = var_dump(vm, out, value, 1, Some(Zval { extra, sent: true }));
    if outermost {
        DZ_STATE.with(|s| *s.borrow_mut() = None);
    }
    r
}

// ---------------------------------------------------------------------------
// print_r
// ---------------------------------------------------------------------------

/// `zend_print_zval_r_to_buf()`.
pub(crate) fn print_r(vm: &mut Vm, out: &mut Out, value: &Value, indent: usize) -> VmResult<()> {
    match value.kind() {
        Kind::Array(a) => {
            out.put(b"Array\n");
            let Some(_guard) = RecursionGuard::try_enter(GuardKind::Debug, a.addr()) else {
                out.put(b" *RECURSION*");
                return Ok(());
            };
            let entries = Walked(
                a.iter()
                    .map(|(k, v)| (k.clone(), PropertySlot::Value(v.clone())))
                    .collect(),
            );
            print_hash(vm, out, &entries.0, indent, false)
        }
        Kind::Object(o) => {
            let cls = crate::object::class_of(o).clone();
            out.put(cstr(o.class_name().as_bytes()));
            if cls.is_enum() {
                out.put(b" Enum");
                if let Some(b) = cls.backing {
                    out.put(if b == crate::types::mask::LONG {
                        b":int"
                    } else {
                        b":string"
                    });
                }
                out.put(b"\n");
            } else {
                out.put(b" Object\n");
            }
            if RecursionGuard::is_protected(GuardKind::Debug, o.addr()) {
                out.put(b" *RECURSION*");
                return Ok(());
            }
            let info = object_dump(vm, out, o, PropertyPurpose::Debug)?;
            let entries = match (&info.kind, info.properties) {
                (ObjectKind::Enum { .. }, None) => enum_props(vm, o)?,
                (_, p) => p.unwrap_or_default(),
            };
            let entries = Walked(entries);
            // `Z_PROTECT_RECURSION_P()` once `zend_get_properties_for()` is
            // back: a `__debugInfo()` may print the object itself.
            let _guard = RecursionGuard::try_enter(GuardKind::Debug, o.addr());
            print_hash(vm, out, &entries.0, indent, true)
        }
        Kind::Float(f) => {
            out.put(format_double(*f, vm.precision(), false).as_bytes());
            Ok(())
        }
        Kind::Reference(r) => {
            let v = r.get();
            print_r(vm, out, &v, indent)
        }
        Kind::Int(n) => {
            out.put_long(*n);
            Ok(())
        }
        Kind::Str(s) => {
            out.put(s.as_bytes());
            Ok(())
        }
        _ => {
            let s = vm.to_zstr(value)?;
            out.put(s.as_bytes());
            Ok(())
        }
    }
}

fn print_hash(
    vm: &mut Vm,
    out: &mut Out,
    entries: &[(ArrayKey, PropertySlot)],
    indent: usize,
    is_object: bool,
) -> VmResult<()> {
    out.spaces(indent);
    out.put(b"(\n");
    let inner = indent + 4;
    for (k, slot) in entries {
        let PropertySlot::Value(v) = slot else {
            continue;
        };
        if is_object {
            check_name(vm, out, k)?;
        }
        out.spaces(inner);
        out.put(b"[");
        match k.kind() {
            KeyRef::Int(i) => out.put_long(*i),
            KeyRef::Str(s) if is_object => match unmangle_property_name(s.as_bytes()) {
                (Some(class), prop) => {
                    out.put(prop);
                    if class.first() == Some(&b'*') {
                        out.put(b":protected");
                    } else {
                        out.put(b":");
                        out.put(cstr(class));
                        out.put(b":private");
                    }
                }
                (None, prop) => out.put(prop),
            },
            KeyRef::Str(s) => out.put(s.as_bytes()),
        }
        out.put(b"] => ");
        print_r(vm, out, v, inner + 4)?;
        out.put(b"\n");
    }
    out.spaces(indent);
    out.put(b")\n");
    Ok(())
}

// ---------------------------------------------------------------------------
// var_export
// ---------------------------------------------------------------------------

fn circular(vm: &mut Vm, out: &mut Out) -> VmResult<()> {
    vm.diagnostic(
        ErrorLevel::Warning,
        "var_export does not handle circular references",
    )
    .map_err(|e| vm.rt_throw(e))?;
    out.put(b"NULL");
    Ok(())
}

/// `php_var_export_ex()`.
pub(crate) fn var_export(vm: &mut Vm, out: &mut Out, value: &Value, level: usize) -> VmResult<()> {
    let Some(_depth) = Depth::enter(vm) else {
        return Err(stack_size_error(vm));
    };
    match value.kind() {
        Kind::Undef | Kind::Null | Kind::Resource(_) => out.put(b"NULL"),
        Kind::Bool(b) => out.put(if *b { b"true" } else { b"false" }),
        Kind::Int(i) => {
            if *i == i64::MIN {
                out.put(b"-9223372036854775807-1");
            } else {
                out.put(i.to_string().as_bytes());
            }
        }
        Kind::Float(f) => out.put(format_double(*f, vm.serialize_precision(), true).as_bytes()),
        Kind::Str(s) => out.put(&export_string(s.as_bytes())),
        Kind::Array(a) => {
            let Some(_guard) = RecursionGuard::try_enter(GuardKind::Export, a.addr()) else {
                return circular(vm, out);
            };
            if level > 1 {
                out.put(b"\n");
                out.spaces(level - 1);
            }
            out.put(b"array (\n");
            let a = a.clone();
            for (k, v) in &a {
                out.spaces(level + 1);
                match k.kind() {
                    KeyRef::Int(i) => out.put(i.to_string().as_bytes()),
                    KeyRef::Str(s) => out.put(&export_string(s.as_bytes())),
                }
                out.put(b" => ");
                var_export(vm, out, v, level + 2)?;
                out.put(b",\n");
            }
            if level > 1 {
                out.spaces(level - 1);
            }
            out.put(b")");
        }
        Kind::Object(o) => return var_export_object(vm, out, o, level),
        Kind::Reference(r) => {
            let v = r.get();
            let done = var_export(vm, out, &v, level);
            v.drop_nogc();
            return done;
        }
    }
    Ok(())
}

fn var_export_object(vm: &mut Vm, out: &mut Out, o: &Obj, level: usize) -> VmResult<()> {
    let Some(_guard) = RecursionGuard::try_enter(GuardKind::Export, o.addr()) else {
        return circular(vm, out);
    };
    let info = object_dump(vm, out, o, PropertyPurpose::VarExport)?;
    if level > 1 {
        out.put(b"\n");
        out.spaces(level - 1);
    }
    let class = o.class_name();
    match &info.kind {
        ObjectKind::StdClass => out.put(b"(object) array(\n"),
        ObjectKind::Enum { case_name, .. } => {
            out.put(b"\\");
            out.put(class.as_bytes());
            out.put(b"::");
            out.put(case_name.as_bytes());
            return Ok(());
        }
        ObjectKind::Regular { .. } => {
            out.put(b"\\");
            out.put(class.as_bytes());
            out.put(b"::__set_state(array(\n");
        }
    }
    let properties = Walked(info.properties.unwrap_or_default());
    for (k, slot) in &properties.0 {
        let PropertySlot::Value(v) = slot else {
            continue;
        };
        out.spaces(level + 2);
        match k.kind() {
            KeyRef::Int(i) => out.put(i.to_string().as_bytes()),
            KeyRef::Str(s) => {
                check_name(vm, out, k)?;
                let (_, prop) = unmangle_property_name(s.as_bytes());
                // (Escaped as `addcslashes()` does it: a NUL stays one.)
                out.put(b"'");
                for &c in prop {
                    if matches!(c, b'\'' | b'\\') {
                        out.put(b"\\");
                    }
                    out.put(&[c]);
                }
                out.put(b"'");
            }
        }
        out.put(b" => ");
        var_export(vm, out, v, level + 2)?;
        out.put(b",\n");
    }
    if level > 1 {
        out.spaces(level - 1);
    }
    match info.kind {
        ObjectKind::StdClass => out.put(b")"),
        _ => out.put(b"))"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{cstr, rc, Zval};
    use crate::{Vm, VmOptions};
    use std::cell::RefCell;
    use std::io::Write;
    use std::rc::Rc;

    #[test]
    fn cstr_stops_at_nul() {
        assert_eq!(cstr(b"ab\0cd"), b"ab");
        assert_eq!(cstr(b"abc"), b"abc");
    }

    #[test]
    fn refcounts_subtract_own_handles() {
        assert_eq!(
            rc(
                5,
                Zval {
                    extra: 2,
                    sent: true
                }
            ),
            3
        );
        assert_eq!(
            rc(
                1,
                Zval {
                    extra: 2,
                    sent: true
                }
            ),
            1
        );
    }

    #[derive(Clone, Default)]
    struct Sink(Rc<RefCell<Vec<u8>>>);

    impl Write for Sink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.borrow_mut().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn run(src: &str) -> String {
        let sink = Sink::default();
        let mut vm = Vm::new(&VmOptions::default(), Box::new(sink.clone()));
        vm.run_script(src.as_bytes(), "t.php");
        drop(vm);
        let out = sink.0.borrow().clone();
        String::from_utf8_lossy(&out).into_owned()
    }

    /// php-src fills every class's `default_properties_table` at link
    /// time: the literal of an inherited property is held once per class
    /// of the hierarchy (abstract parents and traits included), whether
    /// or not the class was ever instantiated.
    #[test]
    fn property_defaults_are_held_by_every_class_of_the_hierarchy() {
        let out = run("<?php
abstract class P { public $p = [1]; }
class Q extends P {}
class R extends Q {}
trait T { public $t = [2]; }
class U { use T; }
class V { use T; }
$q = new Q;
debug_zval_dump($q);
$r = new R;
debug_zval_dump($q);
$u = new U;
debug_zval_dump($u);
");
        assert_eq!(
            out,
            "object(Q)#1 (1) refcount(2){\n  [\"p\"]=>\n  array(1) packed refcount(4){\n    [0]=>\n    int(1)\n  }\n}\n\
             object(Q)#1 (1) refcount(2){\n  [\"p\"]=>\n  array(1) packed refcount(5){\n    [0]=>\n    int(1)\n  }\n}\n\
             object(U)#3 (1) refcount(2){\n  [\"t\"]=>\n  array(1) packed refcount(4){\n    [0]=>\n    int(2)\n  }\n}\n"
        );
    }

    /// A static property default is held by the declaring class's
    /// `default_static_members_table` and by its `static_members_table`;
    /// an inheriting class holds `IS_INDIRECT`, a trait-using class a
    /// copy of both.
    #[test]
    fn static_property_defaults_are_held_once_per_declaring_class() {
        let out = run("<?php
class H { public static $s = [1]; }
class I extends H {}
class J extends H { public static $s = [2]; }
trait T { public static $t = [3]; }
class U { use T; }
debug_zval_dump(H::$s);
debug_zval_dump(I::$s);
debug_zval_dump(J::$s);
debug_zval_dump(U::$t);
");
        assert_eq!(
            out,
            "array(1) packed refcount(3){\n  [0]=>\n  int(1)\n}\n\
             array(1) packed refcount(3){\n  [0]=>\n  int(1)\n}\n\
             array(1) packed refcount(3){\n  [0]=>\n  int(2)\n}\n\
             array(1) packed refcount(4){\n  [0]=>\n  int(3)\n}\n"
        );
    }

    /// A class constant's value is held by its `zend_class_constant`
    /// alone (shared with subclasses, copied per trait-using class) plus
    /// the fetched temporary; fetches php-src cannot substitute at compile
    /// time (class declared later, `static::`, a variable class name, a
    /// trait user) show exactly that.
    #[test]
    fn class_constants_are_held_once_per_class_constant() {
        let out = run("<?php
debug_zval_dump(W::X);
class W { const X = [5]; }
class C { const X = [1]; const array Y = [2]; }
class D extends C { static function f() { debug_zval_dump(static::X); } }
trait T { const K = [3]; }
class U { use T; }
class V { use T; }
D::f();
$c = 'C';
debug_zval_dump($c::Y);
debug_zval_dump(V::K);
");
        assert_eq!(
            out,
            "array(1) packed refcount(2){\n  [0]=>\n  int(5)\n}\n\
             array(1) packed refcount(2){\n  [0]=>\n  int(1)\n}\n\
             array(1) packed refcount(2){\n  [0]=>\n  int(2)\n}\n\
             array(1) packed refcount(4){\n  [0]=>\n  int(3)\n}\n"
        );
    }

    /// An alias is the same class entry (one default table); a promoted
    /// constructor property has no default in the class.
    #[test]
    fn aliases_and_promoted_properties_add_no_handles() {
        let out = run("<?php
class A { public $a = [1]; }
class_alias('A', 'AA');
class B extends A {}
$b = new B;
debug_zval_dump($b);
class P { function __construct(public $a = [7]) {} }
$p = new P;
debug_zval_dump($p);
");
        assert_eq!(
            out,
            "object(B)#1 (1) refcount(2){\n  [\"a\"]=>\n  array(1) packed refcount(3){\n    [0]=>\n    int(1)\n  }\n}\n\
             object(P)#2 (1) refcount(2){\n  [\"a\"]=>\n  array(1) packed refcount(2){\n    [0]=>\n    int(7)\n  }\n}\n"
        );
    }
}
