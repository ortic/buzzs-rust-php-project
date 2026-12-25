// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! `ext/json` for the FerricPHP VM: binds the `php-json` library through the
//! `php_vm::ext` extension API.
//!
//! * `json_encode`, `json_decode`, `json_validate`, `json_last_error`,
//!   `json_last_error_msg` with php-src's exact `ValueError`s and
//!   `JSON_THROW_ON_ERROR` handling (all in [`php_json::functions`]).
//! * The `JSON_*` constants.
//! * `JsonSerializable` / `JsonException` (registered here only when the VM
//!   does not already provide them).
//!
//! The per-request last-error state (`JSON_G(error_details)`) lives in a
//! thread-local [`JsonState`], reset at request shutdown.

mod host;

use host::VmJsonHost;
use php_json::{functions, JsonState};
use php_runtime::string::ZStrBuilder;
use php_runtime::{KeyRef, Kind};
use php_runtime::{Value, ZStr};
use php_vm::ext::{acc, class_flags, Args, ClassBuilder, Extension, ModuleBuilder, VmResult};
use php_vm::Vm;
use std::cell::RefCell;

thread_local! {
    /// `JSON_G(error_details)` of the running request.
    static STATE: RefCell<JsonState> = RefCell::new(JsonState::new());
    /// Cached static `ZStr` messages for the 12 `ErrorCode` variants (zero
    /// allocation on repeated `json_last_error_msg()` calls without location).
    static ERROR_MSGS: RefCell<[Option<ZStr>; 12]> = const { RefCell::new([const { None }; 12]) };
}

fn direct_last_error_msg() -> Value {
    let err = STATE.with(|s| s.borrow().last_error);
    if err.line == 0 || err.column == 0 {
        let idx = err.code as usize;
        if idx < 12 {
            let z = ERROR_MSGS.with(|c| {
                let mut arr = c.borrow_mut();
                if let Some(s) = &arr[idx] {
                    s.clone()
                } else {
                    let s = php_memlimit::outside_request(|| ZStr::from(err.code.message()));
                    arr[idx] = Some(s.clone());
                    s
                }
            });
            return Value::Str(z);
        }
    }
    Value::from(err.msg())
}

/// Runs `f` with the request's [`JsonState`] taken out of the thread-local
/// slot, so that nested `json_*` calls made from `jsonSerialize()` see (and
/// update) a consistent state.
fn with_state<R>(f: impl FnOnce(&mut JsonState) -> R) -> R {
    let mut st = STATE.with(|s| *s.borrow());
    let r = f(&mut st);
    STATE.with(|s| *s.borrow_mut() = st);
    r
}

/// The `json` extension.
#[derive(Debug, Clone, Copy, Default)]
pub struct Json;

/// Validates string UTF-8 using `s.is_valid_utf8()` to fast-path string validation
/// without re-checking bytes with `std::str::from_utf8`. If bytes are valid UTF-8,
/// marks with `s.mark_valid_utf8()`.
fn check_and_mark_utf8(s: &ZStr) -> bool {
    if s.is_valid_utf8() {
        return true;
    }
    if std::str::from_utf8(s.as_bytes()).is_ok() {
        s.mark_valid_utf8();
        true
    } else {
        false
    }
}

/// How deep [`check_value_utf8`] looks. The pass only pre-marks strings as
/// valid UTF-8 for the encoder; anything deeper is checked by the encoder
/// itself, so stopping early changes nothing but speed.
const UTF8_PREPASS_MAX_DEPTH: usize = 64;

/// Recursively fast-paths and marks valid UTF-8 on string values and keys before
/// encoding. `open` holds the arrays being walked: an array reached again
/// through a reference (`$a[] = &$a`) is a cycle the encoder reports as
/// "Recursion detected", so it is not walked twice.
fn check_value_utf8(v: &Value, open: &mut [usize; UTF8_PREPASS_MAX_DEPTH], depth: usize) {
    match v.kind() {
        Kind::Str(s) => {
            check_and_mark_utf8(s);
        }
        Kind::Array(arr) => {
            let addr = arr.addr();
            if depth >= UTF8_PREPASS_MAX_DEPTH || open[..depth].contains(&addr) {
                return;
            }
            open[depth] = addr;
            for (key, entry) in arr {
                if let KeyRef::Str(k) = key.kind() {
                    check_and_mark_utf8(k);
                }
                check_value_utf8(entry, open, depth + 1);
            }
        }
        Kind::Reference(r) => {
            check_value_utf8(&r.get(), open, depth);
        }
        _ => {}
    }
}

/// The `json_encode()` of a plain value without a frame
/// ([`php_vm::ext::JsonEncodeLeafFn`]): scalars, strings and arrays of them
/// under flags that cannot fail are encoded by [`php_json::plain`], which
/// is what the handler computes for them. It sets the last error to none
/// (a success), as the handler does. Anything else, any error and a large
/// output are the handler's.
fn json_encode_leaf(args: &[&Value], precision: i64) -> Option<Value> {
    let int_at = |i: usize| args.get(i).and_then(|v| v.as_int());
    let (value, flags, depth) = match (args, int_at(1), int_at(2)) {
        ([v], _, _) => (*v, 0, php_json::flags::DEFAULT_DEPTH),
        ([v, _], Some(f), _) => (*v, f, php_json::flags::DEFAULT_DEPTH),
        ([v, _, _], Some(f), Some(d)) => (*v, f, d),
        _ => return None,
    };
    // A depth outside the C `int` is the handler's `ValueError`.
    if !(i64::from(i32::MIN)..=i64::from(i32::MAX)).contains(&depth) {
        return None;
    }
    let mut out = ZStrBuilder::new();
    if !php_json::plain::encode_plain(&mut out, value, flags, depth, precision) {
        return None;
    }
    STATE.with(|s| s.borrow_mut().clear());
    let out = out.finish();
    out.mark_valid_utf8();
    Some(Value::Str(out))
}

fn json_encode(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let value = a.at(0);
    check_value_utf8(&value, &mut [0; UTF8_PREPASS_MAX_DEPTH], 0);
    let flags = if a.has(1) { a.int(1) } else { 0 };
    let depth = if a.has(2) {
        a.int(2)
    } else {
        php_json::flags::DEFAULT_DEPTH
    };
    let mut st = STATE.with(|s| *s.borrow());
    let r = {
        let mut h = VmJsonHost::new(vm);
        functions::json_encode(&mut st, &mut h, &value, flags, depth)
    };
    STATE.with(|s| *s.borrow_mut() = st);
    if r.is_err() && php_vm::oom_pending() {
        // The output did not fit in `memory_limit`: the VM raises the
        // fatal after the call (`RETURN_OOM()`).
        return Ok(Value::Null);
    }
    let r = r.map_err(|e| host::rt_throw(vm, e))?;
    if let Kind::Str(out) = r.kind() {
        out.mark_valid_utf8();
    }
    Ok(r)
}

fn json_decode(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let json = a.str(0);
    let assoc = a.opt(1).map(|v| matches!(v.kind(), Kind::Bool(true)));
    let depth = if a.has(2) {
        a.int(2)
    } else {
        php_json::flags::DEFAULT_DEPTH
    };
    let flags = if a.has(3) { a.int(3) } else { 0 };
    let mut st = STATE.with(|s| *s.borrow());
    let r = {
        let mut h = VmJsonHost::new(vm);
        functions::json_decode(&mut st, &mut h, json.as_bytes(), assoc, depth, flags)
    };
    STATE.with(|s| *s.borrow_mut() = st);
    if php_vm::oom_pending() {
        // `RETURN_OOM()`: the VM raises the memory-limit fatal after the
        // call, even with `JSON_THROW_ON_ERROR`.
        return Ok(Value::Null);
    }
    let r = r.map_err(|e| host::rt_throw(vm, e))?;
    Ok(r)
}

/// [`php_vm::ext::JsonDecodeLeafFn`]: `json_decode($json[, $assoc[, $depth[, $flags]]])`
/// run straight from `DO_ICALL` without `Args` framing when arguments already have
/// their exact PHP types and no `JSON_THROW_ON_ERROR` exception or OOM occurs.
fn json_decode_leaf(vm: &mut Vm, args: &[&Value]) -> Option<Value> {
    if args.is_empty() || args.len() > 4 {
        return None;
    }
    let Kind::Str(json) = args[0].kind() else {
        return None;
    };
    let assoc = match args.get(1).map(|v| v.kind()) {
        None | Some(Kind::Null) => None,
        Some(Kind::Bool(b)) => Some(*b),
        _ => return None,
    };
    let depth = match args.get(2).map(|v| v.kind()) {
        None => php_json::flags::DEFAULT_DEPTH,
        Some(Kind::Int(d)) if *d > 0 && *d <= 0x7fff_ffff => *d,
        _ => return None,
    };
    let flags = match args.get(3).map(|v| v.kind()) {
        None => 0,
        Some(Kind::Int(f)) => *f,
        _ => return None,
    };
    // Leave `JSON_THROW_ON_ERROR` to the framed handler so exception backtraces
    // include the `json_decode` frame cleanly.
    if flags & php_json::flags::THROW_ON_ERROR != 0 {
        return None;
    }
    // Check memory headroom up front so OOM takes the framed handler.
    if !php_memlimit::would_fit(json.len().saturating_mul(16).saturating_add(1 << 16)) {
        return None;
    }
    let mut st = STATE.with(|s| *s.borrow());
    let r = {
        let mut h = VmJsonHost::new(vm);
        functions::json_decode(&mut st, &mut h, json.as_bytes(), assoc, depth, flags)
    };
    if php_vm::oom_pending() {
        return None;
    }
    match r {
        Ok(val) => {
            STATE.with(|s| *s.borrow_mut() = st);
            Some(val)
        }
        Err(_) => None,
    }
}

fn json_validate(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let json = a.str(0);
    let depth = if a.has(1) {
        a.int(1)
    } else {
        php_json::flags::DEFAULT_DEPTH
    };
    let flags = if a.has(2) { a.int(2) } else { 0 };
    with_state(|st| functions::json_validate(st, json.as_bytes(), depth, flags))
        .map(Value::Bool)
        .map_err(|e| host::rt_throw(vm, e))
}

#[allow(clippy::unnecessary_wraps)] // native handler signature
fn json_last_error(_vm: &mut Vm, _a: &mut Args) -> VmResult<Value> {
    Ok(Value::Int(with_state(|st| functions::json_last_error(st))))
}

#[allow(clippy::unnecessary_wraps)] // native handler signature
fn json_last_error_msg(_vm: &mut Vm, _a: &mut Args) -> VmResult<Value> {
    Ok(direct_last_error_msg())
}

impl Extension for Json {
    fn name(&self) -> &'static str {
        "json"
    }

    fn register(&self, m: &mut ModuleBuilder<'_>) {
        php_vm::ext::set_json_last_error_msg_hook(direct_last_error_msg);
        for (name, value) in php_json::flags::CONSTANTS {
            m.constant(name, Value::Int(*value));
        }
        m.function_static(
            "json_encode(mixed $value, int $flags = 0, int $depth = 512): string|false",
            json_encode,
        )
        .function_static(
            "json_decode(string $json, ?bool $associative = null, int $depth = 512, int $flags = 0): mixed",
            json_decode,
        )
        .function_static(
            "json_validate(string $json, int $depth = 512, int $flags = 0): bool",
            json_validate,
        )
        .function_static("json_last_error(): int", json_last_error)
        .function_static("json_last_error_msg(): string", json_last_error_msg);

        let vm = m.vm();
        if vm.find_class(b"jsonserializable").is_none() {
            ClassBuilder::new(php_json::JSON_SERIALIZABLE_INTERFACE)
                .flags(class_flags::INTERFACE)
                .abstract_method("jsonSerialize(): mixed", acc::PUBLIC)
                .register(vm);
        }
        if vm.find_class(b"jsonexception").is_none() {
            ClassBuilder::new(php_json::JSON_EXCEPTION_CLASS)
                .extends(vm, "Exception")
                .register(vm);
        }
        php_vm::ext::set_json_encode_hook(json_encode_leaf);
        php_vm::ext::set_json_decode_hook(json_decode_leaf);
        m.on_request_shutdown(|_| STATE.with(|s| s.borrow_mut().clear()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `$a = []; $a[] = &$a;`: the UTF-8 pre-pass stops at the cycle
    /// instead of recursing until the stack overflows (json/tests/003).
    #[test]
    fn utf8_prepass_stops_at_reference_cycles() {
        let r = php_runtime::PhpRef::new(Value::empty_array());
        let mut arr = php_runtime::ZArray::new();
        assert!(arr.make_mut().push(Value::Reference(r.clone())).is_ok());
        r.set(Value::Array(arr.clone()));
        check_value_utf8(&Value::Array(arr), &mut [0; UTF8_PREPASS_MAX_DEPTH], 0);
        // Break the cycle so the test does not leak it.
        r.set(Value::Null);
    }

    #[test]
    fn state_round_trip() {
        with_state(|st| st.last_error = php_json::JsonError::new(php_json::ErrorCode::Syntax));
        assert_eq!(with_state(|st| functions::json_last_error(st)), 4);
        with_state(JsonState::clear);
        assert_eq!(with_state(|st| functions::json_last_error(st)), 0);
    }

    #[test]
    fn constants_complete() {
        let names: Vec<&str> = php_json::flags::CONSTANTS.iter().map(|c| c.0).collect();
        assert!(names.contains(&"JSON_THROW_ON_ERROR"));
        assert!(names.contains(&"JSON_ERROR_NON_BACKED_ENUM"));
    }

    #[test]
    fn utf8_caching_encode_and_decode() {
        let s = ZStr::from("hello world");
        assert!(!s.is_valid_utf8());
        assert!(check_and_mark_utf8(&s));
        assert!(s.is_valid_utf8());

        let invalid = ZStr::new(b"\xff\xfe");
        assert!(!check_and_mark_utf8(&invalid));
        assert!(!invalid.is_valid_utf8());

        let out = ZStr::from(r#"{"key":"val"}"#);
        out.mark_valid_utf8();
        assert!(out.is_valid_utf8());
    }
}
