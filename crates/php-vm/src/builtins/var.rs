// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! `ext/standard/var.c`, `type.c`: dumping, type inspection and conversion.

use super::dump::{self, Out};
use super::reg;
use super::util::{b, i, s, sv};
use crate::func::Args;
use crate::object;
use crate::vm::{Vm, VmResult};
use php_runtime::{ArrayKey, Value, ZArray, ZStr};
use php_runtime::{Kind, Owned};

fn var_dump(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let _scope = dump::begin_dump();
    for i in 0..a.values.len() {
        let v = a.values[i].deref();
        let mut out = Out::stream();
        let r = dump::var_dump(vm, &mut out, &v, 1, None);
        out.flush(vm);
        if r.is_err() {
            dump::clear_deferred_throw();
        }
        r?;
    }
    raise_after_dump(vm)?;
    Ok(Value::Null)
}

fn debug_zval_dump(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let _scope = dump::begin_dump();
    for i in 0..a.values.len() {
        let v = a.values[i].clone();
        let mut out = Out::stream();
        // Our clone is not counted by PHP; add 1 more only when the protocol
        // materialized an owned `ArgValues` copy alongside the call's slot.
        let extra = 1 + usize::from(!a.values.is_borrowed());
        let r = dump::debug_zval_dump(vm, &mut out, &v, extra);
        out.flush(vm);
        if r.is_err() {
            dump::clear_deferred_throw();
        }
        r?;
    }
    raise_after_dump(vm)?;
    Ok(Value::Null)
}

fn print_r(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let _scope = dump::begin_dump();
    let v = a.at(0);
    if b(a, 1) {
        // Output produced by `__debugInfo()` is not captured.
        let mut out = Out::collect();
        let r = dump::print_r(vm, &mut out, &v, 0);
        if r.is_err() {
            dump::clear_deferred_throw();
        }
        r?;
        let s = out.finish(vm);
        raise_after_dump(vm)?;
        return Ok(sv(s));
    }
    // `zend_print_zval_r` prints into a string first: what `__debugInfo()`
    // writes comes before all of it.
    let mut out = Out::collect();
    let r = dump::print_r(vm, &mut out, &v, 0);
    let bytes = out.finish(vm);
    if !bytes.is_empty() {
        vm.echo(&bytes);
    }
    if r.is_err() {
        dump::clear_deferred_throw();
    }
    r?;
    raise_after_dump(vm)?;
    Ok(Value::Bool(true))
}

fn var_export(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let v = a.at(0);
    if b(a, 1) {
        let mut out = Out::collect();
        dump::var_export(vm, &mut out, &v, 1)?;
        return Ok(sv(out.finish(vm)));
    }
    // `php_var_export_ex` builds the whole export in a buffer: warnings
    // (circular references) and output of user code run meanwhile come
    // first. On a failure (an exception from a property hook or a lazy
    // initializer) nothing is written (GH-24743).
    let mut out = Out::collect();
    let r = dump::var_export(vm, &mut out, &v, 1);
    let bytes = out.finish(vm);
    r?;
    if !bytes.is_empty() {
        vm.echo(&bytes);
    }
    Ok(Value::Null)
}

fn gettype(_vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    Ok(sv(a.at(0).legacy_type_name()))
}

fn get_debug_type(_vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let v = a.at(0);
    Ok(sv(match v.kind() {
        Kind::Undef | Kind::Null => "null".to_string(),
        Kind::Bool(_) => "bool".into(),
        Kind::Int(_) => "int".into(),
        Kind::Float(_) => "float".into(),
        Kind::Str(_) => "string".into(),
        Kind::Array(_) => "array".into(),
        Kind::Resource(r) => {
            if r.is_closed() {
                "resource (closed)".into()
            } else {
                format!(
                    "resource ({})",
                    r.type_name().map(str::to_string).unwrap_or_default()
                )
            }
        }
        Kind::Object(o) => {
            let c = object::class_of(o);
            if c.flags & crate::class::cflags::ANON != 0 {
                let parent = c
                    .parent
                    .as_ref()
                    .map(|p| p.name.to_string_lossy())
                    .or_else(|| c.interfaces.first().map(|i| i.name.to_string_lossy()));
                format!("{}@anonymous", parent.unwrap_or_else(|| "class".into()))
            } else {
                c.name.to_string_lossy()
            }
        }
        Kind::Reference(_) => String::new(),
    }))
}

fn settype(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let Some(r) = a.reference(0) else {
        return Ok(Value::Bool(false));
    };
    let t = s(a, 1).to_ascii_lowercase();
    let v = r.get();
    let nv = match t.as_bytes() {
        b"int" | b"integer" => Value::Int(vm.to_long(&v)?),
        b"float" | b"double" => Value::Float(vm.to_double(&v)?),
        // `convert_to_string()` leaves "" behind when it throws.
        b"string" => match vm.to_zstr(&v) {
            Ok(s) => Value::Str(s),
            Err(e) => {
                r.set(Value::Str(ZStr::empty()));
                return Err(e);
            }
        },
        b"bool" | b"boolean" => Value::Bool(vm.to_bool(&v)?),
        b"array" => match v.kind() {
            Kind::Array(_) => v,
            Kind::Undef | Kind::Null => Value::Array(ZArray::new()),
            Kind::Object(o) => Value::Array(vm.object_to_array(o)?),
            Kind::Float(f) if f.is_nan() => {
                vm.warning("unexpected NAN value was coerced to array")?;
                Value::Array(ZArray::from_values([r.get()]))
            }
            _ => {
                let other = v;
                Value::Array(ZArray::from_values([other]))
            }
        },
        b"null" => {
            if matches!(v.kind(), Kind::Float(f) if f.is_nan()) {
                vm.warning("unexpected NAN value was coerced to null")?;
            }
            Value::Null
        }
        b"object" => match v.kind() {
            Kind::Object(_) => v,
            Kind::Array(arr) => vm.array_to_object(arr)?,
            Kind::Undef | Kind::Null => vm.create_std_object_vm()?,
            _ => {
                let other = v;
                let other = if matches!(other.kind(), Kind::Float(f) if f.is_nan()) {
                    vm.warning("unexpected NAN value was coerced to object")?;
                    r.get()
                } else {
                    other
                };
                let o = vm.create_std_object_vm()?;
                if let Some(obj) = o.as_object() {
                    vm.write_dynamic_prop(obj, ZStr::from("scalar"), other);
                }
                o
            }
        },
        b"resource" => {
            return Err(vm.make_throw("ValueError", "Cannot convert to resource type"));
        }
        _ => return Err(super::util::value_error(vm, a, 2, "must be a valid type")),
    };
    vm.assign_ref(&r, nv)?;
    Ok(Value::Bool(true))
}

fn intval(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let v = a.at(0);
    let base = if a.has(1) { i(a, 1) } else { 10 };
    if base != 10 {
        if let Some(s) = v.as_str() {
            // `ZEND_STRTOL(str, NULL, (int)base)`: the base is cut to a C
            // `int`, and one `strtol()` refuses (neither 0 nor 2..=36)
            // gives 0.
            #[allow(clippy::cast_possible_truncation)] // php-src's `(int)base`
            let radix = base as i32;
            if radix != 0 && !(2..=36).contains(&radix) {
                return Ok(Value::Int(0));
            }
            let t = s.to_string_lossy();
            let t = t.trim_start();
            let (neg, t) = match t.strip_prefix('-') {
                Some(r) => (true, r),
                None => (false, t.strip_prefix('+').unwrap_or(t)),
            };
            let (base, t) = if base == 16 {
                (
                    16,
                    t.strip_prefix("0x")
                        .or_else(|| t.strip_prefix("0X"))
                        .unwrap_or(t),
                )
            } else if base == 2 {
                (
                    2,
                    t.strip_prefix("0b")
                        .or_else(|| t.strip_prefix("0B"))
                        .unwrap_or(t),
                )
            } else if base == 0 {
                if let Some(r) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
                    (16, r)
                } else if let Some(r) = t.strip_prefix("0b").or_else(|| t.strip_prefix("0B")) {
                    (2, r)
                } else if t.starts_with('0') && t.len() > 1 {
                    (8, &t[1..])
                } else {
                    (10, t)
                }
            } else if radix == 0 || radix == 16 {
                // What the cut to an `int` made 0 or 16 (a multiple of
                // 2^32, or 16 more): `strtol()`'s own prefix rules.
                match t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
                    Some(r) => (16, r),
                    None if radix == 16 => (16, t),
                    None if t.starts_with('0') && t.len() > 1 => (8, &t[1..]),
                    None => (10, t),
                }
            } else {
                (i64::from(radix), t)
            };
            let digits: String = t
                .chars()
                .take_while(|c| c.is_digit(u32::try_from(base).unwrap_or(10)))
                .collect();
            let n = i128::from_str_radix(&digits, u32::try_from(base).unwrap_or(10)).unwrap_or(0);
            let n = if neg { -n } else { n };
            let n = n.clamp(i128::from(i64::MIN), i128::from(i64::MAX));
            return Ok(Value::Int(i64::try_from(n).unwrap_or(0)));
        }
    }
    Ok(Value::Int(vm.to_long(&v)?))
}

fn floatval(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let v = a.at(0);
    Ok(Value::Float(vm.to_double(&v)?))
}

fn strval(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let v = a.at(0);
    Ok(Value::Str(vm.to_zstr(&v)?))
}

fn boolval(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let v = a.at(0);
    Ok(Value::Bool(vm.to_bool(&v)?))
}

macro_rules! is_fn {
    ($name:ident, $pat:pat) => {
        fn $name(_vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
            Ok(Value::Bool(matches!(a.at(0).into_owned(), $pat)))
        }
    };
}

is_fn!(is_int, Owned::Int(_));
is_fn!(is_float, Owned::Float(_));
is_fn!(is_string, Owned::Str(_));
is_fn!(is_bool, Owned::Bool(_));
is_fn!(is_array, Owned::Array(_));
is_fn!(is_object, Owned::Object(_));
is_fn!(is_null, Owned::Undef | Owned::Null);
is_fn!(
    is_scalar,
    Owned::Int(_) | Owned::Float(_) | Owned::Str(_) | Owned::Bool(_)
);

fn is_resource(_vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    Ok(Value::Bool(
        matches!(a.at(0).into_owned(), Owned::Resource(r) if !r.is_closed()),
    ))
}

fn is_numeric(_vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    Ok(Value::Bool(match a.at(0).into_owned() {
        Owned::Int(_) | Owned::Float(_) => true,
        Owned::Str(s) => php_runtime::numeric::is_numeric(s.as_bytes()),
        _ => false,
    }))
}

fn is_iterable(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    Ok(Value::Bool(match a.at(0).into_owned() {
        Owned::Array(_) => true,
        Owned::Object(o) => vm.instance_of(&o, b"traversable"),
        _ => false,
    }))
}

fn is_countable(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    Ok(Value::Bool(match a.at(0).into_owned() {
        Owned::Array(_) => true,
        Owned::Object(o) => vm.instance_of(&o, b"countable"),
        _ => false,
    }))
}

/// Whether `v` is the name of a defined function as the function table
/// keys it (no leading `\`; any case): what `is_callable('strlen')`
/// mostly gets. `zend_is_callable` answers such a name from the table
/// (`zend_hash_find_ptr(EG(function_table), lmname)`); here that is one
/// lookup of the string's own bytes, without the lower-cased copy and the
/// call a full resolution builds and drops (~250 instructions). Any other
/// string is resolved in full.
fn is_defined_function_name(vm: &Vm, v: &Value) -> bool {
    let Some(s) = v.as_str() else {
        return false;
    };
    let name = s.as_bytes();
    if name.iter().any(u8::is_ascii_uppercase) {
        return crate::classlink::with_lc(name, |lc| vm.functions.contains_key(lc));
    }
    vm.functions.contains_key(name)
}

fn is_callable(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let v = a.at(0);
    let syntax_only = b(a, 1);
    if !syntax_only && !a.has(2) && is_defined_function_name(vm, &v) {
        return Ok(Value::Bool(true));
    }
    let r = if syntax_only {
        match v.kind() {
            Kind::Str(_) => true,
            Kind::Object(_) => vm.is_callable_value(&v),
            Kind::Array(x) => {
                x.len() == 2
                    && matches!(
                        x.get(&ArrayKey::Int(0))
                            .map(Value::deref)
                            .map(Value::into_owned),
                        Some(Owned::Object(_) | Owned::Str(_))
                    )
                    && matches!(
                        x.get(&ArrayKey::Int(1))
                            .map(Value::deref)
                            .map(Value::into_owned),
                        Some(Owned::Str(_))
                    )
            }
            _ => false,
        }
    } else {
        let is_relative_array = match v.kind() {
            Kind::Array(x) if x.len() == 2 => {
                let target = x.get(&ArrayKey::Int(0)).map(Value::deref);
                let method = x.get(&ArrayKey::Int(1)).map(Value::deref);
                match (
                    target.as_ref().map(Value::kind),
                    method.as_ref().map(Value::kind),
                ) {
                    (Some(Kind::Object(o)), Some(Kind::Str(m))) => {
                        let cname = object::class_of(o).name.clone();
                        Some((cname, m.clone()))
                    }
                    (Some(Kind::Str(cname)), Some(Kind::Str(m))) => {
                        Some((cname.clone(), m.clone()))
                    }
                    _ => None,
                }
            }
            _ => None,
        };

        if let Some((target_name, method_name)) = is_relative_array {
            let m_bytes = method_name.as_bytes();
            let is_relative = if let Some(p) = m_bytes.windows(2).position(|w| w == b"::") {
                let scope = &m_bytes[..p];
                scope.eq_ignore_ascii_case(b"parent")
                    || scope.eq_ignore_ascii_case(b"self")
                    || scope.eq_ignore_ascii_case(b"static")
            } else {
                false
            };

            if is_relative {
                vm.deprecated(&format!(
                    "Callables of the form [\"{}\", \"{}\"] are deprecated",
                    target_name.to_string_lossy(),
                    method_name.to_string_lossy()
                ))?;
                vm.zend_is_callable(&v, true)?.is_ok()
            } else {
                vm.zend_is_callable(&v, false)?.is_ok()
            }
        } else {
            vm.zend_is_callable(&v, false)?.is_ok()
        }
    };
    if a.has(2) {
        let name = vm.callable_name(&v);
        a.set_ref(2, sv(name));
    }
    Ok(Value::Bool(r))
}

/// Marks a registered builtin `#[\Deprecated(since: ..., message: ...)]`.
fn deprecate(vm: &mut Vm, name: &str, since: &str, message: &str) {
    let lc = ZStr::from(name);
    if let Some(crate::func::Func::Builtin(b)) = vm.functions.get(&lc).cloned() {
        let mut nb = (*b).clone();
        nb.flags |= crate::func::flags::DEPRECATED;
        vm.functions
            .insert(lc.clone(), crate::func::Func::Builtin(std::rc::Rc::new(nb)));
        crate::func::bump_func_table_version();
        let suffix =
            crate::attrs::format_suffix(Some(&ZStr::from(since)), Some(&ZStr::from(message)));
        vm.builtin_deprecations.insert(lc, suffix);
    }
}

/// Registers the var functions.
pub(crate) fn register(vm: &mut Vm) {
    reg(
        vm,
        "var_dump(mixed $value, mixed ...$values): void",
        var_dump,
    );
    reg(
        vm,
        "debug_zval_dump(mixed $value, mixed ...$values): void",
        debug_zval_dump,
    );
    reg(
        vm,
        "print_r(mixed $value, bool $return = false): string|true",
        print_r,
    );
    reg(
        vm,
        "var_export(mixed $value, bool $return = false): ?string",
        var_export,
    );
    super::serial::register(vm);
    reg(vm, "gettype(mixed $value): string", gettype);
    reg(vm, "get_debug_type(mixed $value): string", get_debug_type);
    reg(vm, "settype(mixed &$var, string $type): bool", settype);
    reg(vm, "intval(mixed $value, int $base = 10): int", intval);
    reg(vm, "floatval(mixed $value): float", floatval);
    reg(vm, "doubleval(mixed $value): float", floatval);
    reg(vm, "strval(mixed $value): string", strval);
    reg(vm, "boolval(mixed $value): bool", boolval);
    reg(vm, "is_int(mixed $value): bool", is_int);
    reg(vm, "is_integer(mixed $value): bool", is_int);
    reg(vm, "is_long(mixed $value): bool", is_int);
    reg(vm, "is_float(mixed $value): bool", is_float);
    reg(vm, "is_double(mixed $value): bool", is_float);
    reg(vm, "is_string(mixed $value): bool", is_string);
    reg(vm, "is_bool(mixed $value): bool", is_bool);
    reg(vm, "is_array(mixed $value): bool", is_array);
    reg(vm, "is_object(mixed $value): bool", is_object);
    reg(vm, "is_null(mixed $value): bool", is_null);
    reg(vm, "is_scalar(mixed $value): bool", is_scalar);
    reg(vm, "is_resource(mixed $value): bool", is_resource);
    reg(vm, "is_numeric(mixed $value): bool", is_numeric);
    reg(vm, "is_iterable(mixed $value): bool", is_iterable);
    reg(vm, "is_countable(mixed $value): bool", is_countable);
    reg(
        vm,
        "is_callable(mixed $value, bool $syntax_only = false, &$callable_name = null): bool",
        is_callable,
    );
    deprecate(vm, "doubleval", "8.6", "use floatval() instead");
    deprecate(vm, "is_integer", "8.6", "use is_int() instead");
    deprecate(vm, "is_long", "8.6", "use is_int() instead");
    deprecate(vm, "is_double", "8.6", "use is_float() instead");
}

/// Raises an exception a native debug-info handler left pending, once the
/// dump is written: one parked with `php_vm::ext::defer_handler_throw`
/// (dom) or left in the VM's pending throw (`xmlreader_get_debug_info`).
/// Both are taken, so neither leaks into a later dump.
fn raise_after_dump(vm: &mut Vm) -> VmResult<()> {
    let deferred = dump::take_deferred_throw();
    vm.take_pending_throw()?;
    deferred
}

#[cfg(test)]
mod is_callable_tests {
    use crate::{Vm, VmOptions};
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

    /// Names the function table answers directly and those resolved in
    /// full agree with `/usr/bin/php8.5 -n`.
    #[test]
    fn is_callable_of_function_names() {
        let sink = Sink::default();
        let mut vm = Vm::new(&VmOptions::default(), Box::new(sink.clone()));
        vm.run_script(
            br"<?php
class C { static function m() {} }
function myf() {}
foreach (['strlen', 'STRLEN', '\strlen', 'nope', 'C::m', 'c::M', 'myf', 'MyF', ''] as $f) {
    echo $f, '=', var_export(is_callable($f), true), ' ';
}
var_dump(is_callable('strlen', false, $n), $n);
",
            "is_callable.php",
        );
        drop(vm);
        let out = String::from_utf8_lossy(&sink.0.borrow()).into_owned();
        assert_eq!(
            out,
            "strlen=true STRLEN=true \\strlen=true nope=false C::m=true c::M=true myf=true MyF=true =false bool(true)\nstring(6) \"strlen\"\n"
        );
    }
}
