// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! What the rest of the VM uses of the old executor's file: the fatal
//! error for code that did not compile to C's ops ([`Vm::execute`]; the
//! interpreter is `zend_execute.rs`), the unwinding of the old frames,
//! destructors, conversions, diagnostics and the native stack's limits.

use crate::object;
use crate::opcode::CastKind;
use crate::vm::{Frame, Throw, Vm, VmResult};
use php_runtime::{ErrorLevel, Value, ZArray, ZStr};
use php_runtime::{Kind, Owned};
use std::rc::Rc;

mod casts;

/// `(int)`, `(float)`, `(bool)` or `(array)` of `v` when it converts
/// without a diagnostic and without the VM (a scalar, a string, an array;
/// not an object, a resource, a float out of an int's range): what the
/// cast op's fast path computes. `None` otherwise.
pub(crate) fn plain_cast(kind: crate::opcode::CastKind, v: &Value) -> Option<Value> {
    casts::cast_of(kind, v)
}

impl Vm {
    /// The current frame.
    #[inline]
    pub(crate) fn frame(&self) -> &Frame {
        self.frames.last().expect("active frame")
    }

    /// The current frame (mutable).
    #[inline]
    pub(crate) fn frame_mut(&mut self) -> &mut Frame {
        self.frames.last_mut().expect("active frame")
    }
}

impl Vm {
    /// Stores a temporary.
    ///
    /// Always inlined: `Vm::run` called it out of line from 17 arms in the
    /// release build of 4e1c2df8 (the inline hint was not taken there),
    /// ~25 instructions for a 16-byte store and a tag test.
    #[inline(always)]
    #[allow(clippy::inline_always)] // see above: the result store of most instructions
    pub(crate) fn set_tmp(&mut self, t: u32, v: Value) {
        let slot = &mut self.frame_mut().slots.tmps_mut()[t as usize];
        if let (Some(dst_f), Some(rf)) = (slot.as_float_mut(), v.as_float()) {
            *dst_f = rf;
            return;
        }
        // The new value in place, then the old one released inline
        // (`i_zval_ptr_dtor`): the slot almost always holds a scalar (or
        // the `Null` a consuming read left behind), one tag test.
        std::mem::replace(slot, v).release();
    }

    /// Converts a runtime error into a throw (creating the exception).
    pub(crate) fn rt_throw(&mut self, e: php_runtime::RuntimeError) -> Throw {
        use php_runtime::RuntimeError as E;
        if let Some(t) = self.pending_throw.take() {
            return t;
        }
        match e {
            E::Thrown(v) => match v.try_into_obj() {
                Ok(o) => Throw::Exception(o),
                Err(_) => Throw::Fatal,
            },
            E::Fatal(m) => {
                let _ = self.fatal(&m);
                Throw::Fatal
            }
            E::Error(m) => self.make_throw("Error", &m),
            E::TypeError(m) => self.make_throw("TypeError", &m),
            E::ValueError(m) => self.make_throw("ValueError", &m),
            E::ArithmeticError(m) => self.make_throw("ArithmeticError", &m),
            E::DivisionByZeroError(m) => self.make_throw("DivisionByZeroError", &m),
            E::ArgumentCountError(m) => self.make_throw("ArgumentCountError", &m),
            E::Custom { class, message } => {
                let c = class.to_string_lossy();
                self.make_throw(&c, &message)
            }
        }
    }

    /// What is left of the old interpreter's entry: there is one
    /// interpreter, C's ops (ALIGNING_DATA.md). Code that reaches here did
    /// not compile to them: a fatal error naming it, the frames from
    /// `base` dropped.
    ///
    /// # Errors
    /// Always: the fatal error.
    pub fn execute(&mut self, base: usize) -> VmResult<Value> {
        let msg = self.old_ops_refusal(base);
        self.observer_unwind(base, None);
        self.frames.truncate(base);
        Err(self.fatal(&msg))
    }

    /// The fatal error's text for code that did not compile to C's ops:
    /// what it is (a function, a file, `eval()`'d code, a constant
    /// expression), its file, and where the compiler last refused.
    #[cold]
    #[inline(never)]
    fn old_ops_refusal(&self, base: usize) -> String {
        let f = &self.frames[base];
        let what = match f.kind() {
            crate::vm::FrameKind::Function => match f.func_ref() {
                Some(func) => format!("function {}()", func.name().to_string_lossy()),
                None => "a function".to_string(),
            },
            crate::vm::FrameKind::Eval => "eval()'d code".to_string(),
            crate::vm::FrameKind::Include => "an included file".to_string(),
            crate::vm::FrameKind::ConstExpr => "a constant expression".to_string(),
            _ => "the script".to_string(),
        };
        let site = crate::zend_compile::unsupported_site();
        let at = if site == 0 {
            String::new()
        } else {
            format!(
                " (last refusal: line {}, compiler site {}{}{})",
                crate::zend_compile::unsupported_line(),
                site,
                if crate::zend_compile::unsupported_what().is_empty() {
                    ""
                } else {
                    ", "
                },
                crate::zend_compile::unsupported_what()
            )
        };
        format!(
            "{what} in {} does not run on C's ops yet{at}",
            f.code().filename.to_string_lossy()
        )
    }

    /// Finds a handler for `exc` in the frames above `base`. Returns
    /// `Ok(())` when execution can continue, or the throw that escapes.
    /// Out of line and cold: only a thrown exception comes here.
    #[cold]
    #[inline(never)]
    pub(crate) fn handle_exception(
        &mut self,
        mut exc: php_runtime::Obj,
        base: usize,
    ) -> VmResult<()> {
        loop {
            if self.frames.len() <= base {
                // Thrown after the frames of this execution were left
                // (e.g. by a destructor run on the way out).
                return Err(Throw::Exception(exc));
            }
            let fidx = self.frames.len() - 1;
            let f = self.frames.last_mut().expect("frame");
            if !f.silence_saved().is_empty() {
                // `cleanup_live_vars` for ZEND_LIVE_SILENCE ranges
                // (Zend/zend_execute.c): each pending `@` restores its
                // saved mask only while the current one is still silenced.
                let saved = std::mem::take(&mut f.cold_mut().silence_saved);
                for old in saved.into_iter().rev() {
                    self.error_reporting = silence_restore(self.error_reporting, old);
                }
            }
            // Unwind this frame (observers see its end first). Then
            // `cleanup_unfinished_calls` + `cleanup_live_vars`: its
            // unfinished calls and live temporaries (foreach iterators,
            // intermediate results) are released while it is still the
            // current frame.
            if php_runtime::hint::unexpected(self.observer.enabled) {
                self.observer_end_frame(fidx, None, Some(&Throw::Exception(exc.clone())));
            }
            self.release_frame_temporaries();
            exc = match self.destruct_while_unwinding(exc) {
                Ok(e) => e,
                Err(t) => return Err(self.abandon_unwinding(t, base)),
            };
            if fidx <= base && self.frames[fidx].kind() == crate::vm::FrameKind::Main {
                std::hint::cold_path();
                return Err(Throw::Exception(exc));
            }
            let popped = self.frames.pop();
            if let Some(p) = &popped {
                // `i_free_compiled_variables`: released values may be
                // cycle roots (and may fill the root buffer).
                crate::gc::frame_released(p, self.frames.last().and_then(|c| c.this()));
                if let Some(g) = p.generator() {
                    crate::generator::mark_finished(g);
                }
                // `zend_object_store_ctor_failed`: an object whose
                // constructor threw is never destructed.
                if p.is_ctor() {
                    if let Some(t) = p.this_ref() {
                        let d = object::data(t);
                        d.flags.set(d.flags.get() | object::oflags::DESTRUCTED);
                    }
                }
            }
            // `zend_leave_helper`: the compiled variables (and `$this`) are
            // released with the caller current.
            drop(popped);
            exc = match self.destruct_while_unwinding(exc) {
                Ok(e) => e,
                Err(t) => return Err(self.abandon_unwinding(t, base)),
            };
            if fidx <= base {
                std::hint::cold_path();
                return Err(Throw::Exception(exc));
            }
        }
    }

    /// Releases the temporaries, foreach iterators and unfinished calls of
    /// the current frame (which an exception is about to leave).
    fn release_frame_temporaries(&mut self) {
        // `cleanup_unfinished_calls` first, innermost call first, each
        // releasing its arguments before `$this`; then `cleanup_live_vars`.
        // (The order decides which object handles are reused first.)
        let mut calls = std::mem::take(self.frame_mut().calls_mut());
        // An abandoned `new` is not destructed (`zend_object_store_ctor_failed`).
        ctor_failed_unfinished(&calls);
        while let Some(mut call) = calls.pop() {
            call.args.clear();
            if let Some(e) = &mut call.extra {
                e.named.clear();
            }
            drop(call);
        }
        let n = u32::try_from(self.frame().iters().len()).unwrap_or(u32::MAX);
        for i in 0..n {
            self.op_fe_free(i);
        }
        let f = self.frame_mut();
        let tmps: Vec<Value> = f.slots.tmps_mut().iter_mut().map(std::mem::take).collect();
        drop(tmps);
    }

    /// Runs the destructors of objects released while `exc` unwinds the
    /// stack (`zend_objects_destroy_object` with an exception in flight):
    /// an exception a destructor throws gets `exc` as its previous one and
    /// continues the unwinding in its place.
    fn destruct_while_unwinding(
        &mut self,
        exc: php_runtime::Obj,
    ) -> Result<php_runtime::Obj, Throw> {
        if !object::has_pending_destructors() {
            if crate::gc::wants_run() {
                return self.collect_while_unwinding(exc);
            }
            return Ok(exc);
        }
        let exc = match self.run_pending_destructors() {
            Ok(()) => exc,
            Err(Throw::Exception(new)) if !self.is_executing() => {
                self.destructor_threw_without_frame(new)?;
                exc
            }
            Err(Throw::Exception(new)) => {
                crate::exceptions::chain_previous(&new, &exc);
                new
            }
            Err(t) => return Err(t),
        };
        if crate::gc::wants_run() {
            return self.collect_while_unwinding(exc);
        }
        Ok(exc)
    }

    /// The values released while `exc` unwinds filled the root buffer
    /// (`gc_possible_root_when_full` inside `i_free_compiled_variables`):
    /// the collection runs now, before a handler is found. An exception
    /// thrown by a garbage destructor gets `exc` as its previous one and
    /// continues the unwinding in its place (`zend_objects_destroy_object`,
    /// `remember_prev_exception` in a fiber).
    #[cold]
    #[inline(never)]
    fn collect_while_unwinding(
        &mut self,
        exc: php_runtime::Obj,
    ) -> Result<php_runtime::Obj, Throw> {
        match self.gc_safe_point() {
            Ok(()) => Ok(exc),
            Err(Throw::Exception(new)) => {
                crate::exceptions::chain_previous(&new, &exc);
                Ok(new)
            }
            Err(t) => Err(t),
        }
    }

    /// A destructor run while an exception leaves the outermost frame
    /// (`zend_leave_helper` makes the caller, here none, current before
    /// freeing the compiled variables) threw: `zend_call_function` with no
    /// `EG(current_execute_data)` reports it at once
    /// (`zend_throw_exception_internal`: the user exception handler, else
    /// the uncaught fatal and a bailout), without chaining it to the
    /// exception in flight. `Ok` (handled by the user handler) keeps that
    /// one unwinding (`zend_objects_destroy_object` restores it).
    #[cold]
    #[inline(never)]
    fn destructor_threw_without_frame(&mut self, new: php_runtime::Obj) -> VmResult<()> {
        if let Err(t) = self.uncaught_exception(new) {
            object::set_destructors_enabled(false);
            return Err(t);
        }
        Ok(())
    }

    /// A destructor run during unwinding exited or bailed out: the frames
    /// of this execution are abandoned.
    #[cold]
    #[inline(never)]
    fn abandon_unwinding(&mut self, t: Throw, base: usize) -> Throw {
        self.observer_unwind(base, Some(&t));
        self.frames.truncate(base);
        t
    }

    /// The four checks of [`Vm::safe_point_work`]; `defers` is whether
    /// the instruction just run [defers](defers_oom) a pending OOM.
    pub(crate) fn safe_point_checks(&mut self, defers: bool) -> VmResult<()> {
        if crate::interrupt::take_trace_fatal() {
            std::hint::cold_path();
            return Err(Throw::Fatal);
        }
        if object::has_pending_destructors() {
            self.run_pending_destructors()?;
        }
        // Root buffer reached the threshold (`gc_possible_root_when_full`).
        if crate::gc::wants_run() {
            self.gc_safe_point()?;
        }
        // Delayed memory_limit violation (`zend_mm_delayed_error`).
        if php_memlimit::is_pending() {
            self.poll_pending_oom(defers)?;
        }
        self.check_interrupt()
    }

    /// `zend_is_true`.
    pub(crate) fn to_bool(&mut self, v: &Value) -> VmResult<bool> {
        match v.kind() {
            Kind::Bool(b) => Ok(*b),
            Kind::Int(i) => Ok(*i != 0),
            Kind::Undef | Kind::Null => Ok(false),
            _ => v.to_bool(self).map_err(|e| self.rt_throw(e)),
        }
    }

    /// `zval_get_string`.
    pub(crate) fn to_zstr(&mut self, v: &Value) -> VmResult<ZStr> {
        match v.kind() {
            Kind::Str(s) => Ok(s.clone()),
            _ => v.to_zstr(self).map_err(|e| self.rt_throw(e)),
        }
    }

    /// `zval_get_long`.
    pub(crate) fn to_long(&mut self, v: &Value) -> VmResult<i64> {
        match v.kind() {
            Kind::Int(i) => Ok(*i),
            _ => v.to_long(self).map_err(|e| self.rt_throw(e)),
        }
    }

    /// `zval_get_double`.
    pub(crate) fn to_double(&mut self, v: &Value) -> VmResult<f64> {
        match v.kind() {
            Kind::Float(f) => Ok(*f),
            _ => v.to_double(self).map_err(|e| self.rt_throw(e)),
        }
    }

    pub(crate) fn cast(&mut self, kind: CastKind, raw: Value) -> VmResult<Value> {
        let (x, reference) = match raw.try_into_ref() {
            Ok(r) => (r.get(), Some(r)),
            Err(other) => (other, None),
        };
        Ok(match kind {
            CastKind::Int => Value::Int(self.to_long(&x)?),
            CastKind::Float => Value::Float(self.to_double(&x)?),
            // A string is its own cast (`zval_get_string` adds a reference);
            // the rope compiler emits this for `"$str"`.
            CastKind::String => match x.kind() {
                Kind::Str(_) => x,
                _ => Value::Str(self.to_zstr(&x)?),
            },
            CastKind::Bool => Value::Bool(self.to_bool(&x)?),
            CastKind::Null => Value::Null,
            CastKind::Array => match x.kind() {
                Kind::Array(_) => x,
                Kind::Object(o) => Value::Array(self.object_to_array(o)?),
                Kind::Undef | Kind::Null => Value::Array(ZArray::new()),
                _ => {
                    let other = x;
                    let other = if matches!(other.kind(), Kind::Float(f) if f.is_nan()) {
                        let held = reference.map(Value::Reference);
                        self.warning("unexpected NAN value was coerced to array")?;
                        // Zend wraps the value after the callback, without re-dispatching.
                        match held.and_then(|h| h.try_into_ref().ok()) {
                            Some(r) => r.get(),
                            _ => other,
                        }
                    } else {
                        other
                    };
                    Value::Array(ZArray::from_values([other]))
                }
            },
            CastKind::Object => match x.kind() {
                Kind::Object(_) => x,
                Kind::Array(a) => self.array_to_object(a)?,
                Kind::Undef | Kind::Null => self.create_std_object_vm()?,
                _ => {
                    let other = x;
                    let o = self.create_std_object_vm()?;
                    let other = if matches!(other.kind(), Kind::Float(f) if f.is_nan()) {
                        let held = reference.map(Value::Reference);
                        self.warning("unexpected NAN value was coerced to object")?;
                        match held.and_then(|h| h.try_into_ref().ok()) {
                            Some(r) => r.get(),
                            _ => other,
                        }
                    } else {
                        other
                    };
                    if let Some(obj) = o.as_object() {
                        self.write_dynamic_prop(obj, ZStr::from("scalar"), other);
                    }
                    o
                }
            },
        })
    }

    /// `ZEND_THROW` + `zend_throw_exception_object`.
    pub(crate) fn op_throw(&mut self, v: Value) -> Throw {
        match v.into_owned() {
            Owned::Object(o) if self.instance_of(&o, b"throwable") => Throw::Exception(o),
            Owned::Object(_) => self.make_throw(
                "Error",
                "Cannot throw objects that do not implement Throwable",
            ),
            _ => self.make_throw("Error", "Can only throw objects"),
        }
    }

    /// Runs the destructors of objects released since the last check.
    pub(crate) fn run_pending_destructors(&mut self) -> VmResult<()> {
        loop {
            let mut pending = object::take_pending_destructors();
            if pending.is_empty() {
                object::return_pending_buffer(pending);
                return Ok(());
            }
            // `zend_objects_destroy_object`: a destructor runs with the
            // pending exception set aside; a new exception gets the pending
            // one as its innermost `previous`.
            let mut pending_err: Option<Throw> = None;
            for o in pending.drain(..) {
                if let Err(e) = self.call_destructor(&o) {
                    pending_err = Some(match (pending_err.take(), e) {
                        (Some(Throw::Exception(old)), Throw::Exception(new)) => {
                            crate::exceptions::chain_previous(&new, &old);
                            Throw::Exception(new)
                        }
                        (Some(old), Throw::Exception(_)) => old,
                        (_, e) => e,
                    });
                }
                // Freed here unless the destructor stored it somewhere;
                // either way the handles of the objects whose release
                // queued it are free now.
                let h = o.handle();
                drop(o);
                object::release_deferred_handles(h);
            }
            object::return_pending_buffer(pending);
            if let Some(e) = pending_err {
                return Err(e);
            }
        }
    }

    /// Calls `__destruct` on an object.
    pub(crate) fn call_destructor(&mut self, o: &php_runtime::Obj) -> VmResult<()> {
        let cls = object::class_of(o).clone();
        let Some(m) = cls.magic.destruct.clone() else {
            // Native destructor hook without a `__destruct` method.
            if let Some(f) = cls.hooks.as_ref().and_then(|h| h.destruct) {
                return f(self, o);
            }
            return Ok(());
        };
        if m.visibility() != crate::func::flags::PUBLIC && !self.destructor_accessible(&cls, &m)? {
            return Ok(());
        }
        self.call_method(o, &m, Vec::new())?;
        // A native destructor hook also runs after a user `__destruct`
        // (the internal free path of the native parent).
        if let Some(f) = cls.hooks.as_ref().and_then(|h| h.destruct) {
            f(self, o)?;
        }
        Ok(())
    }

    /// The visibility check of `zend_objects_destroy_object` for a
    /// private/protected `__destruct`: while code executes, an inaccessible
    /// destructor throws an `Error`; with nothing executing (request
    /// shutdown) it is skipped with a warning. `Ok(false)` skips the call.
    #[cold]
    fn destructor_accessible(
        &mut self,
        cls: &Rc<crate::class::Class>,
        m: &crate::func::Method,
    ) -> VmResult<bool> {
        let vis = if m.visibility() == crate::func::flags::PRIVATE {
            "private"
        } else {
            "protected"
        };
        if !self.is_executing() {
            self.warning(&format!(
                "Call to {vis} {}::__destruct() from global scope during shutdown ignored",
                cls.name
            ))?;
            return Ok(false);
        }
        let scope = self.scope();
        if self.can_access_method(m, scope.as_ref()) {
            return Ok(true);
        }
        Err(self.make_throw(
            "Error",
            &format!(
                "Call to {vis} {}::__destruct() from {}",
                cls.name,
                scope_display(scope.as_ref())
            ),
        ))
    }

    /// Creates an exception of an internal class and returns the throw.
    pub(crate) fn make_throw(&mut self, class: &str, msg: &str) -> Throw {
        match self.create_exception(class, msg, 0) {
            Ok(o) => Throw::Exception(o),
            Err(t) => t,
        }
    }

    /// Reports an `E_WARNING`.
    #[cold]
    pub(crate) fn warning(&mut self, msg: &str) -> VmResult<()> {
        self.error(i64::from(ErrorLevel::Warning.bits()), msg)
    }

    /// Reports an `E_NOTICE`.
    #[cold]
    pub(crate) fn notice(&mut self, msg: &str) -> VmResult<()> {
        self.error(i64::from(ErrorLevel::Notice.bits()), msg)
    }

    /// Reports an `E_DEPRECATED`.
    #[cold]
    pub(crate) fn deprecated(&mut self, msg: &str) -> VmResult<()> {
        self.error(i64::from(ErrorLevel::Deprecated.bits()), msg)
    }

    /// The current class scope.
    /// Whether the code a builtin was called from is a frame on C's ops
    /// (no old frame of user code runs above them).
    pub(crate) fn caller_on_zend(&self) -> bool {
        !self.current_execute_data.is_null()
            && !self
                .frames
                .iter()
                .skip(self.zend_old_base)
                .any(|f| f.kind() != crate::vm::FrameKind::Builtin)
    }

    /// The scope of a builtin's caller (`zend_get_executed_scope` from the
    /// builtin's own frame): the old frame below it, or the frames on C's
    /// ops.
    pub(crate) fn caller_scope(&self) -> Option<Rc<crate::class::Class>> {
        if let Some(s) = &self.fake_scope {
            return s.clone();
        }
        if self.caller_on_zend() {
            // SAFETY: the chain of live frames on C's ops.
            return unsafe { crate::zend_execute::frame_scope(self, self.current_execute_data) };
        }
        self.frames
            .get(self.frames.len().wrapping_sub(2))
            .and_then(|f| f.scope().cloned())
    }

    /// The called scope of a builtin's caller (`zend_get_called_scope`):
    /// on C's ops its object's class, else its method's class.
    pub(crate) fn caller_called(&self) -> Option<Rc<crate::class::Class>> {
        if self.caller_on_zend() {
            // SAFETY: the chain of live frames on C's ops.
            return unsafe { crate::zend_execute::frame_called(self, self.current_execute_data) };
        }
        self.frames
            .get(self.frames.len().wrapping_sub(2))
            .and_then(|f| f.called().cloned())
    }

    /// `f` run with `EG(fake_scope)` set to `scope` when the innermost
    /// user code is on C's ops; `None` otherwise (the caller then sets the
    /// old frame's scope).
    pub(crate) fn with_zend_fake_scope<T>(
        &mut self,
        scope: Option<Rc<crate::class::Class>>,
        f: impl FnOnce(&mut Vm) -> VmResult<T>,
    ) -> Result<VmResult<T>, impl FnOnce(&mut Vm) -> VmResult<T>> {
        if !self.caller_on_zend() {
            return Err(f);
        }
        let saved = self.fake_scope.replace(scope);
        let r = f(self);
        self.fake_scope = saved;
        Ok(r)
    }

    /// Whether the running builtin was called from code on C's ops.
    #[must_use]
    pub fn caller_is_zend(&self) -> bool {
        self.caller_on_zend()
    }

    /// `zend_get_executed_scope()`: the scope of the innermost user code
    /// (on C's ops or the old ones), `EG(fake_scope)` while set.
    #[must_use]
    pub fn executed_scope(&self) -> Option<Rc<crate::class::Class>> {
        self.scope()
    }

    /// `USED_RET()` of the internal function running when it was called
    /// from code on C's ops: whether the call op's result is used. `None`
    /// when the caller is not C-ops code.
    #[must_use]
    pub fn zend_used_ret(&self) -> Option<bool> {
        let ex = self.current_execute_data;
        if ex.is_null() {
            return None;
        }
        // SAFETY: the chain of live frames on C's ops; a user frame's saved
        // op is its call op.
        unsafe {
            if crate::zend_execute::is_user_code((*ex).func) {
                return None;
            }
            let prev = (*ex).prev_execute_data;
            if prev.is_null() || !crate::zend_execute::is_user_code((*prev).func) {
                return None;
            }
            let op = (*prev).opline.cast::<crate::zend_op::ZendOp>();
            Some((*op).result_type != crate::zend_op::IS_UNUSED)
        }
    }

    /// Whether the running native method was invoked by an explicit PHP call
    /// opcode (`$o->m()`), as opposed to an engine hook (`$o[]`, `count()`,
    /// `foreach`).
    pub fn zend_is_direct_call(&self) -> bool {
        let ex = self.current_execute_data;
        if ex.is_null() {
            return false;
        }
        // SAFETY: the chain of live frames on C's ops; a user frame's saved
        // opline is the op that triggered the call.
        unsafe {
            if crate::zend_execute::is_user_code((*ex).func) {
                return false;
            }
            let prev = (*ex).prev_execute_data;
            if prev.is_null() || !crate::zend_execute::is_user_code((*prev).func) {
                return false;
            }
            let op = (*prev).opline.cast::<crate::zend_op::ZendOp>();
            matches!(
                (*op).opcode,
                crate::zend_op::op::DO_FCALL
                    | crate::zend_op::op::DO_FCALL_BY_NAME
                    | crate::zend_op::op::DO_ICALL
                    | crate::zend_op::op::DO_UCALL
            )
        }
    }

    /// Whether the innermost user code runs on C's ops (no old frame of
    /// user code above where they began).
    pub(crate) fn zend_on_top(&self) -> bool {
        !self.current_execute_data.is_null()
            && !self
                .frames
                .iter()
                .skip(self.zend_old_base)
                .any(|f| f.kind() != crate::vm::FrameKind::Builtin)
    }

    /// `zend_get_called_scope`: the innermost user frame's called scope
    /// (its object's class, or a static call's class), on C's ops when they
    /// run on top.
    pub(crate) fn called_scope(&self) -> Option<Rc<crate::class::Class>> {
        if self.zend_on_top() {
            // SAFETY: the chain of live frames on C's ops.
            return unsafe { crate::zend_execute::frame_called(self, self.current_execute_data) };
        }
        self.frames
            .iter()
            .rev()
            .find(|f| f.kind() != crate::vm::FrameKind::Builtin)
            .and_then(|f| f.called().cloned())
    }

    pub(crate) fn scope(&self) -> Option<Rc<crate::class::Class>> {
        if let Some(s) = &self.fake_scope {
            return s.clone();
        }
        if self.zend_on_top() {
            // The innermost frame of user code on C's ops: its method's
            // class (`EG(current_execute_data)->func->common.scope`).
            // SAFETY: the chain of live frames on C's ops.
            return unsafe { crate::zend_execute::frame_scope(self, self.current_execute_data) };
        }
        self.frames
            .iter()
            .rev()
            .find(|f| f.kind() != crate::vm::FrameKind::Builtin)
            .and_then(|f| f.scope().cloned())
    }

    /// Borrowed raw pointer to the current class scope (`EG(fake_scope)` or
    /// `EX(func)->common.scope`) without `Rc` refcount traffic.
    pub(crate) fn scope_ptr(&self) -> Option<*const crate::class::Class> {
        if let Some(s) = &self.fake_scope {
            return s.as_ref().map(Rc::as_ptr);
        }
        if self.zend_on_top() {
            // SAFETY: the chain of live frames on C's ops.
            return unsafe {
                crate::zend_execute::frame_scope_ptr(self, self.current_execute_data)
            };
        }
        self.frames
            .iter()
            .rev()
            .find(|f| f.kind() != crate::vm::FrameKind::Builtin)
            .and_then(|f| f.scope().map(Rc::as_ptr))
    }
}

/// How a key is used (affects error messages).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum KeyCtx {
    /// Array literal.
    Literal,
    /// Read access.
    Read,
    /// Write access.
    Write,
    /// isset/empty.
    Isset,
    /// unset.
    Unset,
}

/// `E_FATAL_ERRORS` (`Zend/zend_errors.h`): `E_ERROR | E_CORE_ERROR |
/// E_COMPILE_ERROR | E_USER_ERROR | E_RECOVERABLE_ERROR | E_PARSE`.
pub(crate) const E_FATAL_ERRORS: i64 = 1 | 16 | 64 | 256 | 4096 | 4;

/// `E_HAS_ONLY_FATAL_ERRORS(mask)` (`Zend/zend_errors.h`).
pub(crate) const fn has_only_fatal_errors(mask: i64) -> bool {
    mask & !E_FATAL_ERRORS == 0
}

/// The mask after leaving an `@` whose saved mask is `old`
/// (`ZEND_END_SILENCE` / `ZEND_LIVE_SILENCE` cleanup): restored only when the
/// silenced expression did not set a non-silenced mask of its own.
pub(crate) const fn silence_restore(current: i64, old: i64) -> i64 {
    if has_only_fatal_errors(current) && !has_only_fatal_errors(old) {
        old
    } else {
        current
    }
}

/// "scope X" / "global scope" for messages.
pub(crate) fn scope_display(scope: Option<&Rc<crate::class::Class>>) -> String {
    match scope {
        Some(c) => format!("scope {}", c.name.to_string_lossy()),
        None => "global scope".to_string(),
    }
}

/// "Undefined variable $x" — or "Undefined global variable $x" for the
/// auto-globals, which php-src fetches with `ZEND_FETCH_GLOBAL_LOCK`.
pub(crate) fn undefined_var_msg(name: &impl std::fmt::Display) -> String {
    let n = name.to_string();
    let global = matches!(
        n.as_str(),
        "_GET" | "_POST" | "_COOKIE" | "_SERVER" | "_ENV" | "_REQUEST" | "_FILES" | "_SESSION"
    );
    format!(
        "Undefined {}variable ${n}",
        if global { "global " } else { "" }
    )
}

thread_local! {
    /// Where the pending `memory_limit` violation was first seen
    /// (`EG(delayed_oom).filename`/`lineno`, recorded by
    /// `zend_mm_delayed_verror` at allocation time): the fatal is reported
    /// there even when it is raised at a later interrupt point.
    static OOM_SITE: std::cell::RefCell<Option<(ZStr, u32)>> =
        const { std::cell::RefCell::new(None) };

    /// The address of the running [`Vm`]'s `current_execute_data`
    /// (`EG(current_execute_data)`), for the allocator's hooks, which have
    /// no `Vm`: null unless an [`Executing`] is alive.
    static CURRENT_EXECUTE_DATA: std::cell::Cell<*const *mut crate::vm_stack::ExecuteData> =
        const { std::cell::Cell::new(std::ptr::null()) };
}

/// While alive, [`allocation_site`] finds the code the VM runs.
pub(crate) struct Executing(*const *mut crate::vm_stack::ExecuteData);

impl Executing {
    /// # Safety
    /// `vm` must stay where it is while the guard is alive.
    pub(crate) unsafe fn enter(vm: *const Vm) -> Executing {
        // SAFETY: a field of the caller's live `Vm`.
        let at = unsafe { &raw const (*vm).current_execute_data };
        Executing(CURRENT_EXECUTE_DATA.replace(at))
    }
}

impl Drop for Executing {
    fn drop(&mut self) {
        CURRENT_EXECUTE_DATA.set(self.0);
    }
}

/// `zend_get_executed_filename_ex()` and `zend_get_executed_lineno()` from
/// within the allocator: the innermost user code's file and the line of
/// the op it saved last. `None` when no code runs. Allocates nothing.
pub(crate) fn allocation_site() -> Option<(ZStr, u32)> {
    let at = CURRENT_EXECUTE_DATA.get();
    if at.is_null() {
        return None;
    }
    // SAFETY: the `Vm` of the live `Executing` (this thread's, up the
    // stack); read as memory, since code up the stack borrows the `Vm`.
    // The frames from there are live, `func` and `opline` of a user frame
    // its op array and one of its ops.
    unsafe {
        let mut ex = at.read_volatile();
        while !ex.is_null() && !crate::zend_execute::is_user_code((*ex).func) {
            ex = (*ex).prev_execute_data;
        }
        if ex.is_null() || (*ex).opline.is_null() {
            return None;
        }
        let oa: &crate::zend_execute::OpArray = &*(*ex).func.cast();
        let op: &crate::zend_op::ZendOp = &*(*ex).opline.cast();
        Some((oa.filename.clone(), op.lineno))
    }
}

/// Remembers where the `memory_limit` violation recorded just now happened
/// (`zend_mm_delayed_verror`): the pending hook, within the allocator.
pub(crate) fn note_oom_site() {
    let Some(site) = allocation_site() else {
        return;
    };
    let _ = OOM_SITE.try_with(|s| {
        if let Ok(mut s) = s.try_borrow_mut() {
            s.get_or_insert(site);
        }
    });
}

impl Vm {
    /// The per-instruction check of a pending `memory_limit` violation:
    /// raises it unless the instruction just run [defers](defers_oom) it (`defers`), in which case only
    /// the location is remembered.
    #[cold]
    #[inline(never)]
    pub(crate) fn poll_pending_oom(&mut self, defers: bool) -> VmResult<()> {
        if defers {
            if OOM_SITE.with(|s| s.borrow().is_none()) {
                let site = self.current_location();
                OOM_SITE.with(|s| *s.borrow_mut() = Some(site));
            }
            return Ok(());
        }
        self.raise_pending_oom()
    }

    /// Raises a recorded `memory_limit` violation as PHP's fatal error
    /// (`zend_handle_delayed_oom`), at the location it was first seen.
    #[cold]
    pub(crate) fn raise_pending_oom(&mut self) -> VmResult<()> {
        let site = OOM_SITE.with(|s| s.borrow_mut().take());
        if let Some(over) = php_memlimit::take() {
            let (file, line) = site.unwrap_or_else(|| self.current_location());
            // `php_error_cb` (main/main.c) while the memory-limit error is
            // reported: the output buffers are discarded, unless a handler
            // is running, so the message reaches the SAPI and the buffered
            // output is neither printed nor copied again.
            // (`error_at_bytes` discards them, after the error hook.)
            self.reporting_oom = true;
            let r = self.error_at(crate::errors::level::ERROR, &over.to_string(), &file, line);
            self.reporting_oom = false;
            self.trampoline_entry = None;
            self.oom_unwinds = r.is_err() && self.is_executing();
            r?;
        }
        Ok(())
    }

    /// Whether a builtin running now was called by a script's code.
    pub(crate) fn script_is_running(&self) -> bool {
        self.executor_active && (self.frames.len() >= 2 || !self.current_execute_data.is_null())
    }

    /// Raises the `memory_limit` violation a builtin's reservation
    /// (`php_memlimit::try_reserve`) just recorded, as the VM raises one it
    /// polls (`zend_handle_delayed_oom` at the call's interrupt check): the
    /// trace stops after the innermost frame, the builtin's. Always an
    /// error; a plain fatal error with `message` if nothing was pending.
    pub fn raise_memory_limit(&mut self, message: &str) -> Throw {
        if !self.script_is_running() || !php_memlimit::is_pending() {
            // Outside a script (no frame below the native's): reported
            // here, not again.
            let _ = php_memlimit::take();
            return self.fatal(message);
        }
        // Reported; with no script running (request parsing) the error
        // returns, and the request still ends here.
        match self.raise_pending_oom() {
            Err(e) => e,
            Ok(()) => Throw::Fatal,
        }
    }

    /// Forgets a pending violation and its location (start of request
    /// shutdown: `EG(delayed_oom).state = ZEND_OOM_STATE_NONE`).
    pub(crate) fn clear_pending_oom() {
        php_memlimit::clear();
        OOM_SITE.with(|s| *s.borrow_mut() = None);
    }
}

/// `ZEND_HAS_OOM()`: a delayed `memory_limit` fatal is pending. Builtins
/// that loop over script-sized input check it to stop early (the VM raises
/// the fatal right after the call returns).
#[must_use]
#[inline]
pub fn oom_pending() -> bool {
    php_memlimit::is_pending()
}

/// A fallible allocation of `bytes` (`safe_femalloc(..., fallible)`):
/// `false` when it would exceed `memory_limit`, in which case the violation
/// is recorded and the caller returns without allocating (`RETURN_OOM()`).
#[must_use]
pub fn try_reserve_memory(bytes: usize) -> bool {
    php_memlimit::try_reserve(bytes).is_ok()
}

thread_local! {
    /// The calling thread's stack as `(high, size)`, when its host already
    /// knows it ([`set_thread_stack_hint`]).
    static THREAD_STACK_HINT: std::cell::Cell<Option<(usize, usize)>> =
        const { std::cell::Cell::new(None) };
}

/// Tells the VM the bounds of the calling thread's stack, `high` being the
/// end of the mapping and `size` what `pthread_getattr_np` would report, so
/// the first stack check does not probe them (`pthread_getattr_np` reads and
/// parses `/proc/self/maps`: about 0.3 M instructions). Only for a host that
/// has just read the stack mapping itself.
pub fn set_thread_stack_hint(high: usize, size: usize) {
    THREAD_STACK_HINT.with(|c| c.set(Some((high, size))));
}

/// `zend_call_stack_get_linux` (`Zend/zend_call_stack.c`): returns the
/// current OS thread's `(stack_base_high_addr, stack_size)` via
/// `pthread_getattr_np` + `pthread_attr_getstack` (clamped by
/// `RLIMIT_STACK` when smaller).
#[cfg(target_os = "linux")]
fn os_thread_stack() -> Option<(usize, usize)> {
    if let Some(known) = THREAD_STACK_HINT.with(std::cell::Cell::get) {
        return Some(known);
    }
    // SAFETY: POSIX pthread_getattr_np / pthread_attr_getstack / getrlimit
    // read the current thread's stack bounds into stack-local out-params.
    unsafe {
        let mut attr: libc::pthread_attr_t = std::mem::zeroed();
        if libc::pthread_getattr_np(libc::pthread_self(), &raw mut attr) != 0 {
            return None;
        }
        let mut addr: *mut libc::c_void = std::ptr::null_mut();
        let mut size: libc::size_t = 0;
        let rc = libc::pthread_attr_getstack(&raw const attr, &raw mut addr, &raw mut size);
        libc::pthread_attr_destroy(&raw mut attr);
        if rc != 0 || addr.is_null() || size == 0 {
            return None;
        }
        let mut rlim: libc::rlimit = std::mem::zeroed();
        if libc::getrlimit(libc::RLIMIT_STACK, &raw mut rlim) == 0
            && rlim.rlim_cur != libc::RLIM_INFINITY
            && rlim.rlim_cur > 0
        {
            let rlim_sz = usize::try_from(rlim.rlim_cur).unwrap_or(usize::MAX);
            if rlim_sz < size {
                size = rlim_sz;
            }
        }
        let high = (addr as usize).saturating_add(size);
        Some((high, size))
    }
}

#[cfg(not(target_os = "linux"))]
fn os_thread_stack() -> Option<(usize, usize)> {
    None
}

impl Vm {
    /// Default `zend.reserved_stack_size` when configured as 0
    /// (`OnUpdateReservedStackSize`: `ZEND_ALLOCA_MAX_SIZE + 16K`).
    pub(crate) const DEFAULT_RESERVED_STACK: usize = 48 << 10;

    /// The OS thread's stack bounds, cached after the first
    /// [`os_thread_stack`] call: `pthread_getattr_np` reads
    /// `/proc/self/maps` (~20 syscalls, ~100us) and the bounds of the
    /// thread the VM runs on never change.
    pub(crate) fn cached_os_thread_stack(&self) -> Option<(usize, usize)> {
        if let Some(t) = self.os_thread_stack.get() {
            Some(t)
        } else {
            let t = os_thread_stack();
            self.os_thread_stack.set(t);
            t
        }
    }

    /// Usable call stack budget in bytes (`zend.max_allowed_stack_size -
    /// zend.reserved_stack_size`), or `None` when `zend.max_allowed_stack_size`
    /// is negative (`-1`, unlimited). Matches `Zend/zend_call_stack.c`.
    #[must_use]
    pub fn call_stack_usable_size(&self) -> Option<usize> {
        let (max, reserved) = self.stack_size_inis();
        if max < 0 {
            std::hint::cold_path();
            return None;
        }
        let reserved = match reserved {
            r if r <= 0 => Self::DEFAULT_RESERVED_STACK,
            r => usize::try_from(r).unwrap_or(usize::MAX),
        };
        let stack_size = if max == 0 {
            self.cached_os_thread_stack()
                .map_or(self.native_stack_size.max(8 << 20), |(_, sz)| sz)
        } else {
            usize::try_from(max).unwrap_or(usize::MAX)
        };
        Some(stack_size.saturating_sub(reserved))
    }

    /// Whether the native stack used since the first execution exceeds the
    /// usable budget (`zend.max_allowed_stack_size` minus
    /// `zend.reserved_stack_size`, or the thread's stack minus a safety
    /// margin for the interpreter's own frames).
    /// Extensions may use this check without raising the VM's stack error.
    #[inline]
    pub fn native_stack_exhausted(&mut self) -> bool {
        let marker = 0u8;
        let here = std::ptr::addr_of!(marker) as usize;
        // The steady state, tested in line (a nested execution per callback
        // call): the base is known and not below this frame, and the
        // budget is worked out for the stack's size.
        if let Some((size, budget)) = self.stack_budget {
            if size == self.native_stack_size
                && self.native_stack_base != 0
                && here <= self.native_stack_base
            {
                return self.native_stack_base - here > budget;
            }
        }
        self.native_stack_exhausted_slow(here)
    }

    /// A read-only [`Vm::native_stack_exhausted`] for a direct (frameless)
    /// call site: `Some(false)` when the cached stack state says the stack
    /// is not exhausted, `Some(true)` when it says it is, and `None` while
    /// the base or the budget is still to be worked out — such a caller must
    /// then take the route that runs the check itself.
    #[inline]
    pub(crate) fn native_stack_exhausted_cached(&self) -> Option<bool> {
        let marker = 0u8;
        let here = std::ptr::addr_of!(marker) as usize;
        let (size, budget) = self.stack_budget?;
        if size != self.native_stack_size
            || self.native_stack_base == 0
            || here > self.native_stack_base
        {
            return None;
        }
        Some(self.native_stack_base - here > budget)
    }

    /// Whether this nested execution is as deep as one that overflowed this
    /// native stack in the request (`Vm::stack_overflow_mark`).
    #[inline(always)]
    #[allow(clippy::inline_always)] // a test per nested execution
    pub(crate) fn past_stack_overflow_mark(&self) -> bool {
        self.stack_overflow_mark
            .is_some_and(|(d, b)| self.depth >= d && b == self.native_stack_base)
    }

    /// [`Vm::native_stack_exhausted`] for `here`, the address of a local of
    /// the caller, when the base or the budget is yet to be worked out.
    #[inline(never)]
    #[cold]
    fn native_stack_exhausted_slow(&mut self, here: usize) -> bool {
        if self.native_stack_base == 0 {
            if let Some((high, sz)) = os_thread_stack() {
                // Only adopt the OS thread stack base when `here` is actually
                // inside the main/OS thread stack (not on a fiber coroutine
                // stack whose address range lies outside it).
                if here <= high && high.saturating_sub(here) <= sz {
                    self.native_stack_base = high;
                    // The default 8 MiB assumes the OS stack: adopt its real
                    // size. An explicit 0 (`set_native_stack_size(0)`, a
                    // thread with no stack to speak of) is not "unset": it
                    // stays 0, so the budget below is 0 and any use of the
                    // native stack exhausts it.
                    if self.native_stack_size == (8 << 20) {
                        self.native_stack_size = sz;
                    }
                } else {
                    self.native_stack_base = here;
                    return false;
                }
            } else {
                self.native_stack_base = here;
                return false;
            }
        } else if here > self.native_stack_base {
            self.native_stack_base = here;
            return false;
        }
        let used = self.native_stack_base - here;
        // The budget depends on the INIs (read once) and the stack's size
        // only: worked out once per size, not at every nested execution.
        let budget = match self.stack_budget {
            Some((size, budget)) if size == self.native_stack_size => budget,
            _ => {
                let budget = self.native_stack_budget();
                self.stack_budget = Some((self.native_stack_size, budget));
                budget
            }
        };
        used > budget
    }

    /// The native stack bytes [`Vm::native_stack_exhausted`] allows
    /// (`usize::MAX` for `zend.max_allowed_stack_size=-1`: no limit).
    #[cold]
    fn native_stack_budget(&mut self) -> usize {
        // Both INIs are INI_SYSTEM: read them once. A reservation of 0 is
        // php-src's default of 48 KiB (`OnUpdateReservedStackSize`:
        // `ZEND_ALLOCA_MAX_SIZE + 16K`).
        let (max, reserved) = if let Some(t) = self.stack_limit_ini {
            t
        } else {
            let reserved = match self.ini.get_long("zend.reserved_stack_size") {
                r if r <= 0 => Self::DEFAULT_RESERVED_STACK,
                r => usize::try_from(r).unwrap_or(usize::MAX),
            };
            let t = (self.ini.get_long("zend.max_allowed_stack_size"), reserved);
            self.stack_limit_ini = Some(t);
            t
        };
        if max < 0 {
            return usize::MAX;
        }
        // The real thread stack must never be smashed, whatever the INI says.
        let hard = self
            .native_stack_size
            .saturating_sub((self.native_stack_size / 8).max(256 << 10));
        let budget = if max > 0 {
            // `zend.max_allowed_stack_size` is sized for php-src's frames;
            // the interpreter's are ~4x larger (same scale as fiber stacks).
            usize::try_from(max)
                .unwrap_or(usize::MAX)
                .saturating_sub(reserved)
                .saturating_mul(crate::fiber::STACK_SCALE)
        } else {
            hard.saturating_sub(reserved)
        };
        budget.min(hard)
    }

    /// Declares the native stack size of the thread running the VM (the
    /// CLI's large VM stack); the default assumes 8 MiB.
    pub fn set_native_stack_size(&mut self, bytes: usize) {
        self.native_stack_size = bytes;
    }
}

/// `cleanup_unfinished_calls` + `ZEND_LIVE_NEW`: the object of a `new`
/// whose constructor call an exception abandons before it was made is
/// never destructed (`zend_object_store_ctor_failed`).
#[cold]
pub(crate) fn ctor_failed_unfinished(calls: &[crate::vm::PendingCall]) {
    for c in calls {
        if c.is_ctor {
            if let Some(t) = &c.this {
                let d = object::data(t);
                d.flags.set(d.flags.get() | object::oflags::DESTRUCTED);
            }
        }
    }
}

impl Vm {}

#[cfg(test)]
mod leave_tests {}
