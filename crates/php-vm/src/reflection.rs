// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! The Reflection API (`ext/reflection/php_reflection.c`).
//!
//! Every reflection object keeps its target in a [`Refl`] value stored as
//! the object's internal state (`intern->ptr` in php-src). The classes are
//! split over submodules:
//!
//! * [`class`] — `ReflectionClass`, `ReflectionObject`, `ReflectionEnum`
//! * [`function`] — `ReflectionFunctionAbstract`, `ReflectionFunction`,
//!   `ReflectionMethod`
//! * [`param`] — `ReflectionParameter`
//! * [`types`] — `ReflectionType` and its subclasses
//! * [`property`] — `ReflectionProperty`
//! * [`constant`] — `ReflectionClassConstant`, enum cases,
//!   `ReflectionConstant`
//! * [`attribute`] — `ReflectionAttribute`
//! * [`misc`] — `Reflection`, `ReflectionGenerator`, `ReflectionFiber`,
//!   `ReflectionReference`, `ReflectionExtension`,
//!   `ReflectionZendExtension`, `PropertyHookType`
//! * [`lazy`] — lazy objects (`newLazyGhost()` & co)
//! * [`export`] — the `__toString()` renderers
//! * [`order`] — php-src hash table orders of class members

// Builtin handlers all share the `BuiltinFn` signature (`vm`, `a`), and
// some never fail; the class tables use `ZStr` keys like the rest of the VM.
#![allow(
    clippy::many_single_char_names,
    clippy::unnecessary_wraps,
    clippy::mutable_key_type,
    clippy::single_match_else,
    clippy::type_complexity,
    clippy::too_many_lines,
    clippy::option_option,
    clippy::needless_pass_by_value,
    clippy::match_same_arms,
    clippy::collapsible_match
)]

mod attribute;
pub(crate) mod class;
mod constant;
mod export;
pub(crate) mod function;
pub(crate) mod lazy;
pub(crate) mod misc;
mod order;
mod param;
mod property;
mod source;
mod types;

use crate::class::{AttributeInfo, Class, ClassConst};
use crate::closure::ClosureData;
use crate::func::{flags, Args, Builtin, Func, Method};
use crate::object;
use crate::opcode::ParamInfo;
use crate::types::TypeDecl;
use crate::vm::{Throw, Vm, VmResult};
use php_runtime::Owned;
use php_runtime::{Obj, PhpRef, Value, ZStr};
use std::rc::Rc;

pub(crate) use misc::record_module;

const PUB: u32 = flags::PUBLIC;
const STAT: u32 = flags::PUBLIC | flags::STATIC;
const PRIV: u32 = flags::PRIVATE;
const RO: u32 = flags::PUBLIC | flags::READONLY;

/// `Attribute::TARGET_*`.
pub(crate) mod target {
    pub const CLASS: i64 = 1;
    pub const FUNCTION: i64 = 2;
    pub const METHOD: i64 = 4;
    pub const PROPERTY: i64 = 8;
    pub const CLASS_CONSTANT: i64 = 16;
    pub const PARAMETER: i64 = 32;
    pub const CONSTANT: i64 = 64;
    pub const ALL: i64 = 127;
    pub const IS_REPEATABLE: i64 = 128;
}

/// php-src `ZEND_ACC_*` values as exposed by `getModifiers()`.
pub(crate) mod acc {
    pub const PUBLIC: i64 = 1;
    pub const PROTECTED: i64 = 2;
    pub const PRIVATE: i64 = 4;
    pub const STATIC: i64 = 16;
    pub const FINAL: i64 = 32;
    pub const ABSTRACT: i64 = 64;
    pub const READONLY: i64 = 128;
    pub const VIRTUAL: i64 = 512;
    pub const PROTECTED_SET: i64 = 2048;
    pub const PRIVATE_SET: i64 = 4096;
    pub const DEPRECATED: i64 = 2048;
    pub const EXPLICIT_ABSTRACT_CLASS: i64 = 64;
    pub const READONLY_CLASS: i64 = 65536;
}

/// What a [`FnRef`] reflects. A method is held by its entry alone, which
/// holds the function: a handle on the function as well was one more count
/// to write, up and down, in a function that is mostly never called
/// (`getMethods()` reflects each method of a class).
#[derive(Clone)]
pub(crate) enum Reflected {
    /// A function or closure.
    Function(Func),
    /// A method entry (its name may be a trait alias).
    Method(Rc<Method>),
}

/// A reflected function or method (`zend_function` + `intern->ce` +
/// `intern->obj`).
#[derive(Clone)]
pub(crate) struct FnRef {
    /// The function or method ([`FnRef::func`], [`FnRef::entry`]).
    pub what: Reflected,
    /// The reflected class (`intern->ce`) for methods.
    pub class: Option<Rc<Class>>,
    /// The closure object (`intern->obj`).
    pub closure: Option<Obj>,
}

impl FnRef {
    /// The function body.
    #[inline]
    pub fn func(&self) -> &Func {
        match &self.what {
            Reflected::Function(f) => f,
            Reflected::Method(m) => &m.func,
        }
    }

    /// The method entry, for methods.
    #[inline]
    pub fn entry(&self) -> Option<&Rc<Method>> {
        match &self.what {
            Reflected::Function(_) => None,
            Reflected::Method(m) => Some(m),
        }
    }

    /// A plain function.
    pub fn function(func: Func) -> Self {
        FnRef {
            what: Reflected::Function(func),
            class: None,
            closure: None,
        }
    }

    /// A method of `class`.
    pub fn method(m: &Rc<Method>, class: &Rc<Class>) -> Self {
        FnRef {
            what: Reflected::Method(m.clone()),
            class: Some(class.clone()),
            closure: None,
        }
    }

    /// The function of closure object `c` (with data `d`).
    pub fn of_closure(c: &Obj, d: &ClosureData) -> Self {
        FnRef {
            what: Reflected::Function(Self::closure_func(d)),
            class: None,
            closure: Some(c.clone()),
        }
    }

    /// `zend_get_closure_invoke_method`: the method `__invoke` of `Closure`
    /// (`class`) for a closure with data `d`, whose parameters it shows.
    /// `closure`: the object, where the reflection object keeps it.
    pub fn invoke_of_closure(class: &Rc<Class>, d: &ClosureData, closure: Option<&Obj>) -> Self {
        FnRef {
            what: Reflected::Method(Rc::new(Method {
                name: ZStr::from("__invoke"),
                func: Self::closure_func(d),
                flags: flags::PUBLIC,
                scope: Rc::downgrade(class),
                proto_scope: Rc::downgrade(class),
            })),
            class: Some(class.clone()),
            closure: closure.cloned(),
        }
    }

    /// What a closure with data `d` reflects as: its function. A fake
    /// closure of a `__call`/`__callStatic` trampoline reflects as the
    /// internal function of `zend_closure_from_frame`: named after the
    /// called method, with `zend_call_trampoline_arginfo`
    /// (`mixed ...$arguments`), or none by `Closure::fromCallable()`.
    fn closure_func(d: &ClosureData) -> Func {
        match &d.magic_name {
            Some(name) => {
                let arguments = ParamInfo {
                    name: ZStr::from("arguments"),
                    by_ref: false,
                    variadic: true,
                    ty: Some(TypeDecl::mixed()),
                    has_default: false,
                    default_text: None,
                    promote: crate::opcode::NAMED_VARIADIC,
                    sensitive: false,
                    default_expr: None,
                    doc_comment: None,
                    attributes: crate::few::Few::new(),
                };
                let (params, shown) = if d.from_callable {
                    (Vec::new(), 0)
                } else {
                    (vec![arguments], flags::VARIADIC | flags::RETURN_REF)
                };
                Func::Builtin(Rc::new(Builtin::new(
                    name.clone(),
                    crate::func::Signature {
                        params,
                        defaults: Vec::new(),
                        required: 0,
                        return_type: None,
                    },
                    flags::PUBLIC
                        | flags::NO_MODULE
                        | (flags::VARIADIC & shown)
                        | (d.func.flags() & (flags::STATIC | flags::DEPRECATED | shown)),
                    reflected_trampoline,
                )))
            }
            None => d.func.clone(),
        }
    }

    /// `Closure::__invoke`, which calls the closure it is called on
    /// (`ZEND_ACC_CALL_VIA_HANDLER`).
    pub fn is_closure_invoke(&self) -> bool {
        self.entry().is_some_and(|m| {
            m.name.as_bytes() == b"__invoke"
                && m.scope
                    .upgrade()
                    .is_some_and(|c| c.lc_name.as_bytes() == b"closure")
        })
    }

    /// `Closure::__invoke` of a closure object: an internal trampoline
    /// with the closure's (userland) arginfo (`ZEND_ACC_USER_ARG_INFO`).
    pub fn is_trampoline(&self) -> bool {
        self.func().is_user() && self.is_closure_invoke()
    }

    /// Whether this is user code (`ZEND_USER_FUNCTION`).
    pub fn is_user(&self) -> bool {
        self.func().is_user() && !self.is_trampoline()
    }

    /// The function name (`common.function_name`).
    pub fn name(&self) -> ZStr {
        match self.entry() {
            Some(m) => m.name.clone(),
            None => self.func().name().clone(),
        }
    }

    /// The function flags, with method modifiers.
    pub fn flags(&self) -> u32 {
        match self.entry() {
            Some(m) => {
                m.flags
                    | (self.func().flags()
                        & !(flags::VISIBILITY | flags::STATIC | flags::FINAL | flags::ABSTRACT))
            }
            None => self.func().flags(),
        }
    }

    /// The declaring class (`common.scope`).
    pub fn scope(&self, vm: &Vm) -> Option<Rc<Class>> {
        if let Some(m) = self.entry() {
            return Some(m.scope());
        }
        if let Some(c) = &self.closure {
            // (Read in place, as every one-field read of a closure here.)
            if let Some(scope) = object::internal::<ClosureData, _>(c, |d| d.scope.clone()) {
                return scope;
            }
        }
        if let Func::User(u) = self.func() {
            if let Some(cn) = &u.class_name {
                return vm.find_class(cn.as_bytes());
            }
        }
        None
    }
}

/// The handler of a reflected `__call` trampoline: calls go through the
/// closure object (`FnRef::closure`), never here.
fn reflected_trampoline(_: &mut Vm, _: &mut Args) -> VmResult<Value> {
    Ok(Value::Null)
}

/// A reflected property (`property_reference`).
#[derive(Clone)]
pub(crate) struct PropRef {
    /// The reflected class (`intern->ce`).
    pub class: Rc<Class>,
    /// The (unmangled) property name.
    pub name: ZStr,
    /// The declaration; `None` for dynamic properties.
    pub meta: Option<Rc<order::PropMeta>>,
}

/// A reflected attribute (`attribute_reference`).
#[derive(Clone)]
pub(crate) struct AttrRef {
    /// The attribute.
    pub info: AttributeInfo,
    /// `Attribute::TARGET_*` of the declaration.
    pub target: i64,
    /// Whether the attribute is repeated on the declaration.
    pub repeated: bool,
    /// Scope for evaluating the arguments.
    pub scope: Option<Rc<Class>>,
    /// The file declaring the attribute.
    pub file: Option<ZStr>,
    /// Whether the declaration is a property hook
    /// (`CG(context).active_property_info_name` for validators).
    pub hook: bool,
}

/// A reflected global constant (`ReflectionConstant`).
#[derive(Clone)]
pub(crate) struct ConstRef {
    /// The constant table's key (namespace part lowercased for a
    /// `define()`d constant), which the side tables are keyed by.
    pub name: ZStr,
    /// The name as given to `define()` or `const` (`zend_constant.name`),
    /// which `getName()` and the other name accessors report.
    pub shown: ZStr,
    /// Its value.
    pub value: Value,
}

/// Internal state of reflection objects.
#[derive(Clone)]
pub(crate) enum Refl {
    /// `ReflectionClass` (with the object for `ReflectionObject`).
    Class { cls: Rc<Class>, obj: Option<Obj> },
    /// `ReflectionFunction` / `ReflectionMethod`.
    Function(FnRef),
    /// `ReflectionParameter`.
    Param { f: FnRef, idx: usize },
    /// `ReflectionProperty`.
    Prop(PropRef),
    /// `ReflectionClassConstant` / enum cases.
    Const { class: Rc<Class>, c: Rc<ClassConst> },
    /// `ReflectionType` subclasses.
    Type {
        ty: types::TypeState,
        scope: Option<Rc<Class>>,
        legacy: bool,
    },
    /// `ReflectionAttribute`.
    Attr(Rc<AttrRef>),
    /// `ReflectionExtension` / `ReflectionZendExtension`.
    Extension(ZStr),
    /// `ReflectionGenerator` (with the generator's function, captured at
    /// construction so that it survives termination).
    Generator(Obj, Option<FnRef>),
    /// `ReflectionFiber`.
    Fiber(Obj),
    /// `ReflectionReference`.
    Reference(PhpRef),
    /// `ReflectionConstant`.
    Constant(ConstRef),
}

impl Refl {
    /// Whether the state holds an object (`intern->obj`), the one thing its
    /// `get_gc` reports ([`crate::gc::traverse`]).
    #[inline]
    pub(crate) fn holds_object(&self) -> bool {
        match self {
            Refl::Class { obj, .. } => obj.is_some(),
            Refl::Function(f) | Refl::Param { f, .. } => f.closure.is_some(),
            Refl::Generator(..) | Refl::Fiber(_) => true,
            Refl::Prop(_)
            | Refl::Const { .. }
            | Refl::Type { .. }
            | Refl::Attr(_)
            | Refl::Extension(_)
            | Refl::Reference(_)
            | Refl::Constant(_) => false,
        }
    }
}

/// The reflection state of an object, if initialized.
/// The array a reflection getter returns: php-src's shared empty array
/// (`RETURN_EMPTY_ARRAY`) when there is nothing to list, else `t`.
pub(crate) fn listed(t: php_runtime::HashTable) -> php_runtime::ZArray {
    if t.is_empty() {
        php_runtime::ZArray::new()
    } else {
        php_runtime::ZArray::from_table(t)
    }
}

pub(crate) fn refl(o: &Obj) -> Option<Refl> {
    object::internal::<Refl, _>(o, |r| r.clone())
}

/// `GET_REFLECTION_OBJECT()`.
pub(crate) fn this_refl(vm: &mut Vm, a: &Args) -> VmResult<Refl> {
    let Some(o) = a.this.as_ref() else {
        return Err(vm.make_throw(
            "Error",
            "Internal error: Failed to retrieve the reflection object",
        ));
    };
    match refl(o) {
        Some(r) => Ok(r),
        None => Err(vm.make_throw(
            "Error",
            "Internal error: Failed to retrieve the reflection object",
        )),
    }
}

/// [`this_refl`] of a function's or method's reflection, read in place:
/// `f` gets the object's state borrowed, where [`refl`] copies its handles
/// (four reference counts up and down again for each getter's call). `f`
/// must not reach the VM (the state stays borrowed while it runs).
pub(crate) fn with_this_fn<R>(vm: &mut Vm, a: &Args, f: impl FnOnce(&FnRef) -> R) -> VmResult<R> {
    let got = a.this.as_ref().and_then(|o| {
        object::internal::<Refl, _>(o, |r| match r {
            Refl::Function(func) => Some(f(func)),
            _ => None,
        })
        .flatten()
    });
    got.ok_or_else(|| {
        vm.make_throw(
            "Error",
            "Internal error: Failed to retrieve the reflection object",
        )
    })
}

/// [`with_this_fn`] of any reflection object: `f` gives `None` for one
/// of another kind than it reads (the error of [`this_refl`]).
pub(crate) fn with_this_refl<R>(
    vm: &mut Vm,
    a: &Args,
    f: impl FnOnce(&Refl) -> Option<R>,
) -> VmResult<R> {
    let got = a
        .this
        .as_ref()
        .and_then(|o| object::internal::<Refl, _>(o, |r| f(r)).flatten());
    got.ok_or_else(|| {
        vm.make_throw(
            "Error",
            "Internal error: Failed to retrieve the reflection object",
        )
    })
}

/// A string value.
pub(crate) fn zs(s: &str) -> Value {
    Value::Str(ZStr::from(s))
}

/// The part of a name after the last backslash.
pub(crate) fn short_name(n: &ZStr) -> ZStr {
    match n.as_bytes().iter().rposition(|&c| c == b'\\') {
        Some(p) => ZStr::from(&n.as_bytes()[p + 1..]),
        None => n.clone(),
    }
}

/// The namespace part of a name.
pub(crate) fn ns_name(n: &ZStr) -> ZStr {
    match n.as_bytes().iter().rposition(|&c| c == b'\\') {
        Some(p) => ZStr::from(&n.as_bytes()[..p]),
        None => ZStr::empty(),
    }
}

/// Whether a name is namespaced.
pub(crate) fn in_ns(n: &ZStr) -> bool {
    n.as_bytes().contains(&b'\\')
}

/// The class name as PHP prints it (anonymous class names are cut at NUL).
pub(crate) fn dn(n: &ZStr) -> String {
    object::display_name(n).to_string_lossy()
}

/// Writes the `$name` / `$class` properties of a reflection object.
pub(crate) fn set_name_props(o: &Obj, name: Option<&ZStr>, class: Option<&ZStr>) {
    let cls = object::class_of(o);
    let (name_slot, class_slot) = name_slots(cls);
    let d = object::data(o);
    let Ok(mut slots) = d.slots.try_borrow_mut() else {
        return;
    };
    if let (Some(n), Some(i)) = (name, name_slot) {
        if let Some(s) = slots.get_mut(i as usize) {
            *s = Value::Str(n.clone());
        }
    }
    if let (Some(c), Some(i)) = (class, class_slot) {
        if let Some(s) = slots.get_mut(i as usize) {
            *s = Value::Str(c.clone());
        }
    }
}

thread_local! {
    /// The slots of `$name` and `$class` of the reflection classes
    /// [`set_name_props`] filled last (each reflection object made looked
    /// both up by name), by the class's address, which [`NAME_SLOTS_PINS`]
    /// keeps from being another class's.
    static NAME_SLOTS: [std::cell::Cell<(usize, NameSlots)>; 4] =
        const { [const { std::cell::Cell::new((0, (None, None))) }; 4] };
    /// The classes of [`NAME_SLOTS`]' entries, held weakly.
    static NAME_SLOTS_PINS: std::cell::RefCell<[std::rc::Weak<Class>; 4]> =
        std::cell::RefCell::new(std::array::from_fn(|_| std::rc::Weak::new()));
    static NAME_SLOTS_NEXT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The slots of a reflection class's `$name` and `$class`.
type NameSlots = (Option<u32>, Option<u32>);

/// The slots of `cls`'s `$name` and `$class` properties ([`NAME_SLOTS`]).
#[inline]
fn name_slots(cls: &Rc<Class>) -> NameSlots {
    let addr = Rc::as_ptr(cls) as usize;
    let hit = NAME_SLOTS.with(|c| {
        c.iter()
            .map(std::cell::Cell::get)
            .find(|(a, _)| *a == addr)
            .map(|(_, slots)| slots)
    });
    match hit {
        Some(slots) => slots,
        None => name_slots_by_name(cls),
    }
}

/// [`name_slots`] looked up in the class and noted.
#[cold]
#[inline(never)]
fn name_slots_by_name(cls: &Rc<Class>) -> NameSlots {
    let n = cls.prop_map.get(b"name".as_slice()).map(|pi| pi.slot);
    let k = cls.prop_map.get(b"class".as_slice()).map(|pi| pi.slot);
    let i = NAME_SLOTS_NEXT.with(|x| {
        let i = x.get();
        x.set((i + 1) % 4);
        i
    });
    // (The entry and its pin change together.)
    NAME_SLOTS_PINS.with(|p| p.borrow_mut()[i] = Rc::downgrade(cls));
    NAME_SLOTS.with(|c| c[i].set((Rc::as_ptr(cls) as usize, (n, k))));
    (n, k)
}

/// The object a builtin was called on.
pub(crate) fn this(a: &Args) -> Obj {
    a.this_obj()
}

/// A `ReflectionException`.
pub(crate) fn rexc(vm: &mut Vm, msg: &str) -> Throw {
    vm.make_throw("ReflectionException", msg)
}

/// Creates a reflection object of class `class` with state `r`.
pub(crate) fn new_refl(
    vm: &mut Vm,
    class: &'static str,
    r: Refl,
    name: Option<&ZStr>,
    cname: Option<&ZStr>,
) -> VmResult<Value> {
    let cls = refl_class(vm, class)?;
    new_refl_of(vm, &cls, r, name, cname)
}

/// Gives the native methods `(lowercase name, getter)` of `cls` their
/// [`GetterFn`](crate::func::GetterFn)s (see [`crate::func::Builtin::getter`]).
pub(crate) fn set_getters(cls: &Rc<Class>, list: &[(&str, crate::func::GetterFn)]) {
    for (lc, g) in list {
        if let Some(m) = cls.methods.get(&ZStr::from(*lc)) {
            if let Func::Builtin(b) = &m.func {
                debug_assert!(b.flags & crate::func::flags::PURE != 0);
                b.set_getter(*g);
            }
        }
    }
}

/// The reflection class named `class`, for [`new_refl_of`].
pub(crate) fn refl_class(vm: &mut Vm, class: &'static str) -> VmResult<Rc<Class>> {
    // The internal reflection classes, looked up once per VM
    // (`Vm::refl_classes`: every reflection object a loop made looked its
    // class up by name, ~750,000 lookups in a framework application's unit
    // tests). A user class (a subclass of one) is looked up every time.
    // Each caller's literal is found by its address, read from the list
    // alone; one not seen before is looked up by name, then listed.
    let at = class.as_ptr();
    if let Some((_, c)) = vm
        .refl_classes
        .iter()
        .find(|(n, _)| n.as_ptr() == at && n.len() == class.len())
    {
        return Ok(Rc::clone(c));
    }
    let c = vm
        .find_class(class.as_bytes())
        .ok_or_else(|| vm.make_throw("Error", &format!("Class \"{class}\" not found")))?;
    if c.decl.is_none() && vm.refl_classes.len() < 32 {
        vm.refl_classes.push((class, Rc::clone(&c)));
    }
    Ok(c)
}

/// [`new_refl`] of a class already looked up (a loop creating many).
pub(crate) fn new_refl_of(
    vm: &mut Vm,
    cls: &Rc<Class>,
    r: Refl,
    name: Option<&ZStr>,
    cname: Option<&ZStr>,
) -> VmResult<Value> {
    // The object, its state and its name properties in one go, when the
    // class's defaults are evaluated and nothing else happens at its
    // creation (every builtin reflection class after its first instance).
    let (dptr, dlen, _) = cls.defaults_raw();
    if !dptr.is_null()
        && cls.flags & crate::class::cflags::NATIVE_STATE != 0
        && cls.internal != crate::class::InternalKind::Throwable
        && cls.hooks.as_ref().is_none_or(|h| h.create.is_none())
    {
        // SAFETY: `defaults_raw` mirrors the class's defaults, live for the
        // request (as in `Vm::instantiate_unchecked`).
        let d = unsafe { std::slice::from_raw_parts(dptr, dlen) };
        let (name_slot, class_slot) = name_slots(cls);
        let names = [name.zip(name_slot), cname.zip(class_slot)].map(|p| p.map(|(n, i)| (i, n)));
        let o = object::new_with_state(cls.clone(), d, Box::new(r), names);
        return Ok(Value::Object(o));
    }
    let o = vm.instantiate_unchecked(cls)?;
    set_name_props(&o, name, cname);
    object::set_internal(&o, r);
    Ok(Value::Object(o))
}

/// `zend_reflection_class_factory`.
pub(crate) fn class_value(vm: &mut Vm, c: &Rc<Class>) -> VmResult<Value> {
    let cn = if c.is_enum() {
        "ReflectionEnum"
    } else {
        "ReflectionClass"
    };
    new_refl(
        vm,
        cn,
        Refl::Class {
            cls: c.clone(),
            obj: None,
        },
        Some(&c.name),
        None,
    )
}

/// `reflection_method_factory`.
pub(crate) fn method_value(vm: &mut Vm, m: &Rc<Method>, class: &Rc<Class>) -> VmResult<Value> {
    let refl = refl_class(vm, "ReflectionMethod")?;
    method_value_of(vm, &refl, m, class)
}

/// [`method_value`] with the `ReflectionMethod` class looked up.
pub(crate) fn method_value_of(
    vm: &mut Vm,
    refl: &Rc<Class>,
    m: &Rc<Method>,
    class: &Rc<Class>,
) -> VmResult<Value> {
    let scope = m.scope();
    new_refl_of(
        vm,
        refl,
        Refl::Function(FnRef::method(m, class)),
        Some(&m.name),
        Some(&scope.name),
    )
}

/// `reflection_function_factory`.
pub(crate) fn function_value(vm: &mut Vm, f: FnRef) -> VmResult<Value> {
    let n = f.name();
    new_refl(vm, "ReflectionFunction", Refl::Function(f), Some(&n), None)
}

/// Extracts a string argument (already coerced by the stub signature).
pub(crate) fn str_arg(a: &Args, n: usize) -> ZStr {
    match a.at(n).into_owned() {
        Owned::Str(s) => s,
        Owned::Int(i) => ZStr::from(i.to_string()),
        _ => ZStr::empty(),
    }
}

/// Runs `f` with the class scope of the calling user frame replaced by
/// `scope` (`EG(fake_scope)`).
pub(crate) fn with_scope<T>(
    vm: &mut Vm,
    scope: Option<Rc<Class>>,
    f: impl FnOnce(&mut Vm) -> VmResult<T>,
) -> VmResult<T> {
    let f = match vm.with_zend_fake_scope(scope.clone(), f) {
        Ok(r) => return r,
        Err(f) => f,
    };
    let idx = vm
        .frames
        .iter()
        .rposition(|fr| fr.kind() != crate::vm::FrameKind::Builtin);
    let Some(idx) = idx else {
        return f(vm);
    };
    let saved = std::mem::replace(vm.frames[idx].scope_mut(), scope);
    let r = f(vm);
    if let Some(fr) = vm.frames.get_mut(idx) {
        *fr.scope_mut() = saved;
    }
    r
}

/// Registers the Reflection classes (in php-src `MINIT` order).
pub(crate) fn register(vm: &mut Vm) {
    misc::register_base(vm);
    function::register_abstract(vm);
    function::register_function(vm);
    misc::register_generator(vm);
    param::register(vm);
    types::register(vm);
    function::register_method(vm);
    class::register(vm);
    property::register(vm);
    constant::register_class_constant(vm);
    misc::register_extension(vm);
    misc::register_reference(vm);
    attribute::register(vm);
    class::register_enum(vm);
    constant::register_cases(vm);
    misc::register_fiber(vm);
    constant::register_constant(vm);
    misc::register_hook_type(vm);
}
