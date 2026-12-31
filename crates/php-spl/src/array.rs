// Derived from php-src ext/spl/spl_array.c. Similarity metric to original: 21%
//   Copyright © The PHP Group and Contributors. Authors: Marcus Boerger <helly@php.net>
// Rust port: Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// SPDX-License-Identifier: BSD-3-Clause
//! `ArrayObject`, `ArrayIterator` and `RecursiveArrayIterator`
//! (`spl_array.c`).
//!
//! The storage is either an owned array, the property table of a wrapped
//! object, the object's own property table (`IS_SELF`) or another array
//! object (`USE_OTHER`, e.g. the iterator returned by `getIterator()`).
//! The iteration position is a registered hash iterator in the storage
//! table, so it survives modifications like PHP's `ht_iter`.

use crate::args::{value_name, Args, IntoValid};
use crate::exceptions::{error, invalid_argument, out_of_bounds, type_error, unexpected_value};
use crate::host::{Held, ObjectIterator, QuickStep, SplHost};
use crate::object::{state_of, SplObject};
use crate::serial;
use crate::util::{private_prop, this_obj, to_long, DimKind};
use php_runtime::convert::{dval_to_lval_safe, dval_to_lval_silent};
use php_runtime::numeric::handle_numeric_str;
use php_runtime::{
    ops, ArrayKey, ErrorLevel, HashTable, IterId, Obj, PhpRef, PropertyPurpose, RtResult,
    RuntimeError, Value, ZArray, ZStr,
};
use php_runtime::{KeyOwned, KeyRef, Kind, Lent, Owned};
use std::rc::Rc;

/// `ArrayObject::STD_PROP_LIST`.
pub const STD_PROP_LIST: i64 = 1;
/// `ArrayObject::ARRAY_AS_PROPS`.
pub const ARRAY_AS_PROPS: i64 = 2;
/// `RecursiveArrayIterator::CHILD_ARRAYS_ONLY`.
pub const CHILD_ARRAYS_ONLY: i64 = 4;
/// `SPL_ARRAY_IS_SELF`.
pub const IS_SELF: i64 = 0x0100_0000;
/// `SPL_ARRAY_USE_OTHER`.
pub const USE_OTHER: i64 = 0x0200_0000;
/// `SPL_ARRAY_INT_MASK`.
pub const INT_MASK: i64 = 0xFFFF_0000;
/// `SPL_ARRAY_CLONE_MASK`.
pub const CLONE_MASK: i64 = 0x0100_FFFF;

/// The internal state of an array object (`spl_array_object`).
#[derive(Debug)]
pub struct ArrayObject {
    /// The storage: an array, an object (wrapped object or, with
    /// `USE_OTHER`, another array object) or `null` (`IS_SELF`).
    pub array: Value,
    /// `ar_flags`.
    pub flags: i64,
    /// The registered iterator (`ht_iter`).
    pub ht_iter: Option<IterId>,
    /// `nApplyCount`: non-zero while a sort runs.
    pub apply_count: u32,
    /// `ce_get_iterator`.
    pub iterator_class: ZStr,
}

impl ArrayObject {
    /// A new state for the internal class `base`.
    #[must_use]
    pub fn new(base: &str) -> Self {
        let _ = base;
        ArrayObject {
            array: Value::empty_array(),
            flags: 0,
            ht_iter: None,
            apply_count: 0,
            iterator_class: ZStr::from("ArrayIterator"),
        }
    }
}

impl ArrayObject {
    /// Releases the registered iterator (`zend_hash_iterator_del`), as
    /// `spl_array_set_array()` does when the storage changes.
    ///
    /// `zend_hash_iterator_del` also lowers the iterator count of the table
    /// the iterator is registered with: the array held here, when the
    /// object holds one (its table may be shared: the count is lowered in
    /// place, see [`ZArray::iterator_del_in_place`]). Call it before the
    /// array is replaced. Without that, each `ArrayIterator` made over one
    /// shared array raised the count for good, until it saturated and every
    /// write to the array scanned the global iterator table. An object's
    /// property table (`IS_SELF`, `USE_OTHER`) is not at hand here: its
    /// iterator is released without the count.
    fn release_ht_iter(&mut self) {
        if let Some(id) = self.ht_iter.take() {
            match self.array.kind() {
                Kind::Array(z) => z.iterator_del_in_place(id),
                _ => php_runtime::array::iterator_del(id),
            }
        }
    }
}

/// `spl_array_object_free_storage`: the iterator position registered in
/// the global iterator table is released with the object. Kept, its slot
/// would never be reused, and every later `zend_hash_iterator_add` (and
/// every destroyed table's iterator sweep) would scan past it.
impl Drop for ArrayObject {
    fn drop(&mut self) {
        self.release_ht_iter();
    }
}

/// Where the hash table of an array object lives.
#[derive(Debug, Clone)]
enum Target {
    /// The array stored in this state.
    Own(Rc<SplObject>),
    /// An object's property table (wrapped object or `IS_SELF`).
    Props(Obj),
}

fn sorting_error() -> RuntimeError {
    error("Modification of ArrayObject during sorting is prohibited")
}

/// `spl_array_get_hash_table` resolution: follows `USE_OTHER` chains.
/// Also returns whether the storage is an object (`spl_array_is_object`).
fn target(host: &mut dyn SplHost, this: &Obj, st: &Rc<SplObject>) -> RtResult<(Target, bool)> {
    let mut obj = this.clone();
    let mut st = st.clone();
    for _ in 0..64 {
        // (The wrapped object only: the array itself is not cloned.)
        let (flags, inner) = st.array(|a| {
            let inner = match a.array.kind() {
                Kind::Object(o) => Some(o.clone()),
                _ => None,
            };
            (a.flags, inner)
        })?;
        if flags & IS_SELF != 0 {
            return Ok((Target::Props(obj), true));
        }
        match inner {
            Some(o) if flags & USE_OTHER != 0 => {
                st = state_of(host, &o)?;
                obj = o;
            }
            Some(o) => {
                // Reading the property table directly initializes a lazy
                // object (`spl_array_get_hash_table_ptr`).
                let o = host.init_lazy_object(&o)?;
                return Ok((Target::Props(o), true));
            }
            None => return Ok((Target::Own(st), false)),
        }
    }
    Err(error("ArrayObject storage nesting is too deep"))
}

/// Runs `f` on the storage table (mutably; changes are written back).
fn with_ht<R>(
    host: &mut dyn SplHost,
    tgt: &Target,
    f: impl FnOnce(&mut HashTable) -> R,
) -> RtResult<R> {
    match tgt {
        Target::Own(st) => st.array(|a| {
            if !matches!(a.array.kind(), Kind::Array(_)) {
                a.array = Value::empty_array();
            }
            f(a.array
                .as_array_mut()
                .unwrap_or_else(|| unreachable!("set above")))
        }),
        Target::Props(o) => {
            let mut z = host.std_properties(o);
            let r = f(z.make_mut());
            host.set_std_properties(o, z)?;
            Ok(r)
        }
    }
}

/// A copy of the storage table (cheap, shares the table; an object's
/// properties are put into one of their own, where php-src reads them where
/// they are, `spl_array_get_hash_table`).
fn table(host: &mut dyn SplHost, tgt: &Target) -> RtResult<Lent<ZArray>> {
    let t = match tgt {
        Target::Own(st) => st.array(|a| match a.array.kind() {
            Kind::Array(z) => z.clone(),
            _ => ZArray::new(),
        })?,
        Target::Props(o) => host.std_properties(o),
    };
    Ok(Lent::new(t))
}

/// `spl_array_skip_protected` on a position.
fn skip_protected(ht: &HashTable, mut pos: u32) -> u32 {
    loop {
        let p = ht.valid_pos(pos);
        match ht.at(p).map(|(k, v)| (k.kind(), v)) {
            Some((KeyRef::Str(s), _)) if s.as_bytes().first() == Some(&0) && !s.is_empty() => {
                pos = ht.pos_forward(p);
                if pos >= ht.used() {
                    return pos;
                }
            }
            _ => return p,
        }
    }
}

/// Runs `f` on the storage table and the iteration position
/// (`spl_array_get_pos_ptr`, creating the registered iterator on first use,
/// positioned at the first element); `f` returns the new position. The
/// position is the iterator's own whatever the table: php-src reads
/// `EG(ht_iterators)[ht_iter].pos` and never `zend_hash_iterator_pos()`,
/// so an iterator over storage that was replaced goes on from the same
/// index in the new one. All
/// position work happens inside one table access, so copy-on-write
/// separation cannot desynchronise positions and table layout.
fn with_pos<R>(
    host: &mut dyn SplHost,
    st: &Rc<SplObject>,
    tgt: &Target,
    is_obj: bool,
    f: impl FnOnce(&mut HashTable, u32) -> (u32, R),
) -> RtResult<R> {
    let id = st.array(|a| a.ht_iter)?;
    let (r, new_id) = with_ht(host, tgt, |ht| {
        let (id, pos) = if let Some(id) = id {
            (id, ht.iterator_pos_kept(id))
        } else {
            let mut p = ht.valid_pos(0);
            if is_obj {
                p = skip_protected(ht, p);
            }
            (ht.iterator_add(p), p)
        };
        let (np, r) = f(ht, pos);
        ht.iterator_set_pos(id, np);
        (r, id)
    })?;
    if id.is_none() {
        st.array(|a| a.ht_iter = Some(new_id))?;
    }
    Ok(r)
}

/// The key under which `offset` is stored (`get_hash_key`); `Ok(None)`
/// for illegal offset types.
fn hash_key(host: &mut dyn SplHost, offset: &Value, is_obj: bool) -> RtResult<Option<ArrayKey>> {
    let mut thrown = Ok(());
    let key = hash_key_going_on(host, offset, is_obj, &mut thrown);
    thrown.map(|()| key)
}

/// [`hash_key`] of a write: when the handler of a key's diagnostic throws,
/// the element is written, bound or removed all the same, and the
/// exception (left in `thrown`) reaches the script after that.
fn hash_key_going_on(
    host: &mut dyn SplHost,
    offset: &Value,
    is_obj: bool,
    thrown: &mut RtResult<()>,
) -> Option<ArrayKey> {
    let h = match offset.kind() {
        Kind::Null => {
            *thrown = host.diagnostic(
                ErrorLevel::Deprecated,
                "Using null as an array offset is deprecated, use an empty string instead",
            );
            return Some(ArrayKey::Str(ZStr::empty()));
        }
        Kind::Str(s) => match handle_numeric_str(s.as_bytes()) {
            Some(n) => n,
            None => return Some(ArrayKey::Str(s.clone())),
        },
        Kind::Resource(r) => {
            *thrown = host.diagnostic(
                ErrorLevel::Warning,
                &format!(
                    "Resource ID#{} used as offset, casting to integer ({})",
                    r.handle(),
                    r.handle()
                ),
            );
            r.handle()
        }
        Kind::Float(d) => {
            *thrown = dval_to_lval_safe(*d, host).map(|_| ());
            dval_to_lval_silent(*d)
        }
        Kind::Bool(b) => i64::from(*b),
        Kind::Int(n) => *n,
        Kind::Reference(r) => return hash_key_going_on(host, &r.get(), is_obj, thrown),
        _ => return None,
    };
    Some(if is_obj {
        ArrayKey::Str(ZStr::from(h.to_string()))
    } else {
        ArrayKey::Int(h)
    })
}

fn illegal_offset(obj: &Obj, offset: &Value, kind: DimKind) -> RuntimeError {
    match kind {
        DimKind::Is => type_error(format!(
            "Cannot access offset of type {} in isset or empty",
            offset.type_name()
        )),
        DimKind::Unset => type_error(format!(
            "Cannot unset offset of type {} on {}",
            offset.type_name(),
            obj.class_name()
        )),
        _ => type_error(format!(
            "Cannot access offset of type {} on {}",
            offset.type_name(),
            obj.class_name()
        )),
    }
}

fn undefined_key(host: &mut dyn SplHost, key: &ArrayKey) -> RtResult<()> {
    let msg = match key.kind() {
        KeyRef::Int(n) => format!("Undefined array key {n}"),
        KeyRef::Str(s) => format!("Undefined array key \"{}\"", s.to_string_lossy()),
    };
    host.diagnostic(ErrorLevel::Warning, &msg)
}

/// `spl_array_get_dimension_ptr` followed by the write-context reference
/// wrapping of `spl_array_read_dimension_ex`.
fn get_dimension(
    host: &mut dyn SplHost,
    this: &Obj,
    st: &Rc<SplObject>,
    offset: Option<&Value>,
    kind: DimKind,
) -> RtResult<Value> {
    let Some(offset) = offset else {
        return Ok(Value::Null);
    };
    let write = matches!(kind, DimKind::Write | DimKind::ReadWrite);
    if write && st.array(|a| a.apply_count)? > 0 {
        return Err(sorting_error());
    }
    let (tgt, is_obj) = target(host, this, st)?;
    let mut thrown = Ok(());
    let Some(key) = hash_key_going_on(host, offset, is_obj, &mut thrown) else {
        let e = illegal_offset(this, offset, kind);
        if kind == DimKind::Unset {
            // `spl_array_get_dimension_ptr` hands BP_VAR_UNSET the
            // uninitialized zval with the exception pending, so the
            // engine's write-fetch notice still follows.
            host.notice_while_throwing(&format!(
                "Indirect modification of overloaded element of {} has no effect",
                this.class_name()
            ));
        }
        return Err(e);
    };
    if !write {
        std::mem::replace(&mut thrown, Ok(()))?;
    }
    let existing = table(host, &tgt)?.get(&key).cloned();
    let found = match existing {
        Some(v) => {
            if matches!(kind, DimKind::Write | DimKind::ReadWrite | DimKind::Unset) {
                with_ht(host, &tgt, |ht| {
                    ht.get_mut(&key)
                        .map_or(Value::Null, |slot| Value::Reference(slot.make_ref()))
                })
            } else {
                Ok(v.deref())
            }
        }
        None => match kind {
            DimKind::Read => {
                undefined_key(host, &key)?;
                Ok(Value::Null)
            }
            DimKind::Unset | DimKind::Is => Ok(Value::Null),
            DimKind::ReadWrite | DimKind::Write => {
                // (Nothing is reported while an exception is pending.)
                if kind == DimKind::ReadWrite && thrown.is_ok() {
                    thrown = undefined_key(host, &key);
                }
                with_ht(host, &tgt, |ht| {
                    let slot = ht.lookup(key);
                    Value::Reference(slot.make_ref())
                })
            }
        },
    };
    thrown.and(found)
}

/// [`SplObject::quick_dimension_read`] of an array object: the element
/// under an integer or string key of its own array (not of an object's
/// property table: `IS_SELF`, a wrapped object), unless it is a
/// reference. As [`get_dimension`] finds it, without the host.
pub(crate) fn quick_element(a: &ArrayObject, offset: &Value) -> Option<Value> {
    if a.flags & IS_SELF != 0 {
        return None;
    }
    let Kind::Array(array) = a.array.kind() else {
        return None;
    };
    let key = quick_key(offset)?;
    array.get(&key).filter(|v| !v.is_reference()).cloned()
}

/// The key of an offset the state-only paths take: an integer, or a
/// string (`"12"` being the integer 12). Every other type of offset has a
/// diagnostic, a conversion or an error of its own
/// ([`hash_key_going_on`]).
#[inline]
fn quick_key(offset: &Value) -> Option<ArrayKey> {
    match offset.kind() {
        Kind::Int(n) => Some(ArrayKey::Int(*n)),
        Kind::Str(s) => Some(match handle_numeric_str(s.as_bytes()) {
            Some(n) => ArrayKey::Int(n),
            None => ArrayKey::Str(s.clone()),
        }),
        _ => None,
    }
}

/// `$ao[$k] = $v` done on the state alone, as [`write_dimension_ex`] does
/// it for an integer or string key of the object's own array, outside a
/// sort, when the value is no reference. `old` gets what the element
/// held, for the caller to drop once the state is released. `false`:
/// nothing was done, the handler has to.
pub(crate) fn quick_store(
    a: &mut ArrayObject,
    offset: &Value,
    value: &Value,
    old: &mut Option<Value>,
) -> bool {
    if a.flags & IS_SELF != 0 || a.apply_count > 0 || value.is_reference() {
        return false;
    }
    if !matches!(a.array.kind(), Kind::Array(_)) {
        return false;
    }
    let (Some(key), Some(ht)) = (quick_key(offset), a.array.as_array_mut()) else {
        return false;
    };
    if let Some(slot) = ht.get_mut(&key) {
        *old = Some(slot.replace(value.clone()));
        return true;
    }
    match key.kind() {
        KeyRef::Str(s) => {
            ht.insert_str_raw(s.clone(), value.clone());
        }
        KeyRef::Int(_) => {
            ht.insert(key.clone(), value.clone());
        }
    }
    true
}

/// `$ao[] = $v` done on the state alone, under [`quick_store`]'s
/// conditions; `None` (nothing done) also when the next index is taken.
pub(crate) fn quick_append(a: &mut ArrayObject, value: &Value) -> Option<()> {
    if a.flags & IS_SELF != 0 || a.apply_count > 0 || value.is_reference() {
        return None;
    }
    if !matches!(a.array.kind(), Kind::Array(_)) {
        return None;
    }
    a.array.as_array_mut()?.push(value.clone()).ok()
}

/// `isset($ao[$k])`, `!empty($ao[$k])` or `offsetExists($k)` answered
/// from the state alone, as [`has_dimension_ex`] answers for an integer
/// or string key of the object's own array; `None` where the answer
/// takes more (a reference, a value whose truth needs the host).
pub(crate) fn quick_has(a: &ArrayObject, offset: &Value, what: crate::QuickHas) -> Option<bool> {
    if a.flags & IS_SELF != 0 {
        return None;
    }
    let Kind::Array(array) = a.array.kind() else {
        return None;
    };
    let key = quick_key(offset)?;
    let Some(v) = array.get(&key) else {
        return Some(false);
    };
    match what {
        crate::QuickHas::Exists => Some(true),
        crate::QuickHas::Isset if v.is_reference() => None,
        crate::QuickHas::Isset => Some(!v.is_null()),
        crate::QuickHas::NotEmpty => crate::plain_truth(v),
    }
}

/// `spl_array_read_dimension_ex`.
fn read_dimension_ex(
    host: &mut dyn SplHost,
    this: &Obj,
    st: &Rc<SplObject>,
    check_inherited: bool,
    offset: Option<&Value>,
    kind: DimKind,
) -> RtResult<Value> {
    if check_inherited {
        let user_get = host.has_user_method(this, "offsetGet");
        let user_has = kind == DimKind::Is && host.has_user_method(this, "offsetExists");
        if user_get || user_has {
            if kind == DimKind::Is {
                let off = offset.cloned().unwrap_or_default();
                if !has_dimension_ex(host, this, st, true, &off, 0)? {
                    return Ok(Value::Null);
                }
            }
            if user_get {
                // `$o[]` in a write fetch passes an undefined offset.
                let r = match offset {
                    Some(off) if !matches!(kind, DimKind::Read | DimKind::Is) => {
                        host.call_method_for_write(this, "offsetGet", std::slice::from_ref(off))
                    }
                    Some(off) => host.call_method(this, "offsetGet", std::slice::from_ref(off)),
                    None => host.call_method_undef(this, "offsetGet"),
                };
                if r.is_err() && !matches!(kind, DimKind::Read | DimKind::Is) {
                    // `rv` stays undefined: the engine gets the
                    // uninitialized zval and notices the write fetch.
                    host.notice_while_throwing(&format!(
                        "Indirect modification of overloaded element of {} has no effect",
                        this.class_name()
                    ));
                }
                return r;
            }
        }
    }
    get_dimension(host, this, st, offset, kind)
}

/// `spl_array_write_dimension_ex`.
fn write_dimension_ex(
    host: &mut dyn SplHost,
    this: &Obj,
    st: &Rc<SplObject>,
    check_inherited: bool,
    offset: Option<&Value>,
    value: Value,
) -> RtResult<()> {
    if check_inherited && host.has_user_method(this, "offsetSet") {
        let off = offset.cloned().unwrap_or_default();
        return host
            .call_method(this, "offsetSet", &[off, value])
            .map(|_| ());
    }
    if st.array(|a| a.apply_count)? > 0 {
        return Err(sorting_error());
    }
    let value = value.deref();
    let (tgt, is_obj) = target(host, this, st)?;
    let offset = offset.map(Value::deref);
    let Some(offset) = offset.filter(|o| !o.is_null()) else {
        // `zend_hash_next_index_insert()`, its result not looked at: with
        // the next index taken nothing is added and nothing is reported.
        with_ht(host, &tgt, |ht| {
            let _ = ht.push(value);
        })?;
        return Ok(());
    };
    let mut thrown = Ok(());
    let Some(key) = hash_key_going_on(host, &offset, is_obj, &mut thrown) else {
        return Err(illegal_offset(this, &offset, DimKind::Write));
    };
    // `zend_hash_update_ind()` / `zend_hash_index_update()`: the element
    // is replaced, also one that is a reference (the store does not go
    // through it; whatever else shares the reference keeps its value).
    let garbage = with_ht(host, &tgt, |ht| match ht.get_mut(&key) {
        Some(slot) => Some(slot.replace(value)),
        None => {
            match key.kind() {
                KeyRef::Str(s) => {
                    ht.insert_str_raw(s.clone(), value);
                }
                KeyRef::Int(_) => {
                    ht.insert(key.clone(), value);
                }
            }
            None
        }
    })?;
    drop(garbage);
    thrown
}

/// `$ao[$k] = &$v`: `FETCH_DIM_W` makes the element a reference
/// (`spl_array_read_dimension_ex` in a write context) and `ASSIGN_REF`
/// binds it to `r`. Returns `false` when `offsetGet()` is overridden (the
/// fetch then yields a temporary and the engine reports the failure).
pub fn assign_ref_dimension(
    host: &mut dyn SplHost,
    this: &Obj,
    st: &Rc<SplObject>,
    offset: &Value,
    r: &PhpRef,
) -> RtResult<bool> {
    if host.has_user_method(this, "offsetGet") {
        return Ok(false);
    }
    if st.array(|a| a.apply_count)? > 0 {
        return Err(sorting_error());
    }
    let (tgt, is_obj) = target(host, this, st)?;
    let offset = offset.deref();
    let mut thrown = Ok(());
    let Some(key) = hash_key_going_on(host, &offset, is_obj, &mut thrown) else {
        return Err(illegal_offset(this, &offset, DimKind::Write));
    };
    if thrown.is_err() {
        // `FETCH_DIM_W` made the element; `ASSIGN_REF` does not run.
        with_ht(host, &tgt, |ht| {
            ht.lookup(key).make_ref();
        })?;
        return thrown.map(|()| true);
    }
    let value = Value::Reference(r.clone());
    let old = with_ht(host, &tgt, |ht| {
        if key.is_int() {
            ht.insert(key, value)
        } else {
            let KeyOwned::Str(s) = key.into_owned() else {
                unreachable!("a string key")
            };
            ht.insert_str_raw(s, value)
        }
    })?;
    drop(old);
    Ok(true)
}

/// `spl_array_unset_dimension_ex`.
fn unset_dimension_ex(
    host: &mut dyn SplHost,
    this: &Obj,
    st: &Rc<SplObject>,
    check_inherited: bool,
    offset: &Value,
) -> RtResult<()> {
    if check_inherited && host.has_user_method(this, "offsetUnset") {
        return host
            .call_method(this, "offsetUnset", std::slice::from_ref(offset))
            .map(|_| ());
    }
    if st.array(|a| a.apply_count)? > 0 {
        return Err(sorting_error());
    }
    let (tgt, is_obj) = target(host, this, st)?;
    let mut thrown = Ok(());
    let Some(key) = hash_key_going_on(host, &offset.deref(), is_obj, &mut thrown) else {
        return Err(illegal_offset(this, &offset.deref(), DimKind::Unset));
    };
    let garbage = with_ht(host, &tgt, |ht| ht.remove(&key))?;
    drop(garbage);
    thrown
}

/// `spl_array_has_dimension_ex`; `check_empty` is 0 (isset), 1 (empty) or
/// 2 (`offsetExists()`: null values count as existing).
fn has_dimension_ex(
    host: &mut dyn SplHost,
    this: &Obj,
    st: &Rc<SplObject>,
    check_inherited: bool,
    offset: &Value,
    check_empty: i32,
) -> RtResult<bool> {
    let mut value: Option<Value> = None;
    if check_inherited && host.has_user_method(this, "offsetExists") {
        let r = host.call_method(this, "offsetExists", std::slice::from_ref(offset))?;
        if !r.to_bool(host)? {
            return Ok(false);
        }
        if check_empty == 0 {
            return Ok(true);
        } else if host.has_user_method(this, "offsetGet") {
            value = Some(read_dimension_ex(
                host,
                this,
                st,
                true,
                Some(offset),
                DimKind::Read,
            )?);
        }
    }
    let value = if let Some(v) = value {
        v
    } else {
        let (tgt, is_obj) = target(host, this, st)?;
        let Some(key) = hash_key(host, &offset.deref(), is_obj)? else {
            return Err(illegal_offset(this, &offset.deref(), DimKind::Is));
        };
        let Some(tmp) = table(host, &tgt)?.get(&key).cloned() else {
            return Ok(false);
        };
        if check_empty == 2 {
            return Ok(true);
        }
        if check_empty != 0 && check_inherited && host.has_user_method(this, "offsetGet") {
            read_dimension_ex(host, this, st, true, Some(offset), DimKind::Read)?
        } else {
            tmp
        }
    };
    if check_empty != 0 {
        value.to_bool(host)
    } else {
        Ok(!value.is_null())
    }
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

/// `read_dimension` handler.
pub fn read_dimension(
    host: &mut dyn SplHost,
    obj: &Obj,
    st: &Rc<SplObject>,
    offset: Option<&Value>,
    kind: DimKind,
) -> RtResult<Value> {
    read_dimension_ex(host, obj, st, true, offset, kind)
}

/// `write_dimension` handler.
pub fn write_dimension(
    host: &mut dyn SplHost,
    obj: &Obj,
    st: &Rc<SplObject>,
    offset: Option<&Value>,
    value: Value,
) -> RtResult<()> {
    write_dimension_ex(host, obj, st, true, offset, value)
}

/// `has_dimension` handler.
pub fn has_dimension(
    host: &mut dyn SplHost,
    obj: &Obj,
    st: &Rc<SplObject>,
    offset: &Value,
    check_empty: bool,
) -> RtResult<bool> {
    has_dimension_ex(host, obj, st, true, offset, i32::from(check_empty))
}

/// `unset_dimension` handler.
pub fn unset_dimension(
    host: &mut dyn SplHost,
    obj: &Obj,
    st: &Rc<SplObject>,
    offset: &Value,
) -> RtResult<()> {
    unset_dimension_ex(host, obj, st, true, offset)
}

fn count_helper(host: &mut dyn SplHost, this: &Obj, st: &Rc<SplObject>) -> RtResult<i64> {
    let (tgt, is_obj) = target(host, this, st)?;
    let t = table(host, &tgt)?;
    if is_obj {
        Ok(to_long(
            t.keys()
                .filter(|k| !matches!(k.kind(), KeyRef::Str(s) if s.as_bytes().first() == Some(&0)))
                .count(),
        ))
    } else {
        Ok(to_long(t.len()))
    }
}

/// `count()` as [`count_helper`] answers it for storage that is an array
/// of the object's own (not `IS_SELF`, not a wrapped object); `None`
/// otherwise.
pub(crate) fn quick_count(st: &SplObject) -> Option<Value> {
    st.array_ref(|a| {
        if a.flags & IS_SELF != 0 {
            return None;
        }
        a.array.as_array().map(|t| Value::Int(to_long(t.len())))
    })
    .flatten()
}

/// `getArrayCopy()` for storage that is an array of the object's own (not
/// `IS_SELF`, not `USE_OTHER`, not a wrapped object), matching C's
/// `zend_array_dup(spl_array_get_hash_table(intern))`; `None` otherwise.
///
/// Observability:
/// - Always clones the underlying `HashTable` into a fresh `refcount == 1`
///   `ZArray` (preserving `debug_zval_dump()` and keeping the `ArrayObject`'s
///   internal table uniquely owned for `ht_iter`).
/// - Bails (`None`) on `IS_SELF`, `USE_OTHER`, or wrapped-object storage.
pub(crate) fn quick_copy(st: &SplObject) -> Option<Value> {
    st.array_ref(|a| {
        if a.flags & IS_SELF != 0 {
            return None;
        }
        a.array
            .as_array()
            .map(|t| Value::Array(ZArray::from_table(t.table().clone())))
    })
    .flatten()
}

/// `offsetUnset($k)` on the state alone, as [`unset_dimension_ex`] does it
/// for an integer or string key of the object's own array outside a sort;
/// `None` otherwise (nothing done, the handler runs).
///
/// Observability:
/// - Bails (`None`) on `IS_SELF`, `USE_OTHER`/wrapped objects, active sort
///   (`apply_count > 0`), or non-int/string keys (null deprecation, resource
///   warning, float conversion, illegal-offset `TypeError`).
/// - Drops any removed value after releasing the state borrow.
pub(crate) fn quick_unset(st: &SplObject, offset: &Value) -> Option<Value> {
    let key = quick_key(offset)?;
    let garbage = st
        .array(|a| {
            if a.flags & IS_SELF != 0 || a.apply_count > 0 {
                return None;
            }
            if !matches!(a.array.kind(), Kind::Array(_)) {
                return None;
            }
            let ht = a.array.as_array_mut()?;
            Some(ht.remove(&key))
        })
        .ok()
        .flatten()?;
    drop(garbage);
    Some(Value::Null)
}

/// `current()`/`key()`/`valid()` of an `ArrayIterator` without a host:
/// `f` gets the storage table and the iterator's valid position, where
/// [`current_value`] would only read (own array storage held by this
/// object alone, its iterator attached to that table); `None` otherwise.
pub(crate) fn quick_at<R>(st: &SplObject, f: impl FnOnce(&HashTable, u32) -> R) -> Option<R> {
    st.array_ref(|a| {
        if a.flags & IS_SELF != 0 {
            return None;
        }
        let id = a.ht_iter?;
        let Kind::Array(z) = a.array.kind() else {
            return None;
        };
        if z.refcount() != 1 {
            return None;
        }
        let ht = a.array.as_array()?;
        let pos = ht.iterator_pos_here(id)?;
        Some(f(ht, ht.valid_pos(pos)))
    })
    .flatten()
}

/// `next()` (or `rewind()`) of an `ArrayIterator` without a host, where
/// [`next`] would only move the position ([`quick_at`]'s conditions);
/// `None` otherwise, nothing done.
pub(crate) fn quick_step(st: &SplObject, rewind: bool) -> Option<Value> {
    st.array(|a| {
        if a.flags & IS_SELF != 0 {
            return None;
        }
        let id = a.ht_iter?;
        if !matches!(a.array.kind(), Kind::Array(z) if z.refcount() == 1) {
            return None;
        }
        let ht = a.array.as_array_mut()?;
        let pos = ht.iterator_pos_here(id)?;
        let np = if rewind {
            ht.valid_pos(0)
        } else {
            ht.pos_forward(pos)
        };
        ht.iterator_set_pos(id, np);
        Some(Value::Null)
    })
    .ok()
    .flatten()
}

/// `__construct()` of an `ArrayObject` or an `ArrayIterator` given one
/// array and nothing else, without a host: what [`set_array`] does with
/// it (`spl_array_set_array`: an array held elsewhere too is copied, the
/// flags stay). `None` otherwise (an object, an array nothing else
/// holds, a sort in progress), nothing done.
pub(crate) fn quick_construct(st: &SplObject, array: &Value) -> Option<Value> {
    let Kind::Array(src) = array.kind() else {
        return None;
    };
    if src.refcount() == 1 {
        return None;
    }
    let garbage = st
        .array(|a| {
            if a.apply_count > 0 {
                return None;
            }
            let new_array = Value::Array(ZArray::from_table(src.table().clone()));
            a.release_ht_iter();
            let old = std::mem::replace(&mut a.array, new_array);
            a.flags &= !IS_SELF & !USE_OTHER;
            Some(old)
        })
        .ok()
        .flatten()?;
    // (After the state is let go: releasing the old storage may run
    // destructors, as in `set_array`.)
    drop(garbage);
    Some(Value::Null)
}

/// The table a fresh `ArrayIterator` over `st`'s storage walks, when that
/// is what iterating the `ArrayObject` amounts to: no `getIterator()` of
/// user code (`overridden`), the default iterator class and an array of
/// its own (`spl_array_get_iterator` over `ArrayObject::getIterator()`'s
/// new iterator sees just its elements, in order). `None` otherwise.
pub(crate) fn fresh_iteration_table(st: &SplObject, overridden: bool) -> Option<ZArray> {
    if overridden || st.base() != "ArrayObject" {
        return None;
    }
    st.array(|a| {
        if a.flags & IS_SELF != 0
            || !a
                .iterator_class
                .as_bytes()
                .eq_ignore_ascii_case(b"ArrayIterator")
        {
            return None;
        }
        match a.array.kind() {
            Kind::Array(z) => Some(z.clone()),
            _ => None,
        }
    })
    .ok()
    .flatten()
}

/// `count_elements` handler.
pub fn count_elements(host: &mut dyn SplHost, obj: &Obj, st: &Rc<SplObject>) -> RtResult<i64> {
    if host.has_user_method(obj, "count") {
        let r = host.call_method(obj, "count", &[])?;
        return r.to_long(host);
    }
    count_helper(host, obj, st)
}

/// `get_properties_for` handler: the storage for `(array)` casts,
/// `var_export()` and `json_encode()` (unless `STD_PROP_LIST`); `None`
/// means the standard property table.
pub fn properties_for(
    host: &mut dyn SplHost,
    obj: &Obj,
    st: &Rc<SplObject>,
    purpose: PropertyPurpose,
) -> RtResult<Option<ZArray>> {
    if st.array(|a| a.flags)? & STD_PROP_LIST != 0 {
        return Ok(None);
    }
    match purpose {
        PropertyPurpose::ArrayCast | PropertyPurpose::VarExport | PropertyPurpose::Json => {
            let (tgt, _) = target(host, obj, st)?;
            table(host, &tgt).map(|t| Some(Lent::into_inner(t)))
        }
        _ => Ok(None),
    }
}

/// `spl_array_get_debug_info` (also `__debugInfo()`).
pub fn debug_info(host: &mut dyn SplHost, obj: &Obj, st: &Rc<SplObject>) -> RtResult<ZArray> {
    let props = host.std_properties(obj);
    let (flags, storage) = st.array(|a| (a.flags, a.array.clone()))?;
    if flags & IS_SELF != 0 {
        return Ok(props);
    }
    let mut out: HashTable = (*props).clone();
    let base = if host.instance_of(obj, "ArrayIterator") {
        "ArrayIterator"
    } else {
        "ArrayObject"
    };
    out.insert(ArrayKey::Str(private_prop(base, "storage")), storage);
    Ok(ZArray::from_table(out))
}

fn as_props(host: &mut dyn SplHost, obj: &Obj, st: &Rc<SplObject>, name: &ZStr) -> RtResult<bool> {
    Ok(st.array(|a| a.flags)? & ARRAY_AS_PROPS != 0 && !host.std_has_property(obj, name))
}

/// `read_property` handler (`ARRAY_AS_PROPS`); `None` = standard lookup.
pub fn read_property(
    host: &mut dyn SplHost,
    obj: &Obj,
    st: &Rc<SplObject>,
    name: &ZStr,
    kind: DimKind,
) -> RtResult<Option<Value>> {
    if !as_props(host, obj, st, name)? {
        return Ok(None);
    }
    let member = Value::Str(name.clone());
    if !matches!(kind, DimKind::Read | DimKind::Is) && host.has_user_method(obj, "offsetGet") {
        // `get_property_ptr_ptr` returns NULL: what `read_property` gives,
        // a value or the reference of `function &offsetGet()`.
        return host
            .call_method_for_write(obj, "offsetGet", &[member])
            .map(Some);
    }
    read_dimension(host, obj, st, Some(&member), kind).map(Some)
}

/// `get_property_ptr_ptr` handler for `$ao->name = &$v`: the element bound
/// to `r`; returns whether it was handled.
pub fn bind_property(
    host: &mut dyn SplHost,
    obj: &Obj,
    st: &Rc<SplObject>,
    name: &ZStr,
    r: &PhpRef,
) -> RtResult<bool> {
    if !as_props(host, obj, st, name)? {
        return Ok(false);
    }
    let member = Value::Str(name.clone());
    if assign_ref_dimension(host, obj, st, &member, r)? {
        return Ok(true);
    }
    // The handler returns NULL, `read_property` a temporary.
    host.call_method(obj, "offsetGet", &[member])?;
    Err(RuntimeError::Error(
        "Cannot assign by reference to overloaded object".to_string(),
    ))
}

/// `write_property` handler; returns whether it was handled.
pub fn write_property(
    host: &mut dyn SplHost,
    obj: &Obj,
    st: &Rc<SplObject>,
    name: &ZStr,
    value: Value,
) -> RtResult<bool> {
    if !as_props(host, obj, st, name)? {
        return Ok(false);
    }
    write_dimension(host, obj, st, Some(&Value::Str(name.clone())), value)?;
    Ok(true)
}

/// `has_property` handler (`check`: 0 isset, 1 empty, 2 exists).
pub fn has_property(
    host: &mut dyn SplHost,
    obj: &Obj,
    st: &Rc<SplObject>,
    name: &ZStr,
    check: i32,
) -> RtResult<Option<bool>> {
    if !as_props(host, obj, st, name)? {
        return Ok(None);
    }
    has_dimension_ex(host, obj, st, true, &Value::Str(name.clone()), check).map(Some)
}

/// `unset_property` handler; returns whether it was handled.
pub fn unset_property(
    host: &mut dyn SplHost,
    obj: &Obj,
    st: &Rc<SplObject>,
    name: &ZStr,
) -> RtResult<bool> {
    if !as_props(host, obj, st, name)? {
        return Ok(false);
    }
    unset_dimension(host, obj, st, &Value::Str(name.clone()))?;
    Ok(true)
}

/// `compare` handler (`spl_array_compare_objects`).
pub fn compare(host: &mut dyn SplHost, a: &Obj, b: &Obj) -> RtResult<i32> {
    let (Some(sa), Some(sb)) = (host.spl_state(a), host.spl_state(b)) else {
        return Ok(1);
    };
    if sa.array(|_| ()).is_err() || sb.array(|_| ()).is_err() {
        return Ok(1);
    }
    let (ta, _) = target(host, a, &sa)?;
    let (tb, _) = target(host, b, &sb)?;
    let ha = table(host, &ta)?;
    let hb = table(host, &tb)?;
    let mut result = ops::compare_tables(&ha, &hb, host)?;
    let both_self = matches!((&ta, &tb), (Target::Props(x), Target::Props(y)) if Obj::ptr_eq(x, a) && Obj::ptr_eq(y, b));
    if result == 0 && !both_self {
        if a.class_name() != b.class_name() {
            return Ok(1);
        }
        let pa = host.std_properties(a);
        let pb = host.std_properties(b);
        result = ops::compare_tables(&pa, &pb, host)?;
    }
    Ok(result)
}

/// Clone support (`spl_array_object_new_ex` with `clone_orig`).
pub fn clone_into(
    host: &mut dyn SplHost,
    old: &Obj,
    new_obj: &Obj,
    fresh: &SplObject,
    st: &SplObject,
) -> RtResult<()> {
    let _ = new_obj;
    let (flags, iterator_class) = st.array(|a| (a.flags, a.iterator_class.clone()))?;
    let mut new_flags = flags & CLONE_MASK;
    let array = if flags & IS_SELF != 0 {
        Value::Null
    } else if host.instance_of(old, "ArrayObject") {
        let old_rc = state_of(host, old)?;
        let (tgt, _) = target(host, old, &old_rc)?;
        let t = table(host, &tgt)?;
        Value::Array(ZArray::from_table((**t).clone()))
    } else {
        new_flags |= USE_OTHER;
        Value::Object(old.clone())
    };
    fresh.array(|a| {
        a.flags = new_flags;
        a.array = array;
        a.iterator_class = iterator_class;
    })
}

/// The `ArrayIterator` `foreach` iterator (`spl_array_it_funcs`).
pub fn native_iterator(
    host: &mut dyn SplHost,
    obj: &Obj,
    st: &Rc<SplObject>,
    by_ref: bool,
) -> RtResult<Option<Box<dyn ObjectIterator>>> {
    // (Of the family, all but `ArrayObject` are `ArrayIterator`s.)
    if st.base() == "ArrayObject" {
        return Ok(None);
    }
    // The `ArrayObject` behind an iterator its `getIterator()` made, known
    // from the first step on.
    let inner = st.array(|a| match a.array.kind() {
        Kind::Object(o) if a.flags & (USE_OTHER | IS_SELF) == USE_OTHER => Some(o.clone()),
        _ => None,
    })?;
    let other = inner.and_then(|o| {
        let ist = state_of(host, &o).ok()?;
        (!Rc::ptr_eq(&ist, st)).then_some((o, ist))
    });
    Ok(Some(Box::new(ArrayIter {
        obj: obj.clone(),
        st: st.clone(),
        by_ref,
        other,
    })))
}

/// `foreach` over an `ArrayIterator`, sharing the object's position.
#[derive(Debug)]
pub struct ArrayIter {
    obj: Obj,
    st: Rc<SplObject>,
    by_ref: bool,
    /// The object this iterator iterates (`USE_OTHER`: the `ArrayObject`
    /// that made it) and its state, looked up once: each step checks the
    /// iterator still stores that object.
    other: Option<(Obj, Rc<SplObject>)>,
}

impl ObjectIterator for ArrayIter {
    /// `spl_array_it_get_gc`.
    fn gc_report(&self, report: &mut dyn FnMut(Held<'_>)) {
        report(Held::Object(&self.obj));
        if let Some((other, _)) = &self.other {
            report(Held::Object(other));
        }
    }
    fn rewind(&mut self, host: &mut dyn SplHost) -> RtResult<()> {
        rewind(host, &self.obj, &self.st)
    }
    fn valid(&mut self, host: &mut dyn SplHost) -> RtResult<bool> {
        current_value(host, &self.obj, &self.st).map(|v| v.is_some())
    }
    fn current(&mut self, host: &mut dyn SplHost) -> RtResult<Option<Value>> {
        let (tgt, is_obj) = target(host, &self.obj, &self.st)?;
        let by_ref = self.by_ref;
        with_pos(host, &self.st, &tgt, is_obj, |ht, pos| {
            let p = ht.valid_pos(pos);
            let v = if by_ref {
                ht.at_mut(p).map(|slot| Value::Reference(slot.make_ref()))
            } else {
                ht.at(p).map(|(_, v)| v.clone())
            };
            (pos, v)
        })
    }
    fn key(&mut self, host: &mut dyn SplHost) -> RtResult<Option<Value>> {
        current_key(host, &self.obj, &self.st).map(Some)
    }
    fn next(&mut self, host: &mut dyn SplHost) -> RtResult<()> {
        next(host, &self.obj, &self.st).map(|_| ())
    }
    fn supports_fetch(&self) -> bool {
        true
    }
    /// `next`, `valid`, `current` and `key` in one storage access (one
    /// `spl_array_get_hash_table` resolution instead of four).
    fn fetch(
        &mut self,
        host: &mut dyn SplHost,
        advance: bool,
        want_key: bool,
    ) -> RtResult<Option<(Option<Value>, Option<Value>)>> {
        let by_ref = self.by_ref;
        let (mut v, mut k) = (Value::Null, Value::Null);
        match self.quick_fetch(advance, &mut v, want_key.then_some(&mut k)) {
            QuickStep::Item => return Ok(Some((Some(v), want_key.then_some(k)))),
            QuickStep::End => return Ok(None),
            QuickStep::No => {}
        }
        if self.other.is_none() {
            // Remember the `ArrayObject` behind the iterator (when it is
            // one) for the next steps.
            let inner = self.st.array(|a| match a.array.kind() {
                Kind::Object(o) if a.flags & (USE_OTHER | IS_SELF) == USE_OTHER => Some(o.clone()),
                _ => None,
            })?;
            if let Some(o) = inner {
                if let Ok(ist) = state_of(host, &o) {
                    if !Rc::ptr_eq(&ist, &self.st) {
                        self.other = Some((o, ist));
                    }
                }
            }
        }
        let (tgt, is_obj) = target(host, &self.obj, &self.st)?;
        with_pos(host, &self.st, &tgt, is_obj, |ht, pos| {
            fetch_step(ht, pos, advance, want_key, by_ref, is_obj)
        })
    }
    /// `rewind` on the array the iterator walks, when that is a plain
    /// array (its own, or the one of the `ArrayObject` that made it): the
    /// position registered there, at the first element.
    fn quick_rewind(&mut self) -> bool {
        if let Some((cached, inner)) = &self.other {
            return self
                .st
                .array(|a| {
                    if a.flags & (IS_SELF | USE_OTHER) != USE_OTHER {
                        return false;
                    }
                    let Kind::Object(o) = a.array.kind() else {
                        return false;
                    };
                    if !Obj::ptr_eq(o, cached) {
                        return false;
                    }
                    let id = a.ht_iter;
                    let id = inner.array(|b| {
                        if b.flags & (IS_SELF | USE_OTHER) != 0 {
                            return None;
                        }
                        Some(rewind_at(b.array.as_array_mut()?, id))
                    });
                    let Ok(Some(id)) = id else {
                        return false;
                    };
                    a.ht_iter = Some(id);
                    true
                })
                .unwrap_or(false);
        }
        self.st
            .array(|a| {
                if a.flags & IS_SELF != 0 || !matches!(a.array.kind(), Kind::Array(_)) {
                    return false;
                }
                let id = a.ht_iter;
                let Some(ht) = a.array.as_array_mut() else {
                    return false;
                };
                let id = rewind_at(ht, id);
                a.ht_iter = Some(id);
                true
            })
            .unwrap_or(false)
    }
    /// The step on the array the iterator walks, when that is a plain
    /// array (its own, or the one of the `ArrayObject` that made it) and
    /// the position is registered (`rewind` has seen to it): what `target`
    /// and `with_pos` do, in one access of the state.
    fn quick_fetch(
        &mut self,
        advance: bool,
        value: &mut Value,
        key: Option<&mut Value>,
    ) -> QuickStep {
        let by_ref = self.by_ref;
        if let Some((cached, inner)) = &self.other {
            return fetch_through(&self.st, cached, inner, advance, by_ref, value, key);
        }
        self.st
            .array(|a| {
                let Some(id) = a.ht_iter else {
                    return QuickStep::No;
                };
                if a.flags & IS_SELF != 0 || !matches!(a.array.kind(), Kind::Array(_)) {
                    return QuickStep::No;
                }
                match a.array.as_array_mut() {
                    Some(ht) => fetch_at(ht, id, advance, by_ref, value, key),
                    None => QuickStep::No,
                }
            })
            .unwrap_or(QuickStep::No)
    }
}

/// [`ArrayIter::quick_fetch`] for an iterator reading through the
/// `ArrayObject` that made it (`USE_OTHER`): that object's own array,
/// when `st` still stores `cached` and its state `inner` holds a plain
/// array.
fn fetch_through(
    st: &SplObject,
    cached: &Obj,
    inner: &SplObject,
    advance: bool,
    by_ref: bool,
    value: &mut Value,
    key: Option<&mut Value>,
) -> QuickStep {
    st.array(|a| {
        let Some(id) = a.ht_iter else {
            return QuickStep::No;
        };
        if a.flags & (IS_SELF | USE_OTHER) != USE_OTHER {
            return QuickStep::No;
        }
        let Kind::Object(o) = a.array.kind() else {
            return QuickStep::No;
        };
        if !Obj::ptr_eq(o, cached) {
            return QuickStep::No;
        }
        inner
            .array(|b| {
                if b.flags & (IS_SELF | USE_OTHER) != 0 {
                    return QuickStep::No;
                }
                match b.array.as_array_mut() {
                    Some(ht) => fetch_at(ht, id, advance, by_ref, value, key),
                    None => QuickStep::No,
                }
            })
            .unwrap_or(QuickStep::No)
    })
    .unwrap_or(QuickStep::No)
}

/// [`rewind`] on a plain array: its iterator `id` (registered now when
/// there is none) at the first element, as `with_pos` leaves it.
fn rewind_at(ht: &mut HashTable, id: Option<php_runtime::IterId>) -> php_runtime::IterId {
    let first = ht.valid_pos(0);
    match id {
        Some(id) => {
            // (Asked for its position: an iterator of another table moves
            // to this one.)
            let _ = ht.iterator_pos_kept(id);
            ht.iterator_set_pos(id, first);
            id
        }
        None => ht.iterator_add(first),
    }
}

/// [`fetch_step`] of a plain array at the position of its iterator `id`,
/// the element written to `value` and `key`.
#[inline]
fn fetch_at(
    ht: &mut HashTable,
    id: php_runtime::IterId,
    advance: bool,
    by_ref: bool,
    value: &mut Value,
    key: Option<&mut Value>,
) -> QuickStep {
    let mut pos = ht.iterator_pos_kept(id);
    if advance {
        pos = ht.pos_forward(pos);
    }
    ht.iterator_set_pos(id, pos);
    let p = ht.valid_pos(pos);
    if by_ref {
        let Some(slot) = ht.at_mut(p) else {
            return QuickStep::End;
        };
        *value = Value::Reference(slot.make_ref());
    }
    let Some((k, v)) = ht.at(p) else {
        return QuickStep::End;
    };
    if !by_ref {
        *value = v.clone();
    }
    if let Some(key) = key {
        *key = k.to_value();
    }
    QuickStep::Item
}

/// One `foreach` step of an `ArrayIterator` over `ht` from `pos`: moved on
/// first when `advance`, then the element there (none at the end), and the
/// position to store.
// (The flags are `ObjectIterator::fetch`'s and the iterator's own.)
#[allow(clippy::type_complexity, clippy::fn_params_excessive_bools)]
fn fetch_step(
    ht: &mut HashTable,
    pos: u32,
    advance: bool,
    want_key: bool,
    by_ref: bool,
    is_obj: bool,
) -> (u32, Option<(Option<Value>, Option<Value>)>) {
    let pos = if advance {
        let np = ht.pos_forward(pos);
        if is_obj {
            skip_protected(ht, np)
        } else {
            np
        }
    } else {
        pos
    };
    let p = ht.valid_pos(pos);
    let Some((k, v)) = ht.at(p) else {
        return (pos, None);
    };
    let k = want_key.then(|| k.to_value());
    let v = if by_ref {
        ht.at_mut(p).map(|slot| Value::Reference(slot.make_ref()))
    } else {
        Some(v.clone())
    };
    (pos, Some((v, k)))
}

fn rewind(host: &mut dyn SplHost, this: &Obj, st: &Rc<SplObject>) -> RtResult<()> {
    let (tgt, is_obj) = target(host, this, st)?;
    with_pos(host, st, &tgt, is_obj, |ht, _| {
        let p = ht.valid_pos(0);
        (if is_obj { skip_protected(ht, p) } else { p }, ())
    })
}

/// `spl_array_next_ex`: whether there are more elements afterwards.
fn next(host: &mut dyn SplHost, this: &Obj, st: &Rc<SplObject>) -> RtResult<bool> {
    let (tgt, is_obj) = target(host, this, st)?;
    with_pos(host, st, &tgt, is_obj, |ht, pos| {
        let mut np = ht.pos_forward(pos);
        if is_obj {
            np = skip_protected(ht, np);
        }
        let more = ht.at(ht.valid_pos(np)).is_some();
        (np, more)
    })
}

fn current_key(host: &mut dyn SplHost, this: &Obj, st: &Rc<SplObject>) -> RtResult<Value> {
    let (tgt, is_obj) = target(host, this, st)?;
    with_pos(host, st, &tgt, is_obj, |ht, pos| {
        (
            pos,
            ht.at(ht.valid_pos(pos))
                .map_or(Value::Null, |(k, _)| k.to_value()),
        )
    })
}

fn current_value(
    host: &mut dyn SplHost,
    this: &Obj,
    st: &Rc<SplObject>,
) -> RtResult<Option<Value>> {
    let (tgt, is_obj) = target(host, this, st)?;
    with_pos(host, st, &tgt, is_obj, |ht, pos| {
        (pos, ht.at(ht.valid_pos(pos)).map(|(_, v)| v.deref()))
    })
}

// ---------------------------------------------------------------------------
// Methods
// ---------------------------------------------------------------------------

/// `spl_array_set_array`. `from` is where the caller has `array` from: the
/// argument, or the entry of `__unserialize()`'s data.
#[allow(clippy::too_many_arguments)] // php-src's, and what its `zval *` says
fn set_array(
    host: &mut dyn SplHost,
    func: &str,
    this: &Obj,
    st: &Rc<SplObject>,
    array: &Value,
    from: Option<&Value>,
    mut ar_flags: i64,
    just_array: bool,
) -> RtResult<()> {
    if st.array(|a| a.apply_count)? > 0 {
        return Err(sorting_error());
    }
    // `Z_REFCOUNT_P(array) == 1`: an argument nothing else holds is
    // stored itself, any other is copied (`zend_array_dup`). php-src's one
    // handle is up to three here: `array`, `from` and the frame's.
    let held_elsewhere = match array.kind() {
        Kind::Array(a) => {
            let in_from =
                from.is_some_and(|v| matches!(v.kind(), Kind::Array(b) if ZArray::ptr_eq(a, b)));
            let own = 1 + usize::from(in_from) + host.frame_handles(a);
            a.is_uncounted() || a.refcount() as usize > own
        }
        _ => true,
    };
    let new_array = match array.deref().into_owned() {
        Owned::Array(a) if held_elsewhere => Value::Array(ZArray::from_table(a.table().clone())),
        Owned::Array(a) => Value::Array(a),
        Owned::Object(o) => {
            let which = if host.instance_of(this, "ArrayIterator") {
                "ArrayIterator"
            } else {
                "ArrayObject"
            };
            host.diagnostic(
                ErrorLevel::Deprecated,
                &format!(
                    "{func}(): Using an object as a backing array for {which} is deprecated, as it allows violating class constraints and invariants"
                ),
            )?;
            let other_is_array = host.spl_state(&o).is_some_and(|s| s.array(|_| ()).is_ok());
            if other_is_array {
                if just_array {
                    let other = state_of(host, &o)?;
                    ar_flags = other.array(|a| a.flags)? & !INT_MASK;
                }
                if Obj::ptr_eq(&o, this) {
                    ar_flags |= IS_SELF;
                    Value::Null
                } else {
                    ar_flags |= USE_OTHER;
                    Value::Object(o)
                }
            } else {
                let overloaded = host.spl_state(&o).is_some_and(|s| s.fixed(|_| ()).is_ok())
                    || host.is_overloaded_object(&o);
                if overloaded {
                    return Err(invalid_argument(format!(
                        "Overloaded object of type {} is not compatible with {}",
                        o.class_name(),
                        this.class_name()
                    )));
                }
                if php_runtime::RuntimeContext::is_enum(host, &o) {
                    return Err(invalid_argument(format!(
                        "Enums are not compatible with {}",
                        this.class_name()
                    )));
                }
                Value::Object(o)
            }
        }
        _ => return Ok(()),
    };
    let garbage = st.array(|a| {
        a.release_ht_iter();
        let old = std::mem::replace(&mut a.array, new_array);
        a.flags &= !IS_SELF & !USE_OTHER;
        a.flags |= ar_flags;
        old
    })?;
    drop(garbage);
    Ok(())
}

fn array_or_object_arg(a: &Args<'_>, i: usize) -> RtResult<Value> {
    match a.raw(i).into_owned() {
        v @ (Owned::Array(_) | Owned::Object(_)) => Ok(Value::from(v)),
        _ => Err(a.type_error(i, "array")),
    }
}

#[allow(clippy::many_single_char_names)]
fn class_arg(host: &mut dyn SplHost, a: &Args<'_>, i: usize) -> RtResult<ZStr> {
    let v = a.raw(i);
    let name = match v.kind() {
        Kind::Str(s) => s.clone(),
        Kind::Object(o) => match host
            .cast_object(o, php_runtime::CastTarget::String)?
            .map(Value::into_owned)
        {
            Some(Owned::Str(s)) => s,
            _ => return Err(a.type_error(i, "a valid class name").into_valid()),
        },
        _ => return Err(a.type_error(i, "a valid class name").into_valid()),
    };
    match host.class_is_a(&name, "ArrayIterator")? {
        Some(true) => {
            let n = name.as_bytes();
            let n = n.strip_prefix(b"\\").unwrap_or(n);
            Ok(ZStr::from(n))
        }
        _ => Err(type_error(format!(
            "{} must be a class name derived from ArrayIterator, \"{}\" given",
            a.arg_prefix(i),
            name.to_string_lossy()
        ))),
    }
}

/// Methods of `ArrayObject`, `ArrayIterator` and `RecursiveArrayIterator`.
#[allow(clippy::too_many_lines)]
/// `ArrayObject::getIterator()`: a new object of the configured iterator
/// class iterating `this`.
fn new_iterator(host: &mut dyn SplHost, this: &Obj, st: &Rc<SplObject>) -> RtResult<Obj> {
    new_iterator_with_state(host, this, st).map(|(it, _)| it)
}

/// [`new_iterator`], with the new object's state.
fn new_iterator_with_state(
    host: &mut dyn SplHost,
    this: &Obj,
    st: &Rc<SplObject>,
) -> RtResult<(Obj, Rc<SplObject>)> {
    let (flags, ic) = st.array(|s| (s.flags, s.iterator_class.clone()))?;
    let it = host.create_object(&ic)?;
    let ist = state_of(host, &it)?;
    let this_val = Value::Object(this.clone());
    ist.array(|s| {
        s.flags = (flags & CLONE_MASK) | USE_OTHER;
        s.array = this_val;
        s.iterator_class = ic;
    })?;
    Ok((it, ist))
}

/// `foreach` over an `ArrayObject` whose `getIterator()` is its own and
/// whose iterator class is `ArrayIterator` or `RecursiveArrayIterator`:
/// the iterator object `getIterator()` would return, made without the
/// method call (nothing observable happens in it for these classes, which
/// cannot fail to be created). `None` for anything else, and while an
/// observer sees calls: `ArrayObject` has no `get_iterator` handler
/// (`spl_array.c`), so C calls `getIterator()` through
/// `zend_user_it_new_iterator`, and the observer sees that call.
///
/// With it, that object's `foreach` iterator: the one `get_iterator` of
/// its class gives, which is `ArrayIterator`'s own for both classes
/// (neither has a method of a user class, and both iterate by reference).
pub(crate) fn aggregate_native_iterator(
    host: &mut dyn SplHost,
    this: &Obj,
    st: &Rc<SplObject>,
    by_ref: bool,
) -> RtResult<Option<Box<dyn ObjectIterator>>> {
    let plain = st.array(|s| {
        let ic = s.iterator_class.as_bytes();
        ic.eq_ignore_ascii_case(b"ArrayIterator")
            || ic.eq_ignore_ascii_case(b"RecursiveArrayIterator")
    })?;
    if !plain || host.has_user_method(this, "getIterator") || host.observer_enabled() {
        return Ok(None);
    }
    let (it, ist) = new_iterator_with_state(host, this, st)?;
    Ok(Some(Box::new(ArrayIter {
        obj: it,
        st: ist,
        by_ref,
        // (Each step checks that the iterator still reads through `this`
        // and that `this` holds a plain array.)
        other: Some((this.clone(), st.clone())),
    })))
}

/// `ArrayObject` / `ArrayIterator` methods.
#[allow(clippy::too_many_lines)] // one arm per method of the two classes
pub(crate) fn call(
    host: &mut dyn SplHost,
    class: &'static str,
    method: &str,
    known: Option<&'static str>,
    this: Option<&Obj>,
    args: &[Value],
) -> Option<RtResult<Value>> {
    let this = match this_obj(this) {
        Ok(t) => t,
        Err(e) => return Some(Err(e)),
    };
    // `Class::method` for the argument errors: given (`known`) for a method
    // `class` is known to declare (`crate::MethodNames::func`), else made
    // from the declaration found by name.
    let made;
    let func: &str = if let Some(f) = known {
        f
    } else {
        let name = crate::classes::find_method_static(class, method)
            .filter(|(decl, _)| *decl == class)
            .map(|(_, m)| m.name)?;
        made = crate::classes::func_name(class, name);
        &made
    };
    Some((|| -> RtResult<Value> {
        let st = state_of(host, this)?;
        match method {
            "__construct" => {
                if args.is_empty() {
                    return Ok(Value::Null);
                }
                let max = if class == "ArrayObject" { 3 } else { 2 };
                let a = Args::new(
                    func,
                    args,
                    &["array", "flags", "iteratorClass"],
                    0,
                    Some(max),
                )?;
                let array = array_or_object_arg(&a, 0)?;
                let flags = a.opt_long(host, 1, 0)?;
                if a.len() > 2 {
                    let c = class_arg(host, &a, 2)?;
                    st.array(|s| s.iterator_class = c)?;
                }
                set_array(
                    host,
                    func,
                    this,
                    &st,
                    &array,
                    args.first(),
                    flags & !INT_MASK,
                    a.len() == 1,
                )?;
                Ok(Value::Null)
            }
            "offsetexists" => {
                let a = Args::new(func, args, &["key"], 1, Some(1))?;
                has_dimension_ex(host, this, &st, false, &a.raw(0), 2).map(Value::Bool)
            }
            "offsetget" => {
                let a = Args::new(func, args, &["key"], 1, Some(1))?;
                let k = a.raw(0);
                read_dimension_ex(host, this, &st, false, Some(&k), DimKind::Read)
                    .map(|v| v.deref())
            }
            "offsetset" => {
                let a = Args::new(func, args, &["key", "value"], 2, Some(2))?;
                let k = a.raw(0);
                write_dimension_ex(host, this, &st, false, Some(&k), a.raw(1))?;
                Ok(Value::Null)
            }
            "offsetunset" => {
                let a = Args::new(func, args, &["key"], 1, Some(1))?;
                unset_dimension_ex(host, this, &st, false, &a.raw(0))?;
                Ok(Value::Null)
            }
            "append" => {
                let a = Args::new(func, args, &["value"], 1, Some(1))?;
                let (_, is_obj) = target(host, this, &st)?;
                if is_obj {
                    return Err(error(format!(
                        "Cannot append properties to objects, use {}::offsetSet() instead",
                        this.class_name()
                    )));
                }
                write_dimension(host, this, &st, None, a.raw(0))?;
                Ok(Value::Null)
            }
            "getarraycopy" => {
                Args::none(func, args)?;
                let (tgt, _) = target(host, this, &st)?;
                let t = table(host, &tgt)?;
                Ok(Value::Array(ZArray::from_table((**t).clone())))
            }
            "count" => {
                Args::none(func, args)?;
                count_helper(host, this, &st).map(Value::Int)
            }
            "getflags" => {
                Args::none(func, args)?;
                st.array(|s| Value::Int(s.flags & !INT_MASK))
            }
            "setflags" => {
                let a = Args::new(func, args, &["flags"], 1, Some(1))?;
                let f = a.long(host, 0)?;
                st.array(|s| s.flags = (s.flags & INT_MASK) | (f & !INT_MASK))?;
                Ok(Value::Null)
            }
            "asort" | "ksort" => {
                let a = Args::new(func, args, &["flags"], 0, Some(1))?;
                let flags = a.opt_long(host, 0, 0)?;
                sort_method(host, this, &st, method, Some(Value::Int(flags)))
            }
            "uasort" | "uksort" => {
                let a = Args::new(func, args, &["callback"], 1, Some(1))?;
                sort_method(host, this, &st, method, Some(a.raw(0)))
            }
            "natsort" | "natcasesort" => {
                Args::none(func, args)?;
                sort_method(host, this, &st, method, None)
            }
            "serialize" => {
                Args::none(func, args)?;
                let (flags, array) = st.array(|s| (s.flags, s.array.clone()))?;
                let mut all = vec![Value::Int(flags & CLONE_MASK)];
                if flags & IS_SELF == 0 {
                    all.push(array);
                }
                all.push(Value::Array(host.std_properties(this)));
                let pieces = serial::serialize_seq(host, &all)?;
                let n = pieces.len();
                let mut buf = b"x:".to_vec();
                for (i, p) in pieces.into_iter().enumerate() {
                    if i == n - 1 {
                        buf.extend_from_slice(b"m:");
                        buf.extend(p);
                    } else {
                        buf.extend(p);
                        if i > 0 {
                            buf.push(b';');
                        }
                    }
                }
                Ok(Value::Str(buf.into()))
            }
            "unserialize" => {
                let a = Args::new(func, args, &["data"], 1, Some(1))?;
                let data = a.str(host, 0)?;
                legacy_unserialize(host, func, this, &st, data.as_bytes())?;
                Ok(Value::Null)
            }
            "__serialize" => {
                Args::none(func, args)?;
                let (flags, array, ic) =
                    st.array(|s| (s.flags, s.array.clone(), s.iterator_class.clone()))?;
                let storage = if flags & IS_SELF != 0 {
                    Value::Null
                } else {
                    array
                };
                let props = host.std_properties(this);
                let ic = if ic.eq_ignore_ascii_case(b"ArrayIterator") {
                    Value::Null
                } else {
                    Value::Str(ic)
                };
                Ok(Value::Array(ZArray::from_values([
                    Value::Int(flags & CLONE_MASK),
                    storage,
                    Value::Array(ZArray::from_table(props.to_symtable())),
                    ic,
                ])))
            }
            "__unserialize" => {
                let a = Args::new(func, args, &["data"], 1, Some(1))?;
                let data = a.array(0)?;
                unserialize(host, func, this, &st, &data)?;
                Ok(Value::Null)
            }
            "__debuginfo" => {
                Args::none(func, args)?;
                debug_info(host, this, &st).map(Value::Array)
            }
            "getiterator" => {
                Args::none(func, args)?;
                new_iterator(host, this, &st).map(Value::Object)
            }
            "exchangearray" => {
                let a = Args::new(func, args, &["array"], 1, Some(1))?;
                let array = array_or_object_arg(&a, 0)?;
                if st.array(|s| s.apply_count)? > 0 {
                    return Err(sorting_error());
                }
                let (tgt, _) = target(host, this, &st)?;
                let old = table(host, &tgt)?;
                let copy = Value::Array(ZArray::from_table((**old).clone()));
                set_array(host, func, this, &st, &array, args.first(), 0, true)?;
                Ok(copy)
            }
            "setiteratorclass" => {
                let a = Args::new(func, args, &["iteratorClass"], 1, Some(1))?;
                let c = class_arg(host, &a, 0)?;
                st.array(|s| s.iterator_class = c)?;
                Ok(Value::Null)
            }
            "getiteratorclass" => {
                Args::none(func, args)?;
                st.array(|s| Value::Str(s.iterator_class.clone()))
            }
            "rewind" => {
                Args::none(func, args)?;
                rewind(host, this, &st)?;
                Ok(Value::Null)
            }
            "seek" => {
                let a = Args::new(func, args, &["offset"], 1, Some(1))?;
                let opos = a.long(host, 0)?;
                if opos >= 0 {
                    rewind(host, this, &st)?;
                    let mut ok = true;
                    let mut position = opos;
                    while position > 0 {
                        position -= 1;
                        ok = next(host, this, &st)?;
                        if !ok {
                            break;
                        }
                    }
                    if ok && current_value(host, this, &st)?.is_some() {
                        return Ok(Value::Null);
                    }
                }
                Err(out_of_bounds(format!(
                    "Seek position {opos} is out of range"
                )))
            }
            "current" => {
                Args::none(func, args)?;
                current_value(host, this, &st).map(Option::unwrap_or_default)
            }
            "key" => {
                Args::none(func, args)?;
                current_key(host, this, &st)
            }
            "next" => {
                Args::none(func, args)?;
                next(host, this, &st)?;
                Ok(Value::Null)
            }
            "valid" => {
                Args::none(func, args)?;
                current_value(host, this, &st).map(|v| Value::Bool(v.is_some()))
            }
            "haschildren" => {
                Args::none(func, args)?;
                let flags = st.array(|s| s.flags)?;
                Ok(Value::Bool(
                    match current_value(host, this, &st)?.map(Value::into_owned) {
                        Some(Owned::Array(_)) => true,
                        Some(Owned::Object(_)) => flags & CHILD_ARRAYS_ONLY == 0,
                        _ => false,
                    },
                ))
            }
            "getchildren" => {
                Args::none(func, args)?;
                let flags = st.array(|s| s.flags)?;
                let Some(entry) = current_value(host, this, &st)? else {
                    return Ok(Value::Null);
                };
                if let Kind::Object(o) = entry.kind() {
                    if flags & CHILD_ARRAYS_ONLY != 0 {
                        return Ok(Value::Null);
                    }
                    let cls = this.class_name();
                    if host.instance_of(o, &cls.to_string_lossy()) {
                        return Ok(entry);
                    }
                }
                let o = host.instantiate(&this.class_name(), &[entry, Value::Int(flags)])?;
                Ok(Value::Object(o))
            }
            _ => Err(RuntimeError::Error(format!(
                "Call to undefined method {func}()"
            ))),
        }
    })())
}

/// `spl_array_method`: runs one of the global sort functions on the
/// storage while modifications are prohibited.
fn sort_method(
    host: &mut dyn SplHost,
    this: &Obj,
    st: &Rc<SplObject>,
    func: &str,
    extra: Option<Value>,
) -> RtResult<Value> {
    let (tgt, _) = target(host, this, st)?;
    let t = table(host, &tgt)?;
    let r = PhpRef::new(Value::Array(Lent::into_inner(t)));
    st.array(|s| s.apply_count += 1)?;
    let sent = std::iter::once(Value::Reference(r.clone()));
    host.enter_function(func, sent.chain(extra.clone()).collect());
    let res = (|| -> RtResult<()> {
        match func {
            "asort" | "ksort" => {
                let flags = match extra.map(Value::into_owned) {
                    Some(Owned::Int(n)) => n,
                    _ => 0,
                };
                if func == "asort" {
                    php_stdarr::sort::asort(host, &r, flags)
                } else {
                    php_stdarr::sort::ksort(host, &r, flags)
                }
            }
            "natsort" => php_stdarr::sort::natsort(host, &r),
            "natcasesort" => php_stdarr::sort::natcasesort(host, &r),
            _ => {
                let cb = extra.unwrap_or_default();
                if let Err(reason) = host.check_callable(&cb) {
                    return Err(type_error(format!(
                        "{func}(): Argument #2 ($callback) must be a valid callback, {reason}"
                    )));
                }
                user_sort(host, &r, &cb, func == "uksort")
            }
        }
    })();
    let res = host.leave_function(res);
    st.array(|s| s.apply_count -= 1)?;
    // `ZVAL_NULL(Z_REFVAL(params[0]))`: the table is no more the reference's.
    if let Owned::Array(sorted) = r.replace(Value::Null).into_owned() {
        let sorted = Lent::new(sorted);
        with_ht(host, &tgt, |ht| {
            // The iterators of `foreach` by reference stay with the table.
            drop(ht.replace_contents((**sorted).clone()));
        })?;
        // `zend_array_sort`: a table of several elements is held while it is
        // sorted, and released.
        if let Target::Own(own) = &tgt {
            own.array(|a| {
                let sorted = a.array.as_array().filter(|z| z.len() > 1);
                if let Some(z) = sorted.filter(|z| z.gc_root_mark() == 0) {
                    php_runtime::ref_roots::array_released(z);
                }
            })?;
        }
    }
    res?;
    Ok(Value::Bool(true))
}

fn user_sort<'h>(
    host: &mut (dyn SplHost + 'h),
    r: &PhpRef,
    cb: &Value,
    by_key: bool,
) -> RtResult<()> {
    let mut call = |h: &mut (dyn SplHost + 'h), a: &[Value]| h.call_callable(cb, a);
    let func = if by_key { "uksort" } else { "uasort" };
    // A copy, as in `php_usort`. (The array itself is no possible root here:
    // php-src frees it, `zend_array_release(*ht_ptr)`.)
    let mut copy = match r.borrow().kind() {
        Kind::Array(a) if !a.is_empty() => (**a).clone(),
        _ => return Ok(()),
    };
    let res = php_stdarr::sort::user_sort_table::<dyn SplHost + 'h>(
        host, func, &mut copy, &mut call, by_key, false,
    );
    r.set(Value::Array(ZArray::from_table(copy)));
    res
}

fn unserialize(
    host: &mut dyn SplHost,
    func: &str,
    this: &Obj,
    st: &Rc<SplObject>,
    data: &ZArray,
) -> RtResult<()> {
    // (None of them is dereferenced: a reference is ill-typed.)
    let flags = data.get_int(0).cloned();
    let storage = data.get_int(1).cloned();
    let members = data.get_int(2).cloned();
    let iterator_class = data.get_int(3).cloned();
    let (Some(Kind::Int(&flags)), Some(storage), Some(Kind::Array(members))) = (
        flags.as_ref().map(Value::kind),
        storage,
        members.as_ref().map(Value::kind),
    ) else {
        return Err(unexpected_value(
            "Incomplete or ill-typed serialization data",
        ));
    };
    if !matches!(
        iterator_class.as_ref().map(Value::kind),
        None | Some(Kind::Undef | Kind::Null | Kind::Str(_))
    ) {
        return Err(unexpected_value(
            "Incomplete or ill-typed serialization data",
        ));
    }
    st.array(|s| {
        s.flags &= !CLONE_MASK;
        s.flags |= flags & CLONE_MASK;
    })?;
    if flags & IS_SELF != 0 {
        st.array(|s| s.array = Value::Null)?;
    } else {
        if !matches!(storage.kind(), Kind::Array(_) | Kind::Object(_)) {
            return Err(invalid_argument(
                "Passed variable is not an array or object",
            ));
        }
        set_array(host, func, this, st, &storage, data.get_int(1), 0, true)?;
    }
    host.properties_load(this, members)?;
    if let Some(Owned::Str(c)) = iterator_class.map(Value::into_owned) {
        let known = match host.class_is_a(&c, "ArrayIterator") {
            Ok(known) => known,
            Err(earlier) => {
                let later = unexpected_value(format!(
                    "Cannot deserialize ArrayObject with iterator class '{}'; no such class exists",
                    c.to_string_lossy()
                ));
                return Err(host.throw_after(earlier, later));
            }
        };
        match known {
            None => {
                return Err(unexpected_value(format!(
                    "Cannot deserialize ArrayObject with iterator class '{}'; no such class exists",
                    c.to_string_lossy()
                )))
            }
            Some(false) => {
                return Err(unexpected_value(format!(
                    "Cannot deserialize ArrayObject with iterator class '{}'; this class is not derived from ArrayIterator",
                    c.to_string_lossy()
                )))
            }
            Some(true) => st.array(|s| s.iterator_class = c)?,
        }
    }
    Ok(())
}

fn legacy_unserialize(
    host: &mut dyn SplHost,
    func: &str,
    this: &Obj,
    st: &Rc<SplObject>,
    buf: &[u8],
) -> RtResult<()> {
    if buf.is_empty() {
        return Ok(());
    }
    if st.array(|s| s.apply_count)? > 0 {
        return Err(sorting_error());
    }
    let err = |p: usize| unexpected_value(format!("Error at offset {p} of {} bytes", buf.len()));
    if buf.first() != Some(&b'x') {
        return Err(err(0));
    }
    if buf.get(1) != Some(&b':') {
        return Err(err(1));
    }
    let mut p = 2usize;
    // An exception `spl_array_set_array()` left pending (thrown on return).
    let mut pending = None;
    let (zflags, np) = serial::unserialize_at(host, buf, p).map_err(err)?;
    let Owned::Int(flags) = zflags.into_owned() else {
        return Err(err(np));
    };
    p = np - 1;
    if buf.get(p) != Some(&b';') {
        return Err(err(p));
    }
    p += 1;
    if flags & IS_SELF != 0 {
        st.array(|s| {
            s.flags &= !CLONE_MASK;
            s.flags |= flags & CLONE_MASK;
            s.array = Value::Null;
        })?;
    } else {
        if !matches!(buf.get(p), Some(b'a' | b'O' | b'C' | b'r')) {
            return Err(err(p));
        }
        let (array, np) = serial::unserialize_at(host, buf, p).map_err(err)?;
        if !matches!(array.kind(), Kind::Array(_) | Kind::Object(_)) {
            return Err(err(np));
        }
        p = np;
        st.array(|s| {
            s.flags &= !CLONE_MASK;
            s.flags |= flags & CLONE_MASK;
        })?;
        if let Kind::Array(_) = array.kind() {
            st.array(|s| {
                s.release_ht_iter();
                s.array = array;
            })?;
        } else if let Err(e) = set_array(host, func, this, st, &array, None, 0, true) {
            // `spl_array_set_array()` leaves its exception pending and
            // `ArrayObject::unserialize` goes on to load the members
            // (bug #70155): only a bailout stops it here.
            if matches!(e, RuntimeError::Fatal(_)) {
                return Err(e);
            }
            pending = Some(e);
        }
        if buf.get(p) != Some(&b';') {
            return Err(err(p));
        }
        p += 1;
    }
    if buf.get(p) != Some(&b'm') {
        return Err(err(p));
    }
    p += 1;
    if buf.get(p) != Some(&b':') {
        return Err(err(p));
    }
    p += 1;
    let (members, np) = serial::unserialize_at(host, buf, p).map_err(err)?;
    let Owned::Array(members) = members.into_owned() else {
        return Err(err(np));
    };
    host.properties_load(this, &members)?;
    pending.map_or(Ok(()), Err)
}

/// The value name used by `TypeError` messages (re-exported helper).
#[must_use]
pub fn given(v: &Value) -> String {
    value_name(v)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[allow(unused_imports)]
    use php_runtime::{KeyOwned, KeyRef, Kind, KindMut, Owned};

    /// A dropped array object gives its registered iterator slot back
    /// (`spl_array_object_free_storage`), so the next registration reuses it
    /// instead of growing the global iterator table on every
    /// `new ArrayIterator(...)` that is iterated.
    #[test]
    fn dropping_the_state_releases_its_iterator_slot() {
        let mut table = HashTable::new();
        table.insert(ArrayKey::Int(0), Value::Int(1));
        let first = table.iterator_add(0);
        let mut state = ArrayObject::new("ArrayIterator");
        state.ht_iter = Some(first);
        drop(state);
        let again = table.iterator_add(0);
        assert_eq!(again, first);
        table.iterator_del(again);
    }

    /// Replacing the storage releases the old position too (`spl_array_set_array`).
    #[test]
    fn releasing_the_iterator_clears_it() {
        let mut table = HashTable::new();
        table.insert(ArrayKey::Int(0), Value::Int(1));
        let mut state = ArrayObject::new("ArrayIterator");
        let id = table.iterator_add(0);
        state.ht_iter = Some(id);
        state.release_ht_iter();
        assert_eq!(state.ht_iter, None);
        assert_eq!(table.iterator_add(0), id);
    }

    /// An array object over a shared array gives back the count its
    /// iterator added to that array's table (`zend_hash_iterator_del`), so
    /// that hundreds of `ArrayIterator`s over one array do not saturate it
    /// (review of #48).
    #[test]
    fn released_iterators_lower_the_shared_tables_count() {
        let shared = php_runtime::ZArray::from_list_sized(2, [Value::Int(1), Value::Int(2)]);
        for _ in 0..300 {
            let mut state = ArrayObject::new("ArrayIterator");
            let mut held = shared.clone();
            // Registered as `with_pos` registers it: on the held table,
            // separated from `shared` (the object writes to its own copy).
            state.ht_iter = Some(held.make_mut().iterator_add(0));
            assert!(held.has_iterators());
            state.array = Value::Array(held.clone());
            drop(held);
            // A second holder of the object's table, as `getArrayCopy()`
            // makes one: the table stays shared while the object goes.
            let copy = match state.array.kind() {
                Kind::Array(z) => z.clone(),
                _ => unreachable!(),
            };
            drop(state);
            assert!(!copy.has_iterators(), "count kept after release");
        }
        assert!(!shared.has_iterators());
    }
}
