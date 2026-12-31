// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! Iteration over arbitrary traversables (`get_iterator`) and the
//! `iterator_to_array()`, `iterator_count()`, `iterator_apply()` functions.

use crate::args::{value_name, Args};
use crate::exceptions::{error, exception};
use crate::host::{Held, MethodIterator, ObjectIterator, QuickStep, SplHost};
use crate::object::SplObject;
use php_runtime::convert::dval_to_lval_safe;
use php_runtime::Owned;
use php_runtime::{
    ArrayKey, ErrorLevel, HashTable, KeyRef, Obj, RtResult, RuntimeError, Value, ZArray, ZStr,
};
use std::any::Any;

/// `ce->get_iterator(ce, obj, by_ref)` for any object: the VM's foreign
/// iterators, SPL native iterators, `Iterator` objects (method calls) and
/// `IteratorAggregate` objects (`getIterator()`, recursively).
///
/// Like `zend_iterator_init`, the new iterator holds an object handle
/// ([`SplHost::reserve_iterator_handle`]) until it is dropped, taken after
/// any `getIterator()` call. Callers that reserve the handle themselves
/// (the VM's `foreach`) use [`get_iterator_unhandled`].
pub fn get_iterator(
    host: &mut dyn SplHost,
    obj: &Obj,
    by_ref: bool,
) -> RtResult<Box<dyn ObjectIterator>> {
    let it = get_iterator_unhandled(host, obj, by_ref)?;
    Ok(match host.reserve_iterator_handle() {
        Some(handle) => with_handle(it, handle),
        None => it,
    })
}

/// Attaches an object handle token (from
/// [`SplHost::reserve_iterator_handle`]) to an iterator built without
/// [`get_iterator`], e.g. one created directly for
/// `zend_create_internal_iterator_zval`. The iterator is dropped before the
/// token.
#[must_use]
pub fn with_handle(it: Box<dyn ObjectIterator>, handle: Box<dyn Any>) -> Box<dyn ObjectIterator> {
    Box::new(HandledIterator {
        inner: it,
        _handle: handle,
    })
}

/// [`get_iterator`] without the iterator's object handle, for callers that
/// account for it themselves (the VM's `foreach` reserves one per loop).
pub fn get_iterator_unhandled(
    host: &mut dyn SplHost,
    obj: &Obj,
    by_ref: bool,
) -> RtResult<Box<dyn ObjectIterator>> {
    if let Some(it) = host.foreign_iterator(obj) {
        return it;
    }
    get_own_iterator_unhandled(host, obj, by_ref)
}

/// [`get_iterator_unhandled`] of an object whose class iterates through
/// php-spl's own handler (an SPL class or a subclass of one): another
/// extension's iterator is never asked for (the host's
/// [`SplHost::foreign_iterator`] would decline it), which saves its checks
/// on every `foreach` over an `ArrayIterator`.
pub fn get_own_iterator_unhandled(
    host: &mut dyn SplHost,
    obj: &Obj,
    by_ref: bool,
) -> RtResult<Box<dyn ObjectIterator>> {
    if let Some(it) = crate::handlers::native_iterator(host, obj, by_ref)? {
        return Ok(it);
    }
    if host.instance_of(obj, "Iterator") {
        if by_ref {
            return Err(error(
                "An iterator cannot be used with foreach by reference",
            ));
        }
        return Ok(Box::new(MethodIterator::new(obj.clone())));
    }
    if host.instance_of(obj, "IteratorAggregate") {
        let r = host.call_method(obj, "getIterator", &[])?;
        return match r.deref().into_owned() {
            Owned::Object(o) if host.instance_of(&o, "Traversable") => {
                get_iterator_unhandled(host, &o, by_ref)
            }
            _ => Err(exception(format!(
                "Objects returned by {}::getIterator() must be traversable or implement interface Iterator",
                obj.class_name()
            ))),
        };
    }
    Err(error(format!(
        "Object of type {} is not traversable",
        obj.class_name()
    )))
}

/// A `get_iterator` iterator with the object handle `zend_iterator_init`
/// gave it. Fields drop in order: the iterator (and the object it holds)
/// is released before its handle returns to the free list, as in
/// `zend_objects_store_del` (`free_obj`, then the handle).
struct HandledIterator {
    inner: Box<dyn ObjectIterator>,
    _handle: Box<dyn Any>,
}

impl ObjectIterator for HandledIterator {
    fn gc_report(&self, report: &mut dyn FnMut(Held<'_>)) {
        self.inner.gc_report(report);
    }
    fn rewind(&mut self, host: &mut dyn SplHost) -> RtResult<()> {
        self.inner.rewind(host)
    }
    fn valid(&mut self, host: &mut dyn SplHost) -> RtResult<bool> {
        self.inner.valid(host)
    }
    fn current(&mut self, host: &mut dyn SplHost) -> RtResult<Option<Value>> {
        self.inner.current(host)
    }
    fn key(&mut self, host: &mut dyn SplHost) -> RtResult<Option<Value>> {
        self.inner.key(host)
    }
    fn next(&mut self, host: &mut dyn SplHost) -> RtResult<()> {
        self.inner.next(host)
    }
    fn after_throw(&mut self, host: &mut dyn SplHost, e: RuntimeError) -> RuntimeError {
        self.inner.after_throw(host, e)
    }
    fn supports_fetch(&self) -> bool {
        self.inner.supports_fetch()
    }
    fn fetch(
        &mut self,
        host: &mut dyn SplHost,
        advance: bool,
        want_key: bool,
    ) -> RtResult<Option<(Option<Value>, Option<Value>)>> {
        self.inner.fetch(host, advance, want_key)
    }
    fn quick_next(&mut self) -> QuickStep {
        self.inner.quick_next()
    }
    fn quick_rewind(&mut self) -> bool {
        self.inner.quick_rewind()
    }
    fn quick_fetch(
        &mut self,
        advance: bool,
        value: &mut Value,
        key: Option<&mut Value>,
    ) -> QuickStep {
        self.inner.quick_fetch(advance, value, key)
    }
    fn quick_rewind_at(&mut self, depth: u32) -> bool {
        self.inner.quick_rewind_at(depth)
    }
    fn quick_fetch_at(
        &mut self,
        depth: u32,
        advance: bool,
        value: &mut Value,
        key: Option<&mut Value>,
    ) -> QuickStep {
        self.inner.quick_fetch_at(depth, advance, value, key)
    }
    fn method_iter(&self) -> Option<MethodIterator> {
        self.inner.method_iter()
    }
}

/// `zend_create_internal_iterator_zval`: an `InternalIterator` over the
/// object's native iterator.
pub fn internal_iterator_object(host: &mut dyn SplHost, obj: &Obj) -> RtResult<Value> {
    let it = get_iterator(host, obj, false)?;
    host.new_internal_iterator(it)
}

/// `array_set_zval_key`: stores `value` under an arbitrary key value.
pub fn set_zval_key(
    host: &mut dyn SplHost,
    ht: &mut HashTable,
    key: &Value,
    value: Value,
) -> RtResult<()> {
    let k = match key.deref().into_owned() {
        Owned::Str(s) => ArrayKey::from_zstr(&s),
        Owned::Resource(r) => {
            host.diagnostic(
                ErrorLevel::Warning,
                &format!(
                    "Resource ID#{} used as offset, casting to integer ({})",
                    r.handle(),
                    r.handle()
                ),
            )?;
            ArrayKey::Int(r.handle())
        }
        Owned::Bool(b) => ArrayKey::Int(i64::from(b)),
        Owned::Int(n) => ArrayKey::Int(n),
        Owned::Float(d) => ArrayKey::Int(dval_to_lval_safe(d, host)?),
        Owned::Undef | Owned::Null => {
            host.diagnostic(
                ErrorLevel::Deprecated,
                "Using null as an array offset is deprecated, use an empty string instead",
            )?;
            ArrayKey::Str(ZStr::empty())
        }
        other => {
            return Err(crate::exceptions::type_error(format!(
                "Cannot access offset of type {} on array",
                Value::from(other).type_name()
            )));
        }
    };
    ht.insert(k, value);
    Ok(())
}

/// `spl_iterator_apply`: drives an object iterator, calling `f` for each
/// element until it returns `false`.
pub fn apply(
    host: &mut dyn SplHost,
    obj: &Obj,
    f: &mut dyn FnMut(&mut dyn SplHost, &mut dyn ObjectIterator) -> RtResult<bool>,
) -> RtResult<()> {
    let mut it = get_iterator(host, obj, false)?;
    let mut advance = false;
    rewind(host, it.as_mut())?;
    while reach(host, it.as_mut(), advance)? {
        if !f(host, it.as_mut())? {
            break;
        }
        advance = true;
    }
    Ok(())
}

/// `rewind`, on the iterator's state alone when it can be.
fn rewind(host: &mut dyn SplHost, it: &mut dyn ObjectIterator) -> RtResult<()> {
    if it.quick_rewind() {
        return Ok(());
    }
    it.rewind(host)
}

/// `move_forward` (when `advance`) and `valid` likewise; the element is
/// not asked for.
fn reach(host: &mut dyn SplHost, it: &mut dyn ObjectIterator, advance: bool) -> RtResult<bool> {
    let mut value = Value::Null;
    match it.quick_fetch(advance, &mut value, None) {
        QuickStep::Item => return Ok(true),
        QuickStep::End => return Ok(false),
        QuickStep::No => {}
    }
    if advance {
        it.next(host)?;
    }
    it.valid(host)
}

/// [`ObjectIterator::fetch`] likewise.
fn step(
    host: &mut dyn SplHost,
    it: &mut dyn ObjectIterator,
    advance: bool,
    want_key: bool,
) -> RtResult<Option<(Option<Value>, Option<Value>)>> {
    let (mut value, mut key) = (Value::Null, Value::Null);
    let mut quick = |it: &mut dyn ObjectIterator, advance| match it.quick_fetch(
        advance,
        &mut value,
        want_key.then_some(&mut key),
    ) {
        QuickStep::Item => Some(Some((
            Some(std::mem::take(&mut value)),
            want_key.then(|| std::mem::take(&mut key)),
        ))),
        QuickStep::End => Some(None),
        QuickStep::No => None,
    };
    if let Some(done) = quick(it, advance) {
        return Ok(done);
    }
    if !advance || it.supports_fetch() {
        return it.fetch(host, advance, want_key);
    }
    it.next(host)?;
    match quick(it, false) {
        Some(done) => Ok(done),
        None => it.fetch(host, false, want_key),
    }
}

fn iterable_arg(a: &Args<'_>, i: usize, ty: &str, host: &mut dyn SplHost) -> RtResult<Value> {
    match a.raw(i).into_owned() {
        v @ Owned::Array(_) => Ok(Value::from(v)),
        Owned::Object(o) if host.instance_of(&o, "Traversable") => Ok(Value::Object(o)),
        _ => Err(a.type_error(i, ty)),
    }
}

/// `iterator_to_array(Traversable|array $iterator, bool $preserve_keys = true): array`.
/// `f` on the state of `obj` if it is an `ArrayObject`, with whether
/// user code overrides its `getIterator()`.
fn plain_array_object(
    host: &mut dyn SplHost,
    obj: &Obj,
    f: impl FnOnce(&SplObject, bool) -> Option<Value>,
) -> Option<Value> {
    let st = host.spl_state(obj)?;
    if st.base() != "ArrayObject" {
        return None;
    }
    let overridden = host.has_user_method(obj, "getIterator");
    f(&st, overridden)
}

/// `iterator_to_array()` of the `ArrayObject` of state `st` when it
/// iterates its own array as it is (`overridden`: a `getIterator()` of
/// user code; see [`crate::array::fresh_iteration_table`]):
/// `spl_iterator_to_array_apply` over the storage, each value shared (a
/// reference stays one), its key kept or the next index. `None` where
/// the iterator must run.
#[must_use]
pub fn array_object_to_array(st: &SplObject, overridden: bool, use_keys: bool) -> Option<Value> {
    let t = crate::array::fresh_iteration_table(st, overridden)?;
    let mut out = HashTable::with_capacity(t.len());
    for (k, v) in &t {
        if use_keys {
            out.insert(k.clone(), v.clone());
        } else {
            let _ = out.push(v.clone());
        }
    }
    Some(Value::Array(ZArray::from_table(out)))
}

/// `iterator_count()` likewise.
#[must_use]
pub fn array_object_count(st: &SplObject, overridden: bool) -> Option<Value> {
    let t = crate::array::fresh_iteration_table(st, overridden)?;
    Some(Value::Int(crate::util::to_long(t.len())))
}

pub fn iterator_to_array(host: &mut dyn SplHost, args: &[Value]) -> RtResult<Value> {
    let a = Args::new(
        "iterator_to_array",
        args,
        &["iterator", "preserve_keys"],
        1,
        Some(2),
    )?;
    let it = iterable_arg(&a, 0, "Traversable|array", host)?;
    let use_keys = a.opt_bool(host, 1, true)?;
    let obj = match it.into_owned() {
        Owned::Array(arr) => {
            return Ok(Value::Array(if use_keys {
                arr
            } else {
                ZArray::from_table(arr.to_list())
            }));
        }
        Owned::Object(o) => o,
        _ => unreachable!("checked by iterable_arg"),
    };
    if let Some(v) = plain_array_object(host, &obj, |st, o| array_object_to_array(st, o, use_keys))
    {
        return Ok(v);
    }
    let mut out = HashTable::new();
    let mut it = get_iterator(host, &obj, false)?;
    rewind(host, it.as_mut())?;
    let mut advance = false;
    while let Some((Some(data), key)) = step(host, it.as_mut(), advance, use_keys)? {
        match key {
            Some(k) => set_zval_key(host, &mut out, &k, data)?,
            None => {
                let _ = out.push(data);
            }
        }
        advance = true;
    }
    drop(it);
    Ok(Value::Array(ZArray::from_table(out)))
}

/// `iterator_count(Traversable|array $iterator): int`.
pub fn iterator_count(host: &mut dyn SplHost, args: &[Value]) -> RtResult<Value> {
    let a = Args::new("iterator_count", args, &["iterator"], 1, Some(1))?;
    let it = iterable_arg(&a, 0, "Traversable|array", host)?;
    let obj = match it.into_owned() {
        Owned::Array(arr) => return Ok(Value::Int(crate::util::to_long(arr.len()))),
        Owned::Object(o) => o,
        _ => unreachable!("checked by iterable_arg"),
    };
    if let Some(v) = plain_array_object(host, &obj, array_object_count) {
        return Ok(v);
    }
    let mut count: i64 = 0;
    apply(host, &obj, &mut |_, _| {
        if count == i64::MAX {
            return Ok(false);
        }
        count += 1;
        Ok(true)
    })?;
    Ok(Value::Int(count))
}

/// `iterator_apply(Traversable $iterator, callable $callback, ?array $args = null): int`.
pub fn iterator_apply(host: &mut dyn SplHost, args: &[Value]) -> RtResult<Value> {
    let a = Args::new(
        "iterator_apply",
        args,
        &["iterator", "callback", "args"],
        2,
        Some(3),
    )?;
    let obj = a.object_of(host, 0, "Traversable")?;
    let callback = a.callable(host, 1)?;
    let params = match a.raw(2).into_owned() {
        Owned::Undef | Owned::Null => ZArray::new(),
        Owned::Array(p) => p,
        _ => return Err(a.type_error(2, "?array")),
    };
    // String keys name parameters: `zend_call_function` looks at them at each
    // call (none is made for an empty iterator).
    let named = params
        .iter()
        .any(|(k, _)| matches!(k.kind(), KeyRef::Str(_)));
    let args: Vec<Value> = params.values().cloned().collect();
    let mut count: i64 = 0;
    apply(host, &obj, &mut |host, _| {
        count += 1;
        let r = if named {
            host.call_callable_named(&callback, &params)?
        } else {
            host.call_callable(&callback, &args)?
        };
        r.to_bool(host)
    })?;
    Ok(Value::Int(count))
}

/// The type name for "must be of type X, Y given" messages.
#[must_use]
pub fn given(v: &Value) -> String {
    value_name(v)
}
