// Derived from php-src Zend/Optimizer/compact_literals.c, Zend/Optimizer/zend_dump.c. Similarity metric to original: 40%
//   compact_literals.c: Copyright © The PHP Group and Contributors. Authors: Dmitry Stogov <dmitry@php.net>, Xinchen Hui <laruence@php.net>
//   zend_dump.c: Copyright © The PHP Group and Contributors. Authors: Dmitry Stogov <dmitry@php.net>
// Rust port: Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// SPDX-License-Identifier: BSD-3-Clause
//! Lowering of a [`crate::zend_execute::OpArray`] (C's `zend_op` array) directly
//! to [`ZLine`] for `opcache.opt_debug_level` dumps (`zend_dump_op_array`),
//! with zero dependency on the legacy `opcode::Op` instruction set.

#![allow(clippy::too_many_lines)]

use super::model::{StackOf, ZLine, Z};
use crate::class::ClassDecl;
use crate::compiler::{FunctionInfo, FunctionTable};
use crate::func::{Fun, UserFunction};
use crate::types::TypeDecl;
use crate::zend_execute::{OpArray as ZendOpArray, FLF_FUNCTIONS};
use crate::zend_op::{
    ex_var_to_num, op, rt_constant, zend_get_opcode_name, ZendOp, IS_CONST, IS_CV, IS_TMP_VAR,
    IS_UNUSED, IS_VAR,
};
use php_runtime::{Kind, Value, ZStr};
use std::collections::HashMap;
use std::rc::Rc;

/// A function a call resolves to at compile time
/// (`zend_optimizer_get_called_func`).
#[derive(Clone, Debug)]
pub(crate) struct Known {
    /// Send modes.
    pub info: FunctionInfo,
    /// The index of a user function among the dumped op arrays.
    pub user: Option<usize>,
    /// `ZEND_ACC_DEPRECATED` / `ZEND_ACC_NODISCARD` ([`crate::func::flags`]).
    pub flags: u32,
    /// The type bits of the result.
    pub ret: u32,
}

/// What the lowering knows about the script being dumped.
pub(crate) struct Resolver<'a> {
    /// `CG(function_table)`: only internal functions count
    /// (`ZEND_COMPILE_IGNORE_OTHER_FILES`).
    pub table: &'a dyn FunctionTable,
    /// The script's function table (unconditional top-level functions), by
    /// lower-case name, with their index among the dumped op arrays.
    pub functions: HashMap<Vec<u8>, (usize, Fun)>,
    /// The script's top-level classes by lower-case name, with the dumped
    /// index of each method by lower-case method name.
    pub classes: HashMap<Vec<u8>, (Rc<ClassDecl>, HashMap<Vec<u8>, usize>)>,
    /// The flags and return type of an internal function by lower-case
    /// name.
    pub internal: &'a dyn Fn(&[u8]) -> (u32, Option<TypeDecl>),
    /// `opcache.optimization_level`.
    pub level: u32,
    /// Lower-case names of the classes early-bound at compile time
    /// ([`early_bound_classes_zend`]): the linked classes of
    /// `script->class_table`.
    pub bound: Vec<Vec<u8>>,
    /// Lower-case names declared by more than one class of the script
    /// (conditional declarations): which one a name means is unknown.
    pub ambiguous: Vec<Vec<u8>>,
    /// The dumped op arrays' functions, by dumped index.
    pub funcs: Vec<Fun>,
    /// The return type `zend_ssa_inference` gave each op array analysed so
    /// far (`func_info->return_info`), by dumped index: what a call to it
    /// from an op array analysed later returns (`zend_get_func_info`; the
    /// order of the op arrays matters, as php-src notes).
    pub inferred_ret: std::cell::RefCell<HashMap<usize, u32>>,
    /// The range of what each op array the SSA dump analysed so far returns,
    /// where it has one (`return_info.has_range`): minimum, maximum,
    /// underflow, overflow.
    pub inferred_range: std::cell::RefCell<HashMap<usize, (i64, i64, bool, bool)>>,
}

/// Class specifier for compile-time class constant resolution.
#[derive(Clone, Copy, Debug)]
pub(crate) enum ClassConstRef<'a> {
    Named(&'a [u8]),
    SelfClass,
    Parent,
    Static,
}

/// A class constant php-src's optimizer resolves at compile time
/// (`zend_fetch_class_const_info`).
#[derive(Clone, Debug)]
pub(crate) struct ClassConst {
    /// The value, unless it is a constant expression evaluated at run
    /// time (`IS_CONSTANT_AST`).
    pub value: Option<Value>,
    /// The type bits of a typed constant (`zend_convert_type` of
    /// `cc->type`).
    pub ty: Option<u32>,
    /// A `static::` reference that a child class may override
    /// (`is_prototype`).
    pub is_prototype: bool,
}

/// The result of lowering one [`ZendOpArray`].
pub(crate) struct Lowered {
    pub lines: Vec<ZLine>,
    /// `first_z[i]` is the first `ZLine` emitted for `ZendOp` `i`.
    pub first_z: Vec<u32>,
}

impl Resolver<'_> {
    fn user_info(f: &UserFunction) -> FunctionInfo {
        FunctionInfo::from_flags(
            false,
            f.required,
            f.params.iter().map(|p| (p.by_ref, p.variadic)),
        )
        .with_names(f.params.iter().map(|p| p.name.clone()))
    }

    /// The result type of a call of user function `f`.
    fn user_ret(f: &UserFunction) -> u32 {
        let t = super::passes::decl_type(f.return_type.as_deref());
        if f.flags & crate::func::flags::RETURN_REF != 0 || f.is_generator() {
            super::passes::ty::ANY | super::passes::ty::REF
        } else {
            t
        }
    }

    /// A function called by lower-case name on line `line`: the script's
    /// functions are found by `zend_compile_call` once declared, and by
    /// pass 4 (`optimize_func_calls`) anywhere.
    pub(crate) fn function_pub(&self, lc: &[u8], line: u32) -> Option<Known> {
        if let Some((idx, f)) = self.functions.get(lc) {
            if self.level & crate::compiler::optimizer::PASS_4 != 0 || f.line_start < line {
                return Some(Known {
                    info: Self::user_info(f),
                    user: Some(*idx),
                    flags: f.flags,
                    ret: Self::user_ret(f),
                });
            }
            return None;
        }
        self.table.find(lc).map(|info| {
            let (flags, ret) = (self.internal)(lc);
            Known {
                info,
                user: None,
                flags,
                ret: super::passes::decl_type(ret.as_ref()),
            }
        })
    }

    /// The script class declared under lower-case name `lc`, when only one
    /// class of the script has that name.
    pub(crate) fn class_decl(&self, lc: &[u8]) -> Option<&Rc<ClassDecl>> {
        if self.ambiguous.iter().any(|a| a == lc) {
            return None;
        }
        self.classes.get(lc).map(|(d, _)| d)
    }

    /// Whether `lc` names a class early-bound at compile time.
    pub(crate) fn is_bound(&self, lc: &[u8]) -> bool {
        self.bound.iter().any(|b| b == lc)
    }

    /// `zend_hash_find_ptr(&ce->constants_table, name)` of class `d`: its
    /// own constants and, when it is linked, the non-private ones it
    /// inherits from its (linked) parents. Returns the declaring class and
    /// the index of the constant in its `consts`.
    fn find_const(&self, d: &Rc<ClassDecl>, name: &[u8]) -> Option<(Rc<ClassDecl>, usize)> {
        let mut cur = d.clone();
        let mut inherited = false;
        for _ in 0..64 {
            if cur.cases.iter().any(|(n, _, _)| n.as_bytes() == name) {
                return None;
            }
            if let Some(k) = cur.consts.iter().position(|c| c.name.as_bytes() == name) {
                if inherited && cur.consts[k].flags & crate::func::flags::PRIVATE != 0 {
                    return None;
                }
                return Some((cur, k));
            }
            let lc = cur.name.as_bytes().to_ascii_lowercase();
            let parent = cur.parent.as_ref()?.as_bytes().to_ascii_lowercase();
            if !self.is_bound(&lc) || !self.is_bound(&parent) {
                return None;
            }
            cur = self.class_decl(&parent)?.clone();
            inherited = true;
        }
        None
    }

    /// `zend_fetch_class_const_info`: constant `name` of the class `class`
    /// names, fetched in a method of class `scope` (lower-case).
    pub(crate) fn class_const(
        &self,
        scope: Option<&[u8]>,
        class: ClassConstRef<'_>,
        name: &[u8],
    ) -> Option<ClassConst> {
        use crate::class::cflags;
        use crate::func::flags;
        let scope_decl = scope
            .and_then(|s| self.class_decl(s))
            .filter(|d| d.flags & cflags::TRAIT == 0);
        let mut is_static = false;
        let ce: Rc<ClassDecl> = match class {
            ClassConstRef::Named(raw) => {
                let lc = raw.to_ascii_lowercase();
                if self.is_bound(&lc) || scope == Some(lc.as_slice()) {
                    self.class_decl(&lc)?.clone()
                } else {
                    return None;
                }
            }
            ClassConstRef::SelfClass => scope_decl?.clone(),
            ClassConstRef::Static => {
                is_static = true;
                scope_decl?.clone()
            }
            ClassConstRef::Parent => {
                let d = scope_decl?;
                if !self.is_bound(scope?) {
                    return None;
                }
                let p = d.parent.as_ref()?.as_bytes().to_ascii_lowercase();
                self.class_decl(&p)?.clone()
            }
        };
        if ce.flags & cflags::TRAIT != 0 {
            return None;
        }
        let (decl, k) = self.find_const(&ce, name)?;
        let c = &decl.consts[k];
        let deprecated = c.flags & flags::DEPRECATED != 0
            || c.attributes
                .iter()
                .any(|a| a.name.as_bytes().eq_ignore_ascii_case(b"Deprecated"));
        let public = c.flags & (flags::PRIVATE | flags::PROTECTED) == 0;
        let declared_in_scope = scope.is_some_and(|s| decl.name.as_bytes().eq_ignore_ascii_case(s));
        if deprecated || (!public && !declared_in_scope) {
            return None;
        }
        Some(ClassConst {
            value: match &c.value {
                crate::class::ConstExpr::Value(v) => Some(v.clone()),
                crate::class::ConstExpr::Native(f) => Some(f()),
                crate::class::ConstExpr::Code(_) => None,
            },
            ty: c.ty.as_ref().map(|t| super::passes::decl_type(Some(t))),
            is_prototype: is_static
                && decl.flags & cflags::FINAL == 0
                && c.flags & flags::FINAL == 0,
        })
    }

    /// A method called on `$this` in a method of class `class_lc`
    /// (`zend_optimizer_get_called_func`): its declared result type, and
    /// its dumped index unless it is a prototype a child may override (not
    /// private, not final, in a class that is not final).
    pub(crate) fn this_method_pub(
        &self,
        class_lc: &[u8],
        method_lc: &[u8],
    ) -> Option<(u32, Option<usize>)> {
        let (k, mf, cf) = self.method(class_lc, method_lc)?;
        let proto = is_prototype(mf, cf);
        Some((prototype_ret(k.ret, proto), k.user.filter(|_| !proto)))
    }

    pub(crate) fn method_inline_pub(
        &self,
        class_lc: &[u8],
        method_lc: &[u8],
    ) -> Option<(usize, u32, u32)> {
        let (k, mf, cf) = self.method(class_lc, method_lc)?;
        Some((k.user?, mf, cf))
    }

    pub(crate) fn method_known_pub(
        &self,
        class_lc: &[u8],
        method_lc: &[u8],
    ) -> Option<(Known, u32, u32)> {
        self.method(class_lc, method_lc)
    }

    /// A method of a script class.
    fn method(&self, class_lc: &[u8], method_lc: &[u8]) -> Option<(Known, u32, u32)> {
        let (decl, idx) = self.classes.get(class_lc)?;
        let m = decl
            .methods
            .iter()
            .find(|m| m.name.as_bytes().eq_ignore_ascii_case(method_lc))?;
        Some((
            Known {
                info: Self::user_info(&m.func),
                user: idx.get(method_lc).copied(),
                flags: m.func.flags,
                ret: Self::user_ret(&m.func),
            },
            m.flags,
            decl.flags,
        ))
    }
}

/// `zend_optimizer_get_called_func`'s `is_prototype` for a method with
/// flags `mf` of a class with flags `cf`: one a child may override.
pub(crate) fn is_prototype(mf: u32, cf: u32) -> bool {
    mf & (crate::func::flags::PRIVATE | crate::func::flags::FINAL) == 0
        && cf & crate::class::cflags::FINAL == 0
}

/// `zend_get_func_info` of a call to a method's prototype: an override may
/// return by reference, so a result that is anything at all may be one.
pub(crate) fn prototype_ret(ret: u32, proto: bool) -> u32 {
    if proto && ret & !super::passes::ty::REF != 0 {
        ret | super::passes::ty::REF
    } else {
        ret
    }
}

/// `ZEND_LAST_CATCH`.
const ZEND_LAST_CATCH: u32 = 1;
/// `ZEND_FREE_ON_RETURN`.
const ZEND_FREE_ON_RETURN: u32 = 1;
/// `ZEND_ISEMPTY`.
const ZEND_ISEMPTY: u32 = 1;
/// `ZEND_ARRAY_ELEMENT_REF`.
const ZEND_ARRAY_ELEMENT_REF: u32 = 1;
/// `ZEND_ARRAY_SIZE_SHIFT`.
const ZEND_ARRAY_SIZE_SHIFT: u32 = 2;
/// `ZEND_BIND_REF`.
const ZEND_BIND_REF: u32 = 1;
/// `ZEND_RETURNS_FUNCTION` / `ZEND_RETURNS_VALUE`.
const ZEND_RETURNS_FUNCTION: u32 = 1;
const ZEND_RETURNS_VALUE: u32 = 2;
/// `ZEND_FETCH_REF`.
const ZEND_FETCH_REF: u32 = 1;
/// `ZEND_FETCH_DIM_WRITE`.
const ZEND_FETCH_DIM_WRITE: u32 = 2;
/// `ZEND_FETCH_OBJ_FLAGS`.
const ZEND_FETCH_OBJ_FLAGS: u32 = 3;
/// `IS_CONSTANT_UNQUALIFIED_IN_NAMESPACE`.
const IS_CONSTANT_UNQUALIFIED_IN_NAMESPACE: u32 = 0x800;
/// `ZEND_FETCH_GLOBAL` / `ZEND_FETCH_LOCAL` / `ZEND_FETCH_GLOBAL_LOCK`.
const ZEND_FETCH_GLOBAL: u32 = 1 << 1;
const ZEND_FETCH_LOCAL: u32 = 1 << 2;
const ZEND_FETCH_GLOBAL_LOCK: u32 = 1 << 3;
/// `ZEND_FETCH_CLASS_*`.
const ZEND_FETCH_CLASS_SELF: u32 = 1;
const ZEND_FETCH_CLASS_PARENT: u32 = 2;
const ZEND_FETCH_CLASS_STATIC: u32 = 3;
const ZEND_FETCH_CLASS_AUTO: u32 = 4;
const ZEND_FETCH_CLASS_INTERFACE: u32 = 5;
const ZEND_FETCH_CLASS_TRAIT: u32 = 6;
const ZEND_FETCH_CLASS_MASK: u32 = 0x0f;
const ZEND_FETCH_CLASS_NO_AUTOLOAD: u32 = 0x80;
const ZEND_FETCH_CLASS_SILENT: u32 = 0x0100;
const ZEND_FETCH_CLASS_EXCEPTION: u32 = 0x0200;

/// Returns the jump targets (in `ZendOp` indices) of `opline` at index `at`.
fn zend_op_targets(ops: &[ZendOp], at: usize) -> Vec<u32> {
    let o = &ops[at];
    let decode = |node: u32| -> u32 { decode_jmp(at, node) };
    let mut out = Vec::new();
    match o.opcode {
        op::JMP | op::FAST_CALL => out.push(decode(o.op1)),
        op::JMPZ
        | op::JMPNZ
        | op::JMPZ_EX
        | op::JMPNZ_EX
        | op::JMP_SET
        | op::COALESCE
        | op::FE_RESET_R
        | op::FE_RESET_RW
        | op::JMP_NULL
        | op::BIND_INIT_STATIC_OR_JMP
        | op::JMP_FRAMELESS
        | op::ASSERT_CHECK => out.push(decode(o.op2)),
        op::CATCH if o.extended_value & ZEND_LAST_CATCH == 0 => out.push(decode(o.op2)),
        op::FE_FETCH_R | op::FE_FETCH_RW => out.push(decode(o.extended_value)),
        op::SWITCH_LONG | op::SWITCH_STRING | op::MATCH => {
            if o.op2_type == IS_CONST {
                // SAFETY: `o` is inside `ops` of a valid `OpBlock`.
                let v = unsafe { &*rt_constant(std::ptr::from_ref(o), o.op2) };
                if let Some(arr) = v.as_array() {
                    for (_, tgt) in arr.iter() {
                        if let Some(off) = tgt.as_int() {
                            #[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)]
                            out.push(decode(off as u32));
                        }
                    }
                }
            }
            out.push(decode(o.extended_value));
        }
        _ => {}
    }
    out
}

/// Decodes a `pass_two` relative byte jump offset at op index `at` into a
/// `ZendOp` index.
#[allow(
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::cast_possible_truncation
)]
fn decode_jmp(at: usize, node: u32) -> u32 {
    let delta = (node as i32 as isize) / (size_of::<ZendOp>() as isize);
    (at as isize + delta).max(0) as u32
}

/// The dynamic function decl indices declared by `func`'s `ZendOp` array
/// (`DECLARE_FUNCTION`, `DECLARE_LAMBDA_FUNCTION`), sorted and deduplicated.
pub(crate) fn dyn_defs_of_zend(func: &UserFunction) -> Vec<u32> {
    let Some(oa) = func.code.zend.get() else {
        return Vec::new();
    };
    let mut v: Vec<u32> = oa
        .block
        .ops()
        .iter()
        .filter_map(|o| match o.opcode {
            op::DECLARE_FUNCTION | op::DECLARE_LAMBDA_FUNCTION => Some(o.op2),
            _ => None,
        })
        .collect();
    v.sort_unstable();
    v.dedup();
    v
}

/// Whether op `i` of `main`'s `ZendOp` array is a top-level statement (not
/// crossed by any jump in `main`).
fn is_top_level_zend(main: &UserFunction, i: usize) -> bool {
    if !main.name.is_empty() {
        return false;
    }
    let Some(oa) = main.code.zend.get() else {
        return false;
    };
    let ops = oa.block.ops();
    for at in 0..ops.len() {
        for t in zend_op_targets(ops, at) {
            let t = t as usize;
            if at.min(t) < i && i < at.max(t) {
                return false;
            }
        }
    }
    true
}

/// Whether class `d` declared by op `i` of `main` binds at compile time
/// (`zend_compile_class_decl`).
fn binds_early_zend(main: &UserFunction, i: usize, d: &ClassDecl, bound: &[Vec<u8>]) -> bool {
    let parent = d.parent.as_ref().map(|p| p.as_bytes().to_ascii_lowercase());
    is_top_level_zend(main, i)
        && d.kind != crate::class::ClassKind::Enum
        && d.interfaces.is_empty()
        && d.traits.is_empty()
        && parent.as_ref().is_none_or(|p| bound.contains(p))
}

/// The lower-case names of the classes `main` binds at compile time, in
/// declaration order, determined directly from `main.code.zend`.
pub(crate) fn early_bound_classes_zend(main: &UserFunction) -> Vec<Vec<u8>> {
    let Some(oa) = main.code.zend.get() else {
        return Vec::new();
    };
    let mut bound: Vec<Vec<u8>> = Vec::new();
    let ops = oa.block.ops();
    for (i, o) in ops.iter().enumerate() {
        if o.opcode != op::DECLARE_CLASS {
            continue;
        }
        let Some(d) = main
            .code
            .decls
            .classes
            .borrow()
            .get(o.extended_value as usize)
            .cloned()
        else {
            continue;
        };
        if binds_early_zend(main, i, &d, &bound) {
            bound.push(d.name.as_bytes().to_ascii_lowercase());
        }
    }
    bound
}

/// Formats `ZEND_FETCH_CLASS_*` flags (the text `zend_dump_class_fetch_type` prints).
fn class_fetch_flags(xv: u32) -> String {
    let mut s = String::new();
    match xv & ZEND_FETCH_CLASS_MASK {
        ZEND_FETCH_CLASS_SELF => s.push_str(" (self)"),
        ZEND_FETCH_CLASS_PARENT => s.push_str(" (parent)"),
        ZEND_FETCH_CLASS_STATIC => s.push_str(" (static)"),
        ZEND_FETCH_CLASS_AUTO => s.push_str(" (auto)"),
        ZEND_FETCH_CLASS_INTERFACE => s.push_str(" (interface)"),
        ZEND_FETCH_CLASS_TRAIT => s.push_str(" (trait)"),
        _ => {}
    }
    if xv & ZEND_FETCH_CLASS_NO_AUTOLOAD != 0 {
        s.push_str(" (no-autoload)");
    }
    if xv & ZEND_FETCH_CLASS_SILENT != 0 {
        s.push_str(" (silent)");
    }
    if xv & ZEND_FETCH_CLASS_EXCEPTION != 0 {
        s.push_str(" (exception)");
    }
    s
}

/// Formats `ZEND_CAST`'s `extended_value` (`IS_*` type code,
/// `ZEND_VM_EXT_TYPE`).
fn cast_type_text(xv: u32) -> &'static str {
    use php_runtime::value::ty;
    /// `IS_CALLABLE`, `IS_VOID`, `IS_NEVER` and `_IS_BOOL` (`zend_types.h`).
    const IS_CALLABLE: u32 = 12;
    const IS_VOID: u32 = 14;
    const IS_NEVER: u32 = 17;
    const IS_BOOL: u32 = 18;
    match xv {
        x if x == u32::from(ty::NULL) => " (null)",
        x if x == u32::from(ty::FALSE) => " (false)",
        x if x == u32::from(ty::TRUE) => " (true)",
        x if x == u32::from(ty::LONG) => " (long)",
        x if x == u32::from(ty::DOUBLE) => " (double)",
        x if x == u32::from(ty::STRING) => " (string)",
        x if x == u32::from(ty::ARRAY) => " (array)",
        x if x == u32::from(ty::OBJECT) => " (object)",
        x if x == u32::from(ty::RESOURCE) => " (resource)",
        IS_BOOL => " (bool)",
        IS_CALLABLE => " (callable)",
        IS_VOID => " (void)",
        IS_NEVER => " (never)",
        _ => " (???)",
    }
}

/// Formats `ZEND_TYPE_CHECK`'s `extended_value` (`MAY_BE_*` mask).
fn type_mask_text(mask: u32) -> String {
    let mut names = Vec::new();
    for (bit, name) in [
        (1u32 << 1, "null"),
        (1u32 << 2, "false"),
        (1u32 << 3, "true"),
        (1u32 << 4, "long"),
        (1u32 << 5, "double"),
        (1u32 << 6, "string"),
        (1u32 << 7, "array"),
        (1u32 << 8, "object"),
        (1u32 << 9, "resource"),
    ] {
        if mask & bit != 0 {
            names.push(name);
        }
    }
    if names.is_empty() {
        String::new()
    } else {
        format!(" ({})", names.join(", "))
    }
}

/// Formats `ZEND_ASSIGN*_OP`'s `extended_value` (sub-opcode).
fn assign_op_text(xv: u32) -> String {
    #[allow(clippy::cast_possible_truncation)]
    let sub = xv as u8;
    let name = zend_get_opcode_name(sub)
        .and_then(|n| n.strip_prefix("ZEND_"))
        .unwrap_or("ADD");
    format!(" ({name})")
}

/// Formats `ZEND_INCLUDE_OR_EVAL`'s `extended_value`.
fn include_kind_text(xv: u32) -> &'static str {
    match xv {
        1 => " (eval)",
        2 => " (include)",
        4 => " (include_once)",
        8 => " (require)",
        16 => " (require_once)",
        _ => "",
    }
}

/// Formats `ZEND_FETCH_*` / `ZEND_UNSET_VAR`'s scope flags.
fn fetch_scope_text(xv: u32) -> &'static str {
    if xv & ZEND_FETCH_GLOBAL != 0 {
        " (global)"
    } else if xv & ZEND_FETCH_LOCAL != 0 {
        " (local)"
    } else if xv & ZEND_FETCH_GLOBAL_LOCK != 0 {
        " (global+lock)"
    } else {
        ""
    }
}

/// Formats a `ZEND_VM_EXT_SRC` `extended_value` (`ZEND_RETURNS_*`).
fn returns_text(xv: u32) -> &'static str {
    if xv == ZEND_RETURNS_VALUE {
        " (value)"
    } else if xv & ZEND_RETURNS_FUNCTION != 0 {
        " (function)"
    } else {
        ""
    }
}

/// Formats the `ZEND_FETCH_OBJ_FLAGS` of a `ZEND_VM_EXT_DIM_WRITE` or
/// `ZEND_VM_EXT_FETCH_REF` `extended_value`.
fn fetch_obj_flags_text(xv: u32) -> &'static str {
    match xv & ZEND_FETCH_OBJ_FLAGS {
        ZEND_FETCH_REF => " (ref)",
        ZEND_FETCH_DIM_WRITE => " (dim write)",
        _ => "",
    }
}

/// Lowers `func`'s `ZendOp` array (`func.code.zend`) directly to [`Lowered`].
pub(crate) fn lower_zend(
    func: &UserFunction,
    scope: Option<Vec<u8>>,
    dyn_defs: &[u32],
    res: &Resolver<'_>,
) -> Lowered {
    let Some(oa) = func.code.zend.get() else {
        return Lowered {
            lines: Vec::new(),
            first_z: Vec::new(),
        };
    };
    LowerZend {
        func,
        oa,
        scope,
        dyn_defs,
        res,
        lines: Vec::new(),
        first_z: Vec::new(),
        calls: Vec::new(),
    }
    .run()
}

struct PendingCall {
    /// Known return type mask for `DO_*CALL`.
    ret: Option<u32>,
    /// The callee's dumped index ([`ZLine::callee`]).
    callee: Option<usize>,
}

struct LowerZend<'a> {
    func: &'a UserFunction,
    oa: &'a ZendOpArray,
    scope: Option<Vec<u8>>,
    dyn_defs: &'a [u32],
    res: &'a Resolver<'a>,
    lines: Vec<ZLine>,
    first_z: Vec<u32>,
    calls: Vec<PendingCall>,
}

impl<'a> LowerZend<'a> {
    fn run(mut self) -> Lowered {
        let ops = self.oa.block.ops();
        self.first_z.reserve(ops.len() + 1);
        for i in 0..ops.len() {
            self.first_z
                .push(u32::try_from(self.lines.len()).unwrap_or(u32::MAX));
            self.lower_one(i);
        }
        self.first_z
            .push(u32::try_from(self.lines.len()).unwrap_or(u32::MAX));
        // `zend_compile_try` allocates the `finally` call temporary before the
        // `try` body; record it in `pre` so uncompacted temp numbering matches
        // php-src when `PASS_9` is off (`gh18107_1`/`gh18107_2`).
        for tc in &self.oa.try_catch {
            if tc.finally_op != 0 {
                let is_fast_ret = |o: &&ZendOp| {
                    o.opcode == op::FAST_RET && o.op1_type & (IS_TMP_VAR | IS_VAR) != 0
                };
                if let Some(fin_op) = ops
                    .get(tc.finally_end as usize)
                    .filter(is_fast_ret)
                    .or_else(|| {
                        ops.get((tc.finally_end as usize).saturating_sub(1))
                            .filter(is_fast_ret)
                    })
                {
                    let fin_t = ex_var_to_num(fin_op.op1) - self.oa.last_var;
                    if let Some(&zi) = self.first_z.get(tc.try_op as usize) {
                        if let Some(l) = self.lines.get_mut(zi as usize) {
                            if !l.pre.contains(&fin_t) {
                                l.pre.push(fin_t);
                            }
                        }
                    }
                }
            }
        }
        Lowered {
            lines: self.lines,
            first_z: self.first_z,
        }
    }

    fn decode_operand(&self, o: &ZendOp, ty: u8, node: u32) -> (Z, bool) {
        match ty & 0x0f {
            IS_UNUSED => (Z::Unused, false),
            IS_CONST => {
                // SAFETY: `o` is in `self.oa.block.ops()`.
                let v = unsafe { (*rt_constant(std::ptr::from_ref(o), node)).clone() };
                (Z::Const(v), false)
            }
            IS_CV => (Z::Cv(ex_var_to_num(node)), false),
            IS_TMP_VAR => (Z::Tmp(ex_var_to_num(node) - self.oa.last_var), false),
            IS_VAR => (Z::Tmp(ex_var_to_num(node) - self.oa.last_var), true),
            _ => (Z::Unused, false),
        }
    }

    fn dyn_index(&self, idx: u32) -> u32 {
        self.dyn_defs
            .iter()
            .position(|&d| d == idx)
            .and_then(|p| u32::try_from(p).ok())
            .unwrap_or(idx)
    }

    fn lower_one(&mut self, i: usize) {
        let ops = self.oa.block.ops();
        let o = &ops[i];
        let op_name = zend_get_opcode_name(o.opcode)
            .and_then(|n| n.strip_prefix("ZEND_"))
            .unwrap_or("NOP");

        // Early-bound top-level class declarations are bound at compile time
        // in php-src and emit no `DECLARE_CLASS` opline.
        if o.opcode == op::DECLARE_CLASS && self.func.name.is_empty() {
            if let Some(d) = self
                .func
                .code
                .decls
                .classes
                .borrow()
                .get(o.extended_value as usize)
                .cloned()
            {
                let lc = d.name.as_bytes().to_ascii_lowercase();
                if self.res.bound.iter().any(|b| b == &lc) {
                    return;
                }
            }
        }

        let (op1, op1_var) = self.decode_operand(o, o.op1_type, o.op1);
        let (op2, op2_var) = self.decode_operand(o, o.op2_type, o.op2);
        let (res, res_var) = self.decode_operand(o, o.result_type, o.result);

        let mut line = ZLine::new(op_name);
        line.lineno = o.lineno;
        line.op1 = op1;
        line.op1_var = op1_var;
        line.op2 = op2;
        line.op2_var = op2_var;
        line.res = res;
        line.res_var = res_var;

        match o.opcode {
            op::JMP | op::FAST_CALL => {
                line.op1 = Z::Label(decode_jmp(i, o.op1));
            }
            op::FE_RESET_R | op::FE_RESET_RW => {
                line.op2 = Z::Label(decode_jmp(i, o.op2));
                if o.opcode == op::FE_RESET_RW
                    || (o.opcode == op::FE_RESET_R
                        && i >= 2
                        && ops[i - 1].opcode == op::INIT_ARRAY
                        && ops[i - 2].opcode == op::TYPE_ASSERT)
                {
                    line.res_var = true;
                }
            }
            op::JMPZ
            | op::JMPNZ
            | op::JMPZ_EX
            | op::JMPNZ_EX
            | op::JMP_SET
            | op::COALESCE
            | op::JMP_NULL
            | op::BIND_INIT_STATIC_OR_JMP => {
                line.op2 = Z::Label(decode_jmp(i, o.op2));
            }
            op::ASSERT_CHECK => {
                line.op1 = Z::Label(decode_jmp(i, o.op2));
                line.op2 = Z::Unused;
            }
            op::JMP_FRAMELESS => {
                line.ext = format!(" {}", o.extended_value);
                line.op2 = Z::Label(decode_jmp(i, o.op2));
            }
            op::CATCH => {
                if o.extended_value & ZEND_LAST_CATCH == 0 {
                    line.op2 = Z::Label(decode_jmp(i, o.op2));
                } else {
                    line.op2 = Z::Unused;
                }
            }
            op::FE_FETCH_R | op::FE_FETCH_RW => {
                line.ext_jmp = Some(Z::Label(decode_jmp(i, o.extended_value)));
            }
            op::SWITCH_LONG | op::SWITCH_STRING | op::MATCH => {
                let mut jt = Vec::new();
                if let Z::Const(v) = &line.op2 {
                    if let Some(arr) = v.as_array() {
                        for (k, tgt) in arr.iter() {
                            if let Some(off) = tgt.as_int() {
                                let kv = k.to_value();
                                #[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)]
                                jt.push((kv, Z::Label(decode_jmp(i, off as u32))));
                            }
                        }
                    }
                }
                line.op2 = Z::Unused;
                line.jt = Some(jt);
                line.ext_jmp = Some(Z::Label(decode_jmp(i, o.extended_value)));
            }
            op::CAST => {
                line.ext = cast_type_text(o.extended_value).to_string();
            }
            op::TYPE_CHECK => {
                line.ext = type_mask_text(o.extended_value);
            }
            op::ASSIGN_OP | op::ASSIGN_DIM_OP | op::ASSIGN_OBJ_OP | op::ASSIGN_STATIC_PROP_OP => {
                line.ext = assign_op_text(o.extended_value);
            }
            op::ISSET_ISEMPTY_CV
            | op::ISSET_ISEMPTY_THIS
            | op::ISSET_ISEMPTY_DIM_OBJ
            | op::ISSET_ISEMPTY_PROP_OBJ
            | op::ISSET_ISEMPTY_STATIC_PROP => {
                line.ext = if o.extended_value & ZEND_ISEMPTY != 0 {
                    " (empty)".to_string()
                } else {
                    " (isset)".to_string()
                };
                if o.opcode == op::ISSET_ISEMPTY_PROP_OBJ && o.op1_type == IS_UNUSED {
                    line.op1 = Z::Text("THIS".to_string());
                }
                if o.opcode == op::ISSET_ISEMPTY_STATIC_PROP && o.op2_type == IS_UNUSED {
                    line.op2 = Z::Text(class_fetch_flags(o.op2).trim().to_string());
                }
            }
            op::ISSET_ISEMPTY_VAR => {
                let scope = fetch_scope_text(o.extended_value);
                let kind = if o.extended_value & ZEND_ISEMPTY != 0 {
                    " (empty)"
                } else {
                    " (isset)"
                };
                line.ext = format!("{scope}{kind}");
            }
            op::FETCH_R
            | op::FETCH_W
            | op::FETCH_RW
            | op::FETCH_IS
            | op::FETCH_FUNC_ARG
            | op::FETCH_UNSET
            | op::UNSET_VAR => {
                line.ext = fetch_scope_text(o.extended_value).to_string();
            }
            op::INCLUDE_OR_EVAL => {
                line.ext = include_kind_text(o.extended_value).to_string();
            }
            op::ROPE_INIT | op::ROPE_ADD | op::ROPE_END => {
                line.xv = o.extended_value;
                line.ext = format!(" {}", o.extended_value);
            }
            op::INIT_ARRAY => {
                let size = o.extended_value >> ZEND_ARRAY_SIZE_SHIFT;
                let packed = (o.extended_value & 2) == 0;
                let mut ext = format!(" {size}");
                if packed {
                    ext.push_str(" (packed)");
                }
                if o.extended_value & ZEND_ARRAY_ELEMENT_REF != 0 {
                    ext.push_str(" (ref)");
                }
                line.ext = ext;
                if o.op2_type == IS_UNUSED {
                    line.op2 = Z::Text("NEXT".to_string());
                }
            }
            op::ADD_ARRAY_ELEMENT => {
                if o.extended_value & ZEND_ARRAY_ELEMENT_REF != 0 {
                    line.ext = " (ref)".to_string();
                }
                if o.op2_type == IS_UNUSED {
                    line.op2 = Z::Text("NEXT".to_string());
                }
            }
            op::BIND_STATIC | op::BIND_LEXICAL => {
                line.xv = o.extended_value;
                if o.extended_value & ZEND_BIND_REF != 0 {
                    line.ext = " (ref)".to_string();
                }
            }
            op::RETURN_BY_REF
            | op::ASSIGN_REF
            | op::ASSIGN_OBJ_REF
            | op::ASSIGN_STATIC_PROP_REF
            | op::YIELD => {
                line.ext = returns_text(o.extended_value).to_string();
                if o.opcode == op::ASSIGN_OBJ_REF && o.op1_type == IS_UNUSED {
                    line.op1 = Z::Text("THIS".to_string());
                }
            }
            op::FETCH_CONSTANT => {
                if o.op1_type == IS_UNUSED && o.op1 & IS_CONSTANT_UNQUALIFIED_IN_NAMESPACE != 0 {
                    line.op1 = Z::Text("(unqualified-in-namespace)".to_string());
                }
            }
            op::FAST_RET => {
                if o.op2_type == IS_UNUSED && o.op2 != u32::MAX {
                    line.op2 = Z::Text(format!("try-catch({})", o.op2));
                }
            }
            op::FREE | op::FE_FREE => {
                line.free_on_return = o.extended_value & ZEND_FREE_ON_RETURN != 0;
                line.xv = o.extended_value;
            }
            op::RECV | op::RECV_INIT | op::RECV_VARIADIC => {
                line.op1 = Z::Num(o.op1);
            }
            op::SEND_VAL
            | op::SEND_VAL_EX
            | op::SEND_VAR
            | op::SEND_VAR_EX
            | op::SEND_VAR_NO_REF
            | op::SEND_VAR_NO_REF_EX
            | op::SEND_REF
            | op::SEND_FUNC_ARG
            | op::SEND_USER
            | op::CHECK_FUNC_ARG
            | op::SEND_PLACEHOLDER => {
                if o.op2_type == IS_UNUSED {
                    line.op2 = Z::Num(o.op2);
                }
            }
            op::SEND_ARRAY => {
                line.ext = format!(" {}", o.extended_value);
            }
            op::INIT_FCALL => {
                let n = o.extended_value;
                line.ext = format!(" {n}");
                line.op1 = Z::Num(0);
                let mut ret = None;
                let mut callee = None;
                let stack = if let Z::Const(v) = &line.op2 {
                    if let Some(s) = v.as_str() {
                        let lc = s.as_bytes().to_ascii_lowercase();
                        if let Some(k) = self.res.function_pub(&lc, o.lineno) {
                            ret = Some(k.ret);
                            callee = k.user;
                            match k.user {
                                Some(u) => StackOf::User(u, n),
                                None => StackOf::Internal(n),
                            }
                        } else {
                            StackOf::Internal(n)
                        }
                    } else {
                        StackOf::Internal(n)
                    }
                } else {
                    StackOf::Internal(n)
                };
                line.stack = Some(stack);
                self.calls.push(PendingCall { ret, callee });
            }
            op::INIT_FCALL_BY_NAME | op::INIT_NS_FCALL_BY_NAME => {
                let n = o.extended_value & 0x7fff_ffff;
                line.ext = format!(" {n}");
                self.calls.push(PendingCall {
                    ret: None,
                    callee: None,
                });
            }
            op::INIT_DYNAMIC_CALL => {
                let n = o.extended_value & 0x7fff_ffff;
                line.ext = format!(" {n}");
                self.calls.push(PendingCall {
                    ret: None,
                    callee: None,
                });
            }
            op::INIT_USER_CALL => {
                let n = o.extended_value;
                line.ext = format!(" {n}");
                line.op1 = Z::Num(o.op1);
                self.calls.push(PendingCall {
                    ret: None,
                    callee: None,
                });
            }
            op::INIT_METHOD_CALL => {
                let n = o.extended_value & 0x7fff_ffff;
                line.ext = format!(" {n}");
                if o.op1_type == IS_UNUSED {
                    line.op1 = Z::Text("THIS".to_string());
                }
                let (ret, callee) = if o.op1_type == IS_UNUSED && !self.func.is_closure() {
                    if let (Some(sc), Z::Const(v)) = (&self.scope, &line.op2) {
                        v.as_str()
                            .and_then(|m| {
                                let mlc = m.as_bytes().to_ascii_lowercase();
                                self.res.this_method_pub(sc, &mlc)
                            })
                            .map_or((None, None), |(r, c)| (Some(r), c))
                    } else {
                        (None, None)
                    }
                } else {
                    (None, None)
                };
                self.calls.push(PendingCall { ret, callee });
            }
            op::INIT_STATIC_METHOD_CALL => {
                let n = o.extended_value & 0x7fff_ffff;
                line.ext = format!(" {n}");
                if o.op1_type == IS_UNUSED {
                    line.op1 = Z::Text(class_fetch_flags(o.op1).trim().to_string());
                }
                self.calls.push(PendingCall {
                    ret: None,
                    callee: None,
                });
            }
            op::INIT_PARENT_PROPERTY_HOOK_CALL => {
                let n = o.extended_value;
                line.ext = format!(" {n}");
                self.calls.push(PendingCall {
                    ret: None,
                    callee: None,
                });
            }
            op::NEW => {
                let n = o.extended_value;
                line.ext = format!(" {n}");
                if o.op1_type == IS_UNUSED {
                    let flags = o.op1 | ZEND_FETCH_CLASS_EXCEPTION;
                    line.op1 = Z::Text(class_fetch_flags(flags).trim().to_string());
                }
                self.calls.push(PendingCall {
                    ret: None,
                    callee: None,
                });
            }
            op::DO_FCALL | op::DO_ICALL | op::DO_UCALL | op::DO_FCALL_BY_NAME => {
                if let Some(c) = self.calls.pop() {
                    line.ret = c.ret;
                    line.callee = c.callee;
                }
            }
            op::CALLABLE_CONVERT => {
                let _ = self.calls.pop();
                line.ext = " 0".to_string();
            }
            op::CALLABLE_CONVERT_PARTIAL => {
                let _ = self.calls.pop();
                line.ext = format!(" {}", o.extended_value);
                if o.op1_type == IS_UNUSED {
                    line.op1 = Z::Num(o.op1);
                }
            }
            op::FRAMELESS_ICALL_0
            | op::FRAMELESS_ICALL_1
            | op::FRAMELESS_ICALL_2
            | op::FRAMELESS_ICALL_3 => {
                if let Some(&(fname, _)) = FLF_FUNCTIONS.get(o.extended_value as usize) {
                    line.suffix = format!("({fname})");
                    if let Some(k) = self.res.function_pub(fname.as_bytes(), o.lineno) {
                        line.ret = Some(k.ret);
                    }
                }
            }
            op::FETCH_CLASS => {
                let flags = class_fetch_flags(o.op1);
                if o.op1_type == IS_UNUSED && !flags.is_empty() {
                    line.op1 = Z::Text(flags.trim().to_string());
                }
            }
            op::FETCH_CLASS_NAME => {
                if o.op1_type == IS_UNUSED {
                    line.op1 = Z::Text(class_fetch_flags(o.op1).trim().to_string());
                }
            }
            op::FETCH_CLASS_CONSTANT => {
                if o.op1_type == IS_UNUSED {
                    line.op1 = Z::Text(class_fetch_flags(o.op1).trim().to_string());
                }
            }
            op::INSTANCEOF => {
                if o.op2_type == IS_UNUSED {
                    line.op2 = Z::Text(class_fetch_flags(o.op2).trim().to_string());
                }
            }
            op::FETCH_OBJ_R
            | op::FETCH_OBJ_W
            | op::FETCH_OBJ_RW
            | op::FETCH_OBJ_IS
            | op::FETCH_OBJ_FUNC_ARG
            | op::FETCH_OBJ_UNSET
            | op::ASSIGN_OBJ
            | op::UNSET_OBJ
            | op::PRE_INC_OBJ
            | op::PRE_DEC_OBJ
            | op::POST_INC_OBJ
            | op::POST_DEC_OBJ => {
                if o.op1_type == IS_UNUSED {
                    line.op1 = Z::Text("THIS".to_string());
                }
                if matches!(o.opcode, op::FETCH_OBJ_W | op::FETCH_OBJ_FUNC_ARG) {
                    line.ext = fetch_obj_flags_text(o.extended_value).to_string();
                }
            }
            // Only the fetches' unused class operand is a
            // `ZEND_VM_OP_CLASS_FETCH`: `zend_dump_op` prints nothing for
            // that of an assignment, an increment or an unset.
            op::FETCH_STATIC_PROP_R
            | op::FETCH_STATIC_PROP_W
            | op::FETCH_STATIC_PROP_RW
            | op::FETCH_STATIC_PROP_IS
            | op::FETCH_STATIC_PROP_FUNC_ARG
            | op::FETCH_STATIC_PROP_UNSET => {
                if o.op2_type == IS_UNUSED {
                    line.op2 = Z::Text(class_fetch_flags(o.op2).trim().to_string());
                }
                if matches!(
                    o.opcode,
                    op::FETCH_STATIC_PROP_W | op::FETCH_STATIC_PROP_FUNC_ARG
                ) {
                    line.ext = fetch_obj_flags_text(o.extended_value).to_string();
                }
            }
            op::DECLARE_FUNCTION => {
                let n = self.dyn_index(o.op2);
                line.op2 = Z::Num(n);
            }
            op::DECLARE_LAMBDA_FUNCTION => {
                let n = self.dyn_index(o.op2);
                let x = if o.extended_value == u32::MAX {
                    u32::MAX
                } else {
                    0
                };
                line.ext = format!(" {x}");
                line.op1 = Z::Unused;
                line.op2 = Z::Num(n);
            }
            op::DECLARE_CLASS => {
                if let Some(d) = self
                    .func
                    .code
                    .decls
                    .classes
                    .borrow()
                    .get(o.extended_value as usize)
                    .cloned()
                {
                    let lc = d.name.as_bytes().to_ascii_lowercase();
                    line.op1 = Z::Const(Value::Str(ZStr::from(lc)));
                    line.op2 = d.parent.as_ref().map_or(Z::Unused, |p| {
                        Z::Const(Value::Str(ZStr::from(p.as_bytes().to_ascii_lowercase())))
                    });
                }
            }
            op::DECLARE_ANON_CLASS => {
                line.res_var = true;
            }
            op::IN_ARRAY | op::TICKS | op::TYPE_ASSERT | op::DECLARE_ATTRIBUTED_CONST => {
                line.ext = format!(" {}", o.extended_value);
            }
            _ => {}
        }

        // Preserve `RETURN_BY_REF` vs `GENERATOR_RETURN` and `FETCH_DIM_R` etc.
        if o.opcode == op::FETCH_DIM_R
            || o.opcode == op::FETCH_DIM_W
            || o.opcode == op::FETCH_DIM_RW
            || o.opcode == op::FETCH_DIM_IS
            || o.opcode == op::FETCH_DIM_FUNC_ARG
            || o.opcode == op::FETCH_DIM_UNSET
        {
            if let Z::Const(v) = &line.op2 {
                if matches!(v.kind(), Kind::Undef) {
                    line.op2 = Z::Unused;
                }
            }
        }

        self.lines.push(line);
    }
}
