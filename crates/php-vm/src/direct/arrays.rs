// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! Direct leaf builtins: array functions (ref: `ext/standard/array.c`).
//!
//! Each function computes what its handler in `php-ext-stdarr` computes,
//! with the same php-stdarr routine, and answers only the shapes for which
//! that routine cannot report, throw or run PHP code: the library is given
//! a `CollectingContext`, whose diagnostics (and errors) turn the call back
//! into the framed one. Results that could exhaust `memory_limit` are the
//! framed call's (the handlers reserve their size first).

use super::Entry;
use crate::vm::Vm;
use php_runtime::Kind;
use php_runtime::{ops, ArrayKey, CollectingContext, HashTable, Value, ZArray};
use php_stdarr as sa;
use php_stdarr::util::copy_elem;

/// The largest list a result built to a size the caller names may have
/// (the handlers check such a size against `memory_limit` first).
const SMALL: u64 = 4096;

/// The most elements of an input `array_chunk()` answers (its handler
/// reserves the result's size).
const CHUNK_INPUT: usize = 8192;

/// The arguments, all arrays, as owned values (what the library takes of
/// a variadic); `None` for any other kind or more than four.
fn owned_arrays(args: &[&Value]) -> Option<[Value; 4]> {
    if args.len() > 4 {
        return None;
    }
    let mut out = [Value::Null, Value::Null, Value::Null, Value::Null];
    for (slot, a) in out.iter_mut().zip(args) {
        if !a.ty_in(php_runtime::tymask::ARRAY) {
            return None;
        }
        *slot = Value::clone(a);
    }
    Some(out)
}

/// Whether every member of every array in `vals` is an integer or a
/// string (what the value-comparing set functions convert without a
/// report or a hook).
fn int_str_members(vals: &[Value]) -> bool {
    vals.iter().all(|v| match v.kind() {
        Kind::Array(a) => a
            .values()
            .all(|e| e.ty_in(php_runtime::tymask::LONG | php_runtime::tymask::STRING)),
        _ => false,
    })
}

/// `?int`: `Some(Some(n))` for an integer, `Some(None)` for null.
fn opt_int(v: &Value) -> Option<Option<i64>> {
    match v.kind() {
        Kind::Int(n) => Some(Some(*n)),
        Kind::Undef | Kind::Null => Some(None),
        _ => None,
    }
}

// ---------------------------------------------------------------------
// keys, values, slices
// ---------------------------------------------------------------------

fn array_values(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    let &[Kind::Array(a)] = php_runtime::Kinds::of(args).as_slice() else {
        return None;
    };
    Some(Value::Array(sa::basic::array_values(a)))
}

fn array_keys(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    if args.len() != 1 {
        return None;
    }
    Some(Value::Array(args[0].as_array()?.keys_to_packed()))
}

fn array_key_first(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    let &[Kind::Array(a)] = php_runtime::Kinds::of(args).as_slice() else {
        return None;
    };
    Some(sa::basic::array_key_first(a))
}

fn array_key_last(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    let &[Kind::Array(a)] = php_runtime::Kinds::of(args).as_slice() else {
        return None;
    };
    Some(sa::basic::array_key_last(a))
}

fn array_first(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    let &[Kind::Array(a)] = php_runtime::Kinds::of(args).as_slice() else {
        return None;
    };
    Some(sa::basic::array_first(a))
}

fn array_last(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    let &[Kind::Array(a)] = php_runtime::Kinds::of(args).as_slice() else {
        return None;
    };
    Some(sa::basic::array_last(a))
}

fn array_is_list(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    let &[Kind::Array(a)] = php_runtime::Kinds::of(args).as_slice() else {
        return None;
    };
    Some(Value::Bool(sa::basic::array_is_list(a)))
}

fn array_reverse(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    let (a, preserve) = match *php_runtime::Kinds::of(args).as_slice() {
        [Kind::Array(a)] => (a, false),
        [Kind::Array(a), Kind::Bool(p)] => (a, *p),
        _ => return None,
    };
    Some(Value::Array(sa::basic::array_reverse(a, preserve)))
}

fn array_slice(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    let (a, offset, length, preserve) = match *php_runtime::Kinds::of(args).as_slice() {
        [Kind::Array(a), Kind::Int(o)] => (a, *o, None, false),
        [Kind::Array(a), Kind::Int(o), _] => (a, *o, opt_int(args[2])?, false),
        [Kind::Array(a), Kind::Int(o), _, Kind::Bool(p)] => (a, *o, opt_int(args[2])?, *p),
        _ => return None,
    };
    Some(Value::Array(sa::basic::array_slice(
        a, offset, length, preserve,
    )))
}

fn array_chunk(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    let (a, size, preserve) = match *php_runtime::Kinds::of(args).as_slice() {
        [Kind::Array(a), Kind::Int(n)] => (a, *n, false),
        [Kind::Array(a), Kind::Int(n), Kind::Bool(p)] => (a, *n, *p),
        _ => return None,
    };
    if a.len() > CHUNK_INPUT {
        return None;
    }
    // Every chunk is a new array, even one holding the whole input
    // (`array_init_size`, then each element copied in).
    sa::basic::array_chunk(a, size, preserve)
        .ok()
        .map(Value::Array)
}

fn array_column(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    let kinds = php_runtime::Kinds::of(args);
    let [Kind::Array(a), column, rest @ ..] = kinds.as_slice() else {
        return None;
    };
    // (A value of an index key could be an object: only the two-argument
    // form, and a null index key, is answered.)
    if !matches!(rest, [] | [Kind::Undef | Kind::Null]) {
        return None;
    }
    let column = match *column {
        Kind::Int(i) => Some(sa::basic::ColumnKey::Int(*i)),
        Kind::Str(s) => Some(sa::basic::ColumnKey::Str(s.clone())),
        Kind::Undef | Kind::Null => None,
        _ => return None,
    };
    // A row that is an object reads a property (`__isset`, `__get`); one
    // that is a reference may hold one.
    if a.values()
        .any(|r| r.ty_in(php_runtime::tymask::OBJECT | php_runtime::tymask::REFERENCE))
    {
        return None;
    }
    let mut ctx = CollectingContext::new();
    sa::basic::array_column(&mut ctx, a, column.as_ref(), None)
        .ok()
        .map(Value::Array)
}

fn array_change_key_case(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    let (a, case) = match *php_runtime::Kinds::of(args).as_slice() {
        [Kind::Array(a)] => (a, sa::CASE_LOWER),
        [Kind::Array(a), Kind::Int(c)] => (a, *c),
        _ => return None,
    };
    // A new array even for a list with no string key to change
    // (`array_init_size`, then every element copied in).
    sa::basic::array_change_key_case(a, case)
        .ok()
        .map(Value::Array)
}

// ---------------------------------------------------------------------
// building arrays
// ---------------------------------------------------------------------

fn array_fill(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    let &[Kind::Int(start), Kind::Int(num), _] = php_runtime::Kinds::of(args).as_slice() else {
        return None;
    };
    if !(0..=4096).contains(num) {
        return None;
    }
    sa::basic::array_fill(*start, *num, args[2])
        .ok()
        .map(Value::Array)
}

fn array_fill_keys(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    let &[Kind::Array(keys), _] = php_runtime::Kinds::of(args).as_slice() else {
        return None;
    };
    // A new array even of no keys (`array_init_size`).
    if keys.is_empty() {
        return Some(Value::Array(ZArray::init()));
    }
    let val = args[1];
    let mut out = if keys
        .values()
        .next()
        .is_some_and(|v| matches!(v.kind(), Kind::Int(0)))
    {
        HashTable::with_capacity(keys.len())
    } else {
        HashTable::with_capacity_mixed(keys.len())
    };
    for k in keys.values() {
        match k.kind() {
            Kind::Int(i) => out.add_int_if_absent(*i, val),
            Kind::Str(s) => out.add_sym_if_absent(s, val),
            _ => return None,
        }
    }
    Some(Value::Array(ZArray::from_table(out)))
}

fn array_pad(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    let &[Kind::Array(a), Kind::Int(n), _] = php_runtime::Kinds::of(args).as_slice() else {
        return None;
    };
    if n.unsigned_abs() > SMALL {
        return None;
    }
    sa::basic::array_pad(a, *n, args[2]).ok().map(Value::Array)
}

fn array_combine(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    let &[Kind::Array(keys), Kind::Array(values)] = php_runtime::Kinds::of(args).as_slice() else {
        return None;
    };
    if keys.len() != values.len() {
        return None;
    }
    if keys.is_empty() {
        return Some(Value::Array(ZArray::new()));
    }
    // A list only for the keys 0, 1, 2 ... in order: unless the first is
    // 0, the table starts as a hash.
    let mut out = if keys
        .values()
        .next()
        .is_some_and(|k| matches!(k.kind(), Kind::Int(0)))
    {
        HashTable::with_capacity(keys.len())
    } else {
        HashTable::with_capacity_mixed(keys.len())
    };
    for (k, v) in keys.values().zip(values.values()) {
        let key = match k.kind() {
            Kind::Int(i) => ArrayKey::Int(*i),
            Kind::Str(s) => ArrayKey::from_zstr(s),
            _ => return None,
        };
        out.insert(key, copy_elem(v));
    }
    Some(Value::Array(ZArray::from_table(out)))
}

/// `range()` of integers, up to `SMALL / 4` elements.
fn range(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    let (start, end, step) = match *php_runtime::Kinds::of(args).as_slice() {
        [Kind::Int(s), Kind::Int(e)] => (*s, *e, 1),
        [Kind::Int(s), Kind::Int(e), Kind::Int(st)] => (*s, *e, *st),
        _ => return None,
    };
    if step == 0 || start.abs_diff(end) / step.unsigned_abs() >= SMALL / 4 {
        return None;
    }
    let mut ctx = CollectingContext::new();
    let r = sa::range::range(&mut ctx, args[0], args[1], args.get(2).copied()).ok()?;
    ctx.diagnostics.is_empty().then_some(Value::Array(r))
}

pub(crate) fn array_merge(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    if args.len() == 2 {
        let a = args[0].as_array()?;
        let b = args[1].as_array()?;
        if let Some(ret) = sa::merge::merge_two_shared(a, b) {
            return Some(Value::Array(ret.clone()));
        }
        if !(a.is_packed() && b.is_packed()) {
            return sa::merge::merge_two_mixed(a, b).map(Value::Array);
        }
        if sa::merge::merges_as_lists([a.table(), b.table()].into_iter(), a.len() + b.len())
            && (a.is_empty() || a.is_without_holes())
            && (b.is_empty() || b.is_without_holes())
        {
            let total = a.len() + b.len();
            if (total as u64) < u64::from(sa::HT_MAX_SIZE) {
                return Some(Value::Array(ZArray::from_table(HashTable::concat_lists(
                    total,
                    [a.table(), b.table()].into_iter(),
                ))));
            }
        }
        return sa::merge::array_merge_tables(&[a, b])
            .ok()
            .map(Value::Array);
    }
    // Lists (or empty arrays) only: the values are copied straight from
    // the arguments, whose handles are not cloned for the library.
    let mut total = 0usize;
    let mut lists = true;
    for a in args {
        let Some(t) = a.as_array() else {
            return None;
        };
        if !t.is_empty() && !(t.is_packed() && t.is_without_holes()) {
            lists = false;
            break;
        }
        total += t.len();
    }
    if args.is_empty() {
        return Some(Value::Array(ZArray::new()));
    }
    // (The result is a list only after a first array that is one.)
    lists = lists
        && sa::merge::merges_as_lists(
            args.iter().filter_map(|a| a.as_array()).map(ZArray::table),
            total,
        );
    if lists && (total as u64) < u64::from(sa::HT_MAX_SIZE) {
        let tables = args.iter().filter_map(|a| match a.kind() {
            Kind::Array(t) => Some(t.table()),
            _ => None,
        });
        return Some(Value::Array(ZArray::from_table(HashTable::concat_lists(
            total, tables,
        ))));
    }
    if args.len() <= 8 {
        let mut refs: [Option<&ZArray>; 8] = [None; 8];
        for (slot, a) in refs.iter_mut().zip(args) {
            let Some(t) = a.as_array() else {
                return None;
            };
            *slot = Some(t);
        }
        // Build a compact `&[&ZArray]` without cloning any `ZArray` handles.
        let first = refs[0]?;
        let mut tables = [first; 8];
        for (dst, src) in tables.iter_mut().zip(&refs[..args.len()]) {
            *dst = (*src)?;
        }
        return sa::merge::array_merge_tables(&tables[..args.len()])
            .ok()
            .map(Value::Array);
    }
    let owned = owned_arrays(args)?;
    let mut ctx = CollectingContext::new();
    sa::merge::array_merge(&mut ctx, &owned[..args.len()])
        .ok()
        .map(Value::Array)
}

fn array_replace(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    // The arrays are read where they are: no copies of the arguments, no
    // list of them, only the result's copy of the first (`zend_array_dup`).
    let (Some(Kind::Array(first)), rest) =
        (args.first().copied().map(|v| v.kind()), args.get(1..)?)
    else {
        return None;
    };
    if rest.len() > 3 {
        return None;
    }
    let mut tables: [&HashTable; 3] = [&**first; 3];
    for (slot, a) in tables.iter_mut().zip(rest) {
        let Some(t) = a.as_array() else {
            return None;
        };
        *slot = &**t;
    }
    Some(Value::Array(sa::merge::array_replace_tables(
        first,
        &tables[..rest.len()],
    )))
}

/// The deepest nesting `array_replace_recursive()` answers here (its
/// handler guards the native stack against a deeper one).
const REPLACE_DEPTH: usize = 8;

/// Whether `v` holds no reference, within `depth` levels of arrays (a
/// reference may make the recursion cyclic or be broken by it).
fn plain(v: &Value, depth: usize) -> bool {
    match v.kind() {
        Kind::Reference(_) => false,
        Kind::Array(a) => depth > 0 && a.values().all(|e| plain(e, depth - 1)),
        _ => true,
    }
}

/// Whether `v` holds neither a reference nor an object within `depth` levels
/// (objects cast via `Vm` properties in `array_merge_recursive`).
fn plain_scalars(v: &Value, depth: usize) -> bool {
    match v.kind() {
        Kind::Reference(_) | Kind::Object(_) => false,
        Kind::Array(a) => depth > 0 && a.values().all(|e| plain_scalars(e, depth - 1)),
        _ => true,
    }
}

pub(super) fn array_merge_recursive(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    if args.is_empty() {
        return Some(Value::Array(ZArray::new()));
    }
    // Two arrays, one empty: the other itself, as for `array_merge()`.
    if let [a, b] = args {
        if let (Some(a), Some(b)) = (a.as_array(), b.as_array()) {
            if let Some(ret) = sa::merge::merge_two_shared(a, b) {
                return Some(Value::Array(ret.clone()));
            }
        }
    }
    if args.len() <= 4 {
        let mut all_packed_clean = true;
        let mut total = 0usize;
        let mut tables_opt: [Option<&ZArray>; 4] = [None; 4];
        for (slot, a) in tables_opt.iter_mut().zip(args) {
            let Some(t) = a.as_array() else {
                return None;
            };
            if !plain_scalars(a, REPLACE_DEPTH) {
                return None;
            }
            if !t.is_packed() || !t.is_without_holes() {
                all_packed_clean = false;
            }
            total = total.checked_add(t.len())?;
            *slot = Some(t);
        }
        if all_packed_clean
            && sa::merge::merges_as_lists(
                tables_opt[..args.len()].iter().flatten().map(|t| t.table()),
                total,
            )
        {
            let first = tables_opt[0]?;
            let mut tables: [&HashTable; 4] = [first.table(); 4];
            for (dst, src) in tables.iter_mut().zip(&tables_opt[..args.len()]) {
                *dst = (*src)?.table();
            }
            return Some(Value::Array(ZArray::from_table(HashTable::concat_lists(
                total,
                tables[..args.len()].iter().copied(),
            ))));
        }
    }
    let owned = owned_arrays(args)?;
    let owned = &owned[..args.len()];
    if !owned.iter().all(|v| plain_scalars(v, REPLACE_DEPTH)) {
        return None;
    }
    let mut ctx = CollectingContext::new();
    let r = sa::merge::array_merge_recursive(&mut ctx, owned).ok()?;
    ctx.diagnostics.is_empty().then_some(Value::Array(r))
}

fn array_replace_recursive(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    if args.is_empty() {
        return None;
    }
    // With nothing to replace, the result is still a new array
    // (`zend_array_dup` of the first).
    let owned = owned_arrays(args)?;
    let owned = &owned[..args.len()];
    if !owned.iter().all(|v| plain(v, REPLACE_DEPTH)) {
        return None;
    }
    sa::merge::array_replace_recursive(owned)
        .ok()
        .map(Value::Array)
}

// ---------------------------------------------------------------------
// set operations
// ---------------------------------------------------------------------

/// A set function that compares values as strings: answered for integer
/// and string members, whose conversion reports nothing.
macro_rules! by_value {
    ($name:ident, $f:path) => {
        fn $name(_vm: &Vm, args: &[&Value]) -> Option<Value> {
            if args.is_empty() {
                return None;
            }
            let owned = owned_arrays(args)?;
            let owned = &owned[..args.len()];
            if !int_str_members(owned) {
                return None;
            }
            let mut ctx = CollectingContext::new();
            $f(&mut ctx, owned).ok().map(Value::Array)
        }
    };
}

/// `array_diff_key()`.
fn array_diff_key(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    sa::setops::key_set_plain(args, false).map(Value::Array)
}

/// `array_intersect_key()`.
fn array_intersect_key(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    sa::setops::key_set_plain(args, true).map(Value::Array)
}
/// `array_diff()`.
fn array_diff(vm: &Vm, args: &[&Value]) -> Option<Value> {
    if let Some(res) = sa::setops::array_diff_plain(args) {
        return Some(Value::Array(res));
    }
    array_diff_general(vm, args)
}

by_value!(array_diff_general, sa::setops::array_diff);

/// `array_intersect()`.
fn array_intersect(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    sa::setops::array_intersect_plain(args).map(Value::Array)
}

fn array_diff_assoc(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    sa::setops::assoc_set_plain(args, false).map(Value::Array)
}

fn array_intersect_assoc(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    sa::setops::assoc_set_plain(args, true).map(Value::Array)
}

// ---------------------------------------------------------------------
// counting, searching, summing
// ---------------------------------------------------------------------

fn array_count_values(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    let &[Kind::Array(a)] = php_runtime::Kinds::of(args).as_slice() else {
        return None;
    };
    let mut ctx = CollectingContext::new();
    let r = sa::basic::array_count_values(&mut ctx, a).ok()?;
    ctx.diagnostics.is_empty().then_some(Value::Array(r))
}

fn array_flip(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    let &[Kind::Array(a)] = php_runtime::Kinds::of(args).as_slice() else {
        return None;
    };
    let mut ctx = CollectingContext::new();
    let r = sa::basic::array_flip(&mut ctx, a).ok()?;
    ctx.diagnostics.is_empty().then_some(Value::Array(r))
}

/// `array_search()` of an integer or string needle among integers,
/// strings, booleans and nulls (the comparison of other members may
/// convert with a report or a hook).
fn array_search(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    let (needle, h, strict) = match *php_runtime::Kinds::of(args).as_slice() {
        [n, Kind::Array(h)] => (n, h, false),
        [n, Kind::Array(h), Kind::Bool(s)] => (n, h, *s),
        _ => return None,
    };
    if strict {
        return match needle {
            Kind::Int(n) => h
                .find_int_strict(*n)
                .map(|r| r.unwrap_or(Value::Bool(false))),
            Kind::Str(s) => h
                .find_str_strict(s)
                .map(|r| r.unwrap_or(Value::Bool(false))),
            _ => None,
        };
    }
    if !matches!(needle, Kind::Int(_) | Kind::Str(_)) {
        return None;
    }
    // An integer among integers: `==` is `===`, scanned in place.
    if let Kind::Int(n) = needle {
        if let Some(r) = h.find_int_in_ints(*n) {
            return Some(r.unwrap_or(Value::Bool(false)));
        }
    }
    let mut ctx = CollectingContext::new();
    for pos in 0..h.used() {
        let Some((v, key)) = h.entry_at(pos) else {
            continue;
        };
        let found = match (needle, v.kind()) {
            (Kind::Int(a), Kind::Int(b)) => a == b,
            // `zend_fast_equal_strings()`: a string starting above '9'
            // is not numeric, so `==` is byte equality.
            (Kind::Str(a), Kind::Str(b))
                if a.as_bytes().first().is_some_and(|&c| c > b'9')
                    || b.as_bytes().first().is_some_and(|&c| c > b'9') =>
            {
                a.as_bytes() == b.as_bytes()
            }
            (_, Kind::Int(_) | Kind::Str(_) | Kind::Bool(_) | Kind::Undef | Kind::Null) => {
                ops::is_equal(args[0], v, &mut ctx).ok()?
            }
            _ => return None,
        };
        if found {
            if !ctx.diagnostics.is_empty() {
                return None;
            }
            // (A list's key is its position.)
            return Some(match key {
                Some(k) => k.to_value(),
                None => Value::Int(i64::from(pos)),
            });
        }
    }
    ctx.diagnostics.is_empty().then_some(Value::Bool(false))
}

/// `array_sum()` of integers and floats.
#[allow(clippy::cast_precision_loss)]
fn array_sum(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    let &[Kind::Array(a)] = php_runtime::Kinds::of(args).as_slice() else {
        return None;
    };
    let mut int_acc: i64 = 0;
    let mut float_acc: f64 = 0.0;
    let mut is_float = false;
    for entry in a.values() {
        match entry.kind() {
            Kind::Int(n) => {
                if is_float {
                    float_acc += *n as f64;
                } else if let Some(s) = int_acc.checked_add(*n) {
                    int_acc = s;
                } else {
                    float_acc = int_acc as f64 + *n as f64;
                    is_float = true;
                }
            }
            Kind::Float(f) => {
                if is_float {
                    float_acc += *f;
                } else {
                    float_acc = int_acc as f64 + *f;
                    is_float = true;
                }
            }
            _ => return None,
        }
    }
    Some(if is_float {
        Value::Float(float_acc)
    } else {
        Value::Int(int_acc)
    })
}

/// `array_product()` of integers and floats.
#[allow(clippy::cast_precision_loss)]
fn array_product(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    let &[Kind::Array(a)] = php_runtime::Kinds::of(args).as_slice() else {
        return None;
    };
    let mut int_acc: i64 = 1;
    let mut float_acc: f64 = 1.0;
    let mut is_float = false;
    for entry in a.values() {
        match entry.kind() {
            Kind::Int(n) => {
                if is_float {
                    float_acc *= *n as f64;
                } else if let Some(p) = int_acc.checked_mul(*n) {
                    int_acc = p;
                } else {
                    float_acc = int_acc as f64 * *n as f64;
                    is_float = true;
                }
            }
            Kind::Float(f) => {
                if is_float {
                    float_acc *= *f;
                } else {
                    float_acc = int_acc as f64 * *f;
                    is_float = true;
                }
            }
            _ => return None,
        }
    }
    Some(if is_float {
        Value::Float(float_acc)
    } else {
        Value::Int(int_acc)
    })
}

/// `array_unique()` of integers and strings, by the default string
/// comparison.
fn array_unique(_vm: &Vm, args: &[&Value]) -> Option<Value> {
    let &[Kind::Array(a)] = php_runtime::Kinds::of(args).as_slice() else {
        return None;
    };
    if !a
        .values()
        .all(|e| e.ty_in(php_runtime::tymask::LONG | php_runtime::tymask::STRING))
    {
        return None;
    }
    // At most one element: nothing to compare, the array itself
    // (`ZVAL_COPY`). Any other result is a new array, even with nothing
    // removed (`array_init`).
    if a.len() <= 1 {
        return Some(Value::Array(a.clone()));
    }
    let mut ctx = CollectingContext::new();
    let r = sa::setops::array_unique(&mut ctx, a, sa::SORT_STRING).ok()?;
    ctx.diagnostics.is_empty().then_some(Value::Array(r))
}

pub(super) const ENTRIES: &[Entry] = &[
    (b"array_values", array_values),
    (b"array_keys", array_keys),
    (b"array_key_first", array_key_first),
    (b"array_key_last", array_key_last),
    (b"array_first", array_first),
    (b"array_last", array_last),
    (b"array_is_list", array_is_list),
    (b"array_reverse", array_reverse),
    (b"array_slice", array_slice),
    (b"array_chunk", array_chunk),
    (b"array_column", array_column),
    (b"array_change_key_case", array_change_key_case),
    (b"array_fill", array_fill),
    (b"array_fill_keys", array_fill_keys),
    (b"array_pad", array_pad),
    (b"array_combine", array_combine),
    (b"range", range),
    (b"array_merge", array_merge),
    (b"array_replace", array_replace),
    (b"array_diff_key", array_diff_key),
    (b"array_intersect_key", array_intersect_key),
    (b"array_diff", array_diff),
    (b"array_intersect", array_intersect),
    (b"array_diff_assoc", array_diff_assoc),
    (b"array_intersect_assoc", array_intersect_assoc),
    (b"array_count_values", array_count_values),
    (b"array_flip", array_flip),
    (b"array_search", array_search),
    (b"array_sum", array_sum),
    (b"array_product", array_product),
    (b"array_unique", array_unique),
    (b"array_replace_recursive", array_replace_recursive),
];
