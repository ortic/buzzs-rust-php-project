// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! `DateTimeZone` and the `timezone_*()` functions over it.

use php_date::api;
use php_date::parse::{parse_timezone_spec, TimezoneSpec};
use php_date::tz::{self, TzInfo};
use php_runtime::{HashTable, Obj, PropertyPurpose, Value, ZArray, ZStr};
use php_runtime::{Kind, Owned};
use php_vm::ext::{acc, Args, ClassBuilder, ClassHooks, ModuleBuilder, VmResult};
use php_vm::object;
use php_vm::Vm;
use std::cell::RefCell;
use std::sync::Arc;

use crate::common::{get_str, set_str, E_WARNING};
use crate::datetime::{
    add_common_properties, clone_hook, invalid_serialization, null_byte_check, obj_arg,
    restore_custom, wakeup_deprecation,
};
use crate::functions::{timezone_abbreviations_list, timezone_identifiers_list};
use crate::objects::with_time;
use crate::objects::{
    class, instantiate, new_tz, require_tz, set_tz, std_props, tz_name, tz_of, uninit_error, TzObj,
};

/// `timezone_initialize()`.
fn initialize(s: &[u8]) -> Result<TimezoneSpec, String> {
    parse_timezone_spec(&String::from_utf8_lossy(s))
}

/// The `timezone_type` / `timezone` pair of a zone.
fn add_tz_props(props: &mut ZArray, z: &TimezoneSpec) {
    set_str(props, "timezone_type", Value::Int(z.zone_type()));
    set_str(props, "timezone", Value::Str(ZStr::from(z.name())));
}

fn this_or_arg(a: &Args) -> (Obj, usize) {
    match &a.this {
        Some(o) => (o.clone(), 0),
        None => (obj_arg(a, 0).unwrap_or_else(|| a.this_obj()), 1),
    }
}

fn timezone_open(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let s = a.str(0);
    null_byte_check(vm, a, 1, &s)?;
    match initialize(s.as_bytes()) {
        Ok(z) => Ok(Value::Object(new_tz(vm, z)?)),
        Err(m) => {
            vm.php_warning(&m)?;
            Ok(Value::Bool(false))
        }
    }
}

fn construct(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let s = a.str(0);
    null_byte_check(vm, a, 1, &s)?;
    match initialize(s.as_bytes()) {
        Ok(z) => {
            set_tz(&a.this_obj(), Some(z));
            Ok(Value::Null)
        }
        Err(m) => Err(vm.throw(
            "DateInvalidTimeZoneException",
            &format!("DateTimeZone::__construct(): {m}"),
        )),
    }
}

/// `php_date_timezone_initialize_from_hash()`.
fn from_hash(h: &ZArray) -> Option<TimezoneSpec> {
    let Some(Owned::Int(tt)) = get_str(h, "timezone_type")
        .map(Value::deref)
        .map(Value::into_owned)
    else {
        return None;
    };
    let Some(Owned::Str(name)) = get_str(h, "timezone")
        .map(Value::deref)
        .map(Value::into_owned)
    else {
        return None;
    };
    api::timezone_from_hash(tt, name.as_bytes())
}

fn set_state(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let h = a.array(0);
    let cls = class(vm, "DateTimeZone");
    let o = instantiate(vm, &cls)?;
    let Some(z) = from_hash(&h) else {
        return Err(invalid_serialization(vm, "DateTimeZone"));
    };
    set_tz(&o, Some(z));
    Ok(Value::Object(o))
}

fn wakeup(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    wakeup_deprecation(vm, "DateTimeZone")?;
    let o = a.this_obj();
    let Some(z) = from_hash(&std_props(&o)) else {
        return Err(invalid_serialization(vm, "DateTimeZone"));
    };
    set_tz(&o, Some(z));
    Ok(Value::Null)
}

fn serialize(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let o = a.this_obj();
    let z = require_tz(vm, &o)?;
    let mut out = ZArray::new();
    add_tz_props(&mut out, &z);
    add_common_properties(&mut out, &o);
    Ok(Value::Array(out))
}

fn unserialize(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let o = a.this_obj();
    let h = a.array(0);
    let Some(z) = from_hash(&h) else {
        return Err(invalid_serialization(vm, "DateTimeZone"));
    };
    set_tz(&o, Some(z));
    restore_custom(vm, &o, &h, &["timezone_type", "timezone"])?;
    Ok(Value::Null)
}

fn get_name(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let name = if let Some(o) = a.this.as_ref() {
        tz_name(vm, o)?
    } else if let Some(Kind::Object(o)) = a.values.first().map(Value::kind) {
        tz_name(vm, o)?
    } else {
        let (o, _) = this_or_arg(a);
        tz_name(vm, &o)?
    };
    Ok(Value::Str(name))
}

fn get_offset(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let (o, n) = this_or_arg(a);
    let Some(d) = obj_arg(a, n) else {
        return Ok(Value::Null);
    };
    let z = require_tz(vm, &o)?;
    // Borrowed: `Time` is a big struct and the lookup reads one field.
    let off = with_time(vm, &d, |t| z.offset_at(t))?;
    Ok(Value::Int(off))
}

fn get_transitions(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let (o, n) = this_or_arg(a);
    let begin = if a.has(n) { a.int(n) } else { i64::MIN };
    let end = if a.has(n + 1) {
        a.int(n + 1)
    } else {
        i64::from(i32::MAX)
    };
    // The zone borrowed in place: only a named zone has transitions.
    let r = object::internal::<TzObj, _>(&o, |s| {
        s.tz.as_ref().map(|z| match z {
            TimezoneSpec::Id(tz) => Some(transitions_array(tz, begin, end)),
            _ => None,
        })
    })
    .flatten();
    match r {
        Some(Some(arr)) => Ok(Value::Array(arr)),
        Some(None) => Ok(Value::Bool(false)),
        None => Err(uninit_error(vm, object::class_of(&o))),
    }
}

thread_local! {
    /// An entry of `getTransitions()` with its keys and `null` values,
    /// cloned and filled per transition.
    static TRANSITION_TEMPLATE: HashTable = {
        let mut t = HashTable::with_capacity_mixed(5);
        for k in ["ts", "time", "offset", "isdst", "abbr"] {
            t.insert_str_raw(ZStr::from(k), Value::Null);
        }
        t
    };
}

/// `DateTimeZone::getTransitions()` for a named zone, built straight into
/// PHP arrays (abbreviation strings are shared between entries).
fn transitions_array(tz: &TzInfo, begin: i64, end: i64) -> ZArray {
    let mut list = HashTable::new();
    let mut abbrs: Vec<ZStr> = Vec::new();
    TRANSITION_TEMPLATE.with(|template| {
        tz.transitions_with(begin, end, |tr| {
            let abbr = if let Some(s) = abbrs.iter().find(|s| s.as_bytes() == tr.abbr.as_bytes()) {
                s.clone()
            } else {
                let s = ZStr::from(tr.abbr);
                abbrs.push(s.clone());
                s
            };
            let vals = [
                Value::Int(tr.ts),
                Value::Str(ZStr::from(tr.time)),
                Value::Int(i64::from(tr.offset)),
                Value::Bool(tr.isdst),
                Value::Str(abbr),
            ];
            let mut el = template.clone();
            for (slot, v) in el.values_mut().zip(vals) {
                slot.set(v);
            }
            // Sequential keys: the next index is never taken.
            let _ = list.push(Value::Array(ZArray::from_table(el)));
            // `ZEND_HAS_OOM()`: the VM raises it when the call returns.
            !php_memlimit::is_pending()
        });
    });
    ZArray::from_table(list)
}

thread_local! {
    /// The `getLocation()` array of the last zone asked, with the zone it
    /// belongs to (the location of a loaded zone never changes).
    static LOCATION: RefCell<Option<(Arc<TzInfo>, ZArray)>> = const { RefCell::new(None) };
    static LOCATION_KEYS: [ZStr; 4] = ["country_code", "latitude", "longitude", "comments"].map(ZStr::from);
}

/// Forgets the cached location array (`RSHUTDOWN`).
pub(crate) fn reset_cache() {
    LOCATION.with(|c| *c.borrow_mut() = None);
}

fn location_array(tz: &Arc<TzInfo>) -> ZArray {
    if let Some(a) = LOCATION.with(|c| {
        c.borrow()
            .as_ref()
            .filter(|(t, _)| Arc::ptr_eq(t, tz))
            .map(|(_, a)| a.clone())
    }) {
        return a;
    }
    let loc = &tz.location;
    let mut arr = ZArray::with_capacity(4);
    LOCATION_KEYS.with(|k| {
        let t = arr.make_mut();
        t.insert_str_raw(
            k[0].clone(),
            Value::Str(ZStr::from(loc.country_code.as_str())),
        );
        t.insert_str_raw(k[1].clone(), Value::Float(loc.latitude));
        t.insert_str_raw(k[2].clone(), Value::Float(loc.longitude));
        t.insert_str_raw(k[3].clone(), Value::Str(ZStr::from(loc.comments.as_str())));
    });
    LOCATION.with(|c| *c.borrow_mut() = Some((Arc::clone(tz), arr.clone())));
    arr
}

fn get_location(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let (o, _) = this_or_arg(a);
    let z = require_tz(vm, &o)?;
    Ok(match &z {
        TimezoneSpec::Id(tz) => Value::Array(location_array(tz)),
        _ => Value::Bool(false),
    })
}

fn create_hook(_vm: &mut Vm, o: &Obj) -> VmResult<()> {
    object::set_internal(o, TzObj::default());
    Ok(())
}

/// `date_object_get_properties_for_timezone()` / `get_debug_info`.
fn properties_for(_vm: &mut Vm, o: &Obj, purpose: PropertyPurpose) -> VmResult<Option<ZArray>> {
    // php-src: only DatePeriod answers ZEND_PROP_PURPOSE_GET_OBJECT_VARS;
    // everything else falls back to `get_properties`.
    if purpose == PropertyPurpose::GetObjectVars {
        return Ok(None);
    }
    if purpose == PropertyPurpose::Debug && object::class_of(o).magic.debug_info.is_some() {
        return Ok(None);
    }
    let mut props = std_props(o);
    if let Some(z) = tz_of(o) {
        add_tz_props(&mut props, &z);
    }
    Ok(Some(props))
}

/// `date_object_compare_timezone()`.
fn compare(vm: &mut Vm, a: &Value, b: &Value) -> VmResult<Option<i32>> {
    let (Kind::Object(x), Kind::Object(y)) = (a.kind(), b.kind()) else {
        return Ok(None);
    };
    if !object::has_internal::<TzObj>(x) || !object::has_internal::<TzObj>(y) {
        return Ok(None);
    }
    let (Some(z1), Some(z2)) = (tz_of(x), tz_of(y)) else {
        return Err(vm.throw("DateObjectError", api::messages::UNINITIALIZED_ZONE_COMPARE));
    };
    match z1.equals(&z2) {
        Some(eq) => Ok(Some(i32::from(!eq))),
        None => Err(vm.throw("DateException", api::messages::CANNOT_COMPARE_ZONE_KINDS)),
    }
}

/// Emits the interval comparison warning (used by `DateInterval`).
pub(crate) fn warn(vm: &mut Vm, msg: &str) -> VmResult<()> {
    vm.raise(E_WARNING, msg)
}

/// Registers `DateTimeZone` and its functions.
pub(crate) fn register(m: &mut ModuleBuilder<'_>) {
    let vm = m.vm();
    let p = acc::PUBLIC;
    let ps = acc::PUBLIC | acc::STATIC;
    let g = |n: i64| Value::Int(n);
    ClassBuilder::new("DateTimeZone")
        .constant("AFRICA", g(tz::group::AFRICA))
        .constant("AMERICA", g(tz::group::AMERICA))
        .constant("ANTARCTICA", g(tz::group::ANTARCTICA))
        .constant("ARCTIC", g(tz::group::ARCTIC))
        .constant("ASIA", g(tz::group::ASIA))
        .constant("ATLANTIC", g(tz::group::ATLANTIC))
        .constant("AUSTRALIA", g(tz::group::AUSTRALIA))
        .constant("EUROPE", g(tz::group::EUROPE))
        .constant("INDIAN", g(tz::group::INDIAN))
        .constant("PACIFIC", g(tz::group::PACIFIC))
        .constant("UTC", g(tz::group::UTC))
        .constant("ALL", g(tz::group::ALL))
        .constant("ALL_WITH_BC", g(tz::group::ALL_WITH_BC))
        .constant("PER_COUNTRY", g(tz::group::PER_COUNTRY))
        .method("__construct(string $timezone)", p, construct)
        .method("getName(): string", p, get_name)
        .method("getOffset(DateTimeInterface $datetime): int", p, get_offset)
        .method(
            "getTransitions(int $timestampBegin = PHP_INT_MIN, int $timestampEnd = 2147483647): array|false",
            p,
            get_transitions,
        )
        .method("getLocation(): array|false", p, get_location)
        .method("listAbbreviations(): array", ps, timezone_abbreviations_list)
        .method(
            "listIdentifiers(int $timezoneGroup = DateTimeZone::ALL, ?string $countryCode = null): array",
            ps,
            timezone_identifiers_list,
        )
        .method("__serialize(): array", p, serialize)
        .method("__unserialize(array $data): void", p, unserialize)
        .method("__wakeup(): void", p, wakeup)
        .method("__set_state(array $array): static", ps, set_state)
        .hooks(ClassHooks {
            create: Some(create_hook),
            clone: Some(clone_hook),
            properties_for: Some(properties_for),
            compare: Some(compare),
            ..ClassHooks::default()
        })
        .register(vm);

    m.function_static("timezone_open(string $timezone): DateTimeZone|false", timezone_open)
        .function_static("timezone_name_get(DateTimeZone $object): string", get_name)
        .function_static(
            "timezone_offset_get(DateTimeZone $object, DateTimeInterface $datetime): int",
            get_offset,
        )
        .function_static(
            "timezone_transitions_get(DateTimeZone $object, int $timestampBegin = PHP_INT_MIN, int $timestampEnd = 2147483647): array|false",
            get_transitions,
        )
        .function_static("timezone_location_get(DateTimeZone $object): array|false", get_location);
}
