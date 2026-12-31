// Derived from php-src Zend/Optimizer/zend_call_graph.c. Similarity metric to original: 27%
//   Copyright © The PHP Group and Contributors. Authors: Dmitry Stogov <dmitry@php.net>
// Also from php-src Zend/Optimizer/zend_optimizer.c. Similarity metric to original: 19%
//   Copyright © The PHP Group and Contributors.
//   Authors: Andi Gutmans <andi@php.net>
//            Zeev Suraski <zeev@php.net>
//            Stanislav Malyshev <stas@zend.com>
//            Dmitry Stogov <dmitry@php.net>
// Also from php-src Zend/Optimizer/dfa_pass.c. Similarity metric to original: 8%
//   Copyright © The PHP Group and Contributors. Authors: Dmitry Stogov <dmitry@php.net>
// Rust port: Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// SPDX-License-Identifier: BSD-3-Clause
//! The constant arguments of partial applications (`const_args`).
//!
//! opcache's optimizer looks for the function of each call it finds in a
//! script (`zend_analyze_calls` over `zend_optimizer_get_called_func`), and
//! `zend_dfa_optimize_calls` tells a partial application whose function it
//! knows which of the bound arguments are literals. Those are compiled into
//! the closure; any other bound argument is one of its used variables, which
//! reflection, `var_dump()` and a backtrace show. So this marks what C
//! marks and nothing else: a literal bound to `$closure(1, ?)` or to
//! `$object->method(1, ?)` stays a variable.
//!
//! It runs on a script's finished op arrays, when every function and class
//! of the file is known, those declared after the call too.

use std::cell::Cell;
use std::rc::Rc;

use php_runtime::Value;

use crate::class::{cflags, ClassDecl, ClassKind};
use crate::compiler::CompiledUnit;
use crate::func::{flags, Fun, Func, UserFunction};
use crate::zend_execute::OpArray;
use crate::zend_op::{op, rt_constant, ZendOp, IS_CONST, IS_UNUSED};
use crate::Vm;

/// `ZEND_FETCH_LOCAL`, `ZEND_FETCH_GLOBAL | ZEND_FETCH_GLOBAL_LOCK`.
const FETCH_LOCAL: u32 = 1 << 2;
const FETCH_GLOBALS: u32 = 1 << 1 | 1 << 3;
/// `ZEND_FETCH_CLASS_MASK`, `ZEND_FETCH_CLASS_SELF`, `ZEND_FETCH_CLASS_STATIC`.
const FETCH_CLASS_MASK: u32 = 0x0f;
const FETCH_CLASS_SELF: u32 = 1;
const FETCH_CLASS_STATIC: u32 = 3;
/// `ZEND_OPTIMIZER_PASS_4` (calls), `_6` (DFA) and `_7` (the call graph).
const PASS_4: u32 = 1 << 3;
const PASSES_6_7: u32 = 1 << 5 | 1 << 6;

thread_local! {
    /// The compiles of this thread made a partial application since this was
    /// last taken: most files have none, and are not looked through.
    static SEEN: Cell<bool> = const { Cell::new(false) };
}

/// A partial application was compiled.
pub(crate) fn note_partial() {
    SEEN.with(|s| s.set(true));
}

/// A class as `zend_optimizer_get_class_entry` finds it.
#[derive(Clone, Copy)]
enum Ce<'a> {
    /// One of the script; whether it was linked as it compiled
    /// (`ZEND_ACC_LINKED`: its parent's methods are in its table).
    Script(&'a ClassDecl, bool),
    Internal(&'a crate::class::Class),
}

/// A method found in a class's `function_table`.
struct Found<'a> {
    flags: u32,
    /// `fbc->common.scope`, when that is a class of the script.
    scope: Option<&'a ClassDecl>,
}

/// `zend_script`: what a call in the file may name.
struct Script<'a> {
    vm: &'a Vm,
    /// `script->function_table`: the functions declared unconditionally.
    functions: Vec<&'a Fun>,
    /// `script->class_table` by name: the classes bound as they compiled.
    classes: Vec<&'a Rc<ClassDecl>>,
    level: u32,
}

impl<'a> Script<'a> {
    fn internal_class(&self, lc: &[u8]) -> Option<&'a crate::class::Class> {
        let c = self.vm.classes.get(lc)?;
        c.decl.is_none().then_some(&**c)
    }

    fn bound(&self, lc: &[u8]) -> Option<&'a ClassDecl> {
        let found = self.classes.iter().find(|d| d.lc_name.as_bytes() == lc)?;
        Some(&***found)
    }

    fn function_known(&self, lc: &[u8]) -> bool {
        self.functions
            .iter()
            .any(|f| f.name.as_bytes().eq_ignore_ascii_case(lc))
            || matches!(self.vm.functions.get(lc), Some(Func::Builtin(_)))
    }

    /// `zend_optimizer_get_class_entry`.
    fn class(&self, lc: &[u8], scope: Option<Ce<'a>>) -> Option<Ce<'a>> {
        if let Some(d) = self.bound(lc) {
            return Some(Ce::Script(d, true));
        }
        if let Some(c) = self.internal_class(lc) {
            return Some(Ce::Internal(c));
        }
        scope.filter(|s| matches!(s, Ce::Script(d, _) if d.lc_name.as_bytes() == lc))
    }

    /// `zend_hash_find_ptr(&ce->function_table, lc)`.
    fn method(&self, ce: Ce<'a>, lc: &[u8]) -> Option<Found<'a>> {
        match ce {
            Ce::Script(d, linked) => {
                if let Some(m) = d.methods.iter().find(|m| m.lc_name.as_bytes() == lc) {
                    let (flags, scope) = (m.flags, Some(d));
                    return Some(Found { flags, scope });
                }
                let parent = d.parent.as_ref().filter(|_| linked)?;
                let parent = parent.as_bytes().to_ascii_lowercase();
                let parent = match self.bound(&parent) {
                    Some(p) => Ce::Script(p, true),
                    None => Ce::Internal(self.internal_class(&parent)?),
                };
                self.method(parent, lc)
            }
            Ce::Internal(c) => {
                let flags = c.methods.get(lc)?.flags;
                Some(Found { flags, scope: None })
            }
        }
    }

    /// `zend_optimizer_get_called_func`: whether the function of the call
    /// `init` starts is known, in code of class `scope`.
    ///
    /// # Safety
    /// `init` is an op in its block.
    unsafe fn knows(&self, init: &ZendOp, scope: Option<Ce<'a>>) -> bool {
        // SAFETY: the op's literals, in its block.
        let literal = |at: u32, next: usize| unsafe {
            (*rt_constant(std::ptr::from_ref(init), at).add(next)).as_str()
        };
        let same_scope = |f: &Found<'_>| matches!((f.scope, scope), (Some(a), Some(Ce::Script(b, _))) if std::ptr::eq(a, b));
        // Not in a trait's method: `self` and `$this` are the using class's.
        let scope = scope.filter(|s| !matches!(s, Ce::Script(d, _) if d.kind == ClassKind::Trait));
        match init.opcode {
            op::INIT_FCALL => {
                literal(init.op2, 0).is_some_and(|n| self.function_known(n.as_bytes()))
            }
            // (Pass 4 makes them `ZEND_INIT_FCALL` before the calls are
            // looked at. In a namespace only the namespace's own function
            // counts, not the global one the call may fall back to.)
            op::INIT_FCALL_BY_NAME | op::INIT_NS_FCALL_BY_NAME => {
                self.level & PASS_4 != 0
                    && init.op2_type == IS_CONST
                    && literal(init.op2, 1).is_some_and(|n| self.function_known(n.as_bytes()))
            }
            op::INIT_STATIC_METHOD_CALL if init.op2_type == IS_CONST => {
                let ce = match init.op1_type {
                    IS_CONST => literal(init.op1, 1).and_then(|n| self.class(n.as_bytes(), scope)),
                    IS_UNUSED => scope.filter(|s| {
                        let of = init.op1 & FETCH_CLASS_MASK;
                        of == FETCH_CLASS_SELF
                            || (of == FETCH_CLASS_STATIC
                                && matches!(s, Ce::Script(d, _) if d.flags & cflags::FINAL != 0))
                    }),
                    _ => None,
                };
                let Some((ce, name)) = ce.zip(literal(init.op2, 1)) else {
                    return false;
                };
                self.method(ce, name.as_bytes()).is_some_and(|f| {
                    f.flags & flags::ABSTRACT == 0
                        && (f.flags & (flags::PRIVATE | flags::PROTECTED) == 0 || same_scope(&f))
                })
            }
            // `$this->method()`: maybe overridden, but known.
            op::INIT_METHOD_CALL if init.op1_type == IS_UNUSED && init.op2_type == IS_CONST => {
                let Some((ce, name)) = scope.zip(literal(init.op2, 1)) else {
                    return false;
                };
                self.method(ce, name.as_bytes())
                    .is_some_and(|f| f.flags & flags::PRIVATE == 0 || same_scope(&f))
            }
            _ => false,
        }
    }

    /// `ZEND_FUNC_INDIRECT_VAR_ACCESS` (`zend_build_cfg`): the op may reach
    /// the code's variables by name.
    ///
    /// # Safety
    /// As [`Self::knows`].
    unsafe fn reaches_variables(o: &ZendOp, main: bool) -> bool {
        match o.opcode {
            op::INCLUDE_OR_EVAL => true,
            op::FETCH_R
            | op::FETCH_W
            | op::FETCH_RW
            | op::FETCH_FUNC_ARG
            | op::FETCH_IS
            | op::FETCH_UNSET
            | op::UNSET_VAR
            | op::ISSET_ISEMPTY_VAR => {
                o.extended_value & FETCH_LOCAL != 0
                    || (main && o.extended_value & FETCH_GLOBALS != 0)
            }
            op::INIT_FCALL | op::INIT_NS_FCALL_BY_NAME if o.op2_type == IS_CONST => {
                let at = if o.opcode == op::INIT_FCALL { 0 } else { 2 };
                // SAFETY: the op's literals, in its block.
                let name = unsafe { (*rt_constant(std::ptr::from_ref(o), o.op2).add(at)).as_str() };
                name.is_some_and(|n| {
                    matches!(n.as_bytes(), b"extract" | b"compact" | b"get_defined_vars")
                })
            }
            _ => false,
        }
    }

    /// `zend_analyze_calls` and `zend_dfa_optimize_calls` of the code of
    /// `f`, a method or a property hook of `scope`, or of no class.
    fn mark(&self, f: &UserFunction, scope: Option<Ce<'a>>) {
        let Some(oa) = f.code.zend.get() else { return };
        let oa: &OpArray = oa;
        let ops = oa.block.ops();
        if !ops.iter().any(|o| o.opcode == op::CALLABLE_CONVERT_PARTIAL) {
            return;
        }
        // `zend_dfa_analyze_op_array` gives up on these.
        let by_name = |o: &ZendOp| {
            // SAFETY: the op is in its block.
            unsafe { Self::reaches_variables(o, f.name.is_empty()) }
        };
        if !oa.try_catch.is_empty() || ops.iter().any(by_name) {
            return;
        }
        // The calls being made: the literals each sent so far, by position
        // (`None`: its function is not known).
        let mut calls: Vec<Option<u32>> = Vec::new();
        for o in ops {
            match o.opcode {
                op::INIT_FCALL
                | op::INIT_FCALL_BY_NAME
                | op::INIT_NS_FCALL_BY_NAME
                | op::INIT_METHOD_CALL
                | op::INIT_STATIC_METHOD_CALL
                | op::INIT_PARENT_PROPERTY_HOOK_CALL
                | op::INIT_DYNAMIC_CALL
                | op::INIT_USER_CALL
                | op::NEW => {
                    // SAFETY: the op is in its block.
                    let known = unsafe { self.knows(o, scope) };
                    calls.push(known.then_some(0));
                }
                op::SEND_VAL | op::SEND_VAL_EX
                    if o.op1_type == IS_CONST && o.op2_type != IS_CONST =>
                {
                    if let Some(Some(sent)) = calls.last_mut() {
                        *sent |= 1u32.checked_shl(o.op2.wrapping_sub(1)).unwrap_or(0);
                    }
                }
                op::DO_FCALL
                | op::DO_ICALL
                | op::DO_UCALL
                | op::DO_FCALL_BY_NAME
                | op::CALLABLE_CONVERT => drop(calls.pop()),
                op::CALLABLE_CONVERT_PARTIAL => {
                    let Some(Some(sent)) = calls.pop() else {
                        continue;
                    };
                    // SAFETY: the literal after the closure's name is this
                    // op's own; nothing runs or reads the code yet.
                    unsafe {
                        let at = rt_constant(std::ptr::from_ref(o), o.op1).add(1).cast_mut();
                        if (*at).as_int().is_some() {
                            at.write(Value::Int(i64::from(sent)));
                        }
                    }
                }
                _ => {}
            }
        }
    }
}

impl Vm {
    /// Marks the constant arguments of the partial applications of `unit`,
    /// a script compiled for opcache's cache with optimization level
    /// `level`: `const_args`, the literal after the closure's name.
    pub(crate) fn mark_const_args(&self, unit: &CompiledUnit, level: u32) {
        if !SEEN.with(Cell::take) || level & PASSES_6_7 != PASSES_6_7 {
            return;
        }
        let (functions, classes) = (unit.decls.functions.borrow(), unit.decls.classes.borrow());
        let mut script = Script {
            vm: self,
            functions: (unit.hoisted_functions.iter())
                .filter_map(|&i| functions.get(i as usize))
                .collect(),
            classes: Vec::new(),
            level,
        };
        // The classes `zend_compile_class_decl` binds, in their order: a
        // parent has to be bound before. (With a file cache no internal
        // class counts: `ZEND_COMPILE_IGNORE_INTERNAL_CLASSES`.)
        let internal_parents = (self.ini.get("opcache.file_cache")).is_none_or(<[u8]>::is_empty);
        for &i in &unit.hoisted_classes {
            let Some(d) = classes.get(i as usize) else {
                continue;
            };
            let waits = |f: &Fun| f.params.first().is_some_and(|p| p.ty.is_some());
            let hooks = |h: &crate::class::PropHooks| h.set.as_ref().is_some_and(waits);
            let lc = d.lc_name.as_bytes();
            let taken = script.bound(lc).is_some()
                || self.classes.get(lc).is_some_and(|c| c.decl.is_none());
            let parent_bound = d.parent.as_ref().is_none_or(|p| {
                let p = p.as_bytes().to_ascii_lowercase();
                script.bound(&p).is_some()
                    || (internal_parents && script.internal_class(&p).is_some())
            });
            if !taken
                && parent_bound
                && !d
                    .props
                    .iter()
                    .any(|p| p.hooks.as_ref().is_some_and(|h| hooks(h)))
            {
                script.classes.push(d);
            }
        }
        script.mark(&unit.main, None);
        // (A closure has no scope when it is compiled, in a method too.)
        for f in functions.iter() {
            script.mark(f, None);
        }
        for d in classes.iter() {
            let linked = script.classes.iter().any(|b| Rc::ptr_eq(b, d));
            let scope = Some(Ce::Script(d, linked));
            for m in &d.methods {
                script.mark(&m.func, scope);
            }
            for h in d.props.iter().filter_map(|p| p.hooks.as_ref()) {
                for f in [&h.get, &h.set].into_iter().flatten() {
                    script.mark(f, scope);
                }
            }
        }
    }
}
