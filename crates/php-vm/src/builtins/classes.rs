// Derived from php-src ext/standard/incomplete_class.c. Similarity metric to original: 23%
//   Copyright © The PHP Group and Contributors. Author: Sascha Schumann <sascha@schumann.cx>
// Rust port: Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// SPDX-License-Identifier: BSD-3-Clause
//! Core interfaces and classes (`zend_interfaces.c`, `zend_attributes.c`,
//! `stdClass`, enums interfaces).

use super::classbuilder::ClassBuilder;
use crate::class::cflags;
use crate::func::{flags, Args};
use crate::vm::{Vm, VmResult};
use php_runtime::{Obj, Value, ZStr};

const PUB: u32 = flags::PUBLIC;

fn attribute_construct(_vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let o = a.this_obj();
    let f = if a.has(0) { a.at(0) } else { Value::Int(63) };
    let d = crate::object::data(&o);
    if let Some(slot) = d.slots.borrow_mut().get_mut(0) {
        *slot = f;
    }
    Ok(Value::Null)
}

/// `INCOMPLETE_CLASS_MSG` (`ext/standard/incomplete_class.c`).
fn incomplete_msg(o: &Obj, what: &str) -> String {
    let name =
        super::serial::incomplete_name(o).map_or_else(|| "unknown".into(), |s| s.to_string_lossy());
    format!(
        "The script tried to {what} on an incomplete object. Please ensure that the class definition \"{name}\" of the object you are trying to operate on was loaded _before_ unserialize() gets called or provide an autoloader to load the class definition"
    )
}

/// `php_error_docref()` from an object handler: prefixed with the active
/// function (`main` at the top level).
#[cold]
fn handler_warning(vm: &mut Vm, msg: &str) -> VmResult<()> {
    use crate::vm::FrameKind;
    if vm.zend_internal_on_top().is_some() {
        return vm.docref(2, msg);
    }
    let name = match vm.frames.last() {
        Some(f) if f.kind() == FrameKind::Builtin => return vm.docref(2, msg),
        Some(f) if f.kind() == FrameKind::Function => f
            .func_ref()
            .as_ref()
            .map_or_else(|| "main".to_string(), |func| func.name().to_string_lossy()),
        _ => "main".to_string(),
    };
    vm.warning(&format!("{name}(): {msg}"))
}

fn incomplete_read(vm: &mut Vm, o: &Obj, name: &ZStr) -> VmResult<Option<Value>> {
    use crate::ext::PropCtx;
    // Writes, compound assignments, unsets through and references to the
    // property go through `get_property_ptr_ptr`, which refuses them.
    if matches!(
        vm.property_context(),
        PropCtx::Write | PropCtx::ReadWrite | PropCtx::Compound | PropCtx::Unset | PropCtx::Ref
    ) {
        return incomplete_ptr_ptr(vm, o, name, &Value::Null).map(|_| None);
    }
    let msg = incomplete_msg(o, "access a property");
    handler_warning(vm, &msg)?;
    Ok(Some(Value::Null))
}

fn incomplete_write(vm: &mut Vm, o: &Obj, _name: &ZStr, _v: &Value) -> VmResult<bool> {
    let msg = incomplete_msg(o, "modify a property");
    Err(vm.make_throw("Error", &msg))
}

/// `incomplete_class_get_property_ptr_ptr`.
fn incomplete_ptr_ptr(vm: &mut Vm, o: &Obj, _name: &ZStr, _r: &Value) -> VmResult<bool> {
    let msg = incomplete_msg(o, "modify a property");
    Err(vm.make_throw("Error", &msg))
}

/// `incomplete_class_get_method`.
fn incomplete_get_method(vm: &mut Vm, o: &Obj, _name: &ZStr) -> VmResult<()> {
    let msg = incomplete_msg(o, "call a method");
    Err(vm.make_throw("Error", &msg))
}

fn incomplete_has(
    vm: &mut Vm,
    o: &Obj,
    _name: &ZStr,
    _check_empty: bool,
) -> VmResult<Option<bool>> {
    let msg = incomplete_msg(o, "access a property");
    handler_warning(vm, &msg)?;
    Ok(Some(false))
}

fn incomplete_unset(vm: &mut Vm, o: &Obj, _name: &ZStr) -> VmResult<bool> {
    let msg = incomplete_msg(o, "modify a property");
    Err(vm.make_throw("Error", &msg))
}

fn noop_construct(_vm: &mut Vm, _a: &mut Args) -> VmResult<Value> {
    Ok(Value::Null)
}

/// `SensitiveParameterValue::__construct()`: initializes the private
/// readonly `$value` (property slot 0, `Zend/zend_attributes.c`).
#[allow(clippy::unnecessary_wraps)] // ClassHooks::properties_for signature
fn sensitive_value_properties(
    _vm: &mut Vm,
    o: &Obj,
    purpose: php_runtime::PropertyPurpose,
) -> VmResult<Option<php_runtime::ZArray>> {
    if purpose == php_runtime::PropertyPurpose::Debug
        && crate::object::class_of(o).magic.debug_info.is_some()
    {
        return Ok(None);
    }
    Ok(Some(php_runtime::ZArray::new()))
}

fn sensitive_value_construct(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let o = a.this_obj();
    let d = crate::object::data(&o);
    if d.slots.borrow().first().is_some_and(Value::is_def) {
        return Err(vm.make_throw(
            "Error",
            "Cannot modify readonly property SensitiveParameterValue::$value",
        ));
    }
    if let Some(slot) = d.slots.borrow_mut().first_mut() {
        *slot = a.at(0);
    }
    Ok(Value::Null)
}

fn sensitive_value_get(_vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let o = a.this_obj();
    let d = crate::object::data(&o);
    let v = d
        .slots
        .borrow()
        .first()
        .and_then(|s| s.as_opt().map(Value::deref));
    Ok(v.unwrap_or_default())
}

fn sensitive_value_debug_info(_vm: &mut Vm, _a: &mut Args) -> VmResult<Value> {
    Ok(Value::Array(php_runtime::ZArray::new()))
}

fn deprecated_construct(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    // Deprecated::__construct / NoDiscard::__construct: readonly
    // `$message` (and `$since`) set once.
    let o = a.this_obj();
    let d = crate::object::data(&o);
    let n = d.slots.borrow().len();
    for i in 0..n {
        if d.slots.borrow()[i].is_def() {
            let pname = if i == 0 { "message" } else { "since" };
            let msg = format!("Cannot modify readonly property {}::${pname}", d.class.name);
            return Err(vm.make_throw("Error", &msg));
        }
        d.slots.borrow_mut()[i] = a.get(i).unwrap_or(Value::Null);
    }
    Ok(Value::Null)
}

/// Registers interfaces and core classes.
pub(crate) fn register(vm: &mut Vm) {
    ClassBuilder::new("stdClass")
        .flags(cflags::ALLOW_DYNAMIC)
        .register(vm);
    ClassBuilder::new("Traversable")
        .flags(cflags::INTERFACE)
        .register(vm);
    ClassBuilder::new("Iterator")
        .flags(cflags::INTERFACE)
        .implements(vm, &["Traversable"])
        .abstract_method("current(): mixed", PUB)
        .abstract_method("next(): void", PUB)
        .abstract_method("key(): mixed", PUB)
        .abstract_method("valid(): bool", PUB)
        .abstract_method("rewind(): void", PUB)
        .register(vm);
    ClassBuilder::new("IteratorAggregate")
        .flags(cflags::INTERFACE)
        .implements(vm, &["Traversable"])
        .abstract_method("getIterator(): Traversable", PUB)
        .register(vm);
    ClassBuilder::new("ArrayAccess")
        .flags(cflags::INTERFACE)
        .abstract_method("offsetExists(mixed $offset): bool", PUB)
        .abstract_method("offsetGet(mixed $offset): mixed", PUB)
        .abstract_method("offsetSet(mixed $offset, mixed $value): void", PUB)
        .abstract_method("offsetUnset(mixed $offset): void", PUB)
        .register(vm);
    ClassBuilder::new("Countable")
        .flags(cflags::INTERFACE)
        .abstract_method("count(): int", PUB)
        .register(vm);
    ClassBuilder::new("Stringable")
        .flags(cflags::INTERFACE)
        .abstract_method("__toString(): string", PUB)
        .register(vm);
    ClassBuilder::new("Serializable")
        .flags(cflags::INTERFACE)
        .abstract_method("serialize()", PUB)
        .abstract_method("unserialize(string $data)", PUB)
        .register(vm);
    ClassBuilder::new("JsonSerializable")
        .flags(cflags::INTERFACE)
        .abstract_method("jsonSerialize(): mixed", PUB)
        .register(vm);
    ClassBuilder::new("UnitEnum")
        .flags(cflags::INTERFACE)
        .abstract_method("cases(): array", PUB | flags::STATIC)
        .register(vm);
    ClassBuilder::new("BackedEnum")
        .flags(cflags::INTERFACE)
        .implements(vm, &["UnitEnum"])
        .abstract_method("from(int|string $value): static", PUB | flags::STATIC)
        .abstract_method("tryFrom(int|string $value): ?static", PUB | flags::STATIC)
        .register(vm);
    crate::exceptions::register(vm);
    for (name, parent) in [
        ("LogicException", "Exception"),
        ("BadFunctionCallException", "LogicException"),
        ("BadMethodCallException", "BadFunctionCallException"),
        ("DomainException", "LogicException"),
        ("InvalidArgumentException", "LogicException"),
        ("LengthException", "LogicException"),
        ("OutOfRangeException", "LogicException"),
        ("RuntimeException", "Exception"),
        ("OutOfBoundsException", "RuntimeException"),
        ("OverflowException", "RuntimeException"),
        ("RangeException", "RuntimeException"),
        ("UnderflowException", "RuntimeException"),
        ("UnexpectedValueException", "RuntimeException"),
        ("JsonException", "Exception"),
        ("AssertionError", "Error"),
    ] {
        ClassBuilder::new(name).extends(vm, parent).register(vm);
    }
    crate::closure::register(vm);
    crate::generator::register(vm);
    crate::fiber::register(vm);
    crate::reflection::register(vm);
    ClassBuilder::new("Attribute")
        .flags(cflags::FINAL)
        .prop("flags", PUB, Some("int"), None)
        .constant("TARGET_CLASS", Value::Int(1))
        .constant("TARGET_FUNCTION", Value::Int(2))
        .constant("TARGET_METHOD", Value::Int(4))
        .constant("TARGET_PROPERTY", Value::Int(8))
        .constant("TARGET_CLASS_CONSTANT", Value::Int(16))
        .constant("TARGET_PARAMETER", Value::Int(32))
        .constant("TARGET_CONSTANT", Value::Int(64))
        .constant("TARGET_ALL", Value::Int(127))
        .constant("IS_REPEATABLE", Value::Int(128))
        .method(
            "__construct(int $flags = Attribute::TARGET_ALL)",
            PUB,
            attribute_construct,
        )
        .register(vm);
    // `Zend/zend_attributes_arginfo.h`: the attribute classes declared
    // `@strict-properties` forbid dynamic properties.
    for (n, extra) in [
        ("ReturnTypeWillChange", 0),
        ("AllowDynamicProperties", 0),
        ("SensitiveParameter", cflags::NO_DYNAMIC_PROPERTIES),
        ("Override", cflags::NO_DYNAMIC_PROPERTIES),
    ] {
        ClassBuilder::new(n)
            .flags(cflags::FINAL | extra)
            .method("__construct()", PUB, noop_construct)
            .register(vm);
    }
    ClassBuilder::new("Deprecated")
        .flags(cflags::FINAL | cflags::NO_DYNAMIC_PROPERTIES)
        .prop("message", PUB | flags::READONLY, Some("?string"), None)
        .prop("since", PUB | flags::READONLY, Some("?string"), None)
        .method(
            "__construct(?string $message = null, ?string $since = null)",
            PUB,
            deprecated_construct,
        )
        .register(vm);
    ClassBuilder::new("NoDiscard")
        .flags(cflags::FINAL | cflags::NO_DYNAMIC_PROPERTIES)
        .prop("message", PUB | flags::READONLY, Some("?string"), None)
        .method(
            "__construct(?string $message = null)",
            PUB,
            deprecated_construct,
        )
        .register(vm);
    ClassBuilder::new("SensitiveParameterValue")
        .flags(cflags::FINAL | cflags::NOT_SERIALIZABLE | cflags::NO_DYNAMIC_PROPERTIES)
        .prop(
            "value",
            flags::PRIVATE | flags::READONLY,
            Some("mixed"),
            None,
        )
        .method("__construct(mixed $value)", PUB, sensitive_value_construct)
        .method("getValue(): mixed", PUB, sensitive_value_get)
        .method("__debugInfo(): array", PUB, sensitive_value_debug_info)
        // `attributes_sensitive_parameter_value_get_properties_for`: no
        // listing shows the value (var_dump uses `__debugInfo`).
        .hooks(crate::ext::ClassHooks {
            properties_for: Some(sensitive_value_properties),
            ..crate::ext::ClassHooks::default()
        })
        .register(vm);
    ClassBuilder::new("__PHP_Incomplete_Class")
        .flags(cflags::FINAL | cflags::ALLOW_DYNAMIC)
        .hooks(crate::ext::ClassHooks {
            read_property: Some(incomplete_read),
            write_property: Some(incomplete_write),
            has_property: Some(incomplete_has),
            unset_property: Some(incomplete_unset),
            get_property_ptr_ptr: Some(incomplete_ptr_ptr),
            get_method: Some(incomplete_get_method),
            ..Default::default()
        })
        .register(vm);
    let _ = ZStr::empty();
}
