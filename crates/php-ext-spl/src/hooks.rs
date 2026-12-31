// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! The SPL object handlers ([`php_spl::handlers`]) as VM [`ClassHooks`].

use crate::host::{is_user_method, spl_state_of};
use crate::iter::{with_host, SplNativeIter};
use php_runtime::numeric::handle_numeric_str;
use php_runtime::{ArrayKey, HashTable, Obj, PropertyPurpose, Value, ZArray, ZStr};
use php_runtime::{KeyRef, Kind};
use php_spl::handlers as h;
use php_spl::DimKind;
use php_vm::class::Class;
use php_vm::ext::{ClassHooks, DimensionCtx, NativeIterator, PropCtx, VmResult};
use php_vm::Vm;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

/// The hooks installed on every SPL class (inherited by subclasses).
#[must_use]
pub fn class_hooks() -> ClassHooks {
    ClassHooks {
        create: Some(create),
        clone: Some(clone),
        properties_for: Some(properties_for),
        compare: Some(compare),
        count: Some(count),
        read_dimension: Some(read_dimension),
        read_dimension_is: true,
        write_dimension: Some(write_dimension),
        has_dimension: Some(has_dimension),
        quick_write_dimension: Some(quick_write_dimension),
        quick_has_dimension: Some(quick_has_dimension),
        quick_read_dimension: Some(quick_read_dimension),
        unset_dimension: Some(unset_dimension),
        get_iterator: Some(get_iterator),
        unserialize: Some(unserialize),
        ..ClassHooks::default()
    }
}

/// Adds the property handlers to `hooks`, for the classes whose php-src
/// handlers have some (`spl_handler_ArrayObject`: `ARRAY_AS_PROPS`). The
/// properties of any other are the standard ones, which an op caches.
pub fn add_property_handlers(hooks: &mut ClassHooks) {
    hooks.read_property = Some(read_property);
    hooks.write_property = Some(write_property);
    hooks.has_property = Some(has_property);
    hooks.unset_property = Some(unset_property);
    hooks.get_property_ptr_ptr = Some(bind_property);
    hooks.standard_props = Some(standard_props);
}

/// `ClassHooks::standard_props`: without `ARRAY_AS_PROPS` the handlers
/// below hand every name on.
fn standard_props(o: &Obj) -> bool {
    spl_state_of(o).is_none_or(|st| !st.has_array_as_props())
}

/// Adds the `get_method` check to `hooks`, for the classes whose php-src
/// handlers override `get_method` with one ([`get_method`]):
/// `SplFileObject`, `SplTempFileObject`, `GlobIterator` and
/// `RecursiveIteratorIterator`. Installed on every
/// SPL class, it made the VM look each method up anew on every call of
/// any SPL object (`ArrayIterator::current()` too), as a class with a
/// `get_method` handler cannot use the call site's method cache.
pub fn add_method_check(hooks: &mut ClassHooks) {
    hooks.get_method = Some(get_method);
}

/// The hooks of the classes whose objects own a directory or file stream
/// (`DirectoryIterator`, `SplFileObject` and their subclasses): the SPL
/// handlers plus `dtor_obj`, which closes the stream.
#[must_use]
pub fn filesystem_class_hooks() -> ClassHooks {
    ClassHooks {
        destruct: Some(filesystem_destroy),
        ..class_hooks()
    }
}

/// `spl_filesystem_object_destroy_object`.
fn filesystem_destroy(vm: &mut Vm, o: &Obj) -> VmResult<()> {
    match spl_state_of(o) {
        Some(st) => crate::files::destroy(vm, &st),
        None => Ok(()),
    }
}

thread_local! {
    /// The stateful SPL base of each class seen by [`create`], keyed by
    /// the class address. A class lives for its request only, so the map
    /// is emptied at every request startup ([`reset_bases`]): the next
    /// request of a long-running worker may reuse the address for another
    /// class. It has room for the classes of a typical request from the
    /// start, so the first `new` of an SPL class does not allocate while
    /// the script runs (no `memory_get_usage()` delta: php-src keeps the
    /// handler in each class's `create_object`).
    static BASES: RefCell<HashMap<usize, Option<&'static str>>> =
        RefCell::new(HashMap::with_capacity(64));
    /// The class of [`BASES`] asked for last, with its answer (a directory
    /// walk makes one `SplFileInfo` after another).
    static LAST_BASE: Cell<(usize, Option<&'static str>)> = const { Cell::new((0, None)) };
}

/// Empties the class cache of [`create`] for a new request (`PHP_RINIT`).
pub(crate) fn reset_bases() {
    BASES.with(|m| m.borrow_mut().clear());
    LAST_BASE.with(|c| c.set((0, None)));
}

/// The nearest stateful SPL ancestor of `cls` (or `cls` itself).
fn stateful_base(cls: &Rc<Class>) -> Option<&'static str> {
    let key = Rc::as_ptr(cls) as usize;
    let last = LAST_BASE.with(Cell::get);
    if last.0 == key {
        return last.1;
    }
    if let Some(b) = BASES.with(|m| m.borrow().get(&key).copied()) {
        LAST_BASE.with(|c| c.set((key, b)));
        return b;
    }
    let base = std::iter::successors(Some(cls.clone()), |c| c.parent.clone())
        .find_map(|c| php_spl::object::canonical_class(&c.name.to_string_lossy()));
    BASES.with(|m| m.borrow_mut().insert(key, base));
    base
}

/// `get_gc` of the stateful SPL classes (`spl_array_get_gc`,
/// `spl_object_storage_get_gc`, `spl_fixedarray_get_gc`, ...): reports the
/// values the state owns to the cycle collector. An iterator that shares the
/// state holds the object too, and says so when C's does
/// ([`iterator_gc`]).
fn gc_traverse(st: &Rc<php_spl::SplObject>, v: &mut php_vm::gc::GcVisitor<'_>) {
    let shared = Rc::strong_count(st) != 1;
    let r = st.with(|s| match s {
        php_spl::SplState::Array(a) => v.value(&a.array),
        php_spl::SplState::DualIt(d) => dual_it_gc(d, v),
        // `spl_RecursiveIteratorIterator_get_gc`: every level's object and
        // iterator.
        php_spl::SplState::RecursiveIt(r) => {
            for level in r.iterators.iter().flatten() {
                v.obj(&level.obj);
                iterator_gc(&level.it, v);
            }
        }
        php_spl::SplState::Storage(s) => {
            // `spl_object_storage_get_gc` reports each element's object and
            // information directly: the `[object, info]` pair arrays of this
            // representation are not garbage PHP counts (bug #53071). A
            // pair shared with user code stays a node of its own.
            for e in s.storage.values() {
                match e.kind() {
                    Kind::Array(pair) if pair.refcount() == 1 => v.table(pair),
                    _ => v.value(e),
                }
            }
        }
        // The iterators of the lists and heaps report nothing in C, so what
        // one of them is over stays.
        _ if shared => {}
        php_spl::SplState::FixedArray(f) => v.values(&f.elements),
        // `spl_dllist_object_get_gc`: every element.
        php_spl::SplState::DlList(d) => d.list.for_each_value(|x| v.value(x)),
        // `spl_heap_object_get_gc` / `spl_pqueue_object_get_gc`: the live
        // elements, with their priorities.
        php_spl::SplState::Heap(h) => {
            for e in h.elems.iter().take(h.count) {
                v.value(&e.data);
                v.value(&e.priority);
            }
        }
        _ => {}
    });
    if r.is_err() {
        v.opaque();
    }
}

/// `spl_dual_it_get_gc`: the inner object and its iterator, the current
/// key/value and the variant's own values (the `CallbackFilterIterator`
/// callback, the caching iterator's cache, the append iterator's
/// `ArrayIterator`), so that cycles through a callback's bound `$this` are
/// collectable (GH-7958).
fn dual_it_gc(d: &php_spl::iterators::DualIt, v: &mut php_vm::gc::GcVisitor<'_>) {
    use php_spl::iterators::DualKind;
    if let Some(o) = &d.inner {
        v.obj(o);
    }
    if let Some(it) = &d.inner_it {
        iterator_gc(it, v);
    }
    for x in [&d.data, &d.key].into_iter().flatten() {
        v.value(x);
    }
    match &d.kind {
        DualKind::Caching {
            children, cache, ..
        } => {
            if let Some(c) = children {
                v.value(c);
            }
            v.array(cache);
        }
        DualKind::Append { array_it, it } => {
            v.obj(array_it);
            iterator_gc(it, v);
        }
        DualKind::CallbackFilter { callback } => v.value(callback),
        _ => {}
    }
}

/// What an iterator holds, as its `get_gc` tells in C, when this state has
/// the only handle of the iterator.
fn iterator_gc(it: &php_spl::iterators::ItRef, v: &mut php_vm::gc::GcVisitor<'_>) {
    if Rc::strong_count(it) != 1 {
        return;
    }
    let Ok(it) = it.try_borrow() else {
        return;
    };
    it.gc_report(&mut |held| match held {
        php_spl::Held::Object(o) => v.obj(o),
        php_spl::Held::Value(x) => v.value(x),
        php_spl::Held::Host(it) => {
            let it = it.downcast_ref::<Box<dyn NativeIterator>>();
            if let Some(o) = it.and_then(|it| it.gc_object()) {
                v.obj(o);
            }
        }
    });
}

/// Registers [`gc_traverse`] for the SPL state type.
pub fn register_gc() {
    php_vm::gc::register_traverse_with::<Rc<php_spl::SplObject>>(gc_traverse);
}

/// `create_object`: attaches the state of the nearest stateful SPL
/// ancestor.
#[allow(clippy::unnecessary_wraps)] // signature fixed by `ClassHooks::create`
fn create(_vm: &mut Vm, o: &Obj) -> VmResult<()> {
    if let Some(base) = stateful_base(php_vm::object::class_of(o)) {
        let st = php_spl::object::create_canonical_state(base);
        // (An `SplFileInfo` that is nothing more never holds a stream.)
        if base != "SplFileInfo" {
            crate::files::track(&st);
        }
        php_vm::object::set_internal(o, st);
    }
    Ok(())
}

fn clone(vm: &mut Vm, old: &Obj, new: &Obj) -> VmResult<()> {
    let st = with_host(vm, |host| h::clone_state(host, old, new))?;
    if let Some(st) = st {
        crate::files::track(&st);
        php_vm::object::set_internal(new, st);
    }
    Ok(())
}

fn properties_for(vm: &mut Vm, o: &Obj, purpose: PropertyPurpose) -> VmResult<Option<ZArray>> {
    // php-src: only DatePeriod answers ZEND_PROP_PURPOSE_GET_OBJECT_VARS;
    // everything else falls back to `get_properties`.
    if purpose == PropertyPurpose::GetObjectVars {
        return Ok(None);
    }
    if spl_state_of(o).is_none() {
        return Ok(None);
    }
    if purpose == PropertyPurpose::Debug && php_vm::object::class_of(o).magic.debug_info.is_some() {
        // The VM calls `__debugInfo()` (native or a user override).
        return Ok(None);
    }
    let table = with_host(vm, |host| {
        if purpose == PropertyPurpose::Debug {
            if let Some(t) = h::debug_info(host, o)? {
                return Ok(Some(t));
            }
        }
        h::properties_for(host, o, purpose)
    })?;
    // `(array)` builds a symbol table: integer-like property names become
    // integer keys (and replace elements with the same index).
    Ok(match (purpose, table) {
        (PropertyPurpose::ArrayCast, Some(t)) => Some(canonical_keys(&t)),
        (_, t) => t,
    })
}

/// Rebuilds a table with integer-like string keys turned into integers.
fn canonical_keys(t: &ZArray) -> ZArray {
    if !t
        .keys()
        .any(|k| matches!(k.kind(), KeyRef::Str(s) if handle_numeric_str(s.as_bytes()).is_some()))
    {
        return t.clone();
    }
    let mut out = HashTable::new();
    for (k, v) in t {
        let key = match k.kind() {
            KeyRef::Str(s) => {
                handle_numeric_str(s.as_bytes()).map_or_else(|| k.clone(), ArrayKey::Int)
            }
            KeyRef::Int(_) => k.clone(),
        };
        out.insert(key, v.clone());
    }
    ZArray::from_table(out)
}

fn compare(vm: &mut Vm, a: &Value, b: &Value) -> VmResult<Option<i32>> {
    let (Ok(x), Ok(y)) = (a.deref().try_into_obj(), b.deref().try_into_obj()) else {
        return Ok(None);
    };
    if spl_state_of(&x).is_none() && spl_state_of(&y).is_none() {
        return Ok(None);
    }
    with_host(vm, |host| h::compare(host, &x, &y))
}

fn count(vm: &mut Vm, o: &Obj) -> VmResult<Option<i64>> {
    // A list's number of elements, unless a user class declares `count()`.
    if let Some(n) = php_vm::object::internal::<Rc<php_spl::SplObject>, _>(o, |st| st.list_len())
        .flatten()
        .filter(|_| !is_user_method(php_vm::object::class_of(o), "count"))
    {
        return Ok(Some(n));
    }
    if spl_state_of(o).is_none() {
        return Ok(None);
    }
    with_host(vm, |host| h::count_elements(host, o))
}

fn read_property(vm: &mut Vm, o: &Obj, name: &ZStr) -> VmResult<Option<Value>> {
    if spl_state_of(o).is_none() {
        return Ok(None);
    }
    let kind = match vm.property_context() {
        PropCtx::Read | PropCtx::Exists => DimKind::Read,
        PropCtx::Isset => DimKind::Is,
        PropCtx::Write | PropCtx::Ref => DimKind::Write,
        // An overridden `offsetGet()` gives a value, `write_property` takes
        // the result.
        PropCtx::Compound if is_user_method(php_vm::object::class_of(o), "offsetGet") => {
            DimKind::Read
        }
        PropCtx::ReadWrite | PropCtx::Compound => DimKind::ReadWrite,
        PropCtx::Unset => DimKind::Unset,
    };
    let ctx = vm.property_context();
    let r = with_host(vm, |host| h::read_property(host, o, name, kind));
    match r {
        // The handler threw at the missing element's warning: it was made all
        // the same, and the operation goes on in it.
        Err(t) if ctx == PropCtx::Compound && kind == DimKind::ReadWrite => {
            let place = with_host(vm, |host| h::read_property(host, o, name, DimKind::Write));
            match place {
                Ok(Some(v)) => vm.hold_exception_of_place(t).map(|()| Some(v)),
                _ => Err(t),
            }
        }
        r => r,
    }
}

/// `ClassHooks::get_property_ptr_ptr` (`$ao->name = &$v`).
fn bind_property(vm: &mut Vm, o: &Obj, name: &ZStr, r: &Value) -> VmResult<bool> {
    let Kind::Reference(r) = r.kind() else {
        return Ok(false);
    };
    if spl_state_of(o).is_none() {
        return Ok(false);
    }
    with_host(vm, |host| h::bind_property(host, o, name, r))
}

fn write_property(vm: &mut Vm, o: &Obj, name: &ZStr, v: &Value) -> VmResult<bool> {
    if spl_state_of(o).is_none() {
        return Ok(false);
    }
    with_host(vm, |host| h::write_property(host, o, name, v.clone()))
}

fn has_property(vm: &mut Vm, o: &Obj, name: &ZStr, check_empty: bool) -> VmResult<Option<bool>> {
    if spl_state_of(o).is_none() {
        return Ok(None);
    }
    // 0 = isset, 1 = empty (truthy), 2 = exists (`property_exists()`).
    let check = if vm.property_context() == PropCtx::Exists {
        2
    } else {
        i32::from(check_empty)
    };
    with_host(vm, |host| h::has_property(host, o, name, check))
}

fn unset_property(vm: &mut Vm, o: &Obj, name: &ZStr) -> VmResult<bool> {
    if spl_state_of(o).is_none() {
        return Ok(false);
    }
    with_host(vm, |host| h::unset_property(host, o, name))
}

/// `ClassHooks::quick_read_dimension`: a plain read of an element that
/// is there, from the state alone (`$ao[$k]`, `$fixed[$i]`,
/// `$storage[$obj]`): no host, no handler. Not when a user class declares
/// a method the handler would call (`offsetGet()`; for a storage also
/// `getHash()` and `offsetExists()`): the class is looked at only once
/// the element is found, so the other SPL classes pay a test of the
/// state's kind and no more.
fn quick_read_dimension(o: &Obj, k: &Value) -> Option<Value> {
    let (v, storage) = php_vm::object::internal::<Rc<php_spl::SplObject>, _>(o, |st| {
        match st.quick_dimension_read(k) {
            Some(v) => Some((v, false)),
            None => st.quick_storage_read(k).map(|v| (v, true)),
        }
    })
    .flatten()?;
    let native = if storage {
        storage_is_native(o)
    } else {
        !is_user_method(php_vm::object::class_of(o), "offsetGet")
    };
    (native && !v.is_reference()).then_some(v)
}

/// Whether array access to `o` is the standard handlers' in C, which call
/// `offsetGet()` and the like: so it is of a list. (`$list[$i] = &$v` asks
/// `offsetGet()`, and with an exception pending nothing is called.) The
/// quick forms answer what those calls would when nothing is pending.
fn has_standard_dimensions(o: &Obj) -> bool {
    php_vm::object::internal::<Rc<php_spl::SplObject>, _>(o, |st| st.list_len().is_some())
        .unwrap_or(false)
}

fn read_dimension(vm: &mut Vm, o: &Obj, k: &Value) -> VmResult<Option<Value>> {
    if has_standard_dimensions(o) {
        return Ok(None);
    }
    if matches!(vm.dimension_context(), DimensionCtx::Read) {
        if let Some(v) = quick_read_dimension(o, k) {
            return Ok(Some(v));
        }
    }
    if spl_state_of(o).is_none() {
        return Ok(None);
    }
    // `read_dimension_is`: quiet reads arrive here directly (BP_VAR_IS).
    let (kind, offset) = match vm.dimension_context() {
        DimensionCtx::Read => (DimKind::Read, Some(k)),
        DimensionCtx::Is => (DimKind::Is, Some(k)),
        DimensionCtx::Write => (DimKind::Write, Some(k)),
        DimensionCtx::ReadWrite => (DimKind::ReadWrite, Some(k)),
        DimensionCtx::Unset => (DimKind::Unset, Some(k)),
        DimensionCtx::Append => (DimKind::Write, None),
        DimensionCtx::AppendRw => (DimKind::ReadWrite, None),
    };
    let v = with_host(vm, |host| h::read_dimension(host, o, offset, kind))?;
    if let Some(v) = &v {
        if !matches!(kind, DimKind::Read | DimKind::Is)
            && !matches!(v.kind(), Kind::Reference(_) | Kind::Object(_))
        {
            // `zend_fetch_dimension_address` on an object in a write
            // context.
            vm.raise(
                8,
                &format!(
                    "Indirect modification of overloaded element of {} has no effect",
                    o.class_name().to_string_lossy()
                ),
            )?;
        }
    }
    Ok(v)
}

/// Whether none of the methods an `SplObjectStorage`'s array access goes
/// through is declared by a user class
/// (`php_spl::observer::read_dimension`'s test).
fn storage_is_native(o: &Obj) -> bool {
    let cls = php_vm::object::class_of(o);
    !is_user_method(cls, "getHash")
        && !is_user_method(cls, "offsetGet")
        && !is_user_method(cls, "offsetExists")
}

/// `ClassHooks::quick_write_dimension`: a plain store from the state
/// alone (`$ao[$k] = $v`, `$ao[] = $v`, `$fixed[$i] = $v`,
/// `$storage[$obj] = $v`), no host, no
/// handler. Not for `$o[$k] = &$v`, and not when a user class declares
/// `offsetSet()`, which the handler then calls: that is looked at first,
/// a store cannot be taken back.
fn quick_write_dimension(o: &Obj, k: Option<&Value>, v: &Value) -> bool {
    let class = php_vm::object::class_of(o);
    !v.is_reference()
        && !is_user_method(class, "offsetSet")
        && php_vm::object::internal::<Rc<php_spl::SplObject>, _>(o, |st| match k {
            Some(k) if matches!(k.kind(), Kind::Object(_)) => {
                !is_user_method(class, "getHash") && st.quick_storage_write(k, v)
            }
            _ => st.quick_dimension_write(k, v),
        })
        .unwrap_or(false)
}

fn write_dimension(vm: &mut Vm, o: &Obj, k: Option<&Value>, v: &Value) -> VmResult<bool> {
    if has_standard_dimensions(o) {
        return Ok(false);
    }
    if quick_write_dimension(o, k, v) {
        return Ok(true);
    }
    if spl_state_of(o).is_none() {
        return Ok(false);
    }
    // The VM hands a reference to `write_dimension` only for
    // `$obj[$k] = &$v`.
    if let Kind::Reference(r) = v.kind() {
        // `$obj[$k] = &$v`: `ArrayObject`/`ArrayIterator` fetch the element
        // as a reference and bind it; elsewhere, and with an `offsetGet()` of
        // the class's own, FETCH_DIM_W yields what is read, then ASSIGN_REF
        // fails.
        if let Some(k) = k {
            if with_host(vm, |host| h::assign_ref_dimension(host, o, k, r))? {
                return Ok(true);
            }
        }
        let v = with_host(vm, |host| h::read_dimension(host, o, k, DimKind::Write))?;
        if !v.is_some_and(|v| matches!(v.kind(), Kind::Reference(_) | Kind::Object(_))) {
            vm.raise(
                8,
                &format!(
                    "Indirect modification of overloaded element of {} has no effect",
                    o.class_name().to_string_lossy()
                ),
            )?;
        }
        return Err(vm.throw(
            "Error",
            "Cannot assign by reference to an array dimension of an object",
        ));
    }
    with_host(vm, |host| h::write_dimension(host, o, k, v.clone()))
}

/// `ClassHooks::quick_has_dimension`: `isset($ao[$k])`, `empty($ao[$k])`
/// (also of an `SplFixedArray` or `SplObjectStorage`) from the state
/// alone, no host, no handler. Not when a user class declares a method
/// the handler would ask: that is looked at once the state has an
/// answer, so every other object pays a test of its state's kind and no
/// more.
fn quick_has_dimension(o: &Obj, k: &Value, check_empty: bool) -> Option<bool> {
    let what = if check_empty {
        php_spl::QuickHas::NotEmpty
    } else {
        php_spl::QuickHas::Isset
    };
    let (has, storage) = php_vm::object::internal::<Rc<php_spl::SplObject>, _>(o, |st| {
        match st.quick_has(k, what) {
            Some(b) => Some((b, false)),
            None => st.quick_storage_has(k, what).map(|b| (b, true)),
        }
    })
    .flatten()?;
    let native = if storage {
        storage_is_native(o)
    } else {
        let cls = php_vm::object::class_of(o);
        let user_get = check_empty && is_user_method(cls, "offsetGet");
        !user_get && !is_user_method(cls, "offsetExists")
    };
    native.then_some(has)
}

fn has_dimension(vm: &mut Vm, o: &Obj, k: &Value, check_empty: bool) -> VmResult<Option<bool>> {
    if let Some(has) = quick_has_dimension(o, k, check_empty) {
        return Ok(Some(has));
    }
    if spl_state_of(o).is_none() {
        return Ok(None);
    }
    with_host(vm, |host| h::has_dimension(host, o, k, check_empty))
}

fn unset_dimension(vm: &mut Vm, o: &Obj, k: &Value) -> VmResult<bool> {
    if spl_state_of(o).is_none() {
        return Ok(false);
    }
    with_host(vm, |host| h::unset_dimension(host, o, k))
}

fn get_iterator(vm: &mut Vm, o: &Obj, by_ref: bool) -> VmResult<Box<dyn NativeIterator>> {
    if by_ref && php_vm::object::class_of(o).instance_of_name(b"directoryiterator") {
        // `spl_filesystem_dir_get_iterator` / `spl_filesystem_tree_get_iterator`.
        return Err(vm.throw(
            "Error",
            "An iterator cannot be used with foreach by reference",
        ));
    }
    // The VM's `foreach` reserves the iterator's object handle itself.
    let it = with_host(vm, |host| {
        // (Only SPL classes and their subclasses carry these hooks.)
        php_spl::iter::get_own_iterator_unhandled(host, o, by_ref)
    })?;
    Ok(Box::new(SplNativeIter::new(it)))
}

/// Calls `__unserialize()` with the data array in canonical form: the
/// runtime's object parser keeps integer-like keys as strings, while PHP
/// hands `__unserialize()` an ordinary array (`zend_symtable_update`).
#[allow(clippy::needless_pass_by_value)] // signature fixed by `ClassHooks::unserialize`
fn unserialize(vm: &mut Vm, o: &Obj, data: ZArray) -> VmResult<bool> {
    let cls = php_vm::object::class_of(o).clone();
    if cls.magic.unserialize.is_none() {
        return Ok(false);
    }
    let mut t = HashTable::new();
    for (k, v) in &data {
        let key = match k.kind() {
            KeyRef::Str(s) => match handle_numeric_str(s.as_bytes()) {
                Some(n) => ArrayKey::Int(n),
                None => k.clone(),
            },
            KeyRef::Int(_) => k.clone(),
        };
        t.insert(key, v.clone());
    }
    vm.call_method_by_name(
        o,
        "__unserialize",
        vec![Value::Array(ZArray::from_table(t))],
    )?;
    Ok(true)
}

/// `get_method` of the SPL classes that refuse calls on objects whose
/// constructor did not run: `spl_filesystem_object_get_method_check`
/// (`SplFileObject`, `SplTempFileObject`, `GlobIterator`: "The parent
/// constructor was not called") and `spl_recursive_it_get_method`
/// (`RecursiveIteratorIterator`: "The %s instance wasn't initialized
/// properly"). Applies to user methods of subclasses too.
fn get_method(vm: &mut Vm, o: &Obj, _name: &ZStr) -> VmResult<()> {
    if spl_state_of(o).is_none() {
        return Ok(());
    }
    let recursive = php_vm::object::class_of(o).instance_of_name(b"recursiveiteratoriterator");
    with_host(vm, |host| {
        h::before_method_call(host, o)?;
        if recursive {
            h::method_target(host, o)?;
        }
        Ok(())
    })
}
