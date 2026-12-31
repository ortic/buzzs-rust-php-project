// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! The native handlers: argument unpacking, `Z_PARAM_FUNC`-style callback
//! checks and the call into php-stdarr.
//!
//! Every handler has the [`php_vm::ext::NativeFn`] signature, so handlers
//! that cannot fail still return `VmResult`.
#![allow(clippy::unnecessary_wraps)]

use crate::bridge::{by_ref, callback, check_callable, rest, rt, with_rng};
use crate::memory;
use crate::objptr;
use crate::stack;
use crate::symtab::{Snapshot, ZendSymbols};
use php_runtime::{Kind, KindMut, Owned};
use php_runtime::{PhpRef, Value, ZArray, ZStr};
use php_stdarr as sa;
use php_vm::ext::{Args, VmResult};
use php_vm::Vm;

/// Integer argument `n`, or `default` when it was not passed.
fn int_or(a: &Args, n: usize, default: i64) -> i64 {
    if a.has(n) {
        a.int(n)
    } else {
        default
    }
}

/// Whether the running native function was called directly from PHP code
/// (not through `call_user_func()` or another native function).
fn called_from_code(vm: &Vm) -> bool {
    vm.called_directly_from_user_code()
}

// ---------------------------------------------------------------------
// count, search, keys/values
// ---------------------------------------------------------------------

pub fn count(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let v = a.at(0);
    if a.int(1) == sa::COUNT_RECURSIVE {
        // php_count_recursive() recurses once per level below the top.
        stack::check_depth(vm, |cap| {
            stack::nesting_depth(&v, cap + 1).saturating_sub(1)
        })?;
    }
    let r = sa::basic::count(vm, a.func_name_str(), &v, a.int(1));
    Ok(Value::Int(rt(vm, r)?))
}

// `Z_PARAM_ZVAL` + `Z_PARAM_ARRAY` read the needle and the table in
// place: no copy of either per call.
pub fn in_array(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let (n, h) = (a.at_ref(0), a.array_ref(1));
    let r = sa::basic::in_array(vm, &n, &h, a.bool(2));
    Ok(Value::Bool(rt(vm, r)?))
}

pub fn array_search(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let (n, h) = (a.at_ref(0), a.array_ref(1));
    let r = sa::basic::array_search(vm, &n, &h, a.bool(2));
    rt(vm, r)
}

pub fn array_keys(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    if a.has(2) && !a.has(1) {
        return Err(vm.throw(
            "ArgumentCountError",
            "array_keys(): Argument #2 ($filter_value) must be passed explicitly, because the default value is not known",
        ));
    }
    // The table and the filter read in place (`Z_PARAM_ARRAY` and
    // `Z_PARAM_ZVAL` take no reference): copying them out cost two
    // out-of-line clones and their drops on every call.
    let h = a.array_ref(0);
    let f = if a.has(1) { Some(a.at_ref(1)) } else { None };
    let r = sa::basic::array_keys(vm, &h, f.as_deref(), a.bool(2));
    Ok(Value::Array(rt(vm, r)?))
}

pub fn array_values(_vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    Ok(Value::Array(sa::basic::array_values(&a.array_ref(0))))
}

pub fn array_count_values(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let h = a.array_ref(0);
    let r = sa::basic::array_count_values(vm, &h);
    Ok(Value::Array(rt(vm, r)?))
}

pub fn array_flip(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let h = a.array_ref(0);
    let r = sa::basic::array_flip(vm, &h);
    Ok(Value::Array(rt(vm, r)?))
}

pub fn array_change_key_case(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let h = a.array_ref(0);
    let r = sa::basic::array_change_key_case(&h, int_or(a, 1, sa::CASE_LOWER));
    Ok(Value::Array(rt(vm, r)?))
}

pub fn array_key_first(_vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    Ok(sa::basic::array_key_first(&a.array(0)))
}

pub fn array_key_last(_vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    Ok(sa::basic::array_key_last(&a.array(0)))
}

pub fn array_first(_vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    Ok(sa::basic::array_first(&a.array(0)))
}

pub fn array_last(_vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    Ok(sa::basic::array_last(&a.array(0)))
}

pub fn array_is_list(_vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    Ok(Value::Bool(sa::basic::array_is_list(&a.array(0))))
}

pub fn array_key_exists(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let (key, h) = (a.at_ref(0), a.array_ref(1));
    // (A call by its global name with two positional arguments is compiled
    // to the ZEND_ARRAY_KEY_EXISTS opcode, whose error for an illegal key
    // differs; every call that reaches the function, namespaced, named,
    // spread or dynamic, reports the function's.)
    let f = a.func_name_str();
    let r = sa::basic::array_key_exists(vm, f, &key, &h);
    Ok(Value::Bool(rt(vm, r)?))
}

// ---------------------------------------------------------------------
// construction / slicing
// ---------------------------------------------------------------------

pub fn array_fill(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let (start, num) = (a.int(0), a.int(1));
    if num > 0 && num <= i64::from(i32::MAX) && start <= i64::MAX - num + 1 {
        // `array_finit_size_packed` / `array_finit_size_mixed`.
        if (0..num).contains(&start) {
            let size = start.unsigned_abs() + num.unsigned_abs();
            memory::check_table(vm, size)?;
            if !memory::reserve(memory::packed_data(size)) {
                return Ok(Value::Null);
            }
        } else {
            memory::check_table(vm, num.unsigned_abs())?;
            if !memory::reserve(memory::hash_data(num.unsigned_abs())) {
                return Ok(Value::Null);
            }
        }
    }
    let r = sa::basic::array_fill(start, num, &a.at_ref(2));
    Ok(Value::Array(rt(vm, r)?))
}

pub fn array_fill_keys(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let (k, v) = (a.array_ref(0), a.at_ref(1));
    let r = sa::basic::array_fill_keys(vm, &k, &v);
    Ok(Value::Array(rt(vm, r)?))
}

pub fn array_pad(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let (h, len) = (a.array_ref(0), a.int(1));
    let n = len.unsigned_abs();
    if n > h.len() as u64 && n <= memory::HT_MAX_SIZE {
        // C's array_init_size(pad_size_abs) sets the table up at its first
        // insert: a string key (the input's first, padding on the right)
        // makes it a hash of that size, a next-index insert a packed one.
        let hash = len > 0
            && !h.is_packed()
            && (&*h)
                .into_iter()
                .next()
                .is_some_and(|(k, _)| matches!(k.kind(), php_runtime::KeyRef::Str(_)));
        let data = if hash {
            memory::hash_data(n)
        } else {
            memory::packed_data(n)
        };
        if !memory::reserve(data) {
            return Ok(Value::Null);
        }
    }
    let r = sa::basic::array_pad(&h, len, &a.at_ref(2));
    Ok(Value::Array(rt(vm, r)?))
}

pub fn array_reverse(_vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    Ok(Value::Array(sa::basic::array_reverse(
        &a.array_ref(0),
        a.bool(1),
    )))
}

pub fn array_slice(_vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    // Read in place (`Z_PARAM_ARRAY`, `Z_PARAM_LONG_OR_NULL`): no copy of
    // the array or of the length.
    let len = a.opt_int(2);
    Ok(Value::Array(sa::basic::array_slice(
        &a.array_ref(0),
        a.int(1),
        len,
        a.bool(3),
    )))
}

pub fn array_chunk(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let (h, size) = (a.array_ref(0), a.int(1));
    if size >= 1 && !h.is_empty() {
        let (len, size) = (h.len() as u64, size.unsigned_abs());
        if !memory::reserve_nested(len.div_ceil(size), size.min(len)) {
            return Ok(Value::Null);
        }
    }
    let r = sa::basic::array_chunk(&h, size, a.bool(2));
    Ok(Value::Array(rt(vm, r)?))
}

pub fn array_combine(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let (k, v) = (a.array_ref(0), a.array_ref(1));
    let r = sa::basic::array_combine(vm, &k, &v);
    Ok(Value::Array(rt(vm, r)?))
}

fn column_key(v: Option<Value>) -> Option<sa::basic::ColumnKey> {
    match v?.into_owned() {
        Owned::Int(i) => Some(sa::basic::ColumnKey::Int(i)),
        Owned::Str(s) => Some(sa::basic::ColumnKey::Str(s)),
        _ => None,
    }
}

pub fn array_column(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let h = a.array_ref(0);
    let c = column_key(a.opt(1));
    let idx = column_key(a.opt(2));
    let r = sa::basic::array_column(vm, &h, c.as_ref(), idx.as_ref());
    Ok(Value::Array(rt(vm, r)?))
}

pub fn array_sum(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let h = a.array_ref(0);
    let r = sa::basic::array_sum(vm, &h);
    rt(vm, r)
}

pub fn array_product(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let h = a.array_ref(0);
    let r = sa::basic::array_product(vm, &h);
    rt(vm, r)
}

pub fn min(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    // `ZEND_FRAMELESS_ICALL_2`'s form compares its two arguments in place
    // (ties give the second); every other call keeps the first of equal values.
    let r = if a.values.len() == 2 && vm.in_frameless_icall(a) {
        sa::basic::min2(vm, &a.at_ref(0), &a.at_ref(1))
    } else if a.values.iter().any(Value::is_reference) {
        sa::basic::min(vm, &rest(a, 0))
    } else {
        // The arguments as they are: no copy into a vector.
        sa::basic::min(vm, &a.values)
    };
    rt(vm, r)
}

pub fn max(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    // `ZEND_FRAMELESS_ICALL_2`'s form compares its two arguments in place
    // (ties give the second); every other call keeps the first of equal values.
    let r = if a.values.len() == 2 && vm.in_frameless_icall(a) {
        sa::basic::max2(vm, &a.at_ref(0), &a.at_ref(1))
    } else if a.values.iter().any(Value::is_reference) {
        sa::basic::max(vm, &rest(a, 0))
    } else {
        // The arguments as they are: no copy into a vector.
        sa::basic::max(vm, &a.values)
    };
    rt(vm, r)
}

pub fn clamp(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let r = sa::basic::clamp(vm, &a.at(0), &a.at(1), &a.at(2));
    rt(vm, r)
}

/// The number of elements of a numeric `range()`, if cheaply known.
#[allow(clippy::cast_precision_loss)]
fn range_len(start: &Value, end: &Value, step: Option<&Value>) -> Option<f64> {
    let num = |v: &Value| match v.kind() {
        Kind::Int(i) => Some(*i as f64),
        Kind::Float(f) => Some(*f),
        _ => None,
    };
    let step = step.map_or(Some(1.0), num)?.abs();
    let span = (num(end)? - num(start)?).abs();
    (step > 0.0 && span.is_finite()).then(|| (span / step).floor() + 1.0)
}

pub fn range(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    // Two ints and the default step: read in place, nothing cloned.
    let ints = (
        a.values.first().and_then(Value::as_int),
        a.values.get(1).and_then(Value::as_int),
    );
    if let ((Some(s), Some(e)), false) = (ints, a.has(2)) {
        let n = (i128::from(e) - i128::from(s)).unsigned_abs() + 1;
        if n > 1024
            && n < u128::from(memory::HT_MAX_SIZE)
            && !memory::reserve(memory::packed_data(u64::try_from(n).unwrap_or(u64::MAX)))
        {
            return Ok(Value::Null);
        }
        let r = sa::range::range_ints(s, e);
        return Ok(Value::Array(rt(vm, r)?));
    }
    let (s, e) = (a.at(0), a.at(1));
    let st = a.get(2);
    if let Some(n) = range_len(&s, &e, st.as_ref()) {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let n = n as u64;
        if n > 1024 && n < memory::HT_MAX_SIZE && !memory::reserve(memory::packed_data(n)) {
            return Ok(Value::Null);
        }
    }
    let r = sa::range::range(vm, &s, &e, st.as_ref());
    Ok(Value::Array(rt(vm, r)?))
}

// ---------------------------------------------------------------------
// sorting
// ---------------------------------------------------------------------

/// [`php_vm::gc::sorted_array`] of the array a sort left in `arr`.
fn sorted(arr: &PhpRef) {
    if let Some(v) = arr.try_borrow() {
        if let Kind::Array(a) = v.kind() {
            php_vm::gc::sorted_array(a);
        }
    }
}

macro_rules! sort_fn {
    ($name:ident, $f:path) => {
        pub fn $name(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
            let arr = by_ref(a, 0);
            let r = $f(vm, &arr, int_or(a, 1, sa::SORT_REGULAR));
            sorted(&arr);
            rt(vm, r)?;
            Ok(Value::Bool(true))
        }
    };
}
sort_fn!(sort, sa::sort::sort);
sort_fn!(rsort, sa::sort::rsort);
sort_fn!(asort, sa::sort::asort);
sort_fn!(arsort, sa::sort::arsort);
sort_fn!(ksort, sa::sort::ksort);
sort_fn!(krsort, sa::sort::krsort);

pub fn natsort(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let arr = by_ref(a, 0);
    let r = sa::sort::natsort(vm, &arr);
    sorted(&arr);
    rt(vm, r)?;
    Ok(Value::Bool(true))
}

pub fn natcasesort(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let arr = by_ref(a, 0);
    let r = sa::sort::natcasesort(vm, &arr);
    sorted(&arr);
    rt(vm, r)?;
    Ok(Value::Bool(true))
}

/// The by-reference `array` (or `array|object`) parameter type check, which
/// PHP's zpp performs before validating the callback that follows it.
fn check_array_arg(vm: &mut Vm, a: &Args, allow_object: bool) -> VmResult<()> {
    let v = a.at(0);
    if matches!(v.kind(), Kind::Array(_)) || (allow_object && matches!(v.kind(), Kind::Object(_))) {
        return Ok(());
    }
    let msg = format!(
        "{}(): Argument #1 ($array) must be of type array, {} given",
        a.func_name(),
        v.value_name()
    );
    Err(vm.throw("TypeError", &msg))
}

macro_rules! usort_fn {
    ($name:ident, $f:path) => {
        pub fn $name(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
            check_array_arg(vm, a, false)?;
            let cb = a.at(1);
            check_callable(vm, a, 2, true, false, &cb)?;
            let arr = by_ref(a, 0);
            let mut cb = callback(vm, cb)?;
            let r = $f(vm, &arr, &mut cb);
            sorted(&arr);
            rt(vm, r)?;
            Ok(Value::Bool(true))
        }
    };
}
usort_fn!(usort, sa::sort::usort);
usort_fn!(uasort, sa::sort::uasort);
usort_fn!(uksort, sa::sort::uksort);

pub fn array_multisort(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let r = sa::sort::array_multisort(vm, &a.values);
    // Each array is held while they are sorted, also one of a single element:
    // letting go of it makes it a possible root.
    for v in &a.values {
        if let Kind::Reference(arr) = v.kind() {
            if let Some(a) = arr.try_borrow().as_deref().and_then(Value::as_array) {
                if !a.is_empty() && a.gc_root_mark() == 0 {
                    php_runtime::ref_roots::array_released(a);
                }
            }
        }
    }
    rt(vm, r)?;
    Ok(Value::Bool(true))
}

// ---------------------------------------------------------------------
// stack operations
// ---------------------------------------------------------------------

pub fn array_push(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let arr = by_ref(a, 0);
    let r = match a.values.len() {
        0 | 1 => sa::stack::array_push_owned(&arr, Vec::new()),
        2 => sa::stack::array_push_one(&arr, a.values[1].deref()),
        _ => {
            let rest_slice = &a.values[1..];
            if rest_slice
                .iter()
                .any(|v| matches!(v.kind(), Kind::Reference(_)))
            {
                sa::stack::array_push_owned(&arr, rest(a, 1))
            } else {
                sa::stack::array_push_plain(&arr, rest_slice)
            }
        }
    };
    Ok(Value::Int(rt(vm, r)?))
}

pub fn array_pop(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let r = sa::stack::array_pop(&by_ref(a, 0));
    rt(vm, r)
}

pub fn array_shift(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let r = sa::stack::array_shift(&by_ref(a, 0));
    rt(vm, r)
}

pub fn array_unshift(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let arr = by_ref(a, 0);
    let r = if a
        .values
        .iter()
        .skip(1)
        .any(|v| matches!(v.kind(), Kind::Reference(_)))
    {
        sa::stack::array_unshift_owned(&arr, rest(a, 1))
    } else {
        sa::stack::array_unshift_plain(&arr, a.values.get(1..).unwrap_or_default())
    };
    Ok(Value::Int(rt(vm, r)?))
}

pub fn array_splice(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    // `USED_RET()`: read before anything else can start another call.
    let used_ret = vm
        .zend_used_ret()
        .unwrap_or_else(|| vm.pending_call_dst.is_some() || !called_from_code(vm));
    let arr = by_ref(a, 0);
    let len = a.opt(2).map(|_| a.int(2));
    let offset = a.int(1);
    // `php_splice()` builds the new table before it frees the old one, so
    // a big array can exhaust `memory_limit` here.
    let in_len = match arr.borrow().kind() {
        Kind::Array(z) => z.len() as u64,
        _ => 0,
    };
    if in_len > 1024 && !memory::reserve(memory::packed_data(in_len)) {
        return Ok(Value::Null);
    }
    if used_ret {
        let rep = a.get(3);
        let r = sa::stack::array_splice(vm, &arr, offset, len, rep.as_ref());
        let removed = rt(vm, r)?;
        php_vm::gc::spliced_out(&removed);
        return Ok(Value::Array(removed));
    }
    // php_splice() without a `removed` table: the removed elements are
    // destroyed in place, and iterator positions are computed without
    // counting them (unlike the `USED_RET()` path php-stdarr implements).
    let repl = match a.get(3) {
        Some(v) => {
            let r = v.to_array(vm);
            Some(rt(vm, r)?)
        }
        None => None,
    };
    let r = sa::util::with_array(&arr, "array_splice", 1, "array", |t| {
        let length = len.unwrap_or_else(|| i64::try_from(t.len()).unwrap_or(i64::MAX));
        let removed = t.make_mut().splice(offset, length, repl.as_deref(), false);
        Ok(removed.unwrap_or_default())
    });
    let removed = rt(vm, r)?;
    // Without a used result PHP destroys the removed elements while the
    // array is being rebuilt (holding an extra reference to it), and fails
    // if a destructor modified or replaced the array meanwhile.
    let held = match arr.borrow().kind() {
        Kind::Array(z) => Some(z.clone()),
        _ => None,
    };
    drop(removed);
    vm.run_released_destructors()?;
    if let Some(held) = held {
        let same = matches!(arr.borrow().kind(), Kind::Array(z) if z.addr() == held.addr());
        if !same {
            return Err(vm.throw("Error", "Array was modified during array_splice operation"));
        }
    }
    Ok(Value::Array(ZArray::new()))
}

// ---------------------------------------------------------------------
// merge / set operations
// ---------------------------------------------------------------------

macro_rules! args_fn {
    ($name:ident, $f:path) => {
        pub fn $name(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
            // The arguments as they are when none is a reference (a
            // by-value variadic's never is): `rest` copied them into a
            // vector of their own, then released it (~120 instructions
            // of a two-array `array_merge()`).
            let r = if a
                .values
                .iter()
                .any(|v| matches!(v.kind(), Kind::Reference(_)))
            {
                let vals = rest(a, 0);
                $f(vm, &vals)
            } else {
                $f(vm, &a.values)
            };
            Ok(Value::Array(rt(vm, r)?))
        }
    };
}
args_fn!(array_merge, sa::merge::array_merge);
args_fn!(array_merge_recursive, sa::merge::array_merge_recursive);
args_fn!(array_intersect, sa::setops::array_intersect);
args_fn!(array_intersect_key, sa::setops::array_intersect_key);
args_fn!(array_intersect_assoc, sa::setops::array_intersect_assoc);
args_fn!(array_diff, sa::setops::array_diff);
args_fn!(array_diff_key, sa::setops::array_diff_key);
args_fn!(array_diff_assoc, sa::setops::array_diff_assoc);

pub fn array_replace(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let vals = rest(a, 0);
    let r = sa::merge::array_replace(&vals);
    Ok(Value::Array(rt(vm, r)?))
}

pub fn array_replace_recursive(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let args = rest(a, 0);
    if args.len() > 1 {
        // The recursion only follows keys holding arrays on both sides.
        stack::check_depth(vm, |cap| {
            let dest = stack::nesting_depth(&args[0], cap + 1);
            let src = args[1..]
                .iter()
                .map(|v| stack::nesting_depth(v, cap + 1))
                .max()
                .unwrap_or(0);
            dest.min(src).saturating_sub(1)
        })?;
    }
    let r = sa::merge::array_replace_recursive(&args);
    Ok(Value::Array(rt(vm, r)?))
}

/// `zend_parse_parameters("+f")` / `("+ff")` for the `u*` diff/intersect
/// variants: at least `ncb + 1` arguments, the trailing `ncb` callbacks
/// validated (unnamed: `Argument #n must be a valid callback`).
fn split_callbacks(vm: &mut Vm, a: &Args, ncb: usize) -> VmResult<(Vec<Value>, Vec<Value>)> {
    let n = a.values.len();
    if n < ncb + 1 {
        let msg = format!(
            "{}() expects at least {} arguments, {n} given",
            a.func_name(),
            ncb + 1
        );
        return Err(vm.throw("ArgumentCountError", &msg));
    }
    let all = rest(a, 0);
    let (arrays, cbs) = all.split_at(n - ncb);
    for (i, cb) in cbs.iter().enumerate() {
        check_callable(vm, a, n - ncb + i + 1, false, false, cb)?;
    }
    let mut arrays = arrays.to_vec();
    // The result starts as `zend_array_dup()` of the first array, which
    // unwraps references only that array holds. php-stdarr copies the
    // elements for sorting first (raising their refcounts), so hand it an
    // already duplicated first array.
    if let Some(KindMut::Array(mut first)) = arrays.first_mut().map(Value::kind_mut) {
        *first = ZArray::from_table((**first).clone());
    }
    Ok((arrays, cbs.to_vec()))
}

macro_rules! ucb_fn {
    ($name:ident, $f:path) => {
        pub fn $name(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
            let (arrays, mut cbs) = split_callbacks(vm, a, 1)?;
            let mut cb = callback(vm, cbs.remove(0))?;
            let r = $f(vm, &arrays, &mut cb);
            Ok(Value::Array(rt(vm, r)?))
        }
    };
}
ucb_fn!(array_udiff, sa::setops::array_udiff);
ucb_fn!(array_uintersect, sa::setops::array_uintersect);
ucb_fn!(array_diff_ukey, sa::setops::array_diff_ukey);
ucb_fn!(array_intersect_ukey, sa::setops::array_intersect_ukey);
ucb_fn!(array_diff_uassoc, sa::setops::array_diff_uassoc);
ucb_fn!(array_intersect_uassoc, sa::setops::array_intersect_uassoc);
ucb_fn!(array_udiff_assoc, sa::setops::array_udiff_assoc);
ucb_fn!(array_uintersect_assoc, sa::setops::array_uintersect_assoc);

macro_rules! uucb_fn {
    ($name:ident, $f:path) => {
        pub fn $name(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
            let (arrays, mut cbs) = split_callbacks(vm, a, 2)?;
            let key_cb = cbs.remove(1);
            let mut data_cb = callback(vm, cbs.remove(0))?;
            let mut key_cb = callback(vm, key_cb)?;
            let r = $f(vm, &arrays, &mut data_cb, &mut key_cb);
            Ok(Value::Array(rt(vm, r)?))
        }
    };
}
uucb_fn!(array_udiff_uassoc, sa::setops::array_udiff_uassoc);
uucb_fn!(array_uintersect_uassoc, sa::setops::array_uintersect_uassoc);

pub fn array_unique(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let h = a.array_ref(0);
    let r = sa::setops::array_unique(vm, &h, int_or(a, 1, sa::SORT_STRING));
    Ok(Value::Array(rt(vm, r)?))
}

// ---------------------------------------------------------------------
// callbacks
// ---------------------------------------------------------------------

pub fn array_walk(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    walk(vm, a, false)
}

pub fn array_walk_recursive(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    walk(vm, a, true)
}

fn walk(vm: &mut Vm, a: &Args, recursive: bool) -> VmResult<Value> {
    check_array_arg(vm, a, true)?;
    let cb = a.at(1);
    check_callable(vm, a, 2, true, false, &cb)?;
    let arr = by_ref(a, 0);
    if recursive {
        let v = arr.get();
        stack::check_depth(vm, |cap| stack::nesting_depth(&v, cap))?;
    }
    let mut cb = callback(vm, cb)?;
    let ud = a.get(2);
    let r = if recursive {
        sa::callback::array_walk_recursive(vm, &arr, &mut cb, ud.as_ref())
    } else {
        sa::callback::array_walk(vm, &arr, &mut cb, ud.as_ref())
    };
    rt(vm, r)?;
    Ok(Value::Bool(true))
}

pub fn array_map(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let cbv = a.at(0);
    // The common shape, one array passed by value, is read in place.
    if let Some(single) = (a.values.len() == 2)
        .then(|| &a.values[1])
        .filter(|v| v.is_array())
    {
        let r = if cbv.is_null() {
            sa::callback::array_map::<Vm>(vm, None, std::slice::from_ref(single))
        } else {
            let mut cb = callback(vm, cbv)?;
            sa::callback::array_map(vm, Some(&mut cb), std::slice::from_ref(single))
        };
        return Ok(Value::Array(rt(vm, r)?));
    }
    let arrays = rest(a, 1);
    if cbv.is_null() && arrays.len() > 1 {
        let longest = arrays
            .iter()
            .map(|v| match v.kind() {
                Kind::Array(x) => x.len() as u64,
                _ => 0,
            })
            .max()
            .unwrap_or(0);
        if !memory::reserve_nested(longest, arrays.len() as u64) {
            return Ok(Value::Null);
        }
    }
    let r = if cbv.is_null() {
        sa::callback::array_map::<Vm>(vm, None, &arrays)
    } else {
        let mut cb = callback(vm, cbv)?;
        sa::callback::array_map(vm, Some(&mut cb), &arrays)
    };
    Ok(Value::Array(rt(vm, r)?))
}

pub fn array_filter(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let h = a.array_ref(0);
    let cbv = a.at(1);
    let mode = int_or(a, 2, sa::ARRAY_FILTER_USE_VALUE);
    let r = if cbv.is_null() {
        sa::callback::array_filter::<Vm>(vm, &h, None, mode)
    } else {
        let mut cb = callback(vm, cbv)?;
        sa::callback::array_filter(vm, &h, Some(&mut cb), mode)
    };
    Ok(Value::Array(rt(vm, r)?))
}

pub fn array_reduce(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let h = a.array_ref(0);
    let cb = a.at(1);
    let mut cb = callback(vm, cb)?;
    let init = a.get(2);
    let r = sa::callback::array_reduce(vm, &h, &mut cb, init.as_ref());
    rt(vm, r)
}

macro_rules! find_fn {
    ($name:ident, $f:path, $wrap:expr) => {
        pub fn $name(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
            let h = a.array_ref(0);
            let cb = a.at(1);
            let mut cb = callback(vm, cb)?;
            let r = $f(vm, &h, &mut cb);
            Ok($wrap(rt(vm, r)?))
        }
    };
}
find_fn!(array_find, sa::callback::array_find, std::convert::identity);
find_fn!(
    array_find_key,
    sa::callback::array_find_key,
    std::convert::identity
);
find_fn!(array_any, sa::callback::array_any, Value::Bool);
find_fn!(array_all, sa::callback::array_all, Value::Bool);

// ---------------------------------------------------------------------
// internal pointer
// ---------------------------------------------------------------------

macro_rules! ptr_fn {
    ($name:ident, $f:path, $op:ident) => {
        pub fn $name(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
            let arr = by_ref(a, 0);
            // The type is tested in place: copying the array out only to
            // see it is no object cost a clone and a drop a call.
            let obj = match arr.borrow().kind() {
                Kind::Object(o) => Some(o.clone()),
                _ => None,
            };
            let r = if let Some(o) = obj {
                objptr::run(vm, &a.func_name(), &o, objptr::Op::$op)?
            } else {
                let r = $f(vm, &arr);
                rt(vm, r)?
            };
            // `if (USED_RET())`: an element nobody asked for is not returned,
            // so its release makes no possible root.
            Ok(if vm.zend_used_ret() == Some(false) {
                Value::Null
            } else {
                r
            })
        }
    };
}
ptr_fn!(end, sa::pointer::end, End);
ptr_fn!(prev, sa::pointer::prev, Prev);
ptr_fn!(next, sa::pointer::next, Next);
ptr_fn!(reset, sa::pointer::reset, Reset);

pub fn current(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    // Read in place (`Z_PARAM_ARRAY_OR_OBJECT_HT` takes no reference).
    let v = a.at_ref(0);
    let f = a.func_name_str();
    if let Kind::Object(o) = v.kind() {
        return objptr::run(vm, f, o, objptr::Op::Current);
    }
    let r = sa::pointer::current(vm, f, &v);
    rt(vm, r)
}

pub fn key(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let v = a.at_ref(0);
    if let Kind::Object(o) = v.kind() {
        return objptr::run(vm, "key", o, objptr::Op::Key);
    }
    let r = sa::pointer::key(vm, &v);
    rt(vm, r)
}

// ---------------------------------------------------------------------
// randomness
// ---------------------------------------------------------------------

pub fn shuffle(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let arr = by_ref(a, 0);
    let r = with_rng(vm, |rng| sa::random::shuffle(&arr, rng));
    rt(vm, r)?;
    Ok(Value::Bool(true))
}

pub fn array_rand(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let h = a.array(0);
    let n = int_or(a, 1, 1);
    let r = with_rng(vm, |rng| sa::random::array_rand(&h, n, rng));
    rt(vm, r)
}

pub fn str_shuffle(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let s = a.str(0);
    let r = with_rng(vm, |rng| sa::random::str_shuffle(s.as_bytes(), rng));
    Ok(Value::Str(ZStr::from(rt(vm, r)?)))
}

// ---------------------------------------------------------------------
// symbol table
// ---------------------------------------------------------------------

/// `zend_forbid_dynamic_call()`.
fn forbid_dynamic_call(vm: &mut Vm, a: &Args) -> VmResult<()> {
    if vm.caller_is_zend() && !vm.zend_builtin_call_is_dynamic() {
        return Ok(());
    }
    let msg = format!("Cannot call {}() dynamically", a.func_name());
    Err(vm.throw("Error", &msg))
}

/// [`extract_overwrite`] of `arr` without its first `done` elements, `count`
/// of which were extracted.
#[cold]
#[inline(never)]
fn extract_rest(vm: &mut Vm, arr: &ZArray, done: usize, count: i64) -> VmResult<Value> {
    let mut left = arr.clone();
    for (k, _) in arr.iter().take(done) {
        left.make_mut().remove(k);
    }
    let left = Value::Array(left);
    let r = sa::symbols::extract(&mut ZendSymbols { vm }, &left, sa::EXTR_OVERWRITE, None);
    Ok(Value::Int(count + rt(vm, r)?))
}

/// `extract($array)` with the default `EXTR_OVERWRITE` and no prefix: each
/// element with a valid name assigned to the caller's variable as it is
/// iterated (a counted handle of the array, so a destructor that changes the
/// variable it came from does not change what is extracted). From a `this`
/// or `GLOBALS` key on, the general way goes on.
fn extract_overwrite(vm: &mut Vm, a: &Args) -> Option<VmResult<Value>> {
    // The flags, when given (or filled in from the declared defaults), and
    // an empty prefix (which `EXTR_OVERWRITE` does not use).
    let v = a.values.first()?;
    if a.values.len() > 3
        || !matches!(
            a.values.get(1).map(Value::kind),
            None | Some(Kind::Int(&sa::EXTR_OVERWRITE))
        )
        || a.values
            .get(2)
            .is_some_and(|p| !matches!(p.kind(), Kind::Str(p) if p.is_empty()))
    {
        return None;
    }
    let arr = match v.kind() {
        Kind::Array(arr) => arr.clone(),
        Kind::Reference(r) => match r.get().kind() {
            Kind::Array(arr) => arr.clone(),
            _ => return None,
        },
        _ => return None,
    };
    let mut count = 0i64;
    let mut elements = arr.iter();
    loop {
        // A variable that holds a reference (or no user caller): the
        // general assignment, with the caller's table let go of.
        let mut left = None;
        let mut table = vm.zend_caller_table();
        for (k, v) in elements.by_ref() {
            let php_runtime::KeyRef::Str(name) = k.kind() else {
                continue;
            };
            if !sa::symbols::valid_var_name(name.as_bytes()) {
                continue;
            }
            if matches!(name.len(), 4 | 7) && matches!(name.as_bytes(), b"this" | b"GLOBALS") {
                drop(table);
                let done = arr.len() - 1 - elements.count();
                return Some(extract_rest(vm, &arr, done, count));
            }
            count += 1;
            let held;
            let value = if v.is_reference() {
                held = v.deref();
                &held
            } else {
                v
            };
            if !table.as_mut().is_some_and(|t| t.put(name, value)) {
                left = Some((name.clone(), value.clone()));
                break;
            }
        }
        let Some((name, value)) = left else {
            return Some(Ok(Value::Int(count)));
        };
        let r = sa::symbols::SymbolTable::assign(&mut ZendSymbols { vm }, &name, value);
        if let Err(e) = rt(vm, r) {
            return Some(Err(e));
        }
    }
}

/// `extract($array, EXTR_SKIP)` (`php_extract_skip()`), what a template
/// engine calls for every view it renders: a variable that is set stays,
/// and each other one is added through its name's own hash. `None` for
/// anything else (`EXTR_REFS`, a prefix, no array), which the general way
/// handles from the start: up to here nothing was observable.
fn extract_skip(vm: &mut Vm, a: &Args) -> Option<Value> {
    let v = a.values.first()?;
    if a.values.len() > 3
        || !matches!(
            a.values.get(1).map(Value::kind),
            Some(Kind::Int(&sa::EXTR_SKIP))
        )
        || a.values
            .get(2)
            .is_some_and(|p| !matches!(p.kind(), Kind::Str(p) if p.is_empty()))
    {
        return None;
    }
    let arr = match v.kind() {
        Kind::Array(arr) => arr.clone(),
        Kind::Reference(r) => match r.get().kind() {
            Kind::Array(arr) => arr.clone(),
            _ => return None,
        },
        _ => return None,
    };
    let mut table = vm.zend_caller_table()?;
    let mut count = 0i64;
    for (k, v) in &arr {
        let php_runtime::KeyRef::Str(name) = k.kind() else {
            continue;
        };
        if !sa::symbols::valid_var_name(name.as_bytes()) || name.as_bytes() == b"this" {
            continue;
        }
        if table.add(name, || v.deref()) {
            count += 1;
        }
    }
    Some(Value::Int(count))
}

pub fn extract(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    forbid_dynamic_call(vm, a)?;
    if let Some(r) = extract_overwrite(vm, a) {
        return r;
    }
    if let Some(count) = extract_skip(vm, a) {
        return Ok(count);
    }
    let arr = a.values.first().cloned().unwrap_or_default();
    let prefix = a.get(2).map(|_| a.str(2));
    let flags = int_or(a, 1, sa::EXTR_OVERWRITE);
    let r = sa::symbols::extract(&mut ZendSymbols { vm }, &arr, flags, prefix.as_ref());
    Ok(Value::Int(rt(vm, r)?))
}

/// `compact()` whose every argument is a string naming a variable the
/// caller has set: each value read straight from its slot. `None` for
/// anything else (an array, a non-string, an unset name, `$this`), which
/// the general way handles from the start: up to here nothing was
/// observable.
fn compact_defined(vm: &mut Vm, args: &[Value]) -> Option<Value> {
    use php_vm::zend_execute::ZendCallerVar;
    // Names in arrays too (`compact(['a', 'b'])`, `compact($names)`), to a
    // shallow depth: deeper nesting, a recursive array, anything not a
    // string and an undefined name take the general path, which reports
    // them.
    fn add(vm: &mut Vm, v: &Value, out: &mut php_runtime::HashTable, depth: u32) -> Option<()> {
        match v.kind() {
            Kind::Str(name) => {
                let Some(ZendCallerVar::Defined(val)) = vm.zend_caller_var_zstr(name) else {
                    return None;
                };
                out.insert_str_raw(name.clone(), val.deref());
                php_vm::gc::release_duplicate(val);
                Some(())
            }
            Kind::Array(arr) if depth < 8 => {
                for (_, x) in arr {
                    add(vm, &x.deref(), out, depth + 1)?;
                }
                Some(())
            }
            _ => None,
        }
    }
    let mut out = php_runtime::HashTable::with_capacity_mixed(args.len());
    for v in args {
        add(vm, v, &mut out, 0)?;
    }
    Some(Value::Array(ZArray::from_table(out)))
}

pub fn compact(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    forbid_dynamic_call(vm, a)?;
    if let Some(out) = compact_defined(vm, &a.values) {
        return Ok(out);
    }
    let vals = rest(a, 0);
    for v in vals.iter().filter(|v| stack::may_nest(v)) {
        stack::check_depth(vm, |cap| stack::nesting_depth(v, cap))?;
    }
    let mut snap = Snapshot::of_zend_caller(vm, &vals);
    let r = sa::symbols::compact(vm, &mut snap, &vals);
    Ok(Value::Array(rt(vm, r)?))
}
