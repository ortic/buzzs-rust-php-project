// Derived from php-src Zend/zend_vm_def.h, Zend/zend_execute.c. Similarity metric to original: 4%
//   Copyright © Zend Technologies Ltd., a subsidiary company of Perforce Software, Inc., and Contributors.
//   Authors: Andi Gutmans <andi@php.net>
//            Zeev Suraski <zeev@php.net>
//            Dmitry Stogov <dmitry@php.net>
// Rust port: Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// SPDX-License-Identifier: BSD-3-Clause
//! Function calls: `INIT_*`, `SEND_*`, `DO_FCALL`, `RECV*` and returns.

use crate::class::Class;
use crate::exec::scope_display;
use crate::func::{flags, Args, Builtin, Func, IcallRet, Method, UserFunction};
use crate::object;
use crate::typecheck::{given_type, TypeCtx};
use crate::vm::{Frame, FrameKind, PendingCall, PlainClosure, RetTarget, Throw, Vm, VmResult};
use php_runtime::{ArrayKey, HashTable, Obj, PhpRef, Value, ZArray, ZStr};
use php_runtime::{Kind, KindMut, Owned};
use std::rc::Rc;

thread_local! {
    /// The stand-in constructor of `new` on a constructor-less class with
    /// arguments, built once: it is never called, it only lets the SEND ops
    /// evaluate the arguments (see `Vm::op_new`).
    static NO_CTOR: Rc<Builtin> = Rc::new(Builtin::new(
        ZStr::from("__construct"),
        crate::func::Signature::default(),
        flags::NO_BODY,
        |_vm, _args| Ok(Value::Null),
    ));
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub(crate) enum CallTarget<'a> {
    Func(&'a str),
    Method(&'a Obj, &'a str),
    Static(&'a Rc<Class>, &'a str),
}

/// Whether a closure called from Rust (`zend_call_function`) runs on C's
/// ops: not yet (see [`Vm::zend_op_array_for`]).
const CLOSURES_FROM_RUST_ON_ZEND: bool = true;

/// What [`Vm::forwarded_method`] found.
pub(crate) struct Forwarded {
    /// The object that has the method: the call's `$this`.
    pub(crate) object: Obj,
    pub(crate) method: Rc<Method>,
    /// Whether the method is the object's `__call()`.
    pub(crate) magic: bool,
}

impl Vm {
    /// Returns true if execution observers are active.
    #[inline(always)]
    pub(crate) fn has_observers(&self) -> bool {
        self.observer.enabled
    }

    /// Display name of a function for messages (`A::m`, `foo`):
    /// `get_function_or_method_name`. A closure is named after its bound
    /// scope like a method (`K::{closure:K::mk():3}`, `Closure::{closure:…}`
    /// for an object bound without a scope); only an unscoped one prints
    /// its bare name.
    #[allow(clippy::unused_self)] // method-style API used across the VM
    /// `Class::method` (or `function`) as error messages name it: the full
    /// class name, so an anonymous class keeps its NUL byte and the file and
    /// line after it (GH-25352).
    pub(crate) fn func_display(&self, func: &Func, scope: Option<&Rc<Class>>) -> String {
        let name = func.name().to_string_lossy();
        match scope {
            Some(c) => format!("{}::{}", c.name.to_string_lossy(), name),
            None => name,
        }
    }

    // ------------------------------------------------------------------
    // INIT
    // ------------------------------------------------------------------

    /// Returns an argument buffer to the pool, keeping larger capacities when
    /// small Rust-origin callback buffers compete with prewarmed buffers.
    #[inline]
    pub(crate) fn put_arg_vec(&mut self, mut v: Vec<Value>) {
        if v.capacity() > 0 && v.capacity() <= 256 {
            v.clear();
            if self.call_bufs.args.len() < 4 {
                self.call_bufs.args.push(v);
            } else if let Some(smallest) = self
                .call_bufs
                .args
                .iter_mut()
                .min_by_key(|buffer| buffer.capacity())
            {
                if smallest.capacity() < v.capacity() {
                    *smallest = v;
                }
            }
        }
    }

    /// Returns a ZPP value buffer to the pool.
    #[inline]
    pub(crate) fn put_val_vec(&mut self, mut v: Vec<Value>) {
        if v.capacity() > 0 && v.capacity() <= 256 && self.call_bufs.values.len() < 4 {
            v.clear();
            self.call_bufs.values.push(v);
        }
    }

    /// Returns a ZPP passed-flag buffer to the pool.
    #[inline]
    pub(crate) fn put_bool_vec(&mut self, mut v: Vec<bool>) {
        if v.capacity() > 0 && v.capacity() <= 256 && self.call_bufs.passed.len() < 4 {
            v.clear();
            self.call_bufs.passed.push(v);
        }
    }

    /// `zend_init_dynamic_call_*` for C's `ZEND_INIT_DYNAMIC_CALL`: the
    /// call a callee value makes (a closure's from its data, a string or
    /// array callable resolved, the errors), marked dynamic.
    /// php-src's count of string argument `s` of a builtin call
    /// (`zend_test_refcount()`): `debug_zval_dump()`'s, without the
    /// caller's own copy of it (`own`) and the builtin protocol's.
    #[must_use]
    pub fn sent_string_refcount(&self, s: &ZStr, own: usize) -> usize {
        let protocol_copy = usize::from(
            self.running_bare_icall().is_none()
                && (self.current_execute_data.is_null()
                    || self.zend_direct_icall_ex != self.current_execute_data),
        );
        crate::builtins::dump::sent_string_refcount(self, s, own + protocol_copy)
    }

    /// Whether the running builtin call `args` is the frameless form
    /// (`ZEND_FRAMELESS_ICALL_*`'s fallback to the handler) rather than a
    /// call through a frame: `min`/`max` of two arguments differ between the
    /// two on ties.
    #[must_use]
    pub fn in_frameless_icall(&self, args: &crate::func::Args) -> bool {
        self.running_bare_icall().is_some_and(|b| {
            args.func
                .as_ref()
                .is_some_and(|f| std::ptr::eq(Rc::as_ptr(f), b.func))
        })
    }

    /// [`Vm::zend_bare_icall`] while it is the running function
    /// (`zend_active_function_ex`: the current frame's op is the frameless
    /// call): no old frame pushed since it began, and the frame that made
    /// it current. A callback it makes, a builtin called with a frame
    /// from there, or another fiber has another frame current.
    #[inline]
    #[must_use]
    pub(crate) fn running_bare_icall(&self) -> Option<crate::vm::BareIcall> {
        let b = self.zend_bare_icall;
        (!b.func.is_null()
            && b.depth == self.frames.len()
            && std::ptr::eq(b.caller, self.current_execute_data))
        .then_some(b)
    }

    pub(crate) fn zend_init_dynamic_call(&mut self, callee: &Value) -> VmResult<PendingCall> {
        let callee = callee.deref();
        if let Some(o) = callee.as_object() {
            if let Some(mut call) = self.closure_user_call(o).or_else(|| self.closure_call(o)) {
                call.dynamic = true;
                return Ok(call);
            }
        }
        let mut call = self.resolve_dyn_callable(&callee)?;
        call.dynamic = true;
        Ok(call)
    }

    /// `zend_init_dynamic_call_string` / `_array`: like
    /// [`Vm::resolve_callable_for_call`], but a `"C::m"` / `["C", "m"]`
    /// callee never borrows the caller's `$this` (a non-static method, or
    /// the `__call` trampoline, "cannot be called statically"), and the
    /// method name of `[$obj, "P::m"]` is looked up whole by the object's
    /// `get_method` handler (an undefined method, or `__call("P::m")`):
    /// only `zend_is_callable_ex` splits such names, for `call_user_func()`
    /// and `Z_PARAM_FUNC`.
    fn resolve_dyn_callable(&mut self, callee: &Value) -> VmResult<PendingCall> {
        let class_method = match callee.kind() {
            Kind::Str(s) => find_double_colon(s.as_bytes()).map(|p| {
                (
                    ZStr::from(&s.as_bytes()[..p]),
                    ZStr::from(&s.as_bytes()[p + 2..]),
                )
            }),
            Kind::Array(a) if a.len() == 2 => {
                let target = a.get(&ArrayKey::Int(0)).map(Value::deref);
                let method = a.get(&ArrayKey::Int(1)).map(Value::deref);
                match (
                    target.as_ref().map(Value::kind),
                    method.as_ref().map(Value::kind),
                ) {
                    (Some(Kind::Str(c)), Some(Kind::Str(m))) => Some((c.clone(), m.clone())),
                    (Some(Kind::Object(o)), Some(Kind::Str(m)))
                        if find_double_colon(m.as_bytes()).is_some() =>
                    {
                        return self.method_call(o, m);
                    }
                    _ => None,
                }
            }
            _ => None,
        };
        let Some((cls_name, m)) = class_method else {
            if let Owned::Object(o) = callee.deref().into_owned() {
                if let Some(c) = self.closure_user_call(&o) {
                    return Ok(c);
                }
            }
            return self.resolve_callable_for_call(callee);
        };
        let cls = self.lookup_class_or_error(&cls_name)?;
        self.static_method_call_ex(&cls, &m, false, false)
    }

    /// Resolves a callable value for a dynamic call (`$f()`).
    pub(crate) fn resolve_callable_for_call(&mut self, callee: &Value) -> VmResult<PendingCall> {
        match callee.kind() {
            Kind::Str(s) => {
                if let Some(p) = find_double_colon(s.as_bytes()) {
                    let cls_name = ZStr::from(&s.as_bytes()[..p]);
                    let m = ZStr::from(&s.as_bytes()[p + 2..]);
                    let cls = self.lookup_class_or_error(&cls_name)?;
                    return self.static_method_call(&cls, &m, false);
                }
                let name = s.as_bytes().strip_prefix(b"\\").unwrap_or(s.as_bytes());
                let f = if name.iter().any(u8::is_ascii_uppercase) {
                    let lc = name.to_ascii_lowercase();
                    self.functions.get(lc.as_slice()).cloned()
                } else {
                    self.functions.get(name).cloned()
                };
                match f {
                    Some(f) => Ok(PendingCall::new(f)),
                    None => Err(self.make_throw(
                        "Error",
                        &format!(
                            "Call to undefined function {}()",
                            crate::errors::diag(s.as_bytes())
                        ),
                    )),
                }
            }
            Kind::Array(a) => {
                if a.len() != 2 {
                    std::hint::cold_path();
                    return Err(
                        self.make_throw("Error", "Array callback must have exactly two elements")
                    );
                }
                let (Some(target), Some(method)) =
                    (a.get(&ArrayKey::Int(0)), a.get(&ArrayKey::Int(1)))
                else {
                    std::hint::cold_path();
                    return Err(
                        self.make_throw("Error", "Array callback has to contain indices 0 and 1")
                    );
                };
                let target = target.deref();
                let method = method.deref();
                // `zend_init_dynamic_call_array`: the target is checked
                // before the method name.
                if !target.ty_in(php_runtime::tymask::OBJECT | php_runtime::tymask::STRING) {
                    std::hint::cold_path();
                    return Err(self.make_throw(
                        "Error",
                        "First array member is not a valid class name or object",
                    ));
                }
                let Owned::Str(m) = method.into_owned() else {
                    std::hint::cold_path();
                    return Err(
                        self.make_throw("Error", "Second array member is not a valid method")
                    );
                };
                match target.into_owned() {
                    Owned::Object(o) => {
                        if let Some(p) = find_double_colon(m.as_bytes()) {
                            // `[$obj, 'parent::m']` split like
                            // `zend_is_callable_ex` does: reached by the
                            // callers that do not resolve through it yet
                            // (`Fiber`) and by [`Vm::call_value`]'s error
                            // path (no parent class).
                            let cn = ZStr::from(&m.as_bytes()[..p]);
                            let mn = ZStr::from(&m.as_bytes()[p + 2..]);
                            let cls = if cn.eq_ignore_ascii_case(b"parent") {
                                object::class_of(&o).parent.clone().ok_or_else(|| {
                                    self.make_throw("Error", "Cannot use \"parent\" when current class scope has no parent")
                                })?
                            } else {
                                self.lookup_class_or_error(&cn)?
                            };
                            let mut c = self.method_call_on(&o, &cls, &mn, None)?;
                            c.called = Some(object::class_of(&o).clone());
                            return Ok(c);
                        }
                        self.method_call(&o, &m)
                    }
                    Owned::Str(cn) => {
                        let cls = self.lookup_class_or_error(&cn)?;
                        self.static_method_call(&cls, &m, false)
                    }
                    _ => Err(self.make_throw(
                        "Error",
                        "First array member is not a valid class name or object",
                    )),
                }
            }
            Kind::Object(o) => {
                if let Some(c) = self.closure_user_call(o) {
                    return Ok(c);
                }
                if let Some(c) = self.closure_call(o) {
                    return Ok(c);
                }
                let cls = object::class_of(o).clone();
                match cls.magic.invoke.clone() {
                    Some(m) => Ok(PendingCall {
                        this: Some(o.clone()),
                        scope: Some(m.scope()),
                        called: Some(cls),
                        ..PendingCall::new(m.func.clone())
                    }),
                    None => Err(self.make_throw(
                        "Error",
                        &format!(
                            "Object of type {} is not callable",
                            object::display_name(&cls.name)
                        ),
                    )),
                }
            }
            _ => Err(self.make_throw(
                "Error",
                &format!("Value of type {} is not callable", callee.type_name()),
            )),
        }
    }

    /// Whether `scope` may call method `m`.
    pub(crate) fn can_access_method(&self, m: &Method, scope: Option<&Rc<Class>>) -> bool {
        match m.visibility() {
            flags::PUBLIC => true,
            flags::PRIVATE => scope.is_some_and(|s| Rc::ptr_eq(s, &m.scope())),
            _ => {
                let Some(s) = scope else {
                    return false;
                };
                let root = m.proto_scope.upgrade().unwrap_or_else(|| m.scope());
                s.is_subclass_of(&root) || root.is_subclass_of(s) || {
                    let ms = m.scope();
                    s.is_subclass_of(&ms) || ms.is_subclass_of(s)
                }
            }
        }
    }

    /// Prepares `$obj->name()`.
    pub(crate) fn method_call(&mut self, o: &Obj, name: &ZStr) -> VmResult<PendingCall> {
        let cls = object::class_of(o).clone();
        // Native `get_method` handler (e.g. SPL's "wasn't initialized
        // properly" check before any method runs).
        if let Some(f) = cls.hooks.as_ref().and_then(|h| h.get_method) {
            f(self, o, name)?;
        }
        if name.eq_ignore_ascii_case(b"__invoke") {
            if let Some(mut call) = self.closure_user_call(o) {
                call.set_invoked(o);
                return Ok(call);
            }
        }
        // The run-time cache of `ZEND_INIT_METHOD_CALL`.
        let scope = self.scope();
        if let Some(m) = self.call_bufs.methods.get(&cls, scope.as_ref(), name) {
            return Ok(self.pending_for_method(&m, Some(o.clone()), cls));
        }
        self.method_call_on(o, &cls, name, None)
    }

    /// [`Vm::method_call`] past its hook, `__invoke` and cache checks: the
    /// method `zend_std_get_method` finds for `name` on `o` (of class
    /// `cls`) called from the current scope. `known_lc` is the name in
    /// lower case when the caller has it (a call site's second literal).
    pub(crate) fn method_call_on(
        &mut self,
        o: &Obj,
        cls: &Rc<Class>,
        name: &ZStr,
        known_lc: Option<&ZStr>,
    ) -> VmResult<PendingCall> {
        let scope = self.scope();
        // The name lower-cased on the stack (the method tables' keys): a
        // call `__call()` answers is never cached, so this runs on each one.
        let mut buf = [0u8; 64];
        let long;
        let lc: &[u8] = if let Some(lc) = known_lc {
            lc.as_bytes()
        } else if !name.as_bytes().iter().any(u8::is_ascii_uppercase) {
            name.as_bytes()
        } else if let Some(dst) = buf.get_mut(..name.len()) {
            for (d, s) in dst.iter_mut().zip(name.as_bytes()) {
                *d = s.to_ascii_lowercase();
            }
            dst
        } else {
            long = name.to_ascii_lowercase();
            long.as_bytes()
        };
        // Only a lookup for the object's own class is cached: the private
        // method rule below depends on it.
        let cacheable = Rc::ptr_eq(cls, object::class_of(o));
        let found = cls.methods.get(lc);
        // A private method of the calling scope takes precedence. When the
        // class's own entry is declared in that scope, the scope's entry
        // is that method, so it is not looked up again.
        if let Some(s) = scope
            .as_ref()
            .filter(|s| !found.is_some_and(|m| m.is_scope(s)))
        {
            if let Some(m) = s.methods.get(lc) {
                if m.visibility() == flags::PRIVATE
                    && Rc::ptr_eq(&m.scope(), s)
                    && object::class_of(o).is_subclass_of(s)
                {
                    if cacheable {
                        self.call_bufs.methods.insert(cls, Some(s), name, m);
                    }
                    return Ok(self.pending_for_method(
                        m,
                        Some(o.clone()),
                        object::class_of(o).clone(),
                    ));
                }
            }
        }
        if let Some(m) = found.cloned() {
            if self.can_access_method(&m, scope.as_ref()) {
                if cacheable {
                    self.call_bufs.methods.insert(cls, scope.as_ref(), name, &m);
                }
                return Ok(self.pending_for_method(
                    &m,
                    Some(o.clone()),
                    object::class_of(o).clone(),
                ));
            }
            if let Some(callm) = cls.magic.call.clone() {
                return Ok(self.magic_call(&callm, Some(o.clone()), cls.clone(), name));
            }
            return Err(self.inaccessible_method(&m, name, scope.as_ref()));
        }
        if let Some(c) = self.closure_method_call(o, lc) {
            return Ok(c);
        }
        if let Some(callm) = cls.magic.call.clone() {
            return Ok(self.magic_call(&callm, Some(o.clone()), cls.clone(), name));
        }
        if let Some(m) = self.extra_method(o, cls, name) {
            return Ok(self.pending_for_method(&m, Some(o.clone()), object::class_of(o).clone()));
        }
        if let Some(f) = self.forwarded_method(o, cls, name)? {
            // (`called_scope` was `obj->ce` before the handler ran: a static
            // method is called on the class of `o`.)
            let of = if f.method.is_static() { o } else { &f.object };
            let called = object::class_of(of).clone();
            return Ok(if f.magic {
                self.magic_call(&f.method, Some(f.object), called, name)
            } else {
                self.pending_for_method(&f.method, Some(f.object), called)
            });
        }
        Err(self.make_throw(
            "Error",
            &format!(
                "Call to undefined method {}::{}()",
                crate::errors::diag(object::display_name(&cls.name).as_bytes()),
                crate::errors::diag(name.as_bytes())
            ),
        ))
    }

    /// The rest of an object's `get_method` handler once
    /// `zend_std_get_method` found nothing ([`ClassHooks::extra_method`],
    /// e.g. PDO's driver methods): asked only for the object's own class
    /// and when that class has no `__call` (whose trampoline
    /// `zend_std_get_method` would have returned).
    ///
    /// [`ClassHooks::extra_method`]: crate::ext::ClassHooks::extra_method
    #[cold]
    #[inline(never)]
    pub(crate) fn extra_method(
        &mut self,
        o: &Obj,
        cls: &Rc<Class>,
        name: &ZStr,
    ) -> Option<Rc<Method>> {
        if !Rc::ptr_eq(cls, object::class_of(o)) || cls.magic.call.is_some() {
            return None;
        }
        let f = cls.hooks.as_ref().and_then(|h| h.extra_method)?;
        f(self, o, name)
    }

    /// `zend_bad_method_call`: the method's declaring scope and the name as
    /// spelled by the caller.
    #[cold]
    #[inline(never)]
    fn inaccessible_method(
        &mut self,
        m: &Method,
        name: &ZStr,
        scope: Option<&Rc<Class>>,
    ) -> crate::vm::Throw {
        let vis = if m.visibility() == flags::PRIVATE {
            "private"
        } else {
            "protected"
        };
        self.make_throw(
            "Error",
            &format!(
                "Call to {vis} method {}::{}() from {}",
                m.scope().name.to_string_lossy(),
                name.to_string_lossy(),
                scope_display(scope)
            ),
        )
    }

    /// The rest of the `get_method` handler of a class that looks for the
    /// methods it does not have in another object
    /// ([`ClassHooks::forward_methods_to`]: `spl_dual_it_get_method`), asked
    /// as [`Vm::extra_method`] is: the method there, or in the object that
    /// one hands its calls on to.
    ///
    /// [`ClassHooks::forward_methods_to`]: crate::ext::ClassHooks::forward_methods_to
    #[cold]
    #[inline(never)]
    pub(crate) fn forwarded_method(
        &mut self,
        o: &Obj,
        cls: &Rc<Class>,
        name: &ZStr,
    ) -> VmResult<Option<Forwarded>> {
        if !Rc::ptr_eq(cls, object::class_of(o)) {
            return Ok(None);
        }
        let mut at = o.clone();
        // (An iterator that holds itself ends C's stack.)
        for _ in 0..1000 {
            let cls = object::class_of(&at);
            let forward = cls.hooks.as_ref().and_then(|h| h.forward_methods_to);
            let Some(forward) = forward.filter(|_| cls.magic.call.is_none()) else {
                return Ok(None);
            };
            let Some(object) = forward(self, &at)? else {
                return Ok(None);
            };
            let inner = object::class_of(&object).clone();
            let found = |method: &Rc<Method>, magic| {
                Ok(Some(Forwarded {
                    object: object.clone(),
                    method: method.clone(),
                    magic,
                }))
            };
            // `zend_hash_find_ptr(&ce->function_table, method)`: a name
            // written in lower case, whoever may call the method.
            if let Some(m) = inner.methods.get(name.as_bytes()) {
                return found(m, false);
            }
            // The object's own `get_method`: `zend_std_get_method` first.
            if let Some(check) = inner.hooks.as_ref().and_then(|h| h.get_method) {
                check(self, &object, name)?;
            }
            let lc = name.to_ascii_lowercase();
            let scope = self.scope();
            let private = scope
                .as_ref()
                .filter(|s| inner.is_subclass_of(s))
                .and_then(|s| s.methods.get(&lc).filter(|m| m.is_scope(s)))
                .filter(|m| m.visibility() == flags::PRIVATE);
            let own = inner.methods.get(&lc);
            if let Some(m) =
                private.or_else(|| own.filter(|m| self.can_access_method(m, scope.as_ref())))
            {
                return found(m, false);
            }
            if let Some(m) = &inner.magic.call {
                return found(m, true);
            }
            if let Some(m) = own {
                return Err(self.inaccessible_method(m, name, scope.as_ref()));
            }
            if let Some(m) = self.extra_method(&object, &inner, name) {
                return found(&m, false);
            }
            at = object;
        }
        Ok(None)
    }

    fn pending_for_method(
        &self,
        m: &Rc<Method>,
        this: Option<Obj>,
        called: Rc<Class>,
    ) -> PendingCall {
        let is_static = m.is_static() && m.flags & flags::STATIC_KEEPS_THIS == 0;
        PendingCall {
            this: if is_static { None } else { this },
            scope: Some(m.scope()),
            called: Some(called),
            ..PendingCall::new(m.func.clone())
        }
    }

    /// `X::__construct()` on an inaccessible private constructor
    /// (`ZEND_INIT_STATIC_METHOD_CALL` with an unused op2): "Cannot call
    /// private `X::`__`construct()`" unless `$this` is exactly the constructor's
    /// class.
    #[cold]
    fn private_ctor_call_error(
        &mut self,
        cls: &Rc<Class>,
        m: &Method,
        this: Option<&Obj>,
        lc: &ZStr,
    ) -> Option<Throw> {
        if lc.as_bytes() != b"__construct" || m.visibility() != flags::PRIVATE {
            return None;
        }
        if this.is_some_and(|t| Rc::ptr_eq(object::class_of(t), &m.scope())) {
            return None;
        }
        Some(self.make_throw(
            "Error",
            &format!(
                "Cannot call private {}::__construct()",
                object::display_name(&cls.name)
            ),
        ))
    }

    fn magic_call(
        &self,
        m: &Rc<Method>,
        this: Option<Obj>,
        called: Rc<Class>,
        name: &ZStr,
    ) -> PendingCall {
        PendingCall {
            this,
            scope: Some(m.scope()),
            called: Some(called),
            extra: crate::vm::PendingCallExtra::magic(trampoline_name(name)),
            ..PendingCall::new(m.func.clone())
        }
    }

    /// Prepares `Class::name()`.
    pub(crate) fn static_method_call(
        &mut self,
        cls: &Rc<Class>,
        name: &ZStr,
        forward: bool,
    ) -> VmResult<PendingCall> {
        self.static_method_call_ex(cls, name, forward, true)
    }

    /// [`Vm::static_method_call`]; `use_this: false` is a dynamic call's
    /// `zend_std_get_static_method` without object forwarding.
    #[allow(clippy::too_many_lines)] // zend_std_get_static_method, one lookup order
    fn static_method_call_ex(
        &mut self,
        cls: &Rc<Class>,
        name: &ZStr,
        forward: bool,
        use_this: bool,
    ) -> VmResult<PendingCall> {
        let scope = self.scope();
        let (this, cur_called) = if self.zend_on_top() {
            // The innermost user frame is on C's ops: its `EX(This)`.
            // SAFETY: the chain of live frames on C's ops.
            unsafe {
                (
                    crate::zend_execute::frame_user_this(self.current_execute_data),
                    crate::zend_execute::frame_called(self, self.current_execute_data),
                )
            }
        } else {
            let f = self
                .frames
                .iter()
                .rev()
                .find(|f| f.kind() != FrameKind::Builtin);
            (
                f.and_then(|f| f.this().cloned()),
                f.and_then(|f| f.called().cloned()),
            )
        };
        let lc = if name.as_bytes().iter().any(u8::is_ascii_uppercase) {
            name.to_ascii_lowercase()
        } else {
            name.clone()
        };
        let found = cls.methods.get(&lc).cloned();
        let m = match found {
            Some(m) if self.can_access_method(&m, scope.as_ref()) => m,
            other => {
                if let Some(m) = &other {
                    if let Some(e) = self.private_ctor_call_error(cls, m, this.as_ref(), &lc) {
                        return Err(e);
                    }
                }
                // __call in object context, else __callStatic
                // (`get_static_method_fallback`): the top-level `__call()`
                // of `$this`'s class is favoured over the named class's.
                if let Some(t) = &this {
                    if cls.magic.call.is_some() && object::class_of(t).is_subclass_of(cls) {
                        if let Some(callm) = object::class_of(t).magic.call.clone() {
                            if !use_this {
                                // The (non-static) trampoline needs `$this`.
                                return Err(self.make_throw(
                                    "Error",
                                    &format!(
                                        "Non-static method {}::{}() cannot be called statically",
                                        object::display_name(&callm.scope().name),
                                        name.to_string_lossy()
                                    ),
                                ));
                            }
                            return Ok(self.magic_call(
                                &callm,
                                Some(t.clone()),
                                object::class_of(t).clone(),
                                name,
                            ));
                        }
                    }
                }
                if let Some(cs) = cls.magic.call_static.clone() {
                    // `zend_get_call_trampoline_func` copies
                    // `ZEND_ACC_ABSTRACT`: an interface's or abstract
                    // class's `__callStatic` cannot be called (GH-17718).
                    if cs.is_abstract() {
                        std::hint::cold_path();
                        return Err(self.abstract_method_error(&cs.scope(), name));
                    }
                    // The trampoline forwards the called scope like a
                    // resolved static method would.
                    let called = forwarded_called(cur_called, cls, forward);
                    return Ok(self.magic_call(&cs, None, called, name));
                }
                return Err(match other {
                    Some(m) => {
                        let vis = if m.visibility() == flags::PRIVATE {
                            "private"
                        } else {
                            "protected"
                        };
                        self.make_throw(
                            "Error",
                            &format!(
                                "Call to {vis} method {}::{}() from {}",
                                m.scope().name.to_string_lossy(),
                                name.to_string_lossy(),
                                scope_display(scope.as_ref())
                            ),
                        )
                    }
                    None => self.make_throw(
                        "Error",
                        &format!(
                            "Call to undefined method {}::{}()",
                            crate::errors::diag(object::display_name(&cls.name).as_bytes()),
                            crate::errors::diag(name.as_bytes())
                        ),
                    ),
                });
            }
        };
        if m.is_abstract() {
            std::hint::cold_path();
            return Err(self.abstract_method_error(&m.scope(), &m.name));
        }
        if m.is_static() {
            let called = forwarded_called(cur_called, cls, forward);
            return Ok(PendingCall {
                scope: Some(m.scope()),
                called: Some(called),
                ..PendingCall::new(m.func.clone())
            });
        }
        // Non-static method: needs a compatible $this.
        if let Some(t) = this.filter(|_| use_this) {
            if object::class_of(&t).is_subclass_of(cls) {
                let called = object::class_of(&t).clone();
                return Ok(PendingCall {
                    this: Some(t),
                    scope: Some(m.scope()),
                    called: Some(called),
                    ..PendingCall::new(m.func.clone())
                });
            }
        }
        Err(self.make_throw(
            "Error",
            &format!(
                "Non-static method {}::{}() cannot be called statically",
                object::display_name(&m.scope().name),
                m.name
            ),
        ))
    }

    /// A first-class callable of a static method written in a constant
    /// expression (`zend_ast_evaluate`'s `ZEND_AST_STATIC_CALL`): the
    /// method of class `cls` named `name`, found in the class's own table
    /// and accessible from the scope the expression is evaluated in (never
    /// the `__callStatic` trampoline: "Creating a callable for the magic
    /// __callStatic() method is not supported in constant expressions"),
    /// static and not abstract. The call its closure is made of
    /// (`zend_create_fake_closure(result, fptr, fptr->common.scope,
    /// called_scope, NULL)`).
    pub(crate) fn const_expr_static_fcc(
        &mut self,
        cls: &Rc<Class>,
        name: &ZStr,
    ) -> VmResult<PendingCall> {
        const MAGIC: &str = "Creating a callable for the magic __callStatic() method is not \
                             supported in constant expressions";
        let scope = self.scope();
        let lc = name.to_ascii_lowercase();
        let m = match cls.methods.get(&lc).cloned() {
            Some(m) if self.can_access_method(&m, scope.as_ref()) => m,
            Some(_) | None if cls.magic.call_static.is_some() => {
                return Err(self.make_throw("Error", MAGIC));
            }
            // `zend_bad_method_call`.
            Some(m) => {
                let vis = if m.visibility() == flags::PRIVATE {
                    "private"
                } else {
                    "protected"
                };
                return Err(self.make_throw(
                    "Error",
                    &format!(
                        "Call to {vis} method {}::{}() from {}",
                        m.scope().name.to_string_lossy(),
                        name.to_string_lossy(),
                        scope_display(scope.as_ref())
                    ),
                ));
            }
            // `zend_undefined_method`.
            None => {
                return Err(self.make_throw(
                    "Error",
                    &format!(
                        "Call to undefined method {}::{}()",
                        crate::errors::diag(object::display_name(&cls.name).as_bytes()),
                        crate::errors::diag(name.as_bytes())
                    ),
                ));
            }
        };
        // `zend_non_static_method_call`.
        if m.func.flags() & flags::STATIC == 0 {
            return Err(self.make_throw(
                "Error",
                &format!(
                    "Non-static method {}::{}() cannot be called statically",
                    object::display_name(&m.scope().name),
                    m.name
                ),
            ));
        }
        if m.is_abstract() {
            return Err(self.abstract_method_error(&m.scope(), name));
        }
        let call = PendingCall {
            scope: Some(m.scope()),
            called: Some(cls.clone()),
            ..PendingCall::new(m.func.clone())
        };
        // "Calling static trait method T::m is deprecated".
        self.static_trait_method_deprecation(cls, name, &call)?;
        Ok(call)
    }

    /// `zend_abstract_method_call`.
    #[cold]
    fn abstract_method_error(&mut self, scope: &Class, name: &ZStr) -> Throw {
        self.make_throw(
            "Error",
            &format!(
                "Cannot call abstract method {}::{}()",
                object::display_name(&scope.name),
                name.to_string_lossy()
            ),
        )
    }

    /// `zend_std_get_static_method`'s deprecation of a static call to a
    /// trait's method (or its `__callStatic` trampoline), which is scoped
    /// to the trait itself.
    pub(crate) fn static_trait_method_deprecation(
        &mut self,
        cls: &Rc<Class>,
        name: &ZStr,
        call: &PendingCall,
    ) -> VmResult<()> {
        if !cls.is_trait() {
            return Ok(());
        }
        let fname = match call.magic_name() {
            Some(n) => n.clone(),
            None => cls
                .find_method(name.as_bytes())
                .map_or_else(|| name.clone(), |m| m.name.clone()),
        };
        self.error(
            crate::errors::level::DEPRECATED,
            &format!(
                "Calling static trait method {}::{fname} is deprecated, it should only be called on a class using the trait",
                object::display_name(&cls.name)
            ),
        )
    }

    /// The constructor's call `new` begins for object `o` of `cls`
    /// (`get_constructor`: the access check of a non-public one), `None`
    /// for a class without one (`ZEND_NEW` on C's ops).
    pub(crate) fn constructor_call(
        &mut self,
        cls: &Rc<Class>,
        o: &Obj,
    ) -> VmResult<Option<PendingCall>> {
        let Some(ctor) = cls.magic.construct.clone() else {
            return Ok(None);
        };
        if ctor.visibility() != flags::PUBLIC {
            self.check_ctor_access(&ctor, o)?;
        }
        let is_static = ctor.is_static() && ctor.flags & flags::STATIC_KEEPS_THIS == 0;
        let scope = if std::rc::Weak::as_ptr(&ctor.scope) == Rc::as_ptr(cls) {
            Some(cls.clone())
        } else {
            Some(ctor.scope())
        };
        Ok(Some(PendingCall {
            this: if is_static { None } else { Some(o.clone()) },
            scope,
            called: Some(cls.clone()),
            is_ctor: true,
            ..PendingCall::new(ctor.func.clone())
        }))
    }

    /// The scope check of a non-public constructor called by `new`.
    #[cold]
    #[inline(never)]
    fn check_ctor_access(&mut self, ctor: &Method, o: &Obj) -> VmResult<()> {
        let scope = self.scope();
        if !self.can_access_method(ctor, scope.as_ref()) {
            // zend_std_get_constructor: zend_object_store_ctor_failed()
            // (GH-14456), so the destructor never runs.
            let d = object::data(o);
            d.flags.set(d.flags.get() | object::oflags::DESTRUCTED);
            let vis = if ctor.visibility() == flags::PRIVATE {
                "private"
            } else {
                "protected"
            };
            return Err(self.make_throw(
                "Error",
                &format!(
                    "Call to {vis} {}::{}() from {}",
                    ctor.scope().name.to_string_lossy(),
                    ctor.name,
                    scope_display(scope.as_ref())
                ),
            ));
        }
        Ok(())
    }

    // ------------------------------------------------------------------
    // SEND
    // ------------------------------------------------------------------
}

impl Vm {
    // ------------------------------------------------------------------
    // DO_FCALL
    // ------------------------------------------------------------------

    /// `zend_nodiscard_function`.
    pub(crate) fn check_nodiscard_call(&mut self, call: &PendingCall) -> VmResult<()> {
        let (attrs, code) = match &call.func {
            Func::User(uf) => (uf.attributes.to_vec(), crate::errors::level::USER_WARNING),
            Func::Builtin(b) => {
                // Stub attributes (`zend_add_function_attribute`), keyed
                // like `builtin_key`: lowercase `name` or `class::method`.
                let name = b.name.as_bytes().to_ascii_lowercase();
                let key = match &call.scope {
                    Some(sc) => {
                        let mut k = sc.lc_name.as_bytes().to_vec();
                        k.extend_from_slice(b"::");
                        k.extend_from_slice(&name);
                        ZStr::from(k)
                    }
                    None => ZStr::from(name),
                };
                let attrs = self
                    .builtin_attributes
                    .get(&key)
                    .map(|v| (**v).clone())
                    .unwrap_or_default();
                (attrs, crate::errors::level::WARNING)
            }
        };
        let mut suffix = Vec::new();
        if let Some(info) = attrs
            .iter()
            .find(|a| a.name.eq_ignore_ascii_case(b"NoDiscard"))
        {
            if !info.args.is_empty() {
                if let Some(cls) = self.find_class(b"NoDiscard") {
                    let info = info.clone();
                    let o = self.attribute_object(&info, &cls, call.scope.as_ref())?;
                    if let Ok(Kind::Str(m)) =
                        self.get_property(&o, "message").as_ref().map(Value::kind)
                    {
                        if !m.is_empty() {
                            suffix.extend_from_slice(b", ");
                            suffix.extend_from_slice(m.as_bytes());
                        }
                    }
                }
            }
        }
        let name = match (call.magic_name(), &call.scope) {
            // The __call/__callStatic trampoline carries the called name.
            (Some(m), Some(sc)) => {
                format!(
                    "{}::{}",
                    crate::object::display_name(&sc.name),
                    m.to_string_lossy()
                )
            }
            _ => self.func_display(&call.func, call.scope.as_ref()),
        };
        let kind = if call.scope.is_some() {
            "method"
        } else {
            "function"
        };
        let mut msg = format!(
            "The return value of {kind} {name}() should either be used or intentionally ignored by casting it as (void)"
        )
        .into_bytes();
        msg.extend_from_slice(&suffix);
        self.error_bytes(code, &msg)
    }

    /// `get_deprecation_suffix_from_attribute()` instantiates the
    /// `#[\Deprecated]` attribute of an internal function too; the suffix
    /// of a builtin is precomputed, so its constructor call is only made
    /// where it is observable (observers).
    #[cold]
    #[inline(never)]
    fn observe_deprecated_attribute(&mut self) -> VmResult<()> {
        if let Some(cls) = self.find_class(b"Deprecated") {
            self.construct_with(&cls, Vec::new(), Vec::new())?;
        }
        Ok(())
    }

    pub(crate) fn check_deprecated_call(&mut self, call: &PendingCall) -> VmResult<()> {
        if call.func.flags() & flags::DEPRECATED != 0 {
            // (Raised for the trampoline this call was, named as called.)
            if std::mem::take(&mut self.trampoline_deprecation_raised) {
                return Ok(());
            }
            // `zend_deprecated_function`.
            let (suffix, scope, code) = match &call.func {
                Func::User(uf) => {
                    let scope = call.scope.clone();
                    let suffix = self.deprecation_suffix(&uf.attributes, scope.as_ref())?;
                    // (A trampoline's closure is an internal function.)
                    let code = if call.is_magic_closure() {
                        crate::errors::level::DEPRECATED
                    } else {
                        crate::errors::level::USER_DEPRECATED
                    };
                    (suffix, scope, code)
                }
                Func::Builtin(b) => {
                    let suffix = self
                        .builtin_deprecations
                        .get(&b.name.to_ascii_lowercase())
                        .cloned()
                        .unwrap_or_default();
                    if !suffix.is_empty() && self.observer.enabled {
                        self.observe_deprecated_attribute()?;
                    }
                    (suffix, call.scope.clone(), crate::errors::level::DEPRECATED)
                }
            };
            // `$closure->__invoke()`: the internal method's notice first
            // (`zend_get_closure_invoke_method` keeps the flag), then the
            // closure's, which it calls.
            let invoke = matches!(&call.func, Func::User(_)) && call.invoked().is_some();
            if invoke {
                let mut msg = b"Method Closure::__invoke() is deprecated".to_vec();
                msg.extend_from_slice(&suffix);
                self.error_bytes(crate::errors::level::DEPRECATED, &msg)?;
            }
            let name = match (call.magic_name(), &scope) {
                // The __call/__callStatic trampoline carries the called name.
                (Some(m), Some(sc)) if !invoke || call.is_magic_trampoline() => {
                    format!(
                        "{}::{}",
                        crate::object::display_name(&sc.name),
                        m.to_string_lossy()
                    )
                }
                _ => self.func_display(&call.func, scope.as_ref()),
            };
            let kind = if call.scope.is_some() {
                "Method"
            } else {
                "Function"
            };
            let mut msg =
                php_runtime::message::bytes(&format!("{kind} {name}() is deprecated")).into_owned();
            msg.extend_from_slice(&suffix);
            self.error_bytes(code, &msg)?;
        }
        Ok(())
    }

    /// Pushes the frame of a user function call (`ZEND_DO_UCALL`:
    /// `zend_vm_stack_push_call_frame` + `i_init_func_execute_data`).
    ///
    /// The pending call's parts move into the frame, which is set up where
    /// it lives on the frame stack: a `Frame` is a few hundred bytes and
    /// every move of one is a `memcpy`, so a pooled frame is copied once
    /// (pool to stack, [`move_last_frame`]) and initialised in place, and
    /// the arguments move straight into their compiled variables
    /// ([`init_cvs`]), as php-src's SEND ops store them in the callee frame.
    /// `uf` is the user function `call.func` holds.
    pub(crate) fn push_user_call(
        &mut self,
        mut call: PendingCall,
        ret: RetTarget,
        caller_strict: bool,
        from_internal: bool,
    ) -> VmResult<()> {
        if self.frames.len() > 50_000 {
            // A backstop like `execute`'s nesting limit: php-src would have
            // hit its native stack limit by now, so the error is
            // `zend_call_stack_size_error()`'s. The error object is created
            // before the arguments are released (object handle reuse is
            // observable); the rest of the call goes with it, in order.
            let e = crate::builtins::dump::stack_size_error(self);
            self.put_arg_vec(call.args.take_vec());
            return Err(e);
        }
        let PendingCall {
            func,
            this,
            scope,
            called,
            mut args,
            extra,
            closure,
            is_ctor,
            has_named,
            ..
        } = call;
        let (named, magic_name) = match extra {
            None => (Vec::new(), None),
            Some(e) => {
                std::hint::cold_path();
                let e = *e;
                (e.named, e.magic_name)
            }
        };
        let Func::User(uf) = func else { unreachable!() };

        let passed_argc = args.len();

        // `uf.statics` is not looked at (see `simple_ucall`): without
        // static variables the call never reads it, and a cached `static`
        // closure object sits in it.
        if !uf.is_generator()
            && uf.code.num_statics == 0
            && named.is_empty()
            && !self.has_observers()
            && magic_name.is_none()
            && !has_named
            && !args.spilled()
            && passed_argc >= uf.required as usize
            && args.iter().all(Value::is_def)
            && passed_argc <= uf.params.len()
            && uf.params.iter().all(|p| !p.variadic && !p.by_ref)
            && uf.params[..passed_argc]
                .iter()
                .enumerate()
                .all(|(i, p)| match &p.ty {
                    None => true,
                    Some(ty) => args[i].as_opt().is_some_and(|v| param_accepts(ty, v)),
                })
        {
            let idx = self.frames.push_in_place(&uf.code, FrameKind::Function);
            let f = &mut self.frames[idx];
            *f.this_mut() = this;
            *f.scope_mut() = scope;
            *f.called_mut() = called;
            f.set_ret(ret);
            f.set_caller_strict(caller_strict);
            f.set_called_from_internal(from_internal);
            f.set_is_ctor(is_ctor);

            f.args_mut().clear();
            f.args_mut().resize(passed_argc, Value::UNDEF);

            for i in 0..passed_argc {
                if let Some(slot) = f.slots.cvs_mut().get_mut(i) {
                    slot.set(args[i].take());
                }
            }
            args.forget_moved();
            let spare = args.take_spare();

            f.set_ip(0);
            drop(f.set_func(Some(Func::User(uf.clone()))));

            // A closure (e.g. an arrow function passed to `array_map`)
            // binds its captured variables after the arguments, as below.
            if let Some(c) = closure {
                self.bind_closure_vars(idx, &c);
                *self.frames[idx].closure_mut() = Some(c);
            }
            if let Some(v) = spare {
                self.put_arg_vec(v);
            }
            return Ok(());
        }

        let is_generator = uf.is_generator();
        let idx = self.frames.push_in_place(&uf.code, FrameKind::Function);
        let spare_args = {
            let f = &mut self.frames[idx];
            *f.this_mut() = this;
            *f.scope_mut() = scope;
            *f.called_mut() = called;
            f.set_ret(ret);
            f.set_caller_strict(caller_strict);
            f.set_called_from_internal(from_internal);
            f.set_is_ctor(is_ctor);
            f.magic_name_mut().clone_from(&magic_name);
            let spare = if magic_name.is_none()
                && named.is_empty()
                && !has_named
                && !args.is_empty()
                && !args.spilled()
            {
                let n = args.len();
                f.args_mut().clear();
                f.args_mut().resize(n, Value::UNDEF);
                let (slots, code) = f.slots_code_mut();
                let ncv = code.cv_names.len();
                let mut bound_count = 0;
                for (i, p) in uf.params.iter().enumerate().take(n) {
                    if p.variadic || i == ncv {
                        break;
                    }
                    if let Some(v) = args[i].take() {
                        if let Some(slot) = slots.cvs_mut().get_mut(i) {
                            slot.set(Some(v));
                        }
                        bound_count = i + 1;
                    }
                }
                for j in bound_count..n {
                    f.args_mut()[j] = Value::from_opt(args[j].take());
                }
                f.set_ip(0);
                None
            } else {
                let spare = match magic_name {
                    Some(name) if !uf.is_closure() => {
                        // __call($name, $args). `ZEND_CALL_TRAMPOLINE` packs the
                        // arguments as sent: `zend_call_function` does not
                        // unwrap references for a trampoline (bug #50394), the
                        // VM's sends already passed values.
                        let mut arr = HashTable::new();
                        let mut args = args.into_vec();
                        for a in args.drain(..).filter(php_runtime::Value::is_def) {
                            let _ = arr.push(a);
                        }
                        for (k, v) in named {
                            arr.insert(ArrayKey::Str(k), v);
                        }
                        f.args_mut().clear();
                        f.args_mut().push(Value::Str(name));
                        f.args_mut().push(Value::Array(ZArray::from_table(arr)));
                        args
                    }
                    _ => {
                        if !named.is_empty() {
                            f.cold_mut().named = named;
                        }
                        // The frame takes the call's argument buffer (the
                        // extra arguments stay in it); its own goes back to
                        // the pool.
                        std::mem::replace(f.args_mut(), args.into_vec())
                    }
                };
                let first = init_cvs(&uf, f);
                f.set_ip(first);
                Some(spare)
            };
            drop(f.set_func(Some(Func::User(uf.clone()))));
            spare
        };
        if let Some(spare) = spare_args {
            self.put_arg_vec(spare);
        }
        // A pending `memory_limit` violation is raised as a `__call` /
        // `__callStatic` trampoline is entered (`ZEND_VM_ENTER`): the
        // backtrace shows the trampoline (GHSA-8mjj-2r7p-4hg2).
        if php_memlimit::is_pending()
            && self.frames[idx].magic_name().is_some()
            && closure.is_none()
        {
            self.trampoline_entry = Some(idx);
        }
        if let Some(c) = closure {
            self.bind_closure_vars(idx, &c);
            *self.frames[idx].closure_mut() = Some(c);
        }
        if self.observer.enabled && !is_generator {
            self.observer_begin_top();
        }
        Ok(())
    }

    /// Calls a builtin.
    /// The coerced arguments of the internal call on C's ops written into
    /// its frame's slots ([`Vm::icall_mirror`]), as their bits (the
    /// builtin's [`Args`] owns them; the frame's slots are cleared, not
    /// released, after the call). Taken once: a call the builtin makes in
    /// turn has its own.
    #[cold]
    #[inline(never)]
    fn mirror_icall_args(&mut self, args: &Args) {
        let (slots, n, _) = std::mem::replace(
            &mut self.icall_mirror,
            (std::ptr::null_mut(), 0, std::ptr::null()),
        );
        for (i, v) in args.values.iter().take(n).enumerate() {
            // SAFETY: the C-ops call frame's `n` argument slots, holding
            // unowned bits; a bitwise copy of the owned value replaces them.
            unsafe {
                let slot = slots.add(i);
                // `zend_parse_arg_long_weak`, `_double_weak`, `_bool_weak`:
                // a null, a bool or a number coerced to another scalar goes
                // to the handler's own variable; the argument stays as it
                // was passed (a backtrace shows `NULL`). (A string's
                // conversion is made in place, `convert_to_string`.)
                if !(*slot).is_refcounted()
                    && (*slot).ty() != v.ty()
                    && matches!(
                        v.ty(),
                        php_runtime::ty::LONG
                            | php_runtime::ty::DOUBLE
                            | php_runtime::ty::TRUE
                            | php_runtime::ty::FALSE
                    )
                {
                    continue;
                }
                std::ptr::write(slot, std::ptr::read(v));
            }
        }
    }

    pub(crate) fn call_builtin(
        &mut self,
        b: &Rc<Builtin>,
        mut call: PendingCall,
        strict: bool,
    ) -> VmResult<Value> {
        if !self.observer.enabled {
            if let Some(r) = self.fast_builtin_call(b, &mut call) {
                return r;
            }
        }
        self.call_builtin_framed(b, call, strict)
    }

    /// `ZEND_DO_ICALL` of a pending call of a builtin by name whose
    /// arguments are all by value and of the declared types as they are:
    /// the call the tape's prepared native call makes
    /// (`exec::tape::calls::call_native`), from the pending call's inline
    /// arguments or its argument vector (a spread list). A call whose arguments include another call's result, an
    /// array or closure literal, `$this` or a static property is not
    /// prepared by the tape (`stays_prepared`) and comes here; the general
    /// [`Vm::call_builtin_impl`] it took instead moves the call twice,
    /// copies its function, scope and name handles into the frame, tests
    /// each argument's parameter field by field and releases the frame
    /// through `pop_frames_to` (about 900 instructions more than the
    /// prepared call: `implode(',', array_keys($a))` 5,667 against 4,773
    /// as two statements).
    ///
    /// The builtin frame is the pooled one above the caller
    /// (`FrameStack::push_builtin_for`), its argument buffer takes the
    /// arguments (`ZEND_CALL_NUM_ARGS`, what backtraces and
    /// `func_get_args()` of callers read), the handler gets copies and the
    /// declared defaults of the omitted parameters, and the frame is
    /// released in place (`Frame::release_builtin`). It applies to a call
    /// with no named arguments, `$this`, scope, closure, `__call` name or
    /// partial application, not dynamic and not a constructor, with no
    /// observer, of a function `Builtin::plain_call_upto` answers
    /// [`PlainCall::Named`](crate::func::PlainCall) for, given at least its
    /// required arguments, each accepted as it is ([`Builtin::accepts`]),
    /// by value (a value at a prefer-ref parameter too); a function with a frameless class whose
    /// arguments allow its frameless call keeps that one. Returns `None`,
    /// having changed nothing, otherwise.
    ///
    /// Out of line, as [`Vm::push_simple_ucall`] is.
    #[inline(never)]
    #[allow(clippy::too_many_lines)] // the builtin call protocol, as `call_builtin_impl`
    fn call_builtin_pooled(
        &mut self,
        b: &Rc<Builtin>,
        call: &mut PendingCall,
        dst: Option<u32>,
        frameless_elsewhere: bool,
    ) -> Option<VmResult<Value>> {
        if call.has_named
            || call.dynamic
            || call.is_ctor
            || !call.named().is_empty()
            || call.magic_name().is_some()
            || call.this.is_some()
            || call.scope.is_some()
            || call.called.is_some()
            || call.closure.is_some()
            || call.pfa().is_some()
        {
            std::hint::cold_path();
            return None;
        }
        // The arguments are in the inline buffer, or all in the argument
        // vector (`ZEND_SEND_UNPACK` of a list: `array_merge(...$lists)`).
        let from_vec = call.args.spilled();
        let n = call.args.len();
        let (kind, upto) = b.plain_call_upto();
        if kind != crate::func::PlainCall::Named {
            std::hint::cold_path();
            return None;
        }
        let sig = b.signature();
        let nparams = sig.params.len();
        let variadic = b.flags & flags::VARIADIC != 0;
        if n < sig.required as usize || (!variadic && n > nparams) {
            std::hint::cold_path();
            return None;
        }
        let sent: &[Value] = &call.args;
        let class = (b.flags & flags::FRAMELESS) >> flags::FRAMELESS_SHIFT;
        if frameless_elsewhere && class != 0 && crate::special::frameless_args(class, sent) {
            std::hint::cold_path();
            return None;
        }
        let table = b.accepts();
        let last = table.last().copied().unwrap_or(u32::MAX);
        // From the first by-reference parameter on, a by-reference
        // position takes only a value sent to a prefer-ref parameter
        // (`current(f())`: `ZEND_SEND_VAR_NO_REF_EX` passes it by value); a
        // reference sent by the generic `Send` is the general call's
        // (typed-reference writes, `flush_typed_arg_writes`).
        let taken = sent.iter().enumerate().all(|(i, arg)| {
            let Some(v) = arg.as_opt() else {
                std::hint::cold_path();
                return false;
            };
            if i >= upto {
                let (by_ref, prefer) = b.param_ref_at(i);
                if by_ref {
                    return prefer && !v.ty_in(php_runtime::tymask::REFERENCE);
                }
            }
            crate::func::accepted_param(v, table.get(i).copied().unwrap_or(last), b, i)
        });
        if !taken {
            std::hint::cold_path();
            return None;
        }
        // A resolution left by an earlier builtin's callable argument is
        // not this call's (`call_builtin_impl`).
        if self.checked_callable.is_some() {
            self.checked_callable = None;
        }
        // A pooled record, taken whole for the call
        // (`CallBufs::take_args`).
        let mut args = self.call_bufs.take_args();
        let live = self.frames.len();
        let spare = {
            // Readied for `b`, named (tested above): nothing to store
            // when the last call at this depth was of `b`.
            let frame = self.frames.push_builtin_for(&self.empty_code, b, true);
            if !frame.args().is_empty() {
                frame.args_mut().clear();
            }
            // The frame takes an argument vector as it is (as
            // `call_builtin_impl` does), and the inline arguments one by one.
            let spare = if from_vec {
                Some(std::mem::replace(frame.args_mut(), call.args.take_vec()))
            } else {
                for arg in &mut *call.args {
                    frame.args_mut().push(Value::from_opt(arg.take()));
                }
                None
            };
            // The handler's copies (php-src's handler reads them in the
            // frame).
            crate::func::push_sent_args(&mut args, frame.args());
            ready_plain_builtin_frame(frame);
            spare
        };
        call.args.forget_moved();
        if let Some(buf) = spare.filter(|v| v.capacity() > 0) {
            self.put_arg_vec(buf);
        }
        let vm_fcall = call.vm_fcall;
        Some(self.run_pooled_builtin(b, args, live, dst, vm_fcall))
    }

    /// `zend_vm_stack_free_args` for `zend_icall_direct_ex`: releases `n` owned
    /// argument slots directly on `ExecuteData` (`zval_ptr_dtor_nogc` for
    /// shared values, matching C's `zend_vm_stack_free_args`, and single-pass
    /// `release_array` / drop for last handles).
    #[inline(always)]
    #[allow(clippy::inline_always)]
    pub(crate) unsafe fn free_icall_slots(slots: *mut Value, n: usize) {
        // SAFETY: `slots[0..n]` are initialized owned `Value`s not read afterwards.
        unsafe {
            let mut p = slots;
            let end = slots.add(n);
            while p != end {
                let ti = *p
                    .cast::<u8>()
                    .add(php_runtime::value::TYPE_OFFSET)
                    .cast::<u32>();
                if ti & ((php_runtime::value::IS_TYPE_REFCOUNTED as u32) << 8) != 0 {
                    let rc = *p.cast::<*mut u32>();
                    let c = *rc;
                    if php_runtime::hint::expected(c > 1) {
                        *rc = c - 1;
                    } else if ti as u8 == php_runtime::value::ty::STRING {
                        php_runtime::string::free_block(rc.cast());
                    } else {
                        Self::free_icall_slot_last(p);
                    }
                }
                p = p.add(1);
            }
        }
    }

    /// [`Self::free_icall_slots`] of the last handle of an array, an object,
    /// a reference or a resource: one copy for all the builtins' entries.
    ///
    /// # Safety
    /// `p` is an owned, counted `Value` not read afterwards.
    #[inline(never)]
    unsafe fn free_icall_slot_last(p: *mut Value) {
        // SAFETY: the caller's.
        unsafe {
            if (*p).ty() == php_runtime::value::ty::ARRAY {
                std::ptr::drop_in_place(p.cast::<php_runtime::ZArray>());
            } else {
                std::ptr::drop_in_place(p);
            }
        }
    }

    /// `ZEND_DO_FCALL` of builtin method `b` on `o` from a call site's
    /// cached record frame (`EG(current_execute_data)`): the handler run on
    /// the frame's `n` argument slots, borrowed as [`Self::zend_icall_direct_ex`]
    /// borrows a function's, with no old `Frame` (the record frame is the
    /// method's frame, as in C). `None`, having changed nothing, for a call
    /// that needs the framed protocol: observers, a deprecated or
    /// `#[\NoDiscard]` method, a count outside the signature's, a
    /// by-reference parameter, a default to fill in, or an argument its
    /// parameter does not take as it is.
    ///
    /// # Safety
    /// `slots` are the call frame's `n` argument slots; the frame is
    /// `self.current_execute_data`.
    #[inline(always)]
    #[allow(clippy::inline_always)] // one caller, `zend_do_fcall_method`: a frame and a result copy less
    pub(crate) unsafe fn zend_mcall_direct(
        &mut self,
        b: &Rc<Builtin>,
        slots: *mut Value,
        n: usize,
        o: Option<&Obj>,
        called: Rc<Class>,
    ) -> Option<VmResult<Value>> {
        if self.observer.enabled || b.flags & (flags::DEPRECATED | flags::NODISCARD) != 0 {
            return None;
        }
        let meta = b.direct_meta();
        if meta.state != 1
            || n < meta.required as usize
            || n > meta.max_args as usize
            || n > 16
            || n > meta.first_ref as usize
        {
            return None;
        }
        // SAFETY: the caller's.
        let sent = unsafe { std::slice::from_raw_parts(slots.cast_const(), n) };
        let table = b.accepts();
        for (i, v) in sent.iter().enumerate() {
            let mask = table.get(i).copied().unwrap_or(meta.accepts_last);
            if v.ty_in(php_runtime::tymask::UNDEF | php_runtime::tymask::REFERENCE)
                || !crate::func::accepted_param(v, mask, b, i)
            {
                return None;
            }
        }
        let class = (b.flags & flags::FRAMELESS) >> flags::FRAMELESS_SHIFT;
        if class != 0 && crate::special::frameless_args(class, sent) {
            return None;
        }
        // Trailing defaults go in the VM stack right after the sent
        // arguments (the frame is its top at `ZEND_DO_FCALL`), as
        // `zend_icall_direct_ex` puts a function's; elsewhere the framed
        // protocol fills them.
        let upto = meta.upto as usize;
        let first_default = if n < upto {
            self.builtin_default(b, n)
        } else {
            None
        };
        let mut total = n;
        if let Some(d0) = first_default {
            // SAFETY: the frame's slots end at `slots + n`.
            let fits = upto <= 16
                && unsafe {
                    (*self.vm_stack).top() == slots.add(n)
                        && (*self.vm_stack).has_room((upto - n) * std::mem::size_of::<Value>())
                };
            if !fits {
                return None;
            }
            // SAFETY: `top == slots.add(n)` with room for `upto - n` values.
            unsafe {
                slots.add(total).write(d0);
                total += 1;
                while total < upto {
                    match self.builtin_default(b, total) {
                        Some(d) => {
                            slots.add(total).write(d);
                            total += 1;
                        }
                        None => break,
                    }
                }
                (*self.vm_stack).set_top(slots.add(total).cast());
            }
        }
        if self.checked_callable.is_some() {
            self.checked_callable = None;
        }
        if self.magic_call_name.is_some() {
            self.magic_call_name = None;
        }
        self.pending_call_dst = None;
        crate::callstats::note_builtin(b);
        // SAFETY: `slots[0..total]` and `b` stay live for the call; `total <= 16`.
        let mut args =
            unsafe { crate::func::Args::borrowed_on_stack(slots.cast_const(), n, total, b) };
        args.this = o.cloned();
        args.called = Some(called);
        let saved = std::mem::replace(&mut self.zend_direct_icall_ex, self.current_execute_data);
        let mut r = (b.handler)(self, &mut args);
        self.zend_direct_icall_ex = saved;
        drop(args.this.take());
        drop(args.called.take());
        // SAFETY: `args` came from `borrowed_on_stack`; the defaults written
        // above released and `vm_stack.top` put back (`slots[0..n]` are the
        // caller's to release).
        unsafe {
            crate::func::Args::finish_borrowed(&mut args);
            if total > n {
                (*self.vm_stack).set_top(slots.add(n).cast());
                Self::free_icall_slots(slots.add(n), total - n);
            }
        }
        if php_memlimit::is_pending() {
            // (From `ZEND_DO_FCALL`: the VM's interrupt check.)
            r = self.oom_after_builtin(r, true);
        }
        if r.is_ok() {
            if let Err(e) = self.check_interrupt() {
                r = Err(e);
            }
        }
        if self.checked_callable.is_some() {
            self.checked_callable = None;
        }
        Some(r)
    }

    /// Whether `v`, passed to a `callable` parameter (`mask`), is the exact
    /// name of a declared function (`array_map('intval', ...)`): it is
    /// callable without a deprecation or a scope, so the handler can
    /// resolve it itself (`Z_PARAM_FUNC` would accept it as it is), and the
    /// call need not take the generic path for its check. So is a method
    /// [`crate::zend_execute::resolve_fast_callable`] or
    /// [`Vm::quick_method_callable`] knows.
    #[cold]
    #[inline(never)]
    fn function_name_callable(&mut self, v: &Value, mask: u32) -> bool {
        if mask & crate::types::mask::CALLABLE == 0 {
            return false;
        }
        // A method found without running code: the handler gets what was
        // found ([`Vm::take_checked_callable`]).
        if let Some(call) = self.quick_method_callable(v) {
            self.checked_callable = Some((v.clone(), call));
            return true;
        }
        // The exact name of a declared function: what `zend_is_callable`
        // makes of it, kept for the handler too (it looked the name up
        // twice more otherwise).
        if let Kind::Str(s) = v.kind() {
            if let Some(f) = self.functions.get(s) {
                let call = PendingCall::new(f.clone());
                self.checked_callable = Some((v.clone(), call));
                return true;
            }
        }
        crate::zend_execute::resolve_fast_callable(self, v).is_some()
    }

    /// Whether `v` is a callback `Z_PARAM_FUNC` accepts as it is, with no
    /// code run, no deprecation and no scope looked at: a `Closure`, or the
    /// exact name of a declared function. For a handler that may answer
    /// without ever calling it (`preg_replace_callback()` of a subject
    /// without a match), where php-src has still checked the callback.
    #[inline]
    pub(crate) fn plainly_callable(&self, v: &Value) -> bool {
        match v.kind() {
            Kind::Str(s) => self.functions.contains_key(s),
            Kind::Object(o) => crate::object::class_of(o).lc_name.as_bytes() == b"closure",
            _ => false,
        }
    }

    /// Direct `ExecuteData`-native internal call (`ZEND_DO_ICALL` generic
    /// fallback and `ZEND_FRAMELESS_ICALL_*` `BARE` calls): borrows `slots[0..n]`
    /// directly without pushing an old `Frame`, and releases them with C's
    /// `zend_vm_stack_free_args` after the call.
    ///
    /// Here only the tests of the usual call: a count the function takes,
    /// every argument of a type its parameter takes as it is, none by
    /// reference. It calls nothing but in its last act, so it keeps no
    /// frame; the call is [`Self::zend_icall_run`]'s, or
    /// [`Self::zend_icall_defaults`]'s when parameters were omitted.
    ///
    /// `Declined`: nothing changed, the framed protocol runs.
    ///
    /// # Safety
    /// `slots` are the call frame's `n` argument slots, owned by the call
    /// unless it declines; `ret` is writable and holds nothing to release.
    #[inline(never)]
    pub(crate) unsafe fn zend_icall_direct_ex<const BARE: bool>(
        &mut self,
        b: &Rc<Builtin>,
        slots: *mut Value,
        n: usize,
        ret: *mut Value,
    ) -> IcallRet {
        if BARE && (self.observer.enabled || b.flags & (flags::DEPRECATED | flags::NODISCARD) != 0)
        {
            std::hint::cold_path();
            return IcallRet::Declined;
        }
        let meta = b.direct_meta_now();
        // SAFETY: the caller's.
        unsafe {
            if php_runtime::hint::unexpected(
                n < meta.quick_min as usize || n > meta.quick_max as usize,
            ) {
                return self.zend_icall_direct_rare(b, slots, n, ret, BARE);
            }
            if php_runtime::hint::unexpected(self.checked_callable.is_some()) {
                return self.zend_icall_params::<BARE>(b, slots, n, ret);
            }
            let mut i = 0;
            while i < n {
                let v = &*slots.add(i);
                let mask = if i < 4 {
                    meta.accepts_inline[i]
                } else {
                    meta.accepts_last
                };
                // (No mask has a reference's bit; an undefined slot reads
                // as `null` there.)
                if v.is_undef() || crate::func::accept_bit(v) & mask == 0 {
                    return self.zend_icall_params::<BARE>(b, slots, n, ret);
                }
                i += 1;
            }
            if n < meta.upto as usize {
                return self.zend_icall_defaults::<BARE>(b, slots, n, ret);
            }
            self.zend_icall_run::<BARE>(b, slots, n, n, ret)
        }
    }

    /// [`Self::zend_icall_direct_ex`] of a count it takes, with an argument
    /// the type masks alone do not let through: a closure or the name of a
    /// function for a `callable` parameter, an object for a class; what is
    /// none of these goes to [`Self::zend_icall_direct_rare`].
    ///
    /// # Safety
    /// As [`Self::zend_icall_direct_ex`]; `n` is within the record's
    /// `quick_min..=quick_max`.
    #[inline(never)]
    unsafe fn zend_icall_params<const BARE: bool>(
        &mut self,
        b: &Rc<Builtin>,
        slots: *mut Value,
        n: usize,
        ret: *mut Value,
    ) -> IcallRet {
        if self.checked_callable.is_some() {
            self.forget_checked_callable();
        }
        let meta = b.direct_meta_now();
        // SAFETY: the caller's.
        unsafe {
            for i in 0..n {
                let v = &*slots.add(i);
                let mask = if i < 4 {
                    meta.accepts_inline[i]
                } else {
                    meta.accepts_last
                };
                if v.ty_in(php_runtime::tymask::UNDEF | php_runtime::tymask::REFERENCE)
                    || !(crate::func::accepted_param(v, mask, b, i)
                        || self.function_name_callable(v, mask))
                {
                    return self.zend_icall_direct_rare(b, slots, n, ret, BARE);
                }
            }
            if n < meta.upto as usize {
                return self.zend_icall_defaults::<BARE>(b, slots, n, ret);
            }
            self.zend_icall_run::<BARE>(b, slots, n, n, ret)
        }
    }

    /// The handler of `b` run on `slots[0..total]`, the first `n` of them
    /// sent and the rest defaults (`ZEND_CALL_ARG`): no `call_bufs`, no
    /// `Frame`, no `Rc::clone(b)`, no `drop_glue::<Args>`. Then what is due,
    /// the result to `ret` and the slots released
    /// (`zend_vm_stack_free_args`).
    ///
    /// # Safety
    /// As [`Self::zend_icall_direct_ex`], of `slots[0..total]`; the
    /// arguments are what the parameters take; `n <= total <= 16`.
    #[inline(never)]
    pub(crate) unsafe fn zend_icall_run<const BARE: bool>(
        &mut self,
        b: &Rc<Builtin>,
        slots: *mut Value,
        n: usize,
        total: usize,
        ret: *mut Value,
    ) -> IcallRet {
        if php_runtime::hint::unexpected(self.magic_call_name.is_some()) {
            self.forget_magic_call_name();
        }
        crate::callstats::note_builtin(b);
        // SAFETY: `slots[0..total]` and `b` stay live for the call and
        // `total <= 16`.
        let mut args =
            unsafe { crate::func::Args::borrowed_on_stack(slots.cast_const(), n, total, b) };
        let mut r = if BARE {
            let saved = std::mem::replace(
                &mut self.zend_bare_icall,
                crate::vm::BareIcall {
                    func: Rc::as_ptr(b),
                    depth: self.frames.len(),
                    caller: self.current_execute_data,
                    args: slots.cast_const(),
                    n,
                },
            );
            let r = (b.handler)(self, &mut args);
            self.zend_bare_icall = saved;
            r
        } else {
            let saved =
                std::mem::replace(&mut self.zend_direct_icall_ex, self.current_execute_data);
            let r = (b.handler)(self, &mut args);
            self.zend_direct_icall_ex = saved;
            r
        };
        // SAFETY: `args` came from `borrowed_on_stack`.
        unsafe { crate::func::Args::finish_borrowed(&mut args) };
        // One test for all of it: a `memory_limit` violation, an interrupt
        // and a queued destructor each raise the safe point's flag, and
        // `resync_safe_point` keeps it up while one is left.
        if php_runtime::hint::unexpected(crate::interrupt::safe_point_due()) {
            r = self.icall_due(r, BARE);
        }
        // A resolved callable the handler had no use for.
        if php_runtime::hint::unexpected(self.checked_callable.is_some()) {
            self.forget_checked_callable();
        }
        // SAFETY: `slots[0..total]` are owned by this call and not read
        // again; `ret` is the caller's to write.
        unsafe {
            match r {
                Ok(v) => {
                    ret.write(v);
                    Self::free_icall_slots(slots, total);
                    IcallRet::Done
                }
                Err(t) => self.icall_failed(slots, total, t),
            }
        }
    }

    /// [`Self::zend_icall_run`] with the trailing parameters' defaults, put
    /// on the VM stack right after the arguments sent (the call's frame is
    /// its top), so that nothing is copied; elsewhere (a `BARE` call has no
    /// frame, a nested one's is not the top)
    /// [`Self::zend_icall_defaults_copied`].
    ///
    /// # Safety
    /// As [`Self::zend_icall_run`], of `slots[0..n]`; `n < upto <= 16`.
    #[inline(never)]
    unsafe fn zend_icall_defaults<const BARE: bool>(
        &mut self,
        b: &Rc<Builtin>,
        slots: *mut Value,
        n: usize,
        ret: *mut Value,
    ) -> IcallRet {
        let upto = b.direct_meta_now().upto as usize;
        // SAFETY: the caller's.
        unsafe {
            let Some(d0) = self.builtin_default(b, n) else {
                return self.zend_icall_run::<BARE>(b, slots, n, n, ret);
            };
            if BARE
                || (*self.vm_stack).top() != slots.add(n)
                || !(*self.vm_stack).has_room((upto - n) * std::mem::size_of::<Value>())
            {
                return self.zend_icall_defaults_copied(b, slots, n, d0, ret, BARE);
            }
            // SAFETY: `top == slots + n`, with room for `upto - n` values.
            let total = self.icall_write_defaults(b, slots, n, upto, d0);
            (*self.vm_stack).set_top(slots.add(total).cast());
            let r = self.zend_icall_run::<false>(b, slots, n, total, ret);
            (*self.vm_stack).set_top(slots.add(n).cast());
            r
        }
    }

    /// Writes `d0`, the default of parameter `n`, and those of the
    /// parameters after it to `slots[n..]`, up to the first that has none:
    /// the number of slots then filled.
    ///
    /// # Safety
    /// `slots[n..upto]` are writable and hold nothing to release;
    /// `n < upto`.
    #[inline(always)]
    #[allow(clippy::inline_always)] // two callers, one of them rare
    unsafe fn icall_write_defaults(
        &mut self,
        b: &Builtin,
        slots: *mut Value,
        n: usize,
        upto: usize,
        d0: Value,
    ) -> usize {
        // SAFETY: the caller's.
        unsafe {
            slots.add(n).write(d0);
            let mut total = n + 1;
            while total < upto {
                match self.builtin_default(b, total) {
                    Some(d) => {
                        slots.add(total).write(d);
                        total += 1;
                    }
                    None => break,
                }
            }
            total
        }
    }

    /// [`Self::zend_icall_defaults`] where nothing can go after the slots:
    /// the arguments moved to a buffer, the defaults after them there.
    ///
    /// # Safety
    /// As [`Self::zend_icall_defaults`]; `d0` is parameter `n`'s default.
    #[inline(never)]
    unsafe fn zend_icall_defaults_copied(
        &mut self,
        b: &Rc<Builtin>,
        slots: *mut Value,
        n: usize,
        d0: Value,
        ret: *mut Value,
        bare: bool,
    ) -> IcallRet {
        let upto = b.direct_meta_now().upto as usize;
        let mut buf: [std::mem::MaybeUninit<Value>; 16] =
            [const { std::mem::MaybeUninit::uninit() }; 16];
        let buf = buf.as_mut_ptr().cast::<Value>();
        // SAFETY: `n < upto <= 16`. The buffer's first `n` values are the
        // slots', bit for bit: the call releases them there, and nobody
        // reads the slots after it (a backtrace during the call may: they
        // are live as long as the buffer's).
        unsafe {
            std::ptr::copy_nonoverlapping(slots.cast_const(), buf, n);
            let total = self.icall_write_defaults(b, buf, n, upto, d0);
            if bare {
                self.zend_icall_run::<true>(b, buf, n, total, ret)
            } else {
                self.zend_icall_run::<false>(b, buf, n, total, ret)
            }
        }
    }

    /// What was due after a direct builtin call returned `r`, in the order
    /// of `ZEND_VM_FCALL_INTERRUPT_CHECK`: the `memory_limit` fatal, the
    /// interrupt, then the destructors the handler queued, run while the
    /// call is still current (as `run_pooled_builtin` and C's
    /// `ZEND_DO_ICALL`; a `bare` call has no frame, and its op runs them).
    #[cold]
    #[inline(never)]
    fn icall_due(&mut self, mut r: VmResult<Value>, bare: bool) -> VmResult<Value> {
        if php_memlimit::is_pending() {
            r = self.oom_after_builtin(r, true);
        }
        if r.is_ok() && crate::interrupt::safe_point_due() {
            if let Err(e) = self.check_interrupt() {
                r = Err(e);
            }
        }
        if !bare && object::has_pending_destructors() {
            r = self.run_due_after(r);
        }
        r
    }

    /// The end of a direct builtin call that threw `t`: the slots released
    /// first (a destructor's own calls use the same slot for their throws),
    /// then the throw kept for the caller.
    ///
    /// # Safety
    /// `slots[0..n]` are owned by the call and not read again.
    #[cold]
    #[inline(never)]
    unsafe fn icall_failed(&mut self, slots: *mut Value, n: usize, t: Throw) -> IcallRet {
        // SAFETY: the caller's.
        unsafe { Self::free_icall_slots(slots, n) };
        self.icall_thrown = Some(t);
        IcallRet::Threw
    }

    /// `checked_callable` emptied (a callable resolved for a handler that
    /// did not take it).
    #[cold]
    #[inline(never)]
    pub(crate) fn forget_checked_callable(&mut self) {
        self.checked_callable = None;
    }

    /// `magic_call_name` emptied.
    #[cold]
    #[inline(never)]
    pub(crate) fn forget_magic_call_name(&mut self) {
        self.magic_call_name = None;
    }

    /// [`Self::zend_icall_direct_ex`] of every call but the usual one: a
    /// function whose record is still to be made or that takes the framed
    /// protocol only, a wrong count, arguments by reference, a fifth
    /// argument to a function of more than four parameters, more than 16
    /// arguments or parameters, an argument its parameter does not take as
    /// it is.
    ///
    /// # Safety
    /// As [`Self::zend_icall_direct_ex`].
    #[cold]
    #[inline(never)]
    unsafe fn zend_icall_direct_rare(
        &mut self,
        b: &Rc<Builtin>,
        slots: *mut Value,
        n: usize,
        ret: *mut Value,
        bare: bool,
    ) -> IcallRet {
        let meta = b.direct_meta_ref();
        if meta.state != 1 || n < meta.required as usize || n > meta.max_args as usize {
            return IcallRet::Declined;
        }
        // SAFETY: the caller's.
        let sent = unsafe { std::slice::from_raw_parts(slots.cast_const(), n) };
        let first_ref = meta.first_ref as usize;
        self.checked_callable = None;
        let table = b.accepts();
        for (i, v) in sent.iter().enumerate() {
            let mask = table.get(i).copied().unwrap_or(meta.accepts_last);
            let (by_ref, prefer_ref) = if i < first_ref {
                (false, false)
            } else {
                b.param_ref_at(i)
            };
            let plain = !v.ty_in(php_runtime::tymask::UNDEF | php_runtime::tymask::REFERENCE);
            // Already-referenced by-ref arguments (`preg_match`, `ksort`,
            // `usort`, `str_replace(..., &$count)`) are taken directly when
            // the slot holds an untyped `PhpRef` whose inner value satisfies
            // the parameter's mask.
            let pass = if by_ref {
                if let Kind::Reference(r) = v.kind() {
                    r.is_untyped() && r.with(|inner| crate::func::accepted_param(inner, mask, b, i))
                } else {
                    prefer_ref && plain && crate::func::accepted_param(v, mask, b, i)
                }
            } else {
                plain
                    && (crate::func::accepted_param(v, mask, b, i)
                        || self.function_name_callable(v, mask))
            };
            if !pass {
                self.checked_callable = None;
                return IcallRet::Declined;
            }
        }
        let upto = meta.upto as usize;
        // SAFETY: the caller's; the arguments were just tested.
        unsafe {
            if n <= 16 && (n >= upto || upto <= 16) {
                return match (n < upto, bare) {
                    (true, true) => self.zend_icall_defaults::<true>(b, slots, n, ret),
                    (true, false) => self.zend_icall_defaults::<false>(b, slots, n, ret),
                    (false, true) => self.zend_icall_run::<true>(b, slots, n, n, ret),
                    (false, false) => self.zend_icall_run::<false>(b, slots, n, n, ret),
                };
            }
        }
        self.magic_call_name = None;
        crate::callstats::note_builtin(b);
        let first_default = if n < upto {
            self.builtin_default(b, n)
        } else {
            None
        };
        let mut r = self.zend_icall_direct_pooled(
            b,
            slots,
            sent,
            n,
            upto,
            meta.required as usize,
            bare,
            first_default,
        );
        if crate::interrupt::safe_point_due() {
            r = self.icall_due(r, bare);
        }
        self.checked_callable = None;
        // SAFETY: as in [`Self::zend_icall_run`].
        unsafe {
            match r {
                Ok(v) => {
                    ret.write(v);
                    Self::free_icall_slots(slots, n);
                    IcallRet::Done
                }
                Err(t) => self.icall_failed(slots, n, t),
            }
        }
    }

    /// The handler run on pooled `Args` for [`Self::zend_icall_direct_rare`]:
    /// a call with more than 16 arguments, or with an omitted parameter of a
    /// function that has more than 16.
    #[cold]
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn zend_icall_direct_pooled(
        &mut self,
        b: &Rc<Builtin>,
        slots: *mut Value,
        sent: &[Value],
        n: usize,
        upto: usize,
        required: usize,
        bare: bool,
        first_default: Option<Value>,
    ) -> VmResult<Value> {
        let mut args = self.call_bufs.take_args();
        crate::func::push_sent_args(&mut args, sent);
        if let Some(d0) = first_default {
            args.values.push(d0);
            args.passed.push(false);
            while args.values.len() < upto {
                let i = args.values.len();
                match self.builtin_default(b, i) {
                    Some(d) if i >= required => {
                        args.values.push(d);
                        args.passed.push(false);
                    }
                    _ => break,
                }
            }
        }
        if let Some(old) = args.func.replace(Rc::clone(b)) {
            drop(old);
        }
        let res = if bare {
            let saved = std::mem::replace(
                &mut self.zend_bare_icall,
                crate::vm::BareIcall {
                    func: Rc::as_ptr(b),
                    depth: self.frames.len(),
                    caller: self.current_execute_data,
                    args: slots.cast_const(),
                    n,
                },
            );
            let res = (b.handler)(self, &mut args);
            self.zend_bare_icall = saved;
            res
        } else {
            let saved_direct =
                std::mem::replace(&mut self.zend_direct_icall_ex, self.current_execute_data);
            let res = (b.handler)(self, &mut args);
            self.zend_direct_icall_ex = saved_direct;
            res
        };
        args.release_in_place();
        self.call_bufs.put_args(args);
        res
    }

    /// [`Vm::call_prepared`] of a builtin function (`array_map('strtoupper',
    /// $a)`, `usort($a, 'strcmp')`, `array_filter($a, 'is_int')`): the call
    /// [`Vm::call_builtin_pooled`] makes for a pending call, made from the
    /// argument slice (moved out, left `null`) without the pending call
    /// that clones the template, is moved by value through `call_pending`,
    /// `call_pending_ex`, `call_builtin`, `call_builtin_framed` and
    /// `call_builtin_impl` (184 bytes a move) and takes its arguments
    /// through a pooled vector, and with the
    /// handler-less evaluation of the one-argument predicates
    /// ([`Vm::fast_builtin_call`]). The interrupt check and the
    /// exception's interruption are `call_pending_ex`'s.
    ///
    /// `None`, having changed nothing, for a template or arguments that
    /// need the general call: a method, closure, named, spread or
    /// partially applied callee, a deprecated or `#[\NoDiscard]` function,
    /// a reference argument (dereferenced, or a by-reference parameter's
    /// warning, by the general call), or an argument its parameter does not
    /// take as it is.
    #[inline(never)]
    fn call_prepared_builtin(
        &mut self,
        template: &PendingCall,
        b: &Rc<Builtin>,
        args: &mut [Value],
    ) -> Option<VmResult<Value>> {
        if !Self::bare_builtin_template(template, b) {
            std::hint::cold_path();
            return None;
        }
        self.call_bare_builtin_checked(b, args)
    }

    /// Whether `template` is a bare handle of builtin `b`: nothing but the
    /// function, which is neither deprecated nor `#[\NoDiscard]`. What
    /// [`Vm::call_prepared_builtin`] asks of a template before each call,
    /// and [`Vm::bare_builtin_of`] once for all of them.
    #[inline]
    fn bare_builtin_template(template: &PendingCall, b: &Builtin) -> bool {
        !(b.flags & (flags::DEPRECATED | flags::NODISCARD) != 0
            || template.has_named
            || template.dynamic
            || template.is_ctor
            || template.magic_name().is_some()
            || template.this.is_some()
            || template.scope.is_some()
            || template.called.is_some()
            || template.closure.is_some()
            || template.pfa().is_some()
            || !template.named().is_empty()
            || !template.args.is_empty())
    }

    /// The builtin of a prepared call that is a bare handle of it (the name
    /// of a function, `array_map('trim', $a)`), for
    /// [`Vm::call_bare_builtin`]. `None` for every other template.
    #[must_use]
    pub fn bare_builtin_of(&self, template: &PendingCall) -> Option<Rc<Builtin>> {
        match &template.func {
            Func::Builtin(b) if Self::bare_builtin_template(template, b) => Some(Rc::clone(b)),
            _ => None,
        }
    }

    /// [`Vm::call_prepared`] of the template [`Vm::bare_builtin_of`] gave
    /// `b` for, without the checks of the template the answer already
    /// covers.
    pub fn call_bare_builtin(
        &mut self,
        template: &PendingCall,
        b: &Rc<Builtin>,
        args: &mut [Value],
    ) -> VmResult<Value> {
        match self.call_bare_builtin_checked(b, args) {
            Some(r) => r,
            None => match self.call_prepared_builtin_direct(b, template, args) {
                Some(r) => r,
                None => self.call_prepared_general(template, args),
            },
        }
    }

    /// Whether [`Vm::call_bare_builtin_borrowed`] may answer calls of `b`: it
    /// has a direct function that takes one argument by value.
    #[must_use]
    pub fn reads_one_argument(b: &Builtin) -> bool {
        b.fast_eval_id() != fe::NONE
            || (b.leaf_id() >= crate::direct::BASE && !b.sends_ref_within(1))
    }

    /// [`Vm::call_bare_builtin`] with one argument, which stays where it is
    /// (`b` is one [`Vm::reads_one_argument`] names): evaluated without a
    /// frame, as [`Vm::call_bare_builtin`] does it, when the argument has a
    /// shape the direct function answers. `None`, with nothing done, for any
    /// other call.
    pub fn call_bare_builtin_borrowed(
        &mut self,
        b: &Builtin,
        arg: &Value,
    ) -> Option<VmResult<Value>> {
        if self.observer.enabled || arg.is_reference() {
            std::hint::cold_path();
            return None;
        }
        let id = b.fast_eval_id();
        let r = if id == fe::NONE {
            crate::direct::eval(self, b.leaf_id(), &[arg])
        } else {
            fast_eval(id, arg)
        }?;
        if let Err(e) = self.check_interrupt() {
            return Some(Err(e));
        }
        Some(Ok(r))
    }

    /// [`Vm::call_prepared_builtin`] past its checks of the template.
    #[inline]
    fn call_bare_builtin_checked(
        &mut self,
        b: &Rc<Builtin>,
        args: &mut [Value],
    ) -> Option<VmResult<Value>> {
        let n = args.len();
        if self.observer.enabled || args.iter().any(Value::is_reference) {
            std::hint::cold_path();
            return None;
        }
        let id = b.fast_eval_id();
        if id != fe::NONE && n == 1 {
            if let Some(res) = fast_eval(id, &args[0]) {
                if let Err(e) = self.check_interrupt() {
                    return Some(Err(e));
                }
                args[0] = Value::Null;
                return Some(Ok(res));
            }
        }
        // A builtin with a direct function (`crate::direct`: `trim`,
        // `strtolower`, ...): evaluated without a frame when its arguments
        // have a shape it answers, as the tape's direct call of it by name
        // does (`calls::direct_now`). It reports nothing, throws nothing and
        // runs no PHP code; anything else gets `None` and the framed call.
        let leaf = b.leaf_id();
        if leaf >= crate::direct::BASE && n <= DIRECT_ARGS && !b.sends_ref_within(n) {
            let res = if let [a] = &*args {
                crate::direct::eval(self, leaf, &[a])
            } else {
                let mut sent: [&Value; DIRECT_ARGS] = [Value::null_ref(); DIRECT_ARGS];
                for (slot, a) in sent.iter_mut().zip(args.iter()) {
                    *slot = a;
                }
                crate::direct::eval(self, leaf, &sent[..n])
            };
            if let Some(res) = res {
                if let Err(e) = self.check_interrupt() {
                    return Some(Err(e));
                }
                for a in args.iter_mut() {
                    drop(std::mem::take(a));
                }
                return Some(Ok(res));
            }
        }
        if self.frames.len() != self.zend_old_base {
            std::hint::cold_path();
            return None;
        }
        if let Err(e) = self.check_interrupt() {
            return Some(Err(e));
        }
        if self.checked_callable.is_some() {
            self.checked_callable = None;
        }
        // C's `zend_call_function` internal-function path: push a real
        // `ZEND_INTERNAL_FUNCTION` frame on `vm_stack`, move `args[0..n]`
        // directly into `ZEND_CALL_ARG`, and dispatch via the record's handler
        // (zero legacy `Frame`, zero `call_bufs`, zero argument clones, zero
        // `Args` drop glue).
        let f = crate::zend_execute::internal_function_for_builtin(self, b);
        // SAFETY: `stack` is live; `call` has room for `n` argument slots.
        unsafe {
            use crate::vm_stack::{call_info, ExecuteData, CALL_FRAME_SLOT};
            let stack = crate::vm_stack::current();
            #[allow(clippy::cast_possible_truncation)]
            let call = (*stack).push_call_frame(
                CALL_FRAME_SLOT + n,
                call_info::TOP | call_info::FUNCTION | call_info::DYNAMIC,
                f.cast(),
                n as u32,
                0,
            );
            let slots = ExecuteData::var_num(call, 0);
            for (i, a) in args.iter_mut().enumerate() {
                std::ptr::write(slots.add(i), std::mem::take(a));
            }
            (*call).prev_execute_data = self.current_execute_data;
            self.current_execute_data = call;
            let saved_stack = std::mem::replace(&mut self.vm_stack, stack);
            let f = &*f;
            let handler = f.handler.get();
            let mut out = std::mem::MaybeUninit::<Value>::uninit();
            let res = match handler(self, f, slots, n, out.as_mut_ptr()) {
                crate::func::IcallRet::Done => Some(Ok(out.assume_init())),
                crate::func::IcallRet::Declined => None,
                crate::func::IcallRet::Threw => {
                    Some(Err(self.icall_thrown.take().unwrap_or(Throw::Fatal)))
                }
            };
            self.vm_stack = saved_stack;
            self.current_execute_data = (*call).prev_execute_data;
            if let Some(mut r) = res {
                (*stack).free_call_frame(call);
                if php_runtime::hint::unexpected(object::has_pending_destructors()) {
                    r = self.run_due_after(r);
                }
                return Some(match r {
                    Err(Throw::Exception(old)) => self.interrupt_after_throw(old),
                    r => r,
                });
            }
            // Handler declined (e.g. argument coercion or wrong arity): move
            // the untouched arguments back into `args` and fall back.
            for (i, a) in args.iter_mut().enumerate() {
                std::ptr::write(a, std::ptr::read(slots.add(i)));
            }
            (*stack).free_call_frame(call);
        }
        None
    }

    /// The part of [`Vm::call_builtin_pooled`] after its builtin frame
    /// (the pooled one at `live`) holds the arguments and `args` its
    /// copies: the declared defaults of the omitted parameters, the handler,
    /// the interrupt check, the record's return to the pool, the pending
    /// destructors, and the frame's release.
    fn run_pooled_builtin(
        &mut self,
        b: &Rc<Builtin>,
        mut args: Box<crate::func::Args>,
        live: usize,
        dst: Option<u32>,
        vm_fcall: bool,
    ) -> VmResult<Value> {
        let sig = b.signature();
        let nparams = sig.params.len();
        let variadic = b.flags & flags::VARIADIC != 0;
        // The declared defaults of the omitted trailing parameters, not
        // marked as passed.
        let upto = if variadic {
            nparams.saturating_sub(1)
        } else {
            nparams
        };
        while args.values.len() < upto {
            let i = args.values.len();
            match self.builtin_default(b, i) {
                Some(d) if i >= sig.required as usize => {
                    args.values.push(d);
                    args.passed.push(false);
                }
                _ => break,
            }
        }
        self.pending_call_dst = dst;
        // Stored only when set: the assignment ran the out-of-line drop
        // glue of the old `Option<ZStr>` on every call.
        if self.magic_call_name.is_some() {
            self.magic_call_name = None;
        }
        // The pooled record's `func` is empty (`Args::release_in_place`).
        if let Some(old) = args.func.replace(Rc::clone(b)) {
            drop(old);
        }
        if std::ptr::eq(self.icall_mirror.2, Rc::as_ptr(b)) {
            std::hint::cold_path();
            self.mirror_icall_args(&args);
        }
        crate::callstats::note_native(b.name.as_bytes());
        let mut r = (b.handler)(self, &mut args);
        if php_memlimit::is_pending() {
            r = self.oom_after_builtin(r, vm_fcall);
        }
        if r.is_ok() {
            if let Err(e) = self.check_interrupt() {
                r = Err(e);
            }
        }
        // Emptied (`Args::release_in_place`), back to the pool.
        args.release_in_place();
        self.call_bufs.put_args(args);
        // Released by the handler, destructed while its frame is current.
        if object::has_pending_destructors() && self.frames.len() == live + 1 {
            r = self.run_due_after(r);
        }
        if self.frames.len() == live + 1 && self.frames.pooled_at_mut(live).release_builtin() {
            self.frames.pop_cleared_top();
        } else {
            self.pop_frames_to(live + 1);
        }
        r
    }

    /// An internal method called from native code (`zend_call_method`:
    /// `FilterIterator::valid()` for a `foreach`, an inner iterator's
    /// `next()`, ...), as [`Vm::call_builtin_pooled`] calls a function: the
    /// pooled builtin frame above the current one takes `$this`, the
    /// method's scope and the object's class and the arguments, the handler
    /// gets copies of them and the declared defaults of the omitted
    /// parameters, and the frame is released by [`Vm::pop_frames_to`]
    /// (`Frame::release_native_call`). The general way there
    /// (`pending_for_method`, `call_pending_ex`, `call_builtin_framed`,
    /// `call_builtin_impl`) built and moved a pending call and tested each
    /// argument field by field: ~1,000 instructions a call.
    ///
    /// It applies with no observer, to a non-static method that is neither
    /// deprecated nor `#[\NoDiscard]`, whose builtin makes a plain call
    /// ([`Builtin::plain_call_upto`]), given at least its required
    /// arguments and none past its parameters, each a value its parameter
    /// takes as it is (no by-reference parameter among them), and that has
    /// no frameless form for them. `Err` gives the arguments back,
    /// nothing changed, otherwise.
    #[inline(never)]
    fn call_builtin_method_native(
        &mut self,
        o: &Obj,
        m: &Rc<Method>,
        b: &Rc<Builtin>,
        args: Vec<Value>,
    ) -> Result<VmResult<Value>, Vec<Value>> {
        if m.is_static() {
            std::hint::cold_path();
            return Err(args);
        }
        let called = Rc::clone(object::class_of(o));
        self.call_builtin_method_framed(o, m.scope(), called, b, args, true)
    }

    /// The body of [`Vm::call_builtin_method_native`], shared with a call
    /// of a builtin instance method from code on C's ops
    /// (`zend_do_fcall_prepared`): the method of `scope` on `o`, called as
    /// `called`, with the positional `args` (by value). `native` is a call
    /// from native code (`zend_call_function`: interrupts serviced before
    /// the call, and after a throw); a call from PHP code checks them after
    /// the handler only, as `ZEND_DO_FCALL` does. `Err` gives the arguments
    /// back, nothing changed.
    #[inline(never)]
    #[allow(clippy::many_single_char_names, clippy::too_many_lines)] // the native call's names and steps
    pub(crate) fn call_builtin_method_framed(
        &mut self,
        o: &Obj,
        scope: Rc<Class>,
        called: Rc<Class>,
        b: &Rc<Builtin>,
        mut args: Vec<Value>,
        native: bool,
    ) -> Result<VmResult<Value>, Vec<Value>> {
        if self.observer.enabled || b.flags & (flags::DEPRECATED | flags::NODISCARD) != 0 {
            std::hint::cold_path();
            return Err(args);
        }
        let n = args.len();
        let (kind, upto) = b.plain_call_upto();
        if kind != crate::func::PlainCall::Named || n > upto {
            std::hint::cold_path();
            return Err(args);
        }
        let sig = b.signature();
        let nparams = sig.params.len();
        let variadic = b.flags & flags::VARIADIC != 0;
        if n < sig.required as usize || (!variadic && n > nparams) {
            std::hint::cold_path();
            return Err(args);
        }
        // By-value arguments are passed dereferenced (`call_pending_ex`).
        for a in &mut args {
            if let Some(r) = a.as_php_ref() {
                let v = r.get();
                *a = v;
            }
        }
        let table = b.accepts();
        let last = table.last().copied().unwrap_or(u32::MAX);
        if !args.iter().enumerate().all(|(i, v)| {
            crate::func::accepted_param(v, table.get(i).copied().unwrap_or(last), b, i)
        }) {
            std::hint::cold_path();
            return Err(args);
        }
        let class = (b.flags & flags::FRAMELESS) >> flags::FRAMELESS_SHIFT;
        if class != 0 && crate::special::frameless_args(class, &args) {
            std::hint::cold_path();
            return Err(args);
        }
        // `zend_call_function` services pending interrupts before the call.
        if native {
            if let Err(t) = self.check_interrupt() {
                return Ok(Err(t));
            }
        }
        if self.checked_callable.is_some() {
            self.checked_callable = None;
        }
        let mut hargs = self.call_bufs.take_args();
        let live = self.frames.len();
        {
            let frame = self.frames.push_builtin(&self.empty_code);
            if !frame.args().is_empty() {
                frame.args_mut().clear();
            }
            hargs.values.extend(args.iter().map(crate::func::copy_arg));
            frame.args_mut().append(&mut args);
            if !frame.named().is_empty() {
                frame.cold_mut().named.clear();
            }
            set_opt(frame.this_mut(), Some(o.clone()));
            set_opt(frame.closure_mut(), None);
            set_opt(frame.scope_mut(), Some(scope));
            set_opt(frame.called_mut(), Some(Rc::clone(&called)));
            set_opt(frame.magic_name_mut(), None);
            drop(frame.set_func(Some(Func::Builtin(Rc::clone(b)))));
            set_opt(frame.builtin_name_mut(), Some(b.name.clone()));
            frame.set_observer_hidden(false);
        }
        self.call_bufs.put_values(args);
        let given = hargs.values.len();
        hargs.passed.set_prefix_true(given);
        let upto = if variadic {
            nparams.saturating_sub(1)
        } else {
            nparams
        };
        while hargs.values.len() < upto {
            let i = hargs.values.len();
            match self.builtin_default(b, i) {
                Some(d) if i >= sig.required as usize => {
                    hargs.values.push(d);
                    hargs.passed.push(false);
                }
                _ => break,
            }
        }
        hargs.this = Some(o.clone());
        hargs.called = Some(called);
        self.pending_call_dst = None;
        self.magic_call_name = None;
        hargs.func = Some(Rc::clone(b));
        crate::callstats::note_native(b.name.as_bytes());
        let mut r = (b.handler)(self, &mut hargs);
        if php_memlimit::is_pending() {
            // (A method called from internal code: `zend_call_function`.)
            r = self.oom_after_builtin(r, false);
        }
        if r.is_ok() {
            if let Err(e) = self.check_interrupt() {
                r = Err(e);
            }
        }
        if self.checked_callable.is_some() {
            self.checked_callable = None;
        }
        hargs.release_in_place();
        self.call_bufs.put_args(hargs);
        if object::has_pending_destructors() && self.frames.len() == live + 1 {
            r = self.run_due_after(r);
        }
        self.pop_frames_to(live + 1);
        Ok(match r {
            Err(Throw::Exception(old)) if native => self.interrupt_after_throw(old),
            r => r,
        })
    }

    /// [`Vm::call_builtin`] after its [`Vm::fast_builtin_call`] attempt
    /// (which `op_do_call` has just made itself).
    #[inline]
    fn call_builtin_framed(
        &mut self,
        b: &Rc<Builtin>,
        call: PendingCall,
        strict: bool,
    ) -> VmResult<Value> {
        if !self.observer.enabled {
            // php-src's frameless internal calls, where no frame can be seen.
            if crate::special::frameless_call(b, &call) {
                return self.call_builtin_frameless(b, call);
            }
            return self.call_builtin_impl(b, call, strict, false);
        }
        let depth = self.frames.len();
        let keep = std::mem::replace(&mut self.observer.keep_builtin_frame, true);
        let quiet = std::mem::take(&mut self.observer.quiet_builtin);
        let result = self.call_builtin_impl(b, call, strict, quiet);
        self.observer.keep_builtin_frame = keep;
        self.observer_end_frame(depth, result.as_ref().ok(), result.as_ref().err());
        self.frames.truncate(depth);
        result
    }

    /// Fast path for single-argument builtin calls matching deterministic type
    /// predicates (`is_int`, `is_string`, `is_array`, etc.) or scalar functions
    /// (`strlen`, `count`). Avoids full call-frame setup and parameter reflection.
    #[inline]
    fn fast_builtin_call(
        &mut self,
        b: &Builtin,
        call: &mut PendingCall,
    ) -> Option<VmResult<Value>> {
        let id = b.fast_eval_id();
        if id == fe::NONE
            || b.flags & (flags::DEPRECATED | flags::NODISCARD) != 0
            || call.has_named
            || !call.named().is_empty()
            || call.is_ctor
            || call.magic_name().is_some()
            || call.dynamic
            // The names are global functions': a method of the same name
            // (`BcMath\Number::sqrt`) is not one of them.
            || call.scope.is_some()
            || call.this.is_some()
        {
            return None;
        }
        let raw = if call.args.len() == 1 {
            call.args[0].as_opt()?
        } else {
            return None;
        };
        let res = match raw.kind() {
            Kind::Reference(r) => {
                let borrowed = r.try_borrow()?;
                fast_eval(id, &borrowed)?
            }
            _ => fast_eval(id, raw)?,
        };
        if let Err(e) = self.check_interrupt() {
            return Some(Err(e));
        }
        call.args.clear();
        if let Some(v) = call.args.take_spare() {
            self.put_arg_vec(v);
        }
        // (The cold part, `None` for nearly every call here, goes with the
        // call: its drop is one pointer test.)
        Some(Ok(res))
    }
}

/// The functions [`fast_builtin_call`](Vm::fast_builtin_call) evaluates
/// without their handlers, by the id [`fast_eval_id`] gives their names
/// (kept by each [`Builtin`]: `Builtin::fast_eval_id`), so a call matches
/// one byte instead of the name against each of them.
/// The most arguments a direct function takes from a callback
/// ([`Vm::call_prepared_builtin`]), as the tape's leaf calls take
/// (`exec::tape::calls`).
const DIRECT_ARGS: usize = 4;

pub(crate) mod fe {
    /// Not one of them.
    pub(crate) const NONE: u8 = 0;
    pub(crate) const IS_INT: u8 = 1;
    pub(crate) const IS_STRING: u8 = 2;
    pub(crate) const IS_ARRAY: u8 = 3;
    pub(crate) const IS_BOOL: u8 = 4;
    pub(crate) const IS_NULL: u8 = 5;
    pub(crate) const IS_FLOAT: u8 = 6;
    pub(crate) const IS_OBJECT: u8 = 7;
    pub(crate) const IS_RESOURCE: u8 = 8;
    pub(crate) const IS_SCALAR: u8 = 9;
    pub(crate) const IS_NUMERIC: u8 = 10;
    pub(crate) const STRLEN: u8 = 11;
    pub(crate) const COUNT: u8 = 12;
    pub(crate) const ABS: u8 = 13;
    pub(crate) const ORD: u8 = 14;
    pub(crate) const CHR: u8 = 15;
    pub(crate) const IS_ITERABLE: u8 = 16;
    pub(crate) const IS_COUNTABLE: u8 = 17;
    pub(crate) const GETTYPE: u8 = 18;
    pub(crate) const GET_CLASS: u8 = 19;
    pub(crate) const SPL_OBJECT_ID: u8 = 20;
    pub(crate) const ARRAY_IS_LIST: u8 = 21;
    /// `intval($v)`, `floatval($v)`, `boolval($v)` with one argument: the
    /// casts (a by-name call compiles to the cast op; these ids serve calls
    /// made otherwise, a callback's `array_map('intval', ...)`).
    pub(crate) const INTVAL: u8 = 22;
    pub(crate) const FLOATVAL: u8 = 23;
    pub(crate) const BOOLVAL: u8 = 24;
    pub(crate) const CURRENT: u8 = 25;
    pub(crate) const KEY: u8 = 26;
    pub(crate) const ARRAY_KEYS: u8 = 27;
    pub(crate) const ARRAY_VALUES: u8 = 28;
    pub(crate) const ARRAY_KEY_FIRST: u8 = 29;
    pub(crate) const ARRAY_KEY_LAST: u8 = 30;
    /// The last of the ids above (`special::QUICK_FAST` adds them to its
    /// own range).
    pub(crate) const LAST: u8 = ARRAY_KEY_LAST;
    /// A math function of [`super::float_builtin_eval`]: this plus its
    /// [`super::ff`] id.
    pub(crate) const FLOAT_BASE: u8 = 64;
}

/// The [`fe`] id of the builtin named `name`.
pub(crate) fn fast_eval_id(name: &[u8]) -> u8 {
    match name {
        b"is_int" | b"is_integer" | b"is_long" => fe::IS_INT,
        b"is_string" => fe::IS_STRING,
        b"is_array" => fe::IS_ARRAY,
        b"is_bool" => fe::IS_BOOL,
        b"is_null" => fe::IS_NULL,
        b"is_float" | b"is_double" | b"is_real" => fe::IS_FLOAT,
        b"is_object" => fe::IS_OBJECT,
        b"is_resource" => fe::IS_RESOURCE,
        b"is_scalar" => fe::IS_SCALAR,
        b"is_numeric" => fe::IS_NUMERIC,
        b"strlen" => fe::STRLEN,
        b"count" | b"sizeof" => fe::COUNT,
        b"abs" => fe::ABS,
        b"ord" => fe::ORD,
        b"chr" => fe::CHR,
        b"is_iterable" => fe::IS_ITERABLE,
        b"is_countable" => fe::IS_COUNTABLE,
        b"gettype" => fe::GETTYPE,
        b"get_class" => fe::GET_CLASS,
        b"spl_object_id" => fe::SPL_OBJECT_ID,
        b"array_is_list" => fe::ARRAY_IS_LIST,
        b"intval" => fe::INTVAL,
        b"floatval" | b"doubleval" => fe::FLOATVAL,
        b"boolval" => fe::BOOLVAL,
        b"current" | b"pos" => fe::CURRENT,
        b"key" => fe::KEY,
        b"array_keys" => fe::ARRAY_KEYS,
        b"array_values" => fe::ARRAY_VALUES,
        b"array_key_first" => fe::ARRAY_KEY_FIRST,
        b"array_key_last" => fe::ARRAY_KEY_LAST,
        _ => float_fn_id(name).map_or(fe::NONE, |f| fe::FLOAT_BASE + f),
    }
}

/// Whether `n` arguments of a call made from native code go in `call`'s
/// inline buffer ([`Vm::give_args`]): a user function with neither a
/// by-reference nor a variadic parameter, so that `push_user_call` takes
/// its plain branch (which only takes inline arguments).
fn inline_args_fit(call: &PendingCall, n: usize) -> bool {
    match &call.func {
        Func::User(uf) => {
            n <= crate::vm::INLINE_ARGS
                && call.magic_name().is_none()
                && !uf.params.iter().any(|p| p.by_ref || p.variadic)
        }
        Func::Builtin(_) => false,
    }
}

/// Puts `args` into `call`'s inline buffer, dereferenced (as
/// `call_pending_ex` dereferences them); [`inline_args_fit`] said they fit.
fn fill_inline_args(call: &mut PendingCall, args: impl IntoIterator<Item = Value>) {
    call.args.clear();
    for v in args {
        call.args.push(match v.try_into_ref() {
            Ok(r) => r.get(),
            Err(v) => v,
        });
    }
}

#[cfg(test)]
fn fast_builtin_eval(name: &[u8], val: &Value) -> Option<Value> {
    fast_eval(fast_eval_id(name), val)
}

/// What the builtin with [`fe`] id `id` returns for `val`, when its handler
/// reports nothing for it; `None` otherwise (the handler runs).
#[inline]
pub(crate) fn fast_eval(id: u8, val: &Value) -> Option<Value> {
    fast_eval_with(id, val)
}

/// [`fast_eval`], inlined into its caller: with `id` a constant (the
/// `DO_ICALL` handler of one function, `zend_icall_fe`), only that
/// function's arm is left.
#[inline(always)]
#[allow(clippy::inline_always, clippy::too_many_lines)] // one arm per function; a constant `id` leaves one
pub(crate) fn fast_eval_with(id: u8, val: &Value) -> Option<Value> {
    match id {
        fe::INTVAL => crate::exec::plain_cast(crate::opcode::CastKind::Int, val),
        fe::FLOATVAL => crate::exec::plain_cast(crate::opcode::CastKind::Float, val),
        fe::BOOLVAL => crate::exec::plain_cast(crate::opcode::CastKind::Bool, val),
        fe::IS_INT => Some(Value::Bool(val.ty_in(php_runtime::tymask::LONG))),
        fe::IS_STRING => Some(Value::Bool(val.ty_in(php_runtime::tymask::STRING))),
        fe::IS_ARRAY => Some(Value::Bool(val.ty_in(php_runtime::tymask::ARRAY))),
        fe::IS_BOOL => Some(Value::Bool(val.ty_in(php_runtime::tymask::BOOL))),
        fe::IS_NULL => Some(Value::Bool(
            val.ty_in(php_runtime::tymask::UNDEF | php_runtime::tymask::NULL),
        )),
        fe::IS_FLOAT => Some(Value::Bool(val.ty_in(php_runtime::tymask::DOUBLE))),
        fe::IS_OBJECT => Some(Value::Bool(val.ty_in(php_runtime::tymask::OBJECT))),
        fe::IS_RESOURCE => Some(Value::Bool(
            matches!(val.kind(), Kind::Resource(r) if !r.is_closed()),
        )),
        fe::IS_SCALAR => Some(Value::Bool(val.ty_in(
            php_runtime::tymask::LONG
                | php_runtime::tymask::DOUBLE
                | php_runtime::tymask::STRING
                | php_runtime::tymask::BOOL,
        ))),
        fe::IS_NUMERIC => Some(Value::Bool(match val.kind() {
            Kind::Int(_) | Kind::Float(_) => true,
            Kind::Str(s) => php_runtime::numeric::is_numeric(s.as_bytes()),
            _ => false,
        })),
        fe::STRLEN => match val.kind() {
            Kind::Str(s) => Some(Value::Int(i64::try_from(s.len()).unwrap_or(i64::MAX))),
            _ => None,
        },
        fe::COUNT => match val.kind() {
            Kind::Array(a) => Some(Value::Int(i64::try_from(a.len()).unwrap_or(i64::MAX))),
            _ => None,
        },
        fe::CURRENT => match val.kind() {
            Kind::Array(a) => Some(a.current().map_or(Value::Bool(false), Value::deref)),
            _ => None,
        },
        fe::KEY => match val.kind() {
            Kind::Array(a) => Some(
                a.current_key()
                    .map_or(Value::Null, php_runtime::ArrayKey::to_value),
            ),
            _ => None,
        },
        fe::ARRAY_KEYS => match val.kind() {
            Kind::Array(a)
                if a.is_empty()
                    || php_memlimit::would_fit(
                        a.len().saturating_mul(64).saturating_add(1 << 16),
                    ) =>
            {
                Some(Value::Array(a.keys_to_packed()))
            }
            _ => None,
        },
        fe::ARRAY_VALUES => match val.kind() {
            Kind::Array(a)
                if a.is_empty()
                    || php_memlimit::would_fit(
                        a.len().saturating_mul(64).saturating_add(1 << 16),
                    ) =>
            {
                Some(Value::Array(php_stdarr::basic::array_values(a)))
            }
            _ => None,
        },
        fe::ARRAY_KEY_FIRST => match val.kind() {
            Kind::Array(a) => Some(php_stdarr::basic::array_key_first(a)),
            _ => None,
        },
        fe::ARRAY_KEY_LAST => match val.kind() {
            Kind::Array(a) => Some(php_stdarr::basic::array_key_last(a)),
            _ => None,
        },
        fe::ABS => match val.kind() {
            Kind::Int(i) if *i != i64::MIN => Some(Value::Int(i.abs())),
            Kind::Float(f) => Some(Value::Float(f.abs())),
            _ => None,
        },
        fe::ORD => match val.kind() {
            Kind::Str(s) if s.len() == 1 => Some(Value::Int(i64::from(s.as_bytes()[0]))),
            _ => None,
        },
        fe::CHR => match val.kind() {
            // The shared one-character string (`ZSTR_CHAR`), as the
            // handler returns it.
            Kind::Int(c) => u8::try_from(*c)
                .ok()
                .map(|c| Value::Str(ZStr::from_byte(c))),
            _ => None,
        },
        // `is_iterable()`, `is_countable()` (`mixed`): an array, or an
        // object of a class implementing the interface.
        fe::IS_ITERABLE | fe::IS_COUNTABLE => Some(Value::Bool(match val.kind() {
            Kind::Array(_) => true,
            Kind::Object(o) => {
                crate::object::class_of(o).instance_of_name(if id == fe::IS_ITERABLE {
                    b"traversable"
                } else {
                    b"countable"
                })
            }
            _ => false,
        })),
        fe::GETTYPE => Some(Value::Str(ZStr::from(val.legacy_type_name()))),
        // The ones taking an object, or an array: any other argument is
        // the handler's to refuse (its `TypeError`).
        fe::GET_CLASS => match val.kind() {
            Kind::Object(o) => Some(Value::Str(crate::object::class_of(o).name.clone())),
            _ => None,
        },
        fe::SPL_OBJECT_ID => match val.kind() {
            Kind::Object(o) => Some(Value::Int(i64::from(o.handle()))),
            _ => None,
        },
        fe::ARRAY_IS_LIST => match val.kind() {
            Kind::Array(a) => Some(Value::Bool(a.is_list())),
            _ => None,
        },
        id if id >= fe::FLOAT_BASE => float_fn_eval(id - fe::FLOAT_BASE, val),
        _ => None,
    }
}

/// The functions [`float_builtin_eval`] evaluates, by the id
/// [`float_fn_id`] gives their names: what a caller that resolved the name
/// once (a tape instruction) carries instead of it.
pub(crate) mod ff {
    pub(crate) const SQRT: u8 = 0;
    pub(crate) const SIN: u8 = 1;
    pub(crate) const COS: u8 = 2;
    pub(crate) const FLOOR: u8 = 3;
    pub(crate) const CEIL: u8 = 4;
    pub(crate) const ROUND: u8 = 5;
    pub(crate) const EXP: u8 = 6;
    pub(crate) const TAN: u8 = 7;
    pub(crate) const ATAN: u8 = 8;
    pub(crate) const LOG: u8 = 9;
    pub(crate) const LOG10: u8 = 10;
    pub(crate) const ASIN: u8 = 11;
    pub(crate) const ACOS: u8 = 12;
    pub(crate) const SINH: u8 = 13;
    pub(crate) const COSH: u8 = 14;
    pub(crate) const TANH: u8 = 15;
    pub(crate) const ASINH: u8 = 16;
    pub(crate) const ACOSH: u8 = 17;
    pub(crate) const ATANH: u8 = 18;
    pub(crate) const EXPM1: u8 = 19;
    pub(crate) const LOG1P: u8 = 20;
    pub(crate) const DEG2RAD: u8 = 21;
    pub(crate) const RAD2DEG: u8 = 22;
    pub(crate) const IS_NAN: u8 = 23;
    pub(crate) const IS_FINITE: u8 = 24;
    pub(crate) const IS_INFINITE: u8 = 25;
    /// One more than the largest id.
    pub(crate) const COUNT: u8 = 26;
}

/// The id ([`ff`]) of the function of [`float_builtin_eval`] named `name`
/// (lower case); `None` for any other name.
#[inline]
pub(crate) fn float_fn_id(name: &[u8]) -> Option<u8> {
    Some(match name {
        b"sqrt" => ff::SQRT,
        b"sin" => ff::SIN,
        b"cos" => ff::COS,
        b"floor" => ff::FLOOR,
        b"ceil" => ff::CEIL,
        b"round" => ff::ROUND,
        b"exp" => ff::EXP,
        b"tan" => ff::TAN,
        b"atan" => ff::ATAN,
        // `log()` without a base: `log(num)`.
        b"log" => ff::LOG,
        b"log10" => ff::LOG10,
        b"asin" => ff::ASIN,
        b"acos" => ff::ACOS,
        b"sinh" => ff::SINH,
        b"cosh" => ff::COSH,
        b"tanh" => ff::TANH,
        b"asinh" => ff::ASINH,
        b"acosh" => ff::ACOSH,
        b"atanh" => ff::ATANH,
        b"expm1" => ff::EXPM1,
        b"log1p" => ff::LOG1P,
        b"deg2rad" => ff::DEG2RAD,
        b"rad2deg" => ff::RAD2DEG,
        b"is_nan" => ff::IS_NAN,
        b"is_finite" => ff::IS_FINITE,
        b"is_infinite" => ff::IS_INFINITE,
        _ => {
            std::hint::cold_path();
            return None;
        }
    })
}

/// Whether each argument a by-reference parameter takes is a reference
/// (`ref_args`: bit `n` for parameter `n`): `zend_call_function` binds the
/// parameter to it. Any other argument there takes the general way, which
/// warns that it must be passed by reference.
#[inline]
pub(crate) fn refs_for_ref_params(ref_args: u64, args: &[Value]) -> bool {
    ref_args == 0
        || args
            .iter()
            .enumerate()
            .all(|(i, a)| ref_args & (1u64 << i.min(63)) == 0 || a.is_reference())
}

/// `round($num, $precision)` of an int or float `$num` and an int
/// `$precision` (half up, as `math::round_long` / `_php_math_round`);
/// `None` for any other argument, which takes the function's own way.
#[inline]
pub(crate) fn round_places_eval(num: &Value, places: &Value) -> Option<Value> {
    use php_support::fmt::{php_round, RoundingMode};
    let places = php_stdstr::math::round_places(places.as_int()?);
    #[allow(clippy::cast_precision_loss)]
    Some(Value::Float(match num.kind() {
        Kind::Float(x) => php_round(*x, places, RoundingMode::HalfUp),
        Kind::Int(i) => php_stdstr::math::round_long(*i, places)
            .unwrap_or_else(|| php_round(*i as f64, places, RoundingMode::HalfUp)),
        _ => return None,
    }))
}

/// [`float_builtin_eval`] of the function with id `id` ([`ff`]); `None`
/// for an id that names none and for an argument that is neither an int
/// nor a float.
#[inline]
pub(crate) fn float_fn_eval(id: u8, val: &Value) -> Option<Value> {
    use php_stdstr::math as m;
    let x = if let Some(f) = val.as_float() {
        f
    } else {
        // `Z_PARAM_NUMBER`: `floor()`/`ceil()`/`round()` of an int are
        // `(double) $num` (`round()` with no places:
        // `math::round_long(num, 0)`).
        #[allow(clippy::cast_precision_loss)]
        let f = val.as_int()? as f64;
        if matches!(id, ff::FLOOR | ff::CEIL | ff::ROUND) {
            return Some(Value::Float(f));
        }
        f
    };
    let r = match id {
        ff::SQRT => x.sqrt(),
        ff::SIN => x.sin(),
        ff::COS => x.cos(),
        ff::FLOOR => x.floor(),
        ff::CEIL => x.ceil(),
        ff::ROUND => php_support::fmt::php_round(x, 0, php_support::fmt::RoundingMode::HalfUp),
        ff::EXP => x.exp(),
        ff::TAN => x.tan(),
        ff::ATAN => x.atan(),
        ff::LOG => x.ln(),
        ff::LOG10 => x.log10(),
        ff::ASIN => x.asin(),
        ff::ACOS => x.acos(),
        ff::SINH => x.sinh(),
        ff::COSH => x.cosh(),
        ff::TANH => x.tanh(),
        ff::ASINH => m::asinh(x),
        ff::ACOSH => m::acosh(x),
        ff::ATANH => m::atanh(x),
        ff::EXPM1 => x.exp_m1(),
        ff::LOG1P => x.ln_1p(),
        ff::DEG2RAD => m::deg2rad(x),
        ff::RAD2DEG => m::rad2deg(x),
        ff::IS_NAN => return Some(Value::Bool(x.is_nan())),
        ff::IS_FINITE => return Some(Value::Bool(x.is_finite())),
        ff::IS_INFINITE => return Some(Value::Bool(x.is_infinite())),
        _ => return None,
    };
    Some(Value::Float(r))
}

/// The method of `cls` named `name` (any case), looked up by its lower-case
/// name; a short name is lowered on the stack (`offsetGet`, `current` and
/// the others the engine calls by name, each call: a `String` each time
/// before).
fn method_by_name(cls: &Class, name: &str) -> Option<Rc<Method>> {
    let b = name.as_bytes();
    if !b.iter().any(u8::is_ascii_uppercase) {
        return cls.methods.get(b).cloned();
    }
    let mut buf = [0u8; 32];
    match buf.get_mut(..b.len()) {
        Some(lc) => {
            for (d, c) in lc.iter_mut().zip(b) {
                *d = c.to_ascii_lowercase();
            }
            cls.methods.get(&*lc).cloned()
        }
        None => cls
            .methods
            .get(name.to_ascii_lowercase().as_bytes())
            .cloned(),
    }
}

impl Vm {
    /// `zend_try_compile_special_func()`: statically named calls without
    /// named arguments that php-src compiles to dedicated opcodes, so no
    /// internal call exists for observers to see. Inside a function body,
    /// `func_num_args()` / `func_get_args()` become `ZEND_FUNC_NUM_ARGS` /
    /// `ZEND_FUNC_GET_ARGS`; `strlen($x)` becomes `ZEND_STRLEN`. (A
    /// `call_user_func()` / `call_user_func_array()` php-src compiles to
    /// `ZEND_INIT_USER_CALL` compiles to `Op::InitUserCall` here too, so
    /// no builtin call is made for it.) (Only consulted while observers
    /// are enabled.)
    fn compiles_to_opcode(&self, b: &Builtin, call: &PendingCall) -> bool {
        if !call.direct || call.has_named {
            return false;
        }
        match b.name.as_bytes() {
            b"func_num_args" | b"func_get_args" => {
                call.args.is_empty()
                    && self
                        .frames
                        .last()
                        .is_some_and(|caller| caller.kind() == FrameKind::Function)
            }
            b"strlen" => call.args.len() == 1,
            _ => false,
        }
    }

    #[allow(clippy::too_many_lines)] // the builtin call protocol (zend_execute_internal)
    fn call_builtin_impl(
        &mut self,
        b: &Rc<Builtin>,
        mut call: PendingCall,
        strict: bool,
        quiet: bool,
    ) -> VmResult<Value> {
        let vm_fcall = call.vm_fcall;
        // A native `__call`/`__callStatic` gets the called name through
        // `vm.magic_call_name()`.
        self.magic_call_name = call.take_magic_name();
        // A resolution left by an earlier builtin's callable argument is
        // not this call's.
        if self.checked_callable.is_some() {
            self.checked_callable = None;
        }
        let ctor_this = if call.is_ctor {
            call.this.clone()
        } else {
            None
        };
        let nparams = b.params.len();
        let variadic = b.flags & flags::VARIADIC != 0;
        let npassed = call.args.len();
        // Zero-argument calls (func_num_args() and friends) never touch the
        // buffer pools: empty Vecs are free.
        let (mut values, mut passed): (Vec<Value>, Vec<bool>) = if npassed == 0 && nparams == 0 {
            (Vec::new(), Vec::new())
        } else {
            let cap = nparams.max(npassed);
            let mut values = self.call_bufs.take_values();
            values.reserve(cap);
            let mut passed = self.call_bufs.take_passed();
            passed.reserve(cap);
            (values, passed)
        };
        if b.flags & flags::DEPRECATED != 0
            && !std::mem::take(&mut self.builtin_deprecation_reported)
        {
            // Before zpp, like ZEND_DO_ICALL.
            self.check_deprecated_call(&call)?;
        }
        // Builtin frame (for backtraces and func_get_args of callers),
        // pushed before zpp so arity and argument errors show it. It is
        // pushed first and filled in place: a `Frame` is a few hundred
        // bytes, and every move of one is a `memcpy`.
        // (`call_user_func[_array]()` written by name never gets here: it
        // compiles to `Op::InitUserCall`, as php-src's does.)
        let builtin_name = Some(b.name.clone());
        // Computed before the push: `compiles_to_opcode` inspects the caller.
        let observer_hidden = self.observer.enabled
            && (quiet
                || (b.name.as_bytes() == b"__destruct"
                    && call.scope.as_ref().is_some_and(|c| {
                        matches!(
                            c.name.as_bytes(),
                            b"Generator" | b"Fiber" | b"_ZendTestFiber"
                        )
                    }))
                || self.compiles_to_opcode(b, &call));
        // The frame takes the pending call's argument buffer as is
        // (php-src's arguments stay in the call frame on the VM stack); the
        // handler gets copies.
        let pushed_args = std::mem::take(&mut call.args);
        // The builtin frame, readied in place in the frame pool (a pooled
        // frame keeps its buffers for the next user call at this depth)
        // and without allocating: no compiled variables, temporaries or
        // pending calls (a handler that starts a call grows `calls` then),
        // and the argument buffer is the call's own. Only the named
        // arguments, `$this` and scopes the call has are copied; every
        // other field is in its released state.
        let magic_name = self.magic_call_name.clone();
        let frame = self.frames.push_builtin(&self.empty_code);
        if !call.named().is_empty() {
            let named = &mut frame.cold_mut().named;
            named.clear();
            named.extend_from_slice(call.named());
        }
        let spare_args = std::mem::replace(frame.args_mut(), pushed_args.into_vec());
        set_opt(frame.this_mut(), call.this.clone());
        set_opt(frame.closure_mut(), call.closure.clone());
        drop(frame.set_func(Some(call.func.clone())));
        set_opt(frame.scope_mut(), call.scope.clone());
        set_opt(frame.called_mut(), call.called.clone());
        set_opt(frame.builtin_name_mut(), builtin_name);
        set_opt(frame.magic_name_mut(), magic_name);
        frame.set_observer_hidden(observer_hidden);
        if spare_args.capacity() > 0 {
            self.put_arg_vec(spare_args);
        }
        let depth = self.frames.len();
        self.observer_begin_top();
        // `zend_execute_internal` wraps the handler, which parses its own
        // arguments: internal enter precedes arity and type checks.
        self.observer_internal(depth - 1, None);
        // The display name is only needed for error messages: build it lazily.
        let fname =
            |vm: &Self| vm.func_display(&Func::Builtin(b.clone()), vm.frames[depth - 1].scope());
        // Named arguments its variadic parameter does not take.
        let refused = !call.named().is_empty()
            && b.params
                .last()
                .is_some_and(|p| p.variadic && p.promote & crate::opcode::NAMED_VARIADIC == 0);
        if refused && refuses_names_first(b.name.as_bytes()) {
            self.builtin_before_args(b);
            let name = fname(self);
            let e = self.names_refused(&name);
            return self.builtin_arg_error(depth, e);
        }
        // Arity.
        if npassed < b.required as usize && (!call.has_named || !call.named().is_empty()) {
            self.builtin_before_args(b);
            let name = fname(self);
            let e = self.arg_count_error_builtin(&name, b, npassed);
            return self.builtin_arg_error(depth, e);
        }
        if !variadic && npassed > nparams {
            self.builtin_before_args(b);
            let name = fname(self);
            let e = self.arg_count_error_builtin(&name, b, npassed);
            return self.builtin_arg_error(depth, e);
        }
        let nframe_args = npassed;
        if !call.has_named {
            // Positional fast path: all passed arguments are in place without
            // gaps. Arity, type acceptance check and copying into `values` are
            // performed in a single pass.
            for i in 0..npassed {
                let p = if i < nparams {
                    &b.params[i]
                } else {
                    &b.params[nparams - 1]
                };
                let mut v = self.frames[depth - 1].args()[i].as_opt().unwrap().clone();
                let accepted = match &p.ty {
                    None => true,
                    Some(ty) => {
                        p.by_ref
                            || p.promote & crate::opcode::UNCHECKED_TYPE != 0
                            || ty.is_mixed()
                            || accepts_without_coercion(ty.mask, &v)
                    }
                };
                if !accepted {
                    self.builtin_before_args(b);
                    if let Some(e) = self.earlier_arg_error(b, &call, i, &values) {
                        return self.builtin_arg_error(depth, e);
                    }
                    if let Err(e) =
                        self.coerce_builtin_arg(b, &call, strict, i, &mut v, depth, nframe_args)
                    {
                        return self.builtin_arg_error(depth, e);
                    }
                }
                values.push(v);
                passed.push(true);
            }
            if !variadic || values.len() + 1 < nparams {
                let upto = if variadic {
                    nparams.saturating_sub(1)
                } else {
                    nparams
                };
                while values.len() < upto {
                    let i = values.len();
                    match self.builtin_default(b, i) {
                        Some(d) if i >= b.required as usize => {
                            values.push(d);
                            passed.push(false);
                        }
                        _ => break,
                    }
                }
            }
        } else {
            for i in 0..npassed {
                match self.frames[depth - 1].args()[i].clone().into_opt() {
                    Some(v) => {
                        values.push(v);
                        passed.push(true);
                    }
                    None => {
                        if i < b.required as usize {
                            let pname = b
                                .params
                                .get(i)
                                .map_or_else(String::new, |p| p.name.to_string_lossy());
                            let fname = fname(self);
                            let e = self.make_throw(
                                "ArgumentCountError",
                                &format!("{fname}(): Argument #{} (${pname}) not passed", i + 1),
                            );
                            return self.builtin_arg_error(depth, e);
                        }
                        // `zend_handle_undef_args()`: a parameter a named
                        // argument skips gets its arginfo default and counts
                        // as passed (`fputcsv(..., eol: ...)` has an
                        // `$escape`); one without a known default cannot be
                        // skipped. A default the function applies itself
                        // (an enum case, `X::class`) stays unpassed.
                        let d = self.builtin_default(b, i);
                        if d.is_none() {
                            if let Some(p) = b
                                .params
                                .get(i)
                                .filter(|p| p.default_text().is_none_or(|t| t.trim() == "UNKNOWN"))
                            {
                                let pname = p.name.to_string_lossy();
                                let shown = fname(self);
                                // A parameter declared without a default is a
                                // required one (`zend_missing_arg_error`).
                                let msg = if p.default_text.is_none()
                                    || p.promote & crate::opcode::SELF_COUNTED != 0
                                {
                                    format!("{shown}(): Argument #{} (${pname}) not passed", i + 1)
                                } else {
                                    format!(
                                        "{shown}(): Argument #{} (${pname}) must be passed explicitly, because the default value is not known",
                                        i + 1
                                    )
                                };
                                let e = self.make_throw("ArgumentCountError", &msg);
                                return self.builtin_arg_error(depth, e);
                            }
                        }
                        passed.push(d.is_some());
                        values.push(d.unwrap_or_default());
                    }
                }
            }
            // Omitted trailing optional parameters get their declared defaults
            // (not marked as passed); backtraces only show the passed ones.
            if !variadic || values.len() + 1 < nparams {
                let upto = if variadic { nparams - 1 } else { nparams };
                while values.len() < upto {
                    let i = values.len();
                    match self.builtin_default(b, i) {
                        Some(d) if i >= b.required as usize => {
                            values.push(d);
                            passed.push(false);
                        }
                        _ => break,
                    }
                }
            }
            if values.len() < b.required as usize {
                let i = values.len();
                let pname = b
                    .params
                    .get(i)
                    .map_or_else(String::new, |p| p.name.to_string_lossy());
                let fname = fname(self);
                let e = self.make_throw(
                    "ArgumentCountError",
                    &format!("{fname}(): Argument #{} (${pname}) not passed", i + 1),
                );
                return self.builtin_arg_error(depth, e);
            }
            // Only named-argument gaps (`None`s, now filled with defaults) can
            // make `values` differ from the copy taken when the frame was pushed.
            if let Some(f) = self.frames.get_mut(depth - 1) {
                frame_args(&values[..nframe_args], f.args_mut());
            }
            // Type coercion.
            // (Before it refuses named arguments, a function checks the
            // parameters before its variadic one, `Z_PARAM_VARIADIC`, which
            // for these takes the first argument too.)
            let checked = match b.name.as_bytes() {
                _ if !refused => values.len(),
                b"array_diff" | b"array_replace" | b"array_replace_recursive" => 0,
                _ => values.len().min(nparams - 1),
            };
            for i in 0..checked {
                if !passed[i] {
                    continue;
                }
                let v = &values[i];
                let p = if i < nparams {
                    &b.params[i]
                } else if variadic {
                    &b.params[nparams - 1]
                } else {
                    continue;
                };
                let Some(ty) = &p.ty else { continue };
                if p.by_ref || p.promote & crate::opcode::UNCHECKED_TYPE != 0 {
                    continue;
                }
                // Fast path: the value already has an accepted type, so
                // `verify_type` would accept it unchanged and without side effects.
                if ty.is_mixed() || accepts_without_coercion(ty.mask, v) {
                    continue;
                }
                self.builtin_before_args(b);
                if let Some(e) = self.earlier_arg_error(b, &call, i, &values[..i]) {
                    return self.builtin_arg_error(depth, e);
                }
                let v = &mut values[i];
                if let Err(e) = self.coerce_builtin_arg(b, &call, strict, i, v, depth, nframe_args)
                {
                    return self.builtin_arg_error(depth, e);
                }
            }
            if refused {
                self.builtin_before_args(b);
                let earlier = self.earlier_arg_error(b, &call, checked, &values[..checked]);
                let name = fname(self);
                let e = earlier.unwrap_or_else(|| self.names_refused(&name));
                return self.builtin_arg_error(depth, e);
            }
        }
        if call.dynamic && self.frames[depth - 1].scope().is_none() {
            if let Some(e) = self.forbidden_dynamic_call(b) {
                return self.builtin_arg_error(depth, e);
            }
        }
        let mut args = Args {
            values: values.into(),
            passed: passed.into(),
            named: call.take_named(),
            this: call.this,
            called: call.called,
            func: Some(b.clone()),
        };
        if std::ptr::eq(self.icall_mirror.2, Rc::as_ptr(b)) {
            std::hint::cold_path();
            self.mirror_icall_args(&args);
        }
        crate::callstats::note_native(b.name.as_bytes());
        let mut r = (b.handler)(self, &mut args);
        r = self.flush_typed_arg_writes(r);
        self.observer_internal(depth - 1, Some(&r));
        if php_memlimit::is_pending() {
            r = self.oom_after_builtin(r, vm_fcall);
        }
        // Blocking builtins (sleep, stream reads) return to a pending
        // interrupt.
        if r.is_ok() {
            if let Err(e) = self.check_interrupt() {
                r = Err(e);
            }
        }
        // The resolution of this call's callable argument
        // (`coerce_builtin_arg`) goes with the call: kept until the next
        // builtin call cleared it, it held the callable, and what a
        // closure captured was destructed that much later than under
        // php-src (`array_map($f, $a); unset($f);`).
        if self.checked_callable.is_some() {
            self.checked_callable = None;
        }
        // Objects released by the builtin (e.g. by-ref outputs overwriting
        // the last reference) are destructed while its frame is still
        // active, so traces show `[internal function]` + the builtin.
        args.release_into(&mut self.call_bufs);
        // Emptied by `release_into`: no drop glue to run.
        std::mem::forget(args);
        if object::has_pending_destructors() && self.frames.len() == depth {
            r = self.run_due_after(r);
        }
        self.pop_frames_to(depth);
        if let Some(t) = &ctor_this {
            // `zend_object_store_ctor_failed` for native constructors.
            if r.is_err() {
                let d = object::data(t);
                d.flags.set(d.flags.get() | object::oflags::DESTRUCTED);
            }
            // `OBJ_RELEASE(This)` of `new` (`ZEND_CALL_RELEASE_THIS`).
            crate::gc::released_ctor_this(t);
        }
        r
    }

    /// A `memory_limit` violation the builtin just ran into, raised while
    /// its frame is still the current one: `ZEND_VM_FCALL_INTERRUPT_CHECK(call)`
    /// after the handler (`zend_fcall_interrupt` ->
    /// `zend_handle_delayed_oom`), so the fatal error's trace starts with
    /// the builtin and its arguments (`#0 t.php(2): str_repeat('x', 100)`).
    /// That check is the VM's (`vm_fcall`: `ZEND_DO_ICALL`, `ZEND_DO_FCALL`);
    /// a builtin called from internal code (`zend_call_function`: a
    /// callback) leaves the violation pending for [`Vm::oom_after_call`],
    /// once its frame is popped.
    #[cold]
    #[inline(never)]
    pub(crate) fn oom_after_builtin(
        &mut self,
        r: VmResult<Value>,
        vm_fcall: bool,
    ) -> VmResult<Value> {
        if !vm_fcall {
            return r;
        }
        self.oom_after_call(r)
    }

    /// `zend_call_function`'s interrupt check after the call (and the
    /// VM's after an internal function's handler): the pending
    /// `memory_limit` violation raised with the frame now current on top
    /// of the trace, the call's result released.
    #[cold]
    #[inline(never)]
    pub(crate) fn oom_after_call(&mut self, r: VmResult<Value>) -> VmResult<Value> {
        // Outside a script (request start-up parses the input through
        // natives, with no frame below theirs), the violation stays
        // pending for the VM to raise where the request fails.
        if !self.executor_active || !self.has_calling_frame() {
            return r;
        }
        // A builtin that ended in a fatal error (or `exit`) bailed out in
        // C, so `ZEND_VM_FCALL_INTERRUPT_CHECK` never ran: the violation
        // is not reported a second time (ext/uri's memory model reports
        // its own, `oom_whatwg_idna_host`). One that returned through
        // `RETURN_OOM()` (`raise_memory_limit`) did not bail out: its
        // error is the violation this check reports.
        if matches!(r, Err(Throw::Fatal | Throw::Exit)) && !self.oom_returned {
            let _ = php_memlimit::take();
            return r;
        }
        match self.raise_pending_oom() {
            Ok(()) => r,
            Err(e) => Err(e),
        }
    }

    /// The error of an argument before `i` that its function checks itself:
    /// a by-reference array (`Z_PARAM_ARRAY_EX`) or a resource (no type in
    /// the signature). `ZEND_PARSE_PARAMETERS_START` parses the arguments in
    /// order and stops at the first failure, so that error comes before
    /// anything argument `i` raises, a deprecation included. Only asked when
    /// argument `i` does not have its type as it is.
    #[cold]
    #[inline(never)]
    fn earlier_arg_error(
        &mut self,
        b: &Rc<Builtin>,
        call: &PendingCall,
        i: usize,
        values: &[Value],
    ) -> Option<Throw> {
        use crate::types::mask;
        let (n, param, value, ty) =
            b.params
                .iter()
                .zip(values)
                .take(i)
                .enumerate()
                .find_map(|(n, (param, value))| {
                    let value = value.deref();
                    let ty = match &param.ty {
                        Some(ty) if param.by_ref && ty.mask == mask::ARRAY && !ty.has_classes() => {
                            "array"
                        }
                        None if !param.by_ref
                            && matches!(
                                param.name.as_bytes(),
                                b"stream" | b"from" | b"to" | b"socket" | b"process" | b"filter"
                            ) =>
                        {
                            "resource"
                        }
                        _ => return None,
                    };
                    let ok = match value.kind() {
                        Kind::Array(_) => ty == "array",
                        Kind::Resource(_) => ty == "resource",
                        _ => false,
                    };
                    (!ok).then_some((n, param, value, ty))
                })?;
        let msg = format!(
            "{}(): Argument #{} (${}) must be of type {ty}, {} given",
            self.func_display(&Func::Builtin(b.clone()), call.scope.as_ref()),
            n + 1,
            param.name.to_string_lossy(),
            given_type(&value)
        );
        Some(self.make_throw("TypeError", &msg))
    }

    /// The zpp of builtin argument `i` (`v`) whose value does not already
    /// have an accepted type: callable checks, weak-mode coercion and the
    /// `TypeError`. Out of line: the common call has accepted types only.
    #[cold]
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn coerce_builtin_arg(
        &mut self,
        b: &Rc<Builtin>,
        call: &PendingCall,
        strict: bool,
        i: usize,
        v: &mut Value,
        depth: usize,
        nframe_args: usize,
    ) -> Result<(), Throw> {
        let nparams = b.params.len();
        let p = if i < nparams {
            &b.params[i]
        } else {
            &b.params[nparams - 1]
        };
        let Some(ty) = &p.ty else { return Ok(()) };
        // `@zpp-object`: parsed as `object`, whatever classes arginfo names.
        let widened = p.zpp_object_type();
        let ty = widened.as_ref().unwrap_or(ty);
        let ctx = TypeCtx {
            scope: call.scope.as_ref(),
            called: call.called.as_ref(),
            strict,
            internal_arg: Some(crate::typecheck::InternalArg {
                func: b,
                argn: i + 1,
                param: &p.name,
            }),
        };
        // The function's and the parameter's display names, for the
        // messages only (most calls need neither).
        let names = |vm: &Self| {
            (
                vm.func_display(&Func::Builtin(b.clone()), call.scope.as_ref()),
                p.name.to_string_lossy(),
            )
        };
        if ty.mask & crate::types::mask::CALLABLE != 0
            && !ty.has_classes()
            && ty.mask & !(crate::types::mask::CALLABLE | crate::types::mask::NULL) == 0
            && !(ty.allows_null() && v.is_null())
        {
            // A Closure is always callable, and its resolution has no
            // effect.
            if let KindMut::Object(o) = v.kind_mut() {
                if object::class_of(o).lc_name.as_bytes() == b"closure" {
                    return Ok(());
                }
            }
            let resolved = self.zend_is_callable(v, true)?;
            if let Ok(call) = resolved {
                // `Z_PARAM_FUNC` hands the resolution to the function
                // (`zend_fcall_info_cache`): `call_user_func[_array]()`
                // takes it instead of resolving the callable again, when
                // resolving it cannot raise a callable deprecation.
                if plain_callable(v) || class_method_pair(v) {
                    self.checked_callable = Some((v.clone(), call));
                }
                return Ok(());
            }
            if let Err(why) = resolved {
                // `Z_PARAM_FUNC` checks without suppressing the callable
                // deprecations; a valid callable emits them when the
                // function resolves it, an invalid one here (a class that
                // was not found has none, and is not autoloaded twice).
                if !why.contains("not found") {
                    let _ = self.zend_is_callable(v, false)?;
                }
                let (fname, pname) = names(self);
                let nul = if ty.allows_null() { " or null" } else { "" };
                return Err(self.make_throw(
                    "TypeError",
                    &format!(
                        "{fname}(): Argument #{} (${pname}) must be a valid callback{nul}, {why}",
                        i + 1
                    ),
                ));
            }
            return Ok(());
        }
        if !self.verify_type(ty, v, &ctx)? {
            let (fname, pname) = names(self);
            let msg = if ty.mask & crate::types::mask::CALLABLE != 0
                && !ty.has_classes()
                && ty.mask & !(crate::types::mask::CALLABLE | crate::types::mask::NULL) == 0
            {
                let why = self.callable_error(v);
                let nul = if ty.allows_null() { " or null" } else { "" };
                format!(
                    "{fname}(): Argument #{} (${pname}) must be a valid callback{nul}, {why}",
                    i + 1
                )
            } else {
                format!(
                    "{fname}(): Argument #{} (${pname}) must be of type {}, {} given",
                    i + 1,
                    builtin_param_type_name(ty),
                    given_type(v)
                )
            };
            return Err(self.make_throw("TypeError", &msg));
        }
        // Weak-mode zpp converts to a string in place
        // (`zend_parse_arg_str_weak`), which backtraces show; other scalar
        // conversions only fill C locals, leaving the argument as passed
        // (`NULL` for a deprecated null-to-int).
        if v.ty_in(php_runtime::tymask::STRING) && i < nframe_args {
            if let Some(slot) = self
                .frames
                .get_mut(depth - 1)
                .and_then(|f| f.args_mut().get_mut(i))
            {
                *slot = v.clone();
            }
        }
        Ok(())
    }

    /// The default of native parameter `i`: a parsed literal, or a
    /// constant (`SOME_CONST`, `Class::CONST`) resolved at call time.
    ///
    /// The literal (what nearly every omitted parameter has) is read in
    /// line; only a default given by name goes out of line.
    #[inline(always)]
    #[allow(clippy::inline_always)]
    pub(crate) fn builtin_default(&mut self, b: &Builtin, i: usize) -> Option<Value> {
        if let Some(v) = b.defaults.get(i).and_then(Value::as_opt) {
            if !v.is_refcounted() {
                // SAFETY: non-refcounted scalar value is bitwise Copy.
                return Some(unsafe { std::ptr::read(v) });
            }
            return Some(clone_value(v));
        }
        if i < 8 && b.named_default_absent.get() & (1u8 << i) != 0 {
            return None;
        }
        self.builtin_default_named(b, i)
    }

    /// [`Vm::builtin_default`] of a parameter whose default is not a
    /// literal: a constant's value, or `None`.
    ///
    /// The resolution is kept with the function ([`Builtin::cached_default`])
    /// when it cannot change: no default (`UNKNOWN`, text that names no
    /// constant), or the scalar value of a constant of the engine or an
    /// extension (`SORT_STRING`) or of an internal class: those are
    /// registered at start-up and cannot be redefined. Resolved on every
    /// call, the text's trim, its scan and the constant table's lookup cost
    /// ~120 instructions per omitted parameter (~355 an `array_unique($a)`).
    /// A constant a script defined, or a value that is not a scalar, is
    /// looked up every time, as before.
    #[inline(never)]
    fn builtin_default_named(&mut self, b: &Builtin, i: usize) -> Option<Value> {
        match b.cached_default(i) {
            crate::func::NamedDefault::Absent => return None,
            crate::func::NamedDefault::Value(v) => return Some(v),
            crate::func::NamedDefault::Unresolved => {}
        }
        match self.resolve_builtin_default(b, i) {
            DefaultResolution::Absent => {
                if i < b.params.len() {
                    b.cache_default(i, None);
                }
                None
            }
            DefaultResolution::Fixed(v) => {
                b.cache_default(i, Some(&v));
                Some(v)
            }
            DefaultResolution::Varying(v) => v,
        }
    }

    /// The resolution of [`Vm::builtin_default_named`], and whether it can
    /// be kept.
    ///
    /// `UNKNOWN` is no constant: it is `gen_stub`'s marker of a parameter
    /// whose default the function works out itself (`array_keys()`'s
    /// `$filter_value`, `mt_rand()`'s bounds), which php-src never looks
    /// up. It is answered before anything else: looking it up as a
    /// constant on every call of such a function cost ~250 instructions
    /// a call, and a script's own `UNKNOWN` constant is not the default.
    fn resolve_builtin_default(&mut self, b: &Builtin, i: usize) -> DefaultResolution {
        let Some(text) = b.params.get(i).and_then(|p| p.default_text()) else {
            return DefaultResolution::Absent;
        };
        let text = text.trim();
        if text == "UNKNOWN" {
            return DefaultResolution::Absent;
        }
        let text = text.strip_prefix('\\').unwrap_or(text);
        if text.is_empty()
            || !text
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b':' || c == b'\\')
        {
            return DefaultResolution::Absent;
        }
        if let Some(p) = find_double_colon(text.as_bytes()) {
            // `X::class` names the class and is no constant: the function
            // applies it itself when the argument is omitted, as it does
            // an `UNKNOWN` one.
            if text.as_bytes()[p + 2..].eq_ignore_ascii_case(b"class") {
                return DefaultResolution::Absent;
            }
            let Some(cls) = self.find_class(&text.as_bytes()[..p]) else {
                return DefaultResolution::Varying(None);
            };
            // An enum case (`round()`'s `RoundingMode::HalfAwayFromZero`)
            // is an object, made the first time it is read: the function
            // applies such a default itself, as php-src's leaves an
            // omitted argument unset, so that no case object (and object
            // number) is made for a call that does not name one.
            if cls.is_enum() {
                return DefaultResolution::Absent;
            }
            let v = self
                .class_constant(&cls, &ZStr::from(&text.as_bytes()[p + 2..]))
                .ok();
            return match v {
                // An internal class's constant (no declaration).
                Some(v) if cls.decl.is_none() => DefaultResolution::Fixed(v),
                v => DefaultResolution::Varying(v),
            };
        }
        let v = self.constants.get(text.as_bytes()).cloned();
        match v {
            Some(v)
                if !self
                    .user_constants
                    .iter()
                    .any(|n| n.as_bytes().eq_ignore_ascii_case(text.as_bytes())) =>
            {
                DefaultResolution::Fixed(v)
            }
            v => DefaultResolution::Varying(v),
        }
    }

    /// Pops frames above `depth - 1` (the builtin frame pushed at `depth`).
    pub(crate) fn pop_frames_to(&mut self, depth: usize) {
        if self.observer.keep_builtin_frame {
            return;
        }
        if self.frames.len() >= depth {
            let mut args = std::mem::take(self.frames[depth - 1].args_mut());
            // Frames left above the builtin's (none, normally) go; the
            // builtin frame itself is released into the pool, as php-src
            // pops its call frame off the VM stack without touching the
            // stack above.
            if self.frames.len() > depth {
                self.frames.truncate(depth);
            }
            // `zend_vm_stack_free_args()` runs before the call's `$this` is
            // released (`ZEND_DO_FCALL`), so a temporary argument is
            // destructed before a temporary receiver. By
            // `zval_ptr_dtor_nogc()`: an argument others hold too is no
            // possible root.
            for arg in &mut args {
                crate::zend_execute::zval_ptr_dtor_nogc(std::mem::take(arg));
            }
            crate::vm::forget_released(&mut args, 0);
            let released = self
                .frames
                .pooled_mut(depth - 1)
                .is_some_and(|f| f.release_native_call());
            if released {
                self.frames.leave_released();
            } else {
                self.frames.release_builtin_top(&self.empty_code);
            }
            // The emptied argument buffer goes back to the pooled frame, which
            // keeps it: the next builtin call readied
            // in it pushes its arguments there
            // (`exec::tape::calls::send_native_run`). Moved to the buffer
            // pool instead, it left the frame without one, and every such
            // call allocated a buffer, which the next call through here
            // freed again (54,000 times a request of a framework
            // application).
            if args.capacity() <= 256 {
                if let Some(frame) = self.frames.pooled_mut(depth - 1) {
                    *frame.args_mut() = args;
                }
            }
        }
    }

    /// `zend_forbid_dynamic_call()` of the scope-introspection functions,
    /// after their parameter parsing. (`func_get_args()`, `func_get_arg()`
    /// and `func_num_args()` raise it themselves, after their error for
    /// the global scope, as in C.)
    #[cold]
    fn forbidden_dynamic_call(&mut self, b: &Builtin) -> Option<Throw> {
        matches!(
            b.name.as_bytes(),
            b"extract" | b"compact" | b"get_defined_vars"
        )
        .then(|| {
            self.make_throw(
                "Error",
                &format!("Cannot call {}() dynamically", b.name.to_string_lossy()),
            )
        })
    }

    /// Runs the builtin's [`crate::func::BeforeArgsFn`] ahead of an error
    /// or deprecation its argument parsing raises.
    #[cold]
    fn builtin_before_args(&mut self, b: &Builtin) {
        if let Some(f) = b.before_args() {
            f(self);
        }
    }

    /// An argument error raised before a builtin's handler ran: the
    /// internal-leave notification, then the frame pop.
    #[cold]
    fn builtin_arg_error(&mut self, depth: usize, e: Throw) -> VmResult<Value> {
        if let (Throw::Exception(o), Some(Func::Builtin(b))) = (
            &e,
            self.frames
                .get(depth - 1)
                .and_then(|f| f.func_ref().as_ref()),
        ) {
            if b.flags & flags::SCRUB_ARG_ERROR_TRACE != 0 {
                scrub_trace_args(o);
            }
        }
        let r = Err(e);
        self.observer_internal(depth - 1, Some(&r));
        self.pop_frames_to(depth);
        r
    }

    #[cold]
    fn arg_count_error_builtin(&mut self, fname: &str, b: &Builtin, given: usize) -> Throw {
        let variadic = b.flags & flags::VARIADIC != 0;
        let nparams = b.params.len();
        let required = b.required as usize;
        let (kind, n) = if let Some(exact) = zpp_exact_count(b.name.as_bytes(), given) {
            ("exactly", exact)
        } else if given < required {
            if let Some(min) = zpp_min_args(b.name.as_bytes()) {
                ("at least", min)
            } else if required == nparams && !variadic {
                ("exactly", required)
            } else {
                ("at least", required)
            }
        } else if required == nparams {
            ("exactly", nparams)
        } else {
            ("at most", nparams)
        };
        self.make_throw(
            "ArgumentCountError",
            &format!(
                "{fname}() expects {kind} {n} argument{}, {given} given",
                if n == 1 { "" } else { "s" }
            ),
        )
    }

    // ------------------------------------------------------------------
    // RECV
    // ------------------------------------------------------------------

    // ------------------------------------------------------------------
    // Calls from Rust
    // ------------------------------------------------------------------

    /// Runs a prepared call to completion.
    pub(crate) fn call_pending(&mut self, call: PendingCall) -> VmResult<Value> {
        self.call_pending_ex(call, true)
    }

    /// [`Vm::call_pending`]; `from_internal` is false for a call made
    /// straight from the user code running (`zend_error` calling the user
    /// error handler with `EG(current_execute_data)` a user frame), whose
    /// argument errors say "called in ... on line N".
    pub(crate) fn call_pending_ex(
        &mut self,
        call: PendingCall,
        from_internal: bool,
    ) -> VmResult<Value> {
        // `zend_call_function`: `EG(fake_scope)` is not the called code's.
        if self.fake_scope.is_some() && matches!(call.func, Func::User(_)) {
            std::hint::cold_path();
            let saved = self.fake_scope.take();
            let r = self.call_pending_ex(call, from_internal);
            self.fake_scope = saved;
            return r;
        }
        let mut call = call;
        // A `__call`/`__callStatic` trampoline to a user method on C's ops
        // (from code on C's ops, or with no frame running: a shutdown
        // function, a stream closed at the request's end):
        // `ZEND_CALL_TRAMPOLINE`, the call made the magic method's with the
        // name and the arguments as sent.
        if call.is_magic_trampoline() {
            if let Func::User(uf) = &call.func {
                if uf.zend_op_array().is_some() && !uf.is_closure() && call.closure.is_none() {
                    // `ZEND_DO_FCALL`'s `zend_deprecated_function` of the
                    // trampoline, which has the called name ("Method
                    // C::name() is deprecated"), before the call is made
                    // the magic method's.
                    if crate::zend_execute::calls_closure_invoke(self, &call) {
                        std::hint::cold_path();
                        return crate::zend_execute::in_closure_invoke_frame(
                            self,
                            call,
                            |vm, call| vm.call_pending_ex(call, true),
                        );
                    }
                    let deprecated = uf.flags & flags::DEPRECATED != 0;
                    if deprecated {
                        self.check_deprecated_call(&call)?;
                    }
                    if call.take_magic_closure() {
                        std::hint::cold_path();
                        // (`__call` itself is called next, with its own
                        // deprecation.)
                        return crate::zend_execute::in_magic_closure_frame(
                            self,
                            call,
                            |vm, mut call| {
                                zend_call_trampoline(&mut call);
                                vm.call_pending_ex(call, true)
                            },
                        );
                    }
                    zend_call_trampoline(&mut call);
                    self.trampoline_deprecation_raised = deprecated;
                }
            }
        }
        // A user function on the old ops called from a frame on C's ops:
        // the old frames run with `EG(current_execute_data)` set aside, the
        // boundary recorded for their errors and backtraces.
        let cached_oa = if let Func::User(_) = &call.func {
            let oa = self.zend_op_array_for(&call);
            if !self.current_execute_data.is_null() && oa.is_none() {
                if crate::callstats::enabled() {
                    self.note_old_call(&call);
                }
                // The boundary: where the old frames begin, those of user
                // code already running above C's (a generator a builtin
                // resumed) included.
                let at = if self.called_from_old_code() {
                    self.zend_first_old_frame()
                } else {
                    self.frames.len()
                };
                let ex = std::mem::replace(&mut self.current_execute_data, std::ptr::null_mut());
                self.zend_bridges.push((at, ex));
                let r = self.call_pending_ex_old(call, from_internal, None);
                self.zend_bridges.pop();
                self.current_execute_data = ex;
                return r;
            }
            oa
        } else {
            None
        };
        self.call_pending_ex_old(call, from_internal, cached_oa)
    }

    /// The op array on C's ops a user call runs (a plain call of a
    /// function compiled to them, made from code on C's ops or none);
    /// `None` when it runs on the old ops.
    fn zend_op_array_for(&self, call: &PendingCall) -> Option<*const crate::zend_execute::OpArray> {
        let Func::User(uf) = &call.func else {
            return None;
        };
        let mut oa: *const crate::zend_execute::OpArray = &raw const *uf.zend_op_array()?;
        // A closure's call runs its own copy (`&closure->func`): from C's
        // ops only (`ZEND_INIT_DYNAMIC_CALL`) for now; one made from Rust
        // (a fiber, a generator, a shutdown function, a builtin's
        // callback) stays on the old ops until those run on C's.
        if let Some(c) = &call.closure {
            if CLOSURES_FROM_RUST_ON_ZEND
                && crate::closure::closure_call_is_own(c, call.this.as_ref(), call.scope.as_ref())
            {
                oa = crate::closure::zend_closure_call(c)?.oa;
            } else {
                return None;
            }
        }
        // SAFETY: the function's (or the closure's) op array, alive with the call.
        let oa = unsafe { &*oa };
        // (`$closure->__invoke()` is the closure's own call, a fake
        // closure's function too: the name it carries is only for its
        // messages. A `__call` standing in for `__invoke` is not. Named
        // arguments and undefined ones are put in place by
        // `call_function_named`, as `zend_call_function` does.)
        let plain = match &call.extra {
            None => true,
            Some(e) => {
                e.pfa.is_none()
                    && (e.magic_name.is_none()
                        || (e
                            .magic_name
                            .as_ref()
                            .is_some_and(|m| m.eq_ignore_ascii_case(b"__invoke"))
                            && !call.is_magic_trampoline()))
            }
        };
        plain.then_some(std::ptr::from_ref(oa))
    }

    /// `BUZZS_CALL_STATS`: why a call from code on C's ops (or a builtin
    /// it called) runs on the old ops, with the function's name and file
    /// line: the first of [`Vm::zend_op_array_for`]'s conditions it fails.
    #[cold]
    #[inline(never)]
    fn note_old_call(&self, call: &PendingCall) {
        let Func::User(uf) = &call.func else {
            return;
        };
        let reason = match uf.zend_op_array() {
            None => "no-op-array",
            Some(_) => {
                if call.closure.as_ref().is_some_and(|c| {
                    !crate::closure::closure_call_is_own(c, call.this.as_ref(), call.scope.as_ref())
                        || crate::closure::zend_closure_call(c).is_none()
                }) {
                    "closure-not-own"
                } else if self.called_from_old_code() {
                    "from-old-code"
                } else if call.extra.is_some() || call.has_named {
                    "named-or-extra"
                } else if call.args.iter().any(Value::is_undef) {
                    "undef-arg"
                } else {
                    "other"
                }
            }
        };
        let name = self.func_display(&call.func, call.scope.as_ref());
        let line = uf.line_start;
        // (Made with no frame on C's ops current: at startup, at shutdown,
        // or from the old ops.)
        let cx = if self.current_execute_data.is_null() {
            "-nocx"
        } else {
            ""
        };
        crate::callstats::note(format!(
            "oldcall:{reason}{cx}:{name} {}:{line}",
            uf.code.filename
        ));
    }

    /// Whether the innermost user code runs on the old ops (a frame of
    /// user code above where the C-ops code began, or no C-ops code
    /// running at all while old user frames are): a call it makes stays
    /// on the old ops, so a backtrace reaches its callers.
    pub(crate) fn called_from_old_code(&self) -> bool {
        let base = if self.current_execute_data.is_null() {
            0
        } else {
            self.zend_old_base
        };
        self.frames
            .iter()
            .skip(base)
            .any(|f| !matches!(f.kind(), FrameKind::Builtin | FrameKind::ConstExpr))
    }

    /// [`Vm::call_pending_ex`]'s call itself.
    fn call_pending_ex_old(
        &mut self,
        mut call: PendingCall,
        from_internal: bool,
        cached_oa: Option<*const crate::zend_execute::OpArray>,
    ) -> VmResult<Value> {
        // `zend_call_function`: a `memory_limit` violation already pending
        // is raised before anything is called (`ZEND_HAS_OOM()`:
        // `zend_handle_delayed_oom()`).
        if php_runtime::hint::unexpected(php_memlimit::is_pending()) {
            self.raise_pending_oom()?;
        }
        if call.extra.is_some()
            && cached_oa.is_some()
            && crate::zend_execute::calls_closure_invoke(self, &call)
        {
            std::hint::cold_path();
            return crate::zend_execute::in_closure_invoke_frame(self, call, |vm, call| {
                vm.call_pending_ex_old(call, true, cached_oa)
            });
        }
        // `zend_call_function` services pending interrupts (async signals)
        // before entering user code from internal code.
        self.check_interrupt()?;
        // A function whose body is on C's ops runs there (ALIGNING_DATA.md,
        // step 3), when the call is a plain one it takes.
        if let Func::User(_) = &call.func {
            let oa = cached_oa;
            if oa.is_none() && self.current_execute_data.is_null() && crate::callstats::enabled() {
                self.note_old_call(&call);
            }
            if let Some(oa) = oa {
                // `zend_call_function`: `zend_deprecated_function`.
                self.check_deprecated_call(&call)?;
                // `zend_call_function`'s arguments: normalize `call.args` in
                // place (avoiding an extra `Vec<Value>` allocation + drop_glue).
                // SAFETY: `oa` is valid while `call.func` is alive.
                let ref_args = unsafe { (*oa).ref_args };
                if ref_args == 0 {
                    for v in call.args.iter_mut() {
                        if v.is_reference() {
                            *v = v.deref();
                        }
                    }
                } else {
                    let closure_invoke = call
                        .magic_name()
                        .is_some_and(|m| m.eq_ignore_ascii_case(b"__invoke"))
                        && call.func.is_closure();
                    for i in 0..call.args.len() {
                        if call.args[i].is_undef() {
                            continue;
                        }
                        let param = call
                            .func
                            .params()
                            .get(i)
                            .or_else(|| call.func.params().last().filter(|p| p.variadic));
                        match param.filter(|p| p.by_ref) {
                            Some(param) if !call.args[i].is_reference() => {
                                if param.promote & crate::opcode::PREFER_REF == 0 {
                                    let pname = if param.variadic {
                                        String::new()
                                    } else {
                                        format!(" (${})", param.name)
                                    };
                                    let fname = if closure_invoke {
                                        "Closure::__invoke".to_string()
                                    } else {
                                        self.func_display(&call.func, call.scope.as_ref())
                                    };
                                    self.warning(&crate::zend_execute::by_ref_message(&format!(
                                        "{fname}(): Argument #{}{pname} must be passed by reference, value given",
                                        i + 1
                                    )))?;
                                }
                                let v = std::mem::take(&mut call.args[i]);
                                call.args[i] = Value::Reference(PhpRef::new(v));
                            }
                            Some(_) => {}
                            None => {
                                if call.args[i].is_reference() {
                                    call.args[i] = call.args[i].deref();
                                }
                            }
                        }
                    }
                }
                let this = call.this.take();
                let closure = call.closure.take();
                let named = call.take_named();
                call.has_named = false;
                // A property hook imported from a trait runs in the using
                // class's scope (C copies it with that scope,
                // `zend_do_traits_property_binding`): the trait's op array
                // takes the call's scope for the run.
                let hook_scope = match (&call.func, &call.scope) {
                    (Func::User(u), Some(s)) if u.hook_prop.is_some() => {
                        Some(Rc::as_ptr(s) as usize)
                    }
                    _ => None,
                };
                // SAFETY: the op array lives as long as its code (or its
                // closure), which the call holds.
                return unsafe {
                    // (The cache's first use in a request clears the scope
                    // with it: made this request's before the scope is set.)
                    if hook_scope.is_some() {
                        crate::zend_execute::fresh_run_time_cache(&*oa);
                    }
                    let own = (*oa).own_state();
                    let was = own.scope();
                    if let Some(s) = hook_scope {
                        own.set_scope(s);
                    }
                    let r = crate::zend_execute::call_function_named(
                        self,
                        &*oa,
                        this,
                        call.called.as_ref(),
                        call.strict,
                        &mut call.args,
                        named,
                        closure,
                    );
                    if hook_scope.is_some() {
                        own.set_scope(was);
                    }
                    r
                };
            }
        }
        if !call.args.is_empty() && !call.args.spilled() && takes_args_inline(&call) {
            // Every parameter by value (`fill_call_args`): the arguments
            // are dereferenced in the inline buffer, and the frame is
            // readied from it by `push_user_call`'s plain entry.
            for slot in &mut *call.args {
                let v = match slot.as_opt_mut().map(Value::kind_mut) {
                    Some(KindMut::Reference(r)) => r.get(),
                    _ => continue,
                };
                *slot = v;
            }
            return self.call_user_inline(call, from_internal);
        }
        if !call.is_magic_trampoline() {
            // Read before the loops borrow the arguments (the `__call` name
            // shares the cold part with the named ones).
            let closure_invoke = call
                .magic_name()
                .is_some_and(|m| m.eq_ignore_ascii_case(b"__invoke"))
                && call.func.is_closure();
            for (i, arg) in call.args.iter_mut().enumerate() {
                let Some(value) = arg.as_opt_mut() else {
                    continue;
                };
                let param = call
                    .func
                    .params()
                    .get(i)
                    .or_else(|| call.func.params().last().filter(|p| p.variadic));
                if let Some(param) = param.filter(|p| p.by_ref) {
                    if !value.is_reference() && param.promote & crate::opcode::PREFER_REF == 0 {
                        let pname = if param.variadic {
                            String::new()
                        } else {
                            format!(" (${})", param.name)
                        };
                        let fname = if closure_invoke {
                            "Closure::__invoke".to_string()
                        } else {
                            self.func_display(&call.func, call.scope.as_ref())
                        };
                        self.warning(&crate::zend_execute::by_ref_message(&format!(
                            "{fname}(): Argument #{}{pname} must be passed by reference, value given", i + 1
                        )))?;
                        *value = Value::Reference(PhpRef::new(std::mem::take(value)));
                    }
                } else {
                    *value = value.deref();
                }
            }
            let named: &mut [(ZStr, Value)] = match &mut call.extra {
                Some(e) => &mut e.named,
                None => &mut [],
            };
            for (_, value) in named {
                let param = call.func.params().last().filter(|p| p.variadic);
                if let Some(param) = param.filter(|p| p.by_ref) {
                    if !value.is_reference() && param.promote & crate::opcode::PREFER_REF == 0 {
                        let fname = if closure_invoke {
                            "Closure::__invoke".to_string()
                        } else {
                            self.func_display(&call.func, call.scope.as_ref())
                        };
                        self.warning(&crate::zend_execute::by_ref_message(&format!(
                            "{fname}(): Argument #{} must be passed by reference, value given",
                            call.func.params().len()
                        )))?;
                        *value = Value::Reference(PhpRef::new(std::mem::take(value)));
                    }
                } else {
                    *value = value.deref();
                }
            }
        }
        let r = match &call.func {
            Func::User(_) => {
                self.check_deprecated_call(&call)?;
                let strict = call.strict;
                self.push_user_call(call, RetTarget::Discard, strict, from_internal)?;
                let base = self.frames.len() - 1;
                self.execute(base)
            }
            Func::Builtin(b) => {
                let b = b.clone();
                let strict = call.strict;
                let vm_fcall = call.vm_fcall;
                let r = self.call_builtin(&b, call, strict);
                // `zend_call_function`'s interrupt check after the call: the
                // violation the function left pending, raised with its
                // caller current.
                if !vm_fcall && php_runtime::hint::unexpected(php_memlimit::is_pending()) {
                    self.oom_after_call(r)
                } else {
                    r
                }
            }
        };
        match r {
            Err(Throw::Exception(old)) => self.interrupt_after_throw(old),
            r => r,
        }
    }

    /// [`Vm::call_pending_ex`] of a user function whose arguments are in
    /// the inline buffer, dereferenced: `zend_call_function` /
    /// `zend_call_known_function` pushing one frame, binding the arguments
    /// and calling `execute_ex`. No argument vector is taken from the pool
    /// or given back, the by-reference loop is skipped (no parameter is by
    /// reference), and `push_user_call` takes its plain entry (the
    /// arguments straight into the compiled variables, the `RECV` ops
    /// skipped) instead of `init_cvs`.
    fn call_user_inline(&mut self, call: PendingCall, from_internal: bool) -> VmResult<Value> {
        self.check_deprecated_call(&call)?;
        let strict = call.strict;
        self.push_user_call(call, RetTarget::Discard, strict, from_internal)?;
        let base = self.frames.len() - 1;
        match self.execute(base) {
            Err(Throw::Exception(old)) => self.interrupt_after_throw(old),
            r => r,
        }
    }

    /// Puts `args` into `call` for [`Vm::call_pending`]: in the call's
    /// inline buffer when the callee is a user function that takes every
    /// argument by value and there are at most six (no vector taken from
    /// the pool, and the frame is set up by `push_user_call`'s plain
    /// entry), otherwise in a pooled argument vector as before.
    #[inline]
    pub(crate) fn fill_call_args(&mut self, call: &mut PendingCall, args: Vec<Value>) {
        let n = args.len();
        if n == 0 {
            return;
        }
        if n <= crate::vm::INLINE_ARGS && call.args.is_empty() && takes_args_inline(call) {
            call.args.extend(args);
            return;
        }
        let mut call_args = self.call_bufs.args.pop().unwrap_or_default();
        call_args.clear();
        call_args.reserve(n);
        call_args.extend(args);
        call.args = crate::vm::CallArgs::from(call_args);
    }

    /// [`Vm::fill_call_args`] from a slice, whose values are moved out
    /// (left `null`): the magic methods and interface methods the engine
    /// calls with a fixed argument list (`__get($name)`, `__set($name,
    /// $value)`, `offsetGet($offset)`, ...) build no vector at all for a
    /// plain user method.
    #[inline]
    pub(crate) fn fill_call_args_slice(&mut self, call: &mut PendingCall, args: &mut [Value]) {
        let n = args.len();
        if n == 0 {
            return;
        }
        if n <= crate::vm::INLINE_ARGS && call.args.is_empty() && takes_args_inline(call) {
            call.args.extend(args.iter_mut().map(std::mem::take));
            return;
        }
        let mut call_args = self.call_bufs.args.pop().unwrap_or_default();
        call_args.clear();
        call_args.reserve(n);
        call_args.extend(args.iter_mut().map(std::mem::take));
        call.args = crate::vm::CallArgs::from(call_args);
    }

    /// `zend_call_known_instance_method()`: calls method `m` (known per
    /// class: a magic method from `Class::magic`, an interface method
    /// looked up once) on `o` with a fixed argument list, moved out of
    /// `args`. The same call as [`Vm::call_method`], without its argument
    /// vector.
    pub(crate) fn call_known_method(
        &mut self,
        o: &Obj,
        m: &Rc<Method>,
        args: &mut [Value],
    ) -> VmResult<Value> {
        // (`__get`, `__set` and the others the engine calls for an
        // object: the frame and nothing else, as [`Vm::call_method_n`].)
        if !self.has_observers() && !args.iter().any(Value::is_undef) {
            if let Some(oa) = self.plain_method(m) {
                // SAFETY: as in [`Vm::call_method`].
                return unsafe { crate::zend_execute::call_method_fast(self, &*oa, o, args) };
            }
        }
        if let Some(r) = self.enter_method_direct_zend(o, m, args) {
            return r;
        }
        let mut call = self.pending_for_method(m, Some(o.clone()), object::class_of(o).clone());
        self.fill_call_args_slice(&mut call, args);
        self.call_pending(call)
    }

    /// [`Vm::enter_method_direct`] for a call made from C's ops
    /// (`EG(current_execute_data)` a live frame): the method runs through
    /// `zend_call_function` on C's ops without building a `PendingCall`
    /// (`call_pending_ex`'s plain user entry, without its argument
    /// vector). The same plain-method gates as [`Vm::enter_method_direct`]
    /// — nothing static, no observer, no `EG(fake_scope)`, plain C-ops
    /// user code, every argument in range and accepted as it is — and
    /// `None` for any other call, which takes the `PendingCall` path.
    fn enter_method_direct_zend(
        &mut self,
        o: &Obj,
        m: &Rc<Method>,
        args: &mut [Value],
    ) -> Option<VmResult<Value>> {
        let Func::User(uf) = &m.func else {
            std::hint::cold_path();
            return None;
        };
        if self.current_execute_data.is_null() {
            // Not called from C's ops: [`Vm::enter_method_direct`]'s path.
            std::hint::cold_path();
            return None;
        }
        let Some(oa) = uf.zend_op_array() else {
            std::hint::cold_path();
            return None;
        };
        let n = args.len();
        let shape = uf.call_shape();
        if shape == crate::func::CallShape::NOT_PLAIN
            || m.is_static()
            || self.has_observers()
            || self.fake_scope.is_some()
            || self.called_from_old_code()
            || n < uf.required as usize
            || n > uf.params.len()
            || args.iter().any(Value::is_undef)
        {
            std::hint::cold_path();
            return None;
        }
        // By-value arguments are passed dereferenced (`call_pending`).
        for a in args.iter_mut() {
            if let Some(r) = a.as_php_ref() {
                let v = r.get();
                *a = v;
            }
        }
        if shape == crate::func::CallShape::TYPED
            && !uf.params[..n]
                .iter()
                .zip(args.iter())
                .all(|(p, v)| p.ty.as_ref().is_none_or(|ty| param_accepts(ty, v)))
        {
            std::hint::cold_path();
            return None;
        }
        // `zend_call_function` services pending interrupts before entering
        // user code from internal code.
        if let Err(t) = self.check_interrupt() {
            return Some(Err(t));
        }
        // SAFETY: the op array lives as long as its code, which `m` holds.
        Some(unsafe {
            crate::zend_execute::call_function(self, oa, Some(o.clone()), None, false, args, None)
        })
    }

    /// `zend_call_function` checks `EG(vm_interrupt)` once the callee has
    /// returned, in the caller's frame, also when the callee threw `old`
    /// (e.g. a tick function raising a signal and throwing): the interrupt
    /// handlers run with the exception set aside (pcntl's dispatcher, master)
    /// and one they throw gets `old` as its previous exception.
    #[cold]
    #[inline(never)]
    fn interrupt_after_throw(&mut self, old: Obj) -> VmResult<Value> {
        match self.check_interrupt() {
            Ok(()) => Err(Throw::Exception(old)),
            Err(Throw::Exception(new)) => {
                crate::exceptions::chain_previous(&new, &old);
                Err(Throw::Exception(new))
            }
            Err(e) => Err(e),
        }
    }

    /// Pushes the frame of the internal function `name` called with `args`,
    /// for a method that runs it directly (`spl_array_method`):
    /// backtraces show it until [`Vm::leave_internal_function`].
    pub fn enter_internal_function(&mut self, name: &str, args: Vec<Value>) {
        let b = match self.functions.get(name.as_bytes()) {
            Some(Func::Builtin(b)) => Some(b.clone()),
            _ => None,
        };
        let frame = match &b {
            Some(b) => self.frames.push_builtin_for(&self.empty_code, b, true),
            None => self.frames.push_builtin(&self.empty_code),
        };
        *frame.args_mut() = args;
    }

    /// Pops the frame [`Vm::enter_internal_function`] pushed.
    pub fn leave_internal_function(&mut self) {
        self.frames.release_top(&self.empty_code);
    }

    /// Calls a callable value with arguments: `zend_call_function()` for a
    /// callable an internal function received through `Z_PARAM_FUNC`
    /// (validated with [`Vm::resolve_callable`] or [`Vm::is_callable`],
    /// which is where the `"self"`/`"parent"`/`"static"` and
    /// `["C", "P::m"]` deprecations belong, so none is raised here).
    ///
    /// The callable is resolved by the `zend_is_callable_ex` port in the
    /// calling user frame's scope, like the `zend_fcall_info_cache` php-src
    /// fills at parameter parsing: `"parent::m"` names the frame's parent
    /// class, `"C::m"` and `[$obj, "P::m"]` bind that frame's `$this`, and
    /// method visibility is judged from that frame. A value the port
    /// rejects keeps the dynamic-call resolution for its error ("Call to
    /// undefined function `f()`").
    ///
    /// [`Vm::resolve_callable`]: crate::Vm::resolve_callable
    /// [`Vm::is_callable`]: crate::Vm::is_callable
    pub fn call_value(&mut self, callable: &Value, args: Vec<Value>) -> VmResult<Value> {
        if let Owned::Object(o) = callable.deref().into_owned() {
            if let Some(mut call) = self.closure_user_call(&o) {
                self.fill_call_args(&mut call, args);
                return self.call_pending(call);
            }
        }
        let mut call = match self.zend_is_callable(callable, true)? {
            Ok(call) => call,
            Err(_) => self.resolve_callable_for_call(callable)?,
        };
        self.fill_call_args(&mut call, args);
        self.call_pending(call)
    }

    /// Resolves `callable` once for repeated calls from an internal
    /// function, like the `zend_fcall_info_cache` that `Z_PARAM_FUNC` fills:
    /// the call template [`Vm::call_prepared`] reuses. `Ok(None)` when the
    /// value does not resolve that way; [`Vm::call_value`] then reports the
    /// error on each call, as before.
    ///
    /// The resolution is [`Vm::call_value`]'s: a closure's bound function,
    /// `$this` and scope (fixed for the closure's lifetime), or the
    /// `zend_is_callable_ex` port in the calling frame's scope.
    pub fn prepare_call_value(&mut self, callable: &Value) -> VmResult<Option<PendingCall>> {
        // A Closure's call, as `zend_is_callable` makes it first (a
        // closure of a builtin too: `array_map(intval(...), $a)`).
        if let Owned::Object(o) = callable.deref().into_owned() {
            if let Some(call) = self.closure_call(&o) {
                return Ok(Some(call));
            }
        }
        Ok(self.zend_is_callable(callable, true)?.ok())
    }

    /// [`Vm::prepare_call_value`] of a closure or plain standalone user
    /// function, without the pending call: what [`Vm::call_plain`] calls.
    #[must_use]
    pub fn prepare_plain_closure(&self, callable: &Value) -> Option<PlainClosure> {
        match callable.kind() {
            Kind::Object(o) => self.closure_plain_call(o),
            Kind::Str(s) => {
                let raw = s.as_bytes();
                let name = raw.strip_prefix(b"\\").unwrap_or(raw);
                let f = if s.is_known_ascii_lowercase() {
                    self.functions.get(name)
                } else {
                    crate::classlink::with_lc(name, |lc| self.functions.get(lc))
                }?;
                let Func::User(uf) = f else {
                    return None;
                };
                if uf.call_shape() <= crate::func::CallShape::NOT_PLAIN
                    || uf.flags & flags::DEPRECATED != 0
                    || uf.hook_prop.is_some()
                {
                    return None;
                }
                let oa = uf.zend_op_array()?;
                if oa.ref_args != 0 {
                    return None;
                }
                Some(PlainClosure {
                    uf: crate::func::Fun::clone(uf),
                    this: None,
                    scope: None,
                    called: None,
                    closure: None,
                    fast_oa: std::ptr::from_ref(oa),
                    fast_this_word: 0,
                    fast_has_this: false,
                })
            }
            _ => None,
        }
    }

    /// The [`PlainClosure`] that calls what the resolved `call` does, when
    /// that is a plain function or method (`$o->m()`, `C::m()`) on C's ops,
    /// by-reference parameters allowed; `None` for anything else.
    #[must_use]
    pub fn plain_call_of(&self, call: &PendingCall) -> Option<PlainClosure> {
        let Func::User(uf) = &call.func else {
            return None;
        };
        if call.extra.is_some()
            || call.closure.is_some()
            || call.has_named
            || call.is_ctor
            || call.strict
            || uf.flags & flags::DEPRECATED != 0
            || uf.hook_prop.is_some()
            || (uf.call_shape() <= crate::func::CallShape::NOT_PLAIN && !uf.plain_but_by_ref())
        {
            return None;
        }
        let oa = uf.zend_op_array()?;
        let fast_this_word = match (&call.this, &call.called) {
            (Some(o), _) => crate::zend_execute::obj_word(o),
            (None, Some(c)) if oa.scope_lc.is_some() => crate::zend_execute::called_scope_word(c),
            (None, None) if oa.scope_lc.is_none() => 0,
            _ => return None,
        };
        Some(PlainClosure {
            uf: crate::func::Fun::clone(uf),
            this: call.this.clone(),
            scope: call.scope.clone(),
            called: call.called.clone(),
            closure: None,
            fast_oa: std::ptr::from_ref(oa),
            fast_this_word,
            fast_has_this: call.this.is_some(),
        })
    }

    /// [`Vm::call_prepared`] of a [`PlainClosure`].
    pub fn call_plain(&mut self, call: &PlainClosure, args: &mut [Value]) -> VmResult<Value> {
        // Direct Zend-VM execution for pre-resolved plain closures/functions
        // (`zend_call_known_function`): avoids per-element `closure_call_is_own`,
        // triple `zend_closure_call`, `Obj::clone`/`drop` + GC root buffering,
        // `PendingCall`, and `Vec` allocations in `array_*`/`u*sort`.
        if CLOSURES_FROM_RUST_ON_ZEND
            && self.fake_scope.is_none()
            && !call.fast_oa.is_null()
            // SAFETY: `call.fast_oa` lives while `call` is borrowed.
            && refs_for_ref_params(unsafe { (*call.fast_oa).ref_args }, args)
        {
            // SAFETY: `call.fast_oa` lives for the call while `call` is borrowed.
            let r = unsafe {
                crate::zend_execute::call_plain_fast(
                    self,
                    &*call.fast_oa,
                    call.fast_this_word,
                    call.fast_has_this,
                    args,
                )
            };
            // SAFETY: `call` holds the object of `fast_this_word`.
            unsafe {
                crate::zend_execute::released_callee(
                    call.closure.as_ref(),
                    call.fast_this_word,
                    call.fast_has_this,
                );
            }
            return r;
        }
        let template = PendingCall {
            this: call.this.clone(),
            scope: call.scope.clone(),
            called: call.called.clone(),
            closure: call.closure.clone(),
            ..PendingCall::new(Func::User(crate::func::Fun::clone(&call.uf)))
        };
        self.call_prepared(&template, args)
    }

    /// The resolution `coerce_builtin_arg` made for the callable argument
    /// `callable` of the running builtin (`Z_PARAM_FUNC`'s
    /// `zend_fcall_info_cache`), taken once: the call template
    /// [`Vm::call_prepared`] reuses, without resolving the callable a second
    /// time. `None` when the argument check left none for this very value
    /// (a `"C::m"` or array callable, which resolve in the calling scope
    /// with their deprecations, or a value of another call).
    pub fn take_checked_callable(&mut self, callable: &Value) -> Option<PendingCall> {
        let (v, call) = self.checked_callable.take()?;
        same_callable(&v, callable).then_some(call)
    }

    /// Whether `v` is a `Closure` object.
    #[must_use]
    #[allow(clippy::unused_self)] // a question about a value, asked as the others here
    pub fn is_closure(&self, v: &Value) -> bool {
        matches!(v.kind(), Kind::Object(o) if object::class_of(o).lc_name.as_bytes() == b"closure")
    }

    /// Whether `v` can be called, for a function that checks its callback
    /// itself (`usort()`): the resolution is kept for
    /// [`Vm::take_checked_callable`] when finding it again would give the
    /// same without a deprecation, a class and a plain method name
    /// (`['C', 'm']`) included. What the function does not take goes when
    /// its call is over.
    pub fn is_callable_kept(&mut self, v: &Value) -> bool {
        let Ok(Ok(call)) = self.zend_is_callable(v, true) else {
            return false;
        };
        if plain_callable(v) || class_method_pair(v) {
            self.checked_callable = Some((v.clone(), call));
        }
        true
    }

    /// Calls a template from [`Vm::prepare_call_value`] (or
    /// [`Vm::resolve_callable`]) with `args`, which are moved out of the
    /// slice (left `null`) into the callee frame: `zend_call_function` with
    /// a prepared `zend_fcall_info_cache`.
    ///
    /// A user function whose parameters are all by value and that takes at
    /// most six arguments gets them in the pending call's inline buffer, so
    /// no argument vector is allocated and the frame is set up like a
    /// `DO_UCALL` from user code; every other callee takes the generic
    /// [`Vm::call_resolved`] path. Both are observably identical: by-value
    /// arguments are dereferenced either way (`call_pending`).
    ///
    /// [`Vm::resolve_callable`]: crate::Vm::resolve_callable
    pub fn call_prepared(&mut self, template: &PendingCall, args: &mut [Value]) -> VmResult<Value> {
        // A builtin callback: the prepared builtin call first, then, for what
        // it declines, the direct builtin call paths (measured per call of 8
        // elements, JIT off: `array_map('intval')` 13,263 against 14,567,
        // `array_filter(..., 'is_string')` 8,634 against 10,290, `trim`
        // 16,921 against 15,570).
        if let Func::Builtin(b) = &template.func {
            if let Some(r) = self.call_prepared_builtin(template, b, args) {
                return r;
            }
            if let Some(r) = self.call_prepared_builtin_direct(b, template, args) {
                return r;
            }
        }
        self.call_prepared_general(template, args)
    }

    /// [`Vm::call_prepared`] past the prepared paths of a builtin.
    fn call_prepared_general(
        &mut self,
        template: &PendingCall,
        args: &mut [Value],
    ) -> VmResult<Value> {
        // Direct Zend-VM execution for plain user functions / closures
        // without constructing a second `PendingCall` or `Vec<Value>`.
        let plain_template = template.args.is_empty()
            && template.named().is_empty()
            && !template.has_named
            && template.pfa().is_none()
            && template.magic_name().is_none();
        if plain_template && self.fake_scope.is_none() {
            if let Func::User(uf) = &template.func {
                if uf.flags & flags::DEPRECATED == 0 && uf.hook_prop.is_none() {
                    if let Some(oa) = self.zend_op_array_for(template) {
                        // SAFETY: `oa` stays alive with `template.func` / `template.closure`.
                        let oa_ref = unsafe { &*oa };
                        if oa_ref.ref_args == 0 {
                            self.check_interrupt()?;
                            for v in args.iter_mut() {
                                if v.is_reference() {
                                    *v = v.deref();
                                }
                            }
                            // SAFETY: `oa_ref` lives for the call.
                            return unsafe {
                                crate::zend_execute::call_function_named(
                                    self,
                                    oa_ref,
                                    template.this.clone(),
                                    template.called.as_ref(),
                                    template.strict,
                                    args,
                                    Vec::new(),
                                    template.closure.clone(),
                                )
                            };
                        }
                    }
                }
            }
        }
        // A user callee: `call_pending`, which runs it on C's ops.
        let n = args.len();
        let mut call = if plain_template {
            // The template's handles only: a derived `clone` would copy
            // six empty inline slots and two empty vectors per call.
            PendingCall {
                this: template.this.clone(),
                scope: template.scope.clone(),
                called: template.called.clone(),
                closure: template.closure.clone(),
                direct: template.direct,
                is_ctor: template.is_ctor,
                strict: template.strict,
                dynamic: template.dynamic,
                ..PendingCall::new(template.func.clone())
            }
        } else {
            template.clone()
        };
        if n <= crate::vm::INLINE_ARGS {
            call.args.clear();
            call.args.extend(args.iter_mut().map(std::mem::take));
        } else {
            let mut call_args = self.call_bufs.args.pop().unwrap_or_default();
            call_args.clear();
            call_args.reserve(n);
            call_args.extend(args.iter_mut().map(std::mem::take));
            call.args = crate::vm::CallArgs::from(call_args);
        }
        self.call_pending(call)
    }

    /// [`Vm::call_prepared`] of a builtin callback named by a string
    /// (`array_map('trim', $a)`, `array_filter($keys, 'is_string')`), made
    /// as `zend_call_function` makes an internal call: the arguments in a
    /// pending call built here (the template is a bare handle: copying it
    /// whole moved six empty argument slots and two vectors per call), then
    /// the paths a direct call takes, [`Vm::fast_builtin_call`] and
    /// [`Vm::call_builtin_pooled`] (no frameless form applies to a call made
    /// from native code). The general way there (`call_pending`,
    /// `call_builtin_framed`, `call_builtin_impl`) cost ~2,000 instructions
    /// a call. `None`, having changed nothing, for a template with `$this`,
    /// scopes, a closure or a `__call` name, a deprecated or
    /// `#[\NoDiscard]` function, a reference argument or more than six,
    /// and while observers are enabled.
    fn call_prepared_builtin_direct(
        &mut self,
        b: &Rc<Builtin>,
        template: &PendingCall,
        args: &mut [Value],
    ) -> Option<VmResult<Value>> {
        let n = args.len();
        if n > crate::vm::INLINE_ARGS
            || self.observer.enabled
            || b.flags & (flags::DEPRECATED | flags::NODISCARD) != 0
            || !template.args.is_empty()
            || !template.named().is_empty()
            || template.has_named
            || template.pfa().is_some()
            || template.magic_name().is_some()
            || template.this.is_some()
            || template.scope.is_some()
            || template.called.is_some()
            || template.closure.is_some()
            || template.is_ctor
            || template.dynamic
            || args.iter().any(Value::is_reference)
        {
            std::hint::cold_path();
            return None;
        }
        // `zend_call_function` raises a `memory_limit` violation already
        // pending and services pending interrupts first, as
        // `call_pending_ex` does.
        if php_runtime::hint::unexpected(php_memlimit::is_pending()) {
            if let Err(e) = self.raise_pending_oom() {
                return Some(Err(e));
            }
        }
        if let Err(e) = self.check_interrupt() {
            return Some(Err(e));
        }
        let mut call = PendingCall {
            strict: template.strict,
            ..PendingCall::new(template.func.clone())
        };
        call.args.extend(args.iter_mut().map(std::mem::take));
        if let Some(r) = self.fast_builtin_call(b, &mut call) {
            return Some(r);
        }
        if let Some(r) = self.call_builtin_pooled(b, &mut call, None, false) {
            release_spent_call(call);
            // `zend_call_function`'s interrupt check after the call.
            if php_runtime::hint::unexpected(php_memlimit::is_pending()) {
                return Some(self.oom_after_call(r));
            }
            return Some(r);
        }
        // Declined: the arguments go back where the caller keeps them, and
        // the general path makes the call.
        for (a, slot) in args.iter_mut().zip(call.args.iter_mut()) {
            if let Some(v) = slot.take() {
                *a = v;
            }
        }
        None
    }

    /// Calls a callable with named arguments too.
    pub(crate) fn call_value_named(
        &mut self,
        callable: &Value,
        args: Vec<Value>,
        named: Vec<(ZStr, Value)>,
    ) -> VmResult<Value> {
        if let Owned::Object(o) = callable.deref().into_owned() {
            if let Some(call) = self.closure_user_call(&o) {
                return self.call_resolved_named(call, args, named);
            }
        }
        let call = match self.zend_is_callable(callable, false)? {
            Ok(call) => call,
            Err(reason) => return Err(self.make_throw("TypeError", &reason)),
        };
        self.call_resolved_named(call, args, named)
    }

    /// [`Vm::call_value_named`] for an already resolved callable.
    pub(crate) fn call_resolved_named(
        &mut self,
        mut call: PendingCall,
        args: Vec<Value>,
        named: Vec<(ZStr, Value)>,
    ) -> VmResult<Value> {
        if named.is_empty() {
            // `Vm::call_resolved`: positional arguments only.
            self.fill_call_args(&mut call, args);
            return self.call_pending(call);
        }
        let mut call_args = self.call_bufs.args.pop().unwrap_or_default();
        call_args.clear();
        call_args.reserve(args.len());
        call_args.extend(args);
        call.args = crate::vm::CallArgs::from(call_args);
        self.bind_named_args(&mut call, named)?;
        self.call_pending(call)
    }

    /// Adds named arguments to `call`, whose positional ones are set
    /// (`zend_handle_named_arg`, as `zend_call_function` uses it).
    pub(crate) fn bind_named_args(
        &mut self,
        call: &mut PendingCall,
        named: Vec<(ZStr, Value)>,
    ) -> VmResult<()> {
        for (k, v) in named {
            let (params, collects) = call.named_params();
            let pos = params.iter().position(|p| p.name == k && !p.variadic);
            if let Some(p) = pos {
                if call.args.len() <= p {
                    call.args.resize(p + 1, Value::UNDEF);
                } else if call.args[p].is_def() {
                    std::hint::cold_path();
                    return Err(self.make_throw(
                        "Error",
                        &format!(
                            "Named parameter ${} overwrites previous argument",
                            k.to_string_lossy()
                        ),
                    ));
                }
                call.args[p] = v;
            } else if collects {
                call.named_mut().push((k, v));
            } else {
                std::hint::cold_path();
                let msg = unknown_named_param_message(&k, params, |i| {
                    call.args.get(i).is_some_and(Value::is_def)
                });
                return Err(self.make_throw("Error", &msg));
            }
            call.has_named = true;
        }
        Ok(())
    }

    /// `zend_unexpected_extra_named_error`.
    #[cold]
    fn names_refused(&mut self, function: &str) -> Throw {
        self.make_throw(
            "ArgumentCountError",
            &format!("Internal function {function}() does not accept named variadic arguments"),
        )
    }

    /// The op array of method `m` when a call of it from native code needs
    /// nothing but its frame (`zend_call_known_function`): a user's
    /// instance method that takes nothing by reference and is not
    /// deprecated, called while code on C's ops runs.
    #[inline]
    pub(crate) fn plain_method(&self, m: &Method) -> Option<*const crate::zend_execute::OpArray> {
        let Func::User(uf) = &m.func else {
            return None;
        };
        if self.current_execute_data.is_null()
            || self.fake_scope.is_some()
            || (m.flags | uf.flags) & (flags::STATIC | flags::DEPRECATED | flags::ABSTRACT) != 0
            || uf.call_shape() <= crate::func::CallShape::NOT_PLAIN
            || uf.hook_prop.is_some()
        {
            return None;
        }
        let oa = uf.zend_op_array()?;
        if oa.ref_args != 0 {
            return None;
        }
        let scope = m.scope.as_ptr() as usize;
        match oa.state().scope() {
            0 => oa.own_state().set_scope(scope),
            s if s == scope => {}
            _ => return None,
        }
        Some(std::ptr::from_ref(oa))
    }

    /// Calls a method on an object.
    pub(crate) fn call_method(
        &mut self,
        o: &Obj,
        m: &Rc<Method>,
        mut args: Vec<Value>,
    ) -> VmResult<Value> {
        if let Some(oa) = self.plain_method(m) {
            // SAFETY: a method's op array, which its class holds.
            return unsafe { crate::zend_execute::call_method_fast(self, &*oa, o, &mut args) };
        }
        if let Func::Builtin(b) = &m.func {
            let b = Rc::clone(b);
            match self.call_builtin_method_native(o, m, &b, args) {
                // `zend_call_function`'s interrupt check after the call.
                Ok(r) if php_runtime::hint::unexpected(php_memlimit::is_pending()) => {
                    return self.oom_after_call(r);
                }
                Ok(r) => return r,
                Err(back) => args = back,
            }
        }
        let mut call = self.pending_for_method(m, Some(o.clone()), object::class_of(o).clone());
        self.give_args(&mut call, args);
        self.call_pending(call)
    }

    /// [`Vm::call_method`] with a fixed number of arguments (`__get()`,
    /// `__set()`, `offsetGet()`, `offsetSet()`, ...): they go straight into
    /// the call's inline buffer, without the vector a `vec![...]` of them
    /// allocated and freed on every call; a callee that takes them by
    /// reference or as variadics gets them in the argument buffer.
    pub(crate) fn call_method_n<const N: usize>(
        &mut self,
        o: &Obj,
        m: &Rc<Method>,
        mut args: [Value; N],
    ) -> VmResult<Value> {
        if let Some(oa) = self.plain_method(m) {
            // SAFETY: as in [`Vm::call_method`].
            return unsafe { crate::zend_execute::call_method_fast(self, &*oa, o, &mut args) };
        }
        let mut call = self.pending_for_method(m, Some(o.clone()), object::class_of(o).clone());
        if inline_args_fit(&call, N) {
            fill_inline_args(&mut call, args);
        } else {
            self.give_args(&mut call, Vec::from(args));
        }
        self.call_pending(call)
    }

    /// Puts the arguments of a call made from native code (`offsetGet()`,
    /// `__get()`, `__toString()`, ...) into `call`: inline, dereferenced
    /// (as `call_pending_ex` dereferences them), for a user function with
    /// neither a by-reference nor a variadic parameter, so that
    /// `push_user_call` takes its plain branch (which only takes inline
    /// arguments); in the argument buffer otherwise.
    fn give_args(&mut self, call: &mut PendingCall, args: Vec<Value>) {
        if inline_args_fit(call, args.len()) {
            fill_inline_args(call, args);
            return;
        }
        self.fill_call_args(call, args);
    }

    /// Calls a method by name (with `__call` fallback), dereferencing the
    /// result.
    pub(crate) fn call_method_name(
        &mut self,
        o: &Obj,
        name: &str,
        args: Vec<Value>,
    ) -> VmResult<Value> {
        Ok(self.call_method_name_raw(o, name, args)?.deref())
    }

    /// Calls a method by name, keeping a returned reference.
    pub(crate) fn call_method_name_raw(
        &mut self,
        o: &Obj,
        name: &str,
        args: Vec<Value>,
    ) -> VmResult<Value> {
        let m = class_method_lc(object::class_of(o), name);
        let mut call = match m {
            // `offsetGet()`, the Iterator methods, ...: the method found
            // takes `call_method`'s entry (its frame readied in place).
            Some(m) => return self.call_method(o, &m, args),
            None => self.method_call(o, &ZStr::from(name))?,
        };
        self.fill_call_args(&mut call, args);
        self.call_pending(call)
    }

    /// [`Vm::call_method_name`] with a fixed number of arguments: a method
    /// the class has goes through [`Vm::call_method_n`] (no argument
    /// vector, the direct path for a plain user method); `__call` takes the
    /// generic call.
    pub(crate) fn call_method_name_n<const N: usize>(
        &mut self,
        o: &Obj,
        name: &str,
        args: [Value; N],
    ) -> VmResult<Value> {
        Ok(self.call_method_name_raw_n(o, name, args)?.deref())
    }

    /// Whether `o` may be used as an array through `ArrayAccess`: answered
    /// from the class's own record where it has one
    /// ([`Class::user_array_access`]), by name otherwise.
    #[inline]
    pub(crate) fn is_array_access(&self, o: &Obj) -> bool {
        object::class_of(o).user_array_access().is_some() || self.instance_of(o, b"arrayaccess")
    }

    /// Calls `offsetGet`, `offsetSet` or `offsetExists` (`name`) of `o`:
    /// the method the class recorded when it was first asked
    /// ([`Class::user_array_access`], as `zend_class_arrayaccess_funcs`),
    /// where every dimension looked the name up in the method table;
    /// by name for the classes without that record.
    #[inline]
    pub(crate) fn offset_call_raw_n<const N: usize>(
        &mut self,
        o: &Obj,
        name: &str,
        args: [Value; N],
    ) -> VmResult<Value> {
        if let Some(f) = object::class_of(o).user_array_access() {
            let m = match name {
                "offsetGet" => f.get.as_ref(),
                "offsetSet" => f.set.as_ref(),
                "offsetExists" => f.exists.as_ref(),
                _ => None,
            };
            if let Some(m) = m {
                return self.call_method_n(o, m, args);
            }
        }
        self.call_method_name_raw_n(o, name, args)
    }

    /// [`Vm::offset_call_raw_n`], dereferencing the result.
    #[inline]
    pub(crate) fn offset_call_n<const N: usize>(
        &mut self,
        o: &Obj,
        name: &str,
        args: [Value; N],
    ) -> VmResult<Value> {
        Ok(self.offset_call_raw_n(o, name, args)?.deref())
    }

    /// [`Vm::call_method_name_raw`] with a fixed number of arguments (see
    /// [`Vm::call_method_name_n`]).
    pub(crate) fn call_method_name_raw_n<const N: usize>(
        &mut self,
        o: &Obj,
        name: &str,
        args: [Value; N],
    ) -> VmResult<Value> {
        match method_by_name(object::class_of(o), name) {
            Some(m) => self.call_method_n(o, &m, args),
            None => self.call_method_name_raw(o, name, Vec::from(args)),
        }
    }

    /// Calls a method by name with possibly undefined arguments (`None` is
    /// `ZVAL_UNDEF`, e.g. the offset `spl_array_read_dimension_ex` hands
    /// `offsetGet()` for `$o[]`): a user method reports "Argument #n (...)
    /// not passed".
    pub fn call_method_with_undef(
        &mut self,
        o: &Obj,
        name: &str,
        args: Vec<Value>,
    ) -> VmResult<Value> {
        let cls = object::class_of(o).clone();
        let m = class_method_lc(&cls, name);
        let mut call = match m {
            Some(m) => self.pending_for_method(&m, Some(o.clone()), cls),
            None => self.method_call(o, &ZStr::from(name))?,
        };
        call.args = crate::vm::CallArgs::from(args);
        self.call_pending(call)
    }

    /// Calls a function by name.
    pub fn call_function(&mut self, name: &str, args: Vec<Value>) -> VmResult<Value> {
        let f = if name.as_bytes().iter().any(u8::is_ascii_uppercase) {
            let lc = name.to_ascii_lowercase();
            self.functions.get(lc.as_bytes()).cloned()
        } else {
            self.functions.get(name.as_bytes()).cloned()
        };
        let Some(f) = f else {
            std::hint::cold_path();
            return Err(self.make_throw("Error", &format!("Call to undefined function {name}()")));
        };
        let quiet = matches!(&f, Func::Builtin(_)) && self.observer.enabled;
        let mut call = PendingCall::new(f);
        self.fill_call_args(&mut call, args);
        if !self.observer.enabled {
            return self.call_pending(call);
        }
        let saved = self.observer.quiet_builtin;
        self.observer.quiet_builtin = quiet;
        let result = self.call_pending(call);
        self.observer.quiet_builtin = saved;
        result
    }
}

/// Whether a call's arguments may go in its inline buffer
/// ([`Vm::fill_call_args`]): a user function (not a `__call` trampoline,
/// whose arguments are packed from `args`) without named arguments or
/// placeholders that takes no parameter by reference, so the arguments
/// only need dereferencing (`call_pending`'s loop does nothing else for
/// such a callee).
#[inline]
fn takes_args_inline(call: &PendingCall) -> bool {
    !call.has_extra()
        && !call.has_named
        && match &call.func {
            Func::User(uf) => !uf.params.iter().any(|p| p.by_ref),
            Func::Builtin(_) => false,
        }
}

/// The method `name` of `cls`, looked up by its lower-case name: a name of
/// up to 64 bytes is lowered on the stack (`offsetGet`, `getIterator`:
/// the engine's own calls), a longer one in a heap buffer.
pub(crate) fn class_method_lc(cls: &Class, name: &str) -> Option<Rc<Method>> {
    let b = name.as_bytes();
    if !b.iter().any(u8::is_ascii_uppercase) {
        return cls.methods.get(b).cloned();
    }
    let mut buf = [0u8; 64];
    if let Some(dst) = buf.get_mut(..b.len()) {
        for (d, s) in dst.iter_mut().zip(b) {
            *d = s.to_ascii_lowercase();
        }
        return cls.methods.get(&*dst).cloned();
    }
    cls.methods
        .get(name.to_ascii_lowercase().as_bytes())
        .cloned()
}

/// The method name a `__call`/`__callStatic` trampoline carries:
/// `zend_get_call_trampoline_func` cuts it at the first NUL byte (kept
/// for compatibility, bug #46238).
pub(crate) fn trampoline_name(name: &ZStr) -> ZStr {
    match name.as_bytes().iter().position(|&b| b == 0) {
        Some(n) => ZStr::from(&name.as_bytes()[..n]),
        None => name.clone(),
    }
}

/// A callable whose resolution raises no deprecation, with or without
/// them suppressed: a function name, a closure or invokable object, or an
/// object with a plain method name (`self::`/`parent::`/`static::` forms
/// and `Class::method` strings are left out).
fn plain_callable(v: &Value) -> bool {
    match v.kind() {
        Kind::Str(s) => !s.as_bytes().contains(&b':'),
        Kind::Object(_) => true,
        Kind::Array(a) => {
            a.len() == 2
                && matches!(
                    a.get(&php_runtime::ArrayKey::Int(0)).map(Value::kind),
                    Some(Kind::Object(_))
                )
                && matches!(a.get(&php_runtime::ArrayKey::Int(1)).map(Value::kind),
                    Some(Kind::Str(m)) if !m.as_bytes().contains(&b':'))
        }
        _ => false,
    }
}

/// Whether `a` and `b` are the same callable value (the same handle).
pub(crate) fn same_callable(a: &Value, b: &Value) -> bool {
    match (a.kind(), b.kind()) {
        (Kind::Str(x), Kind::Str(y)) => ZStr::ptr_eq(x, y),
        (Kind::Object(x), Kind::Object(y)) => php_runtime::Obj::ptr_eq(x, y),
        (Kind::Array(x), Kind::Array(y)) => php_runtime::ZArray::ptr_eq(x, y),
        _ => false,
    }
}

/// `['Class', 'method']` with the class by its name (not `self`, `parent`
/// or `static`) and a method name without `::`.
fn class_method_pair(v: &Value) -> bool {
    let Kind::Array(a) = v.kind() else {
        return false;
    };
    let at = |i| match a.get(&php_runtime::ArrayKey::Int(i)).map(Value::kind) {
        Some(Kind::Str(s)) => Some(s.as_bytes()),
        _ => None,
    };
    a.len() == 2
        && at(0).is_some_and(|c| {
            ![&b"self"[..], b"parent", b"static"]
                .iter()
                .any(|s| c.eq_ignore_ascii_case(s))
        })
        && at(1).is_some_and(|m| !m.contains(&b':'))
}

/// `v.clone()` with the scalar cases inline: the derived `Clone` of
/// [`Value`] is an out-of-line call even for an integer.
#[inline(always)]
#[allow(clippy::inline_always)] // an argument or result per call
pub(crate) fn clone_value(v: &Value) -> Value {
    if v.is_undef() {
        Value::Null
    } else {
        v.clone()
    }
}

/// Releases a pending call [`Vm::call_builtin_pooled`] has made: it owns
/// nothing then but its function handle and possibly its two argument
/// buffer and an emptied cold part (its inline arguments were moved out,
/// and it has no `$this`, scope, closure, `__call` name or partial
/// application, as that function checked), so the rest is forgotten
/// rather than passed through the call's drop glue.
#[inline]
fn release_spent_call(call: PendingCall) {
    let PendingCall {
        func,
        this,
        scope,
        called,
        args,
        extra,
        closure,
        ..
    } = call;
    drop(func);
    debug_assert!(this.is_none() && scope.is_none() && called.is_none());
    debug_assert!(closure.is_none());
    debug_assert!(extra
        .as_ref()
        .is_none_or(|e| e.magic_name.is_none() && e.pfa.is_none()));
    std::mem::forget((this, scope, called, closure));
    drop(args);
    if extra.is_some() {
        std::hint::cold_path();
        drop(extra);
    }
}

/// Stores `v` into an `Option` field of a frame being set up, releasing
/// what it held: the drop glue of the payload runs only when there was
/// one (a recycled frame's fields are empty), where `*slot = v` calls the
/// out-of-line `drop_in_place` of the whole `Option` either way.
#[inline(always)]
#[allow(clippy::inline_always)] // five fields per call
fn set_opt<T>(slot: &mut Option<T>, v: Option<T>) {
    if let Some(old) = std::mem::replace(slot, v) {
        drop(old);
    }
}

/// The builtin frame of a plain call ([`Vm::call_builtin_pooled`],
/// [`Vm::call_prepared_builtin`]), readied for its builtin already
/// (`Frame::ready_builtin`: the function, its name, the frame visible): no
/// named arguments, `$this`, closure, scopes or `__call` name. A released
/// frame holds none of the last four, which `call_info::HELD` says in one
/// test (`Frame::clear_held`); setting them to `None` through their
/// accessors would set that bit and send the release to its full test.
#[inline(always)]
#[allow(clippy::inline_always)] // once per builtin call
fn ready_plain_builtin_frame(frame: &mut Frame) {
    if !frame.named().is_empty() {
        frame.cold_mut().named.clear();
    }
    frame.clear_held();
}

/// Entries of a [`MethodCache`] (a power of two, counted by a `u16`).
const METHOD_CACHE_SIZE: usize = 512;

/// Longest method name a [`MethodCache`] entry holds.
const METHOD_CACHE_NAME: usize = 31;

/// The run-time cache of `ZEND_INIT_METHOD_CALL` (`CACHED_POLYMORPHIC_PTR`
/// in `zend_vm_def.h`: the method `zend_std_get_method` found for the
/// object's class), shared by all call sites as a small direct-mapped
/// table keyed by (class of the object, calling scope, method name).
///
/// Classes are held weakly, for their identity only (a `Weak` keeps the
/// address from being reused), and the name as an inline copy, so that
/// the cache owns no PHP-visible string. The table is allocated with the
/// VM and never grows while code runs (`memory_get_usage()` deltas).
#[derive(Debug)]
pub(crate) struct MethodCache {
    entries: Vec<Option<MethodCacheEntry>>,
    /// The entries filled since the table was last emptied, each once:
    /// what [`MethodCache::clear`] empties, where a new table for every
    /// request wrote and dropped all of its 28 KB. As long as the table
    /// from the start; the first `filled_len` count.
    filled: Vec<u16>,
    filled_len: usize,
}

#[derive(Debug)]
struct MethodCacheEntry {
    class: std::rc::Weak<Class>,
    scope: Option<std::rc::Weak<Class>>,
    name_len: u8,
    name: [u8; METHOD_CACHE_NAME],
    method: Rc<Method>,
}

impl Default for MethodCache {
    fn default() -> Self {
        MethodCache {
            entries: (0..METHOD_CACHE_SIZE).map(|_| None).collect(),
            filled: vec![0; METHOD_CACHE_SIZE],
            filled_len: 0,
        }
    }
}

impl MethodCache {
    /// Forgets every method (the end of a request).
    pub(crate) fn clear(&mut self) {
        let n = std::mem::take(&mut self.filled_len);
        for &slot in self.filled.iter().take(n) {
            if let Some(e) = self.entries.get_mut(usize::from(slot)) {
                *e = None;
            }
        }
    }

    #[inline]
    #[allow(clippy::cast_possible_truncation)] // a hash, truncated on purpose
    fn slot(cls: &Rc<Class>, name: &ZStr) -> usize {
        ((Rc::as_ptr(cls) as usize >> 4) ^ name.hash_value() as usize) & (METHOD_CACHE_SIZE - 1)
    }

    /// The method cached for `name` on an object of class `cls` called
    /// from `scope`.
    #[inline]
    pub(crate) fn get(
        &self,
        cls: &Rc<Class>,
        scope: Option<&Rc<Class>>,
        name: &ZStr,
    ) -> Option<Rc<Method>> {
        self.get_ref(cls, scope.map(Rc::as_ptr), name).cloned()
    }

    /// [`MethodCache::get`] with the calling scope by address, borrowing
    /// the method (no count taken).
    #[inline]
    pub(crate) fn get_ref(
        &self,
        cls: &Rc<Class>,
        scope: Option<*const Class>,
        name: &ZStr,
    ) -> Option<&Rc<Method>> {
        let e = self.entries.get(Self::slot(cls, name))?.as_ref()?;
        let same_scope = match (scope, &e.scope) {
            (None, None) => true,
            (Some(s), Some(w)) => std::ptr::eq(s, w.as_ptr()),
            _ => false,
        };
        let hit = std::ptr::eq(Rc::as_ptr(cls), e.class.as_ptr())
            && same_scope
            && e.name.get(..usize::from(e.name_len)).is_some_and(|n| {
                // Mostly spelled as when it was cached.
                n == name.as_bytes() || n.eq_ignore_ascii_case(name.as_bytes())
            });
        hit.then_some(&e.method)
    }

    /// Remembers that `name` on an object of class `cls` called from
    /// `scope` is `method`. Longer names than an entry holds are not
    /// cached.
    pub(crate) fn insert(
        &mut self,
        cls: &Rc<Class>,
        scope: Option<&Rc<Class>>,
        name: &ZStr,
        method: &Rc<Method>,
    ) {
        let bytes = name.as_bytes();
        let Ok(name_len) = u8::try_from(bytes.len()) else {
            return;
        };
        if bytes.len() > METHOD_CACHE_NAME {
            return;
        }
        let mut copy = [0u8; METHOD_CACHE_NAME];
        copy[..bytes.len()].copy_from_slice(bytes);
        let slot = Self::slot(cls, name);
        if let Some(e) = self.entries.get_mut(slot) {
            if e.is_none() {
                // (There is room: an entry stays filled until all go.)
                if let Some(f) = self.filled.get_mut(self.filled_len) {
                    #[allow(clippy::cast_possible_truncation)] // METHOD_CACHE_SIZE
                    let at = slot as u16;
                    *f = at;
                    self.filled_len += 1;
                }
            }
            *e = Some(MethodCacheEntry {
                class: Rc::downgrade(cls),
                scope: scope.map(Rc::downgrade),
                name_len,
                name: copy,
                method: method.clone(),
            });
        }
    }
}

/// The compiled-variable set-up of `i_init_func_execute_data`
/// (`Zend/zend_execute.c`) for a new user frame `f` whose `args` hold the
/// arguments as sent: fills the frame's CV slots in one pass, each passed
/// positional argument of a declared, non-variadic parameter moving
/// straight into its CV (where php-src's SEND ops put it, so
/// `RECV`/`RECV_INIT` only verify it, [`Vm::recv_bound`]) and every other
/// CV undefined (`zend_init_cvs`). A bound argument's `args` entry is left
/// `None` (`func_num_args()` still counts it, `func_get_args()` and
/// backtraces read the CV), as a `RECV` leaves it. Extra arguments and
/// those of a variadic parameter stay in `args`.
///
/// For a function without parameter types or when passed arguments satisfy
/// parameter types without coercion, the `RECV`/`RECV_INIT` ops of
/// the leading passed arguments are skipped ("Skip useless `ZEND_RECV` and
/// `ZEND_RECV_INIT` opcodes"): the returned first op is where executing
/// them would have led. A named-argument gap or type mismatch stops the
/// skipping (its op reports the missing argument, evaluates the default,
/// or executes the coercion/type check).
///
/// The frame's slots may be empty ([`Frame::reinit_for_call`]) or filled
/// with undefined values (a fresh [`Frame::new`]); parameter `i` is CV `i`
/// (the compiler's layout). A frame on a shared, mapped store (never a
/// function frame) is left alone.
/// `ZEND_CALL_TRAMPOLINE` of a `__call`/`__callStatic` trampoline call:
/// the call made the magic method's (`call->func = scope->__call`), its
/// two arguments the name called and the arguments as sent (references
/// kept: bug #50394), the extra named ones added under their names
/// (`ZEND_CALL_HAS_EXTRA_NAMED_PARAMS`).
fn zend_call_trampoline(call: &mut PendingCall) {
    let (named, name) = match call.extra.take() {
        Some(e) => {
            let e = *e;
            (e.named, e.magic_name)
        }
        None => (Vec::new(), None),
    };
    let mut arr = HashTable::new();
    for a in call.args.take_vec().into_iter().filter(Value::is_def) {
        let _ = arr.push(a);
    }
    for (k, v) in named {
        arr.insert(ArrayKey::Str(k), v);
    }
    call.has_named = false;
    call.args = crate::vm::CallArgs::from(vec![
        Value::Str(name.unwrap_or_else(ZStr::empty)),
        Value::Array(ZArray::from_table(arr)),
    ]);
}

fn init_cvs(uf: &UserFunction, f: &mut Frame) -> usize {
    let ncv = uf.code.cv_names.len();
    let (slots, args) = f.slots_args_mut();
    for (i, (arg, p)) in args.iter_mut().zip(uf.params.iter()).enumerate() {
        if p.variadic || i == ncv {
            break;
        }
        if let Some(v) = arg.take() {
            if let Some(slot) = slots.cvs_mut().get_mut(i) {
                slot.set(Some(v));
            }
        }
    }
    0
}

/// Drops `v`, skipping the out-of-line `drop_in_place` call when it owns
/// no allocation (and so, for a sized element type, no elements).
#[inline]
pub(crate) fn forget_unallocated<T>(v: Vec<T>) {
    if v.capacity() == 0 && std::mem::size_of::<T>() != 0 {
        std::mem::forget(v);
    }
}

/// The called scope of a static call through `cls`: the caller's (`cur`)
/// for `self::` and `parent::` (`forward`) when it is a subclass of `cls`,
/// else `cls`.
pub(crate) fn forwarded_called(
    cur: Option<Rc<Class>>,
    cls: &Rc<Class>,
    forward: bool,
) -> Rc<Class> {
    if forward {
        cur.filter(|c| c.is_subclass_of(cls))
            .unwrap_or_else(|| cls.clone())
    } else {
        cls.clone()
    }
}

/// What [`Vm::resolve_builtin_default`] made of a builtin parameter's
/// named default.
enum DefaultResolution {
    /// The call supplies no default.
    Absent,
    /// A value that cannot change ([`Builtin::cache_default`] keeps it when
    /// it is a scalar).
    Fixed(Value),
    /// Resolved again on every call (a script's constant, a class not
    /// found yet).
    Varying(Option<Value>),
}

/// Finds `::` in a callable string.
pub(crate) fn find_double_colon(s: &[u8]) -> Option<usize> {
    s.windows(2).position(|w| w == b"::")
}

/// The `::` that parts class and constant in `name`, as
/// `zend_get_constant_ex()` finds it: the last colon, if it follows
/// another.
pub(crate) fn class_constant_colon(name: &[u8]) -> Option<usize> {
    let last = php_stdstr::search::rfind_byte(name, b':')?;
    (last > 0 && name[last - 1] == b':').then(|| last - 1)
}

/// Whether a user function's parameter of type `ty` takes `v` as it is
/// (`zend_check_type` without coercion): [`accepts_without_coercion`], or
/// an object of a class the type names (the class, a parent or an
/// interface, by name: nothing is loaded), for a union of class names
/// without `self`/`parent` and without intersections. The plain call paths
/// take only such arguments; a class-typed parameter (`Request $r`) sent
/// every call of its function the generic way.
#[inline]
pub(crate) fn param_accepts(ty: &crate::types::TypeDecl, v: &Value) -> bool {
    if ty.is_mixed() || accepts_without_coercion(ty.mask, v) {
        return true;
    }
    match v.kind() {
        Kind::Object(o) if ty.intersections.is_empty() => {
            let class = object::class_of(o);
            // The class of the last object this type took: one address to
            // compare.
            if !ty.classes.is_empty() && ty.alias_class_is(class) {
                return true;
            }
            // A closure for `callable`: nothing to resolve.
            if ty.mask & crate::types::mask::CALLABLE != 0
                && crate::typecheck::is_closure_class(class)
            {
                return true;
            }
            // The names lower-cased as the class table keys them
            // (`TypeDecl::classes` keeps them as written).
            let named = ty.class_refs().classes.iter().any(|c| match c {
                crate::types::ClassRef::Named(lc) => class.instance_of_name(lc.as_bytes()),
                crate::types::ClassRef::Scope | crate::types::ClassRef::Parent => false,
            });
            if named {
                ty.learn_class(class);
            }
            named
        }
        _ => false,
    }
}

/// Whether `verify_type` would accept `v` for a type with mask `m` as-is:
/// the side-effect-free subset of `type_accepts` (no callable/class checks).
#[inline(always)]
pub(crate) fn accepts_without_coercion(m: u32, v: &Value) -> bool {
    use crate::types::mask;
    use php_runtime::ty;
    const _: () = assert!(
        mask::NULL == 1 << (ty::NULL - 1)
            && mask::FALSE == 1 << (ty::FALSE - 1)
            && mask::TRUE == 1 << (ty::TRUE - 1)
            && mask::LONG == 1 << (ty::LONG - 1)
            && mask::DOUBLE == 1 << (ty::DOUBLE - 1)
            && mask::STRING == 1 << (ty::STRING - 1)
    );
    // `ZEND_TYPE_CONTAINS_CODE`: null, the booleans, int, float and string
    // have their type's bit, one shift and one `and` on the type byte.
    let t = v.ty();
    if (ty::NULL..=ty::STRING).contains(&t) {
        return m & (1 << (t - 1)) != 0;
    }
    match v.kind() {
        Kind::Undef => m & mask::NULL != 0,
        Kind::Null | Kind::Bool(_) | Kind::Int(_) | Kind::Float(_) | Kind::Str(_) => false,
        Kind::Array(_) => m & (mask::ARRAY | mask::ITERABLE) != 0,
        // A Closure is callable as it is (`zend_is_callable` of a closure
        // checks nothing and has no effect).
        Kind::Object(o) => {
            m & mask::OBJECT != 0
                || (m & mask::CALLABLE != 0
                    && crate::typecheck::is_closure_class(object::class_of(o)))
        }
        Kind::Resource(_) => m & mask::RESOURCE != 0,
        Kind::Reference(_) => false,
    }
}

/// The backtrace copy of a builtin's arguments (a plain loop: the iterator
/// chain this replaces is a dozen non-inlined calls per element in debug).
fn frame_args(values: &[Value], out: &mut Vec<Value>) {
    out.clear();
    for v in values {
        out.push(v.clone());
    }
}

/// `sodium_remove_param_values_from_backtrace()`: replaces the `args` of
/// every frame in the exception's `trace` with an empty array.
#[cold]
#[inline(never)]
fn scrub_trace_args(o: &Obj) {
    let class = object::class_of(o);
    let Some(slot) = class
        .props
        .iter()
        .find(|p| p.name.as_bytes() == b"trace")
        .map(|p| p.slot as usize)
    else {
        return;
    };
    let data = object::data(o);
    let mut slots = data.slots.borrow_mut();
    let Some(KindMut::Array(mut trace)) = slots
        .get_mut(slot)
        .and_then(Value::as_opt_mut)
        .map(Value::kind_mut)
    else {
        return;
    };
    let key = ArrayKey::from("args");
    for (_, frame) in trace.make_mut().iter_mut() {
        if let KindMut::Array(mut frame) = frame.kind_mut() {
            if frame.contains_key(&key) {
                frame.make_mut().insert("args", Value::Array(ZArray::new()));
            }
        }
    }
}

// ----------------------------------------------------------------------
// `call_user_func()` / `call_user_func_array()` written by name
// ----------------------------------------------------------------------

impl Vm {
    /// `ZEND_INIT_USER_CALL`'s `zend_is_callable_ex`: the call `cb` names,
    /// or the `TypeError` of `fname` (the op's `op1`) for a value that is
    /// not a valid callback.
    pub(crate) fn zend_user_call_resolve(
        &mut self,
        cb: &Value,
        fname: Option<&ZStr>,
    ) -> VmResult<PendingCall> {
        match self.zend_is_callable(cb, false) {
            Ok(Ok(call)) => Ok(call),
            Ok(Err(reason)) => {
                std::hint::cold_path();
                let fname = fname.and_then(ZStr::to_str).unwrap_or_default();
                Err(self.make_throw(
                    "TypeError",
                    &format!(
                        "{fname}(): Argument #1 ($callback) must be a valid callback, {reason}"
                    ),
                ))
            }
            // An error handler threw on the "Use of "self" in callables"
            // deprecation: `zend_is_callable_check_class` fails, and the
            // opcode's `TypeError` gets the exception as its previous one.
            Err(Throw::Exception(prev)) if names_callable_keyword(cb) => {
                std::hint::cold_path();
                let fname = fname.and_then(ZStr::to_str).unwrap_or_default();
                Err(cuf_keyword_error(self, fname, &prev))
            }
            Err(t) => Err(t),
        }
    }
}

/// Whether the callable's class part (of `"C::m"` or `["C", "m"]`) is `self`, `parent` or `static`.
fn names_callable_keyword(cb: &Value) -> bool {
    let class = match cb.deref().into_owned() {
        Owned::Str(s) => {
            let b = s.as_bytes();
            match b.windows(2).rposition(|w| w == b"::") {
                Some(p) => b[..p].to_ascii_lowercase(),
                None => return false,
            }
        }
        Owned::Array(a) => match a
            .get(&ArrayKey::Int(0))
            .map(Value::deref)
            .map(Value::into_owned)
        {
            Some(Owned::Str(c)) => c.as_bytes().to_ascii_lowercase(),
            _ => return false,
        },
        _ => return false,
    };
    matches!(class.as_slice(), b"self" | b"parent" | b"static")
}

/// The `TypeError` of `ZEND_INIT_USER_CALL` when the "Use of \"self\" in
/// callables" deprecation threw `prev`.
#[cold]
fn cuf_keyword_error(vm: &mut Vm, fname: &str, prev: &Obj) -> Throw {
    let e = vm.make_throw(
        "TypeError",
        &format!(
            "{fname}(): Argument #1 ($callback) must be a valid callback, \
             cannot use \"self\"/\"parent\"/\"static\" in callables"
        ),
    );
    if let Throw::Exception(o) = &e {
        crate::exceptions::chain_previous(o, prev);
    }
    e
}

/// Whether argument `i` (0-based) of `func` is sent by reference only when
/// it can be (`ZEND_SEND_PREFER_REF`, `ARG_MAY_BE_SENT_BY_REF`).
/// The minimum argument count a builtin's zpp asks for, where it is more
/// than its stub's required parameters: the callback variants of
/// `array_diff()` and `array_intersect()` take `array $array, ...$rest` in
/// their stubs and parse with `"+f"` (an array and a callback) or `"+ff"`
/// (an array and two callbacks), so `array_udiff()` "expects at least 2
/// arguments" (ref: ext/standard/array.c `php_array_diff`,
/// `php_array_intersect`, `php_array_diff_key`, `php_array_intersect_key`).
fn zpp_min_args(name: &[u8]) -> Option<usize> {
    match name {
        b"array_udiff"
        | b"array_udiff_assoc"
        | b"array_uintersect"
        | b"array_uintersect_assoc"
        | b"array_diff_ukey"
        | b"array_diff_uassoc"
        | b"array_intersect_ukey"
        | b"array_intersect_uassoc" => Some(2),
        b"array_udiff_uassoc" | b"array_uintersect_uassoc" => Some(3),
        _ => None,
    }
}

/// The exact argument count of a builtin whose zpp depends on how many
/// arguments it got, for a count its stub's range refuses: `strtr()`
/// parses `(2, 2)` for up to two arguments and `(3, 3)` for more, so it
/// "expects exactly 2 arguments, 1 given" and "exactly 3 arguments, 4
/// given" (ref: ext/standard/string.c `PHP_FUNCTION(strtr)`).
fn zpp_exact_count(name: &[u8], given: usize) -> Option<usize> {
    match name {
        b"strtr" => Some(if given <= 2 { 2 } else { 3 }),
        _ => None,
    }
}

/// The type a builtin's argument `TypeError` names. That is the type the
/// function parses with, which for an `array|object` parameter is not the
/// stub's: `Z_PARAM_ARRAY_OR_OBJECT` and the `A`/`H` specifiers report
/// `Z_EXPECTED_ARRAY` ("array", or "?array" when null is accepted), as
/// `key()`, `current()`, `end()`, `array_walk()`, `http_build_query()`,
/// `deflate_init()` and `ArrayObject::__construct()` do
/// (ref: `Zend/zend_API.h` `Z_PARAM_ARRAY_OR_OBJECT_EX`, `Zend/zend_API.c`
/// `zend_parse_arg_impl`).
fn builtin_param_type_name(ty: &crate::types::TypeDecl) -> String {
    use crate::types::mask;
    if !ty.has_classes() && ty.mask & !mask::NULL == mask::ARRAY | mask::OBJECT {
        return if ty.allows_null() { "?array" } else { "array" }.to_owned();
    }
    ty.to_php_string()
}

/// Whether the function `name` refuses named arguments before it counts the
/// others: those that hand all of them to `zend_parse_parameters()`, or need
/// none.
fn refuses_names_first(name: &[u8]) -> bool {
    const PREFIXES: [&[u8]; 5] = [
        b"array_diff_",
        b"array_intersect",
        b"array_udiff",
        b"array_uintersect",
        b"register_",
    ];
    PREFIXES.iter().any(|p| name.starts_with(p))
}

/// `zend_unknown_named_arg`: suggests the declared parameter name when an
/// unknown named argument differs only in ASCII case from a single declared
/// parameter that has not yet received an argument (GH-25891).
#[cold]
pub(crate) fn unknown_named_param_message(
    arg_name: &ZStr,
    params: &[crate::opcode::ParamInfo],
    is_set: impl Fn(usize) -> bool,
) -> String {
    let mut suggestion: Option<&ZStr> = None;
    for (i, p) in params.iter().enumerate() {
        if p.variadic {
            continue;
        }
        if !arg_name.as_bytes().eq_ignore_ascii_case(p.name.as_bytes()) {
            continue;
        }
        if suggestion.is_some() || is_set(i) {
            suggestion = None;
            break;
        }
        suggestion = Some(&p.name);
    }
    match suggestion {
        Some(s) => format!(
            "Unknown named parameter ${}, the parameter ${} differs only in case",
            crate::errors::diag(arg_name.as_bytes()),
            crate::errors::diag(s.as_bytes()),
        ),
        None => format!(
            "Unknown named parameter ${}",
            crate::errors::diag(arg_name.as_bytes())
        ),
    }
}

#[cfg(test)]
mod buffer_tests {
    use super::*;
    use crate::VmOptions;

    /// A literal default is the stub's value; `UNKNOWN` (`gen_stub`'s "the
    /// function works it out") is no default, also when a script defined
    /// a constant of that name (php-src never looks it up).
    #[test]
    fn builtin_defaults_literal_and_unknown() {
        let mut vm = Vm::new(&VmOptions::default(), Box::new(std::io::sink()));
        assert_eq!(
            vm.run_script(b"<?php define('UNKNOWN', 7);", "unknown.php"),
            0
        );
        let builtin = |vm: &Vm, name: &str| match vm.functions.get(&ZStr::from(name)) {
            Some(Func::Builtin(b)) => b.clone(),
            _ => panic!("{name} is a core builtin"),
        };
        let mt_rand = builtin(&vm, "mt_rand");
        assert!(vm.builtin_default(&mt_rand, 0).is_none());
        assert!(vm.builtin_default(&mt_rand, 1).is_none());
        let round = builtin(&vm, "round");
        assert!(matches!(
            vm.builtin_default(&round, 1).map(Value::into_owned),
            Some(Owned::Int(0))
        ));
        assert!(vm.builtin_default(&round, 0).is_none(), "required");
        assert!(vm.builtin_default(&round, 9).is_none(), "no such parameter");
    }

    /// A default named by an engine constant (`ob_start()`'s
    /// `$flags = PHP_OUTPUT_HANDLER_STDFLAGS`, `str_pad()`'s
    /// `$pad_type = STR_PAD_RIGHT`, `log()`'s `$base = M_E`: 112, 1 and
    /// 2.718281828459045 under php8.5; the stub parser reads none of them
    /// as a literal)
    /// is resolved once and kept with the function, as is `UNKNOWN`'s "no
    /// default"; a parameter past the declared ones keeps nothing.
    #[test]
    fn builtin_named_defaults_are_resolved_once() {
        use crate::func::NamedDefault;
        let mut vm = Vm::new(&VmOptions::default(), Box::new(std::io::sink()));
        let builtin = |vm: &Vm, name: &str| match vm.functions.get(&ZStr::from(name)) {
            Some(Func::Builtin(b)) => b.clone(),
            _ => panic!("{name} is a core builtin"),
        };
        let ob_start = builtin(&vm, "ob_start");
        assert!(matches!(
            ob_start.cached_default(2),
            NamedDefault::Unresolved
        ));
        for _ in 0..2 {
            assert!(matches!(
                vm.builtin_default(&ob_start, 2).map(Value::into_owned),
                Some(Owned::Int(112))
            ));
            assert!(matches!(
                ob_start.cached_default(2),
                NamedDefault::Value(v) if v.as_int() == Some(112)
            ));
        }
        let str_pad = builtin(&vm, "str_pad");
        assert!(matches!(
            vm.builtin_default(&str_pad, 3).map(Value::into_owned),
            Some(Owned::Int(1))
        ));
        assert!(matches!(
            str_pad.cached_default(3),
            NamedDefault::Value(v) if v.as_int() == Some(1)
        ));
        let log = builtin(&vm, "log");
        assert!(matches!(
            vm.builtin_default(&log, 1).map(Value::into_owned),
            Some(Owned::Float(e)) if e.to_bits() == std::f64::consts::E.to_bits()
        ));
        assert!(matches!(
            vm.builtin_default(&log, 1).map(Value::into_owned),
            Some(Owned::Float(e)) if e.to_bits() == std::f64::consts::E.to_bits()
        ));
        let mt_rand = builtin(&vm, "mt_rand");
        for _ in 0..2 {
            assert!(vm.builtin_default(&mt_rand, 1).is_none());
            assert!(matches!(mt_rand.cached_default(1), NamedDefault::Absent));
        }
        assert!(vm.builtin_default(&mt_rand, 7).is_none());
        assert!(
            matches!(mt_rand.cached_default(7), NamedDefault::Unresolved),
            "no such parameter"
        );
    }

    fn capacities(vm: &Vm) -> Vec<usize> {
        let mut capacities: Vec<_> = vm.call_bufs.args.iter().map(Vec::capacity).collect();
        capacities.sort_unstable();
        capacities
    }

    #[test]
    fn builtin_backtrace_buffers_survive_coercion_named_args_and_callbacks() {
        let mut vm = Vm::new(&VmOptions::default(), Box::new(std::io::sink()));
        let before = capacities(&vm);
        let status = vm.run_script(
            br#"<?php
strlen("abc");
strlen(123);
strlen(string: "abc");
set_error_handler(function() { debug_backtrace(); });
trigger_error("callback");
restore_error_handler();
"#,
            "buffers.php",
        );
        assert_eq!(status, 0);
        assert_eq!(capacities(&vm), before);
        assert!(vm.call_bufs.args.iter().all(Vec::is_empty));
    }

    #[test]
    fn smaller_callback_buffers_do_not_displace_prewarmed_capacity() {
        let mut vm = Vm::new(&VmOptions::default(), Box::new(std::io::sink()));
        let before = capacities(&vm);
        let mut borrowed = vm.call_bufs.args.pop().expect("prewarmed buffer");
        let held = ZStr::from("temporary argument");
        borrowed.push(Value::Str(held.clone()));
        vm.put_arg_vec(vec![Value::Str(held.clone())]);
        vm.put_arg_vec(borrowed);
        assert_eq!(capacities(&vm), before);
        assert_eq!(held.refcount(), 1);
        assert!(vm.call_bufs.args.iter().all(Vec::is_empty));
    }

    #[test]
    fn forget_unallocated_drops_allocated_vectors() {
        let held = ZStr::from("held");
        forget_unallocated(vec![Value::Str(held.clone())]);
        assert_eq!(held.refcount(), 1);
        forget_unallocated(Vec::<Value>::new());
        forget_unallocated(vec![(); 3]);
    }

    #[test]
    fn backtrace_refresh_preserves_capacity_and_releases_old_values() {
        let held = ZStr::from("old argument");
        let mut args = Vec::with_capacity(8);
        args.push(Value::Str(held.clone()));
        let capacity = args.capacity();
        frame_args(&[Value::Int(123)], &mut args);
        assert_eq!(args.capacity(), capacity);
        assert_eq!(held.refcount(), 1);
        assert!(matches!(args.as_slice(), [v] if v.as_int() == Some(123)));
    }
}

#[cfg(test)]
#[allow(clippy::float_cmp)]
mod fast_builtin_tests {
    use super::fast_builtin_eval;
    use php_runtime::Value;

    fn float(name: &str, v: Value) -> f64 {
        match fast_builtin_eval(name.as_bytes(), &v) {
            Some(r) if r.as_float().is_some() => r.as_float().unwrap_or_default(),
            other => panic!("{name}: {other:?}"),
        }
    }

    /// Expectations from `/usr/bin/php8.5 -n` (`var_dump` of each call).
    #[test]
    fn float_math_matches_the_handlers() {
        extern "C" {
            fn asinh(x: f64) -> f64;
        }
        assert_eq!(float("sqrt", Value::Int(2)), 1.414_213_562_373_095_1);
        assert!(float("sqrt", Value::Int(-1)).is_nan());
        let z = float("sqrt", Value::Float(-0.0));
        assert!(z == 0.0 && z.is_sign_negative());
        assert_eq!(float("sin", Value::Int(1)), 0.841_470_984_807_896_5);
        assert_eq!(float("cos", Value::Int(3)), -0.989_992_496_600_445_4);
        assert_eq!(float("tan", Value::Float(0.5)), 0.546_302_489_843_790_5);
        assert_eq!(float("exp", Value::Int(1)), std::f64::consts::E);
        assert_eq!(float("atan", Value::Int(1)), std::f64::consts::FRAC_PI_4);
        assert_eq!(float("floor", Value::Float(-2.5)), -3.0);
        assert_eq!(float("ceil", Value::Float(-2.5)), -2.0);
        assert_eq!(float("floor", Value::Int(7)), 7.0);
        let c = float("ceil", Value::Float(-0.5));
        assert!(c == 0.0 && c.is_sign_negative());
        // The handler's result is the C library's (Rust's `f64::asinh`
        // misses by a bit here; glibc releases differ in the last bit too).
        // SAFETY: a pure C math function of a double.
        let libm = unsafe { asinh(0.044_318_560_479_840_056) };
        assert_eq!(
            float("asinh", Value::Float(0.044_318_560_479_840_056)),
            libm
        );
        assert_eq!(
            float("deg2rad", Value::Int(90)),
            std::f64::consts::FRAC_PI_2
        );
        assert_eq!(float("rad2deg", Value::Int(1)), 57.295_779_513_082_32);
        assert_eq!(float("expm1", Value::Float(1e-10)), 1.000_000_000_05e-10);
        assert_eq!(
            float("log1p", Value::Float(1e-10)),
            9.999_999_999_500_001e-11
        );
        assert_eq!(float("log10", Value::Int(1000)), 3.0);
        assert_eq!(float("tanh", Value::Float(0.5)), 0.462_117_157_260_009_74);
        assert_eq!(float("acos", Value::Float(0.5)), 1.047_197_551_196_597_9);
        // php-src master's `round()` (no pre-rounding; `/usr/bin/php8.5`).
        assert_eq!(float("round", Value::Float(0.499_999_999_999_999_94)), 0.0);
        let r = float("round", Value::Float(-0.4));
        assert!(r == 0.0 && r.is_sign_negative());
        assert_eq!(
            float("round", Value::Int(i64::MAX)),
            9.223_372_036_854_776e18
        );
        assert!(matches!(
            fast_builtin_eval(b"is_finite", &Value::Float(f64::INFINITY)).and_then(|v| v.as_bool()),
            Some(false)
        ));
        assert!(matches!(
            fast_builtin_eval(b"is_infinite", &Value::Float(f64::NEG_INFINITY))
                .and_then(|v| v.as_bool()),
            Some(true)
        ));
    }

    /// Anything needing coercion or a type error takes the full call.
    #[test]
    fn non_numbers_decline() {
        for name in ["sqrt", "sin", "floor", "ceil", "round", "log", "is_nan"] {
            assert!(fast_builtin_eval(name.as_bytes(), &Value::Bool(true)).is_none());
            assert!(fast_builtin_eval(name.as_bytes(), &Value::Null).is_none());
            assert!(fast_builtin_eval(name.as_bytes(), &Value::Str("4".into())).is_none());
        }
    }
}

/// Call-site caches of `INIT_METHOD_CALL`, `INIT_STATIC_METHOD_CALL` with
/// `self`/`parent`/`static`, and closure calls: scripts whose sites run
/// several times (fill, then hit). Expected output from `/usr/bin/php8.5 -n`.
#[cfg(test)]
#[allow(clippy::needless_raw_string_hashes)]
mod method_site_cache_tests {
    use crate::{Vm, VmOptions};
    use std::cell::RefCell;
    use std::io::Write;
    use std::rc::Rc;

    #[derive(Clone, Default)]
    struct Sink(Rc<RefCell<Vec<u8>>>);

    impl Write for Sink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.borrow_mut().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn run(src: &str) -> String {
        let sink = Sink::default();
        let mut vm = Vm::new(&VmOptions::default(), Box::new(sink.clone()));
        vm.run_script(src.as_bytes(), "t.php");
        drop(vm);
        let out = sink.0.borrow().clone();
        String::from_utf8_lossy(&out).into_owned()
    }

    /// Each `self::`/`parent::`/`static::` site runs several times, so later
    /// runs take the monomorphic slot: late static binding (the forwarded
    /// called scope), private access, `parent::` with `$this`, a trait
    /// method run for two using classes and a closure rebound to several
    /// scopes (the slot's class and scope keys), and the error of an instance
    /// method without `$this`.
    #[test]
    fn relative_static_calls_keep_late_static_binding_and_scope() {
        let src = r###"<?php
class A {
    public static function who() { return static::class; }
    private static function priv() { return "A::priv"; }
    public static function viaSelf() { return self::who() . "/" . self::priv(); }
    public static function viaStatic() { return static::who(); }
    public function inst() { return "inst:" . static::class . ":" . get_class($this); }
    public static function callInst() { return self::inst(); }
}
class B extends A {
    public static function who() { return "B!" . static::class; }
    public static function viaParent() { return parent::who(); }
    public function pinst() { return parent::inst(); }
}
class C extends B {}
trait T {
    public static function t() { return static::class; }
    public static function call() { return self::t() . "," . static::t(); }
}
class U1 { use T; }
class U2 { use T; }
for ($i = 0; $i < 3; $i++) {
    echo A::viaSelf(), " ", B::viaSelf(), " ", C::viaSelf(), "\n";
    echo A::viaStatic(), " ", B::viaStatic(), " ", C::viaStatic(), "\n";
    echo B::viaParent(), " ", C::viaParent(), "\n";
    echo (new B)->pinst(), " ", (new C)->pinst(), "\n";
    echo U1::call(), " ", U2::call(), "\n";
}
$f = function () { return self::who(); };
foreach ([A::class, B::class, C::class, A::class] as $cls) {
    echo Closure::bind($f, null, $cls)(), "\n";
}
for ($i = 0; $i < 3; $i++) {
    try {
        echo A::callInst(), "\n";
    } catch (Error $e) {
        echo get_class($e), ": ", $e->getMessage(), "\n";
    }
}
"###;
        let expected = r###"A/A::priv B/A::priv C/A::priv
A B!B B!C
B C
inst:B:B inst:C:C
U1,U1 U2,U2
A/A::priv B/A::priv C/A::priv
A B!B B!C
B C
inst:B:B inst:C:C
U1,U1 U2,U2
A/A::priv B/A::priv C/A::priv
A B!B B!C
B C
inst:B:B inst:C:C
U1,U1 U2,U2
A
B!B
B!C
A
Error: Non-static method A::inst() cannot be called statically
Error: Non-static method A::inst() cannot be called statically
Error: Non-static method A::inst() cannot be called statically
"###;
        assert_eq!(run(src), expected);
    }

    /// A cached `self::inst()` site whose `$this` changes class, then is
    /// missing or unrelated (the generic path raises the error); `$tmp->m()`
    /// and `$tmp->s()` on the last handle of an object (its destructor after
    /// the call, or before a static method's call), chains, and `$this->m()`
    /// in a loop.
    #[test]
    fn relative_instance_calls_and_temporary_receivers() {
        let src = r###"<?php
class D {
    public $n = "d";
    public function inst() { return "D::inst " . get_class($this) . " " . static::class; }
}
class E extends D {}
class X {}
$g = function () { return self::inst(); };
foreach ([new D, new E, new E, new D] as $o) {
    echo Closure::bind($g, $o, D::class)(), "\n";
}
foreach ([null, new X] as $o) {
    try {
        echo Closure::bind($g, $o, D::class)(), "\n";
    } catch (Error $e) {
        echo get_class($e), ": ", $e->getMessage(), "\n";
    }
}
class K {
    public function __construct(public $id) {}
    public function __destruct() { echo "dtor {$this->id}\n"; }
    public function m() { echo "m {$this->id}\n"; return $this; }
    public static function s() { echo "s\n"; }
    public function loop() {
        for ($i = 0; $i < 3; $i++) { $this->m(); $this->s(); }
    }
}
function mk($id) { return new K($id); }
for ($i = 0; $i < 3; $i++) {
    mk($i)->m();
    echo "after m\n";
    mk("s$i")->s();
    echo "after s\n";
    mk("c$i")->m()->m();
    echo "after chain\n";
}
(new K("loop"))->loop();
echo "end\n";
"###;
        let expected = r###"D::inst D D
D::inst E E
D::inst E E
D::inst D D
Error: Non-static method D::inst() cannot be called statically
Error: Non-static method D::inst() cannot be called statically
m 0
dtor 0
after m
dtor s0
s
after s
m c0
m c0
dtor c0
after chain
m 1
dtor 1
after m
dtor s1
s
after s
m c1
m c1
dtor c1
after chain
m 2
dtor 2
after m
dtor s2
s
after s
m c2
m c2
dtor c2
after chain
m loop
s
m loop
s
m loop
s
dtor loop
end
"###;
        assert_eq!(run(src), expected);
    }

    /// `$closure()` through the fast path: bound `$this` and scope, a
    /// by-reference `use`, static variables per closure object, recursion
    /// through a captured reference, static arrow functions, first-class
    /// callables of a builtin and of a method, and `func_get_args()`.
    #[test]
    fn closure_calls_bind_this_scope_uses_and_statics() {
        let src = r###"<?php
class P {
    private $secret = "p-secret";
    public function make() {
        $k = 0;
        return function ($x) use (&$k) {
            static $calls = 0;
            $calls++;
            $k += $x;
            return static::class . " " . $this->secret . " k=$k calls=$calls";
        };
    }
}
class Q extends P {}
$c = (new Q)->make();
for ($i = 1; $i <= 3; $i++) { echo $c($i), "\n"; }
$d = (new P)->make();
echo $d(10), "\n";
$fact = function ($n) use (&$fact) { return $n <= 1 ? 1 : $n * $fact($n - 1); };
echo $fact(6), "\n";
$s = static fn($v) => $v * 2;
for ($i = 0; $i < 3; $i++) { echo $s($i); }
echo "\n";
$fc = strlen(...);
echo $fc("abcd"), "\n";
$m = (new Q)->make(...);
echo get_class($m), " ", $m()(5), "\n";
$h = function () { return func_num_args() . ":" . implode(",", func_get_args()); };
for ($i = 0; $i < 2; $i++) { echo $h(1, 2, $i), "\n"; }
"###;
        let expected = r###"Q p-secret k=1 calls=1
Q p-secret k=3 calls=2
Q p-secret k=6 calls=3
P p-secret k=10 calls=1
720
024
4
Closure Q p-secret k=5 calls=1
3:1,2,0
3:1,2,1
"###;
        assert_eq!(run(src), expected);
    }

    /// `$this->m()` with the implicit `$this` operand (a method, closures
    /// nested in one) and with `FETCH_THIS` (a closure in a static method,
    /// a static closure, a static method, a top-level closure bound and
    /// not): cache hits with arguments, by-reference arguments, a private
    /// method, a static method, `__call`, `$this?->m()` and `$this?->m(...)`
    /// (no `JMP_NULL`: allowed with a callable conversion), first-class
    /// callables, generators, `Closure::bind()` refusing to unbind a
    /// closure whose only `$this` is a method call, the error of a nested
    /// closure that lost `$this` (PHP 8.3's error; the handler of 8.5 and
    /// master assumes an object, and `/usr/bin/php8.5` crashes on this
    /// script), and the destructor of an object whose last outside
    /// reference goes while a `$this->m()` call holds it. Expected output
    /// from `/usr/bin/php8.3 -n` with master's warning text.
    #[test]
    fn implicit_this_receivers_match_fetch_this() {
        let src = r###"<?php
class A {
    public $log = "";
    public function __construct(public $id) {}
    public function __destruct() { echo "dtor {$this->id}\n"; }
    public function g($x = 0) { return "g{$this->id}:$x"; }
    private function p() { return "p{$this->id}"; }
    public static function s() { return "s:" . static::class; }
    public function inc(&$r) { $r++; }
    public function __call($n, $a) { return "__call $n(" . implode(",", $a) . ")"; }
    public function run() {
        $out = [];
        $r = 0;
        for ($i = 0; $i < 3; $i++) {
            $out[] = $this->g($i) . " " . $this->p() . " " . $this->s() . " " . $this->nope($i);
            $this->inc($r);
        }
        $out[] = "r=$r";
        $out[] = $this?->g(9);
        $f = $this?->g(...);
        $out[] = $f(8);
        $h = $this->p(...);
        $out[] = $h();
        return implode("\n", $out);
    }
    public function nested() {
        return function () { return fn($y) => $this->g($y); };
    }
    public function direct() {
        return function () { return $this->g(1); };
    }
    public static function fromStatic() {
        return function () { return $this->g(2); };
    }
    public function staticClosure() {
        return static function () { return $this->g(3); };
    }
    public static function sm() { return $this->g(4); }
    public function gen() { for ($i = 0; $i < 2; $i++) { yield $this->g($i); } }
}
class B extends A {
    public function callPrivate() { return $this->p(); }
}
$a = new A("a");
echo $a->run(), "\n";
echo $a->nested()()(5), "\n";
$d = $a->direct();
echo $d(), "\n";
var_dump(Closure::bind($d, null, A::class));
$n = $a->nested();
$u = Closure::bind($n, null, A::class);
var_dump($u === null);
if ($u !== null) {
    try { echo $u()(6), "\n"; } catch (Error $e) { echo get_class($e), ": ", $e->getMessage(), " @", $e->getLine(), "\n"; }
}
foreach ([A::fromStatic(), $a->staticClosure()] as $c) {
    try { echo $c(), "\n"; } catch (Error $e) { echo get_class($e), ": ", $e->getMessage(), " @", $e->getLine(), "\n"; }
}
try { A::sm(); } catch (Error $e) { echo get_class($e), ": ", $e->getMessage(), " @", $e->getLine(), "\n"; }
$top = function () { return $this->g(7); };
echo Closure::bind($top, new A("t"), A::class)(), "\n";
try { $top(); } catch (Error $e) { echo get_class($e), ": ", $e->getMessage(), " @", $e->getLine(), "\n"; }
foreach ($a->gen() as $v) { echo $v, "\n"; }
try { (new B("b"))->callPrivate(); } catch (Error $e) { echo get_class($e), ": ", $e->getMessage(), " @", $e->getLine(), "\n"; }
class D {
    public function __destruct() { echo "dtor D\n"; }
    public function m() { global $o; $o = null; echo "in m\n"; $this->n(); echo "after n\n"; }
    public function n() { echo "n\n"; }
}
$o = new D;
$o->m();
echo "end\n";
"###;
        let expected = r###"ga:0 pa s:A __call nope(0)
ga:1 pa s:A __call nope(1)
ga:2 pa s:A __call nope(2)
r=3
ga:9
ga:8
pa
ga:5
ga:1

Warning: Cannot unbind $this of closure using $this, this will be an error in PHP 9 in t.php on line 49
NULL
bool(false)
Error: Using $this when not in object context @27
Error: Using $this when not in object context @33
Error: Using $this when not in object context @36
Error: Using $this when not in object context @38
dtor t
gt:7
Error: Using $this when not in object context @60
ga:0
ga:1
dtor b
in m
n
after n
dtor D
end
dtor a
"###;
        assert_eq!(run(src), expected);
    }
}
