// Derived from php-src Zend/zend_exceptions.c. Similarity metric to original: 15%
//   Copyright © Zend Technologies Ltd., a subsidiary company of Perforce Software, Inc., and Contributors.
//   Authors: Andi Gutmans <andi@php.net>
//            Marcus Boerger <helly@php.net>
//            Sterling Hughes <sterling@php.net>
//            Zeev Suraski <zeev@php.net>
// Rust port: Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// SPDX-License-Identifier: BSD-3-Clause
//! The `Throwable` hierarchy (`Zend/zend_exceptions.c`) and backtraces
//! (`zend_fetch_debug_backtrace`).

use crate::builtins::classbuilder::ClassBuilder;
use crate::class::{cflags, Class, InternalKind};
use crate::func::{flags, Args, Func};
use crate::object;
use crate::opcode::FetchMode;
use crate::vm::{FrameKind, Throw, Vm, VmResult};
use php_runtime::{ArrayKey, HashTable, Obj, Value, ZArray, ZStr};
use php_runtime::{KeyRef, Kind, Owned};
use std::io::Write as _;
use std::rc::Rc;

const PUB: u32 = flags::PUBLIC;
const PROT: u32 = flags::PROTECTED;
const PRIV: u32 = flags::PRIVATE;

/// `zend_exception_set_previous`: appends `prev` at the end of `exc`'s
/// `previous` chain unless that would create a cycle.
pub(crate) fn chain_previous(exc: &Obj, prev: &Obj) {
    const MAX_DEPTH: usize = 100_000;
    // `zend_exception_set_previous`: the unwind-exit marker (fiber
    // graceful exit) is never chained.
    if Obj::ptr_eq(exc, prev)
        || crate::fiber::is_graceful_exit(exc)
        || crate::fiber::is_graceful_exit(prev)
    {
        return;
    }
    let previous_of = |o: &Obj| match get_base_prop(o, "previous").map(Value::into_owned) {
        Some(Owned::Object(n)) => Some(n),
        _ => None,
    };
    let mut ex = exc.clone();
    for _ in 0..MAX_DEPTH {
        // `ex` already reachable from `prev`: linking would form a cycle.
        let mut ancestor = previous_of(prev);
        let mut depth = 0;
        while let Some(a) = ancestor {
            if Obj::ptr_eq(&a, &ex) || depth > MAX_DEPTH {
                return;
            }
            depth += 1;
            ancestor = previous_of(&a);
        }
        if let Some(Owned::Object(n)) = get_base_prop(&ex, "previous").map(Value::into_owned) {
            if Obj::ptr_eq(&n, prev) {
                return;
            }
            ex = n;
        } else {
            set_base_prop(&ex, "previous", Value::Object(prev.clone()));
            return;
        }
    }
}

/// What goes on when `new` is thrown by code that runs with `old` put aside
/// (`zend_objects_destroy_object()`): an exception with the old one as its
/// previous, `exit()`, or a fatal error in its place.
pub(crate) fn superseded(old: Throw, new: Throw) -> Throw {
    if let (Throw::Exception(old), Throw::Exception(new)) = (&old, &new) {
        chain_previous(new, old);
    }
    if matches!(old, Throw::Fatal) {
        old
    } else {
        new
    }
}

fn base_slot(o: &Obj, name: &str) -> Option<usize> {
    let cls = object::class_of(o);
    // The base class's properties come first, in their declared order
    // (`zend_ce_exception`'s and `zend_ce_error`'s): the usual answer is
    // one comparison away, without the search.
    let at = match name {
        "message" => 0,
        "string" => 1,
        "code" => 2,
        "file" => 3,
        "line" => 4,
        "trace" => 5,
        "previous" => 6,
        _ => usize::MAX,
    };
    if let Some(p) = cls.props.get(at) {
        // (Not redeclared: the property there is the one of the base class,
        // whose names are those above.)
        if matches!(p.class.as_bytes(), b"Exception" | b"Error") {
            debug_assert_eq!(p.name.as_bytes(), name.as_bytes());
            return Some(p.slot as usize);
        }
    }
    cls.props
        .iter()
        .find(|p| {
            p.name.as_bytes() == name.as_bytes()
                && (p.class.as_bytes() == b"Exception"
                    || p.class.as_bytes() == b"Error"
                    || p.class.as_bytes() == b"ErrorException")
        })
        .or_else(|| {
            cls.props
                .iter()
                .find(|p| p.name.as_bytes() == name.as_bytes())
        })
        .map(|p| p.slot as usize)
}

/// Reads a property of the exception base class.
pub(crate) fn get_base_prop(o: &Obj, name: &str) -> Option<Value> {
    let slot = base_slot(o, name)?;
    object::data(o)
        .slots
        .borrow()
        .get(slot)
        .cloned()
        .and_then(Value::into_opt)
        .map(|v| v.deref())
}

/// Writes a property of the exception base class.
pub(crate) fn set_base_prop(o: &Obj, name: &str, v: Value) {
    if let Some(slot) = base_slot(o, name) {
        let d = object::data(o);
        let mut s = d.slots.borrow_mut();
        if slot < s.len() {
            s[slot] = v;
        }
    }
}

impl Vm {
    /// Reads a base exception property.
    #[allow(clippy::unused_self)]
    pub(crate) fn exc_prop(&self, o: &Obj, name: &str) -> Value {
        get_base_prop(o, name).unwrap_or_default()
    }

    /// Writes a base exception property.
    #[allow(clippy::unused_self)]
    pub(crate) fn set_exc_prop(&self, o: &Obj, name: &str, v: Value) {
        set_base_prop(o, name, v);
    }

    /// Creates an exception of an internal (or user) class.
    pub fn create_exception(&mut self, class: &str, msg: &str, code: i64) -> VmResult<Obj> {
        let cls = self
            .find_class(class.as_bytes())
            .or_else(|| self.find_class(b"Error"))
            .expect("Error class");
        let o = self.instantiate_unchecked(&cls)?;
        // (A name in it formatted with `errors::diag`: its bytes again.)
        set_base_prop(
            &o,
            "message",
            Value::Str(ZStr::from(&*crate::errors::undiag(msg))),
        );
        if code != 0 {
            set_base_prop(&o, "code", Value::Int(code));
        }
        Ok(o)
    }

    /// Throws an exception of the given class.
    #[cold]
    pub(crate) fn throw_error(&mut self, class: &str, msg: &str) -> Throw {
        self.make_throw(class, msg)
    }

    /// `EG(filename_override)`/`EG(lineno_override)`: while a constant
    /// expression of a class scope is evaluated (and anything it calls),
    /// the executed location is the expression's declaration.
    pub(crate) fn filename_override(&self) -> Option<(ZStr, u32)> {
        // A constant expression on C's ops sets it itself.
        if let Some(o) = self.zend_override_location() {
            return Some(o);
        }
        // The innermost autoload under way began above this many frames.
        let autoload_at = self.autoloading.last().map(|a| a.depth);
        for (i, f) in self.frames.iter().enumerate().rev() {
            // `zend_lookup_class` clears the override while autoloading:
            // one set before the autoload began is not in effect.
            if autoload_at.is_some_and(|d| i < d)
                || (!self.autoloading.is_empty() && self.is_autoloader_frame(f))
            {
                return None;
            }
            // A bare constant (`ZEND_AST_CONSTANT`) is resolved without
            // `zend_ast_evaluate_ex`, so it sets no override.
            if f.kind() == FrameKind::ConstExpr && f.scope().is_some() {
                return Some((f.code().filename.clone(), f.line()));
            }
        }
        None
    }

    /// `EG(filename_override)` and `EG(lineno_override)` set by a constant
    /// expression on C's ops: its class's file, and the line of the node
    /// being evaluated (the op its innermost frame is at).
    pub(crate) fn zend_override_location(&self) -> Option<(ZStr, u32)> {
        let (file, line) = self.zend_filename_override.as_ref()?;
        // SAFETY: the chain of live frames on C's ops.
        let at =
            unsafe { crate::zend_execute::innermost_const_expr_line(self.current_execute_data) };
        Some((file.clone(), at.unwrap_or(*line)))
    }

    /// Whether a constant expression is being evaluated for
    /// `ReflectionAttribute::newInstance()`: php-src pushes a dummy frame at
    /// the attribute's location there, so the executed location matches
    /// the override and no "[constant expression]" frame is added.
    fn in_attribute_instantiation(&self) -> bool {
        let Some(ce) = self
            .frames
            .iter()
            .rposition(|f| f.kind() == FrameKind::ConstExpr)
        else {
            return false;
        };
        ce > 0 && {
            let caller = &self.frames[ce - 1];
            caller.kind() == FrameKind::Builtin
                && caller
                    .func_ref()
                    .as_ref()
                    .is_some_and(|f| f.name().as_bytes().eq_ignore_ascii_case(b"newInstance"))
                && (*caller.scope_ref())
                    .as_ref()
                    .is_some_and(|s| s.lc_name.as_bytes() == b"reflectionattribute")
        }
    }

    /// Whether frame `f` runs one of the registered autoloaders.
    fn is_autoloader_frame(&self, f: &crate::vm::Frame) -> bool {
        if f.kind() != FrameKind::Function {
            return false;
        }
        let Some(func) = &f.func_ref() else {
            return false;
        };
        let name = func.name().as_bytes();
        self.autoloaders
            .iter()
            .any(|l| match l.callable.deref().into_owned() {
                Owned::Object(o) => {
                    f.closure().as_ref().is_some_and(|c| Obj::ptr_eq(c, &o))
                        || f.this().is_some_and(|t| Obj::ptr_eq(t, &o))
                }
                Owned::Str(s) => {
                    let s = s.as_bytes();
                    let s = s.strip_prefix(b"\\").unwrap_or(s);
                    let method = s.rsplit(|&b| b == b':').next().unwrap_or(s);
                    f.closure().is_none() && method.eq_ignore_ascii_case(name)
                }
                Owned::Array(a) => matches!(
                    a.get(&ArrayKey::Int(1)).map(Value::deref).map(Value::into_owned),
                    Some(Owned::Str(m)) if m.as_bytes().eq_ignore_ascii_case(name)
                ),
                _ => false,
            })
    }

    /// The executing user-code location ignoring the override.
    fn executed_location_raw(&self) -> Option<(ZStr, u32)> {
        if self.zend_on_top() {
            // No user frame of the old ops above C's: the innermost user
            // frame on C's ops (`zend_get_executed_lineno`).
            let mut ex = self.current_execute_data;
            // SAFETY: the chain of live frames on C's ops.
            unsafe {
                while !ex.is_null() {
                    // (A constant expression has no frame in C.)
                    if crate::zend_execute::is_user_code((*ex).func)
                        && !crate::zend_execute::is_const_expr_frame(ex)
                    {
                        return Some(crate::zend_execute::frame_location(ex));
                    }
                    ex = (*ex).prev_execute_data;
                }
            }
        }
        self.old_frames_location(|f| matches!(f.kind(), FrameKind::Builtin | FrameKind::ConstExpr))
    }

    /// Initializes file/line/trace of a new throwable.
    #[allow(clippy::unnecessary_wraps)]
    pub(crate) fn init_throwable(&mut self, o: &Obj) -> VmResult<()> {
        // `zend_get_executed_filename()`: "[no active file]" when no user
        // code is running (`__toString()` of an uncaught exception, an
        // internal function called as a shutdown function).
        let (file, line) = if let Some(o) = self.filename_override() {
            o
        } else if let Some(loc) = self
            .is_executing()
            .then(|| self.executed_location())
            .flatten()
        {
            loc
        } else {
            (ZStr::from("[no active file]"), 0)
        };
        let ignore_args = self.ini.get_bool("zend.exception_ignore_args");
        let trace = self.backtrace(false, ignore_args, false, 0);
        // `ZVAL_STRING(&tmp, zend_get_executed_filename())`: a new string
        // with the script's name, not the script's own.
        set_base_prop(o, "file", Value::Str(ZStr::from(file.as_bytes())));
        set_base_prop(o, "line", Value::Int(i64::from(line)));
        set_base_prop(o, "trace", Value::Array(trace));
        Ok(())
    }

    /// The first old frame above the frames on C's ops whose calls they
    /// do not show themselves: past the old builtin frame of an internal
    /// function called from C's ops (`ZEND_DO_ICALL`, or a frameless call,
    /// whose entry the C-ops walk makes itself), when there is one.
    pub(crate) fn zend_first_old_frame(&self) -> usize {
        let ced = self.current_execute_data;
        // Direct ExecuteData builtin calls (`zend_icall_direct_ex`) push no
        // shadow `Frame` on `self.frames`, so any frame at `zend_old_base`
        // (e.g. a nested call from an interrupt handler) is genuinely above it.
        if !ced.is_null() && ced == self.zend_direct_icall_ex {
            return self.zend_old_base;
        }
        // SAFETY: a live frame on C's ops, its op saved.
        let shown_by_zend = !ced.is_null()
            && unsafe {
                if crate::zend_execute::is_user_code((*ced).func) {
                    let op = (*(*ced).opline.cast::<crate::zend_op::ZendOp>()).opcode;
                    // (`ZEND_COUNT` runs count() without a frame.)
                    op == crate::zend_op::op::COUNT
                        || (crate::zend_op::op::FRAMELESS_ICALL_0
                            ..=crate::zend_op::op::FRAMELESS_ICALL_3)
                            .contains(&op)
                } else {
                    true
                }
            }
            && self
                .frames
                .get(self.zend_old_base)
                .is_some_and(|f| f.kind() == FrameKind::Builtin);
        self.zend_old_base + usize::from(shown_by_zend)
    }

    /// Builds a backtrace array (`zend_fetch_debug_backtrace`).
    #[allow(clippy::too_many_lines)]
    pub(crate) fn backtrace(
        &mut self,
        skip_last: bool,
        ignore_args: bool,
        provide_object: bool,
        limit: usize,
    ) -> ZArray {
        if !self.current_execute_data.is_null() {
            // An internal function called from C's ops (`ZEND_DO_ICALL`, or a
            // frameless call, whose entry the C-ops walk makes itself) has
            // an old builtin frame from its protocol, which the walk on
            // C's ops already shows: past that one, an old frame of user
            // code or of an internal function (one a builtin, or the VM
            // for C-ops code, called) is more recent than C's.
            let first = self.zend_first_old_frame();
            // When an interrupt handler calls `vm.call_function("debug_backtrace", ...)`
            // directly on top of C's ops, the only old frame above `first` is
            // `debug_backtrace` itself; `skip_last` skips that old frame, not
            // the C-ops frame (`usleep`, etc.) underneath it.
            if skip_last
                && first + 1 == self.frames.len()
                && self.frames[first].kind() == FrameKind::Builtin
                && self.frames[first].builtin_name().is_some()
            {
                return crate::zend_execute::fetch_debug_backtrace(
                    self,
                    false,
                    ignore_args,
                    provide_object,
                    limit,
                );
            }
            let old_on_top = (first..self.frames.len()).any(|i| {
                let f = &self.frames[i];
                f.kind() != FrameKind::Builtin || f.builtin_name().is_some()
            });
            if !old_on_top {
                // Frames on C's ops: their `prev_execute_data` chain.
                return crate::zend_execute::fetch_debug_backtrace(
                    self,
                    skip_last,
                    ignore_args,
                    provide_object,
                    limit,
                );
            }
            // Old frames (a magic method, a constant expression) run above
            // the frames on C's ops: theirs first, then on into C's.
            let ex = std::mem::replace(&mut self.current_execute_data, std::ptr::null_mut());
            // The walk goes from the frame above the one C's walk shows into
            // C's.
            self.zend_bridges.push((first, ex));
            let r = self.backtrace(skip_last, ignore_args, provide_object, limit);
            self.zend_bridges.pop();
            self.current_execute_data = ex;
            return r;
        }
        let mut out = HashTable::new();
        let n = self.frames.len();
        if n == 0 {
            return ZArray::new();
        }
        if let (Some(over), Some((file, line))) =
            (self.filename_override(), self.executed_location_raw())
        {
            if (over.0 != file || over.1 != line) && !self.in_attribute_instantiation() {
                let mut entry = HashTable::new();
                entry.insert(ArrayKey::Str(ZStr::from("file")), Value::Str(file));
                entry.insert(
                    ArrayKey::Str(ZStr::from("line")),
                    Value::Int(i64::from(line)),
                );
                entry.insert(
                    ArrayKey::Str(ZStr::from("function")),
                    Value::Str(ZStr::from("[constant expression]")),
                );
                let _ = out.push(Value::Array(ZArray::from_table(entry)));
            }
        }
        let mut idx = n - 1;
        if skip_last {
            if idx == 0 {
                return ZArray::new();
            }
            idx -= 1;
        }
        let mut count = 0;
        let mut include_filename: Option<ZStr> = None;
        loop {
            if limit != 0 && count >= limit {
                break;
            }
            let f = &self.frames[idx];
            if f.kind() == FrameKind::Main
                || (idx == 0 && !matches!(f.kind(), FrameKind::Function | FrameKind::Builtin))
                || crate::fiber::ends_backtrace(f)
            {
                break;
            }
            if f.kind() == FrameKind::ConstExpr
                || (f.kind() == FrameKind::Builtin && f.builtin_name().is_none())
            {
                // A constant expression a frame on C's ops evaluates (a
                // parameter's default): on into those frames.
                if let Some(ex) = self
                    .zend_bridges
                    .iter()
                    .rev()
                    .find(|b| b.0 == idx)
                    .map(|b| b.1)
                {
                    if !ex.is_null() && f.kind() == FrameKind::ConstExpr {
                        let rest = crate::zend_execute::fetch_debug_backtrace_from(
                            self,
                            ex,
                            false,
                            ignore_args,
                            provide_object,
                            if limit == 0 {
                                0
                            } else {
                                limit.saturating_sub(count)
                            },
                        );
                        for (_, v) in rest.iter() {
                            let _ = out.push(v.clone());
                        }
                        break;
                    }
                }
                if idx == 0 {
                    break;
                }
                idx -= 1;
                continue;
            }
            // The calling frame (constant expressions have no frame of
            // their own in php-src). A function called with no caller
            // (exception handler, shutdown function) is a top-level call
            // shown as "[internal function]".
            let prev = (idx > 0).then(|| {
                let mut pidx = idx - 1;
                while pidx > 0
                    && (self.frames[pidx].kind() == FrameKind::ConstExpr
                        || (self.frames[pidx].kind() == FrameKind::Builtin
                            && self.frames[pidx].builtin_name().is_none()))
                {
                    pidx -= 1;
                }
                &self.frames[pidx]
            });
            // `zend_fetch_debug_backtrace`: code an internal function runs
            // directly (`zend_execute`, e.g. zend_test_compile_string()) is a
            // dummy frame, skipped when its caller has no file to preserve.
            if matches!(f.kind(), FrameKind::Include | FrameKind::Eval)
                && prev.is_some_and(|p| p.kind() == FrameKind::Builtin)
            {
                if idx == 0 || self.reporting_oom {
                    break;
                }
                idx -= 1;
                continue;
            }
            // `fake_frame`: a function called by an include/eval op itself
            // (an error handler, a stream wrapper method: a
            // `ZEND_CALL_TOP_FUNCTION`) is followed by the include as a
            // pseudo frame.
            let fake: Option<(ZStr, u32, &'static str)> = None;
            let frame_filename = prev
                .filter(|p| p.kind() != FrameKind::Builtin)
                .map(|p| p.code().filename.clone());
            let mut entry = HashTable::new();
            // File/line of the call site.
            let attr_site = idx
                .checked_sub(1)
                .and_then(|p| self.attribute_call_sites.iter().rev().find(|s| s.0 == p));
            // The first old frame of a call made from C's ops: its call site
            // is the calling frame's op.
            let bridge = self
                .zend_bridges
                .iter()
                .rev()
                .find(|b| b.0 == idx)
                .map(|b| b.1);
            if let Some(ex) = bridge.filter(|ex| {
                // SAFETY: a live frame on C's ops.
                !ex.is_null() && unsafe { crate::zend_execute::is_user_code((**ex).func) }
            }) {
                // SAFETY: a live frame on C's ops, its opline saved.
                let (file, line) = unsafe { crate::zend_execute::frame_location(ex) };
                entry.insert(ArrayKey::Str(ZStr::from("file")), Value::Str(file));
                entry.insert(
                    ArrayKey::Str(ZStr::from("line")),
                    Value::Int(i64::from(line)),
                );
            } else if bridge.is_some() {
                // Called by an internal function: `[internal function]`.
            } else if let Some((_, file, line, _)) = attr_site {
                entry.insert(ArrayKey::Str(ZStr::from("file")), Value::Str(file.clone()));
                entry.insert(
                    ArrayKey::Str(ZStr::from("line")),
                    Value::Int(i64::from(*line)),
                );
            } else if let Some(prev) = prev.filter(|p| {
                // Nor the code-less bottom frame of a `_ZendTestFiber`.
                p.kind() != FrameKind::Builtin
                    && !(p.kind() == FrameKind::Main
                        && crate::func::Handle::ptr_eq(p.code(), &self.empty_code))
            }) {
                entry.insert(
                    ArrayKey::Str(ZStr::from("file")),
                    Value::Str(prev.code().filename.clone()),
                );
                entry.insert(
                    ArrayKey::Str(ZStr::from("line")),
                    Value::Int(i64::from(prev.line())),
                );
            }
            match f.kind() {
                FrameKind::Include | FrameKind::Eval => {
                    let fname = if f.kind() == FrameKind::Eval {
                        "eval"
                    } else {
                        (*f.builtin_name_ref())
                            .as_ref()
                            .map_or("include", |n| match n.as_bytes() {
                                b"require" => "require",
                                b"include_once" => "include_once",
                                b"require_once" => "require_once",
                                _ => "include",
                            })
                    };
                    // `include_filename`: only known once a frame inside the
                    // included file was recorded (zend_fetch_debug_backtrace).
                    if f.kind() == FrameKind::Include && !ignore_args && !out.is_empty() {
                        entry.insert(
                            ArrayKey::Str(ZStr::from("args")),
                            Value::Array(ZArray::from_values([Value::Str(
                                f.code().filename.clone(),
                            )])),
                        );
                    }
                    entry.insert(
                        ArrayKey::Str(ZStr::from("function")),
                        Value::Str(ZStr::from(fname)),
                    );
                    // Move "function" before "args" as PHP does.
                    let mut e2 = HashTable::new();
                    for k in ["file", "line", "function", "args"] {
                        if let Some(v) = entry.get(&ArrayKey::Str(ZStr::from(k))) {
                            e2.insert(ArrayKey::Str(ZStr::from(k)), v.clone());
                        }
                    }
                    entry = e2;
                }
                FrameKind::Main => break,
                _ => {
                    let Some(func) = &f.func_ref() else {
                        if idx == 0 {
                            break;
                        }
                        idx -= 1;
                        continue;
                    };
                    // `__call`/`__callStatic` frames show themselves with
                    // `($name, $args)`, as the trampoline is replaced; one
                    // being entered (`vm.trampoline_entry`) is still the
                    // trampoline, the called name with the arguments as sent.
                    let entering = self.trampoline_entry == Some(idx);
                    let fname = match (f.magic_name_ref(), entering) {
                        (Some(m), true) => m.clone(),
                        _ => func.name().clone(),
                    };
                    entry.insert(ArrayKey::Str(ZStr::from("function")), Value::Str(fname));
                    let scope_name = match func {
                        Func::User(u) if u.is_closure() => f.scope().map(|s| s.name.clone()),
                        _ => f.scope().map(|s| s.name.clone()),
                    };
                    if let Some(this) = f.this_ref() {
                        let cn = scope_name.unwrap_or_else(|| object::class_of(this).name.clone());
                        entry.insert(ArrayKey::Str(ZStr::from("class")), Value::Str(cn));
                        if provide_object {
                            entry.insert(
                                ArrayKey::Str(ZStr::from("object")),
                                Value::Object(this.clone()),
                            );
                        }
                        entry.insert(
                            ArrayKey::Str(ZStr::from("type")),
                            Value::Str(ZStr::from("->")),
                        );
                    } else if let Some(cn) = scope_name {
                        entry.insert(ArrayKey::Str(ZStr::from("class")), Value::Str(cn));
                        entry.insert(
                            ArrayKey::Str(ZStr::from("type")),
                            Value::Str(ZStr::from("::")),
                        );
                    }
                    if !ignore_args {
                        let mut args = self.trace_frame_args(idx);
                        if entering {
                            // `__call($name, $args)`: the packed arguments.
                            if let Some(Owned::Array(sent)) =
                                args.get_int(1).map(Value::deref).map(Value::into_owned)
                            {
                                args = sent;
                            }
                        }
                        entry.insert(ArrayKey::Str(ZStr::from("args")), Value::Array(args));
                    }
                }
            }
            let _ = out.push(Value::Array(ZArray::from_table(entry)));
            count += 1;
            // `skip_frame: if (ZEND_HAS_OOM()) return;`: while the delayed
            // `memory_limit` fatal is reported, the trace stops after the
            // first frame instead of allocating the rest of the stack.
            if self.reporting_oom {
                break;
            }
            if let Some((file, line, name)) = fake.filter(|_| limit == 0 || count < limit) {
                let mut e = HashTable::new();
                e.insert(ArrayKey::Str(ZStr::from("file")), Value::Str(file));
                e.insert(
                    ArrayKey::Str(ZStr::from("line")),
                    Value::Int(i64::from(line)),
                );
                if let (false, false, Some(inc)) = (ignore_args, name == "eval", &include_filename)
                {
                    e.insert(
                        ArrayKey::Str(ZStr::from("args")),
                        Value::Array(ZArray::from_values([Value::Str(inc.clone())])),
                    );
                }
                e.insert(
                    ArrayKey::Str(ZStr::from("function")),
                    Value::Str(ZStr::from(name)),
                );
                let _ = out.push(Value::Array(ZArray::from_table(e)));
                count += 1;
            }
            // `include_filename = filename`.
            include_filename = frame_filename;
            if let Some(ex) = bridge {
                // `fake_frame`: a function the C-ops frame's include op
                // called directly (an error handler) is followed by the
                // include as a pseudo frame.
                // SAFETY: a live frame on C's ops, its op saved.
                let include = unsafe {
                    (!ex.is_null()
                        && crate::zend_execute::is_user_code((*ex).func)
                        && !matches!(
                            self.frames[idx].kind(),
                            FrameKind::Include | FrameKind::Eval
                        ))
                    .then(|| &*(*ex).opline.cast::<crate::zend_op::ZendOp>())
                    .filter(|o| o.opcode == crate::zend_op::op::INCLUDE_OR_EVAL)
                    .map(|o| o.extended_value)
                };
                if let Some(k) = include {
                    let fname = match k {
                        1 => "eval",
                        2 => "include",
                        4 => "include_once",
                        8 => "require",
                        _ => "require_once",
                    };
                    // SAFETY: as above.
                    let (file, line) = unsafe { crate::zend_execute::frame_location(ex) };
                    let mut e = HashTable::new();
                    e.insert(ArrayKey::Str(ZStr::from("file")), Value::Str(file));
                    e.insert(
                        ArrayKey::Str(ZStr::from("line")),
                        Value::Int(i64::from(line)),
                    );
                    e.insert(
                        ArrayKey::Str(ZStr::from("function")),
                        Value::Str(ZStr::from(fname)),
                    );
                    let _ = out.push(Value::Array(ZArray::from_table(e)));
                    count += 1;
                }
                // On into the frames on C's ops that made the call.
                let rest = crate::zend_execute::fetch_debug_backtrace_from(
                    self,
                    ex,
                    false,
                    ignore_args,
                    provide_object,
                    if limit == 0 {
                        0
                    } else {
                        limit.saturating_sub(count)
                    },
                );
                for (_, v) in rest.iter() {
                    let _ = out.push(v.clone());
                }
                break;
            }
            if idx == 0 {
                break;
            }
            idx -= 1;
        }
        ZArray::from_table(out)
    }

    pub(crate) fn frame_args(&self, idx: usize) -> ZArray {
        let mut t = HashTable::new();
        for (k, v, _) in self.frame_arg_list(idx) {
            if k.is_none() {
                let _ = t.push(v);
            }
        }
        ZArray::from_table(t)
    }

    /// The arguments of frame `idx` for a backtrace: `#[\SensitiveParameter]`
    /// values are wrapped in `SensitiveParameterValue` objects.
    /// A `#[\SensitiveParameter]` argument as a backtrace shows it: a
    /// `SensitiveParameterValue` holding it.
    pub(crate) fn sensitive_parameter_value(&mut self, v: Value) -> Value {
        let Some(cls) = self.find_class(b"SensitiveParameterValue") else {
            return v;
        };
        match self.instantiate_unchecked(&cls) {
            Ok(o) => {
                // The private readonly `$value` (slot 0).
                if let Some(slot) = object::data(&o).slots.borrow_mut().first_mut() {
                    *slot = v;
                }
                Value::Object(o)
            }
            Err(_) => Value::Null,
        }
    }

    pub(crate) fn trace_frame_args(&mut self, idx: usize) -> ZArray {
        let list = self.frame_arg_list(idx);
        let sensitive_cls = if list.iter().any(|(_, _, s)| *s) {
            self.find_class(b"SensitiveParameterValue")
        } else {
            None
        };
        let mut t = HashTable::new();
        for (k, v, sensitive) in list {
            let v = match (&sensitive_cls, sensitive) {
                (Some(cls), true) => match self.instantiate_unchecked(cls) {
                    Ok(o) => {
                        // The private readonly `$value` (slot 0).
                        if let Some(slot) = object::data(&o).slots.borrow_mut().first_mut() {
                            *slot = v;
                        }
                        Value::Object(o)
                    }
                    Err(_) => Value::Null,
                },
                _ => v,
            };
            match k {
                Some(k) => {
                    t.insert(ArrayKey::Str(k), v);
                }
                None => {
                    let _ = t.push(v);
                }
            }
        }
        // `debug_backtrace_get_args`: no arguments give the shared empty
        // array (`ZVAL_EMPTY_ARRAY`).
        if t.is_empty() {
            return ZArray::new();
        }
        ZArray::from_table(t)
    }

    /// `debug_backtrace_get_args`: (named key, value, sensitive) triples.
    fn frame_arg_list(&self, idx: usize) -> Vec<(Option<ZStr>, Value, bool)> {
        let f = &self.frames[idx];
        let mut out = Vec::new();
        if f.kind() == FrameKind::Builtin {
            // `#[\SensitiveParameter]` of native signatures.
            let params = f
                .func_ref()
                .as_ref()
                .map(|func| func.params().to_vec())
                .unwrap_or_default();
            for (i, a) in f.args().iter().enumerate() {
                let Some(a) = a.as_opt() else { continue };
                let sensitive = params
                    .get(i)
                    .or_else(|| params.last().filter(|p| p.variadic))
                    .is_some_and(|p| p.sensitive);
                out.push((None, a.deref(), sensitive));
            }
            for (key, value) in f.named() {
                let sensitive = params.last().is_some_and(|p| p.variadic && p.sensitive);
                out.push((Some(key.clone()), value.deref(), sensitive));
            }
            return out;
        }
        let Some(uf) = f.ufunc() else {
            return out;
        };
        let nparams = uf.params.len();
        let passed = f.num_args();
        let cv = |i: usize| f.slots.cvs().get(i).and_then(crate::vm::CvSlot::get_clone);
        for (i, p) in uf.params.iter().enumerate() {
            if p.variadic {
                for a in f.args().iter().skip(i).filter(|v| v.is_def()) {
                    out.push((None, a.deref(), p.sensitive));
                }
                for (key, value) in f.named() {
                    out.push((Some(key.clone()), value.deref(), p.sensitive));
                }
                return out;
            }
            if i >= passed {
                break;
            }
            // Not yet received (RECV pending): the passed value.
            let v = cv(i)
                .or_else(|| f.args().get(i).cloned().and_then(Value::into_opt))
                .map(|v| v.deref())
                .unwrap_or_default();
            out.push((None, v, p.sensitive));
        }
        // Extra args beyond the declared parameters.
        for a in f.args().iter().skip(nparams).filter(|v| v.is_def()) {
            out.push((None, a.deref(), false));
        }
        out
    }

    /// `zend_trace_to_string`.
    pub(crate) fn trace_to_string(&mut self, trace: &ZArray, include_main: bool) -> String {
        crate::errors::diag(&self.trace_to_bytes(trace, include_main))
    }

    /// `zend_trace_to_string`: one line per frame, the names and strings
    /// in it as their bytes.
    pub(crate) fn trace_to_bytes(&mut self, trace: &ZArray, include_main: bool) -> Vec<u8> {
        let maxlen = self.trace_param_max_len();
        // (Room for a line per frame: a path, a class, a method.)
        let mut s = Vec::with_capacity(160 * (trace.len() + 1));
        let mut num = 0;
        for (k, frame) in trace {
            // (No `ZVAL_DEREF`, here or of a frame's elements: a reference
            // is not an array, nor a string.)
            let Kind::Array(fr) = frame.kind() else {
                // `ZEND_HASH_FOREACH_NUM_KEY_VAL`'s `index`, printed
                // unsigned: of a string key, its hash (`zend_string_hash_val`,
                // DJB times 33 with the top bit set).
                let idx = match k.kind() {
                    KeyRef::Int(i) => i.cast_unsigned(),
                    KeyRef::Str(name) => {
                        name.as_bytes().iter().fold(5381u64, |h, &c| {
                            h.wrapping_mul(33).wrapping_add(u64::from(c))
                        }) | 1 << 63
                    }
                };
                let _ = self.warning(&format!("Expected array for frame {idx}"));
                continue;
            };
            self.build_trace_string(&mut s, fr, num, maxlen);
            num += 1;
        }
        if include_main {
            s.push(b'#');
            push_long(&mut s, num);
            s.extend_from_slice(b" {main}");
        }
        s
    }

    /// `EG(exception_string_param_max_len)`.
    fn trace_param_max_len(&self) -> usize {
        usize::try_from(self.ini.get_long("zend.exception_string_param_max_len")).unwrap_or(15)
    }

    /// `build_trace_string`. The frame's elements are picked out in one
    /// walk over it (php-src finds each by its interned key and known
    /// hash; a frame has seven at most), and read where they are.
    fn build_trace_string(&mut self, s: &mut Vec<u8>, fr: &ZArray, num: i64, maxlen: usize) {
        let [mut file, mut line, mut class, mut ty, mut function, mut args] = [const { None }; 6];
        for (k, v) in fr {
            if let KeyRef::Str(name) = k.kind() {
                let slot = match name.as_bytes() {
                    b"file" => &mut file,
                    b"line" => &mut line,
                    b"class" => &mut class,
                    b"type" => &mut ty,
                    b"function" => &mut function,
                    b"args" => &mut args,
                    _ => continue,
                };
                *slot = Some(v);
            }
        }
        s.push(b'#');
        push_long(s, num);
        s.push(b' ');
        match file.map(Value::kind) {
            Some(Kind::Str(file)) => {
                let line = match line.map(Value::kind) {
                    Some(Kind::Int(l)) => *l,
                    Some(_) => {
                        let _ = self.warning("Line is not an int");
                        0
                    }
                    None => 0,
                };
                s.extend_from_slice(file.as_bytes());
                s.push(b'(');
                push_long(s, line);
                s.extend_from_slice(b"): ");
            }
            Some(_) => {
                let _ = self.warning("File name is not a string");
                s.extend_from_slice(b"[unknown file]: ");
            }
            None => s.extend_from_slice(b"[internal function]: "),
        }
        match class.map(Value::kind) {
            Some(Kind::Str(c)) => s.extend_from_slice(display_bytes(c)),
            Some(_) => {
                let _ = self.warning("Value for class is not a string");
                s.extend_from_slice(b"[unknown]");
            }
            None => {}
        }
        for (key, v) in [("type", ty), ("function", function)] {
            match v.map(Value::kind) {
                Some(Kind::Str(t)) => s.extend_from_slice(t.as_bytes()),
                Some(_) => {
                    let _ = self.warning(&format!("Value for {key} is not a string"));
                    s.extend_from_slice(b"[unknown]");
                }
                None => {}
            }
        }
        s.push(b'(');
        match args.map(Value::kind) {
            Some(Kind::Array(args)) => self.trace_args_into(s, args, maxlen),
            Some(_) => {
                let _ = self.warning("args element is not an array");
            }
            None => {}
        }
        s.extend_from_slice(b")\n");
    }

    /// `build_trace_args_list`: a frame's `args` as `a, b, name: c`.
    pub(crate) fn trace_args_list(&mut self, args: &ZArray) -> String {
        let maxlen = self.trace_param_max_len();
        let mut s = Vec::new();
        self.trace_args_into(&mut s, args, maxlen);
        crate::errors::diag(&s)
    }

    /// [`trace_args_list`](Self::trace_args_list) appended to `s`.
    fn trace_args_into(&mut self, s: &mut Vec<u8>, args: &ZArray, maxlen: usize) {
        let mut first = true;
        for (k, a) in args {
            if !first {
                s.extend_from_slice(b", ");
            }
            first = false;
            if let KeyRef::Str(name) = k.kind() {
                s.extend_from_slice(name.as_bytes());
                s.extend_from_slice(b": ");
            }
            self.trace_arg_into(s, peel(a).get(), maxlen);
        }
    }

    pub(crate) fn trace_arg(&mut self, v: &Value) -> String {
        let maxlen = self.trace_param_max_len();
        let mut s = Vec::new();
        self.trace_arg_into(&mut s, v, maxlen);
        crate::errors::diag(&s)
    }

    /// `_build_trace_args`: one argument appended to `s`.
    fn trace_arg_into(&mut self, s: &mut Vec<u8>, v: &Value, maxlen: usize) {
        match v.kind() {
            Kind::Undef | Kind::Null => s.extend_from_slice(b"NULL"),
            Kind::Bool(true) => s.extend_from_slice(b"true"),
            Kind::Bool(false) => s.extend_from_slice(b"false"),
            Kind::Int(i) => push_long(s, *i),
            Kind::Float(f) => {
                let g = php_runtime::float::zend_gcvt(
                    *f,
                    i32::try_from(self.precision).unwrap_or(14).max(1),
                    b'.',
                    b'E',
                );
                s.extend_from_slice(g.as_bytes());
                if f.is_finite() && !g.contains('.') {
                    s.extend_from_slice(b".0");
                }
            }
            Kind::Str(st) => {
                let b = st.as_bytes();
                let n = b.len().min(maxlen);
                s.push(b'\'');
                escape_bytes_into(s, &b[..n]);
                if b.len() > maxlen {
                    s.extend_from_slice(b"...");
                }
                s.push(b'\'');
            }
            Kind::Array(_) => s.extend_from_slice(b"Array"),
            Kind::Object(o) => {
                let cls = object::class_of(o);
                if cls.is_enum() {
                    s.extend_from_slice(cls.name.as_bytes());
                    s.extend_from_slice(b"::");
                    if let Some(case) = self.enum_case_name(o) {
                        s.extend_from_slice(case.as_bytes());
                    }
                    return;
                }
                s.extend_from_slice(b"Object(");
                s.extend_from_slice(display_bytes(&cls.name));
                s.push(b')');
            }
            Kind::Resource(r) => {
                let _ = write!(s, "Resource id #{}", r.handle());
            }
            Kind::Reference(r) => self.trace_arg_into(s, &r.get(), maxlen),
        }
    }

    /// `UnhandledMatchError` for a subject (`zend_match_unhandled_error`).
    #[cold]
    pub(crate) fn match_error(&mut self, v: &Value) -> Throw {
        let v = v.deref();
        let max_len = self.ini.get_long("zend.exception_string_param_max_len");
        let ignore_args = self.ini.get_bool("zend.exception_ignore_args");
        let renderable = match v.kind() {
            Kind::Str(_) => max_len != 0,
            Kind::Object(o) => object::class_of(o).is_enum(),
            Kind::Array(_) | Kind::Resource(_) => false,
            _ => true,
        };
        let desc = if ignore_args || !renderable {
            let ty = match v.kind() {
                Kind::Object(o) => {
                    object::display_name(&object::class_of(o).name).to_string_lossy()
                }
                Kind::Undef | Kind::Null => "null".into(),
                Kind::Bool(_) => "bool".into(),
                Kind::Int(_) => "int".into(),
                Kind::Float(_) => "float".into(),
                Kind::Str(_) => "string".into(),
                Kind::Array(_) => "array".into(),
                Kind::Resource(_) => "resource".into(),
                Kind::Reference(_) => String::new(),
            };
            format!("of type {ty}")
        } else {
            self.trace_arg(&v)
        };
        self.make_throw(
            "UnhandledMatchError",
            &format!("Unhandled match case {desc}"),
        )
    }
}

/// A value read through a reference (`ZVAL_DEREF`): the value where it
/// is, or a copy of what the reference holds.
struct Peeled<'a>(Result<&'a Value, Value>);

impl Peeled<'_> {
    #[inline]
    fn get(&self) -> &Value {
        match &self.0 {
            Ok(v) => v,
            Err(v) => v,
        }
    }
}

#[inline]
fn peel(v: &Value) -> Peeled<'_> {
    match v.kind() {
        Kind::Reference(r) => Peeled(Err(r.get())),
        _ => Peeled(Ok(v)),
    }
}

/// [`object::display_name`]'s bytes, without a handle taken: a class name
/// up to its first NUL (an anonymous class's).
#[inline]
fn display_bytes(name: &ZStr) -> &[u8] {
    let b = name.as_bytes();
    php_stdstr::search::find_byte(b, 0).map_or(b, |p| &b[..p])
}

/// `smart_str_append_long`.
fn push_long(s: &mut Vec<u8>, n: i64) {
    let mut buf = [0u8; php_runtime::string::LONG_MAX_LEN];
    s.extend_from_slice(php_runtime::string::format_long(n, &mut buf));
}

/// `smart_str_append_escaped`, appended to `s`.
pub(crate) fn escape_bytes_into(s: &mut Vec<u8>, b: &[u8]) {
    let plain = |c: u8| (32..=126).contains(&c) && c != b'\\';
    // Most strings have nothing to escape: copied whole.
    if b.iter().all(|&c| plain(c)) {
        s.extend_from_slice(b);
        return;
    }
    for &c in b {
        if plain(c) {
            s.push(c);
        } else {
            s.push(b'\\');
            match c {
                b'\n' => s.push(b'n'),
                b'\r' => s.push(b'r'),
                b'\t' => s.push(b't'),
                0x0c => s.push(b'f'),
                0x0b => s.push(b'v'),
                b'\\' => s.push(b'\\'),
                0x1b => s.push(b'e'),
                _ => {
                    let _ = write!(s, "x{c:02X}");
                }
            }
        }
    }
}

// ----------------------------------------------------------------------
// Methods
// ----------------------------------------------------------------------

/// Whether any property of `o`'s class has hooks (then the base
/// properties must go through the regular property handlers).
fn has_hooked_props(o: &Obj) -> bool {
    // Internal classes declare no hooked properties.
    let cls = object::class_of(o);
    cls.flags & crate::class::cflags::INTERNAL == 0 && cls.props.iter().any(|p| p.hooks.is_some())
}

/// `i_get_exception_base`.
fn exception_base(vm: &Vm, o: &Obj) -> Option<Rc<Class>> {
    if vm.instance_of(o, b"exception") {
        vm.find_class(b"Exception")
    } else {
        vm.find_class(b"Error")
    }
}

/// Runs `f` with the class scope of the innermost user frame replaced by
/// `scope` (`EG(fake_scope)`).
fn with_scope<T>(
    vm: &mut Vm,
    scope: Option<Rc<Class>>,
    f: impl FnOnce(&mut Vm) -> VmResult<T>,
) -> VmResult<T> {
    let f = match vm.with_zend_fake_scope(scope.clone(), f) {
        Ok(r) => return r,
        Err(f) => f,
    };
    let Some(idx) = vm
        .frames
        .iter()
        .rposition(|fr| fr.kind() != FrameKind::Builtin)
    else {
        return f(vm);
    };
    let saved = std::mem::replace(vm.frames[idx].scope_mut(), scope);
    let r = f(vm);
    if let Some(fr) = vm.frames.get_mut(idx) {
        *fr.scope_mut() = saved;
    }
    r
}

/// `GET_PROPERTY`: reads a base property in the exception base scope.
fn read_prop(vm: &mut Vm, o: &Obj, name: &str) -> VmResult<Value> {
    if !has_hooked_props(o) {
        return Ok(get_base_prop(o, name).unwrap_or_default());
    }
    let base = exception_base(vm, o);
    let key = ZStr::from(name);
    with_scope(vm, base, |vm| vm.read_property(o, &key, FetchMode::Is)).map(|v| v.deref())
}

/// `GET_PROPERTY` (not silent): [`read_prop`], but a property that
/// `__wakeup` unset (a `message` or `code` of the wrong type) warns as an
/// undefined property.
fn read_prop_loud(vm: &mut Vm, o: &Obj, name: &str) -> VmResult<Value> {
    if !has_hooked_props(o) {
        // One look-up of the slot: a declared property without a value
        // warns, one the class lacks reads as null.
        let Some(slot) = base_slot(o, name) else {
            return Ok(Value::Null);
        };
        let v = object::data(o)
            .slots
            .borrow()
            .get(slot)
            .cloned()
            .and_then(Value::into_opt)
            .map(|v| v.deref());
        if let Some(v) = v {
            return Ok(v);
        }
        vm.undefined_property_warning(o, &ZStr::from(name))?;
        return Ok(Value::Null);
    }
    read_prop(vm, o, name)
}

/// `zend_update_property_num_checked` (`base_scope` selects the exception
/// base class as scope instead of the object's own class).
fn write_prop(vm: &mut Vm, o: &Obj, name: &str, v: Value, base_scope: bool) -> VmResult<()> {
    if !has_hooked_props(o) {
        set_base_prop(o, name, v);
        return Ok(());
    }
    let scope = if base_scope {
        exception_base(vm, o)
    } else {
        Some(object::class_of(o).clone())
    };
    let key = ZStr::from(name);
    with_scope(vm, scope, |vm| vm.write_property(o, &key, v)).map(|_| ())
}

/// `zend_update_exception_properties`.
fn update_exception_properties(
    vm: &mut Vm,
    o: &Obj,
    a: &Args,
    previous_idx: usize,
) -> VmResult<()> {
    if let Some(m) = a.get(0) {
        write_prop(vm, o, "message", m, false)?;
    }
    if let Some(c) = a.get(1) {
        if c.as_int().is_some_and(|c| c != 0) {
            write_prop(vm, o, "code", c, false)?;
        }
    }
    if let Some(p) = a.get(previous_idx) {
        if !p.is_null() {
            write_prop(vm, o, "previous", p, true)?;
        }
    }
    Ok(())
}

fn exc_construct(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let o = a.this_obj();
    update_exception_properties(vm, &o, a, 2)?;
    Ok(Value::Null)
}

fn error_exception_construct(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let o = a.this_obj();
    update_exception_properties(vm, &o, a, 5)?;
    let severity = a.get(2).unwrap_or(Value::Int(1));
    write_prop(vm, &o, "severity", severity, true)?;
    let filename = a.get(3).filter(|f| !f.is_null());
    let has_file = filename.is_some();
    if let Some(f) = filename {
        write_prop(vm, &o, "file", f, false)?;
    }
    match a.get(4).filter(|l| !l.is_null()) {
        Some(l) => write_prop(vm, &o, "line", l, false)?,
        // A filename without a line resets the line to 0.
        None if has_file => write_prop(vm, &o, "line", Value::Int(0), false)?,
        None => {}
    }
    Ok(Value::Null)
}

/// The base class's `name` property of `o` as its getter returns it
/// when `keep` accepts it, without warnings or conversions: `None` for
/// hooked properties, an unset one or a value the getter converts.
fn quick_prop(o: &Obj, name: &str, keep: fn(&Value) -> bool) -> Option<Value> {
    if has_hooked_props(o) {
        return None;
    }
    let slot = base_slot(o, name)?;
    let v = object::data(o).slots.borrow().get(slot)?.clone();
    let v = v.into_opt()?.deref();
    keep(&v).then_some(v)
}

/// The getters of `Exception` and `Error` a call site answers from the
/// object ([`crate::ext::QuickMethodFn`]).
pub(crate) fn quick_method(class: &[u8], method: &[u8]) -> Option<crate::ext::QuickMethodFn> {
    if !matches!(class, b"Exception" | b"Error") {
        return None;
    }
    Some(match method {
        b"getMessage" => |o| quick_prop(o, "message", Value::is_string),
        b"getCode" => |o| quick_prop(o, "code", |_| true),
        b"getFile" => |o| quick_prop(o, "file", Value::is_string),
        b"getLine" => |o| quick_prop(o, "line", |v| matches!(v.kind(), Kind::Int(_))),
        _ => return None,
    })
}

fn get_message(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let v = read_prop_loud(vm, &a.this_obj(), "message")?;
    Ok(Value::Str(vm.to_zstr(&v)?))
}
fn get_code(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    read_prop_loud(vm, &a.this_obj(), "code")
}
/// `GET_PROPERTY` of a typed base property (`file`, `line`): one that
/// was unset is uninitialized, and reading it throws.
fn read_prop_typed(vm: &mut Vm, o: &Obj, name: &str) -> VmResult<Value> {
    if has_hooked_props(o) {
        return read_prop(vm, o, name);
    }
    let Some(slot) = base_slot(o, name) else {
        return Ok(Value::Null);
    };
    let v = object::data(o)
        .slots
        .borrow()
        .get(slot)
        .cloned()
        .and_then(Value::into_opt);
    if let Some(v) = v {
        return Ok(v.deref());
    }
    let class = object::class_of(o)
        .props
        .iter()
        .find(|p| p.slot as usize == slot)
        .map(|p| p.class.to_string_lossy())
        .unwrap_or_default();
    Err(vm.make_throw(
        "Error",
        &format!("Typed property {class}::${name} must not be accessed before initialization"),
    ))
}

fn get_file(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let v = read_prop_typed(vm, &a.this_obj(), "file")?;
    Ok(Value::Str(vm.to_zstr(&v)?))
}
fn get_line(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let v = read_prop_typed(vm, &a.this_obj(), "line")?;
    Ok(Value::Int(vm.to_long(&v)?))
}
fn get_trace(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    read_prop(vm, &a.this_obj(), "trace")
}
fn get_previous(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    read_prop(vm, &a.this_obj(), "previous")
}
fn get_severity(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    read_prop(vm, &a.this_obj(), "severity")
}

/// `Exception::getTraceAsString` for `o`.
fn trace_as_string(vm: &mut Vm, o: &Obj) -> VmResult<Vec<u8>> {
    let t = read_prop(vm, o, "trace")?;
    Ok(match t.into_owned() {
        Owned::Array(t) => vm.trace_to_bytes(&t, true),
        _ => b"#0 {main}".to_vec(),
    })
}

/// `Exception::__toString` calls `getTraceAsString()` through
/// `zend_call_function`: a real call, which observers see.
#[cold]
fn observed_trace_as_string(vm: &mut Vm, o: &Obj) -> VmResult<Vec<u8>> {
    let m = object::class_of(o)
        .methods
        .get(&ZStr::from("gettraceasstring"))
        .cloned();
    let Some(m) = m else {
        return trace_as_string(vm, o);
    };
    Ok(match vm.call_method(o, &m, Vec::new())?.into_owned() {
        Owned::Str(s) => s.as_bytes().to_vec(),
        _ => Vec::new(),
    })
}

fn get_trace_as_string(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let s = trace_as_string(vm, &a.this_obj())?;
    Ok(Value::Str(ZStr::from(s)))
}

/// `Exception::__toString`: the exception and its `previous` chain,
/// innermost first, joined with "Next".
fn exc_to_string(vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let this = a.this_obj();
    let mut out: Vec<u8> = Vec::new();
    let mut cur = Some(this.clone());
    let mut seen: Vec<usize> = Vec::new();
    while let Some(e) = cur {
        seen.push(e.addr());
        let msg_v = read_prop(vm, &e, "message")?;
        let mut message = vm.to_zstr(&msg_v)?.as_bytes().to_vec();
        let file_v = read_prop(vm, &e, "file")?;
        let file = vm.to_zstr(&file_v)?;
        let line_v = read_prop(vm, &e, "line")?;
        let line = vm.to_long(&line_v)?;
        let trace = if php_runtime::hint::unexpected(vm.observer.enabled) {
            observed_trace_as_string(vm, &e)?
        } else {
            trace_as_string(vm, &e)?
        };
        let trace = if trace.is_empty() {
            b"#0 {main}\n".to_vec()
        } else {
            trace
        };
        let cls = object::class_of(&e).clone();
        if matches!(cls.lc_name.as_bytes(), b"typeerror" | b"argumentcounterror")
            && message.windows(12).any(|w| w == b", called in ")
        {
            message.extend_from_slice(b" and defined");
        }
        let mut s: Vec<u8> = Vec::new();
        s.extend_from_slice(cls.name.as_bytes());
        if !message.is_empty() {
            s.extend_from_slice(b": ");
            s.extend_from_slice(&message);
        }
        s.extend_from_slice(b" in ");
        s.extend_from_slice(file.as_bytes());
        let _ = write!(s, ":{line}\nStack trace:\n");
        s.extend_from_slice(&trace);
        if !out.is_empty() {
            s.extend_from_slice(b"\n\nNext ");
            s.extend_from_slice(&out);
        }
        out = s;
        cur = match read_prop(vm, &e, "previous")?.into_owned() {
            Owned::Object(p) if vm.instance_of(&p, b"throwable") && !seen.contains(&p.addr()) => {
                Some(p)
            }
            _ => None,
        };
    }
    let r = ZStr::from(out);
    set_base_prop(&this, "string", Value::Str(r.clone()));
    Ok(Value::Str(r))
}

/// `Exception::__wakeup`: drops a `message`/`code` of the wrong type.
#[allow(clippy::unnecessary_wraps)]
fn exc_wakeup(_vm: &mut Vm, a: &mut Args) -> VmResult<Value> {
    let o = a.this_obj();
    for (name, ok) in [
        (
            "message",
            (|v: &Value| v.ty_in(php_runtime::tymask::STRING)) as fn(&Value) -> bool,
        ),
        // A string code (PDOException's SQLSTATE) is kept (GH-25299).
        ("code", |v: &Value| {
            v.ty_in(php_runtime::tymask::LONG | php_runtime::tymask::STRING)
        }),
    ] {
        if let Some(v) = get_base_prop(&o, name) {
            if !v.is_null() && !ok(&v) {
                if let Some(slot) = base_slot(&o, name) {
                    if let Some(s) = object::data(&o).slots.borrow_mut().get_mut(slot) {
                        *s = Value::UNDEF;
                    }
                }
            }
        }
    }
    Ok(Value::Null)
}

fn exc_clone(vm: &mut Vm, _a: &mut Args) -> VmResult<Value> {
    // Private, but reachable through reflection.
    Err(vm.make_throw("Exception", "Cannot clone object using __clone()"))
}

/// `zend_implement_throwable`: only classes whose root ancestor is
/// `Exception` or `Error` may implement `Throwable`.
fn implement_throwable(vm: &mut Vm, cls: &Rc<Class>) -> VmResult<()> {
    let mut root = cls.clone();
    while let Some(p) = root.parent.clone() {
        root = p;
    }
    if matches!(root.name.as_bytes(), b"Exception" | b"Error") {
        return Ok(());
    }
    let name = object::display_name(&cls.name);
    let msg = if cls.is_enum() {
        format!("Enum {name} cannot implement interface Throwable")
    } else {
        let kind = if cls.is_trait() { "Trait" } else { "Class" };
        format!(
            "{kind} {name} cannot implement interface Throwable, extend Exception or Error instead"
        )
    };
    Err(vm.fatal(&msg))
}

/// Registers the Throwable hierarchy.
pub(crate) fn register(vm: &mut Vm) {
    ClassBuilder::new("Throwable")
        .flags(cflags::INTERFACE)
        .implements(vm, &["Stringable"])
        .hooks(crate::ext::ClassHooks {
            interface_gets_implemented: Some(implement_throwable),
            ..crate::ext::ClassHooks::default()
        })
        .abstract_method("getMessage(): string", PUB)
        .abstract_method("getCode()", PUB)
        .abstract_method("getFile(): string", PUB)
        .abstract_method("getLine(): int", PUB)
        .abstract_method("getTrace(): array", PUB)
        .abstract_method("getPrevious(): ?Throwable", PUB)
        .abstract_method("getTraceAsString(): string", PUB)
        .register(vm);
    for base in ["Exception", "Error"] {
        ClassBuilder::new(base)
            .implements(vm, &["Throwable"])
            .internal(InternalKind::Throwable)
            // (`default_exception_handlers.clone_obj = NULL`.)
            .flags(crate::class::cflags::NO_CLONE)
            .prop("message", PROT, None, Some(Value::Str(ZStr::empty())))
            .prop(
                "string",
                PRIV,
                Some("string"),
                Some(Value::Str(ZStr::empty())),
            )
            .prop("code", PROT, None, Some(Value::Int(0)))
            .prop(
                "file",
                PROT,
                Some("string"),
                Some(Value::Str(ZStr::empty())),
            )
            .prop("line", PROT, Some("int"), Some(Value::Int(0)))
            .prop(
                "trace",
                PRIV,
                Some("array"),
                Some(Value::Array(ZArray::new())),
            )
            .prop("previous", PRIV, Some("?Throwable"), Some(Value::Null))
            .method("__clone(): void", PRIV, exc_clone)
            .method(
                "__construct(string $message = \"\", int $code = 0, ?Throwable $previous = null)",
                PUB,
                exc_construct,
            )
            .method("__wakeup(): void", PUB, exc_wakeup)
            .method("getMessage(): string", PUB | flags::FINAL, get_message)
            .method("getCode()", PUB | flags::FINAL, get_code)
            .method("getFile(): string", PUB | flags::FINAL, get_file)
            .method("getLine(): int", PUB | flags::FINAL, get_line)
            .method("getTrace(): array", PUB | flags::FINAL, get_trace)
            .method(
                "getPrevious(): ?Throwable",
                PUB | flags::FINAL,
                get_previous,
            )
            .method(
                "getTraceAsString(): string",
                PUB | flags::FINAL,
                get_trace_as_string,
            )
            .method("__toString(): string", PUB, exc_to_string)
            .register(vm);
    }
    ClassBuilder::new("ErrorException")
        .extends(vm, "Exception")
        .prop("severity", PROT, Some("int"), Some(Value::Int(1)))
        .method(
            "__construct(string $message = \"\", int $code = 0, int $severity = E_ERROR, ?string $filename = null, ?int $line = null, ?Throwable $previous = null)",
            PUB,
            error_exception_construct,
        )
        .method("getSeverity(): int", PUB | flags::FINAL, get_severity)
        .register(vm);
    for (name, parent) in [
        ("CompileError", "Error"),
        ("ParseError", "CompileError"),
        ("TypeError", "Error"),
        ("ArgumentCountError", "TypeError"),
        ("ValueError", "Error"),
        ("ArithmeticError", "Error"),
        ("DivisionByZeroError", "ArithmeticError"),
        ("UnhandledMatchError", "Error"),
        ("RequestParseBodyException", "Exception"),
    ] {
        ClassBuilder::new(name).extends(vm, parent).register(vm);
    }
}

#[cfg(test)]
mod tests;
