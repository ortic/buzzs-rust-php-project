// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! Helpers for builtin implementations.

use crate::func::Args;
use crate::vm::{Vm, VmResult};
use php_runtime::{Kind, Owned};
use php_runtime::{Value, ZArray, ZStr};

/// String argument (already coerced by the signature).
pub(crate) fn s(a: &Args, i: usize) -> ZStr {
    match a.values.get(i).map(Value::kind) {
        Some(Kind::Str(s)) => s.clone(),
        Some(Kind::Int(n)) => ZStr::from(n.to_string()),
        Some(Kind::Reference(r)) => match r.get().into_owned() {
            Owned::Str(s) => s,
            Owned::Int(n) => ZStr::from(n.to_string()),
            _ => ZStr::empty(),
        },
        _ => ZStr::empty(),
    }
}

/// String argument as a byte slice without cloning the string.
pub(crate) fn str_bytes(a: &Args, i: usize) -> Option<&[u8]> {
    match a.values.get(i).map(Value::kind) {
        Some(Kind::Str(s)) => Some(s.as_bytes()),
        _ => None,
    }
}

/// Integer argument.
pub(crate) fn i(a: &Args, i: usize) -> i64 {
    match a.values.get(i).map(Value::kind) {
        Some(Kind::Int(n)) => *n,
        Some(Kind::Bool(b)) => i64::from(*b),
        #[allow(clippy::cast_possible_truncation)]
        Some(Kind::Float(f)) => *f as i64,
        Some(Kind::Reference(r)) => match r.get().into_owned() {
            Owned::Int(n) => n,
            Owned::Bool(b) => i64::from(b),
            #[allow(clippy::cast_possible_truncation)]
            Owned::Float(f) => f as i64,
            _ => 0,
        },
        _ => 0,
    }
}

/// Float argument.
pub(crate) fn f(a: &Args, i: usize) -> f64 {
    match a.values.get(i).map(Value::kind) {
        Some(Kind::Float(f)) => *f,
        #[allow(clippy::cast_precision_loss)]
        Some(Kind::Int(n)) => *n as f64,
        Some(Kind::Reference(r)) => match r.get().into_owned() {
            Owned::Float(f) => f,
            #[allow(clippy::cast_precision_loss)]
            Owned::Int(n) => n as f64,
            _ => 0.0,
        },
        _ => 0.0,
    }
}

/// Bool argument.
pub(crate) fn b(a: &Args, i: usize) -> bool {
    match a.values.get(i).map(Value::kind) {
        Some(Kind::Bool(b)) => *b,
        Some(Kind::Reference(r)) => matches!(r.get().into_owned(), Owned::Bool(true)),
        _ => false,
    }
}

/// Array argument.
pub(crate) fn arr(a: &Args, i: usize) -> ZArray {
    match a.values.get(i).map(Value::kind) {
        Some(Kind::Array(x)) => x.clone(),
        Some(Kind::Reference(r)) => match r.get().into_owned() {
            Owned::Array(x) => x,
            _ => ZArray::new(),
        },
        _ => ZArray::new(),
    }
}

/// Optional argument (passed and not null).
pub(crate) fn opt(a: &Args, i: usize) -> Option<Value> {
    if !a.has(i) {
        return None;
    }
    match a.values.get(i).map(|v| (v, v.kind())) {
        Some((_, Kind::Undef | Kind::Null)) | None => None,
        Some((_, Kind::Reference(r))) => {
            let v = r.get();
            if v.is_null() {
                None
            } else {
                Some(v)
            }
        }
        Some((v, _)) => Some(v.clone()),
    }
}

/// A string value.
pub(crate) fn sv(s: impl Into<ZStr>) -> Value {
    Value::Str(s.into())
}

/// The running builtin's display name: `Class::method` for methods
/// (from the builtin frame's scope), else the function name.
fn builtin_display(vm: &Vm, a: &Args) -> String {
    let Some(b) = &a.func else {
        return String::new();
    };
    if let Some(ex) = vm.zend_internal_on_top() {
        // A builtin method running on its record frame (no old `Frame`).
        // SAFETY: `ex` is a live `ZEND_INTERNAL_FUNCTION` frame.
        #[allow(clippy::cast_ptr_alignment)] // a function record starts with its type
        let fbc = unsafe { &*(*ex).func.cast::<crate::zend_execute::InternalFunction>() };
        if fbc.scope.is_some() && std::rc::Rc::ptr_eq(&fbc.builtin, b) {
            return vm.func_display(&crate::func::Func::Builtin(b.clone()), fbc.scope.as_ref());
        }
    }
    if let Some(f) = vm.frames.last() {
        if f.kind() == crate::vm::FrameKind::Builtin
            && f.builtin_name().is_some_and(|n| n == &b.name)
            && f.scope().is_some()
        {
            if let Some(func) = &f.func_ref() {
                return vm.func_display(func, f.scope());
            }
        }
    }
    a.func_name()
}

/// Throws a `ValueError` "`func()`: Argument #n ($name) msg".
#[cold]
pub(crate) fn value_error(vm: &mut Vm, a: &Args, n: usize, msg: &str) -> crate::vm::Throw {
    let fname = builtin_display(vm, a);
    let pname = pname_of(a, n);
    vm.make_throw(
        "ValueError",
        &format!("{fname}(): Argument #{n}{pname} {msg}"),
    )
}

/// ` ($name)` for a 1-based argument position; nothing for a variadic
/// argument (`get_function_arg_name()` knows only the counted ones).
fn pname_of(a: &Args, n: usize) -> std::string::String {
    a.func
        .as_ref()
        .and_then(|f| f.params.get(n.checked_sub(1)?))
        .filter(|p| !p.variadic)
        .map(|p| format!(" (${})", p.name))
        .unwrap_or_default()
}

/// Throws a `TypeError` "`func()`: Argument #n ($name) msg".
#[cold]
pub(crate) fn type_error(vm: &mut Vm, a: &Args, n: usize, msg: &str) -> crate::vm::Throw {
    let fname = builtin_display(vm, a);
    let pname = pname_of(a, n);
    vm.make_throw(
        "TypeError",
        &format!("{fname}(): Argument #{n}{pname} {msg}"),
    )
}

/// Converts any value to a string (with `__toString`).
#[allow(dead_code)]
pub(crate) fn to_str(vm: &mut Vm, v: &Value) -> VmResult<ZStr> {
    vm.to_zstr(v)
}
