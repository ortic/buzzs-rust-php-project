// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! The `HashContext` class: native state, object handlers and methods.

use php_hash::{HashContext, StateElem, StateValue};
use php_runtime::{ArrayKey, Obj, Value, ZArray, ZStr};
use php_runtime::{Kind, Owned};
use php_vm::ext::{acc, class_flags, Args, ClassBuilder, ClassHooks, ModuleBuilder, VmResult};
use php_vm::object;
use php_vm::Vm;

use crate::throw_error;

/// The class name.
pub(crate) const CLASS: &str = "HashContext";

/// Native state of a `HashContext` object (`php_hashcontext_object`).
///
/// `ctx` is `None` for an object that was never initialised (created by
/// `unserialize()` or reflection); a finalized context keeps its algorithm
/// (for `__debugInfo()`) but [`HashContext::is_finalized`] is set.
#[derive(Debug, Default)]
pub(crate) struct HashObj {
    pub(crate) ctx: Option<HashContext>,
}

fn create(_vm: &mut Vm, o: &Obj) -> VmResult<()> {
    object::set_internal(o, HashObj::default());
    Ok(())
}

/// `php_hashcontext_clone`.
fn clone(vm: &mut Vm, old: &Obj, new: &Obj) -> VmResult<()> {
    let copy = object::internal::<HashObj, _>(old, |h| {
        h.ctx
            .as_ref()
            .filter(|c| !c.is_finalized())
            .and_then(|c| c.try_clone().ok())
    })
    .flatten();
    if let Some(c) = copy {
        object::set_internal(new, HashObj { ctx: Some(c) });
        Ok(())
    } else {
        object::set_internal(new, HashObj::default());
        Err(vm.throw("ValueError", "Cannot clone a finalized HashContext"))
    }
}

/// Wraps a library context in a new `HashContext` object.
pub(crate) fn new_object(vm: &mut Vm, ctx: HashContext) -> VmResult<Value> {
    let Some(cls) = vm.find_class(CLASS.as_bytes()) else {
        return Err(vm.throw("Error", "Class \"HashContext\" not found"));
    };
    let o = vm.new_object(&cls)?;
    object::set_internal(&o, HashObj { ctx: Some(ctx) });
    Ok(Value::Object(o))
}

/// Whether the context of argument `index` is initialised and not finalized.
pub(crate) fn is_live(args: &Args, index: usize) -> bool {
    let Owned::Object(obj) = args.at(index).into_owned() else {
        return false;
    };
    object::internal::<HashObj, _>(&obj, |state| {
        state.ctx.as_ref().is_some_and(|c| !c.is_finalized())
    })
    .unwrap_or(false)
}

/// Runs `op` on the live (initialised, non-finalized) context of argument
/// `index`, or throws `PHP_HASHCONTEXT_VERIFY`'s `TypeError`.
pub(crate) fn with_live<R>(
    vm: &mut Vm,
    args: &Args,
    index: usize,
    op: impl FnOnce(&mut HashContext) -> R,
) -> VmResult<R> {
    const INVALID: &str = "must be a valid, non-finalized HashContext";
    let Owned::Object(obj) = args.at(index).into_owned() else {
        return Err(args.type_error(vm, index + 1, INVALID));
    };
    let result = object::internal::<HashObj, _>(&obj, |state| match &mut state.ctx {
        Some(ctx) if !ctx.is_finalized() => Some(op(ctx)),
        _ => None,
    })
    .flatten();
    result.ok_or_else(|| args.type_error(vm, index + 1, INVALID))
}

fn ctor(vm: &mut Vm, _a: &mut Args) -> VmResult<Value> {
    Err(vm.throw("Error", "Illegal call to private/final constructor"))
}

fn state_to_value(v: &StateValue) -> Value {
    match v {
        StateValue::Int(i) => Value::Int(*i),
        StateValue::Bytes(b) => Value::Str(ZStr::from(b.as_slice())),
    }
}

/// The object's own (dynamic) properties, `zend_std_get_properties`.
fn members(o: &Obj) -> ZArray {
    let d = object::data(o);
    let dynamic = d.dynamic.borrow();
    dynamic
        .as_deref()
        .map(|t| ZArray::from_table(t.clone()))
        .unwrap_or_default()
}

/// `HashContext::__serialize()`.
fn serialize(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let o = a.this_obj();
    let r = object::internal::<HashObj, _>(&o, |h| h.ctx.as_ref().map(HashContext::serialize))
        .flatten();
    let s = match r {
        Some(Ok(s)) => s,
        Some(Err(e)) => return Err(throw_error(vm, "HashContext::__serialize", &e)),
        None => {
            return Err(vm.throw(
                "Exception",
                "HashContext for algorithm \"\" cannot be serialized",
            ))
        }
    };
    let state = ZArray::from_values(s.state.iter().map(state_to_value));
    Ok(Value::Array(ZArray::from_values([
        Value::string(s.algo),
        Value::Int(s.options),
        Value::Array(state),
        Value::Int(s.magic),
        Value::Array(members(&o)),
    ])))
}

fn elem(v: &Value) -> StateElem<'_> {
    match v.kind() {
        Kind::Int(i) => StateElem::Int(*i),
        Kind::Str(s) => StateElem::Bytes(s.as_bytes()),
        _ => StateElem::Other,
    }
}

/// `HashContext::__unserialize(array $data)`.
fn unserialize(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let o = a.this_obj();
    let data = a.array(0);
    let initialised =
        object::internal::<HashObj, _>(&o, |h| h.ctx.as_ref().is_some_and(|c| !c.is_finalized()))
            .unwrap_or(false);
    if initialised {
        return Err(vm.throw(
            "Exception",
            "HashContext::__unserialize called on initialized object",
        ));
    }
    let get = |i: i64| data.get_int(i).map(Value::deref);
    let (g0, g1, g2, g3, g4) = (get(0), get(1), get(2), get(3), get(4));
    let (
        Some(Kind::Str(algo)),
        Some(Kind::Int(options)),
        Some(hash),
        Some(Kind::Int(magic)),
        Some(Kind::Array(members)),
    ) = (
        g0.as_ref().map(Value::kind),
        g1.as_ref().map(Value::kind),
        g2.as_ref(),
        g3.as_ref().map(Value::kind),
        g4.as_ref().map(Value::kind),
    )
    else {
        return Err(vm.throw("Exception", "Incomplete or ill-formed serialization data"));
    };
    let result = match hash.kind() {
        Kind::Array(st) => {
            let lookup = |j: usize| {
                i64::try_from(j)
                    .ok()
                    .and_then(|j| st.get(&ArrayKey::Int(j)))
                    .map(elem)
            };
            HashContext::unserialize(algo.as_bytes(), *options, *magic, Some(&lookup))
        }
        _ => HashContext::unserialize(algo.as_bytes(), *options, *magic, None),
    };
    let ctx = match result {
        Ok(c) => c,
        Err(e) => return Err(throw_error(vm, "HashContext::__unserialize", &e)),
    };
    object::set_internal(&o, HashObj { ctx: Some(ctx) });
    for (k, v) in members {
        vm.set_property_raw(&o, &k.to_zstr().to_string_lossy(), v.deref());
    }
    Ok(Value::Null)
}

/// `HashContext::__debugInfo()`.
fn debug_info(_vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let o = a.this_obj();
    let mut out = ZArray::new();
    if let Some(name) =
        object::internal::<HashObj, _>(&o, |h| h.ctx.as_ref().map(HashContext::algo_name)).flatten()
    {
        out.make_mut()
            .insert(ZStr::from("algo"), Value::string(name));
    }
    Ok(Value::Array(out))
}

/// Registers the `HashContext` class.
pub(crate) fn register(m: &mut ModuleBuilder<'_>) {
    ClassBuilder::new(CLASS)
        .flags(class_flags::FINAL)
        .method("__construct()", acc::PRIVATE, ctor)
        .method("__serialize(): array", acc::PUBLIC, serialize)
        .method("__unserialize(array $data): void", acc::PUBLIC, unserialize)
        .method("__debugInfo(): array", acc::PUBLIC, debug_info)
        .hooks(ClassHooks {
            create: Some(create),
            clone: Some(clone),
            ..ClassHooks::default()
        })
        .register(m.vm());
}
