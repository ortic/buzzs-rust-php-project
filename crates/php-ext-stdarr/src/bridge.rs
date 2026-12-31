// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! Glue between the VM's calling convention (`VmResult`, `Throw`, `Args`)
//! and php-stdarr's (`RtResult`, `RuntimeError`, closures).

use php_runtime::{ArrayKey, Lent, PhpRef, RtResult, Value, ZStr};
use php_runtime::{Kind, Owned};
use php_stdarr::ArrayCallback;
use php_vm::ext::{Args, VmResult};
use php_vm::vm::{PendingCall, PlainClosure};
use php_vm::Vm;

/// Lifts a php-stdarr result into the VM.
pub fn rt<T>(vm: &mut Vm, r: RtResult<T>) -> VmResult<T> {
    r.map_err(|e| vm.throw_runtime_error(e))
}

/// A php-stdarr callback calling the PHP callable `cb`. The arguments are
/// moved into the call, so the callee sees PHP's refcounts.
///
/// The callable is resolved once, at the first call, and the cached call is
/// reused (`zend_fcall_info_cache`): `"C::m"` and array callables in the
/// calling scope, like `Z_PARAM_FUNC`'s `zend_is_callable_ex` (which
/// accepts `self`/`parent`/`static` and raises their deprecations), other
/// callables like [`Vm::call_value`]. A value that does not resolve is
/// passed to [`Vm::call_value`] on every call, which reports it.
///
/// Resolved at the first call, but at once where that may raise a
/// deprecation: C resolves every callback as it takes the arguments, one
/// that is never called (`array_map(['C', 'parent::m'], [])`) too.
///
/// # Errors
/// What a handler threw for the deprecation.
pub fn callback(vm: &mut Vm, cb: Value) -> VmResult<VmCallback> {
    let now = relative_method(&cb);
    let mut callback = VmCallback {
        cb,
        state: CallbackState::Unresolved,
    };
    if now {
        let resolved = callback.resolve(vm);
        rt(vm, resolved)?;
    }
    Ok(callback)
}

/// The callback [`callback`] returns.
#[derive(Debug)]
pub struct VmCallback {
    /// The callable (released once a resolved call holds what it needs).
    cb: Value,
    /// The resolution.
    state: CallbackState,
}

#[derive(Debug)]
enum CallbackState {
    /// Not called yet.
    Unresolved,
    /// The cached call.
    Prepared(PendingCall),
    /// The cached call of a builtin function by its name, with the builtin.
    Builtin(PendingCall, std::rc::Rc<php_vm::func::Builtin>),
    /// A closure of a plain user function, called without a pending call.
    Plain(PlainClosure),
    /// Not resolvable ahead: each call goes through [`Vm::call_value`].
    Dynamic,
}

impl VmCallback {
    /// Resolves the callable at the first call.
    fn resolve(&mut self, vm: &mut Vm) -> RtResult<()> {
        self.state = CallbackState::Dynamic;
        // The argument check may have resolved it already.
        let checked = vm.take_checked_callable(&self.cb);
        if let Some(call) = checked.filter(|_| !matches!(self.cb.kind(), Kind::Object(_))) {
            self.cb = Value::Null;
            self.state = settled(vm, call);
        } else if needs_resolution(&self.cb) {
            match vm.resolve_callable(&self.cb) {
                Ok(Ok(call)) => self.state = settled(vm, call),
                // Not callable that way: the direct path reports it.
                Ok(Err(_)) => {}
                Err(t) => return Err(vm.runtime_error_from(t)),
            }
        } else if let Some(plain) = vm.prepare_plain_closure(&self.cb) {
            // The cached call holds the closure, so the callable value is
            // released as below.
            self.cb = Value::Null;
            self.state = CallbackState::Plain(plain);
        } else {
            match vm.prepare_call_value(&self.cb) {
                Ok(Some(call)) => {
                    // The cached call holds the closure or object; the
                    // callable value itself is no longer needed, so the
                    // callee sees the same refcounts as before caching.
                    self.cb = Value::Null;
                    self.state = settled(vm, call);
                }
                Ok(None) => {}
                Err(t) => {
                    // Retried (and reported) by `call_value` next time.
                    self.state = CallbackState::Unresolved;
                    return Err(vm.runtime_error_from(t));
                }
            }
        }
        Ok(())
    }
}

impl ArrayCallback<Vm> for VmCallback {
    fn borrows(&mut self, vm: &mut Vm) -> RtResult<bool> {
        if matches!(self.state, CallbackState::Unresolved) {
            self.resolve(vm)?;
        }
        Ok(matches!(&self.state, CallbackState::Builtin(_, b) if Vm::reads_one_argument(b)))
    }

    fn call_borrowed(&mut self, vm: &mut Vm, arg: &Value) -> Option<RtResult<Value>> {
        let CallbackState::Builtin(_, b) = &self.state else {
            return None;
        };
        let r = vm.call_bare_builtin_borrowed(b, arg)?;
        Some(r.map_err(|t| vm.runtime_error_from(t)))
    }

    fn call(&mut self, vm: &mut Vm, mut args: Vec<Value>) -> RtResult<Value> {
        self.call_slice(vm, &mut args)
    }

    fn call_slice(&mut self, vm: &mut Vm, args: &mut [Value]) -> RtResult<Value> {
        if matches!(self.state, CallbackState::Unresolved) {
            self.resolve(vm)?;
        }
        let r = match &self.state {
            CallbackState::Prepared(call) => vm.call_prepared(call, args),
            CallbackState::Builtin(call, b) => vm.call_bare_builtin(call, b, args),
            CallbackState::Plain(call) => vm.call_plain(call, args),
            _ => vm.call_value(&self.cb, args.iter_mut().map(std::mem::take).collect()),
        };
        r.map_err(|t| vm.runtime_error_from(t))
    }
}

/// The state for a resolved call: one of a plain user function or method
/// needs no pending call.
fn settled(vm: &Vm, call: PendingCall) -> CallbackState {
    if let Some(plain) = vm.plain_call_of(&call) {
        return CallbackState::Plain(plain);
    }
    match vm.bare_builtin_of(&call) {
        Some(b) => CallbackState::Builtin(call, b),
        None => CallbackState::Prepared(call),
    }
}

/// Whether a callable names a method (`"C::m"`, `[class_or_object, m]`),
/// whose class part depends on the calling scope.
fn needs_resolution(cb: &Value) -> bool {
    match cb.kind() {
        Kind::Str(s) => s.as_bytes().windows(2).any(|w| w == b"::"),
        Kind::Array(_) => true,
        _ => false,
    }
}

/// Whether a callable names a method by `self`, `parent` or `static`, or by
/// a class within the method's name (`['C', 'parent::m']`): the forms whose
/// resolution raises deprecations.
fn relative_method(cb: &Value) -> bool {
    let relative = |class: &[u8]| {
        [&b"self"[..], b"parent", b"static"]
            .iter()
            .any(|k| class.eq_ignore_ascii_case(k))
    };
    let colon = |s: &[u8]| s.windows(2).position(|w| w == b"::");
    match cb.kind() {
        Kind::Str(s) => {
            // (Every function's name comes here: one pass for a colon.)
            let name = s.as_bytes();
            let end = name.iter().position(|&c| c == b':');
            end.is_some_and(|p| name[p..].starts_with(b"::") && relative(&name[..p]))
        }
        Kind::Array(a) => {
            let is = |i, test: &dyn Fn(&[u8]) -> bool| match a
                .get(&ArrayKey::Int(i))
                .map(Value::deref)
                .map(Value::into_owned)
            {
                Some(Owned::Str(s)) => test(s.as_bytes()),
                _ => false,
            };
            is(0, &relative) || is(1, &|m| colon(m).is_some())
        }
        _ => false,
    }
}

/// The reference bound to by-reference argument `n` (a fresh reference
/// when the VM passed a plain value).
///
/// Lent by the call's arguments, as php-src's functions take it from there
/// (`Z_PARAM_ARRAY_EX2`): that it is let go of makes no possible root.
pub fn by_ref(a: &Args, n: usize) -> Lent<PhpRef> {
    Lent::new(a.reference(n).unwrap_or_else(|| PhpRef::new(a.at(n))))
}

/// All arguments from position `from` on, dereferenced (the variadic
/// part; the VM already rejects named variadic arguments).
pub fn rest(a: &Args, from: usize) -> Vec<Value> {
    a.values.iter().skip(from).map(Value::deref).collect()
}

/// Checks a `callable` parameter like `Z_PARAM_FUNC`:
/// `func(): Argument #n ($name) must be a valid callback, <reason>`
/// (`or null` for nullable parameters, `$name` omitted for variadic
/// positions).
pub fn check_callable(
    vm: &mut Vm,
    a: &Args,
    n: usize,
    named: bool,
    nullable: bool,
    value: &Value,
) -> VmResult<()> {
    if nullable && value.is_null() {
        return Ok(());
    }
    // The exact name of a declared function (`usort($a, 'strcmp')`) is
    // callable: one lookup instead of the full check.
    if let Kind::Str(name) = value.kind() {
        if vm.functions.contains_key(name.as_bytes()) {
            return Ok(());
        }
    }
    // So is every closure; the first call finds what it calls.
    if vm.is_closure(value) {
        return Ok(());
    }
    // `zend_is_callable_ex` autoloads the class of a `"C::m"` / `["C", "m"]`
    // callable once; an exception thrown by an autoloader propagates.
    let reason = match callable_class(value) {
        Some(class) if vm.lookup_class(&class)?.is_none() => {
            format!("class \"{}\" not found", class.to_string_lossy())
        }
        _ if vm.is_callable_kept(value) => return Ok(()),
        _ => vm.callable_error_message(value),
    };
    let label = if named {
        let pname = a
            .func
            .as_ref()
            .and_then(|f| f.params.get(n - 1).map(|p| p.name.to_string_lossy()))
            .unwrap_or_default();
        format!("Argument #{n} (${pname})")
    } else {
        format!("Argument #{n}")
    };
    let or_null = if nullable { " or null" } else { "" };
    let msg = format!(
        "{}(): {label} must be a valid callback{or_null}, {reason}",
        a.func_name()
    );
    Err(vm.throw("TypeError", &msg))
}

/// The class name a static-method callable refers to (not `self`,
/// `parent` or `static`, which are resolved against the calling scope).
fn callable_class(v: &Value) -> Option<ZStr> {
    let class = match v.kind() {
        Kind::Str(s) => {
            let b = s.as_bytes();
            let p = b.windows(2).position(|w| w == b"::")?;
            ZStr::from(&b[..p])
        }
        Kind::Array(a) if a.len() == 2 => match a
            .get(&ArrayKey::Int(0))
            .map(Value::deref)
            .map(Value::into_owned)
        {
            Some(Owned::Str(c)) => c,
            _ => return None,
        },
        _ => return None,
    };
    let lc = class.to_ascii_lowercase();
    let special = matches!(lc.as_bytes(), b"self" | b"parent" | b"static");
    (!special && !class.is_empty()).then_some(class)
}

/// Runs `f` with the request's legacy RNG (`mt_rand` state shared with
/// `mt_srand`), as php-stdarr's `range(min, max)` closure.
///
/// The state lives in `vm.ext.random` (owned by the VM's math builtins for
/// now; php-ext-random will take it over).
pub fn with_rng<R>(vm: &mut Vm, f: impl FnOnce(&mut php_stdarr::RangeFn<'_>) -> R) -> R {
    let mut g = vm.ext.random.take().unwrap_or_default();
    let r = {
        let mut range = |min: i64, max: i64| Ok(g.mt_rand_range_unchecked(min, max));
        f(&mut range)
    };
    vm.ext.random = Some(g);
    r
}
