// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! `MessageFormatter` and the `msgfmt_*()` functions.

use php_intl::calendar::{IntlCalendar, PhpDateTime};
use php_intl::msgformat::{
    self as lib, ArgSlot, MessageFormatter, MsgArg, MsgKey, MsgParsed, MsgValue,
};
use php_runtime::{ArrayKey, Obj, Value, ZArray, ZStr};
#[allow(unused_imports)]
use php_runtime::{KeyOwned, KeyRef, Kind, KindMut};
use php_vm::ext::{Args, NativeFn, VmResult};
use php_vm::Vm;

use crate::core::{self, s};
use crate::dt;
use crate::locale::text;

/// `msgfmt_ctor`: the global error is reset before the arguments are
/// parsed (they are `@unchecked`, see `registry::sig_override`).
fn ctor(vm: &mut Vm, a: &Args, o: &Obj) -> VmResult<bool> {
    core::reset_global();
    let loc = text(&core::zpp_string(vm, a, 0)?);
    let pat = core::zpp_string(vm, a, 1)?;
    match MessageFormatter::new(&loc, pat.as_bytes()) {
        Ok(f) => {
            core::set_data(o, f);
            Ok(true)
        }
        Err(e) => {
            core::fail(vm, a, Some(o), e, 0)?;
            Ok(false)
        }
    }
}

fn construct(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let o = a.this_obj();
    core::in_ctor(|| ctor(vm, a, &o))?;
    Ok(Value::Null)
}

fn create(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let o = core::instantiate(vm, "MessageFormatter")?;
    if ctor(vm, a, &o)? {
        Ok(Value::Object(o))
    } else {
        Ok(Value::Null)
    }
}

fn fetch(vm: &mut Vm, a: &Args) -> VmResult<(Obj, usize)> {
    let (o, off) = core::target(a);
    core::reset_both(&o);
    if !core::is_constructed::<MessageFormatter>(&o) {
        return Err(core::unconstructed(vm, "MessageFormatter"));
    }
    Ok((o, off))
}

/// An owned `$values` element.
enum Owned {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(ZStr),
    DateTime(PhpDateTime),
    Calendar(IntlCalendar),
    Object(String, Option<ZStr>),
    Array(bool),
    Other,
}

/// The value of an argument; objects are read as its type needs.
fn owned(vm: &mut Vm, v: &Value, slot: &ArgSlot) -> VmResult<Owned> {
    Ok(match v.deref().into_owned() {
        php_runtime::Owned::Undef | php_runtime::Owned::Null => Owned::Null,
        php_runtime::Owned::Bool(b) => Owned::Bool(b),
        php_runtime::Owned::Int(i) => Owned::Int(i),
        php_runtime::Owned::Float(f) => Owned::Float(f),
        php_runtime::Owned::Str(z) => Owned::Str(z),
        php_runtime::Owned::Array(arr) => Owned::Array(!arr.is_empty()),
        php_runtime::Owned::Object(o) => {
            if slot.wants_date() && dt::instance_of(&o, "DateTimeInterface") {
                match dt::php_datetime(vm, &o)? {
                    Ok(d) => Owned::DateTime(d),
                    Err(_) => {
                        Owned::Object(php_vm::object::class_of(&o).name.to_string_lossy(), None)
                    }
                }
            } else if slot.wants_date() && dt::instance_of(&o, "IntlCalendar") {
                match crate::calendar::require(&o) {
                    Some(c) => Owned::Calendar(c),
                    None => Owned::Object("IntlCalendar".into(), None),
                }
            } else {
                let class = php_vm::object::class_of(&o).name.to_string_lossy();
                let as_string = if slot.wants_string() && crate::collator::has_to_string(&o) {
                    Some(vm.value_to_string(&Value::Object(o))?)
                } else {
                    None
                };
                Owned::Object(class, as_string)
            }
        }
        _ => Owned::Other,
    })
}

fn view(o: &Owned) -> MsgValue<'_> {
    match o {
        Owned::Null => MsgValue::Null,
        Owned::Bool(b) => MsgValue::Bool(*b),
        Owned::Int(i) => MsgValue::Int(*i),
        Owned::Float(f) => MsgValue::Float(*f),
        Owned::Str(z) => MsgValue::Str(z.as_bytes()),
        Owned::DateTime(d) => MsgValue::DateTime(d),
        Owned::Calendar(c) => MsgValue::Calendar(c),
        Owned::Object(class, z) => MsgValue::Object {
            class,
            as_string: z.as_ref().map(ZStr::as_bytes),
        },
        Owned::Array(n) => MsgValue::Array { non_empty: *n },
        Owned::Other => MsgValue::Other,
    }
}

/// Converts `$values` one by one (`umsg_format_helper()`): a `__toString()`
/// may throw or give the formatter another pattern.
fn convert_args(
    vm: &mut Vm,
    arr: &ZArray,
    mut slot: impl FnMut(MsgKey<'_>) -> php_intl::Result<ArgSlot>,
) -> VmResult<php_intl::Result<Vec<MsgArg>>> {
    let mut out = Vec::with_capacity(arr.len());
    for (k, v) in arr {
        let slot = match slot(match k.kind() {
            KeyRef::Int(i) => MsgKey::Index(*i),
            KeyRef::Str(z) => MsgKey::Name(z.as_bytes()),
        }) {
            Ok(slot) => slot,
            Err(e) => return Ok(Err(e)),
        };
        let value = owned(vm, v, &slot)?;
        match slot.convert(view(&value)) {
            Ok(arg) => out.push(arg),
            Err(e) => return Ok(Err(e)),
        }
    }
    Ok(Ok(out))
}

fn parsed_array(v: Vec<MsgParsed>) -> Value {
    Value::Array(ZArray::from_values(v.into_iter().map(|p| match p {
        MsgParsed::Int(i) => Value::Int(i),
        MsgParsed::Float(f) => Value::Float(f),
        MsgParsed::Str(t) => s(t),
    })))
}

fn format(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let (o, off) = fetch(vm, a)?;
    let tz = dt::default_tz_name(vm)?;
    let unset = || php_intl::Error::Thrown("Found unconstructed MessageFormatter".into());
    let mut r = core::with::<MessageFormatter, _>(&o, MessageFormatter::check_types);
    let mut args = Vec::new();
    if let Some(Ok(())) = r {
        match convert_args(vm, &a.array(off), |key| {
            core::with::<MessageFormatter, _>(&o, |f| f.slot(key)).unwrap_or_else(|| Err(unset()))
        })? {
            Ok(converted) => args = converted,
            Err(e) => r = Some(Err(e)),
        }
    }
    let r = match r {
        Some(Ok(())) => core::with::<MessageFormatter, _>(&o, |f| f.format_args(args, &tz)),
        Some(Err(e)) => Some(Err(e)),
        None => None,
    };
    match r {
        Some(Ok(v)) => Ok(s(v)),
        Some(Err(e)) => core::fail_with(vm, a, Some(&o), e, off, Value::Bool(false)),
        None => Ok(Value::Bool(false)),
    }
}

fn format_message(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    core::reset_global();
    let tz = dt::default_tz_name(vm)?;
    let mut f = match lib::message_formatter(&text(&a.str(0)), a.str(1).as_bytes()) {
        Ok(f) => f,
        Err(e) => return core::fail_with(vm, a, None, e, 0, Value::Bool(false)),
    };
    let args = match f.check_types() {
        Ok(()) => convert_args(vm, &a.array(2), |key| f.slot(key))?,
        Err(e) => Err(e),
    };
    let r = args
        .and_then(|args| f.format_args(args, &tz))
        .map_err(|e| php_intl::timezone::rescope(e, php_intl::Scope::Global));
    match r {
        Ok(v) => Ok(s(v)),
        Err(e) => core::fail_with(vm, a, None, e, 0, Value::Bool(false)),
    }
}

fn parse(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let (o, off) = fetch(vm, a)?;
    let src = a.str(off);
    let tz = dt::default_tz_name(vm)?;
    match core::with::<MessageFormatter, _>(&o, |f| f.parse(src.as_bytes(), &tz)) {
        Some(Ok(v)) => Ok(parsed_array(v)),
        Some(Err(e)) => core::fail_with(vm, a, Some(&o), e, off, Value::Bool(false)),
        None => Ok(Value::Bool(false)),
    }
}

fn parse_message(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    core::reset_global();
    let tz = dt::default_tz_name(vm)?;
    let (locale, pattern, message) = (text(&a.str(0)), a.str(1), a.str(2));
    match lib::parse_message(&locale, pattern.as_bytes(), message.as_bytes(), &tz) {
        Ok(v) => Ok(parsed_array(v)),
        Err(e) => core::fail_with(vm, a, None, e, 0, Value::Bool(false)),
    }
}

fn set_pattern(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let (o, off) = fetch(vm, a)?;
    let p = a.str(off);
    match core::with::<MessageFormatter, _>(&o, |f| f.set_pattern(p.as_bytes())) {
        Some(Ok(())) => Ok(Value::Bool(true)),
        Some(Err(e)) => core::fail_with(vm, a, Some(&o), e, off, Value::Bool(false)),
        None => Ok(Value::Bool(false)),
    }
}

fn get_pattern(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let (o, _) = fetch(vm, a)?;
    Ok(
        core::with::<MessageFormatter, _>(&o, |f| Value::Str(ZStr::from(f.pattern())))
            .unwrap_or(Value::Bool(false)),
    )
}

fn get_locale(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let (o, _) = fetch(vm, a)?;
    Ok(core::with::<MessageFormatter, _>(&o, |f| s(f.locale())).unwrap_or(Value::Bool(false)))
}

/// `clone_obj`.
pub(crate) fn clone(vm: &mut Vm, old: &Obj, new: &Obj) -> VmResult<()> {
    core::create(vm, new)?;
    match core::with::<MessageFormatter, _>(old, |f| f.try_clone()) {
        Some(Ok(f)) => core::set_data(new, f),
        Some(Err(_)) => return Err(vm.throw("Error", "Failed to clone MessageFormatter")),
        None => return Err(vm.throw("Error", "Cannot clone uninitialized MessageFormatter")),
    }
    Ok(())
}

/// Handlers by stub key.
pub(crate) fn handlers() -> Vec<(&'static str, NativeFn)> {
    vec![
        ("MessageFormatter::__construct", construct),
        ("MessageFormatter::create", create),
        ("MessageFormatter::format", format),
        ("MessageFormatter::formatMessage", format_message),
        ("MessageFormatter::parse", parse),
        ("MessageFormatter::parseMessage", parse_message),
        ("MessageFormatter::setPattern", set_pattern),
        ("MessageFormatter::getPattern", get_pattern),
        ("MessageFormatter::getLocale", get_locale),
        ("MessageFormatter::getErrorCode", core::get_error_code),
        ("MessageFormatter::getErrorMessage", core::get_error_message),
    ]
}
