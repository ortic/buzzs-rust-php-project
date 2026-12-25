// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! Native state of the date classes and the object plumbing shared by them
//! (`php_date_obj`, `php_timezone_obj`, `php_interval_obj`,
//! `php_period_obj`, uninitialised-object errors, raw clones, the standard
//! property table).

use php_runtime::Kind;
use std::cell::RefCell;
use std::rc::Rc;

use php_date::api::Interval;
use php_date::parse::TimezoneSpec;
use php_date::{RelTime, Time};
use php_runtime::{ArrayKey, HashTable, Obj, Value, ZArray, ZStr};
use php_vm::class::{cflags, Class};
use php_vm::ext::{Throw, VmResult};
use php_vm::func::flags;
use php_vm::object;
use php_vm::Vm;

/// `php_date_obj`: `None` until a constructor/factory initialised it.
#[derive(Debug, Default)]
pub(crate) struct DateObj {
    pub(crate) time: Option<Time>,
}

impl Clone for DateObj {
    fn clone(&self) -> Self {
        Self {
            time: self.time.clone(),
        }
    }

    fn clone_from(&mut self, src: &Self) {
        match (&mut self.time, &src.time) {
            (Some(d), Some(s)) => d.copy_from(s),
            (d, s) => d.clone_from(s),
        }
    }
}

/// `php_timezone_obj`.
#[derive(Debug, Clone, Default)]
pub(crate) struct TzObj {
    pub(crate) tz: Option<TimezoneSpec>,
    pub(crate) name: Option<ZStr>,
}

/// `php_interval_obj`.
#[derive(Debug, Clone, Default)]
pub(crate) struct IntervalObj {
    pub(crate) iv: Option<Interval>,
}

/// `php_period_obj`.
#[derive(Debug, Clone, Default)]
pub(crate) struct PeriodObj {
    pub(crate) start: Option<Time>,
    pub(crate) start_ce: Option<Rc<Class>>,
    pub(crate) current: Option<Time>,
    pub(crate) end: Option<Time>,
    pub(crate) interval: Option<RelTime>,
    pub(crate) recurrences: i64,
    pub(crate) initialized: bool,
    pub(crate) include_start_date: bool,
    pub(crate) include_end_date: bool,
}

/// The time of a date object (cloned), `None` if uninitialised or not a
/// date object.
pub(crate) fn time_of(o: &Obj) -> Option<Time> {
    object::internal::<DateObj, _>(o, |s| s.time.clone()).flatten()
}

/// Replaces the time of a date object.
pub(crate) fn set_time(o: &Obj, t: Option<Time>) {
    let mut slot = Some(t);
    if object::internal::<DateObj, _>(o, |s| s.time = slot.take().flatten()).is_none() {
        object::set_internal(
            o,
            DateObj {
                time: slot.flatten(),
            },
        );
    }
}

/// Whether `o` holds an initialised time.
pub(crate) fn has_time(o: &Obj) -> bool {
    object::internal::<DateObj, _>(o, |s| s.time.is_some()).unwrap_or(false)
}

/// Whether `o` holds an initialised interval.
pub(crate) fn has_interval(o: &Obj) -> bool {
    object::internal::<IntervalObj, _>(o, |s| s.iv.is_some()).unwrap_or(false)
}

/// Runs `f` on the time of `o` and the interval of `iv` without cloning
/// either; `None` when either is uninitialised. `o` and `iv` must be
/// distinct objects (a date object is never an interval).
pub(crate) fn with_time_interval<R>(
    o: &Obj,
    iv: &Obj,
    f: impl FnOnce(&mut Time, &Interval) -> R,
) -> Option<R> {
    if Obj::ptr_eq(o, iv) {
        return None;
    }
    object::internal::<DateObj, _>(o, |d| {
        let t = d.time.as_mut()?;
        object::internal::<IntervalObj, _>(iv, |i| i.iv.as_ref().map(|iv| f(t, iv))).flatten()
    })
    .flatten()
}

/// Runs `f` on the times of two distinct date objects; `None` when either
/// is uninitialised.
pub(crate) fn with_two_times<R>(
    a: &Obj,
    b: &Obj,
    f: impl FnOnce(&mut Time, &mut Time) -> R,
) -> Option<R> {
    if Obj::ptr_eq(a, b) {
        return None;
    }
    object::internal::<DateObj, _>(a, |d| {
        let t1 = d.time.as_mut()?;
        object::internal::<DateObj, _>(b, |e| e.time.as_mut().map(|t2| f(t1, t2))).flatten()
    })
    .flatten()
}

/// Runs `f` on the initialised time of `o`, or throws the uninitialised
/// error.
pub(crate) fn with_time<R>(vm: &mut Vm, o: &Obj, f: impl FnOnce(&mut Time) -> R) -> VmResult<R> {
    let r = object::internal::<DateObj, _>(o, |s| s.time.as_mut().map(f)).flatten();
    match r {
        Some(r) => Ok(r),
        None => Err(uninit_error(vm, object::class_of(o))),
    }
}

/// The time of `o` or the uninitialised error.
pub(crate) fn require_time(vm: &mut Vm, o: &Obj) -> VmResult<Time> {
    match time_of(o) {
        Some(t) => Ok(t),
        None => Err(uninit_error(vm, object::class_of(o))),
    }
}

/// The zone of a `DateTimeZone` object.
pub(crate) fn tz_of(o: &Obj) -> Option<TimezoneSpec> {
    object::internal::<TzObj, _>(o, |s| s.tz.clone()).flatten()
}

/// Sets the zone of a `DateTimeZone` object.
pub(crate) fn set_tz(o: &Obj, tz: Option<TimezoneSpec>) {
    let mut slot = Some(tz);
    if object::internal::<TzObj, _>(o, |s| {
        s.tz = slot.take().flatten();
        s.name = None;
    })
    .is_none()
    {
        object::set_internal(
            o,
            TzObj {
                tz: slot.flatten(),
                name: None,
            },
        );
    }
}

/// The zone of `o` or the uninitialised error.
pub(crate) fn require_tz(vm: &mut Vm, o: &Obj) -> VmResult<TimezoneSpec> {
    match tz_of(o) {
        Some(t) => Ok(t),
        None => Err(uninit_error(vm, object::class_of(o))),
    }
}

/// Returns the cached `ZStr` name of a `DateTimeZone` object without
/// cloning `TimezoneSpec` or re-allocating on repeated calls.
pub(crate) fn tz_name(vm: &mut Vm, o: &Obj) -> VmResult<ZStr> {
    let r = object::internal::<TzObj, _>(o, |s| {
        let z = s.tz.as_ref()?;
        Some(s.name.get_or_insert_with(|| ZStr::from(z.name())).clone())
    })
    .flatten();
    match r {
        Some(name) => Ok(name),
        None => Err(uninit_error(vm, object::class_of(o))),
    }
}

/// The interval of a `DateInterval` object.
pub(crate) fn interval_of(o: &Obj) -> Option<Interval> {
    object::internal::<IntervalObj, _>(o, |s| s.iv.clone()).flatten()
}

/// The property-table keys `DateInterval` mirrors its fields under, interned
/// once so each interval construction hashes and allocates none of them.
const KEY_NAMES: [&str; 11] = [
    "y",
    "m",
    "d",
    "h",
    "i",
    "s",
    "f",
    "invert",
    "days",
    "from_string",
    "date_string",
];
const K_DAYS: usize = 8;
const K_FROM_STRING: usize = 9;
const K_DATE_STRING: usize = 10;

thread_local! {
    static KEYS: [ZStr; 11] = php_memlimit::outside_request(|| KEY_NAMES.map(ZStr::from));
}

/// Sets the interval of a `DateInterval` object. Its fields are not
/// mirrored into the property table here: like
/// `date_object_get_properties_interval()` in php-src, [`sync_interval_props`]
/// does that whenever something observes the table (`get_properties`).
pub(crate) fn set_interval(o: &Obj, iv: Option<Interval>) {
    let mut slot = Some(iv);
    if object::internal::<IntervalObj, _>(o, |s| s.iv = slot.take().flatten()).is_none() {
        object::set_internal(o, IntervalObj { iv: slot.flatten() });
    }
}

/// Mirrors the fields of the interval of `o` into its property table
/// (`date_object_get_properties_interval()`), so `foreach`,
/// `get_object_vars()` and the other table readers see them. Existing
/// entries are updated in place, missing ones appended.
pub(crate) fn sync_interval_props(o: &Obj) {
    let Some(iv) = interval_of(o) else {
        return;
    };
    KEYS.with(|keys| {
        if iv.from_string {
            // Only `from_string`/`date_string` describe such an interval;
            // drop mirrored numeric fields (PHP fills the table lazily).
            if let Some(t) = object::data(o).dynamic.borrow_mut().as_mut() {
                let t = t.make_mut();
                for k in &keys[..=K_DAYS] {
                    t.remove(&ArrayKey::Str(k.clone()));
                }
            }
            write_table_key(o, &keys[K_FROM_STRING], Value::Bool(true));
            let ds = iv.date_string.as_deref().unwrap_or_default();
            write_table_key(o, &keys[K_DATE_STRING], Value::Str(ZStr::from(ds)));
        } else {
            // `date_interval_object_to_hash()`, without the intermediate tree.
            let vals = numeric_values(&iv.rel);
            if let Err(vals) = write_numeric_table(o, keys, vals) {
                for (k, v) in keys.iter().zip(vals) {
                    write_table_key(o, k, v);
                }
            }
        }
    });
}

thread_local! {
    /// The ten numeric entries of an interval's table, all `null`: cloned
    /// and filled instead of inserting each key (and its declared-slot
    /// lookup) one by one.
    static NUMERIC_TEMPLATE: HashTable = {
        let mut t = HashTable::with_capacity_mixed(K_FROM_STRING + 1);
        for k in &KEY_NAMES[..=K_FROM_STRING] {
            t.insert_str_raw(ZStr::from(*k), Value::Null);
        }
        t
    };
}

/// The values of an interval's ten numeric entries, in the order of
/// their keys ([`KEY_NAMES`]): `date_interval_object_to_hash()`'s.
#[allow(clippy::cast_precision_loss)]
fn numeric_values(r: &php_date::RelTime) -> [Value; 10] {
    [
        Value::Int(r.y),
        Value::Int(r.m),
        Value::Int(r.d),
        Value::Int(r.h),
        Value::Int(r.i),
        Value::Int(r.s),
        Value::Float(r.us as f64 / 1_000_000.0),
        Value::Int(i64::from(r.invert)),
        if r.days == php_date::UNSET {
            Value::Bool(false)
        } else {
            Value::Int(r.days)
        },
        Value::Bool(false),
    ]
}

/// `date_interval_object_to_hash()`: the interval's entries, each given to
/// `put` under its interned key, in php-src's order (no intermediate tree,
/// no key allocated).
pub(crate) fn interval_entries(iv: &Interval, mut put: impl FnMut(&ZStr, Value)) {
    KEYS.with(|keys| {
        if iv.from_string {
            put(&keys[K_FROM_STRING], Value::Bool(true));
            let ds = iv.date_string.as_deref().unwrap_or_default();
            let ds = php_runtime::message::text(ds);
            put(&keys[K_DATE_STRING], Value::Str(ZStr::from(ds.as_ref())));
            return;
        }
        for (k, v) in keys.iter().zip(numeric_values(&iv.rel)) {
            put(k, v);
        }
    });
}

/// Fills the numeric entries of an object without declared properties: in
/// place when its table already holds exactly them in their own order
/// (a table that got one of them first, `$interval->days = 1` before
/// anything read it, has them in another), from the template when it has
/// no table yet. The values come back when the generic per-key path must
/// run.
fn write_numeric_table(o: &Obj, keys: &[ZStr; 11], vals: [Value; 10]) -> Result<(), [Value; 10]> {
    let d = object::data(o);
    if !d.class.props.is_empty() {
        return Err(vals);
    }
    let mut dynamic = d.dynamic.borrow_mut();
    match dynamic.as_mut() {
        Some(t)
            if t.len() == vals.len()
                && t.keys().zip(&keys[..=K_FROM_STRING]).all(
                    |(have, want)| matches!(have.kind(), php_runtime::KeyRef::Str(s) if s == want),
                ) =>
        {
            for (slot, v) in t.make_mut().values_mut().zip(vals) {
                slot.set(v);
            }
        }
        None => {
            let mut t = NUMERIC_TEMPLATE.with(HashTable::clone);
            for (slot, v) in t.values_mut().zip(vals) {
                slot.set(v);
            }
            *dynamic = Some(php_runtime::ZArray::from_table(t));
        }
        _ => return Err(vals),
    }
    Ok(())
}

/// `zend_hash_str_update()` on the object's property table: the declared
/// slot when there is one, the dynamic table otherwise.
fn write_table_key(o: &Obj, key: &ZStr, v: Value) {
    let d = object::data(o);
    if let Some(pi) = d.class.prop_map.get(key) {
        if pi.flags & flags::STATIC == 0 && !pi.is_virtual() {
            if let Some(s) = d.slots.borrow_mut().get_mut(pi.slot as usize) {
                *s = v;
                return;
            }
        }
    }
    d.dynamic
        .borrow_mut()
        .get_or_insert_with(|| {
            php_runtime::ZArray::from_table(HashTable::with_capacity(KEY_NAMES.len()))
        })
        .make_mut()
        .insert_str_raw(key.clone(), v);
}

/// The interval of `o` or the uninitialised error.
pub(crate) fn require_interval(vm: &mut Vm, o: &Obj) -> VmResult<Interval> {
    match interval_of(o) {
        Some(t) => Ok(t),
        None => Err(uninit_error(vm, object::class_of(o))),
    }
}

/// The period state (cloned).
pub(crate) fn period_of(o: &Obj) -> PeriodObj {
    object::internal::<PeriodObj, _>(o, |s| s.clone()).unwrap_or_default()
}

/// Runs `f` on the period state.
pub(crate) fn with_period<R>(o: &Obj, f: impl FnOnce(&mut PeriodObj) -> R) -> Option<R> {
    object::internal::<PeriodObj, _>(o, f)
}

/// Whether `o` is an instance of class `lc` (lower-case name).
pub(crate) fn instance_of(o: &Obj, lc: &[u8]) -> bool {
    object::class_of(o).instance_of_name(lc)
}

/// Whether `v` is an object instance of `lc`.
pub(crate) fn value_instance_of(v: &Value, lc: &[u8]) -> Option<Obj> {
    match v.kind() {
        Kind::Object(o) if instance_of(o, lc) => Some(o.clone()),
        _ => None,
    }
}

fn is_internal(c: &Class) -> bool {
    c.flags & cflags::INTERNAL != 0
}

/// `date_throw_uninitialized_error()`.
pub(crate) fn uninit_error(vm: &mut Vm, ce: &Rc<Class>) -> Throw {
    let name = object::display_name(&ce.name).to_string_lossy();
    if is_internal(ce) {
        return vm.throw(
            "DateObjectError",
            &format!("Object of type {name} has not been correctly initialized by calling parent::__construct() in its constructor"),
        );
    }
    let mut p = ce.clone();
    while !is_internal(&p) {
        match p.parent.clone() {
            Some(pp) => p = pp,
            None => break,
        }
    }
    if !is_internal(&p) {
        return vm.throw(
            "DateObjectError",
            &format!("Object of type {name} not been correctly initialized by calling parent::__construct() in its constructor"),
        );
    }
    vm.throw(
        "DateObjectError",
        &format!(
            "Object of type {name} (inheriting {}) has not been correctly initialized by calling parent::__construct() in its constructor",
            p.name
        ),
    )
}

/// The classes the hot paths instantiate, resolved once at registration.
const CACHED_CLASSES: [&str; 4] = [
    "DateTime",
    "DateTimeImmutable",
    "DateTimeZone",
    "DateInterval",
];

thread_local! {
    static CLASS_CACHE: RefCell<[Option<Rc<Class>>; 4]> = const { RefCell::new([None, None, None, None]) };
}

/// Resolves [`CACHED_CLASSES`] (the built-in classes live as long as the
/// class table, so the handles stay valid for the whole VM).
pub(crate) fn cache_classes(vm: &Vm) {
    let found = CACHED_CLASSES.map(|n| vm.find_class(n.as_bytes()));
    CLASS_CACHE.with(|c| *c.borrow_mut() = found);
}

/// Looks up a registered class by name.
pub(crate) fn class(vm: &Vm, name: &str) -> Rc<Class> {
    match CACHED_CLASSES.iter().position(|&n| n == name) {
        Some(i) => class_at(vm, i),
        None => vm
            .find_class(name.as_bytes())
            .unwrap_or_else(|| panic!("class {name} is registered at startup")),
    }
}

/// Index of `DateTimeZone` in [`CACHED_CLASSES`].
const TZ_CLASS: usize = 2;
/// Index of `DateInterval` in [`CACHED_CLASSES`].
const INTERVAL_CLASS: usize = 3;

/// The cached class at `i` in [`CACHED_CLASSES`].
fn class_at(vm: &Vm, i: usize) -> Rc<Class> {
    if let Some(c) = CLASS_CACHE.with(|c| c.borrow()[i].clone()) {
        return c;
    }
    let name = CACHED_CLASSES[i];
    vm.find_class(name.as_bytes())
        .unwrap_or_else(|| panic!("class {name} is registered at startup"))
}

/// `object_init_ex()` (runs the `create` hook, no constructor).
pub(crate) fn instantiate(vm: &mut Vm, cls: &Rc<Class>) -> VmResult<Obj> {
    if cls.flags & (cflags::ABSTRACT | cflags::INTERFACE) != 0 {
        let what = if cls.flags & cflags::INTERFACE != 0 {
            "interface"
        } else {
            "abstract class"
        };
        return Err(vm.throw("Error", &format!("Cannot instantiate {what} {}", cls.name)));
    }
    vm.new_object(cls)
}

/// Creates a date object of class `cls` holding `t`.
pub(crate) fn new_date(vm: &mut Vm, cls: &Rc<Class>, t: Time) -> VmResult<Obj> {
    let o = instantiate(vm, cls)?;
    set_time(&o, Some(t));
    Ok(o)
}

/// Creates a `DateTimeZone` holding `tz` in a single allocation
/// (`NativeBlock<TzObj>`, matching php-src's `zend_object_alloc(sizeof(php_timezone_obj), ce)`).
pub(crate) fn new_tz_direct(vm: &Vm, tz: TimezoneSpec) -> Obj {
    let cls = class_at(vm, TZ_CLASS);
    object::new_native_object(
        cls,
        TzObj {
            tz: Some(tz),
            name: None,
        },
        false,
    )
}

/// Creates a `DateTimeZone` holding `tz`.
pub(crate) fn new_tz(vm: &mut Vm, tz: TimezoneSpec) -> VmResult<Obj> {
    Ok(new_tz_direct(vm, tz))
}

/// [`new_interval`] without the VM's creation path: what its create hook
/// attaches (`IntervalObj`), holding `iv`, made in one step (the class
/// declares no properties).
pub(crate) fn new_interval_direct(vm: &Vm, iv: Interval) -> Obj {
    object::new_native_object(
        class_at(vm, INTERVAL_CLASS),
        IntervalObj { iv: Some(iv) },
        false,
    )
}

/// Creates a `DateInterval` holding `iv`.
pub(crate) fn new_interval(vm: &mut Vm, iv: Interval) -> VmResult<Obj> {
    let cls = class_at(vm, INTERVAL_CLASS);
    let o = instantiate(vm, &cls)?;
    set_interval(&o, Some(iv));
    Ok(o)
}

/// `date_object_clone_*`: a copy of `o` (properties and native state)
/// without calling `__clone`.
pub(crate) fn clone_raw(o: &Obj) -> Obj {
    let d = object::data(o);
    let slots = d.slots.borrow().clone();
    let n = object::new_object(d.class.clone(), slots);
    let nd = object::data(&n);
    *nd.dynamic.borrow_mut() = object::dup_dynamic(d.dynamic.borrow().as_ref());
    nd.copy_unset_flags(d);
    copy_state(o, &n);
    n
}

/// Copies the `T` state of `from` into `to`, in place when `to` already
/// holds one (the create hook made it). `false` if `from` has none.
fn copy_internal<T: Clone + 'static>(from: &Obj, to: &Obj) -> bool {
    if std::ptr::eq(object::data(from), object::data(to)) {
        return object::has_internal::<T>(from);
    }
    // `from` and `to` are distinct objects, so the nested borrows are disjoint.
    match object::internal::<T, _>(from, |s| {
        object::internal::<T, _>(to, |d| d.clone_from(s)).is_some()
    }) {
        Some(true) => true,
        Some(false) => {
            let Some(s) = object::internal::<T, _>(from, |s| s.clone()) else {
                return false;
            };
            object::set_internal(to, s);
            true
        }
        None => false,
    }
}

/// Copies whichever native state `from` has to `to`.
pub(crate) fn copy_state(from: &Obj, to: &Obj) {
    let _ = copy_internal::<DateObj>(from, to)
        || copy_internal::<TzObj>(from, to)
        || copy_internal::<IntervalObj>(from, to)
        || copy_internal::<PeriodObj>(from, to);
}

/// The mangled property-table key of a declared property.
fn mangle(pi: &php_vm::class::PropInfo) -> ZStr {
    match pi.visibility() {
        flags::PRIVATE => {
            let mut v = vec![0u8];
            v.extend_from_slice(pi.class.as_bytes());
            v.push(0);
            v.extend_from_slice(pi.name.as_bytes());
            ZStr::from(v)
        }
        flags::PROTECTED => {
            let mut v = b"\0*\0".to_vec();
            v.extend_from_slice(pi.name.as_bytes());
            ZStr::from(v)
        }
        _ => pi.name.clone(),
    }
}

/// `zend_std_get_properties()` as an array: initialised declared
/// properties (mangled names) followed by dynamic ones.
pub(crate) fn std_props(o: &Obj) -> ZArray {
    let d = object::data(o);
    let mut a = ZArray::new();
    {
        let t = a.make_mut();
        let slots = d.slots.borrow();
        for pi in &d.class.props {
            if pi.is_virtual() || pi.flags & flags::STATIC != 0 {
                continue;
            }
            if let Some(v) = slots.get(pi.slot as usize).and_then(Value::as_opt) {
                t.insert(ArrayKey::Str(mangle(pi)), v.deref());
            }
        }
        if let Some(dynp) = d.dynamic.borrow().as_deref() {
            for (k, v) in dynp {
                t.insert(k.clone(), v.deref());
            }
        }
    }
    a
}

/// `update_property()` used by `__unserialize()` to restore custom
/// properties: each written as `zend_update_property()` writes it, from the
/// scope of a class — a private property's own class (`zend_lookup_class`
/// of the mangled name's; an unknown class's property is left out), the
/// object's class for a protected and a public one. So a readonly property
/// is initialised and a typed one checked as in the class's own code.
pub(crate) fn restore_property(vm: &mut Vm, o: &Obj, key: &ZStr, v: &Value) -> VmResult<()> {
    let b = key.as_bytes();
    let cls = object::class_of(o).clone();
    if b.first() == Some(&0) {
        let rest = &b[1..];
        let Some(p) = rest.iter().position(|&c| c == 0) else {
            return Ok(());
        };
        let cls_name = &rest[..p];
        let prop = &rest[p + 1..];
        let scope = if cls_name == b"*" {
            cls
        } else {
            match vm.find_class(cls_name) {
                Some(c) => c,
                None => return Ok(()),
            }
        };
        return vm.set_property_scoped(o, &php_runtime::message::text(prop), v.clone(), &scope);
    }
    vm.set_property_scoped(o, &key.to_string_lossy(), v.clone(), &cls)
}
