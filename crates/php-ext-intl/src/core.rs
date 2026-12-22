// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! Shared plumbing: the per-object native state, the intl error model
//! (`intl_error_set()` and friends) and argument helpers.

use php_runtime::{Kind, Owned};
use std::any::Any;
use std::cell::{Cell, RefCell};
use std::rc::Rc;

use php_intl::{Error, ErrorState, IntlError, Scope, UErrorCode};
use php_runtime::{Obj, Value, ZStr};
use php_vm::class::Class;
use php_vm::ext::{Args, Throw, VmResult};
use php_vm::object;
use php_vm::vm::FrameKind;
use php_vm::Vm;

/// The native part of every intl object: its `intl_error` slot and the
/// class specific payload (`None` until constructed).
#[derive(Default)]
pub(crate) struct IntlObj {
    /// The object's last error.
    pub err: ErrorState,
    /// The class payload.
    pub data: Data,
}

/// The class payload of an intl object. A time zone, the payload of the
/// factory functions, sits inline: no allocation of its own.
#[derive(Default)]
pub(crate) enum Data {
    /// Not constructed.
    #[default]
    None,
    /// An `IntlTimeZone`'s zone.
    Zone(php_intl::timezone::TimeZone),
    /// Any other payload.
    Boxed(Box<dyn Any>),
}

impl Data {
    /// The payload as `&mut dyn Any`.
    fn as_any_mut(&mut self) -> Option<&mut dyn Any> {
        match self {
            Data::None => None,
            Data::Zone(z) => Some(z),
            Data::Boxed(b) => Some(&mut **b),
        }
    }

    /// The payload as `&dyn Any`.
    fn as_any(&self) -> Option<&dyn Any> {
        match self {
            Data::None => None,
            Data::Zone(z) => Some(z),
            Data::Boxed(b) => Some(&**b),
        }
    }

    /// A payload holding `v`.
    fn new<T: 'static>(v: T) -> Data {
        let mut v = Some(v);
        if let Some(z) =
            (&mut v as &mut dyn Any).downcast_mut::<Option<php_intl::timezone::TimeZone>>()
        {
            if let Some(z) = z.take() {
                return Data::Zone(z);
            }
        }
        match v {
            Some(v) => Data::Boxed(Box::new(v)),
            None => Data::None,
        }
    }

    /// Moves the payload out.
    fn take(&mut self) -> Option<Box<dyn Any>> {
        match std::mem::take(self) {
            Data::None => None,
            Data::Zone(z) => Some(Box::new(z)),
            Data::Boxed(b) => Some(b),
        }
    }
}

impl std::fmt::Debug for IntlObj {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IntlObj")
            .field("err", &self.err)
            .field("constructed", &!matches!(self.data, Data::None))
            .finish()
    }
}

thread_local! {
    /// `INTL_G(g_error)`.
    static GLOBAL: RefCell<ErrorState> = RefCell::new(ErrorState::default());
    /// Set while a constructor runs: php-src forces
    /// `intl.use_exceptions = 1` and `intl.error_level = 0` there.
    static FORCE_THROW: Cell<u32> = const { Cell::new(0) };
}

/// While alive, intl errors throw `IntlException` and never warn (the
/// `__construct` convention of php-src master).
#[derive(Debug)]
pub(crate) struct CtorGuard(());

impl CtorGuard {
    /// Enters constructor mode.
    pub(crate) fn new() -> Self {
        FORCE_THROW.with(|c| c.set(c.get() + 1));
        CtorGuard(())
    }
}

impl Drop for CtorGuard {
    fn drop(&mut self) {
        FORCE_THROW.with(|c| c.set(c.get().saturating_sub(1)));
    }
}

/// Runs `f` in constructor mode (see [`CtorGuard`]).
pub(crate) fn in_ctor<R>(f: impl FnOnce() -> R) -> R {
    let _g = CtorGuard::new();
    f()
}

/// The classes the factory functions instantiate, resolved once at
/// registration (built-in classes live as long as the class table).
const CACHED_CLASSES: [&str; 3] = ["IntlTimeZone", "IntlCalendar", "IntlGregorianCalendar"];

thread_local! {
    static CLASS_CACHE: RefCell<[Option<Rc<Class>>; 3]> = const { RefCell::new([None, None, None]) };
}

/// Resolves [`CACHED_CLASSES`].
pub(crate) fn cache_classes(vm: &Vm) {
    let found = CACHED_CLASSES.map(|n| vm.find_class(n.as_bytes()));
    CLASS_CACHE.with(|c| *c.borrow_mut() = found);
}

/// Resolves `IntlTimeZone` from the class cache (or VM class table).
pub(crate) fn timezone_class(vm: &Vm) -> Option<Rc<Class>> {
    if let Some(c) = CLASS_CACHE.with(|c| c.borrow()[0].clone()) {
        return Some(c);
    }
    vm.find_class(b"IntlTimeZone")
}

/// Allocates an `IntlTimeZone` object holding `tz` in a single allocation
/// (`NativeBlock<IntlObj>`, matching php-src's `zend_object_alloc(sizeof(TimeZone_object), ce)`).
/// `Data::Zone` holds no PHP values, so GC traversal is skipped (`has_gc = false`).
pub(crate) fn new_timezone_object(vm: &Vm, tz: php_intl::timezone::TimeZone) -> Option<Obj> {
    let cls = timezone_class(vm)?;
    Some(object::new_native_object(
        cls,
        IntlObj {
            err: ErrorState::default(),
            data: Data::Zone(tz),
        },
        false,
    ))
}

/// Looks up an intl class and instantiates it without its constructor.
pub(crate) fn instantiate(vm: &mut Vm, class: &str) -> VmResult<Obj> {
    let cached = CACHED_CLASSES
        .iter()
        .position(|&n| n == class)
        .and_then(|i| CLASS_CACHE.with(|c| c.borrow()[i].clone()));
    let cls = if let Some(c) = cached {
        c
    } else {
        let Some(c) = vm.find_class(class.as_bytes()) else {
            return Err(vm.throw("Error", &format!("Class \"{class}\" not found")));
        };
        c
    };
    vm.new_object(&cls)
}

/// The `create_object` hook shared by all intl classes.
#[allow(clippy::unnecessary_wraps)]
pub(crate) fn create(_vm: &mut Vm, o: &Obj) -> VmResult<()> {
    object::set_internal(o, IntlObj::default());
    Ok(())
}

/// Runs `f` on the payload of `o` when it is constructed with type `T`.
pub(crate) fn with<T: 'static, R>(o: &Obj, f: impl FnOnce(&mut T) -> R) -> Option<R> {
    object::internal::<IntlObj, _>(o, |s| {
        s.data
            .as_any_mut()
            .and_then(|d| d.downcast_mut::<T>())
            .map(f)
    })
    .flatten()
}

/// Whether `o` holds a payload of type `T`.
pub(crate) fn is_constructed<T: 'static>(o: &Obj) -> bool {
    with::<T, _>(o, |_| ()).is_some()
}

/// Stores the payload of `o`.
pub(crate) fn set_data<T: 'static>(o: &Obj, v: T) {
    let done = object::internal::<IntlObj, _>(o, |s| s.data = Data::new(v));
    if done.is_none() {
        // Objects created before the hook ran (should not happen).
        object::set_internal(o, IntlObj::default());
    }
}

/// Stores the payload of `o` (for values built in a closure).
pub(crate) fn set_boxed(o: &Obj, v: Box<dyn Any>) {
    if object::internal::<IntlObj, _>(o, |s| s.data = Data::Boxed(v)).is_none() {
        object::set_internal(o, IntlObj::default());
    }
}

/// Removes the payload of `o`.
pub(crate) fn take_data(o: &Obj) -> Option<Box<dyn Any>> {
    object::internal::<IntlObj, _>(o, |s| s.data.take()).flatten()
}

/// The object's error slot.
pub(crate) fn obj_error(o: &Obj) -> ErrorState {
    object::internal::<IntlObj, _>(o, |s| s.err.clone()).unwrap_or_default()
}

/// Mutates the object's error slot.
pub(crate) fn with_obj_error<R>(o: &Obj, f: impl FnOnce(&mut ErrorState) -> R) -> Option<R> {
    object::internal::<IntlObj, _>(o, |s| f(&mut s.err))
}

/// The global error slot.
pub(crate) fn global_error() -> ErrorState {
    GLOBAL.with(|g| g.borrow().clone())
}

/// Mutates the global error slot.
pub(crate) fn with_global<R>(f: impl FnOnce(&mut ErrorState) -> R) -> R {
    GLOBAL.with(|g| f(&mut g.borrow_mut()))
}

/// The `get_gc` handlers of the intl classes: reports the PHP handles a
/// payload owns (see `php_vm::gc` for the contract). Payloads not listed
/// here report nothing, which keeps their targets alive.
pub(crate) fn gc_traverse(s: &IntlObj, v: &mut php_vm::gc::GcVisitor<'_>) {
    let Some(d) = s.data.as_any() else {
        return;
    };
    crate::newfmt::gc_payload(d, v);
    crate::iter::gc_payload(d, v);
}

/// `intl_error_reset(NULL)`.
pub(crate) fn reset_global() {
    with_global(ErrorState::reset);
}

/// `intl_error_reset(NULL)` + `intl_error_reset(obj)`.
pub(crate) fn reset_both(o: &Obj) {
    reset_global();
    with_obj_error(o, ErrorState::reset);
}

/// `get_active_function_or_method_name()`: the running builtin, else the
/// running user function, else `main`.
pub(crate) fn active_function(vm: &Vm) -> Option<String> {
    if let Some(name) = vm.top_zend_builtin_name() {
        return Some(name.to_string_lossy());
    }
    let top = vm.frames.last()?;
    if top.kind() != FrameKind::Builtin {
        if top.kind() != FrameKind::Function {
            return Some("main".to_owned());
        }
        let name = top
            .ufunc()
            .map(|u| u.name.to_string_lossy())
            .unwrap_or_default();
        return Some(match top.scope_ref() {
            Some(c) if !name.contains("{closure") => {
                format!("{}::{name}", object::display_name(&c.name))
            }
            _ => name,
        });
    }
    vm.frames
        .iter()
        .rev()
        .find(|f| f.kind() == FrameKind::Builtin)
        .and_then(|f| {
            let n = f.builtin_name().cloned()?;
            Some(match f.scope_ref() {
                Some(c) if f.this().is_some() || f.called().is_some() => {
                    format!("{}::{}", object::display_name(&c.name), n.to_string_lossy())
                }
                _ => n.to_string_lossy(),
            })
        })
}

/// `intl.error_level` and `intl.use_exceptions`.
pub(crate) fn settings(vm: &Vm) -> (i64, bool) {
    if FORCE_THROW.with(Cell::get) > 0 {
        return (0, true);
    }
    (
        vm.ini_long("intl.error_level"),
        vm.ini_bool("intl.use_exceptions"),
    )
}

/// Throws `class` with a binary-safe message.
pub(crate) fn throw_bytes(vm: &mut Vm, class: &str, msg: &[u8]) -> Throw {
    let t = vm.throw(class, &String::from_utf8_lossy(msg));
    if std::str::from_utf8(msg).is_err() {
        if let Throw::Exception(e) = &t {
            vm.set_property_raw(e, "message", Value::Str(ZStr::from(msg)));
        }
    }
    t
}

/// Throws an `IntlException` whose code is the ICU error `code`.
pub(crate) fn throw_intl(vm: &mut Vm, msg: &[u8], code: UErrorCode) -> Throw {
    let t = throw_bytes(vm, "IntlException", msg);
    if let Throw::Exception(e) = &t {
        vm.set_property_raw(e, "code", Value::Int(i64::from(code.0)));
    }
    t
}

/// `"func(): "` + `msg` as bytes.
fn prefixed_bytes(func: Option<&str>, msg: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    if let Some(f) = func {
        out.extend_from_slice(f.as_bytes());
        out.extend_from_slice(b"(): ");
    }
    out.extend_from_slice(msg);
    out
}

/// `intl_error_set_custom_msg(NULL, msg)`: stores the prefixed message in
/// the global slot and emits the configured diagnostic / exception.
pub(crate) fn global_message(vm: &mut Vm, msg: &[u8]) -> VmResult<()> {
    let func = active_function(vm);
    let text = String::from_utf8_lossy(msg).into_owned();
    with_global(|g| g.set_message(func.as_deref(), &text));
    let (level, exc) = settings(vm);
    // A user error handler may reset the global error.
    let code = with_global(|g| g.code);
    if level != 0 {
        vm.php_error_bytes(level, msg)?;
    }
    if exc {
        let prefixed = prefixed_bytes(func.as_deref(), msg);
        return Err(throw_intl(vm, &prefixed, code));
    }
    Ok(())
}

/// Records an [`IntlError`] like `intl_error_set()`/`intl_errors_set()`:
/// returns `Err` only when an exception must propagate.
pub(crate) fn record(vm: &mut Vm, o: Option<&Obj>, e: &IntlError) -> VmResult<()> {
    let func = active_function(vm);
    if e.always_throw {
        let text = String::from_utf8_lossy(e.message_bytes().unwrap_or_default()).into_owned();
        if e.scope != Scope::ObjectCode {
            with_global(|g| g.record(func.as_deref(), e));
        }
        if let (Some(o), false) = (o, e.scope == Scope::Global) {
            with_obj_error(o, |s| s.record(func.as_deref(), e));
        }
        let _ = text;
        let prefixed = prefixed_bytes(func.as_deref(), e.message_bytes().unwrap_or_default());
        return Err(throw_intl(vm, &prefixed, e.code));
    }
    match e.scope {
        Scope::Both => {
            if let Some(o) = o {
                with_obj_error(o, |s| s.record(func.as_deref(), e));
            }
            with_global(|g| g.code = e.code);
        }
        Scope::ObjectCode => {
            if let Some(o) = o {
                with_obj_error(o, |s| s.record(func.as_deref(), e));
            }
        }
        Scope::Global => with_global(|g| g.code = e.code),
    }
    if let Some(m) = e.message_bytes() {
        let m = m.to_vec();
        global_message(vm, &m)?;
    }
    Ok(())
}

/// Turns a library error into PHP behaviour: engine exceptions are thrown
/// (`Err`), intl errors are recorded (`Ok`, the caller then returns its
/// failure value).  `shift` is added to argument numbers (1 for the
/// procedural forms taking the object first).
pub(crate) fn fail(vm: &mut Vm, a: &Args, o: Option<&Obj>, e: Error, shift: usize) -> VmResult<()> {
    match e {
        Error::Intl(ie) => record(vm, o, &ie),
        other => Err(throw_engine(vm, a, other, shift)),
    }
}

/// Builds the exception for a non-intl [`Error`].
pub(crate) fn throw_engine(vm: &mut Vm, a: &Args, e: Error, shift: usize) -> Throw {
    match e {
        Error::ArgumentValue { arg, message } => value_error(vm, a, arg as usize + shift, &message),
        Error::ArgumentType { arg, message } => type_error(vm, a, arg as usize + shift, &message),
        Error::Value(m) => vm.throw("ValueError", &m),
        Error::Thrown(m) => vm.throw("Error", &m),
        Error::ArgumentCount(m) => vm.throw("ArgumentCountError", &m),
        Error::IntlException(code, m) => {
            with_global(|g| g.code = code);
            throw_intl(vm, m.as_bytes(), code)
        }
        Error::IntlExceptionInFunction(m) => {
            let func = active_function(vm);
            let msg = php_intl::error::prefix_message(func.as_deref(), &m);
            vm.throw("IntlException", &msg)
        }
        Error::Intl(ie) => throw_intl(vm, ie.message_bytes().unwrap_or_default(), ie.code),
    }
}

/// `fail()` and then return `ret`.
pub(crate) fn fail_with(
    vm: &mut Vm,
    a: &Args,
    o: Option<&Obj>,
    e: Error,
    shift: usize,
    ret: Value,
) -> VmResult<Value> {
    fail(vm, a, o, e, shift)?;
    Ok(ret)
}

/// An intl error recorded globally with a message (`intl_error_set(NULL, code, msg)`).
pub(crate) fn global_error_set(vm: &mut Vm, code: UErrorCode, msg: &str) -> VmResult<()> {
    record(
        vm,
        None,
        &IntlError::new(code, msg.to_owned()).with_scope(Scope::Global),
    )
}

/// An intl error recorded in both slots (`intl_errors_set(&obj->err, code, msg)`).
pub(crate) fn errors_set(vm: &mut Vm, o: &Obj, code: UErrorCode, msg: &str) -> VmResult<()> {
    record(vm, Some(o), &IntlError::new(code, msg.to_owned()))
}

/// The call target: `$this` for methods, else the first argument (the
/// procedural form) together with the offset of the remaining arguments.
pub(crate) fn target(a: &Args) -> (Obj, usize) {
    match &a.this {
        Some(o) => (o.clone(), 0),
        None => match a.at(0).into_owned() {
            Owned::Object(o) => (o, 1),
            // ZPP guarantees an object for procedural aliases.
            _ => (a.this_obj(), 0),
        },
    }
}

/// `zend_throw_error(NULL, "Found unconstructed X")`.
pub(crate) fn unconstructed(vm: &mut Vm, what: &str) -> Throw {
    vm.throw("Error", &format!("Found unconstructed {what}"))
}

/// Shorthand: a string value from Rust text.
pub(crate) fn s(v: impl Into<ZStr>) -> Value {
    Value::Str(v.into())
}

/// `getErrorCode()` for any intl object.
pub(crate) fn get_error_code(_vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let (o, _) = target(a);
    Ok(Value::Int(i64::from(obj_error(&o).code.0)))
}

/// `getErrorMessage()` for any intl object.
pub(crate) fn get_error_message(_vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let (o, _) = target(a);
    Ok(s(obj_error(&o).get_message()))
}

/// The handler registered for stub entries without an implementation.
pub(crate) fn not_implemented(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let name = active_function(vm).unwrap_or_else(|| a.func_name());
    Err(vm.throw(
        "Error",
        &format!("{name}() is not implemented in FerricPHP yet"),
    ))
}

/// Reserves `bytes` against `memory_limit` for an allocation php-src
/// makes; `false` means the limit is exceeded (the VM raises the fatal
/// error once the handler returns).
pub(crate) fn reserve(bytes: usize) -> bool {
    php_memlimit::try_reserve(bytes).is_ok()
}

/// `ZEND_NUM_ARGS()`: the number of arguments actually passed.
pub(crate) fn num_args(a: &Args) -> usize {
    a.passed.iter().rposition(|&p| p).map_or(0, |i| i + 1)
}

/// `zend_zval_value_name()` for error messages.
pub(crate) fn type_name(v: &Value) -> String {
    match v.kind() {
        Kind::Undef | Kind::Null => "null".into(),
        Kind::Bool(true) => "true".into(),
        Kind::Bool(false) => "false".into(),
        Kind::Int(_) => "int".into(),
        Kind::Float(_) => "float".into(),
        Kind::Str(_) => "string".into(),
        Kind::Array(_) => "array".into(),
        Kind::Object(o) => object::class_of(o).name.to_string_lossy(),
        Kind::Resource(_) => "resource".into(),
        Kind::Reference(r) => type_name(&r.get()),
    }
}

/// `ZEND_ARG_USES_STRICT_TYPES()`: whether the code calling the running
/// builtin (the innermost non-builtin frame) declares `strict_types=1`.
pub(crate) fn caller_strict(vm: &Vm) -> bool {
    vm.zend_arg_uses_strict_types()
}

/// The declared name of parameter `n` (0-based) of the running builtin.
fn param_name(a: &Args, n: usize) -> String {
    a.func
        .as_ref()
        .and_then(|f| f.params.get(n))
        .map(|p| p.name.to_string_lossy())
        .unwrap_or_default()
}

/// `Z_PARAM_STRING` for parameter `n` (0-based) declared `@unchecked
/// string`. The functions that reset the intl error *before* parsing their
/// arguments (`PHP_INTL_FUNCTION_WITH_ERROR_RESET`, `msgfmt_ctor`) take
/// their arguments unchecked from the VM and parse them here, after the
/// reset, with `zend_parse_arg_str_slow`'s rules: strings as is; in weak
/// mode `null` (deprecated), scalars and stringable objects converted;
/// anything else a `TypeError`.
pub(crate) fn zpp_string(vm: &mut Vm, a: &Args, n: usize) -> VmResult<ZStr> {
    let v = a.at(n);
    if let Kind::Str(s) = v.kind() {
        return Ok(s.clone());
    }
    if !caller_strict(vm) {
        match v.kind() {
            null_v if null_v.is_null() => {
                vm.php_deprecated(&format!(
                    "Passing null to parameter #{} (${}) of type string is deprecated",
                    n + 1,
                    param_name(a, n)
                ))?;
                return Ok(ZStr::empty());
            }
            Kind::Bool(_) | Kind::Int(_) | Kind::Float(_) => return vm.value_to_string(&v),
            Kind::Object(o) if object::class_of(o).find_method(b"__tostring").is_some() => {
                return vm.value_to_string(&v);
            }
            _ => {}
        }
    }
    let given = type_name(&v);
    Err(type_error(
        vm,
        a,
        n + 1,
        &format!("must be of type string, {given} given"),
    ))
}

/// `Z_PARAM_ARRAY_HT_OR_NULL` for parameter `n` (0-based) declared
/// `@unchecked ?array` (see [`zpp_string`]); `None` for `null` or an
/// omitted argument.
pub(crate) fn zpp_array_or_null(
    vm: &mut Vm,
    a: &Args,
    n: usize,
) -> VmResult<Option<php_runtime::ZArray>> {
    match a.at(n).into_owned() {
        Owned::Undef | Owned::Null => Ok(None),
        Owned::Array(arr) => Ok(Some(arr)),
        other => {
            let given = type_name(&Value::from(other));
            Err(type_error(
                vm,
                a,
                n + 1,
                &format!("must be of type ?array, {given} given"),
            ))
        }
    }
}

/// `zend_argument_value_error(n, msg)` (the VM prefixes `Class::method`).
pub(crate) fn value_error(vm: &mut Vm, a: &Args, n: usize, msg: &str) -> Throw {
    a.value_error(vm, n, msg)
}

/// `zend_argument_type_error(n, msg)`.
pub(crate) fn type_error(vm: &mut Vm, a: &Args, n: usize, msg: &str) -> Throw {
    a.type_error(vm, n, msg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefixes() {
        assert_eq!(prefixed_bytes(Some("f"), b"m\x80"), b"f(): m\x80".to_vec());
        assert_eq!(prefixed_bytes(None, b"m"), b"m".to_vec());
    }

    #[test]
    fn type_names() {
        assert_eq!(type_name(&Value::Null), "null");
        assert_eq!(type_name(&Value::Bool(true)), "true");
        assert_eq!(type_name(&Value::Int(1)), "int");
        assert_eq!(type_name(&Value::Float(1.0)), "float");
        assert_eq!(type_name(&Value::Str(ZStr::from("x"))), "string");
    }

    #[test]
    fn ctor_guard_nests() {
        assert_eq!(FORCE_THROW.with(Cell::get), 0);
        {
            let _a = CtorGuard::new();
            let _b = CtorGuard::new();
            assert_eq!(FORCE_THROW.with(Cell::get), 2);
        }
        assert_eq!(FORCE_THROW.with(Cell::get), 0);
    }

    #[test]
    fn global_slot() {
        with_global(|g| g.code = UErrorCode::ILLEGAL_ARGUMENT_ERROR);
        assert_eq!(global_error().code, UErrorCode::ILLEGAL_ARGUMENT_ERROR);
        reset_global();
        assert_eq!(global_error().code, UErrorCode::ZERO);
    }
}
