// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! `array_merge`, `array_merge_recursive`, `array_replace`,
//! `array_replace_recursive`.

use crate::util::{cannot_add_element, copy_elem, deref, not_array_error, Guard};
use crate::HT_MAX_SIZE;
use php_runtime::{ArrayKey, HashTable, RtResult, RuntimeContext, RuntimeError, Value, ZArray};
use php_runtime::{KeyRef, Kind, Owned};

/// Checks that every argument is an array; `first_name` is the declared
/// name of the first parameter (`None` when it is variadic).
fn arrays<'a>(
    func: &str,
    args: &'a [Value],
    first_name: Option<&str>,
) -> RtResult<Vec<&'a ZArray>> {
    args.iter()
        .enumerate()
        .map(|(i, a)| match a.kind() {
            Kind::Array(t) => Ok(t),
            _ => Err(not_array_error(
                func,
                i + 1,
                if i == 0 { first_name } else { None },
                a,
            )),
        })
        .collect()
}

fn too_many() -> RuntimeError {
    RuntimeError::Error(format!(
        "The total number of elements must be lower than {HT_MAX_SIZE}"
    ))
}

/// `php_array_merge`: appends `src` to `dest` (string keys overwrite,
/// integer keys are renumbered).
pub fn php_array_merge(dest: &mut HashTable, src: &HashTable) -> RtResult<()> {
    dest.merge_next(src).map_err(|_| cannot_add_element())
}

/// `php_array_merge_wrapper` with two arrays, one of them empty: the other
/// one itself (`RETURN_COPY`) when it is a list without holes, or a hash
/// whose keys are all strings (a table without its block counts as a hash
/// here, as php-src's `HT_IS_PACKED` reads it).
#[must_use]
pub fn merge_two_shared<'a>(a: &'a ZArray, b: &'a ZArray) -> Option<&'a ZArray> {
    let ret = if a.is_empty() {
        b
    } else if b.is_empty() {
        a
    } else {
        return None;
    };
    let shared = if ret.is_packed_initialized() {
        ret.is_without_holes()
    } else {
        ret.keys().all(|k| matches!(k.kind(), KeyRef::Str(_)))
    };
    shared.then_some(ret)
}

/// Whether `php_array_merge_wrapper`'s result is the lists' values copied
/// in order ([`HashTable::concat_lists`]): every array a list, and the
/// first one with its block (`HT_IS_PACKED`; the result takes its layout
/// from the first array), unless there is nothing to copy at all.
#[must_use]
pub fn merges_as_lists<'a>(mut tables: impl Iterator<Item = &'a HashTable>, total: usize) -> bool {
    let Some(first) = tables.next() else {
        return false;
    };
    (total == 0 || first.is_packed_initialized())
        && first.is_packed()
        && tables.all(HashTable::is_packed)
}

/// The table `php_array_merge_wrapper` merges into: a list when the first
/// array is one (`zend_hash_real_init_packed`), else a hash
/// (`zend_hash_real_init_mixed`).
fn merge_dest(first: &HashTable, size: usize) -> HashTable {
    if first.is_packed_initialized() {
        HashTable::with_capacity(size)
    } else {
        HashTable::with_capacity_mixed(size)
    }
}

/// Direct `array_merge` over already-validated [`ZArray`] references without
/// cloning argument handles or creating a `RuntimeContext`.
pub fn array_merge_tables(tables: &[&ZArray]) -> RtResult<ZArray> {
    if tables.is_empty() {
        return Ok(ZArray::new());
    }
    let count: u64 = tables.iter().map(|a| a.len() as u64).sum();
    if count >= u64::from(HT_MAX_SIZE) {
        return Err(too_many());
    }
    if let [a, b] = tables {
        if let Some(ret) = merge_two_shared(a, b) {
            return Ok(ret.clone());
        }
    }
    let size = usize::try_from(count).unwrap_or(0);
    if merges_as_lists(tables.iter().map(|t| t.table()), size) {
        if size == 0 || tables.iter().all(|t| t.is_without_holes()) {
            return Ok(ZArray::from_table(HashTable::concat_lists(
                size,
                tables.iter().map(|t| t.table()),
            )));
        }
        return Ok(ZArray::from_list_sized(
            size,
            tables.iter().flat_map(|t| t.values()).map(copy_elem),
        ));
    }
    let (&src, rest) = tables.split_first().unwrap();
    let mut dest = merge_dest(src, size);
    dest.merge_first(src);
    for &a in rest {
        dest.merge_next(a).map_err(|_| cannot_add_element())?;
    }
    Ok(ZArray::from_table(dest))
}

/// [`array_merge_tables`] of two arrays that are neither empty
/// ([`merge_two_shared`]) nor both lists ([`merges_as_lists`]), which the
/// caller has looked at. `None` when the result is too large or has no
/// next index: [`array_merge_tables`] reports it.
#[must_use]
pub fn merge_two_mixed(a: &ZArray, b: &ZArray) -> Option<ZArray> {
    let size = a.len() + b.len();
    if size as u64 >= u64::from(HT_MAX_SIZE) {
        return None;
    }
    let mut dest = merge_dest(a, size);
    dest.merge_first(a);
    dest.merge_next(b).ok()?;
    Some(ZArray::from_table(dest))
}

/// `php_array_merge_recursive`.
pub fn php_array_merge_recursive<C: RuntimeContext + ?Sized>(
    ctx: &mut C,
    dest: &mut HashTable,
    src: &HashTable,
) -> RtResult<()> {
    merge_recursive(ctx, dest, src, &mut Guard::default())
}

fn merge_recursive<C: RuntimeContext + ?Sized>(
    ctx: &mut C,
    dest: &mut HashTable,
    src: &HashTable,
    guard: &mut Guard,
) -> RtResult<()> {
    for (k, src_entry) in src {
        let KeyRef::Str(s) = k.kind() else {
            dest.push(copy_elem(src_entry))
                .map_err(|_| cannot_add_element())?;
            continue;
        };
        let Some(dest_entry) = dest.get(k).cloned() else {
            let _ = dest.add(ArrayKey::Str(s.clone()), copy_elem(src_entry));
            continue;
        };
        let src_zval = deref(src_entry);
        let thash = match deref(&dest_entry).into_owned() {
            Owned::Array(a) => Some(a.addr()),
            _ => None,
        };
        if thash.is_some_and(|t| guard.contains(t)) {
            return Err(RuntimeError::Error("Recursion detected".to_string()));
        }
        let mut new_dest = if dest_entry.is_null() {
            let mut t = HashTable::with_capacity(1);
            let _ = t.push(Value::Null);
            ZArray::from_table(t)
        } else {
            dest_entry.to_array(ctx)?
        };
        drop(dest_entry);
        let src_zval = if src_zval.ty() == php_runtime::ty::OBJECT {
            Value::Array(src_zval.to_array(ctx)?)
        } else {
            src_zval
        };
        if let Kind::Array(sa) = src_zval.kind() {
            if let Some(t) = thash {
                guard.push(t);
            }
            let r = merge_recursive(ctx, new_dest.make_mut(), sa, guard);
            if let Some(t) = thash {
                guard.pop(t);
            }
            r?;
        } else {
            new_dest
                .make_mut()
                .push(src_zval)
                .map_err(|_| cannot_add_element())?;
        }
        dest.insert(ArrayKey::Str(s.clone()), Value::Array(new_dest));
    }
    Ok(())
}

fn merge_wrapper<C: RuntimeContext + ?Sized>(
    ctx: &mut C,
    func: &str,
    args: &[Value],
    recursive: bool,
) -> RtResult<ZArray> {
    if args.is_empty() {
        return Ok(ZArray::new());
    }
    // `Z_PARAM_VARIADIC('+')` + the type check of each argument, without
    // collecting them into a vector first.
    check_arrays(func, args, None)?;
    let tables = || args.iter().filter_map(as_table);
    let count: u64 = tables().map(|a| a.len() as u64).sum();
    if count >= u64::from(HT_MAX_SIZE) {
        return Err(too_many());
    }
    if let [av, bv] = args {
        if let (Kind::Array(a), Kind::Array(b)) = (av.kind(), bv.kind()) {
            if let Some(ret) = merge_two_shared(a, b) {
                return Ok(ret.clone());
            }
        }
    }
    let size = usize::try_from(count).unwrap_or(0);
    // Lists only: every key is renumbered, so the result is their values
    // in order, the list filled to size (`ZEND_HASH_FILL_PACKED`).
    if merges_as_lists(tables().map(ZArray::table), size) {
        if size == 0 || tables().all(|t| t.is_without_holes()) {
            return Ok(ZArray::from_table(HashTable::concat_lists(
                size,
                tables().map(ZArray::table),
            )));
        }
        return Ok(ZArray::from_list_sized(
            size,
            tables().flat_map(|t| t.values()).map(copy_elem),
        ));
    }
    let mut rest = tables();
    let Some(src) = rest.next() else {
        return Ok(ZArray::new());
    };
    // `array_init_size(return_value, count)`, then
    // `zend_hash_real_init_mixed(dest)` for a first array that is a hash:
    // its keys are appended (`_zend_hash_append`), being distinct.
    let mut dest = merge_dest(src, size);
    dest.merge_first(src);
    for a in rest {
        if recursive {
            php_array_merge_recursive(ctx, &mut dest, a)?;
        } else {
            php_array_merge(&mut dest, a)?;
        }
    }
    Ok(ZArray::from_table(dest))
}

/// The array an argument holds (checked by [`check_arrays`]).
fn as_table(v: &Value) -> Option<&ZArray> {
    match v.kind() {
        Kind::Array(t) => Some(t),
        _ => None,
    }
}

/// [`arrays`]' type check alone: the error for the first argument that
/// is not an array.
fn check_arrays(func: &str, args: &[Value], first_name: Option<&str>) -> RtResult<()> {
    for (i, a) in args.iter().enumerate() {
        if !matches!(a.kind(), Kind::Array(_)) {
            return Err(not_array_error(
                func,
                i + 1,
                if i == 0 { first_name } else { None },
                a,
            ));
        }
    }
    Ok(())
}

/// `array_merge(array ...$arrays): array`.
pub fn array_merge<C: RuntimeContext + ?Sized>(ctx: &mut C, args: &[Value]) -> RtResult<ZArray> {
    merge_wrapper(ctx, "array_merge", args, false)
}

/// `array_merge_recursive(array ...$arrays): array`.
pub fn array_merge_recursive<C: RuntimeContext + ?Sized>(
    ctx: &mut C,
    args: &[Value],
) -> RtResult<ZArray> {
    merge_wrapper(ctx, "array_merge_recursive", args, true)
}

/// `php_array_replace_recursive`.
pub fn php_array_replace_recursive(dest: &mut HashTable, src: &HashTable) -> RtResult<()> {
    replace_recursive(dest, src, &mut Guard::default())
}

fn replace_recursive(dest: &mut HashTable, src: &HashTable, guard: &mut Guard) -> RtResult<()> {
    for (k, src_entry) in src {
        let src_zval = deref(src_entry);
        if !matches!(src_zval.kind(), Kind::Array(_)) {
            // (Whatever is there: replaced, no key or old value copied.)
            match k.kind() {
                KeyRef::Int(i) => drop(dest.insert_int(*i, copy_elem(src_entry))),
                KeyRef::Str(s) => drop(dest.insert_str_raw_ref(s, copy_elem(src_entry))),
            }
            continue;
        }
        let dest_entry = dest.get(k).cloned();
        let (Kind::Array(sa), Some(dest_entry)) = (src_zval.kind(), dest_entry) else {
            dest.insert(k.clone(), copy_elem(src_entry));
            continue;
        };
        let Owned::Array(da) = deref(&dest_entry).into_owned() else {
            dest.insert(k.clone(), copy_elem(src_entry));
            continue;
        };
        let same_ref = match (src_entry.kind(), &dest_entry.kind()) {
            (Kind::Reference(a), Kind::Reference(b)) => {
                php_runtime::PhpRef::ptr_eq(a, b) && a.refcount() % 2 == 1
            }
            _ => false,
        };
        if guard.contains(da.addr()) || guard.contains(sa.addr()) || same_ref {
            return Err(RuntimeError::Error("Recursion detected".to_string()));
        }
        drop(dest_entry);
        // SEPARATE_ZVAL: the destination slot gets its own copy (a reference
        // in the slot is broken).
        let mut new_dest = da;
        new_dest.make_mut();
        let (dk, sk) = (new_dest.addr(), sa.addr());
        guard.push(dk);
        guard.push(sk);
        let r = replace_recursive(new_dest.make_mut(), sa, guard);
        guard.pop(sk);
        guard.pop(dk);
        dest.insert(k.clone(), Value::Array(new_dest));
        r?;
    }
    Ok(())
}

fn replace_wrapper(func: &str, args: &[Value], recursive: bool) -> RtResult<ZArray> {
    let tables = arrays(func, args, Some("array"))?;
    let Some(first) = tables.first() else {
        return Ok(ZArray::new());
    };
    let mut dest: HashTable = (***first).clone();
    for a in &tables[1..] {
        if recursive {
            php_array_replace_recursive(&mut dest, a)?;
        } else {
            replace_into(&mut dest, a);
        }
    }
    Ok(ZArray::from_table(dest))
}

/// `zend_hash_merge(dest, src, zval_add_ref, 1)`: every member of `src`
/// overwrites `dest`'s under the same key.
fn replace_into(dest: &mut HashTable, src: &HashTable) {
    // A list's keys are its positions: no key is built per element.
    if src.is_packed() && src.is_list() {
        for (i, v) in (0i64..).zip(src.values()) {
            drop(dest.insert_int(i, copy_elem(v)));
        }
        return;
    }
    for (k, v) in src {
        match k.kind() {
            KeyRef::Int(i) => drop(dest.insert_int(*i, copy_elem(v))),
            KeyRef::Str(s) => drop(dest.insert_str_raw_ref(s, copy_elem(v))),
        }
    }
}

/// `array_replace()` of arrays the caller holds already: a copy of
/// `first` with each of `rest` replaced into it in turn. The same result as
/// [`array_replace`] of the values, without collecting them first.
#[must_use]
pub fn array_replace_tables(first: &HashTable, rest: &[&HashTable]) -> ZArray {
    let mut dest = first.clone();
    for a in rest {
        replace_into(&mut dest, a);
    }
    ZArray::from_table(dest)
}

/// `array_replace(array $array, array ...$replacements): array`.
pub fn array_replace(args: &[Value]) -> RtResult<ZArray> {
    replace_wrapper("array_replace", args, false)
}

/// `array_replace_recursive(array $array, array ...$replacements): array`.
pub fn array_replace_recursive(args: &[Value]) -> RtResult<ZArray> {
    replace_wrapper("array_replace_recursive", args, true)
}
