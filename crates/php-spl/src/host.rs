// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! The services SPL needs from the VM: the [`SplHost`] trait and the
//! [`ObjectIterator`] protocol (`zend_object_iterator`).
//!
//! The VM implements [`SplHost`] once. SPL never holds a borrow of an
//! object's state while it calls back into the host, so user code invoked
//! from a callback (an overridden `compare()`, a `CallbackFilterIterator`
//! callback, `__toString`, ...) may freely use the same SPL object again.

use crate::object::SplObject;
use php_runtime::serialize::UnserializeOptions;
use php_runtime::Kind;
use php_runtime::{Obj, RtResult, RuntimeError, Value, ZArray, ZStr};
use php_stdarr::ArrayContext;
use std::any::Any;
use std::cell::RefCell;
use std::fmt;
use std::rc::Rc;

/// Class metadata for `class_implements()`, `class_parents()` and
/// `class_uses()`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClassInfo {
    /// The class name as declared.
    pub name: ZStr,
    /// Parent classes, nearest first.
    pub parents: Vec<ZStr>,
    /// All implemented interfaces in `ce->interfaces` order.
    pub interfaces: Vec<ZStr>,
    /// Traits used directly by the class (`ce->trait_names`).
    pub traits: Vec<ZStr>,
}

/// What the VM provides to SPL.
///
/// Diagnostics, casts, comparisons and property tables come from
/// [`php_runtime::RuntimeContext`]; `count()` on objects and enum checks
/// from [`ArrayContext`].
pub trait SplHost: ArrayContext {
    /// `php_var_serialize()` of each of `values` with one shared `var_hash`
    /// (`PHP_VAR_SERIALIZE_INIT` / `DESTROY` around the calls, as the legacy
    /// `Serializable::serialize()` methods do), one payload per value.
    /// `None` (the default) makes SPL use php-runtime's serializer.
    fn serialize_values(&mut self, values: &[Value]) -> Option<RtResult<Vec<Vec<u8>>>> {
        let _ = values;
        None
    }

    /// The SPL internal state of an object, created by
    /// [`crate::object::create_state`] when the object was instantiated
    /// (`None` for objects that are not instances of an SPL class).
    fn spl_state(&mut self, obj: &Obj) -> Option<Rc<SplObject>>;

    /// The options of the `var_hash` the legacy `Serializable` formats
    /// unserialize their parts with: the active `unserialize()` call's
    /// (`allowed_classes`, `max_depth` and the depth reached), with
    /// diagnostics naming the active method. The default uses php-runtime's
    /// defaults.
    fn unserialize_options(&mut self) -> UnserializeOptions {
        UnserializeOptions::default()
    }

    /// `php_var_unserialize()` of the one value at `offset` in `data` within
    /// the active `unserialize()` call's shared `var_hash` (so `r:`/`R:`
    /// back-references cross the boundaries of nested `C:` payloads):
    /// `Ok(Ok((value, end)))`, `Ok(Err(failure_offset))`, or `Err` for an
    /// exception. `None` (the default) makes SPL parse the value itself
    /// with a fresh table and [`SplHost::unserialize_options`].
    fn unserialize_nested(
        &mut self,
        data: &[u8],
        offset: usize,
    ) -> Option<RtResult<Result<(Value, usize), usize>>> {
        let _ = (data, offset);
        None
    }

    /// `zend_call_method`: calls `$obj->name(...$args)` with normal method
    /// dispatch. When the method resolves to an internal SPL method the VM
    /// routes the call back to [`crate::call_method`].
    fn call_method(&mut self, obj: &Obj, name: &str, args: &[Value]) -> RtResult<Value>;

    /// A notice raised while an exception is on its way: no error handler
    /// sees it, and where one would, it is lost.
    fn notice_while_throwing(&mut self, message: &str) {
        let _ = self.diagnostic(php_runtime::ErrorLevel::Notice, message);
    }

    /// [`SplHost::call_method`] for a fetch that writes (`BP_VAR_W`, `RW`,
    /// `UNSET`): the reference `function &offsetGet()` returns stays one, a
    /// place to write to.
    fn call_method_for_write(&mut self, obj: &Obj, name: &str, args: &[Value]) -> RtResult<Value> {
        self.call_method(obj, name, args)
    }

    /// [`SplHost::call_method`] with one undefined argument (`ZVAL_UNDEF`,
    /// what `spl_array_read_dimension_ex` passes `offsetGet()` for `$o[]`):
    /// a user method reports "Argument #1 (...) not passed".
    fn call_method_undef(&mut self, obj: &Obj, name: &str) -> RtResult<Value> {
        self.call_method(obj, name, &[Value::Null])
    }

    /// Whether the method `name` (any case) of the object's class is
    /// implemented in user code, i.e. a user subclass overrides the SPL
    /// implementation (the `fptr_* != NULL` checks of the C code).
    fn has_user_method(&mut self, obj: &Obj, name: &str) -> bool;

    /// The string of an object whose class's `__toString()` is a native
    /// method that only reads the object's state; `None` for any other
    /// (the caller casts the object).
    fn string_in_state(&mut self, _obj: &Obj) -> Option<ZStr> {
        None
    }

    /// Whether an observer sees calls (`ZEND_OBSERVER_ENABLED`): a method
    /// call skipped because nothing in it is observable must then be made.
    fn observer_enabled(&mut self) -> bool {
        false
    }

    /// Whether the object's class has a method `name` at all.
    fn has_method(&mut self, obj: &Obj, name: &str) -> bool;

    /// `instanceof`: whether `obj` is an instance of the class or interface
    /// `class` (case-insensitive).
    fn instance_of(&mut self, obj: &Obj, class: &str) -> bool;

    /// `object_init_ex`: creates an instance of `class` without calling its
    /// constructor (SPL state is initialised by
    /// [`crate::object::create_state`]).
    fn create_object(&mut self, class: &ZStr) -> RtResult<Obj>;

    /// `new $class(...$args)`.
    fn instantiate(&mut self, class: &ZStr, args: &[Value]) -> RtResult<Obj>;

    /// Whether `class` (`zend_lookup_class()`: autoloaded if need be) is a
    /// subclass of (or equal to) `parent`; `None` when it does not exist.
    fn class_is_a(&mut self, class: &ZStr, parent: &str) -> RtResult<Option<bool>>;

    /// `later` thrown while `earlier` is pending, which becomes its previous
    /// exception.
    fn throw_after(
        &mut self,
        earlier: php_runtime::RuntimeError,
        later: php_runtime::RuntimeError,
    ) -> php_runtime::RuntimeError {
        drop(later);
        earlier
    }

    /// Calls a PHP callable value.
    fn call_callable(&mut self, callable: &Value, args: &[Value]) -> RtResult<Value>;

    /// Calls a PHP callable value with an array of arguments, its string
    /// keys the names of parameters (`fci.named_params`).
    fn call_callable_named(&mut self, callable: &Value, params: &ZArray) -> RtResult<Value> {
        let args: Vec<Value> = params.values().cloned().collect();
        self.call_callable(callable, &args)
    }

    /// The parameter-less native method `name` of `obj`, no user code
    /// overriding it, called from native code: `f` is what it does, run
    /// while the method's frame is the current one. The default calls the
    /// method.
    fn in_method(
        &mut self,
        obj: &Obj,
        name: &str,
        f: &mut dyn FnMut(&mut dyn SplHost) -> RtResult<Value>,
    ) -> RtResult<Value> {
        let _ = f;
        self.call_method(obj, name, &[])
    }

    /// What runs until [`SplHost::leave_function`] is the global function
    /// `name` called with `args` (`call_user_function`): backtraces show it.
    fn enter_function(&mut self, name: &str, args: Vec<Value>) {
        let _ = (name, args);
    }

    /// The function entered last returns `result`; an error becomes the
    /// exception it throws, made while it is still running.
    fn leave_function(&mut self, result: RtResult<()>) -> RtResult<()> {
        result
    }

    /// `zend_is_callable_ex`: `Err(reason)` when not callable, where reason
    /// completes "must be a valid callback, ..." (e.g. `function "x" not
    /// found or invalid function name`).
    fn check_callable(&mut self, callable: &Value) -> Result<(), String>;

    /// Iterators for traversable objects whose iteration the VM implements
    /// itself (generators, internal classes of other extensions). Return
    /// `None` for user classes and SPL classes: [`crate::iter::get_iterator`]
    /// handles `Iterator`, `IteratorAggregate` and SPL objects.
    fn foreign_iterator(&mut self, obj: &Obj) -> Option<RtResult<Box<dyn ObjectIterator>>> {
        let _ = obj;
        None
    }

    /// `zend_iterator_init`: every `zend_object_iterator` is itself an
    /// object and takes a handle from the object store
    /// (`zend_objects_store_put`) when `get_iterator` creates it, so the
    /// objects created while it lives get higher handle numbers. Returns a
    /// token that holds such a handle until it is dropped (the handle then
    /// goes back on the free list, `zend_objects_store_del`). The default
    /// (`None`) reserves nothing.
    fn reserve_iterator_handle(&mut self) -> Option<Box<dyn Any>> {
        None
    }

    /// Whether a non-SPL object has custom `get_properties` /
    /// `get_properties_for` handlers (e.g. `DateTime`, `Closure`), which
    /// makes it unusable as `ArrayObject` storage ("Overloaded object of
    /// type %s is not compatible with %s").
    fn is_overloaded_object(&mut self, obj: &Obj) -> bool {
        let _ = obj;
        false
    }

    /// `zend_std_get_properties`: the object's property table with mangled
    /// keys (declared and dynamic properties).
    fn std_properties(&mut self, obj: &Obj) -> ZArray;

    /// `zend_hash_num_elements(zend_std_get_properties(obj))`: the number
    /// of entries [`std_properties`](Self::std_properties) returns, without
    /// building the table. The default builds it.
    fn std_property_count(&mut self, obj: &Obj) -> usize {
        self.std_properties(obj).len()
    }

    /// How many handles of `a` the running method's own frame holds, beside
    /// the ones in the arguments the method is given (php-src has only the
    /// frame's).
    fn frame_handles(&self, a: &ZArray) -> usize {
        let _ = a;
        0
    }

    /// `zend_std_has_property(obj, name, ZEND_PROPERTY_EXISTS)`: whether a
    /// property `name` exists and is accessible from the calling scope.
    /// The default checks for a public (unmangled) key.
    fn std_has_property(&mut self, obj: &Obj, name: &ZStr) -> bool {
        self.std_properties(obj).get_str(name.as_bytes()).is_some()
    }

    /// Replaces the object's property table (used when an `ArrayObject`
    /// wraps an object and writes to it). Keys are mangled names.
    fn set_std_properties(&mut self, obj: &Obj, props: ZArray) -> RtResult<()>;

    /// `zend_lazy_object_init` before SPL reads an object's property
    /// table directly (`spl_array_get_hash_table`): initializes a lazy
    /// object and returns the object holding the properties (the real
    /// instance of a proxy). The default returns the object itself.
    fn init_lazy_object(&mut self, obj: &Obj) -> RtResult<Obj> {
        Ok(obj.clone())
    }

    /// `object_properties_load`: loads the extra members of an
    /// `__unserialize()` payload (mangled keys) into the object, with
    /// typed-property checks and the dynamic-property deprecation. The
    /// default writes each member with `property_write`.
    fn properties_load(&mut self, obj: &Obj, props: &ZArray) -> RtResult<()> {
        for (k, v) in props {
            self.property_write(obj, &k.to_zstr(), v.clone())?;
        }
        Ok(())
    }

    /// Class metadata of a class name (`None` when it does not exist after
    /// optional autoloading).
    fn class_info(&mut self, name: &ZStr, autoload: bool) -> Option<ClassInfo>;

    /// Class metadata of an object's class.
    fn object_class_info(&mut self, obj: &Obj) -> ClassInfo;

    /// Wraps a native iterator in an `InternalIterator` object
    /// (`zend_create_internal_iterator_zval`), as returned by
    /// `SplFixedArray::getIterator()`.
    fn new_internal_iterator(&mut self, it: Box<dyn ObjectIterator>) -> RtResult<Value>;

    /// `spl_autoload()`'s file loading: opens `file` using the include
    /// path and, unless it was already included, compiles and executes it.
    /// Returns whether the file was executed.
    fn autoload_include(&mut self, file: &ZStr) -> RtResult<bool>;

    /// The request's PCRE state (`RegexIterator`): pattern cache, INI
    /// limits and `preg_last_error()`.
    fn pcre(&mut self) -> &mut php_pcre::Pcre;

    /// Stores what `preg_last_error()` returns (`PCRE_G(error_code)`).
    fn set_preg_error(&mut self, e: php_pcre::PregError) {
        self.pcre().set_last_error(e);
    }

    /// Runs the destructors of objects released since the last call (the
    /// VM defers `__destruct` to a safe point; SPL code that releases
    /// elements one by one — `SplFixedArray::setSize()` — runs them at the
    /// point PHP would). The default does nothing.
    fn run_pending_destructors(&mut self) -> RtResult<()> {
        Ok(())
    }

    /// Performs `op` on a host-owned native iterator wrapped in a
    /// [`HostIterator`] (as returned by [`SplHost::foreign_iterator`]), so
    /// that it runs as the engine's iterator functions — not as PHP-level
    /// method calls. The default fails: hosts that hand out
    /// `HostIterator`s implement it.
    fn drive_native(&mut self, it: &mut dyn Any, op: NativeOp) -> RtResult<Value> {
        let _ = (it, op);
        Err(RuntimeError::Error(
            "the host does not drive native iterators".to_string(),
        ))
    }

    /// A whole step of such an iterator, as [`ObjectIterator::fetch`]
    /// takes it. The default drives it operation by operation.
    fn fetch_native(
        &mut self,
        it: &mut dyn Any,
        advance: bool,
        want_key: bool,
    ) -> RtResult<Option<(Value, Option<Value>)>> {
        if advance {
            self.drive_native(it, NativeOp::Next)?;
        }
        if !matches!(
            self.drive_native(it, NativeOp::Valid)?.kind(),
            Kind::Bool(true)
        ) {
            return Ok(None);
        }
        let v = self.drive_native(it, NativeOp::Current)?;
        let k = if want_key {
            Some(self.drive_native(it, NativeOp::Key)?)
        } else {
            None
        };
        Ok(Some((v, k)))
    }

    /// Writes to the output (`fpassthru`).
    fn write_output(&mut self, bytes: &[u8]) -> RtResult<()>;

    /// A fallible allocation of `bytes` (`safe_femalloc(..., /* fallible */
    /// true)`): `false` when it would cross `memory_limit`, in which case
    /// the host has recorded the violation and the caller returns without
    /// allocating (`RETURN_OOM()`; the fatal follows the call). The default
    /// always succeeds.
    fn spl_try_reserve(&mut self, bytes: usize) -> bool {
        let _ = bytes;
        true
    }
}

/// The `zend_object_iterator` protocol used by `foreach`, `IteratorIterator`
/// and the `iterator_*()` functions.
pub trait ObjectIterator {
    /// `rewind`.
    fn rewind(&mut self, host: &mut dyn SplHost) -> RtResult<()>;
    /// `valid`.
    fn valid(&mut self, host: &mut dyn SplHost) -> RtResult<bool>;
    /// `get_gc`: what the iterator holds, once for each handle. The default
    /// is C's `NULL`: a cycle through the iterator is not collected.
    fn gc_report(&self, _report: &mut dyn FnMut(Held<'_>)) {}
    /// `get_current_data`; `None` models a `NULL` result, which ends
    /// `foreach` and `iterator_to_array()` silently.
    fn current(&mut self, host: &mut dyn SplHost) -> RtResult<Option<Value>>;
    /// `get_current_key`; `None` when the iterator has no key function
    /// (`foreach` then uses a running index).
    fn key(&mut self, host: &mut dyn SplHost) -> RtResult<Option<Value>>;
    /// `move_forward`.
    fn next(&mut self, host: &mut dyn SplHost) -> RtResult<()>;

    /// What is thrown when `next()` threw `e` under an iterator that
    /// fetches the element all the same (`spl_dual_it_next`,
    /// `spl_dual_it_fetch`): a heap, corrupted now, throws once more.
    fn after_throw(&mut self, _host: &mut dyn SplHost, e: RuntimeError) -> RuntimeError {
        e
    }

    /// Whether [`ObjectIterator::fetch`] does a whole `foreach` step in
    /// one pass without running user code between its parts (so a caller
    /// need not check for a pending exception after each part).
    fn supports_fetch(&self) -> bool {
        false
    }

    /// One `foreach` step: advances first when `advance`, then returns
    /// `None` at the end, else the current value (as
    /// [`ObjectIterator::current`]) and, when `want_key`, the key (as
    /// [`ObjectIterator::key`]; `None` also when not wanted).
    fn fetch(
        &mut self,
        host: &mut dyn SplHost,
        advance: bool,
        want_key: bool,
    ) -> RtResult<Option<(Option<Value>, Option<Value>)>> {
        if advance {
            self.next(host)?;
        }
        if !self.valid(host)? {
            return Ok(None);
        }
        let v = self.current(host)?;
        let k = if want_key { self.key(host)? } else { None };
        Ok(Some((v, k)))
    }

    /// [`ObjectIterator::rewind`] done on the iterator's state alone:
    /// whether it was (else nothing has moved, and `rewind` is called).
    fn quick_rewind(&mut self) -> bool {
        false
    }

    /// [`ObjectIterator::fetch`] for a step that needs no host: nothing in
    /// it runs PHP code, reports a diagnostic or fails. The element's value
    /// goes to `value` and its key to `key` (when one is asked for; an
    /// iterator that takes such steps has keys of its own).
    fn quick_fetch(
        &mut self,
        _advance: bool,
        _value: &mut Value,
        _key: Option<&mut Value>,
    ) -> QuickStep {
        QuickStep::No
    }

    /// `next()` and `valid()` when they need no host, for an iterator
    /// whose element takes one ([`ObjectIterator::quick_fetch`] declines
    /// it). After [`QuickStep::No`] nothing has moved.
    fn quick_next(&mut self) -> QuickStep {
        QuickStep::No
    }

    /// [`ObjectIterator::quick_rewind`] of an iterator under `depth`
    /// others whose own step this one is part of.
    fn quick_rewind_at(&mut self, _depth: u32) -> bool {
        self.quick_rewind()
    }

    /// [`ObjectIterator::quick_fetch`] likewise.
    fn quick_fetch_at(
        &mut self,
        _depth: u32,
        advance: bool,
        value: &mut Value,
        key: Option<&mut Value>,
    ) -> QuickStep {
        self.quick_fetch(advance, value, key)
    }

    /// For `zend_user_iterator`s: a handle sharing this iterator's state
    /// (the object and the cached current value), used to call the
    /// methods without holding a borrow of the iterator.
    fn method_iter(&self) -> Option<MethodIterator> {
        None
    }
}

/// What [`ObjectIterator::quick_fetch`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuickStep {
    /// Nothing: this step is not one for the state alone, nothing has
    /// moved, and the caller takes it with a host.
    No,
    /// The step, to the end of the iteration.
    End,
    /// The step, the element's value (and key) written.
    Item,
}

/// One step of the `zend_object_iterator` protocol, for
/// [`SplHost::drive_native`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeOp {
    /// `rewind`.
    Rewind,
    /// `valid` (returns a bool).
    Valid,
    /// `get_current_data`.
    Current,
    /// `get_current_key`.
    Key,
    /// `move_forward`.
    Next,
}

/// What an iterator holds ([`ObjectIterator::gc_report`]).
#[derive(Debug)]
pub enum Held<'a> {
    /// A handle of an object.
    Object(&'a Obj),
    /// A value of its own.
    Value(&'a Value),
    /// The host's iterator ([`HostIterator`]).
    Host(&'a dyn Any),
}

/// An iterator owned by the host (e.g. the VM's `get_iterator` result for
/// a generator or a native class), driven through
/// [`SplHost::drive_native`].
pub struct HostIterator {
    inner: Box<dyn Any>,
}

impl fmt::Debug for HostIterator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("HostIterator")
    }
}

impl HostIterator {
    /// Wraps a host iterator.
    #[must_use]
    pub fn new(inner: Box<dyn Any>) -> Self {
        HostIterator { inner }
    }
}

impl ObjectIterator for HostIterator {
    fn gc_report(&self, report: &mut dyn FnMut(Held<'_>)) {
        report(Held::Host(self.inner.as_ref()));
    }
    fn rewind(&mut self, host: &mut dyn SplHost) -> RtResult<()> {
        host.drive_native(self.inner.as_mut(), NativeOp::Rewind)
            .map(|_| ())
    }
    fn valid(&mut self, host: &mut dyn SplHost) -> RtResult<bool> {
        let v = host.drive_native(self.inner.as_mut(), NativeOp::Valid)?;
        Ok(matches!(v.kind(), Kind::Bool(true)))
    }
    fn current(&mut self, host: &mut dyn SplHost) -> RtResult<Option<Value>> {
        host.drive_native(self.inner.as_mut(), NativeOp::Current)
            .map(Some)
    }
    fn key(&mut self, host: &mut dyn SplHost) -> RtResult<Option<Value>> {
        host.drive_native(self.inner.as_mut(), NativeOp::Key)
            .map(Some)
    }
    fn next(&mut self, host: &mut dyn SplHost) -> RtResult<()> {
        host.drive_native(self.inner.as_mut(), NativeOp::Next)
            .map(|_| ())
    }
    fn supports_fetch(&self) -> bool {
        true
    }
    fn fetch(
        &mut self,
        host: &mut dyn SplHost,
        advance: bool,
        want_key: bool,
    ) -> RtResult<Option<(Option<Value>, Option<Value>)>> {
        let step = host.fetch_native(self.inner.as_mut(), advance, want_key)?;
        Ok(step.map(|(v, k)| (Some(v), k)))
    }
}

/// `zend_user_iterator`: iterates an `Iterator` object by calling its
/// `rewind`/`valid`/`current`/`key`/`next` methods. Like
/// `zend_user_it_get_current_data`, the value returned by `current()` is
/// cached until the next `next()`/`rewind()`; clones share the cache.
#[derive(Debug, Clone)]
pub struct MethodIterator {
    /// The iterator object.
    pub obj: Obj,
    value: Rc<RefCell<Option<Value>>>,
    /// The object's state when it is a wrapping iterator whose five methods
    /// are SPL's own: the steps that need no host are taken on it, without
    /// the calls ([`crate::iterators::quick_step`]).
    own: Option<Rc<SplObject>>,
}

impl MethodIterator {
    /// Wraps an `Iterator` object.
    #[must_use]
    pub fn new(obj: Obj) -> Self {
        MethodIterator {
            obj,
            value: Rc::new(RefCell::new(None)),
            own: None,
        }
    }

    /// Wraps an `IteratorIterator` (or a subclass) of state `st` whose
    /// `rewind`, `valid`, `current`, `key` and `next` are all SPL's own and
    /// that no observer watches.
    #[must_use]
    pub fn of_state(obj: Obj, st: Rc<SplObject>) -> Self {
        MethodIterator {
            own: Some(st),
            ..MethodIterator::new(obj)
        }
    }

    /// Drops the cached value for a step on the state alone: `false`, and
    /// it stays, when that would free it (its destructor runs in `next()`).
    fn quick_invalidate(&self) -> bool {
        match self.value.try_borrow_mut() {
            Ok(mut cached) => {
                let free = cached.as_ref().is_none_or(|v| !is_last_handle(v));
                if free {
                    *cached = None;
                }
                free
            }
            Err(_) => false,
        }
    }

    /// `zend_user_it_invalidate_current`: drops the cached value.
    pub fn invalidate_current(&self) {
        let old = self.value.borrow_mut().take();
        drop(old);
    }
}

impl ObjectIterator for MethodIterator {
    /// `zend_user_it_get_gc`.
    fn gc_report(&self, report: &mut dyn FnMut(Held<'_>)) {
        report(Held::Object(&self.obj));
        // (Clones share the value.)
        if Rc::strong_count(&self.value) == 1 {
            if let Ok(value) = self.value.try_borrow() {
                if let Some(value) = &*value {
                    report(Held::Value(value));
                }
            }
        }
    }
    fn method_iter(&self) -> Option<MethodIterator> {
        Some(self.clone())
    }
    fn quick_rewind(&mut self) -> bool {
        self.quick_rewind_at(0)
    }
    fn quick_fetch(
        &mut self,
        advance: bool,
        value: &mut Value,
        key: Option<&mut Value>,
    ) -> QuickStep {
        self.quick_fetch_at(0, advance, value, key)
    }
    fn quick_rewind_at(&mut self, depth: u32) -> bool {
        let Some(st) = &self.own else {
            return false;
        };
        self.quick_invalidate() && crate::iterators::quick_rewind(st, depth)
    }
    fn quick_fetch_at(
        &mut self,
        depth: u32,
        advance: bool,
        value: &mut Value,
        key: Option<&mut Value>,
    ) -> QuickStep {
        let Some(st) = &self.own else {
            return QuickStep::No;
        };
        // (Without a move, a value `current()` gave before is the one the
        // iterator still has.)
        let fresh = if advance {
            self.quick_invalidate()
        } else {
            self.value.try_borrow().is_ok_and(|v| v.is_none())
        };
        if !fresh {
            return QuickStep::No;
        }
        crate::iterators::quick_step(st, depth, advance, value, key)
    }
    fn rewind(&mut self, host: &mut dyn SplHost) -> RtResult<()> {
        self.invalidate_current();
        host.call_method(&self.obj, "rewind", &[]).map(|_| ())
    }
    fn valid(&mut self, host: &mut dyn SplHost) -> RtResult<bool> {
        let v = host.call_method(&self.obj, "valid", &[])?;
        v.to_bool(host)
    }
    fn current(&mut self, host: &mut dyn SplHost) -> RtResult<Option<Value>> {
        let cached = self.value.borrow().clone();
        if let Some(v) = cached {
            return Ok(Some(v));
        }
        let v = host.call_method(&self.obj, "current", &[])?;
        *self.value.borrow_mut() = Some(v.clone());
        Ok(Some(v))
    }
    fn key(&mut self, host: &mut dyn SplHost) -> RtResult<Option<Value>> {
        host.call_method(&self.obj, "key", &[]).map(Some)
    }
    fn next(&mut self, host: &mut dyn SplHost) -> RtResult<()> {
        self.invalidate_current();
        let Some(st) = &self.own else {
            return host.call_method(&self.obj, "next", &[]).map(|_| ());
        };
        let obj = &self.obj;
        host.in_method(obj, "next", &mut |host| {
            crate::iterators::own_next(host, obj, st).map(|()| Value::Null)
        })
        .map(|_| ())
    }
}

/// Whether a step on the state alone is worth trying: after some that
/// needed a host, one after the other (a generator, a filter with an
/// `accept()` in PHP), the next ones go to the methods at once.
#[derive(Clone, Copy, Debug, Default)]
pub struct QuickHint {
    misses: u8,
    rest: u8,
}

impl QuickHint {
    /// How many steps in a row have to need a host.
    const MISSES: u8 = 4;

    /// Whether to try the step.
    #[inline]
    pub fn try_it(&mut self) -> bool {
        if self.rest == 0 {
            return true;
        }
        self.rest -= 1;
        false
    }

    /// A step that was tried needed no host.
    #[inline]
    pub fn hit(&mut self) {
        self.misses = 0;
    }

    /// One that was tried did need it.
    pub fn missed(&mut self) {
        if self.misses < Self::MISSES {
            self.misses += 1;
        } else {
            self.rest = u8::MAX;
        }
    }
}

/// Whether dropping `v` may free something that runs code of its own (a
/// destructor, a stream's close): the last handle of an object, an array or
/// a reference, or a resource.
pub(crate) fn is_last_handle(v: &Value) -> bool {
    match v.kind() {
        Kind::Object(o) => o.refcount() == 1,
        Kind::Array(a) => a.refcount() == 1,
        Kind::Reference(_) | Kind::Resource(_) => true,
        _ => false,
    }
}

/// Error used when an object unexpectedly lacks SPL state (cannot happen
/// for objects created through [`crate::object::create_state`]).
#[must_use]
pub fn missing_state(obj: &Obj) -> RuntimeError {
    RuntimeError::Error(format!(
        "Object of class {} is not properly initialized",
        obj.class_name()
    ))
}
