// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! Lazy objects (`Zend/zend_lazy_objects.c`): ghosts and proxies created by
//! `ReflectionClass::newLazyGhost()` / `newLazyProxy()` and the reflection
//! methods operating on them.
//!
//! The state lives in `ObjectData::lazy` ([`LazyInfo`]); `lazy_slots` marks
//! the declared property slots that are still lazy (`IS_PROP_LAZY`). The VM's
//! property handlers call [`object_for_property`] (through
//! `Vm::lazy_object_for_prop`) before every property operation.

use super::class::{this_class_obj, update_class_constants};
use super::{rexc, this_refl, PropRef, Refl};
use crate::class::{cflags, Class};
use crate::func::{flags, Args};
use crate::lazy::LazyInfo;
use crate::object::{self, oflags};
use crate::props::{PropLookup, G_GET, G_ISSET, G_SET, G_UNSET};
use crate::vm::{Throw, Vm, VmResult};
use php_runtime::{Kind, Owned};
use php_runtime::{Obj, Value, ZStr};
use std::rc::Rc;

/// `ZEND_LAZY_OBJECT_SKIP_INITIALIZATION_ON_SERIALIZE`.
pub(crate) const SKIP_INITIALIZATION_ON_SERIALIZE: i64 = 8;
/// `ZEND_LAZY_OBJECT_SKIP_DESTRUCTOR`.
pub(crate) const SKIP_DESTRUCTOR: i64 = 16;

fn info(o: &Obj) -> Option<LazyInfo> {
    object::data(o).extra()?.lazy.borrow().as_deref().cloned()
}

/// `zend_object_is_lazy() && !zend_lazy_object_initialized()`.
pub(crate) fn is_uninit(o: &Obj) -> bool {
    info(o).is_some_and(|i| !i.initialized)
}

/// Whether slot `slot` of `o` is lazy.
fn slot_is_lazy(o: &Obj, slot: usize) -> bool {
    object::data(o).extra().is_some_and(|e| {
        e.lazy
            .borrow()
            .as_ref()
            .is_some_and(|i| !i.initialized && i.lazy_slots.get(slot).copied().unwrap_or(false))
    })
}

/// What is done to a property of a lazy object: the handlers of
/// `zend_object_handlers.c` differ in when they initialize it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LazyOp {
    /// `zend_std_read_property()`; `??` and the like with `true`.
    Read(bool),
    /// `zend_std_has_property()`.
    Isset,
    /// `zend_std_has_property(ZEND_PROPERTY_EXISTS)`: a class with an
    /// `__isset()` has no such property, without a call.
    Exists,
    /// `zend_std_write_property()`.
    Write,
    /// `zend_std_get_property_ptr_ptr()`.
    Ref,
    /// `zend_std_unset_property()`.
    Unset,
}

impl LazyOp {
    /// Whether a magic method of `o` takes the operation (none is asked
    /// inside itself), and whether its class has one at all.
    fn magic(self, vm: &Vm, o: &Obj, name: &ZStr) -> (bool, bool) {
        let m = &object::class_of(o).magic;
        match self {
            LazyOp::Read(is) => (
                vm.has_magic(o, name, G_GET) || is && vm.has_magic(o, name, G_ISSET),
                is || m.get.is_some(),
            ),
            LazyOp::Isset => (vm.has_magic(o, name, G_ISSET), true),
            LazyOp::Exists => (m.isset.is_some(), true),
            LazyOp::Write => (vm.has_magic(o, name, G_SET), m.set.is_some()),
            LazyOp::Ref => (vm.has_magic(o, name, G_GET), m.get.is_some()),
            LazyOp::Unset => (vm.has_magic(o, name, G_UNSET), m.unset.is_some()),
        }
    }

    /// Whether the operation is not an error for a property of `cls` that the
    /// scope has no access to.
    fn passes_wrong(self, cls: &Class) -> bool {
        match self {
            LazyOp::Isset | LazyOp::Exists => true,
            LazyOp::Read(is) => is && cls.magic.get.is_none(),
            LazyOp::Write | LazyOp::Ref | LazyOp::Unset => false,
        }
    }
}

/// The object `op` on the property `name` of `o` acts on: `o`, or what
/// initializing it gives, or the real instance of an initialized proxy.
/// `o` too where the handler has something to do first on it: a hook or a
/// magic method runs on a proxy, not on its instance.
pub(crate) fn object_for_property(vm: &mut Vm, o: &Obj, name: &ZStr, op: LazyOp) -> VmResult<Obj> {
    let (done, instance) = {
        let Some(extra) = object::data(o).extra() else {
            return Ok(o.clone());
        };
        match extra.lazy.borrow().as_deref() {
            Some(i) if !i.initializing && (!i.initialized || i.instance.is_some()) => {
                (i.initialized, i.instance.clone())
            }
            _ => return Ok(o.clone()),
        }
    };
    let cls = object::class_of(o).clone();
    let scope = vm.scope();
    match vm.lookup_prop(&cls, name, scope.as_ref()) {
        // Hooks run on `o`, and what they do past themselves asks again
        // (`Vm::lazy_backing`).
        PropLookup::Found(pi) if pi.hooks.is_some() => return Ok(o.clone()),
        PropLookup::Found(pi) if !done => {
            let slot = pi.slot as usize;
            let d = object::data(o);
            if d.slots.borrow().get(slot).is_some_and(Value::is_def) {
                return Ok(o.clone());
            }
            // The write to a readonly property, or one with a visibility of
            // its own for writing, is refused first.
            if pi.flags & (flags::READONLY | flags::SET_MASK) != 0 {
                let verb = match op {
                    LazyOp::Write => "modify",
                    LazyOp::Unset => "unset",
                    _ => "",
                };
                let magic = !slot_is_lazy(o, slot)
                    && !d.slot_uninit(slot, pi.ty.is_some())
                    && op.magic(vm, o, name).0;
                if !verb.is_empty() && !magic {
                    vm.check_write_access(o, &pi, false, verb)?;
                }
            }
            if !slot_is_lazy(o, slot) {
                // Not lazy and without a value: a typed one not initialized
                // yet (`IS_PROP_UNINIT`) is so on this object, one that was
                // unset may be there after the initialization.
                let uninit = d.slot_uninit(slot, pi.ty.is_some());
                let stays = match op {
                    LazyOp::Read(_) => pi.ty.is_some(),
                    LazyOp::Write | LazyOp::Unset => uninit,
                    LazyOp::Isset | LazyOp::Exists | LazyOp::Ref => true,
                };
                if stays || !uninit && op.magic(vm, o, name).0 {
                    return Ok(o.clone());
                }
            }
        }
        PropLookup::Found(_) => {}
        // `ZEND_WRONG_PROPERTY_OFFSET`: the magic method or the error, or
        // neither (`silent`): the initialization.
        PropLookup::Inaccessible(_) => {
            if !op.passes_wrong(&cls) || op.magic(vm, o, name).0 {
                return Ok(o.clone());
            }
        }
        PropLookup::NotFound => {
            let there = object::data(o)
                .dynamic
                .borrow()
                .as_ref()
                .is_some_and(|t| t.get_str(name).is_some());
            let (magic, silent) = op.magic(vm, o, name);
            // (The notice of a static property is raised for `o` here, and
            // for what it is initialized to by the handler.)
            if there || magic {
                return Ok(o.clone());
            }
            match vm.undeclared_prop_check(&cls, name, silent, scope.as_deref())? {
                crate::props::Undeclared::Dynamic => {}
                crate::props::Undeclared::Thrown(t) => return Err(t),
                crate::props::Undeclared::Wrong if op.passes_wrong(&cls) => {}
                crate::props::Undeclared::Wrong => return Ok(o.clone()),
            }
        }
    }
    match instance {
        Some(inst) => object_for_property(vm, &inst, name, op),
        // (Nothing of the lazy state is held here: `init` has the
        // initializer's last handle while it runs.)
        None => init(vm, o),
    }
}

/// The object an operation on all of `o` acts on (`Vm::lazy_object_for`).
pub(crate) fn object_for(vm: &mut Vm, o: &Obj) -> VmResult<Obj> {
    let Some(i) = info(o) else {
        return Ok(o.clone());
    };
    if i.initialized {
        return match i.instance {
            Some(inst) => object_for(vm, &inst),
            None => Ok(o.clone()),
        };
    }
    if i.initializing {
        return Ok(o.clone());
    }
    // (`init` holds the initializer's last handle while it runs.)
    drop(i);
    init(vm, o)
}

/// The object whose slot `slot` a hook of `o` reads or writes past the hooks
/// (`parent::$prop::get()`, `getRawValue()`): [`object_for_property`] of one
/// without hooks.
pub(crate) fn object_for_slot(vm: &mut Vm, o: &Obj, slot: usize) -> VmResult<Obj> {
    let Some(i) = info(o) else {
        return Ok(o.clone());
    };
    if i.initialized {
        return match i.instance {
            Some(inst) => object_for_slot(vm, &inst, slot),
            None => Ok(o.clone()),
        };
    }
    if i.initializing || !slot_is_lazy(o, slot) {
        return Ok(o.clone());
    }
    // (`init` holds the initializer's last handle while it runs.)
    drop(i);
    init(vm, o)
}

/// Forces initialization (if lazy) and returns the real instance.
pub(crate) fn force_init(vm: &mut Vm, o: &Obj) -> VmResult<Obj> {
    object_for(vm, o)
}

fn set_info(o: &Obj, i: Option<LazyInfo>) {
    let d = object::data(o);
    // `oflags::LAZY` covers the whole change: set before the state is
    // stored, cleared only once the old state has been dropped (its drop
    // may run code that reads the object's properties).
    if i.is_none() && d.extra().is_none() {
        d.flags.set(d.flags.get() & !oflags::LAZY);
        return;
    }
    d.flags.set(d.flags.get() | oflags::LAZY);
    let extra = d.extra_or_init();
    *extra.lazy.borrow_mut() = i.map(Box::new);
    if extra.lazy.borrow().is_none() {
        d.flags.set(d.flags.get() & !oflags::LAZY);
    }
}

fn with_info(o: &Obj, f: impl FnOnce(&mut LazyInfo)) {
    if let Some(extra) = object::data(o).extra() {
        if let Some(i) = extra.lazy.borrow_mut().as_deref_mut() {
            f(i);
        }
    }
}

fn clear_destructed(o: &Obj) {
    let d = object::data(o);
    d.flags.set(d.flags.get() & !oflags::DESTRUCTED);
}

/// Snapshot of an object's properties for reverting a failed init.
struct Snapshot {
    slots: Vec<Value>,
    dynamic: Option<php_runtime::ZArray>,
}

fn snapshot(o: &Obj) -> Snapshot {
    let d = object::data(o);
    let s = Snapshot {
        slots: d.slots.borrow().clone(),
        dynamic: d.dynamic.borrow().clone(),
    };
    s
}

fn revert(o: &Obj, s: Snapshot) {
    let d = object::data(o);
    // The slots are the object's own (their number is fixed): the snapshot
    // goes back in place, releasing the values it replaces.
    for (slot, v) in d.slots.borrow_mut().iter_mut().zip(s.slots) {
        *slot = v;
    }
    *d.dynamic.borrow_mut() = s.dynamic;
    let mut separated = false;
    with_info(o, |i| {
        i.initializing = false;
        separated = std::mem::take(&mut i.props_separated);
        i.props_shared = false;
    });
    // `zend_lazy_object_revert_init` puts the snapshot table back: the
    // frozen copies of a table the initializer separated go away.
    if separated {
        let frozen = crate::lazy::set_stale_slots(d, None);
        drop(frozen);
    }
}

/// `zend_lazy_object_init`.
pub(crate) fn init(vm: &mut Vm, o: &Obj) -> VmResult<Obj> {
    let Some(i) = info(o) else {
        return Ok(o.clone());
    };
    if i.initialized {
        return match i.instance {
            Some(inst) => force_init(vm, &inst),
            None => Ok(o.clone()),
        };
    }
    let initial_refs = o.refcount();
    let r = init_uninit(vm, o, &i);
    // The initializer goes with the info it was part of
    // (`zend_lazy_object_del_info()`, `zend_lazy_object_init_proxy()`):
    // this copy was its last handle, and what it alone held is destructed
    // here, before the operation that started the initialization goes on.
    drop(i);
    if r.is_ok() && crate::object::has_pending_destructors() {
        vm.run_pending_destructors()?;
    }
    // `GC_DELREF(obj) == 0`: the initializer dropped every reference but
    // the handle the caller borrowed `o` through (the counterpart of
    // php-src's `GC_ADDREF` around the initializer).
    let returned = usize::from(matches!(&r, Ok(x) if Obj::ptr_eq(x, o)));
    if initial_refs == 1
        || o.refcount() as usize - returned > 1
        || matches!(&r, Err(e) if !matches!(e, Throw::Exception(_)))
    {
        return r;
    }
    let e = vm.make_throw("Error", "Lazy object was released during initialization");
    if let (Throw::Exception(new), Err(Throw::Exception(prev))) = (&e, &r) {
        crate::exceptions::chain_previous(new, prev);
    }
    Err(e)
}

/// `zend_lazy_object_init` / `zend_lazy_object_init_proxy` on an
/// uninitialized lazy object.
fn init_uninit(vm: &mut Vm, o: &Obj, i: &LazyInfo) -> VmResult<Obj> {
    let cls = object::class_of(o).clone();
    with_info(o, |i| i.initializing = true);
    let snap = snapshot(o);
    if i.proxy {
        let r = vm.call_value(&i.initializer, vec![Value::Object(o.clone())]);
        let retval = match r {
            Ok(v) => v.deref(),
            Err(e) => {
                revert(o, snap);
                return Err(e);
            }
        };
        let inst = match retval.kind() {
            Kind::Object(x) => x.clone(),
            _ => {
                revert(o, snap);
                return Err(vm.make_throw(
                    "TypeError",
                    &format!(
                        "Lazy proxy factory must return an instance of a class compatible with {}, {} returned",
                        super::dn(&cls.name),
                        value_name(&retval)
                    ),
                ));
            }
        };
        if !compatible(&inst, o) {
            revert(o, snap);
            return Err(vm.make_throw(
                "TypeError",
                &format!(
                    "The real instance class {} is not compatible with the proxy class {}. The proxy must be a instance of the same class as the real instance, or a sub-class with no additional properties, and no overrides of the __destructor or __clone methods.",
                    super::dn(&object::class_of(&inst).name),
                    super::dn(&cls.name)
                ),
            ));
        }
        if Obj::ptr_eq(&inst, o)
            || info(&inst).is_some_and(|x| !x.initialized || x.proxy) && info(&inst).is_some()
        {
            revert(o, snap);
            return Err(vm.make_throw("Error", "Lazy proxy factory must return a non-lazy object"));
        }
        let d = object::data(o);
        *d.dynamic.borrow_mut() = None;
        for s in d.slots.borrow_mut().iter_mut() {
            *s = Value::UNDEF;
        }
        // `zend_object_dtor_dynamic_properties(obj); obj->properties = NULL`.
        d.flags
            .set(d.flags.get() & !(oflags::PROPS_TABLE | oflags::EMPTY_IND));
        let frozen = crate::lazy::set_stale_slots(d, None);
        drop(frozen);
        // The factory is released once it has run
        // (`zend_lazy_object_init_proxy()`: the instance takes its place
        // in the info), outside the borrow of the info: what it captured
        // may be destructed here.
        let mut factory = Value::Null;
        with_info(o, |x| {
            x.initialized = true;
            x.initializing = false;
            x.instance = Some(inst.clone());
            factory = std::mem::take(&mut x.initializer);
        });
        drop(factory);
        return Ok(inst);
    }
    // Ghost: initialize lazy properties to their default value.
    let defaults = match vm.class_defaults(&cls) {
        Ok(d) => d,
        Err(e) => {
            revert(o, snap);
            return Err(e);
        }
    };
    {
        let d = object::data(o);
        for (k, lazy) in i.lazy_slots.iter().enumerate() {
            if *lazy {
                d.set_slot_kept_uninit(k, false);
            }
        }
        let mut slots = d.slots.borrow_mut();
        for (k, s) in slots.iter_mut().enumerate() {
            if i.lazy_slots.get(k).copied().unwrap_or(false) {
                *s = Value::from_opt(defaults.get(k).cloned().and_then(Value::into_opt));
            }
        }
    }
    // Snapshot of the properties table (`GC_TRY_ADDREF(properties_snapshot)`):
    // while the initializer runs, a write to an existing table separates it.
    let shared = crate::lazy::props_built(object::data(o));
    with_info(o, |x| {
        x.props_shared = shared;
        x.props_separated = false;
    });
    let r = vm.call_value(&i.initializer, vec![Value::Object(o.clone())]);
    match r {
        Err(e) => {
            revert(o, snap);
            Err(e)
        }
        Ok(v) if !v.deref().is_null() => {
            revert(o, snap);
            Err(vm.make_throw(
                "TypeError",
                "Lazy object initializer must return NULL or no value",
            ))
        }
        Ok(_) => {
            set_info(o, None);
            clear_destructed(o);
            Ok(o.clone())
        }
    }
}

fn value_name(v: &Value) -> String {
    match v.kind() {
        Kind::Object(o) => super::dn(&object::class_of(o).name),
        _ => crate::typecheck::given_type(v),
    }
}

/// `zend_lazy_object_compatible`.
fn compatible(real: &Obj, lazy: &Obj) -> bool {
    let rc = object::class_of(real);
    let lc = object::class_of(lazy);
    if Rc::ptr_eq(rc, lc) {
        return true;
    }
    if !lc.is_subclass_of(rc) {
        return false;
    }
    let count = |c: &Rc<Class>| c.props.len() + c.static_props.len();
    if count(lc) != count(rc) {
        return false;
    }
    let same =
        |a: &Option<Rc<crate::func::Method>>, b: &Option<Rc<crate::func::Method>>| match (a, b) {
            (None, None) => true,
            (Some(x), Some(y)) => Rc::ptr_eq(x, y),
            _ => false,
        };
    same(&lc.magic.destruct, &rc.magic.destruct) && same(&lc.magic.clone, &rc.magic.clone)
}

/// Lazy slots of a fresh object of `c`.
fn all_slots(c: &Class) -> Vec<bool> {
    let mut v = vec![false; c.props.len()];
    for p in &c.props {
        if !p.is_virtual() {
            if let Some(s) = v.get_mut(p.slot as usize) {
                *s = true;
            }
        }
    }
    v
}

/// `zend_object_make_lazy`.
fn make_lazy(
    vm: &mut Vm,
    obj: Option<Obj>,
    cls: &Rc<Class>,
    initializer: Value,
    opts: i64,
    proxy: bool,
) -> VmResult<Obj> {
    let is_std = cls.lc_name.as_bytes() == b"stdclass";
    if cls.flags & cflags::INTERNAL != 0 && !is_std {
        return Err(vm.make_throw(
            "Error",
            &format!(
                "Cannot make instance of internal class lazy: {} is internal",
                cls.name
            ),
        ));
    }
    for pc in std::iter::successors(cls.parent.clone(), |x| x.parent.clone()) {
        if pc.flags & cflags::INTERNAL != 0 && pc.lc_name.as_bytes() != b"stdclass" {
            return Err(vm.make_throw(
                "Error",
                &format!(
                    "Cannot make instance of internal class lazy: {} inherits internal class {}",
                    cls.name, pc.name
                ),
            ));
        }
    }
    let (o, lazy_slots) = match obj {
        None => {
            if cls.is_interface()
                || cls.is_trait()
                || cls.is_enum()
                || super::class::is_abstract(cls)
            {
                vm.instantiate(cls)?;
            }
            update_class_constants(vm, cls)?;
            let o = object::new_object(cls.clone(), vec![Value::UNDEF; cls.props.len()]);
            let slots = all_slots(cls);
            (o, slots)
        }
        Some(o) => {
            if vm.props_iterating(&o) {
                return Err(
                    vm.make_throw("Error", "Can not reset an object during property iteration")
                );
            }
            if let Some(i) = info(&o) {
                if i.initializing {
                    return Err(vm.make_throw(
                        "Error",
                        "Can not reset an object while it is being initialized",
                    ));
                }
                set_info(&o, None);
                drop(i);
                vm.run_pending_destructors()?;
            } else {
                let d = object::data(&o);
                let destructed = d.flags.get() & oflags::DESTRUCTED != 0;
                if opts & SKIP_DESTRUCTOR == 0 && !destructed && cls.magic.destruct.is_some() {
                    d.flags.set(d.flags.get() | oflags::DESTRUCTED);
                    vm.call_destructor(&o)?;
                }
            }
            clear_destructed(&o);
            let oc = object::class_of(&o).clone();
            let d = object::data(&o);
            // php-src keeps `obj->properties` and removes its trailing
            // plain entries (`zlo_hash_remove_dyn_props_func`): the dynamic
            // properties, and in a table holding frozen copies of the
            // declared properties, those copies too.
            if d.dynamic.borrow().is_some() {
                crate::lazy::mark_props_built(d);
            }
            if let Some(frozen) = crate::lazy::stale_slots(d) {
                let prev = crate::lazy::set_stale_slots(d, Some(vec![Value::UNDEF; frozen.len()]));
                drop((frozen, prev));
            }
            *d.dynamic.borrow_mut() = None;
            object::set_prop_order(d, None);
            let mut lazy = vec![false; oc.props.len()];
            {
                let mut slots = d.slots.borrow_mut();
                for p in &oc.props {
                    if !cls.props.iter().any(|declared| {
                        declared.name == p.name
                            && (declared.visibility() != flags::PRIVATE
                                || declared.class == p.class)
                    }) {
                        continue;
                    }
                    if p.is_virtual() {
                        continue;
                    }
                    let k = p.slot as usize;
                    if slots.get(k).is_some_and(Value::is_def)
                        && p.flags & flags::READONLY != 0
                        && (oc.flags & cflags::FINAL != 0 || p.flags & flags::FINAL != 0)
                    {
                        continue;
                    }
                    if let Some(s) = slots.get_mut(k) {
                        *s = Value::UNDEF;
                    }
                    if let Some(l) = lazy.get_mut(k) {
                        *l = true;
                    }
                }
            }
            (o, lazy)
        }
    };
    if !lazy_slots.iter().any(|x| *x) {
        return Ok(o);
    }
    let d = object::data(&o);
    d.flags.set(d.flags.get() | oflags::DESTRUCTED);
    set_info(
        &o,
        Some(LazyInfo {
            proxy,
            initializer,
            options: opts,
            initialized: false,
            instance: None,
            initializing: false,
            lazy_slots,
            props_shared: false,
            props_separated: false,
        }),
    );
    Ok(o)
}

/// Decrements the lazy property count; realizes the object when none is
/// left (`zend_lazy_object_decr_lazy_props` + `zend_lazy_object_realize`).
fn after_slot_unmarked(o: &Obj) {
    let done = object::data(o).extra().is_some_and(|e| {
        e.lazy
            .borrow()
            .as_ref()
            .is_some_and(|i| !i.initialized && !i.lazy_slots.iter().any(|x| *x))
    });
    if done {
        set_info(o, None);
        clear_destructed(o);
    }
}

fn unmark(o: &Obj, slot: usize) {
    with_info(o, |i| {
        if let Some(s) = i.lazy_slots.get_mut(slot) {
            *s = false;
        }
    });
}

// ---------------------------------------------------------------------
// ReflectionClass methods
// ---------------------------------------------------------------------

fn check_options(vm: &mut Vm, a: &Args, idx: usize, method: &str, reset: bool) -> VmResult<i64> {
    let opts = match a.get(idx).map(Value::into_owned) {
        Some(Owned::Int(i)) => i,
        _ => 0,
    };
    let argn = idx + 1;
    if opts & !(SKIP_INITIALIZATION_ON_SERIALIZE | SKIP_DESTRUCTOR) != 0 {
        return Err(rexc(
            vm,
            &format!(
                "ReflectionClass::{method}(): Argument #{argn} ($options) contains invalid flags"
            ),
        ));
    }
    if !reset && opts & SKIP_DESTRUCTOR != 0 {
        return Err(rexc(
            vm,
            &format!("ReflectionClass::{method}(): Argument #{argn} ($options) does not accept ReflectionClass::SKIP_DESTRUCTOR"),
        ));
    }
    Ok(opts)
}

/// `Z_PARAM_OBJ_OF_CLASS(object, ce)`.
fn obj_of_class(vm: &mut Vm, a: &Args, idx: usize, c: &Rc<Class>, method: &str) -> VmResult<Obj> {
    match a.at(idx).into_owned() {
        Owned::Object(o) if object::class_of(&o).is_subclass_of(c) => Ok(o),
        v => Err(vm.make_throw(
            "TypeError",
            &format!(
                "ReflectionClass::{method}(): Argument #{} ($object) must be of type {}, {} given",
                idx + 1,
                super::dn(&c.name),
                value_name(&Value::from(v))
            ),
        )),
    }
}

pub(crate) fn rc_new_lazy_ghost(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let (c, _) = this_class_obj(vm, a)?;
    let opts = check_options(vm, a, 1, "newLazyGhost", false)?;
    let o = make_lazy(vm, None, &c, a.at(0), opts, false)?;
    Ok(Value::Object(o))
}

pub(crate) fn rc_new_lazy_proxy(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let (c, _) = this_class_obj(vm, a)?;
    let opts = check_options(vm, a, 1, "newLazyProxy", false)?;
    let o = make_lazy(vm, None, &c, a.at(0), opts, true)?;
    Ok(Value::Object(o))
}

fn reset(vm: &mut Vm, a: &Args, proxy: bool, method: &str) -> VmResult<Value> {
    let (c, _) = this_class_obj(vm, a)?;
    let o = obj_of_class(vm, a, 0, &c, method)?;
    let opts = check_options(vm, a, 2, method, true)?;
    if info(&o).is_some_and(|i| i.initializing) {
        return Err(vm.make_throw(
            "Error",
            "Can not reset an object while it is being initialized",
        ));
    }
    if is_uninit(&o) {
        return Err(rexc(vm, "Object is already lazy"));
    }
    make_lazy(vm, Some(o), &c, a.at(1), opts, proxy)?;
    Ok(Value::Null)
}

pub(crate) fn rc_reset_as_lazy_ghost(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    reset(vm, a, false, "resetAsLazyGhost")
}

pub(crate) fn rc_reset_as_lazy_proxy(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    reset(vm, a, true, "resetAsLazyProxy")
}

pub(crate) fn rc_initialize_lazy_object(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let (c, _) = this_class_obj(vm, a)?;
    let o = obj_of_class(vm, a, 0, &c, "initializeLazyObject")?;
    Ok(Value::Object(force_init(vm, &o)?))
}

pub(crate) fn rc_is_uninitialized_lazy_object(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let (c, _) = this_class_obj(vm, a)?;
    let o = obj_of_class(vm, a, 0, &c, "isUninitializedLazyObject")?;
    // While its initializer runs the object is not lazy
    // (`zend_lazy_object_init()` clears the flags before the call).
    Ok(Value::Bool(
        info(&o).is_some_and(|i| !i.initialized && !i.initializing),
    ))
}

pub(crate) fn rc_mark_lazy_object_as_initialized(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let (c, _) = this_class_obj(vm, a)?;
    let o = obj_of_class(vm, a, 0, &c, "markLazyObjectAsInitialized")?;
    if let Some(i) = info(&o) {
        if !i.initialized {
            let cls = object::class_of(&o).clone();
            let defaults = vm.class_defaults(&cls)?;
            let d = object::data(&o);
            for (k, s) in d.slots.borrow_mut().iter_mut().enumerate() {
                if i.lazy_slots.get(k).copied().unwrap_or(false) {
                    *s = Value::from_opt(defaults.get(k).cloned().and_then(Value::into_opt));
                }
            }
            set_info(&o, None);
            clear_destructed(&o);
        }
    }
    match info(&o) {
        Some(i) => Ok(i.instance.map_or(Value::Object(o), Value::Object)),
        None => Ok(Value::Object(o)),
    }
}

pub(crate) fn rc_get_lazy_initializer(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let (c, _) = this_class_obj(vm, a)?;
    let o = obj_of_class(vm, a, 0, &c, "getLazyInitializer")?;
    Ok(match info(&o) {
        Some(i) if !i.initialized => i.initializer,
        _ => Value::Null,
    })
}

// ---------------------------------------------------------------------
// ReflectionProperty methods
// ---------------------------------------------------------------------

fn this_prop(vm: &mut Vm, a: &Args) -> VmResult<PropRef> {
    match this_refl(vm, a)? {
        Refl::Prop(p) => Ok(p),
        _ => Err(vm.make_throw(
            "Error",
            "Internal error: Failed to retrieve the reflection object",
        )),
    }
}

/// The real instance of `o`, an initialized lazy proxy.
fn instance(o: &Obj) -> Option<Obj> {
    let extra = object::data(o).extra()?;
    let lazy = extra.lazy.borrow();
    let i = lazy.as_deref().filter(|i| i.initialized)?;
    i.instance.clone()
}

/// Follows initialized proxies to their instance.
pub(crate) fn real(o: &Obj) -> Obj {
    let mut o = o.clone();
    while let Some(instance) = instance(&o) {
        o = instance;
    }
    o
}

fn prop_obj(vm: &mut Vm, a: &Args, p: &PropRef, method: &str) -> VmResult<Obj> {
    match a.at(0).into_owned() {
        Owned::Object(o) if object::class_of(&o).is_subclass_of(&p.class) => Ok(o),
        v => Err(vm.make_throw(
            "TypeError",
            &format!(
                "ReflectionProperty::{method}(): Argument #1 ($object) must be of type {}, {} given",
                super::dn(&p.class.name),
                value_name(&Value::from(v))
            ),
        )),
    }
}

/// `reflection_property_check_lazy_compatible`; returns the slot.
fn lazy_compatible(vm: &mut Vm, p: &PropRef, o: &Obj, method: &str) -> VmResult<usize> {
    let oc = object::class_of(o);
    let info = match &p.meta {
        Some(m) if m.flags & flags::PRIVATE != 0 => m.info.as_ref(),
        _ => super::order::visible_prop(oc, &p.name),
    };
    match info {
        Some(pi) if pi.flags & flags::VIRTUAL == 0 && oc.flags & cflags::INTERNAL == 0 => {
            Ok(pi.slot as usize)
        }
        _ => lazy_compatible_checked(vm, p, o, method),
    }
}

/// [`lazy_compatible`] of anything but a plain instance property of a
/// user class: its slot, or the error.
#[inline(never)]
fn lazy_compatible_checked(vm: &mut Vm, p: &PropRef, o: &Obj, method: &str) -> VmResult<usize> {
    let oc = object::class_of(o).clone();
    let meta = match &p.meta {
        Some(m) if m.flags & flags::PRIVATE != 0 => Some((**m).clone()),
        _ => super::order::find_prop(vm, &oc, p.name.as_bytes()),
    };
    let Some(m) = meta else {
        return Err(rexc(
            vm,
            &format!(
                "Cannot use {method}() on dynamic property {}::${}",
                p.class.name, p.name
            ),
        ));
    };
    let decl = super::dn(&m.class);
    if m.is_static {
        return Err(rexc(
            vm,
            &format!(
                "Cannot use {method}() on static property {decl}::${}",
                p.name
            ),
        ));
    }
    if m.flags & flags::VIRTUAL != 0 {
        return Err(rexc(
            vm,
            &format!(
                "Cannot use {method}() on virtual property {decl}::${}",
                p.name
            ),
        ));
    }
    if oc.flags & cflags::INTERNAL != 0
        && oc.lc_name.as_bytes() != b"stdclass"
        && oc
            .hooks
            .as_ref()
            .is_some_and(|h| h.write_property.is_some())
    {
        return Err(rexc(
            vm,
            &format!("Cannot use {method}() on internal class {}", oc.name),
        ));
    }
    Ok(m.info.map_or(0, |pi| pi.slot as usize))
}

/// Writes a declared property slot directly (no hooks, no `__set`).
fn set_slot_raw(vm: &mut Vm, p: &PropRef, o: &Obj, slot: usize, v: Value) -> VmResult<()> {
    let oc = object::class_of(o).clone();
    // (Its place in the list is its slot, as a rule.)
    let same = |x: &&Rc<crate::class::PropInfo>| x.slot as usize == slot && x.name == p.name;
    let found = oc.props.get(slot).filter(same);
    let Some(pi) = found.or_else(|| oc.props.iter().find(same)).cloned() else {
        return super::property::set_raw(vm, p, o, v);
    };
    // (A reference in the slot is written through, as its types allow.)
    let is_ref = |s: &Value| matches!(s.kind(), Kind::Reference(_));
    if pi.hooks.as_ref().is_some_and(|h| h.set.is_some())
        || object::data(o).slots.borrow().get(slot).is_some_and(is_ref)
    {
        return super::property::set_raw(vm, p, o, v);
    }
    if pi.is_readonly()
        && object::data(o)
            .slots
            .borrow()
            .get(slot)
            .is_some_and(Value::is_def)
    {
        return Err(vm.make_throw(
            "Error",
            &format!(
                "Cannot modify readonly property {}::${}",
                super::dn(&pi.class),
                pi.name
            ),
        ));
    }
    let v = vm.coerce_prop(Some(o), &pi, v)?;
    if let Some(s) = object::data(o).slots.borrow_mut().get_mut(slot) {
        *s = v;
    }
    Ok(())
}

pub(crate) fn rp_set_raw_value_without_lazy_initialization(
    vm: &mut Vm,
    a: &mut Args,
) -> VmResult<Value> {
    let p = this_prop(vm, a)?;
    let o = prop_obj(vm, a, &p, "setRawValueWithoutLazyInitialization")?;
    let o = real(&o);
    let slot = lazy_compatible(vm, &p, &o, "setRawValueWithoutLazyInitialization")?;
    let was_lazy = slot_is_lazy(&o, slot);
    unmark(&o, slot);
    let r = set_slot_raw(vm, &p, &o, slot, a.at(1));
    if r.is_err()
        && was_lazy
        && object::data(&o)
            .slots
            .borrow()
            .get(slot)
            .is_some_and(Value::is_undef)
        && is_uninit(&o)
    {
        with_info(&o, |i| {
            if let Some(s) = i.lazy_slots.get_mut(slot) {
                *s = true;
            }
        });
    }
    r?;
    if was_lazy {
        object::data(&o).set_slot_kept_uninit(slot, true);
        after_slot_unmarked(&o);
    }
    Ok(Value::Null)
}

pub(crate) fn rp_skip_lazy_initialization(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let p = this_prop(vm, a)?;
    let o = prop_obj(vm, a, &p, "skipLazyInitialization")?;
    let o = real(&o);
    let slot = lazy_compatible(vm, &p, &o, "skipLazyInitialization")?;
    if !slot_is_lazy(&o, slot) {
        return Ok(Value::Null);
    }
    let cls = object::class_of(&o).clone();
    let defaults = vm.class_defaults(&cls)?;
    if let Some(s) = object::data(&o).slots.borrow_mut().get_mut(slot) {
        *s = Value::from_opt(defaults.get(slot).cloned().and_then(Value::into_opt));
    }
    object::data(&o).set_slot_kept_uninit(slot, false);
    unmark(&o, slot);
    after_slot_unmarked(&o);
    Ok(Value::Null)
}

pub(crate) fn rp_is_lazy(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let p = this_prop(vm, a)?;
    let o = prop_obj(vm, a, &p, "isLazy")?;
    let o = real(&o);
    let oc = object::class_of(&o).clone();
    let meta = match &p.meta {
        Some(m) if m.flags & flags::PRIVATE != 0 => Some((**m).clone()),
        _ => super::order::find_prop(vm, &oc, p.name.as_bytes()),
    };
    let Some(m) = meta else {
        return Ok(Value::Bool(false));
    };
    if m.is_static || m.flags & flags::VIRTUAL != 0 {
        return Ok(Value::Bool(false));
    }
    let slot = m.info.map_or(0, |pi| pi.slot as usize);
    Ok(Value::Bool(slot_is_lazy(&o, slot)))
}

/// The real instance of an initialized lazy proxy (its `var_dump()` shows
/// `["instance" => ...]`, `zend_lazy_object_debug_info`).
#[allow(dead_code)] // VM hook (object dump), see the module docs
pub(crate) fn proxy_instance(o: &Obj) -> Option<Obj> {
    match info(o) {
        Some(i) if i.proxy && i.initialized => i.instance,
        _ => None,
    }
}

/// `zend_lazy_object_clone`: initializes `o` and returns the object to clone
/// (`None`: not lazy). For an initialized proxy, returns a new proxy whose
/// instance is a clone of the real instance.
#[allow(dead_code)] // VM hook (`clone`), see the module docs
pub(crate) fn clone_lazy(vm: &mut Vm, o: &Obj) -> VmResult<Option<Value>> {
    let Some(i) = info(o) else { return Ok(None) };
    // While its initializer runs the object is not lazy
    // (`zend_lazy_object_init()` clears the flags first): `clone $this`
    // in a method the initializer calls is a plain clone, where starting
    // the initializer again never ended.
    if i.initializing {
        return Ok(None);
    }
    let initialized = i.initialized;
    drop(i);
    if !initialized {
        init(vm, o)?;
    }
    let Some(i) = info(o) else { return Ok(None) };
    let Some(inst) = i.instance.clone() else {
        return Ok(None);
    };
    let cls = object::class_of(o).clone();
    // `zend_lazy_object_clone()`: the new proxy is made first, then the
    // clone of the real instance (the order their handle numbers are
    // taken in).
    let np = object::new_object(cls.clone(), vec![Value::UNDEF; cls.props.len()]);
    let d = object::data(&np);
    d.flags.set(d.flags.get() | oflags::DESTRUCTED);
    let new_inst = vm.clone_value(Value::Object(inst))?;
    let Owned::Object(new_inst) = new_inst.into_owned() else {
        return Ok(None);
    };
    set_info(
        &np,
        Some(LazyInfo {
            instance: Some(new_inst),
            ..i
        }),
    );
    Ok(Some(Value::Object(np)))
}
