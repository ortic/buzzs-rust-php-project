// Derived from php-src ext/standard/var_unserializer.re. Similarity metric to original: 18%
//   Copyright © The PHP Group and Contributors. Author: Sascha Schumann <sascha@schumann.cx>
// Rust port: Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// SPDX-License-Identifier: BSD-3-Clause
//! `serialize()` / `unserialize()` (`ext/standard/var.c`,
//! `ext/standard/var_unserializer.re`).
//!
//! Like php-src, nested calls share one serialization context: a
//! `serialize()` made from `Serializable::serialize()` continues the outer
//! numbering (back-references work across the boundary), and an
//! `unserialize()` made from `Serializable::unserialize()` sees the outer
//! `var_hash`; calls made from `__sleep()`, `__serialize()`, `__wakeup()`,
//! `__unserialize()` and autoloaders get a fresh one (`serialize_lock`).
//!
//! Most texts are built from the inside out, without a `var_hash`
//! ([`Direct`]). When something has to be said about a text, or the call is
//! inside another one, user code can see what is there so far: then
//! [`Unserializer`] reads it as php-src does, each value in its place
//! ([`Spot`]).

mod direct;
mod places;

use super::util::{arr, s};
use crate::class::{cflags, Class, PropInfo};
use crate::func::{flags, Args};
use crate::object;
use crate::typecheck::{given_type, TypeCtx};
use crate::vm::{Throw, Vm, VmResult};
use direct::{Answer, Answers, Direct, Scalars};
use php_runtime::dump::{broken_property_name, unmangle_property_name};
use php_runtime::float::{format_double_buf, precision_digits, zend_gcvt, DoubleBuf};
use php_runtime::numeric::{handle_numeric_str, strtod};
use php_runtime::serialize::{AllowedClasses, UnserializeOptions};
use php_runtime::string::ZStrBuilder;
use php_runtime::{ArrayKey, HashTable, Lent, Obj, PhpRef, PropertyPurpose, Value, ZArray, ZStr};
use php_runtime::{KeyOwned, KeyRef, Kind, Owned};
use places::{Holder, Spot};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

const E_WARNING: i64 = 2;
const E_NOTICE: i64 = 8;
const E_DEPRECATED: i64 = 8192;

const INCOMPLETE_CLASS: &str = "__PHP_Incomplete_Class";
const MAGIC_MEMBER: &str = "__PHP_Incomplete_Class_Name";
/// `HT_MAX_SIZE` (64-bit).
const HT_MAX_SIZE: i64 = 0x4000_0000;

// ---------------------------------------------------------------------------
// Shared state (`BG(serialize)`, `BG(unserialize)`, `BG(serialize_lock)`)
// ---------------------------------------------------------------------------

/// The hasher of the sets and maps keyed by an address (a value's, a
/// cell's), which `php_var_serialize`'s and `php_var_unserialize`'s
/// `var_hash` find by pointer: a 128-bit multiply fold of the address,
/// whose low and high bits both depend on every bit (the low bits of an
/// address are zero; the table takes its buckets from the low bits and its
/// tags from the high ones). The default `SipHash` cost ~460 instructions an
/// insert, one per value unserialized. Nothing iterates these in an order
/// that shows.
#[derive(Default, Clone, Copy)]
pub(crate) struct AddrHasher(u64);

impl std::hash::Hasher for AddrHasher {
    #[allow(clippy::cast_possible_truncation)] // folds the 128-bit product
    #[inline]
    fn finish(&self) -> u64 {
        let p = u128::from(self.0) * 0xf135_7aea_2e62_a9c5;
        (p as u64) ^ ((p >> 64) as u64)
    }

    fn write(&mut self, bytes: &[u8]) {
        // Only `usize` keys are hashed (`write_usize`); this keeps the
        // trait total.
        for &b in bytes {
            self.0 = self.0.rotate_left(8) ^ u64::from(b);
        }
    }

    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.0 = i as u64;
    }
}

pub(crate) type AddrMap<V> = HashMap<usize, V, std::hash::BuildHasherDefault<AddrHasher>>;

#[derive(Default)]
struct SerData {
    n: i64,
    /// Identity → `n` of the first occurrence (-1: failed `Serializable`).
    seen: AddrMap<i64>,
    /// Keeps registered values alive so their addresses stay unique.
    keep: Vec<Value>,
}

enum Dtor {
    /// Kept alive until the end (overwritten values).
    Keep(#[allow(dead_code)] Value),
    /// Delayed `__wakeup()`.
    Wakeup(Obj),
    /// Delayed `__unserialize($data)`.
    Unserialize(Obj, Value),
}

struct UnserData {
    /// The `var_hash`: where each value is (`None`: forgotten after a
    /// failure).
    values: Vec<Option<Spot>>,
    /// The arrays and objects they are in.
    holders: Vec<Holder>,
    roots: Vec<Value>,
    /// Typed properties whose values are being read.
    reading: Vec<Spot>,
    dtors: Vec<Dtor>,
    /// Lowercase allowed class names (`None`: all classes).
    allowed: Option<HashSet<Vec<u8>>>,
    cur_depth: i64,
    max_depth: i64,
}

type SerRc = Rc<RefCell<SerData>>;
type UnserRc = Rc<RefCell<UnserData>>;

thread_local! {
    static LOCK: Cell<u32> = const { Cell::new(0) };
    static SER: RefCell<(u32, Option<SerRc>)> = const { RefCell::new((0, None)) };
    static UNSER: RefCell<(u32, Option<UnserRc>)> = const { RefCell::new((0, None)) };
    static ABANDONED_SER: RefCell<Vec<SerRc>> = const { RefCell::new(Vec::new()) };
    static ABANDONED_UNSER: RefCell<Vec<UnserRc>> = const { RefCell::new(Vec::new()) };
    /// See [`Unserializer::put`].
    static LOST_REFERENCES: RefCell<Vec<Value>> = const { RefCell::new(Vec::new()) };
    /// The contexts opened by [`Vm::begin_unserialize_context`] (and
    /// whether each is the outermost), innermost last.
    static OPENED_UNSER: RefCell<Vec<(UnserRc, bool)>> = const { RefCell::new(Vec::new()) };
}

/// `php_basic_early_rinit()` / `PHP_RINIT(basic)`: discard contexts left
/// behind by a bailout before any request hooks can deserialize sessions.
fn request_startup(_vm: &mut Vm) {
    forget();
}

/// Drops the contexts, so that no block of theirs outlives the request
/// ([`Vm::request_reset`]).
pub(crate) fn forget() {
    LOCK.with(|l| l.set(0));
    let ser = SER.with(|s| std::mem::take(&mut *s.borrow_mut()));
    let unser = UNSER.with(|s| std::mem::take(&mut *s.borrow_mut()));
    let abandoned_ser = ABANDONED_SER.with(|s| std::mem::take(&mut *s.borrow_mut()));
    let abandoned_unser = ABANDONED_UNSER.with(|s| std::mem::take(&mut *s.borrow_mut()));
    let opened_unser = OPENED_UNSER.with(|s| std::mem::take(&mut *s.borrow_mut()));
    let lost = LOST_REFERENCES.with(|s| std::mem::take(&mut *s.borrow_mut()));
    drop((
        ser,
        unser,
        abandoned_ser,
        abandoned_unser,
        opened_unser,
        lost,
    ));
}

/// Request shutdown (`RSHUTDOWN`): what the contexts a bailout left
/// behind hold (the objects an aborted `unserialize()` made, the values a
/// `serialize()` kept) goes with the request, as php-src frees them with
/// the request's memory. The contexts themselves stay until the next
/// request's startup clears them ([`request_startup`]), where php-src
/// clears `BG(serialize)` and `BG(unserialize)`, or the VM is made ready
/// for it ([`forget`]); kept, those objects
/// would outlive the request, and a later request would get their
/// handles back while its own objects have them.
fn request_shutdown(_vm: &mut Vm) {
    fn release_ser(d: &SerRc) {
        if let Ok(mut d) = d.try_borrow_mut() {
            let keep = std::mem::take(&mut d.keep);
            d.seen.clear();
            drop(d);
            drop(keep);
        }
    }
    fn release_unser(d: &UnserRc) {
        if let Ok(mut d) = d.try_borrow_mut() {
            d.forget_all();
            let held = (std::mem::take(&mut d.roots), std::mem::take(&mut d.dtors));
            drop(d);
            without_root_recording(|| drop(held));
        }
    }
    let ser = SER.with(|s| s.borrow().1.clone());
    let unser = UNSER.with(|s| s.borrow().1.clone());
    let abandoned_ser = ABANDONED_SER.with(|s| s.borrow().clone());
    let abandoned_unser = ABANDONED_UNSER.with(|s| s.borrow().clone());
    let opened_unser: Vec<UnserRc> =
        OPENED_UNSER.with(|s| s.borrow().iter().map(|(d, _)| d.clone()).collect());
    for d in ser.iter().chain(&abandoned_ser) {
        release_ser(d);
    }
    for d in unser.iter().chain(&abandoned_unser).chain(&opened_unser) {
        release_unser(d);
    }
    let lost = LOST_REFERENCES.with(|l| std::mem::take(&mut *l.borrow_mut()));
    without_root_recording(|| drop(lost));
}

impl Vm {
    /// Opens a real serialization context, then abandons it as
    /// `zend_test_serialization_bailout()` does before `zend_bailout()`.
    pub fn serialization_bailout(&mut self, unserialize: bool, locked: bool) -> Throw {
        if unserialize {
            let (d, _) = unser_init(self);
            ABANDONED_UNSER.with(|u| u.borrow_mut().push(d));
        } else {
            let d = ser_init();
            ABANDONED_SER.with(|s| s.borrow_mut().push(d));
        }
        if locked {
            LOCK.with(|l| l.set(l.get() + 1));
        }
        Throw::Fatal
    }

    /// The actual `BG(serialize_lock)`, `BG(serialize)` and
    /// `BG(unserialize)` state exposed by `zend_test`.
    pub fn serialization_state(&self) -> ZArray {
        let (ser_level, ser_data) = SER.with(|s| {
            let s = s.borrow();
            (s.0, s.1.is_some())
        });
        let (unser_level, unser_data) = UNSER.with(|u| {
            let u = u.borrow();
            (u.0, u.1.is_some())
        });
        ZArray::from_pairs([
            ("lock", Value::Int(i64::from(LOCK.with(Cell::get)))),
            ("serialize_level", Value::Int(i64::from(ser_level))),
            ("serialize_data", Value::Bool(ser_data)),
            ("unserialize_level", Value::Int(i64::from(unser_level))),
            ("unserialize_data", Value::Bool(unser_data)),
        ])
    }
}

/// Runs `f` with `BG(serialize_lock)` raised (user callbacks get a fresh
/// context).
fn locked<R>(f: impl FnOnce() -> VmResult<R>) -> VmResult<R> {
    php_runtime::serialize::serialize_locked(|| {
        LOCK.with(|l| l.set(l.get() + 1));
        let r = f();
        if !matches!(r, Err(Throw::Fatal)) {
            LOCK.with(|l| l.set(l.get().saturating_sub(1)));
        }
        r
    })
}

fn is_locked() -> bool {
    LOCK.with(Cell::get) > 0
}

/// `php_var_serialize_init()`.
fn ser_init() -> SerRc {
    if is_locked() {
        return Rc::default();
    }
    SER.with(|s| {
        let mut s = s.borrow_mut();
        if s.0 == 0 || s.1.is_none() {
            let d: SerRc = Rc::default();
            *s = (1, Some(d.clone()));
            d
        } else {
            s.0 += 1;
            s.1.clone().unwrap_or_default()
        }
    })
}

/// `php_var_serialize_destroy()`.
fn ser_destroy() {
    if is_locked() {
        return;
    }
    SER.with(|s| {
        let mut s = s.borrow_mut();
        s.0 = s.0.saturating_sub(1);
        if s.0 == 0 {
            s.1 = None;
        }
    });
}

/// Whether a `serialize()` call now joins an active outer `serialize()`'s
/// `var_hash` (`BG(serialize).level > 0` without `BG(serialize_lock)`), e.g.
/// a nested `serialize()` inside `Serializable::serialize()` (bug #79031).
#[inline]
pub(crate) fn is_active() -> bool {
    SER.with(|s| {
        let s = s.borrow();
        s.0 > 0 && s.1.is_some()
    }) && !is_locked()
}

// ---------------------------------------------------------------------------
// serialize
// ---------------------------------------------------------------------------

/// `php_add_var_hash()` for a plain object: 0 for a first occurrence, else the
/// earlier number (or -1 for a failed `Serializable`).
fn add_var_hash_obj(d: &SerRc, o: &Obj) -> i64 {
    let mut d = d.borrow_mut();
    d.n += 1;
    let key = o.addr();
    if let Some(&id) = d.seen.get(&key) {
        return id;
    }
    let n = d.n;
    d.seen.insert(key, n);
    d.keep.push(Value::Object(o.clone()));
    0
}

/// `php_add_var_hash()` for a reference (`IS_REFERENCE`): 0 for a first
/// occurrence, else the earlier number (undoing the `n` increment unless -1).
fn add_var_hash_ref(d: &SerRc, r: &PhpRef) -> i64 {
    let mut d = d.borrow_mut();
    d.n += 1;
    let key = match r.borrow().kind() {
        Kind::Object(o) => o.addr(),
        _ => r.addr(),
    };
    if let Some(&id) = d.seen.get(&key) {
        if id != -1 {
            d.n -= 1;
        }
        return id;
    }
    let n = d.n;
    d.seen.insert(key, n);
    d.keep.push(Value::Reference(r.clone()));
    0
}

/// Appends `prefix`, the unsigned decimal digits of `u`, and `suffix` directly
/// into `buf` without allocating a `String`.
#[allow(clippy::inline_always)]
#[inline(always)]
fn put_unum(buf: &mut ZStrBuilder, prefix: &[u8], mut u: u64, suffix: &[u8]) {
    let mut tmp = [0u8; 32];
    let mut at = 0;
    for &b in prefix {
        tmp[at] = b;
        at += 1;
    }
    if u < 10 {
        #[allow(clippy::cast_possible_truncation)]
        {
            tmp[at] = b'0' + u as u8;
        }
        at += 1;
    } else if u < 100 {
        #[allow(clippy::cast_possible_truncation)]
        {
            tmp[at] = b'0' + (u / 10) as u8;
            tmp[at + 1] = b'0' + (u % 10) as u8;
        }
        at += 2;
    } else {
        let end = at + u.checked_ilog10().map_or(1, |l| l as usize + 1);
        let mut i = end;
        loop {
            i -= 1;
            #[allow(clippy::cast_possible_truncation)]
            let digit = (u % 10) as u8;
            tmp[i] = b'0' + digit;
            u /= 10;
            if u == 0 {
                break;
            }
        }
        at = end;
    }
    for &b in suffix {
        tmp[at] = b;
        at += 1;
    }
    buf.push_bytes(&tmp[..at]);
}

/// Appends `prefix`, the decimal digits of `n` and `suffix`, without the
/// `String` a `format!` makes.
#[allow(clippy::inline_always)]
#[inline(always)]
fn put_num(buf: &mut ZStrBuilder, prefix: &[u8], n: i64, suffix: &[u8]) {
    let mut tmp = [0u8; 32];
    let mut at = 0;
    for &b in prefix {
        tmp[at] = b;
        at += 1;
    }
    if n < 0 {
        tmp[at] = b'-';
        at += 1;
    }
    let mut u = n.unsigned_abs();
    if u < 10 {
        #[allow(clippy::cast_possible_truncation)]
        {
            tmp[at] = b'0' + u as u8;
        }
        at += 1;
    } else if u < 100 {
        #[allow(clippy::cast_possible_truncation)]
        {
            tmp[at] = b'0' + (u / 10) as u8;
            tmp[at + 1] = b'0' + (u % 10) as u8;
        }
        at += 2;
    } else {
        let end = at + u.checked_ilog10().map_or(1, |l| l as usize + 1);
        let mut i = end;
        loop {
            i -= 1;
            #[allow(clippy::cast_possible_truncation)]
            let digit = (u % 10) as u8;
            tmp[i] = b'0' + digit;
            u /= 10;
            if u == 0 {
                break;
            }
        }
        at = end;
    }
    for &b in suffix {
        tmp[at] = b;
        at += 1;
    }
    buf.push_bytes(&tmp[..at]);
}

/// [`put_unum`] of a length.
#[allow(clippy::inline_always)]
#[inline(always)]
fn put_len(buf: &mut ZStrBuilder, prefix: &[u8], n: usize, suffix: &[u8]) {
    put_unum(buf, prefix, u64::try_from(n).unwrap_or(u64::MAX), suffix);
}

#[inline]
fn put_long(buf: &mut ZStrBuilder, n: i64) {
    put_num(buf, b"i:", n, b";");
}

#[inline]
fn put_float(buf: &mut ZStrBuilder, f: f64, p: i32) {
    // `php_gcvt(d, (int) PG(serialize_precision), '.', 'E')`.
    buf.push_bytes(b"d:");
    if p != 0 && p <= 17 {
        let mut dbuf = DoubleBuf::new();
        if let Some(bytes) = format_double_buf(f, i64::from(p), false, &mut dbuf) {
            buf.push_bytes(bytes);
            buf.push(b';');
            return;
        }
    }
    buf.push_bytes(zend_gcvt(f, p, b'.', b'E').as_bytes());
    buf.push(b';');
}

#[inline]
fn put_string(buf: &mut ZStrBuilder, s: &[u8]) {
    put_len(buf, b"s:", s.len(), b":\"");
    buf.push_bytes(s);
    buf.push_bytes(b"\";");
}

#[inline]
fn put_key(buf: &mut ZStrBuilder, k: &ArrayKey) {
    match k.kind() {
        KeyRef::Int(i) => put_long(buf, *i),
        KeyRef::Str(s) => put_string(buf, s.as_bytes()),
    }
}

#[inline]
fn put_class_header(buf: &mut ZStrBuilder, name: &[u8]) {
    put_len(buf, b"O:", name.len(), b":\"");
    buf.push_bytes(name);
    buf.push_bytes(b"\":");
}

/// Writes a declared property's mangled key (`\0Class\0prop`, `\0*\0prop`, or
/// `prop`) directly into `buf` without allocating an intermediate `ZStr`.
#[inline]
fn put_prop_key(buf: &mut ZStrBuilder, pi: &PropInfo) {
    match pi.visibility() {
        flags::PRIVATE => {
            let cls = pi.class.as_bytes();
            let name = pi.name.as_bytes();
            put_len(buf, b"s:", 2 + cls.len() + name.len(), b":\"");
            buf.push(0);
            buf.push_bytes(cls);
            buf.push(0);
            buf.push_bytes(name);
            buf.push_bytes(b"\";");
        }
        flags::PROTECTED => {
            let name = pi.name.as_bytes();
            put_len(buf, b"s:", 3 + name.len(), b":\"");
            buf.push_bytes(b"\0*\0");
            buf.push_bytes(name);
            buf.push_bytes(b"\";");
        }
        _ => put_string(buf, pi.name.as_bytes()),
    }
}

/// The class name an incomplete object stands for (`php_lookup_class_name`):
/// none when it has become a reference, which is not looked through.
pub(super) fn incomplete_name(o: &Obj) -> Option<ZStr> {
    let d = object::data(o);
    let dynp = d.dynamic.borrow();
    match dynp
        .as_ref()?
        .get(&ArrayKey::Str(ZStr::from(MAGIC_MEMBER)))?
        .kind()
    {
        Kind::Str(s) => Some(s.clone()),
        _ => None,
    }
}

pub(crate) fn is_incomplete(cls: &Class) -> bool {
    cls.lc_name.as_bytes() == b"__php_incomplete_class"
}

/// General framed `serialize()` writer directly into [`ZStrBuilder`].
///
/// # Observability invariants
/// - **`serialize_precision`:** hoisted once in [`Serializer::new`] from
///   `vm.serialize_precision` and refreshed after every user callback
///   (`__serialize`, `Serializable::serialize`, `__sleep`, error handlers,
///   `serialize_table` lazy initializers) so mid-call `ini_set()` changes take
///   effect immediately without per-float INI hash lookups.
/// - **Stack depth (`Depth::enter`):** skipped on non-recursive leaf scalars
///   (`Null`, `Bool`, `Int`, `Float`, `Str`, `Resource`) and entered on every
///   recursive `Array`, `Object`, and `rc >= 2` `Reference`.
/// - **COW & GC roots (`Lent<ZArray>`):** active arrays are pinned with a
///   single `Lent::new(a.clone())` handle (matching C's `GC_TRY_ADDREF` /
///   `GC_TRY_DTOR_NO_REF`), preventing in-place mutation during callbacks
///   without buffering spurious GC roots in `gc_status()['roots']`.
struct Serializer<'a> {
    buf: ZStrBuilder,
    d: &'a SerRc,
    precision: i32,
}

impl<'a> Serializer<'a> {
    #[inline]
    fn new(vm: &Vm, d: &'a SerRc) -> Self {
        Self {
            buf: ZStrBuilder::with_capacity(64),
            d,
            precision: precision_digits(vm.serialize_precision),
        }
    }

    #[inline]
    fn refresh_precision(&mut self, vm: &Vm) {
        self.precision = precision_digits(vm.serialize_precision);
    }

    /// Writes a leaf scalar (`Null`, `Undef`, `Bool`, `Int`, `Float`, `Str`,
    /// `Resource`) directly from `&Value`: zero `Value::clone()`, zero
    /// `Depth::enter()`, and only increments `var_hash->n`.
    #[inline]
    fn scalar_val(&mut self, v: &Value) {
        self.d.borrow_mut().n += 1;
        match v.kind() {
            Kind::Bool(false) => self.buf.push_bytes(b"b:0;"),
            Kind::Bool(true) => self.buf.push_bytes(b"b:1;"),
            Kind::Undef | Kind::Null => self.buf.push_bytes(b"N;"),
            Kind::Int(i) => put_long(&mut self.buf, *i),
            Kind::Float(f) => put_float(&mut self.buf, *f, self.precision),
            Kind::Str(s) => put_string(&mut self.buf, s.as_bytes()),
            Kind::Resource(_) | Kind::Reference(_) => self.buf.push_bytes(b"i:0;"),
            Kind::Array(_) | Kind::Object(_) => unreachable!(),
        }
    }

    /// Serializes an array/property element `v`, unwrapping a unique (`rc == 1`)
    /// reference without cloning leaf scalars.
    #[inline]
    fn elem(&mut self, vm: &mut Vm, parent: Option<&ZArray>, v: &Value) -> VmResult<()> {
        match v.kind() {
            Kind::Reference(r) if r.refcount() == 1 => {
                let inner = r.borrow();
                match inner.kind() {
                    Kind::Array(a) => {
                        if parent.is_some_and(|p| ZArray::ptr_eq(p, a)) {
                            self.d.borrow_mut().n += 1;
                            self.buf.push_bytes(b"N;");
                            return Ok(());
                        }
                        let held = Lent::new(a.clone());
                        drop(inner);
                        self.array_val(vm, &held)
                    }
                    Kind::Object(o) => {
                        let held = o.clone();
                        drop(inner);
                        self.object_val(vm, &held)
                    }
                    _ => {
                        self.scalar_val(&inner);
                        Ok(())
                    }
                }
            }
            Kind::Array(a) => {
                if parent.is_some_and(|p| ZArray::ptr_eq(p, a)) {
                    self.d.borrow_mut().n += 1;
                    self.buf.push_bytes(b"N;");
                    return Ok(());
                }
                self.array_val(vm, a)
            }
            Kind::Object(o) => self.object_val(vm, o),
            Kind::Reference(r) => self.ref_val(vm, r),
            _ => {
                self.scalar_val(v);
                Ok(())
            }
        }
    }

    /// `php_var_serialize_nested_data()`.
    fn nested(
        &mut self,
        vm: &mut Vm,
        parent: Option<&ZArray>,
        t: &ZArray,
        count: usize,
        mut skip_magic: bool,
    ) -> VmResult<()> {
        put_len(&mut self.buf, b"", count, b":{");
        if count > 0 {
            if !skip_magic && t.is_packed() {
                let used = t.used() as usize;
                if used > 0 {
                    // SAFETY: callers pin `t` with an owned/lent `ZArray`
                    // handle so COW prevents in-place mutation during any user
                    // callbacks; `t.is_packed()` and `used > 0` guarantee
                    // `packed_slots()` holds `used` initialised `Value` slots.
                    let slice = unsafe { std::slice::from_raw_parts(t.packed_slots(), used) };
                    if t.is_without_holes() {
                        for (idx, v) in slice.iter().enumerate() {
                            put_unum(
                                &mut self.buf,
                                b"i:",
                                u64::try_from(idx).unwrap_or(u64::MAX),
                                b";",
                            );
                            self.elem(vm, parent, v)?;
                        }
                    } else {
                        for (idx, v) in slice.iter().enumerate() {
                            if v.is_undef() {
                                continue;
                            }
                            put_unum(
                                &mut self.buf,
                                b"i:",
                                u64::try_from(idx).unwrap_or(u64::MAX),
                                b";",
                            );
                            self.elem(vm, parent, v)?;
                        }
                    }
                }
            } else {
                for (k, v) in t {
                    if skip_magic
                        && matches!(k.kind(), KeyRef::Str(s) if s.as_bytes() == MAGIC_MEMBER.as_bytes())
                    {
                        skip_magic = false;
                        continue;
                    }
                    put_key(&mut self.buf, k);
                    self.elem(vm, parent, v)?;
                }
            }
        }
        self.buf.push(b'}');
        Ok(())
    }

    fn array_val(&mut self, vm: &mut Vm, a: &ZArray) -> VmResult<()> {
        let Some(_depth) = super::dump::Depth::enter(vm) else {
            return Err(super::dump::stack_size_error(vm));
        };
        self.d.borrow_mut().n += 1;
        if a.is_empty() {
            self.buf.push_bytes(b"a:0:{}");
            return Ok(());
        }
        self.buf.push_bytes(b"a:");
        // Pin one handle without buffering a GC root (`GC_TRY_ADDREF` /
        // `GC_TRY_DTOR_NO_REF` in `ext/standard/var.c`).
        let held = Lent::new(a.clone());
        self.nested(vm, Some(&held), &held, held.len(), false)
    }

    fn object_val(&mut self, vm: &mut Vm, o: &Obj) -> VmResult<()> {
        let Some(_depth) = super::dump::Depth::enter(vm) else {
            return Err(super::dump::stack_size_error(vm));
        };
        let already = add_var_hash_obj(self.d, o);
        if already != 0 {
            if already == -1 {
                self.buf.push_bytes(b"N;");
            } else {
                put_num(&mut self.buf, b"r:", already, b";");
            }
            return Ok(());
        }
        let held = o.clone();
        self.object(vm, &held)
    }

    fn ref_val(&mut self, vm: &mut Vm, r: &PhpRef) -> VmResult<()> {
        let Some(_depth) = super::dump::Depth::enter(vm) else {
            return Err(super::dump::stack_size_error(vm));
        };
        let already = add_var_hash_ref(self.d, r);
        if already != 0 {
            if already == -1 {
                self.buf.push_bytes(b"N;");
            } else {
                put_num(&mut self.buf, b"R:", already, b";");
            }
            return Ok(());
        }
        // Dereference: drop `PhpRef` borrow before recursing into containers so
        // user callbacks can safely read/write `r`; scalars write inline.
        let inner = r.borrow();
        match inner.kind() {
            Kind::Array(a) => {
                if a.is_empty() {
                    self.buf.push_bytes(b"a:0:{}");
                    return Ok(());
                }
                let held = Lent::new(a.clone());
                drop(inner);
                self.buf.push_bytes(b"a:");
                self.nested(vm, Some(&held), &held, held.len(), false)
            }
            Kind::Object(o) => {
                let held = o.clone();
                drop(inner);
                self.object(vm, &held)
            }
            Kind::Bool(false) => {
                self.buf.push_bytes(b"b:0;");
                Ok(())
            }
            Kind::Bool(true) => {
                self.buf.push_bytes(b"b:1;");
                Ok(())
            }
            Kind::Undef | Kind::Null => {
                self.buf.push_bytes(b"N;");
                Ok(())
            }
            Kind::Int(i) => {
                put_long(&mut self.buf, *i);
                Ok(())
            }
            Kind::Float(f) => {
                put_float(&mut self.buf, *f, self.precision);
                Ok(())
            }
            Kind::Str(s) => {
                put_string(&mut self.buf, s.as_bytes());
                Ok(())
            }
            Kind::Resource(_) | Kind::Reference(_) => {
                self.buf.push_bytes(b"i:0;");
                Ok(())
            }
        }
    }

    /// `php_var_serialize_intern()`.
    fn value(&mut self, vm: &mut Vm, v: &Value) -> VmResult<()> {
        match v.kind() {
            Kind::Array(a) => self.array_val(vm, a),
            Kind::Object(o) => self.object_val(vm, o),
            Kind::Reference(r) => self.ref_val(vm, r),
            _ => {
                self.scalar_val(v);
                Ok(())
            }
        }
    }

    #[allow(clippy::too_many_lines)]
    fn object(&mut self, vm: &mut Vm, o: &Obj) -> VmResult<()> {
        let cls = object::class_of(o).clone();
        if not_serializable(&cls) {
            return Err(vm.make_throw(
                "Exception",
                &format!(
                    "Serialization of '{}' is not allowed",
                    cls.name.to_string_lossy()
                ),
            ));
        }
        if cls.is_enum() {
            let case = vm.enum_case_name(o).unwrap_or_default();
            put_len(
                &mut self.buf,
                b"E:",
                cls.name.len() + 1 + case.len(),
                b":\"",
            );
            self.buf.push_bytes(cls.name.as_bytes());
            self.buf.push(b':');
            self.buf.push_bytes(case.as_bytes());
            self.buf.push_bytes(b"\";");
            return Ok(());
        }
        // `__serialize()` (or a native equivalent).
        let native = cls.hooks.as_ref().and_then(|h| h.serialize);
        if native.is_some() || cls.magic.serialize.is_some() {
            let data = if let Some(m) = cls.magic.serialize.clone() {
                let r = locked(|| vm.call_method(o, &m, Vec::new()))?;
                self.refresh_precision(vm);
                match r.deref().into_owned() {
                    Owned::Array(a) => Some(a),
                    _ => {
                        return Err(vm.make_throw(
                            "TypeError",
                            &format!(
                                "{}::__serialize() must return an array",
                                object::display_name(&cls.name)
                            ),
                        ))
                    }
                }
            } else if let Some(f) = native {
                let r = locked(|| f(vm, o))?;
                self.refresh_precision(vm);
                r
            } else {
                None
            };
            if let Some(data) = data {
                put_class_header(&mut self.buf, cls.name.as_bytes());
                self.nested(vm, None, &data, data.len(), false)?;
                return Ok(());
            }
        }
        // `Serializable` (`zend_user_serialize`): no lock, nested
        // `serialize()` calls share this context.
        if cls.instance_of_name(b"serializable") && !is_incomplete(&cls) {
            let r = vm.call_method_name(o, "serialize", Vec::new())?;
            self.refresh_precision(vm);
            match r.into_owned() {
                Owned::Str(data) => {
                    put_len(&mut self.buf, b"C:", cls.name.len(), b":\"");
                    self.buf.push_bytes(cls.name.as_bytes());
                    put_len(&mut self.buf, b"\":", data.len(), b":{");
                    self.buf.push_bytes(data.as_bytes());
                    self.buf.push(b'}');
                }
                Owned::Undef | Owned::Null => {
                    // Later references to this object become `N;`.
                    if let Some(id) = self.d.borrow_mut().seen.get_mut(&o.addr()) {
                        *id = -1;
                    }
                    self.buf.push_bytes(b"N;");
                }
                _ => {
                    return Err(vm.make_throw(
                        "Exception",
                        &format!("{}::serialize() must return a string or NULL", cls.name),
                    ))
                }
            }
            return Ok(());
        }
        if !is_incomplete(&cls) {
            if let Some(m) = cls.magic.sleep.clone() {
                let r = locked(|| vm.call_method(o, &m, Vec::new()))?;
                self.refresh_precision(vm);
                let Owned::Array(names) = r.deref().into_owned() else {
                    vm.docref(
                        E_WARNING,
                        &format!(
                            "{}::__sleep() should return an array only containing the names of instance-variables to serialize",
                            cls.name
                        ),
                    )?;
                    self.refresh_precision(vm);
                    self.buf.push_bytes(b"N;");
                    return Ok(());
                };
                let props = Self::sleep_props(vm, o, &cls, &names)?;
                self.refresh_precision(vm);
                put_class_header(&mut self.buf, cls.name.as_bytes());
                let t = ZArray::from_table(props);
                self.nested(vm, None, &t, t.len(), false)?;
                return Ok(());
            }
        }
        let (name, incomplete) = if is_incomplete(&cls) {
            (
                incomplete_name(o).unwrap_or_else(|| ZStr::from(INCOMPLETE_CLASS)),
                true,
            )
        } else {
            (cls.name.clone(), false)
        };
        put_class_header(&mut self.buf, name.as_bytes());
        let d = object::data(o);
        let special = object::oflags::LAZY
            | object::oflags::STALE_PROPS
            | object::oflags::PROP_ORDER
            | object::oflags::EXTRA
            | object::oflags::TAIL_STATE
            | object::oflags::INLINE_NATIVE;
        if !incomplete && cls.hooks.is_none() && d.flags.get() & special == 0 {
            if cls.props.is_empty() {
                // `stdClass` / dynamic-only plain object: pin `dynamic` via
                // `Lent<ZArray>` without rebuilding a property table.
                let dyn_arr = d.dynamic.borrow().clone().map(Lent::new);
                return match dyn_arr {
                    Some(t) if !t.is_empty() => self.nested(vm, None, &t, t.len(), false),
                    _ => {
                        self.buf.push_bytes(b"0:{}");
                        Ok(())
                    }
                };
            }
            if d.dynamic
                .borrow()
                .as_deref()
                .is_none_or(HashTable::is_empty)
            {
                // Plain declared-property object with only leaf scalar values:
                // no callback can run while `slots` is borrowed, avoiding
                // `serialize_table()`'s `Vec` + `HashTable` + mangled-key copies.
                let slots = d.slots.borrow();
                let mut count = 0usize;
                let mut all_plain_scalars = true;
                for pi in &cls.props {
                    if pi.hooks.is_some() || pi.is_virtual() || pi.flags & flags::STATIC != 0 {
                        all_plain_scalars = false;
                        break;
                    }
                    if let Some(val) = slots.get(pi.slot as usize).and_then(Value::as_opt) {
                        if matches!(
                            val.kind(),
                            Kind::Array(_) | Kind::Object(_) | Kind::Reference(_)
                        ) {
                            all_plain_scalars = false;
                            break;
                        }
                        count += 1;
                    }
                }
                if all_plain_scalars {
                    if count == 0 {
                        self.buf.push_bytes(b"0:{}");
                    } else {
                        put_len(&mut self.buf, b"", count, b":{");
                        for pi in &cls.props {
                            if let Some(val) = slots.get(pi.slot as usize).and_then(Value::as_opt) {
                                put_prop_key(&mut self.buf, pi);
                                self.scalar_val(val);
                            }
                        }
                        self.buf.push(b'}');
                    }
                    return Ok(());
                }
            }
        }
        let t = Lent::new(serialize_table(vm, o)?);
        self.refresh_precision(vm);
        let mut count = t.len();
        if count > 0 && incomplete {
            count -= 1;
        }
        self.nested(vm, None, &t, count, incomplete)
    }

    /// `php_var_serialize_get_sleep_props()`.
    fn sleep_props(vm: &mut Vm, o: &Obj, cls: &Rc<Class>, names: &ZArray) -> VmResult<HashTable> {
        let props = Lent::new(serialize_table(vm, o)?);
        let mut out = HashTable::new();
        for (_, nv) in names {
            let nv = nv.deref();
            if !nv.ty_in(php_runtime::tymask::STRING) {
                vm.docref(
                    E_WARNING,
                    &format!(
                        "{}::__sleep() should return an array only containing the names of instance-variables to serialize",
                        cls.name
                    ),
                )?;
            }
            let name = vm.to_zstr(&nv)?;
            let mut priv_name = vec![0];
            priv_name.extend_from_slice(cls.name.as_bytes());
            priv_name.push(0);
            priv_name.extend_from_slice(name.as_bytes());
            let mut prot_name = b"\0*\0".to_vec();
            prot_name.extend_from_slice(name.as_bytes());
            let mut done = false;
            for cand in [name.as_bytes().to_vec(), priv_name, prot_name] {
                let key = ArrayKey::Str(ZStr::from(cand.as_slice()));
                if let Some(v) = props.get(&key) {
                    if out.get(&key).is_some() {
                        vm.docref(
                            E_WARNING,
                            &format!(
                                "\"{}\" is returned from __sleep() multiple times",
                                name.to_string_lossy()
                            ),
                        )?;
                    } else {
                        out.insert(key, v.clone());
                    }
                    done = true;
                    break;
                }
                if uninit_typed(o, cls, &cand) {
                    done = true;
                    break;
                }
            }
            if !done {
                vm.docref(
                    E_WARNING,
                    &format!(
                        "\"{}\" returned as member variable from __sleep() but does not exist",
                        name.to_string_lossy()
                    ),
                )?;
            }
        }
        Ok(out)
    }
}

/// `zend_get_properties_for(ZEND_PROP_PURPOSE_SERIALIZE)`: an uninitialized
/// lazy object created with `SKIP_INITIALIZATION_ON_SERIALIZE` serializes
/// its raw properties instead of being initialized.
fn serialize_table(vm: &mut Vm, o: &Obj) -> VmResult<ZArray> {
    const SKIP_INITIALIZATION_ON_SERIALIZE: i64 = 8;
    let skip = object::data(o).extra().is_some_and(|e| {
        e.lazy
            .borrow()
            .as_ref()
            .is_some_and(|i| !i.initialized && i.options & SKIP_INITIALIZATION_ON_SERIALIZE != 0)
    });
    if skip {
        let mut t = HashTable::new();
        for (k, v, _) in vm.object_prop_table(o, false) {
            if let Some(v) = v {
                t.insert(k, v);
            }
        }
        return Ok(ZArray::from_table(t));
    }
    Ok(vm
        .props_for(o, PropertyPurpose::Serialize)?
        .unwrap_or_default())
}

/// Whether the (mangled) name is a declared typed property that is
/// uninitialized (silently skipped by `__sleep()`).
fn uninit_typed(o: &Obj, cls: &Class, mangled: &[u8]) -> bool {
    let Some(pi) = declared_exact(cls, mangled) else {
        return false;
    };
    pi.ty.is_some()
        && object::data(o)
            .slots
            .borrow()
            .get(pi.slot as usize)
            .is_none_or(Value::is_undef)
}

/// The declared property whose mangled name is exactly `key`.
fn declared_exact<'c>(cls: &'c Class, key: &[u8]) -> Option<&'c Rc<PropInfo>> {
    let (c, name) = unmangle_property_name(key);
    cls.props.iter().find(|p| {
        if p.flags & flags::STATIC != 0 || p.name.as_bytes() != name {
            return false;
        }
        let vis = p.visibility();
        match c {
            None => vis == flags::PUBLIC,
            Some(b"*") => vis == flags::PROTECTED,
            Some(cn) => vis == flags::PRIVATE && p.class.as_bytes() == cn,
        }
    })
}

impl Vm {
    /// `PHP_VAR_SERIALIZE_INIT`, one `php_var_serialize()` per value, then
    /// `PHP_VAR_SERIALIZE_DESTROY` (the session serializers'
    /// `PS_ENCODE_LOOP`): the values share one `var_hash`, so later ones
    /// back-reference earlier ones, and a `serialize()` made from a
    /// `Serializable::serialize()` meanwhile joins it (bug #79031). The
    /// values are taken as stored in an array (a reference nobody else
    /// holds is a plain value). Returns one payload per value.
    pub fn serialize_values(&mut self, values: &[&Value]) -> VmResult<Vec<Vec<u8>>> {
        php_runtime::serialize::serialize_isolated(|| {
            let saved_ser = SER.with(|s| std::mem::take(&mut *s.borrow_mut()));
            let saved_lock = LOCK.with(|l| l.replace(0));
            struct VmSerGuard {
                ser: (u32, Option<SerRc>),
                lock: u32,
            }
            impl Drop for VmSerGuard {
                fn drop(&mut self) {
                    SER.with(|s| *s.borrow_mut() = self.ser.clone());
                    LOCK.with(|l| l.set(self.lock));
                }
            }
            let _guard = VmSerGuard {
                ser: saved_ser,
                lock: saved_lock,
            };
            let d = ser_init();
            let mut out = Vec::with_capacity(values.len());
            for v in values {
                let mut s = Serializer::new(self, &d);
                match s.elem(self, None, v) {
                    Ok(()) => out.push(s.buf.as_bytes().to_vec()),
                    Err(Throw::Fatal) => {
                        ABANDONED_SER.with(|s| s.borrow_mut().push(d.clone()));
                        return Err(Throw::Fatal);
                    }
                    Err(t) => {
                        ser_destroy();
                        return Err(t);
                    }
                }
            }
            ser_destroy();
            Ok(out)
        })
    }
}

#[allow(clippy::many_single_char_names)]
fn serialize(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let d = ser_init();
    let mut s = Serializer::new(vm, &d);
    // The root: a by-value argument is never a reference.
    let root = a.values.first().unwrap_or(Value::null_ref());
    let r = match root.kind() {
        Kind::Reference(rf) => {
            let deref = rf.get();
            s.value(vm, &deref)
        }
        _ => s.value(vm, root),
    };
    if matches!(r, Err(Throw::Fatal)) {
        ABANDONED_SER.with(|s| s.borrow_mut().push(d.clone()));
        return Err(Throw::Fatal);
    }
    ser_destroy();
    r?;
    Ok(Value::Str(s.buf.finish()))
}

// ---------------------------------------------------------------------------
// unserialize
// ---------------------------------------------------------------------------

/// `zend_is_valid_class_name()`.
fn valid_class_name(name: &[u8]) -> bool {
    name.iter()
        .all(|&c| c.is_ascii_alphanumeric() || c == b'_' || c == b'\\' || c >= 0x80)
}

struct Cursor<'a> {
    data: &'a [u8],
    pos: usize,
}

impl Cursor<'_> {
    #[inline]
    fn at(&self, i: usize) -> u8 {
        self.data.get(i).copied().unwrap_or(0)
    }

    fn max(&self) -> usize {
        self.data.len()
    }

    /// `uiv = [0-9]+` at `i`; (value, end).
    fn uiv(&self, i: usize) -> Option<(u64, usize)> {
        let mut j = i;
        let mut v: u64 = 0;
        while j < self.data.len() && self.data[j].is_ascii_digit() {
            v = v
                .wrapping_mul(10)
                .wrapping_add(u64::from(self.data[j] - b'0'));
            j += 1;
        }
        (j > i).then_some((v, j))
    }

    /// `parse_iv2()`: optional sign, digits; the number, where it ends, and
    /// whether it is in range.
    fn parse_iv2(&self, i: usize) -> (i64, usize, bool) {
        let mut j = i;
        let neg = self.at(j) == b'-';
        if matches!(self.at(j), b'+' | b'-') {
            j += 1;
        }
        while self.at(j) == b'0' && j < self.data.len() {
            j += 1;
        }
        let start = j;
        let mut v: u128 = 0;
        while j < self.data.len() && self.data[j].is_ascii_digit() {
            v = (v * 10 + u128::from(self.data[j] - b'0')).min(u128::from(u64::MAX) + 1);
            j += 1;
        }
        let limit: u128 = if neg { 1 << 63 } else { (1 << 63) - 1 };
        // MAX_LENGTH_OF_LONG - 1 = 19 digits at most.
        if j - start > 19 || v > limit {
            return (if neg { i64::MIN } else { i64::MAX }, j, false);
        }
        #[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)]
        let r = if neg {
            (v as u64).wrapping_neg() as i64
        } else {
            v as i64
        };
        (r, j, true)
    }

    /// End of a `d:` payload matching `iv | nv | nvexp`.
    fn float_end(&self, i: usize) -> Option<usize> {
        let mut j = i;
        if matches!(self.at(j), b'+' | b'-') {
            j += 1;
        }
        let int_start = j;
        while j < self.data.len() && self.data[j].is_ascii_digit() {
            j += 1;
        }
        let int_digits = j - int_start;
        let mut is_nv = false;
        if self.at(j) == b'.' {
            let f = j + 1;
            let mut k = f;
            while k < self.data.len() && self.data[k].is_ascii_digit() {
                k += 1;
            }
            if int_digits == 0 && k == f {
                return None;
            }
            j = k;
            is_nv = true;
        } else if int_digits == 0 {
            return None;
        }
        let _ = is_nv;
        if matches!(self.at(j), b'e' | b'E') {
            let mut k = j + 1;
            if matches!(self.at(k), b'+' | b'-') {
                k += 1;
            }
            let (_, e) = self.uiv(k)?;
            j = e;
        }
        Some(j)
    }
}

/// What a parse step produced (`return 0` is `None`).
type Step = VmResult<Option<Value>>;

struct Unserializer<'a> {
    cur: Cursor<'a>,
    d: UnserRc,
    /// What [`Direct`] learned about classes before it gave up on the text.
    answers: Answers,
    /// What a handler threw ([`Self::say`]).
    pending: Option<Obj>,
}

impl<'a> Unserializer<'a> {
    fn new(data: &'a [u8], pos: usize, d: UnserRc, answers: Answers) -> Self {
        Self {
            cur: Cursor { data, pos },
            d,
            answers,
            pending: None,
        }
    }

    /// The reader of usual scalars, at `pos` of the same text.
    #[inline]
    fn scalars_at(&self, pos: usize) -> Scalars<'a> {
        Scalars {
            data: self.cur.data,
            pos,
        }
    }

    /// What [`Direct`] was told about the class the text names at `at`.
    fn answer(&mut self, at: usize) -> Option<Answer> {
        if self.answers.first()?.0 != at {
            return None;
        }
        Some(self.answers.remove(0).1)
    }

    /// `N;`, `b:`, `i:`, `d:` and `s:` in their usual forms; the rest (and
    /// what is wrong) is [`Self::scalar`]'s.
    #[inline]
    fn quick_scalar(&mut self) -> Option<Value> {
        let mut p = self.scalars_at(self.cur.pos);
        let v = p.scalar()?;
        self.cur.pos = p.pos;
        Some(v)
    }
}

#[cold]
fn warn_depth(vm: &mut Vm, max: i64) -> VmResult<()> {
    vm.docref(
        E_WARNING,
        &format!(
            "Maximum depth of {max} exceeded. The depth limit can be changed using the max_depth unserialize() option or the unserialize_max_depth ini setting"
        ),
    )
}

impl Unserializer<'_> {
    /// Reports something and goes on. What a handler throws doesn't stop
    /// php-src's parser: with an exception pending the rest is read as before,
    /// but nothing is reported and no user function called.
    fn say(&mut self, report: impl FnOnce() -> VmResult<()>) -> VmResult<()> {
        if self.pending.is_some() {
            return Ok(());
        }
        match report() {
            Err(Throw::Exception(e)) => {
                self.pending = Some(e);
                Ok(())
            }
            said => said,
        }
    }

    /// `parse_iv2()`, which warns on overflow.
    fn parse_iv2(&mut self, vm: &mut Vm, i: usize) -> VmResult<(i64, usize)> {
        let (v, end, in_range) = self.cur.parse_iv2(i);
        if !in_range {
            self.say(|| vm.docref(E_WARNING, "Numerical result out of range"))?;
        }
        Ok((v, end))
    }

    /// The outcome of a whole text, an exception from [`Self::say`] included;
    /// and whether it was read to its end.
    fn finish(&mut self, parsed: VmResult<bool>) -> (VmResult<bool>, bool) {
        let complete = matches!(parsed, Ok(true));
        let parsed = match (parsed, self.pending.take()) {
            (Err(Throw::Exception(e)), Some(p)) => {
                crate::exceptions::chain_previous(&e, &p);
                Err(Throw::Exception(e))
            }
            (Ok(_), Some(p)) => Err(Throw::Exception(p)),
            (parsed, _) => parsed,
        };
        (parsed, complete)
    }

    fn push_dtor(&self, d: Dtor) {
        self.d.borrow_mut().dtors.push(d);
    }

    /// Puts `v` in the place `at`.
    fn put(&self, at: &Spot, v: Value) {
        let old = self.d.borrow_mut().with(at, |s| s.replace(v));
        if let Some(old) = old.filter(|old| old.ty_in(php_runtime::tymask::REFERENCE)) {
            // An `unserialize('R:3;')` in an error handler made a reference of
            // the place: php-src writes over it, and one count of the reference
            // too many stays (whoever else holds it shows it as `&`).
            LOST_REFERENCES.with(|l| l.borrow_mut().push(old));
        }
    }

    fn enter_depth(&mut self, vm: &mut Vm) -> VmResult<bool> {
        let (cur, max) = {
            let d = self.d.borrow();
            (d.cur_depth, d.max_depth)
        };
        if max > 0 && cur >= max {
            self.say(|| warn_depth(vm, max))?;
            return Ok(false);
        }
        self.d.borrow_mut().cur_depth += 1;
        Ok(true)
    }

    fn leave_depth(&self) {
        self.d.borrow_mut().cur_depth -= 1;
    }

    /// An array/object key (`var_hash == NULL`): `i:`, `s:` or `S:` only.
    fn key(&mut self, vm: &mut Vm) -> VmResult<Option<ArrayKey>> {
        let start = self.cur.pos;
        match self.cur.at(start) {
            b'a' if self.cur.at(start + 1) == b':' => {
                // `"a:" uiv ":" "{"` sets the cursor before `!var_hash` fails.
                if let Some((_, end)) = self.cur.uiv(start + 2) {
                    if self.cur.at(end) == b':' && self.cur.at(end + 1) == b'{' {
                        self.cur.pos = end + 2;
                    }
                }
                return Ok(None);
            }
            b'R' | b'r' if self.cur.at(start + 1) == b':' => {
                if let Some((_, end)) = self.cur.uiv(start + 2) {
                    if self.cur.at(end) == b';' {
                        self.cur.pos = end + 1;
                    }
                }
                return Ok(None);
            }
            b'}' => {
                self.say(|| vm.docref(E_WARNING, "Unexpected end of serialized data"))?;
                return Ok(None);
            }
            _ => {}
        }
        let mut p = self.scalars_at(start + 2);
        if self.cur.at(start + 1) == b':' {
            let k = match self.cur.at(start) {
                b'i' => p.int().map(ArrayKey::Int),
                b's' => p.string().map(|b| ArrayKey::Str(ZStr::from(b))),
                _ => None,
            };
            if k.is_some() {
                self.cur.pos = p.pos;
                return Ok(k);
            }
        }
        Ok(match self.scalar(vm, None)?.map(Value::into_owned) {
            Some(Owned::Int(i)) => Some(ArrayKey::Int(i)),
            Some(Owned::Str(s)) => Some(ArrayKey::Str(s)),
            _ => None,
        })
    }

    /// `N;`, `b:`, `i:`, `d:`, `s:`, `S:` (shared by keys and values). `at`
    /// is where a value goes (`None`: a key); an `S:` puts it there itself
    /// and returns undef.
    #[allow(clippy::too_many_lines)]
    fn scalar(&mut self, vm: &mut Vm, at: Option<&Spot>) -> Step {
        let is_key = at.is_none();
        let start = self.cur.pos;
        let tag = self.cur.at(start);
        let colon = self.cur.at(start + 1) == b':';
        match tag {
            b'N' if self.cur.at(start + 1) == b';' => {
                self.cur.pos = start + 2;
                Ok(Some(Value::Null))
            }
            b'b' if colon
                && matches!(self.cur.at(start + 2), b'0' | b'1')
                && self.cur.at(start + 3) == b';' =>
            {
                self.cur.pos = start + 4;
                Ok(Some(Value::Bool(self.cur.at(start + 2) == b'1')))
            }
            b'i' if colon => {
                let mut j = start + 2;
                if matches!(self.cur.at(j), b'+' | b'-') {
                    j += 1;
                }
                let Some((_, end)) = self.cur.uiv(j) else {
                    return Ok(None);
                };
                if self.cur.at(end) != b';' {
                    return Ok(None);
                }
                self.cur.pos = end + 1;
                let (v, _) = self.parse_iv2(vm, start + 2)?;
                Ok(Some(Value::Int(v)))
            }
            b'd' if colon => {
                let rest = &self.cur.data[(start + 2).min(self.cur.max())..];
                for (lit, v) in [
                    (&b"NAN;"[..], f64::NAN),
                    (&b"INF;"[..], f64::INFINITY),
                    (&b"-INF;"[..], f64::NEG_INFINITY),
                ] {
                    if rest.starts_with(lit) {
                        self.cur.pos = start + 2 + lit.len();
                        return Ok(Some(Value::Float(v)));
                    }
                }
                let Some(end) = self.cur.float_end(start + 2) else {
                    return Ok(None);
                };
                if self.cur.at(end) != b';' {
                    return Ok(None);
                }
                self.cur.pos = end + 1;
                let (v, _) = strtod(&self.cur.data[start + 2..end]);
                Ok(Some(Value::Float(v)))
            }
            b's' | b'S' if colon => {
                let Some((len, after)) = self.cur.uiv(start + 2) else {
                    return Ok(None);
                };
                if self.cur.at(after) != b':' || self.cur.at(after + 1) != b'"' {
                    return Ok(None);
                }
                let body = after + 2;
                let maxlen = self.cur.max() - body.min(self.cur.max());
                let len = usize::try_from(len).unwrap_or(usize::MAX);
                if maxlen < len {
                    self.cur.pos = start + 2;
                    return Ok(None);
                }
                // (An `s:` payload is used where it lies: only `S:` needs a
                // copy of its own, unescaped.)
                let (bytes, end): (std::borrow::Cow<'_, [u8]>, usize) = if tag == b'S' {
                    match unescape(self.cur.data, body, len) {
                        Some((v, end)) => (v.into(), end),
                        None => return Ok(None),
                    }
                } else {
                    (self.cur.data[body..body + len].into(), body + len)
                };
                if self.cur.at(end) != b'"' {
                    self.cur.pos = end;
                    return Ok(None);
                }
                if self.cur.at(end + 1) != b';' {
                    self.cur.pos = end + 1;
                    return Ok(None);
                }
                self.cur.pos = end + 2;
                if tag == b'S' {
                    // (The value is in its place when the handler looks.)
                    if let Some(at) = at {
                        self.put(at, Value::Str(ZStr::from(&*bytes)));
                    }
                    self.say(|| {
                        vm.docref(E_DEPRECATED, "Unserializing the 'S' format is deprecated")
                    })?;
                    if !is_key {
                        return Ok(Some(Value::UNDEF));
                    }
                }
                // `zend_string_finit_fast`: empty and one-byte `s:` values
                // are the interned `ZSTR_EMPTY_ALLOC()` / `ZSTR_CHAR(c)`
                // (keys go through `zend_string_finit_existing_interned`).
                let s = if tag == b's' && !is_key && bytes.len() <= 1 {
                    bytes
                        .first()
                        .map_or_else(ZStr::empty, |&c| ZStr::from_byte(c))
                } else {
                    ZStr::from(&*bytes)
                };
                Ok(Some(Value::Str(s)))
            }
            _ => Ok(None),
        }
    }

    /// `php_var_unserialize_internal()` with a `var_hash`: reads the next
    /// value into the place `at`, where null is now.
    fn value(&mut self, vm: &mut Vm, at: &Spot) -> VmResult<bool> {
        let start = self.cur.pos;
        if start >= self.cur.max() {
            return Ok(false);
        }
        let tag = self.cur.data[start];
        if tag == b'R' {
            return Ok(self.back_ref(vm, start, at));
        }
        self.d.borrow_mut().values.push(Some(at.clone()));
        let v = match tag {
            b'r' => self.obj_ref(start, at),
            b'a' => return self.array(vm, start, at),
            b'O' | b'C' => return self.object(vm, start, tag == b'C', at),
            b'E' => self.enum_case(vm, start)?,
            b'}' => {
                self.say(|| vm.docref(E_WARNING, "Unexpected end of serialized data"))?;
                None
            }
            _ => match self.quick_scalar() {
                Some(v) => Some(v),
                None => self.scalar(vm, Some(at))?,
            },
        };
        let Some(v) = v else {
            return Ok(false);
        };
        if !v.is_undef() {
            self.put(at, v);
        }
        Ok(true)
    }

    /// The number of `R:` or `r:` at `start`.
    fn back_number(&mut self, start: usize) -> Option<Spot> {
        if self.cur.at(start + 1) != b':' {
            return None;
        }
        let (id, end) = self.cur.uiv(start + 2)?;
        if self.cur.at(end) != b';' {
            return None;
        }
        self.cur.pos = end + 1;
        // `var_access()`.
        let i = usize::try_from(id).ok()?.checked_sub(1)?;
        self.d.borrow().values.get(i).cloned().flatten()
    }

    /// `"R:" uiv ";"`.
    fn back_ref(&mut self, vm: &mut Vm, start: usize, at: &Spot) -> bool {
        // (A reference to the place being written: none.)
        let Some(target) = self.back_number(start).filter(|t| t != at) else {
            return false;
        };
        let mut d = self.d.borrow_mut();
        let Some((r, made)) = d.reference(&target) else {
            return false;
        };
        // `ref_props`: a typed property that was read becomes a source.
        let typed = match target {
            Spot::Declared(n, slot) if made && !d.reading.contains(&target) => {
                match d.holders.get(n) {
                    Some(Holder::Object(o)) => o.upgrade().map(|o| (o, slot)),
                    _ => None,
                }
            }
            _ => None,
        };
        drop(d);
        if let Some((o, slot)) = typed {
            vm.add_slot_type_source(&o, slot, &r);
        }
        self.put(at, Value::Reference(r));
        true
    }

    /// `"r:" uiv ";"`: the same object as an earlier value.
    fn obj_ref(&mut self, start: usize, at: &Spot) -> Option<Value> {
        let target = self.back_number(start).filter(|t| t != at)?;
        let v = self.d.borrow_mut().with(&target, |s| s.deref())?;
        v.ty_in(php_runtime::tymask::OBJECT).then_some(v)
    }

    /// `process_nested_array_data()`: the elements go into the array at `at`
    /// one by one, each before its value is read, since an error handler may
    /// look at it (`unserialize('r:1;')`).
    fn nested_array(&mut self, vm: &mut Vm, elements: i64, at: &Spot) -> VmResult<bool> {
        if !self.enter_depth(vm)? {
            return Ok(false);
        }
        let n = self.d.borrow_mut().holder(Holder::Array(at.clone()));
        let r = self.nested_array_inner(vm, elements, n);
        self.leave_depth();
        r
    }

    /// An array for `elements` elements: `array_finit_size_mixed`, never
    /// packed.
    fn sized_array(&self, elements: i64) -> Value {
        let cap = usize::try_from(elements)
            .unwrap_or(0)
            .min(self.cur.max().saturating_sub(self.cur.pos));
        Value::Array(ZArray::from_table(HashTable::with_capacity_mixed(cap)))
    }

    fn nested_array_inner(&mut self, vm: &mut Vm, elements: i64, n: usize) -> VmResult<bool> {
        let mut remaining = elements;
        while remaining > 0 {
            remaining -= 1;
            let Some(key) = self.key(vm)? else {
                return Ok(false);
            };
            let key = match key.into_owned() {
                KeyOwned::Str(s) => match handle_numeric_str(s.as_bytes()) {
                    Some(i) => ArrayKey::Int(i),
                    None => ArrayKey::Str(s),
                },
                KeyOwned::Int(i) => ArrayKey::Int(i),
            };
            let quick = self.quick_scalar();
            let done = quick.is_some();
            let at = {
                let mut d = self.d.borrow_mut();
                let old = d.set_element(n, &key, quick.unwrap_or_default());
                let at = Spot::Element(n, key);
                if let Some(old) = old {
                    d.keep_old(&at, old);
                }
                if done {
                    d.values.push(Some(at));
                    None
                } else {
                    Some(at)
                }
            };
            if let Some(at) = at {
                if !self.value(vm, &at)? {
                    return Ok(false);
                }
            }
            if remaining > 0 {
                let prev = self.cur.at(self.cur.pos.wrapping_sub(1));
                if prev != b';' && prev != b'}' {
                    self.cur.pos -= 1;
                    return Ok(false);
                }
            }
            // `ZEND_HAS_OOM()`: stop at the element that crossed
            // `memory_limit` (the fatal follows the call).
            if php_memlimit::is_pending() {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn finish_nested(&mut self) -> bool {
        if self.cur.pos >= self.cur.max() || self.cur.data[self.cur.pos] != b'}' {
            return false;
        }
        self.cur.pos += 1;
        true
    }

    /// `"a:" uiv ":" "{"`.
    fn array(&mut self, vm: &mut Vm, start: usize, at: &Spot) -> VmResult<bool> {
        if self.cur.at(start + 1) != b':' {
            return Ok(false);
        }
        let Some((_, end)) = self.cur.uiv(start + 2) else {
            return Ok(false);
        };
        if self.cur.at(end) != b':' || self.cur.at(end + 1) != b'{' {
            return Ok(false);
        }
        let (elements, _) = self.parse_iv2(vm, start + 2)?;
        self.cur.pos = end + 2;
        let remaining = i64::try_from(self.cur.max() - self.cur.pos).unwrap_or(i64::MAX);
        if !(0..HT_MAX_SIZE).contains(&elements) || elements > remaining / 2 {
            return Ok(false);
        }
        if elements == 0 {
            self.put(at, Value::Array(ZArray::new()));
            return Ok(self.finish_nested());
        }
        let array = self.sized_array(elements);
        self.put(at, array);
        Ok(self.nested_array(vm, elements, at)? && self.finish_nested())
    }

    /// Resolves the class of an `O:`/`C:` entry; `(class, incomplete)`.
    /// `at` is where the text has the name.
    fn resolve_class(
        &mut self,
        vm: &mut Vm,
        name: &ZStr,
        at: usize,
    ) -> VmResult<Option<(Rc<Class>, bool)>> {
        let lc = name.as_bytes().to_ascii_lowercase();
        // A huge class name: the lowercase copy may already have crossed
        // `memory_limit`; php-src's lookup fails the same way
        // (`oom_unserialize_007.phpt`).
        if php_memlimit::is_pending() {
            return Ok(None);
        }
        let allowed = {
            let d = self.d.borrow();
            d.allowed.as_ref().map(|a| a.contains(&lc))
        };
        let incomplete = |vm: &mut Vm| {
            vm.find_class(INCOMPLETE_CLASS.as_bytes())
                .map(|c| (c, true))
        };
        if allowed == Some(false) {
            if !valid_class_name(name.as_bytes()) {
                return Ok(None);
            }
            return Ok(incomplete(vm));
        }
        match self.answer(at) {
            Some(Answer::Threw(t)) => return Err(t),
            Some(Answer::Incomplete) => return Ok(incomplete(vm)),
            Some(Answer::Missing) => {}
            None => {
                if let Some(c) = vm.find_class(&lc) {
                    if c.flags & cflags::ANON == 0 {
                        return Ok(Some((c, false)));
                    }
                }
                if !valid_class_name(name.as_bytes()) {
                    return Ok(None);
                }
                // (With an exception pending no loader is asked.)
                if self.pending.is_some() {
                    return Ok(None);
                }
                if let Some(c) = locked(|| vm.lookup_class(name))? {
                    return Ok(Some((c, false)));
                }
            }
        }
        let func = vm
            .ini_string("unserialize_callback_func")
            .unwrap_or_default();
        if func.is_empty() {
            return Ok(incomplete(vm));
        }
        let f = Value::Str(ZStr::from(func.as_slice()));
        // `call_user_function()`: `zend_is_callable_ex()` in the calling
        // user frame's scope, deprecations ("Use of \"parent\" in
        // callables …") included.
        let mut call = match vm.zend_is_callable(&f, false)? {
            Ok(call) => call,
            Err(err) => {
                return Err(vm.make_throw(
                    "Error",
                    &format!(
                        "Invalid callback {}, {err}",
                        php_runtime::message::text(&func)
                    ),
                ));
            }
        };
        call.args = vec![Value::Str(name.clone())].into();
        locked(|| vm.call_pending(call))?;
        if let Some(c) = locked(|| vm.lookup_class(name))? {
            Ok(Some((c, false)))
        } else {
            let what = format!(
                "Function {}() hasn't defined the class it was called for",
                php_runtime::message::text(&func)
            );
            self.say(|| locked(|| vm.docref(E_WARNING, &what)))?;
            Ok(incomplete(vm))
        }
    }

    /// `object ":" uiv ":" ["]`.
    #[allow(clippy::too_many_lines)]
    fn object(&mut self, vm: &mut Vm, start: usize, custom: bool, at: &Spot) -> VmResult<bool> {
        if self.cur.at(start + 1) != b':' {
            return Ok(false);
        }
        let Some((len, after)) = self.cur.uiv(start + 2) else {
            return Ok(false);
        };
        if self.cur.at(after) != b':' || self.cur.at(after + 1) != b'"' {
            return Ok(false);
        }
        let body = after + 2;
        let len = usize::try_from(len).unwrap_or(usize::MAX);
        let maxlen = self.cur.max().saturating_sub(body);
        if maxlen < len || len == 0 {
            self.cur.pos = start + 2;
            return Ok(false);
        }
        let end = body + len;
        if self.cur.at(end) != b'"' {
            self.cur.pos = end;
            return Ok(false);
        }
        if self.cur.at(end + 1) != b':' {
            self.cur.pos = end + 1;
            return Ok(false);
        }
        let name_bytes = &self.cur.data[body..end];
        if name_bytes[0] == 0 || name_bytes[0] == b'\\' {
            return Ok(false);
        }
        let name = ZStr::from(name_bytes);
        let Some((cls, incomplete)) = self.resolve_class(vm, &name, body)? else {
            return Ok(false);
        };
        self.cur.pos = end;
        if not_serializable(&cls) {
            return Err(vm.make_throw(
                "Exception",
                &format!("Unserialization of '{}' is not allowed", cls.name),
            ));
        }
        if custom {
            return self.object_custom(vm, &cls, incomplete, &name, at);
        }
        if self.cur.pos >= self.cur.max().saturating_sub(2) {
            self.say(|| vm.warning("Bad unserialize data"))?;
            return Ok(false);
        }
        let (elements, n_end) = self.parse_iv2(vm, self.cur.pos + 2)?;
        self.cur.pos = n_end;
        let remaining = i64::try_from(self.cur.max().saturating_sub(end)).unwrap_or(i64::MAX);
        if elements < 0 || elements > remaining / 2 {
            return Ok(false);
        }
        if self.cur.at(n_end) != b':' {
            return Ok(false);
        }
        if self.cur.at(n_end + 1) != b'{' {
            self.cur.pos = n_end + 1;
            return Ok(false);
        }
        self.cur.pos = n_end + 2;
        // `ce->__unserialize`: a native `unserialize` hook only stands in
        // for the method (it declines without one), so SPL classes such as
        // `RegexIterator` restore plain properties (gc_043).
        let has_unserialize = !incomplete && cls.magic.unserialize.is_some();
        if !incomplete && cls.instance_of_name(b"serializable") && !has_unserialize {
            self.say(|| {
                vm.warning(&format!(
                    "Erroneous data format for unserializing '{}'",
                    cls.name
                ))
            })?;
            return Ok(false);
        }
        let o = vm.instantiate(&cls)?;
        self.put(at, Value::Object(o.clone()));
        if incomplete {
            vm.write_dynamic_prop(&o, ZStr::from(MAGIC_MEMBER), Value::Str(name));
        }
        self.object_common(vm, &o, elements, has_unserialize)
    }

    /// `object_common()`.
    fn object_common(
        &mut self,
        vm: &mut Vm,
        o: &Obj,
        elements: i64,
        has_unserialize: bool,
    ) -> VmResult<bool> {
        let cls = object::class_of(o).clone();
        if has_unserialize {
            if elements >= HT_MAX_SIZE {
                return Ok(false);
            }
            let array = self.sized_array(elements);
            let at = {
                let mut d = self.d.borrow_mut();
                d.roots.push(array);
                Spot::Root(d.roots.len() - 1)
            };
            let parsed = self.nested_array(vm, elements, &at);
            let ok = matches!(parsed, Ok(true)) && self.finish_nested();
            let mut d = self.d.borrow_mut();
            d.moved(&at);
            let array = d.roots.pop().unwrap_or_default();
            if !ok {
                mark_destructed(o);
                d.dtors.push(Dtor::Keep(array));
                return parsed.map(|_| false);
            }
            d.dtors.push(Dtor::Unserialize(o.clone(), array));
            return Ok(true);
        }
        let has_wakeup = !is_incomplete(&cls) && cls.magic.wakeup.is_some();
        object::note_property_table(object::data(o));
        let parsed = self.nested_object(vm, o, elements);
        if !matches!(parsed, Ok(true)) || !self.finish_nested() {
            if has_wakeup {
                mark_destructed(o);
            }
            return parsed.map(|_| false);
        }
        if has_wakeup {
            self.push_dtor(Dtor::Wakeup(o.clone()));
        }
        Ok(true)
    }

    /// `process_nested_object_data()`.
    fn nested_object(&mut self, vm: &mut Vm, o: &Obj, elements: i64) -> VmResult<bool> {
        if !self.enter_depth(vm)? {
            return Ok(false);
        }
        let n = self.d.borrow_mut().holder(Holder::Object(o.downgrade()));
        let r = self.nested_object_inner(vm, o, elements, n);
        self.leave_depth();
        r
    }

    fn nested_object_inner(
        &mut self,
        vm: &mut Vm,
        o: &Obj,
        elements: i64,
        n: usize,
    ) -> VmResult<bool> {
        let cls = object::class_of(o).clone();
        let mut remaining = elements;
        while remaining > 0 {
            remaining -= 1;
            let Some(key) = self.key(vm)? else {
                return Ok(false);
            };
            let key = match key.into_owned() {
                KeyOwned::Str(s) => s,
                KeyOwned::Int(i) => ZStr::from(i.to_string()),
            };
            let Some(target) = self.prop_target(vm, o, &cls, &key)? else {
                return Ok(false);
            };
            let ok = match target {
                Target::Declared(pi) => self.declared(vm, o, &cls, &pi, n)?,
                Target::Dynamic(k) => {
                    let at = self.dynamic(o, ArrayKey::Str(k), n);
                    self.value(vm, &at)?
                }
            };
            if !ok {
                return Ok(false);
            }
            if remaining > 0 {
                let prev = self.cur.at(self.cur.pos.wrapping_sub(1));
                if prev != b';' && prev != b'}' {
                    self.cur.pos -= 1;
                    return Ok(false);
                }
            }
            if php_memlimit::is_pending() {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// The place of property `key` of `o`, null now.
    fn dynamic(&self, o: &Obj, key: ArrayKey, n: usize) -> Spot {
        let old = {
            let mut table = object::data(o).dynamic.borrow_mut();
            let t = table.get_or_insert_with(ZArray::init).make_mut();
            if let Some(s) = t.get_mut(&key) {
                Some(s.take())
            } else {
                t.insert(key.clone(), Value::Null);
                None
            }
        };
        let at = Spot::Dynamic(n, key);
        if let Some(old) = old {
            self.d.borrow_mut().keep_old(&at, old);
        }
        at
    }

    /// Reads the value of declared property `pi` of `o`, object number `n`.
    fn declared(
        &mut self,
        vm: &mut Vm,
        o: &Obj,
        cls: &Rc<Class>,
        pi: &Rc<PropInfo>,
        n: usize,
    ) -> VmResult<bool> {
        let slot = pi.slot as usize;
        let at = Spot::Declared(n, slot);
        // (With its old value a reference loses the property as a source.)
        self.vacate(&at);
        object::data(o).set_slot_unset(slot, true);
        let Some(ty) = &pi.ty else {
            return self.value(vm, &at);
        };
        self.d.borrow_mut().reading.push(at.clone());
        let parsed = self.value(vm, &at);
        self.d.borrow_mut().reading.pop();
        let verified = match parsed {
            Ok(true) => {
                let source_refuses =
                    self.pending.is_some() && self.refused_by_source(vm, pi, &at)?;
                match without_root_recording(|| self.verify(vm, o, cls, pi, ty, &at)) {
                    // `zend_verify_property_type_error()` says nothing then.
                    Err(Throw::Exception(_)) if self.pending.is_some() && !source_refuses => {
                        Ok(false)
                    }
                    r => r.map(|()| true),
                }
            }
            failed => failed,
        };
        if !matches!(verified, Ok(true) | Err(Throw::Fatal)) {
            // `var_restore_prop_default()`.
            self.vacate(&at);
            let (first, len, _) = cls.defaults_raw();
            if slot < len && !first.is_null() {
                // SAFETY: the evaluated defaults of the class, one for each
                // slot, live as long as it.
                let default = unsafe { (*first.add(slot)).clone() };
                self.put(&at, default);
            }
        }
        verified
    }

    /// Whether the value read at `at` is a reference another typed property
    /// holds, whose type is what `pi` refuses.
    fn refused_by_source(&self, vm: &mut Vm, pi: &Rc<PropInfo>, at: &Spot) -> VmResult<bool> {
        let r = self.d.borrow_mut().with(at, |s| s.as_php_ref().cloned());
        let Some(r) = r.flatten() else {
            return Ok(false);
        };
        let refused =
            crate::typed_refs::has_type_sources(&r) && vm.sources_refuse_strict(pi, &r)?;
        Value::Reference(r).drop_nogc();
        Ok(refused)
    }

    /// Null at `at`; what was there lives until the end.
    fn vacate(&self, at: &Spot) {
        let mut d = self.d.borrow_mut();
        if let Some(old) = d.with(at, php_runtime::Slot::take) {
            d.keep_old(at, old);
        }
    }

    /// `zend_verify_prop_assignable_by_ref(info, data, /* strict */ 1)` of the
    /// value read for property `pi`, and `ZEND_REF_ADD_TYPE_SOURCE`.
    fn verify(
        &self,
        vm: &mut Vm,
        o: &Obj,
        cls: &Rc<Class>,
        pi: &Rc<PropInfo>,
        ty: &crate::types::TypeDecl,
        at: &Spot,
    ) -> VmResult<()> {
        let Some(mut v) = self.d.borrow_mut().with(at, |s| (**s).clone()) else {
            return Ok(());
        };
        let slot = pi.slot as usize;
        let r = v.as_php_ref().cloned();
        if r.as_ref().is_some_and(crate::typed_refs::has_type_sources) {
            // `R:` to a value an earlier typed property holds: the reference
            // must satisfy this type too, without coercion.
            let info = cls.props.get(slot).unwrap_or(pi).clone();
            vm.verify_prop_assignable_by_ref_strict(&info, &mut v)?;
        } else {
            let mut inner = v.deref();
            let was_int = inner.ty_in(php_runtime::tymask::LONG);
            Self::check_prop_type(vm, cls, pi, ty, &mut inner)?;
            // The strict-mode int -> float coercion is kept.
            if was_int && inner.ty_in(php_runtime::tymask::DOUBLE) {
                match &r {
                    Some(r) => r.set(inner),
                    None => self.put(at, inner),
                }
            }
        }
        if let Some(r) = &r {
            vm.add_slot_type_source(o, slot, r);
        }
        Ok(())
    }

    /// Whether property `pi` of an object of `cls` takes `v`, by strict rules
    /// (an integer becomes a float).
    fn check_type(
        vm: &mut Vm,
        cls: &Rc<Class>,
        pi: &PropInfo,
        ty: &crate::types::TypeDecl,
        v: &mut Value,
    ) -> VmResult<bool> {
        let decl = vm.find_class_named(&pi.class);
        let ctx = TypeCtx {
            scope: decl.as_ref(),
            called: Some(cls),
            strict: true,
            internal_arg: None,
        };
        vm.verify_type(ty, v, &ctx)
    }

    /// `zend_verify_prop_assignable_by_ref(info, data, strict)`.
    fn check_prop_type(
        vm: &mut Vm,
        cls: &Rc<Class>,
        pi: &PropInfo,
        ty: &crate::types::TypeDecl,
        v: &mut Value,
    ) -> VmResult<()> {
        if Self::check_type(vm, cls, pi, ty, v)? {
            return Ok(());
        }
        let decl = vm.find_class_named(&pi.class);
        let tyname = ty.display(
            decl.as_ref().map(|c| &c.name),
            decl.as_ref().and_then(|c| c.parent_name()),
            None,
        );
        Err(vm.make_throw(
            "TypeError",
            &format!(
                "Cannot assign {} to property {}::${} of type {tyname}",
                given_type(v),
                object::display_name(&pi.class),
                pi.name
            ),
        ))
    }

    /// Where a serialized property goes (`process_nested_object_data` +
    /// `is_property_visibility_changed`), what is said about it included.
    fn place<'c>(cls: &'c Class, key: &[u8]) -> Place<'c> {
        if let Some(pi) = declared_exact(cls, key) {
            return if pi.is_virtual() {
                Place::Virtual(pi)
            } else {
                Place::Declared(pi)
            };
        }
        if !(cls.props.is_empty() && cls.prop_map.is_empty()) {
            if let Some(what) = broken_property_name(key) {
                return Place::Broken(what);
            }
        }
        // Visibility changed since serialization?
        let (c, name) = unmangle_property_name(key);
        let candidate = match c {
            None => true,
            Some(cn) => cn == b"*" || cn.eq_ignore_ascii_case(cls.name.as_bytes()),
        };
        if candidate {
            let n = ZStr::from(name);
            // `ce->properties_info` also holds the private properties a
            // class inherits (under their plain name, nearest declaration
            // first), which `prop_map` leaves out.
            if let Some(pi) = cls
                .prop_map
                .get(&n)
                .filter(|p| p.flags & flags::STATIC == 0)
                .or_else(|| {
                    cls.props
                        .iter()
                        .rev()
                        .find(|p| p.flags & flags::STATIC == 0 && p.name.as_bytes() == name)
                })
            {
                return if pi.is_virtual() {
                    Place::Virtual(pi)
                } else {
                    Place::Declared(pi)
                };
            }
        }
        if candidate {
            // (A static one is found, and has no slot.)
            // `ce->properties_info` has the private ones of the parents too.
            let name = ZStr::from(name);
            let mut from = Some(cls);
            while let Some(c) = from {
                if let Some(sp) = c.find_static(&name) {
                    return Place::Static(sp);
                }
                from = c.parent.as_deref();
            }
        }
        if is_incomplete(cls) || cls.lc_name.as_bytes() == b"stdclass" {
            Place::Dynamic
        } else if cls.flags & (cflags::NO_DYNAMIC_PROPERTIES | cflags::READONLY) != 0 {
            // A readonly class is `ZEND_ACC_NO_DYNAMIC_PROPERTIES` (GH-9186).
            Place::Forbidden
        } else if cls.flags & cflags::ALLOW_DYNAMIC == 0 {
            Place::Deprecated
        } else {
            Place::Dynamic
        }
    }

    /// [`Self::place`], and says it; `None` fails the parse.
    fn prop_target(
        &mut self,
        vm: &mut Vm,
        o: &Obj,
        cls: &Rc<Class>,
        key: &ZStr,
    ) -> VmResult<Option<Target>> {
        let place = Self::place(cls, key.as_bytes());
        match place {
            Place::Declared(pi) => return Ok(Some(Target::Declared(pi.clone()))),
            Place::Virtual(pi) => {
                let shown = if declared_exact(cls, key.as_bytes()).is_some() {
                    pi.name.to_string_lossy()
                } else {
                    key.to_string_lossy()
                };
                self.say(|| {
                    vm.docref(
                        E_WARNING,
                        &format!(
                            "Cannot unserialize value for virtual property {}::${shown}",
                            pi.class
                        ),
                    )
                })?;
                return Ok(None);
            }
            Place::Broken(what) => {
                self.say(|| vm.error(E_NOTICE, what))?;
                return Ok(None);
            }
            Place::Dynamic => {}
            Place::Static(sp) => {
                let mut name = if sp.flags & flags::PRIVATE != 0 {
                    [b"\0", sp.class.as_bytes(), b"\0"].concat()
                } else if sp.flags & flags::PROTECTED != 0 {
                    b"\0*\0".to_vec()
                } else {
                    Vec::new()
                };
                name.extend_from_slice(sp.name.as_bytes());
                return Ok(Some(Target::Dynamic(ZStr::from(name.as_slice()))));
            }
            Place::Forbidden | Place::Deprecated => {
                let exists = object::data(o)
                    .dynamic
                    .borrow()
                    .as_ref()
                    .is_some_and(|t| t.get(&ArrayKey::Str(key.clone())).is_some());
                if !exists {
                    // `zend_get_unmangled_property_name()`.
                    let broken = broken_property_name(key.as_bytes());
                    if let Some(what) = broken {
                        self.say(|| vm.error(E_NOTICE, what))?;
                    }
                    let (_, name) = match broken {
                        Some(_) => (None, &b""[..]),
                        None => unmangle_property_name(key.as_bytes()),
                    };
                    // (Printed with `%s`.)
                    let name = name.split(|&c| c == 0).next().unwrap_or(name);
                    let shown = php_runtime::message::text(name).into_owned();
                    if matches!(place, Place::Forbidden) {
                        return Err(vm.make_throw(
                            "Error",
                            &format!("Cannot create dynamic property {}::${shown}", cls.name),
                        ));
                    }
                    self.say(|| {
                        vm.error(
                            E_DEPRECATED,
                            &format!(
                                "Creation of dynamic property {}::${shown} is deprecated",
                                cls.name
                            ),
                        )
                    })?;
                    if self.pending.is_some() {
                        return Ok(None);
                    }
                }
            }
        }
        Ok(Some(Target::Dynamic(key.clone())))
    }

    /// `object_custom()` (`C:` entries).
    fn object_custom(
        &mut self,
        vm: &mut Vm,
        cls: &Rc<Class>,
        incomplete: bool,
        name: &ZStr,
        at: &Spot,
    ) -> VmResult<bool> {
        let (datalen, p) = self.parse_iv2(vm, self.cur.pos + 2)?;
        self.cur.pos = p;
        if self.cur.max() - self.cur.pos.min(self.cur.max()) < 2 || self.cur.at(p) != b':' {
            return Ok(false);
        }
        if self.cur.at(p + 1) != b'{' {
            self.cur.pos += 1;
            return Ok(false);
        }
        self.cur.pos += 2;
        let avail = self.cur.max() - self.cur.pos;
        let dlen = usize::try_from(datalen).unwrap_or(usize::MAX);
        if datalen < 0 || avail <= dlen {
            self.say(|| {
                vm.warning(&format!(
                    "Insufficient data for unserializing - {datalen} required, {avail} present"
                ))
            })?;
            return Ok(false);
        }
        if self.cur.data[self.cur.pos + dlen] != b'}' {
            self.cur.pos += dlen;
            return Ok(false);
        }
        let payload = ZStr::from(&self.cur.data[self.cur.pos..self.cur.pos + dlen]);
        if incomplete || !has_custom_unserializer(cls) {
            self.say(|| vm.warning(&format!("Class {} has no unserializer", cls.name)))?;
            if !is_incomplete(cls) {
                return Ok(false);
            }
            let o = vm.instantiate(cls)?;
            self.put(at, Value::Object(o.clone()));
            if incomplete {
                vm.write_dynamic_prop(&o, ZStr::from(MAGIC_MEMBER), Value::Str(name.clone()));
            }
        } else {
            let o = vm.instantiate(cls)?;
            self.put(at, Value::Object(o.clone()));
            if self.pending.is_some() {
                return Ok(false);
            }
            // `zend_user_unserialize`: no lock, nested unserialize() calls
            // share this context. An internal class's own `ce->unserialize`
            // (`gmp_unserialize`) is a C callback, not a method call: it
            // pushes no frame, so its exceptions' traces start at
            // `unserialize()` (bug #70284).
            match native_unserializer(cls) {
                Some(b) => {
                    let mut args = Args {
                        values: vec![Value::Str(payload)].into(),
                        passed: vec![true].into(),
                        named: Vec::new(),
                        this: Some(o.clone()),
                        called: Some(cls.clone()),
                        func: Some(b.clone()),
                    };
                    (b.handler)(vm, &mut args)?;
                }
                None => {
                    vm.call_method_name(&o, "unserialize", vec![Value::Str(payload)])?;
                }
            }
        }
        self.cur.pos += dlen + 1;
        Ok(true)
    }

    /// `"E:" uiv ":" ["]`.
    fn enum_case(&mut self, vm: &mut Vm, start: usize) -> Step {
        if self.cur.at(start + 1) != b':' {
            return Ok(None);
        }
        let Some((len, after)) = self.cur.uiv(start + 2) else {
            return Ok(None);
        };
        if self.cur.at(after) != b':' || self.cur.at(after + 1) != b'"' {
            return Ok(None);
        }
        let body = after + 2;
        let len = usize::try_from(len).unwrap_or(usize::MAX);
        if self.cur.max().saturating_sub(body) < len || len == 0 {
            self.cur.pos = start + 2;
            return Ok(None);
        }
        let end = body + len;
        if self.cur.at(end) != b'"' {
            self.cur.pos = end;
            return Ok(None);
        }
        if self.cur.at(end + 1) != b';' {
            self.cur.pos = end + 1;
            return Ok(None);
        }
        let text = &self.cur.data[body..end];
        let Some(colon) = text.iter().position(|&c| c == b':') else {
            // (`%.*s`)
            let text = text.split(|&c| c == 0).next().unwrap_or(text);
            self.say(|| {
                vm.docref(
                    E_WARNING,
                    &format!(
                        "Invalid enum name '{}' (missing colon)",
                        php_runtime::message::text(text)
                    ),
                )
            })?;
            return Ok(None);
        };
        let enum_name = ZStr::from(&text[..colon]);
        let case = ZStr::from(&text[colon + 1..]);
        if !valid_class_name(enum_name.as_bytes()) {
            return Ok(None);
        }
        let found = match self.answer(body) {
            Some(Answer::Threw(t)) => return Err(t),
            Some(_) => None,
            None if self.pending.is_some() => vm.find_class(enum_name.as_bytes()),
            None => locked(|| vm.lookup_class(&enum_name))?,
        };
        let Some(cls) = found else {
            self.say(|| {
                vm.docref(
                    E_WARNING,
                    &format!("Class '{}' not found", enum_name.to_string_lossy()),
                )
            })?;
            return Ok(None);
        };
        if !cls.is_enum() {
            self.say(|| {
                vm.docref(
                    E_WARNING,
                    &format!("Class '{}' is not an enum", enum_name.to_string_lossy()),
                )
            })?;
            return Ok(None);
        }
        self.cur.pos = end + 2;
        let Some(c) = cls.find_const(&case).cloned() else {
            self.say(|| {
                vm.docref(
                    E_WARNING,
                    &format!(
                        "Undefined constant {}::{}",
                        enum_name.to_string_lossy(),
                        case.to_string_lossy()
                    ),
                )
            })?;
            return Ok(None);
        };
        if !c.is_case {
            self.say(|| {
                vm.docref(
                    E_WARNING,
                    &format!(
                        "{}::{} is not an enum case",
                        enum_name.to_string_lossy(),
                        case.to_string_lossy()
                    ),
                )
            })?;
            return Ok(None);
        }
        Ok(Some(locked(|| vm.enum_case_alone(&cls, &c))?))
    }
}

/// [`Unserializer::place`].
enum Place<'c> {
    Declared(&'c Rc<PropInfo>),
    /// No name of a property (what is said about it): a notice, and the end.
    Broken(&'static str),
    /// A property without a value of its own: a warning, and the end.
    Virtual(&'c Rc<PropInfo>),
    Dynamic,
    /// Dynamic, under the name the static property has in C's table.
    Static(&'c crate::class::StaticProp),
    /// Dynamic, with a deprecation unless it is there already.
    Deprecated,
    /// An exception, likewise.
    Forbidden,
}

enum Target {
    Declared(Rc<PropInfo>),
    Dynamic(ZStr),
}

/// `ce->unserialize != NULL`: `Serializable` implementations, and internal
/// classes with a native `C:` unserializer (e.g. GMP).
fn has_custom_unserializer(cls: &Rc<Class>) -> bool {
    cls.instance_of_name(b"serializable")
        || (cls.flags & cflags::INTERNAL != 0 && cls.find_method(b"unserialize").is_some())
}

/// The native `C:` unserializer of an internal class that is not
/// `Serializable` (GMP's `ce->unserialize`), called without a frame.
fn native_unserializer(cls: &Rc<Class>) -> Option<Rc<crate::func::Builtin>> {
    if cls.flags & cflags::INTERNAL == 0 || cls.instance_of_name(b"serializable") {
        return None;
    }
    match &cls.find_method(b"unserialize")?.func {
        crate::func::Func::Builtin(b) => Some(b.clone()),
        crate::func::Func::User(_) => None,
    }
}

/// `ZEND_ACC_NOT_SERIALIZABLE` (inherited; anonymous classes have it).
fn not_serializable(cls: &Rc<Class>) -> bool {
    let mut c = Some(cls);
    while let Some(k) = c {
        if k.flags & (cflags::NOT_SERIALIZABLE | cflags::ANON) != 0 {
            return true;
        }
        c = k.parent.as_ref();
    }
    false
}

fn mark_destructed(o: &Obj) {
    let d = object::data(o);
    d.flags.set(d.flags.get() | object::oflags::DESTRUCTED);
}

/// Decodes the escaped `S:` format.
fn unescape(data: &[u8], body: usize, len: usize) -> Option<(Vec<u8>, usize)> {
    let mut out = Vec::with_capacity(len);
    let mut i = body;
    for _ in 0..len {
        let c = *data.get(i)?;
        if c == b'\\' {
            let hi = char::from(*data.get(i + 1)?).to_digit(16)?;
            let lo = char::from(*data.get(i + 2)?).to_digit(16)?;
            out.push(u8::try_from(hi * 16 + lo).ok()?);
            i += 3;
        } else {
            out.push(c);
            i += 1;
        }
    }
    Some((out, i))
}

/// Drops the parser's own handles of references without offering them to the
/// cycle collector's possible-root buffer. php-src's `var_hash` holds no
/// refcounts, so its teardown never buffers roots; here a buffered weak
/// handle would also keep the cell's allocation alive until the buffer is
/// compacted, which `memory_get_usage()` sees as a leak (bug #81142). Shared
/// cells are buffered when the user later releases the result.
fn without_root_recording<R>(f: impl FnOnce() -> R) -> R {
    let prev = php_runtime::ref_roots::set_recording(false);
    let r = f();
    php_runtime::ref_roots::set_recording(prev);
    r
}

// ---------------------------------------------------------------------------
// unserialize()
// ---------------------------------------------------------------------------

/// `php_var_unserialize_init()`; `(data, is_outermost)`.
fn unser_init(vm: &Vm) -> (UnserRc, bool) {
    let fresh = || {
        Rc::new(RefCell::new(UnserData {
            values: Vec::new(),
            holders: Vec::new(),
            roots: Vec::new(),
            reading: Vec::new(),
            dtors: Vec::new(),
            allowed: None,
            cur_depth: 0,
            max_depth: vm.ini_long("unserialize_max_depth"),
        }))
    };
    if is_locked() {
        return (fresh(), true);
    }
    UNSER.with(|u| {
        let mut u = u.borrow_mut();
        if u.0 == 0 || u.1.is_none() {
            let d = fresh();
            *u = (1, Some(d.clone()));
            (d, true)
        } else {
            u.0 += 1;
            (u.1.clone().unwrap_or_else(fresh), false)
        }
    })
}

impl Vm {
    /// Whether a `php_var_unserialize()` made by native code now joins an
    /// active `unserialize()` call's `var_hash` (`PHP_VAR_UNSERIALIZE_INIT`
    /// sharing `BG(unserialize)`): inside one and not under the serialize
    /// lock.
    #[must_use]
    pub fn unserialize_context_active(&self) -> bool {
        !is_locked()
            && UNSER.with(|u| {
                let u = u.borrow();
                u.0 > 0 && u.1.is_some()
            })
    }

    /// The `var_hash` options a `php_var_unserialize()` made by native code
    /// (a native `Serializable::unserialize()` such as `ArrayObject`'s legacy
    /// format, `session_decode()`) runs with: those of the active
    /// `unserialize()` call (`allowed_classes`, `max_depth`, and the depth
    /// reached so far), or the `unserialize_max_depth` ini setting outside
    /// one (or under the serialize lock, where a fresh context is used).
    /// Diagnostics name the active builtin function, like
    /// `php_error_docref()`.
    #[must_use]
    pub fn unserialize_options_in_effect(&self) -> UnserializeOptions {
        let function: std::borrow::Cow<'static, str> =
            std::borrow::Cow::Owned(self.docref_function_name().unwrap_or_default());
        let active = if is_locked() {
            None
        } else {
            UNSER.with(|u| {
                let u = u.borrow();
                let d = u.1.as_ref().filter(|_| u.0 > 0)?.borrow();
                Some(UnserializeOptions {
                    max_depth: UnserializeOptions::max_depth_from_ini(d.max_depth),
                    allowed_classes: d
                        .allowed
                        .clone()
                        .map_or(AllowedClasses::All, AllowedClasses::Only),
                    depth: usize::try_from(d.cur_depth).unwrap_or(0),
                    function: function.clone(),
                    ..UnserializeOptions::default()
                })
            })
        };
        active.unwrap_or_else(|| UnserializeOptions {
            max_depth: UnserializeOptions::max_depth_from_ini(
                self.ini_long("unserialize_max_depth"),
            ),
            function,
            ..UnserializeOptions::default()
        })
    }
}

/// `php_var_unserialize_destroy()`: the outermost call runs the delayed
/// `__wakeup()` / `__unserialize()` calls.
fn unser_destroy(vm: &mut Vm, d: &UnserRc, outermost: bool, run: bool) -> VmResult<()> {
    if !is_locked() {
        UNSER.with(|u| {
            let mut u = u.borrow_mut();
            u.0 = u.0.saturating_sub(1);
            if u.0 == 0 {
                u.1 = None;
            }
        });
    }
    if !outermost {
        return Ok(());
    }
    let dtors = {
        let mut d = d.borrow_mut();
        d.forget_all();
        std::mem::take(&mut d.dtors)
    };
    // With an exception pending the calls do not run (and count as failed).
    let mut failed = !run;
    let mut result = Ok(());
    let mut dtors = dtors.into_iter();
    // (What an entry holds goes after its call, the data of an
    // `__unserialize()` as an entry of its own.)
    let mut data_next = None;
    while let Some(dt) = data_next.take().or_else(|| dtors.next()) {
        if let Dtor::Keep(v) = dt {
            crate::gc::possible_root(&v);
            drop(v);
        } else {
            let (o, data) = match dt {
                Dtor::Unserialize(o, data) => (o, Some(data)),
                Dtor::Wakeup(o) => (o, None),
                Dtor::Keep(_) => continue,
            };
            if failed {
                mark_destructed(&o);
            } else {
                if php_memlimit::is_pending() {
                    return abandon_for_oom(vm, d, dtors);
                }
                if let Err(t) = delayed_call(vm, &o, data.as_ref()) {
                    if matches!(t, Throw::Fatal) {
                        d.borrow_mut().dtors.extend(dtors);
                        ABANDONED_UNSER.with(|u| u.borrow_mut().push(d.clone()));
                        return Err(t);
                    }
                    failed = true;
                    mark_destructed(&o);
                    result = Err(t);
                }
            }
            crate::gc::possible_root(&Value::Object(o));
            data_next = data.map(Dtor::Keep);
        }
        // (php-src runs a destructor where it frees the object.)
        if let Err(t) = run_destructors(vm, &mut result) {
            d.borrow_mut()
                .dtors
                .extend(data_next.into_iter().chain(dtors));
            ABANDONED_UNSER.with(|u| u.borrow_mut().push(d.clone()));
            return Err(t);
        }
        failed |= result.is_err();
    }
    result
}

/// Runs the destructors due by now, with the exception of `result` set
/// aside (`zend_objects_destroy_object`): it becomes the previous one of what
/// a destructor throws. An error ends the script.
fn run_destructors(vm: &mut Vm, result: &mut VmResult<()>) -> VmResult<()> {
    if !object::has_pending_destructors() {
        return Ok(());
    }
    match vm.run_pending_destructors() {
        Err(Throw::Exception(new)) => {
            if let Err(Throw::Exception(old)) = result {
                crate::exceptions::chain_previous(&new, old);
            }
            *result = Err(Throw::Exception(new));
            Ok(())
        }
        r => r,
    }
}

/// The `__wakeup()` of `o`, or its `__unserialize($data)`.
fn delayed_call(vm: &mut Vm, o: &Obj, data: Option<&Value>) -> VmResult<()> {
    let cls = object::class_of(o).clone();
    let Some(data) = data else {
        let Some(m) = cls.magic.wakeup.clone() else {
            return Ok(());
        };
        return locked(|| vm.call_method(o, &m, Vec::new())).map(|_| ());
    };
    if let Some(m) = cls.magic.unserialize.clone() {
        // Readonly properties may be initialized once more
        // (`zend_object_set_properties_reinitable`).
        let args = vec![data.clone()];
        return locked(|| vm.with_reinitable_props(o, |vm| vm.call_method(o, &m, args)))
            .map(|_| ());
    }
    let native = cls.hooks.as_ref().and_then(|h| h.unserialize);
    match (native, data.kind()) {
        (Some(f), Kind::Array(a)) => locked(|| f(vm, o, a.clone())).map(|_| ()),
        _ => Ok(()),
    }
}

/// [`unser_destroy`] with the exception of `thrown` pending.
fn destroy_after_throw(
    vm: &mut Vm,
    d: &UnserRc,
    outermost: bool,
    thrown: &mut VmResult<()>,
) -> VmResult<()> {
    match unser_destroy(vm, d, outermost, false) {
        Err(Throw::Exception(new)) => {
            if let Err(Throw::Exception(old)) = thrown {
                crate::exceptions::chain_previous(&new, old);
            }
            *thrown = Err(Throw::Exception(new));
            Ok(())
        }
        r => r,
    }
}

/// A delayed `__wakeup()`/`__unserialize()` call with an OOM pending:
/// `zend_call_function()` raises the fatal instead of calling, and the
/// bailout leaves the rest of the `var_hash` behind (`var_destroy` in
/// `oom_call_function_003.phpt`).
#[cold]
fn abandon_for_oom(vm: &mut Vm, d: &UnserRc, rest: impl Iterator<Item = Dtor>) -> VmResult<()> {
    d.borrow_mut().dtors.extend(rest);
    ABANDONED_UNSER.with(|u| u.borrow_mut().push(d.clone()));
    vm.raise_pending_oom()?;
    Err(Throw::Fatal)
}

/// Parses `options` (`allowed_classes`, `max_depth`); `func` names the
/// caller in the errors.
fn apply_options(vm: &mut Vm, d: &UnserRc, opts: &ZArray, func: &str) -> VmResult<()> {
    if let Some(classes) = opts.get(&ArrayKey::Str(ZStr::from("allowed_classes"))) {
        let classes = classes.deref();
        match classes.kind() {
            Kind::Array(list) => {
                let mut set = HashSet::new();
                for (_, e) in list {
                    let e = e.deref();
                    if !e.ty_in(php_runtime::tymask::STRING | php_runtime::tymask::OBJECT) {
                        return Err(vm.make_throw(
                            "TypeError",
                            &format!(
                                "{func}(): Option \"allowed_classes\" must be an array of class names, {} given",
                                given_type(&e)
                            ),
                        ));
                    }
                    let n = vm.to_zstr(&e)?;
                    if !valid_class_name(n.as_bytes()) {
                        return Err(vm.make_throw(
                            "ValueError",
                            &format!(
                                "{func}(): Option \"allowed_classes\" must be an array of class names, \"{}\" given",
                                n.to_string_lossy()
                            ),
                        ));
                    }
                    set.insert(n.as_bytes().to_ascii_lowercase());
                }
                d.borrow_mut().allowed = Some(set);
            }
            Kind::Bool(true) => {}
            Kind::Bool(false) => d.borrow_mut().allowed = Some(HashSet::new()),
            _ => {
                return Err(vm.make_throw(
                    "TypeError",
                    &format!(
                        "{func}(): Option \"allowed_classes\" must be of type array|bool, {} given",
                        given_type(&classes)
                    ),
                ))
            }
        }
    }
    if let Some(md) = opts.get(&ArrayKey::Str(ZStr::from("max_depth"))) {
        let Owned::Int(n) = md.deref().into_owned() else {
            return Err(vm.make_throw(
                "TypeError",
                &format!(
                    "{func}(): Option \"max_depth\" must be of type int, {} given",
                    given_type(&md.deref())
                ),
            ));
        };
        if n < 0 {
            return Err(vm.make_throw(
                "ValueError",
                &format!("{func}(): Option \"max_depth\" must be greater than or equal to 0"),
            ));
        }
        let mut d = d.borrow_mut();
        d.max_depth = n;
        d.cur_depth = 0;
    }
    Ok(())
}

/// What php-src allocates at most for each byte of a serialized array: 38.4
/// bytes for `i:0;a:1:{}` (an array of its own, a table of eight buckets, a
/// `var_hash` entry), and some room.
const MAX_GROWTH: usize = 48;

/// Up to this length nothing is asked: the memory of its `var_hash` is one
/// block, and a parser that crosses the limit notices it.
const SHORT: usize = 1024;

/// Whether unserializing `len` bytes stays below `memory_limit` whatever
/// they are. Only then may a parser do without the `var_hash`, whose memory
/// counts: near the limit (the `oom_unserialize_*` tests) [`Unserializer`]
/// reports the fatal error where php-src does.
#[inline]
fn stays_below_limit(len: usize) -> bool {
    len <= SHORT
        || php_memlimit::is_unlimited()
        || len
            .checked_mul(MAX_GROWTH)
            .is_some_and(|n| php_memlimit::would_fit(n.saturating_add(1 << 20)))
}

/// `php_unserialize_with_options()`; `func` names the caller in option
/// errors (diagnostics name the running builtin, like `php_error_docref`).
fn unserialize_with_options(
    vm: &mut Vm,
    buf: &[u8],
    opts: Option<&ZArray>,
    func: &str,
) -> VmResult<Value> {
    // (A call that joins another's `var_hash` has to fill it.)
    let direct = (is_locked() || !vm.unserialize_context_active()) && stays_below_limit(buf.len());
    let mut answers = Answers::new();
    if direct && opts.is_none() {
        match Direct::parse(vm, buf, None, vm.ini_long("unserialize_max_depth")) {
            Ok((v, delayed)) => {
                root_result(&v);
                if !delayed.is_empty() {
                    let (d, outermost) = unser_init(vm);
                    d.borrow_mut().dtors = delayed;
                    if let Err(t) = unser_destroy(vm, &d, outermost, true) {
                        crate::gc::possible_root(&v);
                        return Err(t);
                    }
                }
                return Ok(unwrapped(v));
            }
            Err(a) => answers = a,
        }
    }
    let (d, outermost) = unser_init(vm);
    let prev = {
        let b = d.borrow();
        (b.allowed.clone(), b.max_depth, b.cur_depth)
    };
    let restore = |d: &UnserRc| {
        let mut b = d.borrow_mut();
        b.allowed.clone_from(&prev.0);
        b.max_depth = prev.1;
        b.cur_depth = prev.2;
    };
    if let Some(o) = opts {
        if let Err(t) = apply_options(vm, &d, o, func) {
            restore(&d);
            let _ = unser_destroy(vm, &d, outermost, false);
            return Err(t);
        }
    }
    if direct && opts.is_some() {
        let (allowed, max_depth) = {
            let b = d.borrow();
            (b.allowed.clone(), b.max_depth)
        };
        match Direct::parse(vm, buf, allowed.as_ref(), max_depth) {
            Ok((v, delayed)) => {
                root_result(&v);
                d.borrow_mut().dtors = delayed;
                if let Err(t) = unser_destroy(vm, &d, outermost, true) {
                    crate::gc::possible_root(&v);
                    return Err(t);
                }
                return Ok(unwrapped(v));
            }
            Err(a) => answers = a,
        }
    }
    let (value, mut done) = with_var_hash(vm, buf, &d, outermost, answers)?;
    restore(&d);
    if done.is_err() {
        destroy_after_throw(vm, &d, outermost, &mut done)?;
        value.inspect(crate::gc::possible_root);
        return done.map(|()| Value::Bool(false));
    }
    if outermost {
        // `gc_check_possible_root()` of the outermost call's result, before
        // `PHP_VAR_UNSERIALIZE_DESTROY` runs the delayed calls.
        if let Some(v) = value.as_ref() {
            root_result(v);
        }
    }
    if let Err(t) = unser_destroy(vm, &d, outermost, true) {
        value.inspect(crate::gc::possible_root);
        return Err(t);
    }
    Ok(match value {
        Some(v) => unwrapped(v),
        None => Value::Bool(false),
    })
}

/// Reads `buf` as php-src does. The value (`None`: the text is broken), and
/// the exception there is by then; an error here ends the script.
fn with_var_hash(
    vm: &mut Vm,
    buf: &[u8],
    d: &UnserRc,
    outermost: bool,
    answers: Answers,
) -> VmResult<(Option<Value>, VmResult<()>)> {
    let at = d.borrow_mut().place_for_result(outermost);
    let first = d.borrow().values.len();
    let mut u = Unserializer::new(buf, 0, d.clone(), answers);
    let parsed = u.value(vm, &at);
    if matches!(parsed, Err(Throw::Fatal)) {
        ABANDONED_UNSER.with(|u| u.borrow_mut().push(d.clone()));
        return Err(Throw::Fatal);
    }
    let pos = u.cur.pos;
    let (parsed, complete) = u.finish(parsed);
    if !complete {
        d.borrow_mut().forget(first);
    }
    // (A handler that throws must not skip what the caller does next: the
    // context would stay open, and every later call would join it and
    // inherit this call's options.)
    let mut done = parsed.and_then(|complete| {
        if !complete {
            let what = format!("Error at offset {pos} of {} bytes", buf.len());
            vm.docref(E_WARNING, &what)
        } else if pos < buf.len() {
            let what = format!("Extra data starting at offset {pos} of {} bytes", buf.len());
            vm.docref(E_WARNING, &what)
        } else {
            Ok(())
        }
    });
    let value = if outermost {
        let v = {
            let mut d = d.borrow_mut();
            d.forget_all();
            d.roots.pop()
        };
        if complete {
            v
        } else {
            // `zval_ptr_dtor(return_value)`.
            v.inspect(crate::gc::possible_root);
            run_destructors(vm, &mut done)?;
            None
        }
    } else if complete {
        d.borrow_mut().with(&at, |s| (**s).clone())
    } else {
        None
    };
    Ok((value, done))
}

/// `gc_check_possible_root()` of a result: of a reference its value.
fn root_result(v: &Value) {
    crate::gc::root_live_value(&v.deref());
}

/// `zend_unwrap_reference()`: a reference that lives on is no possible root
/// for it.
fn unwrapped(v: Value) -> Value {
    if !v.ty_in(php_runtime::tymask::REFERENCE) {
        return v;
    }
    let inner = v.deref();
    v.drop_nogc();
    inner
}

impl Vm {
    /// `php_var_unserialize()` of one value of `data` starting at
    /// `offset`, sharing the active `unserialize()` call's `var_hash`
    /// (back-references `R:`/`r:` cross into and out of a native
    /// `Serializable::unserialize()` payload such as `SplObjectStorage`'s)
    /// and its options. Returns the value and the offset after it, or the
    /// failure offset. Outside an `unserialize()` call a fresh context is
    /// used (and its delayed `__wakeup()`/`__unserialize()` calls run).
    /// `PHP_VAR_UNSERIALIZE_INIT` … `PHP_VAR_UNSERIALIZE_DESTROY` around
    /// `f`: [`Vm::unserialize_nested`] calls inside share one `var_hash`
    /// (a native `Serializable::unserialize()` called directly), and the
    /// delayed `__wakeup()`/`__unserialize()` calls run at the end. Inside
    /// an active `unserialize()` it only joins that call's context.
    pub fn with_unserialize_context<R>(
        &mut self,
        f: impl FnOnce(&mut Vm) -> VmResult<R>,
    ) -> VmResult<R> {
        let (d, outermost) = unser_init(self);
        let r = f(self);
        if matches!(r, Err(Throw::Fatal)) {
            ABANDONED_UNSER.with(|u| u.borrow_mut().push(d));
            return Err(Throw::Fatal);
        }
        let ok = r.is_ok();
        let destroyed = unser_destroy(self, &d, outermost, ok);
        match (r, destroyed) {
            (Err(t), _) | (Ok(_), Err(t)) => Err(t),
            (Ok(v), Ok(())) => Ok(v),
        }
    }

    /// `PHP_VAR_UNSERIALIZE_INIT` for native code that cannot run inside
    /// [`Vm::with_unserialize_context`] (the session decoders, which store
    /// every value as soon as it is parsed): until the matching
    /// [`Vm::end_unserialize_context`], [`Vm::unserialize_nested`] calls
    /// (and `unserialize()` calls made from `Serializable::unserialize()`)
    /// share one `var_hash`.
    pub fn begin_unserialize_context(&mut self) {
        let opened = unser_init(self);
        OPENED_UNSER.with(|o| o.borrow_mut().push(opened));
    }

    /// `PHP_VAR_UNSERIALIZE_DESTROY` of the innermost context from
    /// [`Vm::begin_unserialize_context`]: the outermost one runs the
    /// delayed `__wakeup()`/`__unserialize()` calls when `run` (no
    /// exception is pending). After a fatal error (`bailout`) the context
    /// is abandoned instead, as `zend_bailout()` skips the destroy.
    pub fn end_unserialize_context(&mut self, run: bool, bailout: bool) -> VmResult<()> {
        let Some((d, outermost)) = OPENED_UNSER.with(|o| o.borrow_mut().pop()) else {
            return Ok(());
        };
        if bailout {
            ABANDONED_UNSER.with(|u| u.borrow_mut().push(d));
            return Ok(());
        }
        unser_destroy(self, &d, outermost, run)
    }

    /// `php_unserialize_with_options()` for native callers such as
    /// `Phar::getMetadata()`: `unserialize()` semantics (options,
    /// delayed `__wakeup()`/`__unserialize()` calls, `false` on failure),
    /// with warnings naming the running builtin and option errors naming
    /// `function_name`.
    pub fn unserialize_with_options(
        &mut self,
        data: &[u8],
        options: Option<&ZArray>,
        function_name: &str,
    ) -> VmResult<Value> {
        unserialize_with_options(self, data, options, function_name)
    }

    pub fn unserialize_nested(
        &mut self,
        data: &[u8],
        offset: usize,
    ) -> VmResult<Result<(Value, usize), usize>> {
        unserialize_one(self, data, offset, true)
    }

    /// `php_var_unserialize()` into a `var_tmp_var()` of the shared
    /// `var_hash`: like [`Vm::unserialize_nested`], but the value comes back
    /// in a cell (a `Value::Reference`) which the context holds too, so `R:`
    /// back-references in later values of the same context share it, or make
    /// a reference of what is inside it. The session decoders
    /// store it into `$_SESSION` as PHP stores the `IS_PTR` placeholder and
    /// finish with [`Vm::unwrap_unserialized_cells`] before ending the
    /// context (`php_session_normalize_vars()`).
    pub fn unserialize_nested_cell(
        &mut self,
        data: &[u8],
        offset: usize,
    ) -> VmResult<Result<(Value, usize), usize>> {
        unserialize_one(self, data, offset, false)
    }

    /// Replaces the cells of [`Vm::unserialize_nested_cell`] that only
    /// `values` (and the active context) hold by their values: a cell an `R:`
    /// back-reference targeted stays a reference, shared by every value
    /// holding it. `values` must hold every other handle of a cell (moved
    /// in, not cloned), as the decision counts handles.
    pub fn unwrap_unserialized_cells(&mut self, values: &mut [Value]) {
        let active = if is_locked() {
            None
        } else {
            UNSER.with(|u| {
                let u = u.borrow();
                u.1.clone().filter(|_| u.0 > 0)
            })
        };
        // (`dtors` of the context holds each cell too.)
        let handles = if active.is_some() { 2 } else { 1 };
        for v in values {
            if let Some(r) = v.as_php_ref().filter(|r| r.refcount() <= handles) {
                let inner = r.get();
                without_root_recording(|| *v = inner);
            }
        }
    }
}

/// `php_var_unserialize()` of one value of `data` at `offset` in the
/// active context. Without `unwrap` it comes in a cell (see
/// [`Vm::unserialize_nested_cell`]).
fn unserialize_one(
    vm: &mut Vm,
    data: &[u8],
    offset: usize,
    unwrap: bool,
) -> VmResult<Result<(Value, usize), usize>> {
    let (d, outermost) = unser_init(vm);
    let at = d.borrow_mut().place_for_result(false);
    let first = d.borrow().values.len();
    let mut u = Unserializer::new(data, offset, d.clone(), Answers::new());
    let parsed = u.value(vm, &at);
    if matches!(parsed, Err(Throw::Fatal)) {
        ABANDONED_UNSER.with(|u| u.borrow_mut().push(d));
        return Err(Throw::Fatal);
    }
    let pos = u.cur.pos;
    let value = match u.finish(parsed).0 {
        Ok(true) if unwrap => d.borrow_mut().with(&at, |s| s.deref()),
        Ok(true) => {
            let cell = d.borrow_mut().reference(&at);
            cell.map(|(r, _)| Value::Reference(r))
        }
        Ok(false) => {
            d.borrow_mut().forget(first);
            None
        }
        Err(t) => {
            d.borrow_mut().forget(first);
            let mut thrown = Err(t);
            destroy_after_throw(vm, &d, outermost, &mut thrown)?;
            return thrown.map(|()| Err(pos));
        }
    };
    unser_destroy(vm, &d, outermost, true)?;
    Ok(match value {
        Some(v) => Ok((v, pos)),
        None => Err(pos),
    })
}

fn unserialize(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let data = s(a, 0);
    let opts = if a.has(1) { Some(arr(a, 1)) } else { None };
    unserialize_with_options(vm, data.as_bytes(), opts.as_ref(), "unserialize")
}

/// Registers `serialize()` / `unserialize()`.
pub(crate) fn register(vm: &mut Vm) {
    vm.startup_hooks.push(request_startup);
    vm.shutdown_hooks.push(request_shutdown);
    super::reg(vm, "serialize(mixed $value): string", serialize);
    super::reg(
        vm,
        "unserialize(string $data, array $options = []): mixed",
        unserialize,
    );
}

#[cfg(test)]
mod tests {
    use super::{unescape, valid_class_name};
    use crate::{Vm, VmOptions};
    use php_runtime::{ArrayKey, PhpRef, Value};
    #[allow(unused_imports)]
    use php_runtime::{KeyOwned, KeyRef, Kind, KindMut, Owned};
    use std::cell::RefCell;
    use std::io::Write;
    use std::rc::Rc;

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

    /// The session decoders' path: values parsed into cells stay subject to
    /// later `R:` back-references until they are unwrapped together.
    #[test]
    fn nested_cells_become_shared_references_when_back_referenced() {
        let mut vm = Vm::new(&VmOptions::default(), Box::new(Sink::default()));
        vm.begin_unserialize_context();
        let data = b"foo|a:3:{i:0;i:1;i:1;i:2;i:2;i:3;}guff|R:1;bar|a:1:{i:0;i:5;}baz|R:6;x|i:7;";
        let parse = |vm: &mut Vm, off: usize| -> (Value, usize) {
            match vm.unserialize_nested_cell(data, off) {
                Ok(Ok(r)) => r,
                other => panic!("parse at {off}: {other:?}"),
            }
        };
        let (foo, end) = parse(&mut vm, 4);
        assert_eq!(end, 34);
        assert!(foo.ty_in(php_runtime::tymask::REFERENCE));
        let (guff, end) = parse(&mut vm, 39);
        assert_eq!(end, 43);
        let (bar, end) = parse(&mut vm, 47);
        assert_eq!(end, 61);
        let (baz, end) = parse(&mut vm, 65);
        assert_eq!(end, 69);
        let (x, end) = parse(&mut vm, 71);
        assert_eq!(end, 75);
        let mut values = vec![foo, guff, bar, baz, x];
        vm.unwrap_unserialized_cells(&mut values);
        vm.end_unserialize_context(true, false).unwrap();
        let [foo, guff, bar, baz, x] = values.as_slice() else {
            panic!()
        };
        // `guff|R:1;` made foo's cell a reference both entries share.
        let (Kind::Reference(f), Kind::Reference(g)) = (foo.kind(), guff.kind()) else {
            panic!("{foo:?} {guff:?}")
        };
        assert!(PhpRef::ptr_eq(f, g));
        assert_eq!(f.refcount(), 2);
        let Owned::Array(shared) = f.get().into_owned() else {
            panic!("{foo:?}")
        };
        assert_eq!(shared.len(), 3);
        // `baz|R:6;` targeted bar's element 0: bar stays a plain array whose
        // element is the reference baz shares.
        let Some(b) = bar.as_array() else {
            panic!("{bar:?}")
        };
        let (Some(Kind::Reference(e)), Kind::Reference(z)) =
            (b.get(&ArrayKey::Int(0)).map(Value::kind), baz.kind())
        else {
            panic!("{bar:?} {baz:?}")
        };
        assert!(PhpRef::ptr_eq(e, z));
        assert!(matches!(e.get().into_owned(), Owned::Int(5)));
        // Nothing referred to x: a plain value.
        assert!(matches!(x.kind(), Kind::Int(7)));
    }

    #[test]
    fn callback_func_name_with_nul_is_cut_in_the_reason() {
        let out = run(
            "<?php ini_set('unserialize_callback_func', \"foo\\0butno\");\n\
             function foo($n) {}\n\
             try { unserialize('O:3:\"FOO\":0:{}'); }\n\
             catch (Error $e) { echo $e->getMessage(); }",
        );
        assert_eq!(
            out,
            "Invalid callback foo\0butno, function \"foo\" not found or invalid function name"
        );
    }

    #[test]
    fn callback_func_resolves_parent_in_the_calling_scope() {
        let out = run("<?php ini_set('unserialize_callback_func', 'parent::cb');\n\
             class P { static function cb($n) { echo __CLASS__, \" $n\\n\"; eval('class Foo {}'); } }\n\
             class C extends P { function u($s) { return unserialize($s); } }\n\
             try { unserialize('O:3:\"Bar\":0:{}'); }\n\
             catch (Error $e) { echo $e->getMessage(), \"\\n\"; }\n\
             echo get_class((new C)->u('O:3:\"Foo\":0:{}'));");
        assert!(out.starts_with(
            "Invalid callback parent::cb, cannot access \"parent\" when no class scope is active\n"
        ));
        assert!(out.contains("Use of \"parent\" in callables is deprecated"));
        assert!(out.ends_with("P Foo\nFoo"), "{out}");
    }

    #[test]
    fn incomplete_object_refuses_references_and_method_calls() {
        let out = run("<?php $i = unserialize('O:1:\"C\":1:{s:1:\"p\";i:1;}');\n\
             foreach ([function () use ($i) { $x = 1; $i->p = &$x; }, function () use ($i) { $r = &$i->p; },\n\
             fn() => $i->p[] = 1, fn() => $i->f()] as $f) {\n\
             try { $f(); echo \"ok\\n\"; } catch (Error $e) { echo substr($e->getMessage(), 0, 31), \"\\n\"; } }");
        assert_eq!(
            out,
            "The script tried to modify a pr\n\
             The script tried to modify a pr\n\
             The script tried to modify a pr\n\
             The script tried to call a meth\n"
        );
    }

    #[test]
    fn plain_keys_reach_inherited_private_properties() {
        // `is_property_visibility_changed`: `properties_info` of C holds
        // P's private properties under their plain names.
        let out = run("<?php class P { private ?array $h = null; private $u; }\n\
             #[AllowDynamicProperties] class C extends P {}\n\
             var_dump(unserialize('O:1:\"C\":1:{s:1:\"u\";s:1:\"a\";}'));\n\
             try { unserialize('O:1:\"C\":1:{s:1:\"h\";i:5;}'); }\n\
             catch (TypeError $e) { echo $e->getMessage(), \"\\n\"; }");
        assert_eq!(
            out,
            "object(C)#1 (2) {\n  [\"h\":\"P\":private]=>\n  NULL\n  [\"u\":\"P\":private]=>\n  string(1) \"a\"\n}\n\
             Cannot assign int to property P::$h of type ?array\n"
        );
    }

    #[test]
    fn typed_property_references() {
        let out = run("<?php class A { public int $a; public $b; }\n\
             class D { public int $a; public float $b; }\n\
             $o = unserialize('O:1:\"A\":2:{s:1:\"a\";i:1;s:1:\"b\";R:2;}');\n\
             try { $o->b = 'x'; } catch (TypeError $e) { echo $e->getMessage(), \"\\n\"; }\n\
             var_dump(unserialize('O:1:\"D\":1:{s:1:\"b\";i:1;}')->b);\n\
             var_dump(unserialize('O:1:\"D\":2:{s:1:\"b\";i:1;s:1:\"b\";i:2;}')->b);\n\
             foreach (['O:1:\"D\":2:{s:1:\"a\";i:1;s:1:\"b\";R:2;}',\n\
                       'O:1:\"D\":2:{s:1:\"b\";i:1;s:1:\"a\";R:2;}'] as $s) {\n\
             try { unserialize($s); } catch (TypeError $e) { echo $e->getMessage(), \"\\n\"; } }");
        assert_eq!(
            out,
            "Cannot assign string to reference held by property A::$a of type int\n\
             float(1)\n\
             float(2)\n\
             Reference with value of type int held by property D::$a of type int is not compatible with property D::$b of type float\n\
             Cannot assign float to property D::$a of type int\n"
        );
    }

    #[test]
    fn parse_cell_teardown_buffers_no_possible_roots() {
        use php_runtime::{ref_roots, HashTable, PhpRef, Value, ZArray};
        let prev = ref_roots::set_recording(true);
        drop(ref_roots::take());
        let mut tbl = HashTable::new();
        let _ = tbl.push(Value::Int(1));
        let cell = PhpRef::new(Value::Array(ZArray::from_table(tbl)));
        let table_handle = cell.clone();
        super::without_root_recording(|| drop(cell));
        assert_eq!(ref_roots::len(), 0);
        // Recording is restored afterwards.
        let again = table_handle.clone();
        drop(again);
        assert_eq!(ref_roots::len(), 1);
        drop(ref_roots::take());
        drop(table_handle);
        ref_roots::set_recording(prev);
    }

    #[test]
    fn class_names() {
        assert!(valid_class_name(b"Foo\\Bar_1"));
        assert!(!valid_class_name(b"Foo-Bar"));
        assert!(!valid_class_name(b"a b"));
    }

    #[test]
    fn s_format_escapes() {
        assert_eq!(unescape(b"a\\41b", 0, 3), Some((b"aAb".to_vec(), 5)));
        assert_eq!(unescape(b"\\4", 0, 1), None);
    }

    /// A warning of `unserialize()` that a user error handler turns into an
    /// exception still closes the call: its options and its `var_hash` end
    /// with it (expected output from C PHP 8.5).
    #[test]
    fn options_end_with_a_call_whose_warning_throws() {
        let out = run(r#"<?php
class Foo { public $x = 1; }
function chk($l) { echo $l, ": ", get_class(unserialize('O:3:"Foo":0:{}')), "\n"; }
set_error_handler(function ($no, $str) { throw new ErrorException($str, 0, $no); });
try { unserialize('{1:somebroken}', ['allowed_classes' => false]); } catch (Throwable $e) { echo get_class($e), ": ", $e->getMessage(), "\n"; }
chk("error");
try { unserialize('O:3:"Foo":1:{garbage', ['allowed_classes' => ['Bar'], 'max_depth' => 3]); } catch (Throwable $e) { echo get_class($e), ": ", $e->getMessage(), "\n"; }
chk("error in object");
try { unserialize('i:1;i:2;', ['allowed_classes' => false, 'max_depth' => 3]); } catch (Throwable $e) { echo get_class($e), ": ", $e->getMessage(), "\n"; }
chk("extra data");
var_dump(unserialize('a:1:{i:0;a:1:{i:0;a:1:{i:0;a:1:{i:0;a:1:{i:0;i:1;}}}}}') !== false);
"#);
        assert_eq!(
            out,
            "ErrorException: unserialize(): Error at offset 0 of 14 bytes\n\
             error: Foo\n\
             ErrorException: unserialize(): Error at offset 13 of 20 bytes\n\
             error in object: Foo\n\
             ErrorException: unserialize(): Extra data starting at offset 4 of 8 bytes\n\
             extra data: Foo\n\
             bool(true)\n"
        );
    }

    /// Scalar, int boundary, and large (>64 KiB) `ZStrBuilder` serialization
    /// outputs match C PHP 8.5 byte-for-byte.
    #[test]
    fn serialize_scalars_and_large_zstrbuilder_output() {
        let out = run(r#"<?php
echo serialize(null), "\n";
echo serialize(true), "\n";
echo serialize(false), "\n";
echo serialize([0, -1, 42, 99, 100, PHP_INT_MIN, PHP_INT_MAX]), "\n";
echo serialize(""), "\n";
echo serialize("hello"), "\n";
$big = str_repeat("a", 70000);
$ser = serialize($big);
echo strlen($ser), ":", substr($ser, 0, 12), ":", substr($ser, -4), "\n";
"#);
        assert_eq!(
            out,
            "N;\n\
             b:1;\n\
             b:0;\n\
             a:7:{i:0;i:0;i:1;i:-1;i:2;i:42;i:3;i:99;i:4;i:100;i:5;i:-9223372036854775808;i:6;i:9223372036854775807;}\n\
             s:0:\"\";\n\
             s:5:\"hello\";\n\
             70011:s:70000:\"aaa:aa\";\n"
        );
    }

    /// Float formatting (`-0.0`, `INF`, `-INF`, `NAN`, `serialize_precision`
    /// including mid-call `ini_set` inside `__serialize()`).
    #[test]
    fn serialize_floats_and_precision() {
        let out = run(r#"<?php
foreach ([-1, 5, 17, 25] as $p) {
    ini_set("serialize_precision", (string)$p);
    echo "p=$p:", serialize([0.0, -0.0, 1.5, 1.0/3.0, INF, -INF, NAN]), "\n";
}
ini_set("serialize_precision", "-1");
class Prec {
    public function __serialize(): array {
        ini_set("serialize_precision", "4");
        return ["v" => 1.0/3.0];
    }
}
echo "mid:", serialize([1.0/3.0, new Prec(), 1.0/3.0]), "\n";
"#);
        assert_eq!(
            out,
            "p=-1:a:7:{i:0;d:0;i:1;d:-0;i:2;d:1.5;i:3;d:0.3333333333333333;i:4;d:INF;i:5;d:-INF;i:6;d:NAN;}\n\
             p=5:a:7:{i:0;d:0;i:1;d:-0;i:2;d:1.5;i:3;d:0.33333;i:4;d:INF;i:5;d:-INF;i:6;d:NAN;}\n\
             p=17:a:7:{i:0;d:0;i:1;d:-0;i:2;d:1.5;i:3;d:0.33333333333333331;i:4;d:INF;i:5;d:-INF;i:6;d:NAN;}\n\
             p=25:a:7:{i:0;d:0;i:1;d:-0;i:2;d:1.5;i:3;d:0.3333333333333333148296163;i:4;d:INF;i:5;d:-INF;i:6;d:NAN;}\n\
             mid:a:3:{i:0;d:0.3333333333333333;i:1;O:4:\"Prec\":1:{s:1:\"v\";d:0.3333;}i:2;d:0.3333;}\n"
        );
    }

    /// Packed hole-free, holed packed, mixed, shared acyclic, and deeply
    /// nested arrays (both inside and beyond the direct depth limit of 128).
    #[test]
    fn serialize_packed_holed_mixed_and_deep_arrays() {
        let out = run(r#"<?php
$h = [10, 20, 30, 40];
unset($h[1], $h[2]);
$sub = [1, "x"];
echo serialize([[], [1, 2, 3], $h, ["k" => "v", 5 => true, -2 => null], [$sub, $sub]]), "\n";
$a = 1;
for ($i = 0; $i < 50; $i++) { $a = [$a]; }
echo "d50:", strlen(serialize($a)), "\n";
for ($i = 0; $i < 100; $i++) { $a = [$a]; }
echo "d150:", strlen(serialize($a)), "\n";
"#);
        assert_eq!(
            out,
            "a:5:{i:0;a:0:{}i:1;a:3:{i:0;i:1;i:1;i:2;i:2;i:3;}i:2;a:2:{i:0;i:10;i:3;i:40;}i:3;a:3:{s:1:\"k\";s:1:\"v\";i:5;b:1;i:-2;N;}i:4;a:2:{i:0;a:2:{i:0;i:1;i:1;s:1:\"x\";}i:1;a:2:{i:0;i:1;i:1;s:1:\"x\";}}}\n\
             d50:504\n\
             d150:1504\n"
        );
    }

    /// `stdClass`, plain classes with public/protected/private/shadowed/uninit/
    /// unset/dynamic properties, and property-hook bailout.
    #[test]
    fn serialize_stdclass_and_plain_classes() {
        let out = run(r#"<?php
$s0 = new stdClass();
$s1 = (object)[0 => "a", "123" => "b", "k" => [1, 2]];
echo "std:", serialize([$s0, $s1]), "\n";

#[AllowDynamicProperties]
class Base {
    private int $p = 1;
    private int $uninitPriv;
    protected string $prot = "hi";
    public int $pub = 2;
    public int $uninitPub;
}
#[AllowDynamicProperties]
class Child extends Base {
    private int $p = 3;
    public $unsetMe = 4;
}
$c = new Child();
unset($c->unsetMe);
$c->dyn = "extra";
echo "cls:", serialize($c), "\n";

class Hooked {
    public int $x {
        get => 42;
    }
    public int $y = 1 {
        set => $value * 2;
    }
}
echo "hooked:", serialize(new Hooked()), "\n";
"#);
        assert_eq!(
            out,
            "std:a:2:{i:0;O:8:\"stdClass\":0:{}i:1;O:8:\"stdClass\":3:{s:1:\"0\";s:1:\"a\";s:3:\"123\";s:1:\"b\";s:1:\"k\";a:2:{i:0;i:1;i:1;i:2;}}}\n\
             cls:O:5:\"Child\":5:{s:7:\"\0Base\0p\";i:1;s:7:\"\0*\0prot\";s:2:\"hi\";s:3:\"pub\";i:2;s:8:\"\0Child\0p\";i:3;s:3:\"dyn\";s:5:\"extra\";}\n\
             hooked:O:6:\"Hooked\":1:{s:1:\"y\";i:1;}\n"
        );
    }

    /// `r:`/`R:` references, `rc == 1` unwrapping, >8 distinct objects, array
    /// and object cycles, and nested `serialize()` inside `Serializable`
    /// (bug #79031).
    #[test]
    fn serialize_references_backrefs_and_cycles() {
        let out = run(r#"<?php
$x = 7;
$rc1 = [&$x];
unset($x);
$y = 8;
$rc2 = [&$y, &$y];
$o = new stdClass();
$o->v = 1;
$o2 = $o;
$objRef1 = [&$o, $o2];
unset($o);
$subObj = [new stdClass()];
$dupInArr = [$subObj, $subObj];
echo "rc1:", serialize($rc1), "\n";
echo "rc2:", serialize($rc2), "\n";
echo "oref:", serialize($objRef1), "\n";
echo "dupa:", serialize($dupInArr), "\n";

$a = [1];
$a[] = &$a;
echo "cyc2:", serialize($a), "\n";
$b = $a;
unset($a);
echo "cyc1:", serialize($b), "\n";

$c1 = new stdClass();
$c2 = new stdClass();
$c1->b = $c2;
$c2->a = $c1;
echo "ocyc:", serialize($c1), "\n";

$o8 = [];
for ($i = 0; $i < 8; $i++) { $t = new stdClass(); $t->n = $i; $o8[] = $t; }
echo "o8:", serialize($o8), "\n";
$o9 = $o8;
$t = new stdClass();
$t->n = 8;
$o9[] = $t;
echo "o9:", serialize($o9), "\n";
"#);
        assert_eq!(
            out,
            "rc1:a:1:{i:0;i:7;}\n\
             rc2:a:2:{i:0;i:8;i:1;R:2;}\n\
             oref:a:2:{i:0;O:8:\"stdClass\":1:{s:1:\"v\";i:1;}i:1;r:2;}\n\
             dupa:a:2:{i:0;a:1:{i:0;O:8:\"stdClass\":0:{}}i:1;a:1:{i:0;r:3;}}\n\
             cyc2:a:2:{i:0;i:1;i:1;a:2:{i:0;i:1;i:1;R:3;}}\n\
             cyc1:a:2:{i:0;i:1;i:1;N;}\n\
             ocyc:O:8:\"stdClass\":1:{s:1:\"b\";O:8:\"stdClass\":1:{s:1:\"a\";r:1;}}\n\
             o8:a:8:{i:0;O:8:\"stdClass\":1:{s:1:\"n\";i:0;}i:1;O:8:\"stdClass\":1:{s:1:\"n\";i:1;}i:2;O:8:\"stdClass\":1:{s:1:\"n\";i:2;}i:3;O:8:\"stdClass\":1:{s:1:\"n\";i:3;}i:4;O:8:\"stdClass\":1:{s:1:\"n\";i:4;}i:5;O:8:\"stdClass\":1:{s:1:\"n\";i:5;}i:6;O:8:\"stdClass\":1:{s:1:\"n\";i:6;}i:7;O:8:\"stdClass\":1:{s:1:\"n\";i:7;}}\n\
             o9:a:9:{i:0;O:8:\"stdClass\":1:{s:1:\"n\";i:0;}i:1;O:8:\"stdClass\":1:{s:1:\"n\";i:1;}i:2;O:8:\"stdClass\":1:{s:1:\"n\";i:2;}i:3;O:8:\"stdClass\":1:{s:1:\"n\";i:3;}i:4;O:8:\"stdClass\":1:{s:1:\"n\";i:4;}i:5;O:8:\"stdClass\":1:{s:1:\"n\";i:5;}i:6;O:8:\"stdClass\":1:{s:1:\"n\";i:6;}i:7;O:8:\"stdClass\":1:{s:1:\"n\";i:7;}i:8;O:8:\"stdClass\":1:{s:1:\"n\";i:8;}}\n"
        );

        let nested = run(r#"<?php
class S implements Serializable {
    public $inner;
    public function serialize() { return serialize($this->inner); }
    public function unserialize($d) { $this->inner = unserialize($d); }
}
$shared = new stdClass();
$s = new S();
$s->inner = $shared;
echo "bug79031:", serialize([$shared, $s]);
"#);
        assert!(
            nested.ends_with("bug79031:a:2:{i:0;O:8:\"stdClass\":0:{}i:1;C:1:\"S\":4:{r:2;}}"),
            "{nested}"
        );
    }

    /// Direct fast-path acceptance (`Some`) on `direct::fn_of_name(b"serialize")`
    /// for scalars, >64 KiB outputs, packed/holed/mixed arrays, `stdClass`, up to
    /// 8 distinct objects, and `rc == 1` references.
    #[test]
    fn direct_serialize_fast_path_accepts() {
        use php_runtime::{HashTable, ZArray, ZStr};

        let mut vm = Vm::new(&VmOptions::default(), Box::new(Sink::default()));
        // Populate `stack_budget`, as normal script execution does.
        let _ = vm.native_stack_exhausted();
        let direct = crate::direct::fn_of_name(b"serialize").expect("direct serialize");

        let ser_bytes = |vm: &Vm, v: &Value| -> Option<Vec<u8>> {
            direct(vm, &[v]).map(|res| match res.into_owned() {
                Owned::Str(s) => s.as_bytes().to_vec(),
                other => panic!("expected string, got {other:?}"),
            })
        };

        assert_eq!(ser_bytes(&vm, &Value::Null), Some(b"N;".to_vec()));
        assert_eq!(ser_bytes(&vm, &Value::Bool(true)), Some(b"b:1;".to_vec()));
        assert_eq!(ser_bytes(&vm, &Value::Int(-42)), Some(b"i:-42;".to_vec()));
        assert_eq!(ser_bytes(&vm, &Value::Float(-0.0)), Some(b"d:-0;".to_vec()));
        let big = Value::Str(ZStr::from(vec![b'x'; 70_000]));
        assert_eq!(ser_bytes(&vm, &big).map(|b| b.len()), Some(70_011));

        let big_arr = Value::Array(ZArray::from_values((0..5000).map(Value::Int)));
        assert!(ser_bytes(&vm, &big_arr).is_some_and(|b| b.len() > 65_536));

        let mut holed_ht = HashTable::new();
        let _ = holed_ht.push(Value::Int(10));
        let _ = holed_ht.push(Value::Int(20));
        let _ = holed_ht.push(Value::Int(30));
        let _ = holed_ht.remove_int(1);
        let holed = Value::Array(ZArray::from_table(holed_ht));
        assert_eq!(
            ser_bytes(&vm, &holed),
            Some(b"a:2:{i:0;i:10;i:2;i:30;}".to_vec())
        );

        let mut mixed_ht = HashTable::new();
        mixed_ht.insert(ArrayKey::Str(ZStr::from("k")), Value::Int(1));
        mixed_ht.insert(ArrayKey::Int(5), Value::Bool(false));
        let mixed = Value::Array(ZArray::from_table(mixed_ht));
        assert_eq!(
            ser_bytes(&vm, &mixed),
            Some(b"a:2:{s:1:\"k\";i:1;i:5;b:0;}".to_vec())
        );

        let empty_std = vm.std_object();
        assert_eq!(
            ser_bytes(&vm, &empty_std),
            Some(b"O:8:\"stdClass\":0:{}".to_vec())
        );
        let pop_std = vm.std_object();
        if let Kind::Object(o) = pop_std.kind() {
            vm.write_dynamic_prop(o, ZStr::from("a"), Value::Int(9));
        }
        assert_eq!(
            ser_bytes(&vm, &pop_std),
            Some(b"O:8:\"stdClass\":1:{s:1:\"a\";i:9;}".to_vec())
        );

        let eight: Vec<Value> = (0..8).map(|_| vm.std_object()).collect();
        let arr8 = Value::Array(ZArray::from_values(eight));
        assert!(ser_bytes(&vm, &arr8).is_some());

        let rc1 = PhpRef::new(Value::Int(5));
        let arr_rc1 = Value::Array(ZArray::from_values([Value::Reference(rc1)]));
        assert_eq!(ser_bytes(&vm, &arr_rc1), Some(b"a:1:{i:0;i:5;}".to_vec()));
    }

    /// Direct fast-path clean bailout (`None`) on >8 distinct objects, repeated
    /// objects (`r:`), `rc >= 2` references (`R:`), direct array self-cycles,
    /// and an active outer `SER` context (`is_active()`).
    #[test]
    fn direct_serialize_bailouts() {
        use php_runtime::ZArray;

        let mut vm = Vm::new(&VmOptions::default(), Box::new(Sink::default()));
        let _ = vm.native_stack_exhausted();
        let direct = crate::direct::fn_of_name(b"serialize").expect("direct serialize");

        let nine: Vec<Value> = (0..9).map(|_| vm.std_object()).collect();
        let arr9 = Value::Array(ZArray::from_values(nine));
        assert!(direct(&vm, &[&arr9]).is_none());

        let obj = vm.std_object();
        let dup = Value::Array(ZArray::from_values([obj.clone(), obj]));
        assert!(direct(&vm, &[&dup]).is_none());

        let rc2 = PhpRef::new(Value::Int(5));
        let arr_rc2 = Value::Array(ZArray::from_values([
            Value::Reference(rc2.clone()),
            Value::Reference(rc2),
        ]));
        assert!(direct(&vm, &[&arr_rc2]).is_none());

        let cyc_cell = PhpRef::new(Value::Null);
        let cyc_arr = ZArray::from_values([Value::Reference(cyc_cell.clone())]);
        cyc_cell.set(Value::Array(cyc_arr.clone()));
        drop(cyc_cell);
        let cyc_val = Value::Array(cyc_arr.clone());
        assert!(direct(&vm, &[&cyc_val]).is_none());
        if let Some(Kind::Reference(r)) = cyc_arr.get_int(0).map(Value::kind) {
            r.set(Value::Null);
        }

        assert!(!super::is_active());
        let _active = super::ser_init();
        assert!(super::is_active());
        assert!(direct(&vm, &[&Value::Int(1)]).is_none());
        super::ser_destroy();
        assert!(!super::is_active());
    }
}
