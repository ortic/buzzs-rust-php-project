// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! Non-callback array functions: `count`, `min`/`max`, `in_array`,
//! `array_search`, `array_keys`, `array_values`, `array_count_values`,
//! `array_flip`, `array_change_key_case`, `array_key_first`/`last`,
//! `array_first`/`last`, `array_is_list`, `array_key_exists`,
//! `array_fill`, `array_fill_keys`, `array_pad`, `array_reverse`,
//! `array_slice`, `array_chunk`, `array_combine`, `array_column`,
//! `array_sum`, `array_product`.

use crate::util::{
    add_new, arg_type_error, arg_value_error, cannot_add_element, clone_val, copy_elem, deref,
    not_array_error, warn, Guard,
};
use crate::{ArrayContext, CASE_LOWER, CASE_UPPER, COUNT_NORMAL, COUNT_RECURSIVE, HT_MAX_SIZE};
use php_runtime::convert::dval_to_lval_silent;
use php_runtime::{
    ops, ArrayKey, CastTarget, HashTable, RtResult, RuntimeContext, RuntimeError, Value, ZArray,
    ZStr,
};
use php_runtime::{KeyRef, Kind, Owned};

// ---------------------------------------------------------------------------
// count
// ---------------------------------------------------------------------------

fn count_recursive_inner<C: RuntimeContext + ?Sized>(
    ctx: &mut C,
    func: &str,
    a: &ZArray,
    guard: &mut Guard,
) -> RtResult<i64> {
    let addr = a.addr();
    if guard.contains(addr) {
        warn(ctx, func, "Recursion detected")?;
        return Ok(0);
    }
    guard.push(addr);
    let mut cnt = i64::try_from(a.len()).unwrap_or(i64::MAX);
    let mut res = Ok(());
    for v in a.values() {
        if let Owned::Array(sub) = deref(v).into_owned() {
            match count_recursive_inner(ctx, func, &sub, guard) {
                Ok(n) => cnt += n,
                Err(e) => {
                    res = Err(e);
                    break;
                }
            }
        }
    }
    guard.pop(addr);
    res.map(|()| cnt)
}

/// `php_count_recursive`: the number of elements of `a` and of all nested
/// arrays, warning "Recursion detected" on cycles. `func` is the PHP
/// function name used as the warning prefix.
pub fn php_count_recursive<C: RuntimeContext + ?Sized>(
    ctx: &mut C,
    func: &str,
    a: &ZArray,
) -> RtResult<i64> {
    count_recursive_inner(ctx, func, a, &mut Guard::default())
}

/// `count(Countable|array $value, int $mode = COUNT_NORMAL): int` (and its
/// alias `sizeof`, whose name is passed as `func`).
pub fn count<C: ArrayContext + ?Sized>(
    ctx: &mut C,
    func: &str,
    value: &Value,
    mode: i64,
) -> RtResult<i64> {
    if mode != COUNT_NORMAL && mode != COUNT_RECURSIVE {
        return Err(arg_value_error(
            func,
            2,
            Some("mode"),
            "must be either COUNT_NORMAL or COUNT_RECURSIVE",
        ));
    }
    match value.kind() {
        Kind::Array(a) => {
            if mode == COUNT_RECURSIVE {
                php_count_recursive(ctx, func, a)
            } else {
                Ok(i64::try_from(a.len()).unwrap_or(i64::MAX))
            }
        }
        Kind::Reference(r) => count(ctx, func, &r.get(), mode),
        Kind::Object(o) => match ArrayContext::count_object(ctx, o)? {
            Some(n) => Ok(n),
            None => Err(countable_error(func, value)),
        },
        _ => Err(countable_error(func, value)),
    }
}

fn countable_error(func: &str, value: &Value) -> RuntimeError {
    arg_type_error(
        func,
        1,
        Some("value"),
        &format!(
            "must be of type Countable|array, {} given",
            value.value_name()
        ),
    )
}

// ---------------------------------------------------------------------------
// min / max
// ---------------------------------------------------------------------------

fn minmax_array<C: RuntimeContext + ?Sized>(
    ctx: &mut C,
    func: &str,
    arg: &Value,
    max: bool,
) -> RtResult<Value> {
    let Kind::Array(a) = arg.kind() else {
        return Err(not_array_error(func, 1, Some("value"), arg));
    };
    let mut result: Option<&Value> = None;
    for v in a.values() {
        match result {
            None => result = Some(v),
            Some(r) => {
                let cmp = match (r.kind(), v.kind()) {
                    (Kind::Int(r), Kind::Int(v)) => r.cmp(v) as i32,
                    _ => ops::compare(r, v, ctx)?,
                };
                if (max && cmp < 0) || (!max && cmp > 0) {
                    result = Some(v);
                }
            }
        }
    }
    match result {
        Some(v) => Ok(deref(v)),
        None => Err(arg_value_error(
            func,
            1,
            Some("value"),
            "must contain at least one element",
        )),
    }
}

#[allow(clippy::cast_precision_loss)]
fn minmax<C: RuntimeContext + ?Sized>(
    ctx: &mut C,
    func: &str,
    args: &[Value],
    max: bool,
) -> RtResult<Value> {
    enum Mode {
        Long(i64),
        Double(f64),
        Generic,
    }
    match args {
        [] => Err(RuntimeError::Error(format!(
            "{func}() expects at least 1 argument, 0 given"
        ))),
        [one] => minmax_array(ctx, func, one, max),
        [first, rest @ ..] => {
            let better_f = |cur: f64, x: f64| if max { cur < x } else { cur > x };
            let mut idx = 0usize;
            let mut mode = match first.kind() {
                Kind::Int(l) => Mode::Long(*l),
                Kind::Float(d) => Mode::Double(*d),
                _ => Mode::Generic,
            };
            for (j, arg) in rest.iter().enumerate() {
                let i = j + 1;
                loop {
                    match mode {
                        Mode::Long(l) => match arg.kind() {
                            Kind::Int(x) => {
                                if (max && l < *x) || (!max && l > *x) {
                                    mode = Mode::Long(*x);
                                    idx = i;
                                }
                            }
                            Kind::Float(_) if dval_to_lval_silent(l as f64) == l => {
                                mode = Mode::Double(l as f64);
                                continue;
                            }
                            _ => {
                                mode = Mode::Generic;
                                continue;
                            }
                        },
                        Mode::Double(d) => match arg.kind() {
                            Kind::Float(x) => {
                                if better_f(d, *x) {
                                    mode = Mode::Double(*x);
                                    idx = i;
                                }
                            }
                            Kind::Int(x) if dval_to_lval_silent(*x as f64) == *x => {
                                if better_f(d, *x as f64) {
                                    mode = Mode::Double(*x as f64);
                                    idx = i;
                                }
                            }
                            _ => {
                                mode = Mode::Generic;
                                continue;
                            }
                        },
                        Mode::Generic => {
                            let c = ops::compare(arg, &args[idx], ctx)?;
                            if (max && c > 0) || (!max && c < 0) {
                                idx = i;
                            }
                        }
                    }
                    break;
                }
            }
            Ok(args[idx].clone())
        }
    }
}

/// `min(mixed $value, mixed ...$values): mixed`.
pub fn min<C: RuntimeContext + ?Sized>(ctx: &mut C, args: &[Value]) -> RtResult<Value> {
    minmax(ctx, "min", args, false)
}

/// `max(mixed $value, mixed ...$values): mixed`.
pub fn max<C: RuntimeContext + ?Sized>(ctx: &mut C, args: &[Value]) -> RtResult<Value> {
    minmax(ctx, "max", args, true)
}

/// The frameless two-argument `min($a, $b)` (`ZEND_FRAMELESS_FUNCTION(min, 2)`),
/// used by the VM for direct calls with exactly two arguments. Unlike the
/// variadic form, ties return the *second* argument.
#[allow(clippy::cast_precision_loss)]
pub fn min2<C: RuntimeContext + ?Sized>(ctx: &mut C, lhs: &Value, rhs: &Value) -> RtResult<Value> {
    frameless_minmax(ctx, lhs, rhs, false)
}

/// The frameless two-argument `max($a, $b)`; ties return the first argument.
pub fn max2<C: RuntimeContext + ?Sized>(ctx: &mut C, lhs: &Value, rhs: &Value) -> RtResult<Value> {
    frameless_minmax(ctx, lhs, rhs, true)
}

/// `clamp(mixed $value, mixed $min, mixed $max): mixed`.
pub fn clamp<C: RuntimeContext + ?Sized>(
    ctx: &mut C,
    value: &Value,
    min: &Value,
    max: &Value,
) -> RtResult<Value> {
    let (value, min, max) = (deref(value), deref(min), deref(max));
    for (n, name, bound) in [(2, "min", &min), (3, "max", &max)] {
        if matches!(bound.kind(), Kind::Float(f) if f.is_nan()) {
            return Err(arg_value_error("clamp", n, Some(name), "must not be NAN"));
        }
    }
    if ops::compare(&max, &min, ctx)? == -1 {
        return Err(arg_value_error(
            "clamp",
            2,
            Some("min"),
            "must be smaller than or equal to argument #3 ($max)",
        ));
    }
    if ops::compare(&max, &value, ctx)? == -1 {
        return Ok(max);
    }
    if ops::compare(&value, &min, ctx)? == -1 {
        return Ok(min);
    }
    Ok(value)
}

#[allow(clippy::cast_precision_loss)]
fn frameless_minmax<C: RuntimeContext + ?Sized>(
    ctx: &mut C,
    lhs: &Value,
    rhs: &Value,
    max: bool,
) -> RtResult<Value> {
    // `true` selects lhs.
    let pick_f = |l: f64, r: f64| if max { l >= r } else { l < r };
    let take_lhs = match (lhs.kind(), rhs.kind()) {
        (Kind::Int(l), Kind::Int(r)) => {
            if max {
                l >= r
            } else {
                l < r
            }
        }
        (Kind::Int(l), Kind::Float(r)) if dval_to_lval_silent(*l as f64) == *l => {
            pick_f(*l as f64, *r)
        }
        (Kind::Float(l), Kind::Float(r)) => pick_f(*l, *r),
        (Kind::Float(l), Kind::Int(r)) if dval_to_lval_silent(*r as f64) == *r => {
            pick_f(*l, *r as f64)
        }
        _ => {
            let c = ops::compare(lhs, rhs, ctx)?;
            if max {
                c >= 0
            } else {
                c < 0
            }
        }
    };
    Ok(if take_lhs { lhs.clone() } else { rhs.clone() })
}

// ---------------------------------------------------------------------------
// Searching
// ---------------------------------------------------------------------------

/// `_php_search_array`: the key of the first element equal (`==`, or `===`
/// with `strict`) to `needle`.
pub fn search<C: RuntimeContext + ?Sized>(
    ctx: &mut C,
    needle: &Value,
    haystack: &HashTable,
    strict: bool,
) -> RtResult<Option<ArrayKey>> {
    let pos = search_pos(ctx, needle, haystack, strict)?;
    Ok(pos.and_then(|p| haystack.key_at(p)))
}

/// [`search`]'s loop, returning the matching element's position: the
/// elements are compared where they are (no copy of each element, and no
/// key made unless the caller needs it: a list's keys are positions), with
/// `_php_search_array`'s direct type tag checks for an integer or string
/// needle in strict mode (`fast_is_identical_function`) and for two
/// integers or two strings in loose mode (`fast_equal_check_long`,
/// `zend_fast_equal_strings`). Walking the table's iterator made each
/// list key from the shared key chunks, ~20 instructions an element.
fn search_pos<C: RuntimeContext + ?Sized>(
    ctx: &mut C,
    needle: &Value,
    haystack: &HashTable,
    strict: bool,
) -> RtResult<Option<u32>> {
    for pos in 0..haystack.used() {
        let Some((v, _)) = haystack.entry_at(pos) else {
            continue;
        };
        if value_matches(ctx, needle, v, strict)? {
            return Ok(Some(pos));
        }
    }
    Ok(None)
}

/// One step of [`search_pos`]: whether `v` equals (`==`, or `===` with
/// `strict`) `needle`.
#[inline(always)]
#[allow(clippy::inline_always)] // the per-element test of a loop
fn value_matches<C: RuntimeContext + ?Sized>(
    ctx: &mut C,
    needle: &Value,
    v: &Value,
    strict: bool,
) -> RtResult<bool> {
    match (needle.kind(), v.kind()) {
        (Kind::Int(a), Kind::Int(b)) => Ok(a == b),
        (Kind::Str(a), Kind::Str(b)) if strict => Ok(a == b),
        (Kind::Str(a), Kind::Str(b)) => Ok(fast_equal_strings(a, b)),
        _ => value_matches_slow(ctx, needle, v, strict),
    }
}

/// [`value_matches`] for the pairs it does not take inline.
#[inline(never)]
fn value_matches_slow<C: RuntimeContext + ?Sized>(
    ctx: &mut C,
    needle: &Value,
    v: &Value,
    strict: bool,
) -> RtResult<bool> {
    Ok(match (needle.kind(), v.kind()) {
        (Kind::Int(a), Kind::Int(b)) => a == b,
        // `ops::is_identical`/`ops::is_equal` look through references.
        (_, Kind::Reference(_)) => {
            if strict {
                ops::is_identical(needle, v)?
            } else {
                ops::is_equal(needle, v, ctx)?
            }
        }
        (Kind::Str(a), Kind::Str(b)) if strict => a == b,
        (Kind::Str(a), Kind::Str(b)) => fast_equal_strings(a, b),
        (Kind::Int(_) | Kind::Str(_), _) if strict => false,
        _ if strict => ops::is_identical(needle, v)?,
        _ => ops::is_equal(needle, v, ctx)?,
    })
}

/// `zend_fast_equal_strings()`: the same string, or, when either starts
/// above `'9'` (so neither can be numeric), equal bytes; only otherwise
/// the numeric comparison (`zendi_smart_streq`). The first-byte test is
/// made here, before any call.
#[inline]
fn fast_equal_strings(a: &ZStr, b: &ZStr) -> bool {
    if ZStr::ptr_eq(a, b) {
        return true;
    }
    let (x, y) = (a.as_bytes(), b.as_bytes());
    if x.first().is_some_and(|&c| c > b'9') || y.first().is_some_and(|&c| c > b'9') {
        return x == y;
    }
    ops::smart_streq(x, y)
}

/// `in_array(mixed $needle, array $haystack, bool $strict = false): bool`.
/// The values only: the keys of a packed array are not made.
pub fn in_array<C: RuntimeContext + ?Sized>(
    ctx: &mut C,
    needle: &Value,
    haystack: &HashTable,
    strict: bool,
) -> RtResult<bool> {
    Ok(search_pos(ctx, needle, haystack, strict)?.is_some())
}

/// `array_search(mixed $needle, array $haystack, bool $strict = false): int|string|false`.
pub fn array_search<C: RuntimeContext + ?Sized>(
    ctx: &mut C,
    needle: &Value,
    haystack: &HashTable,
    strict: bool,
) -> RtResult<Value> {
    let pos = search_pos(ctx, needle, haystack, strict)?;
    Ok(pos
        .and_then(|p| haystack.at(p))
        .map_or(Value::Bool(false), |(k, _)| k.to_value()))
}

/// `array_keys(array $array, mixed $filter_value = UNKNOWN, bool $strict = false): array`.
pub fn array_keys<C: RuntimeContext + ?Sized>(
    ctx: &mut C,
    array: &HashTable,
    filter: Option<&Value>,
    strict: bool,
) -> RtResult<ZArray> {
    if array.is_empty() {
        return Ok(ZArray::new());
    }
    // Every key: the list built to size (`array_init_size` +
    // `ZEND_HASH_FILL_PACKED`, as php-src's array_keys() fills it).
    let Some(filter) = filter else {
        return Ok(array.keys_to_packed());
    };
    let mut out = HashTable::new();
    for (k, v) in array {
        if value_matches(ctx, filter, v, strict)? {
            let _ = out.push(k.to_value());
        }
    }
    Ok(ZArray::from_table(out))
}

/// [`array_keys`] of an integer or string `filter` where no comparison can
/// report anything or run code: `None` for another filter, a member that is
/// an object or a reference, or a comparison that left a diagnostic (the
/// caller then makes the full call).
#[must_use]
pub fn array_keys_plain(array: &HashTable, filter: &Value, strict: bool) -> Option<ZArray> {
    if !matches!(filter.kind(), Kind::Int(_) | Kind::Str(_)) {
        return None;
    }
    // Made only for the pairs that are not compared inline.
    let mut ctx: Option<php_runtime::CollectingContext> = None;
    let mut out = HashTable::new();
    for (k, v) in array {
        let hit = match (filter.kind(), v.kind()) {
            (Kind::Int(a), Kind::Int(b)) => a == b,
            (Kind::Str(a), Kind::Str(b)) if strict => a == b,
            (Kind::Str(a), Kind::Str(b)) => fast_equal_strings(a, b),
            (_, Kind::Object(_) | Kind::Reference(_)) => return None,
            _ => {
                let ctx = ctx.get_or_insert_with(php_runtime::CollectingContext::new);
                value_matches_slow(ctx, filter, v, strict).ok()?
            }
        };
        if hit {
            let _ = out.push(k.to_value());
        }
    }
    ctx.is_none_or(|c| c.diagnostics.is_empty())
        .then(|| ZArray::from_table(out))
}

/// `array_values(array $array): array`.
#[must_use]
pub fn array_values(array: &ZArray) -> ZArray {
    if array.is_empty() {
        return ZArray::new();
    }
    let len = i64::try_from(array.len()).unwrap_or(i64::MAX);
    if array.is_packed() && array.is_without_holes() && array.next_free_element() == len {
        return array.clone();
    }
    ZArray::from_table(array.to_list())
}

/// `array_count_values(array $array): array`.
pub fn array_count_values<C: RuntimeContext + ?Sized>(
    ctx: &mut C,
    array: &HashTable,
) -> RtResult<ZArray> {
    if let Some(res) = array.count_values_plain() {
        return Ok(res);
    }
    let mut out = HashTable::new();
    for v in array.values() {
        // Integers and strings are looked up where they are, without a
        // copy; only a reference is read out first.
        let held;
        let v = match v.kind() {
            Kind::Reference(r) => {
                held = r.get();
                &held
            }
            _ => v,
        };
        let slot = match v.kind() {
            Kind::Int(i) => out.index_lookup_ex(*i).0,
            Kind::Str(s) => out.sym_lookup_ex(s).0,
            _ => {
                warn(
                    ctx,
                    "array_count_values",
                    "Can only count string and integer values, entry skipped",
                )?;
                continue;
            }
        };
        let n = match slot.kind() {
            Kind::Int(n) => *n + 1,
            _ => 1,
        };
        slot.set(Value::Int(n));
    }
    out.squeeze_hash_holes();
    Ok(ZArray::from_table(out))
}

/// Fast-path `array_flip($array)` when every element is `int` or `string`:
/// skips `CollectingContext` and diagnostic checks, returning `None` on any
/// other element type so callers fall back to [`array_flip`].
#[must_use]
pub fn array_flip_plain(array: &HashTable) -> Option<ZArray> {
    // A new array even when there is nothing to flip (`array_init_size`).
    if array.is_empty() {
        return Some(ZArray::init());
    }
    // (Its first key makes it a list or a hash, as in [`array_flip`].)
    let mut out = HashTable::with_capacity(array.len());
    if array.is_packed() && array.is_without_holes() {
        for (i, v) in array.values().enumerate() {
            #[allow(clippy::cast_possible_wrap)]
            let old = Value::Int(i as i64);
            match v.kind() {
                Kind::Int(k) => {
                    out.insert_int(*k, old);
                }
                Kind::Str(s) => match ArrayKey::from_zstr(s).kind() {
                    KeyRef::Int(k) => {
                        out.insert_int(*k, old);
                    }
                    KeyRef::Str(s) => {
                        out.insert_str_raw_ref(s, old);
                    }
                },
                _ => return None,
            }
        }
    } else {
        for (k, v) in array {
            let old = match k.kind() {
                KeyRef::Int(i) => Value::Int(*i),
                KeyRef::Str(s) => Value::Str(s.clone()),
            };
            match v.kind() {
                Kind::Int(i) => {
                    out.insert_int(*i, old);
                }
                Kind::Str(s) => match ArrayKey::from_zstr(s).kind() {
                    KeyRef::Int(i) => {
                        out.insert_int(*i, old);
                    }
                    KeyRef::Str(s) => {
                        out.insert_str_raw_ref(s, old);
                    }
                },
                _ => return None,
            }
        }
    }
    Some(ZArray::from_table(out))
}

/// `array_flip(array $array): array`.
pub fn array_flip<C: RuntimeContext + ?Sized>(ctx: &mut C, array: &HashTable) -> RtResult<ZArray> {
    // `array_init_size`: the first key makes it a list, with holes before
    // the key, or a hash.
    let mut out = HashTable::with_capacity(array.len());
    for (k, v) in array {
        let old_key = || match k.kind() {
            KeyRef::Int(i) => Value::Int(*i),
            KeyRef::Str(s) => Value::Str(s.clone()),
        };
        match v.kind() {
            Kind::Int(i) => {
                out.insert_int(*i, old_key());
            }
            Kind::Str(s) => match ArrayKey::from_zstr(s).kind() {
                KeyRef::Int(i) => {
                    out.insert_int(*i, old_key());
                }
                KeyRef::Str(s) => {
                    out.insert_str_raw_ref(s, old_key());
                }
            },
            _ => {
                let Some(key) = flip_key(v) else {
                    warn(
                        ctx,
                        "array_flip",
                        "Can only flip string and integer values, entry skipped",
                    )?;
                    continue;
                };
                out.insert(key, old_key());
            }
        }
    }
    Ok(ZArray::from_table(out))
}

/// The key `array_flip()` makes of a value, `None` for a type that cannot
/// be one.
#[inline]
fn flip_key(v: &Value) -> Option<ArrayKey> {
    match v.kind() {
        Kind::Int(i) => Some(ArrayKey::Int(*i)),
        Kind::Str(s) => Some(ArrayKey::from_zstr(s)),
        Kind::Reference(r) => flip_key(&r.get()),
        _ => None,
    }
}

/// `array_change_key_case(array $array, int $case = CASE_LOWER): array`.
pub fn array_change_key_case(array: &HashTable, case: i64) -> RtResult<ZArray> {
    if case != CASE_LOWER && case != CASE_UPPER {
        return Err(arg_value_error(
            "array_change_key_case",
            2,
            Some("case"),
            "must be either CASE_LOWER or CASE_UPPER",
        ));
    }
    if array.is_packed() && array.is_without_holes() {
        return Ok(ZArray::from_table(array.to_list()));
    }
    let mut out = HashTable::with_capacity(array.len());
    for (k, v) in array {
        match k.kind() {
            KeyRef::Int(i) => {
                out.insert_int(*i, copy_elem(v));
            }
            // (A key in that case already is the same string again.)
            KeyRef::Str(s) => {
                let s = if case == CASE_UPPER {
                    s.to_ascii_uppercase()
                } else {
                    s.to_ascii_lowercase()
                };
                out.insert_str_raw(s, copy_elem(v));
            }
        }
    }
    out.squeeze_hash_holes();
    Ok(ZArray::from_table(out))
}

/// `array_key_first(array $array): int|string|null`.
#[must_use]
pub fn array_key_first(array: &HashTable) -> Value {
    array.first().map_or(Value::Null, |(k, _)| k.to_value())
}

/// `array_key_last(array $array): int|string|null`.
#[must_use]
pub fn array_key_last(array: &HashTable) -> Value {
    array.last().map_or(Value::Null, |(k, _)| k.to_value())
}

/// `array_first(array $array): mixed` (PHP 8.5).
#[must_use]
pub fn array_first(array: &HashTable) -> Value {
    array.first().map_or(Value::Null, |(_, v)| deref(v))
}

/// `array_last(array $array): mixed` (PHP 8.5).
#[must_use]
pub fn array_last(array: &HashTable) -> Value {
    array.last().map_or(Value::Null, |(_, v)| deref(v))
}

/// `array_is_list(array $array): bool`.
#[must_use]
pub fn array_is_list(array: &HashTable) -> bool {
    array.is_list()
}

/// `array_key_exists($key, array $array): bool` (and its alias
/// `key_exists`, whose name is passed as `func`).
pub fn array_key_exists<C: RuntimeContext + ?Sized>(
    ctx: &mut C,
    func: &str,
    key: &Value,
    array: &HashTable,
) -> RtResult<bool> {
    Ok(match key.kind() {
        // The key's cached hash, not one computed from its bytes again.
        Kind::Str(s) => array.get_sym(s).is_some(),
        Kind::Int(i) => array.get_int(*i).is_some(),
        Kind::Null => {
            ctx.diagnostic(
                php_runtime::ErrorLevel::Deprecated,
                "Using null as the key parameter for array_key_exists() is deprecated, use an empty string instead",
            )?;
            array.get_str(b"").is_some()
        }
        Kind::Float(d) => {
            let i = php_runtime::convert::dval_to_lval_safe(*d, ctx)?;
            array.get_int(i).is_some()
        }
        Kind::Bool(b) => array.get_int(i64::from(*b)).is_some(),
        Kind::Resource(r) => {
            ctx.diagnostic(
                php_runtime::ErrorLevel::Warning,
                &format!(
                    "Resource ID#{} used as offset, casting to integer ({})",
                    r.handle(),
                    r.handle()
                ),
            )?;
            array.get_int(r.handle()).is_some()
        }
        Kind::Reference(r) => return array_key_exists(ctx, func, &r.get(), array),
        _ => {
            return Err(arg_type_error(
                func,
                1,
                Some("key"),
                "must be a valid array offset type",
            ));
        }
    })
}

// ---------------------------------------------------------------------------
// Construction
// ---------------------------------------------------------------------------

/// `array_fill(int $start_index, int $count, mixed $value): array`.
pub fn array_fill(start: i64, num: i64, value: &Value) -> RtResult<ZArray> {
    match num {
        0 => Ok(ZArray::new()),
        n if n < 0 => Err(arg_value_error(
            "array_fill",
            2,
            Some("count"),
            "must be greater than or equal to 0",
        )),
        n if n > i64::from(i32::MAX) => Err(arg_value_error(
            "array_fill",
            2,
            Some("count"),
            "is too large",
        )),
        n => {
            if start > i64::MAX - n + 1 {
                return Err(cannot_add_element());
            }
            let size = usize::try_from(n).unwrap_or(0);
            // From 0: a list, filled to size.
            if start == 0 {
                // One copy, its count raised once by `size`.
                return Ok(ZArray::from_repeated(size, &copy_elem(value)));
            }
            let item = copy_elem(value);
            // From a small index a list with holes before it
            // (`array_finit_size_packed`), from any other a hash
            // (`array_finit_size_mixed`).
            let mut out = if (0..n).contains(&start) {
                HashTable::with_capacity(size + usize::try_from(start).unwrap_or(0))
            } else {
                HashTable::with_capacity_mixed(size)
            };
            out.insert(start, item.clone());
            for _ in 1..n {
                out.push(item.clone()).map_err(|_| cannot_add_element())?;
            }
            Ok(ZArray::from_table(out))
        }
    }
}

/// `array_fill_keys(array $keys, mixed $value): array`.
pub fn array_fill_keys<C: RuntimeContext + ?Sized>(
    ctx: &mut C,
    keys: &HashTable,
    value: &Value,
) -> RtResult<ZArray> {
    let mut out = HashTable::with_capacity(keys.len());
    for k in keys.values() {
        let key = match k.kind() {
            Kind::Int(i) => ArrayKey::Int(*i),
            Kind::Str(s) => ArrayKey::from_zstr(s),
            _ => match deref(k).into_owned() {
                Owned::Int(i) => ArrayKey::Int(i),
                k => ArrayKey::from_zstr(&Value::from(k).to_zstr(ctx)?),
            },
        };
        let _ = out.add(key, copy_elem(value));
    }
    Ok(ZArray::from_table(out))
}

/// `array_pad(array $array, int $length, mixed $value): array`.
pub fn array_pad(array: &ZArray, length: i64, value: &Value) -> RtResult<ZArray> {
    let max = i64::from(HT_MAX_SIZE);
    if !(-max..=max).contains(&length) {
        return Err(arg_value_error(
            "array_pad",
            2,
            Some("length"),
            "must not exceed the maximum allowed array size",
        ));
    }
    let input_size = i64::try_from(array.len()).unwrap_or(i64::MAX);
    let abs = length.abs();
    if input_size >= abs {
        return Ok(array.clone());
    }
    let pads = abs - input_size;
    let size = usize::try_from(abs).unwrap_or(0);
    // A list padded at either end is a list, filled to size.
    if array.is_packed() {
        if array.is_without_holes() && !value.is_reference() {
            return Ok(array.pad_packed(size, length < 0, value));
        }
        let pads = usize::try_from(pads).unwrap_or(0);
        let pad = move || std::iter::repeat_with(move || clone_val(value)).take(pads);
        let elems = array.values().map(clone_val);
        return Ok(if length < 0 {
            ZArray::from_list_sized(size, pad().chain(elems))
        } else {
            ZArray::from_list_sized(size, elems.chain(pad()))
        });
    }
    let mut out = HashTable::with_capacity(size);
    let pad = |out: &mut HashTable| {
        for _ in 0..pads {
            let _ = out.push(clone_val(value));
        }
    };
    if length < 0 {
        pad(&mut out);
    }
    let packed = array.is_packed();
    for (k, v) in array {
        match k.kind() {
            KeyRef::Str(s) if !packed => {
                let _ = out.add(ArrayKey::Str(s.clone()), v.clone());
            }
            _ => {
                let _ = out.push(v.clone());
            }
        }
    }
    if length > 0 {
        pad(&mut out);
    }
    Ok(ZArray::from_table(out))
}

/// `array_reverse(array $array, bool $preserve_keys = false): array`.
#[must_use]
pub fn array_reverse(array: &HashTable, preserve_keys: bool) -> ZArray {
    // A new array even of nothing (`array_init_size`), given a list block
    // after a list whose keys are not kept (`zend_hash_real_init_packed`).
    if array.is_empty() {
        let mut t = HashTable::new();
        if array.is_packed_initialized() && !preserve_keys {
            t.real_init_packed();
        }
        return ZArray::from_table(t);
    }
    let packed = array.is_packed();
    // A list without its keys kept gives a list, filled to size.
    if packed && !preserve_keys {
        if array.is_without_holes() {
            return array.reverse_packed();
        }
        return ZArray::from_list_sized(array.len(), array.values().rev().map(copy_elem));
    }
    let mut out = HashTable::with_capacity(array.len());
    for (k, v) in array.iter().rev() {
        match k.kind() {
            KeyRef::Str(_) if !packed => add_new(&mut out, k, copy_elem(v)),
            KeyRef::Int(_) if preserve_keys => add_new(&mut out, k, copy_elem(v)),
            _ => {
                let _ = out.push(copy_elem(v));
            }
        }
    }
    ZArray::from_table(out)
}

/// Computes `(skip, take)` bounds for `array_slice(len, offset, length)`,
/// matching PHP's clamping semantics (`(0, 0)` when the result is empty).
#[inline]
#[must_use]
pub fn slice_bounds(len: usize, offset: i64, length: Option<i64>) -> (usize, usize) {
    let num_in = i64::try_from(len).unwrap_or(i64::MAX);
    let mut length = length.unwrap_or(num_in);
    let mut offset = offset;
    if offset > num_in {
        return (0, 0);
    } else if offset < 0 {
        offset += num_in;
        if offset < 0 {
            offset = 0;
        }
    }
    if length < 0 {
        length += num_in - offset;
    } else if offset.unsigned_abs().saturating_add(length.unsigned_abs()) > num_in.unsigned_abs() {
        length = num_in - offset;
    }
    if length <= 0 {
        return (0, 0);
    }
    let skip = usize::try_from(offset).unwrap_or(0);
    let take = usize::try_from(length)
        .unwrap_or(usize::MAX)
        .min(len.saturating_sub(skip));
    (skip, take)
}

/// `array_slice(array $array, int $offset, ?int $length = null, bool $preserve_keys = false): array`.
#[must_use]
pub fn array_slice(
    array: &HashTable,
    offset: i64,
    length: Option<i64>,
    preserve_keys: bool,
) -> ZArray {
    let (skip, take) = slice_bounds(array.len(), offset, length);
    if take == 0 {
        return ZArray::new();
    }
    let packed = array.is_packed();
    let list = packed && (!preserve_keys || (skip == 0 && array.is_without_holes()));
    // `ZEND_HASH_FILL_PACKED` of a packed source: the list built to size.
    if list {
        // A list without holes: element `n` is at position `n`, so the
        // slice is read from position `offset` on (`ZEND_HASH_PACKED_FOREACH`
        // from `pos`), not reached by walking the elements before it.
        if array.is_without_holes() {
            let end = skip.saturating_add(take).min(array.len());
            return array.slice_packed(skip, end.saturating_sub(skip));
        }
        return ZArray::from_list_sized(take, array.values().skip(skip).take(take).map(copy_elem));
    }
    // `array_init_size`: a list or a hash by its first key, whatever the
    // array itself is.
    let mut out = HashTable::with_capacity(take);
    for (k, v) in array.iter().skip(skip).take(take) {
        match k.kind() {
            KeyRef::Str(_) => add_new(&mut out, k, copy_elem(v)),
            KeyRef::Int(_) if preserve_keys => add_new(&mut out, k, copy_elem(v)),
            KeyRef::Int(_) => {
                let _ = out.push(copy_elem(v));
            }
        }
    }
    ZArray::from_table(out)
}

/// `array_chunk(array $array, int $length, bool $preserve_keys = false): array`.
pub fn array_chunk(array: &HashTable, length: i64, preserve_keys: bool) -> RtResult<ZArray> {
    if length < 1 {
        return Err(arg_value_error(
            "array_chunk",
            2,
            Some("length"),
            "must be greater than 0",
        ));
    }
    if array.is_empty() {
        return Ok(ZArray::new());
    }
    let size = usize::try_from(length)
        .unwrap_or(usize::MAX)
        .min(array.len());
    // Chunks that are lists: each built to size from the values.
    if !preserve_keys {
        let chunks = array.len().div_ceil(size);
        let mut values = array.values();
        let mut left = array.len();
        return Ok(ZArray::from_list_sized(
            chunks,
            (0..chunks).map(|_| {
                let n = left.min(size);
                left -= n;
                Value::Array(ZArray::from_list_sized(
                    n,
                    values.by_ref().take(n).map(copy_elem),
                ))
            }),
        ));
    }
    let mut out = HashTable::with_capacity(array.len().div_ceil(size));
    let mut chunk = HashTable::with_capacity(size);
    for (k, v) in array {
        let _ = chunk.add(k.clone(), copy_elem(v));
        if chunk.len() == size {
            let full = std::mem::replace(&mut chunk, HashTable::with_capacity(size));
            let _ = out.push(Value::Array(ZArray::from_table(full)));
        }
    }
    if !chunk.is_empty() {
        let _ = out.push(Value::Array(ZArray::from_table(chunk)));
    }
    Ok(ZArray::from_table(out))
}

/// `array_combine(array $keys, array $values): array`.
pub fn array_combine<C: RuntimeContext + ?Sized>(
    ctx: &mut C,
    keys: &HashTable,
    values: &HashTable,
) -> RtResult<ZArray> {
    if keys.len() != values.len() {
        return Err(arg_value_error(
            "array_combine",
            1,
            Some("keys"),
            "and argument #2 ($values) must have the same number of elements",
        ));
    }
    if keys.is_empty() {
        return Ok(ZArray::new());
    }
    // `array_init_size`: a list or a hash by its first key.
    let mut out = HashTable::with_capacity(keys.len());
    for (k, v) in keys.values().zip(values.values()) {
        let key = match k.kind() {
            Kind::Int(i) => ArrayKey::Int(*i),
            Kind::Str(s) => ArrayKey::from_zstr(s),
            _ => ArrayKey::from_zstr(&k.to_zstr(ctx)?),
        };
        out.insert(key, copy_elem(v));
    }
    Ok(ZArray::from_table(out))
}

/// The `$column_key` / `$index_key` argument of `array_column`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ColumnKey {
    /// An integer key.
    Int(i64),
    /// A string key (kept verbatim for object property names; numeric
    /// strings address integer keys of arrays).
    Str(ZStr),
}

impl ColumnKey {
    /// Converts an `int|string` argument value.
    #[must_use]
    pub fn from_value(v: &Value) -> Option<Self> {
        match v.kind() {
            Kind::Int(i) => Some(ColumnKey::Int(*i)),
            Kind::Str(s) => Some(ColumnKey::Str(s.clone())),
            Kind::Reference(r) => Self::from_value(&r.get()),
            _ => None,
        }
    }

    fn array_key(&self) -> ArrayKey {
        match self {
            ColumnKey::Int(i) => ArrayKey::Int(*i),
            ColumnKey::Str(s) => ArrayKey::from_zstr(s),
        }
    }

    fn prop_name(&self) -> ZStr {
        match self {
            ColumnKey::Int(i) => ZStr::from(i.to_string()),
            ColumnKey::Str(s) => s.clone(),
        }
    }
}

/// `array_column_fetch_prop`.
///
/// `ak` is `key`'s array key, made once for all rows.
fn column_fetch<C: ArrayContext + ?Sized>(
    ctx: &mut C,
    data: &Value,
    key: &ColumnKey,
    ak: &ArrayKey,
) -> RtResult<Option<Value>> {
    match data.kind() {
        Kind::Object(o) => Ok(ctx.column_property(o, &key.prop_name())?.map(|v| deref(&v))),
        Kind::Array(a) => Ok(a.get(ak).map(deref)),
        _ => Ok(None),
    }
}

/// Fast-path `array_column($input, $column_key)` when `index_key` is omitted
/// and every row is a plain array (returns `None` on object/reference rows so
/// callers fall back to full `array_column`).
#[must_use]
pub fn array_column_plain(input: &HashTable, column: Option<&ArrayKey>) -> Option<ZArray> {
    if input.is_empty() {
        return Some(ZArray::new());
    }
    // `array_init_size` + `zend_hash_real_init_packed` (php-src master):
    // a list block even when no row has the column.
    let mut out = HashTable::with_capacity(input.len());
    out.real_init_packed();
    for data in input.values() {
        match data.kind() {
            Kind::Array(row) => match column {
                None => {
                    out.push(Value::Array(row.clone())).ok()?;
                }
                Some(ak) => {
                    if let Some(v) = row.get(ak) {
                        out.push(copy_elem(v)).ok()?;
                    }
                }
            },
            Kind::Object(_) | Kind::Reference(_) => return None,
            _ => {
                if column.is_none() {
                    out.push(data.clone()).ok()?;
                }
            }
        }
    }
    Some(ZArray::from_table(out))
}

/// `array_column(array $array, int|string|null $column_key, int|string|null $index_key = null): array`.
pub fn array_column<C: ArrayContext + ?Sized>(
    ctx: &mut C,
    input: &HashTable,
    column: Option<&ColumnKey>,
    index: Option<&ColumnKey>,
) -> RtResult<ZArray> {
    if input.is_empty() {
        return Ok(ZArray::new());
    }
    // `array_init_size` + `zend_hash_real_init_packed` (php-src master).
    let mut out = HashTable::with_capacity(input.len());
    out.real_init_packed();
    // The keys are made once, and each row is read in place (a reference
    // to it is dereferenced): no copy of either per row.
    let column = column.map(|c| (c, c.array_key()));
    let index = index.map(|i| (i, i.array_key()));
    for data in input.values() {
        let held;
        let data = match data.kind() {
            Kind::Reference(r) => {
                held = r.get();
                &held
            }
            _ => data,
        };
        let colval = match &column {
            None => data.clone(),
            Some((c, ak)) => match column_fetch(ctx, data, c, ak)? {
                Some(v) => v,
                None => continue,
            },
        };
        let keyval = match &index {
            None => None,
            Some((i, ak)) => column_fetch(ctx, data, i, ak)?,
        };
        match keyval {
            Some(k) => {
                let Some(key) = k.to_array_key(ctx)? else {
                    return Err(RuntimeError::TypeError(format!(
                        "Cannot access offset of type {} on array",
                        k.type_name()
                    )));
                };
                out.insert(key, colval);
            }
            None => {
                out.push(colval).map_err(|_| cannot_add_element())?;
            }
        }
    }
    Ok(ZArray::from_table(out))
}

// ---------------------------------------------------------------------------
// array_sum / array_product
// ---------------------------------------------------------------------------

fn binop_step<C: RuntimeContext + ?Sized>(
    ctx: &mut C,
    func: &str,
    op_name: &str,
    acc: &mut Value,
    entry: &Value,
    op: fn(&Value, &Value, &mut C) -> RtResult<Value>,
) -> RtResult<()> {
    if let Kind::Object(o) = entry.kind() {
        match ctx.cast_object(o, CastTarget::Number)? {
            Some(dst) if matches!(dst.ty(), php_runtime::ty::LONG | php_runtime::ty::DOUBLE) => {
                *acc = op(acc, &dst, ctx)?;
            }
            _ => warn(
                ctx,
                func,
                &format!("{op_name} is not supported on type {}", entry.type_name()),
            )?,
        }
        return Ok(());
    }
    if let Ok(v) = op(acc, entry, ctx) {
        *acc = v;
        return Ok(());
    }
    // The operation threw (and PHP clears the exception): resources and
    // strings keep their pre-8.3 integer behaviour, then warn.
    match entry.kind() {
        Kind::Resource(r) => *acc = op(acc, &Value::Int(r.handle()), ctx)?,
        Kind::Str(_) => *acc = op(acc, &Value::Int(0), ctx)?,
        _ => {}
    }
    warn(
        ctx,
        func,
        &format!("{op_name} is not supported on type {}", entry.type_name()),
    )
}

fn binop_rest<'a, C: RuntimeContext + ?Sized>(
    ctx: &mut C,
    func: &str,
    op_name: &str,
    mut acc: Value,
    first: &'a Value,
    rest: impl Iterator<Item = &'a Value>,
    op: fn(&Value, &Value, &mut C) -> RtResult<Value>,
) -> RtResult<Value> {
    binop_step(ctx, func, op_name, &mut acc, first, op)?;
    for entry in rest {
        binop_step(ctx, func, op_name, &mut acc, entry, op)?;
    }
    Ok(acc)
}

fn add_op<C: RuntimeContext + ?Sized>(a: &Value, b: &Value, ctx: &mut C) -> RtResult<Value> {
    ops::add(a, b, ctx)
}

fn mul_op<C: RuntimeContext + ?Sized>(a: &Value, b: &Value, ctx: &mut C) -> RtResult<Value> {
    ops::mul(a, b, ctx)
}

/// `array_sum(array $array): int|float`.
pub fn array_sum<C: RuntimeContext + ?Sized>(ctx: &mut C, input: &HashTable) -> RtResult<Value> {
    let mut int_acc: i64 = 0;
    let mut float_acc: f64 = 0.0;
    let mut is_float = false;
    let mut iter = input.values();
    while let Some(entry) = iter.next() {
        match entry.kind() {
            Kind::Int(n) => {
                if is_float {
                    #[allow(clippy::cast_precision_loss)]
                    {
                        float_acc += *n as f64;
                    }
                } else if let Some(s) = int_acc.checked_add(*n) {
                    int_acc = s;
                } else {
                    #[allow(clippy::cast_precision_loss)]
                    {
                        float_acc = int_acc as f64 + *n as f64;
                    }
                    is_float = true;
                }
            }
            Kind::Float(f) => {
                if is_float {
                    float_acc += *f;
                } else {
                    #[allow(clippy::cast_precision_loss)]
                    {
                        float_acc = int_acc as f64 + *f;
                    }
                    is_float = true;
                }
            }
            _ => {
                let acc = if is_float {
                    Value::Float(float_acc)
                } else {
                    Value::Int(int_acc)
                };
                return binop_rest(ctx, "array_sum", "Addition", acc, entry, iter, add_op::<C>);
            }
        }
    }
    Ok(if is_float {
        Value::Float(float_acc)
    } else {
        Value::Int(int_acc)
    })
}

/// `array_product(array $array): int|float`.
pub fn array_product<C: RuntimeContext + ?Sized>(
    ctx: &mut C,
    input: &HashTable,
) -> RtResult<Value> {
    let mut int_acc: i64 = 1;
    let mut float_acc: f64 = 1.0;
    let mut is_float = false;
    let mut iter = input.values();
    while let Some(entry) = iter.next() {
        match entry.kind() {
            Kind::Int(n) => {
                if is_float {
                    #[allow(clippy::cast_precision_loss)]
                    {
                        float_acc *= *n as f64;
                    }
                } else if let Some(p) = int_acc.checked_mul(*n) {
                    int_acc = p;
                } else {
                    #[allow(clippy::cast_precision_loss)]
                    {
                        float_acc = int_acc as f64 * *n as f64;
                    }
                    is_float = true;
                }
            }
            Kind::Float(f) => {
                if is_float {
                    float_acc *= *f;
                } else {
                    #[allow(clippy::cast_precision_loss)]
                    {
                        float_acc = int_acc as f64 * *f;
                    }
                    is_float = true;
                }
            }
            _ => {
                let acc = if is_float {
                    Value::Float(float_acc)
                } else {
                    Value::Int(int_acc)
                };
                return binop_rest(
                    ctx,
                    "array_product",
                    "Multiplication",
                    acc,
                    entry,
                    iter,
                    mul_op::<C>,
                );
            }
        }
    }
    Ok(if is_float {
        Value::Float(float_acc)
    } else {
        Value::Int(int_acc)
    })
}

#[cfg(test)]
mod search_tests {
    use super::{array_search, in_array};
    use php_runtime::{CollectingContext, HashTable, PhpRef, Value, ZStr};

    fn s(v: &str) -> Value {
        Value::Str(ZStr::from(v))
    }

    /// Oracle (`php -n`): `$x = 2; $a = [1, 'k' => &$x, "2", 2.0, "a"];`
    /// then `json_encode([in_array(2,$a,true), array_search(2,$a,true),
    /// array_search("2",$a,true), array_search(2.0,$a,true),
    /// array_search("1",$a), array_search("a",$a,true), array_search(3,$a),
    /// in_array("x",[0]), in_array(0,["x"]), array_search(2,[1,"2"]),
    /// array_search("b",["a","b"],true), array_search(1,["1"],true)])` is
    /// `[true,"k",1,2,0,3,false,false,false,1,1,false]`.
    #[test]
    fn search_matches_oracle_including_references() {
        let mut ctx = CollectingContext::new();
        let mut a = HashTable::new();
        a.insert(0_i64, Value::Int(1));
        a.insert("k", Value::Reference(PhpRef::new(Value::Int(2))));
        a.insert(1_i64, s("2"));
        a.insert(2_i64, Value::Float(2.0));
        a.insert(3_i64, s("a"));
        let list = |vals: Vec<Value>| {
            let mut h = HashTable::new();
            for v in vals {
                let _ = h.push(v);
            }
            h
        };
        let mut search = |n: Value, h: &HashTable, strict: bool| {
            array_search(&mut ctx, &n, h, strict).unwrap_or(Value::Null)
        };
        assert!(
            matches!(search(Value::Int(2), &a, true).kind(), php_runtime::Kind::Str(k) if k.as_bytes() == b"k")
        );
        assert!(matches!(
            search(s("2"), &a, true).kind(),
            php_runtime::Kind::Int(1)
        ));
        assert!(matches!(
            search(Value::Float(2.0), &a, true).kind(),
            php_runtime::Kind::Int(2)
        ));
        assert!(matches!(
            search(s("1"), &a, false).kind(),
            php_runtime::Kind::Int(0)
        ));
        assert!(matches!(
            search(s("a"), &a, true).kind(),
            php_runtime::Kind::Int(3)
        ));
        assert!(matches!(
            search(Value::Int(3), &a, false).kind(),
            php_runtime::Kind::Bool(false)
        ));
        assert!(matches!(
            search(Value::Int(2), &list(vec![Value::Int(1), s("2")]), false).kind(),
            php_runtime::Kind::Int(1)
        ));
        assert!(matches!(
            search(s("b"), &list(vec![s("a"), s("b")]), true).kind(),
            php_runtime::Kind::Int(1)
        ));
        assert!(matches!(
            search(Value::Int(1), &list(vec![s("1")]), true).kind(),
            php_runtime::Kind::Bool(false)
        ));
        let mut ctx = CollectingContext::new();
        assert_eq!(
            in_array(&mut ctx, &Value::Int(2), &a, true).ok(),
            Some(true)
        );
        assert_eq!(
            in_array(&mut ctx, &s("x"), &list(vec![Value::Int(0)]), false).ok(),
            Some(false)
        );
        assert_eq!(
            in_array(&mut ctx, &Value::Int(0), &list(vec![s("x")]), false).ok(),
            Some(false)
        );
    }
}

#[cfg(test)]
mod array_keys_tests {
    use super::{array_keys, array_keys_plain};
    use php_runtime::{CollectingContext, HashTable, Kind, PhpRef, Value, ZArray, ZStr};

    fn s(v: &str) -> Value {
        Value::Str(ZStr::from(v))
    }

    fn keys(a: &ZArray) -> Vec<String> {
        a.values()
            .map(|v| match v.kind() {
                Kind::Int(i) => i.to_string(),
                Kind::Str(z) => String::from_utf8_lossy(z.as_bytes()).into_owned(),
                _ => panic!("a key is an int or a string"),
            })
            .collect()
    }

    /// Oracle (`/usr/bin/php8.5`): `$a = [1, "1", "01", "1e0", " 1", "a",
    /// null, true, false, 1.0, 0, "", "abc", [1], 'k' => 2, "x" => "2",
    /// 9 => "0"];` then `array_keys($a, $n, $strict)`.
    #[test]
    fn plain_matches_php_and_the_full_call() {
        let mut t = HashTable::new();
        for v in [
            Value::Int(1),
            s("1"),
            s("01"),
            s("1e0"),
            s(" 1"),
            s("a"),
            Value::Null,
            Value::Bool(true),
            Value::Bool(false),
            Value::Float(1.0),
            Value::Int(0),
            s(""),
            s("abc"),
        ] {
            let _ = t.push(v);
        }
        let mut inner = HashTable::new();
        let _ = inner.push(Value::Int(1));
        let _ = t.push(Value::Array(ZArray::from_table(inner)));
        t.lookup(ZStr::from("k")).set(Value::Int(2));
        t.lookup(ZStr::from("x")).set(s("2"));
        t.lookup(9).set(s("0"));
        let cases: [(Value, bool, &str); 16] = [
            (Value::Int(1), false, "0 1 2 3 4 7"),
            (Value::Int(1), true, "0"),
            (s("1"), false, "0 1 2 3 4 7"),
            (s("1"), true, "1"),
            (s("a"), false, "5 7"),
            (s("a"), true, "5"),
            (Value::Int(0), false, "6 8 9 10"),
            (Value::Int(0), true, "10"),
            (s(""), false, "6 8 11"),
            (s(""), true, "11"),
            (s("abc"), false, "7 12"),
            (s("abc"), true, "12"),
            (Value::Int(2), false, "7 k x"),
            (Value::Int(2), true, "k"),
            (s("0"), false, "8 9 10"),
            (s("0"), true, "9"),
        ];
        for (n, strict, want) in cases {
            let plain = array_keys_plain(&t, &n, strict).expect("no object or reference");
            assert_eq!(keys(&plain).join(" "), want, "{n:?} {strict}");
            let mut ctx = CollectingContext::new();
            let full = array_keys(&mut ctx, &t, Some(&n), strict).unwrap();
            assert_eq!(keys(&plain), keys(&full));
        }
        // Other filters, and members whose comparison could act, are the
        // full call's.
        assert!(array_keys_plain(&t, &Value::Float(1.0), false).is_none());
        let mut r = HashTable::new();
        let _ = r.push(Value::Reference(PhpRef::new(Value::Int(1))));
        assert!(array_keys_plain(&r, &Value::Int(1), true).is_none());
    }
}
