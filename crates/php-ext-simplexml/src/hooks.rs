// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! The `SimpleXMLElement` object handlers as VM [`ClassHooks`].
//!
//! The fetch type the C handlers receive (`BP_VAR_R`/`W`/`RW`/`IS`) comes
//! from `Vm::property_context` / `Vm::dimension_context`.

use php_runtime::Kind;
use php_runtime::{CastTarget, Obj, PhpRef, PropertyPurpose, RtResult, Value, ZArray, ZStr};
use php_simplexml::{CheckKind, FetchMode, PropertyPtr, Sxe, SxeRef};
use php_vm::ext::{
    ClassHooks, DimensionCtx, NativeIterator, PropCtx, QuickMethodFn, Throw, VmResult,
};
use php_vm::func::Func;
use php_vm::Vm;

use crate::host::{new_state, rt_throw, set_sxe, sxe_of, VmHost};

/// The hooks of `SimpleXMLElement` (inherited by subclasses).
pub fn class_hooks() -> ClassHooks {
    ClassHooks {
        create: Some(create),
        clone: Some(clone),
        properties_for: Some(properties_for),
        compare: Some(compare),
        cast: Some(cast),
        count: Some(count),
        read_property: Some(read_property),
        write_property: Some(write_property),
        has_property: Some(has_property),
        unset_property: Some(unset_property),
        read_dimension: Some(read_dimension),
        write_dimension: Some(write_dimension),
        has_dimension: Some(has_dimension),
        unset_dimension: Some(unset_dimension),
        get_iterator: Some(get_iterator),
        get_properties: Some(get_properties),
        ..ClassHooks::default()
    }
}

/// Runs a library handler with the VM as host, converting its error.
pub fn direct<R>(vm: &mut Vm, f: impl FnOnce(&mut VmHost<'_>) -> RtResult<R>) -> VmResult<R> {
    let r = f(&mut VmHost::new(vm));
    r.map_err(|e| rt_throw(vm, e))
}

/// Whether `method` of the object's class is implemented in PHP code.
pub fn is_user_method(o: &Obj, method: &str) -> bool {
    php_vm::object::class_of(o)
        .find_method(method.as_bytes())
        .is_some_and(|m| matches!(m.func, Func::User(_)))
}

#[allow(clippy::unnecessary_wraps)] // signature fixed by `ClassHooks::create`
fn create(_vm: &mut Vm, o: &Obj) -> VmResult<()> {
    new_state(o);
    Ok(())
}

fn clone(vm: &mut Vm, old: &Obj, new: &Obj) -> VmResult<()> {
    let Some(st) = sxe_of(old) else {
        return Ok(());
    };
    let copy = direct(vm, |_| Sxe::clone_object(&st))?;
    set_sxe(new, copy);
    Ok(())
}

fn properties_for(vm: &mut Vm, o: &Obj, purpose: PropertyPurpose) -> VmResult<Option<ZArray>> {
    // php-src: only DatePeriod answers ZEND_PROP_PURPOSE_GET_OBJECT_VARS;
    // everything else falls back to `get_properties`.
    if purpose == PropertyPurpose::GetObjectVars {
        return Ok(None);
    }
    let Some(st) = sxe_of(o) else {
        return Ok(None);
    };
    if purpose == PropertyPurpose::Debug && php_vm::object::class_of(o).magic.debug_info.is_some() {
        // The VM calls `__debugInfo()` (native or a user override).
        return Ok(None);
    }
    let is_debug = purpose == PropertyPurpose::Debug;
    direct(vm, |h| Sxe::properties(&st, h, is_debug)).map(Some)
}

/// `get_properties` (`sxe_get_properties`): `get_object_vars()`.
fn get_properties(vm: &mut Vm, o: &Obj) -> VmResult<Option<ZArray>> {
    let Some(st) = sxe_of(o) else {
        return Ok(None);
    };
    direct(vm, |h| Sxe::properties(&st, h, false)).map(Some)
}

fn compare(vm: &mut Vm, a: &Value, b: &Value) -> VmResult<Option<i32>> {
    let (Ok(x), Ok(y)) = (a.deref().try_into_obj(), b.deref().try_into_obj()) else {
        return Ok(None);
    };
    let (Some(sx), Some(sy)) = (sxe_of(&x), sxe_of(&y)) else {
        return Ok(None);
    };
    direct(vm, |_| Sxe::compare(&sx, &sy)).map(Some)
}

fn cast(vm: &mut Vm, o: &Obj, target: CastTarget) -> VmResult<Option<Value>> {
    if matches!(target, CastTarget::String | CastTarget::Array) {
        // Strings go through `__toString()` (native or a user override,
        // `zend_std_cast_object_tostring`); arrays through the property
        // table.
        return Ok(None);
    }
    let Some(st) = sxe_of(o) else {
        return Ok(None);
    };
    direct(vm, |h| Sxe::cast(&st, h, target))
}

fn count(vm: &mut Vm, o: &Obj) -> VmResult<Option<i64>> {
    if is_user_method(o, "count") {
        // `intern->fptr_count`: the VM calls the user's `count()`.
        return Ok(None);
    }
    let Some(st) = sxe_of(o) else {
        return Ok(None);
    };
    direct(vm, |_| Sxe::count(&st)).map(Some)
}

fn read_property(vm: &mut Vm, o: &Obj, name: &ZStr) -> VmResult<Option<Value>> {
    let Some(st) = sxe_of(o) else {
        return Ok(None);
    };
    let ctx = vm.property_context();
    let mode = match ctx {
        PropCtx::Read | PropCtx::Exists => FetchMode::Read,
        PropCtx::Isset => FetchMode::IsSet,
        PropCtx::Write | PropCtx::ReadWrite | PropCtx::Compound | PropCtx::Ref | PropCtx::Unset => {
            // `get_property_ptr_ptr` (`sxe_property_get_adr`) first: it
            // creates a missing element (for `unset($sxe->p[0])` too),
            // else the VM falls back to `read_property`.
            let ptr = direct(vm, |h| Sxe::property_ptr(&st, h, name))?;
            if matches!(ctx, PropCtx::ReadWrite | PropCtx::Compound) {
                // An operator works on what `sxe_property_get_adr` points
                // at, a zval kept beside the element: the element it made
                // stays empty.
                let place = match &ptr {
                    PropertyPtr::Value(v) => Some(v.clone()),
                    PropertyPtr::Error => Some(Value::Null),
                    PropertyPtr::Fallback => None,
                };
                if let Some(place) = place {
                    let place = Value::Reference(PhpRef::new(place));
                    if matches!(ptr, PropertyPtr::Value(_)) {
                        Sxe::keep_place(&st, place.clone());
                    }
                    return Ok(Some(place));
                }
            }
            match ptr {
                PropertyPtr::Value(v) => return Ok(Some(as_ref_if(ctx, v))),
                PropertyPtr::Error => return Ok(Some(Value::Null)),
                PropertyPtr::Fallback
                    if matches!(ctx, PropCtx::ReadWrite | PropCtx::Compound | PropCtx::Unset) =>
                {
                    FetchMode::Read
                }
                PropertyPtr::Fallback => FetchMode::Write,
            }
        }
    };
    let v = direct(vm, |h| Sxe::read_property(&st, h, name, mode))?;
    Ok(Some(as_ref_if(ctx, v)))
}

/// `&$sxe->p`: the VM binds a reference only when the handler answers
/// with one (PHP references the temporary element zval).
fn as_ref_if(ctx: PropCtx, v: Value) -> Value {
    if v.is_reference() || ctx != PropCtx::Ref {
        v
    } else {
        Value::Reference(PhpRef::new(v))
    }
}

fn write_property(vm: &mut Vm, o: &Obj, name: &ZStr, v: &Value) -> VmResult<bool> {
    let Some(st) = sxe_of(o) else {
        return Ok(false);
    };
    let v = v.deref();
    if st.node().is_none() && !name.is_empty() && is_complex_write_value(&v) {
        return Err(uninitialized_complex_write(vm, &v));
    }
    direct(vm, |h| Sxe::write_property(&st, h, name, &v))?;
    Ok(true)
}

/// A value `sxe_prop_dim_write` refuses ("not possible to assign a complex
/// type"): anything but a scalar, null or a `SimpleXMLElement` itself.
fn is_complex_write_value(v: &Value) -> bool {
    match v.kind() {
        Kind::Undef | Kind::Null | Kind::Bool(_) | Kind::Int(_) | Kind::Float(_) | Kind::Str(_) => {
            false
        }
        Kind::Object(o) => o.class_name().as_bytes() != b"SimpleXMLElement",
        _ => true,
    }
}

/// `sxe_prop_dim_write` on an object whose constructor never ran (a
/// stream wrapper instance getting its `context`, GH-12929): `GET_NODE`
/// throws "not properly initialized" and carries on, so the complex value
/// also raises its `TypeError`, chained onto the first error.
#[cold]
fn uninitialized_complex_write(vm: &mut Vm, v: &Value) -> Throw {
    let first = vm.throw("Error", "SimpleXMLElement is not properly initialized");
    let second = vm.throw(
        "TypeError",
        &format!(
            "It's not possible to assign a complex type to properties, {} given",
            v.value_name()
        ),
    );
    if let (Throw::Exception(prev), Throw::Exception(exc)) = (&first, &second) {
        vm.chain_exception(exc, prev);
    }
    second
}

fn check_kind(check_empty: bool) -> CheckKind {
    if check_empty {
        CheckKind::NotEmpty
    } else {
        CheckKind::Isset
    }
}

fn has_property(vm: &mut Vm, o: &Obj, name: &ZStr, check_empty: bool) -> VmResult<Option<bool>> {
    let Some(st) = sxe_of(o) else {
        return Ok(None);
    };
    let kind = if vm.property_context() == PropCtx::Exists {
        CheckKind::Exists
    } else {
        check_kind(check_empty)
    };
    direct(vm, |h| Sxe::has_property(&st, h, name, kind)).map(Some)
}

fn unset_property(vm: &mut Vm, o: &Obj, name: &ZStr) -> VmResult<bool> {
    let Some(st) = sxe_of(o) else {
        return Ok(false);
    };
    direct(vm, |h| Sxe::unset_property(&st, h, name))?;
    Ok(true)
}

fn read_dimension(vm: &mut Vm, o: &Obj, k: &Value) -> VmResult<Option<Value>> {
    let Some(st) = sxe_of(o) else {
        return Ok(None);
    };
    // Compound assignments on a dimension (`$sxe['a'] += 1`) read it with
    // `BP_VAR_R` before writing (`zend_binary_assign_op_obj_dim`).
    let ctx = vm.dimension_context();
    let mode = match ctx {
        DimensionCtx::Read | DimensionCtx::Unset | DimensionCtx::ReadWrite => FetchMode::Read,
        DimensionCtx::Is => FetchMode::IsSet,
        DimensionCtx::Write | DimensionCtx::Append | DimensionCtx::AppendRw => FetchMode::Write,
    };
    let key = k.deref();
    let offset = (!matches!(ctx, DimensionCtx::Append | DimensionCtx::AppendRw)).then_some(&key);
    let v = direct(vm, |h| Sxe::read_dimension(&st, h, offset, mode))?;
    if mode == FetchMode::Write && !matches!(v.kind(), Kind::Object(_) | Kind::Reference(_)) {
        // `zend_fetch_dimension_address` on an object in a write context.
        vm.raise(
            8,
            &format!(
                "Indirect modification of overloaded element of {} has no effect",
                php_vm::object::display_name(&o.class_name())
            ),
        )?;
    }
    Ok(Some(v))
}

fn write_dimension(vm: &mut Vm, o: &Obj, k: Option<&Value>, v: &Value) -> VmResult<bool> {
    let Some(st) = sxe_of(o) else {
        return Ok(false);
    };
    let key = k.map(Value::deref);
    direct(vm, |h| {
        Sxe::write_dimension(&st, h, key.as_ref(), &v.deref())
    })?;
    Ok(true)
}

fn has_dimension(vm: &mut Vm, o: &Obj, k: &Value, check_empty: bool) -> VmResult<Option<bool>> {
    let Some(st) = sxe_of(o) else {
        return Ok(None);
    };
    let kind = check_kind(check_empty);
    let key = k.deref();
    direct(vm, |h| Sxe::has_dimension(&st, h, &key, kind)).map(Some)
}

fn unset_dimension(vm: &mut Vm, o: &Obj, k: &Value) -> VmResult<bool> {
    let Some(st) = sxe_of(o) else {
        return Ok(false);
    };
    let key = k.deref();
    direct(vm, |h| Sxe::unset_dimension(&st, h, &key))?;
    Ok(true)
}

/// `foreach` over a `SimpleXMLElement` (`php_sxe_iterator`).
struct SxeIter {
    sxe: SxeRef,
}

impl NativeIterator for SxeIter {
    fn rewind(&mut self, vm: &mut Vm) -> VmResult<()> {
        direct(vm, |h| Sxe::rewind(&self.sxe, h))
    }

    fn valid(&mut self, _vm: &mut Vm) -> VmResult<bool> {
        Ok(Sxe::valid(&self.sxe))
    }

    fn current(&mut self, _vm: &mut Vm) -> VmResult<Value> {
        Ok(Sxe::iter_current(&self.sxe).unwrap_or(Value::Null))
    }

    fn key(&mut self, vm: &mut Vm) -> VmResult<Value> {
        Ok(Sxe::iter_key(&self.sxe, &mut VmHost::new(vm)))
    }

    fn next(&mut self, vm: &mut Vm) -> VmResult<()> {
        direct(vm, |h| Sxe::next(&self.sxe, h))
    }
}

fn get_iterator(vm: &mut Vm, o: &Obj, by_ref: bool) -> VmResult<Box<dyn NativeIterator>> {
    direct(vm, |_| Sxe::get_iterator(by_ref))?;
    let Some(sxe) = sxe_of(o) else {
        return Err(vm.throw("Error", "SimpleXMLElement is not properly initialized"));
    };
    Ok(Box::new(SxeIter { sxe }))
}

/// `f` of the object's state.
fn quick(o: &Obj, f: impl FnOnce(&SxeRef) -> Option<Value>) -> Option<Value> {
    f(&sxe_of(o)?)
}

/// The methods answered from the object alone, without a call
/// ([`php_vm::ext::QuickMethodFn`]). They read the tree and never call
/// back. `None`, and so the method's own handler, for an object without a
/// node (the exception and its trace) and an iterator without a current
/// element; a class that overrides the method does not ask, nor does the
/// VM while calls are observed.
pub fn quick_method(class: &[u8], method: &[u8]) -> Option<QuickMethodFn> {
    if class != b"SimpleXMLElement" {
        return None;
    }
    Some(match method {
        b"__toString" => |o| quick(o, |s| Sxe::text(s).map(Value::Str)),
        b"getName" => |o| quick(o, |s| Sxe::get_name(s).ok().map(Value::Str)),
        b"count" => |o| quick(o, |s| Sxe::count(s).ok().map(Value::Int)),
        b"valid" => |o| quick(o, |s| Some(Value::Bool(Sxe::valid(s)))),
        b"current" => |o| quick(o, Sxe::iter_current),
        b"getChildren" => |o| quick(o, |s| Some(Sxe::get_children(s))),
        _ => return None,
    })
}
