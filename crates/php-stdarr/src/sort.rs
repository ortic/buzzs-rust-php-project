// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! Sorting: `sort`, `rsort`, `asort`, `arsort`, `ksort`, `krsort`,
//! `natsort`, `natcasesort`, `usort`, `uasort`, `uksort` and
//! `array_multisort`.
//!
//! All PHP 8 sorts are stable: ties keep the original order
//! (`stable_sort_fallback`), which [`HashTable::sort_by`] provides.

use crate::compare::{
    compare_data_by, compare_keys_by, fast_data_compare, fast_key_compare, SortKind, UserCompare,
};
use crate::util::{
    arg_type_error, arg_value_error, clone_val, copy_elem, not_array_error, ErrSlot,
};
use crate::{ArrayContext, Callback, SORT_ASC, SORT_DESC, SORT_FLAG_CASE};
use crate::{SORT_LOCALE_STRING, SORT_NATURAL, SORT_NUMERIC, SORT_REGULAR, SORT_STRING};
use php_runtime::sort::zend_sort;
use php_runtime::{ArrayKey, HashTable, Lent, PhpRef, RtResult, RuntimeError, Value, ZArray};
use php_runtime::{KeyRef, Kind, KindMut, Owned};

/// Sorts a table in place with one of PHP's internal comparisons
/// (`zend_array_sort` with the function chosen by `php_get_*_compare_func`).
///
/// * `by_key`: compare keys (`ksort`/`krsort`) instead of values;
/// * `reverse`: use the `php_array_reverse_*` comparison;
/// * `renumber`: discard keys and renumber `0..n` (`sort`/`rsort`).
///
/// The table stays sorted (as far as the sort got) even when a comparison
/// throws; the first error is returned.
pub fn sort_table<C: ArrayContext + ?Sized>(
    ctx: &mut C,
    ht: &mut HashTable,
    by_key: bool,
    reverse: bool,
    kind: SortKind,
    renumber: bool,
) -> RtResult<()> {
    if ht.len() <= 1 && ht.sort_at_most_one(renumber) {
        return Ok(());
    }
    // `sort()` / `rsort()` of ints or non-numeric strings (`SORT_REGULAR`).
    if !by_key
        && kind == SortKind::Regular
        && renumber
        && (ht.sort_ints(reverse) || ht.sort_strs(reverse, true))
    {
        return Ok(());
    }
    // `asort()` / `arsort()` of ints or non-numeric strings (`SORT_REGULAR`).
    if !by_key
        && kind == SortKind::Regular
        && !renumber
        && (ht.sort_ints_assoc(reverse) || ht.sort_strs_assoc(reverse, true))
    {
        return Ok(());
    }
    // `sort()` / `rsort()` / `asort()` / `arsort()` of strings (`SORT_STRING`).
    if !by_key && kind == SortKind::String {
        let done = if renumber {
            ht.sort_strs(reverse, false)
        } else {
            ht.sort_strs_assoc(reverse, false)
        };
        if done {
            return Ok(());
        }
    }
    // `ksort()` / `krsort()` of integer keys or non-numeric string keys: the
    // buckets are ordered directly by key without general comparison dispatch.
    if by_key
        && kind == SortKind::Regular
        && !renumber
        && (ht.sort_int_keys(reverse) || ht.sort_str_keys(reverse))
    {
        return Ok(());
    }
    if by_key && kind == SortKind::String && !renumber && ht.sort_str_keys_lex(reverse) {
        return Ok(());
    }
    // The common comparisons get a copy of the sort with the comparison
    // fixed at compile time, so the closure carries no per-pair dispatch.
    match (by_key, reverse, kind) {
        (true, false, SortKind::Regular) => {
            sort_table_as::<C, true, false, REGULAR>(ctx, ht, renumber)
        }
        (true, true, SortKind::Regular) => {
            sort_table_as::<C, true, true, REGULAR>(ctx, ht, renumber)
        }
        (false, false, SortKind::Regular) => {
            sort_table_as::<C, false, false, REGULAR>(ctx, ht, renumber)
        }
        (false, true, SortKind::Regular) => {
            sort_table_as::<C, false, true, REGULAR>(ctx, ht, renumber)
        }
        (false, false, SortKind::Natural) => {
            sort_table_as::<C, false, false, NATURAL>(ctx, ht, renumber)
        }
        (false, false, SortKind::NaturalCase) => {
            sort_table_as::<C, false, false, NATURAL_CASE>(ctx, ht, renumber)
        }
        _ => sort_table_dyn(ctx, ht, by_key, reverse, kind, renumber),
    }
}

/// Tags for the comparisons [`sort_table_as`] is made for.
const REGULAR: u8 = 1;
const NATURAL: u8 = 2;
const NATURAL_CASE: u8 = 3;

/// The [`SortKind`] of a tag.
const fn kind_of(k: u8) -> SortKind {
    match k {
        NATURAL => SortKind::Natural,
        NATURAL_CASE => SortKind::NaturalCase,
        _ => SortKind::Regular,
    }
}

/// [`sort_table`] with the key/value choice, the direction and the
/// comparison as constants.
fn sort_table_as<C: ArrayContext + ?Sized, const BY_KEY: bool, const REVERSE: bool, const K: u8>(
    ctx: &mut C,
    ht: &mut HashTable,
    renumber: bool,
) -> RtResult<()> {
    let kind = const { kind_of(K) };
    let mut slot = ErrSlot::default();
    ht.sort_by(
        |ka, va, kb, vb| {
            // The pairs of ints, floats and strings (and the keys) compared
            // in place, without the context or the error slot (no
            // comparison runs once one has failed).
            if !slot.failed() {
                let fast = if BY_KEY {
                    fast_key_compare(kind, REVERSE, ka, kb)
                } else {
                    fast_data_compare(kind, REVERSE, va, vb)
                };
                if let Some(r) = fast {
                    return r;
                }
            }
            slot.run(|| {
                if BY_KEY {
                    compare_keys_by(ctx, kind, REVERSE, ka, kb)
                } else {
                    compare_data_by(ctx, kind, REVERSE, va, vb)
                }
            })
        },
        renumber,
    );
    slot.into_result()
}

#[inline(never)]
fn sort_table_dyn<C: ArrayContext + ?Sized>(
    ctx: &mut C,
    ht: &mut HashTable,
    by_key: bool,
    reverse: bool,
    kind: SortKind,
    renumber: bool,
) -> RtResult<()> {
    let mut slot = ErrSlot::default();
    ht.sort_by(
        |ka, va, kb, vb| {
            if !slot.failed() {
                let fast = if by_key {
                    fast_key_compare(kind, reverse, ka, kb)
                } else {
                    fast_data_compare(kind, reverse, va, vb)
                };
                if let Some(r) = fast {
                    return r;
                }
            }
            slot.run(|| {
                if by_key {
                    compare_keys_by(ctx, kind, reverse, ka, kb)
                } else {
                    compare_data_by(ctx, kind, reverse, va, vb)
                }
            })
        },
        renumber,
    );
    slot.into_result()
}

fn php_sort<C: ArrayContext + ?Sized>(
    ctx: &mut C,
    func: &str,
    array: &PhpRef,
    flags: i64,
    by_key: bool,
    reverse: bool,
    renumber: bool,
) -> RtResult<()> {
    let kind = SortKind::from_flags(flags);
    let live = match array.borrow().kind() {
        // (A single element is compared with nothing.)
        Kind::Array(a) => !by_key && a.len() > 1 && can_observe_sort(a),
        _ => return Err(not_array_error(func, 1, Some("array"), &array.get())),
    };
    if live {
        return sort_live(ctx, array, kind, reverse, renumber);
    }
    // No PHP code can run and nothing can reach the array while it is
    // sorted, so it is sorted outside the reference, separated first when
    // shared (`Z_PARAM_ARRAY_HT_EX(array, 0, 1)`).
    let mut work = match array.replace(Value::Null).into_owned() {
        Owned::Array(a) => a,
        other => {
            array.set(Value::from(other));
            return Ok(());
        }
    };
    let res = sort_table(ctx, work.make_mut(), by_key, reverse, kind, renumber);
    array.set(Value::Array(work));
    res
}

/// Whether anything can observe a value sort of `a` while it runs: PHP
/// code started by a comparison (`__toString`, a compare handler that
/// initializes a lazy object, an error handler for "Array to string
/// conversion") or a comparison reaching the array through a reference
/// (`$a[0] =& $a`). Only objects, arrays and references can lead there;
/// comparing scalars never runs PHP code. Key sorts compare keys only.
fn can_observe_sort(a: &ZArray) -> bool {
    a.values().any(|v| {
        matches!(
            v.kind(),
            Kind::Array(_) | Kind::Object(_) | Kind::Reference(_)
        )
    })
}

/// A value sort that PHP code or a self-reference may observe: php-src
/// sorts the live table that the variable keeps holding, with its hash
/// index reset (`zend_array_sort` on the by-reference argument). Here the
/// contents are sorted as a copy while the live table, its index reset
/// ([`ZArray::index_reset`]), stays visible: comparisons reaching the array
/// mid-sort see its elements and find none of its keys
/// (`Zend/tests/bug63882_2.phpt`); a write from PHP code separates it and
/// the sorted table is dropped (`Zend/tests/gh16648.phpt`).
#[inline(never)]
fn sort_live<C: ArrayContext + ?Sized>(
    ctx: &mut C,
    array: &PhpRef,
    kind: SortKind,
    reverse: bool,
    renumber: bool,
) -> RtResult<()> {
    let mut slot = ErrSlot::default();
    // The table becomes the variable's alone (`Z_PARAM_ARRAY_EX(array, 0,
    // 1)` separates it), then this call holds one more handle, as
    // `zend_array_sort`'s `GC_ADDREF`: a write meanwhile separates it.
    let orig = match array.borrow_mut().kind_mut() {
        KindMut::Array(mut a) => {
            a.make_mut();
            a.clone()
        }
        _ => return Ok(()),
    };
    let mut work: HashTable = (*orig).clone();
    // SAFETY: no borrow into the table is alive (the variable's ended
    // above), and `orig` keeps it shared, so nothing writes it in place
    // before the index is restored or the table freed.
    unsafe { orig.index_reset() };
    work.sort_by(
        |_, va, _, vb| slot.run(|| compare_data_by(ctx, kind, reverse, va, vb)),
        renumber,
    );
    let unchanged = array
        .try_borrow()
        .is_some_and(|v| matches!(v.kind(), Kind::Array(a) if ZArray::ptr_eq(a, &orig)));
    if !unchanged {
        // SAFETY: as above; whoever still holds the table finds its keys
        // again.
        unsafe { orig.index_restore() };
    }
    drop(orig);
    if unchanged {
        // Back into the same table, which keeps the positions of a
        // `foreach` by reference over it (`zend_hash_sort` sorts in place).
        let old = match array.borrow_mut().kind_mut() {
            KindMut::Array(mut a) => Some(a.make_mut().replace_contents(work)),
            _ => None,
        };
        // The old contents go after the borrow ends (php-src has no copy of
        // them: no possible roots).
        drop(old.map(|t| Lent::new(ZArray::from_table(t))));
    }
    slot.into_result()
}

/// `sort(array &$array, int $flags = SORT_REGULAR): true`.
pub fn sort<C: ArrayContext + ?Sized>(ctx: &mut C, array: &PhpRef, flags: i64) -> RtResult<()> {
    php_sort(ctx, "sort", array, flags, false, false, true)
}

/// `rsort(array &$array, int $flags = SORT_REGULAR): true`.
pub fn rsort<C: ArrayContext + ?Sized>(ctx: &mut C, array: &PhpRef, flags: i64) -> RtResult<()> {
    php_sort(ctx, "rsort", array, flags, false, true, true)
}

/// `asort(array &$array, int $flags = SORT_REGULAR): true`.
pub fn asort<C: ArrayContext + ?Sized>(ctx: &mut C, array: &PhpRef, flags: i64) -> RtResult<()> {
    php_sort(ctx, "asort", array, flags, false, false, false)
}

/// `arsort(array &$array, int $flags = SORT_REGULAR): true`.
pub fn arsort<C: ArrayContext + ?Sized>(ctx: &mut C, array: &PhpRef, flags: i64) -> RtResult<()> {
    php_sort(ctx, "arsort", array, flags, false, true, false)
}

/// `ksort(array &$array, int $flags = SORT_REGULAR): true`.
pub fn ksort<C: ArrayContext + ?Sized>(ctx: &mut C, array: &PhpRef, flags: i64) -> RtResult<()> {
    php_sort(ctx, "ksort", array, flags, true, false, false)
}

/// `krsort(array &$array, int $flags = SORT_REGULAR): true`.
pub fn krsort<C: ArrayContext + ?Sized>(ctx: &mut C, array: &PhpRef, flags: i64) -> RtResult<()> {
    php_sort(ctx, "krsort", array, flags, true, true, false)
}

/// `natsort(array &$array): true`.
pub fn natsort<C: ArrayContext + ?Sized>(ctx: &mut C, array: &PhpRef) -> RtResult<()> {
    php_sort(ctx, "natsort", array, SORT_NATURAL, false, false, false)
}

/// `natcasesort(array &$array): true`.
pub fn natcasesort<C: ArrayContext + ?Sized>(ctx: &mut C, array: &PhpRef) -> RtResult<()> {
    php_sort(
        ctx,
        "natcasesort",
        array,
        SORT_NATURAL | SORT_FLAG_CASE,
        false,
        false,
        false,
    )
}

/// Sorts a table with a user comparison (`zend_array_sort` with
/// `php_array_user_compare` / `php_array_user_key_compare`), for reuse by
/// SPL's `uasort`/`uksort`. `func` names the PHP function for the
/// bool-return deprecation.
pub fn user_sort_table<C: ArrayContext + ?Sized>(
    ctx: &mut C,
    func: &str,
    ht: &mut HashTable,
    callback: &mut Callback<'_, C>,
    by_key: bool,
    renumber: bool,
) -> RtResult<()> {
    let mut uc = UserCompare::new(func, callback);
    let mut slot = ErrSlot::default();
    ht.sort_by(
        |ka, va, kb, vb| {
            slot.run(|| {
                if by_key {
                    uc.compare(ctx, &ka.to_value(), &kb.to_value())
                } else {
                    uc.compare(ctx, va, vb)
                }
            })
        },
        renumber,
    );
    slot.into_result()
}

fn php_usort<C: ArrayContext + ?Sized>(
    ctx: &mut C,
    func: &str,
    array: &PhpRef,
    callback: &mut Callback<'_, C>,
    by_key: bool,
    renumber: bool,
) -> RtResult<()> {
    let arr = match array.get().into_owned() {
        Owned::Array(a) => a,
        other => return Err(not_array_error(func, 1, Some("array"), &Value::from(other))),
    };
    if arr.is_empty() {
        return Ok(());
    }
    // Copy the array so that in-place modifications are not visible to the
    // callback (`zend_array_dup`).
    let mut copy: HashTable = (*arr).clone();
    drop(arr);
    let res = user_sort_table(ctx, func, &mut copy, callback, by_key, renumber);
    // `zval_ptr_dtor(&garbage)`: the array sorted may be held elsewhere.
    let garbage = array.replace(Value::Array(ZArray::from_table(copy)));
    let shared = garbage.as_array().filter(|a| a.refcount() > 1);
    if let Some(a) = shared.filter(|a| a.gc_root_mark() == 0) {
        php_runtime::ref_roots::array_released(a);
    }
    res
}

/// `usort(array &$array, callable $callback): true`.
pub fn usort<C: ArrayContext + ?Sized>(
    ctx: &mut C,
    array: &PhpRef,
    callback: &mut Callback<'_, C>,
) -> RtResult<()> {
    php_usort(ctx, "usort", array, callback, false, true)
}

/// `uasort(array &$array, callable $callback): true`.
pub fn uasort<C: ArrayContext + ?Sized>(
    ctx: &mut C,
    array: &PhpRef,
    callback: &mut Callback<'_, C>,
) -> RtResult<()> {
    php_usort(ctx, "uasort", array, callback, false, false)
}

/// `uksort(array &$array, callable $callback): true`.
pub fn uksort<C: ArrayContext + ?Sized>(
    ctx: &mut C,
    array: &PhpRef,
    callback: &mut Callback<'_, C>,
) -> RtResult<()> {
    php_usort(ctx, "uksort", array, callback, true, false)
}

/// `array_multisort(&$array, &...$rest): true`.
///
/// `args` are the arguments as passed: arrays (by reference when the
/// caller passed a variable, `Value::Reference`, so the sorted result is
/// written back) and `SORT_*` flag integers. Arrays passed by value are
/// sorted but the result is discarded, as in PHP.
#[allow(clippy::too_many_lines)]
pub fn array_multisort<C: ArrayContext + ?Sized>(ctx: &mut C, args: &[Value]) -> RtResult<()> {
    const F: &str = "array_multisort";
    let name = |i: usize| if i == 0 { Some("array") } else { None };
    // (argument index, comparison kind, reverse)
    let mut arrays: Vec<usize> = Vec::new();
    let mut funcs: Vec<(SortKind, bool)> = Vec::new();
    let mut order_allowed = false;
    let mut type_allowed = false;
    let mut sort_order = SORT_ASC;
    let mut sort_type = SORT_REGULAR;
    for (i, arg) in args.iter().enumerate() {
        match crate::util::deref(arg).into_owned() {
            Owned::Array(_) => {
                if i > 0 {
                    funcs.push((SortKind::from_flags(sort_type), sort_order != SORT_ASC));
                    sort_order = SORT_ASC;
                    sort_type = SORT_REGULAR;
                }
                arrays.push(i);
                order_allowed = true;
                type_allowed = true;
            }
            Owned::Int(flag) => match flag & !SORT_FLAG_CASE {
                SORT_ASC | SORT_DESC => {
                    if order_allowed {
                        sort_order = if flag == SORT_DESC {
                            SORT_DESC
                        } else {
                            SORT_ASC
                        };
                        order_allowed = false;
                    } else {
                        return Err(arg_type_error(
                            F,
                            i + 1,
                            name(i),
                            "must be an array or a sort flag that has not already been specified",
                        ));
                    }
                }
                SORT_REGULAR | SORT_NUMERIC | SORT_STRING | SORT_NATURAL | SORT_LOCALE_STRING => {
                    if type_allowed {
                        sort_type = flag;
                        type_allowed = false;
                    } else {
                        return Err(arg_type_error(
                            F,
                            i + 1,
                            name(i),
                            "must be an array or a sort flag that has not already been specified",
                        ));
                    }
                }
                _ => {
                    return Err(arg_value_error(
                        F,
                        i + 1,
                        name(i),
                        "must be a valid sort flag",
                    ));
                }
            },
            _ => {
                return Err(arg_type_error(
                    F,
                    i + 1,
                    name(i),
                    "must be an array or a sort flag",
                ))
            }
        }
    }
    // (php-src reorders the arrays themselves: what these handles release
    // makes no possible root.)
    let tables: Vec<Lent<ZArray>> = arrays
        .iter()
        .map(|&i| match crate::util::deref(&args[i]).into_owned() {
            Owned::Array(a) => Lent::new(a),
            _ => Lent::new(ZArray::new()),
        })
        .collect();
    let Some(first) = tables.first() else {
        return Ok(());
    };
    let size = first.len();
    if tables.iter().any(|t| t.len() != size) {
        return Err(RuntimeError::ValueError(
            "Array sizes are inconsistent".to_string(),
        ));
    }
    if size == 0 {
        // Each argument was separated all the same (`SEPARATE_ARRAY`).
        drop(tables);
        for &i in &arrays {
            if let Kind::Reference(r) = args[i].kind() {
                let _ = r.borrow_mut().as_array_mut();
            }
        }
        return Ok(());
    }
    funcs.push((SortKind::from_flags(sort_type), sort_order != SORT_ASC));

    // One list of scalars: sorted in place like `sort()` (no column copies;
    // scalar comparisons run no user code, so the variable can be emptied
    // meanwhile).
    if let ([argi], [table]) = (arrays.as_slice(), tables.as_slice()) {
        if let (Kind::Reference(r), true) = (args[*argi].kind(), table.is_packed()) {
            let scalars = table.values().all(Value::is_plain);
            if scalars {
                let (kind, reverse) = funcs[0];
                drop(tables);
                let taken = std::mem::replace(&mut *r.borrow_mut(), Value::Null);
                return match taken.into_owned() {
                    Owned::Array(mut work) => {
                        let res = sort_table(ctx, work.make_mut(), false, reverse, kind, true);
                        *r.borrow_mut() = Value::Array(work);
                        res
                    }
                    other => {
                        let other = Value::from(other);
                        *r.borrow_mut() = other;
                        Ok(())
                    }
                };
            }
        }
    }

    // rows[k][i] = (key, value) of the k-th element of array i.
    let columns: Vec<Vec<(&ArrayKey, &Value)>> =
        tables.iter().map(|t| t.iter().collect()).collect();
    let mut order: Vec<usize> = (0..size).collect();
    let mut slot = ErrSlot::default();
    zend_sort(&mut order, &mut |&a: &usize, &b: &usize| {
        slot.run(|| {
            for (i, &(kind, reverse)) in funcs.iter().enumerate() {
                let r = compare_data_by(ctx, kind, reverse, columns[i][a].1, columns[i][b].1)?;
                if r != 0 {
                    return Ok(if r > 0 { 1 } else { -1 });
                }
            }
            Ok(i32::from(a > b) - i32::from(a < b))
        })
    });
    if let Some(e) = slot.0 {
        return Err(e);
    }
    for (i, &argi) in arrays.iter().enumerate() {
        // `SEPARATE_ARRAY`: where the variable shares its array, the copy
        // gets the value of a reference only that array holds. (`tables`
        // has a handle for each argument, next to the variables'.)
        let own = tables.iter().filter(|t| ZArray::ptr_eq(t, &tables[i]));
        let element = if tables[i].refcount() as usize > own.count() + 1 {
            copy_elem
        } else {
            clone_val
        };
        let packed = tables[i].is_packed();
        let out = if packed {
            // A list: the values in their new order, built to size.
            let col = &columns[i];
            ZArray::from_list_sized(size, order.iter().map(|&k| element(col[k].1)))
        } else {
            let mut out = HashTable::with_capacity(size);
            let mut n: i64 = 0;
            for &k in &order {
                let (key, val) = columns[i][k];
                match key.kind() {
                    KeyRef::Str(s) => {
                        out.insert(ArrayKey::Str(s.clone()), element(val));
                    }
                    KeyRef::Int(_) => {
                        out.insert(ArrayKey::Int(n), element(val));
                        n += 1;
                    }
                }
            }
            out.set_next_free_element(i64::try_from(size).unwrap_or(i64::MAX));
            ZArray::from_table(out)
        };
        if let Kind::Reference(r) = args[argi].kind() {
            // PHP restructures the original tables in place; when user code
            // (an object comparison) replaced the variable meanwhile, the
            // result is lost with the old table (gh22678).
            let unchanged = r.try_borrow().is_some_and(
                |v| matches!(v.kind(), Kind::Array(a) if ZArray::ptr_eq(a, &tables[i])),
            );
            if unchanged {
                r.set(Value::Array(out));
            }
        }
    }
    Ok(())
}
