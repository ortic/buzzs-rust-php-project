// Derived from php-src Zend/zend_observer.c, Zend/zend_observer.h. Similarity metric to original: 11%
//   Copyright © Zend Technologies Ltd., a subsidiary company of Perforce Software, Inc., and Contributors.
//   Authors: Levi Morrison <levim@php.net>, Sammy Kaye Powers <sammyk@php.net>, Bob Weinand <bobwei9@hotmail.com>
// Rust port: Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// SPDX-License-Identifier: BSD-3-Clause
//! Function observers. Notifications run with observation disabled so that
//! callbacks may use the engine without recursively observing themselves.
//!
//! Code on C's ops is observed as C observes it (ref: Zend/zend_observer.c):
//! [`Vm::zend_observer_fcall_begin`] when a function's or a file's frame
//! is entered (the call handlers' `SPEC(OBSERVER)` forms, `zend_execute`,
//! `zend_call_function`), [`Vm::zend_observer_generator_resume`] each time
//! a generator is resumed, [`Vm::zend_observer_fcall_end`] at its return,
//! its yield or when an exception leaves it, and
//! [`Vm::zend_observer_fcall_end_all`] after a bailout.

use crate::fiber::FiberState;
use crate::func::Func;
use crate::opcode::Code;
use crate::vm::{Frame, FrameKind, Throw, Vm};
use php_runtime::{Obj, Value, ZStr};
use std::collections::HashMap;
use std::rc::Rc;

/// Call identity and location, independent of the frame's lifetime.
#[derive(Clone, Debug)]
pub struct ObservedFrame {
    /// Function name, or `None` for file/eval execution.
    pub function: Option<ZStr>,
    /// Declaring class.
    pub scope: Option<ZStr>,
    /// Source file.
    pub filename: Option<ZStr>,
    /// The Zend name of the frame's current opline (`EX(opline)`: the
    /// first one at `begin`, the returning one at `end`) for user code,
    /// when it maps onto a Zend opcode.
    pub opcode: Option<&'static str>,
}

/// A `zend_set_user_opcode_handler()` hook, called with the Zend opcode
/// name before the opcode runs; the opcode then runs as usual
/// (`ZEND_USER_OPCODE_DISPATCH`).
pub type UserOpcodeHandler = fn(&mut Vm, &str);

thread_local! {
    /// `zend_user_opcodes[]`: the opcodes with a user handler (C's table
    /// holds `ZEND_USER_OPCODE` for them), a bit each.
    static USER_OPCODES: std::cell::Cell<[u64; 4]> = const { std::cell::Cell::new([0; 4]) };
}

/// Whether `opcode` has a user handler (`zend_user_opcodes[opcode] ==
/// ZEND_USER_OPCODE`), as `zend_vm_set_opcode_handler` asks it.
pub(crate) fn has_user_opcode_handler(opcode: u8) -> bool {
    USER_OPCODES.with(|u| u.get()[usize::from(opcode >> 6)] >> (opcode & 63) & 1 != 0)
}

/// What the handlers of ops depend on besides the ops
/// ([`crate::zend_execute::set_handlers`]), as a number: ops made ready under
/// another run elsewhere.
pub(crate) fn handler_forms() -> u32 {
    let user = USER_OPCODES.with(std::cell::Cell::get);
    let user = user.iter().fold(0_u64, |n, &u| {
        (n ^ u).wrapping_mul(0x9E37_79B9_7F4A_7C15).rotate_left(29)
    });
    #[allow(clippy::cast_possible_truncation)] // a mix of all bits
    let user = (user >> 32) as u32 & !3;
    user | u32::from(spec_observer()) | u32::from(crate::op_pairs::wanted()) << 1
}

/// No opcode has a user handler (a new VM, whose extensions start up next).
pub(crate) fn clear_user_opcodes() {
    USER_OPCODES.with(|u| u.set([0; 4]));
}

/// A fiber context as the fiber observers see it (`zend_fiber_context`,
/// `Zend/zend_fibers.h`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FiberContext {
    /// Stable identity while the context lives (its address in php-src).
    pub id: usize,
    /// `kind == zend_ce_fiber`: false for the main context.
    pub is_fiber: bool,
    /// `status` at notification time (before the switch updates it).
    pub status: FiberState,
    /// `ZEND_FIBER_FLAG_DESTROYED`.
    pub destroyed: bool,
    /// `ZEND_FIBER_FLAG_THREW`.
    pub threw: bool,
    /// Identity of `fiber->caller` (`None` when it is `NULL`).
    pub caller: Option<usize>,
}

/// Hooks installed during module startup.
#[derive(Clone, Copy, Debug, Default)]
#[allow(clippy::type_complexity)]
pub struct ObserverHooks {
    /// Called once per function or op array; selects begin/end notifications.
    pub init: Option<fn(&mut Vm, &ObservedFrame) -> bool>,
    /// Called before execution, including argument validation.
    pub begin: Option<fn(&mut Vm, &ObservedFrame)>,
    /// Called at return, yield or unwind. An unwind has no return value.
    pub end: Option<fn(&mut Vm, &ObservedFrame, Option<&Value>)>,
    /// Called immediately before a native handler.
    pub internal_enter: Option<fn(&mut Vm, &ObservedFrame)>,
    /// Called immediately after a native handler.
    pub internal_leave: Option<fn(&mut Vm, &ObservedFrame, Option<&Value>)>,
    /// `zend_observer_fiber_init_register`: a fiber context was created.
    pub fiber_init: Option<fn(&mut Vm, &FiberContext)>,
    /// `zend_observer_fiber_switch_register`: called before switching
    /// from the first context to the second.
    pub fiber_switch: Option<fn(&mut Vm, &FiberContext, &FiberContext)>,
    /// `zend_observer_fiber_destroy_register`: a dead fiber context is
    /// being freed.
    pub fiber_destroy: Option<fn(&mut Vm, &FiberContext)>,
    /// `zend_observer_function_declared_register`: a user function was
    /// declared (lowercase name).
    pub function_declared: Option<fn(&mut Vm, &ZStr)>,
    /// `zend_observer_class_linked_register`: a user class was linked
    /// (lowercase name).
    pub class_linked: Option<fn(&mut Vm, &ZStr)>,
}

enum Identity {
    Function(Func),
    File(crate::func::Handle<Code>),
}

impl Identity {
    fn key(&self) -> (u8, usize) {
        match self {
            Self::Function(Func::User(f)) => (0, crate::func::Fun::as_ptr(f) as usize),
            Self::Function(Func::Builtin(f)) => (1, Rc::as_ptr(f) as usize),
            Self::File(code) => (2, crate::func::Handle::as_ptr(code) as usize),
        }
    }
}

/// An observed call that has not ended (one link of
/// `EG(current_observed_frame)`'s chain).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum ObservedCall {
    /// A frame on C's ops.
    Zend(*mut crate::vm_stack::ExecuteData),
    /// A builtin's frame, by its index in the old frames.
    Old(usize),
}

thread_local! {
    /// `ZEND_OBSERVER_ENABLED` for the handlers' choice: an op array built
    /// while it is set gets the `SPEC(OBSERVER)` forms of its call and
    /// return ops.
    static SPEC_OBSERVER: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// `ZEND_OBSERVER_ENABLED`, as `zend_vm_get_opcode_handler` asks it.
pub(crate) fn spec_observer() -> bool {
    SPEC_OBSERVER.with(std::cell::Cell::get)
}

#[derive(Default)]
#[allow(clippy::struct_excessive_bools)] // independent re-entrancy flags
pub(crate) struct ObserverState {
    /// `hooks.is_some()`, as one byte the call path can test cheaply.
    pub(crate) enabled: bool,
    pub(crate) hooks: Option<ObserverHooks>,
    pub(crate) in_hook: bool,
    pub(crate) keep_builtin_frame: bool,
    pub(crate) quiet_builtin: bool,
    /// A class is being linked when its file is compiled, which php-src
    /// does without `zend_observer_class_linked_notify` (an anonymous
    /// class with no parent, interface or trait, `zend_compile_class_decl`).
    pub(crate) quiet_link: bool,
    initialized: HashMap<(u8, usize), (Identity, bool)>,
    /// `EG(current_observed_frame)` and its chain
    /// (`prev_observed_frame`): the observed calls not ended yet, the
    /// innermost last.
    open: Vec<ObservedCall>,
    /// `zend_fiber_context.top_observed_frame`: the chain of each fiber
    /// context that is not running, by its identity.
    fiber_open: HashMap<usize, Vec<ObservedCall>>,
    exception: Option<Obj>,
    /// `exit()` is unwinding: `EG(exception)` is the `UnwindExit` object.
    unwind_exit: bool,
}

impl ObserverState {
    /// The state for the next request: the same hooks, nothing observed yet.
    pub(crate) fn renew(&mut self) {
        self.in_hook = false;
        self.keep_builtin_frame = false;
        self.quiet_builtin = false;
        self.quiet_link = false;
        if !self.initialized.is_empty() {
            if self.initialized.capacity() > 512 {
                self.release_table();
            } else {
                self.initialized.clear();
            }
        }
        self.open.clear();
        self.fiber_open.clear();
        self.exception = None;
        self.unwind_exit = false;
    }

    /// Lets the table of observed functions go as it grew: its entries
    /// are dropped as usual, its buffer outside the request's memory
    /// count (see `observer_begin_top_slow`).
    pub(crate) fn release_table(&mut self) {
        let mut table = std::mem::take(&mut self.initialized);
        table.clear();
        php_memlimit::persistent(|| drop(table));
    }
}

impl ObservedFrame {
    /// `at_end`: the opline is the one just executed (the return).
    fn from_frame(f: &Frame, _at_end: bool) -> Self {
        Self {
            opcode: None,
            function: f.func_ref().as_ref().map(|func| func.name().clone()),
            scope: f
                .func_ref()
                .as_ref()
                .and_then(|_| f.scope().map(|c| c.name.clone())),
            filename: (f.kind() != FrameKind::Builtin).then(|| f.code().filename.clone()),
        }
    }
}

impl Vm {
    /// `zend_set_user_opcode_handler()` (Zend/zend_execute.c): code compiled
    /// from now on runs `handler` before each `opcode` (a Zend opcode name
    /// such as `ZEND_ADD`). Returns false (`FAILURE`), installing nothing,
    /// for `ZEND_USER_OPCODE` itself, the one opcode C refuses, and for a
    /// name that is no opcode.
    pub fn set_user_opcode_handler(&mut self, opcode: &str, handler: UserOpcodeHandler) -> bool {
        // `zend_get_opcode_id`, as `observer_set_user_opcode_handler`
        // finds the opcode of a name.
        let Some(id) = crate::zend_op::zend_get_opcode_id(opcode.as_bytes()) else {
            return false;
        };
        if id == crate::zend_op::op::USER_OPCODE {
            return false;
        }
        let Some(name) = crate::zend_op::zend_get_opcode_name(id) else {
            return false;
        };
        self.user_opcode_handlers.retain(|(n, _)| *n != name);
        self.user_opcode_handlers.push((name, handler));
        // `zend_user_opcodes[opcode] = ZEND_USER_OPCODE`.
        USER_OPCODES.with(|u| {
            let mut bits = u.get();
            bits[usize::from(id >> 6)] |= 1 << (id & 63);
            u.set(bits);
        });
        true
    }

    /// The opcodes [`Self::set_user_opcode_handler`] hooked, for the
    /// compiler.
    pub(crate) fn user_opcodes(&self) -> Vec<&'static str> {
        self.user_opcode_handlers.iter().map(|(n, _)| *n).collect()
    }

    /// Installs the process's observer hooks before request execution.
    pub fn set_observer(&mut self, hooks: ObserverHooks) {
        self.observer = ObserverState {
            enabled: true,
            hooks: Some(hooks),
            ..ObserverState::default()
        };
        SPEC_OBSERVER.with(|s| s.set(true));
        // The JIT refuses to inline calls from now on (an observed call
        // must run the enter/leave hooks, which an inlined call cannot);
        // traces armed with inlined calls disarm through the version
        // bump. (Traces already *running* when the observer arrives
        // finish their current compiled stretch: accepted, the observer
        // is installed before request execution in every real path.)
        crate::func::bump_func_table_version();
    }

    /// `ZEND_OBSERVER_ENABLED`: whether an observer sees calls, so a call
    /// an extension would otherwise skip as unobservable must be made.
    #[must_use]
    pub fn observer_enabled(&self) -> bool {
        self.observer.enabled
    }

    /// Exception currently being reported to an end/leave observer.
    pub fn current_exception(&self) -> Option<Obj> {
        self.observer.exception.clone()
    }

    /// The class of `EG(exception)` while an end/leave observer runs:
    /// the exception's, or `UnwindExit` while `exit()` unwinds.
    pub fn current_exception_class(&self) -> Option<ZStr> {
        match &self.observer.exception {
            Some(e) => Some(e.class_name()),
            None => self.observer.unwind_exit.then(|| ZStr::from("UnwindExit")),
        }
    }

    /// Begin notification for the frame just pushed. Free without observers.
    #[inline]
    pub(crate) fn observer_begin_top(&mut self) {
        if php_runtime::hint::unexpected(self.observer.enabled) {
            self.observer_begin_top_slow();
        }
    }

    #[cold]
    #[inline(never)]
    fn observer_begin_top_slow(&mut self) {
        let Some(hooks) = self.observer.hooks else {
            return;
        };
        if self.observer.in_hook {
            return;
        }
        let Some(frame) = self.frames.last() else {
            return;
        };
        if frame.observer_hidden() || frame.observed() || frame.kind() == FrameKind::ConstExpr {
            return;
        }
        let identity = frame.func_ref().as_ref().map_or_else(
            || Identity::File(crate::func::Handle::clone(frame.code())),
            |f| Identity::Function(f.clone()),
        );
        let key = identity.key();
        let info = ObservedFrame::from_frame(frame, false);
        self.observer.in_hook = true;
        #[allow(clippy::single_match_else)] // the None arm is a multi-line computation
        let selected = match self.observer.initialized.get(&key) {
            Some((_, selected)) => *selected,
            None => {
                let selected = hooks.init.is_some_and(|init| init(self, &info));
                // php-src keeps a function's observer handlers in its
                // run-time cache, which is not the request's memory: the
                // table's growth here is kept out of `memory_get_usage()`
                // too (`unserialize(serialize(...))` left 192 bytes behind
                // with the observer on, which
                // ext/standard/tests/serialize/bug81142.phpt counts).
                php_memlimit::persistent(|| {
                    self.observer.initialized.insert(key, (identity, selected));
                });
                selected
            }
        };
        if selected {
            self.frame_mut().set_observed(true);
            let index = self.frames.len() - 1;
            self.observer.open.push(ObservedCall::Old(index));
            if let Some(begin) = hooks.begin {
                begin(self, &info);
            }
        }
        self.observer.in_hook = false;
    }

    /// The identity [`ObserverState::initialized`] knows the function of
    /// frame `ex` by, and what the hooks are told of the frame. A file's
    /// code has no identity: its op array is initialised each time it
    /// runs (a new run-time cache each time in C).
    ///
    /// # Safety
    /// `ex` is a live frame of user code on C's ops.
    unsafe fn zend_observed_frame(
        &self,
        ex: *mut crate::vm_stack::ExecuteData,
    ) -> (Option<Identity>, ObservedFrame) {
        use crate::zend_execute::OpArray;
        // SAFETY: the caller's; a user frame's `func` is its op array, which
        // names the function it was compiled for.
        unsafe {
            let oa: &OpArray = &*(*ex).func.cast::<OpArray>();
            let is_code = (*ex).call_info() & crate::vm_stack::call_info::CODE != 0;
            let identity = if is_code {
                None
            } else if !oa.statics_of.is_null() {
                crate::func::Fun::increment_strong_count(oa.statics_of);
                Some(Identity::Function(Func::User(crate::func::Fun::from_raw(
                    oa.statics_of,
                ))))
            } else if !oa.closure_data.is_null() {
                Some(Identity::Function((*oa.closure_data).func.clone()))
            } else {
                None
            };
            let opline = (*ex).opline.cast::<crate::zend_op::ZendOp>();
            let info = ObservedFrame {
                function: (!is_code).then(|| oa.function_name.clone()),
                scope: if !is_code && oa.scope_lc.is_some() {
                    crate::zend_execute::frame_scope(self, ex).map(|c| c.name.clone())
                } else {
                    None
                },
                filename: Some(oa.filename.clone()),
                opcode: if opline.is_null() {
                    None
                } else {
                    crate::zend_op::zend_get_opcode_name((*opline).opcode)
                },
            };
            (identity, info)
        }
    }

    /// `zend_observer_fcall_begin`: the frame `ex` of a function or a
    /// file on C's ops was entered. Its function is initialised on its
    /// first call (`zend_observer_fcall_install`: the hooks' `init`); an
    /// observed one joins the chain of open calls and has its `begin`
    /// called. A generator's first call is not observed (its resumes are).
    ///
    /// # Safety
    /// `ex` is a live frame of user code on C's ops, `EX(opline)` its
    /// first op.
    #[cold]
    #[inline(never)]
    pub(crate) unsafe fn zend_observer_fcall_begin(
        &mut self,
        ex: *mut crate::vm_stack::ExecuteData,
    ) {
        // SAFETY: the caller's.
        unsafe {
            let oa = &*(*ex).func.cast::<crate::zend_execute::OpArray>();
            if oa.fn_flags & crate::func::flags::GENERATOR != 0 {
                return;
            }
            // (A constant expression's op array, run as a call here, is no
            // function: C evaluates it without a frame, unobserved.)
            if oa.function_name.is_empty()
                && (*ex).call_info() & crate::vm_stack::call_info::CODE == 0
            {
                return;
            }
            self.zend_observer_begin(ex);
        }
    }

    /// `zend_observer_generator_resume`: [`Self::zend_observer_fcall_begin`]
    /// of a generator's frame about to run again.
    ///
    /// # Safety
    /// `ex` is a generator's frame on C's ops, about to be resumed.
    #[cold]
    #[inline(never)]
    pub(crate) unsafe fn zend_observer_generator_resume(
        &mut self,
        ex: *mut crate::vm_stack::ExecuteData,
    ) {
        // SAFETY: the caller's.
        unsafe { self.zend_observer_begin(ex) }
    }

    /// `zend_observer_fcall_begin_prechecked`.
    unsafe fn zend_observer_begin(&mut self, ex: *mut crate::vm_stack::ExecuteData) {
        let Some(hooks) = self.observer.hooks else {
            return;
        };
        if self.observer.in_hook {
            return;
        }
        // SAFETY: the caller's.
        let (identity, info) = unsafe { self.zend_observed_frame(ex) };
        self.observer.in_hook = true;
        let key = identity.as_ref().map(Identity::key);
        let selected = match key.and_then(|k| self.observer.initialized.get(&k)) {
            Some((_, selected)) => *selected,
            None => {
                let selected = hooks.init.is_some_and(|init| init(self, &info));
                if let (Some(key), Some(identity)) = (key, identity) {
                    // (Kept out of the request's memory count, as the
                    // run-time cache that holds C's handlers is.)
                    php_memlimit::persistent(|| {
                        self.observer.initialized.insert(key, (identity, selected));
                    });
                }
                selected
            }
        };
        if selected {
            self.observer.open.push(ObservedCall::Zend(ex));
            if let Some(begin) = hooks.begin {
                begin(self, &info);
            }
        }
        self.observer.in_hook = false;
    }

    /// `zend_observer_fcall_end`: the frame `ex` returns `retval` (null:
    /// an exception leaves it), if it is the innermost observed call
    /// (`execute_data == EG(current_observed_frame)`): its `end` called,
    /// the chain back at the call before it.
    ///
    /// # Safety
    /// `ex` is a live frame of user code on C's ops; `retval` is null or
    /// points to a live value.
    #[cold]
    #[inline(never)]
    pub(crate) unsafe fn zend_observer_fcall_end(
        &mut self,
        ex: *mut crate::vm_stack::ExecuteData,
        retval: *const Value,
    ) {
        if self.observer.open.last() != Some(&ObservedCall::Zend(ex)) {
            return;
        }
        self.observer.open.pop();
        // SAFETY: the caller's.
        unsafe { self.zend_observer_call_end(ex, retval.as_ref()) };
    }

    /// `call_end_observers` of a frame on C's ops, with `EG(exception)` as
    /// the hooks see it.
    unsafe fn zend_observer_call_end(
        &mut self,
        ex: *mut crate::vm_stack::ExecuteData,
        retval: Option<&Value>,
    ) {
        let Some(end) = self.observer.hooks.and_then(|h| h.end) else {
            return;
        };
        // SAFETY: the caller's.
        let (_, info) = unsafe { self.zend_observed_frame(ex) };
        let saved = self.observer.exception.take();
        self.observer.exception = match &self.eg_exception {
            Some(Throw::Exception(e)) => Some(e.clone()),
            _ => None,
        };
        let saved_exit = std::mem::replace(
            &mut self.observer.unwind_exit,
            matches!(self.eg_exception, Some(Throw::Exit)),
        );
        let in_hook = std::mem::replace(&mut self.observer.in_hook, true);
        end(self, &info, retval);
        self.observer.in_hook = in_hook;
        self.observer.exception = saved;
        self.observer.unwind_exit = saved_exit;
    }

    /// `zend_observer_fcall_end_all`: every observed call still open
    /// (after a bailout) ended without a value, the innermost first, each
    /// with its frame current.
    pub(crate) fn zend_observer_fcall_end_all(&mut self, thrown: Option<&Throw>) {
        if !self.observer.enabled {
            return;
        }
        let original = self.current_execute_data;
        while let Some(call) = self.observer.open.pop() {
            match call {
                ObservedCall::Zend(ex) => {
                    self.current_execute_data = ex;
                    // SAFETY: an open observed call's frame is live: a
                    // bailout frees no frame.
                    unsafe { self.zend_observer_call_end(ex, None) };
                }
                ObservedCall::Old(index) => self.observer_end_frame_slow(index, None, thrown),
            }
        }
        self.current_execute_data = original;
    }

    /// End notification for frame `index`. Free without observers.
    #[inline]
    pub(crate) fn observer_end_frame(
        &mut self,
        index: usize,
        retval: Option<&Value>,
        thrown: Option<&Throw>,
    ) {
        if php_runtime::hint::unexpected(self.observer.enabled) {
            self.observer_end_frame_slow(index, retval, thrown);
        }
    }

    #[cold]
    #[inline(never)]
    fn observer_end_frame_slow(
        &mut self,
        index: usize,
        retval: Option<&Value>,
        thrown: Option<&Throw>,
    ) {
        let Some(frame) = self.frames.get_mut(index) else {
            return;
        };
        let observed = frame.observed();
        frame.set_observed(false);
        if !observed {
            return;
        }
        let info = ObservedFrame::from_frame(frame, true);
        if let Some(at) = self
            .observer
            .open
            .iter()
            .rposition(|c| *c == ObservedCall::Old(index))
        {
            self.observer.open.truncate(at);
        }
        let Some(end) = self.observer.hooks.and_then(|h| h.end) else {
            return;
        };
        let saved = self.observer.exception.take();
        self.observer.exception = match thrown {
            Some(Throw::Exception(e)) => Some(e.clone()),
            _ => None,
        };
        let saved_exit = std::mem::replace(
            &mut self.observer.unwind_exit,
            matches!(thrown, Some(Throw::Exit)),
        );
        let in_hook = std::mem::replace(&mut self.observer.in_hook, true);
        end(self, &info, retval);
        self.observer.in_hook = in_hook;
        self.observer.exception = saved;
        self.observer.unwind_exit = saved_exit;
    }

    /// End notifications for every frame above `base` (outermost last).
    #[inline]
    pub(crate) fn observer_unwind(&mut self, base: usize, thrown: Option<&Throw>) {
        if php_runtime::hint::unexpected(self.observer.enabled) {
            for index in (base..self.frames.len()).rev() {
                self.observer_end_frame_slow(index, None, thrown);
            }
        }
    }

    /// Internal enter (`result == None`) or leave notification around a
    /// native handler. Free without observers.
    #[inline]
    pub(crate) fn observer_internal(
        &mut self,
        index: usize,
        result: Option<&Result<Value, Throw>>,
    ) {
        if php_runtime::hint::unexpected(self.observer.enabled) {
            self.observer_internal_slow(index, result);
        }
    }

    #[cold]
    #[inline(never)]
    fn observer_internal_slow(&mut self, index: usize, result: Option<&Result<Value, Throw>>) {
        let Some(hooks) = self.observer.hooks.filter(|_| !self.observer.in_hook) else {
            return;
        };
        let Some(frame) = self.frames.get(index).filter(|f| !f.observer_hidden()) else {
            return;
        };
        let info = ObservedFrame::from_frame(frame, false);
        let saved = self.observer.exception.take();
        self.observer.exception = match result {
            Some(Err(Throw::Exception(e))) => Some(e.clone()),
            _ => None,
        };
        let saved_exit = std::mem::replace(
            &mut self.observer.unwind_exit,
            matches!(result, Some(Err(Throw::Exit))),
        );
        self.observer.in_hook = true;
        match result {
            None => {
                if let Some(enter) = hooks.internal_enter {
                    enter(self, &info);
                }
            }
            Some(r) => {
                if let Some(leave) = hooks.internal_leave {
                    leave(self, &info, r.as_ref().ok());
                }
            }
        }
        self.observer.in_hook = false;
        self.observer.exception = saved;
        self.observer.unwind_exit = saved_exit;
    }

    /// `zend_observer_fiber_init_notify` / `zend_observer_fiber_destroy_notify`
    /// (`destroy` selects the latter). Only called while observers are
    /// enabled.
    #[cold]
    pub(crate) fn observer_fiber_lifecycle(&mut self, ctx: &FiberContext, destroy: bool) {
        let Some(hooks) = self.observer.hooks else {
            return;
        };
        let hook = if destroy {
            hooks.fiber_destroy
        } else {
            hooks.fiber_init
        };
        if let Some(hook) = hook {
            let in_hook = std::mem::replace(&mut self.observer.in_hook, true);
            hook(self, ctx);
            self.observer.in_hook = in_hook;
        }
    }

    /// Runs `f` with the declaration observers silenced: opcache installs
    /// preloaded classes into the class table without linking them again,
    /// so `zend_observer_class_linked_notify` never fires for them in a
    /// request (observer_preload.phpt).
    pub(crate) fn without_declared_observer<R>(&mut self, f: impl FnOnce(&mut Self) -> R) -> R {
        let enabled = std::mem::replace(&mut self.observer.enabled, false);
        let r = f(self);
        self.observer.enabled = enabled;
        r
    }

    /// `zend_observer_function_declared_notify` (`class == false`) /
    /// `zend_observer_class_linked_notify`. Free without observers.
    #[inline]
    pub(crate) fn observer_declared(&mut self, lcname: &ZStr, class: bool) {
        if php_runtime::hint::unexpected(self.observer.enabled) {
            self.observer_declared_slow(lcname, class);
        }
    }

    #[cold]
    #[inline(never)]
    fn observer_declared_slow(&mut self, lcname: &ZStr, class: bool) {
        let Some(hooks) = self.observer.hooks else {
            return;
        };
        if class && self.observer.quiet_link {
            return;
        }
        let hook = if class {
            hooks.class_linked
        } else {
            hooks.function_declared
        };
        if let Some(hook) = hook {
            let in_hook = std::mem::replace(&mut self.observer.in_hook, true);
            hook(self, lcname);
            self.observer.in_hook = in_hook;
        }
    }

    /// `zend_observer_fiber_switch_notify`. Only called while observers are
    /// enabled.
    #[cold]
    pub(crate) fn observer_fiber_switch(&mut self, from: &FiberContext, to: &FiberContext) {
        // "fiber is either finished (call will do nothing) or has bailed
        // out".
        if from.status == FiberState::Dead {
            self.zend_observer_fcall_end_all(None);
        }
        if let Some(hook) = self.observer.hooks.and_then(|h| h.fiber_switch) {
            let in_hook = std::mem::replace(&mut self.observer.in_hook, true);
            hook(self, from, to);
            self.observer.in_hook = in_hook;
        }
        // `from->top_observed_frame = EG(current_observed_frame);
        // EG(current_observed_frame) = to->top_observed_frame`.
        let resumed = self.observer.fiber_open.remove(&to.id).unwrap_or_default();
        let suspended = std::mem::replace(&mut self.observer.open, resumed);
        if !suspended.is_empty() {
            self.observer.fiber_open.insert(from.id, suspended);
        }
    }
}
