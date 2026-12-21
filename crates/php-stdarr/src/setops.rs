// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! `array_unique` and the `array_intersect*` / `array_diff*` families.
//!
//! The sort-based algorithms (`php_array_intersect`, `php_array_diff`) are
//! ported step by step, including the order in which comparison callbacks
//! are invoked and PHP's quirk of selecting the user callback through a
//! single global slot (`BG(user_compare_fci)`), which is observable in
//! `array_uintersect_uassoc` / `array_udiff_uassoc`.

use crate::compare::{
    compare_data_by, data_compare_string, key_compare_string, SortKind, UserCompare,
};
use crate::util::{add_new, copy_elem, not_array_error, ErrSlot};
use crate::{ArrayContext, Callback, HT_MAX_SIZE, SORT_STRING};
use php_runtime::sort::zend_sort;
use php_runtime::{
    ArrayKey, HashTable, RtResult, RuntimeContext, RuntimeError, Value, ZArray, ZStr,
};
use php_runtime::{Kind, KindMut, Owned};

/// A set of strings: php-src's `seen` / `exclude` tables
/// (`zend_hash_init(&seen, n, ...)` + `zend_hash_add_empty_element`),
/// a hash table keyed by each string verbatim and placed by the hash the
/// string already carries. A `HashSet<Vec<u8>>` hashed every string
/// again with `SipHash` and copied it into a new vector: ~250 instructions
/// an element of an `array_unique()`.
struct StrSet(HashTable);

impl StrSet {
    /// An empty set with room for `n` strings.
    fn with_capacity(n: usize) -> Self {
        Self(HashTable::with_capacity_mixed(n))
    }

    /// Whether `s` is in the set.
    fn contains(&self, s: &ZStr) -> bool {
        self.0.get_str(s).is_some()
    }

    /// Adds `s`; `false` when it was there already.
    fn insert(&mut self, s: ZStr) -> bool {
        if self.0.get_str(&s).is_some() {
            return false;
        }
        self.0.add_new_str(s, Value::Null);
        true
    }
}

// ---------------------------------------------------------------------------
// array_unique
// ---------------------------------------------------------------------------

/// `array_unique(array $array, int $flags = SORT_STRING): array`.
pub fn array_unique<C: ArrayContext + ?Sized>(
    ctx: &mut C,
    array: &ZArray,
    flags: i64,
) -> RtResult<ZArray> {
    if array.len() <= 1 {
        return Ok(array.clone());
    }
    if flags == SORT_STRING {
        let mut seen = StrSet::with_capacity(array.len());
        // Room for every element up front, as the list or hash the keys
        // will make, so the first insert does not take the slow path.
        let mut out = if array.is_packed() {
            HashTable::with_capacity_packed(array.len())
        } else {
            HashTable::with_capacity_mixed(array.len())
        };
        for (k, v) in array {
            let s = match v.kind() {
                Kind::Str(s) => s.clone(),
                Kind::Int(i) => php_runtime::convert::long_to_zstr(*i),
                _ => v.to_zstr(ctx)?,
            };
            if seen.insert(s) {
                add_new(&mut out, k, copy_elem(v));
            }
        }
        return Ok(ZArray::from_table(out));
    }
    let kind = SortKind::from_flags(flags);
    let mut result: HashTable = (**array).clone();
    let mut items: Vec<(ArrayKey, Value, usize)> = array
        .iter()
        .enumerate()
        .map(|(i, (k, v))| (k.clone(), v.clone(), i))
        .collect();
    let mut slot = ErrSlot::default();
    zend_sort(
        &mut items,
        &mut |a: &(ArrayKey, Value, usize), b: &(ArrayKey, Value, usize)| {
            slot.run(|| compare_data_by(ctx, kind, false, &a.1, &b.1))
        },
    );
    if let Some(e) = slot.0 {
        return Err(e);
    }
    let mut lastkept = 0usize;
    for cmpdata in 1..items.len() {
        let c =
            slot.run(|| compare_data_by(ctx, kind, false, &items[lastkept].1, &items[cmpdata].1));
        if c != 0 {
            lastkept = cmpdata;
        } else {
            let p = if items[lastkept].2 > items[cmpdata].2 {
                let p = lastkept;
                lastkept = cmpdata;
                p
            } else {
                cmpdata
            };
            result.remove(&items[p].0);
        }
    }
    slot.into_result()?;
    Ok(ZArray::from_table(result))
}

// ---------------------------------------------------------------------------
// Shared machinery
// ---------------------------------------------------------------------------

/// Checks that every argument is an array (`zend_argument_type_error`).
fn check_arrays<'a>(func: &str, args: &'a [Value]) -> RtResult<Vec<&'a ZArray>> {
    args.iter()
        .enumerate()
        .map(|(i, a)| match a.kind() {
            Kind::Array(t) => Ok(t),
            _ => Err(not_array_error(
                func,
                i + 1,
                if i == 0 { Some("array") } else { None },
                a,
            )),
        })
        .collect()
}

/// [`check_arrays`] without collecting the tables: the first one.
fn check_first_array<'a>(func: &str, args: &'a [Value]) -> RtResult<&'a ZArray> {
    let mut first = None;
    for (i, a) in args.iter().enumerate() {
        match a.kind() {
            Kind::Array(t) => {
                first.get_or_insert(t);
            }
            _ => {
                return Err(not_array_error(
                    func,
                    i + 1,
                    if i == 0 { Some("array") } else { None },
                    a,
                ))
            }
        }
    }
    first.ok_or_else(|| RuntimeError::TypeError(format!("{func}(): requires at least one array")))
}

/// How data (values) are compared.
enum DataCmp<'a, 'b, C: ?Sized> {
    /// Keys only (`*_key` functions).
    None,
    /// `string_compare_function`.
    Internal,
    /// A user callback.
    User(&'a mut Callback<'b, C>),
}

/// `php_array_intersect_key` / `php_array_diff_key`: hash lookups of the
/// keys of the first array in the others, optionally comparing data.
fn key_based<C: RuntimeContext + ?Sized>(
    ctx: &mut C,
    func: &str,
    args: &[Value],
    mut data: DataCmp<'_, '_, C>,
    intersect: bool,
) -> RtResult<ZArray> {
    let first = check_first_array(func, args)?;
    let others = &args[1..];
    let mut out = HashTable::with_capacity(first.len());
    for (k, raw) in first {
        let mut ok = true;
        for other in others {
            let Kind::Array(other) = other.kind() else {
                continue;
            };
            let matched = match other.get(k) {
                None => false,
                Some(d) => match &mut data {
                    DataCmp::None => true,
                    // Two strings or two integers: equal as strings iff equal.
                    DataCmp::Internal => match (raw.kind(), d.kind()) {
                        (Kind::Str(a), Kind::Str(b)) => a == b,
                        (Kind::Int(a), Kind::Int(b)) => a == b,
                        _ => data_compare_string(ctx, &copy_elem(raw), d)? == 0,
                    },
                    DataCmp::User(cb) => {
                        let mut uc = UserCompare::new(func, &mut **cb);
                        uc.compare_plain(ctx, &copy_elem(raw), d)? == 0
                    }
                },
            };
            if intersect && !matched {
                ok = false;
                break;
            }
            if !intersect && matched {
                ok = false;
                break;
            }
        }
        if ok {
            add_new(&mut out, k, copy_elem(raw));
        }
    }
    Ok(ZArray::from_table(out))
}

/// `INTERSECT_NORMAL` / `DIFF_NORMAL` (values), `*_KEY` (keys only) or
/// `*_ASSOC` (keys, then values).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Behavior {
    Normal,
    Key,
    Assoc,
}

/// The comparison state of `php_array_intersect` / `php_array_diff`.
struct Cmps<'a, 'b, C: ?Sized> {
    func: &'a str,
    data_cb: Option<&'a mut Callback<'b, C>>,
    key_cb: Option<&'a mut Callback<'b, C>>,
    /// Which callback `BG(user_compare_fci)` currently holds.
    current_is_key: bool,
    warned: bool,
    slot: ErrSlot,
}

impl<C: ArrayContext + ?Sized> Cmps<'_, '_, C> {
    fn user(&mut self, ctx: &mut C, a: &Value, b: &Value) -> i32 {
        let (func, warned) = (self.func, &mut self.warned);
        let cb = if self.current_is_key {
            self.key_cb.as_deref_mut().or(self.data_cb.as_deref_mut())
        } else {
            self.data_cb.as_deref_mut().or(self.key_cb.as_deref_mut())
        };
        let Some(cb) = cb else { return 0 };
        self.slot.run(|| {
            let mut uc = UserCompare::new(func, cb);
            uc.warned = *warned;
            let r = uc.compare(ctx, a, b);
            *warned = uc.warned;
            r
        })
    }

    fn data(&mut self, ctx: &mut C, a: &(ArrayKey, Value), b: &(ArrayKey, Value)) -> i32 {
        if self.data_cb.is_some() {
            self.user(ctx, &a.1, &b.1)
        } else {
            self.slot.run(|| data_compare_string(ctx, &a.1, &b.1))
        }
    }

    fn key(&mut self, ctx: &mut C, a: &(ArrayKey, Value), b: &(ArrayKey, Value)) -> i32 {
        if self.key_cb.is_some() {
            self.user(ctx, &a.0.to_value(), &b.0.to_value())
        } else {
            key_compare_string(&a.0, &b.0)
        }
    }
}

type List = Vec<(ArrayKey, Value)>;

/// Builds and sorts the per-argument bucket buckets.
fn sorted_lists<C: ArrayContext + ?Sized>(
    ctx: &mut C,
    tables: &[&ZArray],
    behavior: Behavior,
    cmps: &mut Cmps<'_, '_, C>,
) -> Vec<List> {
    let mut buckets = Vec::with_capacity(tables.len());
    for a in tables {
        let mut list: List = a.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        if list.len() > 1 {
            if behavior == Behavior::Normal {
                zend_sort(
                    &mut list,
                    &mut |x: &(ArrayKey, Value), y: &(ArrayKey, Value)| cmps.data(ctx, x, y),
                );
            } else {
                zend_sort(
                    &mut list,
                    &mut |x: &(ArrayKey, Value), y: &(ArrayKey, Value)| cmps.key(ctx, x, y),
                );
            }
        }
        buckets.push(list);
    }
    buckets
}

/// Port of `php_array_intersect`.
#[allow(clippy::too_many_lines)]
fn intersect_generic<'b, C: ArrayContext + ?Sized>(
    ctx: &mut C,
    func: &str,
    args: &[Value],
    behavior: Behavior,
    data_cb: Option<&mut Callback<'b, C>>,
    key_cb: Option<&mut Callback<'b, C>>,
) -> RtResult<ZArray> {
    let key_user = key_cb.is_some();
    let data_user = data_cb.is_some();
    let mut cmps = Cmps {
        func,
        data_cb,
        key_cb,
        current_is_key: behavior != Behavior::Normal && key_user,
        warned: false,
        slot: ErrSlot::default(),
    };
    let tables = check_arrays(func, args)?;
    let buckets = sorted_lists(ctx, &tables, behavior, &mut cmps);
    let mut result: HashTable = (**tables[0]).clone();
    let n_args = buckets.len();
    let sizes: Vec<usize> = buckets.iter().map(Vec::len).collect();
    let mut ptrs = vec![0usize; n_args];
    let mut c: i32 = 0;
    'outer: while ptrs[0] < sizes[0] {
        if behavior != Behavior::Normal && key_user {
            cmps.current_is_key = true;
        }
        let mut i = 1;
        while i < n_args {
            if behavior == Behavior::Normal {
                while ptrs[i] < sizes[i] {
                    c = cmps.data(ctx, &buckets[0][ptrs[0]], &buckets[i][ptrs[i]]);
                    if c <= 0 {
                        break;
                    }
                    ptrs[i] += 1;
                }
            } else {
                while ptrs[i] < sizes[i] {
                    c = cmps.key(ctx, &buckets[0][ptrs[0]], &buckets[i][ptrs[i]]);
                    if c <= 0 {
                        break;
                    }
                    ptrs[i] += 1;
                }
                if c == 0 && ptrs[i] < sizes[i] && behavior == Behavior::Assoc {
                    if data_user {
                        cmps.current_is_key = false;
                    }
                    if cmps.data(ctx, &buckets[0][ptrs[0]], &buckets[i][ptrs[i]]) != 0 {
                        c = 1;
                        if key_user {
                            cmps.current_is_key = true;
                        }
                    }
                }
            }
            if ptrs[i] == sizes[i] {
                while ptrs[0] < sizes[0] {
                    result.remove(&buckets[0][ptrs[0]].0);
                    ptrs[0] += 1;
                }
                break 'outer;
            }
            if c != 0 {
                break;
            }
            ptrs[i] += 1;
            i += 1;
        }
        if c != 0 {
            loop {
                result.remove(&buckets[0][ptrs[0]].0);
                ptrs[0] += 1;
                if ptrs[0] == sizes[0] {
                    break 'outer;
                }
                if behavior == Behavior::Normal {
                    if cmps.data(ctx, &buckets[0][ptrs[0]], &buckets[i][ptrs[i]]) >= 0 {
                        break;
                    }
                } else {
                    break;
                }
            }
        } else {
            loop {
                ptrs[0] += 1;
                if ptrs[0] == sizes[0] {
                    break 'outer;
                }
                if behavior == Behavior::Normal {
                    if cmps.data(ctx, &buckets[0][ptrs[0] - 1], &buckets[0][ptrs[0]]) != 0 {
                        break;
                    }
                } else {
                    break;
                }
            }
        }
    }
    cmps.slot.into_result()?;
    Ok(ZArray::from_table(result))
}

/// Port of `php_array_diff`.
#[allow(clippy::too_many_lines)]
fn diff_generic<'b, C: ArrayContext + ?Sized>(
    ctx: &mut C,
    func: &str,
    args: &[Value],
    behavior: Behavior,
    data_cb: Option<&mut Callback<'b, C>>,
    key_cb: Option<&mut Callback<'b, C>>,
) -> RtResult<ZArray> {
    let key_user = key_cb.is_some();
    let data_user = data_cb.is_some();
    let mut cmps = Cmps {
        func,
        data_cb,
        key_cb,
        current_is_key: behavior != Behavior::Normal && key_user,
        warned: false,
        slot: ErrSlot::default(),
    };
    let tables = check_arrays(func, args)?;
    let buckets = sorted_lists(ctx, &tables, behavior, &mut cmps);
    let mut result: HashTable = (**tables[0]).clone();
    let n_args = buckets.len();
    let sizes: Vec<usize> = buckets.iter().map(Vec::len).collect();
    let mut ptrs = vec![0usize; n_args];
    'outer: while ptrs[0] < sizes[0] {
        if behavior != Behavior::Normal && key_user {
            cmps.current_is_key = true;
        }
        let mut c: i32 = 1;
        for i in 1..n_args {
            let mut ptr = ptrs[i];
            if behavior == Behavior::Normal {
                while ptrs[i] < sizes[i] {
                    c = cmps.data(ctx, &buckets[0][ptrs[0]], &buckets[i][ptrs[i]]);
                    if c <= 0 {
                        break;
                    }
                    ptrs[i] += 1;
                }
            } else {
                while ptr < sizes[i] {
                    c = cmps.key(ctx, &buckets[0][ptrs[0]], &buckets[i][ptr]);
                    if c == 0 {
                        break;
                    }
                    ptr += 1;
                }
            }
            if c == 0 {
                match behavior {
                    Behavior::Normal => {
                        if ptrs[i] < sizes[i] {
                            ptrs[i] += 1;
                        }
                        break;
                    }
                    Behavior::Assoc => {
                        if ptr < sizes[i] {
                            if data_user {
                                cmps.current_is_key = false;
                            }
                            if cmps.data(ctx, &buckets[0][ptrs[0]], &buckets[i][ptr]) != 0 {
                                c = -1;
                                if key_user {
                                    cmps.current_is_key = true;
                                }
                            } else {
                                break;
                            }
                        }
                    }
                    Behavior::Key => break,
                }
            }
        }
        if c == 0 {
            loop {
                result.remove(&buckets[0][ptrs[0]].0);
                ptrs[0] += 1;
                if ptrs[0] == sizes[0] {
                    break 'outer;
                }
                if behavior == Behavior::Normal {
                    if cmps.data(ctx, &buckets[0][ptrs[0] - 1], &buckets[0][ptrs[0]]) != 0 {
                        break;
                    }
                } else {
                    break;
                }
            }
        } else {
            loop {
                ptrs[0] += 1;
                if ptrs[0] == sizes[0] {
                    break 'outer;
                }
                if behavior == Behavior::Normal {
                    if cmps.data(ctx, &buckets[0][ptrs[0] - 1], &buckets[0][ptrs[0]]) != 0 {
                        break;
                    }
                } else {
                    break;
                }
            }
        }
    }
    cmps.slot.into_result()?;
    Ok(ZArray::from_table(result))
}

// ---------------------------------------------------------------------------
// array_intersect family
// ---------------------------------------------------------------------------

/// `php_array_intersect_get_key`: the set key of a value (its string
/// conversion under symbol-table normalization).
fn value_set_key<C: RuntimeContext + ?Sized>(ctx: &mut C, v: &Value) -> RtResult<ArrayKey> {
    Ok(match crate::util::deref(v).into_owned() {
        Owned::Int(i) => ArrayKey::Int(i),
        Owned::Str(s) => ArrayKey::from_zstr(&s),
        other => ArrayKey::from_zstr(&Value::from(other).to_zstr(ctx)?),
    })
}

/// `php_array_intersect_hash` (master's hash-based `array_intersect()`).
fn intersect_hash<C: RuntimeContext + ?Sized>(ctx: &mut C, tables: &[&ZArray]) -> RtResult<ZArray> {
    let mut result: HashTable = (**tables[0]).clone();
    if tables.iter().any(|a| a.is_empty()) {
        let keys: Vec<ArrayKey> = result.keys().cloned().collect();
        for k in &keys {
            result.remove(k);
        }
        return Ok(ZArray::from_table(result));
    }
    let mut set: HashTable = HashTable::with_capacity(tables[1].len());
    for v in tables[1].values() {
        let k = value_set_key(ctx, v)?;
        set.insert(k, Value::Int(1));
    }
    for (i, a) in tables.iter().enumerate().skip(2) {
        let i = i64::try_from(i).unwrap_or(i64::MAX);
        for v in a.values() {
            let k = value_set_key(ctx, v)?;
            if let Some(KindMut::Int(n)) = set.get_mut(&k).map(php_runtime::Slot::kind_mut) {
                if *n == i - 1 {
                    *n = i;
                }
            }
        }
    }
    let want = i64::try_from(tables.len() - 1).unwrap_or(i64::MAX);
    let mut delete = Vec::new();
    for (k, v) in &result {
        let sk = value_set_key(ctx, v)?;
        if !matches!(set.get(&sk).map(Value::kind), Some(Kind::Int(n)) if *n == want) {
            delete.push(k.clone());
        }
    }
    for k in &delete {
        result.remove(k);
    }
    Ok(ZArray::from_table(result))
}

/// `array_intersect(array $array, array ...$arrays): array`.
pub fn array_intersect<C: ArrayContext + ?Sized>(ctx: &mut C, args: &[Value]) -> RtResult<ZArray> {
    if args.len() >= 2 {
        let tables = check_arrays("array_intersect", args)?;
        return intersect_hash(ctx, &tables);
    }
    intersect_generic(ctx, "array_intersect", args, Behavior::Normal, None, None)
}

/// `array_uintersect(array $array, ...$rest): array` (`args` are the
/// arrays, `data_compare` the trailing callback).
pub fn array_uintersect<C: ArrayContext + ?Sized>(
    ctx: &mut C,
    args: &[Value],
    data_compare: &mut Callback<'_, C>,
) -> RtResult<ZArray> {
    intersect_generic(
        ctx,
        "array_uintersect",
        args,
        Behavior::Normal,
        Some(data_compare),
        None,
    )
}

/// `array_intersect_key(array $array, array ...$arrays): array`.
pub fn array_intersect_key<C: RuntimeContext + ?Sized>(
    ctx: &mut C,
    args: &[Value],
) -> RtResult<ZArray> {
    key_based(ctx, "array_intersect_key", args, DataCmp::None, true)
}

/// `array_intersect_assoc(array $array, array ...$arrays): array`.
pub fn array_intersect_assoc<C: RuntimeContext + ?Sized>(
    ctx: &mut C,
    args: &[Value],
) -> RtResult<ZArray> {
    key_based(ctx, "array_intersect_assoc", args, DataCmp::Internal, true)
}

/// `array_uintersect_assoc(array $array, ...$rest): array`.
pub fn array_uintersect_assoc<C: RuntimeContext + ?Sized>(
    ctx: &mut C,
    args: &[Value],
    data_compare: &mut Callback<'_, C>,
) -> RtResult<ZArray> {
    key_based(
        ctx,
        "array_uintersect_assoc",
        args,
        DataCmp::User(data_compare),
        true,
    )
}

/// `array_intersect_ukey(array $array, ...$rest): array`.
pub fn array_intersect_ukey<C: ArrayContext + ?Sized>(
    ctx: &mut C,
    args: &[Value],
    key_compare: &mut Callback<'_, C>,
) -> RtResult<ZArray> {
    intersect_generic(
        ctx,
        "array_intersect_ukey",
        args,
        Behavior::Key,
        None,
        Some(key_compare),
    )
}

/// `array_intersect_uassoc(array $array, ...$rest): array`.
pub fn array_intersect_uassoc<C: ArrayContext + ?Sized>(
    ctx: &mut C,
    args: &[Value],
    key_compare: &mut Callback<'_, C>,
) -> RtResult<ZArray> {
    intersect_generic(
        ctx,
        "array_intersect_uassoc",
        args,
        Behavior::Assoc,
        None,
        Some(key_compare),
    )
}

/// `array_uintersect_uassoc(array $array, ...$rest): array`.
pub fn array_uintersect_uassoc<'b, C: ArrayContext + ?Sized>(
    ctx: &mut C,
    args: &[Value],
    data_compare: &mut Callback<'b, C>,
    key_compare: &mut Callback<'b, C>,
) -> RtResult<ZArray> {
    intersect_generic(
        ctx,
        "array_uintersect_uassoc",
        args,
        Behavior::Assoc,
        Some(data_compare),
        Some(key_compare),
    )
}

// ---------------------------------------------------------------------------
// array_diff family
// ---------------------------------------------------------------------------

/// `array_diff(array $array, array ...$arrays): array`.
pub fn array_diff<C: RuntimeContext + ?Sized>(ctx: &mut C, args: &[Value]) -> RtResult<ZArray> {
    const F: &str = "array_diff";
    let Some(Kind::Array(first)) = args.first().map(Value::kind) else {
        return Err(not_array_error(
            F,
            1,
            Some("array"),
            args.first().unwrap_or(&Value::Null),
        ));
    };
    let check = |i: usize, v: &Value| -> RtResult<()> {
        if let Kind::Array(_) = v.kind() {
            Ok(())
        } else {
            Err(not_array_error(F, i + 1, None, v))
        }
    };
    if first.is_empty() {
        for (i, a) in args.iter().enumerate().skip(1) {
            check(i, a)?;
        }
        return Ok(ZArray::new());
    }
    if first.len() == 1 {
        let Some(value) = first.values().next() else {
            return Ok(ZArray::new());
        };
        let search = value.to_zstr(ctx)?;
        let mut found = false;
        for (i, a) in args.iter().enumerate().skip(1) {
            check(i, a)?;
            if !found {
                if let Kind::Array(t) = a.kind() {
                    for v in t.values() {
                        if v.to_zstr(ctx)? == search {
                            found = true;
                            break;
                        }
                    }
                }
            }
        }
        return Ok(if found { ZArray::new() } else { first.clone() });
    }
    let mut num: u64 = 0;
    for (i, a) in args.iter().enumerate().skip(1) {
        check(i, a)?;
        if let Kind::Array(t) = a.kind() {
            num += t.len() as u64;
        }
    }
    if num == 0 {
        return Ok(first.clone());
    }
    if num >= u64::from(HT_MAX_SIZE) {
        return Err(RuntimeError::Error(format!(
            "The total number of elements must be lower than {HT_MAX_SIZE}"
        )));
    }
    let mut exclude = StrSet::with_capacity(usize::try_from(num).unwrap_or(0));
    for a in &args[1..] {
        if let Kind::Array(t) = a.kind() {
            for v in t.values() {
                exclude.insert(v.to_zstr(ctx)?);
            }
        }
    }
    let mut out = HashTable::with_capacity(first.len());
    for (k, v) in first {
        let s = v.to_zstr(ctx)?;
        if !exclude.contains(&s) {
            add_new(&mut out, k, copy_elem(v));
        }
    }
    Ok(ZArray::from_table(out))
}

/// `array_udiff(array $array, ...$rest): array`.
pub fn array_udiff<C: ArrayContext + ?Sized>(
    ctx: &mut C,
    args: &[Value],
    data_compare: &mut Callback<'_, C>,
) -> RtResult<ZArray> {
    diff_generic(
        ctx,
        "array_udiff",
        args,
        Behavior::Normal,
        Some(data_compare),
        None,
    )
}

/// `array_diff_key(array $array, array ...$arrays): array`.
pub fn array_diff_key<C: RuntimeContext + ?Sized>(ctx: &mut C, args: &[Value]) -> RtResult<ZArray> {
    key_based(ctx, "array_diff_key", args, DataCmp::None, false)
}

/// `array_diff()` of all-integer or all-string arrays without cloning the
/// argument arrays or converting integers to strings.
/// Returns `None` for mixed/non-plain types or non-array arguments so the
/// general path handles conversions and errors.
#[must_use]
pub fn array_diff_plain(args: &[&Value]) -> Option<ZArray> {
    let (first, others) = args.split_first()?;
    let Kind::Array(first) = first.kind() else {
        return None;
    };
    let mut other_total: usize = 0;
    for o in others {
        let Kind::Array(a) = o.kind() else {
            return None;
        };
        other_total = other_total.checked_add(a.len())?;
    }
    if first.is_empty() {
        return Some(ZArray::new());
    }
    if other_total == 0 {
        return Some(first.clone());
    }
    if other_total <= 32 {
        // Check first element of `first` to pick the homogeneous fast path.
        let first_val = first.values().next()?;
        match first_val.kind() {
            Kind::Int(_) => {
                let mut ex = [0i64; 32];
                let mut n = 0usize;
                for o in others {
                    let Kind::Array(a) = o.kind() else {
                        return None;
                    };
                    for v in a.values() {
                        let Kind::Int(i) = v.kind() else {
                            return None;
                        };
                        ex[n] = *i;
                        n += 1;
                    }
                }
                let ex = &ex[..n];
                let mut out = HashTable::with_capacity(first.len());
                for (k, v) in first {
                    let Kind::Int(i) = v.kind() else {
                        return None;
                    };
                    if !ex.contains(i) {
                        add_new(&mut out, k, Value::Int(*i));
                    }
                }
                return Some(ZArray::from_table(out));
            }
            Kind::Str(_) if other_total <= 16 => {
                // The strings to leave out, gathered once: the scan of each
                // element then walks a slice, not the other tables.
                let mut ex: [Option<&php_runtime::ZStr>; 16] = [None; 16];
                let mut n = 0usize;
                for o in others {
                    let Kind::Array(a) = o.kind() else {
                        return None;
                    };
                    for v in a.values() {
                        let Kind::Str(os) = v.kind() else {
                            return None;
                        };
                        *ex.get_mut(n)? = Some(os);
                        n += 1;
                    }
                }
                let ex = &ex[..n];
                let mut out = HashTable::with_capacity(first.len());
                for (k, v) in first {
                    let Kind::Str(s) = v.kind() else {
                        return None;
                    };
                    let excluded = ex.contains(&Some(s));
                    if !excluded {
                        add_new(&mut out, k, v.clone());
                    }
                }
                return Some(ZArray::from_table(out));
            }
            _ => {}
        }
    }
    if first.len() <= other_total {
        return diff_small_first(first, others);
    }
    None
}

/// The string form of an integer or string member (`zval_get_tmp_string`
/// of the two kinds whose conversion cannot raise); `None` for others.
fn plain_zstr(v: &Value) -> Option<php_runtime::ZStr> {
    match v.kind() {
        Kind::Str(s) => Some(s.clone()),
        Kind::Int(i) => Some(php_runtime::convert::long_to_zstr(*i)),
        _ => None,
    }
}

/// [`array_diff_plain`] when the first array is the shorter side, every
/// member of every array an integer or a string: the first array's strings
/// are hashed and the others scanned against them (C hashes all the other
/// arrays' members into an exclude map, then looks the first array's up:
/// the same answer, since only integers and strings, which convert
/// silently, are involved).
fn diff_small_first(first: &ZArray, others: &[&Value]) -> Option<ZArray> {
    // String -> index of its flag in `excluded`.
    let mut index = HashTable::with_capacity_mixed(first.len());
    let mut excluded: Vec<bool> = Vec::with_capacity(first.len());
    // Each member's flag, in order.
    let mut flag_of: Vec<usize> = Vec::with_capacity(first.len());
    for v in first.values() {
        let s = plain_zstr(v)?;
        let at = match index.get_str(&s).map(Value::kind) {
            Some(Kind::Int(i)) => usize::try_from(*i).ok()?,
            Some(_) => return None,
            None => {
                let at = excluded.len();
                index.add_new_str(s, Value::Int(i64::try_from(at).ok()?));
                excluded.push(false);
                at
            }
        };
        flag_of.push(at);
    }
    let mut left = excluded.len();
    for o in others {
        let Kind::Array(a) = o.kind() else {
            return None;
        };
        for v in a.values() {
            if left == 0 {
                // Everything is excluded already: the rest only has to be
                // of the two kinds (their conversion is silent).
                if !matches!(v.kind(), Kind::Str(_) | Kind::Int(_)) {
                    return None;
                }
                continue;
            }
            let s = plain_zstr(v)?;
            if let Some(Kind::Int(i)) = index.get_str(&s).map(Value::kind) {
                let flag = excluded.get_mut(usize::try_from(*i).ok()?)?;
                if !*flag {
                    *flag = true;
                    left -= 1;
                }
            }
        }
    }
    let mut out = HashTable::with_capacity(first.len());
    for ((k, v), at) in first.iter().zip(flag_of) {
        if !*excluded.get(at)? {
            add_new(&mut out, k, v.clone());
        }
    }
    Some(ZArray::from_table(out))
}

/// `array_intersect()` of all-integer or all-string arrays without cloning
/// the argument arrays or building a `HashTable` set when the other arrays
/// are small.
#[must_use]
pub fn array_intersect_plain(args: &[&Value]) -> Option<ZArray> {
    let (first, others) = args.split_first()?;
    let Kind::Array(first) = first.kind() else {
        return None;
    };
    if others.is_empty() {
        return Some(first.clone());
    }
    let mut max_other: usize = 0;
    let mut any_empty = false;
    for o in others {
        let Kind::Array(a) = o.kind() else {
            return None;
        };
        if a.is_empty() {
            any_empty = true;
        }
        max_other = max_other.max(a.len());
    }
    if first.is_empty() || any_empty {
        if any_empty && !first.is_empty() {
            // Preserve `first`'s `next_free` and table state like `intersect_hash`.
            return None;
        }
        return Some(first.clone());
    }
    if max_other <= 32 {
        let first_val = first.values().next()?;
        match first_val.kind() {
            Kind::Int(_) => {
                for o in others {
                    let Kind::Array(a) = o.kind() else {
                        return None;
                    };
                    if !a.values().all(|v| v.ty_in(php_runtime::tymask::LONG)) {
                        return None;
                    }
                }
                if !first.values().all(|v| v.ty_in(php_runtime::tymask::LONG)) {
                    return None;
                }
                let mut out: HashTable = (**first).clone();
                for (k, v) in first {
                    let Kind::Int(i) = v.kind() else {
                        return None;
                    };
                    let keep = others.iter().all(|o| {
                        let Kind::Array(a) = o.kind() else {
                            return false;
                        };
                        a.values()
                            .any(|ov| matches!(ov.kind(), Kind::Int(oi) if oi == i))
                    });
                    if !keep {
                        match k.kind() {
                            php_runtime::KeyRef::Int(ki) => {
                                out.remove_int(*ki);
                            }
                            php_runtime::KeyRef::Str(ks) => {
                                out.remove_sym(ks, false);
                            }
                        }
                    }
                }
                return Some(ZArray::from_table(out));
            }
            Kind::Str(_) if max_other <= 16 => {
                for o in others {
                    let Kind::Array(a) = o.kind() else {
                        return None;
                    };
                    if !a.values().all(|v| v.ty_in(php_runtime::tymask::STRING)) {
                        return None;
                    }
                }
                if !first.values().all(|v| v.ty_in(php_runtime::tymask::STRING)) {
                    return None;
                }
                let mut out: HashTable = (**first).clone();
                for (k, v) in first {
                    let Kind::Str(s) = v.kind() else {
                        return None;
                    };
                    let keep = others.iter().all(|o| {
                        let Kind::Array(a) = o.kind() else {
                            return false;
                        };
                        a.values()
                            .any(|ov| matches!(ov.kind(), Kind::Str(os) if os == s))
                    });
                    if !keep {
                        match k.kind() {
                            php_runtime::KeyRef::Int(ki) => {
                                out.remove_int(*ki);
                            }
                            php_runtime::KeyRef::Str(ks) => {
                                out.remove_sym(ks, false);
                            }
                        }
                    }
                }
                return Some(ZArray::from_table(out));
            }
            _ => {}
        }
    }
    None
}

/// `array_diff_assoc()` (`intersect` false) or `array_intersect_assoc()`
/// (`intersect` true) of arrays, answered when no pair of values it
/// compares is anything but two integers or two strings (`None` for any
/// other pair, or an argument that is not an array: the general call
/// converts, reports or throws then). Nothing is cloned or collected but
/// the result.
#[must_use]
pub fn assoc_set_plain(args: &[&Value], intersect: bool) -> Option<ZArray> {
    let (first, others) = args.split_first()?;
    let Kind::Array(first) = first.kind() else {
        return None;
    };
    let mut any_empty = false;
    for o in others {
        let Kind::Array(a) = o.kind() else {
            return None;
        };
        if a.is_empty() {
            any_empty = true;
        }
    }
    if first.is_empty() || (intersect && any_empty) {
        return Some(ZArray::new());
    }
    let mut out = if first.is_packed() {
        HashTable::with_capacity(first.len())
    } else {
        HashTable::with_capacity_mixed(first.len())
    };
    for (k, raw) in first {
        let mut keep = true;
        for other in others {
            let Kind::Array(other) = other.kind() else {
                return None;
            };
            let matched = match other.get(k) {
                None => false,
                Some(d) => match (raw.kind(), d.kind()) {
                    (Kind::Str(a), Kind::Str(b)) => a == b,
                    (Kind::Int(a), Kind::Int(b)) => a == b,
                    _ => return None,
                },
            };
            if matched != intersect {
                keep = false;
                break;
            }
        }
        if keep {
            add_new(&mut out, k, copy_elem(raw));
        }
    }
    Some(ZArray::from_table(out))
}

/// `array_diff_assoc()` of arrays (plain integer/string pairs).
#[must_use]
pub fn array_diff_assoc_plain(args: &[&Value]) -> Option<ZArray> {
    assoc_set_plain(args, false)
}

/// `array_diff_key()` (`intersect` false) or `array_intersect_key()` of
/// arrays, which compare no values: nothing is cloned or collected but the
/// result. `None` for an argument that is not an array (the general call
/// throws then).
#[must_use]
pub fn key_set_plain(args: &[&Value], intersect: bool) -> Option<ZArray> {
    let (first, others) = args.split_first()?;
    let Kind::Array(first) = first.kind() else {
        return None;
    };
    if !others.iter().all(|o| matches!(o.kind(), Kind::Array(_))) {
        return None;
    }
    let mut out = if first.is_packed() {
        HashTable::with_capacity(first.len())
    } else {
        HashTable::with_capacity_mixed(first.len())
    };
    for (k, raw) in first {
        let mut keep = true;
        for other in others {
            let Kind::Array(other) = other.kind() else {
                return None;
            };
            if other.get(k).is_some() == intersect {
                continue;
            }
            keep = false;
            break;
        }
        if keep {
            add_new(&mut out, k, copy_elem(raw));
        }
    }
    Some(ZArray::from_table(out))
}

/// `array_diff_assoc(array $array, array ...$arrays): array`.
pub fn array_diff_assoc<C: RuntimeContext + ?Sized>(
    ctx: &mut C,
    args: &[Value],
) -> RtResult<ZArray> {
    key_based(ctx, "array_diff_assoc", args, DataCmp::Internal, false)
}

/// `array_udiff_assoc(array $array, ...$rest): array`.
pub fn array_udiff_assoc<C: RuntimeContext + ?Sized>(
    ctx: &mut C,
    args: &[Value],
    data_compare: &mut Callback<'_, C>,
) -> RtResult<ZArray> {
    key_based(
        ctx,
        "array_udiff_assoc",
        args,
        DataCmp::User(data_compare),
        false,
    )
}

/// `array_diff_ukey(array $array, ...$rest): array`.
pub fn array_diff_ukey<C: ArrayContext + ?Sized>(
    ctx: &mut C,
    args: &[Value],
    key_compare: &mut Callback<'_, C>,
) -> RtResult<ZArray> {
    diff_generic(
        ctx,
        "array_diff_ukey",
        args,
        Behavior::Key,
        None,
        Some(key_compare),
    )
}

/// `array_diff_uassoc(array $array, ...$rest): array`.
pub fn array_diff_uassoc<C: ArrayContext + ?Sized>(
    ctx: &mut C,
    args: &[Value],
    key_compare: &mut Callback<'_, C>,
) -> RtResult<ZArray> {
    diff_generic(
        ctx,
        "array_diff_uassoc",
        args,
        Behavior::Assoc,
        None,
        Some(key_compare),
    )
}

/// `array_udiff_uassoc(array $array, ...$rest): array`.
pub fn array_udiff_uassoc<'b, C: ArrayContext + ?Sized>(
    ctx: &mut C,
    args: &[Value],
    data_compare: &mut Callback<'b, C>,
    key_compare: &mut Callback<'b, C>,
) -> RtResult<ZArray> {
    diff_generic(
        ctx,
        "array_udiff_uassoc",
        args,
        Behavior::Assoc,
        Some(data_compare),
        Some(key_compare),
    )
}
