// Derived from php-src Zend/zend_operators.c, Zend/zend_vm_def.h. Similarity metric to original: 5%
//   Copyright © Zend Technologies Ltd., a subsidiary company of Perforce Software, Inc., and Contributors.
//   Authors: Andi Gutmans <andi@php.net>, Zeev Suraski <zeev@php.net>, Dmitry Stogov <dmitry@php.net>
// Rust port: Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// SPDX-License-Identifier: BSD-3-Clause
//! `(int)`, `(float)`, `(bool)`, `(string)` and `(array)` of a value that converts
//! without a diagnostic, user code or allocation beyond the result:
//! php-src's `ZEND_CAST` with `zval_get_long`, `zval_get_double`,
//! `zend_is_true` and the array cast of `Zend/zend_vm_def.h`
//! ([`super::plain_cast`], which `intval()`, `floatval()` and `boolval()`
//! called as frameless functions use).
//!
//! ref: `Zend/zend_vm_def.h` `ZEND_CAST`, `Zend/zend_operators.c`
//! (`zval_get_long_func`, `zend_dval_to_lval`, `ZEND_STRTOL` via
//! `_is_numeric_string_ex`, `zend_is_true`).

use crate::opcode::CastKind;
use php_runtime::convert::{double_fits_long, dval_to_lval_cap, dval_to_lval_silent, long_to_zstr};
use php_runtime::numeric::{is_numeric_string_ex, Number};
use php_runtime::Kind;
use php_runtime::{Value, ZArray, ZStr};

/// `zval_get_long` of `v` when it needs no diagnostic: null, a bool, an
/// int, a float that fits an int (`zend_dval_to_lval`; NaN, the
/// infinities and floats out of range warn on the generic path), a string
/// (leading-numeric digits, `0` for none: `ZEND_STRTOL` semantics of
/// `_is_numeric_string_ex` with `allow_errors`, silent in a cast) or an
/// array (`0` / `1`). `None` for anything else.
fn long_of(v: &Value) -> Option<i64> {
    Some(match v.kind() {
        Kind::Undef | Kind::Null | Kind::Bool(false) => 0,
        Kind::Bool(true) => 1,
        Kind::Int(i) => *i,
        Kind::Float(d) if d.is_finite() && double_fits_long(*d) => dval_to_lval_silent(*d),
        Kind::Str(s) => match is_numeric_string_ex(s.as_bytes(), true) {
            None => 0,
            Some(n) => match n.value {
                Number::Int(i) => i,
                Number::Float(d) => dval_to_lval_cap(d),
            },
        },
        Kind::Array(a) => i64::from(!a.is_empty()),
        _ => {
            std::hint::cold_path();
            return None;
        }
    })
}

/// `(kind) v` for the kinds and operand types this path takes; `None`
/// for anything else (an object, a resource, a NaN to
/// array: the generic `Vm::cast`).
#[allow(clippy::cast_precision_loss)] // `(float)` of an int is `(double) lval`
pub(in crate::exec) fn cast_of(kind: CastKind, v: &Value) -> Option<Value> {
    Some(match kind {
        CastKind::Int => Value::Int(long_of(v)?),
        CastKind::Float => Value::Float(match v.kind() {
            Kind::Undef | Kind::Null | Kind::Bool(false) => 0.0,
            Kind::Bool(true) => 1.0,
            Kind::Int(i) => *i as f64,
            Kind::Float(d) => *d,
            Kind::Str(s) => php_runtime::numeric::str_to_f64(s.as_bytes()),
            _ => return None,
        }),
        CastKind::Bool => Value::Bool(plain_truth(v)?),
        CastKind::Array => match v.kind() {
            Kind::Array(_) => v.clone(),
            Kind::Undef | Kind::Null => Value::Array(ZArray::new()),
            Kind::Float(d) if d.is_nan() => return None,
            Kind::Bool(_) | Kind::Int(_) | Kind::Float(_) | Kind::Str(_) => {
                Value::Array(ZArray::from_values([v.clone()]))
            }
            _ => return None,
        },
        // (A float needs `precision`.)
        CastKind::String => Value::Str(match v.kind() {
            Kind::Undef | Kind::Null | Kind::Bool(false) => ZStr::empty(),
            Kind::Bool(true) => ZStr::from_byte(b'1'),
            Kind::Int(i) => long_to_zstr(*i),
            Kind::Str(s) => s.clone(),
            _ => return None,
        }),
        CastKind::Object | CastKind::Null => return None,
    })
}

/// `zend_is_true` of `v` when it needs neither a diagnostic nor a copy:
/// null, bool, int, a non-NaN float, a string, an array or an object
/// whose class has no cast handler ([`object_truth`]). References, other
/// objects and resources give `None`.
fn plain_truth(v: &Value) -> Option<bool> {
    match v.kind() {
        Kind::Undef | Kind::Null => Some(false),
        Kind::Bool(b) => Some(*b),
        Kind::Int(i) => Some(*i != 0),
        Kind::Float(x) if !x.is_nan() => Some(*x != 0.0),
        Kind::Str(s) => Some(!(s.is_empty() || s.as_bytes() == b"0")),
        Kind::Array(a) => Some(!a.is_empty()),
        Kind::Object(o) => object_truth(o),
        _ => None,
    }
}

/// `zend_is_true` of an object: `true` unless its class casts objects
/// itself (`cast_object`, as `SimpleXML` and GMP do: `None`, the generic
/// path asks it).
fn object_truth(o: &php_runtime::Obj) -> Option<bool> {
    crate::object::class_of(o)
        .hooks
        .as_ref()
        .is_none_or(|h| h.cast.is_none())
        .then_some(true)
}
