// Derived from php-src Zend/Optimizer/pass1.c, Zend/Optimizer/pass3.c, Zend/Optimizer/nop_removal.c. Similarity metric to original: 8%
//   Copyright © Zend Technologies Ltd., a subsidiary company of Perforce Software, Inc., and Contributors.
//   Authors: Andi Gutmans <andi@php.net>, Zeev Suraski <zeev@php.net>, Dmitry Stogov <dmitry@php.net>, Nikita Popov <nikic@php.net>
// Rust port: Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// SPDX-License-Identifier: BSD-3-Clause

//! Opcache optimization passes on [`ZendCompile`] right before `pass_two`
//! (`Zend/Optimizer/zend_optimizer.c`: passes 1, 3, 5 and 10).
//!
//! Runs on cached scripts gated by `opcache.optimization_level` (except when
//! `opcache.opt_debug_level` is active, where `dump/lower_zend.rs` needs the
//! pre-optimizer ops to dump `0x10000` before running `dump/zopt.rs`).
//!
//! Key wins on real applications (e.g. WordPress):
//! - Fusing `BOOL_NOT`/`BOOL` + `JMPZ`/`JMPNZ` into a single negated jump,
//!   which also unlocks `set_handlers`' smart-branch fusion on preceding
//!   `IS_IDENTICAL`/`IS_EQUAL`/`ISSET_ISEMPTY_*`/`TYPE_CHECK` ops.
//! - Constant branch folding (`JMPZ`/`JMPNZ` on constant), pure binary const
//!   folding, and single-use `QM_ASSIGN(CONST)` propagation.
//! - Jump-to-jump threading and jump-to-next elimination (`pass3.c`).
//! - Unreachable code elimination (trailing `RETURN null`, dead branches) and
//!   NOP compaction (`nop_removal.c`).

use crate::compiler::optimizer::{PASS_1, PASS_16, PASS_3, PASS_4, PASS_5, PASS_6};
use crate::zend_compile::ZendCompile;
use crate::zend_op::{
    ex_num_to_var, ex_var_to_num, op, ZendOp, IS_CONST, IS_CV, IS_SMART_BRANCH_JMPNZ,
    IS_SMART_BRANCH_JMPZ, IS_TMP_VAR, IS_UNUSED, IS_VAR,
};
use php_runtime::{ty, HashTable, Kind, Value, ZArray, ZStr};

/// Converts an `IS_CV` operand's byte offset (`EX_NUM_TO_VAR(idx)`) into its
/// zero-based CV index (`0..nvars`).
#[inline]
fn cv_index(var_off: u32, nvars: usize) -> Option<usize> {
    let min_off = ex_num_to_var(0);
    if var_off < min_off {
        return None;
    }
    let idx = ex_var_to_num(var_off) as usize;
    (idx < nvars).then_some(idx)
}

/// Opcodes whose result is always `bool` and whose handler supports
/// `IS_SMART_BRANCH_JMPZ` / `IS_SMART_BRANCH_JMPNZ` fusion (matches
/// `zend_compile.rs::is_smart_branch`).
#[inline]
fn is_smart_branch_op(opcode: u8) -> bool {
    matches!(
        opcode,
        op::IS_IDENTICAL
            | op::IS_NOT_IDENTICAL
            | op::IS_EQUAL
            | op::IS_NOT_EQUAL
            | op::IS_SMALLER
            | op::IS_SMALLER_OR_EQUAL
            | op::CASE
            | op::CASE_STRICT
            | op::ISSET_ISEMPTY_CV
            | op::ISSET_ISEMPTY_VAR
            | op::ISSET_ISEMPTY_DIM_OBJ
            | op::ISSET_ISEMPTY_DIM2
            | op::ISSET_ISEMPTY_PROP_OBJ
            | op::ISSET_ISEMPTY_STATIC_PROP
            | op::INSTANCEOF
            | op::TYPE_CHECK
            | op::DEFINED
            | op::IN_ARRAY
            | op::ARRAY_KEY_EXISTS
    )
}

/// Opcodes guaranteed to write a `bool` to `result` (no conversion needed if
/// consumed by `op::BOOL`).
#[inline]
fn produces_bool(opcode: u8) -> bool {
    is_smart_branch_op(opcode) || matches!(opcode, op::BOOL | op::BOOL_NOT | op::BOOL_XOR)
}

/// A top-level unconditional user function in the same script eligible for
/// `zend_try_inline_call` (`PASS_4 | PASS_16`): does nothing but `RECV*` and
/// `RETURN <literal>`.
#[derive(Clone)]
pub(crate) struct InlineFunc {
    pub lc: ZStr,
    pub val: Value,
    pub min_sent: u32,
    pub no_discard: bool,
}

thread_local! {
    /// Active `opcache.optimization_level` for executed `ZendCompile` ->
    /// `OpArray` builds on this thread (`0` = disabled).
    static ZEND_OPT_LEVEL: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// RAII guard enabling [`optimize`] on `build_op_array` calls on this thread.
#[derive(Debug)]
pub struct ZendOptLevel(u32);

impl ZendOptLevel {
    /// Sets the active optimization level until this guard is dropped.
    #[must_use]
    pub fn new(level: u32) -> Self {
        ZendOptLevel(ZEND_OPT_LEVEL.with(|c| c.replace(level)))
    }
}

impl Drop for ZendOptLevel {
    fn drop(&mut self) {
        ZEND_OPT_LEVEL.with(|c| c.set(self.0));
    }
}

/// Active optimization level for `build_op_array`.
#[inline]
pub(crate) fn current_level() -> u32 {
    ZEND_OPT_LEVEL.with(std::cell::Cell::get)
}

/// Evaluates constant PHP truthiness when pure (no object/resource side
/// effects).
fn const_truthy(v: &Value) -> Option<bool> {
    match v.kind() {
        Kind::Null => Some(false),
        Kind::Bool(b) => Some(*b),
        Kind::Int(i) => Some(*i != 0),
        Kind::Float(f) if !f.is_nan() => Some(*f != 0.0),
        Kind::Str(s) => Some(!s.is_empty() && s.as_bytes() != b"0"),
        Kind::Array(a) => Some(!a.is_empty()),
        _ => None,
    }
}

fn make_nop(o: &mut ZendOp) {
    o.opcode = op::NOP;
    o.op1 = 0;
    o.op2 = 0;
    o.result = 0;
    o.extended_value = 0;
    o.op1_type = IS_UNUSED;
    o.op2_type = IS_UNUSED;
    o.result_type = IS_UNUSED;
}

/// Marks every op index that is a control-flow target or protected range
/// boundary (`try_catch`, `const_expr_ranges`, jump targets, switch/match
/// tables).
fn compute_targets(c: &ZendCompile) -> Vec<bool> {
    let n = c.ops.len();
    let mut target = vec![false; n];
    let mut mark = |idx: u32| {
        if (idx as usize) < n {
            target[idx as usize] = true;
        }
    };
    for o in &c.ops {
        match o.opcode {
            op::JMP | op::FAST_CALL => mark(o.op1),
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
            | op::ASSERT_CHECK => mark(o.op2),
            op::CATCH if o.extended_value & 1 == 0 => mark(o.op2),
            op::FE_FETCH_R | op::FE_FETCH_RW => mark(o.extended_value),
            op::SWITCH_LONG | op::SWITCH_STRING | op::MATCH => {
                mark(o.extended_value);
                if let Some(t) = c.literals.get(o.op2 as usize).and_then(Value::as_array) {
                    for (_, v) in t.iter() {
                        if let Some(i) = v.as_int() {
                            #[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)]
                            mark(i as u32);
                        }
                    }
                }
            }
            _ => {}
        }
    }
    for tc in &c.try_catch {
        mark(tc.try_op);
        if tc.catch_op != 0 {
            mark(tc.catch_op);
        }
        if tc.finally_op != 0 {
            mark(tc.finally_op);
        }
        if tc.finally_end != 0 {
            mark(tc.finally_end);
        }
    }
    for &(start, end) in &c.const_expr_ranges {
        mark(start);
        mark(end);
    }
    target
}

/// Counts reads of each `IS_TMP_VAR` across all live ops.
fn compute_tmp_uses(ops: &[ZendOp], t: u32) -> Vec<u32> {
    let mut uses = vec![0u32; t as usize];
    for o in ops {
        if o.opcode == op::NOP {
            continue;
        }
        if o.op1_type == IS_TMP_VAR {
            if let Some(slot) = uses.get_mut(o.op1 as usize) {
                *slot = slot.saturating_add(1);
            }
        }
        if o.op2_type == IS_TMP_VAR {
            if let Some(slot) = uses.get_mut(o.op2 as usize) {
                *slot = slot.saturating_add(1);
            }
        }
        // `JMPZ_EX`/`JMPNZ_EX`/`JMP_SET`/`COALESCE` write to `result` from
        // multiple paths; count `result` writes too so we never steal a temp
        // produced by more than one op (handled naturally by checking producer
        // op directly, plus counting `result` on `OP_DATA` or `FE_FETCH_R`).
    }
    uses
}

/// The temporaries with one definition and one read across all live ops:
/// fusing needs both (`JMPZ_EX` or a ternary defines one at several places).
fn single_tmps(ops: &[ZendOp], t: u32) -> Vec<bool> {
    // Definitions in the low half, reads in the high one, each up to two.
    let mut seen = vec![0u8; t as usize];
    let mut count = |ty: u8, slot: u32, shift: u32| {
        if ty == IS_TMP_VAR {
            if let Some(s) = seen.get_mut(slot as usize) {
                if (*s >> shift) & 0xf < 2 {
                    *s += 1 << shift;
                }
            }
        }
    };
    for o in ops {
        if o.opcode != op::NOP {
            count(o.op1_type, o.op1, 4);
            count(o.op2_type, o.op2, 4);
            count(o.result_type, o.result, 0);
        }
    }
    seen.iter().map(|&s| s == 0x11).collect()
}

fn add_literal(literals: &mut Vec<Value>, v: Value) -> u32 {
    #[allow(clippy::cast_possible_truncation)]
    let idx = literals.len() as u32;
    literals.push(v);
    idx
}

/// Pure constant binary fold (no warnings, no exceptions, no int->float
/// overflow surprises).
fn fold_binary_const(opcode: u8, a: &Value, b: &Value) -> Option<Value> {
    match opcode {
        op::IS_IDENTICAL | op::IS_NOT_IDENTICAL => {
            let eq = match (a.kind(), b.kind()) {
                (Kind::Null, Kind::Null) => true,
                (Kind::Bool(x), Kind::Bool(y)) => x == y,
                (Kind::Int(x), Kind::Int(y)) => x == y,
                (Kind::Str(x), Kind::Str(y)) => x.as_bytes() == y.as_bytes(),
                (
                    Kind::Null | Kind::Bool(_) | Kind::Int(_) | Kind::Str(_),
                    Kind::Null | Kind::Bool(_) | Kind::Int(_) | Kind::Str(_),
                ) => false,
                _ => return None,
            };
            Some(Value::Bool(if opcode == op::IS_IDENTICAL {
                eq
            } else {
                !eq
            }))
        }
        op::ADD => match (a.kind(), b.kind()) {
            (Kind::Int(x), Kind::Int(y)) => x.checked_add(*y).map(Value::Int),
            _ => None,
        },
        op::SUB => match (a.kind(), b.kind()) {
            (Kind::Int(x), Kind::Int(y)) => x.checked_sub(*y).map(Value::Int),
            _ => None,
        },
        op::MUL => match (a.kind(), b.kind()) {
            (Kind::Int(x), Kind::Int(y)) => x.checked_mul(*y).map(Value::Int),
            _ => None,
        },
        op::BW_OR => match (a.kind(), b.kind()) {
            (Kind::Int(x), Kind::Int(y)) => Some(Value::Int(x | y)),
            _ => None,
        },
        op::BW_AND => match (a.kind(), b.kind()) {
            (Kind::Int(x), Kind::Int(y)) => Some(Value::Int(x & y)),
            _ => None,
        },
        op::BW_XOR => match (a.kind(), b.kind()) {
            (Kind::Int(x), Kind::Int(y)) => Some(Value::Int(x ^ y)),
            _ => None,
        },
        op::CONCAT | op::FAST_CONCAT => match (a.kind(), b.kind()) {
            (Kind::Str(x), Kind::Str(y)) => {
                let mut out = Vec::with_capacity(x.len() + y.len());
                out.extend_from_slice(x.as_bytes());
                out.extend_from_slice(y.as_bytes());
                Some(Value::Str(ZStr::from(out)))
            }
            _ => None,
        },
        _ => None,
    }
}

/// Pass 1 (`Zend/Optimizer/pass1.c`): local peepholes and constant folding.
fn pass1(c: &mut ZendCompile) -> bool {
    let n = c.ops.len();
    if n == 0 {
        return false;
    }
    let targets = compute_targets(c);
    let singles = single_tmps(&c.ops, c.t);
    let single_tmp = |slot: u32| singles.get(slot as usize).copied() == Some(true);
    let mut changed = false;

    for i in 0..n {
        let opcode = c.ops[i].opcode;
        if opcode == op::NOP {
            continue;
        }
        // Skip ops that own an immediately following `OP_DATA`.
        if i + 1 < n && c.ops[i + 1].opcode == op::OP_DATA {
            continue;
        }
        // Any op that already produces a `bool` followed immediately by
        // `BOOL(T) -> R` can write straight into `R` (eliminates redundant
        // `BOOL` on RHS of `&&` / `||` expressions).
        if produces_bool(opcode)
            && c.ops[i].result_type == IS_TMP_VAR
            && single_tmp(c.ops[i].result)
            && i + 1 < n
            && !targets[i + 1]
            && c.ops[i + 1].opcode == op::BOOL
            && c.ops[i + 1].op1_type == IS_TMP_VAR
            && c.ops[i + 1].op1 == c.ops[i].result
        {
            c.ops[i].result_type = c.ops[i + 1].result_type;
            c.ops[i].result = c.ops[i + 1].result;
            make_nop(&mut c.ops[i + 1]);
            changed = true;
        }
        match opcode {
            // `BOOL_NOT(T, X) + JMPZ(T, L)` -> `NOP + JMPNZ(X, L)` (and vice versa)
            // `BOOL(T, X) + JMPZ(T, L)` -> `NOP + JMPZ(X, L)`
            // `BOOL(T, X) + JMPZ_EX/JMPNZ_EX(T, L, R)` -> `NOP + JMPZ_EX/JMPNZ_EX(X, L, R)`
            // `BOOL_NOT(T, X) + BOOL_NOT(R, T)` -> `NOP + BOOL(R, X)`
            op::BOOL_NOT | op::BOOL => {
                // Constant fold `BOOL_NOT(CONST)` / `BOOL(CONST)`.
                if c.ops[i].op1_type == IS_CONST {
                    if let Some(truth) =
                        c.literals.get(c.ops[i].op1 as usize).and_then(const_truthy)
                    {
                        let res = if opcode == op::BOOL_NOT {
                            !truth
                        } else {
                            truth
                        };
                        let lit = add_literal(&mut c.literals, Value::Bool(res));
                        c.ops[i].opcode = op::QM_ASSIGN;
                        c.ops[i].op1 = lit;
                        c.ops[i].op1_type = IS_CONST;
                        changed = true;
                        continue;
                    }
                }
                if c.ops[i].result_type == IS_TMP_VAR
                    && single_tmp(c.ops[i].result)
                    && i + 1 < n
                    && !targets[i + 1]
                {
                    let tmp = c.ops[i].result;
                    let next_op = c.ops[i + 1].opcode;
                    if (next_op == op::JMPZ || next_op == op::JMPNZ)
                        && c.ops[i + 1].op1_type == IS_TMP_VAR
                        && c.ops[i + 1].op1 == tmp
                    {
                        if opcode == op::BOOL_NOT {
                            c.ops[i + 1].opcode = if next_op == op::JMPZ {
                                op::JMPNZ
                            } else {
                                op::JMPZ
                            };
                        }
                        c.ops[i + 1].op1_type = c.ops[i].op1_type;
                        c.ops[i + 1].op1 = c.ops[i].op1;
                        if c.ops[i].op1_type == IS_CV {
                            c.ops[i + 1].lineno = c.ops[i].lineno;
                        }
                        make_nop(&mut c.ops[i]);
                        changed = true;
                    } else if opcode == op::BOOL
                        && (next_op == op::JMPZ_EX || next_op == op::JMPNZ_EX)
                        && c.ops[i + 1].op1_type == IS_TMP_VAR
                        && c.ops[i + 1].op1 == tmp
                    {
                        c.ops[i + 1].op1_type = c.ops[i].op1_type;
                        c.ops[i + 1].op1 = c.ops[i].op1;
                        if c.ops[i].op1_type == IS_CV {
                            c.ops[i + 1].lineno = c.ops[i].lineno;
                        }
                        make_nop(&mut c.ops[i]);
                        changed = true;
                    } else if opcode == op::BOOL_NOT
                        && next_op == op::BOOL_NOT
                        && c.ops[i + 1].op1_type == IS_TMP_VAR
                        && c.ops[i + 1].op1 == tmp
                    {
                        c.ops[i + 1].opcode = op::BOOL;
                        c.ops[i + 1].op1_type = c.ops[i].op1_type;
                        c.ops[i + 1].op1 = c.ops[i].op1;
                        if c.ops[i].op1_type == IS_CV {
                            c.ops[i + 1].lineno = c.ops[i].lineno;
                        }
                        make_nop(&mut c.ops[i]);
                        changed = true;
                    }
                }
            }
            // `IS_IDENTICAL(T) + BOOL_NOT(R, T)` -> `IS_NOT_IDENTICAL(R)` (and vice versa),
            // `IS_EQUAL(T) + BOOL_NOT(R, T)` -> `IS_NOT_EQUAL(R)` (and vice versa).
            op::IS_IDENTICAL | op::IS_NOT_IDENTICAL | op::IS_EQUAL | op::IS_NOT_EQUAL => {
                if c.ops[i].op1_type == IS_CONST && c.ops[i].op2_type == IS_CONST {
                    if let (Some(a), Some(b)) = (
                        c.literals.get(c.ops[i].op1 as usize),
                        c.literals.get(c.ops[i].op2 as usize),
                    ) {
                        if let Some(folded) = fold_binary_const(opcode, a, b) {
                            let lit = add_literal(&mut c.literals, folded);
                            c.ops[i].opcode = op::QM_ASSIGN;
                            c.ops[i].op1_type = IS_CONST;
                            c.ops[i].op1 = lit;
                            c.ops[i].op2_type = IS_UNUSED;
                            c.ops[i].op2 = 0;
                            changed = true;
                            continue;
                        }
                    }
                }
                if c.ops[i].result_type == IS_TMP_VAR
                    && single_tmp(c.ops[i].result)
                    && i + 1 < n
                    && !targets[i + 1]
                    && c.ops[i + 1].opcode == op::BOOL_NOT
                    && c.ops[i + 1].op1_type == IS_TMP_VAR
                    && c.ops[i + 1].op1 == c.ops[i].result
                {
                    c.ops[i].opcode = match opcode {
                        op::IS_IDENTICAL => op::IS_NOT_IDENTICAL,
                        op::IS_NOT_IDENTICAL => op::IS_IDENTICAL,
                        op::IS_EQUAL => op::IS_NOT_EQUAL,
                        op::IS_NOT_EQUAL => op::IS_EQUAL,
                        _ => unreachable!(),
                    };
                    c.ops[i].result_type = c.ops[i + 1].result_type;
                    c.ops[i].result = c.ops[i + 1].result;
                    make_nop(&mut c.ops[i + 1]);
                    changed = true;
                }
            }
            // Constant `JMPZ` / `JMPNZ` folding.
            op::JMPZ | op::JMPNZ => {
                if c.ops[i].op1_type == IS_CONST {
                    if let Some(truth) =
                        c.literals.get(c.ops[i].op1 as usize).and_then(const_truthy)
                    {
                        let jumps = if opcode == op::JMPZ { !truth } else { truth };
                        if jumps {
                            let target = c.ops[i].op2;
                            c.ops[i].opcode = op::JMP;
                            c.ops[i].op1 = target;
                            c.ops[i].op1_type = IS_UNUSED;
                            c.ops[i].op2 = 0;
                            c.ops[i].op2_type = IS_UNUSED;
                        } else {
                            make_nop(&mut c.ops[i]);
                        }
                        changed = true;
                    }
                }
            }
            // Constant `JMPZ_EX` / `JMPNZ_EX` non-taking fold (`true && $x` / `false || $x`).
            op::JMPZ_EX | op::JMPNZ_EX => {
                if c.ops[i].op1_type == IS_CONST {
                    if let Some(truth) =
                        c.literals.get(c.ops[i].op1 as usize).and_then(const_truthy)
                    {
                        let jumps = if opcode == op::JMPZ_EX { !truth } else { truth };
                        if !jumps {
                            make_nop(&mut c.ops[i]);
                            changed = true;
                        }
                    }
                }
            }
            // Pure binary constant folding.
            op::ADD
            | op::SUB
            | op::MUL
            | op::BW_OR
            | op::BW_AND
            | op::BW_XOR
            | op::CONCAT
            | op::FAST_CONCAT => {
                if c.ops[i].op1_type == IS_CONST && c.ops[i].op2_type == IS_CONST {
                    if let (Some(a), Some(b)) = (
                        c.literals.get(c.ops[i].op1 as usize),
                        c.literals.get(c.ops[i].op2 as usize),
                    ) {
                        if let Some(folded) = fold_binary_const(opcode, a, b) {
                            let lit = add_literal(&mut c.literals, folded);
                            c.ops[i].opcode = op::QM_ASSIGN;
                            c.ops[i].op1_type = IS_CONST;
                            c.ops[i].op1 = lit;
                            c.ops[i].op2_type = IS_UNUSED;
                            c.ops[i].op2 = 0;
                            changed = true;
                        }
                    }
                }
            }
            // Constant `TYPE_CHECK` folding (`is_array`, `is_string`, `is_int`, etc.).
            op::TYPE_CHECK => {
                let mask = c.ops[i].extended_value;
                if c.ops[i].op1_type == IS_CONST && mask != (1 << ty::RESOURCE) {
                    if let Some(v) = c.literals.get(c.ops[i].op1 as usize) {
                        let matched = (mask >> v.ty()) & 1 != 0;
                        let lit = add_literal(&mut c.literals, Value::Bool(matched));
                        c.ops[i].opcode = op::QM_ASSIGN;
                        c.ops[i].op1_type = IS_CONST;
                        c.ops[i].op1 = lit;
                        c.ops[i].op2_type = IS_UNUSED;
                        c.ops[i].op2 = 0;
                        c.ops[i].extended_value = 0;
                        changed = true;
                    }
                }
            }
            // Constant `STRLEN(CONST String)` folding.
            op::STRLEN => {
                if c.ops[i].op1_type == IS_CONST {
                    if let Some(s) = c
                        .literals
                        .get(c.ops[i].op1 as usize)
                        .and_then(Value::as_str)
                    {
                        #[allow(clippy::cast_possible_wrap)]
                        let len = s.len() as i64;
                        let lit = add_literal(&mut c.literals, Value::Int(len));
                        c.ops[i].opcode = op::QM_ASSIGN;
                        c.ops[i].op1_type = IS_CONST;
                        c.ops[i].op1 = lit;
                        c.ops[i].op2_type = IS_UNUSED;
                        c.ops[i].op2 = 0;
                        c.ops[i].extended_value = 0;
                        changed = true;
                    }
                }
            }
            // Dead `QM_ASSIGN(UNUSED, CONST)` or single-use `QM_ASSIGN(T, CONST)` propagation.
            op::QM_ASSIGN => {
                if c.ops[i].op1_type == IS_CONST {
                    if c.ops[i].result_type == IS_UNUSED {
                        make_nop(&mut c.ops[i]);
                        changed = true;
                    } else if c.ops[i].result_type == IS_TMP_VAR
                        && single_tmp(c.ops[i].result)
                        && i + 1 < n
                        && !targets[i + 1]
                    {
                        let tmp = c.ops[i].result;
                        let lit = c.ops[i].op1;
                        let next_op = c.ops[i + 1].opcode;
                        let replaced = if matches!(
                            next_op,
                            op::ASSIGN
                                | op::IS_IDENTICAL
                                | op::IS_NOT_IDENTICAL
                                | op::IS_EQUAL
                                | op::IS_NOT_EQUAL
                                | op::ADD
                                | op::SUB
                                | op::MUL
                                | op::BW_OR
                                | op::BW_AND
                                | op::BW_XOR
                                | op::CONCAT
                                | op::FAST_CONCAT
                                | op::FETCH_DIM_R
                                | op::ISSET_ISEMPTY_DIM_OBJ
                        ) && c.ops[i + 1].op2_type == IS_TMP_VAR
                            && c.ops[i + 1].op2 == tmp
                        {
                            c.ops[i + 1].op2_type = IS_CONST;
                            c.ops[i + 1].op2 = lit;
                            true
                        } else if matches!(
                            next_op,
                            op::RETURN
                                | op::SEND_VAL
                                | op::SEND_VAL_EX
                                | op::ECHO
                                | op::JMPZ
                                | op::JMPNZ
                                | op::JMPZ_EX
                                | op::JMPNZ_EX
                                | op::BOOL_NOT
                                | op::BOOL
                                | op::TYPE_CHECK
                                | op::STRLEN
                                | op::IS_IDENTICAL
                                | op::IS_NOT_IDENTICAL
                                | op::IS_EQUAL
                                | op::IS_NOT_EQUAL
                                | op::ADD
                                | op::SUB
                                | op::MUL
                                | op::BW_OR
                                | op::BW_AND
                                | op::BW_XOR
                                | op::CONCAT
                                | op::FAST_CONCAT
                        ) && c.ops[i + 1].op1_type == IS_TMP_VAR
                            && c.ops[i + 1].op1 == tmp
                        {
                            c.ops[i + 1].op1_type = IS_CONST;
                            c.ops[i + 1].op1 = lit;
                            true
                        } else {
                            false
                        };
                        if replaced {
                            make_nop(&mut c.ops[i]);
                            changed = true;
                        }
                    }
                }
            }
            // Fuse `FETCH_DIM_IS(CV($a), k1) -> T0` + `ISSET_ISEMPTY_DIM_OBJ(T0, k2) -> T1`
            // into `ISSET_ISEMPTY_DIM2(CV($a), k1) -> T1` + `OP_DATA(k2)`, eliminating
            // the intermediate `T0` refcount bump/drop on every chained `isset($a[$k1][$k2])`.
            op::FETCH_DIM_IS => {
                if i + 1 < n
                    && !targets[i + 1]
                    && c.ops[i].op1_type == IS_CV
                    && matches!(c.ops[i].op2_type, IS_CV | IS_CONST)
                    && matches!(c.ops[i].result_type, IS_TMP_VAR | IS_VAR)
                    && single_tmp(c.ops[i].result)
                    && c.ops[i + 1].opcode == op::ISSET_ISEMPTY_DIM_OBJ
                    && c.ops[i + 1].op1_type == c.ops[i].result_type
                    && c.ops[i + 1].op1 == c.ops[i].result
                    && matches!(c.ops[i + 1].op2_type, IS_CV | IS_CONST)
                    && c.ops[i + 1].result_type == IS_TMP_VAR
                {
                    let res = c.ops[i + 1].result;
                    let res_type = c.ops[i + 1].result_type;
                    let ext = c.ops[i + 1].extended_value;
                    let k2 = c.ops[i + 1].op2;
                    let k2_type = c.ops[i + 1].op2_type;
                    let line2 = c.ops[i + 1].lineno;
                    c.ops[i].opcode = op::ISSET_ISEMPTY_DIM2;
                    c.ops[i].result = res;
                    c.ops[i].result_type = res_type;
                    c.ops[i].extended_value = ext;
                    c.ops[i + 1] = ZendOp {
                        handler: 0,
                        op1: k2,
                        op2: 0,
                        result: 0,
                        extended_value: 0,
                        lineno: line2,
                        opcode: op::OP_DATA,
                        op1_type: k2_type,
                        op2_type: IS_UNUSED,
                        result_type: IS_UNUSED,
                    };
                    changed = true;
                }
            }
            // Fuse `FE_FETCH_R(T_fe, CV($v)) -> T_key` + `ASSIGN(CV($k), T_key) -> UNUSED`
            // into `FE_FETCH_R(T_fe, CV($v)) -> CV($k)` when `$k != $v`, eliminating
            // the per-iteration `ASSIGN` dispatch in `foreach ($a as $k => $v)`.
            op::FE_FETCH_R => {
                if c.ops[i].result_type == IS_TMP_VAR
                    && c.ops[i].op2_type == IS_CV
                    && single_tmp(c.ops[i].result)
                    && i + 1 < n
                    && !targets[i + 1]
                    && c.ops[i + 1].opcode == op::ASSIGN
                    && c.ops[i + 1].op1_type == IS_CV
                    && c.ops[i + 1].op1 != c.ops[i].op2
                    && c.ops[i + 1].op2_type == IS_TMP_VAR
                    && c.ops[i + 1].op2 == c.ops[i].result
                    && c.ops[i + 1].result_type == IS_UNUSED
                {
                    c.ops[i].result_type = IS_CV;
                    c.ops[i].result = c.ops[i + 1].op1;
                    make_nop(&mut c.ops[i + 1]);
                    changed = true;
                }
            }
            // Dead `FREE` on a constant (if any constant folding produced one).
            op::FREE => {
                if c.ops[i].op1_type == IS_CONST {
                    make_nop(&mut c.ops[i]);
                    changed = true;
                }
            }
            _ => {}
        }
    }
    changed
}

/// Follows a target through `NOP`s and unconditional `JMP`s (bounded to avoid
/// looping on `L: jmp L`).
fn resolve_jmp_target(ops: &[ZendOp], mut idx: u32) -> u32 {
    let n = ops.len();
    for _ in 0..16 {
        let mut cur = idx as usize;
        while cur < n && ops[cur].opcode == op::NOP {
            cur += 1;
        }
        if cur >= n {
            break;
        }
        #[allow(clippy::cast_possible_truncation)]
        let resolved = cur as u32;
        if ops[cur].opcode == op::JMP && ops[cur].op1 != resolved {
            idx = ops[cur].op1;
        } else {
            return resolved;
        }
    }
    idx
}

/// First non-`NOP` op index strictly after `i`, or `ops.len()`.
fn next_live(ops: &[ZendOp], i: usize) -> usize {
    let mut k = i + 1;
    while k < ops.len() && ops[k].opcode == op::NOP {
        k += 1;
    }
    k
}

/// Pass 3 (`Zend/Optimizer/pass3.c`): jump-to-jump threading, `JMPZ_EX`/
/// `JMPNZ_EX` short-circuit threading, and jump-to-next elimination.
fn pass3(c: &mut ZendCompile) -> bool {
    let n = c.ops.len();
    // Counted at the first op that asks; nothing below changes a read.
    let mut tmp_uses: Option<Vec<u32>> = None;
    let mut changed = false;
    for i in 0..n {
        let opcode = c.ops[i].opcode;
        match opcode {
            op::JMP => {
                let old = c.ops[i].op1;
                let new = resolve_jmp_target(&c.ops, old);
                if new as usize == next_live(&c.ops, i) {
                    make_nop(&mut c.ops[i]);
                    changed = true;
                } else if new != old {
                    c.ops[i].op1 = new;
                    changed = true;
                }
            }
            op::JMPZ_EX | op::JMPNZ_EX => {
                let old = c.ops[i].op2;
                let new = resolve_jmp_target(&c.ops, old);
                if new != old {
                    c.ops[i].op2 = new;
                    changed = true;
                }
                if c.ops[i].result_type == IS_TMP_VAR {
                    let r = c.ops[i].result;
                    let t = new as usize;
                    if t < n
                        && t != i
                        && tmp_uses
                            .get_or_insert_with(|| compute_tmp_uses(&c.ops, c.t))
                            .get(r as usize)
                            .copied()
                            == Some(1)
                        && c.ops[t].op1_type == IS_TMP_VAR
                        && c.ops[t].op1 == r
                    {
                        let is_jmpz_ex = opcode == op::JMPZ_EX;
                        match c.ops[t].opcode {
                            op::JMPZ | op::JMPNZ => {
                                let same_sense = (is_jmpz_ex && c.ops[t].opcode == op::JMPZ)
                                    || (!is_jmpz_ex && c.ops[t].opcode == op::JMPNZ);
                                let dest = if same_sense {
                                    resolve_jmp_target(&c.ops, c.ops[t].op2)
                                } else {
                                    #[allow(clippy::cast_possible_truncation)]
                                    let nl = next_live(&c.ops, t) as u32;
                                    resolve_jmp_target(&c.ops, nl)
                                };
                                c.ops[i].opcode = if is_jmpz_ex { op::JMPZ } else { op::JMPNZ };
                                c.ops[i].op2 = dest;
                                c.ops[i].result = 0;
                                c.ops[i].result_type = IS_UNUSED;
                                changed = true;
                            }
                            op::JMPZ_EX if is_jmpz_ex => {
                                c.ops[i].op2 = resolve_jmp_target(&c.ops, c.ops[t].op2);
                                c.ops[i].result = c.ops[t].result;
                                c.ops[i].result_type = c.ops[t].result_type;
                                changed = true;
                            }
                            op::JMPNZ_EX if !is_jmpz_ex => {
                                c.ops[i].op2 = resolve_jmp_target(&c.ops, c.ops[t].op2);
                                c.ops[i].result = c.ops[t].result;
                                c.ops[i].result_type = c.ops[t].result_type;
                                changed = true;
                            }
                            _ => {}
                        }
                    }
                }
            }
            op::JMPZ
            | op::JMPNZ
            | op::JMP_SET
            | op::COALESCE
            | op::FE_RESET_R
            | op::FE_RESET_RW
            | op::JMP_NULL
            | op::BIND_INIT_STATIC_OR_JMP
            | op::JMP_FRAMELESS => {
                let old = c.ops[i].op2;
                let new = resolve_jmp_target(&c.ops, old);
                if new != old {
                    c.ops[i].op2 = new;
                    changed = true;
                }
            }
            op::FE_FETCH_R | op::FE_FETCH_RW => {
                let old = c.ops[i].extended_value;
                let new = resolve_jmp_target(&c.ops, old);
                if new != old {
                    c.ops[i].extended_value = new;
                    changed = true;
                }
            }
            op::SWITCH_LONG | op::SWITCH_STRING | op::MATCH => {
                let old_def = c.ops[i].extended_value;
                let new_def = resolve_jmp_target(&c.ops, old_def);
                if new_def != old_def {
                    c.ops[i].extended_value = new_def;
                    changed = true;
                }
                let lit_idx = c.ops[i].op2 as usize;
                if let Some(arr) = c.literals.get(lit_idx).and_then(Value::as_array) {
                    let any_diff = arr.iter().any(|(_, v)| {
                        #[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)]
                        let old = v.as_int().map_or(0, |x| x as u32);
                        resolve_jmp_target(&c.ops, old) != old
                    });
                    if any_diff {
                        let mut nt = HashTable::with_capacity(arr.len());
                        for (k, v) in arr.iter() {
                            #[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)]
                            let old = v.as_int().map_or(0, |x| x as u32);
                            let new = resolve_jmp_target(&c.ops, old);
                            nt.insert(k.clone(), Value::Int(i64::from(new)));
                        }
                        c.literals[lit_idx] = Value::Array(ZArray::from_table(nt));
                        changed = true;
                    }
                }
            }
            _ => {}
        }
    }
    changed
}

/// Pass 5: unreachable code elimination (turns unreachable ops into `NOP`s so
/// `nop_removal` compacts them away).
fn pass5_unreachable(c: &mut ZendCompile) -> bool {
    let n = c.ops.len();
    if n <= 1 {
        return false;
    }
    let mut reachable = vec![false; n];
    let mut stack: Vec<usize> = Vec::with_capacity(16);
    let visit = |idx: usize, reachable: &mut [bool], stack: &mut Vec<usize>| {
        if idx < n && !reachable[idx] {
            reachable[idx] = true;
            stack.push(idx);
        }
    };
    visit(0, &mut reachable, &mut stack);
    for tc in &c.try_catch {
        visit(tc.try_op as usize, &mut reachable, &mut stack);
        if tc.catch_op != 0 {
            visit(tc.catch_op as usize, &mut reachable, &mut stack);
        }
        if tc.finally_op != 0 {
            visit(tc.finally_op as usize, &mut reachable, &mut stack);
        }
        if tc.finally_end != 0 {
            visit(tc.finally_end as usize, &mut reachable, &mut stack);
        }
    }
    for &(start, end) in &c.const_expr_ranges {
        for idx in (start as usize)..(end as usize).min(n) {
            visit(idx, &mut reachable, &mut stack);
        }
    }

    while let Some(i) = stack.pop() {
        let o = &c.ops[i];
        let mut falls_through = true;
        match o.opcode {
            op::JMP => {
                visit(o.op1 as usize, &mut reachable, &mut stack);
                falls_through = false;
            }
            op::RETURN | op::RETURN_BY_REF | op::GENERATOR_RETURN | op::FAST_RET => {
                falls_through = false;
            }
            op::FAST_CALL => {
                visit(o.op1 as usize, &mut reachable, &mut stack);
            }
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
            | op::ASSERT_CHECK => {
                visit(o.op2 as usize, &mut reachable, &mut stack);
            }
            op::CATCH if o.extended_value & 1 == 0 => {
                visit(o.op2 as usize, &mut reachable, &mut stack);
            }
            op::FE_FETCH_R | op::FE_FETCH_RW => {
                visit(o.extended_value as usize, &mut reachable, &mut stack);
            }
            op::SWITCH_LONG | op::SWITCH_STRING | op::MATCH => {
                visit(o.extended_value as usize, &mut reachable, &mut stack);
                if let Some(arr) = c.literals.get(o.op2 as usize).and_then(Value::as_array) {
                    for (_, v) in arr.iter() {
                        if let Some(idx) = v.as_int() {
                            #[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)]
                            visit(idx as usize, &mut reachable, &mut stack);
                        }
                    }
                }
            }
            _ => {}
        }
        if falls_through && i + 1 < n {
            visit(i + 1, &mut reachable, &mut stack);
        }
    }

    let mut changed = false;
    for i in 0..n {
        if !reachable[i] && c.ops[i].opcode != op::NOP {
            make_nop(&mut c.ops[i]);
            changed = true;
        }
    }
    changed
}

/// Pass 10 (`Zend/Optimizer/nop_removal.c`): removes `NOP` ops and remaps all
/// jump targets, switch/match jump tables, `try_catch`, and
/// `const_expr_ranges`.
fn nop_removal(c: &mut ZendCompile) {
    let n = c.ops.len();
    let Some(first) = c.ops.iter().position(|o| o.opcode == op::NOP) else {
        return;
    };
    let mut remap = Vec::with_capacity(n + 1);
    let mut new_idx: u32 = 0;
    for o in &c.ops {
        remap.push(new_idx);
        new_idx += u32::from(o.opcode != op::NOP);
    }
    remap.push(new_idx);
    // Keep at least one op if everything became NOP (degenerate script).
    if new_idx == 0 {
        c.ops.truncate(1);
        c.try_catch.clear();
        c.const_expr_ranges.clear();
        return;
    }
    let mut live = first;
    for i in first + 1..n {
        if c.ops[i].opcode != op::NOP {
            c.ops.swap(live, i);
            live += 1;
        }
    }
    c.ops.truncate(live);

    let map_idx = |old: u32| -> u32 {
        remap
            .get(old as usize)
            .copied()
            .unwrap_or(new_idx.saturating_sub(1))
    };

    for o in &mut c.ops {
        match o.opcode {
            op::JMP | op::FAST_CALL => o.op1 = map_idx(o.op1),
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
            | op::ASSERT_CHECK => o.op2 = map_idx(o.op2),
            op::CATCH if o.extended_value & 1 == 0 => o.op2 = map_idx(o.op2),
            op::FE_FETCH_R | op::FE_FETCH_RW => o.extended_value = map_idx(o.extended_value),
            op::SWITCH_LONG | op::SWITCH_STRING | op::MATCH => {
                o.extended_value = map_idx(o.extended_value);
                let lit_idx = o.op2 as usize;
                if let Some(arr) = c.literals.get(lit_idx).and_then(Value::as_array) {
                    let mut nt = HashTable::with_capacity(arr.len());
                    for (k, v) in arr.iter() {
                        #[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)]
                        let old = v.as_int().map_or(0, |x| x as u32);
                        nt.insert(k.clone(), Value::Int(i64::from(map_idx(old))));
                    }
                    c.literals[lit_idx] = Value::Array(ZArray::from_table(nt));
                }
            }
            _ => {}
        }
    }
    for tc in &mut c.try_catch {
        tc.try_op = map_idx(tc.try_op);
        if tc.catch_op != 0 {
            tc.catch_op = map_idx(tc.catch_op);
        }
        if tc.finally_op != 0 {
            tc.finally_op = map_idx(tc.finally_op);
        }
        if tc.finally_end != 0 {
            tc.finally_end = map_idx(tc.finally_end);
        }
    }
    for (start, end) in &mut c.const_expr_ranges {
        *start = map_idx(*start);
        *end = map_idx(*end);
    }
}

const BOOL_TYPE_MASK: u32 = (1 << ty::FALSE) | (1 << ty::TRUE);

/// Bitmask of all runtime `ty::*` values (`UNDEF` through `REFERENCE`).
const ALL_TYPES_MASK: u32 = (1 << ty::UNDEF)
    | (1 << ty::NULL)
    | (1 << ty::FALSE)
    | (1 << ty::TRUE)
    | (1 << ty::LONG)
    | (1 << ty::DOUBLE)
    | (1 << ty::STRING)
    | (1 << ty::ARRAY)
    | (1 << ty::OBJECT)
    | (1 << ty::RESOURCE);

/// All initialized PHP value types (excludes `UNDEF`).
const ALL_DEFINED_MASK: u32 = ALL_TYPES_MASK & !(1 << ty::UNDEF);

/// `CvFact::lit` sentinel: no single known literal.
const NO_LIT: u32 = u32::MAX;

/// Abstract value for one non-escaping CV in CFG forward dataflow / SCCP.
#[derive(Clone, Copy, PartialEq, Eq)]
struct CvFact {
    /// Bitmask of possible `ty::*` tags (`0` = unreachable / TOP).
    types: u32,
    /// Literal index when all reaching paths agree on one scalar literal,
    /// else `NO_LIT`.
    lit: u32,
}

impl CvFact {
    const TOP: Self = Self {
        types: 0,
        lit: NO_LIT,
    };
    const UNKNOWN: Self = Self {
        types: ALL_TYPES_MASK,
        lit: NO_LIT,
    };
    const DEFINED: Self = Self {
        types: ALL_DEFINED_MASK,
        lit: NO_LIT,
    };

    #[inline]
    fn join(self, other: Self) -> Self {
        if self.types == 0 {
            return other;
        }
        if other.types == 0 {
            return self;
        }
        Self {
            types: self.types | other.types,
            lit: if self.lit == other.lit {
                self.lit
            } else {
                NO_LIT
            },
        }
    }
}

/// Branch predicate recorded for a single-block `IS_TMP_VAR` so `JMPZ`/`JMPNZ`
/// can narrow the tested CV along its true and false outgoing CFG edges.
#[derive(Clone, Copy)]
enum BranchCond {
    TypeCheck { cv: u16, mask: u32 },
    IssetCv { cv: u16 },
    IdenticalConst { cv: u16, lit: u32, negated: bool },
}

/// Whether a literal value is a pure scalar that can safely be propagated into
/// constant-accepting consumers without cloning arrays/objects.
fn is_propagatable_scalar(v: &Value) -> bool {
    matches!(
        v.kind(),
        Kind::Null | Kind::Bool(_) | Kind::Int(_) | Kind::Str(_)
    )
}

/// Applies `cond` to `state` along the branch edge where `cond` evaluated to
/// `taken_true`. Returns `false` if the edge is statically impossible.
fn narrow_edge(
    state: &mut [CvFact],
    cond: BranchCond,
    taken_true: bool,
    literals: &[Value],
) -> bool {
    match cond {
        BranchCond::TypeCheck { cv, mask } => {
            let f = &mut state[cv as usize];
            if f.types == 0 {
                return false;
            }
            let undef_matches_null =
                (f.types & (1 << ty::UNDEF)) != 0 && (mask & (1 << ty::NULL)) != 0;
            let eff_mask = if undef_matches_null {
                mask | (1 << ty::UNDEF)
            } else {
                mask
            };
            if taken_true {
                f.types &= eff_mask;
            } else {
                f.types &= !eff_mask;
            }
            if f.types == 0 {
                return false;
            }
            if f.lit != NO_LIT {
                if let Some(v) = literals.get(f.lit as usize) {
                    if (f.types & (1 << v.ty())) == 0 {
                        f.lit = NO_LIT;
                    }
                }
            }
            true
        }
        BranchCond::IssetCv { cv } => {
            let f = &mut state[cv as usize];
            if f.types == 0 {
                return false;
            }
            let null_undef = (1 << ty::NULL) | (1 << ty::UNDEF);
            if taken_true {
                f.types &= !null_undef;
                if f.lit != NO_LIT
                    && literals
                        .get(f.lit as usize)
                        .is_some_and(|v| v.ty() == ty::NULL)
                {
                    f.lit = NO_LIT;
                }
            } else {
                f.types &= null_undef;
                f.lit = NO_LIT;
            }
            f.types != 0
        }
        BranchCond::IdenticalConst { cv, lit, negated } => {
            let f = &mut state[cv as usize];
            if f.types == 0 {
                return false;
            }
            let Some(v) = literals.get(lit as usize) else {
                return true;
            };
            let v_bit = 1u32 << v.ty();
            let undef_matches_null = v.ty() == ty::NULL && (f.types & (1 << ty::UNDEF)) != 0;
            let eff_bit = if undef_matches_null {
                v_bit | (1 << ty::UNDEF)
            } else {
                v_bit
            };
            let is_eq = taken_true != negated;
            if is_eq {
                f.types &= eff_bit;
                if f.types == 0 {
                    return false;
                }
                if !undef_matches_null && is_propagatable_scalar(v) {
                    f.lit = lit;
                }
            } else {
                if matches!(v.ty(), ty::NULL | ty::FALSE | ty::TRUE) {
                    f.types &= !eff_bit;
                    if f.types == 0 {
                        return false;
                    }
                }
                if f.lit == lit {
                    f.lit = NO_LIT;
                }
            }
            true
        }
    }
}

/// Pass 6 (`Zend/Optimizer/sccp.c` + `dfa_pass.c`): cross-block CFG forward
/// dataflow / SCCP with path-sensitive branch narrowing for non-escaping CVs.
///
/// Preserves non-escaping CV facts across calls and property/array reads (in
/// PHP without dynamic symbol table access or `extract()`, no callee or
/// destructor can mutate a non-escaping local CV), joins facts across CFG
/// merges, and narrows CV types/constants on `TYPE_CHECK`, `ISSET_ISEMPTY_CV`,
/// and `IS_IDENTICAL`/`IS_NOT_IDENTICAL` conditional branches.
fn pass6_cfg_sccp(c: &mut ZendCompile) -> bool {
    let n = c.ops.len();
    let nvars = c.vars.len();
    if n < 2
        || nvars == 0
        || nvars > 64
        || c.function_name.is_empty()
        || !c.const_expr_ranges.is_empty()
    {
        return false;
    }
    // Single cheap pre-scan before allocating any vectors: skip functions
    // that access the dynamic symbol table (`$$x`, `eval`, `include`, `extract`)
    // or have no pure consumer worth folding.
    //
    // A `TYPE_CHECK`, `ISSET_ISEMPTY_CV` or `IS_IDENTICAL` can be decided by
    // the types alone; a jump or a cast only by a literal, which needs an
    // assignment of one (or an `IS_IDENTICAL`) somewhere in the function.
    let mut has_consumer = false;
    let mut has_literal_consumer = false;
    let mut assigns_literal = false;
    for o in &c.ops {
        match o.opcode {
            op::INCLUDE_OR_EVAL
            | op::FETCH_R
            | op::FETCH_W
            | op::FETCH_RW
            | op::FETCH_IS
            | op::FETCH_FUNC_ARG
            | op::FETCH_UNSET
            | op::UNSET_VAR => return false,
            op::TYPE_CHECK | op::ISSET_ISEMPTY_CV if o.op1_type == IS_CV => {
                has_consumer = true;
            }
            op::JMPZ
            | op::JMPNZ
            | op::JMPZ_EX
            | op::JMPNZ_EX
            | op::BOOL
            | op::BOOL_NOT
            | op::STRLEN
                if o.op1_type == IS_CV =>
            {
                has_literal_consumer = true;
            }
            op::ASSIGN if o.op2_type == IS_CONST => assigns_literal = true,
            op::IS_IDENTICAL | op::IS_NOT_IDENTICAL
                if o.op1_type == IS_CV || o.op2_type == IS_CV =>
            {
                has_consumer = true;
            }
            _ => {}
        }
    }
    has_consumer |= has_literal_consumer && assigns_literal;
    if !has_consumer {
        return false;
    }
    // Bail out if `extract()` might be called in this scope (it mutates local
    // CVs without a reference opcode).
    for lit in &c.literals {
        if let Some(s) = lit.as_str() {
            if s.as_bytes().eq_ignore_ascii_case(b"extract") {
                return false;
            }
        }
    }

    let mut escaped = [false; 64];
    for (idx, &is_ref) in c.ref_params.iter().enumerate() {
        if is_ref && idx < nvars {
            escaped[idx] = true;
        }
    }
    for (i, o) in c.ops.iter().enumerate() {
        match o.opcode {
            op::ASSIGN_REF
            | op::BIND_GLOBAL
            | op::BIND_STATIC
            | op::BIND_INIT_STATIC_OR_JMP
            | op::MAKE_REF
            | op::FE_RESET_RW
            | op::SEND_REF
            | op::SEND_VAR_EX
            | op::SEND_VAR_NO_REF
            | op::SEND_VAR_NO_REF_EX
            | op::SEND_FUNC_ARG
            | op::CHECK_FUNC_ARG
            | op::BIND_LEXICAL
            | op::RETURN_BY_REF => {
                if o.op1_type == IS_CV {
                    if let Some(cv) = cv_index(o.op1, nvars) {
                        escaped[cv] = true;
                    }
                }
                if o.op2_type == IS_CV {
                    if let Some(cv) = cv_index(o.op2, nvars) {
                        escaped[cv] = true;
                    }
                }
            }
            op::YIELD if c.returns_ref => {
                if o.op1_type == IS_CV {
                    if let Some(cv) = cv_index(o.op1, nvars) {
                        escaped[cv] = true;
                    }
                }
            }
            op::ASSIGN_OBJ_REF | op::ASSIGN_STATIC_PROP_REF => {
                if o.op1_type == IS_CV {
                    if let Some(cv) = cv_index(o.op1, nvars) {
                        escaped[cv] = true;
                    }
                }
                if i + 1 < n && c.ops[i + 1].opcode == op::OP_DATA && c.ops[i + 1].op1_type == IS_CV
                {
                    if let Some(cv) = cv_index(c.ops[i + 1].op1, nvars) {
                        escaped[cv] = true;
                    }
                }
            }
            op::FETCH_DIM_W
            | op::FETCH_DIM_RW
            | op::FETCH_DIM_UNSET
            | op::FETCH_OBJ_W
            | op::FETCH_OBJ_RW
            | op::FETCH_OBJ_UNSET => {
                if o.op1_type == IS_CV {
                    if let Some(cv) = cv_index(o.op1, nvars) {
                        escaped[cv] = true;
                    }
                }
            }
            _ => {}
        }
    }

    // Build basic blocks.
    let targets = compute_targets(c);
    let mut is_leader = targets;
    is_leader[0] = true;
    for (i, o) in c.ops.iter().enumerate() {
        let ends_block = matches!(
            o.opcode,
            op::JMP
                | op::JMPZ
                | op::JMPNZ
                | op::JMPZ_EX
                | op::JMPNZ_EX
                | op::JMP_SET
                | op::COALESCE
                | op::FE_RESET_R
                | op::FE_RESET_RW
                | op::FE_FETCH_R
                | op::FE_FETCH_RW
                | op::JMP_NULL
                | op::BIND_INIT_STATIC_OR_JMP
                | op::JMP_FRAMELESS
                | op::ASSERT_CHECK
                | op::SWITCH_LONG
                | op::SWITCH_STRING
                | op::MATCH
                | op::RETURN
                | op::RETURN_BY_REF
                | op::GENERATOR_RETURN
                | op::THROW
                | op::FAST_CALL
                | op::FAST_RET
                | op::CATCH
        );
        if ends_block && i + 1 < n {
            is_leader[i + 1] = true;
        }
    }

    let mut op_to_block = vec![0usize; n];
    let mut blocks: Vec<(usize, usize)> = Vec::with_capacity(32);
    let mut cur_start = 0usize;
    for i in 0..n {
        if i > 0 && is_leader[i] {
            blocks.push((cur_start, i));
            cur_start = i;
        }
        op_to_block[i] = blocks.len();
    }
    blocks.push((cur_start, n));
    let nb = blocks.len();
    if nb > 256 {
        return false;
    }

    // `in_state[b * nvars + cv]` holds the joined entry state for block `b`.
    let mut in_state = vec![CvFact::TOP; nb * nvars];
    let mut reachable = vec![false; nb];
    reachable[0] = true;
    for cv in 0..nvars {
        in_state[cv] = CvFact::UNKNOWN;
    }
    // Exception handler entries conservatively start with UNKNOWN state.
    for tc in &c.try_catch {
        for &target in &[tc.catch_op, tc.finally_op, tc.finally_end] {
            if target != 0 && (target as usize) < n {
                let b = op_to_block[target as usize];
                reachable[b] = true;
                for cv in 0..nvars {
                    in_state[b * nvars + cv] = CvFact::UNKNOWN;
                }
            }
        }
    }

    // Iterative worklist forward dataflow (bounded iterations for fast compile).
    let mut in_work = vec![false; nb];
    let mut worklist: Vec<usize> = Vec::with_capacity(nb);
    for b in 0..nb {
        if reachable[b] {
            in_work[b] = true;
            worklist.push(b);
        }
    }

    let nt = c.t as usize;
    let mut cur = vec![CvFact::UNKNOWN; nvars];
    let mut edge_buf = vec![CvFact::UNKNOWN; nvars];
    let mut tmp_type = vec![0u32; nt];
    let mut tmp_cond: Vec<Option<BranchCond>> = vec![None; nt];
    // The temporaries the current block's ops wrote: all that is reset
    // between blocks, and all that can hold a branch condition.
    let mut written: Vec<usize> = Vec::new();
    let mut steps = 0usize;
    let max_steps = nb.saturating_mul(8).max(64);

    let step_op = |o: &ZendOp,
                   literals: &[Value],
                   state: &mut [CvFact],
                   tmp_type: &mut [u32],
                   tmp_cond: &mut [Option<BranchCond>],
                   written: &mut Vec<usize>| {
        fn kill_cv(
            state: &mut [CvFact],
            tmp_cond: &mut [Option<BranchCond>],
            written: &[usize],
            escaped: &[bool; 64],
            nvars: usize,
            cv: usize,
            fact: CvFact,
        ) {
            if cv < nvars {
                state[cv] = if escaped[cv] { CvFact::UNKNOWN } else { fact };
                // Invalidate any pending branch condition referring to `cv`.
                // (Only the block's temporaries can hold one.)
                for &t in written {
                    let slot = &mut tmp_cond[t];
                    if let Some(bc) = *slot {
                        let ref_cv = match bc {
                            BranchCond::TypeCheck { cv: c, .. }
                            | BranchCond::IssetCv { cv: c }
                            | BranchCond::IdenticalConst { cv: c, .. } => c as usize,
                        };
                        if ref_cv == cv {
                            *slot = None;
                        }
                    }
                }
            }
        }
        let res_tmp = (o.result_type == IS_TMP_VAR).then_some(o.result as usize);
        if let Some(rt) = res_tmp {
            if rt < tmp_type.len() {
                tmp_type[rt] = 0;
                tmp_cond[rt] = None;
                written.push(rt);
            }
        }
        match o.opcode {
            op::NOP | op::OP_DATA => {}
            op::ASSIGN => {
                if o.op1_type == IS_CV {
                    if let Some(cv) = cv_index(o.op1, nvars) {
                        let fact = if !escaped[cv] {
                            match o.op2_type {
                                IS_CONST => {
                                    literals.get(o.op2 as usize).map_or(CvFact::DEFINED, |v| {
                                        CvFact {
                                            types: 1 << v.ty(),
                                            lit: if is_propagatable_scalar(v) {
                                                o.op2
                                            } else {
                                                NO_LIT
                                            },
                                        }
                                    })
                                }
                                IS_TMP_VAR => {
                                    let m = tmp_type.get(o.op2 as usize).copied().unwrap_or(0);
                                    CvFact {
                                        types: if m != 0 { m } else { ALL_DEFINED_MASK },
                                        lit: NO_LIT,
                                    }
                                }
                                IS_CV => {
                                    if let Some(src) = cv_index(o.op2, nvars) {
                                        if !escaped[src] && state[src].types != 0 {
                                            let may_undef =
                                                (state[src].types & (1 << ty::UNDEF)) != 0;
                                            let mut types = state[src].types & !(1 << ty::UNDEF);
                                            if may_undef {
                                                types |= 1 << ty::NULL;
                                            }
                                            CvFact {
                                                types,
                                                lit: if may_undef {
                                                    NO_LIT
                                                } else {
                                                    state[src].lit
                                                },
                                            }
                                        } else {
                                            CvFact::DEFINED
                                        }
                                    } else {
                                        CvFact::DEFINED
                                    }
                                }
                                _ => CvFact::DEFINED,
                            }
                        } else {
                            CvFact::UNKNOWN
                        };
                        kill_cv(
                            state,
                            tmp_cond,
                            written,
                            &escaped,
                            nvars,
                            cv,
                            if fact.types != 0 {
                                fact
                            } else {
                                CvFact::DEFINED
                            },
                        );
                    }
                }
            }
            op::RECV | op::RECV_INIT => {
                if o.result_type == IS_CV {
                    if let Some(cv) = cv_index(o.result, nvars) {
                        kill_cv(
                            state,
                            tmp_cond,
                            written,
                            &escaped,
                            nvars,
                            cv,
                            CvFact::DEFINED,
                        );
                    }
                }
            }
            op::RECV_VARIADIC => {
                if o.result_type == IS_CV {
                    if let Some(cv) = cv_index(o.result, nvars) {
                        kill_cv(
                            state,
                            tmp_cond,
                            written,
                            &escaped,
                            nvars,
                            cv,
                            CvFact {
                                types: 1 << ty::ARRAY,
                                lit: NO_LIT,
                            },
                        );
                    }
                }
            }
            op::UNSET_CV => {
                if o.op1_type == IS_CV {
                    if let Some(cv) = cv_index(o.op1, nvars) {
                        kill_cv(
                            state,
                            tmp_cond,
                            written,
                            &escaped,
                            nvars,
                            cv,
                            CvFact::UNKNOWN,
                        );
                    }
                }
            }
            op::ASSIGN_OP
            | op::PRE_INC
            | op::PRE_DEC
            | op::POST_INC
            | op::POST_DEC
            | op::ASSIGN_DIM
            | op::ASSIGN_DIM_OP
            | op::ASSIGN_OBJ
            | op::ASSIGN_OBJ_OP
            | op::UNSET_DIM
            | op::UNSET_OBJ => {
                if o.op1_type == IS_CV {
                    if let Some(cv) = cv_index(o.op1, nvars) {
                        kill_cv(
                            state,
                            tmp_cond,
                            written,
                            &escaped,
                            nvars,
                            cv,
                            CvFact::UNKNOWN,
                        );
                    }
                }
            }
            op::FE_FETCH_R | op::FE_FETCH_RW => {
                if o.op2_type == IS_CV {
                    if let Some(cv) = cv_index(o.op2, nvars) {
                        kill_cv(
                            state,
                            tmp_cond,
                            written,
                            &escaped,
                            nvars,
                            cv,
                            CvFact::DEFINED,
                        );
                    }
                }
                if o.result_type == IS_CV {
                    if let Some(cv) = cv_index(o.result, nvars) {
                        kill_cv(
                            state,
                            tmp_cond,
                            written,
                            &escaped,
                            nvars,
                            cv,
                            CvFact::DEFINED,
                        );
                    }
                }
            }
            op::CATCH => {
                if o.result_type == IS_CV {
                    if let Some(cv) = cv_index(o.result, nvars) {
                        kill_cv(
                            state,
                            tmp_cond,
                            written,
                            &escaped,
                            nvars,
                            cv,
                            CvFact {
                                types: 1 << ty::OBJECT,
                                lit: NO_LIT,
                            },
                        );
                    }
                }
            }
            op::INIT_ARRAY | op::ADD_ARRAY_ELEMENT => {
                if let Some(rt) = res_tmp {
                    if rt < tmp_type.len() {
                        tmp_type[rt] = 1 << ty::ARRAY;
                    }
                }
            }
            op::CONCAT | op::FAST_CONCAT | op::ROPE_END => {
                if let Some(rt) = res_tmp {
                    if rt < tmp_type.len() {
                        tmp_type[rt] = 1 << ty::STRING;
                    }
                }
            }
            op::NEW => {
                if let Some(rt) = res_tmp {
                    if rt < tmp_type.len() {
                        tmp_type[rt] = 1 << ty::OBJECT;
                    }
                }
            }
            op::QM_ASSIGN => {
                if let Some(rt) = res_tmp {
                    if rt < tmp_type.len() {
                        tmp_type[rt] = match o.op1_type {
                            IS_CONST => literals.get(o.op1 as usize).map_or(0, |v| 1 << v.ty()),
                            IS_CV => {
                                if let Some(cv) = cv_index(o.op1, nvars) {
                                    if !escaped[cv] {
                                        let may_undef = (state[cv].types & (1 << ty::UNDEF)) != 0;
                                        let mut types = state[cv].types & !(1 << ty::UNDEF);
                                        if may_undef {
                                            types |= 1 << ty::NULL;
                                        }
                                        types
                                    } else {
                                        0
                                    }
                                } else {
                                    0
                                }
                            }
                            IS_TMP_VAR => tmp_type.get(o.op1 as usize).copied().unwrap_or(0),
                            _ => 0,
                        };
                    }
                }
            }
            op::TYPE_CHECK => {
                if let Some(rt) = res_tmp {
                    if rt < tmp_type.len() {
                        tmp_type[rt] = BOOL_TYPE_MASK;
                        if o.op1_type == IS_CV && o.extended_value != (1 << ty::RESOURCE) {
                            if let Some(cv) = cv_index(o.op1, nvars) {
                                if !escaped[cv] {
                                    #[allow(clippy::cast_possible_truncation)]
                                    {
                                        tmp_cond[rt] = Some(BranchCond::TypeCheck {
                                            cv: cv as u16,
                                            mask: o.extended_value,
                                        });
                                    }
                                }
                            }
                        }
                    }
                }
            }
            op::ISSET_ISEMPTY_CV => {
                if let Some(rt) = res_tmp {
                    if rt < tmp_type.len() {
                        tmp_type[rt] = BOOL_TYPE_MASK;
                        if o.op1_type == IS_CV && (o.extended_value & 1 == 0) {
                            if let Some(cv) = cv_index(o.op1, nvars) {
                                if !escaped[cv] {
                                    #[allow(clippy::cast_possible_truncation)]
                                    {
                                        tmp_cond[rt] = Some(BranchCond::IssetCv { cv: cv as u16 });
                                    }
                                }
                            }
                        }
                    }
                }
            }
            op::IS_IDENTICAL | op::IS_NOT_IDENTICAL => {
                if let Some(rt) = res_tmp {
                    if rt < tmp_type.len() {
                        tmp_type[rt] = BOOL_TYPE_MASK;
                        let negated = o.opcode == op::IS_NOT_IDENTICAL;
                        let pair = if o.op1_type == IS_CV && o.op2_type == IS_CONST {
                            cv_index(o.op1, nvars).map(|cv| (cv, o.op2))
                        } else if o.op1_type == IS_CONST && o.op2_type == IS_CV {
                            cv_index(o.op2, nvars).map(|cv| (cv, o.op1))
                        } else {
                            None
                        };
                        if let Some((cv, lit)) = pair {
                            if !escaped[cv] {
                                #[allow(clippy::cast_possible_truncation)]
                                {
                                    tmp_cond[rt] = Some(BranchCond::IdenticalConst {
                                        cv: cv as u16,
                                        lit,
                                        negated,
                                    });
                                }
                            }
                        }
                    }
                }
            }
            op::IS_EQUAL
            | op::IS_NOT_EQUAL
            | op::IS_SMALLER
            | op::IS_SMALLER_OR_EQUAL
            | op::BOOL
            | op::BOOL_NOT
            | op::BOOL_XOR
            | op::ISSET_ISEMPTY_VAR
            | op::ISSET_ISEMPTY_DIM_OBJ
            | op::ISSET_ISEMPTY_DIM2
            | op::ISSET_ISEMPTY_PROP_OBJ
            | op::ISSET_ISEMPTY_STATIC_PROP
            | op::INSTANCEOF
            | op::DEFINED
            | op::IN_ARRAY
            | op::ARRAY_KEY_EXISTS => {
                if let Some(rt) = res_tmp {
                    if rt < tmp_type.len() {
                        tmp_type[rt] = BOOL_TYPE_MASK;
                    }
                }
            }
            op::STRLEN => {
                if let Some(rt) = res_tmp {
                    if rt < tmp_type.len() {
                        tmp_type[rt] = 1 << ty::LONG;
                    }
                }
            }
            _ => {
                // Any other opcode whose result writes directly to a CV.
                if o.result_type == IS_CV {
                    if let Some(cv) = cv_index(o.result, nvars) {
                        kill_cv(
                            state,
                            tmp_cond,
                            written,
                            &escaped,
                            nvars,
                            cv,
                            CvFact::UNKNOWN,
                        );
                    }
                }
            }
        }
    };

    let propagate_edge = |dst_op: usize,
                          src: &[CvFact],
                          op_to_block: &[usize],
                          in_state: &mut [CvFact],
                          reachable: &mut [bool],
                          in_work: &mut [bool],
                          worklist: &mut Vec<usize>| {
        if dst_op >= n {
            return;
        }
        let dst = op_to_block[dst_op];
        let base = dst * nvars;
        let entry = &mut in_state[base..base + nvars];
        let mut updated = !reachable[dst];
        if updated {
            // The first edge into the block: nothing to join with.
            reachable[dst] = true;
            entry.copy_from_slice(src);
        } else {
            for (known, &new) in entry.iter_mut().zip(src) {
                if *known != new {
                    let joined = known.join(new);
                    updated |= joined != *known;
                    *known = joined;
                }
            }
        }
        if updated && !in_work[dst] {
            in_work[dst] = true;
            worklist.push(dst);
        }
    };

    while let Some(b) = worklist.pop() {
        in_work[b] = false;
        steps += 1;
        if steps > max_steps {
            return false;
        }
        let (start, end) = blocks[b];
        cur.copy_from_slice(&in_state[b * nvars..(b + 1) * nvars]);
        // What the previous block's ops left in their temporaries.
        for t in written.drain(..) {
            tmp_type[t] = 0;
            tmp_cond[t] = None;
        }

        for i in start..(end - 1) {
            step_op(
                &c.ops[i],
                &c.literals,
                &mut cur,
                &mut tmp_type,
                &mut tmp_cond,
                &mut written,
            );
        }

        let last = &c.ops[end - 1];
        if matches!(last.opcode, op::FE_FETCH_R | op::FE_FETCH_RW) {
            // Loop-exit edge: neither `$v` nor `$k` is overwritten on end-of-iteration.
            propagate_edge(
                last.extended_value as usize,
                &cur,
                &op_to_block,
                &mut in_state,
                &mut reachable,
                &mut in_work,
                &mut worklist,
            );
            step_op(
                last,
                &c.literals,
                &mut cur,
                &mut tmp_type,
                &mut tmp_cond,
                &mut written,
            );
            if end < n {
                propagate_edge(
                    end,
                    &cur,
                    &op_to_block,
                    &mut in_state,
                    &mut reachable,
                    &mut in_work,
                    &mut worklist,
                );
            }
            continue;
        }
        if last.opcode == op::CATCH {
            // No-match edge: catch variable is not assigned if exception class doesn't match.
            if last.extended_value & 1 == 0 {
                propagate_edge(
                    last.op2 as usize,
                    &cur,
                    &op_to_block,
                    &mut in_state,
                    &mut reachable,
                    &mut in_work,
                    &mut worklist,
                );
            }
            step_op(
                last,
                &c.literals,
                &mut cur,
                &mut tmp_type,
                &mut tmp_cond,
                &mut written,
            );
            if end < n {
                propagate_edge(
                    end,
                    &cur,
                    &op_to_block,
                    &mut in_state,
                    &mut reachable,
                    &mut in_work,
                    &mut worklist,
                );
            }
            continue;
        }
        step_op(
            last,
            &c.literals,
            &mut cur,
            &mut tmp_type,
            &mut tmp_cond,
            &mut written,
        );
        match last.opcode {
            op::JMP => {
                propagate_edge(
                    last.op1 as usize,
                    &cur,
                    &op_to_block,
                    &mut in_state,
                    &mut reachable,
                    &mut in_work,
                    &mut worklist,
                );
            }
            op::RETURN | op::RETURN_BY_REF | op::GENERATOR_RETURN | op::THROW | op::FAST_RET => {}
            op::JMPZ | op::JMPNZ => {
                let cond = if last.op1_type == IS_TMP_VAR {
                    tmp_cond.get(last.op1 as usize).copied().flatten()
                } else {
                    None
                };
                let jmp_is_true = last.opcode == op::JMPNZ;
                // Jump edge.
                edge_buf.copy_from_slice(&cur);
                let jmp_ok = cond.map_or(true, |bc| {
                    narrow_edge(&mut edge_buf, bc, jmp_is_true, &c.literals)
                });
                if jmp_ok {
                    propagate_edge(
                        last.op2 as usize,
                        &edge_buf,
                        &op_to_block,
                        &mut in_state,
                        &mut reachable,
                        &mut in_work,
                        &mut worklist,
                    );
                }
                // Fall-through edge.
                edge_buf.copy_from_slice(&cur);
                let fall_ok = cond.map_or(true, |bc| {
                    narrow_edge(&mut edge_buf, bc, !jmp_is_true, &c.literals)
                });
                if fall_ok && end < n {
                    propagate_edge(
                        end,
                        &edge_buf,
                        &op_to_block,
                        &mut in_state,
                        &mut reachable,
                        &mut in_work,
                        &mut worklist,
                    );
                }
            }
            op::JMPZ_EX
            | op::JMPNZ_EX
            | op::JMP_SET
            | op::COALESCE
            | op::FE_RESET_R
            | op::FE_RESET_RW
            | op::JMP_NULL
            | op::BIND_INIT_STATIC_OR_JMP
            | op::JMP_FRAMELESS
            | op::ASSERT_CHECK => {
                propagate_edge(
                    last.op2 as usize,
                    &cur,
                    &op_to_block,
                    &mut in_state,
                    &mut reachable,
                    &mut in_work,
                    &mut worklist,
                );
                if end < n {
                    propagate_edge(
                        end,
                        &cur,
                        &op_to_block,
                        &mut in_state,
                        &mut reachable,
                        &mut in_work,
                        &mut worklist,
                    );
                }
            }
            op::FAST_CALL => {
                propagate_edge(
                    last.op1 as usize,
                    &cur,
                    &op_to_block,
                    &mut in_state,
                    &mut reachable,
                    &mut in_work,
                    &mut worklist,
                );
                if end < n {
                    propagate_edge(
                        end,
                        &cur,
                        &op_to_block,
                        &mut in_state,
                        &mut reachable,
                        &mut in_work,
                        &mut worklist,
                    );
                }
            }
            op::CATCH | op::FE_FETCH_R | op::FE_FETCH_RW => unreachable!(),
            op::SWITCH_LONG | op::SWITCH_STRING | op::MATCH => {
                propagate_edge(
                    last.extended_value as usize,
                    &cur,
                    &op_to_block,
                    &mut in_state,
                    &mut reachable,
                    &mut in_work,
                    &mut worklist,
                );
                if let Some(arr) = c.literals.get(last.op2 as usize).and_then(Value::as_array) {
                    for (_, v) in arr.iter() {
                        if let Some(idx) = v.as_int() {
                            #[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)]
                            propagate_edge(
                                idx as usize,
                                &cur,
                                &op_to_block,
                                &mut in_state,
                                &mut reachable,
                                &mut in_work,
                                &mut worklist,
                            );
                        }
                    }
                }
                if end < n {
                    propagate_edge(
                        end,
                        &cur,
                        &op_to_block,
                        &mut in_state,
                        &mut reachable,
                        &mut in_work,
                        &mut worklist,
                    );
                }
            }
            _ => {
                if end < n {
                    propagate_edge(
                        end,
                        &cur,
                        &op_to_block,
                        &mut in_state,
                        &mut reachable,
                        &mut in_work,
                        &mut worklist,
                    );
                }
            }
        }
    }

    // Rewrite ops using the converged cross-block facts.
    let mut changed = false;
    for b in 0..nb {
        if !reachable[b] {
            continue;
        }
        let (start, end) = blocks[b];
        cur.copy_from_slice(&in_state[b * nvars..(b + 1) * nvars]);
        // What the previous block's ops left in their temporaries.
        for t in written.drain(..) {
            tmp_type[t] = 0;
            tmp_cond[t] = None;
        }

        for i in start..end {
            let opcode = c.ops[i].opcode;
            if opcode == op::NOP || opcode == op::OP_DATA {
                continue;
            }
            let has_op_data = i + 1 < end && c.ops[i + 1].opcode == op::OP_DATA;
            if !has_op_data {
                match opcode {
                    op::TYPE_CHECK => {
                        let mask = c.ops[i].extended_value;
                        if c.ops[i].op1_type == IS_CV && mask != (1 << ty::RESOURCE) {
                            if let Some(cv) = cv_index(c.ops[i].op1, nvars) {
                                if !escaped[cv] {
                                    let f = cur[cv];
                                    let defined = f.types != 0 && (f.types & (1 << ty::UNDEF)) == 0;
                                    if defined && f.lit != NO_LIT {
                                        c.ops[i].op1_type = IS_CONST;
                                        c.ops[i].op1 = f.lit;
                                        changed = true;
                                    } else if defined && (f.types & (1 << ty::RESOURCE)) == 0 {
                                        let always_true = (f.types & !mask) == 0;
                                        let always_false = (f.types & mask) == 0;
                                        if always_true || always_false {
                                            let lit = add_literal(
                                                &mut c.literals,
                                                Value::Bool(always_true),
                                            );
                                            c.ops[i].opcode = op::QM_ASSIGN;
                                            c.ops[i].op1_type = IS_CONST;
                                            c.ops[i].op1 = lit;
                                            c.ops[i].op2_type = IS_UNUSED;
                                            c.ops[i].op2 = 0;
                                            c.ops[i].extended_value = 0;
                                            changed = true;
                                        }
                                    }
                                }
                            }
                        }
                    }
                    op::ISSET_ISEMPTY_CV => {
                        if c.ops[i].op1_type == IS_CV {
                            if let Some(cv) = cv_index(c.ops[i].op1, nvars) {
                                if !escaped[cv] {
                                    let f = cur[cv];
                                    let empty = c.ops[i].extended_value & 1 != 0;
                                    let null_undef = (1 << ty::NULL) | (1 << ty::UNDEF);
                                    let folded = if f.lit != NO_LIT
                                        && (f.types & (1 << ty::UNDEF)) == 0
                                    {
                                        c.literals.get(f.lit as usize).and_then(|v| {
                                            if empty {
                                                const_truthy(v).map(|t| !t)
                                            } else {
                                                Some(!v.is_null())
                                            }
                                        })
                                    } else if !empty && f.types != 0 {
                                        if (f.types & null_undef) == 0 {
                                            Some(true)
                                        } else if (f.types & !null_undef) == 0 {
                                            Some(false)
                                        } else {
                                            None
                                        }
                                    } else if empty && f.types != 0 && (f.types & !null_undef) == 0
                                    {
                                        Some(true)
                                    } else {
                                        None
                                    };
                                    if let Some(res) = folded {
                                        let lit = add_literal(&mut c.literals, Value::Bool(res));
                                        c.ops[i].opcode = op::QM_ASSIGN;
                                        c.ops[i].op1_type = IS_CONST;
                                        c.ops[i].op1 = lit;
                                        c.ops[i].op2_type = IS_UNUSED;
                                        c.ops[i].op2 = 0;
                                        c.ops[i].extended_value = 0;
                                        changed = true;
                                    }
                                }
                            }
                        }
                    }
                    op::IS_IDENTICAL | op::IS_NOT_IDENTICAL => {
                        if c.ops[i].op1_type == IS_CV {
                            if let Some(cv) = cv_index(c.ops[i].op1, nvars) {
                                if !escaped[cv]
                                    && cur[cv].lit != NO_LIT
                                    && (cur[cv].types & (1 << ty::UNDEF)) == 0
                                {
                                    c.ops[i].op1_type = IS_CONST;
                                    c.ops[i].op1 = cur[cv].lit;
                                    changed = true;
                                }
                            }
                        }
                        if c.ops[i].op2_type == IS_CV {
                            if let Some(cv) = cv_index(c.ops[i].op2, nvars) {
                                if !escaped[cv]
                                    && cur[cv].lit != NO_LIT
                                    && (cur[cv].types & (1 << ty::UNDEF)) == 0
                                {
                                    c.ops[i].op2_type = IS_CONST;
                                    c.ops[i].op2 = cur[cv].lit;
                                    changed = true;
                                }
                            }
                        }
                        // Type-disjoint fold: e.g. `$x === null` when `$x` is known non-null.
                        let cv_const =
                            if c.ops[i].op1_type == IS_CV && c.ops[i].op2_type == IS_CONST {
                                cv_index(c.ops[i].op1, nvars).map(|cv| (cv, c.ops[i].op2 as usize))
                            } else if c.ops[i].op1_type == IS_CONST && c.ops[i].op2_type == IS_CV {
                                cv_index(c.ops[i].op2, nvars).map(|cv| (cv, c.ops[i].op1 as usize))
                            } else {
                                None
                            };
                        if let Some((cv, lit_idx)) = cv_const {
                            if !escaped[cv] {
                                let f = cur[cv];
                                if f.types != 0 && (f.types & (1 << ty::UNDEF)) == 0 {
                                    if let Some(v) = c.literals.get(lit_idx) {
                                        let v_bit = 1u32 << v.ty();
                                        let disjoint = (f.types & v_bit) == 0;
                                        let singleton_match =
                                            matches!(v.ty(), ty::NULL | ty::FALSE | ty::TRUE)
                                                && f.types == v_bit;
                                        if disjoint || singleton_match {
                                            let is_eq = singleton_match;
                                            let res = if opcode == op::IS_IDENTICAL {
                                                is_eq
                                            } else {
                                                !is_eq
                                            };
                                            let lit =
                                                add_literal(&mut c.literals, Value::Bool(res));
                                            c.ops[i].opcode = op::QM_ASSIGN;
                                            c.ops[i].op1_type = IS_CONST;
                                            c.ops[i].op1 = lit;
                                            c.ops[i].op2_type = IS_UNUSED;
                                            c.ops[i].op2 = 0;
                                            c.ops[i].extended_value = 0;
                                            changed = true;
                                        }
                                    }
                                }
                            }
                        }
                    }
                    op::JMPZ
                    | op::JMPNZ
                    | op::JMPZ_EX
                    | op::JMPNZ_EX
                    | op::BOOL
                    | op::BOOL_NOT
                    | op::STRLEN => {
                        if c.ops[i].op1_type == IS_CV {
                            if let Some(cv) = cv_index(c.ops[i].op1, nvars) {
                                if !escaped[cv]
                                    && cur[cv].lit != NO_LIT
                                    && (cur[cv].types & (1 << ty::UNDEF)) == 0
                                {
                                    c.ops[i].op1_type = IS_CONST;
                                    c.ops[i].op1 = cur[cv].lit;
                                    changed = true;
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            step_op(
                &c.ops[i],
                &c.literals,
                &mut cur,
                &mut tmp_type,
                &mut tmp_cond,
                &mut written,
            );
        }
    }

    changed
}

/// Pass 4 + Pass 16 (`optimize_func_calls.c::zend_try_inline_call`): inline
/// calls to unconditional same-script user functions that only `RECV*` and
/// `RETURN <literal>`.
fn pass4_inline_literal_calls(c: &mut ZendCompile, inlines: &[InlineFunc]) -> bool {
    if inlines.is_empty() || c.ops.len() < 2 {
        return false;
    }
    struct CallFrame {
        init_idx: usize,
        func: Option<usize>,
        sends: Vec<usize>,
        sent: u32,
        try_inline: bool,
    }
    let targets = compute_targets(c);
    let mut stack: Vec<CallFrame> = Vec::new();
    let mut changed = false;
    let n = c.ops.len();
    for i in 0..n {
        let opcode = c.ops[i].opcode;
        match opcode {
            op::INIT_FCALL | op::INIT_FCALL_BY_NAME => {
                let func = if c.ops[i].op2_type == IS_CONST {
                    c.literals
                        .get(c.ops[i].op2 as usize)
                        .and_then(Value::as_str)
                        .and_then(|s| {
                            inlines
                                .iter()
                                .position(|f| f.lc.as_bytes().eq_ignore_ascii_case(s.as_bytes()))
                        })
                } else {
                    None
                };
                stack.push(CallFrame {
                    init_idx: i,
                    func,
                    sends: Vec::new(),
                    sent: 0,
                    try_inline: func.is_some(),
                });
            }
            op::INIT_NS_FCALL_BY_NAME
            | op::INIT_METHOD_CALL
            | op::INIT_STATIC_METHOD_CALL
            | op::INIT_DYNAMIC_CALL
            | op::INIT_USER_CALL
            | op::INIT_PARENT_PROPERTY_HOOK_CALL
            | op::NEW => {
                stack.push(CallFrame {
                    init_idx: i,
                    func: None,
                    sends: Vec::new(),
                    sent: 0,
                    try_inline: false,
                });
            }
            op::SEND_VAL | op::SEND_VAL_EX => {
                if let Some(top) = stack.last_mut() {
                    if c.ops[i].op2_type == IS_CONST
                        || !matches!(c.ops[i].op1_type, IS_CONST | IS_TMP_VAR)
                    {
                        top.try_inline = false;
                    } else {
                        top.sends.push(i);
                        top.sent = top.sent.saturating_add(1);
                    }
                }
            }
            op::SEND_VAR
            | op::SEND_VAR_EX
            | op::SEND_VAR_NO_REF
            | op::SEND_VAR_NO_REF_EX
            | op::SEND_REF
            | op::SEND_UNPACK
            | op::SEND_ARRAY
            | op::SEND_USER
            | op::CHECK_FUNC_ARG
            | op::SEND_FUNC_ARG
            | op::SEND_PLACEHOLDER => {
                if let Some(top) = stack.last_mut() {
                    top.try_inline = false;
                }
            }
            op::CALLABLE_CONVERT | op::CALLABLE_CONVERT_PARTIAL => {
                stack.pop();
            }
            op::DO_UCALL | op::DO_FCALL | op::DO_FCALL_BY_NAME | op::DO_ICALL => {
                let Some(frame) = stack.pop() else {
                    continue;
                };
                if !matches!(opcode, op::DO_UCALL | op::DO_FCALL | op::DO_FCALL_BY_NAME)
                    || !frame.try_inline
                {
                    continue;
                }
                let Some(idx) = frame.func else {
                    continue;
                };
                let inf = &inlines[idx];
                let res_used = c.ops[i].result_type != IS_UNUSED;
                if frame.sent < inf.min_sent || (!res_used && inf.no_discard) {
                    continue;
                }
                if (frame.init_idx + 1..=i).any(|k| targets[k]) {
                    continue;
                }
                make_nop(&mut c.ops[frame.init_idx]);
                for &si in &frame.sends {
                    if c.ops[si].op1_type == IS_CONST {
                        make_nop(&mut c.ops[si]);
                    } else {
                        let o = &mut c.ops[si];
                        o.opcode = op::FREE;
                        o.op2 = 0;
                        o.op2_type = IS_UNUSED;
                        o.result = 0;
                        o.result_type = IS_UNUSED;
                        o.extended_value = 0;
                    }
                }
                if res_used {
                    let lit = add_literal(&mut c.literals, inf.val.clone());
                    let o = &mut c.ops[i];
                    o.opcode = op::QM_ASSIGN;
                    o.op1 = lit;
                    o.op1_type = IS_CONST;
                    o.op2 = 0;
                    o.op2_type = IS_UNUSED;
                    o.extended_value = 0;
                } else {
                    make_nop(&mut c.ops[i]);
                }
                changed = true;
            }
            _ => {}
        }
    }
    changed
}

/// Recomputes `IS_SMART_BRANCH_JMPZ` / `IS_SMART_BRANCH_JMPNZ` on every
/// smart-branch-capable op immediately followed by a single-use `JMPZ`/`JMPNZ`
/// (capturing branches unlocked by `BOOL_NOT`/`BOOL` fusion and `JMPZ_EX`/
/// `JMPNZ_EX` short-circuit threading, and never leaving stale smart-branch
/// bits behind after constant-branch folding).
fn apply_smart_branches(c: &mut ZendCompile) {
    let n = c.ops.len();
    if n < 2 {
        return;
    }
    let targets = compute_targets(c);
    let singles = single_tmps(&c.ops, c.t);
    for i in 0..(n - 1) {
        let o = &c.ops[i];
        if !is_smart_branch_op(o.opcode) || o.result_type != IS_TMP_VAR {
            continue;
        }
        let tmp = o.result as usize;
        if singles.get(tmp).copied() != Some(true) {
            continue;
        }
        let jmp_idx = if o.opcode == op::ISSET_ISEMPTY_DIM2 {
            if i + 2 >= n || targets[i + 1] || c.ops[i + 1].opcode != op::OP_DATA {
                continue;
            }
            i + 2
        } else {
            i + 1
        };
        if targets[jmp_idx] {
            continue;
        }
        let next = &c.ops[jmp_idx];
        if (next.opcode == op::JMPZ || next.opcode == op::JMPNZ)
            && next.op1_type == IS_TMP_VAR
            && next.op1 == o.result
        {
            c.ops[i].result_type = IS_TMP_VAR
                | if next.opcode == op::JMPZ {
                    IS_SMART_BRANCH_JMPZ
                } else {
                    IS_SMART_BRANCH_JMPNZ
                };
        }
    }
}

/// Runs the enabled `opcache.optimization_level` passes on `c` before
/// `pass_two`.
pub(crate) fn optimize(c: &mut ZendCompile, level: u32, inlines: &[InlineFunc]) {
    if level == 0 || c.ops.is_empty() {
        return;
    }
    // Strip compiler-set smart-branch bits while optimizing so `result_type ==
    // IS_TMP_VAR` checks work uniformly and folded jumps never leave stale
    // smart-branch flags; `apply_smart_branches` re-attaches them at the end.
    for o in &mut c.ops {
        o.result_type &= !(IS_SMART_BRANCH_JMPZ | IS_SMART_BRANCH_JMPNZ);
    }
    let do_inline = !inlines.is_empty() && level & PASS_4 != 0 && level & PASS_16 != 0;
    // Every pass runs again until none has found anything since its last run.
    // Dead code goes first: most functions have some (the `return null` after
    // a last `return`), and it is all that most need. The next two passes look
    // at neighbouring ops, so the `NOP`s go before them.
    let mut quiet = 0;
    'rounds: for _ in 0..5 {
        for pass in 0..5 {
            let changed = match pass {
                0 => {
                    if level & PASS_5 != 0 && pass5_unreachable(c) {
                        quiet = 0;
                    }
                    nop_removal(c);
                    // A second run finds nothing more.
                    false
                }
                1 => do_inline && pass4_inline_literal_calls(c, inlines),
                2 => level & PASS_1 != 0 && pass1(c),
                3 => level & PASS_6 != 0 && pass6_cfg_sccp(c),
                _ => level & PASS_3 != 0 && pass3(c),
            };
            quiet = if changed { 0 } else { quiet + 1 };
            if quiet == 5 {
                break 'rounds;
            }
        }
    }
    nop_removal(c);
    apply_smart_branches(c);
    // Check one final `IS_VAR`? No — `IS_VAR` is untouched above.
    let _ = IS_VAR;
}
